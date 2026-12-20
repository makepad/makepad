//! Fixed ACPI power hardware. Boot supplies the FADT registers and the evaluated DSDT/SSDT
//! sleep types. Only init maps MMIO. The SCI and shutdown paths use the published mappings.
use super::{apic, cli, cpuid, halt_forever, outb, percpu, smp, time, watchdog, RankedKLock, RacyCell};
use core::arch::asm;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use makepad_os_core::acpi::{AcpiGas, MadtIso, GAS_SPACE_IO, GAS_SPACE_MEMORY};
use makepad_os_core::acpi_aml::S5SleepTypes;
use makepad_os_core::hal::{HalError, IrqController, PageFlags};
use makepad_os_core::lockdep::rank;
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::virtio::{VirtioInputEvent, EV_KEY, EV_SYN};

const SCI_EN: u16 = 1;
const PWRBTN: u16 = 1 << 8;
const WAK_STS: u16 = 1 << 15;
const SLP_EN: u16 = 1 << 13;
const SLP_TYP: u16 = 7 << 10;

/// An optional B block is independent of the A block. Event lengths cover both STS and EN.
#[derive(Clone, Copy)]
pub struct FixedBlocks {
    pub pm1a_cnt: AcpiGas,
    pub pm1b_cnt: Option<AcpiGas>,
    pub pm1a_evt: Option<AcpiGas>,
    pub pm1b_evt: Option<AcpiGas>,
    pub pm1_evt_len: u8,
    pub smi_cmd_port: u16,
    pub acpi_enable: u8,
}

#[allow(dead_code)] // Constructed from the decoded FADT by the boot integration.
pub enum SleepRegisters {
    Fixed(FixedBlocks),
    Reduced { control: AcpiGas, status: Option<AcpiGas> },
}

#[derive(Clone, Copy)]
enum Register {
    Port(u16),
    Memory(u64),
}

impl Register {
    fn map(gas: AcpiGas, bytes: u8, span: u8) -> Result<Self, HalError> {
        let address = gas.address;
        if gas.bit_width < bytes * 8 || address == 0 || span < bytes {
            return Err(HalError::InvalidArg);
        }
        let last = address.checked_add(u64::from(span) - 1).ok_or(HalError::InvalidArg)?;
        match gas.space {
            GAS_SPACE_IO if last <= u64::from(u16::MAX) => Ok(Self::Port(address as u16)),
            GAS_SPACE_MEMORY if address % u64::from(bytes) == 0 => {
                crate::mm::vmm::map_mmio(address, usize::from(span), PageFlags::CACHE_UC).map(Self::Memory)
            }
            _ => Err(HalError::Unsupported),
        }
    }

    fn offset(self, bytes: u8) -> Self {
        match self {
            Self::Port(port) => Self::Port(port + u16::from(bytes)),
            Self::Memory(va) => Self::Memory(va + u64::from(bytes)),
        }
    }

    fn read16(self) -> u16 {
        match self {
            Self::Port(port) => {
                let value;
                unsafe { asm!("in ax, dx", in("dx") port, out("ax") value, options(nostack, preserves_flags)) }
                value
            }
            Self::Memory(va) => unsafe { (va as *const u16).read_volatile() },
        }
    }

    fn write16(self, value: u16) {
        match self {
            Self::Port(port) => unsafe {
                asm!("out dx, ax", in("dx") port, in("ax") value, options(nostack, preserves_flags))
            },
            Self::Memory(va) => unsafe { (va as *mut u16).write_volatile(value) },
        }
    }

    fn write8(self, value: u8) {
        match self {
            Self::Port(port) => outb(port, value),
            Self::Memory(va) => unsafe { (va as *mut u8).write_volatile(value) },
        }
    }
}

#[derive(Clone, Copy)]
struct EventBlock {
    status: Register,
    enable: Register,
}

impl EventBlock {
    fn map(gas: AcpiGas, len: u8) -> Result<Self, HalError> {
        // PM1 status and enable are equal-sized banks. Both accesses below are aligned words.
        if len < 4 || len % 2 != 0 || (gas.space == GAS_SPACE_MEMORY && (len / 2) % 2 != 0) {
            return Err(HalError::InvalidArg);
        }
        let status = Register::map(gas, 2, len)?;
        Ok(Self { status, enable: status.offset(len / 2) })
    }
}

#[derive(Clone, Copy)]
enum Mapped {
    Fixed { a: Register, b: Option<Register>, events: [Option<EventBlock>; 2] },
    Reduced { control: Register, status: Option<Register> },
}

impl Mapped {
    fn prepare(registers: SleepRegisters) -> Result<Self, HalError> {
        match registers {
            SleepRegisters::Fixed(f) => {
                let a = Register::map(f.pm1a_cnt, 2, 2)?;
                let b = f.pm1b_cnt.map(|g| Register::map(g, 2, 2)).transpose()?;
                let map_event = |g| EventBlock::map(g, f.pm1_evt_len);
                let events = [f.pm1a_evt.map(map_event).transpose()?, f.pm1b_evt.map(map_event).transpose()?];
                if a.read16() & SCI_EN == 0 {
                    if f.smi_cmd_port == 0 || f.acpi_enable == 0 {
                        return Err(HalError::Unsupported);
                    }
                    outb(f.smi_cmd_port, f.acpi_enable);
                    poll_bounded(
                        time::monotonic_ns, 3_000_000_000, 30_001,
                        || Ok((a.read16() & SCI_EN != 0).then_some(())),
                        || time::delay_us(100),
                    ).map_err(|_| HalError::Io)?;
                }
                Ok(Self::Fixed { a, b, events })
            }
            SleepRegisters::Reduced { control, status } => Ok(Self::Reduced {
                control: Register::map(control, 1, 1)?,
                status: status.map(|g| Register::map(g, 1, 1)).transpose()?,
            }),
        }
    }

    fn enter_s5(self, types: S5SleepTypes) {
        match self {
            Self::Fixed { a, b, events } => {
                for evt in events.into_iter().flatten() {
                    evt.status.write16(WAK_STS);
                }
                let control = |reg: Register, typ| (reg.read16() & !(SLP_EN | SLP_TYP)) | (u16::from(typ) << 10);
                let a_value = control(a, types.slp_typ_a);
                let b_value = b.map(|reg| (reg, control(reg, types.slp_typ_b)));
                // Program both types before the first SLP_EN can take effect.
                a.write16(a_value);
                if let Some((reg, value)) = b_value {
                    reg.write16(value);
                }
                a.write16(a_value | SLP_EN);
                if let Some((reg, value)) = b_value {
                    reg.write16(value | SLP_EN);
                }
            }
            Self::Reduced { control, status } => {
                if let Some(reg) = status {
                    reg.write8(1 << 7);
                }
                control.write8((types.slp_typ_a << 2) | (1 << 5));
            }
        }
    }
}

// One boot-time writer, then immutable until reset. Readers never take a lock.
static STATE: AtomicU8 = AtomicU8::new(0);
static POWER: RacyCell<Option<(Mapped, Option<S5SleepTypes>)>> = RacyCell::new(None);
static POWERING_OFF: AtomicBool = AtomicBool::new(false);
static POWER_BUTTON_SEQ: AtomicU64 = AtomicU64::new(0);
static BUTTON_EVENTS_READ: RankedKLock<u64, { rank::IRQ_DEV }> = RankedKLock::new(0);
static SCI_GSI: AtomicU32 = AtomicU32::new(u32::MAX);

/// Called after timer calibration. The table walker resolves extended GAS vs legacy addresses
/// and passes zero-offset registers of the indicated width. A missing _S5_ still allows SCI.
#[allow(dead_code)] // Boot and PAL integration is in Slice 3B.
pub fn init(registers: SleepRegisters, types: Option<S5SleepTypes>) -> Result<(), HalError> {
    if time::tsc_khz() == 0 || types.is_some_and(|t| t.slp_typ_a > 7 || t.slp_typ_b > 7) {
        return Err(HalError::InvalidArg);
    }
    STATE.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).map_err(|_| HalError::AlreadyMapped)?;
    match Mapped::prepare(registers) {
        Ok(mapped) => {
            // SAFETY: this is the only writer to claim state 1. Readers require state 2.
            unsafe {
                *POWER.get() = Some((mapped, types));
            }
            STATE.store(2, Ordering::Release);
            Ok(())
        }
        Err(e) => {
            STATE.store(0, Ordering::Release);
            Err(e)
        }
    }
}

fn power() -> Option<(Mapped, Option<S5SleepTypes>)> {
    if STATE.load(Ordering::Acquire) != 2 {
        return None;
    }
    // SAFETY: the release publication is final; no writer can claim this cell again.
    unsafe { *POWER.get() }
}

/// Installs the fixed power button only when the FADT advertises one. The platform callback
/// receives (GSI, active_low, level_triggered, handler). It installs the handler before unmasking.
#[allow(dead_code)]
pub fn enable_power_button(
    sci_int: u16,
    overrides: &[MadtIso],
    route: impl FnOnce(u32, bool, bool, fn()) -> Result<(), HalError>,
) -> Result<(), HalError> {
    let Some((Mapped::Fixed { events, .. }, _)) = power() else { return Err(HalError::Unsupported) };
    if events.iter().all(Option::is_none) {
        return Err(HalError::NotFound);
    }
    let iso = overrides.iter().find(|i| i.bus == 0 && u16::from(i.source_irq) == sci_int);
    let (gsi, flags) = iso.map_or((u32::from(sci_int), 0), |i| (i.gsi, i.flags));
    let (low, level) = apic::set_sci_route(gsi, flags)?;
    // No PM1 events other than the fixed button have a consumer. Disable
    // them before unmasking the pin, leaving their latched status intact.
    for evt in events.into_iter().flatten() {
        evt.enable.write16(0);
        evt.status.write16(PWRBTN);
    }
    SCI_GSI.store(gsi, Ordering::Release);
    route(gsi, low, level, on_sci)?;
    for evt in events.into_iter().flatten() {
        evt.enable.write16(PWRBTN);
    }
    Ok(())
}

fn on_sci() {
    let Some((Mapped::Fixed { events, .. }, _)) = power() else { return };
    let mut pressed = false;
    for evt in events.into_iter().flatten() {
        let enabled = evt.enable.read16();
        if enabled & !PWRBTN != 0 {
            evt.enable.write16(enabled & PWRBTN);
        }
        if evt.status.read16() & enabled & PWRBTN != 0 {
            evt.status.write16(PWRBTN); // Only this RW1C bit, before the dispatcher's EOI.
            pressed = true;
        }
    }
    if pressed {
        POWER_BUTTON_SEQ.fetch_add(1, Ordering::Release);
        crate::dev::input::notify();
    } else {
        // An unowned source (e.g. a GPE) can keep the level asserted.
        // Mask the pin before EOI rather than repeatedly taking the SCI.
        apic::PlatformIrqController.disable(SCI_GSI.load(Ordering::Acquire));
    }
}

#[allow(dead_code)]
pub fn power_button_count() -> u32 {
    POWER_BUTTON_SEQ.load(Ordering::Acquire) as u32
}

/// Input multiplexer drain. A press produces KEY_POWER followed by SYN_REPORT, even if the
/// reader only has room for one record. The interrupt side only increments a counter.
#[allow(dead_code)]
pub fn poll_button_events(out: &mut [VirtioInputEvent]) -> usize {
    let (first, n) = {
        let mut read = BUTTON_EVENTS_READ.lock();
        let produced = POWER_BUTTON_SEQ.load(Ordering::Acquire).wrapping_mul(2);
        let first = *read;
        let n = out.len().min(produced.wrapping_sub(first) as usize);
        *read = first.wrapping_add(n as u64);
        (first, n)
    };
    for (i, dest) in out[..n].iter_mut().enumerate() {
        *dest = if first.wrapping_add(i as u64) & 1 == 0 {
            VirtioInputEvent::new(EV_KEY, 116, 1)
        } else {
            VirtioInputEvent::new(EV_SYN, 0, 0)
        };
    }
    n
}

#[allow(dead_code)]
pub fn power_off() -> ! {
    if POWERING_OFF.swap(true, Ordering::AcqRel) {
        smp::park_this_core_forever();
    }
    if percpu::ready_here() {
        crate::sched::preempt_disable();
    }
    watchdog::system_disarm();
    let (parked, expected) = smp::park_other_cores_for_halt(500_000_000);
    cli();
    apic::timer_mask();
    crate::record_fatal(|w| {
        let _ = writeln!(w, "[POWER] ACPI S5 shutdown (parked {parked}/{expected})");
    });
    crate::dev::quiesce();
    if let Some((mapped, Some(types))) = power() {
        mapped.enter_s5(types);
    }
    time::delay_us(200_000);
    if cpuid(1, 0).2 & (1 << 31) != 0 {
        // QEMU ICH9 and PIIX4, then the Makepad VMM / QEMU isa-debug-exit device.
        Register::Port(0x604).write16(0x2000);
        Register::Port(0xB004).write16(0x2000);
        outb(0xF4, 0x10);
    }
    halt_forever()
}
