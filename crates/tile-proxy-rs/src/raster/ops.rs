//! Raster operations on [`GdImage`].
//!
//! * `colorKey` is a line-by-line port of `Ops/ColorKeyOp.php` (hard/soft key,
//!   edge flood, 3x3 feather, protectDarkerThan) and is pixel-exact in GD's
//!   7-bit alpha domain.
//! * `colorFilter` (`reducedSaturation` / `muted` / `culture`) is an
//!   **approximation**: PHP delegates it to Imagick (`modulateImage`) and GD
//!   palette quantisation, which cannot be reproduced bit-exactly.
//! * `tint`, `recolor`, `brightness`, `contrast`, `opacity`, `grayscale` are
//!   **Rust extensions** (PHP's `Processor` rejects them with
//!   "No op handler"). They use deterministic integer-only math.

use super::gd::{self, alpha, blue, green, pack, red, GdImage, ALPHA_MAX};
use crate::php;
use serde_json::Value;

pub const PHP_OPS: &[&str] = &["colorFilter", "colorKey", "encode", "imgOpt", "merge"];
pub const RUST_EXTENSION_OPS: &[&str] = &[
    "tint",
    "recolor",
    "brightness",
    "contrast",
    "opacity",
    "grayscale",
];

pub fn is_rust_extension(op: &str) -> bool {
    RUST_EXTENSION_OPS.contains(&op)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColorKeyOptions {
    pub colors: Vec<[i64; 3]>,
    pub fuzz: i64,
    pub from_edges: bool,
    pub soft: bool,
    pub feather: i64,
    pub protect_darker_than: Option<i64>,
}

/// `ColorKeyOp::parseColors()`
pub fn parse_hex_colors(raw: &Value, what: &str) -> Result<Vec<[i64; 3]>, String> {
    let list = php::array_values(raw).ok_or_else(|| format!("{what} must be a list"))?;
    list.into_iter()
        .map(|c| parse_hex_color(c).ok_or_else(|| format!("{what} must be #RRGGBB")))
        .collect()
}

pub fn parse_hex_color(v: &Value) -> Option<[i64; 3]> {
    let s = v.as_str()?;
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let p = |i: usize| i64::from_str_radix(&hex[i..i + 2], 16).ok();
    Some([p(0)?, p(2)?, p(4)?])
}

impl ColorKeyOptions {
    /// Mirrors `__invoke` + `parseOptions()` + `normalizeOptions()`.
    pub fn from_config(cfg: &Value) -> Result<Self, String> {
        let empty = Value::Array(vec![]);
        let colors = parse_hex_colors(cfg.get("colors").unwrap_or(&empty), "colorKey colors")
            .map_err(|_| "colorKey colors must be #RRGGBB".to_string())?;
        let fuzz = cfg.get("fuzz").map(php::to_int).unwrap_or(0);
        let from_edges = cfg
            .get("fromEdges")
            .filter(|v| !v.is_null())
            .map(php::to_bool)
            .unwrap_or(true);
        let soft = cfg
            .get("soft")
            .filter(|v| !v.is_null())
            .map(php::to_bool)
            .unwrap_or(false);
        let feather = cfg
            .get("feather")
            .filter(|v| !v.is_null())
            .map(php::to_int)
            .unwrap_or(0);
        if feather < 0 {
            return Err("colorKey feather must be >= 0".into());
        }
        let protect = match cfg.get("protectDarkerThan") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let p = php::to_int(v);
                if !(0..=255).contains(&p) {
                    return Err("colorKey protectDarkerThan must be 0-255".into());
                }
                Some(p)
            }
        };
        Ok(ColorKeyOptions {
            colors,
            fuzz,
            from_edges,
            soft,
            feather,
            protect_darker_than: protect,
        })
    }
}

#[inline]
fn min_chebyshev(r: i64, g: i64, b: i64, colors: &[[i64; 3]]) -> i64 {
    let mut best = 255;
    for c in colors {
        let d = (r - c[0]).abs().max((g - c[1]).abs()).max((b - c[2]).abs());
        if d < best {
            best = d;
        }
    }
    best
}

#[inline]
fn is_key_pixel(p: u32, colors: &[[i64; 3]], fuzz: i64) -> bool {
    if alpha(p) >= ALPHA_MAX {
        return false;
    }
    min_chebyshev(red(p) as i64, green(p) as i64, blue(p) as i64, colors) <= fuzz
}

/// `ColorKeyOp::softGdAlpha()` – identical IEEE-754 expression to PHP/JS.
pub fn soft_gd_alpha(distance: i64, fuzz: i64) -> u32 {
    if distance == 0 {
        return ALPHA_MAX;
    }
    if fuzz <= 0 || distance >= fuzz {
        return 0;
    }
    ((1.0 - distance as f64 / fuzz as f64) * 127.0).round() as u32
}

/// `ColorKeyOp::cutImage()`
pub fn color_key(img: &mut GdImage, o: &ColorKeyOptions) -> Result<(), String> {
    if o.colors.is_empty() {
        return Err("colorKey requires `colors`".into());
    }
    let (w, h) = (img.width, img.height);
    let targets = if o.from_edges {
        edge_flood_targets(img, o)
    } else {
        global_targets(img, o)
    };
    for i in targets {
        let p = img.px[i];
        let (r, g, b) = (red(p), green(p), blue(p));
        let a = if o.soft {
            soft_gd_alpha(
                min_chebyshev(r as i64, g as i64, b as i64, &o.colors),
                o.fuzz,
            )
        } else {
            ALPHA_MAX
        };
        img.px[i] = pack(r, g, b, a);
    }
    if o.feather > 0 {
        feather_alpha(img, o.feather as usize);
    }
    if let Some(max_lum) = o.protect_darker_than {
        protect_dark(img, max_lum);
    }
    debug_assert_eq!(img.px.len(), w * h);
    Ok(())
}

fn global_targets(img: &GdImage, o: &ColorKeyOptions) -> Vec<usize> {
    (0..img.px.len())
        .filter(|&i| is_key_pixel(img.px[i], &o.colors, o.fuzz))
        .collect()
}

fn edge_flood_targets(img: &GdImage, o: &ColorKeyOptions) -> Vec<usize> {
    let (w, h) = (img.width as i64, img.height as i64);
    let mut visited = vec![false; img.px.len()];
    let mut queue: Vec<usize> = Vec::new();
    let enqueue = |x: i64, y: i64, visited: &mut Vec<bool>, queue: &mut Vec<usize>| {
        if x < 0 || y < 0 || x >= w || y >= h {
            return;
        }
        let i = (y * w + x) as usize;
        if visited[i] {
            return;
        }
        visited[i] = true;
        queue.push(i);
    };
    let key = |x: i64, y: i64| is_key_pixel(img.px[(y * w + x) as usize], &o.colors, o.fuzz);

    for x in 0..w {
        if key(x, 0) {
            enqueue(x, 0, &mut visited, &mut queue);
        }
        if key(x, h - 1) {
            enqueue(x, h - 1, &mut visited, &mut queue);
        }
    }
    for y in 0..h {
        if key(0, y) {
            enqueue(0, y, &mut visited, &mut queue);
        }
        if key(w - 1, y) {
            enqueue(w - 1, y, &mut visited, &mut queue);
        }
    }
    for y in 0..h {
        for x in 0..w {
            if alpha(img.px[(y * w + x) as usize]) < ALPHA_MAX {
                continue;
            }
            enqueue(x + 1, y, &mut visited, &mut queue);
            enqueue(x - 1, y, &mut visited, &mut queue);
            enqueue(x, y + 1, &mut visited, &mut queue);
            enqueue(x, y - 1, &mut visited, &mut queue);
        }
    }

    let mut targets = Vec::new();
    let mut head = 0;
    while head < queue.len() {
        let i = queue[head];
        head += 1;
        let (x, y) = ((i as i64) % w, (i as i64) / w);
        if !key(x, y) {
            continue;
        }
        targets.push(i);
        for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let (nx, ny) = (x + dx, y + dy);
            if nx < 0 || ny < 0 || nx >= w || ny >= h {
                continue;
            }
            let ni = (ny * w + nx) as usize;
            if visited[ni] || !key(nx, ny) {
                continue;
            }
            visited[ni] = true;
            queue.push(ni);
        }
    }
    targets
}

/// `ColorKeyOp::featherAlpha()`: `passes` × 3x3 [1 2 1; 2 4 2; 1 2 1]/16 on opacity.
pub fn feather_alpha(img: &mut GdImage, passes: usize) {
    let (w, h) = (img.width, img.height);
    let mut opacity: Vec<i64> = img
        .px
        .iter()
        .map(|&p| (ALPHA_MAX - alpha(p)) as i64)
        .collect();
    let mut next = opacity.clone();
    for _ in 0..passes {
        for y in 0..h {
            for x in 0..w {
                let mut sum = 0i64;
                for dy in -1i64..=1 {
                    for dx in -1i64..=1 {
                        let nx = (x as i64 + dx).clamp(0, w as i64 - 1) as usize;
                        let ny = (y as i64 + dy).clamp(0, h as i64 - 1) as usize;
                        let k = dx.abs() + dy.abs();
                        let weight = if k == 0 {
                            4
                        } else if k == 1 {
                            2
                        } else {
                            1
                        };
                        sum += opacity[ny * w + nx] * weight;
                    }
                }
                // (int)round($sum / 16): sum >= 0, so half-up == half-away-from-zero.
                next[y * w + x] = (sum + 8) / 16;
            }
        }
        std::mem::swap(&mut opacity, &mut next);
    }
    for (p, op) in img.px.iter_mut().zip(opacity) {
        *p = pack(red(*p), green(*p), blue(*p), ALPHA_MAX - op as u32);
    }
}

/// `ColorKeyOp::protectDark()`
pub fn protect_dark(img: &mut GdImage, max_luminance: i64) {
    for p in img.px.iter_mut() {
        let a = alpha(*p);
        if a == 0 || a == ALPHA_MAX {
            continue;
        }
        let (r, g, b) = (red(*p) as i64, green(*p) as i64, blue(*p) as i64);
        let lum = (r * 299 + g * 587 + b * 114) / 1000;
        if lum > max_luminance {
            continue;
        }
        *p = pack(red(*p), green(*p), blue(*p), 0);
    }
}

// ---------------------------------------------------------------------------
// Rust extension ops (deterministic integer-exact math)
// ---------------------------------------------------------------------------

/// Round-half-up integer division for `d > 0` (== JS `Math.floor((2n+d)/(2d))`).
#[inline]
pub fn rdiv(n: i64, d: i64) -> i64 {
    (2 * n + d).div_euclid(2 * d)
}

#[inline]
fn clamp255(v: i64) -> u32 {
    v.clamp(0, 255) as u32
}

fn amount(cfg: &Value, key: &str, default: i64, lo: i64, hi: i64, op: &str) -> Result<i64, String> {
    let v = match cfg.get(key) {
        None | Some(Value::Null) => default,
        Some(v) => php::to_int(v),
    };
    if v < lo || v > hi {
        return Err(format!("{op} {key} must be {lo}..{hi}"));
    }
    Ok(v)
}

#[derive(Debug, Clone, PartialEq)]
pub enum ColorFilterKind {
    ReducedSaturation,
    Muted,
    Culture,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RasterOp {
    ColorKey(ColorKeyOptions),
    ColorFilter(ColorFilterKind),
    Tint {
        color: [i64; 3],
        amount: i64,
    },
    Recolor {
        from: Vec<[i64; 3]>,
        to: [i64; 3],
        fuzz: i64,
    },
    Brightness(i64),
    Contrast(i64),
    Opacity(i64),
    Grayscale(i64),
}

impl RasterOp {
    /// Parse a pixel op (`colorKey`, `colorFilter`, or a Rust extension) from its JSON config.
    pub fn from_config(op: &str, cfg: &Value) -> Result<RasterOp, String> {
        Ok(match op {
            "colorKey" => RasterOp::ColorKey(ColorKeyOptions::from_config(cfg)?),
            "colorFilter" => {
                RasterOp::ColorFilter(match cfg.get("filter").and_then(Value::as_str) {
                    Some("reducedSaturation") => ColorFilterKind::ReducedSaturation,
                    Some("muted") => ColorFilterKind::Muted,
                    Some("culture") => ColorFilterKind::Culture,
                    other => {
                        return Err(format!(
                            "Unsupported color filter: \"{}\"",
                            other.unwrap_or_default()
                        ));
                    }
                })
            }
            "tint" => RasterOp::Tint {
                color: cfg
                    .get("color")
                    .and_then(parse_hex_color)
                    .ok_or("tint color must be #RRGGBB")?,
                amount: amount(cfg, "amount", 50, 0, 100, "tint")?,
            },
            "recolor" => RasterOp::Recolor {
                from: parse_hex_colors(cfg.get("from").unwrap_or(&Value::Null), "recolor from")?,
                to: cfg
                    .get("to")
                    .and_then(parse_hex_color)
                    .ok_or("recolor to must be #RRGGBB")?,
                fuzz: amount(cfg, "fuzz", 0, 0, 255, "recolor")?,
            },
            "brightness" => {
                RasterOp::Brightness(amount(cfg, "amount", 0, -100, 100, "brightness")?)
            }
            "contrast" => RasterOp::Contrast(amount(cfg, "amount", 0, -100, 100, "contrast")?),
            "opacity" => RasterOp::Opacity(amount(cfg, "amount", 100, 0, 100, "opacity")?),
            "grayscale" => RasterOp::Grayscale(amount(cfg, "amount", 100, 0, 100, "grayscale")?),
            other => return Err(format!("No op handler for `{other}`")),
        })
    }

    pub fn apply(&self, img: &mut GdImage) -> Result<(), String> {
        match self {
            RasterOp::ColorKey(o) => color_key(img, o)?,
            RasterOp::ColorFilter(kind) => color_filter_approx(img, kind),
            RasterOp::Tint { color, amount } => {
                map_rgb(img, |v, c| v + rdiv((color[c] - v) * amount, 100))
            }
            RasterOp::Recolor { from, to, fuzz } => {
                for p in img.px.iter_mut() {
                    if alpha(*p) < ALPHA_MAX
                        && min_chebyshev(red(*p) as i64, green(*p) as i64, blue(*p) as i64, from)
                            <= *fuzz
                    {
                        *p = pack(to[0] as u32, to[1] as u32, to[2] as u32, alpha(*p));
                    }
                }
            }
            RasterOp::Brightness(a) => {
                let delta = rdiv(255 * a, 100);
                map_rgb(img, |v, _| v + delta)
            }
            RasterOp::Contrast(a) => map_rgb(img, |v, _| rdiv((v - 128) * (100 + a), 100) + 128),
            RasterOp::Opacity(a) => {
                for p in img.px.iter_mut() {
                    let op = (ALPHA_MAX - alpha(*p)) as i64;
                    let new_alpha = ALPHA_MAX as i64 - rdiv(op * a, 100);
                    *p = pack(red(*p), green(*p), blue(*p), new_alpha as u32);
                }
            }
            RasterOp::Grayscale(a) => {
                for p in img.px.iter_mut() {
                    let (r, g, b) = (red(*p) as i64, green(*p) as i64, blue(*p) as i64);
                    let l = rdiv(r * 299 + g * 587 + b * 114, 1000);
                    let f = |v: i64| clamp255(v + rdiv((l - v) * a, 100));
                    *p = pack(f(r), f(g), f(b), alpha(*p));
                }
            }
        }
        Ok(())
    }
}

fn map_rgb(img: &mut GdImage, f: impl Fn(i64, usize) -> i64) {
    for p in img.px.iter_mut() {
        let r = clamp255(f(red(*p) as i64, 0));
        let g = clamp255(f(green(*p) as i64, 1));
        let b = clamp255(f(blue(*p) as i64, 2));
        *p = pack(r, g, b, alpha(*p));
    }
}

/// Parse and apply a list of op configs (as found after `src` in `ops`).
pub fn apply_op_list(img: &mut GdImage, ops: &[Value]) -> Result<(), String> {
    for cfg in ops {
        let name = cfg
            .get("op")
            .and_then(Value::as_str)
            .ok_or("op entry without `op`")?;
        RasterOp::from_config(name, cfg)?.apply(img)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// colorFilter approximation
// ---------------------------------------------------------------------------

fn rgb_to_hsl(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let (r, g, b) = (r / 255.0, g / 255.0, b / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    if d == 0.0 {
        return (0.0, 0.0, l);
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs());
    let mut h = if max == r {
        60.0 * (((g - b) / d) % 6.0)
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    if max == r && b > g {
        h += 360.0;
    }
    (h, s, l)
}

fn hsl_to_rgb(h: f64, s: f64, l: f64) -> (f64, f64, f64) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    (
        ((r + m) * 255.0).floor(),
        ((g + m) * 255.0).floor(),
        ((b + m) * 255.0).floor(),
    )
}

fn color_filter_approx(img: &mut GdImage, kind: &ColorFilterKind) {
    for p in img.px.iter_mut() {
        let (h, s, l) = rgb_to_hsl(red(*p) as f64, green(*p) as f64, blue(*p) as f64);
        let (h, s, l, a) = match kind {
            ColorFilterKind::ReducedSaturation => (h, s * 0.60, l, alpha(*p)),
            ColorFilterKind::Muted => {
                let (mut h, mut s, mut l) = (h, s * 0.42, l);
                if !(5.0..=355.0).contains(&h) {
                    s = s * 70.0 / 100.0;
                    l = (l + 0.005).min(1.0);
                    h = (h - 5.0).rem_euclid(360.0);
                }
                (h, s, l, alpha(*p))
            }
            // PHP's manipulatePixelsHsl() drops alpha (pixels become opaque).
            ColorFilterKind::Culture => (h, s * 0.1, (l * 1.1).min(1.0), 0),
        };
        let (r, g, b) = hsl_to_rgb(h, s, l);
        *p = pack(
            clamp255(r as i64),
            clamp255(g as i64),
            clamp255(b as i64),
            a,
        );
    }
}

pub fn decode_apply_encode(png_bytes: &[u8], ops: &[RasterOp]) -> Result<Vec<u8>, String> {
    let mut img = GdImage::from_png(png_bytes).map_err(|e| e.to_string())?;
    for op in ops {
        op.apply(&mut img)?;
    }
    Ok(img.to_png())
}

pub use gd::copy_blend;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn solid(w: usize, h: usize, r: u32, g: u32, b: u32) -> GdImage {
        GdImage::new_filled(w, h, pack(r, g, b, 0))
    }
    fn opts(colors: &[[i64; 3]], fuzz: i64, from_edges: bool) -> ColorKeyOptions {
        ColorKeyOptions {
            colors: colors.to_vec(),
            fuzz,
            from_edges,
            soft: false,
            feather: 0,
            protect_darker_than: None,
        }
    }
    fn assert_transparent(img: &GdImage, x: usize, y: usize) {
        assert_eq!(
            alpha(img.get(x, y)),
            127,
            "expected transparent pixel at ({x},{y})"
        );
    }
    fn assert_rgb(img: &GdImage, x: usize, y: usize, r: u32, g: u32, b: u32) {
        assert_eq!(img.get(x, y), pack(r, g, b, 0), "pixel ({x},{y})");
    }

    // ---- ports of tests/ColorKeyOpTest.php -------------------------------

    #[test]
    fn parse_colors_reads_hex_triples() {
        let o = ColorKeyOptions::from_config(&json!({"colors": ["#000000", "#FFFFFF", "#0a141e"]}))
            .unwrap();
        assert_eq!(o.colors, vec![[0, 0, 0], [255, 255, 255], [10, 20, 30]]);
    }

    #[test]
    fn parse_colors_rejects_invalid_values() {
        for bad in [
            json!("#000"),
            json!("#00000000"),
            json!("000000"),
            json!("rgb(0,0,0)"),
            json!(0),
            json!([0, 0, 0]),
        ] {
            let err = ColorKeyOptions::from_config(&json!({"colors": [bad]})).unwrap_err();
            assert_eq!(err, "colorKey colors must be #RRGGBB");
        }
    }

    #[test]
    fn cut_image_requires_colors() {
        let mut img = solid(2, 2, 0, 0, 0);
        assert_eq!(
            color_key(&mut img, &opts(&[], 0, false)).unwrap_err(),
            "colorKey requires `colors`"
        );
    }

    #[test]
    fn global_key_removes_every_match_including_interior() {
        let mut img = solid(5, 5, 255, 255, 255);
        img.set(2, 2, pack(0, 0, 0, 0));
        color_key(&mut img, &opts(&[[0, 0, 0]], 0, false)).unwrap();
        assert_transparent(&img, 2, 2);
        assert_rgb(&img, 0, 0, 255, 255, 255);
    }

    #[test]
    fn edge_flood_leaves_isolated_interior_key_color() {
        let mut img = solid(5, 5, 255, 255, 255);
        img.set(2, 2, pack(0, 0, 0, 0));
        color_key(&mut img, &opts(&[[0, 0, 0]], 0, true)).unwrap();
        assert_rgb(&img, 2, 2, 0, 0, 0);
        assert_rgb(&img, 0, 0, 255, 255, 255);
    }

    #[test]
    fn edge_flood_removes_key_color_connected_to_border() {
        let mut img = solid(5, 5, 255, 255, 255);
        for y in 0..5 {
            img.set(0, y, pack(0, 0, 0, 0));
        }
        img.set(1, 2, pack(0, 0, 0, 0));
        color_key(&mut img, &opts(&[[0, 0, 0]], 0, true)).unwrap();
        assert_transparent(&img, 0, 0);
        assert_transparent(&img, 0, 2);
        assert_transparent(&img, 1, 2);
        assert_rgb(&img, 2, 2, 255, 255, 255);
    }

    #[test]
    fn edge_flood_continues_from_existing_transparency() {
        let mut img = solid(5, 5, 255, 255, 255);
        for y in 1..=3 {
            for x in 1..=3 {
                img.set(x, y, pack(0, 0, 0, 0));
            }
        }
        img.set(2, 2, pack(0, 0, 0, 127));
        color_key(&mut img, &opts(&[[0, 0, 0]], 0, true)).unwrap();
        assert_transparent(&img, 1, 1);
        assert_transparent(&img, 2, 2);
        assert_transparent(&img, 3, 3);
        assert_rgb(&img, 0, 0, 255, 255, 255);
    }

    #[test]
    fn fuzz_matches_nearby_colors_and_not_outside() {
        let mut img = solid(1, 1, 8, 0, 0);
        color_key(&mut img, &opts(&[[0, 0, 0]], 8, false)).unwrap();
        assert_transparent(&img, 0, 0);
        let mut img = solid(1, 1, 9, 0, 0);
        color_key(&mut img, &opts(&[[0, 0, 0]], 8, false)).unwrap();
        assert_rgb(&img, 0, 0, 9, 0, 0);
    }

    #[test]
    fn soft_key_exact_half_and_outside() {
        let mut o = opts(&[[255, 248, 189]], 8, false);
        o.soft = true;
        let mut img = solid(1, 1, 255, 248, 189);
        color_key(&mut img, &o).unwrap();
        assert_transparent(&img, 0, 0);

        let mut o = opts(&[[0, 0, 0]], 8, false);
        o.soft = true;
        let mut img = solid(1, 1, 4, 0, 0);
        color_key(&mut img, &o).unwrap();
        assert_eq!(alpha(img.get(0, 0)), 64);
        assert_eq!(
            (
                red(img.get(0, 0)),
                green(img.get(0, 0)),
                blue(img.get(0, 0))
            ),
            (4, 0, 0)
        );

        let mut img = solid(1, 1, 9, 0, 0);
        color_key(&mut img, &o).unwrap();
        assert_rgb(&img, 0, 0, 9, 0, 0);
    }

    #[test]
    fn feather_blurs_hard_knockout_into_neighbors() {
        let mut img = solid(3, 3, 255, 255, 255);
        img.set(1, 1, pack(0, 0, 0, 0));
        let mut o = opts(&[[0, 0, 0]], 0, false);
        o.feather = 1;
        color_key(&mut img, &o).unwrap();
        let (center, edge, corner) = (
            alpha(img.get(1, 1)),
            alpha(img.get(1, 0)),
            alpha(img.get(0, 0)),
        );
        assert!(center > 0 && edge > 0);
        assert!(center > edge);
        assert!(edge > corner);
        // exact values: opacity 127 everywhere except the centre (0).
        // centre: (127*12)/16 = 95.25 → 95 → alpha 32; edge: (127*14)/16 → 111 → 16; corner: (127*15)/16 → 119 → 8
        assert_eq!((center, edge, corner), (32, 16, 8));
    }

    #[test]
    fn protect_darker_than_restores_partial_dark_pixels() {
        let mut img = solid(3, 3, 255, 248, 189);
        img.set(1, 1, pack(20, 20, 20, 0));
        let mut o = opts(&[[255, 248, 189]], 0, false);
        o.feather = 1;
        o.protect_darker_than = Some(80);
        color_key(&mut img, &o).unwrap();
        assert_rgb(&img, 1, 1, 20, 20, 20);
        assert!(alpha(img.get(0, 0)) > 0);
    }

    #[test]
    fn protect_darker_than_does_not_restore_fully_transparent_fills() {
        let mut img = solid(1, 1, 20, 20, 20);
        let mut o = opts(&[[20, 20, 20]], 0, false);
        o.protect_darker_than = Some(80);
        color_key(&mut img, &o).unwrap();
        assert_transparent(&img, 0, 0);
    }

    #[test]
    fn parse_options_rejects_negative_feather_and_bad_protect() {
        assert_eq!(
            ColorKeyOptions::from_config(&json!({"colors": ["#000000"], "feather": -1}))
                .unwrap_err(),
            "colorKey feather must be >= 0"
        );
        assert!(ColorKeyOptions::from_config(
            &json!({"colors": ["#000000"], "protectDarkerThan": 256})
        )
        .is_err());
    }

    #[test]
    fn options_use_php_casts() {
        let o = ColorKeyOptions::from_config(&json!({
            "colors": ["#ffffff"], "fuzz": "8", "fromEdges": 0, "soft": "yes", "feather": 2.9
        }))
        .unwrap();
        assert_eq!(
            (o.fuzz, o.from_edges, o.soft, o.feather),
            (8, false, true, 2)
        );
    }

    // ---- extension ops ----------------------------------------------------

    #[test]
    fn rdiv_rounds_half_up() {
        assert_eq!(rdiv(5, 10), 1);
        assert_eq!(rdiv(4, 10), 0);
        assert_eq!(rdiv(-5, 10), 0);
        assert_eq!(rdiv(-6, 10), -1);
        assert_eq!(rdiv(25500, 100), 255);
    }

    #[test]
    fn extension_ops_math() {
        let mut img = GdImage::new_filled(1, 1, pack(100, 150, 200, 20));
        RasterOp::from_config("tint", &json!({"color": "#ff0000", "amount": 50}))
            .unwrap()
            .apply(&mut img)
            .unwrap();
        assert_eq!(img.get(0, 0), pack(178, 75, 100, 20));

        let mut img = GdImage::new_filled(1, 1, pack(10, 128, 250, 0));
        RasterOp::Brightness(10).apply(&mut img).unwrap();
        assert_eq!(img.get(0, 0), pack(36, 154, 255, 0));
        RasterOp::Contrast(-50).apply(&mut img).unwrap();
        assert_eq!(img.get(0, 0), pack(82, 141, 192, 0));

        let mut img = GdImage::new_filled(1, 1, pack(255, 0, 0, 0));
        RasterOp::Grayscale(100).apply(&mut img).unwrap();
        assert_eq!(img.get(0, 0), pack(76, 76, 76, 0));

        let mut img = GdImage::new_filled(1, 1, pack(1, 2, 3, 27));
        RasterOp::Opacity(50).apply(&mut img).unwrap();
        assert_eq!(alpha(img.get(0, 0)), 77);

        let mut img = GdImage::new_filled(2, 1, pack(255, 255, 255, 5));
        img.set(1, 0, pack(250, 250, 250, 0));
        RasterOp::from_config(
            "recolor",
            &json!({"from": ["#ffffff"], "to": "#e8f0f8", "fuzz": 2}),
        )
        .unwrap()
        .apply(&mut img)
        .unwrap();
        assert_eq!(img.get(0, 0), pack(0xe8, 0xf0, 0xf8, 5));
        assert_eq!(img.get(1, 0), pack(250, 250, 250, 0));
    }

    #[test]
    fn extension_validation() {
        assert!(RasterOp::from_config("brightness", &json!({"amount": 101})).is_err());
        assert!(RasterOp::from_config("tint", &json!({"color": "red"})).is_err());
        assert_eq!(
            RasterOp::from_config("unknown", &json!({})).unwrap_err(),
            "No op handler for `unknown`"
        );
    }

    #[test]
    fn color_filter_approx_does_not_panic_on_grays() {
        let mut img = GdImage::new_filled(2, 1, pack(128, 128, 128, 0));
        img.set(1, 0, pack(255, 0, 0, 10));
        RasterOp::ColorFilter(ColorFilterKind::Culture)
            .apply(&mut img)
            .unwrap();
        RasterOp::ColorFilter(ColorFilterKind::Muted)
            .apply(&mut img)
            .unwrap();
        RasterOp::ColorFilter(ColorFilterKind::ReducedSaturation)
            .apply(&mut img)
            .unwrap();
    }
}
