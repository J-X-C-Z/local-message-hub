#!/usr/bin/env python3
"""Stdio launcher for a least-privilege Rust hub MCP grant.

The token is read from `.data/<grant-id>.token` and passed only through
LMH_PLUGIN_TOKEN to the child process environment. It never appears in argv,
stdout/stderr or configuration files.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path


def _find_legacy_root() -> Path | None:
    base = Path.home() / "Documents" / "ChatGPT"
    try:
        directories = sorted((entry for entry in base.iterdir() if entry.is_dir()), key=lambda p: p.name)
    except OSError:
        return None
    for directory in directories:
        if (directory / "webui").is_dir():
            return directory
    for directory in directories:
        if (directory / ".local" / "wechat.json").is_file():
            return directory
    return None


def _legacy_config_args(legacy_root: Path | None) -> list[str]:
    if legacy_root is None:
        return []
    args: list[str] = []
    for flag, relative in (
        ("--wechat-config", Path(".local") / "wechat.json"),
        ("--qq-config", Path(".local") / "qq-local.json"),
        ("--wecom-config", Path("integrations") / "wecom" / ".local" / "wecom.json"),
    ):
        path = legacy_root / relative
        if path.is_file():
            args += [flag, str(path)]
    return args


def _unprotect_current_user(ciphertext: bytes) -> bytes | None:
    if os.name != "nt" or not ciphertext or len(ciphertext) > 64 * 1024:
        return None
    try:
        import ctypes
        from ctypes import wintypes

        class DataBlob(ctypes.Structure):
            _fields_ = [
                ("cbData", wintypes.DWORD),
                ("pbData", ctypes.POINTER(ctypes.c_byte)),
            ]

        source_buffer = ctypes.create_string_buffer(ciphertext)
        source = DataBlob(len(ciphertext), ctypes.cast(source_buffer, ctypes.POINTER(ctypes.c_byte)))
        output = DataBlob()
        crypt32 = ctypes.WinDLL("crypt32", use_last_error=True)
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.LocalFree.argtypes = [ctypes.c_void_p]
        kernel32.LocalFree.restype = ctypes.c_void_p
        crypt32.CryptUnprotectData.argtypes = [
            ctypes.POINTER(DataBlob), ctypes.POINTER(wintypes.LPWSTR),
            ctypes.POINTER(DataBlob), ctypes.c_void_p, ctypes.c_void_p,
            wintypes.DWORD, ctypes.POINTER(DataBlob),
        ]
        crypt32.CryptUnprotectData.restype = wintypes.BOOL
        if not crypt32.CryptUnprotectData(
            ctypes.byref(source), None, None, None, None, 1, ctypes.byref(output)
        ):
            return None
        try:
            return ctypes.string_at(output.pbData, output.cbData)
        finally:
            kernel32.LocalFree(output.pbData)
    except Exception:
        return None


def _wechat_env_from_payload(raw: bytes) -> dict[str, str]:
    try:
        payload = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return {}
    if not isinstance(payload, dict):
        return {}
    result: dict[str, str] = {}
    key = payload.get("key")
    if isinstance(key, str) and len(key) == 16 and all(32 <= ord(ch) <= 126 for ch in key):
        result["LMH_WECHAT_IMAGE_KEY"] = key
    xor = payload.get("xor")
    if isinstance(xor, str):
        try:
            xor = int(xor, 16) if xor.lower().startswith("0x") else int(xor, 10)
        except ValueError:
            xor = None
    if isinstance(xor, int) and not isinstance(xor, bool) and 0 <= xor <= 255:
        result["LMH_WECHAT_IMAGE_XOR"] = str(xor)
    return result


def _load_wechat_secret_env(secrets_path: Path) -> dict[str, str]:
    try:
        if secrets_path.is_symlink() or not secrets_path.is_file() or secrets_path.stat().st_size > 64 * 1024:
            return {}
        plain = _unprotect_current_user(secrets_path.read_bytes())
    except OSError:
        return {}
    return _wechat_env_from_payload(plain) if plain else {}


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
    command += _legacy_config_args(_find_legacy_root())
    env = dict(os.environ, LMH_PLUGIN_TOKEN=token)
    for key_name, value in _load_wechat_secret_env(root / ".data" / "secrets" / "wechat-image-key.dpapi").items():
        if not env.get(key_name):
            env[key_name] = value
    try:
        return subprocess.call(command, env=env, stdin=None, stdout=None, stderr=None)
    except OSError:
        print("local-message-hub Rust launcher failed", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
