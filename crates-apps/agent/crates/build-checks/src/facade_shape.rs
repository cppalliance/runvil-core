//! Facade shape check for `crates/agent-host/src/lib.rs`.
//!
//! Ensures `agent-host/src/lib.rs` contains only crate doc attributes, private
//! file-backed `mod name;` declarations, and single-item `pub use crate::...;`
//! re-exports.

use std::fs;
use std::path::Path;

use syn::spanned::Spanned;
use syn::{Attribute, Item, Meta, UseTree, Visibility};

/// Checks that library crate `src/lib.rs` files stay pure re-export facades.
#[must_use]
pub fn facade_shape_violations(root: &Path) -> Vec<String> {
    let mut violations = Vec::new();
    for krate in ["agent-host", "agent-service", "agent-mcp"] {
        let crate_dir = root.join("crates").join(krate);
        if !crate_dir.exists() {
            continue;
        }
        let lib_path = crate_dir.join("src").join("lib.rs");
        match fs::read_to_string(&lib_path) {
            Ok(text) => violations.extend(check_facade_source(&lib_path, &text)),
            Err(err) => violations.push(format!(
                "{}: unreadable facade source: {err}",
                lib_path.display()
            )),
        }
    }
    violations
}

fn check_facade_source(file: &Path, text: &str) -> Vec<String> {
    let parsed = match syn::parse_file(text) {
        Ok(parsed) => parsed,
        Err(err) => {
            return vec![format!(
                "{}:{}: unparseable source: {err}",
                file.display(),
                err.span().start().line
            )];
        }
    };

    let mut violations = Vec::new();
    check_doc_only_attrs(file, &parsed.attrs, &mut violations);
    for item in &parsed.items {
        check_facade_item(file, item, &mut violations);
    }
    violations
}

fn check_doc_only_attrs(file: &Path, attrs: &[Attribute], violations: &mut Vec<String>) {
    for attr in attrs {
        if !attr.path().is_ident("doc") || !matches!(attr.meta, Meta::NameValue(_)) {
            violations.push(format!(
                "{}:{}: facade allows only doc comment attributes",
                file.display(),
                attr.span().start().line
            ));
        }
    }
}

fn check_facade_item(file: &Path, item: &Item, violations: &mut Vec<String>) {
    match item {
        Item::Mod(item_mod) => {
            check_doc_only_attrs(file, &item_mod.attrs, violations);
            if !matches!(item_mod.vis, Visibility::Inherited) || item_mod.content.is_some() {
                violations.push(format!(
                    "{}:{}: facade allows only private file-backed `mod name;` items",
                    file.display(),
                    item_mod.mod_token.span.start().line
                ));
            }
        }
        Item::Use(item_use) => {
            check_doc_only_attrs(file, &item_use.attrs, violations);
            if !matches!(item_use.vis, Visibility::Public(_))
                || !is_single_crate_reexport(&item_use.tree)
            {
                violations.push(format!(
                    "{}:{}: facade allows only single-item `pub use crate::...::Item;` re-exports",
                    file.display(),
                    item_use.use_token.span.start().line
                ));
            }
        }
        other => violations.push(format!(
            "{}:{}: item definitions do not belong in `lib.rs` facade",
            file.display(),
            other.span().start().line
        )),
    }
}

fn is_single_crate_reexport(tree: &UseTree) -> bool {
    let UseTree::Path(root_seg) = tree else {
        return false;
    };
    if root_seg.ident != "crate" {
        return false;
    }
    let mut cursor = &*root_seg.tree;
    while let UseTree::Path(next) = cursor {
        cursor = &*next.tree;
    }
    matches!(cursor, UseTree::Name(_) | UseTree::Rename(_))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::check_facade_source;

    #[test]
    fn accepts_clean_facade_and_rejects_definitions_or_grouped_uses() {
        let ok = "//! Docs.\nmod runner;\npub use crate::runner::execute;\n";
        assert!(check_facade_source(Path::new("lib.rs"), ok).is_empty());

        let bad_fn = "//! Docs.\npub fn helper() {}\n";
        assert_eq!(check_facade_source(Path::new("lib.rs"), bad_fn).len(), 1);

        let bad_group = "//! Docs.\npub use crate::runner::{A, B};\n";
        assert_eq!(check_facade_source(Path::new("lib.rs"), bad_group).len(), 1);
    }
}
