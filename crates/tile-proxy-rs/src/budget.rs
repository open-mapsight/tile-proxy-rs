//! `upstreamBudget` (Rust-only, ignored by PHP): cap how often raster ops may
//! contact upstream servers, for public endpoints in front of services with a
//! usage policy (such as the OpenStreetMap tile servers).
//!
//! ```jsonc
//! "upstreamBudget": {
//!   "perSecond": 1,            // token refill rate
//!   "burst": 50,               // bucket size
//!   "perDay": 5000,            // optional cap per UTC day
//!   "minFreeBytes": 1073741824, // optional: refuse fetches when the cache filesystem is nearly full
//!   "stateFile": "/var/lib/tile-proxy/budget.json", // optional: keep the daily count across restarts
//!   "staleBrowserTtl": 3600    // browser TTL of an expired tile served because the budget is spent
//! }
//! ```
//!
//! The budget is charged only when a raster source actually needs an upstream
//! fetch (cold miss or expired entry), after the per-tile lock serialised
//! concurrent misses, so warm hits never consume it. When it is spent, an
//! expired cached copy is served with `staleBrowserTtl`; without a cached copy
//! the request gets `429` with `Retry-After`. One process owns a state file.

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub const DEFAULT_STALE_BROWSER_TTL: i64 = 3600;
const DAY: i64 = 86_400;
/// `Retry-After` while the cache filesystem is below `minFreeBytes`.
const LOW_DISK_RETRY_AFTER: u64 = 300;
/// A charge carries its request's start time, so it can lag behind the latest
/// charge by the time spent waiting for a tile lock. A larger gap means that
/// the clock was set back.
const MAX_REQUEST_LAG: f64 = 600.0;

#[derive(Debug, Clone, PartialEq)]
pub struct BudgetConfig {
    pub per_second: f64,
    pub burst: f64,
    pub per_day: Option<u64>,
    pub min_free_bytes: Option<u64>,
    pub state_file: Option<PathBuf>,
    pub stale_browser_ttl: i64,
}

fn positive(obj: &Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_f64() {
            Some(f) if f.is_finite() && f > 0.0 => Ok(Some(f)),
            _ => Err(format!("upstreamBudget.{key} must be a positive number")),
        },
    }
}

fn count(obj: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("upstreamBudget.{key} must be a non-negative integer")),
    }
}

impl BudgetConfig {
    /// Parse the root `upstreamBudget` object; `None` when it is absent.
    pub fn from_config(root: &Map<String, Value>) -> Result<Option<Self>, String> {
        let obj = match root.get("upstreamBudget") {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Object(o)) => o,
            Some(_) => return Err("upstreamBudget must be an object".into()),
        };
        let per_second =
            positive(obj, "perSecond")?.ok_or("upstreamBudget.perSecond is required")?;
        let burst = positive(obj, "burst")?.ok_or("upstreamBudget.burst is required")?;
        if burst < 1.0 {
            return Err("upstreamBudget.burst must be at least 1".into());
        }
        let stale_browser_ttl = match obj.get("staleBrowserTtl") {
            None | Some(Value::Null) => DEFAULT_STALE_BROWSER_TTL,
            Some(v) => v
                .as_i64()
                .filter(|t| *t >= 0)
                .ok_or("upstreamBudget.staleBrowserTtl must be a non-negative integer")?,
        };
        let state_file = match obj.get("stateFile") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() => Some(PathBuf::from(s)),
            Some(_) => return Err("upstreamBudget.stateFile must be a path".into()),
        };
        Ok(Some(BudgetConfig {
            per_second,
            burst,
            per_day: count(obj, "perDay")?,
            min_free_bytes: count(obj, "minFreeBytes")?,
            state_file,
            stale_browser_ttl,
        }))
    }
}

/// Why a fetch was refused; each carries the `Retry-After` seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denied {
    Rate(u64),
    Daily(u64),
    LowDisk(u64),
}

impl Denied {
    pub fn retry_after(self) -> u64 {
        match self {
            Denied::Rate(s) | Denied::Daily(s) | Denied::LowDisk(s) => s,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct State {
    tokens: f64,
    at: f64,
    day: i64,
    count: u64,
}

#[derive(Debug, Default)]
pub struct BudgetStats {
    pub spent: AtomicU64,
    pub denied_rate: AtomicU64,
    pub denied_daily: AtomicU64,
    pub denied_disk: AtomicU64,
    pub stale_served: AtomicU64,
}

#[derive(Debug)]
pub struct UpstreamBudget {
    pub cfg: BudgetConfig,
    /// Directory whose filesystem `minFreeBytes` applies to (`cacheServerPath`).
    cache_dir: Option<PathBuf>,
    state: Mutex<State>,
    pub stats: BudgetStats,
}

fn utc_day(now: f64) -> i64 {
    (now.floor() as i64).div_euclid(DAY)
}

/// Free bytes for unprivileged writers on the filesystem holding `path` (or
/// its nearest existing ancestor). `None` when it cannot be determined.
pub fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let mut p = path;
    while !p.exists() {
        p = p.parent()?;
        if p.as_os_str().is_empty() {
            p = Path::new("."); // relative path
        }
    }
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `st` a writable statvfs.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

impl UpstreamBudget {
    pub fn new(cfg: BudgetConfig, cache_dir: Option<PathBuf>, now: f64) -> Self {
        let fresh = State {
            tokens: cfg.burst,
            at: now,
            day: utc_day(now),
            count: 0,
        };
        let state = match &cfg.state_file {
            Some(path) => match std::fs::read(path) {
                Ok(bytes) => Self::decode(&bytes, &cfg).unwrap_or_else(|| {
                    // Fail closed for the rest of the day rather than grant a new budget.
                    eprintln!(
                        "tile-proxy-rs: unreadable upstream budget state \"{}\"; no upstream fetches until the next UTC day",
                        path.display()
                    );
                    State {
                        tokens: 0.0,
                        count: cfg.per_day.unwrap_or(u64::MAX),
                        ..fresh.clone()
                    }
                }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => fresh,
                Err(e) => {
                    eprintln!(
                        "tile-proxy-rs: cannot read upstream budget state \"{}\": {e}; no upstream fetches until the next UTC day",
                        path.display()
                    );
                    State {
                        tokens: 0.0,
                        count: cfg.per_day.unwrap_or(u64::MAX),
                        ..fresh
                    }
                }
            },
            None => fresh,
        };
        UpstreamBudget {
            cfg,
            cache_dir,
            state: Mutex::new(state),
            stats: BudgetStats::default(),
        }
    }

    fn decode(bytes: &[u8], cfg: &BudgetConfig) -> Option<State> {
        let v: Value = serde_json::from_slice(bytes).ok()?;
        let num = |k: &str| v.get(k).and_then(Value::as_f64).filter(|f| f.is_finite());
        Some(State {
            tokens: num("tokens")?.clamp(0.0, cfg.burst),
            at: num("at")?,
            day: v.get("utcDay").and_then(Value::as_i64)?,
            count: v.get("count").and_then(Value::as_u64)?,
        })
    }

    fn persist(&self, s: &State) {
        let Some(path) = &self.cfg.state_file else {
            return;
        };
        let body = json!({"tokens": s.tokens, "at": s.at, "utcDay": s.day, "count": s.count});
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        let result =
            std::fs::write(&tmp, body.to_string()).and_then(|_| std::fs::rename(&tmp, path));
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            eprintln!(
                "tile-proxy-rs: could not write upstream budget state \"{}\": {e}",
                path.display()
            );
        }
    }

    /// Charge one upstream fetch at `now` (Unix seconds).
    pub fn try_spend(&self, now: f64) -> Result<(), Denied> {
        self.evaluate(now, true)
    }

    /// Whether [`Self::try_spend`] would currently succeed, without charging.
    /// Lets a request for a never-cached tile be refused before it creates a
    /// lock file or directories.
    pub fn check(&self, now: f64) -> Result<(), Denied> {
        self.evaluate(now, false)
    }

    fn evaluate(&self, now: f64, spend: bool) -> Result<(), Denied> {
        if let Some(min) = self.cfg.min_free_bytes {
            let free = self.cache_dir.as_deref().and_then(free_bytes);
            if free.is_none_or(|f| f < min) {
                self.stats.denied_disk.fetch_add(1, Ordering::Relaxed);
                return Err(Denied::LowDisk(LOW_DISK_RETRY_AFTER));
            }
        }
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if s.at - now > MAX_REQUEST_LAG {
            // Resume the refill from here instead of waiting for the clock to catch up.
            s.at = now;
        }
        let day = utc_day(now);
        let count = if s.day == day { s.count } else { 0 };
        // Without `perDay`, only an unreadable state file sets the count to `u64::MAX`.
        if count >= self.cfg.per_day.unwrap_or(u64::MAX) {
            self.stats.denied_daily.fetch_add(1, Ordering::Relaxed);
            let until_midnight = (day + 1) * DAY - now.floor() as i64;
            return Err(Denied::Daily(until_midnight.max(1) as u64));
        }
        // Refill is linear, so a refusal leaves the stored state untouched.
        let tokens = (s.tokens + (now - s.at).max(0.0) * self.cfg.per_second).min(self.cfg.burst);
        if tokens < 1.0 {
            self.stats.denied_rate.fetch_add(1, Ordering::Relaxed);
            let wait = ((1.0 - tokens) / self.cfg.per_second).ceil();
            return Err(Denied::Rate(wait.clamp(1.0, DAY as f64) as u64));
        }
        if !spend {
            return Ok(());
        }
        s.day = day;
        s.count = count + 1;
        s.tokens = tokens - 1.0;
        s.at = now.max(s.at);
        self.stats.spent.fetch_add(1, Ordering::Relaxed);
        self.persist(&s);
        Ok(())
    }

    /// Fetches charged so far in the current UTC day.
    pub fn spent_today(&self, now: f64) -> u64 {
        let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if s.day == utc_day(now) {
            s.count
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: f64 = 1_797_000_000.0; // a fixed instant, 2026-12-11 UTC

    fn cfg(v: Value) -> BudgetConfig {
        BudgetConfig::from_config(json!({ "upstreamBudget": v }).as_object().unwrap())
            .unwrap()
            .unwrap()
    }

    fn tmp(tag: &str) -> PathBuf {
        let p =
            std::env::temp_dir().join(format!("tile_proxy_rs_budget_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn burst_then_refill_rate() {
        let b = UpstreamBudget::new(cfg(json!({"perSecond": 0.25, "burst": 3})), None, T0);
        for _ in 0..3 {
            assert_eq!(b.try_spend(T0), Ok(()));
        }
        assert_eq!(b.try_spend(T0), Err(Denied::Rate(4)));
        assert_eq!(b.check(T0 + 1.0), Err(Denied::Rate(3)));
        assert_eq!(b.try_spend(T0 + 2.0), Err(Denied::Rate(2)));
        assert_eq!(b.check(T0 + 4.0), Ok(()), "check does not charge");
        assert_eq!(b.try_spend(T0 + 4.0), Ok(()));
        assert_eq!(b.try_spend(T0 + 4.0), Err(Denied::Rate(4)));
        // A clock step backwards neither refills nor panics.
        assert!(b.try_spend(T0 - 100.0).is_err());
        assert_eq!(b.spent_today(T0 + 4.0), 4);
    }

    #[test]
    fn retry_after_is_capped_at_a_day() {
        let b = UpstreamBudget::new(cfg(json!({"perSecond": 1e-9, "burst": 1})), None, T0);
        assert_eq!(b.try_spend(T0), Ok(()));
        assert_eq!(b.try_spend(T0), Err(Denied::Rate(DAY as u64)));
    }

    #[test]
    fn daily_cap_resets_at_utc_midnight() {
        let b = UpstreamBudget::new(
            cfg(json!({"perSecond": 100, "burst": 100, "perDay": 2})),
            None,
            T0,
        );
        assert_eq!(b.try_spend(T0), Ok(()));
        assert_eq!(b.try_spend(T0), Ok(()));
        let midnight = ((T0 as i64).div_euclid(DAY) + 1) * DAY;
        assert_eq!(
            b.try_spend(T0),
            Err(Denied::Daily((midnight - T0 as i64) as u64))
        );
        assert_eq!(b.try_spend(midnight as f64), Ok(()));
    }

    #[test]
    fn state_file_keeps_the_daily_count_across_restarts() {
        let dir = tmp("persist");
        let file = dir.join("budget.json");
        let c = cfg(
            json!({"perSecond": 1, "burst": 5, "perDay": 3, "stateFile": file.to_str().unwrap()}),
        );
        let b = UpstreamBudget::new(c.clone(), None, T0);
        assert_eq!(b.try_spend(T0), Ok(()));
        assert_eq!(b.try_spend(T0), Ok(()));
        drop(b);
        let b = UpstreamBudget::new(c.clone(), None, T0 + 1.0);
        assert_eq!(b.spent_today(T0 + 1.0), 2);
        assert_eq!(b.try_spend(T0 + 1.0), Ok(()));
        assert!(matches!(b.try_spend(T0 + 10.0), Err(Denied::Daily(_))));
        // Corrupt state fails closed until the next UTC day.
        std::fs::write(&file, b"{not json").unwrap();
        let b = UpstreamBudget::new(c, None, T0 + 20.0);
        assert!(matches!(b.try_spend(T0 + 20.0), Err(Denied::Daily(_))));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unreadable_state_without_a_daily_cap_fails_closed_until_the_next_day() {
        let dir = tmp("unreadable");
        let file = dir.join("budget.json");
        std::fs::write(&file, b"{not json").unwrap();
        let c = cfg(json!({"perSecond": 1, "burst": 5, "stateFile": file.to_str().unwrap()}));
        let b = UpstreamBudget::new(c, None, T0);
        assert!(matches!(b.try_spend(T0 + 10.0), Err(Denied::Daily(_))));
        assert_eq!(b.try_spend(T0 + DAY as f64), Ok(()));
        assert_eq!(b.spent_today(T0 + DAY as f64), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn refill_resumes_after_the_clock_was_wrong() {
        let wrong = T0 + 365.0 * DAY as f64;
        // State written while the clock was a year ahead.
        let dir = tmp("clock");
        let file = dir.join("budget.json");
        let state = json!({"tokens": 0.0, "at": wrong, "utcDay": utc_day(wrong), "count": 1});
        std::fs::write(&file, state.to_string()).unwrap();
        let c = cfg(json!({"perSecond": 1, "burst": 5, "stateFile": file.to_str().unwrap()}));
        let b = UpstreamBudget::new(c, None, T0);
        assert_eq!(b.try_spend(T0), Err(Denied::Rate(1)));
        assert_eq!(b.try_spend(T0 + 1.0), Ok(()));
        // The same while running.
        let b = UpstreamBudget::new(cfg(json!({"perSecond": 1, "burst": 1})), None, T0);
        assert_eq!(b.try_spend(wrong), Ok(()));
        assert_eq!(b.try_spend(T0), Err(Denied::Rate(1)));
        assert_eq!(b.try_spend(T0 + 1.0), Ok(()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_request_that_waited_for_its_lock_adds_no_refill() {
        let b = UpstreamBudget::new(cfg(json!({"perSecond": 1, "burst": 1})), None, T0);
        assert_eq!(b.try_spend(T0 + 30.0), Ok(()));
        assert_eq!(
            b.try_spend(T0),
            Err(Denied::Rate(1)),
            "started 30 s earlier"
        );
        assert_eq!(b.try_spend(T0 + 30.0), Err(Denied::Rate(1)));
        assert_eq!(b.try_spend(T0 + 31.0), Ok(()));
    }

    #[test]
    fn free_space_of_a_relative_path_that_does_not_exist_yet() {
        assert!(free_bytes(Path::new("not-created-yet/cache")).is_some_and(|free| free > 0));
    }

    #[test]
    fn low_disk_refuses_fetches() {
        let dir = tmp("disk");
        let b = UpstreamBudget::new(
            cfg(json!({"perSecond": 1, "burst": 5, "minFreeBytes": u64::MAX})),
            Some(dir.join("not/yet/created")),
            T0,
        );
        assert_eq!(b.try_spend(T0), Err(Denied::LowDisk(LOW_DISK_RETRY_AFTER)));
        let b = UpstreamBudget::new(
            cfg(json!({"perSecond": 1, "burst": 5, "minFreeBytes": 1})),
            Some(dir.clone()),
            T0,
        );
        assert_eq!(b.try_spend(T0), Ok(()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_configs_are_rejected() {
        for v in [
            json!([]),
            json!({}),
            json!({"perSecond": 1}),
            json!({"perSecond": 0, "burst": 1}),
            json!({"perSecond": 1, "burst": 0.25}),
            json!({"perSecond": 1, "burst": 1, "perDay": -1}),
            json!({"perSecond": 1, "burst": 1, "staleBrowserTtl": -1}),
            json!({"perSecond": 1, "burst": 1, "stateFile": 3}),
        ] {
            let root = json!({ "upstreamBudget": v });
            assert!(
                BudgetConfig::from_config(root.as_object().unwrap()).is_err(),
                "{v}"
            );
        }
    }
}
