//! The keepalive's side of the request hooks and its sender thread: the
//! beta on a main-conversation request, the response's answer, one touch
//! (the store's current token for the login, Claude Code's headers), and
//! the thread that touches every interval while an entry is kept, parked
//! while none is.

use std::sync::Weak;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anthropic::claude_code::merge_anthropic_betas;
use pa_ai::request_hooks::OutgoingRequest;
use pa_ai::types::{Model, ProviderResponse};
use serde_json::json;

use super::{
    Armed,
    BETA,
    Config,
    OAUTH_BETA,
    Plan,
    RESPONSE_HEADER,
    TOUCH_PATH,
    TOUCH_TIMEOUT,
    TouchOutcome,
};
use crate::SharedStoreSource;
use crate::shape::{ShapeEnv, claude_code_headers};
use crate::source::block_on_own_runtime;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Whether a 400's body turns the keepalive beta down.
pub(crate) fn names_the_beta(body: &str) -> bool {
    body.contains(BETA) || body.contains("cache-keepalive") || body.contains("cache_keepalive")
}

impl SharedStoreSource {
    /// Ask for the keepalive on `request` when it qualifies (after pi's
    /// headers are set).
    pub(crate) fn prepare_cache_touch(&self, request: &mut OutgoingRequest<'_>) {
        let now = now_ms();
        let with_beta = self.cache_touch.wants_beta(
            request.source.origin,
            request.source.cache_retention,
            &Config::from_env(),
            now,
        );
        if with_beta {
            match request
                .headers
                .iter_mut()
                .find(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
            {
                Some((_, betas)) => *betas = merge_anthropic_betas(betas, &[BETA]),
                None => request
                    .headers
                    .push(("anthropic-beta".to_string(), BETA.to_string())),
            }
        }
        self.cache_touch.sent(request.source.origin, with_beta, now);
    }

    /// Read a response's keepalive answer for the login `account_id`.
    pub(crate) fn observe_cache_touch(
        &self,
        model: &Model,
        account_id: &str,
        response: &ProviderResponse,
    ) {
        if response.status >= 400 {
            return;
        }
        let header = |name: &str| {
            response
                .headers
                .iter()
                .find(|(known, _)| known.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        let armed = self.cache_touch.responded(
            account_id,
            &model.base_url,
            header(RESPONSE_HEADER),
            header("request-id").or_else(|| header("x-request-id")),
            now_ms(),
        );
        if armed {
            tracing::info!("cache keepalive: the server keeps this conversation's cache warm");
            self.start_cache_touch();
            if let Some(sender) = self.cache_touch_jobs.get() {
                let _ = sender.send(());
            }
        }
    }

    /// One touch of `armed` (blocking, bounded).
    pub(crate) fn touch_cache(&self, armed: &Armed) -> TouchOutcome {
        let Some((token, identity)) = self.prewarm_login(&armed.account_id) else {
            tracing::debug!("cache keepalive: the store has no token for the kept login");
            return TouchOutcome::Failed;
        };
        let body = json!({ "request_id": armed.request_id });
        let mut headers = claude_code_headers(
            &token,
            &body,
            &identity,
            &self.claude_code_version(),
            &ShapeEnv::from_env(),
            "",
            &uuid::Uuid::new_v4().to_string(),
            "auxiliary",
        );
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("anthropic-beta"));
        headers.push(("anthropic-beta".to_string(), format!("{OAUTH_BETA},{BETA}")));
        let url = format!("{}{TOUCH_PATH}", armed.base_url);
        let body_text = body.to_string();
        let sent = block_on_own_runtime(async move {
            let client = reqwest::Client::builder()
                .timeout(TOUCH_TIMEOUT)
                .build()
                .map_err(|error| error.to_string())?;
            let mut request = client.post(url).body(body_text);
            for (name, value) in headers {
                if name.eq_ignore_ascii_case("content-length") {
                    continue;
                }
                request = request.header(name, value);
            }
            let response = request.send().await.map_err(|error| error.to_string())?;
            let status = response.status().as_u16();
            let retry_after_ms = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<f64>().ok())
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                .and_then(|wait| i64::try_from(wait.as_millis()).ok());
            Ok::<_, String>((status, retry_after_ms))
        });
        match sent {
            Ok(Ok((status, retry_after_ms))) => {
                let outcome = TouchOutcome::of_status(status, retry_after_ms);
                if outcome == TouchOutcome::Renewed {
                    tracing::debug!("cache keepalive: touch ok");
                } else {
                    tracing::info!(status, ?outcome, "cache keepalive: touch failed");
                }
                outcome
            }
            Ok(Err(error)) => {
                tracing::debug!(error, "cache keepalive: the touch did not reach the server");
                TouchOutcome::Failed
            }
            Err(error) => {
                tracing::debug!(%error, "cache keepalive: the touch did not run");
                TouchOutcome::Failed
            }
        }
    }

    /// One sender step at `now`: `true` when nothing is kept (the thread
    /// may park).
    pub(crate) fn cache_touch_step(&self, config: &Config) -> bool {
        match self.cache_touch.plan(config, now_ms()) {
            Plan::Idle => true,
            Plan::Wait => false,
            Plan::Lapsed => {
                tracing::info!("cache keepalive: stopped (the kept entry lapsed)");
                true
            }
            Plan::Touch(armed) => {
                let outcome = self.touch_cache(&armed);
                self.cache_touch
                    .touched(&armed.request_id, outcome, config, now_ms());
                false
            }
        }
    }
}

/// The sender on the crate's own thread: a step every interval while an
/// entry is kept, parked while none is; an armed entry wakes it. It ends
/// with the source.
pub(crate) fn run(source: &Weak<SharedStoreSource>, wake_ups: &Receiver<()>) {
    let mut parked = true;
    loop {
        let interval =
            Duration::from_millis(u64::try_from(Config::from_env().interval_ms).unwrap_or(30_000));
        if parked {
            if wake_ups.recv().is_err() {
                return;
            }
            parked = false;
        }
        let deadline = Instant::now() + interval;
        match wake_ups.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(()) => continue,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let Some(source) = source.upgrade() else {
            return;
        };
        parked = source.cache_touch_step(&Config::from_env());
    }
}
