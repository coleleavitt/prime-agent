//! Command specs and help formatting.

use crate::config::APP_NAME;

#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub path: &'static [&'static str],
    pub usage: &'static str,
    pub summary: &'static str,
    pub description: Option<&'static str>,
    pub options: &'static [&'static str],
    pub examples: &'static [&'static str],
}

impl CommandSpec {
    const fn new(
        path: &'static [&'static str],
        usage: &'static str,
        summary: &'static str,
    ) -> Self {
        CommandSpec {
            path,
            usage,
            summary,
            description: None,
            options: &[],
            examples: &[],
        }
    }

    const fn description(mut self, description: &'static str) -> Self {
        self.description = Some(description);
        self
    }

    const fn options(mut self, options: &'static [&'static str]) -> Self {
        self.options = options;
        self
    }

    const fn examples(mut self, examples: &'static [&'static str]) -> Self {
        self.examples = examples;
        self
    }
}

/// All public command specs, in registry order.
pub const COMMAND_SPECS: &[CommandSpec] = &[
    CommandSpec::new(&["help"], "help [command]", "Show command help"),
    CommandSpec::new(&["agents"], "agents", "Search and open sessions"),
    CommandSpec::new(
        &["list"],
        "list [--all] [--json]",
        "List agents",
    )
    .options(&[
        "-a, --all  Include saved agents",
        "--json      Print JSON",
    ]),
    CommandSpec::new(
        &["sessions"],
        "sessions [--all] [--json]",
        "Show agent status, activity, and usage",
    )
    .options(&[
        "-a, --all  Include saved agents",
        "--json      Print JSON",
    ]),
    CommandSpec::new(
        &["attach"],
        "attach <agent>",
        "Attach the interactive UI to an agent",
    ),
    CommandSpec::new(&["stop"], "stop <agent> [--json]", "Stop an agent"),
    CommandSpec::new(
        &["rename"],
        "rename <agent> <name> [--json]",
        "Rename an agent",
    ),
    CommandSpec::new(
        &["create"],
        "create [options] [name] -- <message>",
        "Create and start an agent",
    )
    .description("Creates a top-level agent and starts it with the message; nothing attaches.")
    .options(&[
        "--cwd <dir>             Use a specific working directory",
        "--provider <name>       Select a model provider",
        "--model <id>            Select a model",
        "--thinking <level>      Set the reasoning level",
        "--daemon-socket <path>  Use a specific daemon socket",
        "--json                  Print JSON",
    ]),
    CommandSpec::new(
        &["send"],
        "send [--from <agent>] <agent> <message>",
        "Send a message to an agent",
    )
    .options(&[
        "--from <agent>  Identify the sending agent",
        "--steer         Deliver as steering when the agent is busy",
        "--follow-up     Queue the message after the current turn",
        "--json          Print JSON",
    ]),
    CommandSpec::new(
        &["schedule"],
        "schedule <list|add|cancel>",
        "Manage prompts that run later or on a recurring schedule",
    ),
    CommandSpec::new(
        &["schedule", "list"],
        "schedule list [--all] [agent] [--json]",
        "List scheduled prompts",
    ),
    CommandSpec::new(
        &["schedule", "add"],
        "schedule add <agent> <schedule> -- <message>",
        "Schedule a prompt",
    )
    .description("The schedule may be a cron expression or a supported one-time schedule.")
    .examples(&["schedule add worker \"0 9 * * 1-5\" -- \"Check open work\""]),
    CommandSpec::new(
        &["schedule", "cancel"],
        "schedule cancel <job-id>",
        "Cancel a scheduled prompt",
    ),
    CommandSpec::new(
        &["status"],
        "status [--json]",
        "Show background service status",
    ),
    CommandSpec::new(
        &["telemetry"],
        "telemetry [status|on|off]",
        "Show or change usage telemetry",
    )
    .description(
        "Prime Agent sends pseudonymous usage and performance metrics, never prompts, responses, tool content, file paths, or repository data. status (the default) shows whether telemetry is on and why, where it sends, and the installation id; on and off save the choice in settings.",
    ),
    CommandSpec::new(
        &["doctor"],
        "doctor [--fix] [--json]",
        "Inspect and safely clean up background services",
    )
    .options(&[
        "--fix   Remove stale sockets and stop idle orphaned services",
        "--json  Print JSON",
    ]),
    CommandSpec::new(
        &["tailscale"],
        "tailscale [status|serve]",
        "Tailscale tailnet support: status, and expose a local port via serve/funnel",
    ),
    CommandSpec::new(
        &["tailscale", "status"],
        "tailscale status [--json]",
        "Show tailnet state, MagicDNS name, and served endpoints (the default)",
    )
    .options(&["--json  Print machine-readable output"]),
    CommandSpec::new(
        &["tailscale", "serve"],
        "tailscale serve --port <n> [--funnel]",
        "Expose localhost:<n> on your tailnet (wraps `tailscale serve --bg`)",
    )
    .options(&[
        "--port <n>  The local port to expose",
        "--funnel    Expose publicly via Tailscale Funnel",
    ]),
    CommandSpec::new(
        &["incident"],
        "incident [--since <time>] [--until <time>] [--session <id>]",
        "Reconstruct a daemon incident from its logs",
    )
    .description(
        "Summarizes the daemon logs for a time window into an operator timeline: supervisor and worker events, session anomalies, and recovery actions. Times without a timezone are read as UTC, matching the log; the default window is the last 24 hours.",
    )
    .options(&[
        "--since <time>  Window start (ISO date/time, date, or HH:MM today; default: 24h ago)",
        "--until <time>  Window end (default: now)",
        "--session <id>  Only events naming this session id, worker id, or session name (prefix match)",
    ])
    .examples(&[
        "incident --since \"2026-09-16T20:02\" --until \"2026-09-16T20:21\"",
        "incident --session 2339fb7da605",
    ]),
    CommandSpec::new(
        &["shutdown"],
        "shutdown [--force] [--json]",
        "Stop every agent and background service",
    )
    .description(
        "Without --force, an interactive confirmation is required. --force also kills unresponsive workers.",
    )
    .options(&[
        "--force  Skip confirmation and kill unresponsive processes",
        "--json   Print JSON",
    ]),
    CommandSpec::new(
        &["mcp"],
        "mcp <add|list|get|remove>",
        "Manage user MCP servers",
    ),
    CommandSpec::new(
        &["mcp", "add"],
        "mcp add <name> --url <url> [--bearer-token-env-var <env>|--oauth] [--force]",
        "Add an HTTP or stdio MCP server",
    )
    .description("For stdio, use: mcp add <name> [--cwd <dir>] [--env CHILD=SOURCE] -- <command> [args...]")
    .options(&[
        "--scope <user|project>  user: the user settings (default); project: ./.mcp.json, shared with the repository (runs once approved)",
    ]),
    CommandSpec::new(&["mcp", "list"], "mcp list", "List user MCP servers")
        .description("Also lists the .mcp.json servers from here up to the filesystem root, with their approval."),
    CommandSpec::new(&["mcp", "get"], "mcp get <name>", "Show a user MCP server"),
    CommandSpec::new(&["mcp", "remove"], "mcp remove <name>", "Remove a user MCP server")
        .options(&["--scope <user|project>  Remove from the user settings (default) or ./.mcp.json"]),
    CommandSpec::new(
        &["mcp", "reset-project-choices"],
        "mcp reset-project-choices",
        "Forget this project's .mcp.json server approvals and rejections",
    ),
    CommandSpec::new(
        &["package"],
        "package <install|remove|list|update>",
        "Manage capability packages",
    )
    .description("Packages can provide skills, prompts, and themes."),
    CommandSpec::new(
        &["package", "install"],
        "package install <source> [--local]",
        "Install a capability package",
    )
    .options(&["--local  Install into the current project instead of the user configuration"]),
    CommandSpec::new(
        &["package", "remove"],
        "package remove <source> [--local]",
        "Remove a capability package",
    )
    .options(&["--local  Remove from the current project configuration"]),
    CommandSpec::new(
        &["package", "list"],
        "package list",
        "List installed capability packages",
    ),
    CommandSpec::new(
        &["package", "update"],
        "package update [source]",
        "Update capability packages",
    ),
    CommandSpec::new(
        &["update"],
        "update [--check] [--nightly|--stable]",
        "Update to the latest version (sessions preserved)",
    )
    .options(&[
        "--check  Print the update channel's latest release vs the running version, without installing",
        "--force     Reinstall the latest build of the channel",
        "--rollback  Restore the previous version the last update kept",
        "--nightly   Switch updates to the nightly channel (the latest main build)",
        "--stable    Return updates to the stable channel",
        "--archive <path>  Install a local release archive",
        "--source <url>     The https:// origin recorded as the release's install source (managed installs; required there with --archive)",
    ])
    .description(
        "`prime-agent update` fetches the update channel's installer (stable: \
         https://app.primeintellect.ai/prime-agent/install.sh; nightly: install-beta.sh from the \
         release download base — never a GitHub raw or workflow URL) and runs it, which installs \
         the latest Prime Agent build; your sessions and configuration (~/.prime/agent) are never \
         touched. Restart prime-agent after the update to run the new build.",
    ),
    CommandSpec::new(&["model"], "model list [search]", "Inspect available models"),
    CommandSpec::new(&["model", "list"], "model list [search]", "List available models"),
    CommandSpec::new(
        &["model", "provider"],
        "model provider <name> [--base-url URL] [--api API] [--api-key KEY] [--dry-run]",
        "Set up or change a custom provider in models.json",
    ),
    CommandSpec::new(
        &["model", "add"],
        "model add <provider>/<id> [--context-window N] [--max-tokens N] [--dry-run]",
        "Add or replace a custom model",
    ),
    CommandSpec::new(
        &["model", "remove"],
        "model remove <provider>[/<id>] [--dry-run]",
        "Remove a custom model or provider",
    ),
    CommandSpec::new(
        &["model", "import"],
        "model import <file.json> [--dry-run]",
        "Merge a models.json document into yours",
    ),
    CommandSpec::new(
        &["model", "discover"],
        "model discover <provider> [--dry-run]",
        "List a custom provider's models from its server into models/discovered/",
    ),
    CommandSpec::new(
        &["model", "split"],
        "model split [<provider>...] [--dry-run]",
        "Move model lists out of models.json into models/discovered/",
    ),
    CommandSpec::new(
        &["session"],
        "session export <file> [output]",
        "Manage saved sessions",
    ),
    CommandSpec::new(
        &["session", "export"],
        "session export <file> [output]",
        "Export a saved session to HTML",
    ),
    CommandSpec::new(
        &["prune"],
        "prune <session> [list|<index>…|biggest N|restore]",
        "Prune oversized entries (pasted images, giant text) from a saved session",
    ),
    CommandSpec::new(
        &["hook"],
        "hook bash-guard",
        "Claude Code PreToolUse hook: the kernel's grep and sed guards for Bash and Grep",
    ),
    CommandSpec::new(&["config"], "config", "Configure package resources"),
    CommandSpec::new(
        &["trust"],
        "trust [path] [--list]",
        "Trust a workspace's project configuration",
    )
    .description(
        "Project configuration that can run code or change the agent's instructions - \
.prime/agent/settings.json keys such as hooks, prompts and skills, .prime/agent/SYSTEM.md \
and APPEND_SYSTEM.md, prompt templates, and project skills (as instructions; their code never runs) - \
loads only in a trusted workspace. The decision is recorded in \
~/.prime/agent/trusted-workspaces.json, pinned to the content it covered: a change asks again.",
    )
    .options(&["--list  List the recorded decisions"])
    .examples(&["trust", "trust ~/src/project", "trust --list"]),
    CommandSpec::new(
        &["untrust"],
        "untrust [path]",
        "Stop loading a workspace's project configuration",
    )
    .description(
        "Records that the workspace is not trusted: its gated project configuration is skipped \
and the interactive client does not ask again until that configuration changes.",
    ),
    #[cfg(feature = "trace")]
    CommandSpec::new(
        &["health"],
        "health [--since <duration>] [--stuck-after <duration>] [--limit <n>] [--log <path>] [--json]",
        "Summarize recent operational failures from the structured log",
    )
    .description(
        "Reads the retained structured log and reports historian failures, provider errors, incomplete turns, and daemon recovery failures. The default window is 24h; a turn is considered stuck after 10m.",
    )
    .options(&[
        "--since <duration>       Look back this far (default: 24h)",
        "--stuck-after <duration>  Flag incomplete turns older than this (default: 10m)",
        "--limit <n>              Show at most this many incident details (default: 20, max: 200)",
        "--log <path>             Read this JSONL log instead of the default agent log",
        "--json                   Print a machine-readable summary",
    ])
    .examples(&["health", "health --since 6h --json", "health --stuck-after 30m --limit 50"]),
    #[cfg(feature = "trace")]
    CommandSpec::new(
        &["trace"],
        "trace <traceId|traceparent> [--log <path>] [--json]",
        "Show one trace from the structured log as a span tree",
    )
    .description(
        "Reads ~/.prime/agent/logs/agent.jsonl (and its rotated .old sibling), keeps the entries for one trace id and prints spans with their log lines. Trace ids appear on every log line and on session records written during a traced turn.",
    )
    .options(&[
        "--log <path>  Read this JSONL log instead of the default agent log",
        "--json        Print the raw matching log lines instead of the tree",
    ])
    .examples(&[
        "trace 0af7651916cd43dd8448eb211c80319c",
        "trace 00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
    ]),
    // The fork's continual-learning gate (pa-learning), present only with its feature.
    #[cfg(feature = "learning")]
    CommandSpec::new(
        &["learning"],
        pa_learning::command::LEARNING_USAGE,
        pa_learning::command::LEARNING_SUMMARY,
    )
    .description(pa_learning::command::LEARNING_DESCRIPTION)
    .options(pa_learning::command::LEARNING_OPTIONS)
    .examples(pa_learning::command::LEARNING_EXAMPLES),
    // The rule store (pa-rules), present only with its feature.
    #[cfg(feature = "rules")]
    CommandSpec::new(
        &["rules"],
        pa_rules::cli::RULES_USAGE,
        pa_rules::cli::RULES_SUMMARY,
    )
    .description(pa_rules::cli::RULES_DESCRIPTION)
    .options(pa_rules::cli::RULES_OPTIONS)
    .examples(pa_rules::cli::RULES_EXAMPLES),
    CommandSpec::new(
        &["factory"],
        "factory <list|import|export>",
        "Share and run factory machines from the machine library",
    )
    .description(
        "Machines are MACHINE.md templates (frontmatter plus a fenced machine-spec block) \
resolved from the bundled library shipped inside the runtime, then from the personal \
library under the agent dir. Run one with `await rlm.factory.run(\"<name>\")` from a session.",
    ),
    CommandSpec::new(
        &["factory", "list"],
        "factory list [--json]",
        "List the machine library",
    )
    .description(
        "Lists the bundled machines and the personal machines with their descriptions; \
files that fail the parser skip with a warning.",
    )
    .options(&["--json  Print JSON"]),
    CommandSpec::new(
        &["factory", "import"],
        "factory import <path> [--json]",
        "Validate and import a MACHINE.md into the personal library",
    )
    .description(
        "The machine's spec passes the kernel's write-time validator; an invalid spec \
never persists and the exact errors print verbatim.",
    )
    .options(&["--json  Print JSON"]),
    CommandSpec::new(
        &["factory", "export"],
        "factory export <name> --out <path> [--json]",
        "Export a machine to a MACHINE.md file",
    )
    .description(
        "Resolves the library machine named <name> (bundled first, then the personal \
library) and copies its MACHINE.md to the output path; an existing target is \
refused, never overwritten.",
    )
    .options(&[
        "--out <path>  Destination MACHINE.md path",
        "--json        Print JSON",
    ])
    .examples(&["factory export review-sweep --out shared-review-sweep.MACHINE.md"]),
    CommandSpec::new(
        &["prompt"],
        "prompt [--model <selector>] [--cwd <dir>] [--json]",
        "Print the assembled system prompt with its layer breakdown",
    )
    .description(
        "Assembles the effective system prompt the way a fresh root session does \
and prints the per-layer breakdown (cached static layers, then the dynamic tail) followed by the full prompt text.",
    )
    .options(&[
        "--model <selector>  Preview the per-model additions (model-prompts.toml) for a selector",
        "--cwd <dir>         Assemble for this working directory (default: current)",
        "--json              Print segments and prompt as JSON",
    ]),
    // The fork's Dream-RSI runner (pa-dream), present only with its feature.
    #[cfg(feature = "dream")]
    CommandSpec::new(
        &["dream"],
        pa_dream::command::DREAM_USAGE,
        pa_dream::command::DREAM_SUMMARY,
    )
    .description(pa_dream::command::DREAM_DESCRIPTION)
    .options(pa_dream::command::DREAM_OPTIONS)
    .examples(pa_dream::command::DREAM_EXAMPLES),
];

/// Command names that once existed and now print removal guidance.
pub const REMOVED_COMMAND_NAMES: &[&str] =
    &["app", "daemon", "install", "manage", "remove", "uninstall"];

pub fn public_command_names() -> Vec<&'static str> {
    COMMAND_SPECS
        .iter()
        .filter(|spec| spec.path.len() == 1)
        .map(|spec| spec.path[0])
        .collect()
}

struct OptionGroup {
    heading: &'static str,
    options: &'static [(&'static str, &'static str)],
}

const TOP_LEVEL_OPTION_GROUPS: &[OptionGroup] = &[
    OptionGroup {
        heading: "Run options",
        options: &[
            ("-p, --print", "Print a response and exit"),
            (
                "--mode <text|json|rpc|acp|daemon>",
                "Select the output mode (default: text)",
            ),
            ("--cwd <dir>", "Use a specific working directory"),
            ("--offline", "Disable startup network operations"),
            ("--verbose", "Force verbose startup"),
            ("--daemon-socket <path>", "Use a specific daemon socket"),
        ],
    },
    OptionGroup {
        heading: "Model options",
        options: &[
            ("--provider <name>", "Select a model provider"),
            ("--model <id>", "Select a model"),
            ("--api-key <key>", "Use an API key for this run"),
            (
                "--models <patterns>",
                "Set comma-separated models for cycling",
            ),
            (
                "--thinking <level>",
                "Set reasoning: off, minimal, low, medium, high, xhigh, max",
            ),
        ],
    },
    OptionGroup {
        heading: "Session options",
        options: &[
            ("-c, --continue", "Continue the previous session"),
            (
                "-r, --resume [path|id]",
                "Open the agents view, or resume a saved session",
            ),
            (
                "--from-pr [n|url]",
                "Resume a session linked to a pull request, or pick one",
            ),
            (
                "--fork <path|id>",
                "Fork a saved session into a new session",
            ),
            ("--session-dir <dir>", "Use a custom session directory"),
            ("--no-session", "Do not save the session"),
            (
                "--name <name>",
                "Open this directory's session of that name, or start it",
            ),
            (
                "--list-sessions",
                "List this directory's saved sessions and exit",
            ),
            (
                "-w, --worktree [name]",
                "Run in a git worktree under .prime/worktrees/ (created or reused)",
            ),
            (
                "--delete-session <id|name>",
                "Delete a saved session and exit",
            ),
            (
                "--plan",
                "Start in plan mode: investigate and plan, file edits blocked",
            ),
            (
                "--sandbox <mode>",
                "OS sandbox for the kernel and its commands this run: off, read-only, workspace-write",
            ),
            (
                "--add-dir <directory>",
                "Additional working directory for this session (repeatable)",
            ),
            (
                "--goal <objective>",
                "Seed a persistent goal for a new root session",
            ),
            (
                "--goal-token-budget <n>",
                "Set a positive token budget for --goal",
            ),
        ],
    },
    OptionGroup {
        heading: "Resource options",
        options: &[
            ("--skill <path>", "Load a skill (repeatable)"),
            ("-ns, --no-skills", "Disable skill discovery"),
            (
                "--prompt-template <path>",
                "Load a prompt template (repeatable)",
            ),
            (
                "-np, --no-prompt-templates",
                "Disable prompt template discovery",
            ),
            ("--theme <path>", "Load a theme (repeatable)"),
            ("--no-themes", "Disable theme discovery"),
            (
                "-nc, --no-context-files",
                "Disable AGENTS.md and CLAUDE.md discovery",
            ),
            (
                "--trust-workspace",
                "Trust this directory's project configuration",
            ),
        ],
    },
    OptionGroup {
        heading: "Prompt options",
        options: &[
            (
                "--system-prompt <text>",
                "Replace the default system prompt",
            ),
            (
                "--append-system-prompt <text>",
                "Append to the system prompt (repeatable)",
            ),
            ("--", "Treat all following arguments as messages"),
        ],
    },
    OptionGroup {
        heading: "Autonomous options",
        options: &[
            (
                "--autonomous",
                "Continue until gates pass or a limit is reached",
            ),
            (
                "--autonomous-gate <command>",
                "Run a completion gate (repeatable)",
            ),
            (
                "--autonomous-gate-retries <n>",
                "Set positive retries per failed gate (default: 3)",
            ),
            (
                "--autonomous-gate-timeout-ms <n>",
                "Set positive per-gate timeout in ms (default: 300000)",
            ),
            (
                "--autonomous-max-continuations <n>",
                "Set positive follow-up limit (default: 3)",
            ),
            (
                "--autonomous-max-turns <n>",
                "Set positive assistant-turn limit (default: 12)",
            ),
            (
                "--autonomous-max-tokens <n>",
                "Set positive token limit (default: 80000)",
            ),
            (
                "--autonomous-timeout-ms <n>",
                "Set positive wall-clock limit in ms (default: 1800000)",
            ),
        ],
    },
    OptionGroup {
        heading: "Help",
        options: &[
            ("-v, --version", "Show version and exit"),
            ("-h, --help", "Show this help"),
        ],
    },
];

pub fn get_command_spec(path: &[&str]) -> Option<&'static CommandSpec> {
    COMMAND_SPECS.iter().find(|spec| {
        spec.path.len() == path.len() && spec.path.iter().zip(path).all(|(a, b)| a == b)
    })
}

pub fn get_child_command_specs(path: &[&str]) -> Vec<&'static CommandSpec> {
    COMMAND_SPECS
        .iter()
        .filter(|spec| {
            spec.path.len() == path.len() + 1
                && path
                    .iter()
                    .enumerate()
                    .all(|(index, segment)| spec.path[index] == *segment)
        })
        .collect()
}

/// True when a `help <path>` request resolves to help rather than a message.
pub fn is_help_command_request(path: &[&str]) -> bool {
    if path.is_empty() || get_command_spec(path).is_some() {
        return true;
    }
    if REMOVED_COMMAND_NAMES.contains(&path[0]) {
        return true;
    }
    if get_command_spec(&path[..1]).is_some() {
        return true;
    }
    let parent = &path[..path.len() - 1];
    let candidates: Vec<&str> = get_child_command_specs(parent)
        .into_iter()
        .map(|spec| spec.path[spec.path.len() - 1])
        .collect();
    find_command_suggestion(path[path.len() - 1], &candidates).is_some()
}

/// Suggest the closest candidate command name (the shared edit-distance
/// heuristic in `pa_types::slash_commands`).
pub fn find_command_suggestion<'a>(input: &str, candidates: &[&'a str]) -> Option<&'a str> {
    pa_types::slash_commands::find_slash_command_suggestion(input, candidates)
}

fn pad_end(value: &str, width: usize) -> String {
    let len = value.chars().count();
    if len >= width {
        value.to_string()
    } else {
        format!("{value}{}", " ".repeat(width - len))
    }
}

/// The full `--help` output.
pub fn format_top_level_help() -> String {
    let commands: Vec<&CommandSpec> = COMMAND_SPECS
        .iter()
        .filter(|spec| spec.path.len() == 1)
        .collect();
    let command_width = commands
        .iter()
        .map(|spec| spec.path[0].len())
        .max()
        .unwrap_or(0);
    let options = TOP_LEVEL_OPTION_GROUPS
        .iter()
        .map(|group| {
            let width = group
                .options
                .iter()
                .map(|(option, _)| option.chars().count())
                .max()
                .unwrap_or(0);
            let lines: Vec<String> = group
                .options
                .iter()
                .map(|(option, summary)| format!("  {}  {}", pad_end(option, width), summary))
                .collect();
            format!("{}:\n{}", group.heading, lines.join("\n"))
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let command_lines: Vec<String> = commands
        .iter()
        .map(|spec| {
            format!(
                "  {}  {}",
                pad_end(spec.path[0], command_width),
                spec.summary
            )
        })
        .collect();
    format!(
        "{APP_NAME} - AI coding assistant with a Python REPL tool\n\
         \n\
         Usage:\n\
         \x20 {APP_NAME} [options] [@files...] [message...]\n\
         \x20 {APP_NAME} <command> [args...]\n\
         \n\
         Options:\n\
         {options}\n\
         \n\
         Commands:\n\
         {}\n\
         \n\
         Run \"{APP_NAME} help <command>\" for command details.",
        command_lines.join("\n")
    )
}

/// Per-command help output.
pub fn format_command_help(path: &[&str]) -> Option<String> {
    let spec = get_command_spec(path)?;
    let children = get_child_command_specs(path);
    let mut sections = vec![
        format!("Usage:\n  {APP_NAME} {}", spec.usage),
        String::new(),
        format!("{}.", spec.summary),
    ];
    if let Some(description) = spec.description {
        sections.push(String::new());
        sections.push(description.to_string());
    }
    if !children.is_empty() {
        let width = children
            .iter()
            .map(|child| child.path[child.path.len() - 1].len())
            .max()
            .unwrap_or(0);
        sections.push(String::new());
        sections.push("Commands:".to_string());
        for child in children {
            sections.push(format!(
                "  {}  {}",
                pad_end(child.path[child.path.len() - 1], width),
                child.summary
            ));
        }
    }
    if !spec.options.is_empty() {
        sections.push(String::new());
        sections.push("Options:".to_string());
        for option in spec.options {
            sections.push(format!("  {option}"));
        }
    }
    if !spec.examples.is_empty() {
        sections.push(String::new());
        sections.push("Examples:".to_string());
        for example in spec.examples {
            sections.push(format!("  {APP_NAME} {example}"));
        }
    }
    Some(sections.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggestion_thresholds() {
        assert_eq!(
            find_command_suggestion("schedul", &["schedule", "list"]),
            Some("schedule")
        );
        // Two-character tolerance would let "tmp" masquerade as "mcp", so
        // short tokens allow a single-character typo only.
        assert_eq!(find_command_suggestion("tmp", &["mcp"]), None);
        assert_eq!(find_command_suggestion("bogus", &["list"]), None);
    }

    #[test]
    fn help_command_request() {
        assert!(is_help_command_request(&["schedule", "bogus"]));
        assert!(!is_help_command_request(&["bogus"]));
        assert!(is_help_command_request(&[]));
        assert!(is_help_command_request(&["daemon"]));
    }
}
