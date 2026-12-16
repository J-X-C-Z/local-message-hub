//! Read-only preview/commit of legacy `moments_posts` / `moments_media` rows
//! and read-only catalog queries for the Moments MCP tools.

use super::*;
use crate::store::Store;
use rusqlite::{OpenFlags, TransactionBehavior, params};
use std::collections::HashMap;

const MAX_LEGACY_PAYLOAD: usize = 1024 * 1024;

#[derive(Debug, Serialize)]
pub struct Preview {
    pub confirmation: String,
    pub posts: usize,
    pub media: usize,
    pub account_id: String,
}

#[derive(Debug, Serialize)]
pub struct Receipt {
    pub confirmation: String,
    pub posts_created: usize,
    pub media_created: usize,
    pub unchanged: usize,
    pub account_id: String,
}

struct LegacyPlan {
    account_id: String,
    confirmation: String,
    posts: Vec<LegacyPost>,
}

struct LegacyPost {
    parsed: ParsedPost,
    media: Vec<LegacyMedia>,
    source_hash: String,
}

struct LegacyMedia {
    kind: String,
    payload_json: String,
    cache_keys: Vec<String>,
}

#[derive(Deserialize)]
struct RawPostPayload {
    #[serde(default)]
    nickname: Option<String>,
    #[serde(rename = "createTime", default)]
    create_time: Option<i64>,
    #[serde(rename = "contentDesc", default)]
    content_desc: Option<String>,
    #[serde(rename = "type", default)]
    post_type: Option<i64>,
    #[serde(default)]
    likes: Option<Value>,
    #[serde(default)]
    comments: Option<Value>,
    #[serde(default)]
    location: Option<Value>,
}

fn open_legacy(source: &Path) -> Result<Connection> {
    let meta = fs::symlink_metadata(source).map_err(|_| Error::Source)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() { return Err(Error::Source); }
    let conn = Connection::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ).map_err(|_| Error::Source)?;
    conn.pragma_update(None, "query_only", "ON").map_err(|_| Error::Source)?;
    conn.busy_timeout(std::time::Duration::from_secs(2)).map_err(|_| Error::Source)?;
    Ok(conn)
}

fn legacy_table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
        [table], |_| Ok(()),
    ).optional().ok().flatten().is_some()
}

fn sanitize_location(value: Option<Value>) -> Value {
    let Some(Value::Object(object)) = value else { return json!({}); };
    let mut out = Map::new();
    for key in ["city", "country", "poiName", "poiAddress", "poiAddressName", "label"] {
        if let Some(Value::String(text)) = object.get(key) {
            if text.len() <= 512 { out.insert(key.into(), json!(text)); }
        }
    }
    for key in ["latitude", "longitude"] {
        if let Some(Value::Number(number)) = object.get(key) {
            if number.as_f64().is_some_and(f64::is_finite) {
                out.insert(key.into(), json!(number));
            }
        }
    }
    Value::Object(out)
}

fn sanitize_likes(value: Option<Value>) -> Value {
    let Some(Value::Array(items)) = value else { return json!([]); };
    let out: Vec<Value> = items.into_iter().take(MAX_LIKES)
        .filter_map(|item| item.as_str().filter(|s| s.len() <= 256).map(|s| json!(s)))
        .collect();
    Value::Array(out)
}

fn sanitize_comments(value: Option<Value>) -> Value {
    let Some(Value::Array(items)) = value else { return json!([]); };
    let mut out = Vec::new();
    for item in items.into_iter().take(MAX_COMMENTS) {
        let Some(obj) = item.as_object() else { continue; };
        let text = |key: &str, max: usize| -> String {
            obj.get(key).and_then(Value::as_str).filter(|v| v.len() <= max)
                .unwrap_or("").to_owned()
        };
        let content = text("content", 32 * 1024);
        let nickname = text("nickname", 512);
        if content.is_empty() && nickname.is_empty() { continue; }
        out.push(json!({
            "id": text("id", 256),
            "nickname": nickname,
            "username": text("username", 256),
            "content": content,
            "refCommentId": text("refCommentId", 256),
        }));
    }
    Value::Array(out)
}

fn sanitize_live_photo(value: Option<&Value>) -> Option<MediaPayload> {
    let obj = value?.as_object()?;
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("video");
    if !matches!(kind, "video" | "image") { return None; }
    Some(MediaPayload {
        kind: kind.to_owned(),
        mime_type: obj.get("mime_type").and_then(Value::as_str)
            .filter(|v| v.len() <= 128).map(str::to_owned),
        local_available: obj.get("local_available").and_then(Value::as_bool).unwrap_or(false),
        live_photo: None,
    })
}

fn sanitize_legacy_media(payload: &str, cache_locator: Option<&str>) -> Result<LegacyMedia> {
    if payload.len() > MAX_LEGACY_PAYLOAD { return Err(Error::Input); }
    let value: Value = serde_json::from_str(payload).map_err(|_| Error::Input)?;
    let obj = value.as_object().ok_or(Error::Input)?;
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("image");
    let kind = if kind == "video" { "video" } else { "image" };
    let mime_type = obj.get("mime_type").and_then(Value::as_str)
        .filter(|v| v.len() <= 128 && v.bytes().all(|b| b.is_ascii_graphic() || b == b'/'))
        .map(str::to_owned);
    let live_photo = sanitize_live_photo(obj.get("livePhoto"));
    let locator = cache_locator.filter(|value| validate_cache_locator(value))
        .map(|value| value.to_ascii_lowercase());
    let public = MediaPayload {
        kind: kind.into(),
        mime_type: mime_type.clone(),
        local_available: obj.get("local_available").and_then(Value::as_bool).unwrap_or(false),
        live_photo: live_photo.clone().map(Box::new),
    };
    let mut payload_map = serde_json::to_value(&public).map_err(|_| Error::Storage)?;
    let mut cache_keys = Vec::new();
    if let Some(locator) = locator {
        cache_keys.push(locator.trim_end_matches(match kind {
            "video" => ".mp4",
            _ => ".jpg",
        }).to_owned());
        // Only a safe single file name is retained as an internal cache hint.
        if let Some(object) = payload_map.as_object_mut() {
            object.insert("cache_locator".into(), json!(locator));
        }
        cache_keys.retain(|key| key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    Ok(LegacyMedia {
        kind: kind.into(),
        payload_json: payload_map.to_string(),
        cache_keys,
    })
}

fn build_plan(source: &Path, store: &EventStore, destination_account: &str) -> Result<LegacyPlan> {
    if !id(destination_account, 256) { return Err(Error::Input); }
    let conn = open_legacy(source)?;
    if !legacy_table_exists(&conn, "moments_posts") || !legacy_table_exists(&conn, "moments_media") {
        return Err(Error::Schema);
    }
    let accounts: Vec<String> = {
        let mut stmt = conn.prepare("SELECT DISTINCT account_id FROM moments_posts ORDER BY account_id")?;
        stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if accounts.len() > 1 { return Err(Error::Conflict); }
    let mut post_rows = Vec::new();
    let mut total_bytes = 0usize;
    {
        let mut stmt = conn.prepare(
            "SELECT account_id,id,timestamp,username,payload FROM moments_posts
             ORDER BY account_id COLLATE BINARY,id COLLATE BINARY LIMIT ?",
        )?;
        let mut rows = stmt.query([(MAX_LEGACY_POSTS + 1) as i64])?;
        while let Some(row) = rows.next()? {
            if post_rows.len() >= MAX_LEGACY_POSTS { return Err(Error::Conflict); }
            let payload: String = row.get(4)?;
            total_bytes = total_bytes.saturating_add(payload.len());
            if total_bytes > MAX_SCAN_BYTES { return Err(Error::Conflict); }
            post_rows.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                payload,
            ));
        }
    }
    let mut media_rows: HashMap<(String, String), Vec<(i64, String, Option<String>)>> = HashMap::new();
    let mut media_total = 0usize;
    {
        let mut stmt = conn.prepare(
            "SELECT account_id,post_id,ordinal,payload,cache_locator FROM moments_media
             ORDER BY account_id COLLATE BINARY,post_id COLLATE BINARY,ordinal LIMIT ?",
        )?;
        let mut rows = stmt.query([(MAX_LEGACY_MEDIA + 1) as i64])?;
        while let Some(row) = rows.next()? {
            if media_total >= MAX_LEGACY_MEDIA { return Err(Error::Conflict); }
            media_total += 1;
            let account: String = row.get(0)?;
            let post_id: String = row.get(1)?;
            let ordinal: i64 = row.get(2)?;
            let payload: String = row.get(3)?;
            let locator: Option<String> = row.get(4)?;
            if !(0..MAX_MEDIA_PER_POST as i64).contains(&ordinal) { return Err(Error::Input); }
            media_rows.entry((account, post_id)).or_default().push((ordinal, payload, locator));
        }
    }
    let mut hash = Sha256::new();
    hash.update(b"moments-legacy-plan-v1\0");
    hash.update(store.archive_id().as_bytes());
    hash.update(destination_account.as_bytes());
    hash.update([0]);
    let mut posts = Vec::with_capacity(post_rows.len());
    for (legacy_account, post_id, timestamp, username, payload) in post_rows {
        if !id(&post_id, 256) { return Err(Error::Input); }
        if payload.len() > MAX_LEGACY_PAYLOAD { return Err(Error::Input); }
        let parsed_payload: RawPostPayload = serde_json::from_str(&payload).map_err(|_| Error::Input)?;
        let mut text = parsed_payload.content_desc.unwrap_or_default();
        if text.len() > MAX_POST_TEXT { text.truncate(MAX_POST_TEXT); }
        if !safe_text(&text, MAX_POST_TEXT) { return Err(Error::Input); }
        let author_raw = username.trim();
        if author_raw.len() > 256 || author_raw.chars().any(char::is_control) { return Err(Error::Input); }
        let nickname = parsed_payload.nickname.unwrap_or_default();
        if nickname.len() > 512 || nickname.chars().any(char::is_control) { return Err(Error::Input); }
        let created_at = if timestamp > 0 { timestamp } else { parsed_payload.create_time.unwrap_or(0) };
        if created_at < 0 { return Err(Error::Input); }
        let mut rows = media_rows.remove(&(legacy_account, post_id.clone())).unwrap_or_default();
        rows.sort_by_key(|row| row.0);
        let mut media = Vec::new();
        for (ordinal, media_payload, locator) in rows {
            if ordinal as usize != media.len() { break; }
            let clean = sanitize_legacy_media(&media_payload, locator.as_deref())?;
            media.push(clean);
        }
        if media.len() > MAX_MEDIA_PER_POST { return Err(Error::Input); }
        let parsed_post = ParsedPost {
            id: post_id.clone(), author_id: author_raw.to_owned(), nickname: nickname.clone(),
            created_at, text: text.clone(), post_type: parsed_payload.post_type.unwrap_or(0),
            location: sanitize_location(parsed_payload.location),
            likes: sanitize_likes(parsed_payload.likes),
            comments: sanitize_comments(parsed_payload.comments),
            media: Vec::new(),
        };
        let source_hash = {
            let payloads: Vec<String> = media.iter().map(|m| m.payload_json.clone()).collect();
            let keys: Vec<String> = media.iter().flat_map(|m| m.cache_keys.clone()).collect();
            post_source_hash(&parsed_post, &payloads, &keys)
        };
        let canonical = json!([
            post_id, timestamp, username, text, created_at, parsed_payload.post_type.unwrap_or(0),
            sha256_hex(payload.as_bytes()), media.len(),
        ]);
        hash.update(serde_json::to_vec(&canonical).map_err(|_| Error::Input)?);
        for item in &media {
            hash.update(serde_json::to_vec(&(&item.kind, &item.payload_json, &item.cache_keys))
                .map_err(|_| Error::Input)?);
        }
        hash.update([0]);
        posts.push(LegacyPost {
            parsed: parsed_post,
            media,
            source_hash,
        });
    }
    if !media_rows.is_empty() { return Err(Error::Input); }
    let confirmation = hex::encode(hash.finalize());
    Ok(LegacyPlan { account_id: destination_account.to_owned(), confirmation, posts })
}

pub fn preview_legacy(source: &Path, directory: &Path, account: &str) -> Result<Preview> {
    let store = EventStore::open(directory).map_err(|_| Error::Archive)?;
    let mut conn = store.read_connection().map_err(|_| Error::Archive)?;
    let tx = conn.transaction().map_err(|_| Error::Archive)?;
    store.verify_connection(&tx).map_err(|_| Error::Archive)?;
    let plan = build_plan(source, &store, account)?;
    let media: usize = plan.posts.iter().map(|p| p.media.len()).sum();
    Ok(Preview {
        confirmation: plan.confirmation, posts: plan.posts.len(), media,
        account_id: plan.account_id,
    })
}

pub fn commit_legacy(source: &Path, directory: &Path, account: &str, confirmation: &str)
    -> Result<Receipt>
{
    if confirmation.len() != 64 || !confirmation.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Input);
    }
    let store = EventStore::open(directory).map_err(|_| Error::Archive)?;
    let plan = build_plan(source, &store, account)?;
    if plan.confirmation != confirmation { return Err(Error::Input); }
    let mut db = store.write_connection().map_err(|_| Error::Archive)?;
    ensure_schema(&db)?;
    store.verify_connection(&db).map_err(|_| Error::Archive)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|_| Error::Archive)?;
    let mut receipt = Receipt {
        confirmation: confirmation.to_owned(), posts_created: 0, media_created: 0,
        unchanged: 0, account_id: plan.account_id.clone(),
    };
    for post in &plan.posts {
        let existing: Option<String> = tx.query_row(
            "SELECT source_hash FROM native_moments_v1 WHERE account_id=? AND post_id=?",
            (&plan.account_id, &post.parsed.id), |r| r.get(0),
        ).optional()?;
        match existing {
            Some(hash) if hash == post.source_hash => { receipt.unchanged += 1; }
            Some(_) => return Err(Error::Conflict),
            None => {
                let folded = search_folded(&post.parsed);
                tx.execute(
                    "INSERT INTO native_moments_v1
                     (account_id,post_id,author_id,nickname,created_at,text,folded_text,post_type,
                      location_json,likes_json,comments_json,media_count,source_hash,updated_at)
                     VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                    (
                        &plan.account_id, &post.parsed.id, &post.parsed.author_id,
                        &post.parsed.nickname, post.parsed.created_at, &post.parsed.text, &folded,
                        post.parsed.post_type, post.parsed.location.to_string(),
                        post.parsed.likes.to_string(), post.parsed.comments.to_string(),
                        post.media.len() as i64, &post.source_hash, now_seconds(),
                    ),
                )?;
                for (index, media) in post.media.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO native_moments_media_v1
                         (account_id,post_id,media_index,media_type,payload_json,cache_keys_json)
                         VALUES(?,?,?,?,?,?)",
                        (
                            &plan.account_id, &post.parsed.id, index as i64, &media.kind,
                            &media.payload_json,
                            serde_json::to_string(&media.cache_keys).unwrap_or_else(|_| "[]".into()),
                        ),
                    )?;
                    receipt.media_created += 1;
                }
                receipt.posts_created += 1;
            }
        }
    }
    tx.execute(
        "INSERT INTO native_moments_legacy_receipts_v1
         (account_id,confirmation,posts_created,media_created,unchanged,created_at)
         VALUES(?,?,?,?,?,?)
         ON CONFLICT(account_id,confirmation) DO UPDATE SET
           posts_created=excluded.posts_created, media_created=excluded.media_created,
           unchanged=excluded.unchanged, created_at=excluded.created_at",
        (&plan.account_id, confirmation, receipt.posts_created as i64,
         receipt.media_created as i64, receipt.unchanged as i64, now_seconds()),
    )?;
    tx.commit()?;
    Ok(receipt)
}

// -------------------------------------------------------------------------
// Read-only catalog queries.
// -------------------------------------------------------------------------

pub(crate) fn catalog_accounts(db: &Connection) -> Vec<String> {
    if !table_exists(db, "native_moments_v1") { return Vec::new(); }
    let Ok(mut stmt) = db.prepare(
        "SELECT account_id FROM native_moments_sync_v1
         UNION SELECT DISTINCT account_id FROM native_moments_v1 ORDER BY 1 LIMIT 64",
    ) else { return Vec::new(); };
    stmt.query_map([], |r| r.get(0)).map(|rows| rows.flatten().collect()).unwrap_or_default()
}

pub(crate) fn search_catalog(store: &Store, account_id: &str, author: Option<&str>,
    keyword: &str, start: i64, end: i64, limit: u32, offset: u32) -> std::result::Result<Value, &'static str>
{
    if !id(account_id, 256) { return Err("Invalid Moments query."); }
    let author = author.unwrap_or("").trim();
    if author.len() > 256 || author.chars().any(char::is_control) {
        return Err("Invalid Moments query.");
    }
    let keyword = keyword.trim().to_lowercase();
    if keyword.len() > 1000 { return Err("Invalid Moments query."); }
    let limit = limit.clamp(1, 100);
    let offset = offset.min(1_000_000);
    let db = store.analytics_connection().map_err(|_| "Local query failed.")?;
    if !table_exists(&db, "native_moments_v1") {
        return Ok(json!({
            "available": false, "reason": "moments_catalog_unavailable",
            "items": [], "total": 0, "has_more": false, "truncated": false
        }));
    }
    let where_sql = "WHERE account_id=?1 AND (?2='' OR author_id=?2)
        AND (?3='' OR instr(folded_text,?3)>0) AND created_at>=?4 AND created_at<=?5";
    let total: i64 = db.query_row(
        &format!("SELECT count(*) FROM native_moments_v1 {where_sql}"),
        params![account_id, author, keyword, start, end], |r| r.get(0),
    ).map_err(|_| "Local query failed.")?;
    let cache_root = cache_root_for(&db, account_id);
    let mut items = Vec::new();
    {
        let sql = format!(
            "SELECT post_id,author_id,nickname,created_at,text,post_type,location_json,
                    likes_json,comments_json FROM native_moments_v1 {where_sql}
             ORDER BY created_at DESC,post_id COLLATE BINARY LIMIT ?6 OFFSET ?7"
        );
        let mut stmt = db.prepare(&sql).map_err(|_| "Local query failed.")?;
        let rows = stmt.query_map(
            params![account_id, author, keyword, start, end, limit as i64, offset as i64],
            |r| Ok((
                r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?, r.get::<_, String>(7)?, r.get::<_, String>(8)?,
            )),
        ).map_err(|_| "Local query failed.")?;
        for row in rows {
            let (post_id, author_id, nickname, created_at, text, post_type,
                location_json, likes_json, comments_json) = row.map_err(|_| "Local query failed.")?;
            let mut media = Vec::new();
            {
                let mut media_stmt = db.prepare(
                    "SELECT media_index,media_type,payload_json,cache_keys_json
                     FROM native_moments_media_v1 WHERE account_id=? AND post_id=?
                     ORDER BY media_index LIMIT 32",
                ).map_err(|_| "Local query failed.")?;
                let media_rows = media_stmt.query_map((account_id, &post_id), |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?, r.get::<_, String>(3)?))
                }).map_err(|_| "Local query failed.")?;
                for media_row in media_rows {
                    let (index, kind, payload_json, keys_json) = media_row.map_err(|_| "Local query failed.")?;
                    let mut payload: Value = serde_json::from_str(&payload_json).unwrap_or_else(|_| json!({"type": kind}));
                    let cache_keys: Vec<String> = serde_json::from_str(&keys_json).unwrap_or_default();
                    if let Some(object) = payload.as_object_mut() {
                        // Internal cache hints never leave the Rust process.
                        object.remove("cache_locator");
                        object.remove("cacheLocator");
                        object.insert("media_index".into(), json!(index));
                        object.insert("local_available".into(), json!(false));
                        object.remove("mime_type");
                        object.remove("size");
                    }
                    let catalog_media = CatalogMedia {
                        index, kind: kind.clone(), payload: payload.clone(), cache_keys,
                    };
                    if let Some((_, mime, resolved_kind, size)) = resolve_cached_media(&cache_root, &catalog_media) {
                        if let Some(object) = payload.as_object_mut() {
                            object.insert("type".into(), json!(resolved_kind));
                            object.insert("local_available".into(), json!(true));
                            object.insert("mime_type".into(), json!(mime));
                            object.insert("size".into(), json!(size));
                        }
                    }
                    media.push(payload);
                }
            }
            items.push(json!({
                "id": post_id, "tid": post_id, "username": author_id, "nickname": nickname,
                "createTime": created_at, "contentDesc": text, "type": post_type,
                "media": media,
                "likes": serde_json::from_str::<Value>(&likes_json).unwrap_or_else(|_| json!([])),
                "comments": serde_json::from_str::<Value>(&comments_json).unwrap_or_else(|_| json!([])),
                "location": serde_json::from_str::<Value>(&location_json).unwrap_or_else(|_| json!({})),
            }));
        }
    }
    let fetched = offset as i64 + items.len() as i64;
    Ok(json!({
        "available": true, "account_id": account_id, "items": items, "total": total,
        "has_more": fetched < total, "truncated": false
    }))
}

pub(crate) fn load_media(store: &Store, account_id: &str, post_id: &str, media_index: i64)
    -> std::result::Result<Option<(CatalogMedia, PathBuf)>, &'static str>
{
    if !id(account_id, 256) || !id(post_id, 256) || !(0..MAX_MEDIA_PER_POST as i64).contains(&media_index) {
        return Err("Invalid Moments media query.");
    }
    let db = store.analytics_connection().map_err(|_| "Local query failed.")?;
    if !table_exists(&db, "native_moments_media_v1") { return Ok(None); }
    let row = db.query_row(
        "SELECT media_type,payload_json,cache_keys_json FROM native_moments_media_v1
         WHERE account_id=? AND post_id=? AND media_index=?",
        (account_id, post_id, media_index),
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
    ).optional().map_err(|_| "Local query failed.")?;
    Ok(row.map(|(kind, payload_json, keys_json)| {
        let payload: Value = serde_json::from_str(&payload_json).unwrap_or_else(|_| json!({"type": kind}));
        let cache_keys: Vec<String> = serde_json::from_str(&keys_json).unwrap_or_default();
        let cache_root = cache_root_for(&db, account_id);
        (CatalogMedia { index: media_index, kind, payload, cache_keys }, cache_root)
    }))
}
