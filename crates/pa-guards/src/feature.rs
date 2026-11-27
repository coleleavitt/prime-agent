//! `GuardsFeature`: the `SessionFeature` that wires the guards into a session.
//!
//! - [`SessionFeature::after_tool_call`]: when a kernel cell reports files it
//!   wrote (`fileWrites`), run the scoped slop guard over each and append the
//!   findings to the result the model sees.
//! - [`SessionFeature::after_tool_call`] also runs the scaffold detector
//!   over the lines each write added (`todo!()`, placeholders, stubs at
//!   medium severity or above) and appends a reminder; like the slop guard
//!   it asks the built-in check policy first (`guards.scaffold`), so a
//!   retired `pa-guards-scaffold` rule or an `allow-rule` override on the
//!   line (or the line above) silences it.
//! - [`SessionFeature::after_tool_call`] also appends the steering
//!   reminders of `crate::steer`: structural greps run through subprocess, blocked
//!   fetches, `sed -i` on config or run-time file lists, unbounded bundle
//!   greps, plain-Python writes to source; first match then every fifth.
//! - With `PRIME_AGENT_SOURCE_WRITES=edit-only`,
//!   [`SessionFeature::review_tool_call`] refuses a cell that writes project
//!   source with plain Python before it runs.
//! - [`SessionFeature::before_agent_stop`]: when a turn ends, decide whether the
//!   agent stalled and, if so, return a reason that keeps it going.
//!
//! The task-completion scaffold gate is deliberately left unwired: prime-agent's
//! task state lives in a Python skill, not a native tool, so there is no
//! tool-call seam to gate yet.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use pa_core::features::checks::{self, CheckDecision, CheckHit};
use pa_core::features::{
    AgentStopObservation,
    FeatureFuture,
    FeatureVerdict,
    SessionFeature,
    SessionFeatureContext,
    ToolCallObservation,
    ToolResultObservation,
};

use crate::scaffold_detector::{self, ScaffoldFinding, Severity};
use crate::steer::{self, Steer};
use crate::{continuation, slop_guard};

/// The source extensions the slop guard reads.
fn is_source(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("rs" | "ts" | "tsx" | "py" | "go" | "js" | "jsx")
    )
}

/// The previous (committed) content of `path`, for scoping. `None` leaves the
/// slop guard in whole-file mode for that file.
fn git_head_blob(cwd: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(cwd).unwrap_or(path);
    let out = std::process::Command::new("git")
        .args(["show", &format!("HEAD:{}", rel.display())])
        .current_dir(cwd)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The scaffold findings of `text` (written at `path`) on lines `old` (the
/// committed content, when there is one) did not already have, at medium
/// severity or above (weaker signals only matter in aggregate).
pub(crate) fn introduced_scaffold(
    path: &Path,
    text: &str,
    old: Option<&str>,
) -> Vec<ScaffoldFinding> {
    if scaffold_detector::is_self_referential(path) {
        return Vec::new();
    }
    let mut old_lines: HashMap<&str, usize> = HashMap::new();
    for line in old.unwrap_or_default().lines() {
        *old_lines.entry(line.trim()).or_insert(0) += 1;
    }
    let added: std::collections::HashSet<usize> = text
        .lines()
        .enumerate()
        .filter_map(|(index, line)| match old_lines.get_mut(line.trim()) {
            Some(count) if *count > 0 => {
                *count -= 1;
                None
            }
            _ => Some(index + 1),
        })
        .collect();
    scaffold_detector::scan_text(text, scaffold_detector::is_test_path(path))
        .into_iter()
        .filter(|finding| finding.severity >= Severity::Medium && added.contains(&finding.line))
        .collect()
}

/// What the check policy reads for the scaffold findings of `text`: each
/// finding's line and the line above (where an `allow-rule` override sits).
fn scaffold_policy_input(text: &str, findings: &[ScaffoldFinding]) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut wanted: Vec<usize> = findings
        .iter()
        .flat_map(|finding| [finding.line.saturating_sub(1), finding.line])
        .filter(|line| *line >= 1)
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    wanted
        .into_iter()
        .filter_map(|line| lines.get(line - 1).copied())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The guards feature. Its only state counts the steering matches per
/// session, for the reminders' throttle.
#[derive(Debug, Default)]
pub struct GuardsFeature {
    steer_counts: Mutex<HashMap<(String, Steer), u32>>,
}

impl GuardsFeature {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The steering reminders one python cell's result earns now.
    fn steering(
        &self,
        context: &SessionFeatureContext,
        result: &ToolResultObservation,
    ) -> Vec<String> {
        if result.tool_name != "python_repl" {
            return Vec::new();
        }
        let code = result
            .args
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let strings = |field: &str, key: Option<&str>| -> Vec<String> {
            result
                .host_facts
                .get(field)
                .and_then(serde_json::Value::as_array)
                .map(|records| {
                    records
                        .iter()
                        .filter_map(|record| match key {
                            Some(key) => record.get(key)?.as_str().map(str::to_string),
                            None => record.as_str().map(str::to_string),
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let commands = strings("bashCommands", Some("command"));
        let writes = strings("fileWrites", None);
        let output: String = result
            .content
            .iter()
            .filter_map(|part| match part {
                pa_agent::types::ToolResultContent::Text(text) => Some(text.text.as_str()),
                pa_agent::types::ToolResultContent::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let found = steer::detect(&steer::Cell {
            code,
            commands: &commands,
            output: &output,
            writes: &writes,
            project: &context.cwd,
            grep_guard_off: pa_bash::is_truthy_env_value(
                std::env::var(pa_bash::GuardKind::Grep.bypass_env())
                    .ok()
                    .as_deref(),
            ),
        });
        let mut counts = self
            .steer_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        found
            .into_iter()
            .filter(|reminder| {
                let count = counts
                    .entry((context.session_id.clone(), reminder.habit))
                    .or_insert(0);
                *count += 1;
                steer::due(*count)
            })
            .map(|reminder| reminder.text)
            .collect()
    }
}

impl SessionFeature for GuardsFeature {
    fn name(&self) -> &'static str {
        "guards"
    }

    fn after_tool_call(
        &self,
        context: &Arc<SessionFeatureContext>,
        result: &ToolResultObservation,
    ) -> FeatureFuture<Option<String>> {
        // Only act on a cell that reported files it wrote.
        let writes: Vec<PathBuf> = result
            .host_facts
            .get("fileWrites")
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        let reminders = self.steering(context, result);
        if writes.is_empty() {
            let text = (!reminders.is_empty()).then(|| reminders.join("\n"));
            return Box::pin(async move { text });
        }
        let cwd = context.cwd.clone();
        let context = Arc::clone(context);
        Box::pin(async move {
            let mut out = String::new();
            let mut scaffold = String::new();
            for path in writes.iter().filter(|p| is_source(p)) {
                let Ok(src_text) = std::fs::read_to_string(path) else {
                    continue;
                };
                let old = git_head_blob(&cwd, path);
                let stubs = introduced_scaffold(path, &src_text, old.as_deref());
                if !stubs.is_empty()
                    && checks::decide(
                        &context,
                        crate::checks::SCAFFOLD,
                        &scaffold_policy_input(&src_text, &stubs),
                        &crate::checks::scaffold_hits(&stubs),
                    ) == CheckDecision::Act
                {
                    let name = path.strip_prefix(&cwd).unwrap_or(path).display();
                    for finding in &stubs {
                        scaffold.push_str(&format!(
                            "{name}:{} {}\n",
                            finding.line,
                            crate::checks::scaffold_message(finding)
                        ));
                    }
                }
                let report =
                    slop_guard::run_all_checks_with_old(path, &src_text, old.as_deref(), &cwd);
                // A rule store may relax the check (a retired built-in
                // rule); without one it always reports.
                if report.has_findings
                    && checks::decide(
                        &context,
                        crate::checks::SLOP,
                        &path.display().to_string(),
                        &crate::checks::slop_hits(&report),
                    ) == CheckDecision::Relax
                {
                    continue;
                }
                let body = slop_guard::format_report(&report);
                if !body.is_empty() {
                    let name = path.strip_prefix(&cwd).unwrap_or(path).display();
                    out.push_str(&format!("{name}\n{body}"));
                }
            }
            let mut parts: Vec<String> = reminders;
            if !out.is_empty() {
                parts.push(format!("Slop Guard (scoped to your changes):\n{out}"));
            }
            if !scaffold.is_empty() {
                parts.push(format!(
                    "Scaffold detector (lines this cell added): finish these before calling the work done.\n{}",
                    scaffold.trim_end()
                ));
            }
            (!parts.is_empty()).then(|| parts.join("\n"))
        })
    }

    fn review_tool_call(
        &self,
        context: &Arc<SessionFeatureContext>,
        call: &ToolCallObservation,
    ) -> FeatureFuture<FeatureVerdict> {
        let edit_only = std::env::var(steer::SOURCE_WRITES_ENV)
            .is_ok_and(|value| value.trim().eq_ignore_ascii_case("edit-only"));
        let refusal = (call.tool_name == "python_repl")
            .then(|| call.args.get("code").and_then(serde_json::Value::as_str))
            .flatten()
            .and_then(|code| {
                steer::refuse_plain_source_write(code, edit_only).or_else(|| {
                    // A rule store may relax the check (a retired or draft
                    // built-in rule, an `allow-rule` override in the cell).
                    steer::refuse_text_definition_lookup(code).filter(|message| {
                        checks::decide(
                            context,
                            crate::checks::TEXT_SEARCH,
                            code,
                            &[CheckHit {
                                line: 1,
                                message: message.clone(),
                            }],
                        ) == CheckDecision::Act
                    })
                })
            });
        Box::pin(async move { refusal.map_or(FeatureVerdict::Allow, FeatureVerdict::Block) })
    }

    fn on_session_end(&self, context: &Arc<SessionFeatureContext>, _reason: &str) {
        self.steer_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(session_id, _), _| *session_id != context.session_id);
    }

    fn before_agent_stop(
        &self,
        context: &Arc<SessionFeatureContext>,
        stop: &AgentStopObservation,
    ) -> FeatureFuture<Option<String>> {
        let text = stop.last_assistant_message.clone();
        let already = stop.continued;
        let mode = pa_core::settings::SettingsManager::create(&context.cwd, &context.agent_dir)
            .experimental()
            .continue_mode;
        Box::pin(async move {
            if text.trim().is_empty()
                || continuation::looks_like_provider_error(&text)
                || continuation::assistant_is_waiting(&text)
            {
                return None;
            }
            // Do not continue twice in a run unless explicitly allowed.
            if already
                && !matches!(
                    std::env::var("PA_GUARDS_CONTINUE_REPEAT").as_deref(),
                    Ok("1")
                )
            {
                return None;
            }
            mode.text_stalls(&text)
                .then(|| continuation::ContinueReason::Stalled.nudge())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_stubs_a_write_added_are_reported() {
        let path = Path::new("/repo/src/lib.rs");
        let old = "fn a() { todo!() }\nfn b() -> u32 { 1 }\n";
        let new =
            "fn a() { todo!() }\nfn b() -> u32 { 1 }\nfn c() { unimplemented!() }\n// for now\n";
        let found = introduced_scaffold(path, new, Some(old));
        assert_eq!(
            found.iter().map(|finding| finding.line).collect::<Vec<_>>(),
            [3]
        );
        // With no committed content every line is new; a low-severity
        // hedge alone is not reported.
        assert_eq!(introduced_scaffold(path, new, None).len(), 2);
        assert!(introduced_scaffold(path, "// for now\n", None).is_empty());
        // The detector's own pattern lists never trip it.
        assert!(introduced_scaffold(Path::new("/r/scaffold_detector.rs"), new, None).is_empty());
        assert_eq!(
            scaffold_policy_input(new, &found),
            "fn b() -> u32 { 1 }\nfn c() { unimplemented!() }"
        );
    }
}
