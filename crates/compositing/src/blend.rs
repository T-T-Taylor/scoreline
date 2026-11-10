//! Compositing blend math: overlay (premultiplied) onto base (video).
//!
//! Two frame contracts meet here:
//!
//! * **base** — decoded video frames: opaque *straight*-alpha RGBA8
//!   (`scoreline_video_io` always yields real, opaque pictures).
//! * **overlay** — `scoreline-render`'s [`Frame`](scoreline_render::Frame):
//!   *premultiplied* RGBA8 (a transparent clear produces exactly that).
//!
//! Straight-alpha source-over with a premultiplied source is the classic
//! `out = src_premul + dst × (1 − src_a)` (Porter–Duff OVER) — so per byte
//! channel,
//!
//! ```text
//! out = src + (base × (255 − src_a)) / 255
//! ```
//!
//! evaluated in `u32` with `+127` rounding toward nearest. With an opaque
//! base the result is again opaque, so the output stays valid video every
//! frame. Alpha channels of exactly 0 and 255 take fast paths (no-op /
//! plain copy), which is what most of a frame is in practice.

use crate::CompositingError;

/// Alpha-over composites the premultiplied overlay onto the base frame,
/// **in place**.
///
/// Both buffers must be the same length, `width × height × 4` bytes of
/// tight RGBA8, top row first. `base` must be opaque (real video frames
/// are); its alpha emerges from the formula as 255 everywhere.
pub fn overlay_onto(base: &mut [u8], overlay: &[u8]) -> Result<(), CompositingError> {
    if base.len() != overlay.len() {
        return Err(CompositingError::LengthMismatch {
            base: base.len(),
            overlay: overlay.len(),
        });
    }

    for (base_px, src_px) in base
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(overlay.as_chunks::<4>().0.iter())
    {
        let alpha = u32::from(src_px[3]);
        if alpha == 0 {
            // Nothing added; the video stays exactly as decoded.
            continue;
        }
        if alpha == 255 {
            // The overlay fully covers this pixel (video alpha is 255, so
            // replacing all four bytes is the exact result too).
            base_px.copy_from_slice(src_px);
            continue;
        }
        let coverage = 255 - alpha;
        for channel in 0..3 {
            let src = u32::from(src_px[channel]);
            let base = u32::from(base_px[channel]);
            base_px[channel] = (src + (base * coverage + 127) / 255) as u8;
        }
        // Alpha: a + base_a × (1 − a); constant 255 for opaque base video.
        let base_alpha = u32::from(base_px[3]);
        base_px[3] = (alpha + (base_alpha * coverage + 127) / 255) as u8;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4×4 premultiplied overlay with a bitmap of behaviors, one pixel per
    /// case: transparent, opaque copy, and several partial alphas.
    const PIXELS: usize = 16;

    fn overlay_px(x: usize, y: usize) -> [u8; 4] {
        let index = y * 4 + x;
        match index {
            0 => [0, 0, 0, 0],          // fully transparent — no-op
            1 => [255, 0, 0, 255],      // opaque red — plain copy
            2 => [128, 128, 128, 128],  // 50% white premultiplied
            3 => [64, 0, 0, 128],       // 50% red premultiplied
            4 => [10, 20, 30, 1],       // a hair of coverage
            5 => [200, 200, 200, 254],  // one short of opaque
            _ => [0, 0, 0, 0],
        }
    }

    fn flat_base() -> Vec<u8> {
        // A dark, saturated-ish opaque video pixel, everywhere.
        let mut base = Vec::with_capacity(PIXELS * 4);
        for _ in 0..PIXELS {
            base.extend_from_slice(&[20, 50, 90, 255]);
        }
        base
    }

    #[test]
    fn transparent_overlay_leaves_base_untouched() {
        let mut base = flat_base();
        let overlay: Vec<u8> = (0..PIXELS).flat_map(|i| overlay_px(i % 4, i / 4)).collect();
        overlay_onto(&mut base, &overlay).expect("blend");

        // Pixel (0,0) is the transparent one.
        assert_eq!(&base[0..4], &[20, 50, 90, 255]);
        // …and so are all the leftover `match _` pixels.
        for index in [6, 7, 10, 11, 14, 15] {
            assert_eq!(&base[index * 4..index * 4 + 4], &[20, 50, 90, 255]);
        }
    }

    #[test]
    fn opaque_overlay_copies_exactly() {
        let mut base = flat_base();
        let overlay: Vec<u8> = (0..PIXELS).flat_map(|i| overlay_px(i % 4, i / 4)).collect();
        overlay_onto(&mut base, &overlay).expect("blend");

        // Pixel (1,0) is opaque red — the base must be replaced wholesale.
        assert_eq!(&base[4..8], &[255, 0, 0, 255]);
    }

    #[test]
    fn half_alpha_blends_with_rounding() {
        let mut base = flat_base();
        let overlay: Vec<u8> = (0..PIXELS).flat_map(|i| overlay_px(i % 4, i / 4)).collect();
        overlay_onto(&mut base, &overlay).expect("blend");

        // 50% white premul [128,128,128,128] over [20,50,90]:
        // r = 128 + (20×127+127)/255 = 128 + 10 = 138
        // g = 128 + (50×127+127)/255 = 128 + 25 = 153
        // b = 128 + (90×127+127)/255 = 128 + 45 = 173
        // a = 128 + (255×127+127)/255 = 128 + 127 = 255 (opaque stays opaque)
        assert_eq!(&base[2 * 4..2 * 4 + 4], &[138, 153, 173, 255]);

        // 50% red premul [64,0,0,128]:
        // r = 64 + 10 = 74; g = 0 + 25 = 25; b = 0 + 45 = 45
        assert_eq!(&base[3 * 4..3 * 4 + 4], &[74, 25, 45, 255]);
    }

    #[test]
    fn tiny_and_nearly_opaque_alphas_round_toward_nearest() {
        let mut base = flat_base();
        let overlay: Vec<u8> = (0..PIXELS).flat_map(|i| overlay_px(i % 4, i / 4)).collect();
        overlay_onto(&mut base, &overlay).expect("blend");

        // α=1: r = 10 + (20×254+127)/255 = 10 + 20 = 30
        assert_eq!(&base[4 * 4..4 * 4 + 4], &[30, 70, 120, 255]);

        // α=254 (nearly opaque white): coverage 1 rounds to +0 per channel
        // but the alpha must come out fully opaque.
        assert_eq!(&base[5 * 4..5 * 4 + 4], &[200, 200, 200, 255]);
    }

    #[test]
    fn length_mismatch_is_an_error() {
        let mut base = flat_base();
        let mut overlay = flat_base();
        overlay.pop();
        assert!(matches!(
            overlay_onto(&mut base, &overlay),
            Err(CompositingError::LengthMismatch { .. })
        ));
    }

    #[test]
    fn blending_is_idempotent_proof_against_double_premultiply() {
        // Blending an all-transparent overlay repeatedly must never change
        // the base (the classic double-premultiply bug does).
        let mut base = flat_base();
        let transparent = vec![0u8; PIXELS * 4];
        for _ in 0..3 {
            overlay_onto(&mut base, &transparent).expect("blend");
        }
        assert_eq!(base, flat_base());
    }
}
