# Changelog

All notable changes to `tile-proxy-rs` are documented in this file.

## [Unreleased]

### Added
- **Public endpoint limits (Rust-only, ignored by PHP):** `rasterAccess` (`minZoom`, `maxZoom`, `tileBounds`, `tileBoundsBuffer`) answers `404` for raster tiles outside the configured zooms or area before the cache or upstream is touched. `upstreamBudget` (`perSecond`, `burst`, `perDay`, `minFreeBytes`, `stateFile`, `staleBrowserTtl`) charges each raster upstream fetch after the per-tile lock; when it is spent, expired cached tiles are served with a short browser TTL and uncached ones get `429` with `Retry-After`. Budget counters appear in `--admin-path` stats and `check-config` prints both settings.
- **`prune` subcommand:** port of `CachePruner::prune()` (`tile-proxy-rs prune --config FILE --max-age-days N`) for cache cleanup without a PHP runtime.

### Changed
- Raster `HEAD` requests never fetch upstream; they answer from the cache (expired or not) or with `404`.
- Methods other than `GET` and `HEAD` get `405` with `Allow: GET, HEAD`.

## [0.2.0] - 2026-12-22

### Added
- **HiDPI sprites and multi-sprite array rewriting (`mapbox/`):** Supports `@2x`, `@3x`, and `@4x` `.json`/`.png` sprite suffixes and rewrites MapLibre GL multi-source `sprite` arrays (`[{"id": ..., "url": ...}]`) to same-origin proxy URLs (parity with `open-mapsight/tile-proxy` `feat/maplibre-native-sprites-glyphs`).
- **Reverse-`mapFonts` & `glyphFontMap` PBF glyph resolution:** Automatically reverse-maps `mapFonts` targets back to upstream fontstack candidates (with optional `glyphFontMap` overrides) and fetches the first succeeding upstream PBF with striped caching and stale fallback.
- **Local SDF PBF glyph overrides (`localGlyphs`):** Optional per-style `file://` URL template (validated against `allowedSchemes` / `allowedPathPrefixes` and segment traversal checks) to serve local SDF `.pbf` glyph packs when present and seamlessly fall back to upstream PBF candidates for missing ranges or fonts.

## [0.1.1] - 2026-12-06

### Added
- **Proxy & `NO_PROXY` support:** Honors `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` and `NO_PROXY` environment variables automatically when `upstreamHttp.proxy` is unset, applies `NO_PROXY` (or `upstreamHttp.noProxy`) to explicit `upstreamHttp.proxy`, and supports `"proxy": false` to bypass environment proxies.
- **`tile-proxy` 2.8.0 failure-handling parity:** Rejects empty and undecodable upstream image responses before caching, treats temporary failures (`5xx`, `408`/`425`/`429`, timeouts/transport errors, mismatched `Content-Type`, empty/undecodable images) with `last5xx` cooldowns and `min(cacheBrowserTtl, cacheBrowserTtlFail)`, lowers browser TTL on failed merge overlays, and persists recorded cooldown metadata even if a later pipeline step errors.
- **Mapbox `olWebfonts` opt-out:** Honors `"olWebfonts": false` to omit `metadata["ol:webfonts"]` while keeping the default rewrite intact.

### Fixed
- **Musl DNS dual-stack resilience:** Resolves `AF_INET` and `AF_INET6` concurrently with a 150 ms sibling grace period so musl builds no longer fail valid IPv4-only hosts when `AAAA` returns `SERVFAIL`, while still enforcing SSRF checks on every returned address.
- **Upstream error diagnostics:** Logs full error cause chains on upstream transport failures, HTTP `5xx` responses, empty bodies, undecodable images, and merge source failures when `logErrors: true`.

## [0.1.0] - 2026-12-06

Initial public release of `tile-proxy-rs` — a standalone Rust tile and Mapbox/MapLibre style proxy drop-in compatible with the JSONC configuration and on-disk cache layout of [`open-mapsight/tile-proxy`](https://github.com/open-mapsight/tile-proxy).

### Added
- **HTTP/HTTPS & `file://` upstreams:** async `reqwest` + `rustls` (`ring`, no OpenSSL) client with pooled connections, `timeout`, `connect_timeout`, `proxy`, custom headers, `Content-Type` validation (`laxContentTypes`), `last4xx`/`last5xx` cooldowns, stale fallback, default SSRF IP/DNS protection, and per-hop redirect validation.
- **WMS 1.1.1 & 1.3.0 support:** exact `EPSG:3857`, `EPSG:4326`, and `CRS:84` tile bounding boxes, WMS 1.3.0 axis order, `extraParams`, and `{bbox}`/`{bbox3857}`/`{bbox4326}` templates.
- **PHP-compatible disk cache & stampede control:** atomic writes matching `{cacheServerPath}[/{prefix}]/{z}/{x}/{y}-.metadata` + step files, default PHP-equivalent locked mode (`flock` + `touch`), and opt-in `--no-atime-lock` lock-free warm hits.
- **Pure-Rust PNG & GD-compatible raster ops:** `colorKey` (edge flood/global, soft/feather, `protectDarkerThan`), `colorFilter`, `merge`, `encode`, plus optional Rust-only ops behind `--allow-rust-ops`.
- **Mapbox/MapLibre style proxy:** style JSON (`/styles/{style}.json`) with all 6 transforms and layer merging, `tileBounds` enforcement, TileJSON, vector tiles, sprites, glyphs, and Fontsource web-font CSS/WOFF2 routes.
- **Distribution:** static Linux `amd64`/`arm64` musl binaries on GitHub Releases with CycloneDX SBOM and SLSA provenance attestations, plus multi-arch `ghcr.io/open-mapsight/tile-proxy-rs` container images.
