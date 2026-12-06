//! Closed-loop load generator: N keep-alive clients, each on its own OS thread,
//! issue requests back-to-back for a fixed window after a warm-up. Every
//! response is validated (status + byte-compare against the corpus bodies).

use crate::client::HttpConn;
use crate::corpus::LAST_MODIFIED;
use serde_json::{json, Value};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03 | 1)
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[derive(Clone)]
pub enum Expect {
    Body(usize),
    Empty,
    NotFound,
}

#[derive(Clone)]
pub struct Req {
    pub target: String,
    pub ims: bool,
    pub status: u16,
    pub expect: Expect,
}

pub struct Mix {
    pub name: String,
    pub description: String,
    /// (weight, requests)
    pub groups: Vec<(u32, Vec<Req>)>,
}

impl Mix {
    fn pick(&self, rng: &mut Rng) -> &Req {
        let total: u32 = self.groups.iter().map(|g| g.0).sum();
        let mut r = (rng.next() % total as u64) as u32;
        for (w, reqs) in &self.groups {
            if r < *w {
                return &reqs[rng.below(reqs.len())];
            }
            r -= w;
        }
        unreachable!()
    }
}

/// Builds the scenario mixes from the manifest. `bodies[i]` is the expected
/// body of `manifest.tiles[i]`.
pub fn mixes(manifest: &Value, base: &str, names: &[String]) -> Result<Vec<Mix>, String> {
    let tiles = manifest["tiles"].as_array().unwrap();
    let hit: Vec<Req> = tiles
        .iter()
        .enumerate()
        .map(|(i, e)| Req {
            target: format!("{base}{}", e["url"].as_str().unwrap()),
            ims: false,
            status: 200,
            expect: Expect::Body(i),
        })
        .collect();
    let cond: Vec<Req> = tiles
        .iter()
        .filter(|e| e["conditional304"] == true)
        .map(|e| Req {
            target: format!("{base}{}", e["url"].as_str().unwrap()),
            ims: true,
            status: 304,
            expect: Expect::Empty,
        })
        .collect();
    let nf: Vec<Req> = manifest["notFound"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| Req {
            target: format!("{base}{}", e["url"].as_str().unwrap()),
            ims: false,
            status: 404,
            expect: Expect::NotFound,
        })
        .collect();
    // 8 hottest raster tiles (z15 around Burgplatz)
    let mut hot_idx: Vec<usize> = tiles
        .iter()
        .enumerate()
        .filter(|(_, e)| e["kind"] == "raster" && e["z"] == 15)
        .map(|(i, _)| i)
        .collect();
    hot_idx.truncate(8);
    let hot: Vec<Req> = hot_idx.iter().map(|&i| hit[i].clone()).collect();
    let mut out = Vec::new();
    for n in names {
        let m = match n.as_str() {
            "hit" => Mix {
                name: n.clone(),
                description: format!(
                    "warm 200s, uniform over all {} corpus tiles (PNG + ink + PBF)",
                    hit.len()
                ),
                groups: vec![(1, hit.clone())],
            },
            "cond304" => Mix {
                name: n.clone(),
                description: format!("If-Modified-Since → 304 over {} raster tiles", cond.len()),
                groups: vec![(1, cond.clone())],
            },
            "miss404" => Mix {
                name: n.clone(),
                description: format!("{} tiles without upstream → 404", nf.len()),
                groups: vec![(1, nf.clone())],
            },
            "mixed" => Mix {
                name: n.clone(),
                description: "80% warm 200 / 15% conditional 304 / 5% 404".into(),
                groups: vec![(80, hit.clone()), (15, cond.clone()), (5, nf.clone())],
            },
            "hot" => Mix {
                name: n.clone(),
                description: format!(
                    "all clients on the same {} raster tiles (per-tile lock contention)",
                    hot.len()
                ),
                groups: vec![(1, hot.clone())],
            },
            other => {
                return Err(format!(
                    "unknown mix {other:?} (hit, cond304, miss404, mixed, hot)"
                ))
            }
        };
        if m.groups.iter().any(|g| g.1.is_empty()) {
            return Err(format!("mix {n} has an empty request group"));
        }
        out.push(m);
    }
    Ok(out)
}

#[derive(Default)]
struct ThreadOut {
    lat_us: Vec<u32>,
    bytes: u64,
    errors: u64,
    mismatches: u64,
    connects: u64,
    first_error: Option<String>,
}

pub struct Window {
    pub warmup: Duration,
    pub measure: Duration,
}

/// Runs one (mix, concurrency) scenario. `sampler` is called at the start and
/// the end of the measurement window (server CPU/RSS snapshots).
pub fn run_scenario<F: FnMut() -> Value>(
    addr: &str,
    mix: &Mix,
    bodies: &Arc<Vec<Vec<u8>>>,
    clients: usize,
    window: &Window,
    seed: u64,
    mut sampler: F,
) -> Value {
    let barrier = Arc::new(Barrier::new(clients + 1));
    let mix = Arc::new(Mix {
        name: mix.name.clone(),
        description: mix.description.clone(),
        groups: mix.groups.clone(),
    });
    let start_at = Arc::new(std::sync::Mutex::new(None::<Instant>));
    let handles: Vec<_> = (0..clients)
        .map(|c| {
            let (barrier, mix, bodies, start_at, addr) = (
                barrier.clone(),
                mix.clone(),
                bodies.clone(),
                start_at.clone(),
                addr.to_string(),
            );
            let (warm, meas) = (window.warmup, window.measure);
            std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn(move || {
                    let mut conn = HttpConn::new(&addr);
                    let mut rng = Rng::new(seed ^ ((c as u64 + 1) << 20));
                    let mut out = ThreadOut {
                        lat_us: Vec::with_capacity(1 << 16),
                        ..Default::default()
                    };
                    barrier.wait();
                    let t0 = start_at.lock().unwrap().unwrap();
                    let (t_warm, t_end) = (t0 + warm, t0 + warm + meas);
                    let ims = [("If-Modified-Since", LAST_MODIFIED)];
                    loop {
                        let begin = Instant::now();
                        if begin >= t_end {
                            break;
                        }
                        let req = mix.pick(&mut rng);
                        let r = conn.get(&req.target, if req.ims { &ims } else { &[] });
                        let done = Instant::now();
                        let measured = begin >= t_warm && done <= t_end;
                        match r {
                            Ok(resp) => {
                                let ok = resp.status == req.status
                                    && match req.expect {
                                        Expect::Body(i) => resp.body == bodies[i],
                                        Expect::Empty => resp.body.is_empty(),
                                        Expect::NotFound => resp.body == b"tile not found",
                                    };
                                if measured {
                                    out.lat_us.push(
                                        (done - begin).as_micros().min(u32::MAX as u128) as u32,
                                    );
                                    out.bytes += resp.body.len() as u64;
                                    if !ok {
                                        out.mismatches += 1;
                                    }
                                }
                                if !ok && out.first_error.is_none() {
                                    out.first_error = Some(format!(
                                        "{} → {} ({} bytes)",
                                        req.target,
                                        resp.status,
                                        resp.body.len()
                                    ));
                                }
                            }
                            Err(e) => {
                                if measured {
                                    out.errors += 1;
                                }
                                if out.first_error.is_none() {
                                    out.first_error = Some(format!("{}: {e}", req.target));
                                }
                                std::thread::sleep(Duration::from_millis(2));
                            }
                        }
                    }
                    out.connects = conn.connects;
                    out
                })
                .expect("spawn client thread")
        })
        .collect();
    // all clients connected lazily on first request; start the clock together
    *start_at.lock().unwrap() = Some(Instant::now() + Duration::from_millis(20));
    barrier.wait();
    let t0 = start_at.lock().unwrap().unwrap();
    sleep_until(t0 + window.warmup);
    let before = sampler();
    sleep_until(t0 + window.warmup + window.measure);
    let after = sampler();
    let outs: Vec<ThreadOut> = handles
        .into_iter()
        .map(|h| h.join().expect("client thread"))
        .collect();

    let mut lat: Vec<u32> = outs.iter().flat_map(|o| o.lat_us.iter().cloned()).collect();
    lat.sort_unstable();
    let n = lat.len();
    let pct = |p: f64| -> f64 {
        if n == 0 {
            return 0.0;
        }
        let idx = ((p * n as f64).ceil() as usize).clamp(1, n) - 1;
        lat[idx] as f64 / 1000.0
    };
    let secs = window.measure.as_secs_f64();
    let mean = if n == 0 {
        0.0
    } else {
        lat.iter().map(|&v| v as f64).sum::<f64>() / n as f64 / 1000.0
    };
    let r3 = |v: f64| (v * 1000.0).round() / 1000.0;
    let errors: u64 = outs.iter().map(|o| o.errors).sum();
    let mismatches: u64 = outs.iter().map(|o| o.mismatches).sum();
    let first_error = outs.iter().find_map(|o| o.first_error.clone());
    json!({
        "mix": mix.name,
        "concurrency": clients,
        "measureS": secs,
        "requests": n,
        "rps": (n as f64 / secs).round(),
        "mbPerS": r3(outs.iter().map(|o| o.bytes).sum::<u64>() as f64 / secs / 1e6),
        "latencyMs": {"p50": r3(pct(0.50)), "p95": r3(pct(0.95)), "p99": r3(pct(0.99)), "p999": r3(pct(0.999)), "max": r3(pct(1.0)), "mean": r3(mean)},
        "errors": errors,
        "mismatches": mismatches,
        "firstError": first_error,
        "connects": outs.iter().map(|o| o.connects).sum::<u64>(),
        "serverBefore": before,
        "serverAfter": after,
    })
}

fn sleep_until(t: Instant) {
    let now = Instant::now();
    if t > now {
        std::thread::sleep(t - now);
    }
}

// ---- /proc helpers -------------------------------------------------------

pub fn clk_tck() -> f64 {
    let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if v > 0 {
        v as f64
    } else {
        100.0
    }
}

/// (ppid, utime+stime ticks, num_threads) from /proc/PID/stat.
pub fn proc_stat(pid: u32) -> Option<(u32, u64, u64)> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &s[s.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ppid = f.get(1)?.parse().ok()?;
    let ticks = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    let threads = f.get(17)?.parse().ok()?;
    Some((ppid, ticks, threads))
}

/// `root` and all of its descendants (PHP's built-in server forks workers).
pub fn process_tree(root: u32) -> Vec<u32> {
    let mut all: Vec<(u32, u32)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            if let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) {
                if let Some((ppid, _, _)) = proc_stat(pid) {
                    all.push((pid, ppid));
                }
            }
        }
    }
    let mut tree = vec![root];
    let mut i = 0;
    while i < tree.len() {
        let p = tree[i];
        tree.extend(all.iter().filter(|(_, pp)| *pp == p).map(|(c, _)| *c));
        i += 1;
    }
    tree
}

/// CPU seconds, RSS, peak RSS (VmHWM summed over the tree), thread count.
pub fn tree_sample(root: u32) -> Value {
    let tck = clk_tck();
    let mut cpu = 0u64;
    let (mut rss, mut hwm, mut threads, mut procs) = (0u64, 0u64, 0u64, 0u64);
    for pid in process_tree(root) {
        if let Some((_, t, th)) = proc_stat(pid) {
            cpu += t;
            threads += th;
            procs += 1;
        }
        let (r, h) = tile_proxy_rs::server::proc_status_kb_of(&pid.to_string());
        rss += r;
        hwm += h;
    }
    json!({"cpuS": cpu as f64 / tck, "rssKb": rss, "peakRssKb": hwm, "threads": threads, "processes": procs})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rng_is_deterministic_and_spreads() {
        let (mut a, mut b) = (Rng::new(7), Rng::new(7));
        let xs: Vec<u64> = (0..5).map(|_| a.next()).collect();
        assert_eq!(xs, (0..5).map(|_| b.next()).collect::<Vec<_>>());
        let mut hist = [0u32; 8];
        let mut r = Rng::new(1);
        for _ in 0..8000 {
            hist[r.below(8)] += 1;
        }
        assert!(hist.iter().all(|&h| (800..1200).contains(&h)), "{hist:?}");
    }

    #[test]
    fn proc_sampling_sees_this_process() {
        let me = std::process::id();
        let s = tree_sample(me);
        assert!(s["rssKb"].as_u64().unwrap() > 0);
        assert!(s["threads"].as_u64().unwrap() >= 1);
        assert!(process_tree(me).contains(&me));
    }
}
