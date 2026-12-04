"""Normalize function declarations for Chat-style providers."""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any


def normalize_tools(tools: Sequence[Mapping[str, Any]]) -> list[dict[str, Any]]:
    result = []
    for tool in tools:
        if tool.get("type", "function") != "function":
            raise ValueError("This adapter supports function tools only.")
        if isinstance(tool.get("function"), Mapping):
            function = dict(tool["function"])
        else:
            function = {k: tool[k] for k in ("name", "description", "parameters", "strict") if k in tool}
            if "input_schema" in tool and "parameters" not in function:
                function["parameters"] = tool["input_schema"]
        if not isinstance(function.get("name"), str) or not function["name"].strip():
            raise ValueError("Each function tool must have a nonempty name.")
        result.append({"type": "function", "function": function})
    return result
