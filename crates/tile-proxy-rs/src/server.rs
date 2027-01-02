//! `Proxy::run()` routing + an Axum/Hyper adapter.
//!
//! Each request is handled synchronously on Tokio's blocking pool (the same
//! blocking `flock`/`stat`/`read` sequence PHP-FPM workers perform), so both
//! locking modes pay identical scheduling overhead and differ only in the
//! lock + touch work.

use crate::config::ProxyConfig;
use crate::error::ProxyError;
use crate::http::{render, RenderOptions, WireResponse};
use crate::lock::LOCK_STATS;
use crate::mapbox;
use crate::php;
use crate::tile::{LockMode, TileService};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::Response;
use std::sync::atomic::Ordering;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub mode: LockMode,
    pub etag: bool,
    pub allow_rust_ops: bool,
    /// Allow HTTP(S) upstream fetches to loopback addresses (`127.0.0.1`, `::1`).
    pub allow_loopback_upstream: bool,
    /// Expose `GET {admin_path}/stats` (off by default: PHP has no such route).
    pub admin_path: Option<String>,
}

impl Default for ServerOptions {
    fn default() -> Self {
        ServerOptions {
            mode: LockMode::Locked,
            etag: false,
            allow_rust_ops: false,
            allow_loopback_upstream: false,
            admin_path: None,
        }
    }
}

pub struct App {
    pub tiles: TileService,
    pub opts: ServerOptions,
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl App {
    pub fn new(cfg: ProxyConfig, opts: ServerOptions) -> Self {
        let mut tiles = TileService::new(cfg, opts.mode);
        tiles.allow_rust_ops = opts.allow_rust_ops;
        tiles.allow_loopback_upstream = opts.allow_loopback_upstream;
        App { tiles, opts }
    }

    pub fn cfg(&self) -> &ProxyConfig {
        &self.tiles.cfg
    }

    /// Route one request exactly like `Proxy::run()`; `request_uri` is the raw
    /// path + query (`$_SERVER['REQUEST_URI']`).
    pub fn handle(
        &self,
        request_uri: &str,
        if_modified_since: Option<&str>,
        if_none_match: Option<&str>,
        now: i64,
    ) -> WireResponse {
        self.handle_method("GET", request_uri, if_modified_since, if_none_match, now)
    }

    /// [`Self::handle`] for any method: GET and HEAD are served (HEAD never
    /// fetches raster tiles upstream), everything else gets `405`.
    pub fn handle_method(
        &self,
        method: &str,
        request_uri: &str,
        if_modified_since: Option<&str>,
        if_none_match: Option<&str>,
        now: i64,
    ) -> WireResponse {
        let head = match method {
            "GET" => false,
            "HEAD" => true,
            _ => {
                return WireResponse {
                    status: 405,
                    headers: vec![
                        ("Allow", "GET, HEAD".into()),
                        ("Content-Type", crate::http::PHP_DEFAULT_CONTENT_TYPE.into()),
                    ],
                    body: Vec::new(),
                }
            }
        };
        let (path, query) = match request_uri.split_once('?') {
            Some((p, q)) => (p, q),
            None => (request_uri, ""),
        };
        if let Some(admin) = &self.opts.admin_path {
            if path == format!("{admin}/stats") {
                return self.stats_response();
            }
        }
        let cfg = self.cfg();
        let mb_opts = mapbox::MapboxOptions {
            allow_loopback_upstream: self.opts.allow_loopback_upstream,
        };
        let outcome = if mapbox::is_mapbox_asset_request(cfg, request_uri) {
            mapbox::handle_request_with_options(cfg, request_uri, now, mb_opts)
        } else if cfg.has_ops() {
            let q = php::parse_query(query);
            self.tiles.handle_request(&q, if_modified_since, now, head)
        } else if cfg.has_styles() {
            mapbox::handle_request_with_options(cfg, request_uri, now, mb_opts)
        } else {
            Err(ProxyError::user("No proxy configuration found"))
        };
        if let Err(ProxyError::Runtime(msg)) = &outcome {
            if cfg.log_errors {
                eprintln!("tile-proxy-rs: Request handler failed: {msg}");
            }
        }
        render(
            outcome,
            now,
            if_none_match,
            RenderOptions {
                etag: self.opts.etag,
            },
        )
    }

    fn stats_response(&self) -> WireResponse {
        let s = &self.tiles.stats;
        let (rss, hwm) = proc_status_kb();
        let json = serde_json::json!({
            "mode": self.opts.mode.as_str(),
            "requests": s.requests.load(Ordering::Relaxed),
            "lockedRuns": s.locked_runs.load(Ordering::Relaxed),
            "lockfreeHits": s.lockfree_hits.load(Ordering::Relaxed),
            "lockfreeFallbacks": s.lockfree_fallbacks.load(Ordering::Relaxed),
            "touches": s.touches.load(Ordering::Relaxed),
            "upstreamFetches": s.upstream_fetches.load(Ordering::Relaxed),
            "lock": {
                "acquired": LOCK_STATS.acquired.load(Ordering::Relaxed),
                "acquiredAfterWait": LOCK_STATS.acquired_after_wait.load(Ordering::Relaxed),
                "retries": LOCK_STATS.retries.load(Ordering::Relaxed),
                "timeouts": LOCK_STATS.timeouts.load(Ordering::Relaxed),
                "staleInode": LOCK_STATS.stale_inode.load(Ordering::Relaxed),
            },
            "rssKb": rss,
            "peakRssKb": hwm,
            "upstreamBudget": self.tiles.budget.as_ref().map(|b| serde_json::json!({
                "spentToday": b.spent_today(now_unix() as f64),
                "spent": b.stats.spent.load(Ordering::Relaxed),
                "deniedRate": b.stats.denied_rate.load(Ordering::Relaxed),
                "deniedDaily": b.stats.denied_daily.load(Ordering::Relaxed),
                "deniedDisk": b.stats.denied_disk.load(Ordering::Relaxed),
                "staleServed": b.stats.stale_served.load(Ordering::Relaxed),
            })),
        });
        WireResponse {
            status: 200,
            headers: vec![
                ("Content-Type", "application/json".into()),
                ("Cache-Control", "no-store".into()),
            ],
            body: json.to_string().into_bytes(),
        }
    }
}

/// (VmRSS, VmHWM) of this process in KiB.
pub fn proc_status_kb() -> (u64, u64) {
    proc_status_kb_of("self")
}

pub fn proc_status_kb_of(pid: &str) -> (u64, u64) {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let field = |name: &str| -> u64 {
        text.lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    (field("VmRSS:"), field("VmHWM:"))
}

fn to_axum(w: WireResponse) -> Response {
    let mut b = Response::builder().status(w.status);
    for (name, value) in &w.headers {
        b = b.header(*name, value.as_str());
    }
    b.body(Body::from(w.body)).unwrap_or_else(|_| {
        let mut r = Response::new(Body::empty());
        *r.status_mut() = axum::http::StatusCode::INTERNAL_SERVER_ERROR;
        r
    })
}

async fn handler(State(app): State<Arc<App>>, req: Request) -> Response {
    let method = req.method().as_str().to_string();
    let (uri, ims, inm) = {
        let uri = req
            .uri()
            .path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_else(|| "/".into());
        let h = req.headers();
        let get = |name: axum::http::HeaderName| {
            h.get(name).and_then(|v| v.to_str().ok()).map(String::from)
        };
        (
            uri,
            get(axum::http::header::IF_MODIFIED_SINCE),
            get(axum::http::header::IF_NONE_MATCH),
        )
    };
    drop(req);
    let wire = tokio::task::spawn_blocking(move || {
        app.handle_method(&method, &uri, ims.as_deref(), inm.as_deref(), now_unix())
    })
    .await;
    match wire {
        Ok(w) => to_axum(w),
        Err(_) => to_axum(render(
            Err(ProxyError::runtime("handler panicked")),
            now_unix(),
            None,
            RenderOptions::default(),
        )),
    }
}

pub fn router(app: Arc<App>) -> axum::Router {
    axum::Router::new().fallback(handler).with_state(app)
}

/// Bind, print `listening on ADDR` (first stdout line, parsed by the bench) and
/// serve until SIGINT/SIGTERM.
pub async fn serve(app: Arc<App>, listen: &str) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    println!("listening on {addr}");
    use std::io::Write;
    std::io::stdout().flush().ok();
    let shutdown = async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = term.recv() => {},
        }
    };
    axum::serve(listener, router(app))
        .with_graceful_shutdown(shutdown)
        .await
}
