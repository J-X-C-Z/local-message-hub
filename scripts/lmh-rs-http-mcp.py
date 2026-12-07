#!/usr/bin/env python3
"""Tailnet HTTP MCP bridge for the Rust local-message-hub archive.

The bridge keeps one authenticated Rust ``mcp`` child alive and forwards
JSON-RPC requests to it. That exposes the same tool set as the child,
including ``index_messages`` and hybrid ``search_messages``.
"""

import argparse
import base64
import hmac
import json
import logging
import os
import queue
import secrets
import stat
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit
from urllib.request import Request, url2pathname, urlopen


PROTOCOLS = ("2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05")
MAX_BODY = 1024 * 1024
MAX_MEDIA_LINKS = 512
MAX_SERVED_MEDIA = 32 * 1024 * 1024
MAX_INLINE_MEDIA = 2 * 1024 * 1024
REMOTE_MEDIA_HOSTS = ("qpic.cn", "qq.com", "weixin.qq.com", "wecom.qq.com", "qlogo.cn")
MEDIA_LINKS: dict[str, dict] = {}
MEDIA_LOCK = threading.Lock()
QQ_PIC_INDEX: dict[str, Path] = {}
QQ_PIC_AT = 0.0
QQ_PIC_LOCK = threading.Lock()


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


def _local_media_path(item: dict) -> Path | None:
    extra = item.get("extra") if isinstance(item.get("extra"), dict) else {}
    candidates = [item.get("media_url"), extra.get("local_path"), extra.get("path")]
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
        try:
            info = path.stat()
        except OSError:
            continue
        if path.is_absolute() and stat.S_ISREG(info.st_mode):
            return path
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
    extra = item.get("extra") if isinstance(item.get("extra"), dict) else {}
    for candidate in (item.get("media_url"), extra.get("local_path")):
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
        if path is not None and path.is_file():
            return path
    return None


def _remote_media_url(item: dict) -> str | None:
    extra = item.get("extra") if isinstance(item.get("extra"), dict) else {}
    for candidate in (item.get("media_url"), extra.get("url")):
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
        if path.stat().st_size > limit:
            return None
        data = path.read_bytes()
    except OSError:
        return None
    sniffed = _sniff_image(data)
    return (data, sniffed[0]) if sniffed else None


def _purge_media_links(now: float) -> None:
    for token, entry in list(MEDIA_LINKS.items()):
        if entry["expires"] <= now:
            MEDIA_LINKS.pop(token, None)
    while len(MEDIA_LINKS) >= MAX_MEDIA_LINKS:
        MEDIA_LINKS.pop(next(iter(MEDIA_LINKS)), None)


def issue_media_link(kind: str, value: str, ttl: int) -> tuple[str, int]:
    now = time.time()
    expires = int(now + max(30, ttl))
    token = secrets.token_urlsafe(24)
    with MEDIA_LOCK:
        _purge_media_links(now)
        MEDIA_LINKS[token] = {"kind": kind, "value": value, "expires": expires}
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


def enrich_media_result(result: dict, public_origin: str, ttl: int) -> None:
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
    for item in items:
        if not isinstance(item, dict) or item.get("type") not in ("image", "sticker", "emoji"):
            continue
        info = item.get("media") if isinstance(item.get("media"), dict) else {}
        message_id = str(item.get("id") or "")
        local = _local_media_path(item) or _qq_pic_path(item)
        remote = None if local else _remote_media_url(item)
        if local is not None:
            token, expires = issue_media_link("path", str(local), ttl)
        elif remote is not None:
            token, expires = issue_media_link("url", remote, ttl)
        else:
            token = expires = None
        if token is not None:
            info["download_url"] = f"{public_origin.rstrip('/')}/media/{token}"
            info["download_expires_at"] = expires
        if not info.get("inline"):
            if local is not None:
                payload = _read_local_image(local)
            elif remote is not None and remote_fetches < 2:
                remote_fetches += 1
                payload = _fetch_remote_image(remote)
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
        changed = True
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
                        head: bool = False) -> None:
            body = data or b""
            self.send_response(status)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control",
                             f"private, max-age={max(0, min(60, expires - int(time.time())))}")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Referrer-Policy", "no-referrer")
            if status == 200:
                self.send_header("Content-Disposition", "inline")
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
                payload = _read_local_image(Path(entry["value"]), MAX_SERVED_MEDIA)
            else:
                payload = _fetch_remote_image(entry["value"], MAX_SERVED_MEDIA)
            if payload is None:
                return self._send_media(404, head=head)
            data, mime = payload
            return self._send_media(200, data, mime, entry["expires"], head=head)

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
                enrich_media_result(response["result"], public_origin, media_ttl)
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
