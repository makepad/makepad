//! Interrupt controllers: the legacy 8259A pair (remapped and masked), the local APIC in x2APIC
//! mode (xAPIC MMIO as fallback) and every IOAPIC the firmware lists.
//!
//! Every interrupt pin is aimed at the boot core; a message goes where `STEERING` says. Without
//! interrupt remapping a destination is 8 bits wide, so only a core whose APIC id is below 255
//! can be named. The boot core is the fallback of every route: on a machine where its id is not
//! (`device_irq_target`), no device interrupt is routed at all, rather than one sent to the
//! wrong core. Host devices never sit behind an active remapper (`iommu`); an assigned one's
//! destination is in its remapping entry.

use super::interrupt_policy::{self, IrqCore, Steering, MSIX_VECTORS};
use super::{percpu, RankedKLock, X64};
use super::{cpuid, inb, outb, rdmsr, time, wrmsr, MSR_APIC_BASE};
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::acpi::{MadtIso, MAX_MADT_IOAPICS};
use makepad_os_core::lockdep::rank;
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::hal::{Arch, HalError, IrqController, PageFlags};
use makepad_os_core::paging::PTE_ADDR_MASK;
use makepad_os_core::rt::CpuRuntimeState;
use makepad_os_core::timer::{lapic_oneshot_ticks, next_timer_interval_ns, DEFAULT_TICK_NS};

const APIC_BASE_ENABLE: u64 = 1 << 11;
const APIC_BASE_EXTD: u64 = 1 << 10;

// Register numbers: the x2APIC MSR is 0x800 + n, the xAPIC MMIO offset is n << 4.
const REG_ID: u32 = 0x02;
const REG_TPR: u32 = 0x08;
const REG_EOI: u32 = 0x0B;
const REG_SIVR: u32 = 0x0F;
const REG_ICR: u32 = 0x30;
const REG_LVT_TIMER: u32 = 0x32;
const REG_LVT_LINT0: u32 = 0x35;
const REG_LVT_LINT1: u32 = 0x36;
const REG_LVT_ERROR: u32 = 0x37;
const REG_TIMER_INIT: u32 = 0x38;
const REG_TIMER_CUR: u32 = 0x39;
const REG_TIMER_DIV: u32 = 0x3E;

const LVT_MASKED: u64 = 1 << 16;
const LVT_TIMER_ONESHOT: u64 = 0;
const ICR_ASSERT: u64 = 1 << 14;
const ICR_NMI: u64 = 0x400;
const ICR_INIT: u64 = 0x500;
const ICR_STARTUP: u64 = 0x600;
const TIMER_DIV_16: u64 = 0b0011;

static X2APIC: AtomicBool = AtomicBool::new(false);
/// Virtual address of the xAPIC page (fallback mode only).
static XAPIC_MMIO: AtomicU64 = AtomicU64::new(0);

/// One IOAPIC: its mapped registers, the first global interrupt it serves and its pin count.
struct IoApic {
    va: AtomicU64,
    gsi_base: AtomicU32,
    pins: AtomicU32,
}

/// Filled by `init_ioapic` on the boot core during bring-up, read-only afterwards.
static IOAPICS: [IoApic; MAX_MADT_IOAPICS] = [const { IoApic { va: AtomicU64::new(0), gsi_base: AtomicU32::new(0), pins: AtomicU32::new(0) } }; MAX_MADT_IOAPICS];
static IOAPIC_COUNT: AtomicU32 = AtomicU32::new(0);
/// The highest APIC id an 8-bit destination can name (255 is the broadcast).
const MAX_DEVICE_IRQ_APIC_ID: u32 = 254;

/// Remaps the two 8259A PICs to vectors 0x20/0x28 and masks every line: nothing arrives from
/// them, and a spurious one cannot land on an exception vector.
pub fn init_legacy_pic() {
    outb(0x20, 0x11);
    outb(0xA0, 0x11);
    outb(0x21, 0x20);
    outb(0xA1, 0x28);
    outb(0x21, 0x04);
    outb(0xA1, 0x02);
    outb(0x21, 0x01);
    outb(0xA1, 0x01);
    outb(0x21, 0xFF);
    outb(0xA1, 0xFF);
    let _ = inb(0x21);
}

fn read(reg: u32) -> u64 {
    if X2APIC.load(Ordering::Relaxed) {
        rdmsr(0x800 + reg)
    } else {
        let base = XAPIC_MMIO.load(Ordering::Relaxed);
        u64::from(unsafe { ((base + u64::from(reg << 4)) as *const u32).read_volatile() })
    }
}

fn write(reg: u32, value: u64) {
    if X2APIC.load(Ordering::Relaxed) {
        unsafe { wrmsr(0x800 + reg, value) }
    } else {
        let base = XAPIC_MMIO.load(Ordering::Relaxed);
        unsafe { ((base + u64::from(reg << 4)) as *mut u32).write_volatile(value as u32) }
    }
}

/// Enables this core's local APIC. Idempotent, which a kexec and an INIT both need: INIT does
/// not clear `IA32_APIC_BASE.EXTD`, and writing `EN=1, EXTD=0` while `EXTD=1` raises #GP.
pub fn init_local() {
    let has_x2apic = cpuid(1, 0).2 & (1 << 21) != 0;
    let base = rdmsr(MSR_APIC_BASE);
    unsafe {
        if has_x2apic {
            if base & APIC_BASE_EXTD == 0 {
                if base & APIC_BASE_ENABLE == 0 {
                    wrmsr(MSR_APIC_BASE, base | APIC_BASE_ENABLE);
                }
                wrmsr(MSR_APIC_BASE, base | APIC_BASE_ENABLE | APIC_BASE_EXTD);
            }
            X2APIC.store(true, Ordering::Relaxed);
        } else {
            if base & APIC_BASE_ENABLE == 0 {
                wrmsr(MSR_APIC_BASE, base | APIC_BASE_ENABLE);
            }
            // The xAPIC page is device memory: the boot core maps it uncached once (the direct
            // map is write-back, which is wrong for registers), every other core reuses it.
            if XAPIC_MMIO.load(Ordering::Acquire) == 0 {
                match crate::mm::vmm::map_mmio(base & PTE_ADDR_MASK, 4096, PageFlags::CACHE_UC) {
                    Ok(va) => XAPIC_MMIO.store(va, Ordering::Release),
                    Err(e) => crate::fatal(|w| {
                        let _ = core::fmt::Write::write_fmt(w, format_args!("xAPIC page cannot be mapped: {:?}\n", e));
                    }),
                }
            }
        }
    }
    write(REG_SIVR, 0x100 | u64::from(super::idt::VEC_SPURIOUS)); // software-enable
    write(REG_TPR, 0);
    write(REG_LVT_TIMER, LVT_MASKED);
    write(REG_LVT_LINT0, LVT_MASKED);
    write(REG_LVT_LINT1, LVT_MASKED);
    write(REG_LVT_ERROR, LVT_MASKED);
}

pub fn is_x2apic() -> bool {
    X2APIC.load(Ordering::Relaxed)
}

pub fn local_apic_id() -> u32 {
    if X2APIC.load(Ordering::Relaxed) {
        rdmsr(0x800 + REG_ID) as u32
    } else {
        (cpuid(1, 0).1 >> 24) & 0xFF
    }
}

pub fn eoi() {
    write(REG_EOI, 0);
}

fn write_icr(apic_id: u32, low: u64) {
    if X2APIC.load(Ordering::Relaxed) {
        // WRMSR to the x2APIC ICR is not serialising: order it after earlier stores so the
        // target sees the data this IPI announces.
        fence(Ordering::SeqCst);
        unsafe { wrmsr(0x800 + REG_ICR, u64::from(apic_id) << 32 | low) }
    } else {
        // The ICR belongs to this CPU. Mask local preemption and IRQ writers
        // across the entire high/low pair, including the previous delivery.
        let saved = X64::disable_irqs();
        let mut sent = false;
        let result = poll_bounded(
            time::monotonic_ns, 100_000_000, 10_000_000,
            || {
                if read(REG_ICR) & (1 << 12) != 0 {
                    return Ok(None);
                }
                if sent {
                    return Ok(Some(()));
                }
                write(0x31, u64::from(apic_id) << 24);
                write(REG_ICR, low);
                sent = true;
                Ok(None)
            },
            || {
                crate::mm::vmm::service_shootdown_if_pending();
                core::hint::spin_loop();
            },
        );
        X64::restore_irqs(saved);
        // Missing a shootdown or stop IPI cannot be reported as success.
        result.expect("xAPIC delivery timed out");
    }
}

pub fn send_ipi_to_apic(apic_id: u32, vector: u8) {
    write_icr(apic_id, u64::from(vector) | ICR_ASSERT);
}

pub fn send_ipi(target_core: u32, vector: u8) {
    send_ipi_to_apic(percpu::cpu(target_core).apic_id.load(Ordering::Relaxed), vector);
}

/// Reaches a core that keeps its interrupts off.
pub fn send_nmi(target_core: u32) {
    write_icr(percpu::cpu(target_core).apic_id.load(Ordering::Relaxed), ICR_NMI | ICR_ASSERT);
}

pub fn send_init(apic_id: u32) {
    write_icr(apic_id, ICR_INIT | ICR_ASSERT);
}

/// Start-up IPI: the target begins in real mode at `page << 12`.
pub fn send_startup(apic_id: u32, page: u8) {
    write_icr(apic_id, ICR_STARTUP | ICR_ASSERT | u64::from(page));
}

/// Enable preemption at boot or on return from an RT session. The divider
/// and LVT stay fixed until the next mask. Reloads only write the count.
pub fn timer_enable_oneshot(next_deadline_ns: u64) {
    let saved = X64::disable_irqs();
    write(REG_TIMER_DIV, TIMER_DIV_16);
    write(REG_LVT_TIMER, u64::from(super::idt::VEC_TIMER) | LVT_TIMER_ONESHOT);
    percpu::cpu_local().timer_enabled.store(true, Ordering::Relaxed);
    timer_rearm_for_deadline(next_deadline_ns);
    X64::restore_irqs(saved);
}

/// Reload after a tick with local interrupts disabled. A vector already in
/// the IRR when this core was masked must never restart the countdown.
pub fn timer_rearm_for_deadline(next_deadline_ns: u64) {
    let local = percpu::cpu_local();
    if local.timer_enabled.load(Ordering::Relaxed) {
        let now = time::monotonic_ns();
        let interval = next_timer_interval_ns(now, DEFAULT_TICK_NS, next_deadline_ns);
        program_oneshot_ns(local, now, interval);
    }
}

/// Called with interrupts disabled by futex enqueue and reschedule IPIs.
pub fn timer_arm_earlier_deadline(deadline_ns: u64) {
    if deadline_ns == 0 || deadline_ns == u64::MAX {
        return;
    }
    let local = percpu::cpu_local();
    let armed = local.timer_deadline_ns.load(Ordering::Relaxed);
    if deadline_ns >= armed || !local.timer_enabled.load(Ordering::Relaxed) {
        return;
    }
    let now = time::monotonic_ns();
    let interval = next_timer_interval_ns(now, DEFAULT_TICK_NS, deadline_ns);
    // Repeated IPIs inside the minimum interval must never postpone a tick.
    if now.saturating_add(interval) < armed {
        program_oneshot_ns(local, now, interval);
    }
}

fn program_oneshot_ns(local: &percpu::CpuLocal, now: u64, interval: u64) {
    let ticks = lapic_oneshot_ticks(interval, time::lapic_ticks_per_ms());
    local.timer_deadline_ns.store(now.saturating_add(interval), Ordering::Relaxed);
    write(REG_TIMER_INIT, u64::from(ticks));
}

/// Stops this core's tick. A core that a Hard-RT thread has claimed also gives its device
/// interrupts away here; the handoff then takes what is still pending, before the RT entry.
pub fn timer_mask() {
    if let Some(local) = percpu::try_cpu_local() {
        if local.runtime_state() == CpuRuntimeState::Draining {
            crate::dev::pci::evacuate_interrupts(local.id());
        }
        local.timer_enabled.store(false, Ordering::Relaxed);
        local.timer_deadline_ns.store(u64::MAX, Ordering::Relaxed);
    }
    write(REG_LVT_TIMER, LVT_MASKED);
    write(REG_TIMER_INIT, 0);
}

/// Free-runs the timer from its maximum count (calibration).
pub fn timer_start_calibration() {
    write(REG_TIMER_DIV, TIMER_DIV_16);
    write(REG_LVT_TIMER, LVT_MASKED);
    write(REG_TIMER_INIT, u64::from(u32::MAX));
}

pub fn timer_elapsed_since_calibration_start() -> u64 {
    u64::from(u32::MAX) - (read(REG_TIMER_CUR) & 0xFFFF_FFFF)
}

// The selector and window form one transaction. Keep the whole redirection
// update under that lock too, so another CPU cannot unmask a half-written pair.
struct IoWindow {
    routes: [Option<u32>; super::idt::IRQ_LINES],
}

static IOAPIC: RankedKLock<IoWindow, { rank::IRQ_DEV }> = RankedKLock::new(IoWindow {
    routes: [Some(0); super::idt::IRQ_LINES],
});

impl IoWindow {
    fn read(&mut self, base: u64, reg: u32) -> u32 {
        // SAFETY: mapped IOAPIC page, exclusive selector access.
        unsafe {
            (base as *mut u32).write_volatile(reg);
            ((base + 0x10) as *const u32).read_volatile()
        }
    }

    fn write(&mut self, base: u64, reg: u32, value: u32) {
        // SAFETY: mapped IOAPIC page, exclusive selector access.
        unsafe {
            (base as *mut u32).write_volatile(reg);
            ((base + 0x10) as *mut u32).write_volatile(value);
        }
    }
}

/// HAL callers already pass GSIs. Apply each ISA override to its destination.
pub fn set_overrides(isos: &[MadtIso]) {
    let mut io = IOAPIC.lock();
    for iso in isos.iter().filter(|i| i.bus == 0) {
        if let Some(route) = io.routes.get_mut(iso.gsi as usize) {
            *route = interrupt_policy::redirection(iso.flags, false);
        }
    }
}

pub fn set_sci_route(gsi: u32, flags: u16) -> Result<(bool, bool), HalError> {
    let bits = interrupt_policy::redirection(flags, true).ok_or(HalError::InvalidArg)?;
    *IOAPIC.lock().routes.get_mut(gsi as usize).ok_or(HalError::Unsupported)? = Some(bits);
    Ok((bits & (1 << 13) != 0, bits & (1 << 15) != 0))
}

/// Maps one IOAPIC (uncached) and masks every pin of it. `gsi_base` is the first global
/// interrupt it serves. Returns the number of pins.
pub fn init_ioapic(phys: u64, gsi_base: u32) -> Result<u32, HalError> {
    let slot = IOAPIC_COUNT.load(Ordering::Acquire) as usize;
    let Some(ioapic) = IOAPICS.get(slot) else { return Err(HalError::NoSpace) };
    let va = crate::mm::vmm::map_mmio(phys, 4096, PageFlags::CACHE_UC)?;
    let mut window = IOAPIC.lock();
    let pins = ((window.read(va, 0x01) >> 16) & 0xFF) + 1;
    if 0x10 + 2 * pins > 256 {
        return Err(HalError::InvalidArg);
    }
    for pin in 0..pins {
        window.write(va, 0x10 + pin * 2, 1 << 16);
        window.write(va, 0x11 + pin * 2, 0);
    }
    ioapic.va.store(va, Ordering::Relaxed);
    ioapic.gsi_base.store(gsi_base, Ordering::Relaxed);
    ioapic.pins.store(pins, Ordering::Relaxed);
    IOAPIC_COUNT.store(slot as u32 + 1, Ordering::Release);
    Ok(pins)
}

/// The IOAPIC that serves global interrupt `gsi`: its registers and the pin.
fn ioapic_pin(gsi: u32) -> Option<(u64, u32)> {
    IOAPICS[..IOAPIC_COUNT.load(Ordering::Acquire) as usize].iter().find_map(|io| {
        let pin = gsi.checked_sub(io.gsi_base.load(Ordering::Relaxed))?;
        (pin < io.pins.load(Ordering::Relaxed)).then(|| (io.va.load(Ordering::Relaxed), pin))
    })
}

/// The APIC id device interrupts are sent to: the boot core's, when a pin or a message can
/// name it.
pub fn device_irq_target() -> Option<u32> {
    let id = percpu::cpu(0).apic_id.load(Ordering::Relaxed);
    (id <= MAX_DEVICE_IRQ_APIC_ID).then_some(id)
}

/// Where each message-signalled vector goes. Whoever writes a message's destination, or masks
/// it for good, holds this lock across the device writes and the update here.
pub static STEERING: RankedKLock<Steering<MSIX_VECTORS>, { rank::IRQ_DEV }> = RankedKLock::new(Steering::new());

/// The cores as `Steering::pick` weighs them. A core's claim by a Hard-RT thread is visible here
/// before that core comes for `STEERING` to give its vectors away, so a vector aimed under the
/// lock either avoids the core or is moved off it.
pub fn irq_cores() -> impl Iterator<Item = IrqCore> {
    let boot = percpu::cpu(0).phys_core_id.load(Ordering::Relaxed);
    (0..percpu::cpu_count()).map(move |core| {
        let c = percpu::cpu(core);
        IrqCore {
            core,
            eligible: c.online.load(Ordering::Acquire) && c.runtime_state() == CpuRuntimeState::OsJit
                && c.apic_id.load(Ordering::Relaxed) <= MAX_DEVICE_IRQ_APIC_ID,
            beside_boot: c.phys_core_id.load(Ordering::Relaxed) == boot,
        }
    })
}

/// The platform interrupt controller as the HAL sees it: local APIC plus IOAPIC.
pub struct PlatformIrqController;

impl IrqController for PlatformIrqController {
    unsafe fn init(&self) -> Result<(), HalError> {
        init_local();
        Ok(())
    }
    fn ack(&self) -> Option<u32> {
        None // the CPU delivers the vector itself; there is no acknowledge register to read
    }
    fn eoi(&self, _irq: u32) {
        eoi()
    }
    /// Routes global interrupt `irq` to vector `0x40 + irq` on the boot core and unmasks it,
    /// on whichever IOAPIC has its pin.
    fn enable(&self, irq: u32) {
        // Only the lines the interrupt table has a vector for; the others stay masked.
        if (irq as usize) >= super::idt::IRQ_LINES {
            return;
        }
        if let (Some((base, pin)), Some(target)) = (ioapic_pin(irq), device_irq_target()) {
            let mut io = IOAPIC.lock();
            let Some(bits) = io.routes[irq as usize] else { return };
            let reg = 0x10 + pin * 2;
            io.write(base, reg, 1 << 16);
            io.write(base, reg + 1, target << 24);
            io.write(base, reg, bits | (u32::from(super::idt::VEC_IRQ_BASE) + irq));
        }
    }
    fn disable(&self, irq: u32) {
        if let Some((base, pin)) = ioapic_pin(irq) {
            IOAPIC.lock().write(base, 0x10 + pin * 2, 1 << 16);
        }
    }
    fn send_ipi(&self, target_core: u32, vector: u8) {
        send_ipi(target_core, vector)
    }
}
