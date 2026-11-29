//! The Linux session lock, shared by the X11 and Wayland backends: logind's
//! `LockedHint`, which niri and the common X11 lockers maintain.

use crate::process::{TOOL_TIMEOUT, Tools, optional_tool, run_tool};

/// Whether the session is locked, failing closed: a missing `loginctl`, a
/// failed read, unparsable output, or a session that is not `Active`
/// (another VT) all read as locked.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "`Tools` is a zero-sized handle to the host process environment, passed around like any other backend dependency"
)]
pub(crate) fn screen_locked(tools: &Tools, absolute_loginctl: Option<&str>) -> bool {
    let Some(loginctl) = optional_tool(tools, "loginctl", absolute_loginctl) else {
        return true;
    };
    let session = tools
        .env("XDG_SESSION_ID")
        .filter(|session| !session.is_empty())
        .unwrap_or_else(|| "auto".to_string());
    let argv: Vec<String> = [
        loginctl.as_str(),
        "show-session",
        &session,
        "-p",
        "LockedHint",
        "-p",
        "Active",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect();
    let Ok(output) = run_tool(tools, &argv, TOOL_TIMEOUT) else {
        return true;
    };
    if !output.success() {
        return true;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let value = |key: &str| {
        text.lines()
            .rev()
            .filter_map(|line| line.split_once('='))
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value)
    };
    value("LockedHint") != Some("no") || value("Active") != Some("yes")
}
