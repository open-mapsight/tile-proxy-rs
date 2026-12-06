//! A minimal, deterministic Mapbox Vector Tile (v2.1) protobuf writer plus the
//! synthetic Braunschweig vector world that matches the raster `synth` module.

use tile_proxy_rs::raster::synth::{self, BYPASS, CX, CY, LABELS, OKER, PARKS, RADIALS, RAILWAY};

pub const EXTENT: u32 = 4096;
const BUFFER: f64 = 64.0;

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn key(out: &mut Vec<u8>, field: u32, wire: u32) {
    varint(out, ((field << 3) | wire) as u64);
}

fn bytes_field(out: &mut Vec<u8>, field: u32, data: &[u8]) {
    key(out, field, 2);
    varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

fn packed(out: &mut Vec<u8>, field: u32, vals: &[u32]) {
    let mut tmp = Vec::with_capacity(vals.len() * 2);
    for &v in vals {
        varint(&mut tmp, v as u64);
    }
    bytes_field(out, field, &tmp);
}

pub fn zigzag(n: i32) -> u32 {
    ((n << 1) ^ (n >> 31)) as u32
}

fn cmd(id: u32, count: usize) -> u32 {
    (id & 7) | ((count as u32) << 3)
}

fn dedupe(points: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let mut out: Vec<(i32, i32)> = Vec::with_capacity(points.len());
    for &p in points {
        if out.last() != Some(&p) {
            out.push(p);
        }
    }
    out
}

pub fn geom_point(p: (i32, i32)) -> Vec<u32> {
    vec![cmd(1, 1), zigzag(p.0), zigzag(p.1)]
}

fn deltas(points: &[(i32, i32)], cursor: &mut (i32, i32), out: &mut Vec<u32>) {
    for &(x, y) in points {
        out.push(zigzag(x - cursor.0));
        out.push(zigzag(y - cursor.1));
        *cursor = (x, y);
    }
}

pub fn geom_line(points: &[(i32, i32)]) -> Option<Vec<u32>> {
    let pts = dedupe(points);
    if pts.len() < 2 {
        return None;
    }
    let mut out = vec![cmd(1, 1)];
    let mut cur = (0, 0);
    deltas(&pts[..1], &mut cur, &mut out);
    out.push(cmd(2, pts.len() - 1));
    deltas(&pts[1..], &mut cur, &mut out);
    Some(out)
}

/// Signed area in tile (y-down) coordinates; > 0 means clockwise on screen,
/// which the MVT spec requires for exterior rings.
fn ring_area(pts: &[(i32, i32)]) -> i64 {
    let mut a = 0i64;
    for i in 0..pts.len() {
        let (x0, y0) = pts[i];
        let (x1, y1) = pts[(i + 1) % pts.len()];
        a += x0 as i64 * y1 as i64 - x1 as i64 * y0 as i64;
    }
    a
}

pub fn geom_polygon(ring: &[(i32, i32)]) -> Option<Vec<u32>> {
    let mut pts = dedupe(ring);
    if pts.len() > 1 && pts.first() == pts.last() {
        pts.pop();
    }
    if pts.len() < 3 {
        return None;
    }
    let area = ring_area(&pts);
    if area == 0 {
        return None;
    }
    if area < 0 {
        pts.reverse();
    }
    let mut out = vec![cmd(1, 1)];
    let mut cur = (0, 0);
    deltas(&pts[..1], &mut cur, &mut out);
    out.push(cmd(2, pts.len() - 1));
    deltas(&pts[1..], &mut cur, &mut out);
    out.push(cmd(7, 1));
    Some(out)
}

pub struct Layer {
    name: String,
    keys: Vec<String>,
    values: Vec<String>,
    features: Vec<Vec<u8>>,
    next_id: u64,
}

impl Layer {
    pub fn new(name: &str) -> Self {
        Layer {
            name: name.into(),
            keys: vec![],
            values: vec![],
            features: vec![],
            next_id: 1,
        }
    }

    fn index(list: &mut Vec<String>, s: &str) -> u32 {
        match list.iter().position(|k| k == s) {
            Some(i) => i as u32,
            None => {
                list.push(s.to_string());
                (list.len() - 1) as u32
            }
        }
    }

    /// geom_type: 1 point, 2 linestring, 3 polygon.
    pub fn add(&mut self, geom_type: u32, geometry: Vec<u32>, tags: &[(&str, &str)]) {
        let mut t = Vec::with_capacity(tags.len() * 2);
        for (k, v) in tags {
            t.push(Self::index(&mut self.keys, k));
            t.push(Self::index(&mut self.values, v));
        }
        let mut f = Vec::new();
        key(&mut f, 1, 0);
        varint(&mut f, self.next_id);
        self.next_id += 1;
        if !t.is_empty() {
            packed(&mut f, 2, &t);
        }
        key(&mut f, 3, 0);
        varint(&mut f, geom_type as u64);
        packed(&mut f, 4, &geometry);
        self.features.push(f);
    }

    pub fn is_empty(&self) -> bool {
        self.features.is_empty()
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut l = Vec::new();
        key(&mut l, 15, 0);
        varint(&mut l, 2);
        bytes_field(&mut l, 1, self.name.as_bytes());
        for f in &self.features {
            bytes_field(&mut l, 2, f);
        }
        for k in &self.keys {
            bytes_field(&mut l, 3, k.as_bytes());
        }
        for v in &self.values {
            let mut val = Vec::new();
            bytes_field(&mut val, 1, v.as_bytes());
            bytes_field(&mut l, 4, &val);
        }
        key(&mut l, 5, 0);
        varint(&mut l, EXTENT as u64);
        bytes_field(out, 3, &l);
    }
}

/// Maps the synthetic world (z16 pixel offsets from Burgplatz) into one tile.
struct TileFrame {
    x0: f64,
    y0: f64,
    span: f64,
}

impl TileFrame {
    fn new(z: u32, x: u32, y: u32) -> Self {
        let scale = synth::zoom_scale(z);
        let span = 256.0 * scale;
        TileFrame {
            x0: x as f64 * span - CX,
            y0: y as f64 * span - CY,
            span,
        }
    }
    fn map(&self, dx: f64, dy: f64) -> (i32, i32) {
        let k = EXTENT as f64 / self.span;
        (
            ((dx - self.x0) * k).round() as i32,
            ((dy - self.y0) * k).round() as i32,
        )
    }
    fn intersects(&self, pts: &[(f64, f64)]) -> bool {
        let pad = BUFFER / EXTENT as f64 * self.span;
        let (mut a, mut b, mut c, mut d) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for &(px, py) in pts {
            a = a.min(px);
            b = b.min(py);
            c = c.max(px);
            d = d.max(py);
        }
        !(c < self.x0 - pad
            || a > self.x0 + self.span + pad
            || d < self.y0 - pad
            || b > self.y0 + self.span + pad)
    }
    fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x0 && px < self.x0 + self.span && py >= self.y0 && py < self.y0 + self.span
    }
    fn mapped(&self, pts: &[(f64, f64)]) -> Vec<(i32, i32)> {
        pts.iter().map(|&(a, b)| self.map(a, b)).collect()
    }
}

fn ellipse(a: f64, b: f64, cx: f64, cy: f64, n: usize) -> Vec<(f64, f64)> {
    (0..=n)
        .map(|i| {
            let t = (i % n) as f64 / n as f64 * std::f64::consts::TAU;
            (cx + a * t.cos(), cy + b * t.sin())
        })
        .collect()
}

fn pairs(p: &[[f64; 2]]) -> Vec<(f64, f64)> {
    p.iter().map(|q| (q[0], q[1])).collect()
}

/// Building footprints from the same hashed street lattice the raster renderer uses.
fn buildings(frame: &TileFrame, layer: &mut Layer) {
    for inner in [true, false] {
        let (sp, a, b, c, seed) = if inner {
            (110.0, 4.0, 3.0, 5.0, 7)
        } else {
            (180.0, 12.0, 5.0, 13.0, 3)
        };
        let corners = [
            (frame.x0, frame.y0),
            (frame.x0 + frame.span, frame.y0),
            (frame.x0, frame.y0 + frame.span),
            (frame.x0 + frame.span, frame.y0 + frame.span),
        ];
        let uv: Vec<(f64, f64)> = corners
            .iter()
            .map(|&(dx, dy)| ((a * dx + b * dy) / c, (-b * dx + a * dy) / c))
            .collect();
        let umin = uv.iter().map(|p| p.0).fold(f64::MAX, f64::min);
        let umax = uv.iter().map(|p| p.0).fold(f64::MIN, f64::max);
        let vmin = uv.iter().map(|p| p.1).fold(f64::MAX, f64::min);
        let vmax = uv.iter().map(|p| p.1).fold(f64::MIN, f64::max);
        let to_world = |u: f64, v: f64| ((a * u - b * v) / c, (b * u + a * v) / c);
        for iu in (umin / sp).floor() as i32..=(umax / sp).floor() as i32 {
            for iv in (vmin / sp).floor() as i32..=(vmax / sp).floor() as i32 {
                let (cu, cv) = ((iu as f64 + 0.5) * sp, (iv as f64 + 0.5) * sp);
                let (wx, wy) = to_world(cu, cv);
                if !frame.contains(wx, wy)
                    || (synth::ring_radius(wx, wy, 1150.0, 950.0, -60.0) < 1.0) != inner
                {
                    continue;
                }
                let h = synth::hash3(iu, iv, seed);
                if h.is_multiple_of(7) {
                    continue;
                }
                let m = 14.0 + ((h >> 3) % 18) as f64;
                let half = sp / 2.0;
                let mut boxes = vec![(m, sp - m, m, sp - m)];
                if (h >> 8) & 1 == 1 {
                    boxes = boxes
                        .into_iter()
                        .flat_map(|(x0, x1, y0, y1)| {
                            [(x0, half - 4.0, y0, y1), (half + 4.0, x1, y0, y1)]
                        })
                        .collect();
                }
                if (h >> 9) & 1 == 1 {
                    boxes = boxes
                        .into_iter()
                        .flat_map(|(x0, x1, y0, y1)| {
                            [(x0, x1, y0, half - 4.0), (x0, x1, half + 4.0, y1)]
                        })
                        .collect();
                }
                for (bi, (x0, x1, y0, y1)) in boxes.into_iter().enumerate() {
                    let (bu, bv) = (iu as f64 * sp, iv as f64 * sp);
                    let ring: Vec<(f64, f64)> = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
                        .iter()
                        .map(|&(p, q)| to_world(bu + p, bv + q))
                        .collect();
                    if let Some(g) = geom_polygon(&frame.mapped(&ring)) {
                        let levels = (2 + (h >> 12) % 4 + bi as u32).to_string();
                        layer.add(
                            3,
                            g,
                            &[
                                ("class", if inner { "historic" } else { "residential" }),
                                ("levels", &levels),
                            ],
                        );
                    }
                }
            }
        }
    }
}

/// Deterministic synthetic vector tile for (z, x, y).
pub fn vector_tile(z: u32, x: u32, y: u32) -> Vec<u8> {
    let frame = TileFrame::new(z, x, y);
    let mut water = Layer::new("water");
    let mut park = Layer::new("park");
    let mut building = Layer::new("building");
    let mut transport = Layer::new("transportation");
    let mut place = Layer::new("place");

    let line = |layer: &mut Layer, pts: &[(f64, f64)], tags: &[(&str, &str)]| {
        if frame.intersects(pts) {
            if let Some(g) = geom_line(&frame.mapped(pts)) {
                layer.add(2, g, tags);
            }
        }
    };

    line(
        &mut water,
        &pairs(&OKER),
        &[("class", "river"), ("name", "Oker")],
    );
    line(
        &mut water,
        &ellipse(1150.0, 950.0, 0.0, -60.0, 72),
        &[("class", "canal"), ("name", "Okerumflut")],
    );
    let park_names = [
        "Buergerpark",
        "Prinz-Albrecht-Park",
        "Inselwall",
        "Westpark",
    ];
    for (i, p) in PARKS.iter().enumerate() {
        let ring = ellipse(p[2], p[3], p[0], p[1], 40);
        if frame.intersects(&ring) {
            if let Some(g) = geom_polygon(&frame.mapped(&ring)) {
                park.add(3, g, &[("class", "park"), ("name", park_names[i])]);
            }
        }
    }
    buildings(&frame, &mut building);
    line(
        &mut transport,
        &pairs(&BYPASS),
        &[("class", "motorway"), ("ref", "A 391")],
    );
    line(
        &mut transport,
        &pairs(&RAILWAY),
        &[
            ("class", "rail"),
            ("name", "Bahnstrecke Hannover-Braunschweig"),
        ],
    );
    line(
        &mut transport,
        &ellipse(1330.0, 1120.0, 0.0, -40.0, 96),
        &[("class", "primary"), ("name", "Wallring")],
    );
    for (i, r) in RADIALS.iter().enumerate() {
        let mag = (r[0] * r[0] + r[1] * r[1]).sqrt();
        let (ux, uy) = (r[0] / mag, r[1] / mag);
        let pts: Vec<(f64, f64)> = (0..=8)
            .map(|k| {
                (
                    ux * (1000.0 + 1000.0 * k as f64),
                    uy * (1000.0 + 1000.0 * k as f64),
                )
            })
            .collect();
        let name = format!("Radial {}", i + 1);
        line(
            &mut transport,
            &pts,
            &[("class", "primary"), ("name", &name)],
        );
    }
    for (name, ax, ay, _, _) in LABELS.iter() {
        if frame.contains(*ax, *ay) {
            place.add(
                1,
                geom_point(frame.map(*ax, *ay)),
                &[("class", "label"), ("name", name)],
            );
        }
    }

    let mut out = Vec::new();
    for l in [&water, &park, &building, &transport, &place] {
        if !l.is_empty() {
            l.encode(&mut out);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zigzag_and_commands_follow_the_spec() {
        assert_eq!(
            [zigzag(0), zigzag(-1), zigzag(1), zigzag(-2), zigzag(2)],
            [0, 1, 2, 3, 4]
        );
        // spec example: point (25, 17)
        assert_eq!(geom_point((25, 17)), vec![9, 50, 34]);
        // spec example: linestring (2,2) (2,10) (10,10)
        assert_eq!(
            geom_line(&[(2, 2), (2, 10), (10, 10)]).unwrap(),
            vec![9, 4, 4, 18, 0, 16, 16, 0]
        );
        // exterior ring is emitted clockwise (positive area in y-down screen space)
        let g = geom_polygon(&[(3, 6), (8, 12), (20, 34), (3, 6)]).unwrap();
        assert_eq!(g, vec![9, 6, 12, 18, 10, 12, 24, 44, 15]);
    }

    #[test]
    fn vector_tiles_are_deterministic_protobuf_tiles() {
        let (x, y) = synth::center_tile(14);
        let a = vector_tile(14, x, y);
        assert_eq!(a, vector_tile(14, x, y));
        assert!(tile_proxy_rs::mime::looks_like_protobuf(&a));
        assert!(
            a.len() > 1000,
            "center tile has buildings/streets ({} bytes)",
            a.len()
        );
        let s = String::from_utf8_lossy(&a);
        for layer in ["building", "transportation", "water", "place"] {
            assert!(s.contains(layer), "{layer}");
        }
        assert_ne!(a, vector_tile(14, x + 1, y));
    }
}
