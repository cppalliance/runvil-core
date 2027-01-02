//! Replay through the public MCP tools, including across daemon restarts.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use agent_auth::{CredentialStore, Dialect};
use agent_mcp::{ServeOptions, ServerHandle, start_server};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
    BRAVE_A, BRAVE_B, MockHttp, ORIGINAL_KEY, call_tool, http_ok, init_session, loopback_client,
    read_req, run_isolated_jobs,
};

fn isolated(test: &str) -> bool {
    if std::env::var_os("RUNVIL_TEST_LLM_ORIGIN").is_some() {
        return true;
    }
    // All expected traffic goes to the child's custom endpoints.
    run_isolated_jobs(&format!("replay::{test}"), |calls| {
        assert!(calls.is_empty(), "unexpected OpenAI requests");
    });
    false
}

fn services() -> (MockHttp, mpsc::Receiver<String>) {
    let (send, calls) = mpsc::channel();
    let mock = MockHttp::start(move |mut stream| {
        let Some(raw) = read_req(&mut stream) else {
            return;
        };
        let (headers, body) = raw.split_once("\r\n\r\n").expect("HTTP request");
        let target = headers.split_whitespace().nth(1).expect("request target");
        let response = if headers.starts_with("GET ") {
            let url = reqwest::Url::parse(&format!("http://localhost{target}")).expect("Brave URL");
            let (_, query) = url.query_pairs().find(|(k, _)| k == "q").expect("query");
            let token = headers.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("x-subscription-token")
                    .then(|| v.trim())
            });
            send.send(format!("{} {query} {}", url.path(), token.expect("key")))
                .expect("search");
            http_ok("application/json", r#"{"web":{"results":[]}}"#)
        } else {
            let request: Value = serde_json::from_str(body).expect("chat request");
            let model = request["model"].as_str().expect("model");
            let text = request["messages"][0]["content"].as_str().expect("input");
            send.send(format!("{target} {model} {text}")).expect("chat");
            if model == "refused" {
                b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nbad request".to_vec()
            } else {
                let chunk = json!({
                    "id": "1", "model": format!("served-{model}"),
                    "choices": [{"index": 0, "delta": {"content": model}, "finish_reason": "stop"}]
                });
                http_ok(
                    "text/event-stream",
                    &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                )
            }
        };
        let _ = stream.write_all(&response);
    });
    (mock, calls)
}

fn add_provider(store: &CredentialStore, mock: &MockHttp, id: &str) {
    store
        .upsert_custom_endpoint(
            id,
            id,
            &format!("http://{}/{id}/v1", mock.addr),
            Dialect::OpenAi,
            Some(ORIGINAL_KEY),
        )
        .expect("model endpoint");
}

struct Daemon {
    handle: ServerHandle,
    client: reqwest::Client,
    sid: String,
    journal: PathBuf,
    id: u32,
}

impl Daemon {
    async fn start(dir: &TempDir, vault: &Path, rate: f64) -> Self {
        let handle = start_server(ServeOptions {
            port: 0,
            credentials_dir: Some(vault.into()),
            search_rps: Some(rate),
            publish_daemon_file: false,
            ..ServeOptions::default()
        })
        .await
        .expect("daemon");
        let client = loopback_client();
        let (sid, _) = init_session(&client, &handle).await;
        Self {
            handle,
            client,
            sid,
            journal: dir.path().join("runs.db"),
            id: 1,
        }
    }

    async fn call(&mut self, name: &str, mut args: Value) -> Value {
        if matches!(name, "runvil_run" | "runvil_replay" | "runvil_inspect") {
            args["journal"] = json!(self.journal);
        }
        self.id += 1;
        let mut reply = call_tool(&self.client, &self.handle, &self.sid, self.id, name, args).await;
        let body = reply["result"]["structuredContent"].take();
        assert!(body.is_object(), "{name}: {reply}");
        assert_eq!(
            reply["result"]["isError"] == true,
            body["status"] == "failed",
            "{name}: {body}"
        );
        if matches!(name, "runvil_run" | "runvil_replay") {
            assert!(body["job_id"].is_string(), "{body}");
            if body["status"] == "failed" {
                assert!(body["diagnostic"]["code"].is_string(), "{body}");
            } else {
                assert_eq!(body["journal"], json!(self.journal), "{body}");
                assert!(body["run_id"].is_u64(), "{body}");
            }
        }
        body
    }

    async fn rounds(&mut self, job: &Value, mut window: Value) -> Value {
        window["run_id"] = job["run_id"].clone();
        window["rounds"] = json!(true);
        self.call("runvil_inspect", window).await["rounds"].take()
    }
}

async fn check_answer_history(server: &mut Daemon, child: &Value, retry: &Value, cut: &Value) {
    let early = server
        .rounds(child, json!({"at":cut, "from_seq":retry["seq"], "limit":1}))
        .await;
    let waiting = &early["records"][0];
    assert_eq!(waiting["seq"], retry["seq"]);
    assert!(waiting.get("attribution").is_none());

    let mixed = server.rounds(child, json!({})).await;
    assert_eq!(mixed["returned"], 2);
    for row in mixed["records"].as_array().expect("rounds") {
        let (provider, model, label) = if row["seq"] == retry["seq"] {
            ("new-ep", "current", "Current")
        } else {
            ("old-ep", "former", "Former")
        };
        assert_eq!(row["request"]["binding"]["id"]["name"], "former");
        assert_eq!(
            row["attribution"],
            json!({
                "provider":provider, "requested_model":model,
                "role":"fast", "slug":format!("{provider}/{model}"), "display_name":label,
                "reported_model":format!("served-{model}"), "status":"answered"
            })
        );
    }
    let copy = server
        .call(
            "runvil_replay",
            json!({"run_id":child["run_id"], "offline":true}),
        )
        .await;
    assert_eq!(copy["output"], child["output"], "{copy}");
    assert_eq!(server.rounds(&copy, json!({})).await, mixed);
}

#[tokio::test]
async fn panel_fanout_and_saved_member_forks() {
    if std::env::var_os("RUNVIL_TEST_LLM_ORIGIN").is_none() {
        let (mock, calls) = services();
        let home = TempDir::new().unwrap();
        let child = super::isolated_client(
            "replay::panel_fanout_and_saved_member_forks",
            &home,
            &format!("http://{}", mock.addr),
        )
        .env("OPENAI_API_KEY", ORIGINAL_KEY)
        .output()
        .unwrap();
        mock.stop();
        assert!(child.status.success(), "{child:?}");
        // Two fanout calls, two original calls and two calls per successful fork.
        assert_eq!(calls.try_iter().count(), 8);
        return;
    }
    let dir = TempDir::new().unwrap();
    let mut daemon = Daemon::start(&dir, &dir.path().join("vault"), 5.0).await;
    let header = "---\nname: panel\ndescription: Grade\nrunvil: 0\nmodels:\n  clerks: {multiple: true}\n---\n\n## Grade\n\n```lua\n";
    let fanout = format!(
        "{header}local out = {{}}\n\
        for i, c in ipairs(models.get_all('clerks')) do\n\
        out[i] = tasks.fanout(c, '../Worker', {{c.effort}})[1].text\nend\n\
        return table.concat(out, ':')\n```\n\n## Worker\n\n```lua\nreturn models.infer(item)\n```\n"
    );
    let low = json!({"model":"openai/gpt-5.4","effort":"low"});
    let high = json!({"model":"openai/gpt-5.4","effort":"high"});
    let mut args = json!({"source":fanout,"roles":{"clerks":[low, high]},
        "retry_key":"add1e5ab-f974-42cc-8790-8536b07ea001"});
    let job = daemon.call("runvil_run", args.clone()).await;
    assert_eq!(job["output"], "gpt-5.4:gpt-5.4", "{job}");
    let rounds = daemon.rounds(&job, json!({})).await;
    assert_eq!(rounds["returned"], 2);
    for (i, effort) in ["low", "high"].into_iter().enumerate() {
        let a = &rounds["records"][i]["attribution"];
        assert_eq!(a["role"], "clerks", "{rounds}");
        assert_eq!(a["member_index"], i + 1);
        assert_eq!(a["slug"], "openai/gpt-5.4");
        assert_eq!(a["reported_model"], "served-gpt-5.4");
        assert_eq!(a["effective"]["effort"], effort);
        assert_eq!(a["status"], "answered");
        assert!(
            a["display_name"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .ends_with(&format!("1m {effort}")),
            "{a}"
        );
    }
    args["roles"] = json!({" CLERKS ":[low,high]});
    assert_eq!(
        daemon.call("runvil_run", args.clone()).await["job_id"],
        job["job_id"]
    );
    args["roles"] = json!({"clerks":[high,low]});
    args["journal"] = json!(daemon.journal);
    let conflict = call_tool(
        &daemon.client,
        &daemon.handle,
        &daemon.sid,
        100,
        "runvil_run",
        args,
    )
    .await;
    assert_eq!(
        conflict["result"]["structuredContent"]["diagnostic"]["code"], "job.conflict",
        "{conflict}"
    );

    let source = format!(
        "{header}local saved = models.get_all('clerks')[2]\n\
        local first = models.infer(saved, 'saved')\n\
        local fresh = models.get_all('clerks')\n\
        return first .. ':' .. models.infer(fresh[#fresh], 'fresh')\n```\n"
    );
    let parent = daemon
        .call(
            "runvil_run",
            json!({"source":source,"roles":{"clerks":[low,high]}}),
        )
        .await;
    let effects = daemon
        .call(
            "runvil_inspect",
            json!({"run_id":parent["run_id"],"effects":true}),
        )
        .await;
    let cut = &effects["effects"]["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r.pointer("/payload/Chat/Ok").is_some())
        .unwrap()["seq"];
    for list in [json!([high, low]), json!([low])] {
        let child = daemon
            .call(
                "runvil_replay",
                json!({"run_id":parent["run_id"], "until_record":cut,
            "roles":{"clerks":list}}),
            )
            .await;
        assert_eq!(child["output"], parent["output"], "{child}");
        let rounds = daemon.rounds(&child, json!({})).await;
        let saved = &rounds["records"][0]["attribution"];
        assert_eq!(saved["member_index"], 2);
        assert_eq!(saved["effective"]["effort"], "high");
        let fresh = &rounds["records"][1]["attribution"];
        assert_eq!(fresh["member_index"], list.as_array().unwrap().len());
        assert_eq!(fresh["effective"]["effort"], "low");
    }
    let missing = daemon
        .call(
            "runvil_replay",
            json!({"run_id":parent["run_id"], "until_record":cut,
        "roles":{"clerks":["openai/gpt-5.4-mini"]}}),
        )
        .await;
    assert_eq!(missing["status"], "failed", "{missing}");
    assert!(
        missing["diagnostic"].to_string().contains("model_absent"),
        "{missing}"
    );
    daemon.handle.shutdown().await;
}

#[tokio::test]
async fn only_the_unanswered_parallel_call_uses_the_current_role() {
    if !isolated("only_the_unanswered_parallel_call_uses_the_current_role") {
        return;
    }
    let dir = TempDir::new().expect("tempdir");
    let vault = dir.path().join("creds");
    let (mock, calls) = services();
    let store = CredentialStore::open_vault_only(vault.clone());
    add_provider(&store, &mock, "old-ep");
    add_provider(&store, &mock, "new-ep");
    store
        .set_default_model(Some("new-ep/current"))
        .expect("default model");
    let mut server = Daemon::start(&dir, &vault, 5.0).await;
    let source = "---\nname: roles\ndescription: Parallel replies\nrunvil: 0\n\
        models:\n  fast:\n    fallback: default\n---\n\n\
        ## Draft\n\n```lua\n\
        local r = tasks.fanout('../Worker', {'left', 'right'})\n\
        return r[1].text .. ':' .. r[2].text\n```\n\n\
        ## Worker\n\n```lua\nreturn models.infer(models.get('fast'), item)\n```\n";
    let parent = server
        .call(
            "runvil_run",
            json!({
                "source": source, "roles": {"fast": "old-ep/former"}
            }),
        )
        .await;
    assert_eq!(parent["output"], "former:former", "{parent}");
    let mut sent: Vec<_> = calls.try_iter().collect();
    sent.sort();
    assert_eq!(
        sent,
        [
            "/old-ep/v1/chat/completions former left",
            "/old-ep/v1/chat/completions former right"
        ]
    );

    // Both arms have asked. Cut just before the second answer, whichever arrived last.
    let effects = server
        .call(
            "runvil_inspect",
            json!({"run_id":parent["run_id"], "effects":true, "rounds":true}),
        )
        .await;
    assert_eq!(effects["rounds"]["returned"], 2);
    let chats: Vec<_> = effects["effects"]["records"]
        .as_array()
        .expect("effects")
        .iter()
        .filter(|row| row["payload"].get("Chat").is_some())
        .collect();
    let [left, right, first, pending] = chats[..] else {
        panic!("expected two requests and two answers: {effects}");
    };
    assert!(first.pointer("/payload/Chat/Ok").is_some());
    assert!(pending.pointer("/payload/Chat/Ok").is_some());
    let (retry, arm, expected) = if pending["effect_id"] == left["effect_id"] {
        (left, "left", "current:former")
    } else {
        (right, "right", "former:current")
    };
    assert_eq!(retry["task_id"], pending["task_id"]);
    assert_eq!(retry["effect_id"], pending["effect_id"]);
    let cut = &pending["seq"];
    let mut fork = json!({"run_id":parent["run_id"], "until_record":cut});
    let child = server.call("runvil_replay", fork.clone()).await;
    assert_eq!(child["output"], expected, "{child}");
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        [format!("/new-ep/v1/chat/completions current {arm}")]
    );
    check_answer_history(&mut server, &child, retry, cut).await;
    assert!(calls.try_iter().next().is_none());

    fork["roles"] = json!({"fast":"new-ep/refused"});
    let failed = server.call("runvil_replay", fork).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    let last = server
        .rounds(&failed, json!({"from_seq":retry["seq"], "limit":1}))
        .await;
    assert_eq!(
        last["records"][0]["attribution"],
        json!({
            "provider":"new-ep", "requested_model":"refused", "status":"failed",
            "role":"fast", "slug":"new-ep/refused", "display_name":"Refused"
        })
    );
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        [format!("/new-ep/v1/chat/completions refused {arm}")]
    );
    server.handle.shutdown().await;
    mock.stop();
}

async fn check_replay_guards(server: &mut Daemon, root: &Path, source: &str, mut args: Value) {
    let mut offline = args.clone();
    offline["offline"] = json!(true);
    let blocked = server.call("runvil_replay", offline).await;
    assert_eq!(blocked["status"], "failed", "{blocked}");
    let open = json!({"directory":root});
    for edit in [
        source.replace("'first'", "'other'"),
        source.replace("'saved'", "'edited'"),
        source.replace("max_tokens=64", "max_tokens=32"),
    ] {
        fs::write(root.join("flow.md"), edit).expect("edit");
        let changed = server.call("runvil_open", open.clone()).await;
        let mut edited = args.clone();
        edited["workspace_id"] = changed["workspace_id"].clone();
        edited["prompt"] = json!("flow.md");
        let rejected = server.call("runvil_replay", edited).await;
        assert!(
            rejected.to_string().contains("replay diverged"),
            "{rejected}"
        );
    }
    // Use the archived sources again, but change the file grant alone.
    fs::write(root.join("runvil.toml"), "[files]\nread = ['out']\n").expect("narrow grant");
    let changed = server.call("runvil_open", open).await;
    args["workspace_id"] = changed["workspace_id"].clone();
    let denied = server.call("runvil_replay", args).await;
    assert!(
        denied.to_string().contains("workspace permissions changed"),
        "{denied}"
    );
}

#[tokio::test]
async fn search_continuation_uses_the_new_daemon_and_preserves_workspace_grants() {
    if !isolated("search_continuation_uses_the_new_daemon_and_preserves_workspace_grants") {
        return;
    }
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    let marker = root.join("out/marker.txt");
    fs::create_dir(root.join("out")).expect("output");
    fs::write(root.join("runvil.toml"), "[files]\nwrite = ['out']\n").expect("policy");
    let source = "---\nname: flow\ndescription: Replay services\nrunvil: 0\nuses: [std, web]\nmodels:\n  fast: {}\n---\n\n\
        ## Saved\n\n```lua\n\
        tools.call('std/write', {path='/out/marker.txt', contents='initial'})\n\
        var.first = json.decode(tools.call('web/search', {query='first'})).query\n\
        var.answer = models.infer(models.get('fast', {max_tokens=64}), 'saved')\n\
        ```\n\n## Next\n\n```lua\n\
        local second = json.decode(tools.call('web/search', {query='second'})).query\n\
        return var.first .. ':' .. var.answer .. ':' .. second\n```\n";
    fs::write(root.join("flow.md"), source).expect("prompt");
    let (mock, calls) = services();
    let search_store = |vault: &Path, path: &str, key: &str| {
        let store = CredentialStore::open_vault_only(vault.into());
        store.set("brave", key).expect("Brave key");
        store
            .set_base_url("brave", Some(&format!("http://{}/{path}", mock.addr)))
            .expect("Brave URL");
        store
    };
    let old = root.join("old");
    add_provider(&search_store(&old, "old", BRAVE_A), &mock, "old-ep");
    let mut server = Daemon::start(&dir, &old, 5.0).await;
    let open = json!({"directory": root});
    let workspace = server.call("runvil_open", open.clone()).await;
    let parent = server
        .call(
            "runvil_run",
            json!({
                "workspace_id":workspace["workspace_id"], "workdir":root, "prompt":"flow.md",
                "roles":{"fast":"old-ep/former"}
            }),
        )
        .await;
    assert_eq!(parent["output"], "first:former:second", "{parent}");
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        [
            format!("/old/web/search first {BRAVE_A}"),
            "/old-ep/v1/chat/completions former saved".to_owned(),
            format!("/old/web/search second {BRAVE_A}"),
        ]
    );
    assert_eq!(
        fs::read_to_string(&marker).expect("written file"),
        "initial"
    );
    fs::write(&marker, "outside").expect("external edit");
    server.handle.shutdown().await;

    // Only Brave is configured now. Break the vault after startup so the
    // daemon must use its own snapshot for the one live search.
    let current = root.join("current");
    search_store(&current, "current", BRAVE_B);
    let mut server = Daemon::start(&dir, &current, 8.0).await;
    fs::write(current.join("credentials.vault.toml"), "[").expect("break vault");
    let workspace = server.call("runvil_open", open).await;
    let mut args = json!({
        "workspace_id":workspace["workspace_id"], "workdir":root, "run_id":parent["run_id"]
    });
    let copy = server.call("runvil_replay", args.clone()).await;
    assert_eq!(copy["output"], parent["output"], "{copy}");
    assert!(calls.try_iter().next().is_none());
    args["until_before"] = json!("Next");
    let next = server.call("runvil_replay", args.clone()).await;
    assert_eq!(next["output"], parent["output"], "{next}");
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        [format!("/current/web/search second {BRAVE_B}")]
    );

    check_replay_guards(&mut server, root, source, args).await;
    assert_eq!(
        fs::read_to_string(marker).expect("external edit"),
        "outside"
    );
    assert!(calls.try_iter().next().is_none());
    server.handle.shutdown().await;
    mock.stop();
}

#[tokio::test]
async fn step_and_continue_apply_request_overrides_only_to_new_calls() {
    if !isolated("step_and_continue_apply_request_overrides_only_to_new_calls") {
        return;
    }
    let dir = TempDir::new().expect("tempdir");
    let vault = dir.path().join("creds");
    let (mock, calls) = services();
    let store = CredentialStore::open_vault_only(vault.clone());
    add_provider(&store, &mock, "old-ep");
    add_provider(&store, &mock, "new-ep");
    let mut server = Daemon::start(&dir, &vault, 5.0).await;
    let source = "---\nname: steps\ndescription: Three replies\nrunvil: 0\n\
        models:\n  fast:\n    fallback: default\n---\n\n\
        ## Saved\n\n```lua\nvar.a = models.infer('one')\n```\n\n\
        ## Middle\n\n```lua\nvar.b = models.infer('two')\n```\n\n\
        ## Finish\n\n```lua\n\
        local c = models.infer(models.get('fast'), 'three')\n\
        return var.a .. ':' .. var.b .. ':' .. c\n```\n";
    let parent = server
        .call(
            "runvil_run",
            json!({
                "source":source, "model":"old-ep/former", "stop_after":"Saved"
            }),
        )
        .await;
    assert_eq!(parent["status"], "paused", "{parent}");
    let step = server
        .call(
            "runvil_replay",
            json!({
                "run_id":parent["run_id"], "step":"section", "model":"new-ep/middle"
            }),
        )
        .await;
    assert_eq!(step["status"], "paused", "{step}");
    assert_eq!(step["section"], "Middle");
    assert_eq!(step["parent_run_id"], parent["run_id"]);
    assert!(step["pause_seq"].is_u64());
    assert!(
        step["next_step"]
            .as_str()
            .unwrap()
            .contains("runvil_replay")
    );
    let done = server
        .call(
            "runvil_replay",
            json!({
                "run_id":step["run_id"], "roles":{"fast":"new-ep/final"}
            }),
        )
        .await;
    assert_eq!(done["output"], "former:middle:final", "{done}");
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        [
            "/old-ep/v1/chat/completions former one",
            "/new-ep/v1/chat/completions middle two",
            "/new-ep/v1/chat/completions final three",
        ]
    );
    // Fork again from the same pause. The effect step saves the answer, so
    // continuing the new child offline must not contact the provider again.
    let effect = server
        .call(
            "runvil_replay",
            json!({
                "run_id":step["run_id"], "step":"effect", "roles":{"fast":"new-ep/effect"}
            }),
        )
        .await;
    assert_eq!(effect["status"], "paused", "{effect}");
    assert_eq!(effect["parent_run_id"], step["run_id"]);
    let resumed = server
        .call(
            "runvil_replay",
            json!({"run_id":effect["run_id"], "offline":true}),
        )
        .await;
    assert_eq!(resumed["output"], "former:middle:effect", "{resumed}");
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        ["/new-ep/v1/chat/completions effect three"]
    );
    server.handle.shutdown().await;
    mock.stop();
}
