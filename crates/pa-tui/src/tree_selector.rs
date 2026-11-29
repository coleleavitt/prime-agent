//! The `/tree` selector surface: the bordered pane over the tree list,
//! its label-edit input, and the post-selection "Summarize branch?"
//! choice (TS `TreeSelectorComponent`).

use serde_json::Value;

use crate::Line;
use crate::keybindings::KeybindingsManager;
use crate::search_input::SearchInput;
use crate::theme::{Theme, ThemeColor};
use crate::tree_list::{FilterMode, TreeList, TreeListAction};
use crate::tree_nodes::{TreeNode, build_tree};
use crate::width::{line_width, truncate_line};

/// What the caller must run after a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeSelectorAction {
    /// Nothing emitted; the view re-renders from the component state.
    None,
    /// Navigate to the entry (the daemon `navigate_tree` call).
    Navigate {
        target_id: String,
        summarize: bool,
        custom_instructions: Option<String>,
    },
    Cancel,
    /// A label was saved: persist it (`set_session_entry_label`).
    LabelChange {
        entry_id: String,
        label: Option<String>,
    },
}

/// The interactive modes inside the selector pane.
enum Mode {
    /// The tree list.
    Tree,
    /// The label input for one entry (TS `LabelInput`): the search
    /// input holds the draft, so its full edit grammar (Backspace,
    /// Delete, the word/line kills) owns the non-intercepted keys.
    LabelInput {
        entry_id: String,
        input: SearchInput,
    },
    /// "Summarize branch?" (the TS three-option selector).
    Summarize { target_id: String, selected: usize },
    /// Custom summarization instructions (the TS inline editor).
    CustomPrompt {
        target_id: String,
        input: SearchInput,
    },
}

const SUMMARIZE_OPTIONS: [&str; 3] = ["No summary", "Summarize", "Summarize with custom prompt"];

/// The `/tree` selector.
pub struct TreeSelector {
    list: TreeList,
    mode: Mode,
    /// The `branchSummary.skipPrompt` setting: select navigates
    /// directly with no summary instead of asking.
    skip_summarize_prompt: bool,
}

impl TreeSelector {
    /// Build the selector over the `get_session_tree` response data.
    pub fn new(
        data: &Value,
        terminal_rows: u16,
        skip_summarize_prompt: bool,
        initial_filter_mode: FilterMode,
    ) -> Option<Self> {
        let flat = crate::tree_nodes::parse_flat_nodes(data);
        if flat.is_empty() {
            return None;
        }
        let tree: Vec<TreeNode> = build_tree(flat);
        if tree.is_empty() {
            return None;
        }
        let leaf_id = data
            .get("leafId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let max_visible_lines = (terminal_rows as usize / 2).max(5);
        let list = TreeList::new(&tree, leaf_id, max_visible_lines, None, initial_filter_mode);
        Some(TreeSelector {
            list,
            mode: Mode::Tree,
            skip_summarize_prompt,
        })
    }

    /// The current leaf id (the caller's no-op check).
    #[must_use]
    pub fn current_leaf_id(&self) -> Option<&str> {
        self.list.current_leaf_id()
    }

    /// Re-open helper: after a cancelled branch summary, TS re-shows
    /// the selector with the same selection.
    pub fn set_initial_selection(&mut self, entry_id: Option<&str>) {
        self.list.move_selection_to(entry_id);
    }

    /// Apply a saved label locally.
    pub fn update_label(&mut self, entry_id: &str, label: Option<&str>) {
        self.list
            .update_node_label(entry_id, label.map(str::to_string), "");
    }

    /// One bracketed paste (TS routes the raw data to the open input):
    /// the label and custom-prompt inputs take it, the tree search
    /// appends it, and the summarize choice list consumes it.
    pub fn paste(&mut self, text: &str) {
        match &mut self.mode {
            Mode::Tree => self.list.paste(text),
            Mode::LabelInput { input, .. } | Mode::CustomPrompt { input, .. } => input.paste(text),
            Mode::Summarize { .. } => {}
        }
    }

    /// Handle one key id; the emitted action carries the caller's work.
    pub fn handle_key(&mut self, kb: &KeybindingsManager, id: &str) -> TreeSelectorAction {
        match &mut self.mode {
            Mode::Tree => match self.list.handle_key(kb, id) {
                TreeListAction::Select(target_id) => {
                    if self.skip_summarize_prompt {
                        TreeSelectorAction::Navigate {
                            target_id,
                            summarize: false,
                            custom_instructions: None,
                        }
                    } else {
                        self.mode = Mode::Summarize {
                            target_id,
                            selected: 0,
                        };
                        TreeSelectorAction::None
                    }
                }
                TreeListAction::Cancel => TreeSelectorAction::Cancel,
                TreeListAction::EditLabel(entry_id) => {
                    // TS `LabelInput` seeds the input with the current label
                    // (`setValue`, which leaves the caret at 0); the port's
                    // prefill puts it at the end.
                    let current = self.list.label_of(&entry_id).unwrap_or_default();
                    let mut input = SearchInput::new();
                    input.prefill(&current);
                    self.mode = Mode::LabelInput { entry_id, input };
                    TreeSelectorAction::None
                }
                TreeListAction::None => TreeSelectorAction::None,
            },
            Mode::LabelInput { entry_id, input } => {
                if kb.matches(id, "tui.select.confirm") {
                    let label = input.value().trim().to_string();
                    let label = (!label.is_empty()).then_some(label);
                    let action = TreeSelectorAction::LabelChange {
                        entry_id: entry_id.clone(),
                        label,
                    };
                    self.mode = Mode::Tree;
                    action
                } else if kb.matches(id, "tui.select.cancel") {
                    self.mode = Mode::Tree;
                    TreeSelectorAction::None
                } else {
                    // TS `LabelInput.handleInput`: every other key id goes whole to the input.
                    input.handle_key(id, kb);
                    TreeSelectorAction::None
                }
            }
            Mode::Summarize {
                target_id,
                selected,
            } => {
                if kb.matches(id, "tui.select.confirm") {
                    match *selected {
                        0 => {
                            let target_id = target_id.clone();
                            self.mode = Mode::Tree;
                            TreeSelectorAction::Navigate {
                                target_id,
                                summarize: false,
                                custom_instructions: None,
                            }
                        }
                        1 => {
                            let target_id = target_id.clone();
                            self.mode = Mode::Tree;
                            TreeSelectorAction::Navigate {
                                target_id,
                                summarize: true,
                                custom_instructions: None,
                            }
                        }
                        _ => {
                            let target_id = target_id.clone();
                            self.mode = Mode::CustomPrompt {
                                target_id,
                                input: SearchInput::new(),
                            };
                            TreeSelectorAction::None
                        }
                    }
                } else if kb.matches(id, "tui.select.up") {
                    *selected = (*selected + SUMMARIZE_OPTIONS.len() - 1) % SUMMARIZE_OPTIONS.len();
                    TreeSelectorAction::None
                } else if kb.matches(id, "tui.select.down") {
                    *selected = (*selected + 1) % SUMMARIZE_OPTIONS.len();
                    TreeSelectorAction::None
                } else if kb.matches(id, "tui.select.cancel") {
                    // Escape re-opens the tree with the same selection.
                    self.mode = Mode::Tree;
                    TreeSelectorAction::None
                } else {
                    TreeSelectorAction::None
                }
            }
            Mode::CustomPrompt { target_id, input } => {
                if kb.matches(id, "tui.select.confirm") {
                    let instructions = input.value().trim().to_string();
                    let target_id = target_id.clone();
                    self.mode = Mode::Tree;
                    TreeSelectorAction::Navigate {
                        target_id,
                        summarize: true,
                        custom_instructions: (!instructions.is_empty()).then_some(instructions),
                    }
                } else if kb.matches(id, "tui.select.cancel") {
                    // A cancelled editor loops back to the choice.
                    let target_id = target_id.clone();
                    self.mode = Mode::Summarize {
                        target_id,
                        selected: 2,
                    };
                    TreeSelectorAction::None
                } else {
                    // TS's custom-prompt editor (`ExtensionEditorComponent`) takes
                    // every other key id whole.
                    input.handle_key(id, kb);
                    TreeSelectorAction::None
                }
            }
        }
    }

    /// The full pane.
    #[must_use]
    pub fn render(&self, theme: &Theme, width: usize, kb: &KeybindingsManager) -> Vec<Line> {
        let border = || vec![theme.fg_span(ThemeColor::Border, "─".repeat(width.max(1)))];
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Vec::new());
        lines.push(border());
        // The margin makes three leading spaces.
        lines.push(vec![crate::Span::raw("   Session Tree")]);
        // The label, filter, cycle, and time keys render from the
        // effective bindings (an override moves the hint with the
        // handler); the arrows stay TS's literal glyphs. An emptied
        // binding drops its key, and a part with every binding empty
        // drops its whole segment.
        let first = |id: &str| {
            kb.first_key(id)
                .map(|key| crate::keybindings::format_key_text(&key))
        };
        let bound = |ids: &[&str]| {
            let keys: Vec<String> = ids.iter().filter_map(|id| first(id)).collect();
            (!keys.is_empty()).then(|| keys.join("/"))
        };
        let mut parts =
            vec!["  ↑/↓: move. ←/→: page. ^←/^→ or Alt+←/Alt+→: fold/branch.".to_string()];
        if let Some(label) = first("app.tree.editLabel") {
            parts.push(format!("{label}: label."));
        }
        if let Some(filters) = bound(&[
            "app.tree.filter.default",
            "app.tree.filter.noTools",
            "app.tree.filter.userOnly",
            "app.tree.filter.labeledOnly",
            "app.tree.filter.all",
        ]) {
            match bound(&[
                "app.tree.filter.cycleForward",
                "app.tree.filter.cycleBackward",
            ]) {
                Some(cycle) => parts.push(format!("{filters}: filters ({cycle} cycle).")),
                None => parts.push(format!("{filters}: filters.")),
            }
        }
        if let Some(time) = first("app.tree.toggleLabelTimestamp") {
            parts.push(format!("{time}: label time"));
        }
        // `TruncatedText` appends a plain `...` after the color reset.
        let hints_line = vec![theme.fg_span(ThemeColor::Muted, parts.join(" "))];
        if line_width(&hints_line) > width {
            let mut hints = truncate_line(&hints_line, width.saturating_sub(3), "");
            hints.push(crate::Span::raw("..."));
            lines.push(hints);
        } else {
            lines.push(truncate_line(&hints_line, width, ""));
        }
        // The two-space indent sits outside the muted escape.
        let query = self.list.search_query();
        let search: Line = if query.is_empty() {
            vec![
                crate::Span::raw("  "),
                theme.fg_span(ThemeColor::Muted, "Type to search:".to_string()),
            ]
        } else {
            vec![
                crate::Span::raw("  "),
                theme.fg_span(ThemeColor::Muted, "Type to search: ".to_string()),
                theme.fg_span(ThemeColor::Accent, query.to_string()),
            ]
        };
        lines.push(truncate_line(&search, width, ""));
        lines.push(border());
        lines.push(Vec::new());
        match &self.mode {
            Mode::Tree | Mode::Summarize { .. } | Mode::CustomPrompt { .. } => {
                lines.extend(self.list.render(theme, width));
                match &self.mode {
                    Mode::Summarize { selected, .. } => {
                        lines.push(Vec::new());
                        lines.extend(render_choice(theme, width, kb, *selected));
                    }
                    Mode::CustomPrompt { input, .. } => {
                        lines.push(Vec::new());
                        lines.push(truncate_line(
                            &vec![theme.fg_span(
                                ThemeColor::Muted,
                                "  Custom summarization instructions".to_string(),
                            )],
                            width,
                            "",
                        ));
                        lines.push(input_row(theme, width, input));
                        lines.push(truncate_line(
                            &vec![
                                theme.fg_span(
                                    ThemeColor::Muted,
                                    input_pane_hint(kb, "save", "cancel"),
                                ),
                            ],
                            width,
                            "",
                        ));
                    }
                    _ => {}
                }
            }
            Mode::LabelInput { input, .. } => {
                lines.push(truncate_line(
                    &vec![
                        theme.fg_span(ThemeColor::Muted, "  Label (empty to remove):".to_string()),
                    ],
                    width,
                    "",
                ));
                lines.push(input_row(theme, width, input));
                lines.push(truncate_line(
                    &vec![theme.fg_span(ThemeColor::Muted, input_pane_hint(kb, "save", "cancel"))],
                    width,
                    "",
                ));
            }
        }
        lines.push(Vec::new());
        lines.push(border());
        lines
    }
}

/// The key pair every inner pane's bottom hint renders: each segment
/// carries its binding's first effective key.
fn input_pane_hint(kb: &KeybindingsManager, confirm_action: &str, cancel_action: &str) -> String {
    let segments = [
        crate::menu_panel::key_hint(kb, &["tui.select.confirm"], confirm_action),
        crate::menu_panel::key_hint(kb, &["tui.select.cancel"], cancel_action),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<String>>()
    .join("  ");
    format!("  {segments}")
}

/// The input panes' field row (TS `LabelInput.render`): the two-space
/// indent, then `Input.render` at the remaining width with its caret.
fn input_row(theme: &Theme, width: usize, input: &SearchInput) -> Line {
    let mut row = vec![crate::Span::raw("  ")];
    row.extend(crate::menu_panel::input_render(
        theme,
        width.saturating_sub(2),
        input.value(),
        input.cursor(),
        /*focused*/ true,
    ));
    truncate_line(&row, width, "")
}

/// Render the summarize choice list (the three TS options; row one is
/// "No summary").
fn render_choice(
    theme: &Theme,
    width: usize,
    kb: &KeybindingsManager,
    selected: usize,
) -> Vec<Line> {
    let mut lines = vec![truncate_line(
        &vec![theme.fg_span(ThemeColor::Muted, "  Summarize branch?".to_string())],
        width,
        "",
    )];
    for (index, option) in SUMMARIZE_OPTIONS.iter().enumerate() {
        let row = if index == selected {
            vec![
                theme.fg_span(ThemeColor::Accent, "› ".to_string()),
                crate::Span::raw(option.to_string()),
            ]
        } else {
            vec![crate::Span::raw(format!("  {option}"))]
        };
        lines.push(truncate_line(&row, width, ""));
    }
    lines.push(truncate_line(
        &vec![theme.fg_span(ThemeColor::Muted, input_pane_hint(kb, "select", "back"))],
        width,
        "",
    ));
    lines
}
