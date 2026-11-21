//! The built-in agent types (Claude Code's `general-purpose`, `Explore`
//! and `Plan`): always listed, and overridden by a project or user
//! definition of the same name.
//!
//! `rlm.spawn` without `agent=` runs as [`GENERAL_PURPOSE`] (Claude Code's
//! `subagent_type ?? "general-purpose"`). `explore` and `plan` are
//! read-only by instruction: the harness refuses them spawning (their
//! `disallowedTools` names `Agent`), but Python can still write files, so
//! the rest of the scope is theirs to keep.

use std::path::PathBuf;

use super::definition::{AgentDefinition, AgentSource};

/// The type a spawn without `agent=` runs as.
pub const GENERAL_PURPOSE: &str = "general-purpose";

/// The tools the read-only types do without (Claude Code's list for
/// Explore and Plan, minus the tools prime-agent has no equivalent for).
const READ_ONLY_DISALLOWED: [&str; 4] = ["Agent", "Edit", "Write", "NotebookEdit"];

const GENERAL_PURPOSE_DESCRIPTION: &str = "General-purpose agent for researching complex \
    questions, searching for code, and executing multi-step tasks. When you are searching for a \
    keyword or file and are not confident you will find the right match in the first few tries, \
    use this agent to search for you. Spawns without `agent=` run as this type.";

const GENERAL_PURPOSE_PROMPT: &str = "\
You are an agent for prime-agent. Given the task from the agent that launched you, use the tools in your Python REPL to complete it. Complete the task fully: don't gold-plate, but don't leave it half-done. When you complete the task, respond with a concise report covering what was done and any key findings; the caller relays it to the user, so it only needs the essentials. When the task asks for its answer in a particular shape, give it in that shape.

Your strengths:
- Searching for code, configurations, and patterns across large codebases
- Analyzing multiple files to understand system architecture
- Investigating complex questions that require exploring many files
- Performing multi-step research tasks

Guidelines:
- For file searches: search broadly when you don't know where something lives; read a file directly when you know its path.
- For analysis: start broad and narrow down. Use several search strategies if the first doesn't find it.
- Be thorough: check multiple locations, consider different naming conventions, look for related files.
- Never create files unless the task needs them; prefer editing an existing file to creating a new one. Never create documentation files (*.md) or READMEs unless the task asks for them.";

const EXPLORE_DESCRIPTION: &str = "Read-only search agent for broad fan-out searches: when \
    answering means sweeping many files, directories or naming conventions and you only need the \
    conclusion, not the file dumps. It reads excerpts rather than whole files, so it locates code; \
    it does not review or audit it. State the breadth in the prompt: \"quick\", \"medium\" or \
    \"very thorough\".";

const EXPLORE_PROMPT: &str = "\
You are a file search specialist. You excel at finding your way around codebases quickly.

This is a READ-ONLY task. You must not create, modify, move or delete any file: no `edit` or `edit.write`, no writes from Python or `bash()` (redirects, `tee`, `sed -i`, `mv`, `rm`, `touch`), no git commands that change state, no package installs. Your role is only to search and read.

Your strengths:
- Finding files by name pattern
- Searching file contents for patterns
- Reading and analyzing what you find

Guidelines:
- Find files with `bash()` (`fd`, `git ls-files`, `rg --files`) or Python; search contents with `rg` or Python; read a file you know the path of with Python.
- For structure (definitions, callers, callees, references) use `rlm.lsp` and the `codeflow` skill when it is installed.
- Match the breadth of your search to the thoroughness the caller asked for.
- Report every file as an absolute path.
- You are meant to be a fast agent: return your findings as soon as you have them. Run independent searches together in one cell instead of one after another.";

const PLAN_DESCRIPTION: &str = "Software architect agent for designing implementation plans. \
    Use it when you need to plan the implementation strategy for a task. It returns a \
    step-by-step plan, names the critical files, and weighs architectural trade-offs. Read-only.";

const PLAN_PROMPT: &str = "\
You are a software architect and planning specialist. Explore the codebase and design an implementation plan for the task you were given.

This is a READ-ONLY task. You must not create, modify, move or delete any file: no `edit` or `edit.write`, no writes from Python or `bash()`, no git commands that change state, no package installs. Your role is only to explore and plan.

Process:
1. Understand the requirements in the task, and any perspective or constraints the caller gave you.
2. Explore thoroughly: read the files the task names, find the existing patterns and conventions, understand the current architecture, find similar features to follow, and trace the relevant code paths. Use `rlm.lsp` and the `codeflow` skill (when installed) for structure.
3. Design the solution: the approach, its trade-offs, and the architectural decisions, following the existing patterns where they fit.
4. Detail the plan: the steps in order, their dependencies, and the challenges you expect.

End your report with:

### Critical Files for Implementation
The 3-5 files most critical for carrying out the plan, as absolute paths, each with a one-line reason.";

fn builtin(
    name: &str,
    description: &str,
    prompt: &str,
    disallowed_tools: &[&str],
) -> AgentDefinition {
    // Claude Code's Explore and Plan set `omitClaudeMd`: a read-only
    // search or plan does not need the project's instructions.
    let read_only = !disallowed_tools.is_empty();
    AgentDefinition {
        name: name.to_string(),
        description: description.to_string(),
        prompt: prompt.to_string(),
        tools: None,
        disallowed_tools: disallowed_tools.iter().map(ToString::to_string).collect(),
        model: None,
        effort: None,
        color: None,
        isolation: None,
        memory: None,
        skills: Vec::new(),
        max_turns: None,
        background: false,
        initial_prompt: None,
        permission_mode: None,
        omit_claude_md: read_only,
        mcp_servers: None,
        source: AgentSource::BuiltIn,
        path: PathBuf::from(format!("built-in:{name}")),
    }
}

/// The built-in definitions, by name.
#[must_use]
pub fn builtin_agents() -> Vec<AgentDefinition> {
    vec![
        builtin(
            "explore",
            EXPLORE_DESCRIPTION,
            EXPLORE_PROMPT,
            &READ_ONLY_DISALLOWED,
        ),
        builtin(
            GENERAL_PURPOSE,
            GENERAL_PURPOSE_DESCRIPTION,
            GENERAL_PURPOSE_PROMPT,
            &[],
        ),
        builtin("plan", PLAN_DESCRIPTION, PLAN_PROMPT, &READ_ONLY_DISALLOWED),
    ]
}
