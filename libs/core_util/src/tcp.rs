//! Race TCP addresses in one blocking poll. The caller owns all the
//! candidate sockets, so interruption drops even an unfinished connect.

use crate::poll;
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// Start a nonblocking IPv4 or IPv6 connect without a helper thread.
fn start(addr: &SocketAddr) -> io::Result<TcpStream> {
    extern "C" {
        fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
        fn connect(fd: i32, address: *const u8, len: u32) -> i32;
    }
    const AF_INET: i32 = 2;
    const SOCK_STREAM: i32 = 1;
    #[cfg(target_vendor = "apple")]
    let (inet6, in_progress, flags) = (30, 36, 0);
    #[cfg(not(target_vendor = "apple"))]
    let (inet6, in_progress, flags) = (10, 115, 0x80000); // SOCK_CLOEXEC
    #[repr(align(4))]
    struct Address([u8; 28]);
    let mut address = Address([0; 28]);
    let bytes = &mut address.0;
    let (family, len) = match addr {
        SocketAddr::V4(v4) => {
            bytes[4..8].copy_from_slice(&v4.ip().octets());
            (AF_INET, 16u32)
        }
        SocketAddr::V6(v6) => {
            bytes[4..8].copy_from_slice(&v6.flowinfo().to_be_bytes());
            bytes[8..24].copy_from_slice(&v6.ip().octets());
            bytes[24..28].copy_from_slice(&v6.scope_id().to_ne_bytes());
            (inet6, 28u32)
        }
    };
    #[cfg(target_vendor = "apple")]
    bytes[..2].copy_from_slice(&[len as u8, family as u8]);
    #[cfg(not(target_vendor = "apple"))]
    bytes[..2].copy_from_slice(&(family as u16).to_ne_bytes());
    bytes[2..4].copy_from_slice(&addr.port().to_be_bytes());
    // SAFETY: socket takes integers by value and returns a fresh owned fd.
    let fd = unsafe { socket(family, SOCK_STREAM | flags, 0) };
    if fd < 0 { return Err(io::Error::last_os_error()); }
    // SAFETY: fd is a TCP socket, and ownership transfers exactly once.
    let tcp = unsafe { TcpStream::from_raw_fd(fd) };
    #[cfg(target_vendor = "apple")]
    {
        extern "C" {
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
            fn setsockopt(fd: i32, level: i32, name: i32, value: *const core::ffi::c_void, len: u32) -> i32;
        }
        const F_SETFD: i32 = 2;
        const FD_CLOEXEC: i32 = 1;
        const SOL_SOCKET: i32 = 0xffff;
        const SO_NOSIGPIPE: i32 = 0x1022;
        let on = 1i32;
        // SAFETY: tcp owns the fd, F_SETFD takes an int, and the option
        // reads one int from the supplied local before returning.
        if unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) } < 0 ||
            unsafe { setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, (&on as *const i32).cast(), 4) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    tcp.set_nonblocking(true)?;
    // SAFETY: the aligned, initialized sockaddr_in or sockaddr_in6 has
    // the native family layout and exactly len readable bytes.
    if unsafe { connect(fd, bytes.as_ptr(), len) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(in_progress) && error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(tcp)
}

/// Connect to the first successful address, with the supplied order and
/// head start. Readability (including EOF) on `interrupt` cancels the race.
/// The winning socket is returned in blocking mode.
pub fn connect_race(
    addrs: &[SocketAddr], stagger: Duration, until: Option<Instant>, interrupt: Option<&UnixStream>,
) -> io::Result<TcpStream> {
    let mut waiting = addrs.iter().peekable();
    let mut pending = Vec::new();
    let mut fds = Vec::new();
    let mut next = Instant::now();
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no address for host");
    loop {
        let now = Instant::now();
        if until.is_some_and(|deadline| deadline <= now) { return Err(io::ErrorKind::TimedOut.into()); }
        if pending.is_empty() || now >= next {
            if let Some(addr) = waiting.next() {
                match start(addr) {
                    Ok(tcp) => pending.push(tcp),
                    Err(error) => {
                        last = error;
                        next = now;
                        continue;
                    }
                }
                next = now.checked_add(stagger).or(until).unwrap_or(now);
            }
        }
        if pending.is_empty() { return Err(last); }
        fds.clear();
        fds.extend(pending.iter().map(|tcp| poll::writable(tcp.as_raw_fd())));
        if let Some(stop) = interrupt { fds.push(poll::readable(stop.as_raw_fd())); }
        let deadline = until.into_iter().chain(waiting.peek().map(|_| next)).min();
        let ms = deadline.map_or(-1, |at| {
            at.saturating_duration_since(Instant::now()).as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
        });
        match poll::ready(&mut fds, ms) {
            Ok(0) => continue,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        if interrupt.is_some() && fds[pending.len()].revents != 0 { return Err(io::ErrorKind::Interrupted.into()); }
        for i in (0..pending.len()).rev() {
            if fds[i].revents == 0 { continue; }
            let tcp = pending.swap_remove(i);
            if let Some(error) = tcp.take_error()? {
                last = error;
                next = Instant::now();
                continue;
            }
            tcp.set_nonblocking(false)?;
            return Ok(tcp);
        }
    }
}

/// Caps what the kernel holds to send on `tcp` (`SO_SNDBUF`), so a writer that falls behind
/// finds out at once instead of behind a deep queue. Returns the size granted (Linux counts its
/// bookkeeping in, doubling the request).
pub fn limit_send_buffer(tcp: &TcpStream, bytes: usize) -> io::Result<usize> {
    extern "C" {
        fn getsockopt(fd: i32, level: i32, name: i32, value: *mut core::ffi::c_void, len: *mut u32) -> i32;
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const core::ffi::c_void, len: u32) -> i32;
    }
    #[cfg(target_vendor = "apple")]
    let (level, option) = (0xffff, 0x1001);
    #[cfg(not(target_vendor = "apple"))]
    let (level, option) = (1, 7);
    let mut size = i32::try_from(bytes).unwrap_or(i32::MAX);
    let mut len = 4u32;
    // SAFETY: tcp owns the live fd; the option takes one int from the local, and reads one
    // back into it with len its writable size.
    if unsafe { setsockopt(tcp.as_raw_fd(), level, option, (&size as *const i32).cast(), len) } != 0
        || unsafe { getsockopt(tcp.as_raw_fd(), level, option, (&mut size as *mut i32).cast(), &mut len) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(size.max(0) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Shutdown, TcpListener};

    #[test]
    fn a_send_buffer_limit_is_granted_on_a_live_stream() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let stream = TcpStream::connect(listener.local_addr()?)?;
        let granted = limit_send_buffer(&stream, 64 << 10)?;
        assert!((64 << 10..=128 << 10).contains(&granted), "granted {granted}");
        Ok(())
    }

    #[test]
    fn tcp_race_interrupts_and_advances_past_a_refused_candidate() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let end = Some(Instant::now() + Duration::from_millis(750));
        let (cancel, stop) = UnixStream::pair()?;
        cancel.shutdown(Shutdown::Write)?;
        let result = connect_race(&[addr], Duration::ZERO, end, Some(&stop));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        let mut closed = addr;
        closed.set_port(0);
        let stream = connect_race(&[closed, addr], Duration::from_secs(2), end, None)?;
        assert_eq!(stream.peer_addr()?, addr);
        if let Ok(v6) = TcpListener::bind("[::1]:0") {
            let addr = v6.local_addr()?;
            assert_eq!(connect_race(&[addr], Duration::ZERO, end, None)?.peer_addr()?, addr);
        }
        Ok(())
    }
}
