//! `rasterAccess`, `upstreamBudget` and HEAD handling end to end through
//! `App` (and the Axum router for methods), with a `file://` upstream whose
//! fetches are counted, so no test touches the network.

mod common;

use common::*;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tile_proxy_rs::config::ProxyConfig;
use tile_proxy_rs::http::WireResponse;
use tile_proxy_rs::server::{router, App, ServerOptions};
use tile_proxy_rs::tile::LockMode;

const TTL: i64 = 604_800;

fn config(dir: &TempDir, extra: Value) -> ProxyConfig {
    std::fs::create_dir_all(dir.path("upstream")).unwrap();
    std::fs::write(dir.path("upstream/tile.png"), png()).unwrap();
    let mut v = json!({
        "cacheServerPath": dir.s("cache"),
        "ops": [{
            "cacheServerName": "osm",
            "urls": [format!("file://{}", dir.s("upstream/tile.png"))],
            "mimeType": "image/png",
            "cacheServerTtl": TTL,
            "cacheBrowserTtl": TTL,
        }],
    });
    for (k, val) in extra.as_object().unwrap() {
        v[k] = val.clone();
    }
    ProxyConfig::from_value(v).unwrap()
}

fn png() -> Vec<u8> {
    solid_png(8, 8, 242, 239, 233, 0)
}

fn app(cfg: ProxyConfig, mode: LockMode) -> App {
    App::new(
        cfg,
        ServerOptions {
            mode,
            ..ServerOptions::default()
        },
    )
}

fn tile(z: i64, x: i64, y: i64) -> String {
    format!("/tile-proxy.php?z={z}&x={x}&y={y}")
}

fn get(app: &App, uri: &str, now: i64) -> WireResponse {
    app.handle_method("GET", uri, None, None, now)
}

fn fetches(app: &App) -> u64 {
    app.tiles.stats.upstream_fetches.load(Ordering::Relaxed)
}

/// XYZ tile containing a lon/lat at zoom `z`.
fn xyz(lon: f64, lat: f64, z: i64) -> (i64, i64) {
    let n = (1i64 << z) as f64;
    let r = lat.to_radians();
    let x = ((lon + 180.0) / 360.0 * n).floor() as i64;
    let y =
        ((1.0 - (r.tan() + 1.0 / r.cos()).ln() / std::f64::consts::PI) / 2.0 * n).floor() as i64;
    (x, y)
}

#[test]
fn raster_access_refuses_tiles_outside_zoom_and_area_before_any_fetch() {
    let dir = TempDir::new("access");
    let cfg = config(
        &dir,
        json!({"rasterAccess": {
            "minZoom": 8, "maxZoom": 16,
            "tileBounds": [-0.2, 51.45, 0.0, 51.55], "tileBoundsBuffer": 1
        }}),
    );
    let app = app(cfg, LockMode::Locked);
    let now = now();
    let (x, y) = xyz(-0.1276, 51.5072, 14);
    let r = get(&app, &tile(14, x, y), now);
    assert_eq!(r.status, 200);
    assert_eq!(r.body, png());
    assert_eq!(fetches(&app), 1);

    let (fx, fy) = xyz(2.35, 48.86, 14); // far outside
    for uri in [
        tile(7, x >> 7, y >> 7),
        tile(17, x << 3, y << 3),
        tile(14, 0, 0),
        tile(14, fx, fy),
        tile(14, x + 1_000_000, y),
    ] {
        let r = get(&app, &uri, now);
        assert_eq!(r.status, 404, "{uri}");
        assert_eq!(r.body, b"tile not found");
    }
    assert_eq!(fetches(&app), 1, "refused tiles never reach upstream");
    assert!(!dir.path("cache/14/0").exists(), "nor the cache");
}

#[test]
fn spent_budget_serves_expired_tiles_and_refuses_uncached_ones() {
    let dir = TempDir::new("budget");
    let cfg = config(
        &dir,
        json!({"upstreamBudget": {"perSecond": 1e-9, "burst": 2, "staleBrowserTtl": 3600}}),
    );
    let app = app(cfg, LockMode::Locked);
    let now = now();
    assert_eq!(get(&app, &tile(14, 1, 1), now).status, 200);
    assert_eq!(get(&app, &tile(14, 1, 2), now).status, 200);
    assert_eq!(fetches(&app), 2);

    let r = get(&app, &tile(14, 1, 3), now);
    assert_eq!(r.status, 429);
    assert!(r
        .header("retry-after")
        .is_some_and(|s| s.parse::<u64>().unwrap() > 0));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert!(
        !dir.path("cache/14/1/3-.metadata").exists(),
        "a refused never-cached tile leaves no lock file behind"
    );
    let r = get(&app, &tile(14, 99, 99), now);
    assert_eq!(r.status, 429);
    assert!(!dir.path("cache/14/99").exists(), "nor directories");

    // A week later the cached copy is expired: served as-is with a short TTL.
    let later = now + TTL + 1;
    let r = get(&app, &tile(14, 1, 1), later);
    assert_eq!(r.status, 200);
    assert_eq!(r.body, png());
    assert_eq!(r.header("cache-control"), Some("public, max-age=3600"));
    assert!(r.header("last-modified").is_some());
    assert_eq!(
        fetches(&app),
        2,
        "no upstream fetch while the budget is spent"
    );
    let b = app.tiles.budget.as_ref().unwrap();
    assert_eq!(b.stats.stale_served.load(Ordering::Relaxed), 1);
    assert_eq!(b.stats.denied_rate.load(Ordering::Relaxed), 3);
}

#[test]
fn expired_tiles_are_refreshed_while_budget_remains() {
    let dir = TempDir::new("refresh");
    let cfg = config(
        &dir,
        json!({"upstreamBudget": {"perSecond": 1, "burst": 5}}),
    );
    let app = app(cfg, LockMode::Locked);
    let now = now();
    assert_eq!(get(&app, &tile(14, 1, 1), now).status, 200);
    let r = get(&app, &tile(14, 1, 1), now + TTL + 1);
    assert_eq!(r.status, 200);
    assert_eq!(r.header("cache-control"), Some("public, max-age=604800"));
    assert_eq!(fetches(&app), 2);
}

#[test]
fn concurrent_cold_misses_are_charged_once() {
    let dir = TempDir::new("concurrent");
    let cfg = config(
        &dir,
        json!({"upstreamBudget": {"perSecond": 1e-9, "burst": 1}}),
    );
    let app = Arc::new(app(cfg, LockMode::Locked));
    let now = now();
    let statuses: Vec<u16> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let app = Arc::clone(&app);
                s.spawn(move || get(&app, &tile(14, 7, 7), now).status)
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(statuses, vec![200; 8]);
    assert_eq!(fetches(&app), 1);
    assert_eq!(
        app.tiles.budget.as_ref().unwrap().spent_today(now as f64),
        1
    );
}

#[test]
fn concurrent_requests_never_see_429_for_the_tile_that_took_the_last_token() {
    // Many independent proxies at once, so a single run covers many interleavings.
    const PROXIES: usize = 48;
    const CLIENTS: usize = 4;
    let proxies: Vec<(TempDir, App)> = (0..PROXIES)
        .map(|_| {
            let dir = TempDir::new("last-token");
            let budget = json!({"upstreamBudget": {"perSecond": 1e-9, "burst": 1}});
            let app = app(config(&dir, budget), LockMode::Locked);
            (dir, app)
        })
        .collect();
    let now = now();
    let start = std::sync::Barrier::new(PROXIES * CLIENTS);
    let request = |app: &App| {
        start.wait();
        get(app, &tile(14, 7, 7), now).status
    };
    let statuses: Vec<u16> = std::thread::scope(|s| {
        let clients = proxies.iter().flat_map(|(_, app)| [app; CLIENTS]);
        let handles: Vec<_> = clients.map(|app| s.spawn(|| request(app))).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(statuses, vec![200; PROXIES * CLIENTS]);
    assert!(proxies.iter().all(|(_, app)| fetches(app) == 1));
}

#[test]
fn daily_cap_survives_a_restart_through_the_state_file() {
    let dir = TempDir::new("daily");
    let cfg = config(
        &dir,
        json!({"upstreamBudget": {
            "perSecond": 100, "burst": 100, "perDay": 1,
            "stateFile": dir.s("budget.json")
        }}),
    );
    let now = now();
    let first = app(cfg.clone(), LockMode::Locked);
    assert_eq!(get(&first, &tile(14, 1, 1), now).status, 200);
    drop(first);
    let second = app(cfg, LockMode::Locked);
    let r = get(&second, &tile(14, 1, 2), now);
    assert_eq!(r.status, 429);
    assert_eq!(fetches(&second), 0);
}

#[test]
fn lock_free_mode_applies_the_budget_on_its_locked_fallback() {
    let dir = TempDir::new("lockfree");
    let cfg = config(
        &dir,
        json!({"upstreamBudget": {"perSecond": 1e-9, "burst": 1, "staleBrowserTtl": 60}}),
    );
    let app = app(cfg, LockMode::LockFree);
    let now = now();
    assert_eq!(get(&app, &tile(14, 1, 1), now).status, 200);
    assert_eq!(
        get(&app, &tile(14, 1, 1), now).status,
        200,
        "warm lock-free hit"
    );
    assert_eq!(get(&app, &tile(14, 1, 2), now).status, 429);
    let r = get(&app, &tile(14, 1, 1), now + TTL + 1);
    assert_eq!(r.status, 200);
    assert_eq!(r.header("cache-control"), Some("public, max-age=60"));
    assert_eq!(fetches(&app), 1);
}

#[test]
fn head_never_fetches_upstream() {
    let dir = TempDir::new("head");
    let app = app(config(&dir, json!({})), LockMode::Locked);
    let now = now();
    let r = app.handle_method("HEAD", &tile(14, 1, 1), None, None, now);
    assert_eq!(r.status, 404);
    assert_eq!(fetches(&app), 0);
    assert!(
        !dir.path("cache/14").exists(),
        "no lock file or directory created"
    );

    assert_eq!(get(&app, &tile(14, 1, 1), now).status, 200);
    let r = app.handle_method("HEAD", &tile(14, 1, 1), None, None, now + TTL + 1);
    assert_eq!(r.status, 200, "expired copy, no refresh");
    assert_eq!(fetches(&app), 1);
}

#[test]
fn only_get_and_head_are_served_over_http() {
    let dir = TempDir::new("methods");
    let cfg = config(&dir, json!({}));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let app = Arc::new(app(cfg, LockMode::Locked));
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let served = Arc::clone(&app);
    rt.spawn(async move { axum::serve(listener, router(served)).await.unwrap() });

    let status_line = |method: &str| {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            s,
            "{method} {} HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            tile(14, 1, 1)
        )
        .unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        String::from_utf8_lossy(&raw).into_owned()
    };
    for method in ["POST", "PUT", "DELETE", "OPTIONS"] {
        let raw = status_line(method);
        assert!(raw.starts_with("HTTP/1.1 405"), "{method}: {raw}");
        assert!(
            raw.to_ascii_lowercase().contains("allow: get, head"),
            "{raw}"
        );
    }
    assert!(status_line("HEAD").starts_with("HTTP/1.1 404"));
    assert_eq!(fetches(&app), 0);
    assert!(status_line("GET").starts_with("HTTP/1.1 200"));
    assert_eq!(fetches(&app), 1);
}
