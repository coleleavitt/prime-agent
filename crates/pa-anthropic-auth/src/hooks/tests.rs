//! The store in the provider's requests: a temporary store, a loopback
//! token endpoint and a mock Messages endpoint.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use anthropic::AccountStore;
use chrono::Duration;
use pa_types::sync::MutexExt;

use crate::SharedStoreSource;
use crate::test_support::*;

/// The store's source installed (credential source and request hooks) for
/// a provider id of the test's own.
fn install(provider: &str, source: &Arc<SharedStoreSource>) {
    pa_core::auth::install_credential_source(provider, source.clone());
    pa_ai::request_hooks::install_request_hooks(provider, "test", source.clone());
}

fn refresh_token_of(source: &SharedStoreSource, id: &str) -> Option<String> {
    AccountStore::load(source.store_path())
        .expect("the store")
        .get(id)
        .and_then(anthropic::Account::oauth)
        .map(|tokens| tokens.refresh.expose().to_string())
}

#[test]
fn a_401_is_retried_once_with_a_claimed_refresh() {
    let provider = "anthropic-hooks-401";
    let (token_url, token_hits) = token_endpoint(200, ROTATED);
    let (_home, source) = source_over(vec![row("recover", Duration::hours(2))], &token_url);
    install(provider, &source);
    let (base, requests) = messages_endpoint(vec![
        (401, Vec::new(), UNAUTHORIZED),
        (200, Vec::new(), OK_STREAM),
    ]);
    let served = pa_core::auth::ProviderCredentialSource::credential(source.as_ref())
        .expect("the store's token")
        .api_key;

    let message = complete(&messages_model(provider, &base), &served);

    assert_eq!(text_of(&message), "hello");
    assert_eq!(
        requests
            .lock_or_recover()
            .iter()
            .map(CapturedRequest::bearer)
            .collect::<Vec<_>>(),
        vec![served, ROTATED_ACCESS.to_string()]
    );
    assert_eq!(token_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        refresh_token_of(&source, "recover"),
        Some("sk-ant-ort01-rotated-rotated-rotated-00".to_string())
    );
    assert_eq!((source.usage().refreshed, source.usage().recovered), (1, 1));
}

const VERSION_GATE: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Claude Code 2.1.280 does not support this model; version 2.1.400 or newer is required. Run 'claude update', or update the Claude desktop app, then try again."}}"#;
const BAD_REQUEST: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages: at least one message is required"}}"#;

#[test]
fn a_version_gate_is_re_sent_once_claiming_the_required_version() {
    let provider = "anthropic-hooks-version-gate";
    let (token_url, _) = token_endpoint(200, ROTATED);
    let (_home, source) = source_over(vec![row("gated", Duration::hours(2))], &token_url);
    install(provider, &source);
    let (base, requests) = messages_endpoint(vec![
        (400, Vec::new(), VERSION_GATE),
        (400, Vec::new(), VERSION_GATE),
    ]);
    let served = pa_core::auth::ProviderCredentialSource::credential(source.as_ref())
        .expect("the store's token")
        .api_key;

    let message = complete(&messages_model(provider, &base), &served);

    assert_eq!(message.stop_reason, pa_ai::types::StopReason::Error);
    let requests = requests.lock_or_recover();
    let claimed: Vec<&str> = requests
        .iter()
        .map(|request| request.header("user-agent").unwrap_or_default())
        .collect();
    assert_eq!(claimed.len(), 2, "one re-send, then the gate is reported");
    assert!(claimed[0].starts_with(&format!(
        "claude-cli/{} ",
        anthropic::claude_version::CLAUDE_CODE_VERSION
    )));
    assert!(claimed[1].starts_with("claude-cli/2.1.400 "));
    assert_eq!(requests[1].bearer(), served);
}

#[test]
fn another_400_is_reported_without_a_re_send() {
    let provider = "anthropic-hooks-400";
    let (token_url, _) = token_endpoint(200, ROTATED);
    let (_home, source) = source_over(vec![row("bad", Duration::hours(2))], &token_url);
    install(provider, &source);
    let (base, requests) = messages_endpoint(vec![(400, Vec::new(), BAD_REQUEST)]);
    let served = pa_core::auth::ProviderCredentialSource::credential(source.as_ref())
        .expect("the store's token")
        .api_key;

    let message = complete(&messages_model(provider, &base), &served);

    assert_eq!(message.stop_reason, pa_ai::types::StopReason::Error);
    assert_eq!(requests.lock_or_recover().len(), 1);
}

#[test]
fn a_401_the_refresh_cannot_recover_is_reported() {
    let provider = "anthropic-hooks-401-dead";
    let (token_url, token_hits) = token_endpoint(400, INVALID_GRANT);
    let (_home, source) = source_over(vec![row("dead401", Duration::hours(2))], &token_url);
    install(provider, &source);
    let (base, requests) = messages_endpoint(vec![(401, Vec::new(), UNAUTHORIZED)]);
    let served = pa_core::auth::ProviderCredentialSource::credential(source.as_ref())
        .expect("the store's token")
        .api_key;

    let message = complete(&messages_model(provider, &base), &served);

    assert_eq!(message.stop_reason, pa_ai::types::StopReason::Error);
    assert_eq!(requests.lock_or_recover().len(), 1);
    assert_eq!(token_hits.load(Ordering::SeqCst), 1);
}

#[test]
fn a_401_on_a_revoked_login_moves_to_a_healthy_login() {
    let provider = "anthropic-hooks-401-revoked";
    let (token_url, presented) =
        token_endpoint_by_refresh(vec![(refresh_of("revoked401"), 400, INVALID_GRANT)]);
    let (_home, source) = source_over(
        vec![
            row("revoked401", Duration::hours(2)),
            row("healthy401", Duration::hours(2)),
        ],
        &token_url,
    );
    AccountStore::mutate(source.store_path(), |store| store.set_current("revoked401"))
        .expect("pin the login");
    install(provider, &source);
    let (base, requests) = messages_endpoint(vec![
        (401, Vec::new(), UNAUTHORIZED),
        (200, Vec::new(), OK_STREAM),
    ]);
    let served = pa_core::auth::ProviderCredentialSource::credential(source.as_ref())
        .expect("the store's token")
        .api_key;

    let message = complete(&messages_model(provider, &base), &served);

    // The revoked login's 401 is not the user's failure while another
    // login can serve: the request moves there, unrefreshed.
    assert_eq!(text_of(&message), "hello");
    assert_eq!(
        requests
            .lock_or_recover()
            .iter()
            .map(CapturedRequest::bearer)
            .collect::<Vec<_>>(),
        vec![access_of("revoked401"), access_of("healthy401")]
    );
    assert_eq!(*presented.lock_or_recover(), vec![refresh_of("revoked401")]);
    assert_eq!(source.usage().recovered, 1);
}

#[test]
fn a_token_another_process_rotated_is_replaced_before_the_send() {
    let provider = "anthropic-hooks-rotated";
    let (_home, source) = source_over(vec![row("peer", Duration::hours(2))], "http://127.0.0.1:9");
    install(provider, &source);
    let (base, requests) = messages_endpoint(vec![(200, Vec::new(), OK_STREAM)]);
    let served = pa_core::auth::ProviderCredentialSource::credential(source.as_ref())
        .expect("the store's token")
        .api_key;
    // Another process rotates the row.
    let mut rotated = row("peer", Duration::hours(8));
    if let anthropic::token::Credential::Oauth(tokens) = &mut rotated.credential {
        tokens.access = anthropic::token::AccessToken::new(ROTATED_ACCESS.to_string());
    }
    AccountStore::mutate(source.store_path(), |store| {
        store.upsert(rotated);
        Ok(())
    })
    .expect("rotate the row");

    let message = complete(&messages_model(provider, &base), &served);

    assert_eq!(text_of(&message), "hello");
    assert_eq!(
        requests
            .lock_or_recover()
            .iter()
            .map(CapturedRequest::bearer)
            .collect::<Vec<_>>(),
        vec![ROTATED_ACCESS.to_string()]
    );
}

#[test]
fn a_token_the_store_did_not_serve_is_left_alone() {
    let provider = "anthropic-hooks-foreign";
    let (token_url, token_hits) = token_endpoint(200, ROTATED);
    let (_home, source) = source_over(vec![row("foreign", Duration::hours(2))], &token_url);
    install(provider, &source);
    let (base, requests) = messages_endpoint(vec![(401, Vec::new(), UNAUTHORIZED)]);

    let message = complete(
        &messages_model(provider, &base),
        "sk-ant-oat01-runtime-key-not-the-store-0",
    );

    assert_eq!(message.stop_reason, pa_ai::types::StopReason::Error);
    assert_eq!(
        requests
            .lock_or_recover()
            .iter()
            .map(CapturedRequest::bearer)
            .collect::<Vec<_>>(),
        vec!["sk-ant-oat01-runtime-key-not-the-store-0".to_string()]
    );
    assert_eq!(token_hits.load(Ordering::SeqCst), 0);
}

/// The overnight shared-store bug: a tool that shares the store (Claude Code)
/// rotated a fresh token in, so the token this process presents is rejected
/// (401). Its own refresh cannot run - the endpoint is unreachable, standing in
/// for the store claim held by the other tool mid-refresh - so recovery falls
/// back to RE-READING the store, which already holds the peer's fresh token.
/// Before the fix this returned nothing and only a daemon restart recovered.
#[test]
fn a_401_recovers_by_re_reading_a_peer_rotated_token_when_refresh_cannot_run() {
    let (_home, source) = source_over(vec![row("stale", Duration::hours(2))], "http://127.0.0.1:9");
    let stale = access_of("stale");
    // A peer (Claude Code) rotates a fresh token into the shared store.
    let mut rotated = row("stale", Duration::hours(8));
    if let anthropic::token::Credential::Oauth(tokens) = &mut rotated.credential {
        tokens.access = anthropic::token::AccessToken::new(ROTATED_ACCESS.to_string());
    }
    AccountStore::mutate(source.store_path(), |store| {
        store.upsert(rotated);
        Ok(())
    })
    .expect("peer rotation");

    let model = messages_model("anthropic-reread", "http://127.0.0.1:9");
    let headers = std::collections::BTreeMap::new();
    let rejected = pa_ai::request_hooks::RejectedRequest {
        model: &model,
        api_key: &stale,
        rejection: pa_ai::request_hooks::Rejection::Unauthorized,
        status: 401,
        provider_error_type: Some("authentication_error"),
        headers: &headers,
        body: "OAuth access token has been revoked",
    };
    assert_eq!(
        source.recover_unauthorized(&rejected).as_deref(),
        Some(ROTATED_ACCESS),
        "re-read the peer-rotated store token"
    );
    assert_eq!(source.usage().recovered, 1);
}

/// The same path with nothing newer in the store recovers nothing (no endless
/// re-presentation of a token the store itself still holds as current).
#[test]
fn a_401_with_no_newer_store_token_does_not_recover() {
    let (_home, source) = source_over(
        vec![row("stale2", Duration::hours(2))],
        "http://127.0.0.1:9",
    );
    let stale = access_of("stale2");
    let model = messages_model("anthropic-reread-none", "http://127.0.0.1:9");
    let headers = std::collections::BTreeMap::new();
    let rejected = pa_ai::request_hooks::RejectedRequest {
        model: &model,
        api_key: &stale,
        rejection: pa_ai::request_hooks::Rejection::Unauthorized,
        status: 401,
        provider_error_type: Some("authentication_error"),
        headers: &headers,
        body: "OAuth access token has been revoked",
    };
    assert_eq!(
        source.recover_unauthorized(&rejected),
        None,
        "nothing newer in the store -> no recovery"
    );
}
