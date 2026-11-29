//! The skill-invocation card: a user message whose text is one `<skill ...>` block (what a
//! `/skill:<name>` submission expands into) renders the compact expandable card — the `[skill]`
//! label and skill name header, the content markdown under the branch gutter when expanded; the
//! block parse lives in `pa_types::skill_blocks`, shared with the session engine.

use crate::chat::{ChatEntry, Detail};
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

/// One skill-invocation card: the `[skill]` label and the skill name
/// header, the content markdown under the branch gutter when expanded.
#[derive(Debug, Clone, PartialEq)]
pub struct SkillInvocationRow {
    /// The invoked skill's name.
    pub name: String,
    /// The skill content.
    pub content: String,
}

/// The skill-invocation decode for a user message: one `<skill ...>` block renders the
/// expandable card, and a trailing user message after the block renders as its own user block
/// below it. `None` means the text is an ordinary user prompt.
#[must_use]
pub fn skill_invocation_entries(text: &str) -> Option<Vec<ChatEntry>> {
    let block = pa_types::skill_blocks::parse_skill_block(text)?;
    let mut entries = vec![ChatEntry::SkillInvocation(Box::new(SkillInvocationRow {
        name: block.name,
        content: block.content,
    }))];
    if let Some(user_message) = block.user_message {
        entries.push(ChatEntry::User { text: user_message });
    }
    Some(entries)
}

/// The card's header row: the bold `[skill]` label, a space, and the
/// skill name — the same row in both states.
fn skill_header(row: &SkillInvocationRow, theme: &Theme) -> Line {
    vec![
        super::render::custom_message_label("skill", theme),
        Span::raw(" ".to_string()),
        Span::styled(
            row.name.clone(),
            theme.fg_style(ThemeColor::CustomMessageText),
        ),
    ]
}

pub(crate) fn count_skill_invocation(
    row: &SkillInvocationRow,
    detail: Detail,
    theme: &Theme,
    width: usize,
    leading: bool,
) -> usize {
    usize::from(leading)
        + super::geometry::text_row_count(&skill_header(row, theme), width)
        + if detail.tool_output_expanded() {
            crate::branch::branch_markdown_count(
                &row.content,
                &super::geometry::markdown_style(ThemeColor::CustomMessageText, theme),
                width,
            )
        } else {
            0
        }
}

/// One skill-invocation card: the optional leading blank, the `[skill]` + name header, then the
/// content markdown under the branch gutter when expanded (the name never duplicates in the body).
#[must_use]
pub fn render_skill_invocation(
    row: &SkillInvocationRow,
    detail: Detail,
    theme: &Theme,
    width: usize,
    leading: bool,
) -> Vec<Line> {
    let mut out = Vec::new();
    if leading {
        out.push(Vec::new());
    }
    out.extend(super::render::text_rows(&skill_header(row, theme), width));
    if detail.tool_output_expanded() {
        out.extend(crate::branch::branch_markdown(
            &row.content,
            &super::geometry::markdown_style(ThemeColor::CustomMessageText, theme),
            theme,
            width,
        ));
    }
    out
}
