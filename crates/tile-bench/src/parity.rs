//! Byte-exact body (SHA-256) + header parity against the corpus manifest, and
//! pairwise comparison of two live servers (e.g. PHP vs Rust).

use crate::client::{HttpConn, Resp};
use crate::corpus::LAST_MODIFIED;
use serde_json::{json, Map, Value};
use tile_proxy_rs::{php, sha256};

/// One request of the parity set.
#[derive(Debug, Clone)]
pub struct Probe {
    pub kind: String,
    pub name: String,
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub entry: Value,
}

pub fn probe_set(manifest: &Value) -> Vec<Probe> {
    let mut out = Vec::new();
    for e in manifest["tiles"].as_array().unwrap() {
        let url = e["url"].as_str().unwrap().to_string();
        out.push(Probe {
            kind: "tile".into(),
            name: url.clone(),
            method: "GET",
            url: url.clone(),
            headers: vec![],
            entry: e.clone(),
        });
        out.push(Probe {
            kind: "conditional".into(),
            name: url.clone(),
            method: "GET",
            url,
            headers: vec![("If-Modified-Since".into(), LAST_MODIFIED.into())],
            entry: e.clone(),
        });
    }
    for e in manifest["notFound"].as_array().unwrap() {
        let url = e["url"].as_str().unwrap().to_string();
        out.push(Probe {
            kind: "notFound".into(),
            name: url.clone(),
            method: "GET",
            url,
            headers: vec![],
            entry: e.clone(),
        });
    }
    for p in manifest["probes"].as_array().unwrap() {
        let headers = p["headers"]
            .as_object()
            .map(|h| {
                h.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                    .collect()
            })
            .unwrap_or_default();
        out.push(Probe {
            kind: "probe".into(),
            name: p["name"].as_str().unwrap().into(),
            method: "GET",
            url: p["url"].as_str().unwrap().into(),
            headers,
            entry: p.clone(),
        });
    }
    let first = &manifest["tiles"][0];
    out.push(Probe {
        kind: "head".into(),
        name: "HEAD raster".into(),
        method: "HEAD",
        url: first["url"].as_str().unwrap().into(),
        headers: vec![],
        entry: first.clone(),
    });
    out
}

pub fn send(conn: &mut HttpConn, base: &str, p: &Probe) -> Result<(Resp, i64), String> {
    let hdrs: Vec<(&str, &str)> = p
        .headers
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let now = tile_proxy_rs::server::now_unix();
    conn.request(p.method, &format!("{base}{}", p.url), &hdrs)
        .map(|r| (r, now))
        .map_err(|e| format!("{} {}: {e}", p.method, p.url))
}

#[derive(Default)]
struct Tally {
    checks: Map<String, Value>,
    failures: Vec<String>,
}

impl Tally {
    fn check(&mut self, what: &str, ok: bool, detail: impl FnOnce() -> String) {
        let e = self
            .checks
            .entry(what.to_string())
            .or_insert_with(|| json!({"checked": 0, "match": 0}));
        e["checked"] = json!(e["checked"].as_u64().unwrap() + 1);
        if ok {
            e["match"] = json!(e["match"].as_u64().unwrap() + 1);
        } else if self.failures.len() < 40 {
            self.failures.push(format!("{what}: {}", detail()));
        }
    }
    fn all_ok(&self) -> bool {
        self.checks.values().all(|v| v["checked"] == v["match"])
    }
}

fn expires_ok(r: &Resp, sent_at: i64, max_age: i64) -> bool {
    let base = r.header("date").and_then(php::strtotime).unwrap_or(sent_at);
    match r.header("expires").and_then(php::strtotime) {
        Some(exp) => (exp - base - max_age).abs() <= 2,
        None => false,
    }
}

fn header_dump(r: &Resp) -> Value {
    let skip = ["date", "connection", "keep-alive", "host", "x-powered-by"];
    Value::Array(
        r.headers
            .iter()
            .filter(|(k, _)| !skip.contains(&k.to_ascii_lowercase().as_str()))
            .map(|(k, v)| json!([k, v]))
            .collect(),
    )
}

/// Check one server against the manifest expectations (PHP HttpResponse semantics).
pub fn check_server(addr: &str, base: &str, manifest: &Value, rust_expectations: bool) -> Value {
    let mut conn = HttpConn::new(addr);
    let mut t = Tally::default();
    let mut samples = Map::new();
    let mut probes = Vec::new();
    for p in probe_set(manifest) {
        let (r, sent) = match send(&mut conn, base, &p) {
            Ok(x) => x,
            Err(e) => {
                t.check("transport", false, || e);
                continue;
            }
        };
        let e = &p.entry;
        match p.kind.as_str() {
            "tile" => {
                let is_pbf = e["kind"] == "pbf";
                t.check("status 200", r.status == 200, || {
                    format!("{} → {}", p.url, r.status)
                });
                t.check(
                    "body sha256",
                    sha256::hex_digest(&r.body) == e["sha256"].as_str().unwrap(),
                    || p.url.clone(),
                );
                t.check(
                    "Content-Type",
                    r.header("content-type") == e["contentType"].as_str(),
                    || format!("{} {:?}", p.url, r.header("content-type")),
                );
                t.check(
                    "Cache-Control",
                    r.header("cache-control") == e["cacheControl"].as_str(),
                    || format!("{} {:?}", p.url, r.header("cache-control")),
                );
                t.check(
                    "Last-Modified",
                    r.header("last-modified") == e["lastModified"].as_str(),
                    || format!("{} {:?}", p.url, r.header("last-modified")),
                );
                t.check(
                    "Content-Length",
                    r.header("content-length") == Some(e["bytes"].to_string().as_str()),
                    || p.url.clone(),
                );
                t.check(
                    "Expires",
                    expires_ok(&r, sent, e["maxAge"].as_i64().unwrap()),
                    || format!("{} {:?}", p.url, r.header("expires")),
                );
                t.check(
                    "no ETag (PHP sends none)",
                    r.header("etag").is_none(),
                    || p.url.clone(),
                );
                let key = if is_pbf {
                    "pbf200"
                } else if e["kind"] == "ink" {
                    "ink200"
                } else {
                    "raster200"
                };
                samples.entry(key).or_insert_with(
                    || json!({"url": p.url, "status": r.status, "headers": header_dump(&r)}),
                );
            }
            "conditional" => {
                if e["conditional304"] == true {
                    t.check("IMS → 304", r.status == 304, || {
                        format!("{} → {}", p.url, r.status)
                    });
                    t.check("304 empty body", r.body.is_empty(), || p.url.clone());
                    t.check(
                        "304 keeps Last-Modified",
                        r.header("last-modified") == Some(LAST_MODIFIED),
                        || p.url.clone(),
                    );
                    t.check(
                        "304 keeps Cache-Control",
                        r.header("cache-control") == e["cacheControl"].as_str(),
                        || p.url.clone(),
                    );
                    samples.entry("raster304").or_insert_with(
                        || json!({"url": p.url, "status": r.status, "headers": header_dump(&r)}),
                    );
                } else {
                    t.check(
                        "map asset ignores IMS (200)",
                        r.status == 200
                            && sha256::hex_digest(&r.body) == e["sha256"].as_str().unwrap(),
                        || format!("{} → {}", p.url, r.status),
                    );
                }
            }
            "notFound" => {
                t.check("404 status", r.status == 404, || {
                    format!("{} → {}", p.url, r.status)
                });
                t.check("404 body", r.body == b"tile not found", || {
                    String::from_utf8_lossy(&r.body).into_owned()
                });
                t.check(
                    "404 Content-Type",
                    r.header("content-type") == Some("text/html; charset=UTF-8"),
                    || format!("{:?}", r.header("content-type")),
                );
                samples.entry("notFound404").or_insert_with(|| json!({"url": p.url, "status": r.status, "headers": header_dump(&r), "body": String::from_utf8_lossy(&r.body)}));
            }
            "head" => {
                t.check("HEAD no body", r.status == 200 && r.body.is_empty(), || {
                    format!("{}", r.status)
                });
                t.check(
                    "HEAD Content-Length",
                    r.header("content-length") == Some(e["bytes"].to_string().as_str()),
                    || format!("{:?}", r.header("content-length")),
                );
            }
            _ => {
                let exp = if rust_expectations {
                    &e["rust"]
                } else {
                    &e["php"]
                };
                let status_ok = exp["status"].as_u64() == Some(r.status as u64);
                let body_ok = exp["body"]
                    .as_str()
                    .map(|b| r.body == b.as_bytes())
                    .unwrap_or(true);
                if exp["divergence"].is_null() || rust_expectations {
                    t.check("probe status/body", status_ok && body_ok, || {
                        format!(
                            "{} → {} {:?}",
                            p.name,
                            r.status,
                            String::from_utf8_lossy(&r.body)
                        )
                    });
                }
                probes.push(json!({
                    "name": p.name, "url": p.url, "status": r.status,
                    "body": String::from_utf8_lossy(&r.body.iter().take(120).cloned().collect::<Vec<u8>>()),
                    "expected": exp, "phpExpected": e["php"], "rustExpected": e["rust"], "ok": status_ok && body_ok,
                }));
            }
        }
    }
    json!({"ok": t.all_ok(), "checks": t.checks, "failures": t.failures, "probes": probes, "samples": samples, "connects": conn.connects})
}

fn norm_headers(r: &Resp, sent: i64) -> Map<String, Value> {
    let mut m = Map::new();
    for h in [
        "content-type",
        "cache-control",
        "last-modified",
        "content-length",
        "etag",
    ] {
        m.insert(
            h.into(),
            r.header(h).map(|v| json!(v)).unwrap_or(Value::Null),
        );
    }
    // Expires is relative to the response time; compare the TTL it encodes
    let base = r.header("date").and_then(php::strtotime).unwrap_or(sent);
    m.insert(
        "expires-ttl".into(),
        r.header("expires")
            .and_then(php::strtotime)
            .map(|e| json!(((e - base) as f64 / 5.0).round() * 5.0))
            .unwrap_or(Value::Null),
    );
    m
}

/// Pairwise comparison of two servers over the full probe set.
pub fn compare(a: (&str, &str), b: (&str, &str), manifest: &Value) -> Value {
    let (mut ca, mut cb) = (HttpConn::new(a.0), HttpConn::new(b.0));
    let mut t = Tally::default();
    let mut divergences = Vec::new();
    for p in probe_set(manifest) {
        let (ra, rb) = match (send(&mut ca, a.1, &p), send(&mut cb, b.1, &p)) {
            (Ok(x), Ok(y)) => (x, y),
            (x, y) => {
                t.check("transport", false, || {
                    format!("{}: {:?} / {:?}", p.url, x.err(), y.err())
                });
                continue;
            }
        };
        let expected_divergence = p.entry["php"]["divergence"].as_str();
        let same_status = ra.0.status == rb.0.status;
        let same_body = sha256::hex_digest(&ra.0.body) == sha256::hex_digest(&rb.0.body);
        if let Some(kind) = expected_divergence {
            divergences.push(json!({"name": p.name, "kind": kind, "a": ra.0.status, "b": rb.0.status, "same": same_status && same_body}));
            continue;
        }
        t.check(&format!("{} status", p.kind), same_status, || {
            format!("{} {} vs {}", p.url, ra.0.status, rb.0.status)
        });
        t.check(&format!("{} body sha256", p.kind), same_body, || {
            p.url.clone()
        });
        let (ha, hb) = (norm_headers(&ra.0, ra.1), norm_headers(&rb.0, rb.1));
        for (k, va) in &ha {
            if p.method == "HEAD" && k == "content-length" {
                continue;
            }
            // PHP's built-in server omits Content-Length on 4xx/5xx responses (using
            // Connection: close EOF framing), whereas Hyper always frames bodies with
            // Content-Length. Body byte equality is already verified via SHA-256 above.
            if k == "content-length"
                && ra.0.status >= 400
                && (va.is_null() || hb.get(k) == Some(&Value::Null))
            {
                continue;
            }
            t.check(k, Some(va) == hb.get(k), || {
                format!(
                    "{} {k}: {va} vs {}",
                    p.url,
                    hb.get(k).unwrap_or(&Value::Null)
                )
            });
        }
    }
    json!({"ok": t.all_ok(), "checks": t.checks, "failures": t.failures, "expectedDivergences": divergences})
}
