//! Entry prompt resolution, include-directory discovery, and prompt caching.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use runvil_harness::PromptFinder;
use runvil_harness::harness::PromptSet;
use runvil_types::{Error, ErrorCode, ErrorFact, make_failure_error, with_fact};

use crate::discovery::{CanonicalDirs, list_files_with_ext, read_utf8_file};

#[derive(Debug)]
pub(crate) struct PromptDiscovery {
    pub(crate) finder: Arc<AgentPromptFinder>,
    pub(crate) entry_name: String,
    pub(crate) prompt_display: String,
    pub(crate) searched_dirs: Vec<PathBuf>,
    pub(crate) warnings: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct AgentPromptFinder {
    archive: Option<PromptSet>,
    searched_dirs: Vec<PathBuf>,
    resolved_paths: Mutex<BTreeMap<String, PathBuf>>,
    cached_texts: Mutex<BTreeMap<String, String>>,
}

impl AgentPromptFinder {
    /// Journal names are keys, never paths or Plugin search roots.
    pub(crate) fn archived(
        entry_name: String,
        sources: BTreeMap<String, String>,
    ) -> Result<PromptDiscovery, Error> {
        if !sources.contains_key(&entry_name) {
            return Err(missing_prompt_error(&entry_name));
        }
        let mut archive = PromptSet::new();
        for (name, text) in sources {
            archive.insert(name, text);
        }
        Ok(PromptDiscovery {
            finder: Arc::new(Self {
                archive: Some(archive),
                searched_dirs: Vec::new(),
                resolved_paths: Mutex::default(),
                cached_texts: Mutex::default(),
            }),
            prompt_display: entry_name.clone(),
            entry_name,
            searched_dirs: Vec::new(),
            warnings: Vec::new(),
        })
    }

    pub(crate) fn discover(
        prompt: &Path,
        cli_prompt_dirs: &[PathBuf],
    ) -> Result<PromptDiscovery, Error> {
        let env_dirs = env::var_os("RUNVIL_INCLUDE_DIRS")
            .map(|value| {
                env::split_paths(&value)
                    .filter(|dir| !dir.as_os_str().is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Self::discover_with_env_dirs(prompt, cli_prompt_dirs, &env_dirs)
    }

    fn discover_with_env_dirs(
        prompt: &Path,
        cli_prompt_dirs: &[PathBuf],
        env_prompt_dirs: &[PathBuf],
    ) -> Result<PromptDiscovery, Error> {
        let entry_text = read_utf8_file(prompt, "prompt file", "prompt_file")?;
        let entry_name = extract_entry_name(prompt)?;
        let prompt_dir = prompt
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();

        let mut raw_dirs = Vec::with_capacity(1 + cli_prompt_dirs.len() + env_prompt_dirs.len());
        raw_dirs.push((prompt_dir.clone(), "prompt directory"));
        for dir in cli_prompt_dirs {
            raw_dirs.push((dir.clone(), "--include-dir"));
        }
        for dir in env_prompt_dirs {
            raw_dirs.push((dir.clone(), "RUNVIL_INCLUDE_DIRS"));
        }

        let mut resolved_paths = BTreeMap::new();
        resolved_paths.insert(entry_name.clone(), prompt.to_path_buf());
        let (searched_dirs, warnings) = scan_prompt_dirs(raw_dirs, &mut resolved_paths)?;

        let mut cached_texts = BTreeMap::new();
        cached_texts.insert(entry_name.clone(), entry_text);

        let finder = Arc::new(Self {
            archive: None,
            searched_dirs: searched_dirs.clone(),
            resolved_paths: Mutex::new(resolved_paths),
            cached_texts: Mutex::new(cached_texts),
        });

        Ok(PromptDiscovery {
            finder,
            entry_name,
            prompt_display: prompt.to_string_lossy().into_owned(),
            searched_dirs,
            warnings,
        })
    }

    pub(crate) fn to_prompt_paths(&self) -> BTreeMap<String, PathBuf> {
        self.resolved_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn resolve_path(&self, name: &str) -> Option<PathBuf> {
        let existing = self
            .resolved_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned();
        if existing.is_some() {
            return existing;
        }

        let rel = safe_relative_prompt_path(name)?;
        for dir in &self.searched_dirs {
            let candidate = dir.join(&rel);
            if fs::metadata(&candidate).is_ok_and(|metadata| metadata.is_file()) {
                self.resolved_paths
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(name.to_owned(), candidate.clone());
                return Some(candidate);
            }
        }
        None
    }
}

impl PromptFinder for AgentPromptFinder {
    fn find(&self, name: &str) -> Result<String, Error> {
        if let Some(archive) = &self.archive {
            return archive.find(name);
        }
        if let Some(cached) = self
            .cached_texts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
        {
            return Ok(cached);
        }

        let Some(path) = self.resolve_path(name) else {
            return Err(missing_prompt_error(name));
        };
        let text = read_linked_prompt(name, &path)?;
        self.cached_texts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_owned(), text.clone());
        Ok(text)
    }
}

fn extract_entry_name(prompt: &Path) -> Result<String, Error> {
    let Some(name) = prompt.file_name().and_then(OsStr::to_str) else {
        let err = make_failure_error(
            ErrorCode::InvalidPath,
            format!("prompt path lacks a UTF-8 file name: {}", prompt.display()),
        );
        let err = with_fact(err, ErrorFact::Path, prompt.to_string_lossy().into_owned());
        return Err(with_fact(err, ErrorFact::Reason, "prompt_path"));
    };
    Ok(name.to_owned())
}

fn scan_prompt_dirs(
    raw_dirs: Vec<(PathBuf, &'static str)>,
    resolved_paths: &mut BTreeMap<String, PathBuf>,
) -> Result<(Vec<PathBuf>, Vec<String>), Error> {
    let mut searched_dirs = Vec::new();
    let mut seen_dirs = CanonicalDirs::default();
    let mut winners = BTreeMap::<String, PathBuf>::new();
    let mut warnings = Vec::new();

    for (dir, origin) in raw_dirs {
        if !seen_dirs.insert(&dir) {
            continue;
        }
        let listed = list_files_with_ext(&dir, OsStr::new("md"), false).map_err(|error| {
            let err = make_failure_error(
                ErrorCode::Io,
                format!(
                    "cannot read prompt directory {} (from {origin}): {error}",
                    dir.display()
                ),
            );
            let err = with_fact(err, ErrorFact::Path, dir.to_string_lossy().into_owned());
            let err = with_fact(err, ErrorFact::Name, origin);
            with_fact(err, ErrorFact::Reason, "include_dir")
        })?;

        for (os_name, full_path) in listed {
            let Some(name) = os_name.into_string().ok() else {
                continue;
            };
            if let Some(winner_dir) = winners.get(&name) {
                warnings.push(format!(
                    "duplicate prompt {name:?} found in {}; using {}",
                    dir.to_string_lossy(),
                    winner_dir.to_string_lossy(),
                ));
            } else {
                winners.insert(name.clone(), dir.clone());
                resolved_paths.entry(name).or_insert(full_path);
            }
        }
        searched_dirs.push(dir);
    }

    Ok((searched_dirs, warnings))
}

fn safe_relative_prompt_path(name: &str) -> Option<PathBuf> {
    if name.is_empty() || !name.contains('/') {
        return None;
    }
    let path = Path::new(name);
    if path.extension() != Some(OsStr::new("md")) {
        return None;
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(segment) => clean.push(segment),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!clean.as_os_str().is_empty()).then_some(clean)
}

fn missing_prompt_error(name: &str) -> Error {
    let error = Error::new(
        ErrorCode::NotFound,
        format!("no prompt named {name}"),
        "No prompt has that name.",
    );
    with_fact(error, ErrorFact::Name, name)
}

fn read_linked_prompt(name: &str, path: &Path) -> Result<String, Error> {
    fs::read_to_string(path).map_err(|failure| {
        let code = match failure.kind() {
            std::io::ErrorKind::NotFound => ErrorCode::NotFound,
            std::io::ErrorKind::InvalidData => ErrorCode::NotUtf8,
            _ => ErrorCode::Io,
        };
        let error = make_failure_error(
            code,
            format!("prompt {name}: cannot read {}: {failure}", path.display()),
        );
        let error = with_fact(error, ErrorFact::Name, name);
        with_fact(error, ErrorFact::Path, path.to_string_lossy().into_owned())
    })
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn maps_prompt_dir_cli_dirs_and_safe_nested_paths_in_priority_order() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let prompt_dir = root.join("entry");
        let nested_dir = prompt_dir.join("sub");
        let extra_dir = root.join("extra");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::create_dir_all(&extra_dir).unwrap();

        let main = prompt_dir.join("main.md");
        fs::write(&main, "main").unwrap();
        fs::write(prompt_dir.join("shared.md"), "from-prompt-dir").unwrap();
        fs::write(nested_dir.join("nested.md"), "from-nested").unwrap();
        fs::write(extra_dir.join("shared.md"), "from-extra-dir").unwrap();
        fs::write(extra_dir.join("only_extra.md"), "from-only-extra").unwrap();
        fs::write(root.join("outside.md"), "outside").unwrap();

        let discovery =
            AgentPromptFinder::discover_with_env_dirs(&main, std::slice::from_ref(&extra_dir), &[])
                .unwrap();

        // Entry prompt is served from cache even if removed from disk afterward.
        fs::remove_file(&main).unwrap();
        assert_eq!(discovery.finder.find("main.md").unwrap(), "main");
        assert_eq!(
            discovery.finder.find("shared.md").unwrap(),
            "from-prompt-dir"
        );
        assert_eq!(
            discovery.finder.find("only_extra.md").unwrap(),
            "from-only-extra"
        );
        assert_eq!(
            discovery.finder.find("sub/nested.md").unwrap(),
            "from-nested"
        );
        assert_eq!(
            discovery
                .finder
                .find("../outside.md")
                .expect_err("parent traversal must be rejected")
                .code,
            ErrorCode::NotFound
        );
        assert_eq!(
            discovery.warnings,
            vec![format!(
                "duplicate prompt \"shared.md\" found in {}; using {}",
                extra_dir.to_string_lossy(),
                prompt_dir.to_string_lossy(),
            )]
        );
        assert_eq!(
            discovery.finder.to_prompt_paths().get("sub/nested.md"),
            Some(&nested_dir.join("nested.md"))
        );
    }
}
