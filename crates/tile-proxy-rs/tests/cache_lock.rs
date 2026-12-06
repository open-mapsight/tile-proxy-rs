//! Ports of `tests/CacheLockTest.php` (+ lock-free mode and contention tests).
//! Cross-process cases use the `lock-worker` subcommand, a port of
//! `tests/fixtures/cache-lock-worker.php`.

mod common;

use common::*;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tile_proxy_rs::error::ProxyError;
use tile_proxy_rs::lock::{set_file_times, FileLock};
use tile_proxy_rs::tile::{LockMode, TileService};

fn fixture_tile() -> Vec<u8> {
    // Image sources are validated before caching (tile-proxy 2.8.0), so the fixture is a real PNG.
    solid_png(1, 1, 0, 0, 0, 0)
}

fn setup() -> TempDir {
    let d = TempDir::new("lock");
    std::fs::write(d.path("tile"), fixture_tile()).unwrap();
    d
}

fn metadata_path(d: &TempDir) -> std::path::PathBuf {
    d.path("cache/0/0/0-.metadata")
}

const ZXY: &str = "z=0&x=0&y=0";

#[test]
fn tile_request_can_wait_beyond_the_old_lock_budget() {
    let d = setup();
    let mut worker = Worker::spawn("hold", &metadata_path(&d), 0.0, 3_100_000);
    assert_eq!(worker.line(), "LOCKED\n");
    let started = Instant::now();
    let svc = TileService::new(lock_test_config(&d, 4.0), LockMode::Locked);
    let resp = svc.handle(&q(ZXY), None, now()).unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(2_500),
        "must have waited for the other process"
    );
    let expected = fixture_tile();
    assert_eq!(resp.body.as_deref(), Some(expected.as_slice()));
    assert_eq!(
        std::fs::read(d.path("cache/0/0/0-source-0")).unwrap(),
        expected
    );
    worker.finish();
}

#[test]
fn configured_timeout_is_bounded_and_closes_its_handle() {
    let d = setup();
    let lock = FileLock::acquire(&metadata_path(&d), 0.0, true)
        .unwrap()
        .expect("first lock");
    let start = Instant::now();
    let svc = TileService::new(lock_test_config(&d, 0.03), LockMode::Locked);
    match svc.handle(&q(ZXY), None, now()) {
        Err(ProxyError::Runtime(m)) => assert!(m.contains("Can not lock"), "{m}"),
        other => panic!("a competing request must time out, got {other:?}"),
    }
    assert!(start.elapsed() < Duration::from_secs(1));
    drop(lock);
    let next = FileLock::acquire(&metadata_path(&d), 0.0, true).unwrap();
    assert!(
        next.is_some(),
        "the timed-out request must not leak its handle"
    );
}

#[test]
fn pipeline_failure_releases_the_lock() {
    let d = setup();
    let mut raw = lock_test_config(&d, 0.0).raw;
    raw["ops"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"op": "unknown"}));
    let cfg = tile_proxy_rs::config::ProxyConfig::from_value(raw).unwrap();
    let svc = TileService::new(cfg, LockMode::Locked);
    match svc.handle(&q(ZXY), None, now()) {
        Err(ProxyError::Runtime(m)) => assert!(m.contains("No op handler"), "{m}"),
        other => panic!("an unknown operation must fail, got {other:?}"),
    }
    assert!(FileLock::acquire(&metadata_path(&d), 0.0, true)
        .unwrap()
        .is_some());
}

#[test]
fn waiter_cannot_use_an_unlinked_metadata_inode() {
    let d = setup();
    let meta = metadata_path(&d);
    let mut worker = Worker::spawn("wait", &meta, 0.3, 0);
    assert_eq!(worker.line(), "READY\n");
    let old_lock = FileLock::acquire(&meta, 0.0, true)
        .unwrap()
        .expect("old inode");
    let replacement = FileLock::acquire(&d.path("replacement"), 0.0, true)
        .unwrap()
        .expect("replacement");
    worker.send("GO\n");
    std::thread::sleep(Duration::from_millis(100));
    // Atomically replace the locked inode, as cleanup followed by a new request can do.
    std::fs::rename(d.path("replacement"), &meta).unwrap();
    drop(old_lock);
    assert_eq!(worker.line(), "TIMEOUT\n");
    assert_eq!(worker.finish(), "");
    drop(replacement);
    assert!(FileLock::acquire(&meta, 0.0, true).unwrap().is_some());
}

#[test]
fn zero_timeout_does_not_wait_and_missing_read_only_lock_is_not_created() {
    let d = setup();
    assert!(FileLock::acquire(&d.path("missing"), 0.0, false)
        .unwrap()
        .is_none());
    assert!(!d.path("missing").exists());
    let lock = FileLock::acquire(&metadata_path(&d), 0.0, true).unwrap();
    assert!(lock.is_some());
    let start = Instant::now();
    assert!(FileLock::acquire(&metadata_path(&d), 0.0, true)
        .unwrap()
        .is_none());
    assert!(start.elapsed() < Duration::from_millis(20));
}

#[test]
fn directory_creation_failure_is_reported_within_the_lock_budget() {
    let d = setup();
    let parent = d.path("not-a-directory");
    std::fs::write(&parent, b"blocked").unwrap();
    let start = Instant::now();
    let err = FileLock::acquire(&parent.join("metadata"), 0.03, true).unwrap_err();
    let elapsed = start.elapsed();
    assert!(
        err.to_string().contains(&*parent.to_string_lossy()),
        "{err}"
    );
    assert!(elapsed >= Duration::from_millis(30));
    assert!(elapsed < Duration::from_secs(1));
}

#[test]
fn directory_pruned_between_requests_is_recreated() {
    let d = setup();
    let meta = metadata_path(&d);
    drop(FileLock::acquire(&meta, 0.0, true).unwrap());
    std::fs::remove_dir_all(d.path("cache")).unwrap();
    let lock = FileLock::acquire(&meta, 0.2, true).unwrap();
    assert!(lock.is_some() && meta.exists());
}

#[test]
fn invalid_timeout_is_rejected() {
    let d = setup();
    for t in [-1.0, f64::INFINITY, f64::NAN] {
        let e = FileLock::acquire(&metadata_path(&d), t, true).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    }
}

#[test]
fn cache_hit_updates_metadata_access_time_without_refreshing_tile() {
    let d = setup();
    let svc = TileService::new(lock_test_config(&d, 0.0), LockMode::Locked);
    svc.handle(&q(ZXY), None, now()).unwrap();
    let tile = d.path("cache/0/0/0-source-0");
    let old = now() - 60;
    set_file_times(&tile, old, old).unwrap();
    set_file_times(&metadata_path(&d), old, old).unwrap();
    std::fs::remove_file(d.path("tile")).unwrap();

    let expected = fixture_tile();
    let resp = svc.handle(&q(ZXY), None, now()).unwrap();
    assert_eq!(resp.body.as_deref(), Some(expected.as_slice()));
    assert_eq!(mtime(&tile), old, "a warm hit must not rewrite the tile");
    assert!(
        mtime(&metadata_path(&d)) > old,
        "a warm hit must touch the metadata"
    );
    assert_eq!(
        resp.cache_mtime,
        Some(old),
        "Last-Modified comes from the cached step file"
    );
    assert_eq!(
        svc.stats
            .upstream_fetches
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

#[test]
fn lock_free_hit_skips_touch_but_miss_falls_back_to_locked_write() {
    let d = setup();
    let svc = TileService::new(lock_test_config(&d, 0.5), LockMode::LockFree);
    let expected = fixture_tile();
    // miss → locked fallback → fetch + checkpoint + metadata created
    let first = svc.handle(&q(ZXY), None, now()).unwrap();
    assert_eq!(first.body.as_deref(), Some(expected.as_slice()));
    assert!(metadata_path(&d).exists());
    assert_eq!(
        svc.stats
            .lockfree_fallbacks
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );

    let old = now() - 60;
    set_file_times(&metadata_path(&d), old, old).unwrap();
    // hit while another process holds the lock: lock-free mode must not wait
    let mut worker = Worker::spawn("hold", &metadata_path(&d), 0.0, 1_500_000);
    assert_eq!(worker.line(), "LOCKED\n");
    let start = Instant::now();
    let hit = svc.handle(&q(ZXY), None, now()).unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(200),
        "lock-free hit waited {:?}",
        start.elapsed()
    );
    assert_eq!(hit.body.as_deref(), Some(expected.as_slice()));
    assert_eq!(
        mtime(&metadata_path(&d)),
        old,
        "lock-free hits do no access-time bookkeeping"
    );
    assert_eq!(
        svc.stats
            .lockfree_hits
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    worker.finish();
}

#[test]
fn concurrent_requests_for_one_cold_tile_fetch_upstream_once() {
    // The point of the per-tile lock: N concurrent misses → 1 upstream fetch.
    let d = setup();
    let svc = Arc::new(TileService::new(
        lock_test_config(&d, 5.0),
        LockMode::Locked,
    ));
    let threads: Vec<_> = (0..16)
        .map(|_| {
            let svc = svc.clone();
            std::thread::spawn(move || svc.handle(&q(ZXY), None, now()).unwrap())
        })
        .collect();
    let expected = fixture_tile();
    for t in threads {
        let r = t.join().unwrap();
        assert_eq!(r.body.as_deref(), Some(expected.as_slice()));
    }
    assert_eq!(
        svc.stats
            .upstream_fetches
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    assert_eq!(
        svc.stats.touches.load(std::sync::atomic::Ordering::Relaxed),
        16
    );
}

#[test]
fn locked_mode_serialises_with_a_foreign_process_holding_the_tile() {
    let d = setup();
    let svc = TileService::new(lock_test_config(&d, 2.0), LockMode::Locked);
    svc.handle(&q(ZXY), None, now()).unwrap();
    let mut worker = Worker::spawn("hold", &metadata_path(&d), 0.0, 400_000);
    assert_eq!(worker.line(), "LOCKED\n");
    let start = Instant::now();
    svc.handle(&q(ZXY), None, now()).unwrap();
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_millis(250),
        "PHP-equivalent mode must wait for the holder ({waited:?})"
    );
    // 50 ms polling granularity, like FileLock.php's usleep(min(50000, …))
    assert!(waited < Duration::from_millis(900), "{waited:?}");
    worker.finish();
}

#[test]
fn yolo_on_lock_timeout_proceeds_without_the_lock() {
    let d = setup();
    let mut raw = lock_test_config(&d, 0.0).raw;
    raw["yoloOnLockTimeout"] = serde_json::json!(true);
    let svc = TileService::new(
        tile_proxy_rs::config::ProxyConfig::from_value(raw).unwrap(),
        LockMode::Locked,
    );
    let _held = FileLock::acquire(&metadata_path(&d), 0.0, true)
        .unwrap()
        .unwrap();
    let r = svc.handle(&q(ZXY), None, now()).unwrap();
    assert_eq!(r.body.as_deref(), Some(fixture_tile().as_slice()));
}

#[test]
fn lock_file_is_the_metadata_file_and_survives_inode_check() {
    let d = setup();
    let svc = TileService::new(lock_test_config(&d, 0.0), LockMode::Locked);
    svc.handle(&q(ZXY), None, now()).unwrap();
    let meta = metadata_path(&d);
    assert!(Path::new(&meta).is_file());
    assert_eq!(
        std::fs::read(&meta).unwrap(),
        b"",
        "a successful fetch leaves metadata clean (empty)"
    );
}
