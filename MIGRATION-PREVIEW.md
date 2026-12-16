# Legacy Hub Migration Preview

- Generated: 2026-12-16T13:38:35.923906+00:00
- Mode: `legacy-hub-migration-preview-v1`
- Confirmation digest: `4252fdc6d825e8089d1b5019a6ee8c3b765dead577d5924df97e65ba6b566425`
- Preview command elapsed: 20.88s

## Read-only source verification

- Source: `C:\Users\Jxcz2\Documents\ChatGPT\本地消息整合中枢\.local\hub.sqlite3`
- Source bytes: 1,229,266,944 (`1229266944`)
- Source SHA-256: `baedfd8c78a21c353f9f67d6bc82fc048e7bf0f20c7c7b067120823006817e3f`
- Source mtime (Unix ns): `1797427150016139500`
- Companion WAL present: `True` (7,564,352 bytes; ignored by immutable view)
- SQLite open: `mode=ro&immutable=1`, `query_only=ON`: `True`
- SQLite online backup API probe: `True`
- Source size/mtime unchanged during preview: `True`
- Independent wrapper SHA-256 match: `True`
- Source size/mtime before==after (wrapper): `True`

No legacy table was updated; the legacy archive remains authoritative and read-only.

## Target archive (read-only preview binding)

- Target directory: `C:\Users\Jxcz2\Documents\ChatGPT\local-message-hub-rs\.data\live`
- Target archive id: `193feda47652b21d8d64fdaccffc1119`
- No target row was written by the preview command.
- Options: `{"account_map": {}, "batch_size": 100, "max_batches": null, "max_messages_per_platform": null, "platforms": [], "sample_nonempty_text": false}`

## Source tables

| Table | Rows | Known | Migrated | Unknown columns | Missing expected columns |
| --- | ---: | --- | --- | --- | --- |
| `contact_identities` | 0 | True | True | - | - |
| `contacts` | 35,902 | True | True | - | - |
| `conversation_metadata` | 0 | True | True | - | - |
| `conversations` | 2,367 | True | True | - | - |
| `import_jobs` | 0 | True | False | - | - |
| `mcp_operations` | 200 | True | False | - | - |
| `media_entries` | 121,533 | True | True | - | - |
| `messages` | 882,976 | True | True | - | - |
| `messages_fts` | 882,976 | True | False | - | - |
| `messages_fts_char` | 793,419 | True | False | - | - |
| `messages_fts_char_config` | 1 | True | False | - | - |
| `messages_fts_char_data` | 7,935 | True | False | - | - |
| `messages_fts_char_docsize` | 793,419 | True | False | - | - |
| `messages_fts_char_idx` | 3,042 | True | False | - | - |
| `messages_fts_config` | 1 | True | False | - | - |
| `messages_fts_data` | 31,674 | True | False | - | - |
| `messages_fts_docsize` | 882,976 | True | False | - | - |
| `messages_fts_idx` | 28,339 | True | False | - | - |
| `moments_catalog` | 1 | True | False | - | - |
| `moments_media` | 5,211 | True | True | - | - |
| `moments_posts` | 2,126 | True | True | - | - |
| `operation_log` | 0 | True | False | - | - |
| `send_audit` | 8 | True | True | - | - |
| `send_requests` | 4 | True | True | - | - |
| `sqlite_sequence` | 2 | True | False | - | - |
| `sync_checkpoints` | 671 | True | False | - | - |

Unknown tables: none

Unknown columns: none

## Per-platform counts and timestamp ranges

| Platform | Source account | Mapped account | Messages | Conversations | Contacts | Media entries | Moments posts | Moments media | Message min timestamp | Message max timestamp |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `email` | `jxcz2689@qq.com` | `jxcz2689@qq.com` | 1,631 | 1,621 | 0 | 0 | 0 | 0 | 0 | 1,793,512,905 |
| `email` | `zhaoshj26@mail2.sysu.edu.cn` | `zhaoshj26@mail2.sysu.edu.cn` | 14 | 14 | 0 | 0 | 0 | 0 | 1,787,742,008 | 1,792,592,388 |
| `qq` | `2680455179` | `2680455179` | 262,966 | 43 | 27,420 | 43,812 | 0 | 0 | 0 | 1,797,235,700 |
| `wechat` | `wxid_npd7l8dzof0a12` | `wxid_npd7l8dzof0a12` | 616,215 | 629 | 8,203 | 77,306 | 2,126 | 5,211 | 1,592,398,909 | 1,797,422,910 |
| `wecom` | `local` | `local` | 2,150 | 60 | 279 | 415 | 0 | 0 | 1,788,217,913 | 1,797,422,571 |

### Overall timestamp ranges (legacy integer seconds)

- Messages: `0` .. `1,797,422,910`
- Moments: `1,523,357,334` .. `1,797,399,904`
- Media entries: `1,592,399,685` .. `1,797,422,151`
- Send audit: `1,791,988,272` .. `1,792,074,394`
- Send requests created_at: `1,791,988,272` .. `1,792,074,389`

## Duplicate-key estimate

- Primary-key duplicate groups: `{}`
- Primary-key duplicate rows: 0
- Message content duplicate groups `(platform, account, conversation, timestamp, text)`: 4,747
- Message content duplicate extra rows: 9,054

Source rows with distinct primary keys are preserved as distinct rows; message content
duplicates are reported, not silently collapsed. Existing destination primary-key
collisions with different content abort the commit without overwriting or deleting rows.

## Media counts

- Legacy `media_entries`: 121,533
- Media entries by type: `{"1": 71, "2": 115, "file": 4232, "image": 75425, "sticker": 34997, "video": 3154, "voice": 3539}`
- Messages carrying media fields/type: 159,417
- Moments media rows: 5,211

## Moments count reconciliation (2,112 vs 2,126)

- Legacy `moments_posts`: **2,126**
- Legacy `moments_media`: **5,211**
- Legacy `moments_catalog.post_count` sum: `2,126`
- PHASE2-PLAN baseline: 2,112; delta from baseline: 14
- Verification: PHASE2-PLAN.md baseline was 2,112 rows; the live legacy table currently has 2126 rows (catalog post_count sum: 2126). The +14 delta is new Moments synced by the still-running legacy service after the plan snapshot; migration uses the current pinned source count.

## Historical send requests and audit

- Legacy `send_requests`: 4
- Legacy `send_audit`: 8
- Orphan audit rows: 0
- Request statuses: `{"failed": 1, "pending_approval": 1, "rejected": 2}`
- Audit actions: `{"approved": 1, "failed": 1, "prepared": 4, "rejected": 2}`

These rows migrate only to the legacy-compatible read-only archive tables
`send_requests` / `send_audit`; they are never inserted into executable
`native_send_requests` and remain `legacy_archived` / non-deliverable.

## Expected import and index time

- Heuristic only: `True`
- Selected messages (estimate): 882,976
- Message batches: 8,830
- Import estimate: ~5351–16054 seconds
- FTS/vector index estimate: ~1766–7359 seconds
- Assumptions: heuristic batch=100 messages <= 100; import assumes 60-180 messages/s plus 600-1800 other rows/s; index assumes 120-500 eligible messages/s on this machine; actual values depend on disk and concurrent services

## Read-only safety statement

- The source was opened with `mode=ro&immutable=1` and `query_only=ON`.
- The preview did not write to the target or any archive.
- `import-legacy-hub` requires this exact confirmation digest and re-validates
  source SHA-256, source schema/counts, options and target archive id before writing.
- Wave 4A does not run commit against the production native archive.
