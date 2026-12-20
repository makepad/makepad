//! The Mock-Blackwell: a register-level GB202 (`10DE:2B85`) the driver runs against in the
//! host tests (`SimNvTransport`) and, on a real PCIe bus with real MSI-X, in
//! `makepad-kvm --mock-nv`.
//!
//! It decides nothing from what it expects the driver to do; it reads what the driver wrote:
//! - PCI configuration space with sizable BARs, MSI-X (table in BAR0) and Resizable BAR; BAR0,
//!   DMA and interrupts are refused until the driver enables memory decode and bus mastering.
//! - GSP-FMC: on `CPUCTL.STARTCPU` it reads the `GspFwWprMeta` the mailboxes point at, walks
//!   the driver's Radix3 table over the firmware pages, checks the image's CRC against the
//!   signature, writes its boot line to `LOGINIT`, sends a `GSP_RUN_CPU_SEQUENCER` script and
//!   posts `GSP_INIT_DONE` only once the script's results are in the registers.
//! - GSP-RM: it checks every element's checksum, header and sequence, reassembles
//!   continuations, and keeps a real object tree (`FREE` of an object with children fails, so
//!   a driver that frees in the wrong order or leaks shows).
//! - Channel work: on the doorbell it reads `USERD.GP_PUT`, fetches GPFIFO entries and
//!   pushbuffer segments through the driver's GPU page tables (`mmu::gmmu_walk`), and runs the
//!   host semaphore, copy-engine and compute methods. A launch reads the QMDV05 and constant
//!   bank 0 from GPU memory and executes the kernel's SM120 words (decoded by Slice 3A's
//!   `isa::disasm`) thread by thread. A translation miss stops the channel and posts
//!   `RC_TRIGGERED`.
//! - 3D: a channel that allocated a 3D class and bound it on subchannel 0 gets a 3D object
//!   (`mock_3d::Mock3d`) of its own, which keeps the methods it is sent and runs its clears.

use crate::ce::*;
use crate::gsp_boot::{crc32, find_libos_region, walk_radix3, GspFwWprMeta, GspQueueArgs, GSP_FW_WPR_META_MAGIC, GSP_FW_WPR_META_REVISION, LOG_TEXT_OFFSET, PAGE};
use crate::gsp_rpc::*;
use crate::mmu::{gmmu_walk, GmmuAperture};
use crate::mock_3d::{Mock3d, Mock3dMem, Textures};
use crate::mock_disp::{MockDisp, MockDispConfig};
use crate::nvenc::{MockNvenc, MockNvencMem};
use std::sync::{Arc, Mutex, MutexGuard};
use crate::pushbuf::*;
use crate::qmd::*;
use crate::regs::*;
use crate::GspStaticInfo;
use makepad_os_core::abi::PciDeviceDesc;
use makepad_os_core::pci::*;
use makepad_os_nv_sass::isa::{disasm, AtomOp, FCmp, ICmp, IpaMode, LdgstsMode, MemWidth, MufuFn, Opc, PredLogic, Round, SassWord, ShfKind, ShflMode, SpecialReg, Src, SwzOp, TexDim, TexLod, PT, SHFL_QUAD_CLAMP};
use std::cell::RefCell;
use std::collections::HashMap;

/// Memory the device reaches: system memory by bus address, VRAM by offset.
pub trait MockMem {
    fn sys_read(&self, addr: u64, dst: &mut [u8]) -> bool;
    fn sys_write(&self, addr: u64, src: &[u8]) -> bool;
    fn vram_read(&self, off: u64, dst: &mut [u8]) -> bool;
    fn vram_write(&self, off: u64, src: &[u8]) -> bool;
    /// The display publishes one aligned 64-bit release at a vblank.
    fn release64(&self, vram: bool, addr: u64, value: u64) -> bool {
        if vram { self.vram_write(addr, &value.to_le_bytes()) } else { self.sys_write(addr, &value.to_le_bytes()) }
    }
}

/// Delivers one MSI (the address and data of an MSI-X table entry).
pub trait MockIrq {
    fn msi(&self, addr: u64, data: u32);
}

#[derive(Clone, Copy, Debug)]
pub struct MockConfig {
    pub bar0: u64,
    pub bar1: u64,
    pub bar3: u64,
    /// VRAM bytes (BAR1's size too: BAR1 maps VRAM linearly). A power of two.
    pub vram_size: u64,
    pub device_id: u16,
    pub sm_count: u32,
    /// Instructions one launch, or one stage of one draw, may execute before the device calls
    /// it a runaway program and stops its channel (the device's watchdog).
    pub step_budget: u64,
    /// The display the firmware left running (`mock_disp`). None: the GPU lists no display
    /// class and has no head.
    pub disp: Option<MockDispConfig>,
}

/// The environment variable of the process hosting the mock that sets
/// `MockConfig::default()`'s `step_budget` (a decimal count, above 0): a gate that proves a
/// runaway program is stopped asks for a small one.
pub const MOCK_STEP_BUDGET_ENV: &str = "MAKEPAD_MOCK_NV_STEP_BUDGET";

impl Default for MockConfig {
    fn default() -> Self {
        let step_budget = std::env::var(MOCK_STEP_BUDGET_ENV).ok().and_then(|v| v.parse().ok()).filter(|&n| n > 0).unwrap_or(MOCK_STEP_BUDGET);
        MockConfig { bar0: 0xC000_0000, bar1: 0xE200_0000, bar3: 0xC100_0000, vram_size: 16 << 20, device_id: 0x2B85, sm_count: 170, step_budget, disp: None }
    }
}

pub const MOCK_BAR0_SIZE: u64 = 16 << 20;
pub const MOCK_BAR3_SIZE: u64 = 1 << 20;
pub const MOCK_BOOT0: u32 = 0x1B20_00A1;
/// What the mock's sequencer writes, and what it expects in MAILBOX0 on `CORE_RESUME`.
pub const MOCK_SEQ_SENTINEL: u32 = 0x5EC0_0001;
pub const MOCK_SEQ_RESULT: u32 = (MOCK_SEQ_SENTINEL & !0xFFFF) | 0x0B0B;
/// VRAM below this is GSP-RM's own (WPR).
pub const MOCK_VRAM_RESERVED: u64 = 2 << 20;
/// `MockConfig::step_budget` when nothing asks for another.
pub const MOCK_STEP_BUDGET: u64 = 1 << 30;

const CAP_MSIX: u16 = 0x60;
const CAP_PCIE: u16 = 0x70;
const EXT_REBAR: u16 = 0x100;
const MSI_ADDR_BASE: u64 = 0xFEE0_0000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MockStats {
    pub gsp_boots: u32,
    pub rpcs: u32,
    pub unloads: u32,
    pub doorbells: u32,
    pub gp_entries: u32,
    pub methods: u64,
    pub ce_launches: u32,
    pub ce_bytes: u64,
    pub launches: u32,
    pub ctas: u64,
    pub threads: u64,
    pub sass_insts: u64,
    pub mmu_faults: u32,
    pub msis: u32,
    pub tlb_invalidates: u32,
    pub dropped_msgs: u32,
    /// Methods the 3D objects took, the clears they ran and the texels those wrote.
    pub methods_3d: u64,
    pub clears_3d: u32,
    pub texels_3d: u64,
    /// Draws the 3D objects rasterized (one an instance) and the fragments their programs shaded.
    pub draws_3d: u64,
    pub fragments_3d: u64,
    /// NVENC methods processed and H.264 frames encoded on the hardware video engine.
    pub nvenc_methods: u64,
    pub nvenc_frames: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gsp {
    Off,
    WaitResume,
    Running,
}

struct Queues {
    cmdq: u64,
    cmdq_slots: u32,
    msgq: u64,
    msgq_slots: u32,
    rx: Reassembler,
    tx_seq: u32,
}

#[derive(Clone, Copy, Debug)]
struct RmObject {
    parent: u32,
    class: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct CeBlock {
    size: u32,
    width: u32,
    height: u32,
    x: u32,
    y: u32,
}

impl CeBlock {
    fn run(self, line: u32, byte: u32) -> Result<(u64, usize), Fault> {
        let x = self.x.saturating_add(byte);
        let y = self.y.saturating_add(line);
        let log2 = ((self.size >> 4) & 15) as u8;
        if x >= self.width || y >= self.height || self.width % 64 != 0
            || self.size & !0x300f0 != 0x1000 || log2 > crate::surface::MAX_GOB_HEIGHT_LOG2 {
            return Err(Fault::Bad("invalid block-linear DMA geometry".into()));
        }
        let bpp = match self.size >> 16 {
            0 => 4, 1 => 1, 2 => 2,
            _ => return Err(Fault::Bad("invalid DMA kind".into())),
        };
        let run = if bpp == 1 { 8 } else { 16 };
        let off = crate::surface::blocklinear_offset_bpp(x, y, self.width, log2, bpp);
        Ok((off, (run - x % run) as usize))
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct CeRegs {
    src: CeBlock,
    dst: CeBlock,
    off_in: u64,
    off_out: u64,
    pitch_in: u32,
    pitch_out: u32,
    line_len: u32,
    line_count: u32,
    remap_a: u32,
    remap_b: u32,
    remap_comp: u32,
    sem_addr: u64,
    sem_payload: u32,
}

/// How many channels the device runs at once (channel ids `0..MOCK_MAX_CHANNELS`).
pub const MOCK_MAX_CHANNELS: usize = 64;

#[derive(Clone, Copy, Debug)]
struct MockChannel {
    handle: u32,
    /// The `FERMI_VASPACE_A` the channel was made on: every address its work names is
    /// translated through that address space's page tables, and no other.
    vas_handle: u32,
    chid: u32,
    token: u32,
    gpfifo_va: u64,
    entries: u32,
    userd: u64,
    gp_get: u32,
    subch: [u32; 8],
    dead: bool,
    sem_addr: u64,
    sem_payload: u64,
    pcas_a: u64,
    texture_header_version: u32,
    texture_pools: [[Option<u32>; 3]; 2],
    ce: CeRegs,
}

/// Why a channel stopped: a GPU VA without a valid (or writable) translation, or anything
/// else an engine refused.
pub(crate) use crate::mock_3d::Fault3d as Fault;

pub struct MockBlackwell {
    pub config: MockConfig,
    cfg: Vec<u32>,
    bar_mask: [u32; 6],
    bar_flags: [u32; 6],
    regs: HashMap<u32, u32>,
    msix: Vec<u32>,
    gsp: Gsp,
    queues: Option<Queues>,
    loginit: Option<(u64, u64)>,
    logrm: Option<(u64, u64)>,
    objects: HashMap<u32, RmObject>,
    /// Every `FERMI_VASPACE_A` by handle, with its page directory once RM was given one.
    vaspaces: HashMap<u32, Option<u64>>,
    vram_next: u64,
    /// Every channel by handle, each on its own address space.
    channels: HashMap<u32, MockChannel>,
    /// The page directory of the channel whose doorbell runs now (set only meanwhile).
    active_pdb: Option<u64>,
    /// Cached translations by `(page directory, page)`: one address space's never serve another.
    tlb: HashMap<(u64, u64), (GmmuAperture, u64, bool)>,
    /// The 3D object of every channel that bound one on subchannel 0, by channel handle.
    threed: HashMap<u32, Mock3d>,
    /// The NVENC object of every channel that bound one on subchannel 5, by channel handle.
    nvenc: HashMap<u32, MockNvenc>,
    /// The display, when the device has one (`display`).
    disp: Option<Arc<Mutex<MockDisp>>>,
    /// The classes this GPU lists, filtered for its configured engines.
    pub classes: Vec<u32>,
    pub stats: MockStats,
    /// The last thing the device refused (for a test or the KVM log).
    pub last_error: Option<String>,
}

struct SysRing<'m> {
    mem: &'m dyn MockMem,
    base: u64,
}

impl RingMem for SysRing<'_> {
    fn read(&self, off: usize, dst: &mut [u8]) -> bool {
        self.mem.sys_read(self.base + off as u64, dst)
    }
    fn write(&self, off: usize, src: &[u8]) -> bool {
        self.mem.sys_write(self.base + off as u64, src)
    }
}

/// GPU memory as the channel whose doorbell runs reaches it, for its 3D object.
struct ChannelMem<'a> {
    hw: &'a mut MockBlackwell,
    mem: &'a dyn MockMem,
    compute: Option<(&'a Mock3d, &'a mut Textures)>,
}

impl Exec for ChannelMem<'_> {
    fn read(&mut self, va: u64, dst: &mut [u8]) -> Result<(), Fault> {
        self.hw.va_read(self.mem, va, dst)
    }
    fn write(&mut self, va: u64, src: &[u8]) -> Result<(), Fault> {
        self.hw.va_write(self.mem, va, src)
    }
    fn ran(&mut self) {
        self.hw.stats.sass_insts += 1;
    }
    fn sample(&mut self, handle: u32, uv: [f32; 2], level: TexLevel, reference: Option<f32>) -> Result<[u32; 4], Fault> {
        let (sampler, cache) = self.compute.as_mut().ok_or_else(|| Fault::Bad("TEX without a compute texture pool".into()))?;
        let mut mem = ChannelMem { hw: self.hw, mem: self.mem, compute: None };
        sampler.sample(&mut mem, cache, handle, uv, level, reference)
    }
}

impl Mock3dMem for ChannelMem<'_> {
    fn read(&mut self, va: u64, dst: &mut [u8]) -> Result<(), u64> {
        self.hw.va_read(self.mem, va, dst).map_err(|f| if let Fault::Mmu(at) = f { at } else { va })
    }
    fn write(&mut self, va: u64, src: &[u8]) -> Result<(), u64> {
        self.hw.va_write(self.mem, va, src).map_err(|f| if let Fault::Mmu(at) = f { at } else { va })
    }
}

impl MockNvencMem for ChannelMem<'_> {
    fn read(&mut self, va: u64, dst: &mut [u8]) -> Result<(), u64> {
        self.hw.va_read(self.mem, va, dst).map_err(|f| if let Fault::Mmu(at) = f { at } else { va })
    }
    fn write(&mut self, va: u64, src: &[u8]) -> Result<(), u64> {
        self.hw.va_write(self.mem, va, src).map_err(|f| if let Fault::Mmu(at) = f { at } else { va })
    }
}

/// The configuration space as `core::pci` reads it.
struct CfgView<'a>(RefCell<&'a mut MockBlackwell>);

impl ConfigAccess for CfgView<'_> {
    fn read32(&self, offset: u16) -> u32 {
        self.0.borrow().cfg_read32(offset)
    }
    fn write32(&self, offset: u16, value: u32) {
        self.0.borrow_mut().cfg_write32(offset, value)
    }
}

fn sys_u64(mem: &dyn MockMem, addr: u64) -> Option<u64> {
    let mut b = [0u8; 8];
    mem.sys_read(addr, &mut b).then(|| u64::from_le_bytes(b))
}

fn sys_u32(mem: &dyn MockMem, addr: u64) -> Option<u32> {
    let mut b = [0u8; 4];
    mem.sys_read(addr, &mut b).then(|| u32::from_le_bytes(b))
}

impl MockBlackwell {
    pub fn new(config: MockConfig) -> MockBlackwell {
        assert!(config.vram_size.is_power_of_two() && config.vram_size >= 4 << 20, "mock VRAM: a power of two of at least 4 MiB");
        let mut cfg = vec![0u32; 1024];
        cfg[0] = u32::from(config.device_id) << 16 | u32::from(PCI_VENDOR_NVIDIA);
        cfg[1] = 1 << 20; // status: capability list
        cfg[2] = 0x0300_00A1; // VGA-compatible display controller, revision A1
        // BAR1: 64-bit prefetchable; BAR3: 64-bit (type bits 2:1 = 0b10, prefetch bit 3).
        let bar_flags = [0, 0xC, 0, 0x4, 0, 0];
        let lo_mask = |size: u64| !((size - 1) as u32) & !0xF;
        let hi_mask = |size: u64| !(((size - 1) >> 32) as u32);
        let bar_mask = [lo_mask(MOCK_BAR0_SIZE), lo_mask(config.vram_size), hi_mask(config.vram_size), lo_mask(MOCK_BAR3_SIZE), hi_mask(MOCK_BAR3_SIZE), 0];
        let bases = [config.bar0, config.bar1, config.bar1 >> 32, config.bar3, config.bar3 >> 32, 0];
        for i in 0..6 {
            cfg[4 + i] = (bases[i] as u32 & bar_mask[i]) | bar_flags[i];
        }
        cfg[0x2C / 4] = u32::from(PCI_VENDOR_NVIDIA);
        cfg[0x34 / 4] = u32::from(CAP_MSIX);
        cfg[0x3C / 4] = 1 << 8; // INTA
        cfg[usize::from(CAP_MSIX) / 4] = u32::from(PCI_CAP_ID_MSIX) | u32::from(CAP_PCIE) << 8 | u32::from(MOCK_MSIX_VECTORS - 1) << 16;
        cfg[usize::from(CAP_MSIX) / 4 + 1] = MOCK_MSIX_TABLE_OFFSET;
        cfg[usize::from(CAP_MSIX) / 4 + 2] = MOCK_MSIX_PBA_OFFSET;
        cfg[usize::from(CAP_PCIE) / 4] = u32::from(PCI_CAP_ID_EXP) | 2 << 16;
        let vram_mb_log2 = (config.vram_size >> 20).trailing_zeros();
        cfg[usize::from(EXT_REBAR) / 4] = u32::from(PCI_EXT_CAP_ID_REBAR) | 1 << 16;
        cfg[usize::from(EXT_REBAR) / 4 + 1] = (0..=vram_mb_log2).fold(0, |m, n| m | 1 << (n + 4));
        cfg[usize::from(EXT_REBAR) / 4 + 2] = 1 | 1 << 5 | vram_mb_log2 << 8;
        let mut msix = vec![0u32; 4 * usize::from(MOCK_MSIX_VECTORS)];
        for e in 0..usize::from(MOCK_MSIX_VECTORS) {
            msix[4 * e + 3] = MSIX_ENTRY_CTRL_MASKED;
        }
        MockBlackwell {
            config,
            cfg,
            bar_mask,
            bar_flags,
            regs: HashMap::new(),
            msix,
            gsp: Gsp::Off,
            queues: None,
            loginit: None,
            logrm: None,
            objects: HashMap::new(),
            vaspaces: HashMap::new(),
            vram_next: MOCK_VRAM_RESERVED,
            channels: HashMap::new(),
            active_pdb: None,
            tlb: HashMap::new(),
            threed: HashMap::new(),
            nvenc: HashMap::new(),
            disp: config.disp.map(|d| Arc::new(Mutex::new(MockDisp::new(d)))),
            classes: Self::CLASSES.iter().copied().filter(|c| config.disp.is_some() || !crate::mock_disp::is_disp_class(*c)).collect(),
            stats: MockStats::default(),
            last_error: None,
        }
    }

    // --- PCI ---

    pub fn cfg_read32(&self, offset: u16) -> u32 {
        self.cfg.get(usize::from(offset / 4)).copied().unwrap_or(u32::MAX)
    }

    pub fn cfg_write32(&mut self, offset: u16, val: u32) {
        let i = usize::from(offset / 4);
        match offset & !3 {
            0x04 => self.cfg[1] = (self.cfg[1] & 0xFFFF_0000) | (val & 0x0547),
            0x10..=0x24 => {
                let b = i - 4;
                self.cfg[i] = (val & self.bar_mask[b]) | self.bar_flags[b];
            }
            0x3C => self.cfg[i] = (self.cfg[i] & !0xFF) | (val & 0xFF),
            o if o == CAP_MSIX => {
                let m = u32::from(MSIX_CTRL_ENABLE | MSIX_CTRL_FUNCTION_MASK) << 16;
                self.cfg[i] = (self.cfg[i] & !m) | (val & m);
            }
            _ => {}
        }
    }

    pub fn describe(&mut self) -> PciDeviceDesc {
        describe(&CfgView(RefCell::new(self)), PciAddr::new(0, 0, 1, 0))
    }

    fn command(&self) -> u16 {
        self.cfg[1] as u16
    }
    pub fn mem_enabled(&self) -> bool {
        self.command() & PCI_CMD_MEM_SPACE != 0
    }
    pub fn bus_master(&self) -> bool {
        self.command() & PCI_CMD_BUS_MASTER != 0
    }

    /// What the kernel does for a real device: route entry `entry` to `data` on the boot CPU
    /// and enable MSI-X. False past the table.
    pub fn sim_route_msix(&mut self, entry: u16, data: u32) -> bool {
        if entry >= MOCK_MSIX_VECTORS {
            return false;
        }
        let e = 4 * usize::from(entry);
        self.msix[e..e + 4].copy_from_slice(&[MSI_ADDR_BASE as u32, 0, data, 0]);
        let i = usize::from(CAP_MSIX) / 4;
        self.cfg[i] = (self.cfg[i] | u32::from(MSIX_CTRL_ENABLE) << 16) & !(u32::from(MSIX_CTRL_FUNCTION_MASK) << 16);
        true
    }

    fn fire(&mut self, entry: u16, irq: &dyn MockIrq) {
        let ctrl = (self.cfg[usize::from(CAP_MSIX) / 4] >> 16) as u16;
        if !self.bus_master() || ctrl & MSIX_CTRL_ENABLE == 0 || ctrl & MSIX_CTRL_FUNCTION_MASK != 0 {
            return;
        }
        let e = 4 * usize::from(entry);
        let Some(t) = self.msix.get(e..e + 4) else { return };
        if t[3] & MSIX_ENTRY_CTRL_MASKED != 0 {
            return;
        }
        self.stats.msis += 1;
        irq.msi(u64::from(t[1]) << 32 | u64::from(t[0]), t[2]);
    }

    // --- BAR0 ---

    pub fn bar0_read32(&mut self, off: u32, _mem: &dyn MockMem, _irq: &dyn MockIrq) -> u32 {
        if !self.mem_enabled() {
            return u32::MAX;
        }
        let table = MOCK_MSIX_TABLE_OFFSET..MOCK_MSIX_TABLE_OFFSET + 16 * u32::from(MOCK_MSIX_VECTORS);
        match off {
            NV_PMC_BOOT_0 => MOCK_BOOT0,
            NV_PMC_BOOT_42 => MOCK_GB202_BOOT42,
            NV_PGSP_RISCV_CPUCTL => {
                if self.gsp == Gsp::Off {
                    NV_PGSP_RISCV_CPUCTL_HALTED
                } else {
                    0
                }
            }
            NV_PGC6_AON_SECURE_SCRATCH_GROUP_05 => 1,
            o if table.contains(&o) => self.msix[((o - table.start) / 4) as usize],
            o if (MOCK_MSIX_PBA_OFFSET..MOCK_MSIX_PBA_OFFSET + 8).contains(&o) => 0,
            o if self.disp.is_some() && o == MOCK_DISP_DIAG_OFFSET + MOCK_DISP_DIAG_CE_LAUNCHES => self.stats.ce_launches,
            o if self.disp.is_some() && o == MOCK_DISP_DIAG_OFFSET + MOCK_DISP_DIAG_RPCS => self.stats.rpcs,
            o if self.disp.is_some() && crate::mock_disp::decodes(o) => self.display().map_or(0, |mut d| d.bar0_read32(o)),
            o => self.regs.get(&o).copied().unwrap_or(0),
        }
    }

    pub fn bar0_write32(&mut self, off: u32, val: u32, mem: &dyn MockMem, irq: &dyn MockIrq) {
        if !self.mem_enabled() {
            return;
        }
        let table = MOCK_MSIX_TABLE_OFFSET..MOCK_MSIX_TABLE_OFFSET + 16 * u32::from(MOCK_MSIX_VECTORS);
        match off {
            o if table.contains(&o) => self.msix[((o - table.start) / 4) as usize] = val,
            NV_PGSP_RISCV_CPUCTL => {
                if val & NV_PGSP_RISCV_CPUCTL_HALT != 0 {
                    self.halt();
                } else if val & NV_PGSP_RISCV_CPUCTL_STARTCPU != 0 {
                    match self.gsp {
                        Gsp::Off => self.gsp_start(mem, irq),
                        Gsp::WaitResume => self.gsp_resume(mem, irq),
                        Gsp::Running => {}
                    }
                }
            }
            NV_PGSP_QUEUE_HEAD0 => self.serve_rpcs(mem, irq),
            NV_PFB_PRI_MMU_INVALIDATE | crate::regs::NV_MMU_INVALIDATE => {
                self.stats.tlb_invalidates += 1;
                if val & (1 << 1) != 0 {
                    // ALL_PDB: every address space's translations.
                    self.tlb.clear();
                } else {
                    let pdb = if off == NV_PFB_PRI_MMU_INVALIDATE { NV_PFB_PRI_MMU_INVALIDATE_PDB } else { crate::regs::NV_MMU_INVALIDATE_PDB };
                    let reg = self.regs.get(&pdb).copied().unwrap_or(0);
                    self.purge_tlb(u64::from(reg >> 4) << 12);
                }
            }
            o if o == NV_USERMODE_BASE + NV_USERMODE_NOTIFY_CHANNEL_PENDING => self.doorbell(val, mem, irq),
            o if self.disp.is_some() && crate::mock_disp::decodes(o) => {
                if let Some(mut d) = self.display() {
                    d.bar0_write32(o, val, mem);
                }
                self.disp_post(mem, irq);
            }
            o => {
                self.regs.insert(o, val);
            }
        }
    }

    pub fn gsp_halted(&self) -> bool {
        self.gsp == Gsp::Off
    }

    pub fn rm_object_count(&self) -> usize {
        self.objects.len()
    }

    /// The display, with what RM freed (or a restart of the GSP took) gone from it.
    pub fn display(&self) -> Option<MutexGuard<'_, MockDisp>> {
        Some(self.disp.as_ref()?.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// The vblank clock latches against the window's own lock, including during a draw.
    pub fn display_clock(&self) -> Option<Arc<Mutex<MockDisp>>> {
        self.disp.clone()
    }

    /// One vertical blank of the display: the image a flip left pending reaches the screen.
    /// Nothing calls it from inside the device: the process hosting the mock does, at the
    /// refresh rate, and a test when it wants one.
    pub fn disp_vblank(&mut self, mem: &dyn MockMem, irq: &dyn MockIrq) {
        if let Some(mut d) = self.display() {
            d.vblank(mem);
        }
        self.disp_post(mem, irq);
    }

    /// Posts the wake events the display raised.
    pub fn disp_post(&mut self, mem: &dyn MockMem, irq: &dyn MockIrq) {
        let events = self.display().map(|mut d| std::mem::take(&mut d.events)).unwrap_or_default();
        for body in events {
            self.post(mem, irq, NV_VGPU_MSG_EVENT_DISP_WIN_SEM, NV_OK, &body);
            // WRITE_AWAKEN wakes the same completion waiters as the render
            // channels, after the mock display published the latch semaphore.
            self.fire(IRQ_ENTRY_FENCE, irq);
        }
    }

    /// Channels allocated now (stopped ones included).
    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    /// Address spaces allocated now.
    pub fn vaspace_count(&self) -> usize {
        self.vaspaces.len()
    }

    /// How many channels hold a bound 3D object.
    pub fn threed_object_count(&self) -> usize {
        self.threed.len()
    }

    /// How many channels hold a bound NVENC engine object.
    pub fn nvenc_object_count(&self) -> usize {
        self.nvenc.len()
    }

    /// The class bound on subchannel `subch` of hardware channel `chid` (0: none).
    pub fn subchannel_class(&self, chid: u32, subch: usize) -> Option<u32> {
        self.channels.values().find(|c| c.chid == chid).and_then(|c| c.subch.get(subch).copied())
    }

    /// The last value hardware channel `chid`'s 3D object was sent for `method`.
    pub fn threed_reg(&self, chid: u32, method: u32) -> Option<u32> {
        let ch = self.channels.values().find(|c| c.chid == chid)?;
        self.threed.get(&ch.handle)?.reg(method)
    }

    /// Drops every cached translation of the address space at `pdb`.
    fn purge_tlb(&mut self, pdb: u64) {
        self.tlb.retain(|&(p, _), _| p != pdb);
    }

    fn halt(&mut self) {
        self.gsp = Gsp::Off;
        self.queues = None;
        self.vaspaces.clear();
        self.channels.clear();
        self.threed.clear();
        self.nvenc.clear();
        self.active_pdb = None;
        self.tlb.clear();
    }

    fn refuse(&mut self, mem: &dyn MockMem, why: String) {
        self.log(mem, false, &format!("error: {why}"));
        self.last_error = Some(why);
    }

    fn log(&mut self, mem: &dyn MockMem, init: bool, line: &str) {
        let Some((pa, size)) = (if init { self.loginit } else { self.logrm.or(self.loginit) }) else { return };
        let put = sys_u64(mem, pa).unwrap_or(0);
        let text = format!("{line}\n");
        if put + (LOG_TEXT_OFFSET + text.len()) as u64 <= size && mem.sys_write(pa + LOG_TEXT_OFFSET as u64 + put, text.as_bytes()) {
            mem.sys_write(pa, &(put + text.len() as u64).to_le_bytes());
        }
    }

    // --- GSP-FMC ---

    fn gsp_start(&mut self, mem: &dyn MockMem, irq: &dyn MockIrq) {
        self.stats.gsp_boots += 1;
        self.objects.clear();
        if let Some(mut d) = self.display() { d.sync(&|_| false); }
        self.vaspaces.clear();
        self.channels.clear();
        self.threed.clear();
        self.nvenc.clear();
        self.active_pdb = None;
        self.vram_next = MOCK_VRAM_RESERVED;
        self.loginit = None;
        self.logrm = None;
        self.tlb.clear();
        if !self.bus_master() {
            self.last_error = Some("GSP start without bus mastering".into());
            return;
        }
        let meta_at = u64::from(self.regs.get(&NV_PGSP_FALCON_MAILBOX1).copied().unwrap_or(0)) << 32 | u64::from(self.regs.get(&NV_PGSP_FALCON_MAILBOX0).copied().unwrap_or(0));
        let mut raw = [0u8; 256];
        if !mem.sys_read(meta_at, &mut raw) {
            self.last_error = Some(format!("no GspFwWprMeta at {meta_at:#x}"));
            return;
        }
        let meta = GspFwWprMeta::from_bytes(&raw);
        if meta.words[GspFwWprMeta::MAGIC] != GSP_FW_WPR_META_MAGIC || meta.words[GspFwWprMeta::REVISION] != GSP_FW_WPR_META_REVISION {
            self.last_error = Some("a GspFwWprMeta with a bad magic or revision".into());
            return;
        }
        let mut libos = vec![0u8; PAGE];
        if !mem.sys_read(meta.words[GspFwWprMeta::LIBOS_ARGS_ADDR], &mut libos) {
            self.last_error = Some("no libos args page".into());
            return;
        }
        self.loginit = find_libos_region(&libos, "LOGINIT");
        self.logrm = find_libos_region(&libos, "LOGRM");
        self.log(mem, true, "GSP-FMC: BootROM started, reading the firmware through Radix3");

        // The image, page by page through the driver's table, against its signature.
        let size = meta.words[GspFwWprMeta::RADIX3_SIZE] as usize;
        let root = meta.words[GspFwWprMeta::RADIX3_ADDR];
        let mut image = vec![0u8; size];
        for (i, chunk) in image.chunks_mut(PAGE).enumerate() {
            let Some(pa) = walk_radix3(root, i, |a| sys_u64(mem, a)) else {
                return self.refuse(mem, format!("GSP-FMC: Radix3 has no page {i}"));
            };
            if !mem.sys_read(pa, chunk) {
                return self.refuse(mem, format!("GSP-FMC: firmware page {i} at {pa:#x} unreadable"));
            }
        }
        let sig = sys_u32(mem, meta.words[GspFwWprMeta::SIGNATURE_ADDR]);
        if size == 0 || sig != Some(crc32(&image)) {
            return self.refuse(mem, "GSP-FMC: firmware signature mismatch, staying halted".into());
        }
        self.log(mem, true, &format!("GSP-FMC: firmware verified ({} pages, crc {:08x}), WPR2 locked", size.div_ceil(PAGE), crc32(&image)));

        // The queues RMARGS names.
        let Some((rmargs, _)) = find_libos_region(&libos, "RMARGS") else { return self.refuse(mem, "GSP-RM: no RMARGS region".into()) };
        let mut q = [0u8; GspQueueArgs::LEN];
        if !mem.sys_read(rmargs, &mut q) {
            return self.refuse(mem, "GSP-RM: RMARGS unreadable".into());
        }
        let args = GspQueueArgs::from_bytes(&q);
        let (c, m) = (SysRing { mem, base: args.cmdq_dma }, SysRing { mem, base: args.msgq_dma });
        let (Ok(cmdq_slots), Ok(msgq_slots)) = (queue_slots(&c), queue_slots(&m)) else {
            return self.refuse(mem, "GSP-RM: a queue header is not initialised".into());
        };
        if cmdq_slots * GSP_MSG_ELEM_ALIGN as u32 != args.cmdq_ring_bytes || msgq_slots * GSP_MSG_ELEM_ALIGN as u32 != args.msgq_ring_bytes {
            return self.refuse(mem, "GSP-RM: RMARGS and the queue headers disagree".into());
        }
        self.queues = Some(Queues { cmdq: args.cmdq_dma, cmdq_slots, msgq: args.msgq_dma, msgq_slots, rx: Reassembler::default(), tx_seq: 0 });

        let script = encode_sequencer(&[
            (GSP_SEQ_BUF_OPCODE_REG_WRITE, &[NV_PGC6_BSI_SECURE_SCRATCH_14, MOCK_SEQ_SENTINEL]),
            (GSP_SEQ_BUF_OPCODE_REG_MODIFY, &[NV_PGC6_BSI_SECURE_SCRATCH_14, 0x0000_FFFF, 0x0000_0B0B]),
            (GSP_SEQ_BUF_OPCODE_REG_POLL, &[NV_PGC6_AON_SECURE_SCRATCH_GROUP_05, 1, 1, 1000, 0]),
            (GSP_SEQ_BUF_OPCODE_DELAY_US, &[10]),
            (GSP_SEQ_BUF_OPCODE_REG_STORE, &[NV_PGC6_BSI_SECURE_SCRATCH_14, 0]),
            (GSP_SEQ_BUF_OPCODE_CORE_RESUME, &[]),
        ]);
        self.regs.remove(&NV_PGC6_BSI_SECURE_SCRATCH_14);
        self.gsp = Gsp::WaitResume;
        self.log(mem, true, "GSP-RM: asking the CPU to run the boot sequencer");
        self.post(mem, irq, NV_VGPU_MSG_EVENT_GSP_RUN_CPU_SEQUENCER, NV_OK, &script);
    }

    fn gsp_resume(&mut self, mem: &dyn MockMem, irq: &dyn MockIrq) {
        let (mbox, scratch) = (self.regs.get(&NV_PGSP_FALCON_MAILBOX0).copied(), self.regs.get(&NV_PGC6_BSI_SECURE_SCRATCH_14).copied());
        if mbox != Some(MOCK_SEQ_RESULT) || scratch != Some(MOCK_SEQ_RESULT) {
            return self.refuse(mem, format!("GSP-RM: the sequencer's results are wrong (MAILBOX0 {mbox:x?}, scratch {scratch:x?})"));
        }
        self.gsp = Gsp::Running;
        self.log(mem, true, "GSP-RM: sequencer done, init done");
        self.post(mem, irq, NV_VGPU_MSG_EVENT_GSP_INIT_DONE, NV_OK, &[]);
    }

    /// Puts an RPC (a reply or an event) on the message queue and raises MSI-X entry 0.
    fn post(&mut self, mem: &dyn MockMem, irq: &dyn MockIrq, function: u32, result: u32, payload: &[u8]) {
        let bus_master = self.bus_master();
        let Some(q) = self.queues.as_mut() else { return };
        let ring = SysRing { mem, base: q.msgq };
        let elements = split_rpc(q.tx_seq, function, result, payload);
        for e in &elements {
            if !bus_master || !ring_push(&ring, q.msgq_slots, e) {
                self.stats.dropped_msgs += 1;
                self.last_error = Some("the message queue is full".into());
                return;
            }
            q.tx_seq = q.tx_seq.wrapping_add(1);
        }
        self.fire(IRQ_ENTRY_GSP, irq);
    }

    fn serve_rpcs(&mut self, mem: &dyn MockMem, irq: &dyn MockIrq) {
        if self.gsp != Gsp::Running || !self.bus_master() {
            return;
        }
        loop {
            let Some(q) = self.queues.as_mut() else { return };
            let ring = SysRing { mem, base: q.cmdq };
            let rpc = match ring_pop(&ring, q.cmdq_slots).and_then(|e| e.map(|e| decode_element(&e).and_then(|d| q.rx.feed(d))).transpose()) {
                Ok(None) => return,
                Ok(Some(None)) => continue,
                Ok(Some(Some(rpc))) => rpc,
                Err(e) => return self.refuse(mem, format!("GSP-RM: a bad command element: {e}")),
            };
            self.stats.rpcs += 1;
            let (function, _, payload) = rpc;
            let (status, reply) = self.rpc(mem, function, &payload);
            self.post(mem, irq, function, status, &reply);
        }
    }

    fn rpc(&mut self, mem: &dyn MockMem, function: u32, p: &[u8]) -> (u32, Vec<u8>) {
        match function {
            NV_VGPU_MSG_FUNCTION_NOP => (NV_OK, Vec::new()),
            NV_VGPU_MSG_FUNCTION_ALLOC_ROOT if p.len() >= 4 => {
                let h = le32(p, 0);
                if h == 0 || self.objects.contains_key(&h) {
                    return (NV_ERR_INVALID_OBJECT_HANDLE, p.to_vec());
                }
                self.objects.insert(h, RmObject { parent: 0, class: NV01_ROOT });
                (NV_OK, p.to_vec())
            }
            NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC if p.len() >= 44 => {
                let n = le32(p, 20) as usize;
                let Some(params) = p.get(44..44 + n) else { return (NV_ERR_INVALID_ARGUMENT, p.to_vec()) };
                let (status, out) = self.rm_alloc(mem, le32(p, 0), le32(p, 4), le32(p, 8), le32(p, 12), params);
                let out = out.unwrap_or_else(|| params.to_vec());
                let mut r = p[..44].to_vec();
                r[16..20].copy_from_slice(&status.to_le_bytes());
                r[20..24].copy_from_slice(&(out.len() as u32).to_le_bytes());
                r.extend_from_slice(&out);
                (NV_OK, r)
            }
            NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL if p.len() >= 24 => {
                let n = le32(p, 16) as usize;
                let Some(params) = p.get(24..24 + n) else { return (NV_ERR_INVALID_ARGUMENT, p.to_vec()) };
                let (status, out) = self.rm_control(mem, le32(p, 0), le32(p, 4), le32(p, 8), params);
                let out = out.unwrap_or_else(|| params.to_vec());
                let mut r = p[..24].to_vec();
                r[12..16].copy_from_slice(&status.to_le_bytes());
                r[16..20].copy_from_slice(&(out.len() as u32).to_le_bytes());
                r.extend_from_slice(&out);
                (NV_OK, r)
            }
            NV_VGPU_MSG_FUNCTION_FREE if p.len() >= 16 => {
                let status = self.rm_free(le32(p, 0), le32(p, 8));
                let mut r = p[..16].to_vec();
                r[12..16].copy_from_slice(&status.to_le_bytes());
                (NV_OK, r)
            }
            NV_VGPU_MSG_FUNCTION_GET_GSP_STATIC_INFO => {
                let info = GspStaticInfo { fb_size: self.config.vram_size, sm_count: self.config.sm_count, cc_major: 12, cc_minor: 0, usermode_offset: NV_USERMODE_BASE };
                (NV_OK, info.to_bytes())
            }
            NV_VGPU_MSG_FUNCTION_UNLOADING_GUEST_DRIVER => {
                self.stats.unloads += 1;
                (NV_OK, Vec::new())
            }
            _ => (NV_ERR_NOT_SUPPORTED, Vec::new()),
        }
    }

    fn class_of(&self, h: u32) -> Option<u32> {
        self.objects.get(&h).map(|o| o.class)
    }

    /// The classes this GPU lists.
    pub const CLASSES: [u32; 24] = [
        NV01_ROOT,
        NV01_MEMORY_LOCAL_USER,
        NV01_DEVICE_0,
        NV20_SUBDEVICE_0,
        FERMI_VASPACE_A,
        BLACKWELL_CHANNEL_GPFIFO_A,
        BLACKWELL_COMPUTE_A,
        BLACKWELL_COMPUTE_B,
        BLACKWELL_DMA_COPY_A,
        BLACKWELL_DMA_COPY_B,
        BLACKWELL_USERMODE_A,
        VOLTA_USERMODE_A,
        HOPPER_USERMODE_A,
        AMPERE_DMA_COPY_B,
        BLACKWELL_A,
        BLACKWELL_B,
        NV_CBB7_VIDEO_ENCODER,
        NV04_DISPLAY_COMMON, NV01_EVENT, NVCC70_DISPLAY, NVCC73_DISP_CAPABILITIES,
        NVCC7D_CORE_CHANNEL_DMA, NVCC7E_WINDOW_CHANNEL_DMA, NVCC7B_WINDOW_IMM_CHANNEL_DMA,
    ];

    fn rm_alloc(&mut self, mem: &dyn MockMem, client: u32, parent: u32, h: u32, class: u32, params: &[u8]) -> (u32, Option<Vec<u8>>) {
        if self.class_of(client) != Some(NV01_ROOT) || h == 0 || self.objects.contains_key(&h) {
            return (NV_ERR_INVALID_OBJECT_HANDLE, None);
        }
        let Some(parent_class) = self.class_of(parent) else { return (NV_ERR_INVALID_OBJECT_HANDLE, None) };
        if !self.classes.contains(&class) {
            return (NV_ERR_INVALID_CLASS, None);
        }
        let under_channel = parent_class == BLACKWELL_CHANNEL_GPFIFO_A;
        let mut out = None;
        let ok_parent = match class {
            NV01_DEVICE_0 => parent_class == NV01_ROOT,
            NV20_SUBDEVICE_0 | FERMI_VASPACE_A => parent_class == NV01_DEVICE_0,
            NV01_MEMORY_LOCAL_USER => {
                if parent_class != NV01_DEVICE_0 || params.len() < 16 {
                    return (NV_ERR_INVALID_ARGUMENT, None);
                }
                let (size, align) = (le64(params, 0), le64(params, 8).max(4096));
                let at = self.vram_next.next_multiple_of(align);
                if !align.is_power_of_two() || at.checked_add(size).is_none_or(|end| end > self.config.vram_size) {
                    return (NV_ERR_NO_MEMORY, None);
                }
                self.vram_next = at + size;
                let mut r = Vec::new();
                put64(&mut r, at);
                put64(&mut r, size);
                out = Some(r);
                true
            }
            BLACKWELL_CHANNEL_GPFIFO_A => {
                if parent_class != NV01_DEVICE_0 || params.len() < 40 {
                    return (NV_ERR_INVALID_STATE, None);
                }
                // The lowest free channel id: the first channel is still channel 0.
                let Some(chid) = (0..MOCK_MAX_CHANNELS as u32).find(|&id| !self.channels.values().any(|c| c.chid == id)) else {
                    return (NV_ERR_INVALID_STATE, None);
                };
                let vas_handle = le32(params, 0);
                if self.class_of(vas_handle) != Some(FERMI_VASPACE_A) || le32(params, 16) == 0 || le32(params, 32) != GmmuAperture::SysMemCoherent as u32 {
                    return (NV_ERR_INVALID_ARGUMENT, None);
                }
                let userd = le64(params, 24);
                if sys_u32(mem, userd + USERD_GP_PUT as u64).is_none() {
                    return (NV_ERR_INVALID_ARGUMENT, None);
                }
                self.channels.insert(h, MockChannel {
                    handle: h,
                    vas_handle,
                    chid,
                    token: 0,
                    gpfifo_va: le64(params, 8),
                    entries: le32(params, 16),
                    userd,
                    gp_get: 0,
                    subch: [0; 8],
                    dead: false,
                    sem_addr: 0,
                    sem_payload: 0,
                    pcas_a: 0,
                    texture_header_version: 0,
                    texture_pools: [[None; 3]; 2],
                    ce: CeRegs::default(),
                });
                out = Some(chid.to_le_bytes().to_vec());
                true
            }
            BLACKWELL_COMPUTE_A | BLACKWELL_COMPUTE_B | BLACKWELL_DMA_COPY_A | BLACKWELL_DMA_COPY_B | AMPERE_DMA_COPY_B => under_channel,
            // One 3D object a channel: subchannel 0 holds one class.
            BLACKWELL_A | BLACKWELL_B => under_channel && !self.objects.values().any(|o| o.parent == parent && THREED_CLASSES.contains(&o.class)),
            // One NVENC object a channel: subchannel 5 holds the hardware video encoder.
            NV_C4B7_VIDEO_ENCODER | NV_C7B7_VIDEO_ENCODER | NV_C9B7_VIDEO_ENCODER | NV_CBB7_VIDEO_ENCODER => {
                under_channel && !self.objects.values().any(|o| o.parent == parent && NVENC_CLASSES.contains(&o.class))
            }
            VOLTA_USERMODE_A | HOPPER_USERMODE_A | BLACKWELL_USERMODE_A => parent_class == NV01_DEVICE_0,
            c if crate::mock_disp::is_disp_class(c) => match self.display().map(|mut d| d.rm_alloc(mem, h, parent_class, c, params)) {
                Some(Ok(reply)) => {
                    out = reply;
                    true
                }
                Some(Err(status)) => return (status, None),
                None => false,
            },
            _ => false,
        };
        if !ok_parent {
            return (NV_ERR_INVALID_ARGUMENT, None);
        }
        self.objects.insert(h, RmObject { parent, class });
        if class == FERMI_VASPACE_A {
            self.vaspaces.insert(h, None);
        }
        (NV_OK, out)
    }

    fn rm_control(&mut self, mem: &dyn MockMem, client: u32, h: u32, cmd: u32, params: &[u8]) -> (u32, Option<Vec<u8>>) {
        if self.class_of(client) != Some(NV01_ROOT) {
            return (NV_ERR_INVALID_OBJECT_HANDLE, None);
        }
        let class = self.class_of(h);
        match cmd {
            NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 if class == Some(NV01_DEVICE_0) => {
                let mut r = Vec::new();
                put32(&mut r, self.classes.len() as u32);
                for &c in &self.classes {
                    put32(&mut r, c);
                }
                r.resize(4 + 4 * NV0080_CTRL_GPU_CLASSLIST_MAX_SIZE, 0);
                (NV_OK, Some(r))
            }
            NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY if class == Some(NV01_DEVICE_0) && params.len() >= 24 => {
                let (pdb, h_vas, aperture) = (le64(params, 0), le32(params, 16), le32(params, 20));
                if self.class_of(h_vas) != Some(FERMI_VASPACE_A) || aperture != GmmuAperture::SysMemCoherent as u32 || pdb % 4096 != 0 || sys_u64(mem, pdb).is_none() {
                    return (NV_ERR_INVALID_ARGUMENT, None);
                }
                if let Some(Some(old)) = self.vaspaces.insert(h_vas, Some(pdb)) {
                    self.purge_tlb(old);
                }
                self.purge_tlb(pdb);
                (NV_OK, None)
            }
            NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN => match self.channels.get_mut(&h) {
                Some(c) => {
                    c.token = 0x0100 | c.chid;
                    (NV_OK, Some(c.token.to_le_bytes().to_vec()))
                }
                _ => (NV_ERR_INVALID_OBJECT_HANDLE, None),
            },
            cmd if (cmd >> 16) == NV04_DISPLAY_COMMON && self.disp.is_some() => self.display().map_or((NV_ERR_NOT_SUPPORTED, None), |mut d| d.rm_control(class, cmd, params)),
            _ => (NV_ERR_NOT_SUPPORTED, None),
        }
    }

    fn rm_free(&mut self, client: u32, h: u32) -> u32 {
        if self.class_of(client) != Some(NV01_ROOT) && h != client {
            return NV_ERR_INVALID_OBJECT_HANDLE;
        }
        if !self.objects.contains_key(&h) {
            return NV_ERR_INVALID_OBJECT_HANDLE;
        }
        if self.objects.values().any(|o| o.parent == h) {
            return NV_ERR_INVALID_STATE; // children first
        }
        if self.channels.values().any(|c| c.vas_handle == h) {
            return NV_ERR_INVALID_STATE; // an address space a live channel runs on
        }
        let o = self.objects.remove(&h).unwrap();
        if crate::mock_disp::is_disp_class(o.class) {
            if let Some(mut d) = self.display() { d.sync(&|handle| self.objects.contains_key(&handle)); }
        }
        self.channels.remove(&h);
        if THREED_CLASSES.contains(&o.class) {
            // The channel's 3D object goes, and subchannel 0 holds nothing.
            self.threed.remove(&o.parent);
            if let Some(ch) = self.channels.get_mut(&o.parent) {
                ch.subch[SUBCH_3D as usize] = 0;
            }
        }
        if NVENC_CLASSES.contains(&o.class) {
            self.nvenc.remove(&o.parent);
            if let Some(ch) = self.channels.get_mut(&o.parent) {
                ch.subch[SUBCH_NVENC as usize] = 0;
            }
        }
        if o.class == FERMI_VASPACE_A {
            if let Some(Some(pdb)) = self.vaspaces.remove(&h) {
                self.purge_tlb(pdb);
            }
        }
        if !self.objects.values().any(|o| o.class == NV01_MEMORY_LOCAL_USER) {
            self.vram_next = MOCK_VRAM_RESERVED;
        }
        NV_OK
    }

    // --- GPU memory ---

    /// The 4 KiB piece of the translation of `va` in the address space of the channel whose
    /// work runs now: (aperture, address of the byte, writable). None outside a doorbell.
    fn xlate(&mut self, mem: &dyn MockMem, va: u64) -> Option<(GmmuAperture, u64, bool)> {
        let pdb = self.active_pdb?;
        let page = va >> 12;
        if let Some(&(ap, pa, w)) = self.tlb.get(&(pdb, page)) {
            return Some((ap, pa | (va & 0xFFF), w));
        }
        let (ap, pa, _, w) = gmmu_walk(pdb, va, |a| sys_u64(mem, a))?;
        self.tlb.insert((pdb, page), (ap, pa & !0xFFF, w));
        Some((ap, pa, w))
    }

    fn va_read(&mut self, mem: &dyn MockMem, va: u64, dst: &mut [u8]) -> Result<(), Fault> {
        let mut done = 0;
        while done < dst.len() {
            let at = va + done as u64;
            let n = (dst.len() - done).min(4096 - (at & 0xFFF) as usize);
            let (ap, pa, _) = self.xlate(mem, at).ok_or(Fault::Mmu(at))?;
            let ok = if ap == GmmuAperture::VidMem { mem.vram_read(pa, &mut dst[done..done + n]) } else { mem.sys_read(pa, &mut dst[done..done + n]) };
            if !ok {
                return Err(Fault::Mmu(at));
            }
            done += n;
        }
        Ok(())
    }

    fn va_write(&mut self, mem: &dyn MockMem, va: u64, src: &[u8]) -> Result<(), Fault> {
        let mut done = 0;
        while done < src.len() {
            let at = va + done as u64;
            let n = (src.len() - done).min(4096 - (at & 0xFFF) as usize);
            let (ap, pa, w) = self.xlate(mem, at).ok_or(Fault::Mmu(at))?;
            let ok = w && if ap == GmmuAperture::VidMem { mem.vram_write(pa, &src[done..done + n]) } else { mem.sys_write(pa, &src[done..done + n]) };
            if !ok {
                return Err(Fault::Mmu(at));
            }
            done += n;
        }
        Ok(())
    }

    // --- Channel work ---

    /// Runs the channel whose work-submit token is `token` up to its `GP_PUT`, every address
    /// through its own address space. A fault stops that channel alone (`RC_TRIGGERED` names
    /// its id); every other channel keeps running.
    fn doorbell(&mut self, token: u32, mem: &dyn MockMem, irq: &dyn MockIrq) {
        self.stats.doorbells += 1;
        let Some(mut ch) = self.channels.values().find(|c| c.token == token).copied() else {
            return self.refuse(mem, format!("a doorbell ({token:#x}) for no channel"));
        };
        if ch.dead || !self.bus_master() || self.gsp != Gsp::Running {
            return self.refuse(mem, format!("a doorbell for token {token:#x} the device does not take"));
        }
        let Some(pdb) = self.vaspaces.get(&ch.vas_handle).copied().flatten() else {
            return self.refuse(mem, format!("a doorbell for channel {} whose address space has no page directory", ch.chid));
        };
        let Some(gp_put) = sys_u32(mem, ch.userd + USERD_GP_PUT as u64) else { return };
        let gp_put = gp_put % ch.entries;
        self.active_pdb = Some(pdb);
        let mut fault = None;
        while ch.gp_get != gp_put {
            self.stats.gp_entries += 1;
            let r = self.run_gp_entry(mem, irq, &mut ch);
            ch.gp_get = (ch.gp_get + 1) % ch.entries;
            mem.sys_write(ch.userd + USERD_GP_GET as u64, &ch.gp_get.to_le_bytes());
            if let Err(f) = r {
                ch.dead = true;
                fault = Some(f);
                break;
            }
        }
        self.active_pdb = None;
        self.channels.insert(ch.handle, ch);
        if let Some(f) = fault {
            self.channel_fault(mem, irq, ch.chid, f);
        }
    }

    fn channel_fault(&mut self, mem: &dyn MockMem, irq: &dyn MockIrq, chid: u32, f: Fault) {
        let va = match &f {
            Fault::Mmu(va) => {
                self.stats.mmu_faults += 1;
                *va
            }
            Fault::Bad(_) => 0,
        };
        self.refuse(mem, format!("channel {chid} stopped: {f:?}"));
        let mut body = Vec::new();
        put32(&mut body, chid);
        put32(&mut body, 0);
        put64(&mut body, va);
        self.post(mem, irq, NV_VGPU_MSG_EVENT_RC_TRIGGERED, NV_OK, &body);
        self.fire(IRQ_ENTRY_FENCE, irq);
    }

    fn run_gp_entry(&mut self, mem: &dyn MockMem, irq: &dyn MockIrq, ch: &mut MockChannel) -> Result<(), Fault> {
        let mut e = [0u8; 8];
        self.va_read(mem, ch.gpfifo_va + 8 * u64::from(ch.gp_get), &mut e)?;
        let (va, dwords) = decode_gpfifo_entry(u64::from_le_bytes(e));
        let mut seg = vec![0u8; 4 * dwords as usize];
        self.va_read(mem, va, &mut seg)?;
        let words: Vec<u32> = seg.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        let methods = decode_methods(&words).map_err(|e| Fault::Bad(e.into()))?;
        for (subch, method, data) in methods {
            self.stats.methods += 1;
            self.method(mem, irq, ch, subch, method, data)?;
        }
        Ok(())
    }

    fn method(&mut self, mem: &dyn MockMem, irq: &dyn MockIrq, ch: &mut MockChannel, subch: u32, method: u32, data: u32) -> Result<(), Fault> {
        if method == NV_SET_OBJECT {
            let bound = self.objects.values().any(|o| o.parent == ch.handle && o.class == data);
            if !bound {
                return Err(Fault::Bad(format!("SET_OBJECT of class {data:#x}, not allocated on the channel")));
            }
            if matches!(data, BLACKWELL_COMPUTE_A | BLACKWELL_COMPUTE_B) {
                ch.texture_header_version = 0;
                ch.texture_pools = [[None; 3]; 2];
            }
            if THREED_CLASSES.contains(&data) {
                if subch != SUBCH_3D {
                    return Err(Fault::Bad(format!("SET_OBJECT of the 3D class {data:#x} on subchannel {subch}")));
                }
                // A fresh object: nothing the driver has not written since is defined.
                self.threed.insert(ch.handle, Mock3d::with_step_budget(self.config.step_budget));
            }
            if NVENC_CLASSES.contains(&data) {
                if subch != SUBCH_NVENC {
                    return Err(Fault::Bad(format!("SET_OBJECT of the NVENC class {data:#x} on subchannel {subch}")));
                }
                self.nvenc.insert(ch.handle, MockNvenc::new(data));
            }
            ch.subch[subch as usize] = data;
            return Ok(());
        }
        if method < 0x100 {
            return self.host_method(mem, irq, ch, method, data);
        }
        match ch.subch[subch as usize] {
            BLACKWELL_COMPUTE_A | BLACKWELL_COMPUTE_B => match method {
                0x07ac => ch.texture_header_version = data,
                0x1574..=0x157c => ch.texture_pools[0][((method - 0x1574) / 4) as usize] = Some(data),
                0x155c..=0x1564 => ch.texture_pools[1][((method - 0x155c) / 4) as usize] = Some(data),
                NVCEC0_SEND_PCAS_A => ch.pcas_a = u64::from(data) << 8,
                NVCEC0_SEND_SIGNALING_PCAS2_B if data & 0xF == PCAS_ACTION_INVALIDATE_COPY_SCHEDULE => self.launch(mem, ch)?,
                _ => {}
            },
            BLACKWELL_DMA_COPY_A | BLACKWELL_DMA_COPY_B | AMPERE_DMA_COPY_B => {
                let ce = &mut ch.ce;
                match method {
                    NVC9B5_SET_SEMAPHORE_A => ce.sem_addr = (ce.sem_addr & 0xFFFF_FFFF) | u64::from(data) << 32,
                    NVC9B5_SET_SEMAPHORE_B => ce.sem_addr = (ce.sem_addr & !0xFFFF_FFFF) | u64::from(data),
                    NVC9B5_SET_SEMAPHORE_PAYLOAD => ce.sem_payload = data,
                    NVC9B5_OFFSET_IN_UPPER => ce.off_in = (ce.off_in & 0xFFFF_FFFF) | u64::from(data) << 32,
                    NVC9B5_OFFSET_IN_LOWER => ce.off_in = (ce.off_in & !0xFFFF_FFFF) | u64::from(data),
                    NVC9B5_OFFSET_OUT_UPPER => ce.off_out = (ce.off_out & 0xFFFF_FFFF) | u64::from(data) << 32,
                    NVC9B5_OFFSET_OUT_LOWER => ce.off_out = (ce.off_out & !0xFFFF_FFFF) | u64::from(data),
                    NVC9B5_PITCH_IN => ce.pitch_in = data,
                    NVC9B5_PITCH_OUT => ce.pitch_out = data,
                    NVC9B5_LINE_LENGTH_IN => ce.line_len = data,
                    NVC9B5_LINE_COUNT => ce.line_count = data,
                    NVC9B5_SET_REMAP_CONST_A => ce.remap_a = data,
                    NVC9B5_SET_REMAP_CONST_B => ce.remap_b = data,
                    NVC9B5_SET_REMAP_COMPONENTS => ce.remap_comp = data,
                    NVCAB5_SET_SRC_BLOCK_SIZE => ce.src.size = data,
                    NVCAB5_SET_SRC_WIDTH => ce.src.width = data,
                    NVCAB5_SET_SRC_HEIGHT => ce.src.height = data,
                    NVCAB5_SRC_ORIGIN_X => ce.src.x = data,
                    NVCAB5_SRC_ORIGIN_Y => ce.src.y = data,
                    NVCAB5_SET_DST_BLOCK_SIZE => ce.dst.size = data,
                    NVCAB5_SET_DST_WIDTH => ce.dst.width = data,
                    NVCAB5_SET_DST_HEIGHT => ce.dst.height = data,
                    NVCAB5_DST_ORIGIN_X => ce.dst.x = data,
                    NVCAB5_DST_ORIGIN_Y => ce.dst.y = data,
                    NVC9B5_LAUNCH_DMA => {
                        let regs = *ce;
                        self.ce_launch(mem, irq, regs, data)?;
                    }
                    _ => {}
                }
            }
            BLACKWELL_A | BLACKWELL_B => {
                self.stats.methods_3d += 1;
                // The object leaves the table while it runs, so it can reach GPU memory
                // through this device.
                let Some(mut obj) = self.threed.remove(&ch.handle) else {
                    return Err(Fault::Bad(format!("3D method {method:#x} on a channel without its 3D object")));
                };
                let r = obj.method(method, data, &mut ChannelMem { hw: self, mem, compute: None });
                self.threed.insert(ch.handle, obj);
                let done = r?;
                self.stats.clears_3d += u32::from(done.cleared);
                self.stats.texels_3d += done.texels;
                self.stats.draws_3d += done.draws;
                self.stats.fragments_3d += done.fragments;
                self.stats.sass_insts += done.sass_insts;
            }
            NV_C4B7_VIDEO_ENCODER | NV_C7B7_VIDEO_ENCODER | NV_C9B7_VIDEO_ENCODER | NV_CBB7_VIDEO_ENCODER => {
                self.stats.nvenc_methods += 1;
                let Some(mut obj) = self.nvenc.remove(&ch.handle) else {
                    return Err(Fault::Bad(format!("NVENC method {method:#x} on a channel without its NVENC object")));
                };
                let r = obj.method(method, data, &mut ChannelMem { hw: self, mem, compute: None });
                self.nvenc.insert(ch.handle, obj);
                if r? {
                    self.stats.nvenc_frames += 1;
                }
            }
            0 => return Err(Fault::Bad(format!("method {method:#x} on unbound subchannel {subch}"))),
            _ => {}
        }
        Ok(())
    }

    fn host_method(&mut self, mem: &dyn MockMem, irq: &dyn MockIrq, ch: &mut MockChannel, method: u32, data: u32) -> Result<(), Fault> {
        match method {
            NVC96F_SEM_ADDR_LO => ch.sem_addr = (ch.sem_addr & !0xFFFF_FFFF) | u64::from(data),
            NVC96F_SEM_ADDR_HI => ch.sem_addr = (ch.sem_addr & 0xFFFF_FFFF) | u64::from(data & 0x1_FFFF) << 32,
            NVC96F_SEM_PAYLOAD_LO => ch.sem_payload = (ch.sem_payload & !0xFFFF_FFFF) | u64::from(data),
            NVC96F_SEM_PAYLOAD_HI => ch.sem_payload = (ch.sem_payload & 0xFFFF_FFFF) | u64::from(data) << 32,
            NVC96F_SEM_EXECUTE => {
                let wide = data & SEM_EXECUTE_PAYLOAD_SIZE_64BIT != 0;
                match data & 7 {
                    SEM_EXECUTE_OPERATION_RELEASE => {
                        // Everything before ran to completion inside the doorbell: WFI holds.
                        let bytes = ch.sem_payload.to_le_bytes();
                        self.va_write(mem, ch.sem_addr, if wide { &bytes } else { &bytes[..4] })?;
                    }
                    SEM_EXECUTE_OPERATION_ACQUIRE | SEM_EXECUTE_OPERATION_ACQ_STRICT_GEQ => {
                        let mut b = [0u8; 8];
                        self.va_read(mem, ch.sem_addr, if wide { &mut b } else { &mut b[..4] })?;
                        let v = u64::from_le_bytes(b);
                        let met = if data & 7 == SEM_EXECUTE_OPERATION_ACQUIRE { v == ch.sem_payload } else { v >= ch.sem_payload };
                        if !met {
                            // Nothing else runs on this device while the channel waits.
                            return Err(Fault::Bad(format!("a semaphore acquire of {:#x} that can never be met ({v:#x})", ch.sem_payload)));
                        }
                    }
                    op => return Err(Fault::Bad(format!("semaphore operation {op}"))),
                }
            }
            NVC96F_NON_STALL_INTERRUPT => self.fire(IRQ_ENTRY_FENCE, irq),
            _ => {}
        }
        Ok(())
    }

    fn ce_launch(&mut self, mem: &dyn MockMem, irq: &dyn MockIrq, ce: CeRegs, flags: u32) -> Result<(), Fault> {
        self.stats.ce_launches += 1;
        if flags & (LAUNCH_DMA_SRC_PHYSICAL | LAUNCH_DMA_DST_PHYSICAL) != 0 {
            return Err(Fault::Bad("a physical copy-engine address".into()));
        }
        if flags & 3 != LAUNCH_DMA_TRANSFER_NONE {
            let lines = if flags & LAUNCH_DMA_MULTI_LINE != 0 { ce.line_count.max(1) } else { 1 };
            for line in 0..u64::from(lines) {
                let (src, dst) = (ce.off_in + line * u64::from(ce.pitch_in), ce.off_out + line * u64::from(ce.pitch_out));
                if flags & LAUNCH_DMA_REMAP != 0 {
                    let size = ((ce.remap_comp >> 16) & 3) as usize + 1;
                    let value = match ce.remap_comp & 7 {
                        REMAP_DST_X_CONST_A => ce.remap_a,
                        5 => ce.remap_b,
                        c => return Err(Fault::Bad(format!("remap source {c}"))),
                    };
                    let one = &value.to_le_bytes()[..size];
                    let fill: Vec<u8> = one.iter().copied().cycle().take(size * ce.line_len as usize).collect();
                    self.va_write(mem, dst, &fill)?;
                    self.stats.ce_bytes += fill.len() as u64;
                } else {
                    let mut done = 0u64;
                    let len = u64::from(ce.line_len);
                    let mut buf = vec![0u8; len.min(1 << 16) as usize];
                    while done < len {
                        let mut n = (len - done).min(buf.len() as u64) as usize;
                        let mut address = |flag, pitch, base: u64, block: CeBlock| {
                            if flags & flag != 0 { return Ok(pitch + done) }
                            let (off, run) = block.run(line as u32, done as u32)?;
                            n = n.min(run);
                            base.checked_add(off).ok_or_else(|| Fault::Bad("DMA address overflow".into()))
                        };
                        let from = address(LAUNCH_DMA_SRC_PITCH, src, ce.off_in, ce.src)?;
                        let to = address(LAUNCH_DMA_DST_PITCH, dst, ce.off_out, ce.dst)?;
                        self.va_read(mem, from, &mut buf[..n])?;
                        self.va_write(mem, to, &buf[..n])?;
                        done += n as u64;
                    }
                    self.stats.ce_bytes += len;
                }
            }
        }
        match flags & (3 << 3) {
            0 => {}
            LAUNCH_DMA_SEMAPHORE_RELEASE_ONE_WORD => self.va_write(mem, ce.sem_addr, &ce.sem_payload.to_le_bytes())?,
            _ => {
                let mut b = [0u8; 16];
                b[..4].copy_from_slice(&ce.sem_payload.to_le_bytes());
                self.va_write(mem, ce.sem_addr, &b)?;
            }
        }
        if flags & (3 << 5) != 0 {
            self.fire(IRQ_ENTRY_FENCE, irq);
        }
        Ok(())
    }

    // --- Compute ---

    fn launch(&mut self, mem: &dyn MockMem, ch: &MockChannel) -> Result<(), Fault> {
        let qmd_va = ch.pcas_a;
        self.stats.launches += 1;
        let mut raw = [0u8; 256];
        self.va_read(mem, qmd_va, &mut raw)?;
        let q = QmdV5::from_bytes(&raw);
        let raster = [q.get(CTA_RASTER_WIDTH), q.get(CTA_RASTER_HEIGHT), q.get(CTA_RASTER_DEPTH)].map(|v| v as u32);
        let wg = [q.get(CTA_THREAD_DIMENSION0), q.get(CTA_THREAD_DIMENSION1), q.get(CTA_THREAD_DIMENSION2)].map(|v| v as u32);
        let regs = q.get(REGISTER_COUNT_V) as u32;
        let (cb_va, cb_size) = q.constant_buffer(0);
        if q.get(QMD_MAJOR_VERSION) != QMD_MAJOR_V5 || q.get(QMD_TYPE) != QMD_TYPE_GRID_CTA {
            return Err(Fault::Bad(format!("QMD at {qmd_va:#x} is not a QMDV05 grid")));
        }
        if raster.contains(&0) || wg.contains(&0) || wg.iter().map(|&w| u64::from(w)).product::<u64>() > 1024 || regs == 0 || regs > 255 {
            return Err(Fault::Bad(format!("QMD grid {raster:?}, CTA {wg:?}, {regs} registers")));
        }
        if q.get(CONSTANT_BUFFER_VALID) & 1 == 0 || cb_size < 0x380 {
            return Err(Fault::Bad("QMD constant bank 0 missing or smaller than its ABI".into()));
        }
        let mut cbuf0 = vec![0u8; cb_size as usize];
        self.va_read(mem, cb_va, &mut cbuf0)?;
        let shared = q.get(SHARED_MEMORY_SIZE) as usize;
        let mut sm = Sm { prog: q.program_address(), cbuf0, decoded: HashMap::new(), steps: 0, budget: self.config.step_budget, regs: regs as usize };
        // The compute class has separate pool registers but shares the 3D
        // class's sampler, TIC/TSC formats and addressing rules.
        let mut env = ChannelMem { hw: self, mem, compute: None };
        let mut cache = Textures::new();
        let mut sampler;
        if ch.texture_header_version == 1 {
            sampler = Mock3d::new();
            for (method, words) in [0x1574, 0x155c].into_iter().zip(ch.texture_pools) {
                for (i, data) in words.into_iter().enumerate() {
                    if let Some(data) = data { sampler.method(method + i as u32 * 4, data, &mut env)?; }
                }
            }
            env.compute = Some((&sampler, &mut cache));
        }
        for z in 0..raster[2] {
            for y in 0..raster[1] {
                for x in 0..raster[0] {
                    run_cta(&mut env, &mut sm, [x, y, z], wg, shared)?;
                    env.hw.stats.ctas += 1;
                }
            }
        }
        self.stats.threads += raster.iter().chain(&wg).map(|&v| u64::from(v)).product::<u64>();
        if let Some((addr, payload, wide)) = q.release0() {
            let b = payload.to_le_bytes();
            self.va_write(mem, addr, if wide { &b } else { &b[..4] })?;
        }
        Ok(())
    }

}

// --- The SM: one interpreter for compute kernels and draw stages ---

/// What a draw-stage instruction asks of a program that is not one.
fn no_stage<T>(what: &str) -> Result<T, Fault> {
    Err(Fault::Bad(format!("{what}: a draw-stage instruction, and this program runs as a compute kernel")))
}

/// The level of detail a sample names: a level, or the coordinates' steps to the next pixel
/// right (`dx`) and down (`dy`), which the sampler turns into one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TexLevel {
    Lod(f32),
    Grad { dx: [f32; 2], dy: [f32; 2] },
}

/// What a running program reaches beyond its own registers: GPU memory, and for a draw stage
/// its attributes, its textures and its pixel. A compute kernel has no stage, so the stage
/// half refuses unless an implementation says otherwise.
pub(crate) trait Exec {
    fn read(&mut self, va: u64, dst: &mut [u8]) -> Result<(), Fault>;
    fn write(&mut self, va: u64, src: &[u8]) -> Result<(), Fault>;
    /// One instruction was fetched, for the device's counter.
    fn ran(&mut self);
    /// The program's threads are the four lanes of a 2x2 pixel quad (`run_quad`).
    fn quad(&self) -> bool {
        false
    }
    /// `ALD`: input attribute word `addr` of the vertex `lane` runs.
    fn attr_load(&mut self, _lane: u32, _addr: u16) -> Result<u32, Fault> {
        no_stage("ALD")
    }
    /// `AST`: output attribute word `addr`.
    fn attr_store(&mut self, _lane: u32, _addr: u16, _value: u32) -> Result<(), Fault> {
        no_stage("AST")
    }
    /// `IPA`: fragment input word `addr` at the pixel `lane` runs.
    fn interpolate(&mut self, _lane: u32, _addr: u16, _mode: IpaMode) -> Result<u32, Fault> {
        no_stage("IPA")
    }
    /// `TEX`/`TXD`: the texel (four f32) of the texture and sampler `handle` names at `uv`;
    /// `reference` is a depth comparison's.
    fn sample(&mut self, _handle: u32, _uv: [f32; 2], _level: TexLevel, _reference: Option<f32>) -> Result<[u32; 4], Fault> {
        no_stage("TEX")
    }
    /// `KILL`: the fragment `lane` runs is discarded.
    fn kill(&mut self, _lane: u32) -> Result<(), Fault> {
        no_stage("KILL")
    }
}

fn run_cta(env: &mut dyn Exec, sm: &mut Sm, cta: [u32; 3], wg: [u32; 3], shared_bytes: usize) -> Result<(), Fault> {
    let mut shared = vec![0u8; shared_bytes];
    let mut threads: Vec<Thread> = (0..wg[2])
        .flat_map(|z| (0..wg[1]).flat_map(move |y| (0..wg[0]).map(move |x| [x, y, z])))
        .enumerate()
        .map(|(i, tid)| Thread { tid, ..Thread::new(sm.regs, (i % 32) as u32) })
        .collect();
    loop {
        for t in threads.iter_mut().filter(|t| t.state == TState::Run) {
            run_thread(env, sm, t, cta, &mut shared)?;
        }
        if threads.iter().all(|t| t.state == TState::Exit) {
            return Ok(());
        }
        // Everyone left is at the barrier: release it.
        for t in threads.iter_mut().filter(|t| t.state == TState::Bar) {
            t.state = TState::Run;
        }
    }
}

/// Runs the four lanes of a pixel quad (lane 0 the upper left pixel, 1 its right neighbour,
/// 2 and 3 the row below) to their exits. A lane stops at an instruction that reads its
/// neighbours (`SHFL`, a `TEX` that takes its level from the quad); when every lane has
/// stopped or left, the ones waiting at the lowest address take that instruction together,
/// each reading the others' registers as they stand.
pub(crate) fn run_quad(env: &mut dyn Exec, sm: &mut Sm, lanes: &mut [Thread; 4]) -> Result<(), Fault> {
    loop {
        for t in lanes.iter_mut().filter(|t| t.state == TState::Run) {
            run_thread(env, sm, t, [0; 3], &mut [])?;
        }
        if lanes.iter().any(|t| t.state == TState::Bar) {
            return Err(Fault::Bad("BAR.SYNC in a draw stage".into()));
        }
        let Some(pc) = lanes.iter().filter(|t| t.state == TState::Sync).map(|t| t.pc).min() else { return Ok(()) };
        let i = fetch(env, sm, pc)?.inst;
        let here: [bool; 4] = core::array::from_fn(|k| lanes[k].state == TState::Sync && lanes[k].pc == pc);
        match i.opc {
            Opc::Shfl { mode: ShflMode::Bfly, lane, clamp } => {
                let flip = match (lane, i.b) {
                    (Some(l), _) => u32::from(l),
                    (None, Src::Reg(_)) => return Err(Fault::Bad("SHFL in a draw stage with its lane in a register".into())),
                    (None, Src::Imm(v)) => v,
                    (None, Src::Zero) => 0,
                };
                if clamp != SHFL_QUAD_CLAMP || flip > 3 {
                    return Err(Fault::Bad(format!("SHFL.BFLY by {flip} lanes, clamp {clamp:#x}: not a shuffle inside a pixel quad")));
                }
                let values: [u32; 4] = core::array::from_fn(|k| lanes[k].reg(i.a));
                for k in (0..4).filter(|&k| here[k]) {
                    lanes[k].set(i.d, values[k ^ flip as usize]);
                    lanes[k].set_pred(i.pd, true);
                }
            }
            Opc::Tex { dim: TexDim::D2, lod: TexLod::Auto, shadow: false } => {
                let uv: [[f32; 2]; 4] = core::array::from_fn(|k| [lanes[k].reg(i.a), lanes[k].reg(i.a.map(|r| r + 1))].map(f32::from_bits));
                for k in (0..4).filter(|&k| here[k]) {
                    let step = |from: usize, to: usize| [uv[to][0] - uv[from][0], uv[to][1] - uv[from][1]];
                    let level = TexLevel::Grad { dx: step(k & 2, k | 1), dy: step(k & 1, k | 2) };
                    let handle = match i.b {
                        Src::Reg(r) => lanes[k].get(r),
                        _ => return Err(Fault::Bad("TEX without a handle register".into())),
                    };
                    let texel = env.sample(handle, uv[k], level, None)?;
                    for (c, v) in texel.into_iter().enumerate() {
                        lanes[k].set(i.d.map(|r| r + c as u8), v);
                    }
                }
            }
            o => return Err(Fault::Bad(format!("{o:?}: not modelled across a pixel quad"))),
        }
        for k in (0..4).filter(|&k| here[k]) {
            lanes[k].pc = pc + 16;
            lanes[k].state = TState::Run;
        }
    }
}

fn fetch(env: &mut dyn Exec, sm: &mut Sm, pc: u32) -> Result<disasm::Decoded, Fault> {
    if let Some(d) = sm.decoded.get(&pc) {
        return Ok(*d);
    }
    let mut w = [0u8; 16];
    env.read(sm.prog + u64::from(pc), &mut w)?;
    let d = disasm::decode(SassWord::from_bytes(&w), pc).map_err(Fault::Bad)?;
    // The register file is as large as the program said: an operand past it stops the channel.
    if usize::from(d.inst.reg_end()) > sm.regs {
        return Err(Fault::Bad(format!("the instruction at {pc:#x} names R{}, past the program's {} registers", d.inst.reg_end() - 1, sm.regs)));
    }
    sm.decoded.insert(pc, d);
    Ok(d)
}

/// Runs `t` until it exits, waits at a barrier, or (in a pixel quad) reaches an instruction
/// that reads its neighbours.
pub(crate) fn run_thread(env: &mut dyn Exec, sm: &mut Sm, t: &mut Thread, cta: [u32; 3], shared: &mut [u8]) -> Result<(), Fault> {
    loop {
        sm.steps += 1;
        if sm.steps > sm.budget {
            return Err(Fault::Bad("a runaway kernel (watchdog)".into()));
        }
        let d = fetch(env, sm, t.pc)?;
        env.ran();
        let i = d.inst;
        let next = t.pc + 16;
        if !t.pred(i.guard) {
            t.pc = next;
            continue;
        }
        let b = |t: &Thread| match i.b {
            Src::Reg(r) => t.get(r),
            Src::Zero => 0,
            Src::Imm(v) => v,
        };
        let a = t.reg(i.a);
        let c = t.reg(i.c);
        let fa = f32::from_bits(a);
        let fb = f32::from_bits(b(t));
        match i.opc {
            Opc::IAdd3 => t.set(i.d, a.wrapping_add(b(t)).wrapping_add(c)),
            Opc::Idp4a { sign } => t.set(i.d, c.wrapping_add_signed(sign.dot(a, b(t)))),
            Opc::Prmt => {
                let bytes = u64::from(a) | (u64::from(c) << 32);
                let selectors = b(t);
                let out = core::array::from_fn(|k| {
                    let sel = selectors >> (k * 4);
                    let byte = (bytes >> ((sel & 7) * 8)) as u8;
                    if sel & 8 == 0 { byte } else { (byte as i8 >> 7) as u8 }
                });
                t.set(i.d, u32::from_le_bytes(out));
            }
            Opc::Popc => t.set(i.d, b(t).count_ones()),
            Opc::F2F16 { half } => t.set(i.d, makepad_os_nv_sass::lower::half_float((b(t) >> (16 * half as u32)) as u16).to_bits()),
            Opc::F2Fp { kind } => {
                let pack = if kind == makepad_os_nv_sass::isa::F16PackKind::F16x2 { makepad_os_nv_sass::lower::half_bits } else { makepad_shader::shader_ir::bf16_bits };
                t.set(i.d, (u32::from(pack(fa)) << 16) | u32::from(pack(fb)));
            }
            Opc::HMul2 => {
                use makepad_os_nv_sass::lower::{half_bits, half_float};
                let rhs = b(t);
                let mul = |shift: u32| u32::from(half_bits(half_float((a >> shift) as u16) * half_float((rhs >> shift) as u16)));
                t.set(i.d, mul(0) | (mul(16) << 16));
            }
            Opc::Mov => t.set(i.d, b(t)),
            Opc::S2R(sr) => {
                let v = match sr {
                    SpecialReg::LaneId => t.lane,
                    SpecialReg::TidX => t.tid[0],
                    SpecialReg::TidY => t.tid[1],
                    SpecialReg::TidZ => t.tid[2],
                    SpecialReg::CtaIdX => cta[0],
                    SpecialReg::CtaIdY => cta[1],
                    SpecialReg::CtaIdZ => cta[2],
                    SpecialReg::LtMask => (1u32 << t.lane) - 1,
                    SpecialReg::CgaCtaId => 0,
                };
                t.set(i.d, v)
            }
            Opc::Ldc { offset, wide } => {
                let w = |o: usize| sm.cbuf0.get(o..o + 4).map_or(0, |s| u32::from_le_bytes(s.try_into().unwrap()));
                t.set(i.d, w(usize::from(offset)));
                if wide {
                    t.set(i.d.map(|r| r + 1), w(usize::from(offset) + 4));
                }
            }
            Opc::LdcuDesc { .. } | Opc::Bssy { .. } | Opc::Bsync { .. } | Opc::Nop => {}
            Opc::IAdd { neg_a, neg_b, wide } => {
                if wide {
                    let (x, y) = (t.pair(i.a), match i.b {
                        Src::Reg(r) => t.pair(Some(r)),
                        Src::Zero => 0,
                        Src::Imm(v) => v as i32 as i64 as u64,
                    });
                    let x = if neg_a { x.wrapping_neg() } else { x };
                    let y = if neg_b { y.wrapping_neg() } else { y };
                    t.set_pair(i.d, x.wrapping_add(y));
                } else {
                    let x = if neg_a { a.wrapping_neg() } else { a };
                    let y = if neg_b { b(t).wrapping_neg() } else { b(t) };
                    t.set(i.d, x.wrapping_add(y));
                }
            }
            Opc::IMad { .. } => t.set(i.d, a.wrapping_mul(b(t)).wrapping_add(c)),
            Opc::IMadWide { signed } => {
                let p = if signed { (i64::from(a as i32) * i64::from(b(t) as i32)) as u64 } else { u64::from(a) * u64::from(b(t)) };
                let c64 = t.pair(i.c);
                t.set_pair(i.d, p.wrapping_add(c64));
            }
            Opc::IMadHi { signed } => {
                let hi = if signed { ((i64::from(a as i32) * i64::from(b(t) as i32)) >> 32) as u32 } else { ((u64::from(a) * u64::from(b(t))) >> 32) as u32 };
                t.set(i.d, hi.wrapping_add(c));
            }
            Opc::Lop3 { lut } => {
                let (x, y, z) = (a, b(t), c);
                let mut r = 0u32;
                for k in 0..8 {
                    if lut >> k & 1 == 1 {
                        let pick = |bit: u32, v: u32| if k & bit != 0 { v } else { !v };
                        r |= pick(4, x) & pick(2, y) & pick(1, z);
                    }
                }
                t.set(i.d, r);
            }
            Opc::Shf(kind) => {
                let s = b(t);
                let v = match kind {
                    ShfKind::LeftU32 => a.checked_shl(s).unwrap_or(0),
                    ShfKind::RightU32 => c.checked_shr(s).unwrap_or(0),
                    ShfKind::RightS32 => ((c as i32) >> s.min(31)) as u32,
                };
                t.set(i.d, v)
            }
            Opc::IMnmx { signed, max } => {
                let (x, y) = (a, b(t));
                let lt = if signed { (x as i32) < (y as i32) } else { x < y };
                t.set(i.d, if lt != max { x } else { y })
            }
            Opc::Sel => t.set(i.d, if t.pred(i.ps) { a } else { b(t) }),
            Opc::FSel => t.set(i.d, if t.pred(i.ps) { a } else { b(t) }),
            Opc::ISetp { cmp, signed, logic } => {
                let (x, y) = (a, b(t));
                let ord = if signed { (x as i32).cmp(&(y as i32)) } else { x.cmp(&y) };
                let r = match cmp {
                    ICmp::Lt => ord.is_lt(),
                    ICmp::Eq => ord.is_eq(),
                    ICmp::Le => ord.is_le(),
                    ICmp::Gt => ord.is_gt(),
                    ICmp::Ne => ord.is_ne(),
                    ICmp::Ge => ord.is_ge(),
                };
                let v = combine(r, t.pred(i.ps), logic);
                t.set_pred(i.pd, v);
            }
            Opc::FSetp { cmp, logic, abs_a } => {
                let x = if abs_a { fa.abs() } else { fa };
                let v = combine(fcmp(cmp, x, fb), t.pred(i.ps), logic);
                t.set_pred(i.pd, v);
            }
            Opc::FAdd { neg_a, neg_b, abs_a } => {
                let x = if abs_a { fa.abs() } else { fa };
                let x = if neg_a { -x } else { x };
                let y = if neg_b { -fb } else { fb };
                t.set(i.d, (x + y).to_bits())
            }
            Opc::FMul { rz } => t.set(i.d, if rz { fmul_rz(fa, fb) } else { fa * fb }.to_bits()),
            Opc::FFma { neg } => {
                let x = if neg { -fa } else { fa };
                t.set(i.d, x.mul_add(fb, f32::from_bits(c)).to_bits())
            }
            Opc::FMnmx { max } => t.set(i.d, if max { fa.max(fb) } else { fa.min(fb) }.to_bits()),
            Opc::I2F { signed } => t.set(i.d, if signed { b(t) as i32 as f32 } else { b(t) as f32 }.to_bits()),
            Opc::F2I { signed, rnd } => {
                let r = round(fb, rnd);
                t.set(i.d, if signed { r as i32 as u32 } else { r as u32 })
            }
            Opc::Frnd(rnd) => t.set(i.d, round(fb, rnd).to_bits()),
            Opc::Mufu(f) => {
                let x = fb;
                let v = match f {
                    MufuFn::Cos => (x * core::f32::consts::TAU).cos(),
                    MufuFn::Sin => (x * core::f32::consts::TAU).sin(),
                    MufuFn::Ex2 => x.exp2(),
                    MufuFn::Lg2 => x.log2(),
                    MufuFn::Rcp => 1.0 / x,
                    MufuFn::Rsq => 1.0 / x.sqrt(),
                    MufuFn::Sqrt => x.sqrt(),
                    MufuFn::Tanh => x.tanh(),
                };
                t.set(i.d, v.to_bits())
            }
            Opc::Ldg { width, offset } => {
                let addr = t.pair(i.a).wrapping_add(offset as i64 as u64);
                let mut buf = [0u8; 16];
                let n = width.bytes() as usize;
                env.read(addr, &mut buf[..n])?;
                t.load(i.d, width, &buf);
            }
            Opc::Stg { width, offset } => {
                let addr = t.pair(i.a).wrapping_add(offset as i64 as u64);
                let buf = t.store_bytes(i.b, width);
                env.write(addr, &buf[..width.bytes() as usize])?;
            }
            Opc::Lds { width, offset } => {
                let at = (i64::from(a) + i64::from(offset)) as usize;
                let n = width.bytes() as usize;
                let s = shared.get(at..at + n).ok_or_else(|| Fault::Bad(format!("LDS at {at:#x} past {} bytes of shared memory", shared.len())))?;
                let mut buf = [0u8; 16];
                buf[..n].copy_from_slice(s);
                t.load(i.d, width, &buf);
            }
            Opc::Sts { width, offset } => {
                let at = (i64::from(a) + i64::from(offset)) as usize;
                let n = width.bytes() as usize;
                let buf = t.store_bytes(i.b, width);
                let len = shared.len();
                shared.get_mut(at..at + n).ok_or_else(|| Fault::Bad(format!("STS at {at:#x} past {len} bytes of shared memory")))?.copy_from_slice(&buf[..n]);
            }
            Opc::Ldgdepbar | Opc::Depbar { .. } | Opc::Warpsync { .. } => {}
            Opc::Ldgsts { width, mode, gm_off, sm_off, .. } => {
                let width = width.bytes() as usize;
                let addr = t.pair(i.a).wrapping_add_signed(i64::from(gm_off));
                let skip = addr as usize & (width - 1);
                let count = match mode {
                    LdgstsMode::Full => width,
                    LdgstsMode::ZFill if t.pred(i.ps) => width - skip,
                    _ => 0,
                };
                let at = b(t).wrapping_add_signed(sm_off) as usize;
                let dst = shared.get_mut(at..at + width).ok_or_else(|| Fault::Bad(format!("LDGSTS shared address {at:#x}")))?;
                if count != 0 {
                    let src = if mode == LdgstsMode::ZFill { addr - skip as u64 } else { addr };
                    env.read(src, &mut dst[..count])?;
                }
                dst[count..].fill(0);
            }
            Opc::Atomg { op, signed, offset } | Opc::Atoms { op, signed, offset } => {
                let global = matches!(i.opc, Opc::Atomg { .. });
                let addr = if global { t.pair(i.a).wrapping_add_signed(i64::from(offset)) } else { 0 };
                let at = a.wrapping_add_signed(offset) as usize;
                let mut buf = [0; 4];
                if global {
                    env.read(addr, &mut buf)?;
                } else {
                    buf.copy_from_slice(shared.get(at..at + 4).ok_or_else(|| Fault::Bad(format!("ATOMS shared address {at:#x}")))?);
                }
                let old = u32::from_le_bytes(buf);
                let x = b(t);
                let next = match op {
                    AtomOp::Add => old.wrapping_add(x),
                    AtomOp::FAdd => {
                        let ftz = |x: f32| if x.is_subnormal() { 0.0f32.copysign(x) } else { x };
                        ftz(ftz(f32::from_bits(old)) + ftz(f32::from_bits(x))).to_bits()
                    }
                    AtomOp::Min if signed => (old as i32).min(x as i32) as u32,
                    AtomOp::Max if signed => (old as i32).max(x as i32) as u32,
                    AtomOp::Min => old.min(x),
                    AtomOp::Max => old.max(x),
                    AtomOp::Exch => x,
                    AtomOp::Cas if x == old => t.reg(i.b.reg().map(|rb| rb + 1)),
                    AtomOp::Cas => old,
                };
                if global {
                    env.write(addr, &next.to_le_bytes())?;
                } else {
                    shared[at..at + 4].copy_from_slice(&next.to_le_bytes());
                }
                t.set(i.d, old);
            }
            Opc::Shfl { .. } | Opc::Tex { lod: TexLod::Auto | TexLod::Bias, .. } if env.quad() => {
                // The quad's lanes take this one together (`run_quad`).
                t.state = TState::Sync;
                return Ok(());
            }
            Opc::Ldsm { .. } | Opc::Hmma { .. } | Opc::Shfl { .. } | Opc::Vote => return Err(Fault::Bad(format!("{:?}: the mock runs threads one at a time, without warp lanes", i.opc))),
            Opc::Ald { offset, comps } => {
                for k in 0..comps {
                    let v = env.attr_load(t.lane, offset + 4 * u16::from(k))?;
                    t.set(i.d.map(|r| r + k), v);
                }
            }
            Opc::Ast { offset, comps } => {
                let Src::Reg(r) = i.b else { return Err(Fault::Bad("AST without a source register".into())) };
                for k in 0..comps {
                    env.attr_store(t.lane, offset + 4 * u16::from(k), t.get(r + k))?;
                }
            }
            Opc::Ipa { offset, mode } => {
                let v = env.interpolate(t.lane, offset, mode)?;
                t.set(i.d, v)
            }
            Opc::Kill => env.kill(t.lane)?,
            Opc::FSwzAdd { ops } => {
                if !env.quad() {
                    return no_stage("FSWZADD");
                }
                let (x, y) = (fa, f32::from_bits(c));
                let v = match ops[(t.lane & 3) as usize] {
                    SwzOp::Add => x + y,
                    SwzOp::SubLeft => x - y,
                    SwzOp::SubRight => y - x,
                    SwzOp::MoveLeft => x,
                };
                t.set(i.d, v.to_bits())
            }
            Opc::Tex { dim, lod, shadow } => {
                let Src::Reg(rb) = i.b else { return Err(Fault::Bad("TEX without a handle register".into())) };
                if dim != TexDim::D2 {
                    return Err(Fault::Bad(format!("TEX of a {dim:?} texture: 2D only")));
                }
                // After the handle: the level when the form takes one, then the reference.
                let level = match lod {
                    TexLod::Zero => TexLevel::Lod(0.0),
                    TexLod::Lod => TexLevel::Lod(f32::from_bits(t.get(rb + 1))),
                    TexLod::Auto | TexLod::Bias => return Err(Fault::Bad("TEX with its level from a pixel quad, outside one".into())),
                };
                let reference = shadow.then(|| f32::from_bits(t.get(rb + 1 + u8::from(lod == TexLod::Lod))));
                let uv = [a, t.reg(i.a.map(|r| r + 1))].map(f32::from_bits);
                let texel = env.sample(t.get(rb), uv, level, reference)?;
                for (k, v) in texel.into_iter().enumerate() {
                    t.set(i.d.map(|r| r + k as u8), v);
                }
            }
            Opc::Txd { dim } => {
                let (Some(ra), Src::Reg(rb)) = (i.a, i.b) else { return Err(Fault::Bad("TXD without its operand registers".into())) };
                if dim != TexDim::D2 {
                    return Err(Fault::Bad(format!("TXD of a {dim:?} texture: 2D only")));
                }
                let f = |r: u8| f32::from_bits(t.get(r));
                let level = TexLevel::Grad { dx: [f(rb), f(rb + 2)], dy: [f(rb + 1), f(rb + 3)] };
                let texel = env.sample(t.get(ra), [f(ra + 1), f(ra + 2)], level, None)?;
                for (k, v) in texel.into_iter().enumerate() {
                    t.set(i.d.map(|r| r + k as u8), v);
                }
            }
            Opc::BarSync => {
                t.pc = next;
                t.state = TState::Bar;
                return Ok(());
            }
            Opc::Bra { target } => {
                t.pc = target;
                continue;
            }
            Opc::Exit => {
                t.state = TState::Exit;
                return Ok(());
            }
        }
        t.pc = next;
    }
}

/// One program's code, constant bank 0 and decode cache: a compute launch's, or a draw
/// stage's for one draw.
pub(crate) struct Sm {
    pub(crate) prog: u64,
    pub(crate) cbuf0: Vec<u8>,
    pub(crate) decoded: HashMap<u32, disasm::Decoded>,
    pub(crate) steps: u64,
    /// The steps it may take (`MockConfig::step_budget`).
    pub(crate) budget: u64,
    pub(crate) regs: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TState {
    Run,
    Bar,
    /// At an instruction the lanes of a pixel quad take together.
    Sync,
    Exit,
}

pub(crate) struct Thread {
    r: Vec<u32>,
    p: [bool; 8],
    pc: u32,
    pub(crate) state: TState,
    tid: [u32; 3],
    lane: u32,
}

impl Thread {
    /// A thread at the program's first instruction, registers and predicates clear.
    pub(crate) fn new(regs: usize, lane: u32) -> Thread {
        Thread { r: vec![0; regs.max(1)], p: [false; 8], pc: 0, state: TState::Run, tid: [0; 3], lane }
    }
    pub(crate) fn get(&self, r: u8) -> u32 {
        self.r.get(usize::from(r)).copied().unwrap_or(0)
    }
    fn reg(&self, r: Option<u8>) -> u32 {
        r.map_or(0, |r| self.get(r))
    }
    fn pair(&self, r: Option<u8>) -> u64 {
        r.map_or(0, |r| u64::from(self.get(r)) | u64::from(self.get(r + 1)) << 32)
    }
    /// Writes a register of the file (`fetch` refused an instruction naming one past it).
    fn set(&mut self, d: Option<u8>, v: u32) {
        if let Some(r) = d.and_then(|d| self.r.get_mut(usize::from(d))) {
            *r = v;
        }
    }
    fn set_pair(&mut self, d: Option<u8>, v: u64) {
        self.set(d, v as u32);
        self.set(d.map(|r| r + 1), (v >> 32) as u32);
    }
    fn pred(&self, p: Option<(u8, bool)>) -> bool {
        match p {
            Some((p, neg)) => (p == PT || self.p[usize::from(p)]) != neg,
            None => true,
        }
    }
    fn set_pred(&mut self, p: Option<u8>, v: bool) {
        if let Some(p) = p.filter(|&p| p != PT) {
            self.p[usize::from(p)] = v;
        }
    }
    fn load(&mut self, d: Option<u8>, width: MemWidth, b: &[u8; 16]) {
        let w = |k: usize| u32::from_le_bytes(b[4 * k..4 * k + 4].try_into().unwrap());
        let v0 = match width {
            MemWidth::U8 => u32::from(b[0]),
            MemWidth::S8 => b[0] as i8 as i32 as u32,
            MemWidth::U16 => u32::from(u16::from_le_bytes([b[0], b[1]])),
            MemWidth::S16 => i16::from_le_bytes([b[0], b[1]]) as i32 as u32,
            _ => w(0),
        };
        self.set(d, v0);
        for k in 1..usize::from(width.regs()) {
            self.set(d.map(|r| r + k as u8), w(k));
        }
    }
    fn store_bytes(&self, b: Src<u8>, width: MemWidth) -> [u8; 16] {
        let mut out = [0u8; 16];
        if let Src::Reg(r) = b {
            for k in 0..usize::from(width.regs()) {
                out[4 * k..4 * k + 4].copy_from_slice(&self.get(r + k as u8).to_le_bytes());
            }
        }
        out
    }
}

fn combine(r: bool, ps: bool, logic: PredLogic) -> bool {
    match logic {
        PredLogic::And => r && ps,
        PredLogic::Or => r || ps,
        PredLogic::Xor => r != ps,
    }
}

fn fcmp(cmp: FCmp, x: f32, y: f32) -> bool {
    let un = x.is_nan() || y.is_nan();
    match cmp {
        FCmp::Lt => x < y,
        FCmp::Eq => x == y,
        FCmp::Le => x <= y,
        FCmp::Gt => x > y,
        FCmp::Ne => !un && x != y,
        FCmp::Ge => x >= y,
        FCmp::Num => !un,
        FCmp::Nan => un,
        FCmp::Ltu => un || x < y,
        FCmp::Equ => un || x == y,
        FCmp::Leu => un || x <= y,
        FCmp::Gtu => un || x > y,
        FCmp::Neu => un || x != y,
        FCmp::Geu => un || x >= y,
    }
}

fn round(x: f32, rnd: Round) -> f32 {
    match rnd {
        Round::Rn => x.round_ties_even(),
        Round::Floor => x.floor(),
        Round::Ceil => x.ceil(),
        Round::Trunc => x.trunc(),
    }
}

/// `a * b` rounded toward zero (the f64 product of two f32 is exact).
fn fmul_rz(a: f32, b: f32) -> f32 {
    let p = f64::from(a) * f64::from(b);
    let r = p as f32;
    if r.is_infinite() && p.is_finite() {
        return f32::MAX.copysign(r);
    }
    if f64::from(r).abs() > p.abs() {
        f32::from_bits(r.to_bits() - 1)
    } else {
        r
    }
}
