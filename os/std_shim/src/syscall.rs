//! Clocks, the scheduler's few questions, `syscall(2)` for the calls `std` makes directly
//! (the futex above all), and the process's fixed identity.

use crate::pthread::{futex_wait, futex_wake, sleep_ns};
use crate::{fail, pal, set_errno, EAGAIN, EFAULT, EINVAL, EIO, ENOSYS, ESRCH, ETIMEDOUT};
use core::ffi::{c_char, c_int, c_long, c_void};

#[path = "tgkill.rs"]
mod tgkill;

/// The one process there is.
pub(crate) const PID: c_int = 2;

const CLOCK_REALTIME: c_int = 0;
const CLOCK_REALTIME_COARSE: c_int = 5;
pub(crate) const CLOCK_THREAD_CPUTIME_ID: c_int = 3;
const TIMER_ABSTIME: c_int = 1;
const NS: u64 = 1_000_000_000;

#[repr(C)]
pub struct Timespec {
    sec: i64,
    nsec: i64,
}

fn now_ns(clock: c_int) -> u64 {
    let pal = pal();
    if clock == CLOCK_THREAD_CPUTIME_ID { return (pal.thread_cpu_ns)(); }
    if clock != CLOCK_REALTIME && clock != CLOCK_REALTIME_COARSE {
        return (pal.monotonic_ns)();
    }
    (pal.wall_clock_ns)()
}

/// Nanoseconds of a `timespec`; `None` for one that is no time.
unsafe fn timespec_ns(ts: *const Timespec) -> Option<u64> {
    let (sec, nsec) = ((*ts).sec, (*ts).nsec);
    if sec < 0 || !(0..NS as i64).contains(&nsec) {
        return None;
    }
    Some((sec as u64).saturating_mul(NS).saturating_add(nsec as u64))
}

#[no_mangle]
pub unsafe extern "C" fn clock_gettime(clock: c_int, out: *mut Timespec) -> c_int {
    if !(0..=11).contains(&clock) {
        return fail(EINVAL);
    }
    let now = now_ns(clock);
    out.write(Timespec { sec: (now / NS) as i64, nsec: (now % NS) as i64 });
    0
}

#[no_mangle]
pub unsafe extern "C" fn clock_settime(clock: c_int, tp: *const Timespec) -> c_int {
    if clock != CLOCK_REALTIME { return fail(EINVAL); }
    let Some(tp) = tp.as_ref() else { return fail(EFAULT) };
    if tp.sec < 0 || !(0..NS as i64).contains(&tp.nsec) { return fail(EINVAL); }
    let now = (pal().wall_clock_ns)();
    let target = i128::from(tp.sec) * i128::from(NS) + i128::from(tp.nsec);
    let Ok(offset) = i64::try_from(target - i128::from(now)) else { return fail(EINVAL) };
    crate::status((pal().wall_clock_adjust)(offset, 0, makepad_os_core::wall_clock::WALL_ADJ_FLAG_SYNC_RTC))
}

/// Returns its error instead of setting `errno`, as POSIX has it.
#[no_mangle]
pub unsafe extern "C" fn clock_nanosleep(clock: c_int, flags: c_int, request: *const Timespec, _remain: *mut Timespec) -> c_int {
    if request.is_null() {
        return EFAULT;
    }
    let Some(ns) = timespec_ns(request) else { return EINVAL };
    sleep_ns(if flags & TIMER_ABSTIME != 0 { ns.saturating_sub(now_ns(clock)) } else { ns });
    0
}

#[no_mangle]
pub extern "C" fn sched_yield() -> c_int {
    (pal().thread_yield)();
    0
}

/// Every core, as far as a thread count goes.
#[no_mangle]
pub unsafe extern "C" fn sched_getaffinity(_pid: c_int, len: usize, mask: *mut u8) -> c_int {
    let cpus = pal().cpu_count as usize;
    if len * 8 < cpus {
        return fail(EINVAL);
    }
    crate::mem::memset(mask as *mut c_void, 0, len);
    for cpu in 0..cpus {
        *mask.add(cpu / 8) |= 1 << (cpu % 8);
    }
    0
}

fn map_linux_sched(nice: c_int, policy: c_int) -> (u32, u32) {
    use makepad_os_core::abi::*;
    match (policy, nice) {
        (5, _) => (SCHED_CLASS_IDLE, CORE_PREF_LITTLE_ONLY),
        (3, _) | (_, 8..) => (SCHED_CLASS_BACKGROUND, CORE_PREF_LITTLE_ONLY),
        (_, ..=0) => (SCHED_CLASS_UI, CORE_PREF_PREFER_BIG),
        (_, 1) => (SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG),
        _ => (SCHED_CLASS_NORMAL, CORE_PREF_ANY),
    }
}

fn current_target(pid: c_int) -> bool {
    pid == 0 || pid == PID || pid as u64 == (pal().thread_current)()
}

#[no_mangle]
pub extern "C" fn sched_getscheduler(pid: c_int) -> c_int {
    if !current_target(pid) { return fail(ESRCH); }
    crate::pthread::current_sched_policy()
}

#[no_mangle]
pub extern "C" fn sched_setscheduler(pid: c_int, policy: c_int, param: *const c_void) -> c_int {
    if param.is_null() || !matches!(policy, 0 | 3 | 5) { return fail(EINVAL); }
    if !current_target(pid) { return fail(ESRCH); }
    let (class, pref) = map_linux_sched(crate::pthread::current_sched_nice(), policy);
    let rc = (pal().thread_set_sched)(class, pref);
    if rc != 0 { return fail(-rc); }
    crate::pthread::set_current_sched_policy(policy);
    0
}

#[no_mangle]
pub extern "C" fn getpriority(which: c_int, who: c_int) -> c_int {
    if which != 0 { return fail(EINVAL); }
    if !current_target(who) { return fail(ESRCH); }
    set_errno(0);
    // The process baseline is independent of the thread whose tid equals PID.
    if who == PID { 0 } else { crate::pthread::current_sched_nice() }
}

#[no_mangle]
pub extern "C" fn setpriority(which: c_int, who: c_int, priority: c_int) -> c_int {
    if which != 0 { return fail(EINVAL); }
    if !current_target(who) { return fail(ESRCH); }
    let nice = priority.clamp(-20, 19);
    let (class, pref) = map_linux_sched(nice, crate::pthread::current_sched_policy());
    let rc = (pal().thread_set_sched)(class, pref);
    if rc != 0 { return fail(-rc); }
    crate::pthread::set_current_sched_nice(nice);
    0
}

#[no_mangle]
pub extern "C" fn sysconf(name: c_int) -> c_long {
    match name {
        2 => 100,                                                   // _SC_CLK_TCK
        4 => 1024,                                                  // _SC_OPEN_MAX
        30 => crate::heap::page_size() as c_long,                                                 // _SC_PAGESIZE
        75 => 16384,                                                // _SC_THREAD_STACK_MIN
        83 | 84 => pal().cpu_count as c_long,                       // _SC_NPROCESSORS_CONF, _ONLN
        85 | 86 => (pal().total_ram_bytes / crate::heap::page_size() as u64) as c_long, // _SC_PHYS_PAGES, _SC_AVPHYS_PAGES
        249 => 2048,                                                // _SC_MINSIGSTKSZ
        250 => 8192,                                                // _SC_SIGSTKSZ
        _ => {
            set_errno(EINVAL);
            -1
        }
    }
}

#[no_mangle]
pub extern "C" fn getauxval(kind: u64) -> u64 {
    match kind {
        6 => crate::heap::page_size() as u64, // AT_PAGESZ
        crate::hwcap::AT_HWCAP => crate::hwcap::read_hwcap().0,
        crate::hwcap::AT_HWCAP2 => crate::hwcap::read_hwcap().1,
        _ => {
            set_errno(crate::ENOENT);
            0
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn getrandom(out: *mut c_void, len: usize, _flags: u32) -> isize {
    (pal().getrandom)(out as *mut u8, len) as isize
}

#[path = "entropy.rs"]
mod entropy;
pub use entropy::{getentropy, mkp_getrandom_crypto};

#[repr(C)]
pub struct Rlimit {
    current: u64,
    max: u64,
}

#[no_mangle]
pub unsafe extern "C" fn getrlimit(resource: c_int, out: *mut Rlimit) -> c_int {
    const INFINITY: u64 = u64::MAX;
    out.write(match resource {
        3 => Rlimit { current: makepad_os_core::abi::JIT_STACK_DEFAULT as u64, max: makepad_os_core::abi::JIT_STACK_MAX as u64 }, // RLIMIT_STACK
        7 => Rlimit { current: 1024, max: 1024 },                                                                             // RLIMIT_NOFILE
        _ => Rlimit { current: INFINITY, max: INFINITY },
    });
    0
}

/// `struct rusage` (Linux x86-64): two `timeval`s and 14 counters.
#[repr(C)]
pub struct Rusage {
    words: [i64; 18],
}

/// No resource accounting: every time and counter reads 0.
#[no_mangle]
pub unsafe extern "C" fn getrusage(_who: c_int, out: *mut Rusage) -> c_int {
    if out.is_null() {
        return fail(EFAULT);
    }
    out.write(Rusage { words: [0; 18] });
    0
}

#[no_mangle]
pub unsafe extern "C" fn prctl(option: c_int, arg: usize, _a3: usize, _a4: usize, _a5: usize) -> c_int {
    if option == 15 {
        // PR_SET_NAME
        let name = crate::cstr(arg as *const c_char);
        (pal().thread_set_name)(name.as_ptr(), name.len());
    }
    0
}

/// The C library the image's code was built for.
#[no_mangle]
pub extern "C" fn gnu_get_libc_version() -> *const c_char {
    c"2.39".as_ptr()
}

#[no_mangle]
pub extern "C" fn getpid() -> c_int {
    PID
}

#[no_mangle]
pub extern "C" fn getppid() -> c_int {
    1
}

#[no_mangle]
pub extern "C" fn gettid() -> c_int {
    crate::pthread::pthread_self() as c_int
}

#[no_mangle]
pub extern "C" fn getuid() -> u32 {
    0
}

#[no_mangle]
pub extern "C" fn geteuid() -> u32 {
    0
}

#[no_mangle]
pub extern "C" fn getpgid(_pid: c_int) -> c_int {
    PID
}

#[no_mangle]
pub extern "C" fn getsid(_pid: c_int) -> c_int {
    PID
}

#[repr(C)]
pub struct IoVec {
    pub base: *mut u8,
    pub len: usize,
}

/// Reads this process's own memory without faulting on what is not there: how a fault
/// handler looks at an address it does not trust.
#[no_mangle]
pub unsafe extern "C" fn process_vm_readv(pid: c_int, local: *const IoVec, local_count: u64, remote: *const IoVec, remote_count: u64, _flags: u64) -> isize {
    if pid != PID {
        return crate::fail_long(ESRCH);
    }
    let (mut done, mut li, mut lo) = (0usize, 0u64, 0usize);
    for ri in 0..remote_count {
        let source = &*remote.add(ri as usize);
        let mut taken = 0;
        while taken < source.len && li < local_count {
            let target = &*local.add(li as usize);
            let piece = (source.len - taken).min(target.len - lo);
            if piece != 0 && !crate::pthread::copy_guarded(target.base.add(lo), source.base.add(taken), piece) {
                return if done != 0 { done as isize } else { crate::fail_long(EFAULT) };
            }
            done += piece;
            taken += piece;
            lo += piece;
            if lo == target.len {
                li += 1;
                lo = 0;
            }
        }
    }
    done as isize
}

const FUTEX_WAIT: c_int = 0;
const FUTEX_WAKE: c_int = 1;
const FUTEX_WAIT_BITSET: c_int = 9;
const FUTEX_WAKE_BITSET: c_int = 10;
const FUTEX_CLOCK_REALTIME: c_int = 256;

/// `futex(2)`: the wait and wake operations, which is what locks are built from.
unsafe fn futex(word: *const u32, op: c_int, value: u32, timeout: *const Timespec) -> c_long {
    match op & 0x7F {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let timeout_ns = if timeout.is_null() {
                -1
            } else {
                let Some(ns) = timespec_ns(timeout) else { return c_long::from(fail(EINVAL)) };
                // FUTEX_WAIT counts from now; the bitset form names a moment.
                let relative = if op & 0x7F == FUTEX_WAIT { ns } else { ns.saturating_sub(now_ns(if op & FUTEX_CLOCK_REALTIME != 0 { CLOCK_REALTIME } else { 1 })) };
                if relative == 0 {
                    return c_long::from(fail(if word.read_volatile() == value { ETIMEDOUT } else { EAGAIN }));
                }
                relative.min(i64::MAX as u64) as i64
            };
            match futex_wait(word, value, timeout_ns) {
                0 => 0,
                e => c_long::from(fail(-e)),
            }
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => c_long::from(futex_wake(word, value.min(i32::MAX as u32))),
        _ => c_long::from(fail(ENOSYS)),
    }
}

fn tgkill(pid: usize, tid: usize, signal: usize) -> c_long {
    let errno = match tgkill::target(pid, tid, signal) {
        Err(tgkill::Error::Invalid) => EINVAL,
        Err(tgkill::Error::OtherProcess) => ESRCH,
        // SAFETY: the shim checks this scalar tid against its live thread table
        // under lock. A stale tid is never dereferenced as a pthread pointer.
        Ok((tid, sig)) => unsafe { crate::pthread::pthread_kill(tid, sig) },
    };
    if errno == 0 { 0 } else { c_long::from(fail(errno)) }
}

/// `syscall(2)` for the numbers the image's code uses directly; the others do not exist
/// (`ENOSYS`), which is what that code falls back from.
#[no_mangle]
pub unsafe extern "C" fn syscall(number: c_long, a1: usize, a2: usize, a3: usize, a4: usize, _a5: usize, _a6: usize) -> c_long {
    #[cfg(target_arch = "x86_64")]
    match number {
        24 => c_long::from(sched_yield()),
        39 => c_long::from(PID),
        186 => c_long::from(gettid()),
        202 => futex(a1 as *const u32, a2 as c_int, a3 as u32, a4 as *const Timespec),
        227 => c_long::from(clock_settime(a1 as c_int, a2 as *const Timespec)),
        228 => c_long::from(clock_gettime(a1 as c_int, a2 as *mut Timespec)),
        234 => tgkill(a1, a2, a3),
        318 => getrandom(a1 as *mut c_void, a2, a3 as u32) as c_long,
        _ => c_long::from(fail(ENOSYS)),
    }
    #[cfg(target_arch = "aarch64")]
    match number {
        98 => futex(a1 as *const u32, a2 as c_int, a3 as u32, a4 as *const Timespec),
        112 => c_long::from(clock_settime(a1 as c_int, a2 as *const Timespec)),
        113 => c_long::from(clock_gettime(a1 as c_int, a2 as *mut Timespec)),
        124 => c_long::from(sched_yield()),
        131 => tgkill(a1, a2, a3),
        // LLVM libunwind probes readable code pages via SYS_rt_sigprocmask(-1, addr, NULL, 8)
        // and treats errno == EFAULT as unreadable.
        135 if a1 as isize == -1 && a2 != 0 => {
            let mut probe = 0u8;
            if crate::pthread::copy_guarded(&mut probe, a2 as *const u8, 1) {
                c_long::from(fail(EINVAL))
            } else {
                c_long::from(fail(EFAULT))
            }
        }
        172 => c_long::from(PID),
        178 => c_long::from(gettid()),
        278 => getrandom(a1 as *mut c_void, a2, a3 as u32) as c_long,
        _ => c_long::from(fail(ENOSYS)),
    }
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::map_linux_sched;
    use makepad_os_core::abi::*;

    #[test]
    fn mildly_nice_threads_may_run_on_any_core() {
        for nice in 2..=7 { assert_eq!(map_linux_sched(nice, 0), (SCHED_CLASS_NORMAL, CORE_PREF_ANY), "nice {nice}"); }
        assert_eq!(map_linux_sched(1, 0), (SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG));
        assert_eq!(map_linux_sched(8, 0), (SCHED_CLASS_BACKGROUND, CORE_PREF_LITTLE_ONLY));
        // SCHED_BATCH and SCHED_IDLE keep to the little cores whatever the nice value.
        assert_eq!(map_linux_sched(2, 3), (SCHED_CLASS_BACKGROUND, CORE_PREF_LITTLE_ONLY));
        assert_eq!(map_linux_sched(2, 5), (SCHED_CLASS_IDLE, CORE_PREF_LITTLE_ONLY));
    }
}
