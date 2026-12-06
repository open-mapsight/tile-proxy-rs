# Benchmark & Parity Report: PHP 8.5 vs `tile-proxy-rs`

Measured locally on an **AMD Ryzen 5 3600XT (6 cores / 12 threads, Linux)** running under `nice -n 15 ionice -c3`.

- **PHP baseline:** PHP 8.5.4 (CLI server with `PHP_CLI_SERVER_WORKERS=4`, OPcache enabled, `ext-gd`, Composer `vendor/autoload.php`) serving the reference PHP `tile-proxy` implementation.
- **Rust server:** `tile-proxy-rs` (`--release`, `--workers 4`) in both:
  - **`rust-locked`** (default, PHP-equivalent per-tile `flock()` + metadata read + `touch()` on every request), and
  - **`rust-lockfree`** (`--no-atime-lock`, lock-free warm hits with automatic locked fallback on cold/stale misses).
- **Corpus:** 500 deterministic tiles (300 raster PNG, 100 `colorKey` ink PNG, 100 MVT `.pbf`), 100 missing tiles (`404`), 7,149,844 total bytes, identical PHP on-disk cache layout.
- **Harness:** `tile-bench` closed-loop HTTP/1.1 clients (`3 × 1500 ms` + `300 ms` warm-up per cell, median req/s reported; every response status and body verified byte-for-byte).

> **Note:** PHP's built-in server (`php -S`) closes every connection (`Connection: close`), so its numbers include a loopback TCP handshake per request. Production PHP-FPM behind nginx amortizes client connections, though it still pays FastCGI + PHP runtime overhead per request.

## 1. Parity Verification

### 500-Tile Corpus Parity (`tile-bench parity`)

| Check | Match |
|---|---|
| Warm tile HTTP status (`200`) | **500 / 500** |
| Warm tile body SHA-256 | **500 / 500** |
| Conditional `If-Modified-Since` status (`304` raster / `200` PBF) | **500 / 500** |
| Conditional body SHA-256 | **500 / 500** |
| Missing tile `404` status & body (`tile not found`) | **100 / 100** |
| Non-hardening probes incl. `/map-assets/styles/bs-vector.json` | **8 / 8** (status + body SHA-256) |
| `HEAD` status & empty body | **1 / 1** |
| `Content-Type`, `Cache-Control`, `Last-Modified`, `ETag`, `Expires` | **1109 / 1109** each |
| `Content-Length` (200 / 304 responses) | **1004 / 1004** |
| Expected security-hardening divergences | **3** (`y-traversal` 400 vs 404, `nul-byte` 400 vs 500, `map-glyph-dot-segments` rejected before disk access) |

### Live HTTP, WMS & Mapbox Feature Parity (`bench/check-feature-parity.sh`)

All **16 / 16** live PHP 8.5.4 ↔ `tile-proxy-rs` checks matched **byte-for-byte** (HTTP status, headers, response body SHA-256, exact upstream request URLs received by the mock server, and exact on-disk cache directory tree & file SHA-256s):

- **HTTP tile upstream:** cold miss → atomic PHP cache layout (`-.metadata` + `-osm-0`) → warm hit (0 upstream fetches).
- **WMS 1.1.1 (`EPSG:3857`):** query merging (`?map=ortho`), `extraParams`, `TRANSPARENT`, exact `BBOX` formatting, cold → warm cache parity.
- **WMS 1.3.0 (`EPSG:4326`):** `CRS` parameter + `minLat,minLon,maxLat,maxLon` axis order, custom `512×512` tile size, cold → warm cache parity.
- **Mapbox Style JSON:** all 6 style transforms (`removeLayersById`, `removeLayersByIdContains`, `removeLayersByIdPrefixExcept`, `mapFonts`, `setLayerProperties`, `mergeAdjacentLayers`), `tileBounds`, `mapsight:attribution`, `ol:webfonts`, and source/sprite/glyph URL rewriting.
- **TileJSON:** source `attribution` override, `tileBounds` intersection, and tile template rewriting.
- **Vector tiles, sprites & glyphs:** `laxContentTypes` (`application/octet-stream` and omitted `Content-Type`), `.json`/`.png` sprites, URL-decoded glyph fontstacks, and SHA-1 cache layout.
- **Fontsource web-fonts:** allow-listed CSS subset filtering + weight aliasing (`600` → `500`), local `.woff2` proxying, and empty CSS fallback for unconfigured faces.

## 2. Throughput, Latency & Resource Usage

### Memory & Cache Audit

| Server | Self-parity checks | Peak RSS | Idle RSS | Metadata touched | 404 lock files |
|---|---:|---:|---:|---:|---:|
| `php` (4 workers) | 6010 / 6010 | **165.3 MiB** | 118.5 MiB | 400 / 400 | 100 |
| `rust-locked` (4 workers) | 6013 / 6013 | **22.4 MiB** | 5.8 MiB | 400 / 400 | 100 |
| `rust-lockfree` (4 workers) | 6013 / 6013 | **27.9 MiB** | 5.7 MiB | 0 / 400 | 100 |

### Throughput & Latency (0 errors, 0 body mismatches across all runs)

| Mix | Clients | PHP 8.5 req/s (p50 / p99 ms) | `rust-locked` req/s (p50 / p99 ms) | `rust-lockfree` req/s (p50 / p99 ms) | Locked / Lockfree vs PHP |
|---|---:|---:|---:|---:|---:|
| `hit` | 1 | 3,076 (0.314 / 0.449) | 8,783 (0.112 / 0.147) | 10,285 (0.094 / 0.137) | 2.9× / 3.3× |
| `hit` | 8 | 11,584 (0.542 / 1.626) | 29,503 (0.157 / 0.427) | 41,390 (0.165 / 0.660) | 2.5× / 3.6× |
| `hit` | 32 | 12,620 (2.316 / 3.918) | **50,937** (0.331 / 1.104) | **65,173** (0.458 / 1.132) | **4.0× / 5.2×** |
| `cond304` | 1 | 2,972 (0.322 / 0.512) | 8,329 (0.118 / 0.167) | 9,794 (0.097 / 0.164) | 2.8× / 3.3× |
| `cond304` | 8 | 10,581 (0.550 / 1.525) | 21,389 (0.180 / 1.062) | **55,809** (0.132 / 0.309) | 2.0× / **5.3×** |
| `cond304` | 32 | 11,237 (2.493 / 4.504) | **41,863** (0.326 / 1.969) | **52,154** (0.499 / 2.638) | **3.7× / 4.6×** |
| `miss404` | 1 | 2,449 (0.394 / 0.576) | 8,371 (0.116 / 0.181) | 6,593 (0.138 / 0.491) | 3.4× / 2.7× |
| `miss404` | 8 | 7,715 (0.622 / 1.696) | 18,607 (0.117 / 0.269) | 17,453 (0.135 / 0.728) | 2.4× / 2.3× |
| `miss404` | 32 | 7,789 (3.188 / 52.710) | 33,839 (0.158 / 50.243) | 36,530 (0.147 / 50.229) | 4.3× / 4.7× |
| `mixed` | 1 | 2,972 (0.327 / 0.472) | 8,067 (0.120 / 0.163) | 9,507 (0.100 / 0.154) | 2.7× / 3.2× |
| `mixed` | 8 | 11,314 (0.553 / 1.580) | 23,687 (0.183 / 1.071) | 36,197 (0.182 / 0.866) | 2.1× / 3.2× |
| `mixed` | 32 | 11,703 (2.502 / 4.466) | **41,622** (0.394 / 2.353) | **63,893** (0.445 / 1.381) | **3.6× / 5.5×** |
| `hot` | 1 | 2,689 (0.342 / 0.721) | 6,919 (0.131 / 0.459) | 10,487 (0.092 / 0.132) | 2.6× / 3.9× |
| `hot` | 8 | 4,194 (0.672 / 50.910) | 8,553 (0.130 / 50.220) | **53,826** (0.137 / 0.302) | 2.0× / **12.8×** |
| `hot` | 32 | 4,431 (5.867 / 54.955) | 10,998 (0.150 / 50.369) | **66,922** (0.434 / 1.283) | 2.5× / **15.1×** |

### CPU Cost per Request (c=32)

| Mix | PHP 8.5 | `rust-locked` | `rust-lockfree` |
|---|---:|---:|---:|
| `hit` | 319.1 µs/req | 117.1 µs/req | 92.8 µs/req |
| `cond304` | 329.9 µs/req | 111.0 µs/req | 83.2 µs/req |
| `mixed` | 360.6 µs/req | 114.7 µs/req | 92.3 µs/req |
| `hot` | 310.0 µs/req | 126.1 µs/req | 81.6 µs/req |

### Key Takeaways

- **Exact PHP parity (`rust-locked`):** 3.6×–4.3× higher throughput at `c=32`, ~3× lower CPU/req, and **7.4× lower peak RSS** (22.4 MiB vs 165.3 MiB), while preserving identical per-tile `flock()` coordination and access-time bookkeeping.
- **Hot-tile contention (`rust-lockfree`):** Skipping `flock()` + `touch()` on warm hits eliminates the 50 ms PHP-compatible lock retry backoff on heavily requested tiles, delivering **66,922 req/s** (15.1× PHP, 6.1× `rust-locked`) and cutting p99 latency from **54.96 ms to 1.28 ms** while still falling back to exclusive locking on cold/stale writes.
