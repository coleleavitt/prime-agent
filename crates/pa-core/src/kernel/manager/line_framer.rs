//! Newline framing for the kernel's stdout protocol: bounded, and linear in the bytes read.

use std::ops::ControlFlow;

/// What one [`ProtocolLineFramer::push`] settled into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PushOutcome {
    /// Every complete line was handed out; any newline-free tail stays buffered.
    Continue,
    /// The buffered line passed the ceiling: the buffer was dropped, the stream is poisoned.
    Oversized,
    /// The line handler asked to stop reading.
    Stop,
}

/// Splits the protocol byte stream into lines. Only the newline-free tail of earlier reads is kept,
/// so each pushed byte is scanned once however long a line grows.
#[derive(Debug)]
pub(super) struct ProtocolLineFramer {
    buffered: Vec<u8>,
    max_line_bytes: usize,
}

impl ProtocolLineFramer {
    pub(super) fn new(max_line_bytes: usize) -> Self {
        Self {
            buffered: Vec::new(),
            max_line_bytes,
        }
    }

    /// Append one read and hand every complete line (without its `\n`) to `on_line`.
    pub(super) fn push(
        &mut self,
        bytes: &[u8],
        mut on_line: impl FnMut(&[u8]) -> ControlFlow<()>,
    ) -> PushOutcome {
        // `buffered` holds no newline, so only the new bytes can.
        let mut scan_from = self.buffered.len();
        self.buffered.extend_from_slice(bytes);
        if self.buffered.len() > self.max_line_bytes {
            self.buffered.clear();
            return PushOutcome::Oversized;
        }
        // Consume by offset and drain the prefix once per read: per-line drains would shift the
        // tail each iteration (quadratic copying).
        let mut consumed = 0;
        while let Some(relative) = self.buffered[scan_from..]
            .iter()
            .position(|&byte| byte == b'\n')
        {
            let end = scan_from + relative;
            let line = &self.buffered[consumed..end];
            consumed = end + 1;
            scan_from = consumed;
            if on_line(line).is_break() {
                return PushOutcome::Stop;
            }
        }
        self.buffered.drain(..consumed);
        PushOutcome::Continue
    }
}
