//! Live WeChat Moments (`sns.db`) sync, normalized catalog and read-only MCP support.
//!
//! Decryption uses the shared SQLCipher snapshot helper in `wechat_local_sync`.
//! Media never exposes a local path: catalog rows hold only sanitized metadata,
//! cache key digests and safe relative cache names.

use crate::{
    events::EventStore,
    wechat_local_sync::{ensure_decrypted_snapshot, normalize_keys},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub mod legacy;

const MAX_XML_BYTES: usize = 2 * 1024 * 1024;
const MAX_SCAN_ROWS: usize = 100_000;
const MAX_SCAN_BYTES: usize = 32 * 1024 * 1024;
const MAX_POST_TEXT: usize = 64 * 1024;
const MAX_MEDIA_PER_POST: usize = 32;
const MAX_COMMENTS: usize = 256;
const MAX_LIKES: usize = 512;
pub(crate) const MAX_MOMENT_MEDIA_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LEGACY_POSTS: usize = 20_000;
const MAX_LEGACY_MEDIA: usize = 200_000;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS native_moments_v1(
  account_id TEXT NOT NULL,
  post_id TEXT NOT NULL,
  author_id TEXT NOT NULL,
  nickname TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  text TEXT NOT NULL,
  folded_text TEXT NOT NULL,
  post_type INTEGER NOT NULL DEFAULT 0,
  location_json TEXT NOT NULL DEFAULT '{}',
  likes_json TEXT NOT NULL DEFAULT '[]',
  comments_json TEXT NOT NULL DEFAULT '[]',
  media_count INTEGER NOT NULL DEFAULT 0,
  source_hash TEXT NOT NULL CHECK(length(source_hash)=64),
  updated_at INTEGER NOT NULL,
  PRIMARY KEY(account_id, post_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS native_moments_order_v1
  ON native_moments_v1(account_id, created_at DESC, post_id COLLATE BINARY);
CREATE TABLE IF NOT EXISTS native_moments_media_v1(
  account_id TEXT NOT NULL,
  post_id TEXT NOT NULL,
  media_index INTEGER NOT NULL CHECK(media_index BETWEEN 0 AND 31),
  media_type TEXT NOT NULL CHECK(media_type IN ('image','video')),
  payload_json TEXT NOT NULL,
  cache_keys_json TEXT NOT NULL DEFAULT '[]',
  PRIMARY KEY(account_id, post_id, media_index)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS native_moments_sync_v1(
  account_id TEXT NOT NULL PRIMARY KEY,
  sns_cache_dir TEXT NOT NULL,
  source_stamp TEXT NOT NULL,
  last_sync_at INTEGER NOT NULL,
  last_result TEXT NOT NULL,
  last_error_code TEXT,
  post_count INTEGER NOT NULL DEFAULT 0,
  media_count INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS native_moments_legacy_receipts_v1(
  account_id TEXT NOT NULL,
  confirmation TEXT NOT NULL,
  posts_created INTEGER NOT NULL,
  media_created INTEGER NOT NULL,
  unchanged INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  PRIMARY KEY(account_id, confirmation)
) WITHOUT ROWID;
";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid Moments configuration, query or confirmation")]
    Input,
    #[error("Moments source is unavailable")]
    Source,
    #[error("Moments schema is unsupported")]
    Schema,
    #[error("target is not an available Rust native archive")]
    Archive,
    #[error("Moments identity conflicts with existing catalog data")]
    Conflict,
    #[error("Moments storage is unavailable")]
    Storage,
}

impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self { Self::Storage }
}

type Result<T> = std::result::Result<T, Error>;

fn now_seconds() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn id(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value.trim() == value
        && !value.chars().any(char::is_control)
        && !value.contains(['/', '\\'])
}

fn safe_text(value: &str, max: usize) -> bool {
    value.len() <= max && !value.chars().any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
}

#[derive(Default)]
struct XmlNode {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<XmlNode>,
}

struct XmlParser<'a> {
    input: &'a str,
    pos: usize,
    nodes: usize,
}

impl<'a> XmlParser<'a> {
    fn peek(&self) -> Option<char> { self.input[self.pos..].chars().next() }
    fn starts(&self, value: &str) -> bool { self.input[self.pos..].starts_with(value) }
    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }
    fn skip_ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) { self.pos += self.peek().unwrap().len_utf8(); }
    }
    fn name(&mut self) -> Option<String> {
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')) {
            self.bump();
        }
        let raw = &self.input[start..self.pos];
        if raw.is_empty() { return None; }
        let local = raw.rsplit(':').next().unwrap_or(raw);
        Some(local.to_ascii_lowercase())
    }
    fn decode_entities(value: &str) -> Option<String> {
        if !value.contains('&') { return Some(value.to_owned()); }
        let mut out = String::with_capacity(value.len());
        let mut rest = value;
        while let Some(index) = rest.find('&') {
            out.push_str(&rest[..index]);
            let tail = &rest[index + 1..];
            let end = tail.find(';')?;
            let entity = &tail[..end];
            let decoded = match entity {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    char::from_u32(u32::from_str_radix(&entity[2..], 16).ok()?)?
                }
                _ if entity.starts_with('#') => {
                    char::from_u32(entity[1..].parse::<u32>().ok()?)?
                }
                _ => return None,
            };
            out.push(decoded);
            rest = &tail[end + 1..];
        }
        out.push_str(rest);
        Some(out)
    }
    fn skip_comment(&mut self) -> Option<()> {
        let end = self.input[self.pos + 4..].find("-->")?;
        self.pos += 4 + end + 3;
        Some(())
    }
    fn skip_pi(&mut self) -> Option<()> {
        let end = self.input[self.pos + 2..].find("?>")?;
        self.pos += 2 + end + 2;
        Some(())
    }
    fn parse_document(&mut self) -> Option<XmlNode> {
        while self.peek().is_some_and(char::is_whitespace) { self.bump(); }
        if self.starts("<?") { self.skip_pi()?; }
        let root = self.parse_element(0)?;
        while self.peek().is_some_and(char::is_whitespace) { self.bump(); }
        if self.pos != self.input.len() { return None; }
        Some(root)
    }
    fn parse_element(&mut self, depth: usize) -> Option<XmlNode> {
        if depth > 64 || self.nodes >= 100_000 { return None; }
        if self.bump()? != '<' { return None; }
        self.nodes += 1;
        let name = self.name()?;
        let mut attrs = Vec::new();
        let mut node = XmlNode { name, ..Default::default() };
        loop {
            self.skip_ws();
            if self.starts("/>") { self.pos += 2; return Some(node); }
            if self.starts(">") { self.pos += 1; break; }
            let attr = self.name()?;
            self.skip_ws();
            if self.bump()? != '=' { return None; }
            self.skip_ws();
            let quote = match self.bump()? { '"' => '"', '\'' => '\'', _ => return None };
            let start = self.pos;
            let end = self.input[self.pos..].find(quote)?;
            self.pos += end + 1;
            let value = Self::decode_entities(&self.input[start..start + end])?;
            if value.len() > MAX_XML_BYTES { return None; }
            attrs.push((attr, value));
        }
        node.attrs = attrs;
        loop {
            if self.pos >= self.input.len() { return None; }
            if self.starts("</") {
                self.pos += 2;
                let close = self.name()?;
                self.skip_ws();
                if self.bump()? != '>' || close != node.name { return None; }
                return Some(node);
            }
            if self.starts("<!--") { self.skip_comment()?; continue; }
            if self.starts("<?") { self.skip_pi()?; continue; }
            if self.starts("<![CDATA[") {
                let start = self.pos + 9;
                let end = self.input[start..].find("]]>")?;
                if node.text.len() + end > MAX_XML_BYTES { return None; }
                node.text.push_str(&self.input[start..start + end]);
                self.pos = start + end + 3;
                continue;
            }
            if self.starts("<!") { return None; }
            if self.starts("<") {
                let child = self.parse_element(depth + 1)?;
                node.children.push(child);
                continue;
            }
            let start = self.pos;
            let next = self.input[self.pos..].find('<').unwrap_or(self.input.len() - self.pos);
            self.pos += next;
            let raw = &self.input[start..start + next];
            let decoded = Self::decode_entities(raw)?;
            if node.text.len() + decoded.len() > MAX_XML_BYTES { return None; }
            node.text.push_str(&decoded);
        }
    }
}

fn parse_xml(payload: &[u8]) -> Option<XmlNode> {
    if payload.len() > MAX_XML_BYTES { return None; }
    let text = String::from_utf8_lossy(payload);
    let text = text.trim_matches(|c| matches!(c, '\0' | '\u{feff}' | ' ' | '\r' | '\n' | '\t'));
    if !text.starts_with('<') { return None; }
    let lower = text.to_ascii_lowercase();
    if lower.contains("<!doctype") || lower.contains("<!entity") { return None; }
    let mut parser = XmlParser { input: text, pos: 0, nodes: 0 };
    parser.parse_document()
}

fn descendants<'a>(node: &'a XmlNode, names: &[&str], out: &mut Vec<&'a XmlNode>, excluded: &[&str]) {
    for child in &node.children {
        if excluded.contains(&child.name.as_str()) { continue; }
        if names.is_empty() || names.contains(&child.name.as_str()) {
            out.push(child);
        }
        descendants(child, names, out, excluded);
    }
}

fn first_text(node: &XmlNode, names: &[&str]) -> String {
    let mut found = Vec::new();
    descendants(node, names, &mut found, &[]);
    found.into_iter().find_map(|item| {
        let value = item.text.trim();
        (!value.is_empty()).then(|| value.chars().take(8192).collect())
    }).unwrap_or_default()
}

fn attribute(node: &XmlNode, names: &[&str]) -> String {
    node.attrs.iter()
        .find(|(key, value)| names.contains(&key.as_str()) && !value.trim().is_empty())
        .map(|(_, value)| value.trim().chars().take(8192).collect())
        .unwrap_or_default()
}

fn integer(value: &str, fallback: i64) -> i64 {
    value.trim().parse::<i64>().unwrap_or(fallback)
}

fn finite_number(value: Option<&str>) -> Option<f64> {
    let value = value?.trim().parse::<f64>().ok()?;
    value.is_finite().then_some(value)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MediaPayload {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mime_type: Option<String>,
    #[serde(default)]
    pub(crate) local_available: bool,
    #[serde(rename = "livePhoto", default, skip_serializing_if = "Option::is_none")]
    pub(crate) live_photo: Option<Box<MediaPayload>>,
}

#[derive(Debug, Clone)]
struct MediaDraft {
    kind: String,
    mime_type: Option<String>,
    local_available: bool,
    cache_keys: Vec<String>,
    live_photo: Option<MediaPayload>,
}

fn normalized_cache_url(raw_url: &str) -> String {
    if raw_url.is_empty() || raw_url.len() > 8192 { return String::new(); }
    let Ok(parsed) = url::Url::parse(raw_url) else { return raw_url.to_owned(); };
    if !matches!(parsed.scheme(), "http" | "https") { return raw_url.to_owned(); }
    let Some(host) = parsed.host_str() else { return raw_url.to_owned(); };
    let mut host = host.to_ascii_lowercase();
    if parsed.port().is_some() {
        if let Some(port) = parsed.port() {
            if !((parsed.scheme() == "http" && port == 80) || (parsed.scheme() == "https" && port == 443)) {
                host = format!("{host}:{port}");
            }
        }
    }
    let mut pairs: Vec<(String, String)> = parsed.query_pairs()
        .filter(|(key, _)| !matches!(key.to_ascii_lowercase().as_str(), "token" | "idx"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let query = if pairs.is_empty() {
        String::new()
    } else {
        let mut encoder = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in pairs.drain(..) { encoder.append_pair(&k, &v); }
        format!("?{}", encoder.finish())
    };
    format!("{host}{}{query}", parsed.path())
}

fn media_cache_keys(raw_url: &str, thumb: &str) -> Vec<String> {
    let mut keys = BTreeSet::new();
    for value in [raw_url, thumb] {
        if value.is_empty() { continue; }
        let normalized = normalized_cache_url(value);
        keys.insert(hex::encode(md5_bytes(normalized.as_bytes())));
        keys.insert(hex::encode(md5_bytes(value.as_bytes())));
    }
    keys.into_iter().filter(|key| key.len() == 32).collect()
}

fn md5_bytes(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7,12,17,22,7,12,17,22,7,12,17,22,7,12,17,22,
        5,9,14,20,5,9,14,20,5,9,14,20,5,9,14,20,
        4,11,16,23,4,11,16,23,4,11,16,23,4,11,16,23,
        6,10,15,21,6,10,15,21,6,10,15,21,6,10,15,21,
    ];
    const K: [u32; 64] = [
        0xd76aa478,0xe8c7b756,0x242070db,0xc1bdceee,0xf57c0faf,0x4787c62a,0xa8304613,0xfd469501,
        0x698098d8,0x8b44f7af,0xffff5bb1,0x895cd7be,0x6b901122,0xfd987193,0xa679438e,0x49b40821,
        0xf61e2562,0xc040b340,0x265e5a51,0xe9b6c7aa,0xd62f105d,0x02441453,0xd8a1e681,0xe7d3fbc8,
        0x21e1cde6,0xc33707d6,0xf4d50d87,0x455a14ed,0xa9e3e905,0xfcefa3f8,0x676f02d9,0x8d2a4c8a,
        0xfffa3942,0x8771f681,0x6d9d6122,0xfde5380c,0xa4beea44,0x4bdecfa9,0xf6bb4b60,0xbebfbc70,
        0x289b7ec6,0xeaa127fa,0xd4ef3085,0x04881d05,0xd9d4d039,0xe6db99e5,0x1fa27cf8,0xc4ac5665,
        0xf4292244,0x432aff97,0xab9423a7,0xfc93a039,0x655b59c3,0x8f0ccc92,0xffeff47d,0x85845dd1,
        0x6fa87e4f,0xfe2ce6e0,0xa3014314,0x4e0811a1,0xf7537e82,0xbd3af235,0x2ad7d2bb,0xeb86d391,
    ];
    let mut msg = input.to_vec();
    let bit_len = (msg.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 { msg.push(0); }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, slot) in m.iter_mut().enumerate() {
            *slot = u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            b = b.wrapping_add(a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]).rotate_left(S[i]));
            a = tmp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

#[derive(Debug, Clone)]
struct ParsedPost {
    id: String,
    author_id: String,
    nickname: String,
    created_at: i64,
    text: String,
    post_type: i64,
    location: Value,
    likes: Value,
    comments: Value,
    media: Vec<MediaDraft>,
}

fn media_signature(path: &Path) -> Option<(&'static str, &'static str)> {
    let mut file = fs::File::open(path).ok()?;
    let mut header = [0u8; 64];
    let read = file.read(&mut header).ok()?;
    let header = &header[..read];
    if header.starts_with(&[0xff, 0xd8, 0xff]) { return Some(("image/jpeg", "image")); }
    if header.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) { return Some(("image/png", "image")); }
    if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") { return Some(("image/gif", "image")); }
    if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP" { return Some(("image/webp", "image")); }
    if header.starts_with(b"BM") { return Some(("image/bmp", "image")); }
    if header.len() >= 16 && &header[4..8] == b"ftyp" {
        let box_size = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        let size = fs::metadata(path).ok()?.len() as usize;
        if box_size < 16 || box_size > size || (box_size - 16) % 4 != 0 { return None; }
        let available = box_size.min(header.len());
        let mut brands: Vec<[u8; 4]> = header[8..12].try_into().ok().into_iter().collect();
        let mut index = 16;
        while index + 3 < available {
            brands.push(header[index..index + 4].try_into().ok()?);
            index += 4;
        }
        let has = |choices: &[&[u8; 4]]| brands.iter().any(|brand| {
            choices.iter().any(|choice| brand.eq_ignore_ascii_case(*choice))
        });
        if has(&[b"avif", b"avis"]) { return Some(("image/avif", "image")); }
        if has(&[b"heic", b"heix", b"hevc", b"hevx", b"mif1", b"msf1"]) { return Some(("image/heic", "image")); }
        return Some(("video/mp4", "video"));
    }
    None
}

fn safe_cache_root(root: &Path) -> Option<PathBuf> {
    if !root.is_absolute() { return None; }
    let meta = fs::symlink_metadata(root).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() { return None; }
    for ancestor in root.ancestors().skip(1) {
        if fs::symlink_metadata(ancestor).ok().is_some_and(|m| m.file_type().is_symlink()) {
            return None;
        }
    }
    fs::canonicalize(root).ok()
}

fn plain_path(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

fn safe_cache_candidate(root: &Path, name: &str) -> Option<(PathBuf, String, String, u64)> {
    let mut components = Path::new(name).components();
    let file_name = match (components.next(), components.next()) {
        (Some(Component::Normal(value)), None) => value.to_str()?,
        _ => return None,
    };
    let canonical_root = safe_cache_root(root)?;
    let candidate = canonical_root.join(file_name);
    let meta = fs::symlink_metadata(&candidate).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() { return None; }
    let resolved = fs::canonicalize(&candidate).ok()?;
    if !resolved.starts_with(&canonical_root) { return None; }
    let size = meta.len();
    if size == 0 || size > MAX_MOMENT_MEDIA_BYTES { return None; }
    let (mime, kind) = media_signature(&resolved)?;
    Some((plain_path(resolved), mime.to_owned(), kind.to_owned(), size))
}

fn resolve_draft_media(root: &Path, media: &MediaDraft) -> Option<(String, String, String, u64)> {
    let canonical_root = safe_cache_root(root)?;
    let extensions: &[&str] = if media.kind == "video" { &[".mp4", ".webm"] } else { &[".jpg", ".jpeg", ".png", ".webp", ".gif"] };
    for key in &media.cache_keys {
        if key.len() != 32 || !key.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
        for ext in extensions {
            let name = format!("{key}{ext}");
            if let Some((path, mime, kind, size)) = safe_cache_candidate(&canonical_root, &name) {
                let rel = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_owned();
                if rel.len() == name.len() && rel.to_ascii_lowercase() == name.to_ascii_lowercase() {
                    return Some((rel, mime, kind, size));
                }
            }
        }
    }
    None
}

fn parse_media(root: &XmlNode, cache_root: Option<&Path>) -> Vec<MediaDraft> {
    let mut nodes = Vec::new();
    descendants(root, &["media"], &mut nodes, &[]);
    let mut out = Vec::new();
    for item in nodes {
        if out.len() >= MAX_MEDIA_PER_POST { break; }
        let mut url_nodes = Vec::new();
        descendants(item, &["url", "videourl", "extern_url"], &mut url_nodes, &["livephoto"]);
        let mut thumb_nodes = Vec::new();
        descendants(item, &["thumb", "thumburl", "thumbaeskey"], &mut thumb_nodes, &["livephoto"]);
        let url = url_nodes.first().map(|n| n.text.trim().to_owned()).unwrap_or_default();
        let thumb = thumb_nodes.first().map(|n| n.text.trim().to_owned()).unwrap_or_default();
        let mut md5_nodes = Vec::new();
        descendants(item, &["md5"], &mut md5_nodes, &["livephoto"]);
        let md5_text = md5_nodes.first().map(|n| n.text.trim().to_owned()).unwrap_or_default();
        let md5_attr = url_nodes.first().map(|n| attribute(n, &["md5"])).unwrap_or_default();
        let md5 = if md5_attr.is_empty() { md5_text } else { md5_attr };
        let mut cache_keys = media_cache_keys(&url, &thumb);
        if !md5.is_empty() && md5.len() <= 64 && md5.bytes().all(|b| b.is_ascii_hexdigit()) {
            cache_keys.push(md5.to_ascii_lowercase());
        }
        cache_keys.sort(); cache_keys.dedup();

        let live_photo = {
            let mut live_nodes = Vec::new();
            descendants(item, &["livephoto"], &mut live_nodes, &[]);
            live_nodes.first().and_then(|live| {
                let live_url = first_text(live, &["url"]);
                let live_thumb = first_text(live, &["thumb"]);
                if live_url.is_empty() && live_thumb.is_empty() { return None; }
                let keys = media_cache_keys(&live_url, &live_thumb);
                let mut draft = MediaPayload {
                    kind: "video".into(), mime_type: None, local_available: false, live_photo: None,
                };
                if let Some(root) = cache_root {
                    let probe = MediaDraft {
                        kind: "video".into(), mime_type: None, local_available: false,
                        cache_keys: keys, live_photo: None,
                    };
                    if let Some((_, mime, _, _)) = resolve_draft_media(root, &probe) {
                        draft.local_available = true;
                        draft.mime_type = Some(mime);
                    }
                }
                Some(Box::new(draft))
            }).map(|boxed| *boxed)
        };
        let is_video = url.to_ascii_lowercase().contains("video") || url.to_ascii_lowercase().contains(".mp4");
        let kind = if is_video { "video" } else { "image" };
        if url.is_empty() && thumb.is_empty() && live_photo.is_none() { continue; }
        let draft = MediaDraft {
            kind: kind.into(), mime_type: None, local_available: false,
            cache_keys, live_photo,
        };
        let mut resolved = None;
        if let Some(root) = cache_root {
            resolved = resolve_draft_media(root, &draft);
        }
        let (kind, mime_type, local_available) = match resolved {
            Some((_, mime, resolved_kind, _)) => (resolved_kind, Some(mime), true),
            None => (draft.kind, None, false),
        };
        out.push(MediaDraft {
            kind, mime_type, local_available, cache_keys: draft.cache_keys, live_photo: draft.live_photo,
        });
    }
    out
}

fn parse_post(id_value: &str, username: &str, payload: &[u8], fallback_time: i64,
    cache_root: Option<&Path>) -> Option<ParsedPost> {
    let root = parse_xml(payload)?;
    let post_id = id_value.trim();
    if !id(post_id, 256) { return None; }
    let author = username.trim();
    if author.len() > 256 || author.chars().any(char::is_control) { return None; }
    let created_at = integer(&first_text(&root, &["createtime", "create_time", "timestamp"]), fallback_time);
    if created_at < 0 { return None; }
    let mut content = first_text(&root, &["contentdesc", "content_desc", "content"]);
    if content.len() > MAX_POST_TEXT { content.truncate(MAX_POST_TEXT); }
    let post_type = integer(&first_text(&root, &["type"]), 0);

    let mut like_nodes = Vec::new();
    descendants(&root, &["likeuser", "like_user"], &mut like_nodes, &[]);
    let mut likes = Vec::new();
    let mut seen_likes = BTreeSet::new();
    for item in like_nodes {
        if likes.len() >= MAX_LIKES { break; }
        let value = first_text(item, &["username", "user_name", "id"]);
        if !value.is_empty() && value.len() <= 256 && seen_likes.insert(value.clone()) {
            likes.push(value);
        }
    }

    let mut comment_nodes = Vec::new();
    descendants(&root, &["commentuser", "comment", "user_comment"], &mut comment_nodes, &[]);
    let mut comments = Vec::new();
    let mut seen_comments = BTreeSet::new();
    for item in comment_nodes {
        if comments.len() >= MAX_COMMENTS { break; }
        let content = first_text(item, &["content"]);
        let nickname = first_text(item, &["nickname"]);
        if content.is_empty() && nickname.is_empty() { continue; }
        let cid = first_text(item, &["cmtid", "commentid", "comment_id", "id"]);
        let username = first_text(item, &["username"]);
        let ref_id = first_text(item, &["refcommentid", "replycommentid", "ref_comment_id"]);
        if content.len() > 32 * 1024 || nickname.len() > 512 || username.len() > 256 { continue; }
        if seen_comments.insert((cid.clone(), username.clone(), content.clone())) {
            let mut obj = Map::new();
            obj.insert("id".into(), json!(cid));
            obj.insert("nickname".into(), json!(nickname));
            obj.insert("username".into(), json!(username));
            obj.insert("content".into(), json!(content));
            obj.insert("refCommentId".into(), json!(ref_id));
            comments.push(Value::Object(obj));
        }
    }

    let mut location = Map::new();
    for (key, names) in [
        ("city", &["city"][..]),
        ("country", &["country"][..]),
        ("poiName", &["poiname"][..]),
        ("poiAddress", &["poiaddress", "address"][..]),
        ("poiAddressName", &["poiaddressname"][..]),
        ("label", &["label"][..]),
    ] {
        let value = first_text(&root, names);
        if !value.is_empty() {
            let value: String = value.chars().take(512).collect();
            location.insert(key.into(), json!(value));
        }
    }
    let mut location_nodes = Vec::new();
    descendants(&root, &["location"], &mut location_nodes, &[]);
    if let Some(node) = location_nodes.first() {
        let lat = attribute(node, &["latitude", "x"]);
        let lat = if lat.is_empty() { first_text(node, &["latitude", "x"]) } else { lat };
        if let Some(value) = finite_number(Some(&lat)).filter(|v| (-90.0..=90.0).contains(v)) {
            location.insert("latitude".into(), json!(value));
        }
        let lon = attribute(node, &["longitude", "y"]);
        let lon = if lon.is_empty() { first_text(node, &["longitude", "y"]) } else { lon };
        if let Some(value) = finite_number(Some(&lon)).filter(|v| (-180.0..=180.0).contains(v)) {
            location.insert("longitude".into(), json!(value));
        }
    }
    let media = parse_media(&root, cache_root);
    Some(ParsedPost {
        id: post_id.to_owned(),
        author_id: author.to_owned(),
        nickname: if author.is_empty() { String::new() } else { author.to_owned() },
        created_at,
        text: content,
        post_type,
        location: Value::Object(location),
        likes: Value::Array(likes.into_iter().map(Value::String).collect()),
        comments: Value::Array(comments),
        media,
    })
}

fn media_payload_json(media: &MediaDraft) -> String {
    serde_json::to_string(&MediaPayload {
        kind: media.kind.clone(),
        mime_type: media.mime_type.clone(),
        local_available: media.local_available,
        live_photo: media.live_photo.clone().map(Box::new),
    }).unwrap_or_else(|_| "{\"type\":\"image\",\"local_available\":false}".into())
}

fn post_source_hash(post: &ParsedPost, media_payloads: &[String], cache_keys: &[String]) -> String {
    let value = json!({
        "id": post.id, "author": post.author_id, "nickname": post.nickname,
        "created_at": post.created_at, "text": post.text, "type": post.post_type,
        "location": post.location, "likes": post.likes, "comments": post.comments,
        "media": media_payloads, "cache_keys": cache_keys,
    });
    sha256_hex(&serde_json::to_vec(&value).unwrap_or_default())
}

fn table_exists(db: &Connection, table: &str) -> bool {
    db.query_row(
        "SELECT 1 FROM sqlite_schema WHERE type='table' AND name=? AND sql IS NOT NULL",
        [table], |_| Ok(()),
    ).optional().ok().flatten().is_some()
}

pub(super) fn ensure_schema(db: &Connection) -> Result<()> {
    db.execute_batch(SCHEMA)?;
    Ok(())
}

pub(crate) fn default_sns_cache_dir() -> PathBuf {
    if let Ok(value) = std::env::var("WECHAT_SNS_CACHE_DIR") {
        if !value.trim().is_empty() { return PathBuf::from(value); }
    }
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_default();
    home.join("Documents").join("WeFlow").join("sns_cache")
}

#[derive(Deserialize)]
struct MomentsConfig {
    data_dir: String,
    account: String,
    #[serde(default)]
    database_keys: BTreeMap<String, String>,
    #[serde(default)]
    sns_cache_dir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MomentsSyncStats {
    pub account_id: String,
    pub scanned: usize,
    pub created: usize,
    pub revised: usize,
    pub unchanged: usize,
    pub skipped_invalid: usize,
    pub post_count: i64,
    pub media_count: i64,
    pub error_code: Option<String>,
}

fn snapshot_stamp(path: &Path, wal: &Path) -> String {
    let mut parts = Vec::new();
    for p in [path, wal] {
        match fs::metadata(p) {
            Ok(meta) => {
                let mtime = meta.modified().ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos()).unwrap_or(0);
                parts.push(format!("{}:{}", meta.len(), mtime));
            }
            Err(_) => parts.push("0:0".into()),
        }
    }
    sha256_hex(parts.join("|").as_bytes())
}

pub fn sync_sns_once(store: &EventStore, config_path: &Path, live_dir: &Path,
    max_rows: usize) -> Result<MomentsSyncStats> {
    store.verify().map_err(|_| Error::Archive)?;
    let raw = fs::read_to_string(config_path).map_err(|_| Error::Source)?;
    let cfg: MomentsConfig = serde_json::from_str(&raw).map_err(|_| Error::Input)?;
    if !id(&cfg.account, 256) { return Err(Error::Input); }
    let key_name = cfg.database_keys.keys()
        .find(|k| k.replace('\\', "/").eq_ignore_ascii_case("sns/sns.db"))
        .cloned();
    let keys = normalize_keys(&cfg.database_keys).map_err(|_| Error::Input)?;
    let cache_root = cfg.sns_cache_dir.as_deref().map(PathBuf::from).unwrap_or_else(default_sns_cache_dir);
    let cache_dir = live_dir.parent().unwrap_or(live_dir).join(".lmh-moments-cache");
    let error = |store: &EventStore, code: &str| -> Result<MomentsSyncStats> {
        let db = store.write_connection().map_err(|_| Error::Archive)?;
        ensure_schema(&db)?;
        db.execute(
            "INSERT INTO native_moments_sync_v1
             (account_id,sns_cache_dir,source_stamp,last_sync_at,last_result,last_error_code,post_count,media_count)
             VALUES(?,?,?,?,?,?,
               COALESCE((SELECT post_count FROM native_moments_sync_v1 WHERE account_id=?),0),
               COALESCE((SELECT media_count FROM native_moments_sync_v1 WHERE account_id=?),0))
             ON CONFLICT(account_id) DO UPDATE SET sns_cache_dir=excluded.sns_cache_dir,
               source_stamp=excluded.source_stamp,last_sync_at=excluded.last_sync_at,
               last_result='error',last_error_code=excluded.last_error_code",
            (&cfg.account, cache_root.to_string_lossy(), "", now_seconds(), "error", code, &cfg.account, &cfg.account),
        )?;
        let (post_count, media_count) = counts(store, &cfg.account)?;
        Ok(MomentsSyncStats {
            account_id: cfg.account.clone(), error_code: Some(code.into()),
            post_count, media_count, ..Default::default()
        })
    };
    let Some(_key_name) = key_name else { return error(store, "moments_key_missing"); };
    let Some(key) = keys.get("sns/sns.db") else { return error(store, "moments_key_missing"); };
    let src = Path::new(&cfg.data_dir).join(&cfg.account).join("db_storage").join("sns").join("sns.db");
    if !src.is_file() { return error(store, "moments_database_missing"); }
    let wal = PathBuf::from(format!("{}-wal", src.display()));
    let stamp = snapshot_stamp(&src, &wal);
    {
        let db = store.read_connection().map_err(|_| Error::Archive)?;
        if table_exists(&db, "native_moments_sync_v1") {
            let previous: Option<(String, String)> = db.query_row(
                "SELECT source_stamp,last_result FROM native_moments_sync_v1 WHERE account_id=?",
                [&cfg.account], |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?;
            if previous.as_ref().is_some_and(|(prev, result)| prev == &stamp && result == "ok") {
                let (post_count, media_count) = counts(store, &cfg.account)?;
                return Ok(MomentsSyncStats { account_id: cfg.account, post_count, media_count, ..Default::default() });
            }
        }
    }
    let snapshot = match ensure_decrypted_snapshot(&cache_dir, "sns/sns.db", &src, key) {
        Ok((path, _)) => path,
        Err(_) => return error(store, "moments_database_locked"),
    };
    let conn = Connection::open_with_flags(&snapshot,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|_| Error::Source)?;
    conn.pragma_update(None, "query_only", "ON")?;
    let stats = match ingest_sns_rows(store, &conn, &cfg.account, &cache_root, max_rows.max(1).min(MAX_SCAN_ROWS)) {
        Ok(mut stats) => { stats.account_id = cfg.account.clone(); stats }
        Err(Error::Schema) => return error(store, "moments_schema_unavailable"),
        Err(_) => return error(store, "moments_sync_failed"),
    };
    let db = store.write_connection().map_err(|_| Error::Archive)?;
    ensure_schema(&db)?;
    db.execute(
        "INSERT INTO native_moments_sync_v1
         (account_id,sns_cache_dir,source_stamp,last_sync_at,last_result,last_error_code,post_count,media_count)
         VALUES(?,?,?,?,?,?,?,?)
         ON CONFLICT(account_id) DO UPDATE SET sns_cache_dir=excluded.sns_cache_dir,
           source_stamp=excluded.source_stamp,last_sync_at=excluded.last_sync_at,
           last_result='ok',last_error_code=excluded.last_error_code,
           post_count=excluded.post_count,media_count=excluded.media_count",
        (&cfg.account, cache_root.to_string_lossy(), &stamp, now_seconds(), "ok",
         stats.skipped_invalid.gt(&0).then_some("moments_partial_rows_skipped"), stats.post_count, stats.media_count),
    )?;
    Ok(stats)
}

pub fn run_background_sync(
    config_path: PathBuf,
    live_dir: PathBuf,
    store: EventStore,
    interval: std::time::Duration,
) {
    let base = live_dir.parent().unwrap_or(&live_dir).to_path_buf();
    loop {
        if let Ok(_guard) = crate::mcp_sync::acquire_platform_lock(&base, "moments") {
            match sync_sns_once(&store, &config_path, &live_dir, MAX_SCAN_ROWS) {
                Ok(stats) => {
                    if stats.created > 0 || stats.revised > 0 || stats.error_code.is_some() {
                        eprintln!(
                            "moments-local-sync: account={} created={} revised={} unchanged={} media={} error={}",
                            stats.account_id, stats.created, stats.revised, stats.unchanged,
                            stats.media_count, stats.error_code.as_deref().unwrap_or("none")
                        );
                    }
                }
                Err(error) => eprintln!("moments-local-sync warning: {error}"),
            }
        }
        std::thread::sleep(interval);
    }
}

fn counts(store: &EventStore, account_id: &str) -> Result<(i64, i64)> {
    let db = store.read_connection().map_err(|_| Error::Archive)?;
    if !table_exists(&db, "native_moments_v1") { return Ok((0, 0)); }
    let posts = db.query_row("SELECT count(*) FROM native_moments_v1 WHERE account_id=?", [account_id], |r| r.get(0))?;
    let media = if table_exists(&db, "native_moments_media_v1") {
        db.query_row("SELECT count(*) FROM native_moments_media_v1 WHERE account_id=?", [account_id], |r| r.get(0))?
    } else { 0 };
    Ok((posts, media))
}

fn quote_ident(value: &str) -> String { format!("\"{}\"", value.replace('"', "\"\"")) }

fn ingest_sns_rows(store: &EventStore, conn: &Connection, account_id: &str, cache_root: &Path,
    max_rows: usize) -> Result<MomentsSyncStats> {
    let table: Option<String> = conn.query_row(
        "SELECT name FROM sqlite_master WHERE type='table' AND lower(name)='snstimeline' LIMIT 1",
        [], |r| r.get(0),
    ).optional()?;
    let Some(table) = table else { return Err(Error::Schema); };
    let mut columns = BTreeMap::new();
    {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", quote_ident(&table)))?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(1)?)))?;
        for row in rows { let (name, _) = row?; columns.insert(name.to_ascii_lowercase(), name); }
    }
    let pick = |names: &[&str]| -> Option<String> {
        names.iter().find_map(|name| columns.get(*name).cloned())
    };
    let id_col = pick(&["tid", "id"]);
    let user_col = pick(&["user_name", "username", "from_username"]);
    let content_col = pick(&["content", "content_xml", "raw_xml"]);
    let time_col = pick(&["create_time", "createtime", "timestamp"]);
    let (Some(id_col), Some(user_col), Some(content_col)) = (id_col, user_col, content_col) else {
        return Err(Error::Schema);
    };
    let time_expr = time_col.as_deref().map(quote_ident).unwrap_or_else(|| "0".into());
    let sql = format!(
        "SELECT CAST({} AS TEXT), CAST({} AS TEXT), substr({},1,?), CAST({} AS INTEGER)
         FROM {} ORDER BY {} DESC LIMIT ?",
        quote_ident(&id_col), quote_ident(&user_col), quote_ident(&content_col),
        time_expr, quote_ident(&table), quote_ident(&id_col),
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![(MAX_XML_BYTES + 1) as i64, (max_rows + 1) as i64],
        |r| Ok((
            r.get::<_, Option<String>>(0)?.unwrap_or_default(),
            r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            r.get::<_, Option<rusqlite::types::Value>>(2)?,
            r.get::<_, i64>(3).unwrap_or(0),
        )))?;
    let mut parsed_rows = Vec::new();
    let mut scanned_bytes = 0usize;
    let mut skipped_invalid = 0usize;
    let mut scanned = 0usize;
    for row in rows {
        let (id_value, username, content, fallback_time) = row?;
        if scanned >= max_rows { break; }
        let bytes = match content {
            Some(rusqlite::types::Value::Blob(bytes)) => bytes,
            Some(rusqlite::types::Value::Text(text)) => text.into_bytes(),
            _ => { skipped_invalid += 1; continue; }
        };
        if bytes.len() > MAX_XML_BYTES || scanned_bytes.saturating_add(bytes.len()) > MAX_SCAN_BYTES {
            skipped_invalid += 1;
            continue;
        }
        scanned += 1;
        scanned_bytes += bytes.len();
        match parse_post(&id_value, &username, &bytes, fallback_time, Some(cache_root)) {
            Some(post) => parsed_rows.push(post),
            None => skipped_invalid += 1,
        }
    }
    drop(stmt);

    let db = store.write_connection().map_err(|_| Error::Archive)?;
    ensure_schema(&db)?;
    store.verify_connection(&db).map_err(|_| Error::Archive)?;
    let tx = db.unchecked_transaction().map_err(|_| Error::Archive)?;
    let mut stats = MomentsSyncStats {
        account_id: account_id.to_owned(), scanned, skipped_invalid, ..Default::default()
    };
    let mut seen = BTreeSet::new();
    for post in parsed_rows {
        if !seen.insert(post.id.clone()) { continue; }
        let payloads: Vec<String> = post.media.iter().map(media_payload_json).collect();
        let keys: Vec<String> = post.media.iter().flat_map(|m| m.cache_keys.clone()).collect();
        let source_hash = post_source_hash(&post, &payloads, &keys);
        let existing: Option<String> = tx.query_row(
            "SELECT source_hash FROM native_moments_v1 WHERE account_id=? AND post_id=?",
            (account_id, &post.id), |r| r.get(0),
        ).optional()?;
        if existing.as_deref() == Some(source_hash.as_str()) {
            stats.unchanged += 1;
            continue;
        }
        if existing.is_some() { stats.revised += 1; } else { stats.created += 1; }
        let folded = search_folded(&post);
        tx.execute(
            "INSERT INTO native_moments_v1
             (account_id,post_id,author_id,nickname,created_at,text,folded_text,post_type,
              location_json,likes_json,comments_json,media_count,source_hash,updated_at)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT(account_id,post_id) DO UPDATE SET
               author_id=excluded.author_id,nickname=excluded.nickname,created_at=excluded.created_at,
               text=excluded.text,folded_text=excluded.folded_text,post_type=excluded.post_type,
               location_json=excluded.location_json,likes_json=excluded.likes_json,
               comments_json=excluded.comments_json,media_count=excluded.media_count,
               source_hash=excluded.source_hash,updated_at=excluded.updated_at",
            (
                account_id, &post.id, &post.author_id, &post.nickname, post.created_at,
                &post.text, &folded, post.post_type,
                post.location.to_string(), post.likes.to_string(), post.comments.to_string(),
                post.media.len() as i64, &source_hash, now_seconds(),
            ),
        )?;
        tx.execute("DELETE FROM native_moments_media_v1 WHERE account_id=? AND post_id=?",
            (account_id, &post.id))?;
        for (index, media) in post.media.iter().enumerate() {
            let payload = media_payload_json(media);
            let keys_json = serde_json::to_string(&media.cache_keys).unwrap_or_else(|_| "[]".into());
            tx.execute(
                "INSERT INTO native_moments_media_v1
                 (account_id,post_id,media_index,media_type,payload_json,cache_keys_json)
                 VALUES(?,?,?,?,?,?)",
                (account_id, &post.id, index as i64, &media.kind, payload, keys_json),
            )?;
        }
    }
    tx.commit()?;
    let (post_count, media_count) = counts(store, account_id)?;
    stats.post_count = post_count;
    stats.media_count = media_count;
    Ok(stats)
}

pub(crate) fn status_for_account(db: &Connection, account_id: &str) -> Option<Value> {
    if !table_exists(db, "native_moments_sync_v1") { return None; }
    db.query_row(
        "SELECT last_sync_at,last_result,last_error_code,post_count,media_count
         FROM native_moments_sync_v1 WHERE account_id=?",
        [account_id],
        |r| Ok(json!({
            "configured": true,
            "last_sync_at": r.get::<_, i64>(0)?,
            "state": r.get::<_, String>(1)?,
            "error_code": r.get::<_, Option<String>>(2)?,
            "post_count": r.get::<_, i64>(3)?,
            "media_count": r.get::<_, i64>(4)?,
        })),
    ).optional().ok().flatten()
}

// -------------------------------------------------------------------------
// Read-only catalog queries and bounded media resolution (used by MCP).
// -------------------------------------------------------------------------

pub(crate) struct CatalogMedia {
    pub(crate) index: i64,
    pub(crate) kind: String,
    pub(crate) payload: Value,
    pub(crate) cache_keys: Vec<String>,
}

pub(crate) fn cache_root_for(db: &Connection, account_id: &str) -> PathBuf {
    if table_exists(db, "native_moments_sync_v1") {
        if let Ok(value) = db.query_row(
            "SELECT sns_cache_dir FROM native_moments_sync_v1 WHERE account_id=?",
            [account_id], |r| r.get::<_, String>(0),
        ) {
            let path = PathBuf::from(value);
            if path.is_absolute() { return path; }
        }
    }
    default_sns_cache_dir()
}

pub(crate) fn resolve_cached_media(root: &Path, media: &CatalogMedia)
    -> Option<(PathBuf, String, String, u64)>
{
    let payload_locator = media.payload.get("cache_locator")
        .or_else(|| media.payload.get("cacheLocator"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty() && name.len() <= 128);
    if let Some(name) = payload_locator {
        if let Some((path, mime, kind, size)) = safe_cache_candidate(root, name) {
            if kind == media.kind {
                return Some((path, mime, kind, size));
            }
        }
    }
    let canonical_root = safe_cache_root(root)?;
    let extensions: &[&str] = if media.kind == "video" {
        &[".mp4", ".webm"]
    } else {
        &[".jpg", ".jpeg", ".png", ".webp", ".gif"]
    };
    for key in &media.cache_keys {
        if key.len() != 32 || !key.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
        for ext in extensions {
            let name = format!("{key}{ext}");
            if let Some((path, mime, kind, size)) = safe_cache_candidate(&canonical_root, &name) {
                if kind == media.kind {
                    return Some((path, mime, kind, size));
                }
            }
        }
    }
    None
}

pub(crate) fn validate_cache_locator(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128
        && !value.starts_with('.')
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && [".jpg", ".jpeg", ".png", ".gif", ".webp", ".mp4"]
            .iter().any(|ext| value.to_ascii_lowercase().ends_with(ext))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use crate::moments_local_sync::legacy;

    fn tiny_jpeg() -> Vec<u8> {
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xe0];
        bytes.extend_from_slice(&[0u8; 60]);
        bytes
    }

    #[test]
    fn xml_parser_extracts_normalized_fields_media_and_location() {
        let xml = br#"<TimelineObject><id>99</id><username>wxid_author</username>
          <createTime>1700000123</createTime><contentDesc>Hello &amp; world</contentDesc>
          <type>3</type>
          <location latitude="23.12" longitude="113.25"><city>Guangzhou</city><poiName>Campus</poiName></location>
          <likeUser><username>wxid_a</username></likeUser>
          <commentUser><id>c1</id><nickname>Alice</nickname><username>wxid_a</username><content>Nice</content></commentUser>
          <media><url md5="0123456789abcdef0123456789abcdef" token="secret-token">https://example.test/a.jpg?token=secret-token&amp;idx=1</url>
            <thumb>https://example.test/thumb.jpg</thumb><livePhoto><url>https://example.test/live.mp4</url></livePhoto></media>
        </TimelineObject>"#;
        let post = parse_post("99", "wxid_author", xml, 0, None).unwrap();
        assert_eq!(post.id, "99");
        assert_eq!(post.author_id, "wxid_author");
        assert_eq!(post.created_at, 1700000123);
        assert_eq!(post.text, "Hello & world");
        assert_eq!(post.media.len(), 1);
        assert_eq!(post.media[0].kind, "image");
        let serialized = media_payload_json(&post.media[0]);
        assert!(!serialized.contains("secret-token"));
        assert!(!serialized.contains("example.test"));
        assert!(serialized.contains("livePhoto"));
        assert_eq!(post.likes, json!(["wxid_a"]));
        assert_eq!(post.comments[0]["content"], "Nice");
        assert_eq!(post.location["city"], "Guangzhou");
    }

    #[test]
    fn cache_resolution_uses_md5_normalized_url_and_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("sns_cache");
        fs::create_dir(&cache).unwrap();
        let raw = "https://example.test/a.jpg?token=abc&idx=2&x=1";
        let normalized = normalized_cache_url(raw);
        assert!(!normalized.contains("token"));
        assert!(!normalized.contains("idx"));
        let key = hex::encode(md5_bytes(normalized.as_bytes()));
        fs::write(cache.join(format!("{key}.jpg")), tiny_jpeg()).unwrap();
        let draft = MediaDraft {
            kind: "image".into(), mime_type: None, local_available: false,
            cache_keys: vec![key], live_photo: None,
        };
        let resolved = resolve_draft_media(&cache, &draft).unwrap();
        assert_eq!(resolved.1, "image/jpeg");
        assert_eq!(resolved.2, "image");
        assert!(!resolved.0.contains(['\\', '/']) && !resolved.0.starts_with(r"\\?"));
        assert!(safe_cache_candidate(&cache, "../escape.jpg").is_none());
        assert!(safe_cache_candidate(&cache, "sub/dir.jpg").is_none());
        assert!(!validate_cache_locator("../escape.jpg"));
    }

    #[test]
    fn ingest_sns_rows_maps_media_and_rerun_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        fs::create_dir(&live).unwrap();
        let store = EventStore::init(&live).unwrap();
        let cache = dir.path().join("sns_cache");
        fs::create_dir(&cache).unwrap();
        let raw_url = "https://example.test/pic.jpg?token=t";
        let key = hex::encode(md5_bytes(normalized_cache_url(raw_url).as_bytes()));
        fs::write(cache.join(format!("{key}.jpg")), tiny_jpeg()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE snstimeline(tid TEXT, user_name TEXT, content TEXT, create_time INTEGER);",
        ).unwrap();
        let xml1 = format!(
            "<Timeline><createTime>1700000001</createTime><contentDesc>first</contentDesc>\
             <media><url>{raw_url}</url></media></Timeline>"
        );
        let xml2 = "<Timeline><createTime>1700000002</createTime><contentDesc>second</contentDesc></Timeline>";
        conn.execute("INSERT INTO snstimeline VALUES('p1','wxid_a',?,1700000001)", [&xml1]).unwrap();
        conn.execute("INSERT INTO snstimeline VALUES('p2','wxid_b',?,1700000002)", [xml2]).unwrap();
        let first = ingest_sns_rows(&store, &conn, "wxid_owner", &cache, 100).unwrap();
        assert_eq!((first.created, first.revised, first.unchanged), (2, 0, 0));
        assert_eq!((first.post_count, first.media_count), (2, 1));
        store.write_connection().unwrap().execute(
            "INSERT INTO native_moments_sync_v1
             (account_id,sns_cache_dir,source_stamp,last_sync_at,last_result,last_error_code,post_count,media_count)
             VALUES('wxid_owner',?,'test',1,'ok',NULL,2,1)",
            [cache.to_string_lossy()],
        ).unwrap();
        let second = ingest_sns_rows(&store, &conn, "wxid_owner", &cache, 100).unwrap();
        assert_eq!((second.created, second.revised, second.unchanged), (0, 0, 2));
        let search = legacy::search_catalog(
            &Store::open_live(store.clone()).unwrap(), "wxid_owner", None, "first",
            0, 253_402_300_799, 10, 0,
        ).unwrap();
        assert_eq!(search["total"], 1);
        let media = &search["items"][0]["media"][0];
        assert_eq!(media["local_available"], true);
        assert_eq!(media["mime_type"], "image/jpeg");
        assert!(media.get("cache_locator").is_none());
        assert!(media.get("cache_keys").is_none());
        let row = legacy::load_media(&Store::open_live(store.clone()).unwrap(), "wxid_owner", "p1", 0)
            .unwrap().unwrap();
        let resolved = resolve_cached_media(&row.1, &row.0).unwrap();
        assert_eq!(resolved.2, "image");
        assert!(!resolved.0.to_string_lossy().starts_with(r"\\?\"));
        conn.execute("UPDATE snstimeline SET content=? WHERE tid='p2'", [xml2.replace("second", "second revised")]).unwrap();
        let third = ingest_sns_rows(&store, &conn, "wxid_owner", &cache, 100).unwrap();
        assert_eq!((third.created, third.revised, third.unchanged), (0, 1, 1));
    }

    #[test]
    fn legacy_preview_commit_is_idempotent_and_conflicts_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("legacy.sqlite3");
        {
            let conn = Connection::open(&source).unwrap();
            conn.execute_batch(
                "CREATE TABLE moments_posts(account_id TEXT,id TEXT,timestamp INTEGER,username TEXT,payload TEXT,
                   PRIMARY KEY(account_id,id));
                 CREATE TABLE moments_media(account_id TEXT,post_id TEXT,ordinal INTEGER,payload TEXT,cache_locator TEXT,
                   PRIMARY KEY(account_id,post_id,ordinal));"
            ).unwrap();
            let payload1 = json!({
                "id":"p1","nickname":"Alice","createTime":1700000001,"contentDesc":"legacy one",
                "type":3,"likes":["wxid_b"],"comments":[{"id":"1","nickname":"B","username":"wxid_b","content":"hi"}],
                "location":{"city":"GZ"}
            }).to_string();
            let payload2 = json!({
                "id":"p2","nickname":"Bob","createTime":1700000002,"contentDesc":"legacy two",
                "type":3,"likes":[],"comments":[],"location":{}
            }).to_string();
            conn.execute("INSERT INTO moments_posts VALUES('wxid_legacy','p1',1700000001,'wxid_a',?)", [&payload1]).unwrap();
            conn.execute("INSERT INTO moments_posts VALUES('wxid_legacy','p2',1700000002,'wxid_b',?)", [&payload2]).unwrap();
            conn.execute("INSERT INTO moments_media VALUES('wxid_legacy','p1',0,?,NULL)",
                [r#"{"type":"image","mime_type":"image/jpeg","local_available":true}"#]).unwrap();
            conn.execute("INSERT INTO moments_media VALUES('wxid_legacy','p1',1,?,NULL)",
                [r#"{"type":"video","local_available":false}"#]).unwrap();
        }
        let target = dir.path().join("live");
        fs::create_dir(&target).unwrap();
        EventStore::init(&target).unwrap();
        let preview = legacy::preview_legacy(&source, &target, "wxid_dest").unwrap();
        assert_eq!((preview.posts, preview.media), (2, 2));
        let confirmation = preview.confirmation.clone();
        let receipt = legacy::commit_legacy(&source, &target, "wxid_dest", &confirmation).unwrap();
        assert_eq!((receipt.posts_created, receipt.media_created, receipt.unchanged), (2, 2, 0));
        let rerun = legacy::commit_legacy(&source, &target, "wxid_dest", &confirmation).unwrap();
        assert_eq!((rerun.posts_created, rerun.media_created, rerun.unchanged), (0, 0, 2));
        assert!(legacy::commit_legacy(&source, &target, "wxid_dest", &"0".repeat(64)).is_err());

        // A conflicting existing row is rejected instead of silently overwritten.
        let events = EventStore::open(&target).unwrap();
        events.write_connection().unwrap().execute(
            "UPDATE native_moments_v1 SET source_hash=? WHERE account_id='wxid_dest' AND post_id='p1'",
            ["f".repeat(64)],
        ).unwrap();
        assert!(matches!(
            legacy::commit_legacy(&source, &target, "wxid_dest", &confirmation),
            Err(Error::Conflict)
        ));
    }
}

pub(super) fn search_folded(post: &ParsedPost) -> String {
    let mut folded = post.text.to_lowercase();
    if let Some(comments) = post.comments.as_array() {
        for comment in comments {
            if let Some(content) = comment.get("content").and_then(Value::as_str) {
                folded.push(' ');
                folded.push_str(&content.to_lowercase());
            }
        }
    }
    folded.truncate(MAX_POST_TEXT * 2);
    folded
}
