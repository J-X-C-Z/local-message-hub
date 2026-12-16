//! Scoped message-media lookup and local WeChat V2 container decoding.

use crate::{
    plugins::{Permission, Plugin},
    store::Store,
};
use rusqlite::types::Value as Sql;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::OnceLock,
};

const MAX_MEDIA_BYTES: usize = 64 * 1024 * 1024;
const MAX_LIST_ITEMS: usize = 100;
const V2_MAGIC: &[u8; 6] = b"\x07\x08V2\x08\x07";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tool {
    ListMedia,
    GetAttachment,
    DownloadAttachment,
    GetContactAvatar,
    GetQqCacheResource,
    ListQqCacheResources,
    GetQqForwardAttachment,
    ListQqForwardAttachments,
    GetWechatSourceMedia,
    ListWechatSourceMedia,
}

pub(crate) const TOOLS: &[Tool] = &[
    Tool::ListMedia,
    Tool::GetAttachment,
    Tool::DownloadAttachment,
    Tool::GetContactAvatar,
    Tool::GetQqCacheResource,
    Tool::ListQqCacheResources,
    Tool::GetQqForwardAttachment,
    Tool::ListQqForwardAttachments,
    Tool::GetWechatSourceMedia,
    Tool::ListWechatSourceMedia,
];

impl Tool {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ListMedia => "list_media",
            Self::GetAttachment => "get_attachment",
            Self::DownloadAttachment => "download_attachment",
            Self::GetContactAvatar => "get_contact_avatar",
            Self::GetQqCacheResource => "get_qq_cache_resource",
            Self::ListQqCacheResources => "list_qq_cache_resources",
            Self::GetQqForwardAttachment => "get_qq_forward_attachment",
            Self::ListQqForwardAttachments => "list_qq_forward_attachments",
            Self::GetWechatSourceMedia => "get_wechat_source_media",
            Self::ListWechatSourceMedia => "list_wechat_source_media",
        }
    }

    pub(crate) fn permitted(self, plugin: &Plugin) -> bool {
        plugin.permissions.contains(&Permission::Media)
            && plugin.permissions.contains(&Permission::Messages)
    }

    fn platform_filter(self) -> Option<&'static str> {
        match self {
            Self::GetQqCacheResource
            | Self::ListQqCacheResources
            | Self::GetQqForwardAttachment
            | Self::ListQqForwardAttachments => Some("qq"),
            Self::GetWechatSourceMedia | Self::ListWechatSourceMedia => Some("wechat"),
            _ => None,
        }
    }

    fn is_avatar(self) -> bool {
        self == Self::GetContactAvatar
    }

    fn is_get(self) -> bool {
        matches!(
            self,
            Self::GetAttachment
                | Self::DownloadAttachment
                | Self::GetQqCacheResource
                | Self::GetQqForwardAttachment
                | Self::GetWechatSourceMedia
        )
    }

    pub(crate) fn definition(self, annotated: bool, scope: Option<&crate::plugins::AccountScope>) -> Value {
        let mut properties = serde_json::Map::new();
        let mut required = Vec::new();
        let platform = scope.map(|s| s.platform.clone()).unwrap_or_else(|| "wechat".into());
        let platforms: Vec<String> = if scope.is_some() {
            vec![platform.clone()]
        } else if self.platform_filter().is_some() {
            vec![self.platform_filter().unwrap().into()]
        } else {
            crate::store::PLATFORMS.iter().map(|p| (*p).to_owned()).collect()
        };
        properties.insert("platform".into(), json!({"type":"string", "enum":platforms}));
        if scope.is_none() {
            required.push("platform".into());
        }
        if let Some(scope) = scope {
            required.retain(|name| name != "platform");
            properties.insert("platform".into(), json!({"type":"string","const":scope.platform}));
        }
        properties.insert(
            "account_id".into(),
            if let Some(scope) = scope {
                json!({"type":"string","const":scope.account_id})
            } else {
                json!({"type":"string","minLength":1,"maxLength":256})
            },
        );
        if scope.is_none() {
            required.push("account_id".into());
        }
        let mut add = |name: &str, required_field: bool, schema: Value| {
            properties.insert(name.to_owned(), schema);
            if required_field {
                required.push(name.to_owned());
            }
        };
        if self.is_avatar() {
            add("contact_id", true, json!({"type":"string","minLength":1,"maxLength":256}));
        } else if self.is_get() {
            add("conversation_id", true, json!({"type":"string","minLength":1,"maxLength":1024}));
            add("message_id", true, json!({"type":"string","minLength":1,"maxLength":1024}));
            add("attachment_index", false, json!({"type":"integer","minimum":0,"maximum":31}));
            add(
                "kind",
                false,
                json!({"type":"string","enum":["image","sticker","emoji","file","video","voice","avatar"]}),
            );
        } else {
            add("conversation_id", false, json!({"type":"string","minLength":1,"maxLength":1024}));
            add("message_id", false, json!({"type":"string","minLength":1,"maxLength":1024}));
            add(
                "kind",
                false,
                json!({"type":"string","enum":["image","sticker","emoji","file","video","voice"]}),
            );
            add("limit", false, json!({"type":"integer","minimum":1,"maximum":100}));
            add("offset", false, json!({"type":"integer","minimum":0,"maximum":100000}));
        }
        let description = match self {
            Self::ListMedia => "List scoped message media metadata and short-lived download links.",
            Self::GetAttachment => "Get one attachment by exact message ID and selector.",
            Self::DownloadAttachment => "Resolve one attachment by exact message ID for download.",
            Self::GetContactAvatar => "Resolve one contact avatar with exact account scope.",
            _ if self.is_get() => "Resolve one scoped local media resource by exact message ID.",
            _ => "List scoped local media resources with short-lived download links.",
        };
        let mut value = json!({
            "name":self.name(),
            "description":description,
            "inputSchema":{
                "type":"object",
                "additionalProperties":false,
                "required":required,
                "properties":properties
            }
        });
        if annotated {
            value["annotations"] = json!({
                "readOnlyHint":true,
                "destructiveHint":false,
                "idempotentHint":true,
                "openWorldHint":false
            });
        }
        value
    }

    pub(crate) fn decode_args(
        self,
        args: &serde_json::Map<String, Value>,
        scope: Option<&crate::plugins::AccountScope>,
    ) -> Result<MediaArgs, &'static str> {
        let allowed: BTreeSet<&str> = if self.is_avatar() {
            ["platform", "account_id", "contact_id"].into_iter().collect()
        } else if self.is_get() {
            [
                "platform",
                "account_id",
                "conversation_id",
                "message_id",
                "attachment_index",
                "kind",
            ]
            .into_iter()
            .collect()
        } else {
            [
                "platform",
                "account_id",
                "conversation_id",
                "message_id",
                "kind",
                "limit",
                "offset",
            ]
            .into_iter()
            .collect()
        };
        if args.keys().any(|key| !allowed.contains(key.as_str())) {
            return Err("Unknown media tool argument.");
        }
        let text = |name: &str, required: bool, max: usize| -> Result<Option<String>, &'static str> {
            let Some(value) = args.get(name) else {
                return if required { Err("A required tool argument is missing.") } else { Ok(None) };
            };
            let Some(value) = value.as_str() else { return Err("Invalid media tool argument."); };
            if value.is_empty() || value.len() > max || value.trim() != value || value.contains('\0') {
                return Err("Invalid media tool argument.");
            }
            Ok(Some(value.to_owned()))
        };
        let platform = scope
            .map(|s| s.platform.clone())
            .or(text("platform", true, 32)?)
            .ok_or("A required tool argument is missing.")?;
        if Some(platform.as_str()) != self.platform_filter()
            && self.platform_filter().is_some()
            || !crate::store::PLATFORMS.contains(&platform.as_str())
            || platform == "all"
        {
            return Err("Invalid or ungranted media platform.");
        }
        let account_id = scope
            .map(|s| s.account_id.clone())
            .or(text("account_id", true, 256)?)
            .ok_or("A required tool argument is missing.")?;
        if args.get("platform").and_then(Value::as_str).is_some_and(|p| p != platform)
            || args.get("account_id").and_then(Value::as_str).is_some_and(|a| a != account_id)
        {
            return Err("Invalid or ungranted account scope.");
        }
        let kind = text("kind", false, 32)?;
        if let Some(kind) = &kind {
            let allowed_kind = ["image", "sticker", "emoji", "file", "video", "voice", "avatar"];
            if !allowed_kind.contains(&kind.as_str()) {
                return Err("Invalid media selector.");
            }
        }
        let number = |name: &str, default: i64, min: i64, max: i64| -> Result<i64, &'static str> {
            let Some(value) = args.get(name) else { return Ok(default); };
            let Some(value) = value.as_i64() else { return Err("Invalid media tool argument."); };
            if !(min..=max).contains(&value) { return Err("Invalid media tool argument."); }
            Ok(value)
        };
        Ok(MediaArgs {
            platform,
            account_id,
            conversation_id: text("conversation_id", self.is_get(), 1024)?,
            message_id: text("message_id", self.is_get(), 1024)?,
            contact_id: text("contact_id", self.is_avatar(), 256)?,
            kind,
            attachment_index: number("attachment_index", 0, 0, 31)? as usize,
            limit: number("limit", 50, 1, MAX_LIST_ITEMS as i64)? as i64,
            offset: number("offset", 0, 0, 100_000)? as i64,
        })
    }
}

pub(crate) struct MediaArgs {
    pub(crate) platform: String,
    pub(crate) account_id: String,
    pub(crate) conversation_id: Option<String>,
    pub(crate) message_id: Option<String>,
    pub(crate) contact_id: Option<String>,
    pub(crate) kind: Option<String>,
    pub(crate) attachment_index: usize,
    pub(crate) limit: i64,
    pub(crate) offset: i64,
}

pub(crate) fn call(tool: Tool, args: &MediaArgs, store: &Store) -> Result<Value, &'static str> {
    if tool.is_avatar() {
        return contact_avatar(args, store);
    }
    if tool.is_get() {
        return get_attachment(tool, args, store);
    }
    list_media(tool, args, store)
}

fn private_locators_enabled() -> bool {
    std::env::var("LMH_RS_MEDIA_PRIVATE").ok().as_deref() == Some("1")
}

fn list_media(tool: Tool, args: &MediaArgs, store: &Store) -> Result<Value, &'static str> {
    let db = store.connection().map_err(|_| "Local query failed.")?;
    let mut clauses = vec![
        "m.platform = ?".to_owned(),
        "m.account_id = ?".to_owned(),
        "m.type IN ('image','sticker','emoji','file','video','voice')".to_owned(),
    ];
    let mut values = vec![Sql::Text(args.platform.clone()), Sql::Text(args.account_id.clone())];
    if let Some(conversation_id) = &args.conversation_id {
        clauses.push("m.conversation_id = ?".into());
        values.push(Sql::Text(conversation_id.clone()));
    }
    if let Some(message_id) = &args.message_id {
        clauses.push("m.id = ?".into());
        values.push(Sql::Text(message_id.clone()));
    }
    if let Some(kind) = &args.kind {
        clauses.push("m.type = ?".into());
        values.push(Sql::Text(kind.clone()));
    }
    let limit = args.limit.clamp(1, 100);
    values.push(Sql::Integer(limit + 1));
    values.push(Sql::Integer(args.offset));
    let sql = format!(
        "SELECT m.id,m.platform,m.account_id,m.conversation_id,m.sender_id,m.sender_name,
                m.timestamp,m.type,m.media_url,m.file_name,m.extra
         FROM messages m WHERE {} ORDER BY m.timestamp DESC,m.rowid DESC LIMIT ? OFFSET ?",
        clauses.join(" AND ")
    );
    let mut stmt = db.prepare(&sql).map_err(|_| "Local query failed.")?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(values.iter()), media_row)
        .map_err(|_| "Local query failed.")?;
    let mut items = Vec::new();
    for row in rows {
        items.push(row.map_err(|_| "Local query failed.")?);
    }
    let has_more = items.len() > limit as usize;
    items.truncate(limit as usize);
    Ok(json!({
        "items":items.iter().map(|row| public_item(row, 0, 0)).collect::<Vec<_>>(),
        "total":items.len(),
        "has_more":has_more,
        "tool":tool.name()
    }))
}

fn get_attachment(tool: Tool, args: &MediaArgs, store: &Store) -> Result<Value, &'static str> {
    let conversation = args.conversation_id.as_deref().ok_or("A required tool argument is missing.")?;
    let message = args.message_id.as_deref().ok_or("A required tool argument is missing.")?;
    let db = store.connection().map_err(|_| "Local query failed.")?;
    let mut sql = "SELECT m.id,m.platform,m.account_id,m.conversation_id,m.sender_id,m.sender_name,
                          m.timestamp,m.type,m.media_url,m.file_name,m.extra
                   FROM messages m
                   WHERE m.platform=? AND m.account_id=? AND m.conversation_id=? AND m.id=?
                     AND m.type IN ('image','sticker','emoji','file','video','voice')".to_owned();
    let mut values = vec![
        Sql::Text(args.platform.clone()),
        Sql::Text(args.account_id.clone()),
        Sql::Text(conversation.to_owned()),
        Sql::Text(message.to_owned()),
    ];
    if let Some(kind) = &args.kind {
        sql.push_str(" AND m.type=?");
        values.push(Sql::Text(kind.clone()));
    }
    let row = db
        .query_row(&sql, rusqlite::params_from_iter(values.iter()), media_row)
        .map_err(|error| {
            if error == rusqlite::Error::QueryReturnedNoRows {
                "Attachment not found for the exact message scope."
            } else {
                "Local query failed."
            }
        })?;
    if args.attachment_index != 0 {
        return Err("Attachment selector did not match.");
    }
    Ok(json!({
        "items":[public_item(&row, 0, if tool == Tool::DownloadAttachment { 1 } else { 0 })],
        "total":1,
        "has_more":false,
        "tool":tool.name()
    }))
}

fn contact_avatar(args: &MediaArgs, store: &Store) -> Result<Value, &'static str> {
    let contact_id = args.contact_id.as_deref().ok_or("A required tool argument is missing.")?;
    let db = store.connection().map_err(|_| "Local query failed.")?;
    let row = db
        .query_row(
            "SELECT id,avatar_url FROM contacts WHERE platform=? AND account_id=? AND id=?",
            rusqlite::params![args.platform, args.account_id, contact_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .map_err(|error| {
            if error == rusqlite::Error::QueryReturnedNoRows {
                "Contact not found for the exact account scope."
            } else {
                "Local query failed."
            }
        })?;
    let mut item = json!({
        "id":row.0,
        "platform":args.platform,
        "account_id":args.account_id,
        "contact_id":row.0,
        "type":"avatar",
        "kind":"avatar",
        "attachment_index":0,
        "media":{"kind":"avatar","available":false}
    });
    if private_locators_enabled() {
        item["_media_url"] = json!(row.1);
    }
    if row.1.is_none() {
        item["media"]["error"] = json!("avatar_missing");
    }
    Ok(json!({"items":[item],"total":1,"has_more":false,"tool":"get_contact_avatar"}))
}

struct MediaRow {
    id: String,
    platform: String,
    account_id: String,
    conversation_id: String,
    sender_id: Option<String>,
    sender_name: Option<String>,
    timestamp: i64,
    kind: String,
    media_url: Option<String>,
    file_name: Option<String>,
    extra: Option<String>,
}

fn media_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MediaRow> {
    Ok(MediaRow {
        id: row.get(0)?,
        platform: row.get(1)?,
        account_id: row.get(2)?,
        conversation_id: row.get(3)?,
        sender_id: row.get(4)?,
        sender_name: row.get(5)?,
        timestamp: row.get(6)?,
        kind: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
        media_url: row.get(8)?,
        file_name: row.get(9)?,
        extra: row.get(10)?,
    })
}

fn public_item(row: &MediaRow, attachment_index: usize, download: usize) -> Value {
    let extra: Option<Value> = row.extra.as_deref().and_then(|s| serde_json::from_str(s).ok());
    let extra_object = extra.as_ref().and_then(Value::as_object);
    let size = extra_object.and_then(|e| e.get("file_size")).and_then(Value::as_u64);
    let extra_name = extra_object.and_then(|e| e.get("file_name")).and_then(Value::as_str);
    let safe_name = row
        .file_name
        .as_deref()
        .or(extra_name)
        .map(safe_file_name);
    let mut item = json!({
        "id":row.id,
        "message_id":row.id,
        "platform":row.platform,
        "account_id":row.account_id,
        "conversation_id":row.conversation_id,
        "sender_id":row.sender_id,
        "sender_name":row.sender_name,
        "timestamp":row.timestamp,
        "type":row.kind,
        "kind":row.kind,
        "attachment_index":attachment_index,
        "file_name":safe_name,
        "size":size,
        "media":{
            "kind":row.kind,
            "attachment_index":attachment_index,
            "available":false
        }
    });
    if download == 1 {
        item["download_requested"] = json!(true);
    }
    if private_locators_enabled() {
        item["_media_url"] = json!(row.media_url);
        item["_extra"] = extra.unwrap_or(Value::Null);
    }
    item
}

fn safe_file_name(name: &str) -> String {
    name.rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .take(160)
        .collect()
}

#[derive(Clone)]
pub(crate) struct WeChatImageKey {
    key: [u8; 16],
    xor: u8,
}

impl WeChatImageKey {
    pub(crate) fn from_env() -> Result<Option<Self>, &'static str> {
        let value = match std::env::var("LMH_WECHAT_IMAGE_KEY") {
            Ok(value) => value,
            Err(std::env::VarError::NotPresent) => return Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => return Err("wechat_image_key_invalid"),
        };
        if value.is_empty() {
            return Ok(None);
        }
        let key = value.trim();
        let bytes = if key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit()) {
            hex::decode(key).map_err(|_| "wechat_image_key_invalid")?
        } else if key.len() == 16 && key.is_ascii() && key.bytes().all(|b| (32..=126).contains(&b)) {
            key.as_bytes().to_vec()
        } else {
            return Err("wechat_image_key_invalid");
        };
        let key: [u8; 16] = bytes.try_into().map_err(|_| "wechat_image_key_invalid")?;
        let xor = match std::env::var("LMH_WECHAT_IMAGE_XOR") {
            Ok(value) if !value.trim().is_empty() => {
                let value = value.trim();
                let parsed = if let Some(hex) = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")) {
                    u8::from_str_radix(hex, 16).ok()
                } else {
                    value.parse::<u8>().ok()
                };
                parsed.ok_or("wechat_image_key_invalid")?
            }
            Ok(_) | Err(std::env::VarError::NotPresent) => 0x88,
            Err(std::env::VarError::NotUnicode(_)) => return Err("wechat_image_key_invalid"),
        };
        Ok(Some(Self { key, xor }))
    }

    #[cfg(test)]
    fn for_test(key: &[u8; 16]) -> Self {
        Self { key: *key, xor: 0x88 }
    }
}

#[derive(Debug)]
pub(crate) enum V2Error {
    MissingKey,
    InvalidKey,
    NotV2,
    InvalidContainer,
    InvalidPadding,
    UnsupportedImage,
}

impl V2Error {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::MissingKey => "wechat_image_key_missing",
            Self::InvalidKey => "wechat_image_key_invalid",
            Self::NotV2 => "not_wechat_v2",
            Self::InvalidContainer => "wechat_v2_invalid_container",
            Self::InvalidPadding => "wechat_v2_invalid_padding",
            Self::UnsupportedImage => "wechat_v2_unsupported_image",
        }
    }
}

pub(crate) fn decode_wechat_v2(data: &[u8], key: &WeChatImageKey) -> Result<Vec<u8>, V2Error> {
    if data.len() < 31 || &data[..6] != V2_MAGIC {
        return Err(V2Error::NotV2);
    }
    let aes_size = u32::from_le_bytes(data[6..10].try_into().unwrap()) as usize;
    let xor_size = u32::from_le_bytes(data[10..14].try_into().unwrap()) as usize;
    let aligned = aes_size
        .checked_add(15)
        .map(|value| value / 16 * 16)
        .filter(|value| *value > 0 && *value <= MAX_MEDIA_BYTES)
        .ok_or(V2Error::InvalidContainer)?;
    let aes_end = 15usize.checked_add(aligned).ok_or(V2Error::InvalidContainer)?;
    let raw_end = data.len().checked_sub(xor_size).ok_or(V2Error::InvalidContainer)?;
    if aes_end > raw_end || raw_end > data.len() {
        return Err(V2Error::InvalidContainer);
    }
    let mut padded = Vec::with_capacity(aligned);
    let round_keys = expand_key(&key.key);
    for block in data[15..aes_end].chunks_exact(16) {
        padded.extend_from_slice(&decrypt_block(block.try_into().unwrap(), &round_keys));
    }
    let pad = *padded.last().ok_or(V2Error::InvalidPadding)? as usize;
    if !(1..=16).contains(&pad) || padded.len() < pad || padded[padded.len() - pad..].iter().any(|b| *b as usize != pad) {
        return Err(V2Error::InvalidPadding);
    }
    padded.truncate(padded.len() - pad);
    padded.extend_from_slice(&data[aes_end..raw_end]);
    padded.extend(data[raw_end..].iter().map(|byte| byte ^ key.xor));
    if !looks_like_image(&padded) {
        return Err(V2Error::UnsupportedImage);
    }
    Ok(padded)
}

pub(crate) fn looks_like_image(data: &[u8]) -> bool {
    data.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a])
        || data.starts_with(&[0xff, 0xd8, 0xff])
        || data.starts_with(b"GIF87a")
        || data.starts_with(b"GIF89a")
        || (data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP")
        || data.starts_with(b"BM")
}

fn expand_key(key: &[u8; 16]) -> [u8; 176] {
    let tables = aes_tables();
    let mut expanded = [0u8; 176];
    expanded[..16].copy_from_slice(key);
    let mut rcon = 1u8;
    for i in (16..176).step_by(4) {
        let mut temp = [
            expanded[i - 4],
            expanded[i - 3],
            expanded[i - 2],
            expanded[i - 1],
        ];
        if i % 16 == 0 {
            temp.rotate_left(1);
            for byte in &mut temp {
                *byte = tables.sbox[*byte as usize];
            }
            temp[0] ^= rcon;
            rcon = xtime(rcon);
        }
        for j in 0..4 {
            expanded[i + j] = expanded[i - 16 + j] ^ temp[j];
        }
    }
    expanded
}

fn decrypt_block(input: &[u8; 16], keys: &[u8; 176]) -> [u8; 16] {
    let tables = aes_tables();
    let mut state = *input;
    add_round_key(&mut state, &keys[160..176]);
    for round in (1..10).rev() {
        inv_shift_rows(&mut state);
        for byte in &mut state {
            *byte = tables.inv_sbox[*byte as usize];
        }
        add_round_key(&mut state, &keys[round * 16..round * 16 + 16]);
        inv_mix_columns(&mut state);
    }
    inv_shift_rows(&mut state);
    for byte in &mut state {
        *byte = tables.inv_sbox[*byte as usize];
    }
    add_round_key(&mut state, &keys[..16]);
    state
}

fn add_round_key(state: &mut [u8; 16], key: &[u8]) {
    for (byte, key_byte) in state.iter_mut().zip(key) {
        *byte ^= *key_byte;
    }
}

fn inv_shift_rows(state: &mut [u8; 16]) {
    for row in 1..4 {
        let old = [
            state[row],
            state[4 + row],
            state[8 + row],
            state[12 + row],
        ];
        for col in 0..4 {
            state[col * 4 + row] = old[(col + 4 - row) % 4];
        }
    }
}

fn inv_mix_columns(state: &mut [u8; 16]) {
    for col in 0..4 {
        let i = col * 4;
        let a = [state[i], state[i + 1], state[i + 2], state[i + 3]];
        state[i] = gf_mul(a[0], 14) ^ gf_mul(a[1], 11) ^ gf_mul(a[2], 13) ^ gf_mul(a[3], 9);
        state[i + 1] = gf_mul(a[0], 9) ^ gf_mul(a[1], 14) ^ gf_mul(a[2], 11) ^ gf_mul(a[3], 13);
        state[i + 2] = gf_mul(a[0], 13) ^ gf_mul(a[1], 9) ^ gf_mul(a[2], 14) ^ gf_mul(a[3], 11);
        state[i + 3] = gf_mul(a[0], 11) ^ gf_mul(a[1], 13) ^ gf_mul(a[2], 9) ^ gf_mul(a[3], 14);
    }
}

struct AesTables {
    sbox: [u8; 256],
    inv_sbox: [u8; 256],
}

fn aes_tables() -> &'static AesTables {
    static TABLES: OnceLock<AesTables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut sbox = [0u8; 256];
        let mut inv_sbox = [0u8; 256];
        for value in 0..=255u16 {
            let inverse = gf_inv(value as u8);
            let s = inverse
                ^ inverse.rotate_left(1)
                ^ inverse.rotate_left(2)
                ^ inverse.rotate_left(3)
                ^ inverse.rotate_left(4)
                ^ 0x63;
            sbox[value as usize] = s;
            inv_sbox[s as usize] = value as u8;
        }
        AesTables { sbox, inv_sbox }
    })
}

fn xtime(value: u8) -> u8 {
    (value << 1) ^ if value & 0x80 != 0 { 0x1b } else { 0 }
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            product ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    product
}

fn gf_inv(a: u8) -> u8 {
    if a == 0 {
        return 0;
    }
    let mut result = 1u8;
    let mut power = a;
    for _ in 0..7 {
        power = gf_mul(power, power);
        result = gf_mul(result, power);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    #[test]
    fn decrypts_nist_aes128_ecb_vector() {
        let key: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
            0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
        ];
        let ciphertext = [
            0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30,
            0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4, 0xc5, 0x5a,
        ];
        let plaintext = decrypt_block(&ciphertext, &expand_key(&key));
        assert_eq!(
            plaintext,
            [
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77,
                0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
            ]
        );
    }

    #[test]
    fn synthetic_wechat_v2_decrypts_to_verified_png() {
        let ciphertext = hex::decode(
            "aa8cd4419854df547fcb74ea695cc8852e2a5ea1a82c50669209674b48bc28dd\
             a30411bba41cbbdf30ed9ef3a88f9c80ce19e97a934752e3ff2e7469c88dbbc1\
             2b94da22ff16c463f3365f1faa52b988",
        )
        .unwrap();
        let mut container = Vec::new();
        container.extend_from_slice(V2_MAGIC);
        container.extend_from_slice(&(69u32).to_le_bytes());
        container.extend_from_slice(&(0u32).to_le_bytes());
        container.push(0);
        container.extend_from_slice(&ciphertext);
        let key = WeChatImageKey::for_test(b"0123456789abcdef");
        let decoded = decode_wechat_v2(&container, &key).unwrap();
        assert_eq!(sha2::Sha256::digest(&decoded).as_slice(), hex::decode("b1ff9c8ea3a780bad09b346c423d2d0e46815926879b18e841d928376a946640").unwrap());
        let image = image::load_from_memory(&decoded).unwrap();
        assert_eq!((image.width(), image.height()), (1, 1));
        assert_eq!(decoded.len(), 69);
    }

    #[test]
    fn synthetic_wechat_v2_uses_account_specific_xor_byte() {
        let ciphertext = hex::decode(
            "aa8cd4419854df547fcb74ea695cc8852e2a5ea1a82c50669209674b48bc28dd\
             a30411bba41cbbdf30ed9ef3a88f9c80ce19e97a934752e3ff2e7469c88dbbc1\
             2b94da22ff16c463f3365f1faa52b988",
        )
        .unwrap();
        let tail = b"TEST";
        let mut container = Vec::new();
        container.extend_from_slice(V2_MAGIC);
        container.extend_from_slice(&(69u32).to_le_bytes());
        container.extend_from_slice(&(tail.len() as u32).to_le_bytes());
        container.push(0);
        container.extend_from_slice(&ciphertext);
        container.extend(tail.iter().map(|byte| byte ^ 0x5a));
        let key = WeChatImageKey { key: *b"0123456789abcdef", xor: 0x5a };
        let decoded = decode_wechat_v2(&container, &key).unwrap();
        assert!(decoded.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(decoded.ends_with(tail));
        let wrong = WeChatImageKey { key: *b"0123456789abcdef", xor: 0x88 };
        let wrong_decoded = decode_wechat_v2(&container, &wrong).unwrap();
        assert!(!wrong_decoded.ends_with(tail));
    }

    #[test]
    fn media_tools_require_media_and_exact_read_permissions() {
        let permissions = [Permission::Media, Permission::Messages]
            .into_iter()
            .collect();
        let plugin = Plugin {
            id: "test.media".into(),
            kind: crate::plugins::PluginKind::Tool,
            permissions,
            account_scope: None,
            campus_profile: None,
        };
        assert!(Tool::ListMedia.permitted(&plugin));
        assert!(Tool::GetContactAvatar.permitted(&plugin));
        assert!(!Tool::ListMedia.permitted(&Plugin {
            permissions: [Permission::Messages].into_iter().collect(),
            ..plugin
        }));
    }

    #[test]
    fn scoped_media_tools_reject_cross_account_and_wrong_specialized_platform() {
        let scope = crate::plugins::AccountScope {
            platform: "qq".into(),
            account_id: "owner".into(),
        };
        let mut args = serde_json::Map::new();
        args.insert("platform".into(), json!("wechat"));
        args.insert("account_id".into(), json!("other"));
        assert!(Tool::ListMedia.decode_args(&args, Some(&scope)).is_err());

        let mut args = serde_json::Map::new();
        args.insert("platform".into(), json!("qq"));
        args.insert("account_id".into(), json!("owner"));
        assert!(Tool::ListWechatSourceMedia.decode_args(&args, None).is_err());
    }
}
