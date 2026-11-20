//! The overlay's document: every loaded chat entry as Markdown source, one section per message
//! part (codex's transcript document). Tool calls carry their code and their full output as
//! fenced blocks, so the overlay searches and copies text the collapsed transcript hides.

use serde_json::Value;

use crate::chat::{ChatEntry, MessageBlock};

/// What a document line is: it picks the line's style and whether search and copy see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineRole {
    /// A section's title row ("You", "Assistant", "Tool `python_repl`").
    Title,
    /// Markdown body text outside a fence.
    Prose,
    /// A fence line or a line inside one.
    Code,
    /// The blank row closing a section.
    Gap,
}

/// One logical line of the document: unwrapped source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DocLine {
    /// The chat entry the line came from (the main transcript's entry index).
    pub(crate) entry: usize,
    /// The section the line belongs to.
    pub(crate) section: usize,
    pub(crate) text: String,
    pub(crate) role: LineRole,
}

/// One titled section: a message part's body lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Section {
    pub(crate) entry: usize,
    /// The body's line range in [`Document::lines`] (the title sits just above it).
    pub(crate) body: std::ops::Range<usize>,
}

/// The whole transcript as titled Markdown sections.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Document {
    pub(crate) lines: Vec<DocLine>,
    pub(crate) sections: Vec<Section>,
}

/// An open fence: its marker character and run length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fence {
    pub(crate) marker: char,
    pub(crate) len: usize,
}

impl Fence {
    /// The fence a line opens or closes: three or more backticks or tildes after up to three
    /// spaces of indent.
    pub(crate) fn parse(line: &str) -> Option<Self> {
        let trimmed = line.trim_start_matches(' ');
        if line.len() - trimmed.len() > 3 {
            return None;
        }
        let marker = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
        let len = trimmed.chars().take_while(|c| *c == marker).count();
        (len >= 3).then_some(Self { marker, len })
    }

    /// Whether `line` closes this fence: the same marker, at least as long, nothing after it.
    pub(crate) fn closed_by(self, line: &str) -> bool {
        Self::parse(line).is_some_and(|other| {
            other.marker == self.marker
                && other.len >= self.len
                && line.trim().chars().all(|c| c == self.marker)
        })
    }

    /// The closing line for this fence.
    pub(crate) fn closer(self) -> String {
        self.marker.to_string().repeat(self.len)
    }
}

/// Walk fence state over one line: the state after it.
pub(crate) fn step_fence(open: Option<Fence>, line: &str) -> Option<Fence> {
    match open {
        Some(fence) if fence.closed_by(line) => None,
        Some(fence) => Some(fence),
        None => Fence::parse(line),
    }
}

/// A fenced block around `body`, its fence longer than any backtick run inside.
fn fenced(info: &str, body: &str) -> String {
    let longest = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}{info}\n{}\n{fence}", body.trim_end_matches('\n'))
}

/// A tool call's input as Markdown: the cell code or shell command fenced, other arguments as
/// JSON.
fn tool_input(args: &Value) -> Option<String> {
    if let Some(code) = args.get("code").and_then(Value::as_str) {
        return Some(fenced("python", code));
    }
    if let Some(command) = args.get("command").and_then(Value::as_str) {
        return Some(fenced("sh", command));
    }
    let empty = match args {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        _ => false,
    };
    if empty {
        return None;
    }
    serde_json::to_string_pretty(args)
        .ok()
        .map(|json| fenced("json", &json))
}

/// The titled Markdown parts of one chat entry; entries without searchable text give none.
fn entry_parts(entry: &ChatEntry) -> Vec<(String, String)> {
    match entry {
        ChatEntry::Status { text, .. } => vec![("Status".to_string(), text.clone())],
        ChatEntry::User { text } | ChatEntry::SlashCommand { text } => {
            vec![("You".to_string(), text.clone())]
        }
        ChatEntry::CompactionSummary { summary, .. } => {
            vec![("Compaction summary".to_string(), summary.clone())]
        }
        ChatEntry::Assistant(message) => {
            let mut parts: Vec<(String, String)> = Vec::new();
            for block in &message.blocks {
                let (title, text) = match block {
                    MessageBlock::Thinking(text) => ("Thinking", text),
                    MessageBlock::Text(text) => ("Assistant", text),
                };
                if text.trim().is_empty() {
                    continue;
                }
                match parts.last_mut() {
                    Some((last, body)) if last == title => {
                        body.push_str("\n\n");
                        body.push_str(text.trim());
                    }
                    _ => parts.push((title.to_string(), text.trim().to_string())),
                }
            }
            if let Some(error) = &message.error {
                parts.push(("Error".to_string(), error.clone()));
            }
            parts
        }
        ChatEntry::Tool(card) => {
            let mut body: Vec<String> = Vec::new();
            body.extend(tool_input(&card.args));
            if let Some(result) = &card.result {
                let output = result.text_output(false);
                if !output.trim().is_empty() {
                    body.push(fenced("", &output));
                }
            }
            vec![(format!("Tool {}", card.name), body.join("\n\n"))]
        }
        ChatEntry::BashExecution(card) => {
            let mut body = vec![fenced("sh", &format!("$ {}", card.command))];
            if !card.output.trim().is_empty() {
                body.push(fenced("", &card.output));
            }
            vec![("Bash".to_string(), body.join("\n\n"))]
        }
        ChatEntry::BriefMessage(row) => vec![("Message".to_string(), row.message.clone())],
        ChatEntry::AgentMessage(_)
        | ChatEntry::SkillInvocation(_)
        | ChatEntry::InjectedPrompt(_)
        | ChatEntry::Background(_)
        | ChatEntry::RefinementOutcome(_)
        | ChatEntry::CustomPanel(_)
        | ChatEntry::TurnDuration(_) => Vec::new(),
    }
}

impl Document {
    /// Build the document from the loaded chat entries.
    pub(crate) fn build(entries: &[ChatEntry]) -> Self {
        let mut doc = Self::default();
        for (index, entry) in entries.iter().enumerate() {
            for (title, body) in entry_parts(entry) {
                doc.push_section(index, &title, &body);
            }
        }
        doc
    }

    fn push_section(&mut self, entry: usize, title: &str, body: &str) {
        let section = self.sections.len();
        let line = |text: String, role: LineRole| DocLine {
            entry,
            section,
            text,
            role,
        };
        self.lines.push(line(title.to_string(), LineRole::Title));
        let start = self.lines.len();
        let mut fence: Option<Fence> = None;
        let body = body.trim_matches('\n');
        for text in body.split('\n') {
            let text = text.replace('\t', "    ").replace('\r', "");
            let after = step_fence(fence, &text);
            let role = if fence.is_some() || after.is_some() {
                LineRole::Code
            } else {
                LineRole::Prose
            };
            fence = after;
            self.lines.push(line(text, role));
        }
        let end = self.lines.len();
        self.lines.push(line(String::new(), LineRole::Gap));
        self.sections.push(Section {
            entry,
            body: start..end,
        });
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// The first body line of `entry`'s first section, else its title; `None` when the entry
    /// has no section.
    pub(crate) fn entry_line(&self, entry: usize) -> Option<usize> {
        self.sections
            .iter()
            .find(|section| section.entry >= entry)
            .map(|section| section.body.start)
    }
}

/// One wrapped display row: a slice of a document line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    /// The document line.
    pub(crate) line: usize,
    /// The row's first character's index in the line's text.
    pub(crate) start: usize,
    pub(crate) text: String,
}

/// Wrap every document line to `width` columns. Each row records where it starts in its line so
/// search ranges (character indices into the line) map onto rows.
pub(crate) fn layout_rows(doc: &Document, width: usize) -> Vec<Row> {
    let width = width.max(1);
    let mut rows = Vec::with_capacity(doc.lines.len());
    for (index, line) in doc.lines.iter().enumerate() {
        if line.text.is_empty() {
            rows.push(Row {
                line: index,
                start: 0,
                text: String::new(),
            });
            continue;
        }
        let chars: Vec<char> = line.text.chars().collect();
        let mut cursor = 0;
        for wrapped in crate::width::wrap_text(&line.text, width) {
            let text: String = wrapped.iter().map(|span| span.content.as_str()).collect();
            let needle: Vec<char> = text.chars().collect();
            let start = find_from(&chars, &needle, cursor).unwrap_or(cursor);
            cursor = start + needle.len();
            rows.push(Row {
                line: index,
                start,
                text,
            });
        }
    }
    rows
}

/// The first index at or after `from` where `needle` occurs in `haystack`.
fn find_from(haystack: &[char], needle: &[char], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(from.min(haystack.len()));
    }
    (from..=haystack.len().checked_sub(needle.len())?)
        .find(|&start| haystack[start..start + needle.len()] == *needle)
}
