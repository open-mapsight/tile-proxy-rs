//! Deterministic synthetic "Braunschweig-style" city-map tiles.
//!
//! Zero external data: the Oker river and the Okerumflut ring, the Wallring,
//! radial arterials, a western bypass, a railway to the Hbf, parks, a rotated
//! street grid with buildings and bitmap-font labels — all procedurally drawn
//! in z16 world-pixel space around the Burgplatz (10.5236 E, 52.2636 N).
//!
//! Only IEEE-754 `+ - * /`, `sqrt`, `floor`, `abs`, `min`, `max` and 32-bit
//! integer hashing are used (no `sin`/`exp`/`pow`), so rendering is bit-exact
//! across platforms; `tile-proxy-rs golden` pins this with SHA-256.

use super::gd::{pack, GdImage};

/// Burgplatz in z16 world pixels (256-px tiles).
pub const CX: f64 = 8879043.0;
pub const CY: f64 = 5521755.0;
pub const TILE: usize = 256;

pub const LAND: [f64; 3] = [242.0, 239.0, 233.0];
pub const PARK: [f64; 3] = [205.0, 235.0, 176.0];
pub const BUILDING: [f64; 3] = [217.0, 208.0, 201.0];
pub const BUILDING_LINE: [f64; 3] = [196.0, 184.0, 174.0];
pub const CASING: [f64; 3] = [208.0, 208.0, 208.0];
pub const MINOR: [f64; 3] = [255.0, 255.0, 255.0];
pub const PRIMARY: [f64; 3] = [255.0, 248.0, 189.0];
pub const WATER: [f64; 3] = [170.0, 211.0, 223.0];
pub const MOTORWAY: [f64; 3] = [233.0, 144.0, 160.0];
pub const MOTORWAY_CASING: [f64; 3] = [194.0, 110.0, 125.0];
pub const RAIL: [f64; 3] = [150.0, 150.0, 150.0];
pub const INK: [u32; 3] = [51, 51, 51];
pub const HALO: [u32; 3] = [255, 255, 255];

pub const PARKS: [[f64; 4]; 4] = [
    [-300.0, 1900.0, 700.0, 380.0],
    [2300.0, -700.0, 520.0, 650.0],
    [1250.0, 250.0, 260.0, 330.0],
    [-2600.0, 300.0, 600.0, 900.0],
];

pub const OKER: [[f64; 2]; 11] = [
    [-900.0, 5200.0],
    [-1100.0, 3800.0],
    [-1350.0, 2600.0],
    [-1250.0, 1500.0],
    [-1180.0, 600.0],
    [-1220.0, -300.0],
    [-1050.0, -1200.0],
    [-700.0, -2000.0],
    [-450.0, -3000.0],
    [-600.0, -4200.0],
    [-500.0, -5600.0],
];

pub const BYPASS: [[f64; 2]; 5] = [
    [-3700.0, -7000.0],
    [-3900.0, -2500.0],
    [-3850.0, 0.0],
    [-3600.0, 3000.0],
    [-3200.0, 7000.0],
];

pub const RAILWAY: [[f64; 2]; 5] = [
    [-2600.0, 4600.0],
    [-600.0, 2600.0],
    [700.0, 2050.0],
    [2400.0, 1500.0],
    [5200.0, 1300.0],
];

pub const RADIALS: [[f64; 2]; 6] = [
    [3.0, -4.0],
    [5.0, 1.0],
    [1.0, 5.0],
    [-4.0, 3.0],
    [-5.0, -1.0],
    [-1.0, -5.0],
];

/// 5x7 bitmap font, rows top→bottom, bit 4 = leftmost column.
const FONT: [(char, [u8; 7]); 27] = [
    ('A', [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11]),
    ('B', [0x1e, 0x11, 0x11, 0x1e, 0x11, 0x11, 0x1e]),
    ('C', [0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e]),
    ('D', [0x1e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1e]),
    ('E', [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f]),
    ('F', [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x10]),
    ('G', [0x0e, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0f]),
    ('H', [0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11]),
    ('I', [0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e]),
    ('J', [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0c]),
    ('K', [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11]),
    ('L', [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f]),
    ('M', [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11]),
    ('N', [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11]),
    ('O', [0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e]),
    ('P', [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10]),
    ('Q', [0x0e, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0d]),
    ('R', [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11]),
    ('S', [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e]),
    ('T', [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04]),
    ('U', [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e]),
    ('V', [0x11, 0x11, 0x11, 0x11, 0x11, 0x0a, 0x04]),
    ('W', [0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0a]),
    ('X', [0x11, 0x11, 0x0a, 0x04, 0x0a, 0x11, 0x11]),
    ('Y', [0x11, 0x11, 0x0a, 0x04, 0x04, 0x04, 0x04]),
    ('Z', [0x1f, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1f]),
    (' ', [0, 0, 0, 0, 0, 0, 0]),
];

/// (text, dx, dy, min zoom, max zoom)
pub const LABELS: [(&str, f64, f64, u32, u32); 8] = [
    ("BRAUNSCHWEIG", 0.0, -120.0, 0, 14),
    ("ALTSTADT", -150.0, 250.0, 15, 30),
    ("BURGPLATZ", 60.0, -280.0, 16, 30),
    ("OKER", -1260.0, 1400.0, 14, 30),
    ("BUERGERPARK", -300.0, 1900.0, 14, 30),
    ("WALLRING", 900.0, -820.0, 15, 30),
    ("HBF", 700.0, 2150.0, 14, 30),
    ("PRINZ ALBRECHT PARK", 2300.0, -700.0, 15, 30),
];

fn glyph(c: char) -> &'static [u8; 7] {
    &FONT.iter().find(|(ch, _)| *ch == c).unwrap_or(&FONT[26]).1
}

/// 32-bit integer hash; JS twin uses `Math.imul` and `>>> 0`.
pub fn hash3(a: i32, b: i32, seed: u32) -> u32 {
    let mut h = (a as u32)
        .wrapping_mul(374761393)
        .wrapping_add((b as u32).wrapping_mul(668265263))
        .wrapping_add(seed.wrapping_mul(2246822519));
    h = (h ^ (h >> 13)).wrapping_mul(1274126177);
    h ^ (h >> 16)
}

#[inline]
fn cov(sd: f64, pw: f64) -> f64 {
    (0.5 - sd / pw).clamp(0.0, 1.0)
}

#[inline]
fn blend(c: &mut [f64; 3], l: &[f64; 3], k: f64) {
    if k > 0.0 {
        c[0] += (l[0] - c[0]) * k;
        c[1] += (l[1] - c[1]) * k;
        c[2] += (l[2] - c[2]) * k;
    }
}

fn polyline_dist(px: f64, py: f64, pts: &[[f64; 2]]) -> f64 {
    let mut best = f64::INFINITY;
    for i in 0..pts.len() - 1 {
        let ax = pts[i][0];
        let ay = pts[i][1];
        let ex = pts[i + 1][0] - ax;
        let ey = pts[i + 1][1] - ay;
        let len2 = ex * ex + ey * ey;
        let mut t = ((px - ax) * ex + (py - ay) * ey) / len2;
        t = t.clamp(0.0, 1.0);
        let qx = ax + t * ex;
        let qy = ay + t * ey;
        let ddx = px - qx;
        let ddy = py - qy;
        let d = (ddx * ddx + ddy * ddy).sqrt();
        if d < best {
            best = d;
        }
    }
    best
}

pub fn ring_radius(dx: f64, dy: f64, a: f64, b: f64, oy: f64) -> f64 {
    let tx = dx / a;
    let ty = (dy - oy) / b;
    (tx * tx + ty * ty).sqrt()
}

/// World units (z16 px) per output pixel: 2^(16-z), computed exactly.
pub fn zoom_scale(z: u32) -> f64 {
    let mut s = 1.0;
    let mut i = z;
    while i < 16 {
        s *= 2.0;
        i += 1;
    }
    while i > 16 {
        s /= 2.0;
        i -= 1;
    }
    s
}

/// Colour of the map at world offset (dx, dy) from the centre, pixel width `pw`.
pub fn sample(dx: f64, dy: f64, pw: f64) -> [f64; 3] {
    let mut c = LAND;

    // --- street grid frame (inner Altstadt vs. outer districts) ---
    let re = ring_radius(dx, dy, 1150.0, 950.0, -60.0);
    let inner = re < 1.0;
    let sp = if inner { 110.0 } else { 180.0 };
    let (u, v) = if inner {
        ((4.0 * dx + 3.0 * dy) / 5.0, (-3.0 * dx + 4.0 * dy) / 5.0)
    } else {
        (
            (12.0 * dx + 5.0 * dy) / 13.0,
            (-5.0 * dx + 12.0 * dy) / 13.0,
        )
    };
    let iu = (u / sp).floor();
    let iv = (v / sp).floor();
    let fu = u - iu * sp;
    let fv = v - iv * sp;

    // --- parks ---
    let mut park = 0.0f64;
    for p in PARKS.iter() {
        let q = ring_radius(dx - p[0], dy - p[1], p[2], p[3], 0.0);
        let k = cov((q - 1.0) * p[2].min(p[3]), pw);
        if k > park {
            park = k;
        }
    }

    // --- buildings ---
    let h = hash3(iu as i32, iv as i32, if inner { 7 } else { 3 });
    if !h.is_multiple_of(7) {
        let m = 14.0 + ((h >> 3) % 18) as f64;
        let half = sp / 2.0;
        let (mut x0, mut x1, mut y0, mut y1) = (m, sp - m, m, sp - m);
        if (h >> 8) & 1 == 1 {
            if fu < half {
                x1 = half - 4.0;
            } else {
                x0 = half + 4.0;
            }
        }
        if (h >> 9) & 1 == 1 {
            if fv < half {
                y1 = half - 4.0;
            } else {
                y0 = half + 4.0;
            }
        }
        let cxr = (x0 + x1) / 2.0;
        let cyr = (y0 + y1) / 2.0;
        let qx = (fu - cxr).abs() - (x1 - x0) / 2.0;
        let qy = (fv - cyr).abs() - (y1 - y0) / 2.0;
        let ox = qx.max(0.0);
        let oy = qy.max(0.0);
        let sd = (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0);
        let kb = cov(sd, pw) * (1.0 - park);
        blend(&mut c, &BUILDING, kb);
        let kl = cov(sd.abs() - 0.75, pw) * (1.0 - park);
        blend(&mut c, &BUILDING_LINE, kl);
    }

    blend(&mut c, &PARK, park);

    // --- minor streets ---
    let du = fu.min(sp - fu);
    let dv = fv.min(sp - fv);
    let ds = du.min(dv);
    blend(&mut c, &CASING, cov(ds - 8.5, pw) * (1.0 - park));
    blend(&mut c, &MINOR, cov(ds - 5.0, pw) * (1.0 - park));

    // --- railway ---
    let dr = polyline_dist(dx, dy, &RAILWAY);
    blend(&mut c, &RAIL, cov(dr - 3.0, pw));

    // --- water: Oker + Okerumflut ---
    let dw = polyline_dist(dx, dy, &OKER) - 26.0;
    let dring = (re - 1.0).abs() * 1000.0 - 22.0;
    blend(&mut c, &WATER, cov(dw.min(dring), pw));

    // --- primary roads: Wallring + radial arterials ---
    let rw = ring_radius(dx, dy, 1330.0, 1120.0, -40.0);
    let mut dp = (rw - 1.0).abs() * 1225.0;
    for r in RADIALS.iter() {
        let mag = (r[0] * r[0] + r[1] * r[1]).sqrt();
        let ux = r[0] / mag;
        let uy = r[1] / mag;
        let t = dx * ux + dy * uy;
        let d = if t > 1000.0 {
            (dx * uy - dy * ux).abs()
        } else {
            let ex = dx - ux * 1000.0;
            let ey = dy - uy * 1000.0;
            (ex * ex + ey * ey).sqrt()
        };
        if d < dp {
            dp = d;
        }
    }
    blend(&mut c, &CASING, cov(dp - 14.5, pw));
    blend(&mut c, &PRIMARY, cov(dp - 10.0, pw));

    // --- motorway bypass ---
    let dm = polyline_dist(dx, dy, &BYPASS);
    blend(&mut c, &MOTORWAY_CASING, cov(dm - 17.0, pw));
    blend(&mut c, &MOTORWAY, cov(dm - 13.0, pw));

    c
}

#[inline]
fn quantize(v: f64) -> u32 {
    (v + 0.5).floor().clamp(0.0, 255.0) as u32
}

struct PlacedLabel {
    chars: Vec<&'static [u8; 7]>,
    x0: i64,
    y0: i64,
    w: i64,
    k: i64,
}

impl PlacedLabel {
    fn ink(&self, gx: i64, gy: i64) -> bool {
        let lx = gx - self.x0;
        let ly = gy - self.y0;
        if lx < 0 || ly < 0 || lx >= self.w || ly >= 7 * self.k {
            return false;
        }
        let cell = 6 * self.k;
        let ci = (lx / cell) as usize;
        let col = (lx % cell) / self.k;
        if col >= 5 {
            return false;
        }
        let row = (ly / self.k) as usize;
        (self.chars[ci][row] >> (4 - col)) & 1 == 1
    }
}

fn place_labels(z: u32, scale: f64) -> Vec<PlacedLabel> {
    let k: i64 = if z >= 15 { 2 } else { 1 };
    LABELS
        .iter()
        .filter(|l| z >= l.3 && z <= l.4)
        .map(|(text, ax, ay, _, _)| {
            let chars: Vec<_> = text.chars().map(glyph).collect();
            let w = chars.len() as i64 * 6 * k - k;
            let gx = ((CX + ax) / scale).floor() as i64;
            let gy = ((CY + ay) / scale).floor() as i64;
            PlacedLabel {
                chars,
                x0: gx - w / 2,
                y0: gy - (7 * k) / 2,
                w,
                k,
            }
        })
        .collect()
}

/// Render tile (z, x, y) as an opaque GD image.
pub fn render_tile(z: u32, x: u32, y: u32) -> GdImage {
    let scale = zoom_scale(z);
    let labels: Vec<PlacedLabel> = place_labels(z, scale)
        .into_iter()
        .filter(|l| {
            let tx0 = x as i64 * TILE as i64 - 1;
            let ty0 = y as i64 * TILE as i64 - 1;
            l.x0 < tx0 + TILE as i64 + 2
                && l.x0 + l.w > tx0
                && l.y0 < ty0 + TILE as i64 + 2
                && l.y0 + 7 * l.k > ty0
        })
        .collect();
    let mut img = GdImage::new_filled(TILE, TILE, 0);
    for py in 0..TILE {
        let gy = y as i64 * TILE as i64 + py as i64;
        let dy = (gy as f64 + 0.5) * scale - CY;
        for px in 0..TILE {
            let gx = x as i64 * TILE as i64 + px as i64;
            let dx = (gx as f64 + 0.5) * scale - CX;
            let mut out = {
                let c = sample(dx, dy, scale);
                [quantize(c[0]), quantize(c[1]), quantize(c[2])]
            };
            if !labels.is_empty() {
                let is_ink = labels.iter().any(|l| l.ink(gx, gy));
                if is_ink {
                    out = INK;
                } else {
                    let mut halo = false;
                    'n: for ny in -1..=1 {
                        for nx in -1..=1 {
                            if (nx != 0 || ny != 0)
                                && labels.iter().any(|l| l.ink(gx + nx, gy + ny))
                            {
                                halo = true;
                                break 'n;
                            }
                        }
                    }
                    if halo {
                        out = HALO;
                    }
                }
            }
            img.set(px, py, pack(out[0], out[1], out[2], 0));
        }
    }
    img
}

/// The tile containing the Burgplatz at zoom `z`.
pub fn center_tile(z: u32) -> (u32, u32) {
    let s = zoom_scale(z);
    (
        (CX / s / TILE as f64).floor() as u32,
        (CY / s / TILE as f64).floor() as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::gd::{alpha, blue, green, red};
    use crate::sha256;

    #[test]
    fn hash_reference_values() {
        // pinned so the JS twin can assert the same numbers
        assert_eq!(hash3(0, 0, 0), 0);
        assert_eq!(hash3(1, 2, 3), hash3(1, 2, 3));
        assert_ne!(hash3(1, 2, 3), hash3(2, 1, 3));
        assert_eq!(hash3(-5, 17, 7), {
            let mut h = (-5i32 as u32)
                .wrapping_mul(374761393)
                .wrapping_add(17u32.wrapping_mul(668265263))
                .wrapping_add(7u32.wrapping_mul(2246822519));
            h = (h ^ (h >> 13)).wrapping_mul(1274126177);
            h ^ (h >> 16)
        });
    }

    #[test]
    fn center_tiles() {
        assert_eq!(center_tile(14), (8670, 5392));
        assert_eq!(center_tile(16), (34683, 21569));
        assert_eq!(zoom_scale(13), 8.0);
        assert_eq!(zoom_scale(18), 0.25);
    }

    #[test]
    fn tiles_are_deterministic_opaque_and_contain_key_colours() {
        let (x, y) = center_tile(15);
        let a = render_tile(15, x, y);
        let b = render_tile(15, x, y);
        assert_eq!(
            sha256::hex_digest(&a.to_rgba8()),
            sha256::hex_digest(&b.to_rgba8())
        );
        assert!(a.px.iter().all(|&p| alpha(p) == 0));
        let has = |img: &GdImage, rgb: [u32; 3]| {
            img.px.iter().any(|&p| [red(p), green(p), blue(p)] == rgb)
        };
        assert!(has(&a, [255, 255, 255]), "white minor streets");
        assert!(has(&a, [208, 208, 208]), "#d0d0d0 casings");
        let (x14, y14) = center_tile(14);
        assert!(
            has(&render_tile(14, x14, y14), [51, 51, 51]),
            "dark label ink"
        );
        let (x13, y13) = center_tile(13);
        let wide = render_tile(13, x13, y13);
        assert!(has(&wide, [255, 248, 189]), "#fff8bd primary roads");
        assert!(has(&wide, [170, 211, 223]), "Oker water");
        assert!(has(&wide, [205, 235, 176]), "parks");
    }
}
