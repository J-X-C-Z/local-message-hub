//! `search_moments` and bounded `get_moment_media` MCP tools.
//!
//! Both tools enforce an exact WeChat account. `search_moments` issues short-lived
//! opaque `/local-moment-media/<32>` references; local cache paths are never
//! returned unless the HTTP bridge explicitly requests private resolution.

use crate::{
    moments_local_sync::{self, legacy},
    plugins::{AccountScope, Permission, Plugin},
    store::Store,
};
use chrono::NaiveDate;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) const SEARCH: &str = "search_moments";
pub(crate) const MEDIA: &str = "get_moment_media";
pub(crate) const TOOLS: &[&str] = &[SEARCH, MEDIA];

const TOKEN_TTL_SECONDS: u64 = 900;
const MAX_TOKENS: usize = 4096;
const MAX_TOKENS_PER_QUERY: usize = 128;
const MAX_MEDIA_PER_POST: usize = 32;

struct TokenEntry {
    account_id: String,
    post_id: String,
    media_index: i64,
    expires_at: u64,
}

fn now_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn tokens() -> &'static Mutex<HashMap<String, TokenEntry>> {
    static TOKENS: OnceLock<Mutex<HashMap<String, TokenEntry>>> = OnceLock::new();
    TOKENS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn purge_tokens(now: u64) {
    if let Ok(mut guard) = tokens().lock() {
        guard.retain(|_, entry| entry.expires_at > now);
        if guard.len() > MAX_TOKENS {
            let overflow = guard.len().saturating_sub(MAX_TOKENS);
            let stale: Vec<String> = guard.keys().take(overflow).cloned().collect();
            for key in stale { guard.remove(&key); }
        }
    }
}

fn issue_token(account_id: &str, post_id: &str, media_index: i64) -> Option<String> {
    let now = now_seconds();
    purge_tokens(now);
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).ok()?;
    let token = hex::encode(random);
    let mut guard = tokens().lock().ok()?;
    if guard.len() >= MAX_TOKENS {
        let oldest = guard.iter().min_by_key(|(_, entry)| entry.expires_at)?.0.clone();
        guard.remove(&oldest);
    }
    guard.insert(token.clone(), TokenEntry {
        account_id: account_id.to_owned(), post_id: post_id.to_owned(),
        media_index, expires_at: now + TOKEN_TTL_SECONDS,
    });
    Some(token)
}

fn resolve_token(token: &str) -> std::result::Result<TokenEntry, &'static str> {
    let now = now_seconds();
    let mut guard = tokens().lock().map_err(|_| "Local query failed.")?;
    match guard.get(token) {
        Some(entry) if entry.expires_at > now => Ok(TokenEntry {
            account_id: entry.account_id.clone(), post_id: entry.post_id.clone(),
            media_index: entry.media_index, expires_at: entry.expires_at,
        }),
        Some(_) => { guard.remove(token); Err("Moment media link has expired.") }
        None => Err("Moment media link is invalid or expired."),
    }
}

pub(crate) fn permitted(plugin: &Plugin) -> bool {
    plugin.permissions.contains(&Permission::MomentsMcpRead)
}

fn prop_text(props: &mut Map<String, Value>, name: &str, min: usize, max: usize) {
    props.insert(name.into(), json!({"type":"string","minLength":min,"maxLength":max}));
}

fn prop_int(props: &mut Map<String, Value>, name: &str, min: i64, max: i64) {
    props.insert(name.into(), json!({"type":"integer","minimum":min,"maximum":max}));
}

fn tool(name: &str, description: &str, props: Map<String, Value>, annotated: bool) -> Value {
    let mut value = json!({
        "name": name, "description": description,
        "inputSchema": {
            "type": "object", "additionalProperties": false, "required": [],
            "properties": props
        }
    });
    if annotated {
        value["annotations"] = json!({
            "readOnlyHint": true, "destructiveHint": false,
            "idempotentHint": true, "openWorldHint": false
        });
    }
    value
}

pub(crate) fn definition(name: &str, annotated: bool, scope: Option<&AccountScope>) -> Option<Value> {
    let mut props = Map::new();
    match name {
        SEARCH => {
            prop_text(&mut props, "query", 0, 1000);
            prop_text(&mut props, "username", 0, 256);
            prop_text(&mut props, "start", 0, 10);
            prop_text(&mut props, "end", 0, 10);
            prop_int(&mut props, "limit", 1, 100);
            prop_int(&mut props, "offset", 0, 1_000_000);
            prop_text(&mut props, "platform", 1, 16);
            props.insert("platform".into(), json!({"type":"string","enum":["wechat"]}));
            prop_text(&mut props, "account_id", 1, 256);
            if let Some(scope) = scope {
                props.insert("platform".into(), json!({"type":"string","const":scope.platform}));
                props.insert("account_id".into(), json!({"type":"string","const":scope.account_id}));
            }
            Some(tool(
                SEARCH,
                "Search synced local WeChat Moments catalog by author, text and date. Returns metadata and short-lived local media references; never fetches remote media.",
                props, annotated,
            ))
        }
        MEDIA => {
            prop_text(&mut props, "media_url", 1, 128);
            props.insert("platform".into(), json!({"type":"string","enum":["wechat"]}));
            prop_text(&mut props, "account_id", 1, 256);
            prop_text(&mut props, "post_id", 1, 256);
            prop_int(&mut props, "media_index", 0, (MAX_MEDIA_PER_POST - 1) as i64);
            if let Some(scope) = scope {
                props.insert("platform".into(), json!({"type":"string","const":scope.platform}));
                props.insert("account_id".into(), json!({"type":"string","const":scope.account_id}));
            }
            Some(tool(
                MEDIA,
                "Resolve one explicitly requested locally cached WeChat Moments image or video (bounded to 8 MiB). Use a media_url returned by search_moments or exact account_id, post_id and media_index. Arbitrary paths and remote URLs are rejected.",
                props, annotated,
            ))
        }
        _ => None,
    }
}

fn only(args: &Map<String, Value>, allowed: &[&str]) -> std::result::Result<(), &'static str> {
    if args.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err("Unknown tool argument.");
    }
    Ok(())
}

fn opt_text<'a>(args: &'a Map<String, Value>, name: &str, max: usize)
    -> std::result::Result<Option<&'a str>, &'static str>
{
    match args.get(name) {
        None => Ok(None),
        Some(Value::String(value)) if value.len() <= max && value.trim() == value
            && !value.contains('\0') => Ok(Some(value)),
        _ => Err("Invalid tool argument type, length or range."),
    }
}

fn opt_int(args: &Map<String, Value>, name: &str, min: i64, max: i64, default: i64)
    -> std::result::Result<i64, &'static str>
{
    match args.get(name) {
        None => Ok(default),
        Some(value) => value.as_i64().filter(|v| (min..=max).contains(v))
            .ok_or("Invalid tool argument type, length or range."),
    }
}

fn date_bound(raw: Option<&str>, end: bool) -> std::result::Result<i64, &'static str> {
    let Some(raw) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(if end { 253_402_300_799 } else { 0 });
    };
    if raw.len() == 10 && raw.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        let date = NaiveDate::parse_from_str(raw, "%Y-%m-%d").map_err(|_| "Invalid Moments date.")?;
        let midnight = date.and_hms_opt(0, 0, 0).ok_or("Invalid Moments date.")?.and_utc().timestamp();
        return Ok(if end { midnight + 86_399 } else { midnight });
    }
    Err("Invalid Moments date.")
}

fn scope_account(args: &Map<String, Value>, scope: Option<&AccountScope>)
    -> std::result::Result<String, &'static str>
{
    if let Some(scope) = scope {
        if scope.platform != "wechat" { return Err("Invalid or ungranted account scope."); }
        if args.get("platform").and_then(Value::as_str).is_some_and(|p| p != scope.platform)
            || args.get("account_id").and_then(Value::as_str).is_some_and(|a| a != scope.account_id)
        {
            return Err("Invalid or ungranted account scope.");
        }
        return Ok(scope.account_id.clone());
    }
    if let Some(platform) = args.get("platform") {
        if platform.as_str() != Some("wechat") {
            return Err("Invalid or ungranted account scope.");
        }
    }
    let Some(account) = args.get("account_id").and_then(Value::as_str)
        .filter(|v| !v.is_empty() && v.len() <= 256 && v.trim() == *v) else {
        return Err("account_id is required for Moments access.");
    };
    Ok(account.to_owned())
}

fn search_moments(args: &Map<String, Value>, store: &Store, scope: Option<&AccountScope>)
    -> std::result::Result<Value, &'static str>
{
    only(args, &["query", "account_id", "username", "start", "end", "limit", "offset", "platform"])?;
    let account = if scope.is_none() && !args.contains_key("account_id") {
        let db = store.analytics_connection().map_err(|_| "Local query failed.")?;
        let accounts = legacy::catalog_accounts(&db);
        if accounts.len() == 1 {
            accounts[0].clone()
        } else {
            return Err("account_id is required for Moments access.");
        }
    } else {
        scope_account(args, scope)?
    };
    let query = opt_text(args, "query", 1000)?.unwrap_or("");
    let username = opt_text(args, "username", 256)?;
    let start = date_bound(opt_text(args, "start", 10)?, false)?;
    let end = date_bound(opt_text(args, "end", 10)?, true)?;
    if start > end { return Err("Invalid Moments date range."); }
    let limit = opt_int(args, "limit", 1, 100, 20)? as u32;
    let offset = opt_int(args, "offset", 0, 1_000_000, 0)? as u32;
    let mut page = legacy::search_catalog(store, &account, username, query, start, end, limit, offset)?;
    let mut issued = 0usize;
    if let Some(items) = page.get_mut("items").and_then(Value::as_array_mut) {
        for item in items {
            let Some(post_id) = item.get("id").and_then(Value::as_str).map(str::to_owned) else { continue; };
            let Some(media) = item.get_mut("media").and_then(Value::as_array_mut) else { continue; };
            for entry in media {
                let Some(object) = entry.as_object_mut() else { continue; };
                let available = object.get("local_available").and_then(Value::as_bool).unwrap_or(false);
                let index = object.get("media_index").and_then(Value::as_i64).unwrap_or(-1);
                if !available || !(0..MAX_MEDIA_PER_POST as i64).contains(&index) { continue; }
                if issued >= MAX_TOKENS_PER_QUERY { break; }
                if let Some(token) = issue_token(&account, &post_id, index) {
                    object.insert("media_url".into(), json!(format!("/local-moment-media/{token}")));
                    issued += 1;
                }
            }
        }
    }
    Ok(page)
}

fn private_media_enabled() -> bool {
    std::env::var("LMH_RS_MEDIA_PRIVATE").ok().as_deref() == Some("1")
}

fn get_moment_media(args: &Map<String, Value>, store: &Store, scope: Option<&AccountScope>)
    -> std::result::Result<Value, &'static str>
{
    only(args, &["media_url", "platform", "account_id", "post_id", "media_index"])?;
    if let Some(platform) = args.get("platform").and_then(Value::as_str) {
        if platform != "wechat" { return Err("Invalid or ungranted account scope."); }
    }
    let requested_account = args.get("account_id").and_then(Value::as_str);
    if let Some(scope) = scope {
        if scope.platform != "wechat"
            || requested_account.is_some_and(|account| account != scope.account_id)
        {
            return Err("Invalid or ungranted account scope.");
        }
    }
    let (account_id, post_id, media_index) = if let Some(media_url) = opt_text(args, "media_url", 128)? {
        if args.contains_key("post_id") || args.contains_key("media_index") {
            return Err("Use either media_url or post_id/media_index, not both.");
        }
        let token = media_url.strip_prefix("/local-moment-media/")
            .filter(|token| token.len() == 32 && token.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
            .ok_or("Invalid Moments media_url.")?;
        let entry = resolve_token(token)?;
        if scope.is_some_and(|scope| scope.account_id != entry.account_id)
            || requested_account.is_some_and(|account| account != entry.account_id)
        {
            return Err("Invalid or ungranted account scope.");
        }
        (entry.account_id, entry.post_id, entry.media_index)
    } else {
        let account_id = scope.map(|s| s.account_id.clone())
            .or_else(|| requested_account.filter(|v| !v.is_empty() && v.len() <= 256).map(str::to_owned))
            .ok_or("account_id is required for Moments access.")?;
        let post_id = opt_text(args, "post_id", 256)?.filter(|v| !v.is_empty())
            .ok_or("post_id or media_url is required.")?;
        let media_index = opt_int(args, "media_index", 0, (MAX_MEDIA_PER_POST - 1) as i64, 0)?;
        (account_id, post_id.to_owned(), media_index)
    };
    let Some((catalog_media, cache_root)) = legacy::load_media(store, &account_id, &post_id, media_index)? else {
        return Err("Moment media was not found.");
    };
    let Some((path, mime, kind, size)) = moments_local_sync::resolve_cached_media(&cache_root, &catalog_media) else {
        return Err("Moment media is unavailable in the local cache.");
    };
    let media = json!({
        "kind": kind, "available": true, "mime_type": mime, "size": size
    });
    let mut item = json!({
        "id": format!("{post_id}:{media_index}"),
        "message_id": format!("{post_id}:{media_index}"),
        "post_id": post_id,
        "media_index": media_index,
        "type": kind,
        "media": media,
    });
    if private_media_enabled() {
        item["_media_url"] = json!(path.to_string_lossy());
        item["_extra"] = json!({"local_path": path.to_string_lossy()});
    }
    Ok(json!({"items": [item], "total": 1, "tool": MEDIA}))
}

pub(crate) fn call(
    name: &str,
    args: &Map<String, Value>,
    store: &Store,
    scope: Option<&AccountScope>,
) -> std::result::Result<Value, &'static str> {
    match name {
        SEARCH => search_moments(args, store, scope),
        MEDIA => get_moment_media(args, store, scope),
        _ => Err("Unknown or ungranted tool."),
    }
}

// Keep unused imports honest for future bounded cache helpers.
#[allow(dead_code)]
fn _bounded_media_indexes(media: &[Value]) -> BTreeSet<i64> {
    media.iter().filter_map(|value| value.get("media_index").and_then(Value::as_i64))
        .filter(|index| (0..MAX_MEDIA_PER_POST as i64).contains(index)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventStore;
    use crate::store::Store;
    use std::fs;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        fs::create_dir(&live).unwrap();
        let events = EventStore::init(&live).unwrap();
        let store = Store::open_live(events).unwrap();
        (dir, store)
    }

    #[test]
    fn definitions_are_strict_and_include_exact_scope() {
        let scope = AccountScope { platform: "wechat".into(), account_id: "wxid_owner".into() };
        for name in TOOLS {
            let value = definition(name, true, Some(&scope)).unwrap();
            assert_eq!(value["inputSchema"]["additionalProperties"], false);
            assert_eq!(value["inputSchema"]["properties"]["platform"]["const"], "wechat");
            assert_eq!(value["inputSchema"]["properties"]["account_id"]["const"], "wxid_owner");
            assert_eq!(value["annotations"]["readOnlyHint"], true);
        }
    }

    #[test]
    fn unknown_fields_and_cross_account_requests_are_rejected() {
        let (_dir, store) = store();
        let scope = AccountScope { platform: "wechat".into(), account_id: "wxid_owner".into() };
        let mut args = Map::new();
        args.insert("query".into(), json!("hello"));
        args.insert("unknown".into(), json!(true));
        assert_eq!(call(SEARCH, &args, &store, Some(&scope)), Err("Unknown tool argument."));

        let mut args = Map::new();
        args.insert("account_id".into(), json!("wxid_other"));
        assert_eq!(call(SEARCH, &args, &store, Some(&scope)), Err("Invalid or ungranted account scope."));

        let mut args = Map::new();
        args.insert("platform".into(), json!("qq"));
        args.insert("post_id".into(), json!("p1"));
        assert_eq!(call(MEDIA, &args, &store, None), Err("Invalid or ungranted account scope."));
    }

    #[test]
    fn expired_or_cross_account_media_tokens_are_rejected() {
        let (_dir, store) = store();
        let scope = AccountScope { platform: "wechat".into(), account_id: "wxid_owner".into() };
        let token = issue_token("wxid_owner", "p1", 0).unwrap();
        assert_eq!(token.len(), 32);
        let mut args = Map::new();
        let url = format!("/local-moment-media/{token}");
        args.insert("media_url".into(), json!(url));
        // Token is valid, but this fake post has no cached media; scope passes.
        assert_eq!(call(MEDIA, &args, &store, Some(&scope)), Err("Moment media was not found."));

        let other = issue_token("wxid_other", "p1", 0).unwrap();
        let mut args = Map::new();
        args.insert("media_url".into(), json!(format!("/local-moment-media/{other}")));
        assert_eq!(call(MEDIA, &args, &store, Some(&scope)), Err("Invalid or ungranted account scope."));

        let expired = "a".repeat(32);
        tokens().lock().unwrap().insert(expired.clone(), TokenEntry {
            account_id: "wxid_owner".into(), post_id: "p1".into(),
            media_index: 0, expires_at: 1,
        });
        let mut args = Map::new();
        args.insert("media_url".into(), json!(format!("/local-moment-media/{expired}")));
        assert_eq!(call(MEDIA, &args, &store, Some(&scope)), Err("Moment media link has expired."));
    }
}
