//! Shared walk over a parsed `Cargo.toml`: the dependency tables of the
//! requested kinds, both at the top level and under `[target.<cfg>]`.
//!
//! Every structural check that reads declared dependencies (the product
//! matrix, the Engine manifest guard) goes through this one walk and
//! differs only in the kinds it asks for.

use std::collections::BTreeMap;
use std::path::Path;

/// A member inheriting a dependency uses the workspace key, which can
/// differ from the actual package. Root read errors belong to tidy.
pub(crate) fn workspace_aliases(root: &Path) -> BTreeMap<String, String> {
    let manifest = std::fs::read_to_string(root.join("Cargo.toml"))
        .ok()
        .and_then(|text| toml::from_str::<toml::Value>(&text).ok());
    manifest
        .as_ref()
        .and_then(|value| value.get("workspace")?.get("dependencies")?.as_table())
        .into_iter()
        .flatten()
        .filter_map(|(key, entry)| Some((key.clone(), entry.get("package")?.as_str()?.to_owned())))
        .collect()
}

/// Resolve both local and workspace `package` renames.
pub(crate) fn dependency_name<'a>(
    key: &'a str,
    entry: &'a toml::Value,
    aliases: &'a BTreeMap<String, String>,
) -> &'a str {
    if entry.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
        aliases.get(key).map_or(key, String::as_str)
    } else {
        entry
            .get("package")
            .and_then(toml::Value::as_str)
            .unwrap_or(key)
    }
}

/// Every dependency table of the given kinds, labeled the way its section
/// header reads: the plain `<kind>` tables and their `[target.<cfg>.<kind>]`
/// forms, in manifest order. Kinds not present in the manifest are skipped.
pub(crate) fn dependency_tables<'a>(
    manifest: &'a toml::Value,
    kinds: &[&str],
) -> Vec<(String, &'a toml::map::Map<String, toml::Value>)> {
    let mut tables = Vec::new();
    for kind in kinds {
        if let Some(table) = manifest.get(kind).and_then(toml::Value::as_table) {
            tables.push(((*kind).to_owned(), table));
        }
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for (target, value) in targets {
            for kind in kinds {
                if let Some(table) = value.get(kind).and_then(toml::Value::as_table) {
                    tables.push((format!("target.'{target}'.{kind}"), table));
                }
            }
        }
    }
    tables
}
