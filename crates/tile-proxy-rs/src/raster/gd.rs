//! A libgd-compatible truecolor image model.
//!
//! PHP's raster ops run on GD images: pixels are packed `0xAARRGGBB` words
//! with **7-bit alpha** (0 = opaque … 127 = transparent). Reproducing that
//! quantisation is what makes our `colorKey` outputs pixel-identical:
//!
//! * PNG → GD (`gd_png.c`): `a7 = 127 - (a8 >> 1)`; palette/gray images go
//!   through `imagePaletteToTrueColor()` (the *first* fully transparent palette
//!   entry, or the gray tRNS key, becomes `(0,0,0,127)`); an RGB tRNS key only
//!   marks a "transparent colour" and the pixels stay opaque.
//! * GD → PNG with `imageSaveAlpha(true)`: always RGBA,
//!   `a8 = 255 - ((a7 << 1) + (a7 >> 6))`.

use super::png::{self, DecodedPng, Samples};

pub const ALPHA_MAX: u32 = 127;

#[inline]
pub fn pack(r: u32, g: u32, b: u32, a7: u32) -> u32 {
    (a7 << 24) | (r << 16) | (g << 8) | b
}
#[inline]
pub fn red(p: u32) -> u32 {
    (p >> 16) & 0xff
}
#[inline]
pub fn green(p: u32) -> u32 {
    (p >> 8) & 0xff
}
#[inline]
pub fn blue(p: u32) -> u32 {
    p & 0xff
}
#[inline]
pub fn alpha(p: u32) -> u32 {
    (p >> 24) & 0x7f
}

#[inline]
pub fn a8_to_a7(a8: u8) -> u32 {
    ALPHA_MAX - (a8 as u32 >> 1)
}
#[inline]
pub fn a7_to_a8(a7: u32) -> u8 {
    (255 - ((a7 << 1) + (a7 >> 6))) as u8
}

#[derive(Debug, Clone, PartialEq)]
pub struct GdImage {
    pub width: usize,
    pub height: usize,
    pub px: Vec<u32>,
}

impl GdImage {
    pub fn new_filled(width: usize, height: usize, color: u32) -> Self {
        GdImage {
            width,
            height,
            px: vec![color; width * height],
        }
    }

    #[inline]
    pub fn get(&self, x: usize, y: usize) -> u32 {
        self.px[y * self.width + x]
    }
    #[inline]
    pub fn set(&mut self, x: usize, y: usize, v: u32) {
        let w = self.width;
        self.px[y * w + x] = v;
    }

    /// `Utils::bytesToImage()` for PNG input.
    pub fn from_png(bytes: &[u8]) -> Result<Self, png::PngError> {
        Ok(Self::from_decoded(&png::decode(bytes)?))
    }

    pub fn from_decoded(d: &DecodedPng) -> Self {
        let (w, h) = (d.width as usize, d.height as usize);
        let mut px = Vec::with_capacity(w * h);
        match &d.samples {
            Samples::Rgba(s) => {
                for p in s.as_chunks::<4>().0 {
                    px.push(pack(p[0] as u32, p[1] as u32, p[2] as u32, a8_to_a7(p[3])));
                }
            }
            Samples::Rgb { rgb, .. } => {
                // gd keeps the tRNS colour as `im->transparent`; pixels stay opaque.
                for p in rgb.as_chunks::<3>().0 {
                    px.push(pack(p[0] as u32, p[1] as u32, p[2] as u32, 0));
                }
            }
            Samples::GrayAlpha(s) => {
                for p in s.as_chunks::<2>().0 {
                    let v = p[0] as u32;
                    px.push(pack(v, v, v, a8_to_a7(p[1])));
                }
            }
            Samples::Gray {
                levels,
                bit_depth,
                trns,
            } => {
                let max = (1u32 << *bit_depth) - 1;
                for &l in levels {
                    if Some(l) == *trns {
                        px.push(pack(0, 0, 0, ALPHA_MAX));
                    } else {
                        let v = if *bit_depth < 8 {
                            255 * l as u32 / max
                        } else {
                            l as u32
                        };
                        px.push(pack(v, v, v, 0));
                    }
                }
            }
            Samples::Palette {
                indices,
                palette,
                trns,
            } => {
                let transparent_index = trns.iter().position(|&t| t == 0);
                for &i in indices {
                    if Some(i as usize) == transparent_index {
                        px.push(pack(0, 0, 0, ALPHA_MAX));
                        continue;
                    }
                    let c = palette.get(i as usize).copied().unwrap_or([0, 0, 0]);
                    let a7 = trns.get(i as usize).map(|&t| a8_to_a7(t)).unwrap_or(0);
                    px.push(pack(c[0] as u32, c[1] as u32, c[2] as u32, a7));
                }
            }
        }
        GdImage {
            width: w,
            height: h,
            px,
        }
    }

    /// Straight RGBA8 with the GD→PNG alpha expansion (what `imagePng` would store).
    pub fn to_rgba8(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.px.len() * 4);
        for &p in &self.px {
            out.extend_from_slice(&[
                red(p) as u8,
                green(p) as u8,
                blue(p) as u8,
                a7_to_a8(alpha(p)),
            ]);
        }
        out
    }

    pub fn from_rgba8(width: usize, height: usize, rgba: &[u8]) -> Self {
        let px = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| pack(p[0] as u32, p[1] as u32, p[2] as u32, a8_to_a7(p[3])))
            .collect();
        GdImage { width, height, px }
    }

    /// `Utils::imageToBytes('image/png', $img)` with save-alpha: always RGBA.
    pub fn to_png(&self) -> Vec<u8> {
        png::encode(self.width as u32, self.height as u32, 4, &self.to_rgba8())
    }

    /// RGB PNG for fully-opaque source imagery (corpus generation).
    pub fn to_png_rgb(&self) -> Vec<u8> {
        let mut rgb = Vec::with_capacity(self.px.len() * 3);
        for &p in &self.px {
            rgb.extend_from_slice(&[red(p) as u8, green(p) as u8, blue(p) as u8]);
        }
        png::encode(self.width as u32, self.height as u32, 3, &rgb)
    }
}

/// `gdAlphaBlend(dst, src)` from libgd (used by `imagecopy` with blending on).
pub fn alpha_blend(dst: u32, src: u32) -> u32 {
    let src_alpha = alpha(src);
    if src_alpha == 0 {
        return src;
    }
    let dst_alpha = alpha(dst);
    if src_alpha == ALPHA_MAX {
        return dst;
    }
    if dst_alpha == ALPHA_MAX {
        return src;
    }
    let src_weight = ALPHA_MAX - src_alpha;
    let dst_weight = (ALPHA_MAX - dst_alpha) * src_alpha / ALPHA_MAX;
    let tot_weight = src_weight + dst_weight;
    let a = src_alpha * dst_alpha / ALPHA_MAX;
    let r = (red(src) * src_weight + red(dst) * dst_weight) / tot_weight;
    let g = (green(src) * src_weight + green(dst) * dst_weight) / tot_weight;
    let b = (blue(src) * src_weight + blue(dst) * dst_weight) / tot_weight;
    pack(r, g, b, a)
}

/// `imagecopy($dst, $src, 0, 0, 0, 0, w(src), h(src))` with alpha blending.
pub fn copy_blend(dst: &mut GdImage, src: &GdImage) {
    let w = src.width.min(dst.width);
    let h = src.height.min(dst.height);
    for y in 0..h {
        for x in 0..w {
            let s = src.get(x, y);
            let d = dst.get(x, y);
            dst.set(x, y, alpha_blend(d, s));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_mapping_matches_libgd() {
        assert_eq!(a7_to_a8(0), 255);
        assert_eq!(a7_to_a8(127), 0);
        assert_eq!(a7_to_a8(64), 126);
        assert_eq!(a8_to_a7(255), 0);
        assert_eq!(a8_to_a7(0), 127);
        assert_eq!(a8_to_a7(126), 64);
        for a7 in 0..=127 {
            assert_eq!(
                a8_to_a7(a7_to_a8(a7)),
                a7,
                "a7 {a7} must survive a PNG roundtrip"
            );
        }
    }

    #[test]
    fn png_roundtrip_preserves_gd_pixels() {
        let mut img = GdImage::new_filled(3, 2, pack(1, 2, 3, 0));
        img.set(1, 1, pack(200, 100, 50, 64));
        img.set(2, 0, pack(0, 0, 0, 127));
        let back = GdImage::from_png(&img.to_png()).unwrap();
        assert_eq!(back, img);
    }

    #[test]
    fn palette_first_transparent_entry_becomes_black_transparent() {
        let scan = vec![0u8, 0, 1, 2];
        let plte = vec![10, 20, 30, 40, 50, 60, 70, 80, 90];
        let png = png::encode_raw(
            3,
            1,
            8,
            3,
            0,
            &scan,
            &[(b"PLTE", plte), (b"tRNS", vec![255, 0, 128])],
        );
        let img = GdImage::from_png(&png).unwrap();
        assert_eq!(
            img.px,
            vec![
                pack(10, 20, 30, 0),
                pack(0, 0, 0, 127),
                pack(70, 80, 90, 63)
            ]
        );
    }

    #[test]
    fn rgb_trns_key_stays_opaque_like_gd() {
        let scan = vec![0u8, 1, 2, 3, 4, 5, 6];
        let png = png::encode_raw(2, 1, 8, 2, 0, &scan, &[(b"tRNS", vec![0, 1, 0, 2, 0, 3])]);
        let img = GdImage::from_png(&png).unwrap();
        assert_eq!(img.px, vec![pack(1, 2, 3, 0), pack(4, 5, 6, 0)]);
    }

    #[test]
    fn gd_alpha_blend_cases() {
        let dst = pack(0, 0, 255, 0);
        assert_eq!(alpha_blend(dst, pack(255, 0, 0, 0)), pack(255, 0, 0, 0));
        assert_eq!(alpha_blend(dst, pack(255, 0, 0, 127)), dst);
        // half-transparent red over opaque blue
        let m = alpha_blend(dst, pack(255, 0, 0, 64));
        assert_eq!(alpha(m), 0);
        assert_eq!((red(m), blue(m)), (126, 128));
    }
}
