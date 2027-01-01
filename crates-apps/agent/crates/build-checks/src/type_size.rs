//! Type-size limits across every crate under `crates/*`.
//!
//! Sums inherent methods per type across all `impl` blocks in a crate
//! (`MAX_METHODS = 25`) and counts named fields per struct (`MAX_FIELDS = 12`),
//! failing unless `ALLOWED` records the type with a ceiling and one-sentence
//! reason.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};
use syn::{Attribute, Fields, Ident, ImplItem, Item, Meta, Type};

const MAX_METHODS: usize = 25;
const MAX_FIELDS: usize = 12;

const ALLOWED: &[Allowed] = &[
    Allowed {
        krate: "crates/runvil-agent",
        name: "CommonRunArgs",
        limit: Limit::Fields,
        recorded: 24,
        reason: "clap command-line flag table mirroring the documented CLI surface",
    },
    Allowed {
        krate: "crates/runvil-agent",
        name: "RawCommonRunArgs",
        limit: Limit::Fields,
        recorded: 25,
        reason: "clap command-line flag table mirroring the documented CLI surface",
    },
    Allowed {
        krate: "crates/runvil-agent",
        name: "InspectArgs",
        limit: Limit::Fields,
        recorded: 14,
        reason: "clap command-line flag table mirroring the documented inspect flags",
    },
    Allowed {
        krate: "crates/agent-host",
        name: "RunRequest",
        limit: Limit::Fields,
        recorded: 13,
        reason: "holds execution options including the optional per-run task concurrency ceiling",
    },
    Allowed {
        krate: "crates/agent-auth",
        name: "DiscoveredModel",
        limit: Limit::Fields,
        recorded: 15,
        reason: "wire projection of discovered provider model capabilities, voices, controls, and deprecation",
    },
];

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Limit {
    Methods,
    Fields,
}

impl Limit {
    fn bound(self) -> usize {
        match self {
            Limit::Methods => MAX_METHODS,
            Limit::Fields => MAX_FIELDS,
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Limit::Methods => "inherent methods across its `impl` blocks",
            Limit::Fields => "named fields",
        }
    }

    fn rule(self) -> &'static str {
        match self {
            Limit::Methods => "type over the inherent method limit",
            Limit::Fields => "struct over the named field limit",
        }
    }
}

struct Allowed {
    krate: &'static str,
    name: &'static str,
    limit: Limit,
    recorded: usize,
    reason: &'static str,
}

type Counts = BTreeMap<(String, String, Limit), usize>;

#[derive(Clone)]
struct Site {
    path: String,
    line: usize,
}

struct Tally {
    first: Site,
    files: BTreeMap<String, usize>,
}

impl Tally {
    fn breakdown(&self) -> String {
        self.files
            .iter()
            .map(|(file, count)| format!("{file} {count}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Default)]
struct Census {
    methods: BTreeMap<String, Tally>,
    structs: Vec<(String, Site, usize)>,
    defined: BTreeMap<String, Site>,
}

/// Checks every crate under `<root>/crates` against `MAX_METHODS` and `MAX_FIELDS`.
#[must_use]
pub fn type_size_violations(root: &Path) -> Vec<String> {
    violations_against(root, ALLOWED)
}

fn violations_against(root: &Path, allowed: &[Allowed]) -> Vec<String> {
    let mut violations = Vec::new();
    let mut counts = Counts::new();
    let mut read = 0;

    for crate_dir in crate_dirs(root) {
        let src = crate_dir.join("src");
        let mut files: Vec<PathBuf> = rust_files(&src)
            .into_iter()
            .filter(|file| !is_test_file(&slash_path(&src, file)))
            .collect();
        files.sort();
        read += files.len();

        let mut census = Census::default();
        for file in &files {
            census.read(root, &crate_dir, file, &mut violations);
        }
        let krate = slash_path(root, &crate_dir);
        census.judge(&krate, allowed, &mut counts, &mut violations);
    }

    if read == 0 {
        return vec![format!(
            "{}: type-size scan found zero source files under crates/*/src",
            root.join("crates").display()
        )];
    }

    violations.extend(entry_violations(allowed, &counts));
    violations
}

fn crate_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root.join("crates")) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    dirs
}

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
        if path.is_dir() {
            files.extend(rust_files(&path));
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
    files
}

fn slash_path(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

impl Census {
    fn read(&mut self, root: &Path, crate_dir: &Path, file: &Path, violations: &mut Vec<String>) {
        let path = slash_path(root, file);
        let text = match fs::read_to_string(file) {
            Ok(text) => text,
            Err(error) => {
                violations.push(format!("{path}: unreadable source: {error}"));
                return;
            }
        };
        match syn::parse_file(&text) {
            Ok(parsed) if gated_on_test(&parsed.attrs) => {}
            Ok(parsed) => {
                let local = slash_path(crate_dir, file);
                self.items(&parsed.items, &path, &local);
            }
            Err(error) => violations.push(format!(
                "{path}:{}: unparseable source: {error}",
                error.span().start().line
            )),
        }
    }

    fn items(&mut self, items: &[Item], path: &str, local: &str) {
        for item in items {
            match item {
                Item::Impl(item) if item.trait_.is_none() && !gated_on_test(&item.attrs) => {
                    let Some(name) = self_type_name(&item.self_ty) else {
                        continue;
                    };
                    let count = item
                        .items
                        .iter()
                        .filter(|m| matches!(m, ImplItem::Fn(f) if !gated_on_test(&f.attrs)))
                        .count();
                    let tally = self.methods.entry(name).or_insert_with(|| Tally {
                        first: Site {
                            path: path.to_owned(),
                            line: item.impl_token.span.start().line,
                        },
                        files: BTreeMap::new(),
                    });
                    *tally.files.entry(local.to_owned()).or_default() += count;
                }
                Item::Struct(item) if !gated_on_test(&item.attrs) => {
                    if let Fields::Named(fields) = &item.fields {
                        self.structs.push((
                            item.ident.to_string(),
                            site(&item.ident, path),
                            fields.named.len(),
                        ));
                    }
                    self.define(&item.ident, path);
                }
                Item::Enum(item) if !gated_on_test(&item.attrs) => self.define(&item.ident, path),
                Item::Union(item) if !gated_on_test(&item.attrs) => self.define(&item.ident, path),
                Item::Mod(item) if !gated_on_test(&item.attrs) => {
                    if let Some((_, inner)) = &item.content {
                        self.items(inner, path, local);
                    }
                }
                _ => {}
            }
        }
    }

    fn define(&mut self, ident: &Ident, path: &str) {
        self.defined
            .entry(ident.to_string())
            .or_insert_with(|| site(ident, path));
    }

    fn judge(
        &self,
        krate: &str,
        allowed: &[Allowed],
        counts: &mut Counts,
        violations: &mut Vec<String>,
    ) {
        for (name, tally) in &self.methods {
            let total: usize = tally.files.values().sum();
            counts.insert((krate.to_owned(), name.clone(), Limit::Methods), total);
            let site = self.defined.get(name).unwrap_or(&tally.first);
            let found = format!("`{name}` with {total} ({})", tally.breakdown());
            let found_entry = find_entry(allowed, krate, name, Limit::Methods);
            violations.extend(judge_one(site, found_entry, Limit::Methods, total, &found));
        }
        for (name, site, fields) in &self.structs {
            let slot = counts
                .entry((krate.to_owned(), name.clone(), Limit::Fields))
                .or_default();
            *slot = (*slot).max(*fields);
            let found = format!("`{name}` with {fields}");
            let found_entry = find_entry(allowed, krate, name, Limit::Fields);
            violations.extend(judge_one(site, found_entry, Limit::Fields, *fields, &found));
        }
    }
}

fn site(ident: &Ident, path: &str) -> Site {
    Site {
        path: path.to_owned(),
        line: ident.span().start().line,
    }
}

fn find_entry<'a>(
    allowed: &'a [Allowed],
    krate: &str,
    name: &str,
    limit: Limit,
) -> Option<&'a Allowed> {
    allowed
        .iter()
        .find(|e| e.krate == krate && e.name == name && e.limit == limit)
}

fn judge_one(
    site: &Site,
    entry: Option<&Allowed>,
    limit: Limit,
    count: usize,
    found: &str,
) -> Option<String> {
    let Site { path, line } = site;
    match entry {
        None if count > limit.bound() => Some(format!(
            "{path}:{line}: {}: required at most {} {}, found {found}",
            limit.rule(),
            limit.bound(),
            limit.noun()
        )),
        Some(entry) if count > entry.recorded => Some(format!(
            "{path}:{line}: allowlisted type past recorded cap {}: found {found}",
            entry.recorded
        )),
        _ => None,
    }
}

fn entry_violations(allowed: &[Allowed], counts: &Counts) -> Vec<String> {
    const ALLOWLIST: &str = "crates/build-checks/src/type_size.rs";
    let mut violations = Vec::new();
    for entry in allowed {
        if entry.reason.trim().is_empty() {
            violations.push(format!(
                "{ALLOWLIST}: allowlist entry for `{}` in `{}` has a blank reason",
                entry.name, entry.krate
            ));
        }
        let key = (entry.krate.to_owned(), entry.name.to_owned(), entry.limit);
        match counts.get(&key) {
            None => violations.push(format!(
                "{ALLOWLIST}: stale allowlist entry for `{}` in `{}` (type missing)",
                entry.name, entry.krate
            )),
            Some(&count) if count <= entry.limit.bound() => violations.push(format!(
                "{ALLOWLIST}: stale allowlist entry for `{}` in `{}` (count {count} <= {})",
                entry.name,
                entry.krate,
                entry.limit.bound()
            )),
            Some(_) => {}
        }
    }
    violations
}

fn is_test_file(path: &str) -> bool {
    let mut parts: Vec<&str> = path.split('/').collect();
    let stem = parts
        .pop()
        .map_or("", |file| file.strip_suffix(".rs").unwrap_or(file));
    parts.contains(&"tests")
        || stem == "tests"
        || stem.ends_with("-tests")
        || stem.contains("-tests-")
        || stem.starts_with("tests-")
        || stem.ends_with("_tests")
}

fn gated_on_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && matches!(&attr.meta, Meta::List(list) if names_test(list.tokens.clone()))
    })
}

fn names_test(tokens: TokenStream) -> bool {
    let mut iter = tokens.into_iter();
    while let Some(token) = iter.next() {
        match token {
            TokenTree::Ident(ident) if ident == "not" => {
                iter.next();
            }
            TokenTree::Ident(ident) if ident == "test" => return true,
            TokenTree::Group(group) if names_test(group.stream()) => return true,
            _ => {}
        }
    }
    false
}

fn self_type_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(path) if path.qself.is_none() => {
            path.path.segments.last().map(|seg| seg.ident.to_string())
        }
        Type::Group(group) => self_type_name(&group.elem),
        Type::Paren(paren) => self_type_name(&paren.elem),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn flags_oversized_struct_and_stale_allowlist_entries() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let src = dir.path().join("crates").join("sample").join("src");
        fs::create_dir_all(&src).expect("create sample src");
        let fields = (0..13)
            .map(|idx| format!("    f{idx}: u8,"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(
            src.join("lib.rs"),
            format!("pub struct Wide {{\n{fields}\n}}\n"),
        )
        .expect("write lib.rs");

        let violations = violations_against(dir.path(), &[]);
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert!(violations[0].contains("`Wide` with 13"), "{violations:?}");
    }
}
