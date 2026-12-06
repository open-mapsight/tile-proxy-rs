//! Minimal pure-Rust PNG codec (zlib via `flate2`/miniz_oxide).
//!
//! Decoding supports every standard colour type and bit depth, PLTE/tRNS and
//! Adam7 interlacing, and keeps the *raw* sample model (palette indices, gray
//! levels) so `gd.rs` can reproduce libgd's exact import rules. Encoding writes
//! 8-bit RGB or RGBA with a deterministic per-row filter heuristic.

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use std::io::{Read, Write};

const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
/// Refuse absurd dimensions before allocating (tiles are 256..1024 px).
pub const MAX_DIMENSION: u32 = 16_384;

#[derive(Debug, Clone, PartialEq)]
pub enum Samples {
    /// Gray levels as stored (0..2^bitdepth-1, 16-bit reduced to the high byte)
    /// plus the tRNS gray key in the same domain.
    Gray {
        levels: Vec<u8>,
        bit_depth: u8,
        trns: Option<u8>,
    },
    /// Gray + alpha, 8-bit (16-bit reduced to high bytes).
    GrayAlpha(Vec<u8>),
    /// RGB 8-bit plus an optional tRNS colour key.
    Rgb {
        rgb: Vec<u8>,
        trns: Option<[u8; 3]>,
    },
    Rgba(Vec<u8>),
    Palette {
        indices: Vec<u8>,
        palette: Vec<[u8; 3]>,
        trns: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedPng {
    pub width: u32,
    pub height: u32,
    pub samples: Samples,
}

impl DecodedPng {
    /// Conventional RGBA8 expansion (tRNS → alpha 0), as a browser would show it.
    pub fn to_rgba8(&self) -> Vec<u8> {
        let n = (self.width * self.height) as usize;
        let mut out = Vec::with_capacity(n * 4);
        match &self.samples {
            Samples::Gray {
                levels,
                bit_depth,
                trns,
            } => {
                let max = (1u32 << (*bit_depth).min(8)) - 1;
                for &l in levels {
                    let v = (255 * l as u32 / max) as u8;
                    let a = if Some(l) == *trns { 0 } else { 255 };
                    out.extend_from_slice(&[v, v, v, a]);
                }
            }
            Samples::GrayAlpha(ga) => {
                for p in ga.as_chunks::<2>().0 {
                    out.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
                }
            }
            Samples::Rgb { rgb, trns } => {
                for p in rgb.as_chunks::<3>().0 {
                    let a = if Some([p[0], p[1], p[2]]) == *trns {
                        0
                    } else {
                        255
                    };
                    out.extend_from_slice(&[p[0], p[1], p[2], a]);
                }
            }
            Samples::Rgba(px) => out.extend_from_slice(px),
            Samples::Palette {
                indices,
                palette,
                trns,
            } => {
                for &i in indices {
                    let c = palette.get(i as usize).copied().unwrap_or([0, 0, 0]);
                    let a = trns.get(i as usize).copied().unwrap_or(255);
                    out.extend_from_slice(&[c[0], c[1], c[2], a]);
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PngError(pub String);

impl std::fmt::Display for PngError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PNG: {}", self.0)
    }
}
impl std::error::Error for PngError {}

fn err<T>(msg: impl Into<String>) -> Result<T, PngError> {
    Err(PngError(msg.into()))
}

pub fn is_png(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && bytes[..8] == SIGNATURE
}

pub fn decode(bytes: &[u8]) -> Result<DecodedPng, PngError> {
    if !is_png(bytes) {
        return err("missing signature");
    }
    let mut pos = 8;
    let mut ihdr: Option<(u32, u32, u8, u8, u8)> = None;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns_raw: Option<Vec<u8>> = None;
    let mut idat: Vec<u8> = Vec::new();
    let mut seen_iend = false;
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        let ty = &bytes[pos + 4..pos + 8];
        if pos + 12 + len > bytes.len() {
            return err("truncated chunk");
        }
        let data = &bytes[pos + 8..pos + 8 + len];
        let crc = u32::from_be_bytes(bytes[pos + 8 + len..pos + 12 + len].try_into().unwrap());
        let mut h = crc32fast::Hasher::new();
        h.update(ty);
        h.update(data);
        if h.finalize() != crc {
            return err(format!("CRC mismatch in {}", String::from_utf8_lossy(ty)));
        }
        match ty {
            b"IHDR" => {
                if data.len() != 13 {
                    return err("bad IHDR");
                }
                let w = u32::from_be_bytes(data[0..4].try_into().unwrap());
                let h = u32::from_be_bytes(data[4..8].try_into().unwrap());
                if data[10] != 0 || data[11] != 0 {
                    return err("unsupported compression/filter method");
                }
                ihdr = Some((w, h, data[8], data[9], data[12]));
            }
            b"PLTE" => {
                if !len.is_multiple_of(3) || len / 3 > 256 {
                    return err("bad PLTE");
                }
                palette = data.as_chunks::<3>().0.to_vec();
            }
            b"tRNS" => trns_raw = Some(data.to_vec()),
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => {
                seen_iend = true;
                break;
            }
            _ => {
                if ty[0] & 0x20 == 0 {
                    return err(format!(
                        "unknown critical chunk {}",
                        String::from_utf8_lossy(ty)
                    ));
                }
            }
        }
        pos += 12 + len;
    }
    if !seen_iend {
        return err("missing IEND");
    }
    let (width, height, bit_depth, color_type, interlace) = match ihdr {
        Some(v) => v,
        None => return err("missing IHDR"),
    };
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return err("unsupported dimensions");
    }
    let channels: usize = match color_type {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => return err("bad colour type"),
    };
    let valid_depth = match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        _ => matches!(bit_depth, 8 | 16),
    };
    if !valid_depth || interlace > 1 {
        return err("bad bit depth or interlace method");
    }
    if color_type == 3 && palette.is_empty() {
        return err("palette image without PLTE");
    }

    let mut raw = Vec::new();
    ZlibDecoder::new(&idat[..])
        .read_to_end(&mut raw)
        .map_err(|e| PngError(format!("inflate: {e}")))?;

    let bits_pp = channels * bit_depth as usize;
    // Samples per pixel stored as u16 after unpacking (before 16→8 reduction).
    let mut samples = vec![0u16; width as usize * height as usize * channels];

    let passes: Vec<(usize, usize, usize, usize)> = if interlace == 1 {
        vec![
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ]
    } else {
        vec![(0, 0, 1, 1)]
    };
    let mut off = 0;
    for (x0, y0, dx, dy) in passes {
        let pw = (width as usize).saturating_sub(x0).div_ceil(dx);
        let ph = (height as usize).saturating_sub(y0).div_ceil(dy);
        if pw == 0 || ph == 0 {
            continue;
        }
        let stride = (pw * bits_pp).div_ceil(8);
        let bpp = bits_pp.div_ceil(8).max(1);
        let need = ph * (stride + 1);
        if raw.len() < off + need {
            return err("image data too short");
        }
        let mut prev = vec![0u8; stride];
        let mut cur = vec![0u8; stride];
        for row in 0..ph {
            let ft = raw[off];
            cur.copy_from_slice(&raw[off + 1..off + 1 + stride]);
            off += stride + 1;
            unfilter(ft, &mut cur, &prev, bpp)?;
            let y = y0 + row * dy;
            for col in 0..pw {
                let x = x0 + col * dx;
                let base = (y * width as usize + x) * channels;
                for c in 0..channels {
                    samples[base + c] = read_sample(&cur, col * channels + c, bit_depth);
                }
            }
            std::mem::swap(&mut prev, &mut cur);
        }
    }

    let hi = |v: u16| -> u8 {
        if bit_depth == 16 {
            (v >> 8) as u8
        } else {
            v as u8
        }
    };
    let trns16 = |d: &[u8], i: usize| -> u16 { u16::from_be_bytes([d[i], d[i + 1]]) };
    let samples_out = match color_type {
        0 => {
            let trns = trns_raw.as_ref().filter(|d| d.len() >= 2).map(|d| {
                let v = trns16(d, 0);
                if bit_depth == 16 {
                    (v >> 8) as u8
                } else {
                    v as u8
                }
            });
            Samples::Gray {
                levels: samples.iter().map(|&v| hi(v)).collect(),
                bit_depth: bit_depth.min(8),
                trns,
            }
        }
        2 => {
            let trns = trns_raw.as_ref().filter(|d| d.len() >= 6).map(|d| {
                let f = |i| {
                    let v = trns16(d, i);
                    if bit_depth == 16 {
                        (v >> 8) as u8
                    } else {
                        v as u8
                    }
                };
                [f(0), f(2), f(4)]
            });
            Samples::Rgb {
                rgb: samples.iter().map(|&v| hi(v)).collect(),
                trns,
            }
        }
        3 => Samples::Palette {
            indices: samples.iter().map(|&v| v as u8).collect(),
            palette,
            trns: trns_raw.unwrap_or_default(),
        },
        4 => Samples::GrayAlpha(samples.iter().map(|&v| hi(v)).collect()),
        _ => Samples::Rgba(samples.iter().map(|&v| hi(v)).collect()),
    };
    Ok(DecodedPng {
        width,
        height,
        samples: samples_out,
    })
}

fn read_sample(row: &[u8], index: usize, bit_depth: u8) -> u16 {
    match bit_depth {
        8 => row[index] as u16,
        16 => u16::from_be_bytes([row[index * 2], row[index * 2 + 1]]),
        d => {
            let d = d as usize;
            let bit = index * d;
            let byte = row[bit / 8];
            let shift = 8 - d - (bit % 8);
            ((byte >> shift) & ((1u8 << d) - 1)) as u16
        }
    }
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i16 + b as i16 - c as i16;
    let pa = (p - a as i16).abs();
    let pb = (p - b as i16).abs();
    let pc = (p - c as i16).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn unfilter(ft: u8, cur: &mut [u8], prev: &[u8], bpp: usize) -> Result<(), PngError> {
    match ft {
        0 => {}
        1 => {
            for i in bpp..cur.len() {
                cur[i] = cur[i].wrapping_add(cur[i - bpp]);
            }
        }
        2 => {
            for i in 0..cur.len() {
                cur[i] = cur[i].wrapping_add(prev[i]);
            }
        }
        3 => {
            for i in 0..cur.len() {
                let left = if i >= bpp { cur[i - bpp] as u16 } else { 0 };
                cur[i] = cur[i].wrapping_add(((left + prev[i] as u16) / 2) as u8);
            }
        }
        4 => {
            for i in 0..cur.len() {
                let a = if i >= bpp { cur[i - bpp] } else { 0 };
                let c = if i >= bpp { prev[i - bpp] } else { 0 };
                cur[i] = cur[i].wrapping_add(paeth(a, prev[i], c));
            }
        }
        _ => return err(format!("bad filter type {ft}")),
    }
    Ok(())
}

fn write_chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(ty);
    out.extend_from_slice(data);
    let mut h = crc32fast::Hasher::new();
    h.update(ty);
    h.update(data);
    out.extend_from_slice(&h.finalize().to_be_bytes());
}

/// Encode 8-bit RGB (`channels == 3`) or RGBA (`channels == 4`).
pub fn encode(width: u32, height: u32, channels: u8, pixels: &[u8]) -> Vec<u8> {
    assert!(channels == 3 || channels == 4);
    let bpp = channels as usize;
    let stride = width as usize * bpp;
    assert_eq!(pixels.len(), stride * height as usize, "pixel buffer size");
    let mut filtered = Vec::with_capacity((stride + 1) * height as usize);
    let zero = vec![0u8; stride];
    let mut candidates: [Vec<u8>; 5] = std::array::from_fn(|_| vec![0u8; stride]);
    for y in 0..height as usize {
        let cur = &pixels[y * stride..(y + 1) * stride];
        let prev = if y == 0 {
            &zero[..]
        } else {
            &pixels[(y - 1) * stride..y * stride]
        };
        for i in 0..stride {
            let a = if i >= bpp { cur[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            candidates[0][i] = cur[i];
            candidates[1][i] = cur[i].wrapping_sub(a);
            candidates[2][i] = cur[i].wrapping_sub(b);
            candidates[3][i] = cur[i].wrapping_sub(((a as u16 + b as u16) / 2) as u8);
            candidates[4][i] = cur[i].wrapping_sub(paeth(a, b, c));
        }
        // Minimum sum of absolute signed residuals (libpng's heuristic).
        let mut best = 0;
        let mut best_score = u64::MAX;
        for (ft, cand) in candidates.iter().enumerate() {
            let score: u64 = cand.iter().map(|&v| (v as i8).unsigned_abs() as u64).sum();
            if score < best_score {
                best_score = score;
                best = ft;
            }
        }
        filtered.push(best as u8);
        filtered.extend_from_slice(&candidates[best]);
    }
    let mut z = ZlibEncoder::new(Vec::new(), Compression::new(6));
    z.write_all(&filtered).expect("in-memory zlib");
    let compressed = z.finish().expect("in-memory zlib");

    let mut out = Vec::with_capacity(compressed.len() + 64);
    out.extend_from_slice(&SIGNATURE);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, if channels == 4 { 6 } else { 2 }, 0, 0, 0]);
    write_chunk(&mut out, b"IHDR", &ihdr);
    write_chunk(&mut out, b"IDAT", &compressed);
    write_chunk(&mut out, b"IEND", &[]);
    out
}

/// Test/corpus helper: encode arbitrary raw scanlines (filter byte per row
/// already included) with a given IHDR, for palette/gray/16-bit/Adam7 fixtures.
pub fn encode_raw(
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
    interlace: u8,
    scanlines: &[u8],
    extra_chunks: &[(&[u8; 4], Vec<u8>)],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&SIGNATURE);
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[bit_depth, color_type, 0, 0, interlace]);
    write_chunk(&mut out, b"IHDR", &ihdr);
    for (ty, data) in extra_chunks {
        write_chunk(&mut out, ty, data);
    }
    let mut z = ZlibEncoder::new(Vec::new(), Compression::new(6));
    z.write_all(scanlines).unwrap();
    write_chunk(&mut out, b"IDAT", &z.finish().unwrap());
    write_chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(w: u32, h: u32, ch: u8) -> Vec<u8> {
        let mut v = Vec::new();
        for y in 0..h {
            for x in 0..w {
                v.push((x * 7 + y * 3) as u8);
                v.push((x * 2 + y * 11) as u8);
                v.push((x ^ y) as u8);
                if ch == 4 {
                    v.push((255u32.wrapping_sub(x * 5)) as u8);
                }
            }
        }
        v
    }

    #[test]
    fn rgba_and_rgb_roundtrip() {
        for ch in [3u8, 4] {
            let px = gradient(37, 19, ch);
            let png = encode(37, 19, ch, &px);
            let d = decode(&png).unwrap();
            assert_eq!((d.width, d.height), (37, 19));
            let rgba = d.to_rgba8();
            for i in 0..(37 * 19) as usize {
                assert_eq!(
                    &rgba[i * 4..i * 4 + 3],
                    &px[i * ch as usize..i * ch as usize + 3]
                );
                let a = if ch == 4 { px[i * 4 + 3] } else { 255 };
                assert_eq!(rgba[i * 4 + 3], a);
            }
        }
    }

    #[test]
    fn encoding_is_deterministic() {
        let px = gradient(64, 64, 4);
        assert_eq!(encode(64, 64, 4, &px), encode(64, 64, 4, &px));
    }

    #[test]
    fn palette_with_trns_and_low_bit_depth() {
        // 4x1, 2-bit palette: indices 0,1,2,3 packed into one byte per row.
        let scan = vec![0u8, 0b00_01_10_11];
        let plte = vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 9, 9, 9];
        let png = encode_raw(
            4,
            1,
            2,
            3,
            0,
            &scan,
            &[(b"PLTE", plte), (b"tRNS", vec![0, 128])],
        );
        let d = decode(&png).unwrap();
        assert_eq!(
            d.to_rgba8(),
            vec![255, 0, 0, 0, 0, 255, 0, 128, 0, 0, 255, 255, 9, 9, 9, 255]
        );
    }

    #[test]
    fn gray16_and_gray_alpha() {
        let scan = vec![0u8, 0x12, 0x34, 0xff, 0xff];
        let d = decode(&encode_raw(2, 1, 16, 0, 0, &scan, &[])).unwrap();
        assert_eq!(
            d.to_rgba8(),
            vec![0x12, 0x12, 0x12, 255, 255, 255, 255, 255]
        );
        let ga = vec![0u8, 10, 20, 30, 40];
        let d = decode(&encode_raw(2, 1, 8, 4, 0, &ga, &[])).unwrap();
        assert_eq!(d.to_rgba8(), vec![10, 10, 10, 20, 30, 30, 30, 40]);
    }

    #[test]
    fn adam7_interlaced_matches_progressive() {
        let (w, h) = (11u32, 9u32);
        let px = gradient(w, h, 4);
        let passes = [
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ];
        let mut scan = Vec::new();
        for (x0, y0, dx, dy) in passes {
            let mut y = y0;
            let mut rows = Vec::new();
            while y < h as usize {
                let mut row = vec![];
                let mut x = x0;
                while x < w as usize {
                    row.extend_from_slice(
                        &px[(y * w as usize + x) * 4..(y * w as usize + x) * 4 + 4],
                    );
                    x += dx;
                }
                if !row.is_empty() {
                    rows.push(row);
                }
                y += dy;
            }
            for r in rows {
                scan.push(0);
                scan.extend_from_slice(&r);
            }
        }
        let d = decode(&encode_raw(w, h, 8, 6, 1, &scan, &[])).unwrap();
        assert_eq!(d.to_rgba8(), px);
    }

    #[test]
    fn rejects_corruption() {
        let mut png = encode(4, 4, 3, &[1u8; 48]);
        assert!(decode(&png[..20]).is_err());
        let n = png.len();
        png[n - 20] ^= 0xff; // flip a byte inside IDAT → CRC mismatch
        assert!(decode(&png).is_err());
        assert!(decode(b"GIF89a....").is_err());
    }
}
