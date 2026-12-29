//! PDF-to-Markdown conversion through Read: valid multi-page documents,
//! offset/limit paging, the character cap, empty PDFs, scanned PDFs, and
//! corrupt PDF bytes.

use std::fmt::Write as _;

use serde_json::json;

use super::{failure_of, read, read_capped, seeded, text_of};

/// Builds a minimal valid PDF 1.4 document with one page per entry in
/// `pages`, each page drawing its lines with Helvetica at 12pt.
fn minimal_pdf(pages: &[&[&str]]) -> Vec<u8> {
    let mut objects: Vec<String> = Vec::new();
    // Object 1: Catalog
    objects.push("<< /Type /Catalog /Pages 2 0 R >>".to_owned());
    // Object 2: Pages (kids start at object 4, 2 objects per page)
    let kids: Vec<String> = (0..pages.len())
        .map(|index| format!("{} 0 R", 4 + index * 2))
        .collect();
    objects.push(format!(
        "<< /Type /Pages /Kids [{}] /Count {} >>",
        kids.join(" "),
        pages.len()
    ));
    // Object 3: Font
    objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned());

    for (index, lines) in pages.iter().enumerate() {
        let content_id = 5 + index * 2;
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Resources << /Font << /F1 3 0 R >> >> /Contents {content_id} 0 R >>"
        ));
        let mut stream = String::new();
        for (line_index, line) in lines.iter().enumerate() {
            let y = 720usize.saturating_sub(line_index * 16);
            let escaped = line
                .replace('\\', "\\\\")
                .replace('(', "\\(")
                .replace(')', "\\)");
            let _ = writeln!(stream, "BT /F1 12 Tf 72 {y} Td ({escaped}) Tj ET");
        }
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}endstream",
            stream.len()
        ));
    }

    let mut out = Vec::from(&b"%PDF-1.4\n"[..]);
    let mut offsets = Vec::with_capacity(objects.len());
    for (index, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        let obj = format!("{} 0 obj\n{body}\nendobj\n", index + 1);
        out.extend_from_slice(obj.as_bytes());
    }
    let xref_offset = out.len();
    let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for offset in offsets {
        let _ = writeln!(xref, "{offset:010} 00000 n ");
    }
    let _ = write!(
        xref,
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
        objects.len() + 1
    );
    out.extend_from_slice(xref.as_bytes());
    out
}

#[test]
fn a_pdf_is_converted_to_markdown_and_supports_offset_and_limit() {
    let bytes = minimal_pdf(&[
        &["First page line one", "First page line two"],
        &["Second page line one"],
    ]);
    let files = seeded("/report.PDF", &bytes);
    let full = text_of(read(&files, &json!({ "path": "/report.PDF" })));
    assert!(full.contains("First page line one"), "{full}");
    assert!(full.contains("Second page line one"), "{full}");

    let slice = text_of(read(
        &files,
        &json!({ "path": "/report.PDF", "offset": 1, "limit": 1 }),
    ));
    assert!(slice.contains("First page line one"), "{slice}");
    assert!(slice.contains("not shown ..."), "{slice}");
}

#[test]
fn an_oversized_pdf_window_is_refused_with_the_pdf_byte_size() {
    let bytes = minimal_pdf(&[&["Hello world from a PDF document"]]);
    let files = seeded("/doc.pdf", &bytes);
    let text = text_of(read_capped(&files, "/doc.pdf", None, None, 10));
    assert_eq!(
        text,
        format!(
            "Requested content exceeds maximum allowed characters (10 characters). \
             The file is {} bytes.\n\
             Please use offset and limit parameters to read specific portions of the file, \
             or use the 'grep' tool to search for specific content.",
            bytes.len()
        )
    );
}

#[test]
fn a_zero_byte_pdf_answers_file_is_empty() {
    let files = seeded("/empty.pdf", b"");
    assert_eq!(
        text_of(read(&files, &json!({ "path": "/empty.pdf" }))),
        "File is empty."
    );
}

#[test]
fn a_pdf_with_no_text_layer_fails_with_a_clear_error() {
    let bytes = minimal_pdf(&[&[]]);
    let files = seeded("/scanned.pdf", &bytes);
    assert_eq!(
        failure_of(read(&files, &json!({ "path": "/scanned.pdf" }))),
        "Error: PDF contains no extractable text (it may be scanned or image-only): /scanned.pdf"
    );
}

#[test]
fn a_corrupt_pdf_fails_with_a_parse_error() {
    let files = seeded("/broken.pdf", b"not a real pdf at all");
    let message = failure_of(read(&files, &json!({ "path": "/broken.pdf" })));
    assert!(
        message.starts_with("Error: Failed to read PDF /broken.pdf: "),
        "{message}"
    );
}
