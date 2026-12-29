//! Read explicit text ranges in blocks. The omitted-line counts need
//! the whole file, but only the selected text needs to stay in memory.

use runvil_plugin_sdk::ToolOutput;

use super::{Request, Source, Window, oversized, read_refusal, render, window};
use crate::check::plural;
use crate::text::{self, Decoded};

/// A single Host read, independent of the file and line lengths.
const BLOCK: u64 = 1 << 20;

/// File-wide counters and the bounded text of the requested lines.
#[derive(Default)]
struct Scan {
    bytes: u64,
    total: usize,
    invalid: usize,
    utf16: Option<&'static str>,
    selected: String,
    too_long: bool,
}

/// Negative offsets need a count before their first line is known.
pub(super) async fn read(
    source: &impl Source,
    tool: &str,
    request: &Request<'_>,
    cap: usize,
    size: Option<u64>,
) -> Result<ToolOutput, String> {
    let path = request.path;
    let mut total = usize::MAX;
    if request.offset.is_some_and(|n| n < 0) && size.is_none_or(|len| len >= BLOCK) {
        total = scan(source, tool, request, None, cap, size).await?.total;
    }
    let wanted = window::window(total.max(1), request.offset, request.limit);
    let result = scan(source, tool, request, wanted, cap, size).await?;
    if result.total == 0 {
        return Ok(ToolOutput::trusted("File is empty."));
    }
    let Some(actual) = window::window(result.total, request.offset, request.limit) else {
        return Err(format!(
            "Error: Offset {} is beyond file length ({})",
            request.offset.unwrap_or_default(),
            plural(result.total, "line")
        ));
    };
    if total != usize::MAX && total != result.total {
        return Err(format!(
            "Error: File changed while reading {path}. Retry the read."
        ));
    }
    let lines: Vec<_> = result
        .selected
        .split('\n')
        .map(|s| s.strip_suffix('\r').unwrap_or(s))
        .collect();
    let count = lines.iter().map(|s| s.chars().count()).sum::<usize>() + lines.len() - 1;
    if result.too_long || count > cap {
        return Ok(oversized(cap, result.bytes));
    }
    let notes = render::notes(result.utf16, result.invalid);
    Ok(ToolOutput::trusted(render::selection(
        &lines,
        &actual,
        result.total,
        &notes,
    )))
}

/// Read to EOF. Refuse a changed size instead of returning a truncated line.
async fn scan(
    source: &impl Source,
    tool: &str,
    request: &Request<'_>,
    mut wanted: Option<Window>,
    cap: usize,
    size: Option<u64>,
) -> Result<Scan, String> {
    let path = request.path;
    let mut result = Scan::default();
    loop {
        let start = result.bytes;
        let bytes = source
            .read_range(path, start, BLOCK)
            .await
            .map_err(|error| read_refusal(tool, path, &error))?;
        if start == 0 && text::sniff_binary(&bytes) {
            return Err(format!(
                "Error: File content is binary data, not text: {path}"
            ));
        }
        let end = start + bytes.len() as u64;
        let eof = (bytes.len() as u64) < BLOCK;
        if size.is_some_and(|len| end > len || (eof && end != len)) {
            return Err(format!(
                "Error: File changed while reading {path}. Retry the read."
            ));
        }
        let used = if eof {
            bytes.len()
        } else {
            boundary(&bytes, result.utf16, start == 0)
        };
        let block = bytes.get(..used).unwrap_or_default();
        let decoded = if start == 0 {
            text::decode(block)
        } else {
            match result.utf16 {
                Some("UTF-16LE") => text::utf16(block, "UTF-16LE", u16::from_le_bytes),
                Some(_) => text::utf16(block, "UTF-16BE", u16::from_be_bytes),
                None => text::utf8(block),
            }
        };
        if start == 0 && eof && wanted.is_some() {
            let total = decoded.text.matches('\n').count() + 1;
            wanted = window::window(total, request.offset, request.limit);
        }
        result.push(&decoded, wanted, cap);
        result.bytes += used as u64;
        if eof {
            return Ok(result);
        }
    }
}

impl Scan {
    /// A scalar takes up to four bytes, a separator at most two (CRLF).
    /// Allow a final CR until the end of its line is known.
    fn push(&mut self, decoded: &Decoded, wanted: Option<Window>, cap: usize) {
        self.invalid += decoded.invalid;
        self.utf16 = decoded.utf16;
        if !decoded.text.is_empty() {
            self.total = self.total.max(1);
        }
        for part in decoded.text.split_inclusive('\n') {
            let newline = part.ends_with('\n');
            if let Some(w) = wanted
                && (w.first..=w.last).contains(&self.total)
                && !self.too_long
            {
                let piece = if self.total == w.last {
                    part.strip_suffix('\n').unwrap_or(part)
                } else {
                    part
                };
                if self.selected.len() + piece.len() > cap.saturating_mul(4).saturating_add(1) {
                    self.too_long = true;
                } else {
                    self.selected.push_str(piece);
                }
            }
            self.total += usize::from(newline);
        }
    }
}

/// Leave a partial UTF-8 scalar or high surrogate for the next read.
fn boundary(bytes: &[u8], utf16: Option<&str>, first: bool) -> usize {
    let le = if first {
        bytes.starts_with(&[0xff, 0xfe])
    } else {
        utf16 == Some("UTF-16LE")
    };
    if le || utf16.is_some() || (first && bytes.starts_with(&[0xfe, 0xff])) {
        if let Some(pair) = bytes.last_chunk::<2>() {
            let unit = if le {
                u16::from_le_bytes(*pair)
            } else {
                u16::from_be_bytes(*pair)
            };
            if (0xd800..=0xdbff).contains(&unit) {
                return bytes.len() - 2;
            }
        }
    } else {
        for n in 1..=3 {
            let tail = bytes
                .get(bytes.len().saturating_sub(n)..)
                .unwrap_or_default();
            if tail.first().is_some_and(|b| b & 0xc0 != 0x80) {
                if str::from_utf8(tail).is_err_and(|e| e.error_len().is_none()) {
                    return bytes.len() - n;
                }
                break;
            }
        }
    }
    bytes.len()
}
