//! Remaining non-Moments MCP compatibility tools over the native archive.
//! Every handler validates an exact allowlist, bounds rows/bytes and never
//! performs network requests or mutates provider/client state.
use crate::{
    annual_report, campus, campus_catalog, chat_analytics, events::EventStore, import_jobs,
    pair_report,
    plugins::{AccountScope, Permission, Plugin},
    relationship,
    store::{ContextQuery, Store, StoreError},
};
use chrono::NaiveDate;
use regex::{Regex, bytes::Regex as BytesRegex};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    fs::File,
    io::{Cursor, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::OnceLock,
};

const MAX_ROWS: i64 = 200_000;
const MAX_ACCOUNTS: usize = 1_000;
const MAX_HTML_BYTES: usize = 4 * 1024 * 1024;
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CACHE_KEY_BYTES: usize = 8_192;
const EXACT_PLATFORMS: &[&str] = &["wechat", "wecom", "qq", "telegram", "email"];

pub(crate) const TOOLS: &[&str] = &[
    "list_accounts",
    "list_sources",
    "get_source_status",
    "get_message",
    "get_quoted_message_context",
    "list_group_members",
    "get_wechat_article_full_text",
    "list_imports",
    "get_import_status",
    "list_campus_sources",
    "get_campus_briefing",
    "get_campus_information",
    "search_campus_information",
    "get_annual_report",
    "get_pair_report",
    "get_relationship_timeline",
    "get_relationship_achievements",
    "list_relationship_footprint",
    "list_private_chat_profiles",
    "list_group_chat_profiles",
];

pub(crate) fn permitted(name: &str, plugin: &Plugin) -> bool {
    match name {
        "get_source_status" => {
            plugin.permissions.contains(&Permission::McpSources)
                && plugin.permissions.contains(&Permission::Messages)
        }
        "list_accounts"
        | "list_sources"
        | "get_message"
        | "get_quoted_message_context"
        | "list_group_members" => plugin.permissions.contains(&Permission::Messages),
        "get_wechat_article_full_text"
        | "list_campus_sources"
        | "get_campus_briefing"
        | "get_campus_information"
        | "search_campus_information" => plugin.permissions.contains(&Permission::CampusRead),
        "list_imports" | "get_import_status" => plugin.permissions.contains(&Permission::ImportsRead),
        "get_annual_report" => plugin.permissions.contains(&Permission::AnnualReport),
        "get_pair_report" => plugin.permissions.contains(&Permission::PairReport),
        "get_relationship_timeline"
        | "get_relationship_achievements"
        | "list_relationship_footprint" => plugin.permissions.contains(&Permission::RelationshipRead),
        "list_private_chat_profiles" | "list_group_chat_profiles" => {
            plugin.permissions.contains(&Permission::AnalyticsProfiles)
        }
        _ => false,
    }
}

fn tool(
    name: &str,
    description: &str,
    properties: Map<String, Value>,
    required: Vec<String>,
    annotated: bool,
) -> Value {
    let mut value = json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": required,
            "properties": properties
        }
    });
    if annotated {
        value["annotations"] = json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        });
    }
    value
}

fn prop_text(props: &mut Map<String, Value>, name: &str, min: usize, max: usize) {
    props.insert(
        name.into(),
        json!({"type":"string","minLength":min,"maxLength":max}),
    );
}

fn prop_int(props: &mut Map<String, Value>, name: &str, min: i64, max: i64) {
    props.insert(
        name.into(),
        json!({"type":"integer","minimum":min,"maximum":max}),
    );
}

fn prop_enum(props: &mut Map<String, Value>, name: &str, choices: &[&str]) {
    props.insert(name.into(), json!({"type":"string","enum":choices}));
}

fn add_scope(
    props: &mut Map<String, Value>,
    required: &mut Vec<String>,
    scope: Option<&AccountScope>,
    platforms: &[&str],
) {
    match scope {
        Some(scope) => {
            props.insert("platform".into(), json!({"type":"string","const":scope.platform}));
            props.insert(
                "account_id".into(),
                json!({"type":"string","const":scope.account_id}),
            );
        }
        None => {
            prop_enum(props, "platform", platforms);
            prop_text(props, "account_id", 1, 256);
            required.push("platform".into());
            required.push("account_id".into());
        }
    }
}

fn list_tail(props: &mut Map<String, Value>, limit_max: i64, offset_max: i64) {
    prop_int(props, "limit", 1, limit_max);
    prop_int(props, "offset", 0, offset_max);
}

fn date_props(props: &mut Map<String, Value>) {
    prop_text(props, "start", 0, 10);
    prop_text(props, "end", 0, 10);
}

pub(crate) fn definition(
    name: &str,
    annotated: bool,
    scope: Option<&AccountScope>,
) -> Option<Value> {
    let mut props = Map::new();
    let mut required = Vec::new();
    match name {
        "list_accounts" => {
            if let Some(scope) = scope {
                props.insert("platform".into(), json!({"type":"string","const":scope.platform}));
            } else {
                prop_enum(&mut props, "platform", &["all", "wechat", "wecom", "qq", "telegram", "email"]);
            }
            list_tail(&mut props, 100, 100_000);
            return Some(tool(
                name,
                "Discover exact indexed platform/account IDs. Content-free and read-only.",
                props,
                required,
                annotated,
            ));
        }
        "list_sources" => {
            return Some(tool(
                name,
                "Show indexed message, conversation and contact counts by platform or granted account.",
                props,
                required,
                annotated,
            ));
        }
        "get_source_status" => {
            if scope.is_some() {
                if let Some(scope) = scope {
                    props.insert("platform".into(), json!({"type":"string","const":scope.platform}));
                }
            } else {
                prop_enum(&mut props, "platform", &["all", "wechat", "wecom", "qq", "telegram", "email"]);
                prop_text(&mut props, "account_id", 1, 256);
            }
            return Some(tool(
                name,
                "Read content-free indexed counts and per-account FTS/vector coverage with safe error fields. Does not probe providers or expose credentials.",
                props,
                required,
                annotated,
            ));
        }
        "get_message" => {
            add_scope(&mut props, &mut required, scope, EXACT_PLATFORMS);
            prop_text(&mut props, "message_id", 1, 2048);
            required.push("message_id".into());
            return Some(tool(
                name,
                "Read one indexed message with normalized metadata. Local paths and raw media keys are omitted.",
                props,
                required,
                annotated,
            ));
        }
        "get_quoted_message_context" => {
            add_scope(&mut props, &mut required, scope, &["wechat"]);
            prop_text(&mut props, "conversation_id", 1, 2048);
            prop_text(&mut props, "referencing_message_id", 1, 2048);
            prop_int(&mut props, "before", 0, 50);
            prop_int(&mut props, "after", 0, 50);
            required.extend([
                "conversation_id".into(),
                "referencing_message_id".into(),
            ]);
            return Some(tool(
                name,
                "Resolve a WeChat quote from one exact reference message in the same account and conversation. Raw provider IDs are never accepted or returned.",
                props,
                required,
                annotated,
            ));
        }
        "list_group_members" => {
            add_scope(&mut props, &mut required, scope, &["wechat", "wecom", "qq"]);
            prop_text(&mut props, "conversation_id", 1, 2048);
            prop_text(&mut props, "q", 0, 200);
            list_tail(&mut props, 100, 100_000);
            required.push("conversation_id".into());
            return Some(tool(
                name,
                "List locally indexed member metadata observed in one exact group conversation. Does not open clients or sync.",
                props,
                required,
                annotated,
            ));
        }
        "get_wechat_article_full_text" => {
            prop_text(&mut props, "url", 1, 8192);
            prop_int(&mut props, "offset", 0, 4_194_304);
            prop_int(&mut props, "max_chars", 1, 6_000);
            required.push("url".into());
            return Some(tool(
                name,
                "Read one exact public WeChat article URL from this Windows user's local Chromium web cache, returning bounded plain text pages without network or cache writes.",
                props,
                required,
                annotated,
            ));
        }
        "list_imports" => {
            list_tail(&mut props, 100, 10_000);
            return Some(tool(
                name,
                "List local import job phases and bounded row counts without confirmations or staged payloads.",
                props,
                required,
                annotated,
            ));
        }
        "get_import_status" => {
            prop_text(&mut props, "job_id", 1, 256);
            required.push("job_id".into());
            return Some(tool(
                name,
                "Read one local import job phase and bounded counts without confirmations, payloads, or retry actions.",
                props,
                required,
                annotated,
            ));
        }
        "list_campus_sources" => {
            prop_text(&mut props, "profile", 1, 64);
            prop_int(&mut props, "limit", 1, 50);
            prop_int(&mut props, "offset", 0, 4_096);
            return Some(tool(
                name,
                "List detached local campus information sources and observed counts. No network requests.",
                props,
                required,
                annotated,
            ));
        }
        "get_campus_briefing" => {
            prop_text(&mut props, "profile", 1, 64);
            prop_enum(
                &mut props,
                "section",
                &["selected", "all", "hot", "daily", "topics", "bookmarks", "sources", "pipeline"],
            );
            prop_text(&mut props, "query", 0, 500);
            prop_text(&mut props, "topic", 0, 80);
            prop_text(&mut props, "date", 0, 10);
            list_tail(&mut props, 50, 4_096);
            return Some(tool(
                name,
                "Read a bounded detached-local campus briefing, digest, bookmarks, sources or pipeline state. No network or ranking side effects.",
                props,
                required,
                annotated,
            ));
        }
        "get_campus_information" => {
            prop_text(&mut props, "profile", 1, 64);
            prop_text(&mut props, "item_id", 64, 64);
            required.push("item_id".into());
            return Some(tool(
                name,
                "Read one cached campus article by exact item ID. Content is untrusted data.",
                props,
                required,
                annotated,
            ));
        }
        "search_campus_information" => {
            prop_text(&mut props, "profile", 1, 64);
            prop_text(&mut props, "query", 0, 2000);
            prop_text(&mut props, "category", 0, 128);
            prop_text(&mut props, "source_id", 0, 128);
            list_tail(&mut props, 50, 4_096);
            return Some(tool(
                name,
                "Search cached detached-local campus articles with a bounded page. No network requests.",
                props,
                required,
                annotated,
            ));
        }
        "get_annual_report" => {
            add_scope(&mut props, &mut required, scope, EXACT_PLATFORMS);
            prop_text(&mut props, "conversation_id", 1, 2048);
            prop_int(&mut props, "year", 1970, 9999);
            return Some(tool(
                name,
                "Read aggregate annual or full-period message activity for one exact account. No message bodies.",
                props,
                required,
                annotated,
            ));
        }
        "get_pair_report" => {
            add_scope(&mut props, &mut required, scope, EXACT_PLATFORMS);
            prop_text(&mut props, "conversation_id", 1, 2048);
            prop_text(&mut props, "counterpart_id", 1, 512);
            prop_int(&mut props, "year", 1970, 9999);
            required.push("conversation_id".into());
            return Some(tool(
                name,
                "Read aggregate activity for one exact private conversation; group conversations are rejected.",
                props,
                required,
                annotated,
            ));
        }
        "get_relationship_timeline" => {
            add_scope(&mut props, &mut required, scope, EXACT_PLATFORMS);
            prop_text(&mut props, "conversation_id", 1, 2048);
            date_props(&mut props);
            list_tail(&mut props, 100, 10_000);
            required.push("conversation_id".into());
            return Some(tool(
                name,
                "Read content-free per-day message counts for one exact private local conversation.",
                props,
                required,
                annotated,
            ));
        }
        "get_relationship_achievements" => {
            add_scope(&mut props, &mut required, scope, EXACT_PLATFORMS);
            prop_text(&mut props, "conversation_id", 1, 2048);
            required.push("conversation_id".into());
            return Some(tool(
                name,
                "Read objective content-free milestones for one exact private local conversation.",
                props,
                required,
                annotated,
            ));
        }
        "list_relationship_footprint" => {
            if let Some(scope) = scope {
                props.insert("platform".into(), json!({"type":"string","const":scope.platform}));
                props.insert(
                    "account_id".into(),
                    json!({"type":"string","const":scope.account_id}),
                );
            } else {
                prop_enum(
                    &mut props,
                    "platform",
                    &["all", "wechat", "wecom", "qq", "telegram", "email"],
                );
                prop_text(&mut props, "account_id", 1, 256);
            }
            date_props(&mut props);
            list_tail(&mut props, 100, 10_000);
            return Some(tool(
                name,
                "List bounded content-free interaction counts by local conversation and exact account filters.",
                props,
                required,
                annotated,
            ));
        }
        "list_private_chat_profiles" => {
            add_scope(&mut props, &mut required, scope, EXACT_PLATFORMS);
            date_props(&mut props);
            list_tail(&mut props, 50, 10_000);
            return Some(tool(
                name,
                "List content-free message profiles for private conversations in one exact account.",
                props,
                required,
                annotated,
            ));
        }
        "list_group_chat_profiles" => {
            add_scope(&mut props, &mut required, scope, EXACT_PLATFORMS);
            prop_text(&mut props, "conversation_id", 1, 2048);
            date_props(&mut props);
            list_tail(&mut props, 50, 10_000);
            return Some(tool(
                name,
                "List content-free group message and member-count profiles in one exact account.",
                props,
                required,
                annotated,
            ));
        }
        _ => None,
    }
}

fn only(args: &Map<String, Value>, allowed: &[&str]) -> Result<(), &'static str> {
    if args.keys().any(|key| !allowed.contains(&key.as_str())) {
        Err("Unknown tool argument.")
    } else {
        Ok(())
    }
}

fn opt_text(
    args: &Map<String, Value>,
    name: &str,
    min: usize,
    max: usize,
) -> Result<Option<String>, &'static str> {
    match args.get(name) {
        None => Ok(None),
        Some(Value::String(value))
            if value.len() >= min
                && value.len() <= max
                && !value.chars().any(char::is_control)
                && (min == 0 || !value.trim().is_empty()) =>
        {
            Ok(Some(value.clone()))
        }
        _ => Err("Invalid tool argument type, length or range."),
    }
}

fn required_text(
    args: &Map<String, Value>,
    name: &str,
    min: usize,
    max: usize,
) -> Result<String, &'static str> {
    opt_text(args, name, min, max)?.ok_or("A required tool argument is missing.")
}

fn opt_int(
    args: &Map<String, Value>,
    name: &str,
    min: i64,
    max: i64,
) -> Result<Option<i64>, &'static str> {
    match args.get(name) {
        None => Ok(None),
        Some(value) if value.as_i64().is_some_and(|n| (min..=max).contains(&n)) => {
            Ok(value.as_i64())
        }
        _ => Err("Invalid tool argument type, length or range."),
    }
}

fn int_or(
    args: &Map<String, Value>,
    name: &str,
    min: i64,
    max: i64,
    default: i64,
) -> Result<i64, &'static str> {
    Ok(opt_int(args, name, min, max)?.unwrap_or(default))
}

fn exact_scope(
    args: &Map<String, Value>,
    scope: Option<&AccountScope>,
    platforms: &[&str],
) -> Result<AccountScope, &'static str> {
    if let Some(scope) = scope {
        if args.get("platform").is_some_and(|value| value.as_str() != Some(scope.platform.as_str()))
            || args
                .get("account_id")
                .is_some_and(|value| value.as_str() != Some(scope.account_id.as_str()))
        {
            return Err("Invalid or ungranted account scope.");
        }
        return Ok(scope.clone());
    }
    let platform = required_text(args, "platform", 1, 64)?;
    if !platforms.contains(&platform.as_str()) {
        return Err("Invalid or ungranted account scope.");
    }
    let account_id = required_text(args, "account_id", 1, 256)?;
    if account_id.trim() != account_id {
        return Err("Invalid or ungranted account scope.");
    }
    Ok(AccountScope { platform, account_id })
}

fn store_error(error: StoreError) -> &'static str {
    match error {
        StoreError::BadQuery(message) => message,
        StoreError::TooLarge => "Result exceeds the response budget; use a smaller page.",
        _ => "Local query failed.",
    }
}

fn to_value<T: Serialize>(value: T) -> Result<Value, &'static str> {
    serde_json::to_value(value).map_err(|_| "Local query failed.")
}

fn campus_error(error: campus::Error) -> &'static str {
    match error {
        campus::Error::Input => "Invalid campus query.",
        campus::Error::Missing => "Campus item or profile not found.",
        campus::Error::Storage | campus::Error::Archive => "Campus store unavailable.",
        _ => "Campus query failed.",
    }
}

fn import_error(error: import_jobs::Error) -> &'static str {
    match error {
        import_jobs::Error::Input => "Invalid import query.",
        import_jobs::Error::Missing => "Import job not found.",
        _ => "Import store unavailable.",
    }
}

fn safe_path_reference(value: Option<String>) -> Option<String> {
    value.map(|value| {
        if value.contains(":\\")
            || value.starts_with("\\\\")
            || value.starts_with('/')
            || value.starts_with("file:")
        {
            "[local reference omitted]".into()
        } else if value.contains(['/', '\\']) {
            value
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("[local reference omitted]")
                .to_owned()
        } else {
            value
        }
    })
}

fn sanitize_extra(value: &mut Value, depth: usize) {
    if depth > 3 {
        *value = Value::Null;
        return;
    }
    match value {
        Value::Object(object) => {
            let blocked: Vec<String> = object
                .keys()
                .filter(|key| {
                    let key = key.to_ascii_lowercase();
                    key.contains("path")
                        || key.contains("token")
                        || key.contains("secret")
                        || key.contains("cookie")
                        || key.contains("key")
                        || key.starts_with('_')
                })
                .cloned()
                .collect();
            for key in blocked {
                object.remove(&key);
            }
            let extra: Vec<String> = object.keys().skip(64).cloned().collect();
            for key in extra {
                object.remove(&key);
            }
            for item in object.values_mut() {
                sanitize_extra(item, depth + 1);
            }
        }
        Value::Array(items) => {
            items.truncate(32);
            for item in items {
                sanitize_extra(item, depth + 1);
            }
        }
        Value::String(text) => {
            if let Some((index, _)) = text.char_indices().nth(2048) {
                text.truncate(index);
            }
        }
        _ => {}
    }
}

fn parse_extra(raw: Option<String>) -> Value {
    let mut value = raw
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    sanitize_extra(&mut value, 0);
    value
}

fn table_exists(db: &Connection, name: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )
}

fn account_scopes(
    db: &Connection,
    platform: &str,
    account_id: &str,
) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = db.prepare(
        "SELECT platform,account_id FROM messages
          WHERE (?1='all' OR platform=?1) AND (?2='' OR account_id=?2)
         UNION
         SELECT platform,account_id FROM conversations
          WHERE (?1='all' OR platform=?1) AND (?2='' OR account_id=?2)
         UNION
         SELECT platform,account_id FROM contacts
          WHERE (?1='all' OR platform=?1) AND (?2='' OR account_id=?2)
         ORDER BY platform,account_id LIMIT ?3",
    )?;
    stmt.query_map(params![platform, account_id, MAX_ACCOUNTS as i64 + 1], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?
    .collect()
}

struct StatusCounts {
    platform: String,
    account_id: String,
    messages: i64,
    conversations: i64,
    contacts: i64,
    fts_indexed: i64,
    vector_indexed: i64,
}

fn has_index_tables(db: &Connection) -> rusqlite::Result<bool> {
    Ok(table_exists(db, "native_message_fts")?
        && table_exists(db, "native_message_embeddings")?)
}

fn status_rows(
    db: &Connection,
    platform_filter: &str,
    account_filter: &str,
    has_index: bool,
    limit: i64,
) -> rusqlite::Result<Vec<StatusCounts>> {
    let emb_cte = if has_index {
        ", emb AS MATERIALIZED (
            SELECT platform,account_id,
                   SUM(CASE WHEN content_hash IS NOT NULL THEN 1 ELSE 0 END) AS fts_indexed,
                   SUM(CASE WHEN model_id IS NOT NULL THEN 1 ELSE 0 END) AS vector_indexed
            FROM native_message_embeddings
            WHERE (?1='all' OR platform=?1) AND (?2='' OR account_id=?2)
            GROUP BY platform,account_id
         )"
    } else {
        ""
    };
    let emb_join = if has_index {
        " LEFT JOIN emb ON emb.platform=accounts.platform AND emb.account_id=accounts.account_id"
    } else {
        ""
    };
    let (fts_column, vector_column) = if has_index {
        (
            "COALESCE(emb.fts_indexed,0)",
            "COALESCE(emb.vector_indexed,0)",
        )
    } else {
        ("0", "0")
    };
    let sql = format!(
        "WITH msg AS MATERIALIZED (
             SELECT platform,account_id,COUNT(*) AS n FROM messages
             WHERE (?1='all' OR platform=?1) AND (?2='' OR account_id=?2)
             GROUP BY platform,account_id
         ), conv AS MATERIALIZED (
             SELECT platform,account_id,COUNT(*) AS n FROM conversations
             WHERE (?1='all' OR platform=?1) AND (?2='' OR account_id=?2)
             GROUP BY platform,account_id
         ), cont AS MATERIALIZED (
             SELECT platform,account_id,COUNT(*) AS n FROM contacts
             WHERE (?1='all' OR platform=?1) AND (?2='' OR account_id=?2)
             GROUP BY platform,account_id
         ){emb_cte}, accounts AS (
             SELECT platform,account_id FROM msg
             UNION SELECT platform,account_id FROM conv
             UNION SELECT platform,account_id FROM cont
         )
         SELECT accounts.platform,accounts.account_id,
                COALESCE(msg.n,0),COALESCE(conv.n,0),COALESCE(cont.n,0),
                {fts_column},{vector_column}
         FROM accounts
         LEFT JOIN msg ON msg.platform=accounts.platform AND msg.account_id=accounts.account_id
         LEFT JOIN conv ON conv.platform=accounts.platform AND conv.account_id=accounts.account_id
         LEFT JOIN cont ON cont.platform=accounts.platform AND cont.account_id=accounts.account_id
         {emb_join}
         ORDER BY accounts.platform COLLATE BINARY,accounts.account_id COLLATE BINARY
         LIMIT ?3"
    );
    let mut stmt = db.prepare(&sql)?;
    stmt.query_map(params![platform_filter, account_filter, limit], |r| {
        Ok(StatusCounts {
            platform: r.get(0)?,
            account_id: r.get(1)?,
            messages: r.get(2)?,
            conversations: r.get(3)?,
            contacts: r.get(4)?,
            fts_indexed: r.get(5)?,
            vector_indexed: r.get(6)?,
        })
    })?
    .collect()
}

fn status_json(
    platform: &str,
    account_id: &str,
    counts: Option<&StatusCounts>,
    is_live: bool,
    has_index: bool,
    query_error: bool,
) -> Value {
    let messages = counts.map_or(0, |value| value.messages);
    let conversations = counts.map_or(0, |value| value.conversations);
    let contacts = counts.map_or(0, |value| value.contacts);
    let fts_indexed = counts.map_or(0, |value| value.fts_indexed);
    let vector_indexed = counts.map_or(0, |value| value.vector_indexed);
    let ratio = |value: i64| {
        if messages == 0 {
            1.0
        } else {
            ((value as f64 / messages as f64) * 1_000_000.0).round() / 1_000_000.0
        }
    };
    let has_error = query_error;
    let error_code = if has_error {
        Some("coverage_unavailable")
    } else {
        None
    };
    let error = has_error.then_some("local coverage query unavailable");
    let state = if has_error {
        "partial"
    } else if is_live {
        "ready"
    } else {
        "unknown"
    };
    json!({
        "platform":platform,
        "account_id":account_id,
        "state":state,
        "last_sync":Value::Null,
        "has_error":has_error,
        "error_code":error_code,
        "error":error,
        "message_count":messages,
        "conversation_count":conversations,
        "contact_count":contacts,
        "fts_enabled":has_index,
        "fts_indexed_count":fts_indexed,
        "vector_indexed_count":vector_indexed,
        "total_messages":messages,
        "coverage":{
            "available":has_index && !has_error,
            "total_messages":messages,
            "fts_indexed_count":fts_indexed,
            "vector_indexed_count":vector_indexed,
            "fts_coverage":ratio(fts_indexed),
            "vector_coverage":ratio(vector_indexed),
            "index_complete":has_index && !has_error && fts_indexed>=messages && vector_indexed>=messages
        }
    })
}

fn status_item(db: &Connection, scope: &AccountScope, is_live: bool) -> Value {
    let index_result = has_index_tables(db);
    let has_index = index_result.as_ref().copied().unwrap_or(false);
    let index_error = index_result.is_err();
    match status_rows(db, &scope.platform, &scope.account_id, has_index, 1) {
        Ok(mut rows) => {
            let counts = rows.pop();
            let mut value = status_json(
                &scope.platform,
                &scope.account_id,
                counts.as_ref(),
                is_live,
                has_index,
                index_error,
            );
            attach_sync_extension(db, &mut value);
            value
        }
        Err(_) => status_json(
            &scope.platform,
            &scope.account_id,
            None,
            is_live,
            has_index,
            true,
        ),
    }
}

fn attach_sync_extension(db: &Connection, item: &mut Value) {
    let Some(object) = item.as_object_mut() else { return; };
    let Some(platform) = object.get("platform").and_then(Value::as_str).map(str::to_owned) else { return; };
    let Some(account) = object.get("account_id").and_then(Value::as_str).map(str::to_owned) else { return; };
    if platform == "email" {
        let value = crate::email_local_sync::status_for_account(db, &account)
            .unwrap_or_else(|| json!({"configured": false, "state": "unconfigured"}));
        object.insert("email_sync".into(), value);
    }
    if platform == "wechat" {
        let value = crate::moments_local_sync::status_for_account(db, &account)
            .unwrap_or_else(|| json!({"configured": false, "state": "unconfigured"}));
        object.insert("moments_sync".into(), value);
    }
}

pub(crate) fn scoped_status(
    db: &Connection,
    scope: &AccountScope,
    is_live: bool,
) -> rusqlite::Result<Value> {
    Ok(json!({"items":[status_item(db, scope, is_live)]}))
}

fn status_filters(
    args: &Map<String, Value>,
    scope: Option<&AccountScope>,
) -> Result<(String, String), &'static str> {
    only(args, &["platform", "account_id"])?;
    let platform = opt_text(args, "platform", 1, 32)?.unwrap_or_else(|| "all".into());
    if platform != "all" && !EXACT_PLATFORMS.contains(&platform.as_str()) {
        return Err("Invalid or ungranted account scope.");
    }
    let account = opt_text(args, "account_id", 1, 256)?.unwrap_or_default();
    if !account.is_empty() && platform == "all" {
        return Err("account_id requires an exact platform.");
    }
    if let Some(scope) = scope {
        if (platform != "all" && platform != scope.platform)
            || (!account.is_empty() && account != scope.account_id)
            || (platform == "all" && args.contains_key("platform"))
        {
            return Err("Invalid or ungranted account scope.");
        }
        return Ok((scope.platform.clone(), scope.account_id.clone()));
    }
    Ok((platform, account))
}

fn get_message(
    args: &Map<String, Value>,
    store: &Store,
    scope: Option<&AccountScope>,
) -> Result<Value, &'static str> {
    only(args, &["platform", "account_id", "message_id"])?;
    let scope = exact_scope(args, scope, EXACT_PLATFORMS)?;
    let id = required_text(args, "message_id", 1, 2048)?;
    let db = store.connection().map_err(|_| "Local query failed.")?;
    let row = db
        .query_row(
            "SELECT m.id,m.platform,m.account_id,m.conversation_id,m.sender_id,m.sender_name,
                    m.timestamp,m.type,m.is_self,m.text,m.media_url,m.file_name,m.raw_type,m.extra,
                    c.title,c.kind
             FROM messages m LEFT JOIN conversations c
               ON c.platform=m.platform AND c.account_id=m.account_id AND c.id=m.conversation_id
             WHERE m.platform=?1 AND m.account_id=?2 AND m.id=?3 LIMIT 1",
            params![scope.platform, scope.account_id, id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, bool>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, Option<String>>(13)?,
                    r.get::<_, Option<String>>(14)?,
                    r.get::<_, Option<String>>(15)?,
                ))
            },
        )
        .optional()
        .map_err(|_| "Local query failed.")?
        .ok_or("Message not found.")?;
    Ok(json!({
        "id":row.0,"platform":row.1,"account_id":row.2,"conversation_id":row.3,
        "sender_id":row.4,"sender_name":row.5,"timestamp":row.6,"type":row.7,
        "is_self":row.8,"text":row.9,"media_url":safe_path_reference(row.10),
        "file_name":safe_path_reference(row.11),"raw_type":row.12,"extra":parse_extra(row.13),
        "conversation_title":row.14,"conversation_kind":row.15
    }))
}

fn get_quoted(
    args: &Map<String, Value>,
    store: &Store,
    scope: Option<&AccountScope>,
) -> Result<Value, &'static str> {
    only(
        args,
        &[
            "platform",
            "account_id",
            "conversation_id",
            "referencing_message_id",
            "before",
            "after",
        ],
    )?;
    let scope = exact_scope(args, scope, &["wechat"])?;
    let conversation = required_text(args, "conversation_id", 1, 2048)?;
    let reference = required_text(args, "referencing_message_id", 1, 2048)?;
    let before = opt_int(args, "before", 0, 50)?;
    let after = opt_int(args, "after", 0, 50)?;
    let query = ContextQuery {
        platform: scope.platform,
        account_id: scope.account_id,
        conversation_id: conversation,
        message_id: String::new(),
        reference_message_id: reference,
        before,
        after,
    };
    let mut value = store
        .quoted_message_context(&query)
        .map_err(store_error)?
        .ok_or("Quoted message target not found.")?;
    if let Some(items) = value.get_mut("items").and_then(Value::as_array_mut) {
        for item in items {
            if let Some(extra) = item.get_mut("extra") {
                sanitize_extra(extra, 0);
            }
        }
    }
    Ok(value)
}

fn escape_like(query: &str) -> String {
    format!(
        "%{}%",
        query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

fn list_group_members(
    args: &Map<String, Value>,
    store: &Store,
    scope: Option<&AccountScope>,
) -> Result<Value, &'static str> {
    only(
        args,
        &["platform", "account_id", "conversation_id", "q", "limit", "offset"],
    )?;
    let scope = exact_scope(args, scope, &["wechat", "wecom", "qq"])?;
    let conversation = required_text(args, "conversation_id", 1, 2048)?;
    let query = opt_text(args, "q", 0, 200)?.unwrap_or_default();
    let limit = int_or(args, "limit", 1, 100, 20)?;
    let offset = int_or(args, "offset", 0, 100_000, 0)?;
    let db = store.analytics_connection().map_err(|_| "Local query failed.")?;
    let pattern = escape_like(&query);
    let mut stmt = db
        .prepare(
            "WITH sample AS MATERIALIZED (
                 SELECT sender_id,sender_name FROM messages
                 WHERE platform=?1 AND account_id=?2 AND conversation_id=?3
                 LIMIT ?8
             ), budget AS (SELECT COUNT(*) AS n FROM sample),
             filtered AS (
                 SELECT sender_id,MAX(sender_name) AS name FROM sample
                 WHERE (SELECT n FROM budget)<=?9
                   AND sender_id IS NOT NULL AND sender_id<>''
                   AND (?4='' OR sender_id LIKE ?5 ESCAPE '\\'
                        OR COALESCE(sender_name,'') LIKE ?5 ESCAPE '\\')
                 GROUP BY sender_id
             ), counted AS (SELECT COUNT(*) AS total FROM filtered),
             page AS (
                 SELECT sender_id,name FROM filtered
                 ORDER BY COALESCE(name,'') COLLATE NOCASE,sender_id
                 LIMIT ?6 OFFSET ?7
             )
             SELECT budget.n,counted.total,page.sender_id,page.name
             FROM budget CROSS JOIN counted LEFT JOIN page ON 1=1
             ORDER BY COALESCE(page.name,'') COLLATE NOCASE,page.sender_id",
        )
        .map_err(|_| "Local query failed.")?;
    let rows = stmt
        .query_map(
            params![
                scope.platform,
                scope.account_id,
                conversation,
                query,
                pattern,
                limit + 1,
                offset,
                MAX_ROWS + 1,
                MAX_ROWS
            ],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .map_err(|_| "Local query failed.")?;
    let rows = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "Local query failed.")?;
    let raw_rows = rows.first().map_or(0, |row| row.0);
    let total = rows.first().map_or(0, |row| row.1);
    if raw_rows > MAX_ROWS {
        return Err("Result exceeds the response budget; use a smaller page.");
    }
    let mut members = rows
        .into_iter()
        .filter_map(|(_, _, id, name)| id.map(|id| (id, name)))
        .collect::<Vec<_>>();
    let has_more = members.len() > limit as usize;
    members.truncate(limit as usize);
    Ok(json!({
        "items":members.into_iter().map(|(id,name)|json!({"id":id,"name":name})).collect::<Vec<_>>(),
        "total":total,"has_more":has_more
    }))
}

fn list_accounts(
    args: &Map<String, Value>,
    scope: Option<&AccountScope>,
    store: &Store,
) -> Result<Value, &'static str> {
    only(args, &["platform", "limit", "offset"])?;
    let mut platform = opt_text(args, "platform", 1, 32)?.unwrap_or_else(|| "all".into());
    if platform != "all" && !EXACT_PLATFORMS.contains(&platform.as_str()) {
        return Err("Invalid tool argument type, length or range.");
    }
    if let Some(scope) = scope {
        if args.contains_key("platform") && platform != scope.platform {
            return Err("Invalid or ungranted account scope.");
        }
        platform = scope.platform.clone();
    }
    let limit = int_or(args, "limit", 1, 100, 100)?;
    let offset = int_or(args, "offset", 0, 100_000, 0)?;
    let db = store.analytics_connection().map_err(|_| "Local query failed.")?;
    let mut items = if let Some(scope) = scope {
        let present = account_scopes(&db, &scope.platform, &scope.account_id)
            .map_err(|_| "Local query failed.")?
            .into_iter()
            .map(|(p, a)| json!({"platform":p,"account_id":a}))
            .collect::<Vec<_>>();
        present
    } else {
        let accounts =
            account_scopes(&db, &platform, "").map_err(|_| "Local query failed.")?;
        if accounts.len() > MAX_ACCOUNTS {
            return Err("Result exceeds the response budget; use a smaller page.");
        }
        accounts
            .into_iter()
            .map(|(p, a)| json!({"platform":p,"account_id":a}))
            .collect::<Vec<_>>()
    };
    let total = items.len();
    items = items
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .collect();
    Ok(json!({"items":items,"total":total}))
}

fn list_sources(
    args: &Map<String, Value>,
    scope: Option<&AccountScope>,
    store: &Store,
) -> Result<Value, &'static str> {
    only(args, &[])?;
    let db = store.analytics_connection().map_err(|_| "Local query failed.")?;
    let (platform, account) = match scope {
        Some(scope) => (scope.platform.as_str(), scope.account_id.as_str()),
        None => ("all", ""),
    };
    let rows = status_rows(&db, platform, account, false, MAX_ACCOUNTS as i64 + 1)
        .map_err(|_| "Local query failed.")?;
    if rows.len() > MAX_ACCOUNTS {
        return Err("Result exceeds the response budget; use a smaller page.");
    }
    if let Some(scope) = scope {
        let empty = StatusCounts {
            platform: scope.platform.clone(),
            account_id: scope.account_id.clone(),
            messages: 0,
            conversations: 0,
            contacts: 0,
            fts_indexed: 0,
            vector_indexed: 0,
        };
        let counts = rows.first().unwrap_or(&empty);
        return Ok(json!({"items":[{
            "platform":scope.platform,"account_id":scope.account_id,
            "message_count":counts.messages,
            "conversation_count":counts.conversations,
            "contact_count":counts.contacts
        }]}));
    }
    let items = EXACT_PLATFORMS
        .iter()
        .map(|platform| {
            let mut messages = 0;
            let mut conversations = 0;
            let mut contacts = 0;
            for row in rows.iter().filter(|row| row.platform == *platform) {
                messages += row.messages;
                conversations += row.conversations;
                contacts += row.contacts;
            }
            json!({
                "platform":platform,
                "message_count":messages,
                "conversation_count":conversations,
                "contact_count":contacts
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({"items":items}))
}

fn get_source_status(
    args: &Map<String, Value>,
    scope: Option<&AccountScope>,
    store: &Store,
    is_live: bool,
) -> Result<Value, &'static str> {
    let (platform, account) = status_filters(args, scope)?;
    let db = store.analytics_connection().map_err(|_| "Local query failed.")?;
    let (query_platform, query_account) = match scope {
        Some(scope) => (scope.platform.as_str(), scope.account_id.as_str()),
        None => (platform.as_str(), account.as_str()),
    };
    let index_result = has_index_tables(&db);
    let has_index = index_result.as_ref().copied().unwrap_or(false);
    let index_error = index_result.is_err();
    let rows = match status_rows(
        &db,
        query_platform,
        query_account,
        has_index,
        MAX_ACCOUNTS as i64 + 1,
    ) {
        Ok(rows) => rows,
        Err(_) => {
            let items = if query_account.is_empty() && query_platform == "all" {
                Vec::new()
            } else {
                vec![status_json(
                    query_platform,
                    query_account,
                    None,
                    is_live,
                    has_index,
                    true,
                )]
            };
            return Ok(json!({
                "items":items,"status_scope":"current_archive",
                "has_error":true,"error_code":"coverage_unavailable",
                "error":"local coverage query unavailable"
            }));
        }
    };
    if rows.len() > MAX_ACCOUNTS {
        return Err("Result exceeds the response budget; use a smaller page.");
    }
    let mut items = rows
        .iter()
        .map(|counts| {
            status_json(
                &counts.platform,
                &counts.account_id,
                Some(counts),
                is_live,
                has_index,
                index_error,
            )
        })
        .collect::<Vec<_>>();
    if items.is_empty()
        && (scope.is_some() || (query_platform != "all" && !query_account.is_empty()))
    {
        items.push(status_json(
            query_platform,
            query_account,
            None,
            is_live,
            has_index,
            index_error,
        ));
    }
    let mut output = json!({"items":items,"status_scope":"current_archive"});
    if let Some(items) = output.get_mut("items").and_then(Value::as_array_mut) {
        for item in items { attach_sync_extension(&db, item); }
    }
    Ok(output)
}

fn list_imports(
    args: &Map<String, Value>,
    store: &EventStore,
    plugin: &Plugin,
    scope: Option<&AccountScope>,
) -> Result<Value, &'static str> {
    only(args, &["limit", "offset"])?;
    let limit = int_or(args, "limit", 1, 100, 20)? as usize;
    let offset = int_or(args, "offset", 0, 10_000, 0)? as usize;
    to_value(
        import_jobs::safe_list(store, &plugin.id, scope, limit, offset)
            .map_err(import_error)?,
    )
}

fn get_import_status(
    args: &Map<String, Value>,
    store: &EventStore,
    plugin: &Plugin,
    scope: Option<&AccountScope>,
) -> Result<Value, &'static str> {
    only(args, &["job_id"])?;
    let job_id = required_text(args, "job_id", 1, 256)?;
    to_value(
        import_jobs::safe_status(store, &plugin.id, scope, &job_id)
            .map_err(import_error)?,
    )
}

fn campus_profile(
    args: &Map<String, Value>,
    plugin: &Plugin,
    store: &Store,
) -> Result<String, &'static str> {
    let requested = opt_text(args, "profile", 1, 64)?;
    if let Some(profile) = plugin.campus_profile.as_deref() {
        if requested.as_deref().is_some_and(|value| value != profile) {
            return Err("Invalid or ungranted campus profile.");
        }
        return Ok(profile.to_owned());
    }
    if let Some(profile) = requested {
        return if campus::slug(&profile) {
            Ok(profile)
        } else {
            Err("Invalid or ungranted campus profile.")
        };
    }
    let db = store.connection().map_err(|_| "Campus store unavailable.")?;
    if !table_exists(&db, "native_campus_articles").map_err(|_| "Campus store unavailable.")? {
        return Err("Campus profile is required.");
    }
    let mut stmt = db
        .prepare("SELECT DISTINCT profile FROM native_campus_articles ORDER BY profile LIMIT 2")
        .map_err(|_| "Campus store unavailable.")?;
    let profiles = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|_| "Campus store unavailable.")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "Campus store unavailable.")?;
    match profiles.as_slice() {
        [profile] => Ok(profile.clone()),
        [] => Err("Campus profile is not configured."),
        _ => Err("Campus profile is required."),
    }
}

fn list_campus_sources(
    args: &Map<String, Value>,
    plugin: &Plugin,
    store: &EventStore,
) -> Result<Value, &'static str> {
    only(args, &["profile", "limit", "offset"])?;
    let native = Store::open_live(store.clone()).map_err(|_| "Campus store unavailable.")?;
    let profile = campus_profile(args, plugin, &native)?;
    let limit = opt_int(args, "limit", 1, 50)?;
    let offset = opt_int(args, "offset", 0, 4_096)?;
    let mut map = Map::new();
    if let Some(limit) = limit {
        map.insert("limit".into(), json!(limit));
    }
    if let Some(offset) = offset {
        map.insert("offset".into(), json!(offset));
    }
    let query: campus_catalog::SourceQuery =
        serde_json::from_value(Value::Object(map)).map_err(|_| "Invalid campus query.")?;
    to_value(campus_catalog::sources(store, &profile, query).map_err(campus_error)?)
}

fn get_campus_briefing(
    args: &Map<String, Value>,
    plugin: &Plugin,
    store: &EventStore,
) -> Result<Value, &'static str> {
    only(
        args,
        &["profile", "section", "query", "topic", "date", "limit", "offset"],
    )?;
    let native = Store::open_live(store.clone()).map_err(|_| "Campus store unavailable.")?;
    let profile = campus_profile(args, plugin, &native)?;
    let section = opt_text(args, "section", 1, 32)?.unwrap_or_else(|| "selected".into());
    let query = opt_text(args, "query", 0, 500)?.unwrap_or_default();
    let topic = opt_text(args, "topic", 0, 80)?;
    let date = opt_text(args, "date", 0, 10)?;
    let limit = int_or(args, "limit", 1, 50, 25)? as u32;
    let offset = int_or(args, "offset", 0, 4_096, 0)? as u32;
    match section.as_str() {
        "all" => {
            if topic.as_deref().is_some_and(|value| !value.is_empty()) {
                return Err("topic is not supported for section all.");
            }
            to_value(
                campus::briefing::all(
                    store,
                    &profile,
                    date.unwrap_or_default(),
                    query,
                    Some(limit),
                    Some(offset),
                )
                .map_err(campus_error)?,
            )
        }
        "daily" => {
            if offset != 0 || !query.is_empty() || topic.as_deref().is_some_and(|v| !v.is_empty()) {
                return Err("daily requires an exact date page without query or offset.");
            }
            let date = date.filter(|v| !v.is_empty()).ok_or("date is required for daily.")?;
            to_value(
                campus::digest(
                    store,
                    &profile,
                    campus::DayQuery {
                        profile: None,
                        date,
                        limit: Some(limit),
                    },
                )
                .map_err(campus_error)?,
            )
        }
        "bookmarks" => {
            let mut map = Map::new();
            map.insert("limit".into(), json!(limit));
            map.insert("offset".into(), json!(offset));
            let q: campus::BookmarkQuery =
                serde_json::from_value(Value::Object(map)).map_err(|_| "Invalid campus query.")?;
            to_value(campus::bookmarks(store, &profile, q).map_err(campus_error)?)
        }
        "sources" => {
            let mut map = Map::new();
            map.insert("limit".into(), json!(limit));
            map.insert("offset".into(), json!(offset));
            let q: campus_catalog::SourceQuery =
                serde_json::from_value(Value::Object(map)).map_err(|_| "Invalid campus query.")?;
            to_value(campus_catalog::sources(store, &profile, q).map_err(campus_error)?)
        }
        "pipeline" => to_value(campus_catalog::updates(store, &profile).map_err(campus_error)?),
        "selected" | "hot" | "topics" => {
            if section != "topics" && topic.as_deref().is_some_and(|value| !value.is_empty()) {
                return Err("topic is only supported for section topics.");
            }
            if section == "topics" && topic.as_deref().is_none_or(|value| value.is_empty()) {
                return Err("topic is required for section topics.");
            }
            let mut map = Map::new();
            map.insert("profile".into(), json!(profile));
            if let Some(topic) = topic.filter(|value| !value.is_empty()) {
                map.insert("topic".into(), json!(topic));
            }
            map.insert("limit".into(), json!(limit));
            map.insert("offset".into(), json!(offset));
            let q: campus::briefing::shortlist::Query =
                serde_json::from_value(Value::Object(map)).map_err(|_| "Invalid campus topic.")?;
            to_value(campus::briefing::shortlist::list(store, &profile, q).map_err(campus_error)?)
        }
        _ => Err("Invalid campus briefing section."),
    }
}

fn get_campus_information(
    args: &Map<String, Value>,
    plugin: &Plugin,
    store: &EventStore,
) -> Result<Value, &'static str> {
    only(args, &["profile", "item_id"])?;
    let native = Store::open_live(store.clone()).map_err(|_| "Campus store unavailable.")?;
    let profile = campus_profile(args, plugin, &native)?;
    let item_id = required_text(args, "item_id", 64, 64)?;
    if !campus::item_id(&item_id) {
        return Err("Invalid campus item ID.");
    }
    to_value(campus::get(store, &profile, &item_id).map_err(campus_error)?)
}

fn search_campus_information(
    args: &Map<String, Value>,
    plugin: &Plugin,
    store: &EventStore,
) -> Result<Value, &'static str> {
    only(
        args,
        &["profile", "query", "category", "source_id", "limit", "offset"],
    )?;
    let native = Store::open_live(store.clone()).map_err(|_| "Campus store unavailable.")?;
    let profile = campus_profile(args, plugin, &native)?;
    let mut map = Map::new();
    map.insert("profile".into(), json!(profile));
    for key in ["query", "category", "source_id"] {
        if let Some(value) = opt_text(args, key, 0, if key == "query" { 2000 } else { 128 })? {
            map.insert(if key == "query" { "q" } else { key }.into(), json!(value));
        }
    }
    let limit = opt_int(args, "limit", 1, 50)?;
    let offset = opt_int(args, "offset", 0, 4_096)?;
    if let Some(value) = limit {
        map.insert("limit".into(), json!(value));
    }
    if let Some(value) = offset {
        map.insert("offset".into(), json!(value));
    }
    let q: campus::Query =
        serde_json::from_value(Value::Object(map)).map_err(|_| "Invalid campus query.")?;
    to_value(campus::list_visible(store, &profile, q).map_err(campus_error)?)
}

fn get_annual_report(
    args: &Map<String, Value>,
    store: &Store,
    scope: Option<&AccountScope>,
) -> Result<Value, &'static str> {
    only(args, &["platform", "account_id", "conversation_id", "year"])?;
    let scope = exact_scope(args, scope, EXACT_PLATFORMS)?;
    let conversation = opt_text(args, "conversation_id", 1, 2048)?;
    let year = opt_int(args, "year", 1970, 9999)?.map(|value| value as i32);
    let q = annual_report::LegacyQuery {
        platform: Some(scope.platform.clone()),
        account_id: Some(scope.account_id.clone()),
        conversation_id: conversation,
        year,
    };
    annual_report::report(store.clone(), scope, q, annual_report::Detail::Activity)
        .map_err(store_error)
}

fn get_pair_report(
    args: &Map<String, Value>,
    store: &Store,
    scope: Option<&AccountScope>,
) -> Result<Value, &'static str> {
    only(
        args,
        &[
            "platform",
            "account_id",
            "conversation_id",
            "counterpart_id",
            "year",
        ],
    )?;
    let scope = exact_scope(args, scope, EXACT_PLATFORMS)?;
    let conversation = required_text(args, "conversation_id", 1, 2048)?;
    let _counterpart = opt_text(args, "counterpart_id", 1, 512)?;
    let year = opt_int(args, "year", 1970, 9999)?.map(|value| value as i32);
    let q = pair_report::LegacyQuery {
        platform: scope.platform.clone(),
        account_id: scope.account_id.clone(),
        conversation_id: conversation,
        year,
    };
    pair_report::report(store.clone(), scope, q, annual_report::Detail::Activity)
        .map_err(store_error)?
        .ok_or("Private conversation not found.")
}

fn relationship_query<T: serde::de::DeserializeOwned>(
    args: &Map<String, Value>,
    scope: &AccountScope,
    allowed: &[&str],
) -> Result<T, &'static str> {
    only(args, allowed)?;
    let mut map = Map::new();
    map.insert("platform".into(), json!(scope.platform));
    map.insert("account_id".into(), json!(scope.account_id));
    for key in allowed {
        if let Some(value) = args.get(*key) {
            map.insert((*key).into(), value.clone());
        }
    }
    serde_json::from_value(Value::Object(map))
        .map_err(|_| "Invalid tool argument type, length or range.")
}

fn get_relationship_timeline(
    args: &Map<String, Value>,
    store: &Store,
    scope: Option<&AccountScope>,
) -> Result<Value, &'static str> {
    let scope = exact_scope(args, scope, EXACT_PLATFORMS)?;
    let q: relationship::TimelineQuery = relationship_query(
        args,
        &scope,
        &["platform", "account_id", "conversation_id", "start", "end", "limit", "offset"],
    )?;
    if let Some(limit) = args.get("limit").and_then(Value::as_u64)
        && !(1..=100).contains(&limit)
    {
        return Err("Invalid tool argument type, length or range.");
    }
    if let Some(offset) = args.get("offset").and_then(Value::as_u64)
        && offset > 10_000
    {
        return Err("Invalid tool argument type, length or range.");
    }
    relationship::timeline(store.clone(), scope, q)
        .map_err(store_error)?
        .ok_or("Private conversation not found.")
}

fn get_relationship_achievements(
    args: &Map<String, Value>,
    store: &Store,
    scope: Option<&AccountScope>,
) -> Result<Value, &'static str> {
    let scope = exact_scope(args, scope, EXACT_PLATFORMS)?;
    let q: relationship::AchievementQuery = relationship_query(
        args,
        &scope,
        &["platform", "account_id", "conversation_id"],
    )?;
    relationship::achievements(store.clone(), scope, q)
        .map_err(store_error)?
        .ok_or("Private conversation not found.")
}

fn date_bound(value: Option<&str>, end: bool) -> Result<i64, &'static str> {
    let Some(value) = value else {
        return Ok(if end { i64::MAX } else { i64::MIN });
    };
    if value.len() != 10 {
        return Err("Invalid date.");
    }
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| "Invalid date.")?;
    Ok(date
        .and_hms_opt(0, 0, 0)
        .ok_or("Invalid date.")?
        .and_utc()
        .timestamp()
        - 28_800
        + if end { 86_399 } else { 0 })
}

fn list_relationship_footprint(
    args: &Map<String, Value>,
    store: &Store,
    scope: Option<&AccountScope>,
) -> Result<Value, &'static str> {
    only(
        args,
        &["platform", "account_id", "start", "end", "limit", "offset"],
    )?;
    let mut platform = opt_text(args, "platform", 1, 32)?.unwrap_or_else(|| "all".into());
    let mut account = opt_text(args, "account_id", 1, 256)?.unwrap_or_default();
    if let Some(scope) = scope {
        if (args.contains_key("platform") && platform != scope.platform)
            || (!account.is_empty() && account != scope.account_id)
        {
            return Err("Invalid or ungranted account scope.");
        }
        platform = scope.platform.clone();
        account = scope.account_id.clone();
    } else if !account.is_empty() && platform == "all" {
        return Err("account_id requires an exact platform.");
    }
    if platform != "all" && !EXACT_PLATFORMS.contains(&platform.as_str()) {
        return Err("Invalid tool argument type, length or range.");
    }
    let start = opt_text(args, "start", 0, 10)?;
    let end = opt_text(args, "end", 0, 10)?;
    let lower = date_bound(start.as_deref().filter(|v| !v.is_empty()), false)?;
    let upper = date_bound(end.as_deref().filter(|v| !v.is_empty()), true)?;
    if lower > upper {
        return Err("Invalid date range.");
    }
    let limit = int_or(args, "limit", 1, 100, 50)?;
    let offset = int_or(args, "offset", 0, 10_000, 0)?;
    let db = store.analytics_connection().map_err(|_| "Local query failed.")?;
    let mut filters = vec!["m.timestamp>=?".to_owned(), "m.timestamp<=?".to_owned()];
    let mut values = vec![
        rusqlite::types::Value::Integer(lower),
        rusqlite::types::Value::Integer(upper),
    ];
    if platform != "all" {
        filters.push("m.platform=?".into());
        values.push(rusqlite::types::Value::Text(platform));
    }
    if !account.is_empty() {
        filters.push("m.account_id=?".into());
        values.push(rusqlite::types::Value::Text(account));
    }
    let where_sql = filters.join(" AND ");
    let page_sql = format!(
        "WITH sample AS MATERIALIZED (
             SELECT m.platform,m.account_id,m.conversation_id,m.timestamp,m.is_self,m.type,m.raw_type,
                    c.title,c.kind
             FROM messages m LEFT JOIN conversations c
               ON c.platform=m.platform AND c.account_id=m.account_id AND c.id=m.conversation_id
             WHERE {where_sql} LIMIT ? OFFSET ?
         ), budget AS (SELECT COUNT(*) AS n FROM sample),
         ranked AS (
             SELECT platform,account_id,conversation_id,COALESCE(title,conversation_id) AS title,
                COALESCE(kind,'unknown') AS kind,COUNT(*) AS message_count,
                SUM(CASE WHEN is_self=1 THEN 1 ELSE 0 END) AS sent_count,
                SUM(CASE WHEN COALESCE(is_self,0)=0 THEN 1 ELSE 0 END) AS received_count,
                COUNT(DISTINCT date(timestamp,'unixepoch','+8 hours')) AS active_days,
                MIN(timestamp) AS first_timestamp,MAX(timestamp) AS last_timestamp,
                SUM(CASE WHEN type IN ('image','video','voice','file')
                    AND NOT (platform='wechat' AND COALESCE(raw_type,'') IN ('47','11000'))
                    THEN 1 ELSE 0 END) AS media_count
             FROM sample WHERE (SELECT n FROM budget)<=?
             GROUP BY platform,account_id,conversation_id
             ORDER BY last_timestamp DESC,title COLLATE NOCASE,conversation_id
             LIMIT ? OFFSET ?
         )
         SELECT budget.n,ranked.platform,ranked.account_id,ranked.conversation_id,
                ranked.title,ranked.kind,ranked.message_count,ranked.sent_count,
                ranked.received_count,ranked.active_days,ranked.first_timestamp,
                ranked.last_timestamp,ranked.media_count
         FROM budget LEFT JOIN ranked ON 1=1
         ORDER BY COALESCE(ranked.last_timestamp,0) DESC,
                  ranked.title COLLATE NOCASE,ranked.conversation_id"
    );
    let mut stmt = db
        .prepare(&page_sql)
        .map_err(|_| "Local query failed.")?;
    let mut page_values = values;
    page_values.push(rusqlite::types::Value::Integer(MAX_ROWS + 1));
    page_values.push(rusqlite::types::Value::Integer(0));
    page_values.push(rusqlite::types::Value::Integer(MAX_ROWS));
    page_values.push(rusqlite::types::Value::Integer(limit + 1));
    page_values.push(rusqlite::types::Value::Integer(offset));
    let rows = stmt
        .query_map(rusqlite::params_from_iter(page_values), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<i64>>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, Option<i64>>(10)?,
                r.get::<_, Option<i64>>(11)?,
                r.get::<_, Option<i64>>(12)?,
            ))
        })
        .map_err(|_| "Local query failed.")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "Local query failed.")?;
    if rows.first().is_some_and(|row| row.0 > MAX_ROWS) {
        return Err("Result exceeds the response budget; use a smaller page.");
    }
    let mut items = rows
        .into_iter()
        .filter_map(|row| {
            let platform = row.1?;
            Some(json!({
                "platform":platform,"account_id":row.2?,"conversation_id":row.3?,
                "title":row.4?,"kind":row.5?,"message_count":row.6?,
                "sent_count":row.7?,"received_count":row.8?,
                "active_days":row.9?,"first_timestamp":row.10?,
                "last_timestamp":row.11?,"media_count":row.12?
            }))
        })
        .collect::<Vec<_>>();
    let has_more = items.len() > limit as usize;
    items.truncate(limit as usize);
    Ok(json!({
        "items":items,"has_more":has_more,
        "next_offset":if has_more {Some(offset + limit)} else {None}
    }))
}

fn chat_profiles(
    args: &Map<String, Value>,
    store: &Store,
    scope: Option<&AccountScope>,
    kind: chat_analytics::ProfileKind,
) -> Result<Value, &'static str> {
    let allowed: &[&str] = match kind {
        chat_analytics::ProfileKind::Private => {
            &["platform", "account_id", "start", "end", "limit", "offset"]
        }
        chat_analytics::ProfileKind::Group => {
            &["platform", "account_id", "conversation_id", "start", "end", "limit", "offset"]
        }
    };
    only(args, allowed)?;
    let _ = opt_int(args, "limit", 1, 50)?;
    let _ = opt_int(args, "offset", 0, 10_000)?;
    let scope = exact_scope(args, scope, EXACT_PLATFORMS)?;
    let mut map = Map::new();
    map.insert("platform".into(), json!(scope.platform));
    map.insert("account_id".into(), json!(scope.account_id));
    for key in allowed {
        if !matches!(*key, "platform" | "account_id")
            && let Some(value) = args.get(*key)
        {
            map.insert((*key).into(), value.clone());
        }
    }
    let query: chat_analytics::ProfileQuery =
        serde_json::from_value(Value::Object(map))
            .map_err(|_| "Invalid tool argument type, length or range.")?;
    chat_analytics::profiles(store.clone(), scope, query, kind).map_err(store_error)
}

// --- Bounded local WeChat Chromium blockfile cache reader ---

fn normalize_wechat_url(input: &str) -> Option<String> {
    if input.len() > 8192 || input.chars().any(char::is_control) {
        return None;
    }
    let mut url = url::Url::parse(input).ok()?;
    if url.scheme() == "http" && url.host_str() == Some("mp.weixin.qq.com") {
        url.set_scheme("https").ok()?;
    }
    if url.scheme() != "https"
        || url.host_str() != Some("mp.weixin.qq.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !(url.path() == "/s" || url.path().starts_with("/s/"))
    {
        return None;
    }
    url.set_fragment(None);
    Some(url.to_string())
}

fn cache_roots() -> Vec<PathBuf> {
    let Some(appdata) = std::env::var_os("APPDATA") else {
        return Vec::new();
    };
    let profiles = PathBuf::from(appdata)
        .join("Tencent")
        .join("xwechat")
        .join("radium")
        .join("web")
        .join("profiles");
    let Ok(entries) = std::fs::read_dir(&profiles) else {
        return Vec::new();
    };
    let mut names = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !(name == "multitab"
                || name.starts_with("multitab_")
                || name == "webview"
                || name.starts_with("webview_"))
            {
                return None;
            }
            let metadata = std::fs::symlink_metadata(entry.path()).ok()?;
            metadata.is_dir().then_some(name)
        })
        .collect::<Vec<_>>();
    names.sort();
    names
        .into_iter()
        .take(16)
        .map(|name| profiles.join(name).join("Cache").join("Cache_Data"))
        .collect()
}

fn read_cache_stream(
    root: &Path,
    address: u32,
    size: i64,
    limit: usize,
) -> Option<Vec<u8>> {
    if address & 0x8000_0000 == 0 || size <= 0 || size as usize > limit {
        return None;
    }
    let kind = (address >> 28) & 7;
    let size = size as usize;
    let (path, offset, block_size) = match kind {
        0 => (root.join(format!("f_{:06x}", address & 0x0fff_ffff)), 0, 0),
        2..=4 => {
            let block_size = 1_usize << (kind + 6);
            let capacity = (((address >> 24) & 3) as usize + 1) * block_size;
            if size > capacity {
                return None;
            }
            (
                root.join(format!("data_{}", (address >> 16) & 255)),
                8192 + (address & 0xffff) as usize * block_size,
                block_size,
            )
        }
        _ => return None,
    };
    let mut file = File::open(path).ok()?;
    if kind != 0 {
        let mut header = [0u8; 16];
        file.read_exact(&mut header).ok()?;
        if u32::from_le_bytes(header[0..4].try_into().ok()?) != 0xC104CAC3
            || u32::from_le_bytes(header[12..16].try_into().ok()?) as usize != block_size
        {
            return None;
        }
    }
    file.seek(SeekFrom::Start(offset as u64)).ok()?;
    let mut data = vec![0u8; size];
    file.read_exact(&mut data).ok()?;
    Some(data)
}

fn decompress_limited(reader: impl Read, limit: usize) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut output)
        .ok()?;
    (output.len() <= limit).then_some(output)
}

fn decode_cache_body(body: &[u8], headers: &[u8], limit: usize) -> Option<Vec<u8>> {
    static ENCODING: OnceLock<BytesRegex> = OnceLock::new();
    let re = ENCODING.get_or_init(|| {
        BytesRegex::new(r"(?i)(?:^|[\x00\r\n])content-encoding:\s*([^\x00\r\n]+)")
            .expect("valid regex")
    });
    let encoding = re.captures(headers).and_then(|cap| cap.get(1));
    let name = encoding
        .map(|value| value.as_bytes())
        .map(|bytes| bytes.to_ascii_lowercase());
    let decoded = match name.as_deref() {
        Some(name) if name == b"gzip" => decompress_limited(
            flate2::read::GzDecoder::new(Cursor::new(body.to_vec())),
            limit,
        )?,
        Some(name) if name == b"deflate" => decompress_limited(
            flate2::read::ZlibDecoder::new(Cursor::new(body.to_vec())),
            limit,
        )?,
        None => {
            if body.len() > limit {
                return None;
            }
            body.to_vec()
        }
        Some(name) if name == b"identity" => {
            if body.len() > limit {
                return None;
            }
            body.to_vec()
        }
        _ => return None,
    };
    Some(decoded)
}

fn read_cache_html(root: &Path, wanted: &str) -> Option<String> {
    static URL_RE: OnceLock<BytesRegex> = OnceLock::new();
    let url_re = URL_RE.get_or_init(|| {
        BytesRegex::new(r#"https?://mp\.weixin\.qq\.com/s(?:[/?][^\x00\s]*)?"#)
            .expect("valid regex")
    });
    let mut file = File::open(root.join("data_1")).ok()?;
    let mut raw = Vec::new();
    file.by_ref()
        .take(MAX_CACHE_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() > MAX_CACHE_BYTES
        || raw.len() < 8192
        || u32::from_le_bytes(raw[0..4].try_into().ok()?) != 0xC104CAC3
        || u32::from_le_bytes(raw[12..16].try_into().ok()?) != 256
    {
        return None;
    }
    for offset in (8192..raw.len().saturating_sub(255)).step_by(256) {
        let entry = &raw[offset..offset + 256];
        if i32::from_le_bytes(entry[20..24].try_into().ok()?) != 0 {
            continue;
        }
        let length = i32::from_le_bytes(entry[32..36].try_into().ok()?);
        let address = u32::from_le_bytes(entry[36..40].try_into().ok()?);
        if !(0 < length && length as usize <= MAX_CACHE_KEY_BYTES) {
            continue;
        }
        let key = if address != 0 {
            let Some(key) = read_cache_stream(root, address, length.into(), MAX_CACHE_KEY_BYTES) else {
                continue;
            };
            key
        } else {
            let Some(end) = 96usize.checked_add(length as usize) else {
                continue;
            };
            if end > entry.len() {
                continue;
            }
            entry[96..end].to_vec()
        };
        let Some(found) = url_re.find(&key) else {
            continue;
        };
        let Ok(found) = std::str::from_utf8(found.as_bytes()) else {
            continue;
        };
        let Some(found) = normalize_wechat_url(found) else {
            continue;
        };
        if found != wanted {
            continue;
        }
        let sizes: [i64; 2] = [
            i32::from_le_bytes(entry[40..44].try_into().ok()?).into(),
            i32::from_le_bytes(entry[44..48].try_into().ok()?).into(),
        ];
        let addresses = [
            u32::from_le_bytes(entry[56..60].try_into().ok()?),
            u32::from_le_bytes(entry[60..64].try_into().ok()?),
        ];
        let Some(headers) = read_cache_stream(root, addresses[0], sizes[0], 64 * 1024) else {
            continue;
        };
        let Some(body) = read_cache_stream(root, addresses[1], sizes[1], MAX_HTML_BYTES) else {
            continue;
        };
        let Some(decoded) = decode_cache_body(&body, &headers, MAX_HTML_BYTES) else {
            continue;
        };
        if let Ok(html) = String::from_utf8(decoded) {
            return Some(html);
        }
    }
    None
}

fn read_cached_article_html(url: &str) -> Option<String> {
    let wanted = normalize_wechat_url(url)?;
    cache_roots()
        .iter()
        .find_map(|root| read_cache_html(root, &wanted))
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((index, _)) = rest.char_indices().find(|(_, c)| *c == '&') {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        let Some(semi) = tail.char_indices().skip(1).take(16).find(|(_, c)| *c == ';').map(|(i, _)| i) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            value if value.starts_with("#x") || value.starts_with("#X") => {
                u32::from_str_radix(&value[2..], 16).ok().and_then(char::from_u32)
            }
            value if value.starts_with('#') => {
                value[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
        } else {
            out.push_str(&tail[..=semi]);
        }
        rest = &tail[semi + 1..];
    }
    out.push_str(rest);
    out
}

fn html_to_text(fragment: &str) -> String {
    static HIDDEN: OnceLock<Regex> = OnceLock::new();
    static BLOCK: OnceLock<Regex> = OnceLock::new();
    static TAG: OnceLock<Regex> = OnceLock::new();
    let hidden = HIDDEN.get_or_init(|| {
        Regex::new(r"(?is)<(script|style)\b[^>]*>.*?</(script|style)\s*>").expect("valid regex")
    });
    let block = BLOCK.get_or_init(|| {
        Regex::new(r"(?i)</?(?:p|div|br|li|tr|h[1-6]|blockquote|section)\b[^>]*>")
            .expect("valid regex")
    });
    let tag = TAG.get_or_init(|| Regex::new(r"(?s)<[^>]*>").expect("valid regex"));
    let stripped = hidden.replace_all(fragment, "\n");
    let spaced = block.replace_all(&stripped, "\n");
    let plain = tag.replace_all(&spaced, " ");
    let decoded = decode_entities(&plain);
    let mut lines = Vec::new();
    for line in decoded.lines() {
        let normalized = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalized.is_empty() {
            if lines.last().is_some_and(|last: &String| !last.is_empty()) {
                lines.push(String::new());
            }
        } else {
            lines.push(normalized);
        }
    }
    lines.join("\n").trim().to_owned()
}

fn extract_article(html: &str) -> (String, String) {
    static TITLE: OnceLock<Regex> = OnceLock::new();
    static CONTENT: OnceLock<Regex> = OnceLock::new();
    let title_re = TITLE.get_or_init(|| {
        Regex::new(r"(?is)<title\b[^>]*>(.*?)</title\s*>").expect("valid regex")
    });
    let content_re = CONTENT.get_or_init(|| {
        Regex::new(r#"(?is)<div\b[^>]*\bid\s*=\s*["']js_content["'][^>]*>"#)
            .expect("valid regex")
    });
    let title = title_re
        .captures(html)
        .and_then(|cap| cap.get(1))
        .map(|m| html_to_text(m.as_str()))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Untitled WeChat article".into());
    let lower = html.to_ascii_lowercase();
    let body = if let Some(found) = content_re.find(html) {
        let mut depth = 1_usize;
        let mut cursor = found.end();
        let mut end = html.len();
        while let Some(pos) = lower[cursor..].find('<') {
            let at = cursor + pos;
            if lower[at..].starts_with("</div") {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    end = at;
                    break;
                }
            } else if lower[at..].starts_with("<div")
                && lower[at + 4..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_whitespace() || c == '>')
            {
                depth += 1;
            }
            let Some(close) = lower[at..].find('>') else {
                break;
            };
            cursor = at + close + 1;
        }
        &html[found.end()..end.min(html.len())]
    } else {
        html
    };
    (title, html_to_text(body))
}

fn get_wechat_article_full_text(args: &Map<String, Value>) -> Result<Value, &'static str> {
    only(args, &["url", "offset", "max_chars"])?;
    let url = required_text(args, "url", 1, 8192)?;
    let wanted = normalize_wechat_url(&url).ok_or("Invalid public WeChat article URL.")?;
    let offset = int_or(args, "offset", 0, 4_194_304, 0)? as usize;
    let max_chars = int_or(args, "max_chars", 1, 6_000, 5_000)? as usize;
    let Some(html) = read_cached_article_html(&wanted) else {
        return Ok(json!({
            "status":"not_cached","error":"local_wechat_article_cache_miss","item":null,
            "content":"","total_characters":0,"offset":offset,"next_offset":null
        }));
    };
    let (title, text) = extract_article(&html);
    let total = text.chars().count();
    let content = text.chars().skip(offset).take(max_chars).collect::<String>();
    let end = (offset + content.chars().count()).min(total);
    Ok(json!({
        "status":"full_text","error":"",
        "item":{"url":wanted,"title":title,"content_status":"full_text",
                "content_source":"local_wechat_cache"},
        "content":content,"total_characters":total,"offset":offset,
        "next_offset":if end<total {Some(end)} else {None}
    }))
}

pub(crate) fn call(
    name: &str,
    args: &Map<String, Value>,
    store: &Store,
    events: Option<&EventStore>,
    plugin: &Plugin,
    scope: Option<&AccountScope>,
    is_live: bool,
) -> Result<Value, &'static str> {
    match name {
        "list_accounts" => list_accounts(args, scope, store),
        "list_sources" => list_sources(args, scope, store),
        "get_source_status" => get_source_status(args, scope, store, is_live),
        "get_message" => get_message(args, store, scope),
        "get_quoted_message_context" => get_quoted(args, store, scope),
        "list_group_members" => list_group_members(args, store, scope),
        "get_wechat_article_full_text" => get_wechat_article_full_text(args),
        "list_imports" => {
            let events = events.ok_or("Import catalog unavailable.")?;
            list_imports(args, events, plugin, scope)
        }
        "get_import_status" => {
            let events = events.ok_or("Import catalog unavailable.")?;
            get_import_status(args, events, plugin, scope)
        }
        "list_campus_sources" => {
            let events = events.ok_or("Campus store unavailable.")?;
            list_campus_sources(args, plugin, events)
        }
        "get_campus_briefing" => {
            let events = events.ok_or("Campus store unavailable.")?;
            get_campus_briefing(args, plugin, events)
        }
        "get_campus_information" => {
            let events = events.ok_or("Campus store unavailable.")?;
            get_campus_information(args, plugin, events)
        }
        "search_campus_information" => {
            let events = events.ok_or("Campus store unavailable.")?;
            search_campus_information(args, plugin, events)
        }
        "get_annual_report" => get_annual_report(args, store, scope),
        "get_pair_report" => get_pair_report(args, store, scope),
        "get_relationship_timeline" => get_relationship_timeline(args, store, scope),
        "get_relationship_achievements" => get_relationship_achievements(args, store, scope),
        "list_relationship_footprint" => list_relationship_footprint(args, store, scope),
        "list_private_chat_profiles" => {
            chat_profiles(args, store, scope, chat_analytics::ProfileKind::Private)
        }
        "list_group_chat_profiles" => {
            chat_profiles(args, store, scope, chat_analytics::ProfileKind::Group)
        }
        _ => Err("Unknown or ungranted tool."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::PluginKind;

    fn plugin(permissions: &[Permission], scope: Option<AccountScope>) -> Plugin {
        Plugin {
            id: "local.http-bridge".into(),
            kind: PluginKind::Tool,
            permissions: permissions.iter().copied().collect(),
            account_scope: scope,
            campus_profile: None,
        }
    }

    fn scoped_plugin(permissions: &[Permission], scope: AccountScope) -> Plugin {
        Plugin {
            id: "local.scoped".into(),
            kind: PluginKind::ScopedTool,
            permissions: permissions.iter().copied().collect(),
            account_scope: Some(scope),
            campus_profile: None,
        }
    }

    fn seeded() -> (tempfile::TempDir, EventStore, Store) {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        std::fs::create_dir(&live).unwrap();
        let events = EventStore::init(&live).unwrap();
        let db = events.write_connection().unwrap();
        db.execute_batch(
            "INSERT INTO messages(platform,account_id,id,conversation_id,sender_id,sender_name,
                timestamp,type,text,is_self) VALUES(
                'wechat','wxid_fixture','m1','room@chatroom','wxid_alice','Alice',
                1700000000,'text','hello world',0);
             INSERT OR REPLACE INTO conversations(platform,account_id,id,title,kind,member_count)
                VALUES('wechat','wxid_fixture','room@chatroom','Fixture Room','group',2);
             INSERT OR REPLACE INTO contacts(platform,account_id,id,name,kind)
                VALUES('wechat','wxid_fixture','wxid_alice','Alice','friend');
             CREATE TABLE IF NOT EXISTS native_campus_articles(
                profile TEXT,id TEXT,url TEXT,title TEXT,published_at TEXT,summary TEXT,
                source_id TEXT,source_name TEXT,category TEXT,content TEXT,search_text TEXT,
                digest BLOB,PRIMARY KEY(profile,id));
             CREATE TABLE IF NOT EXISTS native_campus_receipts(
                profile TEXT,token TEXT,created INTEGER,unchanged INTEGER,PRIMARY KEY(profile,token));
             CREATE INDEX IF NOT EXISTS native_campus_date
                ON native_campus_articles(profile,published_at DESC,id);",
        )
        .unwrap();
        drop(db);
        let store = Store::open_live(events.clone()).unwrap();
        (dir, events, store)
    }

    #[test]
    fn definitions_and_permissions_cover_all_non_moment_tools() {
        assert_eq!(TOOLS.len(), 20);
        for name in TOOLS {
            assert!(definition(name, true, None).is_some(), "{name}");
        }
        let p = plugin(
            &[
                Permission::Messages,
                Permission::McpSources,
                Permission::CampusRead,
                Permission::ImportsRead,
                Permission::AnnualReport,
                Permission::PairReport,
                Permission::RelationshipRead,
                Permission::AnalyticsProfiles,
            ],
            None,
        );
        for name in TOOLS {
            assert!(permitted(name, &p), "{name}");
        }
    }

    #[test]
    fn strict_args_and_cross_account_scope_are_rejected() {
        let (_dir, events, store) = seeded();
        let scope = AccountScope {
            platform: "wechat".into(),
            account_id: "wxid_other".into(),
        };
        let p = scoped_plugin(&[Permission::Messages], scope.clone());
        let mut args = Map::new();
        args.insert("message_id".into(), json!("m1"));
        args.insert("unknown".into(), json!(true));
        assert!(call("get_message", &args, &store, Some(&events), &p, Some(&scope), true).is_err());
        let mut args = Map::new();
        args.insert("message_id".into(), json!("m1"));
        assert!(call("get_message", &args, &store, Some(&events), &p, Some(&scope), true).is_err());
        let good_scope = AccountScope {
            platform: "wechat".into(),
            account_id: "wxid_fixture".into(),
        };
        let p = scoped_plugin(&[Permission::Messages], good_scope.clone());
        let value = call("get_message", &args, &store, Some(&events), &p, Some(&good_scope), true)
            .unwrap();
        assert_eq!(value["id"], "m1");
        assert_eq!(value["conversation_title"], "Fixture Room");
    }

    #[test]
    fn group_members_accounts_sources_and_coverage_are_bounded_and_exact() {
        let (_dir, events, store) = seeded();
        let scope = AccountScope {
            platform: "wechat".into(),
            account_id: "wxid_fixture".into(),
        };
        let p = plugin(&[Permission::Messages, Permission::McpSources], None);
        let mut args = Map::new();
        args.insert("platform".into(), json!("wechat"));
        args.insert("account_id".into(), json!("wxid_fixture"));
        args.insert("conversation_id".into(), json!("room@chatroom"));
        let members = call("list_group_members", &args, &store, Some(&events), &p, None, true)
            .unwrap();
        assert_eq!(members["items"][0]["id"], "wxid_alice");
        let mut accounts_args = Map::new();
        accounts_args.insert("platform".into(), json!("wechat"));
        let accounts =
            call("list_accounts", &accounts_args, &store, Some(&events), &p, None, true).unwrap();
        assert_eq!(accounts["total"], 1);
        let mut status_args = Map::new();
        status_args.insert("platform".into(), json!("wechat"));
        status_args.insert("account_id".into(), json!("wxid_fixture"));
        let status =
            call("get_source_status", &status_args, &store, Some(&events), &p, None, true).unwrap();
        assert_eq!(status["items"][0]["total_messages"], 1);
        assert_eq!(status["items"][0]["fts_enabled"], false);
        assert_eq!(status["items"][0]["has_error"], false);
        let _ = scope;
    }

    #[test]
    fn article_cache_reader_handles_blockfile_and_rejects_non_wechat_urls() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut data = vec![0_u8; 8192 + 256];
        data[0..4].copy_from_slice(&0xC104CAC3_u32.to_le_bytes());
        data[12..16].copy_from_slice(&256_u32.to_le_bytes());
        let entry = 8192;
        let url = b"https://mp.weixin.qq.com/s/example";
        let headers = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\n";
        let html = b"<html><head><title>Fixture title</title></head><body><div id=\"js_content\"><p>Hello &amp; world</p></div></body></html>";
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, html).unwrap();
        let compressed = gz.finish().unwrap();
        std::fs::write(root.join("f_000001"), headers).unwrap();
        std::fs::write(root.join("f_000002"), &compressed).unwrap();
        let entry = &mut data[entry..entry + 256];
        entry[20..24].copy_from_slice(&0_i32.to_le_bytes());
        entry[32..36].copy_from_slice(&(url.len() as i32).to_le_bytes());
        entry[36..40].copy_from_slice(&0_u32.to_le_bytes());
        entry[40..44].copy_from_slice(&(headers.len() as i32).to_le_bytes());
        entry[44..48].copy_from_slice(&(compressed.len() as i32).to_le_bytes());
        entry[56..60].copy_from_slice(&0x8000_0001_u32.to_le_bytes());
        entry[60..64].copy_from_slice(&0x8000_0002_u32.to_le_bytes());
        entry[96..96 + url.len()].copy_from_slice(url);
        std::fs::write(root.join("data_1"), data).unwrap();
        let html = read_cache_html(root, "https://mp.weixin.qq.com/s/example").unwrap();
        let (title, text) = extract_article(&html);
        assert_eq!(title, "Fixture title");
        assert_eq!(text, "Hello & world");
        assert!(normalize_wechat_url("https://example.com/s/x").is_none());
        assert!(normalize_wechat_url("https://mp.weixin.qq.com/s?__biz=1").is_some());
    }

    #[test]
    fn article_cache_rejects_oversized_inline_key_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut data = vec![0_u8; 8192 + 256];
        data[0..4].copy_from_slice(&0xC104CAC3_u32.to_le_bytes());
        data[12..16].copy_from_slice(&256_u32.to_le_bytes());
        let entry = &mut data[8192..8448];
        entry[20..24].copy_from_slice(&0_i32.to_le_bytes());
        entry[32..36].copy_from_slice(&500_i32.to_le_bytes());
        entry[36..40].copy_from_slice(&0_u32.to_le_bytes());
        std::fs::write(root.join("data_1"), data).unwrap();
        assert!(
            read_cache_html(root, "https://mp.weixin.qq.com/s/example").is_none()
        );
    }

    #[test]
    fn source_status_reports_partial_index_counts_instead_of_exists() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        std::fs::create_dir(&live).unwrap();
        let events = EventStore::init(&live).unwrap();
        events
            .write_connection()
            .unwrap()
            .execute_batch(
                "INSERT INTO messages(platform,account_id,id,conversation_id,timestamp,type,text,is_self)
                 VALUES('wechat','wxid_fixture','a','room',1,'text','one',0),
                       ('wechat','wxid_fixture','b','room',2,'text','two',0);",
            )
            .unwrap();
        crate::message_index::prepare(&events).unwrap();
        let store = Store::open_live(events.clone()).unwrap();
        let p = plugin(&[Permission::Messages, Permission::McpSources], None);
        let mut args = Map::new();
        args.insert("platform".into(), json!("wechat"));
        args.insert("account_id".into(), json!("wxid_fixture"));
        let status =
            call("get_source_status", &args, &store, Some(&events), &p, None, true).unwrap();
        let item = &status["items"][0];
        assert_eq!(item["fts_enabled"], true);
        assert_eq!(item["total_messages"], 2);
        assert_eq!(item["fts_indexed_count"], 0);
        assert_eq!(item["vector_indexed_count"], 0);
        assert_eq!(item["coverage"]["available"], true);
        assert_eq!(item["coverage"]["index_complete"], false);
        events
            .write_connection()
            .unwrap()
            .execute_batch(
                "INSERT INTO native_message_embeddings(index_id,platform,account_id,message_id,model_id,content_hash,vector)
                 VALUES(1,'wechat','wxid_fixture','a','fixture',X'00',X'00'),
                       (2,'wechat','wxid_fixture','b','fixture',X'00',X'00');
                 INSERT INTO native_message_fts(rowid,text) VALUES(1,'one'),(2,'two');",
            )
            .unwrap();
        let status =
            call("get_source_status", &args, &store, Some(&events), &p, None, true).unwrap();
        let item = &status["items"][0];
        assert_eq!(item["fts_indexed_count"], 2);
        assert_eq!(item["vector_indexed_count"], 2);
        assert_eq!(item["coverage"]["index_complete"], true);
    }

    #[test]
    fn analytics_relationship_and_quote_tools_use_exact_scope_and_bounds() {
        let (_dir, events, store) = seeded();
        events
            .write_connection()
            .unwrap()
            .execute_batch(
                "INSERT OR REPLACE INTO conversations(platform,account_id,id,title,kind,member_count)
                    VALUES('wechat','wxid_fixture','dm','Direct','private',2);
                 INSERT INTO messages(platform,account_id,id,conversation_id,sender_id,sender_name,
                    timestamp,type,text,is_self,extra) VALUES
                    ('wechat','wxid_fixture','p1','dm','wxid_alice','Alice',1700000000,'text','hi',0,NULL),
                    ('wechat','wxid_fixture','p2','dm','wxid_fixture','Me',1700000100,'text','reply',1,NULL),
                    ('wechat','wxid_fixture','q1','dm','wxid_alice','Alice',1700000200,'text','quoted',0,
                        '{\"wechat_quote\":{\"target_server_id\":\"38\"},\"_hub_wechat_server_id\":\"39\"}'),
                    ('wechat','wxid_fixture','q2','dm','wxid_fixture','Me',1700000050,'text','target',1,
                        '{\"_hub_wechat_server_id\":\"38\"}');",
            )
            .unwrap();
        let p = plugin(
            &[
                Permission::Messages,
                Permission::AnnualReport,
                Permission::PairReport,
                Permission::RelationshipRead,
                Permission::AnalyticsProfiles,
            ],
            None,
        );
        let base = |extra: &[(&str, Value)]| {
            let mut args = Map::new();
            args.insert("platform".into(), json!("wechat"));
            args.insert("account_id".into(), json!("wxid_fixture"));
            for (key, value) in extra {
                args.insert((*key).into(), value.clone());
            }
            args
        };
        let quoted = call(
            "get_quoted_message_context",
            &base(&[
                ("conversation_id", json!("dm")),
                ("referencing_message_id", json!("q1")),
                ("before", json!(1)),
                ("after", json!(1)),
            ]),
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert_eq!(quoted["target_message_id"], "q2");
        let quoted_text = quoted.to_string();
        assert!(!quoted_text.contains("_hub_wechat_server_id"));
        assert!(!quoted_text.contains("target_server_id"));
        let annual = call(
            "get_annual_report",
            &base(&[]),
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert_eq!(annual["total_messages"], 5);
        assert!(annual.get("items").is_none());
        let pair = call(
            "get_pair_report",
            &base(&[("conversation_id", json!("dm"))]),
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert_eq!(pair["total_messages"], 4);
        let timeline = call(
            "get_relationship_timeline",
            &base(&[
                ("conversation_id", json!("dm")),
                ("limit", json!(10)),
                ("offset", json!(0)),
            ]),
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert!(!timeline["items"].as_array().unwrap().is_empty());
        let achievements = call(
            "get_relationship_achievements",
            &base(&[("conversation_id", json!("dm"))]),
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert_eq!(achievements["available"], true);
        let footprint = call(
            "list_relationship_footprint",
            &base(&[("limit", json!(10)), ("offset", json!(0))]),
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert_eq!(footprint["items"].as_array().unwrap().len(), 2);
        let private = call(
            "list_private_chat_profiles",
            &base(&[("limit", json!(10)), ("offset", json!(0))]),
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert_eq!(private["items"][0]["conversation_id"], "dm");
        let group = call(
            "list_group_chat_profiles",
            &base(&[("limit", json!(10)), ("offset", json!(0))]),
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert_eq!(group["items"][0]["conversation_id"], "room@chatroom");
    }

    #[test]
    fn campus_and_import_tools_read_bounded_sanitized_local_data() {
        let (_dir, events, store) = seeded();
        let item_id = "a".repeat(64);
        let job_id = "b".repeat(64);
        events
            .write_connection()
            .unwrap()
            .execute_batch(&format!(
                "INSERT INTO native_campus_articles(profile,id,url,title,published_at,summary,
                    source_id,source_name,category,content,search_text,digest) VALUES(
                    'sysu','{item_id}','https://jwb.sysu.edu.cn/info/1.htm','Fixture Notice',
                    '2026-01-02','Summary','jwb','JWB','teaching','Body text',
                    'fixture notice body text',zeroblob(32));
                 CREATE TABLE native_local_import_jobs (
                    owner TEXT NOT NULL, job TEXT NOT NULL, confirmation TEXT NOT NULL,
                    phase TEXT NOT NULL CHECK(phase IN ('prepared','committing','committed','cancelled','conflict')),
                    payload TEXT, total INTEGER NOT NULL CHECK(total > 0), created INTEGER, unchanged INTEGER,
                    PRIMARY KEY(owner, job),
                    CHECK ((phase IN ('prepared','committing') AND payload IS NOT NULL) OR
                           (phase NOT IN ('prepared','committing') AND payload IS NULL)),
                    CHECK ((phase='committed' AND created IS NOT NULL AND unchanged IS NOT NULL) OR
                           (phase!='committed' AND created IS NULL AND unchanged IS NULL))
                 ) WITHOUT ROWID;
                 CREATE INDEX native_local_import_pending ON native_local_import_jobs(phase, owner);
                 INSERT INTO native_local_import_jobs(owner,job,confirmation,phase,payload,total,created,unchanged)
                    VALUES('owner','{job_id}','secret-confirmation','committed',NULL,2,1,1);"
            ))
            .unwrap();
        let p = plugin(&[Permission::CampusRead, Permission::ImportsRead], None);
        let mut sources_args = Map::new();
        sources_args.insert("profile".into(), json!("sysu"));
        let sources = call(
            "list_campus_sources",
            &sources_args,
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert_eq!(sources["total"], 1);
        assert_eq!(sources["items"][0]["id"], "jwb");
        let mut item_args = sources_args.clone();
        item_args.insert("item_id".into(), json!(item_id));
        let item = call(
            "get_campus_information",
            &item_args,
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert_eq!(item["title"], "Fixture Notice");
        let mut search_args = sources_args.clone();
        search_args.insert("query".into(), json!("fixture"));
        let search = call(
            "search_campus_information",
            &search_args,
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert_eq!(search["total"], 1);
        let mut briefing_args = sources_args.clone();
        briefing_args.insert("section".into(), json!("sources"));
        let briefing = call(
            "get_campus_briefing",
            &briefing_args,
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert_eq!(briefing["total"], 1);
        let mut imports_args = Map::new();
        imports_args.insert("limit".into(), json!(10));
        imports_args.insert("offset".into(), json!(0));
        let imports = call(
            "list_imports",
            &imports_args,
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        let imports_text = imports.to_string();
        assert!(!imports_text.contains("secret-confirmation"));
        assert!(!imports_text.contains("payload"));
        assert_eq!(imports["items"][0]["job_id"], job_id);
        let mut status_args = Map::new();
        status_args.insert("job_id".into(), json!(job_id));
        let status = call(
            "get_import_status",
            &status_args,
            &store,
            Some(&events),
            &p,
            None,
            true,
        )
        .unwrap();
        assert_eq!(status["phase"], "committed");
        assert!(status.get("confirmation").is_none());
    }

}
