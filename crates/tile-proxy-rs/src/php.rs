//! Tiny PHP-semantics helpers so the port can mirror the reference code
//! (`(int)`, `(bool)`, `empty()`, `rawurlencode`, `$_GET` parsing, `json_encode`,
//! `gmdate`, `parse_url`, `strtotime` for HTTP dates).

use serde_json::Value;
use std::time::{Duration, UNIX_EPOCH};

/// PHP `(int)$value` for JSON-decoded values.
pub fn to_int(v: &Value) -> i64 {
    match v {
        Value::Null => 0,
        Value::Bool(b) => *b as i64,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f.trunc().clamp(i64::MIN as f64, i64::MAX as f64) as i64
                } else {
                    0
                }
            } else {
                0
            }
        }
        Value::String(s) => str_to_int(s),
        Value::Array(a) => !a.is_empty() as i64,
        Value::Object(o) => !o.is_empty() as i64,
    }
}

/// PHP numeric-prefix string to int conversion (`(int)"12abc"` === 12).
pub fn str_to_int(s: &str) -> i64 {
    let t = s.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let bytes = t.as_bytes();
    let mut end = 0;
    if end < bytes.len() && (bytes[end] == b'+' || bytes[end] == b'-') {
        end += 1;
    }
    let digits_start = end;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == digits_start {
        return 0;
    }
    // Floats in strings ("1.9") are truncated by PHP as well.
    if end < bytes.len() && (bytes[end] == b'.' || bytes[end] == b'e' || bytes[end] == b'E') {
        if let Ok(f) = t[..scan_float_end(t)].parse::<f64>() {
            return f.trunc().clamp(i64::MIN as f64, i64::MAX as f64) as i64;
        }
    }
    t[..end]
        .parse::<i64>()
        .unwrap_or(if bytes[0] == b'-' { i64::MIN } else { i64::MAX })
}

fn scan_float_end(t: &str) -> usize {
    let b = t.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let ds = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > ds {
            i = j;
        }
    }
    i
}

/// PHP `(float)$value`.
pub fn to_float(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => *b as i64 as f64,
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => {
            let t = s.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
            t[..scan_float_end(t)].parse::<f64>().unwrap_or(0.0)
        }
        Value::Array(a) => !a.is_empty() as i64 as f64,
        Value::Object(o) => !o.is_empty() as i64 as f64,
    }
}

/// PHP `(bool)$value`.
pub fn to_bool(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !(s.is_empty() || s == "0"),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// PHP `empty($value)` for a possibly-missing value.
pub fn is_empty(v: Option<&Value>) -> bool {
    match v {
        None => true,
        Some(v) => !to_bool(v),
    }
}

/// PHP `(string)$scalar` for the values that can show up in paths/URLs.
pub fn to_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(true) => "1".into(),
        Value::Bool(false) => String::new(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    format!("{}", f as i64)
                } else {
                    format!("{f}")
                }
            } else {
                n.to_string()
            }
        }
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => "Array".into(),
    }
}

/// `array_values()` for a JSON list or object.
pub fn array_values(v: &Value) -> Option<Vec<&Value>> {
    match v {
        Value::Array(a) => Some(a.iter().collect()),
        Value::Object(o) => Some(o.values().collect()),
        _ => None,
    }
}

pub fn is_php_array(v: &Value) -> bool {
    matches!(v, Value::Array(_) | Value::Object(_))
}

/// PHP `rawurlencode` (RFC 3986 unreserved characters stay literal).
pub fn rawurlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(char::from(b"0123456789ABCDEF"[(b >> 4) as usize]));
            out.push(char::from(b"0123456789ABCDEF"[(b & 15) as usize]));
        }
    }
    out
}

fn hexval(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str, plus_as_space: bool) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hexval(b[i + 1]), hexval(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        if plus_as_space && b[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(b[i]);
        }
        i += 1;
    }
    out
}

/// PHP `rawurldecode` (no `+` handling). Invalid UTF-8 is replaced lossily.
pub fn rawurldecode(s: &str) -> String {
    String::from_utf8_lossy(&percent_decode(s, false)).into_owned()
}

/// PHP `urldecode` (`+` becomes a space), as used for `$_GET`.
pub fn urldecode(s: &str) -> String {
    String::from_utf8_lossy(&percent_decode(s, true)).into_owned()
}

/// `$_GET`-style query parsing: last occurrence wins; `.`/space in keys become `_`;
/// array-style keys (`x[]`) are kept verbatim and therefore never match scalar lookups.
pub fn parse_query(qs: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for part in qs.split('&') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.find('=') {
            Some(i) => (&part[..i], &part[i + 1..]),
            None => (part, ""),
        };
        let mut key = urldecode(k);
        if key.is_empty() {
            continue;
        }
        if !key.contains('[') {
            key = key.replace(['.', ' '], "_");
        }
        let val = urldecode(v);
        if let Some(slot) = out.iter_mut().find(|(ek, _)| *ek == key) {
            slot.1 = val;
        } else {
            out.push((key, val));
        }
    }
    out
}

pub fn query_get<'a>(q: &'a [(String, String)], key: &str) -> Option<&'a str> {
    q.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// Strict base64url decoding as used by `MapboxStyleProxy::base64UrlDecode`
/// (`strtr` back to the standard alphabet, padding optional).
pub fn base64url_decode(s: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(s.len());
    for &c in s.as_bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        vals.push(v as u32);
    }
    if vals.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        let mut acc = 0u32;
        for (i, v) in chunk.iter().enumerate() {
            acc |= v << (18 - 6 * i);
        }
        out.push((acc >> 16) as u8);
        if chunk.len() > 2 {
            out.push((acc >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

pub fn base64url_encode(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(A[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(A[n as usize & 63] as char);
        }
    }
    out
}

/// `gmdate('D, d M Y H:i:s', $ts) . ' GMT'`.
pub fn gmdate_http(ts: i64) -> String {
    let st = if ts >= 0 {
        UNIX_EPOCH + Duration::from_secs(ts as u64)
    } else {
        UNIX_EPOCH - Duration::from_secs(ts.unsigned_abs())
    };
    httpdate::fmt_http_date(st)
}

/// The subset of PHP `strtotime()` that real `If-Modified-Since` headers use:
/// RFC 9110 dates (IMF-fixdate, RFC 850, asctime), ISO 8601 UTC and `@<unix>`.
pub fn strtotime(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('@') {
        return rest.parse::<i64>().ok();
    }
    if let Ok(t) = httpdate::parse_http_date(s) {
        return Some(
            t.duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        );
    }
    parse_iso8601_utc(s)
}

fn parse_iso8601_utc(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> { s.get(r)?.parse::<i64>().ok() };
    if b[4] != b'-'
        || b[7] != b'-'
        || !(b[10] == b'T' || b[10] == b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let (y, mo, d, h, mi, se) = (
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        num(17..19)?,
    );
    let tail = &s[19..];
    if !(tail.is_empty() || tail == "Z" || tail == "+00:00" || tail == " GMT" || tail == " UTC") {
        return None;
    }
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se)
}

/// Howard Hinnant's days-from-civil.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Result of PHP `parse_url()` for the URL shapes tile-proxy handles.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ParsedUrl {
    pub scheme: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub path: Option<String>,
    pub query: Option<String>,
}

pub fn parse_url(url: &str) -> ParsedUrl {
    let mut p = ParsedUrl::default();
    let mut rest = url;
    if let Some(i) = rest.find('#') {
        rest = &rest[..i];
    }
    // scheme
    if let Some(i) = rest.find(':') {
        let cand = &rest[..i];
        let valid = !cand.is_empty()
            && cand.as_bytes()[0].is_ascii_alphabetic()
            && cand
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'-' || c == b'.');
        if valid {
            p.scheme = Some(cand.to_string());
            rest = &rest[i + 1..];
        }
    }
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?']).unwrap_or(after.len());
        let authority = &after[..end];
        let hostport = authority
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(authority);
        if let Some((h, port)) = hostport.rsplit_once(':') {
            if !h.is_empty() || !port.is_empty() {
                p.host = if h.is_empty() {
                    None
                } else {
                    Some(h.to_string())
                };
                p.port = port.parse().ok();
            }
        } else if !hostport.is_empty() {
            p.host = Some(hostport.to_string());
        }
        rest = &after[end..];
    }
    let (path, query) = match rest.find('?') {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    if !path.is_empty() {
        p.path = Some(path.to_string());
    }
    p.query = query.map(|q| q.to_string());
    p
}

/// PHP `json_encode()` (default flags: escaped slashes and `\uXXXX` for non-ASCII).
pub fn json_encode(v: &Value) -> String {
    let mut out = String::new();
    encode_into(v, &mut out, true, true);
    out
}

/// PHP `json_encode($v, JSON_UNESCAPED_SLASHES)` used by `MapboxStyleProxy` for
/// styles and TileJSON. Preserves empty objects as `{}` (valid Mapbox spec) unless
/// `empty_obj_as_array` is set, does not escape `/`, and escapes non-ASCII as `\uXXXX`
/// just like PHP's `json_encode` without `JSON_UNESCAPED_UNICODE`.
pub fn json_encode_unescaped_slashes(v: &Value) -> String {
    let mut out = String::new();
    encode_into(v, &mut out, false, false);
    out
}

fn encode_into(v: &Value, out: &mut String, escape_slashes: bool, empty_obj_as_array: bool) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(f) = n.as_f64().filter(|_| n.is_f64()) {
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    if empty_obj_as_array {
                        out.push_str(&format!("{f:.1}"));
                    } else {
                        out.push_str(&format!("{}", f as i64));
                    }
                } else {
                    out.push_str(&format!("{f}"));
                }
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => encode_str(s, out, escape_slashes),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                encode_into(x, out, escape_slashes, empty_obj_as_array);
            }
            out.push(']');
        }
        Value::Object(o) => {
            if o.is_empty() && empty_obj_as_array {
                // PHP arrays have no empty-object form: json_encode([]) === "[]".
                out.push_str("[]");
                return;
            }
            out.push('{');
            for (i, (k, x)) in o.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                encode_str(k, out, escape_slashes);
                out.push(':');
                encode_into(x, out, escape_slashes, empty_obj_as_array);
            }
            out.push('}');
        }
    }
}

fn encode_str(s: &str, out: &mut String, escape_slashes: bool) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '/' if escape_slashes => out.push_str("\\/"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn casts_follow_php() {
        assert_eq!(to_int(&json!("12abc")), 12);
        assert_eq!(to_int(&json!("1.9")), 1);
        assert_eq!(to_int(&json!(8.7)), 8);
        assert_eq!(to_int(&json!(true)), 1);
        assert_eq!(to_int(&json!(null)), 0);
        assert!(!to_bool(&json!("0")));
        assert!(!to_bool(&json!("")));
        assert!(to_bool(&json!("false")));
        assert!(!to_bool(&json!([])));
        assert_eq!(to_float(&json!("2.85")), 2.85);
        assert!(is_empty(None));
        assert!(is_empty(Some(&json!("0"))));
    }

    #[test]
    fn url_helpers() {
        assert_eq!(rawurlencode("city default/ä"), "city%20default%2F%C3%A4");
        assert_eq!(rawurldecode("a%2Fb+c"), "a/b+c");
        assert_eq!(urldecode("a%2Fb+c"), "a/b c");
        let q = parse_query("z=1&x=2&y=3&x=9&style=ink&a.b=1&flag");
        assert_eq!(query_get(&q, "x"), Some("9"));
        assert_eq!(query_get(&q, "a_b"), Some("1"));
        assert_eq!(query_get(&q, "flag"), Some(""));
        assert_eq!(
            base64url_decode(&base64url_encode(b"file:///srv/x?y=1")).unwrap(),
            b"file:///srv/x?y=1"
        );
        assert!(base64url_decode("ab$c").is_none());
    }

    #[test]
    fn parse_url_shapes() {
        let p = parse_url("https://tiles.example.test:8443/vector/{z}/{x}/{y}.pbf?key=1");
        assert_eq!(p.scheme.as_deref(), Some("https"));
        assert_eq!(p.host.as_deref(), Some("tiles.example.test"));
        assert_eq!(p.port, Some(8443));
        assert_eq!(p.path.as_deref(), Some("/vector/{z}/{x}/{y}.pbf"));
        assert_eq!(p.query.as_deref(), Some("key=1"));
        let f = parse_url("file:///srv/tiles/style.json");
        assert_eq!(f.scheme.as_deref(), Some("file"));
        assert_eq!(f.host, None);
        assert_eq!(f.path.as_deref(), Some("/srv/tiles/style.json"));
        let r = parse_url("../tiles/{z}/{x}/{y}.pbf");
        assert_eq!(r.scheme, None);
        assert_eq!(r.path.as_deref(), Some("../tiles/{z}/{x}/{y}.pbf"));
    }

    #[test]
    fn dates() {
        assert_eq!(gmdate_http(1793577600), "Mon, 02 Nov 2026 00:00:00 GMT");
        assert_eq!(strtotime("Mon, 02 Nov 2026 00:00:00 GMT"), Some(1793577600));
        assert_eq!(
            strtotime("Monday, 02-Nov-26 00:00:00 GMT"),
            Some(1793577600)
        );
        assert_eq!(strtotime("2026-11-02T00:00:00Z"), Some(1793577600));
        assert_eq!(strtotime("@1793577600"), Some(1793577600));
        assert_eq!(strtotime("not a date"), None);
    }

    #[test]
    fn php_json_encode() {
        let v = json!({"|source|last4xx": 1793577600, "u": "a/b ä"});
        assert_eq!(
            json_encode(&v),
            "{\"|source|last4xx\":1793577600,\"u\":\"a\\/b \\u00e4\"}"
        );
        assert_eq!(json_encode(&json!({})), "[]");
    }
}
