//! Running a rule set over texts and over a source tree.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::baseline::Baseline;
use crate::engine;
use crate::finding::{Finding, Overridden, apply_overrides};
use crate::lang::{Document, Language, is_test_path};
use crate::rule::Scope;
use crate::store::{Loaded, RuleSet};

/// The biggest file the tree scan reads (larger ones are generated data).
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Directories the tree scan never enters, ignore files or not (build
/// output and third-party code).
const SKIPPED_DIRS: &[&str] = &["target", "node_modules", "vendor", ".git"];

/// What a scan found.
#[derive(Debug, Default)]
pub(crate) struct ScanReport {
    /// Findings no override or baseline covers, sorted.
    pub(crate) findings: Vec<Finding>,
    /// Findings an in-code override suppressed (with its reason).
    pub(crate) overridden: Vec<(Finding, Option<String>)>,
    /// Findings a baseline covered.
    pub(crate) baselined: Vec<Finding>,
    /// Files read.
    pub(crate) files: usize,
}

impl ScanReport {
    fn absorb(&mut self, outcome: Overridden, baselines: &mut HashMap<String, Baseline>) {
        for finding in outcome.kept {
            let covered = baselines
                .get_mut(&finding.rule_id)
                .is_some_and(|baseline| baseline.absorb(&finding));
            if covered {
                self.baselined.push(finding);
            } else {
                self.findings.push(finding);
            }
        }
        self.overridden.extend(outcome.suppressed);
    }

    fn sort(&mut self) {
        let key = |finding: &Finding| {
            (
                finding.path.clone(),
                finding.line,
                finding.column,
                finding.rule_id.clone(),
            )
        };
        self.findings.sort_by_key(key);
        self.baselined.sort_by_key(key);
        self.overridden.sort_by_key(|(finding, _)| key(finding));
    }
}

/// The findings of `rules` in one parsed document (before overrides).
fn document_findings(rules: &[&Loaded], document: &Document<'_>, path: &str) -> Vec<Finding> {
    let mut findings = Vec::new();
    for loaded in rules {
        let Some(action) = loaded.action else {
            continue;
        };
        for hit in engine::run(&loaded.rule, document) {
            findings.push(Finding::from_hit(&loaded.rule, action, path, hit));
        }
    }
    findings
}

/// Run the set's `scope` rules that `select` admits over `text` (a
/// command, a cell, a commit message, a request), labelled `path`.
/// Overrides in the text apply; baselines do not.
pub(crate) fn scan_text(
    set: &RuleSet,
    scope: Scope,
    text: &str,
    path: &str,
    select: impl Fn(&Loaded) -> bool,
) -> Overridden {
    let rules: Vec<&Loaded> = set
        .rules
        .iter()
        .filter(|loaded| loaded.rule.scope == scope && select(loaded))
        .collect();
    if rules.is_empty() {
        return Overridden::default();
    }
    let language = match scope {
        Scope::Cell => Some(Language::Python),
        Scope::Bash => Some(Language::Bash),
        Scope::Code | Scope::HostRequest | Scope::Commit => None,
    };
    let document = Document::new(text, language, false);
    apply_overrides(document_findings(&rules, &document, path), text)
}

/// Run the set's code rules over one file's `text` at the tree-relative
/// `relative` path. Overrides apply; baselines are consumed from
/// `baselines`.
pub(crate) fn scan_file_text(
    set: &RuleSet,
    relative: &str,
    text: &str,
    baselines: &mut HashMap<String, Baseline>,
) -> ScanReport {
    let mut report = ScanReport::default();
    let language = Language::from_path(Path::new(relative));
    let test_file = is_test_path(relative);
    let rules: Vec<&Loaded> = set
        .rules
        .iter()
        .filter(|loaded| loaded.rule.applies_to_file(relative, language, test_file))
        .collect();
    if rules.is_empty() {
        return report;
    }
    report.files = 1;
    let document = Document::new(text, language, test_file).located(Some(relative), None);
    let outcome = apply_overrides(document_findings(&rules, &document, relative), text);
    report.absorb(outcome, baselines);
    report.sort();
    report
}

/// The files of the tree under `root` a scan reads: the tree's own
/// ignore files respected (also outside a git repository; the user's
/// global gitignore is not, so the scan is the same on every machine),
/// hidden entries and [`SKIPPED_DIRS`] skipped. `only` narrows the walk to
/// those paths.
pub(crate) fn tree_files(root: &Path, only: &[PathBuf]) -> Vec<PathBuf> {
    let starts: Vec<PathBuf> = if only.is_empty() {
        vec![root.to_path_buf()]
    } else {
        only.iter()
            .map(|path| {
                if path.is_absolute() {
                    path.clone()
                } else {
                    root.join(path)
                }
            })
            .collect()
    };
    let mut files = Vec::new();
    for start in starts {
        if start.is_file() {
            files.push(start);
            continue;
        }
        let walker = ignore::WalkBuilder::new(&start)
            .require_git(false)
            .git_global(false)
            .filter_entry(|entry| {
                !(entry.file_type().is_some_and(|kind| kind.is_dir())
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| SKIPPED_DIRS.contains(&name)))
            })
            .build();
        for entry in walker.filter_map(Result::ok) {
            if entry.file_type().is_some_and(|kind| kind.is_file()) {
                files.push(entry.into_path());
            }
        }
    }
    files.sort();
    files.dedup();
    files
}

/// Whether the tree scan skips `path` (under `root`) by its directories.
pub(crate) fn is_skipped(root: &Path, path: &Path) -> bool {
    relative_path(root, path)
        .split('/')
        .any(|component| SKIPPED_DIRS.contains(&component))
}

/// `path` relative to `root`, `/`-separated.
pub(crate) fn relative_path(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Run the set's code rules over `files` (under `root`), in parallel.
pub(crate) fn scan_tree(set: &RuleSet, root: &Path, files: &[PathBuf]) -> ScanReport {
    let baselines = Mutex::new(set.baselines());
    let next = Mutex::new(0usize);
    let threads = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .min(16);
    let reports: Vec<(String, ScanReport)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let index = {
                            let mut next = next
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let index = *next;
                            *next += 1;
                            index
                        };
                        let Some(file) = files.get(index) else {
                            break;
                        };
                        let relative = relative_path(root, file);
                        let language = Language::from_path(file);
                        let test_file = is_test_path(&relative);
                        if !set.rules.iter().any(|loaded| {
                            loaded.rule.applies_to_file(&relative, language, test_file)
                        }) {
                            continue;
                        }
                        if std::fs::metadata(file).is_ok_and(|meta| meta.len() > MAX_FILE_BYTES) {
                            continue;
                        }
                        let Ok(text) = std::fs::read_to_string(file) else {
                            continue;
                        };
                        // Baselines are consumed after the parallel part, in
                        // file order, so the same sites are absorbed each run.
                        let mut none = HashMap::new();
                        let report = scan_file_text(set, &relative, &text, &mut none);
                        local.push((relative, report));
                    }
                    local
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap_or_default())
            .collect()
    });
    let mut baselines = baselines
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut sorted = reports;
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut total = ScanReport::default();
    for (_, report) in sorted {
        total.files += report.files;
        total.overridden.extend(report.overridden);
        total.absorb(
            Overridden {
                kept: report.findings,
                suppressed: Vec::new(),
            },
            &mut baselines,
        );
    }
    total.sort();
    total
}
