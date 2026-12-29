//! Drives the Plugin through the SDK's Host and real OS sandbox.

use std::sync::{Arc, Mutex};

use plugin_terminal::Terminal;
use runvil_plugin_sdk::testing::{self, Decision};
use runvil_plugin_sdk::{Caller, ToolErrorKind};
use serde_json::{Value, json};

const PACK: &str = "runvil/terminal";

fn read_only(dir: &tempfile::TempDir) -> String {
    json!({"runvil/terminal":{"root":dir.path().canonicalize().unwrap()}}).to_string()
}

// Pass the exact Cargo-built launcher without changing the test process's
// environment while other threads are running.
fn native_test() -> bool {
    let launcher = env!("CARGO_BIN_EXE_terminal-sandbox");
    if std::env::var_os("RUNVIL_TERMINAL_HELPER").as_deref() == Some(launcher.as_ref()) {
        return true;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .env("RUNVIL_TERMINAL_HELPER", launcher)
        .args(["--exact", std::thread::current().name().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());
    false
}

#[test]
fn shell_identity_is_visible_before_execution() {
    let loaded = testing::load::<Terminal>().unwrap();
    let pack = loaded.new_pack(PACK).unwrap();
    let identity = pack
        .start("shell", "{}")
        .with_caller(Caller::Script)
        .run()
        .unwrap()
        .unwrap();
    let info: Value = serde_json::from_str(identity.text()).unwrap();
    let rendered = pack.render("0.1", "{}", pack.tools()).unwrap();
    let exec = &rendered[0];
    assert_eq!(exec.wire_name(), Some("exec_command"));
    assert_eq!(rendered[1].wire_name(), Some("write_stdin"));
    assert_eq!(exec.output_schema(), rendered[1].output_schema());
    assert!(exec.description().contains(info["name"].as_str().unwrap()));
    assert!(
        exec.description()
            .contains(info["version"].as_str().unwrap())
    );
    assert!(rendered.iter().all(|t| t.name() != "shell"));
    assert!(pack.call("shell", "{}").unwrap().is_err());
}

#[test]
fn refusal_precedes_workspace_io_and_unknown_arguments_never_prompt() {
    let loaded = testing::load::<Terminal>().unwrap();
    let pack = loaded.new_pack(PACK).unwrap();
    for cmd in [
        json!({"cmd":" "}),
        json!({"cmd":"pwd","shell":"invalid"}),
        json!({"cmd":"pwd","sandbox_permissions":"require_escalated"}),
    ] {
        let error = pack
            .start("exec", &cmd.to_string())
            .with_approval(|_| panic!("invalid"))
            .run()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), ToolErrorKind::InvalidArguments);
    }
    let dir = tempfile::tempdir().unwrap();
    let pack = pack.with_resources(read_only(&dir));
    let denied = pack
        .start("exec", r#"{"cmd":"echo hello"}"#)
        .with_approval(|request| {
            assert_eq!(request.action(), "terminal.run");
            assert!(
                request
                    .details()
                    .iter()
                    .any(|(k, v)| k == "Command" && v == "echo hello")
            );
            Decision::Deny
        })
        .run()
        .unwrap()
        .unwrap_err();
    assert_eq!(denied.message(), "permission denied");
}

#[test]
fn native_grant_never_widens_on_denial_or_disabled_review() {
    if !native_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let loaded = testing::load::<Terminal>().unwrap();
    let pack = loaded.new_pack(PACK).unwrap().with_resources(
        json!({"runvil/terminal":{"root":dir.path().canonicalize().unwrap(),"writable":true}})
            .to_string(),
    );
    let request = json!({"cmd":"echo approved > proof"}).to_string();
    let denied = pack
        .start("exec", &request)
        .with_approval(|_| Decision::Deny)
        .run()
        .unwrap();
    assert!(denied.is_err());
    assert!(!dir.path().join("proof").exists());
    let result = pack
        .start("exec", &request)
        .with_approval(|_| Decision::AllowOnce)
        .run()
        .unwrap()
        .unwrap();
    assert!(!result.is_trusted());
    assert!(dir.path().join("proof").is_file(), "{}", result.text());
    let readonly = pack.with_resources(read_only(&dir));
    readonly
        .call("exec", r#"{"cmd":"echo blocked > second"}"#)
        .unwrap()
        .unwrap();
    assert!(!dir.path().join("second").exists());
}

#[test]
fn command_reads_the_native_directory_and_reports_exit_and_progress() {
    if !native_test() {
        return;
    }
    let loaded = testing::load::<Terminal>().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pack = loaded
        .new_pack(PACK)
        .unwrap()
        .with_resources(read_only(&dir));
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/input"), "native-data\n").unwrap();
    let trace = Arc::new(Mutex::new(String::new()));
    let capture = Arc::clone(&trace);
    let cmd = if cfg!(windows) {
        "Get-Content input; exit 7"
    } else {
        "cat input; exit 7"
    };
    let args = json!({"cmd":cmd,"workdir":"src"}).to_string();
    let out = pack
        .start("exec", &args)
        .with_output(move |s| capture.lock().unwrap().push_str(s))
        .run()
        .unwrap()
        .unwrap();
    let data: Value = serde_json::from_str(out.text()).unwrap();
    assert_eq!(data["exit_code"], 7, "{data}");
    assert!(
        data["output"].as_str().unwrap().contains("native-data"),
        "{data}"
    );
    assert!(trace.lock().unwrap().contains("native-data"));
}

#[test]
fn interactive_input_is_reviewed_and_scoped_to_one_run() {
    if !native_test() {
        return;
    }
    let loaded = testing::load::<Terminal>().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pack = loaded
        .new_pack(PACK)
        .unwrap()
        .with_resources(read_only(&dir));
    let cmd = if cfg!(windows) {
        r#"$v = [Console]::ReadLine(); echo "received:$v"; exit 3"#
    } else {
        r#"read v; echo "received:$v"; exit 3"#
    };
    let start = json!({"cmd":cmd,"tty":true,"yield_time_ms":500});
    let result = pack.call("exec", &start.to_string()).unwrap().unwrap();
    let first: Value = serde_json::from_str(result.text()).unwrap();
    let id = first["session_id"].as_u64().expect("waiting for input");
    let poll = json!({"session_id":id, "yield_time_ms":250}).to_string();
    let other = loaded
        .new_pack(PACK)
        .unwrap()
        .with_resources(read_only(&dir));
    assert!(other.call("write_stdin", &poll).unwrap().is_err());
    let changed = tempfile::tempdir().unwrap();
    let pack = pack.with_resources(read_only(&changed));
    assert!(pack.call("write_stdin", &poll).unwrap().is_err());
    let pack = pack.with_resources(read_only(&dir));
    let attempt = |chars| json!({"session_id":id,"chars":chars,"yield_time_ms":4000}).to_string();
    assert!(
        pack.start("write_stdin", &attempt("unwanted\n"))
            .with_approval(|_| Decision::Deny)
            .run()
            .unwrap()
            .is_err()
    );
    let waiting = pack
        .start("write_stdin", &poll)
        .with_approval(|_| panic!("poll"))
        .run()
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(waiting.text()).unwrap()["session_id"],
        id
    );
    let result = pack
        .start("write_stdin", &attempt("wanted\n"))
        .with_approval(|r| {
            assert_eq!(r.action(), "terminal.run");
            Decision::AllowOnce
        })
        .run()
        .unwrap()
        .unwrap();
    let last: Value = serde_json::from_str(result.text()).unwrap();
    assert_eq!(last["exit_code"], 3, "{first}, {last}");
    assert!(
        last["output"].as_str().unwrap().contains("received:wanted"),
        "{last}"
    );
    assert!(pack.call("write_stdin", &poll).unwrap().is_err());
}

#[test]
fn cancelling_a_poll_stops_the_wait_and_invalidates_the_handle() {
    if !native_test() {
        return;
    }
    let loaded = testing::load::<Terminal>().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pack = loaded
        .new_pack(PACK)
        .unwrap()
        .with_resources(read_only(&dir));
    let cmd = if cfg!(windows) {
        "Start-Sleep 45"
    } else {
        "sleep 45"
    };
    let args = json!({"cmd":cmd,"yield_time_ms":500}).to_string();
    let result = pack.call("exec", &args).unwrap().unwrap();
    let id = serde_json::from_str::<Value>(result.text()).unwrap()["session_id"]
        .as_u64()
        .unwrap();
    let poll = json!({"session_id":id}).to_string();
    let mut wait = pack.start("write_stdin", &poll);
    assert!(wait.step().unwrap().is_none());
    drop(wait);
    assert!(pack.call("write_stdin", &poll).unwrap().is_err());
    drop(pack);
    drop(loaded);
}

#[test]
fn pipe_session_yields_and_collects_the_final_output_once() {
    if !native_test() {
        return;
    }
    let loaded = testing::load::<Terminal>().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pack = loaded
        .new_pack(PACK)
        .unwrap()
        .with_resources(read_only(&dir));
    let cmd = if cfg!(windows) {
        "echo first; Start-Sleep 1; echo second; exit 9"
    } else {
        "echo first; sleep 1; echo second; exit 9"
    };
    let args = json!({"cmd":cmd, "yield_time_ms":250}).to_string();
    let first = pack.call("exec", &args).unwrap().unwrap();
    let first: Value = serde_json::from_str(first.text()).unwrap();
    let id = first["session_id"].as_u64().unwrap();
    let input = json!({"session_id":id, "chars":"no"}).to_string();
    assert!(pack.call("write_stdin", &input).unwrap().is_err());
    let poll = json!({"session_id":id}).to_string();
    let last = pack.call("write_stdin", &poll).unwrap().unwrap();
    let last: Value = serde_json::from_str(last.text()).unwrap();
    assert_eq!(last["exit_code"], 9);
    assert!(last.get("session_id").is_none());
    let text = first["output"].as_str().unwrap().to_owned() + last["output"].as_str().unwrap();
    assert_eq!(text.matches("first").count(), 1);
    assert_eq!(text.matches("second").count(), 1);
    assert!(pack.call("write_stdin", &poll).unwrap().is_err());
}
