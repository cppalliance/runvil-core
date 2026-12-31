"""From the repository root: python crates-tools/help/tests/optimizer.py"""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


ROOT = Path(__file__).resolve().parents[3]
DEBUG = ROOT / "target/debug"
AGENT = DEBUG / ("runvil.exe" if os.name == "nt" else "runvil")
PLUGIN = DEBUG / {
    "win32": "plugin_helpbench.dll",
    "darwin": "libplugin_helpbench.dylib",
}.get(sys.platform, "libplugin_helpbench.so")
WORKSPACE = Path("crates-tools/help/optimizer")
PAGE = "manual/sections.md"
OLD = "Original fixture passage with redundant text."
NEW = "Shorter fixture."
TYPO = "manual/sectons"
HINT = f"Unknown help topic `{TYPO}`. Try `manual/sections`."


def lines(path):
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]


def answer(round_id, index):
    return f"reply-{round_id}-{index:03}"


def topics(index):
    return [TYPO] if index == 0 else ["manual/sections"]


class Provider:
    def __init__(self, reject):
        self.reject = reject
        self.round = 0
        self.read = False
        self.active = set()
        self.started = [set(), set()]
        self.peak = [0, 0]
        self.grades = [[], []]
        self.lock = threading.Lock()
        self.errors = []

    def worker(self, body):
        assert body["model"] == "unsloth/Llama-3.2-3B-Instruct-GGUF"
        tool, = body["tools"]
        assert tool["function"]["name"] == "help"
        assert set(tool["function"]["parameters"]["properties"]) == {"topics"}
        messages = body["messages"]
        history = json.dumps(messages)
        assert "private-grade-" not in history and "reply-" not in history
        tag, = re.findall(r"trial-(\d{3})", history)
        index = int(tag)
        roles = [m["role"] for m in messages if m["role"] != "system"]
        r = self.round
        call_id = f"lookup-{r}-{tag}"
        if roles == ["user"]:
            assert index not in self.started[r]
            self.started[r].add(index)
            self.active.add(index)
            self.peak[r] = max(self.peak[r], len(self.active))
            assert self.peak[r] <= 20
            call = {"type": "function", "id": call_id, "function": {
                "name": "help", "arguments": json.dumps({"topics": topics(index)})}}
            if body.get("stream"):
                call["index"] = 0
            return {"tool_calls": [call]}

        assert roles == ["user", "assistant", "tool"], roles
        assert messages[-1]["tool_call_id"] == call_id
        result = json.dumps(messages[-1]["content"])
        assert (HINT if index == 0 else (OLD, NEW)[r]) in result, result[:300]
        self.active.remove(index)
        return {"content": answer(r, index)}

    def driver(self, body):
        assert body["model"] == "gpt-6.3-astra"
        r = self.round
        assert not self.active and len(self.started[r]) == 100
        history = json.dumps(body["input"])
        tools = {t["name"] for t in body.get("tools", [])}
        if not tools:
            index = len(self.grades[r])
            assert f"private-grade-{index:03}" in history
            assert answer(r, index) in history
            # Both runs fix task 1. The second also breaks task 2, so a
            # cheaper tree with equal total correctness must still lose.
            passed = index != 1 if r == 0 else not (self.reject and index == 2)
            self.grades[r].append(passed)
            return {"type": "message", "role": "assistant", "id": f"grade-{r}-{index}",
                    "content": [{"type": "output_text", "text": "PASS" if passed else "FAIL"}]}

        assert tools == {"read_page", "edit"} and r == 0 and len(self.grades[0]) == 100
        args = {"path": PAGE}
        if not self.read:
            name = "read_page"
            self.read = True
        else:
            assert any(item.get("type") == "function_call_output" and OLD in str(item["output"])
                       for item in body["input"])
            name = "edit"
            args.update(old=OLD, new=NEW)
            self.round = 1
        return {"type": "function_call", "id": f"fc_{name}", "call_id": f"call_{name}",
                "name": name, "arguments": json.dumps(args)}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_POST(self):
        provider = self.server.provider
        if self.server.cancel:
            self.close_connection = True
            self.server.release.wait(30)
            return
        try:
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            stream = body.get("stream", False)
            with provider.lock:
                if self.path == "/strong/v1/chat/completions":
                    message = provider.worker(body)
                    message["role"] = "assistant"
                    finish = "tool_calls" if "tool_calls" in message else "stop"
                    choice = {"index": 0, "finish_reason": finish,
                              "delta" if stream else "message": message}
                    reply = {"model": body["model"], "choices": [choice]}
                else:
                    assert self.path == "/default/v1/responses", self.path
                    reply = {"status": "completed", "error": None, "output": [provider.driver(body)]}
                    if stream:
                        reply = {"type": "response.completed", "response": reply}
            data = json.dumps(reply)
            if stream:
                data = f"data: {data}\n\n"
                if "choices" in reply:
                    data += "data: [DONE]\n\n"
            payload = data.encode()
        except Exception:
            provider.errors.append(traceback.format_exc())
            self.send_error(400)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream" if stream else "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def stage(root):
    (root / "plugins").mkdir()
    shutil.copy(PLUGIN, root / "plugins")
    (root / "help-work").mkdir()
    shutil.copytree(ROOT / "help", root / "help")
    page = root / "help" / PAGE
    text = page.read_text(encoding="utf-8")
    heading = text.index("\n", text.index("\n# ") + 1)
    page.write_bytes((text[:heading] + "\n\n" + OLD + text[heading:]).encode())
    workspace = root / WORKSPACE
    workspace.mkdir(parents=True)
    for name in ("runvil.toml", "optimize.md"):
        shutil.copy(ROOT / WORKSPACE / name, workspace)
    rows = lines(ROOT / WORKSPACE / "tasks.jsonl")
    assert len(rows) == len({row["id"] for row in rows}) == 100, len(rows)
    for index, row in enumerate(rows):
        row["task"] = f"trial-{index:03} " + row["task"]
        row["criteria"] = f"private-grade-{index:03} " + row["criteria"]
    (workspace / "tasks.jsonl").write_bytes(
        "".join(json.dumps(row, ensure_ascii=False) + "\n" for row in rows).encode())
    return rows


def launch(root, provider, cancel=False):
    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        server.provider = provider
        server.cancel = cancel
        server.release = threading.Event()
        url = f"http://127.0.0.1:{server.server_port}"
        env = {key: os.environ[key] for key in ("SystemRoot", "WINDIR") if key in os.environ}
        for key in ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP", "TMP", "TMPDIR"):
            env[key] = str(root)
        env.update(RUNVIL_CREDENTIALS_DIR=str(root / "credentials"),
                   RUNVIL_EMBEDDINGS_DIR=str(root / "disabled-cache"),
                   HF_ENDPOINT=url, NO_PROXY="127.0.0.1",
                   OPENAI_BASE_URL=url + "/default/v1", UNSLOTH_BASE_URL=url + "/strong/v1")
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            result = subprocess.run(
                [AGENT, "run", "optimize.md", "--workspace", WORKSPACE, "--workdir", root,
                 "--plugins-dir", root / "plugins", "--no-user-plugins", "--no-system-plugins",
                 "--no-keyring", "--no-daemon", *(["--timeout", "2"] if cancel else [])],
                cwd=root, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
        finally:
            server.release.set()
            server.shutdown()
            thread.join()
        assert not provider.errors, provider.errors[0]
        if cancel:
            assert result.returncode != 0
            assert re.search(b"timeout|timed out|cancel", result.stderr, re.I), result.stderr
            return
        assert result.returncode == 0, result.stderr.decode(errors="replace")
        return json.loads(result.stdout)


def pages(directory):
    return {path.relative_to(directory).as_posix(): path.read_text(encoding="utf-8")
            for path in directory.rglob("*.md")}


def check(root, reject):
    rows = stage(root)
    source = pages(root / "help")
    provider = Provider(reject)
    report = launch(root, provider)
    comparison, = (root / "help-work").glob("*/comparison.json")
    assert json.loads(comparison.read_bytes()) == report
    assert report["directory"] == "/help-work/" + comparison.parent.name
    assert report["concurrency"] == 20 and report["edited"] == PAGE
    assert pages(root / "help") == source
    for r, label in enumerate(("baseline", "candidate")):
        assert provider.started[r] == set(range(100))
        assert 1 < provider.peak[r] <= 20, provider.peak
        assert len(provider.grades[r]) == 100
        tree = comparison.parent.with_name(comparison.parent.name + "-" + label)
        expected = source.copy()
        if r:
            expected[PAGE] = expected[PAGE].replace(OLD, NEW)
        assert pages(tree) == expected, label
        trials = lines(comparison.parent / f"{label}.jsonl")
        assert [trial["id"] for trial in trials] == [row["id"] for row in rows]
        total = 0
        for i, trial in enumerate(trials):
            assert trial["status"] == "answered" and trial["answer"] == answer(r, i)
            assert trial["pass"] == provider.grades[r][i]
            lookup, = trial["trace"]
            assert lookup["topics"] == topics(i)
            if i == 0:
                assert lookup["excerpt"] == HINT and lookup["bytes"] == len(HINT.encode())
            else:
                assert (OLD, NEW)[r] in lookup["excerpt"]
            total += lookup["bytes"]
        assert report[label] == {"correct": sum(provider.grades[r]), "bytes": total,
                                 "queries": 100, "failed": 0, "exhausted": 0}
    assert report["baseline"]["bytes"] - report["candidate"]["bytes"] == 99 * (len(OLD) - len(NEW))
    assert report["regressions"] == ([rows[2]["id"]] if reject else [])
    assert report["winner"] == ("baseline" if reject else "candidate")
    assert report["tree"] == report["directory"] + "-" + report["winner"]
    print(f"Winner: {report['winner']}, peak active trials: {provider.peak}")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run with Python assertions enabled.")
    for reject in (False, True):
        with tempfile.TemporaryDirectory() as directory:
            check(Path(directory).resolve(), reject)
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory).resolve()
        stage(root)
        original = pages(root / "help")
        prior = root / "help-work/prior/comparison.json"
        prior.parent.mkdir()
        prior.write_bytes(b'{"winner":"baseline"}')
        launch(root, Provider(False), cancel=True)
        assert pages(root / "help") == original
        assert list((root / "help-work").glob("*/comparison.json")) == [prior]
        assert prior.read_bytes() == b'{"winner":"baseline"}'
