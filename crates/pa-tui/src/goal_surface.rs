//! Thread-goal view state: the `goal_update` surface plus the tray goal
//! label. Pure state and formatting; the session view owns the
//! transcript rows.

use pa_types::goal::{GoalState, GoalStatus, empty_goal_state};

/// The announcement dedupe snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalAnnouncementSnapshot {
    pub goal_id: Option<String>,
    pub status: GoalStatus,
    pub objective: Option<String>,
    pub last_reason: Option<String>,
    pub last_error: Option<String>,
}

impl Default for GoalAnnouncementSnapshot {
    fn default() -> Self {
        announcement_snapshot(&empty_goal_state())
    }
}

#[must_use]
pub fn announcement_snapshot(goal: &GoalState) -> GoalAnnouncementSnapshot {
    GoalAnnouncementSnapshot {
        goal_id: goal.goal_id.clone(),
        status: goal.status,
        objective: goal.objective.clone(),
        last_reason: goal.last_reason.clone(),
        last_error: goal.last_error.clone(),
    }
}

/// State changes always announce; a goal-id change announces unless the
/// new state is idle; within one goal only reason/error changes
/// re-announce (an active goal never does).
#[must_use]
pub fn should_announce(
    previous: &GoalAnnouncementSnapshot,
    next: &GoalAnnouncementSnapshot,
) -> bool {
    if previous.status != next.status {
        return true;
    }
    if previous.goal_id != next.goal_id {
        return next.status != GoalStatus::Idle;
    }
    match next.status {
        GoalStatus::Active | GoalStatus::Idle => false,
        GoalStatus::Paused | GoalStatus::BudgetLimited | GoalStatus::Complete => {
            previous.last_reason != next.last_reason
        }
        GoalStatus::Error => previous.last_error != next.last_error,
    }
}

/// The token budget usage, or wall-clock seconds.
#[must_use]
pub fn format_goal_usage(goal: &GoalState) -> Option<String> {
    if let Some(budget) = goal.token_budget {
        return Some(format!("{} / {} tokens", goal.tokens_used, budget));
    }
    if goal.time_used_seconds == 0 {
        return None;
    }
    Some(format!("{}s", goal.time_used_seconds))
}

/// The status-row text for one goal state at the given terminal width.
#[must_use]
pub fn format_goal_status(goal: &GoalState, columns: usize) -> String {
    let usage_text = format_goal_usage(goal)
        .map(|usage| format!(" ({usage})"))
        .unwrap_or_default();
    match goal.status {
        GoalStatus::Idle => "No active goal".to_string(),
        GoalStatus::Active => match &goal.objective {
            Some(objective) => format!(
                "Goal{}",
                goal_detail_suffix(objective, crate::width::str_width("Goal"), columns)
            ),
            None => "Pursuing goal".to_string(),
        },
        GoalStatus::Paused => match &goal.last_reason {
            Some(reason) => format!(
                "Goal paused{}",
                goal_detail_suffix(reason, crate::width::str_width("Goal paused"), columns)
            ),
            None => "Goal paused (/goal resume)".to_string(),
        },
        GoalStatus::BudgetLimited => {
            let prefix = format!("Goal budget limited{usage_text}");
            match &goal.last_reason {
                Some(reason) => format!(
                    "{prefix}{}",
                    goal_detail_suffix(reason, crate::width::str_width(&prefix), columns)
                ),
                None => prefix,
            }
        }
        GoalStatus::Complete => match &goal.last_reason {
            Some(reason) => format!(
                "Goal complete{}",
                goal_detail_suffix(reason, crate::width::str_width("Goal complete"), columns)
            ),
            None => "Goal complete".to_string(),
        },
        GoalStatus::Error => match &goal.last_error {
            Some(error) => format!(
                "Goal error{}",
                goal_detail_suffix(error, crate::width::str_width("Goal error"), columns)
            ),
            None => "Goal error".to_string(),
        },
    }
}

/// `: <collapsed detail>` truncated to the remaining width (capped at
/// 120 columns; dropped under 8).
fn goal_detail_suffix(value: &str, prefix_width: usize, columns: usize) -> String {
    let detail: String = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if detail.is_empty() {
        return String::new();
    }
    let available_width = 120.min(columns.saturating_sub(prefix_width + 2)).max(1);
    if available_width < 8 {
        return String::new();
    }
    format!(": {}", truncate_plain(&detail, available_width))
}

/// `truncateToWidth` over unstyled text with the default `...` ellipsis.
fn truncate_plain(text: &str, width: usize) -> String {
    let line: crate::Line = vec![crate::Span::raw(text.to_string())];
    crate::width::truncate_line(&line, width, "...")
        .iter()
        .map(|span| span.content.as_str())
        .collect::<String>()
}

/// The tray label while the goal is running; terminal states
/// (idle/complete/error) carry no label.
#[must_use]
pub fn tray_goal_label(goal: &GoalState) -> Option<String> {
    match goal.status {
        GoalStatus::Active => Some(format!(
            "Pursuing goal ({})",
            format_goal_elapsed(goal.time_used_seconds)
        )),
        GoalStatus::Paused => Some(format!(
            "Goal paused ({})",
            format_goal_elapsed(goal.time_used_seconds)
        )),
        GoalStatus::BudgetLimited => Some(format!(
            "Goal budget limited ({})",
            format_goal_elapsed(goal.time_used_seconds)
        )),
        GoalStatus::Idle | GoalStatus::Complete | GoalStatus::Error => None,
    }
}

/// `45s`, `12m 05s`, `1h 07m`.
#[must_use]
pub fn format_goal_elapsed(seconds: u64) -> String {
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    let remaining_seconds = seconds % 60;
    if minutes < 60 {
        return format!("{minutes}m {remaining_seconds:02}s");
    }
    let hours = minutes / 60;
    let remaining_minutes = minutes % 60;
    format!("{hours}h {remaining_minutes:02}m")
}

/// The read-only goal panel (the operator's 2026-09-24 directive): the
/// dock's `Pursuing goal` row opens "what the goal prompt is" — the
/// wrapped objective, the status facts, the same bottom-shortcuts shape
/// as the docked panes.
#[derive(Debug, Clone, PartialEq)]
pub struct GoalPanel {
    pub goal: GoalState,
    /// The panel's row budget (`picker_viewport_rows` at open): the
    /// objective clips to it — a front-crop would hide the title and the
    /// prompt's start.
    pub viewport_rows: usize,
}

/// The status word for the panel's facts row (`Active`/`Paused`/...).
fn goal_status_word(status: GoalStatus) -> &'static str {
    match status {
        GoalStatus::Idle => "idle",
        GoalStatus::Active => "active",
        GoalStatus::Paused => "paused",
        GoalStatus::BudgetLimited => "budget limited",
        GoalStatus::Complete => "complete",
        GoalStatus::Error => "error",
    }
}

/// Render the goal panel's frame.
pub fn render_goal_panel(
    panel: &GoalPanel,
    theme: &crate::theme::Theme,
    width: usize,
    kb: &crate::keybindings::KeybindingsManager,
) -> Vec<crate::Line> {
    use crate::theme::ThemeColor;
    use crate::{Line, Span};

    let goal = &panel.goal;
    let mut lines: Vec<Line> = Vec::new();
    lines.push(vec![
        theme.fg_span(ThemeColor::BorderMuted, "\u{2500}".repeat(width.max(1))),
    ]);
    lines.push(crate::width::truncate_line(
        &vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::Text, "Goal".to_string()),
        ],
        width,
        "",
    ));
    lines.push(Vec::new());
    let objective = goal
        .objective
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("No objective recorded");
    // Non-newline control characters scrub before the wrap: an escape
    // sequence in an objective can never execute terminal control
    // operations when rendered.
    let objective: String = objective
        .chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect();
    // The wrap width stays inside the frame (2 indent + wrapped text <=
    // width): at a narrow terminal the objective wraps tighter rather
    // than rendering rows the frame would silently truncate.
    let objective_width = width.saturating_sub(4).max(1);
    // The frame's fixed rows outside the objective block (10): the objective
    // renders in whatever the viewport budget leaves, clipping with a marker
    // (a multi-screen objective keeps its title and first lines instead of
    // front-cropping them away).
    let fixed = 10;
    let objective_budget = panel.viewport_rows.saturating_sub(fixed).max(1);
    let wrapped = crate::width::wrap_text(&objective, objective_width);
    let mut shown = wrapped.len().min(objective_budget);
    let mut clipped = false;
    if wrapped.len() > shown && shown > 1 {
        shown -= 1;
        clipped = true;
    }
    for line in &wrapped[..shown] {
        let mut row: Line = vec![Span::raw("  ")];
        row.extend(line.iter().cloned());
        lines.push(crate::width::truncate_line(&row, width, ""));
    }
    if clipped {
        lines.push(vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::Dim, "\u{2026}".to_string()),
        ]);
    }
    lines.push(Vec::new());
    let facts: Vec<(&str, String)> = vec![
        ("status", goal_status_word(goal.status).to_string()),
        ("elapsed", format_goal_elapsed(goal.time_used_seconds)),
        (
            "tokens",
            match (goal.tokens_used, goal.token_budget) {
                (used, Some(budget)) => format!("{used} / {budget} tokens"),
                (used, None) => format!("{used} tokens"),
            },
        ),
    ];
    let label_width = facts
        .iter()
        .map(|(label, _)| label.chars().count())
        .max()
        .unwrap_or(0);
    for (label, value) in &facts {
        lines.push(crate::width::truncate_line(
            &vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Dim, format!("{label:<label_width$}  ")),
                theme.fg_span(ThemeColor::Muted, value.clone()),
            ],
            width,
            "",
        ));
    }
    let close = kb.first_key("tui.select.cancel").map_or_else(
        || "Esc".to_string(),
        |key| crate::keybindings::format_key_text(&key),
    );
    lines.push(Vec::new());
    lines.push(crate::menu_panel::hint_row(
        theme,
        width,
        &format!("{close} close"),
    ));
    lines.push(Vec::new());
    // The frame never renders past its budget; a terminal shorter than
    // the pane degrades by truncation, same as the docked pickers.
    lines.truncate(panel.viewport_rows.max(1));
    lines
}

/// The session view's goal state (the current `goal_update` payload) and
/// its announcement bookkeeping.
#[derive(Debug, Default)]
pub struct GoalView {
    pub goal: GoalState,
    last_announcement: GoalAnnouncementSnapshot,
    /// The transcript index of the status row the last announcement wrote:
    /// a following announcement rewrites it in place while it is still the
    /// last entry (TS `showStatus` keeps its own last row current).
    pub last_status_index: Option<usize>,
}

impl GoalView {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop the tracked status row after a transcript rebuild (the indices
    /// belong to the previous chat).
    pub fn reset_row_tracking(&mut self) {
        self.last_status_index = None;
    }

    /// Seed the state from an attach snapshot: the baseline absorbs the
    /// state so reattachment never announces.
    pub fn seed(&mut self, goal: GoalState) {
        self.goal = goal;
        self.last_announcement = announcement_snapshot(&self.goal);
    }

    /// Apply one `goal_update` (the baseline always advances): `true` when
    /// the update announces as a status row.
    pub fn apply_update(&mut self, goal: GoalState) -> bool {
        let next = announcement_snapshot(&goal);
        let announce = should_announce(&self.last_announcement, &next);
        self.goal = goal;
        self.last_announcement = next;
        announce
    }
}
