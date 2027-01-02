//! `HttpResponse.php` + `HttpResponse::send()/sendRequest()` as a pure function
//! from handler outcome to status/headers/body, so headers can be unit-tested
//! without sockets and the server stays a thin adapter.

use crate::error::ProxyError;
use crate::php;

/// PHP's implicit `default_mimetype` for error responses.
pub const PHP_DEFAULT_CONTENT_TYPE: &str = "text/html; charset=UTF-8";
pub const NOT_FOUND_BODY: &[u8] = b"tile not found";

#[derive(Debug, Clone, PartialEq)]
pub struct TileResponse {
    pub body: Option<Vec<u8>>,
    pub mime_type: Option<String>,
    pub cache_browser_ttl: Option<i64>,
    pub cache_mtime: Option<i64>,
    pub not_modified: bool,
    /// Opt-in validator (`--etag`); PHP never emits an ETag.
    pub etag: Option<String>,
}

impl TileResponse {
    pub fn not_found() -> Self {
        TileResponse {
            body: None,
            mime_type: None,
            cache_browser_ttl: None,
            cache_mtime: None,
            not_modified: false,
            etag: None,
        }
    }
    pub fn is_not_found(&self) -> bool {
        self.mime_type.is_none()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WireResponse {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl WireResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RenderOptions {
    /// Emit a weak ETag and honour `If-None-Match` (Rust extension).
    pub etag: bool,
}

/// Weak validator from mtime + length: cheap, stable across processes and
/// identical for every replica that shares the cache directory.
pub fn weak_etag(mtime: i64, len: usize) -> String {
    format!("W/\"{mtime:x}-{len:x}\"")
}

/// RFC 9110 §13.1.2 weak comparison against an `If-None-Match` list.
pub fn if_none_match_matches(header: &str, etag: &str) -> bool {
    let strip = |t: &str| t.trim().trim_start_matches("W/").to_string();
    let ours = strip(etag);
    header.split(',').any(|t| {
        let t = t.trim();
        t == "*" || strip(t) == ours
    })
}

/// `Base::buildTileResponse()`: `If-Modified-Since` → `304` when `mtime <= strtotime(IMS)`.
pub fn not_modified_since(mtime: Option<i64>, if_modified_since: Option<&str>) -> bool {
    match (mtime, if_modified_since) {
        (Some(m), Some(ims)) if !ims.is_empty() => match php::strtotime(ims) {
            Some(t) => m <= t,
            // `$mTime <= false` is false for any non-zero mtime in PHP 8.
            None => m == 0,
        },
        _ => false,
    }
}

/// `HttpResponse::sendRequest()` + `send()`.
pub fn render(
    outcome: Result<TileResponse, ProxyError>,
    now: i64,
    if_none_match: Option<&str>,
    opts: RenderOptions,
) -> WireResponse {
    let resp = match outcome {
        Ok(r) => r,
        Err(ProxyError::NotFound) => TileResponse::not_found(),
        Err(ProxyError::TooManyRequests { retry_after }) => {
            return WireResponse {
                status: 429,
                headers: vec![
                    ("Content-Type", PHP_DEFAULT_CONTENT_TYPE.into()),
                    ("Retry-After", retry_after.to_string()),
                    ("Cache-Control", "no-store".into()),
                ],
                body: Vec::new(),
            };
        }
        Err(e) => {
            let body = match &e {
                ProxyError::User(m) | ProxyError::NotImplemented(m) => m.as_bytes().to_vec(),
                _ => Vec::new(),
            };
            return WireResponse {
                status: e.status(),
                headers: vec![("Content-Type", PHP_DEFAULT_CONTENT_TYPE.into())],
                body,
            };
        }
    };
    if resp.is_not_found() {
        return WireResponse {
            status: 404,
            headers: vec![("Content-Type", PHP_DEFAULT_CONTENT_TYPE.into())],
            body: NOT_FOUND_BODY.to_vec(),
        };
    }
    let mut headers: Vec<(&'static str, String)> = Vec::with_capacity(6);
    headers.push(("Content-Type", resp.mime_type.clone().unwrap_or_default()));
    if let Some(ttl) = resp.cache_browser_ttl {
        headers.push(("Expires", php::gmdate_http(now + ttl)));
        headers.push(("Cache-Control", format!("public, max-age={ttl}")));
    }
    if let Some(m) = resp.cache_mtime {
        headers.push(("Last-Modified", php::gmdate_http(m)));
    }
    let mut not_modified = resp.not_modified;
    if opts.etag {
        if let Some(tag) = &resp.etag {
            headers.push(("ETag", tag.clone()));
            if let Some(inm) = if_none_match {
                // If-None-Match takes precedence over If-Modified-Since (RFC 9110 §13.2.2).
                not_modified = if_none_match_matches(inm, tag);
            }
        }
    }
    if not_modified {
        return WireResponse {
            status: 304,
            headers,
            body: Vec::new(),
        };
    }
    let body = resp.body.unwrap_or_default();
    headers.push(("Content-Length", body.len().to_string()));
    WireResponse {
        status: 200,
        headers,
        body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(ttl: Option<i64>, mtime: Option<i64>, nm: bool) -> TileResponse {
        TileResponse {
            body: Some(b"tile bytes".to_vec()),
            mime_type: Some("image/png".into()),
            cache_browser_ttl: ttl,
            cache_mtime: mtime,
            not_modified: nm,
            etag: mtime.map(|m| weak_etag(m, 10)),
        }
    }

    #[test]
    fn access_and_budget_errors_render_as_404_and_429() {
        let w = render(Err(ProxyError::NotFound), 0, None, RenderOptions::default());
        assert_eq!(w.status, 404);
        assert_eq!(w.body, NOT_FOUND_BODY);
        let w = render(
            Err(ProxyError::TooManyRequests { retry_after: 7 }),
            0,
            None,
            RenderOptions::default(),
        );
        assert_eq!(w.status, 429);
        assert_eq!(w.header("retry-after"), Some("7"));
        assert_eq!(w.header("cache-control"), Some("no-store"));
        assert!(w.body.is_empty());
    }

    #[test]
    fn php_header_order_and_values() {
        let w = render(
            Ok(ok(Some(3600), Some(1793577600), false)),
            1793577600,
            None,
            RenderOptions::default(),
        );
        assert_eq!(w.status, 200);
        let names: Vec<_> = w.headers.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            [
                "Content-Type",
                "Expires",
                "Cache-Control",
                "Last-Modified",
                "Content-Length"
            ]
        );
        assert_eq!(w.header("expires"), Some("Mon, 02 Nov 2026 01:00:00 GMT"));
        assert_eq!(w.header("cache-control"), Some("public, max-age=3600"));
        assert_eq!(
            w.header("last-modified"),
            Some("Mon, 02 Nov 2026 00:00:00 GMT")
        );
        assert_eq!(w.header("content-length"), Some("10"));
        assert_eq!(w.header("etag"), None, "PHP parity mode never sends ETag");
        assert_eq!(w.body, b"tile bytes");
    }

    #[test]
    fn not_modified_keeps_cache_headers_and_drops_body() {
        let w = render(
            Ok(ok(Some(60), Some(100), true)),
            200,
            None,
            RenderOptions::default(),
        );
        assert_eq!(w.status, 304);
        assert!(w.body.is_empty());
        assert_eq!(w.header("content-length"), None);
        assert_eq!(w.header("content-type"), Some("image/png"));
        assert!(w.header("last-modified").is_some() && w.header("expires").is_some());
    }

    #[test]
    fn no_ttl_means_no_expires_or_cache_control() {
        let w = render(Ok(ok(None, None, false)), 0, None, RenderOptions::default());
        assert_eq!(w.headers.len(), 2);
    }

    #[test]
    fn errors_and_not_found() {
        let nf = render(
            Ok(TileResponse::not_found()),
            0,
            None,
            RenderOptions::default(),
        );
        assert_eq!(
            (nf.status, nf.body.as_slice()),
            (404, &b"tile not found"[..])
        );
        assert_eq!(nf.header("content-type"), Some(PHP_DEFAULT_CONTENT_TYPE));
        let bad = render(
            Err(ProxyError::user("Prefix \"x\" not allowed")),
            0,
            None,
            RenderOptions::default(),
        );
        assert_eq!(
            (bad.status, bad.body.as_slice()),
            (400, &b"Prefix \"x\" not allowed"[..])
        );
        let ise = render(
            Err(ProxyError::runtime("Can not lock")),
            0,
            None,
            RenderOptions::default(),
        );
        assert_eq!((ise.status, ise.body.len()), (500, 0));
    }

    #[test]
    fn if_modified_since_semantics() {
        assert!(not_modified_since(
            Some(1793577600),
            Some("Mon, 02 Nov 2026 00:00:00 GMT")
        ));
        assert!(not_modified_since(
            Some(1793577599),
            Some("Mon, 02 Nov 2026 00:00:00 GMT")
        ));
        assert!(!not_modified_since(
            Some(1793577601),
            Some("Mon, 02 Nov 2026 00:00:00 GMT")
        ));
        assert!(!not_modified_since(Some(5), Some("garbage")));
        assert!(!not_modified_since(
            None,
            Some("Mon, 02 Nov 2026 00:00:00 GMT")
        ));
        assert!(!not_modified_since(Some(5), Some("")));
    }

    #[test]
    fn etag_extension() {
        let opts = RenderOptions { etag: true };
        let tag = weak_etag(100, 10);
        let w = render(Ok(ok(Some(60), Some(100), false)), 0, Some(&tag), opts);
        assert_eq!(w.status, 304);
        assert_eq!(w.header("etag"), Some(tag.as_str()));
        // If-None-Match wins over a matching If-Modified-Since
        let w = render(
            Ok(ok(Some(60), Some(100), true)),
            0,
            Some("\"other\""),
            opts,
        );
        assert_eq!(w.status, 200);
        assert!(if_none_match_matches("\"a\", W/\"64-a\"", &tag));
        assert!(if_none_match_matches("*", &tag));
    }
}
