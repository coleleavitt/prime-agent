//! `RulesFeature`: the rules at the points where the model's work becomes
//! real.
//!
//! - Before a command runs (`bash.run`, the `bash` tool): `scope: bash`.
//! - Before a cell runs (`python_repl`): `scope: cell` over its source.
//! - Before any reviewed host request: `scope: host_request` over its type
//!   and payload.
//! - After a write (the `python_repl` result's `fileWrites` host fact,
//!   which the `edit` skill's writes reach, and the `edit` tool):
//!   `scope: code` over the lines the write changed. The file's content
//!   before the write is snapshotted when the write asks permission
//!   (`file.edit`, the `edit` tool's call); a plain Python write is
//!   compared with the committed blob, and an untracked file counts as all
//!   new.
//!
//! A `refuse` finding refuses the command, the cell or the request, and
//! after a write turns the result into an error the model must fix. `warn`
//! and `remind` findings are queued and reach the model as a hidden
//! `<rule-findings>` reminder at the run's next boundary (or with the next
//! prompt). Hits, refusals and overrides are counted in
//! `<agent dir>/rules/stats.json`, and a rule whose counts cross the
//! lifecycle thresholds is promoted or retired (`crate::lifecycle`).
//!
//! Built-in rules (`crate::builtin`) keep acting where their checks always
//! did. The feature relaxes them: a `bash.run` whose built-in rule is a
//! draft, retired, or overridden in the command
//! (`# pa: allow-rule <id> -- <reason>`) gets the guard added to the
//! request's `allow` list; pa-guards' checks ask [`CheckPolicy::decide`].
//!
//! The encyclopedia: when a cell or an edit touches a file a code rule's
//! `paths` cover, the rule's id and summary reach the model once per
//! session in a hidden `<rules-for-files>` reminder (at most
//! `encyclopediaPerSession`), so it learns the local rules before it trips
//! them.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use pa_core::features::checks::{CheckDecision, CheckHit, CheckPolicy};
use pa_core::features::{
    FeatureFuture,
    FeatureReview,
    FeatureVerdict,
    HostRequestObservation,
    PromptDecision,
    SessionFeature,
    SessionFeatureContext,
    ToolBatchObservation,
    ToolCallObservation,
    ToolResultNote,
    ToolResultObservation,
};
use pa_core::kernel::shared::{HostRequestHandlers, HostRequestPayload, host_handler};
use serde_json::Value;

use crate::diff::changed_lines;
use crate::finding::{Finding, OVERRIDE_RULE_ID, Overridden, override_anywhere};
use crate::lifecycle::{self, ChangedBy};
use crate::requests;
use crate::rule::{Action, LifecycleState, Origin, Scope};
use crate::scan::{relative_path, scan_file_text, scan_text};
use crate::settings::RulesSettings;
use crate::stats::{self, StatsDelta};
use crate::store::{RuleSet, Sources, project_rules_dir, rule_files, user_rules_dir};

/// The biggest file a write snapshot keeps (larger ones count as all new).
const MAX_SNAPSHOT_BYTES: u64 = 2 * 1024 * 1024;

/// How the feature decides whether a workspace's project rules apply in
/// full (`cwd`, `agent_dir`); tests substitute a fixed answer.
pub type TrustProbe = Arc<dyn Fn(&Path, &Path) -> bool + Send + Sync>;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A loaded set's key: the session's cwd and agent dir.
type SetKey = (PathBuf, PathBuf);

/// What a rule directory looked like when its set was loaded.
type Stamp = Vec<(PathBuf, u64, Option<SystemTime>)>;

fn dir_stamp(dir: &Path) -> Stamp {
    let mut files = rule_files(dir);
    // The recorded lifecycle states change what the rules do.
    files.push(dir.join(lifecycle::LIFECYCLE_FILE));
    if let Ok(entries) = std::fs::read_dir(dir.join(crate::baseline::BASELINES_DIR)) {
        files.extend(entries.filter_map(Result::ok).map(|entry| entry.path()));
    }
    files
        .into_iter()
        .map(|file| {
            let meta = std::fs::metadata(&file).ok();
            let len = meta.as_ref().map_or(0, std::fs::Metadata::len);
            let modified = meta.and_then(|meta| meta.modified().ok());
            (file, len, modified)
        })
        .collect()
}

/// One session's state.
#[derive(Default)]
struct SessionRules {
    /// File contents before a write (`None`: the file did not exist).
    snapshots: HashMap<PathBuf, Option<String>>,
    /// `warn` / `remind` lines waiting for the next boundary.
    pending: Vec<String>,
    /// Encyclopedia lines waiting for the next boundary.
    encyclopedia: Vec<String>,
    /// Rules the encyclopedia already surfaced in this session.
    surfaced: HashSet<String>,
    /// The session's settings, read once.
    settings: Option<Arc<RulesSettings>>,
    /// Whether the session was already told its enforced guards.
    guards_told: bool,
}

/// The loaded rule sets, shared by the hooks and the `rules.*` handlers.
struct RuleSets {
    trust: TrustProbe,
    /// The last loaded set per (cwd, agent dir), with the stamp it was
    /// loaded at.
    sets: Mutex<HashMap<SetKey, (Stamp, Arc<RuleSet>)>>,
}

impl RuleSets {
    /// The session's rules, reloaded when a rule file changed.
    fn get(&self, context: &SessionFeatureContext) -> Arc<RuleSet> {
        let user = user_rules_dir(&context.agent_dir);
        let project = project_rules_dir(&context.cwd);
        let mut stamp = dir_stamp(&user);
        stamp.extend(dir_stamp(&project));
        let key = (context.cwd.clone(), context.agent_dir.clone());
        if let Some((known, set)) = lock(&self.sets).get(&key)
            && *known == stamp
        {
            return Arc::clone(set);
        }
        let project_trusted =
            !rule_files(&project).is_empty() && (self.trust)(&context.cwd, &context.agent_dir);
        let set = Arc::new(RuleSet::load(&Sources {
            user_dir: Some(user),
            project_dir: Some(project),
            project_trusted,
            agent_dir: Some(context.agent_dir.clone()),
            builtins: true,
        }));
        for error in &set.errors {
            tracing::warn!(target: "pa_rules", %error, "rule not loaded");
        }
        lock(&self.sets).insert(key, (stamp, Arc::clone(&set)));
        set
    }
}

/// The rules feature.
pub struct RulesFeature {
    sets: Arc<RuleSets>,
    sessions: Mutex<HashMap<String, SessionRules>>,
}

impl std::fmt::Debug for RulesFeature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RulesFeature").finish_non_exhaustive()
    }
}

impl Default for RulesFeature {
    fn default() -> Self {
        Self::new()
    }
}

impl RulesFeature {
    /// The product's feature: project rules apply in full in a trusted
    /// workspace (`pa_core::workspace_trust`).
    #[must_use]
    pub fn new() -> Self {
        Self::with_trust(Arc::new(|cwd: &Path, agent_dir: &Path| {
            pa_core::workspace_trust::evaluate(cwd, agent_dir).is_trusted()
        }))
    }

    /// A feature whose workspaces' trust `trust` decides (tests,
    /// embedders).
    #[must_use]
    pub fn with_trust(trust: TrustProbe) -> Self {
        Self {
            sets: Arc::new(RuleSets {
                trust,
                sets: Mutex::new(HashMap::new()),
            }),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn rules(&self, context: &SessionFeatureContext) -> Arc<RuleSet> {
        self.sets.get(context)
    }

    fn with_session<R>(
        &self,
        context: &SessionFeatureContext,
        f: impl FnOnce(&mut SessionRules) -> R,
    ) -> R {
        let mut sessions = lock(&self.sessions);
        f(sessions.entry(context.session_id.clone()).or_default())
    }

    /// Account for `outcome` (stats and pending reminders); the refusal
    /// text when a finding refuses.
    fn settle(&self, context: &SessionFeatureContext, outcome: &Overridden) -> Option<String> {
        let mut delta = StatsDelta::default();
        let mut refusals = Vec::new();
        let mut reminders = Vec::new();
        for finding in &outcome.kept {
            delta.hits.push(finding.rule_id.clone());
            match finding.action {
                Action::Refuse => {
                    delta.refusals.push(finding.rule_id.clone());
                    refusals.push(finding);
                }
                Action::Warn | Action::Remind => reminders.push(finding.line_text()),
            }
        }
        delta.overrides.extend(
            outcome
                .suppressed
                .iter()
                .map(|(finding, _)| finding.rule_id.clone()),
        );
        self.record(context, &delta, reminders);
        (!refusals.is_empty()).then(|| refusal_text(&refusals))
    }

    /// Count `delta`, queue `reminders`, and move the counted rules whose
    /// counts crossed the lifecycle thresholds.
    fn record(
        &self,
        context: &SessionFeatureContext,
        delta: &StatsDelta,
        mut reminders: Vec<String>,
    ) {
        stats::record(&context.agent_dir, delta, stats::now_ms());
        if !delta.is_empty() {
            reminders.extend(self.auto_lifecycle(context, delta));
        }
        if !reminders.is_empty() {
            self.with_session(context, |session| session.pending.extend(reminders));
        }
    }

    fn settings(&self, context: &SessionFeatureContext) -> Arc<RulesSettings> {
        if let Some(settings) = self.with_session(context, |session| session.settings.clone()) {
            return settings;
        }
        let settings = Arc::new(RulesSettings::load(&context.cwd, &context.agent_dir));
        self.with_session(context, |session| {
            session.settings = Some(Arc::clone(&settings));
        });
        settings
    }

    /// Promote or retire the rules `delta` counted whose counts crossed the
    /// thresholds; one reminder line per change.
    fn auto_lifecycle(&self, context: &SessionFeatureContext, delta: &StatsDelta) -> Vec<String> {
        let ids: BTreeSet<&String> = delta
            .hits
            .iter()
            .chain(&delta.overrides)
            .filter(|id| id.as_str() != OVERRIDE_RULE_ID)
            .collect();
        let set = self.rules(context);
        let settings = self.settings(context);
        let counts = stats::read(&context.agent_dir);
        let records = lifecycle::read(&context.agent_dir);
        let mut lines = Vec::new();
        for id in ids {
            let (Some(loaded), Some(own)) = (set.find(id), counts.rules.get(id)) else {
                continue;
            };
            let Some((to, reason)) =
                lifecycle::due(&records, &loaded.rule, loaded.state, own, &settings)
            else {
                continue;
            };
            match lifecycle::change(
                &context.agent_dir,
                &loaded.rule,
                to,
                ChangedBy::Auto,
                Some(reason.clone()),
                own,
                stats::now_ms(),
            ) {
                Ok(_) => {
                    tracing::info!(target: "pa_rules", rule = %id, to = to.name(), %reason, "rule lifecycle changed");
                    lines.push(format!("rule {id} is now {} ({reason})", to.name()));
                }
                Err(error) => {
                    tracing::warn!(target: "pa_rules", rule = %id, %error, "rule lifecycle change failed");
                }
            }
        }
        lines
    }

    /// Check a command (`bash.run`, the `bash` tool).
    fn check_command(&self, context: &SessionFeatureContext, command: &str) -> Option<String> {
        let set = self.rules(context);
        // Built-in bash rules act through the guard pipeline
        // (`Self::relax_bash_builtins`).
        let outcome = scan_text(&set, Scope::Bash, command, "<command>", |loaded| {
            loaded.rule.origin != Origin::Builtin
        });
        self.settle(context, &outcome)
    }

    /// Check a cell's source.
    fn check_cell(&self, context: &SessionFeatureContext, code: &str) -> Option<String> {
        let set = self.rules(context);
        // Built-in cell rules act through their own feature's hook
        // (`CheckPolicy`).
        let outcome = scan_text(&set, Scope::Cell, code, "<cell>", |loaded| {
            loaded.rule.origin != Origin::Builtin
        });
        self.settle(context, &outcome)
    }

    /// Check a host request's type and payload.
    fn check_request(
        &self,
        context: &SessionFeatureContext,
        request_type: &str,
        data: &Value,
    ) -> Option<String> {
        let set = self.rules(context);
        if !set
            .rules
            .iter()
            .any(|loaded| loaded.rule.applies_to_request(request_type))
        {
            return None;
        }
        let text = format!("{request_type} {data}");
        let outcome = scan_text(&set, Scope::HostRequest, &text, request_type, |loaded| {
            loaded.rule.applies_to_request(request_type)
        });
        self.settle(context, &outcome)
    }

    /// Remember `path`'s content before a write (the first snapshot of a
    /// path wins until the call's result is checked).
    fn snapshot(&self, context: &SessionFeatureContext, path: &str) {
        let path = absolute(&context.cwd, path);
        self.with_session(context, |session| {
            if session.snapshots.contains_key(&path) {
                return;
            }
            let before = match std::fs::metadata(&path) {
                Ok(meta) if meta.len() <= MAX_SNAPSHOT_BYTES => std::fs::read_to_string(&path).ok(),
                Ok(_) | Err(_) => None,
            };
            session.snapshots.insert(path, before);
        });
    }

    /// Check the changed lines of the files a call wrote; the refusal text
    /// when a finding refuses.
    fn check_writes(&self, context: &SessionFeatureContext, paths: &[PathBuf]) -> Option<String> {
        let set = self.rules(context);
        if !set
            .rules
            .iter()
            .any(|loaded| loaded.rule.scope == Scope::Code)
        {
            self.with_session(context, |session| session.snapshots.clear());
            return None;
        }
        let snapshots =
            self.with_session(context, |session| std::mem::take(&mut session.snapshots));
        let mut total = Overridden::default();
        let mut baselines = set.baselines();
        for path in paths {
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            let old = match snapshots.get(path) {
                Some(old) => old.clone(),
                None => committed_blob(&context.cwd, path),
            };
            let changed = changed_lines(old.as_deref(), &text);
            if changed.is_empty() {
                continue;
            }
            let relative = relative_path(&context.cwd, path);
            let report = scan_file_text(&set, &relative, &text, &mut baselines);
            let touches = |finding: &Finding| touches_lines(finding, &changed);
            total.kept.extend(
                report
                    .findings
                    .into_iter()
                    .filter(|finding| touches(finding)),
            );
            total.suppressed.extend(
                report
                    .overridden
                    .into_iter()
                    .filter(|(finding, _)| touches(finding)),
            );
        }
        self.settle(context, &total)
    }

    /// The pending reminders, drained.
    /// The enforced refusals on commands, cells and host requests, once per
    /// session: telling the agent up front costs one short list, while
    /// learning each guard by being refused cost dozens of sessions each
    /// (self-matching `pkill -f` 50, sudo 42, sleep loops 26).
    fn guards_once(&self, context: &SessionFeatureContext) -> Option<String> {
        if self.with_session(context, |session| {
            std::mem::replace(&mut session.guards_told, true)
        }) {
            return None;
        }
        guards_text(&self.rules(context))
    }

    fn take_reminder(&self, context: &SessionFeatureContext) -> Option<String> {
        let (pending, encyclopedia) = self.with_session(context, |session| {
            (
                std::mem::take(&mut session.pending),
                std::mem::take(&mut session.encyclopedia),
            )
        });
        let parts: Vec<String> = [
            (!pending.is_empty()).then(|| reminder_text(&pending)),
            (!encyclopedia.is_empty()).then(|| encyclopedia_text(&encyclopedia)),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join("\n"))
    }

    /// Queue the encyclopedia lines of the code rules whose `paths` cover
    /// `paths` and that this session has not seen yet.
    fn surface(&self, context: &SessionFeatureContext, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let settings = self.settings(context);
        if !settings.encyclopedia {
            return;
        }
        let set = self.rules(context);
        let relatives: Vec<String> = paths
            .iter()
            .filter(|path| path.starts_with(&context.cwd))
            .map(|path| relative_path(&context.cwd, path))
            .collect();
        let candidates: Vec<(String, String)> = set
            .rules
            .iter()
            .filter(|loaded| loaded.action.is_some())
            .filter(|loaded| {
                relatives
                    .iter()
                    .any(|relative| loaded.rule.covers_path(relative))
            })
            .map(|loaded| (loaded.rule.id.clone(), encyclopedia_line(loaded)))
            .collect();
        if candidates.is_empty() {
            return;
        }
        self.with_session(context, |session| {
            for (id, line) in candidates {
                if session.surfaced.len() >= settings.encyclopedia_per_session {
                    break;
                }
                if session.surfaced.insert(id) {
                    session.encyclopedia.push(line);
                }
            }
        });
    }

    /// Relax the built-in bash rules a `bash.run`/`bash.check` payload's
    /// command meets: a draft, warn, remind or retired built-in rule, or one
    /// the command overrides with a reason, gets its guard added to the
    /// payload's `allow` list. Counts each finding. The rewritten payload
    /// (when one changed), or the refusal an override without a reason
    /// earns.
    fn relax_bash_builtins(
        &self,
        context: &SessionFeatureContext,
        data: &Value,
    ) -> Result<Option<Value>, String> {
        let (Some(command), Some(allow)) = (
            data.get("command").and_then(Value::as_str),
            data.get("allow").and_then(Value::as_array),
        ) else {
            // `guards: false` (no allow list): the call runs unguarded.
            return Ok(None);
        };
        let listed = |key: &str, field: &str| {
            data.get(field)
                .and_then(Value::as_array)
                .is_some_and(|list| list.iter().any(|item| item.as_str() == Some(key)))
        };
        let cwd = data
            .get("cwd")
            .and_then(Value::as_str)
            .map_or_else(|| context.cwd.clone(), PathBuf::from);
        let set = self.rules(context);
        let mut added: Vec<Value> = Vec::new();
        let mut delta = StatsDelta::default();
        let mut reminders = Vec::new();
        let mut refusal = None;
        for loaded in set
            .rules
            .iter()
            .filter(|loaded| loaded.rule.origin == Origin::Builtin)
        {
            let Some(guard) = loaded
                .rule
                .builtin_key()
                .and_then(crate::builtin::bash_guard)
            else {
                continue;
            };
            let key = guard.key();
            if listed(key, "launchBypass") {
                continue;
            }
            let Some(message) = crate::builtin::bash_refusal(guard, command, &cwd) else {
                continue;
            };
            let id = loaded.rule.id.clone();
            if listed(key, "allow") {
                // The call's own bypass (`allow_<guard>=True`) is an override.
                delta.overrides.push(id);
                continue;
            }
            match override_anywhere(command, &id) {
                Some(true) => {
                    delta.overrides.push(id);
                    added.push(Value::String(key.to_string()));
                    continue;
                }
                Some(false) => {
                    refusal = Some(format!(
                        "Refused by the rules: `pa: allow-rule {id}` needs a reason: `# pa: allow-rule {id} -- <why>`"
                    ));
                    delta.hits.push(id);
                    continue;
                }
                None => {}
            }
            match loaded.action {
                // The guard pipeline refuses with its own message.
                Some(Action::Refuse) => {
                    delta.hits.push(id.clone());
                    delta.refusals.push(id);
                }
                Some(Action::Warn | Action::Remind) => {
                    delta.hits.push(id.clone());
                    reminders.push(format!(
                        "<command>:1:1 {id} ({}) {message}",
                        loaded.state.name()
                    ));
                    added.push(Value::String(key.to_string()));
                }
                None => added.push(Value::String(key.to_string())),
            }
        }
        self.record(context, &delta, reminders);
        if let Some(refusal) = refusal {
            return Err(refusal);
        }
        if added.is_empty() {
            return Ok(None);
        }
        let mut updated = data.clone();
        let mut list = allow.clone();
        list.extend(added);
        updated["allow"] = Value::Array(list);
        Ok(Some(updated))
    }
}

fn touches_lines(finding: &Finding, changed: &BTreeSet<usize>) -> bool {
    changed
        .range(finding.line..=finding.end_line.max(finding.line))
        .next()
        .is_some()
}

fn absolute(cwd: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// The committed content of `path` (`None` when it is not tracked).
fn committed_blob(cwd: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(cwd).ok()?;
    let output = std::process::Command::new("git")
        .args(["show", &format!("HEAD:{}", relative.display())])
        .current_dir(cwd)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The text a refusing finding answers with.
fn refusal_text(findings: &[&Finding]) -> String {
    let mut text = String::from("Refused by the project's rules:\n");
    for finding in findings {
        text.push_str("- ");
        text.push_str(&finding.line_text());
        text.push('\n');
    }
    text.push_str(
        "Fix the code (`rlm.rules.show(\"<id>\")` explains a rule with examples). If the rule \
         is wrong here, say why in place: `# pa: allow-rule <id> -- <reason>` (or `//`) on the \
         line or the line above.",
    );
    text
}

/// The hidden reminder for queued `warn` / `remind` findings.
fn reminder_text(lines: &[String]) -> String {
    let mut text = String::from(
        "<rule-findings>\nRules flagged what you just did (not refused; `rlm.rules.show(\"<id>\")` explains one):\n",
    );
    for line in lines {
        text.push_str("- ");
        text.push_str(line);
        text.push('\n');
    }
    text.push_str("</rule-findings>");
    text
}

/// The paths a finished tool call wrote: a Python cell's `fileWrites`
/// host fact, or the `edit` tool's `path`.
fn written_paths(result: &ToolResultObservation, cwd: &Path) -> Vec<PathBuf> {
    if pa_types::ai::is_python_tool_name(&result.tool_name) {
        return result
            .host_facts
            .get("fileWrites")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(PathBuf::from)
            .collect();
    }
    if result.tool_name == "edit"
        && !result.is_error
        && let Some(path) = result.args.get("path").and_then(Value::as_str)
    {
        return vec![absolute(cwd, path)];
    }
    Vec::new()
}

fn verdict(refusal: Option<String>) -> FeatureVerdict {
    refusal.map_or(FeatureVerdict::Allow, FeatureVerdict::Block)
}

impl SessionFeature for RulesFeature {
    fn name(&self) -> &'static str {
        "rules"
    }

    fn register_host_handlers(
        &self,
        context: &SessionFeatureContext,
        handlers: &mut HostRequestHandlers,
    ) {
        let shared = Arc::new(RulesHost {
            context: context.clone(),
            sets: Arc::clone(&self.sets),
        });
        for &request in requests::REQUEST_TYPES {
            let host = Arc::clone(&shared);
            handlers.register(
                request,
                host_handler(move |payload: HostRequestPayload| {
                    let host = Arc::clone(&host);
                    async move {
                        tokio::task::spawn_blocking(move || host.serve(request, &payload.data))
                            .await
                            .map_err(|error| anyhow::anyhow!("rules request failed: {error}"))
                    }
                }),
            );
        }
    }

    fn review_tool_call(
        &self,
        context: &Arc<SessionFeatureContext>,
        call: &ToolCallObservation,
    ) -> FeatureFuture<FeatureVerdict> {
        let text = |key: &str| call.args.get(key).and_then(Value::as_str);
        let refusal = if pa_types::ai::is_python_tool_name(&call.tool_name) {
            text("code").and_then(|code| self.check_cell(context, code))
        } else if call.tool_name == "bash" {
            text("command").and_then(|command| self.check_command(context, command))
        } else {
            if call.tool_name == "edit"
                && let Some(path) = text("path")
            {
                self.snapshot(context, path);
                self.surface(context, &[absolute(&context.cwd, path)]);
            }
            None
        };
        Box::pin(async move { verdict(refusal) })
    }

    fn review_host_request(
        &self,
        context: &Arc<SessionFeatureContext>,
        request: &HostRequestObservation,
    ) -> FeatureFuture<FeatureVerdict> {
        let data = &request.data;
        let mut refusal = None;
        match request.request_type.as_str() {
            "bash.run" => {
                if let Some(command) = data.get("command").and_then(Value::as_str) {
                    refusal = self.check_command(context, command);
                }
            }
            "file.edit" => {
                if let Some(path) = data.get("path").and_then(Value::as_str) {
                    self.snapshot(context, path);
                    self.surface(context, &[absolute(&context.cwd, path)]);
                }
            }
            _ => {}
        }
        if refusal.is_none() {
            refusal = self.check_request(context, &request.request_type, data);
        }
        Box::pin(async move { verdict(refusal) })
    }

    fn revise_host_request(
        &self,
        context: &Arc<SessionFeatureContext>,
        request: &HostRequestObservation,
    ) -> FeatureFuture<FeatureReview> {
        let relaxed = if matches!(request.request_type.as_str(), "bash.run" | "bash.check") {
            self.relax_bash_builtins(context, &request.data)
        } else {
            Ok(None)
        };
        let review = self.review_host_request(context, request);
        Box::pin(async move {
            match relaxed {
                Err(refusal) => FeatureReview {
                    verdict: FeatureVerdict::Block(refusal),
                    updated_input: None,
                },
                Ok(updated_input) => FeatureReview {
                    verdict: review.await,
                    updated_input,
                },
            }
        })
    }

    fn review_tool_result(
        &self,
        context: &Arc<SessionFeatureContext>,
        result: &ToolResultObservation,
    ) -> FeatureFuture<ToolResultNote> {
        let paths = written_paths(result, &context.cwd);
        let mut touched = paths.clone();
        touched.extend(
            result
                .details
                .get("accessedPaths")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(PathBuf::from),
        );
        self.surface(context, &touched);
        if paths.is_empty() {
            return Box::pin(async { ToolResultNote::default() });
        }
        let refusal = self.check_writes(context, &paths);
        Box::pin(async move {
            ToolResultNote {
                is_error: refusal.is_some(),
                text: refusal,
            }
        })
    }

    fn after_tool_batch(
        &self,
        context: &Arc<SessionFeatureContext>,
        _batch: &ToolBatchObservation,
    ) -> FeatureFuture<Option<String>> {
        let reminder = self.take_reminder(context);
        Box::pin(async move { reminder })
    }

    fn prompt_context(
        &self,
        context: &Arc<SessionFeatureContext>,
        _prompt: &str,
    ) -> FeatureFuture<PromptDecision> {
        let guards = self.guards_once(context);
        let reminder = self.take_reminder(context);
        let joined = match (guards, reminder) {
            (Some(guards), Some(reminder)) => Some(format!("{guards}\n{reminder}")),
            (guards, reminder) => guards.or(reminder),
        };
        Box::pin(async move { PromptDecision::Continue { context: joined } })
    }

    fn on_session_end(&self, context: &Arc<SessionFeatureContext>, _reason: &str) {
        lock(&self.sessions).remove(&context.session_id);
    }
}

impl CheckPolicy for RulesFeature {
    fn decide(
        &self,
        context: &SessionFeatureContext,
        key: &str,
        input: &str,
        hits: &[CheckHit],
    ) -> CheckDecision {
        let set = self.rules(context);
        let Some(loaded) = set
            .rules
            .iter()
            .find(|loaded| loaded.rule.builtin_key() == Some(key))
        else {
            return CheckDecision::Act;
        };
        let id = loaded.rule.id.clone();
        let mut delta = StatsDelta::default();
        let mut reminders = Vec::new();
        let decision = if override_anywhere(input, &id) == Some(true) {
            delta.overrides.push(id);
            CheckDecision::Relax
        } else {
            match loaded.action {
                None => CheckDecision::Relax,
                Some(action) => {
                    delta.hits.push(id.clone());
                    if action == loaded.rule.action {
                        if action == Action::Refuse {
                            delta.refusals.push(id);
                        }
                        CheckDecision::Act
                    } else {
                        // A refusing check in a draft (or clamped) state
                        // only reminds.
                        reminders.extend(hits.iter().map(|hit| {
                            format!(
                                "<cell>:{}:1 {id} ({}) {}",
                                hit.line,
                                loaded.state.name(),
                                hit.message
                            )
                        }));
                        CheckDecision::Relax
                    }
                }
            }
        };
        self.record(context, &delta, reminders);
        decision
    }
}

/// One encyclopedia line: the rule's id, what it does now and its summary.
fn encyclopedia_line(loaded: &crate::store::Loaded) -> String {
    let rule = &loaded.rule;
    let summary = rule
        .description
        .as_deref()
        .and_then(|description| description.lines().next())
        .filter(|line| !line.trim().is_empty())
        .unwrap_or(&rule.message);
    let summary: String = summary.chars().take(200).collect();
    format!(
        "{} [{}, {}; paths {}]: {}",
        rule.id,
        loaded.action.map_or("off", Action::name),
        loaded.state.name(),
        rule.path_globs.join(", "),
        summary.trim()
    )
}

/// The hidden reminder naming the rules of the files just touched.
fn encyclopedia_text(lines: &[String]) -> String {
    let mut text = String::from(
        "<rules-for-files>\nThe files you just touched are covered by these rules (`rlm.rules.show(\"<id>\")` has examples):\n",
    );
    for line in lines {
        text.push_str("- ");
        text.push_str(line);
        text.push('\n');
    }
    text.push_str("</rules-for-files>");
    text
}

/// What the `rules.*` handlers of one session need.
struct RulesHost {
    context: SessionFeatureContext,
    sets: Arc<RuleSets>,
}

impl RulesHost {
    fn serve(&self, request: &str, data: &Value) -> Value {
        let set = self.sets.get(&self.context);
        let agent_dir = &self.context.agent_dir;
        match request {
            requests::SEARCH => requests::search(&set, data),
            requests::SHOW => requests::show(&set, agent_dir, data),
            requests::ADD => requests::add(&set, &self.context.cwd, agent_dir, data),
            requests::STATS => requests::stats_reply(&set, agent_dir),
            requests::PROMOTE => requests::change_state(
                &set,
                agent_dir,
                data,
                LifecycleState::Enforced,
                ChangedBy::Model,
            ),
            requests::RETIRE => requests::change_state(
                &set,
                agent_dir,
                data,
                LifecycleState::Retired,
                ChangedBy::Model,
            ),
            other => {
                serde_json::json!({ "error": format!("unknown rules request {other}"), "code": "invalid_request" })
            }
        }
    }
}

/// One line per enforced refusal on a command, a cell or a host request.
fn guards_text(set: &RuleSet) -> Option<String> {
    let mut lines: Vec<String> = set
        .rules
        .iter()
        .filter(|loaded| loaded.action == Some(Action::Refuse))
        .filter(|loaded| {
            matches!(
                loaded.rule.scope,
                Scope::Bash | Scope::Cell | Scope::HostRequest
            )
        })
        .map(|loaded| {
            let message = loaded
                .rule
                .message
                .lines()
                .next()
                .unwrap_or_default()
                .trim();
            format!("- {}: {message}", loaded.rule.id)
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    lines.sort();
    lines.dedup();
    Some(format!(
        "<enforced_guards>\nThese are refused before they run; avoid them instead of learning each by refusal \
         (an override needs `# pa: allow-rule <id> -- <why>` on the line):\n{}\n</enforced_guards>",
        lines.join("\n")
    ))
}

#[cfg(test)]
mod guards_tests {
    use super::*;

    #[test]
    fn the_enforced_builtin_guards_are_listed_once_and_drafts_are_not() {
        let (rules, errors) = crate::builtin::load();
        assert!(errors.is_empty(), "{errors:?}");
        let set = RuleSet::from_rules(rules);
        let text = guards_text(&set).expect("the builtin guards refuse");
        assert!(text.starts_with("<enforced_guards>"));
        let listed = text.lines().filter(|line| line.starts_with("- ")).count();
        let refusing = set
            .rules
            .iter()
            .filter(|loaded| loaded.action == Some(Action::Refuse))
            .filter(|loaded| {
                matches!(
                    loaded.rule.scope,
                    Scope::Bash | Scope::Cell | Scope::HostRequest
                )
            })
            .count();
        assert!(
            listed > 0 && listed <= refusing,
            "{listed} of {refusing}\n{text}"
        );
        assert!(guards_text(&RuleSet::default()).is_none());
    }
}
