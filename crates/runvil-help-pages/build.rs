//! Compile the navigable core and Agent pages in stable topic order.

#[path = "src/parse.rs"]
mod parse;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::path::Path;

fn main() -> std::io::Result<()> {
    let root = Path::new("../../help");
    println!("cargo:rerun-if-changed=../../help");
    let mut pages = BTreeMap::new();
    collect(root, "", &mut pages)?;
    let mut code = String::from("&[\n");
    for (key, page) in pages {
        let _ = writeln!(
            code,
            "({key:?}, {:?}, &{:?}, {:?}),",
            page.summary, page.keywords, page.body
        );
    }
    code.push(']');
    let out = std::env::var_os("OUT_DIR").unwrap_or_default();
    fs::write(Path::new(&out).join("pages.rs"), code)
}

fn collect(
    dir: &Path,
    prefix: &str,
    pages: &mut BTreeMap<String, parse::Parsed>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let path = entry.path();
        let name = name.to_string_lossy();
        if entry.file_type()?.is_dir() {
            if prefix != "plugins/" {
                collect(&path, &format!("{prefix}{name}/"), pages)?;
            }
        } else if let Some(stem) = name.strip_suffix(".md").filter(|s| *s != "AGENTS") {
            let path_key = format!("{prefix}{stem}");
            let key = path_key.strip_suffix("/index").unwrap_or(&path_key);
            let page = parse::parse(&fs::read_to_string(&path)?, false)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(
                pages.insert(key.to_owned(), page).is_none(),
                "duplicate topic {key}"
            );
        }
    }
    Ok(())
}
