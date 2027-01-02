use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    summary: Value,
    #[serde(default = "empty_list")]
    keywords: Value,
}

fn empty_list() -> Value {
    Value::Array(Vec::new())
}

/// A page after removing its discovery metadata.
#[derive(Debug, Clone)]
pub(crate) struct Parsed {
    /// One line for a reader choosing a topic.
    pub summary: String,
    /// Alternative terms for discovery.
    pub keywords: Vec<String>,
    /// The exact Markdown following the closing delimiter.
    pub body: String,
}

pub(crate) fn parse(text: &str, card: bool) -> Result<Parsed, String> {
    let mut lines = text.split_inclusive('\n');
    let delimiter = |line: &str| line.trim_end_matches(['\r', '\n']) == "---";
    let Some(start) = lines.next().filter(|line| delimiter(line)) else {
        return Err("Start the page with a YAML block containing a summary.".into());
    };
    let mut offset = start.len();
    let end = lines
        .find(|line| {
            if delimiter(line) {
                true
            } else {
                offset += line.len();
                false
            }
        })
        .ok_or("Close the YAML header with a line of three hyphens.")?;
    let header: Header = serde_saphyr::from_str_with_options(
        &text[start.len()..offset],
        serde_saphyr::options! { strict_booleans: true,
        allow_numeric_underscores: false,
        lowercase_radix_prefixes_only: true,
        null_as_string: true, leading_zero_numbers_as_strings: true, with_snippet: false },
    )
    .map_err(|e| format!("Use only summary and optional keywords in the YAML header: {e}"))?;
    let summary = header.summary.as_str().unwrap_or_default().trim();
    if summary.is_empty() || summary.chars().any(char::is_control) {
        return Err("Provide a nonempty single-line string for summary.".into());
    }
    if card && summary.len() > 1024 {
        return Err("Shorten the Pack summary to at most 1024 UTF-8 bytes.".into());
    }
    let mut seen = BTreeSet::new();
    let mut keywords = Vec::new();
    for value in header
        .keywords
        .as_array()
        .ok_or("Use a list of strings for keywords.")?
    {
        let word = value.as_str().unwrap_or_default().trim();
        if word.is_empty() || !seen.insert(word.to_lowercase()) {
            return Err("Use distinct nonempty strings for keywords.".into());
        }
        keywords.push(word.to_owned());
    }
    let body = &text[offset + end.len()..];
    if body.trim().is_empty() {
        return Err("Add Markdown after the YAML header.".into());
    }
    Ok(Parsed {
        summary: summary.to_owned(),
        keywords,
        body: body.to_owned(),
    })
}
