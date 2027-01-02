//! Apple external interrupt delivery and the independent per-CPU FIQ sources.
use super::apple_boot::{apple_hw::Regs, apple_m0_contract::effective_aic_event, apple_wdt::fatal_fault};
use super::apple_boot::{apple_smp, apple_wdt};
use super::RacyCell;
use core::arch::asm;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use makepad_os_apple_core::apple_silicon::{fast_ipi_target, timer_fiq_pending, AicGen, AicLayout, AicNode};
use makepad_os_core::{hal::{HalError, IrqController}, timer::SpuriousIrqs};

static LIVE_IPI_PTR: AtomicPtr<IpiTarget> = AtomicPtr::new(core::ptr::null_mut());
static LIVE_IPI_LEN: AtomicUsize = AtomicUsize::new(0);
static FIQ_SPURIOUS: [SpuriousIrqs; super::MAX_CPUS] = [const { SpuriousIrqs::new() }; super::MAX_CPUS];

/// Registers the active Apple fast-IPI target table so `sched_arm64` can deliver reschedule/kick IPIs.
pub fn register_live_ipi_targets(targets: &'static [IpiTarget]) {
    LIVE_IPI_LEN.store(targets.len(), Ordering::Release);
    LIVE_IPI_PTR.store(targets.as_ptr() as *mut IpiTarget, Ordering::Release);
}

/// Sends an Apple fast IPI to `slot` with `vector` set in its inbox.
pub fn send_ipi_slot(slot: usize, vector: u8) -> bool {
    let ptr = LIVE_IPI_PTR.load(Ordering::Acquire);
    let len = LIVE_IPI_LEN.load(Ordering::Acquire);
    if ptr.is_null() || slot >= len {
        return false;
    }
    // SAFETY: `register_live_ipi_targets` stores a `'static` slice.
    let targets = unsafe { core::slice::from_raw_parts(ptr, len) };
    let target = &targets[slot];
    target.vectors[usize::from(vector / 64)].fetch_or(1 << (vector % 64), Ordering::Release);
    send_fast_ipi(target.mpidr());
    true
}

/// Kernel slot order is the order of this slice. Each online CPU owns one inbox. Repeated
/// sends of the same vector coalesce while the hardware doorbell is pending.
pub struct IpiTarget {
    mpidr: AtomicU64,
    vectors: [AtomicU64; 4],
}
impl IpiTarget {
    pub fn new(mpidr: u64) -> Self {
        Self { mpidr: AtomicU64::new(mpidr), vectors: [const { AtomicU64::new(0) }; 4] }
    }

    pub fn mpidr(&self) -> u64 { self.mpidr.load(Ordering::Acquire) }
    pub fn set_mpidr(&self, mpidr: u64) { self.mpidr.store(mpidr, Ordering::Release); }

    pub fn take_vectors(&self, mut handle: impl FnMut(u8)) {
        for i in 0..self.vectors.len() {
            let mut pending = self.vectors[i].swap(0, Ordering::Acquire);
            // One step per bit of the snapshot just taken.
            for _ in 0..u64::BITS {
                if pending == 0 { break; }
                handle((64 * i + pending.trailing_zeros() as usize) as u8);
                pending &= pending - 1;
            }
        }
    }
}

pub struct AppleAic<'a> {
    base: Regs,
    event: Regs,
    gen: AicGen,
    pub layout: AicLayout,
    online: &'a [IpiTarget],
}

#[path = "apple_media_irq.rs"]
pub(super) mod media;

impl<'a> AppleAic<'a> {
    pub(super) fn publish_controller(&self) {
        if self.gen == AicGen::V3 {
            media::publish(self);
        }
    }

    /// Slot zero is the boot CPU. All controller accesses use guarded Device mappings.
    pub fn probe(node: AicNode, online: &'a [IpiTarget]) -> Option<Self> {
        if online.is_empty() || node.registers.base & 3 != 0 || node.registers.size < 0x18 {
            return None;
        }
        let reg_len = u32::try_from(node.registers.size).ok()?;
        let base = Regs::map(node.registers.base, reg_len).ok()?;
        let info1 = base.read(4).ok()?;
        let info3 = if node.gen == AicGen::V1 { 0 } else { base.read(0x0c).ok()? };
        let layout = AicLayout::from_info(node.gen, info1, info3)?;
        let last = (layout.die_count - 1) << 16 | (layout.lines - 1);
        if layout.mask_word(last, false)?.0 + 4 > node.registers.size {
            return None;
        }
        let ev = effective_aic_event(node)?;
        let event = if ev.base >= node.registers.base && ev.base.checked_add(ev.size)? <= node.registers.base.checked_add(node.registers.size)? {
            base.sub((ev.base - node.registers.base) as u32, 4)
        } else {
            Regs::map(ev.base, 4).ok()?
        };
        Some(Self { base, event, gen: node.gen, layout, online })
    }
    fn mask(&self, irq: u32, masked: bool) {
        if let Some((addr, bit)) = self.layout.mask_word(irq, masked) {
            let _ = self.base.write(addr as u32, bit);
        }
    }
}

impl IrqController for AppleAic<'_> {
    unsafe fn init(&self) -> Result<(), HalError> {
        // The global mask and config banks are shared. A secondary must leave live IRQs enabled.
        if self.gen == AicGen::V1 {
            self.base.write(0x2024, 0x8000_0001).map_err(|_| HalError::Io)?; // use fast IPIs instead of the legacy IRQ doorbells
        }
        if current_mpidr() != self.online[0].mpidr() {
            super::vectors::register_fiq_handler(handle_fiq);
            return Ok(());
        }
        for die in 0..self.layout.die_count {
            for line in (0..self.layout.lines).step_by(32) {
                let (off, _) = self.layout.mask_word(die << 16 | line, true).ok_or(HalError::Corrupt)?;
                self.base.write(off as u32, u32::MAX).map_err(|_| HalError::Io)?;
            }
        }
        let cfg = if self.gen == AicGen::V1 { 0x10 } else { 0x14 };
        self.base.update(cfg, 1, 1).map_err(|_| HalError::Io)?;
        asm!("dsb sy", options(nostack));
        super::vectors::register_fiq_handler(handle_fiq);
        Ok(())
    }
    #[cfg_attr(relax, makepad::irq_context)]
    fn ack(&self) -> Option<u32> {
        self.layout.decode_event(self.event.read(0).ok()?)
    }
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "inline asm: system register access"))]
    #[cfg_attr(relax, makepad::irq_context)]
    fn eoi(&self, irq: u32) {
        // Reading the event masked the line. The caller has now cleared its source.
        unsafe { asm!("dsb sy", options(nostack)) }
        self.mask(irq, false)
    }
    fn enable(&self, irq: u32) {
        if self.gen == AicGen::V1 && irq < self.layout.lines {
            let Ok(cpu) = self.base.read(0x2000) else { return };
            if let Some(target) = 1u32.checked_shl(cpu) {
                if self.base.write(0x3000 + 4 * irq, target).is_err() { return; }
            }
        }
        self.mask(irq, false)
    }
    fn disable(&self, irq: u32) {
        self.mask(irq, true)
    }
    fn send_ipi(&self, target_core: u32, vector: u8) {
        if let Some(target) = self.online.get(target_core as usize) {
            target.vectors[usize::from(vector / 64)].fetch_or(1 << (vector % 64), Ordering::Release);
            send_fast_ipi(target.mpidr());
        }
    }
}

pub fn current_mpidr() -> u64 {
    let mpidr: u64;
    unsafe {
        asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack));
    }
    mpidr & 0xff_00ff_ffff
}

// IPI_RR_LOCAL_EL1 and IPI_RR_GLOBAL_EL1. Publish the inbox before ringing the doorbell.
#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "inline asm: barrier and the fast-IPI register write"))]
fn send_fast_ipi(dest: u64) {
    unsafe {
        let (local, operand) = fast_ipi_target(current_mpidr(), dest);
        if local {
            asm!("dsb sy", "msr S3_5_C15_C0_0, {}", "isb", in(reg) operand, options(nostack));
        } else {
            asm!("dsb sy", "msr S3_5_C15_C0_1, {}", "isb", in(reg) operand, options(nostack));
        }
    }
}

#[derive(Default)]
pub struct FiqSources {
    pub virtual_timer: bool,
    pub physical_timer: bool,
    pub ipi: bool,
    pub ipi_status: u64,
}

/// The EL0 timer names select CNTHV/CNTHP on a VHE host. Only the guest EL02
/// timers are gated by VM_TMR_FIQ_ENA_EL2, which the world switch restores on exit.
/// Sample all FIQ sources: two timers and a fast IPI may coincide. Mask asserted timers
/// until their owner rearms the compare value. IPI status is write-one-to-clear.
#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "inline asm: system register access"))]
#[cfg_attr(relax, makepad::irq_context)]
pub fn take_fiq(fast_ipi: bool) -> FiqSources {
    let (v, p): (u64, u64);
    let mut ipi: u64 = 0;
    unsafe {
        asm!("mrs {}, cntv_ctl_el0", "mrs {}, cntp_ctl_el0", out(reg) v, out(reg) p, options(nomem, nostack));
        if fast_ipi {
            // IPI_SR_EL1
            asm!("mrs {}, S3_5_C15_C1_1", out(reg) ipi, options(nomem, nostack));
        }
        let sources = FiqSources { virtual_timer: timer_fiq_pending(v), physical_timer: timer_fiq_pending(p), ipi: ipi & 1 != 0, ipi_status: ipi };
        if sources.virtual_timer {
            asm!("msr cntv_ctl_el0, {}", in(reg) (v | 2), options(nostack));
        }
        if sources.physical_timer {
            asm!("msr cntp_ctl_el0, {}", in(reg) (p | 2), options(nostack));
        }
        if sources.ipi {
            asm!("msr S3_5_C15_C1_1, {}", in(reg) 1u64, options(nostack));
        }
        asm!("isb", options(nostack));
        sources
    }
}

/// Registers the Apple timer & fast-IPI FIQ handler with `vectors.rs`.
pub fn install_fiq_handler() {
    super::vectors::register_fiq_handler(handle_fiq);
}

/// Full-kernel FIQ dispatcher registered with `vectors.rs` when `AppleAic::init` runs.
/// Drains pending Apple timer & fast-IPI FIQ sources and hands off to `sched_arm64::after_irq`.
#[cfg_attr(relax, makepad::irq_context)]
fn handle_fiq(frame: &mut super::vectors::TrapFrame) {
    let slot = super::core_index();
    apple_smp::stop_if_requested(slot);
    let sources = take_fiq(true);
    if !sources.ipi && !sources.physical_timer && !sources.virtual_timer {
        if slot < super::MAX_CPUS && FIQ_SPURIOUS[slot].note(super::timer::monotonic_ns()) {
            apple_wdt::fatal_fiq_storm(slot, frame.elr);
        }
        return;
    }
    if slot < super::MAX_CPUS {
        FIQ_SPURIOUS[slot].served();
    }
    if sources.ipi {
        let ptr = LIVE_IPI_PTR.load(Ordering::Acquire);
        let len = LIVE_IPI_LEN.load(Ordering::Acquire);
        if !ptr.is_null() && slot < len {
            // SAFETY: `register_live_ipi_targets` stores a `'static` slice.
            let target = unsafe { &*ptr.add(slot) };
            // `after_irq` looks at every other request, whichever vector brought it.
            target.take_vectors(|vector| if vector == super::irq::SGI_RESCHED { super::sched_arm64::request_resched() });
        }
    }
    if sources.physical_timer {
        super::timer::on_tick();
    }
    super::apple_boot::apple_jit::note_clock_demand();
    super::sched_arm64::after_irq(frame);
}

#[repr(C, align(16))]
struct FaultStack([u8; 16384]);
static APPLE_FAULT_STACK: RacyCell<FaultStack> = RacyCell::new(FaultStack([0; 16384]));
static FAULT_STACK_CLAIMED: AtomicU32 = AtomicU32::new(0);

// Under VHE, the EL1 exception register names here select the host EL2 registers.
// During early boot Rust always runs with IRQ and FIQ masked. The only interruption
// point is this leaf wait function. An IRQ or FIQ returns to its caller with the vector
// kind in x0 and DAIF masked again. An interrupt that was already pending skips WFI.
// The veneer clobbers only caller-saved x0 and x1. Synchronous faults never resume.
core::arch::global_asm!(
    r#"
    .text
    .balign 2048
    .global mkp_apple_vectors
mkp_apple_vectors:
    .irp slot,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        .balign 128
        .if (\slot % 4) == 1
        b .Lapple_irq
        .elseif (\slot % 4) == 2
        b .Lapple_fiq
        .else
        mov x4, #\slot
        b mkp_apple_fault
        .endif
    .endr
    .balign 128
    .global mkp_apple_fault
mkp_apple_fault:
    msr daifset, #0xf
    mrs x0, esr_el1
    mrs x1, elr_el1
    mrs x2, far_el1
    mrs x3, spsr_el1
    mrs x5, tpidr_el1
    mov x6, x30
    mov x7, sp
    // Claim the emergency stack before calling Rust, even on a nested or simultaneous fault.
    adrp x9, {claimed}
    add x9, x9, :lo12:{claimed}
2:  ldaxr w10, [x9]
    cbnz w10, 1f
    mov w10, #1
    stxr w11, w10, [x9]
    cbnz w11, 2b
    ldr x9, ={fault_stack}
    add x9, x9, #16384
    mov sp, x9
    bl {fatal_fault}
1:  // No stack is safe here. Request an immediate WD1 bite on the pre-mapped window.
    clrex
    adrp x9, {wdt}
    add x9, x9, :lo12:{wdt}
    ldar x9, [x9]
    cbz x9, 3f
    mov w10, #1
    str wzr, [x9, #0x1c]
    str wzr, [x9, #0x10]
    str w10, [x9, #0x14]
    str w10, [x9, #0x18]
    mov w10, #4
    str w10, [x9, #0x1c]
    str wzr, [x9, #0x10]
    dsb sy
3:  wfe
    b 3b
.Lapple_irq:
    mov w0, #1
    b .Lapple_return
.Lapple_fiq:
    mov w0, #2
.Lapple_return:
    mrs x1, spsr_el1
    orr x1, x1, #0xc0
    msr spsr_el1, x1
    adr x1, .Lwait_return
    msr elr_el1, x1
    eret
    .global mkp_apple_wait_event
mkp_apple_wait_event:
    cbz w0, 4f
    msr daifclr, #2
4:  msr daifclr, #1
    isb
    // Use `wfe` rather than `wfi`: on locked Apple M4+, `wfi` enters deep sleep and drops
    // architectural CPU state without firmware resume support.
    wfe
    msr daifset, #3
    mov w0, #0
.Lwait_return:
    ret
    .ltorg
"#,
    wdt = sym apple_wdt::WDT_VA,
    claimed = sym FAULT_STACK_CLAIMED, fault_stack = sym APPLE_FAULT_STACK, fatal_fault = sym fatal_fault,
);

extern "C" {
    /// Called only from the boot CPU with the Apple early vectors installed and DAIF.I/F set.
    pub fn mkp_apple_wait_event(external_irqs: bool) -> u32;
}
