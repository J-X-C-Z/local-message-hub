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
