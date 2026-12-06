//! End-to-end HTTP tests against the real Axum server on a loopback socket:
//! MIME types, Last-Modified / Expires / Cache-Control, If-Modified-Since → 304,
//! 404 body, path-traversal refusal, map-asset routes, HEAD, ETag extension.

mod common;

use common::*;
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use tile_proxy_rs::config::ProxyConfig;
use tile_proxy_rs::lock::set_file_times;
use tile_proxy_rs::php;
use tile_proxy_rs::server::{router, App, ServerOptions};
use tile_proxy_rs::sha256;
use tile_proxy_rs::tile::LockMode;

const MTIME: i64 = 1_793_577_600; // Mon, 02 Nov 2026 00:00:00 GMT

struct Fixture {
    dir: TempDir,
    cfg: ProxyConfig,
    png: Vec<u8>,
    pbf: Vec<u8>,
}

fn fixture() -> Fixture {
    let dir = TempDir::new("http");
    let png = solid_png(8, 8, 242, 239, 233, 0);
    // raster: prefix "default" PNG, prefix "webp" encode target
    std::fs::create_dir_all(dir.path("cache/default/14/8670")).unwrap();
    std::fs::write(dir.path("cache/default/14/8670/5392-stadtplan-0"), &png).unwrap();
    std::fs::write(dir.path("cache/default/14/8670/5392-.metadata"), b"").unwrap();
    set_file_times(
        &dir.path("cache/default/14/8670/5392-stadtplan-0"),
        MTIME,
        MTIME,
    )
    .unwrap();
    std::fs::create_dir_all(dir.path("cache/webp/14/8670")).unwrap();
    std::fs::write(
        dir.path("cache/webp/14/8670/5392-stadtplan-0"),
        b"RIFF\x0c\0\0\0WEBPVP8L\0\0\0\0",
    )
    .unwrap();
    set_file_times(
        &dir.path("cache/webp/14/8670/5392-stadtplan-0"),
        MTIME,
        MTIME,
    )
    .unwrap();
    // map assets: style JSON + one vector tile in mapbox-style-proxy layout
    let assets = dir.s("assets");
    std::fs::create_dir_all(dir.path("assets/styles")).unwrap();
    let style_url = format!("file://{assets}/styles/bs.json");
    let style = json!({"version": 8, "sources": {"bs": {"type": "vector", "tiles": ["../tiles/{z}/{x}/{y}.pbf"]}}, "layers": []});
    std::fs::write(dir.path("assets/styles/bs.json"), style.to_string()).unwrap();
    let pbf = vec![0x1a, 0x03, 0x78, 0x01, 0x02];
    let tile_url = format!("file://{assets}/tiles/14/8670/5392.pbf");
    let sha1 = |s: &str| sha1_smol::Sha1::from(s).digest().to_string();
    std::fs::create_dir_all(dir.path("cache/mapbox-style-proxy/bs-vector/tile")).unwrap();
    std::fs::create_dir_all(dir.path("cache/mapbox-style-proxy/bs-vector/style")).unwrap();
    std::fs::write(
        dir.path(&format!(
            "cache/mapbox-style-proxy/bs-vector/tile/{}",
            sha1(&tile_url)
        )),
        &pbf,
    )
    .unwrap();
    std::fs::write(
        dir.path(&format!(
            "cache/mapbox-style-proxy/bs-vector/style/{}",
            sha1(&style_url)
        )),
        style.to_string(),
    )
    .unwrap();
    std::fs::create_dir_all(dir.path("assets/fonts")).unwrap();
    let cfg = ProxyConfig::from_value(json!({
        "cacheServerPath": dir.s("cache"),
        "prefixArgName": "style",
        "allowedPrefixes": ["default", "webp"],
        "defaultPrefix": "default",
        "ops": [
            {"cacheServerName": "stadtplan", "urls": [format!("file://{}/upstream/{{z}}/{{x}}/{{y}}.png", dir.0.display())],
             "mimeType": "image/png", "cacheBrowserTtl": 86400, "cacheServerTtl": 315360000},
            {"op": "encode", "prefixes": ["webp"], "mimeType": "image/webp", "cacheServerName": "stadtplan-webp"}
        ],
        "mapAssetBasePath": "/map-assets",
        "styles": {"bs-vector": {
            "upstreamStyleUrl": style_url,
            "allowedSchemes": ["file"],
            "allowedPathPrefixes": [format!("{assets}/")],
            "cacheTtls": {"style": 315360000, "tile": 315360000, "glyph": 315360000}
        }}
    }))
    .unwrap();
    Fixture { dir, cfg, png, pbf }
}

struct Server {
    port: u16,
    _rt: tokio::runtime::Runtime,
}

fn start(cfg: ProxyConfig, opts: ServerOptions) -> Server {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let app = Arc::new(App::new(cfg, opts));
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    rt.spawn(async move { axum::serve(listener, router(app)).await.unwrap() });
    Server { port, _rt: rt }
}

#[derive(Debug)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn h(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn request(port: u16, method: &str, target: &str, extra: &[(&str, &str)]) -> Resp {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut req = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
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
    Resp {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

fn get(port: u16, target: &str) -> Resp {
    request(port, "GET", target, &[])
}

const TILE: &str = "/tile-proxy.php?z=14&x=8670&y=5392";

#[test]
fn warm_png_hit_has_php_cache_headers_and_exact_body() {
    let f = fixture();
    let srv = start(f.cfg.clone(), ServerOptions::default());
    let r = get(srv.port, TILE);
    assert_eq!(r.status, 200);
    assert_eq!(r.h("content-type"), Some("image/png"));
    assert_eq!(r.h("cache-control"), Some("public, max-age=86400"));
    assert_eq!(r.h("last-modified"), Some("Mon, 02 Nov 2026 00:00:00 GMT"));
    assert_eq!(
        r.h("content-length"),
        Some(f.png.len().to_string().as_str())
    );
    assert_eq!(r.h("etag"), None, "PHP sends no ETag");
    let date = php::strtotime(r.h("date").unwrap()).unwrap();
    let expires = php::strtotime(r.h("expires").unwrap()).unwrap();
    assert!(
        (expires - date - 86400).abs() <= 1,
        "Expires = now + cacheBrowserTtl"
    );
    assert_eq!(sha256::hex_digest(&r.body), sha256::hex_digest(&f.png));
}

#[test]
fn if_modified_since_yields_304_with_php_header_set() {
    let f = fixture();
    let srv = start(f.cfg.clone(), ServerOptions::default());
    let r = request(
        srv.port,
        "GET",
        TILE,
        &[("If-Modified-Since", "Mon, 02 Nov 2026 00:00:00 GMT")],
    );
    assert_eq!(r.status, 304);
    assert!(r.body.is_empty());
    assert_eq!(r.h("content-type"), Some("image/png"));
    assert_eq!(r.h("last-modified"), Some("Mon, 02 Nov 2026 00:00:00 GMT"));
    assert_eq!(r.h("cache-control"), Some("public, max-age=86400"));
    assert!(r.h("expires").is_some());
    // newer validator → still 304; older/garbage → full 200
    let r = request(
        srv.port,
        "GET",
        TILE,
        &[("If-Modified-Since", "Tue, 03 Nov 2026 00:00:00 GMT")],
    );
    assert_eq!(r.status, 304);
    let r = request(
        srv.port,
        "GET",
        TILE,
        &[("If-Modified-Since", "Sun, 01 Nov 2026 23:59:59 GMT")],
    );
    assert_eq!((r.status, r.body.len()), (200, f.png.len()));
    let r = request(
        srv.port,
        "GET",
        TILE,
        &[("If-Modified-Since", "yesterday-ish")],
    );
    assert_eq!(r.status, 200);
}

#[test]
fn mime_types_follow_the_op_chain_and_routes() {
    let f = fixture();
    let srv = start(f.cfg.clone(), ServerOptions::default());
    let r = get(srv.port, &format!("{TILE}&style=webp"));
    assert_eq!(r.status, 200);
    assert_eq!(r.h("content-type"), Some("image/webp"));
    assert_eq!(tile_proxy_rs::mime::sniff(&r.body), Some("image/webp"));
    let r = get(
        srv.port,
        "/map-assets/tiles/bs-vector/bs/0/14/8670/5392.pbf",
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.h("content-type"), Some("application/x-protobuf"));
    assert_eq!(r.h("cache-control"), Some("public, max-age=315360000"));
    assert_eq!(
        r.h("last-modified"),
        None,
        "map assets carry no Last-Modified in PHP"
    );
    assert_eq!(r.body, f.pbf);
    let r = request(
        srv.port,
        "GET",
        "/map-assets/tiles/bs-vector/bs/0/14/8670/5392.pbf",
        &[("If-Modified-Since", "Mon, 02 Nov 2099 00:00:00 GMT")],
    );
    assert_eq!(r.status, 200, "PHP never answers 304 for map assets");
}

#[test]
fn not_found_and_error_bodies_match_php() {
    let f = fixture();
    let srv = start(f.cfg.clone(), ServerOptions::default());
    let r = get(srv.port, "/tile-proxy.php?z=14&x=9999&y=5392");
    assert_eq!(r.status, 404);
    assert_eq!(r.body, b"tile not found");
    assert_eq!(r.h("content-type"), Some("text/html; charset=UTF-8"));
    assert!(
        f.dir.path("cache/default/14/9999/5392-.metadata").exists(),
        "PHP-equivalent lock file on 404"
    );
    let r = get(srv.port, "/tile-proxy.php?z=14&x=8670&y=5392&style=muted");
    assert_eq!(
        (r.status, r.body.as_slice()),
        (400, &b"Prefix \"muted\" not allowed"[..])
    );
    let r = get(srv.port, "/map-assets/tiles/unknown/bs/0/14/8670/5392.pbf");
    assert_eq!(
        (r.status, r.body.as_slice()),
        (400, &b"Style \"unknown\" is not configured"[..])
    );
    let r = get(
        srv.port,
        "/map-assets/tiles/bs-vector/bs/0/14/8670/5393.pbf",
    );
    assert_eq!(
        (r.status, r.body.as_slice()),
        (400, &b"Could not fetch upstream map asset"[..])
    );
    let r = get(
        srv.port,
        "/map-assets/tiles/bs-vector/bs/0/14/99999/5392.pbf",
    );
    assert_eq!(r.status, 400, "XyzTile::assertValid range check");
    let r = get(srv.port, "/map-assets/styles/bs-vector.json");
    assert_eq!(r.status, 200);
    assert_eq!(r.h("content-type"), Some("application/json"));
    let style_doc: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(
        style_doc["sources"]["bs"]["tiles"],
        json!(["/map-assets/tiles/bs-vector/bs/0/{z}/{x}/{y}.pbf"])
    );
    assert_eq!(
        style_doc["metadata"]["ol:webfonts"],
        json!("/map-assets/fonts/bs-vector/{font-family}/{fontweight}{-fontstyle}.css")
    );
}

#[test]
fn path_traversal_is_refused() {
    let f = fixture();
    let srv = start(f.cfg.clone(), ServerOptions::default());
    for target in [
        "/tile-proxy.php?z=14&x=8670&y=..%2F..%2F..%2F..%2Fetc%2Fpasswd",
        "/tile-proxy.php?z=14&x=../../..&y=5392",
        "/tile-proxy.php?z=..&x=8670&y=5392",
        "/tile-proxy.php?z=14&x=8670&y=5392&style=..%2F..%2Fcache",
        "/tile-proxy.php?z=14&x=8670&y=5392%00",
    ] {
        let r = get(srv.port, target);
        assert_eq!(r.status, 400, "{target}");
    }
    let enc = php::base64url_encode(
        format!(
            "file://{}/assets/fonts/{{fontstack}}/{{range}}.pbf",
            f.dir.0.display()
        )
        .as_bytes(),
    );
    let r = get(
        srv.port,
        &format!("/map-assets/glyphs/bs-vector/{enc}/..%2F..%2F..%2Fcache%2Fx/0-255.pbf"),
    );
    assert_eq!(
        (r.status, r.body.as_slice()),
        (400, &b"Upstream URL is not allowed"[..])
    );
    // nothing was created outside the cache root
    assert!(!f.dir.path("etc").exists());
}

#[test]
fn head_returns_headers_without_body() {
    let f = fixture();
    let srv = start(f.cfg.clone(), ServerOptions::default());
    let r = request(srv.port, "HEAD", TILE, &[]);
    assert_eq!(r.status, 200);
    assert!(r.body.is_empty());
    assert_eq!(
        r.h("content-length"),
        Some(f.png.len().to_string().as_str())
    );
}

#[test]
fn lockfree_mode_serves_identical_bytes_and_headers() {
    let f = fixture();
    let locked = start(f.cfg.clone(), ServerOptions::default());
    let free = start(
        f.cfg.clone(),
        ServerOptions {
            mode: LockMode::LockFree,
            ..Default::default()
        },
    );
    for t in [
        TILE.to_string(),
        format!("{TILE}&style=webp"),
        "/map-assets/tiles/bs-vector/bs/0/14/8670/5392.pbf".into(),
    ] {
        let a = get(locked.port, &t);
        let b = get(free.port, &t);
        assert_eq!(a.status, b.status);
        assert_eq!(a.body, b.body);
        for h in [
            "content-type",
            "cache-control",
            "last-modified",
            "content-length",
        ] {
            assert_eq!(a.h(h), b.h(h), "{t} {h}");
        }
    }
}

#[test]
fn etag_extension_and_admin_stats() {
    let f = fixture();
    let srv = start(
        f.cfg.clone(),
        ServerOptions {
            etag: true,
            admin_path: Some("/__tile-proxy".into()),
            ..Default::default()
        },
    );
    let r = get(srv.port, TILE);
    let tag = r.h("etag").expect("weak ETag").to_string();
    assert!(tag.starts_with("W/\""));
    let r = request(srv.port, "GET", TILE, &[("If-None-Match", &tag)]);
    assert_eq!((r.status, r.body.len()), (304, 0));
    let r = request(
        srv.port,
        "GET",
        TILE,
        &[
            ("If-None-Match", "\"nope\""),
            ("If-Modified-Since", "Mon, 02 Nov 2026 00:00:00 GMT"),
        ],
    );
    assert_eq!(r.status, 200, "If-None-Match takes precedence");
    let r = get(
        srv.port,
        "/map-assets/tiles/bs-vector/bs/0/14/8670/5392.pbf",
    );
    let ptag = r.h("etag").unwrap().to_string();
    assert_eq!(
        request(
            srv.port,
            "GET",
            "/map-assets/tiles/bs-vector/bs/0/14/8670/5392.pbf",
            &[("If-None-Match", &ptag)]
        )
        .status,
        304
    );
    let s = get(srv.port, "/__tile-proxy/stats");
    let v: serde_json::Value = serde_json::from_slice(&s.body).unwrap();
    assert_eq!(v["mode"], "locked");
    assert!(v["touches"].as_u64().unwrap() >= 2);
    assert!(v["peakRssKb"].as_u64().unwrap() > 0);
}
