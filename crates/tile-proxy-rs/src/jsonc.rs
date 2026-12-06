//! JSONC parsing that is byte-for-byte equivalent to `Utils::parseJsoncString()`.
//!
//! PHP strips comments with a single `preg_replace` before `json_decode`:
//!
//! ```text
//! #(/\*([^*]|[\r\n]|(\*+([^*/]|[\r\n])))*\*+/)|([\s\t]//.*)|(^//.*)#
//! ```
//!
//! * alternative 1: a `/* … */` block, ending at the first `*/` after the opener;
//! * alternative 2: one whitespace byte followed by `//` up to (not including) `\n`
//!   (the whitespace byte itself is removed too; `.` does match `\r`);
//! * alternative 3: `//…` at the very start of the input (no `m` modifier).
//!
//! The regex is not string-aware, so `"a //b"` inside a JSON string *is* cut — we
//! reproduce that quirk deliberately (see tests) so both implementations accept
//! and reject exactly the same files.

use serde_json::Value;
use std::fmt;

#[derive(Debug)]
pub enum JsoncError {
    Json(serde_json::Error),
    NotAnObject,
}

impl fmt::Display for JsoncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsoncError::Json(e) => write!(f, "invalid JSON after stripping JSONC comments: {e}"),
            JsoncError::NotAnObject => f.write_str("Configuration JSON must be an object"),
        }
    }
}

impl std::error::Error for JsoncError {}

/// PCRE `\s` in the C locale (PHP's default tables).
fn is_pcre_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

pub fn strip_comments(input: &str) -> String {
    let s = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        // Alternative 1: block comment.
        if s[i] == b'/' && i + 1 < s.len() && s[i + 1] == b'*' {
            if let Some(end) = find_block_end(s, i + 2) {
                i = end;
                continue;
            }
        }
        // Alternative 2: whitespace + line comment.
        if is_pcre_space(s[i]) && i + 2 < s.len() && s[i + 1] == b'/' && s[i + 2] == b'/' {
            i = line_end(s, i + 3);
            continue;
        }
        // Alternative 3: line comment at the very start of the subject.
        if i == 0 && s.len() >= 2 && s[0] == b'/' && s[1] == b'/' {
            i = line_end(s, 2);
            continue;
        }
        out.push(s[i]);
        i += 1;
    }
    // Only ASCII ranges were removed, so the result is still valid UTF-8.
    String::from_utf8(out).expect("comment stripping preserves UTF-8")
}

/// Index just past the first `*/` whose `*` is at or after `from`.
fn find_block_end(s: &[u8], from: usize) -> Option<usize> {
    let mut j = from;
    while j + 1 < s.len() {
        if s[j] == b'*' && s[j + 1] == b'/' {
            return Some(j + 2);
        }
        j += 1;
    }
    None
}

fn line_end(s: &[u8], from: usize) -> usize {
    let mut j = from;
    while j < s.len() && s[j] != b'\n' {
        j += 1;
    }
    j
}

/// `Utils::parseJsoncString()`: strip comments, decode, require an array/object root.
pub fn parse(input: &str) -> Result<Value, JsoncError> {
    let json = strip_comments(input);
    let v: Value = serde_json::from_str(&json).map_err(JsoncError::Json)?;
    match v {
        Value::Object(_) | Value::Array(_) => Ok(v),
        _ => Err(JsoncError::NotAnObject),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mirrors_php_utils_test() {
        // tests/UtilsTest.php::testParseJsoncStringRemovesComments
        let jsonc = "{\n    // single line comment\n    \"key\": \"value\", /* block\n    comment */\n    \"another\": \"val\" // end of line comment\n}";
        assert_eq!(
            parse(jsonc).unwrap(),
            json!({"key": "value", "another": "val"})
        );
    }

    #[test]
    fn invalid_json_and_non_object_root() {
        assert!(matches!(
            parse("{ \"key\": invalid }"),
            Err(JsoncError::Json(_))
        ));
        assert!(matches!(
            parse("\"just a string\""),
            Err(JsoncError::NotAnObject)
        ));
    }

    #[test]
    fn urls_survive_because_colon_precedes_slashes() {
        let v = parse(r#"{"urls": ["https://tile.openstreetmap.org/{z}/{x}/{y}.png"]}"#).unwrap();
        assert_eq!(
            v["urls"][0],
            "https://tile.openstreetmap.org/{z}/{x}/{y}.png"
        );
    }

    #[test]
    fn leading_comment_and_crlf() {
        let v = parse("// header\r\n{\"a\": 1, // c\r\n \"b\": /* x */ 2}").unwrap();
        assert_eq!(v, json!({"a": 1, "b": 2}));
    }

    #[test]
    fn php_quirk_whitespace_slashes_inside_strings_are_stripped() {
        // PHP's regex is not string-aware: `"a //b"` loses everything after the space.
        assert_eq!(strip_comments("{\"k\": \"a //b\"}"), "{\"k\": \"a");
        assert!(parse("{\"k\": \"a //b\"}").is_err());
    }

    #[test]
    fn unterminated_block_is_kept() {
        assert_eq!(strip_comments("{/* open"), "{/* open");
        assert_eq!(strip_comments("a/*/b*/c"), "ac");
        assert_eq!(strip_comments("a/**/c"), "ac");
        assert_eq!(strip_comments("a/***/c"), "ac");
    }
}
