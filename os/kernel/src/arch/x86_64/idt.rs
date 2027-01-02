//! The 256-entry IDT: integer-only naked entry stubs, the common trap frame, and dispatch.
//!
//! Every vector arrives on a stack of its core that is always mapped: faults on IST4,
//! interrupts on IST5, and dedicated slots for #DF, NMI and #MC. That is what the resident JIT image needs. Its threads run
//! in ring 0 on demand-paged stacks, in code built for the System V ABI, which keeps live data
//! in the 128 bytes below its stack pointer (the red zone): a frame the CPU pushed there would
//! destroy that data, and a push onto a page that is not there yet would be a fault inside the
//! delivery of an interrupt. So the CPU pushes elsewhere, and the entry stub then moves the
//! frame (`x64_trap_stage`):
//!
//! * an interrupt's frame goes to the interrupted stack, below the red zone, and is handled
//!   there: the handler may switch threads, and the frame stays with its thread;
//! * an exception that is the kernel's own business (a page to bring in, a guarded probe, a
//!   fatal fault) is handled where it arrived;
//! * a fault of the image's code that the image handles itself goes, by way of the interrupt
//!   stack, to that thread's own fault stack, where the image's handler is called with
//!   interrupts on. The detour frees IST4 first, so the copy to the fault stack may itself
//!   bring pages in.

use super::context::{fpu_restore, fpu_save, FpuState};
use super::gdt::{FAULT_STACK_SIZE, KERNEL_CS, IRQ_STACK_SIZE};
use super::percpu::{self, cpu_local};
use super::uaccess::{self, VA_LOW_END};
use super::interrupt_policy::{DeviceFence, Vectors};
use super::{apic, cli, cpuid, read_cr2, read_cr3, sti, RacyCell, X64};
use core::arch::{asm, naked_asm};
use core::fmt::Write;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use makepad_os_core::abi::{FaultContext, PalFaultAction, PalFaultHandler, FAULT_VEC_KICK, JIT_FAULT_STACK, JIT_TCB_STACK_HI, JIT_TCB_STACK_LO};
use makepad_os_core::hal::RtFaultReason;
use makepad_os_core::lockdep::IrqDepthGuard;
use makepad_os_core::drv::irq::RouteId;
use makepad_os_core::rt::CpuRuntimeState;
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::slab::MAX_CPUS;

pub const VEC_BREAKPOINT: u64 = 0x03;
pub const VEC_NMI: u64 = 0x02;
pub const VEC_DOUBLE_FAULT: u64 = 0x08;
pub const VEC_GENERAL_PROTECTION: u64 = 0x0D;
pub const VEC_PAGE_FAULT: u64 = 0x0E;
pub use super::interrupt_policy::{
    msix_slot, Affinity, IRQ_LINES, MSIX_VECTORS, VEC_DEVICE_FENCE, VEC_HALT, VEC_HV_SYNC, VEC_ICACHE_SYNC, VEC_IRQ_BASE, VEC_MSIX_BASE, VEC_RESCHEDULE, VEC_SPURIOUS,
    VEC_TIMER, VEC_TLB_SHOOTDOWN, VEC_WATCHDOG,
};

/// Number of `int3` traps taken (the trap machinery's own liveness check).
pub static BP_HIT_COUNT: AtomicU64 = AtomicU64::new(0);

/// The handler of each external interrupt line (vectors 0x40..0x58), 0 = none.
static IRQ_HANDLERS: [AtomicUsize; IRQ_LINES] = [const { AtomicUsize::new(0) }; IRQ_LINES];
/// Interrupts that arrived on a line nobody handles.
pub static UNCLAIMED_IRQS: AtomicU64 = AtomicU64::new(0);

/// Sets the handler of external interrupt line `gsi`. It runs on the boot core with interrupts
/// off, between the interrupt and its EOI: it acknowledges its device and wakes a thread, and
/// leaves the work to that thread. `false` if the line does not exist or is taken.
pub fn register_irq(gsi: u32, handler: fn()) -> bool {
    (gsi as usize) < IRQ_LINES && IRQ_HANDLERS[gsi as usize].compare_exchange(0, handler as usize, Ordering::AcqRel, Ordering::Acquire).is_ok()
}

static MSIX: Vectors<MSIX_VECTORS> = Vectors::new();

/// Claims a free message-signalled vector for `handler`, which runs like a `register_irq`
/// handler (interrupts off, before the EOI), on whichever core the vector is sent to, and is
/// given `ctx`. The vector, or `None` when all are taken.
pub fn register_msix(handler: fn(u32), ctx: u32) -> Option<u8> {
    MSIX.claim(handler as usize, ctx).map(|slot| VEC_MSIX_BASE + slot as u8)
}

/// Gives back a vector `register_msix` handed out. Returns whether the vector was held. The
/// caller has masked it at its device and detached it from `apic::STEERING`.
///
/// Its handler is not called from here on, and the vector is free for another device only once
/// every core it was sent to has been drained; until then this waits, so the caller may sleep.
/// A core that does not drain in 2 s keeps the vector out of use for good.
pub fn unregister_msix(vector: u8) -> bool {
    let Some(slot) = msix_slot(vector).filter(|&slot| MSIX.retire(slot)) else { return false };
    let visited = apic::STEERING.lock().take_visited(slot);
    if (0..u64::BITS).filter(|core| visited >> core & 1 != 0).all(drain_core) {
        MSIX.free(slot);
    } else {
        kprintln!("[irq] vector {:#x} did not drain and stays out of use", vector);
    }
    true
}

/// MSI-X vectors handed out and not given back.
#[cfg(feature = "selftest")]
pub fn msix_vectors_in_use() -> usize {
    MSIX.in_use()
}

static FENCES: [DeviceFence; MAX_CPUS] = [const { DeviceFence::new() }; MAX_CPUS];

/// Waits until `core` has handled every device interrupt that was pending there when this was
/// called. The caller masked the source and read back from the device first, so that its last
/// message has reached the core. `false` after 2 s.
pub fn drain_core(core: u32) -> bool {
    let fence = &FENCES[core as usize];
    let mut request = None;
    poll_bounded(super::time::monotonic_ns, 2_000_000_000, 10_000_000, || {
        if let Some(request) = request {
            // A core that turns Hard-RT meanwhile takes what is pending first, but may close
            // its interrupts before the second fence that answers the request.
            let drained = fence.has_passed(request) || percpu::cpu(core).runtime_state() == CpuRuntimeState::HardRt;
            return Ok(drained.then_some(()));
        }
        // A claimed core gives its vectors away under this lock, and takes what is pending
        // after that. So a fence sent under it arrives before the core turns Hard-RT.
        let _steering = apic::STEERING.lock();
        match percpu::cpu(core).runtime_state() {
            CpuRuntimeState::HardRt => return Ok(Some(())), // drained on its way there
            CpuRuntimeState::Draining => {}
            _ => {
                request = Some(fence.request());
                apic::send_ipi(core, VEC_DEVICE_FENCE);
            }
        }
        Ok(None)
    }, crate::sched::yield_now).is_ok()
}

/// What the entry stubs leave on the stack, lowest address first.
#[repr(C)]
#[derive(Debug)]
pub struct TrapFrame {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub vector: u64,
    pub error_code: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

/// One entry stub per vector. The CPU pushes an error code for vectors 8, 10..=14, 17, 21, 29
/// and 30; every other stub pushes a zero in its place, so the frame has one shape.
#[unsafe(naked)]
unsafe extern "C" fn isr_stub<const N: usize>() {
    naked_asm!(
        ".if ({n} == 8) || ({n} == 10) || ({n} == 11) || ({n} == 12) || ({n} == 13) || ({n} == 14) || ({n} == 17) || ({n} == 21) || ({n} == 29) || ({n} == 30)",
        ".else",
        "push 0",
        ".endif",
        "push {n}",
        "jmp {common}",
        n = const N,
        common = sym common_trap_entry,
    )
}

#[unsafe(naked)]
unsafe extern "C" fn common_trap_entry() {
    naked_asm!(
        "push r15",
        "push r14",
        "push r13",
        "push r12",
        "push r11",
        "push r10",
        "push r9",
        "push r8",
        "push rbp",
        "push rdi",
        "push rsi",
        "push rdx",
        "push rcx",
        "push rbx",
        "push rax",
        "cld",
        // One stage per stack the frame visits: a stage either finishes the trap (0) or names
        // the address the frame continues at.
        "2:",
        "mov rdi, rsp",
        "mov rbp, rsp",
        "and rsp, -16",
        "call {stage}",
        "mov rsp, rbp",
        "test rax, rax",
        "jz 3f",
        "mov rsi, rsp",
        "mov rdi, rax",
        "mov ecx, 22", // the frame's 22 quadwords
        "rep movsq",
        "mov rsp, rax",
        "jmp 2b",
        "3:",
        "pop rax",
        "pop rbx",
        "pop rcx",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "pop rbp",
        "pop r8",
        "pop r9",
        "pop r10",
        "pop r11",
        "pop r12",
        "pop r13",
        "pop r14",
        "pop r15",
        "add rsp, 16",
        "iretq",
        stage = sym x64_trap_stage,
    )
}

type Stub = unsafe extern "C" fn();

macro_rules! stub_row {
    ($b:expr) => {
        [
            isr_stub::<{ $b }> as Stub,
            isr_stub::<{ $b + 1 }> as Stub,
            isr_stub::<{ $b + 2 }> as Stub,
            isr_stub::<{ $b + 3 }> as Stub,
            isr_stub::<{ $b + 4 }> as Stub,
            isr_stub::<{ $b + 5 }> as Stub,
            isr_stub::<{ $b + 6 }> as Stub,
            isr_stub::<{ $b + 7 }> as Stub,
            isr_stub::<{ $b + 8 }> as Stub,
            isr_stub::<{ $b + 9 }> as Stub,
            isr_stub::<{ $b + 10 }> as Stub,
            isr_stub::<{ $b + 11 }> as Stub,
            isr_stub::<{ $b + 12 }> as Stub,
            isr_stub::<{ $b + 13 }> as Stub,
            isr_stub::<{ $b + 14 }> as Stub,
            isr_stub::<{ $b + 15 }> as Stub,
        ]
    };
}

static STUBS: [[Stub; 16]; 16] = [
    stub_row!(0x00),
    stub_row!(0x10),
    stub_row!(0x20),
    stub_row!(0x30),
    stub_row!(0x40),
    stub_row!(0x50),
    stub_row!(0x60),
    stub_row!(0x70),
    stub_row!(0x80),
    stub_row!(0x90),
    stub_row!(0xA0),
    stub_row!(0xB0),
    stub_row!(0xC0),
    stub_row!(0xD0),
    stub_row!(0xE0),
    stub_row!(0xF0),
];

#[repr(C)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_high: u32,
    zero: u32,
}

impl IdtEntry {
    const EMPTY: Self = Self { offset_low: 0, selector: 0, ist: 0, type_attr: 0, offset_mid: 0, offset_high: 0, zero: 0 };

    fn interrupt_gate(handler: u64, ist: u8) -> Self {
        Self {
            offset_low: handler as u16,
            selector: KERNEL_CS,
            ist,
            type_attr: 0x8E, // present, ring 0, 64-bit interrupt gate
            offset_mid: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            zero: 0,
        }
    }
}

static IDT: RacyCell<[IdtEntry; 256]> = RacyCell::new([IdtEntry::EMPTY; 256]);

#[repr(C, packed)]
struct DescriptorPointer {
    limit: u16,
    base: u64,
}

/// Fills the shared IDT. The boot core calls this once, before any other core exists.
///
/// # Safety
/// Boot core only, interrupts off.
pub unsafe fn build() {
    let idt = &mut *IDT.get();
    for (vector, entry) in idt.iter_mut().enumerate() {
        // Nothing is ever pushed on the interrupted stack by the CPU (see the module comment).
        let ist = super::interrupt_policy::ist(vector as u8);
        *entry = IdtEntry::interrupt_gate(STUBS[vector / 16][vector % 16] as usize as u64, ist);
    }
}

/// Read-only `(base, limit)` descriptor for the shared IDT (used by VMX host-state setup).
pub fn idt_desc() -> (u64, u16) {
    (IDT.get() as u64, (core::mem::size_of::<[IdtEntry; 256]>() - 1) as u16)
}

/// Loads the shared IDT on the calling core.
pub fn load() {
    let ptr = DescriptorPointer { limit: (core::mem::size_of::<[IdtEntry; 256]>() - 1) as u16, base: IDT.get() as u64 };
    unsafe { asm!("lidt [{}]", in(reg) &ptr, options(readonly, nostack, preserves_flags)) }
}

/// What System V code may keep below its stack pointer.
const RED_ZONE: u64 = 128;
const FRAME_BYTES: u64 = core::mem::size_of::<TrapFrame>() as u64;
/// Set in a frame's `vector` once the frame has left the stack it arrived on.
const STAGE_MOVED: u64 = 1 << 32;
/// A fault stack with less than this left takes no further fault.
const FAULT_STACK_HEADROOM: u64 = 16 << 10;
/// What an interrupt's handler may use below its frame on the stack it interrupted (the
/// scheduler, a context switch, the delivery of a kick). A JIT thread's stack with less than
/// this above its guard takes no interrupt frame: see `interrupt_frame_target`.
const IRQ_STACK_HEADROOM: u64 = 16 << 10;

/// The image's fault handler (`KernelPalTable::install_fault_hook`), 0 = none.
static IMAGE_FAULT_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Sets the handler that faults and kicks of the resident JIT image's threads are handed to.
pub fn set_image_fault_hook(hook: PalFaultHandler) {
    IMAGE_FAULT_HOOK.store(hook as usize, Ordering::Release);
}

fn image_fault_hook() -> Option<PalFaultHandler> {
    match IMAGE_FAULT_HOOK.load(Ordering::Acquire) {
        0 => None,
        hook => Some(unsafe { core::mem::transmute::<usize, PalFaultHandler>(hook) }),
    }
}

fn on_stack(at: u64, top: u64, size: usize) -> bool {
    top != 0 && at < top && at >= top - size as u64
}

/// One stage of a trap, on the stack its frame is on right now. Returns 0 when the trap is
/// done (the stub returns to the interrupted code), or the address the stub moves the frame to
/// before it calls this again.
extern "C" fn x64_trap_stage(frame: &mut TrapFrame) -> u64 {
    let at = frame as *mut TrapFrame as u64;
    if frame.vector & STAGE_MOVED != 0 {
        frame.vector &= !STAGE_MOVED;
        if frame.vector >= 32 {
            interrupt(frame);
            return 0;
        }
        // A fault for the image, half way: on the interrupt stack it learns where on its
        // thread's fault stack it goes; there it is delivered.
        if on_stack(at, cpu_local().irq_stack_top.load(Ordering::Relaxed), IRQ_STACK_SIZE) {
            let target = image_fault_frame(frame);
            frame.vector |= STAGE_MOVED;
            return target;
        }
        let cr2 = crate::sched::with_current_jit(|jit| jit.fault_cr2.load(Ordering::Relaxed)).unwrap_or(0);
        deliver_to_image(frame, frame.vector, frame.error_code, cr2);
        return 0;
    }
    if frame.vector >= 32 {
        // The watchdog's verdict is final wherever it lands; everything else is handled on the
        // stack it interrupted, below that stack's red zone.
        if frame.vector != VEC_WATCHDOG as u64 && frame.vector != VEC_HALT as u64 && percpu::ready_here() && on_stack(at, cpu_local().irq_stack_top.load(Ordering::Relaxed), IRQ_STACK_SIZE) {
            frame.vector |= STAGE_MOVED;
            return interrupt_frame_target(frame);
        }
        interrupt(frame);
        return 0;
    }
    match exception(frame) {
        Exception::Done => 0,
        Exception::ToImage => {
            frame.vector |= STAGE_MOVED;
            (cpu_local().irq_stack_top.load(Ordering::Relaxed) - FRAME_BYTES) & !15
        }
    }
}

enum Exception {
    /// Handled: back to the interrupted code.
    Done,
    /// A fault of the image's code for the image's own handler.
    ToImage,
}

/// Where an interrupt's frame goes to be handled: below the red zone of the stack it
/// interrupted, when that is the JIT thread's own stack with room left above its guard. A
/// stack pointer anywhere else (in the guard or on its way into it by a recursion, above the
/// stack's top, or in memory that is no stack of this thread at all, which is where code that
/// went wrong may have put it) is not written below: the copy of the frame, or the handler
/// under it, would fault in kernel code or overwrite somebody's memory, and nothing recovers
/// from that. There the frame goes to the thread's own fault stack instead. An interrupt that
/// arrives while the thread is on its fault stack stays there, below what is in use, as long
/// as that leaves the handler its headroom. Never handled on the interrupt stack itself: that
/// one is the CPU's, the handler may switch threads, and the next interrupt would land on
/// the frame left there.
fn interrupt_frame_target(frame: &TrapFrame) -> u64 {
    let below = (frame.rsp.saturating_sub(RED_ZONE + FRAME_BYTES)) & !15;
    let thread = crate::sched::current_ptr();
    if thread.is_null() {
        return below;
    }
    let Some(jit) = (unsafe { (*thread).jit.as_ref() }) else { return below };
    let fault_top = jit.fault_stack_top;
    let fault_low = fault_top.saturating_sub(JIT_FAULT_STACK as u64);
    if frame.rsp > fault_low && frame.rsp <= fault_top {
        // On its fault stack already. There is no third stack to go to from here.
        if below < fault_low + IRQ_STACK_HEADROOM {
            fatal_exception_why(frame, "interrupt on a JIT thread's fault stack with the stack used up: ");
        }
        return below;
    }
    // The thread's control block is in the top page of its stack, which is always there.
    let tcb = unsafe { (*thread).tls_base.load(Ordering::Relaxed) };
    let (stack_lo, stack_hi) = if tcb == 0 {
        (0, 0)
    } else {
        unsafe { (((tcb + JIT_TCB_STACK_LO as u64) as *const u64).read(), ((tcb + JIT_TCB_STACK_HI as u64) as *const u64).read()) }
    };
    let on_kstack = stack_lo != 0 && stack_hi > stack_lo && frame.rsp <= stack_hi && below >= stack_lo + IRQ_STACK_HEADROOM;
    if !on_kstack {
        return image_fault_frame(frame);
    }
    below
}

/// Is this a fault the resident JIT image handles itself? Its code faulted (the lower half),
/// on one of its threads, it has a handler, and the frame is on IST4 (so the detour over the
/// interrupt stack is free).
fn image_takes(frame: &TrapFrame) -> bool {
    frame.rip < VA_LOW_END
        && percpu::ready_here()
        && on_stack(frame as *const TrapFrame as u64, cpu_local().fault_stack_top.load(Ordering::Relaxed), FAULT_STACK_SIZE)
        && !cpu_local().in_rt_mode.load(Ordering::Acquire)
        && image_fault_hook().is_some()
        && !crate::sched::current_ptr().is_null()
        && unsafe { (*crate::sched::current_ptr()).jit.is_some() }
}

fn exception(frame: &mut TrapFrame) -> Exception {
    let _irq = IrqDepthGuard::<X64>::enter();
    match frame.vector {
        VEC_PAGE_FAULT => page_fault(frame),
        VEC_NMI if crate::mm::vmm::note_laggard(frame.rip) => Exception::Done,
        VEC_NMI | VEC_DOUBLE_FAULT | 18 => fatal_exception(frame),
        _ if image_takes(frame) => Exception::ToImage,
        VEC_GENERAL_PROTECTION if percpu::ready_here() && !cpu_local().in_rt_mode.load(Ordering::Acquire) => {
            let Some(fixup) = uaccess::lookup_fixup_gp(frame.rip) else { fatal_exception(frame) };
            frame.rip = fixup;
            Exception::Done
        }
        VEC_BREAKPOINT => {
            BP_HIT_COUNT.fetch_add(1, Ordering::AcqRel);
            Exception::Done
        }
        _ => fatal_exception(frame),
    }
}

/// Where on the running thread's fault stack a fault's frame goes: at the top, or, when the
/// fault happened on that stack (a fault in the image's handler), below what is in use there.
fn image_fault_frame(frame: &TrapFrame) -> u64 {
    let top = crate::sched::with_current_jit(|jit| jit.fault_stack_top).unwrap_or(0);
    let low = top.saturating_sub(JIT_FAULT_STACK as u64);
    let from = if frame.rsp > low && frame.rsp <= top { frame.rsp - RED_ZONE } else { top };
    let target = (from - FRAME_BYTES) & !15;
    if top == 0 || target < low + FAULT_STACK_HEADROOM {
        fatal_exception_why(frame, "fault in the JIT image with its fault stack used up: ");
    }
    target
}

/// Calls the image's handler for a fault or kick of the running thread, with interrupts on,
/// on the stack the frame is on. The interrupted code's FPU/SSE registers are saved around the
/// call (the handler is ordinary SSE code) and its integer registers are in the frame.
fn deliver_to_image(frame: &mut TrapFrame, vector: u64, error_code: u64, cr2: u64) {
    let Some(hook) = image_fault_hook() else { fatal_exception(frame) };
    let mut ctx = FaultContext { vector, error_code, cr2, rip: frame.rip, rsp: frame.rsp, rbp: frame.rbp, rdi: frame.rdi, rsi: frame.rsi, lr: 0 };
    let mut fpu = MaybeUninit::<FpuState>::uninit();
    unsafe { fpu_save(fpu.as_mut_ptr()) };
    sti();
    let action = hook(&mut ctx);
    cli();
    unsafe { fpu_restore(fpu.as_ptr()) };
    match action {
        PalFaultAction::Resume => {
            frame.rip = ctx.rip;
            frame.rsp = ctx.rsp;
            frame.rbp = ctx.rbp;
            frame.rdi = ctx.rdi;
            frame.rsi = ctx.rsi;
        }
        PalFaultAction::Retry | PalFaultAction::Ignore => {}
        PalFaultAction::Die if vector == FAULT_VEC_KICK => {}
        PalFaultAction::Die => {
            // The registers as they were at the fault, with its own CR2.
            frame.vector = vector;
            fatal_image_fault(frame, cr2)
        }
    }
}

#[cfg_attr(relax, makepad::irq_context)]
#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "registered handlers are fn pointers; each one carries its own irq_context contract"))]
fn interrupt(frame: &mut TrapFrame) {
    // Interrupted in the image's code: a thread there can be sampled and kicked.
    let in_image = frame.rip < VA_LOW_END;
    let mut reschedules = false;
    match frame.vector {
        v if v == VEC_TIMER as u64 => {
            {
                let _irq = IrqDepthGuard::<X64>::enter();
                if in_image {
                    crate::sched::with_current_jit(|jit| jit.samples.push(frame.rip, frame.rbp));
                }
                apic::eoi();
            }
            crate::sched::on_timer_tick();
            reschedules = true;
        }
        v if v == VEC_TLB_SHOOTDOWN as u64 => {
            let _irq = IrqDepthGuard::<X64>::enter();
            cpu_local().ipi_received.fetch_add(1, Ordering::Relaxed);
            crate::mm::vmm::service_shootdown();
            apic::eoi();
        }
        v if v == VEC_WATCHDOG as u64 => {
            let _irq = IrqDepthGuard::<X64>::enter();
            cpu_local().ipi_received.fetch_add(1, Ordering::Relaxed);
            apic::eoi();
            crate::sched::rt::rt_fault_safe_stop(RtFaultReason::WatchdogDeadlineMissed);
        }
        v if v == VEC_RESCHEDULE as u64 => {
            cpu_local().ipi_received.fetch_add(1, Ordering::Relaxed);
            apic::eoi();
            crate::sched::on_reschedule_ipi();
            reschedules = true;
        }
        v if v == VEC_ICACHE_SYNC as u64 => {
            let _irq = IrqDepthGuard::<X64>::enter();
            cpu_local().ipi_received.fetch_add(1, Ordering::Relaxed);
            cpuid(0, 0); // serialising: nothing decoded before the patch survives
            apic::eoi();
        }
        v if v == VEC_DEVICE_FENCE as u64 => {
            let _irq = IrqDepthGuard::<X64>::enter();
            let core = cpu_local().id();
            if FENCES[core as usize].take() { apic::send_ipi(core, VEC_DEVICE_FENCE); }
            apic::eoi();
        }
        v if v == VEC_HV_SYNC as u64 => {
            let _irq = IrqDepthGuard::<X64>::enter();
            cpu_local().ipi_received.fetch_add(1, Ordering::Relaxed);
            super::vmm::service_hv_sync_ipi();
            apic::eoi();
        }
        v if v == VEC_HALT as u64 => {
            let _irq = IrqDepthGuard::<X64>::enter();
            apic::eoi();
            if super::smp::shutdown_halt_requested() {
                super::smp::park_this_core_forever();
            }
            crate::kexec::on_halt_ipi();
        }
        v if v == VEC_SPURIOUS as u64 => {} // no EOI for the spurious vector
        v if (VEC_IRQ_BASE as u64..VEC_IRQ_BASE as u64 + IRQ_LINES as u64).contains(&v) => {
            {
                let _irq = IrqDepthGuard::<X64>::enter();
                let gsi = (v - VEC_IRQ_BASE as u64) as u16;
                // An attachment's route first; the local APIC's EOI below takes no value.
                let routed = crate::drv::irq::DEVICES.dispatch(RouteId(gsi), u32::from(gsi), super::time::monotonic_ns());
                if routed.is_none() {
                    match IRQ_HANDLERS[usize::from(gsi)].load(Ordering::Acquire) {
                        0 => {
                            UNCLAIMED_IRQS.fetch_add(1, Ordering::Relaxed);
                        }
                        handler => {
                            let handler: fn() = unsafe { core::mem::transmute(handler) };
                            handler();
                        }
                    }
                }
            }
            apic::eoi();
            // The handler woke a thread: let it run now, not at the next tick.
            crate::sched::on_reschedule_ipi();
            reschedules = true;
        }
        v if (VEC_MSIX_BASE as u64..VEC_MSIX_BASE as u64 + MSIX_VECTORS as u64).contains(&v) => {
            {
                let _irq = IrqDepthGuard::<X64>::enter();
                match MSIX.handler((v - VEC_MSIX_BASE as u64) as usize) {
                    // Free, or claimed/released right now: nobody to call yet (or any more).
                    None => {
                        UNCLAIMED_IRQS.fetch_add(1, Ordering::Relaxed);
                    }
                    Some((handler, ctx)) => {
                        // SAFETY: only `register_msix` claims a slot, with a `fn(u32)`.
                        let handler: fn(u32) = unsafe { core::mem::transmute(handler) };
                        handler(ctx);
                    }
                }
            }
            apic::eoi();
            crate::sched::on_reschedule_ipi();
            reschedules = true;
        }
        _ => apic::eoi(), // an interrupt nobody claimed: acknowledge and carry on
    }
    // Back on this thread (perhaps much later, on another core) and about to return into the
    // image's code: a kick that is pending for it is delivered here.
    if reschedules && in_image && image_fault_hook().is_some() && cpu_local().preempt_count.load(Ordering::Relaxed) == 0 && crate::sched::take_kick() {
        deliver_to_image(frame, FAULT_VEC_KICK, 0, 0);
    }
}

const PF_PRESENT: u64 = 1 << 0;

/// On whose behalf the page of this fault is brought in. The kernel's own touches cannot fail
/// gracefully (a probe of the image's stack on the way into the PAL, its heap), save for a
/// guarded copy, which can; nor can those of the image's fault handler, which is what deals
/// with a refusal and so must not meet one.
fn fault_class(frame: &TrapFrame) -> crate::mm::FrameClass {
    use crate::mm::FrameClass;
    if frame.rip >= VA_LOW_END {
        let guarded = uaccess::lookup_fixup_demand(frame.rip, frame.error_code).is_some();
        return if guarded { FrameClass::Image } else { FrameClass::Kernel };
    }
    let thread = crate::sched::current_ptr();
    // SAFETY: the running thread, which cannot end while this handles its fault.
    let jit = if thread.is_null() { None } else { unsafe { (*thread).jit.as_ref() } };
    if jit.is_some_and(|jit| on_stack(frame.rsp, jit.fault_stack_top, JIT_FAULT_STACK)) { FrameClass::Kernel } else { FrameClass::Image }
}

fn page_fault(frame: &mut TrapFrame) -> Exception {
    use crate::mm::vmm::{self, DemandFault};
    let cr2 = read_cr2();
    // An application processor that faults before it has its per-CPU state must not look for it.
    if !percpu::ready_here() {
        fatal_exception(frame);
    }
    let cpu = cpu_local();
    if cpu.in_rt_mode.load(Ordering::Acquire) {
        crate::sched::rt::rt_fault_safe_stop(RtFaultReason::PageFaultInRtMode);
    }
    // A futex recheck holds its bucket. Resume it before acquiring any paging lock.
    if cr2 < VA_LOW_END {
        if let Some(fixup) = uaccess::lookup_fixup_no_demand(frame.rip, frame.error_code) {
            frame.rip = fixup;
            return Exception::Done;
        }
    }
    // A page that is not there, inside a demand-paged reservation: give it a frame and return
    // to the faulting instruction. One table walk and one frame; no I/O, no sleeping.
    let mut why = "";
    if frame.error_code & PF_PRESENT == 0 {
        match vmm::demand_fault(cr2, frame.error_code, fault_class(frame)) {
            DemandFault::Mapped => return Exception::Done,
            DemandFault::NotDemand => {}
            DemandFault::Guard => why = "guard page hit: ",
            // No frame for a page that should be there. The image's handler gets it like any
            // other fault of its code, and ends the domain that touched the page.
            DemandFault::OutOfMemory => why = "out of memory while paging in: ",
        }
    }
    if cr2 < VA_LOW_END {
        if let Some(fixup) = uaccess::lookup_fixup_demand(frame.rip, frame.error_code) {
            frame.rip = fixup;
            return Exception::Done;
        }
    }
    // A guarded probe set a recovery address: record the fault and resume there with rax = 1.
    let probe = cpu.fault_probe_rip.swap(0, Ordering::AcqRel);
    if probe != 0 {
        cpu.fault_probe_cr2.store(cr2, Ordering::Release);
        cpu.fault_probe_err.store(frame.error_code, Ordering::Release);
        cpu.fault_probe_vec.store(frame.vector, Ordering::Release);
        frame.rip = probe;
        frame.rax = 1;
        return Exception::Done;
    }
    // The image's own code touched what it may not (a held code page, a protected range, the
    // guard below a stack): its handler decides.
    if image_takes(frame) {
        crate::sched::with_current_jit(|jit| jit.fault_cr2.store(cr2, Ordering::Relaxed));
        return Exception::ToImage;
    }
    fatal_exception_why(frame, why)
}

fn fatal_exception(frame: &TrapFrame) -> ! {
    fatal_exception_why(frame, "")
}

fn fatal_exception_why(frame: &TrapFrame, why: &str) -> ! {
    fatal_report(frame, why, read_cr2())
}

/// A fault the image's handler gave up on.
fn fatal_image_fault(frame: &TrapFrame, cr2: u64) -> ! {
    fatal_report(frame, "unhandled fault in the JIT image: ", cr2)
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, unbounded_loop, reason = "fatal path that never returns: it takes the console and reports"))]
fn fatal_report(frame: &TrapFrame, why: &str, cr2: u64) -> ! {
    use makepad_os_core::flight_format::FatalCause;
    let cause = if frame.vector == 18 { FatalCause::MachineCheck } else { FatalCause::CpuException };
    let observed = |r: &mut makepad_os_core::flight_format::FatalRecord| {
        r.cpu_state.ip = Some(frame.rip);
        r.cpu_state.sp = Some(frame.rsp);
        r.cpu_state.fp = Some(frame.rbp);
        r.cpu_state.privilege = Some((frame.cs & 3) as u8);
        r.cpu_state.irqs_masked = Some(frame.rflags & super::RFLAGS_IF == 0);
        // CR2 names the faulting address only for a page fault.
        r.mm.fault_va = (frame.vector == 14).then_some(cr2);
    };
    stage_crash_detail(frame, cause, cr2);
    crate::fatal_as(cause, observed, |w| {
        let _ = writeln!(
            w,
            "{}CPU exception vector={} error={:#x} rip={:#018x} cs={:#x} rflags={:#x} rsp={:#018x} ss={:#x} cr2={:#018x} cr3={:#x}",
            why,
            frame.vector,
            frame.error_code,
            frame.rip,
            frame.cs,
            frame.rflags,
            frame.rsp,
            frame.ss,
            cr2,
            read_cr3()
        );
        let _ = writeln!(
            w,
            "  rax={:#018x} rbx={:#018x} rcx={:#018x} rdx={:#018x} rsi={:#018x} rdi={:#018x} rbp={:#018x}",
            frame.rax, frame.rbx, frame.rcx, frame.rdx, frame.rsi, frame.rdi, frame.rbp
        );
        let _ = writeln!(
            w,
            "  r8={:#018x} r9={:#018x} r10={:#018x} r11={:#018x} r12={:#018x} r13={:#018x} r14={:#018x} r15={:#018x}",
            frame.r8, frame.r9, frame.r10, frame.r11, frame.r12, frame.r13, frame.r14, frame.r15
        );
    })
}

extern "C" {
    static __text_start: u8;
    static __text_end: u8;
}

/// Words of a stack a backtrace scan reads at most.
const SCAN_WORDS: usize = 2048;

/// The backtrace of a stack at `rsp` with frame pointer `rbp`, for a crash slot: the frame
/// chain, or, as the kernel is built without frame pointers, the words that point into the
/// kernel's text. Reads only the running thread's own stack between `rsp` and its top, which
/// every frame on it has touched, so no read can fault; nothing on another stack.
pub fn backtrace(d: &mut makepad_os_core::crash_slot::CrashDetail, rbp: u64, rsp: u64) {
    let Some(stack) = crate::sched::current_stack().filter(|s| s.contains(&rsp)) else { return };
    let walk = rsp..stack.end;
    let read = |at: u64| {
        // SAFETY: `at` and the word after it lie inside `walk`, mapped stack this thread has
        // already used.
        (walk.contains(&at) && walk.contains(&(at + 7))).then(|| unsafe { core::ptr::read_volatile(at as *const u64) })
    };
    if d.walk_frame_pointers(rbp, walk.clone(), read) == 0 {
        let text = core::ptr::addr_of!(__text_start) as u64..core::ptr::addr_of!(__text_end) as u64;
        d.scan_stack(walk.clone(), text, SCAN_WORDS, read);
    }
}

/// Keeps the faulting CPU's registers and a backtrace for the crash slot.
fn stage_crash_detail(frame: &TrapFrame, cause: makepad_os_core::flight_format::FatalCause, cr2: u64) {
    use makepad_os_core::crash_slot::{CrashArch, CrashDetail, CrashReason};
    let Some(core) = percpu::core_id_checked() else { return };
    let mut d = CrashDetail::new(CrashArch::X86_64, CrashReason::from_cause(cause), core, super::time::monotonic_ns());
    d.pc = Some(frame.rip);
    d.sp = Some(frame.rsp);
    d.fp = Some(frame.rbp);
    d.fault_addr = (frame.vector == 14).then_some(cr2);
    d.syndrome = Some(frame.error_code);
    d.flags = Some(frame.rflags);
    d.vector = Some(frame.vector);
    d.set_gprs(&[
        frame.rax, frame.rbx, frame.rcx, frame.rdx, frame.rsi, frame.rdi, frame.rbp, frame.r8, frame.r9, frame.r10, frame.r11,
        frame.r12, frame.r13, frame.r14, frame.r15,
    ]);
    d.push_frame(frame.rip);
    backtrace(&mut d, frame.rbp, frame.rsp);
    crate::crash_harvest::stage_detail(&d);
}

#[cfg(feature = "selftest")]
/// Raises a breakpoint trap and returns once the handler has run.
pub fn breakpoint() {
    unsafe { asm!("int3", options(nomem, nostack)) }
}
