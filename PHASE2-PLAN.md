# Phase 2: Rust-native capability completion

Stage 1 baseline: `C:\Users\Jxcz2\Documents\ChatGPT\local-message-hub-rs` is
on `J-X-C-Z/torpedo@936fe60`; the deployed Rust archive had full model
checkpoints and FTS coverage at the Stage 1 verification snapshot. The legacy
Python archive remains read-only and authoritative only until Phase 2 cutover.

## Parallel work lanes

| Lane | Scope | Main files | Acceptance |
| --- | --- | --- | --- |
| A | Email live source | `src/imap_readonly.rs`, `src/imap_readonly_import.rs`, `src/eml_import.rs`, new `src/email_local_sync.rs`, `src/main.rs`, `src/events.rs`, `src/mcp_scoped.rs` | Multi-account incremental UID sync; successful messages commit per message; failed/truncated bodies have durable retryable error records; no cursor skips a failed UID; fixture and live read-only smoke pass |
| B | Moments | `src/moments.rs`, `src/moments_http.rs`, new `src/moments_local_sync.rs`, `src/mcp*.rs`, migration extractor | Live WeChat `sns.db` sync plus idempotent import of the 2,112 legacy rows; MCP `search_moments` and bounded media retrieval work with exact account scope |
| C | Send request/audit | `src/drafts.rs`, `src/draft_review.rs`, `src/draft_handoff.rs`, `src/wecom_bot_release.rs`, new `src/send_requests.rs`, new `src/send_http.rs`, MCP definitions | Immutable request body hash, pending/approved/rejected/delivered states, expiring confirmation, idempotent retry, append-only audit; duplicate approval never sends twice; no automatic send |
| D | MCP parity | `src/mcp.rs`, `src/mcp_scoped.rs`, `src/mcp_sync.rs`, `src/mcp_incoming.rs`, `src/mcp_media.rs`, new compatibility module/tests | Every row in the 40-tool table has an explicit Rust implementation, deliberate replacement, or documented non-goal; `tools/list` and scoped smoke tests pass |
| E | Legacy migration | new `scripts/migrate-legacy-hub.py` plus native import helper, `src/legacy_import.rs`, `src/main.rs`, indexer | Read-only/immutable legacy source; preview counts/checksum; resumable batches; rerun is all `unchanged`; no legacy writes; FTS/vector coverage reaches 100% of eligible destination rows |
| F | Client cutover | task XML/script backups, Magpie/Codex config backup, `scripts/start_rs_hub.ps1`, `scripts/lmh-rs-http-mcp.py` | Canary parity, one active server per client, 40-tool smoke, rollback restores legacy task/config and restarts within one minute without deleting either archive |
| G | WeChat V2 media key | `scripts/lmh-rs-http-mcp.py`, `scripts/start_rs_hub.ps1`, new restricted key provider, Rust media decoder module | Key is read from a protected local source and injected only into the child process environment/secure input; no plaintext in Git, logs, task XML or process arguments; V2 sample decrypts with matching MIME/size/hash |
| H | Active media/attachment tools | `src/mcp_media.rs`, `src/mcp.rs`, `scripts/lmh-rs-http-mcp.py`, new `src/media.rs`, `src/media_catalog_http.rs` | MCP accepts exact message ID plus media selector and returns metadata plus bounded bytes or expiring URL for original image, file, video and voice; path traversal, symlink, size and MIME checks pass |
| I | Real media e2e | bridge, scheduler, Tailnet reverse proxy configuration, acceptance fixture manifest | Real WeChat and QQ images fetch from `https://hub.jxcz.top/media/<token>` with HTTP 200, matching SHA-256/MIME/dimensions; expiry and range behavior pass; secrets remain redacted |

## A. Email details

Reuse the pinned TLS/UID safety in `src/imap_readonly.rs` and the durable
progress pattern in `src/imap_readonly_import.rs`; do not build a second IMAP
parser. Add an operator-owned multi-account config with secrets protected by a
restricted local file or Windows DPAPI. Poll or use UID search windows with
bounded batches. Fetch a message, append it through `EventStore::ingest`, and
record its UID/progress in one transaction. A body timeout or truncation must
create a per-account/per-UID failure record with a safe code and retry time; it
must not discard successful messages or advance past unresolved work silently.
The legacy messages are `881,833` total including email `1,645`.

## B. Moments details

Rust already has a detached Moments catalog and HTTP list/export in
`src/moments.rs` and `src/moments_http.rs`. Add a live reader that snapshots
WeChat `sns.db` with the same read-only/decryption rules as WeChat sync, maps
authors/captions/timestamps/location/media into the native catalog, and keeps
an idempotent checkpoint. Add MCP tools for `search_moments` and bounded
`get_moment_media`. Migrate all legacy `moments_posts`/`moments_media` rows
(target: 2,112 posts) through the preview/commit path, not by copying the old
SQLite file.

## C. Send approval and audit

Keep send preparation separate from delivery. `send_requests` stores an exact
target, body hash, selected channel/account and state; `send_audit` is
append-only and written in the same transaction as each state transition.
Reuse the challenge/expiry/CAS machinery in `src/draft_review.rs` and
`src/wecom_bot_release.rs`. Require an explicit local human confirmation for
QQ/WeChat/WeCom release; MCP may prepare and read status but cannot approve or
deliver. Preserve legacy historical request/audit rows as archived audit
records without making them executable.

## D. Legacy 40 MCP tools vs Rust

Rust currently exposes seven base tools plus conditional tools in source. The
locked `local.http-bridge` grant exposes these 8:
`list_conversations`, `list_messages`, `list_recent_messages`,
`search_messages`, `index_messages`, `get_message_context`, `list_contacts`,
`sync_sources`. Source also contains `wait_for_new_messages`,
`get_source_status`, and `manage_conversation_note` behind other grants.

| Legacy MCP tool | Rust status | Implementation route |
| --- | --- | --- |
| `list_conversations` | exists | Keep existing scoped tool |
| `list_messages` | exists | Keep; verify legacy response fields |
| `search_messages` | exists | Keep keyword/semantic/hybrid modes |
| `get_message_context` | exists | Keep exact-scope cursor behavior |
| `list_contacts` | exists | Keep |
| `wait_for_new_messages` | source exists, not in current bridge grant | Expose via grant capability and test cursor/timeout |
| `get_source_status` | source exists, not in current bridge grant | Expose and add per-account coverage/error fields |
| `list_accounts` | missing | Wrap `index_overview`/native account query as MCP tool |
| `list_sources` | missing | Wrap source manifest/count query |
| `get_message` | missing | Exact-scope single-message read via `Store` |
| `get_quoted_message_context` | missing | Reuse quote lookup in `Store` |
| `list_media` | missing | New generic media catalog tool |
| `get_attachment` | missing | Generic bounded attachment read |
| `download_attachment` | missing | Generic token URL/stream download |
| `get_contact_avatar` | missing | Local avatar resolver with allowlist |
| `list_group_members` | missing | Local group-member reader with exact account scope |
| `get_qq_cache_resource` | missing | Reuse QQ cache resolver in Rust or bridge |
| `list_qq_cache_resources` | missing | Paginated media catalog tool |
| `get_qq_forward_attachment` | missing | Bounded forward attachment tool |
| `list_qq_forward_attachments` | missing | Forward catalog listing |
| `get_wechat_source_media` | missing | WeChat local media resolver; safely inject key |
| `list_wechat_source_media` | missing | Scoped media listing |
| `get_wechat_article_full_text` | missing | Bounded local article cache reader |
| `list_imports` | missing | Wrap native import job catalog |
| `get_import_status` | missing | Wrap exact import receipt/status |
| `search_moments` | missing | Add after native Moments sync |
| `get_moment_media` | missing | Bounded native Moments media tool |
| `list_campus_sources` | missing in MCP | Wrap existing `campus.rs`/`campus_http.rs` |
| `get_campus_briefing` | missing in MCP | Wrap existing campus briefing service |
| `get_campus_information` | missing in MCP | Exact campus item lookup |
| `search_campus_information` | missing in MCP | Reuse campus search with bounds |
| `get_annual_report` | missing in MCP | Wrap `annual_report.rs` with local scope |
| `get_pair_report` | missing in MCP | Wrap `pair_report.rs` with exact account scope |
| `get_relationship_timeline` | missing in MCP | Wrap `relationship.rs` timeline |
| `get_relationship_achievements` | missing in MCP | Wrap relationship achievement query |
| `list_relationship_footprint` | missing in MCP | Wrap bounded relationship inventory |
| `list_private_chat_profiles` | missing in MCP | Private profile catalog |
| `list_group_chat_profiles` | missing in MCP | Group profile catalog |
| `send_wechat_message` | missing | Prepare/status first; delivery only after explicit approval |
| `get_wechat_send_status` | missing | Read-only send request status |

Rust also has non-legacy tools `list_recent_messages`, `index_messages`,
`sync_sources`, and `manage_conversation_note`; keep them as native additions.
Each new MCP tool must declare exact permissions and reject unknown fields,
cross-account IDs and unbounded responses.

## E. Migration algorithm

Open `legacy\.local\hub.sqlite3` using `mode=ro&immutable=1` and take an online
backup before any migration. Produce a preview containing source size/hash,
per-table and per-platform counts, timestamp range, duplicate key estimate,
unknown schema columns and media counts. Commit only after an explicit digest.

Import in order: conversations -> contacts -> conversation metadata/contact
identities -> messages -> Moments -> historical send audit -> optional local
import metadata. Derive the idempotency key from
`(archive_id, table, platform, account_id, primary_key, content_hash)` and use
`EventStore::ingest`; row order within a batch must preserve timestamp and
source-row tie order. Keep a migration receipt per batch and resume by cursor.
Never delete or update destination rows by key collision: report a conflict.
After import, run the local indexer until both FTS and model checkpoints equal
the destination total; then compare platform counts/timestamp maxima and run
representative context/quoted-message/media searches.

## F. Smooth client cutover and rollback

Before cutover back up `C:\Users\Jxcz2\.codex\config.toml`, the Magpie
local-message-hub connector definition, task XML for
`LocalMessageHub-RustLive`/`LocalMessageHubHttpMcp`, and the legacy startup
scripts. Register a dedicated least-privilege Rust grant with the approved tool
set. Switch one client at a time: initialize, `tools/list`, fixture parity
calls, then real read calls. Only after canary success disable the legacy
watchdog/venv/http-MCP task actions and stop the legacy processes; do not delete
the legacy archive or config. Rollback restores the saved tasks/config and
starts the legacy watchdog while leaving the Rust archive untouched. The
legacy and Rust processes must not both serve the same client session during
the cutover window.

## G/H/I. Mandatory media completion

The HTTP bridge already contains `_decode_wechat_v2`, `WECHAT_IMAGE_KEY`,
`--wechat-image-key`, and the `LMH_WECHAT_IMAGE_KEY` environment fallback;
`scripts/start_rs_hub.ps1` does not yet inject a protected key into the child.
Resolve the existing local key into a DPAPI/ACL-protected value, inject it into
the bridge child environment only, and add redaction assertions that scan
bridge logs, task arguments and command lines. Prefer moving the decoder into
the Rust media module so the long-term Rust-native path does not depend on the
Python bridge.

Add MCP media tools keyed by exact platform/account/conversation/message ID and
an attachment selector/index. Return metadata and either bounded bytes or a
short-lived `https://hub.jxcz.top/media/<token>` capability URL. Cover original
WeChat/QQ images, files, video and voice; enforce local-root containment,
symlink rejection, per-item/total byte caps, MIME sniffing, range serving and
token expiry. The URL must work through the real `hub.jxcz.top` route, with no
archive path or secret in the response.

Phase 2 acceptance must include at least one real WeChat V2 image and one real
QQ image: obtain them through the MCP media tool, download the returned HTTPS
URL from a separate client, assert HTTP 200, compare SHA-256/MIME/dimensions
against the decrypted local source, verify Range/expiry behavior, and inspect
logs/task XML/Git for any plaintext key. Synthetic fixtures are smoke tests,
not completion evidence.
