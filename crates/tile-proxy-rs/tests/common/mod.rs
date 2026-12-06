#![allow(dead_code)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use tile_proxy_rs::config::ProxyConfig;
use tile_proxy_rs::raster::gd::{pack, GdImage};

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A unique temp dir under `$TMPDIR`, removed on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "tile_proxy_rs_{tag}_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    pub fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
    pub fn s(&self, rel: &str) -> String {
        self.path(rel).to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The config used by CacheLockTest.php::config().
pub fn lock_test_config(dir: &TempDir, timeout: f64) -> ProxyConfig {
    ProxyConfig::from_value(json!({
        "cacheServerPath": dir.s("cache"),
        "cacheLockTimeout": timeout,
        "ops": [{
            "cacheServerName": "source",
            "urls": [format!("file://{}", dir.s("tile"))],
            "mimeType": "image/png",
            "cacheBrowserTtl": 60,
            "cacheServerTtl": 3600,
        }],
    }))
    .unwrap()
}

pub fn q(s: &str) -> Vec<(String, String)> {
    tile_proxy_rs::php::parse_query(s)
}

pub fn now() -> i64 {
    tile_proxy_rs::server::now_unix()
}

pub fn mtime(p: &Path) -> i64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).unwrap().mtime()
}

pub fn solid_png(w: usize, h: usize, r: u32, g: u32, b: u32, a7: u32) -> Vec<u8> {
    GdImage::new_filled(w, h, pack(r, g, b, a7)).to_png()
}

/// A `lock-worker` child process (port of tests/fixtures/cache-lock-worker.php).
pub struct Worker {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    pub stdout: BufReader<ChildStdout>,
}

impl Worker {
    pub fn spawn(mode: &str, path: &Path, timeout: f64, hold_us: u64) -> Worker {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tile-proxy-rs"))
            .args([
                "lock-worker",
                mode,
                &path.to_string_lossy(),
                &timeout.to_string(),
                &hold_us.to_string(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn lock-worker");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Worker {
            child,
            stdin,
            stdout,
        }
    }
    pub fn line(&mut self) -> String {
        let mut s = String::new();
        self.stdout.read_line(&mut s).unwrap();
        s
    }
    pub fn send(&mut self, s: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(s.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }
    pub fn finish(mut self) -> String {
        drop(self.stdin.take());
        let mut rest = String::new();
        self.stdout.read_to_string(&mut rest).unwrap();
        let status = self.child.wait().unwrap();
        assert!(status.success(), "worker exited with {status}");
        rest
    }
}

pub fn ops_config(dir: &TempDir, ops: Value, extra: Value) -> ProxyConfig {
    let mut root = json!({"cacheServerPath": dir.s("cache"), "ops": ops});
    if let (Some(r), Some(e)) = (root.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            r.insert(k.clone(), v.clone());
        }
    }
    ProxyConfig::from_value(root).unwrap()
}
