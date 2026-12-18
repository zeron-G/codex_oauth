"""Run the Cargo binary against the same isolated wire fixtures as the Python CLI."""
import json
import os
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs

import pytest

BINARY = os.environ.get("CODEX_OAUTH_TEST_BINARY")
pytestmark = pytest.mark.skipif(not BINARY, reason="Build the Rust CLI and set CODEX_OAUTH_TEST_BINARY")
ROOT = Path(__file__).resolve().parents[1]
SCOPE = "https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828"


@pytest.fixture
def local_env(tmp_path):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CODEX_OAUTH_", "GROK_OAUTH_", "GROK_HOME"))}
    env.update(PYTHONPATH=str(ROOT / "src"), PYTHONIOENCODING="utf-8",
               CODEX_OAUTH_AUTH_JSON=str(tmp_path / "codex.json"), GROK_OAUTH_AUTH_JSON=str(tmp_path / "grok.json"),
               NO_PROXY="127.0.0.1,localhost", no_proxy="127.0.0.1,localhost")
    return env


@pytest.fixture
def upstream():
    calls = []
    queue = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            body = self.rfile.read(int(self.headers.get("content-length", "0")))
            calls.append((self.path, self.headers, body))
            status, kind, data = queue.pop(0) if queue else (500, "text/plain", "unexpected request")
            payload = (json.dumps(data) if kind == "application/json" else data).encode()
            self.send_response(status)
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        do_GET = do_POST

        def log_message(self, *_):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_port}", queue, calls
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def cli(args, env, *, native=True, stdin=""):
    command = [BINARY] if native else [sys.executable, "-m", "codex_oauth.cli"]
    return subprocess.run([*command, *args], input=stdin, text=True, encoding="utf-8",
                          capture_output=True, timeout=15, env=env, check=False)


def event(value):
    return "data: " + json.dumps(value) + "\n\n"


@pytest.mark.parametrize("provider", ["codex", "grok"])
@pytest.mark.parametrize("mode", ["--json", "--stream"])
def test_same_cli_outputs_and_wire_requests(upstream, local_env, provider, mode):
    base, queue, calls = upstream
    local_env.update(CODEX_OAUTH_ACCESS_TOKEN="codex-fixture", CODEX_OAUTH_ACCOUNT_ID="account-fixture",
                     GROK_OAUTH_ACCESS_TOKEN="grok-fixture")
    if provider == "codex":
        response = {"model": "m", "usage": {"input_tokens": 2, "output_tokens": 3},
                    "output": [{"type": "function_call", "call_id": "id", "name": "f", "arguments": "{}"}]}
        payload = event({"type": "response.output_text.delta", "delta": "你好"}) + event(
            {"type": "response.completed", "response": response})
        wire = (200, "text/event-stream", payload)
    elif mode == "--stream":
        wire = (200, "text/event-stream", event({"choices": [{"index": 0, "delta": {"content": "你好"}}]}) + "data: [DONE]\n\n")
    else:
        wire = (200, "application/json", {"model": "m", "choices": [{"message": {"content": "你好", "tool_calls": [
            {"id": "id", "function": {"name": "f", "arguments": "{}"}}]}}], "usage": {"prompt_tokens": 2, "completion_tokens": 3}})
    queue.extend([wire, wire])
    args = ["--provider", provider, "--base-url", base, "--system", "instructions", mode]
    native = cli(args, local_env, stdin="test prompt")
    python = cli(args, local_env, native=False, stdin="test prompt")
    assert native.returncode == python.returncode == 0, (native.stderr, python.stderr)
    assert (json.loads(native.stdout) == json.loads(python.stdout)) if mode == "--json" else native.stdout == python.stdout
    assert len(calls) == 2
    first, second = calls
    assert first[0] == second[0]
    assert json.loads(first[2]) == json.loads(second[2])
    for name in ["authorization", "chatgpt-account-id", "content-type", "accept"]:
        assert first[1].get(name) == second[1].get(name)


@pytest.mark.parametrize("provider,shape", [("codex", "nested"), ("codex", "flat"),
                                            ("grok", "scoped"), ("grok", "nested"), ("grok", "flat")])
def test_401_rotation_and_cache_preservation(upstream, local_env, tmp_path, provider, shape):
    base, queue, calls = upstream
    field = "key" if shape == "scoped" else "access_token"
    entry = {field: "old", "refresh_token": "refresh", "keep": "metadata"}
    cache = {SCOPE: entry, "other": {"key": "keep"}} if shape == "scoped" else {"tokens": entry} if shape == "nested" else entry
    path = tmp_path / "fixture.json"
    path.write_text(json.dumps(cache))
    local_env[provider.upper() + "_OAUTH_REFRESH_URL"] = base + "/refresh"
    queue.extend([(401, "text/plain", "private error"), (200, "application/json",
                  {"access_token": "new", "refresh_token": "rotated", "id_token": "new-id", "expires_in": 3600})])
    if provider == "grok":
        queue.append((200, "application/json", {"data": [{"id": "fixture"}]}))
        action = ["--list-models"]
    else:
        queue.append((200, "text/event-stream", event({"type": "response.completed", "response": {"output": []}})))
        action = ["--json", "hello"]
    result = cli(["--provider", provider, "--base-url", base, "--auth-path", str(path), *action], local_env)
    assert result.returncode == 0, result.stderr
    assert len(calls) == 3
    assert calls[0][1]["authorization"] == "Bearer old"
    assert calls[2][1]["authorization"] == "Bearer new"
    assert calls[1][0] == "/refresh" and calls[1][1].get("authorization") is None
    if provider == "grok":
        assert parse_qs(calls[1][2].decode())["refresh_token"] == ["refresh"]
    else:
        assert json.loads(calls[1][2])["refresh_token"] == "refresh"
    updated = json.loads(path.read_text())
    rotated = updated[SCOPE] if shape == "scoped" else updated.get("tokens", updated)
    assert (rotated[field], rotated["refresh_token"], rotated["id_token"], rotated["keep"]) == ("new", "rotated", "new-id", "metadata")
    if shape == "scoped":
        assert updated["other"] == {"key": "keep"}


@pytest.mark.parametrize("tail", ["", "data: not-json\n\n", 'data: {"error":"private error"}\n\n'])
def test_partial_stream_fails_without_replay(upstream, local_env, tail):
    base, queue, calls = upstream
    local_env["GROK_OAUTH_ACCESS_TOKEN"] = "fixture"
    queue.append((200, "text/event-stream", event({"choices": [{"delta": {"content": "first"}}]}) + tail))
    result = cli(["--provider", "grok", "--base-url", base, "--stream", "hello"], local_env)
    assert result.returncode == 1 and result.stdout == "first"
    assert len(calls) == 1 and "private error" not in result.stderr


def test_empty_stdin_and_invalid_provider(local_env):
    assert cli([], local_env).returncode == 2
    assert cli(["--provider", "invalid"], local_env).returncode == 2
    assert cli(["--provider", "cursor", "--auth-path", "unused", "--login"], local_env).returncode == 1


@pytest.mark.parametrize("status", [302, 403, 426, 429, 503])
def test_non_401_status_is_terminal(upstream, local_env, status):
    base, queue, calls = upstream
    local_env.update(GROK_OAUTH_ACCESS_TOKEN="fixture", GROK_OAUTH_REFRESH_TOKEN="rotation")
    queue.append((status, "text/plain", "private body"))
    result = cli(["--provider", "grok", "--base-url", base, "--list-models"], local_env)
    assert result.returncode == 1 and str(status) in result.stderr
    assert "private body" not in result.stderr and len(calls) == 1


@pytest.mark.parametrize("bad", [{"access_token": ""}, {"refresh_token": "only"},
                                 {"access_token": "new", "refresh_token": ""},
                                 {"access_token": "new", "expires_in": -1},
                                 {"access_token": "new", "token_type": "unsupported"}])
def test_invalid_refresh_keeps_original_file(upstream, local_env, tmp_path, bad):
    base, queue, calls = upstream
    path = tmp_path / "expired.json"
    before = json.dumps({"access_token": "old", "refresh_token": "rotation", "expires_at": 0})
    path.write_text(before)
    local_env["GROK_OAUTH_REFRESH_URL"] = base + "/refresh"
    queue.append((200, "application/json", bad))
    result = cli(["--provider", "grok", "--base-url", base, "--auth-path", str(path), "--list-models"], local_env)
    assert result.returncode == 1 and path.read_text() == before
    assert [c[0] for c in calls] == ["/refresh"]


def test_second_401_ends_retry_and_env_rotation_stays_in_memory(upstream, local_env, tmp_path):
    base, queue, calls = upstream
    path = tmp_path / "unrelated.json"
    path.write_text("untouched")
    local_env.update(GROK_OAUTH_ACCESS_TOKEN="old", GROK_OAUTH_REFRESH_TOKEN="rotation",
                     GROK_OAUTH_REFRESH_URL=base + "/refresh")
    queue.extend([(401, "text/plain", "private"), (200, "application/json", {"access_token": "new"}),
                  (401, "text/plain", "private")])
    result = cli(["--provider", "grok", "--base-url", base, "--auth-path", str(path), "--list-models"], local_env)
    assert result.returncode == 1 and "401" in result.stderr
    assert [c[0] for c in calls] == ["/models", "/refresh", "/models"]
    assert path.read_text() == "untouched"


def test_grok_multiline_and_final_unframed_event(upstream, local_env):
    base, queue, _ = upstream
    local_env["GROK_OAUTH_ACCESS_TOKEN"] = "fixture"
    queue.append((200, "text/event-stream", 'data:{"choices":[\ndata:{"delta":{"content":"ok"},"finish_reason":"stop"}]}'))
    result = cli(["--provider", "grok", "--base-url", base, "--stream", "hello"], local_env)
    assert result.returncode == 0 and result.stdout == "ok\n"
