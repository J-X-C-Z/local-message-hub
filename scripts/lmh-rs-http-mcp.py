#!/usr/bin/env python3
"""Tailnet HTTP MCP bridge for the Rust local-message-hub archive.

The bridge keeps one authenticated Rust ``mcp`` child alive and forwards
JSON-RPC requests to it. That exposes the same tool set as the child,
including ``index_messages`` and hybrid ``search_messages``.
"""

import argparse
import hmac
import json
import logging
import os
import queue
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


PROTOCOLS = ("2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05")
MAX_BODY = 1024 * 1024


class RustMcp:
    def __init__(self, command: list[str], token: str) -> None:
        self.command = command
        self.token = token
        self.lock = threading.Lock()
        self.process: subprocess.Popen[str] | None = None
        self.lines: queue.Queue[str | None] = queue.Queue()
        self.next_id = 1
        self.start()

    def start(self) -> None:
        self.process = subprocess.Popen(
            self.command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=dict(os.environ, LMH_PLUGIN_TOKEN=self.token),
            bufsize=1,
        )
        self.lines = queue.Queue()
        threading.Thread(target=self._read, args=(self.process, self.lines), daemon=True).start()
        threading.Thread(target=self._drain_stderr, args=(self.process,), daemon=True).start()
        self._request(
            "initialize",
            {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "lmh-http-bridge", "version": "1"},
            },
        )
        self._notify("notifications/initialized")
        logging.info("rust mcp child ready pid=%s", self.process.pid)

    @staticmethod
    def _read(process: subprocess.Popen[str], lines: queue.Queue[str | None]) -> None:
        assert process.stdout is not None
        for line in process.stdout:
            lines.put(line)
        lines.put(None)

    @staticmethod
    def _drain_stderr(process: subprocess.Popen[str]) -> None:
        assert process.stderr is not None
        for line in process.stderr:
            logging.warning("rust mcp stderr: %s", line.rstrip())

    def _ensure(self) -> None:
        if self.process is None or self.process.poll() is not None:
            if self.process is not None:
                logging.warning("rust mcp child exited code=%s; restarting", self.process.returncode)
            self.start()

    def _request(self, method: str, params: dict | None = None) -> dict:
        self._ensure()
        assert self.process is not None and self.process.stdin is not None
        request_id = self.next_id
        self.next_id += 1
        message = {"jsonrpc": "2.0", "id": request_id, "method": method}
        if params is not None:
            message["params"] = params
        self.process.stdin.write(json.dumps(message, ensure_ascii=False) + "\n")
        self.process.stdin.flush()
        while True:
            line = self.lines.get(timeout=300)
            if line is None:
                error = self.process.stderr.read() if self.process.stderr else ""
                raise RuntimeError(f"rust mcp exited: {error[:500]}")
            response = json.loads(line)
            if response.get("id") == request_id:
                return response

    def _notify(self, method: str) -> None:
        self._ensure()
        assert self.process is not None and self.process.stdin is not None
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", "method": method}) + "\n")
        self.process.stdin.flush()

    def request(self, message: dict) -> dict:
        method = message.get("method")
        if method is None:
            raise ValueError("missing method")
        with self.lock:
            response = self._request(method, message.get("params"))
        if "id" in message:
            response["id"] = message["id"]
        return response

    def notify(self, message: dict) -> None:
        with self.lock:
            self._notify(message.get("method", ""))

    def close(self) -> None:
        with self.lock:
            if self.process is None:
                return
            try:
                self._notify("exit")
            except Exception:
                pass
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()
            self.process = None


def initialize_result(message: dict, tools: int) -> dict:
    requested = (message.get("params") or {}).get("protocolVersion")
    protocol = requested if requested in PROTOCOLS else PROTOCOLS[0]
    return {
        "protocolVersion": protocol,
        "capabilities": {"tools": {"listChanged": False}},
        "serverInfo": {"name": "local-message-hub-rs-http", "version": "1.0.0"},
        "instructions": f"Rust local-message-hub MCP proxy with {tools} tools.",
    }


def make_handler(bridge: RustMcp, remote_token: str):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt: str, *args) -> None:
            logging.info("%s - %s", self.address_string(), fmt % args)

        def _send(self, status: int, value: dict | None = None) -> None:
            body = b"" if value is None else json.dumps(value, ensure_ascii=False).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            if body:
                self.wfile.write(body)

        def _authorized(self) -> bool:
            value = self.headers.get("Authorization", "")
            token = value[7:].strip() if value.startswith("Bearer ") else ""
            return hmac.compare_digest(token, remote_token)

        def do_GET(self) -> None:
            if self.path == "/health":
                return self._send(200, {"status": "ok", "transport": "http-mcp"})
            return self._send(404, {"error": "not found"})

        def do_POST(self) -> None:
            if self.path != "/mcp":
                return self._send(404, {"error": "not found"})
            if not self._authorized():
                return self._send(401, {"error": "unauthorized"})
            try:
                length = int(self.headers.get("Content-Length", "0"))
            except ValueError:
                return self._send(400, {"error": "invalid content length"})
            if length < 1 or length > MAX_BODY:
                return self._send(413, {"error": "request too large"})
            try:
                message = json.loads(self.rfile.read(length).decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                return self._send(400, {"error": "invalid json"})
            if not isinstance(message, dict):
                return self._send(400, {"error": "expected one json object"})
            method = message.get("method")
            if not isinstance(method, str) or not method:
                return self._send(400, {"error": "missing method"})

            if "id" not in message:
                try:
                    if method == "notifications/initialized":
                        return self._send(202)
                    bridge.notify(message)
                except Exception as error:
                    logging.exception("notification failed")
                    return self._send(500, {"error": str(error)})
                return self._send(202)

            if method == "initialize":
                try:
                    tools = len(bridge.request({"jsonrpc": "2.0", "id": -1, "method": "tools/list", "params": {}})
                                .get("result", {}).get("tools", []))
                except Exception:
                    tools = 0
                return self._send(200, {"jsonrpc": "2.0", "id": message["id"],
                                        "result": initialize_result(message, tools)})
            try:
                response = bridge.request(message)
            except queue.Empty:
                response = {"jsonrpc": "2.0", "id": message["id"],
                            "error": {"code": -32000, "message": "Rust MCP timed out"}}
            except Exception as error:
                logging.exception("request failed")
                response = {"jsonrpc": "2.0", "id": message["id"],
                            "error": {"code": -32000, "message": str(error)}}
            return self._send(200, response)

    return Handler


def main() -> None:
    data_default = Path(r"C:\Users\jxcz2\Documents\ChatGPT\local-message-hub-rs\.data")
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", type=Path,
                        default=Path(os.environ.get("LMH_RS_EXE", r"C:\Users\jxcz2\Documents\ChatGPT\local-message-hub-rs\target\release\local-message-hub-rs.exe")))
    parser.add_argument("--data", type=Path, default=Path(os.environ.get("LMH_RS_DATA", data_default)))
    parser.add_argument("--bind", default=os.environ.get("LMH_RS_BIND", "100.123.79.110"))
    parser.add_argument("--port", type=int, default=int(os.environ.get("LMH_RS_PORT", "18510")))
    parser.add_argument("--plugin-id", default=os.environ.get("LMH_RS_PLUGIN_ID", "local.http-bridge"))
    parser.add_argument("--log", type=Path)
    args = parser.parse_args()

    data = args.data
    log_path = args.log or data / "http-mcp.log"
    logging.basicConfig(
        filename=str(log_path),
        level=logging.INFO,
        format="%(asctime)s %(levelname)s %(message)s",
        encoding="utf-8",
    )
    token_file = data / "mcp-bridge.token"
    remote_token_file = data / "remote-mcp.token"
    plugin_token = token_file.read_text(encoding="ascii").strip()
    remote_token = remote_token_file.read_text(encoding="utf-8").strip()
    command = [
        str(args.exe),
        "mcp",
        "--live",
        str(data / "live"),
        "--grants",
        str(data / "plugins.json"),
        "--plugin-id",
        args.plugin_id,
        "--embedding-model",
        str(data / "models" / "tencent-ailab-zh-d200-35k.vec"),
    ]
    wechat = Path(r"C:\Users\jxcz2\Documents\ChatGPT\本地消息整合中枢\.local\wechat.json")
    qq = Path(r"C:\Users\jxcz2\Documents\ChatGPT\本地消息整合中枢\.local\qq-local.json")
    if wechat.exists():
        command += ["--wechat-config", str(wechat)]
    if qq.exists():
        command += ["--qq-config", str(qq)]

    bridge = RustMcp(command, plugin_token)
    server = ThreadingHTTPServer((args.bind, args.port), make_handler(bridge, remote_token))
    server.daemon_threads = True
    logging.info("listening on http://%s:%s/mcp", args.bind, args.port)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        bridge.close()


if __name__ == "__main__":
    main()
