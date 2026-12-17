//! Read-only preview and confirmed, resumable migration of the legacy Python hub.
//!
//! The legacy source is always opened through SQLite URI `mode=ro&immutable=1`
//! with `query_only=ON`. Production writes are never implicit: commit requires
//! the exact preview digest bound to source bytes, options and target archive.

use crate::{
    events::{EventError, EventStore, IngestRequest, MessageMeta, NormalizedMessage},
    legacy_import::OFFLINE_PRODUCER,
    moments_local_sync,
    plugins::AccountScope,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params, params_from_iter, types::Value as SqlValue};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const PRODUCER: &str = "@offline/legacy-hub-migration-v1";
const MAX_BATCH: usize = 100;
const SIMPLE_BATCH: i64 = 2_000;
const MAX_MESSAGES_PER_PLATFORM_HARD: usize = 5_000;
const MIGRATION_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS native_legacy_migration_cursors_v1(
  confirmation TEXT NOT NULL,
  stage TEXT NOT NULL,
  cursor TEXT NOT NULL DEFAULT '',
  complete INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY(confirmation,stage)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS native_legacy_migration_receipts_v1(
  confirmation TEXT NOT NULL,
  stage TEXT NOT NULL,
  batch_key TEXT NOT NULL,
  rows_processed INTEGER NOT NULL,
  created INTEGER NOT NULL,
  unchanged INTEGER NOT NULL,
  conflicts INTEGER NOT NULL,
  cursor_after TEXT NOT NULL,
  recorded_at INTEGER NOT NULL,
  PRIMARY KEY(confirmation,stage,batch_key)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS native_legacy_media_entries_v1(
  platform TEXT NOT NULL,
  account_id TEXT NOT NULL,
  message_id TEXT NOT NULL,
  resource_index INTEGER NOT NULL,
  media_type TEXT NOT NULL,
  resource_json TEXT,
  timestamp INTEGER NOT NULL,
  conversation_id TEXT NOT NULL,
  PRIMARY KEY(platform,account_id,message_id,resource_index)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS send_requests(
  request_id TEXT PRIMARY KEY,
  payload_hash TEXT NOT NULL,
  platform TEXT NOT NULL,
  account_id TEXT NOT NULL,
  conversation_type TEXT NOT NULL,
  conversation_id TEXT NOT NULL,
  text TEXT NOT NULL,
  attachment_json TEXT NOT NULL DEFAULT '{}',
  status TEXT NOT NULL,
  message_id TEXT NOT NULL DEFAULT '',
  error_code TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS send_audit(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  request_id TEXT NOT NULL,
  action TEXT NOT NULL,
  status TEXT NOT NULL,
  timestamp INTEGER NOT NULL
);
";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("legacy hub source is unavailable or is not a regular file")]
    Source,
    #[error("legacy hub source changed while being inspected; retry preview")]
    SourceChanged,
    #[error("invalid migration input or source schema: {0}")]
    Invalid(&'static str),
    #[error("target is not an available initialized native archive")]
    Archive,
    #[error("preview confirmation does not match this exact source, scope and target archive")]
    Confirmation,
    #[error("migration key conflict in {0}; target row was not overwritten")]
    Conflict(String),
    #[error("migration storage is unavailable")]
    Storage,
}

type Result<T> = std::result::Result<T, Error>;

fn now_seconds() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn digest_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_vec(value).map(|bytes| sha256_hex(&bytes)).map_err(|_| Error::Storage)
}

/// Strict read-only/immutable SQLite open used for the legacy hub.
pub(crate) fn open_readonly_immutable(path: &Path) -> Result<Connection> {
    let meta = fs::symlink_metadata(path).map_err(|_| Error::Source)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(Error::Source);
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_err(|_| Error::Source)?.join(path)
    };
    let url = url::Url::from_file_path(&absolute).map_err(|_| Error::Source)?;
    let uri = format!("{}?mode=ro&immutable=1", url.as_str());
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ).map_err(|_| Error::Source)?;
    conn.pragma_update(None, "query_only", "ON").map_err(|_| Error::Source)?;
    Ok(conn)
}

fn online_backup_supported(conn: &Connection) -> bool {
    let Ok(mut scratch) = Connection::open_in_memory() else { return false; };
    let Ok(backup) = rusqlite::backup::Backup::new(conn, &mut scratch) else { return false; };
    backup.step(1).is_ok()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Options {
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub max_messages_per_platform: Option<usize>,
    /// `platform:source_account` -> mapped account_id (same platform).
    #[serde(default)]
    pub account_map: BTreeMap<String, String>,
    #[serde(default)]
    pub sample_nonempty_text: bool,
    #[serde(default)]
    pub batch_size: usize,
    #[serde(default)]
    pub max_batches: Option<usize>,
    /// Keep existing target rows when a same-primary-key source row differs.
    #[serde(default)]
    pub preserve_existing: bool,
}

impl Options {
    fn normalized(&self) -> Result<Options> {
        let mut copy = self.clone();
        for platform in &copy.platforms {
            if !matches!(platform.as_str(), "wechat" | "wecom" | "qq" | "telegram" | "email") {
                return Err(Error::Invalid("unsupported platform filter"));
            }
        }
        copy.platforms.sort();
        copy.platforms.dedup();
        if copy.batch_size == 0 { copy.batch_size = 100; }
        if copy.batch_size > MAX_BATCH { return Err(Error::Invalid("batch size must be 1..=100")); }
        if copy.max_messages_per_platform.is_some_and(|n| n == 0 || n > MAX_MESSAGES_PER_PLATFORM_HARD) {
            return Err(Error::Invalid("max_messages_per_platform out of range"));
        }
        for (key, value) in &copy.account_map {
            let Some((platform, account)) = key.split_once(':') else {
                return Err(Error::Invalid("account_map key must be platform:account"));
            };
            if !matches!(platform, "wechat" | "wecom" | "qq" | "telegram" | "email")
                || account.is_empty() || account.len() > 256
                || value.is_empty() || value.len() > 256
                || value.chars().any(char::is_control)
            {
                return Err(Error::Invalid("invalid account_map entry"));
            }
        }
        Ok(copy)
    }

    pub(crate) fn mapped_account(&self, platform: &str, account: &str) -> String {
        self.account_map.get(&format!("{platform}:{account}"))
            .map(|value| value.rsplit_once(':').map(|(_, a)| a).unwrap_or(value).to_owned())
            .unwrap_or_else(|| account.to_owned())
    }

    fn platform_selected(&self, platform: &str) -> bool {
        self.platforms.is_empty() || self.platforms.iter().any(|value| value == platform)
    }

    fn mapped_scopes(&self) -> BTreeMap<String, String> {
        self.account_map.iter().map(|(key, value)| {
            (key.clone(), value.rsplit_once(':').map(|(_, a)| a).unwrap_or(value).to_owned())
        }).collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceSummary {
    pub path: String,
    pub bytes: u64,
    pub mtime_ns: u128,
    pub sha256: String,
    pub wal_present: bool,
    pub wal_bytes: u64,
    pub immutable_readonly: bool,
    pub online_backup_supported: bool,
    pub unchanged_during_preview: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TargetSummary {
    pub path: String,
    pub archive_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TableSummary {
    pub name: String,
    pub rows: Option<i64>,
    pub columns: Vec<String>,
    pub known: bool,
    pub migrated: bool,
    pub unknown_columns: Vec<String>,
    pub missing_expected_columns: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PlatformSummary {
    pub platform: String,
    pub source_account_id: String,
    pub mapped_account_id: String,
    pub messages: i64,
    pub conversations: i64,
    pub contacts: i64,
    pub media_entries: i64,
    pub moments_posts: i64,
    pub moments_media: i64,
    pub min_timestamp: Option<i64>,
    pub max_timestamp: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TimestampSummary {
    pub messages_min: Option<i64>,
    pub messages_max: Option<i64>,
    pub moments_min: Option<i64>,
    pub moments_max: Option<i64>,
    pub media_min: Option<i64>,
    pub media_max: Option<i64>,
    pub send_audit_min: Option<i64>,
    pub send_audit_max: Option<i64>,
    pub send_requests_created_min: Option<i64>,
    pub send_requests_created_max: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DuplicateSummary {
    pub primary_key_duplicate_groups: BTreeMap<String, i64>,
    pub primary_key_duplicate_rows: i64,
    pub message_content_duplicate_groups: i64,
    pub message_content_duplicate_extra_rows: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MediaSummary {
    pub media_entries: i64,
    pub media_entries_by_type: BTreeMap<String, i64>,
    pub messages_with_media: i64,
    pub moments_media: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MomentsSummary {
    pub catalog_post_count: Option<i64>,
    pub posts: i64,
    pub media: i64,
    pub plan_baseline: i64,
    pub delta_from_plan: i64,
    pub explanation: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SendAuditSummary {
    pub requests: i64,
    pub audits: i64,
    pub orphan_audits: i64,
    pub request_statuses: BTreeMap<String, i64>,
    pub audit_actions: BTreeMap<String, i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UnknownColumn {
    pub table: String,
    pub column: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EstimateSummary {
    pub heuristic: bool,
    pub selected_messages: i64,
    pub message_batches: i64,
    pub import_seconds_low: u64,
    pub import_seconds_high: u64,
    pub index_seconds_low: u64,
    pub index_seconds_high: u64,
    pub assumptions: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Preview {
    pub mode: String,
    pub source: SourceSummary,
    pub target: TargetSummary,
    pub options: Options,
    pub tables: Vec<TableSummary>,
    pub platforms: Vec<PlatformSummary>,
    pub timestamps: TimestampSummary,
    pub duplicates: DuplicateSummary,
    pub media: MediaSummary,
    pub moments: MomentsSummary,
    pub send_audit: SendAuditSummary,
    pub unknown_columns: Vec<UnknownColumn>,
    pub unknown_tables: Vec<String>,
    pub estimate: EstimateSummary,
    pub confirmation: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StageReport {
    pub stage: String,
    pub table: String,
    pub rows_processed: i64,
    pub created: i64,
    pub unchanged: i64,
    #[serde(default)]
    pub preserved: i64,
    pub conflicts: i64,
    pub batches: i64,
    pub details: BTreeMap<String, i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImportReport {
    pub mode: String,
    pub confirmation: String,
    pub source_sha256: String,
    pub target_archive_id: String,
    pub partial: bool,
    pub stages: Vec<StageReport>,
    pub totals: BTreeMap<String, i64>,
}

fn known_table(name: &str) -> Option<(&'static [&'static str], bool)> {
    Some(match name {
        "conversations" => (&[
            "platform", "account_id", "id", "title", "kind", "avatar_url",
            "member_count", "last_message", "last_timestamp", "message_count", "extra",
        ], true),
        "contacts" => (&[
            "platform", "account_id", "id", "name", "avatar_url", "kind", "extra",
        ], true),
        "conversation_metadata" => (&[
            "platform", "account_id", "conversation_id", "note", "tags", "archived", "updated_at",
        ], true),
        "contact_identities" => (&[
            "platform", "account_id", "contact_id", "identity_id", "updated_at",
        ], true),
        "messages" => (&[
            "platform", "account_id", "id", "conversation_id", "sender_id", "sender_name",
            "timestamp", "type", "text", "is_self", "media_url", "file_name",
            "raw_type", "preview", "extra",
        ], true),
        "moments_catalog" => (&["account_id", "catalogued_at", "post_count"], false),
        "moments_posts" => (&["account_id", "id", "timestamp", "username", "payload"], true),
        "moments_media" => (&["account_id", "post_id", "ordinal", "payload", "cache_locator"], true),
        "media_entries" => (&[
            "platform", "account_id", "message_id", "resource_index", "media_type",
            "resource_json", "timestamp", "conversation_id",
        ], true),
        "send_requests" => (&[
            "request_id", "payload_hash", "platform", "account_id", "conversation_type",
            "conversation_id", "text", "attachment_json", "status", "message_id",
            "error_code", "created_at", "updated_at",
        ], true),
        "send_audit" => (&["id", "request_id", "action", "status", "timestamp"], true),
        "import_jobs" => (&[
            "id", "fingerprint", "filename", "staging_file", "state", "created_at",
            "updated_at", "total", "valid", "invalid", "processed", "messages",
            "conversations", "errors", "error",
        ], false),
        "mcp_operations" => (&["id", "tool", "status", "timestamp"], false),
        "operation_log" => (&[
            "id", "action", "entity_type", "entity_key", "status", "details", "timestamp",
        ], false),
        "sync_checkpoints" => (&[
            "platform", "account_id", "conversation_id", "next_offset", "cursor_json",
            "complete", "updated_at",
        ], false),
        "sqlite_sequence" => (&["name", "seq"], false),
        "sqlite_stat1" => (&["tbl", "idx", "stat"], false),
        "sqlite_stat4" => (&["tbl", "idx", "neq", "nlt", "ndlt", "sample"], false),
        _ => return None,
    })
}

fn quote_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn table_exists(db: &Connection, name: &str) -> bool {
    db.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
        [name], |_| Ok(()),
    ).optional().ok().flatten().is_some()
}

fn table_columns(db: &Connection, name: &str) -> Vec<String> {
    let sql = format!("PRAGMA table_info({})", quote_ident(name));
    db.prepare(&sql).ok().and_then(|mut stmt| {
        stmt.query_map([], |r| r.get::<_, String>(1)).ok().map(|rows| rows.flatten().collect())
    }).unwrap_or_default()
}

fn scalar_i64(db: &Connection, sql: &str) -> Option<i64> {
    db.query_row(sql, [], |r| r.get::<_, Option<i64>>(0)).ok().flatten()
}

fn group_counts(db: &Connection, sql: &str) -> BTreeMap<String, i64> {
    let Ok(mut stmt) = db.prepare(sql) else { return BTreeMap::new(); };
    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        .map(|rows| rows.flatten().collect()).unwrap_or_default()
}

fn hash_file(path: &Path) -> Result<(String, u64)> {
    let mut file = File::open(path).map_err(|_| Error::Source)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer).map_err(|_| Error::Source)?;
        if read == 0 { break; }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

fn meta_stamp(meta: &fs::Metadata) -> (u64, u128) {
    let mtime = meta.modified().ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos()).unwrap_or(0);
    (meta.len(), mtime)
}

fn expected_tables() -> &'static [&'static str] {
    &[
        "conversations", "contacts", "conversation_metadata", "contact_identities",
        "messages", "moments_posts", "moments_media", "media_entries",
        "send_requests", "send_audit",
    ]
}

fn collect_platform_counts(db: &Connection) -> BTreeMap<(String, String), PlatformSummary> {
    let mut map: BTreeMap<(String, String), PlatformSummary> = BTreeMap::new();
    fn get<'a>(map: &'a mut BTreeMap<(String, String), PlatformSummary>,
        platform: &str, account: &str) -> &'a mut PlatformSummary
    {
        map.entry((platform.to_owned(), account.to_owned())).or_insert_with(|| PlatformSummary {
            platform: platform.to_owned(),
            source_account_id: account.to_owned(),
            mapped_account_id: account.to_owned(),
            ..Default::default()
        })
    }
    if table_exists(db, "messages") {
        let sql = "SELECT platform,account_id,COUNT(*),MIN(timestamp),MAX(timestamp)
                   FROM messages GROUP BY platform,account_id";
        if let Ok(mut stmt) = db.prepare(sql) {
            if let Ok(rows) = stmt.query_map([], |r| Ok((
                r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?, r.get::<_, Option<i64>>(4)?,
            ))) {
                for row in rows.flatten() {
                    let (platform, account, count, min_ts, max_ts) = row;
                    let item = get(&mut map, &platform, &account);
                    item.messages = count;
                    item.min_timestamp = min_ts;
                    item.max_timestamp = max_ts;
                }
            }
        }
    }
    for (table, field) in [
        ("conversations", 0u8), ("contacts", 1u8), ("media_entries", 2u8),
    ] {
        if !table_exists(db, table) { continue; }
        let sql = format!("SELECT platform,account_id,COUNT(*) FROM {} GROUP BY platform,account_id", quote_ident(table));
        if let Ok(mut stmt) = db.prepare(&sql) {
            if let Ok(rows) = stmt.query_map([], |r| Ok((
                r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?,
            ))) {
                for (platform, account, count) in rows.flatten() {
                    let item = get(&mut map, &platform, &account);
                    match field {
                        0 => item.conversations = count,
                        1 => item.contacts = count,
                        _ => item.media_entries = count,
                    }
                }
            }
        }
    }
    if table_exists(db, "moments_posts") {
        let sql = "SELECT account_id,COUNT(*),MIN(timestamp),MAX(timestamp) FROM moments_posts GROUP BY account_id";
        if let Ok(mut stmt) = db.prepare(sql) {
            if let Ok(rows) = stmt.query_map([], |r| Ok((
                r.get::<_, String>(0)?, r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?, r.get::<_, Option<i64>>(3)?,
            ))) {
                for (account, count, min_ts, max_ts) in rows.flatten() {
                    let item = get(&mut map, "wechat", &account);
                    item.moments_posts = count;
                    if item.min_timestamp.is_none() { item.min_timestamp = min_ts; }
                    if item.max_timestamp.is_none() { item.max_timestamp = max_ts; }
                }
            }
        }
    }
    if table_exists(db, "moments_media") {
        let sql = "SELECT account_id,COUNT(*) FROM moments_media GROUP BY account_id";
        if let Ok(mut stmt) = db.prepare(sql) {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
                for (account, count) in rows.flatten() {
                    get(&mut map, "wechat", &account).moments_media = count;
                }
            }
        }
    }
    for value in map.values_mut() {
        value.mapped_account_id = value.source_account_id.clone();
    }
    map
}

fn inspect(source: &Path, target_dir: &Path, requested: &Options) -> Result<Preview> {
    let options = requested.normalized()?;
    let before_meta = fs::symlink_metadata(source).map_err(|_| Error::Source)?;
    if before_meta.file_type().is_symlink() || !before_meta.file_type().is_file() {
        return Err(Error::Source);
    }
    let before_stamp = meta_stamp(&before_meta);
    let (source_sha256, hashed_bytes) = hash_file(source)?;
    if hashed_bytes != before_stamp.0 { return Err(Error::SourceChanged); }
    let wal_path = PathBuf::from(format!("{}-wal", source.display()));
    let wal_meta = fs::metadata(&wal_path).ok();
    let conn = open_readonly_immutable(source)?;
    conn.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))
        .map_err(|_| Error::Source)?;
    let backup_supported = online_backup_supported(&conn);
    let target = EventStore::open(target_dir).map_err(|_| Error::Archive)?;
    target.verify().map_err(|_| Error::Archive)?;
    let archive_id = target.archive_id().to_owned();

    let table_names: Vec<String> = {
        let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .map_err(|_| Error::Source)?;
        stmt.query_map([], |r| r.get::<_, String>(0)).map_err(|_| Error::Source)?
            .collect::<rusqlite::Result<Vec<_>>>().map_err(|_| Error::Source)?
    };
    let mut tables = Vec::new();
    let mut unknown_columns = Vec::new();
    let mut unknown_tables = Vec::new();
    let mut table_counts = BTreeMap::new();
    let mut schema_fingerprint = Vec::new();
    for name in &table_names {
        let columns = table_columns(&conn, name);
        let (known, migrated, expected) = if let Some((expected, migrated)) = known_table(name) {
            (true, migrated, Some(expected))
        } else if name.starts_with("messages_fts") {
            // Derived legacy FTS tables are intentionally not migrated.
            (true, false, None)
        } else {
            (false, false, None)
        };
        let unknown = if known && expected.is_none() {
            Vec::new()
        } else if let Some(expected) = expected {
            columns.iter().filter(|column| !expected.contains(&column.as_str())).cloned().collect()
        } else if !known {
            columns.clone()
        } else {
            Vec::new()
        };
        let missing = expected.map(|expected| expected.iter()
            .filter(|column| !columns.iter().any(|value| value == *column))
            .map(|value| (*value).to_owned()).collect::<Vec<_>>()).unwrap_or_default();
        for column in &unknown {
            unknown_columns.push(UnknownColumn { table: name.clone(), column: column.clone() });
        }
        if !known { unknown_tables.push(name.clone()); }
        let rows = scalar_i64(&conn, &format!("SELECT COUNT(*) FROM {}", quote_ident(name)));
        if let Some(rows) = rows { table_counts.insert(name.clone(), rows); }
        schema_fingerprint.push(serde_json::json!({
            "name": name, "columns": columns, "rows": rows, "known": known,
            "migrated": migrated, "unknown": unknown, "missing": missing,
        }));
        tables.push(TableSummary {
            name: name.clone(), rows, columns, known, migrated,
            unknown_columns: unknown, missing_expected_columns: missing,
        });
    }

    let mut platforms: Vec<PlatformSummary> = collect_platform_counts(&conn).into_values().collect();
    for item in &mut platforms {
        item.mapped_account_id = options.mapped_account(&item.platform, &item.source_account_id);
    }
    platforms.sort_by(|a, b| (&a.platform, &a.source_account_id).cmp(&(&b.platform, &b.source_account_id)));

    let mut timestamps = TimestampSummary::default();
    if table_exists(&conn, "messages") {
        timestamps.messages_min = scalar_i64(&conn, "SELECT MIN(timestamp) FROM messages");
        timestamps.messages_max = scalar_i64(&conn, "SELECT MAX(timestamp) FROM messages");
    }
    if table_exists(&conn, "moments_posts") {
        timestamps.moments_min = scalar_i64(&conn, "SELECT MIN(timestamp) FROM moments_posts");
        timestamps.moments_max = scalar_i64(&conn, "SELECT MAX(timestamp) FROM moments_posts");
    }
    if table_exists(&conn, "media_entries") {
        timestamps.media_min = scalar_i64(&conn, "SELECT MIN(timestamp) FROM media_entries");
        timestamps.media_max = scalar_i64(&conn, "SELECT MAX(timestamp) FROM media_entries");
    }
    if table_exists(&conn, "send_audit") {
        timestamps.send_audit_min = scalar_i64(&conn, "SELECT MIN(timestamp) FROM send_audit");
        timestamps.send_audit_max = scalar_i64(&conn, "SELECT MAX(timestamp) FROM send_audit");
    }
    if table_exists(&conn, "send_requests") {
        timestamps.send_requests_created_min = scalar_i64(&conn, "SELECT MIN(created_at) FROM send_requests");
        timestamps.send_requests_created_max = scalar_i64(&conn, "SELECT MAX(created_at) FROM send_requests");
    }

    let mut duplicates = DuplicateSummary::default();
    for (table, pk) in [
        ("conversations", &["platform", "account_id", "id"][..]),
        ("contacts", &["platform", "account_id", "id"][..]),
        ("conversation_metadata", &["platform", "account_id", "conversation_id"][..]),
        ("contact_identities", &["platform", "account_id", "contact_id"][..]),
        ("messages", &["platform", "account_id", "id"][..]),
        ("moments_posts", &["account_id", "id"][..]),
        ("moments_media", &["account_id", "post_id", "ordinal"][..]),
        ("media_entries", &["platform", "account_id", "message_id", "resource_index"][..]),
        ("send_requests", &["request_id"][..]),
        ("send_audit", &["id"][..]),
    ] {
        if !table_exists(&conn, table) { continue; }
        let cols = table_columns(&conn, table);
        if !pk.iter().all(|column| cols.iter().any(|value| value == column)) { continue; }
        let pk_list: Vec<String> = pk.iter().map(|value| quote_ident(value)).collect();
        let sql = format!(
            "SELECT COUNT(*) FROM (SELECT 1 FROM {} GROUP BY {} HAVING COUNT(*)>1)",
            quote_ident(table), pk_list.join(","),
        );
        let groups = scalar_i64(&conn, &sql).unwrap_or(0);
        if groups > 0 {
            duplicates.primary_key_duplicate_groups.insert(table.to_owned(), groups);
            duplicates.primary_key_duplicate_rows += groups;
        }
    }
    if table_exists(&conn, "messages") {
        let sql = "SELECT COUNT(*),COALESCE(SUM(c-1),0) FROM (
            SELECT COUNT(*) c FROM messages
            GROUP BY platform,account_id,conversation_id,timestamp,COALESCE(text,'')
            HAVING COUNT(*)>1)";
        if let Ok((groups, extra)) = conn.query_row(sql, [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))) {
            duplicates.message_content_duplicate_groups = groups;
            duplicates.message_content_duplicate_extra_rows = extra;
        }
    }

    let mut media = MediaSummary {
        media_entries: table_counts.get("media_entries").copied().unwrap_or(0),
        moments_media: table_counts.get("moments_media").copied().unwrap_or(0),
        ..Default::default()
    };
    if table_exists(&conn, "media_entries") {
        media.media_entries_by_type = group_counts(&conn,
            "SELECT media_type,COUNT(*) FROM media_entries GROUP BY media_type ORDER BY media_type");
    }
    if table_exists(&conn, "messages") {
        media.messages_with_media = scalar_i64(&conn, "SELECT COUNT(*) FROM messages
            WHERE (media_url IS NOT NULL AND media_url<>'') OR (file_name IS NOT NULL AND file_name<>'')
               OR type IN ('image','video','voice','file','sticker','location')").unwrap_or(0);
    }

    let posts = table_counts.get("moments_posts").copied().unwrap_or(0);
    let catalog = if table_exists(&conn, "moments_catalog") {
        scalar_i64(&conn, "SELECT SUM(post_count) FROM moments_catalog")
    } else { None };
    let moments = MomentsSummary {
        catalog_post_count: catalog,
        posts,
        media: media.moments_media,
        plan_baseline: 2112,
        delta_from_plan: posts - 2112,
        explanation: format!(
            "PHASE2-PLAN.md baseline was 2,112 rows; the live legacy table currently has {posts} rows \
             (catalog post_count sum: {}). The +{} delta is new Moments synced by the still-running \
             legacy service after the plan snapshot; migration uses the current pinned source count.",
            catalog.map(|v| v.to_string()).unwrap_or_else(|| "null".into()), posts - 2112,
        ),
    };

    let mut send_audit = SendAuditSummary {
        requests: table_counts.get("send_requests").copied().unwrap_or(0),
        audits: table_counts.get("send_audit").copied().unwrap_or(0),
        ..Default::default()
    };
    if table_exists(&conn, "send_requests") {
        send_audit.request_statuses = group_counts(&conn,
            "SELECT status,COUNT(*) FROM send_requests GROUP BY status ORDER BY status");
    }
    if table_exists(&conn, "send_audit") {
        send_audit.audit_actions = group_counts(&conn,
            "SELECT action,COUNT(*) FROM send_audit GROUP BY action ORDER BY action");
        if table_exists(&conn, "send_requests") {
            send_audit.orphan_audits = scalar_i64(&conn,
                "SELECT COUNT(*) FROM send_audit a LEFT JOIN send_requests r
                 ON r.request_id=a.request_id WHERE r.request_id IS NULL").unwrap_or(0);
        }
    }

    let selected_platforms: Vec<&str> = if options.platforms.is_empty() {
        platforms.iter().map(|p| p.platform.as_str()).collect::<BTreeSet<_>>().into_iter().collect()
    } else {
        options.platforms.iter().map(String::as_str).collect()
    };
    let mut selected_messages = 0i64;
    for platform in &selected_platforms {
        let count: i64 = platforms.iter().filter(|p| p.platform == *platform)
            .map(|p| p.messages).sum();
        selected_messages += options.max_messages_per_platform
            .map(|limit| count.min(limit as i64)).unwrap_or(count);
    }
    let batch_size = options.batch_size.clamp(1, MAX_BATCH) as i64;
    let batches = if selected_messages == 0 { 0 } else { (selected_messages + batch_size - 1) / batch_size };
    let other_rows: i64 = table_counts.iter().filter(|(name, _)| {
        matches!(name.as_str(), "conversations" | "contacts" | "conversation_metadata"
            | "contact_identities" | "moments_posts" | "moments_media" | "send_requests"
            | "send_audit" | "media_entries")
    }).map(|(_, count)| *count).sum();
    let import_low = ((batches as f64 * 0.04) + (selected_messages as f64 / 180.0)
        + (other_rows as f64 / 1800.0)).round() as u64;
    let import_high = ((batches as f64 * 0.12) + (selected_messages as f64 / 60.0)
        + (other_rows as f64 / 600.0)).round() as u64;
    let index_low = (selected_messages as f64 / 500.0).ceil() as u64;
    let index_high = (selected_messages as f64 / 120.0).ceil() as u64;
    let estimate = EstimateSummary {
        heuristic: true,
        selected_messages,
        message_batches: batches,
        import_seconds_low: import_low.max(1),
        import_seconds_high: import_high.max(1),
        index_seconds_low: index_low,
        index_seconds_high: index_high,
        assumptions: format!(
            "heuristic batch={} messages <= {}; import assumes 60-180 messages/s plus {:.0}-{:.0} other rows/s; index assumes 120-500 eligible messages/s on this machine; actual values depend on disk and concurrent services",
            batch_size, MAX_BATCH, 600.0, 1800.0,
        ),
    };

    let after_meta = fs::symlink_metadata(source).map_err(|_| Error::Source)?;
    let after_stamp = meta_stamp(&after_meta);
    let unchanged = before_stamp == after_stamp;
    if !unchanged { return Err(Error::SourceChanged); }
    let source_summary = SourceSummary {
        path: source.to_string_lossy().into_owned(),
        bytes: before_stamp.0,
        mtime_ns: before_stamp.1,
        sha256: source_sha256.clone(),
        wal_present: wal_meta.is_some(),
        wal_bytes: wal_meta.map(|m| m.len()).unwrap_or(0),
        immutable_readonly: true,
        online_backup_supported: backup_supported,
        unchanged_during_preview: unchanged,
    };
    let digest_value = serde_json::json!({
        "mode": "legacy-hub-migration-preview-v1",
        "source_sha256": source_sha256,
        "source_bytes": before_stamp.0,
        "target_archive_id": archive_id,
        "scope_options": {
            "platforms": &options.platforms,
            "max_messages_per_platform": options.max_messages_per_platform,
            "account_map": options.mapped_scopes(),
            "sample_nonempty_text": options.sample_nonempty_text,
        },
        "tables": schema_fingerprint,
        "platforms": platforms,
        "timestamps": timestamps,
        "duplicates": duplicates,
        "media": media,
        "moments": moments,
        "send_audit": send_audit,
        "unknown_columns": unknown_columns,
        "unknown_tables": unknown_tables,
    });
    let confirmation = digest_json(&digest_value)?;
    Ok(Preview {
        mode: "legacy-hub-migration-preview-v1".into(),
        source: source_summary,
        target: TargetSummary { path: target_dir.to_string_lossy().into_owned(), archive_id },
        options,
        tables,
        platforms,
        timestamps,
        duplicates,
        media,
        moments,
        send_audit,
        unknown_columns,
        unknown_tables,
        estimate,
        confirmation,
    })
}

pub fn preview(source: &Path, target_dir: &Path, options: &Options) -> Result<Preview> {
    inspect(source, target_dir, options)
}

fn validate_preview_schema(preview: &Preview) -> Result<()> {
    for table in &preview.tables {
        if table.known && table.migrated
            && (!table.unknown_columns.is_empty() || !table.missing_expected_columns.is_empty())
        {
            return Err(Error::Invalid("unknown or missing source schema columns in a migrated table"));
        }
    }
    if !preview.unknown_tables.is_empty() {
        return Err(Error::Invalid("unknown source tables are present"));
    }
    if !preview.source.online_backup_supported {
        return Err(Error::Invalid("SQLite online backup API is unavailable for the source"));
    }
    Ok(())
}

fn ensure_migration_schema(store: &EventStore) -> Result<()> {
    let db = store.write_connection().map_err(|_| Error::Storage)?;
    store.verify_connection(&db).map_err(|_| Error::Storage)?;
    db.execute_batch(MIGRATION_SCHEMA).map_err(|_| Error::Storage)?;
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CursorRow {
    cursor: String,
    complete: bool,
}

fn load_cursor(store: &EventStore, confirmation: &str, stage: &str) -> Result<Option<CursorRow>> {
    let db = store.read_connection().map_err(|_| Error::Storage)?;
    if !table_exists(&db, "native_legacy_migration_cursors_v1") { return Ok(None); }
    db.query_row(
        "SELECT cursor,complete FROM native_legacy_migration_cursors_v1
         WHERE confirmation=? AND stage=?",
        (confirmation, stage),
        |r| Ok(CursorRow { cursor: r.get(0)?, complete: r.get::<_, i64>(1)? != 0 }),
    ).optional().map_err(|_| Error::Storage)
}

fn save_cursor(store: &EventStore, confirmation: &str, stage: &str, cursor: &str, complete: bool)
    -> Result<()>
{
    let db = store.write_connection().map_err(|_| Error::Storage)?;
    db.execute(
        "INSERT INTO native_legacy_migration_cursors_v1
         (confirmation,stage,cursor,complete,updated_at) VALUES(?,?,?,?,?)
         ON CONFLICT(confirmation,stage) DO UPDATE SET
           cursor=excluded.cursor,complete=excluded.complete,updated_at=excluded.updated_at",
        (confirmation, stage, cursor, i64::from(complete), now_seconds()),
    ).map_err(|_| Error::Storage)?;
    Ok(())
}

fn save_receipt(store: &EventStore, confirmation: &str, stage: &str, batch_key: &str,
    rows: i64, created: i64, unchanged: i64, conflicts: i64, cursor_after: &str) -> Result<()>
{
    let db = store.write_connection().map_err(|_| Error::Storage)?;
    db.execute(
        "INSERT INTO native_legacy_migration_receipts_v1
         (confirmation,stage,batch_key,rows_processed,created,unchanged,conflicts,cursor_after,recorded_at)
         VALUES(?,?,?,?,?,?,?,?,?)
         ON CONFLICT(confirmation,stage,batch_key) DO UPDATE SET
           rows_processed=excluded.rows_processed,created=excluded.created,
           unchanged=excluded.unchanged,conflicts=excluded.conflicts,
           cursor_after=excluded.cursor_after,recorded_at=excluded.recorded_at",
        (confirmation, stage, batch_key, rows, created, unchanged, conflicts, cursor_after, now_seconds()),
    ).map_err(|_| Error::Storage)?;
    Ok(())
}

struct StageSpec {
    stage: &'static str,
    source: &'static str,
    target: &'static str,
    columns: &'static [&'static str],
    pk: &'static [&'static str],
}

const SIMPLE_STAGES: &[StageSpec] = &[
    StageSpec {
        stage: "conversations", source: "conversations", target: "conversations",
        columns: &["platform","account_id","id","title","kind","avatar_url","member_count",
            "last_message","last_timestamp","message_count","extra"],
        pk: &["platform","account_id","id"],
    },
    StageSpec {
        stage: "contacts", source: "contacts", target: "contacts",
        columns: &["platform","account_id","id","name","avatar_url","kind","extra"],
        pk: &["platform","account_id","id"],
    },
    StageSpec {
        stage: "conversation_metadata", source: "conversation_metadata", target: "conversation_metadata",
        columns: &["platform","account_id","conversation_id","note","tags","archived","updated_at"],
        pk: &["platform","account_id","conversation_id"],
    },
    StageSpec {
        stage: "contact_identities", source: "contact_identities", target: "contact_identities",
        columns: &["platform","account_id","contact_id","identity_id","updated_at"],
        pk: &["platform","account_id","contact_id"],
    },
];

fn sql_to_json(value: &SqlValue) -> serde_json::Value {
    match value {
        SqlValue::Null => serde_json::Value::Null,
        SqlValue::Integer(number) => serde_json::json!(number),
        SqlValue::Real(number) => serde_json::json!(number),
        SqlValue::Text(text) => serde_json::json!(text),
        SqlValue::Blob(bytes) => serde_json::json!(hex::encode(bytes)),
    }
}

fn json_to_sql(value: &serde_json::Value) -> SqlValue {
    match value {
        serde_json::Value::Null => SqlValue::Null,
        serde_json::Value::Bool(flag) => SqlValue::Integer(i64::from(*flag)),
        serde_json::Value::Number(number) => number.as_i64()
            .map(SqlValue::Integer)
            .or_else(|| number.as_f64().map(SqlValue::Real))
            .unwrap_or(SqlValue::Null),
        serde_json::Value::String(text) => SqlValue::Text(text.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}

fn row_to_json_key(values: &[SqlValue], pk_indices: &[usize]) -> String {
    let key: Vec<serde_json::Value> = pk_indices.iter()
        .map(|index| sql_to_json(&values[*index])).collect();
    serde_json::to_string(&key).unwrap_or_else(|_| "[]".into())
}

fn cursor_pk_values(cursor: &str) -> Vec<SqlValue> {
    serde_json::from_str::<Vec<serde_json::Value>>(cursor)
        .map(|values| values.iter().map(json_to_sql).collect())
        .unwrap_or_default()
}

fn migrate_simple_stage(source: &Connection, store: &EventStore, preview: &Preview,
    spec: &StageSpec, budgets: &mut BatchBudget,
    allowed_request_ids: Option<&BTreeSet<String>>) -> Result<Option<StageReport>>
{
    if !table_exists(source, spec.source) { return Ok(None); }
    let target_conn = store.read_connection().map_err(|_| Error::Storage)?;
    if !table_exists(&target_conn, spec.target) {
        // Core target tables are created by EventStore::init; audit compat tables by schema.
        let db = store.write_connection().map_err(|_| Error::Storage)?;
        if spec.target == "native_legacy_media_entries_v1" {
            db.execute_batch("CREATE TABLE IF NOT EXISTS native_legacy_media_entries_v1(
              platform TEXT NOT NULL,account_id TEXT NOT NULL,message_id TEXT NOT NULL,
              resource_index INTEGER NOT NULL,media_type TEXT NOT NULL,resource_json TEXT,
              timestamp INTEGER NOT NULL,conversation_id TEXT NOT NULL,
              PRIMARY KEY(platform,account_id,message_id,resource_index)) WITHOUT ROWID;")
                .map_err(|_| Error::Storage)?;
        } else {
            return Err(Error::Archive);
        }
    }
    let confirmation = &preview.confirmation;
    let existing_cursor = load_cursor(store, confirmation, spec.stage)?;
    let start_cursor = match existing_cursor {
        Some(row) if !row.complete && !row.cursor.is_empty() => row.cursor,
        _ => String::new(),
    };
    let mut after = cursor_pk_values(&start_cursor);
    let mut report = StageReport {
        stage: spec.stage.into(), table: spec.source.into(), rows_processed: 0,
        created: 0, unchanged: 0, preserved: 0, conflicts: 0, batches: 0, details: BTreeMap::new(),
    };
    let pk_indices: Vec<usize> = spec.pk.iter().map(|pk| {
        spec.columns.iter().position(|col| col == pk).expect("known pk")
    }).collect();
    let platform_idx = spec.columns.iter().position(|col| *col == "platform");
    let account_idx = spec.columns.iter().position(|col| *col == "account_id");
    let select_cols: Vec<String> = spec.columns.iter().map(|c| quote_ident(c)).collect();
    let placeholders: Vec<&str> = spec.columns.iter().map(|_| "?").collect();
    let pk_list: Vec<String> = spec.pk.iter().map(|c| quote_ident(c)).collect();
    let mut last_key_text = start_cursor.clone();
    loop {
        if budgets.exhausted() {
            save_cursor(store, confirmation, spec.stage, &last_key_text, false)?;
            return Ok(Some(report));
        }
        let mut conditions = Vec::new();
        let mut values = Vec::new();
        if platform_idx.is_some() && !preview.options.platforms.is_empty() {
            let placeholders = vec!["?"; preview.options.platforms.len()].join(",");
            conditions.push(format!("platform IN ({placeholders})"));
            for platform in &preview.options.platforms {
                values.push(SqlValue::Text(platform.clone()));
            }
        }
        if let Some(allowed) = allowed_request_ids {
            if allowed.is_empty() {
                save_cursor(store, confirmation, spec.stage, &last_key_text, true)?;
                break;
            }
            if allowed.len() <= 5_000 {
                let placeholders = vec!["?"; allowed.len()].join(",");
                conditions.push(format!("request_id IN ({placeholders})"));
                for id in allowed { values.push(SqlValue::Text(id.clone())); }
            }
        }
        if !after.is_empty() {
            if spec.pk.len() == 1 {
                conditions.push(format!("{} > ?", pk_list[0]));
                values.push(after[0].clone());
            } else {
                conditions.push(format!("({}) > ({})", pk_list.join(","),
                    vec!["?"; spec.pk.len()].join(",")));
                values.extend(after.iter().cloned());
            }
        }
        let where_sql = if conditions.is_empty() { String::new() }
            else { format!("WHERE {}", conditions.join(" AND ")) };
        values.push(SqlValue::Integer(SIMPLE_BATCH));
        let sql = format!("SELECT {} FROM {} {where_sql} ORDER BY {} LIMIT ?",
            select_cols.join(","), quote_ident(spec.source), pk_list.join(","));
        let rows: Vec<Vec<SqlValue>> = {
            let mut stmt = source.prepare(&sql).map_err(|_| Error::Storage)?;
            stmt.query_map(params_from_iter(values.iter()), |r| {
                let mut row = Vec::with_capacity(spec.columns.len());
                for index in 0..spec.columns.len() { row.push(r.get::<_, SqlValue>(index)?); }
                Ok(row)
            }).map_err(|_| Error::Storage)?.collect::<rusqlite::Result<Vec<_>>>().map_err(|_| Error::Storage)?
        };
        if rows.is_empty() {
            save_cursor(store, confirmation, spec.stage, &last_key_text, true)?;
            break;
        }
        let mut batch_created = 0i64;
        let mut batch_unchanged = 0i64;
        let mut batch_preserved = 0i64;
        let batch_first_key = row_to_json_key(&rows[0], &pk_indices);
        let mut batch_last_key = String::new();
        {
            let mut db = store.write_connection().map_err(|_| Error::Storage)?;
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| Error::Storage)?;
            store.verify_connection(&tx).map_err(|_| Error::Storage)?;
            {
                let mut select_existing = tx.prepare(&format!(
                    "SELECT {} FROM {} WHERE {}",
                    select_cols.join(","), quote_ident(spec.target),
                    pk_list.iter().map(|col| format!("{col}=?")).collect::<Vec<_>>().join(" AND "),
                )).map_err(|_| Error::Storage)?;
                let mut insert = tx.prepare(&format!(
                    "INSERT INTO {}({}) VALUES ({})",
                    quote_ident(spec.target), select_cols.join(","), placeholders.join(","),
                )).map_err(|_| Error::Storage)?;
                for mut row in rows {
                let source_key_json = row_to_json_key(&row, &pk_indices);
                if let (Some(pi), Some(ai)) = (platform_idx, account_idx) {
                    if let SqlValue::Text(platform) = row[pi].clone() {
                        let account = match &row[ai] {
                            SqlValue::Text(value) => value.clone(),
                            _ => String::new(),
                        };
                        let mapped = preview.options.mapped_account(&platform, &account);
                        row[ai] = SqlValue::Text(mapped);
                    }
                }
                let pk_values: Vec<SqlValue> = pk_indices.iter().map(|i| row[*i].clone()).collect();
                let key_json = row_to_json_key(&row, &pk_indices);
                let existing: Option<Vec<SqlValue>> = select_existing.query_row(
                    params_from_iter(pk_values.iter()),
                    |r| {
                        let mut found = Vec::with_capacity(spec.columns.len());
                        for index in 0..spec.columns.len() { found.push(r.get::<_, SqlValue>(index)?); }
                        Ok(found)
                    },
                ).optional().map_err(|_| Error::Storage)?;
                match existing {
                    Some(old) if old == row => {
                        batch_unchanged += 1;
                    }
                    Some(_) => {
                        if preview.options.preserve_existing {
                            batch_preserved += 1;
                            batch_unchanged += 1;
                        } else {
                            return Err(Error::Conflict(format!("{}:{}", spec.target, key_json)));
                        }
                    }
                    None => {
                        insert.execute(params_from_iter(row.iter())).map_err(|_| Error::Storage)?;
                        batch_created += 1;
                    }
                }
                    batch_last_key = source_key_json;
                    report.rows_processed += 1;
                }
            }
            tx.commit().map_err(|_| Error::Storage)?;
        }
        report.created += batch_created;
        report.unchanged += batch_unchanged;
        report.preserved += batch_preserved;
        report.batches += 1;
        budgets.consume()?;
        after = cursor_pk_values(&batch_last_key);
        last_key_text = batch_last_key.clone();
        let batch_key = sha256_hex(format!("{}|{}|{}|{}", confirmation, spec.stage,
            batch_first_key, batch_last_key).as_bytes());
        save_receipt(store, confirmation, spec.stage, &batch_key, batch_created + batch_unchanged,
            batch_created, batch_unchanged, 0, &batch_last_key)?;
        save_cursor(store, confirmation, spec.stage, &last_key_text, false)?;
        if report.batches > 0 && budgets.exhausted() {
            save_cursor(store, confirmation, spec.stage, &last_key_text, false)?;
            return Ok(Some(report));
        }
    }
    Ok(Some(report))
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct MessageCursor {
    timestamp: i64,
    rowid: i64,
    platform_counts: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SourceMessage {
    rowid: i64,
    platform: String,
    account_id: String,
    id: String,
    conversation_id: String,
    sender_id: Option<String>,
    sender_name: Option<String>,
    timestamp: i64,
    kind: Option<String>,
    text: Option<String>,
    is_self: i64,
    media_url: Option<String>,
    file_name: Option<String>,
    raw_type: Option<String>,
    preview: Option<String>,
    extra: Option<String>,
}

fn source_message_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SourceMessage> {
    Ok(SourceMessage {
        rowid: row.get(0)?,
        platform: row.get(1)?,
        account_id: row.get(2)?,
        id: row.get(3)?,
        conversation_id: row.get(4)?,
        sender_id: row.get(5)?,
        sender_name: row.get(6)?,
        timestamp: row.get(7)?,
        kind: row.get(8)?,
        text: row.get(9)?,
        is_self: row.get(10)?,
        media_url: row.get(11)?,
        file_name: row.get(12)?,
        raw_type: row.get(13)?,
        preview: row.get(14)?,
        extra: row.get(15)?,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TargetMessage {
    platform: String,
    account_id: String,
    id: String,
    conversation_id: String,
    sender_id: Option<String>,
    sender_name: Option<String>,
    timestamp: i64,
    kind: Option<String>,
    text: Option<String>,
    is_self: i64,
    media_url: Option<String>,
    file_name: Option<String>,
    raw_type: Option<String>,
    preview: Option<String>,
    extra: Option<String>,
}

fn target_message_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TargetMessage> {
    Ok(TargetMessage {
        platform: row.get(0)?,
        account_id: row.get(1)?,
        id: row.get(2)?,
        conversation_id: row.get(3)?,
        sender_id: row.get(4)?,
        sender_name: row.get(5)?,
        timestamp: row.get(6)?,
        kind: row.get(7)?,
        text: row.get(8)?,
        is_self: row.get(9)?,
        media_url: row.get(10)?,
        file_name: row.get(11)?,
        raw_type: row.get(12)?,
        preview: row.get(13)?,
        extra: row.get(14)?,
    })
}

fn same_source_target(source: &SourceMessage, mapped_account: &str, target: &TargetMessage,
    title: Option<&String>) -> bool {
    let _ = title;
    source.platform == target.platform
        && mapped_account == target.account_id
        && source.id == target.id
        && source.conversation_id == target.conversation_id
        && source.sender_id == target.sender_id
        && source.sender_name == target.sender_name
        && source.timestamp == target.timestamp
        && source.kind == target.kind
        && source.text == target.text
        && (source.is_self != 0) == (target.is_self != 0)
        && source.media_url == target.media_url
        && source.file_name == target.file_name
        && source.raw_type == target.raw_type
        && source.preview == target.preview
        && source.extra == target.extra
}

fn truncate_utf8(value: &str, max: usize) -> String {
    if value.len() <= max { return value.to_owned(); }
    let mut end = max;
    while end > 0 && !value.is_char_boundary(end) { end -= 1; }
    value[..end].to_owned()
}

fn migrate_messages_stage(source: &Connection, store: &EventStore, preview: &Preview,
    budgets: &mut BatchBudget) -> Result<Option<StageReport>>
{
    if !table_exists(source, "messages") { return Ok(None); }
    let confirmation = &preview.confirmation;
    let existing_cursor = load_cursor(store, confirmation, "messages")?;
    let (mut cursor, mut report) = match existing_cursor {
        Some(row) if !row.complete && !row.cursor.is_empty() => {
            let parsed: MessageCursor = serde_json::from_str(&row.cursor).unwrap_or_default();
            (parsed, StageReport {
                stage: "messages".into(), table: "messages".into(), rows_processed: 0,
                created: 0, unchanged: 0, preserved: 0, conflicts: 0, batches: 0, details: BTreeMap::new(),
            })
        }
        _ => (MessageCursor::default(), StageReport {
            stage: "messages".into(), table: "messages".into(), rows_processed: 0,
            created: 0, unchanged: 0, preserved: 0, conflicts: 0, batches: 0, details: BTreeMap::new(),
        }),
    };
    let titles: BTreeMap<(String, String, String), String> = {
        let db = store.read_connection().map_err(|_| Error::Storage)?;
        let mut map = BTreeMap::new();
        if let Ok(mut stmt) = db.prepare("SELECT platform,account_id,id,title FROM conversations") {
            if let Ok(rows) = stmt.query_map([], |r| Ok((
                r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))) {
                for (platform, account, id, title) in rows.flatten() {
                    if let Some(title) = title {
                        map.insert((platform, account, id), title);
                    }
                }
            }
        }
        map
    };
    let selected_platforms: BTreeSet<String> = preview.platforms.iter()
        .filter(|p| p.messages > 0 && preview.options.platform_selected(&p.platform))
        .map(|p| p.platform.clone()).collect();
    let selective_rowids: Option<Vec<i64>> = if let Some(limit) = preview.options.max_messages_per_platform {
        let mut ids = BTreeSet::new();
        for platform in &selected_platforms {
            let text_filter = if preview.options.sample_nonempty_text {
                "AND text IS NOT NULL AND text<>''"
            } else { "" };
            let sql = format!(
                "SELECT rowid FROM messages WHERE platform=? {text_filter}
                 ORDER BY timestamp DESC,rowid DESC LIMIT ?"
            );
            let mut stmt = source.prepare(&sql).map_err(|_| Error::Storage)?;
            let rows = stmt.query_map(params![platform, limit as i64], |r| r.get::<_, i64>(0))
                .map_err(|_| Error::Storage)?;
            for rowid in rows { ids.insert(rowid.map_err(|_| Error::Storage)?); }
        }
        Some(ids.into_iter().collect())
    } else { None };
    loop {
        if budgets.exhausted() {
            save_cursor(store, confirmation, "messages",
                &serde_json::to_string(&cursor).unwrap_or_default(), false)?;
            return Ok(Some(report));
        }
        if let Some(limit) = preview.options.max_messages_per_platform {
            if !selected_platforms.is_empty() && selected_platforms.iter().all(|platform|
                cursor.platform_counts.get(platform).copied().unwrap_or(0) >= limit)
            {
                save_cursor(store, confirmation, "messages",
                    &serde_json::to_string(&cursor).unwrap_or_default(), true)?;
                break;
            }
        }
        let mut conditions = Vec::new();
        let mut values = Vec::new();
        if let Some(rowids) = &selective_rowids {
            if rowids.is_empty() {
                save_cursor(store, confirmation, "messages",
                    &serde_json::to_string(&cursor).unwrap_or_default(), true)?;
                break;
            }
            let placeholders = vec!["?"; rowids.len()].join(",");
            conditions.push(format!("rowid IN ({placeholders})"));
            for rowid in rowids {
                values.push(SqlValue::Integer(*rowid));
            }
        } else {
            if !preview.options.platforms.is_empty() {
                let placeholders = vec!["?"; preview.options.platforms.len()].join(",");
                conditions.push(format!("platform IN ({placeholders})"));
                for platform in &preview.options.platforms {
                    values.push(SqlValue::Text(platform.clone()));
                }
            }
            if preview.options.sample_nonempty_text {
                conditions.push("text IS NOT NULL AND text<>''".into());
            }
        }
        if cursor.rowid != 0 || cursor.timestamp != 0 {
            conditions.push("(timestamp > ? OR (timestamp = ? AND rowid > ?))".into());
            values.push(SqlValue::Integer(cursor.timestamp));
            values.push(SqlValue::Integer(cursor.timestamp));
            values.push(SqlValue::Integer(cursor.rowid));
        }
        let where_sql = if conditions.is_empty() { String::new() }
            else { format!("WHERE {}", conditions.join(" AND ")) };
        values.push(SqlValue::Integer(preview.options.batch_size as i64));
        let sql = format!(
            "SELECT rowid,platform,account_id,id,conversation_id,sender_id,sender_name,timestamp,
                    type,text,is_self,media_url,file_name,raw_type,preview,extra
             FROM messages {where_sql} ORDER BY timestamp ASC,rowid ASC LIMIT ?"
        );
        let rows: Vec<SourceMessage> = {
            let mut stmt = source.prepare(&sql).map_err(|_| Error::Storage)?;
            stmt.query_map(params_from_iter(values.iter()), source_message_row)
                .map_err(|_| Error::Storage)?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(|_| Error::Storage)?
        };
        if rows.is_empty() {
            save_cursor(store, confirmation, "messages",
                &serde_json::to_string(&cursor).unwrap_or_default(), true)?;
            break;
        }
        let first_cursor = format!("{}:{}", rows[0].timestamp, rows[0].rowid);
        let mut processed_rows = 0i64;
        let mut batch_created = 0i64;
        let mut batch_unchanged = 0i64;
        let mut batch_preserved = 0i64;
        let mut pending: BTreeMap<(String, String), (Vec<NormalizedMessage>, Vec<MessageMeta>, Vec<String>)> =
            BTreeMap::new();
        {
            let db = store.read_connection().map_err(|_| Error::Storage)?;
            let mut lookup = db.prepare(
                "SELECT platform,account_id,id,conversation_id,sender_id,sender_name,timestamp,
                        type,text,is_self,media_url,file_name,raw_type,preview,extra
                 FROM messages WHERE platform=? AND account_id=? AND id=?",
            ).map_err(|_| Error::Storage)?;
            for row in &rows {
                cursor.timestamp = row.timestamp;
                cursor.rowid = row.rowid;
                let platform = row.platform.as_str();
                if !preview.options.platform_selected(platform) { continue; }
                let count = cursor.platform_counts.entry(platform.to_owned()).or_insert(0);
                if preview.options.max_messages_per_platform.is_some_and(|limit| *count >= limit) {
                    continue;
                }
                if row.timestamp < 0 || row.id.is_empty() || row.id.len() > 256
                    || row.account_id.is_empty() || row.account_id.len() > 256
                    || row.conversation_id.is_empty() || row.conversation_id.len() > 256
                    || row.sender_id.as_ref().is_some_and(|v| v.len() > 256)
                    || row.title_or_sender_name_too_long()
                    || row.text.as_ref().is_some_and(|v| v.len() > 64 * 1024 || v.contains('\0'))
                {
                    return Err(Error::Invalid("source message violates native row bounds"));
                }
                let mapped_account = preview.options.mapped_account(platform, &row.account_id);
                let title = titles.get(&(
                    platform.to_owned(), mapped_account.clone(), row.conversation_id.clone(),
                )).or_else(|| titles.get(&(
                    platform.to_owned(), row.account_id.clone(), row.conversation_id.clone(),
                ))).map(|value| truncate_utf8(value, 1024));
                let existing: Option<TargetMessage> = lookup.query_row(
                    (platform, &mapped_account, &row.id), target_message_row,
                ).optional().map_err(|_| Error::Storage)?;
                if let Some(target) = existing {
                    if same_source_target(row, &mapped_account, &target, title.as_ref()) {
                        batch_unchanged += 1;
                        processed_rows += 1;
                        *count += 1;
                        continue;
                    }
                    if preview.options.preserve_existing {
                        batch_preserved += 1;
                        batch_unchanged += 1;
                        processed_rows += 1;
                        *count += 1;
                        continue;
                    }
                    return Err(Error::Conflict(format!("messages:{}:{}:{}", platform, mapped_account, row.id)));
                }
                let content_hash = sha256_hex(serde_json::to_vec(&serde_json::json!({
                    "platform": platform, "account_id": mapped_account, "id": row.id,
                    "conversation_id": row.conversation_id, "sender_id": row.sender_id,
                    "sender_name": row.sender_name, "timestamp": row.timestamp,
                    "type": row.kind, "text": row.text, "is_self": row.is_self != 0,
                    "media_url": row.media_url, "file_name": row.file_name,
                    "raw_type": row.raw_type, "preview": row.preview, "extra": row.extra,
                })).unwrap_or_default().as_slice());
                let row_key = digest_json(&(
                    preview.target.archive_id.clone(), "messages", platform, mapped_account.clone(),
                    row.id.clone(), content_hash,
                ))?;
                let message = NormalizedMessage {
                    platform: platform.to_owned(), account_id: mapped_account.clone(),
                    conversation_id: row.conversation_id.clone(), message_id: row.id.clone(),
                    title,
                    sender_id: row.sender_id.clone(), sender_name: row.sender_name.clone(),
                    timestamp: row.timestamp, is_self: row.is_self != 0,
                    text: row.text.clone(),
                };
                let meta = MessageMeta {
                    msg_type: row.kind.clone(), media_url: row.media_url.clone(),
                    file_name: row.file_name.clone(), raw_type: row.raw_type.clone(),
                    preview: row.preview.clone(), extra: row.extra.clone(),
                };
                let entry = pending.entry((platform.to_owned(), mapped_account)).or_default();
                entry.0.push(message);
                entry.1.push(meta);
                entry.2.push(row_key);
                *count += 1;
                processed_rows += 1;
            }
        }
        for ((platform, account), (messages, meta, row_keys)) in pending {
            let batch_key = digest_json(&(
                preview.target.archive_id.clone(), "messages", &platform, &account, &row_keys,
            ))?;
            let request = IngestRequest { idempotency_key: batch_key, messages };
            let scope = AccountScope { platform, account_id: account };
            let receipt = store.import_migration_batch(PRODUCER, request, &scope, &meta)
                .map_err(|error| match error {
                    EventError::Conflict => Error::Conflict("messages (concurrent target conflict)".into()),
                    EventError::BadRequest(message) => {
                        let _ = message;
                        Error::Invalid("native ingest rejected a source message batch")
                    }
                    _ => Error::Storage,
                })?;
            batch_created += receipt.created as i64;
            batch_unchanged += receipt.unchanged as i64;
        }
        report.rows_processed += processed_rows;
        report.created += batch_created;
        report.unchanged += batch_unchanged;
        report.preserved += batch_preserved;
        report.batches += 1;
        budgets.consume()?;
        let cursor_json = serde_json::to_string(&cursor).unwrap_or_default();
        let batch_key = sha256_hex(format!("{}|messages|{}|{}", confirmation, first_cursor, cursor_json).as_bytes());
        save_receipt(store, confirmation, "messages", &batch_key, processed_rows,
            batch_created, batch_unchanged, 0, &cursor_json)?;
        save_cursor(store, confirmation, "messages", &cursor_json, false)?;
        if budgets.exhausted() {
            save_cursor(store, confirmation, "messages", &cursor_json, false)?;
            return Ok(Some(report));
        }
    }
    Ok(Some(report))
}

impl SourceMessage {
    fn title_or_sender_name_too_long(&self) -> bool {
        self.sender_name.as_ref().is_some_and(|v| v.len() > 1024 || v.contains('\0'))
            || self.kind.as_ref().is_some_and(|v| v.len() > 256)
    }
}

pub fn commit(source_path: &Path, target_dir: &Path, confirmation: &str, requested: &Options)
    -> Result<ImportReport>
{
    let options = requested.normalized()?;
    if confirmation.len() != 64 || !confirmation.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Confirmation);
    }
    let preview = inspect(source_path, target_dir, &options)?;
    if preview.confirmation != confirmation { return Err(Error::Confirmation); }
    validate_preview_schema(&preview)?;
    let store = EventStore::open(target_dir).map_err(|_| Error::Archive)?;
    store.verify().map_err(|_| Error::Archive)?;
    ensure_migration_schema(&store)?;
    let source = open_readonly_immutable(source_path)?;
    let mut budgets = BatchBudget { remaining: options.max_batches };
    let mut stages = Vec::new();
    let mut partial = false;

    for spec in SIMPLE_STAGES {
        if budgets.exhausted() { partial = true; break; }
        if let Some(report) = migrate_simple_stage(&source, &store, &preview, spec, &mut budgets, None)? {
            let complete = load_cursor(&store, confirmation, spec.stage)?
                .is_some_and(|row| row.complete);
            stages.push(report);
            if !complete { partial = true; break; }
        }
    }
    if !partial && !budgets.exhausted() {
        if let Some(report) = migrate_messages_stage(&source, &store, &preview, &mut budgets)? {
            let complete = load_cursor(&store, confirmation, "messages")?
                .is_some_and(|row| row.complete);
            stages.push(report);
            if !complete { partial = true; }
        }
    } else if budgets.exhausted() && !stages.iter().any(|row| row.stage == "messages") {
        partial = true;
    }

    if !partial && !budgets.exhausted()
        && table_exists(&source, "moments_posts") && options.platform_selected("wechat")
    {
        let mut source_accounts: Vec<String> = Vec::new();
        let mut set = BTreeSet::new();
        if let Ok(mut stmt) = source.prepare("SELECT DISTINCT account_id FROM moments_posts") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for value in rows.flatten() { set.insert(value); }
            }
        }
        source_accounts.extend(set);
        if source_accounts.len() > 1 {
            return Err(Error::Conflict("moments:multiple_source_accounts".into()));
        }
        if let Some(source_account) = source_accounts.first() {
            let target_account = options.mapped_account("wechat", source_account);
            let moments_preview = moments_local_sync::legacy::preview_legacy(
                source_path, target_dir, &target_account,
            ).map_err(|_| Error::Invalid("moments preview failed"))?;
            let moments_receipt = moments_local_sync::legacy::commit_legacy_preserve(
                source_path, target_dir, &target_account, &moments_preview.confirmation,
                options.preserve_existing,
            ).map_err(|error| match error {
                moments_local_sync::Error::Conflict => Error::Conflict("moments".into()),
                _ => Error::Storage,
            })?;
            let rows_processed = (moments_receipt.posts_created + moments_receipt.unchanged) as i64;
            let mut details = BTreeMap::new();
            details.insert("posts_created".into(), moments_receipt.posts_created as i64);
            details.insert("media_created".into(), moments_receipt.media_created as i64);
            details.insert("unchanged_posts".into(), moments_receipt.unchanged as i64);
            details.insert("preserved_posts".into(), moments_receipt.preserved as i64);
            details.insert("source_account".into(), 0);
            let cursor = serde_json::json!({"target_account": target_account}).to_string();
            let batch_key = sha256_hex(format!("{}|moments|{}", confirmation, target_account).as_bytes());
            save_receipt(&store, confirmation, "moments", &batch_key, rows_processed,
                moments_receipt.posts_created as i64, moments_receipt.unchanged as i64, 0, &cursor)?;
            save_cursor(&store, confirmation, "moments", &cursor, true)?;
            stages.push(StageReport {
                stage: "moments".into(), table: "moments_posts+moments_media".into(),
                rows_processed, created: moments_receipt.posts_created as i64,
                unchanged: moments_receipt.unchanged as i64,
                preserved: moments_receipt.preserved as i64,
                conflicts: 0, batches: 1, details,
            });
            budgets.consume()?;
        }
    }

    let allowed_requests: Option<BTreeSet<String>> = if !options.platforms.is_empty()
        && table_exists(&source, "send_requests")
    {
        let mut set = BTreeSet::new();
        let placeholders = vec!["?"; options.platforms.len()].join(",");
        let mut stmt = source.prepare(&format!(
            "SELECT request_id FROM send_requests WHERE platform IN ({placeholders})"
        )).map_err(|_| Error::Storage)?;
        let rows = stmt.query_map(params_from_iter(options.platforms.iter().map(|p| SqlValue::Text(p.clone()))),
            |r| r.get::<_, String>(0)).map_err(|_| Error::Storage)?;
        for value in rows { set.insert(value.map_err(|_| Error::Storage)?); }
        Some(set)
    } else { None };

    const POST_STAGES: &[StageSpec] = &[
        StageSpec {
            stage: "send_requests", source: "send_requests", target: "send_requests",
            columns: &["request_id","payload_hash","platform","account_id","conversation_type",
                "conversation_id","text","attachment_json","status","message_id",
                "error_code","created_at","updated_at"],
            pk: &["request_id"],
        },
        StageSpec {
            stage: "send_audit", source: "send_audit", target: "send_audit",
            columns: &["id","request_id","action","status","timestamp"],
            pk: &["id"],
        },
        StageSpec {
            stage: "media_entries", source: "media_entries", target: "native_legacy_media_entries_v1",
            columns: &["platform","account_id","message_id","resource_index","media_type",
                "resource_json","timestamp","conversation_id"],
            pk: &["platform","account_id","message_id","resource_index"],
        },
    ];
    if !partial && !budgets.exhausted() {
        for spec in POST_STAGES {
            if budgets.exhausted() { partial = true; break; }
            let allowed = if spec.stage == "send_audit" { allowed_requests.as_ref() } else { None };
            if let Some(report) = migrate_simple_stage(&source, &store, &preview, spec,
                &mut budgets, allowed)?
            {
                let complete = load_cursor(&store, confirmation, spec.stage)?
                    .is_some_and(|row| row.complete);
                stages.push(report);
                if !complete { partial = true; break; }
            }
        }
    }

    let mut totals = BTreeMap::new();
    totals.insert("rows_processed".into(), stages.iter().map(|s| s.rows_processed).sum());
    totals.insert("created".into(), stages.iter().map(|s| s.created).sum());
    totals.insert("unchanged".into(), stages.iter().map(|s| s.unchanged).sum());
    totals.insert("preserved".into(), stages.iter().map(|s| s.preserved).sum());
    totals.insert("conflicts".into(), stages.iter().map(|s| s.conflicts).sum());
    totals.insert("batches".into(), stages.iter().map(|s| s.batches).sum());
    Ok(ImportReport {
        mode: "legacy-hub-migration-v1".into(),
        confirmation: confirmation.to_owned(),
        source_sha256: preview.source.sha256,
        target_archive_id: preview.target.archive_id,
        partial: partial || budgets.exhausted(),
        stages,
        totals,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    const LEGACY_SCHEMA: &str = "
    CREATE TABLE conversations(platform TEXT NOT NULL,account_id TEXT NOT NULL,id TEXT NOT NULL,
      title TEXT,kind TEXT,avatar_url TEXT,member_count INTEGER,last_message TEXT,
      last_timestamp INTEGER,message_count INTEGER NOT NULL DEFAULT 0,extra TEXT,
      PRIMARY KEY(platform,account_id,id));
    CREATE TABLE contacts(platform TEXT NOT NULL,account_id TEXT NOT NULL,id TEXT NOT NULL,
      name TEXT,avatar_url TEXT,kind TEXT,extra TEXT,PRIMARY KEY(platform,account_id,id));
    CREATE TABLE conversation_metadata(platform TEXT NOT NULL,account_id TEXT NOT NULL,
      conversation_id TEXT NOT NULL,note TEXT NOT NULL DEFAULT '',tags TEXT NOT NULL DEFAULT '[]',
      archived INTEGER NOT NULL DEFAULT 0,updated_at INTEGER NOT NULL,
      PRIMARY KEY(platform,account_id,conversation_id));
    CREATE TABLE contact_identities(platform TEXT NOT NULL,account_id TEXT NOT NULL,
      contact_id TEXT NOT NULL,identity_id TEXT NOT NULL,updated_at INTEGER NOT NULL,
      PRIMARY KEY(platform,account_id,contact_id));
    CREATE TABLE messages(platform TEXT NOT NULL,account_id TEXT NOT NULL,id TEXT NOT NULL,
      conversation_id TEXT NOT NULL,sender_id TEXT,sender_name TEXT,timestamp INTEGER NOT NULL DEFAULT 0,
      type TEXT,text TEXT,is_self INTEGER NOT NULL DEFAULT 0,media_url TEXT,file_name TEXT,
      raw_type TEXT,preview TEXT,extra TEXT,PRIMARY KEY(platform,account_id,id));
    CREATE TABLE moments_catalog(account_id TEXT PRIMARY KEY,catalogued_at INTEGER NOT NULL,
      post_count INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE moments_posts(account_id TEXT NOT NULL,id TEXT NOT NULL,timestamp INTEGER NOT NULL,
      username TEXT NOT NULL DEFAULT '',payload TEXT NOT NULL,PRIMARY KEY(account_id,id));
    CREATE TABLE moments_media(account_id TEXT NOT NULL,post_id TEXT NOT NULL,ordinal INTEGER NOT NULL,
      payload TEXT NOT NULL,cache_locator TEXT,PRIMARY KEY(account_id,post_id,ordinal));
    CREATE TABLE media_entries(platform TEXT NOT NULL,account_id TEXT NOT NULL,message_id TEXT NOT NULL,
      resource_index INTEGER NOT NULL,media_type TEXT NOT NULL,resource_json TEXT,
      timestamp INTEGER NOT NULL,conversation_id TEXT NOT NULL,
      PRIMARY KEY(platform,account_id,message_id,resource_index));
    CREATE TABLE send_requests(request_id TEXT PRIMARY KEY,payload_hash TEXT NOT NULL,
      platform TEXT NOT NULL,account_id TEXT NOT NULL,conversation_type TEXT NOT NULL,
      conversation_id TEXT NOT NULL,text TEXT NOT NULL,attachment_json TEXT NOT NULL DEFAULT '{}',
      status TEXT NOT NULL,message_id TEXT NOT NULL DEFAULT '',error_code TEXT NOT NULL DEFAULT '',
      created_at INTEGER NOT NULL,updated_at INTEGER NOT NULL);
    CREATE TABLE send_audit(id INTEGER PRIMARY KEY AUTOINCREMENT,request_id TEXT NOT NULL,
      action TEXT NOT NULL,status TEXT NOT NULL,timestamp INTEGER NOT NULL);
    ";

    fn fixture(root: &Path) -> PathBuf {
        let source = root.join("legacy.sqlite3");
        let conn = Connection::open(&source).unwrap();
        conn.execute_batch(LEGACY_SCHEMA).unwrap();
        conn.execute_batch(
            "INSERT INTO conversations VALUES
              ('wechat','wxid_src','wxid_peer','Peer','private',NULL,2,'hello',100,2,NULL),
              ('qq','qq_src','qq_room','QQ Room','group',NULL,3,'qq message',201,2,NULL),
              ('wecom','local','R:1','WeCom Room','group',NULL,2,'wecom',300,1,NULL),
              ('email','mail@example.invalid','email-c1','Subject','private',NULL,2,'mail body',400,1,NULL),
              ('wechat','wxid_src','wxid_dup','Dup','private',NULL,2,'dup',150,1,NULL);
             INSERT INTO contacts VALUES
              ('wechat','wxid_src','wxid_peer','Peer',NULL,'contact','{}'),
              ('qq','qq_src','qq_friend','Friend',NULL,'contact','{}');
             INSERT INTO conversation_metadata VALUES
              ('wechat','wxid_src','wxid_peer','note','[\"tag\"]',0,120);
             INSERT INTO contact_identities VALUES
              ('wechat','wxid_src','wxid_peer','identity-1',130);
             INSERT INTO messages(platform,account_id,id,conversation_id,sender_id,sender_name,timestamp,type,text,is_self,media_url,file_name,raw_type,preview,extra) VALUES
              ('wechat','wxid_src','wx:1','wxid_peer','wxid_peer','Peer',100,'text','hello',0,NULL,NULL,'1','hello','{\"quote\":\"ref\"}'),
              ('wechat','wxid_src','wx:dup2','wxid_dup','wxid_peer','Peer',150,'text','dup',0,NULL,NULL,'1','dup',NULL),
              ('wechat','wxid_src','wx:dup3','wxid_dup','wxid_peer','Peer',150,'text','dup',1,NULL,NULL,'1','dup',NULL),
              ('qq','qq_src','q1','qq_room','qq_friend','Friend',200,'image','qq message',0,'https://example.invalid/a.jpg','a.jpg','3','preview','{\"media\":1}'),
              ('qq','qq_src','q2','qq_room','qq_friend','Friend',201,'text','second',0,NULL,NULL,'1','second',NULL),
              ('wecom','local','w1','R:1','u1','User',300,'text','wecom',0,NULL,NULL,'1','wecom',NULL),
              ('email','mail@example.invalid','e1','email-c1','a@example.invalid','A',400,'text','mail body',0,NULL,NULL,'1','mail body',NULL);
             INSERT INTO moments_catalog VALUES('wxid_src',1000,2);
             INSERT INTO moments_posts VALUES
              ('wxid_src','-1',1700000001,'wxid_peer','{\"id\":\"-1\",\"nickname\":\"Peer\",\"createTime\":1700000001,\"contentDesc\":\"moment one\",\"type\":3,\"likes\":[],\"comments\":[],\"location\":{}}'),
              ('wxid_src','-2',1700000002,'wxid_peer','{\"id\":\"-2\",\"nickname\":\"Peer\",\"createTime\":1700000002,\"contentDesc\":\"moment two\",\"type\":3,\"likes\":[],\"comments\":[],\"location\":{}}');
             INSERT INTO moments_media VALUES
              ('wxid_src','-1',0,'{\"type\":\"image\",\"local_available\":false}',NULL),
              ('wxid_src','-2',0,'{\"type\":\"video\",\"local_available\":false}',NULL);
             INSERT INTO media_entries VALUES
              ('qq','qq_src','q1',0,'image','{\"name\":\"a.jpg\"}',200,'qq_room'),
              ('wechat','wxid_src','wx:1',0,'image',NULL,100,'wxid_peer');
             INSERT INTO send_requests VALUES
              ('legacy-req-1','hash1','wechat','wxid_src','private','wxid_peer','old text','{}','pending_approval','','',1000,1000),
              ('legacy-req-2','hash2','qq','qq_src','group','qq_room','old qq','{}','rejected','','',1100,1100);
             INSERT INTO send_audit(request_id,action,status,timestamp) VALUES
              ('legacy-req-1','prepared','pending_approval',1000),
              ('legacy-req-1','rejected','rejected',1050),
              ('legacy-req-2','prepared','pending_approval',1100);"
        ).unwrap();
        source
    }

    fn target(root: &Path) -> (PathBuf, EventStore) {
        let live = root.join("live");
        fs::create_dir_all(&live).unwrap();
        let store = EventStore::init(&live).unwrap();
        (live, store)
    }

    #[test]
    fn preview_is_readonly_reports_counts_and_binds_source_and_target() {
        let dir = tempfile::tempdir().unwrap();
        let source = fixture(dir.path());
        let (live, _store) = target(dir.path());
        let before = fs::symlink_metadata(&source).unwrap();
        let plan = preview(&source, &live, &Options::default()).unwrap();
        let after = fs::symlink_metadata(&source).unwrap();
        assert_eq!(meta_stamp(&before), meta_stamp(&after));
        assert!(plan.source.immutable_readonly);
        assert!(plan.source.online_backup_supported);
        assert!(plan.source.unchanged_during_preview);
        assert_eq!(plan.source.sha256, hash_file(&source).unwrap().0);
        let counts: BTreeMap<_, _> = plan.tables.iter()
            .map(|t| (t.name.as_str(), t.rows.unwrap_or(-1))).collect();
        assert_eq!(counts["messages"], 7);
        assert_eq!(counts["conversations"], 5);
        assert_eq!(counts["moments_posts"], 2);
        assert_eq!(counts["moments_media"], 2);
        assert_eq!(counts["media_entries"], 2);
        assert_eq!(counts["send_requests"], 2);
        assert_eq!(counts["send_audit"], 3);
        assert_eq!(plan.moments.posts, 2);
        assert_eq!(plan.moments.delta_from_plan, -2110);
        assert_eq!(plan.duplicates.message_content_duplicate_groups, 1);
        assert_eq!(plan.duplicates.message_content_duplicate_extra_rows, 1);
        assert!(plan.unknown_columns.is_empty());
        let platforms: BTreeMap<_, _> = plan.platforms.iter()
            .map(|p| ((p.platform.as_str(), p.source_account_id.as_str()), p.messages)).collect();
        assert_eq!(platforms[&("wechat", "wxid_src")], 3);
        assert_eq!(platforms[&("qq", "qq_src")], 2);
        assert_eq!(platforms[&("wecom", "local")], 1);
        assert_eq!(platforms[&("email", "mail@example.invalid")], 1);
        assert!(matches!(commit(&source, &live, &"0".repeat(64), &Options::default()),
            Err(Error::Confirmation)));
        // A different target archive id must not accept the preview digest.
        let (other_live, _) = target(&dir.path().join("other"));
        assert!(matches!(commit(&source, &other_live, &plan.confirmation, &Options::default()),
            Err(Error::Confirmation)));
    }

    #[test]
    fn sandbox_import_is_ordered_idempotent_and_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let source = fixture(dir.path());
        let (live, _store) = target(dir.path());
        let options = Options::default();
        let plan = preview(&source, &live, &options).unwrap();
        let first = commit(&source, &live, &plan.confirmation, &options).unwrap();
        assert!(!first.partial);
        let stages: Vec<&str> = first.stages.iter().map(|s| s.stage.as_str()).collect();
        assert_eq!(stages, vec![
            "conversations", "contacts", "conversation_metadata", "contact_identities",
            "messages", "moments", "send_requests", "send_audit", "media_entries",
        ]);
        assert_eq!(first.totals["created"], 7 + 5 + 2 + 1 + 1 + 2 + 2 + 2 + 3);
        let store = EventStore::open(&live).unwrap();
        let db = store.read_connection().unwrap();
        assert_eq!(db.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0)).unwrap(), 7);
        // Existing conversation projections must be preserved, not incremented by message ingest.
        let count: i64 = db.query_row(
            "SELECT message_count FROM conversations WHERE platform='wechat' AND account_id='wxid_src' AND id='wxid_peer'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(count, 2);
        assert_eq!(db.query_row("SELECT COUNT(*) FROM native_moments_v1", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        assert_eq!(db.query_row("SELECT COUNT(*) FROM native_moments_media_v1", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        assert_eq!(db.query_row("SELECT COUNT(*) FROM native_legacy_media_entries_v1", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        assert_eq!(db.query_row("SELECT COUNT(*) FROM send_requests", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        assert_eq!(db.query_row("SELECT COUNT(*) FROM send_audit", [], |r| r.get::<_, i64>(0)).unwrap(), 3);
        assert!(db.query_row("SELECT 1 FROM sqlite_schema WHERE name='native_send_requests'", [], |_| Ok(())).optional().unwrap().is_none());
        drop(db);

        let second = commit(&source, &live, &plan.confirmation, &options).unwrap();
        assert!(!second.partial);
        assert_eq!(second.totals["created"], 0);
        assert_eq!(second.totals["unchanged"], first.totals["created"]);
        let messages = second.stages.iter().find(|s| s.stage == "messages").unwrap();
        assert_eq!((messages.created, messages.unchanged), (0, 7));
        let moments = second.stages.iter().find(|s| s.stage == "moments").unwrap();
        assert_eq!((moments.created, moments.unchanged), (0, 2));

        // Partial run with max_batches=1 stops after a durable cursor and resumes.
        let resume_dir = tempfile::tempdir().unwrap();
        let source2 = fixture(resume_dir.path());
        let (live2, _) = target(resume_dir.path());
        let plan2 = preview(&source2, &live2, &Options::default()).unwrap();
        let short = Options { batch_size: 1, max_batches: Some(1), ..Default::default() };
        let partial = commit(&source2, &live2, &plan2.confirmation, &short).unwrap();
        assert!(partial.partial);
        let store2 = EventStore::open(&live2).unwrap();
        assert_eq!(store2.read_connection().unwrap().query_row(
            "SELECT COUNT(*) FROM native_legacy_migration_receipts_v1", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        let resumed = commit(&source2, &live2, &plan2.confirmation, &Options::default()).unwrap();
        assert!(!resumed.partial);
        let all_unchanged = commit(&source2, &live2, &plan2.confirmation, &Options::default()).unwrap();
        assert_eq!(all_unchanged.totals["created"], 0);
        assert_eq!(all_unchanged.totals["unchanged"], first.totals["created"]);
    }

    #[test]
    fn conflicts_are_reported_without_overwrite_and_unknown_columns_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let source = fixture(dir.path());
        let (live, _store) = target(dir.path());
        let plan = preview(&source, &live, &Options::default()).unwrap();
        commit(&source, &live, &plan.confirmation, &Options::default()).unwrap();
        let store = EventStore::open(&live).unwrap();
        store.write_connection().unwrap().execute(
            "UPDATE messages SET text='locally changed' WHERE platform='wechat' AND account_id='wxid_src' AND id='wx:1'",
            [],
        ).unwrap();
        let error = commit(&source, &live, &plan.confirmation, &Options::default()).unwrap_err();
        assert!(matches!(error, Error::Conflict(_)), "{error}");
        let unchanged: String = store.read_connection().unwrap().query_row(
            "SELECT text FROM messages WHERE platform='wechat' AND account_id='wxid_src' AND id='wx:1'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(unchanged, "locally changed");

        let unknown_dir = tempfile::tempdir().unwrap();
        let source2 = fixture(unknown_dir.path());
        Connection::open(&source2).unwrap()
            .execute("ALTER TABLE messages ADD COLUMN mystery TEXT", []).unwrap();
        let (live2, _) = target(unknown_dir.path());
        let plan2 = preview(&source2, &live2, &Options::default()).unwrap();
        assert!(plan2.unknown_columns.iter()
            .any(|item| item.table == "messages" && item.column == "mystery"));
        assert!(matches!(commit(&source2, &live2, &plan2.confirmation, &Options::default()),
            Err(Error::Invalid(_))));
        let store2 = EventStore::open(&live2).unwrap();
        assert_eq!(store2.read_connection().unwrap().query_row(
            "SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn preserve_existing_keeps_live_rows_and_imports_new_rows_while_default_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let source = fixture(dir.path());
        let (live, store) = target(dir.path());
        let base = Options::default();
        let first_plan = preview(&source, &live, &base).unwrap();
        commit(&source, &live, &first_plan.confirmation, &base).unwrap();
        store.write_connection().unwrap().execute_batch(
            "UPDATE conversations SET title='live title', last_timestamp=999, message_count=99
               WHERE platform='wechat' AND account_id='wxid_src' AND id='wxid_peer';
             UPDATE contacts SET name='live contact'
               WHERE platform='wechat' AND account_id='wxid_src' AND id='wxid_peer';
             UPDATE messages SET text='live message'
               WHERE platform='wechat' AND account_id='wxid_src' AND id='wx:1';
             UPDATE native_moments_v1 SET text='live moment',
               source_hash='0000000000000000000000000000000000000000000000000000000000000000'
               WHERE account_id='wxid_src' AND post_id='-1';",
        ).unwrap();
        Connection::open(&source).unwrap().execute_batch(
            "INSERT INTO conversations VALUES
               ('wechat','wxid_src','wxid_new','New Chat','private',NULL,1,'new',500,1,NULL);
             INSERT INTO contacts VALUES
               ('wechat','wxid_src','wxid_new','New Contact',NULL,'contact','{}');
             INSERT INTO messages(platform,account_id,id,conversation_id,sender_id,sender_name,timestamp,type,text,is_self,media_url,file_name,raw_type,preview,extra)
               VALUES('wechat','wxid_src','wx:new','wxid_new','wxid_peer','Peer',500,'text','new message',0,NULL,NULL,'1','new message',NULL);
             INSERT INTO moments_posts VALUES
               ('wxid_src','-3',1700000003,'wxid_peer','{\"id\":\"-3\",\"nickname\":\"Peer\",\"createTime\":1700000003,\"contentDesc\":\"moment three\",\"type\":3,\"likes\":[],\"comments\":[],\"location\":{}}');
             INSERT INTO moments_media VALUES
               ('wxid_src','-3',0,'{\"type\":\"image\",\"local_available\":false}',NULL);",
        ).unwrap();
        let default_plan = preview(&source, &live, &base).unwrap();
        let error = commit(&source, &live, &default_plan.confirmation, &base).unwrap_err();
        assert!(matches!(error, Error::Conflict(_)), "{error}");
        let preserve = Options { preserve_existing: true, ..Default::default() };
        let preserve_plan = preview(&source, &live, &preserve).unwrap();
        let report = commit(&source, &live, &preserve_plan.confirmation, &preserve).unwrap();
        assert!(!report.partial);
        assert!(report.totals["preserved"] >= 4, "{:?}", report.totals);
        let db = store.read_connection().unwrap();
        let (title, ts, count): (String, i64, i64) = db.query_row(
            "SELECT title,last_timestamp,message_count FROM conversations
             WHERE platform='wechat' AND account_id='wxid_src' AND id='wxid_peer'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!((title.as_str(), ts, count), ("live title", 999, 99));
        assert_eq!(db.query_row(
            "SELECT name FROM contacts WHERE platform='wechat' AND account_id='wxid_src' AND id='wxid_peer'",
            [], |r| r.get::<_, String>(0),
        ).unwrap(), "live contact");
        assert_eq!(db.query_row(
            "SELECT text FROM messages WHERE platform='wechat' AND account_id='wxid_src' AND id='wx:1'",
            [], |r| r.get::<_, String>(0),
        ).unwrap(), "live message");
        assert_eq!(db.query_row(
            "SELECT text FROM native_moments_v1 WHERE account_id='wxid_src' AND post_id='-1'",
            [], |r| r.get::<_, String>(0),
        ).unwrap(), "live moment");
        assert_eq!(db.query_row(
            "SELECT COUNT(*) FROM conversations WHERE platform='wechat' AND account_id='wxid_src' AND id='wxid_new'",
            [], |r| r.get::<_, i64>(0),
        ).unwrap(), 1);
        assert_eq!(db.query_row(
            "SELECT COUNT(*) FROM messages WHERE platform='wechat' AND account_id='wxid_src' AND id='wx:new'",
            [], |r| r.get::<_, i64>(0),
        ).unwrap(), 1);
        assert_eq!(db.query_row(
            "SELECT COUNT(*) FROM native_moments_v1 WHERE account_id='wxid_src' AND post_id='-3'",
            [], |r| r.get::<_, i64>(0),
        ).unwrap(), 1);
        drop(db);
        let rerun = commit(&source, &live, &preserve_plan.confirmation, &preserve).unwrap();
        assert_eq!(rerun.totals["created"], 0);
    }

    #[test]
    fn mapped_account_cursor_uses_source_keys_across_simple_batch_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let source = fixture(dir.path());
        Connection::open(&source).unwrap().execute_batch(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<2000)
             INSERT INTO conversations
             SELECT 'wechat','wxid_src','bulk-'||printf('%04d',x),'Bulk','private',
                    NULL,1,'bulk',100+x,1,NULL FROM n;",
        ).unwrap();
        let (live, _store) = target(dir.path());
        let options = Options {
            account_map: BTreeMap::from([("wechat:wxid_src".into(), "wxid_target".into())]),
            preserve_existing: true,
            ..Default::default()
        };
        let plan = preview(&source, &live, &options).unwrap();
        let report = commit(&source, &live, &plan.confirmation, &options).unwrap();
        assert!(!report.partial);
        let conversations = report.stages.iter().find(|s| s.stage == "conversations").unwrap();
        assert_eq!(conversations.rows_processed, 2005);
        assert_eq!(conversations.created, 2005);
        let store = EventStore::open(&live).unwrap();
        let db = store.read_connection().unwrap();
        assert_eq!(db.query_row(
            "SELECT COUNT(*) FROM conversations WHERE platform='wechat' AND account_id='wxid_target'",
            [], |r| r.get::<_, i64>(0),
        ).unwrap(), 2002);
        assert_eq!(db.query_row(
            "SELECT COUNT(*) FROM conversations WHERE platform='email' AND account_id='mail@example.invalid'",
            [], |r| r.get::<_, i64>(0),
        ).unwrap(), 1);
    }

    #[test]
    fn account_mapping_applies_to_all_migrated_records_and_rejects_bad_options() {
        let dir = tempfile::tempdir().unwrap();
        let source = fixture(dir.path());
        let (live, _store) = target(dir.path());
        let options = Options {
            account_map: BTreeMap::from([
                ("wechat:wxid_src".into(), "wxid_target".into()),
                ("qq:qq_src".into(), "qq:qq_target".into()),
            ]),
            ..Default::default()
        };
        let plan = preview(&source, &live, &options).unwrap();
        assert!(plan.platforms.iter().any(|p|
            p.platform == "wechat" && p.source_account_id == "wxid_src" && p.mapped_account_id == "wxid_target"));
        commit(&source, &live, &plan.confirmation, &options).unwrap();
        let store = EventStore::open(&live).unwrap();
        let db = store.read_connection().unwrap();
        for (table, column) in [
            ("conversations", "account_id"), ("contacts", "account_id"),
            ("messages", "account_id"), ("native_moments_v1", "account_id"),
            ("native_legacy_media_entries_v1", "account_id"), ("send_requests", "account_id"),
        ] {
            let count: i64 = db.query_row(&format!(
                "SELECT COUNT(*) FROM {table} WHERE account_id='wxid_target'"), [], |r| r.get(0)).unwrap();
            assert!(count > 0, "{table}.{column} mapping missing");
            let old: i64 = db.query_row(&format!(
                "SELECT COUNT(*) FROM {table} WHERE account_id='wxid_src'"), [], |r| r.get(0)).unwrap();
            assert_eq!(old, 0, "{table} retained old account");
        }
        let bad = Options { platforms: vec!["unknown".into()], ..Default::default() };
        assert!(matches!(preview(&source, &live, &bad), Err(Error::Invalid(_))));
    }
}

struct BatchBudget {
    remaining: Option<usize>,
}
impl BatchBudget {
    fn exhausted(&self) -> bool { self.remaining == Some(0) }
    fn consume(&mut self) -> Result<()> {
        if let Some(remaining) = &mut self.remaining {
            if *remaining == 0 { return Err(Error::Storage); }
            *remaining -= 1;
        }
        Ok(())
    }
}
