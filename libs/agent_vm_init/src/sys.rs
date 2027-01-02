//! The system calls std has no API for. This is the only module of the crate
//! that holds unsafe code; everything it exports is a safe function.

#![allow(unsafe_code)]

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::raw::{c_int, c_ulong};
use std::os::unix::process::CommandExt;
use std::process::Command;

extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn setsid() -> c_int;
    fn signal(signum: c_int, handler: usize) -> usize;
    fn raise(sig: c_int) -> c_int;
    fn poll(fds: *mut PollFd, nfds: NFds, timeout: c_int) -> c_int;
    fn shutdown(fd: c_int, how: c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn dup2(from: c_int, to: c_int) -> c_int;
}

/// Takes this process's standard input: the programs it starts find an empty one.
pub fn take_stdin() -> io::Result<OwnedFd> {
    let own = io::stdin().as_fd().try_clone_to_owned()?;
    let null = File::open("/dev/null")?;
    // SAFETY: dup2 takes two integers. Descriptor 0 is std's, which never closes it.
    check(unsafe { dup2(null.as_raw_fd(), 0) })?;
    Ok(own)
}

/// `struct pollfd`.
#[repr(C)]
struct PollFd {
    fd: c_int,
    events: std::os::raw::c_short,
    revents: std::os::raw::c_short,
}
#[cfg(target_os = "linux")]
type NFds = c_ulong;
#[cfg(target_os = "macos")]
type NFds = std::os::raw::c_uint;

/// What [`wait_ready`] waits for: data to read, or room to write.
pub const POLLIN: std::os::raw::c_short = 1;
pub const POLLOUT: std::os::raw::c_short = 4;

/// Waits until `fd` is ready for `events` ([`POLLIN`] or [`POLLOUT`]) or
/// `wake` can be read (it was hung up): `false` once `wake` can, whatever
/// `fd` is, `true` when only `fd` is ready.
pub fn wait_ready(fd: c_int, events: std::os::raw::c_short, wake: c_int) -> io::Result<bool> {
    let mut fds = [PollFd { fd, events, revents: 0 }, PollFd { fd: wake, events: POLLIN, revents: 0 }];
    loop {
        // SAFETY: poll reads and writes the two `pollfd`s of `fds`.
        if unsafe { poll(fds.as_mut_ptr(), 2, -1) } >= 0 {
            return Ok(fds[1].revents == 0);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Waits until one of four descriptors is ready (a negative one is skipped)
/// or `patience` passed: which of them have something to report, a hang-up or
/// error included.
pub fn poll_ready(wanted: [(c_int, std::os::raw::c_short); 4], patience: Option<std::time::Duration>) -> io::Result<[bool; 4]> {
    let mut fds = wanted.map(|(fd, events)| PollFd { fd, events, revents: 0 });
    // Rounded up, so a wait never ends just short of the patience.
    let timeout = patience.map_or(-1, |p| p.as_nanos().div_ceil(1_000_000).min(c_int::MAX as u128) as c_int);
    // SAFETY: poll reads and writes the four `pollfd`s of `fds`.
    if unsafe { poll(fds.as_mut_ptr(), 4, timeout) } < 0 {
        let err = io::Error::last_os_error();
        // The caller looks again.
        return if err.kind() == io::ErrorKind::Interrupted { Ok([false; 4]) } else { Err(err) };
    }
    Ok(fds.map(|fd| fd.revents != 0))
}

/// Makes reads and writes on `fd` (its open file, so every descriptor on
/// it) fail with `WouldBlock` instead of waiting.
pub fn set_nonblocking(fd: c_int) -> io::Result<()> {
    const F_GETFL: c_int = 3;
    const F_SETFL: c_int = 4;
    // SAFETY: fcntl with F_GETFL and F_SETFL takes and returns plain integers.
    let flags = check(unsafe { fcntl(fd, F_GETFL) })?;
    // SAFETY: as above.
    check(unsafe { fcntl(fd, F_SETFL, flags | consts::O_NONBLOCK) })?;
    Ok(())
}

/// Shuts the socket `fd` down both ways (`SHUT_RDWR`); on any other
/// descriptor this does nothing.
pub fn shutdown_socket(fd: c_int) {
    // SAFETY: shutdown takes a descriptor number and no memory.
    unsafe { shutdown(fd, 2) };
}

/// `SIGPIPE` on Linux and macOS alike.
const SIGPIPE: c_int = 13;
/// `SIG_DFL`.
const SIG_DFL: usize = 0;

#[cfg(target_os = "linux")]
mod consts {
    use std::os::raw::c_ulong;
    pub const TIOCSWINSZ: c_ulong = 0x5414;
    pub const TIOCSCTTY: c_ulong = 0x540E;
    pub const TIOCGPTN: c_ulong = 0x8004_5430;
    pub const TIOCSPTLCK: c_ulong = 0x4004_5431;
    pub const O_NOCTTY: i32 = 0o400;
    pub const O_NONBLOCK: i32 = 0o4000;
}

#[cfg(target_os = "macos")]
mod consts {
    use std::os::raw::c_ulong;
    pub const TIOCSWINSZ: c_ulong = 0x8008_7467;
    pub const TIOCSCTTY: c_ulong = 0x2000_7461;
    pub const TIOCPTYGRANT: c_ulong = 0x2000_7454;
    pub const TIOCPTYUNLK: c_ulong = 0x2000_7452;
    pub const TIOCPTYGNAME: c_ulong = 0x4080_7453;
    pub const O_NOCTTY: i32 = 0x20000;
    pub const O_NONBLOCK: i32 = 0x0004;
}

#[repr(C)]
struct WinSize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

fn check(ret: c_int) -> io::Result<c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// How a child ended. `signal` is 0 for a normal exit; a child a signal ended
/// reports the shell's `128 + signal` as its code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitInfo {
    pub code: i32,
    pub signal: i32,
}

fn decode_wait_status(status: c_int) -> ExitInfo {
    let signal = status & 0x7f;
    if signal == 0 {
        ExitInfo { code: (status >> 8) & 0xff, signal: 0 }
    } else {
        ExitInfo { code: 128 + signal, signal }
    }
}

/// Sets the window size of the terminal behind `pty`.
pub fn set_window_size(pty: &File, cols: u16, rows: u16) -> io::Result<()> {
    let size = WinSize { ws_row: rows.max(1), ws_col: cols.max(1), ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCSWINSZ reads one `winsize` through the pointer, which is
    // valid for the call.
    check(unsafe { ioctl(pty.as_raw_fd(), consts::TIOCSWINSZ, &size as *const WinSize) })?;
    Ok(())
}

/// Opens a new pseudo terminal: the master, and the slave ready to become a
/// child's standard streams.
pub fn open_pty(cols: u16, rows: u16) -> io::Result<(File, File)> {
    use std::os::unix::fs::OpenOptionsExt;
    let master = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(consts::O_NOCTTY)
        .open("/dev/ptmx")?;
    let slave_path = slave_path(&master)?;
    let slave = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(consts::O_NOCTTY)
        .open(slave_path)?;
    set_window_size(&master, cols, rows)?;
    Ok((master, slave))
}

#[cfg(target_os = "linux")]
fn slave_path(master: &File) -> io::Result<String> {
    let unlock: c_int = 0;
    // SAFETY: TIOCSPTLCK reads one int through the pointer.
    check(unsafe { ioctl(master.as_raw_fd(), consts::TIOCSPTLCK, &unlock as *const c_int) })?;
    let mut number: u32 = 0;
    // SAFETY: TIOCGPTN writes one unsigned int through the pointer.
    check(unsafe { ioctl(master.as_raw_fd(), consts::TIOCGPTN, &mut number as *mut u32) })?;
    Ok(format!("/dev/pts/{number}"))
}

#[cfg(target_os = "macos")]
fn slave_path(master: &File) -> io::Result<String> {
    let fd = master.as_raw_fd();
    let mut name = [0u8; 128];
    // SAFETY: the grant and unlock requests take no argument; TIOCPTYGNAME
    // writes at most 128 bytes, the size of `name`.
    unsafe {
        check(ioctl(fd, consts::TIOCPTYGRANT))?;
        check(ioctl(fd, consts::TIOCPTYUNLK))?;
        check(ioctl(fd, consts::TIOCPTYGNAME, name.as_mut_ptr()))?;
    }
    let len = name.iter().position(|b| *b == 0).unwrap_or(name.len());
    String::from_utf8(name[..len].to_vec())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "pty name is not UTF-8"))
}

/// Makes the child `command` starts a session leader whose controlling
/// terminal is its standard input (the PTY slave the caller set there).
pub fn make_session_leader(command: &mut Command) {
    // SAFETY: the closure runs in the forked child before exec and calls only
    // async-signal-safe functions (setsid, ioctl); it allocates nothing.
    unsafe {
        command.pre_exec(|| {
            check(setsid())?;
            check(ioctl(0, consts::TIOCSCTTY, 0 as c_int))?;
            Ok(())
        });
    }
}

/// Sends `signum` to the process group `pid` leads, or to `pid` alone when it
/// leads none. Refuses pids that would address every process.
pub fn signal_group(pid: i32, signum: i32) -> io::Result<()> {
    if pid <= 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "refusing to signal pid <= 1"));
    }
    if !(1..=64).contains(&signum) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "signal number out of range"));
    }
    // SAFETY: kill takes two integers; `-pid` is below -1, a process group.
    if unsafe { kill(-pid, signum) } == 0 {
        return Ok(());
    }
    // SAFETY: as above, for the single process.
    check(unsafe { kill(pid, signum) })?;
    Ok(())
}

/// Makes the child `command` starts a session leader, so also the leader of
/// its own process group, with `SIGINT` and `SIGQUIT` at their defaults
/// whatever this process was started with.
pub fn make_group_leader(command: &mut Command) {
    const SIGINT: c_int = 2;
    const SIGQUIT: c_int = 3;
    // SAFETY: the closure runs in the forked child before exec and calls only
    // async-signal-safe functions (signal, setsid); it allocates nothing.
    // `SIG_DFL` is the default action, not a function pointer.
    unsafe {
        command.pre_exec(|| {
            signal(SIGINT, SIG_DFL);
            signal(SIGQUIT, SIG_DFL);
            check(setsid())?;
            Ok(())
        });
    }
}

/// Sends `signum` to the process group `pid` led, and to nothing else: for a
/// leader that was already collected.
pub fn signal_group_only(pid: i32, signum: i32) -> io::Result<()> {
    if pid <= 1 || !(1..=64).contains(&signum) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "refusing to signal that group"));
    }
    // SAFETY: kill takes two integers; `-pid` is below -1, a process group.
    check(unsafe { kill(-pid, signum) })?;
    Ok(())
}

/// Waits for any child to end and collects it: PID 1 reaping the orphans it
/// inherits. `ECHILD` means there is no child left.
pub fn wait_any() -> io::Result<(i32, ExitInfo)> {
    loop {
        let mut status: c_int = 0;
        // SAFETY: waitpid writes one int through the pointer.
        let ret = unsafe { waitpid(-1, &mut status as *mut c_int, 0) };
        if ret >= 0 {
            return Ok((ret, decode_wait_status(status)));
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Ends this process the way a tool whose reader went away ends: by
/// `SIGPIPE` with its default action (Rust starts with it ignored), so the
/// parent sees a signal death, as with the real tool. If the signal does not
/// end the process, it exits with the shell's `128 + SIGPIPE`.
pub fn die_of_sigpipe() -> ! {
    // SAFETY: `signal` takes an integer and a handler value; `SIG_DFL` is
    // the default action, not a function pointer. `raise` takes an integer.
    unsafe {
        signal(SIGPIPE, SIG_DFL);
        raise(SIGPIPE);
    }
    std::process::exit(128 + SIGPIPE)
}

/// Flushes the file system `path` is on, so writes the guest kernel still
/// holds reach its server (the soft VM's workspace) before the host reads
/// it. Linux `syncfs`; elsewhere an `fsync` of `path` itself.
pub fn syncfs_path(path: &std::path::Path) -> io::Result<()> {
    syncfs(&File::open(path)?)
}

/// [`syncfs_path`] for the file system of an open file. On Linux it also tells of writes that
/// failed since the file was opened.
pub fn syncfs(file: &File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        extern "C" {
            fn syncfs(fd: c_int) -> c_int;
        }
        // SAFETY: syncfs takes a descriptor `file` owns for the call.
        check(unsafe { syncfs(file.as_raw_fd()) })?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        file.sync_all()
    }
}

/// How far ahead of the clock a `ClockSync` must be to move it: the clock
/// runs on between reading it and setting it, and a step smaller than this
/// could land behind where it got to.
pub const CLOCK_FORWARD_MARGIN_NS: u64 = 1_000_000;

/// Whether a sync to `epoch_ns` moves a clock reading `now_ns` forward only:
/// it must be more than [`CLOCK_FORWARD_MARGIN_NS`] ahead.
pub fn clock_moves_forward(now_ns: u64, epoch_ns: u64) -> bool {
    epoch_ns > now_ns.saturating_add(CLOCK_FORWARD_MARGIN_NS)
}

/// A file over a raw descriptor this module just created.
#[cfg(target_os = "linux")]
fn file_from_fd(fd: c_int) -> File {
    use std::os::fd::FromRawFd;
    // SAFETY: `fd` is a descriptor the caller just got from the kernel and
    // owns; nothing else closes it.
    File::from(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::CString;
    use std::os::raw::{c_char, c_void};

    extern "C" {
        fn mount(
            source: *const c_char,
            target: *const c_char,
            fstype: *const c_char,
            flags: c_ulong,
            data: *const c_void,
        ) -> c_int;
        fn clock_settime(clock: c_int, tp: *const TimeSpec) -> c_int;
        fn adjtimex(buf: *mut Timex) -> c_int;
        fn fstatfs(fd: c_int, buf: *mut StatFs) -> c_int;
        fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
        fn connect(fd: c_int, addr: *const c_void, len: u32) -> c_int;
        fn reboot(cmd: c_int) -> c_int;
        fn sync();
        fn swapon(path: *const c_char, flags: c_int) -> c_int;
        fn sysconf(name: c_int) -> std::os::raw::c_long;
    }

    const AF_INET: c_int = 2;
    const AF_VSOCK: c_int = 40;
    const SOCK_STREAM: c_int = 1;
    const SOCK_DGRAM: c_int = 2;
    const SOCK_CLOEXEC: c_int = 0o2000000;
    const SIOCGIFFLAGS: c_ulong = 0x8913;
    const SIOCSIFFLAGS: c_ulong = 0x8914;
    const SIOCSIFADDR: c_ulong = 0x8916;
    const SIOCSIFNETMASK: c_ulong = 0x891c;
    const IFF_UP: i16 = 0x1;
    const IFF_RUNNING: i16 = 0x40;
    const LINUX_REBOOT_CMD_POWER_OFF: c_int = 0x4321_fedc;
    /// `mount(2)` flag: mount read-only.
    pub const MS_RDONLY: c_ulong = 1;
    /// `mount(2)` flag: change the flags of a mounted file system.
    pub const MS_REMOUNT: c_ulong = 32;
    /// `_IOW('R', 0x03, int[2])`: credit entropy to the kernel pool.
    const RNDADDENTROPY: c_ulong = 0x4008_5203;
    /// `_IO('R', 0x07)`: reseed the CRNG from the pool now.
    const RNDRESEEDCRNG: c_ulong = 0x5207;
    const CLOCK_REALTIME: c_int = 0;
    const SC_PAGESIZE: c_int = 30;
    /// `_IO(0x12, 97)`, on arm64 and x86-64 alike.
    const BLKFLSBUF: c_ulong = 0x1261;

    /// The `long` of the kernel's `struct timespec` and `struct timex`: 64
    /// bits on 64-bit Linux and on x32 (32-bit pointers, 64-bit fields), 32
    /// bits on other 32-bit Linux.
    #[cfg(any(target_pointer_width = "64", target_arch = "x86_64"))]
    type KLong = i64;
    #[cfg(not(any(target_pointer_width = "64", target_arch = "x86_64")))]
    type KLong = i32;

    #[repr(C)]
    struct TimeSpec {
        tv_sec: KLong,
        tv_nsec: KLong,
    }

    /// `CLOCK_REALTIME` now, in nanoseconds after the epoch.
    fn realtime_ns() -> u64 {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        since.map_or(0, |d| d.as_nanos().min(u128::from(u64::MAX)) as u64)
    }

    /// `struct rand_pool_info` with room for one resume seed.
    #[repr(C)]
    struct RandPoolInfo {
        entropy_count: c_int,
        buf_size: c_int,
        buf: [u8; 64],
    }

    fn cstring(s: &str) -> io::Result<CString> {
        CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in a path"))
    }

    /// Kills the process `pid`, whoever started it. Only PID 1 may: elsewhere it could end the
    /// caller's own session.
    pub fn end_process(pid: i32) -> io::Result<()> {
        if std::process::id() != 1 || pid <= 1 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "only PID 1 ends other processes"));
        }
        // SAFETY: kill takes two integers; `pid` is above 1, a single process.
        match check(unsafe { super::kill(pid, makepad_agent_vm_proto::SIGKILL) }) {
            // ESRCH: it has ended.
            Err(e) if e.raw_os_error() != Some(3) => Err(e),
            _ => Ok(()),
        }
    }

    /// `mount(2)` with no flags: `source` of type `fstype` onto `target`.
    pub fn mount_fs(source: &str, target: &str, fstype: &str, data: Option<&str>) -> io::Result<()> {
        mount_fs_with_flags(source, target, fstype, 0, data)
    }

    /// `mount(2)` with `flags` (such as [`MS_RDONLY`]).
    pub fn mount_fs_with_flags(
        source: &str,
        target: &str,
        fstype: &str,
        flags: c_ulong,
        data: Option<&str>,
    ) -> io::Result<()> {
        let source = cstring(source)?;
        let target = cstring(target)?;
        let fstype = cstring(fstype)?;
        let data = data.map(cstring).transpose()?;
        let data_ptr = data.as_ref().map_or(std::ptr::null(), |d| d.as_ptr() as *const c_void);
        // SAFETY: every pointer is a NUL-terminated string that lives across
        // the call, or null for the optional data.
        check(unsafe { mount(source.as_ptr(), target.as_ptr(), fstype.as_ptr(), flags, data_ptr) })?;
        Ok(())
    }

    /// The kernel's page size: 4 KiB on x86-64, up to 64 KiB on arm64.
    pub fn page_size() -> io::Result<usize> {
        // SAFETY: sysconf takes one integer.
        match unsafe { sysconf(SC_PAGESIZE) } {
            n if n > 0 => Ok(n as usize),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// Drops what the kernel has cached of the block device `disk`, once written out. Needs
    /// `CAP_SYS_ADMIN`.
    pub fn flush_block_cache(disk: &File) -> io::Result<()> {
        // SAFETY: BLKFLSBUF takes no argument.
        check(unsafe { ioctl(disk.as_raw_fd(), BLKFLSBUF, 0 as c_int) })?;
        Ok(())
    }

    /// `swapon(2)`: the kernel pages to the formatted device at `path` from now on.
    pub fn swap_on(path: &str) -> io::Result<()> {
        let path = cstring(path)?;
        // SAFETY: `path` is a NUL-terminated string that lives across the call.
        check(unsafe { swapon(path.as_ptr(), 0) })?;
        Ok(())
    }

    /// Mixes `seed` into the kernel's entropy pool, crediting all 512 bits,
    /// then reseeds the CRNG from it at once: after this, every clone of one
    /// template draws different random numbers. Needs `CAP_SYS_ADMIN`.
    pub fn seed_kernel_rng(seed: &[u8; 64]) -> io::Result<()> {
        let random = File::open("/dev/urandom")?;
        let info = RandPoolInfo { entropy_count: 512, buf_size: 64, buf: *seed };
        // SAFETY: RNDADDENTROPY reads one `rand_pool_info` header and then
        // `buf_size` (64) bytes, all inside `info`, valid for the call.
        check(unsafe { ioctl(random.as_raw_fd(), RNDADDENTROPY, &info as *const RandPoolInfo) })?;
        // SAFETY: RNDRESEEDCRNG takes no argument.
        check(unsafe { ioctl(random.as_raw_fd(), RNDRESEEDCRNG, 0 as c_int) })?;
        Ok(())
    }

    /// Sets `CLOCK_REALTIME` to `epoch_ns` nanoseconds after the epoch; a
    /// time whose seconds do not fit the kernel's `long` is refused, never
    /// wrapped to another date.
    pub fn set_realtime(epoch_ns: u64) -> io::Result<()> {
        if epoch_ns == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "no wall clock given"));
        }
        let tv_sec = KLong::try_from(epoch_ns / 1_000_000_000)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the wall clock is past this system's time range"))?;
        let ts = TimeSpec { tv_sec, tv_nsec: (epoch_ns % 1_000_000_000) as KLong };
        // SAFETY: clock_settime reads one `timespec` through the pointer.
        check(unsafe { clock_settime(CLOCK_REALTIME, &ts as *const TimeSpec) })?;
        Ok(())
    }

    /// `struct timex` (its size is checked per target below); only `modes`
    /// and `time` are filled in.
    #[repr(C)]
    #[derive(Default)]
    struct Timex {
        modes: std::os::raw::c_uint,
        offset: KLong,
        freq: KLong,
        maxerror: KLong,
        esterror: KLong,
        status: c_int,
        constant: KLong,
        precision: KLong,
        tolerance: KLong,
        time_sec: KLong,
        /// Nanoseconds with `ADJ_NANO`.
        time_usec: KLong,
        tick: KLong,
        ppsfreq: KLong,
        jitter: KLong,
        shift: c_int,
        stabil: KLong,
        jitcnt: KLong,
        calcnt: KLong,
        errcnt: KLong,
        stbcnt: KLong,
        tai: c_int,
        reserved: [c_int; 11],
    }

    /// Moves `CLOCK_REALTIME` forward to `epoch_ns`, never back: a time not
    /// clearly ahead of the clock ([`clock_moves_forward`]) is left alone,
    /// and the step is an offset the kernel adds to the clock as it reads
    /// at that moment (`adjtimex` with `ADJ_SETOFFSET | ADJ_NANO`), so
    /// however late the call runs, the clock only moves ahead. `Ok(true)`
    /// when it moved.
    pub fn set_realtime_forward(epoch_ns: u64) -> io::Result<bool> {
        let now = realtime_ns();
        if !clock_moves_forward(now, epoch_ns) {
            return Ok(false);
        }
        step_realtime(epoch_ns, epoch_ns - now).map(|()| true)
    }

    /// Steps the clock ahead by `delta_ns`, toward `epoch_ns`. A step whose
    /// seconds do not fit [`KLong`] sets the clock to `epoch_ns` instead,
    /// only while that is still ahead of it ([`set_realtime`] refuses a
    /// time it cannot hold).
    fn step_realtime(epoch_ns: u64, delta_ns: u64) -> io::Result<()> {
        const ADJ_SETOFFSET: std::os::raw::c_uint = 0x0100;
        const ADJ_NANO: std::os::raw::c_uint = 0x2000;
        let Ok(time_sec) = KLong::try_from(delta_ns / 1_000_000_000) else {
            return if epoch_ns > realtime_ns() { set_realtime(epoch_ns) } else { Ok(()) };
        };
        let mut tx = Timex {
            modes: ADJ_SETOFFSET | ADJ_NANO,
            time_sec,
            time_usec: (delta_ns % 1_000_000_000) as KLong,
            ..Timex::default()
        };
        // SAFETY: adjtimex reads and writes one `struct timex`, all of `tx`.
        check(unsafe { adjtimex(&mut tx) })?;
        Ok(())
    }

    /// Whether the kernel has a guest-to-host vsock transport: `/dev/vsock`
    /// names a guest context id (3 and up) for this machine. The vsock core
    /// alone, or only its loopback, answers `VMADDR_CID_ANY` or 1.
    pub fn vsock_available() -> bool {
        const IOCTL_VM_SOCKETS_GET_LOCAL_CID: c_ulong = 0x7b9;
        let Ok(dev) = File::open("/dev/vsock") else { return false };
        let mut cid: u32 = u32::MAX;
        // SAFETY: the ioctl writes one `u32` through the pointer.
        let ret = unsafe { ioctl(dev.as_raw_fd(), IOCTL_VM_SOCKETS_GET_LOCAL_CID, &mut cid as *mut u32) };
        ret >= 0 && (3..u32::MAX).contains(&cid)
    }

    /// The start of `struct statfs`, the same on every Linux ABI: `f_type`
    /// and `f_bsize`, a kernel `long` each.
    #[repr(C)]
    struct StatFsPrefix {
        f_type: KLong,
        f_bsize: KLong,
    }

    /// `struct statfs`: only `f_type` is read; the rest is room for the
    /// kernel to fill.
    #[repr(C)]
    struct StatFs {
        prefix: StatFsPrefix,
        rest: [u64; 32],
    }

    // The sizes the kernel ABI fixes, stated per target rather than derived
    // from `KLong`, so a wrong width for a target fails to build: 64-bit
    // Linux and x32 (`x86_64` with 32-bit pointers) have 64-bit fields,
    // other 32-bit Linux 32-bit ones.
    #[cfg(any(target_pointer_width = "64", target_arch = "x86_64"))]
    const _: () = {
        assert!(size_of::<KLong>() == 8, "the kernel's long is 64 bits here");
        assert!(size_of::<Timex>() == 208, "struct timex");
        assert!(size_of::<TimeSpec>() == 16, "struct timespec");
        assert!(size_of::<StatFsPrefix>() == 16, "f_type and f_bsize of struct statfs");
    };
    #[cfg(all(target_pointer_width = "32", not(target_arch = "x86_64")))]
    const _: () = {
        assert!(size_of::<KLong>() == 4, "the kernel's long is 32 bits here");
        assert!(size_of::<Timex>() == 128, "struct timex");
        assert!(size_of::<TimeSpec>() == 8, "struct timespec");
        assert!(size_of::<StatFsPrefix>() == 8, "f_type and f_bsize of struct statfs");
    };

    /// The `f_type` of a FUSE file system (virtio-fs is one).
    pub const FUSE_SUPER_MAGIC: i64 = 0x6573_5546;

    /// The file system type (`statfs` `f_type`) `path` is on.
    pub fn fs_magic(path: &std::path::Path) -> io::Result<i64> {
        let dir = File::open(path)?;
        let mut buf = StatFs { prefix: StatFsPrefix { f_type: 0, f_bsize: 0 }, rest: [0; 32] };
        // SAFETY: fstatfs writes one `struct statfs`, which fits in `buf`,
        // for the descriptor `dir` owns.
        check(unsafe { fstatfs(dir.as_raw_fd(), &mut buf) })?;
        Ok(buf.prefix.f_type as i64)
    }

    /// PID 1's resume order (Plan §4.2): seed and reseed the kernel CSPRNG,
    /// then set the wall clock. `(clock_ok, rng_ok)` for the `ResumeAck`.
    /// An all-zero seed is refused: it would make clones share a stream.
    pub fn apply_resume_seed(entropy: &[u8; 64], epoch_ns: u64) -> (bool, bool) {
        let rng_ok = entropy.iter().any(|b| *b != 0) && seed_kernel_rng(entropy).is_ok();
        let clock_ok = set_realtime(epoch_ns).is_ok();
        (clock_ok, rng_ok)
    }

    #[repr(C)]
    struct SockAddrVm {
        svm_family: u16,
        svm_reserved1: u16,
        svm_port: u32,
        svm_cid: u32,
        svm_zero: [u8; 4],
    }

    /// A connected `AF_VSOCK` stream to `cid`:`port`.
    pub fn vsock_connect(cid: u32, port: u32) -> io::Result<File> {
        // SAFETY: socket takes three integers.
        let fd = check(unsafe { socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC, 0) })?;
        let stream = file_from_fd(fd);
        let addr = SockAddrVm {
            svm_family: AF_VSOCK as u16,
            svm_reserved1: 0,
            svm_port: port,
            svm_cid: cid,
            svm_zero: [0; 4],
        };
        // SAFETY: `addr` is a whole sockaddr_vm and its size is passed.
        check(unsafe {
            connect(
                stream.as_raw_fd(),
                &addr as *const SockAddrVm as *const c_void,
                std::mem::size_of::<SockAddrVm>() as u32,
            )
        })?;
        Ok(stream)
    }

    /// `struct ifreq`: the interface name and a 24-byte union.
    #[repr(C)]
    struct IfReq {
        name: [u8; 16],
        data: [u8; 24],
    }

    fn ifreq(name: &str) -> IfReq {
        let mut req = IfReq { name: [0; 16], data: [0; 24] };
        let bytes = name.as_bytes();
        let len = bytes.len().min(15);
        req.name[..len].copy_from_slice(&bytes[..len]);
        req
    }

    /// A `sockaddr_in` for `addr` in the union of an `ifreq`.
    fn set_inet_addr(req: &mut IfReq, addr: [u8; 4]) {
        req.data = [0; 24];
        req.data[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
        req.data[4..8].copy_from_slice(&addr);
    }

    /// Gives the loopback interface 127.0.0.1/8 and brings it up.
    pub fn configure_loopback() -> io::Result<()> {
        // SAFETY: socket takes three integers.
        let fd = check(unsafe { socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0) })?;
        let sock = file_from_fd(fd);
        let fd = sock.as_raw_fd();
        let mut req = ifreq("lo");
        // SAFETY: each request reads or writes one `ifreq` through the
        // pointer, which is valid for the call.
        unsafe {
            set_inet_addr(&mut req, [127, 0, 0, 1]);
            check(ioctl(fd, SIOCSIFADDR, &req as *const IfReq))?;
            set_inet_addr(&mut req, [255, 0, 0, 0]);
            check(ioctl(fd, SIOCSIFNETMASK, &req as *const IfReq))?;
            req.data = [0; 24];
            check(ioctl(fd, SIOCGIFFLAGS, &mut req as *mut IfReq))?;
            let flags = i16::from_ne_bytes([req.data[0], req.data[1]]) | IFF_UP | IFF_RUNNING;
            req.data[..2].copy_from_slice(&flags.to_ne_bytes());
            check(ioctl(fd, SIOCSIFFLAGS, &req as *const IfReq))?;
        }
        Ok(())
    }

    /// Flushes file systems and powers the machine off. For PID 1 only: it
    /// returns only when the kernel refused.
    pub fn power_off() -> io::Error {
        // SAFETY: both calls take no pointers.
        unsafe {
            sync();
            reboot(LINUX_REBOOT_CMD_POWER_OFF);
        }
        io::Error::last_os_error()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_status_decoding() {
        assert_eq!(decode_wait_status(0), ExitInfo { code: 0, signal: 0 });
        assert_eq!(decode_wait_status(3 << 8), ExitInfo { code: 3, signal: 0 });
        assert_eq!(decode_wait_status(9), ExitInfo { code: 137, signal: 9 });
        // A core-dump flag beside the signal number changes nothing.
        assert_eq!(decode_wait_status(0x80 | 11), ExitInfo { code: 139, signal: 11 });
    }

    #[test]
    fn signal_group_refuses_dangerous_targets() {
        for pid in [-1, 0, 1] {
            assert_eq!(
                signal_group(pid, 15).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "pid {pid}"
            );
        }
        assert_eq!(signal_group(4_000_000, 0).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(signal_group(4_000_000, 65).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
}
