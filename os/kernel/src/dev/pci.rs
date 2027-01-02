//! PCI Express: the functions the ACPI MCFG's ECAM windows show, their BARs, and their
//! message-signalled interrupts. The kernel only finds, maps and routes; a driver (the NVIDIA
//! driver in the JIT image) programs its device through `KernelPalTable` v4.
//!
//! Every MSI-X / MSI message has a vector of `idt::VEC_MSIX_BASE..` and goes to an OsJit core:
//! the boot core, or for a NIC and for the queues of a multi-queue device a worker core
//! (`apic::STEERING`). A core that a Hard-RT thread claims gives its messages away first
//! (`evacuate_interrupts`), so a device interrupt never reaches a Hard-RT core. The handler
//! counts and wakes (`irq_seq_word`); the driver's thread does the work.
//!
//! INTx is not offered: routing a legacy pin needs the ACPI `_PRT`, which needs an AML
//! interpreter. A function with neither MSI-X nor MSI gets `Unsupported`.
//!
//! Functions are found by walking the bus tree: bus 0 of each ECAM window, then the bus behind
//! every bridge on it, and so on. Each function knows the bridge above it, and a memory BAR
//! the firmware gave no address, or one its bridge does not pass down, is flagged unassigned
//! and never mapped. A bridge's own registers are only read. A function the firmware left
//! asleep (D3hot) is woken the first time a driver takes it.

use crate::arch::x86_64::percpu::cpu;
use crate::arch::x86_64::idt::msix_slot;
pub use crate::arch::x86_64::idt::Affinity;
use crate::arch::x86_64::{acpi_reader, apic, idt, time};
use crate::mm::vmm;
use crate::sched::futex::futex_wake;
use crate::sched::mutex::{KMutex, KMutexGuard};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::BootInfo;
use makepad_os_core::acpi::{self, McfgInfo};
use makepad_os_core::hal::{HalError, PageFlags};
use makepad_os_core::pci::*;

pub(crate) mod passthrough;

// Share the passive sampler with the tested GB202 transport without linking the JIT driver.
#[cfg(feature = "gb202-fsp-probe")]
#[path = "../../../platforms/x86_64/nv/src/gsp_boot/gb202/fsp/cursors.rs"]
mod fsp_cursors;

#[cfg(feature = "gb202-fsp-probe")]
#[path = "gb202_resources.rs"]
mod gb202_resources;

// Keep the extra diagnostics off the live firmware framebuffer.
#[cfg(feature = "gb202-fsp-probe")]
macro_rules! gb202_note {
    ($($arg:tt)*) => { super::console::ring_only(&alloc::format!("[display] NVIDIA {}\n", format_args!($($arg)*))) };
}

/// Device interrupt handles (one per enabled MSI-X entry or MSI function).
pub const MAX_IRQ_HANDLES: usize = idt::MSIX_VECTORS;
const MSI_ADDRESS_BASE: u64 = 0xFEE0_0000;

/// One function's configuration space through its ECAM mapping (uncached).
#[derive(Clone, Copy)]
struct Ecam {
    va: u64,
}

impl ConfigAccess for Ecam {
    fn read32(&self, offset: u16) -> u32 {
        unsafe { ((self.va + u64::from(offset & 0xFFC)) as *const u32).read_volatile() }
    }
    fn write32(&self, offset: u16, value: u32) {
        unsafe { ((self.va + u64::from(offset & 0xFFC)) as *mut u32).write_volatile(value) }
    }
}

struct Function {
    cfg: Ecam,
    desc: PciDeviceDesc,
    /// One setup operation per device. Sleeping here leaves IRQs enabled
    /// throughout BAR mapping, D3 wakeup and MSI-X table initialization.
    state: KMutex<DeviceState, { makepad_os_core::lockdep::rank::KMUTEX_DMA }>,
    claimed: AtomicBool,
    /// Firmware memory ownership and the complete ECAM inventory were checked at boot.
    assignable: bool,
    /// The bridge this function sits behind, as an index into the table; `None` on a root bus.
    parent: Option<u32>,
    /// For a bridge: the buses and memory windows behind it.
    bridge: Option<PciBridge>,
    /// Where the power-management capability is, 0 without one.
    pm_cap: u8,
}

struct DeviceState {
    /// (va, size, write-combining) of each BAR once mapped.
    bars: [Option<(u64, u64, bool)>; PCI_MAX_BARS],
    msix_table_va: u64,
    /// Known to be in D0: checked, and woken if need be, when a driver first takes it.
    awake: bool,
    /// Excludes every host config, IRQ, power and BAR operation through handback.
    leased: bool,
}

type DeviceGuard = KMutexGuard<'static, DeviceState, { makepad_os_core::lockdep::rank::KMUTEX_DMA }>;

struct IrqHandle {
    seq: AtomicU32,
    /// `(function index + 1) << 16 | entry`, 0 = free.
    owner: AtomicU32,
    /// The vector `enable_irq` registered for it, for `stop_device` to give back; 0 = none.
    vector: AtomicU32,
    /// The function's MSI-X table (kernel address), 0 for MSI. Set before the vector is steered.
    table: AtomicU64,
}

// Published once and retained until reset. Quiesce can read the topology
// and claimed bits even when an AP was parked in a driver operation.
static FUNCTIONS: AtomicPtr<Vec<Function>> = AtomicPtr::new(core::ptr::null_mut());
static IRQS: [IrqHandle; MAX_IRQ_HANDLES] = [const { IrqHandle { seq: AtomicU32::new(0), owner: AtomicU32::new(0), vector: AtomicU32::new(0), table: AtomicU64::new(0) } }; MAX_IRQ_HANDLES];

fn functions() -> &'static [Function] {
    // SAFETY: init publishes the fully populated vector once and never
    // mutates or frees it. Device state has its own synchronization.
    unsafe { FUNCTIONS.load(Ordering::Acquire).as_ref().map_or(&[], Vec::as_slice) }
}

fn function(index: u32) -> Result<&'static Function, HalError> {
    functions().get(index as usize).ok_or(HalError::NotFound)
}

fn read_mcfg(bi: &BootInfo) -> Option<McfgInfo> {
    if bi.acpi_rsdp_phys == 0 {
        return None;
    }
    unsafe { acpi::parse_mcfg_from_rsdp(bi.acpi_rsdp_phys, acpi_reader()) }.ok()
}

/// Describes the function at `addr` and adds it to `found`, behind `parent`. Returns its index.
fn record(found: &mut Vec<Function>, segment: u16, addr: PciAddr, cfg: &Ecam, parent: Option<u32>) -> u32 {
    let addr = PciAddr::new(segment, addr.bus, addr.dev, addr.func);
    let mut desc = describe(cfg, addr);
    let bridge = read_bridge(cfg);
    let above = parent.and_then(|p| found[p as usize].bridge);
    let unassigned = mark_unassigned_bars(&mut desc, above.as_ref());
    kprintln!(
        "[pci] {:04x}:{:02x}:{:02x}.{} {:04x}:{:04x} class {:02x}:{:02x} bar0 {:#x}+{:#x} bar1 {:#x}+{:#x} msix {}",
        segment, addr.bus, addr.dev, addr.func, desc.vendor_id, desc.device_id, desc.class, desc.subclass,
        desc.bars[0].phys, desc.bars[0].size, desc.bars[1].phys, desc.bars[1].size, desc.msix_table_size
    );
    if desc.vendor_id == PCI_VENDOR_AMD && desc.class == PCI_CLASS_DISPLAY {
        kprintln!(
            "[pci]   AMD GPU {:04x}:{:04x} rev {:02x}: BAR0(VRAM) {:#x}+{:#x} BAR2(DB) {:#x}+{:#x} BAR5(MMIO) {:#x}+{:#x}",
            desc.vendor_id, desc.device_id, desc.rev_id,
            desc.bars[0].phys, desc.bars[0].size,
            desc.bars[2].phys, desc.bars[2].size,
            desc.bars[5].phys, desc.bars[5].size,
        );
    }
    if desc.vendor_id == PCI_VENDOR_INTEL && desc.class == PCI_CLASS_DISPLAY {
        kprintln!(
            "[pci]   Intel GPU {:04x}:{:04x} rev {:02x}: BAR0(GTTMMADR) {:#x}+{:#x} BAR2(GMADR/LMEM) {:#x}+{:#x}",
            desc.vendor_id, desc.device_id, desc.rev_id,
            desc.bars[0].phys, desc.bars[0].size,
            desc.bars[2].phys, desc.bars[2].size,
        );
    }
    if let Some(b) = bridge {
        kprintln!("[pci]   bridge to buses {:02x}..={:02x}, memory {:#x}..{:#x} and {:#x}..{:#x}", b.secondary, b.subordinate, b.mem.base, b.mem.end, b.pref.base, b.pref.end);
    }
    if unassigned != 0 {
        kprintln!("[pci]   {} memory BAR(s) without a usable address: not mapped", unassigned);
    }
    found.push(Function {
        cfg: *cfg, desc, parent, bridge, pm_cap: find_cap(cfg, PCI_CAP_ID_PM),
        claimed: AtomicBool::new(false), assignable: false,
        state: KMutex::new(DeviceState { bars: [None; PCI_MAX_BARS], msix_table_va: 0, awake: false, leased: false }),
    });
    found.len() as u32 - 1
}

/// Maps every ECAM window the MCFG lists and records the functions on them. A machine without
/// an MCFG has no PCIe functions here; nothing is printed then.
///
/// Cost: 32 configuration reads per bus a bridge leads to, plus the BAR sizing of each
/// function found; a bus nothing leads to is not touched.
pub fn init(bi: &BootInfo) {
    let Some(mcfg) = read_mcfg(bi) else { return };
    if mcfg.truncated {
        kprintln!("[pci] warning: ACPI MCFG has more than {} ECAM segments; extra segments skipped", acpi::MAX_MCFG_ENTRIES);
    }
    let mut found = Vec::new();
    let mut complete = !mcfg.truncated;
    for window in &mcfg.entries[..mcfg.count] {
        let base = match vmm::map_mmio(window.base, window.len() as usize, PageFlags::CACHE_UC) {
            Ok(va) => va,
            Err(e) => {
                complete = false;
                kprintln!("[pci] ECAM of segment {} at {:#x} not mapped: {:?}", window.segment, window.base, e);
                continue;
            }
        };
        let (first, last) = (window.bus_start, window.bus_end);
        let cfg_of = |bus: u8, dev: u8, func: u8| (first..=last).contains(&bus).then(|| Ecam { va: base + ecam_offset(first, bus, dev, func) });
        let before = found.len();
        walk_buses(first, last, cfg_of, |addr, cfg, parent| record(&mut found, window.segment, addr, cfg, parent));
        if found.len() == before {
            // Nothing on the window's first bus: this firmware numbers its root bus otherwise.
            // Look at every bus of the window instead, each as a root.
            for bus in first..=last {
                walk_buses(bus, bus, cfg_of, |addr, cfg, parent| record(&mut found, window.segment, addr, cfg, parent));
            }
        }
    }
    if complete {
        for i in 0..found.len() {
            found[i].assignable = passthrough::isolated_at_boot(i, &found, &mcfg, bi);
        }
    }
    if bi.fb.present != 0 {
        report_scanout(&found, bi);
    }
    FUNCTIONS.store(Box::into_raw(Box::new(found)), Ordering::Release);
}

fn report_scanout(found: &[Function], bi: &BootInfo) {
    let fb = &bi.fb;
    kprintln!("[display] firmware {}x{} stride {} format {} at {:#x} size {:#x}",
        fb.width, fb.height, fb.stride_pixels, fb.format, fb.phys_base, fb.size);
    for (i, f) in found.iter().enumerate().filter(|(_, f)| f.desc.class == PCI_CLASS_DISPLAY) {
        let d = &f.desc;
        let Some((bar, offset)) = d.bars.iter().enumerate().find_map(|(n, b)| framebuffer_offset(*b, fb).map(|offset| (n, offset))) else { continue };
        kprintln!("[display] firmware owner function {} {:04x}:{:04x} BAR{} + {:#x}", i, d.vendor_id, d.device_id, bar, offset);
        // Only observe the active GB202. Never wake or claim a function,
        // enable DMA, publish a command or acknowledge a response here.
        let regs = d.bars[0];
        if (d.vendor_id, d.device_id, bar) != (PCI_VENDOR_NVIDIA, 0x2b85, 1)
            || regs.phys == 0 || regs.phys & 4095 != 0 || regs.size < 4096
            || regs.flags & (PCI_BAR_UNASSIGNED | PCI_BAR_IO) != 0
        { return; }
        let mut hop = Some(f);
        while let Some(port) = hop {
            let cmd = port.cfg.read16(PCI_COMMAND);
            if cmd == u16::MAX || cmd & PCI_CMD_MEM_SPACE == 0 || power_state(&port.cfg, port.pm_cap) != 0 { return; }
            hop = port.parent.map(|n| &found[n as usize]);
        }
        #[cfg(feature = "gb202-fsp-probe")]
        {
            let peers = found.iter().enumerate().filter(|(index, _)| *index != i).map(|(_, peer)| &peer.desc);
            let route = core::iter::successors(f.parent, |&n| found[n as usize].parent).map(|n| found[n as usize].bridge);
            match gb202_resources::apertures(d, peers, route, crate::mm::memory_map(bi)) {
                Ok((bars, hops)) => gb202_note!("{} memory BARs disjoint from usable RAM and assigned BARs, {} bridge hops", bars, hops),
                Err(why) => {
                    gb202_note!("BAR check stopped, {}", why);
                    return;
                }
            }
            match gb202_resources::scanout(fb, d.bars[1], vmm::translate) {
                Ok((pages, aliases)) => gb202_note!("BAR1 scanout {} WC PTEs, {} direct map aliases", pages, aliases),
                Err(why) => {
                    gb202_note!("scanout mapping check stopped, {}", why);
                    return;
                }
            }
        }
        // See nvidia.gb202-handoff and nvidia.gb202-gsp. Only map the pages
        // for the observed registers. Do not follow a failed identity read.
        let page = |offset: u64| {
            if offset.checked_add(4096)? > regs.size { return None; }
            vmm::map_mmio(regs.phys.checked_add(offset)?, 4096, PageFlags::CACHE_UC).ok()
        };
        #[cfg(feature = "gb202-fsp-probe")]
        let mut aliases = 0;
        #[cfg(feature = "gb202-fsp-probe")]
        let mut page = |offset: u64| {
            let va = page(offset)?;
            match gb202_resources::register(va, regs.phys + offset, vmm::translate) {
                Ok(count) => aliases += count,
                Err(why) => {
                    gb202_note!("BAR0 + {:#x} mapping check stopped, {}", offset, why);
                    return None;
                }
            }
            Some(va)
        };
        let Some(pmc) = page(0) else { return };
        // SAFETY: both aligned ID words lie in this mapped BAR0 page.
        let (id, new_id) = unsafe { ((pmc as *const u32).read_volatile(), ((pmc + 0xa00) as *const u32).read_volatile()) };
        kprintln!("[display] NVIDIA PMC ID {:#010x} NEW_ID {:#010x}, firmware scanout retained", id, new_id);
        if id >> 20 != 0x1b2 || new_id >> 20 != 0x1b2 { return; }
        if let Some(fsp) = page(0xad0000) {
            // SAFETY: aligned read-only boot progress word inside the mapped page.
            let boot_status = || unsafe { ((fsp + 0xbc) as *const u32).read_volatile() };
            let status = boot_status();
            kprintln!("[display] NVIDIA FSP boot status {:#010x}", status);
            if status != 0xff { return; }
            if let Some(info) = page(0x8f0000) {
                // SAFETY: aligned read-only version word at BAR0 + 0x8f0334.
                let fsp_version = || unsafe { ((info + 0x334) as *const u32).read_volatile() };
                let version = fsp_version();
                if version != u32::MAX {
                    kprintln!("[display] NVIDIA FSP version {}.{} ({:#010x})", version >> 8 & 15, version & 255, version);
                }
                #[cfg(feature = "gb202-fsp-probe")]
                {
                    // Restrict the additional reads to the measured silicon and firmware.
                    if (id, new_id, version) != (0x1b2000a1, 0x1b2a1000, 0x044c) {
                        gb202_note!("FSP cursors skipped, unverified identity or version");
                        return;
                    }
                    let Some(base) = page(fsp_cursors::PAGE) else {
                        gb202_note!("FSP cursor page unavailable");
                        return;
                    };
                    gb202_note!("BAR0 probe 4 UC PTEs, {} direct map aliases", aliases);
                    let cursors = fsp_cursors::observe(|reg| {
                        // SAFETY: the four Cursor offsets are aligned words in this UC page.
                        unsafe { ((base + reg as u64) as *const u32).read_volatile() }
                    });
                    match cursors {
                        Err(stop) => kprintln!("[display] NVIDIA FSP cursors stopped {:?}", stop),
                        Ok(_) if boot_status() != status || fsp_version() != version =>
                            kprintln!("[display] NVIDIA FSP cursors inconclusive, boot state changed"),
                        Ok(empty) => {
                            kprintln!("[display] NVIDIA FSP cursors empty twice, command {:#x} response {:#x}",
                                empty.command, empty.response);
                            report_gb202_pci(f, found);
                        }
                    }
                }
            }
        }
        return;
    }
}

/// R570 platform inputs. Preserve PCI revision independently of PMC identity,
/// and report resources as enumerated without inferring their firmware roles.
#[cfg(feature = "gb202-fsp-probe")]
fn report_gb202_pci(f: &Function, found: &[Function]) {
    kprintln!("[display] NVIDIA PCI revision {:#04x}", f.desc.rev_id);
    if let Some(index) = f.parent {
        let parent = &found[index as usize].desc;
        kprintln!("[display] NVIDIA upstream {:04x}:{:04x} revision {:#04x}", parent.vendor_id, parent.device_id, parent.rev_id);
    }
    // BAR0 and BAR1 are already logged during enumeration.
    for (n, bar) in f.desc.bars.iter().enumerate().skip(2) {
        if bar.phys != 0 && bar.size != 0 && bar.flags & PCI_BAR_UNASSIGNED == 0 {
            kprintln!("[display] NVIDIA BAR{} {:#x}+{:#x} flags {:#x}", n, bar.phys, bar.size, bar.flags);
        }
    }
    if f.cfg.read8(PCI_HEADER_TYPE) & PCI_HEADER_KIND_MASK != 0 { return; }
    // PCI type 0 subsystem ID pair and PCI Express Link Capabilities.
    let subsystem = f.cfg.read32(0x2c);
    if subsystem == u32::MAX { return; }
    kprintln!("[display] NVIDIA PCI subsystem {:#010x}", subsystem);
    let cap = u16::from(find_cap(&f.cfg, PCI_CAP_ID_EXP));
    if !gb202_resources::valid_capability(cap) {
        gb202_note!("PCIe capability missing or truncated, DMA unconfirmed");
        return;
    }
    let link = f.cfg.read32(cap + 0x0c);
    if link == u32::MAX {
        gb202_note!("PCIe link capabilities all ones, DMA unconfirmed");
        return;
    }
    kprintln!("[display] NVIDIA PCIe link capabilities {:#010x}", link);
    let Some(bridge) = f.parent.map(|n| &found[n as usize]).filter(|p| p.parent.is_none()) else {
        gb202_note!("PCIe permissions skipped, expected a single bridge");
        return;
    };
    match gb202_resources::Permissions::observe(cap, |off| f.cfg.read32(off), |off| bridge.cfg.read32(off)) {
        Err(why) => gb202_note!("PCIe permissions stopped, {}, DMA unconfirmed", why),
        Ok(p) => {
            gb202_note!("Command/Status GPU {:#010x} bridge {:#010x}, Device Control/Status {:#010x}",
                p.gpu, p.bridge, p.control);
            gb202_note!("memory and master enabled on both {} relaxed {} no-snoop {} non-posted pending {}, DMA unconfirmed",
                p.enables(), p.relaxed(), p.no_snoop(), p.pending());
        }
    }
}

pub fn count() -> u32 {
    functions().len() as u32
}

pub fn info(index: u32) -> Result<PciDeviceDesc, HalError> {
    Ok(function(index)?.desc)
}

/// The `nth` function of this class code (prog_if `None`: any).
pub fn find_class(class: u8, subclass: u8, prog_if: Option<u8>, nth: u32) -> Option<u32> {
    let functions = functions();
    let mut matches = functions.iter().enumerate().filter(|(_, f)| f.desc.class == class && f.desc.subclass == subclass && prog_if.is_none_or(|p| f.desc.prog_if == p));
    matches.nth(nth as usize).map(|(index, _)| index as u32)
}

/// The bridge function `index` sits behind, and what that bridge passes down.
pub fn parent(index: u32) -> Option<(u32, PciBridge)> {
    let functions = functions();
    let parent = functions.get(index as usize)?.parent?;
    Some((parent, functions[parent as usize].bridge?))
}

/// Brings function `index` to D0 before a driver uses it. Firmware leaves a device it did not
/// boot from in D3hot on some machines; its registers read as if it were dead until this.
/// Wake bridges first, without holding a child's lock while visiting its parent.
/// Keep the function locked through setup so suspend cannot race the operation.
fn wake(index: u32) -> Result<(&'static Function, DeviceGuard), HalError> {
    let f = function(index)?;
    let mut state = f.state.lock();
    if state.leased { return Err(HalError::AlreadyMapped); }
    if state.awake {
        return Ok((f, state));
    }
    if let Some(parent) = f.parent {
        drop(state);
        wake(parent)?;
        state = f.state.lock();
    }
    if state.leased { return Err(HalError::AlreadyMapped); }
    if state.awake {
        return Ok((f, state));
    }
    wake_locked(index, f, &mut state)?;
    Ok((f, state))
}

fn wake_locked(index: u32, f: &Function, state: &mut DeviceState) -> Result<(), HalError> {
    let (cfg, pm_cap) = (f.cfg, f.pm_cap);
    if let Some(saved) = begin_power_on(&cfg, pm_cap) {
        if !time::delay_ns(PCI_PM_D3_DELAY_US * 1000) || !finish_power_on(&cfg, pm_cap, &saved) {
            kprintln!("[pci] function {} stays in D{}", index, power_state(&cfg, pm_cap));
            return Err(HalError::Io);
        }
        if state.msix_table_va != 0 {
            mask_msix_table(f, state.msix_table_va);
        }
        kprintln!("[pci] function {} woken from D3", index);
    }
    state.awake = true;
    Ok(())
}

/// Drivers drain queues and retire shared mappings before entering D3hot.
/// A bridge may have other active children, so only endpoints can suspend.
pub fn set_power_state(index: u32, d_state: u8) -> Result<(), HalError> {
    match d_state {
        0 => return wake(index).map(|_| ()),
        3 => {}
        _ => return Err(HalError::InvalidArg),
    }
    let f = function(index)?;
    if f.bridge.is_some() || f.pm_cap == 0 {
        return Err(HalError::Unsupported);
    }
    let mut state = f.state.lock();
    if state.leased { return Err(HalError::AlreadyMapped); }
    if !state.awake && power_state(&f.cfg, f.pm_cap) == 3 {
        return if f.cfg.read16(PCI_COMMAND) & PCI_CMD_BUS_MASTER == 0 { Ok(()) } else { Err(HalError::Io) };
    }
    stop_locked(index, f, &state)?;
    park_locked(f, &mut state)
}

fn park_locked(f: &Function, state: &mut DeviceState) -> Result<(), HalError> {
    if !request_d3hot(&f.cfg, f.pm_cap) {
        return Err(HalError::Io);
    }
    state.awake = false;
    if !time::delay_ns(PCI_PM_D3_DELAY_US * 1000) { return Err(HalError::Io); }
    let ctrl = f.cfg.read16(u16::from(f.pm_cap) + PCI_PM_CTRL);
    if ctrl == u16::MAX || ctrl & PCI_PM_STATE_MASK != 3 {
        return Err(HalError::Io);
    }
    Ok(())
}

pub fn config_read32(index: u32, offset: u16) -> Result<u32, HalError> {
    if offset % 4 != 0 || offset >= PCI_CONFIG_SPACE_LEN {
        return Err(HalError::InvalidArg);
    }
    let f = function(index)?;
    let guard = f.state.lock();
    if guard.leased { return Err(HalError::AlreadyMapped); }
    Ok(f.cfg.read32(offset))
}

pub fn config_write32(index: u32, offset: u16, value: u32) -> Result<(), HalError> {
    if offset % 4 != 0 || offset >= PCI_CONFIG_SPACE_LEN {
        return Err(HalError::InvalidArg);
    }
    if offset == PCI_COMMAND && value & u32::from(PCI_CMD_BUS_MASTER) != 0 && !crate::mm::dma::usable() {
        return Err(HalError::Unsupported);
    }
    let (f, _guard) = wake(index)?;
    f.claimed.store(true, Ordering::Release);
    f.cfg.write32(offset, value);
    Ok(())
}

/// Enable the route from the root port first. A bridge in D0 can still block
/// downstream MMIO or upstream DMA. A shared bridge is not claimed or stopped
/// when an individual endpoint is released.
pub fn enable_device(index: u32, mem: bool, bus_master: bool) -> Result<(), HalError> {
    if bus_master && !crate::mm::dma::usable() {
        return Err(HalError::Unsupported);
    }
    // Each function is woken and locked on its own, never while a child holds its lock.
    fn enable(index: u32, mem: bool, master: bool, endpoint: bool) -> Result<(), HalError> {
        if let Some(parent) = function(index)?.parent {
            enable(parent, mem, master, false)?;
        }
        let (f, _guard) = wake(index)?;
        if endpoint {
            f.claimed.store(true, Ordering::Release);
        }
        if enable_traffic(&f.cfg, mem, master) { Ok(()) } else { Err(HalError::Io) }
    }
    enable(index, mem, bus_master, true)
}

/// Takes function `index` back from a driver that did not start it, or whose device does not
/// confirm it stopped: bus mastering off, so the device reads and writes no memory whatever
/// it still believes it was given; its interrupts off (MSI-X masked as a whole and per entry,
/// MSI off); and every interrupt handle and vector `enable_irq` gave it handed back, once the
/// cores its interrupts went to have handled the last of them (so the caller may sleep). Memory
/// decoding and the BAR mappings stay, so the driver can still read its registers, and a later
/// `enable_device` and `enable_irq` start it again.
pub fn stop_device(index: u32) -> Result<(), HalError> {
    let f = function(index)?;
    stop_locked(index, f, &f.state.lock())
}

fn stop_locked(index: u32, f: &Function, state: &DeviceState) -> Result<(), HalError> {
    if state.leased { return Err(HalError::AlreadyMapped); }
    stop_bus_master(f)?;
    for h in IRQS.iter() {
        let owner = h.owner.load(Ordering::Acquire);
        if owner >> 16 != index + 1 {
            continue;
        }
        let vector = h.vector.load(Ordering::Acquire) as u8;
        if let Some(slot) = msix_slot(vector) {
            // Masked and detached in one step: an evacuation would unmask the entry again.
            let mut steering = apic::STEERING.lock();
            if state.msix_table_va != 0 {
                let at = state.msix_table_va + u64::from(owner & 0xFFFF) * u64::from(MSIX_ENTRY_LEN) + u64::from(MSIX_ENTRY_VECTOR_CTRL);
                // SAFETY: entry `owner & 0xFFFF` of the table `map_msix_table` mapped;
                // `enable_irq` checked the entry against the table's size. The read returns
                // after the mask and every message the device sent before it.
                unsafe {
                    (at as *mut u32).write_volatile(MSIX_ENTRY_CTRL_MASKED);
                    (at as *const u32).read_volatile();
                }
            }
            steering.detach(slot);
        }
        // Forgotten before it is free: from then on it can be another handle's.
        h.vector.store(0, Ordering::Release);
        idt::unregister_msix(vector);
        h.owner.store(0, Ordering::Release);
    }
    Ok(())
}

/// Maps BAR `bar` uncached (or write-combining with `wc`) the first time; afterwards the same
/// mapping. `(va, size)`.
pub fn map_bar(index: u32, bar: u8, wc: bool) -> Result<(u64, u64), HalError> {
    let (f, mut state) = wake(index)?;
    let b = *f.desc.bars.get(bar as usize).ok_or(HalError::InvalidArg)?;
    // An unassigned BAR (address 0, or one the bridge above does not pass down: the
    // firmware gave it no window) maps nothing real.
    if b.phys == 0 || b.size == 0 || b.flags & (PCI_BAR_IO | PCI_BAR_UNASSIGNED) != 0 {
        return Err(HalError::InvalidArg);
    }
    if let Some((va, size, mapped_wc)) = state.bars[bar as usize] {
        return if mapped_wc == wc { Ok((va, size)) } else { Err(HalError::AlreadyMapped) };
    }
    let va = if wc { vmm::map_wc(b.phys, b.size)? } else { vmm::map_mmio(b.phys, b.size as usize, PageFlags::CACHE_UC)? };
    state.bars[bar as usize] = Some((va, b.size, wc));
    f.claimed.store(true, Ordering::Release);
    Ok((va, b.size))
}

#[cfg_attr(relax, makepad::irq_context)]
fn on_irq(handle: u32) {
    let h = &IRQS[handle as usize];
    h.seq.fetch_add(1, Ordering::AcqRel);
    futex_wake(&h.seq, u32::MAX);
}

/// The word `irq_wait` sleeps on: handle `handle`'s interrupt count.
pub fn irq_seq_word(handle: u32) -> Option<&'static AtomicU32> {
    IRQS.get(handle as usize).filter(|h| h.owner.load(Ordering::Acquire) != 0).map(|h| &h.seq)
}

/// Interrupt handles held.
#[cfg(feature = "selftest")]
pub fn irq_handles_in_use() -> usize {
    IRQS.iter().filter(|h| h.owner.load(Ordering::Acquire) != 0).count()
}

/// Holds an `IRQS` slot, and once claimed its MSI-X vector, while `enable_irq` sets them up:
/// an error on the way gives both back, so a failed enable leaks neither.
struct IrqClaimGuard {
    handle: u32,
    vector: Option<u8>,
    armed: bool,
}

impl Drop for IrqClaimGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Some(vector) = self.vector {
                IRQS[self.handle as usize].vector.store(0, Ordering::Release);
                idt::unregister_msix(vector);
            }
            IRQS[self.handle as usize].owner.store(0, Ordering::Release);
        }
    }
}

/// Maps the function's MSI-X table after checking it lies inside a memory BAR, and masks the
/// function and every entry before anything else touches it: a vector a previous kernel (or
/// the firmware) left programmed can then never fire into this one.
fn map_msix_table(f: &Function) -> Result<u64, HalError> {
    let d = f.desc;
    let bar = *d.bars.get(d.msix_table_bir as usize).ok_or(HalError::InvalidArg)?;
    if bar.phys == 0 || bar.size == 0 || bar.flags & (PCI_BAR_IO | PCI_BAR_UNASSIGNED) != 0 || d.msix_table_offset % 4 != 0 {
        return Err(HalError::InvalidArg);
    }
    let table_bytes = u64::from(d.msix_table_size).checked_mul(u64::from(MSIX_ENTRY_LEN)).ok_or(HalError::InvalidArg)?;
    let table_end = u64::from(d.msix_table_offset).checked_add(table_bytes).ok_or(HalError::InvalidArg)?;
    if table_end > bar.size {
        return Err(HalError::InvalidArg);
    }
    let table_phys = bar.phys.checked_add(u64::from(d.msix_table_offset)).ok_or(HalError::InvalidArg)?;
    let va = vmm::map_mmio(table_phys, table_bytes as usize, PageFlags::CACHE_UC)?;
    mask_msix_table(f, va);
    Ok(va)
}

/// A D3hot reset can clear the entry masks while keeping our BAR mapping.
fn mask_msix_table(f: &Function, va: u64) {
    let d = f.desc;
    let command = f.cfg.read16(PCI_COMMAND);
    if command & PCI_CMD_MEM_SPACE == 0 {
        f.cfg.write32(PCI_COMMAND, u32::from(command | PCI_CMD_MEM_SPACE));
    }
    let ctrl_at = u16::from(d.msix_cap) + 2;
    let ctrl = f.cfg.read16(ctrl_at);
    f.cfg.write16(ctrl_at, ctrl | MSIX_CTRL_FUNCTION_MASK);
    for i in 0..u64::from(d.msix_table_size) {
        let at = va + i * u64::from(MSIX_ENTRY_LEN) + u64::from(MSIX_ENTRY_VECTOR_CTRL);
        unsafe { (at as *mut u32).write_volatile(MSIX_ENTRY_CTRL_MASKED) };
    }
    if d.msix_table_size > 0 {
        // MMIO writes are posted: read entry 0 back so every mask reached the device before
        // anything else (a configuration write through ECAM takes another path) happens.
        let _ = unsafe { ((va + u64::from(MSIX_ENTRY_VECTOR_CTRL)) as *const u32).read_volatile() };
    }
}

/// The caller has checked the entire table and the entry index. Keep the
/// entry masked until the new message is complete, then flush posted writes.
fn write_vector(table: u64, entry: u16, address: u64, data: u32) -> bool {
    let at = table + u64::from(entry) * u64::from(MSIX_ENTRY_LEN);
    // SAFETY: all four offsets are DWORDs of that permanently mapped UC entry.
    let write = |off: u32, v: u32| unsafe { ((at + u64::from(off)) as *mut u32).write_volatile(v) };
    // SAFETY: as for write. The caller owns the entry until readback completes.
    let read = |off: u32| unsafe { ((at + u64::from(off)) as *const u32).read_volatile() };
    write(MSIX_ENTRY_VECTOR_CTRL, MSIX_ENTRY_CTRL_MASKED);
    write(MSIX_ENTRY_ADDR_LO, address as u32);
    write(MSIX_ENTRY_ADDR_HI, (address >> 32) as u32);
    write(MSIX_ENTRY_DATA, data);
    write(MSIX_ENTRY_VECTOR_CTRL, 0);
    read(MSIX_ENTRY_VECTOR_CTRL) == 0 && read(MSIX_ENTRY_ADDR_LO) == address as u32
        && read(MSIX_ENTRY_ADDR_HI) == (address >> 32) as u32 && read(MSIX_ENTRY_DATA) == data
}

/// The message address of `core`, whose APIC id fits (`apic::irq_cores`, `device_irq_target`).
fn message_address(core: u32) -> u64 {
    MSI_ADDRESS_BASE | u64::from(cpu(core).apic_id.load(Ordering::Relaxed) & 0xFF) << 12
}

/// Moves every device interrupt off `core`, which a Hard-RT thread has claimed. Called on that
/// core with interrupts off; what already reached it is still pending and has its handler.
///
/// Cost: one load per interrupt handle, and per vector moved a handful of device accesses.
pub(crate) fn evacuate_interrupts(core: u32) {
    let mut steering = apic::STEERING.lock();
    for h in IRQS.iter() {
        let vector = h.vector.load(Ordering::Acquire) as u8;
        let Some(slot) = msix_slot(vector).filter(|&slot| steering.target(slot) == Some(core)) else { continue };
        let owner = h.owner.load(Ordering::Acquire);
        let Ok(f) = function((owner >> 16).wrapping_sub(1)) else { continue };
        let to = steering.pick(Affinity::Worker, apic::irq_cores());
        // The reads after the writes return behind every message the device sent to `core`.
        if f.desc.msix_cap != 0 {
            write_vector(h.table.load(Ordering::Acquire), owner as u16, message_address(to), u32::from(vector));
        } else {
            // The vector stays, so one aligned write moves the message: it is never torn.
            let at = u16::from(f.desc.msi_cap) + 4;
            f.cfg.write32(at, message_address(to) as u32);
            f.cfg.read32(at);
        }
        steering.aim(slot, to);
    }
}

/// Points MSI-X entry `entry` (or the MSI capability) at `core`'s `vector`. The caller checked
/// that the function has it.
fn program_vector(f: &Function, table: u64, entry: u16, vector: u8, core: u32) {
    let address = message_address(core);
    let d = f.desc;
    if d.msix_cap != 0 {
        write_vector(table, entry, address, u32::from(vector));
        let ctrl_at = u16::from(d.msix_cap) + 2;
        let ctrl = f.cfg.read16(ctrl_at);
        f.cfg.write16(ctrl_at, (ctrl | MSIX_CTRL_ENABLE) & !MSIX_CTRL_FUNCTION_MASK);
    } else {
        let cap = u16::from(d.msi_cap);
        let ctrl = f.cfg.read16(cap + 2);
        f.cfg.write32(cap + 4, address as u32);
        let data_at = if ctrl & MSI_CTRL_64BIT != 0 {
            f.cfg.write32(cap + 8, (address >> 32) as u32);
            cap + 12
        } else {
            cap + 8
        };
        f.cfg.write16(data_at, u16::from(vector));
        f.cfg.write16(cap + 2, (ctrl & !(7 << 4)) | MSI_CTRL_ENABLE);
    }
    let command = f.cfg.read16(PCI_COMMAND);
    f.cfg.write32(PCI_COMMAND, u32::from(command | PCI_CMD_INTX_DISABLE));
}

/// `enable_irq_on` with the default core: the boot core for a device's first message, a worker
/// for each further one, which a multi-queue device has per queue.
pub fn enable_irq(index: u32, entry: u16) -> Result<u32, HalError> {
    enable_irq_on(index, entry, if entry == 0 { Affinity::Boot } else { Affinity::Worker })
}

/// Routes MSI-X entry `entry` (or, without MSI-X, the function's single MSI message, entry 0)
/// to a core of `affinity` and returns its handle. Enabling it again returns the same handle.
///
/// Per-function serialization ensures that two threads enabling the same entry
/// get one handle. The function, the entry and the MSI-X table's place in its BAR are checked
/// before a handle or a vector is taken; a failure after that gives both back.
pub fn enable_irq_on(index: u32, entry: u16, affinity: Affinity) -> Result<u32, HalError> {
    if index >= 0xFFFF {
        return Err(HalError::InvalidArg);
    }
    // A message names its target core in 8 bits: without a boot core it can name there is
    // nowhere to fall back to, and no device interrupt is routed.
    if apic::device_irq_target().is_none() {
        return Err(HalError::Unsupported);
    }
    let owner = ((index + 1) << 16) | u32::from(entry);
    let (handle, vector, core) = {
        let (f, mut state) = wake(index)?;
        if let Some(h) = IRQS.iter().position(|h| h.owner.load(Ordering::Acquire) == owner) {
            return Ok(h as u32);
        }
        let d = f.desc;
        if d.msix_cap != 0 {
            if entry >= d.msix_table_size {
                return Err(HalError::InvalidArg);
            }
            if state.msix_table_va == 0 {
                f.claimed.store(true, Ordering::Release);
                state.msix_table_va = map_msix_table(f)?;
            }
        } else if d.msi_cap == 0 || entry != 0 {
            return Err(HalError::Unsupported);
        }
        let handle = IRQS
            .iter()
            .position(|h| h.owner.compare_exchange(0, owner, Ordering::AcqRel, Ordering::Acquire).is_ok())
            .ok_or(HalError::NoSpace)? as u32;
        let mut claim = IrqClaimGuard { handle, vector: None, armed: true };
        let vector = idt::register_msix(on_irq, handle).ok_or(HalError::NoSpace)?;
        claim.vector = Some(vector);
        let slot = msix_slot(vector).ok_or(HalError::NoSpace)?;
        let h = &IRQS[handle as usize];
        h.table.store(state.msix_table_va, Ordering::Release);
        h.vector.store(u32::from(vector), Ordering::Release);
        f.claimed.store(true, Ordering::Release);
        let core = {
            let mut steering = apic::STEERING.lock();
            let core = steering.pick(affinity, apic::irq_cores());
            program_vector(f, state.msix_table_va, entry, vector, core);
            steering.aim(slot, core);
            core
        };
        claim.armed = false;
        (handle, vector, core)
    };
    kprintln!("[pci] function {} interrupt {} -> vector {:#x} on core {} (handle {})", index, entry, vector, core, handle);
    Ok(handle)
}

fn stop_bus_master(f: &Function) -> Result<(), HalError> {
    let command = f.cfg.read16(PCI_COMMAND);
    f.cfg.write32(PCI_COMMAND, u32::from(command & !PCI_CMD_BUS_MASTER));
    if f.desc.msix_cap != 0 {
        let at = u16::from(f.desc.msix_cap) + 2;
        let ctrl = f.cfg.read16(at);
        f.cfg.write16(at, ctrl | MSIX_CTRL_FUNCTION_MASK);
    }
    if f.desc.msi_cap != 0 {
        let at = u16::from(f.desc.msi_cap) + 2;
        let ctrl = f.cfg.read16(at);
        f.cfg.write16(at, ctrl & !MSI_CTRL_ENABLE);
    }
    if f.cfg.read16(PCI_COMMAND) & PCI_CMD_BUS_MASTER != 0 {
        return Err(HalError::Io);
    }
    Ok(())
}

/// Terminal shutdown after AP park. Never wait for a lock owned by a parked thread.
pub fn quiesce() {
    for f in functions().iter().filter(|f| f.claimed.load(Ordering::Acquire)) {
        stop_bus_master(f).expect("PCI bus mastering still enabled at shutdown");
    }
}
