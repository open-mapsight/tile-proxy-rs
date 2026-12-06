//! Port of `UpstreamFetcher.php` + `UpstreamFetchResult.php` with async
//! HTTP/HTTPS fetching (via `reqwest` + `rustls`/`ring`), configurable timeouts,
//! header forwarding, proxy support, Content-Type verification, per-hop redirect
//! validation, and SSRF protection (blocking loopback, private, link-local,
//! CGNAT, multicast, and reserved IP ranges unless explicitly permitted).

use crate::mapbox;
use crate::php;
use ipnet::IpNet;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, COOKIE, LOCATION,
    PROXY_AUTHORIZATION, USER_AGENT,
};
use reqwest::redirect::Policy as RedirectPolicy;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::Duration;
use url::{Host, Url};

pub const DEFAULT_TIMEOUT_SECS: f64 = 30.0;
pub const DEFAULT_CONNECT_TIMEOUT_SECS: f64 = 10.0;
pub const DEFAULT_MAX_REDIRECTS: usize = 5;
pub const DEFAULT_USER_AGENT: &str = concat!("tile-proxy-rs/", env!("CARGO_PKG_VERSION"));

/// Port of `UpstreamFetchResult.php`.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchResult {
    pub body: Option<Vec<u8>>,
    pub status_code: Option<u16>,
    pub transport_failed: bool,
    pub content_type_mismatch: bool,
    pub error: Option<String>,
}

impl FetchResult {
    pub fn ok(body: Vec<u8>, status_code: u16) -> Self {
        FetchResult {
            body: Some(body),
            status_code: Some(status_code),
            transport_failed: false,
            content_type_mismatch: false,
            error: None,
        }
    }

    pub fn http_error(status_code: u16) -> Self {
        FetchResult {
            body: None,
            status_code: Some(status_code),
            transport_failed: false,
            content_type_mismatch: false,
            error: None,
        }
    }

    pub fn transport_error(msg: impl Into<String>) -> Self {
        FetchResult {
            body: None,
            status_code: None,
            transport_failed: true,
            content_type_mismatch: false,
            error: Some(msg.into()),
        }
    }

    pub fn content_type_mismatch(status_code: u16) -> Self {
        FetchResult {
            body: None,
            status_code: Some(status_code),
            transport_failed: false,
            content_type_mismatch: true,
            error: Some("content type mismatch".into()),
        }
    }

    pub fn is_success(&self) -> bool {
        !self.transport_failed
            && !self.content_type_mismatch
            && self.body.as_ref().is_some_and(|b| !b.is_empty())
    }
}

/// Parsed `upstreamHttp` configuration (`UpstreamFetcher::guzzleOptionsFromHttpConfig`
/// plus SSRF policy controls).
#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamHttpConfig {
    pub proxy: Option<String>,
    /// Explicit proxy bypass rules (`upstreamHttp.noProxy` / `no_proxy`), matching
    /// curl/reqwest `NO_PROXY` syntax. When `None`, falls back to `NO_PROXY`/`no_proxy` env vars.
    pub no_proxy: Option<String>,
    /// Explicitly disable environment proxies (`HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`),
    /// set when `upstreamHttp.proxy` is `false` or `""`.
    pub disable_env_proxy: bool,
    pub timeout: Option<f64>,
    pub connect_timeout: Option<f64>,
    pub allow_redirects: bool,
    pub max_redirects: usize,
    pub headers: Vec<(String, String)>,
    /// Allow connections to loopback addresses (`127.0.0.0/8`, `::1`). Disabled by default.
    pub allow_loopback: bool,
    /// Allow connections to private/link-local/reserved IPs. Disabled by default.
    pub allow_private_ips: bool,
    /// Optional explicit host allowlist for HTTP/HTTPS upstreams.
    pub allowed_hosts: Option<Vec<String>>,
    /// Explicit CIDR ranges allowed even if private/loopback.
    pub allowed_cidrs: Vec<IpNet>,
    /// Explicit CIDR ranges always blocked (takes precedence over `allowed_cidrs`).
    pub blocked_cidrs: Vec<IpNet>,
}

impl Default for UpstreamHttpConfig {
    fn default() -> Self {
        UpstreamHttpConfig {
            proxy: None,
            no_proxy: None,
            disable_env_proxy: false,
            timeout: None,
            connect_timeout: None,
            allow_redirects: true,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            headers: Vec::new(),
            allow_loopback: false,
            allow_private_ips: false,
            allowed_hosts: None,
            allowed_cidrs: Vec::new(),
            blocked_cidrs: Vec::new(),
        }
    }
}

impl UpstreamHttpConfig {
    /// Parse `$cfg['upstreamHttp']` (matching `UpstreamFetcher::guzzleOptionsFromHttpConfig`).
    pub fn from_value(val: Option<&Value>) -> Self {
        let mut cfg = Self::default();
        let Some(Value::Object(m)) = val else {
            return cfg;
        };

        match m.get("proxy") {
            Some(Value::String(p)) if !p.is_empty() => {
                cfg.proxy = Some(p.clone());
            }
            Some(Value::String(_)) | Some(Value::Bool(false)) => {
                cfg.disable_env_proxy = true;
            }
            _ => {}
        }

        if let Some(v) = m.get("noProxy").or_else(|| m.get("no_proxy")) {
            match v {
                Value::String(s) => cfg.no_proxy = Some(s.clone()),
                Value::Array(_) => {
                    if let Some(vals) = php::array_values(v) {
                        let joined = vals
                            .into_iter()
                            .filter_map(|x| x.as_str())
                            .collect::<Vec<_>>()
                            .join(",");
                        cfg.no_proxy = Some(joined);
                    }
                }
                Value::Bool(false) => cfg.no_proxy = Some(String::new()),
                _ => {}
            }
        }

        if let Some(v) = m.get("timeout").filter(|v| !v.is_null()) {
            let t = php::to_float(v);
            if t.is_finite() && t > 0.0 {
                cfg.timeout = Some(t);
            }
        }

        if let Some(v) = m.get("connect_timeout").filter(|v| !v.is_null()) {
            let t = php::to_float(v);
            if t.is_finite() && t > 0.0 {
                cfg.connect_timeout = Some(t);
            }
        }

        if let Some(v) = m.get("allow_redirects") {
            match v {
                Value::Bool(b) => cfg.allow_redirects = *b,
                Value::Object(rm) => {
                    cfg.allow_redirects = true;
                    if let Some(max) = rm.get("max").filter(|x| !x.is_null()) {
                        cfg.max_redirects = php::to_int(max).clamp(0, 20) as usize;
                    }
                }
                _ => {
                    cfg.allow_redirects = php::to_bool(v);
                }
            }
        }

        if let Some(Value::Object(hm)) = m.get("headers") {
            for (name, value) in hm {
                if value.is_string() || value.is_number() {
                    cfg.headers.push((name.clone(), php::to_string(value)));
                }
            }
        }

        if let Some(v) = m.get("allowLoopback").or_else(|| m.get("allow_loopback")) {
            cfg.allow_loopback = php::to_bool(v);
        }
        if let Some(v) = m
            .get("allowPrivateIps")
            .or_else(|| m.get("allow_private_ips"))
        {
            cfg.allow_private_ips = php::to_bool(v);
        }
        if let Some(v) = m.get("allowedHosts").or_else(|| m.get("allowed_hosts")) {
            if let Some(vals) = php::array_values(v) {
                let hosts: Vec<String> = vals
                    .into_iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect();
                cfg.allowed_hosts = Some(hosts);
            }
        }
        if let Some(v) = m.get("allowedCidrs").or_else(|| m.get("allowed_cidrs")) {
            if let Some(vals) = php::array_values(v) {
                cfg.allowed_cidrs = vals
                    .into_iter()
                    .filter_map(|x| x.as_str().and_then(|s| s.parse::<IpNet>().ok()))
                    .collect();
            }
        }
        if let Some(v) = m.get("blockedCidrs").or_else(|| m.get("blocked_cidrs")) {
            if let Some(vals) = php::array_values(v) {
                cfg.blocked_cidrs = vals
                    .into_iter()
                    .filter_map(|x| x.as_str().and_then(|s| s.parse::<IpNet>().ok()))
                    .collect();
            }
        }

        cfg
    }

    pub fn effective_timeout(&self) -> Duration {
        Duration::from_secs_f64(self.timeout.unwrap_or(DEFAULT_TIMEOUT_SECS).max(0.05))
    }

    pub fn effective_connect_timeout(&self) -> Duration {
        Duration::from_secs_f64(
            self.connect_timeout
                .unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS)
                .max(0.05),
        )
    }
}

/// Options for one upstream fetch call.
#[derive(Debug, Clone, Default)]
pub struct FetchOptions<'a> {
    pub http: UpstreamHttpConfig,
    pub accept_mime_type: Option<&'a str>,
    pub expected_content_type: Option<&'a str>,
    pub alternate_content_types: &'a [String],
    /// When set (MapboxStyleProxy), enforced on the initial URL and on every redirect hop.
    pub style_policy: Option<&'a Map<String, Value>>,
    pub log_warnings: bool,
}

/// `UpstreamFetcher::matchesContentType()`
pub fn matches_content_type(header: &str, expected: &str) -> bool {
    let actual = header
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let expected = expected
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    actual == expected
}

/// `UpstreamFetcher::matchesAnyContentType()`
pub fn matches_any_content_type(
    header: &str,
    expected: Option<&str>,
    alternates: &[String],
) -> bool {
    if let Some(exp) = expected {
        if matches_content_type(header, exp) {
            return true;
        }
    }
    alternates
        .iter()
        .any(|alt| matches_content_type(header, alt))
}

// ---- SSRF IP policy -------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SsrfIpPolicy {
    allow_loopback: bool,
    allow_private_ips: bool,
    allowed_cidrs: Vec<String>,
    blocked_cidrs: Vec<String>,
}

impl SsrfIpPolicy {
    fn from_config(cfg: &UpstreamHttpConfig) -> Self {
        SsrfIpPolicy {
            allow_loopback: cfg.allow_loopback,
            allow_private_ips: cfg.allow_private_ips,
            allowed_cidrs: cfg.allowed_cidrs.iter().map(ToString::to_string).collect(),
            blocked_cidrs: cfg.blocked_cidrs.iter().map(ToString::to_string).collect(),
        }
    }
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
    }
}

fn is_non_global_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0 // 0.0.0.0/8 unspecified
        || a == 10 // 10.0.0.0/8 RFC 1918
        || (a == 100 && (b & 0xc0) == 64) // 100.64.0.0/10 CGNAT
        || a == 127 // 127.0.0.0/8 loopback
        || (a == 169 && b == 254) // 169.254.0.0/16 link-local / cloud metadata
        || (a == 172 && (16..=31).contains(&b)) // 172.16.0.0/12 RFC 1918
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 IETF protocol assignments
        || (a == 192 && b == 0 && c == 2) // 192.0.2.0/24 TEST-NET-1
        || (a == 192 && b == 168) // 192.168.0.0/16 RFC 1918
        || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmarking
        || (a == 198 && b == 51 && c == 100) // 198.51.100.0/24 TEST-NET-2
        || (a == 203 && b == 0 && c == 113) // 203.0.113.0/24 TEST-NET-3
        || a >= 224 // 224.0.0.0/4 multicast + 240.0.0.0/4 reserved + broadcast
}

fn is_non_global_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
        || (s[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
        || (s[0] & 0xffc0) == 0xfec0 // fec0::/10 deprecated site-local
        || (s[0] == 0x2001 && s[1] == 0x0db8) // 2001:db8::/32 documentation
        || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0) // 100::/64 discard
        || (s[0] == 0x0064 && s[1] == 0xff9b) // 64:ff9b::/96 & 64:ff9b:1::/48 NAT64
        || s[0] == 0x2002 // 2002::/16 6to4
        || (s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0)
    // ::/96 IPv4-compatible
}

/// Check whether `ip` is permitted by the SSRF policy in `cfg`.
pub fn check_ip_allowed(ip: IpAddr, cfg: &UpstreamHttpConfig) -> Result<(), String> {
    let canon = canonical_ip(ip);

    for net in &cfg.blocked_cidrs {
        if net.contains(&ip) || net.contains(&canon) {
            return Err(format!("upstream IP {ip} is blocked by CIDR policy"));
        }
    }

    for net in &cfg.allowed_cidrs {
        if net.contains(&ip) || net.contains(&canon) {
            return Ok(());
        }
    }

    let is_loopback = canon.is_loopback();
    if is_loopback {
        if cfg.allow_loopback || cfg.allow_private_ips {
            return Ok(());
        }
        return Err(format!(
            "upstream loopback IP {ip} is blocked by SSRF policy"
        ));
    }

    if cfg.allow_private_ips {
        return Ok(());
    }

    let blocked = match canon {
        IpAddr::V4(v4) => is_non_global_v4(v4),
        IpAddr::V6(v6) => is_non_global_v6(v6),
    };
    if blocked {
        return Err(format!(
            "upstream private/non-global IP {ip} is blocked by SSRF policy"
        ));
    }
    Ok(())
}

/// Validate an HTTP(S) URL against scheme allowlist, optional `UpstreamUrlPolicy`,
/// host allowlist, and IP-literal SSRF checks.
pub fn validate_http_url(
    url: &Url,
    cfg: &UpstreamHttpConfig,
    style_policy: Option<&Map<String, Value>>,
) -> Result<(), String> {
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("upstream scheme \"{scheme}\" is not allowed"));
    }

    let Some(host) = url.host() else {
        return Err("upstream URL is missing host".into());
    };

    if let Some(scfg) = style_policy {
        mapbox::assert_allowed_upstream_url(scfg, url.as_str()).map_err(|e| e.to_string())?;
    }

    if let Some(allowed_hosts) = &cfg.allowed_hosts {
        let host_str = url.host_str().unwrap_or("");
        if !allowed_hosts
            .iter()
            .any(|h| h.eq_ignore_ascii_case(host_str))
        {
            return Err(format!("upstream host \"{host_str}\" is not allowed"));
        }
    }

    match host {
        Host::Ipv4(v4) => check_ip_allowed(IpAddr::V4(v4), cfg)?,
        Host::Ipv6(v6) => check_ip_allowed(IpAddr::V6(v6), cfg)?,
        Host::Domain(d) => {
            if d.is_empty() {
                return Err("upstream host is empty".into());
            }
        }
    }

    Ok(())
}

struct AddrInfoGuard(*mut libc::addrinfo);

impl Drop for AddrInfoGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: pointer was allocated by `libc::getaddrinfo` and has not been freed.
            unsafe { libc::freeaddrinfo(self.0) };
        }
    }
}

fn lookup_family(host: &str, family: libc::c_int) -> std::io::Result<Vec<SocketAddr>> {
    use std::ffi::{CStr, CString};
    let c_host = CString::new(host).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "host contains NUL byte")
    })?;
    // SAFETY: zero-initializing a C POD struct is valid for `libc::addrinfo`.
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = family;
    hints.ai_socktype = libc::SOCK_STREAM;

    let mut res: *mut libc::addrinfo = std::ptr::null_mut();
    // SAFETY: `c_host` is NUL-terminated, `hints` and `res` are valid pointers.
    let rc = unsafe { libc::getaddrinfo(c_host.as_ptr(), std::ptr::null(), &hints, &mut res) };
    if rc != 0 {
        // SAFETY: `gai_strerror` returns a static NUL-terminated string.
        let msg = unsafe { CStr::from_ptr(libc::gai_strerror(rc)) }
            .to_string_lossy()
            .into_owned();
        return Err(std::io::Error::other(format!(
            "DNS lookup failed for {host}: {msg}"
        )));
    }

    let _guard = AddrInfoGuard(res);
    let mut out = Vec::new();
    let mut cur = res;
    while !cur.is_null() {
        // SAFETY: `cur` points to a valid `addrinfo` node in the linked list owned by `_guard`.
        let ai = unsafe { &*cur };
        if !ai.ai_addr.is_null() {
            let ip = match ai.ai_family {
                libc::AF_INET => {
                    // SAFETY: `ai_family == AF_INET` guarantees `sockaddr_in` layout.
                    let sin = unsafe { &*(ai.ai_addr as *const libc::sockaddr_in) };
                    Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(
                        sin.sin_addr.s_addr,
                    ))))
                }
                libc::AF_INET6 => {
                    // SAFETY: `ai_family == AF_INET6` guarantees `sockaddr_in6` layout.
                    let sin6 = unsafe { &*(ai.ai_addr as *const libc::sockaddr_in6) };
                    Some(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr)))
                }
                _ => None,
            };
            if let Some(ip) = ip {
                let sa = SocketAddr::new(ip, 0);
                if !out.contains(&sa) {
                    out.push(sa);
                }
            }
        }
        cur = ai.ai_next;
    }
    Ok(out)
}

/// Grace period to wait for the sibling address family once either IPv4 or IPv6
/// resolves. Prevents musl's 5-second `AAAA SERVFAIL` retry from blocking or
/// failing valid IPv4-only hosts.
const DUAL_STACK_GRACE: Duration = Duration::from_millis(150);

async fn resolve_dual_stack(host: String) -> std::io::Result<Vec<SocketAddr>> {
    let host_v4 = host.clone();
    let host_v6 = host.clone();
    let mut v4_task = tokio::task::spawn_blocking(move || lookup_family(&host_v4, libc::AF_INET));
    let mut v6_task = tokio::task::spawn_blocking(move || lookup_family(&host_v6, libc::AF_INET6));

    let mut addrs: Vec<SocketAddr> = Vec::new();
    let mut first_err: Option<std::io::Error> = None;

    tokio::select! {
        res_v4 = &mut v4_task => {
            match res_v4 {
                Ok(Ok(v4)) if !v4.is_empty() => {
                    addrs.extend(v4);
                    if let Ok(Ok(Ok(v6))) = tokio::time::timeout(DUAL_STACK_GRACE, v6_task).await {
                        addrs.extend(v6);
                    }
                }
                Ok(Err(e)) => {
                    first_err = Some(e);
                    if let Ok(Ok(v6)) = v6_task.await {
                        addrs.extend(v6);
                    }
                }
                _ => {
                    if let Ok(Ok(v6)) = v6_task.await {
                        addrs.extend(v6);
                    }
                }
            }
        }
        res_v6 = &mut v6_task => {
            match res_v6 {
                Ok(Ok(v6)) if !v6.is_empty() => {
                    addrs.extend(v6);
                    if let Ok(Ok(Ok(v4))) = tokio::time::timeout(DUAL_STACK_GRACE, v4_task).await {
                        addrs.extend(v4);
                    }
                }
                Ok(Err(e)) => {
                    first_err = Some(e);
                    if let Ok(Ok(v4)) = v4_task.await {
                        addrs.extend(v4);
                    }
                }
                _ => {
                    if let Ok(Ok(v4)) = v4_task.await {
                        addrs.extend(v4);
                    }
                }
            }
        }
    }

    if addrs.is_empty() {
        return Err(first_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("DNS resolution returned no addresses for {host}"),
            )
        }));
    }
    Ok(addrs)
}

struct SsrfDnsResolver {
    cfg: UpstreamHttpConfig,
}

impl Resolve for SsrfDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let cfg = self.cfg.clone();
        Box::pin(async move {
            let addrs = resolve_dual_stack(host)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            for addr in &addrs {
                if let Err(reason) = check_ip_allowed(addr.ip(), &cfg) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        reason,
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

// ---- Pooled reqwest client + runtime bridge -------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ResolvedProxyPlan {
    http_proxy: Option<String>,
    https_proxy: Option<String>,
    all_proxy: Option<String>,
    no_proxy: Option<String>,
}

impl ResolvedProxyPlan {
    fn is_empty(&self) -> bool {
        self.http_proxy.is_none() && self.https_proxy.is_none() && self.all_proxy.is_none()
    }
}

fn non_empty_env(upper: &str, lower: &str) -> Option<String> {
    std::env::var(upper)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var(lower).ok().filter(|v| !v.is_empty()))
}

fn resolve_proxy_plan(cfg: &UpstreamHttpConfig) -> ResolvedProxyPlan {
    if cfg.disable_env_proxy && cfg.proxy.is_none() {
        return ResolvedProxyPlan {
            http_proxy: None,
            https_proxy: None,
            all_proxy: None,
            no_proxy: None,
        };
    }

    let no_proxy = match &cfg.no_proxy {
        Some(s) if s.is_empty() => None,
        Some(s) => Some(s.clone()),
        None => non_empty_env("NO_PROXY", "no_proxy"),
    };

    if let Some(proxy_str) = &cfg.proxy {
        return ResolvedProxyPlan {
            http_proxy: None,
            https_proxy: None,
            all_proxy: Some(normalize_proxy_url(proxy_str)),
            no_proxy,
        };
    }

    let http_proxy = non_empty_env("HTTP_PROXY", "http_proxy").map(|p| normalize_proxy_url(&p));
    let https_proxy = non_empty_env("HTTPS_PROXY", "https_proxy").map(|p| normalize_proxy_url(&p));
    let all_proxy = non_empty_env("ALL_PROXY", "all_proxy").map(|p| normalize_proxy_url(&p));

    ResolvedProxyPlan {
        http_proxy,
        https_proxy,
        all_proxy,
        no_proxy,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ClientKey {
    proxy: ResolvedProxyPlan,
    timeout_ms: u64,
    connect_timeout_ms: u64,
    ssrf: SsrfIpPolicy,
}

fn ensure_rustls_provider() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn normalize_proxy_url(proxy: &str) -> String {
    if let Some(rest) = proxy.strip_prefix("tcp://") {
        format!("http://{rest}")
    } else {
        proxy.to_string()
    }
}

fn format_error_chain(err: &dyn std::error::Error) -> String {
    let mut out = err.to_string();
    let mut cur = err.source();
    while let Some(src) = cur {
        let s = src.to_string();
        if !out.contains(&s) {
            out.push_str(": ");
            out.push_str(&s);
        }
        cur = src.source();
    }
    out
}

fn client_for(cfg: &UpstreamHttpConfig) -> Result<reqwest::Client, String> {
    static POOL: OnceLock<Mutex<HashMap<ClientKey, reqwest::Client>>> = OnceLock::new();
    ensure_rustls_provider();

    let proxy_plan = resolve_proxy_plan(cfg);
    let key = ClientKey {
        proxy: proxy_plan.clone(),
        timeout_ms: cfg.effective_timeout().as_millis() as u64,
        connect_timeout_ms: cfg.effective_connect_timeout().as_millis() as u64,
        ssrf: SsrfIpPolicy::from_config(cfg),
    };

    let map = POOL.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock() {
        if let Some(client) = guard.get(&key) {
            return Ok(client.clone());
        }
    }

    let mut builder = reqwest::Client::builder()
        .timeout(cfg.effective_timeout())
        .connect_timeout(cfg.effective_connect_timeout())
        .redirect(RedirectPolicy::none())
        .dns_resolver(Arc::new(SsrfDnsResolver { cfg: cfg.clone() }));

    if proxy_plan.is_empty() {
        builder = builder.no_proxy();
    } else {
        let np = proxy_plan
            .no_proxy
            .as_deref()
            .and_then(reqwest::NoProxy::from_string);
        if let Some(http_url) = &proxy_plan.http_proxy {
            let proxy = reqwest::Proxy::http(http_url)
                .map_err(|e| format!("invalid HTTP proxy \"{http_url}\": {e}"))?
                .no_proxy(np.clone());
            builder = builder.proxy(proxy);
        }
        if let Some(https_url) = &proxy_plan.https_proxy {
            let proxy = reqwest::Proxy::https(https_url)
                .map_err(|e| format!("invalid HTTPS proxy \"{https_url}\": {e}"))?
                .no_proxy(np.clone());
            builder = builder.proxy(proxy);
        }
        if let Some(all_url) = &proxy_plan.all_proxy {
            let proxy = reqwest::Proxy::all(all_url)
                .map_err(|e| format!("invalid proxy \"{all_url}\": {e}"))?
                .no_proxy(np);
            builder = builder.proxy(proxy);
        }
    }

    let client = builder
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))?;
    if let Ok(mut guard) = map.lock() {
        if guard.len() < 32 {
            guard.insert(key, client.clone());
        }
    }
    Ok(client)
}

fn fallback_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("tile-proxy-upstream")
            .enable_all()
            .build()
            .expect("failed to start upstream async runtime")
    })
}

fn fetch_file(url: &str, log_warnings: bool) -> FetchResult {
    // file:///abs/path → /abs/path ; file://host/path is rejected
    let rest = &url["file://".len().min(url.len())..];
    if !rest.starts_with('/') {
        if log_warnings {
            eprintln!("tile-proxy-rs: Upstream file read failed: {url}");
        }
        return FetchResult::transport_error("file read failed");
    }
    match std::fs::read(rest) {
        Ok(bytes) => FetchResult::ok(bytes, 200),
        Err(_) => {
            if log_warnings {
                eprintln!("tile-proxy-rs: Upstream file read failed: {url}");
            }
            FetchResult::transport_error("file read failed")
        }
    }
}

fn is_redirect_status(code: u16) -> bool {
    matches!(code, 301 | 302 | 303 | 307 | 308)
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host() == b.host()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn build_headers(
    cfg: &UpstreamHttpConfig,
    accept_mime_type: Option<&str>,
    strip_sensitive: bool,
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let mut has_ua = false;
    for (k, v) in &cfg.headers {
        let Ok(name) = HeaderName::from_bytes(k.as_bytes()) else {
            continue;
        };
        if strip_sensitive
            && (name == AUTHORIZATION || name == COOKIE || name == PROXY_AUTHORIZATION)
        {
            continue;
        }
        if name == USER_AGENT {
            has_ua = true;
        }
        if let Ok(val) = HeaderValue::from_str(v) {
            headers.insert(name, val);
        }
    }
    if !has_ua {
        headers.insert(USER_AGENT, HeaderValue::from_static(DEFAULT_USER_AGENT));
    }
    if let Some(accept) = accept_mime_type {
        if let Ok(val) = HeaderValue::from_str(accept) {
            headers.insert(ACCEPT, val);
        }
    }
    headers
}

/// Async upstream fetch supporting `file://`, `http://`, and `https://`.
pub async fn fetch_async(url: &str, opts: &FetchOptions<'_>) -> FetchResult {
    let parsed_php = php::parse_url(url);
    if parsed_php.scheme.as_deref() == Some("file") {
        return fetch_file(url, opts.log_warnings);
    }

    let mut current = match Url::parse(url) {
        Ok(u) => u,
        Err(e) => {
            let msg = format!("invalid upstream URL: {e}");
            if opts.log_warnings {
                eprintln!("tile-proxy-rs: Upstream fetch failed ({url}): {msg}");
            }
            return FetchResult::transport_error(msg);
        }
    };

    let origin = current.clone();
    let client = match client_for(&opts.http) {
        Ok(c) => c,
        Err(e) => {
            if opts.log_warnings {
                eprintln!("tile-proxy-rs: Upstream client init failed: {e}");
            }
            return FetchResult::transport_error(e);
        }
    };

    let mut hops: usize = 0;
    loop {
        if let Err(reason) = validate_http_url(&current, &opts.http, opts.style_policy) {
            if opts.log_warnings {
                eprintln!("tile-proxy-rs: Upstream URL blocked ({current}): {reason}");
            }
            return FetchResult::transport_error(reason);
        }

        let cross_origin = hops > 0 && !same_origin(&origin, &current);
        let headers = build_headers(&opts.http, opts.accept_mime_type, cross_origin);

        let response = match client.get(current.clone()).headers(headers).send().await {
            Ok(r) => r,
            Err(e) => {
                let msg = format_error_chain(&e);
                if opts.log_warnings {
                    eprintln!("tile-proxy-rs: Upstream fetch failed ({current}): {msg}");
                }
                return FetchResult::transport_error(msg);
            }
        };

        let status = response.status().as_u16();
        if opts.http.allow_redirects && is_redirect_status(status) {
            if let Some(loc_val) = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
            {
                if hops >= opts.http.max_redirects {
                    let msg = format!("too many redirects (max {})", opts.http.max_redirects);
                    if opts.log_warnings {
                        eprintln!("tile-proxy-rs: Upstream fetch failed ({current}): {msg}");
                    }
                    return FetchResult::transport_error(msg);
                }
                match current.join(loc_val) {
                    Ok(next) => {
                        current = next;
                        hops += 1;
                        continue;
                    }
                    Err(e) => {
                        let msg = format!("invalid redirect location \"{loc_val}\": {e}");
                        if opts.log_warnings {
                            eprintln!("tile-proxy-rs: Upstream fetch failed ({current}): {msg}");
                        }
                        return FetchResult::transport_error(msg);
                    }
                }
            }
        }

        if status >= 400 {
            if status >= 500 && opts.log_warnings {
                eprintln!("tile-proxy-rs: Upstream server error ({current}): status={status}");
            }
            return FetchResult::http_error(status);
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        if let Some(expected) = opts.expected_content_type {
            if !matches_any_content_type(
                &content_type,
                Some(expected),
                opts.alternate_content_types,
            ) {
                if opts.log_warnings {
                    eprintln!(
                        "tile-proxy-rs: Upstream content type mismatch ({current}): expected={expected} actual={content_type:?} status={status}"
                    );
                }
                return FetchResult::content_type_mismatch(status);
            }
        }

        match response.bytes().await {
            Ok(bytes) => {
                if bytes.is_empty() && opts.log_warnings {
                    eprintln!(
                        "tile-proxy-rs: Upstream returned an empty body ({current}): status={status}"
                    );
                }
                return FetchResult::ok(bytes.to_vec(), status);
            }
            Err(e) => {
                let msg = format_error_chain(&e);
                if opts.log_warnings {
                    eprintln!("tile-proxy-rs: Upstream body read failed ({current}): {msg}");
                }
                return FetchResult::transport_error(msg);
            }
        }
    }
}

/// Synchronous wrapper around [`fetch_async`], safe from plain OS threads,
/// Tokio `spawn_blocking` threads, and both multi-thread and current-thread runtimes.
pub fn fetch_with_options(url: &str, opts: &FetchOptions<'_>) -> FetchResult {
    let parsed_php = php::parse_url(url);
    if parsed_php.scheme.as_deref() == Some("file") {
        return fetch_file(url, opts.log_warnings);
    }

    match tokio::runtime::Handle::try_current() {
        Ok(handle) => match handle.runtime_flavor() {
            tokio::runtime::RuntimeFlavor::CurrentThread => std::thread::scope(|s| {
                s.spawn(|| fallback_runtime().block_on(fetch_async(url, opts)))
                    .join()
                    .unwrap_or_else(|_| {
                        FetchResult::transport_error("upstream fetch thread panicked")
                    })
            }),
            _ => tokio::task::block_in_place(|| handle.block_on(fetch_async(url, opts))),
        },
        Err(_) => fallback_runtime().block_on(fetch_async(url, opts)),
    }
}

/// Convenience fetch with default options.
pub fn fetch(url: &str) -> FetchResult {
    fetch_with_options(url, &FetchOptions::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn upstream_http_config_matches_php_guzzle_options() {
        let cfg = UpstreamHttpConfig::from_value(Some(&json!({
            "proxy": "tcp://proxy.example.test:8080",
            "noProxy": [".internal.test", "localhost"],
            "timeout": 12,
            "connect_timeout": 3,
            "allow_redirects": false,
            "headers": {
                "Accept": "application/json",
                "User-Agent": "tile-proxy-test",
                "X-Retry": 2
            }
        })));
        assert_eq!(cfg.proxy.as_deref(), Some("tcp://proxy.example.test:8080"));
        assert_eq!(cfg.no_proxy.as_deref(), Some(".internal.test,localhost"));
        assert!(!cfg.disable_env_proxy);
        assert_eq!(cfg.timeout, Some(12.0));
        assert_eq!(cfg.connect_timeout, Some(3.0));
        assert!(!cfg.allow_redirects);
        assert!(cfg
            .headers
            .contains(&("Accept".into(), "application/json".into())));
        assert!(cfg
            .headers
            .contains(&("User-Agent".into(), "tile-proxy-test".into())));
        assert!(cfg.headers.contains(&("X-Retry".into(), "2".into())));

        let direct = UpstreamHttpConfig::from_value(Some(&json!({ "proxy": false })));
        assert_eq!(direct.proxy, None);
        assert!(direct.disable_env_proxy);
        assert!(resolve_proxy_plan(&direct).is_empty());

        let with_proxy = UpstreamHttpConfig {
            proxy: Some("http://proxy.example.test:8080/".into()),
            no_proxy: Some(".internal.example,localhost".into()),
            ..Default::default()
        };
        let plan = resolve_proxy_plan(&with_proxy);
        assert_eq!(
            plan.all_proxy.as_deref(),
            Some("http://proxy.example.test:8080/")
        );
        assert_eq!(
            plan.no_proxy.as_deref(),
            Some(".internal.example,localhost")
        );
    }

    #[test]
    fn empty_body_is_not_success() {
        let empty = FetchResult::ok(Vec::new(), 200);
        assert!(!empty.is_success());
        let nonempty = FetchResult::ok(vec![1], 200);
        assert!(nonempty.is_success());
    }

    #[test]
    fn dual_stack_lookup_resolves_localhost_and_enforces_ssrf() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let addrs = rt
            .block_on(resolve_dual_stack("localhost".to_string()))
            .unwrap();
        assert!(!addrs.is_empty());
        assert!(addrs.iter().all(|a| a.ip().is_loopback()));

        let blocked_cfg = UpstreamHttpConfig::default();
        assert!(addrs
            .iter()
            .all(|a| check_ip_allowed(a.ip(), &blocked_cfg).is_err()));

        let allowed_cfg = UpstreamHttpConfig {
            allow_loopback: true,
            ..Default::default()
        };
        assert!(addrs
            .iter()
            .all(|a| check_ip_allowed(a.ip(), &allowed_cfg).is_ok()));
    }

    #[test]
    fn content_type_matching_matches_php_upstream_fetcher_test() {
        assert!(matches_content_type(
            "image/png; charset=binary",
            "image/png"
        ));
        assert!(!matches_content_type("application/json", "image/png"));
        assert!(matches_any_content_type(
            "application/octet-stream",
            Some("application/x-protobuf"),
            &["application/octet-stream".into()]
        ));
        assert!(!matches_any_content_type(
            "application/json",
            Some("application/x-protobuf"),
            &["application/octet-stream".into()]
        ));
        // Empty Content-Type allowed when "" is in alternates (e.g. basemap.de glyphs)
        assert!(matches_any_content_type(
            "",
            Some("application/x-protobuf"),
            &["application/octet-stream".into(), String::new()]
        ));
    }

    #[test]
    fn ssrf_ip_policy_blocks_private_loopback_metadata_and_mapped_v6() {
        let strict = UpstreamHttpConfig::default();
        for blocked in [
            "127.0.0.1",
            "127.255.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "::ffff:169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(
                check_ip_allowed(ip, &strict).is_err(),
                "{blocked} must be blocked by default"
            );
        }
        for allowed in [
            "93.184.216.34",
            "1.1.1.1",
            "2606:2800:220:1:248:1893:25c8:1946",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(
                check_ip_allowed(ip, &strict).is_ok(),
                "{allowed} must be allowed"
            );
        }

        // allow_loopback permits 127.0.0.1 & ::1 but STILL blocks metadata/RFC1918
        let loopback = UpstreamHttpConfig {
            allow_loopback: true,
            ..Default::default()
        };
        assert!(check_ip_allowed("127.0.0.1".parse().unwrap(), &loopback).is_ok());
        assert!(check_ip_allowed("::1".parse().unwrap(), &loopback).is_ok());
        assert!(check_ip_allowed("::ffff:127.0.0.1".parse().unwrap(), &loopback).is_ok());
        assert!(check_ip_allowed("169.254.169.254".parse().unwrap(), &loopback).is_err());
        assert!(check_ip_allowed("10.0.0.1".parse().unwrap(), &loopback).is_err());

        // blocked_cidrs overrides allowed_cidrs
        let cidr = UpstreamHttpConfig {
            allowed_cidrs: vec!["10.0.0.0/8".parse().unwrap()],
            blocked_cidrs: vec!["10.0.0.1/32".parse().unwrap()],
            ..Default::default()
        };
        assert!(check_ip_allowed("10.0.0.2".parse().unwrap(), &cidr).is_ok());
        assert!(check_ip_allowed("10.0.0.1".parse().unwrap(), &cidr).is_err());
    }

    #[test]
    fn fetch_file_url_matches_php_test() {
        let dir =
            std::env::temp_dir().join(format!("upstream_fetcher_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let asset = dir.join("tile.png");
        std::fs::write(&asset, b"tile bytes").unwrap();

        let res = fetch(&format!("file://{}", asset.display()));
        assert!(res.is_success());
        assert_eq!(res.body.as_deref(), Some(&b"tile bytes"[..]));
        assert_eq!(res.status_code, Some(200));
        assert!(!res.transport_failed);

        let missing = fetch(&format!("file://{}/missing.png", dir.display()));
        assert!(!missing.is_success());
        assert!(missing.transport_failed);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
