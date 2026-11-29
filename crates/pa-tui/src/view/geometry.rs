//! Exact count-only geometry for every transcript entry family.
use super::AgentView;
use crate::chat::ChatEntry;

impl AgentView {
    pub(super) fn count_entry_rows(&self, index: usize, width: usize) -> usize {
        self.note_entry_work();
        let entry = &self.chat[index];
        // TS `precededByToolActivity` = the compact set.
        let preceded_by_tool = index > 0 && Self::is_compact_neighbor(&self.chat[index - 1]);
        let spacing = self.entry_spacing(index, entry, index == 0, preceded_by_tool);
        let detail = self.entry_detail(index);
        match entry {
            ChatEntry::Status { text, .. } => {
                1 + if text.trim().is_empty() {
                    0
                } else {
                    crate::width::wrapped_text_count(text, width.saturating_sub(2).max(1))
                }
            }
            ChatEntry::User { text } => {
                usize::from(spacing)
                    + crate::chat::user_block_row_count(
                        text,
                        &self.theme,
                        &self.code_block_indent,
                        width,
                    )
            }
            ChatEntry::Assistant(message) => {
                let layout = self.assistant_layout(index, message, detail);
                let message = &*layout;
                // Settled blocks replay from the entry's render cache.
                let caches = self.md_caches.borrow();
                let empty = crate::markdown::MarkdownBlockCache::default();
                crate::chat::assistant_row_count(
                    message,
                    detail,
                    &self.theme,
                    &self.code_block_indent,
                    self.mermaid_mode,
                    width,
                    preceded_by_tool,
                    caches.get(&index).unwrap_or(&empty),
                )
            }
            ChatEntry::SlashCommand { text } => {
                usize::from(spacing)
                    + crate::chat_slash::slash_command_row_count(text, &self.theme, width)
            }
            ChatEntry::AgentMessage(row) => {
                crate::custom_message::geometry::agent_message_row_count(
                    row,
                    detail,
                    &self.theme,
                    width,
                    spacing,
                    self.mermaid_mode,
                )
            }
            ChatEntry::Background(row) => {
                crate::custom_message::background::row_count(row, detail, width, spacing)
            }
            ChatEntry::CustomPanel(row) => crate::custom_message::geometry::custom_panel_row_count(
                row,
                &self.theme,
                width,
                self.mermaid_mode,
            ),
            ChatEntry::BriefMessage(row) => {
                crate::custom_message::brief_message::brief_message_row_count(
                    row,
                    &self.theme,
                    width,
                )
            }
            ChatEntry::Tool(card) => {
                usize::from(spacing)
                    + crate::tool_card::count_tool_card(
                        card,
                        self.pulse_frame,
                        detail,
                        self.detail,
                        &self.theme,
                        width,
                        self.show_images,
                        self.mermaid_mode,
                    )
            }
            ChatEntry::BashExecution(card) => {
                // The card render is bounded (a 20-visual-line preview
                // plus its chrome), so the exact count reuses the render
                // instead of duplicating the wrap/preview/status logic.
                let cancel_hint = self.editor.keybindings().key_text("tui.select.cancel");
                usize::from(!card.suppress_leading_space)
                    + crate::bash_card::render_bash_execution(
                        card,
                        self.pulse_frame,
                        detail.tool_output_expanded(),
                        &cancel_hint,
                        &self.theme,
                        width,
                    )
                    .len()
            }
            ChatEntry::SkillInvocation(row) => {
                crate::custom_message::skill_invocation::count_skill_invocation(
                    row,
                    detail,
                    &self.theme,
                    width,
                    spacing,
                )
            }
            ChatEntry::InjectedPrompt(row) => {
                crate::custom_message::injected_prompt::count_injected_prompt(
                    row,
                    detail,
                    &self.theme,
                    width,
                )
            }
            ChatEntry::RefinementOutcome(row) => {
                crate::custom_message::refinement::count_refinement_outcome(
                    row,
                    detail,
                    &self.theme,
                    width,
                )
            }
            ChatEntry::CompactionSummary {
                summary,
                tokens_before,
                custom_instructions,
            } => {
                usize::from(spacing)
                    + crate::compaction_row::count_compaction_summary(
                        summary,
                        *tokens_before,
                        custom_instructions.as_deref(),
                        detail.tool_output_expanded(),
                        &self.theme,
                        width,
                    )
            }
            // One line; render_turn_duration never wraps.
            ChatEntry::TurnDuration(_) => 1,
        }
    }
}
