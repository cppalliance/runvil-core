//! Reading and writing Server-Sent Events streams:
//! bounded raw event framing ([`SseSplitter`]) and UTF-8-safe structured event
//! reading ([`SseReader`]).
//!
//! Both framers recognize `\n`, `\r\n`, and standalone `\r` line endings (so an
//! event ends at `\n\n`, `\r\n\r\n`, `\r\r`, or any mixed pair of consecutive
//! line breaks) and enforce a maximum buffered event size
//! ([`DEFAULT_MAX_EVENT_BYTES`]) so an unterminated or oversized upstream event
//! cannot grow memory without bound.

use runvil_types::{Error, ErrorCode, ErrorFact, with_fact};

/// Builds a universal [`Error`] for an SSE event exceeding `limit` bytes.
fn event_too_large(limit: usize) -> Error {
    let error = Error::specific(
        ErrorCode::MalformedResponse,
        format!("event stream frame exceeded the {limit}-byte limit"),
    );
    with_fact(error, ErrorFact::Limit, limit)
}

/// Default maximum buffered bytes for a single SSE event (16 MiB, matching the
/// non-streaming whole-reply cap in decision 462).
pub(crate) const DEFAULT_MAX_EVENT_BYTES: usize = 16 * 1024 * 1024;

/// The end marker: `data: [DONE]` and a blank line.
#[cfg(test)]
pub(crate) const DONE: &str = "data: [DONE]\n\n";

/// Maximum slice processed in one buffering step before checking caps.
const CHUNK_STEP: usize = 64 * 1024;

/// Splits a raw byte stream into whole SSE events (each ending with its blank
/// line), preserving every byte verbatim for pass-through relays (`concat` of
/// emitted frames + `take()` always equals the input byte stream).
#[derive(Debug)]
pub struct SseSplitter {
    pending: Vec<u8>,
    max_event_bytes: usize,
}

impl Default for SseSplitter {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            max_event_bytes: DEFAULT_MAX_EVENT_BYTES,
        }
    }
}

impl SseSplitter {
    /// Creates a new [`SseSplitter`] with the default 16 MiB per-event cap.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Overrides the maximum byte count allowed for a single SSE event before
    /// [`SseSplitter::push`] returns an [`Error`] with
    /// [`ErrorCode::MalformedResponse`].
    #[must_use]
    pub fn with_max_event_bytes(mut self, max_event_bytes: usize) -> Self {
        self.max_event_bytes = max_event_bytes;
        self
    }

    /// Appends `bytes` and returns every SSE event now unambiguously terminated
    /// by a blank line, each with its original trailing blank-line bytes intact.
    ///
    /// When `pending` ends with a bare `\r` (`...\r\n\r` or `...\r\r`), it holds
    /// the frame until the next byte arrives (or [`SseSplitter::take`] is called
    /// at EOF) so a split `\r\n\r\n` boundary is never truncated into `\r\n\r`
    /// or stripped of its final `\n`.
    ///
    /// # Errors
    /// Returns [`Error`] with [`ErrorCode::MalformedResponse`] (clearing the
    /// buffer) if any completed or in-progress event exceeds `max_event_bytes`.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let mut events = Vec::new();
        let step = self.max_event_bytes.clamp(1, CHUNK_STEP);
        for piece in bytes.chunks(step) {
            self.pending.extend_from_slice(piece);
            while let Some(end) = next_boundary(&self.pending, false) {
                if end > self.max_event_bytes {
                    let limit = self.max_event_bytes;
                    let _ = std::mem::take(&mut self.pending);
                    return Err(event_too_large(limit));
                }
                events.push(self.pending.drain(..end).collect());
            }
            if self.pending.len() > self.max_event_bytes {
                let limit = self.max_event_bytes;
                let _ = std::mem::take(&mut self.pending);
                return Err(event_too_large(limit));
            }
        }
        Ok(events)
    }

    /// Whether nothing is currently buffered between events.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Takes any remaining buffered bytes at stream end.
    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

/// Length of the line break starting at `bytes[at]`, if `bytes[at]` starts one.
fn line_break_at(bytes: &[u8], at: usize) -> Option<usize> {
    match bytes.get(at)? {
        b'\r' if bytes.get(at + 1) == Some(&b'\n') => Some(2),
        b'\r' | b'\n' => Some(1),
        _ => None,
    }
}

/// Finds the end index of the first SSE blank line (two consecutive line
/// breaks) in `bytes`. When `!at_eof` and the second line break is a bare `\r`
/// at the very end of `bytes`, waits for the next chunk so `\r\n\r\n` split
/// between its final `\r` and `\n` stays intact in a single frame.
fn next_boundary(bytes: &[u8], at_eof: bool) -> Option<usize> {
    let mut index = 0;
    while index < bytes.len() {
        if let Some(first) = line_break_at(bytes, index) {
            if let Some(second) = line_break_at(bytes, index + first) {
                let end = index + first + second;
                if !at_eof && end == bytes.len() && bytes.last() == Some(&b'\r') {
                    return None;
                }
                return Some(end);
            }
            index += first;
        } else {
            index += 1;
        }
    }
    None
}

fn strip_trailing_line_break(bytes: &[u8]) -> Option<&[u8]> {
    bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"))
        .or_else(|| bytes.strip_suffix(b"\r"))
}

/// Whether `bytes` ends with an SSE blank-line boundary (at least two
/// consecutive trailing line breaks across `\r\n`, `\n`, and `\r`, including
/// frames with extra trailing blank lines).
#[must_use]
pub fn ends_event(bytes: &[u8]) -> bool {
    strip_trailing_line_break(bytes)
        .and_then(strip_trailing_line_break)
        .is_some()
}

/// Splits `text` into SSE line bodies across `\r\n`, `\n`, and standalone `\r`.
#[must_use]
pub fn lines(mut text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    while !text.is_empty() {
        let Some(at) = text.find(['\r', '\n']) else {
            out.push(text);
            break;
        };
        out.push(&text[..at]);
        let skip = if text.as_bytes().get(at) == Some(&b'\r')
            && text.as_bytes().get(at + 1) == Some(&b'\n')
        {
            2
        } else {
            1
        };
        text = &text[at + skip..];
    }
    out
}

/// Splits `text` into `(body, ending)` pairs across `\r\n`, `\n`, and
/// standalone `\r`, preserving the exact line-break sequence of each line.
#[must_use]
pub fn lines_inclusive(mut text: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    while !text.is_empty() {
        let Some(at) = text.find(['\r', '\n']) else {
            out.push((text, ""));
            break;
        };
        let skip = if text.as_bytes().get(at) == Some(&b'\r')
            && text.as_bytes().get(at + 1) == Some(&b'\n')
        {
            2
        } else {
            1
        };
        out.push((&text[..at], &text[at..at + skip]));
        text = &text[at + skip..];
    }
    out
}

/// The data of `event`: its `data:` lines' values joined by `\n`, or `None`
/// when it has no `data:` line.
#[must_use]
pub fn data(event: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(event);
    let found: Vec<&str> = lines(&text)
        .into_iter()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|value| value.strip_prefix(' ').unwrap_or(value))
        .collect();
    (!found.is_empty()).then(|| found.join("\n"))
}

/// One structured event read from a provider's SSE stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SseEvent {
    /// Its `event:` name, if non-empty.
    pub(crate) name: Option<String>,
    /// Its `data:` lines joined with `\n`, if any.
    pub(crate) data: Option<String>,
}

/// Reads an SSE byte stream into structured [`SseEvent`] values, carrying
/// incomplete trailing UTF-8 codepoint bytes across chunk boundaries
/// and enforcing a maximum buffered event size.
#[derive(Debug)]
pub(crate) struct SseReader {
    /// The last bytes of a UTF-8 character not yet whole.
    held: Vec<u8>,
    /// The line read so far.
    line: String,
    /// Whether the last character was `\r`, so a `\n` next ends the same line.
    after_cr: bool,
    /// The event read so far.
    event: SseEvent,
    /// Maximum buffered bytes permitted in one unfinished event.
    max_event_bytes: usize,
}

impl Default for SseReader {
    fn default() -> Self {
        Self {
            held: Vec::new(),
            line: String::new(),
            after_cr: false,
            event: SseEvent::default(),
            max_event_bytes: DEFAULT_MAX_EVENT_BYTES,
        }
    }
}

impl SseReader {
    /// Creates a new [`SseReader`] with the default 16 MiB per-event cap.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Overrides the maximum buffered byte count allowed for one unfinished
    /// event before [`SseReader::push`] returns an [`Error`] with
    /// [`ErrorCode::MalformedResponse`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_max_event_bytes(mut self, max_event_bytes: usize) -> Self {
        self.max_event_bytes = max_event_bytes;
        self
    }

    /// Appends `bytes` and returns all structured [`SseEvent`] values now whole.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, Error> {
        let mut events = Vec::new();
        let step = self.max_event_bytes.clamp(1, CHUNK_STEP);
        for piece in bytes.chunks(step) {
            self.held.extend_from_slice(piece);
            let text = decode(&mut self.held);
            for character in text.chars() {
                let after_cr = std::mem::replace(&mut self.after_cr, character == '\r');
                match character {
                    '\n' if after_cr => {}
                    '\r' | '\n' => events.extend(self.line_end()),
                    other => {
                        self.line.push(other);
                        if self.decoded_bytes() > self.max_event_bytes {
                            let limit = self.max_event_bytes;
                            self.reset();
                            return Err(event_too_large(limit));
                        }
                    }
                }
            }
            // The partial character follows every decoded line break in this
            // piece. Only the last unfinished event owns those bytes.
            if self.decoded_bytes() + self.held.len() > self.max_event_bytes {
                let limit = self.max_event_bytes;
                self.reset();
                return Err(event_too_large(limit));
            }
        }
        Ok(events)
    }

    /// Flushes any trailing incomplete UTF-8 bytes (as `U+FFFD`) and any final
    /// unterminated event at stream end.
    pub(crate) fn finish(&mut self) -> Result<Vec<SseEvent>, Error> {
        let mut events = Vec::new();
        if !self.held.is_empty() {
            let rest = String::from_utf8_lossy(&std::mem::take(&mut self.held)).into_owned();
            events.extend(self.push(rest.as_bytes())?);
        }
        if !self.line.is_empty() {
            events.extend(self.line_end());
        }
        events.extend(self.line_end());
        self.after_cr = false;
        Ok(events)
    }

    fn decoded_bytes(&self) -> usize {
        self.line.len()
            + self.event.name.as_ref().map_or(0, String::len)
            + self.event.data.as_ref().map_or(0, String::len)
    }

    fn reset(&mut self) {
        let _ = std::mem::take(&mut self.held);
        let _ = std::mem::take(&mut self.line);
        self.after_cr = false;
        self.event = SseEvent::default();
    }

    /// The current line is whole: the event it ends, if any.
    fn line_end(&mut self) -> Option<SseEvent> {
        let line = std::mem::take(&mut self.line);
        if line.is_empty() {
            let event = std::mem::take(&mut self.event);
            return (event.name.is_some() || event.data.is_some()).then_some(event);
        }
        let (field, value) = line.split_once(':')?;
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => {
                let name = value.trim();
                self.event.name = (!name.is_empty()).then(|| name.to_owned());
            }
            "data" => match &mut self.event.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => self.event.data = Some(value.to_owned()),
            },
            _ => {}
        }
        None
    }
}

/// The text of `bytes`, bad bytes as `U+FFFD`; the last bytes of a character
/// not yet whole stay in `bytes`.
fn decode(bytes: &mut Vec<u8>) -> String {
    let mut text = String::new();
    let mut rest: &[u8] = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(whole) => {
                text.push_str(whole);
                rest = &[];
                break;
            }
            Err(error) => {
                let (good, after) = rest.split_at(error.valid_up_to());
                text.push_str(&String::from_utf8_lossy(good));
                if let Some(bad) = error.error_len() {
                    text.push(char::REPLACEMENT_CHARACTER);
                    rest = after.get(bad..).unwrap_or_default();
                } else {
                    rest = after;
                    break;
                }
            }
        }
    }
    let kept = rest.len();
    bytes.drain(..bytes.len() - kept);
    text
}

/// `json` written out as an event: `data: <json>` and a blank line.
#[cfg(test)]
pub(crate) fn written(json: &serde_json::Value) -> String {
    format!("data: {json}\n\n")
}

#[cfg(test)]
#[path = "sse-tests.rs"]
mod tests;
