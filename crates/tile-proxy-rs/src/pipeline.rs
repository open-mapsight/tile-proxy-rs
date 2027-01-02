//! Port of `Result.php`, `Processor.php` and the op handlers' cache semantics.
//!
//! On-disk layout produced/consumed (identical to PHP):
//!
//! ```text
//! {cacheServerPath}[/{prefix}]/{z}/{x}/{y}-.metadata            lock + metadata JSON
//! {cacheServerPath}[/{prefix}]/{z}/{x}/{y}-{srcName}-{step}     checkpointed tile bytes
//! ```
//!
//! `step` counts checkpoints of the *first* op's `cacheServerName`: one per
//! `merge` plus the final one in `Base`. A warm read therefore loads
//! `-{name}-{N-1}`, while `Last-Modified` comes from the freshness check on
//! `-{name}-0` performed by `SrcOp` (exactly as PHP caches `cacheMTime`).

use crate::budget::UpstreamBudget;
use crate::error::{ProxyError, ProxyResult};
use crate::metadata::{Metadata, Scope};
use crate::mime;
use crate::php;
use crate::raster::gd::{copy_blend, GdImage};
use crate::raster::ops::{is_rust_extension, RasterOp, PHP_OPS};
use crate::upstream::{self, FetchOptions, UpstreamHttpConfig};
use crate::wms;
use serde_json::{Map, Value};
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Whether a raster source may contact its upstream when the cache cannot serve.
#[derive(Debug, Clone, Default)]
pub enum FetchGate {
    /// PHP behaviour: fetch whenever the cache entry is missing or expired.
    #[default]
    Open,
    /// `upstreamBudget`: charge each fetch; when spent, serve the expired
    /// copy with `staleBrowserTtl`, or `429` without one.
    Budget(Arc<UpstreamBudget>),
    /// HEAD: never fetch; serve whatever is cached, `404` when nothing is.
    Closed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReqArgs {
    pub x: String,
    pub y: String,
    pub z: String,
    pub prefix: Option<String>,
}

/// Per-request execution context.
#[derive(Debug, Clone)]
pub struct RunCtx {
    /// `time()` for this request.
    pub now: i64,
    /// Lock-free fast path: abort with [`ProxyError::NeedsLock`] instead of
    /// fetching upstream or writing a checkpoint.
    pub read_only: bool,
    /// Accept the Rust-only pixel ops (`tint`, `recolor`, …). PHP rejects them.
    pub allow_rust_ops: bool,
    /// Root `upstreamHttp` configuration forwarded to `SrcOp` and `MergeOp`.
    pub upstream_http: Option<Value>,
    /// Allow HTTP(S) fetches to loopback addresses (`127.0.0.1` / `::1`).
    pub allow_loopback_upstream: bool,
    /// Emit upstream fetch warnings to stderr.
    pub log_errors: bool,
    /// Number of upstream fetch attempts (tests assert warm hits do none).
    pub fetches: u32,
    /// Rust-only fetch policy (`upstreamBudget`, HEAD requests).
    pub fetch_gate: FetchGate,
}

impl RunCtx {
    pub fn new(now: i64) -> Self {
        RunCtx {
            now,
            read_only: false,
            allow_rust_ops: false,
            upstream_http: None,
            allow_loopback_upstream: false,
            log_errors: false,
            fetches: 0,
            fetch_gate: FetchGate::Open,
        }
    }
}

#[derive(Debug)]
pub struct TileResult {
    pub cache_browser_ttl: Option<i64>,
    pub mime_type: Option<String>,
    pub cache_mtime: Option<i64>,
    pub failure: Option<ProxyError>,
    data: Option<Vec<u8>>,
    cache_step: i64,
    pub req: ReqArgs,
    cache_path: String,
    cache_name: String,
    pub scope: Scope,
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write a cache file. PHP uses `file_put_contents()` (truncate + write); we
/// write a sibling temp file and `rename()` so lock-free readers never observe
/// a torn tile. The final path, bytes and mtime semantics are unchanged.
pub fn write_cache_file(path: &str, data: &[u8]) -> ProxyResult<()> {
    let p = std::path::Path::new(path);
    if let Some(dir) = p.parent() {
        crate::lock::mkdirp(dir).map_err(|e| ProxyError::runtime(e.to_string()))?;
    }
    let tmp = format!(
        "{path}.tmp-{}-{}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let fail = || ProxyError::runtime(format!("Could not write to file \"{path}\""));
    std::fs::write(&tmp, data).map_err(|_| fail())?;
    std::fs::rename(&tmp, path).map_err(|_| {
        let _ = std::fs::remove_file(&tmp);
        fail()
    })
}

pub fn file_mtime(path: &str) -> Option<i64> {
    std::fs::metadata(path).ok().map(|m| m.mtime())
}

impl TileResult {
    pub fn new(req: ReqArgs, cache_path: &str, cache_name: &str, scope: Scope) -> Self {
        TileResult {
            cache_browser_ttl: None,
            mime_type: None,
            cache_mtime: None,
            failure: None,
            data: None,
            cache_step: 0,
            req,
            cache_path: cache_path.to_string(),
            cache_name: cache_name.to_string(),
            scope,
        }
    }

    pub fn step_path(&self, step: i64) -> String {
        format!("{}-{}-{}", self.cache_path, self.cache_name, step)
    }

    pub fn cache_step(&self) -> i64 {
        self.cache_step
    }

    /// `Result::getCacheMTime()` (a `null` result is not memoised, like PHP).
    pub fn get_cache_mtime(&mut self) -> Option<i64> {
        if self.cache_mtime.is_some() {
            return self.cache_mtime;
        }
        self.cache_mtime = file_mtime(&self.step_path(self.cache_step));
        self.cache_mtime
    }

    /// `Result::getData()`
    pub fn get_data(&mut self) -> Option<&Vec<u8>> {
        if self.data.is_none() {
            self.force_load_from_cache();
        }
        self.data.as_ref()
    }

    pub fn take_data(&mut self) -> Option<Vec<u8>> {
        if self.data.is_none() {
            self.force_load_from_cache();
        }
        self.data.take()
    }

    pub fn set_data(&mut self, data: Vec<u8>) {
        self.data = Some(data);
    }

    /// `Result::forceLoadFromCache()`
    pub fn force_load_from_cache(&mut self) {
        self.data = std::fs::read(self.step_path(self.cache_step - 1)).ok();
    }

    /// `Result::checkpointCache()`
    pub fn checkpoint_cache(&mut self, ctx: &RunCtx) -> ProxyResult<()> {
        if let Some(data) = &self.data {
            if ctx.read_only {
                return Err(ProxyError::NeedsLock);
            }
            let path = self.step_path(self.cache_step);
            write_cache_file(&path, data)?;
            self.cache_mtime = Some(file_mtime(&path).unwrap_or(ctx.now));
        }
        self.cache_step += 1;
        Ok(())
    }

    /// `Result::isFromCache()`
    pub fn is_from_cache(&self) -> bool {
        self.data.is_none()
    }

    pub fn cache_path(&self) -> &str {
        &self.cache_path
    }
}

fn opt_int(v: Option<&Value>) -> Option<i64> {
    match v {
        None | Some(Value::Null) => None,
        Some(v) => Some(php::to_int(v)),
    }
}

fn assert_image_mime(mime: Option<&str>) -> ProxyResult<()> {
    match mime {
        Some(m) if mime::is_supported_image(m) => Ok(()),
        Some(m) => Err(ProxyError::runtime(format!(
            "Unsupported image mime type: \"{m}\""
        ))),
        None => Err(ProxyError::runtime("Unsupported image mime type: \"\"")),
    }
}

fn decode_for_ops(res: &mut TileResult) -> ProxyResult<GdImage> {
    let mime = res.mime_type.clone();
    assert_image_mime(mime.as_deref())?;
    let data = res
        .get_data()
        .ok_or_else(|| ProxyError::runtime("No image data"))?;
    if !crate::raster::png::is_png(data) {
        return Err(ProxyError::runtime(format!(
            "tile-proxy-rs decodes PNG input only (declared {})",
            mime.unwrap_or_default()
        )));
    }
    GdImage::from_png(data).map_err(|e| ProxyError::runtime(e.to_string()))
}

/// `Processor::filterOpsByPrefix()`
pub fn filter_ops_by_prefix(
    ops: &[&Value],
    prefix: Option<&str>,
) -> ProxyResult<Vec<Map<String, Value>>> {
    let mut out = Vec::new();
    for op in ops {
        let mut cfg = match op {
            Value::Object(m) => m.clone(),
            _ => {
                return Err(ProxyError::runtime(
                    "Operation configuration must be an object",
                ))
            }
        };
        if let Some(prefixes) = cfg.get("prefixes").filter(|v| !v.is_null()) {
            let list = php::array_values(prefixes)
                .ok_or_else(|| ProxyError::runtime("`prefixes` must be an array"))?;
            let Some(prefix) = prefix else { continue };
            if list.iter().any(|p| !p.is_string()) {
                return Err(ProxyError::runtime("`prefixes` entries must be strings"));
            }
            if !list.iter().any(|p| p.as_str() == Some(prefix)) {
                continue;
            }
        }
        cfg.remove("prefixes");
        out.push(cfg);
    }
    Ok(out)
}

fn op_name(cfg: &Map<String, Value>) -> ProxyResult<String> {
    match cfg.get("op") {
        Some(Value::String(s)) => Ok(s.clone()),
        _ => Err(ProxyError::runtime("Operation is missing `op`")),
    }
}

/// `Processor::run()`
pub fn run_pipeline(
    ops: &[&Value],
    req: &ReqArgs,
    cache_path: &str,
    parent_scope: &Scope,
    meta: &mut Metadata,
    ctx: &mut RunCtx,
) -> ProxyResult<TileResult> {
    let ops = filter_ops_by_prefix(ops, req.prefix.as_deref())?;
    if ops.is_empty() {
        return Err(ProxyError::runtime("No ops configured"));
    }
    // Handlers are constructed last → first, before the source runs.
    for cfg in ops.iter().skip(1).rev() {
        let name = op_name(cfg)?;
        let known =
            PHP_OPS.contains(&name.as_str()) || (ctx.allow_rust_ops && is_rust_extension(&name));
        if !known {
            return Err(ProxyError::runtime(format!("No op handler for `{name}`")));
        }
    }
    let first = &ops[0];
    let name = match first.get("cacheServerName") {
        None | Some(Value::Null) => {
            return Err(ProxyError::runtime(
                "Missing `cacheServerName` in operation configuration",
            ))
        }
        Some(v) => php::to_string(v),
    };
    let mut res = TileResult::new(req.clone(), cache_path, &name, parent_scope.child(&name));

    let outcome = (|| -> ProxyResult<()> {
        src_op(first, &mut res, meta, ctx)?;
        for cfg in ops.iter().skip(1) {
            run_op(cfg, &mut res, meta, ctx)?;
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => Ok(res),
        Err(ProxyError::NeedsLock) => Err(ProxyError::NeedsLock),
        Err(e) => {
            res.failure = Some(e);
            Ok(res)
        }
    }
}

/// Client errors treated as temporary failures (`SrcOp::TEMPORARY_CLIENT_ERRORS`).
const TEMPORARY_CLIENT_ERRORS: &[u16] = &[408, 425, 429];

fn min_browser_ttl(current: Option<i64>, fail_ttl: i64) -> Option<i64> {
    current.map(|c| c.min(fail_ttl))
}

/// `SrcOp::__invoke()`
fn src_op(
    cfg: &Map<String, Value>,
    res: &mut TileResult,
    meta: &mut Metadata,
    ctx: &mut RunCtx,
) -> ProxyResult<()> {
    res.mime_type = cfg
        .get("mimeType")
        .filter(|v| !v.is_null())
        .map(php::to_string);
    res.cache_browser_ttl = opt_int(cfg.get("cacheBrowserTtl"));
    let now = ctx.now;

    let invalidate = 'check: {
        if let Some(t) = res.scope.get_int(meta, "last4xx") {
            let ttl = opt_int(cfg.get("cacheServer4xxTtl")).unwrap_or(3600);
            if now - ttl < t {
                break 'check false; // retry cooldown after a 4xx
            }
        }
        if let Some(t) = res.scope.get_int(meta, "last5xx") {
            let ttl = opt_int(cfg.get("cacheServer5xxTtl")).unwrap_or(300);
            if now - ttl < t {
                let fail_ttl = opt_int(cfg.get("cacheBrowserTtlFail")).unwrap_or(300);
                res.cache_browser_ttl = min_browser_ttl(res.cache_browser_ttl, fail_ttl);
                break 'check false;
            }
        }
        let Some(mtime) = res.get_cache_mtime() else {
            break 'check true;
        };
        let age = now - mtime;
        match opt_int(cfg.get("cacheServerTtl")) {
            Some(ttl) => ttl < age,
            // PHP 8: `null < $age` compares as bools → true unless the age is 0.
            None => age != 0,
        }
    };

    if invalidate {
        if ctx.read_only {
            return Err(ProxyError::NeedsLock);
        }
        if let Some(refused) = gate_refusal(ctx) {
            if res.get_cache_mtime().is_none() {
                return Err(refused);
            }
            // Expired copy instead of a hole in the map; revisit once budget recovers.
            if let FetchGate::Budget(b) = &ctx.fetch_gate {
                b.stats.stale_served.fetch_add(1, Ordering::Relaxed);
                let ttl = b.cfg.stale_browser_ttl;
                res.cache_browser_ttl = Some(res.cache_browser_ttl.map_or(ttl, |c| c.min(ttl)));
            }
            return Ok(());
        }
        ctx.fetches += 1;
        let url = src_url(cfg, res)?;
        let mime_type = cfg.get("mimeType").and_then(|v| v.as_str());
        let http_val = cfg.get("upstreamHttp").or(ctx.upstream_http.as_ref());
        let mut http_cfg = UpstreamHttpConfig::from_value(http_val);
        if ctx.allow_loopback_upstream {
            http_cfg.allow_loopback = true;
        }
        let opts = FetchOptions {
            http: http_cfg,
            accept_mime_type: mime_type,
            expected_content_type: mime_type,
            alternate_content_types: &[],
            style_policy: None,
            log_warnings: ctx.log_errors,
        };
        let fetched = upstream::fetch_with_options(&url, &opts);
        let mut body = if fetched.is_success() {
            fetched.body
        } else {
            None
        };
        if let Some(ref bytes) = body {
            if mime_type.is_some_and(mime::is_supported_image) && !mime::is_decodable_image(bytes) {
                if ctx.log_errors {
                    eprintln!(
                        "tile-proxy-rs: Upstream image could not be decoded ({url}): mimeType={}",
                        mime_type.unwrap_or_default()
                    );
                }
                body = None;
            }
        }

        if let Some(bytes) = body {
            res.set_data(bytes);
        } else if matches!(
            fetched.status_code,
            Some(code) if (400..=499).contains(&code) && !TEMPORARY_CLIENT_ERRORS.contains(&code)
        ) {
            res.scope.set_int(meta, "last4xx", now);
        } else {
            // Temporary failure: 5xx, 408/425/429, transport error or timeout, unexpected
            // content type, empty or undecodable body. A stale cached copy is still served;
            // the source is retried after `cacheServer5xxTtl`.
            res.scope.set_int(meta, "last5xx", now);
            let fail_ttl = opt_int(cfg.get("cacheBrowserTtlFail")).unwrap_or(300);
            res.cache_browser_ttl = min_browser_ttl(res.cache_browser_ttl, fail_ttl);
        }
    }
    Ok(())
}

/// The error to answer with when the fetch gate refuses an upstream fetch.
fn gate_refusal(ctx: &RunCtx) -> Option<ProxyError> {
    match &ctx.fetch_gate {
        FetchGate::Open => None,
        FetchGate::Closed => Some(ProxyError::NotFound),
        FetchGate::Budget(b) => {
            b.try_spend(ctx.now as f64)
                .err()
                .map(|d| ProxyError::TooManyRequests {
                    retry_after: d.retry_after(),
                })
        }
    }
}

/// `SrcOp::getSrcUrl()`
pub fn src_url(cfg: &Map<String, Value>, res: &TileResult) -> ProxyResult<String> {
    if !php::is_empty(cfg.get("wms")) && cfg.get("wms").map(php::is_php_array).unwrap_or(false) {
        let mut wms_cfg = match cfg.get("wms") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        if wms_cfg.get("format").map(Value::is_null).unwrap_or(true) {
            if let Some(Value::String(mime)) = cfg.get("mimeType") {
                wms_cfg.insert("format".into(), Value::String(mime.clone()));
            }
        }
        return wms::from_config(&wms_cfg, &res.req);
    }
    if php::is_empty(cfg.get("urls")) {
        return Err(ProxyError::runtime("No urls configured"));
    }
    let urls = php::array_values(cfg.get("urls").unwrap()).unwrap_or_default();
    if urls.is_empty() {
        return Err(ProxyError::runtime("No urls configured"));
    }
    let url = php::to_string(urls[pseudo_random(urls.len())]);
    wms::expand_placeholders(&url, &res.req)
}

/// `array_rand()` stand-in: a cheap per-thread xorshift.
fn pseudo_random(n: usize) -> usize {
    use std::cell::Cell;
    thread_local!(static STATE: Cell<u64> = const { Cell::new(0) });
    if n <= 1 {
        return 0;
    }
    STATE.with(|s| {
        let mut x = s.get();
        if x == 0 {
            x = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1)
                ^ (std::process::id() as u64) << 32)
                | 1;
        }
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.set(x);
        (x % n as u64) as usize
    })
}

fn run_op(
    cfg: &Map<String, Value>,
    res: &mut TileResult,
    meta: &mut Metadata,
    ctx: &mut RunCtx,
) -> ProxyResult<()> {
    let name = op_name(cfg)?;
    let mut cfg = cfg.clone();
    cfg.remove("op");
    let cfg_value = Value::Object(cfg.clone());
    match name.as_str() {
        "merge" => merge_op(&cfg, res, meta, ctx),
        "encode" => {
            if !res.is_from_cache() {
                let target = match cfg.get("mimeType") {
                    Some(Value::String(s)) if !s.is_empty() => s.clone(),
                    _ => return Err(ProxyError::runtime("encode requires `mimeType`")),
                };
                if !mime::is_supported_image(&target) {
                    return Err(ProxyError::runtime(format!(
                        "Unsupported image mime type: \"{target}\""
                    )));
                }
                if target != "image/png" {
                    return Err(ProxyError::runtime(format!(
                        "tile-proxy-rs encodes image/png only (encode to {target} needs the PHP proxy)"
                    )));
                }
                let img = decode_for_ops(res)?;
                res.set_data(img.to_png());
                res.mime_type = Some(target);
            } else if let Some(Value::String(s)) = cfg.get("mimeType") {
                res.mime_type = Some(s.clone());
            }
            Ok(())
        }
        "imgOpt" => {
            // PHP runs spatie/image-optimizer binaries on a miss; we keep the
            // bytes as they are (warm reads are unaffected).
            if !res.is_from_cache() {
                assert_image_mime(res.mime_type.as_deref())?;
            }
            Ok(())
        }
        // colorKey / colorFilter / Rust extension pixel ops
        other => {
            if !res.is_from_cache() {
                let op = RasterOp::from_config(other, &cfg_value).map_err(ProxyError::Runtime)?;
                let mut img = decode_for_ops(res)?;
                op.apply(&mut img).map_err(ProxyError::Runtime)?;
                res.set_data(img.to_png());
            }
            res.mime_type = Some("image/png".into());
            Ok(())
        }
    }
}

/// `MergeOp::__invoke()`
fn merge_op(
    cfg: &Map<String, Value>,
    res: &mut TileResult,
    meta: &mut Metadata,
    ctx: &mut RunCtx,
) -> ProxyResult<()> {
    res.checkpoint_cache(ctx)?;
    assert_image_mime(res.mime_type.as_deref())?;
    let empty = Value::Array(vec![]);
    let sub_ops = php::array_values(cfg.get("ops").unwrap_or(&empty)).unwrap_or_default();
    let cache_path = res.cache_path.clone();
    let mut sub = run_pipeline(&sub_ops, &res.req, &cache_path, &res.scope, meta, ctx)?;
    if let Some(ref err) = sub.failure {
        if ctx.log_errors {
            let name = cfg
                .get("cacheServerName")
                .and_then(Value::as_str)
                .unwrap_or("");
            eprintln!("tile-proxy-rs: Merge source failed ({name}): {err}");
        }
        let fail_ttl = opt_int(cfg.get("cacheBrowserTtlFail")).unwrap_or(300);
        res.cache_browser_ttl = min_browser_ttl(res.cache_browser_ttl, fail_ttl);
        return Ok(());
    }
    sub.checkpoint_cache(ctx)?;
    assert_image_mime(sub.mime_type.as_deref())?;

    if (!res.is_from_cache() || !sub.is_from_cache())
        && res.get_data().is_some()
        && sub.get_data().is_some()
    {
        if ctx.read_only {
            return Err(ProxyError::NeedsLock);
        }
        let mut img = decode_for_ops(res)?;
        let sub_img = decode_for_ops(&mut sub)?;
        copy_blend(&mut img, &sub_img);
        if res.mime_type.as_deref() != Some("image/png") {
            return Err(ProxyError::runtime(
                "tile-proxy-rs re-encodes merged tiles as image/png only",
            ));
        }
        res.set_data(img.to_png());
    }
    // PHP min() with null: null sorts lowest.
    res.cache_browser_ttl = match (res.cache_browser_ttl, sub.cache_browser_ttl) {
        (Some(a), Some(b)) => Some(a.min(b)),
        _ => None,
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prefix_filtering_matches_php() {
        let ops = [
            json!({"cacheServerName": "a"}),
            json!({"op": "colorKey", "prefixes": ["ink"]}),
        ];
        let refs: Vec<&Value> = ops.iter().collect();
        assert_eq!(filter_ops_by_prefix(&refs, None).unwrap().len(), 1);
        assert_eq!(
            filter_ops_by_prefix(&refs, Some("default")).unwrap().len(),
            1
        );
        let with = filter_ops_by_prefix(&refs, Some("ink")).unwrap();
        assert_eq!(with.len(), 2);
        assert!(!with[1].contains_key("prefixes"));
        let bad = [json!({"op": "x", "prefixes": "ink"})];
        let refs: Vec<&Value> = bad.iter().collect();
        assert_eq!(
            filter_ops_by_prefix(&refs, Some("ink")).unwrap_err(),
            ProxyError::runtime("`prefixes` must be an array")
        );
    }
}
