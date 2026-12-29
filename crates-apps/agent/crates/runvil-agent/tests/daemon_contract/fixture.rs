//! Own a foreground daemon, its discovery directory and all caller state per test.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use agent_service::{DaemonInfo, read_live_daemon, stop_daemon};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const RUNVIL: &str = env!("CARGO_BIN_EXE_runvil");
const ECHO: &str = "---\nrunvil: 0\nname: echo\ndescription: Echo the supplied input\n---\n\
                    \n## Echo\n\n```lua\nreturn 'snapshot:' .. args.text\n```\n";

pub(super) struct Daemon {
    child: Child,
    info: DaemonInfo,
    temp: TempDir,
}

fn environment(root: &Path) -> BTreeMap<&'static str, String> {
    let path = |name: &str| root.join(name).to_str().expect("UTF-8 path").to_owned();
    let mut vars = BTreeMap::from([
        ("RUNVIL_RUN_DIR", path("run")),
        ("RUNVIL_CREDENTIALS_DIR", path("credentials")),
        ("RUNVIL_EMBEDDINGS_DIR", path("disabled-cache")),
        ("NO_PROXY", "*".to_owned()),
    ]);
    for key in [
        "HOME",
        "USERPROFILE",
        "ProgramData",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
        "TMPDIR",
    ] {
        vars.insert(key, path(""));
    }
    for key in ["SystemRoot", "WINDIR"] {
        if let Ok(value) = std::env::var(key) {
            vars.insert(key, value);
        }
    }
    vars
}

fn cli(root: &Path) -> Command {
    let mut command = Command::new(RUNVIL);
    command
        .env_clear()
        .envs(environment(root))
        .current_dir(root)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn output(command: &mut Command) -> Output {
    timeout(Duration::from_secs(45), command.output())
        .await
        .expect("CLI deadline")
        .expect("launch runvil")
}

fn success(reply: &Output) -> Value {
    assert!(reply.status.success(), "{reply:?}");
    serde_json::from_slice(&reply.stdout)
        .unwrap_or_else(|error| panic!("expected JSON on stdout: {error}: {reply:?}"))
}

impl Daemon {
    pub(super) async fn start() -> Self {
        let temp = TempDir::new().expect("isolated daemon state");
        let root = temp.path();
        // Live startup tries to create a cache subdirectory before downloading
        // embeddings. A regular file at the cache root stops it before network I/O.
        fs::write(root.join("disabled-cache"), []).expect("disable embedding downloads");
        // Relative prompt and journal paths must resolve in the caller's directory.
        let server_dir = root.join("server");
        fs::create_dir(&server_dir).expect("daemon working directory");
        let mut child = cli(root)
            .current_dir(server_dir)
            .args([
                "serve",
                "--port",
                "0",
                "--no-keyring",
                "--idle-timeout",
                "90",
            ])
            .spawn()
            .expect("start test daemon");
        let info = timeout(Duration::from_secs(15), async {
            loop {
                if let Some(status) = child.try_wait().expect("check daemon") {
                    panic!("test daemon exited during startup: {status}");
                }
                if let Some((info, _)) = read_live_daemon(&root.join("run"))
                    .await
                    .expect("probe daemon")
                {
                    assert_eq!(Some(info.pid), child.id());
                    break info;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("test daemon readiness");
        Self { child, info, temp }
    }

    pub(super) fn root(&self) -> &Path {
        self.temp.path()
    }

    pub(super) async fn request(&self, args: &[&str]) -> Output {
        output(cli(self.root()).arg("daemon").args(args).arg("--json")).await
    }

    pub(super) async fn call(&self, args: &[&str]) -> Value {
        success(&self.request(args).await)
    }

    pub(super) async fn open_snapshot(&self) -> String {
        let prompts = self.root().join("prompts");
        fs::create_dir(&prompts).expect("workspace");
        let prompt = prompts.join("echo.md");
        fs::write(&prompt, ECHO).expect("workspace prompt");
        let opened = self.call(&["open", "prompts"]).await;
        assert_eq!(opened["prompts"], json!(["echo.md"]));
        let id = opened["workspace_id"].as_str().expect("workspace ID");
        assert!(!id.is_empty());
        // Neither a fresh directory lookup nor the caller's cwd can supply this prompt.
        fs::rename(prompt, prompts.join("edited.md")).expect("move live prompt");
        id.to_owned()
    }

    pub(super) async fn run_caller(&self, source: &str, workspace: &str) -> Value {
        let root = self.root();
        let url = self.info.mcp_url();
        let config = json!({"mcpServers": {
            "http": {"url": url, "startupTimeout": 10, "callTimeout": 30},
            "stdio": {
                "command": RUNVIL, "cwd": root, "env": environment(root),
                "args": ["mcp", "--url", url, "--no-autostart", "--no-keyring"],
                "startupTimeout": 10, "callTimeout": 30
            }
        }});
        let path = root.join("caller.json");
        fs::write(&path, config.to_string()).expect("private client config");
        fs::write(root.join("caller.md"), source).expect("caller prompt");
        // Only the outer process sees the server definitions. It needs a model
        // selection to enable outbound MCP, but the script never calls inference.
        let result = output(
            cli(root)
                .env("RUNVIL_MCP_CONFIG", path)
                .env(
                    "UNSLOTH_BASE_URL",
                    format!("{}/unused/v1", self.info.base_url()),
                )
                .args([
                    "run",
                    "caller.md",
                    "--input",
                    workspace,
                    "--model",
                    "unsloth/unused",
                    "--no-keyring",
                    "--no-user-plugins",
                    "--no-system-plugins",
                    "--timeout",
                    "35",
                ]),
        )
        .await;
        success(&result)
    }

    pub(super) async fn shutdown(mut self) {
        assert!(
            stop_daemon(&self.root().join("run"))
                .await
                .expect("stop test daemon")
        );
        let status = timeout(Duration::from_secs(10), self.child.wait())
            .await
            .expect("shutdown deadline")
            .expect("reap test daemon");
        assert!(status.success(), "{status}");
    }
}
