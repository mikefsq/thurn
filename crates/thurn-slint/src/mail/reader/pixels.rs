//! Filter rendered RGB tiles once, off the UI thread, rather than resampling on every scroll frame.
//! Slint's software renderer uses point sampling for RGB images. Cache physical-sized images so
//! antialiased glyph edges survive fractional display scaling, with no larger pixel allocation.
use thurn_blitz::Area;

pub(super) struct Geometry {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pixels: (u32, u32),
    origin: (f64, f64),
}

pub(super) fn geometry(area: Area, scale: f32) -> Geometry {
    let s = f64::from(scale);
    let edge = |origin: u32, size: u32| {
        let start = (f64::from(origin) * s).round();
        let end = ((f64::from(origin) + f64::from(size)) * s).round();
        (start, (end - start) as u32)
    };
    let (x, w) = edge(area.x, area.width);
    let (y, h) = edge(area.y, area.height);
    Geometry { x: (x / s) as f32, y: (y / s) as f32,
        width: (f64::from(w) / s) as f32, height: (f64::from(h) / s) as f32,
        pixels: (w, h), origin: (x, y) }
}

pub(super) type Pixels = slint::SharedPixelBuffer<slint::Rgb8Pixel>;

pub(super) fn prepare(pixels: Vec<u8>, area: Area, scale: f32) -> anyhow::Result<Pixels> {
    prepare_using(pixels, area, scale, true)
}

fn prepare_using(pixels: Vec<u8>, area: Area, scale: f32, #[allow(unused_variables)] accelerated: bool) -> anyhow::Result<Pixels> {
    let (w, h) = area.dimensions()?;
    anyhow::ensure!(scale.is_finite() && scale >= 1. && scale <= area.scale as f32);
    anyhow::ensure!(pixels.len() == w as usize * h as usize * 3);
    if scale == area.scale as f32 {
        return Ok(Pixels::clone_from_slice(&pixels, w, h));
    }
    let g = geometry(area, scale);
    let (dw, dh) = g.pixels;
    anyhow::ensure!(dw > 0 && dh > 0 && dw <= w && dh <= h);
    // This is the final cache buffer: fill it on the background job and move
    // ownership to the UI. Publishing must not copy every pixel a second time.
    let mut out = Pixels::new(dw, dh);
    // Pixel-center mapping with a global phase: adjacent tiles meet on the same physical edge.
    // 32 fractional bits avoid cumulative coordinate drift across a wide tile. Eight-bit blend
    // weights match the precision of the RGB input, without an intermediate full-size image.
    const ONE: f64 = (1u64 << 32) as f64;
    let ratio = f64::from(area.scale) / f64::from(scale);
    let first = |edge: f64, origin: u32| {
        (((edge - f64::from(origin) * f64::from(scale) + 0.5) * ratio - 0.5) * ONE).round() as i64
    };
    let (first_x, first_y) = (first(g.origin.0, area.x), first(g.origin.1, area.y));
    let step = (ratio * ONE).round() as i64;
    let axis = |at: i64, size: u32| {
        let at = at.clamp(0, i64::from(size - 1) << 32);
        let low = (at >> 32) as usize;
        (low, (low + 1).min(size as usize - 1), ((at >> 24) & 255) as u32)
    };
    // Every row uses the same horizontal mapping. Compute it once rather
    // than repeating fixed-point clamping and edge handling for every pixel.
    let columns: Vec<_> = (0..dw).map(|x| axis(first_x + step * i64::from(x), w)).collect();
    let stride = w as usize * 3;
    #[cfg(target_arch = "x86_64")]
    let blocks = vector::blocks(&columns, w, accelerated);
    #[cfg(target_arch = "x86_64")]
    let skip = blocks.len() * 8;
    #[cfg(not(target_arch = "x86_64"))]
    let skip = 0;
    for (y, row) in out.make_mut_bytes().chunks_exact_mut(dw as usize * 3).enumerate() {
        let (y0, y1, wy) = axis(first_y + step * y as i64, h);
        let top = pixels[y0 * stride..(y0 + 1) * stride].as_chunks::<3>().0;
        let bottom = pixels[y1 * stride..(y1 + 1) * stride].as_chunks::<3>().0;
        #[cfg(target_arch = "x86_64")]
        if !blocks.is_empty() {
            // SAFETY: blocks() checks AVX2 and bounds every four-byte gather
            // inside its RGB row. Each output block contains exactly 24 bytes.
            unsafe { vector::filter_row(row, top, bottom, &blocks, wy); }
        }
        for (pixel, &(x0, x1, wx)) in row[skip * 3..].as_chunks_mut::<3>().0.iter_mut().zip(&columns[skip..]) {
            let (tl, tr, bl, br) = (top[x0], top[x1], bottom[x0], bottom[x1]);
            for c in 0..3 {
                let top = u32::from(tl[c]) * (256 - wx) + u32::from(tr[c]) * wx;
                let bottom = u32::from(bl[c]) * (256 - wx) + u32::from(br[c]) * wx;
                pixel[c] = ((top * (256 - wy) + bottom * wy + 32768) >> 16) as u8;
            }
        }
    }
    Ok(out)
}

// Eight independent RGB pixels at a time; no extra image-sized buffer or
// retained cache. The last group uses the scalar path so a 32-bit gather can
// never read beyond the final three-byte RGB pixel. Other CPUs stay scalar.
#[cfg(target_arch = "x86_64")]
mod vector {
    pub(super) type Block = ([i32; 8], [i32; 8], [i32; 8]);

    pub(super) fn blocks(columns: &[(usize, usize, u32)], width: u32, enabled: bool) -> Vec<Block> {
        if !enabled || !std::is_x86_feature_detected!("avx2") {
            return Vec::new();
        }
        columns
            .as_chunks::<8>().0.iter()
            .take_while(|c| c.iter().all(|&(_, x1, _)| x1 + 1 < width as usize))
            .map(|c| {
                (
                    std::array::from_fn(|i| (c[i].0 * 3) as i32),
                    std::array::from_fn(|i| (c[i].1 * 3) as i32),
                    std::array::from_fn(|i| c[i].2 as i32),
                )
            })
            .collect()
    }

    // All rows come from the validated source dimensions (at most 8192 pixels).
    // blocks() produces nonnegative byte offsets <= (width - 2) * 3. Gathers
    // read four bytes; the unused fourth byte is masked off. Output stores are
    // 16 + 8 bytes into each exact 24-byte chunk. Arithmetic stays within i32.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn filter_row(row: &mut [u8], top: &[[u8; 3]], bottom: &[[u8; 3]], blocks: &[Block], wy: u32) {
        use std::arch::x86_64::*;
        unsafe {
            let mask = _mm256_set1_epi32(255);
            let y = _mm256_set1_epi32(wy as i32);
            for (pixel, (left, right, weight)) in row.as_chunks_mut::<24>().0.iter_mut().zip(blocks) {
                let x0 = _mm256_loadu_si256(left.as_ptr().cast());
                let x1 = _mm256_loadu_si256(right.as_ptr().cast());
                let x = _mm256_loadu_si256(weight.as_ptr().cast());
                let a = _mm256_i32gather_epi32::<1>(top.as_ptr().cast(), x0);
                let b = _mm256_i32gather_epi32::<1>(top.as_ptr().cast(), x1);
                let c = _mm256_i32gather_epi32::<1>(bottom.as_ptr().cast(), x0);
                let d = _mm256_i32gather_epi32::<1>(bottom.as_ptr().cast(), x1);
                // a*256 + (b-a)*weight is the same fixed-point interpolation
                // as the scalar path. Round only after the vertical blend.
                let blend = |a, b, c, d| {
                    let a = _mm256_and_si256(a, mask);
                    let b = _mm256_and_si256(b, mask);
                    let c = _mm256_and_si256(c, mask);
                    let d = _mm256_and_si256(d, mask);
                    let t = _mm256_add_epi32(_mm256_slli_epi32::<8>(a), _mm256_mullo_epi32(_mm256_sub_epi32(b, a), x));
                    let b = _mm256_add_epi32(_mm256_slli_epi32::<8>(c), _mm256_mullo_epi32(_mm256_sub_epi32(d, c), x));
                    _mm256_srli_epi32::<16>(_mm256_add_epi32(
                        _mm256_add_epi32(_mm256_slli_epi32::<8>(t), _mm256_mullo_epi32(_mm256_sub_epi32(b, t), y)),
                        _mm256_set1_epi32(32768),
                    ))
                };
                let r = blend(a, b, c, d);
                let g = blend(
                    _mm256_srli_epi32::<8>(a),
                    _mm256_srli_epi32::<8>(b),
                    _mm256_srli_epi32::<8>(c),
                    _mm256_srli_epi32::<8>(d),
                );
                let b = blend(
                    _mm256_srli_epi32::<16>(a),
                    _mm256_srli_epi32::<16>(b),
                    _mm256_srli_epi32::<16>(c),
                    _mm256_srli_epi32::<16>(d),
                );
                let packed = _mm256_or_si256(
                    r,
                    _mm256_or_si256(_mm256_slli_epi32::<8>(g), _mm256_slli_epi32::<16>(b)),
                );
                let shuffle = _mm256_setr_epi8(
                    0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, -1, -1, -1, -1, 0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, -1,
                    -1, -1, -1,
                );
                let rgb = _mm256_shuffle_epi8(packed, shuffle);
                let low = _mm256_castsi256_si128(rgb);
                let high = _mm256_extracti128_si256::<1>(rgb);
                _mm_storeu_si128(pixel.as_mut_ptr().cast(), _mm_or_si128(low, _mm_slli_si128::<12>(high)));
                _mm_storel_epi64(pixel.as_mut_ptr().add(16).cast(), _mm_srli_si128::<4>(high));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const AREA: Area = Area { width: 7, height: 5, x: 3, y: 11, scale: 2, zoom: 1. };

    #[test]
    fn vector_filter_is_byte_identical_to_scalar_including_edges() -> anyhow::Result<()> {
        for width in [1, 2, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127] {
            for height in [1, 2, 3, 7, 13] {
                for scale in [1.01_f32, 1.25, 1.5, 1.75, 1.99, 2.25, 2.5, 3.75] {
                    for origin in [0, 3, 17] {
                        let area = Area { width, height, x: origin, y: origin * 3, scale: scale.ceil() as u32, zoom: 1. };
                        let (w, h) = area.dimensions()?;
                        let source: Vec<_> = (0..w * h * 3).map(|n| n.wrapping_mul(1664525).wrapping_add(1013904223).rotate_left(7) as u8).collect();
                        let scalar = prepare_using(source.clone(), area, scale, false)?;
                        let vector = prepare_using(source, area, scale, true)?;
                        assert_eq!(vector.as_bytes(), scalar.as_bytes(), "{width}x{height}, scale={scale}, origin={origin}");
                        assert_eq!((vector.width(), vector.height()), (scalar.width(), scalar.height()));
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn integer_scale_preserves_every_pixel() -> anyhow::Result<()> {
        for scale in 1..=4 {
            let a = Area { scale, ..AREA };
            let (w, h) = a.dimensions()?;
            let src: Vec<_> = (0..w * h * 3).map(|n| n as u8).collect();
            assert_eq!(prepare(src.clone(), a, scale as f32)?.as_bytes(), src);
        }
        Ok(())
    }

    #[test]
    fn fractional_sampling_preserves_edge_coverage() -> anyhow::Result<()> {
        let a = Area { x: 0, y: 0, width: 2, height: 2, ..AREA };
        let src: Vec<_> = (0..16).flat_map(|i| [if i % 2 == 0 { 0 } else { 255 }; 3]).collect();
        let out = prepare(src.clone(), a, 1.5)?;
        assert_eq!((out.width(), out.height()), (3, 3));
        assert!(out.as_bytes().iter().all(|v| *v > 0 && *v < 255), "point sampling loses edge coverage");
        Ok(())
    }

    #[test]
    fn fractional_tiles_match_bilinear_reference_without_growing() -> anyhow::Result<()> {
        let (w, h) = AREA.dimensions()?;
        let src: Vec<_> = (0..w * h * 3).map(|n| ((n * 73 + 19) % 256) as u8).collect();
        for scale in [1.01, 1.25, 1.5, 1.75, 1.99] {
            let out = prepare(src.clone(), AREA, scale)?;
            let g = geometry(AREA, scale);
            assert!(out.as_bytes().len() <= src.len());
            let coord = |p: u32, edge: f64, origin: u32, size: u32| {
                ((edge + f64::from(p) + 0.5) / f64::from(scale) * 2.
                    - f64::from(origin) * 2. - 0.5).clamp(0., f64::from(size - 1))
            };
            for y in 0..out.height() {
                for x in 0..out.width() {
                    let (sx, sy) = (coord(x, g.origin.0, AREA.x, w), coord(y, g.origin.1, AREA.y, h));
                    let (ix, iy) = (sx.floor() as u32, sy.floor() as u32);
                    let (fx, fy) = (sx.fract(), sy.fract());
                    for c in 0..3 {
                        let p = |x: u32, y: u32| f64::from(src[((y.min(h - 1) * w + x.min(w - 1)) * 3 + c) as usize]);
                        let expected = (p(ix, iy) * (1. - fx) + p(ix + 1, iy) * fx) * (1. - fy)
                            + (p(ix, iy + 1) * (1. - fx) + p(ix + 1, iy + 1) * fx) * fy;
                        let actual = out.as_bytes()[((y * out.width() + x) * 3 + c) as usize];
                        assert!((f64::from(actual) - expected).abs() <= 2.);
                    }
                }
            }
            let next = geometry(Area { y: AREA.y + AREA.height, ..AREA }, scale);
            assert!((g.y + g.height - next.y).abs() < 0.00001, "adjacent tiles must not leave gaps");
        }
        assert!(prepare(src.clone(), AREA, f32::NAN).is_err());
        assert!(prepare(src[..src.len() - 1].to_vec(), AREA, 1.5).is_err());
        Ok(())
    }
}
