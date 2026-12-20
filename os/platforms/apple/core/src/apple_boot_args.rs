//! Apple `boot_args`: the arm64 structure iBoot hands a custom boot object in `x0`.
//!
//! Little-endian, read with bounds checks only. Two address spaces meet here: `device_tree_va`
//! is a virtual address in iBoot's linear mapping, while the framebuffer base and
//! `top_of_kernel_data` are physical. `phys_base` / `virt_base` translate between them.
#![forbid(unsafe_code)]

use crate::apple_silicon::{FbFormat, SimpleFramebuffer};

/// Bytes covered by the fields this parser reads (`0x000..0x2E0`).
pub const BOOT_ARGS_MIN_LEN: usize = 0x2E0;
/// The command line occupies `0x06C..0x2CC`.
pub const BOOT_LINE_LENGTH: usize = 608;
const BOOT_LINE_OFFSET: usize = 0x6C;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootArgsError {
    /// Fewer than [`BOOT_ARGS_MIN_LEN`] bytes.
    Truncated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppleBootVideo {
    /// +0x028, PHYSICAL.
    pub base_addr: u64,
    /// +0x030, 1 while graphics are active.
    pub display: u64,
    /// +0x038, stride in bytes.
    pub row_bytes: u64,
    /// +0x040.
    pub width: u64,
    /// +0x048.
    pub height: u64,
    /// +0x050: `[7:0]` bits per pixel, `[23:16]` scale, `[31:24]` rotation.
    pub depth_raw: u64,
}

impl AppleBootVideo {
    pub fn bits_per_pixel(&self) -> u8 {
        self.depth_raw as u8
    }

    pub fn scale(&self) -> u8 {
        (self.depth_raw >> 16) as u8
    }

    pub fn rotation(&self) -> u8 {
        (self.depth_raw >> 24) as u8
    }

    /// 16 bpp is R5G6B5, 24 and 32 bpp X8R8G8B8 (4 bytes a pixel), 30 bpp X2R10G10B10 and
    /// 64 bpp half-float RGBA (HDR); anything else has no known layout.
    pub fn format(&self) -> Option<FbFormat> {
        match self.bits_per_pixel() {
            16 => Some(FbFormat::R5G6B5),
            24 | 32 => Some(FbFormat::X8R8G8B8),
            30 => Some(FbFormat::X2R10G10B10),
            64 => Some(FbFormat::Rgba16F),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppleBootArgs<'a> {
    pub revision: u16,
    pub version: u16,
    pub virt_base: u64,
    pub phys_base: u64,
    pub mem_size: u64,
    /// PHYSICAL.
    pub top_of_kernel_data: u64,
    pub video: AppleBootVideo,
    pub machine_type: u32,
    /// VIRTUAL, in iBoot's mapping.
    pub device_tree_va: u64,
    pub device_tree_len: u32,
    /// NUL-trimmed; a line that is not UTF-8 keeps its valid prefix.
    pub command_line: &'a str,
    pub boot_flags: u64,
    pub mem_size_actual: u64,
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    let mut w = [0; 4];
    w.copy_from_slice(&b[at..at + 4]);
    u32::from_le_bytes(w)
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut w = [0; 8];
    w.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(w)
}

impl<'a> AppleBootArgs<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, BootArgsError> {
        let b = bytes.get(..BOOT_ARGS_MIN_LEN).ok_or(BootArgsError::Truncated)?;
        let line = &b[BOOT_LINE_OFFSET..BOOT_LINE_OFFSET + BOOT_LINE_LENGTH];
        let line = &line[..line.iter().position(|&c| c == 0).unwrap_or(line.len())];
        let command_line = match core::str::from_utf8(line) {
            Ok(s) => s,
            // The prefix up to `valid_up_to` is UTF-8 by definition.
            Err(e) => core::str::from_utf8(&line[..e.valid_up_to()]).unwrap_or(""),
        };
        Ok(Self {
            revision: u16_at(b, 0x00),
            version: u16_at(b, 0x02),
            virt_base: u64_at(b, 0x08),
            phys_base: u64_at(b, 0x10),
            mem_size: u64_at(b, 0x18),
            top_of_kernel_data: u64_at(b, 0x20),
            video: AppleBootVideo {
                base_addr: u64_at(b, 0x28),
                display: u64_at(b, 0x30),
                row_bytes: u64_at(b, 0x38),
                width: u64_at(b, 0x40),
                height: u64_at(b, 0x48),
                depth_raw: u64_at(b, 0x50),
            },
            machine_type: u32_at(b, 0x58),
            device_tree_va: u64_at(b, 0x60),
            device_tree_len: u32_at(b, 0x68),
            command_line,
            boot_flags: u64_at(b, 0x2D0),
            mem_size_actual: u64_at(b, 0x2D8),
        })
    }

    /// The firmware allocation starting at boot_args can extend past its ADT
    /// entry. Use the same exclusive end as the chainloader's DRAM arena.
    pub fn boot_data_region(&self, base: u64) -> Option<makepad_os_core::dtb::DtbMemRegion> {
        let size = self.top_of_kernel_data.checked_sub(base)?;
        if size < BOOT_ARGS_MIN_LEN as u64 || base < self.phys_base
            || self.top_of_kernel_data > self.phys_base.checked_add(self.mem_size)? {
            return None;
        }
        Some(makepad_os_core::dtb::DtbMemRegion { base, size })
    }

    /// Actual RAM size, or usable RAM rounded up to cover top-of-DRAM carveouts such as the
    /// framebuffer. The 1 TiB cap rejects large offsets from VAs just below `virt_base`.
    pub fn linear_span(&self) -> u64 {
        const MAX_LINEAR_SPAN: u64 = 1 << 40; // 1 TiB: covers DRAM banks, stays below XNU's ~2 TiB gap to 2^64
        let raw = if self.mem_size_actual >= self.mem_size && self.mem_size_actual != 0 {
            self.mem_size_actual
        } else if self.mem_size != 0 {
            self.mem_size.checked_next_power_of_two().unwrap_or(MAX_LINEAR_SPAN)
        } else {
            return 0;
        };
        raw.min(MAX_LINEAR_SPAN)
    }

    /// Physical address of the ADT: `device_tree_va.wrapping_sub(virt_base) + phys_base`, checked
    /// over `[off, off + device_tree_len)` within [`Self::linear_span`].
    pub fn device_tree_pa(&self) -> Option<u64> {
        if self.device_tree_va == 0 || self.device_tree_len == 0 {
            return None;
        }
        let off = self.device_tree_va.wrapping_sub(self.virt_base);
        let end = off.checked_add(u64::from(self.device_tree_len))?;
        if end > self.linear_span() {
            return None;
        }
        self.phys_base.checked_add(end)?;
        self.phys_base.checked_add(off)
    }

    pub fn pa_to_va(&self, pa: u64) -> Option<u64> {
        let off = pa.checked_sub(self.phys_base)?;
        (off < self.linear_span()).then(|| self.virt_base.wrapping_add(off))
    }

    pub fn va_to_pa(&self, va: u64) -> Option<u64> {
        let off = va.wrapping_sub(self.virt_base);
        (off < self.linear_span()).then(|| self.phys_base.checked_add(off)).flatten()
    }

    /// Returns the active boot framebuffer. Its base and stride must be pixel-aligned and
    /// each row must fit within the stride.
    pub fn simple_framebuffer(&self) -> Option<SimpleFramebuffer> {
        self.framebuffer_as(self.video.format()?)
    }

    /// [`Self::simple_framebuffer`], else, for a depth with no known layout, the same span drawn
    /// as X8R8G8B8 when it has 4-byte pixels room (`true`: a guess), so an unexpected
    /// `depth_raw` still lights the screen.
    pub fn simple_framebuffer_lenient(&self) -> Option<(SimpleFramebuffer, bool)> {
        match self.simple_framebuffer() {
            Some(fb) => Some((fb, false)),
            None if self.video.format().is_none() => self.framebuffer_as(FbFormat::X8R8G8B8).map(|fb| (fb, true)),
            None => None,
        }
    }

    fn framebuffer_as(&self, format: FbFormat) -> Option<SimpleFramebuffer> {
        let v = &self.video;
        let bpp = format.bytes_per_pixel();
        let width = u32::try_from(v.width).ok()?;
        let height = u32::try_from(v.height).ok()?;
        let stride = u32::try_from(v.row_bytes).ok()?;
        if v.display == 0
            || v.base_addr == 0
            || v.base_addr % u64::from(bpp) != 0
            || width == 0
            || height == 0
            || stride % bpp != 0
            || width.checked_mul(bpp)? > stride
        {
            return None;
        }
        let size = v.row_bytes.checked_mul(v.height)?;
        v.base_addr.checked_add(size)?;
        Some(SimpleFramebuffer { phys_base: v.base_addr, size, width, height, stride, format })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(b: &mut [u8], at: usize, v: &[u8]) {
        b[at..at + v.len()].copy_from_slice(v);
    }

    fn m4() -> [u8; BOOT_ARGS_MIN_LEN] {
        let mut b = [0u8; BOOT_ARGS_MIN_LEN];
        put(&mut b, 0x00, &2u16.to_le_bytes());
        put(&mut b, 0x02, &2u16.to_le_bytes());
        put(&mut b, 0x08, &0xfffffe00_07004000u64.to_le_bytes());
        put(&mut b, 0x10, &0x10_0000_0000u64.to_le_bytes());
        put(&mut b, 0x18, &0x3_c000_0000u64.to_le_bytes());
        put(&mut b, 0x20, &0x10_0280_0000u64.to_le_bytes());
        put(&mut b, 0x28, &0x10_fc00_0000u64.to_le_bytes());
        put(&mut b, 0x30, &1u64.to_le_bytes());
        put(&mut b, 0x38, &(3840u64 * 4).to_le_bytes());
        put(&mut b, 0x40, &3840u64.to_le_bytes());
        put(&mut b, 0x48, &2160u64.to_le_bytes());
        put(&mut b, 0x50, &(30u64 | 2 << 16).to_le_bytes());
        put(&mut b, 0x58, &7u32.to_le_bytes());
        put(&mut b, 0x60, &(0xfffffe00_07004000u64 + 0x0123_4000).to_le_bytes());
        put(&mut b, 0x68, &0x4_8000u32.to_le_bytes());
        put(&mut b, 0x6C, b"debug=0x14e serial=3\0junk after nul");
        put(&mut b, 0x2CC, &[0xEE; 4]); // padding before boot_flags is not part of the line
        put(&mut b, 0x2D0, &0x5u64.to_le_bytes());
        put(&mut b, 0x2D8, &0x4_0000_0000u64.to_le_bytes());
        b
    }

    #[test]
    fn parses_m4_x2r10g10b10_and_translates_adt_va_to_pa() {
        let raw = m4();
        let a = AppleBootArgs::parse(&raw).unwrap();
        assert_eq!((a.revision, a.version), (2, 2), "revision/version at 0x00/0x02");
        assert_eq!(a.virt_base, 0xfffffe00_07004000, "virt_base at 0x08");
        assert_eq!(a.phys_base, 0x10_0000_0000, "phys_base at 0x10");
        assert_eq!(a.mem_size, 0x3_c000_0000, "mem_size at 0x18");
        assert_eq!(a.top_of_kernel_data, 0x10_0280_0000, "top_of_kernel_data at 0x20");
        assert_eq!(a.video.base_addr, 0x10_fc00_0000, "video base at 0x28");
        assert_eq!((a.video.display, a.video.row_bytes), (1, 15360), "display/stride at 0x30/0x38");
        assert_eq!((a.video.width, a.video.height), (3840, 2160), "width/height at 0x40/0x48");
        assert_eq!((a.video.bits_per_pixel(), a.video.scale(), a.video.rotation()), (30, 2, 0));
        assert_eq!(a.machine_type, 7, "machine_type at 0x58");
        assert_eq!(a.device_tree_len, 0x4_8000, "device_tree_len at 0x68");
        assert_eq!(a.command_line, "debug=0x14e serial=3", "NUL-trimmed command line");
        assert_eq!(a.boot_flags, 5, "boot_flags at 0x2D0");
        assert_eq!(a.mem_size_actual, 0x4_0000_0000, "mem_size_actual at 0x2D8");

        assert_eq!(a.device_tree_pa(), Some(0x10_0000_0000 + 0x0123_4000), "ADT VA -> PA");
        assert_eq!(a.pa_to_va(a.device_tree_pa().unwrap()), Some(a.device_tree_va), "PA -> VA round trip");
        assert_eq!(a.va_to_pa(a.virt_base - 1), None, "VA below virt_base");
        assert_eq!(a.pa_to_va(a.phys_base - 1), None, "PA below phys_base");

        let fb = a.simple_framebuffer().unwrap();
        assert_eq!(fb.format, FbFormat::X2R10G10B10);
        assert_eq!((fb.phys_base, fb.width, fb.height, fb.stride), (0x10_fc00_0000, 3840, 2160, 15360));
        assert_eq!(fb.size, 15360 * 2160);

        let mut x8 = raw;
        put(&mut x8, 0x50, &32u64.to_le_bytes());
        assert_eq!(AppleBootArgs::parse(&x8).unwrap().simple_framebuffer().unwrap().format, FbFormat::X8R8G8B8);
        let mut bad_utf8 = raw;
        put(&mut bad_utf8, 0x6C, b"ok\xff\xfe\0");
        assert_eq!(AppleBootArgs::parse(&bad_utf8).unwrap().command_line, "ok", "valid UTF-8 prefix kept");
    }

    fn wrapped_m4() -> [u8; BOOT_ARGS_MIN_LEN] {
        let mut b = m4();
        put(&mut b, 0x08, &0xffff_ffff_ff35_4000u64.to_le_bytes());
        put(&mut b, 0x10, &0x100_0135_4000u64.to_le_bytes());
        put(&mut b, 0x18, &0x3_df63_8000u64.to_le_bytes());
        put(&mut b, 0x28, &0x103_e530_4000u64.to_le_bytes());
        put(&mut b, 0x60, &0x19a_4000u64.to_le_bytes());
        put(&mut b, 0x68, &0x7_0000u32.to_le_bytes());
        put(&mut b, 0x2D8, &0u64.to_le_bytes());
        b
    }

    #[test]
    fn translates_wrapped_virt_base_m4_live_v12() {
        let raw = wrapped_m4();
        let a = AppleBootArgs::parse(&raw).unwrap();
        assert_eq!(a.linear_span(), 0x4_0000_0000);
        assert_eq!(a.device_tree_pa(), Some(0x100_039a_4000));
        assert_eq!(a.pa_to_va(0x100_039a_4000), Some(0x19a_4000));
        assert_eq!(a.pa_to_va(a.video.base_addr), Some(0x3_e330_4000));
        assert_eq!(a.va_to_pa(0x3_e330_4000), Some(0x103_e530_4000));
        assert_eq!(a.pa_to_va(0x100_0200_0000), Some(0));
        assert_eq!(a.va_to_pa(0), Some(0x100_0200_0000));
        assert_eq!(a.va_to_pa(a.virt_base.wrapping_sub(1)), None);
        assert_eq!(a.pa_to_va(a.phys_base - 1), None);
        assert_eq!(a.pa_to_va(0x3_882b_0000), None, "MMIO outside DRAM");
        assert_eq!(a.pa_to_va(a.phys_base + 0x4_0000_0000), None);
        assert_eq!(a.va_to_pa(a.virt_base.wrapping_add(0x4_0000_0000)), None);
    }

    #[test]
    fn rejects_null_zero_len_or_out_of_span_adt_and_zero_ram() {
        let raw = wrapped_m4();
        let mut a = AppleBootArgs::parse(&raw).unwrap();
        a.device_tree_va = 0;
        assert_eq!(a.device_tree_pa(), None, "null ADT");
        let off = a.linear_span() - 0x1000;
        a.device_tree_va = a.virt_base.wrapping_add(off);
        a.device_tree_len = 0;
        assert_eq!(a.device_tree_pa(), None, "empty ADT");
        a.device_tree_len = 0x2000;
        assert_eq!(a.device_tree_pa(), None, "ADT crosses the span end");
        a.device_tree_len = 0x1000;
        assert_eq!(a.device_tree_pa(), Some(a.phys_base + off), "ADT ends exactly at the span end");

        a.phys_base = u64::MAX - off;
        assert_eq!(a.device_tree_pa(), None, "physical ADT start fits but its end overflows");

        let mut empty = AppleBootArgs::parse(&raw).unwrap();
        empty.mem_size = 0;
        assert_eq!(empty.linear_span(), 0);
        assert_eq!(empty.va_to_pa(empty.virt_base), None);
        assert_eq!(empty.pa_to_va(empty.phys_base), None);
        assert_eq!(empty.device_tree_pa(), None);

        let raw = m4();
        let mut a = AppleBootArgs::parse(&raw).unwrap();
        assert_eq!(a.va_to_pa(0x1000), None);
        assert_eq!(a.pa_to_va(u64::MAX), None);
        a.mem_size = u64::MAX;
        for actual in [0, u64::MAX] {
            a.mem_size_actual = actual;
            assert_eq!(a.va_to_pa(0x1000), None, "low VA with mem_size_actual={actual}");
            assert_eq!(a.pa_to_va(u64::MAX), None, "high PA with mem_size_actual={actual}");
        }
    }

    #[test]
    fn rejects_nonzero_framebuffer_when_display_flag_is_zero() {
        let mut raw = m4();
        put(&mut raw, 0x28, &0x8_0000_0000u64.to_le_bytes());
        put(&mut raw, 0x30, &0u64.to_le_bytes());
        put(&mut raw, 0x38, &7680u64.to_le_bytes());
        put(&mut raw, 0x40, &1920u64.to_le_bytes());
        put(&mut raw, 0x48, &1080u64.to_le_bytes());
        put(&mut raw, 0x50, &32u64.to_le_bytes());
        let mut args = AppleBootArgs::parse(&raw).unwrap();
        assert!(args.simple_framebuffer().is_none());
        assert!(args.simple_framebuffer_lenient().is_none());
        args.video.depth_raw = 0;
        assert!(args.simple_framebuffer_lenient().is_none(), "guessed format needs an active display");
        put(&mut raw, 0x30, &1u64.to_le_bytes());
        assert!(AppleBootArgs::parse(&raw).unwrap().simple_framebuffer().is_some());
    }

    #[test]
    fn handles_headless_t6050_zero_fb_and_rejects_corrupt_stride() {
        let mut headless = m4();
        put(&mut headless, 0x28, &0u64.to_le_bytes());
        put(&mut headless, 0x30, &0u64.to_le_bytes());
        let a = AppleBootArgs::parse(&headless).unwrap();
        assert_eq!(a.simple_framebuffer(), None, "headless boot_args parse but have no framebuffer");
        assert!(a.device_tree_pa().is_some(), "headless boot still finds its ADT");

        for (at, value, why) in [
            (0x38, 3840 * 4 + 2, "stride not a multiple of 4"),
            (0x38, 3840 * 4 - 4, "width * 4 exceeds stride"),
            (0x28, 0x10_fc00_0002, "base not 4-byte aligned"),
            (0x50, 15, "unsupported depth"),
            (0x48, 0, "zero height"),
            (0x48, u64::MAX, "stride * height overflows"),
        ] {
            let mut bad = m4();
            put(&mut bad, at, &value.to_le_bytes());
            assert_eq!(AppleBootArgs::parse(&bad).unwrap().simple_framebuffer(), None, "{why}");
        }

        let raw = m4();
        assert_eq!(AppleBootArgs::parse(&raw[..BOOT_ARGS_MIN_LEN - 1]), Err(BootArgsError::Truncated));
        assert_eq!(AppleBootArgs::parse(&[]), Err(BootArgsError::Truncated));
        let mut no_adt = m4();
        put(&mut no_adt, 0x60, &0u64.to_le_bytes());
        assert_eq!(AppleBootArgs::parse(&no_adt).unwrap().device_tree_pa(), None, "missing ADT");
    }

    #[test]
    fn boot_args_supports_16_24_30_32_64_bpp_and_lenient_fallback() {
        let fb = |depth: u64, stride: u64| {
            let mut b = m4();
            put(&mut b, 0x50, &(depth | 2 << 16).to_le_bytes());
            put(&mut b, 0x38, &stride.to_le_bytes());
            let a = AppleBootArgs::parse(&b).unwrap();
            (a.simple_framebuffer(), a.simple_framebuffer_lenient())
        };
        for (depth, stride, format, bpp) in [
            (16, 3840 * 2, FbFormat::R5G6B5, 2),
            (24, 3840 * 4, FbFormat::X8R8G8B8, 4),
            (30, 3840 * 4, FbFormat::X2R10G10B10, 4),
            (32, 3840 * 4, FbFormat::X8R8G8B8, 4),
            (64, 3840 * 8, FbFormat::Rgba16F, 8),
        ] {
            let (strict, lenient) = fb(depth, stride);
            let f = strict.unwrap_or_else(|| panic!("{depth} bpp"));
            assert_eq!((f.format, f.format.bytes_per_pixel(), f.stride, f.size), (format, bpp, stride as u32, stride * 2160), "{depth} bpp");
            assert_eq!(lenient, Some((f, false)), "{depth} bpp is not a guess");
        }
        assert_eq!(fb(64, 3840 * 4).0, None, "64 bpp needs 8 bytes a pixel of stride");
        assert_eq!(fb(64, 3840 * 4).1, None, "a known depth is never re-guessed");
        assert_eq!(fb(16, 3840 * 2 + 2).0.map(|f| f.stride), Some(3840 * 2 + 2), "16 bpp rows need only 2-byte alignment");

        let (strict, lenient) = fb(0x48, 3840 * 4);
        let (guess, fallback) = lenient.expect("unknown depth falls back");
        assert_eq!((strict, guess.format, fallback, guess.stride), (None, FbFormat::X8R8G8B8, true, 3840 * 4), "unknown depth drawn as X8R8G8B8");
        assert_eq!(fb(0x48, 3840 * 4 - 4).1, None, "no fallback without 4 bytes a pixel");
        let mut headless = m4();
        put(&mut headless, 0x28, &0u64.to_le_bytes());
        put(&mut headless, 0x50, &0u64.to_le_bytes());
        assert_eq!(AppleBootArgs::parse(&headless).unwrap().simple_framebuffer_lenient(), None, "headless stays headless");
    }
}
