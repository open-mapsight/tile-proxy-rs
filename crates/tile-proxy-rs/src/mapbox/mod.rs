//! Full port of `MapboxStyleProxy.php`, `UpstreamUrlPolicy.php`,
//! `MapboxStyleTransforms.php`, `MapboxStyleLayerMerger.php`, and
//! `FontsourceFonts.php`.
//!
//! Serves styles, TileJSON, vector tiles, sprites, glyphs, and allow-listed
//! Fontsource web-fonts using PHP's `{cacheServerPath}/mapbox-style-proxy/{style}/{type}/{sha1(url)}`
//! cache layout, freshness / stale-fallback rules, URL policy enforcement, and
//! HTTP headers.

pub mod fonts;
pub mod layer_merger;
pub mod transforms;

use crate::config::ProxyConfig;
use crate::error::{ProxyError, ProxyResult};
use crate::http::{weak_etag, TileResponse};
use crate::php::{self, base64url_encode, parse_url, rawurldecode, rawurlencode};
use crate::pipeline::{file_mtime, write_cache_file};
use crate::upstream::{self, FetchOptions, UpstreamHttpConfig};
use crate::xyz;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::{Mutex, OnceLock};

pub const DEFAULT_CACHE_TTLS: &[(&str, i64)] = &[
    ("style", 86400),
    ("tilejson", 86400),
    ("tile", 604800),
    ("sprite", 2592000),
    ("glyph", 2592000),
    ("font-css", 2592000),
    ("font", 2592000),
];

/// Options controlling Mapbox upstream fetching behavior.
#[derive(Debug, Clone, Copy, Default)]
pub struct MapboxOptions {
    /// Allow HTTP(S) fetches to loopback addresses (`127.0.0.1` / `::1`).
    pub allow_loopback_upstream: bool,
}

fn cache_stripe(key: &str) -> &'static Mutex<()> {
    static STRIPES: OnceLock<Vec<Mutex<()>>> = OnceLock::new();
    let stripes = STRIPES.get_or_init(|| (0..64).map(|_| Mutex::new(())).collect());
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in key.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    &stripes[(h as usize) % stripes.len()]
}

/// `Proxy::mapboxRoutePath()`
fn route_path(cfg: &ProxyConfig, request_path: &str) -> Option<String> {
    let path = parse_url(request_path).path.unwrap_or_default();
    let base = &cfg.map_asset_base_path;
    if !base.is_empty() {
        if path != *base && !path.starts_with(&format!("{base}/")) {
            return None;
        }
        return Some(path[base.len()..].trim_start_matches('/').to_string());
    }
    Some(path.trim_start_matches('/').to_string())
}

/// `Proxy::isMapboxAssetRequest()` (extended to also route `fonts/` in combined
/// `ops` + `styles` configurations so `ol:webfonts` CSS/WOFF2 routes work seamlessly).
pub fn is_mapbox_asset_request(cfg: &ProxyConfig, request_path: &str) -> bool {
    if !cfg.has_styles() || !cfg.get("styles").map(php::is_php_array).unwrap_or(false) {
        return false;
    }
    match route_path(cfg, request_path) {
        Some(r) => [
            "styles/",
            "tilejson/",
            "tiles/",
            "sprites/",
            "glyphs/",
            "fonts/",
        ]
        .iter()
        .any(|p| r.starts_with(p)),
        None => false,
    }
}

fn style_cfg<'a>(cfg: &'a ProxyConfig, style: &str) -> ProxyResult<&'a Map<String, Value>> {
    match cfg.get("styles").and_then(|s| s.get(style)) {
        Some(Value::Object(m)) if !m.is_empty() => Ok(m),
        _ => Err(ProxyError::user(format!(
            "Style \"{style}\" is not configured"
        ))),
    }
}

fn cache_ttl(style_cfg: &Map<String, Value>, ty: &str) -> i64 {
    match style_cfg
        .get("cacheTtls")
        .and_then(|t| t.get(ty))
        .filter(|v| !v.is_null())
    {
        Some(v) => php::to_int(v),
        None => DEFAULT_CACHE_TTLS
            .iter()
            .find(|(k, _)| *k == ty)
            .map(|(_, v)| *v)
            .unwrap_or(0),
    }
}

fn not_allowed() -> ProxyError {
    ProxyError::user("Upstream URL is not allowed")
}

/// `UpstreamUrlPolicy::assertAllowedUpstreamUrl()` (+ dot-segment hardening for `file://`).
pub fn assert_allowed_upstream_url(style_cfg: &Map<String, Value>, url: &str) -> ProxyResult<()> {
    let parts = parse_url(url);
    let scheme = parts.scheme.ok_or_else(not_allowed)?;
    let allowed_schemes: Vec<String> = match style_cfg.get("allowedSchemes") {
        Some(v) if !v.is_null() => php::array_values(v)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|s| s.as_str().map(String::from))
            .collect(),
        _ => vec!["https".into()],
    };
    if !allowed_schemes.contains(&scheme) {
        return Err(not_allowed());
    }
    let path = parts.path.unwrap_or_default();
    if scheme == "file" {
        if path.split('/').any(|s| s == ".." || s == ".") || path.contains('\0') {
            return Err(not_allowed());
        }
        return assert_allowed_path_prefix(style_cfg, &path);
    }
    let host = parts.host.ok_or_else(not_allowed)?;
    let hosts = style_cfg
        .get("allowedHosts")
        .and_then(php::array_values)
        .unwrap_or_default();
    if !hosts.iter().any(|h| h.as_str() == Some(host.as_str())) {
        return Err(not_allowed());
    }
    assert_allowed_path_prefix(style_cfg, &path)
}

fn assert_allowed_path_prefix(style_cfg: &Map<String, Value>, path: &str) -> ProxyResult<()> {
    let prefixes = style_cfg
        .get("allowedPathPrefixes")
        .and_then(php::array_values)
        .unwrap_or_default();
    if prefixes
        .iter()
        .any(|p| p.as_str().map(|p| path.starts_with(p)).unwrap_or(false))
    {
        Ok(())
    } else {
        Err(not_allowed())
    }
}

/// `UpstreamUrlPolicy::normalizePath()`
pub fn normalize_path(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut segs: Vec<&str> = Vec::new();
    for s in path.split('/') {
        match s {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            s => segs.push(s),
        }
    }
    format!("{}{}", if absolute { "/" } else { "" }, segs.join("/"))
}

/// PHP `dirname()` for URL paths.
fn dirname(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => "/".into(),
        Some(i) => trimmed[..i].to_string(),
        None => ".".into(),
    }
}

/// `UpstreamUrlPolicy::resolveUrl()`
pub fn resolve_url(url: &str, base_url: &str) -> ProxyResult<String> {
    if parse_url(url).scheme.is_some() {
        return Ok(url.to_string());
    }
    let base = parse_url(base_url);
    let scheme = base
        .scheme
        .clone()
        .filter(|s| !s.is_empty())
        .ok_or_else(not_allowed)?;
    let up = parse_url(url);
    let url_path = up.path.unwrap_or_default();
    let base_path = base.path.clone().unwrap_or_else(|| "/".into());
    let path = if url_path.starts_with('/') {
        url_path
    } else {
        format!("{}/{}", dirname(&base_path).trim_end_matches('/'), url_path)
    };
    let path = normalize_path(&path);
    let query = up.query.map(|q| format!("?{q}")).unwrap_or_default();
    if scheme == "file" {
        return Ok(format!("file://{path}{query}"));
    }
    let host = base
        .host
        .filter(|h| !h.is_empty())
        .ok_or_else(not_allowed)?;
    let mut authority = format!("{scheme}://{host}");
    if let Some(port) = base.port.filter(|p| *p != 0) {
        authority.push_str(&format!(":{port}"));
    }
    Ok(format!("{authority}{path}{query}"))
}

pub fn cache_file_path(
    cfg: &ProxyConfig,
    style: &str,
    ty: &str,
    upstream_url: &str,
) -> ProxyResult<String> {
    let root = cfg
        .cache_server_path
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ProxyError::runtime("Missing cacheServerPath"))?;
    Ok(format!(
        "{}/mapbox-style-proxy/{}/{}/{}",
        root.trim_end_matches('/'),
        rawurlencode(style),
        ty,
        sha1_smol::Sha1::from(upstream_url).digest()
    ))
}

fn expected_content_type_for(resource_type: &str, upstream_url: &str) -> Option<&'static str> {
    match resource_type {
        "style" | "tilejson" => Some("application/json"),
        "tile" | "glyph" => Some("application/x-protobuf"),
        "font-css" => Some("text/css"),
        "font" => Some("font/woff2"),
        "sprite" => Some(if upstream_url.ends_with(".png") {
            "image/png"
        } else {
            "application/json"
        }),
        _ => None,
    }
}

fn alternate_content_types_for(
    cfg: &ProxyConfig,
    style_cfg: &Map<String, Value>,
    resource_type: &str,
) -> Vec<String> {
    let lax = style_cfg
        .get("laxContentTypes")
        .filter(|v| !v.is_null())
        .or_else(|| cfg.get("laxContentTypes").filter(|v| !v.is_null()));

    match lax {
        Some(v) if php::is_php_array(v) => php::array_values(v)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect(),
        Some(Value::Bool(true)) => match resource_type {
            "tile" | "glyph" => vec!["application/octet-stream".into()],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// `MapboxStyleProxy::fetchWithCache()` → (bytes, cache-file mtime).
pub fn fetch_with_cache(
    cfg: &ProxyConfig,
    style: &str,
    style_cfg: &Map<String, Value>,
    ty: &str,
    upstream_url: &str,
    now: i64,
) -> ProxyResult<(Vec<u8>, Option<i64>)> {
    fetch_with_cache_opts(
        cfg,
        style,
        style_cfg,
        ty,
        upstream_url,
        now,
        MapboxOptions::default(),
    )
}

pub fn fetch_with_cache_opts(
    cfg: &ProxyConfig,
    style: &str,
    style_cfg: &Map<String, Value>,
    ty: &str,
    upstream_url: &str,
    now: i64,
    opts: MapboxOptions,
) -> ProxyResult<(Vec<u8>, Option<i64>)> {
    assert_allowed_upstream_url(style_cfg, upstream_url)?;
    let path = cache_file_path(cfg, style, ty, upstream_url)?;
    let ttl = cache_ttl(style_cfg, ty);

    // Fast path: DiskCache::readFresh() without locking.
    if let Some(mtime) = file_mtime(&path) {
        if now - mtime <= ttl {
            if let Ok(bytes) = std::fs::read(&path) {
                return Ok((bytes, Some(mtime)));
            }
        }
    }

    // Coordinate concurrent cold misses on the same asset without disk litter.
    let _guard = cache_stripe(&path)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(mtime) = file_mtime(&path) {
        if now - mtime <= ttl {
            if let Ok(bytes) = std::fs::read(&path) {
                return Ok((bytes, Some(mtime)));
            }
        }
    }

    let expected_ct = expected_content_type_for(ty, upstream_url);
    let alternates = alternate_content_types_for(cfg, style_cfg, ty);
    let mut http_cfg = UpstreamHttpConfig::from_value(cfg.upstream_http());
    if opts.allow_loopback_upstream {
        http_cfg.allow_loopback = true;
    }
    let fetch_opts = FetchOptions {
        http: http_cfg,
        accept_mime_type: expected_ct,
        expected_content_type: expected_ct,
        alternate_content_types: &alternates,
        style_policy: Some(style_cfg),
        log_warnings: cfg.log_errors,
    };

    let fetched = upstream::fetch_with_options(upstream_url, &fetch_opts);
    if fetched.is_success() {
        let body = fetched.body.unwrap_or_default();
        write_cache_file(&path, &body)?;
        return Ok((body, file_mtime(&path)));
    }

    match std::fs::read(&path) {
        Ok(stale) => Ok((stale, file_mtime(&path))),
        Err(_) => Err(ProxyError::user("Could not fetch upstream map asset")),
    }
}

fn decode_json(bytes: &[u8]) -> ProxyResult<Map<String, Value>> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(Value::Array(a)) => Ok(a
            .into_iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect()),
        Ok(_) => Err(ProxyError::user("Upstream JSON response must be an object")),
        Err(e) => Err(ProxyError::runtime(format!("Syntax error: {e}"))),
    }
}

fn upstream_style_url(style_cfg: &Map<String, Value>, style: &str) -> ProxyResult<String> {
    match style_cfg.get("upstreamStyleUrl") {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        _ => Err(ProxyError::runtime(format!(
            "Missing upstreamStyleUrl for style \"{style}\""
        ))),
    }
}

fn load_upstream_style(
    cfg: &ProxyConfig,
    style: &str,
    now: i64,
    opts: MapboxOptions,
) -> ProxyResult<(Map<String, Value>, Option<i64>)> {
    let scfg = style_cfg(cfg, style)?;
    let style_url = upstream_style_url(scfg, style)?;
    let (bytes, mtime) = fetch_with_cache_opts(cfg, style, scfg, "style", &style_url, now, opts)?;
    Ok((decode_json(&bytes)?, mtime))
}

fn public_url(cfg: &ProxyConfig, route: &str) -> String {
    format!(
        "{}/{}",
        cfg.map_asset_base_path,
        route.trim_start_matches('/')
    )
}

fn restrict_advertised_bounds(
    style_cfg: &Map<String, Value>,
    mut doc: Map<String, Value>,
    what: &str,
) -> ProxyResult<Map<String, Value>> {
    let Some(bounds) = tile_bounds(style_cfg)? else {
        return Ok(doc);
    };
    let original: [f64; 4] = match doc.get("bounds").and_then(Value::as_array) {
        Some(a) if a.len() == 4 => [
            php::to_float(&a[0]),
            php::to_float(&a[1]),
            php::to_float(&a[2]),
            php::to_float(&a[3]),
        ],
        _ => [-180.0, -xyz::MAX_LATITUDE, 180.0, xyz::MAX_LATITUDE],
    };
    let intersected = [
        bounds[0].max(original[0]),
        bounds[1].max(original[1]),
        bounds[2].min(original[2]),
        bounds[3].min(original[3]),
    ];
    if intersected[0] >= intersected[2] || intersected[1] >= intersected[3] {
        return Err(ProxyError::runtime(format!(
            "tileBounds does not intersect the bounds of {what}"
        )));
    }
    doc.insert(
        "bounds".into(),
        Value::Array(intersected.into_iter().map(Value::from).collect()),
    );
    Ok(doc)
}

fn rewrite_tile_templates(
    cfg: &ProxyConfig,
    style_name: &str,
    source_name: &str,
    tile_templates: &[&Value],
    base_url: &str,
) -> ProxyResult<Vec<Value>> {
    let scfg = style_cfg(cfg, style_name)?;
    let mut rewritten = Vec::with_capacity(tile_templates.len());
    for (tile_index, tpl) in tile_templates.iter().enumerate() {
        let Some(tile_template) = tpl.as_str() else {
            continue;
        };
        let resolved = resolve_url(tile_template, base_url)?;
        assert_allowed_upstream_url(scfg, &resolved)?;
        rewritten.push(Value::String(public_url(
            cfg,
            &format!(
                "tiles/{}/{}/{tile_index}/{{z}}/{{x}}/{{y}}.pbf",
                rawurlencode(style_name),
                rawurlencode(source_name)
            ),
        )));
    }
    Ok(rewritten)
}

fn rewrite_style(
    cfg: &ProxyConfig,
    style_name: &str,
    mut style: Map<String, Value>,
) -> ProxyResult<Map<String, Value>> {
    let scfg = style_cfg(cfg, style_name)?;
    let style_url = upstream_style_url(scfg, style_name)?;

    // OL ignores the glyphs URL and otherwise silently loads fonts from jsDelivr.
    // Emit the same-origin template unless explicitly opted out via `"olWebfonts": false`.
    let emit_ol_webfonts = !matches!(scfg.get("olWebfonts"), Some(Value::Bool(false)));
    if emit_ol_webfonts || scfg.get("attribution").is_some_and(|v| !v.is_null()) {
        let meta = style
            .entry("metadata".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !meta.is_object() {
            *meta = Value::Object(Map::new());
        }
        if let Some(m) = meta.as_object_mut() {
            if emit_ol_webfonts {
                let webfonts_tpl = public_url(
                    cfg,
                    &format!(
                        "fonts/{}/{{font-family}}/{{fontweight}}{{-fontstyle}}.css",
                        rawurlencode(style_name)
                    ),
                );
                m.insert("ol:webfonts".into(), Value::String(webfonts_tpl));
            }
            if let Some(attr) = scfg.get("attribution").filter(|v| !v.is_null()) {
                m.insert("mapsight:attribution".into(), attr.clone());
            }
        }
    }

    if let Some(Value::Object(sources)) = style.get_mut("sources") {
        let source_names: Vec<String> = sources.keys().cloned().collect();
        for source_name in source_names {
            let Some(Value::Object(mut source)) = sources.get(&source_name).cloned() else {
                continue;
            };

            if let Some(Value::String(url)) = source
                .get("url")
                .filter(|v| !php::is_empty(Some(v)))
                .cloned()
            {
                let resolved = resolve_url(&url, &style_url)?;
                assert_allowed_upstream_url(scfg, &resolved)?;
                source.insert(
                    "url".into(),
                    Value::String(public_url(
                        cfg,
                        &format!(
                            "tilejson/{}/{}.json",
                            rawurlencode(style_name),
                            rawurlencode(&source_name)
                        ),
                    )),
                );
            }

            if let Some(tiles_val) = source
                .get("tiles")
                .filter(|v| !php::is_empty(Some(v)))
                .cloned()
            {
                if let Some(tile_refs) = php::array_values(&tiles_val) {
                    source = restrict_advertised_bounds(
                        scfg,
                        source,
                        &format!("source \"{source_name}\""),
                    )?;
                    let rewritten = rewrite_tile_templates(
                        cfg,
                        style_name,
                        &source_name,
                        &tile_refs,
                        &style_url,
                    )?;
                    source.insert("tiles".into(), Value::Array(rewritten));
                }
            }

            sources.insert(source_name, Value::Object(source));
        }
    }

    if let Some(sprite_val) = style
        .get("sprite")
        .filter(|v| !php::is_empty(Some(v)))
        .cloned()
    {
        match sprite_val {
            Value::String(sprite) => {
                let sprite_url = resolve_url(&sprite, &style_url)?;
                assert_allowed_upstream_url(scfg, &sprite_url)?;
                style.insert(
                    "sprite".into(),
                    Value::String(public_url(
                        cfg,
                        &format!(
                            "sprites/{}/{}",
                            rawurlencode(style_name),
                            base64url_encode(sprite_url.as_bytes())
                        ),
                    )),
                );
            }
            Value::Array(mut entries) => {
                for entry in &mut entries {
                    let Some(obj) = entry.as_object_mut() else {
                        continue;
                    };
                    let Some(url) = obj
                        .get("url")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                    else {
                        continue;
                    };
                    let sprite_url = resolve_url(&url, &style_url)?;
                    assert_allowed_upstream_url(scfg, &sprite_url)?;
                    obj.insert(
                        "url".into(),
                        Value::String(public_url(
                            cfg,
                            &format!(
                                "sprites/{}/{}",
                                rawurlencode(style_name),
                                base64url_encode(sprite_url.as_bytes())
                            ),
                        )),
                    );
                }
                style.insert("sprite".into(), Value::Array(entries));
            }
            _ => {}
        }
    }

    if let Some(Value::String(glyphs)) = style
        .get("glyphs")
        .filter(|v| !php::is_empty(Some(v)))
        .cloned()
    {
        let glyph_url = resolve_url(&glyphs, &style_url)?;
        assert_allowed_upstream_url(scfg, &glyph_url)?;
        style.insert(
            "glyphs".into(),
            Value::String(public_url(
                cfg,
                &format!(
                    "glyphs/{}/{}/{{fontstack}}/{{range}}.pbf",
                    rawurlencode(style_name),
                    base64url_encode(glyph_url.as_bytes())
                ),
            )),
        );
    }

    Ok(style)
}

fn rewrite_tile_json(
    cfg: &ProxyConfig,
    style_name: &str,
    source_name: &str,
    tile_json: Map<String, Value>,
    tile_json_url: &str,
) -> ProxyResult<Map<String, Value>> {
    let scfg = style_cfg(cfg, style_name)?;
    let mut tile_json = restrict_advertised_bounds(scfg, tile_json, "the upstream TileJSON")?;
    if let Some(tiles_val) = tile_json
        .get("tiles")
        .filter(|v| !php::is_empty(Some(v)))
        .cloned()
    {
        if let Some(tile_refs) = php::array_values(&tiles_val) {
            let rewritten =
                rewrite_tile_templates(cfg, style_name, source_name, &tile_refs, tile_json_url)?;
            tile_json.insert("tiles".into(), Value::Array(rewritten));
        }
    }
    Ok(tile_json)
}

/// `getUpstreamSource()` – the style's source with URLs resolved against the style URL.
fn upstream_source(
    cfg: &ProxyConfig,
    style: &str,
    source: &str,
    now: i64,
    opts: MapboxOptions,
) -> ProxyResult<Map<String, Value>> {
    let scfg = style_cfg(cfg, style)?;
    let style_url = upstream_style_url(scfg, style)?;
    let (doc, _) = load_upstream_style(cfg, style, now, opts)?;
    let mut src = match doc.get("sources").and_then(|s| s.get(source)) {
        Some(Value::Object(m)) if !m.is_empty() => m.clone(),
        _ => {
            return Err(ProxyError::user(format!(
                "Source \"{source}\" is not configured"
            )))
        }
    };
    if let Some(Value::String(u)) = src.get("url").filter(|v| !php::is_empty(Some(v))).cloned() {
        let resolved = resolve_url(&u, &style_url)?;
        src.insert("url".into(), Value::String(resolved));
    }
    if let Some(tiles_val) = src
        .get("tiles")
        .filter(|v| !php::is_empty(Some(v)))
        .cloned()
    {
        if let Some(tiles) = php::array_values(&tiles_val) {
            let resolved: Vec<Value> = tiles
                .into_iter()
                .map(|t| match t {
                    Value::String(s) => resolve_url(s, &style_url).map(Value::String),
                    other => Ok(other.clone()),
                })
                .collect::<ProxyResult<_>>()?;
            src.insert("tiles".into(), Value::Array(resolved));
        }
    }
    Ok(src)
}

fn tile_template(
    cfg: &ProxyConfig,
    style: &str,
    source: &str,
    index: usize,
    now: i64,
    opts: MapboxOptions,
) -> ProxyResult<String> {
    let src = upstream_source(cfg, style, source, now, opts)?;
    if let Some(tiles) = src
        .get("tiles")
        .filter(|v| !php::is_empty(Some(v)))
        .and_then(php::array_values)
    {
        return match tiles.get(index) {
            Some(t) => Ok(php::to_string(t)),
            None => Err(ProxyError::user("Tile template index is not configured")),
        };
    }
    if let Some(Value::String(url)) = src.get("url").filter(|v| !php::is_empty(Some(v))) {
        let scfg = style_cfg(cfg, style)?;
        let (bytes, _) = fetch_with_cache_opts(cfg, style, scfg, "tilejson", url, now, opts)?;
        let tj = decode_json(&bytes)?;
        let tiles = tj
            .get("tiles")
            .filter(|v| !php::is_empty(Some(v)))
            .and_then(php::array_values);
        return match tiles.and_then(|t| t.get(index).map(|v| php::to_string(v))) {
            Some(t) => resolve_url(&t, url),
            None => Err(ProxyError::user(
                "TileJSON does not define the requested tile template",
            )),
        };
    }
    Err(ProxyError::user(format!(
        "Source \"{source}\" does not define vector tiles"
    )))
}

fn tile_bounds(style_cfg: &Map<String, Value>) -> ProxyResult<Option<[f64; 4]>> {
    let Some(b) = style_cfg.get("tileBounds").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let invalid = || ProxyError::runtime("Invalid tileBounds: expected [west, south, east, north]");
    let arr = b.as_array().filter(|a| a.len() == 4).ok_or_else(invalid)?;
    let mut out = [0.0; 4];
    for (i, v) in arr.iter().enumerate() {
        out[i] = match v {
            Value::Number(n) => n.as_f64().filter(|f| f.is_finite()).ok_or_else(invalid)?,
            Value::String(s) => s
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .ok_or_else(invalid)?,
            _ => return Err(invalid()),
        };
    }
    if out[0] >= out[2]
        || out[1] >= out[3]
        || out[0] < -180.0
        || out[2] > 180.0
        || out[1] < -xyz::MAX_LATITUDE
        || out[3] > xyz::MAX_LATITUDE
    {
        return Err(ProxyError::runtime(
            "Invalid tileBounds: expected west < east and south < north within Web Mercator, without antimeridian crossing",
        ));
    }
    Ok(Some(out))
}

fn assert_tile_allowed(style_cfg: &Map<String, Value>, z: i64, x: i64, y: i64) -> ProxyResult<()> {
    xyz::assert_valid(z, x, y)?;
    if let Some(b) = tile_bounds(style_cfg)? {
        let [w, s, e, n] = xyz::bbox4326(z, x, y)?;
        if e <= b[0] || w >= b[2] || n <= b[1] || s >= b[3] {
            return Err(ProxyError::user(
                "Tile is outside the configured tileBounds",
            ));
        }
    }
    Ok(())
}

fn response(bytes: Vec<u8>, mtime: Option<i64>, mime: &str, ttl: i64) -> TileResponse {
    let etag = mtime.map(|m| weak_etag(m, bytes.len()));
    // PHP passes `cacheMTime = null` for every map asset: no Last-Modified, never 304.
    TileResponse {
        body: Some(bytes),
        mime_type: Some(mime.into()),
        cache_browser_ttl: Some(ttl),
        cache_mtime: None,
        not_modified: false,
        etag,
    }
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn b64_segment(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn decode_b64_url(s: &str) -> ProxyResult<String> {
    php::base64url_decode(s)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .ok_or_else(|| ProxyError::user("Invalid encoded asset URL"))
}

fn parse_sprite_filename(filename: &str) -> Option<(&str, &str, &str)> {
    let (stem, ext) = filename.rsplit_once('.')?;
    if ext != "json" && ext != "png" {
        return None;
    }
    let (b64, scale_suffix) = if let Some((prefix, suffix)) = stem.rsplit_once('@') {
        if matches!(suffix, "2x" | "3x" | "4x") {
            (prefix, &stem[prefix.len()..])
        } else {
            return None;
        }
    } else {
        (stem, "")
    };
    if !b64_segment(b64) {
        return None;
    }
    Some((b64, scale_suffix, ext))
}

fn build_glyph_font_map(
    style_cfg: &Map<String, Value>,
) -> ProxyResult<std::collections::HashMap<String, Vec<String>>> {
    let mut map: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();

    if let Some(gfm) = style_cfg.get("glyphFontMap").filter(|v| !v.is_null()) {
        let obj = gfm.as_object().ok_or_else(|| {
            ProxyError::runtime(
                "Invalid glyphFontMap: expected an object mapping requested font names to upstream font names",
            )
        })?;
        for (requested, targets) in obj {
            if requested.is_empty() {
                return Err(ProxyError::runtime(
                    "Invalid glyphFontMap: font keys must be non-empty strings",
                ));
            }
            let target_list: Vec<&Value> = match targets {
                Value::String(_) => vec![targets],
                Value::Array(arr) if !arr.is_empty() => arr.iter().collect(),
                _ => return Err(ProxyError::runtime(
                    "Invalid glyphFontMap: targets must be a non-empty string or list of strings",
                )),
            };
            let entry = map.entry(requested.clone()).or_default();
            for t in target_list {
                let s = t.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
                    ProxyError::runtime("Invalid glyphFontMap: targets must be non-empty strings")
                })?;
                if !entry.iter().any(|existing| existing == s) {
                    entry.push(s.to_string());
                }
            }
        }
    }

    if let Some(transforms) = style_cfg.get("transforms").and_then(Value::as_array) {
        for transform in transforms {
            let Some(obj) = transform.as_object() else {
                continue;
            };
            if obj.get("op").and_then(Value::as_str) != Some("mapFonts") {
                continue;
            }
            let Some(fonts) = obj.get("fonts").and_then(Value::as_object) else {
                continue;
            };
            for (from, to_val) in fonts {
                let Some(to) = to_val.as_str() else {
                    continue;
                };
                if from.is_empty() || to.is_empty() || from == to {
                    continue;
                }
                let entry = map.entry(to.to_string()).or_default();
                if !entry.iter().any(|existing| existing == from) {
                    entry.push(from.clone());
                }
            }
        }
    }

    Ok(map)
}

fn resolve_glyph_fontstack_candidates(
    style_cfg: &Map<String, Value>,
    fontstack: &str,
) -> ProxyResult<Vec<String>> {
    let reverse_map = build_glyph_font_map(style_cfg)?;
    if reverse_map.is_empty() {
        return Ok(vec![fontstack.to_string()]);
    }

    let parts: Vec<&str> = fontstack.split(',').map(str::trim).collect();
    let mut has_mapped_part = false;
    let mut part_candidates: Vec<Vec<String>> = Vec::with_capacity(parts.len());

    for part in parts {
        if let Some(targets) = reverse_map.get(part) {
            has_mapped_part = true;
            part_candidates.push(targets.clone());
        } else {
            part_candidates.push(vec![part.to_string()]);
        }
    }

    if !has_mapped_part {
        return Ok(vec![fontstack.to_string()]);
    }

    const MAX_CANDIDATES: usize = 8;
    let mut combinations: Vec<Vec<String>> = vec![Vec::new()];
    for options in part_candidates {
        let mut next: Vec<Vec<String>> = Vec::new();
        'outer: for prefix in &combinations {
            for option in &options {
                let mut combo = prefix.clone();
                combo.push(option.clone());
                next.push(combo);
                if next.len() >= MAX_CANDIDATES {
                    break 'outer;
                }
            }
        }
        combinations = next;
    }

    let mut candidates: Vec<String> = Vec::new();
    for combo in combinations {
        let mut deduped: Vec<String> = Vec::new();
        for item in combo {
            if !deduped.contains(&item) {
                deduped.push(item);
            }
        }
        let joined = deduped.join(",");
        if !joined.is_empty() && !candidates.contains(&joined) {
            candidates.push(joined);
        }
    }

    if !candidates.iter().any(|c| c == fontstack) {
        candidates.push(fontstack.to_string());
    }

    Ok(candidates)
}

fn local_glyph_templates(style_cfg: &Map<String, Value>) -> ProxyResult<Vec<String>> {
    let Some(val) = style_cfg.get("localGlyphs").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let check = |s: &str| -> ProxyResult<String> {
        if !s.starts_with("file://") {
            return Err(ProxyError::runtime(
                "Invalid localGlyphs: templates must use file:// URLs",
            ));
        }
        Ok(s.to_string())
    };
    match val {
        Value::Bool(false) => Ok(Vec::new()),
        Value::String(s) if !s.is_empty() => Ok(vec![check(s)?]),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
                    ProxyError::runtime(
                        "Invalid localGlyphs: expected a file:// URL template string or list of strings",
                    )
                })?;
                out.push(check(s)?);
            }
            Ok(out)
        }
        _ => Err(ProxyError::runtime(
            "Invalid localGlyphs: expected a file:// URL template string or list of strings",
        )),
    }
}

fn is_safe_local_glyph_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.contains('/')
        && !seg.contains('\\')
        && !seg.contains('\0')
}

fn try_read_local_glyph(
    style_cfg: &Map<String, Value>,
    fontstack: &str,
    range: &str,
) -> ProxyResult<Option<(Vec<u8>, Option<i64>)>> {
    let templates = local_glyph_templates(style_cfg)?;
    if templates.is_empty() || !is_safe_local_glyph_segment(range) {
        return Ok(None);
    }

    let mut font_candidates: Vec<&str> = Vec::new();
    if is_safe_local_glyph_segment(fontstack) {
        font_candidates.push(fontstack);
    }
    if fontstack.contains(',') {
        for part in fontstack.split(',').map(str::trim) {
            if is_safe_local_glyph_segment(part) && !font_candidates.contains(&part) {
                font_candidates.push(part);
            }
        }
    }

    for template in &templates {
        for candidate_font in &font_candidates {
            let url = if template.starts_with("file://") {
                template
                    .replace("{fontstack}", candidate_font)
                    .replace("{range}", range)
            } else {
                template
                    .replace("{fontstack}", &rawurlencode(candidate_font))
                    .replace("{range}", &rawurlencode(range))
            };
            assert_allowed_upstream_url(style_cfg, &url)?;
            let Some(path) = url.strip_prefix("file://") else {
                continue;
            };
            match std::fs::read(path) {
                Ok(bytes) if !bytes.is_empty() => {
                    return Ok(Some((bytes, file_mtime(path))));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {}
            }
        }
    }

    Ok(None)
}

pub fn fetch_first_with_cache_opts(
    cfg: &ProxyConfig,
    style: &str,
    style_cfg: &Map<String, Value>,
    ty: &str,
    upstream_urls: &[String],
    now: i64,
    opts: MapboxOptions,
) -> ProxyResult<(Vec<u8>, Option<i64>)> {
    if upstream_urls.len() == 1 {
        return fetch_with_cache_opts(cfg, style, style_cfg, ty, &upstream_urls[0], now, opts);
    }

    let ttl = cache_ttl(style_cfg, ty);
    let alternates = alternate_content_types_for(cfg, style_cfg, ty);
    let mut prepared: Vec<(&str, String)> = Vec::with_capacity(upstream_urls.len());

    for upstream_url in upstream_urls {
        assert_allowed_upstream_url(style_cfg, upstream_url)?;
        let path = cache_file_path(cfg, style, ty, upstream_url)?;
        if let Some(mtime) = file_mtime(&path) {
            if now - mtime <= ttl {
                if let Ok(bytes) = std::fs::read(&path) {
                    return Ok((bytes, Some(mtime)));
                }
            }
        }
        prepared.push((upstream_url.as_str(), path));
    }

    let mut http_cfg = UpstreamHttpConfig::from_value(cfg.upstream_http());
    if opts.allow_loopback_upstream {
        http_cfg.allow_loopback = true;
    }

    for (upstream_url, path) in &prepared {
        let _guard = cache_stripe(path).lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mtime) = file_mtime(path) {
            if now - mtime <= ttl {
                if let Ok(bytes) = std::fs::read(path) {
                    return Ok((bytes, Some(mtime)));
                }
            }
        }
        let expected_ct = expected_content_type_for(ty, upstream_url);
        let fetch_opts = FetchOptions {
            http: http_cfg.clone(),
            accept_mime_type: expected_ct,
            expected_content_type: expected_ct,
            alternate_content_types: &alternates,
            style_policy: Some(style_cfg),
            log_warnings: false,
        };
        let fetched = upstream::fetch_with_options(upstream_url, &fetch_opts);
        if fetched.is_success() {
            let body = fetched.body.unwrap_or_default();
            write_cache_file(path, &body)?;
            return Ok((body, file_mtime(path)));
        }
    }

    for (_, path) in &prepared {
        if let Ok(stale) = std::fs::read(path) {
            return Ok((stale, file_mtime(path)));
        }
    }

    if cfg.log_errors {
        eprintln!(
            "tile-proxy-rs: Upstream glyph fetch failed for all {} candidates: {}",
            upstream_urls.len(),
            upstream_urls.join(", ")
        );
    }

    Err(ProxyError::user("Could not fetch upstream map asset"))
}

/// `MapboxStyleProxy::handleRequest()` with default options.
pub fn handle_request(
    cfg: &ProxyConfig,
    request_path: &str,
    now: i64,
) -> ProxyResult<TileResponse> {
    handle_request_with_options(cfg, request_path, now, MapboxOptions::default())
}

/// `MapboxStyleProxy::handleRequest()` covering styles, TileJSON, tiles, sprites,
/// glyphs, and Fontsource CSS/WOFF2 routes.
pub fn handle_request_with_options(
    cfg: &ProxyConfig,
    request_path: &str,
    now: i64,
    opts: MapboxOptions,
) -> ProxyResult<TileResponse> {
    let base = &cfg.map_asset_base_path;
    let path = parse_url(request_path)
        .path
        .ok_or_else(|| ProxyError::user("Invalid request path"))?;
    let route = if !base.is_empty() {
        if path != *base && !path.starts_with(&format!("{base}/")) {
            return Err(ProxyError::user(
                "Request path is outside the configured map asset base path",
            ));
        }
        path[base.len()..].trim_start_matches('/').to_string()
    } else {
        path.trim_start_matches('/').to_string()
    };
    let segs: Vec<&str> = route.split('/').collect();

    // styles/{styleName}.json
    if segs.len() == 2 && segs[0] == "styles" {
        if let Some(stem) = segs[1].strip_suffix(".json").filter(|s| !s.is_empty()) {
            let style_name = rawurldecode(stem);
            let scfg = style_cfg(cfg, &style_name)?;
            let (style, mtime) = load_upstream_style(cfg, &style_name, now, opts)?;
            let style = transforms::apply(style, scfg)?;
            let style = rewrite_style(cfg, &style_name, style)?;
            let body = php::json_encode_unescaped_slashes(&Value::Object(style)).into_bytes();
            return Ok(response(
                body,
                mtime,
                "application/json",
                cache_ttl(scfg, "style"),
            ));
        }
    }

    // tilejson/{styleName}/{sourceName}.json
    if segs.len() == 3 && segs[0] == "tilejson" && !segs[1].is_empty() {
        if let Some(stem) = segs[2].strip_suffix(".json").filter(|s| !s.is_empty()) {
            let style_name = rawurldecode(segs[1]);
            let source_name = rawurldecode(stem);
            let source = upstream_source(cfg, &style_name, &source_name, now, opts)?;
            let tile_json_url = match source.get("url") {
                Some(Value::String(u)) if !u.is_empty() => u.as_str(),
                _ => {
                    return Err(ProxyError::user(format!(
                        "Source \"{source_name}\" does not define a TileJSON URL"
                    )))
                }
            };
            let scfg = style_cfg(cfg, &style_name)?;
            let (bytes, mtime) = fetch_with_cache_opts(
                cfg,
                &style_name,
                scfg,
                "tilejson",
                tile_json_url,
                now,
                opts,
            )?;
            let mut tile_json = decode_json(&bytes)?;
            if let Some(Value::String(attr)) = source.get("attribution") {
                tile_json.insert("attribution".into(), Value::String(attr.clone()));
            }
            let tile_json =
                rewrite_tile_json(cfg, &style_name, &source_name, tile_json, tile_json_url)?;
            let body = php::json_encode_unescaped_slashes(&Value::Object(tile_json)).into_bytes();
            return Ok(response(
                body,
                mtime,
                "application/json",
                cache_ttl(scfg, "tilejson"),
            ));
        }
    }

    // tiles/{style}/{source}/{index}/{z}/{x}/{y}.pbf
    if segs.len() == 7 && segs[0] == "tiles" && !segs[1].is_empty() && !segs[2].is_empty() {
        if let Some(y) = segs[6].strip_suffix(".pbf") {
            if all_digits(segs[3]) && all_digits(segs[4]) && all_digits(segs[5]) && all_digits(y) {
                let style = rawurldecode(segs[1]);
                let source = rawurldecode(segs[2]);
                let index = segs[3].parse::<usize>().unwrap_or(usize::MAX);
                let (z, x) = (segs[4], segs[5]);
                let scfg = style_cfg(cfg, &style)?;
                assert_tile_allowed(
                    scfg,
                    php::str_to_int(z),
                    php::str_to_int(x),
                    php::str_to_int(y),
                )?;
                let template = tile_template(cfg, &style, &source, index, now, opts)?;
                let url = template
                    .replace("{z}", z)
                    .replace("{x}", x)
                    .replace("{y}", y);
                let (bytes, mtime) =
                    fetch_with_cache_opts(cfg, &style, scfg, "tile", &url, now, opts)?;
                return Ok(response(
                    bytes,
                    mtime,
                    "application/x-protobuf",
                    cache_ttl(scfg, "tile"),
                ));
            }
        }
    }

    // sprites/{style}/{b64}(@[2-4]x)?.(json|png)
    if segs.len() == 3 && segs[0] == "sprites" && !segs[1].is_empty() {
        if let Some((stem, scale_suffix, ext)) = parse_sprite_filename(segs[2]) {
            let style = rawurldecode(segs[1]);
            let base_url = decode_b64_url(stem)?;
            let scfg = style_cfg(cfg, &style)?;
            let (bytes, mtime) = fetch_with_cache_opts(
                cfg,
                &style,
                scfg,
                "sprite",
                &format!("{base_url}{scale_suffix}.{ext}"),
                now,
                opts,
            )?;
            let mime = if ext == "png" {
                "image/png"
            } else {
                "application/json"
            };
            return Ok(response(bytes, mtime, mime, cache_ttl(scfg, "sprite")));
        }
    }

    // glyphs/{style}/{b64}/{fontstack…}/{range}.pbf
    if segs.len() >= 5 && segs[0] == "glyphs" && !segs[1].is_empty() && b64_segment(segs[2]) {
        let last = segs[segs.len() - 1];
        let fontstack_raw = segs[3..segs.len() - 1].join("/");
        if last.len() > 4 && last.ends_with(".pbf") && !fontstack_raw.is_empty() {
            let style = rawurldecode(segs[1]);
            let template = decode_b64_url(segs[2])?;
            let fontstack = rawurldecode(&fontstack_raw);
            let range = rawurldecode(&last[..last.len() - 4]);
            let scfg = style_cfg(cfg, &style)?;

            if let Some((bytes, mtime)) = try_read_local_glyph(scfg, &fontstack, &range)? {
                return Ok(response(
                    bytes,
                    mtime,
                    "application/x-protobuf",
                    cache_ttl(scfg, "glyph"),
                ));
            }

            let mut candidate_urls = Vec::new();
            for candidate_fontstack in resolve_glyph_fontstack_candidates(scfg, &fontstack)? {
                let url = if template.starts_with("file://") {
                    template
                        .replace("{fontstack}", &candidate_fontstack)
                        .replace("{range}", &range)
                } else {
                    template
                        .replace("{fontstack}", &rawurlencode(&candidate_fontstack))
                        .replace("{range}", &rawurlencode(&range))
                };
                assert_allowed_upstream_url(scfg, &url)?;
                candidate_urls.push(url);
            }

            let (bytes, mtime) = fetch_first_with_cache_opts(
                cfg,
                &style,
                scfg,
                "glyph",
                &candidate_urls,
                now,
                opts,
            )?;
            return Ok(response(
                bytes,
                mtime,
                "application/x-protobuf",
                cache_ttl(scfg, "glyph"),
            ));
        }
    }

    // fonts/{style}/{family}/{weight}(-italic)?.css
    static FONT_CSS_RE: OnceLock<Regex> = OnceLock::new();
    let font_css_re = FONT_CSS_RE.get_or_init(|| {
        Regex::new(r"^fonts/([^/]+)/([a-z0-9-]+)/([1-9]00)(-italic)?\.css\z").unwrap()
    });
    if let Some(caps) = font_css_re.captures(&route) {
        let style_name = rawurldecode(&caps[1]);
        let scfg = style_cfg(cfg, &style_name)?;
        let family = &caps[2];
        let variant = format!(
            "{}{}",
            &caps[3],
            caps.get(4).map(|m| m.as_str()).unwrap_or("")
        );
        let font = fonts::configuration(scfg, family, &variant)?;
        let (css, mtime) = if let Some(font) = font {
            let url = format!("{}/{}.css", fonts::base_url(family, &font), font.variant);
            let (bytes, mtime) =
                fetch_with_cache_opts(cfg, &style_name, scfg, "font-css", &url, now, opts)?;
            let raw_css = String::from_utf8_lossy(&bytes);
            let pub_path = public_url(
                cfg,
                &format!("fonts/{}/{family}", rawurlencode(&style_name)),
            );
            let rewritten = fonts::rewrite_css(&raw_css, family, &variant, &font, &pub_path)?;
            (rewritten, mtime)
        } else {
            // Unknown faces deliberately fall back locally, never to the client's default CDN.
            (String::new(), None)
        };
        return Ok(response(
            css.into_bytes(),
            mtime,
            "text/css",
            cache_ttl(scfg, "font-css"),
        ));
    }

    // fonts/{style}/{family}/{subset}-{weight}-(normal|italic).woff2
    static FONT_WOFF2_RE: OnceLock<Regex> = OnceLock::new();
    let font_woff2_re = FONT_WOFF2_RE.get_or_init(|| {
        Regex::new(r"^fonts/([^/]+)/([a-z0-9-]+)/([a-z-]+)-([1-9]00)-(normal|italic)\.woff2\z")
            .unwrap()
    });
    if let Some(caps) = font_woff2_re.captures(&route) {
        let style_name = rawurldecode(&caps[1]);
        let scfg = style_cfg(cfg, &style_name)?;
        let family = &caps[2];
        let subset = &caps[3];
        let weight = &caps[4];
        let font_style = &caps[5];
        let variant = if font_style == "italic" {
            format!("{weight}-italic")
        } else {
            weight.to_string()
        };
        let font = fonts::configuration(scfg, family, &variant)?;
        let Some(font) = font else {
            return Err(ProxyError::user("Font face is not configured"));
        };
        if !font.subsets.iter().any(|s| s == subset) {
            return Err(ProxyError::user("Font face is not configured"));
        }
        let upstream_weight = &font.variant[..3.min(font.variant.len())];
        let upstream_style = if font.variant.ends_with("-italic") {
            "italic"
        } else {
            "normal"
        };
        let url = format!(
            "{}/files/{family}-{subset}-{upstream_weight}-{upstream_style}.woff2",
            fonts::base_url(family, &font)
        );
        let (bytes, mtime) =
            fetch_with_cache_opts(cfg, &style_name, scfg, "font", &url, now, opts)?;
        return Ok(response(
            bytes,
            mtime,
            "font/woff2",
            cache_ttl(scfg, "font"),
        ));
    }

    Err(ProxyError::user("Unsupported map asset route"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn url_resolution_matches_php() {
        assert_eq!(
            resolve_url("../tiles/{z}/{x}/{y}.pbf", "file:///srv/a/styles/city.json").unwrap(),
            "file:///srv/a/tiles/{z}/{x}/{y}.pbf"
        );
        assert_eq!(
            resolve_url(
                "/vector/{z}.pbf?k=1",
                "https://tiles.example.test:8443/styles/x.json"
            )
            .unwrap(),
            "https://tiles.example.test:8443/vector/{z}.pbf?k=1"
        );
        assert_eq!(
            resolve_url("https://other/x", "file:///a").unwrap(),
            "https://other/x"
        );
        assert_eq!(normalize_path("/a/./b/../c//d"), "/a/c/d");
    }

    #[test]
    fn allow_list_and_file_dot_segments() {
        let scfg = json!({
            "allowedSchemes": ["file", "https"],
            "allowedHosts": ["tiles.example.test"],
            "allowedPathPrefixes": ["/srv/assets/", "/vector/"]
        });
        let scfg = scfg.as_object().unwrap();
        assert!(assert_allowed_upstream_url(scfg, "file:///srv/assets/tiles/1/2/3.pbf").is_ok());
        assert!(
            assert_allowed_upstream_url(scfg, "https://tiles.example.test/vector/1.pbf").is_ok()
        );
        assert!(assert_allowed_upstream_url(scfg, "https://evil.test/vector/1.pbf").is_err());
        assert!(
            assert_allowed_upstream_url(scfg, "http://tiles.example.test/vector/1.pbf").is_err()
        );
        assert!(
            assert_allowed_upstream_url(scfg, "file:///srv/assets/fonts/../../../etc/x.pbf")
                .is_err()
        );
        assert!(assert_allowed_upstream_url(scfg, "file:///etc/passwd").is_err());
        let default_https_only = json!({"allowedPathPrefixes": ["/"]});
        assert!(
            assert_allowed_upstream_url(default_https_only.as_object().unwrap(), "file:///x")
                .is_err()
        );
    }

    #[test]
    fn proxy_routing_matches_proxy_test() {
        let cfg = ProxyConfig::from_value(json!({
            "mapAssetBasePath": "/map-assets",
            "styles": {"city-default": []},
            "ops": [{"cacheServerName": "base"}],
            "cacheServerPath": "/c"
        }))
        .unwrap();
        assert!(is_mapbox_asset_request(
            &cfg,
            "/map-assets/styles/city-default.json"
        ));
        assert!(is_mapbox_asset_request(
            &cfg,
            "/map-assets/tiles/city-default/source/0/0/0/0.pbf"
        ));
        assert!(is_mapbox_asset_request(
            &cfg,
            "/map-assets/fonts/city-default/ubuntu/400.css"
        ));
        assert!(!is_mapbox_asset_request(&cfg, "/tiles?x=0&y=0&z=0"));
        assert!(!is_mapbox_asset_request(
            &cfg,
            "/other/styles/city-default.json"
        ));
        let alias = ProxyConfig::from_value(json!({
            "publicBasePath": "/map-assets",
            "styles": {"city-default": []}
        }))
        .unwrap();
        assert!(is_mapbox_asset_request(
            &alias,
            "/map-assets/styles/city-default.json"
        ));
        let nobase = ProxyConfig::from_value(json!({"styles": {"city-default": []}})).unwrap();
        assert!(is_mapbox_asset_request(
            &nobase,
            "/styles/city-default.json"
        ));
        assert!(!is_mapbox_asset_request(&nobase, "/health"));
    }
}
