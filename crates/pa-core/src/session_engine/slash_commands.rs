//! Session-side slash-command handling: which commands execute in the
//! session engine and how their arguments parse; the command table itself
//! is shared vocabulary in `pa_types::slash_commands` (one table serves
//! every surface).

pub use pa_types::slash_commands::{
    BuiltinSlashCommand,
    ResolvedSlashCommand,
    SESSION_SLASH_COMMAND_NAMES,
    SlashCommandExecution,
    SlashCommandRegistry,
    find_slash_command_suggestion,
    is_session_slash_command_name,
    parse_slash_command,
};

/// A parsed session slash command (compact/refine/goal/autonomous).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSlashCommand {
    pub name: &'static str,
    pub args: String,
    pub text: String,
}

/// Parse a session command from input; None for non-session commands.
#[must_use]
pub fn parse_session_command(
    registry: &SlashCommandRegistry,
    text: &str,
) -> Option<SessionSlashCommand> {
    let resolved = registry.parse(text)?;
    if !is_session_slash_command_name(resolved.name) {
        return None;
    }
    Some(SessionSlashCommand {
        name: resolved.name,
        args: resolved.args.clone(),
        text: text.to_string(),
    })
}

/// Parsed `/refine` options.
#[derive(Debug, Default, PartialEq)]
pub struct RefineCommandOptions {
    pub instructions: Option<String>,
    pub rollback_id: Option<String>,
    pub global: bool,
}

/// Parse `/refine [--global] [instructions]` and `/refine rollback <id>`.
///
/// # Errors
///
/// Returns a usage-error string when `rollback` is given without a refinement id.
pub fn parse_refine_command_options(args: &str) -> Result<RefineCommandOptions, String> {
    let mut rest = args.trim();
    let mut global = false;
    if rest.starts_with("--global") && matches!(rest.as_bytes().get(8), None | Some(b' ' | b'\t')) {
        global = true;
        rest = rest["--global".len()..].trim();
    }
    if rest == "rollback" {
        return Err("Usage: /refine rollback <refinement-id>".to_string());
    }
    if let Some(tail) = rest.strip_prefix("rollback")
        && (tail.starts_with('\t') || tail.starts_with(' '))
    {
        let mut rollback_id = rest["rollback".len()..].trim().to_string();
        if rollback_id == "--global" {
            return Err("Usage: /refine rollback <refinement-id>".to_string());
        }
        if rollback_id.ends_with(" --global") {
            global = true;
            rollback_id = rollback_id.trim_end_matches(" --global").trim().to_string();
        }
        if rollback_id.is_empty() {
            return Err("Usage: /refine rollback <refinement-id>".to_string());
        }
        return Ok(RefineCommandOptions {
            instructions: None,
            rollback_id: Some(rollback_id),
            global,
        });
    }
    Ok(RefineCommandOptions {
        instructions: (!rest.is_empty()).then(|| rest.to_string()),
        rollback_id: None,
        global,
    })
}
