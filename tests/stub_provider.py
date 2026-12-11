"""A local stand-in for the Anthropic Messages API, for live OpenCode tests that must not reach a real model.

The stub answers the first request that offers tools with one `bash` tool call, then ends the turn once the
tool result comes back. It records every request, so a test can read the tool list the model saw and the tool
result OpenCode returned. It uses dummy data only.
"""

from __future__ import annotations

import http.server
import json
import threading
from typing import Any

TOOL_USE_ID = "toolu_bytemark_stub_1"
FINAL_TEXT = (
    "## Summary\nStub review of dummy data.\n\n## Action items\nNone.\n\n"
    "```opencode-review-result\n"
    '{"merge_risk":1,"max_severity":"none","blast_radius":{"reach":"local","safety_fact":"stub","proof_step":4,'
    '"proven":true},"findings":[]}\n'
    "```\n"
)


def _sse(event: str, data: dict[str, Any]) -> bytes:
    return f"event: {event}\ndata: {json.dumps(data)}\n\n".encode()


def _tool_result(messages: list[Any]) -> dict[str, Any] | None:
    for message in messages:
        content = message.get("content") if isinstance(message, dict) else None
        if not isinstance(content, list):
            continue
        for block in content:
            if isinstance(block, dict) and block.get("type") == "tool_result" and block.get("tool_use_id") == TOOL_USE_ID:
                return block
    return None


def tool_result_text(block: dict[str, Any]) -> str:
    content = block.get("content")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "\n".join(str(part.get("text", "")) for part in content if isinstance(part, dict))
    return ""


class StubProvider:
    """Serve the stub on 127.0.0.1 in a thread; `requests` holds each request body in order."""

    def __init__(self, command: str) -> None:
        self.command = command
        self.requests: list[dict[str, Any]] = []
        stub = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args: Any) -> None:
                pass

            def do_POST(self) -> None:  # noqa: N802 - http.server API
                length = int(self.headers.get("content-length") or 0)
                try:
                    body = json.loads(self.rfile.read(length) or b"{}")
                except ValueError:
                    body = {}
                stub.requests.append(body)
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.end_headers()
                self.wfile.write(stub.reply(body))

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.server.server_address[1]}/v1"

    def __enter__(self) -> "StubProvider":
        self.thread.start()
        return self

    def __exit__(self, *_exc: Any) -> None:
        self.server.shutdown()
        self.server.server_close()

    def reply(self, body: dict[str, Any]) -> bytes:
        wants_tool = bool(body.get("tools")) and _tool_result(body.get("messages") or []) is None
        start = {
            "type": "message_start",
            "message": {
                "id": f"msg_stub_{len(self.requests)}",
                "type": "message",
                "role": "assistant",
                "model": str(body.get("model") or "stub"),
                "content": [],
                "stop_reason": None,
                "stop_sequence": None,
                "usage": {"input_tokens": 1, "output_tokens": 1},
            },
        }
        out = _sse("message_start", start)
        if wants_tool:
            tool_input = json.dumps({"command": self.command, "description": "Run the fixture test and read git"})
            out += _sse(
                "content_block_start",
                {"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": TOOL_USE_ID, "name": "bash", "input": {}}},
            )
            out += _sse("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": tool_input}})
            stop_reason = "tool_use"
        else:
            out += _sse("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
            out += _sse("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": FINAL_TEXT}})
            stop_reason = "end_turn"
        out += _sse("content_block_stop", {"type": "content_block_stop", "index": 0})
        out += _sse("message_delta", {"type": "message_delta", "delta": {"stop_reason": stop_reason, "stop_sequence": None}, "usage": {"output_tokens": 1}})
        out += _sse("message_stop", {"type": "message_stop"})
        return out

    def offered_tools(self) -> set[str]:
        return {str(t.get("name")) for body in self.requests for t in (body.get("tools") or []) if isinstance(t, dict)}

    def tool_result(self) -> dict[str, Any] | None:
        for body in self.requests:
            block = _tool_result(body.get("messages") or [])
            if block is not None:
                return block
        return None
