//! PDF-to-Markdown conversion for the `Read` tool.
//!
//! Uses `pdfmd` (pure Rust, zero dependencies, single-threaded) so a PDF
//! file is converted in memory without spawning a global thread pool inside
//! the Plugin dynamic library.

use pdfmd::{ConvertOptions, convert_pdf_to_markdown};

/// Whether `path` names a PDF file by its extension (case-insensitive).
pub(super) fn is_pdf_path(path: &str) -> bool {
    let file_name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let Some((stem, ext)) = file_name.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty() && ext.eq_ignore_ascii_case("pdf")
}

/// Converts the PDF `bytes` at `path` into Markdown text.
///
/// # Errors
/// Returns a model-readable error sentence when the PDF fails to parse, is
/// encrypted, or yields no extractable text (such as a scanned document).
pub(super) fn extract(path: &str, bytes: &[u8]) -> Result<String, String> {
    let result = convert_pdf_to_markdown(bytes, &ConvertOptions::default())
        .map_err(|error| format!("Error: Failed to read PDF {path}: {error}"))?;
    if result.markdown.trim().is_empty() {
        return Err(format!(
            "Error: PDF contains no extractable text (it may be scanned or image-only): {path}"
        ));
    }
    Ok(result.markdown)
}
