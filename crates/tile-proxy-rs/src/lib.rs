//! `tile-proxy-rs`: a Rust HTTP/HTTPS, WMS, raster-pipeline, and Mapbox/MapLibre
//! style tile proxy compatible with the PHP `tile-proxy` JSONC configuration
//! and on-disk cache layout.
//!
//! Module map (PHP source in parentheses):
//! * [`jsonc`] (`Utils::parseJsoncString`), [`config`]
//! * [`lock`] (`FileLock`), [`metadata`] (`Metadata`, `MetadataScope`)
//! * [`wms`] (`WmsUrl`), [`xyz`] (`XyzTile`), [`upstream`] (`UpstreamFetcher`)
//! * [`pipeline`] (`Result`, `Processor`, `SrcOp`, `MergeOp`, op cache rules)
//! * [`tile`] (`Base`), [`mapbox`] (`MapboxStyleProxy`, transforms, layer merger, Fontsource),
//!   [`http`] (`HttpResponse`), [`server`] (`Proxy` routing + Axum)
//! * [`raster`] (`Ops/ColorKeyOp`, GD semantics, PNG codec, synthetic tiles)
//! * [`prune`] (`CachePruner`)
//! * Rust-only public-endpoint limits: [`access`] (`rasterAccess`), [`budget`] (`upstreamBudget`)

pub mod access;
pub mod budget;
pub mod config;
pub mod error;
pub mod http;
pub mod jsonc;
pub mod lock;
pub mod mapbox;
pub mod metadata;
pub mod mime;
pub mod php;
pub mod pipeline;
pub mod prune;
pub mod raster;
pub mod server;
pub mod sha256;
pub mod tile;
pub mod upstream;
pub mod wms;
pub mod xyz;

pub mod golden;
