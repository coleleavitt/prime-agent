//! `prime-agent learning` (pa-learning), composed behind the `learning`
//! feature: the command lives in `pa_learning::command`; this wiring
//! supplies stdout, stderr, the wall clock and the agent dir, and emits the
//! `learning_report` adoption event.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pa_learning::command::{LearningCommandIo, LearningRunReport, run_learning_command};
use pa_learning::issues::command::{IssueCommandContext, run_issue_command};
use pa_learning::lessons::ProjectMemory;

/// Where this build keeps a project's memory: the memory database when the
/// `memory` feature is built (it is the store those files were imported
/// into), else the files.
pub(crate) const PROJECT_MEMORY: ProjectMemory = if cfg!(feature = "memory") {
    ProjectMemory::Database
} else {
    ProjectMemory::Files
};

/// The process's stdout/stderr and the wall clock.
struct StdIo;

impl LearningCommandIo for StdIo {
    fn stdout(&mut self, line: &str) {
        println!("{line}");
    }

    fn stderr(&mut self, line: &str) {
        eprintln!("{line}");
    }

    fn now(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            })
    }
}

/// How long the event may take to reach its sinks after the report is
/// printed (the command has finished; nothing waits on paint here).
const TELEMETRY_FLUSH_BUDGET: Duration = Duration::from_secs(2);

/// Run the command and return its exit code.
pub(crate) fn run(args: &[String]) -> i32 {
    let started = Instant::now();
    let outcome = run_learning_command(args, &crate::config::get_agent_dir(), &mut StdIo);
    if let Some(report) = outcome.report {
        track(&report, started.elapsed());
    }
    outcome.exit_code
}

/// Run `learning issues|consolidate|show|fix|accept|reject|lessons` (`args` starts at the
/// subcommand) and return its exit code.
pub(crate) fn run_issues(args: &[String], agent_dir: &Path, cwd: &Path) -> i32 {
    let started = Instant::now();
    let context = IssueCommandContext {
        agent_dir: agent_dir.to_path_buf(),
        cwd: cwd.to_path_buf(),
        exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from(crate::config::APP_NAME)),
        project_memory: PROJECT_MEMORY,
    };
    let outcome = run_issue_command(args, &context, &mut StdIo);
    if let Some(report) = outcome.report {
        track(&report, started.elapsed());
    }
    outcome.exit_code
}

/// The `learning_report` properties: vocabularies and counts only.
fn properties(report: &LearningRunReport, elapsed: Duration) -> pa_telemetry::Properties {
    let mut properties = pa_telemetry::base_properties("cli");
    properties.set(
        "subcommand",
        serde_json::Value::from(report.subcommand.as_str()),
    );
    properties.set("outcome", serde_json::Value::from(report.outcome.as_str()));
    properties.set("days", serde_json::Value::from(report.days));
    properties.set("sealed", serde_json::Value::from(report.sealed));
    properties.set("backfill", serde_json::Value::from(report.backfill));
    properties.set(
        "duration_ms",
        serde_json::Value::from(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)),
    );
    properties
}

/// Emit `learning_report` through the product client unless telemetry is
/// off. The client needs a runtime of its own; a helper thread hosts it so
/// a caller already inside one is never re-entered.
fn track(report: &LearningRunReport, elapsed: Duration) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let agent_dir = crate::config::get_agent_dir();
    let settings = pa_core::settings::SettingsManager::create(&cwd, &agent_dir);
    if crate::mode::telemetry_disabled(&settings) {
        return;
    }
    let properties = properties(report, elapsed);
    let worker = std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        runtime.block_on(async {
            let client = pa_core::session_engine::telemetry::build_client(&settings, &agent_dir);
            client.track("learning_report", properties);
            let _ = tokio::time::timeout(TELEMETRY_FLUSH_BUDGET, client.shutdown()).await;
        });
    });
    let _ = worker.join();
}
