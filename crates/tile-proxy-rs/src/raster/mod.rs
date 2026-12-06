//! Pure-Rust raster stack: PNG codec, libgd-compatible pixel model, the
//! tile-proxy raster ops and the deterministic synthetic tile generator.

pub mod gd;
pub mod ops;
pub mod png;
pub mod synth;

pub use gd::GdImage;
pub use ops::RasterOp;
