#!/usr/bin/env python3
"""Tailnet HTTP MCP bridge for the Rust local-message-hub archive.

The bridge keeps one authenticated Rust ``mcp`` child alive and forwards
JSON-RPC requests to it. That exposes the same tool set as the child,
including ``index_messages`` and hybrid ``search_messages``.
"""

import argparse
import base64
import hashlib
import hmac
import json
import logging
import mimetypes
import os
import queue
import re
import secrets
import sqlite3
import stat
import struct
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from contextlib import closing
from pathlib import Path
from urllib.parse import urlsplit
from urllib.request import Request, url2pathname, urlopen


PROTOCOLS = ("2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05")
MAX_BODY = 1024 * 1024
MAX_MEDIA_LINKS = 512
MAX_SERVED_MEDIA = 32 * 1024 * 1024
MAX_INLINE_MEDIA = 2 * 1024 * 1024
REMOTE_MEDIA_HOSTS = ("qpic.cn", "qq.com", "weixin.qq.com", "wecom.qq.com", "qlogo.cn")
MEDIA_TOOLS = {
    "list_media",
    "get_attachment",
    "download_attachment",
    "get_contact_avatar",
    "get_qq_cache_resource",
    "list_qq_cache_resources",
    "get_qq_forward_attachment",
    "list_qq_forward_attachments",
    "get_wechat_source_media",
    "list_wechat_source_media",
    "get_moment_media",
}
PRIVATE_MEDIA_KEYS = {
    "_media_url",
    "_extra",
    "media_url",
    "extra",
    "local_path",
    "path",
    "cdn_url",
}
MEDIA_LINKS: dict[str, dict] = {}
MEDIA_LOCK = threading.Lock()
QQ_PIC_INDEX: dict[str, Path] = {}
QQ_PIC_AT = 0.0
QQ_PIC_LOCK = threading.Lock()
ATTACHMENT_INDEX: dict[str, Path] = {}
ATTACHMENT_AT = 0.0
ATTACHMENT_LOCK = threading.Lock()
MEDIA_CACHE = Path(os.environ.get(
    "LMH_MEDIA_CACHE", str(Path(__file__).with_name("media-resolution.sqlite3"))
))
MEDIA_CACHE_LOCK = threading.Lock()
MEDIA_CACHE_READY = False
WECHAT_IMAGE_KEY: bytes | None = None
WECHAT_IMAGE_XOR: int = 0x88
MEDIA_ROOTS: list[Path] | None = None


def _load_wechat_image_key() -> bytes | None:
    value = os.environ.get("LMH_WECHAT_IMAGE_KEY", "").strip()
    if not value:
        return None
    if len(value) == 32 and all(ch in "0123456789abcdefABCDEF" for ch in value):
        key = bytes.fromhex(value)
    elif len(value) == 16 and value.isascii() and value.isprintable():
        key = value.encode("ascii")
    else:
        raise SystemExit("wechat_image_key_invalid")
    return key if len(key) == 16 else None


def _load_wechat_image_xor() -> int:
    value = os.environ.get("LMH_WECHAT_IMAGE_XOR", "").strip()
    if not value:
        return 0x88
    try:
        parsed = int(value, 16) if value.lower().startswith("0x") else int(value, 10)
    except ValueError:
        raise SystemExit("wechat_image_key_invalid")
    if not 0 <= parsed <= 255:
        raise SystemExit("wechat_image_key_invalid")
    return parsed


def _sniff_image(data: bytes) -> tuple[str, str] | None:
    if data.startswith(b"\x89PNG\r\n\x1a\n"):
        return "image/png", "png"
    if data.startswith(b"\xff\xd8\xff"):
        return "image/jpeg", "jpg"
    if data.startswith((b"GIF87a", b"GIF89a")):
        return "image/gif", "gif"
    if len(data) >= 12 and data[:4] == b"RIFF" and data[8:12] == b"WEBP":
        return "image/webp", "webp"
    if data.startswith(b"BM"):
        return "image/bmp", "bmp"
    return None


def _sniff_mime(data: bytes, path: Path | None = None) -> str:
    image = _sniff_image(data)
    if image:
        return image[0]
    if data.startswith(b"%PDF-"):
        return "application/pdf"
    if data.startswith(b"PK\x03\x04"):
        return "application/zip"
    if data.startswith(b"#!AMR"):
        return "audio/amr"
    if data.startswith((b"ID3", b"\xff\xfb", b"\xff\xf3", b"\xff\xf2")):
        return "audio/mpeg"
    if len(data) >= 12 and data[:4] == b"RIFF" and data[8:12] == b"WAVE":
        return "audio/wav"
    if len(data) >= 12 and data[4:8] == b"ftyp":
        return "video/mp4"
    if len(data) >= 188 and data[0] == 0x47:
        return "video/mp2t"
    if path is not None:
        guessed = mimetypes.guess_type(str(path))[0]
        if guessed:
            return guessed
    return "application/octet-stream"


def _item_extra(item: dict) -> dict:
    for key in ("_extra", "extra"):
        value = item.get(key)
        if isinstance(value, dict):
            return value
    return {}


def _item_media_url(item: dict) -> str | None:
    for key in ("_media_url", "media_url"):
        value = item.get(key)
        if isinstance(value, str) and value.strip():
            return value.strip()
    return None


def _media_identity(item: dict) -> str:
    message_id = str(item.get("message_id") or item.get("id") or "")
    try:
        index = int(item.get("attachment_index") or 0)
    except (TypeError, ValueError):
        index = 0
    return f"{message_id}#{index}" if index else message_id


def _allowed_media_roots() -> list[Path]:
    global MEDIA_ROOTS
    if MEDIA_ROOTS is not None:
        return MEDIA_ROOTS
    configured = os.environ.get("LMH_MEDIA_ROOTS")
    if configured:
        roots = [Path(value) for value in configured.split(os.pathsep) if value]
    else:
        home = Path(os.environ.get("USERPROFILE", str(Path.home())))
        roots = [
            home / "Documents" / "xwechat_files",
            home / "Documents" / "WeFlow" / "sns_cache",
            home / "Documents" / "Tencent Files",
            home / "Documents" / "WXWork",
            MEDIA_CACHE.parent,
        ]
        extra = os.environ.get("WECHAT_SNS_CACHE_DIR")
        if extra:
            roots.append(Path(extra))
    return roots


def _safe_local_path(value: str | Path) -> Path | None:
    try:
        path = Path(value)
        if not path.is_absolute():
            return None
        resolved = path.resolve(strict=True)
    except OSError:
        return None
    for root in _allowed_media_roots():
        try:
            canonical_root = root.resolve(strict=True)
            relative = resolved.relative_to(canonical_root)
        except (OSError, ValueError):
            continue
        current = canonical_root
        try:
            for part in relative.parts:
                current = current / part
                junction = getattr(os.path, "isjunction", lambda _: False)
                if current.is_symlink() or junction(current):
                    return None
            metadata = resolved.stat()
        except OSError:
            return None
        if stat.S_ISREG(metadata.st_mode) and metadata.st_size <= MAX_SERVED_MEDIA:
            return resolved
    return None


def _local_media_path(item: dict) -> Path | None:
    extra = _item_extra(item)
    candidates = [_item_media_url(item), extra.get("local_path"), extra.get("path")]
    for candidate in candidates:
        if not isinstance(candidate, str) or not candidate.strip():
            continue
        value = candidate.strip()
        if value.startswith("file://"):
            try:
                path = Path(url2pathname(urlsplit(value).path))
            except ValueError:
                continue
        elif "://" in value or value.startswith("data:"):
            continue
        else:
            path = Path(value)
        safe = _safe_local_path(path)
        if safe is not None:
            return safe
    return None


def _qq_pic_roots() -> list[Path]:
    configured = os.environ.get("LMH_QQ_PIC_ROOTS")
    if configured:
        return [Path(value) for value in configured.split(os.pathsep) if value]
    base = Path(os.environ.get("USERPROFILE", str(Path.home()))) / "Documents" / "Tencent Files"
    try:
        roots = [base / "nt_qq" / "nt_data" / "Pic"]
        roots.extend(base.glob("*/nt_qq/nt_data/Pic"))
        return [path for path in roots if path.is_dir()]
    except OSError:
        return []


def _refresh_qq_pic_index() -> None:
    global QQ_PIC_AT
    now = time.time()
    if now - QQ_PIC_AT < 60:
        return
    index: dict[str, Path] = {}
    for root in _qq_pic_roots():
        try:
            for directory, _, files in os.walk(root):
                for name in files:
                    index.setdefault(name.lower(), Path(directory) / name)
        except OSError:
            continue
    QQ_PIC_INDEX.clear()
    QQ_PIC_INDEX.update(index)
    QQ_PIC_AT = now


def _qq_pic_path(item: dict) -> Path | None:
    if item.get("platform") != "qq" or item.get("type") not in ("image", "sticker"):
        return None
    extra = _item_extra(item)
    for candidate in (_item_media_url(item), extra.get("local_path")):
        if not isinstance(candidate, str) or not candidate.strip():
            continue
        name = Path(candidate.strip()).name
        if name != candidate.strip() or Path(name).suffix.lower() not in (
            ".jpg", ".jpeg", ".png", ".gif", ".webp", ".bmp"
        ):
            continue
        with QQ_PIC_LOCK:
            _refresh_qq_pic_index()
            path = QQ_PIC_INDEX.get(name.lower())
        if path is not None:
            safe = _safe_local_path(path)
            if safe is not None:
                return safe
    return None


def _qq_cdn_url(item: dict) -> str | None:
    if item.get("platform") != "qq" or item.get("type") not in ("image", "sticker"):
        return None
    for candidate in (_item_media_url(item), item.get("file_name")):
        if not isinstance(candidate, str):
            continue
        stem, dot, ext = candidate.strip().rpartition(".")
        if not dot or ext.lower() not in ("jpg", "jpeg", "png", "gif", "webp", "bmp"):
            continue
        md5 = Path(stem).name
        if len(md5) == 32 and all(ch in "0123456789abcdefABCDEF" for ch in md5):
            return f"https://gchat.qpic.cn/gchatpic_new/0/0-0-{md5.upper()}/0"
    return None


def _media_cache_ready() -> None:
    global MEDIA_CACHE_READY
    if MEDIA_CACHE_READY:
        return
    MEDIA_CACHE.parent.mkdir(parents=True, exist_ok=True)
    with closing(sqlite3.connect(MEDIA_CACHE)) as db:
        with db:
            db.execute(
                "CREATE TABLE IF NOT EXISTS media_resolution("
                "message_id TEXT PRIMARY KEY, kind TEXT NOT NULL, value TEXT NOT NULL, "
                "mime TEXT, size INTEGER, resolved_at INTEGER NOT NULL, expires_at INTEGER NOT NULL)"
            )
    MEDIA_CACHE_READY = True


def _cache_get(message_id: str) -> tuple[str, str, str | None, int | None] | None:
    with MEDIA_CACHE_LOCK:
        _media_cache_ready()
        with closing(sqlite3.connect(MEDIA_CACHE)) as db:
            with db:
                row = db.execute(
                    "SELECT kind,value,mime,size,expires_at FROM media_resolution WHERE message_id=?",
                    (message_id,),
                ).fetchone()
    if not row or row[4] <= int(time.time()):
        return None
    kind, value, mime, size, _ = row
    if kind == "path" and _safe_local_path(value) is None:
        return None
    return kind, value, mime, size


def _cache_put(message_id: str, kind: str, value: str,
               mime: str | None = None, size: int | None = None) -> None:
    now = int(time.time())
    ttl = 7 * 24 * 3600 if kind == "url" else 24 * 3600
    with MEDIA_CACHE_LOCK:
        _media_cache_ready()
        with closing(sqlite3.connect(MEDIA_CACHE)) as db:
            with db:
                db.execute(
                    "INSERT INTO media_resolution(message_id,kind,value,mime,size,resolved_at,expires_at) "
                    "VALUES(?,?,?,?,?,?,?) ON CONFLICT(message_id) DO UPDATE SET "
                    "kind=excluded.kind,value=excluded.value,mime=excluded.mime,size=excluded.size,"
                    "resolved_at=excluded.resolved_at,expires_at=excluded.expires_at",
                    (message_id, kind, value, mime, size, now, now + ttl),
                )


def _local_media_meta(path: Path) -> tuple[str, int] | None:
    try:
        safe = _safe_local_path(path)
        if safe is None:
            return None
        size = safe.stat().st_size
        with safe.open("rb") as stream:
            head = stream.read(65536)
    except OSError:
        return None
    return _sniff_mime(head, safe), size


def _refresh_attachment_index() -> None:
    global ATTACHMENT_AT
    now = time.time()
    if now - ATTACHMENT_AT < 60:
        return
    index: dict[str, Path] = {}
    skip = {"logs", "log", ".git", "node_modules", "__pycache__"}
    for root in _allowed_media_roots():
        try:
            for directory, dirs, files in os.walk(root):
                dirs[:] = [name for name in dirs if name.lower() not in skip]
                for name in files:
                    index.setdefault(name.lower(), Path(directory) / name)
        except OSError:
            continue
    ATTACHMENT_INDEX.clear()
    ATTACHMENT_INDEX.update(index)
    ATTACHMENT_AT = now


def _attachment_path(item: dict) -> Path | None:
    extra = _item_extra(item)
    media_id = str(extra.get("media_id") or "").strip().lower()
    candidates = []
    for value in (item.get("file_name"), extra.get("file_name"), _item_media_url(item)):
        if isinstance(value, str) and value.strip():
            name = Path(value.strip()).name
            if name and name == value.strip():
                candidates.append(name.lower())
    if len(media_id) == 32 and all(ch in "0123456789abcdef" for ch in media_id):
        candidates.append(media_id)
    if not candidates:
        return None
    with ATTACHMENT_LOCK:
        _refresh_attachment_index()
        for needle in candidates:
            for name, path in ATTACHMENT_INDEX.items():
                if name == needle or needle in name:
                    safe = _safe_local_path(path)
                    if safe is not None:
                        return safe
    return None


def _decode_wechat_v2(path: Path) -> tuple[bytes, str] | None:
    if WECHAT_IMAGE_KEY is None:
        return None
    try:
        data = path.read_bytes()
    except OSError:
        return None
    if len(data) < 31 or data[:6] != b"\x07\x08V2\x08\x07":
        return None
    aes_size, xor_size = struct.unpack_from("<LL", data, 6)
    aligned = aes_size + (16 - aes_size % 16)
    if 15 + aligned > len(data) or xor_size > len(data):
        return None
    try:
        from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
        dec = Cipher(algorithms.AES(WECHAT_IMAGE_KEY), modes.ECB()).decryptor()
        aes = dec.update(data[15:15 + aligned]) + dec.finalize()
    except Exception:
        return None
    pad = aes[-1] if aes else 0
    if 0 < pad <= 16 and aes[-pad:] == bytes([pad]) * pad:
        aes = aes[:-pad]
    raw_end = len(data) - xor_size
    raw = data[15 + aligned:raw_end] if 15 + aligned < raw_end else b""
    tail = bytes(byte ^ WECHAT_IMAGE_XOR for byte in data[raw_end:])
    plain = aes + raw + tail
    sniffed = _sniff_image(plain)
    return (plain, sniffed[0]) if sniffed else None


def _wechat_local_image(item: dict) -> Path | None:
    if WECHAT_IMAGE_KEY is None or item.get("platform") != "wechat":
        return None
    if item.get("type") not in ("image", "sticker", "emoji"):
        return None
    message_id = str(item.get("message_id") or item.get("id") or "")
    parts = message_id.split(":")
    if len(parts) != 4 or parts[0] != "wx":
        return None
    conv_prefix, month = parts[1], time.strftime("%Y-%m", time.localtime(int(item.get("timestamp") or 0)))
    if not conv_prefix or not month:
        return None
    base = Path(os.environ.get("USERPROFILE", str(Path.home()))) / "Documents" / "xwechat_files"
    account = str(item.get("account_id") or "")
    roots = list(base.glob(f"{account}/msg/attach/{conv_prefix}*/{month}/Img"))
    if not roots:
        roots = list(base.glob(f"*/msg/attach/{conv_prefix}*/{month}/Img"))
    extra = _item_extra(item)
    wanted = str(extra.get("media_id") or "").lower()
    if not wanted:
        return None
    candidates = []
    for root in roots:
        for path in root.glob("*.dat"):
            if path.name.endswith("_t.dat"):
                continue
            if _safe_local_path(path) is not None:
                candidates.append(path)
    for path in candidates:
        decoded = _decode_wechat_v2(path)
        if decoded is None:
            continue
        plain, mime = decoded
        if hashlib.md5(plain).hexdigest() != wanted:
            continue
        suffix = {"image/png": ".png", "image/jpeg": ".jpg", "image/gif": ".gif",
                  "image/webp": ".webp", "image/bmp": ".bmp"}.get(mime, ".bin")
        out_dir = MEDIA_CACHE.parent / "media-cache" / "wechat"
        out_dir.mkdir(parents=True, exist_ok=True)
        out = out_dir / f"{hashlib.sha256(plain).hexdigest()[:32]}{suffix}"
        if not out.exists():
            out.write_bytes(plain)
        return out
    return None


def _resolve_media(item: dict) -> tuple[str | None, str | None, str | None, int | None, str | None]:
    message_id = _media_identity(item)
    cached = _cache_get(message_id)
    if cached is not None:
        return (*cached, None)
    local = _local_media_path(item) or _qq_pic_path(item) or _wechat_local_image(item)
    if local is not None:
        payload = _local_media_meta(local)
        if payload is not None:
            mime, size = payload
            _cache_put(message_id, "path", str(local), mime, size)
            return "path", str(local), mime, size, None
    if (
        item.get("platform") == "wechat"
        and item.get("type") in ("image", "sticker", "emoji")
    ):
        code = "wechat_image_key_missing" if WECHAT_IMAGE_KEY is None else "wechat_image_v2_unavailable"
        return None, None, None, None, code
    if local is None:
        local = _attachment_path(item)
    if local is not None:
        payload = _local_media_meta(local)
        if payload is not None:
            mime, size = payload
            _cache_put(message_id, "path", str(local), mime, size)
            return "path", str(local), mime, size, None
    remote = _remote_media_url(item) or _qq_cdn_url(item)
    if remote is not None:
        _cache_put(message_id, "url", remote)
        return "url", remote, None, None, None
    return None, None, None, None, "media_unavailable"


def _remote_media_url(item: dict) -> str | None:
    extra = _item_extra(item)
    for candidate in (_item_media_url(item), extra.get("url")):
        if not isinstance(candidate, str):
            continue
        value = candidate.strip()
        if not _allowed_remote_url(value):
            continue
        return value
    return None


def _allowed_remote_url(value: str) -> bool:
    try:
        parsed = urlsplit(value)
    except ValueError:
        return False
    if parsed.scheme not in ("http", "https") or not parsed.hostname:
        return False
    host = parsed.hostname.lower().rstrip(".")
    return any(host == suffix or host.endswith("." + suffix) for suffix in REMOTE_MEDIA_HOSTS)


def _fetch_remote_image(value: str, limit: int = MAX_INLINE_MEDIA) -> tuple[bytes, str] | None:
    if not _allowed_remote_url(value):
        return None
    request = Request(value, headers={"User-Agent": "local-message-hub-mcp/1"})
    try:
        with urlopen(request, timeout=5) as response:
            if not _allowed_remote_url(response.geturl()):
                return None
            data = response.read(limit + 1)
    except Exception:
        return None
    if len(data) > limit:
        return None
    sniffed = _sniff_image(data)
    return (data, sniffed[0]) if sniffed else None


def _read_local_image(path: Path, limit: int = MAX_INLINE_MEDIA) -> tuple[bytes, str] | None:
    try:
        safe = _safe_local_path(path)
        if safe is None or safe.stat().st_size > limit:
            return None
        data = safe.read_bytes()
    except OSError:
        return None
    sniffed = _sniff_image(data)
    return (data, sniffed[0]) if sniffed else None


def _parse_range(value: str | None, size: int) -> tuple[int, int] | None | str:
    if not value:
        return None
    if not value.startswith("bytes=") or "," in value:
        return "invalid"
    match = re.fullmatch(r"bytes=(\d*)-(\d*)", value.strip())
    if not match or size <= 0 or (not match.group(1) and not match.group(2)):
        return "invalid"
    if not match.group(1):
        suffix = int(match.group(2))
        if suffix <= 0:
            return "invalid"
        start = max(0, size - suffix)
        end = size - 1
    else:
        start = int(match.group(1))
        end = int(match.group(2)) if match.group(2) else size - 1
    if start < 0 or start >= size or end < start:
        return "invalid"
    return start, min(end, size - 1)


def _purge_media_links(now: float) -> None:
    for token, entry in list(MEDIA_LINKS.items()):
        if entry["expires"] <= now:
            MEDIA_LINKS.pop(token, None)
    while len(MEDIA_LINKS) >= MAX_MEDIA_LINKS:
        MEDIA_LINKS.pop(next(iter(MEDIA_LINKS)), None)


def issue_media_link(
    kind: str,
    value: str,
    ttl: int,
    mime: str | None = None,
    file_name: str | None = None,
) -> tuple[str, int]:
    now = time.time()
    expires = int(now + max(30, ttl))
    token = secrets.token_urlsafe(24)
    with MEDIA_LOCK:
        _purge_media_links(now)
        MEDIA_LINKS[token] = {
            "kind": kind,
            "value": value,
            "expires": expires,
            "mime": mime,
            "file_name": Path(file_name).name if isinstance(file_name, str) else None,
        }
    return token, expires


def _replace_text_json(result: dict, value: dict) -> None:
    content = result.get("content")
    if not isinstance(content, list):
        return
    text = json.dumps(value, ensure_ascii=False)
    for block in content:
        if not isinstance(block, dict) or block.get("type") != "text":
            continue
        raw = block.get("text")
        if not isinstance(raw, str):
            continue
        try:
            parsed = json.loads(raw)
        except json.JSONDecodeError:
            continue
        if isinstance(parsed, dict):
            block["text"] = text
            return


def enrich_media_result(
    result: dict,
    public_origin: str,
    ttl: int,
    tool_name: str | None = None,
) -> None:
    if not isinstance(result, dict) or result.get("isError"):
        return
    content = result.get("content")
    if not isinstance(content, list):
        return
    structured = result.get("structuredContent")
    text_only = False
    if not isinstance(structured, dict):
        structured = None
        for block in content:
            if not isinstance(block, dict) or block.get("type") != "text":
                continue
            try:
                candidate = json.loads(block.get("text", ""))
            except (json.JSONDecodeError, AttributeError):
                continue
            if isinstance(candidate, dict):
                structured = candidate
                text_only = True
                break
    if not isinstance(structured, dict):
        return
    items = structured.get("items")
    if not isinstance(items, list):
        return
    changed = False
    remote_fetches = 0
    media_tool = tool_name in MEDIA_TOOLS
    first_error = None
    for item in items:
        if not isinstance(item, dict):
            continue
        image_item = item.get("type") in ("image", "sticker", "emoji")
        if not media_tool and not image_item:
            continue
        info = item.get("media") if isinstance(item.get("media"), dict) else {}
        message_id = str(item.get("message_id") or item.get("id") or "")
        kind, value, mime_hint, size_hint, error = _resolve_media(item)
        token = expires = None
        if kind is not None and value is not None:
            token, expires = issue_media_link(
                kind,
                value,
                ttl,
                mime_hint,
                item.get("file_name") if media_tool else None,
            )
        if token is not None:
            info["available"] = True
            info["download_url"] = f"{public_origin.rstrip('/')}/media/{token}"
            info["download_expires_at"] = expires
            if kind == "url":
                info["cdn_url"] = value
            if mime_hint:
                info["mime_type"] = mime_hint
            if size_hint:
                info["size"] = size_hint
        elif error:
            info["available"] = False
            info["error"] = error
            if first_error is None:
                first_error = error
        if not media_tool and image_item and not info.get("inline"):
            if kind is None or value is None:
                payload = None
            elif kind == "path":
                payload = _read_local_image(Path(value))
            elif remote_fetches < 2:
                remote_fetches += 1
                payload = _fetch_remote_image(value)
            else:
                payload = None
            if payload is not None:
                data, mime = payload
                content.append({"type": "text", "text": f"Image for message {message_id}"})
                content.append({
                    "type": "image",
                    "data": base64.b64encode(data).decode("ascii"),
                    "mimeType": mime,
                })
                info["inline"] = True
                info["mime_type"] = mime
                info["size"] = len(data)
        item["media"] = info
        if media_tool:
            for key in list(item):
                if key in PRIVATE_MEDIA_KEYS or key.startswith("_private"):
                    item.pop(key, None)
        changed = True
    if media_tool and first_error is not None and not any(
        isinstance(item.get("media"), dict) and item["media"].get("download_url")
        for item in items if isinstance(item, dict)
    ):
        structured["error"] = {"code": first_error}
        if tool_name in {
            "get_attachment",
            "download_attachment",
            "get_contact_avatar",
            "get_qq_cache_resource",
            "get_qq_forward_attachment",
            "get_wechat_source_media",
        }:
            result["isError"] = True
    if changed:
        if not text_only:
            result["structuredContent"] = structured
        _replace_text_json(result, structured)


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
            env=dict(os.environ, LMH_PLUGIN_TOKEN=self.token, LMH_RS_MEDIA_PRIVATE="1"),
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


def make_handler(bridge: RustMcp, remote_token: str, public_origin: str, media_ttl: int):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt: str, *args) -> None:
            message = fmt % args
            if "/media/" in message:
                message = message.split("/media/", 1)[0] + "/media/[redacted]"
            logging.info("%s - %s", self.address_string(), message)

        def _send(self, status: int, value: dict | None = None) -> None:
            body = b"" if value is None else json.dumps(value, ensure_ascii=False).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            if body:
                self.wfile.write(body)

        def _send_media(self, status: int, data: bytes | None = None,
                        mime: str = "application/octet-stream", expires: int = 0,
                        head: bool = False, file_name: str | None = None,
                        extra_headers: dict[str, str] | None = None) -> None:
            body = data or b""
            self.send_response(status)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Accept-Ranges", "bytes")
            self.send_header("Cache-Control",
                             f"private, max-age={max(0, min(60, expires - int(time.time())))}")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Referrer-Policy", "no-referrer")
            if status in (200, 206):
                if mime.startswith("image/"):
                    self.send_header("Content-Disposition", "inline")
                else:
                    name = re.sub(r'[^A-Za-z0-9._ -]', "_", Path(file_name or "attachment.bin").name)
                    self.send_header("Content-Disposition", f'attachment; filename="{name}"')
            for name, value in (extra_headers or {}).items():
                self.send_header(name, value)
            self.end_headers()
            if body and not head:
                self.wfile.write(body)

        def _authorized(self) -> bool:
            value = self.headers.get("Authorization", "")
            token = value[7:].strip() if value.startswith("Bearer ") else ""
            return hmac.compare_digest(token, remote_token)

        def do_GET(self) -> None:
            if self.path == "/health":
                return self._send(200, {"status": "ok", "transport": "http-mcp"})
            path = urlsplit(self.path).path
            if path.startswith("/media/") or path.startswith("/mcp/media/"):
                token = path.rsplit("/", 1)[-1]
                return self._serve_media(token, head=False)
            return self._send(404, {"error": "not found"})

        def do_HEAD(self) -> None:
            path = urlsplit(self.path).path
            if path.startswith("/media/") or path.startswith("/mcp/media/"):
                token = path.rsplit("/", 1)[-1]
                return self._serve_media(token, head=True)
            return self._send(404, {"error": "not found"})

        def _serve_media(self, token: str, head: bool) -> None:
            if not token or len(token) > 128:
                return self._send_media(404, head=head)
            with MEDIA_LOCK:
                entry = MEDIA_LINKS.get(token)
            if entry is None or entry["expires"] <= time.time():
                return self._send_media(404, head=head)
            if entry["kind"] == "path":
                path = _safe_local_path(entry["value"])
                if path is None:
                    return self._send_media(404, head=head)
                try:
                    size = path.stat().st_size
                    if size > MAX_SERVED_MEDIA:
                        return self._send_media(404, head=head)
                    with path.open("rb") as stream:
                        head_bytes = stream.read(65536)
                    mime = entry.get("mime") or _sniff_mime(head_bytes, path)
                    selected = _parse_range(self.headers.get("Range"), size)
                    if selected == "invalid":
                        return self._send_media(
                            416,
                            head=head,
                            mime=mime,
                            expires=entry["expires"],
                            extra_headers={"Content-Range": f"bytes */{size}"},
                        )
                    if isinstance(selected, tuple):
                        start, end = selected
                        with path.open("rb") as stream:
                            stream.seek(start)
                            data = stream.read(end - start + 1)
                        return self._send_media(
                            206,
                            data,
                            mime,
                            entry["expires"],
                            head=head,
                            file_name=entry.get("file_name"),
                            extra_headers={"Content-Range": f"bytes {start}-{end}/{size}"},
                        )
                    return self._send_media(
                        200,
                        path.read_bytes(),
                        mime,
                        entry["expires"],
                        head=head,
                        file_name=entry.get("file_name"),
                    )
                except OSError:
                    return self._send_media(404, head=head)
            else:
                payload = _fetch_remote_image(entry["value"], MAX_SERVED_MEDIA)
            if payload is None:
                return self._send_media(404, head=head)
            data, mime = payload
            return self._send_media(
                200,
                data,
                mime,
                entry["expires"],
                head=head,
                file_name=entry.get("file_name"),
            )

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
            if method == "tools/call" and isinstance(response.get("result"), dict):
                tool_name = None
                params = message.get("params")
                if isinstance(params, dict) and isinstance(params.get("name"), str):
                    tool_name = params["name"]
                enrich_media_result(response["result"], public_origin, media_ttl, tool_name)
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
    parser.add_argument("--public-origin",
                        default=os.environ.get("LMH_RS_PUBLIC_ORIGIN", "https://hub.jxcz.top"))
    parser.add_argument("--media-ttl", type=int,
                        default=int(os.environ.get("LMH_RS_MEDIA_TTL", "900")))
    parser.add_argument("--log", type=Path)
    args = parser.parse_args()

    global WECHAT_IMAGE_KEY
    WECHAT_IMAGE_KEY = _load_wechat_image_key()
    global WECHAT_IMAGE_XOR
    WECHAT_IMAGE_XOR = _load_wechat_image_xor()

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
    server = ThreadingHTTPServer((args.bind, args.port),
                                 make_handler(bridge, remote_token,
                                              args.public_origin, args.media_ttl))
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
