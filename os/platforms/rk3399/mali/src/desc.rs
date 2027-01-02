//! Job and resource descriptors of the Mali-T860 (Midgard v5, r2p0), written from
//! `docs/hw-specs/rk3399-mali-t860-midgard.md` ("the spec" below) sections 4 and 5. The evidence
//! for each field is the tag the spec gives it.
//!
//! Every structure serializes to a little-endian byte array of a size asserted at compile time,
//! without assumptions about host alignment.

/// Alignment of job descriptors (spec section 4), also used for every other descriptor.
pub const DESC_ALIGN: usize = 64;

/// Alignment this driver gives uniform buffers; an entry itself only needs 16 bytes (spec section 5.4).
pub const UBO_ALIGN: usize = 256;

/// 12-bit channel swizzles, 3 bits per output channel, red first (spec section 5.6).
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

/// Attribute, varying and texel formats: `(type << 5) | ((channels - 1) << 3) | size` (spec
/// section 5.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MaliFormat {
    R8Unorm = 163,    // 0xA3
    Rg8Unorm = 171,   // 0xAB
    Rgba8Unorm = 187, // 0xBB
    R32Uint = 133,    // 0x85
    Rg32Uint = 141,   // 0x8D
    Rgba32Uint = 157, // 0x9D
    R16F = 199,       // 0xC7
    Rg16F = 207,      // 0xCF
    Rgb16F = 215,     // 0xD7
    Rgba16F = 223,    // 0xDF
    R32F = 167,       // 0xA7
    Rg32F = 175,      // 0xAF
    Rgb32F = 183,     // 0xB7
    Rgba32F = 191,    // 0xBF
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

    /// Choose the matching 16-bit float vector format for `1..=4` components.
    pub const fn f16_lanes(lanes: u8) -> Self {
        match lanes {
            1 => Self::R16F,
            2 => Self::Rg16F,
            3 => Self::Rgb16F,
            _ => Self::Rgba16F,
        }
    }

    /// Choose the matching 16-bit or 32-bit float vector format for `1..=4` components.
    pub const fn lanes_for(lanes: u8, is_f16: bool) -> Self {
        if is_f16 {
            Self::f16_lanes(lanes)
        } else {
            Self::f32_lanes(lanes)
        }
    }
}

/// Job type, bits `[7:1]` of the header's flags (spec section 4.1).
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

/// Job header, 32 bytes (spec section 4.1).
///
/// - `0x00` status and `0x04` first incomplete task, written by the GPU; `0x08` fault address
/// - `0x10` flags: bit 0 64-bit descriptor, `[7:1]` job type, bit 8 barrier, bit 9 invalidate
///   cache, bit 11 suppress prefetch, bit 12 enable texture pipeline
/// - `0x12` job index, `0x14` and `0x16` the jobs to wait for, `0x18` next job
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
            f |= 1 << 11;
        }
        if self.enable_texture_mapper {
            f |= 1 << 12;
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
            suppress_prefetch: flags & (1 << 11) != 0,
            enable_texture_mapper: flags & (1 << 12) != 0,
            job_index: get_u16(b, 0x12),
            dep1: get_u16(b, 0x14),
            dep2: get_u16(b, 0x16),
            next_job: get_u64(b, 0x18),
        })
    }
}

/// Kind of a write-value job (spec section 4.2).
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

/// Write-value job, 64 bytes (spec section 4.2).
///
/// [`WriteValueType::Zero`] writes 64 zero bits to `address`: the smallest end-to-end probe of
/// the MMU, the job slots and DMA coherency, without a shader core (spec section 8.1).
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

/// Tags in the low bits of a framebuffer descriptor address (spec section 4.3).
pub const FBD_TAG_SFBD: u64 = 0;
pub const FBD_TAG_MFBD: u64 = 1 << 0;
pub const FBD_TAG_HAS_ZS_CRC_EXT: u64 = 1 << 1;

/// Tagged address of a multi-target framebuffer descriptor (spec section 4.3): bit 0 multi-target
/// form, bit 1 depth/stencil extension, `[4:2]` color targets - 1.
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

/// Tile coordinate of a fragment job, in 16x16-pixel tiles (spec section 4.3).
#[inline]
pub const fn pack_tile_coord(tile_x: u16, tile_y: u16) -> u32 {
    ((tile_x as u32) & 0x0FFF) | (((tile_y as u32) & 0x0FFF) << 16)
}

/// Fragment job, 64 bytes (spec section 4.3).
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

/// Tiler fields of the framebuffer descriptor, `0x38..0x80` of [`Mfbd`] (spec section 4.6).
///
/// A clear-only pass without geometry uses [`MidgardTiler::disabled`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MidgardTiler {
    pub polygon_list_size: u32,
    pub hierarchy_mask: u16,
    pub flags: u16,
    pub polygon_list: u64,
    pub polygon_list_body: u64,
    pub heap_start: u64,
    pub heap_end: u64,
    /// Hierarchy level weights (8 words fill `0x60..0x80` of `Mfbd`).
    pub weights: [u32; 8],
}

impl MidgardTiler {
    pub const SIZE: usize = 72;
    /// Bin levels of a pass without geometry.
    pub const HIERARCHY_DISABLED: u16 = 0x1000;
    /// Full 8-level hierarchical binning (`0x00FF` = 16, 32, 64, 128, 256, 512, 1024, 2048 px bins)
    /// so UI quads, text glyphs, and scope traces only visit the exact tiles they intersect.
    pub const HIERARCHY_DEFAULT: u16 = 0x00FF;

    /// Bytes of the polygon list body each bin owns before its list grows into the tiler heap.
    pub const BIN_BODY_BYTES: u32 = 512;

    /// Bins of a `(width, height)` framebuffer over every level in `hierarchy_mask`.
    pub const fn bins(width: u32, height: u32, hierarchy_mask: u16) -> u32 {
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
        total_entries
    }

    /// Smallest polygon list body for `(width, height)`: every bin's first block, plus one block
    /// of margin.
    ///
    /// `[PROVISIONAL]` (spec section 4.6): 4844 bins drew with a 4 MiB body and 9749 bins ended in
    /// fault `0x58`. The bins' first blocks pass 4 MiB at 8192 bins.
    pub const fn polygon_list_body_bytes(width: u32, height: u32, hierarchy_mask: u16) -> u32 {
        (Self::bins(width, height, hierarchy_mask) + 1) * Self::BIN_BODY_BYTES
    }

    /// Compute the polygon list header size (bytes) for `(width, height)` with active hierarchy levels.
    pub const fn polygon_list_header_bytes(width: u32, height: u32, hierarchy_mask: u16) -> u32 {
        if hierarchy_mask & Self::HIERARCHY_DISABLED != 0 {
            return 0;
        }
        if hierarchy_mask == 0x0080 {
            // One bin level of 2048 pixels, which no pass uses. The spec's rule would give 4 KiB.
            return 0x800;
        }
        let total_entries = Self::bins(width, height, hierarchy_mask);
        // `8 * bins + 512`, rounded up to 4 KiB (spec section 4.6).
        let raw = total_entries * 8 + 512;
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
            weights: [0; 8],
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

/// Multi-target framebuffer descriptor, 128 bytes (spec section 4.6).
///
/// Immediately followed in memory (at `+0x80`) by `rt_count` × 64-byte [`MfbdColorTarget`] structs
/// (when `has_zs_crc_ext == false`).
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
    /// Bits `[18:0]` at `0x2c`; the meaning is `[UNKNOWN]` (spec section 4.6).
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
    /// Word at `0x04` of this descriptor and of the thread storage descriptor (spec sections 4.5, 4.6).
    pub const SHARED_WORKGROUP_COUNT: u32 = 0x0000_001F;
    /// `0x100` in bits `[31:8]` at `0x30`; the meaning is `[UNKNOWN]` (spec section 4.6).
    pub const MFBD_FLAGS_DEFAULT: u32 = 0x0001_0000;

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

        // Offsets from spec section 4.6. Thread storage, sample positions, shared memory.
        put_u32(&mut b, 0x04, Self::SHARED_WORKGROUP_COUNT);
        put_u64(&mut b, 0x08, self.tls_base);
        put_u64(&mut b, 0x10, self.sample_locations);
        put_u64(&mut b, 0x18, self.wls_base);
        // Size - 1, first pixel, size - 1 again.
        put_u16(&mut b, 0x20, w_m1);
        put_u16(&mut b, 0x22, h_m1);
        put_u16(&mut b, 0x24, self.bound_min_x);
        put_u16(&mut b, 0x26, self.bound_min_y);
        put_u16(&mut b, 0x28, w_m1);
        put_u16(&mut b, 0x2A, h_m1);
        // `[20:19]` targets - 1, `[21]` depth/stencil extension, `[26:24]` targets.
        let rt1 = (self.rt_count.saturating_sub(1) as u32) & 0x3;
        let rt2 = (self.rt_count as u32) & 0x7;
        let mut w11 = (self.color_buffer_alloc_flags & 0x0007_FFFF) | (rt1 << 19) | (rt2 << 24);
        if self.has_zs_crc_ext {
            w11 |= 1 << 21;
        }
        put_u32(&mut b, 0x2C, w11);
        put_u32(&mut b, 0x30, (self.clear_stencil as u32) | Self::MFBD_FLAGS_DEFAULT);
        put_u32(&mut b, 0x34, self.clear_depth.to_bits());
        b[0x38..0x80].copy_from_slice(&self.tiler.to_bytes());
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
    /// Word at `0x04` of a color target (spec section 4.6): `[2:0]` = 1 write back, `[4:3]`
    /// channels - 1, `[8:5]` = 0 for 8 bits per channel, `[11:10]` = 2 linear, `[27:16]` channel
    /// swizzle, bit 31 write clean tiles too.
    ///
    /// BGRA with a clear is `0x860a_0819`.
    pub const fn encode_rt_format(self, write_clean_pixels: bool) -> u32 {
        let swiz = match self {
            Self::Bgra8888Linear => swizzle::BGRA as u32,
            Self::Xrgb8888Linear => swizzle::BGR1 as u32,
            Self::Rgba8888Linear => swizzle::RGBA as u32,
        };
        let mut word = 1u32 | (3u32 << 3) | (2u32 << 10) | (swiz << 16);
        if write_clean_pixels {
            word |= 1u32 << 31;
        }
        word
    }
}

/// Pack float RGBA (`0.0..=1.0`) into unorm8 RGBA (`R` in low byte, `A` in high byte)
/// for the clear color words of a color target.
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

/// Color target, 64 bytes, following the framebuffer descriptor at `+0x80` (spec section 4.6).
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
    /// Word at `0x00`; the meaning is `[UNKNOWN]` (spec section 4.6).
    pub const DEFAULT_FLAGS: u32 = 0x0400_0000;

    pub fn new_linear(
        framebuffer: u64,
        stride_bytes: u32,
        format: ColorTargetFormat,
        clear_rgba: Option<[f32; 4]>,
    ) -> Self {
        // The clear color is packed in the target's memory channel order (spec section 4.6).
        let (clear_enable, clear_word) = match clear_rgba {
            Some([r, g, b, a]) => {
                let swizzled = match format {
                    ColorTargetFormat::Bgra8888Linear => [b, g, r, a],
                    ColorTargetFormat::Xrgb8888Linear => [b, g, r, 1.0],
                    ColorTargetFormat::Rgba8888Linear => [r, g, b, a],
                };
                (true, pack_clear_rgba8(swizzled))
            }
            None => (false, 0),
        };
        Self {
            flags: Self::DEFAULT_FLAGS,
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
        // Offsets from spec section 4.6. The row stride is a multiple of 16 bytes.
        let mut b = [0u8; Self::SIZE];
        put_u32(&mut b, 0x00, self.flags);
        put_u32(&mut b, 0x04, self.format.encode_rt_format(self.write_clean_pixels));
        put_u64(&mut b, 0x20, self.framebuffer);
        put_u32(&mut b, 0x28, self.framebuffer_stride & !0xF);
        put_u32(&mut b, 0x2C, self.surface_stride);
        for (i, &w) in self.clear_color.iter().enumerate() {
            put_u32(&mut b, 0x30 + i * 4, w);
        }
        b
    }
}

/// Primitive, bits `[3:0]` at job offset `0x28` (spec section 4.4).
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

/// Index type, bits `[10:8]` at job offset `0x28` (spec section 4.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IndexType {
    None = 0,
    Uint8 = 1,
    Uint16 = 2,
    Uint32 = 3,
}

/// Invocation words of a vertex or tiler job, `0x20` and `0x24` (spec section 4.4), and the task
/// split of a vertex job.
///
/// The count is `(vertices - 1) | ((instances - 1) << s)`. The second word holds `s` in
/// `[27:22]`, or 32 for a single instance, and 2 in `[31:28]`.
pub fn pack_invocations(vertex_count: u32, instance_count: u32) -> (u32, u32, u32) {
    let v = vertex_count.max(1);
    let inst = instance_count.max(1);
    let v_bits = u32::from(instance_shift(v));
    let split = if inst <= 1 { 32 } else { v_bits };

    let invocation_count = (v - 1) | ((inst - 1) << v_bits);
    let invocation_shifts = (split << 22) | (2 << 28);
    (invocation_count, invocation_shifts, 5u32)
}

/// One shared power-of-two instance stride for invocation IDs, draw payloads,
/// attribute modulus/divisor, and varying allocations. Only the low vertex
/// bits have holes for a non-power-of-two mesh.
pub fn instance_shift(vertex_count: u32) -> u8 {
    (32 - vertex_count.saturating_sub(1).leading_zeros()).min(31) as u8
}

/// Invocation and primitive words of a vertex or tiler job, `0x20..0x40` (spec section 4.4).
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
        let (inv_count, inv_shifts, _task_split) =
            pack_invocations(self.vertex_count, self.instance_count);
        put_u32(&mut b, 0x00, inv_count);
        put_u32(&mut b, 0x04, inv_shifts);
        if self.draw_mode == DrawMode::None {
            // Vertex job: no primitive, task split 5.
            put_u32(&mut b, 0x08, 5u32 << 26);
        } else {
            // Tiler job: primitive, index type, task split 6.
            let task_split = 6u32;
            let draw_word = (self.draw_mode as u32 & 0xF)
                | ((self.index_type as u32 & 0x7) << 8)
                | ((task_split & 0x3F) << 26);
            put_u32(&mut b, 0x08, draw_word);
            put_u32(&mut b, 0x0C, self.offset_bias_correction as u32);
            put_u32(&mut b, 0x10, 0);
            put_u32(&mut b, 0x14, self.index_count.saturating_sub(1));
            put_u32(&mut b, 0x18, self.base_vertex_offset as u32);
            put_u32(&mut b, 0x1C, 0);
        }
        b
    }
}

/// Draw flags and resource addresses of a vertex or tiler job, `0x40..0xc0` (spec section 4.4).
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
    /// Tiler job: tagged framebuffer address. Vertex job: thread storage descriptor (spec section 4.5).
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

    // Draw flags (spec section 4.4). The first three are always set. An instanced draw adds its
    // shift in `[20:16]` and `[28:24]`.
    pub const GL_FOUR_COMPONENTS_PER_VERTEX: u32 = 1 << 0;
    pub const GL_DRAW_DESCRIPTOR_IS_64B: u32 = 1 << 1;
    pub const GL_TEXTURE_DESCRIPTOR_IS_64B: u32 = 1 << 2;
    pub const GL_FRONT_FACE_CCW: u32 = 1 << 5;
    pub const GL_CULL_FRONT: u32 = 1 << 6;
    pub const GL_CULL_BACK: u32 = 1 << 7;
    pub const GL_VERTEX_64B: u32 =
        Self::GL_DRAW_DESCRIPTOR_IS_64B | Self::GL_TEXTURE_DESCRIPTOR_IS_64B;
    pub const GL_POSITION_VARYING: u32 =
        Self::GL_FOUR_COMPONENTS_PER_VERTEX | Self::GL_DRAW_DESCRIPTOR_IS_64B | Self::GL_TEXTURE_DESCRIPTOR_IS_64B;

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        // Job offsets of spec section 4.4, less 0x40. A tiler job reads its varyings through the
        // attribute addresses.
        let mut b = [0u8; Self::SIZE];
        put_u32(&mut b, 0x00, self.gl_enables);
        put_u32(&mut b, 0x04, self.draw_start);
        put_u64(&mut b, 0x08, 0);
        put_u64(&mut b, 0x10, self.position_varying);
        put_u64(&mut b, 0x18, self.uniform_buffers);
        put_u64(&mut b, 0x20, self.textures);
        put_u64(&mut b, 0x28, self.samplers);
        put_u64(&mut b, 0x30, self.uniforms);
        put_u64(&mut b, 0x38, self.shader_rsd);
        put_u64(&mut b, 0x40, self.attributes);
        put_u64(&mut b, 0x48, self.attribute_meta);
        put_u64(&mut b, 0x50, self.varyings);
        put_u64(&mut b, 0x58, self.varying_meta);
        put_u64(&mut b, 0x60, self.viewport);
        put_u64(&mut b, 0x68, self.occlusion_query);
        put_u64(&mut b, 0x70, self.fbd);
        put_u64(&mut b, 0x78, self.primitive_size.to_bits() as u64);
        b
    }
}

/// Vertex or tiler job, 192 bytes (spec section 4.4).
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
        // The index buffer address lies among the primitive words.
        put_u64(&mut b, 0x38, self.payload.index_array);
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

/// Fixed-function blend of one color target, 16 bytes (spec section 5.5).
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

    /// Equation word (spec section 5.5): `[11:0]` RGB, `[23:12]` alpha, `[31:28]` channel write
    /// mask. The four words are taken whole: the field split inside a half is `[PROVISIONAL]`.
    pub const fn equation_word(&self) -> u32 {
        let mask = ((self.color_write_mask as u32) & 0x0F) << 28;
        let modes = match self.mode {
            BlendMode::Opaque => 0x0012_2122,
            BlendMode::PremultipliedAlpha => 0x00D3_2D32,
            BlendMode::StraightAlpha => 0x00D3_2503,
            BlendMode::Additive => 0x0093_2932,
        };
        modes | mask
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        // `0x00` flags, `0x08` equation, `0x0c` constant (spec section 5.5).
        let mut b = [0u8; Self::SIZE];
        let mut flags = 0x0200u32; // fixed function
        if self.mode != BlendMode::Opaque {
            flags |= 0x0001u32; // read the destination
        }
        put_u32(&mut b, 0x00, flags);
        put_u32(&mut b, 0x04, 0);
        put_u32(&mut b, 0x08, self.equation_word());
        put_u32(&mut b, 0x0C, self.constant_alpha.to_bits());
        b
    }
}

/// Per-draw fixed function state. The tiler consumes the face flags while
/// the fragment renderer consumes depth and coverage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RasterState {
    pub front_ccw: bool,
    pub cull_front: bool,
    pub cull_back: bool,
    pub depth_compare: u8,
    pub depth_bias: [f32; 3],
    pub sample_mask: u16,
    pub color_mask: u8,
}

impl Default for RasterState {
    fn default() -> Self {
        Self {
            front_ccw: false,
            cull_front: false,
            cull_back: false,
            depth_compare: 7,
            depth_bias: [0.0; 3],
            sample_mask: u16::MAX,
            color_mask: 0xf,
        }
    }
}

impl RasterState {
    pub fn face_flags(self) -> u32 {
        u32::from(self.front_ccw) * DrawPayload::GL_FRONT_FACE_CCW
            | u32::from(self.cull_front) * DrawPayload::GL_CULL_FRONT
            | u32::from(self.cull_back) * DrawPayload::GL_CULL_BACK
    }
}

/// Renderer state, 64 bytes, and the blend of the first color target (spec section 5.5).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RendererStateDescriptor {
    /// 16-byte aligned shader binary GPU VA (without tag bits).
    pub shader_code_va: u64,
    /// First Midgard bundle tag (`0x3=TEX, 0x5=LDST, 0x8..0xF=ALU`), OR'd into bits `[3:0]`.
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
    pub is_fragment: bool,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
    pub blend: BlendDescriptor,
}

impl RendererStateDescriptor {
    pub const SIZE: usize = 80;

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
            is_fragment: false,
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
        self.with_raster_state(RasterState::default())
    }

    pub fn with_raster_state(&self, raster: RasterState) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        put_u64(&mut b, 0x00, self.tagged_shader_ptr());
        put_u16(&mut b, 0x08, self.sampler_count);
        put_u16(&mut b, 0x0A, self.texture_count);
        put_u16(&mut b, 0x0C, self.attribute_count);
        put_u16(&mut b, 0x0E, self.varying_count);

        // `0x10` (spec section 5.5; the fragment properties in `docs/hw-specs/rigol-dho900.md`
        // section 4): `[7:0]` uniform buffers, `[9:8]` depth source, `[15:10]` fragment
        // properties, `[20:16]` work registers, `[25:21]` push uniform registers.
        let mut flags_lo = (self.uniform_buffer_count as u32) & 0xFF;
        if self.is_fragment {
            if self.uses_discard {
                // Bit 14, not 12, whatever the depth compare: depth lives only in the tile buffer
                // and no depth/stencil buffer is ever attached to the framebuffer descriptor.
                flags_lo |= 1 << 14; // Shader reads tilebuffer
            } else {
                flags_lo |= (1 << 10) | (1 << 15); // Force early-z | Forward pixel kill
            }
        }
        let word4 = (flags_lo & 0xFFFF)
            | ((self.work_reg_count.max(1) as u32 & 0x1F) << 16)
            | ((self.uniform_reg_count as u32 & 0x1F) << 21);
        put_u32(&mut b, 0x10, word4);

        // Depth units, slope factor and clamp.
        for (i, value) in raster.depth_bias.iter().enumerate() {
            put_u32(&mut b, 0x14 + i * 4, value.to_bits());
        }
        let depth = u32::from(raster.depth_compare & 7) << 24;
        put_u32(&mut b, 0x20, depth | u32::from(raster.sample_mask));
        // Stencil write masks of both faces, and an alpha test that always passes (7 in `[23:21]`).
        put_u32(&mut b, 0x24, 0x00E0_FFFF);
        // Stencil front and back: read mask in `[15:8]`, compare always (7) in `[18:16]`.
        put_u32(&mut b, 0x28, 0x0007_FF00);
        put_u32(&mut b, 0x2C, 0x0007_FF00);
        let mut blend = self.blend;
        blend.color_write_mask &= raster.color_mask;
        b[0x40..0x50].copy_from_slice(&blend.to_bytes());
        b
    }
}

/// Addressing mode of an [`AttributeBuffer`], bits `[5:0]` (spec section 5.1). `PotDivide` reads
/// record `id >> shift` and `Modulus` record `id % (1 << shift)`; the last two are unused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum AttrBufferMode {
    Disabled = 0,
    Linear = 1,
    PotDivide = 2,
    Modulus = 3,
    NpotDivide = 4,
    Linear3d = 5,
}

/// Attribute or varying buffer, 16 bytes (spec section 5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttributeBuffer {
    /// 64-byte aligned GPU VA of vertex/instance/varying data.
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

    /// Per-vertex buffer wrapped modulo `1 << shift` across instances (`id % (1 << shift)`).
    pub const fn modulus(elements: u64, stride: u32, size: u32, shift: u8) -> Self {
        Self {
            elements,
            mode: AttrBufferMode::Modulus,
            shift,
            extra_flags: 0,
            stride,
            size,
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        // `[5:0]` mode, `[55:6]` address, `[60:56]` shift, `[63:61]` extra flags.
        let ptr_word = (self.elements & 0x00FF_FFFF_FFFF_FFC0)
            | (self.mode as u64 & 0x3F)
            | (((self.shift as u64) & 0x1F) << 56)
            | (((self.extra_flags as u64) & 0x7) << 61);
        put_u64(&mut b, 0x00, ptr_word);
        put_u32(&mut b, 0x08, self.stride);
        put_u32(&mut b, 0x0C, self.size);
        b
    }
}

/// Attribute or varying descriptor, 8 bytes (spec section 5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttributeMeta {
    pub buffer_index: u8,
    pub swizzle: u16,
    pub format: u8,
    pub offset: u32,
}

impl AttributeMeta {
    pub const SIZE: usize = 8;

    pub const fn new(buffer_index: u8, format: MaliFormat, swizzle: u16, offset: u32) -> Self {
        Self::with_raw_format(buffer_index, format as u8, swizzle, offset)
    }

    /// Build a descriptor using the hardware format byte, including formats absent from `MaliFormat`.
    pub const fn with_raw_format(buffer_index: u8, format: u8, swizzle: u16, offset: u32) -> Self {
        Self {
            buffer_index,
            swizzle,
            format,
            offset,
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        // `[8:0]` buffer index, `[9]` offset is used, `[21:10]` swizzle, `[29:22]` format.
        let w0 = (self.buffer_index as u32 & 0x1FF)
            | (1 << 9)
            | (((self.swizzle as u32) & 0x0FFF) << 10)
            | ((self.format as u32) << 22);
        put_u32(&mut b, 0x00, w0);
        put_u32(&mut b, 0x04, self.offset);
        b
    }
}

/// Viewport and scissor, 32 bytes; the scissor maxima are inclusive (spec section 5.3).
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

/// Single-level 2D texture, 48 bytes (spec section 5.7).
/// A tiled descriptor needs the full padded surface size independently
/// of the sampling pitch. Only a calibrated view supplies it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Texture2d {
    pub width: u16,
    pub height: u16,
    pub format: MaliFormat,
    pub swizzle: u16,
    pub srgb: bool,
    pub payload_va: u64,
    pub row_stride: u32,
    pub(crate) tiled_bytes: Option<core::num::NonZeroU32>,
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
            tiled_bytes: None,
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        put_u16(&mut b, 0x00, self.width.saturating_sub(1));
        put_u16(&mut b, 0x02, self.height.saturating_sub(1));
        put_u16(&mut b, 0x04, 0); // depth / sample_count - 1
        put_u16(&mut b, 0x06, 0); // array_size - 1

        // `[11:0]` swizzle, `[19:12]` format, `[20]` sRGB, `[23:22]` dimension, `[27:24]` layout,
        // `[29:28]` kind of address.
        let mut fmt = (self.swizzle as u32 & 0x0FFF)
            | ((self.format as u32) << 12)
            | (2 << 22) // 2D
            | (if self.tiled_bytes.is_some() { 1 } else { 2 } << 24)
            | (3 << 28); // 64-bit address with strides
        if self.srgb {
            fmt |= 1 << 20;
        }
        put_u32(&mut b, 0x08, fmt);
        put_u32(&mut b, 0x0C, 0); // mip levels - 1
        // The view swizzle stays the identity: the format swizzle does the work.
        put_u32(&mut b, 0x10, swizzle::RGBA as u32);
        put_u64(&mut b, 0x20, self.payload_va);
        put_u32(&mut b, 0x28, self.row_stride);
        let surface = self.tiled_bytes.map_or_else(|| self.row_stride.saturating_mul(self.height as u32), |n| n.get());
        put_u32(&mut b, 0x2C, surface);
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

/// Sampler, 32 bytes (spec section 5.8).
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
        // Bits 0 and 1 choose nearest when magnifying and minifying, `[4:3]` = 0 the nearest
        // level, bit 5 normalized coordinates.
        let mut filter_mode: u16 = match self.filter {
            FilterMode::Nearest => 0x0001 | 0x0002, // mag=nearest | min=nearest
            FilterMode::Linear => 0x0000,           // mag=linear | min=linear
        };
        if self.normalized_coords {
            filter_mode |= 1 << 5;
        }
        put_u16(&mut b, 0x00, filter_mode);
        put_u16(&mut b, 0x02, self.lod_bias as u16);
        put_u16(&mut b, 0x04, self.min_lod as u16);
        put_u16(&mut b, 0x06, self.max_lod as u16);
        let wrap = (self.wrap_s as u32 & 0xF)
            | ((self.wrap_t as u32 & 0xF) << 4)
            | ((WrapMode::ClampToEdge as u32 & 0xF) << 8)
            | (1u32 << 15); // seamless cube
        put_u32(&mut b, 0x08, wrap);
        for (i, &c) in self.border_color.iter().enumerate() {
            put_u32(&mut b, 0x10 + i * 4, c.to_bits());
        }
        b
    }
}

/// Uniform buffer entry (spec section 5.4): `[11:0]` 16-byte units - 1, `[63:12]` address / 16.
/// A buffer beyond the 64 KiB that the field can hold is cut there; an empty one gives 0.
#[inline]
pub const fn encode_ubo_entry(base_va: u64, size_bytes: usize) -> u64 {
    if size_bytes == 0 {
        return 0;
    }
    let raw = size_bytes.div_ceil(16);
    let entries_m1 = if raw > 4096 { 4095 } else { raw - 1 } as u64;
    (((base_va >> 4) & 0x000F_FFFF_FFFF_FFFF) << 12) | (entries_m1 & 0xFFF)
}

// Compile-time descriptor size assertions.
const _: () = {
    assert!(JobHeader::SIZE == 32);
    assert!(WriteValueJob::SIZE == 64);
    assert!(FragmentJob::SIZE == 64);
    assert!(MidgardTiler::SIZE == 72);
    assert!(Mfbd::SIZE == 128);
    assert!(MfbdColorTarget::SIZE == 64);
    assert!(VertexTilerPrefix::SIZE == 32);
    assert!(DrawPayload::SIZE == 128);
    assert!(VertexTilerJob::SIZE == 192);
    assert!(BlendDescriptor::SIZE == 16);
    assert!(RendererStateDescriptor::SIZE == 80);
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
