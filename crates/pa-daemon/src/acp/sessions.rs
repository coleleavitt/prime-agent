//! Session admission over the daemon-attached transport: `session/new`
//! (the connection's current daemon session), `session/list` (the saved
//! catalog as ACP `SessionInfo`), and `session/load` (a saved session bound
//! and its transcript replayed before the answer; upstream #1116, #1600,
//! #2804). One session per connection: both admissions share the slot.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pa_types::daemon::DaemonCommand;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use super::daemon::{
    DaemonAcpOptions,
    DaemonAcpState,
    DaemonBinding,
    DaemonLink,
    HostedSession,
    clear_connection_servers,
    fetch_rlm_children,
    release_session_input_pause,
    replace_connection_servers,
};
use super::meta::{self, PrimeAgentEventPhase, PrimeAgentSessionMeta};
use super::producer::{self, UpdateProducer};
use super::wire_config::{
    HostedConfig,
    fetch_available_models,
    fetch_connection_state,
    picker_options_from_state,
    state_context_window,
};
use super::wire_events::{self, WireMappingState};
use super::{jsonrpc, types};

/// What one admission binds: `session/new` hosts the connection's current
/// daemon session; `session/load` hosts a saved one whose transcript replays
/// before the response (ACP requires the history first).
enum Admission {
    New,
    Load {
        acp_session_id: String,
        messages: Vec<Value>,
        /// The bound session the connection leaves once this one is
        /// admitted; `None` when the load stays on the bound session.
        previous: Option<String>,
    },
}

/// The one-session slot: a second `session/new` or `session/load` while a
/// session is hosted, admitted, or closing is refused.
async fn reserve_session_slot(state: &Arc<Mutex<DaemonAcpState>>) -> bool {
    let mut guard = state.lock().await;
    if guard.session.is_some() || guard.session_new_in_flight || guard.session_close_done.is_some()
    {
        return false;
    }
    guard.session_new_in_flight = true;
    true
}

const ONE_SESSION_PER_CONNECTION: &str = "prime-agent ACP mode hosts one session per connection; start another prime-agent process for a second session";

/// The daemon session the connection currently hosts: the startup one until
/// a `session/load` binds another.
pub(super) async fn bound_daemon_session(
    state: &Arc<Mutex<DaemonAcpState>>,
    binding: &DaemonBinding,
) -> String {
    state
        .lock()
        .await
        .bound_daemon_session_id
        .clone()
        .unwrap_or_else(|| binding.active_session_id.clone())
}

/// Admit one session over the connection's current daemon session.
pub(super) async fn handle_session_new(
    id: Value,
    params: Value,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    options: &DaemonAcpOptions,
    binding: &DaemonBinding,
    tx: producer::FrameSink,
) {
    if !reserve_session_slot(state).await {
        let _ = tx.send(super::internal_error(&id, ONE_SESSION_PER_CONNECTION));
        return;
    }
    let params = types::NewSessionParams::parse(&params);
    let daemon_session_id = bound_daemon_session(state, binding).await;
    let _admitted = admit_session(
        AdmissionRequest {
            id,
            params,
            daemon_session_id,
            actual_cwd: options.actual_cwd.clone(),
            admission: Admission::New,
        },
        link,
        state,
        binding,
        tx,
    )
    .await;
}

/// `session/list` (ACP `ListSessionsRequest`): the saved top-level sessions,
/// newest first, optionally only those of one cwd, in pages of
/// [`SESSION_LIST_PAGE_SIZE`] behind an opaque offset cursor.
pub(super) async fn handle_session_list(
    id: Value,
    params: Value,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    binding: &DaemonBinding,
    tx: producer::FrameSink,
) {
    let invalid = |reason: &str| {
        jsonrpc::error_response(
            &id,
            jsonrpc::INVALID_PARAMS,
            "Invalid params",
            Some(&json!({ "reason": reason })),
        )
    };
    let offset = match params.get("cursor") {
        None | Some(Value::Null) => 0,
        Some(cursor) => {
            let Some(offset) = cursor
                .as_str()
                .and_then(|cursor| cursor.parse::<usize>().ok())
            else {
                let _ = tx.send(invalid("Invalid session/list cursor"));
                return;
            };
            offset
        }
    };
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty());
    let daemon_session_id = bound_daemon_session(state, binding).await;
    let rows = match saved_session_rows(link, &daemon_session_id).await {
        Ok(rows) => rows,
        Err(error) => {
            let _ = tx.send(super::internal_error(&id, &error.to_string()));
            return;
        }
    };
    // A session without messages has nothing to load (upstream #3845).
    let matching: Vec<&Value> = rows
        .iter()
        .filter(|row| {
            row.get("messageCount")
                .and_then(Value::as_u64)
                .is_some_and(|count| count > 0)
        })
        .filter(|row| {
            cwd.is_none_or(|cwd| {
                row.get("cwd")
                    .and_then(Value::as_str)
                    .is_some_and(|row_cwd| super::same_cwd(Path::new(cwd), Path::new(row_cwd)))
            })
        })
        .collect();
    let page: Vec<Value> = matching
        .iter()
        .skip(offset)
        .take(SESSION_LIST_PAGE_SIZE)
        .map(|row| acp_session_info(row))
        .collect();
    let next_offset = offset.saturating_add(page.len());
    let mut result = json!({ "sessions": page });
    if next_offset < matching.len() {
        result["nextCursor"] = json!(next_offset.to_string());
    }
    let _ = tx.send(jsonrpc::response(&id, &result));
}

/// The `session/list` page size (upstream #1116's).
const SESSION_LIST_PAGE_SIZE: usize = 50;

/// One saved-catalog row as ACP `SessionInfo`: the title is the session
/// name, else its first message; `updatedAt` the last activity.
fn acp_session_info(row: &Value) -> Value {
    let text = |key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let mut info = json!({
        "sessionId": text("id").unwrap_or_default(),
        "cwd": text("cwd").unwrap_or_default(),
    });
    if let Some(title) = text("name").or_else(|| text("firstMessage")) {
        info["title"] = json!(title);
    }
    if let Some(updated_at) = text("modified") {
        info["updatedAt"] = json!(updated_at);
    }
    info
}

/// The saved catalog's top-level sessions (`list_saved_sessions` on the
/// session's own session dir), newest first. RLM children (rows with a
/// parent) are the parent's internals, never an ACP session.
async fn saved_session_rows(
    link: &Arc<DaemonLink>,
    daemon_session_id: &str,
) -> anyhow::Result<Vec<Value>> {
    let response = link
        .request(DaemonCommand::ListSavedSessions {
            id: None,
            active_session_id: Some(daemon_session_id.to_string()),
            cwd: None,
            session_dir: None,
            scope: json!("all"),
            limit: None,
            cursor: None,
            rest: Map::default(),
        })
        .await?;
    if !response.success {
        anyhow::bail!(
            response
                .error
                .unwrap_or_else(|| "unknown error".to_string())
        );
    }
    let mut rows: Vec<Value> = response
        .data
        .and_then(|data| data.get("sessions").and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.get("parentSessionPath").is_none_or(Value::is_null))
        .collect();
    let modified = |row: &Value| {
        row.get("modified")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    rows.sort_by_key(|row| std::cmp::Reverse(modified(row)));
    Ok(rows)
}

/// `session/load`: bind the saved session the id names and replay its
/// transcript before answering. A session a live worker serves is attached
/// (one file, one worker); a dormant file opens in the connection's own
/// worker (`switch_session`, with the client's cwd). The cwd rules of
/// `session/new` apply to the loaded session's real cwd. The requested MCP
/// servers are checked before anything moves, and an attached session
/// becomes the connection's binding only once its admission succeeded
/// (upstream #3845): a failed load keeps the previous binding.
pub(super) async fn handle_session_load(
    id: Value,
    params: Value,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    options: &DaemonAcpOptions,
    binding: &DaemonBinding,
    tx: producer::FrameSink,
) {
    if !reserve_session_slot(state).await {
        let _ = tx.send(super::internal_error(&id, ONE_SESSION_PER_CONNECTION));
        return;
    }
    let params = types::LoadSessionParams::parse(&params);
    let loaded = match bind_saved_session(&params, link, state, binding).await {
        Ok(opened) => {
            admit_session(
                AdmissionRequest {
                    id,
                    params: params.admission(),
                    daemon_session_id: opened.daemon_session_id,
                    actual_cwd: opened
                        .actual_cwd
                        .unwrap_or_else(|| options.actual_cwd.clone()),
                    admission: Admission::Load {
                        acp_session_id: params.session_id,
                        messages: opened.messages,
                        previous: opened.previous,
                    },
                },
                link,
                state,
                binding,
                tx,
            )
            .await
        }
        Err(error) => {
            state.lock().await.session_new_in_flight = false;
            let _ = tx.send(match error {
                LoadError::UnknownSession => jsonrpc::error_response(
                    &id,
                    jsonrpc::INVALID_PARAMS,
                    "Invalid params",
                    Some(&json!({
                        "reason": format!("Unknown ACP session: {}", params.session_id)
                    })),
                ),
                LoadError::InvalidMcpServers(reason) => jsonrpc::error_response(
                    &id,
                    jsonrpc::INVALID_PARAMS,
                    "Invalid params",
                    Some(&json!({ "reason": reason })),
                ),
                LoadError::Daemon(error) => super::internal_error(&id, &format!("{error:#}")),
            });
            false
        }
    };
    if let Some(telemetry) = &options.telemetry {
        track_session_load(telemetry, loaded);
    }
}

/// `acp session load` (schema v4): the outcome only — never the session id,
/// its cwd, or its MCP servers.
pub(super) fn track_session_load(client: &pa_telemetry::TelemetryClient, loaded: bool) {
    let mut properties = pa_telemetry::base_properties("acp");
    properties.set(
        "outcome",
        serde_json::Value::from(if loaded { "loaded" } else { "failed" }),
    );
    client.track("acp session load", properties);
}

/// Why a `session/load` could not bind its session.
enum LoadError {
    /// No saved top-level session carries the id.
    UnknownSession,
    /// The requested MCP servers do not resolve against the session's cwd.
    InvalidMcpServers(String),
    Daemon(anyhow::Error),
}

impl From<anyhow::Error> for LoadError {
    fn from(error: anyhow::Error) -> Self {
        LoadError::Daemon(error)
    }
}

/// The saved session a `session/load` opened, not yet the binding.
struct OpenedSession {
    daemon_session_id: String,
    messages: Vec<Value>,
    /// The session's live cwd.
    actual_cwd: Option<PathBuf>,
    /// The bound daemon session the connection leaves once the attached
    /// one is admitted; `None` when the load stays on the bound session.
    previous: Option<String>,
}

/// Resolve the saved session, check the requested MCP servers against its
/// cwd, open it, and read its transcript. Attaching a session another
/// worker serves leaves the connection's binding as it is; the admission
/// rebinds. A failure after the attach detaches it again.
async fn bind_saved_session(
    params: &types::LoadSessionParams,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    binding: &DaemonBinding,
) -> Result<OpenedSession, LoadError> {
    if params.session_id.is_empty() {
        return Err(LoadError::UnknownSession);
    }
    let current = bound_daemon_session(state, binding).await;
    let rows = saved_session_rows(link, &current).await?;
    let Some(row) = rows
        .iter()
        .find(|row| row.get("id").and_then(Value::as_str) == Some(params.session_id.as_str()))
    else {
        return Err(LoadError::UnknownSession);
    };
    let Some(path) = row.get("path").and_then(Value::as_str).map(PathBuf::from) else {
        return Err(LoadError::UnknownSession);
    };
    let saved_cwd = row
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let live = live_session_for_file(link, &path).await?;
    let cwd_override = params.cwd.clone().filter(|cwd| !cwd.is_empty());
    // A dormant file opens with the client's cwd; a live session keeps its own.
    let mcp_cwd = match (&live, &cwd_override) {
        (None, Some(cwd)) => cwd.clone(),
        _ => saved_cwd,
    };
    let resolved = super::mcp::resolve_acp_mcp_servers(&params.mcp_servers, Path::new(&mcp_cwd))
        .map_err(LoadError::InvalidMcpServers)?;
    super::mcp::acp_mcp_tool_names(&resolved).map_err(|details| anyhow::anyhow!(details))?;
    let (daemon_session_id, previous) = match live {
        Some(live) if live == current => (current, None),
        Some(live) => {
            link.request_ok(DaemonCommand::Attach {
                id: None,
                active_session_id: live.clone(),
                client_id: None,
                capabilities: None,
                resume_cursor: None,
                telemetry_disabled: None,
                recovery_config: None,
                env: None,
                launch_env: None,
                rest: Map::default(),
            })
            .await?;
            (live, Some(current))
        }
        None => {
            link.request_ok(DaemonCommand::SwitchSession {
                id: None,
                active_session_id: current.clone(),
                session_path: path.to_string_lossy().to_string(),
                cwd_override,
                rest: Map::default(),
            })
            .await?;
            (current, None)
        }
    };
    let messages = match fetch_messages(link, &daemon_session_id).await {
        Ok(messages) => messages,
        Err(error) => {
            if previous.is_some() {
                detach_daemon_session(link, &daemon_session_id).await;
            }
            return Err(error.into());
        }
    };
    let actual_cwd = fetch_connection_state(link, &daemon_session_id)
        .await
        .and_then(|state| state.get("cwd").and_then(Value::as_str).map(PathBuf::from));
    Ok(OpenedSession {
        daemon_session_id,
        messages,
        actual_cwd,
        previous,
    })
}

/// Drop this connection's attachment to a daemon session (best-effort: the
/// link's drop detaches it anyway).
async fn detach_daemon_session(link: &Arc<DaemonLink>, daemon_session_id: &str) {
    let _ = link
        .request(DaemonCommand::Detach {
            id: None,
            active_session_id: Some(daemon_session_id.to_string()),
            rest: Map::default(),
        })
        .await;
}

/// The live daemon session serving `path`, if any (the supervisor's `list`,
/// owned sessions included, matched on the canonical session file).
async fn live_session_for_file(
    link: &Arc<DaemonLink>,
    path: &Path,
) -> anyhow::Result<Option<String>> {
    let response = link
        .request(DaemonCommand::List {
            id: None,
            all: None,
            cwd: None,
            session_dir: None,
            include_client_owned: Some(true),
            include_remote_mesh: None,
            rest: Map::default(),
        })
        .await?;
    if !response.success {
        anyhow::bail!(
            response
                .error
                .unwrap_or_else(|| "unknown error".to_string())
        );
    }
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let target = canonical(path);
    Ok(response
        .data
        .and_then(|data| data.get("sessions").and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .iter()
        .find(|row| {
            row.get("sessionFile")
                .and_then(Value::as_str)
                .is_some_and(|file| canonical(Path::new(file)) == target)
        })
        .and_then(|row| row.get("activeSessionId").and_then(Value::as_str))
        .map(str::to_string))
}

/// The session's transcript (`get_messages`).
async fn fetch_messages(
    link: &Arc<DaemonLink>,
    daemon_session_id: &str,
) -> anyhow::Result<Vec<Value>> {
    let response = link
        .request(DaemonCommand::GetMessages {
            id: None,
            active_session_id: daemon_session_id.to_string(),
            page: None,
            capabilities: None,
            rest: Map::default(),
        })
        .await?;
    if !response.success {
        anyhow::bail!(
            response
                .error
                .unwrap_or_else(|| "unknown error".to_string())
        );
    }
    Ok(response
        .data
        .and_then(|data| data.get("messages").and_then(Value::as_array).cloned())
        .unwrap_or_default())
}

struct AdmissionRequest {
    id: Value,
    params: types::NewSessionParams,
    daemon_session_id: String,
    actual_cwd: PathBuf,
    admission: Admission,
}

/// Host one daemon session on the reserved slot: admit its MCP servers,
/// publish the pickers and the live children, then answer. A `session/new`
/// answers first and its held updates flow after; a `session/load` streams
/// the replayed transcript first and answers after it. Answers whether
/// the session was admitted (an error response went out otherwise).
async fn admit_session(
    request: AdmissionRequest,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    binding: &DaemonBinding,
    tx: producer::FrameSink,
) -> bool {
    let AdmissionRequest {
        id,
        params,
        daemon_session_id,
        actual_cwd,
        admission,
    } = request;
    // The bound session a load that attached another one leaves on success.
    let previous = match &admission {
        Admission::New => None,
        Admission::Load { previous, .. } => previous.clone(),
    };
    let attached = previous.as_ref().map(|_| daemon_session_id.as_str());
    // The pending clear targets the bound session, which the earlier
    // servers were installed on.
    let bound = previous.as_deref().unwrap_or(&daemon_session_id);
    if !state.lock().await.mcp_server_names.is_empty()
        && let Err(error) =
            clear_connection_servers(link, bound, &binding.mcp_owner_id, state).await
    {
        let response = super::internal_error(&id, &error.to_string());
        fail_admission(link, state, attached, &tx, response).await;
        return false;
    }
    // MCP admission runs after the pending-clear retry: a rejected list
    // fails the request with the same error payloads.
    let resolved = match super::mcp::resolve_acp_mcp_servers(&params.mcp_servers, &actual_cwd) {
        Ok(resolved) => resolved,
        Err(reason) => {
            let response = jsonrpc::error_response(
                &id,
                jsonrpc::INVALID_PARAMS,
                "Invalid params",
                Some(&json!({ "reason": reason })),
            );
            fail_admission(link, state, attached, &tx, response).await;
            return false;
        }
    };
    if let Err(details) = super::mcp::acp_mcp_tool_names(&resolved) {
        let response = super::internal_error(&id, &details);
        fail_admission(link, state, attached, &tx, response).await;
        return false;
    }

    // Neither picker fetch may fail the admission: discovery failures
    // catch to an empty list, a state fetch failure degrades to no
    // options.
    let (state_value, models) = (
        fetch_connection_state(link, &daemon_session_id).await,
        fetch_available_models(link, &daemon_session_id)
            .await
            .unwrap_or_default(),
    );
    // ACP needs the id `session/new` answers to be loadable later: a
    // persisted session answers its saved id (upstream #2804); a session
    // with no file (`--no-session`) a fresh one.
    let (acp_session_id, replay) = match admission {
        Admission::New => (
            state_value
                .as_ref()
                .filter(|state| {
                    state
                        .get("sessionFile")
                        .and_then(Value::as_str)
                        .is_some_and(|file| !file.is_empty())
                })
                .and_then(|state| state.get("sessionId").and_then(Value::as_str))
                .filter(|session_id| !session_id.is_empty())
                .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string),
            None,
        ),
        Admission::Load {
            acp_session_id,
            messages,
            ..
        } => (acp_session_id, Some(messages)),
    };
    let producer = UpdateProducer::new(acp_session_id.clone(), tx.clone());
    let published = picker_options_from_state(state_value.as_ref(), &models);
    let context_window = state_context_window(state_value.as_ref(), &models);
    let config = Arc::new(HostedConfig {
        queue: tokio::sync::Mutex::new(()),
        published: tokio::sync::Mutex::new(published),
        models: tokio::sync::Mutex::new(models),
        context_window: std::sync::atomic::AtomicU64::new(context_window),
    });
    let mut hosted = HostedSession {
        acp_session_id: acp_session_id.clone(),
        daemon_active_session_id: daemon_session_id.clone(),
        producer,
        config,
        cancelling: false,
        stop_failure: None,
        input_pause_key: None,
        input_pause_id: None,
        cancel_task: None,
        turn: None,
        assistant_stop_reason: None,
        mapping: WireMappingState::default(),
        observed_children: std::collections::HashSet::new(),
    };
    // The ACP MCP servers ride the wire command, not a local manager.
    let replace_skipped = resolved.is_empty() && state.lock().await.mcp_server_names.is_empty();
    if !replace_skipped {
        // A failed response does not prove the worker rejected this list.
        // Keep the names until a clear is acknowledged, even if the
        // best-effort clear below also loses its acknowledgement.
        if !resolved.is_empty() {
            state.lock().await.mcp_server_names = resolved
                .iter()
                .map(pa_core::mcp::AcpMcpServerConfig::name)
                .map(str::to_string)
                .collect();
        }
        if let Err(error) =
            replace_connection_servers(link, &daemon_session_id, &binding.mcp_owner_id, &resolved)
                .await
        {
            // The worker may have applied the list before this failed (a
            // lost acknowledgement); the clear is best-effort, like TS.
            let _ =
                clear_connection_servers(link, &daemon_session_id, &binding.mcp_owner_id, state)
                    .await;
            let response = super::internal_error(&id, &error.to_string());
            fail_admission(link, state, attached, &tx, response).await;
            return false;
        }
        if resolved.is_empty() {
            state.lock().await.mcp_server_names.clear();
        }
    }

    let mut result = json!({ "configOptions": *hosted.config.published.lock().await });
    if replay.is_none() {
        result["sessionId"] = json!(acp_session_id);
    }
    if let Some(requested) = params.cwd.as_deref().filter(|cwd| !cwd.is_empty()) {
        let actual = actual_cwd.display().to_string();
        if !super::same_cwd(Path::new(requested), &actual_cwd) {
            result["_meta"] = meta::prime_agent_meta(&PrimeAgentSessionMeta {
                cwd: Some(meta::PrimeAgentCwdMeta {
                    requested: requested.to_string(),
                    actual,
                }),
                ..Default::default()
            });
        }
    }
    // Install the hosted session before the admission response leaves
    // (an immediate `session/set_config_option` must resolve against
    // it). The producer gate opens only after the response is queued,
    // so no held update can precede it.
    let producer = Arc::clone(&hosted.producer);
    // The pause the last close held belongs to the bound session; a
    // rebinding load releases it with that session instead.
    let inherited_pause = {
        let mut guard = state.lock().await;
        guard.session_new_in_flight = false;
        if let Some(pause_id) = guard
            .closed_input_pause_id
            .clone()
            .filter(|_| previous.is_none())
        {
            hosted.input_pause_id = Some(pause_id);
            hosted.input_pause_key = guard.closed_input_pause_key.clone();
        }
        guard.session = Some(hosted);
        guard
            .closed_input_pause_id
            .clone()
            .zip(guard.closed_input_pause_key.clone())
            .filter(|_| previous.is_none())
    };
    let children = match fetch_rlm_children(link, &daemon_session_id).await {
        Ok(children) => children,
        Err(error) => {
            let _ =
                clear_connection_servers(link, &daemon_session_id, &binding.mcp_owner_id, state)
                    .await;
            state.lock().await.session = None;
            let response = super::internal_error(&id, &error.to_string());
            fail_admission(link, state, attached, &tx, response).await;
            return false;
        }
    };
    // The admitted load rebinds the connection: leave the previous session
    // (release the pause its last close held, then end the client-owned
    // startup session or detach it; the pending clear above already removed
    // the connection's MCP servers from it).
    if let Some(previous) = &previous {
        let closed_pause = {
            let mut guard = state.lock().await;
            guard.closed_input_pause_key = None;
            guard.closed_input_pause_id.take()
        };
        if let Some(pause_id) = closed_pause {
            let _ = release_session_input_pause(link, previous, &pause_id).await;
        }
        if binding.client_owned && *previous == binding.active_session_id {
            let _ = link
                .request(DaemonCommand::CompleteOwnedSession {
                    id: None,
                    active_session_id: previous.clone(),
                    rest: Map::default(),
                })
                .await;
        } else {
            detach_daemon_session(link, previous).await;
        }
        state.lock().await.bound_daemon_session_id = Some(daemon_session_id.clone());
    }
    {
        let mut guard = state.lock().await;
        if let Some(current) = guard.session.as_mut() {
            for child in children {
                let id = child.get("id").and_then(Value::as_str).unwrap_or_default();
                if !current.observed_children.insert(id.to_string()) {
                    continue;
                }
                let event = json!({ "type": "rlm_child_update", "child": child });
                for update in wire_events::wire_updates(&event, &mut current.mapping) {
                    let _ = current
                        .producer
                        .publish(&update, 0, PrimeAgentEventPhase::Event, None)
                        .await;
                }
            }
        }
    }
    if let Some(messages) = replay {
        // The history precedes the `session/load` response: the gate opens
        // first and the replay publishes in transcript order.
        producer.commit_session_new_response().await;
        for update in wire_events::transcript_updates(&messages) {
            if !producer
                .publish(&update, 0, PrimeAgentEventPhase::Event, None)
                .await
            {
                break;
            }
        }
        if let Some((pause_id, lease_key)) = inherited_pause {
            release_inherited_pause(link, state, &daemon_session_id, &pause_id, &lease_key).await;
        }
        let _ = tx.send(jsonrpc::response(&id, &result));
        spawn_command_advertisement(link, daemon_session_id, producer);
        return false;
    }
    let _ = tx.send(jsonrpc::response(&id, &result));
    if let Some((pause_id, lease_key)) = inherited_pause {
        release_inherited_pause(link, state, &daemon_session_id, &pause_id, &lease_key).await;
    }
    producer.commit_session_new_response().await;
    spawn_command_advertisement(link, daemon_session_id, producer);
    true
}

/// Answer a failed admission and free the slot. A load that attached
/// another daemon session detaches it, so the connection keeps its binding.
async fn fail_admission(
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    attached: Option<&str>,
    tx: &producer::FrameSink,
    response: Value,
) {
    if let Some(daemon_session_id) = attached {
        detach_daemon_session(link, daemon_session_id).await;
    }
    state.lock().await.session_new_in_flight = false;
    let _ = tx.send(response);
}

/// Advertise the session's commands once it is admitted (upstream #1308),
/// off the admission path: the worker builds its command list lazily, and a
/// failed read costs completion, never the session. A closed session's
/// fenced producer drops the update.
fn spawn_command_advertisement(
    link: &Arc<DaemonLink>,
    daemon_session_id: String,
    producer: Arc<UpdateProducer>,
) {
    let link = Arc::clone(link);
    tokio::spawn(async move {
        let response = link
            .request(DaemonCommand::GetCommands {
                id: None,
                active_session_id: daemon_session_id,
                rest: Map::default(),
            })
            .await;
        let connection_commands = response
            .ok()
            .filter(|response| response.success)
            .and_then(|response| response.data)
            .and_then(|data| data.get("commands").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        let update = types::AcpSessionUpdate::AvailableCommandsUpdate {
            available_commands: available_commands(&connection_commands),
        };
        // Connection-scoped and asynchronous: it never takes a turn's
        // correlation sequence.
        let _ = producer.publish_uncorrelated(&update).await;
    });
}

/// The commands a prompt actually executes, one entry per name in the
/// order a submission resolves them: the session-executed builtins (the
/// client-side ones open a TUI and have no headless behavior), then skills,
/// then prompt templates. A name another route already claimed is left
/// out, so a client never completes to a description that will not run.
fn available_commands(connection_commands: &[Value]) -> Vec<types::AvailableCommand> {
    let input = |hint: Option<&str>| {
        hint.filter(|hint| !hint.is_empty())
            .map(|hint| types::AvailableCommandInput {
                hint: hint.to_string(),
            })
    };
    let builtins = pa_types::slash_commands::SlashCommandRegistry::builtin_cached()
        .all()
        .iter()
        .filter(|command| {
            command.execution == pa_types::slash_commands::SlashCommandExecution::Session
        })
        .map(|command| types::AvailableCommand {
            name: command.name.to_string(),
            description: command.description.to_string(),
            input: input(command.argument_hint),
        });
    let source_rank = |command: &&Value| match command.get("source").and_then(Value::as_str) {
        Some("skill") => 0,
        Some("prompt") => 1,
        _ => 2,
    };
    let mut ranked: Vec<&Value> = connection_commands.iter().collect();
    ranked.sort_by_key(source_rank);
    let connection = ranked.into_iter().filter_map(|command| {
        let text = |key: &str| command.get(key).and_then(Value::as_str);
        Some(types::AvailableCommand {
            name: text("name").filter(|name| !name.is_empty())?.to_string(),
            description: text("description").unwrap_or_default().to_string(),
            input: input(text("argumentHint")),
        })
    });
    let mut seen = std::collections::HashSet::new();
    builtins
        .chain(connection)
        .filter(|command| seen.insert(command.name.clone()))
        .collect()
}

/// Release the input pause a close left for the next admission; a failed
/// release becomes the hosted session's stop failure.
async fn release_inherited_pause(
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    daemon_session_id: &str,
    pause_id: &str,
    lease_key: &str,
) {
    match release_session_input_pause(link, daemon_session_id, pause_id).await {
        Ok(()) => {
            let mut guard = state.lock().await;
            if guard.closed_input_pause_id.as_deref() == Some(pause_id) {
                guard.closed_input_pause_id = None;
                guard.closed_input_pause_key = None;
            }
            if let Some(hosted) = guard
                .session
                .as_mut()
                .filter(|hosted| hosted.input_pause_id.as_deref() == Some(pause_id))
            {
                hosted.input_pause_id = None;
                if hosted.input_pause_key.as_deref() == Some(lease_key) {
                    hosted.input_pause_key = None;
                }
            }
        }
        Err(error) => {
            if let Some(hosted) = state
                .lock()
                .await
                .session
                .as_mut()
                .filter(|hosted| hosted.input_pause_id.as_deref() == Some(pause_id))
            {
                hosted.stop_failure = Some(error.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertised_commands_are_the_executable_ones_once_each() {
        let connection = json!([
            { "name": "review", "source": "prompt", "description": "Review a diff", "argumentHint": "[path]" },
            { "name": "skill:code-review", "source": "skill", "description": "Review code" },
            { "name": "skill:code-review", "source": "prompt", "description": "A shadowed template" },
            { "name": "compact", "source": "prompt", "description": "A template named like a builtin" },
            { "name": "skill:bare", "source": "skill" },
        ]);
        let commands: Vec<Value> = available_commands(connection.as_array().unwrap())
            .iter()
            .map(|command| serde_json::to_value(command).unwrap())
            .collect();
        let mut expected: Vec<Value> =
            pa_types::slash_commands::SlashCommandRegistry::builtin_cached()
                .all()
                .iter()
                .filter(|command| {
                    command.execution == pa_types::slash_commands::SlashCommandExecution::Session
                })
                .map(|command| {
                    let mut entry =
                        json!({ "name": command.name, "description": command.description });
                    if let Some(hint) = command.argument_hint {
                        entry["input"] = json!({ "hint": hint });
                    }
                    entry
                })
                .collect();
        expected.extend([
            json!({ "name": "skill:code-review", "description": "Review code" }),
            json!({ "name": "skill:bare", "description": "" }),
            json!({ "name": "review", "description": "Review a diff", "input": { "hint": "[path]" } }),
        ]);
        assert_eq!(commands, expected);
        assert!(
            commands.iter().any(|command| command["name"] == "compact")
                && !commands.iter().any(|command| command["name"] == "model"),
            "session builtins only: {commands:?}"
        );
    }
}

#[cfg(test)]
mod load_telemetry_tests {
    /// `acp session load` carries its outcome and the base properties only.
    #[tokio::test]
    async fn a_session_load_reports_its_outcome_only() {
        let mock = std::sync::Arc::new(pa_telemetry::MockSink::new());
        let mut config = pa_telemetry::TelemetryClientConfig::new("install-1");
        config.batch_size = 1;
        config.sinks = vec![mock.clone() as std::sync::Arc<dyn pa_telemetry::TelemetrySink>];
        let client = pa_telemetry::TelemetryClient::spawn(config).unwrap();
        super::track_session_load(&client, true);
        super::track_session_load(&client, false);
        #[expect(
            clippy::disallowed_methods,
            reason = "the test drains the worker to observe what was tracked"
        )]
        client.flush().await.unwrap();
        let outcomes: Vec<(String, serde_json::Value)> = mock
            .events()
            .iter()
            .map(|event| {
                let mut properties = serde_json::to_value(&event.properties).unwrap();
                let base: Vec<String> = pa_telemetry::base_properties("acp")
                    .iter()
                    .map(|(key, _)| key.clone())
                    .collect();
                properties
                    .as_object_mut()
                    .unwrap()
                    .retain(|key, _| !base.contains(key) && key != "schema_version");
                (event.name.clone(), properties)
            })
            .collect();
        assert_eq!(
            outcomes,
            vec![
                (
                    "acp session load".to_string(),
                    serde_json::json!({ "outcome": "loaded" })
                ),
                (
                    "acp session load".to_string(),
                    serde_json::json!({ "outcome": "failed" })
                ),
            ]
        );
    }
}
