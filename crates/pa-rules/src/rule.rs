//! The rule YAML schema (`docs/rules-design.md`) and its compiled form.
//!
//! One rule per YAML document (a file may hold several, separated by
//! `---`):
//!
//! ```yaml
//! id: pa-lock-unwrap-outside-tests
//! scope: code            # code | bash | cell | host_request | commit
//! language: rust         # scope: code with a query
//! paths: ["crates/**"]   # globs over the tree-relative path (code)
//! tests: false           # also scan test files (code)
//! match:                 # one pattern, or `any: [pattern, ...]`
//!   query: |             # a tree-sitter query, or `regex: ...`
//!     ((call_expression ...) @call (#match? @f "^lock$"))
//!   at: call             # the capture a finding points at
//!   where:               # predicates over the match
//!     - {capture: args, regex: "^\\(\\)$"}
//!     - enclosing-function: {is-test: false}
//! action: refuse         # refuse | warn | remind
//! message: "..."         # `{capture}` names expand to the capture's text
//! bad:  ["..."]          # the rule must match every one
//! good: ["..."]          # and none of these
//! ```

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use globset::{Glob, GlobSet, GlobSetBuilder};
use regex::Regex;
use serde::Deserialize;
use tree_sitter::Query;

use crate::lang::Language;

/// Where in the agent's work a rule applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    /// Source files: the tree (`rules check`) and the changed lines of a
    /// file the agent wrote.
    Code,
    /// A shell command before it runs (`bash()`, the `bash` tool).
    Bash,
    /// A Python cell's source before it runs.
    Cell,
    /// A kernel host request's type and payload before it runs.
    HostRequest,
    /// A commit message (`rules check --commit-message`).
    Commit,
}

impl Scope {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Scope::Code => "code",
            Scope::Bash => "bash",
            Scope::Cell => "cell",
            Scope::HostRequest => "host_request",
            Scope::Commit => "commit",
        }
    }
}

/// What a finding does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    /// A reminder the model reads after the fact.
    Remind,
    /// Reported, never blocking.
    Warn,
    /// Refuses the action (and fails `rules check`).
    Refuse,
}

impl Action {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Action::Remind => "remind",
            Action::Warn => "warn",
            Action::Refuse => "refuse",
        }
    }
}

/// Where a rule stands in its trust lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LifecycleState {
    /// Model-written and unproven in use: it only reminds.
    Draft,
    /// Acts as written.
    #[default]
    Enforced,
    /// Kept for the record; never runs.
    Retired,
}

impl LifecycleState {
    pub(crate) fn name(self) -> &'static str {
        match self {
            LifecycleState::Draft => "draft",
            LifecycleState::Enforced => "enforced",
            LifecycleState::Retired => "retired",
        }
    }
}

/// `lifecycle:` as written. The live counters are kept in the agent dir's
/// stats file, never written back here; `hits`/`overrides` are accepted
/// so a rule can record where it started.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Lifecycle {
    #[serde(default)]
    pub(crate) state: LifecycleState,
    #[serde(default)]
    pub(crate) hits: u64,
    #[serde(default)]
    pub(crate) overrides: u64,
}

/// `provenance:`: where a rule came from (free-form, shown by `show`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Provenance {
    #[serde(default)]
    pub(crate) source: Option<String>,
    #[serde(default)]
    pub(crate) session: Option<String>,
    #[serde(default)]
    pub(crate) date: Option<String>,
    #[serde(default)]
    pub(crate) note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawRule {
    id: String,
    scope: Scope,
    #[serde(default)]
    language: Option<Language>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    exclude_paths: Vec<String>,
    #[serde(default)]
    tests: bool,
    #[serde(default)]
    requests: Vec<String>,
    #[serde(rename = "match")]
    matcher: RawMatch,
    action: Action,
    message: String,
    #[serde(default)]
    review: Vec<String>,
    #[serde(default)]
    bad: Vec<String>,
    #[serde(default)]
    good: Vec<String>,
    #[serde(default)]
    provenance: Option<Provenance>,
    #[serde(default)]
    lifecycle: Option<Lifecycle>,
    #[serde(default)]
    flow: Option<Flow>,
}

/// `flow:`: predicates over the code's real structure, answered by the
/// codeflow skill (`crate::flow`). Evaluated only by `prime-agent rules
/// check`, on findings no baseline or override covers; a finding the
/// predicates clear is dropped. Self-tests and the session seams run the
/// syntactic match alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct Flow {
    /// The function around the finding is reachable from a caller whose
    /// name matches this regex (`callers=depth`).
    #[serde(default, alias = "callers_include")]
    pub(crate) callers_include: Option<String>,
    /// How many caller levels `callers-include` walks (default 3).
    #[serde(default)]
    pub(crate) depth: Option<u32>,
    /// A value acquired at the finding is still live where something
    /// matching `across` runs (a std guard across an `.await`).
    #[serde(default, alias = "held_across")]
    pub(crate) held_across: Option<HeldAcross>,
}

/// `flow: {held-across: ...}`: regexes over the function's MIR block
/// labels (codeflow's `level=mir` graph).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HeldAcross {
    /// The block that acquires the value (`Mutex::lock`).
    pub(crate) acquire: String,
    /// What it must not be held across (`discriminant of Poll`).
    pub(crate) across: String,
    /// A block that ends the hold (default: a `drop` call or drop).
    #[serde(default)]
    pub(crate) release: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMatch {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    regex: Option<String>,
    #[serde(default)]
    at: Option<String>,
    #[serde(default, rename = "where")]
    wheres: Vec<RawWhere>,
    #[serde(default)]
    any: Vec<RawMatch>,
    /// A built-in check (built-in rules only): `bash.<guard>` or a key
    /// registered in `pa_core::features::checks`.
    #[serde(default)]
    builtin: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawWhere {
    #[serde(default)]
    capture: Option<String>,
    #[serde(default)]
    regex: Option<String>,
    #[serde(default)]
    not_regex: Option<String>,
    #[serde(default)]
    enclosing_function: Option<RawEnclosing>,
    #[serde(default)]
    inside: Option<String>,
    #[serde(default)]
    not_inside: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawEnclosing {
    #[serde(default)]
    is_test: Option<bool>,
    #[serde(default)]
    calls: Option<String>,
    #[serde(default)]
    calls_not: Option<String>,
    #[serde(default)]
    contains: Option<String>,
    #[serde(default)]
    contains_not: Option<String>,
}

/// Where a loaded rule came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Origin {
    /// `<agent dir>/rules/`.
    User,
    /// `<project>/.prime/rules/`.
    Project,
    /// Parsed from text with no file (a self-test, a dry run).
    Inline,
    /// Shipped in this crate (`crate::builtin`): a hard-coded check of
    /// pa-bash or pa-guards under a stable id.
    Builtin,
}

impl Origin {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Origin::User => "user",
            Origin::Project => "project",
            Origin::Inline => "inline",
            Origin::Builtin => "builtin",
        }
    }
}

/// A compiled tree-sitter query and the capture a finding points at.
#[derive(Debug)]
pub(crate) struct QueryPattern {
    pub(crate) language: Language,
    pub(crate) query: Query,
    pub(crate) at: Option<u32>,
}

/// One way a rule matches.
#[derive(Debug)]
pub(crate) enum PatternKind {
    Query(QueryPattern),
    Regex(Regex),
    /// A built-in check, by key (`crate::builtin`).
    Builtin(String),
}

/// The predicates `enclosing-function` checks against the function around
/// the finding.
#[derive(Debug, Default)]
pub(crate) struct Enclosing {
    pub(crate) is_test: Option<bool>,
    pub(crate) calls: Option<Regex>,
    pub(crate) calls_not: Option<Regex>,
    pub(crate) contains: Option<Query>,
    pub(crate) contains_not: Option<Query>,
}

/// One compiled `where` predicate.
#[derive(Debug)]
pub(crate) enum Where {
    /// The capture's text matches (or, `negate`, does not match).
    Capture {
        index: u32,
        regex: Regex,
        negate: bool,
    },
    EnclosingFunction(Enclosing),
    /// The finding lies inside (or, `negate`, outside) a match of the
    /// query; its pattern root is captured as [`ROOT_CAPTURE`].
    Inside {
        query: Query,
        negate: bool,
    },
}

/// The capture name `inside:` queries get on their pattern root.
pub(crate) const ROOT_CAPTURE: &str = "__pa_root";

#[derive(Debug)]
pub(crate) struct Pattern {
    pub(crate) kind: PatternKind,
    pub(crate) wheres: Vec<Where>,
}

/// A loaded, compiled rule.
#[derive(Debug)]
pub(crate) struct Rule {
    pub(crate) id: String,
    pub(crate) scope: Scope,
    pub(crate) language: Option<Language>,
    pub(crate) description: Option<String>,
    pub(crate) path_globs: Vec<String>,
    paths: Option<GlobSet>,
    exclude_paths: Option<GlobSet>,
    pub(crate) tests: bool,
    requests: Option<GlobSet>,
    pub(crate) patterns: Vec<Pattern>,
    pub(crate) action: Action,
    pub(crate) message: String,
    pub(crate) review: Vec<String>,
    pub(crate) bad: Vec<String>,
    pub(crate) good: Vec<String>,
    pub(crate) provenance: Option<Provenance>,
    pub(crate) lifecycle: Lifecycle,
    /// Whether the YAML spelled out a `lifecycle:` block.
    pub(crate) has_lifecycle: bool,
    pub(crate) origin: Origin,
    pub(crate) file: Option<PathBuf>,
    /// The YAML document the rule was parsed from.
    pub(crate) source: String,
    /// `flow:` predicates (`crate::flow`).
    pub(crate) flow: Option<Flow>,
}

/// A rule that failed to load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuleError {
    /// The rule id when the document got that far.
    pub(crate) id: Option<String>,
    pub(crate) file: Option<PathBuf>,
    pub(crate) message: String,
}

impl std::fmt::Display for RuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(file) = &self.file {
            write!(f, "{}: ", file.display())?;
        }
        if let Some(id) = &self.id {
            write!(f, "{id}: ")?;
        }
        f.write_str(&self.message)
    }
}

/// Whether `id` is a usable rule id (it names files and stats keys).
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !id.starts_with('.')
}

impl Rule {
    /// Whether this rule reads a tree file at `relative` (`/`-separated),
    /// written in `language` (`None`: not a source language).
    pub(crate) fn applies_to_file(
        &self,
        relative: &str,
        language: Option<Language>,
        test_file: bool,
    ) -> bool {
        if self.scope != Scope::Code || (test_file && !self.tests) {
            return false;
        }
        match self.language {
            Some(own) if Some(own) != language => return false,
            // A plain-text rule reads only the files its globs name.
            None if self.paths.is_none() => return false,
            Some(_) | None => {}
        }
        if self
            .paths
            .as_ref()
            .is_some_and(|globs| !globs.is_match(relative))
        {
            return false;
        }
        !self
            .exclude_paths
            .as_ref()
            .is_some_and(|globs| globs.is_match(relative))
    }

    /// Whether a `host_request` rule reads `request_type`.
    pub(crate) fn applies_to_request(&self, request_type: &str) -> bool {
        self.scope == Scope::HostRequest
            && self
                .requests
                .as_ref()
                .is_none_or(|globs| globs.is_match(request_type))
    }

    /// The language a self-test example and an inline text parse as.
    pub(crate) fn document_language(&self) -> Option<Language> {
        match self.scope {
            Scope::Code => self.language,
            Scope::Cell => Some(Language::Python),
            Scope::Bash => Some(Language::Bash),
            Scope::HostRequest | Scope::Commit => None,
        }
    }

    /// What the rule does in its YAML-declared state: a draft only
    /// reminds, a retired rule does nothing. The store applies the
    /// recorded lifecycle (`crate::lifecycle`) through
    /// [`Rule::action_in`].
    pub(crate) fn effective_action(&self) -> Option<Action> {
        self.action_in(self.lifecycle.state)
    }

    /// What the rule does in `state`.
    pub(crate) fn action_in(&self, state: LifecycleState) -> Option<Action> {
        match state {
            LifecycleState::Draft => Some(Action::Remind),
            LifecycleState::Enforced => Some(self.action),
            LifecycleState::Retired => None,
        }
    }

    /// The built-in check key, when the rule is one.
    pub(crate) fn builtin_key(&self) -> Option<&str> {
        self.patterns
            .iter()
            .find_map(|pattern| match &pattern.kind {
                PatternKind::Builtin(key) => Some(key.as_str()),
                PatternKind::Query(_) | PatternKind::Regex(_) => None,
            })
    }

    /// Whether the rule's `paths` name `relative` (a code rule with path
    /// globs; what the encyclopedia surfaces).
    pub(crate) fn covers_path(&self, relative: &str) -> bool {
        self.scope == Scope::Code
            && self
                .paths
                .as_ref()
                .is_some_and(|globs| globs.is_match(relative))
            && !self
                .exclude_paths
                .as_ref()
                .is_some_and(|globs| globs.is_match(relative))
    }

    /// A short hash of the rule's YAML: lifecycle records apply only while
    /// the rule's content is the one they were made for.
    pub(crate) fn content_hash(&self) -> String {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(self.source.as_bytes());
        digest.iter().take(8).fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
    }
}

/// Parse every rule document in `text`. Each document loads or fails on
/// its own.
pub(crate) fn parse_rules(
    text: &str,
    origin: Origin,
    file: Option<&std::path::Path>,
) -> Vec<Result<Arc<Rule>, RuleError>> {
    let documents = split_documents(text);
    documents
        .into_iter()
        .map(|document| parse_rule(&document, origin, file).map(Arc::new))
        .collect()
}

/// The `---`-separated documents of `text` that hold anything but
/// comments.
fn split_documents(text: &str) -> Vec<String> {
    let mut documents = vec![String::new()];
    for line in text.lines() {
        if line.trim_end() == "---" {
            documents.push(String::new());
            continue;
        }
        let current = documents.last_mut().expect("documents is never empty");
        current.push_str(line);
        current.push('\n');
    }
    documents
        .into_iter()
        .filter(|document| {
            document.lines().any(|line| {
                let line = line.trim();
                !line.is_empty() && !line.starts_with('#')
            })
        })
        .collect()
}

fn yaml_options() -> serde_saphyr::Options {
    let mut options = serde_saphyr::Options::default();
    options.strict_booleans = true;
    options
}

/// Parse and compile one rule document.
pub(crate) fn parse_rule(
    document: &str,
    origin: Origin,
    file: Option<&std::path::Path>,
) -> Result<Rule, RuleError> {
    let error = |id: Option<&str>, message: String| RuleError {
        id: id.map(str::to_string),
        file: file.map(std::path::Path::to_path_buf),
        message,
    };
    let raw: RawRule = serde_saphyr::from_str_with_options(document, yaml_options())
        .map_err(|parse| error(None, format!("invalid rule YAML: {parse}")))?;
    let id = raw.id.clone();
    compile(raw, document, origin, file).map_err(|message| error(Some(&id), message))
}

fn compile(
    raw: RawRule,
    document: &str,
    origin: Origin,
    file: Option<&std::path::Path>,
) -> Result<Rule, String> {
    if !valid_id(&raw.id) {
        return Err(
            "`id` must be 1-100 characters of letters, digits, `-`, `_` or `.`".to_string(),
        );
    }
    if raw.message.trim().is_empty() {
        return Err("`message` is empty".to_string());
    }
    let language = match raw.scope {
        Scope::Code => raw.language,
        Scope::Cell => match raw.language {
            None | Some(Language::Python) => Some(Language::Python),
            Some(other) => {
                return Err(format!("a cell rule reads Python, not {}", other.name()));
            }
        },
        Scope::Bash => match raw.language {
            None | Some(Language::Bash) => Some(Language::Bash),
            Some(other) => return Err(format!("a bash rule reads bash, not {}", other.name())),
        },
        Scope::HostRequest | Scope::Commit => {
            if raw.language.is_some() {
                return Err(format!(
                    "a {} rule matches text with `regex`; it takes no `language`",
                    raw.scope.name()
                ));
            }
            None
        }
    };
    if raw.scope != Scope::Code && !(raw.paths.is_empty() && raw.exclude_paths.is_empty()) {
        return Err("`paths` / `exclude-paths` apply to code rules only".to_string());
    }
    if raw.scope != Scope::HostRequest && !raw.requests.is_empty() {
        return Err("`requests` applies to host_request rules only".to_string());
    }
    if raw.matcher.builtin.is_some() && origin != Origin::Builtin {
        return Err(
            "`match.builtin` names a built-in check; only built-in rules use it".to_string(),
        );
    }
    if let Some(flow) = &raw.flow {
        validate_flow(flow, raw.scope, language)?;
    }
    let raw_patterns = if raw.matcher.any.is_empty() {
        vec![raw.matcher]
    } else {
        let RawMatch {
            query,
            regex,
            at,
            wheres,
            any,
            builtin,
        } = raw.matcher;
        if query.is_some()
            || regex.is_some()
            || at.is_some()
            || !wheres.is_empty()
            || builtin.is_some()
        {
            return Err("`match` takes either `any: [...]` or one pattern, not both".to_string());
        }
        any
    };
    if origin != Origin::Builtin && raw_patterns.iter().any(|pattern| pattern.builtin.is_some()) {
        return Err(
            "`match.builtin` names a built-in check; only built-in rules use it".to_string(),
        );
    }
    let patterns = raw_patterns
        .into_iter()
        .map(|pattern| compile_pattern(pattern, raw.scope, language))
        .collect::<Result<Vec<_>, _>>()?;
    let has_lifecycle = raw.lifecycle.is_some();
    Ok(Rule {
        id: raw.id,
        scope: raw.scope,
        language,
        description: raw.description,
        paths: globs(&raw.paths, "paths")?,
        exclude_paths: globs(&raw.exclude_paths, "exclude-paths")?,
        path_globs: raw.paths,
        tests: raw.tests,
        requests: globs(&raw.requests, "requests")?,
        patterns,
        action: raw.action,
        message: raw.message.trim().to_string(),
        review: raw.review,
        bad: raw.bad,
        good: raw.good,
        provenance: raw.provenance,
        lifecycle: raw.lifecycle.unwrap_or_default(),
        has_lifecycle,
        origin,
        file: file.map(std::path::Path::to_path_buf),
        source: document.to_string(),
        flow: raw.flow,
    })
}

/// Check a rule's `flow:` predicates.
fn validate_flow(flow: &Flow, scope: Scope, language: Option<Language>) -> Result<(), String> {
    if scope != Scope::Code || language.is_none() {
        return Err("`flow` applies to code rules with a `language`".to_string());
    }
    if flow.callers_include.is_none() && flow.held_across.is_none() {
        return Err("`flow` needs `callers-include` or `held-across`".to_string());
    }
    if let Some(pattern) = &flow.callers_include {
        compile_regex(pattern, "flow.callers-include")?;
    }
    if let Some(held) = &flow.held_across {
        compile_regex(&held.acquire, "flow.held-across.acquire")?;
        compile_regex(&held.across, "flow.held-across.across")?;
        if let Some(release) = &held.release {
            compile_regex(release, "flow.held-across.release")?;
        }
    }
    Ok(())
}

fn globs(patterns: &[String], field: &str) -> Result<Option<GlobSet>, String> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(pattern).map_err(|error| format!("`{field}`: {error}"))?;
        builder.add(glob);
    }
    builder
        .build()
        .map(Some)
        .map_err(|error| format!("`{field}`: {error}"))
}

fn compile_regex(pattern: &str, field: &str) -> Result<Regex, String> {
    Regex::new(pattern).map_err(|error| format!("`{field}`: {error}"))
}

fn compile_query(language: Language, source: &str, field: &str) -> Result<Query, String> {
    Query::new(&language.grammar(), source).map_err(|error| {
        format!(
            "`{field}` is not a valid {} query: {error}",
            language.name()
        )
    })
}

/// Compile an `inside:` query with its pattern root captured as
/// [`ROOT_CAPTURE`].
fn compile_inside(language: Language, source: &str, field: &str) -> Result<Query, String> {
    compile_query(
        language,
        &format!("{} @{ROOT_CAPTURE}", source.trim()),
        field,
    )
    .map_err(|_| {
        format!(
            "`{field}` must be one top-level {} pattern (its root is what the finding must lie in)",
            language.name()
        )
    })
}

fn compile_pattern(
    raw: RawMatch,
    scope: Scope,
    language: Option<Language>,
) -> Result<Pattern, String> {
    if !raw.any.is_empty() {
        return Err("`any` does not nest".to_string());
    }
    if let Some(key) = raw.builtin {
        if raw.query.is_some() || raw.regex.is_some() || raw.at.is_some() || !raw.wheres.is_empty()
        {
            return Err("`match.builtin` stands alone".to_string());
        }
        if !crate::builtin::is_known(&key) {
            return Err(format!(
                "`match.builtin: {key}` names no available built-in check"
            ));
        }
        return Ok(Pattern {
            kind: PatternKind::Builtin(key),
            wheres: Vec::new(),
        });
    }
    let kind = match (raw.query, raw.regex) {
        (Some(query), None) => {
            let language = language.ok_or_else(|| match scope {
                Scope::Code => "a code rule with a `query` names its `language`".to_string(),
                Scope::Bash | Scope::Cell | Scope::HostRequest | Scope::Commit => {
                    format!("a {} rule matches with `regex`, not `query`", scope.name())
                }
            })?;
            let query = compile_query(language, &query, "match.query")?;
            let at = match &raw.at {
                Some(name) => Some(
                    query
                        .capture_index_for_name(name)
                        .ok_or_else(|| format!("`at: {name}` names no capture of the query"))?,
                ),
                None => None,
            };
            PatternKind::Query(QueryPattern {
                language,
                query,
                at,
            })
        }
        (None, Some(regex)) => {
            if raw.at.is_some() {
                return Err("`at` names a query capture; a regex pattern has none".to_string());
            }
            PatternKind::Regex(compile_regex(&regex, "match.regex")?)
        }
        (Some(_), Some(_)) => return Err("`match` takes `query` or `regex`, not both".to_string()),
        (None, None) => return Err("`match` needs a `query` or a `regex`".to_string()),
    };
    let wheres = raw
        .wheres
        .into_iter()
        .map(|raw_where| compile_where(raw_where, &kind))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Pattern { kind, wheres })
}

fn compile_where(raw: RawWhere, kind: &PatternKind) -> Result<Where, String> {
    let PatternKind::Query(pattern) = kind else {
        return Err("`where` predicates need a `query` pattern".to_string());
    };
    let language = pattern.language;
    let RawWhere {
        capture,
        regex,
        not_regex,
        enclosing_function,
        inside,
        not_inside,
    } = raw;
    let forms = [
        capture.is_some(),
        enclosing_function.is_some(),
        inside.is_some(),
        not_inside.is_some(),
    ]
    .iter()
    .filter(|set| **set)
    .count();
    if forms != 1 {
        return Err(
            "each `where` entry is one of `capture` (+ `regex`/`not-regex`), \
             `enclosing-function`, `inside`, `not-inside`"
                .to_string(),
        );
    }
    if let Some(name) = capture {
        let index = pattern
            .query
            .capture_index_for_name(&name)
            .ok_or_else(|| format!("`where: capture: {name}` names no capture of the query"))?;
        return match (regex, not_regex) {
            (Some(regex), None) => Ok(Where::Capture {
                index,
                regex: compile_regex(&regex, "where.regex")?,
                negate: false,
            }),
            (None, Some(regex)) => Ok(Where::Capture {
                index,
                regex: compile_regex(&regex, "where.not-regex")?,
                negate: true,
            }),
            (Some(_), Some(_)) | (None, None) => Err(format!(
                "`where: capture: {name}` takes one of `regex` / `not-regex`"
            )),
        };
    }
    if regex.is_some() || not_regex.is_some() {
        return Err("`regex` / `not-regex` go with `capture`".to_string());
    }
    if let Some(raw) = enclosing_function {
        let enclosing = Enclosing {
            is_test: raw.is_test,
            calls: raw
                .calls
                .map(|regex| compile_regex(&regex, "enclosing-function.calls"))
                .transpose()?,
            calls_not: raw
                .calls_not
                .map(|regex| compile_regex(&regex, "enclosing-function.calls-not"))
                .transpose()?,
            contains: raw
                .contains
                .map(|query| compile_query(language, &query, "enclosing-function.contains"))
                .transpose()?,
            contains_not: raw
                .contains_not
                .map(|query| compile_query(language, &query, "enclosing-function.contains-not"))
                .transpose()?,
        };
        return Ok(Where::EnclosingFunction(enclosing));
    }
    match (inside, not_inside) {
        (Some(query), None) => Ok(Where::Inside {
            query: compile_inside(language, &query, "inside")?,
            negate: false,
        }),
        (None, Some(query)) => Ok(Where::Inside {
            query: compile_inside(language, &query, "not-inside")?,
            negate: true,
        }),
        (Some(_), Some(_)) | (None, None) => Err("unreachable where form".to_string()),
    }
}
