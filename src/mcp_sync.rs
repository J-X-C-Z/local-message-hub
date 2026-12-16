use crate::{
    events::EventStore,
    message_index::{self, Embeddings, Scope},
    plugins::AccountScope,
    qq_local_sync::QQLocalSyncer,
    wechat_local_sync::WeChatLocalSyncer,
    wecom_local_sync::WeComLocalSyncer,
};
use serde_json::{Map, Value, json};
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) const SYNC_TOOL: &str = "sync_sources";
const SYNC_PLATFORMS: &[&str] = &["wechat", "qq", "wecom"];
const LOCK_WAIT: Duration = Duration::from_millis(500);
const LOCK_POLL: Duration = Duration::from_millis(25);

static WECHAT_MUTEX: Mutex<()> = Mutex::new(());
static QQ_MUTEX: Mutex<()> = Mutex::new(());
static WECOM_MUTEX: Mutex<()> = Mutex::new(());
static EMAIL_MUTEX: Mutex<()> = Mutex::new(());
static MOMENTS_MUTEX: Mutex<()> = Mutex::new(());

#[derive(Clone, Default, Debug)]
pub struct LiveSyncConfig {
    pub wechat_config: Option<PathBuf>,
    pub qq_config: Option<PathBuf>,
    pub wecom_config: Option<PathBuf>,
    pub embedding_model: Option<PathBuf>,
}

impl LiveSyncConfig {
    fn config_for(&self, platform: &str) -> Option<&PathBuf> {
        match platform {
            "wechat" => self.wechat_config.as_ref(),
            "qq" => self.qq_config.as_ref(),
            "wecom" => self.wecom_config.as_ref(),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(crate) enum SyncLockError {
    Busy,
    Io(String),
}

pub(crate) struct PlatformSyncGuard {
    file: File,
    _mutex: MutexGuard<'static, ()>,
}

impl Drop for PlatformSyncGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn platform_mutex(platform: &str) -> &'static Mutex<()> {
    match platform {
        "wechat" => &WECHAT_MUTEX,
        "qq" => &QQ_MUTEX,
        "wecom" => &WECOM_MUTEX,
        "email" => &EMAIL_MUTEX,
        "moments" => &MOMENTS_MUTEX,
        _ => &WECOM_MUTEX,
    }
}

pub(crate) fn acquire_platform_lock(
    base_dir: &Path,
    platform: &str,
) -> Result<PlatformSyncGuard, SyncLockError> {
    let guard = platform_mutex(platform)
        .try_lock()
        .map_err(|_| SyncLockError::Busy)?;
    let lock_path = base_dir.join(format!(".lmh-{platform}-sync.lock"));
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| SyncLockError::Io(format!("open sync lock {}: {e}", lock_path.display())))?;

    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => {
                return Ok(PlatformSyncGuard {
                    file,
                    _mutex: guard,
                });
            }
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(SyncLockError::Busy);
                }
                std::thread::sleep(LOCK_POLL);
            }
            Err(fs::TryLockError::Error(e)) => {
                return Err(SyncLockError::Io(format!(
                    "acquire sync lock {}: {e}",
                    lock_path.display()
                )));
            }
        }
    }
}

pub(crate) fn definition(annotated: bool, scope: Option<&AccountScope>) -> Value {
    let platform_schema = match scope {
        Some(scope) => json!({"type": "string", "enum": [scope.platform]}),
        None => json!({"type": "string", "enum": ["all", "wechat", "qq", "wecom"]}),
    };
    let mut tool = json!({
        "name": SYNC_TOOL,
        "description": "Trigger incremental local sync for configured platforms, including message indexing when a local model is available.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": [],
            "properties": {
                "platform": platform_schema
            }
        }
    });
    if annotated {
        tool["annotations"] = json!({
            "readOnlyHint": false,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        });
    }
    tool
}

pub(crate) fn parse_platform(
    args: &Map<String, Value>,
    scope: Option<&AccountScope>,
) -> Result<Vec<&'static str>, &'static str> {
    if args.keys().any(|k| k != "platform") {
        return Err("Unknown tool argument.");
    }
    let requested = match args.get("platform") {
        None => scope.map_or("all", |s| s.platform.as_str()),
        Some(Value::String(v)) => v.as_str(),
        Some(_) => return Err("Invalid tool argument type, length or range."),
    };
    if let Some(scope) = scope {
        if requested != scope.platform {
            return Err("Invalid or ungranted account scope.");
        }
        return Ok(match SYNC_PLATFORMS.iter().copied().find(|&p| p == requested) {
            Some(p) => vec![p],
            None => Vec::new(),
        });
    }
    match requested {
        "all" => Ok(SYNC_PLATFORMS.to_vec()),
        "wechat" => Ok(vec!["wechat"]),
        "qq" => Ok(vec!["qq"]),
        "wecom" => Ok(vec!["wecom"]),
        _ => Err("Invalid tool argument type, length or range."),
    }
}

fn read_cursor_summary(state_path: &Path, platform: &str) -> (Option<i64>, Value) {
    let Ok(raw) = fs::read_to_string(state_path) else {
        return (None, Value::Null);
    };
    let Ok(state) = serde_json::from_str::<Value>(&raw) else {
        return (None, Value::Null);
    };
    match platform {
        "wechat" => {
            let sessions = state.get("sessions").and_then(Value::as_object);
            let latest = sessions.and_then(|map| {
                map.values()
                    .filter_map(|v| v.get("last_timestamp").and_then(Value::as_i64))
                    .max()
            });
            let cursor = json!({
                "session_count": sessions.map_or(0, Map::len),
                "latest_timestamp": latest,
            });
            (latest, cursor)
        }
        "qq" => {
            let convs = state.get("conversations").and_then(Value::as_object);
            let latest = convs.and_then(|map| {
                map.values()
                    .filter_map(|v| v.get("last_msg_time").and_then(Value::as_i64))
                    .max()
            });
            let max_seq = convs.and_then(|map| {
                map.values()
                    .filter_map(|v| v.get("last_msg_seq").and_then(Value::as_i64))
                    .max()
            });
            let cursor = json!({
                "conversation_count": convs.map_or(0, Map::len),
                "latest_timestamp": latest,
                "latest_msg_seq": max_seq,
            });
            (latest, cursor)
        }
        "wecom" => {
            let latest = state.get("last_send_time").and_then(Value::as_i64);
            let last_msg_id = state.get("last_message_id").and_then(Value::as_i64);
            let cursor = json!({
                "last_send_time": latest,
                "last_message_id": last_msg_id,
            });
            (latest, cursor)
        }
        _ => (None, Value::Null),
    }
}

fn sync_one(
    platform: &'static str,
    cfg_path: &Path,
    events: &EventStore,
    scope: Option<&AccountScope>,
) -> Value {
    // The native directory accepts only SQLite files. Share the sibling state with the CLI and background sync.
    let Some(base) = events.path().parent().and_then(Path::parent) else {
        return json!({"platform":platform,"status":"error","created":0,"revised":0,"unchanged":0,
            "error":"native archive has no parent for sync state"});
    };
    let _guard = match acquire_platform_lock(base, platform) {
        Ok(g) => g,
        Err(SyncLockError::Busy) => {
            return json!({
                "platform": platform,
                "status": "busy",
                "created": 0,
                "revised": 0,
                "unchanged": 0,
                "error": "sync already in progress"
            });
        }
        Err(SyncLockError::Io(e)) => {
            return json!({
                "platform": platform,
                "status": "error",
                "created": 0,
                "revised": 0,
                "unchanged": 0,
                "error": e
            });
        }
    };

    let (cache_dir, state_path) = match platform {
        "wechat" => (
            base.join(".lmh-wechat-cache"),
            base.join("wechat_sync_cursors.json"),
        ),
        "qq" => (base.join(".lmh-qq-cache"), base.join("qq_sync_cursors.json")),
        "wecom" => (
            base.join(".lmh-wecom-cache"),
            base.join("wecom_sync_cursors.json"),
        ),
        _ => unreachable!(),
    };

    let account = scope.map(|scope| scope.account_id.as_str());
    let result = match platform {
        "wechat" => WeChatLocalSyncer::new(cfg_path.to_path_buf(), cache_dir, state_path.clone())
            .and_then(|mut s| s.sync_once_for(events, account))
            .map(|st| {
                (
                    st.account,
                    st.created,
                    st.revised,
                    st.unchanged,
                    Some(st.sessions_checked),
                    Some(st.sessions_changed),
                )
            }),
        "qq" => QQLocalSyncer::new(cfg_path.to_path_buf(), cache_dir, state_path.clone())
            .and_then(|mut s| s.sync_once_for(events, account))
            .map(|st| {
                (
                    st.account_id,
                    st.created,
                    st.revised,
                    st.unchanged,
                    Some(st.conversations_checked),
                    Some(st.conversations_changed),
                )
            }),
        "wecom" => WeComLocalSyncer::new(cfg_path.to_path_buf(), cache_dir, state_path.clone())
            .and_then(|mut s| s.sync_once_for(events, account))
            .map(|st| (st.account_id, st.created, st.revised, st.unchanged, None, None)),
        _ => unreachable!(),
    };

    match result {
        Ok((account_id, created, revised, unchanged, checked, changed)) => {
            let (latest_timestamp, cursor) = read_cursor_summary(&state_path, platform);
            let mut item = json!({
                "platform": platform,
                "status": "ok",
                "account_id": account_id,
                "created": created,
                "revised": revised,
                "unchanged": unchanged,
                "latest_timestamp": latest_timestamp,
                "cursor": cursor,
                "error": Value::Null
            });
            if let Some(c) = checked {
                item["checked"] = json!(c);
            }
            if let Some(c) = changed {
                item["changed"] = json!(c);
            }
            item
        }
        Err(err) => json!({
            "platform": platform,
            "status": "error",
            "created": 0,
            "revised": 0,
            "unchanged": 0,
            "error": err
        }),
    }
}

pub(crate) fn call(
    args: &Map<String, Value>,
    events: &EventStore,
    config: &LiveSyncConfig,
    scope: Option<&AccountScope>,
    embeddings: &Embeddings,
    can_read_messages: bool,
) -> Result<Value, &'static str> {
    let platforms = parse_platform(args, scope)?;
    if events.verify().is_err() {
        return Err("Archive is no longer available.");
    }

    let mut items = Vec::new();
    let mut total_created: usize = 0;
    let mut total_revised: usize = 0;
    let mut total_unchanged: usize = 0;
    let mut total_errors: usize = 0;
    let mut index_status = embeddings.status_value();
    let index_ready = embeddings.model().is_some()
        && platforms.iter().any(|platform| config.config_for(platform).is_some());
    let index_ready = index_ready && match message_index::prepare(events) {
        Ok(()) => true,
        Err(_) => {
            index_status["status"] = json!("index_error");
            false
        }
    };

    if platforms.is_empty() {
        if let Some(scope) = scope {
            items.push(json!({
                "platform": scope.platform,
                "status": "unsupported",
                "created": 0,
                "revised": 0,
                "unchanged": 0,
                "error": Value::Null
            }));
        }
    } else {
        for platform in platforms {
            let mut item = match config.config_for(platform) {
                Some(cfg_path) => sync_one(platform, cfg_path, events, scope),
                None => json!({
                    "platform": platform,
                    "status": "unconfigured",
                    "created": 0,
                    "revised": 0,
                    "unchanged": 0,
                    "error": Value::Null
                }),
            };
            total_created += item["created"].as_u64().unwrap_or(0) as usize;
            total_revised += item["revised"].as_u64().unwrap_or(0) as usize;
            total_unchanged += item["unchanged"].as_u64().unwrap_or(0) as usize;
            if item["status"] == "error" {
                total_errors += 1;
            }
            if index_ready && item["status"] == "ok" {
                let index_scope = Scope { platform: Some(platform), account_id: item["account_id"].as_str() };
                let mut status = message_index::build(events, embeddings, index_scope, message_index::MAX_BATCH, true)
                    .unwrap_or_else(|_| json!({"status":"index_error"}));
                if !can_read_messages && let Some(fields) = status.as_object_mut() {
                    fields.retain(|key, _| matches!(key.as_str(), "status" | "model_id"));
                }
                item["message_index"] = status;
            }
            items.push(item);
        }
    }

    let checkpoint = events.checkpoint().unwrap_or(0);
    let synced_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    Ok(json!({
        "archive_checkpoint": checkpoint,
        "synced_at": synced_at,
        "message_index": index_status,
        "totals": {
            "created": total_created,
            "revised": total_revised,
            "unchanged": total_unchanged,
            "errors": total_errors
        },
        "items": items
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_platform_validates_scope_and_known_platforms() {
        let mut args = Map::new();
        assert_eq!(parse_platform(&args, None).unwrap(), vec!["wechat", "qq", "wecom"]);
        args.insert("platform".into(), json!("wechat"));
        assert_eq!(parse_platform(&args, None).unwrap(), vec!["wechat"]);
        args.insert("platform".into(), json!("telegram"));
        assert!(parse_platform(&args, None).is_err());

        let scope = AccountScope {
            platform: "qq".into(),
            account_id: "acct".into(),
        };
        args.insert("platform".into(), json!("qq"));
        assert_eq!(parse_platform(&args, Some(&scope)).unwrap(), vec!["qq"]);
        args.insert("platform".into(), json!("wechat"));
        assert!(parse_platform(&args, Some(&scope)).is_err());
    }

    #[test]
    fn acquire_platform_lock_rejects_reentrant_call_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let guard = acquire_platform_lock(dir.path(), "wechat").unwrap();
        assert!(matches!(
            acquire_platform_lock(dir.path(), "wechat"),
            Err(SyncLockError::Busy)
        ));
        drop(guard);
        assert!(acquire_platform_lock(dir.path(), "wechat").is_ok());
    }

    #[test]
    fn sync_sources_reports_unconfigured_and_missing_config_error() {
        let dir = tempfile::tempdir().unwrap();
        let live_dir = dir.path().join("live");
        fs::create_dir(&live_dir).unwrap();
        let events = EventStore::init(&live_dir).unwrap();
        let out = call(&Map::new(), &events, &LiveSyncConfig::default(), None, &Embeddings::Missing, true).unwrap();
        assert_eq!(out["totals"]["errors"], 0);
        assert_eq!(out["items"].as_array().unwrap().len(), 3);
        assert_eq!(out["items"][0]["status"], "unconfigured");

        let cfg = LiveSyncConfig {
            wechat_config: Some(dir.path().join("missing-wx.json")),
            ..Default::default()
        };
        let mut args = Map::new();
        args.insert("platform".into(), json!("wechat"));
        let err_out = call(&args, &events, &cfg, None, &Embeddings::Missing, true).unwrap();
        assert_eq!(err_out["totals"]["errors"], 1);
        assert_eq!(err_out["items"][0]["status"], "error");
        assert!(err_out["items"][0]["error"].as_str().unwrap().contains("read wechat config"));
    }
}
