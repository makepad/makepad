//! The self-tests of a `selftest` build, which then reports the verdict through the
//! hypervisor's exit port. A production build does not carry them.
//!
//! Each test prints `[PASS] <name>` or `[FAIL] <name>: <reason>`; the first failure ends the
//! run. The device tests run on what the machine has: without a disk or a network device they
//! are skipped, and the verdict line says so.

use crate::arch::x86_64::gdt::{KERNEL_CS, TSS_SEL};
use crate::arch::x86_64::idt::{self, BP_HIT_COUNT, VEC_PAGE_FAULT};
use crate::arch::x86_64::percpu::{self, cpu, cpu_local, CPU_LOCALS};
use crate::arch::x86_64::time::monotonic_ns;
use crate::arch::x86_64::{uaccess, KLock};
use crate::arch::x86_64::{rdmsr, read_cr0, read_cs, read_tr, sfence, watchdog, CR0_WP, EFER_NXE, MSR_EFER, MSR_PAT};
use crate::arch::CurrentArch;
use crate::dev::gop::{self, Framebuffer};
use crate::dev::pci;
use crate::dev::{nvme, r8125, xhci};
use crate::dev::virtio_blk::{self, VirtioBlk};
use crate::dev::virtio_net;
use crate::dev::virtio_input;
use crate::mm::vmm::VmaKind;
use crate::mm::{self, heap, phys_to_virt, vmm};
use crate::sched::futex::{futex_wait, futex_wait_user, futex_wake, futex_wake_addr, FutexWaitResult};
use crate::sched::{self, rt, JoinHandle};
use crate::{net_safe, store};
use alloc::vec::Vec;
use core::alloc::Layout;
use core::arch::asm;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use makepad_os_core::abi::{
    BootInfo, Pstore, VirtioInputEvent, BOOT_FLAG_DISABLE_SMT, BOOT_FLAG_KEXEC, BOOT_FLAG_KVM, BOOT_FLAG_TRIAL_BOOT, SLOT_B, SLOT_FLAG_CONFIRMED, VA_HEAP_BASE, VA_JIT_RX_BASE, VA_RT_CODE_RX_BASE, VA_WC_BASE, VIRTIO_ID_INPUT,
    WX_ALIAS_DELTA,
};
use makepad_os_core::hal::{Arch, CodeProt, CoreRole, HalError, PageFlags, PhysAddr, RollbackSlot, RtFaultReason, VirtAddr};
use makepad_os_core::ota::OtaStatus;
use makepad_os_core::rt::{rt_handle_core, CpuRuntimeState, CpuTopoEntry, RtError, RtThreadConfig, SmtPolicy, RT_FLAG_NO_IPI, RT_FLAG_WATCHDOG, RT_NO_CORE};
use makepad_os_core::store::{read_boot_slot, ExtentEntry, EXTENT_KIND_JIT_CACHE, STORE_BLOCK_SIZE, STORE_EXTENT_2M_BLOCKS};
use makepad_os_core::paging::{IA32_PAT_MAKEPADOS, PTE_NX, PTE_PCD, PTE_PWT, PTE_WRITABLE};
use makepad_os_core::slab::{PoolKind, MAX_CPUS, SLAB_CLASSES};
use makepad_os_core::sync::RtModeGuard;

/// Why a test failed: a short formatted line, without allocating.
pub struct Reason {
    buf: [u8; 200],
    len: usize,
}

impl Reason {
    fn new(args: fmt::Arguments) -> Self {
        let mut r = Self { buf: [0; 200], len: 0 };
        let _ = r.write_fmt(args);
        r
    }
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("?")
    }
}

impl Write for Reason {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes().iter().filter(|b| b.is_ascii()).take(self.buf.len() - self.len) {
            self.buf[self.len] = b;
            self.len += 1;
        }
        Ok(())
    }
}

impl From<HalError> for Reason {
    fn from(e: HalError) -> Self {
        Reason::new(format_args!("unexpected {:?}", e))
    }
}

type TestResult = Result<(), Reason>;

macro_rules! check {
    ($cond:expr, $($arg:tt)+) => {
        if !($cond) {
            return Err(Reason::new(format_args!($($arg)+)));
        }
    };
}

mod xsave;

/// Under `makepad-kvm` the machine is known exactly (4 cores, a framebuffer); any other boot
/// (UEFI: QEMU+OVMF headless, or real hardware) checks whatever machine it finds.
fn exact_machine() -> bool {
    crate::boot_info().boot_flags & BOOT_FLAG_KVM != 0
}

struct Fault {
    vector: u64,
    cr2: u64,
    error: u64,
}

/// Touches `va` (a 4-byte write of `write`, or a 1-byte read) with the page-fault handler told
/// to resume after the access instead of treating a fault as fatal. `Some` when it faulted.
fn probe(va: u64, write: Option<u32>) -> Option<Fault> {
    let saved = CurrentArch::disable_irqs();
    let cpu = cpu_local();
    let slot = &cpu.fault_probe_rip as *const AtomicU64 as u64;
    let faulted: u64;
    unsafe {
        match write {
            Some(value) => asm!(
                "lea {tmp}, [rip + 2f]",
                "mov [{slot}], {tmp}",
                "xor eax, eax",
                "mov dword ptr [{va}], {val:e}",
                "2:",
                "mov qword ptr [{slot}], 0",
                slot = in(reg) slot,
                va = in(reg) va,
                val = in(reg) value,
                tmp = out(reg) _,
                out("rax") faulted,
                options(nostack),
            ),
            None => asm!(
                "lea {tmp}, [rip + 2f]",
                "mov [{slot}], {tmp}",
                "xor eax, eax",
                "movzx {tmp:e}, byte ptr [{va}]",
                "2:",
                "mov qword ptr [{slot}], 0",
                slot = in(reg) slot,
                va = in(reg) va,
                tmp = out(reg) _,
                out("rax") faulted,
                options(nostack),
            ),
        }
    }
    let fault = (faulted != 0).then(|| Fault {
        vector: cpu.fault_probe_vec.load(Ordering::Acquire),
        cr2: cpu.fault_probe_cr2.load(Ordering::Acquire),
        error: cpu.fault_probe_err.load(Ordering::Acquire),
    });
    CurrentArch::restore_irqs(saved);
    fault
}

// ---------------------------------------------------------------------------------------------
// 1. boot_gdt_idt_ok
// ---------------------------------------------------------------------------------------------

fn boot_gdt_idt_ok(bi: &BootInfo) -> TestResult {
    if let Err(why) = bi.validate() {
        return Err(Reason::new(format_args!("BootInfo invalid: {}", why)));
    }
    check!(read_cr0() & CR0_WP != 0, "CR0.WP is clear");
    check!(rdmsr(MSR_EFER) & EFER_NXE != 0, "EFER.NXE is clear");
    check!(rdmsr(MSR_PAT) == IA32_PAT_MAKEPADOS, "IA32_PAT is {:#x}", rdmsr(MSR_PAT));
    check!(read_cs() == KERNEL_CS, "CS is {:#x}", read_cs());
    check!(read_tr() == TSS_SEL, "TR is {:#x}", read_tr());
    let before = BP_HIT_COUNT.load(Ordering::Acquire);
    idt::breakpoint();
    let hits = BP_HIT_COUNT.load(Ordering::Acquire) - before;
    check!(hits == 1, "int3 was counted {} times", hits);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 2. mm_buddy_and_slab_ok
// ---------------------------------------------------------------------------------------------

fn slab_layout(size: usize) -> Layout {
    unsafe { Layout::from_size_align_unchecked(size, 8) }
}

fn mm_buddy_and_slab_ok(_bi: &BootInfo) -> TestResult {
    // Buddy: one block of every order 0..=9, freed out of order, every frame back.
    let free0 = mm::free_frames();
    let mut blocks = [PhysAddr(0); 10];
    for (order, block) in blocks.iter_mut().enumerate() {
        *block = mm::alloc_order(order).ok_or_else(|| Reason::new(format_args!("no block of order {}", order)))?;
        check!(block.0 % (mm::PAGE_SIZE << order) == 0, "order {} block at {:#x} is misaligned", order, block.0);
    }
    check!(blocks[9].0 % (2 << 20) == 0, "order 9 block is not 2 MiB aligned");
    for a in 0..10 {
        for b in a + 1..10 {
            let (a0, a1) = (blocks[a].0, blocks[a].0 + (mm::PAGE_SIZE << a));
            let (b0, b1) = (blocks[b].0, blocks[b].0 + (mm::PAGE_SIZE << b));
            check!(a1 <= b0 || b1 <= a0, "blocks of order {} and {} overlap", a, b);
        }
    }
    check!(mm::free_frames() == free0 - 1023, "1023 frames allocated, {} missing", free0 - mm::free_frames());
    for order in [3, 9, 0, 5, 1, 8, 2, 7, 4, 6] {
        mm::free_order(blocks[order], order)?;
    }
    check!(mm::free_frames() == free0, "buddy lost {} frames", free0 as i64 - mm::free_frames() as i64);
    check!(mm::free_order(blocks[0], 0).is_err(), "a double free was accepted");

    // Slab: every class in both pools, on memory that never mixes.
    let (rt_lo, rt_hi) = heap::rt_reserve_range();
    for size in SLAB_CLASSES {
        let layout = slab_layout(size);
        let os = heap::alloc_in(PoolKind::OsJit, layout);
        let hard = heap::alloc_in(PoolKind::HardRt, layout);
        check!(!os.is_null() && !hard.is_null(), "class {}: OsJit {:p}, HardRt {:p}", size, os, hard);
        check!((rt_lo..rt_hi).contains(&(hard as u64)), "class {}: HardRt slot {:p} is outside the RT reserve", size, hard);
        check!(!(rt_lo..rt_hi).contains(&(os as u64)), "class {}: OsJit slot {:p} is inside the RT reserve", size, os);
        unsafe {
            os.write_bytes(0x5A, size);
            hard.write_bytes(0xA5, size);
            check!(*os.add(size - 1) == 0x5A && *hard.add(size - 1) == 0xA5, "class {}: slots overlap", size);
            heap::dealloc(os, layout);
            heap::dealloc(hard, layout);
        }
    }

    // Exhaust the OsJit budget; the Hard-RT pool must not notice.
    heap::flush_local_cache();
    let (committed0, cap, _) = heap::pool_stats(PoolKind::OsJit);
    let big = slab_layout(2048);
    let mut head: *mut u8 = core::ptr::null_mut();
    let mut taken = 0usize;
    loop {
        let p = heap::alloc_in(PoolKind::OsJit, big);
        if p.is_null() {
            break;
        }
        unsafe { (p as *mut *mut u8).write(head) };
        head = p;
        taken += 1;
    }
    let (committed_full, _, _) = heap::pool_stats(PoolKind::OsJit);
    let rt_ok = SLAB_CLASSES.iter().all(|&size| {
        let p = heap::alloc_in(PoolKind::HardRt, slab_layout(size));
        if !p.is_null() {
            unsafe { heap::dealloc(p, slab_layout(size)) };
        }
        !p.is_null()
    });
    while !head.is_null() {
        unsafe {
            let next = (head as *mut *mut u8).read();
            heap::dealloc(head, big);
            head = next;
        }
    }
    heap::flush_local_cache();
    let (committed1, _, rt_unformatted) = heap::pool_stats(PoolKind::HardRt);
    let (os_committed1, _, _) = heap::pool_stats(PoolKind::OsJit);
    check!(taken > 0 && committed_full + mm::PAGE_SIZE as usize > cap, "OsJit stopped at {} of {} bytes after {} blocks", committed_full, cap, taken);
    check!(rt_ok, "HardRt allocation failed while OsJit was exhausted");
    check!(committed1 == heap::RT_RESERVE_PAGES * mm::PAGE_SIZE as usize, "HardRt pool holds {} bytes", committed1);
    check!(rt_unformatted <= heap::RT_RESERVE_PAGES, "HardRt pool has {} spare pages", rt_unformatted);
    check!(os_committed1 <= committed0 + 8 * mm::PAGE_SIZE as usize, "OsJit kept {} bytes after the frees", os_committed1);
    let kept = free0 as i64 - mm::free_frames() as i64;
    check!((0..=16).contains(&kept), "{} frames not returned to the buddy allocator", kept);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 3. wx_dual_view_jit_emit_and_exec_ok   4. wx_write_to_rx_page_faults_cleanly
// ---------------------------------------------------------------------------------------------

/// `mov eax, edi; add eax, esi; ret`
const CODE_ADD: [u8; 5] = [0x89, 0xF8, 0x01, 0xF0, 0xC3];
/// `mov eax, edi; sub eax, esi; ret`
const CODE_SUB: [u8; 5] = [0x89, 0xF8, 0x29, 0xF0, 0xC3];

fn emit(rw_va: u64, rx_va: u64, code: &[u8]) {
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), rw_va as *mut u8, code.len());
        CurrentArch::icache_sync_range(VirtAddr(rx_va), code.len());
    }
}

fn call(rx_va: u64, a: u32, b: u32) -> u32 {
    let f: extern "sysv64" fn(u32, u32) -> u32 = unsafe { core::mem::transmute(rx_va) };
    f(a, b)
}

fn wx_dual_view_jit_emit_and_exec_ok(_bi: &BootInfo) -> TestResult {
    let free0 = mm::free_frames();
    for huge in [false, true] {
        let (rx, rw) = vmm::map_wx(huge)?;
        check!((VA_JIT_RX_BASE..VA_RT_CODE_RX_BASE).contains(&rx) && rw == rx + WX_ALIAS_DELTA, "views at {:#x} / {:#x}", rx, rw);
        let (Some((rx_pa, rx_bits, rx_huge)), Some((rw_pa, rw_bits, _))) = (vmm::translate(rx), vmm::translate(rw)) else {
            return Err(Reason::new(format_args!("a view of {:#x} is not mapped", rx)));
        };
        check!(rx_pa == rw_pa && rx_huge == huge, "views map {:#x} and {:#x}, huge={}", rx_pa.0, rw_pa.0, rx_huge);
        check!(rx_bits & (PTE_WRITABLE | PTE_NX) == 0, "RX view has bits {:#x}", rx_bits);
        check!(rw_bits & PTE_WRITABLE != 0 && rw_bits & PTE_NX != 0, "RW view has bits {:#x}", rw_bits);

        emit(rw, rx, &CODE_ADD);
        check!(call(rx, 19, 23) == 42, "emitted add returned {}", call(rx, 19, 23));
        emit(rw, rx, &CODE_SUB);
        check!(call(rx, 50, 8) == 42, "patched sub returned {}", call(rx, 50, 8));

        // None: the code is out of reach, the write view is not.
        vmm::protect_wx(rx, CodeProt::None)?;
        let gone = probe(rx, None);
        check!(gone.as_ref().is_some_and(|f| f.cr2 == rx && f.error & 1 == 0), "CodeProt::None left {:#x} readable", rx);
        emit(rw, rx, &CODE_ADD);
        // ReadOnly: readable, not executable.
        vmm::protect_wx(rx, CodeProt::ReadOnly)?;
        check!(probe(rx, None).is_none() && unsafe { *(rx as *const u8) } == CODE_ADD[0], "ReadOnly view is not readable");
        check!(vmm::translate(rx).is_some_and(|(_, bits, _)| bits & PTE_NX != 0 && bits & PTE_WRITABLE == 0), "ReadOnly view has wrong bits");
        // ReadExec again: runs what was written while it was away.
        vmm::protect_wx(rx, CodeProt::ReadExec)?;
        check!(call(rx, 19, 23) == 42, "add returned {} after the protection round trip", call(rx, 19, 23));

        vmm::unmap_wx(rx)?;
        check!(vmm::translate(rx).is_none() && vmm::translate(rw).is_none(), "views of {:#x} survived unmap", rx);
        check!(probe(rx, None).is_some(), "{:#x} still readable after unmap", rx);
    }
    // Only page-table frames of the fresh address range may stay behind.
    let kept = free0 as i64 - mm::free_frames() as i64;
    check!((0..=8).contains(&kept), "{} frames kept after unmapping both pages", kept);
    Ok(())
}

fn wx_write_to_rx_page_faults_cleanly(_bi: &BootInfo) -> TestResult {
    let (rx, rw) = vmm::map_wx(false)?;
    emit(rw, rx, &CODE_SUB);
    let fault = probe(rx, Some(0xDEAD_BEEF));
    let Some(fault) = fault else {
        return Err(Reason::new(format_args!("a write to the RX view at {:#x} went through", rx)));
    };
    check!(fault.vector == VEC_PAGE_FAULT, "vector {}", fault.vector);
    check!(fault.cr2 == rx, "cr2 {:#x}, expected {:#x}", fault.cr2, rx);
    check!(fault.error & 0b11 == 0b11, "error code {:#x} is not PRESENT|WRITE", fault.error);
    check!(call(rx, 50, 8) == 42, "code damaged: sub returned {}", call(rx, 50, 8));
    vmm::unmap_wx(rx)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 5. smp_4_cores_online_ok
// ---------------------------------------------------------------------------------------------

static GS_SEEN: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

fn report_gs(_: usize) {
    let saved = CurrentArch::disable_irqs();
    GS_SEEN[percpu::core_id() as usize].store(percpu::gs_base(), Ordering::Release);
    CurrentArch::restore_irqs(saved);
}

fn check_topology() -> TestResult {
    let n = percpu::cpu_count();
    // A CPU left down because SMT is off is found and deliberately not a core.
    let disabled = crate::arch::x86_64::smp::parked_count();
    check!(!exact_machine() || n + disabled == 4, "{} cores and {} left down, expected 4 CPUs", n, disabled);
    for core in 0..n {
        let c = cpu(core);
        check!(c.online.load(Ordering::Acquire), "core {} is not online", core);
        // Every core boots as an OsJit core; Hard-RT threads take them at run time.
        check!(c.role() == CoreRole::OsJit && c.runtime_state() == CpuRuntimeState::OsJit, "core {} is {:?} / {:?}", core, c.role(), c.runtime_state());
        for other in 0..core {
            check!(cpu(other).apic_id.load(Ordering::Relaxed) != c.apic_id.load(Ordering::Relaxed), "cores {} and {} share an APIC id", other, core);
        }
    }
    Ok(())
}

fn smp_4_cores_online_ok(_bi: &BootInfo) -> TestResult {
    check_topology()?;
    // Every core reports its own GS base: each must be that core's CpuLocal and no other's.
    let n = percpu::cpu_count();
    for core in 0..n {
        sched::spawn(report_gs, 0, Some(core)).ok_or_else(|| Reason::new(format_args!("no thread on core {}", core)))?.join();
        let seen = GS_SEEN[core as usize].load(Ordering::Acquire);
        let own = &CPU_LOCALS[core as usize] as *const _ as u64;
        check!(seen == own && cpu(core).self_ptr.load(Ordering::Relaxed) == own, "core {} has GS base {:#x}, its CpuLocal is at {:#x}", core, seen, own);
    }
    // The boot identity map is gone: address 0 is not mapped.
    let null = probe(0, None);
    check!(null.as_ref().is_some_and(|f| f.vector == VEC_PAGE_FAULT && f.cr2 == 0 && f.error & 1 == 0), "address 0 is still mapped");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 6. futex_wake_cross_core_ok
// ---------------------------------------------------------------------------------------------

const FUTEX_THREADS: usize = 6;
const ROUNDS_PER_THREAD: u32 = 100; // 200 hand-offs per pair

struct Pair {
    turn: AtomicU32,
    handoffs: AtomicU32,
}

static PAIRS: [Pair; FUTEX_THREADS / 2] = [const { Pair { turn: AtomicU32::new(0), handoffs: AtomicU32::new(0) } }; FUTEX_THREADS / 2];
static ARRIVED: AtomicU32 = AtomicU32::new(0);
static GATE: AtomicU32 = AtomicU32::new(0);
static FUTEX_CORES: AtomicU64 = AtomicU64::new(0);
static TLS_ERRORS: AtomicU32 = AtomicU32::new(0);

fn futex_worker(arg: usize) {
    let (pair, me) = (&PAIRS[arg / 2], (arg % 2) as u32);
    let tls = 0x7000_0000 + arg as u64 * 0x1000;
    sched::set_tls_base(tls);
    for _ in 0..ROUNDS_PER_THREAD {
        while pair.turn.load(Ordering::Acquire) != me {
            futex_wait(&pair.turn, 1 - me, None);
        }
        FUTEX_CORES.fetch_or(1 << sched::current_core(), Ordering::Relaxed);
        pair.handoffs.fetch_add(1, Ordering::Relaxed);
        pair.turn.store(1 - me, Ordering::Release);
        futex_wake(&pair.turn, 1);
    }
    ARRIVED.fetch_add(1, Ordering::AcqRel);
    futex_wake(&ARRIVED, 1);
    // Broadcast: everyone sleeps on one word until the main thread opens the gate.
    while GATE.load(Ordering::Acquire) == 0 {
        futex_wait(&GATE, 0, None);
    }
    if sched::tls_base() != tls {
        TLS_ERRORS.fetch_add(1, Ordering::Relaxed);
    }
}

fn futex_wake_cross_core_ok(_bi: &BootInfo) -> TestResult {
    let word = AtomicU32::new(1);
    check!(futex_wait(&word, 0, None) == FutexWaitResult::Mismatch, "a changed word did not return Mismatch");
    let t0 = monotonic_ns();
    let timed = futex_wait(&word, 1, Some(5_000_000));
    let waited_us = (monotonic_ns() - t0) / 1000;
    check!(timed == FutexWaitResult::TimedOut, "5 ms wait returned {:?}", timed);
    check!((5_000..200_000).contains(&waited_us), "5 ms wait took {} us", waited_us);

    // Partners of a pair sit on different OsJit cores whenever there are two.
    let osjit = percpu::cpu_count();
    let mut threads: [Option<JoinHandle>; FUTEX_THREADS] = [const { None }; FUTEX_THREADS];
    for (i, slot) in threads.iter_mut().enumerate() {
        *slot = sched::spawn(futex_worker, i, Some(i as u32 % osjit));
        check!(slot.is_some(), "thread {} did not start", i);
    }
    loop {
        let arrived = ARRIVED.load(Ordering::Acquire);
        if arrived == FUTEX_THREADS as u32 {
            break;
        }
        futex_wait(&ARRIVED, arrived, None);
    }
    GATE.store(1, Ordering::Release);
    let woken = futex_wake(&GATE, u32::MAX);
    for t in threads.into_iter().flatten() {
        t.join();
    }
    check!(woken <= FUTEX_THREADS as u32, "broadcast woke {} threads", woken);
    for (i, pair) in PAIRS.iter().enumerate() {
        let handoffs = pair.handoffs.load(Ordering::Acquire);
        check!(handoffs == 2 * ROUNDS_PER_THREAD, "pair {} made {} of {} hand-offs", i, handoffs, 2 * ROUNDS_PER_THREAD);
    }
    check!(TLS_ERRORS.load(Ordering::Acquire) == 0 && sched::tls_base() == 0, "a TLS base did not follow its thread");
    let ran_on = FUTEX_CORES.load(Ordering::Acquire) | sched::thread_cores();
    check!(osjit < 2 || FUTEX_CORES.load(Ordering::Acquire).count_ones() >= 2, "all hand-offs ran on one core");
    check!((0..osjit).all(|core| ran_on & (1 << core) == 0 || cpu(core).role() == CoreRole::OsJit), "a thread ran on a Hard-RT core (cores {:#b})", ran_on);
    Ok(())
}

fn test_x86_tlb_shootdown_under_klock_contention_no_deadlock(_: &BootInfo) -> TestResult {
    if percpu::cpu_count() < 2 {
        return Ok(());
    }
    const ROUNDS: u32 = 1000;
    static LOCK: KLock<u64> = KLock::new(0);
    static START: AtomicU32 = AtomicU32::new(0);
    static IRQ_OFF: AtomicU32 = AtomicU32::new(0);
    static DONE: AtomicU32 = AtomicU32::new(0);
    fn contender(_: usize) {
        for round in 1..=ROUNDS {
            while START.load(Ordering::Acquire) != round {
                core::hint::spin_loop();
            }
            let saved = CurrentArch::disable_irqs();
            IRQ_OFF.store(round, Ordering::Release);
            *LOCK.lock() += 1;
            CurrentArch::restore_irqs(saved);
            DONE.store(round, Ordering::Release);
        }
    }
    let task = sched::spawn(contender, 0, Some(1)).ok_or_else(|| Reason::new(format_args!("could not start lock contender")))?;
    let before = cpu(1).tlb_shootdown_count.load(Ordering::Acquire);
    for round in 1..=ROUNDS {
        let guard = LOCK.lock();
        START.store(round, Ordering::Release);
        while IRQ_OFF.load(Ordering::Acquire) != round {
            vmm::service_shootdown_if_pending();
            core::hint::spin_loop();
        }
        vmm::flush_tlb_range_non_rt(&START as *const _ as u64, mm::PAGE_SIZE);
        drop(guard);
        while DONE.load(Ordering::Acquire) != round {
            core::hint::spin_loop();
        }
    }
    task.join();
    check!(*LOCK.lock() == u64::from(ROUNDS), "contender missed a lock handoff");
    check!(cpu(1).tlb_shootdown_count.load(Ordering::Acquire) - before >= u64::from(ROUNDS), "contender missed an invalidation");
    check!(vmm::shootdown_remaining() == 0, "unfinished shootdown after contention");
    Ok(())
}

fn with_anon_page(prot: PageFlags, test: impl FnOnce(u64) -> TestResult) -> TestResult {
    let page = vmm::vma_reserve_anon(0, mm::PAGE_SIZE, prot, false, false)?;
    let result = test(page);
    vmm::vma_unmap(page, mm::PAGE_SIZE)?;
    result
}

fn test_x86_3core_arena_free_shootdown_cross_klock(_: &BootInfo) -> TestResult {
    if percpu::cpu_count() < 3 {
        return Ok(());
    }
    const ROUNDS: usize = 256;
    static LOCK: KLock<u64> = KLock::new(0);
    static START: AtomicU32 = AtomicU32::new(0);
    static FINISHED: AtomicU32 = AtomicU32::new(0);
    fn decommit_worker(_: usize) {
        let result = with_anon_page(PageFlags::READ.union(PageFlags::WRITE), |page| {
            while START.load(Ordering::Acquire) == 0 {
                core::hint::spin_loop();
            }
            for _ in 0..ROUNDS {
                unsafe { (page as *mut u8).write_volatile(1) };
                let mut guard = LOCK.lock();
                check!(vmm::vma_decommit_range(page, mm::PAGE_SIZE)? == 1, "private page was not decommitted");
                *guard += 1;
            }
            Ok(())
        });
        if result.is_ok() {
            FINISHED.fetch_add(1, Ordering::Release);
        }
    }
    let workers = [sched::spawn(decommit_worker, 0, Some(1)), sched::spawn(decommit_worker, 0, Some(2))];
    START.store(1, Ordering::Release);
    let layout = Layout::from_size_align(128 << 10, mm::PAGE_SIZE as usize).unwrap();
    let mut allocations = 0;
    for _ in 0..ROUNDS {
        let ptr = heap::alloc_in(PoolKind::OsJit, layout);
        if ptr.is_null() {
            break;
        }
        unsafe {
            ptr.write_volatile(1); // commit a frame so that giving it back shoots it down
            heap::dealloc(ptr, layout);
        }
        heap::trim_warm();
        allocations += 1;
    }
    for worker in workers.into_iter().flatten() {
        worker.join();
    }
    check!(allocations == ROUNDS, "arena allocated {} of {} blocks", allocations, ROUNDS);
    check!(FINISHED.load(Ordering::Acquire) == 2 && *LOCK.lock() == (2 * ROUNDS) as u64, "private decommit workers did not finish");
    check!(vmm::shootdown_remaining() == 0, "unfinished shootdown after arena free");
    Ok(())
}

fn test_futex_sub_ms_timeout(_: &BootInfo) -> TestResult {
    static WORD: AtomicU32 = AtomicU32::new(0);
    let start = monotonic_ns();
    let result = futex_wait(&WORD, 0, Some(200_000));
    let elapsed = monotonic_ns() - start;
    check!(result == FutexWaitResult::TimedOut, "200 us wait returned {:?}", result);
    check!((150_000..2_000_000).contains(&elapsed), "200 us wait took {} ns", elapsed);
    kprintln!("[futex] 200 us timeout took {} ns", elapsed);
    Ok(())
}

fn test_futex_wait_unmapped_addr_returns_efault_no_panic(_: &BootInfo) -> TestResult {
    const SAMPLE: [u8; 4] = *b"word";
    static WAITER_RESULT: AtomicU32 = AtomicU32::new(0);
    fn waiter(addr: usize) {
        let result = futex_wait_user(addr, u32::from_ne_bytes(SAMPLE), Some(100_000_000));
        WAITER_RESULT.store(if result == Ok(FutexWaitResult::Woken) { 1 } else { 2 }, Ordering::Release);
    }
    for addr in [0x1000, 0xffff_ffff_0000_0000, 0x0000_8000_0000_1000] {
        check!(futex_wait_user(addr, 0, None) == Err(uaccess::EFAULT), "invalid futex {:#x} did not return EFAULT", addr);
        let mut buf = SAMPLE;
        check!(unsafe { uaccess::try_copy_from_user(&mut buf, addr) } == Err(uaccess::EFAULT) && buf == [0; 4], "invalid read {:#x} did not clear the buffer", addr);
        check!(unsafe { uaccess::try_copy_to_user(addr, &SAMPLE) } == Err(uaccess::EFAULT), "invalid write {:#x} did not return EFAULT", addr);
    }
    with_anon_page(PageFlags(0), |page| {
        let addr = page as usize;
        check!(futex_wait_user(addr, 0, None) == Err(uaccess::EFAULT), "PROT_NONE futex did not return EFAULT");
        vmm::vma_protect(page, mm::PAGE_SIZE, PageFlags::READ.union(PageFlags::WRITE))?;
        check!(vmm::translate(page).is_none(), "copy destination was already present");
        check!(unsafe { uaccess::try_copy_to_user(addr, &SAMPLE) }.is_ok(), "demand-paged copy failed");
        let mut buf = [0; 4];
        check!(unsafe { uaccess::try_copy_from_user(&mut buf, addr) }.is_ok() && buf == SAMPLE, "copy round trip changed the word");
        vmm::vma_protect(page, mm::PAGE_SIZE, PageFlags::READ)?;
        check!(unsafe { uaccess::try_copy_to_user(addr, &[0; 4]) } == Err(uaccess::EFAULT), "present read-only page allowed a write");

        // Use the very word that faulted under PROT_NONE, so its bucket is identical.
        let task = sched::spawn(waiter, addr, Some(1 % percpu::cpu_count())).ok_or_else(|| Reason::new(format_args!("could not start user waiter")))?;
        let mut woke = 0;
        while WAITER_RESULT.load(Ordering::Acquire) == 0 && woke == 0 {
            woke = futex_wake_addr(addr, 1);
            sched::yield_now();
        }
        task.join();
        check!(woke == 1 && WAITER_RESULT.load(Ordering::Acquire) == 1, "wait/wake on recovered futex failed");
        Ok(())
    })
}

fn test_futex_wait_demand_paged_addr_faults_before_bucket_lock(_: &BootInfo) -> TestResult {
    with_anon_page(PageFlags::READ.union(PageFlags::WRITE), |page| {
        check!(vmm::translate(page).is_none(), "fresh reservation already has a frame");
        let saved = CurrentArch::disable_irqs();
        let cold_read = unsafe { uaccess::try_read_user_u32(page as usize, false) };
        CurrentArch::restore_irqs(saved);
        check!(cold_read == Err(uaccess::EAGAIN_FAULT) && vmm::translate(page).is_none(), "no-demand read committed the page or returned {:?}", cold_read);
        let result = futex_wait_user(page as usize, 0, Some(2_000_000));
        check!(result == Ok(FutexWaitResult::TimedOut) && vmm::translate(page).is_some(), "demand-paged futex wait returned {:?}", result);
        Ok(())
    })
}

fn test_futex_wait_concurrent_unmap_no_deadlock(_: &BootInfo) -> TestResult {
    // Hold each protection through one observation, then let both threads race freely.
    const DONE: u32 = 5;
    const FAILED: u32 = 6;
    static PHASE: AtomicU32 = AtomicU32::new(0);
    fn protect_worker(addr: usize) {
        let page = addr as u64;
        let result = (|| -> Result<(), HalError> {
            for round in 0..200 {
                vmm::vma_protect(page, mm::PAGE_SIZE, PageFlags(0))?;
                if round == 0 {
                    PHASE.store(1, Ordering::Release);
                    while PHASE.load(Ordering::Acquire) == 1 { sched::yield_now(); }
                }
                vmm::vma_protect(page, mm::PAGE_SIZE, PageFlags::READ.union(PageFlags::WRITE))?;
                if round == 0 {
                    PHASE.store(3, Ordering::Release);
                    while PHASE.load(Ordering::Acquire) == 3 { sched::yield_now(); }
                }
                vmm::vma_decommit_range(page, mm::PAGE_SIZE)?;
            }
            Ok(())
        })();
        PHASE.store(if result.is_ok() { DONE } else { FAILED }, Ordering::Release);
    }
    with_anon_page(PageFlags::READ.union(PageFlags::WRITE), |page| {
        let addr = page as usize;
        let task = sched::spawn(protect_worker, addr, Some(1 % percpu::cpu_count())).ok_or_else(|| Reason::new(format_args!("could not start protection worker")))?;
        let (mut valid, mut faults, mut unexpected) = (0, 0, 0);
        loop {
            let phase = PHASE.load(Ordering::Acquire);
            if phase >= DONE { break; }
            match futex_wait_user(addr, 0, Some(50_000)) {
                Ok(FutexWaitResult::Mismatch | FutexWaitResult::Woken | FutexWaitResult::TimedOut) => valid += 1,
                Err(uaccess::EFAULT) => faults += 1,
                Err(_) => unexpected += 1,
            }
            futex_wake_addr(addr, 1);
            if phase == 1 || phase == 3 {
                PHASE.store(phase + 1, Ordering::Release);
            }
            sched::yield_now();
        }
        task.join();
        check!(PHASE.load(Ordering::Acquire) == DONE && unexpected == 0, "concurrent protection or futex returned an unexpected error");
        check!(valid != 0 && faults != 0, "concurrent wait observed {} valid and {} EFAULT results", valid, faults);
        Ok(())
    })
}

// ---------------------------------------------------------------------------------------------
// 7. rt_core_no_ipi_and_in_rt_mode_trap_ok
// ---------------------------------------------------------------------------------------------

const RT_ROUNDS: u32 = 16;
static RT_ROUND: AtomicU32 = AtomicU32::new(0);
static RT_ACK: AtomicU32 = AtomicU32::new(0);
static RT_JOB_RESULT: AtomicU32 = AtomicU32::new(0);
const RT_JOB_DONE: u32 = 0x100;

fn echo_worker(_: usize) {
    for round in 1..=RT_ROUNDS {
        while RT_ROUND.load(Ordering::Acquire) < round {
            futex_wait(&RT_ROUND, round - 1, None);
        }
        RT_ACK.store(round, Ordering::Release);
        futex_wake(&RT_ACK, 1);
    }
}

/// Runs on the Hard-RT core, in RT mode: each forbidden operation must trap with its own
/// reason and fail cleanly; the Hard-RT pool must work without any trap.
fn rt_trap_job(_: usize) {
    let cpu = cpu_local();
    let _rt_mode = RtModeGuard::enter(&cpu.in_rt_mode);
    let layout = Layout::new::<[u64; 8]>();
    let mut bits = 0;

    let mut p = core::ptr::NonNull::<u8>::dangling().as_ptr();
    let trap = rt::rt_try_trap(|| p = heap::alloc_in(PoolKind::OsJit, layout));
    if trap == Some(RtFaultReason::HeapAllocInRtMode as u32) && p.is_null() {
        bits |= 1;
    }
    rt::kick_watchdog();

    let mut waited = FutexWaitResult::Woken;
    let trap = rt::rt_try_trap(|| waited = futex_wait(&RT_JOB_RESULT, 0, None));
    if trap == Some(RtFaultReason::BlockingLockInRtMode as u32) && waited == FutexWaitResult::Mismatch {
        bits |= 2;
    }

    let mut may_compile = true;
    let trap = rt::rt_try_trap(|| may_compile = rt::jit_lazy_compile_trap_stub());
    if trap == Some(RtFaultReason::JitCompileInRtMode as u32) && !may_compile {
        bits |= 4;
    }

    let mut q = core::ptr::null_mut();
    let trap = rt::rt_try_trap(|| {
        q = heap::alloc_in(PoolKind::HardRt, layout);
        if !q.is_null() {
            unsafe {
                q.write_bytes(0xA5, layout.size());
                heap::dealloc(q, layout);
            }
        }
    });
    let (rt_lo, rt_hi) = heap::rt_reserve_range();
    if trap.is_none() && (rt_lo..rt_hi).contains(&(q as u64)) {
        bits |= 8;
    }
    if watchdog::is_armed(cpu.id()) {
        bits |= 16; // the job runs under its deadline
    }
    RT_JOB_RESULT.store(bits | RT_JOB_DONE, Ordering::Release);
}

// Both classes bypass magazines. Each returned address must be the one
// transferred across cores, and flushing the final handoff restores both pools.
static REMOTE_SLOTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn remote_free_rt_job(warm: usize) {
    let _mode = RtModeGuard::enter(&cpu_local().in_rt_mode);
    for (index, slot) in REMOTE_SLOTS.iter().enumerate() {
        let layout = Layout::from_size_align(1024 << index, 16).unwrap();
        let ptr = heap::alloc_in(PoolKind::HardRt, layout);
        slot.store(ptr as u64, Ordering::Release);
        if !ptr.is_null() && warm != 0 { unsafe { heap::dealloc(ptr, layout) }; }
    }
}

fn hard_rt_remote_free_no_lock_contention_ok(_: &BootInfo) -> TestResult {
    if percpu::cpu_count() < 2 { return Ok(()); }
    let handle = spawn_rt(&RtThreadConfig::new(SmtPolicy::AllowOsSibling), noop_rt_entry)
        .map_err(|e| Reason::new(format_args!("RT spawn: {:?}", e)))?;
    let core = rt_handle_core(handle).unwrap();
    let dispatch = |warm| -> Result<[u64; 2], Reason> {
        check!(rt::rt_dispatch(core, remote_free_rt_job, warm), "RT mailbox busy");
        rt::rt_wait_done(core);
        Ok(REMOTE_SLOTS.each_ref().map(|slot| slot.load(Ordering::Acquire)))
    };
    let free_on_os = |slots: [u64; 2]| heap::with_hard_rt_pool_locked(|| {
        for (index, ptr) in slots.into_iter().enumerate() {
            if ptr != 0 {
                unsafe { heap::dealloc(ptr as *mut u8, Layout::from_size_align(1024 << index, 16).unwrap()) };
            }
        }
    });
    let result = (|| {
        check!(dispatch(1)?.iter().all(|&p| p != 0), "RT warmup allocation failed");
        heap::flush_local_cache();
        let before = heap::pool_stats(PoolKind::HardRt);
        let first = dispatch(0)?;
        free_on_os(first);
        let reclaimed = dispatch(0)?;
        free_on_os(reclaimed);
        heap::flush_local_cache();
        check!(first.iter().all(|&p| p != 0) && first == reclaimed, "RT core did not reclaim the transferred slots");
        check!(heap::pool_stats(PoolKind::HardRt) == before, "remote frees lost RT pool capacity");
        Ok(())
    })();
    rt::destroy(handle).map_err(|e| Reason::new(format_args!("RT destroy: {:?}", e)))?;
    result
}

fn rt_core_no_ipi_and_in_rt_mode_trap_ok(_bi: &BootInfo) -> TestResult {
    // The rollback seam drivers will be live-patched through.
    let slot = RollbackSlot::new(0x1000);
    let staged = slot.stage_and_activate(0x2000)?;
    check!(slot.current_entry() == 0x2000 && slot.stage_and_activate(0x3000).is_err(), "an unconfirmed candidate was replaced");
    slot.confirm_healthy(staged)?;
    let second = slot.stage_and_activate(0x3000)?;
    check!(slot.rollback_to_previous() == 0x2000 && slot.current_entry() == 0x2000, "rollback did not restore the confirmed entry");
    check!(slot.confirm_healthy(second).is_err(), "a rolled-back candidate could still be confirmed");

    if percpu::cpu_count() < 2 {
        return Ok(()); // a single-core machine has no core to give a Hard-RT thread
    }
    // A Hard-RT thread whose entry returns at once: its core then serves its mailbox, in RT
    // role, until it is destroyed.
    let h = spawn_rt(&RtThreadConfig::new(SmtPolicy::ParkSibling), noop_rt_entry)
        .or_else(|_| spawn_rt(&RtThreadConfig::new(SmtPolicy::AllowOsSibling), noop_rt_entry))
        .map_err(|e| Reason::new(format_args!("no Hard-RT thread: {:?}", e)))?;
    let rt = rt_handle_core(h).unwrap_or(0);
    let c = cpu(rt);
    let (ipi0, tlb0) = (c.ipi_received.load(Ordering::Acquire), c.tlb_shootdown_count.load(Ordering::Acquire));
    let tick0 = c.rt_tick.load(Ordering::Acquire);
    let me = sched::current_core();
    let others = (0..percpu::cpu_count()).filter(|&core| core != rt && core != me && cpu(core).role() == CoreRole::OsJit).count();
    let osjit_shootdowns = || (0..percpu::cpu_count()).filter(|&core| core != rt).map(|core| cpu(core).tlb_shootdown_count.load(Ordering::Relaxed)).sum::<u64>();
    let shootdowns0 = osjit_shootdowns();

    // (A) OsJit work that interrupts every other OsJit core: mappings come and go, TLBs are
    // shot down, threads are woken across cores. None of it may reach the RT core.
    let echo = sched::spawn(echo_worker, 0, None).ok_or_else(|| Reason::new(format_args!("no echo thread")))?;
    for round in 1..=RT_ROUNDS {
        let (rx, _) = vmm::map_wx(false)?;
        vmm::unmap_wx(rx)?;
        vmm::flush_tlb_range_non_rt(rx, mm::PAGE_SIZE);
        RT_ROUND.store(round, Ordering::Release);
        futex_wake(&RT_ROUND, 1);
        while RT_ACK.load(Ordering::Acquire) < round {
            futex_wait(&RT_ACK, round - 1, None);
        }
    }
    echo.join();
    let tick1 = rt::wait_rt_quiescent_state(rt);
    check!(tick1 > tick0, "rt_tick did not advance ({} -> {})", tick0, tick1);
    check!(others == 0 || osjit_shootdowns() > shootdowns0, "no OsJit core served a TLB shootdown");
    check!(c.ipi_received.load(Ordering::Acquire) == ipi0, "the RT core received {} IPIs", c.ipi_received.load(Ordering::Acquire) - ipi0);
    check!(c.tlb_shootdown_count.load(Ordering::Acquire) == tlb0, "the RT core served a TLB shootdown");

    // (B) The three RT-mode traps, on the RT core itself.
    let faults0 = c.rt_fault_count.load(Ordering::Acquire);
    check!(rt::rt_dispatch(rt, rt_trap_job, 0), "the RT core took no job");
    rt::rt_wait_done(rt);
    let result = RT_JOB_RESULT.load(Ordering::Acquire);
    check!(result == RT_JOB_DONE | 31, "RT job result {:#x} (1 heap trap, 2 futex trap, 4 jit trap, 8 RT pool, 16 watchdog armed)", result);
    check!(c.rt_fault_count.load(Ordering::Acquire) == faults0 + 3, "{} traps recorded, expected 3", c.rt_fault_count.load(Ordering::Acquire) - faults0);
    check!(!c.in_rt_mode.load(Ordering::Acquire) && !watchdog::is_armed(rt), "the RT core did not leave RT mode cleanly");
    check!(c.ipi_received.load(Ordering::Acquire) == ipi0, "the RT core received an IPI during its job");
    rt::destroy(h).map_err(|e| Reason::new(format_args!("destroy: {:?}", e)))?;
    check!(c.role() == CoreRole::OsJit && c.runtime_state() == CpuRuntimeState::OsJit, "core {} did not return to OsJit", rt);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Dynamic Hard-RT threads and SMT policies
// ---------------------------------------------------------------------------------------------

extern "C" fn noop_rt_entry(_: *mut u8) {}

fn spawn_rt(cfg: &RtThreadConfig, entry: extern "C" fn(*mut u8)) -> Result<u64, RtError> {
    rt::spawn(cfg, &[rt::RtEntry { entry, arg: core::ptr::null_mut() }], None).map(|h| h[0])
}

fn topology() -> ([CpuTopoEntry; MAX_CPUS], usize) {
    let mut topo = [CpuTopoEntry::default(); MAX_CPUS];
    let n = rt::cpu_topology(&mut topo).min(MAX_CPUS);
    (topo, n)
}

/// The online cores other than `core` on `core`'s physical core.
fn online_siblings(core: u32) -> impl Iterator<Item = u32> {
    let phys = cpu(core).phys_core_id.load(Ordering::Relaxed);
    (0..percpu::cpu_count()).filter(move |&s| s != core && cpu(s).online.load(Ordering::Acquire) && cpu(s).phys_core_id.load(Ordering::Relaxed) == phys)
}

/// A physical core other than the boot core's with two or more online threads.
fn has_free_smt_pair() -> bool {
    let bsp_phys = cpu(0).phys_core_id.load(Ordering::Relaxed);
    (1..percpu::cpu_count()).any(|core| cpu(core).phys_core_id.load(Ordering::Relaxed) != bsp_phys && online_siblings(core).next().is_some())
}

fn all_osjit() -> bool {
    (0..percpu::cpu_count()).all(|core| cpu(core).runtime_state() == CpuRuntimeState::OsJit && cpu(core).role() == CoreRole::OsJit && cpu(core).rt_owner_handle.load(Ordering::Acquire) == 0)
}

/// OsJit work that interrupts every other OsJit core: W^X pages mapped and unmapped, each a
/// TLB shootdown round.
fn osjit_shootdown_rounds(rounds: u32) -> TestResult {
    for _ in 0..rounds {
        let (rx, _) = vmm::map_wx(false)?;
        vmm::unmap_wx(rx)?;
    }
    Ok(())
}

fn wait_until_ns(ns: u64, mut done: impl FnMut() -> bool) -> bool {
    let end = monotonic_ns() + ns;
    while monotonic_ns() < end {
        if done() {
            return true;
        }
        sched::yield_now();
        core::hint::spin_loop();
    }
    done()
}

const RT_TICKS_WANTED: u64 = 1_000;
static PARK_FLAGS: AtomicU32 = AtomicU32::new(0);
static PARK_LOOPS: AtomicU64 = AtomicU64::new(0);

/// A Hard-RT thread that checks where it runs, then polls its stop flag and kicks its watchdog
/// until it is stopped.
extern "C" fn park_sibling_entry(_: *mut u8) {
    let c = cpu_local();
    let mut flags = 0;
    flags |= u32::from(c.in_rt_mode.load(Ordering::Acquire));
    flags |= u32::from(c.role() == CoreRole::HardRt) << 1;
    flags |= u32::from(c.runtime_state() == CpuRuntimeState::HardRt) << 2;
    flags |= u32::from(watchdog::is_armed(c.id())) << 3;
    let mut loops = 0u64;
    while !rt::rt_should_stop() {
        loops += 1;
        rt::kick_watchdog();
        core::hint::spin_loop();
    }
    PARK_LOOPS.store(loops, Ordering::Release);
    PARK_FLAGS.store(flags | 0x100, Ordering::Release);
}

/// Gate A (a): a `ParkSibling` Hard-RT thread is created on a running machine, parks its SMT
/// sibling, runs 1,000 quiescent ticks with no IPI and no OsJit allocation while OsJit cores
/// shoot TLBs down around it, and is stopped, joined and destroyed: its core and its sibling
/// run OsJit threads again and no frame is left behind.
fn rt_dynamic_park_sibling_lifecycle_ok(_bi: &BootInfo) -> TestResult {
    check!(all_osjit(), "a core is not OsJit before any RT thread exists");
    if percpu::cpu_count() < 2 {
        check!(spawn_rt(&RtThreadConfig::new(SmtPolicy::ParkSibling), park_sibling_entry) == Err(RtError::Busy), "a single core machine gave its boot core away");
        return Ok(());
    }
    let want_parked = has_free_smt_pair();
    osjit_shootdown_rounds(16)?; // warm-up: whatever the OsJit work keeps (heap, tables) is kept before the count
    let frames0 = mm::free_frames();
    let cfg = RtThreadConfig { flags: RT_FLAG_NO_IPI | RT_FLAG_WATCHDOG, deadline_ns: 100_000_000, ..RtThreadConfig::new(SmtPolicy::ParkSibling) };
    let h = spawn_rt(&cfg, park_sibling_entry).map_err(|e| Reason::new(format_args!("ParkSibling spawn: {:?}", e)))?;
    let core = rt_handle_core(h).unwrap_or(0);
    let c = cpu(core);
    let tick0 = c.rt_tick.load(Ordering::Acquire);
    check!(core != 0 && c.runtime_state() == CpuRuntimeState::HardRt && c.role() == CoreRole::HardRt && c.rt_owner_handle.load(Ordering::Acquire) == h, "core {} is {:?} after the spawn", core, c.runtime_state());
    let mut parked = 0u64;
    for s in online_siblings(core) {
        check!(cpu(s).runtime_state() == CpuRuntimeState::ParkedSibling && cpu(s).rt_owner_handle.load(Ordering::Acquire) == h, "sibling {} of RT core {} is {:?}", s, core, cpu(s).runtime_state());
        parked |= 1 << s;
    }
    check!(!want_parked || parked != 0, "the machine has SMT pairs, yet RT core {} parked no sibling", core);
    osjit_shootdown_rounds(16)?;
    let word = AtomicU32::new(0);
    check!(futex_wait(&word, 0, Some(200_000)) == FutexWaitResult::TimedOut, "timeout during Hard-RT failed");
    for target in (0..percpu::cpu_count()).filter(|&t| t == core || parked & (1 << t) != 0) {
        let local = cpu(target);
        check!(!local.timer_enabled.load(Ordering::Acquire) && local.timer_deadline_ns.load(Ordering::Acquire) == u64::MAX,
            "timer armed during RT session on core {}", target);
    }
    let ticked = wait_until_ns(2_000_000_000, || c.rt_tick.load(Ordering::Acquire) - tick0 >= RT_TICKS_WANTED);
    check!(ticked, "the RT thread passed {} quiescent states in 2 s", c.rt_tick.load(Ordering::Acquire) - tick0);
    rt::stop(h).map_err(|e| Reason::new(format_args!("stop: {:?}", e)))?;
    rt::join(h, 1_000_000_000).map_err(|e| Reason::new(format_args!("join: {:?}", e)))?;
    let st = rt::stats(h).ok_or_else(|| Reason::new(format_args!("no stats for a joined thread")))?;
    let flags = PARK_FLAGS.load(Ordering::Acquire);
    check!(flags == 0x10F, "the RT entry saw flags {:#x} (1 rt mode, 2 HardRt role, 4 HardRt state, 8 watchdog armed)", flags);
    check!(st.core == core && st.ipis == 0 && st.faults == 0 && st.ticks >= RT_TICKS_WANTED, "the RT thread took {} IPIs and {} traps in {} ticks", st.ipis, st.faults, st.ticks);
    rt::destroy(h).map_err(|e| Reason::new(format_args!("destroy: {:?}", e)))?;
    check!(all_osjit(), "core {} or a sibling ({:#b}) did not return to OsJit", core, parked);
    check!(rt::destroy(h) == Err(RtError::NoSuchThread) && rt::join(h, 0) == Err(RtError::NoSuchThread), "a destroyed handle still names a thread");
    let frames1 = mm::free_frames();
    check!(frames1 == frames0, "{} frames before the RT thread, {} after it", frames0, frames1);
    // The core and its sibling run threads again.
    for target in (0..percpu::cpu_count()).filter(|&t| t == core || parked & (1 << t) != 0) {
        check!(cpu(target).timer_enabled.load(Ordering::Acquire), "timer still masked on core {}", target);
        sched::spawn(report_gs, 0, Some(target)).ok_or_else(|| Reason::new(format_args!("core {} takes no thread after the RT thread", target)))?.join();
    }
    kprintln!("[rt] park_sibling: core {} phys {} parked {:#b} ticks {} loops {} ipis {} traps {} leaked_frames 0", core, c.phys_core_id.load(Ordering::Relaxed), parked, st.ticks, PARK_LOOPS.load(Ordering::Acquire), st.ipis, st.faults);
    Ok(())
}

static PP_SEQ: AtomicU64 = AtomicU64::new(0);
static PP_CORE: [AtomicU32; 2] = [const { AtomicU32::new(u32::MAX) }; 2];
static PP_DONE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// One side of a lock-free ping-pong over one word: side 0 moves it from even to odd, side 1
/// from odd to even. Neither waits for anything but the other side's store.
fn ping_pong(me: u64) {
    PP_CORE[me as usize].store(cpu_local().id(), Ordering::Release);
    let mut moves = 0;
    while !rt::rt_should_stop() {
        let seq = PP_SEQ.load(Ordering::Acquire);
        if seq % 2 == me {
            PP_SEQ.store(seq + 1, Ordering::Release);
            moves += 1;
        }
        core::hint::spin_loop();
    }
    PP_DONE[me as usize].store(moves | 1 << 63, Ordering::Release);
}

extern "C" fn ping_entry(_: *mut u8) {
    ping_pong(0)
}

extern "C" fn pong_entry(_: *mut u8) {
    ping_pong(1)
}

const PP_EXCHANGES: u64 = 1_000;

/// Gate A (b): a `PairCoRun` pair takes both threads of one SMT pair and plays 1,000 ping-pong
/// exchanges through one cache line, both at once; then both are stopped, joined and destroyed
/// and both cores return to OsJit with no frame left behind. A machine without a free SMT pair
/// refuses the pair (`NoSmtPair` or `Busy`).
fn rt_dynamic_pair_corun_lifecycle_ok(_bi: &BootInfo) -> TestResult {
    check!(all_osjit(), "a core is not OsJit before the pair");
    let cfg = RtThreadConfig::new(SmtPolicy::PairCoRun);
    let entries = [rt::RtEntry { entry: ping_entry, arg: core::ptr::null_mut() }, rt::RtEntry { entry: pong_entry, arg: core::ptr::null_mut() }];
    if !has_free_smt_pair() {
        let refused = rt::spawn(&cfg, &entries, None);
        check!(matches!(refused, Err(RtError::NoSmtPair)), "a machine without an SMT pair gave {:?}", refused.map(|h| h[0]));
        kprintln!("[rt] pair_co_run: no SMT pair on this machine, refused with NoSmtPair");
        return Ok(());
    }
    check!(rt::spawn(&RtThreadConfig::new(SmtPolicy::ParkSibling), &entries, None).is_err(), "a pair was spawned without PairCoRun");
    osjit_shootdown_rounds(8)?;
    let frames0 = mm::free_frames();
    let h = rt::spawn(&cfg, &entries, None).map_err(|e| Reason::new(format_args!("PairCoRun spawn: {:?}", e)))?;
    let (c0, c1) = (rt_handle_core(h[0]).unwrap_or(0), rt_handle_core(h[1]).unwrap_or(0));
    let (p0, p1) = (cpu(c0).phys_core_id.load(Ordering::Relaxed), cpu(c1).phys_core_id.load(Ordering::Relaxed));
    check!(c0 != c1 && p0 == p1 && c0 != 0 && c1 != 0, "the pair is on cores {} (phys {}) and {} (phys {})", c0, p0, c1, p1);
    check!(cpu(c0).rt_paired_sibling.load(Ordering::Acquire) == c1 && cpu(c1).rt_paired_sibling.load(Ordering::Acquire) == c0, "the pair is not cross-linked");
    check!([c0, c1].iter().all(|&core| cpu(core).runtime_state() == CpuRuntimeState::HardRt), "the pair's cores are not both Hard-RT");
    osjit_shootdown_rounds(8)?;
    let played = wait_until_ns(2_000_000_000, || PP_SEQ.load(Ordering::Acquire) >= 2 * PP_EXCHANGES);
    let seq = PP_SEQ.load(Ordering::Acquire);
    check!(played, "{} ping-pong moves in 2 s", seq);
    for &handle in &h {
        rt::stop(handle).map_err(|e| Reason::new(format_args!("stop: {:?}", e)))?;
    }
    for &handle in &h {
        rt::join(handle, 1_000_000_000).map_err(|e| Reason::new(format_args!("join: {:?}", e)))?;
    }
    let (s0, s1) = (rt::stats(h[0]), rt::stats(h[1]));
    let (Some(s0), Some(s1)) = (s0, s1) else { return Err(Reason::new(format_args!("no stats for the joined pair"))) };
    check!(PP_CORE[0].load(Ordering::Acquire) == c0 && PP_CORE[1].load(Ordering::Acquire) == c1, "the pair ran on cores {} and {}", PP_CORE[0].load(Ordering::Acquire), PP_CORE[1].load(Ordering::Acquire));
    let (m0, m1) = (PP_DONE[0].load(Ordering::Acquire), PP_DONE[1].load(Ordering::Acquire));
    check!(m0 >> 63 == 1 && m1 >> 63 == 1, "a side of the pair did not return");
    let (m0, m1) = (m0 & !(1 << 63), m1 & !(1 << 63));
    check!(m0 >= PP_EXCHANGES && m1 >= PP_EXCHANGES && m0.abs_diff(m1) <= 1, "{} and {} moves: not a ping-pong", m0, m1);
    check!(s0.ipis == 0 && s1.ipis == 0 && s0.faults == 0 && s1.faults == 0, "the pair took {}+{} IPIs and {}+{} traps", s0.ipis, s1.ipis, s0.faults, s1.faults);
    for &handle in &h {
        rt::destroy(handle).map_err(|e| Reason::new(format_args!("destroy: {:?}", e)))?;
    }
    check!(all_osjit() && cpu(c0).rt_paired_sibling.load(Ordering::Acquire) == RT_NO_CORE, "the pair's cores did not return to OsJit");
    let frames1 = mm::free_frames();
    check!(frames1 == frames0, "{} frames before the pair, {} after it", frames0, frames1);
    kprintln!("[rt] pair_co_run: cores {} and {} phys {} exchanges {} moves {}+{} ipis 0 traps 0 leaked_frames 0", c0, c1, p0, m0.min(m1), m0, m1);
    Ok(())
}

/// Gate A (c): with `BOOT_FLAG_DISABLE_SMT` only one logical CPU per physical core is online
/// and every sibling is reported `DisabledSmt`; a `DisableGlobal` thread runs, a pair is
/// refused. Without the flag, `DisableGlobal` is refused while SMT siblings are online.
fn smt_disable_global_ok(bi: &BootInfo) -> TestResult {
    let smt_off = bi.boot_flags & BOOT_FLAG_DISABLE_SMT != 0;
    let (topo, n) = topology();
    let online = || topo[..n].iter().filter(|e| e.online != 0);
    let shared = online().any(|e| online().any(|o| o.core_id != e.core_id && o.phys_core_id == e.phys_core_id));
    let disabled = topo[..n].iter().filter(|e| e.online == 0).count();
    check!(topo[..n].iter().filter(|e| e.online == 0).all(|e| e.runtime_state() == CpuRuntimeState::DisabledSmt && e.smt_idx != 0), "a CPU left down is not a DisabledSmt sibling");
    check!(disabled == crate::arch::x86_64::smp::parked_count() as usize, "{} CPUs reported down, {} left down", disabled, crate::arch::x86_64::smp::parked_count());
    let cfg = RtThreadConfig::new(SmtPolicy::DisableGlobal);
    if smt_off {
        check!(!shared, "SMT is off, yet two online CPUs share a physical core");
        if percpu::cpu_count() >= 2 {
            let h = spawn_rt(&cfg, noop_rt_entry).map_err(|e| Reason::new(format_args!("DisableGlobal spawn: {:?}", e)))?;
            rt::destroy(h).map_err(|e| Reason::new(format_args!("destroy: {:?}", e)))?;
        }
        let entries = [rt::RtEntry { entry: noop_rt_entry, arg: core::ptr::null_mut() }; 2];
        let pair = rt::spawn(&RtThreadConfig::new(SmtPolicy::PairCoRun), &entries, None);
        check!(matches!(pair, Err(RtError::NoSmtPair)), "SMT is off, yet a pair spawn gave {:?}", pair.map(|h| h[0]));
    } else {
        check!(disabled == 0, "{} CPUs left down without smt=off", disabled);
        let r = spawn_rt(&cfg, noop_rt_entry);
        match r {
            Err(RtError::SmtActive) => check!(shared, "DisableGlobal refused on a machine without online siblings"),
            Ok(h) => {
                rt::destroy(h).map_err(|e| Reason::new(format_args!("destroy: {:?}", e)))?;
                check!(!shared, "DisableGlobal ran while SMT siblings are online");
            }
            Err(e) => check!(percpu::cpu_count() < 2, "DisableGlobal spawn: {:?}", e),
        }
    }
    check!(all_osjit(), "a core is not OsJit after the test");
    kprintln!("[rt] smt_off={} online={} disabled={} shared_phys={}", u8::from(smt_off), online().count(), disabled, u8::from(shared));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 8. gop_framebuffer_draw_ok
// ---------------------------------------------------------------------------------------------

const BANNER: &str = "MakepadOS Slice 0 OK";
const BARS: [(u8, u8, u8); 8] =
    [(255, 255, 255), (255, 255, 0), (0, 255, 255), (0, 255, 0), (255, 0, 255), (255, 0, 0), (0, 0, 255), (64, 64, 64)];

fn gop_framebuffer_draw_ok(bi: &BootInfo) -> TestResult {
    let Some(fb) = gop::framebuffer() else {
        check!(!exact_machine() && bi.fb.present == 0, "BootInfo.fb.present = {}, bpp {}", bi.fb.present, bi.fb.bpp);
        return Ok(()); // a headless machine
    };
    check!(fb.width >= 640 && fb.height >= 480, "framebuffer is {}x{}", fb.width, fb.height);
    // The screen is this test's from here on: the kernel console stays off it.
    crate::dev::console::release_framebuffer();
    let mapping = vmm::translate(VA_WC_BASE);
    check!(mapping.is_some_and(|(pa, bits, _)| pa.0 == bi.fb.phys_base && bits & (PTE_PWT | PTE_PCD) == PTE_PWT), "VA_WC_BASE is not a write-combining view of the framebuffer");

    let (bg, fg) = (fb.pack(16, 24, 48), fb.pack(240, 240, 240));
    fb.fill_rect(0, 0, fb.width, fb.height, bg);
    let (x0, y0, scale) = (32, 32, 2);
    let x1 = fb.draw_text(x0, y0, BANNER, scale, fg, bg);
    let status = Reason::new(format_args!("epoch {}  {} cores  {} MiB free", bi.boot_epoch, percpu::cpu_count(), (mm::free_frames() as u64 * mm::PAGE_SIZE) >> 20));
    fb.draw_text(x0, y0 + 48, status.as_str(), 1, fb.pack(140, 200, 255), bg);
    let (bar_y, bar_h, bar_w) = (fb.height - 96, 64, fb.width / BARS.len() as u32);
    for (i, &(r, g, b)) in BARS.iter().enumerate() {
        fb.fill_rect(i as u32 * bar_w, bar_y, bar_w, bar_h, fb.pack(r, g, b));
    }

    // Read it back: the banner is exactly two colours, with some of each.
    let (mut fg_pixels, mut bg_pixels, mut other) = (0u32, 0u32, 0u32);
    for y in y0..y0 + Framebuffer::text_height(scale) {
        for x in x0..x1 {
            match fb.read_pixel(x, y) {
                Some(p) if p == fg => fg_pixels += 1,
                Some(p) if p == bg => bg_pixels += 1,
                _ => other += 1,
            }
        }
    }
    check!(fg != 0 && bg != 0 && fg != bg, "colours pack to {:#x} / {:#x}", fg, bg);
    check!(fg_pixels > 500 && bg_pixels > fg_pixels && other == 0, "banner reads back as {} fg, {} bg, {} other pixels", fg_pixels, bg_pixels, other);
    check!(fb.read_pixel(0, 0) == Some(bg), "background pixel reads {:?}", fb.read_pixel(0, 0));
    for (i, &(r, g, b)) in BARS.iter().enumerate() {
        let got = fb.read_pixel(i as u32 * bar_w + bar_w / 2, bar_y + bar_h / 2);
        check!(got == Some(fb.pack(r, g, b)), "colour bar {} reads {:?}", i, got);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 9. kexec_hot_swap_ok (epoch 1 and later)
// ---------------------------------------------------------------------------------------------

fn kexec_hot_swap_ok(bi: &BootInfo) -> TestResult {
    check!(bi.boot_epoch >= 1 && bi.boot_flags & BOOT_FLAG_KEXEC != 0, "epoch {} flags {:#x}", bi.boot_epoch, bi.boot_flags);
    check!(!exact_machine() || bi.boot_epoch == 1, "epoch {}, expected 1", bi.boot_epoch);
    check_topology()?;
    check!(bi.acpi_rsdp_phys != 0, "the ACPI RSDP was lost across kexec");
    check!(!exact_machine() || (bi.fb.present == 1 && gop::framebuffer().is_some()), "the framebuffer was lost across kexec");
    // The previous epoch left its own starting free-frame count in the crash-log header. This
    // epoch must start with the same RAM, give or take its differently placed boot data.
    check!(bi.pstore_phys != 0, "no crash-log region to carry the baton");
    let log = unsafe { core::slice::from_raw_parts_mut(phys_to_virt(bi.pstore_phys), bi.pstore_len as usize) };
    let Some(pstore) = Pstore::open(log) else {
        return Err(Reason::new(format_args!("crash-log region is too small")));
    };
    let (baton_epoch, previous_free) = pstore.baton();
    check!(baton_epoch == bi.boot_epoch, "baton is for epoch {}", baton_epoch);
    let drift = mm::baseline_free_frames() as i64 - previous_free as i64;
    check!(drift.abs() <= 256, "free frames went from {} to {} across kexec", previous_free, mm::baseline_free_frames());
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 10. vmm_demand_paged_vma_and_large_heap_ok
// ---------------------------------------------------------------------------------------------

/// A size-class slot of the heap's address range that no arena or kernel window uses.
const TEST_VMA_BASE: u64 = VA_HEAP_BASE + (43 << 40);
const PAGE: u64 = mm::PAGE_SIZE;

fn peek(va: u64) -> u64 {
    unsafe { (va as *const u64).read_volatile() }
}

fn poke(va: u64, value: u64) {
    unsafe { (va as *mut u64).write_volatile(value) }
}

fn vmm_demand_paged_vma_and_large_heap_ok(_bi: &BootInfo) -> TestResult {
    let rw = PageFlags::READ.union(PageFlags::WRITE);
    let rx = PageFlags::READ.union(PageFlags::EXEC);
    // Settle what earlier tests left to be collected, so the count at the end is this test's.
    sched::reap_zombies();
    heap::flush_local_cache();
    heap::trim_warm();
    let free0 = mm::free_frames();
    let demand0 = vmm::demand_frames();

    // (A) A sparse gigabyte of zero pages with a guard behind it.
    const LEN: u64 = 1 << 30;
    vmm::vma_reserve(TEST_VMA_BASE, LEN, VmaKind::AnonRw, rw)?;
    vmm::vma_reserve(TEST_VMA_BASE + LEN, PAGE, VmaKind::Guard, PageFlags(0))?;
    check!(vmm::vma_reserve(TEST_VMA_BASE + LEN - PAGE, 2 * PAGE, VmaKind::AnonRw, rw) == Err(HalError::AlreadyMapped), "an overlapping reservation was accepted");
    check!(vmm::vma_reserve(TEST_VMA_BASE + 2 * LEN, PAGE, VmaKind::AnonRw, rw.union(PageFlags::EXEC)) == Err(HalError::WxViolation), "a writable and executable reservation was accepted");
    check!(vmm::vma_lookup(TEST_VMA_BASE + LEN / 2).is_some_and(|v| v.base == TEST_VMA_BASE && v.len == LEN), "lookup inside the reservation failed");
    check!(mm::free_frames() == free0 && vmm::demand_frames() == demand0, "a reservation alone took memory");
    let touched = [0, LEN / 2 + 5 * PAGE, LEN - PAGE];
    for (i, &off) in touched.iter().enumerate() {
        let va = TEST_VMA_BASE + off + 8 * i as u64;
        check!(peek(va) == 0, "a fresh page at +{:#x} is not zero", off);
        poke(va, 0xC0FF_EE00 + i as u64);
        let mapped = vmm::translate(va);
        check!(mapped.is_some_and(|(_, bits, huge)| bits & PTE_WRITABLE != 0 && bits & PTE_NX != 0 && !huge), "page at +{:#x} is mapped {:?}", off, mapped.map(|m| m.1));
    }
    check!(vmm::demand_frames() == demand0 + 3, "{} frames paged in for 3 touches", vmm::demand_frames() - demand0);
    let used = free0 as i64 - mm::free_frames() as i64;
    check!((3..=12).contains(&used), "3 touched pages of a sparse gigabyte cost {} frames", used);
    check!(touched.iter().enumerate().all(|(i, &off)| peek(TEST_VMA_BASE + off + 8 * i as u64) == 0xC0FF_EE00 + i as u64), "a paged-in page lost its value");
    check!(vmm::translate(TEST_VMA_BASE + PAGE).is_none(), "an untouched page is mapped");
    let guard = probe(TEST_VMA_BASE + LEN, None);
    check!(guard.is_some_and(|f| f.cr2 == TEST_VMA_BASE + LEN && f.error & 1 == 0), "the guard page was readable");
    check!(vmm::demand_frames() == demand0 + 3, "the guard page was given a frame");
    // Decommit: the frame goes back, the page is a zero page again.
    let freed = vmm::vma_decommit(TEST_VMA_BASE + LEN / 2, 2 << 20)?;
    check!(freed == 1 && vmm::demand_frames() == demand0 + 2, "decommit freed {} frames", freed);
    check!(peek(TEST_VMA_BASE + touched[1] + 8) == 0, "a decommitted page kept its contents");
    vmm::vma_release(TEST_VMA_BASE)?;
    vmm::vma_release(TEST_VMA_BASE + LEN)?;
    check!(vmm::demand_frames() == demand0, "{} demand frames left after release", vmm::demand_frames() - demand0);
    check!(probe(TEST_VMA_BASE, None).is_some() && vmm::vma_lookup(TEST_VMA_BASE).is_none(), "a released reservation still pages in");

    // (B) Demand-paged code: 4 KiB pages reached through either view, then one 2 MiB frame.
    let (probe_rx, _) = vmm::map_wx(false)?;
    vmm::unmap_wx(probe_rx)?;
    let code = (probe_rx + (4 << 20)).next_multiple_of(vmm::HUGE_SIZE);
    vmm::vma_reserve(code, 4 << 20, VmaKind::JitCode { rw_alias: true }, rx)?;
    emit(code + WX_ALIAS_DELTA, code, &CODE_ADD); // the write alias pages in
    check!(call(code, 19, 23) == 42, "demand-paged code returned {}", call(code, 19, 23));
    check!(unsafe { *((code + PAGE) as *const u8) } == 0, "a code page touched through its RX view is not zero");
    let views = (vmm::translate(code), vmm::translate(code + WX_ALIAS_DELTA));
    let (Some((rx_pa, rx_bits, _)), Some((rw_pa, rw_bits, _))) = views else {
        return Err(Reason::new(format_args!("a view of the demand-paged code page is missing")));
    };
    check!(rx_pa == rw_pa && rx_bits & (PTE_WRITABLE | PTE_NX) == 0 && rw_bits & PTE_WRITABLE != 0 && rw_bits & PTE_NX != 0, "views have bits {:#x} / {:#x}", rx_bits, rw_bits);
    check!(probe(code, Some(0xDEAD_BEEF)).is_some_and(|f| f.error & 0b11 == 0b11), "a write to demand-paged code went through");
    check!(vmm::demand_frames() == demand0 + 2, "{} frames for 2 code pages", vmm::demand_frames() - demand0);
    vmm::vma_retire(code)?;
    check!(vmm::translate(code).is_none() && vmm::translate(code + WX_ALIAS_DELTA).is_none(), "retired code is still mapped");
    check!(probe(code, None).is_some(), "retired code pages in again");
    check!(vmm::vma_reserve(code, 4 << 20, VmaKind::JitCode { rw_alias: true }, rx) == Err(HalError::AlreadyMapped), "retired addresses were handed out again");
    let huge = code + (8 << 20);
    vmm::vma_reserve(huge, vmm::HUGE_SIZE, VmaKind::JitCode { rw_alias: false }, rx.union(PageFlags::HUGE_2M))?;
    check!(probe(huge + WX_ALIAS_DELTA, None).is_some(), "the write alias paged in without rw_alias");
    check!(unsafe { *((huge + 0x12_3000) as *const u8) } == 0, "a 2 MiB code page is not zero");
    check!(vmm::translate(huge).is_some_and(|(_, _, is_huge)| is_huge) && vmm::demand_frames() == demand0 + 512, "no 2 MiB frame behind a HUGE_2M reservation");
    vmm::vma_release(huge)?;
    check!(vmm::demand_frames() == demand0, "{} demand frames left after the code tests", vmm::demand_frames() - demand0);
    heap::flush_local_cache();
    let kept = free0 as i64 - mm::free_frames() as i64;
    check!(kept == 0, "released ranges left the free frame count moved by {} (want 0: page tables go back with their ranges)", -kept);

    // (C) The heap above its former 8 MiB limit: address space at once, frames as touched.
    const BIG: usize = 16 << 20;
    let (large0, large_cap) = heap::large_stats();
    check!(large_cap >= 2 * BIG, "the large-block budget is {} bytes", large_cap);
    let layout = Layout::from_size_align(BIG, 4096).map_err(|_| Reason::new(format_args!("layout")))?;
    let free1 = mm::free_frames();
    let block = unsafe { alloc::alloc::alloc_zeroed(layout) };
    check!(!block.is_null() && block as u64 >= VA_HEAP_BASE, "a 16 MiB block came back as {:p}", block);
    check!(heap::large_stats().0 == large0 + BIG, "the block is charged {} bytes", heap::large_stats().0 - large0);
    for off in [0, BIG / 2, BIG - 8] {
        check!(peek(block as u64 + off as u64) == 0, "a zeroed block is not zero at +{:#x}", off);
        poke(block as u64 + off as u64, off as u64 + 1);
    }
    let used = free1 as i64 - mm::free_frames() as i64;
    check!((3..=12).contains(&used), "3 touched pages of a 16 MiB block cost {} frames", used);
    unsafe { alloc::alloc::dealloc(block, layout) };
    check!(heap::large_stats().0 == large0 && vmm::demand_frames() == demand0, "the block's memory did not come back");
    // Its addresses come back with the page tables they had: a touch costs its page alone.
    let free2 = mm::free_frames();
    let again = unsafe { alloc::alloc::alloc_zeroed(layout) };
    check!(again == block, "the freed 16 MiB block at {:p} was not handed out again ({:p})", block, again);
    for off in [0, BIG / 2, BIG - 8] {
        check!(peek(again as u64 + off as u64) == 0, "a recycled block is not zero at +{:#x}", off);
        poke(again as u64 + off as u64, 1);
    }
    let used = free2 as i64 - mm::free_frames() as i64;
    check!(used == 3, "3 touched pages of a recycled 16 MiB block cost {} frames, not 3 under the tables it kept", used);
    unsafe { alloc::alloc::dealloc(again, layout) };
    // A vector that grows from the slab classes through contiguous blocks into an arena.
    let mut v: Vec<u64> = Vec::new();
    for i in 0..300_000u64 {
        if v.try_reserve(1).is_err() {
            return Err(Reason::new(format_args!("a vector stopped growing at {} elements", i)));
        }
        v.push(i * 3);
    }
    check!(v.iter().enumerate().all(|(i, &x)| x == i as u64 * 3), "a growing vector lost elements");
    drop(v);
    heap::trim_warm();
    check!(heap::large_stats().0 == large0 && vmm::demand_frames() == demand0, "the vector's memory did not come back");

    // (D) A freed block's translations are gone on every core. 64 pages at a 2 MiB boundary
    // is the case a single INVLPG once stood for: every core reads the block (and so holds its
    // 64 translations), the block is freed and handed out again, and then each page must be
    // the new, zeroed one, here and on the other cores.
    const ARENA_BLOCK: usize = 256 << 10;
    const ARENA_PAGES: u64 = ARENA_BLOCK as u64 / PAGE;
    let layout = Layout::from_size_align(ARENA_BLOCK, 4096).map_err(|_| Reason::new(format_args!("layout")))?;
    // Blocks of this size are cut from their arena in order, so one in eight is 2 MiB-aligned.
    let mut held = [core::ptr::null_mut::<u8>(); 16];
    let mut block = core::ptr::null_mut::<u8>();
    for slot in held.iter_mut() {
        *slot = unsafe { alloc::alloc::alloc_zeroed(layout) };
        check!(!slot.is_null(), "no 256 KiB block");
        if *slot as u64 % vmm::HUGE_SIZE == 0 {
            block = *slot;
            break;
        }
    }
    for &other in held.iter().filter(|&&p| !p.is_null() && p != block) {
        unsafe { alloc::alloc::dealloc(other, layout) };
    }
    check!(!block.is_null(), "no 2 MiB-aligned 256 KiB block among 16");
    for page in 0..ARENA_PAGES {
        poke(block as u64 + page * PAGE, 0x57A1_E000_0000_0000 + page);
    }
    TLB_BLOCK.store(block as u64, Ordering::Release);
    check!(tlb_readers(0x57A1_E000_0000_0000)? == 0, "another core did not read the block's first contents");
    unsafe { alloc::alloc::dealloc(block, layout) };
    heap::trim_warm(); // a warm block keeps its frames: give them back, so its translations go
    let again = unsafe { alloc::alloc::alloc_zeroed(layout) };
    check!(again == block, "the freed block at {:p} was not handed out again ({:p})", block, again);
    let stale = (0..ARENA_PAGES).filter(|&page| peek(block as u64 + page * PAGE) != 0).count();
    check!(stale == 0, "{} of {} pages of a recycled block are not zero on the core that freed it", stale, ARENA_PAGES);
    for page in 0..ARENA_PAGES {
        poke(block as u64 + page * PAGE, 0x0F0E_5000_0000_0000 + page);
    }
    let stale = tlb_readers(0x0F0E_5000_0000_0000)?;
    check!(stale == 0, "{} page reads on other cores went to a recycled block's old frames", stale);
    unsafe { alloc::alloc::dealloc(block, layout) };
    heap::trim_warm();
    check!(heap::large_stats().0 == large0 && vmm::demand_frames() == demand0, "the recycled block's memory did not come back");

    // A mapping that comes and goes gets new addresses each time (the window's cursor only
    // moves up), and still costs nothing for good: its page tables go back with its frames.
    heap::flush_local_cache();
    let free_heap = mm::free_frames();
    const MAP_LEN: u64 = 4 << 20;
    let first = vmm::vma_reserve_anon(0, MAP_LEN, rw, false, false)?;
    poke(first, 1);
    poke(first + MAP_LEN - PAGE, 1);
    vmm::vma_unmap(first, MAP_LEN)?;
    let settled = mm::free_frames();
    let mut last = first;
    for round in 0..8 {
        let again = vmm::vma_reserve_anon(0, MAP_LEN, rw, false, false)?;
        check!(again != first && again > last, "round {}: a mapping freed at {:#x} came back at {:#x} (after {:#x})", round, first, again, last);
        last = again;
        poke(again, round);
        poke(again + MAP_LEN - PAGE, round);
        vmm::vma_unmap(again, MAP_LEN)?;
    }
    check!(mm::free_frames() == settled && vmm::demand_frames() == demand0, "eight rounds of one mapping changed the free frames by {}", mm::free_frames() as i64 - settled as i64);

    heap::flush_local_cache();
    let kept = free_heap as i64 - mm::free_frames() as i64;
    // Page tables go back with what they mapped; only the heap's arenas keep theirs, for the
    // blocks that come next.
    check!(kept == 0, "the mappings left the free frame count moved by {} (want 0: page tables go back with their ranges)", -kept);
    Ok(())
}

/// Fragment one anonymous run past the old table size, then restore it in reverse.
fn vmm_sparse_reservations_grow_and_merge(_bi: &BootInfo) -> TestResult {
    const RUNS: u64 = 4097;
    let len = (RUNS * 4 - 1) * PAGE;
    let rw = PageFlags::READ.union(PageFlags::WRITE);
    let demand = vmm::demand_frames();
    let base = vmm::vma_reserve_anon(0, len, rw, false, false)?;
    for i in 1..RUNS {
        vmm::vma_unmap(base + (4 * i - 1) * PAGE, PAGE)?;
    }
    let mid = base + (4 * (RUNS / 2) + 1) * PAGE;
    vmm::vma_protect(mid, PAGE, PageFlags::READ)?;
    check!(vmm::vma_lookup(mid).is_some_and(|v| v.len == PAGE && v.prot == PageFlags::READ), "missing read-only piece");
    vmm::vma_protect(mid, PAGE, rw)?;
    for i in (1..RUNS).rev() {
        let hole = base + (4 * i - 1) * PAGE;
        check!(vmm::vma_lookup(hole).is_none(), "hole {} is still mapped", i);
        vmm::vma_reserve_anon(hole, PAGE, rw, true, true)?;
    }
    check!(vmm::vma_lookup(mid).is_some_and(|v| v.base == base && v.len == len), "fragmented run did not coalesce");
    vmm::vma_unmap(base, len)?;
    check!(vmm::demand_frames() == demand, "a metadata change committed data");
    // The heap and the stacks' window are the kernel's, whatever operation names them.
    let heap = try_vec(4 << 20)?;
    for va in [heap.as_ptr() as u64, makepad_os_core::abi::VA_STACK_BASE] {
        let page = va & !(PAGE - 1);
        check!(vmm::vma_unmap(page, PAGE).is_err(), "unmapped the kernel's {:#x}", va);
        check!(vmm::vma_protect(page, PAGE, PageFlags::READ).is_err(), "protected the kernel's {:#x}", va);
        check!(vmm::vma_decommit_range(page, PAGE).is_err(), "decommitted the kernel's {:#x}", va);
        check!(vmm::vma_reserve_anon(page, PAGE, rw, true, false).is_err(), "mapped over the kernel's {:#x}", va);
    }
    Ok(())
}

/// A code range is held, read-only or executable by what its reservation says, and holding
/// takes no memory: a gigabyte of code addresses (more than this machine has frames for) is
/// held at once, written through its alias, released in pieces and held again.
fn vmm_vma_protect_wx_lazy_hold_commits_zero_frames(_bi: &BootInfo) -> TestResult {
    const LEN: u64 = 1 << 30;
    const CHUNK: u64 = 64 << 10;
    let rx = PageFlags::READ.union(PageFlags::EXEC);
    let code_kind = VmaKind::JitCode { rw_alias: true };
    let (probe_rx, _) = vmm::map_wx(false)?;
    vmm::unmap_wx(probe_rx)?;
    let base = (probe_rx + (32 << 20)).next_multiple_of(vmm::HUGE_SIZE);
    vmm::vma_reserve(base, LEN, code_kind, rx)?;
    let free0 = mm::free_frames();
    let demand0 = vmm::demand_frames();
    let whole = |prot: PageFlags| vmm::vma_lookup(base + LEN / 2) == Some(vmm::Vma { base, len: LEN, kind: code_kind, prot });

    // Held from end to end: no frame, no page table, one reservation.
    vmm::vma_protect_wx(base, LEN, CodeProt::None)?;
    check!(mm::free_frames() == free0 && vmm::demand_frames() == demand0, "holding 1 GiB of unwritten code took {} frames", free0 as i64 - mm::free_frames() as i64);
    check!(whole(PageFlags(0)), "the held range is {:?}", vmm::vma_lookup(base + LEN / 2));
    let chunk = base + (6 << 20);
    check!(probe(chunk, None).is_some_and(|f| f.cr2 == chunk && f.error & 1 == 0), "a held page was readable");
    check!(vmm::demand_frames() == demand0, "a touch of a held page took a frame");

    // Written through the alias while held: one frame, and the code view stays out of reach.
    emit(chunk + WX_ALIAS_DELTA, chunk, &CODE_ADD);
    check!(vmm::demand_frames() == demand0 + 1, "{} frames for one written page", vmm::demand_frames() - demand0);
    check!(vmm::translate(chunk).is_none() && vmm::translate(chunk + WX_ALIAS_DELTA).is_some(), "a page written while held shows in its code view");
    check!(probe(chunk, None).is_some(), "a page written while held was readable");

    // One chunk released: its code runs, its other pages come in as touched, the rest stays held.
    vmm::vma_protect_wx(chunk, CHUNK, CodeProt::ReadExec)?;
    check!(call(chunk, 19, 23) == 42, "released code returned {}", call(chunk, 19, 23));
    check!(vmm::vma_lookup(chunk) == Some(vmm::Vma { base: chunk, len: CHUNK, kind: code_kind, prot: rx }), "the released chunk is {:?}", vmm::vma_lookup(chunk));
    check!(vmm::vma_lookup(base).is_some_and(|v| v.base == base && v.len == chunk - base && v.prot == PageFlags(0)), "the range below the chunk is {:?}", vmm::vma_lookup(base));
    check!(probe(chunk + CHUNK, None).is_some() && probe(chunk - PAGE, None).is_some(), "a page beside the released chunk was readable");
    check!(probe(chunk + PAGE, Some(0xDEAD_BEEF)).is_some() && vmm::demand_frames() == demand0 + 1, "a write to an absent code page paged it in");
    check!(unsafe { *((chunk + PAGE) as *const u8) } == 0 && vmm::demand_frames() == demand0 + 2, "an absent page of released code did not page in");

    // Read-only: a page that is there loses execute, a page that comes later never has it.
    vmm::vma_protect_wx(chunk, 3 * PAGE, CodeProt::ReadOnly)?;
    check!(unsafe { *(chunk as *const u8) } == CODE_ADD[0] && unsafe { *((chunk + 2 * PAGE) as *const u8) } == 0, "read-only code is not readable");
    for page in [chunk, chunk + 2 * PAGE] {
        check!(vmm::translate(page).is_some_and(|(_, bits, _)| bits & PTE_NX != 0 && bits & PTE_WRITABLE == 0), "read-only code at {:#x} has the wrong bits", page);
    }
    check!(vmm::demand_frames() == demand0 + 3, "{} frames for three touched pages", vmm::demand_frames() - demand0);

    // Held again: the pages keep their frames and contents, and are out of reach.
    vmm::vma_protect_wx(chunk, CHUNK, CodeProt::None)?;
    check!(whole(PageFlags(0)), "holding the chunk again left {:?}", vmm::vma_lookup(chunk));
    check!(probe(chunk, None).is_some() && vmm::demand_frames() == demand0 + 3, "a page held again was readable, or gave up its frame");
    check!(unsafe { *((chunk + WX_ALIAS_DELTA) as *const u8) } == CODE_ADD[0], "a held page lost its contents");

    // A range that leaves the code reservation changes nothing.
    check!(vmm::vma_protect_wx(base + LEN - PAGE, 2 * PAGE, CodeProt::ReadExec) == Err(HalError::NotMapped), "a range beyond the reservation was accepted");
    check!(whole(PageFlags(0)), "a refused change cut the reservation: {:?}", vmm::vma_lookup(base + LEN - PAGE));

    // Released from end to end: one reservation again, and what was written runs.
    vmm::vma_protect_wx(base, LEN, CodeProt::ReadExec)?;
    check!(whole(rx), "the released range is {:?}", vmm::vma_lookup(base + LEN / 2));
    check!(call(chunk, 19, 23) == 42, "code returned {} after it was held", call(chunk, 19, 23));
    vmm::vma_release(base)?;
    check!(vmm::demand_frames() == demand0, "{} demand frames left after release", vmm::demand_frames() - demand0);
    // What may stay are the page tables of the two views of the one chunk that was touched.
    let kept = free0 as i64 - mm::free_frames() as i64;
    check!((0..=8).contains(&kept), "{} frames not returned", kept);
    Ok(())
}

/// Page tables go back with what they mapped, to the frame: a range used once and released
/// leaves the allocator exactly as it found it, for data, for both views of code and for
/// kernel stacks; a decommitted range keeps its tables for the pages that come next. And the input device is up with every event buffer handed out.
fn vmm_pt_reclamation_and_virtio_input_ok(bi: &BootInfo) -> TestResult {
    let rw = PageFlags::READ.union(PageFlags::WRITE);
    let rx = PageFlags::READ.union(PageFlags::EXEC);
    // Settle what earlier tests left to be collected, so every count below is this test's.
    sched::reap_zombies();
    heap::flush_local_cache();
    let free0 = mm::free_frames();
    let demand0 = vmm::demand_frames();
    let delta = || mm::free_frames() as i64 - free0 as i64;

    // (A) Three pages of a fresh 2 GiB range: two page tables under one directory, a third
    // under another, one directory pointer table above both. 3 frames and 6 tables.
    const BASE: u64 = TEST_VMA_BASE + (8 << 30);
    const LEN: u64 = 2 << 30;
    let pages = [BASE, BASE + (2 << 20), BASE + (1 << 30) + 5 * PAGE];
    vmm::vma_reserve(BASE, LEN, VmaKind::AnonRw, rw)?;
    check!(delta() == 0, "a reservation alone changed the free frames by {}", delta());
    for (i, &va) in pages.iter().enumerate() {
        poke(va, 0x7AB1_E000 + i as u64);
    }
    check!(delta() == -9, "3 pages under 3 PTs, 2 PDs and 1 PDPT took {} frames, not 9", -delta());
    // Decommit keeps the reservation and its 6 tables, and gives back the frames.
    let freed = vmm::vma_decommit(BASE, LEN)?;
    check!(freed == 3 && delta() == -6, "decommit freed {} frames and left the free frames off by {}, not the 6 tables", freed, delta());
    check!(vmm::translate(pages[0]).is_none() && peek(pages[0]) == 0 && peek(pages[2]) == 0, "a decommitted page is not a fresh zero page");
    check!(delta() == -8, "2 pages paged in again into the tables they had took {} frames, not 2", -delta() - 6);
    // One of two pages under the same directory goes: its frame goes, its table stays.
    poke(pages[1], 7);
    check!(delta() == -9, "a third page beside the first took {} frames in all", -delta());
    check!(vmm::vma_decommit(pages[1], PAGE)? == 1 && delta() == -8, "one page did not come back: off by {}", delta());
    check!(peek(pages[0]) == 0 && vmm::translate(pages[0]).is_some(), "the page beside a decommitted one was lost");
    // Releasing the range gives back its tables as well.
    vmm::vma_release(BASE)?;
    check!(delta() == 0 && vmm::demand_frames() == demand0, "a released range left the free frames off by {}", delta());

    // (B) Code: one frame behind two views, each with tables of its own, 1 TiB apart.
    let (probe_rx, _) = vmm::map_wx(false)?;
    vmm::unmap_wx(probe_rx)?;
    check!(delta() == 0, "a code page mapped and unmapped left the free frames off by {}", delta());
    let code = (probe_rx + (64 << 20)).next_multiple_of(1 << 30);
    vmm::vma_reserve(code, 4 << 20, VmaKind::JitCode { rw_alias: true }, rx)?;
    emit(code + WX_ALIAS_DELTA, code, &CODE_ADD);
    emit(code + WX_ALIAS_DELTA + (2 << 20), code + (2 << 20), &CODE_SUB);
    check!(call(code, 19, 23) == 42 && call(code + (2 << 20), 50, 8) == 42, "demand-paged code did not run");
    check!(delta() <= -6, "2 code pages in 2 tables per view took only {} frames", -delta());
    // Held code keeps its entries (not present, address kept): those are no empty tables.
    vmm::vma_protect_wx(code, 4 << 20, CodeProt::None)?;
    let held = delta();
    vmm::vma_protect_wx(code, 4 << 20, CodeProt::ReadExec)?;
    check!(delta() == held && call(code, 19, 23) == 42, "holding and releasing code changed the free frames by {}", delta() - held);
    vmm::vma_retire(code)?;
    check!(delta() == 0 && vmm::demand_frames() == demand0, "retired code left the free frames off by {}", delta());
    check!(probe(code, None).is_some(), "retired code pages in again");

    // (C) Kernel stacks: 40 of them come and go over more than one page table's worth of
    // addresses (the stack cursor only moves up), and every table goes back with its stack.
    for round in 0..40 {
        let Some(top) = vmm::alloc_kstack(64 << 10) else { return Err(Reason::new(format_args!("no kernel stack in round {}", round))) };
        poke(top - 8, round);
        vmm::free_kstack(top, 64 << 10);
        check!(delta() == 0, "round {}: a kernel stack left the free frames off by {}", round, delta());
    }

    // (D) The input device: there when the loader named one, idle, every buffer with the device.
    let listed = bi.virtio_device(VIRTIO_ID_INPUT).is_some();
    check!(virtio_input::is_up() == listed, "the input device is {} but the loader {}", if virtio_input::is_up() { "up" } else { "down" }, if listed { "named one" } else { "named none" });
    let mut events = [VirtioInputEvent::default(); 16];
    let taken = virtio_input::poll_events(&mut events);
    if listed {
        check!(virtio_input::buffers_out() == makepad_os_core::virtio::QUEUE_SIZE, "{} of 64 event buffers are with the device", virtio_input::buffers_out());
    } else {
        check!(taken == 0, "{} events from a device that is not there", taken);
    }
    check!(delta() == 0, "the input device's test changed the free frames by {}", delta());
    Ok(())
}

static TLB_BLOCK: AtomicU64 = AtomicU64::new(0);
static TLB_EXPECT: AtomicU64 = AtomicU64::new(0);
static TLB_MISMATCH: AtomicU32 = AtomicU32::new(0);

/// Reads the first word of each of the block's 64 pages on its own core and counts the pages
/// that do not hold `TLB_EXPECT + page`.
fn tlb_reader(_: usize) {
    let (block, expect) = (TLB_BLOCK.load(Ordering::Acquire), TLB_EXPECT.load(Ordering::Acquire));
    let wrong = (0..64u64).filter(|&page| peek(block + page * PAGE) != expect + page).count();
    TLB_MISMATCH.fetch_add(wrong as u32, Ordering::AcqRel);
}

/// Runs `tlb_reader` on every OsJit core but this one; returns the mismatches they counted.
fn tlb_readers(expect: u64) -> Result<u32, Reason> {
    TLB_EXPECT.store(expect, Ordering::Release);
    TLB_MISMATCH.store(0, Ordering::Release);
    let me = sched::current_core();
    for core in (0..percpu::cpu_count()).filter(|&c| c != me && cpu(c).online.load(Ordering::Acquire) && cpu(c).role() == CoreRole::OsJit) {
        let reader = sched::spawn(tlb_reader, 0, Some(core)).ok_or_else(|| Reason::new(format_args!("no thread on core {}", core)))?;
        reader.join();
    }
    Ok(TLB_MISMATCH.load(Ordering::Acquire))
}

// ---------------------------------------------------------------------------------------------
// 11. virtio_blk_store_write_ok / virtio_blk_store_kexec_persistence_ok
// ---------------------------------------------------------------------------------------------

const STORE_KEY: &[u8] = b"/test/epoch0";
const STORE_VALUE: &[u8] = b"written by epoch 0, read back by the next kernel\n";
const STORE_EXTENT_ID: u64 = 0x7E57_0000_0000_0001;
const STORE_EXTENT_LEN: usize = 2 << 20;

/// A byte stream no block-sized repetition or offset slip reproduces.
fn fill_pattern(buf: &mut [u8]) {
    let mut x = 0x2545_F491u32;
    for b in buf {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *b = (x >> 11) as u8;
    }
}

fn try_vec(len: usize) -> Result<Vec<u8>, Reason> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| Reason::new(format_args!("no memory for {} bytes", len)))?;
    v.resize(len, 0);
    Ok(v)
}

/// The key and the extent as they must read from the disk, bit for bit.
fn check_store_contents() -> TestResult {
    let mut value = [0u8; 64];
    let (len, extent) = store::with(|s| Ok((s.get_kv(STORE_KEY, &mut value)?, s.find_extent(STORE_EXTENT_ID)?)))?;
    check!(&value[..len] == STORE_VALUE, "the key holds {} bytes that differ from what was written", len);
    let Some(extent) = extent else {
        return Err(Reason::new(format_args!("the extent is gone")));
    };
    check!(extent.start_block % STORE_EXTENT_2M_BLOCKS == 0, "the extent starts at block {}, not on a 2 MiB boundary", extent.start_block);
    check!(extent.byte_len == STORE_EXTENT_LEN as u64 && extent.block_count == STORE_EXTENT_2M_BLOCKS && extent.align_2m == 1, "extent is {:?}", extent);
    let mut want = try_vec(STORE_EXTENT_LEN)?;
    fill_pattern(&mut want);
    let mut got = try_vec(STORE_EXTENT_LEN)?;
    store::with(|s| s.read_extent(&extent, 0, &mut got))?;
    let first_bad = got.iter().zip(&want).position(|(a, b)| a != b);
    check!(first_bad.is_none(), "the extent differs from byte {}", first_bad.unwrap_or(0));
    Ok(())
}

fn virtio_blk_store_write_ok(bi: &BootInfo) -> TestResult {
    check!(bi.boot_flags & BOOT_FLAG_KEXEC == 0, "the key written before the kexec is gone");
    match store::with(|_| Ok(())) {
        Ok(()) => {}
        // A blank disk: only a self-test build formats one.
        Err(HalError::NotFound) => store::format()?,
        Err(e) => return Err(e.into()),
    }
    let free0 = store::with(|s| Ok(s.free_blocks()))?;
    let mut data = try_vec(STORE_EXTENT_LEN)?;
    fill_pattern(&mut data);
    let extent: ExtentEntry = store::with(|s| {
        s.put_kv(STORE_KEY, STORE_VALUE)?;
        let extent = s.alloc_extent(STORE_EXTENT_ID, STORE_EXTENT_LEN as u64, true, EXTENT_KIND_JIT_CACHE)?;
        s.write_extent(&extent, 0, &data)?;
        s.flush()?;
        Ok(extent)
    })?;
    check!(extent.start_block % STORE_EXTENT_2M_BLOCKS == 0, "the extent starts at block {}", extent.start_block);
    let free1 = store::with(|s| Ok(s.free_blocks()))?;
    check!(free0 - free1 >= STORE_EXTENT_2M_BLOCKS + 1, "{} blocks used for a 2 MiB extent and a key", free0 - free1);
    check!(store::with(|s| s.alloc_extent(STORE_EXTENT_ID, 4096, false, EXTENT_KIND_JIT_CACHE)).err() == Some(HalError::AlreadyMapped), "a second extent with the same id was accepted");
    check_store_contents()
}

fn virtio_blk_store_persistence_ok(_bi: &BootInfo) -> TestResult {
    check_store_contents()
}

/// A device its driver gives up on climbs the reset ladder (`crate::drv::recovery`): its DMA
/// is quarantined and its line retired, a function reset returns both, and the disk reads back
/// the same under the new generation.
fn virtio_blk_reset_ladder_recovers_ok(_bi: &BootInfo) -> TestResult {
    use makepad_os_core::store::BlockDevice;
    let (mut before, mut after) = (alloc::vec![0u8; 2 * STORE_BLOCK_SIZE], alloc::vec![0u8; 2 * STORE_BLOCK_SIZE]);
    check!(VirtioBlk.read_blocks(0, &mut before).is_ok(), "the disk did not read before the reset");
    let recovered = virtio_blk::force_recovery();
    check!(recovered.is_some_and(|(old, new)| new > old), "the reset ladder did not bring the device back under a newer generation: {:?}", recovered);
    check!(VirtioBlk.read_blocks(0, &mut after).is_ok(), "the disk did not read after the reset");
    check!(before == after, "the disk read back differently after the reset");
    check_store_contents()
}

// ---------------------------------------------------------------------------------------------
// 12. virtio_net_arp_icmp_gateway_ok / virtio_net_udp_ping_pstore_and_commit_slot_ok
// ---------------------------------------------------------------------------------------------

/// How long the host gets to send its frames before the test gives up.
const HOST_WAIT_NS: u64 = 30_000_000_000;
const PATCH_PATH: &[u8] = b"test/kernel.elf";

fn sleep_ms(ms: u64) {
    static NEVER: AtomicU32 = AtomicU32::new(0);
    futex_wait(&NEVER, 0, Some(ms * 1_000_000));
}

fn wait_until(timeout_ns: u64, mut done: impl FnMut() -> bool) -> bool {
    let deadline = monotonic_ns() + timeout_ns;
    while !done() {
        if monotonic_ns() > deadline {
            return false;
        }
        sleep_ms(2);
    }
    true
}

fn virtio_net_arp_icmp_gateway_ok(_bi: &BootInfo) -> TestResult {
    let stats = &net_safe::STATS;
    let (arp0, echo0) = (stats.arp_replies.load(Ordering::Acquire), stats.echo_replies.load(Ordering::Acquire));
    check!(virtio_net::mac() == makepad_os_core::abi::NET_GUEST_MAC, "the device's MAC address is {:02x?}", virtio_net::mac());
    check!(net_safe::probe_gateway(), "the ARP request or the ping could not be sent");
    let answered = wait_until(2_000_000_000, || stats.arp_replies.load(Ordering::Acquire) > arp0 && stats.echo_replies.load(Ordering::Acquire) > echo0);
    check!(
        answered,
        "the gateway sent {} ARP replies and {} echo replies in 2 s",
        stats.arp_replies.load(Ordering::Acquire) - arp0,
        stats.echo_replies.load(Ordering::Acquire) - echo0
    );
    check!(virtio_net::TX_DROPPED.load(Ordering::Relaxed) == 0, "{} frames were dropped on send", virtio_net::TX_DROPPED.load(Ordering::Relaxed));
    Ok(())
}

fn virtio_net_udp_ping_pstore_and_commit_slot_ok(bi: &BootInfo) -> TestResult {
    let stats = &net_safe::STATS;
    // The loader booted the candidate slot on its last trial; nothing has confirmed it.
    let mut block = try_vec(STORE_BLOCK_SIZE)?;
    let Some(before) = read_boot_slot(&mut VirtioBlk, &mut block)? else {
        return Err(Reason::new(format_args!("a trial boot, and no boot-slot record on the disk")));
    };
    check!(bi.boot_slot == u32::from(SLOT_B), "booted slot {}", bi.boot_slot);
    check!(
        before.config.pending_slot == SLOT_B && before.config.active_slot != SLOT_B && before.config.pending_tries == 0 && before.config.flags & SLOT_FLAG_CONFIRMED == 0,
        "before the commit the record is {:?}",
        before.config
    );
    net_safe::attach_patch_consumer()?;
    kprintln!("[net-test] waiting for Ping, ReadPstore, a source patch and CommitSlot on UDP port {}", makepad_os_core::abi::NET_SAFE_UDP_PORT);

    // The source patch: the host pushes this kernel's own image, far above the 64 KiB static
    // buffer, so it arrives through the chunk stream and the demand-paged window.
    let image = unsafe { core::slice::from_raw_parts(phys_to_virt(bi.kernel_elf_phys), bi.kernel_elf_len as usize) };
    let mut buf = try_vec(image.len() + 4096)?;
    let Some(patch) = net_safe::take_patch(&mut buf, HOST_WAIT_NS) else {
        return Err(Reason::new(format_args!("no source patch arrived in {} s", HOST_WAIT_NS / 1_000_000_000)));
    };
    check!(patch.path == PATCH_PATH, "the patch names a path of {} bytes", patch.path.len());
    let first_bad = if patch.source.len() == image.len() { patch.source.iter().zip(image).position(|(a, b)| a != b) } else { Some(patch.source.len().min(image.len())) };
    check!(first_bad.is_none(), "the patch source ({} bytes) differs from the kernel image ({} bytes) at byte {}", patch.source.len(), image.len(), first_bad.unwrap_or(0));
    check!(net_safe::send_ack(&patch.peer, OtaStatus::Ok, patch.seq, patch.source.len() as u32), "the patch could not be acknowledged");

    let committed = wait_until(HOST_WAIT_NS, || stats.commits.load(Ordering::Acquire) != 0);
    let (pings, reads) = (stats.pings.load(Ordering::Acquire), stats.pstore_reads.load(Ordering::Acquire));
    check!(committed && pings != 0 && reads != 0, "the host sent {} Ping, {} ReadPstore, {} CommitSlot", pings, reads, stats.commits.load(Ordering::Acquire));
    let Some(after) = read_boot_slot(&mut VirtioBlk, &mut block)? else {
        return Err(Reason::new(format_args!("the boot-slot record is gone after the commit")));
    };
    check!(after.config.active_slot == SLOT_B && after.config.flags & SLOT_FLAG_CONFIRMED != 0, "after the commit the record is {:?}", after.config);
    check!(after.seq == before.seq + 1 && after.block != before.block, "the commit wrote copy {} (seq {}) over copy {} (seq {})", after.block, after.seq, before.block, before.seq);
    check!(vmm::translate(vmm::VA_SAFE_STREAM_BASE).is_none(), "the stream window kept its frames after the stream");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// dma_coherent_alloc_free_zero_leak_ok
// ---------------------------------------------------------------------------------------------

fn hard_rt_ipis() -> u64 {
    (0..percpu::cpu_count()).map(cpu).filter(|c| c.role() == CoreRole::HardRt).map(|c| c.ipi_received.load(Ordering::Relaxed)).sum()
}

/// Coherent DMA buffers of orders 0..=8 come zeroed and contiguous, at the cache mode asked
/// for, below 4 GiB when asked; and once each order has had its slot, rounds of allocating and
/// freeing them all leave the frame allocator exactly where it was, with no IPI to a Hard-RT
/// core on the way.
fn dma_coherent_alloc_free_zero_leak_ok(_bi: &BootInfo) -> TestResult {
    use makepad_os_core::pci::{DMA_FLAG_BELOW_4G, DMA_FLAG_CACHE_WC};
    const ORDERS: usize = 9;
    let flags_of = |order: usize| match order % 3 {
        0 => 0,
        1 => DMA_FLAG_CACHE_WC,
        _ => DMA_FLAG_BELOW_4G,
    };
    let round = |check: bool| -> TestResult {
        let mut held = [(0u64, 0u64); ORDERS];
        for (order, slot) in held.iter_mut().enumerate() {
            let bytes = (PAGE << order) as usize - 100; // not a whole number of pages
            let (va, dma) = mm::dma::alloc(bytes, flags_of(order))?;
            *slot = (va, dma);
            if !check {
                continue;
            }
            let len = PAGE << order;
            check!(va % len == 0, "order {} buffer at {:#x} is not aligned to its size", order, va);
            check!(flags_of(order) != DMA_FLAG_BELOW_4G || dma + len <= 4 << 30, "a below-4G buffer at {:#x}", dma);
            let words = unsafe { core::slice::from_raw_parts_mut(va as *mut u64, (len / 8) as usize) };
            check!(words.iter().all(|&w| w == 0), "order {} buffer is not zeroed", order);
            for (i, w) in words.iter_mut().enumerate() {
                *w = dma ^ i as u64;
            }
            for page in 0..(1u64 << order) {
                let (pa, bits, huge) = vmm::translate(va + page * PAGE).ok_or_else(|| Reason::new(format_args!("page {} of order {} unmapped", page, order)))?;
                check!(!huge && pa.0 == dma + page * PAGE, "order {} page {} maps {:#x}, not {:#x}", order, page, pa.0, dma + page * PAGE);
                let wc = bits & (PTE_PWT | PTE_PCD) == PTE_PWT;
                check!(wc == (flags_of(order) == DMA_FLAG_CACHE_WC), "order {} page {} has the wrong cache mode", order, page);
            }
            if flags_of(order) == DMA_FLAG_CACHE_WC {
                // A live WC buffer is read only through its own mapping (never the WB direct
                // map), after its write-combining buffers drained; contiguity is the per-page
                // translation above.
                sfence();
                check!(words.iter().enumerate().all(|(i, &w)| w == dma ^ i as u64), "order {} WC buffer does not read back what was written", order);
            } else {
                let direct = unsafe { core::slice::from_raw_parts(phys_to_virt(dma) as *const u64, (len / 8) as usize) };
                check!(direct.iter().enumerate().all(|(i, &w)| w == dma ^ i as u64), "order {} buffer is not one contiguous block", order);
            }
        }
        for (va, _) in held {
            mm::dma::free(va)?;
        }
        check!(mm::dma::free(held[0].0) == Err(HalError::NotFound), "a buffer was freed twice");
        Ok(())
    };
    const PAGE: u64 = mm::PAGE_SIZE;
    let live_before = mm::dma::live_count();
    round(false)?; // every order gets its slot and the slot its page tables
    let (frames, ipis) = (mm::free_frames(), hard_rt_ipis());
    for _ in 0..3 {
        round(true)?;
    }
    // A frame dirtied through a write-back buffer, freed, and handed out again write-combining
    // (order 0, one slot, one after the other): it reads back zero through the WC mapping, and
    // what is written there reads back after the drain.
    for _ in 0..4 {
        let (wb, _) = mm::dma::alloc(PAGE as usize, 0)?;
        unsafe { core::ptr::write_bytes(wb as *mut u8, 0xA5, PAGE as usize) };
        mm::dma::free(wb)?;
        let (wc, dma) = mm::dma::alloc(PAGE as usize, DMA_FLAG_CACHE_WC)?;
        let words = unsafe { core::slice::from_raw_parts_mut(wc as *mut u64, (PAGE / 8) as usize) };
        sfence();
        let zero = words.iter().all(|&w| w == 0);
        for (i, w) in words.iter_mut().enumerate() {
            *w = !dma ^ i as u64;
        }
        sfence();
        let kept = words.iter().enumerate().all(|(i, &w)| w == !dma ^ i as u64);
        mm::dma::free(wc)?;
        check!(zero, "a WC buffer after a dirty WB one did not read back zero");
        check!(kept, "a WC buffer did not keep what was written to it");
    }
    check!(mm::dma::live_count() == live_before, "{} DMA buffers still live, {} before", mm::dma::live_count(), live_before);
    let after = mm::free_frames();
    check!(after == frames, "three DMA rounds moved free_frames from {} to {}", frames, after);
    check!(hard_rt_ipis() == ipis, "the Hard-RT cores took {} IPIs during the DMA rounds", hard_rt_ipis() - ipis);
    check!(mm::dma::alloc((PAGE as usize) << 12, 0) == Err(HalError::InvalidArg), "a 16 MiB buffer is past one buddy block");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// pci_mmio_huge_and_msix_bounds_ok
// ---------------------------------------------------------------------------------------------

fn count_irq(_: u32) {}

/// Device windows of 2 MiB or more map with uncached 2 MiB pages, a smaller one with 4 KiB
/// pages, a misaligned one with a 4 KiB head, 2 MiB pages and a 4 KiB tail; an empty or
/// overflowing window is refused. MSI-X vectors and interrupt handles go back: 33
/// claim-and-release rounds (one more than there are vectors), claiming every free vector at
/// once, and 33 refused `enable_irq` calls of each kind leave exactly as many in use as before.
///
/// Runs after the DMA test: the page directory its 2 MiB window takes stays for good and would
/// move that test's free-frame counts.
fn pci_mmio_huge_and_msix_bounds_ok(_bi: &BootInfo) -> TestResult {
    // A physical range no RAM or device of these machines uses; it is mapped, never touched.
    const FAR: u64 = 0x7F_0000_0000;
    let va = vmm::map_mmio(FAR, 4 << 20, PageFlags::CACHE_UC)?;
    check!(va % vmm::HUGE_SIZE == 0, "a 2 MiB-aligned window landed at {:#x}", va);
    for half in [0, vmm::HUGE_SIZE] {
        let (pa, bits, huge) = vmm::translate(va + half + 0x1234).ok_or_else(|| Reason::new(format_args!("window page {:#x} is unmapped", half)))?;
        check!(huge && pa.0 == FAR + half + 0x1234, "window page {:#x}: huge {} pa {:#x}", half, huge, pa.0);
        check!(bits & (PTE_PCD | PTE_PWT) == PTE_PCD | PTE_PWT, "window page {:#x} is not uncached: {:#x}", half, bits);
    }
    let small = vmm::map_mmio(FAR + (8 << 20) + 0x10, 0x100, PageFlags::CACHE_UC)?;
    let small_map = vmm::translate(small);
    check!(small % PAGE == 0x10 && small_map.is_some_and(|(pa, bits, huge)| !huge && pa.0 == FAR + (8 << 20) + 0x10 && bits & (PTE_PCD | PTE_PWT) == PTE_PCD | PTE_PWT), "a small window maps {:?}", small_map);
    // A misaligned window: a 4 KiB head up to the 2 MiB boundary, one 2 MiB page, a 4 KiB tail.
    let odd_pa = FAR + (12 << 20) + 0x1000;
    let odd = vmm::map_mmio(odd_pa, 4 << 20, PageFlags::CACHE_UC)?;
    let mid = (FAR + (14 << 20)) - odd_pa;
    for (off, want_huge, what) in [(0u64, false, "head"), (mid - PAGE, false, "last head page"), (mid, true, "middle"), (mid + vmm::HUGE_SIZE - PAGE, true, "end of the middle"), ((4 << 20) - PAGE, false, "tail")] {
        let m = vmm::translate(odd + off);
        check!(
            m.is_some_and(|(pa, bits, huge)| huge == want_huge && pa.0 == odd_pa + off && bits & (PTE_PCD | PTE_PWT) == PTE_PCD | PTE_PWT),
            "misaligned window {} (+{:#x}) maps {:?}",
            what,
            off,
            m
        );
    }
    check!(vmm::translate(odd + (4 << 20)).is_none(), "the misaligned window runs past its tail");
    check!(vmm::map_mmio(FAR, 0, PageFlags::CACHE_UC) == Err(HalError::InvalidArg), "an empty MMIO window was mapped");
    check!(vmm::map_mmio(u64::MAX - 0x10, 0x100, PageFlags::CACHE_UC) == Err(HalError::InvalidArg), "an MMIO window past the end of the address space was mapped");
    check!(vmm::map_wc(FAR, 0) == Err(HalError::InvalidArg), "an empty WC window was mapped");
    check!(vmm::map_wc(u64::MAX - 0x10, 0x100) == Err(HalError::InvalidArg), "a WC window past the end of the address space was mapped");

    let (vectors0, handles0) = (idt::msix_vectors_in_use(), pci::irq_handles_in_use());
    for round in 0..=idt::MSIX_VECTORS {
        let vector = idt::register_msix(count_irq, round as u32).ok_or_else(|| Reason::new(format_args!("no MSI-X vector in round {}", round)))?;
        check!(idt::unregister_msix(vector), "round {}: vector {:#x} was not held", round, vector);
        check!(!idt::unregister_msix(vector), "round {}: vector {:#x} was released twice", round, vector);
        check!(pci::enable_irq(u32::MAX, 0) == Err(HalError::InvalidArg), "round {}: a function index past 0xFFFE was accepted", round);
        check!(pci::enable_irq(0xFFFE, 0) == Err(HalError::NotFound), "round {}: a missing function was accepted", round);
    }
    // Every free vector at once: each claim is a distinct vector, the next one is refused, and
    // releasing them all (in reverse) leaves no slot held, free or mid-release.
    let mut held = [0u8; idt::MSIX_VECTORS];
    let mut n = 0;
    while let Some(vector) = idt::register_msix(count_irq, 0x5EED_0000 | n as u32) {
        check!(n < idt::MSIX_VECTORS && !held[..n].contains(&vector), "MSI-X vector {:#x} handed out twice or past the table", vector);
        held[n] = vector;
        n += 1;
    }
    check!(n == idt::MSIX_VECTORS - vectors0, "{} vectors claimable with {} in use", n, vectors0);
    check!(idt::msix_vectors_in_use() == idt::MSIX_VECTORS, "all vectors claimed, {} counted", idt::msix_vectors_in_use());
    for &vector in held[..n].iter().rev() {
        check!(idt::unregister_msix(vector) && !idt::unregister_msix(vector), "vector {:#x}: release once, refuse twice", vector);
    }
    check!(!idt::unregister_msix(0) && !idt::unregister_msix(idt::VEC_MSIX_BASE + idt::MSIX_VECTORS as u8), "a vector outside the MSI-X range was released");
    check!(idt::msix_vectors_in_use() == vectors0, "MSI-X vectors in use went from {} to {}", vectors0, idt::msix_vectors_in_use());
    check!(pci::irq_handles_in_use() == handles0, "interrupt handles in use went from {} to {}", handles0, pci::irq_handles_in_use());
    Ok(())
}

// ---------------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------------
// The platform tests: each checks its pure logic on made-up hardware first (the same on every
// machine), then the machine it runs on.
// ---------------------------------------------------------------------------------------------

/// Executive one-shot timers fold into the tick's rearm: a deadline a few milliseconds out
/// fires near it, and one already past fires on the next tick.
fn executive_timer_one_shot_ok(_bi: &BootInfo) -> TestResult {
    use crate::executive::timer::{self, Event};
    let before = timer::stats();
    let due = monotonic_ns() + 3_000_000;
    check!(timer::arm(due, Event::Probe(1)).is_ok(), "no executive timer slot for a probe");
    check!(wait_until(100_000_000, || timer::probe_fired(1)), "a probe due in 3 ms did not fire within 100 ms");
    let seen = monotonic_ns();
    check!(timer::arm(seen.saturating_sub(1), Event::Probe(2)).is_ok(), "no executive timer slot for a past deadline");
    check!(wait_until(100_000_000, || timer::probe_fired(2)), "a past deadline did not fire on the next tick");
    let after = timer::stats();
    check!(after.expired >= before.expired + 2, "the executive counted {} expiries for two probes", after.expired - before.expired);
    kprintln!("[executive] probe seen {} us after its deadline; {} expired, max lateness {} us, {} late, {} clock regressions",
        seen.saturating_sub(due) / 1_000, after.expired, after.max_lateness_ns / 1_000, after.late_over_threshold, after.clock_regressions);
    Ok(())
}

fn time_sources_agree_within_1pct_ok(_bi: &BootInfo) -> TestResult {
    use crate::arch::x86_64::time::{self, Source};
    // The arithmetic every source goes through.
    check!(time::counter_delta(5, 9, 24) == 4 && time::counter_delta(0x00FF_FFF0, 0x10, 24) == 0x20 && time::counter_delta(0xFFFF_FFF0, 0x10, 32) == 0x20, "a counter that wrapped gives the wrong distance");
    check!(time::hpet_ticks_to_ns(100_000, 100_000_000) == 10_000_000 && time::hpet_ticks_to_ns(143_182, 69_841_279) == 10_000_014, "HPET ticks convert wrongly");
    check!(time::pm_ticks_to_ns(3_579_545) == 1_000_000_000 && time::pm_ticks_to_ns(35_795) == 9_999_874, "PM timer ticks convert wrongly");
    check!(time::khz_of(30_000_000, 10_000_000) == 3_000_000 && time::khz_of(47_999_808, 10_000_151) == 4_799_908, "the TSC rate of a window is wrong");
    check!(time::within_1pct(1_000_000, 1_010_000) && time::within_1pct(1_010_000, 1_000_000) && !time::within_1pct(1_000_000, 1_010_300) && !time::within_1pct(2_400_000, 3_000_000), "the 1 % rule is wrong");

    // This machine: every reference clock it has is asked again and must agree with the rate
    // the boot calibration kept.
    let (boot, primary) = (time::tsc_khz(), time::source());
    check!(primary != Source::None, "no reference clock answered at boot: the TSC rate is a guess");
    check!(!exact_machine() || primary == Source::Pit, "under makepad-kvm the PIT is the only reference clock, not {}", primary.name());
    let mut answered = 0;
    for source in [Source::Hpet, Source::Pit, Source::PmTimer] {
        // Up to five windows: one a hypervisor interrupted reads fast, an undisturbed one agrees.
        let mut seen = None;
        for _ in 0..5 {
            seen = time::remeasure_khz(source);
            if seen.is_none_or(|khz| time::within_1pct(boot, khz)) {
                break;
            }
        }
        let Some(khz) = seen else {
            check!(source != primary, "{} calibrated the TSC at boot and does not answer now", source.name());
            continue;
        };
        check!(time::within_1pct(boot, khz), "{} measures {} kHz, the boot calibration by {} kept {} kHz", source.name(), khz, primary.name(), boot);
        answered += 1;
    }
    check!(answered >= 1, "no reference clock answered");
    Ok(())
}

/// A 16550 that is absent (every port floats to 0xFF), stalled (its transmitter never
/// empties) or working, counting what is done to its ports.
struct FakeUart {
    floating: bool,
    lsr: core::cell::Cell<u8>,
    scratch: core::cell::Cell<u8>,
    /// The scratch register reads back what was written (a real UART) or always 0.
    scratch_holds: bool,
    reads: core::cell::Cell<u32>,
    writes: core::cell::Cell<u32>,
    sent: core::cell::Cell<u32>,
}

impl FakeUart {
    fn new(floating: bool, lsr: u8, scratch_holds: bool) -> Self {
        use core::cell::Cell;
        Self { floating, lsr: Cell::new(lsr), scratch: Cell::new(0), scratch_holds, reads: Cell::new(0), writes: Cell::new(0), sent: Cell::new(0) }
    }
    fn reset_counts(&self) {
        self.reads.set(0);
        self.writes.set(0);
        self.sent.set(0);
    }
}

impl crate::dev::serial::PortIo for FakeUart {
    fn read(&self, port: u16) -> u8 {
        self.reads.set(self.reads.get() + 1);
        match port & 7 {
            _ if self.floating => 0xFF,
            5 => self.lsr.get(),
            7 if self.scratch_holds => self.scratch.get(),
            _ => 0,
        }
    }
    fn write(&self, port: u16, value: u8) {
        self.writes.set(self.writes.get() + 1);
        match port & 7 {
            0 => self.sent.set(self.sent.get() + 1),
            7 => self.scratch.set(value),
            _ => {}
        }
    }
}

fn serial_absent_or_stalled_never_blocks_ok(_bi: &BootInfo) -> TestResult {
    use crate::dev::serial::{self, Uart, TX_SPIN_LIMIT};
    // No UART: found at init without one write, and never touched again.
    let absent = FakeUart::new(true, 0, false);
    let uart = Uart::new(0x3F8);
    check!(!uart.init(&absent) && !uart.present() && absent.writes.get() == 0, "a floating port was taken for a UART ({} writes)", absent.writes.get());
    absent.reset_counts();
    for _ in 0..10_000 {
        uart.put(&absent, b'x');
    }
    check!(!uart.has_rx_byte(&absent), "a floating port looks like received data");
    check!(absent.reads.get() == 0 && absent.writes.get() == 0 && uart.dropped() == 0, "an absent UART cost {} reads and {} writes", absent.reads.get(), absent.writes.get());
    // Something answers on the status port but keeps nothing in its scratch register: no UART.
    let impostor = FakeUart::new(false, 0x60, false);
    check!(!Uart::new(0x3F8).init(&impostor), "a port without a scratch register was taken for a UART");

    // A transmitter that never empties: one bounded wait, then one status read per byte.
    let stalled = FakeUart::new(false, 0x00, true);
    let uart = Uart::new(0x3F8);
    check!(uart.init(&stalled) && uart.present(), "a UART with a full transmitter was not found");
    stalled.reset_counts();
    uart.put(&stalled, b'a');
    check!(stalled.reads.get() == TX_SPIN_LIMIT && uart.tx_stalled() && uart.dropped() == 1 && stalled.sent.get() == 0, "the first stalled byte cost {} reads (limit {})", stalled.reads.get(), TX_SPIN_LIMIT);
    for _ in 0..1000 {
        uart.put(&stalled, b'b');
    }
    check!(stalled.reads.get() == TX_SPIN_LIMIT + 1000 && uart.dropped() == 1001 && stalled.sent.get() == 0, "1000 bytes into a stalled UART cost {} reads", stalled.reads.get() - TX_SPIN_LIMIT);
    // It drains again: bytes flow, nothing more is dropped, a line feed goes out as CR LF.
    stalled.lsr.set(0x21);
    uart.put_text(&stalled, b"ok\n");
    check!(!uart.tx_stalled() && stalled.sent.get() == 4 && uart.dropped() == 1001, "a drained UART sent {} of 4 bytes", stalled.sent.get());
    check!(uart.has_rx_byte(&stalled), "a received byte is not seen");

    // This machine: whatever its serial line is, a line of text returns promptly.
    let live = serial::uart();
    check!(!exact_machine() || (live.present() && !live.tx_stalled() && live.dropped() == 0), "the monitor's UART: present {} stalled {} dropped {}", live.present(), live.tx_stalled(), live.dropped());
    let t0 = monotonic_ns();
    kprintln!("[serial-test] one line of text of an ordinary length, to see how long the console holds its caller: {:#018x}", t0);
    let took_ms = (monotonic_ns() - t0) / 1_000_000;
    check!(took_ms < 250, "one console line took {} ms", took_ms);
    Ok(())
}

fn console_ring_wraps_and_fatal_reclaims_ok(_bi: &BootInfo) -> TestResult {
    use crate::dev::console::{self, Screen, TextRing};
    use crate::dev::font8x16::{GLYPH_HEIGHT, GLYPH_WIDTH};
    // The ring keeps the newest bytes, oldest first, across the wrap.
    let mut ring: TextRing<16> = TextRing::new();
    ring.push(b"0123456789");
    check!(ring.text() == (&b"0123456789"[..], &b""[..]) && ring.written() == 10, "a ring that has not wrapped reads wrongly");
    ring.push(b"abcdefghij");
    check!(ring.text() == (&b"456789abcdef"[..], &b"ghij"[..]) && ring.written() == 20, "a wrapped ring does not hold its newest 16 bytes in order");
    ring.push(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn");
    let (older, newer) = ring.text();
    let mut kept = [0u8; 16];
    kept[..older.len()].copy_from_slice(older);
    kept[older.len()..].copy_from_slice(newer);
    check!(&kept == b"YZabcdefghijklmn" && ring.written() == 60, "a push longer than the ring does not leave its tail");

    // The screen: 10 columns by 4 rows on a surface whose rows are longer than its width.
    const SENTINEL: u32 = 0xDEAD_BEEF;
    let (cols, rows, stride) = (10u32, 4u32, 96u32);
    let (width, height) = (cols * GLYPH_WIDTH as u32, rows * GLYPH_HEIGHT as u32);
    let mut pixels: Vec<u32> = Vec::new();
    pixels.try_reserve_exact((stride * height) as usize).map_err(|_| Reason::new(format_args!("no memory for the test surface")))?;
    pixels.resize((stride * height) as usize, SENTINEL);
    let fb = unsafe { Framebuffer::over(pixels.as_mut_ptr(), width, height, stride) };
    let (fg, black) = (fb.pack(208, 208, 208), fb.pack(0, 0, 0));
    // Pixels of colour `c` in text row `row`.
    let count = |row: u32, c: u32| (0..GLYPH_HEIGHT as u32).flat_map(|y| (0..width).map(move |x| (x, y))).filter(|&(x, y)| fb.read_pixel(x, row * GLYPH_HEIGHT as u32 + y) == Some(c & 0x00FF_FFFF)).count() as u32;
    let row_pixels = width * GLYPH_HEIGHT as u32;
    let mut screen = Screen::new(fb).ok_or_else(|| Reason::new(format_args!("a 10x4 surface was refused")))?;
    check!(screen.owned() && (screen.grid().cols, screen.grid().rows, screen.grid().cursor_row) == (cols, rows, 0), "a new screen has grid {:?}", screen.grid());
    check!(count(0, black) == row_pixels && count(1, black) == row_pixels - 2 * width, "a new screen is not cleared with its marker on row 1");
    screen.write(b"A\nB\nC\n");
    check!(screen.grid().cursor_row == 3 && count(1, fg) > 10 && count(2, fg) > 10, "three lines leave the cursor on row {}", screen.grid().cursor_row);
    check!(count(0, fg) == 0 && count(0, black) == row_pixels - 2 * width, "the row after the cursor's does not hold only the marker bar");
    // The last row: the cursor wraps to row 0, which is clear, and the bar moves to row 1.
    screen.write(b"D\n");
    check!(screen.grid().cursor_row == 0 && count(0, black) == row_pixels, "after the last row the cursor is on row {} and row 0 is not clear", screen.grid().cursor_row);
    check!(count(1, fg) == 0 && count(1, black) == row_pixels - 2 * width, "the wrap did not clear row 1 for the marker bar");
    check!(count(2, fg) > 10 && count(3, fg) > 10, "the wrap disturbed the rows above the marker");
    // A line longer than the screen is wide continues on the next rows; nothing is lost.
    screen.write(b"xxxxxxxxxxxxxxxxxxxxxxxxx");
    check!(screen.grid().cursor_row == 2 && count(0, fg) > 100 && count(1, fg) > 100 && count(2, fg) > 50, "a 25 character line on 10 columns ends on row {}", screen.grid().cursor_row);
    // Given away: black, and silent from then on.
    check!(screen.release() && !screen.owned() && !screen.release(), "the screen was not given away exactly once");
    screen.write(b"Z\nZ\n");
    check!((0..rows).all(|row| count(row, black) == row_pixels), "the console drew on a screen it gave away");
    // A panic takes it back, whatever is on it.
    screen.reclaim();
    screen.write(b"PANIC");
    check!(screen.owned() && screen.grid().cursor_row == 0 && count(0, fb.pack(255, 255, 255)) > 50 && count(0, black) == 0, "a reclaimed screen does not show the panic");
    drop(screen);
    let off_surface = (0..height).flat_map(|y| (width..stride).map(move |x| y * stride + x)).filter(|&i| pixels[i as usize] != SENTINEL).count();
    check!(off_surface == 0, "{} pixels beyond the surface's width were written", off_surface);

    // On larger firmware surfaces the coverage mask must preserve both partial
    // pixels and the padding at the right edge, even when the line wraps.
    let (width, height, stride) = (800, 640, 808);
    pixels.clear();
    pixels.resize((stride * height) as usize, SENTINEL);
    // SAFETY: pixels covers the entire stride and outlives the screen.
    let large = unsafe { Framebuffer::over(pixels.as_mut_ptr(), width, height, stride) };
    let mut screen = Screen::new(large).ok_or_else(|| Reason::new(format_args!("a large surface was refused")))?;
    screen.write(&[b'W'; 96]);
    check!(screen.grid().rows == 20 && screen.grid().cursor_row > 0, "native-size console did not wrap");
    drop(screen);
    check!(pixels[..32 * stride as usize].iter().any(|&p| p > black && p < fg), "missing antialiased glyph edges");
    check!(pixels.chunks_exact(stride as usize).all(|row| row[width as usize..].iter().all(|&p| p == SENTINEL)), "console wrote to row padding");

    // This machine's console: a line lands in the RAM ring whole.
    const MARK: &[u8] = b"[console-test] this line is looked for in the RAM ring";
    let before = console::ring_written();
    kprintln!("{}", core::str::from_utf8(MARK).unwrap_or(""));
    let found = console::with_ring(|older, newer| {
        // The newest 4 KiB: other threads may have printed since.
        let mut tail = [0u8; 4096];
        let total = older.len() + newer.len();
        let take = total.min(tail.len());
        for (i, byte) in tail[..take].iter_mut().enumerate() {
            let at = total - take + i;
            *byte = if at < older.len() { older[at] } else { newer[at - older.len()] };
        }
        tail[..take].windows(MARK.len()).any(|w| w == MARK)
    });
    check!(console::ring_written() > before + MARK.len() as u64 && found, "a printed line is not in the RAM ring ({} bytes written)", console::ring_written() - before);
    Ok(())
}

fn console_write_max_irq_off_latency_ok(_: &BootInfo) -> TestResult {
    use crate::arch::x86_64::{rflags, RFLAGS_IF};
    use crate::dev::console;
    use core::cell::Cell;
    struct Burst(Cell<bool>);
    impl fmt::Display for Burst {
        fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            for _ in 0..64 {
                self.0.set(self.0.get() && rflags() & RFLAGS_IF != 0);
                out.write_str("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")?;
            }
            Ok(())
        }
    }
    let burst = Burst(Cell::new(rflags() & RFLAGS_IF != 0));
    let longest = console::measure_print_irq_off_ns(|| kprintln!("{}", burst));
    check!(burst.0.get() && rflags() & RFLAGS_IF != 0, "console formatting masked interrupts");
    check!(longest != 0 && longest < 50_000, "console IRQ-off interval {} ns", longest);
    Ok(())
}

fn console_fatal_write_without_begin_preserves_live_cores_ok(_: &BootInfo) -> TestResult {
    use crate::dev::console;
    const LOCAL: &str = "[core-local watchdog record]";
    const LIVE: &str = "[normal console after local stop]";
    console::fatal_write(LOCAL, false);
    check!(!console::fatal_active(), "a core-local record claimed the terminal console");
    kprintln!("{}", LIVE);
    let found = console::with_ring(|older, newer| {
        let contains = |needle: &[u8]| (0..(older.len() + newer.len()).saturating_sub(needle.len()) + 1).any(|start| {
            (0..needle.len()).all(|i| {
                let at = start + i;
                let b = if at < older.len() { older.get(at) } else { newer.get(at - older.len()) };
                b == Some(&needle[i])
            })
        });
        contains(LOCAL.as_bytes()) && contains(LIVE.as_bytes())
    });
    check!(found && !console::fatal_active(), "missing core-local record or subsequent live output");
    Ok(())
}

/// Free-list nodes of a made-up machine, kept by frame number.
struct SparseNodes(core::cell::RefCell<alloc::collections::BTreeMap<usize, makepad_os_core::buddy::BuddyNode>>);

impl makepad_os_core::buddy::PhysNodeAccess for SparseNodes {
    unsafe fn read_node(&self, pfn: usize, _page_size: usize) -> makepad_os_core::buddy::BuddyNode {
        *self.0.borrow().get(&pfn).expect("a free block's node was never written")
    }
    unsafe fn write_node(&self, pfn: usize, _page_size: usize, node: makepad_os_core::buddy::BuddyNode) {
        self.0.borrow_mut().insert(pfn, node);
    }
    unsafe fn zero_frames(&self, _pfn: usize, _count: usize, _page_size: usize) {}
}

fn mm_alloc_above_4g_and_dma_below_4g_ok(bi: &BootInfo) -> TestResult {
    use makepad_os_core::abi::{PhysMemKind, PhysMemRegion, VA_HHDM_BASE};
    use makepad_os_core::buddy::BuddyAllocator;
    use makepad_os_core::pci::DMA_FLAG_BELOW_4G;
    const FOUR_GIB: u64 = 4 << 30;
    // A made-up machine with 16 MiB below 4 GiB and 16 MiB right above it: the allocator
    // hands out whole 64-bit addresses above the line and honours a limit below it.
    let high_end = FOUR_GIB + (16 << 20);
    let mut frame_state = try_vec((high_end / PAGE) as usize)?;
    let nodes = SparseNodes(core::cell::RefCell::new(alloc::collections::BTreeMap::new()));
    let regions = [
        PhysMemRegion { base: 16 << 20, len: 16 << 20, kind: PhysMemKind::Usable as u32, _pad: 0 },
        PhysMemRegion { base: FOUR_GIB, len: 16 << 20, kind: PhysMemKind::Usable as u32, _pad: 0 },
    ];
    let mut buddy: BuddyAllocator<4096, { mm::MAX_ORDER }> = BuddyAllocator::new(&mut frame_state, 1 << 20);
    check!(buddy.seed_usable_regions(&nodes, &regions, &[]) == 2 * 4096, "the made-up machine seeded {} frames", buddy.free_frames());
    let (mut low, mut high) = (0, 0);
    let mut blocks = [PhysAddr(0); 4];
    for slot in &mut blocks {
        let pa = buddy.alloc_order(&nodes, 11).ok_or_else(|| Reason::new(format_args!("the made-up machine ran out after {} blocks", low + high)))?;
        check!(pa.0 % (8 << 20) == 0 && ((16 << 20..32 << 20).contains(&pa.0) || (FOUR_GIB..high_end).contains(&pa.0)), "a block at {:#x} is in no region", pa.0);
        if pa.0 >= FOUR_GIB {
            high += 1;
        } else {
            low += 1;
        }
        *slot = pa;
    }
    check!((low, high) == (2, 2) && buddy.free_frames() == 0, "{} blocks below and {} above 4 GiB", low, high);
    check!(buddy.alloc_order_below(&nodes, 0, FOUR_GIB).is_none(), "an allocation succeeded with no memory left");
    // Only memory above the line is free: a device that addresses 32 bits gets nothing.
    for &pa in blocks.iter().filter(|pa| pa.0 >= FOUR_GIB) {
        buddy.free_order(&nodes, pa, 11)?;
    }
    check!(buddy.alloc_order_below(&nodes, 0, FOUR_GIB).is_none(), "memory above 4 GiB was handed out as below it");
    let above = buddy.alloc_order(&nodes, 0).ok_or_else(|| Reason::new(format_args!("no frame above 4 GiB")))?;
    check!(above.0 >= FOUR_GIB && above.0 < high_end, "a frame above 4 GiB came back as {:#x}", above.0);
    buddy.free_order(&nodes, blocks[if blocks[0].0 < FOUR_GIB { 0 } else { 2 }], 11)?;
    let below = buddy.alloc_order_below(&nodes, 3, FOUR_GIB).ok_or_else(|| Reason::new(format_args!("no block below 4 GiB")))?;
    check!(below.0 + (PAGE << 3) <= FOUR_GIB, "a below-4G block ends at {:#x}", below.0 + (PAGE << 3));
    check!(phys_to_virt(0x12_3456_7000) as u64 == VA_HHDM_BASE + 0x12_3456_7000, "the direct map truncates a physical address");

    // This machine: a device buffer asked for below 4 GiB is there, whatever RAM there is.
    let free0 = mm::free_frames();
    let (va, bus) = mm::dma::alloc(3 * PAGE as usize, DMA_FLAG_BELOW_4G)?;
    let mapped = vmm::translate(va);
    check!(bus + 4 * PAGE <= FOUR_GIB && mapped.is_some_and(|(pa, _, _)| pa.0 == bus), "a below-4G device buffer is at bus {:#x}, mapped {:?}", bus, mapped.map(|m| m.0 .0));
    mm::dma::free(va)?;
    let low_frame = mm::alloc_order_below(0, FOUR_GIB).ok_or_else(|| Reason::new(format_args!("no frame below 4 GiB")))?;
    check!(low_frame.0 + PAGE <= FOUR_GIB, "a frame asked for below 4 GiB is at {:#x}", low_frame.0);
    mm::free_order(low_frame, 0)?;

    // RAM above 4 GiB, when this machine has some: the allocator reaches it, the direct map
    // maps it, and it holds what is written to it.
    let ram_above = mm::memory_map(bi).iter().any(|r| r.kind == PhysMemKind::Usable as u32 && r.base.saturating_add(r.len) > FOUR_GIB + (64 << 20));
    let phys_bits = crate::arch::x86_64::phys_addr_bits();
    check!(mm::hhdm_limit() <= 1 << phys_bits.clamp(32, 52), "the direct map ends at {:#x}, beyond the {} bits this CPU addresses", mm::hhdm_limit(), phys_bits);
    if ram_above {
        let mut held: Vec<PhysAddr> = Vec::new();
        let mut high_block = None;
        while held.len() < 1024 && held.try_reserve(1).is_ok() {
            let Some(pa) = mm::alloc_order(11) else { break };
            held.push(pa);
            if pa.0 >= FOUR_GIB {
                high_block = Some(pa);
                break;
            }
        }
        let mut verdict = Ok(());
        match high_block {
            None => verdict = Err(Reason::new(format_args!("the map lists RAM above 4 GiB but {} blocks of 8 MiB all came from below it", held.len()))),
            Some(pa) => {
                let hva = phys_to_virt(pa.0) as u64;
                poke(hva, 0xA5A5_0000_0000_0000 | pa.0);
                poke(hva + (8 << 20) - 8, !pa.0);
                let mapped = vmm::translate(hva);
                if !(mapped.is_some_and(|(got, _, _)| got.0 == pa.0) && peek(hva) == 0xA5A5_0000_0000_0000 | pa.0 && peek(hva + (8 << 20) - 8) == !pa.0) {
                    verdict = Err(Reason::new(format_args!("RAM at {:#x} is not reachable through the direct map", pa.0)));
                } else {
                    kprintln!("[mm-test] RAM above 4 GiB: an 8 MiB block at {:#x} holds its pattern through the direct map", pa.0);
                }
            }
        }
        for pa in held {
            mm::free_order(pa, 11)?;
        }
        verdict?;
    }
    check!(mm::free_frames() == free0, "{} frames not returned", free0 as i64 - mm::free_frames() as i64);
    Ok(())
}

/// One function's first 64 configuration bytes, with BARs that answer sizing like real ones.
struct FakeFunction {
    regs: core::cell::RefCell<[u32; 16]>,
    bar_masks: [u32; 6],
}

impl FakeFunction {
    fn new(id: u32, class: u32, header_type: u8) -> Self {
        let mut regs = [0u32; 16];
        regs[0] = id;
        regs[2] = class;
        regs[3] = u32::from(header_type) << 16;
        Self { regs: core::cell::RefCell::new(regs), bar_masks: [0; 6] }
    }

    /// A bridge to buses `secondary..=subordinate` passing down `[mem.0, mem.1)` and the
    /// 64-bit prefetchable `[pref.0, pref.1)`, all in MiB.
    fn bridge(primary: u8, secondary: u8, subordinate: u8, mem: (u32, u32), pref: (u64, u64)) -> Self {
        let f = Self::new(0x0001_1D6B, 0x0604_0000, 1);
        {
            let mut regs = f.regs.borrow_mut();
            regs[6] = u32::from(primary) | u32::from(secondary) << 8 | u32::from(subordinate) << 16;
            regs[8] = (mem.0 << 4) | ((mem.1 - 1) << 4) << 16;
            regs[9] = ((pref.0 as u32 & 0xFFF) << 4 | 1) | (((pref.1 - 1) as u32 & 0xFFF) << 4 | 1) << 16;
            regs[10] = (pref.0 >> 12) as u32;
            regs[11] = ((pref.1 - 1) >> 12) as u32;
        }
        f
    }
}

impl makepad_os_core::pci::ConfigAccess for FakeFunction {
    fn read32(&self, offset: u16) -> u32 {
        self.regs.borrow().get(offset as usize / 4).copied().unwrap_or(0)
    }
    fn write32(&self, offset: u16, value: u32) {
        let i = offset as usize / 4;
        let mut regs = self.regs.borrow_mut();
        if (4..10).contains(&i) && self.bar_masks.iter().any(|&m| m != 0) {
            let mask = self.bar_masks[i - 4];
            let low = regs[i] & !mask & 0xF;
            regs[i] = (value & mask) | if mask & 0xF == 0 { low } else { 0 };
        } else if let Some(reg) = regs.get_mut(i) {
            *reg = value;
        }
    }
}

fn pci_bridge_walk_parent_windows_and_bar64_ok(_bi: &BootInfo) -> TestResult {
    use makepad_os_core::pci::{describe, mark_unassigned_bars, read_bridge, walk_buses, PciAddr, PciBridge, PciDeviceDesc, PciWindow, PCI_BAR_64BIT, PCI_BAR_IO, PCI_BAR_UNASSIGNED};
    // A made-up machine, three bridges deep: a root port on bus 0, a switch's upstream port
    // on bus 1, a downstream port on bus 2 and behind it an SSD with a 64-bit BAR at 64 GiB,
    // a BAR inside the memory window, one outside every window and one with no address.
    let windows = ((0xD00, 0xD10), (0x1_0000, 0x1_0100));
    let mut ssd = FakeFunction::new(0x0020_1D6B, 0x0108_0200, 0);
    ssd.bar_masks = [0xFFFF_C000, 0xFFFF_FFFF, 0xFFFF_0000, 0xFFFF_0000, 0xFFFF_0000, 0];
    {
        let mut regs = ssd.regs.borrow_mut();
        regs[4] = 0x0000_0004; // 64-bit, low half
        regs[5] = 0x0000_0010; // high half: 64 GiB
        regs[6] = 0xD000_0000;
        regs[7] = 0xE000_0000;
    }
    let machine = [
        ((0u8, 0u8, 0u8), FakeFunction::new(0x0000_1D6B, 0x0600_0000, 0)),
        ((0, 1, 0), FakeFunction::bridge(0, 1, 3, windows.0, windows.1)),
        ((1, 0, 0), FakeFunction::bridge(1, 2, 3, windows.0, windows.1)),
        ((2, 0, 0), FakeFunction::bridge(2, 3, 3, windows.0, windows.1)),
        ((2, 1, 0), FakeFunction::bridge(2, 1, 1, windows.0, windows.1)), // points back up: never followed
        ((3, 0, 0), ssd),
        ((7, 0, 0), FakeFunction::new(0x0099_1D6B, 0x0200_0000, 0)), // on a bus no bridge leads to
    ];
    let absent = FakeFunction::new(0xFFFF_FFFF, 0, 0);
    let cfg_of = |bus: u8, dev: u8, func: u8| Some(machine.iter().find(|(at, _)| *at == (bus, dev, func)).map_or(&absent, |(_, f)| f));
    let mut found: Vec<(PciAddr, Option<usize>, PciDeviceDesc, Option<PciBridge>)> = Vec::new();
    let visited = walk_buses(0, 0xFF, cfg_of, |addr, cfg, parent| {
        found.push((addr, parent, describe(cfg, addr), read_bridge(cfg)));
        found.len() - 1
    });
    let at = |bus: u8, dev: u8| found.iter().position(|f| (f.0.bus, f.0.dev) == (bus, dev));
    check!(visited == 6 && found.len() == 6 && at(7, 0).is_none(), "the walk found {} functions, expected the 6 a bridge leads to", visited);
    for (child, parent) in [((0, 1), None), ((1, 0), Some((0, 1))), ((2, 0), Some((1, 0))), ((2, 1), Some((1, 0))), ((3, 0), Some((2, 0)))] {
        let (Some(c), want) = (at(child.0, child.1), parent.map(|p| at(p.0, p.1))) else { return Err(Reason::new(format_args!("function {:?} was not found", child))) };
        check!(found[c].1 == want.flatten(), "function {:?} has parent {:?}", child, found[c].1);
    }
    let (Some(port), Some(dev)) = (at(2, 0), at(3, 0)) else { return Err(Reason::new(format_args!("the port or the SSD is missing"))) };
    let bridge = found[port].3.ok_or_else(|| Reason::new(format_args!("a type 1 header was not read as a bridge")))?;
    check!((bridge.secondary, bridge.subordinate) == (3, 3) && bridge.mem == PciWindow { base: 0xD00 << 20, end: 0xD10 << 20 }, "the port passes down {:?}", bridge);
    check!(bridge.pref == PciWindow { base: 0x1_0000 << 20, end: 0x1_0100 << 20 }, "a 64-bit prefetchable window reads as {:?}", bridge.pref);
    check!(found[port].2.bars.iter().all(|b| b.size == 0) && found[0].3.is_none(), "a bridge's BARs were sized, or a host bridge read as one");
    let mut desc = found[dev].2;
    let flagged = mark_unassigned_bars(&mut desc, Some(&bridge));
    let bars = desc.bars;
    check!((bars[0].phys, bars[0].size, bars[0].flags) == (0x10_0000_0000, 0x4000, PCI_BAR_64BIT), "the 64-bit BAR reads {:#x}+{:#x} flags {:#x}", bars[0].phys, bars[0].size, bars[0].flags);
    check!((bars[2].phys, bars[2].flags & PCI_BAR_UNASSIGNED) == (0xD000_0000, 0), "a BAR inside its bridge's window was flagged");
    check!(flagged == 2 && bars[3].flags & PCI_BAR_UNASSIGNED != 0 && bars[4].flags & PCI_BAR_UNASSIGNED != 0 && bars[4].phys == 0, "{} BARs flagged; outside-window {:#x}, no-address {:#x}", flagged, bars[3].flags, bars[4].flags);

    // This machine: every function behind a bridge sits on a bus that bridge leads to, and
    // each memory BAR is either inside what the bridge passes down or flagged and unmappable.
    for index in 0..pci::count() {
        let d = pci::info(index)?;
        let above = pci::parent(index);
        if let Some((parent, bridge)) = above {
            check!(parent < index && (bridge.secondary..=bridge.subordinate).contains(&d.addr.bus), "function {} on bus {} sits behind function {} (buses {}..={})", index, d.addr.bus, parent, bridge.secondary, bridge.subordinate);
        }
        for (i, bar) in d.bars.iter().enumerate().filter(|(_, b)| b.size != 0 && b.flags & PCI_BAR_IO == 0) {
            let reachable = bar.phys != 0 && above.is_none_or(|(_, b)| b.mem.holds(bar.phys, bar.size) || b.pref.holds(bar.phys, bar.size));
            check!(reachable == (bar.flags & PCI_BAR_UNASSIGNED == 0), "function {} BAR {} at {:#x}+{:#x} has flags {:#x}", index, i, bar.phys, bar.size, bar.flags);
            check!(bar.flags & PCI_BAR_64BIT != 0 || bar.phys + bar.size <= 4 << 30, "function {} BAR {} is 32-bit and ends at {:#x}", index, i, bar.phys + bar.size);
            if !reachable {
                check!(pci::map_bar(index, i as u8, false) == Err(HalError::InvalidArg), "function {} BAR {} has no usable address and was mapped", index, i);
            }
        }
    }
    Ok(())
}

fn smp_rt_sibling_parked_ok(bi: &BootInfo) -> TestResult {
    use crate::arch::x86_64::smp;
    use makepad_os_core::rt::{plan_boot_cores, select_rt_cores};
    // A made-up 8-core, 16-thread CPU in the two orders firmware lists such CPUs in.
    let adjacent: [u32; 16] = core::array::from_fn(|i| i as u32); // 0 1 | 2 3 | ... | 14 15
    let split: [u32; 16] = core::array::from_fn(|i| if i < 8 { 2 * i as u32 } else { 2 * (i as u32 - 8) + 1 }); // 0 2 .. 14, 1 3 .. 15
    for (name, order) in [("adjacent", &adjacent), ("split", &split)] {
        // Every CPU starts; a ParkSibling thread takes the last core and parks its sibling.
        let plan = plan_boot_cores(0, order.iter().copied(), 1, false);
        check!(plan.count == 16 && plan.disabled_count == 0 && plan.dropped == 0, "{} order: {} cores, {} left down", name, plan.count, plan.disabled_count);
        let mut topo = [CpuTopoEntry::default(); MAX_CPUS];
        for core in 0..plan.count {
            topo[core] = CpuTopoEntry { core_id: core as u32, phys_core_id: plan.phys[core], apic_id: plan.apic[core], smt_idx: plan.smt_idx[core], core_class: 0, state: 0, online: 1 };
        }
        let sel = select_rt_cores(&topo[..16], &RtThreadConfig::new(SmtPolicy::ParkSibling), false).map_err(|e| Reason::new(format_args!("{} order: {:?}", name, e)))?;
        let rt_apic = plan.apic[sel.primary as usize];
        check!(sel.primary == 15 && sel.parked().len() == 1 && plan.apic[sel.parked()[0] as usize] == rt_apic ^ 1, "{} order: RT core {} (apic {}) parks {:?}", name, sel.primary, rt_apic, sel.parked());
        // SMT off: the first thread of each physical core, the others left down.
        let plan = plan_boot_cores(0, order.iter().copied(), 1, true);
        check!(plan.count == 8 && plan.disabled_count == 8 && plan.disabled[..8].iter().all(|&(_, apic)| apic % 2 == 1), "{} order, SMT off: {} cores, {} left down", name, plan.count, plan.disabled_count);
    }
    // One thread per core: nobody is left down, even with SMT off.
    let plan = plan_boot_cores(0, adjacent.iter().copied(), 0, true);
    check!(plan.count == 16 && plan.disabled_count == 0, "without SMT {} cores and {} left down", plan.count, plan.disabled_count);
    // The boot core is whichever CPU the firmware started on.
    let plan = plan_boot_cores(4, adjacent.iter().copied(), 1, false);
    check!(plan.apic[0] == 4 && plan.count == 16 && plan.apic[..16].iter().filter(|&&a| a == 4).count() == 1, "a boot core that is not first is planned wrongly");
    // More CPUs than the kernel runs: the table fills.
    let plan = plan_boot_cores(0, 0..70u32, 0, false);
    check!(plan.count == MAX_CPUS && plan.dropped == 70 - MAX_CPUS, "70 CPUs plan as {} cores, {} dropped", plan.count, plan.dropped);

    // This machine: every core OsJit; CPUs are left down only with SMT off, and only on a
    // machine with SMT.
    let (n, down, shift) = (percpu::cpu_count(), smp::parked_count(), smp::smt_shift());
    check!(shift != 0 || down == 0, "{} CPUs left down on a machine without SMT", down);
    check!(bi.boot_flags & BOOT_FLAG_DISABLE_SMT != 0 || down == 0, "{} CPUs left down without smt=off", down);
    check!(!exact_machine() || n + down == 4, "{} cores and {} left down, expected 4 CPUs", n, down);
    check!(all_osjit(), "a core is not OsJit");
    Ok(())
}

/// An IOMMU's control register: it obeys, or keeps its enable bit whatever is written.
struct FakeIommu {
    control: core::cell::Cell<u32>,
    sticky: bool,
    writes: core::cell::Cell<u32>,
}

impl makepad_os_core::drv::Mmio for FakeIommu {
    fn r8(&self, off: u32) -> u8 {
        self.r32(off) as u8
    }
    fn r16(&self, off: u32) -> u16 {
        self.r32(off) as u16
    }
    fn r32(&self, off: u32) -> u32 {
        if off == crate::arch::x86_64::iommu::IOMMU_CONTROL {
            self.control.get()
        } else {
            0
        }
    }
    fn w8(&self, _off: u32, _v: u8) {}
    fn w16(&self, _off: u32, _v: u16) {}
    fn w32(&self, off: u32, v: u32) {
        self.writes.set(self.writes.get() + 1);
        if off == crate::arch::x86_64::iommu::IOMMU_CONTROL {
            self.control.set(if self.sticky { v | (self.control.get() & 1) } else { v });
        }
    }
}

fn iommu_translation_off_ok(_bi: &BootInfo) -> TestResult {
    use crate::arch::x86_64::iommu::{translation_off, Translation, IOMMU_CONTROL_ENABLE};
    use core::cell::Cell;
    let iommu = |control: u32, sticky: bool| FakeIommu { control: Cell::new(control), sticky, writes: Cell::new(0) };
    let off = iommu(0x0000_1234, false);
    check!(translation_off(&off) == Translation::WasOff && off.writes.get() == 0 && off.control.get() == 0x1234, "an IOMMU that is off was written");
    let on = iommu(0x0000_1235, false);
    check!(translation_off(&on) == Translation::SwitchedOff && on.control.get() == 0x1234 && on.writes.get() == 1, "an IOMMU that is on was left at {:#x}", on.control.get());
    let stuck = iommu(0x0000_1235, true);
    check!(translation_off(&stuck) == Translation::StaysOn && stuck.control.get() & IOMMU_CONTROL_ENABLE != 0, "an IOMMU that keeps translating was reported off");

    // This machine: device memory is handed out exactly when no IOMMU translates, and then
    // the bus address is the physical address.
    check!(!exact_machine() || mm::dma::usable(), "the monitor has no IOMMU, yet device memory is refused");
    let got = mm::dma::alloc(PAGE as usize, 0);
    if !mm::dma::usable() {
        check!(got == Err(HalError::Unsupported), "device memory was handed out behind a translating IOMMU");
        return Ok(());
    }
    let (va, bus) = got?;
    let mapped = vmm::translate(va);
    mm::dma::free(va)?;
    check!(mapped.is_some_and(|(pa, _, _)| pa.0 == bus), "a device buffer's bus address {:#x} is not its physical address", bus);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Hardware hypervisor self-tests (AMD-V SVM+NPT / Intel VT-x VMX+EPT)
// ---------------------------------------------------------------------------------------------

fn hv_guest_ram_vma_unmappable_guard(_bi: &BootInfo) -> TestResult {
    use crate::arch::x86_64::vmm as hv;
    use makepad_os_core::hv::{HvBackendKind, VM_MEM_EXEC, VM_MEM_READ, VM_MEM_WRITE};

    let caps = hv::query_caps();
    if caps.backend == HvBackendKind::None as u32 {
        kprintln!("[hv] hv_guest_ram_vma_unmappable_guard: skip (no SVM/VMX)");
        return Ok(());
    }
    hv::ensure_current_cpu_ready()?;
    let frames0 = mm::free_frames();

    let vm_id = hv::vm_create(0)?;
    let mem_len = 2u64 << 20;
    let host_va = match hv::vm_map_mem(vm_id, 0, mem_len, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC) {
        Ok(va) => va,
        Err(e) => {
            let _ = hv::vm_destroy(vm_id);
            return Err(e.into());
        }
    };

    // Host mapping must sit in the dedicated GuestRam window and be RW-accessible.
    let mut verdict = Ok(());
    if host_va < vmm::VA_GUEST_RAM_BASE {
        verdict = Err(Reason::new(format_args!("host_va {:#x} below VA_GUEST_RAM_BASE", host_va)));
    } else {
        unsafe {
            (host_va as *mut u64).write_volatile(0x1122_3344_5566_7788);
            if (host_va as *const u64).read_volatile() != 0x1122_3344_5566_7788 {
                verdict = Err(Reason::new(format_args!("GuestRam host_va readback mismatch")));
            }
        }
    }
    if verdict.is_ok() && vmm::vma_unmap(host_va, mem_len) != Err(HalError::InvalidArg) {
        verdict = Err(Reason::new(format_args!("vma_unmap did not refuse GuestRam VMA")));
    }
    if verdict.is_ok() && vmm::vma_protect(host_va, mem_len, PageFlags::READ) != Err(HalError::InvalidArg) {
        verdict = Err(Reason::new(format_args!("vma_protect did not refuse GuestRam VMA")));
    }
    if verdict.is_ok() && vmm::vma_decommit_range(host_va, mm::PAGE_SIZE) != Err(HalError::InvalidArg) {
        verdict = Err(Reason::new(format_args!("vma_decommit_range did not refuse GuestRam VMA")));
    }

    hv::vm_destroy(vm_id)?;
    verdict?;

    let frames1 = mm::free_frames();
    check!(frames1 == frames0, "GuestRam lifecycle leaked {} frames ({} -> {})", frames0 as i64 - frames1 as i64, frames0, frames1);
    Ok(())
}

fn hv_long_mode_sregs() -> makepad_os_core::hv::VcpuSregs {
    use makepad_os_core::hv::{VcpuDtable, VcpuSegment, VcpuSregs, GUEST_DEFAULT_APIC_BASE, GUEST_DEFAULT_PAT};
    VcpuSregs {
        cs: VcpuSegment { base: 0, limit: 0xFFFF_FFFF, selector: 0x08, attrib: 0x0A9B },
        ds: VcpuSegment { base: 0, limit: 0xFFFF_FFFF, selector: 0x10, attrib: 0x0C93 },
        es: VcpuSegment { base: 0, limit: 0xFFFF_FFFF, selector: 0x10, attrib: 0x0C93 },
        ss: VcpuSegment { base: 0, limit: 0xFFFF_FFFF, selector: 0x10, attrib: 0x0C93 },
        fs: VcpuSegment::default(),
        gs: VcpuSegment::default(),
        tr: VcpuSegment { base: 0x5100, limit: 0x67, selector: 0x18, attrib: 0x008B },
        ldt: VcpuSegment::default(),
        gdt: VcpuDtable { base: 0x5000, limit: 39, _pad: [0; 3] },
        idt: VcpuDtable { base: 0x4000, limit: 4095, _pad: [0; 3] },
        cr0: 0x8005_0033,
        cr2: 0,
        cr3: 0x1000,
        cr4: 0x0000_0620, // PAE | OSFXSR | OSXMMEXCPT
        cr8: 0,
        efer: 0x0000_0D00, // LME | LMA | NXE
        apic_base: GUEST_DEFAULT_APIC_BASE,
        pat: GUEST_DEFAULT_PAT,
        ..VcpuSregs::default()
    }
}

fn hv_selftest_microguest_svm_or_vmx(_bi: &BootInfo) -> TestResult {
    use crate::arch::x86_64::context::{fpu_restore, fpu_save, FpuState};
    use crate::arch::x86_64::vmm as hv;
    use makepad_os_core::hv::{
        HvBackendKind, IrqInject, VcpuExitReason, VcpuRegs, VcpuRunState, VcpuSregs, IRQ_KIND_INTR,
        VCPU_CTL_CREATE, VCPU_CTL_GET_REGS, VCPU_CTL_SET_REGS, VCPU_CTL_SET_SREGS, VM_MEM_EXEC, VM_MEM_READ, VM_MEM_WRITE,
    };

    let caps = hv::query_caps();
    if caps.backend == HvBackendKind::None as u32 {
        kprintln!("[hv] hv_selftest_microguest_svm_or_vmx: skip (no SVM/VMX)");
        return Ok(());
    }
    hv::ensure_current_cpu_ready()?;
    let frames0 = mm::free_frames();
    let rt_ipis0 = rt::rt_core_ipi_count();

    let vm_id = hv::vm_create(0)?;
    let mem_len = 2u64 << 20;
    let host_va = match hv::vm_map_mem(vm_id, 0, mem_len, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC) {
        Ok(va) => va,
        Err(e) => {
            let _ = hv::vm_destroy(vm_id);
            return Err(e.into());
        }
    };

    let run_microguest = || -> TestResult {
        let mem = unsafe { core::slice::from_raw_parts_mut(host_va as *mut u8, mem_len as usize) };
        let wr_u64 = |m: &mut [u8], off: usize, v: u64| m[off..off + 8].copy_from_slice(&v.to_le_bytes());

        // Guest 4-level identity page tables:
        // PML4 @ 0x1000, PDPT @ 0x2000, PD0 (0..1 GiB) @ 0x3000, PD3 (3..4 GiB) @ 0x7000
        wr_u64(mem, 0x1000, 0x2000 | 0x03);
        wr_u64(mem, 0x2000, 0x3000 | 0x03);
        wr_u64(mem, 0x2000 + 3 * 8, 0x7000 | 0x03);
        wr_u64(mem, 0x3000, 0x0000_0000 | 0x83); // 2 MiB identity RAM [0..2 MiB)
        wr_u64(mem, 0x7000 + 128 * 8, 0xD000_0000 | 0x83); // 2 MiB MMIO hole [0xD000_0000..)

        // Guest GDT @ 0x5000: null, 0x08 64-bit CS, 0x10 DS, 0x18 64-bit busy TSS (@ 0x5100)
        wr_u64(mem, 0x5000, 0);
        wr_u64(mem, 0x5008, 0x00AF_9B00_0000_FFFF);
        wr_u64(mem, 0x5010, 0x00CF_9300_0000_FFFF);
        let tss_base: u64 = 0x5100;
        let tss_lim: u64 = 0x67;
        wr_u64(mem, 0x5018, tss_lim | ((tss_base & 0xFF_FFFF) << 16) | (0x8B << 40) | (((tss_base >> 24) & 0xFF) << 56));
        wr_u64(mem, 0x5020, tss_base >> 32);

        // Guest IDT @ 0x4000: vector 0x40 -> 64-bit interrupt gate at 0x6000
        let idt_entry = 0x4000 + 0x40 * 16;
        let isr_addr: u64 = 0x6000;
        mem[idt_entry..idt_entry + 2].copy_from_slice(&(isr_addr as u16).to_le_bytes());
        mem[idt_entry + 2..idt_entry + 4].copy_from_slice(&0x0008u16.to_le_bytes());
        mem[idt_entry + 4] = 0; // IST 0
        mem[idt_entry + 5] = 0x8E; // present, DPL 0, 64-bit interrupt gate
        mem[idt_entry + 6..idt_entry + 8].copy_from_slice(&((isr_addr >> 16) as u16).to_le_bytes());
        mem[idt_entry + 8..idt_entry + 12].copy_from_slice(&((isr_addr >> 32) as u32).to_le_bytes());

        // Guest IRQ 0x40 ISR @ 0x6000: `mov ecx, 0xCAFE_BABE; iretq`
        const ISR_BLOB: [u8; 7] = [0xB9, 0xBE, 0xBA, 0xFE, 0xCA, 0x48, 0xCF];
        mem[0x6000..0x6000 + ISR_BLOB.len()].copy_from_slice(&ISR_BLOB);

        // Flat 64-bit micro-guest @ 0x1_0000 (41 bytes):
        //   mov eax, 1; xor ecx, ecx; cpuid
        //   mov dx, 0x3F8; mov al, 0x41; out dx, al
        //   mov r8d, 0xD000_0000; mov eax, 0x1234_5678; mov [r8], eax
        //   mov ebx, [r8 + 4]
        //   pxor xmm0, xmm0   (guest SSE clobber — proves host FPU canary survives!)
        //   sti; hlt
        //   hlt
        const GUEST_BLOB: [u8; 41] = [
            0xB8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
            0x31, 0xC9, // xor ecx, ecx
            0x0F, 0xA2, // cpuid
            0x66, 0xBA, 0xF8, 0x03, // mov dx, 0x3F8
            0xB0, 0x41, // mov al, 0x41
            0xEE, // out dx, al
            0x41, 0xB8, 0x00, 0x00, 0x00, 0xD0, // mov r8d, 0xD000_0000
            0xB8, 0x78, 0x56, 0x34, 0x12, // mov eax, 0x1234_5678
            0x41, 0x89, 0x00, // mov dword ptr [r8], eax
            0x41, 0x8B, 0x58, 0x04, // mov ebx, dword ptr [r8 + 4]
            0x66, 0x0F, 0xEF, 0xC0, // pxor xmm0, xmm0
            0xFB, // sti
            0xF4, // hlt
            0xF4, // hlt
        ];
        mem[0x1_0000..0x1_0000 + GUEST_BLOB.len()].copy_from_slice(&GUEST_BLOB);

        hv::vm_vcpu_ctl(vm_id, 0, VCPU_CTL_CREATE, core::ptr::null_mut(), 0)?;

        let mut sregs = hv_long_mode_sregs();
        hv::vm_vcpu_ctl(vm_id, 0, VCPU_CTL_SET_SREGS, (&raw mut sregs).cast::<u8>(), core::mem::size_of::<VcpuSregs>())?;

        let mut regs = VcpuRegs { rip: 0x1_0000, rsp: 0x2_0000, rflags: 0x2, ..VcpuRegs::default() };
        hv::vm_vcpu_ctl(vm_id, 0, VCPU_CTL_SET_REGS, (&raw mut regs).cast::<u8>(), core::mem::size_of::<VcpuRegs>())?;

        // Plant a canary in the host's vector registers with fpu_save/fpu_restore alone.
        let mut orig_fpu = FpuState::INIT;
        let canary_fpu = FpuState::with_vectors(|i| 0x5A ^ i as u8);
        let mut after_fpu = FpuState::INIT;
        unsafe {
            fpu_save(&mut orig_fpu);
            fpu_restore(&canary_fpu);
        }

        let mut run = VcpuRunState::default();
        let step_result = (|| -> TestResult {
            // 1. CPUID leaf 1
            hv::vm_vcpu_run(vm_id, 0, &mut run)?;
            check!(run.exit_reason == VcpuExitReason::Cpuid as u32 && run.gpa_or_port == 1, "expected CPUID leaf 1, got reason={} leaf={:#x}", run.exit_reason, run.gpa_or_port);
            let cpuid_ecx = run.data_hi as u32;
            check!(cpuid_ecx & (1 << 31) != 0, "CPUID leaf 1 missing HYPERVISOR bit");
            check!(cpuid_ecx & ((1 << 26) | (1 << 27) | (1 << 28)) == 0, "CPUID leaf 1 leaked XSAVE/AVX: {:#x}", cpuid_ecx);
            run.complete_pending = 1;

            // 2. OUT 0x3F8, al ('A' = 0x41)
            hv::vm_vcpu_run(vm_id, 0, &mut run)?;
            check!(
                run.exit_reason == VcpuExitReason::IoOut as u32 && run.gpa_or_port == 0x3F8 && run.access_size == 1 && run.data == 0x41,
                "expected IoOut 0x3F8 'A', got reason={} port={:#x} sz={} data={:#x}",
                run.exit_reason,
                run.gpa_or_port,
                run.access_size,
                run.data
            );

            // 3. MMIO write [0xD000_0000] = 0x1234_5678
            hv::vm_vcpu_run(vm_id, 0, &mut run)?;
            check!(
                run.exit_reason == VcpuExitReason::MmioWrite as u32 && run.gpa_or_port == 0xD000_0000 && run.access_size == 4 && run.data == 0x1234_5678,
                "expected MmioWrite 0xD0000000=0x12345678, got reason={} gpa={:#x} sz={} data={:#x}",
                run.exit_reason,
                run.gpa_or_port,
                run.access_size,
                run.data
            );

            // 4. MMIO read [0xD000_0004] -> reply 0xDEAD_BEEF
            hv::vm_vcpu_run(vm_id, 0, &mut run)?;
            check!(
                run.exit_reason == VcpuExitReason::MmioRead as u32 && run.gpa_or_port == 0xD000_0004 && run.access_size == 4,
                "expected MmioRead 0xD0000004, got reason={} gpa={:#x} sz={}",
                run.exit_reason,
                run.gpa_or_port,
                run.access_size
            );
            run.data = 0xDEAD_BEEF;
            run.complete_pending = 1;

            // 5. Guest executes `pxor xmm0, xmm0; sti; hlt`
            hv::vm_vcpu_run(vm_id, 0, &mut run)?;
            check!(run.exit_reason == VcpuExitReason::Hlt as u32 && run.ready_for_irq == 1, "expected Hlt with ready_for_irq=1, got reason={} ready={}", run.exit_reason, run.ready_for_irq);

            // 6. Inject IRQ 0x40 -> guest runs ISR (`mov ecx, 0xCAFE_BABE; iretq`), then hits final `hlt`
            hv::vm_inject_irq(vm_id, 0, IrqInject { vector: 0x40, kind: IRQ_KIND_INTR, has_error_code: 0, _pad: 0, error_code: 0 })?;
            hv::vm_vcpu_run(vm_id, 0, &mut run)?;
            check!(run.exit_reason == VcpuExitReason::Hlt as u32, "expected second Hlt after IRQ 0x40, got reason={}", run.exit_reason);

            let mut out_regs = VcpuRegs::default();
            hv::vm_vcpu_ctl(vm_id, 0, VCPU_CTL_GET_REGS, (&raw mut out_regs).cast::<u8>(), core::mem::size_of::<VcpuRegs>())?;
            check!(out_regs.rbx == 0xDEAD_BEEF, "guest ebx={:#x}, expected 0xDEAD_BEEF", out_regs.rbx);
            check!(out_regs.rcx == 0xCAFE_BABE, "guest ecx={:#x}, expected 0xCAFE_BABE (IRQ 0x40 ISR)", out_regs.rcx);
            Ok(())
        })();

        unsafe {
            fpu_save(&mut after_fpu);
            fpu_restore(&orig_fpu);
        }
        step_result?;
        let bad = after_fpu.vector_mismatch(&canary_fpu);
        check!(bad.is_none(), "host vector state corrupted across VMRUN/VMRESUME at byte {:?}", bad);
        Ok(())
    };

    let res = run_microguest();
    hv::vm_destroy(vm_id)?;
    res?;

    let frames1 = mm::free_frames();
    check!(frames1 == frames0, "microguest leaked {} frames ({} -> {})", frames0 as i64 - frames1 as i64, frames0, frames1);
    check!(rt::rt_core_ipi_count() == rt_ipis0, "hypervisor sent {} IPIs to Hard-RT cores", rt::rt_core_ipi_count() - rt_ipis0);
    kprintln!("[hv] microguest ok via backend={} leaked_frames=0 rt_ipis=0", caps.backend);
    Ok(())
}

mod hv_guest {
    use super::*;
    use crate::arch::x86_64::vmm as hv;
    use makepad_os_core::hv::{VcpuExitReason, VcpuRunState};

    pub(super) fn ctl<T>(vm: u32, cpu: u32, op: u32, value: &mut T) -> Result<(), HalError> {
        hv::vm_vcpu_ctl(vm, cpu, op, (value as *mut T).cast(), core::mem::size_of::<T>())
    }

    pub(super) fn word(vm: u32, gpa: u64) -> Result<u32, HalError> {
        let mut bytes = [0; 4];
        hv::vm_mem_read(vm, gpa, &mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    pub(super) fn step(vm: u32, cpu: u32, run: &mut VcpuRunState, reason: VcpuExitReason) -> TestResult {
        hv::vm_vcpu_run(vm, cpu, run)?;
        check!(run.exit_reason == reason as u32, "vCPU {} expected {:?}, got {} rip={:#x} exit={:#x} info={:#x}/{:#x}",
            cpu, reason, run.exit_reason, run.guest_rip, run.raw_exit_code, run.raw_exit_info1, run.raw_exit_info2);
        Ok(())
    }
}

fn hv_snapshot_cow(_bi: &BootInfo) -> TestResult {
    use hv_guest::{ctl, step, word};
    use crate::arch::x86_64::vmm as hv;
    use makepad_os_core::hv::{
        HvPciCtl, HvPciInfo, HV_FEAT_PCI_ASSIGN, VCPU_CTL_PCI_QUERY, VCPU_CTL_PCI_CLAIM, VCPU_CTL_PCI_RELEASE,
        shared_frame_bar, HvSharedFrame, HV_FEAT_SHARED_FRAME, VCPU_CTL_ALLOC_FRAME, VCPU_CTL_IMPORT_FRAME,
        VCPU_CTL_REVOKE_FRAMES, VCPU_CTL_FREE_FRAME,
        HvBackendKind, IrqInject, VcpuExitReason, VcpuRegs, VcpuRunState, VcpuXstate, IRQ_KIND_INTR,
        VCPU_CTL_CREATE, VCPU_CTL_GET_REGS, VCPU_CTL_GET_XSTATE, VCPU_CTL_SET_REGS, VCPU_CTL_SET_SREGS,
        VCPU_CTL_SET_XSTATE, VM_MEM_EXEC, VM_MEM_READ, VM_MEM_READONLY_ROM, VM_MEM_WRITE,
    };

    const ROM: u64 = 2 << 20;
    const DATA: u64 = 0x2_0000;
    const INPUT: u64 = 0x3_0000;
    const HOST: u64 = 0x4_0ffe;
    const READY: u64 = 0x5_0000;
    const BURST: u64 = 0x8_0000;
    const PAGES: u64 = 64;
    const VALUE: u32 = 0x1122_3344;
    const CODE: u64 = 0x1_0000;
    const BAR_VA: u64 = 2 * ROM;

    // On SMP, leave a reader executing in the clone during the writer's
    // first fault. A shootdown can interrupt it any number of times.
    static READER: AtomicU32 = AtomicU32::new(0);
    fn run_reader(vm: usize) {
        let mut run = VcpuRunState::default();
        while READER.load(Ordering::Acquire) == 0 {
            if hv::vm_vcpu_run(vm as u32, 1, &mut run).is_err() {
                READER.store(u32::MAX, Ordering::Release);
                break;
            }
            if run.exit_reason != VcpuExitReason::Interrupted as u32 {
                READER.store(run.exit_reason, Ordering::Release);
                break;
            }
        }
    }

    fn shared_pages(vm: u32, sibling: u32, gpa: u64, other: Option<u32>) -> TestResult {
        let mut a = HvSharedFrame::default();
        let mut b = HvSharedFrame::default();
        check!(ctl(vm, 1, VCPU_CTL_ALLOC_FRAME, &mut a) == Err(HalError::InvalidArg), "frame control accepted a nonzero vCPU");
        check!(ctl(vm, 0, VCPU_CTL_ALLOC_FRAME, &mut 0u32) == Err(HalError::InvalidArg), "short pin record accepted");
        ctl(vm, 0, VCPU_CTL_ALLOC_FRAME, &mut a)?;
        ctl(vm, 0, VCPU_CTL_ALLOC_FRAME, &mut b)?;
        check!(a.pa != b.pa && a.token != b.token, "shared allocations alias");
        for (frame, value) in [(a, VALUE), (b, !VALUE)] {
            check!(frame.token != 0 && frame.ipa == 0 && frame.len == mm::PAGE_SIZE && frame.pa != 0
                && frame.pa % mm::PAGE_SIZE == 0 && frame.host_va == phys_to_virt(frame.pa) as u64,
                "invalid shared frame");
            // SAFETY: the freshly allocated, checked direct view is live for
            // this scope. The guest has not received a mapping yet.
            let page = unsafe { &*(frame.host_va as *const [AtomicU32; 1024]) };
            check!(page.iter().all(|word| word.load(Ordering::Acquire) == 0), "uncleared shared frame");
            page[0].store(value, Ordering::Release);
        }
        check!(hv::vm_freeze(vm) == Err(HalError::AlreadyMapped), "frozen VM retained a host pin");
        let mut view = HvSharedFrame { ipa: gpa, ..a };
        check!(ctl(sibling, 0, VCPU_CTL_IMPORT_FRAME, &mut view).is_err(), "sibling imported another VM's frame");
        check!(ctl(vm, 0, VCPU_CTL_IMPORT_FRAME, &mut HvSharedFrame { token: b.token, ..view }).is_err(), "forged frame token");
        check!(ctl(vm, 0, VCPU_CTL_IMPORT_FRAME, &mut HvSharedFrame { ipa: DATA, ..view }).is_err(), "frame displaced RAM");
        ctl(vm, 0, VCPU_CTL_IMPORT_FRAME, &mut view)?;
        check!(ctl(vm, 0, VCPU_CTL_IMPORT_FRAME, &mut HvSharedFrame { ipa: gpa + mm::PAGE_SIZE, ..a }).is_err(), "second pin alias");
        check!(ctl(vm, 0, VCPU_CTL_IMPORT_FRAME, &mut HvSharedFrame { ipa: gpa, ..b }).is_err(), "occupied pin slot");
        check!(ctl(vm, 0, VCPU_CTL_FREE_FRAME, &mut a).is_err(), "mapped frame freed");
        check!(word(vm, gpa).is_err() && hv::vm_mem_write(vm, gpa, &[1]).is_err(), "shared frame acquired RAM alias");
        let mut revoke = HvSharedFrame { ipa: gpa, len: mm::PAGE_SIZE * 2, ..Default::default() };
        check!(ctl(vm, 0, VCPU_CTL_REVOKE_FRAMES, &mut revoke) == Err(HalError::NotMapped), "partial revoke accepted");
        revoke.len = mm::PAGE_SIZE;
        // Both readers halt between two loads of the same address. Keep the
        // second vCPU on its original core to exercise a cached remote mapping.
        for cpu in 0..2 {
            let mut regs = VcpuRegs { rdi: BAR_VA, rip: CODE, rsp: 0x1_f000, rflags: 2, ..VcpuRegs::default() };
            ctl(vm, cpu, VCPU_CTL_SET_REGS, &mut regs)?;
        }
        for expected in [VALUE, !VALUE] {
            for cpu in 0..2 {
                if let Some(core) = other.filter(|_| cpu == 1) {
                    READER.store(0, Ordering::Release);
                    sched::spawn(run_reader, vm as usize, Some(core))
                        .ok_or_else(|| Reason::new(format_args!("cannot start shared frame reader")))?.join();
                    check!(READER.load(Ordering::Acquire) == VcpuExitReason::Hlt as u32, "shared frame reader missed HLT");
                } else {
                    step(vm, cpu, &mut VcpuRunState::default(), VcpuExitReason::Hlt)?;
                }
                let mut regs = VcpuRegs::default();
                ctl(vm, cpu, VCPU_CTL_GET_REGS, &mut regs)?;
                check!(regs.rax == u64::from(expected), "vCPU {} read stale BAR translation", cpu);
            }
            if expected == VALUE {
                ctl(vm, 0, VCPU_CTL_REVOKE_FRAMES, &mut revoke)?;
                // Keep the original frame and value alive so a stale translation
                // cannot pass by accidentally reading a recycled physical page.
                ctl(vm, 0, VCPU_CTL_IMPORT_FRAME, &mut HvSharedFrame { ipa: gpa, ..b })?;
            }
        }
        let mut writer = VcpuRegs {
            rdi: BAR_VA, rip: CODE + 16, rax: 0x1234, rsp: 0x1_f000, rflags: 2, ..VcpuRegs::default()
        };
        ctl(vm, 0, VCPU_CTL_SET_REGS, &mut writer)?;
        step(vm, 0, &mut VcpuRunState::default(), VcpuExitReason::Hlt)?;
        for (frame, expected) in [(a, VALUE), (b, 0x1234)] {
            // SAFETY: both checked direct views remain pinned through this load.
            let word = unsafe { &*(frame.host_va as *const AtomicU32) };
            check!(word.load(Ordering::Acquire) == expected, "guest write reached the wrong pin");
        }
        ctl(vm, 0, VCPU_CTL_FREE_FRAME, &mut a)?;
        check!(ctl(vm, 0, VCPU_CTL_FREE_FRAME, &mut a).is_err(), "stale frame freed twice");
        // Leave b imported for the snapshot suite's destroy and leak check.
        Ok(())
    }

    let caps = hv::query_caps();
    if caps.backend == HvBackendKind::None as u32 {
        kprintln!("[hv] hv_snapshot_cow: skip (no SVM/VMX)");
        return Ok(());
    }
    let bar = shared_frame_bar(ROM + mm::PAGE_SIZE, caps.phys_addr_bits);
    check!(bar.is_some() == (caps.features & HV_FEAT_SHARED_FRAME != 0), "shared frame capability mismatch");
    hv::ensure_current_cpu_ready()?;
    let me = sched::current_core();
    let other = (0..percpu::cpu_count()).find(|&c| c != me && cpu(c).online.load(Ordering::Acquire) && cpu(c).role() == CoreRole::OsJit);
    if let Some(core) = other {
        // Permanent per-core virtualization pages must precede the leak baseline.
        sched::spawn(|_| {
            READER.store(u32::from(hv::ensure_current_cpu_ready().is_ok()), Ordering::Release);
        }, 0, Some(core)).ok_or_else(|| Reason::new(format_args!("cannot start HV worker")))?.join();
        check!(READER.load(Ordering::Acquire) == 1, "cannot initialize sibling HV core");
    }
    let rt_before = rt::rt_core_ipi_count();
    for template_first in [false, true] {
        let frames = mm::free_frames();
        let vm = hv::vm_create(0)?;
        let mut frozen = false;
        let mut a = None;
        let mut b = None;
        let result = (|| -> TestResult {
            check!(caps.features & HV_FEAT_PCI_ASSIGN != 0, "missing PCI ownership ABI");
            let mut pci = HvPciInfo { index: u32::MAX, ..Default::default() };
            check!(ctl(0, 0, VCPU_CTL_PCI_QUERY, &mut pci).is_err(), "nonexistent PCI function qualified");
            check!(ctl(0, 1, VCPU_CTL_PCI_QUERY, &mut pci).is_err(), "PCI query accepted a vCPU");
            check!(ctl(vm, 0, VCPU_CTL_PCI_CLAIM, &mut pci).is_err(), "empty RAM claimed a function");
            check!(pci.disposition == makepad_os_core::hv::HV_PCI_UNTOUCHED, "no clean rejection proof");
            pci.disposition = 0;
            let mut release = HvPciCtl { token: 1, ..Default::default() };
            check!(ctl(vm, 0, VCPU_CTL_PCI_RELEASE, &mut release).is_err(), "foreign release retired a CPU guest");
            let ram = hv::vm_map_mem(vm, 0, ROM, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC)?;
            check!(ctl(vm, 0, VCPU_CTL_PCI_CLAIM, &mut pci).is_err(), "nonexistent device attached");
            check!(pci.disposition == makepad_os_core::hv::HV_PCI_UNTOUCHED, "no failed lookup proof");
            pci::passthrough::check_interrupt(vm)?;
            kprintln!("[hv] synthetic PCI vector, drain and stale waiter rejection passed");
            hv::vm_map_mem(vm, ROM, mm::PAGE_SIZE, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_READONLY_ROM)?;
            // Pre-set guest A/D bits so the timed guest stores fault only on data pages.
            for (off, entry) in [(0x1000, 0x2023u64), (0x2000, 0x3023), (0x3000, 0xe3), (0x3008, ROM | 0xe3)] {
                hv::vm_mem_write(vm, off, &entry.to_le_bytes())?;
            }
            if let Some(bar) = &bar {
                hv::vm_mem_write(vm, 0x3010, &(bar.start | 0xe3).to_le_bytes())?;
            }
            hv::vm_mem_write(vm, CODE, &[0x8b, 0x07, 0xf4, 0x8b, 0x07, 0xf4])?; // mov eax,[rdi] / hlt, twice
            hv::vm_mem_write(vm, CODE + 16, &[0x89, 0x07, 0xf4])?; // mov [rdi],eax / hlt
            hv::vm_mem_write(vm, CODE + 32, &[0x6c, 0xf4])?; // insb / hlt
            hv::vm_mem_write(vm, CODE + 48, &[
                0x89, 0x07, 0x48, 0x81, 0xc7, 0, 0x10, 0, 0, 0xe2, 0xf5, 0xf4, // store, add 4096, loop, hlt
            ])?;
            hv::vm_mem_write(vm, CODE + 64, &[
                0x8b, 0x07, 0x89, 0x06, // copy first [rdi] read to the ready word at [rsi]
                0xf3, 0x90, 0x8b, 0x07, 0x85, 0xc0, 0x74, 0xf8, 0xf4, // pause, reload until nonzero, hlt
            ])?;
            hv::vm_vcpu_ctl(vm, 0, VCPU_CTL_CREATE, core::ptr::null_mut(), 0)?;
            let mut initial = VcpuXstate::default();
            ctl(vm, 0, VCPU_CTL_GET_XSTATE, &mut initial)?;
            let mut saved = initial;
            saved.fxsave[160..176].fill(0x5a);
            saved.dr6 ^= 1;
            saved.dr7 |= 1 << 8;
            saved.interrupt_shadow = 1;
            for (i, irq) in saved.pending.iter_mut().enumerate() {
                *irq = IrqInject { vector: 0x40 + i as u8, kind: IRQ_KIND_INTR, ..IrqInject::default() };
            }
            saved.pending_len = 4;
            ctl(vm, 0, VCPU_CTL_SET_XSTATE, &mut saved)?;
            for irq in &saved.pending[4..] {
                hv::vm_inject_irq(vm, 0, *irq)?;
            }
            saved.pending_len = 8;
            let mut got = VcpuXstate::default();
            ctl(vm, 0, VCPU_CTL_GET_XSTATE, &mut got)?;
            check!(got == saved, "xstate did not preserve the queue followed by the inbox");

            let template = hv::vm_freeze(vm)?;
            frozen = true;
            check!(template == vm && hv::vm_destroy(vm) == Err(HalError::NotFound), "stale VM handle destroyed template");
            check!(probe(ram, None).is_some(), "frozen GuestRam mapping survived");
            check!(hv::vm_mem_write(template, DATA, &[1]).is_err(), "template accepted a write");
            let mut regs = VcpuRegs { rdi: DATA, rip: CODE, rsp: 0x1_f000, rflags: 2, ..VcpuRegs::default() };
            let mut sregs = hv_long_mode_sregs();
            let start = monotonic_ns();
            let clone = hv::vm_clone(template)?;
            a = Some(clone);
            for cpu in 0..2 {
                hv::vm_vcpu_ctl(clone, cpu, VCPU_CTL_CREATE, core::ptr::null_mut(), 0)?;
                ctl(clone, cpu, VCPU_CTL_SET_SREGS, &mut sregs)?;
                ctl(clone, cpu, VCPU_CTL_SET_REGS, &mut regs)?;
                ctl(clone, cpu, VCPU_CTL_SET_XSTATE, &mut initial)?;
            }
            let restore_ns = monotonic_ns() - start;
            let sibling = hv::vm_clone(template)?;
            b = Some(sibling);
            check!(hv::vm_map_mem(clone, ROM * 2, mm::PAGE_SIZE, VM_MEM_READ).is_err(), "clone acquired a host alias");
            ctl(clone, 0, VCPU_CTL_SET_XSTATE, &mut saved)?;
            got = VcpuXstate::default();
            ctl(clone, 0, VCPU_CTL_GET_XSTATE, &mut got)?;
            check!(got == saved, "clone lost extended state or pending interrupts");
            saved.pending_len = 9;
            check!(ctl(clone, 0, VCPU_CTL_SET_XSTATE, &mut saved) == Err(HalError::InvalidArg), "oversized IRQ queue accepted");
            ctl(clone, 0, VCPU_CTL_SET_XSTATE, &mut initial)?;

            // Keep the reader's ASID/VPID warm across a sibling's first write.
            let mut run = VcpuRunState::default();
            let mut reader = VcpuRegs::default();
            regs.rip = CODE + 16;
            regs.rax = u64::from(VALUE);
            ctl(clone, 0, VCPU_CTL_SET_REGS, &mut regs)?;
            if let Some(core) = other.filter(|_| template_first) {
                hv::vm_mem_write(clone, READY, &1u32.to_le_bytes())?;
                reader = VcpuRegs { rip: CODE + 64, rsi: READY, rax: 0, ..regs };
                ctl(clone, 1, VCPU_CTL_SET_REGS, &mut reader)?;
                READER.store(0, Ordering::Release);
                let worker = sched::spawn(run_reader, clone as usize, Some(core))
                    .ok_or_else(|| Reason::new(format_args!("cannot start guest reader")))?;
                let ready = wait_until_ns(2_000_000_000, || word(clone, READY) == Ok(0));
                let write = step(clone, 0, &mut run, VcpuExitReason::Hlt);
                if !wait_until_ns(2_000_000_000, || READER.load(Ordering::Acquire) != 0) {
                    READER.store(u32::MAX, Ordering::Release);
                    let _ = hv::vm_vcpu_ctl(clone, 1, makepad_os_core::hv::VCPU_CTL_KICK, core::ptr::null_mut(), 0);
                }
                worker.join();
                write?;
                check!(ready && READER.load(Ordering::Acquire) == VcpuExitReason::Hlt as u32, "running sibling missed CoW");
            } else {
                step(clone, 1, &mut run, VcpuExitReason::Hlt)?;
                ctl(clone, 1, VCPU_CTL_GET_REGS, &mut reader)?;
                check!(reader.rax == 0, "reader started with dirty data");
                step(clone, 0, &mut run, VcpuExitReason::Hlt)?;
                step(clone, 1, &mut run, VcpuExitReason::Hlt)?;
            }
            ctl(clone, 1, VCPU_CTL_GET_REGS, &mut reader)?;
            check!(reader.rax == regs.rax && word(clone, DATA)? == VALUE, "stale sibling translation after CoW");

            hv::vm_mem_write(clone, HOST, &VALUE.to_le_bytes())?;
            check!(word(clone, HOST)? == VALUE, "cross-page PAL write lost");
            regs.rip = CODE + 32;
            regs.rdi = INPUT;
            regs.rdx = 0x3f8;
            ctl(clone, 0, VCPU_CTL_SET_REGS, &mut regs)?;
            step(clone, 0, &mut run, VcpuExitReason::IoIn)?;
            check!(run.gpa_or_port == 0x3f8 && run.access_size == 1, "wrong INS exit");
            run.data = 0x6b;
            run.complete_pending = 1;
            step(clone, 0, &mut run, VcpuExitReason::Hlt)?;
            check!(word(clone, INPUT)? == 0x6b, "INS completion lost");
            regs.rip = CODE + 16;
            regs.rdi = ROM;
            ctl(clone, 0, VCPU_CTL_SET_REGS, &mut regs)?;
            step(clone, 0, &mut run, VcpuExitReason::Hlt)?;
            check!(hv::vm_mem_write(clone, ROM, &[1]).is_err() && word(clone, ROM)? == 0, "ROM became writable");
            for gpa in [DATA, HOST, INPUT, ROM] {
                check!(word(sibling, gpa)? == 0 && word(template, gpa)? == 0, "shared page changed at {:#x}", gpa);
            }

            if template_first {
                hv::vm_template_drop(template)?;
                frozen = false;
                check!(hv::vm_clone(template).is_err(), "dying template spawned a clone");
            }
            regs.rip = CODE + 48;
            regs.rdi = BURST;
            regs.rcx = PAGES;
            ctl(clone, 0, VCPU_CTL_SET_REGS, &mut regs)?;
            let start = monotonic_ns();
            step(clone, 0, &mut run, VcpuExitReason::Hlt)?;
            let cow_ns = monotonic_ns() - start;
            for i in 0..PAGES {
                let gpa = BURST + i * mm::PAGE_SIZE;
                check!(word(clone, gpa)? == VALUE && word(sibling, gpa)? == 0, "CoW store {} lost isolation", i);
            }
            check!(cow_ns != 0, "CoW timer did not advance");
            if let Some(bar) = &bar {
                shared_pages(clone, sibling, bar.start, other)?;
                kprintln!("[hv] shared BAR revoke and remap verified on both vCPUs");
            }
            kprintln!("[hv] template_first={} restore_2vcpu_ns={} cow_pages={} cow_ns={} cow_pages_per_s={}",
                template_first, restore_ns, PAGES, cow_ns, PAGES * 1_000_000_000 / cow_ns);
            Ok(())
        })();
        if let Some(id) = a { hv::vm_destroy(id)?; }
        if let Some(id) = b { hv::vm_destroy(id)?; }
        if frozen {
            hv::vm_template_drop(vm)?;
        } else if a.is_none() {
            hv::vm_destroy(vm)?;
        }
        result?;
        let after = mm::free_frames();
        check!(after == frames, "snapshot frames {} -> {} template_first={}", frames, after, template_first);
        check!(rt::rt_core_ipi_count() == rt_before, "snapshot sent an IPI to a Hard-RT core");
    }
    Ok(())
}

/// Demand RAM costs page tables until it is written, and a discard gives back what a VM wrote,
/// under a sibling vCPU that keeps writing.
fn hv_demand_ram(_bi: &BootInfo) -> TestResult {
    use hv_guest::{ctl, step, word};
    use crate::arch::x86_64::vmm as hv;
    use makepad_os_core::hv::{
        HvMemRange, HvRamStats, VcpuExitReason, VcpuRegs, VcpuRunState, HV_FEAT_DEMAND_RAM, VCPU_CTL_CREATE, VCPU_CTL_DISCARD_RAM,
        VCPU_CTL_KICK, VCPU_CTL_RAM_STATS, VCPU_CTL_SET_REGS, VCPU_CTL_SET_SREGS, VM_MEM_DEMAND, VM_MEM_EXEC, VM_MEM_READ, VM_MEM_WRITE,
    };
    const SIZE: u64 = 32 << 20;
    const RAM: u32 = VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC;
    const CODE: u64 = 0x1_0000;
    const BURST: u64 = 0x8_0000;
    const PAGES: u64 = 64;
    const VALUE: u32 = 0x1122_3344;
    const FAR: u64 = SIZE - mm::PAGE_SIZE;
    const HOLE: u64 = 4 << 20;
    const HALT: u64 = 6 << 20;

    static WRITER: AtomicU32 = AtomicU32::new(0);
    fn run_writer(vm: usize) {
        let mut run = VcpuRunState::default();
        while WRITER.load(Ordering::Acquire) == 0 {
            if hv::vm_vcpu_run(vm as u32, 1, &mut run).is_err() || run.exit_reason != VcpuExitReason::Interrupted as u32 {
                WRITER.store(u32::MAX, Ordering::Release);
            }
        }
    }
    fn resident(vm: u32) -> Result<u64, HalError> {
        let mut stats = HvRamStats::default();
        ctl(vm, 0, VCPU_CTL_RAM_STATS, &mut stats)?;
        if stats.configured_bytes != SIZE { return Err(HalError::InvalidArg); }
        Ok(stats.resident_bytes / mm::PAGE_SIZE)
    }
    fn mapped(flags: u32) -> Result<(u32, u64, u64), HalError> {
        let vm = hv::vm_create(0)?;
        let free = mm::free_frames();
        let start = monotonic_ns();
        let result = hv::vm_map_mem(vm, 0, SIZE, flags);
        let ns = monotonic_ns() - start;
        let frames = free - mm::free_frames();
        if let Err(e) = result {
            hv::vm_destroy(vm)?;
            return Err(e);
        }
        Ok((vm, frames as u64, ns))
    }

    if hv::query_caps().features & HV_FEAT_DEMAND_RAM == 0 {
        kprintln!("[hv] hv_demand_ram: skip (no nested paging)");
        return Ok(());
    }
    hv::ensure_current_cpu_ready()?;
    let me = sched::current_core();
    let other = (0..percpu::cpu_count()).find(|&c| c != me && cpu(c).online.load(Ordering::Acquire) && cpu(c).role() == CoreRole::OsJit);
    // The zero block is permanent, so it must precede the leak baseline.
    hv::vm_destroy(mapped(RAM | VM_MEM_DEMAND)?.0)?;
    let frames = mm::free_frames();
    let (vm, eager_frames, eager_ns) = mapped(RAM)?;
    let eager_resident = resident(vm);
    hv::vm_destroy(vm)?;
    let (vm, demand_frames, demand_ns) = mapped(RAM | VM_MEM_DEMAND)?;
    let mut template = None;
    let mut clone = None;
    let result = (|| -> TestResult {
        check!(eager_resident? == SIZE / mm::PAGE_SIZE && eager_frames >= SIZE / mm::PAGE_SIZE, "eager RAM is not resident");
        check!(resident(vm)? == 0 && demand_frames < 16, "untouched demand RAM took {} frames", demand_frames);
        let free = mm::free_frames();
        check!(word(vm, BURST)? == 0 && word(vm, FAR)? == 0 && mm::free_frames() == free, "a host read allocated");
        // The second and third 2 MiB of the guest's addresses are its RAM at 4 and 6 MiB.
        for (off, entry) in [(0x1000, 0x2023u64), (0x2000, 0x3023), (0x3000, 0xe3), (0x3008, HOLE | 0xe3), (0x3010, HALT | 0xe3)] {
            hv::vm_mem_write(vm, off, &entry.to_le_bytes())?;
        }
        hv::vm_mem_write(vm, CODE, &[
            0x89, 0x07, 0x48, 0x81, 0xc7, 0, 0x10, 0, 0, 0xe2, 0xf5, 0xf4, // store, add 4096, loop, hlt
        ])?;
        hv::vm_mem_write(vm, CODE + 16, &[0x89, 0x07, 0xeb, 0xfc])?; // store forever
        check!(resident(vm)? == 4, "host writes to 4 pages made {} resident", resident(vm)?);
        let mut sregs = hv_long_mode_sregs();
        let mut regs = VcpuRegs { rdi: BURST, rcx: PAGES, rax: u64::from(VALUE), rip: CODE, rsp: 0x1_f000, rflags: 2, ..VcpuRegs::default() };
        let start_cpu = |vm: u32, id: u32, regs: &mut VcpuRegs, sregs: &mut _| -> Result<(), HalError> {
            hv::vm_vcpu_ctl(vm, id, VCPU_CTL_CREATE, core::ptr::null_mut(), 0)?;
            ctl(vm, id, VCPU_CTL_SET_SREGS, sregs)?;
            ctl(vm, id, VCPU_CTL_SET_REGS, regs)
        };
        start_cpu(vm, 0, &mut regs, &mut sregs)?;
        let start = monotonic_ns();
        step(vm, 0, &mut VcpuRunState::default(), VcpuExitReason::Hlt)?;
        let touch_ns = monotonic_ns() - start;
        check!(resident(vm)? == 4 + PAGES, "guest writes made {} pages resident", resident(vm)?);

        // Untouched RAM executes, though no huge view of it may: zeroes are `add [rax], al`, up to
        // the HLT behind them.
        hv::vm_mem_write(vm, HALT, &[0xf4])?;
        ctl(vm, 0, VCPU_CTL_SET_REGS, &mut VcpuRegs { rip: HOLE - 16, rax: CODE + 0x800, ..regs })?;
        step(vm, 0, &mut VcpuRunState::default(), VcpuExitReason::Hlt)?;
        ctl(vm, 0, VCPU_CTL_DISCARD_RAM, &mut HvMemRange { gpa: HALT, len: mm::PAGE_SIZE })?;
        check!(resident(vm)? == 4 + PAGES, "a fetch from untouched RAM made {} pages resident", resident(vm)?);

        let burst = HvMemRange { gpa: BURST, len: PAGES * mm::PAGE_SIZE };
        for bad in [
            HvMemRange { len: 0, ..burst }, HvMemRange { gpa: BURST + 8, ..burst }, HvMemRange { len: 12, ..burst },
            HvMemRange { gpa: FAR, ..burst }, HvMemRange { gpa: SIZE, ..burst }, HvMemRange { gpa: u64::MAX & !0xfff, ..burst },
        ] {
            // A good range before a bad one must not be discarded either.
            check!(ctl(vm, 0, VCPU_CTL_DISCARD_RAM, &mut [burst, bad]) == Err(HalError::InvalidArg), "discarded {:#x}+{:#x}", bad.gpa, bad.len);
        }
        check!(word(vm, BURST)? == VALUE && resident(vm)? == 4 + PAGES, "a refused discard took pages");

        if let Some(core) = other {
            let mut writer = VcpuRegs { rip: CODE + 16, ..regs };
            start_cpu(vm, 1, &mut writer, &mut sregs)?;
            WRITER.store(0, Ordering::Release);
            let worker = sched::spawn(run_writer, vm as usize, Some(core)).ok_or_else(|| Reason::new(format_args!("cannot start guest writer")))?;
            let mut result = Ok(());
            let mut back = true;
            for _ in 0..32 {
                result = ctl(vm, 0, VCPU_CTL_DISCARD_RAM, &mut { burst });
                back = result.is_ok() && wait_until_ns(2_000_000_000, || word(vm, BURST) == Ok(VALUE));
                if !back { break; }
            }
            let alive = WRITER.swap(1, Ordering::AcqRel) == 0;
            let _ = hv::vm_vcpu_ctl(vm, 1, VCPU_CTL_KICK, core::ptr::null_mut(), 0);
            worker.join();
            result?;
            check!(back && alive, "a running vCPU lost its RAM to a discard");
            check!(resident(vm)? == 5, "discard under a writer left {} pages", resident(vm)?);
        }
        ctl(vm, 0, VCPU_CTL_DISCARD_RAM, &mut { burst })?;
        check!(resident(vm)? == 4 && word(vm, BURST)? == 0, "discard left pages or data");

        hv::vm_mem_write(vm, BURST, &VALUE.to_le_bytes())?;
        template = Some(hv::vm_freeze(vm)?);
        let free = mm::free_frames();
        let id = hv::vm_clone(vm)?;
        clone = Some(id);
        check!(resident(id)? == 0 && free - mm::free_frames() < 32, "a clone paid for holes");
        check!(word(id, BURST)? == VALUE && word(id, FAR)? == 0, "a clone lost RAM or a hole");
        start_cpu(id, 0, &mut regs, &mut sregs)?;
        step(id, 0, &mut VcpuRunState::default(), VcpuExitReason::Hlt)?;
        // AMD-V counts the guest's page walks as writes, so its three tables may be copied too.
        let tables = resident(id)?.wrapping_sub(PAGES);
        check!(tables == 0 || tables == 3, "a clone's writes made {} pages resident", resident(id)?);
        ctl(id, 0, VCPU_CTL_DISCARD_RAM, &mut { burst })?;
        check!(resident(id)? == tables && word(id, BURST)? == 0 && word(vm, BURST)? == VALUE, "a clone's discard reached the template");
        kprintln!("[hv] demand_ram: {} MiB eager frames={} ns={} demand frames={} ns={} guest_first_touch pages={} ns={}",
            SIZE >> 20, eager_frames, eager_ns, demand_frames, demand_ns, PAGES, touch_ns);
        Ok(())
    })();
    if let Some(id) = clone { hv::vm_destroy(id)?; }
    match template {
        Some(id) => hv::vm_template_drop(id)?,
        None => hv::vm_destroy(vm)?,
    }
    result?;
    let after = mm::free_frames();
    check!(after == frames, "demand RAM frames {} -> {}", frames, after);
    Ok(())
}

/// Every cached VMCB group that a caller can change between two runs reaches the guest, a CR8 the
/// guest wrote survives the exit, and a record in an unknown layout is refused.
fn hv_vmcb_clean_and_xstate_format_ok(_bi: &BootInfo) -> TestResult {
    use crate::arch::x86_64::vmm as hv;
    use hv_guest::{ctl, step};
    use makepad_os_core::hv::{
        HvBackendKind, VcpuExitReason, VcpuRegs, VcpuRunState, VcpuSregs, VcpuXstate, VCPU_CTL_CREATE, VCPU_CTL_GET_REGS, VCPU_CTL_GET_SREGS,
        VCPU_CTL_GET_XSTATE, VCPU_CTL_SET_REGS, VCPU_CTL_SET_SREGS, VCPU_CTL_SET_XSTATE, VM_MEM_EXEC, VM_MEM_READ, VM_MEM_WRITE, XSTATE_FORMAT_FXSAVE,
    };
    const CODE: u64 = 0x1_0000;
    const DATA: u64 = 0x2_0000;

    if hv::query_caps().backend != HvBackendKind::AmdSvm as u32 { return Ok(()); }
    hv::ensure_current_cpu_ready()?;
    let vm = hv::vm_create(0)?;
    let result = (|| -> TestResult {
        hv::vm_map_mem(vm, 0, 2 << 20, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC)?;
        // Two roots over the same tables: identity, one 2 MiB page.
        for (at, entry) in [(0x1000, 0x2023u64), (0x6000, 0x2023), (0x2000, 0x3023), (0x3000, 0xe3)] {
            hv::vm_mem_write(vm, at, &entry.to_le_bytes())?;
        }
        hv::vm_mem_write(vm, CODE, &[
            0x0f, 0x20, 0xd0, 0x0f, 0x20, 0xe3, 0x0f, 0x20, 0xd9, // mov rax,cr2 / rbx,cr4 / rcx,cr3
            0x0f, 0x21, 0xfa, 0x8c, 0xde, 0x44, 0x0f, 0x20, 0xc7, // mov rdx,dr7 / esi,ds / rdi,cr8
            0x0f, 0x01, 0x0c, 0x25, 0, 0, 2, 0, 0xf4, // sidt [DATA] / hlt
        ])?;
        hv::vm_mem_write(vm, CODE + 0x100, &[0x44, 0x0f, 0x22, 0xc0, 0xf4])?; // mov cr8,rax / hlt
        hv::vm_vcpu_ctl(vm, 0, VCPU_CTL_CREATE, core::ptr::null_mut(), 0)?;
        let mut state = VcpuXstate::default();
        ctl(vm, 0, VCPU_CTL_GET_XSTATE, &mut state)?;
        let look = |sregs: &VcpuSregs, dr7: u64| -> TestResult {
            let mut regs = VcpuRegs { rip: CODE, rsp: 0x1_f000, rflags: 2, ..VcpuRegs::default() };
            ctl(vm, 0, VCPU_CTL_SET_REGS, &mut regs)?;
            step(vm, 0, &mut VcpuRunState::default(), VcpuExitReason::Hlt)?;
            ctl(vm, 0, VCPU_CTL_GET_REGS, &mut regs)?;
            let mut idt = [0u8; 10];
            hv::vm_mem_read(vm, DATA, &mut idt)?;
            let idt = (u16::from_le_bytes(idt[..2].try_into().unwrap()), u64::from_le_bytes(idt[2..].try_into().unwrap()));
            check!((regs.rax, regs.rbx, regs.rcx, regs.rdx) == (sregs.cr2, sregs.cr4, sregs.cr3, dr7), "guest saw cr2 {:#x} cr4 {:#x} cr3 {:#x} dr7 {:#x}", regs.rax, regs.rbx, regs.rcx, regs.rdx);
            check!((regs.rsi as u16, regs.rdi, idt) == (sregs.ds.selector, sregs.cr8, (sregs.idt.limit, sregs.idt.base)), "guest saw ds {:#x} cr8 {:#x} idt {:#x?}", regs.rsi, regs.rdi, idt);
            Ok(())
        };
        let mut a = hv_long_mode_sregs();
        ctl(vm, 0, VCPU_CTL_SET_SREGS, &mut a)?;
        look(&a, state.dr7)?;
        look(&a, state.dr7)?;
        let mut b = VcpuSregs { cr2: 0x1234, cr3: 0x6000, cr4: a.cr4 | 8, cr8: 5, ..a };
        b.ds.selector = 0x20;
        (b.idt.base, b.idt.limit) = (0x7000, 0xff);
        ctl(vm, 0, VCPU_CTL_SET_SREGS, &mut b)?;
        state.dr7 |= 1 << 8;
        ctl(vm, 0, VCPU_CTL_SET_XSTATE, &mut state)?;
        look(&b, state.dr7)?;

        let mut regs = VcpuRegs { rip: CODE + 0x100, rax: 9, rsp: 0x1_f000, rflags: 2, ..VcpuRegs::default() };
        ctl(vm, 0, VCPU_CTL_SET_REGS, &mut regs)?;
        step(vm, 0, &mut VcpuRunState::default(), VcpuExitReason::Hlt)?;
        let mut seen = VcpuSregs::default();
        ctl(vm, 0, VCPU_CTL_GET_SREGS, &mut seen)?;
        check!(seen.cr8 == 9, "CR8 written by the guest reads back as {}", seen.cr8);
        b.cr8 = 9;
        look(&b, state.dr7)?;

        let mut future = state;
        future._pad[0] = XSTATE_FORMAT_FXSAVE + 1;
        check!(ctl(vm, 0, VCPU_CTL_SET_XSTATE, &mut future) == Err(HalError::InvalidArg), "an unknown xstate layout was accepted");
        Ok(())
    })();
    hv::vm_destroy(vm)?;
    result
}

/// Two fresh nested guests exercise a single monitor-owned endpoint. The
/// BAR is accessed by guest instructions. The monitor walks the actual
/// guest-built VT-d and interrupt tables for every device transaction.
fn hv_pci_assignment(bi: &BootInfo) -> TestResult {
    use crate::arch::x86_64::vmm as hv;
    use makepad_os_core::hv::{
        HvPciCtl, HvPciInfo, HvSharedFrame, VcpuExitReason, VcpuRegs, VcpuRunState,
        VCPU_CTL_ALLOC_FRAME, VCPU_CTL_CREATE, VCPU_CTL_PCI_CLAIM, VCPU_CTL_PCI_COMMAND,
        VCPU_CTL_PCI_QUERY, VCPU_CTL_PCI_RELEASE, VCPU_CTL_PCI_WAIT, VCPU_CTL_SET_REGS,
        VCPU_CTL_SET_SREGS, VM_MEM_EXEC, VM_MEM_READ, VM_MEM_WRITE,
    };
    use makepad_os_core::pci::{assignment, PCI_COMMAND};
    use hv_guest::{ctl, step, word};

    if bi.boot_flags & BOOT_FLAG_KVM == 0 { return Ok(()); }
    let Some(index) = (0..pci::count()).find(|&n| pci::info(n).is_ok_and(|d|
        (d.vendor_id, d.device_id) == (0x1b36, 0x4d47))) else { return Ok(()) };
    let request = HvPciInfo { index, ..Default::default() };
    let mut previous = 0;
    let mut baseline = None;
    const RAM: u64 = 2 << 20;
    const CODE: u64 = 0x1_0000;
    const DATA: u64 = 0x2_0000;
    const RECORD: u64 = 0x3_0000;
    for value in [0x1122_3344u32, 0x5566_7788] {
        let mut probe = request;
        ctl(0, 0, VCPU_CTL_PCI_QUERY, &mut probe)?;
        check!(probe.token == 0 && probe.device.bars[0].phys == assignment::LOW_WINDOW.start,
            "unexpected PCI probe");
        let vm = hv::vm_create(0)?;
        hv::vm_map_mem(vm, 0, RAM, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC)?;
        let mut info = request;
        ctl(vm, 0, VCPU_CTL_PCI_CLAIM, &mut info)?;
        let token = info.token;
        let bar = info.device.bars[0].phys;
        check!(token != 0 && token != previous && info.vectors == 2 && info.device == probe.device,
            "bad PCI grant");
        check!(ctl(0, 0, VCPU_CTL_PCI_QUERY, &mut request.clone()).is_err(), "assigned card advertised");
        check!(pci::enable_device(index, true, false).is_err() && pci::map_bar(index, 0, false).is_err()
            && pci::config_write32(index, PCI_COMMAND, 0).is_err() && pci::stop_device(index).is_err(),
            "host accessed an assigned card");
        check!(pci::passthrough::begin_kexec().is_none(), "kexec during PCI assignment");
        check!(hv::vm_freeze(vm).is_err() && hv::vm_destroy(vm).is_err(), "detached live PCI backing");
        check!(hv::vm_map_mem(vm, RAM, mm::PAGE_SIZE, VM_MEM_READ | VM_MEM_WRITE).is_err()
            && word(vm, bar).is_err() && hv::vm_mem_write(vm, bar, &[0; 4]).is_err(),
            "mutable RAM layout or BAR reachable as RAM");
        let mut frame = HvSharedFrame { len: mm::PAGE_SIZE, ..Default::default() };
        check!(ctl(vm, 0, VCPU_CTL_ALLOC_FRAME, &mut frame).is_err(), "assigned VM imported a pin");
        let mut foreign = HvPciCtl { token: if previous == 0 { token + 1 } else { previous }, ..Default::default() };
        check!(ctl(vm, 0, VCPU_CTL_PCI_COMMAND, &mut foreign).is_err()
            && ctl(vm, 0, VCPU_CTL_PCI_RELEASE, &mut foreign).is_err(), "unowned PCI control");

        // Four-level long mode. The second 2 MiB page maps the BAR uncached.
        for (off, entry) in [(0x1000, 0x2023u64), (0x2000, 0x3023), (0x3000, 0xe3), (0x3008, bar | 0xfb)] {
            hv::vm_mem_write(vm, off, &entry.to_le_bytes())?;
        }
        hv::vm_mem_write(vm, CODE, &[
            0x8b, 0x07, 0x89, 0x06,                   // signature
            0x8b, 0x47, 4, 0x89, 0x46, 4,            // target after reset
            0x8b, 0x47, 12, 0x89, 0x46, 8,           // status after reset
            0x89, 0x57, 4, 0x89, 0x4f, 8,            // valid DMA from EDX and ECX
            0x8b, 0x47, 12, 0x89, 0x46, 12,
            0x89, 0x5f, 4, 0x89, 0x4f, 8,            // out-of-range DMA from EBX
            0x8b, 0x47, 12, 0x89, 0x46, 16,
            0x89, 0x8f, 0, 0x20, 0, 0,               // MSI-X table must trap
            0x8b, 0x87, 0, 0x30, 0, 0,               // PBA must trap
            0xf4,
        ])?;
        hv::vm_vcpu_ctl(vm, 0, VCPU_CTL_CREATE, core::ptr::null_mut(), 0)?;
        ctl(vm, 0, VCPU_CTL_SET_SREGS, &mut hv_long_mode_sregs())?;
        ctl(vm, 0, VCPU_CTL_SET_REGS, &mut VcpuRegs {
            rip: CODE, rsp: 0x1_f000, rflags: 2, rdi: RAM, rsi: RECORD,
            rdx: DATA, rcx: u64::from(value), rbx: 2 * RAM, ..Default::default()
        })?;
        let mut owner = HvPciCtl { token, value: 6, ..Default::default() };
        ctl(vm, 0, VCPU_CTL_PCI_COMMAND, &mut owner)?;
        let mut run = VcpuRunState::default();
        step(vm, 0, &mut run, VcpuExitReason::MmioWrite)?;
        check!(run.gpa_or_port == bar + 0x2000 && run.data == u64::from(value) && run.access_size == 4,
            "physical MSI-X table exposed");
        step(vm, 0, &mut run, VcpuExitReason::MmioRead)?;
        check!(run.gpa_or_port == bar + 0x3000 && run.access_size == 4, "physical PBA exposed");
        run.data = 0;
        run.complete_pending = 1;
        step(vm, 0, &mut run, VcpuExitReason::Hlt)?;
        check!(word(vm, RECORD)? == 0x4d50_4755 && word(vm, RECORD + 4)? == 0
            && word(vm, RECORD + 8)? == 0, "missing or unreset GPU");
        check!(word(vm, RECORD + 12)? == 1 && word(vm, RECORD + 16)? == 2
            && word(vm, DATA)? == value, "bad VT-d DMA or protection result");
        pci::passthrough::await_test_irq(vm)?;
        owner.value = 0;
        ctl(vm, 0, VCPU_CTL_PCI_WAIT, &mut owner)?;
        check!(owner.value == 1, "wrong MSI-X delivery");
        owner.value = 0;
        ctl(vm, 0, VCPU_CTL_PCI_RELEASE, &mut owner)?;
        check!(ctl(vm, 0, VCPU_CTL_PCI_WAIT, &mut owner).is_err()
            && ctl(vm, 0, VCPU_CTL_PCI_COMMAND, &mut owner).is_err()
            && hv::vm_vcpu_run(vm, 0, &mut run).is_err(), "retired PCI guest resumed");
        check!(pci::config_read32(index, PCI_COMMAND)? & 6 == 0 && pci::passthrough::begin_kexec().is_some(),
            "PCI function did not return quiescent");
        hv::vm_destroy(vm)?;
        previous = token;
        // The first pass establishes permanent host mappings for the MSI-X table.
        let free = mm::free_frames();
        check!(free == *baseline.get_or_insert(free), "PCI guest leaked frames on rebind");
        kprintln!("[hv] exclusive PCI guest {:#x} passed DMA, denial, MSI-X, reset and reclaim", value);
    }
    Ok(())
}

/// Runs the in-kernel hypervisor self-test suite (skips cleanly when CPUID lacks SVM/VMX).
pub fn hv_smoke_test(bi: &BootInfo) -> bool {
    run_one("hv_guest_ram_vma_unmappable_guard", hv_guest_ram_vma_unmappable_guard, bi)
        && run_one("hv_selftest_microguest_svm_or_vmx", hv_selftest_microguest_svm_or_vmx, bi)
        && run_one("hv_snapshot_cow", hv_snapshot_cow, bi)
        && run_one("hv_demand_ram", hv_demand_ram, bi)
        && run_one("hv_vmcb_clean_and_xstate_format_ok", hv_vmcb_clean_and_xstate_format_ok, bi)
        && run_one("hv_pci_assignment", hv_pci_assignment, bi)
}

/// Hard-RT threads created and destroyed at run time, under each SMT policy (Gate A).
const RT_TESTS: [(&str, fn(&BootInfo) -> TestResult); 3] = [
    ("rt_dynamic_park_sibling_lifecycle_ok", rt_dynamic_park_sibling_lifecycle_ok),
    ("rt_dynamic_pair_corun_lifecycle_ok", rt_dynamic_pair_corun_lifecycle_ok),
    ("smt_disable_global_ok", smt_disable_global_ok),
];

const TESTS: [(&str, fn(&BootInfo) -> TestResult); 20] = [
    ("boot_gdt_idt_ok", boot_gdt_idt_ok),
    ("mm_buddy_and_slab_ok", mm_buddy_and_slab_ok),
    ("vmm_sparse_reservations_grow_and_merge", vmm_sparse_reservations_grow_and_merge),
    ("wx_dual_view_jit_emit_and_exec_ok", wx_dual_view_jit_emit_and_exec_ok),
    ("wx_write_to_rx_page_faults_cleanly", wx_write_to_rx_page_faults_cleanly),
    ("smp_4_cores_online_ok", smp_4_cores_online_ok),
    ("futex_wake_cross_core_ok", futex_wake_cross_core_ok),
    ("xstate_switch_and_handover_ok", xsave::xstate_switch_and_handover_ok),
    ("test_x86_tlb_shootdown_under_klock_contention_no_deadlock", test_x86_tlb_shootdown_under_klock_contention_no_deadlock),
    ("test_x86_3core_arena_free_shootdown_cross_klock", test_x86_3core_arena_free_shootdown_cross_klock),
    ("test_futex_wait_unmapped_addr_returns_efault_no_panic", test_futex_wait_unmapped_addr_returns_efault_no_panic),
    ("test_futex_wait_demand_paged_addr_faults_before_bucket_lock", test_futex_wait_demand_paged_addr_faults_before_bucket_lock),
    ("test_futex_wait_concurrent_unmap_no_deadlock", test_futex_wait_concurrent_unmap_no_deadlock),
    ("test_futex_sub_ms_timeout", test_futex_sub_ms_timeout),
    ("executive_timer_one_shot_ok", executive_timer_one_shot_ok),
    ("rt_core_no_ipi_and_in_rt_mode_trap_ok", rt_core_no_ipi_and_in_rt_mode_trap_ok),
    ("hard_rt_remote_free_no_lock_contention_ok", hard_rt_remote_free_no_lock_contention_ok),
    ("console_write_max_irq_off_latency_ok", console_write_max_irq_off_latency_ok),
    ("console_fatal_write_without_begin_preserves_live_cores_ok", console_fatal_write_without_begin_preserves_live_cores_ok),
    ("gop_framebuffer_draw_ok", gop_framebuffer_draw_ok),
];

/// The bare-metal platform: clocks, console, memory above 4 GiB, the bus tree, core roles and
/// the IOMMU.
const PLATFORM_TESTS: [(&str, fn(&BootInfo) -> TestResult); 7] = [
    ("time_sources_agree_within_1pct_ok", time_sources_agree_within_1pct_ok),
    ("serial_absent_or_stalled_never_blocks_ok", serial_absent_or_stalled_never_blocks_ok),
    ("console_ring_wraps_and_fatal_reclaims_ok", console_ring_wraps_and_fatal_reclaims_ok),
    ("mm_alloc_above_4g_and_dma_below_4g_ok", mm_alloc_above_4g_and_dma_below_4g_ok),
    ("pci_bridge_walk_parent_windows_and_bar64_ok", pci_bridge_walk_parent_windows_and_bar64_ok),
    ("smp_rt_sibling_parked_ok", smp_rt_sibling_parked_ok),
    ("iommu_translation_off_ok", iommu_translation_off_ok),
];

fn run_one(name: &str, test: fn(&BootInfo) -> TestResult, bi: &BootInfo) -> bool {
    match test(bi) {
        Ok(()) => {
            kprintln!("[PASS] {}", name);
            true
        }
        Err(reason) => {
            kprintln!("[FAIL] {}: {}", name, reason.as_str());
            false
        }
    }
}

const STORE_NONE: u8 = 0;
const STORE_WRITTEN: u8 = 1;
const STORE_KEXEC_OK: u8 = 2;
const STORE_COLD_OK: u8 = 3;
const NET_NONE: u8 = 0;
const NET_GATEWAY_OK: u8 = 1;
const NET_COMMIT_OK: u8 = 2;
static STORE_RESULT: AtomicU8 = AtomicU8::new(STORE_NONE);
static NET_RESULT: AtomicU8 = AtomicU8::new(NET_NONE);

/// The tests of the devices this machine has.
fn run_devices(bi: &BootInfo) -> bool {
    if virtio_blk::is_up() {
        // The key is on the disk from an earlier epoch or run, or this epoch writes it.
        let (name, test, result): (&str, fn(&BootInfo) -> TestResult, u8) = match store::with(|s| s.stat_kv(STORE_KEY)) {
            Ok(Some(_)) if bi.boot_flags & BOOT_FLAG_KEXEC != 0 => ("virtio_blk_store_kexec_persistence_ok", virtio_blk_store_persistence_ok, STORE_KEXEC_OK),
            Ok(Some(_)) => ("virtio_blk_store_cold_boot_persistence_ok", virtio_blk_store_persistence_ok, STORE_COLD_OK),
            _ => ("virtio_blk_store_write_ok", virtio_blk_store_write_ok, STORE_WRITTEN),
        };
        if !run_one(name, test, bi) {
            return false;
        }
        STORE_RESULT.store(result, Ordering::Release);
        if !run_one("virtio_blk_reset_ladder_recovers_ok", virtio_blk_reset_ladder_recovers_ok, bi) {
            return false;
        }
    }
    if virtio_net::is_up() {
        if !run_one("virtio_net_arp_icmp_gateway_ok", virtio_net_arp_icmp_gateway_ok, bi) {
            return false;
        }
        NET_RESULT.store(NET_GATEWAY_OK, Ordering::Release);
        if bi.boot_flags & BOOT_FLAG_TRIAL_BOOT != 0 && virtio_blk::is_up() {
            if !run_one("virtio_net_udp_ping_pstore_and_commit_slot_ok", virtio_net_udp_ping_pstore_and_commit_slot_ok, bi) {
                return false;
            }
            NET_RESULT.store(NET_COMMIT_OK, Ordering::Release);
        }
    }
    // Each PCIe driver tests itself on the device this machine has; without one it says nothing.
    let hooks: [(&str, fn(&BootInfo) -> Option<bool>); 3] = [("dev_nvme_selftest_ok", nvme::selftest), ("dev_r8125_selftest_ok", r8125::selftest), ("dev_xhci_selftest_ok", xhci::selftest)];
    for (name, hook) in hooks {
        match hook(bi) {
            Some(true) => kprintln!("[PASS] {}", name),
            Some(false) => {
                kprintln!("[FAIL] {}", name);
                return false;
            }
            None => {}
        }
    }
    true
}

/// Runs every test in order; false at the first failure.
pub fn run(bi: &BootInfo) -> bool {
    let passed = TESTS.iter().all(|&(name, test)| run_one(name, test, bi))
        && RT_TESTS.iter().all(|&(name, test)| run_one(name, test, bi))
        && (bi.boot_flags & BOOT_FLAG_KEXEC == 0 || run_one("kexec_hot_swap_ok", kexec_hot_swap_ok, bi))
        && run_one("vmm_demand_paged_vma_and_large_heap_ok", vmm_demand_paged_vma_and_large_heap_ok, bi)
        && run_one("vmm_vma_protect_wx_lazy_hold_commits_zero_frames", vmm_vma_protect_wx_lazy_hold_commits_zero_frames, bi)
        && run_one("vmm_pt_reclamation_and_virtio_input_ok", vmm_pt_reclamation_and_virtio_input_ok, bi)
        && run_one("dma_coherent_alloc_free_zero_leak_ok", dma_coherent_alloc_free_zero_leak_ok, bi)
        && run_one("pci_mmio_huge_and_msix_bounds_ok", pci_mmio_huge_and_msix_bounds_ok, bi)
        && PLATFORM_TESTS.iter().all(|&(name, test)| run_one(name, test, bi))
        && hv_smoke_test(bi)
        && run_devices(bi);
    if !passed { crate::dev::console::flush_serial_bounded(50_000_000); }
    passed
}

/// The lines a test harness greps for: the first as Slice 0 printed it, the second for what
/// came after.
pub fn print_verdict(bi: &BootInfo) {
    kprintln!(
        "MAKEPADOS_SLICE1A_KERNEL: vma=ok blk={} store={} net={} epoch={}",
        if virtio_blk::is_up() { "ok" } else { "none" },
        ["none", "written", "kexec_ok", "cold_ok"][STORE_RESULT.load(Ordering::Acquire) as usize],
        ["none", "gateway_ok", "commit_ok"][NET_RESULT.load(Ordering::Acquire) as usize],
        bi.boot_epoch
    );
    kprintln!(
        "MAKEPADOS_SLICE0_PASS: cpus={} wx=ok futex=ok rt_no_ipi=ok gop=ok kexec={} epoch={}",
        percpu::cpu_count(),
        if bi.boot_flags & BOOT_FLAG_KEXEC != 0 { "ok" } else { "none" },
        bi.boot_epoch
    );
    crate::dev::console::flush_serial_bounded(50_000_000);
}
