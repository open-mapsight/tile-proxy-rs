//! Port of `Base::handleTileRequest()` with two locking modes.
//!
//! **`Locked` (default, PHP-equivalent).** Every request — warm hits included —
//! takes the per-tile `flock()` on `{y}-.metadata`, runs the pipeline (which
//! reads the metadata JSON and stats/reads the cache step files), saves
//! metadata if dirty and `touch()`es the metadata file (the access time the
//! `CachePruner` documentation refers to), then releases the lock.
//!
//! **`LockFree` (`--no-atime-lock`).** The same pipeline runs in read-only
//! mode without the lock and without the `touch()`. If anything would need a
//! write (stale/missing tile → upstream fetch, checkpoint, metadata update) the
//! request transparently re-runs on the locked path, so cache *writes* keep
//! PHP's mutual exclusion and only the warm-hit bookkeeping is skipped.

use crate::budget::UpstreamBudget;
use crate::config::ProxyConfig;
use crate::error::{ProxyError, ProxyResult};
use crate::http::{not_modified_since, weak_etag, TileResponse};
use crate::lock::{self, FileLock};
use crate::metadata::{Metadata, Scope};
use crate::php;
use crate::pipeline::{run_pipeline, FetchGate, ReqArgs, RunCtx, TileResult};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    Locked,
    LockFree,
}

impl LockMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            LockMode::Locked => "locked",
            LockMode::LockFree => "lockfree",
        }
    }
}

#[derive(Debug, Default)]
pub struct TileStats {
    pub requests: AtomicU64,
    pub locked_runs: AtomicU64,
    pub lockfree_hits: AtomicU64,
    pub lockfree_fallbacks: AtomicU64,
    pub touches: AtomicU64,
    pub upstream_fetches: AtomicU64,
}

#[derive(Debug)]
pub struct TileService {
    pub cfg: ProxyConfig,
    pub mode: LockMode,
    pub allow_rust_ops: bool,
    pub allow_loopback_upstream: bool,
    pub stats: TileStats,
    /// Rust-only `upstreamBudget`, shared by every request of this process.
    pub budget: Option<Arc<UpstreamBudget>>,
}

/// Raster coordinates must be plain decimal integers. PHP interpolates
/// `$_GET['x'|'y'|'z']` into the cache path unvalidated (so `y=../../x`
/// escapes `cacheServerPath`); we reject anything else with a 400.
pub fn is_tile_coordinate(s: &str) -> bool {
    !s.is_empty() && s.len() <= 10 && s.bytes().all(|b| b.is_ascii_digit())
}

/// `Base::getReqArgs()` (+ coordinate hardening).
pub fn get_req_args(cfg: &ProxyConfig, query: &[(String, String)]) -> ProxyResult<ReqArgs> {
    let mut prefix: Option<String> = cfg.default_prefix.clone();
    if let Some(arg) = &cfg.prefix_arg_name {
        if let Some(value) = php::query_get(query, arg).filter(|v| !(v.is_empty() || *v == "0")) {
            let allowed = cfg.allowed_prefixes.as_ref().ok_or_else(|| {
                ProxyError::runtime("prefixArgName is defined, but allowedPrefixes is not")
            })?;
            if !allowed.iter().any(|p| p.as_str() == Some(value)) {
                return Err(ProxyError::user(format!("Prefix \"{value}\" not allowed")));
            }
            prefix = Some(value.to_string());
        }
    }
    let get = |k: &str| -> ProxyResult<String> {
        let v = php::query_get(query, k).unwrap_or("");
        if !is_tile_coordinate(v) {
            return Err(ProxyError::user(format!("Invalid tile coordinate \"{k}\"")));
        }
        Ok(v.to_string())
    };
    Ok(ReqArgs {
        x: get("x")?,
        y: get("y")?,
        z: get("z")?,
        prefix,
    })
}

/// `Base::getCachePath()`
pub fn get_cache_path(cfg: &ProxyConfig, args: &ReqArgs) -> String {
    let mut path = cfg.cache_server_path.clone().unwrap_or_default();
    if let Some(p) = &args.prefix {
        path.push('/');
        path.push_str(p);
    }
    path.push('/');
    path.push_str(&args.z);
    path.push('/');
    path.push_str(&args.x);
    path.push('/');
    path.push_str(&args.y);
    path
}

pub fn metadata_path(cache_path: &str) -> String {
    format!("{cache_path}-.metadata")
}

/// `Base::buildTileResponse()`
pub fn build_tile_response(res: &mut TileResult, if_modified_since: Option<&str>) -> TileResponse {
    let Some(data) = res.take_data() else {
        return TileResponse::not_found();
    };
    let mtime = res.get_cache_mtime();
    let not_modified = not_modified_since(mtime, if_modified_since);
    let etag = mtime.map(|m| weak_etag(m, data.len()));
    TileResponse {
        body: if not_modified { None } else { Some(data) },
        mime_type: res.mime_type.clone(),
        cache_browser_ttl: res.cache_browser_ttl,
        cache_mtime: mtime,
        not_modified,
        etag,
    }
}

impl TileService {
    pub fn new(cfg: ProxyConfig, mode: LockMode) -> Self {
        let budget = cfg.upstream_budget.clone().map(|b| {
            let cache_dir = cfg.cache_server_path.as_ref().map(PathBuf::from);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            Arc::new(UpstreamBudget::new(b, cache_dir, now))
        });
        TileService {
            cfg,
            mode,
            allow_rust_ops: false,
            allow_loopback_upstream: false,
            stats: TileStats::default(),
            budget,
        }
    }

    fn ops(&self) -> Vec<&Value> {
        self.cfg.ops()
    }

    fn ctx(&self, now: i64, read_only: bool, head: bool) -> RunCtx {
        let mut c = RunCtx::new(now);
        c.read_only = read_only;
        c.fetch_gate = match (&self.budget, head) {
            (_, true) => FetchGate::Closed,
            (Some(b), false) => FetchGate::Budget(Arc::clone(b)),
            (None, false) => FetchGate::Open,
        };
        c.allow_rust_ops = self.allow_rust_ops;
        c.allow_loopback_upstream = self.allow_loopback_upstream;
        c.log_errors = self.cfg.log_errors;
        c.upstream_http = self.cfg.upstream_http().cloned();
        c
    }

    pub fn handle(
        &self,
        query: &[(String, String)],
        if_modified_since: Option<&str>,
        now: i64,
    ) -> ProxyResult<TileResponse> {
        self.handle_request(query, if_modified_since, now, false)
    }

    /// [`Self::handle`] for GET (`head == false`) or HEAD. HEAD never fetches
    /// upstream: it answers from the cache, expired or not, or with `404`.
    pub fn handle_request(
        &self,
        query: &[(String, String)],
        if_modified_since: Option<&str>,
        now: i64,
        head: bool,
    ) -> ProxyResult<TileResponse> {
        self.stats.requests.fetch_add(1, Ordering::Relaxed);
        let args = get_req_args(&self.cfg, query)?;
        if let Some(access) = &self.cfg.raster_access {
            // Coordinates are validated decimal strings of at most 10 digits.
            let n = |s: &str| s.parse::<i64>().unwrap_or(i64::MAX);
            if !access.allows(n(&args.z), n(&args.x), n(&args.y)) {
                return Err(ProxyError::NotFound);
            }
        }
        let cache_path = get_cache_path(&self.cfg, &args);
        let never_cached = || !Path::new(&metadata_path(&cache_path)).exists();
        if (head || self.budget.is_some()) && never_cached() {
            // Never cached (the lock file comes first). Refuse what would be refused
            // anyway before taking the lock creates the lock file and directories.
            if head {
                return Err(ProxyError::NotFound);
            }
            if let Some(Err(denied)) = self.budget.as_ref().map(|b| b.check(now as f64)) {
                // A concurrent request may have just spent the last token on this
                // very tile. It took the lock first, so wait for its result.
                if never_cached() {
                    return Err(ProxyError::TooManyRequests {
                        retry_after: denied.retry_after(),
                    });
                }
            }
        }
        if self.mode == LockMode::LockFree {
            match self.handle_lock_free(&args, &cache_path, if_modified_since, now) {
                Ok(resp) => {
                    self.stats.lockfree_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(resp);
                }
                Err(_) => {
                    self.stats
                        .lockfree_fallbacks
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        self.handle_locked_request(&args, &cache_path, if_modified_since, now, head)
    }

    /// PHP-equivalent path.
    pub fn handle_locked(
        &self,
        args: &ReqArgs,
        cache_path: &str,
        ims: Option<&str>,
        now: i64,
    ) -> ProxyResult<TileResponse> {
        self.handle_locked_request(args, cache_path, ims, now, false)
    }

    fn handle_locked_request(
        &self,
        args: &ReqArgs,
        cache_path: &str,
        ims: Option<&str>,
        now: i64,
        head: bool,
    ) -> ProxyResult<TileResponse> {
        self.stats.locked_runs.fetch_add(1, Ordering::Relaxed);
        let meta_path = metadata_path(cache_path);
        let lock = FileLock::acquire(Path::new(&meta_path), self.cfg.cache_lock_timeout, true)
            .map_err(|e| ProxyError::runtime(e.to_string()))?;
        if lock.is_none() {
            if self.cfg.yolo_on_lock_timeout {
                eprintln!("Yoloed lock for \"{meta_path}\"");
            } else {
                return Err(ProxyError::runtime(format!("Can not lock \"{meta_path}\"")));
            }
        }
        let mut meta = Metadata::new(&meta_path);
        let mut ctx = self.ctx(now, false, head);
        let ops = self.ops();
        let mut meta_saved = false;
        let result = (|| {
            let mut res =
                run_pipeline(&ops, args, cache_path, &Scope::root(), &mut meta, &mut ctx)?;
            if let Some(f) = res.failure.take() {
                return Err(f);
            }
            res.checkpoint_cache(&ctx)?;
            meta.save()
                .map_err(|e| ProxyError::runtime(e.to_string()))?;
            meta_saved = true;
            lock::touch(Path::new(&meta_path)).map_err(|_| {
                ProxyError::runtime(format!(
                    "Could not update cache access time \"{meta_path}\""
                ))
            })?;
            self.stats.touches.fetch_add(1, Ordering::Relaxed);
            Ok(build_tile_response(&mut res, ims))
        })();
        if !meta_saved && meta.is_dirty() {
            // Keep failure cooldowns recorded before the request failed (tile-proxy 2.8.0).
            let _ = meta.save();
        }
        self.stats
            .upstream_fetches
            .fetch_add(ctx.fetches as u64, Ordering::Relaxed);
        drop(lock); // released on success and on failure, like `finally`
        result
    }

    /// Optimistic read-only path (no flock, no touch).
    pub fn handle_lock_free(
        &self,
        args: &ReqArgs,
        cache_path: &str,
        ims: Option<&str>,
        now: i64,
    ) -> ProxyResult<TileResponse> {
        let mut meta = Metadata::new(metadata_path(cache_path));
        let mut ctx = self.ctx(now, true, false);
        let ops = self.ops();
        let mut res = run_pipeline(&ops, args, cache_path, &Scope::root(), &mut meta, &mut ctx)?;
        if res.failure.is_some() || meta.is_dirty() {
            return Err(ProxyError::NeedsLock);
        }
        res.checkpoint_cache(&ctx)?;
        Ok(build_tile_response(&mut res, ims))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(json: &str) -> ProxyConfig {
        ProxyConfig::from_jsonc(json).unwrap()
    }

    #[test]
    fn req_args_and_cache_path() {
        let c = cfg(
            r#"{"cacheServerPath": "/c", "defaultPrefix": "default", "prefixArgName": "prefix",
                       "allowedPrefixes": ["default", "style-a"], "ops": [{}]}"#,
        );
        let q = php::parse_query("x=0&y=0&z=1&prefix=style-a");
        let a = get_req_args(&c, &q).unwrap();
        assert_eq!(get_cache_path(&c, &a), "/c/style-a/1/0/0");
        let a = get_req_args(&c, &php::parse_query("x=0&y=0&z=1")).unwrap();
        assert_eq!(a.prefix.as_deref(), Some("default"));
        let a = get_req_args(&c, &php::parse_query("x=0&y=0&z=1&prefix=0")).unwrap();
        assert_eq!(
            a.prefix.as_deref(),
            Some("default"),
            "PHP empty('0') falls back to defaultPrefix"
        );
        assert_eq!(
            get_req_args(&c, &php::parse_query("x=0&y=0&z=1&prefix=unknown")).unwrap_err(),
            ProxyError::user("Prefix \"unknown\" not allowed")
        );
    }

    #[test]
    fn prefix_arg_without_allowed_prefixes_is_a_500() {
        let c = cfg(r#"{"cacheServerPath": "/c", "prefixArgName": "prefix", "ops": [{}]}"#);
        let e = get_req_args(&c, &php::parse_query("x=0&y=0&z=1&prefix=a")).unwrap_err();
        assert_eq!(e.status(), 500);
    }

    #[test]
    fn traversal_coordinates_are_rejected() {
        let c = cfg(r#"{"cacheServerPath": "/c", "ops": [{}]}"#);
        for q in [
            "z=0&x=0&y=../../../etc/passwd",
            "z=0&x=..%2F..&y=0",
            "z=0&x=0",
            "z=0&x=0&y=",
            "z=-1&x=0&y=0",
            "z=0&x=0&y=0%00",
            "z=0&x=0&y=12345678901",
            "z=0&x[]=0&y=0",
        ] {
            let e = get_req_args(&c, &php::parse_query(q)).unwrap_err();
            assert_eq!(e.status(), 400, "{q}");
        }
    }
}
