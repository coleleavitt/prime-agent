//! The bedrock default transport: h2c prior-knowledge HTTP/2 over cleartext, mirroring the TS
//! bedrock client's `NodeHttp2Handler` (isolated session per request, no transport retries or
//! timeout); failure texts are pinned by the provider-error probe and classify via
//! `utils_inner::h2_classify`.

use std::future::Future;

use bytes::Bytes;
use tokio_util::sync::CancellationToken;

use crate::utils_inner::h2_classify::classify_h2_error;
use crate::utils_inner::stream_failure::{
    ConnectionErrorKind,
    ConnectionErrorProfile,
    H2Failure,
    ProviderConnectionError,
    ProviderError,
};

/// The bedrock wire transport, mirroring the TS request-handler selection: `NodeHttp2Handler` by
/// default; `NodeHttpHandler` (http1) for `AWS_BEDROCK_FORCE_HTTP1=1` or a proxy environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BedrockTransport {
    /// The node http1 handler (`AWS_BEDROCK_FORCE_HTTP1=1`, proxy env).
    Http1Handler,
    /// h2c prior-knowledge HTTP/2 (cleartext endpoints; TS default).
    H2Cleartext,
    /// HTTP/2 preferred over TLS ALPN (https endpoints; TS default).
    H2TlsAlpn,
}

pub(crate) fn select_transport(
    scheme: &str,
    force_http1: bool,
    proxy_configured: bool,
) -> BedrockTransport {
    if force_http1 || proxy_configured {
        return BedrockTransport::Http1Handler;
    }
    if scheme.eq_ignore_ascii_case("https") {
        BedrockTransport::H2TlsAlpn
    } else {
        BedrockTransport::H2Cleartext
    }
}

pub(crate) struct H2RequestOptions {
    /// The full request URL (scheme + authority + path).
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub signal: Option<CancellationToken>,
    pub timeout_ms: Option<u64>,
    /// Per-read body stall budget in ms (see `utils_inner::http::RequestOptions`).
    pub stall_timeout_ms: Option<u64>,
    /// The AWS http2 connection-error profile for the failures.
    pub connection: ConnectionErrorProfile,
}

/// An opened http2 response: status, headers, and the body stream. Mirrors
/// `utils_inner::http::HttpResponse` for the bedrock read loop.
pub(crate) struct H2Response {
    pub status: u16,
    pub headers: std::collections::HashMap<String, String>,
    body: h2::RecvStream,
    observer: crate::providers::bedrock::goaway::GoAwayObserver,
    signal: Option<CancellationToken>,
    connection: ConnectionErrorProfile,
    /// The per-read silence budget (`None` disables it).
    stall: Option<std::time::Duration>,
}

impl H2Response {
    /// Read the next raw byte chunk from the body (None at end of stream).
    pub(crate) async fn next_bytes(&mut self) -> Result<Option<Vec<u8>>, ProviderError> {
        if self
            .signal
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Err(ProviderError::Aborted);
        }
        let chunk = crate::utils_inner::http::read_within_stall_budget(
            futures::StreamExt::next(&mut self.body),
            self.signal.as_ref(),
            self.stall,
        )
        .await?;
        match chunk {
            Some(Ok(bytes)) => {
                // h2 flow control: the connection window must be released or long event streams
                // stall once the default window drains.
                let _ = self.body.flow_control().release_capacity(bytes.len());
                Ok(Some(bytes.to_vec()))
            }
            Some(Err(error)) => Err(self.body_error(&error)),
            None => Ok(None),
        }
    }

    /// Read the entire body as text (for error responses).
    pub(crate) async fn read_all_text(&mut self) -> Result<String, ProviderError> {
        let mut out = String::new();
        while let Some(chunk) = self.next_bytes().await? {
            out.push_str(&String::from_utf8_lossy(&chunk));
        }
        Ok(out)
    }

    /// Classify a mid-body h2 failure into the TS transport's failure texts.
    fn body_error(&self, error: &h2::Error) -> ProviderError {
        // A peer GOAWAY does not fail streams at or below its last-stream-id; the stream only dies
        // when the socket then closes — and a reset can clobber the h2 crate's pending GOAWAY error
        // before it is observed; the wire observer (see `goaway`) keeps the session error.
        let failure = self.observer.classify_mid_body(error);
        ProviderError::Connection(ProviderConnectionError {
            kind: ConnectionErrorKind::H2MidStream(failure),
            profile: self.connection.clone(),
            cause: error.to_string(),
        })
    }
}

/// Race a phase against the abort signal.
async fn select_cancel(
    future: impl Future<Output = Result<H2Response, ProviderError>>,
    signal: Option<CancellationToken>,
) -> Result<H2Response, ProviderError> {
    match signal {
        Some(signal) => {
            tokio::select! {
                () = signal.cancelled() => Err(ProviderError::Aborted),
                result = future => result,
            }
        }
        None => future.await,
    }
}

/// A pre-response transport failure: the h2 failure detail, no deserialization hint (the AWS SDK
/// has no response to deserialize yet).
fn h2_request_error(error: &h2::Error, connection: &ConnectionErrorProfile) -> ProviderError {
    ProviderError::Connection(ProviderConnectionError {
        kind: ConnectionErrorKind::H2Request(classify_h2_error(error)),
        profile: connection.clone(),
        cause: error.to_string(),
    })
}

/// A TCP connect failure: refused connects surface the TS stream-cancel text with the node-style
/// cause embedded; others the bare text.
fn connect_error(error: &std::io::Error, connection: &ConnectionErrorProfile) -> ProviderError {
    let kind = if error.kind() == std::io::ErrorKind::ConnectionRefused {
        ConnectionErrorKind::Connect
    } else {
        ConnectionErrorKind::H2Request(H2Failure::Canceled)
    };
    ProviderError::Connection(ProviderConnectionError {
        kind,
        profile: connection.clone(),
        cause: error.to_string(),
    })
}

/// The transport-timeout error, matching the reqwest path's shape.
fn timeout_error(connection: &ConnectionErrorProfile, timeout_ms: u64) -> ProviderError {
    ProviderError::Connection(ProviderConnectionError {
        kind: ConnectionErrorKind::Timeout,
        profile: connection.clone(),
        cause: format!("request exceeded the {timeout_ms}ms timeout"),
    })
}

/// Issue one h2c prior-knowledge request: connect, handshake, send the request, and resolve once
/// the response HEADERS arrive. The body is read through the returned [`H2Response`].
#[expect(
    clippy::too_many_lines,
    reason = "long by design: mirrors the provider's stream shape"
)]
pub(crate) async fn send_h2(options: H2RequestOptions) -> Result<H2Response, ProviderError> {
    let H2RequestOptions {
        url,
        headers,
        body,
        signal,
        timeout_ms,
        stall_timeout_ms,
        connection,
    } = options;

    if signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }

    let outer_signal = signal.clone();
    let outer_connection = connection.clone();
    let request_future = async {
        let url = url::Url::parse(&url).map_err(|error| {
            ProviderError::Message(format!("Invalid Bedrock endpoint: {url} ({error})"))
        })?;
        let host = url.host_str().ok_or_else(|| {
            ProviderError::Message(format!("Invalid Bedrock endpoint host: {url}"))
        })?;
        // Bracket IPv6 literals for the connect authority.
        let connect_host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        let port = url.port_or_known_default().unwrap_or(80);
        let authority = format!("{connect_host}:{port}");

        // Connect: one connection per request, like the TS isolated event-stream sessions.
        let tcp = tokio::net::TcpStream::connect(&authority)
            .await
            .map_err(|error| connect_error(&error, &connection))?;
        let _ = tcp.set_nodelay(true);
        let (read_half, write_half) = tcp.into_split();
        let (tracked_read, observer) =
            crate::providers::bedrock::goaway::TrackedReadHalf::new(read_half);
        let io = crate::providers::bedrock::goaway::TrackedStream::new(tracked_read, write_half);

        // Handshake sends the h2 connection preface; the peer's answer is validated by the codec
        // when frames are read (an HTTP/1.1 answer fails the first frame decode).
        let (mut send_request, connection_drive) = h2::client::handshake(io)
            .await
            .map_err(|error| h2_request_error(&error, &connection))?;
        // Drive the protocol: nothing progresses unless the connection task is polled; it ends when
        // both request handles drop (the abort and error paths reset the stream on release).
        tokio::spawn(async move {
            let _ = connection_drive.await;
        });

        futures::future::poll_fn(|cx| send_request.poll_ready(cx))
            .await
            .map_err(|error| h2_request_error(&error, &connection))?;

        let request = http::Request::builder()
            .method(http::Method::POST)
            .uri(url.as_str())
            .body(())
            .map_err(|error| ProviderError::Message(format!("Invalid Bedrock request: {error}")))?;
        let mut request = request;
        for (name, value) in &headers {
            request.headers_mut().insert(
                http::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
                    ProviderError::Message(format!("Invalid Bedrock header {name}: {error}"))
                })?,
                http::HeaderValue::from_str(value).map_err(|error| {
                    ProviderError::Message(format!(
                        "Invalid Bedrock header value for {name}: {error}"
                    ))
                })?,
            );
        }

        let (response, mut send_stream) = send_request
            .send_request(request, false)
            .map_err(|error| h2_request_error(&error, &connection))?;
        send_stream
            .send_data(Bytes::from(body), true)
            .map_err(|error| h2_request_error(&error, &connection))?;
        let response = response
            .await
            .map_err(|error| h2_request_error(&error, &connection))?;

        let status = response.status().as_u16();
        let mut response_headers = std::collections::HashMap::new();
        for (name, value) in response.headers() {
            if let Ok(value) = value.to_str() {
                response_headers.insert(name.as_str().to_ascii_lowercase(), value.to_string());
            }
        }

        Ok(H2Response {
            status,
            headers: response_headers,
            body: response.into_body(),
            observer,
            signal,
            connection,
            stall: crate::utils_inner::http::stall_timeout_from_env(stall_timeout_ms),
        })
    };

    let response = match timeout_ms {
        Some(timeout_ms) => tokio::time::timeout(
            std::time::Duration::from_millis(timeout_ms),
            select_cancel(request_future, outer_signal),
        )
        .await
        .map_err(|_| timeout_error(&outer_connection, timeout_ms))??,
        None => select_cancel(request_future, outer_signal).await?,
    };
    Ok(response)
}
