# Local index operations

This is the Windows production path for the ordinary live archive. It keeps
message text and vectors on this machine and does not call a remote model.

## Model

Use a UTF-8 word2vec text file accepted by `--embedding-model`. The current
deployment uses the open Chinese word vectors from
`https://github.com/Alberthch/TX-WORD2VEC-SMALL` (`45000-small.txt`,
85,828,846 bytes, SHA-256
`4418200251A72966A92A69C4082F1E262845692E82CBAA357E4EBF2339456ADF`), which
are derived from Tencent AI Lab's Chinese embeddings.

The loader accepts at most 64 MiB, so the file is trimmed to its most frequent
terms with `scripts/prepare-word2vec-subset.py`:

```text
python scripts/prepare-word2vec-subset.py \
  --source 45000-small.txt \
  --output tencent-ailab-zh-d200-35k.vec
```

The deployed file has 35,186 terms, 200 dimensions and 67,108,035 bytes
(SHA-256 `79C0EE2565BFF00AE3A651D20E133237C343B2E4BB2406371EEA107BD114C5DD`).
It identifies as `word2vec-mean-i8-v1:79c0...c5dd`. Lines whose token contains
whitespace are skipped because the loader addresses tokens with whitespace
splitting.

Place it next to the archive, for example
`.data/models/tencent-ailab-zh-d200-35k.vec`.

## Build or resume the index

The operator grant must contain `messages.read` and `mcp.sync.run`. The
`index_messages` tool installs the derived tables, processes a bounded batch
and reports `status`, `processed`, `indexed`, `pending` and `elapsed_ms`.
Repeat until `pending` is zero. A dedicated low-priority launcher is
`scripts/index-live-messages.py`:

```text
python scripts/index-live-messages.py \
  --exe target/release/local-message-hub-rs.exe \
  --live .data/live \
  --grants .data/plugins.json \
  --plugin-id local.http-bridge \
  --embedding-model .data/models/tencent-ailab-zh-d200-35k.vec \
  --token-file .data/mcp-bridge.token \
  --batch 500
```

`sync_sources` also indexes up to 500 queued messages per successful source
sync, so new and revised messages are covered without a separate daemon. The
SQLite checkpoint persists across restarts; changing the model rebuilds the
history on the next `index_messages` call.

## HTTP MCP bridge

`scripts/lmh-rs-http-mcp.py` keeps one authenticated Rust `mcp` child alive and
forwards JSON-RPC to it. It exposes the child's complete tool list, including
`index_messages` and hybrid `search_messages`, instead of the former four
hand-written read tools.

The bridge reads `.data/mcp-bridge.token` for its local grant and
`.data/remote-mcp.token` for the external Bearer token. It logs to
`.data/http-mcp.log` and serves `POST /mcp` plus an unauthenticated
`GET /health`. The production task action still points at
`.data/lmh_rs_http_mcp.py`, so deploy by copying the repository script there.

The current Windows task is `LocalMessageHubHttpMcp`. The full native HTTP
server is started by `LocalMessageHub-RustLive`; keep that task and do not
also enable the older `LocalMessageHubRs` action, which starts the same
executable without the WebUI and source configurations.

## Images in MCP tool results

Unscoped message tools now append standard MCP content blocks
(`{"type":"image","data":...,"mimeType":...}`) for local `image`, `sticker`
and `emoji` rows. Files up to 240 KiB are sent unchanged; larger files are
downscaled and re-encoded as JPEG, with at most three inline images per page
and a 720 KiB total raw-image budget. The text/structured result also carries
`media.inline`, `media.mime_type`, `media.size` and `media.compressed` so a
client can tell whether an image was attached or skipped.

The HTTP bridge adds `media.download_url` to each image item. It is an
unguessable, short-lived capability URL served by `GET /media/<token>`
(default TTL 900 seconds). Configure `--public-origin` (or
`LMH_RS_PUBLIC_ORIGIN`) and `--media-ttl` (or `LMH_RS_MEDIA_TTL`) for the
deployment origin. The reverse proxy in front of `hub.jxcz.top` must forward
`/media/` to the bridge as well as `POST /mcp`; `/mcp/media/` is also
accepted. Tokens and source paths are not written to the bridge log.

If a local file is unavailable but the row carries an HTTP(S) WeChat/QQ CDN
URL on a known `qpic.cn`/`qq.com` host, the bridge may fetch up to two such
images per result for inline display and proxies the same URL through the
expiring link. Archive text is never used as a URL, and non-CDN hosts are
rejected.

## Historical media coverage

QQ rows whose `media_url`/filename is a 32-hex image name now fall back to
`https://gchat.qpic.cn/gchatpic_new/0/0-0-<MD5>/0` when the local
`nt_data/Pic` copy is gone. New QQ syncs store that CDN locator in
`media_url`/`extra.cdn_url`. On the 2026-12-07 archive this made 522/1519 QQ
images readable (34.4%); the remainder return CDN 404 or have no local cache.

WeChat 4.x message payloads are zstd-compressed; the sync now decodes both
zstd and legacy zlib. `scripts/backfill-media-locators.py` backfills image
md5/aeskey/length metadata from the decrypted cache into historical rows.
V2 `.dat` files are AES-128-ECB containers; pass the account image key as
`--wechat-image-key` or `LMH_WECHAT_IMAGE_KEY` (16 bytes or 32 hex chars) to
enable local decode. Without that key the bridge still exposes metadata and
download links but cannot read cached WeChat images. On the current host the
key was not recoverable from a running `Weixin.exe`, so WeChat image coverage
remains 0/237.

Resolved local/CDN locators are cached in
`.data/media-resolution.sqlite3` so repeated MCP calls do not re-scan the QQ
Pic cache or re-decode WeChat containers.
