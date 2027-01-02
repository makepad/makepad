//! The thread control block. A thread owns a guarded kernel stack and a TLS base (`FS_BASE`,
//! which belongs to Relax's thread-local fast path; the kernel's own per-CPU data is on GS).
//!
//! A thread of the resident JIT image (`Thread::new_jit`) differs in three ways. Its stack is
//! large and demand-paged, with the image's thread-local block and thread control block at its
//! top, where `FS_BASE` points. It has a second stack on which its faults are handed to the
//! image. And it has a name, a ring of timer samples and a pending-kick flag for the image's
//! own thread library.

use super::policy::{INTERACTIVE, NORMAL, NOTHING};
use crate::arch::x86_64::context::{self, FpuState};
use crate::arch::x86_64::RankedKLock;
use crate::mm::vmm;
use makepad_os_usb_class::telemetry::ThreadClock;
use alloc::boxed::Box;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use makepad_os_core::abi::{CORE_PREF_ANY, JIT_FAULT_STACK, JIT_STACK_DEFAULT, JIT_STACK_MAX, JIT_STACK_MIN, JIT_TCB_CANARY, JIT_TCB_SELF, JIT_TCB_SIZE, JIT_TCB_STACK_HI, JIT_TCB_STACK_LO, JIT_TCB_TID};
use makepad_os_core::elf::ElfTlsInfo;
use makepad_os_core::lockdep::rank;

pub const THREAD_STACK_SIZE: usize = 64 << 10;
/// Runs wherever an OsJit core is free.
pub const AFFINITY_ANY: u32 = u32::MAX;

/// On a CPU, or about to be (selected by a scheduler).
pub const STATE_RUNNING: u8 = 0;
/// In a runqueue.
pub const STATE_READY: u8 = 1;
/// Has decided to sleep but is still running: a wake-up now simply cancels the sleep.
pub const STATE_BLOCKING: u8 = 2;
/// Asleep, in no runqueue, until a wake-up.
pub const STATE_BLOCKED: u8 = 3;
/// Finished; never runs again.
pub const STATE_DEAD: u8 = 4;

/// A JIT thread somebody will join.
pub const LIFE_JOINABLE: u8 = 0;
/// Nobody joins it: it is freed by the reaper once it has ended.
pub const LIFE_DETACHED: u8 = 1;
/// Ended, waiting for its joiner.
pub const LIFE_ENDED: u8 = 2;
/// Ended and detached: the reaper's.
pub const LIFE_ZOMBIE: u8 = 3;

pub const THREAD_NAME_MAX: usize = 64;
pub const SAMPLE_RING: usize = 64;

/// The last `SAMPLE_RING` timer samples of one thread: where it was (`pc`) and its frame
/// pointer, taken by the tick of the core it runs on, read by whoever drains them. One writer
/// (the tick, interrupts off) and one reader at a time; a full ring drops the new sample.
pub struct SampleRing {
    slots: [[AtomicU64; 2]; SAMPLE_RING],
    written: AtomicU32,
    read: AtomicU32,
}

impl SampleRing {
    const fn new() -> Self {
        Self { slots: [const { [AtomicU64::new(0), AtomicU64::new(0)] }; SAMPLE_RING], written: AtomicU32::new(0), read: AtomicU32::new(0) }
    }

    /// From the timer tick. Cost: two loads and three stores.
    pub fn push(&self, pc: u64, fp: u64) {
        let written = self.written.load(Ordering::Relaxed);
        if written.wrapping_sub(self.read.load(Ordering::Acquire)) as usize == SAMPLE_RING {
            return;
        }
        let slot = &self.slots[written as usize % SAMPLE_RING];
        slot[0].store(pc, Ordering::Relaxed);
        slot[1].store(fp, Ordering::Relaxed);
        self.written.store(written.wrapping_add(1), Ordering::Release);
    }

    /// Moves up to `out.len()` samples out, oldest first; returns how many.
    pub fn drain(&self, out: &mut [[u64; 2]]) -> usize {
        let mut read = self.read.load(Ordering::Relaxed);
        let written = self.written.load(Ordering::Acquire);
        let mut n = 0;
        while n < out.len() && read != written {
            let slot = &self.slots[read as usize % SAMPLE_RING];
            out[n] = [slot[0].load(Ordering::Relaxed), slot[1].load(Ordering::Relaxed)];
            read = read.wrapping_add(1);
            n += 1;
        }
        self.read.store(read, Ordering::Release);
        n
    }
}

/// What a thread of the resident JIT image has on top of a kernel thread.
pub struct JitThread {
    pub entry: extern "C" fn(*mut u8),
    pub arg: *mut u8,
    /// Top of the stack its faults are handed to the image on (`JIT_FAULT_STACK` bytes).
    pub fault_stack_top: u64,
    /// `LIFE_*`.
    pub life: AtomicU8,
    /// Somebody wants the image's fault hook to run on this thread (`FAULT_VEC_KICK`).
    pub kick_pending: AtomicBool,
    /// The futex word the thread sleeps on through the PAL, 0 when it does not.
    pub wait_addr: AtomicU64,
    /// CR2 of the fault being handed to the image, kept while its frame moves between stacks.
    pub fault_cr2: AtomicU64,
    pub name: RankedKLock<([u8; THREAD_NAME_MAX], usize), { rank::JIT_THREAD_NAME }>,
    pub samples: SampleRing,
}

pub struct Thread {
    /// FPU state while the thread is off its CPU; `switch_context` saves and loads it.
    pub fpu: UnsafeCell<FpuState>,
    pub tid: u64,
    /// Saved stack pointer; valid while the thread is off its CPU.
    pub sp: UnsafeCell<u64>,
    /// True from the moment a scheduler selects the thread until the core it ran on has left
    /// its stack. Nobody may run a thread, or free its stack, while this is set.
    pub on_cpu: AtomicBool,
    pub held_mutex_mask: AtomicU64,
    pub state: AtomicU8,
    pub affinity: u32,
    pub is_idle: bool,
    /// Its level (`policy`). Only the thread itself changes it, while it runs.
    pub level: AtomicU8,
    /// `CORE_PREF_*`.
    pub core_pref: AtomicU8,
    /// When it last became ready.
    pub ready_ns: AtomicU64,
    pub clock: ThreadClock,
    pub tls_base: AtomicU64,
    pub last_core: AtomicU32,
    /// 0 while the thread lives, 1 once it has returned from its entry (a futex word).
    pub exited: AtomicU32,
    pub entry: fn(usize),
    pub arg: usize,
    /// Runqueue link, owned by whichever runqueue lock holds the thread; once the thread is a
    /// zombie, the reaper's list link.
    pub next: UnsafeCell<*mut Thread>,
    pub jit: Option<JitThread>,
    stack_top: u64,
    stack_size: usize,
}

// A thread takes one page, with or without its AVX state: the largest slab class has one slot per
// page too.
const _: () = assert!(core::mem::size_of::<Thread>() <= 4096);

// The cells are guarded by the scheduler's rules above; a JIT thread's entry argument is the
// image's own pointer and only that thread's entry reads it.
unsafe impl Sync for Thread {}
unsafe impl Send for Thread {}

fn idle_entry(_: usize) {}

impl Thread {
    fn blank(tid: u64, entry: fn(usize), arg: usize, affinity: u32, core: u32) -> Self {
        Self {
            fpu: UnsafeCell::new(FpuState::INIT),
            tid,
            sp: UnsafeCell::new(0),
            on_cpu: AtomicBool::new(false),
            held_mutex_mask: AtomicU64::new(0),
            state: AtomicU8::new(STATE_READY),
            affinity,
            is_idle: false,
            level: AtomicU8::new(if affinity == AFFINITY_ANY { NORMAL } else { INTERACTIVE }),
            core_pref: AtomicU8::new(CORE_PREF_ANY as u8),
            ready_ns: AtomicU64::new(0),
            clock: ThreadClock::new(),
            tls_base: AtomicU64::new(0),
            last_core: AtomicU32::new(core),
            exited: AtomicU32::new(0),
            entry,
            arg,
            next: UnsafeCell::new(core::ptr::null_mut()),
            jit: None,
            stack_top: 0,
            stack_size: 0,
        }
    }

    /// The thread a core is already running when its scheduler starts: its boot context, which
    /// becomes that core's idle thread and keeps the boot stack.
    pub fn new_idle(tid: u64, core: u32) -> Box<Self> {
        let mut t = Self::blank(tid, idle_entry, 0, core, core);
        t.is_idle = true;
        t.level = AtomicU8::new(NOTHING);
        t.on_cpu = AtomicBool::new(true);
        t.state = AtomicU8::new(STATE_RUNNING);
        Box::new(t)
    }

    /// A new thread on a fresh guarded stack, ready for its first switch.
    pub fn new(tid: u64, entry: fn(usize), arg: usize, affinity: u32, core: u32) -> Option<Box<Self>> {
        let stack_top = vmm::alloc_kstack(THREAD_STACK_SIZE)?;
        let mut t = Self::blank(tid, entry, arg, affinity, core);
        t.stack_top = stack_top;
        t.stack_size = THREAD_STACK_SIZE;
        t.sp = UnsafeCell::new(unsafe { context::init_stack(stack_top) });
        crate::mm::try_box(t).ok()
    }

    /// A new thread of the resident JIT image, ready for its first switch.
    ///
    /// Its stack is `stack_size` bytes (0: `JIT_STACK_DEFAULT`; clamped to
    /// `[JIT_STACK_MIN, JIT_STACK_MAX]`), demand-paged, above a 64 KiB guard. On top of it
    /// (x86-64 TLS variant II) lie a copy of the image's thread-local template `tls` and,
    /// right above that, the thread control block `FS_BASE` points to: `fs:[0]` is the thread
    /// pointer itself. `canary` goes where a stack-protector build reads it.
    ///
    /// Cost: two reservations and four frames (the top of each stack); the template's copy
    /// faults its pages in. Nothing else is committed until the thread touches it.
    pub fn new_jit(tid: u64, entry: extern "C" fn(*mut u8), arg: *mut u8, stack_size: usize, tls: &ElfTlsInfo, canary: u64, life: u8, core: u32) -> Option<Box<Self>> {
        let stack_size = if stack_size == 0 { JIT_STACK_DEFAULT } else { stack_size.clamp(JIT_STACK_MIN, JIT_STACK_MAX) };
        // The block ends at the thread pointer and starts `block` bytes below it, where the
        // linker put the template's first byte relative to its (aligned) end.
        let align = tls.align.max(64);
        let block = (tls.vaddr + tls.memsz).next_multiple_of(tls.align.max(1)) - tls.vaddr;
        let tls_area = (block + JIT_TCB_SIZE as u64 + align).next_multiple_of(4096);
        let total = stack_size + tls_area as usize;
        let stack_top = vmm::alloc_demand_stack(total)?;
        let Some(fault_stack_top) = vmm::alloc_demand_stack(JIT_FAULT_STACK) else {
            vmm::free_demand_stack(stack_top, total);
            return None;
        };
        let tp = (stack_top - JIT_TCB_SIZE as u64) & !(align - 1);
        let stack_hi = (tp - block) & !0xFFF;
        let stack_lo = stack_top - total as u64;
        // The stack is zeroed memory nobody else can see yet: fill in the block and the TCB.
        unsafe {
            if tls.filesz != 0 {
                core::ptr::copy_nonoverlapping(tls.vaddr as *const u8, (tp - block) as *mut u8, tls.filesz as usize);
            }
            let tcb = tp as *mut u8;
            (tcb.add(JIT_TCB_SELF) as *mut u64).write(tp);
            (tcb.add(0x10) as *mut u64).write(tp); // where glibc keeps the same pointer again
            (tcb.add(JIT_TCB_CANARY) as *mut u64).write(canary);
            (tcb.add(JIT_TCB_TID) as *mut u64).write(tid);
            (tcb.add(JIT_TCB_STACK_LO) as *mut u64).write(stack_lo);
            (tcb.add(JIT_TCB_STACK_HI) as *mut u64).write(stack_hi);
        }
        let mut t = Self::blank(tid, idle_entry, 0, AFFINITY_ANY, core);
        t.stack_top = stack_top;
        t.stack_size = total;
        t.tls_base = AtomicU64::new(tp);
        t.sp = UnsafeCell::new(unsafe { context::init_stack(stack_hi) });
        t.jit = Some(JitThread {
            entry,
            arg,
            fault_stack_top,
            life: AtomicU8::new(life),
            kick_pending: AtomicBool::new(false),
            wait_addr: AtomicU64::new(0),
            fault_cr2: AtomicU64::new(0),
            name: RankedKLock::new(([0; THREAD_NAME_MAX], 0)),
            samples: SampleRing::new(),
        });
        crate::mm::try_box(t).ok()
    }

    /// The thread's own stack, `None` for one on its core's boot stack.
    pub fn stack_range(&self) -> Option<core::ops::Range<u64>> {
        (self.stack_top != 0).then(|| self.stack_top - self.stack_size as u64..self.stack_top)
    }

    /// Dead and off its CPU: nothing runs on its stack any more.
    pub fn is_finished(&self) -> bool {
        self.state.load(Ordering::Acquire) == STATE_DEAD && !self.on_cpu.load(Ordering::Acquire)
    }
}

impl Drop for Thread {
    fn drop(&mut self) {
        if let Some(jit) = &self.jit {
            vmm::free_demand_stack(self.stack_top, self.stack_size);
            vmm::free_demand_stack(jit.fault_stack_top, JIT_FAULT_STACK);
        } else if self.stack_top != 0 {
            vmm::free_kstack(self.stack_top, self.stack_size);
        }
    }
}
