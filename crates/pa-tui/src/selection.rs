//! In-app mouse text selection, anchored to transcript lines: press starts it, drag extends it,
//! release copies the spanned text through OSC 52; presses outside the window start a frame
//! selection over the dock's selectable spans. Markdown table cell selection is not ported; table
//! rows select as plain text.

use ratatui::style::{Modifier, Style};

use crate::view::AgentView;
use crate::width::{char_width, line_width, slice_line_by_column};
use crate::{Line, Span};

pub(crate) const HEADER_ROWS: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SelectionPoint {
    line: usize,
    col: usize,
}

/// What a selection spans; the TS table-cell mode is not ported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionMode {
    Transcript,
    Frame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameRegion {
    line: usize,
    col: usize,
    width: usize,
}

/// The frame a frame selection started on: extraction reads the text the
/// press saw even if later frames changed.
#[derive(Debug, Clone)]
struct FrameSnapshot {
    rows: Vec<String>,
    regions: Vec<FrameRegion>,
}

/// Ordered selection endpoints: the anchor and head normalized, `None` when they coincide.
fn ordered_selection(
    anchor: Option<SelectionPoint>,
    head: Option<SelectionPoint>,
) -> Option<(SelectionPoint, SelectionPoint)> {
    let (a, b) = (anchor?, head?);
    if a.line == b.line && a.col == b.col {
        return None;
    }
    let flipped = a.line > b.line || (a.line == b.line && a.col > b.col);
    Some(if flipped { (b, a) } else { (a, b) })
}

fn selection_span(
    line: usize,
    start: SelectionPoint,
    end: SelectionPoint,
) -> Option<(usize, usize)> {
    if line < start.line || line > end.line {
        return None;
    }
    let from = if line == start.line { start.col } else { 0 };
    let to = if line == end.line {
        end.col
    } else {
        usize::MAX
    };
    Some((from, to))
}

/// Highlight `[from, to)` columns of a row with reverse video: the selected
/// run drops its styling, so the highlight reads as default-color inverted text.
pub(crate) fn highlight_line(line: &Line, from: usize, to: usize) -> Line {
    let width = line_width(line);
    let from = from.min(width);
    let to = to.min(width);
    if to <= from {
        return line.clone();
    }
    let mut out = slice_line_by_column(line, 0, from);
    let mut selected = slice_line_by_column(line, from, to - from);
    for span in &mut selected {
        span.style = Style::default().add_modifier(Modifier::REVERSED);
    }
    out.extend(selected);
    out.extend(slice_line_by_column(line, to, width - to));
    out
}

/// A row's text for the clipboard: [`row_text`], with a markdown quote border (its
/// own colored `│ ` span ahead of the text; a table's border is unstyled) as the
/// `> ` it stands for.
fn copy_row_text(line: &[Span]) -> String {
    let mut stripped = line.to_vec();
    crate::osc133::strip(&mut stripped);
    crate::inline_image::strip_markers(&mut stripped);
    crate::inline_image::blank_placeholders(&mut stripped);
    crate::hyperlinks::strip_osc8(&mut stripped);
    let mut out = String::new();
    let mut leading = true;
    for span in &stripped {
        let content = span.content.as_str();
        if leading && span.style.fg.is_some() && (content == "\u{2502} " || content == "\u{2502}") {
            out.push_str(if content.len() > "\u{2502}".len() {
                "> "
            } else {
                ">"
            });
            continue;
        }
        if !content.trim().is_empty() {
            leading = false;
        }
        out.push_str(content);
    }
    out
}

/// A row's layout prefix: its indent and quote markers (`  > > `).
fn row_prefix(row: &str) -> &str {
    let mut end = 0;
    let bytes = row.as_bytes();
    while end < bytes.len() {
        match bytes[end] {
            b' ' => end += 1,
            b'>' if bytes.get(end + 1).is_none_or(|next| *next == b' ') => end += 1,
            _ => break,
        }
    }
    &row[..end]
}

/// Whether `below` continues `above` because the renderer wrapped it there: the
/// same indent and quote depth, and `below`'s first word would not have fit on
/// `above` within `wrap_width` columns.
fn wrapped(above: &str, below: &str, wrap_width: usize) -> bool {
    let (top, bottom) = (row_prefix(above), row_prefix(below));
    let above_text = above.trim_end();
    let content = &below[bottom.len()..];
    if top != bottom || above_text.len() <= top.len() || content.trim().is_empty() {
        return false;
    }
    // A new list item or heading starts its own line however full the one above it is.
    if content.starts_with(['-', '*', '+', '#', '|'])
        || content
            .split_once(". ")
            .is_some_and(|(n, _)| n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty())
    {
        return false;
    }
    let first_word: usize = content
        .split(' ')
        .next()
        .unwrap_or("")
        .chars()
        .map(char_width)
        .sum();
    let used: usize = above_text.chars().map(char_width).sum();
    used + 1 + first_word > wrap_width
}

/// Plain text of a rendered row: styling, OSC zone markers, and hyperlinks stripped, spans joined.
fn row_text(line: &[Span]) -> String {
    let mut stripped = line.to_vec();
    crate::osc133::strip(&mut stripped);
    crate::inline_image::strip_markers(&mut stripped);
    crate::inline_image::blank_placeholders(&mut stripped);
    crate::hyperlinks::strip_osc8(&mut stripped);
    stripped.iter().map(|s| s.content.as_str()).collect()
}

/// Slice plain text by visible column (the text counterpart of
/// [`crate::width::slice_line_by_column`]).
fn slice_text_by_column(text: &str, start: usize, length: usize) -> String {
    let mut out = String::new();
    let end = start.saturating_add(length);
    let mut col = 0usize;
    for c in text.chars() {
        let width = char_width(c);
        if col >= start && col + width <= end {
            out.push(c);
        }
        col += width;
        if col >= end {
            break;
        }
    }
    out
}

/// The visible non-whitespace span of a row: the selectable run a dock row offers a frame
/// selection.
fn visible_content_span(text: &str, max_width: usize) -> Option<(usize, usize)> {
    if max_width == 0 {
        return None;
    }
    let mut from = None;
    let mut to = 0usize;
    let mut col = 0usize;
    for c in text.chars() {
        let width = char_width(c);
        let start = col;
        col += width;
        if width > 0 && !c.is_whitespace() && start < max_width {
            from.get_or_insert(start);
            to = col.min(max_width);
        }
        if col >= max_width {
            break;
        }
    }
    from.map(|from| (from, to))
}

/// What a multi-click selects (upstream #1089).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectUnit {
    /// A double click: the word under the pointer.
    Word,
    /// A triple click: the row's visible content.
    Line,
}

/// Whether `c` belongs to a double-click word: anything but whitespace and the brackets, quotes,
/// and separators that delimit words in prose and code (paths, URLs, and identifiers stay whole).
fn is_word_char(c: char) -> bool {
    !c.is_whitespace() && !"()[]{}<>'\"`,;|".contains(c)
}

/// The column span `[from, to)` of the word covering `col`: a run of word characters, or the
/// lone delimiter clicked; `None` over whitespace or past the row's end.
fn word_span(text: &str, col: usize) -> Option<(usize, usize)> {
    let mut cells: Vec<(usize, usize, char)> = Vec::new();
    let mut at = 0usize;
    for c in text.chars() {
        let width = char_width(c);
        if width > 0 {
            cells.push((at, at + width, c));
        }
        at += width;
    }
    let hit = cells
        .iter()
        .position(|(from, to, _)| (*from..*to).contains(&col))?;
    let (from, to, c) = cells[hit];
    if c.is_whitespace() {
        return None;
    }
    if !is_word_char(c) {
        return Some((from, to));
    }
    let first = cells[..hit]
        .iter()
        .rposition(|(_, _, c)| !is_word_char(*c))
        .map_or(0, |index| index + 1);
    let last = cells[hit..]
        .iter()
        .position(|(_, _, c)| !is_word_char(*c))
        .map_or(cells.len(), |index| hit + index);
    Some((cells[first].0, cells[last - 1].1))
}

/// Regions a frame selection may cover: every dock row's visible content
/// span; the dock-mounted panes (`/model`, `/effort`, `/tree`, `/fork`) select here too.
fn dock_regions(rows: &[String], first_dock_row: usize, width: usize) -> Vec<FrameRegion> {
    rows.iter()
        .enumerate()
        .skip(first_dock_row)
        .filter_map(|(line, text)| {
            let (col, end) = visible_content_span(text, width)?;
            Some(FrameRegion {
                line,
                col,
                width: end - col,
            })
        })
        .collect()
}

#[derive(Debug, Default)]
pub(crate) struct SelectionState {
    anchor: Option<SelectionPoint>,
    head: Option<SelectionPoint>,
    mode: Option<SelectionMode>,
    frame: Option<FrameSnapshot>,
    frame_text: Vec<String>,
    frame_regions: Vec<FrameRegion>,
}

impl SelectionState {
    fn clear(&mut self) {
        self.anchor = None;
        self.head = None;
        self.mode = None;
        self.frame = None;
    }

    /// Whether a drag is in progress (an anchor armed, not yet ended):
    /// transient overlays sit a drag out so a selection never reads their rows.
    pub(crate) fn is_dragging(&self) -> bool {
        self.anchor.is_some() && self.mode.is_some()
    }

    fn has_selection(&self) -> bool {
        ordered_selection(self.anchor, self.head).is_some()
    }

    fn frame_regions_for_line(regions: &[FrameRegion], line: usize) -> Vec<&FrameRegion> {
        let mut hits: Vec<&FrameRegion> = regions
            .iter()
            .filter(|region| region.line == line && region.width > 0)
            .collect();
        hits.sort_by_key(|region| region.col);
        hits
    }

    /// Inside keeps the column, outside snaps to the nearest edge.
    fn clamp_frame_point(point: SelectionPoint, regions: &[FrameRegion]) -> Option<SelectionPoint> {
        let hits = Self::frame_regions_for_line(regions, point.line);
        let first = *hits.first()?;
        let mut closest = first.col;
        let mut distance = usize::MAX;
        for region in hits {
            let start = region.col;
            let end = region.col + region.width;
            if (start..=end).contains(&point.col) {
                return Some(SelectionPoint {
                    line: point.line,
                    col: point.col.clamp(start, end),
                });
            }
            for edge in [start, end] {
                let next = point.col.abs_diff(edge);
                if next < distance {
                    closest = edge;
                    distance = next;
                }
            }
        }
        Some(SelectionPoint {
            line: point.line,
            col: closest,
        })
    }

    fn is_frame_selectable(point: SelectionPoint, regions: &[FrameRegion]) -> bool {
        regions.iter().any(|region| {
            region.line == point.line
                && point.col >= region.col
                && point.col < region.col + region.width
        })
    }

    /// The spans a frame selection covers on one line: the selection span clipped to each region.
    fn selected_frame_spans(
        line: usize,
        start: SelectionPoint,
        end: SelectionPoint,
        regions: &[FrameRegion],
    ) -> Vec<(usize, usize)> {
        let Some((span_from, span_to)) = selection_span(line, start, end) else {
            return Vec::new();
        };
        Self::frame_regions_for_line(regions, line)
            .iter()
            .filter_map(|region| {
                let from = span_from.max(region.col);
                let to = span_to.min(region.col + region.width);
                (to > from).then_some((from, to))
            })
            .collect()
    }

    fn transcript_highlight_span(&self, line: usize) -> Option<(usize, usize)> {
        if self.mode != Some(SelectionMode::Transcript) {
            return None;
        }
        let (start, end) = ordered_selection(self.anchor, self.head)?;
        selection_span(line, start, end)
    }

    fn frame_highlight_spans(&self, line: usize) -> Vec<(usize, usize)> {
        if self.mode != Some(SelectionMode::Frame) {
            return Vec::new();
        }
        let Some((start, end)) = ordered_selection(self.anchor, self.head) else {
            return Vec::new();
        };
        let regions = match &self.frame {
            Some(snapshot) => &snapshot.regions,
            None => &self.frame_regions,
        };
        Self::selected_frame_spans(line, start, end, regions)
    }

    /// Record a freshly composed frame: the plain row texts the dock regions and frame selections
    /// read.
    fn note_frame(&mut self, rows: Vec<String>, first_dock_row: usize, width: usize) {
        self.frame_regions = dock_regions(&rows, first_dock_row, width);
        self.frame_text = rows;
    }

    /// The text of a finished transcript selection: per-line column slices,
    /// trailing whitespace trimmed; `None` when only whitespace. It copies as the
    /// text the screen shows, not the screen: a markdown quote border copies as
    /// `> `, and with `wrap_width` (the column assistant text wraps at) a row the
    /// renderer wrapped joins the next one instead of breaking the line.
    fn extract_transcript_text(
        rows: &[Line],
        start: SelectionPoint,
        end: SelectionPoint,
        wrap_width: Option<usize>,
    ) -> Option<String> {
        let mut text = String::new();
        let mut previous: Option<String> = None;
        for line in start.line..=end.line {
            let Some((from, to)) = selection_span(line, start, end) else {
                continue;
            };
            let Some(source) = rows.get(line - start.line) else {
                continue;
            };
            let row = copy_row_text(source);
            let width = row.chars().map(char_width).sum();
            let from = from.min(width);
            let to = to.min(width);
            let piece = slice_text_by_column(&row, from, to - from)
                .trim_end()
                .to_string();
            match previous.as_deref() {
                None => text.push_str(&piece),
                Some(above) => {
                    if wrap_width.is_some_and(|wrap| wrapped(above, &row, wrap)) {
                        // The rest of a wrapped line: its indent and quote markers are layout.
                        let prefix = row_prefix(&row).chars().count();
                        let rest: String =
                            piece.chars().skip(prefix.saturating_sub(from)).collect();
                        text.push(' ');
                        text.push_str(rest.trim_start());
                    } else {
                        text.push('\n');
                        text.push_str(&piece);
                    }
                }
            }
            previous = Some(row);
        }
        (text.trim().length_is_not_zero()).then_some(text)
    }

    /// The text of a finished frame selection: the snapshot's rows sliced to the covered regions.
    fn extract_frame_text(&self, start: SelectionPoint, end: SelectionPoint) -> Option<String> {
        let snapshot = self.frame.as_ref()?;
        let lines = (start.line..=end.line)
            .filter_map(|line| {
                let spans = Self::selected_frame_spans(line, start, end, &snapshot.regions);
                if spans.is_empty() {
                    return None;
                }
                let row = snapshot.rows.get(line).map_or("", String::as_str);
                let parts: Vec<String> = spans
                    .iter()
                    .map(|(from, to)| slice_text_by_column(row, *from, to - from))
                    .collect();
                Some(parts.join("").trim_end().to_string())
            })
            .collect::<Vec<_>>();
        let text = lines.join("\n");
        (text.trim().length_is_not_zero()).then_some(text)
    }
}

/// `str::trim` is checked without allocating the trimmed copy.
trait TrimLength {
    fn length_is_not_zero(&self) -> bool;
}

impl TrimLength for str {
    fn length_is_not_zero(&self) -> bool {
        !self.trim().is_empty()
    }
}

impl AgentView {
    /// Shift tail-relative transcript endpoints by `delta` (content growing below keeps its
    /// selection only when they move with it); top-anchored endpoints never shift.
    pub(crate) fn shift_tail_selection_points(&mut self, delta: isize) {
        if self.selection.mode != Some(SelectionMode::Transcript) {
            return;
        }
        for point in [&mut self.selection.anchor, &mut self.selection.head]
            .into_iter()
            .flatten()
        {
            // The tail-relative points sit in the TAIL_SELECTION_ORIGIN band, within an `isize` of
            // the integer's ceiling, so the shift works in usize: neither conversion can overflow.
            point.line = if delta >= 0 {
                point.line.saturating_sub(delta as usize)
            } else {
                point.line.saturating_add(delta.unsigned_abs())
            };
        }
    }

    /// Rebase transcript endpoints from Top-anchor (absolute) coordinates onto
    /// the tail frame, the inverse of [`Self::resolve_tail_selection`]: the window
    /// re-anchors to the tail here and the selection keeps its content highlighted.
    pub(crate) fn rebase_top_selection_to_tail(&mut self, total: usize) {
        if self.selection.mode != Some(SelectionMode::Transcript) {
            return;
        }
        for point in [&mut self.selection.anchor, &mut self.selection.head]
            .into_iter()
            .flatten()
        {
            point.line = crate::view::lazy::TAIL_SELECTION_ORIGIN
                .saturating_sub(total.saturating_sub(point.line));
        }
    }

    /// Map private end-relative selection coordinates to exact transcript rows.
    pub(crate) fn resolve_tail_selection(&mut self, total: usize) {
        if self.selection.mode != Some(SelectionMode::Transcript) {
            return;
        }
        for point in [&mut self.selection.anchor, &mut self.selection.head]
            .into_iter()
            .flatten()
        {
            point.line = total.saturating_sub(
                crate::view::lazy::TAIL_SELECTION_ORIGIN.saturating_sub(point.line),
            );
        }
    }

    /// The transcript line under a screen row: `None` outside the window
    /// unless clamping, which folds the position onto the nearest window row.
    fn transcript_line_for_screen_row(
        &self,
        screen_row: usize,
        clamp_to_window: bool,
    ) -> Option<usize> {
        if self.window_rows == 0 {
            return None;
        }
        let first = HEADER_ROWS;
        let last = HEADER_ROWS + self.window_rows - 1;
        if !clamp_to_window && !(first..=last).contains(&screen_row) {
            return None;
        }
        let row = screen_row.clamp(first, last);
        Some(self.selection_window_start() + row - HEADER_ROWS)
    }

    /// Begin a transcript selection at a screen position: `false` —
    /// selection cleared — when the position is outside the transcript window.
    pub fn begin_selection(&mut self, screen_row: usize, screen_col: usize) -> bool {
        let Some(line) = self.transcript_line_for_screen_row(screen_row, false) else {
            self.selection.clear();
            return false;
        };
        let point = SelectionPoint {
            line,
            col: screen_col,
        };
        self.selection.anchor = Some(point);
        self.selection.head = Some(point);
        self.selection.mode = Some(SelectionMode::Transcript);
        self.selection.frame = None;
        true
    }

    /// Snap the selection a press just began at `(screen_row, screen_col)` to the word or row
    /// under it (a double or triple click), read from the last composed frame's text: the
    /// transcript's lines map 1:1 onto their screen columns, and a frame selection's row is the
    /// screen row. `false` — selection unchanged — over whitespace or off any text.
    pub(crate) fn select_unit_at(
        &mut self,
        screen_row: usize,
        screen_col: usize,
        unit: SelectUnit,
    ) -> bool {
        let (Some(anchor), Some(_)) = (self.selection.anchor, self.selection.mode) else {
            return false;
        };
        if anchor.col != screen_col {
            return false;
        }
        let Some(text) = self.selection.frame_text.get(screen_row) else {
            return false;
        };
        let span = match unit {
            SelectUnit::Word => word_span(text, screen_col),
            SelectUnit::Line => visible_content_span(text, usize::MAX),
        };
        let Some((from, to)) = span.filter(|(from, to)| from < to) else {
            return false;
        };
        self.selection.anchor = Some(SelectionPoint {
            col: from,
            ..anchor
        });
        self.selection.head = Some(SelectionPoint { col: to, ..anchor });
        true
    }

    /// Extend the active selection to a screen position, clamping into the window like the drag
    /// path.
    fn extend_selection(&mut self, screen_row: usize, screen_col: usize) {
        if self.selection.anchor.is_none() || self.selection.mode != Some(SelectionMode::Transcript)
        {
            return;
        }
        let Some(line) = self.transcript_line_for_screen_row(screen_row, true) else {
            return;
        };
        self.selection.head = Some(SelectionPoint {
            line,
            col: screen_col,
        });
    }

    pub fn extend_active_selection(&mut self, screen_row: usize, screen_col: usize) {
        match self.selection.mode {
            Some(SelectionMode::Frame) => self.extend_frame_selection(screen_row, screen_col),
            Some(SelectionMode::Transcript) => self.extend_selection(screen_row, screen_col),
            None => {}
        }
    }

    /// Begin a frame selection at a screen position: `false` — selection
    /// cleared — when the position is not inside a selectable region.
    pub fn begin_frame_selection(&mut self, screen_row: usize, screen_col: usize) -> bool {
        let height = self.frame_rows;
        if height == 0 {
            self.selection.clear();
            return false;
        }
        let row = screen_row.min(height - 1);
        let point = SelectionPoint {
            line: row,
            col: screen_col,
        };
        if !SelectionState::is_frame_selectable(point, &self.selection.frame_regions) {
            self.selection.clear();
            return false;
        }
        self.selection.frame = Some(FrameSnapshot {
            rows: self.selection.frame_text.clone(),
            regions: self.selection.frame_regions.clone(),
        });
        self.selection.anchor = Some(point);
        self.selection.head = Some(point);
        self.selection.mode = Some(SelectionMode::Frame);
        true
    }

    /// Extend a frame selection, clamping into the snapshot's regions.
    fn extend_frame_selection(&mut self, screen_row: usize, screen_col: usize) {
        if self.selection.anchor.is_none() || self.selection.mode != Some(SelectionMode::Frame) {
            return;
        }
        let Some(snapshot) = self.selection.frame.clone() else {
            return;
        };
        if snapshot.rows.is_empty() {
            return;
        }
        let row = screen_row.min(snapshot.rows.len() - 1);
        let clamped = SelectionState::clamp_frame_point(
            SelectionPoint {
                line: row,
                col: screen_col,
            },
            &snapshot.regions,
        );
        if let Some(clamped) = clamped {
            self.selection.head = Some(clamped);
        }
    }

    /// The column a renderer-wrapped transcript row reaches past: assistant text sits
    /// behind a one-column margin and wraps at the view width less two
    /// (`chat::render_markdown_block`).
    pub(crate) fn copy_wrap_width(&self) -> usize {
        self.layout_width.saturating_sub(1)
    }

    /// Finish the active selection and return its plain text: `None` when
    /// nothing but whitespace is spanned. The selection is cleared either way.
    pub fn end_active_selection(&mut self) -> Option<String> {
        let text = match self.selection.mode {
            Some(SelectionMode::Transcript) => {
                let sel = ordered_selection(self.selection.anchor, self.selection.head);
                sel.and_then(|(start, end)| {
                    let sparse = crate::image_component::with_fullscreen_image_fallback(|| {
                        self.sparse_selection_rows(start.line, end.line - start.line + 1)
                    });
                    if let Some(rows) = sparse {
                        return SelectionState::extract_transcript_text(
                            &rows,
                            start,
                            end,
                            Some(self.copy_wrap_width()),
                        );
                    }
                    self.resolve_sparse_geometry();
                    let (start, end) =
                        ordered_selection(self.selection.anchor, self.selection.head)?;
                    let rows = crate::image_component::with_fullscreen_image_fallback(|| {
                        let layout = self.layout_pass(self.layout_width);
                        self.transcript_window(&layout, start.line, end.line - start.line + 1)
                    });
                    SelectionState::extract_transcript_text(
                        &rows,
                        start,
                        end,
                        Some(self.copy_wrap_width()),
                    )
                })
            }
            Some(SelectionMode::Frame) => {
                let sel = ordered_selection(self.selection.anchor, self.selection.head);
                sel.and_then(|(start, end)| self.selection.extract_frame_text(start, end))
            }
            None => None,
        };
        self.selection.clear();
        text
    }

    pub fn clear_selection(&mut self) {
        self.selection.clear();
    }

    pub fn has_selection(&self) -> bool {
        self.selection.has_selection()
    }

    /// The auto-scroll direction a drag at `screen_row` arms: dragging past
    /// the window edge the head moved towards scrolls that way.
    pub fn selection_auto_scroll_direction(&self, screen_row: usize) -> Option<isize> {
        if self.selection.mode != Some(SelectionMode::Transcript) {
            return None;
        }
        let (anchor, head) = (self.selection.anchor?, self.selection.head?);
        let first = HEADER_ROWS;
        let last = HEADER_ROWS + self.window_rows.saturating_sub(1);
        if head.line < anchor.line && screen_row <= first && self.selection_window_start() > 0 {
            return Some(-1);
        }
        if head.line > anchor.line
            && screen_row >= last
            && (!self.is_following() || self.scroll_top < self.last_max_scroll)
        {
            return Some(1);
        }
        None
    }

    /// Scroll one step for an auto-scrolling selection, extending the head
    /// onto the edge row; `false` when the window did not move.
    pub fn scroll_selection(&mut self, direction: isize, screen_col: usize) -> bool {
        if self.selection.mode != Some(SelectionMode::Transcript) {
            return false;
        }
        let previous = self.selection_window_start();
        self.scroll_by(direction);
        if self.selection_window_start() == previous {
            return false;
        }
        let edge = if direction < 0 {
            HEADER_ROWS
        } else {
            HEADER_ROWS + self.window_rows.saturating_sub(1)
        };
        self.extend_selection(edge, screen_col);
        true
    }

    /// The highlighted column span of one transcript line, if any (the selection-diff restyle pairs
    /// this with the cached rows).
    pub(crate) fn transcript_highlight_span(
        &self,
        transcript_line: usize,
    ) -> Option<(usize, usize)> {
        self.selection.transcript_highlight_span(transcript_line)
    }

    /// The URL of the link covering one screen cell of the last composed frame,
    /// or `None` when the position is not over a link.
    pub(crate) fn hyperlink_at(&self, row: usize, col: usize) -> Option<String> {
        crate::hyperlinks::url_at(&self.frame_links, row, col)
    }

    /// Apply frame-selection highlights to a freshly composed frame and record its plain rows.
    /// `first_dock_row` bounds where the selectable regions start: the transcript window's bottom
    /// on the session surface, row 0 when a pane (the onboarding splash) owns the frame.
    pub(crate) fn apply_frame_selection(
        &mut self,
        frame: &mut [Line],
        first_dock_row: usize,
        width: usize,
    ) {
        let rows: Vec<String> = frame.iter().map(|line| row_text(line)).collect();
        self.selection.note_frame(rows, first_dock_row, width);
        if self.selection.mode != Some(SelectionMode::Frame) {
            return;
        }
        let Some((start, end)) = ordered_selection(self.selection.anchor, self.selection.head)
        else {
            return;
        };
        for line in start.line..=end.line {
            let spans = self.selection.frame_highlight_spans(line);
            if let Some(row) = frame.get_mut(line) {
                for (from, to) in spans.iter().rev() {
                    *row = highlight_line(row, *from, *to);
                }
            }
        }
    }
}
