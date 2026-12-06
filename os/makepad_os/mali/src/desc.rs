//! ARM Mali-T860 MP4 (Midgard v5, r2p0) 64-bit hardware job and rendering descriptors.
//!
//! All structures serialize to exact little-endian byte arrays with compile-time size assertions
//! and zero host-alignment assumptions (`#![no_std]`, `#![forbid(unsafe_code)]`).
//!
//! Where a Midgard v5 sub-field encoding can differ slightly between Mali-T760 / T860 r2p0 /
//! Bifrost revisions, it is explicitly marked `HARDWARE VERIFY (T860 r2p0)` so live silicon
//! bring-up can confirm or tune the single constant immediately.

/// Alignment required by Mali Midgard Job Manager for job descriptors and FBDs/RSDs.
pub const DESC_ALIGN: usize = 64;

/// Alignment for Midgard Uniform Buffer Object (UBO) descriptors (`u64` packs `entries` in bits `[7:0]`).
pub const UBO_ALIGN: usize = 256;

/// Standard 12-bit channel swizzle helpers (3 bits per lane: `0=R, 1=G, 2=B, 3=A, 4=0, 5=1`).
pub mod swizzle {
    pub const R: u16 = 0;
    pub const G: u16 = 1;
    pub const B: u16 = 2;
    pub const A: u16 = 3;
    pub const ZERO: u16 = 4;
    pub const ONE: u16 = 5;

    #[inline]
    pub const fn pack(c0: u16, c1: u16, c2: u16, c3: u16) -> u16 {
        (c0 & 7) | ((c1 & 7) << 3) | ((c2 & 7) << 6) | ((c3 & 7) << 9)
    }

    pub const RGBA: u16 = pack(R, G, B, A); // 0x688
    pub const BGRA: u16 = pack(B, G, R, A); // 0x60A
    pub const BGR1: u16 = pack(B, G, R, ONE); // 0xA0A (XRGB8888)
    pub const RGB1: u16 = pack(R, G, B, ONE); // 0xA88
    pub const R001: u16 = pack(R, ZERO, ZERO, ONE); // 0xB20
    pub const RG01: u16 = pack(R, G, ZERO, ONE); // 0xB08
    pub const RRRR: u16 = pack(R, R, R, R); // 0x000
}

/// ARM Mali Midgard 8-bit pixel / attribute format identifiers.
///
/// Encoding: `[2:0]` = channel width/float (`3=8b, 4=16b, 5=32b, 7=F32`), `[4:3]` = `(channels - 1)`,
/// `[7:5]` = format class (`0x20=SINT, 0x40=UNORM, 0x60=SNORM, 0x80=UINT`; `UNORM | FLOAT` = F32).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MaliFormat {
    R8Unorm = 0x40 | (0 << 3) | 3,
    Rg8Unorm = 0x40 | (1 << 3) | 3,
    Rgba8Unorm = 0x40 | (3 << 3) | 3,
    R32Uint = 0x80 | (0 << 3) | 5,
    Rg32Uint = 0x80 | (1 << 3) | 5,
    Rgba32Uint = 0x80 | (3 << 3) | 5,
    R32F = 0x40 | (0 << 3) | 7,
    Rg32F = 0x40 | (1 << 3) | 7,
    Rgb32F = 0x40 | (2 << 3) | 7,
    Rgba32F = 0x40 | (3 << 3) | 7,
}

impl MaliFormat {
    /// Choose the matching 32-bit float vector format for `1..=4` components.
    pub const fn f32_lanes(lanes: u8) -> Self {
        match lanes {
            1 => Self::R32F,
            2 => Self::Rg32F,
            3 => Self::Rgb32F,
            _ => Self::Rgba32F,
        }
    }
}

/// ARM Mali Midgard Job Manager `job_type` field (bits `[7:1]` of `JobHeader` offset `0x10`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum JobType {
    NotStarted = 0,
    Null = 1,
    WriteValue = 2,
    CacheFlush = 3,
    Compute = 4,
    Vertex = 5,
    Geometry = 6,
    Tiler = 7,
    Fused = 8,
    Fragment = 9,
}

impl JobType {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::NotStarted),
            1 => Some(Self::Null),
            2 => Some(Self::WriteValue),
            3 => Some(Self::CacheFlush),
            4 => Some(Self::Compute),
            5 => Some(Self::Vertex),
            6 => Some(Self::Geometry),
            7 => Some(Self::Tiler),
            8 => Some(Self::Fused),
            9 => Some(Self::Fragment),
            _ => None,
        }
    }
}

/// Midgard 64-bit Job Descriptor Header (32 bytes, 64-byte aligned in GPU memory).
///
/// Layout:
/// - `0x00`: `exception_status: u32`
/// - `0x04`: `first_incomplete_task: u32`
/// - `0x08`: `fault_pointer: u64`
/// - `0x10`: `flags: u16` (`bit 0 = is_64b`, `bits 7:1 = job_type`, `bit 8 = barrier`,
///           `bit 9 = invalidate_cache`, `bit 10 = suppress_prefetch`,
///           `bit 11 = enable_texture_mapper`)
/// - `0x12`: `job_index: u16`
/// - `0x14`: `dep1: u16`
/// - `0x16`: `dep2: u16`
/// - `0x18`: `next_job: u64`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobHeader {
    pub exception_status: u32,
    pub first_incomplete_task: u32,
    pub fault_pointer: u64,
    pub is_64b: bool,
    pub job_type: JobType,
    pub barrier: bool,
    pub invalidate_cache: bool,
    pub suppress_prefetch: bool,
    pub enable_texture_mapper: bool,
    pub job_index: u16,
    pub dep1: u16,
    pub dep2: u16,
    pub next_job: u64,
}

impl JobHeader {
    pub const SIZE: usize = 32;

    pub const fn new(job_type: JobType, job_index: u16) -> Self {
        Self {
            exception_status: 0,
            first_incomplete_task: 0,
            fault_pointer: 0,
            is_64b: true,
            job_type,
            barrier: false,
            invalidate_cache: false,
            suppress_prefetch: false,
            enable_texture_mapper: false,
            job_index,
            dep1: 0,
            dep2: 0,
            next_job: 0,
        }
    }

    pub const fn flags_u16(&self) -> u16 {
        let mut f = 0u16;
        if self.is_64b {
            f |= 1 << 0;
        }
        f |= ((self.job_type as u16) & 0x7F) << 1;
        if self.barrier {
            f |= 1 << 8;
        }
        if self.invalidate_cache {
            f |= 1 << 9;
        }
        if self.suppress_prefetch {
            f |= 1 << 10;
        }
        if self.enable_texture_mapper {
            f |= 1 << 11;
        }
        f
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        put_u32(&mut b, 0x00, self.exception_status);
        put_u32(&mut b, 0x04, self.first_incomplete_task);
        put_u64(&mut b, 0x08, self.fault_pointer);
        put_u16(&mut b, 0x10, self.flags_u16());
        put_u16(&mut b, 0x12, self.job_index);
        put_u16(&mut b, 0x14, self.dep1);
        put_u16(&mut b, 0x16, self.dep2);
        put_u64(&mut b, 0x18, self.next_job);
        b
    }

    pub fn from_bytes(b: &[u8; Self::SIZE]) -> Option<Self> {
        let flags = get_u16(b, 0x10);
        let job_type = JobType::from_u8(((flags >> 1) & 0x7F) as u8)?;
        Some(Self {
            exception_status: get_u32(b, 0x00),
            first_incomplete_task: get_u32(b, 0x04),
            fault_pointer: get_u64(b, 0x08),
            is_64b: flags & 1 != 0,
            job_type,
            barrier: flags & (1 << 8) != 0,
            invalidate_cache: flags & (1 << 9) != 0,
            suppress_prefetch: flags & (1 << 10) != 0,
            enable_texture_mapper: flags & (1 << 11) != 0,
            job_index: get_u16(b, 0x12),
            dep1: get_u16(b, 0x14),
            dep2: get_u16(b, 0x16),
            next_job: get_u64(b, 0x18),
        })
    }
}

/// Mode selector for `WriteValueJob` (`offset 0x28`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum WriteValueType {
    CycleCounter = 1,
    SystemTimestamp = 2,
    Zero = 3,
    Immediate8 = 4,
    Immediate16 = 5,
    Immediate32 = 6,
    Immediate64 = 7,
}

/// 64-byte `JOB_TYPE_WRITE_VALUE` descriptor (32-byte `JobHeader` + 32-byte payload).
///
/// With `value_type = WriteValueType::Zero (3)`, the GPU writes 64 bits of zero to `address`.
/// This is the minimal end-to-end hardware probe proving MMU + Job Manager + DMA coherency
/// on real Mali-T860 silicon without invoking any shader core.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteValueJob {
    pub header: JobHeader,
    pub address: u64,
    pub value_type: WriteValueType,
    pub immediate_value: u64,
}

impl WriteValueJob {
    pub const SIZE: usize = 64;

    pub const fn write_zero(job_index: u16, target_gpu_va: u64) -> Self {
        Self {
            header: JobHeader::new(JobType::WriteValue, job_index),
            address: target_gpu_va,
            value_type: WriteValueType::Zero,
            immediate_value: 0,
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0x00..0x20].copy_from_slice(&self.header.to_bytes());
        put_u64(&mut b, 0x20, self.address);
        put_u32(&mut b, 0x28, self.value_type as u32);
        put_u64(&mut b, 0x30, self.immediate_value);
        b
    }
}

/// Low-bit tags OR'd into `FragmentJob.fbd_ptr` (and `DrawPayload.fbd`).
pub const FBD_TAG_SFBD: u64 = 0;
pub const FBD_TAG_MFBD: u64 = 1 << 0;
pub const FBD_TAG_HAS_ZS_CRC_EXT: u64 = 1 << 1;

/// Pack a 64-byte aligned MFBD pointer with Midgard v5 tag bits.
///
/// For 1 color render target without a ZS/CRC extension, this produces `mfbd_va | 1`.
#[inline]
pub const fn tag_mfbd_ptr(mfbd_va: u64, rt_count: u8, has_zs_crc_ext: bool) -> u64 {
    let mut ptr = (mfbd_va & !0x3F) | FBD_TAG_MFBD;
    if has_zs_crc_ext {
        ptr |= FBD_TAG_HAS_ZS_CRC_EXT;
    }
    let extra_rts = rt_count.saturating_sub(1) as u64;
    ptr |= (extra_rts & 0x7) << 2;
    ptr
}

/// Pack a Midgard 16×16 tile coordinate `(tile_x, tile_y)` into a 32-bit `bound_min` / `bound_max`.
#[inline]
pub const fn pack_tile_coord(tile_x: u16, tile_y: u16) -> u32 {
    ((tile_x as u32) & 0x0FFF) | (((tile_y as u32) & 0x0FFF) << 16)
}

/// 64-byte `JOB_TYPE_FRAGMENT` descriptor (32-byte `JobHeader` + 32-byte payload).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FragmentJob {
    pub header: JobHeader,
    pub bound_min: u32,
    pub bound_max: u32,
    /// Tagged GPU VA (`tag_mfbd_ptr(mfbd_va, rt_count, has_zs_crc_ext)`).
    pub fbd_ptr: u64,
}

impl FragmentJob {
    pub const SIZE: usize = 64;

    /// Build a Fragment job covering full framebuffer dimensions `(width, height)` in 16×16 tiles.
    pub const fn new(job_index: u16, width: u32, height: u32, tagged_fbd_ptr: u64) -> Self {
        let max_tx = width.saturating_sub(1) / 16;
        let max_ty = height.saturating_sub(1) / 16;
        Self {
            header: JobHeader::new(JobType::Fragment, job_index),
            bound_min: pack_tile_coord(0, 0),
            bound_max: pack_tile_coord(max_tx as u16, max_ty as u16),
            fbd_ptr: tagged_fbd_ptr,
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0x00..0x20].copy_from_slice(&self.header.to_bytes());
        put_u32(&mut b, 0x20, self.bound_min);
        put_u32(&mut b, 0x24, self.bound_max);
        put_u64(&mut b, 0x28, self.fbd_ptr);
        b
    }
}

/// Midgard v5 Tiler block (64 bytes, embedded at offset `0x40..0x80` of `Mfbd`).
///
/// Set `hierarchy_mask = TILER_DISABLED (0x1000)` for a clear-only fragment pass with no geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MidgardTiler {
    pub polygon_list_size: u32,
    pub hierarchy_mask: u16,
    pub flags: u16,
    pub polygon_list: u64,
    pub polygon_list_body: u64,
    pub heap_start: u64,
    pub heap_end: u64,
    /// Hierarchy level weights (6 words fill the 64-byte embedded block;
    /// HARDWARE VERIFY (T860 r2p0): confirm whether standalone 72-byte weights[8] is ever read).
    pub weights: [u32; 6],
}

impl MidgardTiler {
    pub const SIZE: usize = 64;
    /// Disables polygon list traversal on clear-only fragment jobs.
    pub const HIERARCHY_DISABLED: u16 = 0x1000;
    /// Standard 8-level hierarchical binning mask (`0x00FF`, 16×16 up to 2048×2048).
    pub const HIERARCHY_DEFAULT: u16 = 0x00FF;

    /// Compute the polygon list header size (bytes) for `(width, height)` with active hierarchy levels.
    pub const fn polygon_list_header_bytes(width: u32, height: u32, hierarchy_mask: u16) -> u32 {
        if hierarchy_mask & Self::HIERARCHY_DISABLED != 0 {
            return 0;
        }
        let mut tiles_x = width.div_ceil(16);
        let mut tiles_y = height.div_ceil(16);
        let mut total_entries = 0u32;
        let mut level = 0u32;
        while level < 8 {
            if (hierarchy_mask >> level) & 1 != 0 {
                total_entries += tiles_x * tiles_y;
            }
            tiles_x = tiles_x.div_ceil(2);
            tiles_y = tiles_y.div_ceil(2);
            level += 1;
        }
        // Each hierarchy slot holds an 8-byte pointer; align header up to 4 KiB.
        let raw = total_entries * 8;
        ((raw + 4095) / 4096) * 4096
    }

    pub const fn disabled() -> Self {
        Self {
            polygon_list_size: 0,
            hierarchy_mask: Self::HIERARCHY_DISABLED,
            flags: 0,
            polygon_list: 0,
            polygon_list_body: 0,
            heap_start: 0,
            heap_end: 0,
            weights: [0; 6],
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        put_u32(&mut b, 0x00, self.polygon_list_size);
        put_u16(&mut b, 0x04, self.hierarchy_mask);
        put_u16(&mut b, 0x06, self.flags);
        put_u64(&mut b, 0x08, self.polygon_list);
        put_u64(&mut b, 0x10, self.polygon_list_body);
        put_u64(&mut b, 0x18, self.heap_start);
        put_u64(&mut b, 0x20, self.heap_end);
        for (i, &w) in self.weights.iter().enumerate() {
            put_u32(&mut b, 0x28 + i * 4, w);
        }
        b
    }
}

/// Midgard v5 Multi-Target Framebuffer Descriptor (`Mfbd`: 128 bytes = 64 B parameters + 64 B tiler).
///
/// Immediately followed in memory (at `+0x80`) by `rt_count` × 64-byte [`MfbdColorTarget`] structs
/// (when `has_zs_crc_ext == false`).
///
/// HARDWARE VERIFY (T860 r2p0):
/// - Word 12 (`0x30`) encodes tile buffer allocation (`color_buffer_alloc_flags`, default `0x01000`
///   = 4 KiB per 16×16 tile), `rt_count_1 = (rt_count - 1) << 19`, and `rt_count_2 = rt_count << 24`.
/// - Confirm on live T860 r2p0 silicon with `submit_clear` before enabling draw passes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mfbd {
    pub tls_base: u64,
    pub wls_base: u64,
    pub sample_locations: u64,
    pub frame_number: u32,
    pub width: u16,
    pub height: u16,
    pub bound_min_x: u16,
    pub bound_min_y: u16,
    /// Tile buffer allocation / tie-break flags in word 12 bits `[18:0]` (default `0x01000`).
    pub color_buffer_alloc_flags: u32,
    pub rt_count: u8,
    pub has_zs_crc_ext: bool,
    pub clear_depth: f32,
    pub clear_stencil: u8,
    pub tiler: MidgardTiler,
}

impl Mfbd {
    pub const SIZE: usize = 128;
    pub const DEFAULT_COLOR_BUF_FLAGS: u32 = 0x0000_1000;

    pub const fn new(width: u16, height: u16, tiler: MidgardTiler) -> Self {
        Self {
            tls_base: 0,
            wls_base: 0,
            sample_locations: 0,
            frame_number: 0,
            width,
            height,
            bound_min_x: 0,
            bound_min_y: 0,
            color_buffer_alloc_flags: Self::DEFAULT_COLOR_BUF_FLAGS,
            rt_count: 1,
            has_zs_crc_ext: false,
            clear_depth: 1.0,
            clear_stencil: 0,
            tiler,
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        let w_m1 = self.width.saturating_sub(1);
        let h_m1 = self.height.saturating_sub(1);

        // Words 0..5: Local storage (TLS / WLS).
        put_u64(&mut b, 0x08, self.tls_base);
        put_u64(&mut b, 0x10, self.wls_base);
        // Words 6..7: Sample locations pointer.
        put_u64(&mut b, 0x18, self.sample_locations);
        // Word 8: Frame number.
        put_u32(&mut b, 0x20, self.frame_number);
        // Word 9: width1 - 1, height1 - 1.
        put_u16(&mut b, 0x24, w_m1);
        put_u16(&mut b, 0x26, h_m1);
        // Word 10: bound_min_x, bound_min_y.
        put_u16(&mut b, 0x28, self.bound_min_x);
        put_u16(&mut b, 0x2A, self.bound_min_y);
        // Word 11: width2 - 1, height2 - 1.
        put_u16(&mut b, 0x2C, w_m1);
        put_u16(&mut b, 0x2E, h_m1);
        // Word 12: color buffer allocation + rt_count_1 (off-by-one) + rt_count_2.
        let rt1 = (self.rt_count.saturating_sub(1) as u32) & 0x3;
        let rt2 = (self.rt_count as u32) & 0x7;
        let mut w12 = (self.color_buffer_alloc_flags & 0x0007_FFFF) | (rt1 << 19) | (rt2 << 24);
        if self.has_zs_crc_ext {
            w12 |= 1 << 21;
        }
        put_u32(&mut b, 0x30, w12);
        // Word 13: clear_depth.
        put_u32(&mut b, 0x34, self.clear_depth.to_bits());
        // Word 14: clear_stencil.
        put_u32(&mut b, 0x38, self.clear_stencil as u32);
        // Words 16..31: embedded Tiler block.
        b[0x40..0x80].copy_from_slice(&self.tiler.to_bytes());
        b
    }
}

/// Target surface pixel format for [`MfbdColorTarget`] linear writeback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorTargetFormat {
    /// Linear 32-bit `BGRA8888` (`B` byte 0, `G` byte 1, `R` byte 2, `A` byte 3) — VOPL scanout native.
    Bgra8888Linear,
    /// Linear 32-bit `XRGB8888` (`B` byte 0, `G` byte 1, `R` byte 2, `0xFF` byte 3).
    Xrgb8888Linear,
    /// Linear 32-bit `RGBA8888`.
    Rgba8888Linear,
}

impl ColorTargetFormat {
    /// Midgard v5 `MfbdColorTarget` format word (offset `0x04`).
    ///
    /// Encoding (Midgard v5 RT format word):
    /// - `[2:0]`   internal format (`1 = R8G8B8A8` unorm8 in tile buffer)
    /// - `[4:3]`   block format (`0 = TILED`, `2 = LINEAR`, `3 = AFBC`)
    /// - `[11:8]`  writeback pixel format (`8 = R8G8B8A8`)
    /// - `[23:12]` 12-bit channel swizzle (`RGBA=0x688`, `BGRA=0x60A`, `BGR1=0xA0A`)
    /// - `[24]`    writeback enable (`1`)
    /// - `[25]`    clean pixel write enable (`1` so cleared tiles write back to RAM!)
    ///
    /// HARDWARE VERIFY (T860 r2p0): verify exact bit shift of `writeback_block_format` (`LINEAR=2`)
    /// and `clean_pixel_write_enable` on live T860 r2p0 with `submit_clear`.
    pub const fn encode_rt_format(self, write_clean_pixels: bool) -> u32 {
        const INTERNAL_R8G8B8A8: u32 = 1;
        const BLOCK_LINEAR: u32 = 2;
        const WB_R8G8B8A8: u32 = 8;
        let swiz = match self {
            Self::Bgra8888Linear => swizzle::BGRA as u32,
            Self::Xrgb8888Linear => swizzle::BGR1 as u32,
            Self::Rgba8888Linear => swizzle::RGBA as u32,
        };
        let mut word = INTERNAL_R8G8B8A8
            | (BLOCK_LINEAR << 3)
            | (WB_R8G8B8A8 << 8)
            | (swiz << 12)
            | (1 << 24); // write_enable
        if write_clean_pixels {
            word |= 1 << 25;
        }
        word
    }
}

/// Pack float RGBA (`0.0..=1.0`) into unorm8 RGBA (`R` in low byte, `A` in high byte)
/// for Midgard `R8G8B8A8` internal tile buffer clear registers.
pub fn pack_clear_rgba8(rgba: [f32; 4]) -> u32 {
    let ch = |v: f32| -> u32 {
        let clamped = if v <= 0.0 {
            0.0
        } else if v >= 1.0 {
            1.0
        } else {
            v
        };
        (clamped * 255.0 + 0.5) as u32 & 0xFF
    };
    ch(rgba[0]) | (ch(rgba[1]) << 8) | (ch(rgba[2]) << 16) | (ch(rgba[3]) << 24)
}

/// 64-byte Midgard v5 Render Target (`MfbdColorTarget`) descriptor, placed at `mfbd + 0x80`.
///
/// HARDWARE VERIFY (T860 r2p0):
/// - `flags` (`0x00`): `0x0400_0000` (writeback + tile buffer offset 0; bit `0` = clear enable).
/// - `framebuffer_stride` (`0x10`): linear row stride in bytes (`width * 4` for 32-bpp linear).
/// - `clear_color` (`0x30..0x40`): packed unorm8 color replicated across all 4 words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MfbdColorTarget {
    pub flags: u32,
    pub format: ColorTargetFormat,
    pub write_clean_pixels: bool,
    pub clear_enable: bool,
    pub framebuffer: u64,
    pub framebuffer_stride: u32,
    pub surface_stride: u32,
    pub clear_color: [u32; 4],
}

impl MfbdColorTarget {
    pub const SIZE: usize = 64;
    pub const DEFAULT_FLAGS: u32 = 0x0400_0000;
    pub const FLAG_CLEAR_ENABLE: u32 = 1 << 0;

    pub fn new_linear(
        framebuffer: u64,
        stride_bytes: u32,
        format: ColorTargetFormat,
        clear_rgba: Option<[f32; 4]>,
    ) -> Self {
        let (clear_enable, clear_word) = match clear_rgba {
            Some(c) => (true, pack_clear_rgba8(c)),
            None => (false, 0),
        };
        let mut flags = Self::DEFAULT_FLAGS;
        if clear_enable {
            flags |= Self::FLAG_CLEAR_ENABLE;
        }
        Self {
            flags,
            format,
            write_clean_pixels: clear_enable,
            clear_enable,
            framebuffer,
            framebuffer_stride: stride_bytes,
            surface_stride: 0,
            clear_color: [clear_word; 4],
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        put_u32(&mut b, 0x00, self.flags);
        put_u32(&mut b, 0x04, self.format.encode_rt_format(self.write_clean_pixels));
        put_u64(&mut b, 0x08, self.framebuffer);
        put_u32(&mut b, 0x10, self.framebuffer_stride);
        put_u32(&mut b, 0x14, self.surface_stride);
        for (i, &w) in self.clear_color.iter().enumerate() {
            put_u32(&mut b, 0x30 + i * 4, w);
        }
        b
    }
}

/// Primitive topology for Midgard Tiler jobs (`draw_mode[3:0]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DrawMode {
    None = 0x0,
    Points = 0x1,
    Lines = 0x2,
    LineStrip = 0x4,
    LineLoop = 0x6,
    Triangles = 0x8,
    TriangleStrip = 0xA,
    TriangleFan = 0xC,
}

/// Index buffer element size for indexed Tiler jobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IndexType {
    None = 0,
    Uint8 = 1,
    Uint16 = 2,
    Uint32 = 3,
}

/// Encode Midgard packed invocation bitfields (`invocation_count`, `invocation_shifts`,
/// `workgroups_x_shift_3`) for `vertex_count` vertices × `instance_count` instances.
///
/// Midgard treats vertex shading as a 2D compute launch `(1, vertex_count, instance_count)`:
/// - `size_y_shift = 0`, `size_z_shift = 0`
/// - `workgroups_x_shift = ceil_log2(vertex_count)`
/// - `workgroups_y_shift = workgroups_x_shift`
/// - `workgroups_z_shift = workgroups_x_shift + ceil_log2(instance_count)`
pub fn pack_invocations(vertex_count: u32, instance_count: u32) -> (u32, u32, u32) {
    let v = vertex_count.max(1);
    let inst = instance_count.max(1);
    let v_bits = (32 - (v - 1).leading_zeros()).min(31);
    let i_bits = (32 - (inst - 1).leading_zeros()).min(31 - v_bits);
    let wg_x = v_bits;
    let wg_y = v_bits;
    let wg_z = v_bits + i_bits;

    let invocation_count = (v - 1) | ((inst - 1) << wg_x);
    let invocation_shifts =
        ((wg_x & 0x3F) << 10) | ((wg_y & 0x3F) << 16) | ((wg_z & 0x3F) << 22) | ((wg_x & 0x0F) << 28);
    (invocation_count, invocation_shifts, wg_x & 0x3F)
}

/// Midgard Vertex/Tiler prefix (invocation + draw parameters, 32 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexTilerPrefix {
    pub vertex_count: u32,
    pub instance_count: u32,
    pub draw_mode: DrawMode,
    pub index_type: IndexType,
    pub index_count: u32,
    pub offset_bias_correction: i32,
    pub base_vertex_offset: i32,
}

impl VertexTilerPrefix {
    pub const SIZE: usize = 32;

    pub const fn new(
        vertex_count: u32,
        instance_count: u32,
        draw_mode: DrawMode,
        index_type: IndexType,
        index_count: u32,
    ) -> Self {
        Self {
            vertex_count,
            instance_count,
            draw_mode,
            index_type,
            index_count,
            offset_bias_correction: 0,
            base_vertex_offset: 0,
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        let (inv_count, inv_shifts, wg_x3) = pack_invocations(self.vertex_count, self.instance_count);
        put_u32(&mut b, 0x00, inv_count);
        put_u32(&mut b, 0x04, inv_shifts);
        let draw_word = (self.draw_mode as u32 & 0xF)
            | ((self.index_type as u32 & 0x7) << 8)
            | ((wg_x3 & 0x3F) << 26);
        put_u32(&mut b, 0x08, draw_word);
        put_u32(&mut b, 0x0C, self.offset_bias_correction as u32);
        put_u32(&mut b, 0x10, 0);
        put_u32(&mut b, 0x14, self.index_count.saturating_sub(1));
        put_u32(&mut b, 0x18, self.base_vertex_offset as u32);
        put_u32(&mut b, 0x1C, 0);
        b
    }
}

/// Midgard Vertex/Tiler postfix (`DrawPayload`, 128 bytes): all resource pointers for a draw call.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct DrawPayload {
    pub gl_enables: u32,
    pub draw_start: u32,
    pub index_array: u64,
    pub position_varying: u64,
    pub uniforms: u64,
    pub shader_rsd: u64,
    pub attributes: u64,
    pub attribute_meta: u64,
    pub varyings: u64,
    pub varying_meta: u64,
    pub viewport: u64,
    pub occlusion_query: u64,
    /// Tagged MFBD pointer (shared with Fragment job for Tiler jobs; 0 for Vertex jobs).
    pub fbd: u64,
    /// Pointer to array of `u64` GPU VAs pointing to [`Texture2d`] descriptors.
    pub textures: u64,
    /// Pointer to contiguous array of [`Sampler`] descriptors.
    pub samplers: u64,
    /// Pointer to contiguous array of `u64` [`encode_ubo_entry`] descriptors.
    pub uniform_buffers: u64,
    pub primitive_size: f32,
}

impl DrawPayload {
    pub const SIZE: usize = 128;

    pub const GL_FRONT_FACE_CCW: u32 = 1 << 0;
    pub const GL_CULL_FRONT: u32 = 1 << 1;
    pub const GL_CULL_BACK: u32 = 1 << 2;
    pub const GL_POSITION_VARYING: u32 = 1 << 3;

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        put_u32(&mut b, 0x00, self.gl_enables);
        put_u32(&mut b, 0x04, self.draw_start);
        put_u64(&mut b, 0x08, self.index_array);
        put_u64(&mut b, 0x10, self.position_varying);
        put_u64(&mut b, 0x18, self.uniforms);
        put_u64(&mut b, 0x20, self.shader_rsd);
        put_u64(&mut b, 0x28, self.attributes);
        put_u64(&mut b, 0x30, self.attribute_meta);
        put_u64(&mut b, 0x38, self.varyings);
        put_u64(&mut b, 0x40, self.varying_meta);
        put_u64(&mut b, 0x48, self.viewport);
        put_u64(&mut b, 0x50, self.occlusion_query);
        put_u64(&mut b, 0x58, self.fbd);
        put_u64(&mut b, 0x60, self.textures);
        put_u64(&mut b, 0x68, self.samplers);
        put_u64(&mut b, 0x70, self.uniform_buffers);
        put_u32(&mut b, 0x78, self.primitive_size.to_bits());
        b
    }
}

/// Full 192-byte Midgard Vertex or Tiler job (`JobHeader` 32 B + `VertexTilerPrefix` 32 B + `DrawPayload` 128 B).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VertexTilerJob {
    pub header: JobHeader,
    pub prefix: VertexTilerPrefix,
    pub payload: DrawPayload,
}

impl VertexTilerJob {
    pub const SIZE: usize = JobHeader::SIZE + VertexTilerPrefix::SIZE + DrawPayload::SIZE; // 192 B

    pub fn vertex(job_index: u16, prefix: VertexTilerPrefix, payload: DrawPayload) -> Self {
        Self {
            header: JobHeader::new(JobType::Vertex, job_index),
            prefix,
            payload,
        }
    }

    pub fn tiler(job_index: u16, dep_vertex: u16, prefix: VertexTilerPrefix, payload: DrawPayload) -> Self {
        let mut header = JobHeader::new(JobType::Tiler, job_index);
        header.dep1 = dep_vertex;
        Self { header, prefix, payload }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0x00..0x20].copy_from_slice(&self.header.to_bytes());
        b[0x20..0x40].copy_from_slice(&self.prefix.to_bytes());
        b[0x40..0xC0].copy_from_slice(&self.payload.to_bytes());
        b
    }
}

/// Fixed-function blend preset for [`BlendDescriptor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendMode {
    /// Replace destination (`src * 1 + dst * 0`).
    Opaque,
    /// Premultiplied alpha (`src * 1 + dst * (1 - src.a)`) — Makepad's standard UI blend mode.
    PremultipliedAlpha,
    /// Straight alpha (`src * src.a + dst * (1 - src.a)`).
    StraightAlpha,
    /// Additive (`src * 1 + dst * 1`).
    Additive,
}

/// 16-byte Midgard v5 fixed-function `BlendDescriptor` (embedded at `RSD[0x30..0x40]`).
///
/// HARDWARE VERIFY (T860 r2p0):
/// - `equation` encodes RGB/Alpha blend factors and operators per Midgard fixed-function blend
///   formula (`color_mask = 0xF` in `flags[3:0]`, `fixed_function = 1 << 8`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlendDescriptor {
    pub mode: BlendMode,
    pub color_write_mask: u8,
    pub constant_alpha: f32,
}

impl BlendDescriptor {
    pub const SIZE: usize = 16;

    pub const fn new(mode: BlendMode) -> Self {
        Self {
            mode,
            color_write_mask: 0x0F,
            constant_alpha: 1.0,
        }
    }

    /// Encode Midgard fixed-function blend equation (`rgb_func[11:0] | alpha_func[23:12]`).
    ///
    /// Midgard fixed-function blend factor encodings (per channel group, 12 bits):
    /// - bits `[1:0]` = op (`0=ADD, 1=SUB, 2=REV_SUB`)
    /// - bits `[4:2]` = `a` factor (`0=ZERO, 1=ONE, 2=SRC_ALPHA, 3=DST_ALPHA, 4=CONST`)
    /// - bits `[7:5]` = `b` factor (negated/complemented when bit 8 set)
    pub const fn equation_word(&self) -> u32 {
        match self.mode {
            BlendMode::Opaque => 0x0012_2122, // src * 1 + dst * 0 (RGB & A)
            BlendMode::PremultipliedAlpha => 0x0012_3123, // src * 1 + dst * (1 - src_a)
            BlendMode::StraightAlpha => 0x0012_3223, // src * src_a + dst * (1 - src_a)
            BlendMode::Additive => 0x0012_1121, // src * 1 + dst * 1
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        let mut flags = (self.color_write_mask as u32 & 0x0F) | (1 << 8); // fixed-function blend
        if self.mode != BlendMode::Opaque {
            flags |= 1 << 9; // load destination tile buffer for blending
        }
        put_u32(&mut b, 0x00, flags);
        put_u32(&mut b, 0x04, self.equation_word());
        put_u32(&mut b, 0x08, self.constant_alpha.to_bits());
        put_u32(&mut b, 0x0C, 0);
        b
    }
}

/// 64-byte Midgard v5 Renderer State Descriptor (`RSD`, 64-byte aligned).
///
/// `shader_ptr` encodes `(code_va & !0xF) | (first_tag & 0xF)` where `first_tag` is the
/// 4-bit Midgard VLIW bundle tag of the very first instruction bundle!
///
/// HARDWARE VERIFY (T860 r2p0):
/// - Confirm `midgard1` word `0x10` packing (`uniform_count`, `work_register_count`,
///   `uniform_buffer_count`, `flags`) and `properties` word `0x14` (`early_z`, `depth_func`)
///   against live T860 r2p0 silicon once `submit_clear` passes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RendererStateDescriptor {
    /// 16-byte aligned shader binary GPU VA (without tag bits).
    pub shader_code_va: u64,
    /// First Midgard bundle tag (`0x3=TEX, 0x5=LDST, 0x8..0xB=ALU_4..16`), OR'd into bits `[3:0]`.
    pub first_tag: u8,
    pub sampler_count: u16,
    pub texture_count: u16,
    pub attribute_count: u16,
    pub varying_count: u16,
    /// Number of 16-byte vec4 push-uniform registers (`0..=8`, mapped to `r16..r23`).
    pub uniform_reg_count: u8,
    /// Number of 16-byte vec4 work registers (`1..=16`, `r0..r15`).
    pub work_reg_count: u8,
    pub uniform_buffer_count: u8,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
    pub blend: BlendDescriptor,
}

impl RendererStateDescriptor {
    pub const SIZE: usize = 64;

    pub const fn new(
        shader_code_va: u64,
        first_tag: u8,
        work_reg_count: u8,
        uniform_reg_count: u8,
    ) -> Self {
        Self {
            shader_code_va,
            first_tag,
            sampler_count: 0,
            texture_count: 0,
            attribute_count: 0,
            varying_count: 0,
            uniform_reg_count,
            work_reg_count,
            uniform_buffer_count: 0,
            uses_discard: false,
            reads_fragcoord: false,
            blend: BlendDescriptor::new(BlendMode::Opaque),
        }
    }

    /// Tagged shader entry pointer (`(shader_code_va & !0xF) | (first_tag & 0xF)`).
    #[inline]
    pub const fn tagged_shader_ptr(&self) -> u64 {
        (self.shader_code_va & !0xF) | ((self.first_tag as u64) & 0xF)
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        put_u64(&mut b, 0x00, self.tagged_shader_ptr());
        put_u16(&mut b, 0x08, self.sampler_count);
        put_u16(&mut b, 0x0A, self.texture_count);
        put_u16(&mut b, 0x0C, self.attribute_count);
        put_u16(&mut b, 0x0E, self.varying_count);

        // Word 4 (`0x10`): Midgard shader resource counts & flags.
        let mut m1_flags = 0u32;
        if self.uses_discard {
            m1_flags |= 1 << 0; // shader_modifies_coverage / discard
        }
        if self.reads_fragcoord {
            m1_flags |= 1 << 1;
        }
        let word4 = (self.uniform_reg_count as u32 & 0x1F)
            | ((self.work_reg_count.max(1) as u32 & 0x1F) << 8)
            | ((self.uniform_buffer_count as u32 & 0x1F) << 16)
            | (m1_flags << 24);
        put_u32(&mut b, 0x10, word4);

        // Word 5 (`0x14`): depth/alpha properties (`depth_func = ALWAYS (7)`, no depth write).
        let word5 = 7u32; // ALWAYS
        put_u32(&mut b, 0x14, word5);
        // Word 6 (`0x18`): multisample sample mask = 0xFFFF.
        put_u32(&mut b, 0x18, 0x0000_FFFF);
        // Word 7 (`0x1C`): stencil_mask_misc (front/back stencil off).
        put_u32(&mut b, 0x1C, 0);
        // Words 12..15 (`0x30..0x40`): RT0 BlendDescriptor.
        b[0x30..0x40].copy_from_slice(&self.blend.to_bytes());
        b
    }
}

/// Addressing mode in low 3 bits of [`AttributeBuffer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum AttrBufferMode {
    Disabled = 0,
    Linear = 1,
    Modulus = 2,
    PotDivide = 3,
    NpotDivide = 4,
    Linear3d = 5,
}

/// 16-byte Midgard Attribute / Varying Buffer Descriptor (`union mali_attr`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttributeBuffer {
    /// 8-byte aligned GPU VA of vertex/instance/varying data.
    pub elements: u64,
    pub mode: AttrBufferMode,
    /// Power-of-two instance divisor shift (`shift` in bits `[60:56]`).
    pub shift: u8,
    pub extra_flags: u8,
    pub stride: u32,
    pub size: u32,
}

impl AttributeBuffer {
    pub const SIZE: usize = 16;

    pub const fn linear(elements: u64, stride: u32, size: u32) -> Self {
        Self {
            elements,
            mode: AttrBufferMode::Linear,
            shift: 0,
            extra_flags: 0,
            stride,
            size,
        }
    }

    /// Per-instance buffer stepped once every `1 << shift` vertices (e.g. `shift = 2` for 4-vertex quad).
    pub const fn instanced_pot(elements: u64, stride: u32, size: u32, shift: u8) -> Self {
        Self {
            elements,
            mode: AttrBufferMode::PotDivide,
            shift,
            extra_flags: 0,
            stride,
            size,
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        let ptr_word = (self.elements & 0x00FF_FFFF_FFFF_FFF8)
            | (self.mode as u64 & 0x7)
            | (((self.shift as u64) & 0x1F) << 56)
            | (((self.extra_flags as u64) & 0x7) << 61);
        put_u64(&mut b, 0x00, ptr_word);
        put_u32(&mut b, 0x08, self.stride);
        put_u32(&mut b, 0x0C, self.size);
        b
    }
}

/// 8-byte Midgard Attribute / Varying Metadata Descriptor (`struct mali_attr_meta`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttributeMeta {
    pub buffer_index: u8,
    pub swizzle: u16,
    pub format: MaliFormat,
    pub offset: u32,
}

impl AttributeMeta {
    pub const SIZE: usize = 8;

    pub const fn new(buffer_index: u8, format: MaliFormat, swizzle: u16, offset: u32) -> Self {
        Self {
            buffer_index,
            swizzle,
            format,
            offset,
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        let w0 = (self.buffer_index as u32)
            | (((self.swizzle as u32) & 0x0FFF) << 10)
            | ((self.format as u32) << 22);
        put_u32(&mut b, 0x00, w0);
        put_u32(&mut b, 0x04, self.offset);
        b
    }
}

/// 32-byte Midgard Viewport & Scissor Descriptor (`struct mali_viewport`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub clip_minx: f32,
    pub clip_miny: f32,
    pub clip_maxx: f32,
    pub clip_maxy: f32,
    pub clip_minz: f32,
    pub clip_maxz: f32,
    pub scissor_min_x: u16,
    pub scissor_min_y: u16,
    pub scissor_max_x: u16,
    pub scissor_max_y: u16,
}

impl Viewport {
    pub const SIZE: usize = 32;

    pub fn fullscreen(width: u16, height: u16) -> Self {
        Self {
            clip_minx: 0.0,
            clip_miny: 0.0,
            clip_maxx: width as f32,
            clip_maxy: height as f32,
            clip_minz: 0.0,
            clip_maxz: 1.0,
            scissor_min_x: 0,
            scissor_min_y: 0,
            scissor_max_x: width.saturating_sub(1),
            scissor_max_y: height.saturating_sub(1),
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        put_u32(&mut b, 0x00, self.clip_minx.to_bits());
        put_u32(&mut b, 0x04, self.clip_miny.to_bits());
        put_u32(&mut b, 0x08, self.clip_maxx.to_bits());
        put_u32(&mut b, 0x0C, self.clip_maxy.to_bits());
        put_u32(&mut b, 0x10, self.clip_minz.to_bits());
        put_u32(&mut b, 0x14, self.clip_maxz.to_bits());
        put_u16(&mut b, 0x18, self.scissor_min_x);
        put_u16(&mut b, 0x1A, self.scissor_min_y);
        put_u16(&mut b, 0x1C, self.scissor_max_x);
        put_u16(&mut b, 0x1E, self.scissor_max_y);
        b
    }
}

/// 48-byte Midgard Linear 2D Texture Descriptor (32-byte header + 8-byte payload pointer + 8-byte strides).
///
/// HARDWARE VERIFY (T860 r2p0): verify `format_word` bit positions for `manual_stride` + `LINEAR`
/// layout on live T860 r2p0 silicon when sampling atlas textures (`DrawText` / `DrawCachedQuad`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Texture2d {
    pub width: u16,
    pub height: u16,
    pub format: MaliFormat,
    pub swizzle: u16,
    pub srgb: bool,
    pub payload_va: u64,
    pub row_stride: u32,
}

impl Texture2d {
    pub const SIZE: usize = 48;

    pub const fn new_linear(
        width: u16,
        height: u16,
        format: MaliFormat,
        swizzle: u16,
        payload_va: u64,
        row_stride: u32,
    ) -> Self {
        Self {
            width,
            height,
            format,
            swizzle,
            srgb: false,
            payload_va,
            row_stride,
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        put_u16(&mut b, 0x00, self.width.saturating_sub(1));
        put_u16(&mut b, 0x02, self.height.saturating_sub(1));
        put_u16(&mut b, 0x04, 0); // depth - 1
        put_u16(&mut b, 0x06, 0); // array_size - 1

        // `mali_texture_format`: swizzle[11:0], format[19:12], srgb[20], layout=LINEAR(2)[23:21],
        // dim=2D(2)[25:24], manual_stride(1)[26].
        let mut fmt = (self.swizzle as u32 & 0x0FFF)
            | ((self.format as u32) << 12)
            | (2 << 21) // LINEAR
            | (2 << 24) // 2D
            | (1 << 26); // manual_stride
        if self.srgb {
            fmt |= 1 << 20;
        }
        put_u32(&mut b, 0x08, fmt);
        put_u32(&mut b, 0x0C, swizzle::RGBA as u32);
        put_u64(&mut b, 0x20, self.payload_va);
        put_u32(&mut b, 0x28, self.row_stride);
        put_u32(&mut b, 0x2C, 0);
        b
    }
}

/// Texture wrap mode for [`Sampler`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum WrapMode {
    Repeat = 0x8,
    ClampToEdge = 0x9,
    ClampToBorder = 0xB,
    MirroredRepeat = 0xC,
}

/// Texture filter mode for [`Sampler`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterMode {
    Nearest,
    Linear,
}

/// 32-byte Midgard Sampler Descriptor (`struct mali_sampler_descriptor`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sampler {
    pub filter: FilterMode,
    pub wrap_s: WrapMode,
    pub wrap_t: WrapMode,
    pub normalized_coords: bool,
    pub lod_bias: i16,
    pub min_lod: i16,
    pub max_lod: i16,
    pub border_color: [f32; 4],
}

impl Sampler {
    pub const SIZE: usize = 32;

    pub const fn new(filter: FilterMode, wrap_s: WrapMode, wrap_t: WrapMode) -> Self {
        Self {
            filter,
            wrap_s,
            wrap_t,
            normalized_coords: true,
            lod_bias: 0,
            min_lod: 0,
            max_lod: 0,
            border_color: [0.0; 4],
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        let mut filter_mode: u16 = match self.filter {
            FilterMode::Nearest => 0x0001 | 0x0004, // min=nearest, mag=nearest
            FilterMode::Linear => 0x0000,           // min=linear, mag=linear
        };
        if self.normalized_coords {
            filter_mode |= 1 << 8; // MALI_SAMP_NORM_COORDS
        }
        put_u16(&mut b, 0x00, filter_mode);
        put_u16(&mut b, 0x02, self.lod_bias as u16);
        put_u16(&mut b, 0x04, self.min_lod as u16);
        put_u16(&mut b, 0x06, self.max_lod as u16);
        let wrap = (self.wrap_s as u32 & 0xF)
            | ((self.wrap_t as u32 & 0xF) << 4)
            | ((WrapMode::ClampToEdge as u32 & 0xF) << 8);
        put_u32(&mut b, 0x08, wrap);
        for (i, &c) in self.border_color.iter().enumerate() {
            put_u32(&mut b, 0x10 + i * 4, c.to_bits());
        }
        b
    }
}

/// Encode an 8-byte Midgard Uniform Buffer descriptor (`u64`):
/// bits `[63:8]` = 256-byte aligned base GPU VA, bits `[7:0]` = number of 16-byte vec4 entries.
#[inline]
pub const fn encode_ubo_entry(base_va: u64, size_bytes: usize) -> u64 {
    if size_bytes == 0 {
        return 0;
    }
    let raw = (size_bytes + 15) / 16;
    let vec4s = if raw > 255 { 255 } else { raw } as u64;
    (base_va & !0xFF) | vec4s
}

// Compile-time descriptor size assertions.
const _: () = {
    assert!(JobHeader::SIZE == 32);
    assert!(WriteValueJob::SIZE == 64);
    assert!(FragmentJob::SIZE == 64);
    assert!(MidgardTiler::SIZE == 64);
    assert!(Mfbd::SIZE == 128);
    assert!(MfbdColorTarget::SIZE == 64);
    assert!(VertexTilerPrefix::SIZE == 32);
    assert!(DrawPayload::SIZE == 128);
    assert!(VertexTilerJob::SIZE == 192);
    assert!(BlendDescriptor::SIZE == 16);
    assert!(RendererStateDescriptor::SIZE == 64);
    assert!(AttributeBuffer::SIZE == 16);
    assert!(AttributeMeta::SIZE == 8);
    assert!(Viewport::SIZE == 32);
    assert!(Texture2d::SIZE == 48);
    assert!(Sampler::SIZE == 32);
};

#[inline]
fn put_u16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}
#[inline]
fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
#[inline]
fn put_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}
#[inline]
fn get_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
#[inline]
fn get_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
#[inline]
fn get_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}
