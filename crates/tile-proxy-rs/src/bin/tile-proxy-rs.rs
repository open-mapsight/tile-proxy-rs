//! `tile-proxy-rs` command-line entry point.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use tile_proxy_rs::config::ProxyConfig;
use tile_proxy_rs::raster::{ops, synth, GdImage};
use tile_proxy_rs::server::{self, App, ServerOptions};
use tile_proxy_rs::tile::{get_cache_path, get_req_args, metadata_path, LockMode};
use tile_proxy_rs::{golden, php, sha256};

const USAGE: &str = "tile-proxy-rs — Rust tile & Mapbox style proxy compatible with PHP tile-proxy

USAGE:
  tile-proxy-rs serve --config FILE.jsonc [--listen 127.0.0.1:8080] [--no-atime-lock]
                      [--etag] [--allow-rust-ops] [--allow-loopback-upstream]
                      [--workers N] [--admin-path /__tile-proxy]
  tile-proxy-rs check-config FILE.jsonc
  tile-proxy-rs prune --config FILE.jsonc --max-age-days N
  tile-proxy-rs cache-path --config FILE.jsonc --query 'z=15&x=17341&y=10784[&prefix=..]'
  tile-proxy-rs apply-ops --ops OPS.json --in IN.png --out OUT.png
  tile-proxy-rs synth --z Z --x X --y Y --out OUT.png [--ops OPS.json]
  tile-proxy-rs golden --out golden.json [--png-dir DIR]
  tile-proxy-rs --version

ENVIRONMENT:
  TILE_PROXY_CONFIG          fallback for `serve --config`
  TILE_PROXY_LISTEN          fallback for `serve --listen` (default 127.0.0.1:8080)

MODES:
  default                    PHP-equivalent: per-tile flock + metadata read + touch() on every request
  --no-atime-lock            lock-free warm hits (no flock, no touch); misses/stale tiles fall back
                             to the locked path so cache writes stay mutually exclusive
  --etag                     add weak ETags + If-None-Match (PHP sends no ETag; off for parity)
  --allow-rust-ops           accept tint/recolor/brightness/contrast/opacity/grayscale ops
                             (the PHP Processor rejects them with \"No op handler\")
  --allow-loopback-upstream  permit HTTP(S) upstream fetches to loopback addresses (127.0.0.1, ::1)

PRUNE:
  Port of PHP CachePruner::prune(): deletes raster cache step files written more than N days
  ago, then their -.metadata lock files once no step is left. Skips tiles in use, symlinks
  and the Mapbox asset cache; never contacts upstream.
";

struct Args(Vec<String>);

impl Args {
    fn flag(&self, name: &str) -> bool {
        self.0.iter().any(|a| a == name)
    }
    fn value(&self, name: &str) -> Option<String> {
        let mut it = self.0.iter();
        while let Some(a) = it.next() {
            if a == name {
                return it.next().cloned();
            }
            if let Some(v) = a.strip_prefix(&format!("{name}=")) {
                return Some(v.to_string());
            }
        }
        None
    }
    fn req(&self, name: &str) -> Result<String, String> {
        self.value(name).ok_or_else(|| format!("missing {name}"))
    }
    fn positional(&self, idx: usize) -> Option<&String> {
        self.0.iter().filter(|a| !a.starts_with("--")).nth(idx)
    }
}

fn read_ops(path_or_json: &str) -> Result<Vec<serde_json::Value>, String> {
    let text = if path_or_json.trim_start().starts_with('[') {
        path_or_json.to_string()
    } else {
        std::fs::read_to_string(path_or_json).map_err(|e| format!("{path_or_json}: {e}"))?
    };
    let v = tile_proxy_rs::jsonc::parse(&text).map_err(|e| e.to_string())?;
    match v {
        serde_json::Value::Array(a) => Ok(a),
        serde_json::Value::Object(o) => match o.get("ops") {
            // a full config: skip the src op
            Some(serde_json::Value::Array(a)) => Ok(a.iter().skip(1).cloned().collect()),
            _ => Err("expected an ops array or a config with `ops`".into()),
        },
        _ => Err("expected an ops array".into()),
    }
}

fn run(args: Args) -> Result<(), String> {
    match args.positional(0).map(String::as_str) {
        Some("serve") => {
            let cfg_path = args
                .value("--config")
                .or_else(|| {
                    std::env::var("TILE_PROXY_CONFIG")
                        .ok()
                        .filter(|v| !v.is_empty())
                })
                .ok_or_else(|| "missing --config".to_string())?;
            let cfg =
                ProxyConfig::from_file(&PathBuf::from(&cfg_path)).map_err(|e| e.to_string())?;
            let opts = ServerOptions {
                mode: if args.flag("--no-atime-lock") {
                    LockMode::LockFree
                } else {
                    LockMode::Locked
                },
                etag: args.flag("--etag"),
                allow_rust_ops: args.flag("--allow-rust-ops"),
                allow_loopback_upstream: args.flag("--allow-loopback-upstream"),
                admin_path: args.value("--admin-path"),
            };
            let listen = args
                .value("--listen")
                .or_else(|| {
                    std::env::var("TILE_PROXY_LISTEN")
                        .ok()
                        .filter(|v| !v.is_empty())
                })
                .unwrap_or_else(|| "127.0.0.1:8080".into());
            let workers: usize = args
                .value("--workers")
                .map(|w| w.parse().map_err(|_| "bad --workers".to_string()))
                .transpose()?
                .unwrap_or_else(|| {
                    std::thread::available_parallelism()
                        .map(|n| n.get().min(4))
                        .unwrap_or(2)
                });
            let blocking: usize = args
                .value("--blocking-threads")
                .and_then(|v| v.parse().ok())
                .unwrap_or(128);
            eprintln!(
                "tile-proxy-rs: mode={} etag={} rust-ops={} workers={} blocking-threads={} config={}",
                opts.mode.as_str(),
                opts.etag,
                opts.allow_rust_ops,
                workers,
                blocking,
                cfg_path
            );
            let app = Arc::new(App::new(cfg, opts));
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(workers)
                .max_blocking_threads(blocking)
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(server::serve(app, &listen))
                .map_err(|e| e.to_string())
        }
        Some("check-config") => {
            let p = args
                .positional(1)
                .cloned()
                .or_else(|| args.value("--config"))
                .ok_or("missing config path")?;
            let cfg = ProxyConfig::from_file(&PathBuf::from(&p)).map_err(|e| e.to_string())?;
            let ops = cfg.ops();
            println!("config OK: {p}");
            println!(
                "  cacheServerPath   {}",
                cfg.cache_server_path.as_deref().unwrap_or("-")
            );
            println!("  cacheLockTimeout  {}s", cfg.cache_lock_timeout);
            println!("  raster ops        {}", ops.len());
            for (i, op) in ops.iter().enumerate() {
                let name = op.get("op").and_then(|v| v.as_str()).unwrap_or("src");
                let ext = if ops::is_rust_extension(name) {
                    "  [Rust extension: PHP rejects]"
                } else {
                    ""
                };
                println!("    #{i} {name}{ext}");
            }
            match &cfg.raster_access {
                Some(a) => println!(
                    "  rasterAccess      zoom {}..{}, tileBounds {}, buffer {}  [Rust extension]",
                    a.min_zoom.map_or("-".into(), |z| z.to_string()),
                    a.max_zoom.map_or("-".into(), |z| z.to_string()),
                    a.tile_bounds.map_or("-".into(), |b| format!("{b:?}")),
                    a.tile_bounds_buffer
                ),
                None => println!("  rasterAccess      -"),
            }
            match &cfg.upstream_budget {
                Some(b) => println!(
                    "  upstreamBudget    {}/s, burst {}, per day {}, min free {}, state {}  [Rust extension]",
                    b.per_second,
                    b.burst,
                    b.per_day.map_or("-".into(), |d| d.to_string()),
                    b.min_free_bytes.map_or("-".into(), |d| d.to_string()),
                    b.state_file
                        .as_ref()
                        .map_or("-".into(), |p| p.display().to_string())
                ),
                None => println!("  upstreamBudget    -"),
            }
            println!(
                "  styles            {}",
                cfg.get("styles")
                    .and_then(|s| s.as_object())
                    .map(|o| o.len())
                    .unwrap_or(0)
            );
            println!(
                "  mapAssetBasePath  {}",
                if cfg.map_asset_base_path.is_empty() {
                    "-"
                } else {
                    &cfg.map_asset_base_path
                }
            );
            Ok(())
        }
        Some("prune") => {
            let cfg = ProxyConfig::from_file(&PathBuf::from(args.req("--config")?))
                .map_err(|e| e.to_string())?;
            let days: i64 = args
                .req("--max-age-days")?
                .parse()
                .map_err(|_| "bad --max-age-days".to_string())?;
            let root = cfg
                .cache_server_path
                .as_deref()
                .ok_or("config has no cacheServerPath")?;
            let n = tile_proxy_rs::prune::prune(
                root,
                days.checked_mul(86_400).ok_or("bad --max-age-days")?,
                server::now_unix(),
            )
            .map_err(|e| e.to_string())?;
            println!("{n} files removed");
            Ok(())
        }
        Some("cache-path") => {
            let cfg = ProxyConfig::from_file(&PathBuf::from(args.req("--config")?))
                .map_err(|e| e.to_string())?;
            let q = php::parse_query(&args.req("--query")?);
            let a = get_req_args(&cfg, &q).map_err(|e| e.to_string())?;
            let p = get_cache_path(&cfg, &a);
            println!("metadata  {}", metadata_path(&p));
            println!("step-0    {p}-<cacheServerName>-0");
            Ok(())
        }
        Some("apply-ops") => {
            let ops_list = read_ops(&args.req("--ops")?)?;
            let input = std::fs::read(args.req("--in")?).map_err(|e| e.to_string())?;
            let mut img = GdImage::from_png(&input).map_err(|e| e.to_string())?;
            ops::apply_op_list(&mut img, &ops_list)?;
            std::fs::write(args.req("--out")?, img.to_png()).map_err(|e| e.to_string())?;
            println!("rgbaSha256 {}", sha256::hex_digest(&img.to_rgba8()));
            Ok(())
        }
        Some("synth") => {
            let p = |n: &str| -> Result<u32, String> {
                args.req(n)?.parse().map_err(|_| format!("bad {n}"))
            };
            let mut img = synth::render_tile(p("--z")?, p("--x")?, p("--y")?);
            if let Some(o) = args.value("--ops") {
                ops::apply_op_list(&mut img, &read_ops(&o)?)?;
            }
            let bytes = if img
                .px
                .iter()
                .all(|&px| tile_proxy_rs::raster::gd::alpha(px) == 0)
            {
                img.to_png_rgb()
            } else {
                img.to_png()
            };
            std::fs::write(args.req("--out")?, bytes).map_err(|e| e.to_string())?;
            println!("rgbaSha256 {}", sha256::hex_digest(&img.to_rgba8()));
            Ok(())
        }
        Some("golden") => {
            let g = golden::build()?;
            let out = args.req("--out")?;
            if let Some(dir) = PathBuf::from(&out).parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            std::fs::write(&out, serde_json::to_string_pretty(&g).unwrap())
                .map_err(|e| e.to_string())?;
            if let Some(dir) = args.value("--png-dir") {
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let tiles = golden::golden_tiles();
                for (name, idx, list) in golden::golden_cases() {
                    let (z, x, y) = tiles[idx];
                    let mut img = synth::render_tile(z, x, y);
                    ops::apply_op_list(&mut img, list.as_array().unwrap())?;
                    std::fs::write(format!("{dir}/{name}.png"), img.to_png())
                        .map_err(|e| e.to_string())?;
                }
            }
            println!(
                "wrote {out} ({} cases)",
                g["cases"].as_array().map(|a| a.len()).unwrap_or(0)
            );
            Ok(())
        }
        // Port of tests/fixtures/cache-lock-worker.php (used by the lock tests):
        //   lock-worker hold|wait PATH TIMEOUT HOLD_MICROSECONDS
        Some("lock-worker") => {
            use std::io::{BufRead, Write};
            let mode = args.positional(1).cloned().ok_or("mode")?;
            let path = args.positional(2).cloned().ok_or("path")?;
            let timeout: f64 = args
                .positional(3)
                .and_then(|v| v.parse().ok())
                .ok_or("timeout")?;
            let hold_us: u64 = args.positional(4).and_then(|v| v.parse().ok()).unwrap_or(0);
            let stdin = std::io::stdin();
            let mut line = String::new();
            if mode == "wait" {
                println!("READY");
                std::io::stdout().flush().ok();
                stdin.lock().read_line(&mut line).ok();
            }
            let lock =
                tile_proxy_rs::lock::FileLock::acquire(std::path::Path::new(&path), timeout, true)
                    .map_err(|e| e.to_string())?;
            println!("{}", if lock.is_some() { "LOCKED" } else { "TIMEOUT" });
            std::io::stdout().flush().ok();
            if let Some(mut l) = lock {
                if mode == "hold" {
                    std::thread::sleep(std::time::Duration::from_micros(hold_us));
                } else {
                    line.clear();
                    stdin.lock().read_line(&mut line).ok();
                }
                l.release();
            }
            Ok(())
        }
        _ => Err(USAGE.to_string()),
    }
}

fn main() -> ExitCode {
    let args = Args(std::env::args().skip(1).collect());
    if args.flag("--version") || args.flag("-V") {
        println!("tile-proxy-rs {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.flag("--help") || args.flag("-h") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
    }
}
