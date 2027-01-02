//! Wording and prose guards ported from `tools/docs-claims.mjs`.
//!
//! Checks that:
//! - Every rulebook (`AGENTS.md`, `.cursor/rules/*.mdc`, and `lib.rs` /
//!   `main.rs` crate docs containing `## Invariants`) uses `Engine`,
//!   `Harness`, `Host`, and `Plugin` capitalized as the root `AGENTS.md`
//!   defines them.
//! - Engine crates and `runvil-vfs` name the caller, never the Host or the
//!   Harness's crates and types.
//! - The root `AGENTS.md` and Pack-facing crates' comments never describe
//!   Pack activation.

use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;

const SKIP_DIRS: [&str; 2] = [".git", "target"];

use crate::inventory::Family;
const PLUGIN_DOC_DIRS: [&str; 6] = [
    Family::Engine.dir(),
    Family::Harness.dir(),
    Family::Host.dir(),
    Family::PluginRuntime.dir(),
    "crates/runvil-plugin",
    "crates-contracts/runvil-prelude",
];

/// Runs all three wording checks against `root`.
#[must_use]
pub(crate) fn docs_claims_violations(inventory: &crate::inventory::CrateWalk) -> Vec<String> {
    let root = inventory.root.as_path();
    let mut violations = rulebook_violations(root);
    violations.extend(engine_naming_violations(inventory));
    violations.extend(pack_activation_violations(root));
    violations
}

fn rulebook_violations(root: &Path) -> Vec<String> {
    let Ok(host_allowed) = Regex::new(r"(?i)host-and-address") else {
        return vec!["docs_claims: failed to compile host_allowed regex".to_owned()];
    };
    let Ok(term_allowed) = Regex::new(r"(?i)test harness") else {
        return vec!["docs_claims: failed to compile term_allowed regex".to_owned()];
    };
    let Ok(host_re) = Regex::new(r"\bhost(s|ed|ing)?\b|\bhost-") else {
        return vec!["docs_claims: failed to compile host regex".to_owned()];
    };
    let Ok(inline_code_re) = Regex::new(r"`[^`]*`") else {
        return vec!["docs_claims: failed to compile inline_code regex".to_owned()];
    };

    let mut offenders = Vec::new();
    for entry in rulebook_lines(root, &inline_code_re) {
        let where_ = format!("{}:{}: {}", entry.file, entry.number, entry.text.trim());
        let host_text = host_allowed.replace_all(&entry.text, " ");
        if host_re.is_match(&host_text) {
            offenders.push(format!(
                "{where_} (lowercase \"host\": required \"Host\" for the application, another word for any other sense)"
            ));
        }
        let term_text = term_allowed.replace_all(&entry.text, " ");
        if has_standalone_word(&term_text, "engine") || has_standalone_word(&term_text, "harness") {
            offenders.push(format!(
                "{where_} (lowercase \"engine\" or \"harness\": required \"Engine\" or \"Harness\" for the defined term)"
            ));
        }
        if has_standalone_word(&entry.text, "plugin") || has_standalone_word(&entry.text, "plugins")
        {
            offenders.push(format!(
                "{where_} (lowercase \"plugin\": required \"Plugin\" for the defined term)"
            ));
        }
    }
    offenders
}

fn engine_naming_violations(inventory: &crate::inventory::CrateWalk) -> Vec<String> {
    let root = inventory.root.as_path();
    let Ok(allowed_re) = Regex::new(r"harness = false|test harness|host_unreachable") else {
        return vec!["docs_claims: failed to compile ENGINE_HARNESS_ALLOWED regex".to_owned()];
    };
    let Ok(host_re) = Regex::new(r"(?i)host(s|ed|ing)?") else {
        return vec!["docs_claims: failed to compile ENGINE host regex".to_owned()];
    };
    let Ok(app_re) = Regex::new(r"(?i)\b(workshop|papergate)\b") else {
        return vec!["docs_claims: failed to compile ENGINE app regex".to_owned()];
    };

    let mut offenders = Vec::new();
    for (_, rel_root, _) in inventory.directories().filter(|(family, dir, _)| {
        *family == Family::Engine || *dir == Path::new("crates/runvil-vfs")
    }) {
        let dir = root.join(rel_root);
        if !dir.is_dir() {
            continue;
        }
        for full in walk(&dir) {
            if !is_engine_text(&full) {
                continue;
            }
            let file = crate::tidy::slash_path(root, &full);
            let Ok(text) = fs::read_to_string(&full) else {
                offenders.push(format!("{file}: unreadable file"));
                continue;
            };
            for (index, line) in text.lines().enumerate() {
                let scanned = allowed_re.replace_all(line, " ");
                let line_no = index + 1;
                if matches_alpha_bounded(&host_re, &scanned) {
                    offenders.push(format!(
                        "{file}:{line_no}: {} (names the Host: Engine crates say \"the caller\" or \"application state\")",
                        line.trim()
                    ));
                }
                if app_re.is_match(&scanned) {
                    offenders.push(format!(
                        "{file}:{line_no}: {} (names a Host application)",
                        line.trim()
                    ));
                }
                if has_alpha_bounded_word(&scanned, "harness") {
                    offenders.push(format!(
                        "{file}:{line_no}: {} (lowercase \"harness\": a Harness crate, type path, or code name)",
                        line.trim()
                    ));
                }
                if scanned.contains("Harness-") {
                    offenders.push(format!(
                        "{file}:{line_no}: {} (\"Harness-\" compound: Engine crates say \"caller-supplied\" and the like)",
                        line.trim()
                    ));
                }
            }
        }
    }
    offenders
}

fn pack_activation_violations(root: &Path) -> Vec<String> {
    let Ok(activat_re) = Regex::new(r"(?i)activat") else {
        return vec!["docs_claims: failed to compile activat regex".to_owned()];
    };
    let mut offenders = Vec::new();
    let agents_path = root.join("AGENTS.md");
    if let Ok(text) = fs::read_to_string(&agents_path) {
        for (index, line) in text.lines().enumerate() {
            if activat_re.is_match(line) {
                offenders.push(format!("AGENTS.md:{}: {}", index + 1, line.trim()));
            }
        }
    } else {
        offenders.push("AGENTS.md: unreadable file".to_owned());
    }
    for rel_dir in PLUGIN_DOC_DIRS {
        let dir = root.join(rel_dir);
        if !dir.is_dir() {
            continue;
        }
        for full in walk(&dir) {
            if full.extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            let file = crate::tidy::slash_path(root, &full);
            let Ok(text) = fs::read_to_string(&full) else {
                offenders.push(format!("{file}: unreadable file"));
                continue;
            };
            for (index, line) in text.lines().enumerate() {
                if line.trim_start().starts_with("//") && activat_re.is_match(line) {
                    offenders.push(format!("{file}:{}: {}", index + 1, line.trim()));
                }
            }
        }
    }
    offenders
}

struct RulebookLine {
    file: String,
    number: usize,
    text: String,
}

fn rulebook_lines(root: &Path, inline_code_re: &Regex) -> Vec<RulebookLine> {
    let mut out = Vec::new();
    for full in walk(root) {
        let file = crate::tidy::slash_path(root, &full);
        if (file.starts_with("crates-plugins/") && file != "crates-plugins/AGENTS.md")
            || file.starts_with("crates-apps/")
        {
            continue;
        }
        let Some(base) = full.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let is_rulebook_md = base == "AGENTS.md"
            || (file.starts_with(".cursor/rules/")
                && Path::new(base).extension().is_some_and(|ext| ext == "mdc"));
        let Ok(content) = fs::read_to_string(&full) else {
            continue;
        };
        let lines: Vec<(usize, String)> = if is_rulebook_md {
            content
                .lines()
                .enumerate()
                .map(|(index, line)| (index + 1, line.to_owned()))
                .collect()
        } else if base == "lib.rs" || base == "main.rs" {
            let doc: Vec<(usize, String)> = content
                .lines()
                .enumerate()
                .filter(|(_, line)| line.trim_start().starts_with("//!"))
                .map(|(index, line)| (index + 1, line.trim_start()[3..].to_owned()))
                .collect();
            if !doc.iter().any(|(_, line)| line.contains("## Invariants")) {
                continue;
            }
            doc
        } else {
            continue;
        };

        let mut fenced = false;
        let mut definitions = false;
        for (number, text) in lines {
            if text.trim_start().starts_with("```") {
                fenced = !fenced;
                continue;
            }
            if file == "AGENTS.md" && text.starts_with("## ") {
                definitions = text.starts_with("## Definitions");
            }
            if !fenced && !definitions {
                let blanked = inline_code_re.replace_all(&text, " ").into_owned();
                out.push(RulebookLine {
                    file: file.clone(),
                    number,
                    text: blanked,
                });
            }
        }
    }
    out
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    walk_into(dir, &mut files);
    files.sort();
    files
}

fn walk_into(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name();
            if !SKIP_DIRS.iter().any(|skip| name == *skip) {
                walk_into(&path, files);
            }
        } else {
            files.push(path);
        }
    }
}

fn is_engine_text(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext, "rs" | "md" | "lua" | "toml" | "txt"))
}

/// Equivalent to `(?<![-_/:\w])<word>(?![-_/:\w])`.
fn has_standalone_word(text: &str, word: &str) -> bool {
    let is_word_or_sep = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/' | ':');
    text.match_indices(word).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + word.len()..].chars().next();
        !before.is_some_and(is_word_or_sep) && !after.is_some_and(is_word_or_sep)
    })
}

/// Equivalent to `(?<![A-Za-z])<word>(?![A-Za-z])`.
fn has_alpha_bounded_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + word.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphabetic())
            && !after.is_some_and(|c| c.is_ascii_alphabetic())
    })
}

/// Equivalent to `(?<![A-Za-z])<regex>(?![A-Za-z])`.
fn matches_alpha_bounded(re: &Regex, text: &str) -> bool {
    re.find_iter(text).any(|m| {
        let before = text[..m.start()].chars().next_back();
        let after = text[m.end()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphabetic())
            && !after.is_some_and(|c| c.is_ascii_alphabetic())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_wording_covers_plugin_runtime_helpers() {
        let tmp = crate::product::test_support::tree(&[
            ("AGENTS.md", b""),
            (
                "crates-plugin-runtime/helper/src/lib.rs",
                b"//! Activate a Pack.",
            ),
        ]);
        let issues = pack_activation_violations(tmp.path());
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("crates-plugin-runtime/helper/src/lib.rs"));
    }

    #[test]
    fn caller_wording_follows_unfamiliar_engine_members_and_vfs_only() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        for (dir, name) in [
            ("crates-engine/new", "new"),
            ("crates/runvil-vfs", "runvil-vfs"),
            ("crates-host/other", "other"),
        ] {
            crate::product::test_support::write_crate_at(tmp.path(), dir, name, "");
            fs::write(tmp.path().join(dir).join("lib.rs"), "// the Host").expect("source");
        }
        let issues = engine_naming_violations(&crate::inventory::workspace_crates(tmp.path()));
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(
            issues
                .iter()
                .any(|s| s.contains("crates-engine/new/lib.rs"))
        );
        assert!(
            issues
                .iter()
                .any(|s| s.contains("crates/runvil-vfs/lib.rs"))
        );
    }

    #[test]
    fn repo_satisfies_docs_claims() {
        let root = crate::product::test_support::workspace_root();
        let violations = docs_claims_violations(&crate::inventory::workspace_crates(&root));
        assert!(
            violations.is_empty(),
            "docs_claims violations:\n{}",
            violations.join("\n")
        );
    }
}
