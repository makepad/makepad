//! Remote kernel iteration: the OTA frame service on the serial line, and `kexec`, which
//! replaces the running kernel with a pushed one without going through firmware.
//!
//! The incoming kernel is loaded into fresh frames and mapped in fresh page tables while this
//! kernel keeps running normally. A failed rendezvous releases the staged image. After APs
//! commit to parking, a missing CR3 acknowledgement requires reset to keep both roots intact.

use crate::arch::x86_64::context::fpu_quiesce;
use crate::arch::x86_64::idt::VEC_HALT;
use crate::arch::x86_64::percpu::{self, cpu};
use crate::arch::x86_64::time::monotonic_ns;
use crate::arch::x86_64::{apic, cli, hardware_reboot, read_cr4, write_cr4, CR4_PGE};
use crate::dev::serial::{self, RawWriter};
use crate::mm::{self, phys_to_virt, vmm, with_buddy, PAGE_SIZE};
use crate::sched;
use crate::sched::futex::futex_wait;
use alloc::vec::Vec;
use core::arch::asm;
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::{
    BootInfo, PhysSpan, Pstore, BOOT_FLAG_AB_CONFIG, BOOT_FLAG_KEXEC, BOOT_FLAG_ROLLED_BACK, BOOT_FLAG_TRIAL_BOOT, BSP_STACK_SIZE, MAX_BOOT_RESERVED, PHYS_AP_PARK_STUB, PHYS_KEXEC_TRAMPOLINE, PHYS_LOW_RESERVED_END, VA_BSP_STACK_TOP,
    VA_HHDM_BASE, VA_KERNEL_BASE, VA_WC_BASE,
};
use makepad_os_core::elf::{load_elf64, ElfError, ElfLoadTarget, ParsedElf64, EM_X86_64};
use makepad_os_core::hal::{CoreRole, HalError, PageFlags, PhysAddr, VirtAddr};
use makepad_os_core::ota::{OtaAck, OtaHeader, OtaStatus, OtaStreamParser, ParseStep, PushKind, OTA_FLAG_DRY_RUN, OTA_FLAG_EXPECT_ACK, OTA_FLAG_SIGNED};
use makepad_os_core::paging::{PageTableMem, X64PageTable};
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::slab::MAX_CPUS;

const FOUR_GIB: u64 = 4 << 30;
const HUGE: u64 = 2 << 20;
const STACK_ORDER: usize = 5; // 128 KiB
const MIN_PT_POOL_ORDER: usize = 5; // 128 KiB
/// The largest payload a frame may carry. Far above any kernel image; what is really
/// available is decided by the allocation, which fails cleanly.
const MAX_OTA_PAYLOAD: usize = 256 << 20;
/// A frame that stops arriving for this long is dropped and the parser hunts for the next one.
const FRAME_STALL_NS: u64 = 2_000_000_000;
const PARK_TIMEOUT_NS: u64 = 2_000_000_000;
/// How long the OTA service sleeps between two looks at a quiet line. The UART raises no
/// interrupt and its FIFO holds 16 bytes, 1.39 ms at 115200 baud: a longer sleep would lose the
/// start of a frame.
const LINE_NAP_NS: u64 = 1_000_000;
/// The same on a machine without a UART, where only a self-update's request can come.
const NO_LINE_NAP_NS: u64 = 50_000_000;

/// `cli; mov cr3, rdi; mov rsp, rdx; xor rbp, rbp; push 0; mov rdi, rcx; jmp rsi`
/// with rdi = new PML4, rsi = entry, rdx = stack top, rcx = BootInfo (direct-map address).
const KEXEC_TRAMPOLINE: [u8; 17] = [0xFA, 0x0F, 0x22, 0xDF, 0x48, 0x89, 0xD4, 0x48, 0x31, 0xED, 0x6A, 0x00, 0x48, 0x89, 0xCF, 0xFF, 0xE6];
/// Stackless, with interrupts, timer, virtualization and global translations off.
/// The only write after switching tables is the actual CR3 readback to this AP's
/// aligned word through the writable direct map. The identity map stays RX.
const AP_PARK_STUB: [u8; 12] = [
    0x0F, 0x22, 0xDF, // mov cr3, rdi
    0x0F, 0x20, 0xD8, // mov rax, cr3
    0x48, 0x89, 0x06, // mov [rsi], rax
    0xF4, 0xEB, 0xFD, // 1: hlt; jmp 1b
];
const PARK_WORDS: u64 = PHYS_AP_PARK_STUB + 64;
const _: () = {
    assert!(MAX_CPUS <= 64 && PHYS_AP_PARK_STUB + AP_PARK_STUB.len() as u64 <= PARK_WORDS);
    assert!(PARK_WORDS % 8 == 0 && PARK_WORDS + MAX_CPUS as u64 * 8 <= PHYS_LOW_RESERVED_END);
};

/// Bit zero (the BSP) opens a reversible rendezvous. Each AP adds its own bit
/// with IRQs off. Clearing just bit zero commits all participants at once,
/// while clearing the whole word cancels even a concurrently arriving IPI.
const OPEN: u64 = 1;
static READY: AtomicU64 = AtomicU64::new(0);
static NEW_PML4: AtomicU64 = AtomicU64::new(0);

pub fn park_requested() -> bool {
    READY.load(Ordering::Acquire) & OPEN != 0
}

fn park_words() -> &'static [AtomicU64; MAX_CPUS] {
    // SAFETY: low_pages_ok reserves this aligned area in the trampoline page
    // across both epochs. Only the BSP initializes it and each AP writes once.
    unsafe { &*phys_to_virt(PARK_WORDS).cast() }
}

fn park_spin() {
    vmm::service_shootdown();
    core::hint::spin_loop();
}

/// Called with interrupts disabled from VEC_HALT or a cooperative RT safe point.
/// A late IPI after cancellation is harmless. Until commit no AP uses staged
/// memory, disables its timer or leaves VMX/SVM, so it can simply return.
pub fn on_halt_ipi() {
    let core = percpu::core_id();
    let bit = 1u64 << core;
    if core == 0 || READY.try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
        (state & OPEN != 0).then_some(state | bit)
    }).is_err() {
        return;
    }
    let waiting = |state: u64| state & (OPEN | bit) == (OPEN | bit);
    let committed = match poll_bounded(monotonic_ns, PARK_TIMEOUT_NS, u32::MAX, || {
        let state = READY.load(Ordering::Acquire);
        Ok((!waiting(state)).then_some(state))
    }, park_spin) {
        Ok(state) => state,
        // Cancel only if this AP is still waiting. A concurrent BSP commit wins.
        Err(_) => READY.try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
            waiting(state).then_some(0)
        }).err().unwrap_or(0),
    };
    if committed & bit == 0 { return; }
    apic::timer_mask();
    crate::arch::x86_64::vmm::quiesce_this_core();
    // SAFETY: the stub is identity-mapped in both roots. No access to this
    // epoch's stack, code or data follows the switch inside the stub, and no
    // thread switch precedes it.
    unsafe {
        fpu_quiesce();
        write_cr4(read_cr4() & !CR4_PGE);
        asm!(
            "jmp {entry}",
            entry = in(reg) PHYS_AP_PARK_STUB,
            in("rdi") NEW_PML4.load(Ordering::Acquire),
            in("rsi") &park_words()[core as usize],
            options(noreturn)
        )
    }
}

fn commit_park(expected: u64, remaining: impl Fn() -> u64) -> Result<(), (OtaStatus, u64)> {
    let result = poll_bounded(monotonic_ns, remaining(), u32::MAX, || {
        let state = READY.load(Ordering::Acquire);
        Ok((state == 0 || state == (expected | OPEN)).then_some(state))
    }, park_spin);
    if result == Ok(expected | OPEN) {
        // Mapping sends a synchronous shootdown. Only do it once every AP
        // is known to be servicing shootdowns in the reversible wait.
        if vmm::map_identity_rx(PHYS_KEXEC_TRAMPOLINE).is_err() {
            READY.store(0, Ordering::Release);
            return Err((OtaStatus::OutOfMemory, 0));
        }
        if remaining() != 0 && READY.compare_exchange(expected | OPEN, expected, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            return Ok(());
        }
    }
    Err((OtaStatus::InternalError, expected & !READY.swap(0, Ordering::AcqRel)))
}

fn wait_parked(words: &[AtomicU64; MAX_CPUS], mut missing: u64, pml4: u64, budget: u64, now: impl Fn() -> u64) -> Result<(), u64> {
    poll_bounded(now, budget, u32::MAX, || {
        let mut pending = missing;
        while pending != 0 {
            let core = pending.trailing_zeros() as usize;
            if words[core].load(Ordering::Acquire) == pml4 { missing &= !(1 << core); }
            pending &= pending - 1;
        }
        Ok((missing == 0).then_some(()))
    }, park_spin).map_err(|_| missing)
}

#[cfg(feature = "selftest")]
fn park_abort_selftest() {
    // Let one real AP enter the reversible wait, then expire the deadline
    // with a second bit missing. The real handoff must be able to reuse it.
    let first = (1..percpu::cpu_count()).find(|&core| {
        cpu(core).online.load(Ordering::Acquire) && cpu(core).role() == CoreRole::OsJit
    });
    READY.store(OPEN, Ordering::Release);
    let mut arrived = 0u64;
    if let Some(core) = first {
        arrived = 1 << core;
        apic::send_ipi(core, VEC_HALT);
        poll_bounded(monotonic_ns, PARK_TIMEOUT_NS, u32::MAX, || {
            Ok((READY.load(Ordering::Acquire) & arrived != 0).then_some(()))
        }, park_spin).expect("AP failed to rendezvous");
    }
    let missing = if arrived == 2 { 4 } else { 2 };
    assert_eq!(commit_park(arrived | missing, || 0), Err((OtaStatus::InternalError, missing)));
    assert!(!park_requested());
    // Even a full set of readiness bits cannot substitute for the new CR3.
    let words = [const { AtomicU64::new(0) }; MAX_CPUS];
    words[1].store(0x1000, Ordering::Release);
    words[2].store(0x2000, Ordering::Release);
    let tick = core::cell::Cell::new(0);
    let now = || tick.replace(tick.get() + 1);
    assert_eq!(wait_parked(&words, 6, 0x2000, 2, now), Err(2));
    words[1].store(0x2000, Ordering::Release);
    assert_eq!(wait_parked(&words, 6, 0x2000, 2, now), Ok(()));
    kprintln!("[PASS] kexec_park_abort_and_cr3_order_ok");
}

/// Page-table frames for the next epoch: one contiguous, zeroed block below 4 GiB, handed out
/// in order. Its first frame is the new PML4.
struct PtPool {
    base: u64,
    frames: usize,
    used: usize,
}

impl PageTableMem for PtPool {
    fn alloc_zeroed_pt_frame(&mut self) -> Option<PhysAddr> {
        (self.used < self.frames).then(|| {
            self.used += 1;
            PhysAddr(self.base + (self.used as u64 - 1) * PAGE_SIZE)
        })
    }
    fn free_pt_frame(&mut self, _pa: PhysAddr) {}
    unsafe fn table_mut(&mut self, pa: PhysAddr) -> &mut [u64; 512] {
        &mut *(phys_to_virt(pa.0) as *mut [u64; 512])
    }
    unsafe fn table_ref(&self, pa: PhysAddr) -> &[u64; 512] {
        &*(phys_to_virt(pa.0) as *const [u64; 512])
    }
}

/// Loads the image's segments into one contiguous block of fresh frames, mapped in the new
/// tables only.
struct KexecTarget<'a> {
    pt: &'a mut X64PageTable,
    pool: &'a mut PtPool,
    image_base: u64,
    image_pages: usize,
    used_pages: usize,
}

impl ElfLoadTarget for KexecTarget<'_> {
    fn alloc_zeroed_pages(&mut self, page_count: usize) -> Result<(PhysAddr, *mut u8), ElfError> {
        if self.used_pages + page_count > self.image_pages {
            return Err(ElfError::OutOfMemory);
        }
        let pa = self.image_base + self.used_pages as u64 * PAGE_SIZE;
        self.used_pages += page_count;
        let ptr = phys_to_virt(pa);
        unsafe { core::ptr::write_bytes(ptr, 0, page_count * PAGE_SIZE as usize) };
        Ok((PhysAddr(pa), ptr))
    }
    fn map_4k(&mut self, va: VirtAddr, pa: PhysAddr, flags: PageFlags) -> Result<(), ElfError> {
        unsafe { self.pt.map_page(self.pool, va, pa, flags) }.map_err(ElfError::MapFailed)
    }
}

/// Everything staged for the next epoch, so a failed attempt can give it all back.
#[derive(Default)]
struct Staged {
    pt_pool: Option<(PhysAddr, usize)>, // base, order
    stack: Option<PhysAddr>,
    image: Option<(PhysAddr, usize)>,    // base, frames (each an order-0 allocation)
    elf_copy: Option<(PhysAddr, usize)>, // likewise
}

impl Staged {
    fn release(&self) {
        if let Some((pa, order)) = self.pt_pool {
            let _ = mm::free_order(pa, order);
        }
        if let Some(pa) = self.stack {
            let _ = mm::free_order(pa, STACK_ORDER);
        }
        for (pa, frames) in [self.image, self.elf_copy].into_iter().flatten() {
            for i in 0..frames as u64 {
                let _ = mm::free_order(PhysAddr(pa.0 + i * PAGE_SIZE), 0);
            }
        }
    }
}

pub fn status_of(e: ElfError) -> OtaStatus {
    match e {
        ElfError::OutOfMemory | ElfError::MapFailed(HalError::OutOfMemory) => OtaStatus::OutOfMemory,
        ElfError::MapFailed(_) => OtaStatus::InternalError,
        _ => OtaStatus::BadElf,
    }
}

fn map_range(pt: &mut X64PageTable, pool: &mut PtPool, va: u64, pa: u64, len: u64, step: u64, flags: PageFlags) -> Result<(), OtaStatus> {
    let mut off = 0;
    while off < len {
        unsafe { pt.map_page(pool, VirtAddr(va + off), PhysAddr(pa + off), flags) }.map_err(|e| match e {
            HalError::OutOfMemory => OtaStatus::OutOfMemory,
            _ => OtaStatus::InternalError,
        })?;
        off += step;
    }
    Ok(())
}

/// One contiguous run of frames for the next epoch; a refusal says what did not fit.
fn alloc_staged(what: &str, pages: usize) -> Result<PhysAddr, OtaStatus> {
    with_buddy(|b, a| b.alloc_contiguous(a, pages)).ok_or_else(|| {
        kprintln!(
            "[kexec] out of memory: the {what} needs {pages} contiguous pages, {} are free, a block holds at most {}",
            mm::free_frames(), 1usize << (mm::MAX_ORDER - 1)
        );
        OtaStatus::OutOfMemory
    })
}

struct NextEpoch {
    pml4: u64,
    entry_va: u64,
    image: PhysSpan,
    elf_copy: PhysSpan,
    reserved: [PhysSpan; MAX_BOOT_RESERVED],
}

/// Steps 1 and 2: validate the image, then build the next epoch's page tables, stack and
/// kernel in fresh memory.
fn stage(elf: &[u8], bi: &BootInfo, staged: &mut Staged) -> Result<NextEpoch, OtaStatus> {
    let parsed = ParsedElf64::parse(elf, EM_X86_64).map_err(status_of)?;
    // The loader's RAM disk outlives every epoch: the next one is told where it is too.
    let ram_disk = crate::store::ram_disk_span(bi);
    if parsed.segments().iter().any(|s| s.vaddr < VA_KERNEL_BASE) || 2 + parsed.segment_count + usize::from(ram_disk.is_some()) > MAX_BOOT_RESERVED {
        return Err(OtaStatus::BadElf);
    }
    let hhdm_len = mm::hhdm_limit().next_multiple_of(1 << 30);
    let fb_len = if bi.fb.present != 0 { bi.fb.size.next_multiple_of(PAGE_SIZE) } else { 0 };

    // Page-table frames: the PML4; identity 0..4 GiB (PDPT + 4 PD); the direct map (PDPT + one
    // PD per GiB); the kernel and its stack (PDPT, 2 PD, their PTs); the framebuffer (PDPT, PD,
    // its PTs); and a few spare.
    let pt_frames = 1 + 5 + 1 + (hhdm_len >> 30) as usize + 3 + parsed.total_pages_4k / 512 + 4 + 2 + (fb_len / HUGE) as usize + 2 + 4;
    let pool_order = (pt_frames.next_power_of_two().trailing_zeros() as usize).max(MIN_PT_POOL_ORDER);
    let pool_base = with_buddy(|b, a| b.alloc_order_below(a, pool_order, FOUR_GIB)).ok_or(OtaStatus::OutOfMemory)?;
    staged.pt_pool = Some((pool_base, pool_order));
    unsafe { core::ptr::write_bytes(phys_to_virt(pool_base.0), 0, (PAGE_SIZE as usize) << pool_order) };
    let mut pool = PtPool { base: pool_base.0, frames: 1 << pool_order, used: 0 };
    let pml4 = pool.alloc_zeroed_pt_frame().ok_or(OtaStatus::OutOfMemory)?;
    let mut pt = X64PageTable::from_pml4(pml4);

    // The identity map is read+execute only: the trampolines run from it, nothing writes
    // through it.
    let rw = PageFlags::READ.union(PageFlags::WRITE);
    map_range(&mut pt, &mut pool, 0, 0, FOUR_GIB, HUGE, PageFlags::READ.union(PageFlags::EXEC).union(PageFlags::HUGE_2M))?;
    map_range(&mut pt, &mut pool, VA_HHDM_BASE, 0, hhdm_len, HUGE, rw.union(PageFlags::HUGE_2M))?;
    // SAFETY: only the staged root is modified. All new allocations come
    // from Usable regions, including the pages that will back the next kernel.
    unsafe { pt.remove_direct_map_holes(&mut pool, bi, mm::memory_map(bi), hhdm_len) }.map_err(|_| OtaStatus::InternalError)?;

    let stack = mm::alloc_zeroed_order(STACK_ORDER).ok_or(OtaStatus::OutOfMemory)?;
    staged.stack = Some(stack);
    map_range(&mut pt, &mut pool, VA_BSP_STACK_TOP - BSP_STACK_SIZE, stack.0, BSP_STACK_SIZE, PAGE_SIZE, rw)?;
    if fb_len != 0 {
        map_range(&mut pt, &mut pool, VA_WC_BASE, bi.fb.phys_base, fb_len, PAGE_SIZE, rw.union(PageFlags::CACHE_WC))?;
    }

    let image_pages = parsed.total_pages_4k;
    let image_base = alloc_staged("image", image_pages)?;
    staged.image = Some((image_base, image_pages));
    let mut target = KexecTarget { pt: &mut pt, pool: &mut pool, image_base: image_base.0, image_pages, used_pages: 0 };
    let loaded = load_elf64(elf, EM_X86_64, &mut target).map_err(status_of)?;

    let copy_pages = elf.len().div_ceil(PAGE_SIZE as usize);
    let copy_base = alloc_staged("ELF copy", copy_pages)?;
    staged.elf_copy = Some((copy_base, copy_pages));
    unsafe { core::ptr::copy_nonoverlapping(elf.as_ptr(), phys_to_virt(copy_base.0), elf.len()) };

    let mut reserved = [PhysSpan::EMPTY; MAX_BOOT_RESERVED];
    reserved[0] = PhysSpan::new(pool_base.0, PAGE_SIZE << pool_order);
    reserved[1] = PhysSpan::new(stack.0, BSP_STACK_SIZE);
    reserved[2..2 + loaded.segment_span_count].copy_from_slice(&loaded.segment_spans[..loaded.segment_span_count]);
    if let Some(span) = ram_disk {
        *reserved.get_mut(2 + loaded.segment_span_count).ok_or(OtaStatus::BadElf)? = span;
    }
    Ok(NextEpoch {
        pml4: pml4.0,
        entry_va: loaded.entry_va,
        image: PhysSpan::new(loaded.phys_base, loaded.phys_end - loaded.phys_base),
        elf_copy: PhysSpan::new(copy_base.0, elf.len() as u64),
        reserved,
    })
}

fn send_ack(status: OtaStatus, seq: u32, detail: u32) {
    serial::write_frame(&OtaAck::new(status, seq, crate::boot_info().boot_epoch as u32, detail).to_bytes());
}

/// Replaces the running kernel with `elf`. Returns only when that failed, with the reason; on
/// success the next epoch starts at its `_start` with the same `BootInfo`, one epoch later.
/// `ack(status, seq, detail)` answers the sender on the line the frame came in on; it is called
/// for a successful handoff or a fatal park failure. Returning errors go to the caller.
pub fn execute_kexec(elf: &[u8], header: &OtaHeader, ack: &mut dyn FnMut(OtaStatus, u32, u32)) -> OtaStatus {
    let mut finish = |status| {
        if header.flags & OTA_FLAG_EXPECT_ACK != 0 {
            ack(status, header.seq, if status == OtaStatus::Ok { elf.len() as u32 } else { 0 });
        }
    };
    jump(elf, None, &mut finish)
}

/// The self-update's jump: like `execute_kexec`, and the next epoch is told which store slot it
/// boots (`BootInfo::boot_slot`) and whether that is its trial (`BOOT_FLAG_TRIAL_BOOT`). Called on
/// the boot core with the attempt journaled and the watchdog armed; returns only on failure.
pub fn execute_slot_kexec(elf: &[u8], slot: u32, is_trial: bool) -> OtaStatus {
    jump(elf, Some((slot, is_trial)), &mut |_| {})
}

fn jump(elf: &[u8], to_slot: Option<(u32, bool)>, finish: &mut dyn FnMut(OtaStatus)) -> OtaStatus {
    let bi = crate::boot_info();
    // The trampoline runs from a fixed low page; on a machine whose firmware kept that page,
    // there is nowhere to switch kernels from.
    if !crate::arch::x86_64::smp::low_pages_ok() {
        kprintln!("[kexec] refused: the low pages its trampoline needs are not the kernel's on this machine");
        return OtaStatus::UnsupportedKind;
    }
    // A replacement kernel cannot inherit active or quarantined DMA tables.
    // Hold admission closed until handoff, or until a failed attempt unwinds.
    let Some(_no_assignments) = crate::dev::pci::passthrough::begin_kexec() else {
        kprintln!("[kexec] refused: PCI assignment still owns DMA memory");
        return OtaStatus::Refused;
    };
    // The boot core does the switch: it is the one core an INIT cannot restart.
    sched::preempt_disable();
    if percpu::core_id() != 0 {
        sched::preempt_enable();
        return OtaStatus::InternalError;
    }
    let mut staged = Staged::default();
    let next = match stage(elf, bi, &mut staged) {
        Ok(next) => next,
        Err(status) => {
            staged.release();
            sched::preempt_enable();
            return status;
        }
    };

    // Step 3: place the trampolines in the reserved low page.
    // SAFETY: the boot CPU owns the page and has not opened the rendezvous yet.
    unsafe {
        let low = phys_to_virt(PHYS_KEXEC_TRAMPOLINE);
        core::ptr::copy_nonoverlapping(KEXEC_TRAMPOLINE.as_ptr(), low, KEXEC_TRAMPOLINE.len());
        let park = phys_to_virt(PHYS_AP_PARK_STUB);
        core::ptr::copy_nonoverlapping(AP_PARK_STUB.as_ptr(), park, AP_PARK_STUB.len());
    }
    // Step 4: keep all APs on the old tables until every online AP is ready.
    #[cfg(feature = "selftest")]
    park_abort_selftest();
    crate::arch::x86_64::watchdog::system_feed();
    kprintln!("[kexec] epoch {} -> {}: {} KiB image, entry {:#x}, new tables at {:#x}", bi.boot_epoch, bi.boot_epoch + 1, elf.len() >> 10, next.entry_va, next.pml4);
    let mut expected = 0u64;
    let words = park_words();
    for core in 1..percpu::cpu_count() {
        if cpu(core).online.load(Ordering::Acquire) {
            expected |= 1 << core;
            words[core as usize].store(0, Ordering::Relaxed);
        }
    }
    NEW_PML4.store(next.pml4, Ordering::Release);
    let start = monotonic_ns();
    READY.store(OPEN, Ordering::Release);
    for core in 1..percpu::cpu_count() {
        if expected & (1 << core) == 0 { continue; }
        let c = cpu(core);
        if c.role() == CoreRole::OsJit {
            apic::send_ipi(core, VEC_HALT);
        } else {
            // A running resident RT entry polls its TCB stop byte, never an IPI.
            c.rt_stop_requested.store(true, Ordering::Release);
        }
    }
    let remaining = || PARK_TIMEOUT_NS.saturating_sub(monotonic_ns().wrapping_sub(start));
    if let Err((status, missing)) = commit_park(expected, remaining) {
        NEW_PML4.store(0, Ordering::Release);
        let reason = if status == OtaStatus::OutOfMemory { "trampoline mapping failed" } else { "AP rendezvous timeout" };
        let _ = writeln!(RawWriter, "[kexec] aborted: {reason}, missing mask {missing:#x}");
        staged.release();
        sched::preempt_enable();
        return status;
    }
    if let Err(missing) = wait_parked(words, expected, next.pml4, remaining(), monotonic_ns) {
        // Some APs may already be halted on the new tables. Neither freeing
        // those frames nor resuming this kernel with missing CPUs is safe.
        let _ = writeln!(RawWriter, "[kexec] aborted: AP park timeout, missing CR3 mask {missing:#x}, resetting");
        finish(OtaStatus::InternalError);
        hardware_reboot();
    }
    finish(OtaStatus::Ok);
    cli();
    apic::timer_mask();
    // The devices forget the buffers this epoch gave them before those frames change hands.
    crate::dev::quiesce();
    crate::arch::x86_64::vmm::quiesce_this_core();

    // Step 5: hand the next epoch its BootInfo, in place.
    let bim = phys_to_virt(bi.boot_info_phys) as *mut BootInfo;
    unsafe {
        (*bim).boot_epoch += 1;
        // This boot's trial is not the next one's.
        (*bim).boot_flags = ((*bim).boot_flags | BOOT_FLAG_KEXEC) & !BOOT_FLAG_TRIAL_BOOT;
        if let Some((slot, is_trial)) = to_slot {
            (*bim).boot_slot = slot;
            (*bim).boot_flags = ((*bim).boot_flags | BOOT_FLAG_AB_CONFIG) & !BOOT_FLAG_ROLLED_BACK;
            if is_trial { (*bim).boot_flags |= BOOT_FLAG_TRIAL_BOOT; }
        }
        (*bim).pml4_phys = next.pml4;
        (*bim).kernel_phys_base = next.image.base;
        (*bim).kernel_phys_end = next.image.end();
        (*bim).kernel_elf_phys = next.elf_copy.base;
        (*bim).kernel_elf_len = next.elf_copy.len;
        (*bim).boot_reserved = next.reserved;
        // The next epoch's clock starts at 0 again: its wall clock starts where this one is.
        (*bim).boot_wall_secs = crate::pal::wall_clock_secs();
        if bi.pstore_phys != 0 {
            let log = core::slice::from_raw_parts_mut(phys_to_virt(bi.pstore_phys), bi.pstore_len as usize);
            if let Some(mut pstore) = Pstore::open(log) {
                pstore.set_baton((*bim).boot_epoch, mm::baseline_free_frames());
            }
        }
        // The next kernel may be an older one that knows only FXSAVE.
        fpu_quiesce();
        // Switching global pages off flushes the kernel's own (global) translations, which a
        // CR3 load alone would keep: the next kernel lives at the same addresses.
        write_cr4(read_cr4() & !CR4_PGE);
        let trampoline: extern "sysv64" fn(u64, u64, u64, u64) -> ! = core::mem::transmute(PHYS_KEXEC_TRAMPOLINE as usize);
        trampoline(next.pml4, next.entry_va, VA_BSP_STACK_TOP, bim as u64)
    }
}

fn handle_frame(header: &OtaHeader, payload: &[u8]) {
    let status = match header.push_kind() {
        // No verification key is provisioned in this slice, so a frame that claims a signature
        // cannot be checked and is refused, whatever it asks for; unsigned frames are accepted.
        _ if header.flags & OTA_FLAG_SIGNED != 0 => OtaStatus::BadSignature,
        Some(PushKind::Ping) => {
            crate::arch::x86_64::watchdog::system_feed();
            OtaStatus::Ok
        }
        Some(PushKind::KernelKexec) if header.flags & OTA_FLAG_DRY_RUN != 0 => match ParsedElf64::parse(payload, EM_X86_64) {
            Ok(_) => OtaStatus::Ok,
            Err(e) => status_of(e),
        },
        Some(PushKind::KernelKexec) => execute_kexec(payload, header, &mut send_ack),
        Some(PushKind::Reboot) => {
            if header.flags & OTA_FLAG_EXPECT_ACK != 0 {
                send_ack(OtaStatus::Ok, header.seq, 0);
            }
            hardware_reboot()
        }
        // The serial line carries kernel pushes only; slot commits, the crash log and source
        // patches go through the network responder.
        _ => OtaStatus::UnsupportedKind,
    };
    if header.flags & OTA_FLAG_EXPECT_ACK != 0 {
        send_ack(status, header.seq, 0);
    }
}

/// Serves OTA frames from the serial line. With `idle_timeout_ns`, returns once the line has
/// been silent that long with no frame in progress; without, never returns.
///
/// The line is polled. While it is quiet the thread sleeps between two looks, so the boot core
/// idles. A frame in flight cannot be left alone for a scheduler tick (a 16550 holds 16 bytes):
/// from its first byte to its last the thread only offers the core to others between polls.
pub fn serve_ota(idle_timeout_ns: Option<u64>) {
    /// Nobody changes or wakes it: waiting on it is a sleep.
    static NAP: AtomicU32 = AtomicU32::new(0);
    let nap_ns = if serial::uart().present() { LINE_NAP_NS } else { NO_LINE_NAP_NS };
    let mut parser = OtaStreamParser::new(MAX_OTA_PAYLOAD);
    let mut payload: Vec<u8> = Vec::new();
    let mut receiving = false; // the header is in, the payload is arriving
    let mut in_frame = false; // any byte since the last frame boundary
    let mut last_byte_ns = monotonic_ns();
    loop {
        if !serial::has_rx_byte() {
            let silent = monotonic_ns() - last_byte_ns;
            if in_frame && silent > FRAME_STALL_NS {
                parser.reset();
                payload = Vec::new();
                (receiving, in_frame) = (false, false);
                last_byte_ns = monotonic_ns();
            } else if !in_frame && idle_timeout_ns.is_some_and(|limit| silent > limit) {
                return;
            }
            if !in_frame {
                // A self-update's trial jump, asked for through the PAL: this is the boot core.
                crate::self_update::serve_kexec_request();
                futex_wait(&NAP, 0, Some(nap_ns));
                continue;
            }
            sched::yield_now();
            core::hint::spin_loop();
            continue;
        }
        let byte = serial::read_byte();
        last_byte_ns = monotonic_ns();
        in_frame = true;
        let step = if receiving { parser.push_payload_chunk(&[byte], &mut payload) } else { parser.push_header_byte(byte) };
        match step {
            ParseStep::NeedMore => {}
            ParseStep::HeaderReady(header) => {
                let len = header.payload_len as usize;
                payload = Vec::new();
                if payload.try_reserve_exact(len).is_err() {
                    parser.reset();
                    in_frame = false;
                    send_ack(OtaStatus::OutOfMemory, header.seq, 0);
                    continue;
                }
                payload.resize(len, 0);
                receiving = true;
            }
            ParseStep::FrameComplete(header) => {
                (receiving, in_frame) = (false, false);
                handle_frame(&header, &payload);
                payload = Vec::new();
                last_byte_ns = monotonic_ns();
            }
            ParseStep::Error(status) => {
                (receiving, in_frame) = (false, false);
                payload = Vec::new();
                send_ack(status, 0, 0);
            }
        }
    }
}
