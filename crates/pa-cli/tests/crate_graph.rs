//! The workspace dependency direction, checked against `cargo metadata`.
//!
//! `AGENTS.md` -> "Crates" pins which workspace crates each native crate may
//! depend on, and `docs/fork-feature-crates.md` -> "Rules" pins how the fork's
//! removable feature crates plug in (only `pa-cli` composes them; no native
//! crate knows them). The tables below are those documents as data: change the
//! document and the table together. A failure names the offending edge and the
//! rule it breaks.

use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

use serde_json::Value;

/// `AGENTS.md` -> "Crates": each native crate and its direct workspace
/// dependencies (normal, build and dev). Dependencies only point from higher
/// crates to lower ones; a crate outside this table and outside
/// [`FEATURE_CRATES`] is unclassified and fails the test.
const NATIVE_CRATES: &[(&str, &[&str])] = &[
    ("pa-types", &[]),
    ("pa-telemetry", &[]),
    ("pa-agent", &["pa-types"]),
    ("pa-ai", &["pa-types"]),
    ("pa-models", &["pa-ai", "pa-types"]),
    ("pa-sandbox", &[]),
    ("pa-computer-use", &[]),
    ("pa-os-sandbox", &[]),
    ("pa-bash", &["pa-os-sandbox"]),
    (
        "pa-core",
        &[
            "pa-types",
            "pa-ai",
            "pa-models",
            "pa-agent",
            "pa-telemetry",
            "pa-os-sandbox",
            "pa-bash",
            "pa-computer-use",
        ],
    ),
    (
        "pa-daemon",
        &[
            "pa-types",
            "pa-core",
            "pa-agent",
            "pa-ai",
            "pa-telemetry",
            "pa-models",
        ],
    ),
    ("pa-tui", &["pa-types"]),
    (
        "pa-cli",
        &[
            "pa-types",
            "pa-core",
            "pa-ai",
            "pa-agent",
            "pa-daemon",
            "pa-tui",
            "pa-telemetry",
            "pa-bash",
        ],
    ),
    ("pa-perf", &["pa-types", "pa-core", "pa-daemon"]),
    (
        "prime-agent",
        &["pa-cli", "pa-daemon", "pa-os-sandbox", "pa-types"],
    ),
];

/// `docs/fork-feature-crates.md` -> rule 1 (plus the fork's other removable
/// crates that `pa-cli` composes behind a Cargo feature: `pa-guards`,
/// `pa-session-index`, `pa-rules`). A name that is not a workspace member yet
/// is ignored.
const FEATURE_CRATES: &[&str] = &[
    "pa-trace",
    "pa-recall",
    "pa-toolforge",
    "pa-dream",
    "pa-workflow",
    "pa-ledger",
    "pa-ravo",
    "pa-learning",
    "pa-retrieval",
    "pa-memory",
    "pa-context",
    "pa-refusal",
    "pa-anthropic-auth",
    "pa-plugins",
    "pa-hooks",
    "pa-web",
    "pa-permissions",
    "pa-observer",
    "pa-advisor",
    "pa-lsp",
    "pa-cc-import",
    "pa-guards",
    "pa-session-index",
    "pa-rules",
    "pa-ship",
];

/// `docs/fork-feature-crates.md` -> rule 2: the native crates a feature crate
/// may depend on (besides other feature crates, its prerequisites).
const FEATURE_MAY_USE: &[&str] = &[
    "pa-types",
    "pa-telemetry",
    "pa-agent",
    "pa-ai",
    "pa-models",
    "pa-core",
];

/// `docs/fork-feature-crates.md` -> rule 2: a feature crate never depends on
/// these.
const FEATURE_NEVER_USES: &[&str] = &["pa-daemon", "pa-tui", "pa-cli", "pa-perf"];

/// Edges the documents do not list but the fork carries on purpose, each with
/// the reason. Remove an entry when its edge goes away (the test says so).
const DOCUMENTED_EXCEPTIONS: &[(&str, &str, &str)] = &[
    (
        "pa-cli",
        "pa-os-sandbox",
        "f9b93f753: pa-cli registers the os-sandbox launcher so commands spawn without forking the host",
    ),
    (
        "pa-guards",
        "pa-bash",
        "pa-guards' after-cell reminders reuse pa-bash's one search classifier (`pa_bash::search`)",
    ),
    (
        "pa-rules",
        "pa-bash",
        "pa-rules' built-in rules run pa-bash's guards unchanged (`pa_bash::check_guard`, docs/rules-design.md)",
    ),
    (
        "pa-ship",
        "pa-bash",
        "pa-ship's fence classifies unattended gh/git commands with pa-bash's `forge` (docs/fork-feature-crates.md)",
    ),
];

/// `AGENTS.md` -> "Crates": `pa-tui` renders from wire types and does not link
/// the session engine, transitively through normal dependencies.
const TUI_NEVER_LINKS: &[&str] = &[
    "pa-core",
    "pa-agent",
    "pa-daemon",
    "pa-ai",
    "pa-models",
    "pa-bash",
];

/// `AGENTS.md` -> "Performance and the critical path": nothing on the paint
/// path awaits the network. `pa-tui` has no HTTP or WebSocket client at all
/// (normal dependencies, transitively), so none can creep onto a render path.
const TUI_NO_NETWORK_CLIENTS: &[&str] = &[
    "reqwest",
    "hyper",
    "hyper-util",
    "ureq",
    "isahc",
    "curl",
    "surf",
    "attohttpc",
    "h2",
    "tungstenite",
    "tokio-tungstenite",
];

/// `AGENTS.md` -> "Style and structure": native RPITIT trait methods with
/// explicit `Send` bounds over `#[async_trait]`. No workspace crate declares
/// the crate.
const NO_WORKSPACE_DEPENDENCY_ON: &[&str] = &["async-trait"];

struct Graph {
    /// Workspace member name -> its declared dependencies `(name, kind)`.
    direct: BTreeMap<String, Vec<(String, &'static str)>>,
    /// Resolved package id -> (name, normal-dependency ids).
    resolved: BTreeMap<String, (String, Vec<String>)>,
    /// Workspace member name -> resolved package id.
    member_ids: BTreeMap<String, String>,
}

fn load_graph() -> Option<Graph> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml");
    let output = match Command::new(&cargo)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--offline",
            "--manifest-path",
            manifest,
        ])
        .output()
    {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            eprintln!(
                "skipping the crate-graph check: `cargo metadata` failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return None;
        }
        Err(error) => {
            eprintln!(
                "skipping the crate-graph check: cannot run {}: {error}",
                cargo.display()
            );
            return None;
        }
    };
    let metadata: Value =
        serde_json::from_slice(&output.stdout).expect("cargo metadata prints JSON");
    let members: BTreeSet<&str> = metadata["workspace_members"]
        .as_array()
        .expect("workspace_members")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let mut direct = BTreeMap::new();
    let mut member_ids = BTreeMap::new();
    let mut names = BTreeMap::new();
    for package in metadata["packages"].as_array().expect("packages") {
        let id = package["id"].as_str().expect("package id");
        let name = package["name"].as_str().expect("package name");
        names.insert(id.to_owned(), name.to_owned());
        if !members.contains(id) {
            continue;
        }
        member_ids.insert(name.to_owned(), id.to_owned());
        let deps = package["dependencies"]
            .as_array()
            .expect("dependencies")
            .iter()
            .map(|dep| {
                let kind = match dep["kind"].as_str() {
                    Some("dev") => "dev",
                    Some("build") => "build",
                    _ => "normal",
                };
                (
                    dep["name"].as_str().expect("dependency name").to_owned(),
                    kind,
                )
            })
            .collect();
        direct.insert(name.to_owned(), deps);
    }
    let mut resolved = BTreeMap::new();
    for node in metadata["resolve"]["nodes"]
        .as_array()
        .expect("resolve nodes")
    {
        let id = node["id"].as_str().expect("node id").to_owned();
        let normal = node["deps"]
            .as_array()
            .expect("node deps")
            .iter()
            .filter(|dep| {
                dep["dep_kinds"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind["kind"].is_null()))
            })
            .map(|dep| dep["pkg"].as_str().expect("dep pkg").to_owned())
            .collect();
        let name = names.get(&id).cloned().unwrap_or_default();
        resolved.insert(id, (name, normal));
    }
    Some(Graph {
        direct,
        resolved,
        member_ids,
    })
}

impl Graph {
    fn is_workspace_crate(&self, name: &str) -> bool {
        self.direct.contains_key(name)
    }

    /// Every package `crate_name` reaches through normal dependencies, with the
    /// path that first reaches it.
    fn normal_closure(&self, crate_name: &str) -> BTreeMap<String, Vec<String>> {
        let root = &self.member_ids[crate_name];
        let mut reached: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut queue = vec![(root.clone(), vec![crate_name.to_owned()])];
        let mut seen = BTreeSet::new();
        while let Some((id, path)) = queue.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            for dep in &self.resolved[&id].1 {
                let dep_name = self.resolved[dep].0.clone();
                let mut dep_path = path.clone();
                dep_path.push(dep_name.clone());
                reached.entry(dep_name).or_insert_with(|| dep_path.clone());
                queue.push((dep.clone(), dep_path));
            }
        }
        reached
    }
}

fn exception(from: &str, to: &str) -> bool {
    DOCUMENTED_EXCEPTIONS
        .iter()
        .any(|(exception_from, exception_to, _)| *exception_from == from && *exception_to == to)
}

#[test]
fn workspace_dependencies_follow_the_documented_direction() {
    let Some(graph) = load_graph() else {
        return;
    };
    let native: BTreeMap<&str, &[&str]> = NATIVE_CRATES.iter().copied().collect();
    let feature: BTreeSet<&str> = FEATURE_CRATES.iter().copied().collect();
    let mut violations = Vec::new();

    for (crate_name, deps) in &graph.direct {
        let crate_name = crate_name.as_str();
        if !native.contains_key(crate_name) && !feature.contains(crate_name) {
            violations.push(format!(
                "{crate_name} is unclassified: add it to the AGENTS.md \"Crates\" table (a native crate) or to \
                 docs/fork-feature-crates.md (a feature crate), and to this test's tables"
            ));
            continue;
        }
        for (dep, kind) in deps {
            if NO_WORKSPACE_DEPENDENCY_ON.contains(&dep.as_str()) {
                violations.push(format!(
                    "{crate_name} -> {dep} ({kind}): AGENTS.md \"Style and structure\" prefers native RPITIT trait \
                     methods with explicit `Send` bounds over #[async_trait]"
                ));
            }
            if !graph.is_workspace_crate(dep) || exception(crate_name, dep) {
                continue;
            }
            if let Some(allowed) = native.get(crate_name) {
                let composes = crate_name == "pa-cli" && feature.contains(dep.as_str());
                if feature.contains(dep.as_str()) && !composes {
                    violations.push(format!(
                        "{crate_name} -> {dep} ({kind}): no native crate depends on a feature crate; only pa-cli \
                         composes them (docs/fork-feature-crates.md rules 2-3)"
                    ));
                } else if !allowed.contains(&dep.as_str()) && !composes {
                    violations.push(format!(
                        "{crate_name} -> {dep} ({kind}): not in {crate_name}'s row of the AGENTS.md \"Crates\" table \
                         ({allowed:?}); dependencies only point from higher crates to lower ones"
                    ));
                }
            } else if FEATURE_NEVER_USES.contains(&dep.as_str()) {
                violations.push(format!(
                    "{crate_name} -> {dep} ({kind}): a feature crate never depends on pa-daemon, pa-tui, pa-cli or \
                     pa-perf (docs/fork-feature-crates.md rule 2)"
                ));
            } else if !FEATURE_MAY_USE.contains(&dep.as_str()) && !feature.contains(dep.as_str()) {
                violations.push(format!(
                    "{crate_name} -> {dep} ({kind}): a feature crate may depend only on {FEATURE_MAY_USE:?} and \
                     other feature crates (docs/fork-feature-crates.md rule 2)"
                ));
            }
        }
    }

    // The table summarizes the current direct dependencies: a row that names
    // an edge the manifest no longer has is stale.
    for (crate_name, allowed) in NATIVE_CRATES {
        let Some(deps) = graph.direct.get(*crate_name) else {
            violations.push(format!(
                "{crate_name} is in the AGENTS.md \"Crates\" table but not in the workspace"
            ));
            continue;
        };
        for dep in *allowed {
            if !deps.iter().any(|(name, _)| name == dep) {
                violations.push(format!(
                    "{crate_name} no longer depends on {dep}: update its row in the AGENTS.md \"Crates\" table and \
                     NATIVE_CRATES"
                ));
            }
        }
    }
    for (from, to, reason) in DOCUMENTED_EXCEPTIONS {
        let present = graph
            .direct
            .get(*from)
            .is_some_and(|deps| deps.iter().any(|(name, _)| name == to));
        if !present {
            violations.push(format!(
                "the documented exception {from} -> {to} ({reason}) no longer exists: delete it from \
                 DOCUMENTED_EXCEPTIONS"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "dependency direction violations:\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn native_crates_never_reach_a_feature_crate() {
    let Some(graph) = load_graph() else {
        return;
    };
    let mut violations = Vec::new();
    for (crate_name, _) in NATIVE_CRATES {
        // pa-cli composes the feature crates; the root `prime-agent` package
        // builds pa-cli's binary.
        let composes = matches!(*crate_name, "pa-cli" | "prime-agent");
        if composes || !graph.member_ids.contains_key(*crate_name) {
            continue;
        }
        for (reached, path) in graph.normal_closure(crate_name) {
            if FEATURE_CRATES.contains(&reached.as_str()) {
                violations.push(format!(
                    "{} reaches feature crate {reached}: `pa-cli --no-default-features` must build the native \
                     product (docs/fork-feature-crates.md rule 2)",
                    path.join(" -> ")
                ));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "native crates reaching feature crates:\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn pa_tui_links_neither_the_session_engine_nor_a_network_client() {
    let Some(graph) = load_graph() else {
        return;
    };
    let mut violations = Vec::new();
    for (reached, path) in graph.normal_closure("pa-tui") {
        if TUI_NEVER_LINKS.contains(&reached.as_str()) {
            violations.push(format!(
                "{}: pa-tui renders from wire types and does not link the session engine (AGENTS.md \"Crates\")",
                path.join(" -> ")
            ));
        }
        if TUI_NO_NETWORK_CLIENTS.contains(&reached.as_str()) {
            violations.push(format!(
                "{}: nothing on the paint path awaits the network (AGENTS.md \"Performance and the critical \
                 path\"); route network work through the daemon or a background worker outside pa-tui",
                path.join(" -> ")
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "pa-tui dependency violations:\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn pa_types_depends_on_no_workspace_crate() {
    let Some(graph) = load_graph() else {
        return;
    };
    let workspace: Vec<&String> = graph.direct["pa-types"]
        .iter()
        .map(|(name, _)| name)
        .filter(|name| graph.is_workspace_crate(name))
        .collect();
    assert!(
        workspace.is_empty(),
        "pa-types is the shared vocabulary at the bottom of the graph (AGENTS.md \"Crates\"), yet depends on {workspace:?}"
    );
}