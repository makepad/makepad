// SPDX-License-Identifier: MIT OR Apache-2.0
//! GB202 SM120 compute, from os/docs/hw/nvidia/gb202-display.md revision 4.
//! The caller owns GPU mappings, DMA visibility, submission and completion.
#![forbid(unsafe_code)]

use crate::pushbuf::{PushBuf, SUBCH_COMPUTE};
use crate::{GpuPtr, NvError};
use makepad_os_nv_sass::QmdKernelDesc;

pub const QMD_WORDS: usize = 96;
pub const QMD_BYTES: usize = 4 * QMD_WORDS;
pub const QMD_STRIDE: usize = QMD_BYTES.next_multiple_of(256);
const QMD_BITS: u32 = QMD_BYTES as u32 * 8;

/// Inclusive (lo, hi) in the little-endian 3072-bit QMDV05_00.
pub type QmdBitRange = (u32, u32);

const fn strided<const N: usize>((lo, hi): QmdBitRange, stride: u32) -> [QmdBitRange; N] {
    let mut ranges = [(0, 0); N];
    let mut i = 0;
    while i < N {
        let offset = i as u32 * stride;
        ranges[i] = (lo + offset, hi + offset);
        i += 1;
    }
    ranges
}

// Keep the constants and the layout check's input in one place.
macro_rules! qmd_fields {
    ($($name:ident = $bits:expr,)* ; $($array:ident[$n:literal] = $ranges:expr,)*) => {
        $(pub const $name: QmdBitRange = $bits;)*
        $(pub const $array: [QmdBitRange; $n] = $ranges;)*
        const FIELDS: &[(&str, &[QmdBitRange])] = &[
            $((stringify!($name), &[$name]),)*
            $((stringify!($array), &$array),)*
        ];
    };
}

qmd_fields! {
    DEPENDENCE_COUNTER = (128, 143),
    QMD_GROUP_ID = (144, 149),
    QMD_TYPE = (151, 153),
    REQUIRE_SCHEDULING_PCAS = (158, 158),

    SASS_VERSION = (448, 455),
    API_VISIBLE_CALL_LIMIT = (456, 456),
    SAMPLER_INDEX = (457, 457),
    QMD_MINOR_VERSION = (464, 467),
    QMD_MAJOR_VERSION = (468, 471),
    INVALIDATE_TEXTURE_HEADER_CACHE = (472, 472),
    INVALIDATE_TEXTURE_SAMPLER_CACHE = (473, 473),
    INVALIDATE_TEXTURE_DATA_CACHE = (474, 474),
    INVALIDATE_SHADER_DATA_CACHE = (475, 475),
    INVALIDATE_SHADER_INSTRUCTION_CACHE = (476, 476),
    INVALIDATE_SHADER_CONSTANT_CACHE = (477, 477),

    RELEASE_SEMAPHORE0_ADDR_LOWER = (480, 511),
    RELEASE_SEMAPHORE0_ADDR_UPPER = (512, 536),
    RELEASE_SEMAPHORE0_PAYLOAD_LOWER = (544, 575),
    RELEASE_SEMAPHORE0_PAYLOAD_UPPER = (576, 607),
    CWD_MEMBAR_TYPE = (624, 625),
    RELEASE_SEMAPHORE1_ADDR_LOWER = (768, 799),
    RELEASE_SEMAPHORE1_ADDR_UPPER = (800, 824),
    RELEASE_SEMAPHORE1_PAYLOAD_LOWER = (832, 863),
    RELEASE_SEMAPHORE1_PAYLOAD_UPPER = (864, 895),
    RELEASE_SEMAPHORE2_ADDR_LOWER = (896, 927),
    RELEASE_SEMAPHORE2_ADDR_UPPER = (928, 952),
    RELEASE_SEMAPHORE2_PAYLOAD_LOWER = (960, 991),
    RELEASE_SEMAPHORE2_PAYLOAD_UPPER = (992, 1023),

    PROGRAM_ADDRESS_LOWER_SHIFTED4 = (1024, 1055),
    PROGRAM_ADDRESS_UPPER_SHIFTED4 = (1056, 1076),
    PROGRAM_PREFETCH_SIZE = (1077, 1085),
    PROGRAM_PREFETCH_TYPE = (1086, 1087),
    CTA_THREAD_DIMENSION0 = (1088, 1103),
    CTA_THREAD_DIMENSION1 = (1104, 1119),
    CTA_THREAD_DIMENSION2 = (1120, 1127),
    REGISTER_COUNT = (1128, 1136),
    BARRIER_COUNT = (1137, 1141),
    SHARED_MEMORY_SIZE_SHIFTED7 = (1152, 1162),
    MIN_SM_CONFIG_SHARED_MEM_SIZE = (1163, 1168),
    MAX_SM_CONFIG_SHARED_MEM_SIZE = (1169, 1174),
    TARGET_SM_CONFIG_SHARED_MEM_SIZE = (1175, 1180),
    SHADER_LOCAL_MEMORY_LOW_SIZE_SHIFTED4 = (1184, 1199),
    SHADER_LOCAL_MEMORY_HIGH_SIZE_SHIFTED4 = (1200, 1215),
    GRID_WIDTH = (1248, 1279),
    GRID_HEIGHT = (1280, 1295),
    GRID_DEPTH = (1312, 1327),
    PROGRAM_PREFETCH_ADDR_LOWER_SHIFTED = (1888, 1919),
    PROGRAM_PREFETCH_ADDR_UPPER_SHIFTED = (1920, 1936),
    OUTER_PUT = (3008, 3038),
    OUTER_OVERFLOW = (3039, 3039),
    OUTER_GET = (3040, 3070),
    OUTER_STICKY_OVERFLOW = (3071, 3071),
    ;
    RELEASE_ENABLE[3] = strided((288, 288), 16),
    RELEASE_STRUCTURE_SIZE[3] = strided((289, 290), 16),
    RELEASE_MEMBAR_TYPE[3] = strided((291, 291), 16),
    RELEASE_REDUCTION_ENABLE[3] = strided((292, 292), 16),
    RELEASE_PAYLOAD64B[3] = strided((300, 300), 16),
    CONSTANT_BUFFER_ADDR_LOWER_SHIFTED6[8] = strided((1344, 1375), 64),
    CONSTANT_BUFFER_ADDR_UPPER_SHIFTED6[8] = strided((1376, 1394), 64),
    CONSTANT_BUFFER_SIZE_SHIFTED4[8] = strided((1395, 1407), 64),
    CONSTANT_BUFFER_VALID[8] = strided((1856, 1856), 4),
    CONSTANT_BUFFER_INVALIDATE[8] = strided((1859, 1859), 4),
}

fn field_mask(lo: u32, hi: u32) -> Result<u64, NvError> {
    if lo > hi || hi >= QMD_BITS || hi - lo >= 64 {
        return Err(NvError::InvalidArg("invalid GB202 QMD bit range"));
    }
    Ok(u64::MAX >> (63 - (hi - lo)))
}

/// Inspect all scalar fields and every indexed slot, including unused releases and banks.
pub fn layout_error() -> Option<String> {
    let mut used = [0u32; QMD_WORDS];
    for &(name, ranges) in FIELDS {
        for &(lo, hi) in ranges {
            if field_mask(lo, hi).is_err() {
                return Some(format!("{name} [{lo}, {hi}] outside the QMD or wider than 64 bits"));
            }
            for bit in lo..=hi {
                let word = &mut used[(bit / 32) as usize];
                let mask = 1 << (bit % 32);
                if *word & mask != 0 {
                    return Some(format!("{name} overlaps another QMD field at bit {bit}"));
                }
                *word |= mask;
            }
        }
    }
    None
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheInvalidation {
    pub texture_header: bool,
    pub texture_sampler: bool,
    pub texture_data: bool,
    pub shader_data: bool,
    pub shader_instruction: bool,
    pub shader_constant: bool,
}

/// [PROVISIONAL] Silicon validation is still needed for the QMD_TYPE and
/// SASS_VERSION values and the three SM_CONFIG_SHARED_MEM_SIZE indices.
/// Supply raw encodings explicitly. The field positions are known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sm120Options {
    pub qmd_type: u8,
    pub sass_version: u8,
    pub min_shared_config: u8,
    pub max_shared_config: u8,
    pub target_shared_config: u8,
    pub require_scheduling_pcas: bool,
    pub invalidate: CacheInvalidation,
}

impl Sm120Options {
    /// GB202 SM120 defaults from `nvidia.gb202-compute-3d` r1 Section 2.2:
    /// `QMD_TYPE = 2 (GRID_CTA)`, `SASS_VERSION = 0`, SMEM carveout
    /// `hw_code = (kB / 4) + 1` (`1` = 0 KiB, `26` = 100 KiB SM120 max).
    pub fn gb202_defaults(shared_bytes_total: u32) -> Self {
        let target_kb = match shared_bytes_total {
            0 => 0,
            1..=8192 => 8,
            8193..=16384 => 16,
            16385..=32768 => 32,
            32769..=65536 => 64,
            _ => 100,
        };
        let target_code = (target_kb / 4 + 1) as u8;
        Self {
            qmd_type: 2,
            sass_version: 0,
            min_shared_config: target_code,
            max_shared_config: 26,
            target_shared_config: target_code,
            require_scheduling_pcas: false,
            invalidate: CacheInvalidation {
                texture_header: false,
                texture_sampler: false,
                texture_data: false,
                shader_data: true,
                shader_instruction: true,
                shader_constant: true,
            },
        }
    }
}

/// A 384-byte wire image. Rust rounds the host stride to 512 bytes for
/// 256-byte alignment. Transfer only the words or the result of `to_bytes`.
#[repr(C, align(256))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gb202QmdV5 {
    pub words: [u32; QMD_WORDS],
}

impl Default for Gb202QmdV5 {
    fn default() -> Self {
        Self { words: [0; QMD_WORDS] }
    }
}

impl Gb202QmdV5 {
    /// A 64-bit field starting partway through a word can span three words.
    /// Check both range and value before changing any of them.
    pub fn set_bits(&mut self, lo: u32, hi: u32, value: u64) -> Result<(), NvError> {
        let mask = field_mask(lo, hi)?;
        if value > mask {
            return Err(NvError::InvalidArg("value exceeds GB202 QMD bit field"));
        }
        let mut mask = u128::from(mask) << (lo % 32);
        let mut value = u128::from(value) << (lo % 32);
        for word in &mut self.words[(lo / 32) as usize..=(hi / 32) as usize] {
            *word = (*word & !(mask as u32)) | value as u32;
            mask >>= 32;
            value >>= 32;
        }
        Ok(())
    }

    pub fn get_bits(&self, lo: u32, hi: u32) -> Result<u64, NvError> {
        let mask = field_mask(lo, hi)?;
        let words = &self.words[(lo / 32) as usize..=(hi / 32) as usize];
        let value = words.iter().rev().fold(0u128, |v, &w| (v << 32) | u128::from(w));
        Ok((value >> (lo % 32)) as u64 & mask)
    }

    pub fn set(&mut self, (lo, hi): QmdBitRange, value: u64) -> Result<(), NvError> {
        self.set_bits(lo, hi, value)
    }

    pub fn get(&self, (lo, hi): QmdBitRange) -> Result<u64, NvError> {
        self.get_bits(lo, hi)
    }

    pub fn to_bytes(&self) -> [u8; QMD_BYTES] {
        let mut bytes = [0; QMD_BYTES];
        for (dst, word) in bytes.chunks_exact_mut(4).zip(&self.words) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    pub fn from_bytes(bytes: &[u8; QMD_BYTES]) -> Self {
        let words = core::array::from_fn(|i| {
            let at = 4 * i;
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        });
        Self { words }
    }

    /// The compiler includes the reserved shared window and registers. Local
    /// storage occupies LOW. The HIGH window and prefetch size default to zero.
    /// Reserve a four-word release record for the optional 64-bit payload.
    pub fn from_desc(
        program_va: GpuPtr,
        desc: &QmdKernelDesc,
        grid: [u32; 3],
        cbuf0_va: GpuPtr,
        cbuf0_size: u32,
        inline_release_sem: Option<(GpuPtr, u64)>,
        options: Sm120Options,
    ) -> Result<Self, NvError> {
        let wg = desc.workgroup;
        if grid.contains(&0) || grid[1] > 0xffff || grid[2] > 0xffff {
            return Err(NvError::InvalidArg("GB202 grid requires nonzero 32/16/16-bit dimensions"));
        }
        if wg.contains(&0) || wg[0] > 0xffff || wg[1] > 0xffff || wg[2] > 0xff
            || wg.iter().map(|&w| u64::from(w)).product::<u64>() > 1024
        {
            return Err(NvError::InvalidArg("GB202 CTA requires 16/16/8-bit dimensions and 1..=1024 threads"));
        }
        if desc.reg_count == 0 || desc.barrier_count > 31 {
            return Err(NvError::InvalidArg("invalid GB202 register or barrier count"));
        }
        if desc.shared_bytes_total % 128 != 0 || desc.local_mem_bytes % 16 != 0 {
            return Err(NvError::InvalidArg("unaligned GB202 shared or local memory size"));
        }
        if program_va.0 % 256 != 0 || program_va.0 >> 57 != 0
            || program_va.0 + u64::from(desc.code_bytes_len) > 1 << 57
        {
            return Err(NvError::InvalidArg("GB202 program must be 256-byte aligned within 57 bits"));
        }
        if cbuf0_va.0 % 64 != 0 || cbuf0_va.0 >> 57 != 0 || cbuf0_va.0 + u64::from(cbuf0_size) > 1 << 57
            || cbuf0_size % 16 != 0 || cbuf0_size > 0x1_fff0 || cbuf0_size < desc.cbuf0_size
        {
            return Err(NvError::InvalidArg("unaligned, out of range or undersized GB202 constant bank 0"));
        }
        let mut q = Self::default();
        q.set(QMD_TYPE, u64::from(options.qmd_type))?;
        q.set(REQUIRE_SCHEDULING_PCAS, u64::from(options.require_scheduling_pcas))?;
        q.set(SASS_VERSION, u64::from(options.sass_version))?;
        q.set(QMD_MINOR_VERSION, 0)?;
        q.set(QMD_MAJOR_VERSION, 5)?;
        let inv = options.invalidate;
        q.set(INVALIDATE_TEXTURE_HEADER_CACHE, u64::from(inv.texture_header))?;
        q.set(INVALIDATE_TEXTURE_SAMPLER_CACHE, u64::from(inv.texture_sampler))?;
        q.set(INVALIDATE_TEXTURE_DATA_CACHE, u64::from(inv.texture_data))?;
        q.set(INVALIDATE_SHADER_DATA_CACHE, u64::from(inv.shader_data))?;
        q.set(INVALIDATE_SHADER_INSTRUCTION_CACHE, u64::from(inv.shader_instruction))?;
        q.set(INVALIDATE_SHADER_CONSTANT_CACHE, u64::from(inv.shader_constant))?;

        // Adjacent lower and upper fields form one checked value after the unit shift.
        q.set_bits(PROGRAM_ADDRESS_LOWER_SHIFTED4.0, PROGRAM_ADDRESS_UPPER_SHIFTED4.1, program_va.0 >> 4)?;
        q.set_bits(PROGRAM_PREFETCH_ADDR_LOWER_SHIFTED.0, PROGRAM_PREFETCH_ADDR_UPPER_SHIFTED.1, program_va.0 >> 8)?;
        q.set(CTA_THREAD_DIMENSION0, u64::from(wg[0]))?;
        q.set(CTA_THREAD_DIMENSION1, u64::from(wg[1]))?;
        q.set(CTA_THREAD_DIMENSION2, u64::from(wg[2]))?;
        q.set(REGISTER_COUNT, u64::from(desc.reg_count))?;
        q.set(BARRIER_COUNT, u64::from(desc.barrier_count))?;
        q.set(SHARED_MEMORY_SIZE_SHIFTED7, u64::from(desc.shared_bytes_total >> 7))?;
        q.set(MIN_SM_CONFIG_SHARED_MEM_SIZE, u64::from(options.min_shared_config))?;
        q.set(MAX_SM_CONFIG_SHARED_MEM_SIZE, u64::from(options.max_shared_config))?;
        q.set(TARGET_SM_CONFIG_SHARED_MEM_SIZE, u64::from(options.target_shared_config))?;
        q.set(SHADER_LOCAL_MEMORY_LOW_SIZE_SHIFTED4, u64::from(desc.local_mem_bytes >> 4))?;
        q.set(GRID_WIDTH, u64::from(grid[0]))?;
        q.set(GRID_HEIGHT, u64::from(grid[1]))?;
        q.set(GRID_DEPTH, u64::from(grid[2]))?;
        q.set_bits(CONSTANT_BUFFER_ADDR_LOWER_SHIFTED6[0].0, CONSTANT_BUFFER_ADDR_UPPER_SHIFTED6[0].1, cbuf0_va.0 >> 6)?;
        q.set(CONSTANT_BUFFER_SIZE_SHIFTED4[0], u64::from(cbuf0_size >> 4))?;
        q.set(CONSTANT_BUFFER_VALID[0], 1)?;
        if let Some((sem, payload)) = inline_release_sem {
            if sem.0 % 8 != 0 || sem.0 >> 57 != 0 || sem.0 + 16 > 1 << 57 {
                return Err(NvError::InvalidArg("GB202 release record must be 8-byte aligned within 57 bits"));
            }
            q.set(RELEASE_ENABLE[0], 1)?;
            q.set(RELEASE_STRUCTURE_SIZE[0], 0)?;
            q.set(RELEASE_PAYLOAD64B[0], 1)?;
            q.set_bits(RELEASE_SEMAPHORE0_ADDR_LOWER.0, RELEASE_SEMAPHORE0_ADDR_UPPER.1, sem.0)?;
            q.set_bits(RELEASE_SEMAPHORE0_PAYLOAD_LOWER.0, RELEASE_SEMAPHORE0_PAYLOAD_UPPER.1, payload)?;
        }
        Ok(q)
    }

    /// Build a GB202 SM120 `QMDV05_00` with mandatory hardware group, call limit,
    /// `L1_SYSMEMBAR`, `FE_SYSMEMBAR`, and `CONSTANT_BUFFER_INVALIDATE[0]` set
    /// (`nvidia.gb202-compute-3d` r1 Section 2.2).
    pub fn from_desc_sm120(
        program_va: GpuPtr,
        desc: &QmdKernelDesc,
        grid: [u32; 3],
        cbuf0_va: GpuPtr,
        cbuf0_size: u32,
        inline_release_sem: Option<(GpuPtr, u64)>,
    ) -> Result<Self, NvError> {
        if desc.shared_bytes_total > 100 * 1024 {
            return Err(NvError::InvalidArg("GB202 shared memory exceeds the SM120 carveout"));
        }
        // The compiler reports bytes. The hardware fields count 128 and 16 byte units.
        let mut aligned;
        let desc = if desc.shared_bytes_total % 128 != 0 || desc.local_mem_bytes % 16 != 0 {
            aligned = desc.clone();
            aligned.shared_bytes_total = desc.shared_bytes_total.next_multiple_of(128);
            aligned.local_mem_bytes = desc.local_mem_bytes.checked_next_multiple_of(16)
                .ok_or(NvError::InvalidArg("GB202 local memory size overflow"))?;
            &aligned
        } else { desc };
        let options = Sm120Options::gb202_defaults(desc.shared_bytes_total);
        let mut q = Self::from_desc(program_va, desc, grid, cbuf0_va, cbuf0_size, inline_release_sem, options)?;
        q.set(QMD_GROUP_ID, 0x1f)?;
        q.set(API_VISIBLE_CALL_LIMIT, 1)?;
        q.set(CWD_MEMBAR_TYPE, 1)?; // L1_SYSMEMBAR
        q.set(CONSTANT_BUFFER_INVALIDATE[0], 1)?;
        if inline_release_sem.is_some() {
            q.set(RELEASE_MEMBAR_TYPE[0], 1)?; // FE_SYSMEMBAR
        }
        Ok(q)
    }
}

// NVCEC0 inherits the NVCDC0 compute methods. Offsets are bytes.
pub use crate::regs::BLACKWELL_COMPUTE_B;
pub use crate::pushbuf::{
    NV_SET_OBJECT as SET_OBJECT,
    NVCEC0_SEND_PCAS_A as SEND_PCAS_A,
    NVCEC0_SEND_SIGNALING_PCAS2_B as SEND_SIGNALING_PCAS2_B,
    NVCEC0_SET_SHADER_SHARED_MEMORY_WINDOW_A as SET_SHADER_SHARED_MEMORY_WINDOW_A,
    NVCEC0_SET_SHADER_SHARED_MEMORY_WINDOW_B as SET_SHADER_SHARED_MEMORY_WINDOW_B,
    NVCEC0_SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_A as SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_A,
    NVCEC0_SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_B as SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_B,
    NVCEC0_SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_C as SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_C,
    NVCEC0_SET_SHADER_LOCAL_MEMORY_A as SET_SHADER_LOCAL_MEMORY_A,
    NVCEC0_SET_SHADER_LOCAL_MEMORY_B as SET_SHADER_LOCAL_MEMORY_B,
    NVCEC0_SET_SHADER_LOCAL_MEMORY_WINDOW_A as SET_SHADER_LOCAL_MEMORY_WINDOW_A,
    NVCEC0_SET_SHADER_LOCAL_MEMORY_WINDOW_B as SET_SHADER_LOCAL_MEMORY_WINDOW_B,
};
pub const INVALIDATE_SHADER_CACHES: u32 = 0x021C;
pub const SET_QMD_VERSION: u32 = 0x0288;
pub const INVALIDATE_SKED_CACHES: u32 = 0x0298;
/// FROM in bits 23:0, DELTA in bits 31:24. Signaling uses separate methods.
pub const SEND_PCAS_B: u32 = 0x02B8;
pub const SEND_SIGNALING_PCAS_B: u32 = 0x02BC;
pub const SET_SPA_VERSION: u32 = 0x0310;
pub const SET_INLINE_QMD_ADDRESS_A: u32 = 0x0318;
pub const SET_INLINE_QMD_ADDRESS_B: u32 = 0x031C;
pub const INLINE_384: u32 = 1 << 30;
pub const LOAD_INLINE_QMD_DATA_BASE: u32 = 0x0320;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalMemory {
    pub address: GpuPtr,
    pub size_per_sm: u64,
    pub max_sm_count: u16,
    pub max_plural_tpc_gpc_count: u8,
    pub max_singleton_tpc_gpc_count: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChannelInit {
    /// (current, oldest supported), raw version encodings.
    pub qmd_version: Option<(u16, u16)>,
    /// (major, minor).
    pub spa_version: Option<(u8, u8)>,
    pub shared_window: Option<GpuPtr>,
    pub local_window: Option<GpuPtr>,
    pub local_memory: Option<LocalMemory>,
}

/// Bind the compute class and optionally set up its shader addressing.
pub fn push_channel_init(pb: &mut PushBuf, init: ChannelInit) -> Result<(), NvError> {
    let windows = [
        (SET_SHADER_SHARED_MEMORY_WINDOW_A, init.shared_window),
        (SET_SHADER_LOCAL_MEMORY_WINDOW_A, init.local_window),
    ];
    if windows.iter().any(|(_, va)| va.is_some_and(|p| p.0 >> 49 != 0)) {
        return Err(NvError::InvalidArg("GB202 shader window outside 49 bits"));
    }
    if let Some(mem) = init.local_memory {
        if mem.address.0 >> 57 != 0 || mem.size_per_sm >> 40 != 0 || mem.max_sm_count > 0x1ff {
            return Err(NvError::InvalidArg("GB202 local memory address, size or SM count out of range"));
        }
    }

    pb.set_object(SUBCH_COMPUTE, BLACKWELL_COMPUTE_B);
    if let Some((current, oldest)) = init.qmd_version {
        pb.inc(SUBCH_COMPUTE, SET_QMD_VERSION, &[u32::from(current) | u32::from(oldest) << 16]);
    }
    if let Some((major, minor)) = init.spa_version {
        pb.inc(SUBCH_COMPUTE, SET_SPA_VERSION, &[u32::from(major) << 8 | u32::from(minor)]);
    }
    let hi_lo = |v: u64| [(v >> 32) as u32, v as u32];
    for (method, va) in windows {
        if let Some(base) = va {
            pb.inc(SUBCH_COMPUTE, method, &hi_lo(base.0));
        }
    }
    if let Some(mem) = init.local_memory {
        pb.inc(SUBCH_COMPUTE, SET_SHADER_LOCAL_MEMORY_A, &hi_lo(mem.address.0));
        let [hi, lo] = hi_lo(mem.size_per_sm);
        let counts = u32::from(mem.max_sm_count)
            | u32::from(mem.max_plural_tpc_gpc_count) << 16
            | u32::from(mem.max_singleton_tpc_gpc_count) << 24;
        pb.inc(SUBCH_COMPUTE, SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_A, &[hi, lo, counts]);
    }
    Ok(())
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcasAction {
    Nop = 0,
    Invalidate = 1,
    Schedule = 2,
    InvalidateCopySchedule = 3,
    IncrementPut = 6,
    DecrementDependence = 7,
    Prefetch = 8,
    PrefetchSchedule = 9,
    InvalidatePrefetchCopySchedule = 0xa,
    InvalidatePrefetchCopyForceRequireScheduling = 0xb,
    IncrementDependence = 0xc,
    IncrementCwdRefCounter = 0xd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcasSignal {
    Pcas { invalidate: bool, schedule: bool },
    Pcas2 { action: PcasAction, select: u8, offset_minus_one: u16 },
}

impl PcasSignal {
    fn method(self) -> Result<(u32, u32), NvError> {
        match self {
            Self::Pcas { invalidate, schedule } => {
                Ok((SEND_SIGNALING_PCAS_B, u32::from(invalidate) | u32::from(schedule) << 1))
            }
            Self::Pcas2 { action, select, offset_minus_one } => {
                if select > 0x3f || offset_minus_one > 0x3ff {
                    return Err(NvError::InvalidArg("GB202 PCAS2 select or offset out of range"));
                }
                let word = action as u32 | u32::from(select) << 8 | u32::from(offset_minus_one) << 14;
                Ok((SEND_SIGNALING_PCAS2_B, word))
            }
        }
    }
}

/// Signal a 256-byte-aligned QMD already in GPU memory.
pub fn push_send_pcas(pb: &mut PushBuf, qmd_va: GpuPtr, signal: PcasSignal) -> Result<(), NvError> {
    if qmd_va.0 % 256 != 0 || qmd_va.0 >> 40 != 0 {
        return Err(NvError::InvalidArg("SEND_PCAS_A requires a 256-byte aligned 40-bit address"));
    }
    let (method, data) = signal.method()?;
    pb.inc(SUBCH_COMPUTE, SEND_PCAS_A, &[(qmd_va.0 >> 8) as u32]);
    pb.inc(SUBCH_COMPUTE, method, &[data]);
    Ok(())
}

/// Upload all 96 words and signal directly. The inline address pair carries
/// nine more bits than SEND_PCAS_A.
pub fn push_inline_qmd(
    pb: &mut PushBuf,
    qmd_va: GpuPtr,
    qmd: &Gb202QmdV5,
    signal: PcasSignal,
) -> Result<(), NvError> {
    if qmd_va.0 % 256 != 0 || qmd_va.0 >> 49 != 0 {
        return Err(NvError::InvalidArg("inline QMD requires a 256-byte aligned 49-bit address"));
    }
    let (method, data) = signal.method()?;
    let shifted = qmd_va.0 >> 8;
    let address = [INLINE_384 | (shifted >> 32) as u32, shifted as u32];
    pb.inc(SUBCH_COMPUTE, SET_INLINE_QMD_ADDRESS_A, &address);
    pb.inc(SUBCH_COMPUTE, LOAD_INLINE_QMD_DATA_BASE, &qmd.words);
    pb.inc(SUBCH_COMPUTE, method, &[data]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pushbuf::decode_methods;

    // Distinct test patterns for the raw selectors, without assigning silicon meanings.
    const OPTIONS: Sm120Options = Sm120Options {
        qmd_type: 5,
        sass_version: 0xad,
        min_shared_config: 1,
        max_shared_config: 63,
        target_shared_config: 33,
        require_scheduling_pcas: true,
        invalidate: CacheInvalidation {
            texture_header: true,
            texture_sampler: false,
            texture_data: true,
            shader_data: false,
            shader_instruction: true,
            shader_constant: true,
        },
    };

    #[test]
    fn wire_layout_and_all_field_widths() {
        assert_eq!(layout_error(), None);
        assert_eq!(FIELDS.iter().map(|(_, slots)| slots.len()).sum::<usize>(), 107);
        assert_eq!(core::mem::align_of::<Gb202QmdV5>(), 256);
        assert_eq!(core::mem::size_of::<Gb202QmdV5>(), 512);
        for &(name, slots) in FIELDS {
            for &(lo, hi) in slots {
                let mut q = Gb202QmdV5::default();
                let width = hi - lo + 1;
                let max = (1u64 << width) - 1;
                q.set_bits(lo, hi, max).unwrap();
                assert_eq!(q.get_bits(lo, hi).unwrap(), max, "{name}");
                assert_eq!(q.words.iter().map(|w| w.count_ones()).sum::<u32>(), width, "{name}");
                let before = q;
                assert!(q.set_bits(lo, hi, max + 1).is_err(), "{name}");
                assert_eq!(q, before);
            }
        }
        let mut q = Gb202QmdV5::default();
        for valid in CONSTANT_BUFFER_VALID {
            q.set(valid, 1).unwrap();
        }
        for i in 0..3 {
            q.set(RELEASE_ENABLE[i], 1).unwrap();
            q.set(RELEASE_PAYLOAD64B[i], 1).unwrap();
        }
        assert_eq!(&q.words[9..11], &[0x1001_1001, 0x1001]);
        assert_eq!(q.words[58], 0x1111_1111);
        q.set(OUTER_GET, 0x1234_5678).unwrap();
        q.set(OUTER_STICKY_OVERFLOW, 1).unwrap();
        let bytes = q.to_bytes();
        assert_eq!(bytes.len(), 384);
        assert_eq!(&bytes[380..], &[0x78, 0x56, 0x34, 0x92]);
        assert_eq!(Gb202QmdV5::from_bytes(&bytes), q);
    }

    #[test]
    fn unaligned_full_width_field_and_invalid_ranges_preserve_neighbors() {
        let mut q = Gb202QmdV5 { words: [u32::MAX; 96] };
        q.set_bits(31, 94, 0).unwrap();
        assert_eq!(&q.words[..3], &[0x7fff_ffff, 0, 0x8000_0000]);
        q.set_bits(31, 94, 0xfedc_ba98_7654_3210).unwrap();
        assert_eq!(q.get_bits(31, 94).unwrap(), 0xfedc_ba98_7654_3210);
        let before = q;
        for (lo, hi) in [(0, 64), (2, 1), (3071, 3072), (0, u32::MAX), (u32::MAX, 0)] {
            assert!(q.set_bits(lo, hi, 0).is_err());
            assert!(q.get_bits(lo, hi).is_err());
            assert_eq!(q, before);
        }
    }

    #[test]
    fn descriptor_exact_words_at_high_gpu_addresses() {
        let mut desc = crate::launch::canary_sass(1).unwrap().to_qmd_desc().unwrap();
        desc.workgroup = [2, 2, 255];
        desc.reg_count = 0xfe;
        desc.barrier_count = 31;
        desc.local_mem_bytes = 0xffff0;
        let q = Gb202QmdV5::from_desc(
            GpuPtr(0x01ab_cdef_1234_5600), &desc, [u32::MAX, 65535, 32768],
            GpuPtr(0x01de_f012_3456_7840), 0x1_fff0,
            Some((GpuPtr(0x01ab_cdef_fedc_ba98), 0x7654_3210_89ab_cdef)), OPTIONS,
        ).unwrap();
        let mut expected = [0; 96];
        expected[4] = 0x4280_0000;
        expected[9] = 0x1001;
        expected[14..19].copy_from_slice(&[0x3550_00ad, 0xfedc_ba98, 0x01ab_cdef, 0x89ab_cdef, 0x7654_3210]);
        expected[32..38].copy_from_slice(&[
            0xf123_4560, 0x001a_bcde, 0x0002_0002, (31 << 17) | 0xfeff,
            (33 << 23) | (63 << 17) | (1 << 11) | 8, 0xffff,
        ]);
        expected[39..44].copy_from_slice(&[u32::MAX, 65535, 32768, 0x48d1_59e1, 0xffff_7bc0]);
        expected[58..61].copy_from_slice(&[1, 0xef12_3456, 0x0001_abcd]);
        assert_eq!(q.words, expected);
        assert_eq!(Gb202QmdV5::from_bytes(&q.to_bytes()), q);
    }

    #[test]
    fn blocklinear_nv12_converter_descriptor() {
        let (sass, _) = crate::launch::nv12::bgra_to_nv12_blocklinear_sass().unwrap();
        let desc = sass.to_qmd_desc().unwrap();
        let q = Gb202QmdV5::from_desc(
            GpuPtr(0x2000), &desc, [54, 92, 1], GpuPtr(0x8040), desc.cbuf0_size, None, OPTIONS,
        ).unwrap();
        assert_eq!(&q.words[39..42], &[54, 92, 1]);
        assert_eq!(q.words[34], 8 << 16 | 16);
        assert_eq!(q.get(REGISTER_COUNT).unwrap(), u64::from(desc.reg_count));
        assert_eq!(q.get(CONSTANT_BUFFER_SIZE_SHIFTED4[0]).unwrap() << 4, u64::from(desc.cbuf0_size));
        assert_eq!(&q.words[9..11], &[0, 0]);
        assert_eq!(&q.words[15..19], &[0; 4]);
    }

    #[test]
    fn descriptor_rejects_bad_addresses_sizes_and_grid() {
        let desc = crate::launch::canary_sass(1).unwrap().to_qmd_desc().unwrap();
        let build = |program, grid, cb, size, sem| {
            Gb202QmdV5::from_desc(GpuPtr(program), &desc, grid, GpuPtr(cb), size, sem, OPTIONS)
        };
        let size = desc.cbuf0_size;
        let grid = [1; 3];
        for bad in [16, 1 << 57, u64::MAX - 255] {
            assert!(build(bad, grid, 0x4040, size, None).is_err());
        }
        for bad in [32, 1 << 57, (1 << 57) - 64] {
            assert!(build(0, grid, bad, size, None).is_err());
        }
        for bad in [4, 1 << 57, (1 << 57) - 8] {
            assert!(build(0, grid, 0x4040, size, Some((GpuPtr(bad), 1))).is_err());
        }
        for bad in [size - 16, size + 8, 0x2_0000, u32::MAX] {
            assert!(build(0, grid, 0x4040, bad, None).is_err());
        }
        for bad in [[0, 1, 1], [1, 0x1_0000, 1], [1, 1, 0x1_0000]] {
            assert!(build(0, bad, 0x4040, size, None).is_err());
        }
    }

    #[test]
    fn sm120_rounds_byte_sizes_without_truncating_or_wrapping() {
        let mut d = crate::launch::canary_sass(1).unwrap().to_qmd_desc().unwrap();
        let build = |d: &QmdKernelDesc| {
            Gb202QmdV5::from_desc_sm120(GpuPtr(0x100), d, [1; 3], GpuPtr(0x4000), d.cbuf0_size, None)
        };
        d.shared_bytes_total = 1025;
        d.local_mem_bytes = 17;
        let q = build(&d).unwrap();
        assert_eq!(q.get(SHARED_MEMORY_SIZE_SHIFTED7), Ok(9));
        assert_eq!(q.get(SHADER_LOCAL_MEMORY_LOW_SIZE_SHIFTED4), Ok(2));
        d.shared_bytes_total = 100 * 1024 + 1;
        assert!(build(&d).is_err());
        d.shared_bytes_total = 100 * 1024;
        assert!(build(&d).is_ok());
        for bad in [0xffff1, u32::MAX] {
            d.local_mem_bytes = bad;
            assert!(build(&d).is_err());
        }
    }

    #[test]
    fn descriptor_rejects_bad_cta_resources_and_selectors() {
        let desc = crate::launch::canary_sass(1).unwrap().to_qmd_desc().unwrap();
        let build = |d: &QmdKernelDesc, opts| {
            Gb202QmdV5::from_desc(GpuPtr(0x100), d, [1; 3], GpuPtr(0x4000), d.cbuf0_size, None, opts)
        };
        for bad in [[1, 1, 256], [0, 1, 1], [1024, 2, 1], [u32::MAX; 3]] {
            let mut d = desc.clone();
            d.workgroup = bad;
            assert!(build(&d, OPTIONS).is_err());
        }
        for bad in [1, 1 << 18] {
            let mut d = desc.clone();
            d.shared_bytes_total = bad;
            assert!(build(&d, OPTIONS).is_err());
        }
        for bad in [8, 1 << 20] {
            let mut d = desc.clone();
            d.local_mem_bytes = bad;
            assert!(build(&d, OPTIONS).is_err());
        }
        let mut d = desc.clone();
        d.barrier_count = 32;
        assert!(build(&d, OPTIONS).is_err());
        assert!(build(&desc, Sm120Options { qmd_type: 8, ..OPTIONS }).is_err());
        assert!(build(&desc, Sm120Options { target_shared_config: 64, ..OPTIONS }).is_err());
    }

    #[test]
    fn compute_class_versions_and_memory_methods() {
        let mut pb = PushBuf::new();
        let init = ChannelInit {
            qmd_version: Some((0x5678, 0x1234)),
            spa_version: Some((0xab, 0xcd)),
            shared_window: Some(GpuPtr(0x1_0000_0000_1111)),
            local_window: Some(GpuPtr(0x1_ffff_0000_2222)),
            local_memory: Some(LocalMemory {
                address: GpuPtr(0x0100_0000_0000_3333),
                size_per_sm: 0xff_0000_4444,
                max_sm_count: 0x1ff,
                max_plural_tpc_gpc_count: 0x55,
                max_singleton_tpc_gpc_count: 0x66,
            }),
        };
        push_channel_init(&mut pb, init).unwrap();
        assert_eq!(decode_methods(&pb.words).unwrap(), vec![
            (1, 0, 0xcec0), (1, 0x288, 0x1234_5678), (1, 0x310, 0xabcd),
            (1, 0x2a0, 0x1_0000), (1, 0x2a4, 0x1111), (1, 0x7b0, 0x1_ffff), (1, 0x7b4, 0x2222),
            (1, 0x790, 0x0100_0000), (1, 0x794, 0x3333),
            (1, 0x2e4, 0xff), (1, 0x2e8, 0x4444), (1, 0x2ec, 0x6655_01ff),
        ]);
        let before = pb.clone();
        let mem = init.local_memory.unwrap();
        for bad in [
            ChannelInit { local_window: Some(GpuPtr(1 << 49)), ..init },
            ChannelInit { local_memory: Some(LocalMemory { address: GpuPtr(1 << 57), ..mem }), ..init },
            ChannelInit { local_memory: Some(LocalMemory { size_per_sm: 1 << 40, ..mem }), ..init },
            ChannelInit { local_memory: Some(LocalMemory { max_sm_count: 512, ..mem }), ..init },
        ] {
            assert!(push_channel_init(&mut pb, bad).is_err());
            assert_eq!(pb, before);
        }
    }

    const SIGNAL: PcasSignal = PcasSignal::Pcas { invalidate: false, schedule: true };

    #[test]
    fn pcas_signaling_and_inline_upload_stream() {
        let mut pb = PushBuf::new();
        let signal = PcasSignal::Pcas2 {
            action: PcasAction::InvalidateCopySchedule, select: 0x3f, offset_minus_one: 0x3ff,
        };
        push_send_pcas(&mut pb, GpuPtr(0xff_1234_5600), signal).unwrap();
        push_send_pcas(&mut pb, GpuPtr(0x100), SIGNAL).unwrap();
        assert_eq!(decode_methods(&pb.words).unwrap(), vec![
            (1, 0x2b4, 0xff12_3456), (1, 0x2c0, 0x00ff_ff03),
            (1, 0x2b4, 1), (1, 0x2bc, 2),
        ]);

        let mut pb = PushBuf::new();
        let q = Gb202QmdV5 { words: core::array::from_fn(|i| 0xaa00_0000 | i as u32) };
        push_inline_qmd(&mut pb, GpuPtr(0x1_ff12_3456_7800), &q, SIGNAL).unwrap();
        let methods = decode_methods(&pb.words).unwrap();
        assert_eq!(methods.len(), 99);
        assert_eq!(&methods[..2], &[(1, 0x318, 0x4000_01ff), (1, 0x31c, 0x1234_5678)]);
        for i in 0..96 {
            assert_eq!(methods[i + 2], (1, 0x320 + i as u32 * 4, q.words[i]));
        }
        assert_eq!(methods[98], (1, 0x2bc, 2));
    }

    #[test]
    fn invalid_pcas_address_or_signal_appends_nothing() {
        let mut pb = PushBuf::new();
        push_channel_init(&mut pb, ChannelInit::default()).unwrap();
        let before = pb.clone();
        let q = Gb202QmdV5::default();
        for bad in [128, 1 << 40] {
            assert!(push_send_pcas(&mut pb, GpuPtr(bad), SIGNAL).is_err());
        }
        for bad in [128, 1 << 49] {
            assert!(push_inline_qmd(&mut pb, GpuPtr(bad), &q, SIGNAL).is_err());
        }
        for (select, offset_minus_one) in [(64, 0), (0, 1024)] {
            let bad = PcasSignal::Pcas2 { action: PcasAction::PrefetchSchedule, select, offset_minus_one };
            assert!(push_send_pcas(&mut pb, GpuPtr(0x1000), bad).is_err());
            assert!(push_inline_qmd(&mut pb, GpuPtr(0x1000), &q, bad).is_err());
        }
        assert_eq!(pb, before);
    }
}
