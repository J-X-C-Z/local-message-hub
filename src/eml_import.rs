//! Offline, bounded single-part text/plain RFC 5322 message import.
use crate::{events::{EventStore,IngestRequest,NormalizedMessage},legacy_import::read_stable_source};
use base64::{Engine,engine::general_purpose::STANDARD};
use chrono::DateTime;
use serde::Serialize;
use sha2::{Digest,Sha256};
use std::{collections::BTreeMap,path::Path};

pub(crate) const PRODUCER: &str = "@offline/eml-v1";
pub(crate) const MAX_FILE: usize = 256 * 1024;
pub(crate) const MAX_LIVE_FILE: usize = 8 * 1024 * 1024;
pub(crate) const MAX_LIVE_BODY: usize = 64 * 1024;
const MAX_LIVE_HEADER: usize = 64 * 1024;
pub(crate) const MAX_LIVE_SUMMARY: usize = 2048;
const MAX_HEADERS: usize = 16 * 1024;
const MAX_HEADER_VALUE: usize = 4 * 1024;
const MAX_HEADER_LINES: usize = 128;
const MAX_BODY: usize = 64 * 1024;
const USED_HEADERS: &[&str] = &[
    "from","to","date","subject","message-id","references","in-reply-to",
    "mime-version","content-type","content-transfer-encoding","content-disposition",
];

#[derive(Debug,thiserror::Error)]
pub enum ImportError {
    #[error("detached EML file unavailable or too large")]
    Source,
    #[error("expected a bounded single-part text/plain EML message")]
    Format,
    #[error("EML body was truncated or exceeds the bounded text limit")]
    Truncated,
    #[error("EML needs one simple exact From and To mailbox including the explicit target mailbox")]
    Account,
    #[error("EML needs one valid Message-ID and unambiguous optional thread IDs")]
    Identity,
    #[error("EML needs a valid date with explicit numeric time offset")]
    Date,
    #[error("target is not an available initialized ordinary Rust archive")]
    Archive,
    #[error("confirmation does not match this exact EML preview")]
    Confirmation,
    #[error("EML import was not confirmed; retry this exact preview if the result is uncertain")]
    Apply,
}
type Result<T> = std::result::Result<T,ImportError>;

fn split_headers(mut bytes: &[u8]) -> Result<(BTreeMap<String,String>,&[u8])> {
    let mut values: BTreeMap<String,String> = BTreeMap::new();
    let mut last: Option<String> = None;
    let mut end = 0;
    let mut has_header = false;
    for _ in 0..MAX_HEADER_LINES {
        let newline = bytes.iter().take(1_000).position(|&b| b == b'\n').ok_or(ImportError::Format)?;
        let (line,rest) = bytes.split_at(newline+1);
        end += line.len();
        if end > MAX_HEADERS { return Err(ImportError::Format); }
        bytes = rest;
        let line = &line[..line.len()-1];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.len() > 998 || !line.iter().all(|&b| b == b'\t' || (b' '..=b'~').contains(&b)) {
            return Err(ImportError::Format);
        }
        let text = std::str::from_utf8(line).map_err(|_|ImportError::Format)?;
        if text.is_empty() { return Ok((values,bytes)); }
        if text.starts_with([' ','\t']) {
            if !has_header { return Err(ImportError::Format); }
            if let Some(key) = &last {
                let field = values.get_mut(key).ok_or(ImportError::Format)?;
                field.push(' ');
                field.push_str(text.trim());
                if field.len() > MAX_HEADER_VALUE { return Err(ImportError::Format); }
            }
            continue;
        }
        let (name,value) = text.split_once(':').ok_or(ImportError::Format)?;
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(ImportError::Format);
        }
        has_header = true;
        let key = name.to_ascii_lowercase();
        last = if USED_HEADERS.contains(&key.as_str()) {
            if values.insert(key.clone(),value.trim().to_owned()).is_some() { return Err(ImportError::Format); }
            Some(key)
        } else { None };
    }
    Err(ImportError::Format)
}

fn mailbox(label: &str) -> Option<String> {
    if label.len() > 254 { return None; }
    let (local,domain) = label.split_once('@')?;
    if !(1..=64).contains(&local.len()) || !local.split('.').all(|part|
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))) {
        return None;
    }
    if !domain.contains('.') || !domain.split('.').all(|part|
        (1..=63).contains(&part.len()) && !part.starts_with('-') && !part.ends_with('-')
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
        return None;
    }
    Some(format!("{local}@{}",domain.to_ascii_lowercase()))
}

fn address(header: &str) -> Option<(String,String)> {
    if let Some((name,bracket)) = header.split_once('<') {
        let name = name.trim();
        if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b" .'-_".contains(&b)) { return None; }
        let id = mailbox(bracket.strip_suffix('>')?)?;
        let name = if name.is_empty() { id.clone() } else { name.to_owned() };
        Some((id,name))
    } else {
        let id = mailbox(header)?;
        Some((id.clone(),id))
    }
}

fn identities(header: &str) -> Result<Vec<&str>> {
    let values: Vec<_> = header.split_ascii_whitespace().collect();
    if values.is_empty() || values.len() > 16 || values.iter().any(|v|
        v.strip_prefix('<').and_then(|v|v.strip_suffix('>')).and_then(mailbox).is_none()) {
        return Err(ImportError::Identity);
    }
    Ok(values)
}

fn stable(account: &str, literal: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(account);
    hash.update([0]);
    hash.update(literal);
    format!("email-{}",hex::encode(hash.finalize()))
}

fn utc_seconds(value: &str) -> Option<i64> {
    let zone = value.split_ascii_whitespace().last()?;
    if zone.len() != 5 || zone == "-0000" || !zone.starts_with(['+','-'])
        || !zone[1..].bytes().all(|b| b.is_ascii_digit()) { return None; }
    let date = DateTime::parse_from_rfc2822(value).ok()?;
    (date.timestamp() >= 0 && date.timestamp_subsec_nanos() == 0).then_some(date.timestamp())
}

fn quoted_printable(raw: &[u8]) -> Result<Vec<u8>> {
    fn hex(b: u8) -> Option<u8> {
        match b { b'0'..=b'9'=>Some(b-b'0'),b'A'..=b'F'=>Some(b-b'A'+10),_=>None }
    }
    let mut i=0;
    let mut decoded=Vec::new();
    while i < raw.len() {
        let b=raw[i];
        if b == b'=' {
            let remaining=&raw[i+1..];
            if remaining.starts_with(b"\r\n") { i+=3; continue; }
            if remaining.starts_with(b"\n") { i+=2; continue; }
            let high=remaining.first().copied().and_then(hex).ok_or(ImportError::Format)?;
            let low=remaining.get(1).copied().and_then(hex).ok_or(ImportError::Format)?;
            decoded.push(high*16+low);
            i+=3;
        } else {
            if !(b == b'\t' || b == b'\r' || b == b'\n' || (b' '..=b'~').contains(&b)) {
                return Err(ImportError::Format);
            }
            decoded.push(b);
            i+=1;
        }
        if decoded.len() > MAX_BODY { return Err(ImportError::Format); }
    }
    Ok(decoded)
}

fn body(headers: &BTreeMap<String,String>, raw: &[u8]) -> Result<String> {
    let get = |key: &str| headers.get(key).map(String::as_str);
    if get("mime-version").is_some_and(|v| v != "1.0") || get("content-disposition").is_some() {
        return Err(ImportError::Format);
    }
    let mut content = get("content-type").unwrap_or("text/plain").split(';').map(str::trim);
    if !content.next().is_some_and(|v|v.eq_ignore_ascii_case("text/plain")) { return Err(ImportError::Format); }
    let mut ascii=true;
    if let Some(parameter)=content.next() {
        let (key,value)=parameter.split_once('=').ok_or(ImportError::Format)?;
        if !key.trim().eq_ignore_ascii_case("charset") || content.next().is_some() { return Err(ImportError::Format); }
        let value=value.trim();
        let value=value.strip_prefix('"').and_then(|inner|inner.strip_suffix('"')).unwrap_or(value);
        if value.eq_ignore_ascii_case("utf-8") { ascii=false; }
        else if !value.eq_ignore_ascii_case("us-ascii") { return Err(ImportError::Format); }
    }
    let encoded=get("content-transfer-encoding").unwrap_or("7bit");
    let decoded = if encoded.eq_ignore_ascii_case("base64") {
        let compact: Vec<u8> = raw.iter().copied().filter(|b| !matches!(b,b'\r'|b'\n')).collect();
        if compact.len() > (MAX_BODY.div_ceil(3))*4 { return Err(ImportError::Format); }
        STANDARD.decode(compact).map_err(|_|ImportError::Format)?
    } else if encoded.eq_ignore_ascii_case("quoted-printable") {
        quoted_printable(raw)?
    } else if encoded.eq_ignore_ascii_case("8bit") || (encoded.eq_ignore_ascii_case("7bit") && raw.is_ascii()) {
        if raw.len() > MAX_BODY { return Err(ImportError::Format); }
        raw.to_vec()
    } else { return Err(ImportError::Format); };
    if decoded.len() > MAX_BODY || (ascii && !decoded.is_ascii())
        || decoded.iter().any(|b| *b == 0 || (*b < b' ' && !matches!(b,b'\n'|b'\r'|b'\t')) || *b == 127) {
        return Err(ImportError::Format);
    }
    let text=std::str::from_utf8(&decoded).map_err(|_|ImportError::Format)?.trim();
    if text.is_empty() { return Err(ImportError::Format); }
    Ok(text.to_owned())
}

pub(crate) fn canonical_account(account: &str) -> bool { mailbox(account).as_deref() == Some(account) }

pub(crate) fn decode(raw: &[u8], account: &str) -> Result<NormalizedMessage> {
    if !canonical_account(account) { return Err(ImportError::Account); }
    let (headers,raw_body)=split_headers(raw)?;
    let get=|key: &str|headers.get(key).map(String::as_str);
    let (from,name)=get("from").and_then(address).ok_or(ImportError::Account)?;
    let (to,_)=get("to").and_then(address).ok_or(ImportError::Account)?;
    if from != account && to != account { return Err(ImportError::Account); }
    let ids=identities(get("message-id").ok_or(ImportError::Identity)?)?;
    if ids.len()!=1 { return Err(ImportError::Identity); }
    let references=get("references").map(identities).transpose()?;
    let reply=get("in-reply-to").map(identities).transpose()?;
    let root=references.as_ref().or(reply.as_ref()).map_or(ids[0],|ids|ids[0]);
    let timestamp=get("date").and_then(utc_seconds).ok_or(ImportError::Date)?;
    let subject=get("subject").filter(|s| !s.is_empty()).unwrap_or("（无主题）");
    if subject.contains("=?") || subject.contains('\t') { return Err(ImportError::Format); }
    let text=body(&headers,raw_body)?;
    Ok(NormalizedMessage{
        platform:"email".into(),account_id:account.into(),conversation_id:stable(account,root),
        message_id:stable(account,ids[0]),title:Some(subject.to_owned()),
        is_self:from==account,sender_id:Some(from),sender_name:Some(name),timestamp,text:Some(text),
    })
}

// -------------------------------------------------------------------------
// Tolerant live-mail decoding for IMAP-synchronized messages.
// The strict offline `decode` above remains unchanged for explicit EML imports.
// -------------------------------------------------------------------------

fn live_headers(block: &[u8]) -> Option<Vec<(String, String)>> {
    if block.len() > MAX_LIVE_HEADER { return None; }
    let text = String::from_utf8_lossy(block);
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with([' ', '\t']) {
            let last = headers.last_mut()?;
            let folded = line.trim();
            if last.1.len() + 1 + folded.len() <= MAX_HEADER_VALUE {
                last.1.push(' ');
                last.1.push_str(folded);
            }
            continue;
        }
        if headers.len() >= MAX_HEADER_LINES { return None; }
        let (name, value) = line.split_once(':')?;
        if name.is_empty() || name.len() > 64
            || !name.bytes().all(|b| (33..=126).contains(&b) && b != b':')
        {
            return None;
        }
        if value.len() > MAX_LIVE_HEADER { return None; }
        headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
    }
    Some(headers)
}

fn header_first<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
}

fn split_live_message(raw: &[u8]) -> Option<(&[u8], &[u8])> {
    if raw.len() > MAX_LIVE_FILE { return None; }
    let mut index = None;
    for offset in 0..raw.len().saturating_sub(3) {
        if &raw[offset..offset + 4] == b"\r\n\r\n" {
            index = Some((offset, 4)); break;
        }
        if &raw[offset..offset + 2] == b"\n\n" {
            index = Some((offset, 2)); break;
        }
    }
    let (end, sep) = index?;
    if end > MAX_LIVE_HEADER { return None; }
    Some((&raw[..end], &raw[end + sep..]))
}

fn rfc2047_decode(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("=?") {
        out.push_str(&rest[..start]);
        let Some(end_rel) = rest[start + 2..].find("?=") else {
            out.push_str(&rest[start..]);
            return out.chars().take(2048).collect();
        };
        let token = &rest[start + 2..start + 2 + end_rel];
        let mut pieces = token.split('?');
        let (Some(charset), Some(encoding), Some(encoded), None) =
            (pieces.next(), pieces.next(), pieces.next(), pieces.next())
        else {
            out.push_str(&rest[start..start + 2 + end_rel + 2]);
            rest = &rest[start + 2 + end_rel + 2..];
            continue;
        };
        let charset = charset.split('*').next().unwrap_or(charset).to_ascii_lowercase();
        let bytes = match encoding.to_ascii_uppercase().as_str() {
            "B" => STANDARD.decode(encoded.as_bytes()).ok(),
            "Q" => {
                let mut decoded = Vec::new();
                let mut bytes = encoded.bytes();
                let mut valid = true;
                while let Some(byte) = bytes.next() {
                    if byte == b'_' {
                        decoded.push(b' ');
                    } else if byte == b'=' {
                        let hi = bytes.next().and_then(|b| (b as char).to_digit(16));
                        let lo = bytes.next().and_then(|b| (b as char).to_digit(16));
                        if let (Some(hi), Some(lo)) = (hi, lo) {
                            decoded.push((hi * 16 + lo) as u8);
                        } else {
                            valid = false; break;
                        }
                    } else {
                        decoded.push(byte);
                    }
                }
                valid.then_some(decoded)
            }
            _ => None,
        };
        let decoded = bytes.and_then(|bytes| decode_charset(&bytes, &charset));
        match decoded {
            Some(text) => out.push_str(&text),
            None => out.push_str(&rest[start..start + 2 + end_rel + 2]),
        }
        rest = &rest[start + 2 + end_rel + 2..];
        if out.len() > 8192 { break; }
    }
    out.push_str(rest);
    out.chars().take(2048).collect()
}

fn extract_addresses(value: &str) -> Vec<(String, String)> {
    let decoded = rfc2047_decode(value);
    let mut found = Vec::new();
    let mut rest = decoded.as_str();
    while let Some(open) = rest.find('<') {
        let display_raw = rest[..open].trim().trim_matches('"').trim();
        let Some(close_rel) = rest[open + 1..].find('>') else { break; };
        let candidate = rest[open + 1..open + 1 + close_rel].trim();
        if let Some(email) = mailbox(candidate) {
            let display = display_raw.trim().to_owned();
            found.push((email.clone(), if display.is_empty() { email } else { display }));
        }
        rest = &rest[open + 1 + close_rel + 1..];
    }
    if found.is_empty() {
        for segment in decoded.split(',') {
            for token in segment.split_ascii_whitespace() {
                let token = token.trim_matches(|c: char| matches!(c, '"' | '(' | ')' | '<' | '>'));
                if let Some(email) = mailbox(token) {
                    found.push((email.clone(), email));
                    break;
                }
            }
        }
    } else {
        // Also capture comma-separated addresses without angle brackets.
        let stripped = decoded.as_str();
        for segment in stripped.split(',') {
            if segment.contains('<') { continue; }
            for token in segment.split_ascii_whitespace() {
                if let Some(email) = mailbox(token.trim_matches(|c: char| matches!(c, '"' | '(' | ')'))) {
                    if !found.iter().any(|(known, _)| known.eq_ignore_ascii_case(&email)) {
                        found.push((email.clone(), email));
                    }
                    break;
                }
            }
        }
    }
    found
}

fn extract_message_ids(value: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = value;
    while let Some(open) = rest.find('<') {
        let Some(close) = rest[open + 1..].find('>') else { break; };
        let token = &rest[open..open + 1 + close + 1];
        let text = &rest[open + 1..open + 1 + close];
        if !text.is_empty() && text.len() <= 900 && !text.chars().any(char::is_control)
            && text.contains('@') && ids.len() < 16
        {
            ids.push(token.to_owned());
        }
        rest = &rest[open + 1 + close + 1..];
    }
    if ids.is_empty() {
        for token in value.split_ascii_whitespace() {
            let cleaned = token.trim_matches(|c: char| matches!(c, '<' | '>' | ','));
            if !cleaned.is_empty() && cleaned.len() <= 900 && cleaned.contains('@')
                && !cleaned.chars().any(char::is_control)
            {
                ids.push(format!("<{cleaned}>"));
                if ids.len() >= 16 { break; }
            }
        }
    }
    ids
}

fn live_timestamp(value: &str) -> i64 {
    let value = rfc2047_decode(value);
    let value = value.trim();
    if let Ok(date) = DateTime::parse_from_rfc2822(value) {
        if date.timestamp() >= 0 { return date.timestamp(); }
    }
    if let Ok(date) = DateTime::parse_from_rfc3339(value) {
        if date.timestamp() >= 0 { return date.timestamp(); }
    }
    0
}

fn live_qp(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b == b'=' {
            let remaining = &raw[i + 1..];
            if remaining.starts_with(b"\r\n") { i += 3; continue; }
            if remaining.starts_with(b"\n") { i += 2; continue; }
            let hi = remaining.first().and_then(|b| (*b as char).to_digit(16))?;
            let lo = remaining.get(1).and_then(|b| (*b as char).to_digit(16))?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
        if out.len() > MAX_LIVE_BODY { return None; }
    }
    Some(out)
}

#[cfg(target_os = "windows")]
fn windows_multibyte(bytes: &[u8], codepage: u32) -> Option<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            multi_byte_str: *const u8,
            cb_multi_byte: i32,
            wide_char_str: *mut u16,
            cch_wide_char: i32,
        ) -> i32;
    }
    if bytes.is_empty() { return Some(String::new()); }
    let len = bytes.len().try_into().ok()?;
    let needed = unsafe {
        MultiByteToWideChar(codepage, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0)
    };
    if needed <= 0 { return None; }
    let mut wide = vec![0u16; needed as usize];
    let written = unsafe {
        MultiByteToWideChar(codepage, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), needed)
    };
    if written != needed { return None; }
    String::from_utf16(&wide).ok()
}

fn decode_charset(bytes: &[u8], charset: &str) -> Option<String> {
    let charset = charset.trim().trim_matches('"').to_ascii_lowercase();
    match charset.as_str() {
        "" | "utf-8" | "utf8" | "us-ascii" | "ascii" => Some(String::from_utf8_lossy(bytes).into_owned()),
        "iso-8859-1" | "latin1" | "latin-1" => Some(bytes.iter().map(|b| char::from(*b)).collect()),
        "gbk" | "gb2312" | "gb18030" | "cp936" => {
            #[cfg(target_os = "windows")]
            {
                let codepage = if charset == "gbk" || charset == "cp936" { 936 } else { 54936 };
                if let Some(text) = windows_multibyte(bytes, codepage) { return Some(text); }
            }
            std::str::from_utf8(bytes).ok().map(str::to_owned)
        }
        _ => std::str::from_utf8(bytes).ok().map(str::to_owned),
    }
}

fn decode_transfer(body: &[u8], encoding: &str) -> Option<Vec<u8>> {
    match encoding.trim().to_ascii_lowercase().as_str() {
        "" | "7bit" | "8bit" | "binary" => {
            if body.len() > MAX_LIVE_FILE { return None; }
            Some(body.to_vec())
        }
        "base64" => {
            let compact: Vec<u8> = body.iter().copied()
                .filter(|b| !matches!(b, b' ' | b'\r' | b'\n' | b'\t')).collect();
            let decoded = STANDARD.decode(compact).ok()?;
            (decoded.len() <= MAX_LIVE_FILE).then_some(decoded)
        }
        "quoted-printable" => live_qp(body),
        _ => None,
    }
}

fn decode_html_entities(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let tail = &rest[index + 1..];
        if let Some(end) = tail.find(';').filter(|end| *end <= 12) {
            let entity = &tail[..end];
            let decoded = match entity.to_ascii_lowercase().as_str() {
                "nbsp" => Some(' '),
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                other if other.starts_with("#x") => u32::from_str_radix(&other[2..], 16).ok().and_then(char::from_u32),
                other if other.starts_with('#') => other[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &tail[end + 1..];
                continue;
            }
        }
        out.push('&');
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn strip_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len().min(MAX_LIVE_BODY));
    let lower = value.to_ascii_lowercase();
    let mut i = 0usize;
    while i < value.len() {
        if lower[i..].starts_with("<script") || lower[i..].starts_with("<style") {
            let close = if lower[i..].starts_with("<script") { "</script>" } else { "</style>" };
            if let Some(end) = lower[i..].find(close) {
                i += end + close.len();
                continue;
            }
            break;
        }
        let ch = value[i..].chars().next().unwrap();
        if ch == '<' {
            if let Some(end) = value[i..].find('>') {
                i += end + 1;
                out.push(' ');
                continue;
            }
            break;
        }
        out.push(ch);
        i += ch.len_utf8();
        if out.len() > MAX_LIVE_BODY * 2 { break; }
    }
    let decoded = decode_html_entities(&out);
    let mut collapsed = String::with_capacity(decoded.len());
    let mut space = false;
    let mut newlines = 0;
    for ch in decoded.chars() {
        if ch == '\r' { continue; }
        if ch == '\n' {
            if newlines < 2 && !collapsed.is_empty() { collapsed.push('\n'); }
            newlines += 1;
            space = false;
        } else if ch.is_whitespace() {
            if !space && !collapsed.is_empty() && !collapsed.ends_with('\n') {
                collapsed.push(' ');
                space = true;
            }
        } else {
            newlines = 0;
            space = false;
            collapsed.push(ch);
        }
        if collapsed.len() > MAX_LIVE_BODY * 2 { break; }
    }
    collapsed.trim().to_owned()
}

fn parse_content_type(value: &str) -> (String, Vec<(String, String)>) {
    let mut parts = value.split(';');
    let base = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let params = parts.filter_map(|part| {
        let (key, value) = part.split_once('=')?;
        Some((
            key.trim().to_ascii_lowercase(),
            value.trim().trim_matches('"').to_owned(),
        ))
    }).collect();
    (base, params)
}

fn param<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    params.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
}

enum LivePart {
    Plain(String),
    Html(String),
}

fn decode_part_body(headers: &[(String, String)], body: &[u8], depth: usize) -> Result<Option<LivePart>> {
    if depth > 4 { return Err(ImportError::Format); }
    let disposition = header_first(headers, "content-disposition").unwrap_or("");
    if disposition.trim_start().to_ascii_lowercase().starts_with("attachment") {
        return Ok(None);
    }
    let ctype = header_first(headers, "content-type").unwrap_or("text/plain; charset=utf-8");
    let (base, params) = parse_content_type(ctype);
    if base.starts_with("multipart/") {
        let boundary = param(&params, "boundary").filter(|value| {
            !value.is_empty() && value.len() <= 200
                && value.bytes().all(|b| b.is_ascii_graphic() && b != b'"')
        }).ok_or(ImportError::Format)?;
        let mut parts: Vec<&[u8]> = Vec::new();
        let mut current: Option<usize> = None;
        let mut closed = false;
        let mut pos = 0usize;
        let marker = format!("--{boundary}");
        while pos <= body.len() {
            let line_end = body[pos..].iter().position(|b| *b == b'\n').map(|n| pos + n);
            let end = line_end.unwrap_or(body.len());
            let mut line = &body[pos..end];
            if line.ends_with(b"\r") { line = &line[..line.len() - 1]; }
            if line.starts_with(marker.as_bytes()) {
                let rest = &line[marker.len()..];
                if rest.starts_with(b"--") {
                    if let Some(start) = current {
                        if pos >= start {
                            let mut part = &body[start..pos];
                            if part.ends_with(b"\r\n") { part = &part[..part.len() - 2]; }
                            else if part.ends_with(b"\n") { part = &part[..part.len() - 1]; }
                            parts.push(part);
                        }
                    }
                    current = None;
                    closed = true;
                    break;
                }
                if let Some(start) = current {
                    if pos >= start {
                        let mut part = &body[start..pos];
                        if part.ends_with(b"\r\n") { part = &part[..part.len() - 2]; }
                        else if part.ends_with(b"\n") { part = &part[..part.len() - 1]; }
                        parts.push(part);
                    }
                }
                current = Some(line_end.map(|end| end + 1).unwrap_or(body.len()));
                if parts.len() >= 64 { return Err(ImportError::Format); }
            }
            if line_end.is_none() { break; }
            pos = end + 1;
        }
        if !closed {
            // Some real-world mailers omit the closing delimiter even though the
            // message literal is complete (verified by IMAP RFC822.SIZE). Accept
            // the final part rather than blocking the account forever.
            if let Some(start) = current {
                if start < body.len() {
                    parts.push(&body[start..]);
                }
            }
        }
        if parts.is_empty() { return Err(ImportError::Format); }
        let mut plain = Vec::new();
        let mut html = Vec::new();
        for part in parts {
            let Some(split) = find_part_header_end(part) else { continue; };
            let Some(part_headers) = live_headers(&part[..split.0]) else { continue; };
            match decode_part_body(&part_headers, &part[split.0 + split.1..], depth + 1) {
                Ok(Some(LivePart::Plain(text))) => plain.push(text),
                Ok(Some(LivePart::Html(text))) => html.push(text),
                Ok(None) => {}
                Err(ImportError::Truncated) => return Err(ImportError::Truncated),
                Err(_) => {}
            }
        }
        if !plain.is_empty() {
            return Ok(Some(LivePart::Plain(plain.join("\n\n"))));
        }
        if !html.is_empty() {
            return Ok(Some(LivePart::Html(strip_html(&html.join("\n")))));
        }
        return Ok(None);
    }
    let is_plain = base == "text/plain" || base.is_empty();
    let is_html = base == "text/html";
    if !is_plain && !is_html { return Ok(None); }
    let encoding = header_first(headers, "content-transfer-encoding").unwrap_or("7bit");
    if body.len() > MAX_LIVE_FILE { return Err(ImportError::Truncated); }
    let decoded = decode_transfer(body, encoding).or_else(|| {
        // A large encoded text part is treated as truncated rather than format-invalid.
        None
    }).ok_or_else(|| {
        if body.len() > MAX_LIVE_BODY { ImportError::Truncated } else { ImportError::Format }
    })?;
    let charset = param(&params, "charset").unwrap_or("utf-8");
    let text = decode_charset(&decoded, charset).ok_or(ImportError::Format)?;
    if is_html {
        let stripped = strip_html(&text);
        if stripped.len() > MAX_LIVE_BODY { return Err(ImportError::Truncated); }
        Ok(Some(LivePart::Html(stripped)))
    } else {
        if text.len() > MAX_LIVE_BODY { return Err(ImportError::Truncated); }
        Ok(Some(LivePart::Plain(text)))
    }
}

fn find_part_header_end(part: &[u8]) -> Option<(usize, usize)> {
    for offset in 0..part.len().saturating_sub(3) {
        if &part[offset..offset + 4] == b"\r\n\r\n" { return Some((offset, 4)); }
        if &part[offset..offset + 2] == b"\n\n" { return Some((offset, 2)); }
    }
    None
}

/// Read-only live-mail decode used by the IMAP synchronizer. Handles common
/// MIME multipart/alternative, HTML fallback, RFC 2047 headers and Windows
/// GBK/GB18030 charsets while preserving strict account identity checks.
pub(crate) fn decode_live(raw: &[u8], account: &str) -> Result<NormalizedMessage> {
    if !canonical_account(account) || raw.len() > MAX_LIVE_FILE {
        return Err(if raw.len() > MAX_LIVE_FILE { ImportError::Truncated } else { ImportError::Account });
    }
    let (header_block, body_bytes) = split_live_message(raw).ok_or(ImportError::Format)?;
    let headers = live_headers(header_block).ok_or(ImportError::Format)?;
    let from_header = header_first(&headers, "from").ok_or(ImportError::Account)?;
    let from_addresses = extract_addresses(from_header);
    let (from, from_name) = from_addresses.into_iter().next().ok_or(ImportError::Account)?;
    let mut account_match = from.eq_ignore_ascii_case(account);
    if !account_match {
        for name in ["to", "cc", "delivered-to", "x-original-to"] {
            if let Some(value) = header_first(&headers, name) {
                if extract_addresses(value).iter().any(|(address, _)| address.eq_ignore_ascii_case(account)) {
                    account_match = true;
                    break;
                }
            }
        }
    }
    if !account_match { return Err(ImportError::Account); }
    let is_self = from.eq_ignore_ascii_case(account);
    let sender_id = if is_self { Some(account.to_owned()) } else { Some(from.to_ascii_lowercase()) };
    let sender_name = if from_name.trim().is_empty() { sender_id.clone() } else {
        Some(from_name.chars().take(512).collect())
    };
    let raw_hash = hex::encode(Sha256::digest(raw));
    let ids = header_first(&headers, "message-id").map(extract_message_ids).unwrap_or_default();
    let message_id_token = ids.first().cloned()
        .unwrap_or_else(|| format!("<sha256-{raw_hash}@live.invalid>"));
    let references = header_first(&headers, "references").map(extract_message_ids).unwrap_or_default();
    let in_reply_to = header_first(&headers, "in-reply-to").map(extract_message_ids).unwrap_or_default();
    let root = references.first().or_else(|| in_reply_to.first())
        .map(String::as_str).unwrap_or(&message_id_token);
    let timestamp = header_first(&headers, "date").map(live_timestamp).unwrap_or(0);
    let subject = header_first(&headers, "subject").map(rfc2047_decode).unwrap_or_default();
    let mut subject: String = subject.chars().filter(|c| !c.is_control() || *c == ' ').take(512).collect();
    subject = subject.trim().to_owned();
    if subject.is_empty() { subject = "(no subject)".into(); }
    while subject.len() > 1024 {
        subject.pop();
    }
    let selected = decode_part_body(&headers, body_bytes, 0)?.ok_or(ImportError::Format)?;
    let mut text = match selected {
        LivePart::Plain(text) => text,
        LivePart::Html(html) => strip_html(&html),
    };
    text = text.trim().to_owned();
    if text.is_empty() { return Err(ImportError::Format); }
    if text.len() > MAX_LIVE_BODY { return Err(ImportError::Truncated); }
    if text.bytes().any(|b| b == 0) { return Err(ImportError::Format); }
    Ok(NormalizedMessage {
        platform: "email".into(),
        account_id: account.into(),
        conversation_id: stable(account, root),
        message_id: stable(account, &message_id_token),
        title: Some(subject),
        is_self,
        sender_id,
        sender_name,
        timestamp,
        text: Some(text),
    })
}

fn bounded_summary(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch == '\0' || (ch.is_control() && !matches!(ch, '\n' | '\r' | '\t')) {
            continue;
        }
        if out.chars().count() >= MAX_LIVE_SUMMARY {
            break;
        }
        out.push(if ch == '\r' { ' ' } else { ch });
    }
    out.trim().to_owned()
}

fn single_header(headers: &[(String, String)], name: &str) -> String {
    let value = header_first(headers, name).unwrap_or("").replace(['\r', '\n'], " ");
    let value: String = value.chars().filter(|c| !c.is_control()).take(512).collect();
    value.trim().to_owned()
}

/// Build a bounded, retry-safe summary record for an oversized or damaged
/// message. Headers and sender identity are still validated against the
/// explicit mailbox, while the body is retained only as a bounded text
/// excerpt when it can be decoded. Callers record the warning code separately.
pub(crate) fn decode_live_summary(raw: &[u8], account: &str, warning_code: &str,
    trusted_mailbox: bool)
    -> Option<NormalizedMessage>
{
    if !canonical_account(account) || raw.is_empty() { return None; }
    let search_end = raw.len().min(MAX_LIVE_HEADER + 4);
    let mut split = None;
    for offset in 0..search_end.saturating_sub(3) {
        if &raw[offset..offset + 4] == b"\r\n\r\n" {
            if offset <= MAX_LIVE_HEADER { split = Some((offset, 4)); }
            break;
        }
        if &raw[offset..offset + 2] == b"\n\n" {
            if offset <= MAX_LIVE_HEADER { split = Some((offset, 2)); }
            break;
        }
    }
    let (end, sep) = split?;
    let headers = live_headers(&raw[..end])?;
    let from_header = header_first(&headers, "from")?;
    let (from, from_name) = extract_addresses(from_header).into_iter().next()?;
    let mut account_match = from.eq_ignore_ascii_case(account);
    if !account_match {
        for name in ["to", "cc", "delivered-to", "x-original-to"] {
            if let Some(value) = header_first(&headers, name) {
                if extract_addresses(value).iter().any(|(a, _)| a.eq_ignore_ascii_case(account)) {
                    account_match = true;
                    break;
                }
            }
        }
    }
    if !account_match && !trusted_mailbox { return None; }
    let is_self = from.eq_ignore_ascii_case(account);
    let sender_id = if is_self { Some(account.to_owned()) } else { Some(from.to_ascii_lowercase()) };
    let sender_name = if from_name.trim().is_empty() { sender_id.clone() } else {
        Some(from_name.chars().take(512).collect())
    };
    let body = &raw[end + sep..];
    let text_excerpt = if body.len() <= 256 * 1024 {
        decode_part_body(&headers, body, 0).ok().flatten().and_then(|part| {
            let value = match part { LivePart::Plain(text) => text, LivePart::Html(html) => strip_html(&html) };
            let value = bounded_summary(&value);
            (!value.is_empty()).then_some(value)
        })
    } else {
        let prefix = &body[..64 * 1024];
        decode_part_body(&headers, prefix, 0).ok().flatten().and_then(|part| {
            let value = match part { LivePart::Plain(text) => text, LivePart::Html(html) => strip_html(&html) };
            let value = bounded_summary(&value);
            (!value.is_empty()).then_some(value)
        })
    };
    let excerpt = text_excerpt.unwrap_or_else(|| format!("[body unavailable: {warning_code}]"));
    let raw_hash = hex::encode(Sha256::digest(&raw[..raw.len().min(64 * 1024)]));
    let ids = header_first(&headers, "message-id").map(extract_message_ids).unwrap_or_default();
    let message_id_token = ids.first().cloned()
        .unwrap_or_else(|| format!("<sha256-{raw_hash}@live.invalid>"));
    let references = header_first(&headers, "references").map(extract_message_ids).unwrap_or_default();
    let in_reply_to = header_first(&headers, "in-reply-to").map(extract_message_ids).unwrap_or_default();
    let root = references.first().or_else(|| in_reply_to.first())
        .map(String::as_str).unwrap_or(&message_id_token);
    let timestamp = header_first(&headers, "date").map(live_timestamp).unwrap_or(0);
    let mut subject = rfc2047_decode(header_first(&headers, "subject").unwrap_or(""));
    subject = subject.chars().filter(|c| !c.is_control() || *c == ' ').take(512).collect();
    subject = subject.trim().to_owned();
    if subject.is_empty() { subject = "(no subject)".into(); }
    while subject.len() > 1024 { subject.pop(); }
    let mut text = String::new();
    text.push_str("From: "); text.push_str(&single_header(&headers, "from")); text.push('\n');
    text.push_str("To: "); text.push_str(&single_header(&headers, "to")); text.push('\n');
    text.push_str("Subject: "); text.push_str(&subject); text.push('\n');
    text.push_str("Date: "); text.push_str(&single_header(&headers, "date")); text.push('\n');
    text.push_str("Message-ID: "); text.push_str(&single_header(&headers, "message-id")); text.push('\n');
    text.push('\n');
    text.push_str(&excerpt);
    if text.len() > 16 * 1024 {
        while text.len() > 16 * 1024 && !text.is_char_boundary(16 * 1024) {
            text.pop();
        }
        text.truncate(16 * 1024);
    }
    Some(NormalizedMessage {
        platform: "email".into(),
        account_id: account.into(),
        conversation_id: stable(account, root),
        message_id: stable(account, &message_id_token),
        title: Some(subject),
        is_self,
        sender_id,
        sender_name,
        timestamp,
        text: Some(text),
    })
}

#[derive(Debug,Serialize)]
pub struct Preview { confirmation:String, rows:usize }

#[derive(Debug,Serialize)]
pub struct Receipt { batch_id:String, rows:usize, created:usize, unchanged:usize }

fn plan(source: &Path, archive: &EventStore, account: &str) -> Result<IngestRequest> {
    let bytes=read_stable_source(source,MAX_FILE).map_err(|_|ImportError::Source)?;
    let message=decode(&bytes,account)?;
    let consent=serde_json::to_vec(&(PRODUCER,archive.archive_id(),account,hex::encode(Sha256::digest(&bytes))))
        .map_err(|_|ImportError::Format)?;
    let request=IngestRequest{idempotency_key:hex::encode(Sha256::digest(consent)),messages:vec![message]};
    request.validate(PRODUCER).map_err(|_|ImportError::Format)?;
    Ok(request)
}

pub fn preview(source: &Path, directory: &Path, account: &str) -> Result<Preview> {
    let archive=EventStore::open(directory).map_err(|_|ImportError::Archive)?;
    Ok(Preview{confirmation:plan(source,&archive,account)?.idempotency_key,rows:1})
}

pub fn commit(source: &Path, directory: &Path, account: &str, confirmation: &str) -> Result<Receipt> {
    let archive=EventStore::open(directory).map_err(|_|ImportError::Archive)?;
    let request=plan(source,&archive,account)?;
    if request.idempotency_key!=confirmation { return Err(ImportError::Confirmation); }
    let batch_id=request.idempotency_key.clone();
    let receipt=archive.import_eml(request).map_err(|_|ImportError::Apply)?;
    Ok(Receipt{batch_id,rows:1,created:receipt.created,unchanged:receipt.unchanged})
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "Owner@example.invalid";
    const FIELDS: &str =
        "From: Sender <friend@EXAMPLE.INVALID>\r\nTo: Owner@example.invalid\r\n\
         Date: Tue, 20 Aug 2024 08:20:00 +0800\r\nMessage-ID: <One@example.invalid>\r\n\
         References: <root@example.invalid>\r\n <other@example.invalid>\r\n";
    fn input(fields:&str,mime:&str,body:&str)->Vec<u8>{
        format!("{fields}{mime}\r\n{body}").into_bytes()
    }

    #[test]
    fn mail_scope_is_case_sensitive_on_localpart_and_preserves_id_and_thread() {
        let data=input(FIELDS,"", "plain body\r\n");
        let row=decode(&data,OWNER).unwrap();
        assert_eq!(row.sender_id.as_deref(),Some("friend@example.invalid"));
        assert_eq!(row.sender_name.as_deref(),Some("Sender"));
        assert!(!row.is_self);
        assert_eq!(row.conversation_id,stable(OWNER,"<root@example.invalid>"));
        assert_eq!(row.message_id,stable(OWNER,"<One@example.invalid>"));
        assert_eq!(row.text.as_deref(),Some("plain body"));
        assert_eq!(row.timestamp,1_724_113_200);
        assert!(matches!(decode(&data,"owner@example.invalid"),Err(ImportError::Account)));
        assert!(matches!(decode(&data,"Owner@EXAMPLE.INVALID"),Err(ImportError::Account)));
        let send=input(&FIELDS.replace("friend@EXAMPLE.INVALID",OWNER).replace(
            "To: Owner@example.invalid","To: friend@example.invalid"),"","my outgoing");
        assert!(decode(&send,OWNER).unwrap().is_self);
    }

    #[test]
    fn validates_mime_encoding_and_never_falls_back_on_malformed_body() {
        let mime="MIME-Version: 1.0\r\nContent-Type: text/plain; charset=\"UTF-8\"\r\n";
        let b64=input(FIELDS,&format!("{mime}Content-Transfer-Encoding: base64\r\n"),"5L2g\r\n5aW9\r\n");
        let qp=input(FIELDS,&format!("{mime}Content-Transfer-Encoding: quoted-printable\r\n"),"=E4=BD=A0=\r\n=E5=A5=BD");
        assert_eq!(decode(&b64,OWNER).unwrap().text.as_deref(),Some("你好"));
        assert_eq!(decode(&qp,OWNER).unwrap().text,decode(&b64,OWNER).unwrap().text);
        for (m,b) in [
            ("Content-Type: multipart/mixed; boundary=unopened\r\n","text"),
            ("Content-Type: text/plain; charset=latin1\r\n","text"),
            ("Content-Disposition: attachment; filename=ignored\r\n","text"),
            ("Content-Transfer-Encoding: base64\r\n","broken!"),
            ("Content-Transfer-Encoding: quoted-printable\r\n","=AA"),
            ("Content-Type: text/plain; charset=utf-8\r\n","你好"),
        ] {
            assert!(matches!(decode(&input(FIELDS,m,b),OWNER),Err(ImportError::Format)));
        }
    }

    #[test]
    fn strict_ambiguity_and_header_and_body_budgets() {
        let duplicate=input(FIELDS,"From: other@example.invalid\r\n","body");
        assert!(matches!(decode(&duplicate,OWNER),Err(ImportError::Format)));
        assert!(matches!(decode(&input(&FIELDS.replace("+0800","-0000"),"","body"), OWNER),Err(ImportError::Date)));
        assert!(matches!(decode(&input(&FIELDS.replace("<One@example.invalid>","x-unknown"),"","body"), OWNER),Err(ImportError::Identity)));
        assert!(matches!(decode(&input(FIELDS,"Subject: x\r\n",&"a".repeat(MAX_BODY+1)), OWNER),Err(ImportError::Format)));
        assert!(matches!(decode(&input(FIELDS,&format!("Subject: {}\r\n","x".repeat(1000)),"body"), OWNER),Err(ImportError::Format)));
    }

    #[test]
    fn live_decode_handles_multipart_html_encoded_headers_and_truncation() {
        let message = concat!(
            "From: =?UTF-8?B?5byg5LiJ?= <friend@example.invalid>\r\n",
            "To: Owner <Owner@example.invalid>, other@example.invalid\r\n",
            "Date: Mon, 16 Dec 2024 12:00:00 +0800\r\n",
            "Message-ID: <live-one@example.invalid>\r\n",
            "Subject: =?UTF-8?Q?hello_=E4=B8=96=E7=95=8C?=\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/alternative; boundary=\"b1\"\r\n\r\n",
            "--b1\r\nContent-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n",
            "<p>Hello&nbsp;<b>HTML</b></p>\r\n",
            "--b1\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n",
            "cGxhaW4gdGV4dA==\r\n--b1--\r\n"
        ).as_bytes();
        let decoded = decode_live(message, "owner@example.invalid").unwrap();
        assert_eq!(decoded.text.as_deref(), Some("plain text"));
        assert_eq!(decoded.timestamp, 1_734_321_600);
        assert_eq!(decoded.title.as_deref(), Some("hello 世界"));
        assert!(!decoded.is_self);
        assert_eq!(decoded.sender_id.as_deref(), Some("friend@example.invalid"));

        let html_only = concat!(
            "From: friend@example.invalid\r\nTo: owner@example.invalid\r\n",
            "Content-Type: text/html; charset=utf-8\r\n\r\n<div>A &amp; B</div>"
        ).as_bytes();
        assert_eq!(decode_live(html_only, "owner@example.invalid").unwrap().text.as_deref(), Some("A & B"));

        let missing_close = concat!(
            "From: friend@example.invalid\r\nTo: owner@example.invalid\r\n",
            "Content-Type: multipart/mixed; boundary=b2\r\n\r\n--b2\r\nContent-Type: text/plain\r\n\r\nbody"
        ).as_bytes();
        assert_eq!(decode_live(missing_close, "owner@example.invalid").unwrap().text.as_deref(), Some("body"));
        let too_large = format!(
            "From: friend@example.invalid\r\nTo: owner@example.invalid\r\n\r\n{}",
            "x".repeat(MAX_LIVE_BODY + 1)
        );
        assert!(matches!(decode_live(too_large.as_bytes(), "owner@example.invalid"), Err(ImportError::Truncated)));

        let mut folded = String::from(
            "From: friend@example.invalid\r\nTo: owner@example.invalid\r\n\
             Message-ID: <folded@example.invalid>\r\nList-Unsubscribe: <https://example.invalid/u>\r\n",
        );
        for _ in 0..100 {
            folded.push_str(" ");
            folded.push_str(&"a".repeat(60));
            folded.push_str("\r\n");
        }
        folded.push_str("Content-Type: text/plain; charset=utf-8\r\n\r\nbody");
        assert_eq!(decode_live(folded.as_bytes(), "owner@example.invalid").unwrap().text.as_deref(), Some("body"));
    }
}
