//! Turning an HDR desktop image into a normal (SDR) picture.
//!
//! With HDR on, Windows composes the desktop in "scRGB": linear light where 1.0 is
//! 80 nits and bright highlights go well past 1.0. The old way of grabbing the screen
//! (GDI) gets this wrong, so snips came out blown-out white. Instead Marq reads the
//! HDR image itself and maps it the way it looks:
//!
//! - Ordinary (SDR) content is scaled by the "SDR content brightness" slider in
//!   Windows' HDR settings, so a white window comes out exactly white.
//! - Anything brighter (an HDR game, video or photo) is rolled off smoothly into the
//!   top of the range instead of clipping to a flat white blob.
//!
//! Pure functions (no Windows calls) so they can be tested anywhere.

/// Above this (as a share of SDR white) highlights start to be compressed, but only
/// when the picture has any. A screen of ordinary windows passes through untouched.
const KNEE: f32 = 0.85;

/// IEEE half float to f32.
pub fn half_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = ((h >> 10) & 0x1F) as i32;
    let man = (h & 0x3FF) as f32;
    match exp {
        0 => sign * man * (1.0 / 16_777_216.0), // subnormal: man * 2^-24
        31 => {
            if man == 0.0 {
                sign * f32::INFINITY
            } else {
                f32::NAN
            }
        }
        _ => sign * (1.0 + man / 1024.0) * (2.0f32).powi(exp - 15),
    }
}

fn srgb_encode(l: f32) -> f32 {
    if l <= 0.003_130_8 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    }
}

/// Brightness after tone mapping, given linear brightness `s` where 1.0 is SDR white,
/// and the brightest value in the picture `peak` (same units).
pub fn tone(s: f32, peak: f32) -> f32 {
    if s.is_nan() || s <= 0.0 {
        return 0.0;
    }
    if peak <= 1.0 || s <= KNEE {
        return s.min(1.0);
    }
    // Extended Reinhard on the part above the knee: smooth at the knee (slope 1),
    // and the picture's brightest value lands exactly on white.
    let t = (s - KNEE) / (1.0 - KNEE);
    let tmax = ((peak - KNEE) / (1.0 - KNEE)).max(1e-3);
    let y = t * (1.0 + t / (tmax * tmax)) / (1.0 + t);
    (KNEE + (1.0 - KNEE) * y).min(1.0)
}

/// The brightest red, green or blue value among these half-float RGBA pixels, as a
/// half's bits (positive halves sort the same as their bit patterns).
pub fn peak_bits(rgba: &[u16]) -> u16 {
    let mut peak = 0u16;
    for px in rgba.chunks_exact(4) {
        for &c in &px[..3] {
            if c < 0x7C00 && c > peak {
                // positive and finite
                peak = c;
            }
        }
    }
    peak
}

/// A lookup table from every half-float bit pattern straight to an 8-bit sRGB value,
/// so converting a 4K screen is three table lookups per pixel.
/// `sdr_white_nits`: Windows' SDR content brightness (80 nits = 1.0 in scRGB).
pub fn build_lut(sdr_white_nits: f32, peak_bits: u16) -> Vec<u8> {
    let scale = 80.0 / sdr_white_nits.max(80.0);
    let peak = half_to_f32(peak_bits) * scale;
    (0..=u16::MAX)
        .map(|h| {
            let x = half_to_f32(h) * scale;
            (srgb_encode(tone(x, peak)) * 255.0 + 0.5).clamp(0.0, 255.0) as u8
        })
        .collect()
}

/// Convert one row of half-float RGBA to BGRA pixels (opaque).
#[inline]
pub fn convert_row(src: &[u16], dst: &mut [u32], lut: &[u8]) {
    for (px, out) in src.chunks_exact(4).zip(dst.iter_mut()) {
        let r = lut[px[0] as usize] as u32;
        let g = lut[px[1] as usize] as u32;
        let b = lut[px[2] as usize] as u32;
        *out = 0xFF00_0000 | (r << 16) | (g << 8) | b;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f32_to_half(f: f32) -> u16 {
        // Good enough for the test values (normal range, rounding to nearest).
        let bits = f.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xFF) as i32 - 127 + 15;
        if f == 0.0 {
            return sign;
        }
        assert!((1..31).contains(&exp), "out of range for this helper: {f}");
        let man = ((bits & 0x7F_FFFF) + 0x1000) >> 13;
        sign | ((exp as u16) << 10) + man as u16
    }

    #[test]
    fn halves_decode() {
        assert_eq!(half_to_f32(0x3C00), 1.0);
        assert_eq!(half_to_f32(0xC000), -2.0);
        assert_eq!(half_to_f32(0x0000), 0.0);
        assert!((half_to_f32(0x7BFF) - 65504.0).abs() < 1e-3);
        assert!(half_to_f32(0x7E00).is_nan());
        assert!((half_to_f32(0x0001) - 5.960_464_5e-8).abs() < 1e-12);
        for v in [0.1f32, 0.5, 1.0, 2.5, 12.5, 100.0] {
            assert!((half_to_f32(f32_to_half(v)) - v).abs() / v < 1e-3);
        }
    }

    /// With no HDR content, SDR white (at whatever brightness slider) comes out 255
    /// and mid grey stays mid grey: an ordinary desktop looks exactly as it does.
    #[test]
    fn plain_desktop_is_unchanged() {
        for white in [80.0f32, 200.0, 300.0, 480.0] {
            let w = white / 80.0; // SDR white in scRGB
            let px: Vec<u16> = [w, w, w, 0.0, w * 0.2158, w * 0.2158, w * 0.2158, 0.0].iter().map(|&v| f32_to_half(v)).collect();
            let lut = build_lut(white, peak_bits(&px));
            let mut out = [0u32; 2];
            convert_row(&px, &mut out, &lut);
            assert_eq!(out[0], 0xFFFF_FFFF, "white at {white} nits");
            // 0.2158 linear = sRGB 128
            let g = out[1] & 0xFF;
            assert!((127..=129).contains(&g), "grey at {white} nits: {g}");
        }
    }

    /// Highlights brighter than SDR white roll off instead of clipping: brighter in
    /// stays brighter out, and the brightest lands on white.
    #[test]
    fn highlights_roll_off() {
        let white = 200.0;
        let w = white / 80.0;
        let vals = [0.5 * w, 0.9 * w, 1.0 * w, 2.0 * w, 4.0 * w, 8.0 * w];
        let px: Vec<u16> = vals.iter().flat_map(|&v| [f32_to_half(v); 3].into_iter().chain([0])).collect();
        let lut = build_lut(white, peak_bits(&px));
        let mut out = vec![0u32; vals.len()];
        convert_row(&px, &mut out, &lut);
        let levels: Vec<u32> = out.iter().map(|p| p & 0xFF).collect();
        for pair in levels.windows(2) {
            assert!(pair[1] > pair[0], "not increasing: {levels:?}");
        }
        assert_eq!(*levels.last().unwrap(), 255);
        // The darker half of SDR is untouched by the roll-off.
        let unscaled = (srgb_encode(0.5) * 255.0 + 0.5) as u32;
        assert_eq!(levels[0], unscaled);
    }

    #[test]
    fn tone_is_continuous_and_monotonic() {
        for peak in [1.5f32, 3.0, 10.0, 100.0] {
            let mut last = 0.0;
            let step = peak / 4000.0;
            for i in 0..=4000 {
                let s = i as f32 * step;
                let y = tone(s, peak);
                assert!(y >= last - 1e-6, "dips at {s} (peak {peak})");
                // Never steeper than 1:1 (no jumps), however bright the peak.
                assert!(y - last <= step * 1.001 + 1e-6, "jumps at {s} (peak {peak})");
                last = y;
            }
            assert!((tone(peak, peak) - 1.0).abs() < 1e-4);
        }
    }

    #[test]
    fn negatives_and_nan_are_black() {
        let lut = build_lut(200.0, 0x4000);
        assert_eq!(lut[0xBC00], 0); // -1.0
        assert_eq!(lut[0x7E00], 0); // NaN
    }
}
