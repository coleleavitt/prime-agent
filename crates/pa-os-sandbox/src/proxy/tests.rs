//! The proxy against local test servers: every listener here stays bound
//! for the test's lifetime, and every target is on loopback.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::http::{Destination, RequestHead, split_authority};
use super::*;

fn strings(patterns: &[&str]) -> Vec<String> {
    patterns.iter().map(ToString::to_string).collect()
}

fn policy(allow: &[&str], deny: &[&str]) -> HostPolicy {
    let (policy, errors) = HostPolicy::from_lists(&strings(allow), &strings(deny));
    assert_eq!(errors, Vec::<String>::new());
    policy
}

/// A loopback server that echoes every connection back until it closes.
fn echo_server() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let serving = listener.try_clone().unwrap();
    std::thread::spawn(move || {
        for stream in serving.incoming() {
            let Ok(mut stream) = stream else {
                return;
            };
            std::thread::spawn(move || {
                let mut reader = stream.try_clone().unwrap();
                let _ = std::io::copy(&mut reader, &mut stream);
            });
        }
    });
    (listener, port)
}

fn connect(proxy: &NetProxy) -> TcpStream {
    let stream = TcpStream::connect(proxy.address()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
}

/// Send a `CONNECT` and read the response head: (status line, headers).
fn http_connect(stream: &mut TcpStream, target: &str) -> (String, Vec<String>) {
    write!(
        stream,
        "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n"
    )
    .unwrap();
    read_response_head(stream)
}

fn read_response_head(stream: &mut TcpStream) -> (String, Vec<String>) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let mut lines = head.trim_end().split("\r\n").map(str::to_string);
    let status = lines.next().unwrap();
    (status, lines.collect())
}

fn echo_round_trip(stream: &mut TcpStream) -> String {
    stream.write_all(b"ping").unwrap();
    let mut echoed = [0u8; 4];
    stream.read_exact(&mut echoed).unwrap();
    String::from_utf8(echoed.to_vec()).unwrap()
}

fn proxy_error(headers: &[String]) -> Option<String> {
    headers.iter().find_map(|header| {
        header
            .strip_prefix("x-proxy-error: ")
            .map(ToString::to_string)
    })
}

#[test]
fn patterns_parse_and_match_by_kind() {
    let parsed: Vec<Result<HostPattern, String>> = [
        "Example.COM.",
        "*.example.com",
        "**.example.com",
        "[::1]",
        "*",
        "api*.example.com",
        "example.com:443",
        "https://example.com",
        " ",
    ]
    .into_iter()
    .map(HostPattern::parse)
    .collect();
    assert_eq!(
        parsed,
        vec![
            Ok(HostPattern::Exact("example.com".to_string())),
            Ok(HostPattern::Subdomains("example.com".to_string())),
            Ok(HostPattern::DomainAndSubdomains("example.com".to_string())),
            Ok(HostPattern::Exact("::1".to_string())),
            Err(
                "host pattern `*`: the global wildcard is not an allow list (use \
                 `sandbox.network: true` for every host)"
                    .to_string()
            ),
            Err(
                "host pattern `api*.example.com`: a wildcard may only lead the pattern \
                 (`*.domain` or `**.domain`)"
                    .to_string()
            ),
            Err("host pattern `example.com:443`: ports are not part of a host pattern".to_string()),
            Err(
                "host pattern `https://example.com`: only a host name, an IP address, \
                 `*.domain` or `**.domain`"
                    .to_string()
            ),
            Err("host pattern ` `: empty".to_string()),
        ]
    );
    let hosts = [
        "example.com",
        "api.example.com",
        "a.b.example.com",
        "badexample.com",
    ];
    let matches = |pattern: &str| -> Vec<bool> {
        let pattern = HostPattern::parse(pattern).unwrap();
        hosts.iter().map(|host| pattern.matches(host)).collect()
    };
    assert_eq!(
        [
            matches("example.com"),
            matches("*.example.com"),
            matches("**.example.com")
        ],
        [
            [true, false, false, false],
            [false, true, true, false],
            [true, true, true, false],
        ]
    );
}

#[test]
fn deny_wins_and_an_exact_allow_is_marked() {
    let policy = policy(
        &["**.example.com", "api.example.com", "127.0.0.1"],
        &["evil.example.com"],
    );
    assert_eq!(
        [
            "EVIL.example.com.",
            "api.example.com",
            "www.example.com",
            "[127.0.0.1]",
            "other.org",
        ]
        .map(|host| policy.verdict(host)),
        [
            HostVerdict::Denied,
            HostVerdict::Allowed { exact: true },
            HostVerdict::Allowed { exact: false },
            HostVerdict::Allowed { exact: true },
            HostVerdict::Unlisted,
        ]
    );
    // A bad entry is reported and left out.
    let (_, errors) = HostPolicy::from_lists(&strings(&["ok.com", "*"]), &strings(&["a b"]));
    assert_eq!(errors.len(), 2);
}

#[test]
fn local_addresses_are_recognized() {
    let local: Vec<bool> = [
        "127.0.0.1",
        "10.1.2.3",
        "192.168.0.1",
        "169.254.1.1",
        "100.64.0.1",
        "::1",
        "fd00::1",
        "fe80::1",
        "::ffff:127.0.0.1",
        "93.184.216.34",
        "2606:4700::1",
    ]
    .into_iter()
    .map(|ip| is_local_address(ip.parse().unwrap()))
    .collect();
    assert_eq!(
        local,
        vec![
            true, true, true, true, true, true, true, true, true, false, false
        ]
    );
}

#[test]
fn request_heads_parse_into_destinations() {
    let destination = |head: &str| RequestHead::parse(head).and_then(|head| head.destination());
    assert_eq!(
        [
            destination("CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443"),
            destination("CONNECT [::1]:8443 HTTP/1.1"),
            destination("GET http://Example.com/a/b?c=d HTTP/1.1"),
            destination("GET http://example.com:8080?q HTTP/1.0"),
            destination("GET /index.html HTTP/1.1"),
            destination("GET https://example.com/ HTTP/1.1"),
            destination("CONNECT example.com HTTP/1.1"),
            destination("GET http://example.com/ HTTP/2"),
        ],
        [
            Some(Destination::Tunnel {
                host: "example.com".to_string(),
                port: 443
            }),
            Some(Destination::Tunnel {
                host: "::1".to_string(),
                port: 8443
            }),
            Some(Destination::Forward {
                host: "Example.com".to_string(),
                port: 80,
                path: "/a/b?c=d".to_string()
            }),
            Some(Destination::Forward {
                host: "example.com".to_string(),
                port: 8080,
                path: "/?q".to_string()
            }),
            None,
            None,
            None,
            None,
        ]
    );
    assert_eq!(split_authority("host:0", None), None);
    assert_eq!(split_authority("[::1]x", Some(80)), None);
}

#[test]
fn the_child_env_points_every_client_at_the_proxy() {
    let env: std::collections::BTreeMap<&str, String> = child_env(41234).into_iter().collect();
    assert_eq!(
        [
            "HTTP_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "NO_PROXY",
            "no_proxy",
            "NODE_USE_ENV_PROXY"
        ]
        .map(|key| env.get(key).cloned()),
        [
            Some("http://127.0.0.1:41234".to_string()),
            Some("http://127.0.0.1:41234".to_string()),
            Some("socks5h://127.0.0.1:41234".to_string()),
            Some(String::new()),
            Some(String::new()),
            Some("1".to_string()),
        ]
    );
}

#[test]
fn connect_tunnels_to_an_allowed_host_and_refuses_the_rest() {
    let (_server, port) = echo_server();
    let proxy = NetProxy::start(policy(&["127.0.0.1"], &["localhost"]), None).unwrap();

    let mut allowed = connect(&proxy);
    let (status, _) = http_connect(&mut allowed, &format!("127.0.0.1:{port}"));
    assert_eq!(status, "HTTP/1.1 200 Connection Established");
    assert_eq!(echo_round_trip(&mut allowed), "ping");

    let mut unlisted = connect(&proxy);
    let (status, headers) = http_connect(&mut unlisted, &format!("[::1]:{port}"));
    assert_eq!(
        (status.as_str(), proxy_error(&headers).as_deref()),
        ("HTTP/1.1 403 Forbidden", Some("blocked-by-allowlist"))
    );

    let mut denied = connect(&proxy);
    let (status, headers) = http_connect(&mut denied, &format!("localhost:{port}"));
    assert_eq!(
        (status.as_str(), proxy_error(&headers).as_deref()),
        ("HTTP/1.1 403 Forbidden", Some("blocked-by-denylist"))
    );
}

#[test]
fn a_wildcard_allow_never_reaches_a_local_address() {
    let (_server, port) = echo_server();
    // `**.localhost` covers `localhost` itself, which resolves to loopback.
    let proxy = NetProxy::start(policy(&["**.localhost"], &[]), None).unwrap();
    let mut stream = connect(&proxy);
    let (status, headers) = http_connect(&mut stream, &format!("localhost:{port}"));
    assert_eq!(
        (status.as_str(), proxy_error(&headers).as_deref()),
        ("HTTP/1.1 403 Forbidden", Some("blocked-by-policy"))
    );
}

#[test]
fn a_plain_http_request_is_forwarded_in_origin_form_on_its_own_connection() {
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = upstream.local_addr().unwrap().port();
    let received: Arc<Mutex<String>> = Arc::default();
    let serving = upstream.try_clone().unwrap();
    let record = Arc::clone(&received);
    let server = std::thread::spawn(move || {
        let (stream, _) = serving.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            head.push_str(&line);
        }
        *record.lock().unwrap() = head;
        let mut stream = stream;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi")
            .unwrap();
        stream.shutdown(Shutdown::Both).unwrap();
    });
    let proxy = NetProxy::start(policy(&["127.0.0.1"], &[]), None).unwrap();
    let mut client = connect(&proxy);
    write!(
        client,
        "GET http://127.0.0.1:{port}/a?b=c HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
         Proxy-Connection: keep-alive\r\nAccept: */*\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    server.join().unwrap();
    assert_eq!(
        (received.lock().unwrap().as_str(), response.as_str()),
        (
            format!(
                "GET /a?b=c HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: */*\r\n\
                 Connection: close\r\n"
            )
            .as_str(),
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi"
        )
    );
}

/// SOCKS5: greeting, then a `CONNECT` by name; the reply code.
fn socks_connect(stream: &mut TcpStream, host: &str, port: u16) -> u8 {
    stream.write_all(&[0x05, 0x01, 0x00]).unwrap();
    let mut greeting = [0u8; 2];
    stream.read_exact(&mut greeting).unwrap();
    assert_eq!(greeting, [0x05, 0x00]);
    let mut request = vec![0x05, 0x01, 0x00, 0x03, u8::try_from(host.len()).unwrap()];
    request.extend_from_slice(host.as_bytes());
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).unwrap();
    let mut reply = [0u8; 10];
    stream.read_exact(&mut reply).unwrap();
    reply[1]
}

#[test]
fn socks5_connects_an_allowed_host_and_refuses_the_rest() {
    let (_server, port) = echo_server();
    let proxy = NetProxy::start(policy(&["127.0.0.1"], &[]), None).unwrap();
    let mut allowed = connect(&proxy);
    assert_eq!(
        socks_connect(&mut allowed, "127.0.0.1", port),
        socks5::REPLY_SUCCEEDED
    );
    assert_eq!(echo_round_trip(&mut allowed), "ping");
    let mut refused = connect(&proxy);
    assert_eq!(
        socks_connect(&mut refused, "localhost", port),
        socks5::REPLY_NOT_ALLOWED
    );
    // A UDP ASSOCIATE is not served.
    let mut udp = connect(&proxy);
    udp.write_all(&[0x05, 0x01, 0x00]).unwrap();
    let mut greeting = [0u8; 2];
    udp.read_exact(&mut greeting).unwrap();
    udp.write_all(&[0x05, 0x03, 0x00, 0x01, 127, 0, 0, 1, 0, 53])
        .unwrap();
    let mut reply = [0u8; 10];
    udp.read_exact(&mut reply).unwrap();
    assert_eq!(reply[1], socks5::REPLY_COMMAND_NOT_SUPPORTED);
}

#[test]
fn an_unlisted_host_is_asked_once_for_a_session_and_each_time_for_once() {
    let (_server, port) = echo_server();
    let asked: Arc<Mutex<Vec<ApprovalRequest>>> = Arc::default();
    let answers: Arc<Mutex<Vec<Approval>>> = Arc::new(Mutex::new(vec![
        Approval::Deny("the user refused it".to_string()),
        Approval::Once,
        Approval::Session,
    ]));
    let approver: Approver = {
        let asked = Arc::clone(&asked);
        let answers = Arc::clone(&answers);
        Arc::new(move |request: &ApprovalRequest| {
            asked.lock().unwrap().push(request.clone());
            answers.lock().unwrap().remove(0)
        })
    };
    let proxy = NetProxy::start(policy(&[], &["::1"]), Some(approver)).unwrap();
    let target = format!("LocalHost:{port}");
    let mut statuses = Vec::new();
    for _ in 0..4 {
        let mut stream = connect(&proxy);
        let (status, headers) = http_connect(&mut stream, &target);
        if status.ends_with("200 Connection Established") {
            assert_eq!(echo_round_trip(&mut stream), "ping");
        }
        statuses.push((status, proxy_error(&headers)));
    }
    // A denied host is never asked about.
    let mut denied = connect(&proxy);
    let (status, _) = http_connect(&mut denied, &format!("[::1]:{port}"));
    assert_eq!(status, "HTTP/1.1 403 Forbidden");
    let ok = ("HTTP/1.1 200 Connection Established".to_string(), None);
    assert_eq!(
        statuses,
        vec![
            (
                "HTTP/1.1 403 Forbidden".to_string(),
                Some("blocked-by-allowlist".to_string())
            ),
            ok.clone(),
            ok.clone(),
            ok,
        ]
    );
    let request = ApprovalRequest {
        host: "localhost".to_string(),
        port,
        protocol: ProxyProtocol::HttpConnect,
    };
    // Deny, once, session; the fourth connection rides the session answer.
    assert_eq!(*asked.lock().unwrap(), vec![request; 3]);
    assert_eq!(proxy.session_hosts(), vec!["localhost".to_string()]);
}

#[test]
fn concurrent_connections_to_one_host_share_one_question() {
    let (_server, port) = echo_server();
    let calls = Arc::new(AtomicUsize::new(0));
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Mutex::new(released);
    let approver: Approver = {
        let calls = Arc::clone(&calls);
        Arc::new(move |_: &ApprovalRequest| {
            calls.fetch_add(1, Ordering::SeqCst);
            released.lock().unwrap().recv().unwrap();
            Approval::Once
        })
    };
    let proxy = Arc::new(NetProxy::start(policy(&[], &[]), Some(approver)).unwrap());
    let clients: Vec<_> = (0..3)
        .map(|_| {
            let proxy = Arc::clone(&proxy);
            std::thread::spawn(move || {
                let mut stream = connect(&proxy);
                http_connect(&mut stream, &format!("localhost:{port}")).0
            })
        })
        .collect();
    // Wait until all three connections hold the one pending question (the
    // map's handle plus one per connection).
    let holders = || {
        proxy
            .shared
            .pending
            .lock()
            .unwrap()
            .get("localhost")
            .map_or(0, Arc::strong_count)
    };
    while holders() < 4 {
        std::thread::yield_now();
    }
    release.send(()).unwrap();
    let statuses: Vec<String> = clients
        .into_iter()
        .map(|client| client.join().unwrap())
        .collect();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        statuses
            .iter()
            .all(|status| status == "HTTP/1.1 200 Connection Established"),
        "{statuses:?}"
    );
}

#[test]
fn a_request_that_is_not_a_proxy_request_gets_400() {
    let proxy = NetProxy::start(policy(&[], &[]), None).unwrap();
    let mut stream = connect(&proxy);
    stream
        .write_all(b"GET /index.html HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let (status, _) = read_response_head(&mut stream);
    assert_eq!(status, "HTTP/1.1 400 Bad Request");
}
