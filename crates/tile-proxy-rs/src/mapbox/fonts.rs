//! Port of `FontsourceFonts.php`: allow-listed, version-pinned Fontsource faces
//! for `ol-mapbox-style`'s CSS font loader.

use crate::error::{ProxyError, ProxyResult};
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq)]
pub struct FontConfig {
    pub version: String,
    pub variant: String,
    pub subsets: Vec<String>,
}

fn is_valid_variant(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[1-9]00(?:-italic)?\z").unwrap())
        .is_match(s)
}

fn is_valid_version(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d+\.\d+\.\d+\z").unwrap())
        .is_match(s)
}

fn is_valid_subset(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z]+(?:-[a-z]+)*\z").unwrap())
        .is_match(s)
}

/// `FontsourceFonts::configuration()`
pub fn configuration(
    style_cfg: &Map<String, Value>,
    family: &str,
    variant: &str,
) -> ProxyResult<Option<FontConfig>> {
    let webfonts = match style_cfg.get("webfonts") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Bool(false)) => return Ok(None),
        Some(Value::Array(a)) if a.is_empty() => return Ok(None),
        Some(Value::Object(m)) => m,
        _ => {
            return Err(ProxyError::runtime(
                "webfonts requires a font configuration map or false",
            ))
        }
    };

    let font = match webfonts.get(family) {
        None | Some(Value::Bool(false)) => return Ok(None),
        Some(Value::Object(m)) => m,
        _ => return Err(ProxyError::runtime("Invalid Fontsource font configuration")),
    };

    let upstream_variant = match font.get("faces") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(list)) => {
            if list.iter().any(|v| v.as_str() == Some(variant)) {
                Some(Value::String(variant.to_string()))
            } else {
                None
            }
        }
        Some(Value::Object(map)) => map.get(variant).cloned(),
        _ => return Err(ProxyError::runtime("Invalid Fontsource faces")),
    };

    let upstream_variant = match upstream_variant {
        None | Some(Value::Null) | Some(Value::Bool(false)) => return Ok(None),
        Some(Value::String(s)) if is_valid_variant(&s) => s,
        _ => return Err(ProxyError::runtime("Invalid Fontsource face")),
    };

    let version = match font.get("version") {
        Some(Value::String(v)) if is_valid_version(v) => v.clone(),
        _ => return Err(ProxyError::runtime("Fontsource requires a fixed version")),
    };

    let subsets: Vec<String> = match font.get("subsets") {
        None | Some(Value::Null) => vec!["latin".into(), "latin-ext".into()],
        Some(Value::Array(arr)) if !arr.is_empty() => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                match item.as_str() {
                    Some(s) if is_valid_subset(s) => out.push(s.to_string()),
                    _ => return Err(ProxyError::runtime("Invalid Fontsource subset")),
                }
            }
            out
        }
        _ => return Err(ProxyError::runtime("Fontsource requires non-empty subsets")),
    };

    Ok(Some(FontConfig {
        version,
        variant: upstream_variant,
        subsets,
    }))
}

/// `FontsourceFonts::baseUrl()`
pub fn base_url(family: &str, font: &FontConfig) -> String {
    format!(
        "https://cdn.jsdelivr.net/npm/@fontsource/{family}@{}",
        font.version
    )
}

/// `FontsourceFonts::rewriteCss()`
pub fn rewrite_css(
    css: &str,
    family: &str,
    variant: &str,
    font: &FontConfig,
    public_path: &str,
) -> ProxyResult<String> {
    static BLOCK_RE: OnceLock<Regex> = OnceLock::new();
    static SRC_RE: OnceLock<Regex> = OnceLock::new();
    static WEIGHT_RE: OnceLock<Regex> = OnceLock::new();
    static STYLE_RE: OnceLock<Regex> = OnceLock::new();

    let block_re = BLOCK_RE.get_or_init(|| Regex::new(r"@font-face\s*\{([^{}]*)\}").unwrap());
    let src_re = SRC_RE.get_or_init(|| Regex::new(r"\bsrc\s*:[^;]*;").unwrap());
    let weight_re = WEIGHT_RE.get_or_init(|| Regex::new(r"font-weight\s*:[^;]*;").unwrap());
    let style_re = STYLE_RE.get_or_init(|| Regex::new(r"font-style\s*:[^;]*;").unwrap());

    let weight = &variant[..3.min(variant.len())];
    let style = if variant.ends_with("-italic") {
        "italic"
    } else {
        "normal"
    };
    let upstream_weight = &font.variant[..3.min(font.variant.len())];
    let upstream_style = if font.variant.ends_with("-italic") {
        "italic"
    } else {
        "normal"
    };

    let blocks: Vec<&str> = block_re
        .captures_iter(css)
        .filter_map(|c| c.get(1).map(|m| m.as_str()))
        .collect();
    let mut result = String::new();

    for subset in &font.subsets {
        let filename = format!("{family}-{subset}-{upstream_weight}-{upstream_style}.woff2");
        let esc = regex::escape(&filename);
        // Equivalent to PHP `url\(\s*(['"]?)\./files/{filename}\1\s*\)`
        let url_pat =
            format!(r#"url\(\s*(?:'\./files/{esc}'|"\./files/{esc}"|\./files/{esc})\s*\)"#);
        let url_re = Regex::new(&url_pat).map_err(|e| ProxyError::runtime(e.to_string()))?;

        let mut found = false;
        for block in &blocks {
            if !url_re.is_match(block) {
                continue;
            }
            let src = format!(
                "src: url('{public_path}/{subset}-{weight}-{style}.woff2') format('woff2');"
            );
            let b1 = src_re.replace_all(block, regex::NoExpand(src.as_str()));
            let weight_decl = format!("font-weight: {weight};");
            let b2 = weight_re.replace_all(&b1, regex::NoExpand(weight_decl.as_str()));
            let style_decl = format!("font-style: {style};");
            let b3 = style_re.replace_all(&b2, regex::NoExpand(style_decl.as_str()));
            result.push_str("@font-face {");
            result.push_str(&b3);
            result.push_str("}\n");
            found = true;
            break;
        }
        if !found {
            return Err(ProxyError::runtime(format!(
                "Configured Fontsource subset is missing: {subset}"
            )));
        }
    }

    Ok(result)
}
