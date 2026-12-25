#!/usr/bin/env python3
"""Codex の Responses API を模倣するローカルサーバー（Phase 0 PoC 用）。

実際のモデル API には接続せず、認証ヘッダーの確認・ツール呼び出し・
構造化 JSON の返却だけを再現する。秘密情報やトークンはログに出さない。
"""

from __future__ import annotations

import argparse
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any


DEFAULT_RESULT = json.dumps(
    {"verdict": "pass", "summary": "mock pass", "findings": []},
    ensure_ascii=False,
)


def _extract_tool_output(items: list[Any], call_id: str = "call-1") -> str | None:
    for item in items:
        if (
            isinstance(item, dict)
            and item.get("type") == "function_call_output"
            and item.get("call_id") == call_id
        ):
            output = item.get("output")
            return output if isinstance(output, str) else json.dumps(output, ensure_ascii=False)
    return None


def _extract_probe_report(output: str) -> dict[str, Any] | None:
    start = output.find("{")
    end = output.rfind("}")
    if start == -1 or end == -1 or end <= start:
        return None
    try:
        value = json.loads(output[start : end + 1])
    except json.JSONDecodeError:
        return None
    return value if isinstance(value, dict) else None


class _Handler(BaseHTTPRequestHandler):
    server_version = "zli-poc-mock/0.1"

    def log_message(self, *_args: Any) -> None:
        return

    def _send_json(self, status: int, body: dict[str, Any]) -> None:
        raw = json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self) -> None:  # noqa: N802
        if self.path.split("?", 1)[0] == "/health":
            self._send_json(200, {"ok": True})
            return
        self._send_json(404, {"error": "not found"})

    def _sse(self, owner: "MockModelServer", events: list[tuple[str, dict[str, Any]]]) -> None:
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        for kind, obj in events:
            payload = f"event: {kind}\ndata: {json.dumps(obj, ensure_ascii=False)}\n\n"
            self.wfile.write(payload.encode("utf-8"))
            self.wfile.flush()

    def do_POST(self) -> None:  # noqa: N802
        owner: MockModelServer = self.server.owner  # type: ignore[attr-defined]
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length)
        try:
            request = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            self._send_json(400, {"error": "invalid json"})
            return

        auth = self.headers.get("Authorization") or ""
        expected_auth = f"Bearer {owner.expected_token}" if owner.expected_token else None
        items = request.get("input") if isinstance(request.get("input"), list) else []
        tool_output = _extract_tool_output(items)
        log_entry: dict[str, Any] = {
            "time": time.time(),
            "path": self.path,
            "model": request.get("model"),
            "auth_matches_expected": (auth == expected_auth) if expected_auth else None,
            "input_count": len(items),
            "has_output_schema": bool(isinstance(request.get("text"), dict) and request["text"].get("format")),
            "mode": owner.mode,
            "has_tool_output": tool_output is not None,
        }
        if owner.forbidden_marker:
            haystack = json.dumps(request.get("input"), ensure_ascii=False) + " " + str(request.get("instructions") or "")
            log_entry["contains_forbidden_marker"] = owner.forbidden_marker in haystack

        events: list[tuple[str, dict[str, Any]]] = [
            ("response.created", {"type": "response.created", "response": {"id": "resp-poc-1"}})
        ]

        if owner.mode == "tool_probe" and tool_output is None:
            log_entry["response"] = "function_call"
            arguments = json.dumps(
                {
                    "cmd": owner.tool_command,
                    "workdir": "/repo",
                    "login": False,
                    "yield_time_ms": 10_000,
                },
                ensure_ascii=False,
            )
            events.append(
                (
                    "response.output_item.done",
                    {
                        "type": "response.output_item.done",
                        "item": {
                            "type": "function_call",
                            "call_id": "call-1",
                            "name": "exec_command",
                            "arguments": arguments,
                        },
                    },
                )
            )
        else:
            log_entry["response"] = "message"
            if tool_output is not None:
                log_entry["tool_probe_report"] = _extract_probe_report(tool_output)
            events.append(
                (
                    "response.output_item.done",
                    {
                        "type": "response.output_item.done",
                        "item": {
                            "type": "message",
                            "role": "assistant",
                            "id": "msg-poc-1",
                            "content": [{"type": "output_text", "text": owner.result_text}],
                        },
                    },
                )
            )

        events.append(
            (
                "response.completed",
                {
                    "type": "response.completed",
                    "response": {
                        "id": "resp-poc-1",
                        "usage": {
                            "input_tokens": 0,
                            "input_tokens_details": None,
                            "output_tokens": 0,
                            "output_tokens_details": None,
                            "total_tokens": 0,
                        },
                    },
                },
            )
        )
        owner.record(log_entry)
        self._sse(owner, events)


class _Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class MockModelServer:
    """テスト用の Responses API サーバー。port=0 で空きポートを自動選択する。"""

    def __init__(
        self,
        *,
        expected_token: str,
        mode: str = "simple",
        result_text: str = DEFAULT_RESULT,
        tool_command: str = "node /input/tool_probe.js",
        host: str = "0.0.0.0",
        port: int = 0,
        log_file: Path | None = None,
        forbidden_marker: str | None = None,
    ) -> None:
        self.expected_token = expected_token
        self.mode = mode
        self.result_text = result_text
        self.tool_command = tool_command
        self.host = host
        self._requested_port = port
        self.port = port
        self.log_file = log_file
        self.forbidden_marker = forbidden_marker
        self._logs: list[dict[str, Any]] = []
        self._lock = threading.Lock()
        self._server: _Server | None = None
        self._thread: threading.Thread | None = None

    @property
    def logs(self) -> list[dict[str, Any]]:
        with self._lock:
            return [dict(item) for item in self._logs]

    def record(self, entry: dict[str, Any]) -> None:
        with self._lock:
            self._logs.append(entry)
            if self.log_file is not None:
                with self.log_file.open("a", encoding="utf-8") as handle:
                    handle.write(json.dumps(entry, ensure_ascii=False) + "\n")

    def start(self) -> "MockModelServer":
        server = _Server((self.host, self._requested_port), _Handler)
        server.owner = self  # type: ignore[attr-defined]
        self._server = server
        self.port = int(server.server_address[1])
        self._thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        self._thread.start()
        return self

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=3)
            self._thread = None

    def __enter__(self) -> "MockModelServer":
        return self.start()

    def __exit__(self, *_exc: Any) -> None:
        self.stop()


def main() -> None:
    parser = argparse.ArgumentParser(description="Codex Responses API mock server")
    parser.add_argument("--port", type=int, default=18080)
    parser.add_argument("--expected-token", default="")
    parser.add_argument("--mode", choices=["simple", "tool_probe"], default="simple")
    parser.add_argument("--result-text", default=DEFAULT_RESULT)
    parser.add_argument("--log-file", type=Path, default=None)
    args = parser.parse_args()
    server = MockModelServer(
        expected_token=args.expected_token,
        mode=args.mode,
        result_text=args.result_text,
        port=args.port,
        log_file=args.log_file,
    )
    server.start()
    print(json.dumps({"listening": True, "port": server.port}), flush=True)
    try:
        while True:
            time.sleep(3600)
    except KeyboardInterrupt:
        pass
    finally:
        server.stop()


if __name__ == "__main__":
    main()
