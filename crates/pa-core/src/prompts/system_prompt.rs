//! Layered system-prompt assembly: static layer files first (cacheable),
//! then the few session facts that stay fixed for the session's life. See
//! the parent module docs.
//!
//! Volatile context (instruction files, the skills inventory, MCP servers,
//! the environment, the date) is not here: it reaches the model as
//! conversation rows ([`super::session_context`]), so the system prompt is
//! byte-stable for the whole session and across sessions that share these
//! inputs, whatever their working directory, date or project.
//!
//! A child agent (`rlm_depth > 0`) reads the same layers without their
//! root-only regions, plus the child layer ([`layers::CHILD_LAYER`]): one
//! static prefix shared by every child, as the root's is by every root.

use super::layers;

/// The bundled skill the refinement trigger guidance keys on.
pub const REFINE_SKILL_NAME: &str = "refine";

/// Whether a prompt segment belongs to the cache-stable prefix or the
/// session-specific tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentKind {
    /// Cacheable static prefix content (layer files, or a user replacement).
    Static,
    /// Session-specific tail content; must never leak into [`SegmentKind::Static`].
    Dynamic,
}

/// One named slice of the assembled prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSegment {
    /// Stable segment name (`core`, `usage`, `packages`, `session-role`, ...).
    pub name: &'static str,
    pub kind: SegmentKind,
    /// Provenance: the layer file, or what generated the segment.
    pub source: &'static str,
    pub text: String,
}

impl PromptSegment {
    fn static_segment(name: &'static str, source: &'static str, text: String) -> Self {
        Self {
            name,
            kind: SegmentKind::Static,
            source,
            text,
        }
    }

    fn dynamic_segment(name: &'static str, source: &'static str, text: String) -> Self {
        Self {
            name,
            kind: SegmentKind::Dynamic,
            source,
            text,
        }
    }
}

/// The assembled prompt plus its per-layer breakdown. `cached_prefix_len` is
/// the byte length of the static prefix: `assembled[..cached_prefix_len]` is
/// byte-identical across every session that shares the same custom-prompt
/// and model-selection inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPromptBreakdown {
    pub segments: Vec<PromptSegment>,
    pub assembled: String,
    pub cached_prefix_len: usize,
}

/// Inputs for one session's prompt. Static inputs (`custom_prompt`,
/// `model_prompt_extras`) select the cached prefix; the rest are session
/// facts fixed for the session's life.
#[derive(Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent session facts the prompt reads, not a state machine"
)]
pub struct BuildSystemPromptOptions<'a> {
    /// Replaces the layered static prefix with user text. The tail still
    /// applies.
    pub custom_prompt: Option<String>,
    pub model_prompt_extras: Option<&'a str>,
    /// Active tools. Tool schemas carry tool descriptions outside the prompt.
    pub selected_tools: Option<Vec<&'a str>>,
    pub append_system_prompt: Option<String>,
    /// Whether to include the subagent surface in this session.
    pub allow_recursion: Option<bool>,
    /// Fixed recursive-agent depth for this session.
    pub rlm_depth: Option<u32>,
    /// Human-readable parent name or id for child communication doctrine.
    pub rlm_parent_agent: Option<&'a str>,
    /// Whether this child runs one factory state: the factory reads its
    /// final message, so the child does not reply to the parent.
    pub factory_child: bool,
    /// Whether the session runs without a daemon (no scheduler, no
    /// heartbeat firing). The wake-up facts the daemonless line states
    /// must match the embedding's wiring.
    pub daemonless: bool,
    /// Whether `rlm.spawn` can create children in this session (the
    /// daemonless print host or a daemon worker); a daemonless session
    /// without one cannot spawn at all.
    pub can_spawn: bool,
    /// The selected output style (`None`: the default style), fixed for
    /// the session (a mid-session switch rides a hidden row). Its block is
    /// the first tail segment; a style that does not keep the coding
    /// instructions drops the opinionated layer.
    pub output_style: Option<super::output_style::OutputStyle>,
    /// The auto-memory section (its `MEMORY.md` index included), when the
    /// session carries auto memory. Read once at session start, so it is
    /// fixed for the session (Claude Code keeps memory in the system
    /// prompt too); it varies by project, never by turn.
    pub auto_memory: Option<String>,
    /// Coordinator mode's section (Claude Code's coordinator prompt), for a
    /// root session in coordinator mode.
    pub coordinator_section: Option<String>,
    /// Whether the session starts in brief mode (Claude Code's "Talking to
    /// the user" section; a mid-session `/brief` rides a hidden row).
    pub brief_mode: bool,
}

/// Build the system prompt (assembled text only).
#[must_use]
pub fn build_system_prompt(options: &BuildSystemPromptOptions) -> String {
    system_prompt_breakdown(options).assembled
}

/// Build the system prompt with its per-layer breakdown.
#[must_use]
pub fn system_prompt_breakdown(options: &BuildSystemPromptOptions) -> SystemPromptBreakdown {
    let mut segments: Vec<PromptSegment> = Vec::new();

    // The static prefix: the user's replacement prompt, or the layered files.
    match options.custom_prompt.as_deref() {
        Some(custom) if !custom.is_empty() => {
            segments.push(PromptSegment::static_segment(
                "custom",
                "--system-prompt",
                custom.to_string(),
            ));
        }
        _ => {
            // A child agent reads the layers without their root-only
            // regions (goals, heartbeats, refinement, workflows, user-facing
            // progress rules) plus the child layer; its prefix is stable
            // across every child, as the root's is across roots.
            let audience = if options.rlm_depth.unwrap_or(0) > 0 {
                layers::LayerAudience::Child
            } else {
                layers::LayerAudience::Root
            };
            segments.push(PromptSegment::static_segment(
                "core",
                layers::layer_source("core").unwrap_or_default(),
                layers::layer_for(layers::CORE_LAYER, audience),
            ));
            segments.push(PromptSegment::static_segment(
                "usage",
                layers::layer_source("usage").unwrap_or_default(),
                layers::layer_for(layers::USAGE_LAYER, audience),
            ));
            if audience == layers::LayerAudience::Child {
                segments.push(PromptSegment::static_segment(
                    "child",
                    layers::layer_source("child").unwrap_or_default(),
                    layers::layer_for(layers::CHILD_LAYER, audience),
                ));
            }
            // Claude Code drops its coding instructions under a style
            // without `keep-coding-instructions`; the opinionated layer is
            // this prompt's equivalent.
            let keeps_coding_instructions = options
                .output_style
                .as_ref()
                .is_none_or(|style| style.keep_coding_instructions);
            if keeps_coding_instructions {
                segments.push(PromptSegment::static_segment(
                    "opinionated",
                    layers::layer_source("opinionated").unwrap_or_default(),
                    layers::layer_for(layers::OPINIONATED_LAYER, audience),
                ));
            }
            if let Some(extras) = options.model_prompt_extras {
                segments.push(PromptSegment::static_segment(
                    "model-prompts",
                    layers::layer_source("model-prompts").unwrap_or_default(),
                    extras.to_string(),
                ));
            }
        }
    }
    let cached_prefix_len = segments
        .iter()
        .map(|segment| segment.text.len())
        .sum::<usize>()
        + 2 * segments.len().saturating_sub(1);

    // The session tail, in fixed order: output style -> packages -> auto
    // memory -> session role -> coordinator -> brief -> appended prompt.
    // Each is fixed for the
    // session's life.
    let tools: Vec<&str> = options
        .selected_tools
        .clone()
        .unwrap_or_else(|| vec![pa_types::ai::PYTHON_TOOL_NAME]);
    let has_ipython = tools.contains(&pa_types::ai::PYTHON_TOOL_NAME);

    if let Some(style) = &options.output_style {
        segments.push(PromptSegment::dynamic_segment(
            "output-style",
            "outputStyle setting",
            super::output_style::output_style_section(style),
        ));
    }

    segments.push(PromptSegment::dynamic_segment(
        "packages",
        "kernel bootstrap defaults",
        packages_section(),
    ));

    if let Some(memory) = options
        .auto_memory
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        segments.push(PromptSegment::dynamic_segment(
            "auto-memory",
            "auto-memory directory",
            memory.to_string(),
        ));
    }

    let role = session_role_section(options, has_ipython);
    if !role.is_empty() {
        segments.push(PromptSegment::dynamic_segment(
            "session-role",
            "RLM recursion state",
            role,
        ));
    }

    if let Some(section) = options
        .coordinator_section
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        segments.push(PromptSegment::dynamic_segment(
            "coordinator",
            "experimental.coordinatorMode",
            section.to_string(),
        ));
    }

    if options.brief_mode {
        segments.push(PromptSegment::dynamic_segment(
            "brief",
            "experimental.briefMode",
            crate::session_engine::brief_mode::BRIEF_SECTION.to_string(),
        ));
    }

    if let Some(extra) = options.append_system_prompt.as_deref()
        && !extra.is_empty()
    {
        segments.push(PromptSegment::dynamic_segment(
            "appended-prompt",
            "--append-system-prompt",
            extra.to_string(),
        ));
    }

    let assembled = segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    SystemPromptBreakdown {
        segments,
        assembled,
        cached_prefix_len,
    }
}

fn packages_section() -> String {
    use crate::kernel::bootstrap::default_rlm_extra_import_labels;
    let mut lines = vec![format!(
        "Pre-installed Python packages: {}.",
        default_rlm_extra_import_labels().join(", ")
    )];
    lines.push(
        "Install additional packages with `uv pip install <pkg>` (this is a uv-managed venv with no pip module)."
            .to_string(),
    );
    lines.join("\n")
}

fn session_role_section(options: &BuildSystemPromptOptions, has_ipython: bool) -> String {
    let depth = options.rlm_depth.unwrap_or(0);
    let mut lines = vec![format!(
        "Recursive agent depth: {depth}{}",
        if depth == 0 { " (root)" } else { " (not root)" }
    )];
    if options.daemonless {
        lines.push(if options.can_spawn {
            "This session has no daemon: heartbeats never fire, and background `bash()` completions wake you with a queued `[bash-done]` turn; the run waits for live background commands and your subagents before it exits. Subagent replies and exit notices still wake you."
                .to_string()
        } else {
            "This session has no daemon: `rlm.spawn` is unavailable, heartbeats never fire, and background `bash()` completions wake you with a queued `[bash-done]` turn."
                .to_string()
        });
    }
    if has_ipython {
        lines.push(
            "Do not run long blocking work in a cell; start long Python work as an asyncio task and check on it in later cells."
                .to_string(),
        );
    } else {
        lines.push(
            "This session has no Python REPL (`python_repl` tool): the programmatic tools described above are unavailable here."
                .to_string(),
        );
    }
    if options.allow_recursion == Some(false) {
        lines.push("Subagent spawning is disabled in this session.".to_string());
    }
    if depth > 0 {
        lines.push(format!(
            "You are a child agent spawned by {}. Task prompts are labeled `[task from parent]`.",
            options.rlm_parent_agent.unwrap_or("your parent agent")
        ));
        if options.factory_child {
            lines.push(
                "Your final message is this state's output, which the factory reads; do not message the parent.".to_string(),
            );
        } else {
            lines.push(
                "Your final message is your result: your parent receives it when you finish."
                    .to_string(),
            );
        }
        if has_ipython {
            lines.push(
                "For long-running work, report brief progress with `await rlm.progress_note('...')` (at most 512 characters, throttled to about one note per 10 seconds); the parent sees notes without needing a reply.".to_string(),
            );
        }
    }
    lines.join("\n")
}
