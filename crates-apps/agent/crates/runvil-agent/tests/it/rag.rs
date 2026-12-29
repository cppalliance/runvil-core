//! Run the linked Pack through real journal forks and inspect its embedded help.
use std::fs;
use std::path::Path;

use crate::common::isolated_bin;

fn invoke(dir: &Path, args: &[&str]) -> String {
    let output = isolated_bin(dir)
        .current_dir(dir)
        .env("RUNVIL_EMBEDDINGS_DIR", dir.join("empty"))
        .env("RUNVIL_ONNX_RUNTIME", dir.join("absent.dll"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn rag_help_lists_the_installed_schemas_without_inference() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(invoke(dir, &["doc"]).contains("`plugins`"));
    assert!(invoke(dir, &["doc", "plugins"]).contains("`uses: [rag]`"));
    for topic in ["rag", "runvil/rag"] {
        assert!(invoke(dir, &["doc", topic]).contains("rag.context"));
    }
    for tool in ["create", "add", "query", "remove", "clear"] {
        let help = invoke(dir, &["doc", &format!("rag/{tool}")]);
        assert!(help.contains("Input schema"));
        assert!(help.contains("observe-replay"));
    }
    assert!(!dir.join("empty").exists());
}

#[test]
#[ignore = "requires RUNVIL_TEST_CACHE and RUNVIL_TEST_RUNTIME for CPU inference"]
fn hybrid_resume_queries_live_then_replays_without_assets() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(
        dir.join("sources.md"),
        r#"---
name: sources
description: Retrieve a paraphrase on the CPU
runvil: 0
uses: [rag]
---

## Collect

```lua
rag.create("sources")
var.id = rag.add("sources", "The board appoints the chief executive officer.").id
rag.add("sources", "A championship starts in November.")
```

## Check

```lua
local hits = rag.query("sources", "Who selects the CEO?", {top_k = 1})
assert(hits[1].id == var.id)
return hits[1].text
```
"#,
    )
    .unwrap();
    let expected = "The board appoints the chief executive officer.";
    for args in [
        &["sources.md"][..],
        &["replay", "1", "--until-before", "Check"],
    ] {
        let output = isolated_bin(dir)
            .current_dir(dir)
            .env(
                "RUNVIL_EMBEDDINGS_DIR",
                std::env::var_os("RUNVIL_TEST_CACHE").unwrap(),
            )
            .env(
                "RUNVIL_ONNX_RUNTIME",
                std::env::var_os("RUNVIL_TEST_RUNTIME").unwrap(),
            )
            .args(args)
            .args(["--offline", "--journal", "test.db"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
    }
    let replay = invoke(dir, &["replay", "2", "--offline", "--journal", "test.db"]);
    assert_eq!(replay.trim(), expected);
    assert!(!dir.join("empty").exists());
}

#[test]
fn rag_forks_restore_only_observed_mutations_across_sections() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(
        dir.join("sources.md"),
        r#"---
name: sources
description: Test run-local evidence
runvil: 0
uses: [rag]
---

## Collect

```lua
local text = "🧭 a a a a a"
rag.create("u",{method="lexical",chunk_chars=7,overlap=3})
rag.add("u",text)
assert(rag.context("u","a")==text)
rag.create("sources", {method="lexical"})
rag.add("sources", "Obsolete notes", {id="minutes"})
rag.clear("sources")
rag.add("sources", "Other minutes", {id="past"})
rag.remove("sources","past")
var.receipt=rag.add("sources","The board appoints the CEO.",{url="https://example.org/a"})
local hits=rag.query("sources","Who appoints the CEO?")
assert(#hits==1)
var.first=hits[1].text
```

## Check

```lua
local receipt=rag.add("sources","New entry")
assert(receipt.seq==6 and receipt.id~=var.receipt.id)
local hits=rag.query("sources","board",{id=var.receipt.id,url="https://example.org/a"})
assert(#hits==1 and hits[1].text==var.first)
return rag.context("sources","appoints",{id=var.receipt.id})
```
"#,
    )
    .unwrap();
    for args in [
        &["sources.md", "--offline", "--journal", "test.db"][..],
        &[
            "replay",
            "1",
            "--until-before",
            "Check",
            "--offline",
            "--journal",
            "test.db",
        ],
        &[
            "replay",
            "2",
            "--until-before",
            "Check",
            "--offline",
            "--journal",
            "test.db",
        ],
        &["replay", "3", "--offline", "--journal", "test.db"],
    ] {
        assert_eq!(invoke(dir, args).trim(), "The board appoints the CEO.");
    }
    assert!(!dir.join("empty").exists());
}
