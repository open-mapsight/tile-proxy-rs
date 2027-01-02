//! `rasterAccess` (Rust-only, ignored by PHP): restrict which raster tiles a
//! public endpoint serves, so a request outside the configured zooms or area
//! never reaches the cache or an upstream server.
//!
//! ```jsonc
//! "rasterAccess": {
//!   "minZoom": 8,
//!   "maxZoom": 16,
//!   "tileBounds": [-0.51, 51.28, 0.33, 51.69], // [west, south, east, north], EPSG:4326
//!   "tileBoundsBuffer": 1                      // extra tiles around the bounds
//! }
//! ```
//!
//! `tileBounds` has the same meaning and validation as the per-style
//! `tileBounds` of the Mapbox style proxy: a tile is inside when its extent
//! strictly intersects the bounds. `tileBoundsBuffer` widens that by whole
//! tiles at every zoom, so viewport edges still render.

use crate::xyz::{MAX_LATITUDE, MAX_ZOOM, ORIGIN_SHIFT};
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct RasterAccess {
    pub min_zoom: Option<i64>,
    pub max_zoom: Option<i64>,
    /// `[west, south, east, north]` in EPSG:3857 metres.
    bounds_3857: Option<[f64; 4]>,
    pub tile_bounds: Option<[f64; 4]>,
    pub tile_bounds_buffer: i64,
}

/// Maximum `tileBoundsBuffer`: a few tiles of halo, not a way to unlock the world.
const MAX_BUFFER: i64 = 16;

fn lon_lat_to_meters(lon: f64, lat: f64) -> (f64, f64) {
    let x = lon * ORIGIN_SHIFT / 180.0;
    let y =
        ((90.0 + lat) * std::f64::consts::PI / 360.0).tan().ln() / (std::f64::consts::PI / 180.0);
    (x, y * ORIGIN_SHIFT / 180.0)
}

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|f| f.is_finite())
}

fn zoom(obj: &Map<String, Value>, key: &str) -> Result<Option<i64>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_i64() {
            Some(z) if (0..=MAX_ZOOM).contains(&z) => Ok(Some(z)),
            _ => Err(format!(
                "rasterAccess.{key} must be an integer from 0 to {MAX_ZOOM}"
            )),
        },
    }
}

impl RasterAccess {
    /// Parse the root `rasterAccess` object; `None` when it is absent.
    pub fn from_config(root: &Map<String, Value>) -> Result<Option<Self>, String> {
        let obj = match root.get("rasterAccess") {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Object(o)) => o,
            Some(_) => return Err("rasterAccess must be an object".into()),
        };
        let min_zoom = zoom(obj, "minZoom")?;
        let max_zoom = zoom(obj, "maxZoom")?;
        if let (Some(min), Some(max)) = (min_zoom, max_zoom) {
            if min > max {
                return Err("rasterAccess.minZoom must not exceed maxZoom".into());
            }
        }
        let tile_bounds = match obj.get("tileBounds") {
            None | Some(Value::Null) => None,
            Some(Value::Array(a)) if a.len() == 4 => {
                let mut b = [0.0; 4];
                for (i, v) in a.iter().enumerate() {
                    b[i] = number(v).ok_or(
                        "rasterAccess.tileBounds: expected [west, south, east, north] numbers",
                    )?;
                }
                if b[0] >= b[2]
                    || b[1] >= b[3]
                    || b[0] < -180.0
                    || b[2] > 180.0
                    || b[1] < -MAX_LATITUDE
                    || b[3] > MAX_LATITUDE
                {
                    return Err("rasterAccess.tileBounds: expected west < east and south < north within Web Mercator, without antimeridian crossing".into());
                }
                Some(b)
            }
            Some(_) => {
                return Err(
                    "rasterAccess.tileBounds: expected [west, south, east, north] numbers".into(),
                )
            }
        };
        let tile_bounds_buffer = match obj.get("tileBoundsBuffer") {
            None | Some(Value::Null) => 0,
            Some(v) => match v.as_i64() {
                Some(b) if (0..=MAX_BUFFER).contains(&b) => b,
                _ => {
                    return Err(format!(
                        "rasterAccess.tileBoundsBuffer must be an integer from 0 to {MAX_BUFFER}"
                    ))
                }
            },
        };
        let bounds_3857 = tile_bounds.map(|[w, s, e, n]| {
            let (min_x, min_y) = lon_lat_to_meters(w, s);
            let (max_x, max_y) = lon_lat_to_meters(e, n);
            [min_x, min_y, max_x, max_y]
        });
        Ok(Some(RasterAccess {
            min_zoom,
            max_zoom,
            bounds_3857,
            tile_bounds,
            tile_bounds_buffer,
        }))
    }

    /// Whether tile `z/x/y` may be served (and fetched upstream).
    pub fn allows(&self, z: i64, x: i64, y: i64) -> bool {
        if !(0..=MAX_ZOOM).contains(&z) {
            return false;
        }
        let n = 1i64 << z;
        if x < 0 || y < 0 || x >= n || y >= n {
            return false;
        }
        if self.min_zoom.is_some_and(|min| z < min) || self.max_zoom.is_some_and(|max| z > max) {
            return false;
        }
        let Some([bw, bs, be, bn]) = self.bounds_3857 else {
            return true;
        };
        // Extent of the (2·buffer + 1)² block of tiles centred on this tile.
        let b = self.tile_bounds_buffer;
        let size = 2.0 * ORIGIN_SHIFT / n as f64;
        let west = (x - b) as f64 * size - ORIGIN_SHIFT;
        let east = (x + b + 1) as f64 * size - ORIGIN_SHIFT;
        let north = ORIGIN_SHIFT - (y - b) as f64 * size;
        let south = ORIGIN_SHIFT - (y + b + 1) as f64 * size;
        east > bw && west < be && north > bs && south < bn
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(v: Value) -> Result<Option<RasterAccess>, String> {
        RasterAccess::from_config(v.as_object().unwrap())
    }

    /// Bounds equivalent to the EPSG:3857 box [-56000, 6670000, 36000, 6750000].
    fn demo() -> RasterAccess {
        let (w, s) = crate::xyz::meters_to_lon_lat(-56000.0, 6670000.0);
        let (e, n) = crate::xyz::meters_to_lon_lat(36000.0, 6750000.0);
        parse(json!({"rasterAccess": {
            "minZoom": 8, "maxZoom": 16,
            "tileBounds": [w, s, e, n], "tileBoundsBuffer": 1
        }}))
        .unwrap()
        .unwrap()
    }

    fn tile_of(z: i64, mx: f64, my: f64) -> (i64, i64) {
        let size = 2.0 * ORIGIN_SHIFT / (1i64 << z) as f64;
        (
            ((mx + ORIGIN_SHIFT) / size).floor() as i64,
            ((ORIGIN_SHIFT - my) / size).floor() as i64,
        )
    }

    #[test]
    fn absent_config_is_none() {
        assert_eq!(parse(json!({})).unwrap(), None);
        assert_eq!(parse(json!({"rasterAccess": null})).unwrap(), None);
    }

    #[test]
    fn zoom_range_and_area_with_buffer() {
        let a = demo();
        for z in 8..=16 {
            let (x, y) = tile_of(z, -14200.0, 6711500.0);
            assert!(a.allows(z, x, y), "centre z{z}");
            assert!(!a.allows(z, 0, 0), "world corner z{z}");
        }
        let (x, y) = tile_of(14, -14200.0, 6711500.0);
        assert!(!a.allows(7, x >> 7, y >> 7), "below minZoom");
        assert!(!a.allows(17, x << 3, y << 3), "above maxZoom");
        // West edge: the tile containing the edge, one buffer tile, and no more.
        let (wx, wy) = tile_of(16, -56000.0 + 1.0, 6711500.0);
        assert!(a.allows(16, wx, wy));
        assert!(a.allows(16, wx - 1, wy), "one buffer tile");
        assert!(!a.allows(16, wx - 2, wy), "beyond the buffer");
        // North edge likewise.
        let (nx, ny) = tile_of(16, -14200.0, 6750000.0 - 1.0);
        assert!(a.allows(16, nx, ny - 1));
        assert!(!a.allows(16, nx, ny - 2));
    }

    #[test]
    fn zero_buffer_matches_strict_intersection() {
        let a = parse(json!({"rasterAccess": {"tileBounds": [1, 1, 89, 45]}}))
            .unwrap()
            .unwrap();
        // z2 tiles: x=2 spans lon 0..90, y=1 spans lat 0..66.5.
        assert!(a.allows(2, 2, 1));
        assert!(!a.allows(2, 1, 1), "west of the bounds");
        assert!(!a.allows(2, 2, 2), "south of the bounds");
        assert!(!a.allows(2, 3, 1), "east of the bounds");
        assert!(!a.allows(2, 4, 1), "x beyond 2^z");
    }

    #[test]
    fn invalid_configs_are_rejected() {
        for cfg in [
            json!({"rasterAccess": []}),
            json!({"rasterAccess": {"minZoom": -1}}),
            json!({"rasterAccess": {"maxZoom": 31}}),
            json!({"rasterAccess": {"minZoom": 12, "maxZoom": 10}}),
            json!({"rasterAccess": {"tileBounds": [1, 2, 3]}}),
            json!({"rasterAccess": {"tileBounds": [10, 0, 5, 1]}}),
            json!({"rasterAccess": {"tileBounds": [0, -89, 1, 1]}}),
            json!({"rasterAccess": {"tileBounds": [0, 0, 1, "x"]}}),
            json!({"rasterAccess": {"tileBoundsBuffer": 17}}),
            json!({"rasterAccess": {"tileBoundsBuffer": 1.5}}),
        ] {
            assert!(parse(cfg.clone()).is_err(), "{cfg}");
        }
    }
}
