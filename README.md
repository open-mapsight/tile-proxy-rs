# tile-proxy-rs

A standalone Rust HTTP/HTTPS, WMS, raster-pipeline, and Mapbox/MapLibre style tile proxy that is drop-in compatible with the JSONC configuration and on-disk cache layout of the PHP [`open-mapsight/tile-proxy`](https://github.com/open-mapsight/tile-proxy).

## Workspace Layout

| Path | Description |
|---|---|
| `crates/tile-proxy-rs` | Library + `tile-proxy-rs` binary. Full async HTTP/HTTPS (`reqwest` + `rustls`/`ring`, no OpenSSL) and WMS 1.1.1 / 1.3.0 upstream fetcher with SSRF protection, PHP-compatible per-tile `flock()` + `-.metadata` caching, pure-Rust PNG codec + GD-exact raster ops (`colorKey`, `colorFilter`, `merge`, `encode`), and full Mapbox/MapLibre style, TileJSON, vector tile, sprite, glyph, and Fontsource web-font proxy. |
| `crates/tile-bench` | Deterministic 500-tile PHP-layout corpus generator, closed-loop HTTP/1.1 load generator, byte-exact SHA-256 & header parity verifier, and markdown report generator. |
| `bench/` | Benchmark & PHP parity harnesses (`run-bench.sh`, `run-php-comparison.sh`, `check-feature-parity.sh`, `php/router.php`). |
| `BENCHMARK.md` | Measured PHP 8.5 vs `tile-proxy-rs` parity and throughput/latency results. |

## Features

- **HTTP / HTTPS & `file://` Upstreams (`upstream.rs`):**
  - Async HTTP/1.1 & HTTP/2 with `rustls` (`ring`), pooled connections, configurable `timeout`, `connect_timeout`, `proxy`, `noProxy`, `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY` env support, custom `headers`, `Accept`, and `Content-Type` verification (including `laxContentTypes`).
  - **SSRF & Redirect Protection:** Blocks loopback (`127.0.0.0/8`, `::1`), RFC 1918 private, link-local / cloud metadata (`169.254.0.0/16`, `fe80::/10`), CGNAT (`100.64.0.0/10`), multicast, reserved, and IPv4-mapped IPv6 addresses at both URL parsing and custom dual-stack DNS resolution time (resolving `AF_INET` and `AF_INET6` independently so `AAAA SERVFAIL` does not break IPv4-only hosts on musl). Redirect hops are manually validated per hop against both SSRF policy and `UpstreamUrlPolicy` (and sensitive headers are stripped cross-origin).
  - Opt-in local dev/test loopback access via `--allow-loopback-upstream` or `upstreamHttp.allowLoopback: true`.
- **WMS 1.1.1 & 1.3.0 (`wms.rs`, `xyz.rs`):**
  - Exact `EPSG:3857`, `EPSG:4326`, and `CRS:84` tile bounding boxes, WMS 1.3.0 `CRS` + `minLat,minLon,maxLat,maxLon` axis order for `EPSG:4326`, `extraParams` merging, existing query string preservation, and `{z}/{x}/{y}/{prefix}/{bbox}/{bbox3857}/{bbox4326}` template expansion.
- **PHP-Compatible Cache & Stampede Control (`lock.rs`, `metadata.rs`, `pipeline.rs`, `tile.rs`):**
  - Reads and writes the exact `{cacheServerPath}[/{prefix}]/{z}/{x}/{y}-.metadata` + `-{cacheServerName}-{step}` layout atomically (temp-file + rename).
  - Concurrent cold misses serialize on the per-tile lock so N concurrent misses trigger exactly 1 upstream fetch.
  - Supports both default **locked** mode (PHP-equivalent `flock` + `touch` on every hit) and `--no-atime-lock` **lock-free** warm hits (falling back to locked writes on cold/stale misses).
  - Preserves `tile-proxy` 2.8.0 failure semantics: `last4xx` / `last5xx` metadata cooldowns (including `408`/`425`/`429`, timeouts, `Content-Type` mismatches, empty bodies, and undecodable images), shortened `cacheBrowserTtlFail` on failed sources/merges, cooldown persistence on pipeline errors, `Last-Modified`, `Expires`, `Cache-Control`, and `If-Modified-Since` → `304 Not Modified`.
- **Public Endpoint Limits (`access.rs`, `budget.rs`, Rust-only):** `rasterAccess` zoom and area limits and an `upstreamBudget` (token bucket, daily cap, minimum free disk, persisted state) for raster tiles; an expired cached tile is served while the budget is spent. See [Public endpoint limits](#public-endpoint-limits-rust-only).
- **Cache Pruning (`prune.rs`):** `tile-proxy-rs prune` ports PHP's `CachePruner` for cron jobs without a PHP runtime.
- **Mapbox / MapLibre Style Proxy (`mapbox/`):**
  - **Style JSON** (`/styles/{style}.json`): upstream fetch & cache, all 6 transforms (`removeLayersById`, `removeLayersByIdContains`, `removeLayersByIdPrefixExcept`, `setLayerProperties`, `mapFonts`, `mergeAdjacentLayers`), `tileBounds` enforcement & advertised bounds intersection, `mapsight:attribution`, `ol:webfonts` override, and rewriting of TileJSON, direct tile templates, string or multi-source array sprites, and glyphs.
  - **TileJSON** (`/tilejson/{style}/{source}.json`), **vector tiles** (`/tiles/{style}/{source}/{idx}/{z}/{x}/{y}.pbf`), **sprites** (`/sprites/{style}/{b64}[@2x|@3x|@4x].{json|png}`), **glyphs** (`/glyphs/{style}/{b64}/{fontstack}/{range}.pbf`, with optional `localGlyphs` `file://` SDF PBF overrides plus automatic `glyphFontMap` / reverse-`mapFonts` upstream fallback), and **Fontsource web-fonts** (`/fonts/{style}/{family}/{weight}[-italic].css` & `.woff2`).
  - Uses PHP's `{cacheServerPath}/mapbox-style-proxy/{style}/{type}/{sha1(url)}` layout with in-process striped locking to prevent cold stampedes without adding extra lock files.

## Installation

### Docker (GHCR — `linux/amd64` and `linux/arm64`)

```sh
docker pull ghcr.io/open-mapsight/tile-proxy-rs:latest

docker run --rm -p 8080:8080 \
  -v /path/to/config:/config:ro \
  -v /path/to/cache:/cache \
  ghcr.io/open-mapsight/tile-proxy-rs:latest \
  serve --config /config/config.jsonc --listen 0.0.0.0:8080
```

The container runs as non-root (`uid 65532`) on `gcr.io/distroless/static-debian12:nonroot` with Debian root CA certificates included. To trust an internal/custom CA bundle, mount it and pass `-e SSL_CERT_FILE=/config/ca.pem`.

### Prebuilt Static Linux Binaries (GitHub Releases)

Download `tile-proxy-rs-<tag>-linux-amd64.tar.gz` or `tile-proxy-rs-<tag>-linux-arm64.tar.gz` from [GitHub Releases](https://github.com/open-mapsight/tile-proxy-rs/releases). Binaries are statically linked (`musl` + `rustls`, zero OpenSSL or glibc runtime dependencies) and ship with `SHA256SUMS`, a CycloneDX SBOM, and GitHub SLSA provenance attestations:

```sh
gh attestation verify tile-proxy-rs-v0.1.0-linux-amd64.tar.gz --repo open-mapsight/tile-proxy-rs
gh attestation verify oci://ghcr.io/open-mapsight/tile-proxy-rs:v0.1.0 --owner open-mapsight
```

### Build from Source

```sh
cargo install --git https://github.com/open-mapsight/tile-proxy-rs tile-proxy-rs --locked
```

## Quick Start

```sh
cargo build --release --workspace

# Validate a PHP tile-proxy JSONC config
target/release/tile-proxy-rs check-config /path/to/config.jsonc

# Start the server (PHP-equivalent locking)
target/release/tile-proxy-rs serve --config /path/to/config.jsonc --listen 127.0.0.1:8080

# Lock-free warm hits (best throughput under hot-tile contention)
target/release/tile-proxy-rs serve --config /path/to/config.jsonc --listen 127.0.0.1:8080 --no-atime-lock
```

### `serve` Flags

| Flag | Description |
|---|---|
| `--config FILE.jsonc` | Path to a PHP-compatible JSONC configuration file (fallback: `TILE_PROXY_CONFIG`). |
| `--listen ADDR` | Bind address (default `127.0.0.1:8080`, fallback: `TILE_PROXY_LISTEN`). |
| `--no-atime-lock` | Skip `flock()` and `touch()` on warm hits; misses fall back to the locked path. |
| `--etag` | Emit weak `ETag` headers and honour `If-None-Match` (off by default for PHP parity). |
| `--allow-rust-ops` | Enable Rust-only pixel ops (`tint`, `recolor`, `brightness`, `contrast`, `opacity`, `grayscale`). |
| `--allow-loopback-upstream` | Allow HTTP(S) upstream requests to loopback addresses (`127.0.0.1`, `::1`). |
| `--workers N` | Tokio worker thread count (default `min(cpus, 4)`). |
| `--blocking-threads N` | Max blocking pool threads (default `128`). |
| `--admin-path /__tile-proxy` | Expose JSON runtime & lock stats at `GET {admin-path}/stats`. |

Other subcommands: `check-config`, `prune`, `cache-path`, `apply-ops`, `synth`, `golden`, `--version`.

`tile-proxy-rs prune --config FILE.jsonc --max-age-days N` deletes raster cache step files written more than `N` days ago, then each tile's `-.metadata` lock file once no step is left, exactly like PHP's `CachePruner::prune()`: tiles locked by a request are skipped, symlinks and the Mapbox asset cache are never touched, empty directories are removed and nothing is fetched. Choose `N` above the longest `cacheServerTtl`, so pruning never forces an extra upstream download.

## Public Endpoint Limits (Rust-only)

Two optional root keys restrict a proxy that is reachable by anyone, for example in front of the OpenStreetMap tile servers, whose [usage policy](https://operations.osmfoundation.org/policies/tiles/) forbids bulk downloads. PHP ignores both keys, so one config still serves both implementations. They apply to raster `ops`; style routes keep their per-style `tileBounds`.

```jsonc
{
  "rasterAccess": {
    "minZoom": 8,
    "maxZoom": 16,
    "tileBounds": [-0.51, 51.28, 0.33, 51.69], // [west, south, east, north], EPSG:4326
    "tileBoundsBuffer": 1                      // extra tiles around the bounds at every zoom
  },
  "upstreamBudget": {
    "perSecond": 1,                            // token refill rate
    "burst": 50,                               // bucket size
    "perDay": 5000,                            // optional cap per UTC day
    "minFreeBytes": 1073741824,                // optional: no fetches when cacheServerPath's filesystem is nearly full
    "stateFile": "/var/lib/tile-proxy/budget.json", // optional: keep the day's count across restarts
    "staleBrowserTtl": 3600                    // default 3600
  }
}
```

- **`rasterAccess`:** tiles outside the zoom range, or whose extent does not intersect `tileBounds` (same semantics and validation as the style option) widened by `tileBoundsBuffer` tiles, get `404 tile not found` before the cache or upstream is touched.
- **`upstreamBudget`:** charged only when a raster source actually needs an upstream fetch (cold miss or expired entry), after the per-tile lock has serialised concurrent misses, so warm hits and stampedes cost nothing extra. When it is spent, an **expired cached copy is served** with `Cache-Control: public, max-age={staleBrowserTtl}` (an old tile beats a hole in the map, and the short TTL brings the browser back once the budget recovers); without a cached copy the response is `429` with `Retry-After` and `Cache-Control: no-store`. A tile that was never cached is checked before its per-tile lock file is created, so refused requests leave nothing on disk. Merge overlays that are refused fall back like a failed overlay. One process should own a `stateFile`; an unreadable state file refuses fetches until the next UTC day. `--admin-path` stats include the budget counters.
- **HEAD** requests for raster tiles never fetch upstream: they answer from the cache, expired or not, or with `404` (also without creating a lock file).

Identifying the caller (`Origin`/`Referer` allow-lists), CORS headers and per-client rate limits belong in the reverse proxy in front.

## Deliberate Divergences from PHP

1. **Path traversal & coordinate hardening:** Raster `x`/`y`/`z` query parameters must be plain decimal integers (`400 Bad Request` on `../` or NUL bytes), configured prefixes must be single safe path segments, and `file://` URLs with `.`/`..` segments are rejected before path-prefix matching.
2. **SSRF protection enabled by default:** HTTP(S) upstreams targeting private, loopback, link-local, or cloud-metadata IPs are blocked unless explicitly permitted (`--allow-loopback-upstream`, `upstreamHttp.allowLoopback`, `upstreamHttp.allowPrivateIps`, or `upstreamHttp.allowedCidrs`), and every redirect hop is re-validated.
3. **`fonts/` routing in combined configs:** When both `ops` and `styles` are configured, `/map-assets/fonts/...` routes are dispatched to the Mapbox style proxy (so `metadata["ol:webfonts"]` works in combined configurations, not only styles-only configs).
4. **HTTP framing & headers:** Hyper always emits `Content-Length` on `4xx`/`5xx` bodies (PHP's `php -S` omits it with `Connection: close`), and `text/css` responses send `Content-Type: text/css` without PHP SAPI's implicit `;charset=UTF-8` suffix.
5. **Methods:** Only `GET` and `HEAD` are served; other methods get `405` with `Allow: GET, HEAD`. Raster `HEAD` requests never fetch upstream (PHP runs the full pipeline).
6. **Raster codec scope:** Pure-Rust raster operations (`colorKey`, `colorFilter`, `merge`, `encode`) decode/encode PNG directly; warm hits serve any cached MIME type (`image/jpeg`, `image/webp`, `image/png`, `application/x-protobuf`, etc.) byte-identically.

## Testing & Benchmarking

```sh
# Unit & real-socket loopback integration tests
cargo test --workspace

# Clippy (zero warnings)
cargo clippy --workspace --all-targets -- -D warnings

# Live PHP <-> Rust feature parity (corpus + HTTP/WMS + Mapbox/TileJSON/Fonts)
TILE_PROXY_PHP_REPO=/path/to/tile-proxy bench/check-feature-parity.sh

# Full PHP vs Rust throughput/latency comparison
TILE_PROXY_PHP_REPO=/path/to/tile-proxy bench/run-php-comparison.sh
```

See [BENCHMARK.md](BENCHMARK.md) for measured PHP 8.5 vs `tile-proxy-rs` results (up to **5.2×** faster on warm 200s, **15.1×** faster on hot-tile contention, and **7.4×** lower peak RSS).

## License

MIT — see [LICENSE](LICENSE).
