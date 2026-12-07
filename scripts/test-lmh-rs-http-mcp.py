import base64
import http.client
import hashlib
import importlib.util
import json
import os
import struct
import tempfile
import threading
import time
import unittest
from http.server import ThreadingHTTPServer
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "lmh_http_mcp", Path(__file__).with_name("lmh-rs-http-mcp.py")
)
BRIDGE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(BRIDGE)

PNG_1X1 = bytes.fromhex(
    "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c489"
    "0000000a49444154789c63000100000500010d0a2d420000000049454e44ae426082"
)


class BridgeMediaTests(unittest.TestCase):
    def setUp(self):
        BRIDGE.MEDIA_LINKS.clear()
        BRIDGE.QQ_PIC_INDEX.clear()
        BRIDGE.QQ_PIC_AT = 0
        self.cache_dir = tempfile.TemporaryDirectory()
        BRIDGE.MEDIA_CACHE = Path(self.cache_dir.name) / "media-cache.sqlite3"
        BRIDGE.MEDIA_CACHE_READY = False

    def tearDown(self):
        self.cache_dir.cleanup()

    def test_enriches_image_result_with_inline_content_and_expiring_link(self):
        with tempfile.TemporaryDirectory() as directory:
            image = Path(directory) / "image.png"
            image.write_bytes(PNG_1X1)
            value = {
                "items": [
                    {
                        "id": "img-1",
                        "type": "image",
                        "media_url": str(image),
                        "media": {"kind": "image", "inline": False},
                    }
                ]
            }
            result = {
                "content": [{"type": "text", "text": json.dumps(value)}],
                "structuredContent": value,
                "isError": False,
            }
            BRIDGE.enrich_media_result(result, "https://hub.example", 60)
            media = result["structuredContent"]["items"][0]["media"]
            self.assertEqual(media["inline"], True)
            self.assertEqual(media["mime_type"], "image/png")
            self.assertTrue(media["download_url"].startswith("https://hub.example/media/"))
            self.assertGreater(media["download_expires_at"], int(time.time()))
            image_blocks = [
                block for block in result["content"] if block["type"] == "image"
            ]
            self.assertEqual(len(image_blocks), 1)
            self.assertEqual(base64.b64decode(image_blocks[0]["data"]), PNG_1X1)
            self.assertEqual(
                json.loads(result["content"][0]["text"]), result["structuredContent"]
            )

    def test_link_tokens_expire_and_remote_hosts_are_bounded(self):
        token, expires = BRIDGE.issue_media_link("path", "/tmp/image.png", 30)
        self.assertEqual(BRIDGE.MEDIA_LINKS[token]["expires"], expires)
        BRIDGE.MEDIA_LINKS[token]["expires"] = int(time.time()) - 1
        BRIDGE._purge_media_links(time.time())
        self.assertNotIn(token, BRIDGE.MEDIA_LINKS)
        self.assertTrue(BRIDGE._allowed_remote_url("https://mmsns.qpic.cn/x.jpg"))
        self.assertTrue(BRIDGE._allowed_remote_url("https://gchat.qpic.cn/x.png"))
        self.assertFalse(BRIDGE._allowed_remote_url("http://127.0.0.1/x.jpg"))
        self.assertFalse(BRIDGE._allowed_remote_url("https://example.com/x.jpg"))
        item = {"platform": "qq", "type": "image", "media_url": "deadbeefdeadbeefdeadbeefdeadbeef.jpg"}
        self.assertEqual(
            BRIDGE._qq_cdn_url(item),
            "https://gchat.qpic.cn/gchatpic_new/0/0-0-DEADBEEFDEADBEEFDEADBEEFDEADBEEF/0",
        )

    def test_wechat_v2_dat_decodes_with_configured_key(self):
        from cryptography.hazmat.primitives import padding
        from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

        key = bytes.fromhex("00112233445566778899aabbccddeeff")
        plain = PNG_1X1
        padder = padding.PKCS7(128).padder()
        padded = padder.update(plain) + padder.finalize()
        cipher = Cipher(algorithms.AES(key), modes.ECB())
        encrypted = cipher.encryptor().update(padded) + cipher.encryptor().finalize()
        with tempfile.TemporaryDirectory() as directory:
            user = Path(directory) / "user"
            month = time.strftime("%Y-%m")
            img_dir = user / "Documents" / "xwechat_files" / "acct" / "msg" / "attach" / "abcdef123456full" / month / "Img"
            img_dir.mkdir(parents=True)
            dat = img_dir / "candidate.dat"
            dat.write_bytes(
                b"\x07\x08V2\x08\x07"
                + struct.pack("<LL", len(plain), 0)
                + b"\x01"
                + encrypted
            )
            item = {
                "platform": "wechat",
                "account_id": "acct",
                "type": "image",
                "id": "wx:abcdef123456:message_0.db:1",
                "timestamp": int(time.time()),
                "extra": {
                    "media_id": hashlib.md5(plain).hexdigest(),
                    "file_size": len(plain),
                },
            }
            previous_user = os.environ.get("USERPROFILE")
            previous_key = BRIDGE.WECHAT_IMAGE_KEY
            os.environ["USERPROFILE"] = str(user)
            BRIDGE.WECHAT_IMAGE_KEY = key
            try:
                resolved = BRIDGE._wechat_local_image(item)
            finally:
                BRIDGE.WECHAT_IMAGE_KEY = previous_key
                if previous_user is None:
                    os.environ.pop("USERPROFILE", None)
                else:
                    os.environ["USERPROFILE"] = previous_user
            self.assertIsNotNone(resolved)
            self.assertEqual(resolved.read_bytes(), plain)

    def test_qq_filename_resolves_against_local_pic_cache(self):
        with tempfile.TemporaryDirectory() as directory:
            cached = Path(directory) / "2026-12" / "Ori" / "0abcDEF123.png"
            cached.parent.mkdir(parents=True)
            cached.write_bytes(PNG_1X1)
            previous = os.environ.get("LMH_QQ_PIC_ROOTS")
            os.environ["LMH_QQ_PIC_ROOTS"] = directory
            try:
                item = {
                    "platform": "qq",
                    "id": "qq:hash:123",
                    "type": "image",
                    "media_url": "0ABCDEF123.PNG",
                    "media": {"kind": "image", "inline": False},
                }
                value = {"items": [item]}
                result = {
                    "content": [{"type": "text", "text": json.dumps(value)}],
                    "structuredContent": value,
                    "isError": False,
                }
                BRIDGE.enrich_media_result(result, "https://hub.example", 60)
            finally:
                if previous is None:
                    os.environ.pop("LMH_QQ_PIC_ROOTS", None)
                else:
                    os.environ["LMH_QQ_PIC_ROOTS"] = previous
                BRIDGE.QQ_PIC_INDEX.clear()
                BRIDGE.QQ_PIC_AT = 0
            self.assertEqual(item["media"]["inline"], True)
            self.assertIn("download_url", item["media"])
            self.assertTrue(any(block["type"] == "image" for block in result["content"]))

    def test_http_tool_call_and_download_url_round_trip(self):
        class FakeBridge:
            def __init__(self, result):
                self.result = result

            def request(self, message):
                return {"jsonrpc": "2.0", "id": message["id"], "result": self.result}

            def notify(self, message):
                pass

        with tempfile.TemporaryDirectory() as directory:
            image = Path(directory) / "image.png"
            image.write_bytes(PNG_1X1)
            value = {
                "items": [
                    {"id": "img-1", "type": "image", "media_url": str(image),
                     "media": {"kind": "image", "inline": False}}
                ]
            }
            result = {
                "content": [{"type": "text", "text": json.dumps(value)}],
                "structuredContent": value,
                "isError": False,
            }
            server = ThreadingHTTPServer(("127.0.0.1", 0), BRIDGE.make_handler(
                FakeBridge(result), "test-token", "http://127.0.0.1", 60
            ))
            origin = f"http://127.0.0.1:{server.server_address[1]}"
            server.RequestHandlerClass = BRIDGE.make_handler(
                FakeBridge(result), "test-token", origin, 60
            )
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                body = json.dumps({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "list_messages", "arguments": {}},
                })
                connection = http.client.HTTPConnection("127.0.0.1", server.server_address[1])
                connection.request("POST", "/mcp", body, {
                    "Authorization": "Bearer test-token",
                    "Content-Type": "application/json",
                    "Content-Length": str(len(body.encode())),
                })
                response = json.loads(connection.getresponse().read())
                blocks = response["result"]["content"]
                self.assertTrue(any(block["type"] == "image" for block in blocks))
                url = response["result"]["structuredContent"]["items"][0]["media"]["download_url"]
                self.assertTrue(url.startswith(origin + "/media/"))
                connection.request("GET", url.removeprefix(origin))
                download = connection.getresponse()
                self.assertEqual(download.status, 200)
                self.assertEqual(download.read(), PNG_1X1)
                connection.close()
            finally:
                server.shutdown()
                server.server_close()


if __name__ == "__main__":
    unittest.main()
