//! MIME handling.
//!
//! PHP never sniffs: a raster response's `Content-Type` is the `mimeType` of
//! the `src` op, rewritten by `colorKey`/`colorFilter` (→ `image/png`) and
//! `encode` (→ its `mimeType`); map assets use fixed types per route. We follow
//! exactly that, and additionally offer magic-byte sniffing so the corpus
//! verifier and tests can prove the declared type matches the stored bytes.

/// `Utils::SUPPORTED_IMAGE_MIME_TYPES`
pub const SUPPORTED_IMAGE_MIME_TYPES: &[&str] = &[
    "image/bmp",
    "image/x-bmp",
    "image/gif",
    "image/jpeg",
    "image/png",
    "image/webp",
];

pub fn is_supported_image(mime: &str) -> bool {
    SUPPORTED_IMAGE_MIME_TYPES.contains(&mime)
}

/// Port of `Utils::isDecodableImage()`: true if `bytes` has a recognized image
/// header, and for PNGs (which `tile-proxy-rs` decodes directly) the PNG stream
/// actually decodes cleanly. Rejects empty bodies, HTML error/maintenance pages,
/// and truncated/corrupt PNGs before they can poison the disk cache.
pub fn is_decodable_image(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if crate::raster::png::is_png(bytes) {
        return crate::raster::gd::GdImage::from_png(bytes).is_ok();
    }
    if bytes.len() >= 4 && bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return true;
    }
    if bytes.len() >= 16 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return true;
    }
    if bytes.len() >= 14 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return true;
    }
    if bytes.len() >= 14 && bytes.starts_with(b"BM") {
        return true;
    }
    false
}

/// Best-effort content sniffing (used for verification only, never for responses).
pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.starts_with(b"BM") {
        return Some("image/bmp");
    }
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return Some("application/gzip");
    }
    if bytes.starts_with(b"wOF2") {
        return Some("font/woff2");
    }
    let first = bytes.iter().find(|b| !b.is_ascii_whitespace());
    if matches!(first, Some(b'{') | Some(b'[')) {
        return Some("application/json");
    }
    if looks_like_protobuf(bytes) {
        return Some("application/x-protobuf");
    }
    None
}

/// Cheap structural check for a Mapbox Vector Tile: a sequence of
/// length-delimited field-3 (`layers`) messages.
pub fn looks_like_protobuf(bytes: &[u8]) -> bool {
    let mut i = 0;
    if bytes.is_empty() {
        return false;
    }
    while i < bytes.len() {
        if bytes[i] != 0x1a {
            return false;
        }
        i += 1;
        let mut len: u64 = 0;
        let mut shift = 0;
        loop {
            if i >= bytes.len() || shift > 63 {
                return false;
            }
            let b = bytes[i];
            i += 1;
            len |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        i = match i.checked_add(len as usize) {
            Some(n) if n <= bytes.len() => n,
            _ => return false,
        };
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_common_tile_formats() {
        assert_eq!(
            sniff(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0]),
            Some("image/png")
        );
        assert_eq!(sniff(b"RIFF\x10\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        assert_eq!(
            sniff(&[0x1a, 0x02, 0x78, 0x02]),
            Some("application/x-protobuf")
        );
        assert_eq!(sniff(b"  {\"version\": 8}"), Some("application/json"));
        assert_eq!(sniff(b"tile not found"), None);
        assert!(is_supported_image("image/webp") && !is_supported_image("image/tiff"));
    }

    #[test]
    fn decodable_image_validation_rejects_corrupt_and_non_image_bodies() {
        let valid_png = crate::raster::gd::GdImage::new_filled(1, 1, 0).to_png();
        assert!(is_decodable_image(&valid_png));
        assert!(!is_decodable_image(&[]));
        assert!(!is_decodable_image(b"<html>Wartungsarbeiten</html>"));
        assert!(!is_decodable_image(b"\x89PNG\r\n\x1a\ncorrupt"));
        assert!(is_decodable_image(&[0xff, 0xd8, 0xff, 0xe0]));
        assert!(is_decodable_image(b"RIFF\x10\0\0\0WEBPVP8 "));
    }
}
