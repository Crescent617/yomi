#!/usr/bin/env python3
"""Minimal OpenAI-compatible stub model for yomi's shell e2e eval.

Behaviour is driven by a spec file (path in $STUB_SPEC, JSON):
  {"tool": "shell", "arguments": {...}}

First request of a conversation (no tool message in the history) answers with
that tool call; any later request echoes the last tool result back as the
assistant text, so the eval can assert on what the tool actually returned.

Serves POST /v1/chat/completions as SSE. Logs each request body to $STUB_LOG.
"""
import json
import os
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def spec():
    with open(os.environ["STUB_SPEC"], encoding="utf-8") as handle:
        return json.load(handle)


def chunk(payload):
    return f"data: {json.dumps(payload, ensure_ascii=False)}\n\n".encode()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):  # keep stdout clean
        pass

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        with open(os.environ["STUB_LOG"], "ab") as handle:
            handle.write(raw + b"\n")

        body = json.loads(raw.decode("utf-8"))
        messages = body.get("messages") or []
        tool_results = [m for m in messages if m.get("role") == "tool"]

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()

        if tool_results:
            content = tool_results[-1].get("content")
            if not isinstance(content, str):
                content = json.dumps(content, ensure_ascii=False)
            self.wfile.write(
                chunk(
                    {
                        "id": "stub-2",
                        "choices": [
                            {
                                "index": 0,
                                "delta": {
                                    "role": "assistant",
                                    "content": "TOOL_RESULT_START\n"
                                    + content
                                    + "\nTOOL_RESULT_END",
                                },
                                "finish_reason": None,
                            }
                        ],
                    }
                )
            )
            self.wfile.write(
                chunk(
                    {
                        "id": "stub-2",
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                    }
                )
            )
        else:
            call = spec()
            arguments = json.dumps(call.get("arguments") or {}, ensure_ascii=False)
            self.wfile.write(
                chunk(
                    {
                        "id": "stub-1",
                        "choices": [
                            {
                                "index": 0,
                                "delta": {
                                    "role": "assistant",
                                    "tool_calls": [
                                        {
                                            "index": 0,
                                            "id": "call_stub_1",
                                            "type": "function",
                                            "function": {
                                                "name": call.get("tool", "shell"),
                                                "arguments": arguments,
                                            },
                                        }
                                    ],
                                },
                                "finish_reason": None,
                            }
                        ],
                    }
                )
            )
            self.wfile.write(
                chunk(
                    {
                        "id": "stub-1",
                        "choices": [
                            {"index": 0, "delta": {}, "finish_reason": "tool_calls"}
                        ],
                    }
                )
            )
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


if __name__ == "__main__":
    port = int(sys.argv[1])
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
