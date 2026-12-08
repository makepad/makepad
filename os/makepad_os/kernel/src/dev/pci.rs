//! PCI Express: the functions the ACPI MCFG's ECAM windows show, their BARs, and their
//! message-signalled interrupts. The kernel only finds, maps and routes; a driver (the NVIDIA
//! driver in the JIT image) programs its device through `KernelPalTable` v4.
//!
//! Every MSI-X / MSI message targets the boot core (an OsJit core) on a vector of
//! `idt::VEC_MSIX_BASE..`: a device interrupt never reaches a Hard-RT core. Its handler counts
//! and wakes (`irq_seq_word`); the driver's thread does the work.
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
use crate::arch::x86_64::KLock;
use crate::arch::x86_64::{acpi_reader, apic, idt, time};
use crate::mm::vmm;
use crate::sched::futex::futex_wake;
use crate::sched::mutex::KMutex;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use makepad_os_core::abi::BootInfo;
use makepad_os_core::acpi::{self, McfgInfo};
use makepad_os_core::hal::{HalError, PageFlags};
use makepad_os_core::pci::*;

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
    /// `(va, size, write-combining)` of each BAR once mapped.
    bars: [Option<(u64, u64, bool)>; PCI_MAX_BARS],
    msix_table_va: u64,
    /// A driver took the function: `quiesce` stops it.
    claimed: bool,
    /// The bridge this function sits behind, as an index into the table; `None` on a root bus.
    parent: Option<u32>,
    /// For a bridge: the buses and memory windows behind it.
    bridge: Option<PciBridge>,
    /// Where the power-management capability is, 0 without one.
    pm_cap: u8,
    /// Known to be in D0: checked, and woken if need be, when a driver first takes it.
    awake: bool,
}

struct IrqHandle {
    seq: AtomicU32,
    /// `(function index + 1) << 16 | entry`, 0 = free.
    owner: AtomicU32,
    /// The vector `enable_irq` registered for it, for `stop_device` to give back.
    vector: AtomicU32,
}

/// Built once by `init`, never grown afterwards: everything under the lock is short.
static FUNCTIONS: KLock<Vec<Function>> = KLock::new(Vec::new());
static IRQS: [IrqHandle; MAX_IRQ_HANDLES] = [const { IrqHandle { seq: AtomicU32::new(0), owner: AtomicU32::new(0), vector: AtomicU32::new(0) } }; MAX_IRQ_HANDLES];

/// Serialises wake-ups from D3hot: the wait they need happens outside the function table's
/// spin lock, under this sleeping one.
static WAKE: KMutex<(), { makepad_os_core::lockdep::rank::KMUTEX_LIFECYCLE }> = KMutex::new(());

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
    found.push(Function { cfg: *cfg, desc, bars: [None; PCI_MAX_BARS], msix_table_va: 0, claimed: false, parent, bridge, pm_cap: find_cap(cfg, PCI_CAP_ID_PM), awake: false });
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
    for window in &mcfg.entries[..mcfg.count] {
        let base = match vmm::map_mmio(window.base, window.len() as usize, PageFlags::CACHE_UC) {
            Ok(va) => va,
            Err(e) => {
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
    *FUNCTIONS.lock() = found;
}

pub fn count() -> u32 {
    FUNCTIONS.lock().len() as u32
}

pub fn info(index: u32) -> Result<PciDeviceDesc, HalError> {
    FUNCTIONS.lock().get(index as usize).map(|f| f.desc).ok_or(HalError::NotFound)
}

/// The `nth` function of this class code (prog_if `None`: any).
pub fn find_class(class: u8, subclass: u8, prog_if: Option<u8>, nth: u32) -> Option<u32> {
    let functions = FUNCTIONS.lock();
    let mut matches = functions.iter().enumerate().filter(|(_, f)| f.desc.class == class && f.desc.subclass == subclass && prog_if.is_none_or(|p| f.desc.prog_if == p));
    matches.nth(nth as usize).map(|(index, _)| index as u32)
}

fn with_function<R>(index: u32, f: impl FnOnce(&mut Function) -> Result<R, HalError>) -> Result<R, HalError> {
    let mut functions = FUNCTIONS.lock();
    let function = functions.get_mut(index as usize).ok_or(HalError::NotFound)?;
    f(function)
}

/// The bridge function `index` sits behind, and what that bridge passes down.
#[cfg(feature = "selftest")]
pub fn parent(index: u32) -> Option<(u32, PciBridge)> {
    let functions = FUNCTIONS.lock();
    let parent = functions.get(index as usize)?.parent?;
    Some((parent, functions[parent as usize].bridge?))
}

/// Brings function `index` to D0 before a driver uses it. Firmware leaves a device it did not
/// boot from in D3hot on some machines; its registers read as if it were dead until this.
/// A function that is awake costs one look under the table's lock. One that is not costs the
/// 10 ms the specification asks for, once, on the calling thread.
fn wake(index: u32) -> Result<(), HalError> {
    let asleep = |f: &mut Function| Ok((!f.awake).then_some((f.cfg, f.pm_cap)));
    if with_function(index, asleep)?.is_none() {
        return Ok(());
    }
    // A bridge that sleeps passes nothing down: the bridges above come first, top down. (A
    // parent's index is always lower than its child's, so this ends at a root bus.)
    if let Some(parent) = with_function(index, |f| Ok(f.parent))? {
        wake(parent)?;
    }
    let _one_at_a_time = WAKE.lock();
    let Some((cfg, pm_cap)) = with_function(index, asleep)? else { return Ok(()) };
    if let Some(saved) = begin_power_on(&cfg, pm_cap) {
        time::delay_us(PCI_PM_D3_DELAY_US);
        if !finish_power_on(&cfg, pm_cap, &saved) {
            kprintln!("[pci] function {} stays in D{}", index, power_state(&cfg, pm_cap));
            return Err(HalError::Io);
        }
        kprintln!("[pci] function {} woken from D3", index);
    }
    with_function(index, |f| {
        f.awake = true;
        Ok(())
    })
}

pub fn config_read32(index: u32, offset: u16) -> Result<u32, HalError> {
    if offset % 4 != 0 || offset >= PCI_CONFIG_SPACE_LEN {
        return Err(HalError::InvalidArg);
    }
    with_function(index, |f| Ok(f.cfg.read32(offset)))
}

pub fn config_write32(index: u32, offset: u16, value: u32) -> Result<(), HalError> {
    if offset % 4 != 0 || offset >= PCI_CONFIG_SPACE_LEN {
        return Err(HalError::InvalidArg);
    }
    wake(index)?;
    with_function(index, |f| {
        f.claimed = true;
        f.cfg.write32(offset, value);
        Ok(())
    })
}

/// Sets memory decoding and/or bus mastering. Writes COMMAND with the status half as zero,
/// so no RW1C status bit is cleared by the read-modify-write.
pub fn enable_device(index: u32, mem: bool, bus_master: bool) -> Result<(), HalError> {
    wake(index)?;
    with_function(index, |f| {
        let mut command = f.cfg.read16(PCI_COMMAND);
        if mem {
            command |= PCI_CMD_MEM_SPACE;
        }
        if bus_master {
            command |= PCI_CMD_BUS_MASTER;
        }
        // COMMAND and STATUS share one 32-bit word; `write16` would write STATUS back as read.
        f.cfg.write32(PCI_COMMAND, u32::from(command));
        f.claimed = true;
        Ok(())
    })
}

/// Takes function `index` back from a driver that did not start it, or whose device does not
/// confirm it stopped: bus mastering off, so the device reads and writes no memory whatever
/// it still believes it was given; its interrupts off (MSI-X masked as a whole and per entry,
/// MSI off); and every interrupt handle and vector `enable_irq` gave it handed back. Memory
/// decoding and the BAR mappings stay, so the driver can still read its registers, and a later
/// `enable_device` and `enable_irq` start it again.
pub fn stop_device(index: u32) -> Result<(), HalError> {
    with_function(index, |f| {
        let command = f.cfg.read16(PCI_COMMAND);
        // COMMAND and STATUS share one 32-bit word; `write16` would write STATUS back as read.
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
        for h in IRQS.iter() {
            let owner = h.owner.load(Ordering::Acquire);
            if owner >> 16 != index + 1 {
                continue;
            }
            if f.msix_table_va != 0 {
                let at = f.msix_table_va + u64::from(owner & 0xFFFF) * u64::from(MSIX_ENTRY_LEN) + u64::from(MSIX_ENTRY_VECTOR_CTRL);
                // SAFETY: entry `owner & 0xFFFF` of the table `map_msix_table` mapped;
                // `enable_irq` checked the entry against the table's size.
                unsafe { (at as *mut u32).write_volatile(MSIX_ENTRY_CTRL_MASKED) };
            }
            idt::unregister_msix(h.vector.load(Ordering::Acquire) as u8);
            h.owner.store(0, Ordering::Release);
        }
        Ok(())
    })
}

/// Maps BAR `bar` uncached (or write-combining with `wc`) the first time; afterwards the same
/// mapping. `(va, size)`.
pub fn map_bar(index: u32, bar: u8, wc: bool) -> Result<(u64, u64), HalError> {
    wake(index)?;
    with_function(index, |f| {
        let b = *f.desc.bars.get(bar as usize).ok_or(HalError::InvalidArg)?;
        // An unassigned BAR (address 0, or one the bridge above does not pass down: the
        // firmware gave it no window) maps nothing real.
        if b.phys == 0 || b.size == 0 || b.flags & (PCI_BAR_IO | PCI_BAR_UNASSIGNED) != 0 {
            return Err(HalError::InvalidArg);
        }
        if let Some((va, size, mapped_wc)) = f.bars[bar as usize] {
            return if mapped_wc == wc { Ok((va, size)) } else { Err(HalError::AlreadyMapped) };
        }
        let va = if wc { vmm::map_wc(b.phys, b.size)? } else { vmm::map_mmio(b.phys, b.size as usize, PageFlags::CACHE_UC)? };
        f.bars[bar as usize] = Some((va, b.size, wc));
        f.claimed = true;
        Ok((va, b.size))
    })
}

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
    let command = f.cfg.read16(PCI_COMMAND);
    if command & PCI_CMD_MEM_SPACE == 0 {
        f.cfg.write16(PCI_COMMAND, command | PCI_CMD_MEM_SPACE);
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
    Ok(va)
}

/// Points MSI-X entry `entry` (or the MSI capability) at the boot core's `vector`. The caller
/// checked that the function has it.
fn program_vector(f: &Function, entry: u16, vector: u8) {
    let apic = u64::from(cpu(0).apic_id.load(Ordering::Relaxed));
    let address = MSI_ADDRESS_BASE | (apic & 0xFF) << 12;
    let d = f.desc;
    if d.msix_cap != 0 {
        let at = f.msix_table_va + u64::from(entry) * u64::from(MSIX_ENTRY_LEN);
        let w = |off: u32, v: u32| unsafe { ((at + u64::from(off)) as *mut u32).write_volatile(v) };
        w(MSIX_ENTRY_VECTOR_CTRL, MSIX_ENTRY_CTRL_MASKED);
        w(MSIX_ENTRY_ADDR_LO, address as u32);
        w(MSIX_ENTRY_ADDR_HI, (address >> 32) as u32);
        w(MSIX_ENTRY_DATA, u32::from(vector));
        w(MSIX_ENTRY_VECTOR_CTRL, 0);
        // Flush the posted BAR writes: the entry is complete in the device before the ECAM
        // write below enables MSI-X, so it never fires with a half-written address or data.
        let _ = unsafe { ((at + u64::from(MSIX_ENTRY_VECTOR_CTRL)) as *const u32).read_volatile() };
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
    f.cfg.write16(PCI_COMMAND, command | PCI_CMD_INTX_DISABLE);
}

/// Routes MSI-X entry `entry` (or, without MSI-X, the function's single MSI message, entry 0)
/// to the boot core and returns its handle. Enabling it again returns the same handle.
///
/// Everything happens under the function table's lock, so two threads enabling the same entry
/// get one handle. The function, the entry and the MSI-X table's place in its BAR are checked
/// before a handle or a vector is taken; a failure after that gives both back.
pub fn enable_irq(index: u32, entry: u16) -> Result<u32, HalError> {
    if index >= 0xFFFF {
        return Err(HalError::InvalidArg);
    }
    // A message names its target core in 8 bits: without a boot core it can name, no device
    // interrupt is routed (never one to another core).
    if apic::device_irq_target().is_none() {
        return Err(HalError::Unsupported);
    }
    wake(index)?;
    let owner = ((index + 1) << 16) | u32::from(entry);
    let (handle, vector) = {
        let mut functions = FUNCTIONS.lock();
        let f = functions.get_mut(index as usize).ok_or(HalError::NotFound)?;
        if let Some(h) = IRQS.iter().position(|h| h.owner.load(Ordering::Acquire) == owner) {
            return Ok(h as u32);
        }
        let d = f.desc;
        if d.msix_cap != 0 {
            if entry >= d.msix_table_size {
                return Err(HalError::InvalidArg);
            }
            if f.msix_table_va == 0 {
                f.msix_table_va = map_msix_table(f)?;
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
        IRQS[handle as usize].vector.store(u32::from(vector), Ordering::Release);
        program_vector(f, entry, vector);
        f.claimed = true;
        claim.armed = false;
        (handle, vector)
    };
    kprintln!("[pci] function {} interrupt {} -> vector {:#x} on core 0 (handle {})", index, entry, vector, handle);
    Ok(handle)
}

/// Stops every function a driver took from touching memory or interrupting: bus mastering off,
/// MSI-X masked as a whole, MSI off. A kexec calls this before the next kernel reuses frames a
/// running device may still have been given.
pub fn quiesce() {
    let functions = FUNCTIONS.lock();
    for f in functions.iter().filter(|f| f.claimed) {
        let command = f.cfg.read16(PCI_COMMAND);
        f.cfg.write16(PCI_COMMAND, command & !PCI_CMD_BUS_MASTER);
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
    }
}
