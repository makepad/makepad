//! The bare-metal NVIDIA Blackwell driver of MakepadOS: no `nvidia.ko`, no `libcuda`, no
//! `.cubin`. It brings up GSP-RM from its firmware image (`gsp_boot`), talks to it over the
//! RPC queues (`gsp_rpc`), builds the GPU's page tables itself (`mmu`), moves memory with the
//! copy engine (`ce`) and launches Slice 3A's SASS through a QMDV05 (`qmd`, `pushbuf`,
//! `launch`).
//!
//! Everything it needs from the machine goes through `NvTransport` (`transport`): MakepadOS
//! implements it over `KernelPalTable` v4, the host tests over the in-process Mock-Blackwell
//! device (`mock_hw`, feature `mock-hw`), which `makepad-kvm --mock-nv` also puts on a real
//! PCIe bus for the KVM gate.
//!
//! On top of single launches: kernels as raw `MKPSASS1` containers (`kernel_bin`), a batched
//! command buffer that submits many dispatches and copies behind one doorbell, and command
//! graphs captured into VRAM and replayed with one doorbell each (`cmd`).
//!
//! Per-domain isolation (Slice 4B): every domain that uses the GPU gets a channel of its own on
//! an address space of its own (`create_domain_channel`). Its address space maps only its own
//! VRAM (`map_domain_vram`) and its own rings, the rings and the kernels' code read-only (GPU
//! W^X), so a kernel can reach nothing else: a stray address is a GPU MMU fault, and the
//! `RC_TRIGGERED` it raises names the channel, which stops alone (`poll_events`).
//!
//! Numbers the public headers did not settle for this driver are marked "Layer B confirms":
//! the mock and the driver agree on them, and `tools/nv_vfio_bringup.sh` checks them on GB202.

pub mod ce;
pub mod cmd;
pub mod disp;
pub mod disp_aux;
pub mod disp_gb202;
pub mod disp_multi;
pub mod eng3d;
mod gb202_runtime;
pub use gb202_runtime::VideoBoostJob;
pub mod gfx_bin;
pub mod gpu_exec;
pub mod gsp_boot;
pub mod gsp_rpc;
pub mod kernel_bin;
pub mod launch;
#[cfg(any(test, feature = "mock-hw"))]
pub mod mock_3d;
#[cfg(any(test, feature = "mock-hw"))]
pub mod mock_disp;
#[cfg(any(test, feature = "mock-hw"))]
pub mod mock_disp_aux;
#[cfg(any(test, feature = "mock-hw"))]
pub mod mock_hw;
pub mod mmu;
pub mod nvdec;
pub mod nvenc;
pub mod nvenc_gb202;
mod output;
pub mod pushbuf;
pub mod qmd;
pub mod qmd_gb202;
pub mod recovery;
pub mod regs;
pub mod surface;
pub mod tic;
pub mod transport;

pub use disp::{DispClassSet, FirmwareMode, ScanoutRefusal, ScanoutState};
pub use gsp_boot::{
    run_gb202_m1a_trial, run_gb202_m1d_trial, run_gb202_m2_trial, run_gb202_m3_trial,
    run_gb202_m4a_trial, run_gb202_m4b_trial, GspBootMode,
};
pub use launch::NvKernel;
pub use output::OutputMode;
pub use makepad_os_core::gpu_types::{GpuPtr, PipelineId};
pub use transport::{DmaAlloc, DmaBuf, NvTransport, PcieBusInfo, PcieTopology};
#[cfg(any(test, feature = "mock-hw"))]
pub use transport::SimNvTransport;

use gsp_rpc::{le32, le64, put32, put64, GspRpcChannel};
use makepad_os_core::abi::PciDeviceDesc;
use makepad_os_core::pci::{PCI_CMD_BUS_MASTER, PCI_CMD_INTX_DISABLE, PCI_CMD_MEM_SPACE, PCI_COMMAND, PCI_VENDOR_NVIDIA};
pub use mmu::VirtualVramAlloc;
use mmu::{GmmuAperture, GpuPageSize, GpuVas, VirtualVram, VramAllocator, VramFrames, FRAME_BYTES};
use regs::*;
use std::collections::BTreeMap;
use std::sync::atomic::{fence, Ordering};
use transport::DmaBuf as Buf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NvError {
    NoDevice,
    UnsupportedArch(u32),
    Pci(i32),
    DmaOutOfMemory,
    VramOutOfMemory,
    FirmwareBad(&'static str),
    GspTimeout(&'static str),
    Fsp(gsp_boot::gb202::fsp::FspError),
    FmcTimeout { mailbox: [u32; 2], security: u32 },
    SequencerRejected { opcode: u32, addr: u32 },
    GspRpc { function: u32, status: u32 },
    CopyMismatch { buffer: &'static str, offset: usize, expected: u8, actual: u8 },
    Mmu(&'static str),
    InvalidArg(&'static str),
    SassCompile(String),
    /// The firmware's ABI is not one this driver may boot (`gsp_boot::resolve_abi_profile`).
    FirmwareAbiMismatch { detected: String, detail: &'static str },
    /// A display's DDC/CI or E-DDC over its AUX channel, and its EDID (`disp_aux`).
    Ddc(makepad_os_core::ddc_ci::DdcError),
    Edid(makepad_os_core::edid::EdidError),
}

impl core::fmt::Display for NvError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            NvError::NoDevice => write!(f, "no NVIDIA device"),
            NvError::UnsupportedArch(b) => write!(f, "unsupported GPU (NV_PMC_BOOT_42 {b:#010x})"),
            NvError::Pci(e) => write!(f, "PCI error {e}"),
            NvError::DmaOutOfMemory => write!(f, "out of DMA memory"),
            NvError::VramOutOfMemory => write!(f, "out of VRAM"),
            NvError::FirmwareBad(s) => write!(f, "GSP firmware or protocol: {s}"),
            NvError::GspTimeout(s) => write!(f, "timed out waiting for {s}"),
            NvError::Fsp(e) => write!(f, "GB202 FSP error {e:?}"),
            NvError::FmcTimeout { mailbox, security } => write!(f, "FMC timeout mailbox={mailbox:#x?} HWCFG2={security:#010x}"),
            NvError::SequencerRejected { opcode, addr } => write!(f, "GSP sequencer rejected opcode={opcode} addr={addr:#010x}"),
            NvError::GspRpc { function, status } => write!(f, "GSP-RM RPC {function} failed with status {status:#x}"),
            NvError::CopyMismatch { buffer, offset, expected, actual } =>
                write!(f, "GB202 {buffer} byte {offset:#x} expected {expected:#04x}, observed {actual:#04x}"),
            NvError::Mmu(s) => write!(f, "GPU MMU: {s}"),
            NvError::InvalidArg(s) => write!(f, "invalid argument: {s}"),
            NvError::SassCompile(s) => write!(f, "SASS compile: {s}"),
            NvError::FirmwareAbiMismatch { detected, detail } => write!(f, "GSP firmware ABI mismatch ({detected}): {detail}"),
            NvError::Ddc(e) => write!(f, "display DDC: {e:?}"),
            NvError::Edid(e) => write!(f, "display EDID: {e:?}"),
        }
    }
}

/// The GPU generation, from `NV_PMC_BOOT_42`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuArch {
    Ampere,
    Hopper,
    Ada,
    BlackwellGb10x,
    BlackwellGb20x,
}

impl GpuArch {
    pub fn from_boot42(boot42: u32) -> Result<GpuArch, NvError> {
        Ok(match boot42_arch(boot42) {
            NV_ARCH_AMPERE => GpuArch::Ampere,
            NV_ARCH_HOPPER => GpuArch::Hopper,
            NV_ARCH_ADA => GpuArch::Ada,
            NV_ARCH_BLACKWELL_GB10X => GpuArch::BlackwellGb10x,
            NV_ARCH_BLACKWELL_GB20X => GpuArch::BlackwellGb20x,
            _ => return Err(NvError::UnsupportedArch(boot42)),
        })
    }

    /// Hopper and Blackwell boot GSP-FMC from the RISC-V BootROM; Ampere and Ada need the
    /// SEC2 booter first.
    pub fn boot_mode(self) -> GspBootMode {
        match self {
            GpuArch::Ampere | GpuArch::Ada => GspBootMode::LegacySec2Booter,
            _ => GspBootMode::BlackwellFmc,
        }
    }
}

/// What the probe and GSP-RM told the driver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuInfo {
    pub pci: PciDeviceDesc,
    pub boot0: u32,
    pub boot42: u32,
    pub arch: GpuArch,
    pub boot_mode: GspBootMode,
    pub vram_bytes: u64,
    pub sm_count: u32,
    pub cc_major: u32,
    pub cc_minor: u32,
    pub compute_class: u32,
    pub copy_class: u32,
    pub gpfifo_class: u32,
    pub usermode_class: u32,
    /// The best 3D class the GPU lists (`regs::THREED_CLASSES`). None: no 3D object can be
    /// made (`ensure_3d` is refused); compute and copies work all the same.
    pub threed_class: Option<u32>,
    /// The newest NVENC hardware video encoder class the GPU lists (`regs::NVENC_CLASSES`).
    pub nvenc_class: Option<u32>,
    /// The newest display class set the GPU lists whose window scans a surface by address
    /// (`disp::DISP_CLASS_SETS`), or why there is none: then `ensure_scanout` is refused and
    /// frames are copied to the firmware's framebuffer.
    pub disp: Result<DispClassSet, ScanoutRefusal>,
    /// BAR0 offset of the usermode doorbell page.
    pub usermode_offset: u32,
    pub chid: u32,
    pub work_submit_token: u32,
}

/// Sizes and time limits. `mock()` keeps a KVM guest's DMA under 2 MiB; `bare_metal()` is
/// what a real GB202 gets.
#[derive(Clone, Copy, Debug)]
pub struct NvConfig {
    pub cmdq_bytes: usize,
    pub msgq_bytes: usize,
    pub log_bytes: usize,
    pub rpc_timeout_ms: u32,
    pub boot_timeout_ms: u32,
    /// Maximum RM heap or GB202 dynamic frame pool, subject to firmware and display reservations.
    pub vram_heap_bytes: u64,
    pub gpfifo_entries: u32,
    pub pushbuf_bytes: usize,
    /// Channel 0's 3D pushbuffer ring, made by `ensure_3d` (at least 4 KiB).
    pub threed_pushbuf_bytes: usize,
    pub qmd_ring_bytes: usize,
    pub cbuf0_ring_bytes: usize,
    /// Coherent staging capacity. Bulk uploads alternate between its two halves.
    pub staging_bytes: usize,
    /// Where the GSP's logs go when a boot fails (the serial console under MakepadOS).
    pub log_sink: Option<fn(&str)>,
    /// The synthetic firmware may boot (the Mock-Blackwell only; never on real silicon).
    pub allow_mock_firmware: bool,
}

impl NvConfig {
    pub fn mock() -> NvConfig {
        NvConfig {
            cmdq_bytes: 64 << 10,
            msgq_bytes: 64 << 10,
            log_bytes: 16 << 10,
            rpc_timeout_ms: 2000,
            boot_timeout_ms: 5000,
            vram_heap_bytes: 256 << 20,
            gpfifo_entries: 4096,
            pushbuf_bytes: 64 << 10,
            threed_pushbuf_bytes: 16 << 10,
            qmd_ring_bytes: 16 << 10,
            cbuf0_ring_bytes: 64 << 10,
            staging_bytes: 256 << 10,
            log_sink: None,
            allow_mock_firmware: true,
        }
    }

    pub fn bare_metal() -> NvConfig {
        NvConfig {
            cmdq_bytes: 4 << 20,
            msgq_bytes: 4 << 20,
            log_bytes: 64 << 10,
            rpc_timeout_ms: 10_000,
            boot_timeout_ms: 30_000,
            vram_heap_bytes: u64::MAX,
            threed_pushbuf_bytes: 256 << 10,
            staging_bytes: 16 << 20,
            allow_mock_firmware: false,
            ..NvConfig::mock()
        }
    }

    /// Use the available framebuffer and a 64 MiB staging ring for weight uploads.
    pub fn bare_metal_llm() -> NvConfig {
        NvConfig { vram_heap_bytes: u64::MAX, staging_bytes: 64 << 20, ..Self::bare_metal() }
    }

    fn usable_framebuffer(framebuffer: u64) -> u64 {
        let reserve = (512 << 20).min((framebuffer / 4).max(2 << 20));
        framebuffer.saturating_sub(reserve)
    }

    fn heap_budget(&self, framebuffer: u64) -> u64 {
        self.vram_heap_bytes.min(Self::usable_framebuffer(framebuffer)) / FRAME_BYTES * FRAME_BYTES
    }
}

impl Default for NvConfig {
    fn default() -> Self {
        NvConfig::bare_metal()
    }
}

/// A domain's channel (`NvDevice::create_domain_channel`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DomainChannelId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalLayout {
    stride: u64,
    bytes: u64,
    sms: u32,
    physical: bool,
}

impl LocalLayout {
    fn new(thread: u32, sms: u32, physical: bool) -> Result<Self, NvError> {
        // gb202-compute-3d §2.1: two SMs per TPC, 32 KiB stride granularity.
        let (per_unit, align) = if physical { (2, 32768) } else { (1, 4096) };
        if thread == 0 || sms == 0 || (physical && (sms > 0x1ff || thread > 0xffff0)) {
            return Err(NvError::InvalidArg("invalid local memory size or SM count"));
        }
        let thread = u64::from(thread).next_multiple_of(16);
        let stride = (thread * 1536 * u64::from(per_unit)).next_multiple_of(align);
        let bytes = stride.checked_mul(u64::from(sms.div_ceil(per_unit))).ok_or(NvError::VramOutOfMemory)?;
        Ok(Self { stride, bytes, sms, physical })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalStore {
    ptr: GpuPtr,
    layout: LocalLayout,
}

impl LocalStore {
    fn bind(self, pb: &mut pushbuf::PushBuf) {
        let (shared, local) = if self.layout.physical {
            (gb202_runtime::SHADER_SHARED_WINDOW, gb202_runtime::SHADER_LOCAL_WINDOW)
        } else {
            (regs::GPU_VA_SHARED_WINDOW, regs::GPU_VA_LOCAL_WINDOW)
        };
        pb.setup_compute_windows(shared, local, self.ptr.0, self.layout.stride, self.layout.sms);
    }
}

/// A domain's channel: its own address space, GPFIFO, pushbuffer, semaphore page, USERD, QMD
/// and constant-bank rings, fences, fault state, and the VRAM it may reach.
pub(crate) struct DomainChannel<'a, T: NvTransport> {
    pub chid: u32,
    pub token: u32,
    pub h_vaspace: u32,
    pub h_channel: u32,
    pub h_compute: u32,
    pub h_copy: u32,
    pub vas: GpuVas<'a, T>,
    pub chan: pushbuf::Channel<'a, T>,
    pub qmd_ring: GpuBuf<'a, T>,
    pub qmd_put: usize,
    pub cbuf0_ring: GpuBuf<'a, T>,
    pub cbuf0_put: usize,
    pub next_fence: u64,
    pub last_fence: u64,
    pub faulted: Option<u64>,
    /// Tracked VRAM mappings `(va, len)` in `vas` so destroy unmaps cleanly.
    pub vram_maps: BTreeMap<u64, u64>,
    graph_refs: usize,
    local: Option<LocalStore>,
    /// Pinned mappings in `vas`, by `PinnedId`: where and how long.
    pub pinned_maps: BTreeMap<u32, (u64, u64)>,
    /// Private DMA pages have no channel 0 mapping and stay with an orphaned channel.
    private_pinned: BTreeMap<u32, std::sync::Arc<gpu_exec::DomainPages<'a, T>>>,
    /// RM refused to free it (`destroy_domain_channel`), so it may still run: it takes no more
    /// work and keeps its id, hardware channel, RM handles (0 once freed), mappings and DMA.
    pub orphaned: bool,
    /// Its 3D object and 3D pushbuffer ring, once the domain asked for one (`ensure_domain_3d`).
    pub threed: Option<Chan3d<'a, T>>,
}

/// A channel's 3D engine object and the pushbuffer ring its 3D methods go through. Made on
/// first use: a channel that only computes has none.
pub(crate) struct Chan3d<'a, T: NvTransport> {
    /// The RM handle of the 3D object (0 once RM freed it).
    pub h_3d: u32,
    pub ring: GpuBuf<'a, T>,
    pub put: usize,
    /// The class is bound on subchannel 0 and holds its start state.
    pub bound: bool,
}

/// How GSP-RM schedules a channel against the others (`NvDevice::set_channel_priority`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelPriority {
    Normal,
    High,
}

/// A domain channel's sizes: 512 GPFIFO entries and a 4 KiB pushbuffer (a launch is a few
/// dozen words), 16 QMDs and 16 KiB of constant banks before the rings wrap.
pub const DOMAIN_GPFIFO_ENTRIES: u32 = 512;
pub const DOMAIN_PUSHBUF_BYTES: usize = 4 << 10;
pub const DOMAIN_QMD_RING_BYTES: usize = 4 << 10;
pub const DOMAIN_CBUF0_RING_BYTES: usize = 16 << 10;
/// A domain's 3D pushbuffer ring (`ensure_domain_3d`): 4096 words before it wraps.
pub const DOMAIN_3D_PUSHBUF_BYTES: usize = 16 << 10;
/// The smallest 3D pushbuffer ring: four times the longest method `Push3d` writes.
pub const MIN_3D_PUSHBUF_BYTES: usize = 4 << 10;
/// The first RM handle a domain channel's objects get.
pub const H_DOMAIN_BASE: u32 = 0xC1D1_0000;

/// RM object handles: one client, everything else under it.
pub const H_CLIENT: u32 = 0xC1D0_0001;
pub const H_DEVICE: u32 = 0xC1D0_0002;
pub const H_SUBDEVICE: u32 = 0xC1D0_0003;
pub const H_VASPACE: u32 = 0xC1D0_0004;
pub const H_VRAM: u32 = 0xC1D0_0005;
pub const H_CHANNEL: u32 = 0xC1D0_0006;
pub const H_COMPUTE: u32 = 0xC1D0_0007;
pub const H_COPY: u32 = 0xC1D0_0008;
pub const H_USERMODE: u32 = 0xC1D0_0009;
/// Channel 0's 3D object (`ensure_3d`).
pub const H_3D: u32 = 0xC1D0_000A;
/// Channel 0's NVENC hardware video encoder object (`ensure_nvenc`).
pub const H_NVENC: u32 = 0xC1D0_000B;

/// The GPU virtual address space: system-memory buffers low, the VRAM heap high.
pub const GPU_VA_BASE: u64 = 0x1_0000_0000;
pub const GPU_VA_END: u64 = 0x100_0000_0000;
pub const GPU_VA_VRAM: u64 = 0x80_0000_0000;

/// `GET_GSP_STATIC_INFO`'s reply (this driver's subset; Layer B confirms the layout).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GspStaticInfo {
    pub fb_size: u64,
    pub sm_count: u32,
    pub cc_major: u32,
    pub cc_minor: u32,
    pub usermode_offset: u32,
}

/// An R570 framebuffer region. The limit is inclusive and protected regions
/// are firmware owned. Discovery alone does not grant allocation rights.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct R570FbRegion {
    pub base: u64,
    pub limit: u64,
    pub reserved: u64,
    pub performance: u32,
    pub support_compressed: bool,
    pub support_iso: bool,
    pub b_protected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct R570StaticInfo {
    pub reply_len: usize,
    pub anchor_f: usize,
    pub fb_length: u64,
    pub gpu_name: String,
    pub bar1_pde_base: u64,
    pub bar2_pde_base: u64,
    pub non_wpr_heap_offset: u64,
    pub frts_offset: u64,
    pub fb_regions: Vec<R570FbRegion>,
}

impl R570StaticInfo {
    /// nvidia.gb202-gsp r4. Prefer the verified 570.144 offset and require
    /// both independently observed capacity and a terminated product name.
    pub fn parse(reply: &[u8], fb_bytes: u64) -> Result<Self, NvError> {
        const PREFIX: usize = 1120;
        const BLOCK: usize = 432;
        const EXPECTED: usize = 1224;
        if reply.len() < PREFIX + BLOCK || fb_bytes == 0 {
            return Err(NvError::FirmwareBad("short R570 static info or missing FB capacity"));
        }
        let count = le32(reply, 344) as usize;
        if count > 16 {
            return Err(NvError::FirmwareBad("excess R570 FB regions"));
        }
        let mut fb_regions = Vec::with_capacity(count);
        for row in reply[352..352 + count * 48].chunks_exact(48) {
            let base = le64(row, 0);
            let limit = le64(row, 8);
            if base > limit || limit >= fb_bytes {
                return Err(NvError::FirmwareBad("R570 region outside physical FB"));
            }
            fb_regions.push(R570FbRegion {
                base, limit, reserved: le64(row, 16), performance: le32(row, 24),
                support_compressed: row[28] != 0, support_iso: row[29] != 0, b_protected: row[30] != 0,
            });
        }
        let identify = |f: usize| {
            let block = reply.get(f..f + BLOCK)?;
            if le64(block, 0) != fb_bytes { return None; }
            let name = &block[36..100];
            let name = &name[..name.iter().position(|&b| b == 0)?];
            if !name.first()?.is_ascii_graphic() || !name.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
                return None;
            }
            Some((f, core::str::from_utf8(name).ok()?.to_owned()))
        };
        let (f, gpu_name) = if let Some(found) = identify(EXPECTED) {
            found
        } else {
            let mut candidates = (PREFIX..=reply.len() - BLOCK).step_by(8).filter_map(identify);
            let found = candidates.next().ok_or(NvError::FirmwareBad("R570 static info FB/name anchor missing"))?;
            if candidates.next().is_some() {
                return Err(NvError::FirmwareBad("ambiguous R570 static info FB/name anchor"));
            }
            found
        };
        Ok(Self {
            reply_len: reply.len(), anchor_f: f, fb_length: le64(reply, f), gpu_name, fb_regions,
            bar1_pde_base: le64(reply, f + 312), bar2_pde_base: le64(reply, f + 320),
            non_wpr_heap_offset: le64(reply, f + 416), frts_offset: le64(reply, f + 424),
        })
    }

    fn log(&self, sink: fn(&str)) {
        sink(&format!("GB202 static info bytes={} F={} FB={:#x} name={}", self.reply_len, self.anchor_f, self.fb_length, self.gpu_name));
        sink(&format!("GB202 PDE BAR1={:#x} BAR2={:#x} nonWprHeapOffset={:#x} frtsOffset={:#x} regions={}",
            self.bar1_pde_base, self.bar2_pde_base, self.non_wpr_heap_offset, self.frts_offset, self.fb_regions.len()));
        for (index, region) in self.fb_regions.iter().enumerate() {
            sink(&format!("GB202 FB[{index}] {region:x?}"));
        }
    }
}

/// GB202 offscreen proof, nvidia.gb202-gsp r19. Publish one GPFIFO entry
/// after binding the host page directory and obtaining a work submit token.
pub mod gb202_copy {
    use super::gsp_boot::{gb202::boot::resources::is_pri_invalid, validate_dma, PAGE};
    use super::gsp_rpc::gb202::{mmu_v3::PageTables, rm::ChannelMemory};
    use super::pushbuf::{PushBuf, GP_ENTRY_VA_BITS, SUBCH_COPY, USERD_GP_GET, USERD_GP_PUT};
    use super::regs::{BLACKWELL_DMA_COPY_B, NV_USERMODE_NOTIFY_CHANNEL_PENDING};
    use super::{ce, mmu, DmaBuf, GpuPtr, NvError, NvTransport};
    use std::sync::atomic::{fence, Ordering};

    pub const BYTES: usize = 64 * 1024;
    pub(crate) const VA_BASE: u64 = 0x0020_0000;
    pub const FENCE: u64 = 0xdead_beef_cafe_1d01;
    const GUARD: u8 = 0xa5;
    const USERMODE: u32 = 0x00bb_0000;
    const TIME_0: u32 = USERMODE + 0x80;
    const TIME_1: u32 = USERMODE + 0x84;

    /// GPU virtual addresses in the copy window, excluding host guard pages.
    pub struct CopyVas {
        pub src: GpuPtr,
        pub vram_a: GpuPtr,
        pub vram_b: GpuPtr,
        pub dst: GpuPtr,
        pub semaphore: GpuPtr,
    }

    impl CopyVas {
        /// Encode the three flushed one-line copies followed by a 64-bit
        /// wait-for-idle release on the host subchannel.
        pub fn commands(&self) -> Result<PushBuf, NvError> {
            let path = [self.src.0, self.vram_a.0, self.vram_b.0, self.dst.0];
            let sem = self.semaphore.0;
            let limit = 1u64 << mmu::GMMU_VA_BITS;
            if sem == 0 || sem % 8 != 0 || sem > limit - 8 {
                return Err(NvError::InvalidArg("GB202 invalid semaphore GPU VA"));
            }
            for (i, &va) in path.iter().enumerate() {
                if va == 0 || va > limit - BYTES as u64
                    || (va < sem + 8 && sem < va + BYTES as u64)
                    || path[..i].iter().any(|&other| va.abs_diff(other) < BYTES as u64)
                {
                    return Err(NvError::InvalidArg("GB202 invalid or overlapping copy GPU VAs"));
                }
            }
            let mut pb = PushBuf::new();
            pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
            let n = BYTES as u32;
            for pair in path.windows(2) {
                let (src, dst) = (pair[0], pair[1]);
                pb.inc(SUBCH_COPY, ce::NVC9B5_OFFSET_IN_UPPER, &[
                    (src >> 32) as u32, src as u32, (dst >> 32) as u32, dst as u32, n, n, n, 1,
                ]);
                pb.inc(SUBCH_COPY, ce::NVC9B5_LAUNCH_DMA, &[ce::LAUNCH_DMA_TRANSFER_NON_PIPELINED
                    | ce::LAUNCH_DMA_FLUSH | ce::LAUNCH_DMA_SRC_PITCH | ce::LAUNCH_DMA_DST_PITCH]);
            }
            pb.sem_release(sem, FENCE, true);
            Ok(pb)
        }
    }

    // Mix the whole byte index so that exchanging two pages changes the data.
    fn pattern(i: usize) -> u8 {
        ((i as u32).wrapping_mul(0x9e37_79b9) >> 24) as u8
    }

    /// Keep the allocations pinned through channel teardown, including on a
    /// fence timeout. Only the data and semaphore allocations have guard pages.
    pub struct HostBuffers<'a, T: NvTransport> {
        tx: &'a T,
        src: DmaBuf<'a, T>,
        dst: DmaBuf<'a, T>,
        semaphore: DmaBuf<'a, T>,
        ring: DmaBuf<'a, T>,
        push: DmaBuf<'a, T>,
        userd: DmaBuf<'a, T>,
        instance: DmaBuf<'a, T>,
        pub(crate) tables: PageTables<'a, T>,
    }

    impl<'a, T: NvTransport> HostBuffers<'a, T> {
        pub fn prepare(tx: &'a T) -> Result<Self, NvError> {
            let host = Self {
                tx,
                src: DmaBuf::new(tx, BYTES + 2 * PAGE, 0)?,
                dst: DmaBuf::new(tx, BYTES + 2 * PAGE, 0)?,
                semaphore: DmaBuf::new(tx, 3 * PAGE, 0)?,
                ring: DmaBuf::new(tx, PAGE, 0)?,
                push: DmaBuf::new(tx, PAGE, 0)?,
                userd: DmaBuf::new(tx, PAGE, 0)?,
                instance: DmaBuf::new(tx, PAGE, 0)?,
                tables: PageTables::new(tx, VA_BASE)?,
            };
            validate_dma(&tx.pci_desc(), host.allocations())?;
            for buf in [&host.src, &host.dst, &host.semaphore] { buf.fill(0, buf.len(), GUARD)?; }
            for buf in [&host.ring, &host.push, &host.userd, &host.instance] {
                buf.fill(0, buf.len(), 0)?;
            }
            let mut data: Vec<u8> = (0..BYTES).map(pattern).collect();
            host.src.write(PAGE, &data)?;
            // Every untouched destination byte must fail verification.
            for byte in &mut data { *byte = !*byte; }
            host.dst.write(PAGE, &data)?;
            host.semaphore.write_u64(PAGE, 0)?;
            for buf in host.allocations() { buf.sync()?; }
            Ok(host)
        }

        pub(crate) fn buffers(&self) -> [&DmaBuf<'a, T>; 6] {
            [&self.src, &self.dst, &self.semaphore, &self.ring, &self.push, &self.userd]
        }

        pub(crate) fn allocations(&self) -> impl Iterator<Item = &DmaBuf<'a, T>> {
            self.buffers().into_iter().chain([&self.instance]).chain(self.tables.buffers())
        }

        pub(crate) fn channel_memory(&self, methods: &DmaBuf<'a, T>, method_bytes: u32) -> ChannelMemory {
            ChannelMemory { instance: self.instance.dma(), userd: self.userd.dma(), methods: methods.dma(), method_bytes }
        }

        /// Only after RM has released the previous channel and its CE.
        pub(crate) fn reset_channel_memory(&self, methods: &DmaBuf<'a, T>) -> Result<(), NvError> {
            for buf in [&self.instance, &self.userd, methods] {
                buf.fill(0, buf.len(), 0)?;
                buf.sync()?;
            }
            Ok(())
        }

        fn check_usermode(&self, log: Option<fn(&str)>) -> Result<(), NvError> {
            // Require two advancing samples within 10 ms. Retry a sample
            // spanning a timer rollover instead of accepting a torn count.
            let deadline = self.tx.monotonic_ns().saturating_add(10_000_000);
            let mut first = None;
            loop {
                let hi = self.tx.bar0_read32(TIME_1);
                let lo = self.tx.bar0_read32(TIME_0);
                let hi_after = self.tx.bar0_read32(TIME_1);
                if [hi, lo, hi_after].into_iter().any(is_pri_invalid) {
                    if let Some(log) = log {
                        log(&format!("[nv-m1d] usermode inaccessible TIME_1/0/1={hi:#010x}/{lo:#010x}/{hi_after:#010x}"));
                    }
                    return Err(NvError::InvalidArg("GB202 usermode timer inaccessible"));
                }
                if hi == hi_after {
                    let sample = u64::from(hi) << 32 | u64::from(lo);
                    let start = *first.get_or_insert(sample);
                    if sample > start {
                        if let Some(log) = log { log(&format!("[nv-m1d] usermode time={start:#018x}..{sample:#018x}")); }
                        return Ok(());
                    }
                }
                if self.tx.monotonic_ns() >= deadline {
                    if let Some(log) = log { log(&format!("[nv-m1d] usermode timer stalled TIME_0/1={lo:#010x}/{hi_after:#010x}")); }
                    return Err(NvError::GspTimeout("GB202 usermode timer advance"));
                }
                self.tx.delay_us(10);
            }
        }

        /// One cold channel submission. Publishing GPPut commits the work.
        pub(crate) fn submit(&self, vas: &CopyVas, push_va: u64, token: u32, log: Option<fn(&str)>,
            publishing: impl FnOnce()) -> Result<(), NvError> {
            let pb = vas.commands()?;
            let bytes = pb.bytes();
            if push_va == 0 || push_va & 3 != 0 || bytes.len() > PAGE
                || push_va > (1u64 << GP_ENTRY_VA_BITS) - bytes.len() as u64
            {
                return Err(NvError::InvalidArg("GB202 pushbuffer outside 40-bit GPFIFO range"));
            }
            self.userd.sync()?;
            let get = self.userd.read_u32(USERD_GP_GET)?;
            let put = self.userd.read_u32(USERD_GP_PUT)?;
            if get != 0 || put != 0 {
                if let Some(log) = log { log(&format!("[nv-m1d] unexpected cold USERD GPGet={get} GPPut={put}")); }
                return Err(NvError::InvalidArg("GB202 GPFIFO not at cold origin"));
            }
            self.check_usermode(log)?;
            self.push.write(0, &bytes)?;
            self.push.sync()?;
            // R570 GP_ENTRY1 uses bits 7:0 for VA[39:32] and 30:10 for
            // length in dwords. Leave reserved bits and SYNC clear.
            self.ring.write_u32(0, push_va as u32)?;
            self.ring.write_u32(4, (push_va >> 32) as u32 | (pb.words.len() as u32) << 10)?;
            self.ring.sync()?;
            fence(Ordering::SeqCst);
            publishing();
            self.userd.write_u32(USERD_GP_PUT, 1)?;
            // PAL v19 sync on this WB page includes clflush and mfence.
            self.userd.sync_range(USERD_GP_PUT, 4)?;
            fence(Ordering::SeqCst);
            // Drain the posted GPPut before the single usermode notification.
            let _flush = self.userd.read_u32(0)?;
            #[cfg(test)]
            crate::gsp_boot::m1d_tests::record_readback(self.userd.dma(), _flush, self.userd.read_u32(USERD_GP_PUT)?);
            self.tx.bar0_write32(USERMODE + NV_USERMODE_NOTIFY_CHANNEL_PENDING, token);
            if let Some(log) = log { log("[nv-m1d] doorbell rung"); }
            Ok(())
        }

        pub(crate) fn wait_for_fence(&self, log: Option<fn(&str)>) -> Result<(), NvError> {
            let deadline = self.tx.monotonic_ns().saturating_add(2_000_000_000);
            loop {
                self.semaphore.sync_range(PAGE, 8)?;
                let observed = self.semaphore.read_u64(PAGE)?;
                if observed == FENCE { return Ok(()); }
                if self.tx.monotonic_ns() >= deadline {
                    if let Some(log) = log {
                        // Snapshot USERD before disabling the channel. A failed
                        // diagnostic read must not hide the fence timeout.
                        let cursors = self.userd.sync_range(USERD_GP_GET, 8).and_then(|_| {
                            Ok((self.userd.read_u32(USERD_GP_GET)?, self.userd.read_u32(USERD_GP_PUT)?))
                        });
                        let userd = match cursors {
                            Ok((get, put)) => format!("GPGet={get:#010x} GPPut={put:#010x}"),
                            Err(err) => format!("unavailable ({err})"),
                        };
                        log(&format!("[nv-m1d] fence timeout USERD {userd} semaphore={observed:#018x} expected={FENCE:#018x}"));
                    }
                    return Err(NvError::GspTimeout("GB202 64-bit copy fence"));
                }
                self.tx.delay_us(200);
            }
        }

        /// Check the full payload against an independently regenerated pattern.
        /// A scribble on the source must never make corrupted output compare equal.
        pub(crate) fn verify(&self) -> Result<(), NvError> {
            let mut data = Vec::new();
            for (name, buf, size) in [("source", &self.src, BYTES), ("readback", &self.dst, BYTES),
                ("semaphore", &self.semaphore, 8)]
            {
                buf.sync()?;
                data.resize(buf.len(), 0);
                buf.read(0, &mut data)?;
                for (offset, &actual) in data.iter().enumerate() {
                    let expected = if !(PAGE..PAGE + size).contains(&offset) { GUARD }
                        else if size == 8 { FENCE.to_le_bytes()[offset - PAGE] }
                        else { pattern(offset - PAGE) };
                    if actual != expected {
                        return Err(NvError::CopyMismatch { buffer: name, offset, expected, actual });
                    }
                }
            }
            Ok(())
        }

        pub fn wait_and_verify(&self) -> Result<(), NvError> {
            self.wait_for_fence(None)?;
            self.verify()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::gsp_boot::gb202::fsp::tests::Channel;
        use crate::SimNvTransport;

        fn copy_vas() -> CopyVas {
            CopyVas {
                src: GpuPtr(0x1_0001_0000), vram_a: GpuPtr(0x2_0002_0000),
                vram_b: GpuPtr(0x3_0003_0000), dst: GpuPtr(0x4_0004_0000),
                semaphore: GpuPtr(0x5_0005_0000),
            }
        }

        #[test]
        fn cab5_three_linear_launches_and_full_host_release() {
            let mut va = copy_vas();
            let words = va.commands().unwrap().words;
            assert_eq!(&words[..2], &[0x2001_8000, 0xcab5]);
            for i in 0..3 {
                let src = i as u32 + 1;
                let dst = src + 1;
                assert_eq!(&words[2 + 11 * i..13 + 11 * i], &[
                    0x2008_8100, src, src << 16, dst, dst << 16, 65536, 65536, 65536, 1,
                    0x2001_80c0, 0x186,
                ]);
            }
            assert_eq!(&words[35..], &[0x2005_0017, 0x50000, 5, 0xcafe_1d01, 0xdead_beef, 0x0110_0001]);
            for invalid in [0, va.src.0 + 65535, va.vram_a.0, va.semaphore.0 - 8, (1 << 49) - 65535, u64::MAX] {
                va.dst = GpuPtr(invalid);
                assert!(va.commands().is_err());
            }
            va.dst = GpuPtr(va.vram_b.0 + 65536);
            assert!(va.commands().is_ok());
            va.semaphore = GpuPtr(3);
            assert!(va.commands().is_err());
        }

        #[test]
        fn r570_submission_requires_live_usermode_before_publishing_one_entry() {
            let tx = Channel::cold();
            let buffers = HostBuffers::prepare(&tx).unwrap();
            assert_eq!(buffers.buffers().map(|b| b.len() / PAGE), [18, 18, 3, 1, 1, 1]);
            let submit = |va| buffers.submit(&copy_vas(), va, 0x6789_abcd, None, || {});
            for invalid in [0, 1, (1 << 40) - 4, 1 << 40, u64::MAX] {
                assert!(submit(invalid).is_err());
            }
            let push = 0x12_3456_7000;
            buffers.userd.write_u32(0x88, 1).unwrap();
            assert!(submit(push).is_err());
            buffers.userd.write_u32(0x88, 0).unwrap();
            for (lo, hi) in [(0xbadf_5040, 0), (1, 0xbadf_4100), (u32::MAX, 0), (1, u32::MAX)] {
                tx.samples(0x00bb_0080, [lo]);
                tx.samples(0x00bb_0084, [hi]);
                assert!(matches!(submit(push), Err(NvError::InvalidArg(_))));
            }
            tx.samples(0x00bb_0080, [1]);
            tx.samples(0x00bb_0084, [0]);
            assert_eq!(submit(push), Err(NvError::GspTimeout("GB202 usermode timer advance")));
            assert_eq!(tx.monotonic_ns(), 10_000_000);
            assert_eq!(buffers.userd.read_u32(0x8c).unwrap(), 0);
            assert_eq!(buffers.ring.read_u64(0).unwrap(), 0);
            assert!(tx.writes.lock().unwrap().is_empty());

            // A torn timer sample followed by two stable samples.
            tx.samples(0x00bb_0080, [0, 1, 2]);
            tx.samples(0x00bb_0084, [0, 1]);
            submit(push).unwrap();
            assert_eq!(buffers.ring.read_u32(0).unwrap(), 0x3456_7000);
            assert_eq!(buffers.ring.read_u32(4).unwrap(), (41 << 10) | 0x12);
            assert_eq!(buffers.push.read_u32(40 * 4).unwrap(), 0x0110_0001);
            assert_eq!(buffers.userd.read_u32(0x8c).unwrap(), 1);
            assert!(submit(push).is_err());
            assert_eq!(*tx.writes.lock().unwrap(), [(0x00bb_0090, 0x6789_abcd)]);
        }

        #[test]
        fn readback_requires_both_fence_words_every_byte_and_intact_guards() {
            let tx = SimNvTransport::default();
            let buffers = HostBuffers::prepare(&tx).unwrap();
            let start = tx.monotonic_ns();
            buffers.semaphore.write_u32(PAGE, FENCE as u32).unwrap();
            assert!(matches!(buffers.wait_and_verify(), Err(NvError::GspTimeout(_))));
            assert_eq!(tx.monotonic_ns() - start, 2_000_000_000);
            assert_eq!(tx.live_dma_allocs(), 13); // method backing is allocated after the subdevice query
            buffers.semaphore.write_u64(PAGE, FENCE).unwrap();
            assert!(matches!(buffers.wait_and_verify(), Err(NvError::CopyMismatch { buffer: "readback", .. })));
            let mut data = vec![0; BYTES];
            buffers.src.read(PAGE, &mut data).unwrap();
            assert_ne!(data[..PAGE], data[PAGE..2 * PAGE]);
            buffers.dst.write(PAGE, &data).unwrap();
            buffers.wait_and_verify().unwrap();
            for (buf, pos) in [
                (&buffers.dst, PAGE), (&buffers.dst, PAGE + BYTES / 2), (&buffers.dst, PAGE + BYTES - 1),
                (&buffers.src, PAGE + 3), (&buffers.src, PAGE - 1), (&buffers.dst, PAGE + BYTES),
                (&buffers.semaphore, PAGE + 8),
            ] {
                let mut byte = [0];
                buf.read(pos, &mut byte).unwrap();
                buf.write(pos, &[!byte[0]]).unwrap();
                assert!(matches!(buffers.wait_and_verify(), Err(NvError::CopyMismatch { offset, .. }) if offset == pos));
                buf.write(pos, &byte).unwrap();
            }
            drop(buffers);
            assert_eq!(tx.live_dma_allocs(), 0);
        }
    }
}

#[cfg(test)]
mod r570_static_tests {
    use super::*;

    #[test]
    fn gb202_observed_2416_byte_reply_anchors_at_1224() {
        let fb = 32_607u64 << 20;
        let f = 1224;
        let mut bytes = vec![0; 2416];
        let regions: [(u64, u64, u64); 5] = [
            (0, 0x1ffff, 0x20000), (0x20000, 0x7e192ffff, 0),
            (0x7e1930000, 0x7e7b9ffff, 0x6270000), (0x7e7ba0000, 0x7e7bfffff, 0x60000),
            (0x7e7c00000, 0x7f5efffff, 0xe300000),
        ];
        bytes[344] = regions.len() as u8;
        for (row, (base, limit, reserved)) in bytes[352..].chunks_exact_mut(48).zip(regions) {
            row[..8].copy_from_slice(&base.to_le_bytes());
            row[8..16].copy_from_slice(&limit.to_le_bytes());
            row[16..24].copy_from_slice(&reserved.to_le_bytes());
        }
        bytes[424] = 10;
        bytes[428..431].copy_from_slice(&[1, 1, 0]);
        for (off, value) in [(0, fb), (312, 0x7e7996000), (320, 0x7e7ba2000),
            (416, 0x7e7c00000), (424, 0x7f4200000)]
        {
            bytes[f + off..f + off + 8].copy_from_slice(&value.to_le_bytes());
        }
        bytes[f + 36..f + 41].copy_from_slice(b"GB202");
        let info = R570StaticInfo::parse(&bytes, fb).unwrap();
        assert_eq!((info.reply_len, info.anchor_f, info.fb_length), (2416, f, 0x7f5f00000));
        assert_eq!((info.bar1_pde_base, info.bar2_pde_base), (0x7e7996000, 0x7e7ba2000));
        assert_eq!((info.non_wpr_heap_offset, info.frts_offset), (0x7e7c00000, 0x7f4200000));
        assert_eq!(info.fb_regions.len(), regions.len());
        for (row, bounds) in info.fb_regions.iter().zip(regions) {
            assert_eq!((row.base, row.limit, row.reserved), bounds);
        }
        let free = &info.fb_regions[1];
        assert!(free.support_compressed && free.support_iso && !free.b_protected);
        assert_eq!(free.performance, 10);
    }

    #[test]
    fn validates_region_extent_and_anchors_variable_static_reply() {
        let fb = 32u64 << 30;
        for f in [1216usize, 1240] {
            let mut bytes = vec![0; 2416 + f - 1216];
            bytes[344] = 1;
            for (off, value) in [(352, 4096), (360, fb - 1), (368, 512), (f, fb), (f + 312, 1),
                (f + 320, 2), (f + 416, 3), (f + 424, 4)]
            {
                bytes[off..off + 8].copy_from_slice(&value.to_le_bytes());
            }
            bytes[376] = 7;
            bytes[380..383].copy_from_slice(&[1, 0, 1]);
            bytes[f + 36..f + 41].copy_from_slice(b"GB202");
            let info = R570StaticInfo::parse(&bytes, fb).unwrap();
            assert_eq!((info.reply_len, info.anchor_f, info.fb_length, info.gpu_name.as_str()), (bytes.len(), f, fb, "GB202"));
            assert_eq!((info.bar1_pde_base, info.bar2_pde_base, info.non_wpr_heap_offset, info.frts_offset), (1, 2, 3, 4));
            assert_eq!(info.fb_regions, [R570FbRegion { base: 4096, limit: fb - 1, reserved: 512, performance: 7,
                support_compressed: true, support_iso: false, b_protected: true }]);
            assert!(R570StaticInfo::parse(&bytes, fb / 2).is_err());
            assert!(R570StaticInfo::parse(&bytes[..f + 431], fb).is_err());
            bytes[344] = 17;
            assert!(R570StaticInfo::parse(&bytes, fb).is_err());
            bytes[344] = 1;
            bytes[360..368].copy_from_slice(&fb.to_le_bytes());
            assert!(R570StaticInfo::parse(&bytes, fb).is_err());
            bytes[344] = 0;
            bytes[f + 36..f + 100].fill(b'A');
            assert!(R570StaticInfo::parse(&bytes, fb).is_err());
            bytes[f + 40] = 0;
            bytes[f + 37] = 0xff;
            assert!(R570StaticInfo::parse(&bytes, fb).is_err());
        }
    }
}

impl GspStaticInfo {
    pub const LEN: usize = 24;
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::new();
        put64(&mut v, self.fb_size);
        for w in [self.sm_count, self.cc_major, self.cc_minor, self.usermode_offset] {
            put32(&mut v, w);
        }
        v
    }
    pub fn from_bytes(b: &[u8]) -> Result<Self, NvError> {
        if b.len() < Self::LEN {
            return Err(NvError::FirmwareBad("a short GSP static info"));
        }
        Ok(GspStaticInfo { fb_size: le64(b, 0), sm_count: le32(b, 8), cc_major: le32(b, 12), cc_minor: le32(b, 16), usermode_offset: le32(b, 20) })
    }
}

/// One system-memory buffer the GPU reaches through the VAS.
pub struct GpuBuf<'a, T: NvTransport> {
    pub buf: Buf<'a, T>,
    pub va: u64,
}

/// A buffer of pinned, GPU-mapped coherent system memory (`NvDevice::alloc_pinned`): the CPU
/// reads and writes it in place, the GPU reaches it at `PinnedInfo::gpu_va`, no staging copy.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PinnedId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedInfo {
    pub id: PinnedId,
    pub gpu_va: GpuPtr,
    pub len: usize,
}

/// A kernel in the device's registry (`register_kernel`) and how many live `NvGraph`s
/// reference it (it cannot be unregistered while any does).
pub(crate) struct PipelineEntry {
    pub kernel: NvKernel,
    pub graph_refs: u32,
}

/// The driver's VRAM heap: one RM allocation, mapped in the VAS with 2 MiB pages and
/// sub-allocated in page extents.
pub struct VramHeap {
    pub phys: u64,
    pub size: u64,
    pub va: u64,
    /// Independent, naturally aligned regions on either side of the firmware surface.
    regions: Vec<(u64, VramAllocator)>,
    reserved: std::ops::Range<u64>,
}

impl VramHeap {
    fn new(phys: u64, size: u64, firmware: Option<disp::FwScanout>) -> Result<Self, NvError> {
        let mut regions = Vec::new();
        let overlap = if let Some(fw) = firmware.filter(|f| f.target == disp::SURFACE_TARGET_PHYSICAL_NVM) {
            let end = fw.address.checked_add(u64::from(fw.pitch) * u64::from(fw.h)).ok_or(NvError::FirmwareBad("firmware surface overflows VRAM"))?;
            let start = fw.address.saturating_sub(phys).min(size) & !4095;
            let end = end.saturating_sub(phys).min(size).next_multiple_of(4096);
            start..end
        } else {
            size..size
        };
        if overlap.start != 0 {
            regions.push((0, VramAllocator::new(overlap.start)));
        }
        // Each trailing region starts at a multiple of its size, so allocations aligned
        // within a region are equally aligned relative to GPU_VA_VRAM.
        let mut at = overlap.end;
        while at < size {
            let order = at.trailing_zeros().min(63 - (size - at).leading_zeros());
            let len = 1u64 << order;
            regions.push((at, VramAllocator::new(len)));
            at += len;
        }
        Ok(Self { phys, size, va: GPU_VA_VRAM, regions, reserved: overlap })
    }

    fn firmware_reserved(&self, fw: disp::FwScanout) -> bool {
        let Some(end) = fw.address.checked_add(u64::from(fw.pitch) * u64::from(fw.h)) else { return false };
        let start = fw.address.saturating_sub(self.phys).min(self.size);
        let end = end.saturating_sub(self.phys).min(self.size);
        start == end || (self.reserved.start <= start && end <= self.reserved.end)
    }

    fn allocation_at(&self, offset: u64) -> Option<(u64, u64)> {
        let index = self.regions.partition_point(|(base, _)| *base <= offset).checked_sub(1)?;
        let (base, region) = &self.regions[index];
        let (start, bytes) = region.allocation_at(offset - *base)?;
        Some((base + start, bytes))
    }

    fn contains(&self, offset: u64, bytes: u64) -> bool {
        offset.checked_add(bytes).is_some_and(|end| end <= self.size
            && (end <= self.reserved.start || offset >= self.reserved.end))
    }
}

impl VramFrames for VramHeap {
    fn take_frame(&mut self) -> Option<u64> {
        self.regions.iter_mut().find_map(|(base, region)| {
            region.take_block(FRAME_BYTES.trailing_zeros()).map(|offset| self.phys + *base + offset)
        })
    }

    fn return_frame(&mut self, physical: u64) {
        let offset = physical - self.phys;
        let index = self.regions.partition_point(|(base, _)| *base <= offset) - 1;
        let (base, region) = &mut self.regions[index];
        region.return_block(offset - *base, FRAME_BYTES.trailing_zeros());
    }

    fn available_bytes(&self) -> u64 {
        self.regions.iter().map(|(_, region)| region.free_bytes()).sum()
    }
}

pub(crate) struct MockState<'a, T: NvTransport> {
    irq_fence: Option<u32>,
    pub(crate) fence_irq_seq: u32,
    pub(crate) rpc: GspRpcChannel<'a, T>,
    pub(crate) boot: gsp_boot::GspBootState<'a, T>,
    /// RM objects in allocation order: `(parent, handle)`.
    pub(crate) objects: Vec<(u32, u32)>,
    pub(crate) vas: GpuVas<'a, T>,
    pub(crate) heap: VramHeap,
    virtual_vram: VirtualVram,
    pub(crate) chan: pushbuf::Channel<'a, T>,
    pub(crate) qmd_ring: GpuBuf<'a, T>,
    pub(crate) qmd_put: usize,
    pub(crate) cbuf0_ring: GpuBuf<'a, T>,
    pub(crate) cbuf0_put: usize,
    pub(crate) staging: ce::Staging<'a, T>,
    pub(crate) next_fence: u64,
    pub(crate) last_fence: u64,
    /// The channel stopped on an MMU fault (`RC_TRIGGERED`): nothing more runs on it.
    pub(crate) faulted: Option<u64>,
    pub(crate) pipelines: BTreeMap<u32, PipelineEntry>,
    pub(crate) next_pipeline: u32,
    pub(crate) pinned: BTreeMap<u32, std::sync::Arc<GpuBuf<'a, T>>>,
    pub(crate) next_pinned: u32,
    /// The local-memory (spill) backing store: its VRAM and bytes per SM.
    pub(crate) local_mem: Option<(GpuPtr, u64)>,
    /// The last value `BarrierAll` released on the semaphore page's scratch word.
    pub(crate) barrier_seq: u64,
    /// Every domain's channel, by `DomainChannelId`.
    pub(crate) domain_channels: BTreeMap<u32, DomainChannel<'a, T>>,
    pub(crate) next_domain: u32,
    /// The next RM handle a domain channel's object may get.
    pub(crate) next_rm_handle: u32,
    /// Channel 0's 3D object and ring, once `ensure_3d` made them.
    pub(crate) threed: Option<Chan3d<'a, T>>,
    /// Channel 0's NVENC hardware encoder object, once `ensure_nvenc` allocated it.
    pub(crate) nvenc: Option<nvenc::ChanNvenc>,
    /// The display's window channel and its fence (`ensure_scanout`).
    pub(crate) scanout: disp::Scanout<'a, T>,
    /// Heads 1.., the shared display roots and the sinks (`disp_multi`).
    pub(crate) multi: disp_multi::MultiScanout<'a, T>,
}

impl<T: NvTransport> MockState<'_, T> {
    /// Channel 0's buffers and every domain's private pages share one id space.
    fn next_pinned_key(&mut self) -> u32 {
        let mut key = self.next_pinned;
        while key == u32::MAX || self.pinned.contains_key(&key)
            || self.domain_channels.values().any(|d| d.private_pinned.contains_key(&key)) {
            key = key.wrapping_add(1);
        }
        self.next_pinned = key.wrapping_add(1);
        key
    }
}

pub(crate) enum DeviceBackend<'a, T: NvTransport> {
    Mock(Box<MockState<'a, T>>),
    Gb202(Box<gb202_runtime::Gb202Runtime<'a, T>>),
}

pub struct NvDevice<'a, T: NvTransport> {
    pub(crate) tx: &'a T,
    pub(crate) cfg: NvConfig,
    pub(crate) info: GpuInfo,
    /// The firmware's RPC and event numbers (`gsp_boot::resolve_abi_profile`).
    pub(crate) abi: &'static GspAbiProfile,
    /// Calls that entered a fence wait (`fence_waits`).
    pub(crate) fence_waits: u64,
    /// Last channel-zero DMA using each half of the device staging buffer.
    staging_fences: [u64; 2],
    graph_owner: std::sync::Arc<()>,
    retired_graphs: Vec<cmd::NvGraph>,
    output: output::Output,
    pub(crate) backend: DeviceBackend<'a, T>,
}

/// Every DMA-backed resource `rm_setup` builds, held while it builds them. Declared before the
/// `GspHaltGuard` in `probe_and_boot_with`, so on any setup failure the guard (dropped first)
/// halts the GSP before any of these buffers or the page tables go back to the machine.
struct RmSetupPartial<'a, T: NvTransport> {
    vas: Option<GpuVas<'a, T>>,
    gpfifo: Option<GpuBuf<'a, T>>,
    pb: Option<GpuBuf<'a, T>>,
    sem: Option<GpuBuf<'a, T>>,
    userd: Option<Buf<'a, T>>,
    qmd_ring: Option<GpuBuf<'a, T>>,
    cbuf0_ring: Option<GpuBuf<'a, T>>,
    staging: Option<ce::Staging<'a, T>>,
}

impl<T: NvTransport> Default for RmSetupPartial<'_, T> {
    fn default() -> Self {
        RmSetupPartial { vas: None, gpfifo: None, pb: None, sem: None, userd: None, qmd_ring: None, cbuf0_ring: None, staging: None }
    }
}

/// Maps a fresh coherent system-memory buffer of `bytes` into `vas`.
fn map_sys<'a, T: NvTransport>(tx: &'a T, vas: &mut GpuVas<'a, T>, bytes: usize) -> Result<GpuBuf<'a, T>, NvError> {
    map_sys_with(tx, vas, bytes, true)
}

/// `map_sys`, the GPU's view writable or read-only (`writable = false`: the GPU reads it, a
/// write through it is an MMU fault).
fn map_sys_with<'a, T: NvTransport>(tx: &'a T, vas: &mut GpuVas<'a, T>, bytes: usize, writable: bool) -> Result<GpuBuf<'a, T>, NvError> {
    let buf = Buf::new(tx, bytes, 0)?;
    let va = vas.alloc_va(buf.len() as u64, 1 << 16)?;
    if let Err(e) = vas.map_range(va, buf.dma(), buf.len() as u64, GmmuAperture::SysMemCoherent, GpuPageSize::Page4K, writable) {
        vas.free_va(va, buf.len() as u64);
        return Err(e);
    }
    Ok(GpuBuf { buf, va })
}

/// Asks the GPU MMU to drop its cached translations of the VAS at `pdb` (after its tables
/// change).
pub fn invalidate_tlb<T: NvTransport>(tx: &T, pdb: u64) {
    tx.bar0_write32(NV_PFB_PRI_MMU_INVALIDATE_PDB, ((pdb >> 12) as u32) << 4 | (GmmuAperture::SysMemCoherent as u32) << 1);
    tx.bar0_write32(NV_PFB_PRI_MMU_INVALIDATE, NV_PFB_PRI_MMU_INVALIDATE_ALL);
}

/// Halts the GSP core when dropped while armed. Declared right after the GSP was started, it
/// drops before the boot state and the RPC queues (reverse declaration order): an early error
/// stops the GSP before the memory it reads goes back.
struct GspHaltGuard<'a, T: NvTransport> {
    tx: &'a T,
    armed: bool,
}

impl<T: NvTransport> Drop for GspHaltGuard<'_, T> {
    fn drop(&mut self) {
        if self.armed {
            self.tx.bar0_write32(NV_PGSP_RISCV_CPUCTL, NV_PGSP_RISCV_CPUCTL_HALT);
        }
    }
}

/// The first class of `prefer` the GPU lists.
pub fn pick_class(listed: &[u32], prefer: &[u32]) -> Option<u32> {
    prefer.iter().copied().find(|c| listed.contains(c))
}

fn route_irq<T: NvTransport>(tx: &T, pci: &PciDeviceDesc, entry: u16, log: Option<fn(&str)>) -> Option<u32> {
    let present = if pci.msix_cap != 0 { entry < pci.msix_table_size } else { pci.msi_cap != 0 && entry == 0 };
    if !present {
        if let Some(log) = log { log(&format!("[nv] interrupt entry {entry} absent, using memory completion")); }
        return None;
    }
    match tx.enable_irq(entry) {
        Ok(handle) => Some(handle),
        Err(err) => {
            if let Some(log) = log { log(&format!("[nv] interrupt entry {entry} unavailable ({err}), using memory completion")); }
            None
        }
    }
}

impl<'a, T: NvTransport> NvDevice<'a, T> {
    pub(crate) fn mock(&self) -> Result<&MockState<'a, T>, NvError> {
        match &self.backend {
            DeviceBackend::Mock(m) => Ok(m),
            DeviceBackend::Gb202(_) => Err(NvError::InvalidArg("operation unsupported on bare-metal GB202 runtime")),
        }
    }

    pub(crate) fn mock_mut(&mut self) -> Result<&mut MockState<'a, T>, NvError> {
        match &mut self.backend {
            DeviceBackend::Mock(m) => Ok(m),
            DeviceBackend::Gb202(_) => Err(NvError::InvalidArg("operation unsupported on bare-metal GB202 runtime")),
        }
    }

    /// Boot physical GB202 silicon (Blackwell, GSP 570.144.00) via the
    /// verified FSP COT + R570 persistent runtime (`COPY4` + `GR0` + `NVENC0` + NvDisplay 5.0).
    pub fn probe_and_boot_gb202(
        tx: &'a T, bundle: gsp_boot::GspFirmwareBundle<'_>, cfg: NvConfig,
    ) -> Result<Self, NvError> {
        let (rt, info) = gb202_runtime::Gb202Runtime::boot(tx, bundle, &cfg)?;
        Ok(NvDevice {
            tx,
            cfg,
            info,
            abi: &regs::ABI_PROFILE_R570_144,
            fence_waits: 0,
            staging_fences: [0; 2],
            graph_owner: std::sync::Arc::new(()),
            retired_graphs: Vec::new(),
            output: output::Output::default(),
            backend: DeviceBackend::Gb202(Box::new(rt)),
        })
    }

    pub fn probe_and_boot(tx: &'a T, gsp_firmware: Option<&[u8]>) -> Result<Self, NvError> {
        Self::probe_and_boot_with(tx, gsp_firmware, NvConfig::default())
    }

    /// Probe, GSP-RM boot and the RM objects a launch needs. The signed GSP ELF
    /// may contain multiple families. Only a mock config may omit the image.
    pub fn probe_and_boot_with(tx: &'a T, gsp_firmware: Option<&[u8]>, cfg: NvConfig) -> Result<Self, NvError> {
        // --- PCI ---
        let pci = tx.pci_desc();
        if pci.vendor_id != PCI_VENDOR_NVIDIA {
            return Err(NvError::NoDevice);
        }
        // Validate the image and its ABI before changing PCI command bits,
        // routing interrupts, touching the BARs or allocating DMA.
        let synthetic;
        let fw_bytes = match gsp_firmware {
            Some(b) => b,
            None if cfg.allow_mock_firmware => {
                synthetic = gsp_boot::synthetic_firmware(64);
                &synthetic
            }
            None => return Err(NvError::FirmwareAbiMismatch {
                detected: "missing".into(),
                detail: "bare metal requires a signed GSP image",
            }),
        };
        let fw = gsp_boot::parse_fw_elf(fw_bytes)?;
        let abi = gsp_boot::resolve_abi_profile(&fw, cfg.allow_mock_firmware)?;
        if abi.uses_r570_queues {
            return Err(NvError::FirmwareBad("GB202 requires the complete firmware bundle and FSP boot path"));
        }
        let cmd = tx.pci_cfg_read32(PCI_COMMAND)?;
        let want = u32::from(PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER | PCI_CMD_INTX_DISABLE);
        tx.pci_cfg_write32(PCI_COMMAND, (cmd & 0xFFFF) | want)?;
        let boot0 = tx.bar0_read32(NV_PMC_BOOT_0);
        let boot42 = tx.bar0_read32(NV_PMC_BOOT_42);
        if boot42 == u32::MAX {
            return Err(NvError::Pci(-5));
        }
        let arch = GpuArch::from_boot42(boot42)?;
        let boot_mode = arch.boot_mode();
        if boot_mode == GspBootMode::LegacySec2Booter {
            // The SEC2 booter path (Ampere/Ada) is not part of Slice 3B.
            return Err(NvError::UnsupportedArch(boot42));
        }
        let irq_gsp = route_irq(tx, &pci, IRQ_ENTRY_GSP, cfg.log_sink);
        let irq_fence = route_irq(tx, &pci, IRQ_ENTRY_FENCE, cfg.log_sink);
        // The fence interrupt's count now (a warm reboot's handle may have counted already),
        // taken while nothing needs undoing yet.
        let fence_irq_seq = irq_fence.map(|irq| tx.irq_seq(irq)).transpose()?.unwrap_or(0);

        // --- GSP-RM ---
        let mut rpc = GspRpcChannel::new_with_abi(tx, cfg.cmdq_bytes, cfg.msgq_bytes, irq_gsp, abi)?;
        rpc.timeout_ms = cfg.rpc_timeout_ms;
        let boot = gsp_boot::boot_gsp(tx, &mut rpc, &fw, abi, &cfg)?;
        // What RM setup builds lives here, declared BEFORE `gsp_guard`: reverse drop order halts
        // the GSP before any VAS or channel buffer is freed.
        let mut partial = RmSetupPartial::default();
        // From here an early return halts the GSP before `partial`, `boot` and `rpc` free its
        // memory.
        let mut gsp_guard = GspHaltGuard { tx, armed: true };
        let stat = GspStaticInfo::from_bytes(&rpc.send_rpc(abi.rpc_fn_get_static_info, &[])?)?;
        if stat.cc_major != 12 && arch == GpuArch::BlackwellGb20x {
            return Err(NvError::UnsupportedArch(boot42));
        }

        // From here on every RM object is recorded, so a failure frees what exists.
        let mut objects = Vec::new();
        let r = Self::rm_setup(tx, &mut rpc, &mut objects, &cfg, stat, &mut partial);
        let (classes, threed_class, nvenc_class, disp_set, heap, token, chid) = match r {
            Ok(v) => v,
            Err(e) => {
                for &(parent, h) in objects.iter().rev() {
                    let _ = rpc.rm_free(H_CLIENT, parent, h);
                }
                let _ = rpc.send_rpc(abi.rpc_fn_unloading_guest, &[]);
                // `gsp_guard` halts the core on the way out, then `partial` frees its buffers.
                return Err(e);
            }
        };
        let missing = NvError::InvalidArg("RM setup returned without its buffers");
        let (Some(vas), Some(gpfifo), Some(pb), Some(sem), Some(userd), Some(qmd_ring), Some(cbuf0_ring), Some(staging)) = (
            partial.vas.take(),
            partial.gpfifo.take(),
            partial.pb.take(),
            partial.sem.take(),
            partial.userd.take(),
            partial.qmd_ring.take(),
            partial.cbuf0_ring.take(),
            partial.staging.take(),
        ) else {
            return Err(missing);
        };
        let chan = pushbuf::Channel::new(gpfifo, cfg.gpfifo_entries, pb, sem, userd, token, stat.usermode_offset);
        let info = GpuInfo {
            pci,
            boot0,
            boot42,
            arch,
            boot_mode,
            vram_bytes: stat.fb_size,
            sm_count: stat.sm_count,
            cc_major: stat.cc_major,
            cc_minor: stat.cc_minor,
            compute_class: classes[0],
            copy_class: classes[1],
            gpfifo_class: classes[2],
            usermode_class: classes[3],
            threed_class,
            nvenc_class,
            disp: disp_set,
            usermode_offset: stat.usermode_offset,
            chid,
            work_submit_token: token,
        };
        // The device owns the GSP from here: its own error path (`shutdown`) halts it.
        gsp_guard.armed = false;
        let mut dev = NvDevice {
            tx,
            cfg,
            info,
            abi,
            fence_waits: 0,
            staging_fences: [0; 2],
            graph_owner: std::sync::Arc::new(()),
            retired_graphs: Vec::new(),
            output: output::Output::default(),
            backend: DeviceBackend::Mock(Box::new(MockState {
                irq_fence,
                fence_irq_seq,
                rpc,
                boot,
                objects,
                vas,
                virtual_vram: VirtualVram::new(GPU_VA_VRAM + heap.size, GPU_VA_END),
                heap,
                chan,
                qmd_ring,
                qmd_put: 0,
                cbuf0_ring,
                cbuf0_put: 0,
                staging,
                next_fence: 1,
                last_fence: 0,
                faulted: None,
                pipelines: BTreeMap::new(),
                next_pipeline: 1,
                pinned: BTreeMap::new(),
                next_pinned: 1,
                local_mem: None,
                barrier_seq: 0,
                domain_channels: BTreeMap::new(),
                next_domain: 1,
                next_rm_handle: H_DOMAIN_BASE,
                threed: None,
                nvenc: None,
                scanout: disp::Scanout::new(),
                multi: disp_multi::MultiScanout::new(),
            })),
        };
        if let Err(e) = dev.bind_subchannels() {
            let _ = dev.shutdown();
            return Err(e);
        }
        Ok(dev)
    }

    /// The RM objects and buffers a launch needs. Every DMA-backed buffer goes into `partial`
    /// the moment it exists (the caller takes them out on success); the classes, heap, token
    /// and channel id come back.
    fn rm_setup(
        tx: &'a T,
        rpc: &mut GspRpcChannel<'a, T>,
        objects: &mut Vec<(u32, u32)>,
        cfg: &NvConfig,
        stat: GspStaticInfo,
        partial: &mut RmSetupPartial<'a, T>,
    ) -> Result<([u32; 4], Option<u32>, Option<u32>, Result<DispClassSet, ScanoutRefusal>, VramHeap, u32, u32), NvError> {
        rpc.rm_alloc_root(H_CLIENT)?;
        objects.push((0, H_CLIENT));
        let mut alloc = |rpc: &mut GspRpcChannel<'a, T>, parent: u32, h: u32, class: u32, params: &[u8]| -> Result<Vec<u8>, NvError> {
            let r = rpc.rm_alloc(H_CLIENT, parent, h, class, params)?;
            objects.push((parent, h));
            Ok(r)
        };
        alloc(rpc, H_CLIENT, H_DEVICE, NV01_DEVICE_0, &[0u8; 16])?;
        alloc(rpc, H_DEVICE, H_SUBDEVICE, NV20_SUBDEVICE_0, &[0u8; 4])?;

        // Classes: the best of each preference list the GPU lists.
        let mut p = Vec::new();
        put32(&mut p, NV0080_CTRL_GPU_CLASSLIST_MAX_SIZE as u32);
        p.resize(4 + 4 * NV0080_CTRL_GPU_CLASSLIST_MAX_SIZE, 0);
        let r = rpc.rm_control(H_CLIENT, H_DEVICE, NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2, &p)?;
        if r.len() < 4 {
            return Err(NvError::FirmwareBad("a short class list"));
        }
        let n = (le32(&r, 0) as usize).min(NV0080_CTRL_GPU_CLASSLIST_MAX_SIZE).min((r.len() - 4) / 4);
        let listed: Vec<u32> = (0..n).map(|i| le32(&r, 4 + 4 * i)).collect();
        let pick = |prefer: &[u32]| pick_class(&listed, prefer).ok_or(NvError::GspRpc { function: NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL, status: NV_ERR_INVALID_CLASS });
        let classes = [pick(&COMPUTE_CLASSES)?, pick(&COPY_CLASSES)?, pick(&GPFIFO_CLASSES)?, pick(&USERMODE_CLASSES)?];
        if qmd_major_version(classes[0]) != 5 {
            return Err(NvError::UnsupportedArch(classes[0]));
        }
        // A GPU without a 3D class this driver knows still computes.
        let threed_class = pick_class(&listed, &THREED_CLASSES);
        // A GPU without an NVENC class this driver knows still uses the software fallback.
        let nvenc_class = pick_class(&listed, &NVENC_CLASSES);
        // And one without a display class this driver flips still shows frames, by copy.
        let disp_set = disp::pick_disp_class_set(&listed);

        // The GPU VAS, page tables in system memory, handed to RM. System-memory mappings stay
        // below the VRAM heap's VA.
        let vas = partial.vas.insert(GpuVas::new(tx, GPU_VA_BASE, GPU_VA_END)?);
        vas.set_va_alloc_limit(GPU_VA_VRAM)?;
        let mut p = Vec::new();
        put32(&mut p, 0); // index
        put32(&mut p, 0); // flags
        put64(&mut p, GPU_VA_BASE);
        put64(&mut p, GPU_VA_END - GPU_VA_BASE);
        alloc(rpc, H_DEVICE, H_VASPACE, FERMI_VASPACE_A, &p)?;
        let mut p = Vec::new();
        put64(&mut p, vas.pdb_dma());
        put32(&mut p, 4); // PD3 entries
        put32(&mut p, 0); // flags
        put32(&mut p, H_VASPACE);
        put32(&mut p, GmmuAperture::SysMemCoherent as u32);
        put32(&mut p, 0); // subdevice
        put32(&mut p, 0); // PASID
        rpc.rm_control(H_CLIENT, H_DEVICE, NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY, &p)?;

        // The VRAM heap.
        let heap_size = cfg.heap_budget(stat.fb_size).min(GPU_VA_END - GPU_VA_VRAM);
        if heap_size == 0 {
            return Err(NvError::VramOutOfMemory);
        }
        let mut p = Vec::new();
        put64(&mut p, heap_size);
        put64(&mut p, 2 << 20); // alignment
        let r = alloc(rpc, H_DEVICE, H_VRAM, NV01_MEMORY_LOCAL_USER, &p)?;
        if r.len() < 16 {
            return Err(NvError::FirmwareBad("a short VRAM allocation reply"));
        }
        let phys = le64(&r, 0);
        if phys % (2 << 20) != 0 || le64(&r, 8) < heap_size {
            return Err(NvError::FirmwareBad("a VRAM allocation not as asked"));
        }
        vas.map_range(GPU_VA_VRAM, phys, heap_size, GmmuAperture::VidMem, GpuPageSize::Page2M, true)?;
        // Find the GOP before any part of the heap is handed to a renderer or a domain.
        let firmware = if listed.contains(&NV04_DISPLAY_COMMON) && rpc.abi().display_confirmed() {
            rpc.rm_alloc(H_CLIENT, H_DEVICE, disp::H_DISP_COMMON, NV04_DISPLAY_COMMON, &[])?;
            let scanout = disp::firmware_scanout_head(rpc, 0);
            rpc.rm_free(H_CLIENT, H_DEVICE, disp::H_DISP_COMMON)?;
            Some(scanout?)
        } else {
            None
        };
        let heap = VramHeap::new(phys, heap_size, firmware)?;

        // The channel and its buffers, each held by `partial` from the moment it exists.
        let gpfifo_va = partial.gpfifo.insert(map_sys(tx, vas, cfg.gpfifo_entries as usize * 8)?).va;
        partial.pb = Some(map_sys(tx, vas, cfg.pushbuf_bytes)?);
        partial.sem = Some(map_sys(tx, vas, 4096)?);
        let userd_dma = partial.userd.insert(Buf::new(tx, 4096, 0)?).dma();
        partial.qmd_ring = Some(map_sys(tx, vas, cfg.qmd_ring_bytes)?);
        partial.cbuf0_ring = Some(map_sys(tx, vas, cfg.cbuf0_ring_bytes)?);
        let bytes = cfg.staging_bytes.max(4096).checked_next_multiple_of(4096).ok_or(NvError::DmaOutOfMemory)?;
        let base = vas.alloc_va(bytes as u64, 1 << 16)?;
        partial.staging = Some(ce::Staging::new(tx, base, bytes, |va, pa, len| {
            vas.map_range(va, pa, len as u64, GmmuAperture::SysMemCoherent, GpuPageSize::Page4K, true)
        })?);

        let mut p = Vec::new();
        put32(&mut p, H_VASPACE);
        put32(&mut p, 0);
        put64(&mut p, gpfifo_va);
        put32(&mut p, cfg.gpfifo_entries);
        put32(&mut p, 0); // flags
        put64(&mut p, userd_dma);
        put32(&mut p, GmmuAperture::SysMemCoherent as u32);
        put32(&mut p, 0); // engine: graphics/compute runlist
        let r = alloc(rpc, H_DEVICE, H_CHANNEL, classes[2], &p)?;
        let chid = if r.len() >= 4 { le32(&r, 0) } else { 0 };
        let r = rpc.rm_control(H_CLIENT, H_CHANNEL, NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN, &[0u8; 4])?;
        if r.len() < 4 {
            return Err(NvError::FirmwareBad("a short work-submit token reply"));
        }
        let token = le32(&r, 0);
        alloc(rpc, H_CHANNEL, H_COMPUTE, classes[0], &[])?;
        alloc(rpc, H_CHANNEL, H_COPY, classes[1], &[])?;
        alloc(rpc, H_DEVICE, H_USERMODE, classes[3], &[])?;
        invalidate_tlb(tx, partial.vas.as_ref().map_or(0, |v| v.pdb_dma()));
        Ok((classes, threed_class, nvenc_class, disp_set, heap, token, chid))
    }

    pub fn info(&self) -> &GpuInfo {
        &self.info
    }

    pub fn config(&self) -> &NvConfig {
        &self.cfg
    }

    /// The firmware ABI profile this device was booted with.
    pub fn abi_profile(&self) -> &'static GspAbiProfile {
        self.abi
    }

    /// The GSP's log buffers as text (for a failed bring-up's dump).
    pub fn gsp_logs(&self) -> String {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.gsp_logs(),
            DeviceBackend::Mock(m) => m.boot.dump_logs(),
        }
    }

    pub fn rpc_stats(&self) -> gsp_rpc::RpcStats {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.rpc_stats(),
            DeviceBackend::Mock(m) => m.rpc.stats,
        }
    }

    /// Page-table pages the VAS holds (the PDB included).
    pub fn gmmu_table_pages(&self) -> usize {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.gmmu_table_pages(),
            DeviceBackend::Mock(m) => m.vas.table_count(),
        }
    }

    /// Where `ptr` (a VRAM-heap address) is in BAR1, which maps VRAM linearly.
    pub fn bar1_offset(&self, ptr: GpuPtr) -> Option<u64> {
        match &self.backend {
            DeviceBackend::Gb202(_) => None, // Bare-metal GB202 uses CE DMA, never unmapped BAR1 CPU writes.
            DeviceBackend::Mock(m) => {
                let off = ptr.0.checked_sub(m.heap.va)?;
                m.heap.contains(off, 1).then(|| m.heap.phys + off)
            }
        }
    }

    pub fn gpu_va_walk(&self, va: u64) -> Option<(GmmuAperture, u64, GpuPageSize, bool)> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.gpu_va_walk(va),
            DeviceBackend::Mock(m) => m.vas.walk(va),
        }
    }

    /// Reserve a contiguous GPU address range backed by independent 2 MiB VRAM frames.
    pub fn alloc_vram_virtual(&mut self, bytes: u64) -> Result<VirtualVramAlloc, NvError> {
        match &mut self.backend {
            DeviceBackend::Gb202(rt) => rt.alloc_vram_virtual(bytes),
            DeviceBackend::Mock(m) => {
                let alloc = m.virtual_vram.reserve(bytes, &mut m.heap)?;
                if let Err(e) = m.vas.map_vram_frames(alloc.gpu_ptr().0, &alloc.frames, true) {
                    m.virtual_vram.release(alloc, &mut m.heap);
                    return Err(e);
                }
                invalidate_tlb(self.tx, m.vas.pdb_dma());
                Ok(alloc)
            }
        }
    }

    /// Retire the primary-channel mapping and recycle every frame and its VA range.
    /// Domain mappings must be retired first.
    pub fn free_vram_virtual(&mut self, alloc: VirtualVramAlloc) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.free_vram_virtual(alloc);
        }
        let m = self.mock()?;
        m.virtual_vram.validate(&alloc)?;
        let va = alloc.gpu_ptr().0;
        if m.domain_channels.values().any(|d| d.vram_maps.range(va..va + alloc.mapped_bytes()).next().is_some()) {
            return Err(NvError::InvalidArg("a domain still maps this virtual VRAM allocation"));
        }
        self.drain()?;
        let m = self.mock_mut()?;
        m.vas.unmap_range(va, alloc.mapped_bytes())?;
        m.virtual_vram.release(alloc, &mut m.heap);
        Ok(())
    }

    pub fn alloc_vram(&mut self, bytes: u64, align: u64) -> Result<GpuPtr, NvError> {
        match &mut self.backend {
            DeviceBackend::Gb202(rt) => rt.alloc_vram(bytes, align),
            DeviceBackend::Mock(m) => {
                if bytes == 0 || !align.is_power_of_two() {
                    return Err(NvError::InvalidArg("a VRAM allocation of 0 bytes or a non-power-of-two alignment"));
                }
                let off = m.heap.regions.iter_mut().find_map(|(start, region)| region.alloc(bytes, align).map(|offset| *start + offset)).ok_or(NvError::VramOutOfMemory)?;
                Ok(GpuPtr(m.heap.va + off))
            }
        }
    }

    pub fn free_vram(&mut self, ptr: GpuPtr) -> Result<(), NvError> {
        match &mut self.backend {
            DeviceBackend::Gb202(rt) => rt.free_vram(ptr),
            DeviceBackend::Mock(m) => {
                let off = ptr.0.checked_sub(m.heap.va).ok_or(NvError::InvalidArg("not a VRAM-heap address"))?;
                if !m.domain_channels.is_empty() {
                    if let Some((start, len)) = m.heap.allocation_at(off) {
                        let va = m.heap.va + start;
                        if m.domain_channels.values().any(|d| d.vram_maps.range(..va + len).next_back()
                            .is_some_and(|(&mapped, &size)| mapped + size > va)) {
                            return Err(NvError::InvalidArg("a domain still maps this VRAM allocation"));
                        }
                    }
                }
                m.heap.regions.iter_mut().any(|(start, region)| off.checked_sub(*start).is_some_and(|at| region.free(at))).then_some(()).ok_or(NvError::InvalidArg("freeing VRAM that is not allocated"))
            }
        }
    }

    /// Unallocated VRAM after the firmware window's storage and live allocations.
    pub fn free_vram_bytes(&self) -> u64 {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.free_vram_bytes(),
            DeviceBackend::Mock(m) => m.heap.available_bytes(),
        }
    }

    pub fn vram_live_allocs(&self) -> usize {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.vram_live_allocs(),
            DeviceBackend::Mock(m) => m.virtual_vram.live_count() + m.heap.regions.iter().map(|(_, region)| region.live_count()).sum::<usize>(),
        }
    }

    /// Room for `bytes` at `*put` in a ring of `len` bytes. When the ring wraps, the GPU must be
    /// done with all of it first.
    pub(crate) fn ring_room(&mut self, which: Ring, bytes: usize) -> Result<usize, NvError> {
        let (put, len, last_fence) = {
            let m = self.mock()?;
            let (put, len) = match which {
                Ring::Push => (m.chan.pb_put, m.chan.pb.buf.len()),
                Ring::Qmd => (m.qmd_put, m.qmd_ring.buf.len()),
                Ring::Cbuf0 => (m.cbuf0_put, m.cbuf0_ring.buf.len()),
                Ring::Push3d => m.threed.as_ref().map(|t| (t.put, t.ring.buf.len())).ok_or(NO_3D)?,
            };
            (put, len, m.last_fence)
        };
        if bytes > len {
            return Err(NvError::InvalidArg("a submission larger than its ring"));
        }
        let at = if put + bytes <= len {
            put
        } else {
            self.wait_fence(last_fence, self.cfg.rpc_timeout_ms)?;
            0
        };
        let next = (at + bytes).next_multiple_of(256);
        let m = self.mock_mut()?;
        match which {
            Ring::Push => m.chan.pb_put = next,
            Ring::Qmd => m.qmd_put = next,
            Ring::Cbuf0 => m.cbuf0_put = next,
            Ring::Push3d => m.threed.as_mut().ok_or(NO_3D)?.put = next,
        }
        Ok(at)
    }

    /// Sends `methods` and a semaphore release of the next fence; returns that fence.
    pub(crate) fn submit(&mut self, methods: pushbuf::PushBuf) -> Result<u64, NvError> {
        self.submit_in(Ring::Push, methods)
    }

    /// `submit` through the pushbuffer ring `ring` (`Push` or `Push3d`): one GPFIFO entry, one
    /// doorbell.
    fn submit_in(&mut self, ring: Ring, mut methods: pushbuf::PushBuf) -> Result<u64, NvError> {
        let (value, sem_va) = {
            let m = self.mock()?;
            if m.faulted.is_some() {
                return Err(NvError::Mmu("the channel stopped on a GPU MMU fault"));
            }
            (m.next_fence, m.chan.sem.va)
        };
        methods.sem_release(sem_va, value, true);
        methods.non_stall_interrupt();
        let bytes = methods.words.len() * 4;
        let at = self.ring_room(ring, bytes)?;
        let (full, last) = {
            let m = self.mock()?;
            (m.chan.gpfifo_full(), m.last_fence)
        };
        if full {
            self.wait_fence(last, self.cfg.rpc_timeout_ms)?;
        }
        self.publish_kernel_methods(ring, methods, at, value)
    }

    /// Issue copy-engine methods on channel zero if both rings have room. A caller that
    /// sees a busy ring can wait for last_fence outside the device's lock and retry.
    pub fn try_kernel_copy(&mut self, mut methods: pushbuf::PushBuf) -> Result<Option<u64>, NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.try_kernel_copy(methods);
        }
        let completed = self.completed_fence();
        let (value, at) = {
            let m = self.mock_mut()?;
            if m.faulted.is_some() {
                return Err(NvError::Mmu("the kernel channel has stopped"));
            }
            let value = m.next_fence;
            methods.sem_release(m.chan.sem.va, value, true);
            methods.non_stall_interrupt();
            let bytes = methods.words.len() * 4;
            let capacity = m.chan.pb.buf.len();
            if bytes > capacity {
                return Err(NvError::InvalidArg("copy methods exceed the pushbuffer ring"));
            }
            if m.chan.gpfifo_full() {
                return Ok(None);
            }
            let at = if m.chan.pb_put + bytes <= capacity {
                m.chan.pb_put
            } else if completed >= m.last_fence {
                0
            } else {
                return Ok(None);
            };
            m.chan.pb_put = (at + bytes).next_multiple_of(256);
            (value, at)
        };
        self.publish_kernel_methods(Ring::Push, methods, at, value).map(Some)
    }

    fn publish_kernel_methods(&mut self, ring: Ring, methods: pushbuf::PushBuf, at: usize, value: u64) -> Result<u64, NvError> {
        let tx = self.tx;
        let m = self.mock_mut()?;
        let pb = match (ring, &m.threed) {
            (Ring::Push3d, Some(t)) => &t.ring,
            (Ring::Push3d, None) => return Err(NO_3D),
            _ => &m.chan.pb,
        };
        pb.buf.write(at, &methods.bytes())?;
        let va = pb.va + at as u64;
        m.chan.push_entry(va, methods.words.len() as u32)?;
        fence(Ordering::Release);
        m.chan.write_gp_put()?;
        fence(Ordering::SeqCst);
        tx.bar0_write32(m.chan.doorbell_offset(), m.chan.token);
        m.next_fence += 1;
        m.last_fence = value;
        Ok(value)
    }

    /// The last fence submitted on channel 0 (0: none yet).
    pub fn last_fence(&self) -> u64 {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.last_fence(),
            DeviceBackend::Mock(m) => m.last_fence,
        }
    }

    /// The last fence the GPU released.
    pub fn completed_fence(&self) -> u64 {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.completed_fence(),
            DeviceBackend::Mock(m) => m.chan.sem.buf.read_u64(0).unwrap_or(0),
        }
    }

    /// How often a call entered a fence wait (`wait_fence`, `wait_domain_fence`, and with them
    /// every submit that waits for room, every drain, bind and waiting upload), whether or not
    /// it then slept. A caller that must never wait (a frame path under a lock) proves it by
    /// this count standing still across its calls.
    pub fn fence_waits(&self) -> u64 {
        self.fence_waits
    }

    /// Snapshot of bare-metal channel sequence/completion counters for stall diagnostics.
    pub fn debug_state(&self) -> Option<String> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => Some(rt.debug_state()),
            DeviceBackend::Mock(_) => None,
        }
    }

    /// Takes every event GSP-RM posted. An `RC_TRIGGERED` (a channel stopped on a fault) goes
    /// to the channel it names: channel 0's sets `fault_va`, a domain channel's that channel's
    /// `domain_fault_va` only. One for a channel RM already freed is dropped:
    /// `destroy_domain_channel` takes the events right after that free, before the hardware
    /// id can be the next channel's. A domain's fault never stops channel 0 or another
    /// domain's channel. The display's wake event (a flip latched) is counted and no more: the
    /// semaphore page says what latched.
    pub fn poll_events(&mut self) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.poll_events();
        }
        let (abi, ch0) = (self.abi, self.info.chid);
        let m = self.mock_mut()?;
        while let Some((event, body)) = m.rpc.poll_event(0)? {
            if event == abi.disp_ev_win_sem && event != 0 {
                m.scanout.wake_hints += 1;
                continue;
            }
            if event != abi.rpc_ev_rc_triggered {
                continue;
            }
            let chid = if body.len() >= 4 { le32(&body, 0) } else { ch0 };
            let va = if body.len() >= 16 { le64(&body, 8) } else { 0 };
            if chid == ch0 {
                m.faulted = Some(va);
            } else if let Some(dom) = m.domain_channels.values_mut().find(|d| d.chid == chid && d.h_channel != 0) {
                dom.faulted = Some(va);
            }
        }
        Ok(())
    }

    /// None when the host cannot deliver a completion interrupt.
    pub fn fence_irq_handle(&self) -> Option<u32> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.irq_fence,
            DeviceBackend::Mock(m) => m.irq_fence,
        }
    }

    fn wait_mock_irq(&mut self, timeout_ms: u32) -> Result<(), NvError> {
        let Some(irq) = self.fence_irq_handle() else { return self.tx.wait_fence_event(None, timeout_ms) };
        match self.tx.wait_irq(irq, self.mock()?.fence_irq_seq, timeout_ms) {
            Ok(seq) => self.mock_mut()?.fence_irq_seq = seq,
            Err(NvError::GspTimeout(_)) => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// Sleeps on the fence interrupt until the semaphore reaches `fence`. An `RC_TRIGGERED`
    /// event from GSP-RM for channel 0 (it hit an MMU fault) ends the wait with `NvError::Mmu`.
    pub fn wait_fence(&mut self, fence_value: u64, timeout_ms: u32) -> Result<(), NvError> {
        self.fence_waits += 1;
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.wait_fence(fence_value, timeout_ms);
        }
        let deadline = self.tx.monotonic_ns() + u64::from(timeout_ms) * 1_000_000;
        loop {
            fence(Ordering::Acquire);
            if self.completed_fence() >= fence_value {
                return Ok(());
            }
            self.poll_events()?;
            if self.mock()?.faulted.is_some() {
                return Err(NvError::Mmu("the channel stopped on a GPU MMU fault"));
            }
            let now = self.tx.monotonic_ns();
            if now >= deadline {
                return Err(NvError::GspTimeout("a fence"));
            }
            let left = ((deadline - now) / 1_000_000).clamp(1, u64::from(u32::MAX)) as u32;
            self.wait_mock_irq(left)?;
        }
    }

    /// The faulting GPU VA, once the channel stopped on an MMU fault.
    pub fn fault_va(&self) -> Option<u64> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.fault_va(),
            DeviceBackend::Mock(m) => m.faulted,
        }
    }

    // --- Direct scanout (Slice 6D, `disp`) ---

    /// Makes the display objects and the window channel that shows `mode` (the mode the
    /// firmware left on the screen): three RM allocations, one control and 8 KiB of DMA. No core channel, no flip:
    /// the screen keeps the firmware's surface until `try_flip`. An init path (its RPCs
    /// wait). Refused with nothing left behind, and `scanout_state` says why, when the GPU
    /// lists no display class this driver flips, RM refuses, or the firmware scans another
    /// mode. Does nothing when the channel is up for `mode` already.
    pub fn ensure_scanout(&mut self, mode: FirmwareMode) -> Result<(), NvError> {
        self.ensure_scanout_with_events(mode, false)
    }

    /// Requests semaphore wake hints when the caller services the GSP event queue. A
    /// polling presenter uses the plain semaphore release so a long display session cannot
    /// fill that queue. Allocation of a hint is optional even when requested.
    pub fn ensure_scanout_with_events(&mut self, mode: FirmwareMode, wake_hint: bool) -> Result<(), NvError> {
        let ready = match &mut self.backend {
            DeviceBackend::Gb202(rt) => rt.ensure_scanout(mode),
            DeviceBackend::Mock(m) => m.scanout.ensure(self.tx, &mut m.rpc, self.abi, self.info.disp, mode, wake_hint, &m.heap),
        };
        ready.map(|()| self.output_monitor(mode))
    }

    /// Shows `s` from the next vblank on: a pitch-layout colour target of the mode's size and
    /// format in the VRAM heap, whose last draw has completed (the caller's fence). The flip's
    /// sequence number, which `flip_completed` reaches when the display latched it; from then
    /// on the surface shown before is free to draw into. `Ok(None)`: the last flip has not
    /// latched, nothing was sent, try again with the next frame. Never waits and sends no
    /// RPC: one read of the semaphore page, ten pushbuffer words (the whole image state with
    /// a channel's first flip), one MMIO write. An error once the display is `Unknown` or
    /// `Degraded`.
    pub fn try_flip(&mut self, s: &surface::Surface3d) -> Result<Option<u64>, NvError> {
        match self.poll_scanout(Some(s))? {
            (ScanoutState::Firmware | ScanoutState::Live, _, seq) => Ok(seq),
            _ => Err(NvError::InvalidArg("the display is not accepting flips")),
        }
    }

    /// Gives the screen back to the firmware's surface and frees the window channel and the
    /// display objects. A teardown path: it waits for a pending flip and for the flip back,
    /// each at most three refresh periods. `Ok(true)`: the firmware's surface is on the
    /// screen again, and `ensure_scanout` may follow. `Ok(false)`: the display was `Unknown`
    /// or `Degraded`, or the flip back did not latch; it may still read the surface it was
    /// flipped to, so the caller keeps that VRAM out of use, and there is no new takeover on
    /// this device. `shutdown` calls it.
    pub fn release_scanout(&mut self) -> Result<bool, NvError> {
        let tx = self.tx;
        let restored = match &mut self.backend {
            DeviceBackend::Gb202(rt) => rt.release_scanout(),
            DeviceBackend::Mock(m) => {
                let r = m.scanout.release(tx, &mut m.rpc);
                self.gc_disp_roots().and(r)
            }
        }?;
        self.output_released(restored)?;
        Ok(restored)
    }

    /// Advance release once. None asks a lifecycle caller to wait outside its device lock.
    pub fn poll_release_scanout(&mut self) -> Result<Option<bool>, NvError> {
        let tx = self.tx;
        let restored = match &mut self.backend {
            DeviceBackend::Gb202(rt) => rt.release_scanout().map(Some),
            DeviceBackend::Mock(m) => {
                let r = m.scanout.poll_release(tx, &mut m.rpc);
                self.gc_disp_roots().and(r)
            }
        }?;
        if let Some(restored) = restored {
            self.output_released(restored)?;
        }
        Ok(restored)
    }

    /// Sends `words` down the window channel as they are, behind what it was sent before:
    /// what a broken producer would do. Only the gates use it, to raise a window channel
    /// exception.
    pub fn scanout_push_raw(&mut self, words: &[u32]) -> Result<(), NvError> {
        let tx = self.tx;
        self.mock_mut()?.scanout.push_raw(tx, words)
    }

    // --- Per-domain channels (Slice 4B) ---

    /// A fresh RM handle for a domain channel's object.
    fn domain_rm_handle(&mut self) -> u32 {
        let m = self.mock_mut().expect("domain_rm_handle on mock");
        let in_use = |devs: &BTreeMap<u32, DomainChannel<'a, T>>, h: u32| devs.values().any(|d| [d.h_vaspace, d.h_channel, d.h_compute, d.h_copy, d.threed.as_ref().map_or(0, |t| t.h_3d)].contains(&h));
        let mut h = m.next_rm_handle;
        while h < H_DOMAIN_BASE || in_use(&m.domain_channels, h) {
            h = h.wrapping_add(1).max(H_DOMAIN_BASE);
        }
        m.next_rm_handle = h.wrapping_add(1).max(H_DOMAIN_BASE);
        h
    }

    /// A channel of its own for a domain, on an address space of its own: its GPFIFO,
    /// pushbuffer, QMD and constant-bank rings mapped read-only, its semaphore page writable,
    /// no VRAM yet (`map_domain_vram`). The compute and copy classes are bound and the compute
    /// class's windows set before it returns. On any failure everything it made goes back.
    /// Cost: 4 RM objects, 36 KiB of DMA and the address space's tables. No 3D object: a
    /// domain that draws asks for one (`ensure_domain_3d`).
    pub fn create_domain_channel(&mut self) -> Result<DomainChannelId, NvError> {
        let (id, fence) = self.issue_domain_channel()?;
        if fence > 0 {
            if let Err(err) = self.wait_domain_fence(id, fence, self.cfg.rpc_timeout_ms) {
                let _ = self.destroy_domain_channel(id);
                return Err(err);
            }
        }
        Ok(id)
    }

    /// Create a channel and issue its initial binding. The caller owns the channel and
    /// waits for the returned fence before exposing it for use.
    pub fn issue_domain_channel(&mut self) -> Result<(DomainChannelId, u64), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.issue_domain_channel();
        }
        let handles = [self.domain_rm_handle(), self.domain_rm_handle(), self.domain_rm_handle(), self.domain_rm_handle()];
        let mut made: Vec<u32> = Vec::new();
        let built = self.build_domain_channel(handles, &mut made);
        let dom = match built {
            Ok(dom) => dom,
            Err(e) => {
                // No doorbell was rung on it: its buffers (dropped already) were never in use.
                if let Ok(m) = self.mock_mut() {
                    for &h in made.iter().rev() {
                        let _ = m.rpc.rm_free(H_CLIENT, if h == handles[2] || h == handles[3] { handles[1] } else { H_DEVICE }, h);
                    }
                }
                return Err(e);
            }
        };
        let key = {
            let m = self.mock_mut()?;
            let mut key = m.next_domain;
            while key == 0 || m.domain_channels.contains_key(&key) {
                key = key.wrapping_add(1);
            }
            m.next_domain = key.wrapping_add(1);
            m.domain_channels.insert(key, dom);
            key
        };
        let id = DomainChannelId(key);
        let mut pb = pushbuf::PushBuf::new();
        pb.set_object(pushbuf::SUBCH_COMPUTE, self.info.compute_class);
        pb.setup_compute_windows(GPU_VA_SHARED_WINDOW, GPU_VA_LOCAL_WINDOW, 0, 0, self.info.sm_count.max(1));
        pb.set_object(pushbuf::SUBCH_COPY, self.info.copy_class);
        match self.try_submit_runs(id, Ring::Push, &[&pb.words]) {
            Ok(Some(f)) => Ok((id, f)),
            failure => {
                let _ = self.release_domain_channel(id);
                Err(failure.err().unwrap_or(NvError::InvalidArg("a new channel has no ring space")))
            }
        }
    }

    /// The RM objects and buffers of a domain channel; every RM handle it allocates goes into
    /// `made` (in order) the moment it exists.
    fn build_domain_channel(&mut self, handles: [u32; 4], made: &mut Vec<u32>) -> Result<DomainChannel<'a, T>, NvError> {
        let [h_vaspace, h_channel, h_compute, h_copy] = handles;
        let tx = self.tx;
        let (gpfifo_class, compute_class, copy_class, usermode_offset) = (self.info.gpfifo_class, self.info.compute_class, self.info.copy_class, self.info.usermode_offset);
        let m = self.mock_mut()?;
        let mut vas = GpuVas::new(tx, GPU_VA_BASE, GPU_VA_END)?;
        vas.set_va_alloc_limit(GPU_VA_VRAM)?;
        let mut p = Vec::new();
        put32(&mut p, 0); // index
        put32(&mut p, 0); // flags
        put64(&mut p, GPU_VA_BASE);
        put64(&mut p, GPU_VA_END - GPU_VA_BASE);
        m.rpc.rm_alloc(H_CLIENT, H_DEVICE, h_vaspace, FERMI_VASPACE_A, &p)?;
        made.push(h_vaspace);
        let mut p = Vec::new();
        put64(&mut p, vas.pdb_dma());
        put32(&mut p, 4); // PD3 entries
        put32(&mut p, 0); // flags
        put32(&mut p, h_vaspace);
        put32(&mut p, GmmuAperture::SysMemCoherent as u32);
        put32(&mut p, 0); // subdevice
        put32(&mut p, 0); // PASID
        m.rpc.rm_control(H_CLIENT, H_DEVICE, NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY, &p)?;
        // GPU W^X: what the channel's work only reads is mapped read-only.
        let gpfifo = map_sys_with(tx, &mut vas, DOMAIN_GPFIFO_ENTRIES as usize * 8, false)?;
        let pb = map_sys_with(tx, &mut vas, DOMAIN_PUSHBUF_BYTES, false)?;
        let sem = map_sys_with(tx, &mut vas, 4096, true)?;
        let userd = Buf::new(tx, 4096, 0)?;
        let qmd_ring = map_sys_with(tx, &mut vas, DOMAIN_QMD_RING_BYTES, false)?;
        let cbuf0_ring = map_sys_with(tx, &mut vas, DOMAIN_CBUF0_RING_BYTES, false)?;
        let mut p = Vec::new();
        put32(&mut p, h_vaspace);
        put32(&mut p, 0);
        put64(&mut p, gpfifo.va);
        put32(&mut p, DOMAIN_GPFIFO_ENTRIES);
        put32(&mut p, 0); // flags
        put64(&mut p, userd.dma());
        put32(&mut p, GmmuAperture::SysMemCoherent as u32);
        put32(&mut p, 0); // engine: graphics/compute runlist
        let r = m.rpc.rm_alloc(H_CLIENT, H_DEVICE, h_channel, gpfifo_class, &p)?;
        made.push(h_channel);
        let chid = if r.len() >= 4 { le32(&r, 0) } else { return Err(NvError::FirmwareBad("a short channel allocation reply")) };
        let r = m.rpc.rm_control(H_CLIENT, h_channel, NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN, &[0u8; 4])?;
        if r.len() < 4 {
            return Err(NvError::FirmwareBad("a short work-submit token reply"));
        }
        let token = le32(&r, 0);
        m.rpc.rm_alloc(H_CLIENT, h_channel, h_compute, compute_class, &[])?;
        made.push(h_compute);
        m.rpc.rm_alloc(H_CLIENT, h_channel, h_copy, copy_class, &[])?;
        made.push(h_copy);
        invalidate_tlb(tx, vas.pdb_dma());
        let chan = pushbuf::Channel::new(gpfifo, DOMAIN_GPFIFO_ENTRIES, pb, sem, userd, token, usermode_offset);
        Ok(DomainChannel {
            chid,
            token,
            h_vaspace,
            h_channel,
            h_compute,
            h_copy,
            vas,
            chan,
            qmd_ring,
            qmd_put: 0,
            cbuf0_ring,
            cbuf0_put: 0,
            next_fence: 1,
            last_fence: 0,
            faulted: None,
            vram_maps: BTreeMap::new(),
            graph_refs: 0,
            local: None,
            pinned_maps: BTreeMap::new(),
            private_pinned: BTreeMap::new(),
            orphaned: false,
            threed: None,
        })
    }

    fn domain(&self, id: DomainChannelId) -> Result<&DomainChannel<'a, T>, NvError> {
        self.mock()?.domain_channels.get(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))
    }

    fn domain_mut(&mut self, id: DomainChannelId) -> Result<&mut DomainChannel<'a, T>, NvError> {
        self.mock_mut()?.domain_channels.get_mut(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))
    }

    pub fn destroy_domain_channel(&mut self, id: DomainChannelId) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.destroy_domain_channel(id);
        }
        let dom = self.domain(id)?;
        let (chid, orphaned) = (dom.chid, dom.orphaned);
        if !orphaned {
            // Idle, faulted or hung, the channel goes: only a hung one is worth a line.
            match (self.drain_domain_channel(id), self.cfg.log_sink) {
                (Err(e), Some(log)) if !matches!(e, NvError::Mmu(_)) => log(&format!("domain channel {chid}: its work did not finish ({e}); RM frees it unfinished")),
                _ => {}
            }
        }
        self.release_domain_channel(id)
    }

    /// Ask RM to stop and release the channel without entering a GPU fence wait.
    /// The caller has either finished its work or decided to tear down a stalled channel.
    pub fn release_domain_channel(&mut self, id: DomainChannelId) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.release_domain_channel(id);
        }
        {
            let m = self.mock_mut()?;
            let dom = m.domain_channels.get_mut(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
            if dom.graph_refs > 0 {
                return Err(NvError::InvalidArg("domain still referenced by a live NvGraph"));
            }
            let h_channel = dom.h_channel;
            let threed = match dom.threed.as_mut() {
                Some(t) => Self::rm_free_handle(&mut m.rpc, h_channel, &mut t.h_3d),
                None => Ok(()),
            };
            let children = threed.and(Self::rm_free_handle(&mut m.rpc, h_channel, &mut dom.h_copy)).and(Self::rm_free_handle(&mut m.rpc, h_channel, &mut dom.h_compute));
            if let Err(e) = Self::rm_free_handle(&mut m.rpc, H_DEVICE, &mut dom.h_channel) {
                dom.orphaned = true;
                return Err(children.err().unwrap_or(e));
            }
            (dom.h_copy, dom.h_compute) = (0, 0);
            if let Some(t) = dom.threed.as_mut() {
                t.h_3d = 0;
            }
        }
        let _ = self.poll_events();
        let tx = self.tx;
        let m = self.mock_mut()?;
        let dom = m.domain_channels.get_mut(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
        if let Err(e) = Self::rm_free_handle(&mut m.rpc, H_DEVICE, &mut dom.h_vaspace) {
            dom.orphaned = true;
            return Err(e);
        }
        for (va, len) in std::mem::take(&mut dom.vram_maps) {
            let unmapped = dom.vas.unmap_range(va, len);
            debug_assert!(unmapped.is_ok(), "a tracked domain mapping did not unmap: {unmapped:?}");
        }
        for (_, (va, len)) in std::mem::take(&mut dom.pinned_maps) {
            let unmapped = dom.vas.unmap_range(va, len);
            debug_assert!(unmapped.is_ok(), "a tracked domain mapping did not unmap: {unmapped:?}");
        }
        invalidate_tlb(tx, dom.vas.pdb_dma());
        let local = dom.local.take();
        m.domain_channels.remove(&id.0);
        if let Some(store) = local { self.free_vram(store.ptr)?; }
        Ok(())
    }

    /// Frees the RM object `*h` under `parent` and zeroes the handle (0: freed before).
    fn rm_free_handle(rpc: &mut GspRpcChannel<'a, T>, parent: u32, h: &mut u32) -> Result<(), NvError> {
        if *h != 0 {
            rpc.rm_free(H_CLIENT, parent, *h)?;
            *h = 0;
        }
        Ok(())
    }

    /// A domain channel that takes work and mappings: not one RM refused to free.
    fn live_domain(&self, id: DomainChannelId) -> Result<&DomainChannel<'a, T>, NvError> {
        let dom = self.domain(id)?;
        if dom.orphaned {
            return Err(NvError::InvalidArg("a domain channel RM refused to free"));
        }
        Ok(dom)
    }

    /// Maps `len` bytes of the VRAM heap at `ptr` (4 KiB aligned and sized) into the domain's
    /// address space at the same address, writable or read-only (a kernel's code: GPU W^X).
    pub fn map_domain_vram(&mut self, id: DomainChannelId, ptr: GpuPtr, len: u64, writable: bool) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.map_domain_vram(id, ptr, len, writable);
        }
        let tx = self.tx;
        let m = self.mock_mut()?;
        let dom = m.domain_channels.get_mut(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
        if dom.orphaned {
            return Err(NvError::InvalidArg("a domain channel RM refused to free"));
        }
        if let Some(alloc) = m.virtual_vram.containing(ptr.0, len) {
            if ptr.0 % FRAME_BYTES != 0 || len % FRAME_BYTES != 0 {
                return Err(NvError::InvalidArg("domain virtual VRAM mapping must span whole frames"));
            }
            let start = ((ptr.0 - alloc.gpu_ptr().0) / FRAME_BYTES) as usize;
            dom.vas.map_vram_frames(ptr.0, &alloc.frames[start..start + (len / FRAME_BYTES) as usize], writable)?;
        } else {
            let off = ptr.0.checked_sub(m.heap.va).ok_or(NvError::InvalidArg("not a VRAM-heap address"))?;
            if len == 0 || len % 4096 != 0 || off % 4096 != 0 || !m.heap.contains(off, len) {
                return Err(NvError::InvalidArg("a domain VRAM mapping not 4 KiB aligned or outside the heap"));
            }
            // The permanent primary-channel heap also aliases borrowed frames.
            // Domains may only import a block currently owned by a direct allocation.
            if !m.heap.allocation_at(off).is_some_and(|(start, bytes)| off + len <= start + bytes) {
                return Err(NvError::InvalidArg("a domain VRAM mapping outside a live allocation"));
            }
            dom.vas.map_range(ptr.0, m.heap.phys + off, len, GmmuAperture::VidMem, GpuPageSize::Page4K, writable)?;
        }
        dom.vram_maps.insert(ptr.0, len);
        invalidate_tlb(tx, dom.vas.pdb_dma());
        Ok(())
    }

    /// Unmaps what `map_domain_vram` mapped at `ptr` (the same `len`).
    pub fn unmap_domain_vram(&mut self, id: DomainChannelId, ptr: GpuPtr, len: u64) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.unmap_domain_vram(id, ptr, len);
        }
        let dom = self.domain_mut(id)?;
        if dom.vram_maps.get(&ptr.0) != Some(&len) {
            return Err(NvError::InvalidArg("not a VRAM range mapped in this domain"));
        }
        dom.vas.unmap_range(ptr.0, len)?;
        dom.vram_maps.remove(&ptr.0);
        Ok(())
    }

    /// Maps a pinned buffer read-only into the domain's address space, at an address of that
    /// space (returned; the driver's own mapping of it is another): a staging ring the host
    /// fills and the domain's copy engine reads (`upload_on`). Once per buffer and domain.
    pub fn map_domain_pinned(&mut self, id: DomainChannelId, pinned: PinnedId) -> Result<GpuPtr, NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.map_domain_pinned(id, pinned);
        }
        self.map_domain_pinned_rw(id, pinned, false)
    }

    /// Map coherent pages in this domain. Only the owning domain can resolve private pages.
    pub fn map_domain_pinned_rw(&mut self, id: DomainChannelId, pinned: PinnedId, writable: bool) -> Result<GpuPtr, NvError> {
        self.live_domain(id)?;
        let tx = self.tx;
        let m = self.mock_mut()?;
        let dom = m.domain_channels.get_mut(&id.0).expect("live domain");
        let (buffers, len, align) = if let Some(b) = dom.private_pinned.get(&pinned.0) {
            (b.buf.buffers(), b.buf.len as u64, b.align)
        } else {
            let b = m.pinned.get(&pinned.0).ok_or(NvError::InvalidArg("not a live pinned buffer"))?;
            (std::slice::from_ref(&b.buf), b.buf.len() as u64, 4096)
        };
        if dom.pinned_maps.contains_key(&pinned.0) {
            return Err(NvError::InvalidArg("a pinned buffer the domain maps already"));
        }
        let va = dom.vas.alloc_va(len, align)?;
        let mut mapped = 0;
        for buf in buffers {
            let bytes = buf.len() as u64;
            if let Err(e) = dom.vas.map_range(va + mapped, buf.dma(), bytes, GmmuAperture::SysMemCoherent, GpuPageSize::Page4K, writable) {
                if mapped != 0 { dom.vas.unmap_range(va, mapped)?; }
                dom.vas.free_va(va, len);
                return Err(e);
            }
            mapped += bytes;
        }
        dom.pinned_maps.insert(pinned.0, (va, len));
        invalidate_tlb(tx, dom.vas.pdb_dma());
        Ok(GpuPtr(va))
    }

    /// Unmaps what `map_domain_pinned` mapped. The domain's submitted work must be done with
    /// it (its last upload's fence completed).
    pub fn unmap_domain_pinned(&mut self, id: DomainChannelId, pinned: PinnedId) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.unmap_domain_pinned(id, pinned);
        }
        let tx = self.tx;
        let dom = self.domain_mut(id)?;
        let Some(&(va, len)) = dom.pinned_maps.get(&pinned.0) else {
            return Err(NvError::InvalidArg("not a pinned buffer mapped in this domain"));
        };
        dom.vas.unmap_range(va, len)?;
        dom.vas.free_va(va, len);
        dom.pinned_maps.remove(&pinned.0);
        invalidate_tlb(tx, dom.vas.pdb_dma());
        Ok(())
    }

    /// Room for `bytes` in one of the domain's rings; when the ring wraps, the domain's GPU
    /// work is done with all of it first.
    fn domain_ring_room(&mut self, id: DomainChannelId, which: Ring, bytes: usize) -> Result<usize, NvError> {
        let dom = self.domain(id)?;
        let (put, len) = match which {
            Ring::Push => (dom.chan.pb_put, dom.chan.pb.buf.len()),
            Ring::Qmd => (dom.qmd_put, dom.qmd_ring.buf.len()),
            Ring::Cbuf0 => (dom.cbuf0_put, dom.cbuf0_ring.buf.len()),
            Ring::Push3d => dom.threed.as_ref().map(|t| (t.put, t.ring.buf.len())).ok_or(NO_3D)?,
        };
        if bytes > len {
            return Err(NvError::InvalidArg("a submission larger than its ring"));
        }
        let at = if put + bytes <= len {
            put
        } else {
            let (last, t) = (dom.last_fence, self.cfg.rpc_timeout_ms);
            self.wait_domain_fence(id, last, t)?;
            0
        };
        let next = (at + bytes).next_multiple_of(256);
        let dom = self.domain_mut(id)?;
        match which {
            Ring::Push => dom.chan.pb_put = next,
            Ring::Qmd => dom.qmd_put = next,
            Ring::Cbuf0 => dom.cbuf0_put = next,
            Ring::Push3d => dom.threed.as_mut().ok_or(NO_3D)?.put = next,
        }
        Ok(at)
    }

    /// `submit` on a domain's channel: `methods`, a semaphore release of its next fence and
    /// its doorbell; returns that fence.
    fn submit_on(&mut self, id: DomainChannelId, methods: pushbuf::PushBuf) -> Result<u64, NvError> {
        self.submit_on_in(id, Ring::Push, methods)
    }

    /// `submit_on` through the domain's pushbuffer ring `ring` (`Push` or `Push3d`).
    fn submit_on_in(&mut self, id: DomainChannelId, ring: Ring, mut methods: pushbuf::PushBuf) -> Result<u64, NvError> {
        let dom = self.live_domain(id)?;
        if dom.faulted.is_some() {
            return Err(NvError::Mmu("the domain's channel stopped on a GPU MMU fault"));
        }
        let value = dom.next_fence;
        methods.sem_release(dom.chan.sem.va, value, true);
        methods.non_stall_interrupt();
        let at = self.domain_ring_room(id, ring, methods.words.len() * 4)?;
        if self.domain(id)?.chan.gpfifo_full() {
            let (last, t) = (self.domain(id)?.last_fence, self.cfg.rpc_timeout_ms);
            self.wait_domain_fence(id, last, t)?;
        }
        let tx = self.tx;
        let dom = self.domain_mut(id)?;
        let pb = match (ring, &dom.threed) {
            (Ring::Push3d, Some(t)) => &t.ring,
            (Ring::Push3d, None) => return Err(NO_3D),
            _ => &dom.chan.pb,
        };
        pb.buf.write(at, &methods.bytes())?;
        let va = pb.va + at as u64;
        dom.chan.push_entry(va, methods.words.len() as u32)?;
        fence(Ordering::Release);
        dom.chan.write_gp_put()?;
        fence(Ordering::SeqCst);
        tx.bar0_write32(dom.chan.doorbell_offset(), dom.token);
        dom.next_fence += 1;
        dom.last_fence = value;
        Ok(value)
    }

    /// `submit_on_in` that never waits. Each run of `runs` (whole methods, at most a segment
    /// each) goes as a pushbuffer segment of its own with its own fence, all behind one
    /// doorbell; the last fence is returned. All of them go or none does: `Ok(None)` (busy)
    /// when the GPFIFO has no entry for every run, or when the ring has no room left before
    /// its end and the GPU is not yet done with what was submitted (a ring is reused from its
    /// start only once it is). Nothing is written then, and the caller tries again after the
    /// domain's next completed fence. Runs that do not fit the ring together are refused: the
    /// caller submits them in pieces.
    fn try_submit_runs(&mut self, id: DomainChannelId, ring: Ring, runs: &[&[u32]]) -> Result<Option<u64>, NvError> {
        self.try_submit_runs_with(id, ring, runs, |_| Ok(()))
    }

    /// Commit auxiliary rings only once every entry and pushbuffer segment fits.
    fn try_submit_runs_with(&mut self, id: DomainChannelId, ring: Ring, runs: &[&[u32]],
        commit: impl FnOnce(&mut DomainChannel<'a, T>) -> Result<(), NvError>,
    ) -> Result<Option<u64>, NvError> {
        let dom = self.live_domain(id)?;
        if dom.faulted.is_some() {
            return Err(NvError::Mmu("the domain's channel stopped on a GPU MMU fault"));
        }
        let (put, len) = match (ring, &dom.threed) {
            (Ring::Push, _) => (dom.chan.pb_put, dom.chan.pb.buf.len()),
            (Ring::Push3d, Some(t)) => (t.put, t.ring.buf.len()),
            (Ring::Push3d, None) => return Err(NO_3D),
            _ => return Err(NvError::InvalidArg("not a pushbuffer ring")),
        };
        let segment = |words: usize| (4 * (words + pushbuf::FENCE_TAIL_WORDS)).next_multiple_of(256);
        let total: usize = runs.iter().map(|r| segment(r.len())).sum();
        if total > len {
            return Err(NvError::InvalidArg("more methods in one submission than its ring holds"));
        }
        let entries = dom.chan.entries;
        let pending = (dom.chan.gp_put + entries - dom.chan.gp_get() % entries) % entries;
        if runs.len() as u32 > entries - 1 - pending {
            return Ok(None);
        }
        fence(Ordering::Acquire);
        let idle = self.domain_completed_fence(id)? >= dom.last_fence;
        let mut at = match put + total <= len {
            true => put,
            false if idle => 0,
            false => return Ok(None),
        };
        let tx = self.tx;
        let dom = self.domain_mut(id)?;
        dom.next_fence.checked_add(runs.len() as u64).ok_or(NvError::InvalidArg("domain fence overflow"))?;
        commit(dom)?;
        let sem = dom.chan.sem.va;
        let mut value = dom.next_fence;
        for run in runs {
            let mut methods = pushbuf::PushBuf { words: run.to_vec() };
            methods.sem_release(sem, value, true);
            methods.non_stall_interrupt();
            let pb = match (ring, &dom.threed) {
                (Ring::Push3d, Some(t)) => &t.ring,
                (Ring::Push3d, None) => return Err(NO_3D),
                _ => &dom.chan.pb,
            };
            pb.buf.write(at, &methods.bytes())?;
            let va = pb.va + at as u64;
            dom.chan.push_entry(va, methods.words.len() as u32)?;
            at += segment(run.len());
            value += 1;
        }
        match (ring, dom.threed.as_mut()) {
            (Ring::Push3d, Some(t)) => t.put = at,
            _ => dom.chan.pb_put = at,
        }
        fence(Ordering::Release);
        dom.chan.write_gp_put()?;
        fence(Ordering::SeqCst);
        tx.bar0_write32(dom.chan.doorbell_offset(), dom.token);
        dom.next_fence = value;
        dom.last_fence = value - 1;
        Ok(Some(value - 1))
    }

    /// Nonblocking copy of a completed image into the display's possible scanout surfaces.
    /// The caller owns the channel and all surfaces, and retains them up to the returned fence.
    pub fn try_copy_scanout_on(&mut self, id: DomainChannelId, src: &surface::Surface3d, destinations: &[surface::Surface3d]) -> Result<Option<u64>, NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.try_copy_scanout_on(id, src, destinations);
        }
        let mut pb = pushbuf::PushBuf::new();
        for dst in destinations.iter().filter(|dst| dst.ptr != src.ptr) {
            src.copy_to(&mut pb, dst)?;
        }
        self.try_submit_runs(id, Ring::Push, &[&pb.words])
    }

    /// Copies `len` bytes at `offset` of the pinned buffer `staging` (mapped in the domain,
    /// `map_domain_pinned`) to `dst` (VRAM the domain maps writable) with the copy engine of
    /// the domain's own channel, so the copy is ordered ahead of whatever the domain submits
    /// next. Never waits: `Ok(None)` is busy, as in `try_submit_3d_on`; otherwise the fence
    /// that completes with the copy. The bytes must stay in `staging` until that fence.
    pub fn upload_on(&mut self, id: DomainChannelId, staging: PinnedId, offset: u64, dst: GpuPtr, len: u64) -> Result<Option<u64>, NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.upload_on(id, staging, offset, dst, len);
        }
        let dom = self.live_domain(id)?;
        let Some(&(va, mapped)) = dom.pinned_maps.get(&staging.0) else {
            return Err(NvError::InvalidArg("a staging buffer the domain does not map"));
        };
        if len == 0 || offset.checked_add(len).is_none_or(|end| end > mapped) || dst.0.checked_add(len).is_none_or(|end| end >> 49 != 0) {
            return Err(NvError::InvalidArg("an upload of no bytes, past its staging buffer or past the GPU's address space"));
        }
        let mut pb = pushbuf::PushBuf::new();
        ce::ce_copy(&mut pb, va + offset, dst.0, len);
        self.try_submit_runs(id, Ring::Push, &[&pb.words])
    }

    /// One pitched rectangle on the domain's copy engine. Both addresses are in its
    /// address space. The caller retains both allocations through the returned fence.
    pub fn upload_rect_on(&mut self, ch: DomainChannelId, src: u64, src_pitch: u32, dst: u64, dst_pitch: u32, row_bytes: u32, rows: u32) -> Result<Option<u64>, NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.upload_rect_on(ch, src, src_pitch, dst, dst_pitch, row_bytes, rows);
        }
        let mut pb = pushbuf::PushBuf::new();
        ce::ce_copy_2d(&mut pb, src, src_pitch, dst, dst_pitch, row_bytes, rows)?;
        self.try_submit_runs(ch, Ring::Push, &[&pb.words])
    }

    /// The bounds of a staging allocation in this particular domain.
    pub fn domain_pinned_range(&self, ch: DomainChannelId, staging: PinnedId) -> Result<(u64, u64), NvError> {
        if let DeviceBackend::Gb202(rt) = &self.backend {
            return rt.domain_pinned_range(ch, staging);
        }
        self.domain(ch)?.pinned_maps.get(&staging.0).copied().ok_or(NvError::InvalidArg("a staging buffer the domain does not map"))
    }

    /// A single domain launch, with the same atomic reservation as a mixed batch.
    pub fn try_launch_kernel_on(&mut self, id: DomainChannelId, kernel: &NvKernel, grid: [u32; 3], packed_params: &[u8]) -> Result<Option<u64>, NvError> {
        self.try_submit_domain_cmds(id, &[gpu_exec::DomainCmd::Dispatch { kernel, grid, params: packed_params }])
    }

    /// Launches `grid` CTAs of `kernel` on the domain's channel (the kernel's code and every
    /// buffer it touches must be mapped there); returns the domain fence that completes with
    /// it. Spill storage belongs to this domain until it stops.
    pub fn launch_kernel_on(&mut self, id: DomainChannelId, kernel: &NvKernel, grid: [u32; 3], packed_params: &[u8]) -> Result<u64, NvError> {
        if matches!(self.backend, DeviceBackend::Gb202(_)) {
            loop {
                if let Some(f) = self.try_launch_kernel_on(id, kernel, grid, packed_params)? { return Ok(f) }
                self.drain()?;
            }
        }
        if self.live_domain(id)?.faulted.is_some() {
            return Err(NvError::Mmu("the domain's channel stopped on a GPU MMU fault"));
        }
        let desc = &kernel.desc;
        let cbuf0 = launch::build_cbuf0(desc, grid, packed_params)?;
        let mut pb = pushbuf::PushBuf::new();
        if desc.local_mem_bytes != 0 {
            self.drain_domain_channel(id)?;
            self.ensure_domain_local(id, desc.local_mem_bytes)?.bind(&mut pb);
        }
        let at = self.domain_ring_room(id, Ring::Cbuf0, cbuf0.len())?;
        let dom = self.domain(id)?;
        dom.cbuf0_ring.buf.write(at, &cbuf0)?;
        let cbuf0_va = GpuPtr(dom.cbuf0_ring.va + at as u64);
        let qmd = qmd::QmdV5::from_desc(kernel.program_va, desc, grid, cbuf0_va, desc.cbuf0_size, None)?;
        let at = self.domain_ring_room(id, Ring::Qmd, 256)?;
        let dom = self.domain(id)?;
        dom.qmd_ring.buf.write(at, &qmd.to_bytes())?;
        pb.launch_qmd(dom.qmd_ring.va + at as u64);
        self.submit_on(id, pb)
    }

    /// The last fence the domain's channel released.
    pub fn domain_completed_fence(&self, id: DomainChannelId) -> Result<u64, NvError> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.domain_completed_fence(id),
            DeviceBackend::Mock(_) => Ok(self.domain(id)?.chan.sem.buf.read_u64(0).unwrap_or(0)),
        }
    }

    /// The last fence submitted on the domain's channel (0: none yet).
    pub fn domain_last_fence(&self, id: DomainChannelId) -> Option<u64> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.domain_last_fence(id),
            DeviceBackend::Mock(m) => m.domain_channels.get(&id.0).map(|d| d.last_fence),
        }
    }

    /// The faulting GPU VA, once the domain's channel stopped on an MMU fault. Where all domains
    /// share one queue (`shared_graphics_queue`) this is that queue's fault, whoever caused it.
    pub fn domain_fault_va(&self, id: DomainChannelId) -> Option<u64> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.fault_va(),
            DeviceBackend::Mock(m) => m.domain_channels.get(&id.0).and_then(|d| d.faulted),
        }
    }

    /// The hardware channel id of the domain's channel.
    pub fn domain_chid(&self, id: DomainChannelId) -> Option<u32> {
        match &self.backend {
            DeviceBackend::Gb202(_) => Some(self.info.chid),
            DeviceBackend::Mock(m) => m.domain_channels.get(&id.0).map(|d| d.chid),
        }
    }

    /// The page directory of the domain's address space.
    pub fn domain_pdb_dma(&self, id: DomainChannelId) -> Option<u64> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => Some(rt.pdb_dma()),
            DeviceBackend::Mock(m) => m.domain_channels.get(&id.0).map(|d| d.vas.pdb_dma()),
        }
    }

    /// Channel 0's page directory (the driver's own address space).
    pub fn pdb_dma(&self) -> u64 {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.pdb_dma(),
            DeviceBackend::Mock(m) => m.vas.pdb_dma(),
        }
    }

    pub fn domain_channel_count(&self) -> usize {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.domain_channel_count(),
            DeviceBackend::Mock(m) => m.domain_channels.len(),
        }
    }

    /// Where `va` leads in the domain's address space.
    pub fn domain_va_walk(&self, id: DomainChannelId, va: u64) -> Option<(GmmuAperture, u64, GpuPageSize, bool)> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.domain_va_walk(id, va),
            DeviceBackend::Mock(m) => m.domain_channels.get(&id.0).and_then(|d| d.vas.walk(va)),
        }
    }

    /// `wait_fence` on a domain's channel: the domain's own fault (its `RC_TRIGGERED`) ends the
    /// wait with `NvError::Mmu`; another channel's does not.
    pub fn wait_domain_fence(&mut self, id: DomainChannelId, fence_value: u64, timeout_ms: u32) -> Result<(), NvError> {
        self.fence_waits += 1;
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.wait_domain_fence(id, fence_value, timeout_ms);
        }
        let deadline = self.tx.monotonic_ns() + u64::from(timeout_ms) * 1_000_000;
        loop {
            fence(Ordering::Acquire);
            if self.domain_completed_fence(id)? >= fence_value {
                return Ok(());
            }
            self.poll_events()?;
            if self.domain(id)?.faulted.is_some() {
                return Err(NvError::Mmu("the domain's channel stopped on a GPU MMU fault"));
            }
            let now = self.tx.monotonic_ns();
            if now >= deadline {
                return Err(NvError::GspTimeout("a domain fence"));
            }
            let left = ((deadline - now) / 1_000_000).clamp(1, u64::from(u32::MAX)) as u32;
            self.wait_mock_irq(left)?;
        }
    }

    /// Waits for everything submitted on the domain's channel (nothing on a faulted one).
    pub fn drain_domain_channel(&mut self, id: DomainChannelId) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.drain_domain_channel(id);
        }
        let dom = self.domain(id)?;
        if dom.faulted.is_none() && dom.last_fence > 0 {
            let (f, t) = (dom.last_fence, self.cfg.rpc_timeout_ms);
            self.wait_domain_fence(id, f, t)
        } else {
            Ok(())
        }
    }

    // --- The 3D engine (Slice 6A) ---

    /// The 3D class a 3D object of this GPU is made of.
    fn threed_class(&self) -> Result<u32, NvError> {
        self.info.threed_class.ok_or(NvError::InvalidArg("the GPU lists no 3D class this driver knows"))
    }

    pub fn ensure_3d(&mut self) -> Result<(), NvError> {
        if matches!(self.backend, DeviceBackend::Gb202(_)) {
            return Ok(());
        }
        let class = self.threed_class()?;
        let (tx, bytes) = (self.tx, self.cfg.threed_pushbuf_bytes.max(MIN_3D_PUSHBUF_BYTES));
        if self.mock()?.threed.is_none() {
            let m = self.mock_mut()?;
            let ring = map_sys(tx, &mut m.vas, bytes)?;
            invalidate_tlb(tx, m.vas.pdb_dma());
            if let Err(e) = m.rpc.rm_alloc(H_CLIENT, H_CHANNEL, H_3D, class, &[]) {
                let len = ring.buf.len() as u64;
                if m.vas.unmap_range(ring.va, len).is_ok() {
                    m.vas.free_va(ring.va, len);
                }
                invalidate_tlb(tx, m.vas.pdb_dma());
                return Err(e);
            }
            m.objects.push((H_CHANNEL, H_3D));
            m.threed = Some(Chan3d { h_3d: H_3D, ring, put: 0, bound: false });
        }
        if self.mock()?.threed.as_ref().is_some_and(|t| t.bound) {
            return Ok(());
        }
        let f = self.submit_in(Ring::Push3d, Self::bind_3d(class))?;
        self.wait_fence(f, self.cfg.rpc_timeout_ms)?;
        self.mock_mut()?.threed.as_mut().ok_or(NO_3D)?.bound = true;
        Ok(())
    }

    /// The methods that bind `class` on subchannel 0 and set its start state.
    fn bind_3d(class: u32) -> pushbuf::PushBuf {
        let mut pb = pushbuf::PushBuf::new();
        pb.set_object(pushbuf::SUBCH_3D, class);
        eng3d::Push3d::new(&mut pb).init_state();
        pb
    }

    pub fn ensure_domain_3d(&mut self, id: DomainChannelId) -> Result<(), NvError> {
        if matches!(self.backend, DeviceBackend::Gb202(_)) {
            return Ok(());
        }
        let f = loop {
            if let Some(f) = self.issue_domain_3d(id)? {
                break f;
            }
            self.drain_domain_channel(id)?;
        };
        if f != 0 {
            self.wait_domain_fence(id, f, self.cfg.rpc_timeout_ms)?;
            self.finish_domain_3d(id)?;
        }
        Ok(())
    }

    /// Issue the initial 3D bind without waiting for ring space or completion. A zero
    /// fence denotes an already bound object. Finish the bind after its fence releases.
    pub fn issue_domain_3d(&mut self, id: DomainChannelId) -> Result<Option<u64>, NvError> {
        if matches!(self.backend, DeviceBackend::Gb202(_)) {
            return Ok(Some(0));
        }
        let class = self.threed_class()?;
        let dom = self.live_domain(id)?;
        if dom.faulted.is_some() {
            return Err(NvError::Mmu("the domain's channel stopped on a GPU MMU fault"));
        }
        if dom.threed.is_none() {
            let h_channel = dom.h_channel;
            let h_3d = self.domain_rm_handle();
            let tx = self.tx;
            let m = self.mock_mut()?;
            let dom = m.domain_channels.get_mut(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
            let ring = map_sys_with(tx, &mut dom.vas, DOMAIN_3D_PUSHBUF_BYTES, false)?;
            invalidate_tlb(tx, dom.vas.pdb_dma());
            if let Err(e) = m.rpc.rm_alloc(H_CLIENT, h_channel, h_3d, class, &[]) {
                let len = ring.buf.len() as u64;
                if dom.vas.unmap_range(ring.va, len).is_ok() {
                    dom.vas.free_va(ring.va, len);
                }
                invalidate_tlb(tx, dom.vas.pdb_dma());
                return Err(e);
            }
            dom.threed = Some(Chan3d { h_3d, ring, put: 0, bound: false });
        }
        if self.domain(id)?.threed.as_ref().is_some_and(|t| t.bound) {
            return Ok(Some(0));
        }
        self.try_submit_runs(id, Ring::Push3d, &[&Self::bind_3d(class).words])
    }

    pub fn finish_domain_3d(&mut self, id: DomainChannelId) -> Result<(), NvError> {
        if matches!(self.backend, DeviceBackend::Gb202(_)) {
            return Ok(());
        }
        self.domain_mut(id)?.threed.as_mut().ok_or(NO_3D)?.bound = true;
        Ok(())
    }

    /// Channel 0 has a bound 3D object.
    pub fn has_3d(&self) -> bool {
        match &self.backend {
            DeviceBackend::Gb202(_) => true,
            DeviceBackend::Mock(m) => m.threed.as_ref().is_some_and(|t| t.bound),
        }
    }

    /// The domain's channel has a bound 3D object.
    pub fn domain_has_3d(&self, id: DomainChannelId) -> bool {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.domain_has_3d(id),
            DeviceBackend::Mock(m) => m.domain_channels.get(&id.0).is_some_and(|d| d.threed.as_ref().is_some_and(|t| t.bound)),
        }
    }

    /// The words of 3D methods one segment of a ring of `ring_bytes` holds before its fence.
    fn segment_words(ring_bytes: usize) -> usize {
        ring_bytes / 4 - pushbuf::FENCE_TAIL_WORDS
    }

    pub fn submit_3d(&mut self, methods: &pushbuf::PushBuf) -> Result<u64, NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.submit_3d(methods);
        }
        let ring = match &self.mock()?.threed {
            Some(t) if t.bound => t.ring.buf.len(),
            _ => return Err(NO_3D),
        };
        let runs = pushbuf::split_methods(&methods.words, Self::segment_words(ring))?;
        let mut last = None;
        for run in runs {
            last = Some(self.submit_in(Ring::Push3d, pushbuf::PushBuf { words: run.to_vec() })?);
        }
        match last {
            Some(f) => Ok(f),
            None => self.submit_in(Ring::Push3d, pushbuf::PushBuf::new()),
        }
    }

    pub fn submit_3d_on(&mut self, id: DomainChannelId, methods: &pushbuf::PushBuf) -> Result<u64, NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.submit_3d_on(id, methods);
        }
        let ring = match &self.live_domain(id)?.threed {
            Some(t) if t.bound => t.ring.buf.len(),
            _ => return Err(NO_3D),
        };
        let runs = pushbuf::split_methods(&methods.words, Self::segment_words(ring))?;
        let mut last = None;
        for run in runs {
            last = Some(self.submit_on_in(id, Ring::Push3d, pushbuf::PushBuf { words: run.to_vec() })?);
        }
        match last {
            Some(f) => Ok(f),
            None => self.submit_on_in(id, Ring::Push3d, pushbuf::PushBuf::new()),
        }
    }

    pub fn try_submit_3d_on(&mut self, id: DomainChannelId, methods: &pushbuf::PushBuf) -> Result<Option<u64>, NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.try_submit_3d_on(id, methods);
        }
        let ring = match &self.live_domain(id)?.threed {
            Some(t) if t.bound => t.ring.buf.len(),
            _ => return Err(NO_3D),
        };
        let runs = pushbuf::split_methods(&methods.words, Self::segment_words(ring))?;
        if runs.is_empty() {
            return self.try_submit_runs(id, Ring::Push3d, &[&[]]);
        }
        self.try_submit_runs(id, Ring::Push3d, &runs)
    }

    pub fn domain_3d_submit_words(&self, id: DomainChannelId) -> Result<usize, NvError> {
        if let DeviceBackend::Gb202(rt) = &self.backend {
            return rt.domain_3d_submit_words(id);
        }
        match &self.live_domain(id)?.threed {
            Some(t) if t.bound => Ok(Self::segment_words(t.ring.buf.len())),
            _ => Err(NO_3D),
        }
    }

    pub fn set_channel_priority(&mut self, id: Option<DomainChannelId>, _priority: ChannelPriority) -> Result<(), NvError> {
        if matches!(self.backend, DeviceBackend::Gb202(_)) {
            return Ok(());
        }
        match id {
            Some(id) => self.live_domain(id).map(|_| ()),
            None => Ok(()),
        }
    }

    // --- Pinned host-visible memory ---

    pub fn alloc_pinned(&mut self, bytes: usize, dma_flags: u32) -> Result<PinnedInfo, NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.alloc_pinned(bytes, dma_flags);
        }
        if bytes == 0 {
            return Err(NvError::InvalidArg("a pinned buffer of 0 bytes"));
        }
        let tx = self.tx;
        let m = self.mock_mut()?;
        let buf = Buf::new(tx, bytes, dma_flags)?;
        let len = buf.len() as u64;
        let va = m.vas.alloc_va(len, 4096)?;
        if let Err(e) = m.vas.map_range(va, buf.dma(), len, GmmuAperture::SysMemCoherent, GpuPageSize::Page4K, true) {
            m.vas.free_va(va, len);
            return Err(e);
        }
        invalidate_tlb(tx, m.vas.pdb_dma());
        let key = m.next_pinned_key();
        m.pinned.insert(key, std::sync::Arc::new(GpuBuf { buf, va }));
        Ok(PinnedInfo { id: PinnedId(key), gpu_va: GpuPtr(va), len: bytes })
    }

    fn pinned_buf(&self, id: PinnedId) -> Result<&GpuBuf<'a, T>, NvError> {
        self.mock()?.pinned.get(&id.0).map(std::sync::Arc::as_ref).ok_or(NvError::InvalidArg("not a live pinned buffer"))
    }

    pub fn pinned_write(&self, id: PinnedId, offset: usize, src: &[u8]) -> Result<(), NvError> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.pinned_write(id, offset, src),
            DeviceBackend::Mock(_) => self.pinned_buf(id)?.buf.write(offset, src),
        }
    }

    pub fn pinned_read(&self, id: PinnedId, offset: usize, dst: &mut [u8]) -> Result<(), NvError> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.pinned_read(id, offset, dst),
            DeviceBackend::Mock(_) => self.pinned_buf(id)?.buf.read(offset, dst),
        }
    }

    /// Keep a completed screen readback's CPU pages alive while the presenter copies its
    /// rows outside the device lock. The caller serializes reuse against the next GPU write.
    pub fn screen_readback(&self, id: PinnedId) -> Result<std::sync::Arc<GpuBuf<'a, T>>, NvError> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.screen_readback(id),
            DeviceBackend::Mock(m) => m.pinned.get(&id.0).cloned().ok_or(NvError::InvalidArg("not a live screen staging buffer")),
        }
    }

    pub fn pinned_gpu_va(&self, id: PinnedId) -> Option<GpuPtr> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.pinned_gpu_va(id),
            DeviceBackend::Mock(m) => m.pinned.get(&id.0).map(|b| GpuPtr(b.va)),
        }
    }

    pub fn pinned_live_count(&self) -> usize {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.pinned_live_count(),
            DeviceBackend::Mock(m) => m.pinned.len() + m.domain_channels.values().map(|d| d.private_pinned.len()).sum::<usize>(),
        }
    }

    pub fn free_pinned(&mut self, id: PinnedId) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.free_pinned(id);
        }
        {
            let m = self.mock()?;
            if !m.pinned.contains_key(&id.0) {
                return Err(NvError::InvalidArg("not a live pinned buffer"));
            }
            if m.domain_channels.values().any(|d| d.pinned_maps.contains_key(&id.0)) {
                return Err(NvError::InvalidArg("a pinned buffer a domain still maps"));
            }
        }
        let idle = self.drain();
        if let Err(e) = &idle {
            if self.mock()?.faulted.is_none() {
                return Err(e.clone());
            }
        }
        let released = self.release_pinned(id);
        idle.and(released)
    }

    pub fn release_pinned(&mut self, id: PinnedId) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.release_pinned(id);
        }
        let m = self.mock_mut()?;
        if m.domain_channels.values().any(|d| d.pinned_maps.contains_key(&id.0)) {
            return Err(NvError::InvalidArg("a pinned buffer a domain still maps"));
        }
        let gbuf = m.pinned.remove(&id.0).ok_or(NvError::InvalidArg("not a live pinned buffer"))?;
        let len = gbuf.buf.len() as u64;
        let r = m.vas.unmap_range(gbuf.va, len);
        if r.is_ok() {
            m.vas.free_va(gbuf.va, len);
        }
        drop(gbuf);
        r
    }

    /// Waits for everything submitted (nothing to wait for on a faulted channel).
    pub fn drain(&mut self) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.drain();
        }
        let (faulted, last_fence) = {
            let m = self.mock()?;
            (m.faulted.is_some(), m.last_fence)
        };
        if !faulted && last_fence > 0 {
            let t = self.cfg.rpc_timeout_ms;
            self.wait_fence(last_fence, t)
        } else {
            Ok(())
        }
    }

    // --- Local memory ---

    fn domain_local(&self, id: DomainChannelId) -> Result<Option<LocalStore>, NvError> {
        match &self.backend {
            DeviceBackend::Mock(_) => Ok(self.live_domain(id)?.local),
            DeviceBackend::Gb202(rt) => rt.domain_local(id),
        }
    }

    // Grow only at an idle boundary. Resident graphs own their own addresses.
    fn ensure_domain_local(&mut self, id: DomainChannelId, bytes: u32) -> Result<LocalStore, NvError> {
        let layout = LocalLayout::new(bytes, self.info.sm_count, matches!(self.backend, DeviceBackend::Gb202(_)))?;
        let old = self.domain_local(id)?;
        if let Some(store) = old {
            if store.layout.stride >= layout.stride { return Ok(store) }
            if self.domain_completed_fence(id)? < self.domain_last_fence(id).unwrap_or(0) {
                return Err(NvError::InvalidArg("spill store still in use"));
            }
        }
        let ptr = self.alloc_vram(layout.bytes, 4096)?;
        if let Err(e) = self.map_domain_vram(id, ptr, layout.bytes, true) {
            let _ = self.free_vram(ptr);
            return Err(e);
        }
        let store = LocalStore { ptr, layout };
        match &mut self.backend {
            DeviceBackend::Mock(_) => self.domain_mut(id)?.local = Some(store),
            DeviceBackend::Gb202(rt) => rt.set_domain_local(id, store)?,
        }
        if let Some(old) = old {
            self.unmap_domain_vram(id, old.ptr, old.layout.bytes)?;
            self.free_vram(old.ptr)?;
        }
        Ok(store)
    }

    pub fn ensure_local_mem(&mut self, bytes_per_thread: u32) -> Result<(), NvError> {
        if bytes_per_thread == 0 {
            return Ok(());
        }
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.ensure_local_mem(bytes_per_thread);
        }
        let per_sm = LocalLayout::new(bytes_per_thread, self.info.sm_count, false)?.stride;
        let (has_enough, heap_size) = {
            let m = self.mock()?;
            (m.local_mem.is_some_and(|(_, cur)| cur >= per_sm), m.heap.size)
        };
        if has_enough {
            return Ok(());
        }
        let total = per_sm.checked_mul(u64::from(self.info.sm_count.max(1))).filter(|&t| t <= heap_size).ok_or(NvError::VramOutOfMemory)?;
        self.drain()?;
        let ptr = match self.alloc_vram(total, 4096) {
            Ok(p) => p,
            Err(NvError::VramOutOfMemory) if self.mock()?.local_mem.is_some() => {
                self.update_compute_windows(0, 0)?;
                let Some((old, old_per_sm)) = self.mock_mut()?.local_mem.take() else { return Err(NvError::VramOutOfMemory) };
                let old_total = old_per_sm * u64::from(self.info.sm_count.max(1));
                self.free_vram(old)?;
                match self.alloc_vram(total, 4096) {
                    Ok(p) => p,
                    Err(e) => {
                        let back = self.alloc_vram(old_total, 4096)?;
                        if let Err(e2) = self.update_compute_windows(back.0, old_per_sm) {
                            let _ = self.free_vram(back);
                            return Err(e2);
                        }
                        self.mock_mut()?.local_mem = Some((back, old_per_sm));
                        return Err(e);
                    }
                }
            }
            Err(e) => return Err(e),
        };
        if let Err(e) = self.update_compute_windows(ptr.0, per_sm) {
            let _ = self.free_vram(ptr);
            return Err(e);
        }
        if let Some((old, _)) = self.mock_mut()?.local_mem.replace((ptr, per_sm)) {
            self.free_vram(old)?;
        }
        Ok(())
    }

    /// The local-memory store: `(VRAM, bytes per SM)`.
    pub fn local_mem(&self) -> Option<(GpuPtr, u64)> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.local_mem(),
            DeviceBackend::Mock(m) => m.local_mem,
        }
    }

    /// Detaches and frees the local-memory store.
    pub fn release_local_mem(&mut self) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.release_local_mem();
        }
        if self.mock()?.local_mem.is_none() {
            return Ok(());
        }
        self.drain()?;
        self.update_compute_windows(0, 0)?;
        match self.mock_mut()?.local_mem.take() {
            Some((p, _)) => self.free_vram(p),
            None => Ok(()),
        }
    }

    // --- The kernel registry ---

    pub fn register_kernel(&mut self, kernel: NvKernel) -> PipelineId {
        match &mut self.backend {
            DeviceBackend::Gb202(rt) => rt.register_kernel(kernel),
            DeviceBackend::Mock(m) => {
                let mut key = m.next_pipeline;
                while key == u32::MAX || m.pipelines.contains_key(&key) {
                    key = key.wrapping_add(1);
                }
                m.next_pipeline = key.wrapping_add(1);
                m.pipelines.insert(key, PipelineEntry { kernel, graph_refs: 0 });
                PipelineId(key)
            }
        }
    }

    pub fn unregister_kernel(&mut self, id: PipelineId) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.unregister_kernel(id);
        }
        match self.mock()?.pipelines.get(&id.0) {
            None => return Err(NvError::InvalidArg("not a registered pipeline")),
            Some(e) if e.graph_refs > 0 => return Err(NvError::InvalidArg("pipeline still referenced by a live NvGraph")),
            Some(_) => {}
        }
        self.drain()?;
        let ptr = self.mock()?.pipelines[&id.0].kernel.program_va;
        self.free_vram(ptr)?;
        self.mock_mut()?.pipelines.remove(&id.0);
        Ok(())
    }

    pub fn get_kernel(&self, id: PipelineId) -> Option<&NvKernel> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.get_kernel(id),
            DeviceBackend::Mock(m) => m.pipelines.get(&id.0).map(|e| &e.kernel),
        }
    }

    pub fn pipeline_count(&self) -> usize {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.pipeline_count(),
            DeviceBackend::Mock(m) => m.pipelines.len(),
        }
    }

    /// How many live graphs reference `id` (`None`: not registered).
    pub fn pipeline_graph_refs(&self, id: PipelineId) -> Option<u32> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.pipeline_graph_refs(id),
            DeviceBackend::Mock(m) => m.pipelines.get(&id.0).map(|e| e.graph_refs),
        }
    }

    /// Frees every RM object (children first), tells GSP-RM the driver is leaving, halts the
    /// GSP and returns every DMA buffer. The first error is reported; the rest still runs.
    pub fn shutdown(mut self) -> Result<(), NvError> {
        if let DeviceBackend::Gb202(rt) = self.backend {
            return rt.shutdown();
        }
        let mut first: Option<NvError> = None;
        let mut keep = |r: Result<(), NvError>| {
            if let Err(e) = r {
                first.get_or_insert(e);
            }
        };
        // Consuming the device revokes every graph handle. RM still has to stop
        // each domain before its page tables and the shared VRAM heap go away.
        let domains = &mut self.mock_mut()?.domain_channels;
        for dom in domains.values_mut() { dom.graph_refs = 0; }
        let dom_keys: Vec<u32> = domains.keys().copied().collect();
        for key in dom_keys {
            keep(self.destroy_domain_channel(DomainChannelId(key)));
        }
        let hung = self.mock_mut().map(|m| std::mem::take(&mut m.domain_channels)).unwrap_or_default();
        let (faulted, last_fence) = self.mock().map(|m| (m.faulted.is_some(), m.last_fence)).unwrap_or((true, 0));
        if !faulted && last_fence > 0 {
            let t = self.cfg.rpc_timeout_ms;
            keep(self.wait_fence(last_fence, t));
        }
        if let Some((p, _)) = self.mock_mut().ok().and_then(|m| m.local_mem.take()) {
            keep(self.free_vram(p));
        }
        let pipes = self.mock_mut().map(|m| std::mem::take(&mut m.pipelines)).unwrap_or_default();
        for (_, e) in pipes {
            keep(self.free_vram(e.kernel.program_va));
        }
        keep(self.release_all_scanouts().map(|_| ()));
        let (tx, unload_fn) = (self.tx, self.abi.rpc_fn_unloading_guest);
        if let Ok(m) = self.mock_mut() {
            let objects = std::mem::take(&mut m.objects);
            for &(parent, h) in objects.iter().rev() {
                keep(m.rpc.rm_free(H_CLIENT, parent, h));
            }
            keep(m.rpc.send_rpc(unload_fn, &[]).map(|_| ()));
        }
        tx.bar0_write32(NV_PGSP_RISCV_CPUCTL, NV_PGSP_RISCV_CPUCTL_HALT);
        drop(hung);
        drop(self);
        match first {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ring {
    Push,
    Qmd,
    Cbuf0,
    /// The channel's 3D pushbuffer ring (`Chan3d`).
    Push3d,
}

const NO_3D: NvError = NvError::InvalidArg("the channel has no bound 3D object");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::tap::TapTransport;
    use crate::transport::SimNvTransport;

    #[test]
    fn virtual_vram_large_framebuffer_exact_pages_and_reuse() {
        let tx = SimNvTransport::default();
        // Simulate the reported capacity independently of the BAR aperture. This
        // exercise needs page-table DMA, never host storage for the framebuffer.
        tx.with_hw(|hw, _| hw.config.vram_size = 96 << 30);
        let cfg = NvConfig { vram_heap_bytes: NvConfig::bare_metal_llm().vram_heap_bytes, ..NvConfig::mock() };
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, cfg).unwrap();
        let capacity = dev.free_vram_bytes();
        assert_eq!(capacity, (96 << 30) - (512 << 20));
        let baseline = dev.gmmu_table_pages();
        assert_eq!(dev.alloc_vram_virtual(96 << 30).unwrap_err(), NvError::VramOutOfMemory);
        assert!(dev.alloc_vram_virtual(u64::MAX).is_err());
        assert_eq!((dev.vram_live_allocs(), dev.gmmu_table_pages(), dev.free_vram_bytes()), (0, baseline, capacity));
        let alloc = dev.alloc_vram_virtual(82 << 30).unwrap();
        let va = alloc.gpu_ptr().0;
        assert_eq!((alloc.bytes(), alloc.mapped_bytes(), alloc.frames.len()), (82 << 30, 82 << 30, 41984));
        assert_eq!(dev.free_vram_bytes(), capacity - (82 << 30));
        for (i, &phys) in alloc.frames.iter().enumerate() {
            let at = va + i as u64 * FRAME_BYTES;
            assert_eq!(dev.gpu_va_walk(at + FRAME_BYTES - 1), Some((GmmuAperture::VidMem, phys + FRAME_BYTES - 1, GpuPageSize::Page2M, true)));
        }
        assert_eq!(dev.gpu_va_walk(va + alloc.mapped_bytes()), None);
        let stale = alloc.clone();
        dev.free_vram_virtual(alloc).unwrap();
        assert_eq!(dev.gpu_va_walk(va), None);
        assert_eq!((dev.vram_live_allocs(), dev.gmmu_table_pages(), dev.free_vram_bytes()), (0, baseline, capacity));
        let again = dev.alloc_vram_virtual(1).unwrap();
        assert_eq!((again.gpu_ptr().0, again.mapped_bytes()), (va, FRAME_BYTES));
        assert!(dev.free_vram_virtual(stale).is_err());
        dev.free_vram_virtual(again).unwrap();
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn virtual_vram_spans_alternating_frames_and_shares_domain_lifetime() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let capacity = dev.free_vram_bytes();
        let mut held = Vec::new();
        while let Ok(ptr) = dev.alloc_vram(FRAME_BYTES, FRAME_BYTES) { held.push(ptr); }
        held.sort_by_key(|p| p.0);
        let mut free = Vec::new();
        for p in held.iter().step_by(2) {
            free.push(dev.bar1_offset(*p).unwrap());
            dev.free_vram(*p).unwrap();
        }
        let len = free.len() as u64 * FRAME_BYTES;
        let alloc = dev.alloc_vram_virtual(len - 1).unwrap();
        let va = alloc.gpu_ptr();
        assert_eq!(dev.free_vram_bytes(), 0);
        let mut observed = Vec::new();
        for i in 0..free.len() {
            let (aperture, physical, size, writable) = dev.gpu_va_walk(va.0 + i as u64 * FRAME_BYTES).unwrap();
            assert_eq!((aperture, size, writable), (GmmuAperture::VidMem, GpuPageSize::Page2M, true));
            observed.push(physical);
        }
        observed.sort_unstable();
        assert_eq!(observed, free);
        assert!(free.windows(2).all(|p| p[1] - p[0] == 2 * FRAME_BYTES));
        let domain = dev.create_domain_channel().unwrap();
        assert!(dev.map_domain_vram(domain, held[0], FRAME_BYTES, true).is_err());
        dev.map_domain_vram(domain, va, len, false).unwrap();
        assert_eq!(dev.domain(domain).unwrap().vas.walk(va.0), Some((GmmuAperture::VidMem, alloc.frames[0], GpuPageSize::Page2M, false)));
        assert!(dev.free_vram_virtual(alloc.clone()).is_err());
        dev.unmap_domain_vram(domain, va, len).unwrap();
        dev.free_vram_virtual(alloc).unwrap();
        for p in held.into_iter().skip(1).step_by(2) { dev.free_vram(p).unwrap(); }
        assert_eq!(dev.free_vram_bytes(), capacity);
        dev.destroy_domain_channel(domain).unwrap();
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn virtual_vram_rolls_back_partial_mapping() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let before = dev.free_vram_bytes();
        let m = dev.mock_mut().unwrap();
        let va = m.heap.va + m.heap.size;
        let occupied = va + FRAME_BYTES;
        m.vas.map_range(occupied, 0, FRAME_BYTES, GmmuAperture::VidMem, GpuPageSize::Page2M, false).unwrap();
        let tables = m.vas.table_count();
        assert!(dev.alloc_vram_virtual(2 * FRAME_BYTES).is_err());
        assert_eq!((dev.vram_live_allocs(), dev.gmmu_table_pages(), dev.free_vram_bytes()), (0, tables, before));
        assert_eq!(dev.gpu_va_walk(va), None);
        assert_eq!(dev.gpu_va_walk(occupied), Some((GmmuAperture::VidMem, 0, GpuPageSize::Page2M, false)));
        dev.mock_mut().unwrap().vas.unmap_range(occupied, FRAME_BYTES).unwrap();
        let again = dev.alloc_vram_virtual(2 * FRAME_BYTES).unwrap();
        assert_eq!(again.gpu_ptr().0, va);
        dev.free_vram_virtual(again).unwrap();
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn disp_class_set_prefers_newest_listed() {
        let all = disp::DISP_CLASS_SETS;
        let mut listed = vec![NVC770_DISPLAY];
        for set in all.iter().rev() {
            listed.push(set.root);
            assert_ne!(disp::pick_disp_class_set(&listed), Ok(*set), "a root without its window is unusable");
            listed.push(set.window);
            assert_eq!(disp::pick_disp_class_set(&listed), Ok(*set), "list order must not decide the generation");
        }
    }

    #[test]
    fn ctxdma_only_gpu_reports_fallback() {
        let tx = SimNvTransport::default();
        tx.with_hw(|hw, _| hw.classes.extend([NVC770_DISPLAY, 0xC67E]));
        let dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        assert_eq!(dev.info().disp, Err(ScanoutRefusal::ContextDmaClass(NVC770_DISPLAY)));
        dev.shutdown().unwrap();
    }

    #[test]
    fn no_display_class_reports_fallback() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let before = tx.with_hw(|hw, _| hw.rm_object_count());
        assert_eq!(dev.info().disp, Err(ScanoutRefusal::NoDisplayClass));
        let mode = FirmwareMode { w: 640, h: 480, format: surface::SurfaceFormat::Bgra8 };
        assert!(dev.ensure_scanout(mode).is_err());
        assert_eq!(dev.scanout_state(), ScanoutState::Unavailable(ScanoutRefusal::NoDisplayClass));
        assert_eq!(tx.with_hw(|hw, _| hw.rm_object_count()), before);
        dev.shutdown().unwrap();
    }

    #[test]
    fn gb202_identity_decodes_distinct_boot_words() {
        let tx = SimNvTransport::default();
        let pci = tx.pci_desc();
        assert_eq!((pci.vendor_id, pci.device_id), (0x10de, 0x2b85));
        let (boot0, boot42) = (0x1b20_00a1, 0x1b2a_1000);
        assert_eq!(tx.bar0_read32(NV_PMC_BOOT_0), u32::MAX);
        tx.pci_cfg_write32(PCI_COMMAND, u32::from(PCI_CMD_MEM_SPACE)).unwrap();
        assert_eq!(tx.bar0_read32(NV_PMC_BOOT_0), boot0);
        assert_eq!((boot42_arch(boot42), boot42_impl(boot42)), (0x1b, 2));
        assert_eq!(GpuArch::from_boot42(boot42), Ok(GpuArch::BlackwellGb20x));
    }

    #[test]
    fn probe_early_error_after_gsp_boot_halts_gsp_and_leaks_zero_dma() {
        // The first RPC after the boot (GET_GSP_STATIC_INFO) never reaches the GSP.
        let sim = SimNvTransport::default();
        let tx = TapTransport::new(&sim, true);
        let r = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock());
        assert_eq!(r.err(), Some(NvError::GspTimeout("an RPC reply")));
        assert!(sim.with_hw(|hw, _| hw.gsp_halted()), "the GSP still runs after an early error");
        assert_eq!(sim.live_dma_allocs(), 0, "an early error leaked DMA buffers");

        // RM setup fails (a VRAM heap under 2 MiB): its objects are freed, the GSP halts once.
        let sim = SimNvTransport::default();
        let tx = TapTransport::new(&sim, false);
        let r = NvDevice::probe_and_boot_with(&tx, None, NvConfig { vram_heap_bytes: 1 << 20, ..NvConfig::mock() });
        assert_eq!(r.err(), Some(NvError::VramOutOfMemory));
        let (halted, objects) = sim.with_hw(|hw, _| (hw.gsp_halted(), hw.rm_object_count()));
        assert_eq!((halted, objects), (true, 0), "after a failed RM setup: GSP halted, no RM object left");
        assert_eq!(sim.live_dma_allocs(), 0, "a failed RM setup leaked DMA buffers");
        let halts = tx.take_events().iter().filter(|e| matches!(e, transport::tap::TapEvent::Bar0Write(NV_PGSP_RISCV_CPUCTL, NV_PGSP_RISCV_CPUCTL_HALT))).count();
        assert_eq!(halts, 1, "the GSP was halted {halts} times");

        // The synthetic image never boots under the bare-metal config, and nothing is touched.
        let sim = SimNvTransport::default();
        let r = NvDevice::probe_and_boot_with(&sim, None, NvConfig { log_sink: None, ..NvConfig::bare_metal() });
        assert!(matches!(r.err(), Some(NvError::FirmwareAbiMismatch { .. })), "bare metal booted the synthetic firmware");
        assert_eq!(sim.live_dma_allocs(), 0);
        assert!(!NvConfig::bare_metal().allow_mock_firmware && NvConfig::mock().allow_mock_firmware);
    }

    #[test]
    fn no_host_vectors_uses_semaphore_without_an_irq_wait() {
        let sim = SimNvTransport::default();
        let mut tx = TapTransport::new(&sim, false);
        tx.no_vectors = true;
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        assert_eq!(dev.fence_irq_handle(), None);
        let p = dev.alloc_vram(4096, 4096).unwrap();
        let f = dev.memset32(p, 7, 1024).unwrap();
        dev.wait_fence(f, 1000).unwrap();
        assert!(dev.completed_fence() >= f);
        dev.free_vram(p).unwrap();
        dev.shutdown().unwrap();
        assert!(!tx.take_events().iter().any(|e| matches!(e, transport::tap::TapEvent::EnableIrq(_))));
        assert_eq!(sim.live_dma_allocs(), 0);
    }

    #[test]
    fn warm_reboot_irq_seq_snapshots_nonzero_and_max_counts() {
        let tx = SimNvTransport::default();
        for seq in [0, 17, u32::MAX] {
            tx.set_irq_seq(u32::from(IRQ_ENTRY_FENCE), seq);
            assert_eq!(tx.irq_seq(u32::from(IRQ_ENTRY_FENCE)), Ok(seq), "the simulator's own count");
            // The trait's default, through a zero-length wait, gives the same without blocking.
            let tap = TapTransport::new(&tx, false);
            let before = tx.monotonic_ns();
            let default_seq = match tx.wait_irq(u32::from(IRQ_ENTRY_FENCE), 0, 0) {
                Ok(s) => s,
                Err(NvError::GspTimeout(_)) => 0,
                Err(e) => panic!("{e}"),
            };
            assert_eq!(default_seq, seq, "a zero-length wait reports count {seq}");
            assert!(tx.monotonic_ns() - before <= 1_000_000, "the snapshot waited");
            assert_eq!(tap.irq_seq(u32::from(IRQ_ENTRY_FENCE)), Ok(seq));
        }
        // Two boots on the same device, the first starting at a count of u32::MAX (its first
        // fence interrupt wraps it to 0), the second from what the first left: each snapshot is
        // the count it found or a later one, and fence waits work across the wrap.
        let fence_count = || tx.irq_seq(u32::from(IRQ_ENTRY_FENCE)).unwrap();
        for boot in 0..2 {
            let before = fence_count();
            let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).expect("a warm reboot boots");
            let snap = dev.mock().unwrap().fence_irq_seq;
            assert!(snap == before || snap == fence_count(), "boot {boot}: snapshot {snap} from a count of {before}");
            let p = dev.alloc_vram(4096, 4096).unwrap();
            let f = dev.memset32(p, 7, 1024).unwrap();
            dev.wait_fence(f, 1000).expect("a fence after a warm reboot completes");
            dev.free_vram(p).unwrap();
            dev.shutdown().expect("a clean shutdown");
            assert_eq!(tx.live_dma_allocs(), 0);
        }
        assert!(fence_count() < 16, "the fence count wrapped past u32::MAX: {}", fence_count());
    }

    /// The tap, plus one injected failure: the DMA allocation of exactly `fail_bytes` fails.
    struct FailingTx<'a> {
        tap: &'a TapTransport<'a>,
        fail_bytes: usize,
    }

    impl NvTransport for FailingTx<'_> {
        fn pci_desc(&self) -> PciDeviceDesc {
            self.tap.pci_desc()
        }
        fn pci_cfg_read32(&self, offset: u16) -> Result<u32, NvError> {
            self.tap.pci_cfg_read32(offset)
        }
        fn pci_cfg_write32(&self, offset: u16, val: u32) -> Result<(), NvError> {
            self.tap.pci_cfg_write32(offset, val)
        }
        fn bar0_read32(&self, offset: u32) -> u32 {
            self.tap.bar0_read32(offset)
        }
        fn bar0_write32(&self, offset: u32, val: u32) {
            self.tap.bar0_write32(offset, val)
        }
        fn bar1_read(&self, offset: u64, dst: &mut [u8]) -> Result<(), NvError> {
            self.tap.bar1_read(offset, dst)
        }
        fn bar1_write(&self, offset: u64, src: &[u8]) -> Result<(), NvError> {
            self.tap.bar1_write(offset, src)
        }
        fn dma_alloc(&self, bytes: usize, flags: u32) -> Result<DmaAlloc, NvError> {
            if bytes == self.fail_bytes {
                return Err(NvError::DmaOutOfMemory);
            }
            self.tap.dma_alloc(bytes, flags)
        }
        fn dma_free(&self, alloc: DmaAlloc) {
            self.tap.dma_free(alloc)
        }
        fn enable_irq(&self, entry: u16) -> Result<u32, NvError> {
            self.tap.enable_irq(entry)
        }
        fn wait_irq(&self, handle: u32, last_seq: u32, timeout_ms: u32) -> Result<u32, NvError> {
            self.tap.wait_irq(handle, last_seq, timeout_ms)
        }
        fn monotonic_ns(&self) -> u64 {
            self.tap.monotonic_ns()
        }
        fn delay_us(&self, us: u64) {
            self.tap.delay_us(us)
        }
        fn irq_seq(&self, handle: u32) -> Result<u32, NvError> {
            self.tap.irq_seq(handle)
        }
    }

    #[test]
    fn rm_setup_mid_failure_halts_gsp_before_freeing_vas_and_channel_dma() {
        use transport::tap::TapEvent;
        let halt = |e: &TapEvent| matches!(e, TapEvent::Bar0Write(NV_PGSP_RISCV_CPUCTL, NV_PGSP_RISCV_CPUCTL_HALT));
        // Every DMA free after the one halt; nothing left anywhere.
        let check = |what: &str, sim: &SimNvTransport, ev: &[TapEvent], allocs_after_start: usize| {
            let halts: Vec<usize> = ev.iter().enumerate().filter(|(_, e)| halt(e)).map(|(i, _)| i).collect();
            assert_eq!(halts.len(), 1, "{what}: the GSP was halted {} times", halts.len());
            let first_free = ev.iter().position(|e| matches!(e, TapEvent::DmaFree(_))).expect("buffers went back");
            assert!(first_free > halts[0], "{what}: a DMA buffer was freed (event {first_free}) before the GSP halted (event {})", halts[0]);
            let (a, f) = (ev.iter().filter(|e| matches!(e, TapEvent::DmaAlloc(_))).count(), ev.iter().filter(|e| matches!(e, TapEvent::DmaFree(_))).count());
            assert_eq!(a, f, "{what}: {a} allocations, {f} frees");
            assert!(allocs_after_start >= 1, "{what}: RM setup allocated nothing");
            assert_eq!(sim.live_dma_allocs(), 0, "{what}: DMA leaked");
            assert_eq!(sim.with_hw(|hw, _| (hw.gsp_halted(), hw.rm_object_count())), (true, 0), "{what}: GSP halted, no RM object left");
        };
        let start = |ev: &[TapEvent]| ev.iter().position(|e| matches!(e, TapEvent::Bar0Write(NV_PGSP_RISCV_CPUCTL, v) if v & NV_PGSP_RISCV_CPUCTL_STARTCPU != 0)).unwrap();
        let allocs_since = |ev: &[TapEvent], from: usize| ev[from..].iter().filter(|e| matches!(e, TapEvent::DmaAlloc(_))).count();

        // (a) The VRAM heap is refused after DMA_SET_PAGE_DIRECTORY: the VAS (its PDB) exists.
        let sim = SimNvTransport::default();
        let tap = TapTransport::new(&sim, false);
        let r = NvDevice::probe_and_boot_with(&tap, None, NvConfig { vram_heap_bytes: 1 << 20, ..NvConfig::mock() });
        assert_eq!(r.err(), Some(NvError::VramOutOfMemory));
        let ev = tap.take_events();
        let s = start(&ev);
        check("VRAM cap", &sim, &ev, allocs_since(&ev, s));

        // (b) The staging buffer, RM setup's last allocation, fails: the VAS, the GPFIFO, the
        // pushbuffer, the semaphore page, USERD and the QMD and bank rings all exist.
        let sim = SimNvTransport::default();
        let tap = TapTransport::new(&sim, false);
        let cfg = NvConfig { staging_bytes: 160 << 10, ..NvConfig::mock() };
        let tx = FailingTx { tap: &tap, fail_bytes: cfg.staging_bytes };
        let r = NvDevice::probe_and_boot_with(&tx, None, cfg);
        assert_eq!(r.err(), Some(NvError::DmaOutOfMemory));
        let ev = tap.take_events();
        let s = start(&ev);
        // PDB + page tables + GPFIFO, pushbuffer, semaphore, USERD, QMD ring, bank ring.
        assert!(allocs_since(&ev, s) >= 7, "RM setup got as far as the bank ring: {} allocations", allocs_since(&ev, s));
        check("staging", &sim, &ev, allocs_since(&ev, s));
    }

    /// The methods of the last pushbuffer segment the driver submitted.
    fn last_segment_methods<T: NvTransport>(dev: &NvDevice<'_, T>) -> Vec<(u32, u32, u32)> {
        let m = dev.mock().unwrap();
        let entry = m.chan.gpfifo.buf.read_u64(8 * ((m.chan.gp_put + m.chan.entries - 1) % m.chan.entries) as usize).unwrap();
        let (va, dwords) = pushbuf::decode_gpfifo_entry(entry);
        let mut b = vec![0u8; 4 * dwords as usize];
        m.chan.pb.buf.read((va - m.chan.pb.va) as usize, &mut b).unwrap();
        let words: Vec<u32> = b.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        pushbuf::decode_methods(&words).unwrap()
    }

    #[test]
    fn local_mem_backing_allocates_updates_windows_and_frees_on_shutdown() {
        use mock_hw::MockConfig;
        use pushbuf::*;
        let tx = SimNvTransport::new(MockConfig { vram_size: 64 << 20, ..MockConfig::default() });
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig { vram_heap_bytes: 32 << 20, ..NvConfig::mock() }).unwrap();
        assert_eq!(dev.info().sm_count, 170);
        assert_eq!(dev.local_mem(), None);
        dev.ensure_local_mem(0).unwrap();
        assert_eq!(dev.vram_live_allocs(), 0, "no need, no backing");

        dev.ensure_local_mem(64).unwrap();
        let per_sm = (64u64 * 1536).next_multiple_of(4096);
        assert_eq!(per_sm, 98_304);
        let (ptr, got) = dev.local_mem().expect("a backing store");
        assert_eq!((got, dev.vram_live_allocs()), (per_sm, 1), "one VRAM block of {} bytes", per_sm * 170);
        let m = last_segment_methods(&dev);
        let find = |method: u32| m.iter().find(|w| w.0 == SUBCH_COMPUTE && w.1 == method).map(|w| w.2);
        let local_va = u64::from(find(NVCEC0_SET_SHADER_LOCAL_MEMORY_A).unwrap()) << 32 | u64::from(find(NVCEC0_SET_SHADER_LOCAL_MEMORY_B).unwrap());
        assert_eq!(local_va, ptr.0, "the compute class points at the block");
        assert_ne!(local_va, 0);
        assert_eq!(find(NVCEC0_SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_B), Some(per_sm as u32), "bytes per SM");
        assert_eq!(find(NVCEC0_SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_C), Some(170), "SM count");

        // A smaller (or equal) need reuses the block; nothing is submitted.
        let doorbells = tx.with_hw(|hw, _| hw.stats.doorbells);
        dev.ensure_local_mem(16).unwrap();
        dev.ensure_local_mem(64).unwrap();
        assert_eq!((dev.local_mem(), dev.vram_live_allocs()), (Some((ptr, per_sm)), 1));
        assert_eq!(tx.with_hw(|hw, _| hw.stats.doorbells), doorbells);

        // A larger need than the heap is refused and the current block stays.
        assert_eq!(dev.ensure_local_mem(1024).err(), Some(NvError::VramOutOfMemory));
        assert_eq!((dev.local_mem(), dev.vram_live_allocs()), (Some((ptr, per_sm)), 1));

        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0, "every DMA buffer went back");
        assert_eq!(tx.with_hw(|hw, _| hw.rm_object_count()), 0, "and every RM object");
    }

    #[test]
    fn free_pinned_retains_dma_if_drain_times_out() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let p = dev.alloc_pinned(8192, 0).unwrap();
        dev.pinned_write(p.id, 0, &[0x5A; 16]).unwrap();
        let (dma_before, pinned_before) = (tx.live_dma_allocs(), dev.pinned_live_count());
        assert_eq!(pinned_before, 1);
        // A hung GPU: the newest fence never completes (nothing faulted, nothing released).
        let real_last = dev.mock().unwrap().last_fence;
        let done = dev.completed_fence();
        dev.mock_mut().unwrap().last_fence = done + 1_000;
        assert_eq!(dev.free_pinned(p.id).err(), Some(NvError::GspTimeout("a fence")));
        assert_eq!(dev.fault_va(), None, "a timeout is not a fault");
        assert_eq!((dev.pinned_live_count(), tx.live_dma_allocs()), (1, dma_before), "the pages the GPU may still touch stay live");
        assert_eq!(dev.pinned_gpu_va(p.id), Some(p.gpu_va), "and stay mapped");
        let mut back = [0u8; 16];
        dev.pinned_read(p.id, 0, &mut back).unwrap();
        assert_eq!(back, [0x5A; 16]);
        // The GPU comes back: the same call now frees everything.
        dev.mock_mut().unwrap().last_fence = real_last;
        dev.free_pinned(p.id).unwrap();
        assert_eq!(dev.pinned_live_count(), 0);
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn destroy_timed_out_channel_forces_rm_teardown_and_unmaps_vas() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let device = |tx: &SimNvTransport| tx.with_hw(|hw, _| (hw.channel_count(), hw.vaspace_count(), hw.rm_object_count()));
        let (device0, dma0) = (device(&tx), tx.live_dma_allocs());
        let timeout_ns = u64::from(dev.cfg.rpc_timeout_ms) * 1_000_000;
        let buf = dev.alloc_vram(4096, 4096).unwrap();
        // A channel that maps `buf` writable and whose newest fence never completes: hung, not
        // faulted.
        let hung = |dev: &mut NvDevice<SimNvTransport>| {
            let id = dev.create_domain_channel().unwrap();
            dev.map_domain_vram(id, buf, 4096, true).unwrap();
            let dom = dev.mock_mut().unwrap().domain_channels.get_mut(&id.0).unwrap();
            dom.last_fence = dom.next_fence + 1_000;
            id
        };

        // (a) RM frees it: one bounded wait, then everything goes although its work never ended.
        let dom_a = hung(&mut dev);
        let chid_a = dev.domain_chid(dom_a);
        let (before, invalidates) = (tx.monotonic_ns(), tx.with_hw(|hw, _| hw.stats.tlb_invalidates));
        dev.destroy_domain_channel(dom_a).expect("RM frees a hung channel");
        let waited = tx.monotonic_ns() - before;
        assert!((timeout_ns..2 * timeout_ns).contains(&waited), "the hung channel was waited for {waited} ns, not one timeout of {timeout_ns} ns");
        assert_eq!((dev.fault_va(), dev.domain_channel_count()), (None, 0), "a timeout is no fault, and the channel is gone");
        assert_eq!((device(&tx), tx.live_dma_allocs()), (device0, dma0), "its RM objects, address space, rings and page tables all went back");
        assert!(tx.with_hw(|hw, _| hw.stats.tlb_invalidates) > invalidates, "its mappings were unmapped and its TLB invalidated");
        assert_eq!(dev.domain_va_walk(dom_a, buf.0), None);
        // Its hardware channel is free for the next one, which runs.
        let dom_b = dev.create_domain_channel().unwrap();
        assert!(dom_b != dom_a && dev.domain_chid(dom_b) == chid_a, "a new channel on the freed hardware id");
        dev.destroy_domain_channel(dom_b).unwrap();

        // (b) RM refuses (an object under the channel the driver does not know of, and RM frees
        // no parent before its child): the channel stays, orphaned, and nothing of it is reused.
        let stray = |dev: &mut NvDevice<SimNvTransport>, id: DomainChannelId| {
            let h = dev.domain_rm_handle();
            let parent = dev.mock().unwrap().domain_channels[&id.0].h_channel;
            let class = dev.info.copy_class;
            dev.mock_mut().unwrap().rpc.rm_alloc(H_CLIENT, parent, h, class, &[]).unwrap();
            (parent, h)
        };
        let dom_c = hung(&mut dev);
        let chid_c = dev.domain_chid(dom_c);
        let (c_channel, c_stray) = stray(&mut dev, dom_c);
        let (objects_c, dma_c) = (tx.with_hw(|hw, _| hw.rm_object_count()), tx.live_dma_allocs());
        let refused = dev.destroy_domain_channel(dom_c);
        assert!(matches!(refused, Err(NvError::GspRpc { .. })), "RM's refusal is the answer: {refused:?}");
        assert_eq!((dev.domain_channel_count(), dev.domain_chid(dom_c)), (1, chid_c), "the channel RM still holds stays, on its hardware id");
        assert!(dev.domain_va_walk(dom_c, buf.0).is_some_and(|(_, _, _, writable)| writable), "what it may still write stays mapped (and out of anyone else's hands)");
        assert_eq!(tx.live_dma_allocs(), dma_c, "no ring or page table of a channel that may still run is freed");
        // Its two children went; the channel and its address space are still RM's.
        assert_eq!((tx.with_hw(|hw, _| (hw.channel_count(), hw.vaspace_count(), hw.rm_object_count()))), (2, 2, objects_c - 2));
        assert_eq!(dev.map_domain_vram(dom_c, buf, 4096, true), Err(NvError::InvalidArg("a domain channel RM refused to free")), "an orphan takes no new mapping");
        let dom_d = dev.create_domain_channel().unwrap();
        let (c, d) = (&dev.mock().unwrap().domain_channels[&dom_c.0], &dev.mock().unwrap().domain_channels[&dom_d.0]);
        assert!(dom_d != dom_c && Some(d.chid) != chid_c, "the orphan's ids are not given out again");
        assert!([d.h_vaspace, d.h_channel, d.h_compute, d.h_copy].iter().all(|h| ![c.h_vaspace, c.h_channel, c_stray].contains(h)), "nor its RM handles");
        dev.destroy_domain_channel(dom_d).unwrap();
        // The stray object gone, the next call frees the orphan, with no second wait.
        dev.mock_mut().unwrap().rpc.rm_free(H_CLIENT, c_channel, c_stray).unwrap();
        let before = tx.monotonic_ns();
        dev.destroy_domain_channel(dom_c).expect("the orphan is freed once RM lets it go");
        assert!(tx.monotonic_ns() - before < timeout_ns, "an orphan was waited for again");
        assert_eq!((device(&tx), tx.live_dma_allocs(), dev.domain_channel_count()), (device0, dma0, 0));

        // (c) RM refuses to the end: shutdown reports it, halts the GSP, then frees the memory.
        let dom_e = hung(&mut dev);
        stray(&mut dev, dom_e);
        assert!(matches!(dev.destroy_domain_channel(dom_e), Err(NvError::GspRpc { .. })));
        assert!(matches!(dev.shutdown(), Err(NvError::GspRpc { .. })), "a shutdown with an orphan left says so");
        assert!(tx.with_hw(|hw, _| hw.gsp_halted()), "the GSP halted");
        assert_eq!(tx.live_dma_allocs(), 0, "after the halt every DMA buffer went back, the orphan's too");
    }

    #[test]
    fn destroy_drains_stale_rc_event_before_id_reuse() {
        use crate::launch::hostile_poke_kernel_binary;
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let poke = dev.upload_kernel_binary(&hostile_poke_kernel_binary(0xDEAD_BEEF).unwrap()).unwrap();
        let code = poke.program_va;
        let dom_a = dev.create_domain_channel().unwrap();
        let dom_b = dev.create_domain_channel().unwrap();
        let chid_a = dev.domain_chid(dom_a);
        // Both store into their own read-only code and stop. Nobody reads GSP-RM's events yet.
        let faults = tx.with_hw(|hw, _| hw.stats.mmu_faults);
        dev.map_domain_vram(dom_a, code, 4096, false).unwrap();
        dev.map_domain_vram(dom_b, code, 4096, false).unwrap();
        let fence_a = dev.launch_kernel_on(dom_a, &poke, [1, 1, 1], &code.0.to_le_bytes()).unwrap();
        dev.launch_kernel_on(dom_b, &poke, [1, 1, 1], &code.0.to_le_bytes()).unwrap();
        assert_eq!(tx.with_hw(|hw, _| hw.stats.mmu_faults), faults + 2, "both channels stopped in the device");
        assert_eq!((dev.domain_fault_va(dom_a), dev.domain_fault_va(dom_b)), (None, None), "both events are still GSP-RM's");
        // dom_a's semaphore page is writable to its kernels: one that forges its fence makes the
        // teardown's wait end at once, before anything read the event of its fault.
        dev.mock().unwrap().domain_channels[&dom_a.0].chan.sem.buf.write_u64(0, fence_a).unwrap();
        dev.destroy_domain_channel(dom_a).unwrap();
        assert_eq!(dev.domain_fault_va(dom_b), Some(code.0), "the teardown took the events: dom_b's own reached dom_b");
        // The next channel gets dom_a's hardware id and nothing of its past.
        let dom_c = dev.create_domain_channel().unwrap();
        assert!(dom_c != dom_a && dev.domain_chid(dom_c) == chid_a, "a new channel on dom_a's hardware id");
        dev.poll_events().unwrap();
        assert_eq!(dev.domain_fault_va(dom_c), None, "dom_a's fault was charged to the channel that got its id");
        let buf = dev.alloc_vram(4096, 4096).unwrap();
        dev.map_domain_vram(dom_c, code, 4096, false).unwrap();
        dev.map_domain_vram(dom_c, buf, 4096, true).unwrap();
        let fence_c = dev.launch_kernel_on(dom_c, &poke, [1, 1, 1], &buf.0.to_le_bytes()).unwrap();
        dev.wait_domain_fence(dom_c, fence_c, 5000).expect("the new channel runs");
        let mut word = [0u8; 4];
        dev.dma_d2h(&mut word, buf).unwrap();
        assert_eq!(u32::from_le_bytes(word), 0xDEAD_BEEF, "and its kernel stored into its own buffer");

        for d in [dom_b, dom_c] {
            dev.destroy_domain_channel(d).unwrap();
        }
        dev.free_vram(buf).unwrap();
        dev.free_kernel(poke).unwrap();
        assert_eq!((dev.domain_channel_count(), dev.vram_live_allocs()), (0, 0));
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0, "every DMA buffer went back");
        assert_eq!(tx.with_hw(|hw, _| hw.rm_object_count()), 0, "and every RM object");
    }

    #[test]
    fn multi_vas_channel_isolation_wx_and_per_channel_rc_fault_containment() {
        use crate::launch::hostile_poke_kernel_binary;
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        assert_eq!(dev.info().chid, 0, "the driver's own channel is channel 0");
        let pdb_0 = dev.pdb_dma();
        let dom_a = dev.create_domain_channel().unwrap();
        let dom_b = dev.create_domain_channel().unwrap();
        assert_eq!((dev.domain_chid(dom_a), dev.domain_chid(dom_b)), (Some(1), Some(2)), "the lowest free hardware channels");
        let (pdb_a, pdb_b) = (dev.domain_pdb_dma(dom_a).unwrap(), dev.domain_pdb_dma(dom_b).unwrap());
        assert!(pdb_a != pdb_0 && pdb_b != pdb_a && pdb_b != pdb_0, "an address space per channel");
        assert_eq!(tx.with_hw(|hw, _| (hw.channel_count(), hw.vaspace_count())), (3, 3));

        // `buf_a` lives in `dom_a` only; the hostile code in `dom_b`, read-only.
        let pattern: Vec<u8> = (0..4096u32).map(|i| (i * 7 + 3) as u8).collect();
        let buf_a = dev.alloc_vram(4096, 4096).unwrap();
        dev.dma_h2d(buf_a, &pattern).unwrap();
        dev.map_domain_vram(dom_a, buf_a, 4096, true).unwrap();
        assert!(dev.domain_va_walk(dom_a, buf_a.0).is_some_and(|(ap, _, _, w)| ap == GmmuAperture::VidMem && w));
        assert_eq!(dev.domain_va_walk(dom_b, buf_a.0), None, "dom_b's address space does not reach buf_a");
        let poke = hostile_poke_kernel_binary(0xDEAD_BEEF).unwrap();
        let poke_b = dev.upload_kernel_binary(&poke).unwrap();
        dev.map_domain_vram(dom_b, poke_b.program_va, 4096, false).unwrap();
        assert!(dev.domain_va_walk(dom_b, poke_b.program_va.0).is_some_and(|(_, _, _, w)| !w), "code is mapped read-only");

        // (a) dom_b pokes buf_a: its channel alone faults, nothing is written.
        let f = dev.launch_kernel_on(dom_b, &poke_b, [1, 1, 1], &buf_a.0.to_le_bytes()).unwrap();
        assert!(matches!(dev.wait_domain_fence(dom_b, f, 5000), Err(NvError::Mmu(_))), "the poke ends in dom_b's MMU fault");
        assert_eq!(dev.domain_fault_va(dom_b), Some(buf_a.0));
        assert_eq!((dev.fault_va(), dev.domain_fault_va(dom_a)), (None, None), "channel 0 and dom_a did not fault");
        assert!(matches!(dev.launch_kernel_on(dom_b, &poke_b, [1, 1, 1], &buf_a.0.to_le_bytes()), Err(NvError::Mmu(_))), "a faulted channel takes no more work");
        let read = |dev: &mut NvDevice<SimNvTransport>, ptr: GpuPtr, n: usize| -> Vec<u8> {
            let mut v = vec![0u8; n];
            dev.dma_d2h(&mut v, ptr).unwrap();
            v
        };
        assert_eq!(read(&mut dev, buf_a, 4096), pattern, "buf_a untouched");
        // dom_a and channel 0 keep running: each stores into buf_a.
        let good = hostile_poke_kernel_binary(0x1234_5678).unwrap();
        let poke_a = dev.upload_kernel_binary(&good).unwrap();
        dev.map_domain_vram(dom_a, poke_a.program_va, 4096, false).unwrap();
        let f = dev.launch_kernel_on(dom_a, &poke_a, [1, 1, 1], &buf_a.0.to_le_bytes()).unwrap();
        dev.wait_domain_fence(dom_a, f, 5000).unwrap();
        let f = dev.launch_kernel(&poke_a, [1, 1, 1], &(buf_a.0 + 8).to_le_bytes()).unwrap();
        dev.wait_fence(f, 5000).unwrap();
        let mut want = pattern.clone();
        want[0..4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        want[8..12].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        assert_eq!(read(&mut dev, buf_a, 4096), want, "dom_a and channel 0 still execute");
        assert_eq!((dev.fault_va(), dev.domain_fault_va(dom_a)), (None, None));

        // (b) A fresh domain stores into its own (read-only) code: GPU W^X.
        let dom_c = dev.create_domain_channel().unwrap();
        assert_eq!(dev.domain_chid(dom_c), Some(3), "the faulted channel keeps its id until destroyed");
        let poke_c = dev.upload_kernel_binary(&poke).unwrap();
        dev.map_domain_vram(dom_c, poke_c.program_va, 4096, false).unwrap();
        let f = dev.launch_kernel_on(dom_c, &poke_c, [1, 1, 1], &poke_c.program_va.0.to_le_bytes()).unwrap();
        assert!(matches!(dev.wait_domain_fence(dom_c, f, 5000), Err(NvError::Mmu(_))));
        assert_eq!(dev.domain_fault_va(dom_c), Some(poke_c.program_va.0), "the store into code faults at the code");
        assert_eq!(read(&mut dev, poke_c.program_va, poke_c.code_len), poke.code_bytes, "the SASS is untouched");
        assert_eq!((dev.fault_va(), dev.domain_fault_va(dom_a)), (None, None));

        // (c) Teardown: every channel, address space, mapping and buffer goes back.
        for d in [dom_a, dom_b, dom_c] {
            dev.destroy_domain_channel(d).unwrap();
        }
        assert_eq!(dev.domain_channel_count(), 0);
        assert_eq!(tx.with_hw(|hw, _| (hw.channel_count(), hw.vaspace_count())), (1, 1), "only channel 0 and its address space remain");
        dev.free_vram(buf_a).unwrap();
        for k in [poke_a, poke_b, poke_c] {
            dev.free_kernel(k).unwrap();
        }
        assert_eq!(dev.vram_live_allocs(), 0);
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0, "every DMA buffer went back");
        assert_eq!(tx.with_hw(|hw, _| hw.rm_object_count()), 0, "and every RM object");
    }

    // --- The 3D engine (Slice 6A) ---

    /// A device on a Mock-Blackwell that lists only `threed` of the 3D classes.
    fn boot_listing<'a>(tx: &'a SimNvTransport, threed: &[u32], cfg: NvConfig) -> NvDevice<'a, SimNvTransport> {
        tx.with_hw(|hw, _| hw.classes.retain(|c| !THREED_CLASSES.contains(c) || threed.contains(c)));
        NvDevice::probe_and_boot_with(tx, None, cfg).unwrap()
    }

    fn read_vram(dev: &mut NvDevice<SimNvTransport>, ptr: GpuPtr, n: u64) -> Vec<u8> {
        let mut v = vec![0u8; n as usize];
        dev.dma_d2h(&mut v, ptr).unwrap();
        v
    }

    /// (RM objects, 3D objects, doorbells) of the device.
    fn hw_counts(tx: &SimNvTransport) -> (usize, usize, u32) {
        tx.with_hw(|hw, _| (hw.rm_object_count(), hw.threed_object_count(), hw.stats.doorbells))
    }

    #[test]
    fn threed_object_alloc_bind_and_child_first_free() {
        use eng3d::*;
        let tx = SimNvTransport::default();
        let mut dev = boot_listing(&tx, &THREED_CLASSES, NvConfig::mock());
        assert_eq!(dev.info().threed_class, Some(BLACKWELL_B), "the best 3D class the GPU lists");
        let (objects, _, doorbells) = hw_counts(&tx);
        // Before: nothing on subchannel 0, no 3D object, no ring, and 3D work is refused.
        assert_eq!(tx.with_hw(|hw, _| hw.subchannel_class(0, 0)), Some(0));
        assert!(!dev.has_3d());
        assert_eq!(dev.submit_3d(&pushbuf::PushBuf::new()).err(), Some(NO_3D));
        let dma = tx.live_dma_allocs();

        dev.ensure_3d().unwrap();
        assert!(dev.has_3d());
        assert_eq!(hw_counts(&tx), (objects + 1, 1, doorbells + 1), "one RM object under the channel, bound with one doorbell");
        assert!(tx.live_dma_allocs() > dma, "the 3D ring exists only now");
        assert_eq!(tx.with_hw(|hw, _| hw.subchannel_class(0, 0)), Some(BLACKWELL_B), "SET_OBJECT on subchannel 0");
        let regs = tx.with_hw(|hw, _| [hw.threed_reg(0, NVCE97_SET_CLEAR_SURFACE_CONTROL), hw.threed_reg(0, NVCE97_SET_CT_SELECT), hw.threed_reg(0, nvce97_set_color_target_a(0))]);
        assert_eq!(regs, [Some(NVCE97_CLEAR_SURFACE_CONTROL_USE_CLEAR_RECT), Some(ct_select(0)), None], "the start state reached the object, and nothing else did");
        // A second call does nothing.
        dev.ensure_3d().unwrap();
        assert_eq!(hw_counts(&tx), (objects + 1, 1, doorbells + 1));
        // The fence's host methods share subchannel 0 with the 3D class; compute and copy keep
        // their own and still run.
        let buf = dev.alloc_vram(4096, 4096).unwrap();
        let f = dev.memset32(buf, 0x1234_5678, 1024).unwrap();
        dev.wait_fence(f, 5000).unwrap();
        assert!(read_vram(&mut dev, buf, 4096).chunks(4).all(|w| w == 0x1234_5678u32.to_le_bytes()));
        assert_eq!(tx.with_hw(|hw, _| (hw.subchannel_class(0, 1), hw.subchannel_class(0, 4))), (Some(dev.info().compute_class), Some(dev.info().copy_class)));
        // The priority control is a stub that sends nothing: it only knows its channels.
        let rpcs = tx.with_hw(|hw, _| hw.stats.rpcs);
        dev.set_channel_priority(None, ChannelPriority::High).unwrap();
        assert!(dev.set_channel_priority(Some(DomainChannelId(77)), ChannelPriority::High).is_err());
        assert_eq!(tx.with_hw(|hw, _| hw.stats.rpcs), rpcs);

        // A domain's 3D object is its channel's child: the device refuses to free a channel
        // that still has one, so a clean destroy and shutdown mean the child went first.
        let dom = dev.create_domain_channel().unwrap();
        dev.ensure_domain_3d(dom).unwrap();
        assert_eq!((hw_counts(&tx).0, hw_counts(&tx).1), (objects + 1 + 4 + 1, 2));
        dev.destroy_domain_channel(dom).unwrap();
        assert_eq!((hw_counts(&tx).0, hw_counts(&tx).1), (objects + 1, 1));
        dev.free_vram(buf).unwrap();
        dev.shutdown().unwrap();
        assert_eq!((tx.live_dma_allocs(), hw_counts(&tx).0, hw_counts(&tx).1), (0, 0, 0), "DMA, RM objects and 3D objects all went back");

        // A GPU that lists only the older Blackwell class gets that one.
        let tx = SimNvTransport::default();
        let mut dev = boot_listing(&tx, &[BLACKWELL_A], NvConfig::mock());
        assert_eq!(dev.info().threed_class, Some(BLACKWELL_A));
        dev.ensure_3d().unwrap();
        assert_eq!(tx.with_hw(|hw, _| hw.subchannel_class(0, 0)), Some(BLACKWELL_A));
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);

        // A GPU that lists none still boots and computes; a 3D object is refused.
        let tx = SimNvTransport::default();
        let mut dev = boot_listing(&tx, &[], NvConfig::mock());
        assert_eq!(dev.info().threed_class, None);
        let before = (hw_counts(&tx), tx.live_dma_allocs());
        assert!(matches!(dev.ensure_3d(), Err(NvError::InvalidArg(_))));
        let dom = dev.create_domain_channel().unwrap();
        assert!(matches!(dev.ensure_domain_3d(dom), Err(NvError::InvalidArg(_))));
        dev.destroy_domain_channel(dom).unwrap();
        assert_eq!((hw_counts(&tx).0, hw_counts(&tx).1, tx.live_dma_allocs()), (before.0 .0, 0, before.1), "a refused 3D object costs nothing");
        let buf = dev.alloc_vram(4096, 4096).unwrap();
        let f = dev.memset32(buf, 0xC0FF_EE00, 1024).unwrap();
        dev.wait_fence(f, 5000).unwrap();
        assert!(read_vram(&mut dev, buf, 4096).chunks(4).all(|w| w == 0xC0FF_EE00u32.to_le_bytes()), "the compute and copy path is untouched");
        dev.free_vram(buf).unwrap();
        dev.shutdown().unwrap();
        assert_eq!((tx.live_dma_allocs(), hw_counts(&tx).0), (0, 0));

        // RM refuses the allocation: no object, no bound ring; a later call succeeds.
        let tx = SimNvTransport::default();
        let mut dev = boot_listing(&tx, &THREED_CLASSES, NvConfig::mock());
        let dom = dev.create_domain_channel().unwrap();
        let before = hw_counts(&tx);
        tx.with_hw(|hw, _| hw.classes.retain(|c| !THREED_CLASSES.contains(c)));
        assert!(matches!(dev.ensure_3d(), Err(NvError::GspRpc { .. })));
        assert!(matches!(dev.ensure_domain_3d(dom), Err(NvError::GspRpc { .. })));
        assert!(!dev.has_3d() && !dev.domain_has_3d(dom));
        assert_eq!(hw_counts(&tx), before, "no object and no doorbell");
        assert_eq!(dev.submit_3d(&pushbuf::PushBuf::new()).err(), Some(NO_3D));
        tx.with_hw(|hw, _| hw.classes.push(BLACKWELL_B));
        dev.ensure_3d().unwrap();
        dev.ensure_domain_3d(dom).unwrap();
        assert!(dev.has_3d() && dev.domain_has_3d(dom));
        dev.shutdown().unwrap();
        assert_eq!((tx.live_dma_allocs(), hw_counts(&tx).0, hw_counts(&tx).1), (0, 0, 0));
    }

    /// A domain with a 3D object and a `w x h` RGBA target of its own, mapped writable.
    fn drawing_domain(dev: &mut NvDevice<SimNvTransport>, w: u32, h: u32) -> (DomainChannelId, GpuPtr, u64) {
        let dom = dev.create_domain_channel().unwrap();
        dev.ensure_domain_3d(dom).unwrap();
        let bytes = surface::Surface3d::color_bytes(w, h, surface::SurfaceFormat::Rgba8);
        let target = dev.alloc_vram(bytes, 4096).unwrap();
        let f = dev.memset32(target, 0xEEEE_EEEE, (bytes / 4) as u32).unwrap();
        dev.wait_fence(f, 5000).unwrap();
        dev.map_domain_vram(dom, target, bytes, true).unwrap();
        (dom, target, bytes)
    }

    /// The methods that clear `rect` (x, y, w, h; None: all) of the RGBA target at `ptr`.
    fn clear_methods(ptr: GpuPtr, w: u32, h: u32, rect: Option<[u32; 4]>, rgba: [f32; 4]) -> pushbuf::PushBuf {
        use eng3d::*;
        let target = surface::Surface3d::color(ptr, w, h, surface::SurfaceFormat::Rgba8).unwrap();
        let [x, y, rw, rh] = rect.unwrap_or([0, 0, w, h]);
        let mut pb = pushbuf::PushBuf::new();
        Push3d::new(&mut pb).set_targets(&[&target], None);
        Push3d::new(&mut pb).set_clear_rect([x, y, rw, rh]);
        Push3d::new(&mut pb).clear(Some((0, rgba)), None);
        pb
    }

    #[test]
    fn try_submit_3d_on_full_gpfifo_is_busy_without_wait() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let (w, h) = (64u32, 16u32);
        let (dom, target, bytes) = drawing_domain(&mut dev, w, h);
        let texels = |dev: &mut NvDevice<SimNvTransport>| read_vram(dev, target, bytes).chunks(4).map(|t| [t[0], t[1], t[2], t[3]]).collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>();
        let clear = |rgba| clear_methods(target, w, h, None, rgba);
        let state = |dev: &NvDevice<SimNvTransport>, tx: &SimNvTransport| {
            let d = &dev.mock().unwrap().domain_channels[&dom.0];
            (dev.fence_waits(), tx.with_hw(|hw, _| hw.stats.doorbells), d.chan.gp_put, d.threed.as_ref().unwrap().put, d.next_fence)
        };

        // Room: the frame goes behind one doorbell, and nothing waited.
        let before = state(&dev, &tx);
        let f = dev.try_submit_3d_on(dom, &clear([0.0, 1.0, 0.0, 1.0])).unwrap().expect("an idle channel takes a frame");
        let after = state(&dev, &tx);
        assert_eq!((after.0, after.1, after.4), (before.0, before.1 + 1, before.4 + 1), "no wait, one doorbell, one fence");
        assert_eq!((f, dev.domain_completed_fence(dom).unwrap()), (before.4, f));
        assert_eq!(texels(&mut dev), [[0, 255, 0, 255]]);

        // A GPU that has taken none of the GPFIFO's entries: the ring is full. The frame is
        // not submitted and nothing waits; the call says busy.
        let (entries, gp_put) = (dev.mock().unwrap().domain_channels[&dom.0].chan.entries, dev.mock().unwrap().domain_channels[&dom.0].chan.gp_put);
        let stall = |dev: &NvDevice<SimNvTransport>, gp_get: u32| dev.mock().unwrap().domain_channels[&dom.0].chan.userd.write_u32(pushbuf::USERD_GP_GET, gp_get).unwrap();
        stall(&dev, (gp_put + 1) % entries);
        assert!(dev.mock().unwrap().domain_channels[&dom.0].chan.gpfifo_full());
        let before = state(&dev, &tx);
        assert_eq!(dev.try_submit_3d_on(dom, &clear([1.0, 0.0, 0.0, 1.0])), Ok(None), "a full GPFIFO is busy");
        assert_eq!(state(&dev, &tx), before, "busy: no fence wait, no doorbell, no entry, no ring bytes, no fence number");
        // The waiting submit, in the same state, does enter a fence wait: the count is live.
        let f = dev.submit_3d_on(dom, &clear([0.0, 0.0, 1.0, 1.0])).unwrap();
        assert_eq!(dev.fence_waits(), before.0 + 1, "`submit_3d_on` waits for room");
        dev.wait_domain_fence(dom, f, 5000).unwrap();
        assert_eq!(texels(&mut dev), [[0, 0, 255, 255]], "the frame refused as busy never ran");

        // The 3D ring at its end while the GPU still owes work: busy too (the ring is reused
        // from its start only once the GPU is done with it). Then the GPU is done: it goes,
        // from the ring's start.
        let ring = dev.mock().unwrap().domain_channels[&dom.0].threed.as_ref().unwrap().ring.buf.len();
        let real_last = dev.mock().unwrap().domain_channels[&dom.0].last_fence;
        let d = dev.mock_mut().unwrap().domain_channels.get_mut(&dom.0).unwrap();
        d.threed.as_mut().unwrap().put = ring;
        d.last_fence = real_last + 1_000;
        let before = state(&dev, &tx);
        assert_eq!(dev.try_submit_3d_on(dom, &clear([1.0, 0.0, 0.0, 1.0])), Ok(None), "no ring room until the GPU is done");
        assert_eq!(state(&dev, &tx), before);
        dev.mock_mut().unwrap().domain_channels.get_mut(&dom.0).unwrap().last_fence = real_last;
        let f = dev.try_submit_3d_on(dom, &clear([1.0, 1.0, 0.0, 1.0])).unwrap().expect("an idle GPU's ring is free");
        let after = state(&dev, &tx);
        assert_eq!((after.0, after.1), (before.0, before.1 + 1));
        assert!(after.3 > 0 && after.3 <= 512, "the frame sits at the ring's start: {}", after.3);
        assert_eq!(dev.domain_completed_fence(dom).unwrap(), f);
        assert_eq!(texels(&mut dev), [[255, 255, 0, 255]]);

        // A frame longer than the ring holds at once is refused whole, never half sent: the
        // caller cuts it at method bounds and submits the pieces, each one doorbell.
        let words = dev.domain_3d_submit_words(dom).unwrap();
        assert_eq!(words, ring / 4 - pushbuf::FENCE_TAIL_WORDS);
        let mut long = pushbuf::PushBuf::new();
        let mut clears = 0u32;
        while long.words.len() < words + words / 2 {
            long.words.extend(clear_methods(target, w, h, Some([clears % w, 0, 1, 1]), [1.0, 1.0, 1.0, 1.0]).words);
            clears += 1;
        }
        let before = state(&dev, &tx);
        let ran = tx.with_hw(|hw, _| hw.stats.clears_3d);
        assert_eq!(dev.try_submit_3d_on(dom, &long), Err(NvError::InvalidArg("more methods in one submission than its ring holds")));
        assert_eq!((state(&dev, &tx), tx.with_hw(|hw, _| hw.stats.clears_3d)), (before, ran), "refused whole");
        let pieces = pushbuf::split_methods(&long.words, words).unwrap();
        assert_eq!(pieces.len(), 2);
        for piece in pieces {
            let f = dev.try_submit_3d_on(dom, &pushbuf::PushBuf { words: piece.to_vec() }).unwrap().expect("a piece fits an idle ring");
            assert_eq!(dev.domain_completed_fence(dom).unwrap(), f);
        }
        let after = state(&dev, &tx);
        assert_eq!((after.0, after.1, after.4), (before.0, before.1 + 2, before.4 + 2), "two pieces: two doorbells, two fences, no wait");
        assert_eq!(tx.with_hw(|hw, _| hw.stats.clears_3d) - ran, clears, "every clear of both pieces ran");
        // A domain without a 3D object, and an empty frame (a fence alone).
        let waits = dev.fence_waits();
        let (plain, init) = dev.issue_domain_channel().unwrap();
        assert_eq!(dev.domain_completed_fence(plain).unwrap(), init);
        assert_eq!(dev.try_submit_3d_on(plain, &pushbuf::PushBuf::new()), Err(NO_3D));
        let f = dev.try_submit_3d_on(dom, &pushbuf::PushBuf::new()).unwrap().unwrap();
        assert_eq!(dev.domain_completed_fence(dom).unwrap(), f);
        let bound = dev.issue_domain_3d(plain).unwrap().unwrap();
        assert_eq!(dev.domain_completed_fence(plain).unwrap(), bound);
        dev.finish_domain_3d(plain).unwrap();
        let scratch = dev.alloc_pinned(4, 0).unwrap();
        let mut copy = pushbuf::PushBuf::new();
        ce::ce_copy(&mut copy, target.0, scratch.gpu_va.0, 4);
        let read = dev.try_kernel_copy(copy).unwrap().unwrap();
        assert_eq!(dev.completed_fence(), read);
        let mut pixel = [0; 4];
        dev.pinned_read(scratch.id, 0, &mut pixel).unwrap();
        assert_eq!(pixel, [255, 255, 255, 255], "the staged read sees the last completed clear");
        dev.release_pinned(scratch.id).unwrap();
        for d in [dom, plain] {
            dev.release_domain_channel(d).unwrap();
        }
        assert_eq!(dev.fence_waits(), waits, "issue, bind, staged copy and release never enter a fence wait");
        dev.free_vram(target).unwrap();
        assert_eq!(dev.vram_live_allocs(), 0);
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn busy_batch_retries_atomically_and_native_upload_preserves_neighbours() {
        use surface::{Surface3d, SurfaceFormat};
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let ch = dev.create_domain_channel().unwrap();
        let buf = dev.alloc_vram(4096, 4096).unwrap();
        dev.map_domain_vram(ch, buf, 4096, true).unwrap();
        let staging = dev.alloc_pinned(4096, 0).unwrap();
        dev.map_domain_pinned(ch, staging.id).unwrap();
        let data: Vec<_> = (0..4096).map(|i| (i * 13 + 19) as u8).collect();
        dev.pinned_write(staging.id, 0, &data).unwrap();
        let copies = [(0, buf, 32), (32, GpuPtr(buf.0 + 32), 32)];
        let chan = &dev.mock().unwrap().domain_channels[&ch.0].chan;
        let put = chan.gp_put;
        chan.userd.write_u32(pushbuf::USERD_GP_GET, (put + 1) % chan.entries).unwrap();
        let before = (hw_counts(&tx), dev.domain_last_fence(ch), dev.fence_waits());
        assert_eq!(dev.try_upload_batch_on(ch, staging.id, &copies, true), Ok(None));
        assert_eq!((hw_counts(&tx), dev.domain_last_fence(ch), dev.fence_waits()), before);
        dev.mock().unwrap().domain_channels[&ch.0].chan.userd.write_u32(pushbuf::USERD_GP_GET, put).unwrap();
        let f = dev.try_upload_batch_on(ch, staging.id, &copies, true).unwrap().unwrap();
        assert_eq!(hw_counts(&tx).2, before.0.2 + 1);
        assert_eq!(dev.domain_completed_fence(ch), Ok(f));
        assert_eq!(read_vram(&mut dev, buf, 64), data[..64]);

        let size = Surface3d::blocklinear_bytes(43, 139, SurfaceFormat::Rgba8);
        let ptr = dev.alloc_surface_vram(size, 4096).unwrap();
        dev.map_domain_vram(ch, ptr, size, true).unwrap();
        let image = Surface3d::color_blocklinear(ptr, 43, 139, SurfaceFormat::Rgba8).unwrap();
        let mut expected = vec![0xAC; size as usize];
        dev.dma_h2d(ptr, &expected).unwrap();
        let f = dev.try_upload_image_on(ch, staging.id, 64, &image, [13, 119, 68, 17]).unwrap().unwrap();
        assert_eq!(dev.domain_completed_fence(ch), Ok(f));
        for y in 0..17 {
            for x in 0..17 {
                let src = 64 + (17 * y + x) as usize * 4;
                let dst = image.texel_offset(13 + x, 119 + y) as usize;
                expected[dst..dst + 4].copy_from_slice(&data[src..src + 4]);
            }
        }
        assert_eq!(read_vram(&mut dev, ptr, size), expected);
        dev.destroy_domain_channel(ch).unwrap();
        dev.free_pinned(staging.id).unwrap();
        dev.free_vram(ptr).unwrap();
        dev.free_vram(buf).unwrap();
        dev.shutdown().unwrap();
    }

    #[test]
    fn upload_rect_is_one_block_one_copy() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let (ch, target, bytes) = drawing_domain(&mut dev, 32, 32);
        let before = vec![0xAC; bytes as usize];
        dev.dma_h2d(target, &before).unwrap();
        let (row, rows, pitch) = (9 * 4, 7, 32 * 4);
        let staged: Vec<u8> = (0..row * rows).map(|i| (i + 17) as u8).collect();
        let staging = dev.alloc_pinned(staged.len(), 0).unwrap();
        let src = dev.map_domain_pinned(ch, staging.id).unwrap();
        dev.pinned_write(staging.id, 0, &staged).unwrap();
        let offset = 2 * pitch + 3 * 4;
        let doorbells = tx.with_hw(|hw, _| hw.stats.doorbells);
        let waits = dev.fence_waits();
        let fence = dev.upload_rect_on(ch, src.0, row, target.0 + u64::from(offset), pitch, row, rows).unwrap().unwrap();
        assert_eq!(dev.domain_completed_fence(ch), Ok(fence));
        assert_eq!(tx.with_hw(|hw, _| hw.stats.doorbells), doorbells + 1);
        assert_eq!(dev.fence_waits(), waits);
        let mut expected = before;
        for (r, source) in staged.chunks_exact(row as usize).enumerate() {
            let at = offset as usize + r * pitch as usize;
            expected[at..at + source.len()].copy_from_slice(source);
        }
        assert_eq!(read_vram(&mut dev, target, bytes), expected, "the rectangle and its four neighbours");
        dev.destroy_domain_channel(ch).unwrap();
        dev.free_pinned(staging.id).unwrap();
        dev.free_vram(target).unwrap();
        dev.shutdown().unwrap();
    }

    #[test]
    fn upload_on_orders_before_draw() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let (w, h) = (64u32, 16u32);
        let (dom, target, bytes) = drawing_domain(&mut dev, w, h);
        assert_eq!(bytes, u64::from(4 * w * h), "rows of 64 texels have no padding");
        // The staging buffer: the host's, mapped read-only at an address of the domain's own.
        let staging = dev.alloc_pinned(16 << 10, 0).unwrap();
        assert_eq!(dev.upload_on(dom, staging.id, 0, target, 16), Err(NvError::InvalidArg("a staging buffer the domain does not map")));
        let va = dev.map_domain_pinned(dom, staging.id).unwrap();
        assert!(dev.domain_va_walk(dom, va.0).is_some_and(|(ap, _, _, writable)| ap == GmmuAperture::SysMemCoherent && !writable), "the GPU only reads the staging buffer");
        assert_eq!(dev.map_domain_pinned(dom, staging.id).err(), Some(NvError::InvalidArg("a pinned buffer the domain maps already")));
        let pattern: Vec<u8> = (0..bytes as u32).map(|i| (i * 13 + i / 256) as u8).collect();
        dev.pinned_write(staging.id, 64, &pattern).unwrap();

        // An upload and then a draw, back to back, neither waited for: the copy engine's
        // copy runs first on the domain's channel, so the clear lands on top of it.
        let rect = [8u32, 2, 16, 4];
        let (waits, doorbells) = (dev.fence_waits(), tx.with_hw(|hw, _| hw.stats.doorbells));
        let up = dev.upload_on(dom, staging.id, 64, target, bytes).unwrap().expect("an idle channel takes an upload");
        let draw = dev.try_submit_3d_on(dom, &clear_methods(target, w, h, Some(rect), [1.0, 0.0, 0.0, 1.0])).unwrap().expect("and a draw behind it");
        assert_eq!((draw, dev.fence_waits(), tx.with_hw(|hw, _| hw.stats.doorbells)), (up + 1, waits, doorbells + 2), "two fences in order, two doorbells, no wait");
        assert_eq!(dev.domain_completed_fence(dom).unwrap(), draw);
        let inside = |at: usize| {
            let (x, y) = ((at / 4) as u32 % w, (at / 4) as u32 / w);
            (rect[0]..rect[0] + rect[2]).contains(&x) && (rect[1]..rect[1] + rect[3]).contains(&y)
        };
        let want: Vec<u8> = (0..bytes as usize).map(|at| if inside(at) { [255, 0, 0, 255][at % 4] } else { pattern[at] }).collect();
        assert_eq!(read_vram(&mut dev, target, bytes), want, "the upload, then the clear over it");
        // The other order: the draw, then an upload of part of the target over it.
        let waits = dev.fence_waits();
        dev.try_submit_3d_on(dom, &clear_methods(target, w, h, None, [0.0, 0.0, 1.0, 1.0])).unwrap().unwrap();
        let up = dev.upload_on(dom, staging.id, 64 + 256, GpuPtr(target.0 + 256), 512).unwrap().unwrap();
        assert_eq!((dev.domain_completed_fence(dom).unwrap(), dev.fence_waits()), (up, waits));
        let want: Vec<u8> = (0..bytes as usize).map(|at| if (256..768).contains(&at) { pattern[at] } else { [0, 0, 255, 255][at % 4] }).collect();
        assert_eq!(read_vram(&mut dev, target, bytes), want, "the clear, then two rows uploaded over it");

        // A stalled GPFIFO is busy for an upload as for a draw; what is refused outright.
        let (entries, gp_put) = (dev.mock().unwrap().domain_channels[&dom.0].chan.entries, dev.mock().unwrap().domain_channels[&dom.0].chan.gp_put);
        dev.mock().unwrap().domain_channels[&dom.0].chan.userd.write_u32(pushbuf::USERD_GP_GET, (gp_put + 1) % entries).unwrap();
        let waits = dev.fence_waits();
        assert_eq!(dev.upload_on(dom, staging.id, 0, target, 64), Ok(None));
        assert_eq!(dev.fence_waits(), waits);
        dev.mock().unwrap().domain_channels[&dom.0].chan.userd.write_u32(pushbuf::USERD_GP_GET, gp_put).unwrap();
        let refused = Err(NvError::InvalidArg("an upload of no bytes, past its staging buffer or past the GPU's address space"));
        assert_eq!(dev.upload_on(dom, staging.id, 0, target, 0), refused);
        assert_eq!(dev.upload_on(dom, staging.id, (16 << 10) - 8, target, 16), refused);
        assert_eq!(dev.upload_on(dom, staging.id, u64::MAX, target, 16), refused);
        assert_eq!(read_vram(&mut dev, target, bytes), want, "none of them wrote");

        // The buffer cannot go while the domain maps it; unmapped, it does.
        assert_eq!(dev.free_pinned(staging.id).err(), Some(NvError::InvalidArg("a pinned buffer a domain still maps")));
        dev.unmap_domain_pinned(dom, staging.id).unwrap();
        assert_eq!(dev.domain_va_walk(dom, va.0), None);
        assert_eq!(dev.unmap_domain_pinned(dom, staging.id).err(), Some(NvError::InvalidArg("not a pinned buffer mapped in this domain")));
        // Mapped again and left mapped: destroying the channel unmaps it.
        dev.map_domain_pinned(dom, staging.id).unwrap();
        dev.destroy_domain_channel(dom).unwrap();
        dev.free_pinned(staging.id).unwrap();
        dev.free_vram(target).unwrap();
        assert_eq!((dev.vram_live_allocs(), dev.pinned_live_count()), (0, 0));
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn submit_3d_on_unmapped_target_stops_only_that_channel() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let (w, h) = (64u32, 16u32);
        let doms: Vec<(DomainChannelId, GpuPtr, u64)> = (0..3).map(|_| drawing_domain(&mut dev, w, h)).collect();
        let [(a, target_a, bytes), (b, target_b, _), (c, target_c, _)] = doms[..] else { unreachable!() };
        let all = |dev: &mut NvDevice<SimNvTransport>, ptr: GpuPtr, texel: [u8; 4]| read_vram(dev, ptr, bytes).chunks(4).all(|t| t == texel);
        let frame = |ptr: GpuPtr, rgba: [f32; 4]| clear_methods(ptr, w, h, None, rgba);
        // Each draws into its own target without waiting.
        let waits = dev.fence_waits();
        for (dom, target, _) in &doms {
            let f = dev.try_submit_3d_on(*dom, &frame(*target, [0.0, 1.0, 0.0, 1.0])).unwrap().unwrap();
            assert_eq!(dev.domain_completed_fence(*dom).unwrap(), f);
        }
        // `b` names `a`'s target, which its address space does not reach: its channel stops
        // there. Found without waiting: the device's events are polled, the fault read.
        let f = dev.try_submit_3d_on(b, &frame(target_a, [1.0, 0.0, 0.0, 1.0])).unwrap().unwrap();
        dev.poll_events().unwrap();
        assert_eq!(dev.fence_waits(), waits, "three frames, a fault and its report: no wait");
        assert_eq!(dev.domain_fault_va(b), Some(target_a.0), "the fault names the target");
        assert!(dev.domain_completed_fence(b).unwrap() < f, "the frame's fence never completes");
        assert_eq!((dev.fault_va(), dev.domain_fault_va(a), dev.domain_fault_va(c)), (None, None, None), "no other channel stopped");
        assert!(matches!(dev.try_submit_3d_on(b, &frame(target_b, [0.0, 0.0, 1.0, 1.0])), Err(NvError::Mmu(_))), "a stopped channel takes no more frames");
        let staging = dev.alloc_pinned(4096, 0).unwrap();
        dev.map_domain_pinned(b, staging.id).unwrap();
        assert!(matches!(dev.upload_on(b, staging.id, 0, target_b, 64), Err(NvError::Mmu(_))), "nor uploads");
        // The other two draw on, eight frames each, every one exact.
        for k in 0..8u8 {
            for (dom, target) in [(a, target_a), (c, target_c)] {
                let shade = f32::from(k) / 255.0;
                let waits = dev.fence_waits();
                let f = dev.try_submit_3d_on(dom, &frame(target, [shade, 1.0 - shade, 0.5, 1.0])).unwrap().unwrap();
                assert_eq!((dev.domain_completed_fence(dom).unwrap(), dev.fence_waits()), (f, waits), "done, and none of it waited");
                assert!(all(&mut dev, target, [k, 255 - k, 128, 255]), "frame {k} of a healthy channel");
            }
        }
        dev.poll_events().unwrap();
        assert_eq!((dev.fault_va(), dev.domain_fault_va(a), dev.domain_fault_va(c)), (None, None, None));
        assert!(all(&mut dev, target_b, [0, 255, 0, 255]), "the stopped channel's own target keeps its last frame");
        // Everything goes back, the stopped channel's too.
        for (dom, target, _) in doms {
            dev.destroy_domain_channel(dom).unwrap();
            dev.free_vram(target).unwrap();
        }
        dev.free_pinned(staging.id).unwrap();
        assert_eq!((dev.vram_live_allocs(), dev.pinned_live_count(), dev.domain_channel_count()), (0, 0, 0));
        assert_eq!(tx.with_hw(|hw, _| (hw.channel_count(), hw.vaspace_count())), (1, 1));
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn domain_3d_lazy_and_compute_only_domain_allocates_none() {
        use crate::launch::hostile_poke_kernel_binary;
        use eng3d::Push3d;
        use surface::{Surface3d, SurfaceFormat};
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let (draws, computes) = (dev.create_domain_channel().unwrap(), dev.create_domain_channel().unwrap());
        let (chid_d, chid_c) = (dev.domain_chid(draws).unwrap(), dev.domain_chid(computes).unwrap());
        let (objects, threed, _) = hw_counts(&tx);
        assert_eq!(threed, 0, "no channel has a 3D object until it asks");

        dev.ensure_domain_3d(draws).unwrap();
        assert_eq!((hw_counts(&tx).0, hw_counts(&tx).1), (objects + 1, 1), "the fifth object of that domain only");
        assert!(dev.domain_has_3d(draws) && !dev.domain_has_3d(computes) && !dev.has_3d());
        let bound = tx.with_hw(|hw, _| [hw.subchannel_class(chid_d, 0), hw.subchannel_class(chid_c, 0), hw.subchannel_class(0, 0)]);
        assert_eq!(bound, [Some(BLACKWELL_B), Some(0), Some(0)]);
        let ring_va = dev.mock().unwrap().domain_channels[&draws.0].threed.as_ref().unwrap().ring.va;
        assert!(dev.domain_va_walk(draws, ring_va).is_some_and(|(ap, _, _, w)| ap == GmmuAperture::SysMemCoherent && !w), "the 3D ring is read-only to the GPU");
        assert_eq!(dev.submit_3d_on(computes, &pushbuf::PushBuf::new()).err(), Some(NO_3D));

        // The drawing domain clears a target mapped in its address space.
        let (w, h) = (64, 16);
        let bytes = Surface3d::color_bytes(w, h, SurfaceFormat::Rgba8);
        let (mine, theirs) = (dev.alloc_vram(bytes, 4096).unwrap(), dev.alloc_vram(bytes, 4096).unwrap());
        for p in [mine, theirs] {
            let f = dev.memset32(p, 0xEEEE_EEEE, (bytes / 4) as u32).unwrap();
            dev.wait_fence(f, 5000).unwrap();
        }
        dev.map_domain_vram(draws, mine, bytes, true).unwrap();
        dev.map_domain_vram(computes, theirs, bytes, true).unwrap();
        let clear_of = |ptr: GpuPtr| {
            let target = Surface3d::color(ptr, w, h, SurfaceFormat::Rgba8).unwrap();
            let mut pb = pushbuf::PushBuf::new();
            let mut p = Push3d::new(&mut pb);
            p.set_targets(&[&target], None);
            p.clear(Some((0, [0.0, 1.0, 0.0, 1.0])), None);
            pb
        };
        let f = dev.submit_3d_on(draws, &clear_of(mine)).unwrap();
        dev.wait_domain_fence(draws, f, 5000).unwrap();
        assert!(read_vram(&mut dev, mine, bytes).chunks(4).all(|t| t == [0, 255, 0, 255]), "the domain's clear ran on its channel");

        // The computing domain computes, and still has no 3D object.
        let poke = hostile_poke_kernel_binary(0x600D_F00D).unwrap();
        let kernel = dev.upload_kernel_binary(&poke).unwrap();
        dev.map_domain_vram(computes, kernel.program_va, 4096, false).unwrap();
        let f = dev.launch_kernel_on(computes, &kernel, [1, 1, 1], &theirs.0.to_le_bytes()).unwrap();
        dev.wait_domain_fence(computes, f, 5000).unwrap();
        assert_eq!(read_vram(&mut dev, theirs, 4), 0x600D_F00Du32.to_le_bytes());
        assert_eq!((hw_counts(&tx).0, hw_counts(&tx).1), (objects + 1, 1));

        // A target the drawing domain does not map: its channel alone stops, at that target,
        // and nothing is written.
        let before = read_vram(&mut dev, theirs, bytes);
        let f = dev.submit_3d_on(draws, &clear_of(theirs)).unwrap();
        assert!(matches!(dev.wait_domain_fence(draws, f, 5000), Err(NvError::Mmu(_))));
        assert_eq!(dev.domain_fault_va(draws), Some(theirs.0));
        assert_eq!((dev.fault_va(), dev.domain_fault_va(computes)), (None, None), "channel 0 and the other domain did not fault");
        assert_eq!(read_vram(&mut dev, theirs, bytes), before);
        assert!(matches!(dev.submit_3d_on(draws, &clear_of(mine)), Err(NvError::Mmu(_))), "a stopped channel takes no more 3D work");
        let f = dev.launch_kernel_on(computes, &kernel, [1, 1, 1], &(theirs.0 + 8).to_le_bytes()).unwrap();
        dev.wait_domain_fence(computes, f, 5000).unwrap();
        assert_eq!(read_vram(&mut dev, theirs, 12)[8..], 0x600D_F00Du32.to_le_bytes(), "the other domain keeps running");

        for d in [draws, computes] {
            dev.destroy_domain_channel(d).unwrap();
        }
        assert_eq!((hw_counts(&tx).0, hw_counts(&tx).1), (objects - 8, 0));
        dev.free_vram(mine).unwrap();
        dev.free_vram(theirs).unwrap();
        dev.free_kernel(kernel).unwrap();
        dev.shutdown().unwrap();
        assert_eq!((tx.live_dma_allocs(), hw_counts(&tx).0), (0, 0));
    }

    #[test]
    fn pushbuf_ring_full_submits_and_continues() {
        use eng3d::*;
        use pushbuf::{split_methods, PushBuf, FENCE_TAIL_WORDS, SUBCH_3D};
        use surface::{Surface3d, SurfaceFormat};
        // A 3D ring of 1024 words, and a frame of 660 one-texel clears.
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig { threed_pushbuf_bytes: 4096, ..NvConfig::mock() }).unwrap();
        dev.ensure_3d().unwrap();
        let (w, h) = (64u32, 8u32);
        let bytes = Surface3d::color_bytes(w, h, SurfaceFormat::Rgba8);
        let frame = |ptr: GpuPtr, clears: u32| {
            let target = Surface3d::color(ptr, w, h, SurfaceFormat::Rgba8).unwrap();
            let mut pb = PushBuf::new();
            Push3d::new(&mut pb).set_targets(&[&target], None);
            for i in 0..clears {
                let (x, y) = (i % w, i / w % h);
                Push3d::new(&mut pb).clear_subrect(x, y, x + 1, y + 1, [(i % 256) as f32 / 255.0, (i / 256) as f32 / 255.0, 1.0, 1.0]);
            }
            pb
        };
        // Texel `j` shows the last clear that hit it: clear `j`, or `j + 512` when the frame has it.
        let check = |px: &[u8], clears: u32, what: &str| {
            for j in 0..w * h {
                let last = (j..clears).step_by((w * h) as usize).last().unwrap();
                assert_eq!(px[4 * j as usize..][..4], [(last % 256) as u8, (last / 256) as u8, 255, 255], "{what}: texel {j} is clear {last}'s");
            }
        };
        let target = dev.alloc_vram(bytes, 4096).unwrap();
        let pb = frame(target, 660);
        let segment = 4096 / 4 - FENCE_TAIL_WORDS;
        let runs = split_methods(&pb.words, segment).unwrap();
        assert!(pb.words.len() > 6 * 1024 && runs.len() >= 7, "the frame is several rings long");
        assert!(runs.iter().all(|r| r.len() <= segment) && runs.concat() == pb.words, "cut between methods, nothing left out");
        let (before, first) = (tx.with_hw(|hw, _| hw.stats), dev.last_fence() + 1);
        let f = dev.submit_3d(&pb).unwrap();
        dev.wait_fence(f, 5000).unwrap();
        let after = tx.with_hw(|hw, _| hw.stats);
        assert_eq!(after.clears_3d - before.clears_3d, 660, "every clear ran: a full ring drops nothing");
        assert_eq!((after.doorbells - before.doorbells) as usize, runs.len(), "each ringful was submitted on its own");
        assert_eq!((f - first + 1) as usize, runs.len(), "with its own fence, the last one returned");
        assert_eq!(dev.fault_va(), None);
        check(&read_vram(&mut dev, target, bytes), 660, "channel 0");

        // A method no segment holds is refused whole, before anything is submitted.
        let mut long = PushBuf::new();
        long.inc(SUBCH_3D, nvce97_set_vertex_attribute_a(0), &[0; 16]);
        long.non_inc(SUBCH_3D, NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_SUBSEQUENT, &vec![0; segment]);
        let doorbells = tx.with_hw(|hw, _| hw.stats.doorbells);
        assert!(matches!(dev.submit_3d(&long), Err(NvError::InvalidArg(_))));
        assert_eq!(tx.with_hw(|hw, _| hw.stats.doorbells), doorbells);
        // An empty buffer still returns a fence that completes.
        let f = dev.submit_3d(&PushBuf::new()).unwrap();
        dev.wait_fence(f, 5000).unwrap();

        // The same on a domain's channel and its 4096-word ring.
        let dom = dev.create_domain_channel().unwrap();
        dev.ensure_domain_3d(dom).unwrap();
        let mine = dev.alloc_vram(4096, 4096).unwrap();
        dev.map_domain_vram(dom, mine, 4096, true).unwrap();
        let pb = frame(mine, 1700);
        let runs = split_methods(&pb.words, DOMAIN_3D_PUSHBUF_BYTES / 4 - FENCE_TAIL_WORDS).unwrap();
        assert!(runs.len() >= 5);
        let before = tx.with_hw(|hw, _| hw.stats);
        let f = dev.submit_3d_on(dom, &pb).unwrap();
        dev.wait_domain_fence(dom, f, 5000).unwrap();
        let after = tx.with_hw(|hw, _| hw.stats);
        assert_eq!((after.clears_3d - before.clears_3d, (after.doorbells - before.doorbells) as usize), (1700, runs.len()));
        check(&read_vram(&mut dev, mine, bytes), 1700, "the domain");

        dev.destroy_domain_channel(dom).unwrap();
        dev.free_vram(target).unwrap();
        dev.free_vram(mine).unwrap();
        dev.shutdown().unwrap();
        assert_eq!((tx.live_dma_allocs(), hw_counts(&tx).0), (0, 0));
    }
}
