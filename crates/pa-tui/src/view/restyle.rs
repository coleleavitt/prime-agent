//! The selection restyle: visible window rows restyle only where the
//! selection changed — a drag extension styles the newly covered row,
//! not the window. Frames with no selection armed skip the pass.

use super::AgentView;
use crate::Line;

/// One cached window of styled rows: the walked (unstyled) base rows, the highlighted rows,
/// and the span each row carries. Valid while the base rows and start hold.
#[derive(Default)]
pub(crate) struct SelectionRestyle {
    start: usize,
    base: Vec<Line>,
    styled: Vec<Line>,
    spans: Vec<Option<(usize, usize)>>,
}

impl SelectionRestyle {
    fn valid(&self, base: &[Line], start: usize) -> bool {
        self.start == start && self.base.len() == base.len() && self.base == base
    }
}

impl AgentView {
    /// Style the window rows for the active selection, reusing cached
    /// rows wherever the highlight did not change (a drag frame's cost
    /// is the selection diff).
    pub(crate) fn selection_styled_window(&mut self, base: Vec<Line>, start: usize) -> Vec<Line> {
        // No selection anchor is armed: the styled window is the base rows themselves, and a
        // scroll frame skips the whole-window clone; an armed selection keeps the pass.
        if !self.has_selection() && !self.selection.is_dragging() {
            return base;
        }
        let spans: Vec<Option<(usize, usize)>> = (0..base.len())
            .map(|index| self.transcript_highlight_span(start + index))
            .collect();
        let reused = self.selection_restyle.valid(&base, start);
        let cached = std::mem::take(&mut self.selection_restyle);
        let mut styled = if reused {
            cached.styled
        } else {
            base.iter()
                .enumerate()
                .map(|(index, row)| match spans[index] {
                    Some((from, to)) => crate::selection::highlight_line(row, from, to),
                    None => row.clone(),
                })
                .collect::<Vec<_>>()
        };
        if reused {
            for (index, span) in spans.iter().enumerate() {
                if *span != cached.spans.get(index).copied().flatten() {
                    styled[index] = match *span {
                        Some((from, to)) => {
                            crate::selection::highlight_line(&base[index], from, to)
                        }
                        None => base[index].clone(),
                    };
                }
            }
        }
        self.selection_restyle = SelectionRestyle {
            start,
            base,
            styled,
            spans,
        };
        self.selection_restyle.styled.clone()
    }
}
