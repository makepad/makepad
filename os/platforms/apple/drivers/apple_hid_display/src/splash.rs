//! Native-resolution MakepadOS boot galaxy, six-triangle logo and progress.
//! The kernel paints the sky once. The resident JIT continues on the same scanout.
#![forbid(unsafe_code)]

use makepad_os_core::abi::{FramebufferInfo, PixelFormat};
use makepad_os_core::boot_splash;

/// Draws the centered native-resolution MakepadOS dark boot splash at `permille` (`0..=1000`)
/// with `status` beneath the progress bar. `fb` holds `info.stride_pixels` pixels per row.
/// Returns `false`, drawing nothing, for a frame `boot_splash` would refuse.
pub fn draw_boot_splash(fb: &mut [u32], info: &FramebufferInfo, permille: u16, status: &str) -> bool {
    let format = PixelFormat::from_u32(info.format);
    let (w, h, stride) = (info.width, info.height, info.stride_pixels as usize);
    let fits = (stride as u64).checked_mul(u64::from(h)).is_some_and(|n| n <= fb.len() as u64);
    if info.present == 0
        || info.bpp != 32
        || format == PixelFormat::Unknown
        || w < 2
        || h < 2
        || stride < w as usize
        || !fits
    {
        return false;
    }
    boot_splash::draw_full(fb, info, permille, status, false);
    true
}

/// Draws the full-progress native-resolution MakepadOS startup splash with `status`.
pub fn draw_test_frame(fb: &mut [u32], info: &FramebufferInfo, status: &str) -> bool {
    draw_boot_splash(fb, info, 1000, status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use makepad_os_core::boot_splash::{
        pack_pixel, SplashLayout, COLOR_BG, COLOR_LOGO, COLOR_TRACK_BG,
    };

    fn info(w: u32, h: u32, stride: u32) -> FramebufferInfo {
        FramebufferInfo {
            present: 1,
            format: PixelFormat::Bgrx8888 as u32,
            phys_base: 0,
            size: 0,
            width: w,
            height: h,
            stride_pixels: stride,
            bpp: 32,
        }
    }

    #[test]
    fn clean_dark_boot_splash_has_no_colorbars_or_border_artifacts() {
        let (w, h, stride) = (320u32, 240u32, 336u32);
        let mut fb = vec![0u32; (stride * h) as usize];
        assert!(draw_boot_splash(&mut fb, &info(w, h, stride), 1000, "MakepadOS  1920x1080 60 Hz"));
        let px = |x: u32, y: u32| fb[(y * stride + x) as usize];
        let bg = pack_pixel(PixelFormat::Bgrx8888, COLOR_BG);

        // Corners, top band, bottom band, and edges are clean dark COLOR_BG (zero colorbars/ramps/borders).
        for (x, y) in [
            (0, 0),
            (w - 1, 0),
            (0, h - 1),
            (w - 1, h - 1),
            (w / 16, h / 20),
            (w / 2, h / 20),
            (w - w / 16, h / 20),
            (2, h - h / 24),
            (w - 3, h - h / 24),
            (0, h / 2),
            (w - 1, h / 2),
        ] {
            assert_eq!(px(x, y), bg, "pixel ({x}, {y}) must remain clean dark background");
        }
        assert_eq!(fb[(h / 2 * stride + w) as usize], 0, "row padding untouched");

        let l = SplashLayout::compute(w, h).unwrap();
        let rows = &fb[(l.logo_y * stride) as usize..((l.logo_y + l.logo_h) * stride) as usize];
        assert!(
            rows.iter().filter(|&&p| p == pack_pixel(PixelFormat::Bgrx8888, COLOR_LOGO)).count() > 100,
            "the Makepad logo is drawn"
        );
        let track = pack_pixel(PixelFormat::Bgrx8888, COLOR_TRACK_BG);
        assert_ne!(px(l.bar_x + l.bar_w * 9 / 10, l.bar_y + l.bar_h / 2), track, "the bar is full");
    }

    #[test]
    fn native_1080p_and_4k_splash_scale_cleanly_without_colorbars() {
        let l1080 = SplashLayout::compute(1920, 1080).unwrap();
        let l4k = SplashLayout::compute(3840, 2160).unwrap();
        assert_eq!(l1080.text_scale, 2);
        assert_eq!(l4k.text_scale, 4);
        assert!(l4k.logo_h >= l1080.logo_h * 2 - 2);
        assert_eq!(l4k.bar_h, l1080.bar_h * 2);

        // Render full 1920x1080 surface and confirm clean dark corners + centered logo.
        let (w, h) = (1920u32, 1080u32);
        let mut fb = vec![0u32; (w * h) as usize];
        assert!(draw_test_frame(&mut fb, &info(w, h, w), "MakepadOS  1920x1080 60 Hz"));
        let bg = pack_pixel(PixelFormat::Bgrx8888, COLOR_BG);
        let logo = pack_pixel(PixelFormat::Bgrx8888, COLOR_LOGO);
        assert_eq!(fb[0], bg);
        assert_eq!(fb[(w - 1) as usize], bg);
        assert_eq!(fb[((h - 1) * w) as usize], bg);
        assert_eq!(fb[((h - 1) * w + w - 1) as usize], bg);
        let logo_rows = &fb[(l1080.logo_y * w) as usize..((l1080.logo_y + l1080.logo_h) * w) as usize];
        assert!(logo_rows.iter().filter(|&&p| p == logo).count() > 5_000);
    }

    #[test]
    fn refuses_frames_it_cannot_hold() {
        let mut fb = vec![0u32; 100];
        assert!(!draw_boot_splash(&mut fb, &info(10, 20, 10), 1000, "short buffer"));
        assert!(!draw_boot_splash(&mut fb, &info(10, 10, 8), 1000, "stride below width"));
        let mut unknown = info(10, 10, 10);
        unknown.format = 0;
        assert!(!draw_boot_splash(&mut fb, &unknown, 1000, "unknown format"));
        assert!(fb.iter().all(|&p| p == 0));
    }
}
