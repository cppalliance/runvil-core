//! Build-time adapter shared by the crates embedding authored pages.

#[path = "parse.rs"]
mod parse;

use std::env;
use std::fs;
use std::path::Path;

pub(crate) fn generate(root: &str) {
    let out = env::var_os("OUT_DIR").unwrap_or_default();
    println!("cargo:rerun-if-changed={root}");
    let pack = root.contains("plugins/");
    let target = if pack {
        Path::new(&out).to_owned()
    } else {
        Path::new(&out).join(root.rsplit('/').next().unwrap_or_default())
    };
    visit(Path::new(root), &target, pack)
        .unwrap_or_else(|err| panic!("Cannot embed {root}: {err}"));
}

fn visit(root: &Path, out: &Path, pack: bool) -> std::io::Result<()> {
    fs::create_dir_all(out)?;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let dest = out.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            visit(&path, &dest, false)?;
        } else if path.extension().is_some_and(|ext| ext == "md")
            && entry.file_name() != "AGENTS.md"
        {
            let page = parse::parse(
                &fs::read_to_string(&path)?,
                pack && entry.file_name() == "index.md",
            )
            .unwrap_or_else(|reason| panic!("{}: {reason}", path.display()));
            fs::write(&dest, page.body)?;
            fs::write(dest.with_extension("summary"), page.summary)?;
            fs::write(dest.with_extension("keywords"), page.keywords.join("\n"))?;
        }
    }
    Ok(())
}
