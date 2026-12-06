//! Deterministic golden raster-op fixtures.
//!
//! `tile-proxy-rs golden` renders synthetic tiles, runs op chains through the
//! Rust pipeline, and records SHA-256 digests of the resulting RGBA8 buffers
//! (GD alpha expanded identically to `imagePng`).

use crate::raster::{ops, synth, GdImage};
use crate::sha256;
use serde_json::{json, Value};

pub fn golden_tiles() -> Vec<(u32, u32, u32)> {
    let (x14, y14) = synth::center_tile(14);
    let (x15, y15) = synth::center_tile(15);
    let (x16, y16) = synth::center_tile(16);
    vec![
        (14, x14, y14),
        (15, x15, y15),
        (15, x15 - 1, y15 + 1),
        (16, x16, y16),
        (13, x14 / 2, y14 / 2),
    ]
}

pub fn golden_cases() -> Vec<(&'static str, usize, Value)> {
    vec![
        (
            "readme-stadtplan-ink",
            1,
            json!([{"op": "colorKey", "colors": ["#ffffff", "#fff8bd", "#d0d0d0"], "fuzz": 8,
            "fromEdges": false, "soft": true, "feather": 2, "protectDarkerThan": 80}]),
        ),
        (
            "hard-edge-flood-land",
            1,
            json!([{"op": "colorKey", "colors": ["#f2efe9"], "fuzz": 6}]),
        ),
        (
            "soft-fuzz-24-global",
            1,
            json!([{"op": "colorKey", "colors": ["#ffffff", "#fff8bd"], "fuzz": 24, "fromEdges": false, "soft": true}]),
        ),
        (
            "feather-3-no-soft",
            4,
            json!([{"op": "colorKey", "colors": ["#aad3df"], "fuzz": 10, "fromEdges": false, "feather": 3}]),
        ),
        (
            "protect-only",
            3,
            json!([{"op": "colorKey", "colors": ["#ffffff"], "fuzz": 0, "fromEdges": false, "protectDarkerThan": 120}]),
        ),
        (
            "tint-blue-40",
            0,
            json!([{"op": "tint", "color": "#0071ad", "amount": 40}]),
        ),
        (
            "recolor-streets",
            2,
            json!([{"op": "recolor", "from": ["#ffffff", "#fff8bd"], "to": "#e1eaf0", "fuzz": 4}]),
        ),
        (
            "brightness-contrast",
            4,
            json!([{"op": "brightness", "amount": -12}, {"op": "contrast", "amount": 35}]),
        ),
        (
            "grayscale-70-opacity-60",
            2,
            json!([{"op": "grayscale", "amount": 70}, {"op": "opacity", "amount": 60}]),
        ),
        (
            "dark-mode-chain",
            1,
            json!([{"op": "colorKey", "colors": ["#f2efe9"], "fuzz": 10, "soft": true, "feather": 1},
            {"op": "contrast", "amount": -40}, {"op": "brightness", "amount": -55}, {"op": "tint", "color": "#001f33", "amount": 30}]),
        ),
    ]
}

pub fn rgba_hash(img: &GdImage) -> String {
    sha256::hex_digest(&img.to_rgba8())
}

pub fn build() -> Result<Value, String> {
    let tiles = golden_tiles();
    let mut tile_json = Vec::new();
    let mut rendered = Vec::new();
    for &(z, x, y) in &tiles {
        let img = synth::render_tile(z, x, y);
        tile_json.push(json!({"z": z, "x": x, "y": y, "rgbaSha256": rgba_hash(&img)}));
        rendered.push(img);
    }
    let mut cases = Vec::new();
    for (name, tile_idx, op_list) in golden_cases() {
        let mut img = rendered[tile_idx].clone();
        ops::apply_op_list(&mut img, op_list.as_array().unwrap())?;
        let transparent = img
            .px
            .iter()
            .filter(|&&p| crate::raster::gd::alpha(p) == 127)
            .count();
        let partial = img
            .px
            .iter()
            .filter(|&&p| {
                let a = crate::raster::gd::alpha(p);
                a > 0 && a < 127
            })
            .count();
        // PNG roundtrip must be lossless in the GD domain.
        let back = GdImage::from_png(&img.to_png()).map_err(|e| e.to_string())?;
        if back != img {
            return Err(format!("PNG roundtrip changed pixels for case {name}"));
        }
        let (z, x, y) = tiles[tile_idx];
        cases.push(json!({
            "name": name,
            "tile": {"z": z, "x": x, "y": y},
            "ops": op_list,
            "rgbaSha256": rgba_hash(&img),
            "transparentPixels": transparent,
            "partialAlphaPixels": partial,
        }));
    }
    Ok(json!({
        "generator": "tile-proxy-rs golden",
        "alphaModel": "GD 7-bit alpha, exported as RGBA8 with a8 = 255 - ((a7 << 1) + (a7 >> 6))",
        "tiles": tile_json,
        "cases": cases,
    }))
}
