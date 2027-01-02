//! Apple M4 (`t8132`) `sgx@0`, `gfx-asc`, `SAPT`, `FNDR`, UAT, and PMGR hardware map.
//!
//! All addresses, offsets, power/clock gate IDs, carveouts, and `perf-states` are derived from
//! `docs/hw-specs/apple-m4-agx-g16g.md` (§1, §2.4, §3.1). Hardware accesses go strictly through
//! [`AgxMmio`] and [`UatMemory`] so 100% of driver logic is unit-testable on mock RAM and MMIO.
#![forbid(unsafe_code)]

use makepad_os_core::drv::Mmio;
use makepad_os_core::hal::HalError;

mod asc;
pub use asc::*;

/// `sgx@0` primary MMIO window (`gpu,t8132`), 64 MiB.
pub const SGX_MMIO_BASE: u64 = 0x3_0000_0000;
pub const SGX_MMIO_SIZE: u64 = 0x400_0000;

/// Fender / sub-region (`sgx@0 reg[1]`, `reg[0] + 0xd0_0000`), 1.5 MiB.
pub const SGX_FENDER_SUBREGION_OFFSET: u32 = 0xd0_0000;
pub const SGX_FENDER_SUBREGION_BASE: u64 = 0x3_00d0_0000;
pub const SGX_FENDER_SUBREGION_SIZE: u64 = 0x18_0000;

/// `SAPT` (`TPAS`) GPU secure page table / aperture MMIO window (`reg[0] + 0xd5_0000`), 32 KiB.
pub const SAPT_MMIO_OFFSET: u32 = 0xd5_0000;
pub const SAPT_MMIO_BASE: u64 = 0x3_00d5_0000;
pub const SAPT_MMIO_SIZE: u64 = 0x8000;
pub const SAPT_PMAP_FLAGS: u32 = 0x0000_4007;

/// `FNDR` (`RDNF`) Fender MMIO sub-window (`reg[0] + 0xe0_0000`), 16 KiB.
pub const FNDR_MMIO_OFFSET: u32 = 0xe0_0000;
pub const FNDR_MMIO_BASE: u64 = 0x3_00e0_0000;
pub const FNDR_MMIO_SIZE: u64 = 0x4000;
pub const FNDR_PMAP_FLAGS: u32 = 0x0000_4007;

/// AIC3 software interrupt doorbell pages for `sgx@0`.
pub const META_SW_IRQ0_BASE: u64 = 0x3_8101_4048;
pub const META_SW_IRQ0_SIZE: u64 = 0x4000;
pub const META_SW_IRQ1_BASE: u64 = 0x3_8101_4248;
pub const META_SW_IRQ1_SIZE: u64 = 0x4000;

/// `sgx@0` AIC3 interrupt metadata (`[DT-VERIFIED]`).
pub const AIC3_INT_PARENT: u32 = 0xba;
pub const SGX_INTERRUPTS: [u32; 8] = [0x3cf, 0x3d0, 0x3d1, 0x3d2, 0x3e5, 0x3e7, 0x3de, 0x3e0];
pub const SGX_INTERRUPTS_VALID: u32 = 0xdf;

/// `gfx-asc@2600000` (`iop,ascwrap-v6`, `role = "GFX"`) MMIO windows (`[DT-VERIFIED]`).
pub const GFX_ASC_MMIO_BASE: u64 = 0x3_0260_0000;
pub const GFX_ASC_MMIO_SIZE: u64 = 0x8_8000;
/// `gfx-asc reg[1]`: the 8-byte `IORVBAR` window (see [`GfxAscIorvbar`]).
pub const GFX_ASC_COMPANION_BASE: u64 = 0x3_0205_0000;
pub const GFX_ASC_COMPANION_SIZE: u64 = 0x8;
/// `gfx-asc` mailbox interrupt roles (§1.1): send-empty, send-not-empty, receive-empty, receive-not-empty.
pub const GFX_ASC_IRQ_SEND_EMPTY: u32 = 0x3e1;
pub const GFX_ASC_IRQ_SEND_NOT_EMPTY: u32 = 0x3e2;
pub const GFX_ASC_IRQ_RECV_EMPTY: u32 = 0x3e3;
pub const GFX_ASC_IRQ_RECV_NOT_EMPTY: u32 = 0x3e4;
pub const GFX_ASC_INTERRUPTS: [u32; 4] = [
    GFX_ASC_IRQ_SEND_EMPTY, GFX_ASC_IRQ_SEND_NOT_EMPTY, GFX_ASC_IRQ_RECV_EMPTY, GFX_ASC_IRQ_RECV_NOT_EMPTY,
];

/// Store key of [`GfxIrqRecord`].
pub const GFX_IRQ_RECORD_KEY: &str = "/sys/apple-gpu-irq";

/// The resident kernel's `GFX_ASC_IRQ_RECV_NOT_EMPTY` futex for the userspace driver, as
/// `extern "C"` entry addresses. The line is one-shot: taking it masks it until `arm` runs
/// again, which the driver does once it has drained the mailbox, so a held level cannot storm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GfxIrqRecord {
    /// `AppleHandoff::crc` of the boot that wrote the record; any other boot ignores it.
    pub handoff_crc: u32,
    /// `fn(count: *mut u32) -> i32`: stores the interrupt count, then unmasks the line (0: armed).
    pub arm: u64,
    /// `fn(seen: u32, timeout_ns: i64) -> u32`: sleeps while the count equals `seen`
    /// (`timeout_ns < 0`: without limit, `0`: not at all) and returns the count.
    pub wait: u64,
    /// `fn(out: *mut [u64; 2]) -> i32`: the count of `D590`s that put a swap on screen and the
    /// monotonic ns the newest arrived (0: one has; `-EAGAIN`: none yet).
    pub vsync: u64,
}

impl GfxIrqRecord {
    pub const MAGIC: [u8; 8] = *b"MKPGIQ01";
    pub const BYTES: usize = 40;

    pub fn to_bytes(&self) -> [u8; Self::BYTES] {
        let mut out = [0; Self::BYTES];
        out[..8].copy_from_slice(&Self::MAGIC);
        out[8..12].copy_from_slice(&self.handoff_crc.to_le_bytes());
        for (i, word) in [self.arm, self.wait, self.vsync].into_iter().enumerate() {
            out[16 + i * 8..24 + i * 8].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    /// The record of the boot whose handoff CRC is `handoff_crc`, if `bytes` is one.
    pub fn parse(bytes: &[u8], handoff_crc: u32) -> Option<Self> {
        if bytes.len() != Self::BYTES || bytes[..8] != Self::MAGIC || bytes[12..16] != [0; 4] {
            return None;
        }
        let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap_or_default());
        let record = Self {
            handoff_crc: u32::from_le_bytes(bytes[8..12].try_into().unwrap_or_default()),
            arm: word(16), wait: word(24), vsync: word(32),
        };
        (record.handoff_crc == handoff_crc && record.arm != 0 && record.wait != 0).then_some(record)
    }
}

pub const GFX_ASC_IOMMU_PARENT: u32 = 0x16b;
pub const GFX_ASC_KDEBUG_CORE_ID: u32 = 17;
pub const GFX_ASC_COREDUMP_ENABLE: u32 = 0x40;

/// PMGR power-gate and clock IDs (`[DT-VERIFIED]`).
pub const PMGR_GFX_PARENT: u32 = 0x37;
pub const PMGR_GFX_ASC: u32 = 0x13b;
pub const PMGR_GFX_BUSY: u32 = 0x13c;
pub const PMGR_GFX_SGX: u32 = 0x13d;
pub const PMGR_CLK_GFX_BYP: u32 = 0x17d;
pub const SGX_POWER_GATES: [u32; 2] = [PMGR_GFX_SGX, PMGR_GFX_BUSY];
pub const GFX_ASC_POWER_GATES: [u32; 1] = [PMGR_GFX_ASC];

/// `sgx@0` capability constants (`[DT-VERIFIED]`).
pub const UAT_VADDR_BITS: u32 = 43;
pub const METAL_STANDARD: u32 = 0x100;
pub const OPENGL_STANDARD: u32 = 0x300;
pub const GPU_PERF_BASE_PSTATE: usize = 3;
pub const PERF_STATE_COUNT: usize = 16;
pub const GPU_NUM_PERF_STATES: usize = 15;

/// `sgx@0 reg[0]` chip-info registers (`[OWNED-HW-FACT]`).
pub const SGX_CHIP_INFO_OFFSETS: [u32; 6] = [
    0xd0_4000, 0xd0_4008, 0xd0_4010, 0xd0_4014, 0xd0_4018, 0xd0_401c,
];

/// Dynamic Fender power-gating control (`[OWNED-HW-FACT]`).
pub const SGX_FENDER_CONTROL: u32 = 0xd0_6030;
pub const FENDER_DYNAMIC_GATING_MASK: u32 = 0x6;
pub const FENDER_DISABLE_DYNAMIC_GATING: u32 = 1 << 2;

/// Fender (`FNDR`) GPC performance-state and power-IRQ registers (`reg[0]` relative).
pub const FNDR_GPC_PSTATE_CTL: u32 = 0xe0_1000;
pub const FNDR_GPC_PSTATE_MASK: u32 = 0xf;
/// Set while the GPU's own power domain is gated: `0xd8c0`/`0xd8c8`/`0x17030` abort on read (`[VERIFIED-HW]`).
pub const FNDR_GPC_PSTATE_GATED: u32 = 1 << 4;
pub const FNDR_GPC_IRQ_ENABLE: u32 = 0xe0_1010;
pub const FNDR_GPC_IRQ_ENABLE_ALL: u32 = 0x7;
pub const FNDR_GPC_IRQ_STATUS: u32 = 0xe0_1014;

pub const GPTBAT_PA_LIMIT: u64 = 1u64 << 42;

/// Pre-loaded `iop-gfx-nub`, `GUAT`, and `SAPT` physical/virtual memory spans (`§1.3`).
pub const IOP_GFX_TEXT_PA: u64 = 0x100_00cc_0000;
pub const IOP_GFX_TEXT_VA: u64 = 0xffff_fc00_0000_0000;
pub const IOP_GFX_TEXT_SIZE: u64 = 0x6_0000;

pub const IOP_GFX_DATA_PA: u64 = 0x100_0115_0000;
pub const IOP_GFX_DATA_VA: u64 = 0xffff_fc00_0006_0000;
pub const IOP_GFX_DATA_SIZE: u64 = 0x13_c000;
/// Combined pre-loaded firmware VM span (`__TEXT` + `__DATA` at `RTKIT_PRIVATE_VM_BASE`).
pub const PRELOADED_FW_VM_SPAN: u64 = IOP_GFX_TEXT_SIZE + IOP_GFX_DATA_SIZE;

pub const GPTBAT_PA: u64 = 0x103_fffb_8000;
pub const GPTBAT_PFN: u32 = 0x040f_ffee;
pub const GPTBAT_SIZE: u64 = 0x4000;

pub const GFX_SHARED_REGION_PA: u64 = 0x103_fff7_8000;
pub const GFX_SHARED_REGION_SIZE: u64 = 0x4_0000;
pub const GFX_SHARED_L2_PA: u64 = 0x103_fff7_4000;
pub const GFX_SHARED_L2_SIZE: u64 = 0x4000;
pub const GFX_HANDOFF_PA: u64 = 0x103_fff7_0000;
pub const GFX_HANDOFF_SIZE: u64 = 0x4000;
/// `initHandoff` magic at `+0x00` of the handoff region (`§3.1`).
pub const GFX_HANDOFF_MAGIC: u64 = 0x4b1d_0000_0000_0002;

pub const RTKIT_PRIVATE_VM_BASE: u64 = 0xffff_fc00_0000_0000;
pub const RTKIT_PRIVATE_VM_SIZE: u64 = 0x20_0000_0000;

pub const SAPT_RAM_PA: u64 = 0x103_e52c_0000;
pub const SAPT_RAM_SIZE: u64 = 0x4_0000;
pub const SAPT_CARVEOUT_PA: u64 = 0x103_e52b_c000;
pub const SAPT_CARVEOUT_SIZE: u64 = 0x4000;

/// Physical memory span reserved for AGX firmware and UAT tables (§1.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReservedSpan {
    pub name: &'static str,
    pub phys_addr: u64,
    pub size: u64,
}

impl ReservedSpan {
    pub const fn end(self) -> Option<u64> {
        self.phys_addr.checked_add(self.size)
    }

    pub const fn overlaps(self, addr: u64, len: u64) -> bool {
        if len == 0 || self.size == 0 {
            return false;
        }
        let Some(self_end) = self.end() else {
            return false;
        };
        let Some(other_end) = addr.checked_add(len) else {
            return true;
        };
        self.phys_addr < other_end && addr < self_end
    }
}

/// All RAM carveouts that Stage-1 / kernel frame allocators MUST reserve (§1.3).
///
/// Device MMIO windows (`SAPT_MMIO_BASE`, `FNDR_MMIO_BASE`) reside in SoC I/O space and are
/// reserved separately by the MMIO/ADT bus layer.
pub const RESERVED_PHYS_SPANS: [ReservedSpan; 8] = [
    ReservedSpan { name: "iop-gfx-text", phys_addr: IOP_GFX_TEXT_PA, size: IOP_GFX_TEXT_SIZE },
    ReservedSpan { name: "iop-gfx-data", phys_addr: IOP_GFX_DATA_PA, size: IOP_GFX_DATA_SIZE },
    ReservedSpan { name: "gfx-handoff", phys_addr: GFX_HANDOFF_PA, size: GFX_HANDOFF_SIZE },
    ReservedSpan { name: "gfx-shared-l2", phys_addr: GFX_SHARED_L2_PA, size: GFX_SHARED_L2_SIZE },
    ReservedSpan { name: "gfx-shared-region", phys_addr: GFX_SHARED_REGION_PA, size: GFX_SHARED_REGION_SIZE },
    ReservedSpan { name: "gptbat", phys_addr: GPTBAT_PA, size: GPTBAT_SIZE },
    ReservedSpan { name: "sapt-carveout", phys_addr: SAPT_CARVEOUT_PA, size: SAPT_CARVEOUT_SIZE },
    ReservedSpan { name: "sapt-ram", phys_addr: SAPT_RAM_PA, size: SAPT_RAM_SIZE },
];

/// Returns `true` if `[phys_addr, phys_addr + size)` collides with any reserved AGX RAM carveout.
pub fn overlaps_reserved_agx_span(phys_addr: u64, size: u64) -> bool {
    RESERVED_PHYS_SPANS.iter().any(|s| s.overlaps(phys_addr, size))
}

/// One `t8132` GPU `perf-states` entry (`P0..P15`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PerfState {
    pub freq_mhz: u32,
    pub volt_mv: u32,
}

impl PerfState {
    pub const fn to_le_tuple(self) -> [u8; 8] {
        let freq_hz = self.freq_mhz * 1_000_000;
        let f = freq_hz.to_le_bytes();
        let v = self.volt_mv.to_le_bytes();
        [f[0], f[1], f[2], f[3], v[0], v[1], v[2], v[3]]
    }

    pub const fn freq_hz(self) -> u32 {
        self.freq_mhz * 1_000_000
    }
}

/// Verified `t8132` GPU `perf-states` table (`16` entries, base = `3`) (`§1.4`).
pub const T8132_PERF_STATES: [PerfState; PERF_STATE_COUNT] = [
    PerfState { freq_mhz: 0, volt_mv: 125 },    // P0: Off / idle
    PerfState { freq_mhz: 338, volt_mv: 600 },  // P1
    PerfState { freq_mhz: 618, volt_mv: 640 },  // P2
    PerfState { freq_mhz: 796, volt_mv: 670 },  // P3: Base
    PerfState { freq_mhz: 928, volt_mv: 715 },  // P4
    PerfState { freq_mhz: 952, volt_mv: 765 },  // P5
    PerfState { freq_mhz: 1056, volt_mv: 765 }, // P6
    PerfState { freq_mhz: 1053, volt_mv: 810 }, // P7
    PerfState { freq_mhz: 1170, volt_mv: 810 }, // P8
    PerfState { freq_mhz: 1152, volt_mv: 860 }, // P9
    PerfState { freq_mhz: 1278, volt_mv: 860 }, // P10
    PerfState { freq_mhz: 1204, volt_mv: 890 }, // P11
    PerfState { freq_mhz: 1338, volt_mv: 890 }, // P12
    PerfState { freq_mhz: 1326, volt_mv: 965 }, // P13
    PerfState { freq_mhz: 1470, volt_mv: 965 }, // P14
    PerfState { freq_mhz: 1578, volt_mv: 1025 }, // P15: Peak
];

/// Safe register seam for `sgx@0` (`reg[0]`-relative 32/64-bit MMIO) and `gfx-asc`.
///
/// [`r64`](Self::r64) and [`w64`](Self::w64) MUST issue a single 64-bit MMIO transaction when
/// driving `AppleASCWrapV6` mailbox registers (`os/docs/hw/apple/rtkit-mailbox.md`),
/// such as `makepad_os_core::drv::PhysMmio::new_wide64`.
pub trait AgxMmio {
    fn r32(&self, off: u32) -> u32;
    fn w32(&self, off: u32, val: u32);
    fn r64(&self, off: u32) -> u64;
    fn w64(&self, off: u32, val: u64);
    /// Fallible `VBAR`-guarded read for early Stage-B live probes (§1.2).
    fn checked_r32(&self, off: u32) -> Result<u32, AgxMemError> {
        Ok(self.r32(off))
    }
    /// Fallible `VBAR`-guarded write for early Stage-B live probes (§1.2).
    fn checked_w32(&self, off: u32, val: u32) -> Result<(), AgxMemError> {
        self.w32(off, val);
        Ok(())
    }
}

impl<M: Mmio> AgxMmio for M {
    fn r32(&self, off: u32) -> u32 {
        Mmio::r32(self, off)
    }
    fn w32(&self, off: u32, val: u32) {
        Mmio::w32(self, off, val)
    }
    fn r64(&self, off: u32) -> u64 {
        Mmio::r64(self, off)
    }
    fn w64(&self, off: u32, val: u64) {
        Mmio::w64(self, off, val)
    }
}

/// Errors returned by [`UatMemory`] and MMIO probe operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgxMemError {
    Timeout,
    OutOfMemory,
    OutOfBounds,
    Unaligned,
    InvalidArg,
    Fault,
    /// A hardware FIFO (the `gfx-asc` inbox) is full; retry once it drains.
    Busy,
    Hal(HalError),
}

impl From<HalError> for AgxMemError {
    fn from(e: HalError) -> Self {
        Self::Hal(e)
    }
}

/// Safe physical RAM and cache-maintenance seam for UAT page tables, `GPTBAT`, rings, and streams.
///
/// Plain reads and writes carry no cache maintenance. On non-coherent shared memory,
/// [`clean_invalidate`](Self::clean_invalidate) (`dc civac; dsb sy`) publishes CPU writes and
/// [`invalidate_range`](Self::invalidate_range) (`dc ivac; dsb sy`) precedes reads of
/// device-written words; on hardware-coherent G16G memory (§2.4) the latter is `dsb sy` alone.
pub trait UatMemory: crate::uat::UatBarrierOps {
    /// Allocates a zeroed, 16 KiB-aligned physical page and returns its physical address.
    fn alloc_page_16k(&mut self) -> Result<u64, AgxMemError>;
    /// Frees a previously allocated 16 KiB physical page.
    fn free_page_16k(&mut self, pa: u64) -> Result<(), AgxMemError>;
    /// Allocates `bytes` of zeroed, physically contiguous, 16 KiB-aligned RAM, for engines that
    /// read a surface by its physical address.
    fn alloc_contiguous(&mut self, _bytes: u64) -> Result<u64, AgxMemError> { Err(AgxMemError::OutOfMemory) }
    /// Frees the whole allocation [`Self::alloc_contiguous`] returned at `pa`.
    fn free_contiguous(&mut self, _pa: u64) -> Result<(), AgxMemError> { Err(AgxMemError::InvalidArg) }
    /// Reads `dst.len()` bytes from physical address `pa`.
    fn read_bytes(&self, pa: u64, dst: &mut [u8]) -> Result<(), AgxMemError>;
    /// Writes `src` bytes to physical address `pa`.
    fn write_bytes(&mut self, pa: u64, src: &[u8]) -> Result<(), AgxMemError>;
    /// Executes `dc civac` + `dsb sy` across the 64-byte cache lines covering `[pa, pa + len)`.
    fn clean_invalidate(&mut self, pa: u64, len: usize);
    /// Invalidates CPU cache lines (`dc ivac` + `dsb sy`) before reading device-written shared RAM.
    fn invalidate_range(&mut self, pa: u64, len: usize);
    /// Executes `dsb sy` to order memory and MMIO writes.
    fn dsb_sy(&self);

    fn read_u32(&self, pa: u64) -> Result<u32, AgxMemError> {
        if (pa & 3) != 0 {
            return Err(AgxMemError::Unaligned);
        }
        let mut buf = [0u8; 4];
        self.read_bytes(pa, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    /// Invalidates cache lines for `pa..pa+4` and reads an aligned little-endian `u32`.
    fn read_u32_coherent(&mut self, pa: u64) -> Result<u32, AgxMemError> {
        if (pa & 3) != 0 {
            return Err(AgxMemError::Unaligned);
        }
        self.invalidate_range(pa, 4);
        self.read_u32(pa)
    }

    fn write_u32(&mut self, pa: u64, val: u32) -> Result<(), AgxMemError> {
        if (pa & 3) != 0 {
            return Err(AgxMemError::Unaligned);
        }
        self.write_bytes(pa, &val.to_le_bytes())
    }

    fn read_u64(&self, pa: u64) -> Result<u64, AgxMemError> {
        if (pa & 7) != 0 {
            return Err(AgxMemError::Unaligned);
        }
        let mut buf = [0u8; 8];
        self.read_bytes(pa, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    fn write_u64(&mut self, pa: u64, val: u64) -> Result<(), AgxMemError> {
        if (pa & 7) != 0 {
            return Err(AgxMemError::Unaligned);
        }
        self.write_bytes(pa, &val.to_le_bytes())
    }
}

/// Physical PMGR register and PMP report window from §1.1.
pub const PS_GFX_PA: u64 = 0x3_8070_0250;
pub const PMP_REPORT_PA: u64 = 0x3_803c_0000;
pub const SGX_HOST_TAIL: u32 = 0xd6_0000;
pub const SGX_FW_READ_DONE: u32 = 0xd6_4000;

pub fn zero_sapt(mem: &mut impl UatMemory, table_pa: u64, entries: u64) -> Result<(), AgxMemError> {
    let len = entries.div_ceil(4);
    let end = table_pa.checked_add(len).filter(|&v| v <= GPTBAT_PA_LIMIT)
        .ok_or(AgxMemError::OutOfBounds)?;
    let zeros = [0; 256];
    let mut pa = table_pa;
    while pa < end {
        let n = (end - pa).min(zeros.len() as u64) as usize;
        mem.write_bytes(pa, &zeros[..n])?;
        pa += n as u64;
    }
    mem.dsb_sy();
    Ok(())
}

pub fn clear_fpag(fpag: &impl AgxMmio, slice: u32) -> Result<(), AgxMemError> {
    let off = slice.checked_sub(1).and_then(|i| i.checked_mul(0x40))
        .and_then(|n| n.checked_add(0x140)).ok_or(AgxMemError::InvalidArg)?;
    let value = fpag.checked_r32(off)?;
    if value != 0xdead_beef && value != u32::MAX {
        fpag.checked_w32(off, value & !0x10)?;
    }
    Ok(())
}

/// Both windows start at their named physical addresses. Delay is in microseconds.
pub fn power_on(ps_gfx: &impl AgxMmio, pmp: &impl AgxMmio, mut delay: impl FnMut(u32))
    -> Result<(), AgxMemError>
{
    let value = ps_gfx.checked_r32(0)?;
    ps_gfx.checked_w32(0, (value & !0x1000_030f) | 0xf)?;
    for tick in 0..=100 {
        if ps_gfx.checked_r32(0)? & 0xf0 == 0xf0 {
            let vote = pmp.r64(0x1880);
            pmp.w64(0x10c40, vote | 0x10);
            if pmp.r64(0x10) & 1 == 0 {
                return Ok(());
            }
            for sample in 0..=500 {
                if pmp.r64(0x1900) & 0x10 != 0 { return Ok(()); }
                if sample < 500 { delay(100); }
            }
            break;
        }
        if tick < 100 { delay(100); }
    }
    Err(AgxMemError::Timeout)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SgxFault {
    pub valid: bool,
    pub reason: u8,
    pub read: bool,
    pub level: u8,
    pub unit: u8,
    pub vm_slot: u8,
    pub sideband: u8,
    pub va: u64,
    pub status: u32,
}

/// High-level accessor over `sgx@0 reg[0]` (`0xd0_4000..0xe0_1014`).
pub struct SgxRegs<'a, M: AgxMmio> {
    mmio: &'a M,
}

impl<'a, M: AgxMmio> SgxRegs<'a, M> {
    pub const fn new(mmio: &'a M) -> Self {
        Self { mmio }
    }

    pub fn mmio(&self) -> &M {
        self.mmio
    }

    pub fn prepare_boot(&self) -> Result<(), AgxMemError> {
        let version = self.mmio.checked_r32(0xd0_4000)?;
        if version == 0 || version == u32::MAX { return Err(AgxMemError::Fault); }
        for off in [0x100_0104, 0x100_0108] {
            self.mmio.checked_w32(off, self.mmio.checked_r32(off)? | 1)?;
        }
        self.mmio.checked_w32(SGX_FENDER_CONTROL, 6)
    }

    /// An event can outlive GPC power. Only FNDR is safe to probe while gated.
    pub fn fault_if_powered(&self) -> Option<SgxFault> {
        let state = self.mmio.checked_r32(FNDR_GPC_PSTATE_CTL).ok()?;
        if state & FNDR_GPC_PSTATE_GATED != 0 || state & FNDR_GPC_PSTATE_MASK == 0 {
            return None;
        }
        Some(self.fault())
    }

    /// Requires an active GPC power domain. For firmware events use [`Self::fault_if_powered`].
    pub fn fault(&self) -> SgxFault {
        let info = self.mmio.r32(0xd8c0);
        let lo = self.mmio.r32(0xd8c8);
        let hi = self.mmio.r32(0xd8cc);
        SgxFault {
            valid: info & 1 != 0, reason: ((info >> 1) & 7) as u8,
            read: info & 16 != 0, level: ((info >> 7) & 3) as u8,
            unit: (info >> 9) as u8, vm_slot: ((info >> 17) & 63) as u8,
            sideband: ((info >> 23) & 127) as u8,
            va: ((u64::from(hi) << 32) | u64::from(lo)) << 6,
            status: self.mmio.r32(0x17030),
        }
    }

    pub fn read_chip_info(&self) -> [u32; 6] {
        [
            self.mmio.r32(SGX_CHIP_INFO_OFFSETS[0]),
            self.mmio.r32(SGX_CHIP_INFO_OFFSETS[1]),
            self.mmio.r32(SGX_CHIP_INFO_OFFSETS[2]),
            self.mmio.r32(SGX_CHIP_INFO_OFFSETS[3]),
            self.mmio.r32(SGX_CHIP_INFO_OFFSETS[4]),
            self.mmio.r32(SGX_CHIP_INFO_OFFSETS[5]),
        ]
    }

    /// Enables dynamic Fender power-gating (`val & ~0x6` at `0xd0_6030`).
    pub fn enable_dynamic_fender_gating(&self) {
        let v = self.mmio.r32(SGX_FENDER_CONTROL);
        self.mmio.w32(SGX_FENDER_CONTROL, v & !FENDER_DYNAMIC_GATING_MASK);
    }

    /// Disables dynamic Fender power-gating (`val | 0x4` at `0xd0_6030`).
    pub fn disable_dynamic_fender_gating(&self) {
        let v = self.mmio.r32(SGX_FENDER_CONTROL);
        self.mmio.w32(SGX_FENDER_CONTROL, v | FENDER_DISABLE_DYNAMIC_GATING);
    }

    /// Reads the active GPC p-state (`bits[3:0]` of `0xe0_1000`).
    pub fn read_gpc_pstate(&self) -> u8 {
        (self.mmio.r32(FNDR_GPC_PSTATE_CTL) & FNDR_GPC_PSTATE_MASK) as u8
    }

    /// Masks (`0xe0_1010 = 0`) and W1C-clears (`0xe0_1014`) Fender GPC power interrupts,
    /// returning the prior `FNDR_GPC_IRQ_ENABLE` mask.
    pub fn mask_and_clear_fender_irqs(&self) -> u32 {
        let prev_mask = self.mmio.r32(FNDR_GPC_IRQ_ENABLE);
        let pending = self.mmio.r32(FNDR_GPC_IRQ_STATUS);
        if pending != 0 {
            self.mmio.w32(FNDR_GPC_IRQ_STATUS, pending);
        }
        self.mmio.w32(FNDR_GPC_IRQ_ENABLE, 0);
        prev_mask
    }


}

#[cfg(test)]
pub(crate) mod mock {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    #[derive(Default)]
    struct InnerMmio {
        regs: BTreeMap<u32, u32>,
        writes: Vec<(u32, u32)>,
        reads: Vec<u32>,
        writes64: Vec<(u32, u64)>,
        reads64: Vec<u32>,
        fault_on_off: Option<u32>,
    }

    #[derive(Clone, Default)]
    pub struct MockAgxMmio(alloc::rc::Rc<RefCell<InnerMmio>>);

    impl MockAgxMmio {
        pub fn new() -> Self {
            Self::default()
        }
        pub fn set(&self, off: u32, val: u32) {
            self.0.borrow_mut().regs.insert(off, val);
        }
        pub fn set64(&self, off: u32, val: u64) {
            let mut inner = self.0.borrow_mut();
            inner.regs.insert(off, val as u32);
            inner.regs.insert(off + 4, (val >> 32) as u32);
        }
        pub fn get(&self, off: u32) -> u32 {
            self.0.borrow().regs.get(&off).copied().unwrap_or(0)
        }
        pub fn set_fault_offset(&self, off: Option<u32>) {
            self.0.borrow_mut().fault_on_off = off;
        }
        pub fn writes(&self) -> Vec<(u32, u32)> {
            self.0.borrow().writes.clone()
        }
        pub fn reads(&self) -> Vec<u32> {
            self.0.borrow().reads.clone()
        }
        pub fn writes64(&self) -> Vec<(u32, u64)> {
            self.0.borrow().writes64.clone()
        }
        pub fn reads64(&self) -> Vec<u32> {
            self.0.borrow().reads64.clone()
        }
    }

    impl AgxMmio for MockAgxMmio {
        fn r32(&self, off: u32) -> u32 {
            let val = self.get(off);
            self.0.borrow_mut().reads.push(off);
            val
        }
        fn w32(&self, off: u32, val: u32) {
            let mut inner = self.0.borrow_mut();
            inner.writes.push((off, val));
            if off == FNDR_GPC_IRQ_STATUS {
                let cur = inner.regs.get(&off).copied().unwrap_or(0);
                inner.regs.insert(off, cur & !val);
            } else {
                inner.regs.insert(off, val);
            }
        }
        fn r64(&self, off: u32) -> u64 {
            let mut inner = self.0.borrow_mut();
            inner.reads64.push(off);
            let lo = inner.regs.get(&off).copied().unwrap_or(0);
            let hi = inner.regs.get(&(off + 4)).copied().unwrap_or(0);
            u64::from(lo) | (u64::from(hi) << 32)
        }
        fn w64(&self, off: u32, val: u64) {
            let mut inner = self.0.borrow_mut();
            inner.writes64.push((off, val));
            inner.regs.insert(off, val as u32);
            inner.regs.insert(off + 4, (val >> 32) as u32);
        }
        fn checked_r32(&self, off: u32) -> Result<u32, AgxMemError> {
            if self.0.borrow().fault_on_off == Some(off) {
                return Err(AgxMemError::Fault);
            }
            Ok(self.r32(off))
        }
        fn checked_w32(&self, off: u32, val: u32) -> Result<(), AgxMemError> {
            if self.0.borrow().fault_on_off == Some(off) {
                return Err(AgxMemError::Fault);
            }
            self.w32(off, val);
            Ok(())
        }
    }

    /// Mock 16 KiB-paged physical memory with configurable fault injection.
    pub struct MockUatMemory {
        next_pa: u64,
        pages: alloc::rc::Rc<RefCell<BTreeMap<u64, Vec<u8>>>>,
        allocated: BTreeMap<u64, bool>,
        pub cache_cleans: Vec<(u64, usize)>,
        pub cache_invalidates: Vec<(u64, usize)>,
        pub maintenance: RefCell<Vec<(&'static str, u64)>>,
        pub dsb_count: core::cell::Cell<u32>,
        /// Aligned `u64` loads: every page-table and `TTBAT` descriptor read of a software walk.
        pub descriptor_reads: core::cell::Cell<u32>,
        pub fail_alloc_after: Option<usize>,
        pub fail_free_on_pa: Option<u64>,
        pub fail_write_after: Option<usize>,
    }

    impl MockUatMemory {
        pub fn new(base_pa: u64) -> Self {
            Self {
                next_pa: base_pa,
                pages: Default::default(),
                allocated: BTreeMap::new(),
                cache_cleans: Vec::new(),
                cache_invalidates: Vec::new(),
                maintenance: RefCell::default(),
                dsb_count: core::cell::Cell::new(0),
                descriptor_reads: core::cell::Cell::new(0),
                fail_alloc_after: None,
                fail_free_on_pa: None,
                fail_write_after: None,
            }
        }

        pub fn reserve_fixed_region(&mut self, pa: u64, size: u64) {
            let page_size = 0x4000u64;
            let start = pa & !(page_size - 1);
            let end = (pa + size + page_size - 1) & !(page_size - 1);
            let mut cur = start;
            while cur < end {
                self.pages.borrow_mut().entry(cur).or_insert_with(|| vec![0u8; 0x4000]);
                cur += page_size;
            }
        }

        pub fn live_allocated_pages(&self) -> usize {
            self.allocated.len()
        }

        /// Clears the maintenance and walk counters and returns what they held:
        /// (`dc civac`/`dc ivac` ranges plus `dc cvac` lines, descriptor reads, TLBIs).
        pub fn take_counters(&mut self) -> (usize, u32, Vec<(&'static str, u64)>) {
            let maintenance = core::mem::take(&mut *self.maintenance.borrow_mut());
            let lines = maintenance.iter().filter(|(op, _)| *op == "dc_cvac").count();
            let tlbis = maintenance.into_iter().filter(|(op, _)| op.ends_with("e1os")).collect();
            let ranges = self.cache_cleans.len() + self.cache_invalidates.len();
            self.cache_cleans.clear();
            self.cache_invalidates.clear();
            (ranges + lines, self.descriptor_reads.replace(0), tlbis)
        }

        pub fn firmware_view(&self) -> Self {
            Self { pages: self.pages.clone(), fail_alloc_after: Some(0), ..Self::new(0) }
        }
    }

    impl crate::uat::UatBarrierOps for MockUatMemory {
        fn dc_cvac(&self, operand: u64) { self.maintenance.borrow_mut().push(("dc_cvac", operand)); }
        fn dsb_oshst(&self) { self.maintenance.borrow_mut().push(("dsb_oshst", 0)); }
        fn dsb_osh(&self) { self.maintenance.borrow_mut().push(("dsb_osh", 0)); }
        fn isb(&self) { self.maintenance.borrow_mut().push(("isb", 0)); }
        fn aside1os(&self, operand: u64) { self.maintenance.borrow_mut().push(("aside1os", operand)); }
        fn vae1os(&self, operand: u64) { self.maintenance.borrow_mut().push(("vae1os", operand)); }
        fn vaae1os(&self, operand: u64) { self.maintenance.borrow_mut().push(("vaae1os", operand)); }
    }

    impl UatMemory for MockUatMemory {
        fn alloc_page_16k(&mut self) -> Result<u64, AgxMemError> {
            if let Some(rem) = self.fail_alloc_after {
                if rem == 0 {
                    return Err(AgxMemError::OutOfMemory);
                }
                self.fail_alloc_after = Some(rem - 1);
            }
            let pa = self.next_pa;
            self.next_pa = self.next_pa.checked_add(0x4000).ok_or(AgxMemError::OutOfMemory)?;
            self.pages.borrow_mut().insert(pa, vec![0u8; 0x4000]);
            self.allocated.insert(pa, true);
            Ok(pa)
        }

        fn free_page_16k(&mut self, pa: u64) -> Result<(), AgxMemError> {
            if pa & 0x3fff != 0 {
                return Err(AgxMemError::Unaligned);
            }
            if self.fail_free_on_pa == Some(pa) {
                return Err(AgxMemError::Fault);
            }
            if self.allocated.remove(&pa).is_none() {
                return Err(AgxMemError::OutOfBounds);
            }
            self.pages.borrow_mut().remove(&pa);
            Ok(())
        }

        fn read_bytes(&self, pa: u64, dst: &mut [u8]) -> Result<(), AgxMemError> {
            let mut cur_pa = pa;
            let mut written = 0;
            while written < dst.len() {
                let pages = self.pages.borrow();
                let page = pages.get(&(cur_pa & !0x3fff)).ok_or(AgxMemError::OutOfBounds)?;
                let off = (cur_pa & 0x3fff) as usize;
                let chunk = (0x4000 - off).min(dst.len() - written);
                dst[written..written + chunk].copy_from_slice(&page[off..off + chunk]);
                cur_pa += chunk as u64;
                written += chunk;
            }
            Ok(())
        }

        fn write_bytes(&mut self, pa: u64, src: &[u8]) -> Result<(), AgxMemError> {
            if let Some(remaining) = self.fail_write_after {
                self.fail_write_after = remaining.checked_sub(1);
                if remaining == 0 { return Err(AgxMemError::Fault); }
            }
            let mut cur_pa = pa;
            let mut read = 0;
            while read < src.len() {
                let mut pages = self.pages.borrow_mut();
                let page = pages.get_mut(&(cur_pa & !0x3fff)).ok_or(AgxMemError::OutOfBounds)?;
                let off = (cur_pa & 0x3fff) as usize;
                let chunk = (0x4000 - off).min(src.len() - read);
                page[off..off + chunk].copy_from_slice(&src[read..read + chunk]);
                cur_pa += chunk as u64;
                read += chunk;
            }
            Ok(())
        }

        fn clean_invalidate(&mut self, pa: u64, len: usize) {
            self.cache_cleans.push((pa, len));
            self.dsb_sy();
        }

        fn invalidate_range(&mut self, pa: u64, len: usize) {
            self.cache_invalidates.push((pa, len));
            self.dsb_sy();
        }

        fn dsb_sy(&self) {
            self.dsb_count.set(self.dsb_count.get() + 1);
        }

        fn read_u64(&self, pa: u64) -> Result<u64, AgxMemError> {
            if (pa & 7) != 0 {
                return Err(AgxMemError::Unaligned);
            }
            self.descriptor_reads.set(self.descriptor_reads.get() + 1);
            let mut buf = [0u8; 8];
            self.read_bytes(pa, &mut buf)?;
            Ok(u64::from_le_bytes(buf))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mock::{MockAgxMmio, MockUatMemory};
    use super::*;

    #[test]
    fn reserved_spans_and_perf_states_match_spec() {
        assert_eq!(GPTBAT_PA >> 14, u64::from(GPTBAT_PFN));
        assert!(overlaps_reserved_agx_span(GPTBAT_PA, 0x4000));
        assert!(overlaps_reserved_agx_span(IOP_GFX_TEXT_PA + 0x1000, 0x1000));
        assert!(overlaps_reserved_agx_span(SAPT_CARVEOUT_PA, 0x8000));
        assert!(!overlaps_reserved_agx_span(0x100_0000_0000, 0x4000));

        assert_eq!(T8132_PERF_STATES.len(), PERF_STATE_COUNT);
        assert_eq!(T8132_PERF_STATES[0], PerfState { freq_mhz: 0, volt_mv: 125 });
        assert_eq!(T8132_PERF_STATES[GPU_PERF_BASE_PSTATE], PerfState { freq_mhz: 796, volt_mv: 670 });
        assert_eq!(T8132_PERF_STATES[15], PerfState { freq_mhz: 1578, volt_mv: 1025 });
        assert_eq!(
            T8132_PERF_STATES[3].to_le_tuple(),
            [0x00, 0xff, 0x71, 0x2f, 0x9e, 0x02, 0x00, 0x00]
        );
    }

    #[test]
    fn gfx_irq_record_binds_to_its_boot() {
        let record = GfxIrqRecord { handoff_crc: 0x1234_5678, arm: 0xffff_8000_0001_0000, wait: 0xffff_8000_0001_0040, vsync: 0 };
        let bytes = record.to_bytes();
        assert_eq!(bytes[..12], *b"MKPGIQ01\x78\x56\x34\x12");
        assert_eq!(GfxIrqRecord::parse(&bytes, 0x1234_5678), Some(record));
        assert_eq!(GfxIrqRecord::parse(&bytes, 0x1234_5679), None, "a record from another boot");
        assert_eq!(GfxIrqRecord::parse(&bytes[..39], 0x1234_5678), None);
        let mut idle = record;
        idle.wait = 0;
        assert_eq!(GfxIrqRecord::parse(&idle.to_bytes(), 0x1234_5678), None);
    }

    #[test]
    fn gfx_asc_irq_order_and_handoff_magic() {
        assert_eq!(GFX_ASC_INTERRUPTS, [0x3e1, 0x3e2, 0x3e3, 0x3e4]);
        assert_eq!(GFX_ASC_INTERRUPTS[0], GFX_ASC_IRQ_SEND_EMPTY);
        assert_eq!(GFX_ASC_INTERRUPTS[1], GFX_ASC_IRQ_SEND_NOT_EMPTY);
        assert_eq!(GFX_ASC_INTERRUPTS[2], GFX_ASC_IRQ_RECV_EMPTY);
        assert_eq!(GFX_ASC_INTERRUPTS[3], GFX_ASC_IRQ_RECV_NOT_EMPTY);

        // The magic is the first little-endian u64 of the handoff region, which stays reserved.
        assert_eq!(GFX_HANDOFF_MAGIC.to_le_bytes(), [0x02, 0, 0, 0, 0, 0, 0x1d, 0x4b]);
        assert!(overlaps_reserved_agx_span(GFX_HANDOFF_PA, 8));

        let mut mem = MockUatMemory::new(0x1_0000_0000);
        mem.reserve_fixed_region(GFX_HANDOFF_PA, GFX_HANDOFF_SIZE);
        mem.write_u64(GFX_HANDOFF_PA, GFX_HANDOFF_MAGIC).unwrap();
        assert_eq!(mem.read_u64(GFX_HANDOFF_PA).unwrap(), 0x4b1d_0000_0000_0002);
    }

    #[test]
    fn unreadable_gpc_state_skips_fault_registers() {
        let mmio = MockAgxMmio::new();
        mmio.set(FNDR_GPC_PSTATE_CTL, 7);
        mmio.set_fault_offset(Some(FNDR_GPC_PSTATE_CTL));
        assert_eq!(SgxRegs::new(&mmio).fault_if_powered(), None);
        assert!(mmio.reads().is_empty());
    }

    #[test]
    fn sgx_fender_and_paged_memory() {
        let mmio = MockAgxMmio::new();
        mmio.set(SGX_FENDER_CONTROL, 0x1);
        mmio.set(FNDR_GPC_PSTATE_CTL, 0xab3);
        mmio.set(FNDR_GPC_IRQ_ENABLE, FNDR_GPC_IRQ_ENABLE_ALL);
        mmio.set(FNDR_GPC_IRQ_STATUS, 0x5);
        mmio.set_fault_offset(Some(SGX_FENDER_CONTROL));

        let sgx = SgxRegs::new(&mmio);
        assert_eq!(sgx.read_gpc_pstate(), 3);
        assert_eq!(mmio.checked_r32(SGX_FENDER_CONTROL), Err(AgxMemError::Fault));
        mmio.set_fault_offset(None);

        sgx.disable_dynamic_fender_gating();
        assert_eq!(mmio.get(SGX_FENDER_CONTROL), 0x5);
        sgx.enable_dynamic_fender_gating();
        assert_eq!(mmio.get(SGX_FENDER_CONTROL), 0x1);

        assert_eq!(sgx.mask_and_clear_fender_irqs(), FNDR_GPC_IRQ_ENABLE_ALL);
        assert_eq!(mmio.get(FNDR_GPC_IRQ_STATUS), 0);
        assert_eq!(mmio.get(FNDR_GPC_IRQ_ENABLE), 0);

        let mut mem = MockUatMemory::new(0x1_0000_0000);
        let p0 = mem.alloc_page_16k().unwrap();
        let _p1 = mem.alloc_page_16k().unwrap();
        mem.write_bytes(p0 + 0x3ffc, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let mut out = [0u8; 8];
        mem.read_bytes(p0 + 0x3ffc, &mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(mem.read_u32_coherent(p0 + 0x3ffc).unwrap(), u32::from_le_bytes([1, 2, 3, 4]));
        assert!(!mem.cache_invalidates.is_empty());
    }
}
