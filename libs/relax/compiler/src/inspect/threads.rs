//! The process's threads as the OS sees them, and their stacks captured from another thread
//! without the owner (DESIGN.md §3).
//!
//! - `list()`: every thread: OS id, pthread handle, name, run state, CPU time.
//! - `capture(t)`: the thread's pcs, innermost first. macOS suspends it (Mach) and reads its
//!   registers; Windows suspends it too (SuspendThread + GetThreadContext); Linux and Android
//!   interrupt it with a real-time signal whose handler hands its registers over and waits until
//!   the walk is done. Either way the thread stands still while its stack is walked, and nothing
//!   is allocated or locked meanwhile (it may hold malloc's or the loader's lock): pcs go to a
//!   fixed array, names are looked up after it runs again.
//!
//! The walk: JIT code keeps frame pointers (every target); host code on macOS arm64 too (the
//! platform ABI) and on Android arm64 (frame records); host code on Linux x86_64 is stepped by
//! its DWARF CFI (cfi.rs), on Windows x64 by its PE unwind info (pe_unwind.rs). A program
//! thread's walk crosses the switch to its program stack (relax_base::stack::switch_return_pc).
//! Every memory read goes through a call that fails instead of faulting.

/// Most frames kept per stack.
pub const MAX_FRAMES: usize = 128;

#[derive(Debug)]
pub struct Thread {
    /// the OS's id: the Mach thread id (macOS), the tid (Linux), the thread id (Windows)
    pub os_id: u64,
    /// the pthread handle (what owner / waits name a thread by; Windows: the thread id); 0: not
    /// known yet
    pub handle: u64,
    pub name: String,
    /// running / runnable / waiting / stopped / uninterruptible / zombie
    pub state: &'static str,
    /// user + system CPU time
    pub cpu_ns: u64,
    /// macOS: the scheduling priority it runs at now, which its QoS sets (31 default, 20
    /// utility, 4 background, 37 user initiated, 47 user interactive); None elsewhere
    pub pri: Option<i32>,
    /// the stack's [lo, hi) when known (0, 0 otherwise)
    pub stack: (u64, u64),
    /// Linux: the syscall it blocks in (`/proc/.../syscall`): number, first argument (a futex
    /// wait's address), user sp and pc
    pub syscall: Option<(i64, u64, u64, u64)>,
    #[cfg(target_vendor = "apple")]
    port: u32,
}

/// A copy for reports: it does not own the Mach port (only the listed original releases it).
impl Clone for Thread {
    fn clone(&self) -> Thread {
        Thread {
            os_id: self.os_id,
            handle: self.handle,
            name: self.name.clone(),
            state: self.state,
            cpu_ns: self.cpu_ns,
            pri: self.pri,
            stack: self.stack,
            syscall: self.syscall,
            #[cfg(target_vendor = "apple")]
            port: 0,
        }
    }
}

/// A captured stack: raw pcs (the first is the interrupted instruction, the rest return
/// addresses) and, on arm64, the link register of the top frame (the caller of a leaf that has
/// no frame record of its own; kept when it names another fn than the frames around it).
pub struct Raw {
    pub pcs: [u64; MAX_FRAMES],
    pub n: usize,
    pub lr: u64,
    pub sp: u64,
    /// the thread's pthread handle as the thread itself reported it (Linux capture), else 0
    pub handle: u64,
    /// why the walk ended at the last frame when that frame is not the stack's outermost: the
    /// step to its caller could not be proven (a walk never guesses a caller)
    pub stop: Option<&'static str>,
    /// the return address the walk could not step into (`NOT_CODE`), else 0: the report names
    /// what maps it
    pub stop_at: u64,
}

impl Raw {
    pub fn new() -> Raw {
        Raw { pcs: [0; MAX_FRAMES], n: 0, lr: 0, sp: 0, handle: 0, stop: None, stop_at: 0 }
    }
    pub fn frames(&self) -> &[u64] {
        &self.pcs[..self.n]
    }
}

pub use imp::{each_thread, list, regs_now, tid_of_handle};
#[cfg(all(feature = "makepados", target_os = "linux"))]
pub use imp::capture_makepados;

/// A thread's CPU time on the performance and the efficiency cores (ns), where the OS splits it
/// (macOS on Apple silicon); None elsewhere, or once the thread ended.
pub fn core_ns(os_id: u64) -> Option<[u64; 2]> {
    #[cfg(target_os = "macos")]
    {
        imp::core_ns(os_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = os_id;
        None
    }
}

/// The kernel function a thread in uninterruptible sleep waits in (Linux: its `wchan`), for the
/// reports: its user stack ends at the system call, and only this names what it waits behind
/// (a disk that does not answer, a journal commit). A boot window that presented nothing for
/// 30 s had its open in `opendir`, in that state, with no word of why. None elsewhere, or when
/// the kernel does not say.
pub fn kernel_wait(os_id: u64) -> Option<String> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let w = std::fs::read_to_string(format!("/proc/self/task/{os_id}/wchan")).ok()?;
        let w = w.trim();
        (!w.is_empty() && w != "0").then(|| w.to_string())
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = os_id;
        None
    }
}
#[cfg(any(target_os = "linux", all(target_os = "android", target_arch = "aarch64")))]
pub(crate) use imp::capture_taken;

thread_local! {
    static SELF_ID: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The calling thread's OS id (cached per thread: no system call after the first).
pub fn self_os_id() -> u64 {
    SELF_ID
        .try_with(|c| {
            if c.get() == 0 {
                c.set(imp::self_os_id());
            }
            c.get()
        })
        .unwrap_or_else(|_| imp::self_os_id())
}

/// What thread `id` of this process has spent runnable, waiting for a core, in ns: Linux's
/// schedstat run_delay (/proc/self/task/<id>/schedstat, its second field; one small file). 0 once
/// it ended, and where the OS keeps no runnable time per thread (macOS, Windows).
pub fn waited_ns(id: u64) -> u64 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let stat = std::fs::read_to_string(format!("/proc/self/task/{id}/schedstat")).unwrap_or_default();
        stat.split_whitespace().nth(1).and_then(|ns| ns.parse().ok()).unwrap_or(0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = id;
        0
    }
}

/// Captures thread `t`'s stack (see the module comment). Never the calling thread: a thread that
/// suspends itself (macOS) never runs again, one that signals itself (Linux) waits for itself.
pub fn capture(t: &Thread, raw: &mut Raw) -> Result<(), &'static str> {
    raw.n = 0;
    // (not every capture learns these)
    raw.lr = 0;
    raw.sp = 0;
    raw.stop = None;
    raw.stop_at = 0;
    if t.os_id == self_os_id() {
        return Err("the calling thread (not captured)");
    }
    crate::inspect::activity::phase("capturing a stack of", t.os_id);
    let r = imp::capture(t, raw);
    crate::inspect::activity::phase("running", 0);
    r
}
#[cfg(target_os = "linux")]
pub use imp::Slot as HoldSlot;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use imp::{stack_hi_of_self, walk_regs_with};

/// The calling thread's own stack, every frame of it (host and JIT code, innermost first):
/// return addresses, the first one into this fn's caller. std::backtrace's capture
/// (inspect/backtrace.rs), on the running thread itself: frame records on arm64 and macOS (JIT
/// code keeps them on every target, host code by the platform ABI), and on x86_64 Linux and
/// Windows JIT frames by their records, host frames by their unwind tables (x64_walk). Reads stay
/// inside the thread's stack (the program stack while it runs on one: the walk ends at its
/// switch). Nothing where no walk exists.
#[inline(always)]
pub fn capture_self(out: &mut Vec<u64>) {
    capture_self_with(out, false);
}

#[inline(never)]
pub fn capture_self_with(out: &mut Vec<u64>, _nowait: bool) -> Option<&'static str> {
    let (lo, hi) = crate::os::fault::stack_bounds_of_self();
    #[cfg(any(target_arch = "aarch64", target_vendor = "apple"))]
    {
        let mut fp: u64;
        #[cfg(target_arch = "aarch64")]
        unsafe {
            std::arch::asm!("mov {}, x29", out(reg) fp)
        };
        #[cfg(target_arch = "x86_64")]
        unsafe {
            std::arch::asm!("mov {}, rbp", out(reg) fp)
        };
        // [fp] = the caller's fp, [fp + 8] = the return address (arm64e system code signs it: the
        // pointer authentication bits go)
        while hi != 0 && fp & 7 == 0 && fp >= lo && fp.saturating_add(16) <= hi {
            let ret = unsafe { *((fp + 8) as *const u64) };
            #[cfg(target_arch = "aarch64")]
            let ret = ret & 0x0000_ffff_ffff_ffff;
            if ret == 0 {
                break;
            }
            out.push(ret);
            let next = unsafe { *(fp as *const u64) };
            if next <= fp {
                break;
            }
            fp = next;
        }
        None
    }
    #[cfg(all(target_arch = "x86_64", any(target_os = "linux", windows)))]
    {
        let (rip, rsp, rbp, rbx): (u64, u64, u64, u64);
        let (r12, r13, r14, r15): (u64, u64, u64, u64);
        unsafe {
            std::arch::asm!("lea {0}, [rip]", "mov {1}, rsp", "mov {2}, rbp", "mov {3}, rbx", out(reg) rip, out(reg) rsp, out(reg) rbp, out(reg) rbx);
            std::arch::asm!("mov {0}, r12", "mov {1}, r13", "mov {2}, r14", "mov {3}, r15", out(reg) r12, out(reg) r13, out(reg) r14, out(reg) r15);
        }
        // the module index, built once (a refresh leaks the index it replaces: walks may still read it)
        if !super::cfi::covers(rip) {
            if _nowait { super::cfi::refresh_nowait(); } else { super::cfi::refresh(); }
        }
        #[allow(unused_mut)]
        let mut regs = super::cfi::Regs { rip, rsp, rbp: rbp.max(1), rbx, r12, r13, r14, r15, ..Default::default() };
        #[cfg(windows)]
        unsafe {
            std::arch::asm!("mov {0}, rsi", "mov {1}, rdi", out(reg) regs.rsi, out(reg) regs.rdi);
        }
        let _ = lo;
        // this thread's own stack: plain reads within [sp, top of stack)
        let read = |a: u64| -> Option<u64> { (a >= rsp && a % 8 == 0 && a.saturating_add(8) <= hi).then(|| unsafe { *(a as *const u64) }) };
        // (the first pc is this fn's own)
        let mut first = true;
        x64_walk::walk_each(&mut regs, &read, _nowait, &mut |pc| {
            if !first {
                out.push(pc);
            }
            first = false;
            true
        })
    }
    #[cfg(not(any(target_arch = "aarch64", target_vendor = "apple", all(target_arch = "x86_64", any(target_os = "linux", windows)))))]
    {
        let _ = (out, lo, hi);
        Some("no stack walk on this target")
    }
}

/// Pause: holds thread `tid` in its handler until `release_hold` (Linux).
#[cfg(target_os = "linux")]
pub fn hold_paused(tid: u64) -> Result<&'static HoldSlot, &'static str> {
    imp::hold(tid, imp::HOLD_PAUSE)
}

/// Whether thread `tid` stands still in its handler now. Linux.
#[cfg(target_os = "linux")]
pub fn is_held(tid: u64) -> bool {
    imp::held(tid).is_some()
}

#[cfg(target_os = "linux")]
pub fn release_hold(s: &HoldSlot) {
    imp::release(s)
}

/// Up to `len` bytes of this process's memory at `addr`, or None where it is not readable (a
/// read that fails instead of faulting: process_vm_readv / mach_vm_read_overwrite /
/// ReadProcessMemory).
pub fn read_mem(addr: u64, len: usize) -> Option<Vec<u8>> {
    #[cfg_attr(all(windows, not(target_arch = "x86_64")), allow(unused_mut))]
    let mut v = vec![0u8; len];
    if len == 0 {
        return Some(v);
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        extern "C" {
            fn syscall(n: i64, ...) -> i64;
            fn getpid() -> i32;
        }
        // process_vm_readv
        const SYS: i64 = if cfg!(target_arch = "aarch64") { 270 } else { 310 };
        let local = [v.as_mut_ptr() as usize, len];
        let remote = [addr as usize, len];
        let n = unsafe { syscall(SYS, getpid(), local.as_ptr(), 1u64, remote.as_ptr(), 1u64, 0u64) };
        (n == len as i64).then_some(v)
    }
    #[cfg(target_vendor = "apple")]
    {
        extern "C" {
            static mach_task_self_: u32;
            fn mach_vm_read_overwrite(task: u32, addr: u64, size: u64, data: u64, out: *mut u64) -> i32;
        }
        let mut got = 0u64;
        let r = unsafe { mach_vm_read_overwrite(mach_task_self_, addr, len as u64, v.as_mut_ptr() as u64, &mut got) };
        (r == 0 && got == len as u64).then_some(v)
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let mut got = 0usize;
        let ok = unsafe { makepad_windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(makepad_windows_sys::Win32::System::Threading::GetCurrentProcess(), addr as *const std::ffi::c_void, v.as_mut_ptr() as *mut std::ffi::c_void, len, Some(&mut got)) }.is_ok();
        (ok && got == len).then_some(v)
    }
    #[cfg(all(windows, not(target_arch = "x86_64")))]
    {
        let _ = addr;
        None
    }
}

/// Pause: suspend / resume of one thread (macOS: Mach; Windows x64: SuspendThread; suspends
/// nest); its run state (macOS).
#[cfg(target_vendor = "apple")]
pub use imp::{resume, running, suspend};
#[cfg(all(windows, target_arch = "x86_64"))]
pub use imp::{resume, suspend};

/// Walks frame records from `fp` (fp rule: [fp] = caller's fp, [fp+8] = return address), appending
/// to `raw` until the chain ends, leaves the stack upwards order or `raw` is full.
#[cfg(target_vendor = "apple")]
fn walk_fp(raw: &mut Raw, mut fp: u64, read: &dyn Fn(u64) -> Option<u64>) {
    while raw.n < MAX_FRAMES && fp != 0 && fp % 8 == 0 {
        let (Some(ra), Some(next)) = (read(fp + 8), read(fp)) else { break };
        if ra == 0 {
            break;
        }
        // pointer authentication bits (arm64e system libraries)
        let ra = ra & 0x0000_ffff_ffff_ffff;
        raw.pcs[raw.n] = ra;
        raw.n += 1;
        // records go up the stack, except across the program stack's switch (its frame record is
        // on the thread's own stack, the callee's on the segment)
        if next <= fp && ra != crate::stack::switch_return_pc() {
            break;
        }
        fp = next;
    }
}

#[cfg(target_vendor = "apple")]
mod imp {
    use super::{Raw, Thread};

    type Port = u32;
    extern "C" {
        static mach_task_self_: Port;
        fn task_threads(task: Port, list: *mut *mut Port, count: *mut u32) -> i32;
        fn thread_info(t: Port, flavor: u32, out: *mut u32, count: *mut u32) -> i32;
        fn thread_suspend(t: Port) -> i32;
        fn thread_resume(t: Port) -> i32;
        fn thread_get_state(t: Port, flavor: i32, state: *mut u32, count: *mut u32) -> i32;
        fn mach_port_deallocate(task: Port, name: Port) -> i32;
        fn vm_deallocate(task: Port, addr: usize, size: usize) -> i32;
        fn mach_vm_read_overwrite(task: Port, addr: u64, size: u64, data: u64, out: *mut u64) -> i32;
        fn mach_thread_self() -> Port;
        fn pthread_get_stackaddr_np(t: usize) -> *mut u8;
        fn pthread_get_stacksize_np(t: usize) -> usize;
        fn pthread_from_mach_thread_np(t: Port) -> usize;
    }
    const THREAD_IDENTIFIER_INFO: u32 = 4;
    const THREAD_EXTENDED_INFO: u32 = 5;

    fn task() -> Port {
        unsafe { mach_task_self_ }
    }

    /// The calling thread's Mach thread id.
    /// (macOS lists the handle with each thread already)
    pub fn tid_of_handle(_h: u64) -> Option<u64> {
        None
    }

    pub fn self_os_id() -> u64 {
        let port = unsafe { mach_thread_self() };
        let id = ident(port).0;
        unsafe { mach_port_deallocate(task(), port) };
        id
    }

    /// (thread id, pthread handle)
    fn ident(port: Port) -> (u64, u64) {
        let mut info = [0u32; 6];
        let mut count = 6u32;
        if unsafe { thread_info(port, THREAD_IDENTIFIER_INFO, info.as_mut_ptr(), &mut count) } != 0 {
            return (0, 0);
        }
        let w = |k: usize| (info[2 * k] as u64) | ((info[2 * k + 1] as u64) << 32);
        (w(0), w(1))
    }

    pub fn list() -> Vec<Thread> {
        let mut out = Vec::new();
        let mut ports: *mut Port = std::ptr::null_mut();
        let mut count = 0u32;
        if unsafe { task_threads(task(), &mut ports, &mut count) } != 0 {
            return out;
        }
        for i in 0..count as usize {
            let port = unsafe { *ports.add(i) };
            // THREAD_IDENTIFIER_INFO's thread_handle is the thread's TSD base, not its pthread_t:
            // the handle the rest of Relax names threads by comes from libpthread
            let os_id = ident(port).0;
            let handle = unsafe { pthread_from_mach_thread_np(port) } as u64;
            let (mut name, mut state, mut cpu_ns, mut pri) = (String::new(), "?", 0u64, None);
            if let Some(ext) = extended(port) {
                cpu_ns = ext_cpu_ns(&ext);
                pri = Some(ext[9] as i32);
                state = match ext[6] {
                    1 => "running",
                    2 => "stopped",
                    3 => "waiting",
                    4 => "uninterruptible",
                    5 => "halted",
                    _ => "?",
                };
                name = ext_name(&ext);
            }
            let stack = if handle != 0 {
                let hi = unsafe { pthread_get_stackaddr_np(handle as usize) } as u64;
                let size = unsafe { pthread_get_stacksize_np(handle as usize) } as u64;
                (hi.saturating_sub(size), hi)
            } else {
                (0, 0)
            };
            out.push(Thread { os_id, handle, name, state, cpu_ns, pri, stack, syscall: None, port });
        }
        unsafe { vm_deallocate(task(), ports as usize, count as usize * 4) };
        out
    }

    /// thread_extended_info: user/system ns, cpu usage, policy, run state, flags, interruptible,
    /// cur/base/max priority, name[64]
    fn extended(port: Port) -> Option<[u32; 28]> {
        let mut ext = [0u32; 28];
        let mut n = 28u32;
        (unsafe { thread_info(port, THREAD_EXTENDED_INFO, ext.as_mut_ptr(), &mut n) } == 0).then_some(ext)
    }

    /// A thread's CPU on the performance and the efficiency cores, ns: PROC_PIDTHREADCOUNTS gives
    /// per performance level (0 the performance cores, then the efficiency cores) its
    /// instructions, cycles, user and system time (mach units) and energy. None on a chip with
    /// one level, an OS without the call, or a thread that ended.
    #[cfg(target_os = "macos")]
    pub fn core_ns(os_id: u64) -> Option<[u64; 2]> {
        extern "C" {
            fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut u8, size: i32) -> i32;
            fn mach_timebase_info(info: *mut [u32; 2]) -> i32;
        }
        const PROC_PIDTHREADCOUNTS: i32 = 34;
        const LEVEL: usize = 40;
        let mut tb = [0u32; 2];
        if unsafe { mach_timebase_info(&mut tb) } != 0 || tb[1] == 0 {
            return None;
        }
        let mut buf = [0u8; 8 + 4 * LEVEL];
        let n = unsafe { proc_pidinfo(std::process::id() as i32, PROC_PIDTHREADCOUNTS, os_id, buf.as_mut_ptr(), buf.len() as i32) };
        let levels = (u16::from_ne_bytes([buf[0], buf[1]]) as usize).min(4);
        if n < (8 + 2 * LEVEL) as i32 || levels < 2 {
            return None;
        }
        let at = |o: usize| u64::from_ne_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3], buf[o + 4], buf[o + 5], buf[o + 6], buf[o + 7]]);
        let time = |level: usize| at(8 + level * LEVEL + 16) + at(8 + level * LEVEL + 24);
        let ns = |t: u64| (t as u128 * tb[0] as u128 / tb[1] as u128) as u64;
        Some([ns(time(0)), ns((1..levels).map(time).sum())])
    }

    fn ext_cpu_ns(ext: &[u32; 28]) -> u64 {
        let w = |k: usize| (ext[2 * k] as u64) | ((ext[2 * k + 1] as u64) << 32);
        w(0) + w(1)
    }

    fn ext_name(ext: &[u32; 28]) -> String {
        let bytes: Vec<u8> = ext[12..28].iter().flat_map(|w| w.to_ne_bytes()).collect();
        let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..len]).into_owned()
    }

    /// Each thread of the task now, cheaply (`instrument::runtime_cpu_ns` reads them on every look
    /// a test takes): its Mach thread id, and on demand its name and its CPU (ns; None once it
    /// ended), each one thread_info.
    pub fn each_thread(mut f: impl FnMut(u64, &dyn Fn() -> String, &dyn Fn() -> Option<u64>)) {
        let mut ports: *mut Port = std::ptr::null_mut();
        let mut count = 0u32;
        if unsafe { task_threads(task(), &mut ports, &mut count) } != 0 {
            return;
        }
        for i in 0..count as usize {
            let port = unsafe { *ports.add(i) };
            let id = ident(port).0;
            if id != 0 {
                f(id, &|| extended(port).map_or_else(String::new, |e| ext_name(&e)), &|| extended(port).map(|e| ext_cpu_ns(&e)));
            }
            unsafe { mach_port_deallocate(task(), port) };
        }
        unsafe { vm_deallocate(task(), ports as usize, count as usize * 4) };
    }

    impl Drop for Thread {
        fn drop(&mut self) {
            if self.port != 0 {
                unsafe { mach_port_deallocate(task(), self.port) };
            }
        }
    }

    /// Is the thread on a CPU now (THREAD_BASIC_INFO run state)? The profiler samples only these.
    pub fn running(t: &Thread) -> bool {
        // thread_basic_info: user_time(2), system_time(2), cpu_usage, policy, run_state, ...
        let mut info = [0u32; 10];
        let mut n = 10u32;
        t.port != 0 && unsafe { thread_info(t.port, 3, info.as_mut_ptr(), &mut n) } == 0 && info[6] == 1
    }

    pub fn suspend(t: &Thread) -> bool {
        t.port != 0 && t.os_id != super::self_os_id() && unsafe { thread_suspend(t.port) } == 0
    }

    pub fn resume(t: &Thread) {
        if t.port != 0 {
            unsafe { thread_resume(t.port) };
        }
    }

    /// Reads 8 bytes of this process's memory; None where nothing is mapped (a Mach call: it
    /// fails instead of faulting, and takes no user-space lock).
    fn read(addr: u64) -> Option<u64> {
        let mut v = 0u64;
        let mut got = 0u64;
        let r = unsafe { mach_vm_read_overwrite(task(), addr, 8, &mut v as *mut u64 as u64, &mut got) };
        (r == 0 && got == 8).then_some(v)
    }

    pub fn capture(t: &Thread, raw: &mut Raw) -> Result<(), &'static str> {
        raw.n = 0;
        // ARM_THREAD_STATE64 (flavor 6): x0..x28, fp, lr, sp, pc, cpsr, pad = 68 words
        let mut st = [0u32; 68];
        let mut count = 68u32;
        unsafe {
            if thread_suspend(t.port) != 0 {
                return Err("thread_suspend failed (the thread ended)");
            }
            let r = thread_get_state(t.port, 6, st.as_mut_ptr(), &mut count);
            if r == 0 {
                let w = |k: usize| (st[2 * k] as u64) | ((st[2 * k + 1] as u64) << 32);
                let strip = |a: u64| a & 0x0000_ffff_ffff_ffff;
                raw.pcs[0] = strip(w(32));
                raw.n = 1;
                raw.lr = strip(w(30));
                raw.sp = w(31);
                super::walk_fp(raw, w(29), &read);
            }
            thread_resume(t.port);
            if r != 0 {
                return Err("thread_get_state failed");
            }
        }
        Ok(())
    }

    /// The thread's pc, frame pointer and callee-saved integer registers (x19..x28 as the panic
    /// trampoline's block holds them: indices 2..), read while it is suspended.
    pub fn regs_now(t: &Thread) -> Option<(u64, u64, Vec<(usize, u64)>)> {
        let mut st = [0u32; 68];
        let mut count = 68u32;
        unsafe {
            if thread_suspend(t.port) != 0 {
                return None;
            }
            let r = thread_get_state(t.port, 6, st.as_mut_ptr(), &mut count);
            thread_resume(t.port);
            if r != 0 {
                return None;
            }
        }
        let w = |k: usize| (st[2 * k] as u64) | ((st[2 * k + 1] as u64) << 32);
        let ints = (19..=28).map(|r| (2 + (r - 19), w(r))).collect();
        Some((w(32) & 0x0000_ffff_ffff_ffff, w(29), ints))
    }
}

#[cfg(any(target_os = "linux", all(target_os = "android", target_arch = "aarch64")))]
mod imp {
    use super::{Raw, Thread};
    use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering::{AcqRel, Acquire, Relaxed, Release}};

    extern "C" {
        fn syscall(n: i64, ...) -> i64;
        fn getpid() -> i32;
        fn pthread_self() -> usize;
        fn sigaction(sig: i32, act: *const SigAction, old: *mut SigAction) -> i32;
        fn __libc_current_sigrtmin() -> i32;
        fn __libc_current_sigrtmax() -> i32;
    }
    #[cfg(target_arch = "x86_64")]
    const SYS_GETTID: i64 = 186;
    #[cfg(target_arch = "x86_64")]
    const SYS_TGKILL: i64 = 234;
    #[cfg(target_arch = "x86_64")]
    const SYS_FUTEX: i64 = 202;
    #[cfg(target_arch = "x86_64")]
    const SYS_PROCESS_VM_READV: i64 = 310;
    #[cfg(target_arch = "aarch64")]
    const SYS_GETTID: i64 = 178;
    #[cfg(target_arch = "aarch64")]
    const SYS_TGKILL: i64 = 131;
    #[cfg(target_arch = "aarch64")]
    const SYS_FUTEX: i64 = 98;
    #[cfg(target_arch = "aarch64")]
    const SYS_PROCESS_VM_READV: i64 = 270;

    /// glibc's struct sigaction
    #[cfg(not(target_os = "android"))]
    #[repr(C)]
    struct SigAction {
        handler: usize,
        mask: [u64; 16],
        flags: i32,
        pad: i32,
        restorer: usize,
    }
    #[cfg(not(target_os = "android"))]
    fn sig_action(handler: usize, flags: i32) -> SigAction {
        SigAction { handler, mask: [0; 16], flags, pad: 0, restorer: 0 }
    }

    /// bionic's struct sigaction (LP64)
    #[cfg(target_os = "android")]
    #[repr(C)]
    struct SigAction {
        flags: i32,
        pad: i32,
        handler: usize,
        mask: u64,
        restorer: usize,
    }
    #[cfg(target_os = "android")]
    fn sig_action(handler: usize, flags: i32) -> SigAction {
        SigAction { flags, pad: 0, handler, mask: 0, restorer: 0 }
    }

    pub fn self_os_id() -> u64 {
        unsafe { syscall(SYS_GETTID) as u64 }
    }

    /// The tid of the thread whose pthread handle is `h`: the C library keeps it in its thread
    /// descriptor (glibc `struct pthread`, bionic `pthread_internal_t`: next, prev, tid), which the
    /// handle points to, at a fixed offset, found once by checking the calling thread's own
    /// descriptor. None when the layout is not the expected one.
    pub fn tid_of_handle(h: u64) -> Option<u64> {
        static OFF: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
        #[cfg(all(not(target_os = "android"), target_arch = "x86_64"))]
        const OFFSETS: [u64; 4] = [0x2d0, 0x2d0 + 8, 0x2c0, 0x2e0];
        #[cfg(all(not(target_os = "android"), target_arch = "aarch64"))]
        const OFFSETS: [u64; 4] = [0xd0, 0xd8, 0xc8, 0xe0];
        #[cfg(target_os = "android")]
        const OFFSETS: [u64; 1] = [16];
        let off = (*OFF.get_or_init(|| {
            let me = unsafe { pthread_self() } as u64;
            let tid = self_os_id();
            OFFSETS.into_iter().find(|&o| read(me + o).map_or(false, |v| v as u32 as u64 == tid))
        }))?;
        if h == 0 {
            return None;
        }
        read(h + off).map(|v| v as u32 as u64).filter(|&t| t != 0)
    }

    pub fn list() -> Vec<Thread> {
        let mut out = Vec::new();
        let Ok(dir) = std::fs::read_dir("/proc/self/task") else { return out };
        let tick_ns = 1_000_000_000 / 100; // USER_HZ
        for e in dir.flatten() {
            let Some(tid) = e.file_name().to_str().and_then(|s| s.parse::<u64>().ok()) else { continue };
            let base = format!("/proc/self/task/{}", tid);
            let name = std::fs::read_to_string(format!("{}/comm", base)).unwrap_or_default().trim_end().to_string();
            let stat = std::fs::read_to_string(format!("{}/stat", base)).unwrap_or_default();
            // after the ")" that ends the name: state, then fields 4.. ; utime is field 14
            let rest = stat.rsplit_once(')').map(|x| x.1).unwrap_or("");
            let f: Vec<&str> = rest.split_whitespace().collect();
            let state = match f.first().copied() {
                Some("R") => "running",
                Some("S") => "waiting",
                Some("D") => "uninterruptible",
                Some("T") | Some("t") => "stopped",
                Some("Z") => "zombie",
                _ => "?",
            };
            let num = |k: usize| f.get(k).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
            let cpu_ns = (num(11) + num(12)) * tick_ns;
            let syscall = read_syscall(tid);
            out.push(Thread { os_id: tid, handle: 0, name, state, cpu_ns, pri: None, stack: (0, 0), syscall });
        }
        out.sort_unstable_by_key(|t| t.os_id);
        out
    }

    /// Each thread of the process now, cheaply (`instrument::runtime_cpu_ns` reads them on every
    /// look a test takes): its tid from one read of /proc/self/task, and on demand its name
    /// (`comm`) and its CPU (its thread CPU clock, ns; None once it ended). `list` reads three
    /// files per thread, and a thread's `syscall` file waits for the thread to come off its CPU:
    /// on a loaded box a look cost the app's UI thread milliseconds. The directory stays open
    /// (rewound for each look: no path walk) and its entries are read in place, nothing allocated
    /// per thread.
    pub fn each_thread(mut f: impl FnMut(u64, &dyn Fn() -> String, &dyn Fn() -> Option<u64>)) {
        extern "C" {
            fn opendir(path: *const std::ffi::c_char) -> *mut std::ffi::c_void;
            fn readdir64(dir: *mut std::ffi::c_void) -> *const u8;
            fn rewinddir(dir: *mut std::ffi::c_void);
        }
        // the open stream (its address; 0 until the first look); its lock keeps one walk at a time on it
        static DIR: relax_session::sync::Mutex<usize> = relax_session::sync::Mutex::new(0);
        let mut dir = DIR.lock().unwrap_or_else(|e| e.into_inner());
        if *dir == 0 {
            *dir = unsafe { opendir(c"/proc/self/task".as_ptr()) } as usize;
            if *dir == 0 {
                return;
            }
        } else {
            unsafe { rewinddir(*dir as *mut std::ffi::c_void) };
        }
        loop {
            let e = unsafe { readdir64(*dir as *mut std::ffi::c_void) };
            if e.is_null() {
                break;
            }
            // dirent64: ino (8), off (8), reclen (2), type (1), then the name, NUL-terminated
            let name = unsafe { std::ffi::CStr::from_ptr(e.add(19).cast()) }.to_bytes();
            let Some(tid) = (!name.is_empty() && name.iter().all(u8::is_ascii_digit)).then(|| name.iter().fold(0u64, |t, &b| t * 10 + (b - b'0') as u64)) else { continue };
            f(tid, &|| std::fs::read_to_string(format!("/proc/self/task/{tid}/comm")).unwrap_or_default().trim_end().to_string(), &|| thread_clock_ns(tid));
        }
    }

    /// Thread `tid`'s CPU time in ns, read from its CPU clock (the kernel's
    /// MAKE_THREAD_CPUCLOCK(tid, CPUCLOCK_SCHED), the clock pthread_getcpuclockid names): one call,
    /// no file. None once it ended.
    fn thread_clock_ns(tid: u64) -> Option<u64> {
        #[repr(C)]
        struct Ts {
            s: i64,
            ns: i64,
        }
        extern "C" {
            fn clock_gettime(id: i32, ts: *mut Ts) -> i32;
        }
        let id = ((!(tid as u32)) << 3) as i32 | 6;
        let mut ts = Ts { s: 0, ns: 0 };
        (unsafe { clock_gettime(id, &mut ts) } == 0).then(|| ts.s as u64 * 1_000_000_000 + ts.ns as u64)
    }

    /// `/proc/self/task/<tid>/syscall`: "nr a1..a6 sp pc" while it blocks in a syscall
    fn read_syscall(tid: u64) -> Option<(i64, u64, u64, u64)> {
        let s = std::fs::read_to_string(format!("/proc/self/task/{}/syscall", tid)).ok()?;
        let w: Vec<&str> = s.split_whitespace().collect();
        if w.len() < 9 {
            return None;
        }
        let n = w[0].parse::<i64>().ok()?;
        let hex = |x: &str| u64::from_str_radix(x.trim_start_matches("0x"), 16).ok();
        Some((n, hex(w[1])?, hex(w[7])?, hex(w[8])?))
    }

    // ---- holds: a thread stands still in the capture signal's handler
    //
    // A slot per held thread. State: 0 free; 1 asked (signal sent); 5 the handler claimed it;
    // 2 registers ready, the thread waits; 3 released by the inspector; 4 the handler left;
    // 6 a pause's hold declined (the thread is inside the compiler's front end).
    // A capture uses a slot for the time of one walk; `pause` keeps slots until `resume`.
    const SLOTS: usize = 256;
    pub struct Slot {
        state: AtomicU32,
        tid: AtomicI32,
        /// x86_64: rip, rsp, rbp, rbx, r12, r13, r14, r15; arm64: pc, sp, fp, lr, -, -, -, -;
        /// then the pthread handle
        regs: [AtomicU64; 9],
        /// HOLD_CAPTURE (one walk, at most 5 s), HOLD_PAUSE (until `resume`, at most 10 minutes).
        mode: AtomicU32,
    }
    static HOLDS: [Slot; SLOTS] = [const { Slot { state: AtomicU32::new(0), tid: AtomicI32::new(0), regs: [const { AtomicU64::new(0) }; 9], mode: AtomicU32::new(0) } }; SLOTS];
    pub const HOLD_CAPTURE: u32 = 0;
    pub const HOLD_PAUSE: u32 = 1;
    static SIGNAL: AtomicI32 = AtomicI32::new(0);

    fn futex_wait(w: &AtomicU32, val: u32, ms: u64) {
        let ts = [(ms / 1000) as i64, ((ms % 1000) * 1_000_000) as i64];
        unsafe { syscall(SYS_FUTEX, w.as_ptr(), 0 | 128, val, ts.as_ptr()) }; // FUTEX_WAIT_PRIVATE
    }

    fn futex_wake(w: &AtomicU32) {
        unsafe { syscall(SYS_FUTEX, w.as_ptr(), 1 | 128, i32::MAX) }; // FUTEX_WAKE_PRIVATE
    }

    /// The capture signal's handler, on the interrupted thread: hand over the registers, stand
    /// still until released (a capture's walk, or a pause until `resume`). Async-signal-safe:
    /// atomics and futex syscalls only.
    extern "C" fn on_capture(_sig: i32, _info: *mut u8, uc: *mut u8) {
        unsafe {
            let tid = syscall(SYS_GETTID) as i32;
            // the slot asked for this thread (a late signal of a capture that gave up finds none)
            let Some(slot) = HOLDS.iter().find(|h| h.tid.load(Acquire) == tid && h.state.compare_exchange(1, 5, AcqRel, Relaxed).is_ok()) else { return };
            // A pause for a report or an inspection holds no thread inside the compiler's front
            // end (instrument::pause_lets_front_readers_go): it runs on, and the pause's sweep
            // holds it once it has left. (Atomics and a thread-local count: async-signal-safe.)
            if slot.mode.load(Relaxed) == HOLD_PAUSE && crate::inspect::instrument::pause_lets_front_readers_go() && crate::jit::front_reads_held() > 0 {
                slot.state.store(6, Release);
                futex_wake(&slot.state);
                return;
            }
            #[cfg(target_arch = "x86_64")]
            {
                let gregs = uc.add(40) as *const u64;
                // REG_RIP 16, REG_RSP 15, REG_RBP 10, REG_RBX 11, REG_R12..R15 4..7
                for (k, g) in [16usize, 15, 10, 11, 4, 5, 6, 7].iter().enumerate() {
                    slot.regs[k].store(*gregs.add(*g), Relaxed);
                }
            }
            #[cfg(target_arch = "aarch64")]
            {
                let (pc, sp, fp, lr) = crate::os::fault::regs(uc);
                for (k, v) in [pc, sp, fp, lr].into_iter().enumerate() {
                    slot.regs[k].store(v, Relaxed);
                }
            }
            slot.regs[8].store(pthread_self() as u64, Relaxed);
            slot.state.store(2, Release);
            futex_wake(&slot.state);
            // a capture's hold is bounded (an inspector that died mid-walk must not stop this
            // thread forever); a pause's lasts until resume, or 10 minutes
            let limit = if slot.mode.load(Relaxed) == HOLD_PAUSE { 600 } else { 5 };
            let t0 = std::time::Instant::now();
            loop {
                if slot.state.load(Acquire) != 2 {
                    break;
                }
                if t0.elapsed().as_secs() >= limit {
                    break;
                }
                futex_wait(&slot.state, 2, 100);
            }
            slot.state.store(4, Release);
            futex_wake(&slot.state);
        }
    }

    /// Asks thread `tid` to stand still in its handler; Some(slot) once its registers are in,
    /// None when it did not answer in time (signals blocked, uninterruptible, ended).
    pub fn hold(tid: u64, mode: u32) -> Result<&'static Slot, &'static str> {
        if tid == super::self_os_id() {
            return Err("the calling thread (not held)");
        }
        let sig = install();
        if sig == 0 {
            return Err("no free real-time signal for stack capture");
        }
        let Some(slot) = HOLDS.iter().find(|h| h.state.compare_exchange(0, 1, AcqRel, Relaxed).is_ok()) else { return Err("too many held threads") };
        slot.mode.store(mode, Relaxed);
        slot.tid.store(tid as i32, Release);
        if unsafe { syscall(SYS_TGKILL, getpid(), tid as i32, sig) } != 0 {
            slot.tid.store(0, Relaxed);
            slot.state.store(0, Release);
            return Err("the thread ended");
        }
        let t0 = std::time::Instant::now();
        loop {
            match slot.state.load(Acquire) {
                2 => return Ok(slot),
                6 => {
                    slot.tid.store(0, Relaxed);
                    slot.mode.store(HOLD_CAPTURE, Relaxed);
                    slot.state.store(0, Release);
                    return Err("inside the compiler's front end (held once it has left)");
                }
                1 if t0.elapsed().as_millis() >= 250 => {
                    if slot.state.compare_exchange(1, 0, AcqRel, Relaxed).is_ok() {
                        slot.tid.store(0, Relaxed);
                        return Err("no answer in 250 ms (signals blocked or uninterruptible)");
                    }
                }
                st @ (1 | 5) => futex_wait(&slot.state, st, 10),
                _ => return Err("capture handshake lost"),
            }
        }
    }

    /// Lets a held thread go and waits until it left its handler.
    pub fn release(slot: &Slot) {
        slot.state.store(3, Release);
        futex_wake(&slot.state);
        let t1 = std::time::Instant::now();
        while slot.state.load(Acquire) == 3 && t1.elapsed().as_millis() < 1000 {
            futex_wait(&slot.state, 3, 10);
        }
        slot.tid.store(0, Relaxed);
        slot.mode.store(HOLD_CAPTURE, Relaxed);
        // (a free slot keeps none of the thread's registers: they name its stack and its heap)
        for r in &slot.regs {
            r.store(0, Relaxed);
        }
        slot.state.store(0, Release);
    }

    /// The slot holding `tid` now (a paused thread), if any.
    pub fn held(tid: u64) -> Option<&'static Slot> {
        HOLDS.iter().find(|h| h.tid.load(Acquire) == tid as i32 && h.state.load(Acquire) == 2)
    }

    /// A paused thread's pc, frame pointer and callee-saved integer registers (x86_64: rbx,
    /// r12..r15 as the panic trampoline's block holds them: indices 2..6). None for a thread
    /// blocked in a syscall: a pause never signals one (its stack stands still while it blocks),
    /// and the syscall's sp and pc do not give its frame pointer.
    pub fn regs_now(t: &Thread) -> Option<(u64, u64, Vec<(usize, u64)>)> {
        let slot = held(t.os_id)?;
        let r = |k: usize| slot.regs[k].load(Relaxed);
        #[cfg(target_arch = "x86_64")]
        return Some((r(0), r(2), (3..8).map(|k| (k - 1, r(k))).collect()));
        #[cfg(not(target_arch = "x86_64"))]
        return Some((r(0), r(2), Vec::new()));
    }

    #[cfg(target_arch = "x86_64")]
    fn walk_slot(slot: &Slot, raw: &mut Raw) {
        let r = |k: usize| slot.regs[k].load(Relaxed);
        let mut regs = super::super::cfi::Regs { rip: r(0), rsp: r(1), rbp: r(2), rbx: r(3), r12: r(4), r13: r(5), r14: r(6), r15: r(7) };
        raw.handle = r(8);
        raw.sp = regs.rsp;
        walk(raw, &mut regs);
    }

    /// The program took signal `sig` for its own action (os/progsig.rs): when that is the capture
    /// signal, the capture moves to the next real-time signal nobody handles. Async-signal-safe.
    pub fn capture_taken(sig: i32) {
        if SIGNAL.load(Relaxed) == sig {
            SIGNAL.store(0, Relaxed);
            install();
        }
    }

    /// Installs the capture signal's handler (once, on the inspect thread's start): the first
    /// real-time signal from SIGRTMIN+6 nobody handles. Returns the signal number.
    pub fn install() -> i32 {
        let s = SIGNAL.load(Relaxed);
        if s != 0 {
            return s;
        }
        unsafe {
            let (lo, hi) = (__libc_current_sigrtmin(), __libc_current_sigrtmax());
            for sig in (lo + 6)..=hi {
                let mut old = sig_action(0, 0);
                if sigaction(sig, std::ptr::null(), &mut old) != 0 || old.handler != 0 {
                    continue;
                }
                // SA_SIGINFO | SA_RESTART | SA_ONSTACK: interrupted syscalls resume
                let act = sig_action(on_capture as *const () as usize, 4 | 0x1000_0000 | 0x0800_0000);
                if sigaction(sig, &act, std::ptr::null_mut()) == 0 {
                    SIGNAL.store(sig, Relaxed);
                    return sig;
                }
            }
        }
        0
    }

    /// Reads 8 bytes of this process's memory; None where nothing is mapped (process_vm_readv
    /// fails instead of faulting).
    fn read(addr: u64) -> Option<u64> {
        let mut v = 0u64;
        let local = [&mut v as *mut u64 as usize, 8usize];
        let remote = [addr as usize, 8usize];
        let n = unsafe { syscall(SYS_PROCESS_VM_READV, getpid(), local.as_ptr(), 1u64, remote.as_ptr(), 1u64, 0u64) };
        (n == 8).then_some(v)
    }

    /// Why a walk of a thread blocked in a syscall ends where its frame pointer is needed (each
    /// `Raw::stop` says why the walk ends at its last frame: "walk stops at <pc>: <why>").
    pub const BLOCKED_NO_FP: &str = "its caller is found through the frame pointer, which a thread blocked in a syscall does not give (it is walked from the syscall's sp and pc only, not signalled)";

    pub fn capture(t: &Thread, raw: &mut Raw) -> Result<(), &'static str> {
        raw.n = 0;
        // a paused thread already stands still in its handler: walked from the registers it was
        // interrupted with (its own syscall now is the handler's futex wait: a walk from there
        // has to step through the signal frame, and lost the program frames beyond it)
        if let Some(slot) = held(t.os_id) {
            walk_slot(slot, raw);
            return Ok(());
        }
        // a thread blocked in a syscall is never signalled (third-party code may not retry an
        // EINTR; an audio thread must not be held): its stack stands still while it blocks, so
        // it is walked from the syscall's sp and pc, and the walk is kept if it still blocks
        // there afterwards
        if t.state != "running" {
            if let Some((nr, a0, sp, pc)) = read_syscall(t.os_id) {
                walk_blocked(raw, sp, pc);
                if read_syscall(t.os_id) == Some((nr, a0, sp, pc)) {
                    return Ok(());
                }
                raw.n = 0;
                raw.stop = None;
                raw.stop_at = 0;
            }
        }
        let slot = hold(t.os_id, HOLD_CAPTURE)?;
        walk_slot(slot, raw);
        release(slot);
        Ok(())
    }

    /// Walk a PAL thread selected by the resident host under the inspect capture lock.
    /// The shim delivers the existing capture signal with PC, SP and FP. Its guarded
    /// read is the named process_vm_readv export, and the image has no procfs.
    #[cfg(all(feature = "makepados", target_os = "linux"))]
    pub fn capture_makepados(tid: u64) -> Result<Raw, &'static str> {
        if tid == 0 || tid > i32::MAX as u64 { return Err("unrepresentable thread id") }
        if tid == super::self_os_id() { return Err("the calling thread") }
        // Consult the loader only before the other thread stands still.
        let here = capture_makepados as *const () as usize as u64;
        #[cfg(target_arch = "aarch64")]
        let image = crate::inspect::symbols::text_of(here);
        #[cfg(target_arch = "x86_64")]
        if !crate::inspect::cfi::covers(here) { crate::inspect::cfi::refresh_nowait(); }

        struct Resume(&'static Slot);
        impl Drop for Resume {
            fn drop(&mut self) { release(self.0); }
        }
        let resume;
        let slot = if let Some(slot) = held(tid) {
            slot
        } else {
            resume = Resume(hold(tid, HOLD_CAPTURE)?);
            resume.0
        };
        let reg = |i: usize| slot.regs[i].load(Relaxed);
        let mut raw = Raw::new();
        raw.handle = reg(8);
        raw.sp = reg(1);
        let read = crate::os::fault::read_word_checked;
        #[cfg(target_arch = "x86_64")]
        {
            let mut regs = crate::inspect::cfi::Regs { rip: reg(0), rsp: raw.sp, rbp: reg(2), ..Default::default() };
            super::x64_walk::walk_with(&mut raw, &mut regs, &read);
        }
        #[cfg(target_arch = "aarch64")]
        {
            raw.pcs[0] = reg(0);
            raw.n = 1;
            let code = |ret: u64| {
                let pc = ret.wrapping_sub(1);
                image.is_some_and(|(lo, hi)| (lo..hi).contains(&pc)) || crate::jit::in_jit_code(pc)
            };
            super::arm64_walk::walk_checked(&mut raw, reg(2), &code, &read);
        }
        if slot.state.load(Acquire) != 2 { return Err("capture expired during the stack walk") }
        if raw.n == 0 || raw.pcs[0] == 0 { return Err("no interrupted instruction") }
        Ok(raw)
    }

    /// A thread blocked in a syscall: walked from the syscall's sp and pc.
    #[cfg(target_arch = "x86_64")]
    fn walk_blocked(raw: &mut Raw, sp: u64, pc: u64) {
        let mut regs = super::super::cfi::Regs { rip: pc, rsp: sp, ..Default::default() };
        raw.sp = sp;
        walk(raw, &mut regs);
    }

    /// A held thread: its pc, then its frame records from fp (lr: the caller of a leaf).
    #[cfg(target_arch = "aarch64")]
    fn walk_slot(slot: &Slot, raw: &mut Raw) {
        let r = |k: usize| slot.regs[k].load(Relaxed);
        raw.handle = r(8);
        raw.sp = r(1);
        raw.lr = r(3) & 0x0000_ffff_ffff_ffff;
        raw.pcs[0] = r(0);
        raw.n = 1;
        let ranges = super::arm64_walk::code_ranges();
        super::arm64_walk::walk_fp(raw, r(2), &ranges, &read);
    }

    /// A thread blocked in a syscall: its pc. The syscall stub keeps no frame record, and the
    /// record (x29) and return address (lr) it was called with are registers the syscall's sp
    /// and pc do not give: the caller is not known.
    #[cfg(target_arch = "aarch64")]
    fn walk_blocked(raw: &mut Raw, sp: u64, pc: u64) {
        raw.sp = sp;
        raw.pcs[0] = pc;
        raw.n = 1;
        raw.stop = Some(BLOCKED_NO_FP);
    }

    /// Walks from registers into `out` (pcs, innermost first; a running thread's own stack:
    /// the host heap tracker); returns how many.
    #[cfg(target_arch = "x86_64")]
    pub fn walk_regs_with(r: &mut super::super::cfi::Regs, out: &mut [u64], read: &dyn Fn(u64) -> Option<u64>) -> usize {
        let mut raw = Raw::new();
        super::x64_walk::walk_with(&mut raw, r, read);
        let n = raw.n.min(out.len());
        out[..n].copy_from_slice(&raw.pcs[..n]);
        n
    }

    /// Mixed walk: JIT frames by their frame records, host frames by their CFI.
    #[cfg(target_arch = "x86_64")]
    fn walk(raw: &mut Raw, r: &mut super::super::cfi::Regs) {
        super::x64_walk::walk_with(raw, r, &read)
    }

    /// The highest address of the calling thread's stack (glibc reads /proc/self/maps for the
    /// main thread: called once per thread, outside any capture).
    #[cfg(target_arch = "x86_64")]
    pub fn stack_hi_of_self() -> u64 {
        if let Some((_, hi)) = crate::stack::program_stack_bounds() {
            return hi as u64;
        }
        extern "C" {
            fn pthread_getattr_np(t: usize, attr: *mut u64) -> i32;
            fn pthread_attr_getstack(attr: *const u64, addr: *mut usize, size: *mut usize) -> i32;
            fn pthread_attr_destroy(attr: *mut u64) -> i32;
        }
        unsafe {
            let mut attr = [0u64; 16];
            if pthread_getattr_np(pthread_self(), attr.as_mut_ptr()) != 0 {
                return 0;
            }
            let (mut addr, mut size) = (0usize, 0usize);
            pthread_attr_getstack(attr.as_ptr(), &mut addr, &mut size);
            pthread_attr_destroy(attr.as_mut_ptr());
            (addr + size) as u64
        }
    }
}

#[cfg(all(target_arch = "x86_64", any(target_os = "linux", windows)))]
pub(crate) use x64_walk::host::jit_code as host_jit_code;

/// The x86_64 walk (Linux and Windows): JIT frames by their frame records, host frames by the
/// module's unwind tables (Linux: DWARF CFI, cfi.rs; Windows: PE unwind info, pe_unwind.rs, as
/// `cfi`), across the program stack's switch by its switch record.
#[cfg(all(target_arch = "x86_64", any(target_os = "linux", windows)))]
mod x64_walk {
    use super::{Raw, MAX_FRAMES};

    /// Why a walk ends at a frame whose return address is no code it can step (neither JIT code,
    /// this compiler's or the runtime's that runs it, nor a module with unwind tables)
    pub const NOT_CODE: &str = "its return address is in neither JIT code nor a module with unwind tables";

    /// The runtime that runs this compiler, when one does (`cfg(relax)`: `makepad test` of
    /// relax-compiler). Its JIT code is no unit of this compiler's and no module's, and every
    /// program thread's frames are in it: the walk asks it what is its JIT code (stepped as JIT
    /// code is, by frame records) and where its program stack switch returns (jit.rs
    /// loader_symbol). A walk of the process's threads stopped at the first such frame, and every
    /// layout patch of a unit this compiler ran there was a restart (the post-land tests bucket's
    /// enum_reload_snapshots, 11-08).
    pub mod host {
        #[cfg(relax)]
        extern "C" {
            fn __relax_host_jit_code(pc: u64) -> u32;
            fn __relax_host_switch_return_pc() -> u64;
            fn __relax_host_code_bounds(pc: u64, out: *mut u64) -> u32;
        }

        /// Whether `pc` is JIT code of the runtime that runs this compiler.
        pub fn jit_code(pc: u64) -> bool {
            #[cfg(relax)]
            {
                unsafe { __relax_host_jit_code(pc) != 0 }
            }
            #[cfg(not(relax))]
            {
                let _ = pc;
                false
            }
        }

        /// The bounds [lo, hi) of that runtime's JIT function or glue holding `pc` (None: none, or
        /// no such runtime).
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        pub fn code_bounds(pc: u64) -> Option<(u64, u64)> {
            #[cfg(relax)]
            {
                let mut out = [0u64; 2];
                (unsafe { __relax_host_code_bounds(pc, out.as_mut_ptr()) } != 0).then_some((out[0], out[1]))
            }
            #[cfg(not(relax))]
            {
                let _ = pc;
                None
            }
        }

        /// The return address of that runtime's program stack switch (0: none, or no such runtime).
        pub fn switch_return_pc() -> u64 {
            #[cfg(relax)]
            {
                unsafe { __relax_host_switch_return_pc() }
            }
            #[cfg(not(relax))]
            {
                0
            }
        }
    }

    /// Why a walk ends at a JIT frame whose frame pointer is no address of its stack (a garbage
    /// rbp, as code without frame pointers leaves it, restored by a callee's unwind tables)
    pub const FP_NOT_IN_STACK: &str = "it is JIT code and its frame pointer is not in its stack";

    /// Why a walk ends at a frame of the runtime that runs this compiler when the frame pointer is
    /// not known (a thread blocked in a syscall, walked from its sp and pc): that runtime's frame
    /// sizes are its own, and its frame record counts only where a call into its code proves it.
    pub const HOST_NO_FP: &str = "it is JIT code of the runtime that runs this compiler, and its frame pointer is not known (a thread blocked in a syscall is walked from its sp and pc only, and no call into this code left its return address above that sp)";

    /// Each step is proven or the walk ends there, saying why (`raw.stop`): a JIT frame by its
    /// frame record (JIT code keeps one in rbp; where rbp is not known, at its unwind info's
    /// distance above sp), a host frame by its module's unwind tables, the stack switch
    /// (relax_base::stack, a program thread's stack below its start) by the sp the switching frame
    /// keeps on the segment. Never a caller guessed from stack contents: a scan for something
    /// shaped like a frame record finds return addresses that earlier calls left on the stack (a
    /// CI hang's main thread, blocked in poll, read as called from the feature resolver that had
    /// run there before).
    pub fn walk_with(raw: &mut Raw, r: &mut super::super::cfi::Regs, read: &dyn Fn(u64) -> Option<u64>) {
        if raw.n >= MAX_FRAMES {
            return;
        }
        let (pcs, n) = (&mut raw.pcs, &mut raw.n);
        raw.stop = walk_each(r, read, false, &mut |pc| {
            pcs[*n] = pc;
            *n += 1;
            *n < MAX_FRAMES
        });
        // (a walk ends at NOT_CODE with that return address as its next pc)
        raw.stop_at = if raw.stop == Some(NOT_CODE) { r.rip } else { 0 };
    }

    /// `walk_with`'s walk, each pc handed to `push` (innermost first; false: the walk ends after
    /// that frame's step); why it ended at its last frame, when that is not the stack's outermost.
    pub fn walk_each(r: &mut super::super::cfi::Regs, read: &dyn Fn(u64) -> Option<u64>, nowait: bool, push: &mut dyn FnMut(u64) -> bool) -> Option<&'static str> {
        use super::super::cfi;
        let mut top = true;
        while r.rip != 0 {
            // the lookup pc: a return address points past its call
            let look = if top { r.rip } else { r.rip.wrapping_sub(1) };
            let own = crate::jit::in_jit_code(look);
            let jit = own || host::jit_code(look);
            if !top && !jit && !cfi::covers(look) {
                return Some(NOT_CODE);
            }
            let more = push(r.rip);
            // the stack switch's frame: it runs on the thread's own stack (its sp is in the
            // switch record on the segment), its callee on the segment
            if !top && (r.rip == crate::stack::switch_return_pc() || r.rip == host::switch_return_pc()) {
                match read(r.rsp.wrapping_add(crate::stack::SWITCH_RECORD)) {
                    Some(own) => r.rsp = own,
                    None => {
                        return Some("it switched to the program stack and its switch record is unreadable");
                    }
                }
            }
            let sp0 = r.rsp;
            if jit {
                // [rbp] = the caller's rbp, [rbp + 8] = the return address. A thread blocked in a
                // syscall is walked from its sp and pc: when no frame below saved rbp, the frame
                // pointer at this call comes from the function's frame size and the call's
                // staged arguments (its unwind info), which need sp only
                if r.rbp == 0 {
                    if top {
                        return Some("it is JIT code at no call (it makes the syscall itself) and its frame pointer is not known");
                    }
                    if own {
                        match crate::jit::frame_pointer_at_with(r.rip, sp0, nowait) {
                            Ok(fp) => r.rbp = fp,
                            Err(why) => {
                                return Some(why);
                            }
                        }
                    } else {
                        // the runtime that runs this compiler: its frame record is the slot above
                        // sp holding a return address whose call calls this code (stack contents
                        // alone prove nothing: earlier calls leave records there)
                        #[cfg(target_os = "linux")]
                        match host::code_bounds(look).map(|(lo, hi)| cfi::rbp_of_its_call(lo, hi, sp0, 8, read)) {
                            Some(Ok(Some(fp))) => r.rbp = fp,
                            Some(Err(why)) => return Some(why),
                            _ => return Some(HOST_NO_FP),
                        }
                        #[cfg(not(target_os = "linux"))]
                        return Some(HOST_NO_FP);
                    }
                }
                if r.rbp < sp0 || r.rbp - sp0 > 1 << 20 {
                    return Some(FP_NOT_IN_STACK);
                }
                let (Some(ra), Some(next)) = (read(r.rbp.wrapping_add(8)), read(r.rbp)) else {
                    return Some("it is JIT code and its frame record is unreadable");
                };
                r.rsp = r.rbp + 16;
                r.rip = ra;
                r.rbp = next;
            } else {
                match cfi::step(r, top, read) {
                    cfi::Step::Done => {}
                    cfi::Step::End => return None,
                    #[cfg(target_os = "linux")]
                    cfi::Step::NeedRbp => {
                        return Some(super::imp::BLOCKED_NO_FP);
                    }
                    cfi::Step::Fail(why) => {
                        return Some(why);
                    }
                }
            }
            if r.rsp <= sp0 {
                return Some("its caller's frame is not above it");
            }
            if !more {
                return None;
            }
            top = false;
        }
        None
    }
}

/// Linux / Android arm64: JIT code and host code both keep frame records (x29 = fp: [fp] = the
/// caller's fp, [fp+8] = the return address); a frame is kept while its return address is code.
#[cfg(all(any(target_os = "linux", target_os = "android"), target_arch = "aarch64"))]
mod arm64_walk {
    use super::{Raw, MAX_FRAMES};

    /// The executable mappings of the process (JIT code included), from /proc/self/maps; read on
    /// the inspecting thread before a walk, never in the signal handler.
    pub fn code_ranges() -> Vec<(u64, u64)> {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        let mut out = Vec::new();
        for line in maps.lines() {
            let mut w = line.split_whitespace();
            let (Some(range), Some(perms)) = (w.next(), w.next()) else { continue };
            if perms.as_bytes().get(2) != Some(&b'x') {
                continue;
            }
            let Some((lo, hi)) = range.split_once('-') else { continue };
            if let (Ok(lo), Ok(hi)) = (u64::from_str_radix(lo, 16), u64::from_str_radix(hi, 16)) {
                out.push((lo, hi));
            }
        }
        out
    }

    fn is_code(ranges: &[(u64, u64)], a: u64) -> bool {
        ranges.iter().any(|&(lo, hi)| a >= lo && a < hi)
    }

    /// pointer authentication / tag bits off a saved return address
    fn strip(a: u64) -> u64 {
        a & 0x0000_ffff_ffff_ffff
    }

    /// Appends the frames of the record chain from `fp` (the top pc is already in `raw`).
    pub fn walk_fp(raw: &mut Raw, fp: u64, ranges: &[(u64, u64)], read: &dyn Fn(u64) -> Option<u64>) {
        walk_checked(raw, fp, &|ra| is_code(ranges, ra), read);
    }

    pub(super) fn walk_checked(raw: &mut Raw, mut fp: u64, code: &dyn Fn(u64) -> bool, read: &dyn Fn(u64) -> Option<u64>) {
        while raw.n < MAX_FRAMES && fp != 0 && fp % 8 == 0 {
            let (Some(next), Some(ra)) = (read(fp), fp.checked_add(8).and_then(read)) else {
                raw.stop = Some("its frame record is unreadable");
                break;
            };
            let ra = strip(ra);
            if ra == 0 {
                break;
            }
            if !code(ra) {
                raw.stop = Some("its frame record's return address is not code");
                break;
            }
            raw.pcs[raw.n] = ra;
            raw.n += 1;
            // up the stack, except across the program stack's switch (relax_base::stack)
            if next <= fp && ra != crate::stack::switch_return_pc() {
                break;
            }
            fp = next;
        }
    }
}

/// Windows x64: every thread from the toolhelp snapshot; a capture suspends the thread
/// (SuspendThread, then GetThreadContext, which waits until the suspension took effect) and walks
/// it from its full registers, blocked or not, then resumes it. The walk reads through
/// ReadProcessMemory (fails instead of faulting) and takes no lock: the suspended thread may hold
/// the loader's or the heap's.
#[cfg(all(windows, target_arch = "x86_64"))]
mod imp {
    use super::{Raw, Thread};
    use makepad_windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
    use makepad_windows_sys::Win32::System::Diagnostics::Debug::{GetThreadContext, ReadProcessMemory, CONTEXT, CONTEXT_CONTROL_AMD64, CONTEXT_INTEGER_AMD64};
    use makepad_windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32};
    use makepad_windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, GetThreadDescription, GetThreadTimes, OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME};

    /// A held thread's pc, frame pointer and callee-saved registers (rbx, r12..r15 at their
    /// jit.rs `reg_slot` indices), read while one more suspension stops it (suspends nest).
    pub fn regs_now(t: &Thread) -> Option<(u64, u64, Vec<(usize, u64)>)> {
        let h = open(t, THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT)?;
        let mut ctx = Aligned(CONTEXT::default());
        ctx.0.ContextFlags = CONTEXT_CONTROL_AMD64 | CONTEXT_INTEGER_AMD64;
        let got = unsafe {
            let got = SuspendThread(h) != u32::MAX && GetThreadContext(h, &mut ctx.0).is_ok();
            ResumeThread(h);
            let _ = CloseHandle(h);
            got
        };
        let c = &ctx.0;
        got.then(|| (c.Rip, c.Rbp, vec![(2, c.Rbx), (3, c.R12), (4, c.R13), (5, c.R14), (6, c.R15)]))
    }

    /// The thread's handle with `access`; None once it ended.
    fn open(t: &Thread, access: makepad_windows_sys::Win32::System::Threading::THREAD_ACCESS_RIGHTS) -> Option<HANDLE> {
        unsafe { OpenThread(access, false, t.os_id as u32) }.ok()
    }

    /// Thread `t` suspended (the pause's hold; suspends nest, as Mach's do), and stopped once this
    /// returns true: a suspension takes effect asynchronously, and GetThreadContext returns once it
    /// has. Never this thread. System calls only, no allocation (the pause calls it with the
    /// process heap locked).
    pub fn suspend(t: &Thread) -> bool {
        if t.os_id == self_os_id() {
            return false;
        }
        let Some(h) = open(t, THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT) else { return false };
        let mut ctx = Aligned(CONTEXT::default());
        ctx.0.ContextFlags = CONTEXT_CONTROL_AMD64;
        unsafe {
            let mut ok = SuspendThread(h) != u32::MAX;
            // (a suspension that cannot be seen to stop it is taken back: not held)
            if ok && GetThreadContext(h, &mut ctx.0).is_err() {
                ResumeThread(h);
                ok = false;
            }
            let _ = CloseHandle(h);
            ok
        }
    }

    /// One suspension of `t` taken back.
    pub fn resume(t: &Thread) {
        if let Some(h) = open(t, THREAD_SUSPEND_RESUME) {
            unsafe {
                ResumeThread(h);
                let _ = CloseHandle(h);
            }
        }
    }

    pub fn self_os_id() -> u64 {
        unsafe { GetCurrentThreadId() as u64 }
    }

    /// A thread's handle is its thread id on Windows (os::thread::current).
    pub fn tid_of_handle(h: u64) -> Option<u64> {
        (h != 0).then_some(h)
    }

    pub fn list() -> Vec<Thread> {
        let mut out = Vec::new();
        let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }) else { return out };
        let pid = unsafe { GetCurrentProcessId() };
        let mut e = THREADENTRY32::default();
        e.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut more = unsafe { Thread32First(snap, &mut e) }.is_ok();
        while more {
            if e.th32OwnerProcessID == pid {
                let tid = e.th32ThreadID as u64;
                let (name, cpu_ns) = name_and_cpu(tid);
                // the run state is not known without NtQuerySystemInformation: "?"
                out.push(Thread { os_id: tid, handle: tid, name, state: "?", cpu_ns, pri: None, stack: (0, 0), syscall: None });
            }
            e.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            more = unsafe { Thread32Next(snap, &mut e) }.is_ok();
        }
        unsafe {
            let _ = CloseHandle(snap);
        }
        out.sort_unstable_by_key(|t| t.os_id);
        out
    }

    /// Each thread of the process now (one snapshot), and on demand its name and its CPU.
    pub fn each_thread(mut f: impl FnMut(u64, &dyn Fn() -> String, &dyn Fn() -> Option<u64>)) {
        let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }) else { return };
        let pid = unsafe { GetCurrentProcessId() };
        let mut e = THREADENTRY32::default();
        e.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut more = unsafe { Thread32First(snap, &mut e) }.is_ok();
        while more {
            if e.th32OwnerProcessID == pid {
                let tid = e.th32ThreadID as u64;
                f(tid, &|| name_and_cpu(tid).0, &|| Some(name_and_cpu(tid).1));
            }
            e.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            more = unsafe { Thread32Next(snap, &mut e) }.is_ok();
        }
        unsafe {
            let _ = CloseHandle(snap);
        }
    }

    /// The thread's description (SetThreadDescription; std names its threads with it) and its
    /// user + kernel CPU time.
    fn name_and_cpu(tid: u64) -> (String, u64) {
        let Ok(h) = (unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, tid as u32) }) else { return (String::new(), 0) };
        let mut name = String::new();
        unsafe {
            if let Ok(p) = GetThreadDescription(h) {
                if !p.0.is_null() {
                    let mut n = 0;
                    while *p.0.add(n) != 0 {
                        n += 1;
                    }
                    name = String::from_utf16_lossy(std::slice::from_raw_parts(p.0, n));
                    let _ = makepad_windows_sys::Win32::Foundation::LocalFree(Some(makepad_windows_sys::Win32::Foundation::HLOCAL(p.0 as *mut std::ffi::c_void)));
                }
            }
        }
        let (mut created, mut exited, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let ticks = |f: &FILETIME| (f.dwLowDateTime as u64) | ((f.dwHighDateTime as u64) << 32);
        let cpu_ns = match unsafe { GetThreadTimes(h, &mut created, &mut exited, &mut kernel, &mut user) } {
            Ok(()) => (ticks(&kernel) + ticks(&user)) * 100,
            Err(_) => 0,
        };
        unsafe {
            let _ = CloseHandle(h);
        }
        (name, cpu_ns)
    }

    /// Reads 8 bytes of this process's memory; None where nothing is readable (a system call:
    /// it fails instead of faulting, and takes no user-space lock).
    pub fn read(addr: u64) -> Option<u64> {
        let mut v = 0u64;
        let mut got = 0usize;
        let ok = unsafe { ReadProcessMemory(GetCurrentProcess(), addr as *const std::ffi::c_void, &mut v as *mut u64 as *mut std::ffi::c_void, 8, Some(&mut got)) }.is_ok();
        (ok && got == 8).then_some(v)
    }

    /// GetThreadContext needs its record 16-byte aligned (the generated CONTEXT says 8).
    #[repr(C, align(16))]
    struct Aligned(CONTEXT);
    const _: () = assert!(std::mem::size_of::<CONTEXT>() == 0x4d0, "the x64 CONTEXT record");

    pub fn capture(t: &Thread, raw: &mut Raw) -> Result<(), &'static str> {
        raw.n = 0;
        let h: HANDLE = unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_LIMITED_INFORMATION, false, t.os_id as u32) }.map_err(|_| "OpenThread failed (the thread ended)")?;
        let mut ctx = Aligned(CONTEXT::default());
        ctx.0.ContextFlags = CONTEXT_CONTROL_AMD64 | CONTEXT_INTEGER_AMD64;
        let r = unsafe {
            if SuspendThread(h) == u32::MAX {
                Err("SuspendThread failed (the thread ended)")
            } else {
                // the suspension takes effect asynchronously: GetThreadContext returns once it has
                let got = GetThreadContext(h, &mut ctx.0).is_ok();
                if got {
                    let c = &ctx.0;
                    let mut regs = super::super::cfi::Regs { rip: c.Rip, rsp: c.Rsp, rbp: c.Rbp, rbx: c.Rbx, rsi: c.Rsi, rdi: c.Rdi, r12: c.R12, r13: c.R13, r14: c.R14, r15: c.R15 };
                    raw.sp = regs.rsp;
                    super::x64_walk::walk_with(raw, &mut regs, &read);
                }
                ResumeThread(h);
                if got { Ok(()) } else { Err("GetThreadContext failed") }
            }
        };
        unsafe {
            let _ = CloseHandle(h);
        }
        r
    }
}

#[cfg(any(all(windows, not(target_arch = "x86_64")), all(target_os = "android", not(target_arch = "aarch64"))))]
mod imp {
    pub fn regs_now(_t: &super::Thread) -> Option<(u64, u64, Vec<(usize, u64)>)> {
        None
    }
    use super::{Raw, Thread};
    pub fn self_os_id() -> u64 {
        0
    }
    pub fn tid_of_handle(_h: u64) -> Option<u64> {
        None
    }
    pub fn list() -> Vec<Thread> {
        Vec::new()
    }
    pub fn each_thread(_f: impl FnMut(u64, &dyn Fn() -> String, &dyn Fn() -> Option<u64>)) {}
    pub fn capture(_t: &Thread, _raw: &mut Raw) -> Result<(), &'static str> {
        Err("stack capture is not implemented on this target")
    }
}

/// A walk proves each step or stops there and says why; it never takes a caller from stack
/// contents that look like a frame record. The CI shape: a thread blocked in poll whose own frame
/// holds what earlier calls left there (here: two chained frame records naming `fake_caller`), with
/// a garbage rbp. The walk from the syscall's sp and pc must not name `fake_caller`: it reaches
/// `park_in_poll` through the CFI (a libc without frame pointers), or stops where the frame
/// pointer is needed and says so (a libc built with them).
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::{capture, imp::BLOCKED_NO_FP, list, x64_walk::{host, FP_NOT_IN_STACK, HOST_NO_FP}, Raw};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicU64, Ordering::{Acquire, Release}};

    #[repr(C)]
    struct PollFd { fd: i32, events: i16, revents: i16 }
    extern "C" {
        fn poll(fds: *mut PollFd, n: u64, timeout: i32) -> i32;
        fn gettid() -> i32;
    }

    #[inline(never)]
    extern "C" fn fake_caller() -> u64 {
        std::hint::black_box(7)
    }

    /// poll(fd) with rbp holding `rbp` (garbage, as rustc code without frame pointers leaves it)
    #[inline(never)]
    fn park_in_poll(fd: i32, rbp: u64, tid: &AtomicU64) {
        // two chained records pointing into `fake_caller`, in this frame above poll's sp
        let mut stale = [0u64; 64];
        let base = stale.as_mut_ptr() as u64;
        let ra = fake_caller as extern "C" fn() -> u64 as usize as u64 + 4;
        stale[8] = base + 8 * 16;
        stale[9] = ra;
        stale[16] = 0;
        stale[17] = ra;
        std::hint::black_box(&mut stale);
        tid.store(unsafe { gettid() } as u64, Release);
        let mut p = PollFd { fd, events: 1, revents: 0 };
        let pp = &mut p as *mut PollFd;
        unsafe {
            std::arch::asm!(
                "push rbp", ".cfi_adjust_cfa_offset 8",
                "sub rsp, 8", ".cfi_adjust_cfa_offset 8",
                "mov rbp, {rbp}",
                "call {poll}",
                "add rsp, 8", ".cfi_adjust_cfa_offset -8",
                "pop rbp", ".cfi_adjust_cfa_offset -8",
                rbp = in(reg) rbp,
                poll = sym poll,
                inout("rdi") pp => _,
                inout("rsi") 1u64 => _,
                inout("edx") -1i32 => _,
                clobber_abi("C"),
            );
        }
        std::hint::black_box(&stale);
    }

    #[test]
    fn a_blocked_threads_walk_never_takes_a_caller_from_stack_contents() {
        super::super::cfi::refresh();
        let (reader, mut writer) = std::io::pipe().unwrap();
        static TID: AtomicU64 = AtomicU64::new(0);
        let read_fd = reader.as_raw_fd();
        let parked = std::thread::spawn(move || park_in_poll(read_fd, 0x10, &TID));
        // until it blocks in poll (syscall 7)
        let t = loop {
            let tid = TID.load(Acquire);
            let blocked = tid != 0 && std::fs::read_to_string(format!("/proc/self/task/{tid}/syscall")).is_ok_and(|s| s.split_whitespace().next() == Some("7"));
            if blocked {
                if let Some(t) = list().into_iter().find(|t| t.os_id == tid && t.state != "running") {
                    break t;
                }
            }
            std::thread::yield_now();
        };
        let mut raw = Raw::new();
        let captured = capture(&t, &mut raw);
        writer.write_all(b"x").unwrap();
        parked.join().unwrap();
        drop(reader);
        captured.unwrap();
        let names: Vec<String> = raw.frames().iter().enumerate().map(|(i, &pc)| {
            super::super::symbols::host_symbol(if i == 0 { pc } else { pc - 1 }).map_or(format!("{pc:#x}"), |s| s.0)
        }).collect();
        assert!(!names.iter().any(|n| n.contains("fake_caller")), "a caller guessed from stack contents: {names:?}");
        // (by address too: under the JIT the walk names no JIT code)
        let planted = fake_caller as extern "C" fn() -> u64 as usize as u64 + 4;
        assert!(!raw.frames().contains(&planted), "a caller guessed from stack contents: {names:?}");
        if cfg!(relax) {
            // under the JIT, `park_in_poll` is JIT code of the runtime that runs this test, which
            // the walk asks about: it steps libc's frames by their CFI and reaches `park_in_poll`.
            // A poll that saves rbp restores the garbage one, and the walk ends there, saying so;
            // one that leaves rbp alone leaves no frame pointer (a thread blocked in a syscall
            // gives none), and the walk finds park_in_poll's frame record by the call into it
            // (that runtime's code bounds) and goes on to its caller
            let pcs = raw.frames();
            let poll_at = names.iter().position(|n| n.contains("poll")).expect("poll's frame");
            let park = pcs.get(poll_at + 1).copied().unwrap_or(0);
            assert!(host::jit_code(park.wrapping_sub(1)) && park > park_in_poll as fn(i32, u64, &AtomicU64) as usize as u64, "the frame after poll's is park_in_poll's, the runtime's JIT code: {names:?}");
            assert_ne!(raw.stop, Some(HOST_NO_FP), "park_in_poll's frame pointer comes from the call into it: {names:?}");
            if pcs.len() == poll_at + 2 {
                assert_eq!(raw.stop, Some(FP_NOT_IN_STACK), "a walk that ends at park_in_poll ends at its garbage rbp: {names:?}");
            }
        } else {
            let reached = names.iter().any(|n| n.contains("park_in_poll"));
            assert!(reached || raw.stop == Some(BLOCKED_NO_FP), "the walk neither reached park_in_poll nor said why it stopped: {names:?} {:?}", raw.stop);
            assert!(raw.n >= 1);
        }
    }
}

#[cfg(all(test, any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64"))))]
mod lazy_compile_tests {
    use super::{capture, capture_self, list, self_os_id, Raw};
    use crate::jit::{call_jit, FnKey, Unit, LAZY_COMPILE_HOOK};
    use crate::owner::{self, Class};
    use crate::program::{DefId, Program};
    use std::sync::{Arc, OnceLock};

    static OWN: OnceLock<Vec<u64>> = OnceLock::new();
    static REPORT: OnceLock<String> = OnceLock::new();
    static WAITING: OnceLock<Result<Raw, &'static str>> = OnceLock::new();

    // When the test harness itself runs under Relax, its rt_compile belongs to the outer JIT.
    #[cfg(relax)]
    fn name_hosted_frames(frames: &mut [crate::inspect::Frame]) {
        extern "C" {
            fn relax_backtrace_resolve(pcs: *const u64, n: usize, out: *mut u8, cap: usize) -> usize;
        }
        let pcs: Vec<_> = frames.iter().map(|f| f.pc).collect();
        let resolve = |buf: &mut [u8]| unsafe { relax_backtrace_resolve(pcs.as_ptr(), pcs.len(), buf.as_mut_ptr(), buf.len()) };
        let mut buf = vec![0; pcs.len() * 128];
        let symbols = loop {
            let n = resolve(&mut buf);
            if n <= buf.len() { break std::str::from_utf8(&buf[..n]).unwrap(); }
            buf.resize(n, 0);
        };
        for line in symbols.lines() {
            let mut fields = line.split('\t');
            let frame = &mut frames[fields.next().unwrap().parse::<usize>().unwrap()];
            if frame.module == "?" { frame.name = fields.next().unwrap().to_owned(); }
        }
    }

    #[cfg(relax)]
    fn hosted_name(pc: u64) -> String {
        let mut frame = [crate::inspect::Frame { pc, name: String::new(), at: String::new(), module: "?".into(), code: String::new(), slot: None, levels: Vec::new() }];
        name_hosted_frames(&mut frame);
        std::mem::take(&mut frame[0].name)
    }

    fn inside_lazy_compile() {
        let mut pcs = Vec::new();
        capture_self(&mut pcs);
        OWN.set(pcs).unwrap();
        REPORT.set(crate::inspect::report_stack()).unwrap();
        let (tid, handle) = (self_os_id(), crate::waits::me());
        // Queue the capture ahead of the compile's next Program request. The owner keeps
        // that request pending until it has captured the parked caller.
        owner::post(Class::Program, move || {
            let start = std::time::Instant::now();
            let result = loop {
                if crate::waits::of(handle).is_some_and(|w| w.kind == crate::waits::Kind::Owner && w.object == Class::Program as u64) {
                    if let Some(thread) = list().into_iter().find(|t| t.os_id == tid && t.state == "waiting") {
                        let mut raw = Raw::new();
                        break capture(&thread, &mut raw).map(|()| raw);
                    }
                }
                if start.elapsed().as_secs() >= 5 {
                    break Err("the lazy compile did not park on its owner request");
                }
                std::thread::yield_now();
            };
            let _ = WAITING.set(result);
        });
    }

    #[test]
    fn lazy_compile_stack_reaches_app_caller() {
        isolated_test!(lazy_compile_stack_reaches_app_caller);
        crate::borrowck::lazy::disable_gandalf();
        let path = std::env::temp_dir().join(format!("relax-lazy-stack-{}.rs", std::process::id()));
        std::fs::write(&path, "#![no_std]\n#[inline(never)] fn cold(x: u64) -> u64 { x ^ 7 }\npub fn app_caller(out: &mut u64) { *out = cold(*out) ^ 1; }").unwrap();
        let session = Arc::new(crate::Session::default());
        let mut prog = Program::new(&session);
        prog.load_crate("stack_test", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let (entry, cold) = owner::call(Class::Program, || {
            let slot = |name| {
                let def = (0..u.prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| u.prog.name(d) == name).unwrap();
                u.fn_id(FnKey::Inst(def, vec![]))
            };
            (u.entry(slot("app_caller")), slot("cold"))
        });
        LAZY_COMPILE_HOOK.set(Some((cold, inside_lazy_compile)));
        let mut value = 11u64;
        let result = unsafe { call_jit(&mut *u, entry, &mut value as *mut u64 as u64) }.map_err(|p| p.message);
        std::fs::remove_file(path).unwrap();
        result.unwrap();
        assert_eq!(value, 13);

        let report = REPORT.get().expect("the first call produced a Relax stack report");
        eprintln!("{report}");
        // each frame's name; hosted (this harness under Relax), the outer JIT's frames print as
        // raw pcs (their names need its owner, which a report never waits for): named here
        let names: Vec<String> = report.lines().skip(1).map(|line| {
            let mut words = line.split_whitespace();
            let _pc = words.next().and_then(|pc| u64::from_str_radix(pc.trim_start_matches("0x"), 16).ok());
            match words.next() {
                Some(name) => name.to_string(),
                #[cfg(relax)]
                None => _pc.map(hosted_name).unwrap_or_default(),
                #[cfg(not(relax))]
                None => String::new(),
            }
        }).collect();
        let compile = names.iter().position(|n| n.ends_with("::rt_compile"));
        let glue = names.iter().position(|n| n == "relax::lazy_entry");
        let app = names.iter().position(|n| n == "stack_test::app_caller");
        assert!(compile.is_some(), "the report names rt_compile: {report}");
        assert!(compile < glue, "the report names lazy_entry below rt_compile: {report}");
        assert!(glue < app, "the report names app_caller below lazy_entry: {report}");

        let own = OWN.get().expect("the first call of cold entered rt_compile");
        let waiting = WAITING.get().expect("the owner sampled the requester").as_ref().unwrap();
        let mut partial = Vec::new();
        let mut stacks = crate::inspect::symbolise(&[own.clone(), waiting.frames().to_vec()], &mut partial);
        let mut reached = Vec::new();
        for (label, frames) in ["self", "owner wait"].into_iter().zip(&mut stacks) {
            #[cfg(relax)]
            name_hosted_frames(frames);
            eprintln!("{label} stack:");
            for f in frames.iter() {
                eprintln!("  {:#x} {}", f.pc, f.name);
            }
            let compile = frames.iter().position(|f| f.name.ends_with("::rt_compile"));
            let app = frames.iter().position(|f| f.name == "stack_test::app_caller");
            reached.push(compile.is_some() && app > compile);
            if label == "owner wait" {
                let glue = frames.iter().position(|f| f.name == "relax::lazy_entry");
                assert!(compile.is_some() && compile < glue && glue < app, "owner wait did not name lazy_entry between rt_compile and app_caller: {glue:?}, {partial:?}");
            }
        }
        assert_eq!(reached, [true, true], "app_caller below rt_compile (self, owner wait); wait stop {:?}, {partial:?}", waiting.stop);
    }
}

/// A program thread's walk crosses the program stack's switch (relax_base::stack): a thread
/// parked on a program stack shows the function that switched to it, which runs on the thread's
/// own stack. Host frames only (no JIT here): the module's unwind tables, both sides. So only in a
/// rustc build: under the JIT these frames are JIT code, which no loaded module's CFI covers, and
/// the walk rightly stops at its first frame and says why.
#[cfg(all(test, not(relax), target_arch = "x86_64", any(target_os = "linux", windows)))]
mod switch_tests {
    use super::{capture, list, Raw};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::{Acquire, Release}};

    static TID: AtomicU64 = AtomicU64::new(0);
    static STOP: AtomicBool = AtomicBool::new(false);

    /// Spins (on Linux a thread blocked in a syscall is walked from its sp and pc only, and host
    /// code built with frame pointers needs rbp: a running thread is walked from its registers)
    #[inline(never)]
    fn below_the_switch() {
        TID.store(super::self_os_id(), Release);
        while !STOP.load(Acquire) {
            std::hint::spin_loop();
        }
    }

    fn bounds_changed() {}

    #[inline(never)]
    fn above_the_switch() {
        crate::stack::on_program_stack(bounds_changed, below_the_switch);
        // a call, not a tail jump: this frame stays on the stack
        std::hint::black_box(());
    }

    #[test]
    fn a_walk_crosses_the_program_stack_switch() {
        super::super::cfi::refresh();
        let h = std::thread::spawn(above_the_switch);
        let t = loop {
            let tid = TID.load(Acquire);
            if let Some(t) = list().into_iter().find(|t| tid != 0 && t.os_id == tid) {
                break t;
            }
            std::thread::yield_now();
        };
        let mut raw = Raw::new();
        let captured = capture(&t, &mut raw);
        STOP.store(true, Release);
        h.join().unwrap();
        captured.unwrap();
        // by name (ELF symbols; Windows: the test binary's PDB)
        let names: Vec<String> = raw.frames().iter().enumerate().map(|(i, &pc)| {
            super::super::symbols::host_symbol(if i == 0 { pc } else { pc - 1 }).map_or(format!("{pc:#x}"), |s| s.0)
        }).collect();
        let below = names.iter().position(|n| n.contains("below_the_switch"));
        let above = names.iter().position(|n| n.contains("above_the_switch"));
        assert!(below.is_some() && above > below, "the walk does not cross the switch: {names:?}, stop {:?}", raw.stop);
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "aarch64"))]
mod linux_arm64_capture_tests {
    use super::{capture, hold_paused, imp::BLOCKED_NO_FP, list, release_hold, self_os_id, Raw};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// On Linux AArch64, capturing a parked worker without signalling yields its syscall pc
    /// with BLOCKED_NO_FP, while holding it via `hold_paused` captures full signal registers
    /// (pc, sp, fp, lr, handle) and walks the frame chain.
    #[test]
    fn blocked_worker_gains_full_context_when_held() {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn({
            let stop = stop.clone();
            move || {
                tx.send(self_os_id()).unwrap();
                while !stop.load(Ordering::Acquire) {
                    std::thread::park();
                }
            }
        });
        let tid = rx.recv().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let thread = loop {
            if let Some(t) = list().into_iter().find(|t| t.os_id == tid && t.state == "waiting" && t.syscall.is_some()) {
                break Some(t);
            }
            if Instant::now() >= deadline {
                break None;
            }
            std::thread::yield_now();
        };
        let mut blocked = Raw::new();
        let mut held = Raw::new();
        let outcome = thread.as_ref().map(|t| {
            let unheld = capture(t, &mut blocked);
            let paused = hold_paused(tid).and_then(|slot| {
                let res = capture(t, &mut held);
                release_hold(slot);
                res
            });
            (unheld, paused)
        });
        stop.store(true, Ordering::Release);
        worker.thread().unpark();
        worker.join().unwrap();

        let (unheld, paused) = outcome.expect("worker thread never entered waiting syscall state");
        unheld.unwrap();
        assert_eq!(blocked.stop, Some(BLOCKED_NO_FP));
        assert_eq!(blocked.n, 1);
        assert_eq!(blocked.lr, 0);
        paused.unwrap();
        assert_ne!(held.stop, Some(BLOCKED_NO_FP));
        assert_ne!(held.handle, 0);
        assert_ne!(held.sp, 0);
        assert_ne!(held.lr, 0);
        assert_ne!(held.frames()[0], 0);
    }
}
