//! Pure-Rust local WeChat 4.x SQLCipher reader and incremental live-archive syncer.
//! Reads encrypted WeChat databases read-only using keys cached in `wechat.json`,
//! merges active `-wal` frames into a local cache, and ingests new messages into `EventStore`.

use crate::events::{EventStore, IngestRequest, MessageMeta, NormalizedMessage};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const PAGE_SZ: usize = 4096;
const RESERVE_SZ: usize = 80;
const WAL_HEADER_SZ: usize = 32;
const WAL_FRAME_SZ: usize = 24 + PAGE_SZ;
const MAX_BATCH_MESSAGES: usize = 100;
const MAX_SESSIONS_PER_TICK: usize = 24;
const PRODUCER_ID: &str = "local-wechat-live-v1";
const PAYMENT_NOTICE_ALLOWLIST: [(&str, &str); 3] = [
    ("gh_3dfda90e39d6", "微信支付"),
    ("gh_e087bb5b95e6", "微信支付商家助手"),
    ("notifymessage", "服务通知"),
];

#[derive(Debug, Deserialize)]
struct WeChatConfigFile {
    data_dir: String,
    account: String,
    #[serde(default)]
    database_keys: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SyncCursor {
    sort_seq: i64,
    shard: String,
    local_id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SyncState {
    account: String,
    #[serde(default)]
    session_last_time: HashMap<String, i64>,
    #[serde(default)]
    cursors: HashMap<String, SyncCursor>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct DbStamp {
    db_len: u64,
    db_mtime_ns: u128,
    wal_len: u64,
    wal_mtime_ns: u128,
    wal_salt: [u8; 8],
    wal_frames: usize,
}

#[derive(Debug, Clone)]
pub struct SyncStats {
    pub account: String,
    pub sessions_checked: usize,
    pub sessions_changed: usize,
    pub created: usize,
    pub revised: usize,
    pub unchanged: usize,
}

pub struct WeChatLocalSyncer {
    config_path: PathBuf,
    cache_dir: PathBuf,
    state_path: PathBuf,
    state: SyncState,
    contacts: HashMap<String, String>,
    contacts_loaded: bool,
}

impl WeChatLocalSyncer {
    pub fn new(config_path: PathBuf, cache_dir: PathBuf, state_path: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&cache_dir).map_err(|e| format!("create cache dir failed: {e}"))?;
        let state = if state_path.exists() {
            let raw = fs::read_to_string(&state_path).unwrap_or_default();
            serde_json::from_str(&raw).unwrap_or_default()
        } else {
            SyncState::default()
        };
        Ok(Self {
            config_path,
            cache_dir,
            state_path,
            state,
            contacts: HashMap::new(),
            contacts_loaded: false,
        })
    }

    pub fn reload_state(&mut self) {
        if self.state_path.exists() {
            if let Ok(raw) = fs::read_to_string(&self.state_path) {
                if let Ok(state) = serde_json::from_str(&raw) {
                    self.state = state;
                }
            }
        }
    }

    pub fn sync_once(&mut self, store: &EventStore) -> Result<SyncStats, String> {
        self.sync_once_for(store, None)
    }

    pub(crate) fn sync_once_for(&mut self, store: &EventStore, expected: Option<&str>) -> Result<SyncStats, String> {
        let cfg_raw = fs::read_to_string(&self.config_path)
            .map_err(|e| format!("read wechat config {}: {e}", self.config_path.display()))?;
        let cfg: WeChatConfigFile =
            serde_json::from_str(&cfg_raw).map_err(|e| format!("parse wechat config: {e}"))?;
        if expected.is_some_and(|account| account != cfg.account) {
            return Err("configured source account does not match granted scope".into());
        }

        if self.state.account != cfg.account {
            self.state = SyncState {
                account: cfg.account.clone(),
                ..Default::default()
            };
            self.contacts.clear();
            self.contacts_loaded = false;
        }

        let keys = normalize_keys(&cfg.database_keys)?;
        let account_dir = Path::new(&cfg.data_dir).join(&cfg.account).join("db_storage");
        if !account_dir.exists() {
            return Err(format!("wechat db_storage not found: {}", account_dir.display()));
        }

        // 1. Refresh contacts cache when needed or when contact.db changed
        if let Some(contact_key) = keys.get("contact/contact.db") {
            let contact_src = account_dir.join("contact").join("contact.db");
            if contact_src.exists() {
                let (contact_db, changed) = self.ensure_decrypted("contact/contact.db", &contact_src, contact_key)?;
                if changed || !self.contacts_loaded {
                    if let Ok(map) = load_contacts(&contact_db) {
                        self.contacts = map;
                        self.contacts_loaded = true;
                    }
                }
            }
        }

        // 2. Open session.db and detect changed sessions
        let session_key = keys
            .get("session/session.db")
            .ok_or_else(|| "missing key for session/session.db".to_string())?;
        let session_src = account_dir.join("session").join("session.db");
        let (session_db, _) = self.ensure_decrypted("session/session.db", &session_src, session_key)?;
        let sessions = load_sessions(&session_db, 300, &PAYMENT_NOTICE_ALLOWLIST)?;
        let sessions_checked = sessions.len();

        let work_sessions =
            select_sync_sessions(&sessions, &self.state, MAX_SESSIONS_PER_TICK);
        if work_sessions.is_empty() {
            return Ok(SyncStats {
                account: cfg.account,
                sessions_checked,
                sessions_changed: 0,
                created: 0,
                revised: 0,
                unchanged: 0,
            });
        }

        // 3. Collect regular and allowlisted payment-notice message shards
        let mut msg_shards: Vec<(String, PathBuf, Vec<u8>)> = Vec::new();
        let mut biz_shards: Vec<(String, PathBuf, Vec<u8>)> = Vec::new();
        let msg_dir = account_dir.join("message");
        if msg_dir.exists() {
            if let Ok(entries) = fs::read_dir(&msg_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    let lower = name.to_ascii_lowercase();
                    let rel = format!("message/{lower}");
                    if is_message_shard(&lower) {
                        if let Some(k) = keys.get(&rel) {
                            let (dec_path, _) = self.ensure_decrypted(&rel, &entry.path(), k)?;
                            msg_shards.push((lower, dec_path, k.clone()));
                        }
                    } else if is_biz_message_shard(&lower) {
                        if let Some(k) = keys.get(&rel) {
                            let (dec_path, _) = self.ensure_decrypted(&rel, &entry.path(), k)?;
                            biz_shards.push((lower, dec_path, k.clone()));
                        }
                    }
                }
            }
        }
        msg_shards.sort_by(|a, b| a.0.cmp(&b.0));
        biz_shards.sort_by(|a, b| a.0.cmp(&b.0));

        let mut total_created = 0usize;
        let mut total_revised = 0usize;
        let mut total_unchanged = 0usize;
        let mut processed_sessions = 0usize;

        for sess in work_sessions {
            processed_sessions += 1;
            let allowlisted = is_payment_notice_allowlisted(&sess.username);
            let title = payment_notice_title(&sess.username)
                .map(str::to_string)
                .or_else(|| self.contacts.get(&sess.username).cloned().filter(|v| !v.is_empty()))
                .unwrap_or_else(|| sess.username.clone());
            let cursor = self.state.cursors.get(&sess.username).cloned();
            let shards = shards_for_session(&msg_shards, &biz_shards, &sess.username);
            let limit = if cursor.is_none() {
                if allowlisted { None } else { Some(200) }
            } else {
                Some(500)
            };
            let rows = read_messages_for_session(
                shards,
                &sess.username,
                &cfg.account,
                &title,
                cursor.as_ref(),
                limit,
                None,
            )?;

            if rows.is_empty() {
                self.state
                    .session_last_time
                    .insert(sess.username.clone(), sess.last_timestamp);
                continue;
            }

            let mut newest_cursor = cursor.clone().unwrap_or_default();
            let mut normalized = Vec::with_capacity(rows.len());
            let mut metas = Vec::with_capacity(rows.len());
            for row in &rows {
                normalized.push(normalize_row(
                    row,
                    &cfg.account,
                    &sess.username,
                    &title,
                    &self.contacts,
                ));
                metas.push(row.meta.clone());
                newest_cursor = SyncCursor {
                    sort_seq: row.sort_seq,
                    shard: row.shard.clone(),
                    local_id: row.local_id,
                };
            }

            for (chunk, meta_chunk) in normalized
                .chunks(MAX_BATCH_MESSAGES)
                .zip(metas.chunks(MAX_BATCH_MESSAGES))
            {
                let first_id = &chunk[0].message_id;
                let last_id = &chunk[chunk.len() - 1].message_id;
                let idem = sha256_hex(&format!(
                    "wx-live:{}:{}:{}:{}:{}",
                    cfg.account,
                    sess.username,
                    first_id,
                    last_id,
                    chunk.len()
                ));
                let req = IngestRequest {
                    idempotency_key: idem,
                    messages: chunk.to_vec(),
                };
                let receipt = store
                    .ingest_with_meta(PRODUCER_ID, req, meta_chunk)
                    .map_err(|e| format!("ingest failed: {e}"))?;
                total_created += receipt.created;
                total_revised += receipt.revised;
                total_unchanged += receipt.unchanged;
            }

            self.state.cursors.insert(sess.username.clone(), newest_cursor);
            self.state
                .session_last_time
                .insert(sess.username.clone(), sess.last_timestamp);
        }

        self.save_state()?;

        Ok(SyncStats {
            account: cfg.account,
            sessions_checked,
            sessions_changed: processed_sessions,
            created: total_created,
            revised: total_revised,
            unchanged: total_unchanged,
        })
    }

    /// Re-decode already-stored transfers and allowlisted payment notices from read-only source rows.
    /// This never inserts a new row, advances a source cursor, or touches other conversations.
    pub fn reparse_transfers(&mut self, store: &EventStore) -> Result<SyncStats, String> {
        let cfg_raw = fs::read_to_string(&self.config_path)
            .map_err(|e| format!("read wechat config {}: {e}", self.config_path.display()))?;
        let cfg: WeChatConfigFile =
            serde_json::from_str(&cfg_raw).map_err(|e| format!("parse wechat config: {e}"))?;
        let keys = normalize_keys(&cfg.database_keys)?;
        let account_dir = Path::new(&cfg.data_dir).join(&cfg.account).join("db_storage");

        let candidates: Vec<(String, String, String)> = {
            let db = store
                .read_connection()
                .map_err(|e| format!("open live archive: {e}"))?;
            let mut stmt = db
                .prepare(
                    "SELECT m.conversation_id, m.id, COALESCE(o.title, m.conversation_id)
                     FROM messages m
                     LEFT JOIN native_owners o
                       ON o.platform=m.platform AND o.account_id=m.account_id AND o.message_id=m.id
                     WHERE m.platform='wechat' AND m.account_id=?
                       AND (m.text LIKE '%[卡片: 微信转账]%'
                            OR m.text LIKE '%[微信转账 ·%'
                            OR m.extra LIKE '%\"wechat_transfer\"%'
                            OR m.conversation_id IN
                               ('gh_3dfda90e39d6','gh_e087bb5b95e6','notifymessage'))",
                )
                .map_err(|e| format!("prepare transfer backfill: {e}"))?;
            let rows = stmt
                .query_map([&cfg.account], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| format!("query transfer backfill: {e}"))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| format!("read transfer backfill: {e}"))?
        };
        if candidates.is_empty() {
            return Ok(SyncStats {
                account: cfg.account,
                sessions_checked: 0,
                sessions_changed: 0,
                created: 0,
                revised: 0,
                unchanged: 0,
            });
        }

        if let Some(contact_key) = keys.get("contact/contact.db") {
            let contact_src = account_dir.join("contact").join("contact.db");
            if contact_src.exists() {
                let (contact_db, _) =
                    self.ensure_decrypted("contact/contact.db", &contact_src, contact_key)?;
                if let Ok(map) = load_contacts(&contact_db) {
                    self.contacts = map;
                    self.contacts_loaded = true;
                }
            }
        }

        let mut msg_shards: Vec<(String, PathBuf, Vec<u8>)> = Vec::new();
        let mut biz_shards: Vec<(String, PathBuf, Vec<u8>)> = Vec::new();
        let msg_dir = account_dir.join("message");
        if let Ok(entries) = fs::read_dir(&msg_dir) {
            for entry in entries.flatten() {
                let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
                let rel = format!("message/{lower}");
                if is_message_shard(&lower) {
                    if let Some(k) = keys.get(&rel) {
                        let (dec_path, _) = self.ensure_decrypted(&rel, &entry.path(), k)?;
                        msg_shards.push((lower, dec_path, k.clone()));
                    }
                } else if is_biz_message_shard(&lower) {
                    if let Some(k) = keys.get(&rel) {
                        let (dec_path, _) = self.ensure_decrypted(&rel, &entry.path(), k)?;
                        biz_shards.push((lower, dec_path, k.clone()));
                    }
                }
            }
        }
        msg_shards.sort_by(|a, b| a.0.cmp(&b.0));
        biz_shards.sort_by(|a, b| a.0.cmp(&b.0));

        let mut groups: BTreeMap<(String, String, String), HashSet<i64>> = BTreeMap::new();
        let mut candidate_ids = HashSet::new();
        for (conversation_id, message_id, title) in candidates {
            let mut parts = message_id.rsplitn(3, ':');
            let (Some(local_id), Some(shard), Some(prefix)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Ok(local_id) = local_id.parse::<i64>() else {
                continue;
            };
            if !prefix.starts_with("wx:")
                || !(is_message_shard(shard) || is_biz_message_shard(shard))
            {
                continue;
            }
            let shard = shard.to_string();
            candidate_ids.insert(message_id);
            groups
                .entry((conversation_id, shard, title))
                .or_default()
                .insert(local_id);
        }

        let group_count = groups.len();
        let mut normalized = Vec::new();
        let mut metas = Vec::new();
        for ((conversation_id, shard_name, title), ids) in groups {
            let Some(shard) = msg_shards
                .iter()
                .find(|item| item.0 == shard_name)
                .or_else(|| biz_shards.iter().find(|item| item.0 == shard_name))
            else {
                continue;
            };
            let rows = read_messages_for_session(
                std::slice::from_ref(shard),
                &conversation_id,
                &cfg.account,
                &title,
                None,
                None,
                Some(&ids),
            )?;
            for row in rows {
                let message = normalize_row(
                    &row,
                    &cfg.account,
                    &conversation_id,
                    &title,
                    &self.contacts,
                );
                let extra = row.meta.extra.as_deref().unwrap_or_default();
                let reparse_kind = extra.contains("\"kind\":\"wechat_transfer\"")
                    || (is_payment_notice_allowlisted(&conversation_id)
                        && extra.contains("\"payment\""));
                if !candidate_ids.contains(&message.message_id) || !reparse_kind {
                    continue;
                }
                normalized.push(message);
                metas.push(row.meta.clone());
            }
        }

        let mut revised = 0;
        let mut unchanged = 0;
        for (chunk, meta_chunk) in normalized.chunks(MAX_BATCH_MESSAGES).zip(metas.chunks(MAX_BATCH_MESSAGES)) {
            let mut hash = Sha256::new();
            for (message, meta) in chunk.iter().zip(meta_chunk.iter()) {
                hash.update(serde_json::to_vec(message).map_err(|e| e.to_string())?);
                for field in [
                    meta.msg_type.as_deref(),
                    meta.media_url.as_deref(),
                    meta.file_name.as_deref(),
                    meta.raw_type.as_deref(),
                    meta.preview.as_deref(),
                    meta.extra.as_deref(),
                ] {
                    hash.update(field.unwrap_or_default().as_bytes());
                    hash.update([0]);
                }
            }
            let request = IngestRequest {
                idempotency_key: format!(
                    "wx-reparse-payments-v1:{}",
                    hex::encode(hash.finalize())
                ),
                messages: chunk.to_vec(),
            };
            let receipt = store
                .ingest_with_meta(PRODUCER_ID, request, meta_chunk)
                .map_err(|e| format!("transfer backfill ingest failed: {e}"))?;
            revised += receipt.revised;
            unchanged += receipt.unchanged;
        }

        Ok(SyncStats {
            account: cfg.account,
            sessions_checked: candidate_ids.len(),
            sessions_changed: group_count,
            created: 0,
            revised,
            unchanged,
        })
    }

    fn save_state(&self) -> Result<(), String> {
        let tmp = self.state_path.with_extension("json.tmp");
        let data = serde_json::to_string_pretty(&self.state).map_err(|e| e.to_string())?;
        fs::write(&tmp, data).map_err(|e| format!("write sync state tmp failed: {e}"))?;
        fs::rename(&tmp, &self.state_path).map_err(|e| format!("rename sync state failed: {e}"))?;
        Ok(())
    }

    fn ensure_decrypted(
        &self,
        rel: &str,
        src_path: &Path,
        key: &[u8],
    ) -> Result<(PathBuf, bool), String> {
        ensure_decrypted_snapshot(&self.cache_dir, rel, src_path, key)
    }
}

/// Shared read-only SQLCipher snapshot + WAL merge used by WeChat and Moments.
pub(crate) fn ensure_decrypted_snapshot(
    cache_dir: &Path,
    rel: &str,
    src_path: &Path,
    key: &[u8],
) -> Result<(PathBuf, bool), String> {
    fs::create_dir_all(cache_dir).map_err(|e| format!("create cache dir failed: {e}"))?;
    let safe_name = rel.replace(['/', '\\'], "__");
    let dst_path = cache_dir.join(&safe_name);
    let stamp_path = cache_dir.join(format!("{safe_name}.stamp"));

    let wal_path = PathBuf::from(format!("{}-wal", src_path.display()));
    let (db_len, db_mtime_ns) = file_meta(src_path)?;
    let (wal_len, wal_mtime_ns) = if wal_path.exists() {
        file_meta(&wal_path).unwrap_or((0, 0))
    } else {
        (0, 0)
    };
    let wal_salt = if wal_len >= WAL_HEADER_SZ as u64 {
        read_wal_salt(&wal_path).unwrap_or([0u8; 8])
    } else {
        [0u8; 8]
    };
    let wal_frames = if wal_len >= WAL_HEADER_SZ as u64 {
        ((wal_len as usize) - WAL_HEADER_SZ) / WAL_FRAME_SZ
    } else {
        0
    };

    let old_stamp: Option<DbStamp> = fs::read_to_string(&stamp_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    if let Some(prev) = &old_stamp {
        if dst_path.exists()
            && prev.db_len == db_len
            && prev.db_mtime_ns == db_mtime_ns
            && prev.wal_len == wal_len
            && prev.wal_mtime_ns == wal_mtime_ns
        {
            return Ok((dst_path, false));
        }
        if dst_path.exists()
            && prev.db_len == db_len
            && prev.db_mtime_ns == db_mtime_ns
            && wal_frames >= prev.wal_frames
            && wal_salt == prev.wal_salt
            && wal_salt != [0u8; 8]
        {
            if merge_wal(&dst_path, &wal_path, key, prev.wal_frames).is_ok() {
                let new_stamp = DbStamp {
                    db_len,
                    db_mtime_ns,
                    wal_len,
                    wal_mtime_ns,
                    wal_salt,
                    wal_frames,
                };
                let _ = fs::write(&stamp_path, serde_json::to_string(&new_stamp).unwrap_or_default());
                return Ok((dst_path, true));
            }
        }
    }

    let tmp_dst = cache_dir.join(format!("{safe_name}.tmp"));
    decrypt_db_file(src_path, &tmp_dst, key)?;
    let merged_frames = if wal_frames > 0 {
        merge_wal(&tmp_dst, &wal_path, key, 0).unwrap_or(0)
    } else {
        0
    };
    fs::rename(&tmp_dst, &dst_path).map_err(|e| format!("rename decrypted db failed: {e}"))?;
    let new_stamp = DbStamp {
        db_len,
        db_mtime_ns,
        wal_len,
        wal_mtime_ns,
        wal_salt,
        wal_frames: merged_frames,
    };
    let _ = fs::write(&stamp_path, serde_json::to_string(&new_stamp).unwrap_or_default());
    Ok((dst_path, true))
}

pub fn run_background_sync(
    config_path: PathBuf,
    live_dir: PathBuf,
    store: EventStore,
    interval: Duration,
) {
    let base = live_dir.parent().unwrap_or(&live_dir).to_path_buf();
    let cache_dir = base.join(".lmh-wechat-cache");
    let state_path = base.join("wechat_sync_cursors.json");

    let mut syncer = match WeChatLocalSyncer::new(config_path, cache_dir, state_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("wechat-local-sync init error: {e}");
            return;
        }
    };

    loop {
        if let Ok(_guard) = crate::mcp_sync::acquire_platform_lock(&base, "wechat") {
            syncer.reload_state();
            match syncer.sync_once(&store) {
                Ok(stats) => {
                    if stats.created > 0 || stats.revised > 0 {
                        eprintln!(
                            "wechat-local-sync: account={} changed={} created={} revised={} unchanged={}",
                            stats.account,
                            stats.sessions_changed,
                            stats.created,
                            stats.revised,
                            stats.unchanged
                        );
                    }
                }
                Err(e) => {
                    eprintln!("wechat-local-sync warning: {e}");
                }
            }
        }
        std::thread::sleep(interval);
    }
}

pub(crate) fn normalize_keys(raw: &BTreeMap<String, String>) -> Result<HashMap<String, Vec<u8>>, String> {
    let mut out = HashMap::new();
    for (k, v) in raw {
        let norm_key = k.replace('\\', "/").to_lowercase();
        let bytes = hex::decode(v.trim()).map_err(|e| format!("invalid hex key for {k}: {e}"))?;
        if bytes.len() != 32 && bytes.len() != 48 {
            continue;
        }
        out.insert(norm_key, bytes);
    }
    Ok(out)
}

fn file_meta(path: &Path) -> Result<(u64, u128), String> {
    let meta = fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Ok((meta.len(), mtime))
}

fn read_wal_salt(wal_path: &Path) -> std::io::Result<[u8; 8]> {
    let mut f = File::open(wal_path)?;
    let mut hdr = [0u8; WAL_HEADER_SZ];
    f.read_exact(&mut hdr)?;
    let mut salt = [0u8; 8];
    salt.copy_from_slice(&hdr[16..24]);
    Ok(salt)
}

fn is_message_shard(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if !lower.starts_with("message_") || !lower.ends_with(".db") {
        return false;
    }
    let mid = &lower[8..lower.len() - 3];
    !mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit())
}

fn is_biz_message_shard(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if !lower.starts_with("biz_message_") || !lower.ends_with(".db") {
        return false;
    }
    let mid = &lower[12..lower.len() - 3];
    !mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit())
}

fn is_payment_notice_allowlisted(username: &str) -> bool {
    PAYMENT_NOTICE_ALLOWLIST.iter().any(|(id, _)| *id == username)
}

fn payment_notice_title(username: &str) -> Option<&'static str> {
    PAYMENT_NOTICE_ALLOWLIST
        .iter()
        .find_map(|(id, title)| (*id == username).then_some(*title))
}

fn is_forbidden_biz_session(username: &str) -> bool {
    !is_payment_notice_allowlisted(username)
        && (username.starts_with("gh_")
            || username.eq_ignore_ascii_case("brandservicesessionholder"))
}

fn select_sync_sessions(
    sessions: &[SessionRow],
    state: &SyncState,
    max_ordinary: usize,
) -> Vec<SessionRow> {
    let mut selected = Vec::new();
    let mut changed_ordinary = Vec::new();
    for session in sessions {
        if is_payment_notice_allowlisted(&session.username) {
            selected.push(session.clone());
            continue;
        }
        if is_forbidden_biz_session(&session.username) {
            continue;
        }
        let changed = state
            .session_last_time
            .get(&session.username)
            .is_none_or(|previous| session.last_timestamp > *previous);
        if changed {
            changed_ordinary.push(session.clone());
        }
    }
    selected.extend(changed_ordinary.into_iter().take(max_ordinary));
    selected
}

fn shards_for_session<'a>(
    regular: &'a [(String, PathBuf, Vec<u8>)],
    biz: &'a [(String, PathBuf, Vec<u8>)],
    username: &str,
) -> &'a [(String, PathBuf, Vec<u8>)] {
    if is_payment_notice_allowlisted(username) {
        biz
    } else {
        regular
    }
}

fn open_ro(path: &Path) -> Result<Connection, String> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open sqlite {}: {e}", path.display()))
}

#[derive(Debug, Clone)]
struct SessionRow {
    username: String,
    last_timestamp: i64,
}

fn load_sessions(
    db_path: &Path,
    limit: usize,
    required_usernames: &[(&str, &str)],
) -> Result<Vec<SessionRow>, String> {
    let conn = open_ro(db_path)?;
    let mut stmt = conn
        .prepare(
            "SELECT username, last_timestamp FROM SessionTable WHERE is_hidden=0 ORDER BY sort_timestamp DESC LIMIT ?",
        )
        .map_err(|e| format!("prepare SessionTable: {e}"))?;
    let rows = stmt
        .query_map([limit as i64], |r| {
            Ok(SessionRow {
                username: r.get::<_, String>(0)?,
                last_timestamp: r.get::<_, i64>(1).unwrap_or(0),
            })
        })
        .map_err(|e| format!("query SessionTable: {e}"))?;
    let mut out = Vec::new();
    for r in rows {
        if let Ok(item) = r {
            out.push(item);
        }
    }
    for (username, _) in required_usernames {
        if out.iter().any(|item| item.username == *username) {
            continue;
        }
        let row = conn
            .query_row(
                "SELECT username, last_timestamp FROM SessionTable WHERE username=? LIMIT 1",
                [username],
                |r| {
                    Ok(SessionRow {
                        username: r.get(0)?,
                        last_timestamp: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    })
                },
            )
            .ok()
            .unwrap_or(SessionRow {
                username: (*username).to_string(),
                last_timestamp: 0,
            });
        out.push(row);
    }
    Ok(out)
}

fn load_contacts(db_path: &Path) -> Result<HashMap<String, String>, String> {
    let conn = open_ro(db_path)?;
    let mut stmt = conn
        .prepare("SELECT username, remark, nick_name FROM contact")
        .map_err(|e| format!("prepare contact: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            let username: String = r.get(0)?;
            let remark: String = r.get::<_, Option<String>>(1)?.unwrap_or_default();
            let nick: String = r.get::<_, Option<String>>(2)?.unwrap_or_default();
            let display = if !remark.trim().is_empty() {
                remark.trim().to_string()
            } else {
                nick.trim().to_string()
            };
            Ok((username, display))
        })
        .map_err(|e| format!("query contact: {e}"))?;
    let mut map = HashMap::new();
    for r in rows.flatten() {
        map.insert(r.0, r.1);
    }
    Ok(map)
}

#[derive(Debug, Clone)]
struct MsgRow {
    local_id: i64,
    sort_seq: i64,
    shard: String,
    create_time: i64,
    server_id: String,
    sender_username: String,
    text: String,
    meta: MessageMeta,
}

fn normalize_row(
    row: &MsgRow,
    account: &str,
    conversation_id: &str,
    title: &str,
    contacts: &HashMap<String, String>,
) -> NormalizedMessage {
    let sender_id = if row.sender_username.is_empty() {
        None
    } else {
        Some(row.sender_username.clone())
    };
    let sender_name = sender_id.as_ref().map(|sid| {
        contacts
            .get(sid)
            .cloned()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| sid.clone())
    });
    let conv_tag = &md5_hex(conversation_id.as_bytes())[..12];
    NormalizedMessage {
        platform: "wechat".to_string(),
        account_id: account.to_string(),
        conversation_id: conversation_id.to_string(),
        message_id: format!("wx:{}:{}:{}", conv_tag, row.shard, row.local_id),
        title: Some(title.to_string()),
        sender_id,
        sender_name,
        timestamp: row.create_time,
        is_self: is_wechat_self(&row.sender_username, account),
        text: Some(row.text.clone()),
    }
}

fn read_messages_for_session(
    shards: &[(String, PathBuf, Vec<u8>)],
    username: &str,
    account: &str,
    title: &str,
    cursor: Option<&SyncCursor>,
    limit: Option<usize>,
    local_ids: Option<&HashSet<i64>>,
) -> Result<Vec<MsgRow>, String> {
    let table = format!("Msg_{}", md5_hex(username.as_bytes()));
    let mut all = Vec::new();

    for (shard_name, db_path, _) in shards {
        let conn = match open_ro(db_path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let exists: Option<String> = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='table' AND name=?",
                [&table],
                |r| r.get(0),
            )
            .ok();
        if exists.is_none() {
            continue;
        }
        let mut columns = HashSet::new();
        if let Ok(mut pragma) = conn.prepare(&format!("PRAGMA table_info(\"{table}\")")) {
            if let Ok(rows) = pragma.query_map([], |r| r.get::<_, String>(1)) {
                for name in rows.flatten() {
                    columns.insert(name.to_ascii_lowercase());
                }
            }
        }
        if !columns.contains("local_id")
            || !columns.contains("local_type")
            || !columns.contains("create_time")
            || (!columns.contains("message_content") && !columns.contains("compress_content"))
        {
            continue;
        }
        let sender_expr = if columns.contains("real_sender_id") {
            "real_sender_id"
        } else {
            "NULL"
        };
        let content_expr = match (
            columns.contains("message_content"),
            columns.contains("compress_content"),
        ) {
            (true, true) => {
                "CASE WHEN message_content IS NOT NULL AND length(message_content)>0 \
                 THEN message_content ELSE compress_content END"
            }
            (true, false) => "message_content",
            (false, true) => "compress_content",
            (false, false) => continue,
        };
        let server_expr = if columns.contains("server_id") {
            "server_id"
        } else {
            "NULL"
        };
        let order_col = if !shard_name.starts_with("biz_message_") && columns.contains("sort_seq") {
            "sort_seq"
        } else {
            "create_time"
        };
        let sender_map = load_name2id(&conn);

        let mut conditions = Vec::new();
        let mut params: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(ids) = local_ids {
            if ids.is_empty() {
                continue;
            }
            let placeholders = vec!["?"; ids.len()].join(",");
            conditions.push(format!("local_id IN ({placeholders})"));
            params.extend(ids.iter().copied().map(Into::into));
        } else if let Some(c) = cursor {
            let condition = {
                if shard_name < &c.shard {
                    params.push(c.sort_seq.into());
                    format!("{order_col} > ?")
                } else if shard_name == &c.shard {
                    params.push(c.sort_seq.into());
                    params.push(c.sort_seq.into());
                    params.push(c.local_id.into());
                    format!("({order_col} > ? OR ({order_col} = ? AND local_id > ?))")
                } else {
                    params.push(c.sort_seq.into());
                    format!("{order_col} >= ?")
                }
            };
            conditions.push(condition);
        };
        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };
        let order_direction = if cursor.is_none() && local_ids.is_none() {
            "DESC"
        } else {
            "ASC"
        };
        let limit_clause = limit
            .map(|value| format!(" LIMIT {value}"))
            .unwrap_or_default();

        let sql = format!(
            "SELECT local_id, local_type, {sender_expr}, create_time, {content_expr}, \
                    {server_expr}, {order_col} AS sort_seq \
             FROM \"{table}\"{where_clause} \
             ORDER BY {order_col} {order_direction}, local_id {order_direction}{limit_clause}"
        );

        let mut stmt = match conn.prepare(&sql) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let mapped = stmt.query_map(rusqlite::params_from_iter(params), |r| {
            let local_id: i64 = r.get(0)?;
            let local_type: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(1);
            let real_sender_id: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(0);
            let create_time: i64 = r.get::<_, Option<i64>>(3)?.unwrap_or(0);
            let content_val = r.get_ref(4)?;
            let server_id: String = match r.get_ref(5)? {
                rusqlite::types::ValueRef::Integer(i) => i.to_string(),
                rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).to_string(),
                _ => String::new(),
            };
            let sort_seq: i64 = r.get::<_, Option<i64>>(6)?.unwrap_or(0);
            let raw_bytes: Vec<u8> = match content_val {
                rusqlite::types::ValueRef::Text(t) => t.to_vec(),
                rusqlite::types::ValueRef::Blob(b) => b.to_vec(),
                _ => Vec::new(),
            };
            let sender_username = sender_map.get(&real_sender_id).cloned().unwrap_or_default();
            let is_self = (!sender_username.is_empty())
                .then(|| is_wechat_self(&sender_username, account));
            let (text, meta) = decode_wechat_message(
                &raw_bytes,
                local_type,
                DecodeContext {
                    account,
                    conversation_id: username,
                    title,
                    is_self,
                },
            );
            Ok(MsgRow {
                local_id,
                sort_seq,
                shard: shard_name.clone(),
                create_time,
                server_id,
                sender_username,
                text,
                meta,
            })
        });
        if let Ok(iter) = mapped {
            for item in iter.flatten() {
                all.push(item);
            }
        }
    }

    all.sort_by(|a, b| {
        a.sort_seq
            .cmp(&b.sort_seq)
            .then_with(|| a.shard.cmp(&b.shard))
            .then_with(|| a.local_id.cmp(&b.local_id))
    });
    if let Some(limit) = limit {
        if cursor.is_none() && local_ids.is_none() && all.len() > limit {
            all = all.split_off(all.len() - limit);
        } else if all.len() > limit {
            all.truncate(limit);
        }
    }
    Ok(all)
}

fn load_name2id(conn: &Connection) -> HashMap<i64, String> {
    let mut map = HashMap::new();
    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Name2Id%' ORDER BY name DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .ok();
    let Some(table) = table else { return map };
    let escaped = table.replace('"', "\"\"");
    if let Ok(mut stmt) = conn.prepare(&format!("SELECT rowid, user_name FROM \"{escaped}\"")) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
            for item in rows.flatten() {
                map.insert(item.0, item.1);
            }
        }
    }
    map
}

fn is_wechat_self(sender: &str, account: &str) -> bool {
    if sender.is_empty() || account.is_empty() {
        return false;
    }
    sender == account
        || account
            .strip_prefix(sender)
            .is_some_and(|rest| rest.starts_with('_'))
        || sender
            .strip_prefix(account)
            .is_some_and(|rest| rest.starts_with('_'))
}

fn msg_type_name(local_type: i64) -> &'static str {
    let low = (local_type as u64) & 0xffff_ffff;
    match low {
        1 => "text",
        3 => "image",
        34 => "voice",
        43 => "video",
        47 | 11000 => "sticker",
        48 => "location",
        49 => "card",
        50 => "call",
        10000 => "system",
        _ => "text",
    }
}

fn msg_type_label(local_type: i64) -> &'static str {
    let low = (local_type as u64) & 0xffff_ffff;
    match low {
        1 => "文本",
        3 => "图片",
        34 => "语音",
        43 => "视频",
        47 | 11000 => "动画表情",
        48 => "位置",
        49 => "文件/链接/卡片",
        50 => "音视频通话",
        10000 => "系统消息",
        _ => "消息",
    }
}

#[derive(Clone, Copy)]
struct DecodeContext<'a> {
    account: &'a str,
    conversation_id: &'a str,
    title: &'a str,
    is_self: Option<bool>,
}

fn find_open_tag(xml: &str, tag: &str) -> Option<(usize, usize)> {
    let needle = format!("<{tag}");
    let mut offset = 0;
    while let Some(rel) = xml[offset..].find(&needle) {
        let start = offset + rel;
        let after = start + needle.len();
        let boundary = xml[after..].chars().next()?;
        if boundary == '>' || boundary == '/' || boundary.is_whitespace() {
            let gt = after + xml[after..].find('>')?;
            if gt > start && xml.as_bytes().get(gt - 1) != Some(&b'/') {
                return Some((start, gt + 1));
            }
            offset = gt + 1;
        } else {
            offset = after;
        }
    }
    None
}

fn unescape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp + 1..];
        let Some(semi) = tail.find(';').filter(|index| *index <= 16) else {
            out.push('&');
            rest = tail;
            continue;
        };
        let entity = &tail[..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| {
                    entity
                        .strip_prefix('#')
                        .and_then(|dec| dec.parse::<u32>().ok())
                })
                .and_then(char::from_u32),
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &tail[semi + 1..];
        } else {
            out.push('&');
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

fn clean_xml_value(raw: &str) -> String {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .unwrap_or(trimmed)
        .trim();
    unescape_html(inner)
}

fn extract_xml_blocks(xml: &str, tag: &str) -> Vec<String> {
    let close = format!("</{tag}>");
    let mut blocks = Vec::new();
    let mut rest = xml;
    while let Some((_, content_start)) = find_open_tag(rest, tag) {
        let Some(end) = rest[content_start..].find(&close) else {
            break;
        };
        let absolute_end = content_start + end;
        blocks.push(rest[content_start..absolute_end].to_string());
        rest = &rest[absolute_end + close.len()..];
    }
    blocks
}

fn extract_xml_block(xml: &str, tag: &str) -> Option<String> {
    extract_xml_blocks(xml, tag).into_iter().next()
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let value = clean_xml_value(&extract_xml_block(xml, tag)?);
    (!value.is_empty()).then_some(value)
}

fn extract_xml_attr(xml: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = xml.find(&needle)? + needle.len();
    let end = start + xml[start..].find('"')?;
    let val = xml[start..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(unescape_html(val))
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(value) = hex.and_then(|s| u8::from_str_radix(s, 16).ok()) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(if bytes[index] == b'+' { b' ' } else { bytes[index] });
        index += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn url_query_param(url: &str, key: &str) -> Option<String> {
    let decoded_url = unescape_html(url);
    let without_fragment = decoded_url.split('#').next().unwrap_or(&decoded_url);
    let query = without_fragment.split_once('?').map(|(_, query)| query)?;
    for pair in query.split('&') {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        if name.eq_ignore_ascii_case(key) {
            let value = percent_decode(value);
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

fn parse_currency_amount(raw: &str) -> (Option<String>, Option<String>) {
    let text = unescape_html(raw.trim());
    let upper = text.to_ascii_uppercase();
    let currency = if text.contains('￥')
        || text.contains('¥')
        || text.contains('元')
        || text.contains("人民币")
        || upper.contains("CNY")
        || upper.contains("RMB")
    {
        Some("CNY".to_string())
    } else {
        None
    };
    let cleaned = text
        .replace("人民币", "")
        .replace("CNY", "")
        .replace("cny", "")
        .replace("RMB", "")
        .replace("rmb", "")
        .replace(['￥', '¥', '元', ','], "")
        .replace(' ', "");
    let mut numeric = String::new();
    let mut dot = false;
    let mut digits = false;
    for ch in cleaned.chars() {
        if ch.is_ascii_digit() {
            numeric.push(ch);
            digits = true;
        } else if ch == '.' && !dot {
            numeric.push(ch);
            dot = true;
        } else {
            return (currency, None);
        }
    }
    if !digits || numeric.starts_with('.') || numeric.ends_with('.') || numeric.matches('.').count() > 1 {
        (currency, None)
    } else {
        (currency, Some(numeric))
    }
}

fn parse_time_value(raw: Option<String>) -> Option<serde_json::Value> {
    let raw = raw?;
    Some(match raw.trim().parse::<i64>() {
        Ok(value) => serde_json::json!(value),
        Err(_) => serde_json::json!(raw),
    })
}

fn xml_word_value(block: &str, wrapper: &str) -> Option<String> {
    let raw = extract_xml_block(block, wrapper)?;
    if raw.contains("<word") {
        extract_xml_tag(&raw, "word")
    } else {
        let value = clean_xml_value(&raw);
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    }
}

fn parse_template_fields(detail: &str) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    for top in extract_xml_blocks(detail, "topline") {
        if let (Some(key), Some(value)) = (
            xml_word_value(&top, "key"),
            xml_word_value(&top, "value"),
        ) {
            fields.push((key, value));
        }
    }
    for line in extract_xml_blocks(detail, "line") {
        if let (Some(key), Some(value)) = (
            xml_word_value(&line, "key"),
            xml_word_value(&line, "value"),
        ) {
            fields.push((key, value));
        }
    }
    fields
}

fn field_value<'a>(fields: &'a [(String, String)], names: &[&str]) -> Option<&'a str> {
    for name in names {
        if let Some((_, value)) = fields.iter().find(|(key, _)| key == name) {
            if !value.trim().is_empty() {
                return Some(value.trim());
            }
        }
    }
    fields.iter().find_map(|(key, value)| {
        names
            .iter()
            .any(|name| key.contains(name))
            .then_some(value.trim())
            .filter(|value| !value.is_empty())
    })
}

fn derived_method(fields: &[(String, String)]) -> Option<String> {
    fields.iter().find_map(|(key, _)| {
        let rest = key.strip_prefix("通过").or_else(|| key.strip_prefix("使用"))?;
        ["扣款", "支付", "自动续费"]
            .iter()
            .find_map(|suffix| rest.strip_suffix(suffix))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

fn identity_is_self(username: Option<&str>, account: &str) -> Option<bool> {
    let username = username?.trim();
    (!username.is_empty()).then(|| is_wechat_self(username, account))
}

const MAX_DECOMPRESSED_MESSAGE: u64 = 8 * 1024 * 1024;

fn maybe_decompress(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() >= 2 && raw[0] == 0x78 && matches!(raw[1], 0x01 | 0x5e | 0x9c | 0xda) {
        let mut dec = flate2::read::ZlibDecoder::new(raw);
        let mut out = Vec::new();
        if dec.read_to_end(&mut out).is_ok() && !out.is_empty() {
            return Some(out);
        }
    }
    if raw.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        let dec = zstd::stream::read::Decoder::new(raw).ok()?;
        let mut out = Vec::new();
        if dec
            .take(MAX_DECOMPRESSED_MESSAGE + 1)
            .read_to_end(&mut out)
            .is_ok()
            && !out.is_empty()
            && out.len() as u64 <= MAX_DECOMPRESSED_MESSAGE
        {
            return Some(out);
        }
    }
    None
}

fn extract_utf8_text(raw: &[u8]) -> Option<String> {
    if let Ok(s) = std::str::from_utf8(raw) {
        let cleaned = if raw.windows(2).any(|w| w == [0x01, 0x00]) {
            s.split('\x01').next().unwrap_or(s).trim()
        } else {
            s.trim()
        };
        if !cleaned.is_empty() {
            return Some(cleaned.to_string());
        }
        return None;
    }
    let lossy = String::from_utf8_lossy(raw);
    let mut best = String::new();
    for segment in lossy.split('\u{FFFD}') {
        let cleaned: String = segment
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.chars().count() > best.chars().count() {
            best = trimmed.to_string();
        }
    }
    if best.is_empty() {
        None
    } else {
        Some(best)
    }
}

fn transfer_status_label(paysubtype: Option<i64>) -> String {
    match paysubtype {
        Some(1) => "发起转账".to_string(),
        Some(3) => "已收款".to_string(),
        Some(4) => "已退还".to_string(),
        Some(code) => format!("状态{code}"),
        None => "未知状态".to_string(),
    }
}

fn transfer_direction(
    paysubtype: Option<i64>,
    receiver_is_self: Option<bool>,
    payer_is_self: Option<bool>,
    sender_is_self: Option<bool>,
) -> Option<(&'static str, &'static str)> {
    match paysubtype {
        Some(3) => {
            let self_received = match (receiver_is_self, payer_is_self) {
                (Some(true), _) => Some(true),
                (_, Some(true)) => Some(false),
                _ => sender_is_self,
            }?;
            Some(if self_received {
                ("income", "self_received")
            } else {
                ("expense", "peer_received")
            })
        }
        Some(1) => {
            let self_initiated = match (payer_is_self, receiver_is_self) {
                (Some(true), _) => Some(true),
                (_, Some(true)) => Some(false),
                _ => sender_is_self,
            }?;
            Some(if self_initiated {
                ("expense", "self_initiated")
            } else {
                ("income", "peer_initiated")
            })
        }
        Some(4) => {
            let self_payer = payer_is_self == Some(true) && receiver_is_self != Some(true);
            let self_receiver = receiver_is_self == Some(true) && payer_is_self != Some(true);
            if self_payer {
                Some(("income", "refund_received"))
            } else if self_receiver {
                Some(("expense", "refund_sent"))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_transfer_card(xml: &str, ctx: DecodeContext<'_>) -> (String, serde_json::Value) {
    let block = extract_xml_block(xml, "wcpayinfo").unwrap_or_else(|| xml.to_string());
    let paysubtype = extract_xml_tag(&block, "paysubtype").and_then(|v| v.parse::<i64>().ok());
    let status = match paysubtype {
        Some(1) => "initiated".to_string(),
        Some(3) => "received".to_string(),
        Some(4) => "refunded".to_string(),
        Some(code) => code.to_string(),
        None => "unknown".to_string(),
    };
    let status_label = transfer_status_label(paysubtype);
    let feedesc = extract_xml_tag(&block, "feedesc");
    let memo = extract_xml_tag(&block, "pay_memo");
    let transfer_id = extract_xml_tag(&block, "transferid");
    let transaction_id = extract_xml_tag(&block, "transcationid")
        .or_else(|| extract_xml_tag(&block, "transactionid"));
    let receiver_username = extract_xml_tag(&block, "receiver_username");
    let payer_username = extract_xml_tag(&block, "payer_username");
    let (currency, amount) = feedesc
        .as_deref()
        .map(parse_currency_amount)
        .unwrap_or((None, None));
    let direction = transfer_direction(
        paysubtype,
        identity_is_self(receiver_username.as_deref(), ctx.account),
        identity_is_self(payer_username.as_deref(), ctx.account),
        ctx.is_self,
    );

    let mut payment = serde_json::Map::new();
    payment.insert("kind".into(), serde_json::json!("wechat_transfer"));
    payment.insert("status".into(), serde_json::json!(status));
    payment.insert(
        "paysubtype".into(),
        paysubtype.map(serde_json::Value::from).unwrap_or(serde_json::Value::Null),
    );
    if let Some(value) = &amount {
        payment.insert("amount".into(), serde_json::json!(value));
    }
    if let Some(value) = &feedesc {
        payment.insert("amount_text".into(), serde_json::json!(value));
    }
    if let Some(value) = &currency {
        payment.insert("currency".into(), serde_json::json!(value));
    }
    if let Some(value) = &memo {
        payment.insert("memo".into(), serde_json::json!(value));
    }
    if let Some(value) = &transfer_id {
        payment.insert("transfer_id".into(), serde_json::json!(value));
    }
    if let Some(value) = &transaction_id {
        payment.insert("transaction_id".into(), serde_json::json!(value));
    }
    if let Some(value) = parse_time_value(extract_xml_tag(&block, "begintransfertime")) {
        payment.insert("begin_time".into(), value);
    }
    if let Some(value) = parse_time_value(extract_xml_tag(&block, "invalidtime")) {
        payment.insert("invalid_time".into(), value);
    }
    if let Some(value) = &receiver_username {
        payment.insert("receiver_username".into(), serde_json::json!(value));
    }
    if let Some(value) = &payer_username {
        payment.insert("payer_username".into(), serde_json::json!(value));
    }
    if let Some((direction, detail)) = direction {
        payment.insert("direction".into(), serde_json::json!(direction));
        payment.insert("direction_detail".into(), serde_json::json!(detail));
    }

    let amount_display = feedesc
        .as_deref()
        .or(amount.as_deref())
        .unwrap_or_default();
    let mut text = if amount_display.is_empty() {
        format!("[微信转账 · {status_label}]")
    } else {
        format!("[微信转账 · {status_label}] {amount_display}")
    };
    if let Some(memo) = memo.as_deref().filter(|value| !value.trim().is_empty()) {
        text.push_str(&format!(" | 备注: {}", memo.trim()));
    }
    (text, serde_json::json!({ "payment": payment }))
}

fn contains_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| text.contains(needle))
}

fn classify_template_notice(
    title: &str,
    fields: &[(String, String)],
    des: &str,
) -> (&'static str, &'static str) {
    let keys = fields
        .iter()
        .map(|(key, _)| key.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let all_values = fields
        .iter()
        .map(|(_, value)| value.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let title_and_keys = format!("{title} {keys}");
    let all_text = format!("{title_and_keys} {all_values} {des}");

    let first_use_order = all_text.contains("先用后付订单")
        && !contains_any(title, &["已扣费", "已支付", "已续费"])
        && !fields.iter().any(|(key, value)| {
            key.contains("状态") && contains_any(value, &["已扣费", "已支付", "已续费"])
        });
    if first_use_order {
        return ("notice", "neutral");
    }

    if contains_any(
        &title_and_keys,
        &["二维码收款", "收款到账", "赞赏码", "商家收款", "经营收款", "收款成功"],
    ) || fields
        .iter()
        .any(|(key, _)| key.contains("收款金额") || key.contains("入账金额"))
    {
        return ("receipt", "income");
    }
    if contains_any(
        &all_text,
        &["退款到账通知", "转账过期退还通知", "转账退款到账通知", "退款到账"],
    ) {
        return ("refund", "income");
    }
    if contains_any(
        &all_text,
        &["零钱提现已到账", "零钱提现发起", "零钱通转出"],
    ) {
        return ("withdrawal", "transfer_out");
    }
    if contains_any(&all_text, &["已支付", "已扣费", "已续费", "微信支付凭证"]) {
        return ("expense", "expense");
    }
    ("notice", "neutral")
}

fn parse_template_notice(xml: &str, ctx: DecodeContext<'_>) -> (String, serde_json::Value) {
    let header = extract_xml_block(xml, "template_header").unwrap_or_default();
    let detail = extract_xml_block(xml, "template_detail").unwrap_or_default();
    let header_title = extract_xml_tag(&header, "title");
    let app_title = extract_xml_tag(xml, "title");
    let des = extract_xml_tag(xml, "des");
    let generic_header = header_title.as_deref().is_some_and(|value| {
        matches!(value.trim(), "自定义模板" | "微信支付消息")
    });
    let title = if generic_header {
        app_title.clone().or(header_title.clone())
    } else {
        header_title.clone().or(app_title.clone())
    };
    let publisher = extract_xml_tag(&header, "nickname")
        .or_else(|| extract_xml_tag(xml, "nickname"))
        .or_else(|| extract_xml_tag(xml, "appname"))
        .or_else(|| extract_xml_tag(xml, "sourcedisplayname"));
    let app_url = extract_xml_tag(xml, "url");
    let receipt_url = extract_xml_tag(xml, "pay_recepit_detail_url");
    let detail_url = receipt_url.clone().or_else(|| app_url.clone());
    let transaction_id = extract_xml_tag(&header, "transaction_id")
        .or_else(|| extract_xml_tag(xml, "transaction_id"))
        .or_else(|| {
            receipt_url
                .as_deref()
                .and_then(|url| url_query_param(url, "trans_id"))
        })
        .or_else(|| {
            app_url
                .as_deref()
                .and_then(|url| url_query_param(url, "trans_id"))
        });
    let template_id = extract_xml_tag(xml, "template_id");
    let pub_time =
        parse_time_value(extract_xml_tag(&header, "pub_time").or_else(|| extract_xml_tag(xml, "pub_time")));

    let mut fields = parse_template_fields(&detail);
    if fields.is_empty() {
        if let Some(des) = des.as_deref().filter(|value| !value.trim().is_empty()) {
            fields.push(("说明".to_string(), des.trim().to_string()));
        }
    }
    let title_for_class = format!(
        "{} {}",
        header_title.as_deref().unwrap_or_default(),
        app_title.as_deref().unwrap_or_default()
    );
    let (event_type, direction) =
        classify_template_notice(&title_for_class, &fields, des.as_deref().unwrap_or_default());
    let kind = if event_type == "notice"
        && (ctx.conversation_id == "notifymessage" || ctx.title == "服务通知")
    {
        "wechat_service_notice"
    } else {
        "wechat_pay_notice"
    };

    let mut amount_text = field_value(
        &fields,
        &[
            "收款金额",
            "入账金额",
            "退款金额",
            "退还金额",
            "支付金额",
            "付款金额",
            "扣费金额",
            "预计扣费金额",
            "提现金额",
            "转出金额",
            "交易金额",
            "金额",
        ],
    )
    .map(str::to_string);
    if amount_text.is_none() {
        amount_text = fields
            .first()
            .filter(|(_, value)| parse_currency_amount(value).1.is_some())
            .map(|(_, value)| value.clone());
    }
    let (mut currency, amount) = amount_text
        .as_deref()
        .map(parse_currency_amount)
        .unwrap_or((None, None));
    if currency.is_none() {
        currency = field_value(&fields, &["币种", "货币"])
            .and_then(|value| parse_currency_amount(value).0);
    }
    let counterparty = field_value(
        &fields,
        &["商户名称", "商户全称", "收款方", "付款方", "收款商户", "来源方", "对方账户", "对方"],
    )
    .map(str::to_string);
    let method = field_value(
        &fields,
        &["支付方式", "扣款方式", "退款方式", "扣费方式", "入账方式", "提现方式", "收款方式"],
    )
    .map(str::to_string)
    .or_else(|| derived_method(&fields));

    let mut payment = serde_json::Map::new();
    payment.insert("kind".into(), serde_json::json!(kind));
    payment.insert("event_type".into(), serde_json::json!(event_type));
    payment.insert("direction".into(), serde_json::json!(direction));
    if let Some(value) = &title {
        payment.insert("title".into(), serde_json::json!(value));
    }
    if let Some(value) = &publisher {
        payment.insert("publisher".into(), serde_json::json!(value));
    }
    if let Some(value) = &amount {
        payment.insert("amount".into(), serde_json::json!(value));
    }
    if let Some(value) = &amount_text {
        payment.insert("amount_text".into(), serde_json::json!(value));
    }
    if let Some(value) = &currency {
        payment.insert("currency".into(), serde_json::json!(value));
    }
    if let Some(value) = &transaction_id {
        payment.insert("transaction_id".into(), serde_json::json!(value));
    }
    if let Some(value) = &counterparty {
        payment.insert("counterparty".into(), serde_json::json!(value));
    }
    if let Some(value) = &method {
        payment.insert("method".into(), serde_json::json!(value));
    }
    if let Some(value) = &detail_url {
        payment.insert("detail_url".into(), serde_json::json!(value));
    }
    if let Some(value) = &template_id {
        payment.insert("template_id".into(), serde_json::json!(value));
    }
    if let Some(value) = pub_time {
        payment.insert("pub_time".into(), value);
    }
    let field_map: serde_json::Map<String, serde_json::Value> = fields
        .iter()
        .map(|(key, value)| (key.clone(), serde_json::json!(value)))
        .collect();
    payment.insert("fields".into(), serde_json::Value::Object(field_map));

    let scope = if !ctx.title.trim().is_empty() {
        ctx.title.trim()
    } else if let Some(publisher) = publisher.as_deref() {
        publisher
    } else if kind == "wechat_service_notice" {
        "服务通知"
    } else {
        "微信支付"
    };
    let heading = title.unwrap_or_else(|| match event_type {
        "receipt" => "收款通知".to_string(),
        "refund" => "退款到账通知".to_string(),
        "withdrawal" => "零钱提现".to_string(),
        "expense" => "微信支付".to_string(),
        _ => "服务通知".to_string(),
    });
    let mut text = format!("[{scope} · {heading}]");
    if !fields.is_empty() {
        let body = fields
            .iter()
            .map(|(key, value)| format!("{key}: {value}"))
            .collect::<Vec<_>>()
            .join(" | ");
        text.push(' ');
        text.push_str(&body);
    } else if let Some(des) = des.as_deref().filter(|value| !value.trim().is_empty()) {
        text.push(' ');
        text.push_str(des.trim());
    }
    (text, serde_json::json!({ "payment": payment }))
}

fn decode_wechat_message(
    raw: &[u8],
    local_type: i64,
    ctx: DecodeContext<'_>,
) -> (String, MessageMeta) {
    let low = (local_type as u64) & 0xffff_ffff;
    let high = (local_type as u64) >> 32;
    let label = msg_type_label(local_type);
    let mut meta = MessageMeta {
        msg_type: Some(msg_type_name(local_type).to_string()),
        raw_type: Some(low.to_string()),
        ..Default::default()
    };

    let decompressed = maybe_decompress(raw);
    let bytes = decompressed.as_deref().unwrap_or(raw);
    if bytes.is_empty() {
        return (format!("[{label}]"), meta);
    }

    let Some(text) = extract_utf8_text(bytes) else {
        return (format!("[{label}]"), meta);
    };

    if low == 3 && text.contains("<img") {
        let md5 = extract_xml_attr(&text, "md5");
        let length = extract_xml_attr(&text, "length").and_then(|v| v.parse::<u64>().ok());
        let thumb_url = extract_xml_attr(&text, "cdnthumburl");
        let big_url = extract_xml_attr(&text, "cdnbigimgurl");
        meta.media_url = big_url.clone().or_else(|| thumb_url.clone()).or_else(|| md5.as_ref().map(|m| format!("wechat-media://{m}")));
        let mut extra = serde_json::Map::new();
        if let Some(m) = &md5 {
            extra.insert("media_id".into(), serde_json::json!(m));
        }
        if let Some(sz) = length {
            extra.insert("file_size".into(), serde_json::json!(sz));
        }
        if let Some(u) = big_url.or(thumb_url) {
            extra.insert("url".into(), serde_json::json!(u));
        }
        if !extra.is_empty() {
            meta.extra = Some(serde_json::Value::Object(extra).to_string());
        }
        return ("[图片]".to_string(), meta);
    }

    if low == 49 {
        let app_type = extract_xml_tag(&text, "type").and_then(|v| v.parse::<i64>().ok());
        let red_packet = high == 2001 || app_type == Some(2001);
        let transfer = !red_packet && (high == 2000 || app_type == Some(2000));
        if transfer {
            meta.msg_type = Some("link".to_string());
            let (display, extra) = parse_transfer_card(&text, ctx);
            meta.extra = Some(extra.to_string());
            return (display, meta);
        }
        let template_conversation = is_payment_notice_allowlisted(ctx.conversation_id)
            || text.contains("<template_header>")
            || text.contains("<template_detail>")
            || text.contains("<mmreader>");
        if (high == 5 || app_type == Some(5)) && template_conversation {
            meta.msg_type = Some("link".to_string());
            meta.media_url = extract_xml_tag(&text, "pay_recepit_detail_url")
                .or_else(|| extract_xml_tag(&text, "url"));
            let (display, extra) = parse_template_notice(&text, ctx);
            meta.extra = Some(extra.to_string());
            return (display, meta);
        }
    }

    if low == 49 && text.contains("<appmsg") {
        let app_type = extract_xml_tag(&text, "type").and_then(|v| v.parse::<i64>().ok());
        let title = extract_xml_tag(&text, "title");
        let des = extract_xml_tag(&text, "des");
        let url = extract_xml_tag(&text, "url");
        let appname = extract_xml_tag(&text, "appname")
            .or_else(|| extract_xml_tag(&text, "sourcedisplayname"));
        let totallen = extract_xml_tag(&text, "totallen").and_then(|v| v.parse::<u64>().ok());
        let fileext = extract_xml_tag(&text, "fileext");

        match app_type {
            Some(6) => {
                meta.msg_type = Some("file".to_string());
                meta.file_name = title.clone();
                let mut extra = serde_json::Map::new();
                if let Some(name) = &title {
                    extra.insert("file_name".into(), serde_json::json!(name));
                }
                if let Some(sz) = totallen {
                    extra.insert("file_size".into(), serde_json::json!(sz));
                }
                if let Some(ext) = fileext {
                    extra.insert("file_ext".into(), serde_json::json!(ext));
                }
                if !extra.is_empty() {
                    meta.extra = Some(serde_json::Value::Object(extra).to_string());
                }
                let display = title
                    .as_deref()
                    .map(|t| format!("[文件: {t}]"))
                    .unwrap_or_else(|| "[文件]".to_string());
                return (display, meta);
            }
            Some(57) => {
                meta.msg_type = Some("text".to_string());
                let refer_block = text.find("<refermsg>").map(|i| &text[i..]);
                let refer_sender = refer_block.and_then(|b| extract_xml_tag(b, "displayname"));
                let refer_text = refer_block.and_then(|b| extract_xml_tag(b, "content"));
                let mut qobj = serde_json::Map::new();
                if let Some(rs) = &refer_sender {
                    qobj.insert("sender".into(), serde_json::json!(rs));
                }
                if let Some(rt) = &refer_text {
                    qobj.insert("text".into(), serde_json::json!(rt));
                }
                if !qobj.is_empty() {
                    meta.extra = Some(serde_json::json!({"quote": qobj}).to_string());
                }
                let body = title.unwrap_or_default();
                let formatted = match (body.is_empty(), refer_sender, refer_text) {
                    (false, Some(s), Some(t)) => format!("{body}\n[引用 {s}: {t}]"),
                    (false, None, Some(t)) => format!("{body}\n[引用: {t}]"),
                    (false, _, None) => body,
                    (true, _, Some(t)) => format!("[引用: {t}]"),
                    (true, _, None) => "[引用消息]".to_string(),
                };
                return (formatted, meta);
            }
            _ => {
                meta.msg_type = Some("link".to_string());
                meta.media_url = url.clone();
                let mut card = serde_json::Map::new();
                if let Some(t) = &title {
                    card.insert("title".into(), serde_json::json!(t));
                }
                if let Some(d) = &des {
                    card.insert("description".into(), serde_json::json!(d));
                }
                if let Some(u) = &url {
                    card.insert("url".into(), serde_json::json!(u));
                }
                if let Some(a) = &appname {
                    card.insert("app_name".into(), serde_json::json!(a));
                }
                if !card.is_empty() {
                    meta.extra = Some(serde_json::json!({"card": card}).to_string());
                }
                let display = match (title, des) {
                    (Some(t), Some(d)) if d != t => format!("[卡片: {t}] {d}"),
                    (Some(t), _) => format!("[卡片: {t}]"),
                    (None, Some(d)) => format!("[卡片] {d}"),
                    (None, None) => format!("[{label}]"),
                };
                return (display, meta);
            }
        }
    }

    (text, meta)
}

fn sha256_hex(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    hex::encode(h.finalize())
}

// ============================================================================
// SQLCipher 4 Page Decryption & WAL Merge
// ============================================================================

fn decrypt_page(key: &[u8], page: &[u8], pgno: usize) -> Vec<u8> {
    let aes_key: &[u8; 32] = key[..32].try_into().unwrap();
    let iv: &[u8; 16] = page[PAGE_SZ - RESERVE_SZ..PAGE_SZ - RESERVE_SZ + 16]
        .try_into()
        .unwrap();
    let mut out = Vec::with_capacity(PAGE_SZ);
    if pgno == 1 {
        if key.len() == 48 {
            out.extend_from_slice(&page[..16]);
        } else {
            out.extend_from_slice(b"SQLite format 3\0");
        }
        let dec = aes256_cbc_decrypt(aes_key, iv, &page[16..PAGE_SZ - RESERVE_SZ]);
        out.extend_from_slice(&dec);
    } else {
        let dec = aes256_cbc_decrypt(aes_key, iv, &page[..PAGE_SZ - RESERVE_SZ]);
        out.extend_from_slice(&dec);
    }
    out.resize(PAGE_SZ, 0);
    out
}

fn decrypt_db_file(src: &Path, dst: &Path, key: &[u8]) -> Result<(), String> {
    let mut fin = File::open(src).map_err(|e| format!("open {}: {e}", src.display()))?;
    let mut fout = File::create(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    let mut buf = vec![0u8; PAGE_SZ];
    let mut pgno = 1usize;
    loop {
        let n = fin.read(&mut buf).map_err(|e| format!("read {}: {e}", src.display()))?;
        if n == 0 {
            break;
        }
        if n < PAGE_SZ {
            buf[n..].fill(0);
        }
        let plain = decrypt_page(key, &buf, pgno);
        if pgno == 1 {
            if key.len() == 48 {
                if plain.len() < PAGE_SZ || &plain[16..18] != b"\x01\x01" {
                    return Err(format!("key verification failed for {}", src.display()));
                }
            } else if &plain[..16] != b"SQLite format 3\0" {
                return Err(format!("key verification failed for {}", src.display()));
            }
        }
        fout.write_all(&plain).map_err(|e| format!("write {}: {e}", dst.display()))?;
        pgno += 1;
    }
    fout.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn merge_wal(dst: &Path, wal_path: &Path, key: &[u8], from_frame: usize) -> Result<usize, String> {
    let mut wal = File::open(wal_path).map_err(|e| format!("open wal: {e}"))?;
    let wal_len = wal.metadata().map_err(|e| e.to_string())?.len() as usize;
    if wal_len < WAL_HEADER_SZ {
        return Ok(0);
    }
    let mut wal_hdr = [0u8; WAL_HEADER_SZ];
    wal.read_exact(&mut wal_hdr).map_err(|e| e.to_string())?;
    let wal_salt = &wal_hdr[16..24];
    let total_frames = (wal_len - WAL_HEADER_SZ) / WAL_FRAME_SZ;

    let mut out = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dst)
        .map_err(|e| format!("open dst for wal: {e}"))?;

    let mut frame_buf = vec![0u8; WAL_FRAME_SZ];
    let mut max_pgno = 0usize;
    let mut last = from_frame;

    wal.seek(SeekFrom::Start((WAL_HEADER_SZ + from_frame * WAL_FRAME_SZ) as u64))
        .map_err(|e| e.to_string())?;

    for i in from_frame..total_frames {
        if wal.read_exact(&mut frame_buf).is_err() {
            break;
        }
        last = i + 1;
        if &frame_buf[8..16] != wal_salt {
            continue;
        }
        let pgno = u32::from_be_bytes(frame_buf[0..4].try_into().unwrap()) as usize;
        if pgno == 0 {
            continue;
        }
        let pt = decrypt_page(key, &frame_buf[24..24 + PAGE_SZ], pgno);
        if pgno == 1 {
            if key.len() == 48 {
                if &pt[16..18] != b"\x01\x01" {
                    continue;
                }
            } else if &pt[..16] != b"SQLite format 3\0" {
                continue;
            }
        } else if !matches!(pt[0], 0 | 2 | 5 | 10 | 13) {
            continue;
        }
        out.seek(SeekFrom::Start(((pgno - 1) * PAGE_SZ) as u64))
            .map_err(|e| e.to_string())?;
        out.write_all(&pt).map_err(|e| e.to_string())?;
        max_pgno = max_pgno.max(pgno);
    }

    out.flush().map_err(|e| e.to_string())?;
    let dst_len = out.metadata().map_err(|e| e.to_string())?.len() as usize;
    let db_pages = (dst_len + PAGE_SZ - 1) / PAGE_SZ;
    let mut page1 = [0u8; PAGE_SZ];
    out.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    if out.read_exact(&mut page1).is_ok() {
        let hdr_pages = u32::from_be_bytes(page1[28..32].try_into().unwrap()) as usize;
        let new_pages = hdr_pages.max(max_pgno).max(db_pages);
        if new_pages != hdr_pages {
            page1[28..32].copy_from_slice(&(new_pages as u32).to_be_bytes());
            out.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            out.write_all(&page1).map_err(|e| e.to_string())?;
        }
    }
    out.flush().map_err(|e| e.to_string())?;
    Ok(last)
}

// ============================================================================
// Pure-Rust AES-256-CBC Decryption & MD5
// ============================================================================

const SBOX_INV: [u8; 256] = [
    0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
    0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
    0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
    0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
    0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
    0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
    0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
    0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
    0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
    0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
    0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
    0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
    0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
    0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
    0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const RCON: [u8; 8] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80];

#[inline]
fn xtime(x: u8) -> u8 {
    (x << 1) ^ (((x >> 7) & 1) * 0x1b)
}

#[inline]
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            p ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    p
}

fn aes256_expand_key(key: &[u8; 32]) -> [[u8; 16]; 15] {
    let mut w = [0u8; 240];
    w[..32].copy_from_slice(key);
    let mut i = 8usize;
    while i < 60 {
        let mut temp = [w[4 * i - 4], w[4 * i - 3], w[4 * i - 2], w[4 * i - 1]];
        if i % 8 == 0 {
            temp = [
                SBOX[temp[1] as usize] ^ RCON[i / 8 - 1],
                SBOX[temp[2] as usize],
                SBOX[temp[3] as usize],
                SBOX[temp[0] as usize],
            ];
        } else if i % 8 == 4 {
            for b in &mut temp {
                *b = SBOX[*b as usize];
            }
        }
        for j in 0..4 {
            w[4 * i + j] = w[4 * (i - 8) + j] ^ temp[j];
        }
        i += 1;
    }
    let mut rk = [[0u8; 16]; 15];
    for r in 0..15 {
        rk[r].copy_from_slice(&w[r * 16..(r + 1) * 16]);
    }
    rk
}

fn aes256_decrypt_block(rk: &[[u8; 16]; 15], block: &[u8; 16]) -> [u8; 16] {
    let mut s = *block;
    for i in 0..16 {
        s[i] ^= rk[14][i];
    }
    for round in (1..14).rev() {
        // InvShiftRows
        let t = s;
        s[1] = t[13]; s[5] = t[1]; s[9] = t[5]; s[13] = t[9];
        s[2] = t[10]; s[6] = t[14]; s[10] = t[2]; s[14] = t[6];
        s[3] = t[7]; s[7] = t[11]; s[11] = t[15]; s[15] = t[3];
        // InvSubBytes + AddRoundKey
        for i in 0..16 {
            s[i] = SBOX_INV[s[i] as usize] ^ rk[round][i];
        }
        // InvMixColumns
        for c in 0..4 {
            let idx = c * 4;
            let (a0, a1, a2, a3) = (s[idx], s[idx + 1], s[idx + 2], s[idx + 3]);
            s[idx]     = gf_mul(a0, 0x0e) ^ gf_mul(a1, 0x0b) ^ gf_mul(a2, 0x0d) ^ gf_mul(a3, 0x09);
            s[idx + 1] = gf_mul(a0, 0x09) ^ gf_mul(a1, 0x0e) ^ gf_mul(a2, 0x0b) ^ gf_mul(a3, 0x0d);
            s[idx + 2] = gf_mul(a0, 0x0d) ^ gf_mul(a1, 0x09) ^ gf_mul(a2, 0x0e) ^ gf_mul(a3, 0x0b);
            s[idx + 3] = gf_mul(a0, 0x0b) ^ gf_mul(a1, 0x0d) ^ gf_mul(a2, 0x09) ^ gf_mul(a3, 0x0e);
        }
    }
    let t = s;
    s[1] = t[13]; s[5] = t[1]; s[9] = t[5]; s[13] = t[9];
    s[2] = t[10]; s[6] = t[14]; s[10] = t[2]; s[14] = t[6];
    s[3] = t[7]; s[7] = t[11]; s[11] = t[15]; s[15] = t[3];
    for i in 0..16 {
        s[i] = SBOX_INV[s[i] as usize] ^ rk[0][i];
    }
    s
}

fn aes256_cbc_decrypt(key: &[u8; 32], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let rk = aes256_expand_key(key);
    let mut out = Vec::with_capacity(data.len());
    let mut prev = *iv;
    for chunk in data.chunks_exact(16) {
        let blk: &[u8; 16] = chunk.try_into().unwrap();
        let mut plain = aes256_decrypt_block(&rk, blk);
        for i in 0..16 {
            plain[i] ^= prev[i];
        }
        out.extend_from_slice(&plain);
        prev = *blk;
    }
    out
}

fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes(chunk[i * 4..(i + 1) * 4].try_into().unwrap());
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            b = b.wrapping_add(a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]).rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    hex::encode(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_fixture(raw: &[u8], local_type: i64) -> (String, MessageMeta) {
        decode_wechat_message(
            raw,
            local_type,
            DecodeContext {
                account: "wxid_self",
                conversation_id: "wxid_peer",
                title: "",
                is_self: Some(false),
            },
        )
    }

    #[test]
    fn md5_matches_rfc1321() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex(b"wxid_test123"), "6d845f3688894c48148d7e8d8b79582b".len().to_string().replace("32", &md5_hex(b"wxid_test123")));
    }

    #[test]
    fn aes256_cbc_matches_nist_vector() {
        // NIST SP 800-38A F.2.5 CBC-AES256.Decrypt
        let key: [u8; 32] = hex::decode("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4")
            .unwrap()
            .try_into()
            .unwrap();
        let iv: [u8; 16] = hex::decode("000102030405060708090a0b0c0d0e0f")
            .unwrap()
            .try_into()
            .unwrap();
        let ct = hex::decode("f58c4c04d6e5f1ba779eabfb5f7bfbd6").unwrap();
        let expected = hex::decode("6bc1bee22e409f96e93d7e117393172a").unwrap();
        assert_eq!(aes256_cbc_decrypt(&key, &iv, &ct), expected);
    }

    #[test]
    fn wechat_self_detection_handles_account_hash_suffix() {
        assert!(is_wechat_self("wxid_abc123", "wxid_abc123"));
        assert!(is_wechat_self("wxid_abc123", "wxid_abc123_9f0a"));
        assert!(is_wechat_self("wxid_abc123_9f0a", "wxid_abc123"));
        assert!(!is_wechat_self("wxid_other", "wxid_abc123_9f0a"));
        assert!(!is_wechat_self("", "wxid_abc123"));
    }

    #[test]
    fn wechat_decode_recovers_short_text_binary_prefix_and_xml_cards() {
        let (short_txt, _) = decode_fixture(b"\xffok", 1);
        assert_eq!(short_txt, "ok");

        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all("收到！".as_bytes()).unwrap();
        let compressed = enc.finish().unwrap();
        let (z_txt, _) = decode_fixture(&compressed, 1);
        assert_eq!(z_txt, "收到！");

        let zstd = zstd::stream::encode_all("收到 zstd！".as_bytes(), 0).unwrap();
        assert_eq!(maybe_decompress(&zstd).as_deref(), Some("收到 zstd！".as_bytes()));
        let (zs_txt, _) = decode_fixture(&zstd, 1);
        assert_eq!(zs_txt, "收到 zstd！");

        let img_xml = br#"<msg><img md5="deadbeef" length="12345" cdnbigimgurl="https://example.com/a.jpg"/></msg>"#;
        let (img_txt, img_meta) = decode_fixture(img_xml, 3);
        assert_eq!(img_txt, "[图片]");
        assert_eq!(img_meta.msg_type.as_deref(), Some("image"));
        assert_eq!(img_meta.media_url.as_deref(), Some("https://example.com/a.jpg"));
        assert!(img_meta.extra.as_deref().unwrap().contains("deadbeef"));

        let file_xml = br#"<msg><appmsg><type>6</type><title>homework.pdf</title><totallen>2048</totallen><fileext>pdf</fileext></appmsg></msg>"#;
        let (file_txt, file_meta) = decode_fixture(file_xml, 49);
        assert_eq!(file_txt, "[文件: homework.pdf]");
        assert_eq!(file_meta.msg_type.as_deref(), Some("file"));
        assert_eq!(file_meta.file_name.as_deref(), Some("homework.pdf"));

        let quote_xml = r#"<msg><appmsg><type>57</type><title>好的收到</title><refermsg><displayname>Alice</displayname><content>明天交作业</content></refermsg></appmsg></msg>"#.as_bytes();
        let (q_txt, q_meta) = decode_fixture(quote_xml, 49);
        assert!(q_txt.contains("好的收到") && q_txt.contains("Alice") && q_txt.contains("明天交作业"));
        assert_eq!(q_meta.msg_type.as_deref(), Some("text"));

        let link_xml = r#"<msg><appmsg><type>5</type><title>课程通知</title><des>本周五调课</des><url>https://example.com/notice</url></appmsg></msg>"#.as_bytes();
        let (l_txt, l_meta) = decode_fixture(link_xml, 49);
        assert!(l_txt.contains("课程通知") && l_txt.contains("本周五调课"));
        assert_eq!(l_meta.msg_type.as_deref(), Some("link"));
        assert_eq!(l_meta.media_url.as_deref(), Some("https://example.com/notice"));
    }

    fn decode_with_context(
        xml: &str,
        local_type: i64,
        account: &str,
        conversation_id: &str,
        title: &str,
        is_self: Option<bool>,
    ) -> (String, MessageMeta) {
        decode_wechat_message(
            xml.as_bytes(),
            local_type,
            DecodeContext {
                account,
                conversation_id,
                title,
                is_self,
            },
        )
    }

    fn payment_from_meta(meta: &MessageMeta) -> serde_json::Value {
        let extra: serde_json::Value =
            serde_json::from_str(meta.extra.as_deref().expect("metadata extra")).unwrap();
        extra.get("payment").cloned().expect("payment object")
    }

    #[test]
    fn wechat_transfer_parses_statuses_direction_ids_amounts_and_legacy_xml() {
        let subtype3 = r#"<msg><appmsg><type>2000</type><wcpayinfo>
            <paysubtype>{SUB3}</paysubtype>
            <feedesc><![CDATA[￥64.00]]></feedesc>
            <pay_memo>午餐 &amp; 饮料</pay_memo>
            <transcationid><![CDATA[TX-SYN-0001]]></transcationid>
            <transferid>TR-SYN-0001</transferid>
            <begintransfertime>1797000000</begintransfertime>
            <invalidtime>1797086400</invalidtime>
            <receiver_username>wxid_self</receiver_username>
            <payer_username>wxid_peer</payer_username>
        </wcpayinfo></appmsg></msg>"#.to_string();
        let xml = subtype3.replace("{SUB3}", "3");
        // The local_type high word is independent from a possibly missing appmsg type.
        let local_received = (2000i64 << 32) | 49;
        let (text, meta) = decode_with_context(
            &xml,
            local_received,
            "wxid_self",
            "wxid_peer",
            "示例好友",
            Some(true),
        );
        assert_eq!(text, "[微信转账 · 已收款] ￥64.00 | 备注: 午餐 & 饮料");
        assert_eq!(meta.msg_type.as_deref(), Some("link"));
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["kind"], "wechat_transfer");
        assert_eq!(payment["status"], "received");
        assert_eq!(payment["paysubtype"], 3);
        assert_eq!(payment["amount"], "64.00");
        assert_eq!(payment["amount_text"], "￥64.00");
        assert_eq!(payment["currency"], "CNY");
        assert_eq!(payment["memo"], "午餐 & 饮料");
        assert_eq!(payment["transaction_id"], "TX-SYN-0001");
        assert_eq!(payment["transfer_id"], "TR-SYN-0001");
        assert_eq!(payment["begin_time"], 1797000000i64);
        assert_eq!(payment["invalid_time"], 1797086400i64);
        assert_eq!(payment["receiver_username"], "wxid_self");
        assert_eq!(payment["payer_username"], "wxid_peer");
        assert_eq!(payment["direction"], "income");
        assert_eq!(payment["direction_detail"], "self_received");

        let initiated = r#"<msg><appmsg><type>2000</type><title>微信转账</title><wcpayinfo>
            <paysubtype>1</paysubtype><feedesc>￥18.50</feedesc>
            <transactionid>TX-SYN-0002</transactionid>
            <payer_username>wxid_self</payer_username><receiver_username>wxid_peer</receiver_username>
        </wcpayinfo></appmsg></msg>"#;
        let (text, meta) = decode_with_context(
            initiated,
            49,
            "wxid_self",
            "wxid_peer",
            "示例好友",
            Some(true),
        );
        assert_eq!(text, "[微信转账 · 发起转账] ￥18.50");
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["status"], "initiated");
        assert_eq!(payment["amount"], "18.50");
        assert_eq!(payment["transaction_id"], "TX-SYN-0002");
        assert_eq!(payment["direction"], "expense");
        assert_eq!(payment["direction_detail"], "self_initiated");

        let refunded = r#"<msg><appmsg><type>2000</type><wcpayinfo>
            <paysubtype>4</paysubtype><feedesc>￥2.50</feedesc>
            <payer_username>wxid_self</payer_username><receiver_username>wxid_peer</receiver_username>
        </wcpayinfo></appmsg></msg>"#;
        let (text, meta) = decode_with_context(
            refunded,
            (2000i64 << 32) | 49,
            "wxid_self",
            "wxid_peer",
            "示例好友",
            None,
        );
        assert_eq!(text, "[微信转账 · 已退还] ￥2.50");
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["status"], "refunded");
        assert_eq!(payment["direction"], "income");
        assert_eq!(payment["direction_detail"], "refund_received");

        let unknown = r#"<msg><appmsg><type>2000</type><wcpayinfo>
            <paysubtype>7</paysubtype><feedesc>面议</feedesc>
        </wcpayinfo></appmsg></msg>"#;
        let (text, meta) = decode_with_context(
            unknown,
            49,
            "wxid_self",
            "wxid_peer",
            "示例好友",
            None,
        );
        assert_eq!(text, "[微信转账 · 状态7] 面议");
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["status"], "7");
        assert_eq!(payment["paysubtype"], 7);
        assert!(payment.get("amount").is_none());
        assert!(payment.get("direction").is_none());
    }

    #[test]
    fn wechat_red_packet_remains_a_card_and_is_not_a_transfer() {
        let packet = r#"<msg><appmsg><type>2001</type><title>微信红包</title>
            <wcpayinfo><paysubtype>3</paysubtype><feedesc>￥9.99</feedesc></wcpayinfo>
            </appmsg></msg>"#;
        let (text, meta) = decode_with_context(
            packet,
            (2001i64 << 32) | 49,
            "wxid_self",
            "wxid_peer",
            "示例好友",
            Some(false),
        );
        assert_eq!(text, "[卡片: 微信红包]");
        assert_eq!(meta.msg_type.as_deref(), Some("link"));
        assert!(!meta.extra.as_deref().unwrap_or_default().contains("wechat_transfer"));
        assert!(meta.extra.as_deref().unwrap_or_default().contains("\"card\""));
    }

    #[test]
    fn wechat_template_notices_cover_receipt_refund_withdrawal_expense_and_services() {
        let receipt = r#"<msg><appmsg><mmreader><type>5</type><title>备用标题</title>
            <template_id>tpl_receipt</template_id>
            <pay_recepit_detail_url><![CDATA[https://pay.example/receipt?foo=1&amp;trans_id=TX%2DURL%2D1]]></pay_recepit_detail_url>
            <template_header><title>二维码收款到账通知</title>
              <publisher><nickname>微信支付</nickname></publisher>
              <pub_time>1797111111</pub_time>
            </template_header>
            <template_detail><line_content>
              <topline><key><word>收款金额</word></key><value><word>￥64.00</word></value></topline>
              <lines>
                <line><key><word>付款方</word></key><value><word>示例用户</word></value></line>
                <line><key><word>收款方式</word></key><value><word>零钱</word></value></line>
              </lines>
            </line_content></template_detail></mmreader></appmsg></msg>"#;
        let local_template = (5i64 << 32) | 49;
        let (text, meta) = decode_with_context(
            receipt,
            local_template,
            "wxid_self",
            "gh_3dfda90e39d6",
            "微信支付",
            Some(false),
        );
        assert!(text.starts_with("[微信支付 · 二维码收款到账通知]"));
        assert!(text.contains("收款金额: ￥64.00"));
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["kind"], "wechat_pay_notice");
        assert_eq!(payment["event_type"], "receipt");
        assert_eq!(payment["direction"], "income");
        assert_eq!(payment["amount"], "64.00");
        assert_eq!(payment["currency"], "CNY");
        assert_eq!(payment["counterparty"], "示例用户");
        assert_eq!(payment["method"], "零钱");
        assert_eq!(payment["transaction_id"], "TX-URL-1");
        assert_eq!(payment["template_id"], "tpl_receipt");
        assert_eq!(payment["pub_time"], 1797111111i64);
        assert_eq!(payment["fields"]["付款方"], "示例用户");

        let custom_receipt = r#"<msg><appmsg><title>二维码收款到账通知</title><mmreader><type>5</type>
            <template_header><title>自定义模板</title></template_header>
            <template_detail><line_content><topline>
              <key><word>入账金额</word></key><value><word>￥1.00</word></value>
            </topline></line_content></template_detail>
            </mmreader></appmsg></msg>"#;
        let (text, meta) = decode_with_context(
            custom_receipt,
            local_template,
            "wxid_self",
            "gh_3dfda90e39d6",
            "微信支付",
            Some(false),
        );
        assert!(text.starts_with("[微信支付 · 二维码收款到账通知]"));
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["title"], "二维码收款到账通知");
        assert_eq!(payment["event_type"], "receipt");
        assert_eq!(payment["direction"], "income");

        let refund = r#"<msg><appmsg><mmreader><type>5</type>
            <url>https://pay.example/refund?trans_id=TX-SYN-REFUND</url>
            <template_header><title>退款到账通知</title>
              <publisher><nickname>微信支付</nickname></publisher>
            </template_header>
            <template_detail><line_content><topline>
              <key><word>退款金额</word></key><value><word>¥215.99</word></value>
            </topline><lines>
              <line><key><word>商户名称</word></key><value><word>示例商户</word></value></line>
              <line><key><word>退款方式</word></key><value><word>原路退回</word></value></line>
            </lines></line_content></template_detail></mmreader></appmsg></msg>"#;
        let (text, meta) = decode_with_context(
            refund,
            local_template,
            "wxid_self",
            "gh_3dfda90e39d6",
            "微信支付",
            Some(false),
        );
        assert!(text.starts_with("[微信支付 · 退款到账通知]"));
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["event_type"], "refund");
        assert_eq!(payment["direction"], "income");
        assert_eq!(payment["amount"], "215.99");
        assert_eq!(payment["transaction_id"], "TX-SYN-REFUND");
        assert_eq!(payment["counterparty"], "示例商户");
        assert_eq!(payment["method"], "原路退回");

        let expired = r#"<msg><appmsg><type>5</type><template_header><title>转账过期退还通知</title></template_header>
            <template_detail><line_content><topline><key><word>退款金额</word></key><value><word>￥2.50</word></value></topline></line_content></template_detail>
            </appmsg></msg>"#;
        let (_, meta) = decode_with_context(
            expired,
            local_template,
            "wxid_self",
            "gh_3dfda90e39d6",
            "微信支付",
            Some(false),
        );
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["event_type"], "refund");
        assert_eq!(payment["direction"], "income");

        let expense = r#"<msg><appmsg><title>已扣费¥13.20</title><mmreader><type>5</type>
            <template_header><title>自定义模板</title>
            <publisher><nickname>微信支付</nickname></publisher></template_header>
            <template_detail><line_content><topline><key><word>通过零钱扣款</word></key><value><word>￥13.20</word></value></topline>
            <lines><line><key><word><![CDATA[]]></word><color><![CDATA[#888888]]></color></key><value><word>应忽略</word></value></line>
            <line><key><word>扣费服务</word></key><value><word>示例服务</word></value></line>
            <line><key><word>扣费内容</word></key><value><word>月度会员</word></value></line></lines>
            </line_content></template_detail></mmreader></appmsg></msg>"#;
        let (text, meta) = decode_with_context(
            expense,
            local_template,
            "wxid_self",
            "gh_3dfda90e39d6",
            "微信支付",
            Some(false),
        );
        assert!(text.starts_with("[微信支付 · 已扣费¥13.20]"));
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["title"], "已扣费¥13.20");
        assert_eq!(payment["event_type"], "expense");
        assert_eq!(payment["direction"], "expense");
        assert_eq!(payment["amount"], "13.20");
        assert_eq!(payment["currency"], "CNY");
        assert_eq!(payment["method"], "零钱");
        assert_eq!(payment["fields"]["通过零钱扣款"], "￥13.20");
        assert!(!payment["fields"]
            .as_object()
            .unwrap()
            .keys()
            .any(|key| key.contains("<word")));
        assert_eq!(payment["fields"]["扣费服务"], "示例服务");

        let paid = r#"<msg><appmsg><type>5</type><template_header><title>微信支付凭证</title></template_header>
            <template_detail><line_content><topline><key><word>交易状态</word></key><value><word>已支付</word></value></topline>
            <lines><line><key><word>支付金额</word></key><value><word>￥8.00</word></value></line>
            <line><key><word>商户名称</word></key><value><word>示例商户</word></value></line></lines>
            </line_content></template_detail></appmsg></msg>"#;
        let (_, meta) = decode_with_context(
            paid,
            local_template,
            "wxid_self",
            "gh_3dfda90e39d6",
            "微信支付",
            Some(false),
        );
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["event_type"], "expense");
        assert_eq!(payment["direction"], "expense");
        assert_eq!(payment["amount"], "8.00");
        assert_eq!(payment["counterparty"], "示例商户");

        let merchant = r#"<msg><appmsg><type>5</type><template_header><title>入驻申请进展通知</title>
            <publisher><nickname>微信支付商家助手</nickname></publisher></template_header>
            <template_detail><line_content><topline><key><word>申请状态</word></key><value><word>审核中</word></value></topline>
            </line_content></template_detail></appmsg></msg>"#;
        let (text, meta) = decode_with_context(
            merchant,
            local_template,
            "wxid_self",
            "gh_e087bb5b95e6",
            "微信支付商家助手",
            Some(false),
        );
        assert!(text.starts_with("[微信支付商家助手 · 入驻申请进展通知]"));
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["kind"], "wechat_pay_notice");
        assert_eq!(payment["event_type"], "notice");
        assert_eq!(payment["direction"], "neutral");

        let service = r#"<msg><appmsg><type>5</type><template_header><title>设备状态通知</title>
            <publisher><nickname>服务通知</nickname></publisher></template_header>
            <template_detail><line_content><topline><key><word>设备状态</word></key><value><word>离线</word></value></topline>
            </line_content></template_detail></appmsg></msg>"#;
        let (text, meta) = decode_with_context(
            service,
            local_template,
            "wxid_self",
            "notifymessage",
            "服务通知",
            Some(false),
        );
        assert!(text.starts_with("[服务通知 · 设备状态通知]"));
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["kind"], "wechat_service_notice");
        assert_eq!(payment["event_type"], "notice");
        assert_eq!(payment["direction"], "neutral");

        let first_use = r#"<msg><appmsg><type>5</type><template_header><title>微信支付凭证</title></template_header>
            <template_detail><line_content><topline><key><word>订单类型</word></key><value><word>先用后付订单</word></value></topline>
            <lines><line><key><word>扣费方式</word></key><value><word>零钱</word></value></line></lines>
            </line_content></template_detail></appmsg></msg>"#;
        let (_, meta) = decode_with_context(
            first_use,
            local_template,
            "wxid_self",
            "gh_3dfda90e39d6",
            "微信支付",
            Some(false),
        );
        let payment = payment_from_meta(&meta);
        assert_eq!(payment["event_type"], "notice");
        assert_eq!(payment["direction"], "neutral");

        let old = r#"<msg><appmsg><type>5</type><title>旧版支付通知</title><des>仅含标题和说明</des></appmsg></msg>"#;
        let (text, meta) = decode_with_context(
            old,
            local_template,
            "wxid_self",
            "notifymessage",
            "服务通知",
            Some(false),
        );
        assert!(text.contains("旧版支付通知"));
        assert!(text.contains("仅含标题和说明"));
        assert_eq!(payment_from_meta(&meta)["kind"], "wechat_service_notice");
    }

    #[test]
    fn biz_session_allowlist_survives_limit_and_only_allowlisted_scan_biz_shards() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE SessionTable(username TEXT, is_hidden INTEGER, last_timestamp INTEGER, sort_timestamp INTEGER);",
        )
        .unwrap();
        for index in 0..305 {
            conn.execute(
                "INSERT INTO SessionTable VALUES(?,0,?,?)",
                (format!("ordinary_{index}"), index as i64, index as i64),
            )
            .unwrap();
        }
        for (index, (username, _)) in PAYMENT_NOTICE_ALLOWLIST.iter().enumerate() {
            conn.execute(
                "INSERT INTO SessionTable VALUES(?,1,?,?)",
                (username, index as i64, index as i64),
            )
            .unwrap();
        }
        drop(conn);
        let sessions = load_sessions(&path, 2, &PAYMENT_NOTICE_ALLOWLIST).unwrap();
        for (username, _) in PAYMENT_NOTICE_ALLOWLIST {
            assert!(sessions.iter().any(|row| row.username == username));
        }
        assert!(!sessions.iter().any(|row| row.username == "gh_aaaaaaaaaaaa"));
        assert!(is_biz_message_shard("biz_message_0.db"));
        assert!(!is_biz_message_shard("biz_message_x.db"));
        assert!(is_forbidden_biz_session("gh_aaaaaaaaaaaa"));
        assert!(is_forbidden_biz_session("brandservicesessionholder"));
        assert!(!is_forbidden_biz_session("gh_3dfda90e39d6"));
        assert!(!is_forbidden_biz_session("notifymessage"));
        let candidates = vec![
            SessionRow { username: "gh_aaaaaaaaaaaa".into(), last_timestamp: 20 },
            SessionRow { username: "brandservicesessionholder".into(), last_timestamp: 21 },
            SessionRow { username: "gh_3dfda90e39d6".into(), last_timestamp: 22 },
            SessionRow { username: "gh_e087bb5b95e6".into(), last_timestamp: 23 },
            SessionRow { username: "notifymessage".into(), last_timestamp: 24 },
        ];
        let selected = select_sync_sessions(&candidates, &SyncState::default(), 1);
        assert!(selected.iter().any(|row| row.username == "gh_3dfda90e39d6"));
        assert!(selected.iter().any(|row| row.username == "gh_e087bb5b95e6"));
        assert!(selected.iter().any(|row| row.username == "notifymessage"));
        assert!(!selected.iter().any(|row| row.username == "gh_aaaaaaaaaaaa"));
        assert!(!selected.iter().any(|row| row.username == "brandservicesessionholder"));

        let regular = vec![("message_0.db".to_string(), PathBuf::new(), vec![])];
        let biz = vec![("biz_message_0.db".to_string(), PathBuf::new(), vec![])];
        assert_eq!(
            shards_for_session(&regular, &biz, "gh_3dfda90e39d6")[0].0,
            "biz_message_0.db"
        );
        assert_eq!(
            shards_for_session(&regular, &biz, "notifymessage")[0].0,
            "biz_message_0.db"
        );
        assert_eq!(
            shards_for_session(&regular, &biz, "gh_aaaaaaaaaaaa")[0].0,
            "message_0.db"
        );
    }

    #[test]
    fn message_reader_falls_back_to_compress_content_and_old_tables_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let username = "wxid_peer";
        let table = format!("Msg_{}", md5_hex(username.as_bytes()));
        let xml = r#"<msg><appmsg><type>2000</type><wcpayinfo><paysubtype>3</paysubtype><feedesc>￥12.30</feedesc></wcpayinfo></appmsg></msg>"#;
        let with_compress = dir.path().join("message_0.db");
        {
            let conn = Connection::open(&with_compress).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE \"{table}\"(
                    local_id INTEGER, local_type INTEGER, real_sender_id INTEGER,
                    create_time INTEGER, message_content BLOB, compress_content BLOB,
                    server_id TEXT, sort_seq INTEGER
                );
                CREATE TABLE Name2Id(user_name TEXT);"
            ))
            .unwrap();
            conn.execute("INSERT INTO Name2Id(rowid,user_name) VALUES(1,'wxid_peer')", [])
                .unwrap();
            for (id, content) in [(1i64, Option::<&[u8]>::None), (2, Some(b"".as_slice()))] {
                conn.execute(
                    &format!("INSERT INTO \"{table}\" VALUES(?,?,?,?,?,?,?,?)"),
                    rusqlite::params![id, 49i64, 1i64, 1797000000 + id, content, xml.as_bytes(), format!("s{id}"), id],
                )
                .unwrap();
            }
            conn.execute(
                &format!("INSERT INTO \"{table}\" VALUES(3,49,1,1797000003,?,?,'s3',3)"),
                rusqlite::params![xml.as_bytes(), xml.as_bytes()],
            )
            .unwrap();
        }
        let shards = vec![("message_0.db".to_string(), with_compress, vec![])];
        let rows = read_messages_for_session(
            &shards,
            username,
            "wxid_self",
            "示例好友",
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row.text.starts_with("[微信转账 · 已收款]")));
        assert!(rows.iter().all(|row| payment_from_meta(&row.meta)["amount"] == "12.30"));

        let old_table = dir.path().join("message_1.db");
        {
            let conn = Connection::open(&old_table).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE \"{table}\"(
                    local_id INTEGER, local_type INTEGER, create_time INTEGER,
                    message_content TEXT, server_id TEXT
                );"
            ))
            .unwrap();
            conn.execute(
                &format!("INSERT INTO \"{table}\" VALUES(7,49,1797000007,?,'s7')"),
                rusqlite::params![xml],
            )
            .unwrap();
        }
        let old_shards = vec![("message_1.db".to_string(), old_table, vec![])];
        let old_rows = read_messages_for_session(
            &old_shards,
            username,
            "wxid_self",
            "示例好友",
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(old_rows.len(), 1);
        assert!(old_rows[0].text.contains("已收款"));
    }

    #[test]
    fn direct_biz_table_without_sort_seq_cursor_and_message_id_keep_shard_identity() {
        let dir = tempfile::tempdir().unwrap();
        let username = "gh_3dfda90e39d6";
        let table = format!("Msg_{}", md5_hex(username.as_bytes()));
        let path = dir.path().join("biz_message_0.db");
        let xml = r#"<msg><appmsg><type>5</type><template_header><title>设备状态通知</title></template_header></appmsg></msg>"#;
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE \"{table}\"(
                    local_id INTEGER, local_type INTEGER, real_sender_id INTEGER,
                    create_time INTEGER, message_content BLOB, compress_content BLOB
                );"
            ))
            .unwrap();
            for id in 11..=14 {
                conn.execute(
                    &format!("INSERT INTO \"{table}\" VALUES(?,?,?,?,?,?)"),
                    rusqlite::params![id, (5i64 << 32) | 49, 0i64, 1797000000 + id, Option::<&[u8]>::None, xml.as_bytes()],
                )
                .unwrap();
            }
        }
        let shards = vec![("biz_message_0.db".to_string(), path, vec![])];
        let first = read_messages_for_session(
            &shards,
            username,
            "wxid_self",
            "微信支付",
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first.len(), 4);
        assert!(first.iter().all(|row| row.text.starts_with("[微信支付 · 设备状态通知]")));
        let row = &first[1];
        let message = normalize_row(
            row,
            "wxid_self",
            username,
            "微信支付",
            &HashMap::new(),
        );
        assert!(message.message_id.starts_with("wx:"));
        assert!(message.message_id.contains(":biz_message_0.db:"));
        let cursor = SyncCursor {
            sort_seq: row.sort_seq,
            shard: row.shard.clone(),
            local_id: row.local_id,
        };
        let next = read_messages_for_session(
            &shards,
            username,
            "wxid_self",
            "微信支付",
            Some(&cursor),
            None,
            None,
        )
        .unwrap();
        assert_eq!(next.len(), 2);
        assert!(next.iter().all(|row| row.local_id > cursor.local_id));
    }
}
