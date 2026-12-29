//! Validate authored help and embed its Markdown body.

#[path = "../../crates/runvil-help-pages/src/metadata.rs"]
mod metadata;

fn main() {
    metadata::generate("../../help/manual");
    metadata::generate("../../help/reference");
}
