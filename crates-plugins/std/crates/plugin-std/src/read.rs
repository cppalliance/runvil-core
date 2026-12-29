//! The `Read` tool: a window of a text file's lines, numbered.
//!
//! Read opens the path the call names through the call's [`Source`], so
//! the run's policy applies. It refuses a directory, a special
//! file, a whole file or PDF over 16 MiB, blocked extensions, and binary data.
//! A window whose raw content exceeds [`CHAR_CAP`] characters is refused
//! with a message naming the file's byte size and asking for `offset` and
//! `limit`. File text is returned as trusted output.

mod args;
mod pdf;
mod render;
mod scan;
mod window;

#[cfg(test)]
mod tests;

use runvil_plugin_sdk::{FileError, FileErrorKind, FileType, ToolError, ToolErrorKind, ToolOutput};
use serde_json::Value;

use crate::check::plural;
use crate::refusal::{is_a_directory, neither_file_nor_directory, refusal};
use crate::source::Source;
use crate::spec::Definition;
use crate::text::{MAX_FILE_BYTES, decode, sniff_binary};

use self::args::Request;
use self::window::Window;

/// The most raw characters of selected file content one read returns:
/// measured across the selected lines and their `\n` separators, before
/// line-number prefixes or omitted-line markers are added.
pub(crate) const CHAR_CAP: usize = 100_000;

/// Lowercase file extensions Read refuses by type before reading bytes:
/// executables, shared libraries, raw binary blobs, archives, media, and
/// compiled bytecode. Formats such as `.wasm`, `.ttf`, `.o`, `.lib`, and
/// `.rlib` are left to [`sniff_binary`].
const BLOCKED_BINARY_EXTENSIONS: &[&str] = &[
    "7z", "avi", "bin", "class", "dll", "dmg", "dylib", "exe", "flac", "gz", "iso", "jar", "mkv",
    "mov", "mp3", "mp4", "pyc", "rar", "so", "tar", "wav", "zip",
];

/// Runs one `Read` call whose arguments already passed the shared schema
/// check.
///
/// # Errors
/// Returns an invalid-arguments [`ToolError`] naming the parameter for a
/// bad argument, and a message error for any other failure, worded for a
/// model to read.
pub(crate) async fn call(
    source: &impl Source,
    definition: &Definition,
    args: &Value,
) -> Result<ToolOutput, ToolError> {
    let request = args::parse(definition, args)?;
    source
        .review(|| {
            let start = match request.offset {
                None | Some(0) => "1".to_owned(),
                Some(n) if n < 0 => format!("{} from the end", n.unsigned_abs()),
                Some(n) => n.to_string(),
            };
            runvil_plugin_sdk::PermissionRequest::new("files.read", request.path)
                .detail("Access", "May read the entire file to select output lines")
                .detail("First output line", start)
                .detail(
                    "Maximum lines",
                    request
                        .limit
                        .map_or_else(|| "All remaining".to_owned(), |n| n.to_string()),
                )
        })
        .await?;
    read_file(source, &definition.wire_name, &request, CHAR_CAP).await
}

/// Reads the file `request` names, in the window it asks for, refusing a
/// window whose raw character count exceeds `cap`. `tool` is the name the
/// model called the tool by.
async fn read_file(
    source: &impl Source,
    tool: &str,
    request: &Request<'_>,
    cap: usize,
) -> Result<ToolOutput, ToolError> {
    let path = request.path;
    let message = |text: String| ToolError::new(ToolErrorKind::Other, text);
    let failed = |error: FileError| read_refusal(tool, path, &error);

    let stat = source.stat(path).await.map_err(failed).map_err(message)?;
    check_read_type(path, stat.file_type).map_err(message)?;
    if let Some(ext) = blocked_binary_extension(path) {
        return Err(message(format!(
            "Error: Cannot read binary files of type {ext}"
        )));
    }
    if !pdf::is_pdf_path(path) && (request.offset.is_some() || request.limit.is_some()) {
        let size = (stat.file_type == FileType::File && stat.len > 0).then_some(stat.len);
        return scan::read(source, tool, request, cap, size)
            .await
            .map_err(message);
    }
    let bytes = source
        .read_prefix(path, MAX_FILE_BYTES + 1)
        .await
        .map_err(failed)
        .map_err(message)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_FILE_BYTES {
        return Err(message(format!(
            "Error: File is too large to read: {path} is over the limit of {MAX_FILE_BYTES} bytes."
        )));
    }
    if bytes.is_empty() {
        return Ok(ToolOutput::trusted("File is empty."));
    }
    if pdf::is_pdf_path(path) {
        let markdown = pdf::extract(path, &bytes).map_err(message)?;
        return render_text(path, &markdown, bytes.len(), &[], request, cap).map_err(message);
    }
    if sniff_binary(&bytes) {
        return Err(message(format!(
            "Error: File content is binary data, not text: {path}"
        )));
    }
    let decoded = decode(&bytes);
    let notes = render::notes(decoded.utf16, decoded.invalid);
    render_text(path, &decoded.text, bytes.len(), &notes, request, cap).map_err(message)
}

/// Splits `text` into lines, picks `request`'s window, enforces `cap`
/// against the raw character count, and renders the result.
fn render_text(
    _path: &str,
    text: &str,
    file_bytes: usize,
    notes: &[String],
    request: &Request<'_>,
    cap: usize,
) -> Result<ToolOutput, String> {
    let lines = split_read_lines(text);
    if lines.is_empty() {
        return Ok(ToolOutput::trusted("File is empty."));
    }
    let Some(window) = window::window(lines.len(), request.offset, request.limit) else {
        return Err(format!(
            "Error: Offset {} is beyond file length ({})",
            request.offset.unwrap_or_default(),
            plural(lines.len(), "line")
        ));
    };
    if raw_window_chars(&lines, &window) > cap {
        return Ok(oversized(cap, file_bytes as u64));
    }
    Ok(ToolOutput::trusted(render::render(&lines, &window, notes)))
}

/// The size message is a successful tool result for both read paths.
fn oversized(cap: usize, file_bytes: u64) -> ToolOutput {
    let advice = if file_bytes > MAX_FILE_BYTES {
        "Use offset and limit to select fewer lines. A single line must fit the character limit."
    } else {
        "Please use offset and limit parameters to read specific portions of the file, \
         or use the 'grep' tool to search for specific content."
    };
    ToolOutput::trusted(format!(
        "Requested content exceeds maximum allowed characters ({cap} characters). \
         The file is {file_bytes} bytes.\n{advice}"
    ))
}

/// Splits `text` into lines on `\n`, keeping a trailing empty line when
/// `text` ends with `\n`, and stripping one trailing `\r` from each line.
/// An empty string has no lines.
fn split_read_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

/// The number of raw characters in `window` over `lines`, counting each
/// line's Unicode scalar values and the `\n` separators between them.
fn raw_window_chars(lines: &[&str], window: &Window) -> usize {
    let slice = lines
        .get((window.first - 1)..window.last)
        .unwrap_or_default();
    let content: usize = slice.iter().map(|line| line.chars().count()).sum();
    content + slice.len().saturating_sub(1)
}

/// The lowercased extension of `path` when it is in
/// [`BLOCKED_BINARY_EXTENSIONS`], or `None` otherwise.
fn blocked_binary_extension(path: &str) -> Option<String> {
    let file_name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let (stem, ext) = file_name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        return None;
    }
    let lower = ext.to_ascii_lowercase();
    BLOCKED_BINARY_EXTENSIONS
        .binary_search(&lower.as_str())
        .ok()
        .map(|_| lower)
}

/// The Read-specific sentence for `error`: Cursor's exact text for
/// missing files and directories, the Host's policy text verbatim for
/// denials, and [`refusal`] for everything else.
fn read_refusal(tool: &str, path: &str, error: &FileError) -> String {
    match error.kind() {
        FileErrorKind::NotFound => "Error: File not found".to_owned(),
        FileErrorKind::IsADirectory => format!("Error: {}", is_a_directory(path)),
        FileErrorKind::Denied => error.text().to_owned(),
        _ => refusal(tool, path, error),
    }
}

/// Decides from the kind of node at `path` whether Read reads its bytes.
fn check_read_type(path: &str, file_type: FileType) -> Result<(), String> {
    match file_type {
        FileType::File | FileType::Symlink => Ok(()),
        FileType::Directory => Err(format!("Error: {}", is_a_directory(path))),
        // A pipe, a socket, or a device, and any kind added later: none
        // of them holds text, and a read of one can block for good.
        _ => Err(format!("Error: {}", neither_file_nor_directory(path))),
    }
}

/// The bytes of the file at `path`, for `StrReplace`, which edits what
/// `Read` shows. `tool` is the name the model called the tool by.
///
/// The stat comes first, so a directory and a special file are refused
/// and never opened. The read stops one byte past the ceiling, so a file
/// over it is refused and never held whole.
///
/// # Errors
/// Returns the sentence a model reads when the path is missing, names a
/// directory or a special file, holds more than [`MAX_FILE_BYTES`] bytes,
/// or cannot be read.
pub(crate) async fn load(source: &impl Source, tool: &str, path: &str) -> Result<Vec<u8>, String> {
    let failed = |error: FileError| refusal(tool, path, &error);
    let stat = source.stat(path).await.map_err(failed)?;
    check_type(path, stat.file_type)?;
    let bytes = source
        .read_prefix(path, MAX_FILE_BYTES + 1)
        .await
        .map_err(failed)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_FILE_BYTES {
        return Err(format!(
            "File is too large to read: {path} is over the limit of {MAX_FILE_BYTES} bytes."
        ));
    }
    Ok(bytes)
}

/// Decides from the kind of node at `path` whether its bytes are read: a
/// file or a link is read, and anything else gets the sentence that says
/// why not.
fn check_type(path: &str, file_type: FileType) -> Result<(), String> {
    match file_type {
        FileType::File | FileType::Symlink => Ok(()),
        FileType::Directory => Err(is_a_directory(path)),
        // A pipe, a socket, or a device, and any kind added later: none
        // of them holds text, and a read of one can block for good.
        _ => Err(neither_file_nor_directory(path)),
    }
}
