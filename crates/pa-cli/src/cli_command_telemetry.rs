//! `cli command used`: adoption of the `prime-agent` CLI surfaces that have
//! no event of their own — the named-session flags (`--name`,
//! `--list-sessions`, `--delete-session`), `prime-agent create`, and
//! `prime-agent trust --list`. The surface, its outcome, and (for `--name`)
//! whether it created the session: never a session name, id, or path.

use std::path::Path;

/// One CLI surface `cli command used` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliCommand {
    /// `--name <name>`; `created` is whether the launch created the session.
    Name {
        created: bool,
    },
    ListSessions,
    DeleteSession,
    Create,
    TrustList,
}

impl CliCommand {
    fn as_str(self) -> &'static str {
        match self {
            CliCommand::Name { .. } => "name",
            CliCommand::ListSessions => "list_sessions",
            CliCommand::DeleteSession => "delete_session",
            CliCommand::Create => "create",
            CliCommand::TrustList => "trust_list",
        }
    }
}

/// The event's properties (the base properties plus the catalogued three).
pub(crate) fn properties(command: CliCommand, ok: bool) -> pa_telemetry::Properties {
    let mut properties = pa_telemetry::base_properties("cli");
    properties.set("command", serde_json::Value::from(command.as_str()));
    properties.set(
        "outcome",
        serde_json::Value::from(if ok { "ok" } else { "error" }),
    );
    if let CliCommand::Name { created } = command {
        properties.set("created", serde_json::Value::from(created));
    }
    properties
}

/// How long a one-shot command waits at exit for the delivery.
const FLUSH_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// Report one CLI command run. `wait` holds the caller for the bounded
/// delivery (a one-shot command exits right after); otherwise the delivery
/// runs on a detached thread and the launch continues at once.
pub(crate) fn report(cwd: &Path, command: CliCommand, ok: bool, wait: bool) {
    report_in(cwd, &crate::config::get_agent_dir(), command, ok, wait);
}

fn report_in(cwd: &Path, agent_dir: &Path, command: CliCommand, ok: bool, wait: bool) {
    let settings = pa_core::settings::SettingsManager::create(cwd, agent_dir);
    if crate::mode::telemetry_disabled(&settings) {
        return;
    }
    let properties = properties(command, ok);
    let agent_dir = agent_dir.to_path_buf();
    let worker = std::thread::Builder::new()
        .name("cli-command-telemetry".to_string())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async {
                let client =
                    pa_core::session_engine::telemetry::build_client(&settings, &agent_dir);
                client.track("cli command used", properties);
                let _ = tokio::time::timeout(FLUSH_BUDGET, client.shutdown()).await;
            });
        });
    if wait && let Ok(worker) = worker {
        let _ = worker.join();
    }
}
