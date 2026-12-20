//! UDP sockets: one several processes on one machine can bind at once, one tied to a
//! network interface, and waits until one has a datagram to read.

#[cfg(unix)]
use crate::poll;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};

/// Request queue space for bursts of datagrams, in bytes. Zero just
/// queries the queue. Return what the kernel granted, including its
/// accounting overhead. System limits may be lower than the request.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
pub fn reserve_udp_buffers(socket: &UdpSocket, receive: usize, send: usize) -> io::Result<(usize, usize)> {
    use std::os::fd::AsRawFd;
    use std::os::raw::{c_int, c_void};
    #[cfg(target_vendor = "apple")]
    let (level, rcv, snd) = (0xffff, 0x1002, 0x1001);
    #[cfg(not(target_vendor = "apple"))]
    let (level, rcv, snd) = (1, 8, 7);
    extern "C" {
        fn getsockopt(fd: c_int, level: c_int, name: c_int, value: *mut c_void, len: *mut u32) -> c_int;
        fn setsockopt(fd: c_int, level: c_int, name: c_int, value: *const c_void, len: u32) -> c_int;
    }
    let reserve = |option, bytes: usize| {
        let read = || {
            let mut size: c_int = 0;
            let mut len = std::mem::size_of_val(&size) as u32;
            // SAFETY: socket owns the fd, both options read an int, and len
            // points to the writable socklen_t for that int.
            if unsafe { getsockopt(socket.as_raw_fd(), level, option, (&mut size as *mut c_int).cast(), &mut len) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(size.max(0) as usize)
        };
        let current = read()?;
        let mut size = c_int::try_from(bytes).unwrap_or(c_int::MAX);
        while size as usize > current {
            let len = std::mem::size_of_val(&size) as u32;
            // SAFETY: the live fd is borrowed, the option takes the supplied int by value.
            if unsafe { setsockopt(socket.as_raw_fd(), level, option, (&size as *const c_int).cast(), len) } == 0 {
                return read();
            }
            // Some kernels reject a request over the limit instead of clamping it.
            size /= 2;
        }
        Ok(current)
    };
    Ok((reserve(rcv, receive)?, reserve(snd, send)?))
}

/// Bind the discovery port so several clients on ONE host can listen at
/// once (VJ + AI Content + a game all discover the same server / fleet).
///
/// Unix: `SO_REUSEADDR` + `SO_REUSEPORT` before bind — on macOS and Linux,
/// BROADCAST datagrams (which beacons are) are delivered to every member of
/// the reuse group, so all apps see the server. Raw `extern "C"` because
/// std exposes no pre-bind socket options and this crate takes no external
/// dependencies.
///
/// Windows: deliberately NOT set. `SO_REUSEADDR` on Windows allows silent
/// socket hijacking by other processes (no `SO_REUSEPORT` equivalent with
/// safe semantics), so the port stays exclusive there; a second app's bind
/// fails with `AddrInUse`, which callers surface as an explicit "discovery
/// port already in use — configure explicit endpoints" condition rather
/// than a silent security hole.
#[cfg(unix)]
pub fn bind_reuse_udp(port: u16) -> std::io::Result<UdpSocket> {
    use std::os::unix::io::FromRawFd;

    const AF_INET: i32 = 2;
    const SOCK_DGRAM: i32 = 2;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    const SOL_SOCKET: i32 = 0xffff;
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    const SOL_SOCKET: i32 = 1;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    const SO_REUSEADDR: i32 = 0x0004;
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    const SO_REUSEADDR: i32 = 2;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    const SO_REUSEPORT: i32 = 0x0200;
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    const SO_REUSEPORT: i32 = 15;

    extern "C" {
        fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
        fn setsockopt(
            fd: i32,
            level: i32,
            name: i32,
            value: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
        fn bind(fd: i32, addr: *const u8, len: u32) -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        fn close(fd: i32) -> i32;
    }

    unsafe {
        let fd = socket(AF_INET, SOCK_DGRAM, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fail = |fd: i32| -> std::io::Error {
            let e = std::io::Error::last_os_error();
            close(fd);
            e
        };
        // close-on-exec: a child the process spawns (a lease's command) must not inherit the
        // socket (std's own sockets are, this raw one was not)
        const F_SETFD: i32 = 2;
        const FD_CLOEXEC: i32 = 1;
        if fcntl(fd, F_SETFD, FD_CLOEXEC) != 0 {
            return Err(fail(fd));
        }
        let one: i32 = 1;
        let one_ptr = &one as *const i32 as *const core::ffi::c_void;
        let one_len = std::mem::size_of::<i32>() as u32;
        if setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, one_ptr, one_len) != 0 {
            return Err(fail(fd));
        }
        if setsockopt(fd, SOL_SOCKET, SO_REUSEPORT, one_ptr, one_len) != 0 {
            return Err(fail(fd));
        }
        // sockaddr_in for INADDR_ANY:port. BSD layouts carry a leading
        // sin_len byte; Linux uses a 16-bit sin_family.
        let mut addr = [0u8; 16];
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd"
        ))]
        {
            addr[0] = 16; // sin_len
            addr[1] = AF_INET as u8;
        }
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd"
        )))]
        {
            addr[0..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
        }
        addr[2..4].copy_from_slice(&port.to_be_bytes());
        // sin_addr stays 0.0.0.0.
        if bind(fd, addr.as_ptr(), 16) != 0 {
            return Err(fail(fd));
        }
        Ok(UdpSocket::from_raw_fd(fd))
    }
}

#[cfg(not(unix))]
pub fn bind_reuse_udp(port: u16) -> std::io::Result<UdpSocket> {
    UdpSocket::bind(("0.0.0.0", port))
}

/// How [`bind_udp_on_interface`] tied a socket to its interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterfaceBind {
    /// The system sends and receives only through the interface, whatever the routes prefer
    /// (`IP_BOUND_IF` on Apple systems, `SO_BINDTODEVICE` on Linux and Android).
    Device,
    /// Only the interface's IPv4 address is bound: datagrams carry it as their source, but the
    /// routes still choose the way out (Linux without the privilege `SO_BINDTODEVICE` asks for,
    /// and other systems).
    Address(Ipv4Addr),
}

/// A UDP socket on `port` (0: any free one) tied to the network interface `name` (`en1`, `eth0`),
/// so its datagrams leave through that interface even when another one comes first in the routes.
/// It says how it was tied; an interface that doesn't exist is a `NotFound` error.
pub fn bind_udp_on_interface(name: &str, port: u16) -> io::Result<(UdpSocket, InterfaceBind)> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn if_nametoindex(name: *const std::ffi::c_char) -> std::ffi::c_uint;
            fn setsockopt(fd: i32, level: i32, name: i32, value: *const core::ffi::c_void, len: u32) -> i32;
        }
        const IPPROTO_IP: i32 = 0;
        const IP_BOUND_IF: i32 = 25;
        let c_name = std::ffi::CString::new(name).map_err(|_| no_interface(name))?;
        let index = unsafe { if_nametoindex(c_name.as_ptr()) };
        if index == 0 {
            return Err(no_interface(name));
        }
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))?;
        let value: u32 = index;
        let set = unsafe {
            setsockopt(socket.as_raw_fd(), IPPROTO_IP, IP_BOUND_IF, &value as *const u32 as *const core::ffi::c_void, 4)
        };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((socket, InterfaceBind::Device))
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn setsockopt(fd: i32, level: i32, name: i32, value: *const core::ffi::c_void, len: u32) -> i32;
        }
        const SOL_SOCKET: i32 = 1;
        const SO_BINDTODEVICE: i32 = 25;
        const EPERM: i32 = 1;
        const ENODEV: i32 = 19;
        // IFNAMSIZ is 16 with its NUL.
        if name.is_empty() || name.len() >= 16 || name.contains('\0') {
            return Err(no_interface(name));
        }
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))?;
        let set = unsafe {
            setsockopt(socket.as_raw_fd(), SOL_SOCKET, SO_BINDTODEVICE, name.as_ptr() as *const core::ffi::c_void, name.len() as u32)
        };
        if set == 0 {
            return Ok((socket, InterfaceBind::Device));
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(ENODEV) => Err(no_interface(name)),
            // Older kernels keep the option for privileged processes: bind the address instead.
            Some(EPERM) => {
                drop(socket);
                bind_interface_address(name, port)
            }
            _ => Err(e),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux", target_os = "android")))]
    {
        bind_interface_address(name, port)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn bind_interface_address(name: &str, port: u16) -> io::Result<(UdpSocket, InterfaceBind)> {
    let addr = crate::netif::interfaces().into_iter().find(|i| i.name == name).map(|i| i.addr).ok_or_else(|| no_interface(name))?;
    Ok((UdpSocket::bind((addr, port))?, InterfaceBind::Address(addr)))
}

fn no_interface(name: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("no network interface named {name:?}"))
}

/// Waits, without a timeout, until `a` or `b` has a datagram to read: (a readable, b readable).
/// What makes a blocking listener stoppable: `b` is a private loopback socket its stopper sends
/// one datagram to.
#[cfg(unix)]
pub fn wait_readable(a: &UdpSocket, b: &UdpSocket) -> std::io::Result<(bool, bool)> {
    use std::os::unix::io::AsRawFd;
    let mut fds = [poll::readable(a.as_raw_fd()), poll::readable(b.as_raw_fd())];
    loop {
        match poll::ready(&mut fds, -1) {
            Ok(_) => return Ok((fds[0].revents != 0, fds[1].revents != 0)),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Waits at most `wait` until `socket` has a datagram (or an error) to read; false when the wait
/// ran out. A reader that waits here and then reads without blocking never loses a datagram to a
/// timed receive: on Windows a receive cancelled at its `SO_RCVTIMEO` can take the datagram that
/// was completing it, so a timed blocking `recv_from` is no substitute for this wait.
/// A signal that interrupts the wait ends it early, as a wait that ran out.
#[cfg(any(unix, windows))]
pub fn wait_readable_within(socket: &UdpSocket, wait: std::time::Duration) -> io::Result<bool> {
    let ms = wait.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let mut fds = [poll::readable(socket.as_raw_fd())];
        match poll::ready(&mut fds, ms) {
            Ok(n) => Ok(n > 0),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(false),
            Err(e) => Err(e),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        #[repr(C)]
        struct WsaPollFd {
            fd: usize,
            events: i16,
            revents: i16,
        }
        #[link(name = "ws2_32")]
        extern "system" {
            fn WSAPoll(fds: *mut WsaPollFd, count: u32, timeout_ms: i32) -> i32;
            fn WSAGetLastError() -> i32;
        }
        const POLLRDNORM: i16 = 0x0100;
        let mut fd = WsaPollFd { fd: socket.as_raw_socket() as usize, events: POLLRDNORM, revents: 0 };
        match unsafe { WSAPoll(&mut fd, 1, ms) } {
            n if n >= 0 => Ok(n > 0),
            _ => Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() })),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::io::AsRawFd;

    extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    fn udp_queue_requests_preserve_larger_defaults_and_report_system_limits() -> io::Result<()> {
        let socket = UdpSocket::bind("127.0.0.1:0")?;
        let initial = reserve_udp_buffers(&socket, 0, 0)?;
        assert!(initial.0 > 0 && initial.1 > 0);
        let granted = reserve_udp_buffers(&socket, 4 * 1024 * 1024, 0)?;
        assert!(granted.0 >= initial.0);
        assert_eq!(granted.1, initial.1);
        assert_eq!(reserve_udp_buffers(&socket, 1, 1)?, granted);
        Ok(())
    }

    #[test]
    fn a_socket_tied_to_an_interface_says_how_and_a_missing_interface_is_not_found() {
        let missing = bind_udp_on_interface("no-such-if0", 0).map(|_| ()).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound, "a name no interface has is NotFound: {missing}");
        // Any up interface of this machine binds, by device where the system allows it.
        if let Some(interface) = crate::netif::interfaces().first() {
            let (socket, how) = bind_udp_on_interface(&interface.name, 0).expect("an up interface binds");
            assert!(socket.local_addr().unwrap().port() != 0, "it has a port");
            assert!(matches!(how, InterfaceBind::Device | InterfaceBind::Address(_)), "it says how it was tied: {how:?}");
            if let InterfaceBind::Address(addr) = how {
                assert_eq!(addr, interface.addr, "a bind by address uses that interface's own address");
            }
        }
    }

    #[test]
    fn the_reuse_socket_is_close_on_exec() {
        let s = bind_reuse_udp(0).unwrap();
        const F_GETFD: i32 = 1;
        let flags = unsafe { fcntl(s.as_raw_fd(), F_GETFD) };
        assert!(flags >= 0 && flags & 1 == 1, "FD_CLOEXEC not set (flags {flags})");
    }
}

#[cfg(all(test, any(unix, windows)))]
mod wait_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_timed_wait_runs_out_when_quiet_ends_on_a_datagram_and_leaves_it_to_the_read() {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert!(!wait_readable_within(&socket, Duration::from_millis(5)).unwrap(), "a quiet socket's wait runs out");
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        sender.send_to(b"one", socket.local_addr().unwrap()).unwrap();
        assert!(wait_readable_within(&socket, Duration::from_secs(5)).unwrap(), "a datagram ends the wait");
        assert!(wait_readable_within(&socket, Duration::ZERO).unwrap(), "the wait took nothing: the datagram is still there");
        socket.set_nonblocking(true).unwrap();
        let mut buf = [0u8; 8];
        let (n, from) = socket.recv_from(&mut buf).unwrap();
        assert_eq!((&buf[..n], from), (&b"one"[..], sender.local_addr().unwrap()), "the read gets it whole");
        assert!(!wait_readable_within(&socket, Duration::ZERO).unwrap(), "once read, nothing is left to wait for");
    }
}
