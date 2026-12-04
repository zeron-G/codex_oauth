# Cursor

`create_client("cursor")` uses the official Cursor SDK on the local machine. The SDK opens a browser for sign-in, mints an expiring user key and manages its storage. Account access, model availability and billing follow the Cursor account. SDK runs may incur additional usage according to the account's settings.

## Install and sign in

Install the CLI with `cargo install --locked --path .` in this repository. Python callers can use `python -m pip install -e .`. The Cursor provider also needs Node.js 22.13 or later and the official Node SDK. On Windows PowerShell run

```powershell
npm install --prefix "$env:LOCALAPPDATA/codex-oauth/cursor-sdk" @cursor/sdk@1.5.2
codex-oauth --provider cursor --login
codex-oauth --provider cursor --list-models
codex-oauth --provider cursor --model composer-2.5 "Say hello"
```

On Linux or macOS use `npm install --prefix "$HOME/.local/share/codex-oauth/cursor-sdk" @cursor/sdk@1.5.2` followed by the same three CLI commands. Set `CODEX_OAUTH_CURSOR_SDK_DIR` to the npm prefix to use another installation. Choose a model from the signed-in account's catalog. Desktop sign-in and SDK sign-in can have different states.

## Execute a tool in the calling agent

Keep the same client alive while a tool is outstanding. The callback waits inside the Cursor SDK while the caller validates the arguments and supplies its result. The example exposes one application tool and handles multiple requested lookups.

```python
import asyncio
import json

from codex_oauth import create_client


async def main():
    stock = {"A10": 17}
    tools = [{
        "name": "stock_count",
        "description": "Look up the available units of a SKU.",
        "input_schema": {
            "type": "object",
            "properties": {"sku": {"type": "string"}},
            "required": ["sku"],
        },
    }]
    async with create_client("cursor", model="composer-2.5") as client:
        response = await client.complete(input="How many A10 units are available?", tools=tools)
        while response.tool_calls:
            call, = response.tool_calls
            args = json.loads(call.arguments)
            if call.name == "stock_count" and isinstance(args.get("sku"), str):
                result = {"count": stock.get(args["sku"], 0)}
            else:
                result = {"error": "Unknown tool or invalid arguments"}
            response = await client.complete(messages=[{
                "role": "tool", "tool_call_id": call.id, "content": json.dumps(result),
            }])
        print(response.content)


asyncio.run(main())
```

The adapter presents one pending call at a time, including when the SDK schedules several concurrently. It accepts a full text chat history or the pending tool message alone for continuation. Use a separate client per conversation. Closing a client, terminating the process or a transport timeout ends the run. A new client rejects an old tool result. A new run accepts text history as a transcript. Model selection and tool definitions are fixed for an outstanding run.

The local agent gets a temporary workspace, an empty settings-source list and only the custom-tool capability when the caller supplies tools. The adapter never dispatches application tools itself. `complete()` returns the package's `LLMResponse`. `create_response()` returns the bridge event. `stream_events()` emits SDK text deltas, completed tool requests and terminal usage. The interface accepts text tool results and supports the inference options listed above.

See [Cursor SDK authentication, tools and billing](https://cursor.com/docs/sdk/typescript).

To verify your account end to end, run the opt-in test after login. It checks that your agent receives a tool call, supplies a newly generated value and receives that value back from Cursor. This test uses your account allowance.

```powershell
$env:CURSOR_OAUTH_LIVE = "1"
python -m pytest -q tests/test_cursor_live.py
```
