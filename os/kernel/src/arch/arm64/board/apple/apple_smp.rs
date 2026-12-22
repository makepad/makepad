//! Starts up to `MAX_CPUS` Apple cores one at a time via the FDT's m1n1 spin table or native
//! RVBAR and PMGR registers. Cores without a wake method stay off. Online cores handle IPIs and park on request.
//!
//! The trampoline drops to EL1 if needed (or stays at EL2 as the VHE host when the boot CPU did)
//! and installs the boot CPU's 16 KiB translation tables and a private stack. An unconfirmed wake stops reuse of the shared launch block and blocks kexec.
use super::apple_hw::{dcache_clean_range, dma_sync, install_guard, Regs};
use super::super::{apple_aic::{self, AppleAic, IpiTarget}, mm_heap, mmu::phys_to_virt, timer, RacyCell};
use super::super::{apple_kexec::{collect_secondary_cpus, SmpKexecHandoff}, apple_mmu};
use super::{map_device, virt_to_phys};
use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use makepad_os_apple_core::apple_silicon::*;
use makepad_os_core::arm64::{PteFlags, SCTLR_EL1_MMU_OFF, SCTLR_EL1_MMU_ON};
use makepad_os_core::dtb::{DtbMemRegion, DtbView};
use makepad_os_core::hal::{HalError, IrqController};

#[path = "apple_smp_ping.rs"]
mod ping;

pub const MAX_CPUS: usize = u64::BITS as usize;
const STACK_ORDER: usize = mm_heap::order_for(super::super::entry::STACK_SIZE, PAGE_SIZE_16K);
const STACK_SIZE: usize = mm_heap::PAGE << STACK_ORDER;

/// The direct map stays intact for the allocator. Every stack occupies a separate
/// high-half VA slot above an unmapped page just past the MMIO window.
struct GuardedStack { pa: u64, base: u64 }

impl GuardedStack {
    fn new(slot: usize) -> Option<Self> {
        let pa = mm_heap::alloc_frames(STACK_ORDER)?;
        let page = PAGE_SIZE_16K as u64;
        let base = apple_mmu::DEVICES + (1 << 36) + slot as u64 * (STACK_SIZE as u64 + page) + page;
        let pages: [_; STACK_SIZE / PAGE_SIZE_16K] = core::array::from_fn(|i| (pa + i as u64 * page, false));
        if apple_mmu::map_pages_owned(base, &pages, PteFlags::KernelRw).is_err() {
            mm_heap::free_frames(pa, STACK_ORDER);
            return None;
        }
        Some(Self { pa, base })
    }

    fn top(&self) -> u64 { self.base + STACK_SIZE as u64 }

    // Only before publication, or after a synchronous return to the original stack.
    fn release(self) {
        apple_mmu::unmap_range_batched(self.base, STACK_SIZE as u64, |_| unreachable!());
        mm_heap::free_frames(self.pa, STACK_ORDER);
    }
}

pub(super) enum BoardThread { Service, Loader }

impl BoardThread {
    pub(super) fn run(self, entry: extern "C" fn(*mut u8)) {
        let Some(stack) = GuardedStack::new(MAX_CPUS + self as usize) else {
            super::apple_hw::log(b"[smp] cannot map guarded kernel thread stack\n");
            super::apple_wdt::reboot_now(1);
        };
        // SAFETY: each singleton entry owns a fully mapped stack for this call. The
        // scheduler preserves both stack banks. Exceptions keep the original SP_EL1.
        unsafe { super::super::context::arm64_call_on_stack(entry, core::ptr::null_mut(), stack.top()) };
        stack.release();
    }
}

const PARK_MAGIC: u64 = 0x4d4b_5050_4152_4b31;
const PARK_MAGIC_OFF: usize = 0x0ff0;
const PARK_VER_OFF: usize = 0x0ff8;
const PARK_RELEASE_OFF: usize = 0x1000;
const PARK_ACK_OFF: usize = 0x1800;
const RVBAR_ADDR_MASK: u64 = 0x0000_ffff_ffff_f000;
static PARK_PAGE_PA: AtomicU64 = AtomicU64::new(0);
static STACK_BASES: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
const VECTOR_PING: u8 = 1;
const VECTOR_PARK: u8 = 2;
const VECTOR_ENTER_SCHED: u8 = 3;
const OFF: u8 = 0;
const ONLINE: u8 = 1;
const PARKED: u8 = 2;

/// What the trampoline loads, in its order. Cleaned to the point of coherency before each wake:
/// the core reads it with its MMU and caches off.
#[repr(C, align(128))]
struct Launch {
    mair: u64,
    tcr: u64,
    ttbr0: u64,
    ttbr1: u64,
    sctlr: u64,
    entry: u64,
    stack: u64,
    slot: u64,
    affinity_mask: u64,
    /// Boot CPU's measured kernel EL (1 or 2), required on every secondary.
    host_el: u64,
}
static LAUNCH: RacyCell<Launch> = RacyCell::new(Launch { mair: 0, tcr: 0, ttbr0: 0, ttbr1: 0, sctlr: 0, entry: 0, stack: 0, slot: 0, affinity_mask: 0, host_el: 0 });
// A reset core writes progress with caches off. Keep the mailbox on its own M4 cache line.
#[repr(C, align(128))]
struct LaunchMailbox {
    target: AtomicU64,
    stage: AtomicU64,
    last_entry_mpidr: AtomicU64,
    reported_mpidr: AtomicU64,
    passed_slot: AtomicU64,
    target_count: AtomicUsize,
}
static MAILBOX: LaunchMailbox = LaunchMailbox {
    target: AtomicU64::new(u64::MAX), stage: AtomicU64::new(0), last_entry_mpidr: AtomicU64::new(u64::MAX),
    reported_mpidr: AtomicU64::new(u64::MAX),
    passed_slot: AtomicU64::new(u64::MAX), target_count: AtomicUsize::new(0),
};

static STATE: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(OFF) }; MAX_CPUS];
static PONGS: ping::Replies = ping::Replies::new();
const _: () = assert!(core::mem::size_of::<ping::El2Trap>() == 128);
static EL2_TRAPS: [ping::El2Trap; MAX_CPUS] = [const { ping::El2Trap::new() }; MAX_CPUS];
static EARLY_IPI_SR: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];
// A terminal stop keeps the MMU on. The warm kexec path instead acknowledges from
// its identity-mapped trampoline after it has left the old kernel entirely.
static STOP_OWNER: AtomicUsize = AtomicUsize::new(usize::MAX);
static PARK: AtomicBool = AtomicBool::new(false);
static ENTER_SCHED: AtomicBool = AtomicBool::new(false);
static SCHED_JOINED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
static CORE_IS_BIG: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
static TARGETS: AtomicPtr<IpiTarget> = AtomicPtr::new(core::ptr::null_mut());
static TARGET_COUNT: AtomicUsize = AtomicUsize::new(0);

fn mpidr_is_p_core(mpidr: u64) -> bool {
    ((mpidr >> 8) & 0xff) != 0
}

global_asm!(
    r#"
    .text
    .balign 16384
    .global mkp_apple_secondary_start
mkp_apple_secondary_start:
    adrp x8, {mailbox}
    add x8, x8, :lo12:{mailbox}
    mrs x10, mpidr_el1
    str x10, [x8, #{last_entry_off}]
    dsb sy
    adrp x11, {launch}
    add x11, x11, :lo12:{launch}
    // Stage-1's cell is shared. Only the selected MPIDR may consume this stack.
    ldr x12, [x11, #{mask_off}]
    and x10, x10, x12
1:  ldr x9, [x8]
    cmp x9, x10
    b.eq 3f
    wfe
    b 1b
3:  dmb sy
    mov x9, #1
    str x9, [x8, #{stage_off}]
    dsb sy
    mrs x0, CurrentEL
    cmp x0, #(2 << 2)
    b.ne 2f
    ldr x0, [x11, #{slot_off}]
    msr tpidr_el2, x0
    adr x0, mkp_apple_secondary_el2_vectors
    msr vbar_el2, x0
    isb
    // Cold-reset secondaries never ran iBoot: initialize VMPIDR_EL2, PAuth, SME/FGT, and
    // Apple EL2 timer/IRQ routing before dropping to EL1 or staying at EL2.
    mrs x0, mpidr_el1
    msr vmpidr_el2, x0
    mrs x0, hcr_el2
    and x0, x0, #(3 << 40)
    orr x0, x0, #(1 << 31)
    // Cold-reset Apple Silicon secondaries reset HCR_EL2.APK/API to 0; enable them so
    // EL1/EL0 pointer-authentication instructions (e.g. libgcc unwind) never trap to EL2.
    mrs x2, midr_el1
    ubfx x2, x2, #24, #8
    cmp x2, #0x61
    b.ne 89f
    orr x0, x0, #(1 << 34)
    bic x0, x0, #(1 << 27)
    orr x0, x0, #(3 << 40)
    // Every core runs where the boot CPU does: as the VHE host at EL2 (TGE) when it stayed.
    ldr x2, [x11, #{host_el_off}]
    cmp x2, #2
    b.ne 89f
    orr x0, x0, #(1 << 27)
89: msr hcr_el2, x0
    isb
    mrs x1, hcr_el2
    // TGE without VHE would leave the EL1 names on EL1's registers: drop after all.
    tbz x1, #27, 88f
    tbnz x1, #34, 88f
    bic x1, x1, #(1 << 27)
    msr hcr_el2, x1
    isb
88: msr cntvoff_el2, xzr
    tbz x1, #34, 96f
    mov x0, #0xc03
    msr cnthctl_el2, x0
    mov x0, #(3 << 20)
    mrs x2, id_aa64pfr1_el1
    ubfx x2, x2, #24, #4
    cbz x2, 95f
    orr x0, x0, #(3 << 24)
    orr x0, x0, #(3 << 16)
95: msr cptr_el2, x0
    isb
    cbz x2, 97f
    // Unlock SME/SME2 and FGT traps identically to primary core bring-up on M4+.
    mov x0, #(1 << 30)
    orr x0, x0, #0xf
    msr S3_4_C1_C2_6, x0
    msr S3_4_C1_C2_5, xzr
    mrs x2, id_aa64mmfr0_el1
    ubfx x2, x2, #56, #4
    cbz x2, 97f
    mov x0, #(3 << 54)
    mrs x2, S3_4_C1_C1_4
    orr x2, x2, x0
    msr S3_4_C1_C1_4, x2
    mrs x2, S3_4_C1_C1_5
    orr x2, x2, x0
    msr S3_4_C1_C1_5, x2
    isb
    b 97f
96: mov x0, #3
    msr cnthctl_el2, x0
    mov x0, #0x33ff
    msr cptr_el2, x0
97: mrs x0, id_aa64pfr0_el1
    ubfx x2, x0, #4, #4
    cmp x2, #2
    b.ne 94f
    msr hstr_el2, xzr
94: msr vttbr_el2, xzr
    mrs x0, midr_el1
    ubfx x0, x0, #24, #8
    cmp x0, #0x61
    b.ne 91f
    mov x0, #3
    // A host that stays ticks on the EL2 timers; the EL1 timers are a guest's, stopped and
    // gated off until a world switch opens them (as on the boot CPU).
    tbz x1, #27, 87f
    msr S3_5_C14_C2_1, xzr
    msr S3_5_C14_C3_1, xzr
    mov x0, #0
87: msr S3_5_C15_C1_3, x0
    tbz x1, #34, 91f
    mov x0, #2
    msr S3_4_C15_C10_4, x0
    isb
91: ldr x0, ={sctlr_off}
    tbz x1, #34, 93f
    msr S3_5_C1_C0_0, x0
    b 92f
93: msr sctlr_el1, x0
92: tbz x1, #27, 86f
    // Stay: debug and PMU untrapped (MDCR_EL2.HPMN kept), PAN clear, SP_EL2 selected.
    mrs x0, mdcr_el2
    and x0, x0, #0x1f
    msr mdcr_el2, x0
    msr S3_0_C4_C2_3, xzr
    msr spsel, #1
    isb
    b 2f
86: mov x0, #0x3c5
    msr spsr_el2, x0
    adr x0, 2f
    msr elr_el2, x0
    isb
    eret
    // Never join a VHE kernel from EL1, even after a mismatched firmware handoff.
2:  ldr x2, [x11, #{host_el_off}]
    mrs x0, CurrentEL
    cmp x0, x2, lsl #2
    b.eq 85f
    mov x9, #14
    str x9, [x8, #{stage_off}]
    dsb sy
84: wfe
    b 84b
85: mov x9, #2
    str x9, [x8, #{stage_off}]
    dsb sy
    ldr x0, ={sctlr_off}
    msr sctlr_el1, x0
    mov x0, #(3 << 20)
    msr cpacr_el1, x0
    msr daifset, #0xf
    isb
    mov x1, x11
    ldp x2, x3, [x1]
    msr mair_el1, x2
    msr tcr_el1, x3
    ldp x2, x3, [x1, #16]
    msr ttbr0_el1, x2
    msr ttbr1_el1, x3
    isb
    mov x9, #3
    str x9, [x8, #{stage_off}]
    dsb sy
    isb
    tlbi vmalle1
    ic iallu
    dsb sy
    isb
    ldp x4, x5, [x1, #32]
    ldp x6, x0, [x1, #48]
    // Install high-half guard vectors and slot ID before turning the MMU on so any fault on the
    // first translated fetch or stack push reports immediately through `mkp_apple_fault`.
    msr tpidr_el1, x0
    ldr x7, ={guard_vectors}
    msr vbar_el1, x7
    ldr x8, ={mailbox}
    mov x9, #4
    mov x30, #0
    msr sctlr_el1, x4
    isb
    str x9, [x8, #{stage_off}]
    dsb sy
    mov sp, x6
    br x5
    .ltorg
    // Until VBAR is replaced, these vectors run with the MMU off. TPIDR_EL2 survives reuse of the shared launch block.
    .balign 2048
    .global mkp_apple_secondary_el2_vectors
mkp_apple_secondary_el2_vectors:
    .irp vector,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        mov x1, #\vector
        b .Lsecondary_el2_fault
        .space 120
    .endr
.Lsecondary_el2_fault:
    msr daifset, #0xf
    // Recover only an undefined/trapped MRS at the current EL in the bounded
    // probe sequence. Never skip a store or an exception from EL1.
    cbz x1, 6f
    cmp x1, #4
    b.ne 7f
6:  mrs x9, elr_el2
    adr x10, .Lapple_probe_begin
    sub x10, x9, x10
    cmp x10, #(.Lapple_probe_end - .Lapple_probe_begin)
    b.hs 7f
    tbnz x10, #2, 7f
    mrs x10, esr_el2
    ubfx x10, x10, #26, #6
    cbz x10, 8f
    cmp x10, #0x18
    b.ne 7f
8:  add x9, x9, #4
    msr elr_el2, x9
    mov x7, #-1
    eret
7:  mrs x0, tpidr_el2
    cbz x0, 1f
    cmp x0, #{max_cpus}
    b.hs 1f
    adrp x2, {traps}
    add x2, x2, :lo12:{traps}
    add x2, x2, x0, lsl #7
    mrs x3, esr_el2
    mrs x4, elr_el2
    mrs x5, far_el2
    str x1, [x2, #{vector_off}]
    str x3, [x2, #{esr_off}]
    str x4, [x2, #{elr_off}]
    str x5, [x2, #{far_off}]
    dsb sy
    str x0, [x2]
    dsb sy
    sev
1:  wfe
    b 1b

    .global mkp_apple_secondary_end
mkp_apple_secondary_end:

    // Boot CPU only, before eret and the BSS clear. The t8132 E and P cores
    // have MIDR part numbers 0x52 and 0x53. Preserve x19 (FDT) and x20 (Image).
    .global mkp_apple_read_ro_ranges
mkp_apple_read_ro_ranges:
    mrs x3, midr_el1
    ubfx x4, x3, #24, #8
    cmp x4, #0x61
    b.ne 7f
    ubfx x4, x3, #5, #11
    cmp x4, #(0x52 >> 1)
    b.ne 7f
    adrp x2, {ro_ranges}
    add x2, x2, :lo12:{ro_ranges}
    mrs x12, daif
    msr daifset, #0xf
    mrs x13, vbar_el2
    adr x3, mkp_apple_secondary_el2_vectors
    msr vbar_el2, x3
    isb
    // Each MRS/STR pair occupies eight bytes. The sync vector substitutes
    // all ones in x7 only for a fault on the first instruction of a pair.
.Lapple_probe_begin:
    mrs x7, S3_0_C11_C0_0       // CTRR_LOWER_EL1
    str x7, [x2]
    mrs x7, S3_0_C11_C0_1       // CTRR_UPPER_EL1
    str x7, [x2, #8]
    mrs x7, S3_0_C11_C1_2       // RORGN_LO
    str x7, [x2, #16]
    mrs x7, S3_0_C11_C1_3       // RORGN_HI
    str x7, [x2, #24]
.Lapple_probe_end:
    dsb sy
    msr vbar_el2, x13
    isb
    msr daif, x12
7:  ret

    .balign 16
    .global mkp_apple_park_trampoline
mkp_apple_park_trampoline:
    mrs x4, sctlr_el1
    bic x4, x4, #1
    bic x4, x4, #4
    bic x4, x4, #0x1000
    dsb sy
    msr sctlr_el1, x4
    isb
    tlbi vmalle1
    ic iallu
    dsb sy
    isb
    str xzr, [x0]
    dsb sy
    mov x4, #1
    str x4, [x1]
    dsb sy
    sev
1:  ldr x2, [x0]
    cbnz x2, 2f
    wfe
    b 1b
2:  str xzr, [x0]
    dsb sy
    ic iallu
    dsb sy
    isb
    mov x0, xzr
    mov x1, xzr
    mov x3, xzr
    br x2
    .global mkp_apple_park_trampoline_end
mkp_apple_park_trampoline_end:
"#,
    launch = sym LAUNCH,
    mailbox = sym MAILBOX,
    stage_off = const core::mem::offset_of!(LaunchMailbox, stage),
    last_entry_off = const core::mem::offset_of!(LaunchMailbox, last_entry_mpidr),
    traps = sym EL2_TRAPS,
    max_cpus = const MAX_CPUS,
    ro_ranges = sym super::BOOT_RO_RANGES,
    slot_off = const core::mem::offset_of!(Launch, slot),
    host_el_off = const core::mem::offset_of!(Launch, host_el),
    vector_off = const core::mem::offset_of!(ping::El2Trap, vector),
    esr_off = const core::mem::offset_of!(ping::El2Trap, esr),
    elr_off = const core::mem::offset_of!(ping::El2Trap, elr),
    far_off = const core::mem::offset_of!(ping::El2Trap, far),
    mask_off = const core::mem::offset_of!(Launch, affinity_mask),
    guard_vectors = sym super::apple_hw::mkp_apple_guard_vectors,
    sctlr_off = const SCTLR_EL1_MMU_OFF,
);
extern "C" {
    static mkp_apple_secondary_start: u8;
    static mkp_apple_secondary_end: u8;
    static mkp_apple_park_trampoline: u8;
    static mkp_apple_park_trampoline_end: u8;
}

#[derive(Clone, Copy)]
struct ParkPage { pa: u64, va: u64, cached: bool }

impl ParkPage {
    fn prepare(wakes: &[(u64, WakeMethod)]) -> Result<Self, &'static str> {
        let mask = !(PAGE_SIZE_16K as u64 - 1);
        let mut wakeable = wakes.iter().map(|&(_, w)| w).filter(|w| *w != WakeMethod::None);
        let first = wakeable.next().ok_or("no wakeable CPUs")?;
        if let WakeMethod::SpinTable { release_pa } = first {
            let pa = release_pa & mask;
            if wakeable.all(|w| matches!(w, WakeMethod::SpinTable { release_pa } if release_pa & mask == pa)) {
                if let Some(va) = apple_mmu::map_mmio_16k(pa, PAGE_SIZE_16K as u64, PteFlags::NormalNcDma) {
                    let r = Regs::from_va(va, PAGE_SIZE_16K as u32);
                    if r.read64(PARK_MAGIC_OFF as u32) == Ok(PARK_MAGIC) {
                        if r.read64(PARK_VER_OFF as u32) != Ok(1) { return Err("unsupported park page version"); }
                        apple_mmu::ensure_ttbr0_exec_page(pa).map_err(|_| "cannot identity-map inherited park page")?;
                        return Ok(Self { pa, va, cached: false });
                    }
                }
            }
        }
        let code = core::ptr::addr_of!(mkp_apple_park_trampoline);
        let code_len = (core::ptr::addr_of!(mkp_apple_park_trampoline_end) as usize).checked_sub(code as usize)
            .filter(|&n| n != 0 && n <= PARK_MAGIC_OFF).ok_or("invalid park trampoline")?;
        let order = apple_mmu::PAGE_16K_ORDER;
        let mut skipped = Vec::new();
        let result = loop {
            let Some(pa) = mm_heap::alloc_frames(order) else { break Err("no frame for park page") };
            match apple_mmu::ensure_ttbr0_exec_page(pa) {
                Ok(()) => break Ok(pa),
                Err(HalError::AlreadyMapped) => {
                    if skipped.try_reserve(1).is_err() {
                        mm_heap::free_frames(pa, order);
                        break Err("no memory for park page search");
                    }
                    skipped.push(pa);
                }
                Err(_) => {
                    mm_heap::free_frames(pa, order);
                    break Err("cannot identity-map park page");
                }
            }
        };
        for frame in skipped { mm_heap::free_frames(frame, order); }
        let pa = result?;
        let va = phys_to_virt(pa);
        // This freshly allocated page is exclusively ours until PARK_PAGE_PA is published.
        unsafe {
            core::ptr::write_bytes(va as *mut u8, 0, PAGE_SIZE_16K);
            core::ptr::copy_nonoverlapping(code, va as *mut u8, code_len);
            ((va + PARK_MAGIC_OFF as u64) as *mut u64).write(PARK_MAGIC);
            ((va + PARK_VER_OFF as u64) as *mut u64).write(1);
        }
        dma_sync(va, PAGE_SIZE_16K);
        apple_mmu::sync_jit_icache(va, va, 0x1000);
        Ok(Self { pa, va, cached: true })
    }

    fn word(self, offset: usize, slot: usize) -> *mut u64 {
        (self.va + (offset + slot * 8) as u64) as *mut u64
    }

    fn clear(self, offset: usize, slot: usize) {
        let addr = self.word(offset, slot);
        unsafe { addr.write_volatile(0) };
        if self.cached { dma_sync(addr as u64, 8); }
    }

    fn acknowledgement(self, slot: usize) -> u64 {
        let addr = self.word(PARK_ACK_OFF, slot);
        if self.cached { dma_sync(addr as u64, 8); }
        unsafe { addr.read_volatile() }
    }
}

fn targets() -> &'static [IpiTarget] {
    let p = TARGETS.load(Ordering::Acquire);
    if p.is_null() {
        return &[];
    }
    // SAFETY: published once by `Smp::prepare` from a leaked slice, never freed.
    unsafe { core::slice::from_raw_parts(p, TARGET_COUNT.load(Ordering::Acquire)) }
}

/// No locks or allocation, including when a fault on a secondary must stop the boot CPU.
pub(in crate::arch::arm64) fn stop_others() {
    let owner = super::super::core_index();
    if STOP_OWNER.compare_exchange(usize::MAX, owner, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return;
    }
    for (slot, state) in STATE.iter().enumerate().take(targets().len()) {
        if slot != owner && state.load(Ordering::Acquire) == ONLINE {
            apple_aic::send_ipi_slot(slot, VECTOR_PARK);
        }
    }
    unsafe { asm!("dsb sy", "sev", options(nostack)) };
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, unbounded_loop, reason = "teardown: a stopped core parks here for good"))]
pub(in crate::arch::arm64) fn stop_if_requested(slot: usize) {
    let owner = STOP_OWNER.load(Ordering::Acquire);
    if owner == usize::MAX || slot == owner { return; }
    // Complete all device accesses before acknowledging. Never touch another lock or
    // return to the interrupted thread once the teardown CPU sees PARKED.
    unsafe { asm!("msr daifset, #0xf", "isb", "msr cntp_ctl_el0, xzr", "msr cntv_ctl_el0, xzr",
        "dsb sy", options(nostack)) };
    STATE[slot].store(PARKED, Ordering::Release);
    loop { unsafe { asm!("wfe", options(nomem, nostack)) }; }
}

/// A secondary's life: online, then pings answered until it is told to park.
extern "C" fn secondary_main(slot: u64) -> ! {
    MAILBOX.passed_slot.store(slot, Ordering::Relaxed);
    MAILBOX.stage.store(5, Ordering::Release);
    unsafe { asm!("msr tpidr_el1, {}", "isb", in(reg) slot, options(nostack)) };
    MAILBOX.stage.store(6, Ordering::Release);
    install_guard();
    MAILBOX.stage.store(7, Ordering::Release);
    unsafe { asm!("msr cntp_ctl_el0, xzr", "msr cntv_ctl_el0, xzr", options(nostack)) };
    MAILBOX.stage.store(8, Ordering::Release);
    unsafe { asm!("mov x9, #1", "msr S3_5_C15_C1_1, x9", "isb", out("x9") _, options(nostack)) };
    MAILBOX.stage.store(9, Ordering::Release);
    // The identity map was only for the switch.
    unsafe { asm!("mrs x9, tcr_el1", "orr x9, x9, #0x80", "msr tcr_el1, x9", "isb", "tlbi vmalle1", "dsb sy", "isb", out("x9") _, options(nostack)) };
    MAILBOX.stage.store(10, Ordering::Release);
    let slot = slot as usize;
    let count = TARGET_COUNT.load(Ordering::Acquire);
    MAILBOX.target_count.store(count, Ordering::Relaxed);
    MAILBOX.stage.store(11, Ordering::Release);
    if slot == 0 || slot >= count || slot >= MAX_CPUS {
        // Keep the bad release isolated until the boot CPU takes recovery.
        loop {
            // SAFETY: this core has no valid scheduler slot and must not run tasks.
            unsafe { asm!("wfe", options(nomem, nostack)) }
        }
    }
    MAILBOX.stage.store(12, Ordering::Release);
    // Keep the release handshake in the static image. The boot CPU owns the
    // heap-backed IPI table until every secondary has reported its affinity.
    MAILBOX.reported_mpidr.store(apple_aic::current_mpidr(), Ordering::Relaxed);
    // Publishing ONLINE lets the boot CPU reuse the mailbox for another core.
    MAILBOX.stage.store(13, Ordering::Release);
    STATE[slot].store(ONLINE, Ordering::Release);
    unsafe { asm!("dsb sy", "sev", options(nostack)) };
    while !PARK.load(Ordering::Acquire) && !ENTER_SCHED.load(Ordering::Acquire) {
        stop_if_requested(slot);
        if unsafe { apple_aic::mkp_apple_wait_event(false) } != 2 {
            continue;
        }
        let sources = apple_aic::take_fiq(true);
        EARLY_IPI_SR[slot].store(sources.ipi_status, Ordering::Relaxed);
        if sources.ipi {
            if let Some(t) = targets().get(slot) {
                t.take_vectors(|v| match v {
                    VECTOR_PING => PONGS.acknowledge(slot),
                    VECTOR_PARK => PARK.store(true, Ordering::Release),
                    VECTOR_ENTER_SCHED => ENTER_SCHED.store(true, Ordering::Release),
                    _ => {}
                });
            }
        }
    }
    stop_if_requested(slot);
    if ENTER_SCHED.load(Ordering::Acquire) && !PARK.load(Ordering::Acquire) {
        use makepad_os_core::hal::{Arch, CoreRole};
        let _ = apple_aic::take_fiq(true);
        apple_mmu::enable_ttbr0();
        super::super::vectors::install();
        timer::arm_tick_ms(4);
        let mpidr = apple_aic::current_mpidr();
        let is_big = CORE_IS_BIG[slot].load(Ordering::Acquire);
        super::super::psci::register_apple_core(slot, mpidr, CoreRole::OsJit, is_big, true);
        super::super::apple_cpu_dvfs::register_core(slot, mpidr);
        SCHED_JOINED[slot].store(true, Ordering::Release);
        unsafe { asm!("dsb sy", "sev", options(nostack)) };
        super::super::Arm64::enable_irqs();
        super::super::sched_arm64::idle_loop();
    }
    unsafe { asm!("msr daifset, #0xf", "isb", "msr cntp_ctl_el0, xzr", "msr cntv_ctl_el0, xzr",
        "mov x9, #1", "msr S3_5_C15_C1_1, x9", "isb", out("x9") _, options(nostack)) };
    let park = PARK_PAGE_PA.load(Ordering::Acquire);
    if park != 0 {
        let stack = STACK_BASES[slot].load(Ordering::Acquire);
        let target = &targets()[slot] as *const IpiTarget as u64;
        // Fixed register inputs survive cache maintenance. After cleaning the stack there
        // are no Rust calls, spills or returns before the MMU-off trampoline.
        unsafe { asm!(
            "mrs x5, ctr_el0", "ubfx x5, x5, #16, #4", "mov x6, #4", "lsl x6, x6, x5",
            "neg x7, x6", "add x5, x3, #64", "and x3, x3, x7",
            "2: dc civac, x3", "add x3, x3, x6", "cmp x3, x5", "b.lo 2b",
            "add x5, x4, #16, lsl #12", "and x4, x4, x7",
            "3: dc civac, x4", "add x4, x4, x6", "cmp x4, x5", "b.lo 3b", "dsb sy",
            "mrs x9, tcr_el1", "bic x9, x9, #0x80", "msr tcr_el1, x9", "isb",
            "tlbi vmalle1", "ic iallu", "dsb sy", "isb", "br x2",
            in("x0") park + (PARK_RELEASE_OFF + slot * 8) as u64,
            in("x1") park + (PARK_ACK_OFF + slot * 8) as u64,
            in("x2") park, in("x3") target, in("x4") stack, options(noreturn, nostack)
        ) };
    }
    STATE[slot].store(PARKED, Ordering::Release);
    loop {
        unsafe { asm!("wfe", options(nomem, nostack)) }
    }
}

/// Transitions all online Apple secondary cores from Stage-2 idle wait into the full MakepadOS
/// `sched_arm64` scheduler (with 16 KiB `TTBR0`, `VBAR_EL1`, and 4 ms host timer FIQ).
/// Must be called on core 0 after `apple_mmu::clear_boot_identity()`, `apple_mmu::enable_ttbr0()`,
/// `apple_aic::install_fiq_handler()`, `vectors::install()`, and `sched_arm64::init_bsp()`.
pub(in crate::arch::arm64) fn enter_scheduler() -> (usize, usize, usize) {
    use makepad_os_core::hal::CoreRole;
    let boot_mpidr = apple_aic::current_mpidr();
    let list = targets();
    let boot_big = if list.is_empty() {
        mpidr_is_p_core(boot_mpidr)
    } else {
        CORE_IS_BIG[0].load(Ordering::Acquire)
    };
    super::super::psci::register_apple_core(0, boot_mpidr, CoreRole::OsJit, boot_big, true);
    super::super::apple_cpu_dvfs::register_core(0, boot_mpidr);
    let mut p_cores = usize::from(boot_big);
    let mut e_cores = usize::from(!boot_big);
    if list.len() <= 1 {
        return (1, p_cores, e_cores);
    }
    ENTER_SCHED.store(true, Ordering::Release);
    let mut expected = 0usize;
    for slot in 1..list.len().min(MAX_CPUS) {
        if STATE[slot].load(Ordering::Acquire) == ONLINE {
            expected += 1;
            apple_aic::send_ipi_slot(slot, VECTOR_ENTER_SCHED);
        }
    }
    unsafe { asm!("dsb sy", "sev", options(nostack)) };
    let start = timer::monotonic_ns();
    while timer::monotonic_ns().saturating_sub(start) < 25_000_000 {
        let joined = (1..list.len().min(MAX_CPUS))
            .filter(|&slot| SCHED_JOINED[slot].load(Ordering::Acquire))
            .count();
        if joined >= expected {
            break;
        }
        core::hint::spin_loop();
    }
    let mut total = 1usize;
    for slot in 1..list.len().min(MAX_CPUS) {
        if SCHED_JOINED[slot].load(Ordering::Acquire) {
            let is_big = CORE_IS_BIG[slot].load(Ordering::Acquire);
            p_cores += usize::from(is_big);
            e_cores += usize::from(!is_big);
            total += 1;
        }
    }
    (total, p_cores, e_cores)
}

/// Only stacks that have never been offered to a CPU may be reclaimed on failure.
struct Stacks {
    pages: [Option<GuardedStack>; MAX_CPUS],
}

impl Drop for Stacks {
    fn drop(&mut self) {
        for stack in self.pages.iter_mut().filter_map(Option::take) { stack.release(); }
    }
}

pub struct Smp {
    /// Slot 0 is the boot CPU; the AIC sends IPIs by this order.
    pub targets: &'static [IpiTarget],
    wakes: Vec<(u64, WakeMethod)>,
    stage1_sec_entry_pa: Option<u64>,
    single_die: bool,
    park_page: Option<ParkPage>,
    unconfirmed_release: bool,
    unwakeable: usize,
    error: Option<String>,
    ping: ping::Ping,
}

pub fn scheduler_ready() -> bool {
    let list = targets();
    (1..list.len()).all(|i| SCHED_JOINED[i].load(Ordering::Acquire))
}

pub(super) fn report_secondary_faults(log: &mut dyn core::fmt::Write) {
    dma_sync(EL2_TRAPS.as_ptr() as u64, core::mem::size_of_val(&EL2_TRAPS));
    for slot in 1..targets().len() {
        let Some(trap) = EL2_TRAPS[slot].snapshot() else { continue };
        let sr = EARLY_IPI_SR[slot].load(Ordering::Relaxed);
        let status = (sr != u64::MAX).then_some(sr);
        let _ = writeln!(log, "[smp] EL2 {trap:x?} IPI_SR={status:x?}");
    }
}

/// A CPU that consumed a stack may still be executing. Only a hardware restart can
/// safely repeat the release. Persist the attempt before resetting to avoid a loop.
pub fn record_startup(ready: bool, log: &mut dyn core::fmt::Write) -> bool {
    use makepad_os_core::hal::HalError;
    const KEY: &[u8] = b"/boot/smp_retry";
    let retry = super::super::boot_store::with_store(|s| {
        if !s.device().is_persistent() { return Ok(false); }
        let marked = match s.open_kv_read(KEY) {
            Ok(_) => true,
            Err(HalError::NotFound) => false,
            Err(e) => return Err(e),
        };
        match ping::startup_action(ready, marked) {
            ping::StartupAction::ClearMarker => {
                s.delete_kv(KEY)?;
                s.flush()?;
                Ok(false)
            }
            ping::StartupAction::MarkAndRestart => {
                s.put_kv(KEY, b"1")?;
                s.flush()?;
                Ok(true)
            }
            ping::StartupAction::Hold => Ok(false),
        }
    });
    match retry {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(log, "[smp] cannot record CPU startup state: {e:?}");
            false
        }
    }
}

impl Smp {
    /// The cores of the FDT, boot CPU first, and how each one is woken. Needs the heap.
    pub fn prepare(dtb: &DtbView, info: &ApplePlatformInfo, boot_mpidr: u64) -> Self {
        let mut list = Vec::from([IpiTarget::new(boot_mpidr)]);
        let mut wakes = collect_secondary_cpus(info, boot_mpidr);
        wakes.truncate(MAX_CPUS - 1);
        list.extend(wakes.iter().map(|&(id, _)| IpiTarget::new(id)));
        let single_die = info.aic.map_or(1, |a| a.die_count) <= 1;
        let stage1_sec_entry_pa = dtb
            .find_node(|n| n.name == "chosen")
            .and_then(|n| n.prop("makepad,stage1-secondary-entry-pa"))
            .and_then(|p| p.as_u64())
            .filter(|&pa| pa != 0 && pa % 8 == 0);
        let targets: &'static [IpiTarget] = Box::leak(list.into_boxed_slice());
        let dies = info.aic.map_or(1, |a| a.die_count);
        let key = |id: u64| super::super::apple_kexec::boot_mpidr_match_key(id, dies);
        for (slot, target) in targets.iter().enumerate().take(MAX_CPUS) {
            CORE_IS_BIG[slot].store(mpidr_is_p_core(target.mpidr()), Ordering::Release);
        }
        info.visit_cpus(|mpidr, class| {
            let k = key(mpidr);
            for (slot, target) in targets.iter().enumerate().take(MAX_CPUS) {
                if key(target.mpidr()) == k {
                    let is_big = match class {
                        makepad_os_core::rt::CoreClass::Big => true,
                        makepad_os_core::rt::CoreClass::Little => false,
                        makepad_os_core::rt::CoreClass::Any => mpidr_is_p_core(mpidr),
                    };
                    CORE_IS_BIG[slot].store(is_big, Ordering::Release);
                    break;
                }
            }
        });
        TARGET_COUNT.store(targets.len(), Ordering::Release);
        TARGETS.store(targets.as_ptr().cast_mut(), Ordering::Release);
        STATE[0].store(ONLINE, Ordering::Release);
        Self {
            targets, wakes, stage1_sec_entry_pa, single_die, park_page: None,
            unconfirmed_release: false, unwakeable: 0, error: None, ping: ping::Ping::default(),
        }
    }

    pub fn online(&self) -> usize {
        STATE.iter().filter(|s| s.load(Ordering::Acquire) == ONLINE).count()
    }

    pub fn ready(&self, expected: usize) -> bool {
        !self.unconfirmed_release && self.error.is_none()
            && expected == self.targets.len() && self.online() == expected
            && self.ping.complete(expected)
    }

    pub(super) fn report_failure(&self, log: &mut dyn core::fmt::Write) {
        let pa = virt_to_phys(self.targets.as_ptr() as u64);
        let _ = writeln!(log, "[smp] target_pa={pa:x?} frozen missing={:#x}", self.ping.missing);
        report_secondary_faults(log);
    }

    /// Wakes every core with a wake method, one at a time; then pings them all.
    pub(super) fn start(&mut self, aic: Option<&AppleAic>, log: &mut dyn core::fmt::Write) {
        if self.wakes.iter().all(|&(_, w)| w == WakeMethod::None) {
            self.unwakeable = self.wakes.len();
            let _ = writeln!(log, "[smp] {}", self.status());
            return;
        }
        // Acquire every stack before releasing the first CPU.
        let mut stacks = Stacks { pages: [const { None }; MAX_CPUS] };
        for (i, &(_, wake)) in self.wakes.iter().enumerate() {
            if wake == WakeMethod::None { continue; }
            let Some(stack) = GuardedStack::new(i + 1) else {
                self.error = Some(String::from("cannot map guarded secondary stack"));
                let _ = writeln!(log, "[smp] {}", self.status());
                return;
            };
            stacks.pages[i + 1] = Some(stack);
        }
        let affinity_mask = if self.single_die { 0xffff } else { 0xff_00ff_ffff };
        if let Err(e) = self.set_up_launch(affinity_mask) {
            self.error = Some(String::from(e));
            let _ = writeln!(log, "[smp] {e}");
            return;
        }
        let entry_pa = virt_to_phys(core::ptr::addr_of!(mkp_apple_secondary_start) as u64);
        let Some(entry_pa) = entry_pa else {
            self.error = Some(String::from("trampoline not mapped"));
            return;
        };
        match ParkPage::prepare(&self.wakes) {
            Ok(park) => {
                PARK_PAGE_PA.store(park.pa, Ordering::Release);
                self.park_page = Some(park);
            }
            Err(e) => { let _ = writeln!(log, "[smp] {e}"); }
        }
        let stage1_cell = self.stage1_sec_entry_pa.and_then(|pa| {
            Regs::map_flags(pa, 8, PteFlags::KernelRw).ok()
        });
        let mut use_stage1_trampoline = false;
        // Clean the full kernel image and every active TTBR0/TTBR1 page table (including any
        // heap-allocated tables created by `ParkPage::prepare` or `map_mmio_16k`) to PoC before
        // releasing secondaries.
        let k_start = core::ptr::addr_of!(super::__kernel_start) as u64;
        let k_end = core::ptr::addr_of!(super::__kernel_end) as u64;
        let guard = super::boot_stack_guard();
        dcache_clean_range(k_start, (guard - k_start) as usize);
        let rest = guard + PAGE_SIZE_16K as u64;
        dcache_clean_range(rest, (k_end - rest) as usize);
        // The EL2 writer has caches off. Evict zeroed lines before any release.
        dma_sync(EL2_TRAPS.as_ptr() as u64, core::mem::size_of_val(&EL2_TRAPS));
        apple_mmu::clean_boot_tables_for_smp();
        // The IPI target array lives on the heap, outside the image cleaned above.
        // Secondaries first consult it when handling their initial ping.
        dcache_clean_range(self.targets.as_ptr() as u64, core::mem::size_of_val(self.targets));
        let mut blocks = Vec::new();
        let boot = self.targets[0].mpidr();
        let cluster_mask = if self.single_die { 0xff00 } else { !0xff };
        let same_cluster = |id: u64| id & cluster_mask == boot & cluster_mask;
        let order = (0..self.wakes.len()).filter(|&i| same_cluster(self.wakes[i].0))
            .chain((0..self.wakes.len()).filter(|&i| !same_cluster(self.wakes[i].0)));
        for i in order {
            let slot = i + 1;
            let (fdt_mpidr, wake) = self.wakes[i];
            if wake == WakeMethod::None {
                self.unwakeable += 1;
                continue;
            }
            let Some(stack) = stacks.pages[slot].take() else {
                self.error = Some(String::from("no memory for stacks"));
                break;
            };
            STACK_BASES[slot].store(stack.base, Ordering::Release);
            // SAFETY: the boot CPU alone writes the launch block, between wakes.
            unsafe {
                let l = &mut *LAUNCH.get();
                l.stack = stack.top();
                l.slot = slot as u64;
            }
            dma_sync(LAUNCH.get() as u64, core::mem::size_of::<Launch>());
            MAILBOX.stage.store(0, Ordering::Relaxed);
            MAILBOX.last_entry_mpidr.store(u64::MAX, Ordering::Relaxed);
            MAILBOX.reported_mpidr.store(u64::MAX, Ordering::Relaxed);
            MAILBOX.passed_slot.store(u64::MAX, Ordering::Relaxed);
            MAILBOX.target_count.store(0, Ordering::Relaxed);
            // Spin-table releases already select the core. Native resets can share a Stage-1 cell.
            MAILBOX.target.store(fdt_mpidr & affinity_mask, Ordering::Release);
            dma_sync(core::ptr::addr_of!(MAILBOX) as u64, core::mem::size_of::<LaunchMailbox>());
            if matches!(wake, WakeMethod::ApplePmgr { .. }) && !use_stage1_trampoline {
                if let Some(cell) = stage1_cell {
                    // Publish the entry last, after this core's stack, tables and code are visible.
                    let result = cell.write64(0, entry_pa).and_then(|_| {
                        dma_sync(cell.va(), 8);
                        cell.read64(0)
                    });
                    if result != Ok(entry_pa) {
                        self.error = Some(format!("Stage-1 cell {:x?} read back {result:x?}, expected {entry_pa:#x}", self.stage1_sec_entry_pa));
                        self.unconfirmed_release = true;
                        break;
                    }
                    use_stage1_trampoline = true;
                }
            }
            if let Err(e) = release(fdt_mpidr, wake, entry_pa, use_stage1_trampoline, &mut blocks) {
                self.error = Some(format!("CPU {slot}: {e}"));
                if use_stage1_trampoline {
                    // A previously parked core can already have consumed the published stack.
                    self.unconfirmed_release = true;
                    break;
                }
                STACK_BASES[slot].store(0, Ordering::Release);
                stack.release();
                continue;
            }
            if !wait_online(slot, timer::freq_hz() * 2 / 5) {
                self.unconfirmed_release = true;
                let readback = stage1_cell.map(|cell| {
                    dma_sync(cell.va(), 8);
                    cell.read64(0)
                });
                dma_sync(core::ptr::addr_of!(MAILBOX) as u64, core::mem::size_of::<LaunchMailbox>());
                let stage = match MAILBOX.stage.load(Ordering::Acquire) {
                    0 => "awaiting target", 1 => "trampoline", 2 => "host EL matched", 3 => "TTBRs loaded",
                    4 => "MMU on", 5 => "secondary_main", 6 => "TPIDR set", 7 => "guard installed",
                    8 => "timers disabled", 9 => "IPI cleared", 10 => "identity disabled",
                    11 => "target count loaded", 12 => "slot checked", 13 => "MPIDR reported",
                    14 => "host EL mismatch", _ => "invalid",
                };
                let passed = MAILBOX.passed_slot.load(Ordering::Acquire);
                let passed_slot = (passed != u64::MAX).then_some(passed);
                let target_count = MAILBOX.target_count.load(Ordering::Acquire);
                let online = STATE[slot].load(Ordering::Acquire) == ONLINE;
                let last = MAILBOX.last_entry_mpidr.load(Ordering::Acquire);
                let last_entry = (last != u64::MAX).then_some(last);
                let rvbar = match wake {
                    WakeMethod::ApplePmgr { impl_reg_pa, .. } => Some(Regs::map(impl_reg_pa, 8).and_then(|r| r.read64(0))),
                    _ => None,
                };
                self.error = Some(format!(
                    "CPU {slot} silent: mpidr={fdt_mpidr:#x} last_entry={last_entry:x?} stage={stage} passed_slot={passed_slot:?} targets={target_count} online={online} published_mpidr={:#x} entry_pa={entry_pa:#x} s1_cell={:x?} readback={readback:x?} use_s1={use_stage1_trampoline} rvbar={rvbar:x?} seam={} serror={}",
                    self.targets[slot].mpidr(), self.stage1_sec_entry_pa, super::apple_hw::seam_faults(), super::apple_hw::serror_pending(),
                ));
                break;
            }
            // wait_online acquired this core's release before we reuse its mailbox.
            let reported = MAILBOX.reported_mpidr.load(Ordering::Relaxed);
            if reported == u64::MAX || reported & affinity_mask != fdt_mpidr & affinity_mask {
                self.error = Some(format!("CPU {slot}: unexpected affinity {reported:#x}, expected {fdt_mpidr:#x}"));
                self.unconfirmed_release = true;
                break;
            }
            self.targets[slot].set_mpidr(reported);
        }
        let mut online = 0u64;
        for slot in 1..self.targets.len() {
            if STATE[slot].load(Ordering::Acquire) == ONLINE { online |= 1 << slot; }
        }
        self.ping = PONGS.probe(online, timer::freq_hz(), timer::counter, |mut slots| {
            while slots != 0 {
                let slot = slots.trailing_zeros();
                slots &= slots - 1;
                if let Some(aic) = aic {
                    aic.send_ipi(slot, VECTOR_PING);
                } else {
                    apple_aic::send_ipi_slot(slot as usize, VECTOR_PING);
                }
            }
            // SAFETY: wake the early WFE loop. Only a fast IPI taken through FIQ counts.
            unsafe { asm!("dsb sy", "sev", options(nostack)) };
        });
        let _ = writeln!(log, "[smp] {}", self.status());
    }

    /// The launch block for every core: the boot CPU's translation registers, with a 16 KiB L3
    /// identity mapping of the secondary trampoline in the low tables (clearing the boot 32 MiB
    /// switch block first so low-RAM loads never straddle Stage-1 CTRR/SAPT boundaries).
    fn set_up_launch(&self, affinity_mask: u64) -> Result<(), &'static str> {
        let host_el = super::host_mode().kernel_el().ok_or("unsupported boot CPU translation regime")?;
        let start = core::ptr::addr_of!(mkp_apple_secondary_start) as u64;
        let end = core::ptr::addr_of!(mkp_apple_secondary_end) as u64;
        let pa = virt_to_phys(start).ok_or("trampoline not mapped")?;
        apple_mmu::clear_boot_identity();
        let page_mask = !(PAGE_SIZE_16K as u64 - 1);
        let len = end.saturating_sub(start).max(1);
        let mut off = 0u64;
        while off < len {
            let p = (pa + off) & page_mask;
            apple_mmu::ensure_ttbr0_exec_page(p).map_err(|_| "cannot map secondary trampoline")?;
            off += PAGE_SIZE_16K as u64;
        }
        let (mair, tcr, ttbr0, ttbr1): (u64, u64, u64, u64);
        unsafe {
            asm!("mrs {}, mair_el1", "mrs {}, tcr_el1", "mrs {}, ttbr0_el1", "mrs {}, ttbr1_el1",
                 out(reg) mair, out(reg) tcr, out(reg) ttbr0, out(reg) ttbr1, options(nomem, nostack));
            let l = &mut *LAUNCH.get();
            *l = Launch { mair, tcr: tcr & !0x80, ttbr0, ttbr1, sctlr: SCTLR_EL1_MMU_ON, entry: secondary_main as *const () as u64, stack: 0, slot: 0, affinity_mask, host_el };
        }
        Ok(())
    }

    pub fn stop_for_reboot(&self) -> Result<(), &'static str> {
        stop_others();
        if self.unconfirmed_release { return Err("unconfirmed CPU release"); }
        makepad_os_core::safe_hw::poll_bounded(timer::monotonic_ns, 100_000_000, 10_000_000, || {
            Ok(STATE[1..self.targets.len()].iter().all(|s| s.load(Ordering::Acquire) != ONLINE).then_some(()))
        }, core::hint::spin_loop).map_err(|_| "secondary CPU did not stop")
    }

    pub fn kexec_safe(&self) -> bool {
        !self.unconfirmed_release && (self.online() <= 1 || self.park_page.is_some())
    }

    pub fn kexec_handoff(&self) -> Option<SmpKexecHandoff> {
        let park = self.park_page?;
        let releases: Vec<_> = self.wakes.iter().enumerate().filter_map(|(i, &(id, _))| {
            let slot = i + 1;
            (STATE[slot].load(Ordering::Acquire) == ONLINE).then_some((id, park.pa + (PARK_RELEASE_OFF + slot * 8) as u64))
        }).collect();
        if releases.is_empty() { return None; }
        Some(SmpKexecHandoff { park_page: DtbMemRegion { base: park.pa, size: PAGE_SIZE_16K as u64 },
            single_die: self.single_die, releases })
    }

    pub fn park_for_kexec(&self, aic: Option<&AppleAic>) -> Result<(), &'static str> {
        if self.unconfirmed_release { return Err("unconfirmed secondary CPU release; kexec blocked"); }
        let online = (1..self.targets.len()).filter(|&s| STATE[s].load(Ordering::Acquire) == ONLINE);
        if online.clone().next().is_none() { return Ok(()); }
        let park = self.park_page.ok_or("no SMP park page")?;
        for slot in online.clone() {
            park.clear(PARK_RELEASE_OFF, slot);
            park.clear(PARK_ACK_OFF, slot);
        }
        unsafe { asm!("dsb sy", options(nostack)) };
        PARK.store(true, Ordering::Release);
        let start = timer::counter();
        let limit = timer::freq_hz() / 10;
        let interval = timer::freq_hz() / 200;
        let mut next_ipi = 0;
        loop {
            let elapsed = timer::counter().wrapping_sub(start);
            let mut all_parked = true;
            for slot in online.clone() {
                match park.acknowledgement(slot) {
                    1 => continue,
                    0 => all_parked = false,
                    _ => return Err("invalid secondary park acknowledgement"),
                }
                if elapsed >= next_ipi {
                    if let Some(aic) = aic { aic.send_ipi(slot as u32, VECTOR_PARK); }
                }
            }
            if all_parked { break; }
            if elapsed >= limit { return Err("secondary failed to park for kexec"); }
            if elapsed >= next_ipi { next_ipi = elapsed + interval; }
            core::hint::spin_loop();
        }
        timer::delay_us(100);
        for slot in online { STATE[slot].store(PARKED, Ordering::Release); }
        Ok(())
    }

    pub fn status(&self) -> String {
        let mut text = format!("SMP {}/{} CPUs online", self.online(), self.targets.len());
        let sent = self.ping.targets.count_ones();
        if sent > 0 {
            text += &format!(", IPI ping {}/{}", sent - self.ping.missing.count_ones(), sent);
            if self.ping.retries != 0 { text += &format!(", retries {}", self.ping.retries); }
            if self.ping.missing != 0 { text += &format!(", missing slots {:#x}", self.ping.missing); }
        }
        let parked = STATE.iter().filter(|s| s.load(Ordering::Acquire) == PARKED).count();
        if parked > 0 {
            text += &format!(", {parked} parked");
        }
        if self.unwakeable > 0 {
            text += &format!(", {} without a wake method", self.unwakeable);
        }
        if let Some(e) = &self.error {
            text += &format!(" ({e})");
        }
        text
    }
}

fn wait_online(slot: usize, ticks: u64) -> bool {
    let start = timer::counter();
    let step = (timer::freq_hz() / 1000).max(1);
    let mut next_sev = start.wrapping_add(step);
    while STATE[slot].load(Ordering::Acquire) != ONLINE {
        let now = timer::counter();
        if now.wrapping_sub(start) >= ticks { return false; }
        if now.wrapping_sub(next_sev) < (u64::MAX / 2) {
            unsafe { asm!("dsb sy", "sev", options(nostack)) };
            next_sev = now.wrapping_add(step);
        }
        core::hint::spin_loop();
    }
    true
}

/// Releases one secondary via its spin table, Stage-1 v16+ trampoline + PMGR, or unlocked RVBAR + PMGR.
fn release(
    fdt_mpidr: u64,
    wake: WakeMethod,
    entry_pa: u64,
    use_stage1_trampoline: bool,
    pages: &mut Vec<(u64, u64)>,
) -> Result<(), &'static str> {
    match wake {
        WakeMethod::SpinTable { release_pa } => {
            if release_pa & 7 != 0 { return Err("unaligned cpu-release-addr"); }
            let page = release_pa & !(PAGE_SIZE_16K as u64 - 1);
            let va = match pages.iter().find(|p| p.0 == page) {
                Some(&(_, va)) => va,
                None => {
                    let va = map_device(DtbMemRegion { base: page, size: PAGE_SIZE_16K as u64 },
                        PteFlags::NormalNcDma).ok_or("cannot map spin table")?;
                    pages.push((page, va));
                    va
                }
            };
            unsafe {
                ((va + (release_pa - page)) as *mut u64).write_volatile(entry_pa);
                asm!("dsb sy", "sev", options(nostack));
            }
            Ok(())
        }
        WakeMethod::ApplePmgr { impl_reg_pa, pmgr_start_pa, bit } => {
            if bit >= 32 { return Err("invalid PMGR core bit"); }
            if !use_stage1_trampoline && entry_pa & !RVBAR_ADDR_MASK != 0 { return Err("unrepresentable RVBAR address"); }
            let off = (pmgr_start_pa & 0xfff) as u32;
            let core = (fdt_mpidr & 0xff) as u32;
            let per_cluster = matches!(off, 0x8 | 0xc | 0x10 | 0x14);
            if per_cluster && core >= 32 { return Err("invalid cluster core bit"); }
            if !use_stage1_trampoline {
                let rvbar = Regs::map(impl_reg_pa, 8)?;
                let orig = rvbar.read64(0)?;
                if orig & 1 != 0 { return Err("RVBAR locked by firmware"); }
                let preserved = (orig & 0xffff_0000_0000_0000) | entry_pa;
                let mut rb = orig;
                for value in [preserved, entry_pa] {
                    rvbar.write64(0, value)?;
                    unsafe { asm!("dsb sy", options(nostack)) };
                    rb = rvbar.read64(0)?;
                    if rb & RVBAR_ADDR_MASK == entry_pa { break; }
                }
                if rb & RVBAR_ADDR_MASK != entry_pa { return Err("RVBAR write did not take"); }
            }
            if !per_cluster { return Regs::map(pmgr_start_pa, 4)?.update(0, 1 << bit, 1 << bit); }
            let misc = Regs::map(pmgr_start_pa & !0xfff, 0x20)?;
            misc.write(0x4, 1 << bit)?;
            unsafe { asm!("dsb sy", options(nostack)) };
            if use_stage1_trampoline {
                misc.write(off, 1 << core)?;
            } else if matches!(off, 0x8 | 0xc) {
                misc.write(0x8, if off == 0x8 { 1 << core } else { 0 })?;
                misc.write(0xc, if off == 0xc { 1 << core } else { 0 })?;
            } else {
                misc.write(off, 1 << core)?;
            }
            unsafe { asm!("dsb sy", "sev", options(nostack)) };
            Ok(())
        }
        WakeMethod::None => Err("no wake method"),
    }
}
