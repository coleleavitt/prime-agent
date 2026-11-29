//! The resource-configuration modal: a filterable, grouped checkbox list
//! over session resources with Space to toggle and Esc to close. The
//! caller supplies flat rows; this module owns filtering, selection, and
//! the terminal loop, rendered through the shared menu-panel grammar.

use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{Event, KeyEvent};
use crossterm::terminal::{self};
use ratatui::Terminal;

use crate::keybindings::{KeybindingsManager, format_key_text};
use crate::keys::key_event_to_id;
use crate::search_input::SearchInput;
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

/// One flat selector row. `Item` rows carry the caller's identity key and
/// the texts the filter matches against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectorRow {
    Group(String),
    Subgroup(String),
    Item {
        key: String,
        label: String,
        checked: bool,
        type_label: String,
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectorAction {
    /// Esc: close the view.
    Close,
    /// `app.clear`: exit the process (#2493 — the exit key is remappable).
    Exit,
    /// Space/Enter on an item: persist `enabled` for `key`; the selector
    /// has already flipped its row.
    Toggle { key: String, enabled: bool },
}

/// The maximum rows the list shows at once.
const MAX_VISIBLE: usize = 15;

/// The selector's frame chrome: which surface is being picked (the list,
/// filter, and selection behavior are shared).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectorKind {
    /// The resource-configuration modal (`prime-agent config`): checkbox
    /// semantics, Space toggles.
    ResourceConfig,
    /// The `/effort` picker: single-select semantics, Enter applies.
    Effort,
    /// The `/harness` selector (#1118): checkbox semantics over the
    /// continual harness entries, Enter or Space toggles one in place.
    Harness,
}

impl SelectorKind {
    /// The frame title and its `(key, action)` hint vocabulary.
    fn header(self) -> (&'static str, &'static [(&'static str, &'static str)]) {
        match self {
            SelectorKind::ResourceConfig => (
                "Resource Configuration",
                &[("space", "toggle"), ("escape", "close")],
            ),
            SelectorKind::Effort => (
                "Thinking Level",
                &[("enter", "select"), ("escape", "close")],
            ),
            SelectorKind::Harness => (
                "Continual Harness",
                &[("enter", "toggle"), ("escape", "close")],
            ),
        }
    }
}

/// The selector state: rows, the active filter, and the cursor position
/// within the filtered view.
#[derive(Debug, Clone)]
pub struct ConfigSelector {
    kind: SelectorKind,
    rows: Vec<SelectorRow>,
    filtered: Vec<usize>,
    search: SearchInput,
    selected: usize,
}

impl ConfigSelector {
    /// Build the resource-configuration selector from flat rows.
    #[must_use]
    pub fn new(rows: Vec<SelectorRow>) -> Self {
        Self::with_kind(rows, SelectorKind::ResourceConfig)
    }

    /// Build the selector for a specific surface (`/effort` uses
    /// [`SelectorKind::Effort`]).
    #[must_use]
    pub fn with_kind(rows: Vec<SelectorRow>, kind: SelectorKind) -> Self {
        let filtered = (0..rows.len()).collect();
        let mut selector = ConfigSelector {
            kind,
            rows,
            filtered,
            search: SearchInput::new(),
            selected: 0,
        };
        selector.select_first_item();
        selector
    }

    /// The selector's frame kind.
    #[must_use]
    pub fn kind(&self) -> SelectorKind {
        self.kind
    }

    /// The current filter query.
    #[must_use]
    pub fn query(&self) -> &str {
        self.search.value()
    }

    /// Replace the filter query in one step (the `/model <search>` prefill;
    /// typing the same characters one key at a time cannot express a
    /// space, which the key loop treats as toggle). The caret lands at
    /// the prefill's end, so the next keystroke extends it.
    pub fn set_query(&mut self, query: &str) {
        self.search.prefill(query);
        self.apply_filter();
    }

    /// A bracketed paste into the filter (TS the search `Input`'s paste).
    pub fn paste(&mut self, text: &str) {
        self.search.paste(text);
        self.apply_filter();
    }

    /// The checked state of one item row.
    #[must_use]
    pub fn checked(&self, key: &str) -> Option<bool> {
        self.rows.iter().find_map(|row| match row {
            SelectorRow::Item {
                key: row_key,
                checked,
                ..
            } => (row_key == key).then_some(*checked),
            _ => None,
        })
    }

    /// Apply a new checked state to one item row (after the settings write
    /// settled).
    pub fn set_checked(&mut self, key: &str, checked: bool) {
        for row in &mut self.rows {
            if let SelectorRow::Item {
                key: row_key,
                checked: row_checked,
                ..
            } = row
                && row_key == key
            {
                *row_checked = checked;
                return;
            }
        }
    }

    /// Move the selection to one filtered position when it holds an item
    /// row; group and subgroup rows keep the selection where it was.
    pub fn select_position(&mut self, position: usize) {
        if self.is_item(position) {
            self.selected = position;
        }
    }

    /// The filtered positions the list window renders (the click
    /// surface's item-row span).
    #[must_use]
    pub fn visible_window(&self) -> (usize, usize) {
        if self.filtered.is_empty() {
            return (0, 0);
        }
        let start = self
            .selected
            .saturating_sub(MAX_VISIBLE / 2)
            .min(self.filtered.len().saturating_sub(MAX_VISIBLE));
        (start, (start + MAX_VISIBLE).min(self.filtered.len()))
    }

    /// One key id.
    pub fn handle_key(&mut self, key: &str, kb: &KeybindingsManager) -> Option<SelectorAction> {
        if kb.matches(key, "tui.select.up") {
            self.selected = self.find_next_item(self.selected, -1);
            return None;
        }
        if kb.matches(key, "tui.select.down") {
            self.selected = self.find_next_item(self.selected, 1);
            return None;
        }
        if kb.matches(key, "tui.select.pageUp") {
            let target = self.selected.saturating_sub(MAX_VISIBLE);
            self.selected = self.nearest_item_forward(target);
            return None;
        }
        if kb.matches(key, "tui.select.pageDown") {
            let target = (self.selected + MAX_VISIBLE).min(self.filtered.len().saturating_sub(1));
            self.selected = self.nearest_item_backward(target);
            return None;
        }
        if kb.matches(key, "tui.select.cancel") {
            return Some(SelectorAction::Close);
        }
        if kb.matches(key, "app.clear") {
            return Some(SelectorAction::Exit);
        }
        if key == "space" || kb.matches(key, "tui.select.confirm") {
            return self.toggle_selected();
        }
        // TS `ConfigSelectorComponent.handleInput`'s final arm: every
        // other key id goes whole to the search `Input`.
        let previous = self.search.value().to_string();
        self.search.handle_key(key, kb);
        if self.search.value() != previous {
            self.apply_filter();
        }
        None
    }

    /// Flip the selected item and report the caller-visible toggle.
    fn toggle_selected(&mut self) -> Option<SelectorAction> {
        let index = self.filtered.get(self.selected).copied()?;
        let row = self.rows.get_mut(index)?;
        if let SelectorRow::Item {
            key,
            label: _,
            checked,
            type_label: _,
            path: _,
        } = row
        {
            *checked = !*checked;
            let enabled = *checked;
            return Some(SelectorAction::Toggle {
                key: key.clone(),
                enabled,
            });
        }
        None
    }

    /// The nearest item row at or after `from`.
    fn nearest_item_forward(&self, from: usize) -> usize {
        let mut index = from;
        while index < self.filtered.len() {
            if self.is_item(index) {
                return index;
            }
            index += 1;
        }
        self.selected
    }

    /// The nearest item row at or before `from`.
    fn nearest_item_backward(&self, from: usize) -> usize {
        let mut index = from as isize;
        while index >= 0 {
            if self.is_item(index as usize) {
                return index as usize;
            }
            index -= 1;
        }
        self.selected
    }

    fn is_item(&self, filtered_index: usize) -> bool {
        self.filtered
            .get(filtered_index)
            .is_some_and(|row_index| matches!(self.rows[*row_index], SelectorRow::Item { .. }))
    }

    /// Walk to the next/previous item row, skipping group headers (stays
    /// put when no item lies that way).
    fn find_next_item(&self, from: usize, direction: isize) -> usize {
        let mut index = from as isize + direction;
        while index >= 0 && (index as usize) < self.filtered.len() {
            if self.is_item(index as usize) {
                return index as usize;
            }
            index += direction;
        }
        from
    }

    /// Select the first item row of the filtered view (TS `selectFirstItem`).
    fn select_first_item(&mut self) {
        self.selected = self
            .filtered
            .iter()
            .position(|row_index| matches!(self.rows[*row_index], SelectorRow::Item { .. }))
            .unwrap_or(0);
    }

    /// Rebuild the filtered view: items matching the query, plus the group
    /// and subgroup rows that contain them (TS `filterItems`).
    fn apply_filter(&mut self) {
        if self.search.value().trim().is_empty() {
            self.filtered = (0..self.rows.len()).collect();
            self.select_first_item();
            return;
        }
        let query = self.search.value().to_lowercase();
        let item_matches = |row: &SelectorRow| match row {
            SelectorRow::Item {
                label,
                type_label,
                path,
                ..
            } => {
                label.to_lowercase().contains(&query)
                    || type_label.to_lowercase().contains(&query)
                    || path.to_lowercase().contains(&query)
            }
            _ => false,
        };
        // Mark matching items, then the group and subgroup headers whose
        // item region contains one.
        let mut item_kept = vec![false; self.rows.len()];
        for (index, row) in self.rows.iter().enumerate() {
            item_kept[index] = item_matches(row);
        }
        let mut header_kept = vec![false; self.rows.len()];
        let mut group_open = None;
        let mut subgroup_open = false;
        for (index, row) in self.rows.iter().enumerate() {
            match row {
                SelectorRow::Group(_) => {
                    group_open = Some(index);
                    subgroup_open = false;
                }
                SelectorRow::Subgroup(_) => {
                    subgroup_open = true;
                }
                SelectorRow::Item { .. } => {
                    if item_kept[index] {
                        if let Some(group) = group_open {
                            header_kept[group] = true;
                        }
                        if subgroup_open {
                            // Mark the nearest preceding subgroup row.
                            for back in (0..index).rev() {
                                if matches!(self.rows[back], SelectorRow::Subgroup(_)) {
                                    header_kept[back] = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
        self.filtered = (0..self.rows.len())
            .filter(|index| item_kept[*index] || header_kept[*index])
            .collect();
        self.select_first_item();
    }

    /// The selector's rendered rows through the shared menu-panel grammar:
    /// the `›` marker rows with the selection band, the group headers,
    /// the scroll indicator, the no-match row.
    fn list_rows(&self, theme: &Theme, width: usize) -> Vec<Line> {
        let mut lines: Vec<Line> = Vec::new();
        if self.filtered.is_empty() {
            lines.push(crate::menu_panel::no_match_row(
                theme,
                width,
                self.no_match_text(),
            ));
            return lines;
        }
        let (start, end) = self.visible_window();
        for (position, row_index) in self.filtered[start..end].iter().enumerate() {
            let position = start + position;
            let row = &self.rows[*row_index];
            match row {
                SelectorRow::Group(label) => lines.push(crate::width::truncate_line(
                    &vec![
                        Span::raw("  "),
                        theme.fg_span(ThemeColor::Accent, label.clone()),
                    ],
                    width,
                    "",
                )),
                SelectorRow::Subgroup(label) => lines.push(crate::width::truncate_line(
                    &vec![
                        Span::raw("    "),
                        theme.fg_span(ThemeColor::Dim, label.clone()),
                    ],
                    width,
                    "",
                )),
                SelectorRow::Item {
                    label,
                    checked,
                    type_label,
                    ..
                } => {
                    let selected = position == self.selected;
                    let checkbox = theme.fg_span(
                        if *checked {
                            ThemeColor::Success
                        } else {
                            ThemeColor::Dim
                        },
                        if *checked { "[x]" } else { "[ ]" },
                    );
                    let primary: Line = vec![checkbox, Span::raw(" "), Span::raw(label.clone())];
                    let trailing: Vec<crate::menu_panel::MenuSegment> = if type_label.is_empty() {
                        Vec::new()
                    } else {
                        vec![crate::menu_panel::MenuSegment::muted(type_label)]
                    };
                    lines.push(crate::menu_panel::menu_row(
                        theme, width, primary, &trailing, selected,
                    ));
                }
            }
        }
        if start > 0 || end < self.filtered.len() {
            let item_count = self
                .filtered
                .iter()
                .filter(|row_index| matches!(self.rows[**row_index], SelectorRow::Item { .. }))
                .count();
            let current = self.filtered[..=self.selected.min(self.filtered.len() - 1)]
                .iter()
                .filter(|row_index| matches!(self.rows[**row_index], SelectorRow::Item { .. }))
                .count();
            lines.push(crate::menu_panel::scroll_row(
                theme, width, current, item_count,
            ));
        }
        lines
    }

    /// The full modal frame: the title, the shared bordered search field,
    /// the grouped list, and the key hint (the shared menu-panel grammar).
    #[must_use]
    pub fn render(&self, theme: &Theme, width: usize, kb: &KeybindingsManager) -> Vec<Line> {
        let mut lines: Vec<Line> = vec![Vec::new(), self.header_line(theme), Vec::new()];
        lines.extend(crate::menu_panel::search_field_lines(
            theme,
            width,
            self.search.value(),
            self.search.cursor(),
            true,
            self.search_placeholder(),
        ));
        lines.extend(self.list_rows(theme, width));
        lines.push(Vec::new());
        lines.push(crate::menu_panel::hint_row(
            theme,
            width,
            &self.hint_text(kb),
        ));
        lines
    }

    /// The frame title: the surface's name, accent like every menu title.
    fn header_line(&self, theme: &Theme) -> Line {
        let (title, _) = self.kind.header();
        vec![theme.fg_span(ThemeColor::Accent, title.to_string())]
    }

    /// The search field's placeholder (the frame's filter hint).
    fn search_placeholder(&self) -> &'static str {
        match self.kind {
            SelectorKind::ResourceConfig => "Type to filter resources",
            SelectorKind::Effort => "Type to filter levels",
            SelectorKind::Harness => "Type to filter entries",
        }
    }

    /// The no-match row's message when the filter empties the list.
    fn no_match_text(&self) -> &'static str {
        match self.kind {
            SelectorKind::ResourceConfig => "No resources found",
            SelectorKind::Effort => "No matching levels",
            SelectorKind::Harness => "No harness entries",
        }
    }

    /// The key hint: an unbound action is omitted, never advertised
    /// with a default key.
    fn hint_text(&self, kb: &KeybindingsManager) -> String {
        let (_, hints) = self.kind.header();
        hints
            .iter()
            .filter_map(|(key, action)| raw_key_hint(kb, key, action))
            .collect::<Vec<String>>()
            .join(" \u{b7} ")
    }
}

/// One hint segment: the key's label when the action is available, None
/// when the action's binding is unconfigured.
fn raw_key_hint(kb: &KeybindingsManager, key: &str, action: &str) -> Option<String> {
    let label = match key {
        "space" => "Space".to_string(),
        "escape" => kb
            .first_key("tui.select.cancel")
            .map(|key| format_key_text(&key))?,
        "enter" => kb
            .first_key("tui.select.confirm")
            .map(|key| format_key_text(&key))?,
        other => format_key_text(other),
    };
    Some(format!("{label} {action}"))
}

/// Options for the selector's terminal loop.
pub struct ConfigSelectorOptions {
    pub theme: Theme,
    pub keybindings: KeybindingsManager,
    /// Headless verification seam: leave the loop after this many ms.
    pub auto_exit_ms: Option<u64>,
}

impl ConfigSelectorOptions {
    #[must_use]
    pub fn new(theme: Theme, keybindings: KeybindingsManager) -> Self {
        ConfigSelectorOptions {
            theme,
            keybindings,
            auto_exit_ms: None,
        }
    }
}

/// Run the selector until Esc (close) or Ctrl+C (exit); every error return funnels
/// through the one exit restore — an early `?` must not hand the shell a
/// terminal still in TUI state.
///
/// # Errors
///
/// Returns `Err` when the selector surface fails to mount or run.
pub fn run_config_selector(
    selector: ConfigSelector,
    options: ConfigSelectorOptions,
    on_toggle: &mut dyn FnMut(&str, bool) -> Result<()>,
) -> Result<()> {
    match run_selector_surface(selector, options, on_toggle) {
        Ok(()) => Ok(()),
        Err(error) => {
            crate::exit_restore::restore_terminal();
            Err(error)
        }
    }
}

fn run_selector_surface(
    mut selector: ConfigSelector,
    options: ConfigSelectorOptions,
    on_toggle: &mut dyn FnMut(&str, bool) -> Result<()>,
) -> Result<()> {
    crossterm::style::force_color_output(true);
    // A panic anywhere between the mount and the deliberate teardown
    // must still hand the terminal back whole.
    let _surface_restore = crate::exit_restore::SurfaceRestore::armed();
    // Enable Windows VT processing before raw ANSI mode writes.
    pa_types::platform::console_init();
    // The raw-mode bracket's `cfmakeraw` write clears IXON, the kernel's
    // one trigger for lifting a pending Ctrl+S stop.
    terminal::enable_raw_mode()?;
    // The alternate screen mounts through the ownership module, so the
    // surface's alt-screen state is tracked for every exit path.
    crate::altscreen::enter()?;
    // The same enhanced-key modes as the session: a pasted filter query
    // arrives as one chunk instead of per-line keystrokes.
    crate::enhanced_keys::enable(&mut std::io::stdout())?;
    let mut terminal = Terminal::new(crate::hyperlinks::stdout_backend())?;
    let theme = options.theme;
    let kb = options.keybindings;
    let start = Instant::now();
    loop {
        let size = terminal.size()?;
        let (width, height) = (size.width, size.height);
        let mut frame: Vec<Line> = selector.render(&theme, width as usize, &kb);
        while frame.len() < height as usize {
            frame.push(Vec::new());
        }
        frame.truncate(height as usize);
        let frame_area = ratatui::layout::Rect::new(0, 0, width, height);
        crate::hyperlinks::install_frame(&frame);
        terminal.draw(|draw_frame| {
            let lines: Vec<ratatui::text::Line<'static>> =
                frame.iter().map(crate::markdown::to_ratatui_line).collect();
            draw_frame.render_widget(ratatui::text::Text::from(lines), frame_area);
        })?;
        if crossterm::event::poll(Duration::from_millis(50))? {
            let action = match crossterm::event::read()? {
                Event::Key(key) => handle_key_event(&mut selector, key, &kb),
                Event::Paste(text) => {
                    selector.paste(&text);
                    None
                }
                _ => None,
            };
            match action {
                Some(SelectorAction::Close) => break,
                Some(SelectorAction::Exit) => {
                    crate::exit_restore::restore_terminal();
                    std::process::exit(0);
                }
                Some(SelectorAction::Toggle { key, enabled }) => {
                    on_toggle(&key, enabled)?;
                }
                None => {}
            }
        }
        if let Some(ms) = options.auto_exit_ms
            && start.elapsed() >= Duration::from_millis(ms)
        {
            break;
        }
    }
    crate::exit_restore::restore_terminal();
    Ok(())
}

fn handle_key_event(
    selector: &mut ConfigSelector,
    key: KeyEvent,
    kb: &KeybindingsManager,
) -> Option<SelectorAction> {
    // TS #2493: ctrl+c is a keybinding, not a literal — the exit rides `app.clear` and
    // the close rides `tui.select.cancel`, so remapping either re-routes the key here too.
    let id = key_event_to_id(&key)?;
    selector.handle_key(&id, kb)
}
