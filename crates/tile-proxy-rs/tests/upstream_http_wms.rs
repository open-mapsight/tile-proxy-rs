//! Real-socket loopback integration tests for HTTP/HTTPS & WMS upstream
//! fetching, PHP cache layout population, stampede locking, 4xx/5xx cooldowns,
//! Content-Type enforcement, timeouts, redirect validation, and SSRF policy.

mod common;

use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use common::*;
use serde_json::json;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tile_proxy_rs::lock::set_file_times;
use tile_proxy_rs::php;
use tile_proxy_rs::server::{router, App, ServerOptions};
use tile_proxy_rs::tile::{LockMode, TileService};
use tile_proxy_rs::upstream::{self, FetchOptions, UpstreamHttpConfig};
use tile_proxy_rs::xyz;

struct MockState {
    png: Vec<u8>,
    hits: AtomicUsize,
    delay_ms: u64,
    last_headers: Mutex<Vec<(String, String)>>,
    last_query: Mutex<HashMap<String, String>>,
    status_override: AtomicUsize,
    content_type_override: Mutex<Option<String>>,
    body_override: Mutex<Option<Vec<u8>>>,
}

impl MockState {
    fn new(png: Vec<u8>) -> Arc<Self> {
        Arc::new(MockState {
            png,
            hits: AtomicUsize::new(0),
            delay_ms: 0,
            last_headers: Mutex::new(Vec::new()),
            last_query: Mutex::new(HashMap::new()),
            status_override: AtomicUsize::new(200),
            content_type_override: Mutex::new(None),
            body_override: Mutex::new(None),
        })
    }
}

struct MockUpstream {
    port: u16,
    state: Arc<MockState>,
    _rt: tokio::runtime::Runtime,
}

fn start_mock_upstream(state: Arc<MockState>) -> MockUpstream {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let app = Router::new()
        .route("/tiles/{z}/{x}/{y}", get(mock_tile))
        .route("/wms", get(mock_wms))
        .route("/redir-ok", get(mock_redir_ok))
        .route("/redir-file", get(mock_redir_file))
        .route("/redir-metadata", get(mock_redir_metadata))
        .route("/redir-loop", get(mock_redir_loop))
        .route("/slow", get(mock_slow))
        .with_state(state.clone());
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    rt.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    MockUpstream {
        port,
        state,
        _rt: rt,
    }
}

async fn mock_tile(State(st): State<Arc<MockState>>, req: Request) -> Response {
    st.hits.fetch_add(1, Ordering::SeqCst);
    {
        let mut h = st.last_headers.lock().unwrap();
        h.clear();
        for (k, v) in req.headers() {
            if let Ok(vs) = v.to_str() {
                h.push((k.as_str().to_string(), vs.to_string()));
            }
        }
    }
    if st.delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(st.delay_ms)).await;
    }
    let status = StatusCode::from_u16(st.status_override.load(Ordering::SeqCst) as u16).unwrap();
    if status.as_u16() >= 400 {
        return (status, "upstream error").into_response();
    }
    let ct = st
        .content_type_override
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| "image/png".to_string());
    let body = st
        .body_override
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| st.png.clone());
    (status, [(header::CONTENT_TYPE, ct)], body).into_response()
}

async fn mock_wms(State(st): State<Arc<MockState>>, req: Request) -> Response {
    st.hits.fetch_add(1, Ordering::SeqCst);
    let qs = req.uri().query().unwrap_or("");
    let params: HashMap<String, String> = qs
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (php::rawurldecode(k), php::rawurldecode(v)),
            None => (php::rawurldecode(p), String::new()),
        })
        .collect();
    *st.last_query.lock().unwrap() = params.clone();
    let ct = params
        .get("FORMAT")
        .cloned()
        .unwrap_or_else(|| "image/png".into());
    (StatusCode::OK, [(header::CONTENT_TYPE, ct)], st.png.clone()).into_response()
}

async fn mock_redir_ok() -> Response {
    (StatusCode::FOUND, [(header::LOCATION, "/tiles/1/0/0")]).into_response()
}

async fn mock_redir_file() -> Response {
    (
        StatusCode::FOUND,
        [(header::LOCATION, "file:///etc/passwd")],
    )
        .into_response()
}

async fn mock_redir_metadata() -> Response {
    (
        StatusCode::FOUND,
        [(header::LOCATION, "http://169.254.169.254/latest/meta-data/")],
    )
        .into_response()
}

async fn mock_redir_loop() -> Response {
    (StatusCode::FOUND, [(header::LOCATION, "/redir-loop")]).into_response()
}

async fn mock_slow(State(st): State<Arc<MockState>>) -> Response {
    st.hits.fetch_add(1, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(2)).await;
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "image/png")],
        st.png.clone(),
    )
        .into_response()
}

fn http_get(
    port: u16,
    target: &str,
    extra: &[(&str, &str)],
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut req = format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (k, v) in extra {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header end");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
    (status, headers, raw[split + 4..].to_vec())
}

#[test]
fn http_tile_cold_miss_populates_php_cache_and_warm_hit_skips_upstream() {
    let d = TempDir::new("http_tile");
    let png = solid_png(8, 8, 20, 120, 220, 0);
    let up = start_mock_upstream(MockState::new(png.clone()));

    let cfg = ops_config(
        &d,
        json!([{
            "cacheServerName": "osm",
            "urls": [format!("http://127.0.0.1:{}/tiles/{{z}}/{{x}}/{{y}}", up.port)],
            "mimeType": "image/png",
            "cacheBrowserTtl": 3600,
            "cacheServerTtl": 86400
        }]),
        json!({
            "upstreamHttp": {
                "allowLoopback": true,
                "headers": {
                    "User-Agent": "tile-proxy-rs-test",
                    "X-Custom": "mapsight"
                }
            }
        }),
    );

    let svc = TileService::new(cfg, LockMode::Locked);
    let t = now();
    let cold = svc.handle(&q("z=14&x=8670&y=5392"), None, t).unwrap();
    assert_eq!(cold.body.as_deref(), Some(png.as_slice()));
    assert_eq!(cold.mime_type.as_deref(), Some("image/png"));
    assert_eq!(up.state.hits.load(Ordering::SeqCst), 1);

    // Verify forwarded headers
    let hdrs = up.state.last_headers.lock().unwrap().clone();
    assert!(
        hdrs.iter().any(|(k, v)| k == "accept" && v == "image/png"),
        "{hdrs:?}"
    );
    assert!(
        hdrs.iter()
            .any(|(k, v)| k == "user-agent" && v == "tile-proxy-rs-test"),
        "{hdrs:?}"
    );
    assert!(
        hdrs.iter().any(|(k, v)| k == "x-custom" && v == "mapsight"),
        "{hdrs:?}"
    );

    // Verify exact PHP cache layout on disk
    assert_eq!(
        std::fs::read(d.path("cache/14/8670/5392-osm-0")).unwrap(),
        png
    );
    assert!(d.path("cache/14/8670/5392-.metadata").is_file());

    // Warm hit must not touch upstream
    let warm = svc.handle(&q("z=14&x=8670&y=5392"), None, t + 10).unwrap();
    assert_eq!(warm.body.as_deref(), Some(png.as_slice()));
    assert_eq!(up.state.hits.load(Ordering::SeqCst), 1);
    assert_eq!(svc.stats.upstream_fetches.load(Ordering::Relaxed), 1);
}

#[test]
fn http_wms_111_and_130_end_to_end_fetch_and_cache() {
    let d = TempDir::new("http_wms");
    let png = solid_png(4, 4, 10, 200, 30, 0);
    let up = start_mock_upstream(MockState::new(png.clone()));

    // WMS 1.1.1 EPSG:3857 inheriting format from mimeType
    let cfg_111 = ops_config(
        &d,
        json!([{
            "cacheServerName": "ortho",
            "wms": {
                "url": format!("http://127.0.0.1:{}/wms", up.port),
                "layers": "Luftbild_2024",
                "transparent": true,
                "extraParams": {"BGCOLOR": "0x000000"}
            },
            "mimeType": "image/png",
            "cacheBrowserTtl": 3600,
            "cacheServerTtl": 86400
        }]),
        json!({"upstreamHttp": {"allowLoopback": true}}),
    );

    let svc = TileService::new(cfg_111, LockMode::Locked);
    let r = svc
        .handle(&q("z=18&x=131072&y=131072"), None, now())
        .unwrap();
    assert_eq!(r.body.as_deref(), Some(png.as_slice()));
    assert_eq!(up.state.hits.load(Ordering::SeqCst), 1);
    {
        let qmap = up.state.last_query.lock().unwrap();
        assert_eq!(qmap.get("SERVICE").map(String::as_str), Some("WMS"));
        assert_eq!(qmap.get("REQUEST").map(String::as_str), Some("GetMap"));
        assert_eq!(qmap.get("VERSION").map(String::as_str), Some("1.1.1"));
        assert_eq!(
            qmap.get("LAYERS").map(String::as_str),
            Some("Luftbild_2024")
        );
        assert_eq!(qmap.get("FORMAT").map(String::as_str), Some("image/png"));
        assert_eq!(qmap.get("SRS").map(String::as_str), Some("EPSG:3857"));
        assert_eq!(qmap.get("TRANSPARENT").map(String::as_str), Some("true"));
        assert_eq!(qmap.get("BGCOLOR").map(String::as_str), Some("0x000000"));
        assert_eq!(
            qmap.get("BBOX").map(String::as_str),
            Some(xyz::format_bbox(&xyz::bbox3857(18, 131072, 131072).unwrap()).as_str())
        );
    }

    // Warm hit skips upstream
    let r2 = svc
        .handle(&q("z=18&x=131072&y=131072"), None, now())
        .unwrap();
    assert_eq!(r2.body.as_deref(), Some(png.as_slice()));
    assert_eq!(up.state.hits.load(Ordering::SeqCst), 1);

    // WMS 1.3.0 EPSG:4326 with lat,lon axis order
    let d2 = TempDir::new("http_wms130");
    let cfg_130 = ops_config(
        &d2,
        json!([{
            "cacheServerName": "ortho130",
            "wms": {
                "url": format!("http://127.0.0.1:{}/wms", up.port),
                "layers": "ortho",
                "version": "1.3.0",
                "srs": "EPSG:4326",
                "width": 512,
                "height": 512
            },
            "mimeType": "image/png",
            "cacheBrowserTtl": 3600,
            "cacheServerTtl": 86400
        }]),
        json!({"upstreamHttp": {"allowLoopback": true}}),
    );
    let svc130 = TileService::new(cfg_130, LockMode::Locked);
    let r130 = svc130
        .handle(&q("z=18&x=131072&y=131072"), None, now())
        .unwrap();
    assert_eq!(r130.body.as_deref(), Some(png.as_slice()));
    let qmap = up.state.last_query.lock().unwrap();
    let [min_lon, min_lat, max_lon, max_lat] = xyz::bbox4326(18, 131072, 131072).unwrap();
    assert_eq!(qmap.get("CRS").map(String::as_str), Some("EPSG:4326"));
    assert_eq!(qmap.get("SRS"), None);
    assert_eq!(qmap.get("WIDTH").map(String::as_str), Some("512"));
    assert_eq!(qmap.get("HEIGHT").map(String::as_str), Some("512"));
    assert_eq!(
        qmap.get("BBOX").map(String::as_str),
        Some(xyz::format_bbox(&[min_lat, min_lon, max_lat, max_lon]).as_str())
    );
}

#[test]
fn concurrent_http_cold_misses_fetch_upstream_once() {
    for mode in [LockMode::Locked, LockMode::LockFree] {
        let d = TempDir::new(&format!("stampede_{}", mode.as_str()));
        let png = solid_png(8, 8, 99, 88, 77, 0);
        let state = Arc::new(MockState {
            png: png.clone(),
            hits: AtomicUsize::new(0),
            delay_ms: 120,
            last_headers: Mutex::new(Vec::new()),
            last_query: Mutex::new(HashMap::new()),
            status_override: AtomicUsize::new(200),
            content_type_override: Mutex::new(None),
            body_override: Mutex::new(None),
        });
        let up = start_mock_upstream(state);

        let cfg = ops_config(
            &d,
            json!([{
                "cacheServerName": "osm",
                "urls": [format!("http://127.0.0.1:{}/tiles/{{z}}/{{x}}/{{y}}", up.port)],
                "mimeType": "image/png",
                "cacheBrowserTtl": 3600,
                "cacheServerTtl": 86400
            }]),
            json!({}),
        );

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let app = Arc::new(App::new(
            cfg,
            ServerOptions {
                mode,
                allow_loopback_upstream: true,
                ..Default::default()
            },
        ));
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        rt.spawn(async move {
            axum::serve(listener, router(app)).await.unwrap();
        });

        let barrier = Arc::new(std::sync::Barrier::new(12));
        let handles: Vec<_> = (0..12)
            .map(|_| {
                let b = barrier.clone();
                let expected = png.clone();
                std::thread::spawn(move || {
                    b.wait();
                    let (status, _, body) =
                        http_get(port, "/tile-proxy.php?z=14&x=8670&y=5392", &[]);
                    assert_eq!(status, 200);
                    assert_eq!(body, expected);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(
            up.state.hits.load(Ordering::SeqCst),
            1,
            "12 concurrent cold misses in {} mode must fetch upstream exactly once",
            mode.as_str()
        );
    }
}

#[test]
fn http_4xx_5xx_cooldowns_and_content_type_mismatch() {
    let d = TempDir::new("http_err");
    let png = solid_png(4, 4, 1, 2, 3, 0);
    let up = start_mock_upstream(MockState::new(png.clone()));

    let cfg = ops_config(
        &d,
        json!([{
            "cacheServerName": "osm",
            "urls": [format!("http://127.0.0.1:{}/tiles/{{z}}/{{x}}/{{y}}", up.port)],
            "mimeType": "image/png",
            "cacheBrowserTtl": 3600,
            "cacheBrowserTtlFail": 120,
            "cacheServerTtl": 60,
            "cacheServer4xxTtl": 3600,
            "cacheServer5xxTtl": 300
        }]),
        json!({"upstreamHttp": {"allowLoopback": true}}),
    );

    let svc = TileService::new(cfg, LockMode::Locked);
    let t = now();

    // 1. Upstream 404 → 404 + last4xx recorded; retry within cooldown does NOT hit upstream
    up.state.status_override.store(404, Ordering::SeqCst);
    let r = svc.handle(&q("z=10&x=1&y=1"), None, t).unwrap();
    assert!(r.is_not_found());
    assert_eq!(up.state.hits.load(Ordering::SeqCst), 1);
    let meta_text = std::fs::read_to_string(d.path("cache/10/1/1-.metadata")).unwrap();
    assert!(meta_text.contains("|osm|last4xx"), "{meta_text}");
    let r2 = svc.handle(&q("z=10&x=1&y=1"), None, t + 10).unwrap();
    assert!(r2.is_not_found());
    assert_eq!(
        up.state.hits.load(Ordering::SeqCst),
        1,
        "4xx cooldown must skip upstream"
    );

    // 2. Seed a stale cached tile, then upstream 503 → serves stale copy + fail TTL + last5xx cooldown
    std::fs::create_dir_all(d.path("cache/10/1")).unwrap();
    std::fs::write(d.path("cache/10/1/2-osm-0"), &png).unwrap();
    set_file_times(&d.path("cache/10/1/2-osm-0"), t - 500, t - 500).unwrap();
    up.state.status_override.store(503, Ordering::SeqCst);
    let r5 = svc.handle(&q("z=10&x=1&y=2"), None, t).unwrap();
    assert_eq!(r5.body.as_deref(), Some(png.as_slice()));
    assert_eq!(r5.cache_browser_ttl, Some(120));
    assert_eq!(up.state.hits.load(Ordering::SeqCst), 2);
    let r5_again = svc.handle(&q("z=10&x=1&y=2"), None, t + 10).unwrap();
    assert_eq!(r5_again.body.as_deref(), Some(png.as_slice()));
    assert_eq!(r5_again.cache_browser_ttl, Some(120));
    assert_eq!(
        up.state.hits.load(Ordering::SeqCst),
        2,
        "5xx cooldown must skip upstream"
    );

    // 3. HTTP 200 with wrong Content-Type (text/html) → rejected, not cached
    up.state.status_override.store(200, Ordering::SeqCst);
    *up.state.content_type_override.lock().unwrap() = Some("text/html; charset=utf-8".into());
    let r_ct = svc.handle(&q("z=10&x=1&y=3"), None, t).unwrap();
    assert!(r_ct.is_not_found());
    assert!(
        !d.path("cache/10/1/3-osm-0").exists(),
        "mismatched Content-Type must not poison cache"
    );
}

#[test]
fn ssrf_blocks_loopback_by_default_and_validates_redirects_and_timeouts() {
    let png = solid_png(2, 2, 5, 6, 7, 0);
    let up = start_mock_upstream(MockState::new(png.clone()));

    // Default policy MUST block 127.0.0.1 before making any socket connection
    let blocked = upstream::fetch(&format!("http://127.0.0.1:{}/tiles/1/0/0", up.port));
    assert!(!blocked.is_success());
    assert!(blocked.transport_failed);
    assert_eq!(up.state.hits.load(Ordering::SeqCst), 0);

    // With allow_loopback: true, safe redirect works
    let loopback_cfg = UpstreamHttpConfig {
        allow_loopback: true,
        ..Default::default()
    };
    let opts = FetchOptions {
        http: loopback_cfg.clone(),
        expected_content_type: Some("image/png"),
        ..Default::default()
    };
    let ok = upstream::fetch_with_options(&format!("http://127.0.0.1:{}/redir-ok", up.port), &opts);
    assert!(ok.is_success());
    assert_eq!(ok.body.as_deref(), Some(png.as_slice()));

    // Redirect to file:// MUST be blocked
    let redir_file =
        upstream::fetch_with_options(&format!("http://127.0.0.1:{}/redir-file", up.port), &opts);
    assert!(!redir_file.is_success());
    assert!(redir_file.transport_failed);

    // Redirect to cloud metadata 169.254.169.254 MUST be blocked even when allow_loopback is true
    let redir_meta = upstream::fetch_with_options(
        &format!("http://127.0.0.1:{}/redir-metadata", up.port),
        &opts,
    );
    assert!(!redir_meta.is_success());
    assert!(redir_meta.transport_failed);

    // Redirect loop terminates cleanly
    let redir_loop =
        upstream::fetch_with_options(&format!("http://127.0.0.1:{}/redir-loop", up.port), &opts);
    assert!(!redir_loop.is_success());
    assert!(redir_loop
        .error
        .as_deref()
        .unwrap_or("")
        .contains("too many redirects"));

    // allow_redirects: false does not follow 302
    let mut no_redir = loopback_cfg.clone();
    no_redir.allow_redirects = false;
    let nr = upstream::fetch_with_options(
        &format!("http://127.0.0.1:{}/redir-ok", up.port),
        &FetchOptions {
            http: no_redir,
            ..Default::default()
        },
    );
    assert_eq!(nr.status_code, Some(302));

    // Timeout aborts slow upstream cleanly
    let mut short_timeout = loopback_cfg;
    short_timeout.timeout = Some(0.25);
    let t0 = Instant::now();
    let timed_out = upstream::fetch_with_options(
        &format!("http://127.0.0.1:{}/slow", up.port),
        &FetchOptions {
            http: short_timeout,
            ..Default::default()
        },
    );
    assert!(!timed_out.is_success());
    assert!(timed_out.transport_failed);
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "timeout took {:?}",
        t0.elapsed()
    );
}

#[test]
fn temporary_failures_start_cooldown_and_shorten_browser_ttl() {
    // Port of tile-proxy 2.8.0 UpstreamFailureTest.php
    let d = TempDir::new("temp_fail");
    let png = solid_png(4, 4, 10, 20, 30, 0);
    let up = start_mock_upstream(MockState::new(png.clone()));

    let cfg = ops_config(
        &d,
        json!([{
            "cacheServerName": "src",
            "urls": [format!("http://127.0.0.1:{}/tiles/{{z}}/{{x}}/{{y}}", up.port)],
            "mimeType": "image/png",
            "cacheBrowserTtl": 3600,
            "cacheBrowserTtlFail": 120,
            "cacheServerTtl": 60,
            "cacheServer4xxTtl": 3600,
            "cacheServer5xxTtl": 60
        }]),
        json!({"upstreamHttp": {"allowLoopback": true, "timeout": 0.25}}),
    );
    let svc = TileService::new(cfg, LockMode::Locked);
    let t = now();

    // Seed stale cached tiles for y=1..=5 so we can verify browser TTL shortening + stale serving
    std::fs::create_dir_all(d.path("cache/10/1")).unwrap();
    for y in 1..=5 {
        let p = d.path(&format!("cache/10/1/{y}-src-0"));
        std::fs::write(&p, &png).unwrap();
        set_file_times(&p, t - 7200, t - 7200).unwrap();
    }

    // 1. Maintenance HTML page with HTTP 200 → last5xx + fail TTL 120 + cooldown skips next fetch
    up.state.status_override.store(200, Ordering::SeqCst);
    *up.state.content_type_override.lock().unwrap() = Some("text/html".into());
    *up.state.body_override.lock().unwrap() = Some(b"<html>Wartungsarbeiten</html>".to_vec());
    let r = svc.handle(&q("z=10&x=1&y=1"), None, t).unwrap();
    assert_eq!(r.body.as_deref(), Some(png.as_slice()));
    assert_eq!(r.cache_browser_ttl, Some(120));
    assert_eq!(up.state.hits.load(Ordering::SeqCst), 1);
    let meta1 = std::fs::read_to_string(d.path("cache/10/1/1-.metadata")).unwrap();
    assert!(meta1.contains("|src|last5xx") && !meta1.contains("last4xx"));
    // During cooldown, upstream is skipped and fail TTL still applies
    let during = svc.handle(&q("z=10&x=1&y=1"), None, t + 10).unwrap();
    assert_eq!(up.state.hits.load(Ordering::SeqCst), 1);
    assert_eq!(during.cache_browser_ttl, Some(120));
    // After cooldown expires and upstream recovers, full browser TTL returns
    *up.state.content_type_override.lock().unwrap() = None;
    *up.state.body_override.lock().unwrap() = None;
    let recovered = svc.handle(&q("z=10&x=1&y=1"), None, t + 65).unwrap();
    assert_eq!(up.state.hits.load(Ordering::SeqCst), 2);
    assert_eq!(recovered.cache_browser_ttl, Some(3600));

    // 2. Empty body with HTTP 200 → last5xx + fail TTL + cold tile not cached
    *up.state.body_override.lock().unwrap() = Some(Vec::new());
    let r_empty = svc.handle(&q("z=10&x=1&y=2"), None, t).unwrap();
    assert_eq!(r_empty.cache_browser_ttl, Some(120));
    assert!(std::fs::read_to_string(d.path("cache/10/1/2-.metadata"))
        .unwrap()
        .contains("|src|last5xx"));
    let r_cold_empty = svc.handle(&q("z=10&x=2&y=2"), None, t).unwrap();
    assert!(r_cold_empty.is_not_found());
    assert!(!d.path("cache/10/2/2-src-0").exists());

    // 3. Undecodable image with HTTP 200 + image/png → last5xx + fail TTL + cold tile not cached
    *up.state.body_override.lock().unwrap() = Some(b"not an image".to_vec());
    let r_bad = svc.handle(&q("z=10&x=1&y=3"), None, t).unwrap();
    assert_eq!(r_bad.cache_browser_ttl, Some(120));
    assert!(std::fs::read_to_string(d.path("cache/10/1/3-.metadata"))
        .unwrap()
        .contains("|src|last5xx"));
    let r_cold_bad = svc.handle(&q("z=10&x=2&y=3"), None, t).unwrap();
    assert!(r_cold_bad.is_not_found());
    assert!(!d.path("cache/10/2/3-src-0").exists());

    // 4. Temporary client error 429 → last5xx (not last4xx) + fail TTL
    *up.state.body_override.lock().unwrap() = None;
    up.state.status_override.store(429, Ordering::SeqCst);
    let r_429 = svc.handle(&q("z=10&x=1&y=4"), None, t).unwrap();
    assert_eq!(r_429.cache_browser_ttl, Some(120));
    let meta4 = std::fs::read_to_string(d.path("cache/10/1/4-.metadata")).unwrap();
    assert!(meta4.contains("|src|last5xx") && !meta4.contains("last4xx"));

    // 5. Transport timeout → last5xx + fail TTL + stale copy keeps old mtime
    let slow_cfg = ops_config(
        &d,
        json!([{
            "cacheServerName": "src",
            "urls": [format!("http://127.0.0.1:{}/slow", up.port)],
            "mimeType": "image/png",
            "cacheBrowserTtl": 3600,
            "cacheBrowserTtlFail": 120,
            "cacheServerTtl": 60,
            "cacheServer5xxTtl": 60
        }]),
        json!({"upstreamHttp": {"allowLoopback": true, "timeout": 0.2}}),
    );
    let slow_svc = TileService::new(slow_cfg, LockMode::Locked);
    let r_to = slow_svc.handle(&q("z=10&x=1&y=5"), None, t).unwrap();
    assert_eq!(r_to.body.as_deref(), Some(png.as_slice()));
    assert_eq!(r_to.cache_browser_ttl, Some(120));
    assert!(mtime(&d.path("cache/10/1/5-src-0")) <= t - 7200);
    assert!(std::fs::read_to_string(d.path("cache/10/1/5-.metadata"))
        .unwrap()
        .contains("|src|last5xx"));
}

#[test]
fn merge_failure_lowers_ttl_and_persists_cooldown_on_pipeline_error() {
    let d = TempDir::new("merge_fail");
    let base_png = solid_png(4, 4, 1, 2, 3, 0);
    std::fs::write(d.path("base.png"), &base_png).unwrap();
    let up = start_mock_upstream(MockState::new(base_png.clone()));
    *up.state.content_type_override.lock().unwrap() = Some("text/html".into());
    *up.state.body_override.lock().unwrap() = Some(b"<html>maintenance</html>".to_vec());

    // 1. Merge carries overlay failure TTL when overlay returns maintenance HTML
    let cfg = ops_config(
        &d,
        json!([
            {
                "cacheServerName": "base",
                "urls": [format!("file://{}", d.s("base.png"))],
                "mimeType": "image/png",
                "cacheBrowserTtl": 3600,
                "cacheServerTtl": 86400
            },
            {
                "op": "merge",
                "cacheServerName": "merged",
                "ops": [{
                    "cacheServerName": "overlay",
                    "urls": [format!("http://127.0.0.1:{}/tiles/{{z}}/{{x}}/{{y}}", up.port)],
                    "mimeType": "image/png",
                    "cacheBrowserTtl": 3600,
                    "cacheBrowserTtlFail": 120,
                    "cacheServerTtl": 3600
                }]
            }
        ]),
        json!({"upstreamHttp": {"allowLoopback": true}}),
    );
    let svc = TileService::new(cfg, LockMode::Locked);
    let r = svc.handle(&q("z=1&x=0&y=0"), None, now()).unwrap();
    assert_eq!(r.body.as_deref(), Some(base_png.as_slice()));
    assert_eq!(r.cache_browser_ttl, Some(120));

    // 2. Broken merge sub-op pipeline lowers browser TTL and keeps base layer
    let broken_cfg = ops_config(
        &d,
        json!([
            {
                "cacheServerName": "base2",
                "urls": [format!("file://{}", d.s("base.png"))],
                "mimeType": "image/png",
                "cacheBrowserTtl": 3600,
                "cacheServerTtl": 86400
            },
            {
                "op": "merge",
                "cacheServerName": "merged2",
                "cacheBrowserTtlFail": 90,
                "ops": [{
                    "cacheServerName": "broken-overlay",
                    "mimeType": "image/png"
                }]
            }
        ]),
        json!({}),
    );
    let svc2 = TileService::new(broken_cfg, LockMode::Locked);
    let r2 = svc2.handle(&q("z=1&x=0&y=1"), None, now()).unwrap();
    assert_eq!(r2.body.as_deref(), Some(base_png.as_slice()));
    assert_eq!(r2.cache_browser_ttl, Some(90));

    // 3. Failure cooldown is persisted even when a later pipeline op errors
    up.state.status_override.store(503, Ordering::SeqCst);
    let err_cfg = ops_config(
        &d,
        json!([
            {
                "cacheServerName": "src",
                "urls": [format!("http://127.0.0.1:{}/tiles/{{z}}/{{x}}/{{y}}", up.port)],
                "mimeType": "application/octet-stream",
                "cacheBrowserTtl": 3600,
                "cacheServerTtl": 3600
            },
            {
                "op": "merge",
                "ops": []
            }
        ]),
        json!({"upstreamHttp": {"allowLoopback": true}}),
    );
    let svc3 = TileService::new(err_cfg, LockMode::Locked);
    // Cold 503 records last5xx, then merge fails with "Unsupported image mime type".
    let err_res = svc3.handle(&q("z=1&x=0&y=2"), None, now());
    assert!(err_res.is_err());
    let persisted = std::fs::read_to_string(d.path("cache/1/0/2-.metadata")).unwrap();
    assert!(
        persisted.contains("|src|last5xx"),
        "cooldown must persist even on request error: {persisted}"
    );
}

#[test]
fn http_proxy_and_no_proxy_routing() {
    let png = solid_png(2, 2, 9, 8, 7, 0);
    let up = start_mock_upstream(MockState::new(png.clone()));

    // Start a minimal HTTP proxy on 127.0.0.1 that counts proxied requests and serves `png`.
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let proxy_hits_srv = proxy_hits.clone();
    let proxy_png = png.clone();
    let proxy_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let proxy_app = Router::new().fallback(move |_req: Request| {
        let hits = proxy_hits_srv.clone();
        let body = proxy_png.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, [(header::CONTENT_TYPE, "image/png")], body)
        }
    });
    let listener = proxy_rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    proxy_rt.spawn(async move {
        axum::serve(listener, proxy_app).await.unwrap();
    });

    let target_url = format!("http://127.0.0.1:{}/tiles/1/0/0", up.port);

    // 1. With proxy and noProxy disabled (""), request goes through the proxy.
    let via_proxy = upstream::fetch_with_options(
        &target_url,
        &FetchOptions {
            http: UpstreamHttpConfig {
                proxy: Some(format!("http://127.0.0.1:{proxy_port}")),
                no_proxy: Some(String::new()),
                allow_loopback: true,
                ..Default::default()
            },
            expected_content_type: Some("image/png"),
            ..Default::default()
        },
    );
    assert!(via_proxy.is_success());
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
    assert_eq!(up.state.hits.load(Ordering::SeqCst), 0);

    // 2. With noProxy matching 127.0.0.1, request bypasses the proxy and hits upstream directly.
    let bypassed = upstream::fetch_with_options(
        &target_url,
        &FetchOptions {
            http: UpstreamHttpConfig {
                proxy: Some(format!("http://127.0.0.1:{proxy_port}")),
                no_proxy: Some("127.0.0.1,localhost".into()),
                allow_loopback: true,
                ..Default::default()
            },
            expected_content_type: Some("image/png"),
            ..Default::default()
        },
    );
    assert!(bypassed.is_success());
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
    assert_eq!(up.state.hits.load(Ordering::SeqCst), 1);
}
