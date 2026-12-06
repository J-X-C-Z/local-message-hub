#!/usr/bin/env python3
"""Build the live message index through the local stdio MCP server.

The operator supplies an existing tool grant with ``messages.read`` and
``mcp.sync.run``. The launcher token stays in an environment variable.
"""

import argparse
import json
import os
import queue
import subprocess
import sys
import threading
import time
from pathlib import Path


class Mcp:
    def __init__(self, args: list[str], token: str) -> None:
        self.process = subprocess.Popen(
            args,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=dict(os.environ, LMH_PLUGIN_TOKEN=token),
            bufsize=1,
        )
        self.lines: queue.Queue[str | None] = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()
        self.next_id = 1

    def _read(self) -> None:
        assert self.process.stdout is not None
        for line in self.process.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def request(self, method: str, params: dict | None = None) -> dict:
        assert self.process.stdin is not None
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
                raise RuntimeError(f"mcp exited before replying: {error[:500]}")
            response = json.loads(line)
            if response.get("id") == request_id:
                return response

    def notify(self, method: str) -> None:
        assert self.process.stdin is not None
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", "method": method}) + "\n")
        self.process.stdin.flush()

    def call(self, name: str, arguments: dict) -> dict:
        response = self.request("tools/call", {"name": name, "arguments": arguments})
        if "error" in response:
            raise RuntimeError(str(response["error"]))
        result = response.get("result", {})
        if result.get("isError"):
            raise RuntimeError(str(result.get("content")))
        return result.get("structuredContent") or json.loads(result["content"][0]["text"])

    def close(self) -> None:
        try:
            self.notify("exit")
        except Exception:
            pass
        try:
            self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.kill()


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--live", type=Path, required=True)
    parser.add_argument("--grants", type=Path, required=True)
    parser.add_argument("--plugin-id", required=True)
    parser.add_argument("--embedding-model", type=Path, required=True)
    parser.add_argument("--token-file", type=Path, required=True)
    parser.add_argument("--batch", type=int, default=500)
    parser.add_argument("--sleep", type=float, default=0.2)
    parser.add_argument("--idle-retries", type=int, default=20)
    parser.add_argument("--wechat-config", type=Path)
    parser.add_argument("--qq-config", type=Path)
    args = parser.parse_args()

    token = args.token_file.read_text(encoding="ascii").strip()
    command = [
        str(args.exe),
        "mcp",
        "--live",
        str(args.live),
        "--grants",
        str(args.grants),
        "--plugin-id",
        args.plugin_id,
        "--embedding-model",
        str(args.embedding_model),
    ]
    for flag, value in (
        ("--wechat-config", args.wechat_config),
        ("--qq-config", args.qq_config),
    ):
        if value:
            command.extend([flag, str(value)])

    mcp = Mcp(command, token)
    try:
        mcp.request(
            "initialize",
            {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "lmh-indexer", "version": "1"},
            },
        )
        mcp.notify("notifications/initialized")
        tools = mcp.request("tools/list", {})["result"]["tools"]
        if not any(tool["name"] == "index_messages" for tool in tools):
            raise SystemExit("grant does not expose index_messages")

        idle = 0
        previous = None
        total_processed = 0
        total_indexed = 0
        while True:
            status = mcp.call("index_messages", {"limit": args.batch})
            processed = int(status.get("processed", 0))
            indexed = int(status.get("indexed", 0))
            pending = int(status.get("pending", 0))
            total_processed += processed
            total_indexed += indexed
            print(
                json.dumps(
                    {
                        "status": status.get("status"),
                        "processed": processed,
                        "indexed": indexed,
                        "pending": pending,
                        "elapsed_ms": status.get("elapsed_ms"),
                    },
                    ensure_ascii=True,
                ),
                flush=True,
            )
            if status.get("status") != "ready" or pending == 0:
                break
            current = (processed, pending)
            idle = idle + 1 if current == previous else 0
            previous = current
            if idle >= args.idle_retries:
                print("no progress; stopping", file=sys.stderr)
                break
            time.sleep(args.sleep)
        print(
            json.dumps(
                {"done": True, "processed": total_processed, "indexed": total_indexed},
                ensure_ascii=True,
            ),
            flush=True,
        )
    finally:
        mcp.close()


if __name__ == "__main__":
    main()
