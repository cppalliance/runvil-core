//! Validated help input shared by the Harness and Agent.
//!
//! ## Invariants
//! Topic keys identify pages independently of the storage medium.

mod parse;

use runvil_types::{Error, ErrorFact, with_fact};
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// One navigable topic.
#[derive(Debug, Clone)]
pub struct Page {
    /// Task-oriented discovery line.
    pub summary: String,
    /// Additional terms for discovery.
    pub keywords: Vec<String>,
    /// Markdown without the metadata header.
    pub body: String,
}

impl Page {
    /// The first heading, when the body has one.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.body.lines().find_map(|line| {
            let rest = line.trim_start_matches('#');
            (rest.len() < line.len())
                .then(|| rest.strip_prefix(' ').map(str::trim))
                .flatten()
        })
    }
}

/// An immutable catalog keyed by topic, with directory indexes folded.
#[derive(Debug)]
pub struct HelpPages(BTreeMap<String, Page>);

fn invalid(key: &str, reason: &str) -> Error {
    with_fact(
        Error::setup("help_page", format!("Help topic `{key}`: {reason}")),
        ErrorFact::Path,
        key,
    )
}

impl HelpPages {
    /// Parse authored Markdown including its YAML header.
    ///
    /// # Errors
    /// Returns the first malformed topic or missing required page.
    pub fn new(pages: BTreeMap<String, String>) -> Result<Self, Error> {
        let mut parsed = BTreeMap::new();
        for (key, text) in pages {
            if key.split('/').any(|part| {
                part.is_empty()
                    || !part.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                    })
            }) {
                return Err(invalid(
                    &key,
                    "Use lowercase letters, digits, underscores or hyphens in each path segment.",
                ));
            }
            let card = key
                .strip_prefix("plugins/")
                .is_some_and(|id| !id.contains('/'));
            let page = parse::parse(&text, card).map_err(|reason| invalid(&key, &reason))?;
            parsed.insert(
                key,
                Page {
                    summary: page.summary,
                    keywords: page.keywords,
                    body: page.body,
                },
            );
        }
        for key in embedded()
            .0
            .keys()
            .filter(|k| !k.contains('/') || k.starts_with("reference/") || k.starts_with("agent/"))
        {
            if !parsed.contains_key(key) {
                return Err(invalid(
                    key,
                    "Restore the required page in the candidate tree.",
                ));
            }
        }
        Ok(Self(parsed))
    }

    /// Look up an exact topic.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Page> {
        self.0.get(key)
    }

    /// Visit pages in topic order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Page)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }
}

/// Built-in prose. Pack prose comes from the installed Plugins.
#[must_use]
pub fn embedded() -> &'static HelpPages {
    static PAGES: LazyLock<HelpPages> = LazyLock::new(|| {
        let rows: &[(&str, &str, &[&str], &str)] = include!(concat!(env!("OUT_DIR"), "/pages.rs"));
        HelpPages(
            rows.iter()
                .map(|&(key, summary, keywords, body)| {
                    (
                        key.to_owned(),
                        Page {
                            summary: summary.to_owned(),
                            keywords: keywords.iter().map(|s| (*s).to_owned()).collect(),
                            body: body.to_owned(),
                        },
                    )
                })
                .collect(),
        )
    });
    &PAGES
}

#[cfg(test)]
mod tests {
    use super::parse::parse;

    #[test]
    fn header_is_strict_and_body_is_verbatim() {
        for header in [
            "keywords: []",
            "summary: 4",
            "summary: x\nextra: y",
            "summary: x\nkeywords: [one, One]",
            "summary: x\nkeywords: word",
        ] {
            assert!(parse(&format!("---\n{header}\n---\n# Text"), false).is_err());
        }
        let page = parse("---\r\nsummary: First\r\n---\r\n# Body\r\n", true).unwrap();
        assert_eq!(page.body, "# Body\r\n");
    }
}
