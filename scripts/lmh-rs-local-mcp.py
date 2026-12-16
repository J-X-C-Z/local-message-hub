#!/usr/bin/env python3
"""Stdio launcher for a least-privilege Rust hub MCP grant.

The token is read from `.data/<grant-id>.token` and passed only through
LMH_PLUGIN_TOKEN to the child process environment. It never appears in argv,
stdout/stderr or configuration files.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", type=Path, required=True)
    parser.add_argument("--grant-id", default="local.client")
    parser.add_argument("--exe", type=Path)
    args = parser.parse_args()
    root = args.root.resolve()
    if not args.grant_id or any(ch not in "abcdefghijklmnopqrstuvwxyz0123456789.-" for ch in args.grant_id):
        raise SystemExit("invalid grant id")
    token_path = root / ".data" / f"{args.grant_id}.token"
    try:
        token = token_path.read_text(encoding="ascii").strip()
    except OSError:
        raise SystemExit("local-message-hub token file is unavailable") from None
    if len(token) < 16:
        raise SystemExit("local-message-hub token file is invalid")
    exe = args.exe or (root / "target" / "release" / "local-message-hub-rs.exe")
    live = root / ".data" / "live"
    grants = root / ".data" / "plugins.json"
    model = root / ".data" / "models" / "tencent-ailab-zh-d200-35k.vec"
    if not exe.is_file() or not grants.is_file() or not live.is_dir():
        raise SystemExit("local-message-hub Rust runtime is unavailable")
    command = [
        str(exe), "mcp",
        "--live", str(live),
        "--grants", str(grants),
        "--plugin-id", args.grant_id,
        "--embedding-model", str(model),
    ]
    env = dict(os.environ, LMH_PLUGIN_TOKEN=token)
    try:
        return subprocess.call(command, env=env, stdin=None, stdout=None, stderr=None)
    except OSError:
        print("local-message-hub Rust launcher failed", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
