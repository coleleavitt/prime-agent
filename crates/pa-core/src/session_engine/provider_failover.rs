//! Provider failover: keeps a turn alive across configured providers serving the same model — a
//! spent per-provider retry budget re-routes to the next provider in catalog order; the decision
//! logic is pure, the caller owns the sleep/switch. Divergence (operator ruling 2026-09-23): retry
//! waits carry ±20% jitter (TS has none).

use std::future::Future;

use pa_agent::abort::AbortSignal;
use pa_agent::types::{AssistantMessage, StopReason};
use pa_types::ai::Model;

use super::auto_retry::{
    AuthRecoveryCallback,
    AutoRetryEvent,
    RetryStartReason,
    end_turn_on_auth_rejection,
    run_turn_with_auto_retry,
};
use super::provider_park::{ParkDecisionCallback, is_quota_block_failure};
use super::provider_retry::{
    ProviderRetryDelay,
    ProviderRetryPolicy,
    has_provider_stream_failure,
    is_agent_lifecycle_failure,
    is_context_overflow_failure,
    is_permanent_provider_failure_kind,
    is_unsupported_tool_failure,
    jittered_delay_ms,
    provider_retry_delay,
    provider_stream_failure_kind,
    provider_stream_failure_retry_after_ms,
    provider_stream_failure_status,
    retry_jitter_rand01,
};

/// Per-provider retry budget and backoff schedule (settings
/// `retry.failover`). With no failover candidate the TS quick-retry
/// policy alone governs the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFailoverPolicy {
    pub enabled: bool,
    pub max_retries: u32,
    /// First backoff delay (doubles each retry).
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

/// 3 retries per provider, 1s doubling backoff capped at 30s.
/// (SANCTIONED DIVERGENCE, operator ruling 2026-09-23 "30 retries is a
/// lot for provider failures": this was 5.)
pub const DEFAULT_PROVIDER_FAILOVER_POLICY: ProviderFailoverPolicy = ProviderFailoverPolicy {
    enabled: true,
    max_retries: 3,
    base_delay_ms: 1000,
    max_delay_ms: 30000,
};

/// The whole-episode retry ceiling (SANCTIONED DIVERGENCE, operator
/// ruling 2026-09-23): the band tops at 8, the same anchor as TS's own
/// provider-wait `maxParks: 8` — the chain gives up after 8 retries no
/// matter how many candidates remain.
pub const MAX_TOTAL_PROVIDER_RETRIES: u32 = 8;

fn per_provider_policy(
    failover: &ProviderFailoverPolicy,
    server_wait_cap_ms: u64,
) -> ProviderRetryPolicy {
    ProviderRetryPolicy {
        enabled: true,
        max_retries: failover.max_retries,
        base_delay_ms: failover.base_delay_ms,
        max_retry_delay_ms: server_wait_cap_ms,
        max_delay_ms: failover.max_delay_ms,
        // A spent per-provider ladder fails over to the next provider; the
        // failover loop never waits an outage out on one provider.
        connection_wait_ms: 0,
    }
}

/// Backoff delay before retry `attempt` (1-based) on one provider; a server-requested wait
/// (`Retry-After`) is honored like the TS quick-retry delay.
#[must_use]
pub fn failover_retry_delay(
    attempt: u32,
    retry_after_ms: Option<u64>,
    failover: &ProviderFailoverPolicy,
    server_wait_cap_ms: u64,
) -> ProviderRetryDelay {
    provider_retry_delay(
        attempt,
        retry_after_ms,
        &per_provider_policy(failover, server_wait_cap_ms),
    )
}

/// Drive one turn through the provider-failover chain. With failover disabled or no candidates this
/// is exactly [`run_turn_with_auto_retry`] under `quick_policy`; otherwise each provider gets
/// `failover.max_retries` quick retries, and a spent budget switches to the next candidate
/// immediately. `switch` re-binds the session to a provider; `restore` hands the primary back and
/// returns its `"provider/model-id"`; `auth_recovery` is the auth-retry seam.
///
/// # Errors
///
/// Returns the final attempt's error when every candidate exhausts its
/// budget, or a callback's error as it surfaces. An `attempt` that
/// errors outright propagates immediately, without spending budget.
#[expect(
    clippy::too_many_arguments,
    reason = "the failover loop takes each callback (attempt, emit, wait, switch, report) separately so callers pass closures, not a context type"
)]
pub async fn run_turn_with_provider_failover<A, AF, E, EF, W, WF, S, SF, R, RF>(
    quick_policy: &ProviderRetryPolicy,
    failover: &ProviderFailoverPolicy,
    candidates: &[Model],
    context_window: u64,
    signal: Option<&AbortSignal>,
    attempt: A,
    emit: E,
    wait: W,
    switch: S,
    restore: R,
    park: Option<ParkDecisionCallback<'_>>,
    auth_recovery: Option<AuthRecoveryCallback<'_>>,
) -> anyhow::Result<AssistantMessage>
where
    A: FnMut() -> AF,
    AF: Future<Output = anyhow::Result<AssistantMessage>>,
    E: FnMut(AutoRetryEvent) -> EF,
    EF: Future<Output = anyhow::Result<()>>,
    W: FnMut(std::time::Duration) -> WF,
    WF: Future<Output = bool>,
    S: FnMut(&Model) -> SF,
    SF: Future<Output = anyhow::Result<()>>,
    R: FnMut() -> RF,
    RF: Future<Output = anyhow::Result<Option<String>>>,
{
    run_turn_with_model_fallback(
        quick_policy,
        failover,
        candidates,
        &[],
        context_window,
        signal,
        attempt,
        emit,
        wait,
        switch,
        restore,
        park,
        auth_recovery,
    )
    .await
}

/// [`run_turn_with_provider_failover`] with an ordered cross-model fallback chain (settings
/// `fallbackModels`, upstream #1465) walked after the same-model providers. A model switch keeps
/// the conversation; each fallback model gets its own per-provider budget and its own
/// [`MAX_TOTAL_PROVIDER_RETRIES`] ceiling, a provider cooldown beyond the wait cap moves to the
/// next fallback model instead of giving up, and auth / invalid-request failures never walk the
/// fallback chain (they fail the same way on every model). A spent chain names every model it
/// tried with its failure class. An empty `fallback_models` is exactly
/// [`run_turn_with_provider_failover`].
///
/// # Errors
///
/// As [`run_turn_with_provider_failover`].
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "the fallback loop takes each callback separately, and its quick-retry, failover and fallback stages share one budget in one body"
)]
pub async fn run_turn_with_model_fallback<A, AF, E, EF, W, WF, S, SF, R, RF>(
    quick_policy: &ProviderRetryPolicy,
    failover: &ProviderFailoverPolicy,
    candidates: &[Model],
    fallback_models: &[Model],
    context_window: u64,
    signal: Option<&AbortSignal>,
    mut attempt: A,
    mut emit: E,
    mut wait: W,
    mut switch: S,
    mut restore: R,
    mut park: Option<ParkDecisionCallback<'_>>,
    mut auth_recovery: Option<AuthRecoveryCallback<'_>>,
) -> anyhow::Result<AssistantMessage>
where
    A: FnMut() -> AF,
    AF: Future<Output = anyhow::Result<AssistantMessage>>,
    E: FnMut(AutoRetryEvent) -> EF,
    EF: Future<Output = anyhow::Result<()>>,
    W: FnMut(std::time::Duration) -> WF,
    WF: Future<Output = bool>,
    S: FnMut(&Model) -> SF,
    SF: Future<Output = anyhow::Result<()>>,
    R: FnMut() -> RF,
    RF: Future<Output = anyhow::Result<Option<String>>>,
{
    // The walk order: the same-model providers, then the fallback models
    // (one entry per `provider/id`).
    let mut chain: Vec<&Model> = candidates.iter().collect();
    for fallback in fallback_models {
        if !chain
            .iter()
            .any(|entry| entry.provider == fallback.provider && entry.id == fallback.id)
        {
            chain.push(fallback);
        }
    }
    let fallback_start = candidates.len();
    if !failover.enabled || chain.is_empty() {
        // The pass-through moves the park seam: the loop below cannot
        // reach (and must not reborrow) it.
        return run_turn_with_auto_retry(
            quick_policy,
            context_window,
            signal,
            attempt,
            emit,
            wait,
            park,
            auth_recovery,
        )
        .await;
    }
    let mut total_retries = 0u32;
    let mut retries_on_provider = 0u32;
    // The episode ceiling's count: one model's provider walk (it restarts
    // when a fallback model takes over).
    let mut retries_on_model = 0u32;
    let mut candidate_index = 0usize;
    let mut switched = false;
    // Every model left behind, as `provider/model (failure class)`, once
    // the walk entered the fallback chain.
    let mut tried: Vec<String> = Vec::new();
    let mut on_fallback = false;
    'episode: loop {
        let message = attempt().await?;
        if message.stop_reason != StopReason::Error {
            if switched || total_retries > 0 {
                let restored_model = if switched { restore().await? } else { None };
                // An aborted retried attempt cancels the retry, as in
                // `run_turn_with_auto_retry`; like the cancelled wait below,
                // the restore is not announced as a recovery.
                let cancelled = message.stop_reason == StopReason::Aborted;
                emit(AutoRetryEvent::End {
                    success: !cancelled,
                    attempt: total_retries,
                    final_error: cancelled.then(|| "Retry cancelled".to_string()),
                    restored_model: restored_model.filter(|_| !cancelled),
                })
                .await?;
            }
            return Ok(message);
        }
        if signal.is_some_and(AbortSignal::is_aborted) {
            if switched {
                let _ = restore().await?;
            }
            return Ok(with_stop_reason_aborted(message));
        }
        // Permanent and deterministic failures never walk the chain: a
        // rejected request fails the same way on every provider.
        let non_retryable = is_agent_lifecycle_failure(&message)
            // A context overflow fails identically on every provider (TS
            // `_isRetryableError`): the recovery owns it.
            || is_context_overflow_failure(&message, context_window)
            || is_unsupported_tool_failure(&message)
            || is_permanent_provider_failure_kind(
                provider_stream_failure_kind(&message).as_deref(),
                total_retries,
                provider_stream_failure_status(&message),
            );
        if non_retryable {
            if switched {
                let _ = restore().await?;
            }
            // SANCTIONED DIVERGENCE (the 402 diagnosis, operator ruling):
            // a first-attempt provider failure still discloses at
            // attempt 0; the self-managed arms (overflow recovery,
            // lifecycle) stay silent.
            if total_retries > 0
                || (has_provider_stream_failure(&message)
                    && !is_context_overflow_failure(&message, context_window))
            {
                emit(AutoRetryEvent::End {
                    success: false,
                    attempt: total_retries,
                    final_error: Some(final_error_of(&message)),
                    restored_model: None,
                })
                .await?;
            }
            return Ok(message);
        }
        if let Some(message) = end_turn_on_auth_rejection(&message, auth_recovery.as_mut()).await {
            if switched {
                let _ = restore().await?;
            }
            emit(AutoRetryEvent::End {
                success: false,
                attempt: total_retries,
                final_error: Some(final_error_of(&message)),
                restored_model: None,
            })
            .await?;
            return Ok(message);
        }
        total_retries += 1;
        retries_on_provider += 1;
        retries_on_model += 1;
        // The next fallback model when this failure may hand the turn to
        // one: auth fails the same way on every model.
        let fallback_index = (provider_stream_failure_kind(&message).as_deref() != Some("auth"))
            .then_some(candidate_index.max(fallback_start))
            .filter(|index| *index < chain.len());
        // The whole-episode ceiling binds first: a long candidate chain
        // gives up here instead of stacking per-provider budgets — unless a
        // fallback model is left to take over.
        let next_index = if retries_on_model > MAX_TOTAL_PROVIDER_RETRIES {
            if let Some(index) = fallback_index {
                index
            } else {
                if switched {
                    let _ = restore().await?;
                }
                emit(AutoRetryEvent::End {
                    success: false,
                    attempt: total_retries - 1,
                    final_error: Some(chain_final_error(&tried, on_fallback, &message)),
                    restored_model: None,
                })
                .await?;
                return Ok(message);
            }
        } else if retries_on_provider > failover.max_retries {
            match chain.get(candidate_index) {
                Some(_) if candidate_index < fallback_start => candidate_index,
                Some(_) if fallback_index.is_some() => candidate_index,
                _ => {
                    if switched {
                        let _ = restore().await?;
                    }
                    emit(AutoRetryEvent::End {
                        success: false,
                        attempt: total_retries,
                        final_error: Some(chain_final_error(&tried, on_fallback, &message)),
                        restored_model: None,
                    })
                    .await?;
                    return Ok(message);
                }
            }
        } else {
            'pick: {
                let delay = failover_retry_delay(
                    retries_on_provider,
                    provider_stream_failure_retry_after_ms(&message),
                    failover,
                    quick_policy.max_retry_delay_ms,
                );
                let delay_ms = match delay {
                    // Jittered (SANCTIONED DIVERGENCE, operator ruling
                    // 2026-09-23): the jittered value is both waited and
                    // reported.
                    ProviderRetryDelay::Wait { delay_ms } => {
                        jittered_delay_ms(delay_ms, retry_jitter_rand01())
                    }
                    ProviderRetryDelay::ExceedsCap { retry_after_ms } => {
                        // A cooldown beyond the cap on a model with a fallback
                        // left: the next fallback model serves instead.
                        if let Some(index) = fallback_index {
                            break 'pick index;
                        }
                        if switched {
                            let _ = restore().await?;
                        }
                        // The give-up sentence here is the park's abort message
                        // (TS `reset-too-far`).
                        let abort = format!(
                            "Provider requested a {}s wait before retrying (above retry.provider.maxRetryDelayMs={}ms)",
                            retry_after_ms.div_ceil(1000),
                            quick_policy.max_retry_delay_ms,
                        );
                        // The park seam is a quota-failure seam: other
                        // server-requested waits keep the give-up.
                        let parked = if is_quota_block_failure(&message) {
                            match park.as_deref_mut() {
                                Some(park) => park(message.clone(), &abort).await,
                                None => None,
                            }
                        } else {
                            None
                        };
                        let final_error = match parked {
                            // The parked status replaces the give-up (TS
                            // `_finishQuotaParkedTurn`'s `finalError`).
                            Some(outcome) => outcome.status_message,
                            None => format!(
                                "{abort}: {}",
                                message.error_message.as_deref().unwrap_or("unknown error"),
                            ),
                        };
                        emit(AutoRetryEvent::End {
                            success: false,
                            attempt: total_retries - 1,
                            final_error: Some(final_error),
                            restored_model: None,
                        })
                        .await?;
                        return Ok(message);
                    }
                };
                emit(AutoRetryEvent::Start {
                    attempt: retries_on_provider,
                    max_attempts: failover.max_retries,
                    delay_ms,
                    error_message: final_error_of(&message),
                    reason: RetryStartReason::Quick,
                })
                .await?;
                if !wait(std::time::Duration::from_millis(delay_ms)).await {
                    if switched {
                        let _ = restore().await?;
                    }
                    emit(AutoRetryEvent::End {
                        success: false,
                        attempt: total_retries,
                        final_error: Some("Retry cancelled".to_string()),
                        restored_model: None,
                    })
                    .await?;
                    return Ok(with_stop_reason_aborted(message));
                }
                continue 'episode;
            }
        };
        let next = chain[next_index];
        if next_index >= fallback_start {
            // A fallback model takes over: the left model is recorded for
            // the exhaustion report and the ceiling restarts.
            on_fallback = true;
            retries_on_model = 0;
        }
        if on_fallback {
            tried.push(tried_model(&message));
        }
        candidate_index = next_index + 1;
        retries_on_provider = 0;
        let backup_model = format!("{}/{}", next.provider, next.id);
        switch(next).await?;
        switched = true;
        // The TS backup-model retry re-issues immediately (`delayMs: 0`).
        emit(AutoRetryEvent::Start {
            attempt: total_retries,
            max_attempts: failover.max_retries,
            delay_ms: 0,
            error_message: final_error_of(&message),
            reason: RetryStartReason::Backup { backup_model },
        })
        .await?;
    }
}

/// `provider/model (failure class)` for the fallback-exhaustion report.
fn tried_model(message: &AssistantMessage) -> String {
    let class = provider_stream_failure_kind(message).unwrap_or_else(|| "error".to_string());
    format!("{}/{} ({class})", message.provider, message.model)
}

/// The give-up text: the last error, or — once the walk entered the
/// fallback chain — every model tried with its failure class (upstream
/// #1465's terminal report).
fn chain_final_error(tried: &[String], on_fallback: bool, message: &AssistantMessage) -> String {
    if !on_fallback {
        return final_error_of(message);
    }
    let mut models = tried.to_vec();
    models.push(tried_model(message));
    format!(
        "All fallback models failed: {}. Last error: {}",
        models.join(", "),
        final_error_of(message)
    )
}

/// The user-visible error text of a failed turn.
fn final_error_of(message: &AssistantMessage) -> String {
    message
        .error_message
        .as_deref()
        .filter(|error| !error.is_empty())
        .unwrap_or("Unknown error")
        .to_string()
}

fn with_stop_reason_aborted(mut message: AssistantMessage) -> AssistantMessage {
    message.stop_reason = StopReason::Aborted;
    message
}
