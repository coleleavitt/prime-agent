//! Confirmations: a feature review that answers [`super::FeatureVerdict::Ask`]
//! puts the question to the user through the session's confirmation
//! surface. The daemon worker registers a surface for its session; print
//! mode registers none, so there an `Ask` is refused at once. Pending
//! questions are published as the [`CONFIRMATION_FEATURE`] status, which a
//! client renders as a yes/no prompt (a client attaching later sees it on
//! the roster summary) and answers with the daemon's
//! `answer_feature_confirmation` command ([`answer_confirmation`]).
//!
//! A question may offer to remember the answer ([`confirm_offering`]): the
//! request carries the offer's label (a permission rule, say), a client
//! shows a third choice for it, and an answer that takes it ends the
//! question as [`ConfirmationAnswer::AllowedAlways`]; what remembering means
//! is the asker's business.
//!
//! The same surface carries structured questions ([`super::question`]):
//! they wait in the same per-session queue, publish under the status's
//! `questions` key, and are answered by the same command with an `answer`
//! object.
//!
//! A session may route its confirmations elsewhere ([`route_confirmations`]):
//! a fork child's go to its parent's user (Claude Code's `bubble` permission
//! mode), published on the parent's surface with the asking agent named
//! ([`ConfirmationRequest::agent`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::oneshot;

use super::FeatureFuture;
use super::question::QuestionRequest;
use super::status::{FeatureStatus, publish_feature_status};

/// The feature status pending confirmations publish under.
pub const CONFIRMATION_FEATURE: &str = "confirmation";

/// How long an action waits for the user before it is refused: the agent
/// is blocked meanwhile, and a session nobody watches must not hang.
pub const CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(300);

/// One question to the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmationRequest {
    /// Unique within the process; the answer names it.
    pub id: String,
    /// What would run: the tool and its arguments, or a `bash.run`'s
    /// command.
    pub action: String,
    /// Why the user is asked: the asking features' reasons.
    pub reason: String,
    /// What allowing it for good would remember (a permission rule, say);
    /// `None` when the asker offers only yes or no.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remember: Option<String>,
    /// The agent asking, when it is not the session that publishes the
    /// question: a fork child whose question went to its parent's user.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

/// How a confirmation ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmationAnswer {
    Allowed,
    /// Allowed, and the user took the question's offer to remember it
    /// ([`ConfirmationRequest::remember`]); only a question that offered it
    /// ends this way.
    AllowedAlways,
    Denied,
    /// The session has no confirmation surface (print mode), or it was
    /// withdrawn while the question was pending.
    Unavailable,
    /// Nobody answered within the timeout.
    TimedOut(Duration),
    /// A feature answered for the user and refused it (a permission
    /// request reviewer, see [`super::register_permission_reviewer`]), with
    /// the reason the model reads.
    Refused(String),
}

/// The user's answer to one pending item.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Answer {
    Deny,
    Allow,
    AllowAlways,
    /// A structured question's answer object.
    Respond(serde_json::Value),
}

/// One pending item: a yes/no confirmation or a structured question.
#[derive(Debug, Clone)]
pub(super) enum PendingRequest {
    Confirmation(ConfirmationRequest),
    Question(QuestionRequest),
}

impl PendingRequest {
    fn id(&self) -> &str {
        match self {
            PendingRequest::Confirmation(request) => &request.id,
            PendingRequest::Question(request) => &request.id,
        }
    }

    /// The session's status line while this item is the oldest pending.
    fn line(&self) -> String {
        match self {
            PendingRequest::Confirmation(request) => match &request.agent {
                Some(agent) => format!(
                    "waiting for your confirmation ({agent}): {}",
                    request.action
                ),
                None => format!("waiting for your confirmation: {}", request.action),
            },
            PendingRequest::Question(request) => request.line.clone(),
        }
    }
}

struct Pending {
    request: PendingRequest,
    answer: oneshot::Sender<Answer>,
}

#[derive(Default)]
struct SessionConfirmations {
    /// Registered surfaces; questions are asked only while one is.
    surfaces: usize,
    /// Pending questions, oldest first.
    pending: Vec<Pending>,
}

type Sessions = Mutex<HashMap<String, SessionConfirmations>>;

fn sessions() -> &'static Sessions {
    static SESSIONS: OnceLock<Sessions> = OnceLock::new();
    SESSIONS.get_or_init(Sessions::default)
}

fn lock() -> std::sync::MutexGuard<'static, HashMap<String, SessionConfirmations>> {
    sessions().lock().unwrap_or_else(PoisonError::into_inner)
}

/// Publish `session_id`'s pending questions. Called with the registry lock
/// held, so concurrent changes publish in the order they were made.
fn publish(session_id: &str, session: Option<&SessionConfirmations>) {
    let pending: &[Pending] = session.map_or(&[], |session| session.pending.as_slice());
    let confirmations: Vec<&ConfirmationRequest> = pending
        .iter()
        .filter_map(|pending| match &pending.request {
            PendingRequest::Confirmation(request) => Some(request),
            PendingRequest::Question(_) => None,
        })
        .collect();
    let questions: Vec<&QuestionRequest> = pending
        .iter()
        .filter_map(|pending| match &pending.request {
            PendingRequest::Question(request) => Some(request),
            PendingRequest::Confirmation(_) => None,
        })
        .collect();
    let line = pending.first().map(|pending| pending.request.line());
    publish_feature_status(
        session_id,
        FeatureStatus {
            feature: CONFIRMATION_FEATURE.to_string(),
            line,
            status: serde_json::json!({ "confirmations": confirmations, "questions": questions }),
        },
    );
}

/// A session's confirmation surface, registered while the guard lives.
/// Dropping the last one withdraws the session's pending questions, which
/// end as [`ConfirmationAnswer::Unavailable`].
#[must_use = "the surface is withdrawn when the guard drops"]
pub struct ConfirmationSurface {
    session_id: String,
}

impl std::fmt::Debug for ConfirmationSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfirmationSurface")
            .field("session_id", &self.session_id)
            .finish()
    }
}

impl Drop for ConfirmationSurface {
    fn drop(&mut self) {
        let mut sessions = lock();
        let Some(session) = sessions.get_mut(&self.session_id) else {
            return;
        };
        session.surfaces = session.surfaces.saturating_sub(1);
        if session.surfaces == 0 {
            let withdrawn = sessions.remove(&self.session_id);
            if withdrawn.is_some_and(|session| !session.pending.is_empty()) {
                publish(&self.session_id, None);
            }
        }
    }
}

/// Let `session_id`'s features ask the user while the returned guard lives
/// (the embedding has a client surface that renders the questions).
pub fn register_confirmation_surface(session_id: &str) -> ConfirmationSurface {
    lock().entry(session_id.to_string()).or_default().surfaces += 1;
    ConfirmationSurface {
        session_id: session_id.to_string(),
    }
}

/// Where a session's confirmations go instead of its own surface (a fork
/// child's: its parent's user). Called with the question and the time left
/// to answer it; `None` means the target could not be reached, and the
/// question falls back to the session's own surface with the time left.
pub type ConfirmationRouteFn = Arc<
    dyn Fn(ConfirmationRequest, Duration) -> FeatureFuture<Option<ConfirmationAnswer>>
        + Send
        + Sync,
>;

type Routes = Mutex<HashMap<String, Weak<ConfirmationRouteInner>>>;

/// The registered route; the registry holds it weakly, the guard strongly.
struct ConfirmationRouteInner {
    route: ConfirmationRouteFn,
}

fn routes() -> &'static Routes {
    static ROUTES: OnceLock<Routes> = OnceLock::new();
    ROUTES.get_or_init(Routes::default)
}

/// A session's confirmation route, registered while the guard lives
/// ([`route_confirmations`]).
#[must_use = "the route is withdrawn when the guard drops"]
pub struct ConfirmationRoute {
    session_id: String,
    inner: Arc<ConfirmationRouteInner>,
}

impl std::fmt::Debug for ConfirmationRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfirmationRoute")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl Drop for ConfirmationRoute {
    fn drop(&mut self) {
        let mut routes = routes().lock().unwrap_or_else(PoisonError::into_inner);
        // A later registration replaced this one: leave it.
        let ours = routes
            .get(&self.session_id)
            .is_some_and(|held| std::ptr::eq(held.as_ptr(), Arc::as_ptr(&self.inner)));
        if ours {
            routes.remove(&self.session_id);
        }
    }
}

/// Send `session_id`'s confirmations to `route` instead of its own surface
/// while the returned guard lives; replaces an earlier route. The session's
/// permission reviewer still answers first ([`confirm_offering`]).
pub fn route_confirmations(session_id: &str, route: ConfirmationRouteFn) -> ConfirmationRoute {
    let inner = Arc::new(ConfirmationRouteInner { route });
    routes()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(session_id.to_string(), Arc::downgrade(&inner));
    ConfirmationRoute {
        session_id: session_id.to_string(),
        inner,
    }
}

fn route_of(session_id: &str) -> Option<Arc<ConfirmationRouteInner>> {
    routes()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(session_id)
        .and_then(Weak::upgrade)
}

/// Withdraws a pending question when its asker stops waiting (answered,
/// timed out, or the action was aborted and the future dropped).
struct Withdraw<'a> {
    session_id: &'a str,
    id: String,
}

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        let mut sessions = lock();
        let Some(session) = sessions.get_mut(self.session_id) else {
            return;
        };
        let before = session.pending.len();
        session
            .pending
            .retain(|pending| pending.request.id() != self.id);
        if session.pending.len() != before {
            publish(self.session_id, Some(session));
        }
    }
}

/// A fresh id for a pending item (`<prefix>-<n>`, unique in the process).
pub(super) fn next_pending_id(prefix: &str) -> String {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    format!("{prefix}-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

/// How waiting for a pending item ended without an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unanswered {
    /// No surface (print mode), or it was withdrawn meanwhile.
    Unavailable,
    TimedOut(Duration),
}

/// Queue `request` on `session_id`'s surface and wait for its answer, up to
/// `timeout` (`None` waits until it is answered, the surface goes, or the
/// asker stops waiting).
pub(super) async fn ask_pending(
    session_id: &str,
    request: PendingRequest,
    timeout: Option<Duration>,
) -> Result<Answer, Unanswered> {
    let id = request.id().to_string();
    let (answer, answered) = oneshot::channel();
    {
        let mut sessions = lock();
        let Some(session) = sessions
            .get_mut(session_id)
            .filter(|session| session.surfaces > 0)
        else {
            return Err(Unanswered::Unavailable);
        };
        session.pending.push(Pending { request, answer });
        publish(session_id, Some(session));
    }
    let _withdraw = Withdraw { session_id, id };
    let answered = match timeout {
        Some(timeout) => match tokio::time::timeout(timeout, answered).await {
            Ok(answered) => answered,
            Err(_) => return Err(Unanswered::TimedOut(timeout)),
        },
        None => answered.await,
    };
    answered.map_err(|_| Unanswered::Unavailable)
}

/// Ask the user whether `action` may run, because of `reason`, and wait up
/// to `timeout` for the answer.
pub async fn confirm(
    session_id: &str,
    action: &str,
    reason: &str,
    timeout: Duration,
) -> ConfirmationAnswer {
    confirm_offering(session_id, action, reason, None, timeout).await
}

/// [`confirm`], offering to remember the answer as `remember` (shown to the
/// user as a third choice): taking it ends the question as
/// [`ConfirmationAnswer::AllowedAlways`].
pub async fn confirm_offering(
    session_id: &str,
    action: &str,
    reason: &str,
    remember: Option<&str>,
    timeout: Duration,
) -> ConfirmationAnswer {
    // A tool call's or host request's question may be answered by the
    // session's permission reviewer before the user is asked.
    match super::permission_request::review(session_id, action, reason, remember).await {
        Some(super::PermissionReview::Allow) => return ConfirmationAnswer::Allowed,
        Some(super::PermissionReview::Deny(reason)) => return ConfirmationAnswer::Refused(reason),
        None => {}
    }
    let request = ConfirmationRequest {
        id: next_pending_id("confirm"),
        action: action.to_string(),
        reason: reason.to_string(),
        remember: remember.map(str::to_string),
        agent: None,
    };
    route_or_ask(session_id, request, timeout).await
}

/// Put `request`, a question already reviewed where it was asked (a fork
/// child's, bubbled up), to `session_id`'s user: through `session_id`'s own
/// route when it has one, else on its surface. It gets a fresh id here, as
/// ids are unique only within the process that made them.
pub async fn ask_confirmation(
    session_id: &str,
    mut request: ConfirmationRequest,
    timeout: Duration,
) -> ConfirmationAnswer {
    request.id = next_pending_id("confirm");
    route_or_ask(session_id, request, timeout).await
}

/// The session's route, else (or when the route cannot reach its target)
/// the session's own surface.
async fn route_or_ask(
    session_id: &str,
    request: ConfirmationRequest,
    timeout: Duration,
) -> ConfirmationAnswer {
    let started = Instant::now();
    if let Some(route) = route_of(session_id) {
        if let Some(answer) = (route.route)(request.clone(), timeout).await {
            return answer;
        }
        tracing::debug!(
            target: "pa_core::features",
            session_id,
            "confirmation route unreachable; asking on the session's own surface"
        );
    }
    let left = timeout.saturating_sub(started.elapsed());
    match ask_pending(
        session_id,
        PendingRequest::Confirmation(request),
        Some(left),
    )
    .await
    {
        Ok(Answer::Allow | Answer::Respond(_)) => ConfirmationAnswer::Allowed,
        Ok(Answer::AllowAlways) => ConfirmationAnswer::AllowedAlways,
        Ok(Answer::Deny) => ConfirmationAnswer::Denied,
        Err(Unanswered::Unavailable) => ConfirmationAnswer::Unavailable,
        Err(Unanswered::TimedOut(_)) => ConfirmationAnswer::TimedOut(timeout),
    }
}

/// Answer `session_id`'s pending question `id`; `false` when no such
/// question is pending (already answered, timed out, or withdrawn).
#[must_use = "`false` means the question was no longer pending"]
pub fn answer_confirmation(session_id: &str, id: &str, allow: bool) -> bool {
    answer_confirmation_remembering(session_id, id, allow, false)
}

/// [`answer_confirmation`], taking the question's offer to remember the
/// answer when `remember` (and `allow`) is set; a question without an offer
/// is plainly allowed.
#[must_use = "`false` means the question was no longer pending"]
pub fn answer_confirmation_remembering(
    session_id: &str,
    id: &str,
    allow: bool,
    remember: bool,
) -> bool {
    answer_pending(session_id, id, allow, remember, None)
}

/// Answer `session_id`'s pending item `id`, a confirmation or a structured
/// question: `allow: false` refuses a confirmation and declines a question;
/// `allow: true` allows a confirmation (remembering it when `remember` and
/// the question offered it) and answers a question with `answer` (an empty
/// object when absent). `false` when no such item is pending.
#[must_use = "`false` means the item was no longer pending"]
pub fn answer_pending(
    session_id: &str,
    id: &str,
    allow: bool,
    remember: bool,
    answer: Option<serde_json::Value>,
) -> bool {
    let mut sessions = lock();
    let Some(session) = sessions.get_mut(session_id) else {
        return false;
    };
    let Some(index) = session
        .pending
        .iter()
        .position(|pending| pending.request.id() == id)
    else {
        return false;
    };
    let pending = session.pending.remove(index);
    publish(session_id, Some(session));
    let answer = match (&pending.request, allow) {
        (_, false) => Answer::Deny,
        (PendingRequest::Confirmation(request), true) => {
            if remember && request.remember.is_some() {
                Answer::AllowAlways
            } else {
                Answer::Allow
            }
        }
        (PendingRequest::Question(_), true) => {
            Answer::Respond(answer.unwrap_or_else(|| serde_json::json!({})))
        }
    };
    // The asker may have stopped waiting a moment ago; the question is
    // answered either way.
    let _ = pending.answer.send(answer);
    true
}

/// `session_id`'s pending items, oldest first.
pub(super) fn pending_requests(session_id: &str) -> Vec<PendingRequest> {
    lock().get(session_id).map_or_else(Vec::new, |session| {
        session
            .pending
            .iter()
            .map(|pending| pending.request.clone())
            .collect()
    })
}

/// `session_id`'s pending confirmations, oldest first.
#[must_use]
pub fn pending_confirmations(session_id: &str) -> Vec<ConfirmationRequest> {
    pending_requests(session_id)
        .into_iter()
        .filter_map(|request| match request {
            PendingRequest::Confirmation(request) => Some(request),
            PendingRequest::Question(_) => None,
        })
        .collect()
}
