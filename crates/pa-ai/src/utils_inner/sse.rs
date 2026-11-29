//! Server-sent event decoding shared by streaming providers.
//!
//! Mirrors the TS SSE decoder: \n, \r\n and \r line breaks, comment lines, `event:`/`data:` fields
//! and multi-line data, blank-line/EOF flush.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSentEvent {
    pub event: Option<String>,
    pub data: String,
    pub raw: Vec<String>,
}

#[derive(Debug, Default)]
struct DecoderState {
    event: Option<String>,
    data: Vec<String>,
    raw: Vec<String>,
}

impl DecoderState {
    fn flush(&mut self) -> Option<ServerSentEvent> {
        if self.event.is_none() && self.data.is_empty() {
            return None;
        }
        let event = ServerSentEvent {
            event: self.event.take(),
            data: std::mem::take(&mut self.data).join("\n"),
            raw: std::mem::take(&mut self.raw),
        };
        Some(event)
    }

    fn decode_line(&mut self, line: &str) -> Option<ServerSentEvent> {
        if line.is_empty() {
            return self.flush();
        }
        self.raw.push(line.to_string());
        if line.starts_with(':') {
            return None;
        }
        let (field_name, value) = match line.find(':') {
            Some(index) => {
                let name = &line[..index];
                let mut value = &line[index + 1..];
                if let Some(stripped) = value.strip_prefix(' ') {
                    value = stripped;
                }
                (name, value)
            }
            None => (line, ""),
        };
        if field_name == "event" {
            self.event = Some(value.to_string());
        } else if field_name == "data" {
            self.data.push(value.to_string());
        }
        None
    }
}

/// Incremental SSE decoder over text chunks.
#[derive(Debug, Default)]
pub struct SseDecoder {
    state: DecoderState,
    buffer: String,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of decoded text; returns complete events in order.
    pub fn push_text(&mut self, text: &str) -> Vec<ServerSentEvent> {
        // A trailing `\r` may be the first half of a `\r\n` split across chunks: it
        // is rescanned with the next chunk instead of ending its line now (which
        // would turn the following `\n` into a blank line and flush the event
        // early).
        let mut index = self.buffer.len() - usize::from(self.buffer.ends_with('\r'));
        self.buffer.push_str(text);
        let mut events = Vec::new();
        let mut line_start = 0;
        let bytes = self.buffer.as_bytes();
        while index < bytes.len() {
            let break_len = match bytes[index] {
                b'\r' => match bytes.get(index + 1) {
                    Some(b'\n') => 2,
                    Some(_) => 1,
                    None => break,
                },
                b'\n' => 1,
                _ => {
                    index += 1;
                    continue;
                }
            };
            if let Some(event) = self.state.decode_line(&self.buffer[line_start..index]) {
                events.push(event);
            }
            index += break_len;
            line_start = index;
        }
        self.buffer.drain(..line_start);
        events
    }

    /// Signal end of stream; flushes the final line and trailing event.
    pub fn finish(&mut self) -> Vec<ServerSentEvent> {
        let mut events = Vec::new();
        // Remaining buffer without a line break is the last line.
        if !self.buffer.is_empty() {
            let mut line = std::mem::take(&mut self.buffer);
            // A held trailing `\r` is the line's break.
            if line.ends_with('\r') {
                line.pop();
            }
            if let Some(event) = self.state.decode_line(&line) {
                events.push(event);
            }
        }
        if let Some(event) = self.state.flush() {
            events.push(event);
        }
        events
    }
}
