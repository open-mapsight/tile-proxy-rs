//! Cache layout + pipeline semantics, ported from ProcessorTest.php,
//! PrefixConfigTest.php, ColorKeyOpTest.php and SrcOp's metadata cooldowns.

mod common;

use common::*;
use serde_json::json;
use std::sync::atomic::Ordering;
use tile_proxy_rs::lock::set_file_times;
use tile_proxy_rs::metadata::{Metadata, Scope};
use tile_proxy_rs::pipeline::{run_pipeline, ReqArgs, RunCtx};
use tile_proxy_rs::raster::gd::{alpha, blue, red, GdImage};
use tile_proxy_rs::tile::{LockMode, TileService};

fn req(prefix: Option<&str>) -> ReqArgs {
    ReqArgs {
        z: "1".into(),
        x: "0".into(),
        y: "0".into(),
        prefix: prefix.map(String::from),
    }
}

#[test]
fn processor_merge_uses_prefix_and_writes_overlay_cache() {
    // PrefixConfigTest::testMergeUsesPrefixInOverlayUrlAndWritesOverlayCache
    let d = TempDir::new("merge");
    std::fs::write(d.path("base.png"), solid_png(10, 10, 0, 0, 255, 0)).unwrap();
    std::fs::write(d.path("style-a.png"), solid_png(10, 10, 255, 0, 0, 0)).unwrap();
    std::fs::write(d.path("style-b.png"), solid_png(10, 10, 0, 255, 0, 0)).unwrap();
    let ops = json!([
        {"cacheServerName": "src", "urls": [format!("file://{}", d.s("base.png"))], "mimeType": "image/png",
         "cacheBrowserTtl": 3600, "cacheServerTtl": 86400},
        {"op": "merge", "ops": [{"cacheServerName": "overlay", "urls": [format!("file://{}/{{prefix}}.png", d.0.display())],
         "mimeType": "image/png", "cacheBrowserTtl": 3600, "cacheServerTtl": 86400}]}
    ]);
    let ops: Vec<&serde_json::Value> = ops.as_array().unwrap().iter().collect();
    for style in ["style-a", "style-b"] {
        let cache_path = d.s(&format!("cache/{style}/1/0/0"));
        let mut meta = Metadata::new(format!("{cache_path}-.metadata"));
        let mut ctx = RunCtx::new(now());
        let res = run_pipeline(
            &ops,
            &req(Some(style)),
            &cache_path,
            &Scope::root().child("test"),
            &mut meta,
            &mut ctx,
        )
        .unwrap();
        assert!(res.failure.is_none());
        let overlay = std::fs::read(format!("{cache_path}-overlay-0")).unwrap();
        assert_eq!(
            overlay,
            std::fs::read(d.path(&format!("{style}.png"))).unwrap()
        );
        // the base tile is checkpointed at step 0 by the merge op
        assert!(std::path::Path::new(&format!("{cache_path}-src-0")).exists());
    }
}

#[test]
fn merge_transparency_blends_like_gd() {
    // ProcessorTest::testProcessorMergeTransparency
    let d = TempDir::new("blend");
    std::fs::write(d.path("base.png"), solid_png(10, 10, 0, 0, 255, 0)).unwrap();
    std::fs::write(d.path("overlay.png"), solid_png(10, 10, 255, 0, 0, 64)).unwrap();
    let ops = json!([
        {"cacheServerName": "base", "urls": [format!("file://{}", d.s("base.png"))], "mimeType": "image/png",
         "cacheBrowserTtl": 3600, "cacheServerTtl": 86400},
        {"op": "merge", "ops": [{"cacheServerName": "overlay", "urls": [format!("file://{}", d.s("overlay.png"))],
         "mimeType": "image/png", "cacheBrowserTtl": 3600, "cacheServerTtl": 86400}]}
    ]);
    let ops: Vec<&serde_json::Value> = ops.as_array().unwrap().iter().collect();
    let cache = d.s("cache");
    let mut meta = Metadata::new(d.path("meta.json"));
    let mut ctx = RunCtx::new(now());
    let mut res = run_pipeline(
        &ops,
        &req(None),
        &cache,
        &Scope::root().child("test"),
        &mut meta,
        &mut ctx,
    )
    .unwrap();
    assert!(res.failure.is_none(), "Expected merge to succeed");
    let img = GdImage::from_png(res.get_data().unwrap()).unwrap();
    let p = img.get(0, 0);
    assert!(red(p) > 0 && blue(p) < 255);
    assert_eq!(
        (red(p), blue(p), alpha(p)),
        (126, 128, 0),
        "gdAlphaBlend result"
    );
}

#[test]
fn merge_with_missing_overlay_is_skipped_gracefully() {
    // ProcessorTest::testProcessorMergeWithFailureGraceful (sub-pipeline failure → base tile)
    let d = TempDir::new("mergefail");
    std::fs::write(d.path("base.png"), solid_png(4, 4, 1, 2, 3, 0)).unwrap();
    let cfg = ops_config(
        &d,
        json!([
            {"cacheServerName": "base", "urls": [format!("file://{}", d.s("base.png"))], "mimeType": "image/png",
             "cacheBrowserTtl": 3600, "cacheServerTtl": 86400},
            {"op": "merge", "ops": [{"cacheServerName": "overlay", "urls": [], "mimeType": "image/png",
             "cacheBrowserTtl": 60, "cacheServerTtl": 86400}]}
        ]),
        json!({}),
    );
    let svc = TileService::new(cfg, LockMode::Locked);
    let r = svc.handle(&q("z=1&x=0&y=0"), None, now()).unwrap();
    assert_eq!(r.body.unwrap(), std::fs::read(d.path("base.png")).unwrap());
    assert_eq!(
        r.cache_browser_ttl,
        Some(300),
        "a failed merge shortens the browser TTL to cacheBrowserTtlFail (tile-proxy 2.8.0)"
    );
}

#[test]
fn warm_merge_reads_final_step_with_step0_last_modified() {
    let d = TempDir::new("warmmerge");
    std::fs::write(d.path("base.png"), solid_png(4, 4, 0, 0, 255, 0)).unwrap();
    std::fs::write(d.path("over.png"), solid_png(4, 4, 255, 0, 0, 64)).unwrap();
    let cfg = ops_config(
        &d,
        json!([
            {"cacheServerName": "base", "urls": [format!("file://{}", d.s("base.png"))], "mimeType": "image/png",
             "cacheBrowserTtl": 3600, "cacheServerTtl": 86400},
            {"op": "merge", "ops": [{"cacheServerName": "over", "urls": [format!("file://{}", d.s("over.png"))],
             "mimeType": "image/png", "cacheBrowserTtl": 600, "cacheServerTtl": 86400}]}
        ]),
        json!({}),
    );
    let svc = TileService::new(cfg, LockMode::Locked);
    let cold = svc.handle(&q("z=1&x=0&y=0"), None, now()).unwrap();
    for f in [
        "1/0/0-base-0",
        "1/0/0-base-1",
        "1/0/0-over-0",
        "1/0/0-.metadata",
    ] {
        assert!(d.path(&format!("cache/{f}")).exists(), "{f}");
    }
    assert_eq!(
        cold.cache_browser_ttl,
        Some(600),
        "min(base, overlay) browser TTL"
    );
    let t0 = now() - 100;
    set_file_times(&d.path("cache/1/0/0-base-0"), t0, t0).unwrap();
    let warm = svc.handle(&q("z=1&x=0&y=0"), None, now()).unwrap();
    assert_eq!(
        warm.body.unwrap(),
        std::fs::read(d.path("cache/1/0/0-base-1")).unwrap()
    );
    assert_eq!(
        warm.cache_mtime,
        Some(t0),
        "Last-Modified is the step-0 mtime (PHP caches it in SrcOp)"
    );
    assert_eq!(
        svc.stats.upstream_fetches.load(Ordering::Relaxed),
        2,
        "cold: base + overlay; warm: none"
    );
}

#[test]
fn processor_runs_color_key_and_warm_hits_skip_work() {
    // ColorKeyOpTest::testProcessorRunsColorKeyOp + testInvokeSkipsWorkOnCacheHit
    let d = TempDir::new("ck");
    std::fs::write(d.path("tile.png"), solid_png(2, 2, 0, 0, 0, 0)).unwrap();
    let cfg = ops_config(
        &d,
        json!([
            {"cacheServerName": "src", "urls": [format!("file://{}", d.s("tile.png"))], "mimeType": "image/jpeg",
             "cacheBrowserTtl": 3600, "cacheServerTtl": 86400},
            {"op": "colorKey", "colors": ["#000000"], "fromEdges": false, "cacheServerName": "keyed"}
        ]),
        json!({}),
    );
    // mimeType image/jpeg with PNG bytes: PHP's GD decodes by content; colorKey rewrites to image/png
    let svc = TileService::new(cfg, LockMode::Locked);
    let r = svc.handle(&q("z=1&x=0&y=0"), None, now()).unwrap();
    assert_eq!(r.mime_type.as_deref(), Some("image/png"));
    let img = GdImage::from_png(r.body.as_ref().unwrap()).unwrap();
    assert!(img.px.iter().all(|&p| alpha(p) == 127));
    // only the processed tile is cached (one checkpoint)
    assert!(d.path("cache/1/0/0-src-0").exists() && !d.path("cache/1/0/0-src-1").exists());
    std::fs::write(d.path("tile.png"), b"garbage that would fail decoding").unwrap();
    let warm = svc.handle(&q("z=1&x=0&y=0"), None, now()).unwrap();
    assert_eq!(
        warm.body, r.body,
        "warm hit serves cached bytes without decoding"
    );
    assert_eq!(warm.mime_type.as_deref(), Some("image/png"));
}

#[test]
fn encode_sets_mime_on_warm_hits_and_prefix_specific_ops() {
    let d = TempDir::new("enc");
    // a pre-warmed cache in PHP layout: the encode target is applied as MIME on hits
    std::fs::create_dir_all(d.path("cache/webp/3/2")).unwrap();
    std::fs::write(
        d.path("cache/webp/3/2/1-luftbild-0"),
        b"RIFF\x00\x00\x00\x00WEBPVP8 fake",
    )
    .unwrap();
    std::fs::create_dir_all(d.path("cache/default/3/2")).unwrap();
    std::fs::write(
        d.path("cache/default/3/2/1-luftbild-0"),
        b"\xff\xd8\xff\xe0jpeg",
    )
    .unwrap();
    let cfg = ops_config(
        &d,
        json!([
            {"cacheServerName": "luftbild", "urls": ["https://geoportal.example.invalid/{z}/{x}/{y}.jpg"],
             "mimeType": "image/jpeg", "cacheBrowserTtl": 86400, "cacheServerTtl": 604800},
            {"op": "encode", "prefixes": ["webp"], "mimeType": "image/webp", "quality": 80, "cacheServerName": "luftbild-webp"}
        ]),
        json!({"prefixArgName": "fmt", "allowedPrefixes": ["default", "webp"], "defaultPrefix": "default"}),
    );
    let svc = TileService::new(cfg, LockMode::Locked);
    let webp = svc.handle(&q("z=3&x=2&y=1&fmt=webp"), None, now()).unwrap();
    assert_eq!(webp.mime_type.as_deref(), Some("image/webp"));
    assert_eq!(
        tile_proxy_rs::mime::sniff(webp.body.as_ref().unwrap()),
        Some("image/webp")
    );
    let jpg = svc.handle(&q("z=3&x=2&y=1"), None, now()).unwrap();
    assert_eq!(jpg.mime_type.as_deref(), Some("image/jpeg"));
    assert_eq!(
        svc.stats.upstream_fetches.load(Ordering::Relaxed),
        0,
        "fresh tiles never touch the network"
    );
}

#[test]
fn stale_tile_with_network_upstream_serves_stale_copy() {
    let d = TempDir::new("stale");
    std::fs::create_dir_all(d.path("cache/3/1")).unwrap();
    std::fs::write(d.path("cache/3/1/2-osm-0"), b"\x89PNG\r\n\x1a\nstale").unwrap();
    let old = now() - 10_000;
    set_file_times(&d.path("cache/3/1/2-osm-0"), old, old).unwrap();
    let cfg = ops_config(
        &d,
        json!([{"cacheServerName": "osm", "urls": ["https://tile.example.invalid/{z}/{x}/{y}.png"], "mimeType": "image/png",
                "cacheBrowserTtl": 60, "cacheServerTtl": 3600}]),
        json!({}),
    );
    let svc = TileService::new(cfg, LockMode::LockFree);
    let r = svc.handle(&q("z=3&x=1&y=2"), None, now()).unwrap();
    assert_eq!(r.body.as_deref(), Some(&b"\x89PNG\r\n\x1a\nstale"[..]));
    assert_eq!(r.cache_mtime, Some(old));
    assert_eq!(
        svc.stats.lockfree_fallbacks.load(Ordering::Relaxed),
        1,
        "stale → needs the lock (refresh attempt)"
    );
}

#[test]
fn metadata_cooldowns_follow_src_op() {
    let d = TempDir::new("cooldown");
    std::fs::create_dir_all(d.path("cache/3/1")).unwrap();
    std::fs::write(d.path("cache/3/1/2-osm-0"), b"cached").unwrap();
    let cfg = ops_config(
        &d,
        json!([{"cacheServerName": "osm", "urls": [format!("file://{}/missing.png", d.0.display())], "mimeType": "image/png",
                "cacheBrowserTtl": 3600, "cacheBrowserTtlFail": 77, "cacheServerTtl": 0}]),
        json!({}),
    );
    let svc = TileService::new(cfg, LockMode::Locked);
    let n = now();
    // 5xx within cooldown: no refresh, fail TTL, and PHP never computes cacheMTime → no Last-Modified
    std::fs::write(
        d.path("cache/3/1/2-.metadata"),
        format!("{{\"|osm|last5xx\":{}}}", n - 10),
    )
    .unwrap();
    let r = svc
        .handle(&q("z=3&x=1&y=2"), Some("Mon, 02 Nov 2099 00:00:00 GMT"), n)
        .unwrap();
    assert_eq!(r.body.as_deref(), Some(&b"cached"[..]));
    assert_eq!(r.cache_browser_ttl, Some(77));
    assert_eq!(
        r.cache_mtime, None,
        "cooldown branch skips getCacheMTime(); final step path has no file"
    );
    assert!(!r.not_modified);
    // 4xx within cooldown: browser TTL unchanged
    std::fs::write(
        d.path("cache/3/1/2-.metadata"),
        format!("{{\"|osm|last4xx\":{}}}", n - 10),
    )
    .unwrap();
    let r = svc.handle(&q("z=3&x=1&y=2"), None, n).unwrap();
    assert_eq!(r.cache_browser_ttl, Some(3600));
    assert_eq!(svc.stats.upstream_fetches.load(Ordering::Relaxed), 0);
    // cooldown expired: stale (ttl 0) → refresh attempt → file missing → stale copy with fail TTL + last5xx
    std::fs::write(
        d.path("cache/3/1/2-.metadata"),
        format!("{{\"|osm|last4xx\":{}}}", n - 7200),
    )
    .unwrap();
    let r = svc.handle(&q("z=3&x=1&y=2"), None, n + 5).unwrap();
    assert_eq!(r.body.as_deref(), Some(&b"cached"[..]));
    assert_eq!(r.cache_browser_ttl, Some(77));
    assert_eq!(svc.stats.upstream_fetches.load(Ordering::Relaxed), 1);
}

#[test]
fn missing_tile_is_404_and_creates_lock_metadata_like_php() {
    let d = TempDir::new("404");
    let cfg = ops_config(
        &d,
        json!([{"cacheServerName": "osm", "urls": [format!("file://{}/none/{{z}}/{{x}}/{{y}}.png", d.0.display())],
                "mimeType": "image/png", "cacheBrowserTtl": 60, "cacheServerTtl": 3600}]),
        json!({}),
    );
    let svc = TileService::new(cfg, LockMode::Locked);
    let r = svc.handle(&q("z=9&x=1&y=2"), None, now()).unwrap();
    assert!(r.is_not_found());
    assert!(
        d.path("cache/9/1/2-.metadata").exists(),
        "FileLock::acquire(create: true) leaves the lock file"
    );
    assert!(!d.path("cache/9/1/2-osm-0").exists());
}

#[test]
fn rust_extension_ops_are_rejected_unless_enabled() {
    let d = TempDir::new("ext");
    std::fs::write(d.path("t.png"), solid_png(2, 2, 100, 150, 200, 0)).unwrap();
    let cfg = ops_config(
        &d,
        json!([
            {"cacheServerName": "s", "urls": [format!("file://{}", d.s("t.png"))], "mimeType": "image/png",
             "cacheBrowserTtl": 60, "cacheServerTtl": 3600},
            {"op": "tint", "color": "#ff0000", "amount": 50}
        ]),
        json!({}),
    );
    let strict = TileService::new(cfg.clone(), LockMode::Locked);
    let e = strict.handle(&q("z=1&x=0&y=0"), None, now()).unwrap_err();
    assert_eq!(e.to_string(), "No op handler for `tint`");
    let mut ext = TileService::new(cfg, LockMode::Locked);
    ext.allow_rust_ops = true;
    let r = ext.handle(&q("z=1&x=0&y=0"), None, now()).unwrap();
    let img = GdImage::from_png(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(red(img.get(0, 0)), 178);
}

#[test]
fn invalid_prefix_config_and_all_ops_filtered() {
    // ProcessorTest::testInvalidPrefixesThrows / testAllOpsFilteredThrows
    let d = TempDir::new("pfx");
    let ops = json!([{"cacheServerName": "s", "prefixes": ["muted"], "urls": ["file:///x"], "mimeType": "image/png",
                      "cacheBrowserTtl": 1, "cacheServerTtl": 1}]);
    let refs: Vec<&serde_json::Value> = ops.as_array().unwrap().iter().collect();
    let mut meta = Metadata::new(d.path("m"));
    let e = run_pipeline(
        &refs,
        &req(Some("default")),
        &d.s("c"),
        &Scope::root(),
        &mut meta,
        &mut RunCtx::new(0),
    )
    .unwrap_err();
    assert_eq!(e.to_string(), "No ops configured");
}
