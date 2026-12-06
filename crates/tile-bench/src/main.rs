//! `tile-bench` — deterministic corpus + loopback benchmark + parity harness for
//! tile-proxy-rs (and, on a host with PHP, the PHP tile-proxy itself).

mod client;
mod corpus;
mod load;
mod mvt;
mod parity;

use serde_json::{json, Value};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tile_proxy_rs::sha256;

const ADMIN: &str = "/__tile-proxy";

const USAGE: &str = "tile-bench — tile-proxy cache corpus + loopback HTTP benchmark

USAGE:
  tile-bench corpus [--out bench/corpus] [--tiny]
  tile-bench run    [--corpus bench/corpus] [--out bench/results/rust.json]
                    [--modes locked,lockfree] [--mixes hit,cond304,miss404,mixed,hot]
                    [--concurrency 1,8,32,64] [--duration-ms 3000] [--warmup-ms 500]
                    [--workers 4] [--repeat 1] [--server-bin PATH]
  tile-bench run    --target http://127.0.0.1:8081 --label php [--pid ROOT_PID] ...
                    (benchmark an already running server, e.g. PHP tile-proxy)
  tile-bench parity --a http://127.0.0.1:8081 --b http://127.0.0.1:8080 [--corpus DIR] [--out FILE]
  tile-bench report FILE.json [FILE.json ...]      (markdown tables)
";

struct Args(Vec<String>);

impl Args {
    fn flag(&self, n: &str) -> bool {
        self.0.iter().any(|a| a == n)
    }
    fn value(&self, n: &str) -> Option<String> {
        let mut it = self.0.iter();
        while let Some(a) = it.next() {
            if a == n {
                return it.next().cloned();
            }
            if let Some(v) = a.strip_prefix(&format!("{n}=")) {
                return Some(v.into());
            }
        }
        None
    }
    fn list(&self, n: &str, default: &str) -> Vec<String> {
        self.value(n)
            .unwrap_or_else(|| default.into())
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }
    fn num(&self, n: &str, default: u64) -> Result<u64, String> {
        self.value(n)
            .map(|v| v.parse().map_err(|_| format!("bad {n}")))
            .transpose()
            .map(|v| v.unwrap_or(default))
    }
    fn positionals(&self) -> Vec<&String> {
        let mut out = Vec::new();
        let mut skip = false;
        for a in &self.0 {
            if skip {
                skip = false;
                continue;
            }
            if a.starts_with("--") {
                skip = !a.contains('=') && !matches!(a.as_str(), "--tiny");
                continue;
            }
            out.push(a);
        }
        out
    }
}

fn read_first_line(path: &str) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn host_info() -> Value {
    let cg = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let cg_path = cg
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .unwrap_or("")
        .to_string();
    let cg_file = |f: &str| read_first_line(&format!("/sys/fs/cgroup{cg_path}/{f}"));
    let cpu_max = cg_file("cpu.max");
    let quota = cpu_max
        .split_once(' ')
        .and_then(|(q, p)| {
            Some(format!(
                "{:.0}%",
                q.parse::<f64>().ok()? / p.parse::<f64>().ok()? * 100.0
            ))
        })
        .unwrap_or_else(|| "none".into());
    json!({
        "hostname": read_first_line("/proc/sys/kernel/hostname"),
        "kernel": read_first_line("/proc/sys/kernel/osrelease"),
        "cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
        "cpuModel": std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default().lines().find(|l| l.starts_with("model name")).and_then(|l| l.split_once(':')).map(|(_, v)| v.trim().to_string()),
        "cgroup": cg_path,
        "cgroupCpuMax": cpu_max,
        "cgroupCpuQuota": quota,
        "cgroupMemoryMax": cg_file("memory.max"),
        "cpusAllowed": std::fs::read_to_string("/proc/self/status").unwrap_or_default().lines().find_map(|l| l.strip_prefix("Cpus_allowed_list:")).map(|v| v.trim().to_string()),
        "cpuGovernor": read_first_line("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
        "harness": std::env::var("TILE_BENCH_HARNESS").ok(),
    })
}

fn now_iso() -> String {
    httpdate::fmt_http_date(std::time::SystemTime::now())
}

// ---- server process ------------------------------------------------------

struct Spawned {
    child: Child,
    addr: String,
    _stdout: std::io::BufReader<std::process::ChildStdout>,
}

fn spawn_rust(bin: &Path, cfg: &Path, mode: &str, workers: u64) -> Result<Spawned, String> {
    let mut cmd = Command::new(bin);
    cmd.args(["serve", "--config"]).arg(cfg).args([
        "--listen",
        "127.0.0.1:0",
        "--admin-path",
        ADMIN,
        "--workers",
        &workers.to_string(),
    ]);
    match mode {
        "locked" => {}
        "lockfree" => {
            cmd.arg("--no-atime-lock");
        }
        other => return Err(format!("unknown mode {other:?}")),
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("{}: {e}", bin.display()))?;
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).map_err(|e| e.to_string())?;
    let addr = line
        .trim()
        .strip_prefix("listening on ")
        .ok_or_else(|| format!("server did not start: {line:?}"))?
        .to_string();
    Ok(Spawned {
        child,
        addr,
        _stdout: out,
    })
}

fn stop(mut s: Spawned) {
    unsafe {
        libc::kill(s.child.id() as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = s.child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = s.child.kill();
    let _ = s.child.wait();
}

fn admin_stats(addr: &str) -> Value {
    let mut c = client::HttpConn::new(addr);
    match c.get(&format!("{ADMIN}/stats"), &[]) {
        Ok(r) if r.status == 200 => serde_json::from_slice(&r.body).unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

fn delta(a: &Value, b: &Value) -> Value {
    let n = |v: &Value, p: &str| v.pointer(p).and_then(|x| x.as_u64()).unwrap_or(0);
    let mut out = serde_json::Map::new();
    for (k, p) in [
        ("requests", "/requests"),
        ("touches", "/touches"),
        ("lockedRuns", "/lockedRuns"),
        ("lockfreeHits", "/lockfreeHits"),
        ("lockfreeFallbacks", "/lockfreeFallbacks"),
        ("upstreamFetches", "/upstreamFetches"),
        ("locksAcquired", "/lock/acquired"),
        ("locksAfterWait", "/lock/acquiredAfterWait"),
        ("lockRetries", "/lock/retries"),
        ("lockTimeouts", "/lock/timeouts"),
    ] {
        if a.is_null() || b.is_null() {
            out.insert(k.into(), Value::Null);
        } else {
            out.insert(k.into(), json!(n(b, p).saturating_sub(n(a, p))));
        }
    }
    Value::Object(out)
}

// ---- corpus audit ----------------------------------------------------------

fn mtime(p: &Path) -> Option<i64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| m.mtime())
}

fn audit_reset(root: &Path, manifest: &Value) -> Result<(), String> {
    for nf in manifest["notFound"].as_array().unwrap() {
        let p = root.join(nf["litter"].as_str().unwrap());
        if p.exists() {
            std::fs::remove_file(&p).map_err(|e| e.to_string())?;
        }
    }
    corpus::reset_times(&root.join("cache"))?;
    Ok(())
}

fn audit_after(root: &Path, manifest: &Value) -> Value {
    let tiles = manifest["tiles"].as_array().unwrap();
    let touched = tiles
        .iter()
        .filter_map(|t| t["metadataFile"].as_str())
        .filter(|m| {
            mtime(&root.join(m))
                .map(|t| t != corpus::MTIME)
                .unwrap_or(false)
        })
        .count();
    let with_meta = tiles
        .iter()
        .filter(|t| t["metadataFile"].is_string())
        .count();
    let modified = tiles
        .iter()
        .filter(|t| {
            let p = root.join(t["cacheFile"].as_str().unwrap());
            let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            mtime(&p) != Some(corpus::MTIME) || size != t["bytes"].as_u64().unwrap()
        })
        .count();
    let litter = manifest["notFound"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| root.join(n["litter"].as_str().unwrap()).exists())
        .count();
    let files = corpus::files_under(&root.join("cache"));
    let tmp = files
        .iter()
        .filter(|f| f.to_string_lossy().contains(".tmp-"))
        .count();
    json!({
        "metadataFilesTouched": touched, "metadataFiles": with_meta,
        "cacheFilesModified": modified, "notFoundLockFilesCreated": litter,
        "tempFilesLeft": tmp, "cacheFilesTotal": files.len(),
    })
}

fn load_bodies(root: &Path, manifest: &Value) -> Result<Vec<Vec<u8>>, String> {
    manifest["tiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            let p = root.join(t["cacheFile"].as_str().unwrap());
            let b = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            if sha256::hex_digest(&b) != t["sha256"].as_str().unwrap() {
                return Err(format!(
                    "{} does not match the manifest (regenerate the corpus)",
                    p.display()
                ));
            }
            Ok(b)
        })
        .collect()
}

// ---- run -------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn bench_server(
    label: &str,
    mode: &str,
    addr: &str,
    base: &str,
    pid: Option<u32>,
    admin: bool,
    manifest: &Value,
    bodies: &Arc<Vec<Vec<u8>>>,
    args: &Args,
) -> Result<Value, String> {
    let sample = |pid: Option<u32>| pid.map(load::tree_sample).unwrap_or(Value::Null);
    let idle = sample(pid);
    eprintln!("[{label}] parity pass on {addr}{base} …");
    let par = parity::check_server(addr, base, manifest, label.starts_with("rust"));
    let checks = par["checks"].as_object().unwrap();
    let total: u64 = checks
        .values()
        .map(|v| v["checked"].as_u64().unwrap())
        .sum();
    let ok: u64 = checks.values().map(|v| v["match"].as_u64().unwrap()).sum();
    eprintln!(
        "[{label}] parity {ok}/{total} checks OK{}",
        if par["ok"] == true {
            ""
        } else {
            "  ← FAILURES"
        }
    );
    for f in par["failures"].as_array().unwrap().iter().take(8) {
        eprintln!("    {}", f.as_str().unwrap_or(""));
    }
    let after_parity = sample(pid);

    let mixes = load::mixes(
        manifest,
        base,
        &args.list("--mixes", "hit,cond304,miss404,mixed,hot"),
    )?;
    let conc: Vec<usize> = args
        .list("--concurrency", "1,8,32,64")
        .iter()
        .map(|c| c.parse().map_err(|_| format!("bad concurrency {c}")))
        .collect::<Result<_, _>>()?;
    let window = load::Window {
        warmup: Duration::from_millis(args.num("--warmup-ms", 500)?),
        measure: Duration::from_millis(args.num("--duration-ms", 3000)?),
    };
    let seed = args.num("--seed", 20261205)?;
    let repeat = args.num("--repeat", 1)?.max(1);
    let mut scenarios = Vec::new();
    for mix in &mixes {
        for &c in &conc {
            let mut runs = Vec::new();
            for rep in 0..repeat {
                let s0 = if admin {
                    admin_stats(addr)
                } else {
                    Value::Null
                };
                let mut res = load::run_scenario(
                    addr,
                    mix,
                    bodies,
                    c,
                    &window,
                    seed.wrapping_add(rep * 7919),
                    || sample(pid),
                );
                let s1 = if admin {
                    admin_stats(addr)
                } else {
                    Value::Null
                };
                let reqs = res["requests"].as_f64().unwrap_or(0.0);
                if pid.is_some() {
                    let cpu = res["serverAfter"]["cpuS"].as_f64().unwrap_or(0.0)
                        - res["serverBefore"]["cpuS"].as_f64().unwrap_or(0.0);
                    res["serverCpuS"] = json!((cpu * 1000.0).round() / 1000.0);
                    res["serverCpuUsPerReq"] = json!(if reqs > 0.0 {
                        (cpu / reqs * 1e6 * 10.0).round() / 10.0
                    } else {
                        0.0
                    });
                    res["serverCores"] =
                        json!((cpu / window.measure.as_secs_f64() * 100.0).round() / 100.0);
                    res["serverRssKb"] = res["serverAfter"]["rssKb"].clone();
                }
                res["counters"] = delta(&s0, &s1);
                runs.push(res);
            }
            // report the median-throughput repetition, keep the spread of all of them
            let all_rps: Vec<Value> = runs.iter().map(|r| r["rps"].clone()).collect();
            let all_p99: Vec<Value> = runs.iter().map(|r| r["latencyMs"]["p99"].clone()).collect();
            let errors: u64 = runs.iter().map(|r| r["errors"].as_u64().unwrap_or(0)).sum();
            let mismatches: u64 = runs
                .iter()
                .map(|r| r["mismatches"].as_u64().unwrap_or(0))
                .sum();
            runs.sort_by(|a, b| {
                a["rps"]
                    .as_f64()
                    .unwrap_or(0.0)
                    .total_cmp(&b["rps"].as_f64().unwrap_or(0.0))
            });
            let mut res = runs.swap_remove(runs.len() / 2);
            res["repeat"] = json!({"runs": repeat, "rps": all_rps, "p99Ms": all_p99, "errors": errors, "mismatches": mismatches, "picked": "median rps"});
            res["description"] = json!(mix.description);
            let l = &res["latencyMs"];
            eprintln!(
                "[{label}] {:>8} c={:>2} {:>8} req/s  p50 {:>7.3}  p95 {:>7.3}  p99 {:>8.3} ms  cpu {:>6} µs/req  err {} mism {}",
                mix.name, c, res["rps"], l["p50"].as_f64().unwrap(), l["p95"].as_f64().unwrap(), l["p99"].as_f64().unwrap(),
                res["serverCpuUsPerReq"], res["errors"], res["mismatches"]
            );
            scenarios.push(res);
        }
    }
    let fin = sample(pid);
    let stats = if admin {
        admin_stats(addr)
    } else {
        Value::Null
    };
    Ok(json!({
        "label": label,
        "mode": mode,
        "addr": addr,
        "idle": idle,
        "afterParity": after_parity,
        "final": fin,
        "peakRssKb": fin["peakRssKb"],
        "adminStats": stats,
        "parity": par,
        "scenarios": scenarios,
        "window": {"warmupMs": window.warmup.as_millis() as u64, "measureMs": window.measure.as_millis() as u64},
    }))
}

fn cmd_run(args: &Args) -> Result<(), String> {
    let root = PathBuf::from(
        args.value("--corpus")
            .unwrap_or_else(|| "bench/corpus".into()),
    );
    let manifest = corpus::load_manifest(&root)?;
    let bodies = Arc::new(load_bodies(&root, &manifest)?);
    eprintln!(
        "corpus {} — {} tiles, {} bytes, fingerprint {}",
        root.display(),
        bodies.len(),
        manifest["totalBytes"],
        &manifest["fingerprint"].as_str().unwrap()[..16]
    );
    let mut servers = Vec::new();
    let label_default;
    if let Some(target) = args.value("--target") {
        let (addr, base) = client::parse_base_url(&target)?;
        let label = args.value("--label").unwrap_or_else(|| "external".into());
        label_default = label.clone();
        let pid = args
            .value("--pid")
            .map(|p| p.parse::<u32>().map_err(|_| "bad --pid".to_string()))
            .transpose()?;
        audit_reset(&root, &manifest)?;
        let mut s = bench_server(
            &label, "external", &addr, &base, pid, false, &manifest, &bodies, args,
        )?;
        s["cacheAudit"] = audit_after(&root, &manifest);
        servers.push(s);
    } else {
        label_default = "rust".into();
        let bin = match args.value("--server-bin") {
            Some(b) => PathBuf::from(b),
            None => std::env::current_exe()
                .map_err(|e| e.to_string())?
                .with_file_name("tile-proxy-rs"),
        };
        let workers = args.num("--workers", 4)?;
        for mode in args.list("--modes", "locked,lockfree") {
            audit_reset(&root, &manifest)?;
            let srv = spawn_rust(&bin, &root.join("config.jsonc"), &mode, workers)?;
            let label = format!("rust-{mode}");
            let res = bench_server(
                &label,
                &mode,
                &srv.addr.clone(),
                "",
                Some(srv.child.id()),
                true,
                &manifest,
                &bodies,
                args,
            );
            stop(srv);
            let mut s = res?;
            s["cacheAudit"] = audit_after(&root, &manifest);
            s["workers"] = json!(workers);
            eprintln!("[{label}] cache audit {}", s["cacheAudit"]);
            servers.push(s);
        }
        audit_reset(&root, &manifest)?;
    }
    let out = PathBuf::from(
        args.value("--out")
            .unwrap_or_else(|| format!("bench/results/{label_default}.json")),
    );
    let result = json!({
        "generator": concat!("tile-bench ", env!("CARGO_PKG_VERSION")),
        "finishedAt": now_iso(),
        "host": host_info(),
        "corpus": {"root": root.display().to_string(), "counts": manifest["counts"], "totalBytes": manifest["totalBytes"], "fingerprint": manifest["fingerprint"]},
        "client": {"kind": "closed-loop keep-alive HTTP/1.1, one OS thread + one connection per client", "seed": args.num("--seed", 20261205)?},
        "servers": servers,
    });
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    std::fs::write(&out, serde_json::to_string_pretty(&result).unwrap())
        .map_err(|e| e.to_string())?;
    eprintln!("wrote {}", out.display());
    let bad = result["servers"].as_array().unwrap().iter().any(|s| {
        s["parity"]["ok"] != true && s["label"].as_str().unwrap_or("").starts_with("rust")
            || s["scenarios"].as_array().unwrap().iter().any(|x| {
                x["repeat"]["mismatches"].as_u64() != Some(0)
                    || x["repeat"]["errors"].as_u64() != Some(0)
            })
    });
    if bad {
        return Err("parity failures or mismatching responses (see results JSON)".into());
    }
    Ok(())
}

fn cmd_parity(args: &Args) -> Result<(), String> {
    let root = PathBuf::from(
        args.value("--corpus")
            .unwrap_or_else(|| "bench/corpus".into()),
    );
    let manifest = corpus::load_manifest(&root)?;
    let a = client::parse_base_url(&args.value("--a").ok_or("missing --a URL")?)?;
    let b = client::parse_base_url(&args.value("--b").ok_or("missing --b URL")?)?;
    let res = parity::compare((&a.0, &a.1), (&b.0, &b.1), &manifest);
    let text = serde_json::to_string_pretty(&json!({"a": args.value("--a"), "b": args.value("--b"), "comparedAt": now_iso(), "result": res})).unwrap();
    match args.value("--out") {
        Some(o) => std::fs::write(&o, &text).map_err(|e| e.to_string())?,
        None => println!("{text}"),
    }
    for (k, v) in res["checks"].as_object().unwrap() {
        eprintln!("  {k:<28} {}/{}", v["match"], v["checked"]);
    }
    for d in res["expectedDivergences"].as_array().unwrap() {
        eprintln!(
            "  expected divergence {:<32} {} vs {} ({})",
            d["name"].as_str().unwrap(),
            d["a"],
            d["b"],
            d["kind"].as_str().unwrap()
        );
    }
    if res["ok"] == true {
        eprintln!("parity OK");
        Ok(())
    } else {
        Err(format!("parity differences: {}", res["failures"]))
    }
}

fn cmd_report(files: &[&String]) -> Result<(), String> {
    for f in files {
        let v: Value =
            serde_json::from_str(&std::fs::read_to_string(f).map_err(|e| format!("{f}: {e}"))?)
                .map_err(|e| e.to_string())?;
        println!("### {f}\n");
        println!(
            "host `{}` · {} CPUs · cgroup CPU quota {} · memory.max {} · {}\n",
            v["host"]["hostname"].as_str().unwrap_or("?"),
            v["host"]["cpus"],
            v["host"]["cgroupCpuQuota"].as_str().unwrap_or("?"),
            v["host"]["cgroupMemoryMax"].as_str().unwrap_or("?"),
            v["finishedAt"].as_str().unwrap_or("")
        );
        let servers = v["servers"].as_array().unwrap();
        println!(
            "| server | parity checks | peak RSS | idle RSS | metadata touched | 404 lock files |"
        );
        println!("|---|---|---|---|---|---|");
        for s in servers {
            let checks = s["parity"]["checks"].as_object().unwrap();
            let total: u64 = checks
                .values()
                .map(|x| x["checked"].as_u64().unwrap())
                .sum();
            let ok: u64 = checks.values().map(|x| x["match"].as_u64().unwrap()).sum();
            println!(
                "| {} | {ok}/{total} | {:.1} MiB | {:.1} MiB | {}/{} | {} |",
                s["label"].as_str().unwrap(),
                s["peakRssKb"].as_f64().unwrap_or(0.0) / 1024.0,
                s["idle"]["rssKb"].as_f64().unwrap_or(0.0) / 1024.0,
                s["cacheAudit"]["metadataFilesTouched"],
                s["cacheAudit"]["metadataFiles"],
                s["cacheAudit"]["notFoundLockFilesCreated"]
            );
        }
        println!();
        let header: Vec<String> = servers
            .iter()
            .map(|s| s["label"].as_str().unwrap().to_string())
            .collect();
        println!(
            "| mix | clients | {} |",
            header
                .iter()
                .map(|h| format!("{h} req/s | {h} p50 / p95 / p99 ms | {h} µs CPU/req"))
                .collect::<Vec<_>>()
                .join(" | ")
        );
        println!("|---|---|{}", "---|".repeat(header.len() * 3));
        let first = servers[0]["scenarios"].as_array().unwrap();
        for (i, sc) in first.iter().enumerate() {
            let mut row = format!(
                "| {} | {} |",
                sc["mix"].as_str().unwrap(),
                sc["concurrency"]
            );
            for s in servers {
                let x = &s["scenarios"][i];
                let l = &x["latencyMs"];
                row.push_str(&format!(
                    " {} | {:.3} / {:.3} / {:.3} | {} |",
                    x["rps"],
                    l["p50"].as_f64().unwrap_or(0.0),
                    l["p95"].as_f64().unwrap_or(0.0),
                    l["p99"].as_f64().unwrap_or(0.0),
                    x["serverCpuUsPerReq"]
                ));
            }
            println!("{row}");
        }
        println!();
    }
    Ok(())
}

fn run(args: Args) -> Result<(), String> {
    let pos = args.positionals();
    match pos.first().map(|s| s.as_str()) {
        Some("corpus") => {
            let out = PathBuf::from(args.value("--out").unwrap_or_else(|| "bench/corpus".into()));
            let spec = if args.flag("--tiny") {
                corpus::Spec::tiny()
            } else {
                corpus::Spec::full()
            };
            let t = Instant::now();
            let m = corpus::build(&out, &spec)?;
            println!(
                "corpus {} — {} tiles ({} raster, {} ink, {} pbf), {} not-found URLs, {} bytes, fingerprint {} ({:.1}s)",
                out.display(), m["counts"]["tiles"], m["counts"]["raster"], m["counts"]["ink"], m["counts"]["pbf"], m["counts"]["notFound"],
                m["totalBytes"], m["fingerprint"].as_str().unwrap(), t.elapsed().as_secs_f64()
            );
            Ok(())
        }
        Some("run") => cmd_run(&args),
        Some("parity") => cmd_parity(&args),
        Some("report") => cmd_report(&pos[1..]),
        _ => Err(USAGE.into()),
    }
}

fn main() -> ExitCode {
    let args = Args(std::env::args().skip(1).collect());
    if args.flag("--help") || args.flag("-h") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tile-bench: {e}");
            ExitCode::from(2)
        }
    }
}
