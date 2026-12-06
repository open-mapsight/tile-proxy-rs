# Changelog

All notable changes to `tile-proxy-rs` are documented in this file.

## [0.1.0] - 2026-12-06

Initial public release of `tile-proxy-rs` — a standalone Rust tile and Mapbox/MapLibre style proxy drop-in compatible with the JSONC configuration and on-disk cache layout of [`open-mapsight/tile-proxy`](https://github.com/open-mapsight/tile-proxy).

### Added
- **HTTP/HTTPS & `file://` upstreams:** async `reqwest` + `rustls` (`ring`, no OpenSSL) client with pooled connections, `timeout`, `connect_timeout`, `proxy`, custom headers, `Content-Type` validation (`laxContentTypes`), `last4xx`/`last5xx` cooldowns, stale fallback, default SSRF IP/DNS protection, and per-hop redirect validation.
- **WMS 1.1.1 & 1.3.0 support:** exact `EPSG:3857`, `EPSG:4326`, and `CRS:84` tile bounding boxes, WMS 1.3.0 axis order, `extraParams`, and `{bbox}`/`{bbox3857}`/`{bbox4326}` templates.
- **PHP-compatible disk cache & stampede control:** atomic writes matching `{cacheServerPath}[/{prefix}]/{z}/{x}/{y}-.metadata` + step files, default PHP-equivalent locked mode (`flock` + `touch`), and opt-in `--no-atime-lock` lock-free warm hits.
- **Pure-Rust PNG & GD-compatible raster ops:** `colorKey` (edge flood/global, soft/feather, `protectDarkerThan`), `colorFilter`, `merge`, `encode`, plus optional Rust-only ops behind `--allow-rust-ops`.
- **Mapbox/MapLibre style proxy:** style JSON (`/styles/{style}.json`) with all 6 transforms and layer merging, `tileBounds` enforcement, TileJSON, vector tiles, sprites, glyphs, and Fontsource web-font CSS/WOFF2 routes.
- **Distribution:** static Linux `amd64`/`arm64` musl binaries on GitHub Releases with CycloneDX SBOM and SLSA provenance attestations, plus multi-arch `ghcr.io/open-mapsight/tile-proxy-rs` container images.
