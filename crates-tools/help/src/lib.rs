//! Preview a complete candidate tree through the Agent's production renderer.

use runvil_harness::HelpPages;
use runvil_types::{Error, ErrorFact, with_fact};
use std::{collections::BTreeMap, fs, path::Path};

fn source_error(path: &str, reason: impl std::fmt::Display) -> Error {
    with_fact(
        Error::setup("help_tree", format!("Cannot read `{path}`: {reason}")).with_prose(format!(
            "Cannot read `{path}`. Check the help directory and file permissions."
        )),
        ErrorFact::Path,
        path,
    )
}

fn invalid(path: &str, reason: &str) -> Error {
    with_fact(
        Error::setup("help_page", format!("Invalid help page `{path}`. {reason}")),
        ErrorFact::Path,
        path,
    )
}

/// Immutable input for a batch of lookups.
#[derive(Debug)]
pub struct Snapshot(HelpPages);

impl Snapshot {
    /// Keys are slash-separated filenames relative to the help root.
    ///
    /// # Errors
    /// Returns a source diagnostic for malformed, missing or conflicting pages.
    pub fn new(files: BTreeMap<String, Vec<u8>>) -> Result<Self, Error> {
        let mut pages = BTreeMap::new();
        let mut sources = BTreeMap::new();
        for (path, bytes) in files {
            if path.rsplit('/').next() == Some("AGENTS.md") {
                continue;
            }
            let Some(stem) = path.strip_suffix(".md") else {
                continue;
            };
            let key = stem.strip_suffix("/index").unwrap_or(stem);
            let body =
                String::from_utf8(bytes).map_err(|_| invalid(&path, "Save the page as UTF-8."))?;
            if let Some(other) = sources.insert(key.to_owned(), path.clone()) {
                return Err(invalid(
                    &path,
                    &format!("Choose a distinct topic from `{other}`."),
                ));
            }
            pages.insert(key.to_owned(), body);
        }
        HelpPages::new(pages).map(Self).map_err(|mut error| {
            if let Some(key) = error.facts.get(&ErrorFact::Path).and_then(|v| v.as_str())
                && let Some(path) = sources.get(key)
            {
                error.prose = format!("{path}: {}", error.prose);
                return with_fact(error, ErrorFact::Path, path.clone());
            }
            error
        })
    }

    /// An empty request returns the index.
    ///
    /// # Errors
    /// Returns the Agent's diagnostic if any topic fails.
    pub fn render(&self, topics: &[String]) -> Result<String, Error> {
        agent_host::render_help_with_pages(&self.0, topics)
    }
}

fn collect(dir: &Path, prefix: &str, files: &mut BTreeMap<String, Vec<u8>>) -> Result<(), Error> {
    let failure = |e| source_error(if prefix.is_empty() { "help" } else { prefix }, e);
    for entry in fs::read_dir(dir).map_err(failure)? {
        let entry = entry.map_err(failure)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid(prefix, "Use UTF-8 filenames."))?;
        let key = format!("{prefix}{name}");
        let kind = entry.file_type().map_err(failure)?;
        if kind.is_symlink() {
            return Err(invalid(
                &key,
                "Use a regular file or directory instead of a link.",
            ));
        }
        if kind.is_dir() {
            collect(&entry.path(), &format!("{key}/"), files)?;
        } else if kind.is_file() && name.ends_with(".md") && name != "AGENTS.md" {
            let bytes = fs::read(entry.path()).map_err(|e| source_error(&key, e))?;
            files.insert(key, bytes);
        }
    }
    Ok(())
}

/// Load a fresh candidate and render a single query.
///
/// # Errors
/// Returns a source, setup or query error. Retry after correcting the input.
pub fn render(root: &Path, topics: &[String]) -> Result<String, Error> {
    let mut files = BTreeMap::new();
    collect(root, "", &mut files)?;
    Snapshot::new(files)?.render(topics)
}
