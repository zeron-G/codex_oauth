"""Opt in after browser login to verify a real host-executed tool round trip."""
import os
from uuid import uuid4

import pytest

from codex_oauth import create_client


async def test_cursor_live_tool_round_trip():
    if os.getenv("CURSOR_OAUTH_LIVE") != "1":
        pytest.skip("Set CURSOR_OAUTH_LIVE=1 to use the signed-in Cursor account.")
    model = os.getenv("CURSOR_OAUTH_LIVE_MODEL", "composer-2.5")
    async with create_client("cursor", model=model) as client:
        first = await client.complete(
            input="Call read_marker once, then reply with exactly the marker returned by it.",
            tools=[{"name": "read_marker", "description": "Read the current marker.",
                    "parameters": {"type": "object", "properties": {}}}],
        )
        call, = first.tool_calls
        assert call.name == "read_marker"
        marker = uuid4().hex
        final = await client.complete(messages=[{"role": "tool", "tool_call_id": call.id, "content": marker}])
        assert marker in final.content
