//! The `/settings` menu's tabs: the grouping of the settings rows and the tab strip that navigates
//! them — one `N Name` strip row under the search field, the active tab white bold (the operator's
//! 2026-09-28 selection ruling).

use super::SettingsMenuRow;
use crate::theme::{Theme, ThemeColor};
use crate::width::truncate_line;
use crate::{Line, Span};

struct TabLayout {
    name: &'static str,
    ids: &'static [&'static str],
}

/// The settings tabs: General (session behavior), Models (model-side choices), Display (what the UI
/// renders), Editor (the input editor), Agents (the agent tree and its services).
const TAB_LAYOUT: &[TabLayout] = &[
    TabLayout {
        name: "General",
        ids: &[
            "autocompact",
            "steering-mode",
            "follow-up-mode",
            "quiet-startup",
            "warnings",
            "autocompact-threshold",
        ],
    },
    TabLayout {
        name: "Models",
        ids: &["thinking", "transport", "default-service-tier"],
    },
    TabLayout {
        name: "Display",
        ids: &[
            "theme",
            "terminal-progress",
            "clear-on-shrink",
            "show-images",
            "auto-resize-images",
            "block-images",
            "mermaid-rendering",
        ],
    },
    TabLayout {
        name: "Editor",
        ids: &[
            "editor-padding",
            "autocomplete-max-visible",
            "show-hardware-cursor",
            "emoji-shortcodes",
        ],
    },
    TabLayout {
        name: "Agents",
        ids: &[
            "skill-commands",
            "builtin-skills",
            "idle-eviction-minutes",
            "tree-filter-mode",
            "harness-refinements",
            "web-search-provider",
        ],
    },
];

/// Resolve the layout against the menu's rows: each tab keeps the indices of its rows. The layout
/// is the single source of the grouping, so a non-empty row set must be covered exactly once both
/// ways — a mismatch is a programming error that panics here; an empty row set carries no tabs.
pub(crate) fn row_indices(rows: &[SettingsMenuRow]) -> Vec<(&'static str, Vec<usize>)> {
    if rows.is_empty() {
        return Vec::new();
    }
    let mut covered = vec![false; rows.len()];
    let tabs = TAB_LAYOUT
        .iter()
        .map(|tab| {
            (
                tab.name,
                tab.ids
                    .iter()
                    .map(|id| {
                        let index = rows
                            .iter()
                            .position(|row| row.id == *id)
                            .unwrap_or_else(|| {
                                panic!("the settings tab layout names {id}, which no settings row provides")
                            });
                        covered[index] = true;
                        index
                    })
                    .collect(),
            )
        })
        .collect();
    if let Some((_, row)) = rows.iter().enumerate().find(|(index, _)| !covered[*index]) {
        panic!("the settings row {} rides no tab", row.id);
    }
    tabs
}

/// The tab strip: one `N Name` per tab — the number dim, the name muted, the active tab white bold
/// (the theme's text color, not the dock's background band — the operator's 2026-09-28 selection
/// ruling). The numbers are the digit keys that jump straight to the tab.
pub(crate) fn strip_row(
    theme: &Theme,
    width: usize,
    names: &[&'static str],
    active: usize,
) -> Line {
    let mut line: Line = vec![Span::raw("  ")];
    for (index, name) in names.iter().enumerate() {
        if index > 0 {
            line.push(Span::raw("    "));
        }
        line.push(theme.fg_span(ThemeColor::Dim, (index + 1).to_string()));
        line.push(Span::raw(" "));
        line.push(if index == active {
            theme.bold(theme.fg_span(ThemeColor::Text, name.to_string()))
        } else {
            theme.fg_span(ThemeColor::Muted, name.to_string())
        });
    }
    truncate_line(&line, width, "")
}
