//! Prompt guard tests: cache safety (static layers never contain dynamic content; the cached prefix
//! is byte-identical across sessions) and tool surface (the core layer's documented tools match the
//! real registered surface; a tool change without a prompt update fails here).

use std::collections::BTreeSet;
use std::path::Path;

use pa_core::prompts::layers::{
    CHILD_LAYER,
    CORE_LAYER,
    LayerAudience,
    OPINIONATED_LAYER,
    USAGE_LAYER,
    layer_for,
};
use pa_core::prompts::model_prompts::MODEL_PROMPTS_TOML;
use pa_core::prompts::session_context::{
    EnvironmentFields,
    InstructionFile,
    SessionContext,
    SessionContextInputs,
};
use pa_core::prompts::system_prompt::{
    BuildSystemPromptOptions,
    SegmentKind,
    system_prompt_breakdown,
};
use pa_core::skills::load_skills_from_dir;

/// The workspace bundled skills directory (source-checkout layout):
/// pa-core lives at `<root>/crates/pa-core`.
fn bundled_skills_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("skills")
}

fn sorted_bundled_skills() -> Vec<pa_core::skills::Skill> {
    let skills_dir = bundled_skills_dir();
    let mut loaded = load_skills_from_dir(&skills_dir, "package");
    loaded
        .skills
        .sort_by(|left, right| left.name.cmp(&right.name));
    loaded.skills
}

// Cache safety

/// Strings that only dynamic segments generate. If one of these ever appears in a static layer
/// file, the cached prefix has started leaking per-session content.
const DYNAMIC_ONLY_MARKERS: &[&str] = &[
    "Working directory:",
    "Conversation log:",
    "Recursive agent depth:",
    "Current date:",
    "Today's date is",
    "<available_skills>",
    "Enabled generic MCP servers:",
    "# Project Context",
    "Pre-installed Python packages:",
    "You are a child agent spawned by",
];

#[test]
fn static_layers_contain_no_dynamic_content() {
    for (name, text) in [
        ("core", CORE_LAYER),
        ("usage", USAGE_LAYER),
        ("child", CHILD_LAYER),
        ("opinionated", OPINIONATED_LAYER),
        ("model-prompts", MODEL_PROMPTS_TOML),
    ] {
        for marker in DYNAMIC_ONLY_MARKERS {
            assert!(
                !text.contains(marker),
                "static layer {name} contains dynamic-only marker {marker:?}: \
                 dynamic content must stay in the tail, not the cacheable prefix"
            );
        }
    }
}

/// A session context for the cache-safety checks: everything that used to
/// vary the prompt's tail now varies this row instead.
fn session_context(cwd: &str, mcp: &[String], files: Vec<InstructionFile>) -> SessionContext {
    let skills = sorted_bundled_skills();
    SessionContext::build(SessionContextInputs {
        agent_types: None,
        instruction_files: files,
        skills: &skills,
        selected_tools: Some(&["python_repl"]),
        mcp_servers: mcp,
        environment: EnvironmentFields {
            working_directory: cwd.to_string(),
            additional_directories: Vec::new(),
            platform: "linux".to_string(),
            ..Default::default()
        },
        date: "2026-10-17".to_string(),
    })
}

/// Cache safety: nothing that changes per directory, per day, per project or per
/// connection reaches the system prompt; it all rides the session context row.
#[test]
fn the_system_prompt_ignores_volatile_context() {
    let options = BuildSystemPromptOptions {
        model_prompt_extras: Some("model guidance."),
        selected_tools: Some(vec!["python_repl"]),
        ..Default::default()
    };
    let prompt = system_prompt_breakdown(&options).assembled;
    for marker in [
        "Working directory:",
        "Conversation log:",
        "Current date:",
        "Today's date is",
        "<available_skills>",
        "Enabled generic MCP servers:",
        "# Project Context",
        "# Environment",
    ] {
        assert!(
            !prompt.contains(marker),
            "{marker:?}: the session context's markers stay out of the prompt"
        );
    }
    let first = session_context("/first/cwd", &[], Vec::new()).render_full();
    let second = session_context(
        "/completely/different",
        &["slack".into(), "github".into()],
        vec![InstructionFile {
            path: "AGENTS.md".into(),
            content: "Never commit main.".into(),
        }],
    )
    .render_full();
    assert!(first.contains("Working directory: /first/cwd"));
    assert!(first.contains("Today's date is 2026-10-17."));
    assert!(first.contains("<available_skills>"));
    assert!(second.contains("Working directory: /completely/different"));
    assert!(second.contains("Enabled generic MCP servers: `github`, `slack`."));
    assert!(second.contains("# Project Context"));
}

#[test]
fn cached_prefix_is_stable_across_sessions() {
    let mut options = BuildSystemPromptOptions {
        model_prompt_extras: Some("model guidance."),
        selected_tools: Some(vec!["python_repl"]),
        ..Default::default()
    };
    let first = system_prompt_breakdown(&options);
    options.append_system_prompt = Some("Another root.".into());
    let root = system_prompt_breakdown(&options);
    assert_eq!(
        &first.assembled[..first.cached_prefix_len],
        &root.assembled[..root.cached_prefix_len]
    );

    // Children share one prefix of their own: the layers without their
    // root-only regions, plus the child layer.
    options.rlm_depth = Some(1);
    options.append_system_prompt = None;
    let shallow = system_prompt_breakdown(&options);
    options.rlm_depth = Some(3);
    options.rlm_parent_agent = Some("orchestrator");
    options.append_system_prompt = Some("And one more thing.".into());
    let second = system_prompt_breakdown(&options);

    assert_eq!(shallow.cached_prefix_len, second.cached_prefix_len);
    assert_eq!(
        &shallow.assembled[..shallow.cached_prefix_len],
        &second.assembled[..second.cached_prefix_len]
    );
    assert_eq!(
        &first.assembled[..first.cached_prefix_len],
        &format!(
            "{}\n\n{}\n\n{}\n\nmodel guidance.",
            layer_for(CORE_LAYER, LayerAudience::Root),
            layer_for(USAGE_LAYER, LayerAudience::Root),
            OPINIONATED_LAYER.trim()
        )
    );
    assert_eq!(
        &second.assembled[..second.cached_prefix_len],
        &format!(
            "{}\n\n{}\n\n{}\n\n{}\n\nmodel guidance.",
            layer_for(CORE_LAYER, LayerAudience::Child),
            layer_for(USAGE_LAYER, LayerAudience::Child),
            CHILD_LAYER.trim(),
            OPINIONATED_LAYER.trim()
        )
    );

    let first_tail = &first.assembled[first.cached_prefix_len..];
    assert!(first_tail.contains("Recursive agent depth: 0 (root)"));
    assert!(first_tail.contains("Pre-installed Python packages:"));
    let second_tail = &second.assembled[second.cached_prefix_len..];
    assert!(second_tail.contains("Recursive agent depth: 3 (not root)"));
    assert!(second_tail.contains("You are a child agent spawned by orchestrator."));
    assert!(second_tail.ends_with("And one more thing."));

    for segment in &first.segments {
        let inside = first
            .assembled
            .find(&segment.text)
            .is_some_and(|at| at < first.cached_prefix_len);
        assert_eq!(
            inside,
            segment.kind == SegmentKind::Static,
            "segment {} on the wrong side of the cache boundary",
            segment.name
        );
    }
}

// Tool surface

/// Host-request types that are host-internal plumbing, not model-facing
/// programmatic tools (the prompt must not document them). The mcp
/// sidecar's and turn-boundary runtime's requests are never model-called;
/// `bash.consumed` is the kernel's own notice that a cell read a background
/// command's result, shipped ahead of that cell's `done`. `telemetry.emit`
/// IS reachable from model-authored kernel code (`host_request` is
/// importable), so its classification is "restricted to a fixed skill event
/// vocabulary with typed properties" — the handler's allowlist admits only
/// the two computer-use events and refuses everything else — which keeps it
/// out of the prompt's documented programmatic surface. The daemon
/// worker's `bash.completed` (the background-command completion notice)
/// and `bash.progress` (`rlm.watch.job`'s own poller) are runtime plumbing,
/// and `vision.read` is the bundled `attach_image` skill's own request.
/// The `harness.*` requests are the transport of `rlm.harness` (documented
/// through `HARNESS_TOKENS`). The `mcp.session.*` / `mcp.integration.*` requests carry the documented
/// kernel-local `mcp.list_tools` / `call_tool` / ... calls (and
/// `rlm.McpIntegration`) to the host-owned connections. The
/// `factory.*` requests are the bundled `factory` skill's client, the
/// `computer_use.*` requests the bundled `computer-use` skill's.
const INTERNAL_HOST_REQUESTS: &[&str] = &[
    "model.info",
    "mcp.config",
    "mcp.refresh",
    "mcp.begin_login",
    "bash.consumed",
    "telemetry.emit",
    "bash.completed",
    // The kernel's question before a command that may run git goes on in
    // the background (a policy may refuse it: the command is then killed).
    "bash.background",
    "bash.progress",
    "monitor.event",
    "cell.completed",
    "vision.read",
    "harness.load",
    "harness.save",
    "harness.get",
    "harness.list",
    "harness.search",
    "harness.overview",
    "harness.snapshot",
    "harness.upsert",
    "harness.create",
    "harness.update",
    "harness.delete",
    "harness.set_enabled",
    "harness.record_refinement",
    "harness.create_skill",
    "harness.update_skill",
    "harness.factory",
    // `rlm.factory.run`'s one-request resolution of its entry or library
    // machine and the subagents its states name.
    "harness.resolve_factory",
    "mcp.session.list_tools",
    "mcp.session.call_tool",
    "mcp.session.describe_tool",
    "mcp.session.search_tools",
    "mcp.session.reload",
    "mcp.session.close",
    "mcp.integration.list_tools",
    "mcp.integration.call_tool",
    // The kernel's factory client: `rlm.factory` is the bundled `factory`
    // skill's surface (documented by its SKILL.md and `rlm.factory.help()`),
    // `factory.spec` is the validator behind `rlm.harness` factory writes,
    // and `factory.library` the machine library behind the `rlm.factory`
    // MACHINE.md functions.
    "factory.spec",
    "factory.library",
    "factory.run",
    "factory.status",
    "factory.stop",
    "factory.resume",
    "factory.graph",
    "factory.watch",
    "factory.machine",
    // The kernel's `bash()` client: the host checks and runs the commands
    // (`pa_bash::REQUEST_TYPES`); the model-facing surface is `bash()`.
    "bash.check",
    "bash.isDestructiveGitDiscard",
    "bash.shell",
    "bash.childEnv",
    "bash.run",
    "bash.follow",
    "bash.output",
    "bash.kill",
    "bash.confirmExit",
    "bash.groupAlive",
    "bash.killAll",
    "bash.inventory",
    "bash.activity",
    // The kernel's persistent-shell client: `bash(persistent=True)` and
    // `rlm.persistent_shells()` spawn/list/tail/kill detached shells that
    // outlive the session; the model-facing surface is `bash()` +
    // `persistent_shells()`, documented in the prompt, not these requests.
    "persistent_shells.spawn",
    "persistent_shells.list",
    "persistent_shells.tail",
    "persistent_shells.output",
    "persistent_shells.kill",
    // The bundled computer-use skill's client: the model calls the
    // `computer_use` module (documented as a bundled Python skill), whose
    // functions and `App` methods ride these five requests.
    "computer_use.get_state",
    "computer_use.list_apps",
    "computer_use.permissions_status",
    "computer_use.get_app",
    "computer_use.app",
    // The bundled edit skill's write reports (`/rewind` file checkpoints):
    // bookkeeping around `edit.run`, never called by the model.
    "file_history.before_write",
    "file_history.after_write",
    // `rlm.send_user_message`: refused outside brief mode, so the core
    // prompt does not document it; the brief-mode section (system prompt
    // or `/brief` reminder) does (`brief_mode::BRIEF_SECTION`).
    "user_message.send",
    // The factory module reports run milestones; the model never calls it
    // (upstream's factory run-milestone notices, #0487afe9d).
    "factory.progress",
];

/// Map one registered host-request type to the prompt token that documents
/// it. `None` when the request is host-internal.
fn prompt_token_for_host_request(request: &str) -> Option<String> {
    if INTERNAL_HOST_REQUESTS.contains(&request) {
        return None;
    }
    Some(
        match request {
            "rlm.run" => "rlm.spawn",
            "rlm.progress.note" => "rlm.progress_note",
            "agent_observe.list" | "agent_message.list_agents" => "agent_observe.list_agents",
            "agent_observe.get" => "agent_observe.get_agent",
            "agent_observe.recent" => "agent_observe.recent_messages",
            // The bundled present-artifact skill's request.
            "artifact.present" => "present_artifact",
            // `rlm.enter_worktree` / `rlm.exit_worktree` (pa-daemon's worktree host).
            "worktree.enter" => "rlm.enter_worktree",
            "worktree.exit" => "rlm.exit_worktree",
            // `rlm.load_skill` (Claude Code's Skill tool).
            "skill.load" => "rlm.load_skill",
            // `rlm.ask_user` (Claude Code's AskUserQuestion).
            "user.ask" => "rlm.ask_user",
            // `rlm.enter_plan_mode` / `rlm.exit_plan_mode` (Claude Code's
            // ExitPlanMode and its plan-approval dialog).
            "plan.enter" => "rlm.enter_plan_mode",
            "plan.exit" => "rlm.exit_plan_mode",
            // `rlm.lsp.*` (the pa-lsp feature crate's request table).
            lsp if lsp.starts_with("lsp.") => "rlm.lsp",
            // `rlm.rules.*` (the pa-rules feature crate's request table).
            rules if rules.starts_with("rules.") => "rlm.rules",
            // `rlm.models.*` (pa-core's models.json writer).
            models if models.starts_with("models.") => "rlm.models",
            "agent_observe.session_messages" => "rlm.session.messages",
            other => other,
        }
        .to_string(),
    )
}

/// Kernel-side programmatic tools implemented by the vendored `prime-agent-runtime` package
/// (generic MCP calls). Update together with the runtime sidecar.
const KERNEL_LOCAL_TOKENS: &[&str] = &[
    "mcp.list_tools",
    "mcp.call_tool",
    "mcp.search_tools",
    "mcp.describe_tool",
];

/// The vendored runtime's harness-state API (`rlm.harness` CRUD and
/// `rlm.get_harness_state`) plus its sanctioned terminal turn call
/// (`rlm.end_turn`). Update together with the runtime sidecar.
const HARNESS_TOKENS: &[&str] = &[
    "rlm.end_turn",
    "rlm.harness.create_memory",
    "rlm.harness.update_memory",
    "rlm.harness.delete_memory",
    "rlm.harness.create_prompt_note",
    "rlm.harness.update_prompt_note",
    "rlm.harness.delete_prompt_note",
    "rlm.harness.create_skill",
    "rlm.harness.update_skill",
    "rlm.harness.delete_skill",
    "rlm.harness.create_subagent",
    "rlm.harness.update_subagent",
    "rlm.harness.delete_subagent",
    "rlm.harness.set_enabled",
    "rlm.harness.record_refinement",
    "rlm.harness.plan_refinement",
    "rlm.harness.overview",
    "rlm.harness.search",
    "rlm.get_harness_state",
];

/// A host-request type literal: lowercase dotted name (`rlm.collect`).
fn is_request_type_literal(literal: &str) -> bool {
    !literal.is_empty()
        && literal
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase())
        && literal
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '.')
        && literal.contains('.')
}

/// Scan the pa-core and pa-daemon sources for every host-request type the
/// session engine and the daemon worker register (the worker owns the
/// swarm handlers: `rlm.inbox.*`, `rlm.watch.*`, `rlm.messaging_stats`):
/// `handlers.register("<type>", ...)` literals plus
/// `for request_type in [ "<type>", ... ]` loop tables.
fn registered_host_requests() -> BTreeSet<String> {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut found = BTreeSet::new();
    let mut stack = vec![
        crate_root.join("src"),
        crate_root
            .parent()
            .expect("crates dir")
            .join("pa-daemon")
            .join("src"),
    ];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("read source");
            // Direct registrations: the request type is the FIRST
            // argument of each `.register(` — a literal right at the
            // call's head counts; anything after a non-literal first
            // argument is not the request type.
            for remainder in source.split(".register(").skip(1) {
                let rest = remainder.trim_start();
                if rest.starts_with('"')
                    && let Some(literal) = first_string_literal(rest)
                    && is_request_type_literal(&literal)
                {
                    found.insert(literal);
                }
            }
            // Loop tables: `for request_type in [ "a.b", ... ]`.
            for remainder in source.split("for request_type in").skip(1) {
                let Some(open) = remainder.find('[') else {
                    continue;
                };
                let Some(close) = remainder[open..].find(']') else {
                    continue;
                };
                for literal in all_string_literals(&remainder[open..open + close]) {
                    if is_request_type_literal(&literal) {
                        found.insert(literal);
                    }
                }
            }
        }
    }
    found.extend(feature_host_requests());
    found
}

/// Feature crates whose host requests are model-facing `rlm` functions,
/// each with the source file that holds its request table (string
/// constants). Their requests are documented like the native ones.
const FEATURE_REQUEST_TABLES: &[&str] = &["pa-lsp/src/requests.rs", "pa-rules/src/requests.rs"];

fn feature_host_requests() -> BTreeSet<String> {
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir");
    let mut found = BTreeSet::new();
    for table in FEATURE_REQUEST_TABLES {
        let source = std::fs::read_to_string(crates_dir.join(table)).expect("read request table");
        for line in source.lines() {
            let line = line.trim_start();
            if !line.starts_with("pub const ") || !line.contains(": &str = ") {
                continue;
            }
            if let Some(literal) = first_string_literal(line)
                && is_request_type_literal(&literal)
            {
                found.insert(literal);
            }
        }
    }
    assert!(
        !found.is_empty(),
        "the feature request tables yielded nothing; the guard would be vacuous"
    );
    found
}

fn first_string_literal(text: &str) -> Option<String> {
    let open = text.find('"')?;
    let tail = &text[open + 1..];
    let close = tail.find('"')?;
    Some(tail[..close].to_string())
}

fn all_string_literals(text: &str) -> Vec<String> {
    let mut literals = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('"') {
        let tail = &rest[open + 1..];
        match tail.find('"') {
            Some(close) => {
                literals.push(tail[..close].to_string());
                rest = &tail[close + 1..];
            }
            None => break,
        }
    }
    literals
}

/// Kernel-bound REPL names from the real bootstrap code (`rlm`, `bash`,
/// `mcp`), derived from `build_rlm_bootstrap_code`.
fn kernel_bound_names() -> BTreeSet<String> {
    let code = pa_core::kernel::bootstrap::build_rlm_bootstrap_code(&[]);
    let mut names = BTreeSet::new();
    for line in code.lines() {
        let line = line.trim_start();
        if line.starts_with("rlm = ") {
            names.insert("rlm".to_string());
        }
        if line.starts_with("bash = ") {
            names.insert("bash".to_string());
        }
        if let Some(rest) = line.strip_prefix("import rlm.mcp as ") {
            names.insert(rest.trim().to_string());
        }
    }
    names
}

/// One bundled Python skill's public module-level functions (column-zero
/// `def`/`async def` only, so nested helpers stay out).
fn python_skill_functions(package_path: &Path) -> Vec<String> {
    let mut functions = Vec::new();
    let mut stack = vec![package_path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("py") {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(&path) else {
                continue;
            };
            for line in source.lines() {
                let after = line
                    .strip_prefix("async def ")
                    .or_else(|| line.strip_prefix("def "));
                if let Some(signature) = after
                    && let Some(name) = signature.split(['(', ':']).next()
                {
                    functions.push(name.trim().to_string());
                }
            }
        }
    }
    functions
}

/// Bundled skills that are auth-gated builtin MCP integrations: they are disabled in sessions whose
/// user is not logged into the integration, so the prompt documents them only through the dynamic
/// skills inventory (and its generic "additional skills may exist" note), not as API surface.
fn auth_gated_bundled_skills() -> BTreeSet<String> {
    pa_core::mcp::BUILTIN_MCP_CATALOG
        .iter()
        .map(|(server, _, _)| server.to_string())
        .collect()
}

/// Conditionally-available bundled skills: the websearch skill rides with its
/// credential (an unset `bundledSkills.websearch` resolves with the selected
/// provider's stored or ambient key), so keyless installs exclude it — it must never be
/// documented as static core-tool surface; the dynamic skills inventory
/// renders it only on installs where it resolves enabled.
fn settings_gated_bundled_skills() -> BTreeSet<String> {
    ["websearch".to_string()].into_iter().collect()
}

/// (import name, public functions) for every bundled Python skill that is
/// always available (auth-gated integrations and the conditionally-available
/// websearch skill excluded).
fn bundled_python_skills() -> Vec<(String, Vec<String>)> {
    let gated = auth_gated_bundled_skills();
    let settings_gated = settings_gated_bundled_skills();
    sorted_bundled_skills()
        .into_iter()
        .filter(|skill| {
            skill
                .python
                .as_ref()
                .is_none_or(|python| !gated.contains(&python.import_name))
        })
        .filter(|skill| !settings_gated.contains(&skill.name))
        .filter_map(|skill| {
            let python = skill.python?;
            // `package_path` is the install root (where pyproject.toml
            // lives); the model-facing surface is the import package, so a
            // skill that also ships tests at its root is not scanned.
            let package_dir = python.package_path.join("src").join(&python.import_name);
            let scan_root = if package_dir.is_dir() {
                package_dir
            } else {
                python.package_path.clone()
            };
            let mut functions = python_skill_functions(&scan_root)
                .into_iter()
                .filter(|name| !name.starts_with('_'))
                .collect::<Vec<_>>();
            functions.sort();
            Some((python.import_name, functions))
        })
        .collect()
}

/// The surface tokens the prompt is allowed to document: kernel-bound names, registered host
/// requests, bundled Python skills, and the runtime-package (harness + generic MCP) API.
fn allowed_surface_tokens() -> BTreeSet<String> {
    let mut allowed = BTreeSet::new();
    allowed.extend(kernel_bound_names());
    for request in registered_host_requests() {
        if let Some(token) = prompt_token_for_host_request(&request) {
            allowed.insert(token);
        }
    }
    for (import, functions) in bundled_python_skills() {
        allowed.insert(import.clone());
        for function in functions {
            allowed.insert(format!("{import}.{function}"));
        }
    }
    for token in KERNEL_LOCAL_TOKENS.iter().chain(HARNESS_TOKENS) {
        allowed.insert(token.to_string());
    }
    allowed
}

/// The surface tokens the prompt MUST document. Stricter than the allowed set: skill entry points
/// (`run`/`status`) are callable through the module itself, so the module bullet suffices for them.
fn required_surface_tokens() -> BTreeSet<String> {
    let mut required = BTreeSet::new();
    for request in registered_host_requests() {
        if let Some(token) = prompt_token_for_host_request(&request) {
            required.insert(token);
        }
    }
    for (import, functions) in bundled_python_skills() {
        required.insert(import.clone());
        for function in functions {
            if function == "run" || function == "status" {
                continue;
            }
            required.insert(format!("{import}.{function}"));
        }
    }
    for token in KERNEL_LOCAL_TOKENS.iter().chain(HARNESS_TOKENS) {
        required.insert(token.to_string());
    }
    required
}

/// Surface tokens documented in the core layer: bullet entries whose first
/// backtick token is a lowercase module path.
fn documented_surface_tokens() -> BTreeSet<String> {
    let mut documented = BTreeSet::new();
    for line in CORE_LAYER.lines() {
        let Some(rest) = line.trim_start().strip_prefix("- `") else {
            continue;
        };
        let Some(end) = rest.find('`') else {
            continue;
        };
        let token = rest[..end].split('(').next().unwrap_or_default().trim();
        let valid = token
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase())
            && token
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '.')
            && !token.is_empty();
        if valid {
            documented.insert(token.to_string());
        }
    }
    documented
}

#[test]
fn core_layer_documents_the_real_tool_surface() {
    let documented = documented_surface_tokens();
    let allowed = allowed_surface_tokens();
    let required = required_surface_tokens();

    assert!(
        !required.is_empty() && !documented.is_empty(),
        "surface extraction produced nothing; the guard would be vacuous"
    );

    for token in &documented {
        let root = token.split('.').next().expect("non-empty token");
        let known = allowed.contains(token)
            || allowed.contains(root)
            || allowed
                .iter()
                .any(|candidate| candidate.starts_with(&format!("{root}.")));
        assert!(
            known,
            "prompt documents unknown tool {token:?}: a tool-surface change must \
             update prompts/layers/core.md (and this test's token mapping)"
        );
    }

    for token in &required {
        let documented_form = documented.contains(token)
            || documented
                .iter()
                .any(|entry| entry.starts_with(&format!("{token}.")))
            || documented
                .iter()
                .any(|entry| entry.starts_with(token.as_str()) && entry.contains('.'));
        assert!(
            documented_form,
            "tool {token:?} is on the registered surface but the prompt does not \
             document it: update prompts/layers/core.md"
        );
    }
}

/// The keyword-only parameter names of one `(..., *, a: T = x, b: U) -> R`
/// signature (names only; annotations and defaults dropped).
fn keyword_only_parameters(signature: &str) -> BTreeSet<String> {
    let Some((_, after_star)) = signature.split_once('*') else {
        return BTreeSet::new();
    };
    let parameters = after_star.split(')').next().unwrap_or_default();
    parameters
        .split(',')
        .filter_map(|parameter| {
            let name = parameter.split(':').next()?.split('=').next()?.trim();
            (!name.is_empty()).then(|| name.to_string())
        })
        .collect()
}

/// `rlm.spawn`'s documented keyword arguments are real on both sides of the
/// bridge: the kernel runtime's `spawn` takes each one and the host's
/// `rlm.run` kwarg allowlist admits each one (a kwarg the prompt teaches
/// but the host rejects fails every spawn that uses it).
#[test]
fn documented_spawn_kwargs_reach_the_runtime_and_the_host() {
    let documented_line = CORE_LAYER
        .lines()
        .find(|line| line.trim_start().starts_with("- `rlm.spawn("))
        .expect("the core layer documents rlm.spawn");
    let documented = keyword_only_parameters(documented_line);
    assert!(
        documented.contains("name") && documented.contains("agent"),
        "rlm.spawn's documented kwargs: {documented:?}"
    );

    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root");
    let runtime = std::fs::read_to_string(root.join("prime-agent-runtime/src/rlm/__init__.py"))
        .expect("read the kernel runtime");
    let runtime_signature = runtime
        .split("\nasync def spawn(")
        .nth(1)
        .and_then(|rest| rest.split(") -> RLMSpawnHandle").next())
        .expect("the runtime defines a module-level spawn");
    let runtime_parameters = keyword_only_parameters(&format!("{runtime_signature})"));

    let host = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/session_engine/rlm_host.rs"),
    )
    .expect("read the rlm host");
    let allowlist = host
        .split("fn spawn_request_from_payload(")
        .nth(1)
        .and_then(|rest| rest.split("reject_unsupported_kwargs(").nth(1))
        .and_then(|rest| rest.split_once("&[").map(|(_, tail)| tail))
        .and_then(|rest| rest.split(']').next())
        .expect("the rlm.run handler names its kwarg allowlist");
    let host_kwargs: BTreeSet<String> = all_string_literals(allowlist).into_iter().collect();

    for kwarg in &documented {
        assert!(
            runtime_parameters.contains(kwarg),
            "the prompt documents rlm.spawn({kwarg}=) but the kernel runtime's spawn does not take it: {runtime_parameters:?}"
        );
        assert!(
            host_kwargs.contains(kwarg),
            "the prompt documents rlm.spawn({kwarg}=) but the host rejects it: {host_kwargs:?}"
        );
    }
}

// Packaged-set parity (TS packages/coding-agent/skills)

/// The packaged skill set at TS tip `f62dae4d0`
/// (`packages/coding-agent/skills/`): 12 skills — the generic `mcp` doc
/// skill in, the per-service linear/notion pair out (TS removed theirs
/// when the generic MCP surface landed). `system-router` is the one
/// addition since: the System 1 / System 2 harness router (TS PR #2484)
/// ported as a bundled kernel skill.
const TS_PACKAGED_SKILL_SET: &[&str] = &[
    "agent-message",
    "agent-observe",
    "attach-image",
    "compact",
    "edit",
    "goal",
    "mcp",
    "prime-intellect",
    "refine",
    "rlm-heartbeat",
    "skill-creator",
    "system-router",
    // The fork's offline Engineer Trajectory Index backfill (TS
    // `perf/session-catalog-resume`): documents `prime-agent learning
    // backfill`, whose output `learning trajectory --include-backfill` reads
    // (pa-learning). Model-invisible (`disable-model-invocation`): it adds
    // no prompt text.
    "trajectory-backfill",
    "websearch",
];

/// The bundled skills directory matches the TS packaged set name-for-name: the generic `mcp` skill
/// is present and markdown-only, and the retired per-service pair (linear/notion) is gone.
/// Bundled skills with no TS counterpart: deliberate net-new features that
/// the packaged-set parity below must still declare name-for-name. Every
/// entry needs a justification here; adding one without a TS counterpart
/// is a surface decision, not silent drift.
const NET_NEW_BUNDLED_SKILLS: &[&str] = &[
    // PR #3226: computer use - the TS product has no computer-use feature,
    // so parity is not applicable; this is the declared net-new exception.
    "computer-use",
    // Upstream #1062 (closed upstream, not in the TS v0.9.8 package):
    // `present_artifact()`, the user-visible inline preview over the
    // `artifact.present` host request.
    "present-artifact",
    // The model's task list (Claude Code's TaskCreate/TaskGet/TaskUpdate/
    // TaskList, which replaced TodoWrite; the TS product has no counterpart):
    // a pure-Python skill persisting `tasks.json` under `RLM_SESSION_DIR`.
    "tasks",
    // Claude Code's `/code-review` (the TS product has none): the review
    // recipes as an `rlm.workflow` fan-out, run by `/code-review` (`/review`).
    "code-review",
    // Claude Code's workflow-authoring reference for the `rlm.workflow`
    // script API (markdown only).
    "workflow-authoring",
    // Claude Code's bundled prompt commands and skills (2.1.296), each run
    // by the builtin command of the same name and model-invisible
    // (`disable-model-invocation`): `/init`, `/security-review`, `/commit`,
    // `/pr`, `/simplify`, `/run`, `/verify`, `/doctor`, `/statusline`.
    "init",
    "security-review",
    "commit",
    "pr",
    "simplify",
    "run",
    "verify",
    "doctor",
    "statusline",
];

#[test]
fn bundled_skills_match_the_ts_packaged_set() {
    let skills = sorted_bundled_skills();
    let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
    let mut expected: Vec<&str> = TS_PACKAGED_SKILL_SET
        .iter()
        .chain(NET_NEW_BUNDLED_SKILLS.iter())
        .copied()
        .collect();
    expected.sort_unstable();
    assert_eq!(
        names, expected,
        "the packaged skill set must match the TS packaged set"
    );
    assert!(
        !names.contains(&"linear") && !names.contains(&"notion"),
        "the per-service MCP skills retired with the generic mcp skill"
    );
    let mcp_skill = skills
        .iter()
        .find(|skill| skill.name == "mcp")
        .expect("the generic mcp skill is packaged");
    assert!(
        mcp_skill.python.is_none(),
        "the mcp skill is documentation for the pre-imported runtime module, not a Python package"
    );
    assert_eq!(
        mcp_skill.description,
        "Use external MCP services generically from Python - search the supported-service catalog, inspect the user's connections, discover live tool schemas, and call tools on any connection (Notion, Linear, Slack, and the rest of the catalog) without per-service packages."
    );
}

/// The generic mcp skill loads through the normal markdown discovery and renders in the
/// `<available_skills>` inventory exactly like any other markdown skill: the `[skill name
/// location]`-style XML the TS `formatSkillsForPrompt` emits, without a `python_import` line.
#[test]
fn generic_mcp_skill_renders_in_the_prompt_inventory() {
    let inventory = pa_core::prompts::session_context::render_skills(
        &session_context("/w", &[], Vec::new()).skills,
    );
    assert!(inventory.contains("<available_skills>"));
    assert!(inventory.contains("<name>mcp</name>"));
    assert!(inventory.contains("<type>markdown</type>"));
    let mcp_block_start = inventory
        .find("<name>mcp</name>")
        .expect("the mcp skill block");
    let mcp_block_end = inventory[mcp_block_start..]
        .find("</skill>")
        .map_or(inventory.len(), |end| mcp_block_start + end);
    let mcp_block = &inventory[mcp_block_start..mcp_block_end];
    assert!(
        !mcp_block.contains("python_import"),
        "a markdown skill never carries a python_import line"
    );
    let second = session_context("/w", &["notion".into()], Vec::new()).render_full();
    assert!(second.contains("await mcp.list_tools(\"notion\")"));
}

// Image input

/// A text-only session model reads images through the configured image model
/// (`vision.read`): no model-facing text may still claim `attach_image` simply
/// fails there, and each must name the condition (a vision-capable `imageModel`).
#[test]
fn attach_image_texts_describe_the_image_model_path() {
    let core_line = CORE_LAYER
        .lines()
        .find(|line| line.starts_with("- `attach_image("))
        .expect("the core layer documents attach_image");
    assert_eq!(
        core_line,
        "- `attach_image(*paths: str, pages: str | None = None) -> str`: loads images directly \
         into context if the agent's model is vision-capable; on a text-only model, a configured \
         vision-capable `imageModel` reads them and returns its text description (errors when none \
         is configured). A PDF's pages are attached as images: `pages=\"1-5\"` (at most 20 per \
         call; required past 10 pages)"
    );

    let skill = sorted_bundled_skills()
        .into_iter()
        .find(|skill| skill.name == "attach-image")
        .expect("attach-image is bundled");
    assert!(
        !skill.description.contains("errors clearly otherwise"),
        "attach-image description still claims text-only models fail: {}",
        skill.description
    );
    assert!(
        skill.description.contains("imageModel"),
        "attach-image description names the image-model path: {}",
        skill.description
    );

    let mut environment = EnvironmentFields {
        working_directory: "/w".to_string(),
        additional_directories: Vec::new(),
        vision_capable: Some(false),
        ..Default::default()
    };
    let text_only = pa_core::prompts::session_context::render_environment(&environment);
    assert!(
        text_only.contains(
            "Image input: this model cannot see images; `attach_image` has the configured \
             vision-capable `imageModel` read them and returns its text description (it errors \
             when no such image model is configured)."
        ),
        "text-only environment line: {text_only}"
    );
    environment.vision_capable = Some(true);
    assert!(
        pa_core::prompts::session_context::render_environment(&environment).contains(
            "Image input: this model can see images; `attach_image` loads them into context."
        )
    );
}

/// The host serves every kernel `bash()` request natively; each one is
/// host-internal (the model-facing surface is `bash()` itself).
#[test]
fn every_bash_host_request_is_listed_as_internal() {
    let missing: Vec<&str> = pa_bash::REQUEST_TYPES
        .iter()
        .copied()
        .filter(|request| !INTERNAL_HOST_REQUESTS.contains(request))
        .collect();
    assert_eq!(missing, Vec::<&str>::new());
}

// Async turn discipline

/// Since #3580 every session kind wakes on bash completion: daemonless runs
/// get a queued `[bash-done]` turn, so the static usage layer must not carry
/// the pre-#3580 rule to await commands before ending the turn — the
/// no-polling rule right below it already ends turns on the done
/// notification, and an unscoped await rule would contradict that wake.
#[test]
fn usage_layer_ends_turns_on_the_done_notification_not_an_await_rule() {
    assert!(
        !USAGE_LAYER.contains("await commands before ending the turn"),
        "every session kind has completion notifications: the await-before-turn-end rule is stale"
    );
    assert!(
        USAGE_LAYER.contains("end the turn and collect the result on the done notification"),
        "the no-polling rule keeps the collect-on-notice turn-end contract"
    );
}
