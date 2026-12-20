#[repr(C)]
pub(crate) struct PollFd {
    fd: i32,
    events: i16,
    pub(crate) revents: i16,
}
#[cfg(target_vendor = "apple")]
type NFds = std::ffi::c_uint;
#[cfg(not(target_vendor = "apple"))]
type NFds = std::ffi::c_ulong;
extern "C" {
    fn poll(fds: *mut PollFd, n: NFds, timeout: i32) -> i32;
}
const POLLIN: i16 = 1;

pub(crate) fn readable(fd: i32) -> PollFd {
    PollFd { fd, events: POLLIN, revents: 0 }
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
pub(crate) fn writable(fd: i32) -> PollFd {
    const POLLOUT: i16 = 4;
    PollFd { fd, events: POLLOUT, revents: 0 }
}

/// One poll(2) over `fds` (-1: no timeout): how many are ready.
pub(crate) fn ready(fds: &mut [PollFd], timeout_ms: i32) -> std::io::Result<usize> {
    // SAFETY: the count is the size of the mutable pollfd array and the
    // kernel borrows it only for the duration of this call.
    let r = unsafe { poll(fds.as_mut_ptr(), fds.len() as NFds, timeout_ms) };
    if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(r as usize) }
}
