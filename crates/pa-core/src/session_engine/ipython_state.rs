//! The post-compaction kernel-state notice (`ipython_state`): the Python kernel survives
//! compaction with its namespace intact, so after every compaction that commits while a kernel
//! runs the session appends a hidden `ipython_state` row telling the model which names are
//! still defined and what pruning removed.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use pa_agent::agent::Agent;
use pa_agent::types::AgentMessage;
use pa_types::session::CustomMessage;

use crate::kernel::provisioner::IpythonKernelProvisioner;
use crate::session::manager::SessionManager;

pub const IPYTHON_STATE_CUSTOM_TYPE: &str = "ipython_state";

/// A stuck kernel degrades the notice to the no-detail arm rather than
/// hanging the compaction.
pub const KERNEL_STATE_LISTING_TIMEOUT_MS: u64 = 5_000;

/// The kernel-state view the notice reads. Implementations never fail:
/// a missing or broken kernel reports `false`/`None`. Object-safe on
/// purpose (the session holds `Arc<dyn ...>`), hence boxed futures.
pub trait CompactionKernelProbe: Send + Sync {
    /// Whether a kernel has finished starting and is currently running.
    fn has_running_kernel(&self) -> bool;
    /// Remove variables above the per-variable snapshot limit; the
    /// pruned names, or `None` when no kernel/snapshot target exists.
    fn prune_oversized_variables(
        &self,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>>;
    /// Live user-defined top-level names, or `None` on a failed listing.
    fn list_namespace_names(
        &self,
        signal: Option<crate::kernel::cancellation::AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>>;
}

/// Weak over the engine-owned provisioner: a strong edge here would
/// loop the ownership graph and keep a dropped session's kernel process
/// alive until process exit.
pub struct EngineOwnedProbe {
    provisioner: std::sync::Weak<crate::kernel::provisioner::IpythonKernelProvisioner>,
}

impl EngineOwnedProbe {
    #[must_use]
    pub fn new(
        provisioner: std::sync::Weak<crate::kernel::provisioner::IpythonKernelProvisioner>,
    ) -> Self {
        Self { provisioner }
    }

    fn owned(
        &self,
    ) -> Option<std::sync::Arc<crate::kernel::provisioner::IpythonKernelProvisioner>> {
        self.provisioner.upgrade()
    }
}

impl CompactionKernelProbe for EngineOwnedProbe {
    fn has_running_kernel(&self) -> bool {
        self.owned()
            .as_deref()
            .is_some_and(crate::kernel::provisioner::IpythonKernelProvisioner::has_running_kernel)
    }

    fn prune_oversized_variables(
        &self,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>> {
        let owned = self.owned();
        Box::pin(async move {
            let owned = owned?;
            owned.prune_oversized_variables().await
        })
    }

    fn list_namespace_names(
        &self,
        signal: Option<crate::kernel::cancellation::AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>> {
        let owned = self.owned();
        Box::pin(async move {
            let owned = owned?;
            owned.list_namespace_names(signal).await
        })
    }
}

impl CompactionKernelProbe for crate::kernel::provisioner::IpythonKernelProvisioner {
    fn has_running_kernel(&self) -> bool {
        IpythonKernelProvisioner::has_running_kernel(self)
    }
    fn prune_oversized_variables(
        &self,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>> {
        Box::pin(async move { IpythonKernelProvisioner::prune_oversized_variables(self).await })
    }
    fn list_namespace_names(
        &self,
        signal: Option<crate::kernel::cancellation::AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<String>>> + Send + '_>> {
        Box::pin(async move { IpythonKernelProvisioner::list_namespace_names(self, signal).await })
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

/// The most names one notice list spells out. The notice is a reminder that the namespace
/// survived, not an inventory: the model can list everything with `dir()` in the kernel. 200
/// covers ordinary sessions in full, so their notice stays byte-identical to the TS text.
const NOTICE_MAX_LISTED_NAMES: usize = 200;

/// The byte budget for one notice list (about 1k tokens). An uncapped list (273 KB with 14k
/// globals in discussion #3745) can outgrow what a compaction frees and pin the session in a
/// context-overflow loop.
const NOTICE_MAX_LIST_BYTES: usize = 4_096;

/// `names` (never empty) joined with `", "`, cut at [`NOTICE_MAX_LISTED_NAMES`] names or
/// [`NOTICE_MAX_LIST_BYTES`] bytes, whichever binds first, with a `+N more` suffix
/// counting the names left out. The first name is always listed.
fn capped_name_list(names: &[String]) -> String {
    match capped_names(names, NOTICE_MAX_LISTED_NAMES, NOTICE_MAX_LIST_BYTES) {
        (listed, 0) => listed,
        (listed, omitted) => format!("{listed}, +{omitted} more"),
    }
}

/// `names` joined with `", "`, cut at `max_names` names or `max_bytes` bytes, whichever binds
/// first, and how many were left out. The first name is always listed.
pub(crate) fn capped_names(
    names: &[String],
    max_names: usize,
    max_bytes: usize,
) -> (String, usize) {
    let mut listed = String::new();
    let mut count = 0;
    for name in names.iter().take(max_names.max(1)) {
        if count > 0 {
            if listed.len() + 2 + name.len() > max_bytes {
                break;
            }
            listed.push_str(", ");
        }
        listed.push_str(name);
        count += 1;
    }
    (listed, names.len() - count)
}

/// The notice text: the `[python-state]` header, the persistence statement, the pruning
/// disclosure, and the live-names detail. `names` is `None` on a failed listing. Both lists
/// are capped (see [`NOTICE_MAX_LIST_BYTES`]).
#[must_use]
pub fn notice_content(pruned: Option<&[String]>, names: Option<&[String]>) -> String {
    let detail = match names {
        None => String::new(),
        Some(names) if !names.is_empty() => {
            format!(
                " These names are still defined: {}.",
                capped_name_list(names)
            )
        }
        Some(_) => " You have not defined any names yet.".to_string(),
    };
    let pruned_detail = match pruned {
        Some(pruned) if !pruned.is_empty() => format!(
            " Variables above the per-variable snapshot limit were removed: {}.",
            capped_name_list(pruned)
        ),
        _ => String::new(),
    };
    format!(
        "[python-state]

Your Python kernel persisted through compaction; its remaining variables, imports, and helpers are still available.{pruned_detail}{detail}"
    )
}

/// The durable notice row: display false, no details.
#[must_use]
pub fn notice_message(content: String) -> CustomMessage {
    CustomMessage {
        custom_type: IPYTHON_STATE_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(content),
        display: false,
        details: None,
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// The kernel's live top-level names, or `None` when the listing fails or
/// outlives [`KERNEL_STATE_LISTING_TIMEOUT_MS`].
pub(crate) async fn list_names_within_timeout(
    probe: &dyn CompactionKernelProbe,
) -> Option<Vec<String>> {
    let signal = crate::kernel::cancellation::AbortSignal::new();
    let timer = {
        let signal = signal.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(
                KERNEL_STATE_LISTING_TIMEOUT_MS,
            ))
            .await;
            signal.abort();
        })
    };
    let names = probe.list_namespace_names(Some(signal)).await;
    timer.abort();
    names
}

/// Prune, list the live names under the listing timeout, and decide
/// whether the notice lands; `None` when no kernel is running or the
/// listing outlived the kernel.
pub async fn capture_notice_content(probe: &dyn CompactionKernelProbe) -> Option<String> {
    if !probe.has_running_kernel() {
        return None;
    }
    let pruned = probe.prune_oversized_variables().await;
    super::compaction_trace::trace(
        "compact.kernel_pruned",
        &serde_json::json!({
            "pruned": pruned.as_ref().map(std::vec::Vec::len),
        }),
    );
    let names = list_names_within_timeout(probe).await;
    super::compaction_trace::trace(
        "compact.kernel_listed",
        &serde_json::json!({
            "names": names.as_ref().map(std::vec::Vec::len),
        }),
    );
    if names.is_none() && !probe.has_running_kernel() {
        return None;
    }
    Some(notice_content(pruned.as_deref(), names.as_deref()))
}

/// Append the notice everywhere it belongs: the durable row first, then the live loop
/// context (before a trailing error assistant turn, so the notice precedes the failure it
/// explains), and the row returned for the surfaces to broadcast. `None` when nothing landed.
/// The new notice replaces any older one in the live context, as the built context keeps only
/// the newest copy (discussion #3745).
///
/// # Errors
///
/// Returns the underlying I/O error when the durable notice row cannot be appended; a
/// session with no running kernel returns `Ok(None)` without touching the disk.
pub async fn sync_after_compaction(
    probe: &dyn CompactionKernelProbe,
    session: &Arc<tokio::sync::Mutex<SessionManager>>,
    agent: &Arc<Agent>,
) -> std::io::Result<Option<CustomMessage>> {
    let Some(content) = capture_notice_content(probe).await else {
        return Ok(None);
    };
    let row = notice_message(content);
    {
        let mut session = session.lock().await;
        session.append_custom_message(
            &row.custom_type,
            row.content.clone(),
            row.display,
            row.details.clone(),
        )?;
    }
    let Some(loop_message) = crate::session_engine::session_message_to_loop(
        &pa_types::session::AgentMessage::Custom(row.clone()),
    ) else {
        return Ok(Some(row));
    };
    let state = agent.state().await;
    let mut messages = state.messages;
    messages.retain(|message| {
        !matches!(
            message,
            AgentMessage::Custom(custom)
                if custom.payload.get("customType").and_then(serde_json::Value::as_str)
                    == Some(IPYTHON_STATE_CUSTOM_TYPE)
        )
    });
    let insert_before_error = matches!(
        messages.last(),
        Some(AgentMessage::Standard(pa_agent::types::Message::Assistant(assistant)))
            if assistant.stop_reason == pa_agent::types::StopReason::Error
    );
    if insert_before_error {
        messages.insert(messages.len() - 1, loop_message);
    } else {
        messages.push(loop_message);
    }
    agent.set_messages(messages).await;
    Ok(Some(row))
}
