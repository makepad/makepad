//! The system calls std has no API for. This is the only module of the crate
//! that holds unsafe code; everything it exports is a safe function.

#![allow(unsafe_code)]

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::raw::{c_int, c_ulong};
use std::os::unix::process::CommandExt;
use std::process::Command;

extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn setsid() -> c_int;
}

#[cfg(target_os = "linux")]
mod consts {
    use std::os::raw::c_ulong;
    pub const TIOCSWINSZ: c_ulong = 0x5414;
    pub const TIOCSCTTY: c_ulong = 0x540E;
    pub const TIOCGPTN: c_ulong = 0x8004_5430;
    pub const TIOCSPTLCK: c_ulong = 0x4004_5431;
    pub const O_NOCTTY: i32 = 0o400;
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

/// A file over a raw descriptor this module just created.
#[cfg(target_os = "linux")]
fn file_from_fd(fd: c_int) -> File {
    use std::os::fd::{FromRawFd, OwnedFd};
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
        fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
        fn connect(fd: c_int, addr: *const c_void, len: u32) -> c_int;
        fn reboot(cmd: c_int) -> c_int;
        fn sync();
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

    fn cstring(s: &str) -> io::Result<CString> {
        CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in a path"))
    }

    /// `mount(2)` with no flags: `source` of type `fstype` onto `target`.
    pub fn mount_fs(source: &str, target: &str, fstype: &str, data: Option<&str>) -> io::Result<()> {
        let source = cstring(source)?;
        let target = cstring(target)?;
        let fstype = cstring(fstype)?;
        let data = data.map(cstring).transpose()?;
        let data_ptr = data.as_ref().map_or(std::ptr::null(), |d| d.as_ptr() as *const c_void);
        // SAFETY: every pointer is a NUL-terminated string that lives across
        // the call, or null for the optional data.
        check(unsafe { mount(source.as_ptr(), target.as_ptr(), fstype.as_ptr(), 0, data_ptr) })?;
        Ok(())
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
