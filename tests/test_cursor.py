"""Exercise the installed Python/Node bridge without an account or a network call."""
import json
import shutil

import pytest

from codex_oauth import CursorError, CursorOAuthClient, create_client
from codex_oauth.cli import build_parser, run

# Only the vendor SDK is replaced. The shipped bridge, JSON lines, callbacks,
# subprocess lifetime, and Python completion parser all participate in these tests.
SDK = """
exports.Cursor = {
  auth: {
    status: async () => ({status: process.env.TEST_LOGIN || "logged-in"}),
    login: async () => ({apiKey: "must-never-appear"}),
  },
  models: {list: async () => [{id: "composer-test"}]},
};
exports.Agent = {create: async ({tools, local, model, systemPrompt}) => {
  if (process.env.CURSOR_API_KEY || local.settingSources.length) throw Error("wrong credentials or settings");
  return {close() {}, send: async prompt => ({
    async *stream() {
      if (prompt === "streaming") {
        for (const text of ["one", "two"]) yield {type: "assistant", message: {content: [{type: "text", text}]}};
      }
    },
    wait: async () => {
    if (prompt === "fail") throw Error("secret-detail-must-not-appear");
    if (!Object.keys(local.customTools).length) {
      if (tools.length) throw Error("ambient tools");
      return {status: "finished", model, result: prompt};
    }
    if (tools.join(",") !== "mcp" || systemPrompt !== "Use my tools") throw Error("bad configuration");
    const lookup = local.customTools.lookup;
    if (lookup.inputSchema.type !== "object") throw Error("missing schema");
    const values = await Promise.all(["one","two"].map(id => lookup.execute({id})));
    return {status: "finished", model, result: values.join("/"),
            usage: {inputTokens: 3, outputTokens: 4, totalTokens: 7}};
  }})};
}};
"""


@pytest.fixture
def cursor_sdk(tmp_path, monkeypatch):
    if not shutil.which("node"):
        pytest.skip("Node is required to exercise the Cursor SDK bridge.")
    package = tmp_path / "node_modules" / "@cursor" / "sdk"
    package.mkdir(parents=True)
    (package / "index.js").write_text(SDK, encoding="utf-8")
    monkeypatch.setenv("CODEX_OAUTH_CURSOR_SDK_DIR", str(tmp_path))
    monkeypatch.setenv("CURSOR_API_KEY", "unrelated-credential")


async def test_parallel_tools_and_recoverable_wrong_reply(cursor_sdk):
    async with create_client("cursor") as client:
        assert isinstance(client, CursorOAuthClient)
        history = [{"role": "user", "content": "Look up the two IDs"}]
        reply = await client.complete(messages=history, model="other-model", instructions="Use my tools",
                                      tools=[{"name": "lookup", "input_schema": {"type": "object"}}])
        seen = set()
        while reply.tool_calls:
            call, = reply.tool_calls
            assert call.name == "lookup" and call.id not in seen
            seen.add(call.id)
            with pytest.raises(ValueError, match="pending Cursor tool"):
                await client.complete(messages=[{"role": "tool", "tool_call_id": "wrong", "content": "bad"}])
            value = json.loads(call.arguments)["id"]
            history.extend([{"role": "assistant", "content": None, "tool_calls": [{
                "id": call.id, "type": "function", "function": {"name": call.name, "arguments": call.arguments},
            }]}, {"role": "tool", "tool_call_id": call.id, "content": value.upper()}])
            reply = await client.complete(messages=history)
        assert len(seen) == 2 and reply.content == "ONE/TWO"
        assert reply.usage.total_tokens == 7 and reply.model == "other-model"


async def test_cleanup_rejects_stale_tool_result(cursor_sdk):
    client = CursorOAuthClient()
    result = await client.complete(input="look", instructions="Use my tools", tools=[{"name": "lookup"}])
    await client.aclose()
    with pytest.raises(ValueError, match="no matching live"):
        await client.complete(messages=[{"role": "tool", "tool_call_id": result.tool_calls[0].id, "content": "late"}])


async def test_error_and_new_run(cursor_sdk):
    async with CursorOAuthClient() as client:
        with pytest.raises(CursorError, match="SDK request failed"):
            await client.complete(input="fail")
        assert (await client.complete(input="recovered")).content == "recovered"


@pytest.mark.parametrize("flags,expected", [
    (["--login"], "login completed"), (["--list-models"], "composer-test"),
    (["--stream", "hello"], "hello"), (["--json", "hello"], '"content": "hello"'),
])
async def test_cli_cursor(cursor_sdk, flags, expected, capsys):
    assert await run(build_parser().parse_args(["--provider", "cursor", *flags])) == 0
    output = capsys.readouterr().out
    assert expected in output and "must-never-appear" not in output


async def test_signed_out(cursor_sdk, monkeypatch):
    monkeypatch.setenv("TEST_LOGIN", "logged-out")
    async with CursorOAuthClient() as client:
        with pytest.raises(CursorError, match="--login"):
            await client.list_models()


async def test_stream_emits_real_deltas_and_one_terminal_event(cursor_sdk):
    async with CursorOAuthClient() as client:
        events = [event async for event in client.stream_events(input="streaming")]
    assert [event["delta"] for event in events if "delta" in event] == ["one", "two"]
    assert events[-1]["type"] == "response.completed"
