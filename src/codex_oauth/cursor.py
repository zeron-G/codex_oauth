"""Local Cursor SDK bridge with caller-executed function tools."""
from __future__ import annotations

import asyncio
import json
import os
from collections.abc import AsyncIterator, Mapping, Sequence
from contextlib import aclosing
from pathlib import Path
from typing import Any, Self

from .chat_tools import normalize_tools
from .types import LLMResponse, ToolCall, Usage

DEFAULT_CURSOR_MODEL = "composer-2.5"


class CursorError(RuntimeError):
    pass


class CursorOAuthClient:
    """Keep one instance per conversation until all outstanding tools have returned."""

    def __init__(self, *, model: str = DEFAULT_CURSOR_MODEL, timeout: float = 180):
        self.model = model
        if timeout <= 0:
            raise ValueError("timeout must be positive.")
        self.timeout = timeout
        self._process: asyncio.subprocess.Process | None = None
        self._pending: str | None = None
        self._active_model: str | None = None
        self._lock = asyncio.Lock()

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(self, *args: object) -> None:
        await self.aclose()

    async def aclose(self) -> None:
        proc, self._process = self._process, None
        self._pending = self._active_model = None
        if proc is None:
            return
        if proc.stdin:
            proc.stdin.close()
        try:
            await asyncio.wait_for(proc.wait(), 3)
        except TimeoutError:
            if proc.returncode is None:
                proc.kill()
            await proc.wait()

    async def _write(self, message: dict[str, Any]) -> None:
        assert self._process and self._process.stdin
        self._process.stdin.write((json.dumps(message, ensure_ascii=False) + "\n").encode())
        await self._process.stdin.drain()

    async def _start(self, message: dict[str, Any]) -> None:
        env = dict(os.environ)
        # The SDK otherwise prefers an ambient API key to its browser login.
        env.pop("CURSOR_API_KEY", None)
        self._process = await asyncio.create_subprocess_exec(
            "node", str(Path(__file__).with_name("cursor_bridge.cjs")),
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
            stderr=None if message.get("action") == "login" else asyncio.subprocess.DEVNULL,
            limit=16 * 1024 * 1024, env=env,
        )
        await self._write(message)

    async def _read(self) -> dict[str, Any]:
        assert self._process and self._process.stdout
        try:
            line = await asyncio.wait_for(self._process.stdout.readline(), self.timeout)
        except TimeoutError:
            raise CursorError("Cursor SDK timed out waiting for a response.") from None
        if not line:
            raise CursorError("Cursor SDK bridge exited before responding. Check Node and the SDK installation.")
        event = json.loads(line)
        if event.get("type") == "error":
            errors = {
                "sdk_unavailable": "Install @cursor/sdk in the configured SDK directory (see docs/cursor.md).",
                "login_required": "Run codex-oauth --provider cursor --login to sign in.",
                "run_failed": "Cursor did not finish the run. Check model access and account usage.",
            }
            raise CursorError(errors.get(event.get("code"), "Cursor SDK request failed; no retry was attempted."))
        return event

    async def _account_action(self, action: str) -> dict[str, Any]:
        async with self._lock:
            if self._pending:
                raise ValueError("Finish the pending Cursor tool call first.")
            try:
                await self._start({"action": action})
                return await self._read()
            finally:
                await self.aclose()

    async def login(self) -> None:
        await self._account_action("login")

    async def list_models(self) -> dict[str, Any]:
        return {"data": (await self._account_action("models"))["data"]}

    async def _turn(
        self, *, messages: Sequence[Mapping[str, Any]] | None = None, input: str | None = None,
        instructions: str | None = None, model: str | None = None,
        tools: Sequence[Mapping[str, Any]] | None = None, extra_body: Mapping[str, Any] | None = None,
    ) -> AsyncIterator[dict[str, Any]]:
        if (messages is None) == (input is None) or (input is not None and not isinstance(input, str)):
            raise ValueError("Supply messages or a single text input.")
        if extra_body:
            raise ValueError("Cursor SDK does not accept extra_body inference parameters.")
        history = list(messages) if messages is not None else [{"role": "user", "content": input}]
        if not history:
            raise ValueError("messages must not be empty.")
        async with self._lock:
            selected = model or self._active_model or self.model
            if self._pending:
                reply = history[-1]
                if (selected != self._active_model or reply.get("role") != "tool"
                        or reply.get("tool_call_id") != self._pending or not isinstance(reply.get("content"), str)):
                    raise ValueError("Return the pending Cursor tool ID with a text result on the same client and model.")
                request = {"id": self._pending, "content": reply["content"]}
            else:
                if history[-1].get("role") == "tool":
                    raise ValueError("This client has no matching live Cursor tool call.")
                if history[-1].get("role") != "user":
                    raise ValueError("A new Cursor run must end with a user message.")
                system = [instructions] if instructions else []
                turns = []
                for entry in history:
                    role, content = entry.get("role"), entry.get("content")
                    if role in ("system", "developer") and isinstance(content, str):
                        system.append(content)
                    elif role in ("user", "assistant", "tool") and (content is None or isinstance(content, str)):
                        turns.append(dict(entry))
                    else:
                        raise ValueError("Cursor supports text messages and tool history.")
                if not isinstance(turns[-1].get("content"), str) or not turns[-1]["content"].strip():
                    raise ValueError("Cursor requires a nonempty user prompt.")
                functions = normalize_tools(tools or [])
                names = [fn["function"]["name"] for fn in functions]
                if len(names) != len(set(names)):
                    raise ValueError("Duplicate function tool name.")
                prompt = turns[0]["content"] if len(turns) == 1 else (
                    "Continue this conversation from its last user message:\n" + json.dumps(turns, ensure_ascii=False)
                )
                request = {"action": "run", "model": selected, "tools": functions,
                           "system": "\n\n".join(system), "prompt": prompt}
            try:
                if self._pending:
                    await self._write(request)
                else:
                    await self._start(request)
                    self._active_model = selected
                while True:
                    event = await self._read()
                    if event["type"] == "text":
                        yield event
                        continue
                    if event["type"] == "tool":
                        self._pending = event["id"]
                        break
                    if event["type"] == "done":
                        await self.aclose()
                        break
                    raise CursorError("Unexpected Cursor SDK event.")
            except BaseException:
                await self.aclose()
                raise
        yield event

    async def complete(self, **kwargs: Any) -> LLMResponse:
        text = []
        async with aclosing(self._turn(**kwargs)) as events:
            async for event in events:
                if event["type"] == "text":
                    text.append(event["delta"])
                elif event["type"] == "tool":
                    call = ToolCall(event["id"], event["name"], event["arguments"])
                    return LLMResponse("".join(text), self._active_model or self.model, tool_calls=[call], raw=event)
                else:
                    return LLMResponse(event["content"] or "".join(text), event["model"],
                                       usage=Usage.from_response_usage(event.get("usage")), raw=event)
        raise CursorError("Cursor ended without a terminal event.")

    async def create_response(self, **kwargs: Any) -> dict[str, Any]:
        return (await self.complete(**kwargs)).raw

    async def stream_events(self, **kwargs: Any) -> AsyncIterator[dict[str, Any]]:
        """Emit SDK text deltas, complete function calls and terminal usage."""
        saw_text = False
        async with aclosing(self._turn(**kwargs)) as events:
            async for event in events:
                if event["type"] == "text":
                    saw_text = True
                    yield {"type": "response.output_text.delta", "delta": event["delta"]}
                elif event["type"] == "tool":
                    yield {"type": "function_call", "call_id": event["id"], "name": event["name"],
                           "arguments": event["arguments"]}
                else:
                    if not saw_text and event["content"]:
                        yield {"type": "response.output_text.delta", "delta": event["content"]}
                    yield {"type": "response.completed", "model": event["model"], "usage": event.get("usage")}
