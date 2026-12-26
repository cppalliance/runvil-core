//! Compare Core's `ToolDescriptor` with the Plugin SDK's `ToolInfo` when
//! the sibling checkout is present. The type name and its introduction
//! differ, but both crates must implement the same contract.

use std::fs;
use std::path::Path;

use syn::visit_mut::{self, VisitMut};
use syn::{Attribute, Expr, Item, Lit, Meta};

const CORE: &str = "ToolDescriptor";
const SDK: &str = "ToolInfo";

/// Check the entire file, including builders, serialization attributes and tests.
#[must_use]
pub(crate) fn tool_info_sync_violations(root: &Path) -> Vec<String> {
    let Some(parent) = root.parent() else {
        return Vec::new();
    };
    let sibling = parent.join("runvil-plugin-api");
    if !sibling.exists() {
        return Vec::new();
    }
    let core_tool = root.join("crates/runvil-types/src/tool/definition/descriptor.rs");
    let plugin = sibling.join("crates/runvil-plugin-sdk/src/tool_info.rs");
    let core = match normalized(&core_tool, CORE) {
        Ok(file) => file,
        Err(error) => return vec![format!("{}: {error}", core_tool.display())],
    };
    let sdk = match normalized(&plugin, SDK) {
        Ok(file) => file,
        Err(error) => return vec![format!("{}: {error}", plugin.display())],
    };
    if core != sdk {
        return vec![format!(
            "ToolInfo sources drifted: `{}` and `{}` must match apart from the type name, type documentation and formatting",
            core_tool.display(),
            plugin.display()
        )];
    }
    Vec::new()
}

fn normalized(path: &Path, name: &str) -> Result<syn::File, String> {
    let source = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let mut file = match syn::parse_file(&source) {
        Ok(file) => file,
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let Some(item) = file.items.iter_mut().find_map(|item| match item {
        Item::Struct(item) if item.ident == name => Some(item),
        _ => None,
    }) else {
        return Err(format!("{}: expected struct {name}", path.display()));
    };
    item.attrs
        .retain(|attr| !attr.path().is_ident("doc") || !matches!(attr.meta, Meta::NameValue(_)));
    if let syn::Fields::Named(fields) = &mut item.fields {
        fields.named.pop_punct();
    }
    Normalize.visit_file_mut(&mut file);
    Ok(file)
}

/// Normalize the name in Rust identifiers, doc links and test diagnostics.
/// A blanket text replacement would also change wire names and string values.
struct Normalize;

impl VisitMut for Normalize {
    fn visit_ident_mut(&mut self, ident: &mut proc_macro2::Ident) {
        if *ident == CORE {
            *ident = proc_macro2::Ident::new(SDK, ident.span());
        }
    }

    fn visit_attribute_mut(&mut self, attr: &mut Attribute) {
        if attr.path().is_ident("doc")
            && let Meta::NameValue(doc) = &mut attr.meta
        {
            normalize_message(&mut doc.value);
        }
        visit_mut::visit_attribute_mut(self, attr);
    }

    fn visit_expr_method_call_mut(&mut self, call: &mut syn::ExprMethodCall) {
        if call.method == "expect"
            && let Some(message) = call.args.first_mut()
        {
            normalize_message(message);
        }
        call.args.pop_punct();
        visit_mut::visit_expr_method_call_mut(self, call);
    }

    fn visit_expr_call_mut(&mut self, call: &mut syn::ExprCall) {
        call.args.pop_punct();
        visit_mut::visit_expr_call_mut(self, call);
    }
}

fn normalize_message(expr: &mut Expr) {
    if let Expr::Lit(expr) = expr
        && let Lit::Str(text) = &mut expr.lit
    {
        *text = syn::LitStr::new(&text.value().replace(CORE, SDK), text.span());
    }
}

#[cfg(test)]
#[path = "tool_info_sync-tests.rs"]
mod tests;
