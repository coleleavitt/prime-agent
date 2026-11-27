//! Composition of the separately built feature crates (see
//! `docs/fork-feature-crates.md`). Each crate is wired here behind its own
//! Cargo feature; building with `--no-default-features` installs none, which
//! is the native product.

use std::sync::Arc;
use std::time::Duration;

use pa_core::features::SessionFeature;

/// The features this build enables, in installation order.
#[must_use]
pub fn enabled_features() -> Vec<Arc<dyn SessionFeature>> {
    // Every addition is behind its feature (the native build adds none),
    // so the list is extended rather than built mutable.
    let mut features: Vec<Arc<dyn SessionFeature>> = Vec::new();
    let leading: Vec<Arc<dyn SessionFeature>> = vec![
        #[cfg(feature = "recall")]
        Arc::new(pa_recall::WorkspaceRecall::default()),
        #[cfg(feature = "toolforge")]
        Arc::new(pa_toolforge::ToolforgeFeature::new()),
        #[cfg(feature = "workflow")]
        Arc::new(pa_workflow::WorkflowFeature),
        #[cfg(feature = "learning")]
        Arc::new(pa_learning::LearningFeature),
        // In-session Dream-RSI: the `dream.*` host requests, `/dream`, the
        // bundled `dream` skill (top-level sessions with harness state).
        #[cfg(feature = "dream")]
        Arc::new(pa_dream::session::DreamFeature::new()),
        // The shared Anthropic account store's adoption report (the store
        // itself serves through `install_credential_sources`).
        #[cfg(feature = "anthropic-auth")]
        Arc::new(pa_anthropic_auth::AnthropicAuthFeature::new(
            pa_anthropic_auth::shared_source(),
        )),
    ];
    features.extend(leading);
    #[cfg(feature = "ledger")]
    features.extend(ledger_features());
    // The memory database: the one store personal, brain, harness and Claude
    // Code memories read through. Installed before the retrieval feature, which
    // reads it.
    #[cfg(feature = "memory")]
    features.push(Arc::new(pa_memory::MemoryFeature::new()));
    // Learning memory retrieval: daemon sessions' digest rerank hook and
    // the retrieval tick at every agent stop.
    #[cfg(feature = "retrieval")]
    features.push(Arc::new(pa_retrieval::RetrievalFeature::new()));
    // The context manager: §N§ tags, `ctx.reduce` drops, the historian's
    // decaying compartments (the request-context hook), `ctx.*` requests.
    #[cfg(feature = "context")]
    features.push(Arc::new(pa_context::ContextFeature::new()));
    // `rlm.web_search` / `rlm.web_fetch`: the `web.search` / `web.fetch`
    // host requests (their HTTP clients start on the first request).
    #[cfg(feature = "web")]
    features.push(Arc::new(pa_web::WebFeature::new()));
    // `rlm.lsp.*` and the `<new-diagnostics>` reminders: language servers
    // from the `lspServers` setting or a trusted `.lsp.json`, each started
    // on first use for a file of its language.
    #[cfg(feature = "lsp")]
    features.push(Arc::new(pa_lsp::LspFeature::new()));
    // Claude Code's permission rules and modes (the `permissions` settings
    // key), ahead of the hooks and plugins: a deny rule refuses before any
    // hook runs a command for the action.
    #[cfg(feature = "permissions")]
    features.push(Arc::new(pa_permissions::PermissionsFeature::new()));
    // The user's command hooks (Claude Code's `hooks` settings key), ahead
    // of the plugins: a refusal from either stops the action.
    #[cfg(feature = "hooks")]
    features.push(Arc::new(pa_hooks::HooksFeature::new()));
    // The user's WebAssembly plugins: policy on tool calls and kernel host
    // requests, prompt context, status panels, the `wasm-plugins` skill.
    #[cfg(feature = "plugins")]
    features.push(Arc::new(pa_plugins::PluginsFeature::new()));
    // Observer agents (experimental): a background observer reads each
    // turn's digest of the sessions whose settings turn it on.
    #[cfg(feature = "observer")]
    features.push(Arc::new(pa_observer::ObserverFeature::new()));
    // Advisor escalation (experimental): `advisor.ask` and the bundled
    // `advisor` skill where an advisor model is configured.
    #[cfg(feature = "advisor")]
    features.push(Arc::new(pa_advisor::AdvisorFeature::new()));
    // Ship and watch: `/ship` and `/steward`, the `ship.*` host requests,
    // and the fence over a watch's unattended turns.
    #[cfg(feature = "ship")]
    features.push(Arc::new(pa_ship::ShipFeature::new()));
    // Quality guards (crates/pa-guards): the slop guard on each cell's file
    // writes (appended to the result the model sees) and the self-continuation
    // decision at agent stop (keeps the agent going when it stalled).
    // The rule store (crates/pa-rules): bash, cell and host-request rules
    // before they run, code rules over the lines a write changed, and the
    // `rules.*` host requests behind `rlm.rules`.
    // It also decides whether a built-in check that fired acts (the
    // `CheckPolicy` pa-guards consults).
    #[cfg(feature = "rules")]
    {
        let rules = Arc::new(pa_rules::RulesFeature::new());
        pa_core::features::checks::set_check_policy(Arc::clone(&rules) as _);
        features.push(rules);
    }
    #[cfg(feature = "guards")]
    features.push(Arc::new(pa_guards::GuardsFeature::new()));
    features
}

/// The failure ledger, and (feature `ravo`, which implies `ledger`) RAVO
/// observing it: the ledger reports to RAVO's observer, and RAVO reads the
/// ledger through its handle. RAVO also brings `ravo.run`, `/ravo` and the
/// bundled `ravo` skill (top-level sessions with harness state). RAVO is installed first, so at exit its
/// replay self-checks finish before the ledger's flush writes them.
#[cfg(feature = "ledger")]
fn ledger_features() -> Vec<Arc<dyn SessionFeature>> {
    #[cfg(feature = "ravo")]
    {
        let ravo = pa_ravo::RavoFeature::new(pa_ravo::RavoOptions {
            enabled: None,
            runner: Arc::new(pa_ravo::PythonReplayRunner::default()),
            replay_sys_path: Vec::new(),
        });
        let ledger = pa_ledger::FailureLedgerFeature::with_observers(
            pa_ledger::LedgerOptions::default(),
            vec![ravo.ledger_observer()],
        );
        ravo.attach_ledger(ledger.handle());
        // The trajectory's internalized fingerprints mute their recurrence
        // reminders (feature `learning`, which implies `ravo`).
        #[cfg(feature = "learning")]
        ravo.attach_recurrence_filter(pa_learning::LearningFeature.recurrence_filter());
        vec![Arc::new(ravo), Arc::new(ledger)]
    }
    #[cfg(not(feature = "ravo"))]
    {
        vec![Arc::new(pa_ledger::FailureLedgerFeature::default())]
    }
}

/// What the enabled features keep running for the life of the process; the
/// binary hands it back through [`InstalledFeatures::finish`] before it
/// exits.
pub struct InstalledFeatures {
    /// The trace recorder (`feature = "trace"`): `agent.jsonl` writes and
    /// the optional OTLP export, both on background workers.
    #[cfg(feature = "trace")]
    trace: Option<pa_trace::RecorderHandle>,
    /// The saved-session catalog index (`feature = "session-index"`):
    /// its writes run on a writer thread.
    #[cfg(feature = "session-index")]
    session_index: pa_session_index::SessionIndex,
}

impl InstalledFeatures {
    /// Drain the features' background work for an orderly exit, each part
    /// bounded (a hanging disk or collector is abandoned).
    pub fn finish(&self) {
        #[cfg(feature = "trace")]
        if let Some(trace) = &self.trace {
            trace.shutdown(pa_trace::SHUTDOWN_DRAIN);
        }
        // A write cut off at exit leaves the previous index in place (the
        // rename is atomic); the bound only spares the next process a fold.
        #[cfg(feature = "session-index")]
        let _idle = self
            .session_index
            .flush(std::time::Instant::now() + FEATURE_FLUSH_TIMEOUT);
    }
}

/// Install the enabled features: the session seam, the provider credential
/// sources ([`install_credential_sources`]), (feature `trace`) the trace recorder as the
/// process subscriber, and (feature `session-index`) the saved-session
/// catalog cache. Called once by the binary before any
/// session or worker starts. Does no I/O: the recorder opens its log and
/// starts its workers with the first record; the index reads a session
/// directory on its first listing.
#[must_use]
pub fn install_enabled_features() -> InstalledFeatures {
    install_trust_gates();
    install_feature_registries();
    pa_core::features::install(enabled_features());
    // `WorktreeCreate`/`WorktreeRemove` command hooks replace git for
    // managed worktrees when configured.
    #[cfg(feature = "hooks")]
    pa_hooks::worktree::install();
    install_credential_sources();
    // Without an agent dir nothing here may read settings or open the log:
    // the command boundary reports the missing home (`require_agent_dir`).
    #[cfg(any(feature = "refusal", feature = "trace"))]
    let has_agent_dir = crate::config::require_agent_dir().is_ok();
    #[cfg(feature = "refusal")]
    if let (true, Ok(cwd)) = (has_agent_dir, std::env::current_dir()) {
        let settings =
            pa_core::settings::SettingsManager::create(&cwd, crate::config::get_agent_dir());
        install_refusal_hooks(&settings);
    }
    install_session_sources();
    install_harness_documents();
    #[cfg(feature = "session-index")]
    let session_index = {
        let index = pa_session_index::SessionIndex::new();
        pa_core::session::catalog_cache::install(Box::new(index.clone()));
        index
    };
    #[cfg(feature = "trace")]
    let trace = has_agent_dir
        .then(|| {
            pa_trace::install(pa_trace::RecorderConfig::from_env(
                trace_log_path(),
                crate::config::VERSION,
            ))
            .ok()
        })
        .flatten();
    #[cfg(feature = "trace")]
    install_crash_record(trace.clone());
    InstalledFeatures {
        #[cfg(feature = "trace")]
        trace,
        #[cfg(feature = "session-index")]
        session_index,
    }
}

/// Record a panic in the shared log before the default report: on the main
/// thread it ends the process, so it is the `fatal_crash` line `prime-agent
/// health` reports (TS's fatal-crash record) and the log is flushed first;
/// on another thread it is a `thread_panic` line. The previous hook still
/// prints the panic.
#[cfg(feature = "trace")]
fn install_crash_record(trace: Option<pa_trace::RecorderHandle>) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("unnamed");
        let error = info.to_string();
        if thread_name == "main" {
            tracing::error!(target: "pa_cli::crash", error, thread = thread_name, "fatal_crash");
            if let Some(trace) = &trace {
                let _ = trace.flush(Duration::from_millis(500));
            }
        } else {
            tracing::error!(target: "pa_cli::crash", error, thread = thread_name, "thread_panic");
        }
        previous(info);
    }));
}

/// Gate what the product and the enabled features load from a project and
/// run behind workspace trust: the project's `.mcp.json` server commands
/// (always; each server also needs its own approval), (feature `plugins`)
/// `.prime/agent/plugins/`, (feature `lsp`) the project's `.lsp.json`
/// server commands, (feature `rules`) the project's `.prime/rules/`. Idempotent; no I/O.
pub fn install_trust_gates() {
    pa_core::workspace_trust::register_gated_project_file(
        pa_core::mcp::MCP_JSON_FILE,
        "MCP servers",
    );
    #[cfg(feature = "lsp")]
    pa_core::workspace_trust::register_gated_project_file(
        pa_lsp::config::PROJECT_CONFIG_FILE,
        "language servers",
    );
    #[cfg(feature = "rules")]
    pa_core::workspace_trust::register_gated_project_file(
        pa_rules::PROJECT_RULES_DIR,
        "project rules",
    );
    #[cfg(feature = "plugins")]
    pa_core::workspace_trust::register_gated_project_dir(
        pa_plugins::PLUGINS_DIR,
        "WebAssembly plugins",
    );
}

/// Register what the enabled features publish in pa-core's process-wide
/// registries: (feature `guards`) pa-guards' checks as named built-in
/// checks (the rule store lists and relaxes them), (feature `rules`) the
/// `rule` refinement kind (a mechanical correction proposes a rule).
/// Idempotent; no I/O.
pub fn install_feature_registries() {
    #[cfg(feature = "guards")]
    for check in pa_guards::builtin_checks() {
        pa_core::features::checks::register_builtin_check(check);
    }
    #[cfg(feature = "rules")]
    pa_core::refinement::extension::register_refinement_extension(Arc::new(
        pa_rules::RuleProposals::new(),
    ));
}

/// Install the enabled features' provider credential sources and request
/// hooks: (feature `anthropic-auth`) the shared Anthropic account store for
/// the `anthropic` provider. Idempotent; no I/O.
pub fn install_credential_sources() {
    #[cfg(feature = "anthropic-auth")]
    pa_anthropic_auth::install();
}

/// (feature `refusal`) Install the content filter's request hooks when the
/// `contentFilter` setting is on.
#[cfg(feature = "refusal")]
pub fn install_refusal_hooks(settings: &pa_core::settings::SettingsManager) {
    if settings.get_content_filter() {
        pa_refusal::RefusalHooks::install_all();
        tracing::info!("Content filter enabled");
    }
}

/// Install the enabled features' external session sources: (feature
/// `cc-import`) Claude Code's transcripts, listed by the daemon and the
/// resume selector. Idempotent; no I/O (a listing reads the transcripts).
pub fn install_session_sources() {
    #[cfg(feature = "cc-import")]
    pa_cc_import::install();
}

/// Install the harness state documents' backend (feature `memory`): the
/// process's harness state is kept in the memory database of its agent dir,
/// and a file is imported on its first read. Without an agent dir nothing is
/// installed. No I/O: the database opens on the first harness access.
pub fn install_harness_documents() {
    #[cfg(feature = "memory")]
    if crate::config::require_agent_dir().is_ok() {
        pa_memory::install_harness_documents(&crate::config::get_agent_dir());
    }
}

/// The shared structured log (`<agentDir>/logs/agent.jsonl`).
#[cfg(feature = "trace")]
fn trace_log_path() -> std::path::PathBuf {
    crate::config::get_agent_dir()
        .join("logs")
        .join("agent.jsonl")
}

/// The log readers `pa-trace` provides.
#[cfg(feature = "trace")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TraceReader {
    /// `prime-agent trace <traceId|traceparent>`.
    Trace,
    /// `prime-agent health`.
    Health,
}

/// Run a reader over the agent log, print its output (stdout, then stderr),
/// record the `observability command used` adoption event, and answer the
/// exit code.
#[cfg(feature = "trace")]
pub(crate) fn run_trace_reader(reader: TraceReader, args: &[String]) -> i32 {
    let started = std::time::Instant::now();
    let log_path = trace_log_path();
    let (command, outcome) = match reader {
        TraceReader::Trace => ("trace", pa_trace::run_trace_command(args, &log_path)),
        TraceReader::Health => (
            "health",
            pa_trace::run_health_command(args, &log_path, crate::util_time::now_ms() as i64),
        ),
    };
    let pa_trace::CommandOutcome {
        code,
        stdout,
        stderr,
    } = outcome;
    for line in stdout {
        println!("{line}");
    }
    for line in stderr {
        eprintln!("{line}");
    }
    // `observability command used`: primitives only (command, exit class,
    // duration), delivered before the command exits like `update completed`;
    // a reader is never on a paint path.
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let agent_dir = crate::config::get_agent_dir();
    let settings = pa_core::settings::SettingsManager::create(&cwd, &agent_dir);
    if crate::mode::telemetry_disabled(&settings) {
        return code;
    }
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return code;
    };
    runtime.block_on(async {
        let client = pa_core::session_engine::telemetry::build_client(&settings, &agent_dir);
        let mut properties = pa_telemetry::base_properties("cli");
        properties.set("command", serde_json::Value::from(command));
        let outcome = match code {
            0 => "ok",
            2 => "unhealthy",
            _ => "error",
        };
        properties.set("outcome", serde_json::Value::from(outcome));
        properties.set("duration_ms", serde_json::Value::from(duration_ms));
        client.track("observability command used", properties);
        let _ = client.shutdown().await;
    });
    code
}

/// How long the process waits at exit for the features' background work.
const FEATURE_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// Give the installed features a bounded chance to finish background work
/// before the process exits; returns at once when none is installed.
pub fn flush_enabled_features() {
    pa_core::features::flush_installed(FEATURE_FLUSH_TIMEOUT);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each Cargo feature installs its crate, and nothing else is installed:
    /// `--no-default-features` installs none.
    #[test]
    fn the_build_installs_exactly_its_enabled_features() {
        let names: Vec<&str> = enabled_features()
            .iter()
            .map(|feature| feature.name())
            .collect();
        let expected: Vec<&str> = vec![
            #[cfg(feature = "recall")]
            "recall",
            #[cfg(feature = "toolforge")]
            "toolforge",
            #[cfg(feature = "workflow")]
            "workflow",
            #[cfg(feature = "learning")]
            "learning",
            #[cfg(feature = "dream")]
            "dream",
            #[cfg(feature = "anthropic-auth")]
            "anthropic-auth",
            #[cfg(feature = "ravo")]
            "ravo",
            #[cfg(feature = "ledger")]
            "ledger",
            #[cfg(feature = "memory")]
            "memory",
            #[cfg(feature = "retrieval")]
            "retrieval",
            #[cfg(feature = "context")]
            "context",
            #[cfg(feature = "web")]
            "web",
            #[cfg(feature = "lsp")]
            "lsp",
            #[cfg(feature = "permissions")]
            "permissions",
            #[cfg(feature = "hooks")]
            "hooks",
            #[cfg(feature = "plugins")]
            "plugins",
            #[cfg(feature = "observer")]
            "observer",
            #[cfg(feature = "advisor")]
            "advisor",
            #[cfg(feature = "rules")]
            "rules",
            #[cfg(feature = "guards")]
            "guards",
        ];
        assert_eq!(names, expected);
        // `cc-import` is not a session feature: it installs an external
        // session source (the agents view's and the resume selector's
        // Claude Code sessions), and nothing else installs one.
        install_session_sources();
        let sources: Vec<String> = pa_core::session::external_sessions::sources()
            .iter()
            .map(|source| source.source().to_string())
            .collect();
        let expected_sources: Vec<&str> = vec![
            #[cfg(feature = "cc-import")]
            "claude-code",
        ];
        assert_eq!(sources, expected_sources);
    }

    /// `--no-default-features` installs no credential source, so auth.json
    /// resolves every provider exactly as before. (The fork build is not
    /// installed here: its source reads the real `~/.anthropic-accounts`.)
    #[cfg(not(feature = "anthropic-auth"))]
    #[test]
    fn the_native_build_installs_no_credential_source() {
        install_credential_sources();
        assert!(pa_core::auth::credential_source("anthropic").is_none());
        assert!(pa_ai::request_hooks::request_hooks("anthropic").is_none());
    }

    /// A project's `.mcp.json` (server commands it would start) is gated
    /// behind workspace trust in every build, like `.lsp.json`.
    #[test]
    fn a_project_mcp_json_needs_a_trusted_workspace() {
        let home = tempfile::tempdir().unwrap();
        let agent_dir = home.path().join("agent");
        let cwd = home.path().join("repo");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        install_trust_gates();
        std::fs::write(
            cwd.join(pa_core::mcp::MCP_JSON_FILE),
            r#"{"mcpServers": {"x": {"command": "x"}}}"#,
        )
        .unwrap();
        assert!(!pa_core::workspace_trust::evaluate(&cwd, &agent_dir).is_trusted());
        pa_core::workspace_trust::record(
            &cwd,
            &agent_dir,
            pa_core::workspace_trust::TrustDecision::Trusted,
        )
        .unwrap();
        assert!(pa_core::workspace_trust::evaluate(&cwd, &agent_dir).is_trusted());
    }
}
