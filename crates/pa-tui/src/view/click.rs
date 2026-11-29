//! The fullscreen frame's click surface: mouse-activatable surfaces
//! (activity cards, editor content rows, picker rows, dock groups)
//! project their geometry during the frame composition that already
//! computes it; a click hit-tests a bounded scan.

use super::AgentView;
use crate::chat::ChatEntry;

/// The action a plain click on one projected surface performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClickAction {
    /// Toggle the card at this chat-entry index (an expandable
    /// transcript row).
    ToggleCardExpansion(usize),
    /// Place the caret at the clicked cell: `row` indexes the editor's
    /// visible content rows, `col` is relative to the row's text start.
    PlaceCaret {
        row: usize,
        col: usize,
        content_width: usize,
    },
    /// Move the `/model` picker's selection to the clicked filtered row.
    SelectModelRow(usize),
    /// Move the `/effort` picker's selection to the
    /// clicked filtered row.
    SelectChoiceRow(usize),
    /// Open the activity dock group the click landed on (operator
    /// directive 2026-09-29). The target spans one group's segment.
    OpenDockGroup(crate::chrome::ActivityGroup),
    /// The tray's `← manage` hint: hand the pane to the agents view
    /// (operator directive 2026-09-29).
    OpenAgentsView,
}

/// `0`/`off`/`false` turns right-click copy of a message off.
pub(crate) const CLICK_COPY_ENV: &str = "PRIME_AGENT_TUI_CLICK_COPY";

fn click_copy_enabled() -> bool {
    !std::env::var(CLICK_COPY_ENV).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

/// One chat entry's visible span within the last transcript window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WindowSection {
    pub(super) entry: usize,
    pub(super) from: usize,
    pub(super) to: usize,
}

/// The editor content rows' dock geometry, recorded at compose time:
/// the content starts `dock_row + 1 + queue_header_rows` rows in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EditorClickSurface {
    /// Dock row of the editor surface's first row (its top border).
    pub(crate) dock_row: usize,
    pub(crate) rows: usize,
    /// Rows the header block inserts above the content (the queue-browse header, an
    /// action composer's header).
    pub(crate) content_offset: usize,
    /// The rendered prompt's visible width (`> `, `! `, `!! `).
    pub(crate) prompt_width: usize,
    /// The width the editor's layout wrapped at.
    pub(crate) content_width: usize,
}

/// One dock-row region the mouse can activate, dock-row indexed like
/// the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DockClickRegion {
    /// The region's row in the un-cropped dock.
    pub(crate) dock_row: usize,
    /// The row columns the region's spans occupy (start inclusive, end
    /// exclusive).
    pub(crate) cols: std::ops::Range<usize>,
    pub(crate) action: ClickAction,
}

/// One picker pane's item rows in the dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PickerClickSurface {
    /// Dock row of the picker's first rendered row.
    pub(crate) dock_row: usize,
    /// The pane's chrome rows above the item rows.
    pub(crate) chrome_rows: usize,
    /// The item rows' filtered positions.
    pub(crate) items: (usize, usize),
    pub(crate) kind: PickerKind,
}

/// The picker panes that expose clickable item rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PickerKind {
    Model,
    Choice,
}

/// The `/model` picker's chrome rows: the bordered search field
/// renders exactly three rows.
pub(crate) const MODEL_PICKER_CHROME_ROWS: usize = 3;

/// The `/effort` picker's chrome rows: the config
/// selector's header block plus the bordered search field.
pub(crate) const CHOICE_PICKER_CHROME_ROWS: usize = 6;

/// The last composed frame's clickable geometry; the inline compose
/// clears it.
#[derive(Debug, Default)]
pub(crate) struct ClickSurface {
    /// The visible window's chat entries, in window-row order.
    pub(super) window_sections: Vec<WindowSection>,
    /// Screen-row spans covered with transient overlays.
    pub(super) masked_rows: Vec<(usize, usize)>,
    /// Screen row the transcript window starts at (the pinned top bar).
    pub(super) window_screen_start: usize,
    /// Screen row of the dock's first visible row.
    pub(super) dock_screen_origin: usize,
    /// Dock rows the compose dropped from the dock's front; a click's
    /// dock row indexes the un-cropped dock.
    pub(super) dock_cropped: usize,
    pub(super) editor: Option<EditorClickSurface>,
    pub(super) picker: Option<PickerClickSurface>,
    /// The tray's hint and the dock's group segments.
    pub(super) dock_regions: Vec<DockClickRegion>,
}

impl ClickSurface {
    /// Reset for a fresh frame composition.
    pub(super) fn clear(&mut self) {
        *self = ClickSurface::default();
    }

    pub(super) fn record_dock_region(&mut self, region: DockClickRegion) {
        self.dock_regions.push(region);
    }

    /// Mask screen rows `[from, to)` (a click there must not fire the
    /// hidden row's target).
    pub(super) fn mask_rows(&mut self, from: usize, to: usize) {
        if from < to {
            self.masked_rows.push((from, to));
        }
    }

    pub(super) fn record_window_section(&mut self, entry: usize, from: usize, to: usize) {
        self.window_sections.push(WindowSection { entry, from, to });
    }

    pub(super) fn note_frame(
        &mut self,
        window_screen_start: usize,
        dock_screen_origin: usize,
        dock_cropped: usize,
    ) {
        self.window_screen_start = window_screen_start;
        self.dock_screen_origin = dock_screen_origin;
        self.dock_cropped = dock_cropped;
    }

    pub(super) fn record_editor(&mut self, surface: EditorClickSurface) {
        self.editor = Some(surface);
    }

    pub(super) fn record_picker(&mut self, surface: PickerClickSurface) {
        self.picker = Some(surface);
    }
}

impl AgentView {
    /// A message's source text: a user prompt as typed, an assistant reply's
    /// text blocks (not its thinking) joined by blank lines; `None` when empty.
    pub(crate) fn message_source(&self, entry: usize) -> Option<String> {
        let text = match self.chat.get(entry)? {
            ChatEntry::User { text } => text.trim().to_string(),
            ChatEntry::Assistant(message) => message
                .blocks
                .iter()
                .filter_map(|block| match block {
                    crate::chat::MessageBlock::Text(text) => Some(text.trim()),
                    crate::chat::MessageBlock::Thinking(_) => None,
                })
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n"),
            _ => return None,
        };
        (!text.is_empty()).then_some(text)
    }

    /// The message (a user prompt or an assistant reply with text) whose rows
    /// cover a screen cell of the last frame's transcript window: what a
    /// right-click copies as its source text (opencode's message "Copy").
    pub(crate) fn message_at(&self, screen_row: usize) -> Option<usize> {
        let click = &self.click;
        let window_row = screen_row.checked_sub(click.window_screen_start)?;
        if window_row >= self.window_rows
            || click
                .masked_rows
                .iter()
                .any(|(from, to)| screen_row >= *from && screen_row < *to)
            || !click_copy_enabled()
        {
            return None;
        }
        let section = click
            .window_sections
            .iter()
            .find(|section| window_row >= section.from && window_row < section.to)?;
        matches!(
            self.chat.get(section.entry)?,
            ChatEntry::User { .. } | ChatEntry::Assistant(_)
        )
        .then_some(section.entry)
        .filter(|entry| self.message_source(*entry).is_some())
    }

    /// The click target covering one screen cell of the last composed frame: `None` when not
    /// clickable; no transcript geometry is resolved here.
    pub(crate) fn click_target_at(
        &self,
        screen_row: usize,
        screen_col: usize,
    ) -> Option<ClickAction> {
        let click = &self.click;
        if screen_row < click.window_screen_start {
            return None;
        }
        if click
            .masked_rows
            .iter()
            .any(|(from, to)| screen_row >= *from && screen_row < *to)
        {
            return None;
        }
        let window_row = screen_row - click.window_screen_start;
        if window_row < self.window_rows {
            return self.transcript_click_target(window_row);
        }
        if screen_row < click.dock_screen_origin {
            return None;
        }
        let dock_row = screen_row - click.dock_screen_origin + click.dock_cropped;
        if let Some(picker) = click.picker {
            // Chrome rows and past-window items are not clickable.
            let visible = picker.items.1.saturating_sub(picker.items.0);
            let item = dock_row
                .checked_sub(picker.dock_row + picker.chrome_rows)
                .filter(|item| *item < visible)?;
            return Some(match picker.kind {
                PickerKind::Model => ClickAction::SelectModelRow(picker.items.0 + item),
                PickerKind::Choice => ClickAction::SelectChoiceRow(picker.items.0 + item),
            });
        }
        // The dock's chrome rows resolve before the editor: their rows
        // are never editor content rows.
        if let Some(action) = click
            .dock_regions
            .iter()
            .find(|region| {
                region.dock_row == dock_row
                    && screen_col >= region.cols.start
                    && screen_col < region.cols.end
            })
            .map(|region| region.action)
        {
            return Some(action);
        }
        let editor = click.editor?;
        // The content rows follow the surface's top border and the
        // queue-selection header.
        let content_row = dock_row
            .checked_sub(editor.dock_row + 1 + editor.content_offset)
            .filter(|row| *row < editor.rows)?;
        Some(ClickAction::PlaceCaret {
            row: content_row,
            // The row's text starts after the leading pad and the prompt.
            col: screen_col.saturating_sub(editor.prompt_width + 2),
            content_width: editor.content_width,
        })
    }

    /// The dock-row region covering one screen cell, if any.
    pub(crate) fn dock_region_at(
        &self,
        screen_row: usize,
        screen_col: usize,
    ) -> Option<&DockClickRegion> {
        let click = &self.click;
        if screen_row < click.dock_screen_origin {
            return None;
        }
        let dock_row = screen_row - click.dock_screen_origin + click.dock_cropped;
        click.dock_regions.iter().find(|region| {
            region.dock_row == dock_row
                && screen_col >= region.cols.start
                && screen_col < region.cols.end
        })
    }

    /// Record the mouse's hover position (operator directives 2026-09-26 + 2026-09-29: the hovered
    /// clickable row re-styles). Only a hover target holds the hover; the state changes on a
    /// crossing and on a DIFFERENT same-row target.
    pub(crate) fn note_hover(&mut self, row: usize, col: usize) -> bool {
        let target = self.click_target_at(row, col);
        let hover = matches!(
            target,
            Some(
                ClickAction::ToggleCardExpansion(_)
                    | ClickAction::OpenDockGroup(_)
                    | ClickAction::OpenAgentsView
            )
        )
        .then_some((row, col));
        let changed = match (self.hover_pos, hover) {
            (Some((hover_row, hover_col)), Some((row, _))) => {
                hover_row != row || self.click_target_at(hover_row, hover_col) != target
            }
            (Some(_), None) | (None, Some(_)) => true,
            (None, None) => false,
        };
        self.hover_pos = hover;
        changed
    }

    /// The click action for one transcript window row: a row inside a
    /// visible tool card, bash card, or TS `Clickable` custom row
    /// (agent message, shell completion, compaction summary,
    /// refinement outcome, skill invocation, injected prompt) toggles
    /// that row's own expansion. Other rows (user, assistant, status,
    /// slash, panels) are not clickable.
    fn transcript_click_target(&self, window_row: usize) -> Option<ClickAction> {
        let section = self
            .click
            .window_sections
            .iter()
            .find(|section| window_row >= section.from && window_row < section.to)?;
        let entry = self.chat.get(section.entry)?;
        (matches!(
            entry,
            ChatEntry::Tool(_)
                | ChatEntry::BashExecution(_)
                | ChatEntry::AgentMessage(_)
                | ChatEntry::Background(_)
                | ChatEntry::CompactionSummary { .. }
                | ChatEntry::RefinementOutcome(_)
                | ChatEntry::SkillInvocation(_)
                | ChatEntry::InjectedPrompt(_)
        ))
        .then_some(ClickAction::ToggleCardExpansion(section.entry))
    }
}
