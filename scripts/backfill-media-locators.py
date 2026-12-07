#!/usr/bin/env python3
"""Backfill derived media locators into the live archive.

Only the Hub's own archive and decrypted WeChat cache copies are touched.
WeChat client databases and accounts are opened read-only.
"""

import argparse
import json
import re
import sqlite3
from pathlib import Path

import zstandard


def qq_cdn(value: str) -> str | None:
    stem, dot, ext = value.strip().rpartition(".")
    if not dot or ext.lower() not in ("jpg", "jpeg", "png", "gif", "webp", "bmp"):
        return None
    md5 = Path(stem).name
    if len(md5) != 32 or not all(ch in "0123456789abcdefABCDEF" for ch in md5):
        return None
    return f"https://gchat.qpic.cn/gchatpic_new/0/0-0-{md5.upper()}/0"


def wechat_attrs(xml: str) -> dict:
    result = {}
    for name in ("md5", "aeskey", "length", "cdnthumblength", "cdnthumburl",
                 "cdnmidimgurl", "cdnbigimgurl"):
        match = re.search(rf'{name}="([^"]*)"', xml)
        if match:
            result[name] = match.group(1)
    return result


def wechat_tables(cache_dir: Path) -> dict[str, dict[str, str]]:
    result = {}
    for path in sorted(cache_dir.glob("message__message_*.db")):
        with sqlite3.connect(f"file:{path}?mode=ro", uri=True) as db:
            tables = [row[0] for row in db.execute(
                "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'"
            )]
        result[path.name] = {name[4:16]: name for name in tables}
    return result


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--live", type=Path, required=True)
    parser.add_argument("--wechat-cache", type=Path, required=True)
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()

    zstd = zstandard.ZstdDecompressor()
    tables = wechat_tables(args.wechat_cache)
    db = sqlite3.connect(args.live)
    qq = wechat = 0
    try:
        db.execute("BEGIN")
        for message_id, media_url, file_name, extra_raw in db.execute(
            "SELECT id,media_url,file_name,extra FROM messages "
            "WHERE platform='qq' AND type='image'"
        ).fetchall():
            url = qq_cdn(media_url or file_name or "")
            if not url:
                continue
            extra = json.loads(extra_raw) if extra_raw else {}
            if not isinstance(extra, dict):
                extra = {}
            if extra.get("cdn_url") == url and media_url == url:
                continue
            extra["cdn_url"] = url
            db.execute(
                "UPDATE messages SET media_url=?,extra=? WHERE id=?",
                (url, json.dumps(extra, ensure_ascii=False, separators=(",", ":")), message_id),
            )
            qq += 1

        for message_id, extra_raw in db.execute(
            "SELECT id,extra FROM messages WHERE platform='wechat' AND type='image'"
        ).fetchall():
            parts = message_id.split(":")
            if len(parts) != 4 or parts[0] != "wx":
                continue
            _, conv, db_file, local_id = parts
            cache_name = f"message__{db_file}"
            table = tables.get(cache_name, {}).get(conv)
            if not table:
                continue
            cache = args.wechat_cache / cache_name
            with sqlite3.connect(f"file:{cache}?mode=ro", uri=True) as source:
                row = source.execute(
                    f'SELECT message_content FROM "{table}" WHERE local_id=?', (int(local_id),)
                ).fetchone()
            if not row or not isinstance(row[0], (bytes, bytearray)):
                continue
            try:
                xml = zstd.decompress(bytes(row[0]), max_output_size=8 * 1024 * 1024).decode(
                    "utf-8", "replace"
                )
            except zstandard.ZstdError:
                continue
            attrs = wechat_attrs(xml)
            md5 = attrs.get("md5")
            if not md5:
                continue
            extra = json.loads(extra_raw) if extra_raw else {}
            if not isinstance(extra, dict):
                extra = {}
            extra["media_id"] = md5
            for key in ("aeskey", "cdnthumburl", "cdnmidimgurl", "cdnbigimgurl"):
                if attrs.get(key):
                    extra[key] = attrs[key]
            for key in ("length", "cdnthumblength"):
                if attrs.get(key):
                    try:
                        extra["file_size" if key == "length" else key] = int(attrs[key])
                    except ValueError:
                        pass
            db.execute(
                "UPDATE messages SET media_url=?,extra=? WHERE id=?",
                (f"wechat-media://{md5}", json.dumps(extra, ensure_ascii=False, separators=(",", ":")),
                 message_id),
            )
            wechat += 1
        if args.dry_run:
            db.rollback()
        else:
            db.commit()
    except Exception:
        db.rollback()
        raise
    finally:
        db.close()
    print(json.dumps({"qq_images": qq, "wechat_images": wechat, "dry_run": args.dry_run}))


if __name__ == "__main__":
    main()
