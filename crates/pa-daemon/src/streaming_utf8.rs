//! Streaming UTF-8 decoding for the `!` command runner's pipe reads, so a
//! character split across two reads decodes whole (TS `TextDecoder`
//! `{ stream: true }`).

/// Streaming UTF-8 decoder matching `TextDecoder` `{ stream: true }`: an
/// incomplete trailing sequence is buffered for the next chunk, and invalid
/// bytes become one U+FFFD per maximal subpart (the `String::from_utf8_lossy`
/// rule), so an overlong, surrogate or out-of-range sequence such as
/// `ED A0 80` yields one U+FFFD per byte. One decoder per byte stream: feed each
/// read to [`Self::decode_chunk`], then [`Self::flush`] once at end of stream.
#[derive(Default)]
pub(crate) struct StreamingUtf8 {
    buffer: Vec<u8>,
}

impl StreamingUtf8 {
    /// Decode the complete characters buffered so far plus `data`; a trailing
    /// incomplete sequence waits for the next chunk.
    pub(crate) fn decode_chunk(&mut self, data: &[u8]) -> String {
        self.buffer.extend_from_slice(data);
        let (text, consumed) = decode_lossy_prefix(&self.buffer);
        self.buffer.drain(..consumed);
        text
    }

    /// End of stream: decode whatever is left, a truncated trailing sequence
    /// as one U+FFFD.
    pub(crate) fn flush(&mut self) -> String {
        let buffer = std::mem::take(&mut self.buffer);
        let (mut text, consumed) = decode_lossy_prefix(&buffer);
        if consumed < buffer.len() {
            text.push('\u{FFFD}');
        }
        text
    }
}

/// Lossily decode `bytes` up to a trailing incomplete sequence, returning the
/// text and how many bytes it consumed; the unconsumed tail is a valid prefix
/// of a character that more bytes may complete.
fn decode_lossy_prefix(bytes: &[u8]) -> (String, usize) {
    let mut text = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                text.push_str(valid);
                return (text, bytes.len());
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                // `valid_up_to` marks the longest valid prefix, so this never fails.
                text.push_str(std::str::from_utf8(valid).unwrap_or_default());
                match error.error_len() {
                    Some(invalid) => {
                        text.push('\u{FFFD}');
                        rest = &after[invalid..];
                    }
                    None => return (text, bytes.len() - after.len()),
                }
            }
        }
    }
}
