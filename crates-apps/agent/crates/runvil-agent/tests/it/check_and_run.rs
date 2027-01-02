//! Integration tests for static prompt checks, multi-file includes, plugin
//! loading, offline preludes, and trace redaction.

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{
    MockHttpServer, bin, chat_reply, http_ok_response, isolated_bin, read_http_request, usage,
};

#[test]
fn substitution_fixes_distinguish_null_values_from_missing_keys() {
    let temp = TempDir::new().unwrap();
    let diagnostic = |placeholder: &str, input: &str| {
        fs::write(
            temp.path().join("read.md"),
            format!(
                "---\nname: read\ndescription: Read a field\nrunvil: 0\nargs:\n  type: object\n  additionalProperties: true\n---\n\n## Read\n\n{placeholder}\n\n```lua\nreturn prose\n```\n"
            ),
        )
        .unwrap();
        fs::write(temp.path().join("data.json"), input).unwrap();
        let output = bin()
            .current_dir(temp.path())
            .env_remove("RUNVIL_JOURNAL")
            .args([
                "read.md",
                "--offline",
                "--no-keyring",
                "--input-file",
                "data.json",
            ])
            .args(["--error-format", "json"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let diag: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(diag["code"], "substitution");
        diag
    };
    let null = diagnostic("{{args.k}}", r#"{"k":null}"#);
    let missing = diagnostic("{{args.k}}", "{}");
    assert_eq!(null["facts"]["reason"], "null_value");
    assert_eq!(missing["facts"]["reason"], "missing_key");
    let null_fix = null["fix"].as_str().unwrap();
    let missing_fix = missing["fix"].as_str().unwrap();
    assert!(
        null_fix.contains("non-null") && null_fix.contains("var"),
        "{null_fix}"
    );
    assert!(
        missing_fix.contains("path") && missing_fix.contains("field"),
        "{missing_fix}"
    );
    for fix in [null_fix, missing_fix] {
        assert!(!fix.contains("syntax"), "{fix}");
    }
    let bad_path = diagnostic("{{var}}", "{}");
    assert!(bad_path["fix"].as_str().unwrap().contains("syntax"));
}

#[test]
fn recorded_lua_failure_reports_its_own_id_and_journal() {
    let temp = TempDir::new().unwrap();
    fs::write(temp.path().join("bad.md"),
        "---\nname: bad\ndescription: Fail at runtime\nrunvil: 0\n---\n\n## Run\n\n```lua\nerror('bad format')\n```\n").unwrap();
    let run = |args: &[&str]| {
        let output = bin()
            .current_dir(temp.path())
            .env_remove("RUNVIL_JOURNAL")
            .args(["bad.md", "--offline", "--no-keyring"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        String::from_utf8(output.stderr).unwrap()
    };
    let text = run(&["--journal", "trial.db"]);
    assert!(text.contains("bad format"), "{text}");
    assert!(
        text.contains("recorded: run 1") && text.contains("trial.db"),
        "{text}"
    );
    assert!(
        text.contains("inspect 1") && !text.contains("re-run with"),
        "{text}"
    );
    let json: Value =
        serde_json::from_str(&run(&["--journal", "trial.db", "--error-format", "json"])).unwrap();
    assert_eq!(json["facts"]["run_id"], 2);
    assert_eq!(json["facts"]["journal"], "trial.db");
    assert!(json["fix"].as_str().unwrap().contains("inspect 2"));
    for args in [&[][..], &["--journal", ":memory:"][..]] {
        let unrecorded = run(args);
        assert!(!unrecorded.contains("recorded: run"), "{unrecorded}");
    }
}

#[test]
fn fence_fix_readable_without_markdown() {
    let temp = TempDir::new().unwrap();
    let prompt = temp.path().join("broken.md");
    fs::write(
        &prompt,
        "---\nname: broken\ndescription: Repair\nrunvil: 0\n---\n\n## Test\n\n````Lua\nreturn 'fixed'\n````\n",
    )
    .unwrap();
    let check = |extra: &[&str]| {
        let output = bin()
            .current_dir(temp.path())
            .args(["broken.md", "--check"])
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        String::from_utf8(output.stderr).unwrap()
    };
    let text = check(&[]);
    let diag: Value = serde_json::from_str(&check(&["--error-format", "json"])).unwrap();
    assert_eq!(diag["code"], "prompt.fence_invalid");
    let fix = diag["fix"].as_str().unwrap();
    assert!(text.contains(fix), "{text}");
    assert!(!fix.contains("````"), "{fix}");
    assert!(
        fix.contains("three backticks") && fix.contains("lua"),
        "{fix}"
    );
    assert!(fix.contains("runvil broken.md --check"), "{fix}");
}

#[test]
fn offline_structure_fix_distinguishes_missing_versions_from_bad_headings() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("main.md"),
        "---\nname: main\ndescription: Main\nrunvil: 0\nprompts: [note.md]\n---\n\n## Run\n\n```lua\nreturn execute('note.md', {})\n```\n",
    )
    .unwrap();
    fs::write(
        dir.join("note.md"),
        "---\nname: footer\ndescription: Footer\n---\n\n## Run\n\n```lua\nreturn 'done'\n```\n",
    )
    .unwrap();
    let diagnostic = |file: &str| {
        let run = |extra: &[&str]| {
            let output = bin()
                .current_dir(dir)
                .args([file, "--offline", "--no-keyring"])
                .args(extra)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2));
            String::from_utf8(output.stderr).unwrap()
        };
        let diag: Value = serde_json::from_str(&run(&["--error-format", "json"])).unwrap();
        assert_eq!(diag["code"], "prompt.structure_invalid");
        let text = run(&[]);
        assert!(text.contains(diag["fix"].as_str().unwrap()), "{text}");
        diag
    };
    for file in ["note.md", "main.md"] {
        let diag = diagnostic(file);
        assert_eq!(diag["facts"]["name"], "footer");
        assert!(diag["prose"].as_str().unwrap().contains("note.md"));
        let fix = diag["fix"].as_str().unwrap();
        assert!(fix.contains("runvil: 0") && fix.contains("footer"), "{fix}");
        assert!(
            !fix.contains("heading") && !fix.contains("main.md"),
            "{fix}"
        );
    }
    fs::write(
        dir.join("note.md"),
        "---\nname: footer\ndescription: Footer\nrunvil: 0\n---\n\n## Run\n\n## Run\n",
    )
    .unwrap();
    let diag = diagnostic("note.md");
    let fix = diag["fix"].as_str().unwrap();
    assert!(
        fix.contains("heading") && !fix.contains("runvil: 0"),
        "{fix}"
    );
}

#[test]
fn check_prompt_versions_match_offline_for_entry_and_all_links() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    for (name, child) in [("main", "middle"), ("middle", "note")] {
        fs::write(
            dir.join(format!("{name}.md")),
            format!("---\nname: {name}\ndescription: Parent\nrunvil: 0\nprompts: [{child}.md]\n---\n\n## Run\n\nNo calls.\n"),
        )
        .unwrap();
    }
    for (version, code) in [
        ("", "prompt.structure_invalid"),
        ("runvil: 1\n", "prompt.unsupported_version"),
    ] {
        fs::write(
            dir.join("note.md"),
            format!("---\nname: footer\ndescription: Footer\n{version}---\n\n## Run\n\nHello.\n"),
        )
        .unwrap();
        for entry in ["note.md", "middle.md", "main.md"] {
            let diagnostic = |mode: &str| {
                let mut command = bin();
                command.current_dir(dir).env_remove("RUNVIL_JOURNAL");
                if mode == "--check" {
                    command.env("RUNVIL_JOURNAL", "check.db");
                }
                let output = command
                    .args([entry, mode, "--no-keyring", "--error-format", "json"])
                    .output()
                    .unwrap();
                assert_eq!(output.status.code(), Some(2), "{entry} {mode}: {output:?}");
                assert!(output.stdout.is_empty());
                assert!(!dir.join("check.db").exists());
                serde_json::from_slice::<Value>(&output.stderr).unwrap()
            };
            let offline = diagnostic("--offline");
            let check = diagnostic("--check");
            assert_eq!(check["code"], code);
            assert_eq!(check["facts"]["name"], "footer");
            assert_eq!(check["facts"]["path"], "note.md");
            assert!(check["prose"].as_str().unwrap().contains("note.md"));
            assert!(check["fix"].as_str().unwrap().contains("runvil: 0"));
            assert!(check["facts"].get("installed_packs").is_none());
            if !version.is_empty() {
                assert_eq!(check["line"], 4);
                assert_eq!(offline["line"], 4);
            }
            for field in ["code", "message", "fix"] {
                assert_eq!(check[field], offline[field]);
            }
        }
    }
}

#[test]
fn check_broken_lua_prompt_reports_location_fix_and_json_format() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let prompt = dir.join("broken.md");
    fs::write(
        &prompt,
        "---\nname: broken\ndescription: Broken lua\nrunvil: 0\n---\n\n## Validate\n\n```lua\nif x == then return end\n```\n",
    )
    .unwrap();

    let text_out = bin().arg(&prompt).arg("--check").output().unwrap();
    assert_eq!(text_out.status.code(), Some(2));
    assert_eq!(String::from_utf8(text_out.stdout).unwrap(), "");
    let stderr = String::from_utf8(text_out.stderr).unwrap();
    assert!(stderr.contains("error[lua.compile]:"), "{stderr}");
    assert!(stderr.contains("--> "), "{stderr}");
    assert!(stderr.contains("= prose:"), "{stderr}");
    assert!(stderr.contains("= fix:"), "{stderr}");

    let json_out = bin()
        .arg(&prompt)
        .arg("--check")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(2));
    assert_eq!(String::from_utf8(json_out.stdout).unwrap(), "");
    let diag = serde_json::from_str::<Value>(&String::from_utf8(json_out.stderr).unwrap()).unwrap();
    assert_eq!(diag["code"], json!("lua.compile"));
    assert_eq!(diag["file"], json!(prompt.to_string_lossy()));
    assert!(diag["line"].as_u64().unwrap() >= 1);
    assert!(diag["column"].as_u64().unwrap() >= 1);
    assert!(!diag["prose"].as_str().unwrap().is_empty());
    assert!(!diag["fix"].as_str().unwrap().is_empty());
}

#[test]
fn check_and_run_multi_file_includes_and_missing_include_diagnostic() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let entry_dir = dir.join("entry");
    let shared_dir = dir.join("shared");
    fs::create_dir_all(&entry_dir).unwrap();
    fs::create_dir_all(&shared_dir).unwrap();

    let main_prompt = entry_dir.join("main.md");
    fs::write(
        &main_prompt,
        "---\nname: main\ndescription: Main\nrunvil: 0\nprompts: [worker.md]\n---\n\n## Run\n\n```lua\nreturn execute('worker.md', { text = args.text })\n```\n",
    )
    .unwrap();

    let missing = bin()
        .arg(&main_prompt)
        .arg("--check")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2));
    let missing_diag =
        serde_json::from_str::<Value>(&String::from_utf8(missing.stderr).unwrap()).unwrap();
    assert_eq!(missing_diag["code"], json!("prompt.missing_include"));
    assert!(!missing_diag["prose"].as_str().unwrap().is_empty());
    assert!(missing_diag["facts"]["searched"].is_string());

    fs::write(
        shared_dir.join("worker.md"),
        "---\nname: worker\ndescription: Worker\nrunvil: 0\n---\n\n## Answer\n\n```lua\nreturn 'Hello ' .. args.text\n```\n",
    )
    .unwrap();

    let ok_check = bin()
        .arg(&main_prompt)
        .arg("--include-dir")
        .arg(&shared_dir)
        .arg("--check")
        .output()
        .unwrap();
    assert_eq!(ok_check.status.code(), Some(0));
    assert_eq!(String::from_utf8(ok_check.stdout).unwrap(), "");
    assert_eq!(
        String::from_utf8(ok_check.stderr).unwrap().trim(),
        "ok: main.md (1 included prompt, 7 plugins loaded)"
    );

    let ok_run = bin()
        .arg(&main_prompt)
        .arg("--include-dir")
        .arg(&shared_dir)
        .arg("--input")
        .arg("Alphabet Inc.")
        .arg("--offline")
        .output()
        .unwrap();
    assert_eq!(ok_run.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(ok_run.stdout).unwrap(),
        "Hello Alphabet Inc.\n"
    );
    assert_eq!(String::from_utf8(ok_run.stderr).unwrap(), "");
}

#[test]
fn supports_stdin_json_atomic_output_and_redacted_trace() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let prompt = dir.join("echo.md");
    fs::write(
        &prompt,
        "---\nname: echo\ndescription: Echo\nrunvil: 0\nargs:\n  type: object\n  properties:\n    company: { type: string }\n    note: { type: string }\n  required: [company, note]\n---\n\n## Run\n\n```lua\nlog('checking ' .. args.note)\nreturn '# ' .. args.company\n```\n",
    )
    .unwrap();

    let trace_path = dir.join("trace.jsonl");
    let output_path = dir.join("report.md");
    let dummy_secret = "private-provider-token-999988887777";

    let mut child = bin()
        .arg(&prompt)
        .arg("--input-file")
        .arg("-")
        .arg("-o")
        .arg(&output_path)
        .arg("--trace")
        .arg(&trace_path)
        .arg("--offline")
        .env("OPENAI_API_KEY", dummy_secret)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(
            format!(r#"{{"company":"Alphabet Inc.","note":"key {dummy_secret}, Bearer sk-live-secret-token-999988887777"}}"#).as_bytes(),
        )
        .unwrap();

    let result = child.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(String::from_utf8(result.stdout).unwrap(), "");
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert_eq!(stderr, "");
    assert_eq!(fs::read_to_string(&output_path).unwrap(), "# Alphabet Inc.");

    let trace_text = fs::read_to_string(&trace_path).unwrap();
    assert!(!trace_text.contains(dummy_secret), "{trace_text}");
    assert!(!trace_text.contains("sk-live-secret-token"), "{trace_text}");
    let records = trace_text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let start = records.iter().find(|r| r["kind"] == "run_start").unwrap();
    assert_eq!(start["payload"]["offline"], true);
    assert_eq!(start["payload"].get("model_origin"), Some(&Value::Null));
    assert!(records.iter().any(|r| r["kind"] == json!("lua_step")));
    assert_eq!(records.last().unwrap()["kind"], json!("run_end"));
    assert_eq!(
        records.last().unwrap()["payload"]["status"],
        json!("succeeded")
    );

    let stderr_trace = bin()
        .arg(&prompt)
        .arg("--input")
        .arg(r#"{"company":"Acme","note":"plain"}"#)
        .arg("--trace")
        .arg("--offline")
        .output()
        .unwrap();
    assert_eq!(stderr_trace.status.code(), Some(0));
    assert_eq!(String::from_utf8(stderr_trace.stdout).unwrap(), "# Acme\n");
    let stderr_lines = String::from_utf8(stderr_trace.stderr)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(stderr_lines.last().unwrap()["kind"], json!("run_end"));
}

#[test]
fn plugin_allowlist_and_plugin_load_failures_enforce_exit_codes() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let empty_plugins = dir.join("empty-plugins");
    fs::create_dir_all(&empty_plugins).unwrap();

    let bash_prompt = dir.join("uses_bash.md");
    fs::write(
        &bash_prompt,
        "---\nname: uses_bash\ndescription: Uses bash\nrunvil: 0\nuses: [bash]\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
    )
    .unwrap();

    let isolated = bin()
        .arg(&bash_prompt)
        .arg("--plugins-dir")
        .arg(&empty_plugins)
        .arg("--no-default-plugins")
        .arg("--check")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(isolated.status.code(), Some(2));
    let isolated_diag =
        serde_json::from_str::<Value>(&String::from_utf8(isolated.stderr).unwrap()).unwrap();
    assert_eq!(isolated_diag["code"], json!("prompt.requirements_unmet"));
    assert_eq!(
        isolated_diag["facts"]["installed_packs"],
        json!(["runvil/subagents", "runvil/user"])
    );
    assert_eq!(
        isolated_diag["facts"]["searched_plugin_dirs"],
        json!([empty_plugins.to_string_lossy()])
    );

    let bad_plugin = bin()
        .arg(&bash_prompt)
        .arg("--plugin")
        .arg(dir.join("nonexistent.so"))
        .arg("--check")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(bad_plugin.status.code(), Some(5));
    let bad_diag =
        serde_json::from_str::<Value>(&String::from_utf8(bad_plugin.stderr).unwrap()).unwrap();
    assert_eq!(bad_diag["code"], json!("plugin.load_failed"));

    let prompt_dir_plugin = dir.join(format!("broken.{}", env::consts::DLL_EXTENSION));
    fs::write(&prompt_dir_plugin, b"not a shared library").unwrap();
    let discovered_broken = bin()
        .arg(&bash_prompt)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .arg("--check")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    // Prompt directories do not participate in native Plugin discovery.
    assert_eq!(discovered_broken.status.code(), Some(2));
    let diag: Value = serde_json::from_slice(&discovered_broken.stderr).unwrap();
    assert_eq!(diag["code"], "prompt.requirements_unmet");
    let explicit = bin()
        .arg(&bash_prompt)
        .arg("--plugin")
        .arg(&prompt_dir_plugin)
        .arg("--check")
        .output()
        .unwrap();
    assert_eq!(explicit.status.code(), Some(5));
}

#[test]
fn offline_prompt_uses_urls_canonical_and_dedup() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let prompt = dir.join("urls_ops.md");

    fs::write(
        &prompt,
        concat!(
            "---\n",
            "name: urls_ops\n",
            "description: Exercise urls.canonical and urls.dedup in offline mode\n",
            "runvil: 0\n",
            "uses: [urls]\n",
            "---\n\n",
            "## Run\n\n",
            "```lua\n",
            "local c1 = assert(urls.canonical('HTTPS://ExAmPlE.com:443/a/b/../c?utm_source=news&fbclid=1&keep=yes&mc_eid=9#frag'))\n",
            "assert(c1 == 'https://example.com/a/c?keep=yes', c1)\n",
            "local c2 = assert(urls.canonical('http://EXAMPLE.COM:80#top'))\n",
            "assert(c2 == 'http://example.com/', c2)\n",
            "local bad, bad_err = urls.canonical('http://[::1')\n",
            "assert(bad == nil and type(bad_err) == 'string')\n",
            "\n",
            "local d1 = assert(urls.dedup({\n",
            "  'https://Example.com',\n",
            "  'https://example.com:443/?utm_medium=cpc&srsltid=2#sec',\n",
            "  'https://example.com/docs?id=1&gclid=abc',\n",
            "  'http://example.com:8080/docs?id=1',\n",
            "}))\n",
            "local d2 = assert(urls.dedup({\n",
            "  'https://Example.com/#a',\n",
            "  'https://example.com/#a',\n",
            "  'https://example.com/#b',\n",
            "}, false))\n",
            "local d3 = assert(urls.dedup({\n",
            "  'https://example.com',\n",
            "  'http://[::1',\n",
            "  'https://EXAMPLE.com/',\n",
            "}, { canonicalize = true, drop_invalid = true }))\n",
            "local d_bad, d_err = urls.dedup({ 'https://example.com', 'http://[::1' }, { canonicalize = true, drop_invalid = false })\n",
            "assert(d_bad == nil and d_err:find('index 2', 1, true) ~= nil, tostring(d_err))\n",
            "assert(urls.is_public_web('https://www.sec.gov/Archives/edgar') == true)\n",
            "assert(urls.is_public_web('http://169.254.169.254/latest/meta-data/') == false)\n",
            "assert(urls.is_public_web('https://0177.0.0.1/') == false)\n",
            "assert(urls.is_public_web('https://intranet.local/') == false)\n",
            "local d4 = assert(urls.dedup({\n",
            "  'https://www.sec.gov/edgar?utm_source=x#top',\n",
            "  'http://127.0.0.1:8080/admin',\n",
            "  'https://intranet.local/secret',\n",
            "  'https://WWW.SEC.GOV:443/edgar',\n",
            "}, { canonicalize = true, public_only = true, drop_invalid = true }))\n",
            "assert(#d4 == 1 and d4[1] == 'https://www.sec.gov/edgar', table.concat(d4, ','))\n",
            "return table.concat(d1, ',') .. '|' .. table.concat(d2, ',') .. '|' .. table.concat(d3, ',')\n",
            "```\n",
        ),
    )
    .unwrap();

    let out = bin()
        .arg(&prompt)
        .arg("--offline")
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(stderr, "");
    assert_eq!(
        stdout,
        "https://example.com/,https://example.com/docs?id=1,http://example.com:8080/docs?id=1|https://example.com/#a,https://example.com/#b|https://example.com/\n"
    );
}

#[test]
fn offline_prompt_uses_lexical_prelude() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let prompt = dir.join("lexical_ops.md");

    fs::write(
        &prompt,
        concat!(
            "---\n",
            "name: lexical_ops\n",
            "description: Exercise runvil/lexical prelude in offline mode\n",
            "runvil: 0\n",
            "uses: [lexical]\n",
            "---\n\n",
            "## Run\n\n",
            "```lua\n",
            "local norm = lexical.normalize('  René\u{2014}2026  ', { ascii_fold = true })\n",
            "assert(norm == 'Rene - 2026', norm)\n",
            "local fh = lexical.fuzzy_match('René F. Rivera', { 'Harry Bott', 'René Ferdinand Rivera Morell' }, { threshold = 0.7 })\n",
            "assert(#fh == 1 and fh[1].index == 2)\n",
            "local chunks = lexical.chunk('First sentence here. Second sentence here.\\n\\nThird paragraph.', { max_chars = 45 })\n",
            "assert(#chunks == 2)\n",
            "local bm = lexical.bm25('990-PF Louis Tatta', {\n",
            "  'IRS Form 990-PF reports revenue.',\n",
            "  'IRS Form 990-PF reports Louis Tatta compensation.',\n",
            "})\n",
            "assert(bm[1].index == 2)\n",
            "local ex = lexical.excerpt('Apache compiler', {\n",
            "  'EDG builds compiler front ends.',\n",
            "  'Unrelated lunch menu.',\n",
            "  'EDG released its compiler under Apache 2.0.',\n",
            "}, { max_chars = 200 })\n",
            "assert(ex:find('...', 1, true) ~= nil and ex:find('lunch', 1, true) == nil)\n",
            "local docs = {\n",
            "  'The C++ Alliance (EIN 82-2439331) files Form 990-PF as a private operating foundation.',\n",
            "  'Edison Design Group released its compiler under Apache 2.0 on September 30, 2026.',\n",
            "  'IRS Form 990-PF for EIN 82-2439331 lists The C++ Alliance as a private operating foundation.',\n",
            "}\n",
            "local pairs_found = lexical.similar_pairs(docs, { threshold = 0.25 })\n",
            "assert(#pairs_found == 1 and pairs_found[1].i == 1 and pairs_found[1].j == 3)\n",
            "local clusters = lexical.cluster(docs, { threshold = 0.25 })\n",
            "return norm .. '|' .. json.encode(clusters)\n",
            "```\n",
        ),
    )
    .unwrap();

    let out = bin()
        .arg(&prompt)
        .arg("--offline")
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(stderr, "");
    assert_eq!(stdout, "Rene - 2026|[[1,3]]\n");
}

#[test]
fn help_model_and_doc_subcommand_render_index_full_and_subsets() {
    let model = bin().arg("--help-model").output().unwrap();
    let model_out = String::from_utf8(model.stdout).unwrap();
    let model_err = String::from_utf8(model.stderr).unwrap();
    assert_eq!(model.status.code(), Some(0), "{model_err}");
    let pages = runvil_help_pages::embedded();
    let card = &pages.get("agent/model-card").unwrap().body;
    assert!(model_out.starts_with(card));
    assert!(model_out[card.len()..].starts_with(&pages.get("index").unwrap().body));

    let index = bin()
        .args(["doc", "--no-user-plugins", "--no-system-plugins"])
        .output()
        .unwrap();
    assert_eq!(index.status.code(), Some(0));
    let index_out = String::from_utf8(index.stdout).unwrap();
    for key in ["manual", "reference", "guide", "plugins", "agent"] {
        assert!(index_out.contains(&format!("`{key}`")), "{key}");
    }
    let plugins = bin()
        .args(["doc", "plugins", "--no-user-plugins", "--no-system-plugins"])
        .output()
        .unwrap();
    assert!(plugins.status.success());
    let cards = String::from_utf8(plugins.stdout).unwrap();
    for id in ["std", "urls", "lexical", "web"] {
        assert!(cards.contains(&format!("`uses: [{id}]`")));
    }

    let subset = bin()
        .args([
            "doc",
            "manual",
            "reference/tools",
            "reference/var",
            "urls",
            "std/read",
            "--no-user-plugins",
            "--no-system-plugins",
        ])
        .output()
        .unwrap();
    assert_eq!(subset.status.code(), Some(0));
    let subset_out = String::from_utf8(subset.stdout).unwrap();
    for key in ["manual", "reference/tools", "reference/var"] {
        assert!(subset_out.contains(&pages.get(key).unwrap().body), "{key}");
    }
    assert!(subset_out.contains("tools.offer"));
    assert!(subset_out.contains("# `runvil/urls` (`uses: [urls]`)"));
    assert!(subset_out.contains("urls.parse"));
    assert!(subset_out.contains("# `std/read` (wire name: `Read`)"));
    assert!(subset_out.contains("\"required\""));

    let engine_dedup = bin()
        .args([
            "doc",
            "reference/var",
            "engine",
            "--no-user-plugins",
            "--no-system-plugins",
        ])
        .output()
        .unwrap();
    assert_eq!(engine_dedup.status.code(), Some(0));
    let engine_dedup_out = String::from_utf8(engine_dedup.stdout).unwrap();
    assert!(engine_dedup_out.contains("## `manual`"));
    assert_eq!(engine_dedup_out.matches("## `reference/var`").count(), 1);
    assert!(!engine_dedup_out.starts_with(&pages.get("reference/var").unwrap().body));

    let full = bin()
        .args(["doc", "all", "--no-user-plugins", "--no-system-plugins"])
        .output()
        .unwrap();
    assert_eq!(full.status.code(), Some(0));
    let full_out = String::from_utf8(full.stdout).unwrap();
    assert!(full_out.contains("tools.offer"));
    assert!(full_out.contains("lexical.bm25"));
    assert!(full_out.contains("`web/fetch`"));
    assert!(full_out.contains("`web/search`"));
    assert!(full_out.contains(&pages.get("agent/cli").unwrap().body));

    for unknown in ["no-such-scope", "reference/no-such-global"] {
        let bad = bin()
            .args(["doc", unknown, "--no-user-plugins", "--no-system-plugins"])
            .output()
            .unwrap();
        assert_eq!(bad.status.code(), Some(2));
        let bad_err = String::from_utf8(bad.stderr).unwrap();
        assert!(bad_err.contains(unknown));
    }
}

#[test]
fn help_accepts_guessed_workflows_and_preserves_real_command_help() {
    for (words, topic) in [
        (&["greeting"][..], "quickstart"),
        (&["pause"][..], "replay"),
        (&["runvil_step"][..], "replay"),
        (&["lost", "reply"][..], "jobs"),
        (&["reconnect"][..], "jobs"),
        (&["receipt"][..], "jobs"),
        (&["mcp-tasks"][..], "mcp-server"),
    ] {
        let guess = bin().arg("help").args(words).output().unwrap();
        let reference = bin().args(["doc", topic]).output().unwrap();
        assert!(
            guess.status.success() && reference.status.success(),
            "{words:?}"
        );
        assert_eq!(guess.stdout, reference.stdout, "{words:?}");
    }
    let nested = bin().args(["help", "daemon", "replay"]).output().unwrap();
    assert!(nested.status.success());
    assert!(
        String::from_utf8(nested.stdout)
            .unwrap()
            .contains("--until-record")
    );
}

#[test]
fn workspace_concurrency_uses_the_lower_explicit_ceiling() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("main.md"),
        "---\nrunvil: 0\nname: test\ndescription: Test\n---\n\n## Run\n\n```lua\nreturn tostring(tasks.concurrency())\n```\n",
    )
    .unwrap();
    for (manifest, args, expected) in [
        ("", &[][..], "8"),
        ("", &["--max-concurrency", "12"], "12"),
        ("max_concurrency = 20", &[], "20"),
        ("max_concurrency = 20", &["--max-concurrency", "12"], "12"),
        ("max_concurrency = 3", &["--max-concurrency", "12"], "3"),
    ] {
        fs::write(dir.path().join("runvil.toml"), manifest).unwrap();
        let output = bin()
            .current_dir(dir.path())
            .env_remove("RUNVIL_JOURNAL")
            .args(["--workspace", ".", "main.md", "--offline", "--no-keyring"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
    }
}

#[test]
fn workspace_grants_apply_to_the_selected_project_and_never_the_prompt_directory() {
    let dir = TempDir::new().unwrap();
    let prompts = dir.path().join("prompts");
    let project = dir.path().join("project");
    fs::create_dir(&prompts).unwrap();
    for sub in ["src", "logs", "hidden"] {
        fs::create_dir_all(project.join(sub)).unwrap();
    }
    fs::write(project.join("src/in.txt"), "original").unwrap();
    fs::write(project.join("hidden/other.txt"), "other").unwrap();
    fs::write(
        prompts.join("runvil.toml"),
        r#"
[plugins]
enable = ["std"]
[files]
read = ["src"]
write = ["logs"]
"#,
    )
    .unwrap();
    let run = |script: &str| {
        let text = format!(
            "---\nrunvil: 0\nname: test\ndescription: Test grants\nuses: [std]\n---\n\n## Run\n\n```lua\n{script}\n```\n"
        );
        fs::write(prompts.join("main.md"), text).unwrap();
        bin()
            .current_dir(dir.path())
            .env_remove("RUNVIL_JOURNAL")
            .args([
                "--workspace",
                "prompts",
                "main.md",
                "--offline",
                "--no-keyring",
                "--workdir",
            ])
            .arg(&project)
            .output()
            .unwrap()
    };
    let result = run(
        "local text = tools.call('std/read', {path = '/src/in.txt'})\nreturn tools.call('std/write', {path = '/logs/out.txt', contents = text})",
    );
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        fs::read_to_string(project.join("logs/out.txt")).unwrap(),
        "original"
    );
    assert!(!prompts.join("logs/out.txt").exists());
    fs::write(project.join("src/main.rs"), "// TODO allowed").unwrap();
    fs::write(project.join("src/notes.txt"), "TODO excluded").unwrap();
    fs::write(project.join("hidden/private.rs"), "// TODO private").unwrap();
    let search = run("return tools.call('std/grep', {path='/src', pattern='TODO', glob='*.rs'})");
    assert!(search.status.success(), "{search:?}");
    let matches = String::from_utf8(search.stdout).unwrap();
    assert!(matches.contains("/src/main.rs"), "{matches}");
    assert!(matches.contains("1:// TODO allowed"), "{matches}");
    assert_eq!(matches.matches("TODO").count(), 1, "{matches}");
    for script in [
        "return tools.call('std/grep', {path='/hidden', pattern='TODO', glob='*.rs'})",
        "return tools.call('std/write', {path='/src/in.txt', contents='forbidden'})",
        "return tools.call('std/read', {path='/hidden/other.txt'})",
    ] {
        let denied = run(script);
        assert!(!denied.status.success());
        assert!(
            String::from_utf8_lossy(&denied.stderr).contains("outside workspace file grants"),
            "{denied:?}"
        );
    }
    assert_eq!(
        fs::read_to_string(project.join("src/in.txt")).unwrap(),
        "original"
    );
}

#[test]
fn workspace_and_stdin_usage_errors_are_json() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("runvil.toml"), "[").unwrap();
    for (args, code) in [
        (
            &["--workspace", ".", "main.md"][..],
            "cli.workspace_invalid",
        ),
        (&["-"][..], "cli.usage"),
    ] {
        let mut child = bin()
            .current_dir(dir.path())
            .args(["--offline", "--no-keyring", "--error-format", "json"])
            .args(args)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if args == ["-"] {
            child.stdin.take().unwrap().write_all(&[0xff]).unwrap();
        }
        let output = child.wait_with_output().unwrap();
        let diag: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(2), "{diag}");
        assert!(diag.to_string().contains(code), "{diag}");
    }
}

const INLINE_GREET_MARKDOWN: &str = concat!(
    "---\n",
    "name: inline_greet\n",
    "description: Inline source test\n",
    "runvil: 0\n",
    "---\n\n",
    "## Greet\n\n",
    "Hello {{args.text}}\n\n",
    "```lua\n",
    "return prose\n",
    "```\n",
);

#[test]
fn inline_source_runs_and_checks() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let broken_lua = concat!(
        "---\n",
        "name: broken_inline\n",
        "description: Broken inline Lua\n",
        "runvil: 0\n",
        "---\n\n",
        "## Fail\n\n",
        "```lua\n",
        "if x == then return end\n",
        "```\n",
    );

    let run_out = bin()
        .current_dir(dir)
        .env_remove("RUNVIL_JOURNAL")
        .args([
            "--source",
            INLINE_GREET_MARKDOWN,
            "--input",
            "World",
            "--offline",
            "--no-keyring",
        ])
        .output()
        .unwrap();
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_eq!(String::from_utf8(run_out.stdout).unwrap(), "Hello World\n");
    assert_eq!(String::from_utf8(run_out.stderr).unwrap(), "");

    let ok_check = bin()
        .current_dir(dir)
        .args(["--check", "--source", INLINE_GREET_MARKDOWN, "--no-keyring"])
        .output()
        .unwrap();
    assert_eq!(ok_check.status.code(), Some(0));
    assert_eq!(String::from_utf8(ok_check.stdout).unwrap(), "");
    assert!(
        String::from_utf8(ok_check.stderr)
            .unwrap()
            .contains("ok: inline.md"),
    );

    let bad_check = bin()
        .current_dir(dir)
        .args([
            "--check",
            "--source",
            broken_lua,
            "--no-keyring",
            "--error-format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_check.status.code(), Some(2));
    assert!(bad_check.stdout.is_empty());
    let bad_diag: Value = serde_json::from_slice(&bad_check.stderr).unwrap();
    assert_eq!(bad_diag["code"], "lua.compile");

    let missing_version = "---\nname: noversion\ndescription: Missing version\n---\n\nHi\n";
    let bad_md = bin()
        .current_dir(dir)
        .args([
            "--check",
            "--source",
            missing_version,
            "--no-keyring",
            "--error-format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_md.status.code(), Some(2));
    let bad_md_diag: Value = serde_json::from_slice(&bad_md.stderr).unwrap();
    assert_eq!(bad_md_diag["code"], "prompt.structure_invalid");
}

#[test]
fn piped_stdin_prompts_run_and_check() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();

    let mut stdin_run = bin()
        .current_dir(dir)
        .env_remove("RUNVIL_JOURNAL")
        .args(["-", "--input", "Ada", "--offline", "--no-keyring"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    stdin_run
        .stdin
        .take()
        .unwrap()
        .write_all(INLINE_GREET_MARKDOWN.as_bytes())
        .unwrap();
    let stdin_run_out = stdin_run.wait_with_output().unwrap();
    assert_eq!(
        stdin_run_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&stdin_run_out.stderr)
    );
    assert_eq!(
        String::from_utf8(stdin_run_out.stdout).unwrap(),
        "Hello Ada\n"
    );

    let mut stdin_check = bin()
        .current_dir(dir)
        .args(["--source", "-", "--check", "--no-keyring"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    stdin_check
        .stdin
        .take()
        .unwrap()
        .write_all(INLINE_GREET_MARKDOWN.as_bytes())
        .unwrap();
    let stdin_check_out = stdin_check.wait_with_output().unwrap();
    assert_eq!(
        stdin_check_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&stdin_check_out.stderr)
    );
    assert!(
        String::from_utf8(stdin_check_out.stderr)
            .unwrap()
            .contains("ok: inline.md"),
    );

    let mut source_with_stdin_input = bin()
        .current_dir(dir)
        .env_remove("RUNVIL_JOURNAL")
        .args([
            "--source",
            INLINE_GREET_MARKDOWN,
            "--input-file",
            "-",
            "--offline",
            "--no-keyring",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    source_with_stdin_input
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"text":"Piped"}"#)
        .unwrap();
    let source_with_stdin_out = source_with_stdin_input.wait_with_output().unwrap();
    assert_eq!(
        source_with_stdin_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&source_with_stdin_out.stderr)
    );
    assert_eq!(
        String::from_utf8(source_with_stdin_out.stdout).unwrap(),
        "Hello Piped\n"
    );
}

#[test]
fn inline_and_stdin_prompts_archive_sources_in_journal() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let journal = dir.join("inline.db");

    let recorded_inline = bin()
        .current_dir(dir)
        .env_remove("RUNVIL_JOURNAL")
        .args([
            "--source",
            INLINE_GREET_MARKDOWN,
            "--input",
            "ArchiveOne",
            "--offline",
            "--no-keyring",
            "--journal",
        ])
        .arg(&journal)
        .output()
        .unwrap();
    assert_eq!(
        recorded_inline.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&recorded_inline.stderr)
    );

    let mut recorded_stdin = bin()
        .current_dir(dir)
        .env_remove("RUNVIL_JOURNAL")
        .args([
            "-",
            "--input",
            "ArchiveTwo",
            "--offline",
            "--no-keyring",
            "--journal",
        ])
        .arg(&journal)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    recorded_stdin
        .stdin
        .take()
        .unwrap()
        .write_all(INLINE_GREET_MARKDOWN.as_bytes())
        .unwrap();
    let recorded_stdin_out = recorded_stdin.wait_with_output().unwrap();
    assert_eq!(
        recorded_stdin_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&recorded_stdin_out.stderr)
    );

    for run_id in ["1", "2"] {
        let inspect_sources = bin()
            .current_dir(dir)
            .args(["inspect", run_id, "--journal"])
            .arg(&journal)
            .args(["--sources"])
            .output()
            .unwrap();
        assert_eq!(
            inspect_sources.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&inspect_sources.stderr)
        );
        let sources_text = String::from_utf8(inspect_sources.stdout).unwrap();
        assert!(sources_text.contains("inline.md"), "{sources_text}");
        assert!(
            sources_text.contains("name: inline_greet"),
            "{sources_text}"
        );

        let inspect_json = bin()
            .current_dir(dir)
            .args(["inspect", run_id, "--journal"])
            .arg(&journal)
            .args(["--source", "inline.md", "--json"])
            .output()
            .unwrap();
        assert_eq!(
            inspect_json.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&inspect_json.stderr)
        );
        let body: Value = serde_json::from_slice(&inspect_json.stdout).unwrap();
        assert!(
            body["sources"]["inline.md"]
                .as_str()
                .unwrap()
                .contains("name: inline_greet"),
            "{body}"
        );
    }
}

#[test]
fn source_and_stdin_conflicts_fail_fast_without_reading_stdin() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let markdown = "---\nname: conflict\ndescription: Conflict\nrunvil: 0\n---\n\nHi\n";

    let conflict_cases: &[&[&str]] = &[
        &["prompt.md", "--source", markdown],
        &["--prompt", "prompt.md", "--source", markdown],
        &["--source", markdown, "--workspace", "."],
        &["--source", markdown, "--include-dir", "."],
        &["-", "--workspace", "."],
        &["-", "--include-dir", "."],
        &["--source", "-", "--workspace", "."],
        &["--source", "-", "--include-dir", "."],
        &["-", "--input-file", "-"],
        &["--source", "-", "--input-file", "-"],
    ];

    for args in conflict_cases {
        // Text mode
        let text_out = bin()
            .current_dir(dir)
            .args(args.iter().copied())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(text_out.status.code(), Some(2), "text for {args:?}");
        assert!(text_out.stdout.is_empty(), "text stdout for {args:?}");
        let stderr = String::from_utf8(text_out.stderr).unwrap();
        assert!(stderr.contains("error[cli.usage]:"), "{args:?}: {stderr}");

        // JSON mode with an OPEN stdin pipe to prove conflict checks run before reading stdin
        let mut child = bin()
            .current_dir(dir)
            .args(args.iter().copied())
            .args(["--error-format", "json"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Hold stdin open so any attempt to read stdin would hang.
        let keep_stdin_open = child.stdin.take().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "process hung waiting on stdin for {args:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        drop(keep_stdin_open);
        let output = child.wait_with_output().unwrap();
        assert_eq!(status.code(), Some(2), "json for {args:?}");
        assert!(output.stdout.is_empty(), "json stdout for {args:?}");
        let diag: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(diag["code"], "cli.usage", "json for {args:?}: {diag}");
    }
}

const MOCK_ASSISTANT_RS: &str = r#"
use std::env;
use std::io::{self, Read, Write};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut stdin_text = String::new();
    if args.iter().any(|arg| arg == "-") {
        let _ = io::stdin().read_to_string(&mut stdin_text);
    }
    let _ = writeln!(io::stderr(), "mock-stderr:{}", args.len());
    let _ = writeln!(io::stdout(), "ARGS={args:?}");
    if !stdin_text.is_empty() {
        let _ = writeln!(io::stdout(), "STDIN={stdin_text}");
    }
    let code = env::var("MOCK_ASSISTANT_EXIT")
        .ok()
        .and_then(|raw| raw.parse::<u8>().ok())
        .unwrap_or(0);
    ExitCode::from(code)
}
"#;

fn compile_mock_assistant(dir: &std::path::Path) -> std::path::PathBuf {
    let src = dir.join("mock_assistant.rs");
    let bin_name = if cfg!(windows) {
        "rv-assistant.exe"
    } else {
        "rv-assistant"
    };
    let out = dir.join(bin_name);
    fs::write(&src, MOCK_ASSISTANT_RS).unwrap();
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| std::ffi::OsString::from("rustc"));
    let compiled = std::process::Command::new(rustc)
        .args(["--edition", "2021"])
        .arg(&src)
        .arg("-o")
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "rustc failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    out
}

#[test]
fn exec_passthrough_forwards_args_streams_and_exit_codes() {
    let temp = TempDir::new().unwrap();
    let mock = compile_mock_assistant(temp.path());

    // Exact arg forwarding, stdout/stderr separation, and exit code 0.
    let ok = bin()
        .env("RUNVIL_ASSISTANT_BIN", &mock)
        .args([
            "exec",
            "hello world",
            "--json",
            "-C",
            "repo",
            "-m",
            "gemini/gemini-2.5-flash",
            "-o",
            "last.txt",
        ])
        .output()
        .unwrap();
    assert_eq!(ok.status.code(), Some(0));
    let stdout = String::from_utf8(ok.stdout).unwrap();
    let stderr = String::from_utf8(ok.stderr).unwrap();
    assert_eq!(
        stdout.trim(),
        r#"ARGS=["exec", "hello world", "--json", "-C", "repo", "-m", "gemini/gemini-2.5-flash", "-o", "last.txt"]"#
    );
    assert_eq!(stderr.trim(), "mock-stderr:9");

    // Flags Clap would normally intercept (`-h`, `--help`, `-V`, `--version`,
    // `--trace`, `--error-format`, `resume --last`) pass through verbatim.
    for (cli_args, expected) in [
        (&["exec", "-h"][..], r#"ARGS=["exec", "-h"]"#),
        (&["exec", "--help"], r#"ARGS=["exec", "--help"]"#),
        (&["exec", "-V"], r#"ARGS=["exec", "-V"]"#),
        (&["exec", "--version"], r#"ARGS=["exec", "--version"]"#),
        (
            &["exec", "--trace", "x", "--error-format", "json"],
            r#"ARGS=["exec", "--trace", "x", "--error-format", "json"]"#,
        ),
        (
            &["exec", "resume", "--last", "Follow up"],
            r#"ARGS=["exec", "resume", "--last", "Follow up"]"#,
        ),
    ] {
        let out = bin()
            .env("RUNVIL_ASSISTANT_BIN", &mock)
            .args(cli_args.iter().copied())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{cli_args:?}");
        assert_eq!(
            String::from_utf8(out.stdout).unwrap().trim(),
            expected,
            "{cli_args:?}"
        );
    }

    // Exact non-zero exit code propagation.
    let failed = bin()
        .env("RUNVIL_ASSISTANT_BIN", &mock)
        .env("MOCK_ASSISTANT_EXIT", "42")
        .args(["exec", "trigger-failure"])
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(42));
    assert_eq!(
        String::from_utf8(failed.stdout).unwrap().trim(),
        r#"ARGS=["exec", "trigger-failure"]"#
    );

    // Piped stdin forwarding (`cat task | runvil exec -`).
    let mut piped = bin()
        .env("RUNVIL_ASSISTANT_BIN", &mock)
        .args(["exec", "-", "-C", "my-project", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    piped
        .stdin
        .take()
        .unwrap()
        .write_all(b"Fix clippy lint\n")
        .unwrap();
    let piped_out = piped.wait_with_output().unwrap();
    assert_eq!(piped_out.status.code(), Some(0));
    let piped_stdout = String::from_utf8(piped_out.stdout).unwrap();
    assert!(
        piped_stdout.contains(r#"ARGS=["exec", "-", "-C", "my-project", "--json"]"#),
        "{piped_stdout}"
    );
    assert!(
        piped_stdout.contains("STDIN=Fix clippy lint"),
        "{piped_stdout}"
    );
}

#[test]
fn exec_passthrough_resolves_path_and_reports_missing_binary() {
    let temp = TempDir::new().unwrap();
    let path_dir = temp.path().join("bin");
    let empty_dir = temp.path().join("empty");
    fs::create_dir_all(&path_dir).unwrap();
    fs::create_dir_all(&empty_dir).unwrap();
    let _mock = compile_mock_assistant(&path_dir);

    // PATH lookup resolves rv-assistant when RUNVIL_ASSISTANT_BIN is unset.
    let from_path = bin()
        .env_remove("RUNVIL_ASSISTANT_BIN")
        .env("PATH", &path_dir)
        .args(["exec", "from-path"])
        .output()
        .unwrap();
    assert_eq!(
        from_path.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&from_path.stderr)
    );
    assert_eq!(
        String::from_utf8(from_path.stdout).unwrap().trim(),
        r#"ARGS=["exec", "from-path"]"#
    );

    // Invalid RUNVIL_ASSISTANT_BIN fails fast without falling back to PATH.
    let invalid_env = bin()
        .env("RUNVIL_ASSISTANT_BIN", temp.path().join("does-not-exist"))
        .env("PATH", &path_dir)
        .args(["exec", "nope"])
        .output()
        .unwrap();
    assert_eq!(invalid_env.status.code(), Some(1));
    assert!(invalid_env.stdout.is_empty());
    let invalid_err = String::from_utf8(invalid_env.stderr).unwrap();
    assert!(
        invalid_err.contains("error[exec.missing_binary]:"),
        "{invalid_err}"
    );
    assert!(
        invalid_err.contains("RUNVIL_ASSISTANT_BIN"),
        "{invalid_err}"
    );

    // Missing everywhere emits actionable exec.missing_binary diagnostic.
    let missing = bin()
        .env_remove("RUNVIL_ASSISTANT_BIN")
        .env("PATH", &empty_dir)
        .args(["exec", "missing"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    let missing_err = String::from_utf8(missing.stderr).unwrap();
    assert!(
        missing_err.contains("error[exec.missing_binary]:"),
        "{missing_err}"
    );
    assert!(
        missing_err.contains("RUNVIL_ASSISTANT_BIN"),
        "{missing_err}"
    );
}

struct DescribeDaemon {
    child: Option<Child>,
    creds_dir: PathBuf,
    run_dir: PathBuf,
    disabled_cache: PathBuf,
}

impl DescribeDaemon {
    fn start(base: &Path) -> Self {
        let creds_dir = base.join("empty-creds");
        let run_dir = base.join("daemon-run");
        let disabled_cache = base.join("disabled-embeddings");
        fs::create_dir_all(&creds_dir).unwrap();
        fs::write(&disabled_cache, []).unwrap();

        let child = isolated_bin(&creds_dir)
            .env_remove("RUNVIL_NO_DAEMON")
            .env("RUNVIL_RUN_DIR", &run_dir)
            .env("RUNVIL_EMBEDDINGS_DIR", &disabled_cache)
            .args(["serve", "--port", "0", "--no-keyring"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let guard = Self {
            child: Some(child),
            creds_dir,
            run_dir,
            disabled_cache,
        };
        let daemon_file = guard.run_dir.join("daemon.json");
        let deadline = Instant::now() + Duration::from_secs(15);
        while !daemon_file.exists()
            || fs::read_to_string(&daemon_file)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| v["port"].as_u64())
                .is_none()
        {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for daemon.json"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        guard
    }

    fn call_json(&self, args: &[&str]) -> Value {
        let out = isolated_bin(&self.creds_dir)
            .env_remove("RUNVIL_NO_DAEMON")
            .env("RUNVIL_RUN_DIR", &self.run_dir)
            .env("RUNVIL_EMBEDDINGS_DIR", &self.disabled_cache)
            .arg("daemon")
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn stop(mut self) {
        let stop_out = isolated_bin(&self.creds_dir)
            .env_remove("RUNVIL_NO_DAEMON")
            .env("RUNVIL_RUN_DIR", &self.run_dir)
            .args(["service", "stop", "--json"])
            .output()
            .unwrap();
        assert_eq!(stop_out.status.code(), Some(0), "{stop_out:?}");
        if let Some(mut child) = self.child.take() {
            let status = child.wait().unwrap();
            assert!(status.success(), "{status}");
        }
    }
}

impl Drop for DescribeDaemon {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = isolated_bin(&self.creds_dir)
                .env_remove("RUNVIL_NO_DAEMON")
                .env("RUNVIL_RUN_DIR", &self.run_dir)
                .args(["service", "stop", "--json"])
                .output();
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn rewrite_entry_filename(mut sig: Value, from: &str, to: &str) -> Value {
    if sig["prompt"].as_str() == Some(from) {
        sig["prompt"] = json!(to);
    }
    if let Some(models) = sig["models"].as_object_mut() {
        for role in models.values_mut() {
            if let Some(locs) = role["locations"].as_array_mut() {
                for loc in locs {
                    if loc["file"].as_str() == Some(from) {
                        loc["file"] = json!(to);
                    }
                }
            }
        }
    }
    sig
}

fn assert_describe_conflict_exits_2_with_locations(base: &Path) {
    let conflict_dir = base.join("conflict-ws");
    fs::create_dir_all(&conflict_dir).unwrap();
    fs::write(
        conflict_dir.join("root.md"),
        concat!(
            "---\n",
            "name: conflict_root\n",
            "description: Root thinking requirement\n",
            "runvil: 0\n",
            "prompts: [child.md]\n",
            "models:\n",
            "  writer: { thinking: true }\n",
            "---\n\n## Run\n\n```lua\nreturn 'a'\n```\n",
        ),
    )
    .unwrap();
    fs::write(
        conflict_dir.join("child.md"),
        concat!(
            "---\n",
            "name: conflict_child\n",
            "description: Child thinking conflict\n",
            "runvil: 0\n",
            "models:\n",
            "  writer: { thinking: false }\n",
            "---\n\n## Sub\n\n```lua\nreturn 'b'\n```\n",
        ),
    )
    .unwrap();

    let out = isolated_bin(base)
        .args(["describe", "--workspace"])
        .arg(&conflict_dir)
        .args(["root.md", "--error-format", "json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(out.stdout.is_empty());
    let diag: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(diag["code"], "prompt.frontmatter_invalid", "{diag}");
    let msg = diag["message"].as_str().unwrap();
    assert!(msg.contains("root.md:7"), "{msg}");
    assert!(msg.contains("child.md:6"), "{msg}");
}

const DESCRIBE_MAIN_MD: &str = concat!(
    "---\n",
    "name: digest\n",
    "description: Static signature check without credentials or installed packs\n",
    "annotations:\n",
    "  readOnlyHint: true\n",
    "args:\n",
    "  type: object\n",
    "  properties:\n",
    "    topic:\n",
    "      type: string\n",
    "  required:\n",
    "    - topic\n",
    "---\n\n",
    "## Summarize\n\n",
    "```lua\n",
    "return args.topic\n",
    "```\n\n",
    "```yaml\n",
    "runvil: 0\n",
    "uses: [std, vendor/uninstalled_pack]\n",
    "models:\n",
    "  writer:\n",
    "    description: Draft digest.\n",
    "    min_context: 32768\n",
    "  judge:\n",
    "    description: Audit digest.\n",
    "    thinking: true\n",
    "    fallback: writer\n",
    "  reviewer: { requires: [vision] }\n",
    "  artist: { requires: [images, no-text] }\n",
    "  summarizer: { requires: [no-tools] }\n",
    "  optional: { requires: [no-text] }\n",
    "  all: { requires: [images, vision] }\n",
    "```\n",
);

#[test]
fn describe_matches_the_shipped_grade_example_even_with_a_linked_reviewer() {
    let pages = runvil_help_pages::embedded();
    let manual = &pages.get("manual/frontmatter").unwrap().body;
    let cli = &pages.get("agent/cli").unwrap().body;
    let header = manual
        .split_once("```yaml\n")
        .unwrap()
        .1
        .split_once("\n```")
        .unwrap()
        .0;
    let (role_yaml, instructions) = cli
        .split_once("```yaml\nmodels:\n")
        .unwrap()
        .1
        .split_once("\n```")
        .unwrap();
    assert!(header.contains(&format!("models:\n{role_yaml}\n")));
    let (_, result) = instructions
        .split_once("```sh\nrunvil describe grade.md\n```")
        .unwrap();
    let expected: Value = serde_json::from_str(
        result
            .split_once("```json\n")
            .unwrap()
            .1
            .split_once("\n```")
            .unwrap()
            .0,
    )
    .unwrap();
    let temp = TempDir::new().unwrap();
    let base = temp.path();
    let body = "\n\n## Review\n\n```lua\nerror('describe must not run Lua')\n```\n";
    fs::write(
        base.join("linked.md"),
        format!(
            "---\nname: linked\ndescription: Read a picture\nrunvil: 0\nmodels:\n  reviewer: {{ requires: [vision, no-tools] }}\n---{body}"
        ),
    )
    .unwrap();
    let linked = header.replace("models:\n", "prompts: [linked.md]\nmodels:\n");
    for source in [header, &linked] {
        fs::write(base.join("grade.md"), format!("{source}{body}")).unwrap();
        let out = isolated_bin(base)
            .current_dir(base)
            .args(["describe", "grade.md"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let actual: Value = serde_json::from_slice(&out.stdout).unwrap();
        let roles = expected["models"].as_object().unwrap();
        assert_eq!(actual["models"].as_object().unwrap().len(), roles.len());
        for (name, role) in roles {
            assert_eq!(
                actual["models"][name]["required_capabilities"], role["required_capabilities"],
                "{name}"
            );
        }
    }
}

#[test]
fn describe_cli_and_daemon_return_identical_json_signature_for_files_stdin_and_workspaces() {
    let temp = TempDir::new().unwrap();
    let base = temp.path();
    let ws_dir = base.join("ws");
    let inline_dir = base.join("standalone");
    fs::create_dir_all(&ws_dir).unwrap();
    fs::create_dir_all(&inline_dir).unwrap();

    let main_path = ws_dir.join("main.md");
    let inline_path = inline_dir.join("inline.md");
    fs::write(&main_path, DESCRIBE_MAIN_MD).unwrap();
    fs::write(&inline_path, DESCRIBE_MAIN_MD).unwrap();

    let describe_cli = |args: &[&str]| -> Value {
        let out = isolated_bin(base)
            .arg("describe")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let main_str = main_path.to_str().unwrap();
    let ws_str = ws_dir.to_str().unwrap();
    let inline_str = inline_path.to_str().unwrap();

    let sig_file = describe_cli(&[main_str]);
    let sig_file_json = describe_cli(&[main_str, "--json"]);
    let sig_ws = describe_cli(&["--workspace", ws_str, "main.md"]);
    assert_eq!(sig_file_json, sig_file);
    assert_eq!(sig_ws, sig_file);
    assert_eq!(
        sig_file["packs"],
        json!(["runvil/std", "vendor/uninstalled_pack"])
    );
    assert_eq!(sig_file["models"]["writer"]["min_context"], 32768);
    assert_eq!(sig_file["models"]["judge"]["fallback"], "writer");
    let capabilities = |role: &str| &sig_file["models"][role]["required_capabilities"];
    assert_eq!(capabilities("writer"), &json!(["text", "tools"]));
    assert_eq!(
        capabilities("reviewer"),
        &json!(["text", "tools", "vision"])
    );
    assert_eq!(capabilities("artist"), &json!(["images"]));
    assert_eq!(capabilities("summarizer"), &json!(["text"]));
    assert_eq!(capabilities("optional"), &json!([]));
    assert_eq!(
        capabilities("all"),
        &json!(["text", "tools", "vision", "images"])
    );

    let mut piped = isolated_bin(base)
        .args(["describe", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    piped
        .stdin
        .take()
        .unwrap()
        .write_all(DESCRIBE_MAIN_MD.as_bytes())
        .unwrap();
    let piped_out = piped.wait_with_output().unwrap();
    assert_eq!(piped_out.status.code(), Some(0), "{piped_out:?}");
    let sig_stdin: Value = serde_json::from_slice(&piped_out.stdout).unwrap();
    let sig_inline_file = describe_cli(&[inline_str]);
    assert_eq!(sig_stdin, sig_inline_file);
    assert_eq!(
        rewrite_entry_filename(sig_stdin.clone(), "inline.md", "main.md"),
        sig_file
    );

    let daemon = DescribeDaemon::start(base);
    let sig_daemon = daemon.call_json(&["describe", "main.md", "--workspace", ws_str]);
    let sig_daemon_source = daemon.call_json(&["describe", "--source", DESCRIBE_MAIN_MD]);
    daemon.stop();
    assert_eq!(sig_daemon, sig_file);
    assert_eq!(sig_daemon_source, sig_stdin);

    assert_describe_conflict_exits_2_with_locations(base);
}

fn start_recording_openai_mock() -> (MockHttpServer, Arc<Mutex<Vec<Value>>>) {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded);
    let server = MockHttpServer::start(move |mut stream| {
        let Some((headers, body)) = read_http_request(&mut stream) else {
            return;
        };
        if headers.starts_with("GET /v1/models") {
            let _ = stream.write_all(&http_ok_response(
                "application/json",
                r#"{"data":[{"id":"gpt-5.4-mini"}]}"#,
            ));
            return;
        }
        if !headers.starts_with("POST /v1/chat/completions ") {
            return;
        }
        let req: Value = serde_json::from_slice(&body).unwrap();
        let content = req["messages"]
            .as_array()
            .and_then(|msgs| msgs.last())
            .and_then(|msg| msg["content"].as_str())
            .unwrap_or("")
            .to_owned();
        recorded_bg.lock().unwrap().push(req);
        let reply = chat_reply(
            &json!({ "content": format!("ok:{content}") }),
            &usage(20, 8),
        );
        let _ = stream.write_all(&reply);
    });
    (server, recorded)
}

fn assert_bogus_effort_fails_preflight(dir: &Path, base_url: &str, recorded: &Mutex<Vec<Value>>) {
    fs::write(
        dir.join("guard.md"),
        concat!(
            "---\n",
            "name: guard\n",
            "description: Must fail preflight before running section 1\n",
            "runvil: 0\n",
            "uses: [std]\n",
            "models:\n",
            "  writer: {}\n",
            "---\n\n",
            "## Draft\n\n",
            "```lua\n",
            "tools.call('std/write', { path = '/sentinel.txt', contents = 'ran' })\n",
            "error('must not run')\n",
            "```\n",
        ),
    )
    .unwrap();

    let preflight = isolated_bin(dir)
        .current_dir(dir)
        .env("OPENAI_API_KEY", "sk-role-options-test")
        .env("OPENAI_BASE_URL", base_url)
        .args([
            "guard.md",
            "--workdir",
            ".",
            "--no-keyring",
            "--no-user-plugins",
            "--no-system-plugins",
            "--role",
            r#"writer={"model":"openai/gpt-5.4-mini","effort":"bogus_level"}"#,
            "--error-format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(preflight.status.code(), Some(1), "{preflight:?}");
    assert!(preflight.stdout.is_empty());
    let diag: Value = serde_json::from_slice(&preflight.stderr).unwrap();
    assert_eq!(diag["code"], "requirements_unmet", "{diag}");
    let msg = diag["message"].as_str().unwrap();
    assert!(
        msg.contains("writer") && msg.contains("bogus_level"),
        "{msg}"
    );
    assert!(!msg.contains("must not run"), "{msg}");
    assert!(
        !dir.join("sentinel.txt").exists(),
        "prompt code must not run"
    );
    assert!(
        recorded.lock().unwrap().is_empty(),
        "zero HTTP calls expected"
    );
}

#[test]
fn panel_flags_and_workspace_preserve_efforts_and_replace_whole_lists() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let (server, recorded) = start_recording_openai_mock();
    fs::write(
        dir.join("panel.md"),
        "---\nname: panel\ndescription: Grade\nrunvil: 0\n\
        models:\n  clerks: { multiple: true, min: 0 }\n---\n\n\
        ## Grade\n\n```lua\nlocal grades = {}\n\
        for i, c in ipairs(models.get_all('clerks')) do\n\
          grades[i] = tasks.fanout(c, '../Worker', {c.effort or 'single'})[1].text\n\
        end\nreturn #grades .. ':' .. table.concat(grades, '|')\n```\n\n\
        ## Worker\n\n```lua\nreturn models.infer(item)\n```\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        isolated_bin(dir)
            .current_dir(dir)
            .env("OPENAI_API_KEY", "sk-test")
            .env("OPENAI_BASE_URL", format!("http://{}/v1", server.addr()))
            .args([
                "run",
                "panel.md",
                "--workspace",
                ".",
                "--no-keyring",
                "--no-default-plugins",
                "--error-format",
                "json",
            ])
            .args(args)
            .output()
            .unwrap()
    };
    let check = |args: &[&str], expected: &str| {
        let result = run(args);
        assert!(result.status.success(), "{result:?}");
        assert_eq!(String::from_utf8(result.stdout).unwrap().trim(), expected);
    };
    check(&[], "0:");
    let config = dir.join("runvil.toml");
    let workspace = "[models]\nclerks = [{model='openai/gpt-5.4', effort='low'}, {model='openai/gpt-5.4', effort='high'}]\n";
    fs::write(&config, workspace).unwrap();
    for (value, code, field, hint) in [
        (
            "clerks=openai/gpt-5.4",
            "requirements_unmet",
            "fix",
            r#"["<slug>"]"#,
        ),
        (
            r#"clerks=["openai/gpt-5.4",{"model":"openai/gpt-5.4","effort":"bogus"}]"#,
            "invalid_value",
            "message",
            "clerks[2].effort",
        ),
    ] {
        let out = run(&["--role", value]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let diagnostic: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(diagnostic["code"], code, "{diagnostic}");
        assert!(
            diagnostic[field].as_str().unwrap().contains(hint),
            "{diagnostic}"
        );
    }
    check(&["--role", "clerks=[]"], "0:");
    assert!(recorded.lock().unwrap().is_empty());
    check(
        &["--role", r#"clerks=["openai/mock-model"]"#],
        "1:ok:single",
    );
    assert_eq!(
        recorded.lock().unwrap().pop().unwrap()["model"],
        "mock-model"
    );
    let low = r#"{"model":"openai/gpt-5.4","effort":"low"}"#;
    let high = r#"{"model":"openai/gpt-5.4","effort":"high"}"#;
    let record = |args: &[&str], expected| {
        let mut flags = vec!["--journal", "roles.db"];
        flags.extend_from_slice(args);
        check(&flags, expected);
    };
    record(&[], "2:ok:low|ok:high");
    record(
        &[
            "--role",
            &format!("clerks={high}"),
            "--role",
            &format!("clerks={low}"),
        ],
        "2:ok:high|ok:low",
    );
    record(
        &["--role", &format!("clerks=[{low},{high}]")],
        "2:ok:low|ok:high",
    );
    assert_eq!(fs::read_to_string(config).unwrap(), workspace);
    let requests = std::mem::take(&mut *recorded.lock().unwrap());
    assert_panel_rounds(dir, &requests);
}

fn assert_panel_rounds(dir: &Path, requests: &[Value]) {
    assert_eq!(requests.len(), 6);
    for (run, pair) in requests.as_chunks::<2>().0.iter().enumerate() {
        let view = super::journal_and_inspect::inspect_rounds(dir, &(run + 1).to_string(), &[]);
        let rounds = view["rounds"]["records"].as_array().unwrap();
        assert_eq!(rounds.len(), 2);
        for (i, request) in pair.iter().enumerate() {
            let (effort, badge) = if (run + i) % 2 == 0 {
                ("low", "1M Low")
            } else {
                ("high", "1M High")
            };
            assert_eq!(request["reasoning_effort"], effort);
            let a = &rounds[i]["attribution"];
            assert_eq!(a["role"], "clerks");
            assert_eq!(a["member_index"], i + 1);
            assert_eq!(a["slug"], "openai/gpt-5.4");
            assert_eq!(a["reported_model"], "mock-model");
            assert_eq!(a["effective"]["effort"], effort);
            assert!(a["display_name"].as_str().unwrap().ends_with(badge), "{a}");
        }
    }
}

#[test]
fn cli_inline_json_role_options_validate_preflight_and_replay_across_forks() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let (server, recorded) = start_recording_openai_mock();
    let base_url = format!("http://{}/v1", server.addr());

    assert_bogus_effort_fails_preflight(dir, &base_url, &recorded);

    fs::write(
        dir.join("flow.md"),
        concat!(
            "---\n",
            "name: flow\n",
            "description: Fork replay with updated role options\n",
            "runvil: 0\n",
            "models:\n",
            "  writer: {}\n",
            "---\n\n",
            "## Draft\n\n",
            "```lua\n",
            "local w = models.get('writer')\n",
            "assert(w.temperature == 0.25 and w.max_tokens == 1024, 'unexpected draft options')\n",
            "var.draft = models.infer(w, 'draft')\n",
            "```\n\n",
            "## Revise\n\n",
            "```lua\n",
            "var.revise = models.infer(models.get('writer'), 'revise')\n",
            "```\n\n",
            "## Summary\n\n",
            "```lua\n",
            "local w = models.get('writer')\n",
            "assert(w.temperature == 0.75 and w.max_tokens == 2048, 'unexpected replay options')\n",
            "return var.draft .. '|' .. var.revise .. '|' .. models.infer(w, 'summary')\n",
            "```\n",
        ),
    )
    .unwrap();

    let journal = dir.join("runs.db");
    let paused = isolated_bin(dir)
        .current_dir(dir)
        .env("OPENAI_API_KEY", "sk-role-options-test")
        .env("OPENAI_BASE_URL", &base_url)
        .args([
            "flow.md",
            "--no-keyring",
            "--no-user-plugins",
            "--no-system-plugins",
            "--role",
            r#"writer={"model":"openai/gpt-5.4-mini","temperature":0.25,"max_tokens":1024}"#,
            "--stop-after",
            "Draft",
            "--journal",
        ])
        .arg(&journal)
        .output()
        .unwrap();
    assert_eq!(paused.status.code(), Some(0), "{paused:?}");
    {
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 1, "{reqs:?}");
        assert_eq!(reqs[0]["model"], "gpt-5.4-mini");
        assert_eq!(reqs[0]["temperature"], json!(0.25));
        assert_eq!(reqs[0]["max_completion_tokens"], json!(1024));
    }

    let replayed = isolated_bin(dir)
        .current_dir(dir)
        .env("OPENAI_API_KEY", "sk-role-options-test")
        .env("OPENAI_BASE_URL", &base_url)
        .args([
            "replay",
            "1",
            "--no-keyring",
            "--no-user-plugins",
            "--no-system-plugins",
            "--role",
            r#"writer={"model":"openai/gpt-5.4-mini","temperature":0.75,"max_tokens":2048}"#,
            "--journal",
        ])
        .arg(&journal)
        .output()
        .unwrap();
    assert_eq!(replayed.status.code(), Some(0), "{replayed:?}");
    assert_eq!(
        String::from_utf8(replayed.stdout).unwrap().trim(),
        "ok:draft|ok:revise|ok:summary"
    );
    {
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 3, "{reqs:?}");
        for req in &reqs[1..=2] {
            assert_eq!(req["model"], "gpt-5.4-mini");
            assert_eq!(req["temperature"], json!(0.75));
            assert_eq!(req["max_completion_tokens"], json!(2048));
        }
    }

    server.stop();
}
