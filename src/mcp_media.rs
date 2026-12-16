//! Local image content for unscoped MCP message tools.
//!
//! Message rows only carry a source locator. External MCP clients cannot read a
//! local path, so image rows are decoded and returned as standard MCP image
//! content blocks. Oversized images are downscaled/re-encoded first; the link
//! fallback is added by the HTTP bridge.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde_json::{Value, json};
use std::{
    io::Cursor,
    path::{Path, PathBuf},
};

const MAX_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_INLINE_IMAGE_BYTES: usize = 240 * 1024;
const MAX_INLINE_TOTAL_BYTES: usize = 720 * 1024;
const MAX_INLINE_IMAGES: usize = 3;

pub(crate) struct InlineImage {
    pub(crate) label: String,
    pub(crate) mime_type: &'static str,
    pub(crate) data: String,
}

enum Source {
    Local(PathBuf),
    Remote,
    Unresolved,
}

/// Attach public image blocks for image messages in a page. Byte data is kept
/// out of the JSON value so the text/structured payload stays bounded.
pub(crate) fn attach_images(value: &mut Value) -> Vec<InlineImage> {
    let Some(items) = value.get_mut("items").and_then(Value::as_array_mut) else {
        return Vec::new();
    };
    let mut images = Vec::new();
    let mut budget = MAX_INLINE_TOTAL_BYTES;
    for item in items.iter_mut() {
        let Some((kind, id, file_name)) = image_identity(item) else {
            continue;
        };
        let mut info = json!({"kind":kind});
        match image_source(item) {
            Source::Local(path) => {
                let original_size = std::fs::metadata(&path)
                    .ok()
                    .filter(|meta| meta.is_file())
                    .map(|meta| meta.len());
                info["available"] = json!(true);
                if let Some(size) = original_size {
                    info["size"] = json!(size);
                }
                let remaining = budget.min(MAX_INLINE_IMAGE_BYTES);
                match read_inline_image(&path, remaining) {
                    Ok(Some((mime, bytes, compressed))) if images.len() < MAX_INLINE_IMAGES => {
                        budget = budget.saturating_sub(bytes.len());
                        info["mime_type"] = json!(mime);
                        info["inline"] = json!(true);
                        info["compressed"] = json!(compressed);
                        images.push(InlineImage {
                            label: image_label(&id, file_name.as_deref()),
                            mime_type: mime,
                            data: STANDARD.encode(bytes),
                        });
                    }
                    Ok(Some((mime, bytes, compressed))) => {
                        info["mime_type"] = json!(mime);
                        info["inline"] = json!(false);
                        info["compressed"] = json!(compressed);
                        info["reason"] = json!("inline_limit");
                        budget = budget.saturating_sub(bytes.len().min(budget));
                    }
                    Ok(None) => {
                        info["inline"] = json!(false);
                        info["reason"] = json!("too_large");
                    }
                    Err(reason) => {
                        info["inline"] = json!(false);
                        info["reason"] = json!(reason);
                    }
                }
            }
            Source::Remote => {
                info["available"] = json!(false);
                info["inline"] = json!(false);
                info["reason"] = json!("remote_url");
            }
            Source::Unresolved => {
                info["available"] = json!(false);
                info["inline"] = json!(false);
                info["reason"] = json!("unresolved_locator");
            }
        }
        set_media(item, info);
    }
    images
}

fn image_identity(item: &Value) -> Option<(String, String, Option<String>)> {
    let kind = item.get("type").and_then(Value::as_str)?;
    if !matches!(kind, "image" | "sticker" | "emoji") {
        return None;
    }
    let id = item.get("id").and_then(Value::as_str)?.to_owned();
    let file_name = item
        .get("file_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some((kind.to_owned(), id, file_name))
}

fn image_source(item: &Value) -> Source {
    let mut remote = false;
    let mut saw_locator = false;
    let mut candidates = Vec::new();
    if let Some(value) = item.get("media_url").and_then(Value::as_str) {
        candidates.push(value);
    }
    if let Some(extra) = item.get("extra").and_then(Value::as_object) {
        for key in ["local_path", "path"] {
            if let Some(value) = extra.get(key).and_then(Value::as_str) {
                candidates.push(value);
            }
        }
    }
    for candidate in candidates {
        let candidate = candidate.trim();
        if candidate.is_empty() {
            continue;
        }
        saw_locator = true;
        if candidate.starts_with("file:") {
            if let Ok(url) = url::Url::parse(candidate) {
                if let Ok(path) = url.to_file_path() {
                    if usable_local_path(&path) {
                        return Source::Local(path);
                    }
                }
            }
            continue;
        }
        if candidate.contains("://") || candidate.starts_with("data:") {
            if candidate.starts_with("http://") || candidate.starts_with("https://") {
                remote = true;
            }
            continue;
        }
        let path = PathBuf::from(candidate);
        if usable_local_path(&path) {
            return Source::Local(path);
        }
    }
    if remote {
        Source::Remote
    } else if saw_locator {
        Source::Unresolved
    } else {
        Source::Unresolved
    }
}

fn usable_local_path(path: &Path) -> bool {
    path.is_absolute()
        && std::fs::symlink_metadata(path)
            .is_ok_and(|meta| meta.file_type().is_file())
}

fn image_label(id: &str, file_name: Option<&str>) -> String {
    let mut label = format!("Image for message {id}");
    if let Some(name) = file_name.filter(|name| !name.trim().is_empty()) {
        let name: String = name.chars().take(160).collect();
        label.push_str(&format!(" ({name})"));
    }
    label
}

fn set_media(item: &mut Value, info: Value) {
    if let Some(object) = item.as_object_mut() {
        object.insert("media".to_owned(), info);
    }
}

fn read_inline_image(
    path: &Path,
    limit: usize,
) -> Result<Option<(&'static str, Vec<u8>, bool)>, &'static str> {
    let meta = std::fs::metadata(path).map_err(|_| "unreadable")?;
    if !meta.is_file() {
        return Err("unreadable");
    }
    if meta.len() > MAX_SOURCE_BYTES {
        return Ok(None);
    }
    let mut bytes = std::fs::read(path).map_err(|_| "unreadable")?;
    if sniff(&bytes).is_none() && bytes.starts_with(b"\x07\x08V2\x08\x07") {
        let key = crate::media::WeChatImageKey::from_env().map_err(|error| error)?;
        let Some(key) = key else {
            return Err("wechat_image_key_missing");
        };
        bytes = crate::media::decode_wechat_v2(&bytes, &key).map_err(|error| error.code())?;
    }
    let Some((mime, format)) = sniff(&bytes) else {
        return Err("unsupported_format");
    };
    if bytes.len() <= limit && bytes.len() <= MAX_INLINE_IMAGE_BYTES {
        return Ok(Some((mime, bytes, false)));
    }
    let Some(compressed) = compress(&bytes, format, limit)? else {
        return Ok(None);
    };
    Ok(Some(("image/jpeg", compressed, true)))
}

fn sniff(bytes: &[u8]) -> Option<(&'static str, ImageFormat)> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some(("image/png", ImageFormat::Png))
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(("image/jpeg", ImageFormat::Jpeg))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(("image/gif", ImageFormat::Gif))
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(("image/webp", ImageFormat::WebP))
    } else if bytes.starts_with(b"BM") {
        Some(("image/bmp", ImageFormat::Bmp))
    } else {
        None
    }
}

fn compress(
    bytes: &[u8],
    format: ImageFormat,
    limit: usize,
) -> Result<Option<Vec<u8>>, &'static str> {
    let mut reader = ImageReader::new(Cursor::new(bytes));
    reader.set_format(format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(20_000);
    limits.max_image_height = Some(20_000);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(|_| "decode_failed")?;
    let mut best: Option<Vec<u8>> = None;
    for side in [1600, 1200, 900, 700, 512, 384, 256] {
        let scaled = if image.width() > side || image.height() > side {
            image.resize(side, side, FilterType::Triangle)
        } else {
            image.clone()
        };
        let rgb = scaled.to_rgb8();
        let mut out = Vec::new();
        if JpegEncoder::new_with_quality(&mut out, 82)
            .encode_image(&rgb)
            .is_err()
        {
            continue;
        }
        let fits = out.len() <= limit && out.len() <= MAX_INLINE_IMAGE_BYTES;
        if best.as_ref().is_none_or(|old| out.len() < old.len()) {
            best = Some(out.clone());
        }
        if fits {
            return Ok(Some(out));
        }
    }
    Ok(best.filter(|bytes| bytes.len() <= limit))
}

#[cfg(test)]
mod tests {
    use super::sniff;

    #[test]
    fn sniffs_supported_image_headers_and_rejects_other_bytes() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\nrest").unwrap().0, "image/png");
        assert_eq!(sniff(b"\xff\xd8\xff\xe0").unwrap().0, "image/jpeg");
        assert_eq!(sniff(b"GIF89a").unwrap().0, "image/gif");
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBP").unwrap().0, "image/webp");
        assert_eq!(sniff(b"BM\0\0").unwrap().0, "image/bmp");
        assert!(sniff(b"not an image").is_none());
    }
}
