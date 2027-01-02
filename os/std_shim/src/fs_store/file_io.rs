//! Reading, writing, seeking, syncing, mapping and polling.

use super::*;

pub(crate) const MSG_DONTWAIT: c_int = 0x40;

impl OpenFile {
    fn recv(&self, out: &mut [u8], flags: c_int) -> isize {
        if let Some(socket) = self.socket() {
            return socket.map_or_else(fail_long, |(socket, nonblock)| crate::net_sock::recv_from_fd(socket, nonblock, out, flags));
        }
        let Node::LocalStream(end) = &self.node else { return fail_long(crate::ENOTSOCK) };
        end.recv(out, self.flags() & O_NONBLOCK != 0, flags)
    }

    fn send(&self, data: &[u8], flags: c_int) -> isize {
        if let Some(socket) = self.socket() {
            return socket.map_or_else(fail_long, |(socket, nonblock)| crate::net_sock::send_from_fd(socket, nonblock, data, flags));
        }
        let Node::LocalStream(end) = &self.node else { return fail_long(crate::ENOTSOCK) };
        end.send(data, flags)
    }
}

/// # Safety
/// For nonzero `len`, `out` must be writable for that many bytes.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn recv(fd: c_int, out: *mut c_void, len: usize, flags: c_int) -> isize {
    let Some(file) = file(fd) else { return fail_long(EBADF) };
    if len == 0 { return file.recv(&mut [], flags); }
    if out.is_null() || len > isize::MAX as usize { return fail_long(EFAULT); }
    // SAFETY: the caller supplies the output buffer for this receive.
    file.recv(unsafe { core::slice::from_raw_parts_mut(out.cast(), len) }, flags)
}

/// # Safety
/// For nonzero `len`, `data` must be readable for that many bytes.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn send(fd: c_int, data: *const c_void, len: usize, flags: c_int) -> isize {
    let Some(file) = file(fd) else { return fail_long(EBADF) };
    if len == 0 { return file.send(&[], flags); }
    if data.is_null() || len > isize::MAX as usize { return fail_long(EFAULT); }
    // SAFETY: the caller supplies the input buffer for this send.
    file.send(unsafe { core::slice::from_raw_parts(data.cast(), len) }, flags)
}

fn copy_out(bytes: &[u8], offset: u64, out: &mut [u8]) -> usize {
    let Ok(offset) = usize::try_from(offset) else { return 0 };
    if offset >= bytes.len() {
        return 0;
    }
    let len = out.len().min(bytes.len() - offset);
    out[..len].copy_from_slice(&bytes[offset..offset + len]);
    len
}

/// Reads at `offset` (`None`: at the file's position, which moves on).
pub(super) fn read_file(file: &OpenFile, offset: Option<u64>, out: &mut [u8]) -> isize {
    let _guard = match vault_fs::fd_access(file) { Ok(g) => g, Err(e) => return fail_long(e) };
    if matches!(file.node, Node::UsbSerial { .. } | Node::UsbBlk { .. }) {
        return usb_io(file, offset, UsbBuffer::Read(out));
    }
    // A socket has no position: it is read without the position's lock, so one thread can
    // wait in a read while another writes to the same socket.
    if matches!(file.node, Node::Socket(_) | Node::LocalStream(_)) {
        return match offset {
            Some(_) => fail_long(ESPIPE),
            None => file.recv(out, 0),
        };
    }
    if let Node::EventFd(event) = &file.node {
        if offset.is_some() { return fail_long(ESPIPE); }
        // SAFETY: the slice is as long as said.
        return unsafe { event.read(out.as_mut_ptr(), out.len(), file.flags() & O_NONBLOCK != 0) };
    }
    if let Node::MountedFile(mf) = &file.node {
        if file.flags() & O_ACCMODE == 1 { return fail_long(EBADF); }
        let mut pos = offset.is_none().then(|| file.pos.lock());
        let at = offset.unwrap_or_else(|| **pos.as_ref().unwrap());
        // A fault on the caller's own mapping must be serviced outside the pager.
        let mapped = crate::heap::is_file_map(out.as_ptr(), out.len());
        let mut staging = Vec::new();
        if mapped { staging.resize(out.len().min(64 * 1024), 0); }
        let dst = if mapped { &mut staging[..] } else { &mut *out };
        let n = match crate::heap::mapped_io(mf.key(), at..at.saturating_add(dst.len() as u64), false, || {
            mf.slot.read_file(mf.ino, mf.handle.unwrap(), at, dst)
        }) {
            Ok(n) => n,
            Err(e) => return fail_long(e),
        };
        if mapped { out[..n].copy_from_slice(&staging[..n]); }
        if let Some(pos) = &mut pos { **pos = at + n as u64; }
        return n as isize;
    }
    let mut pos = file.pos.lock();
    let at = offset.unwrap_or(*pos);
    let len = match &file.node {
        Node::Stdin | Node::Null => 0,
        Node::Console { .. } => return fail_long(EBADF),
        Node::Epoll(_) => return fail_long(EINVAL),
        Node::Dir { .. } | Node::MountedDir { .. } => return fail_long(EISDIR),
        Node::Fixed(bytes) => copy_out(bytes, at, out),
        Node::GitBlob(bytes) => copy_out(bytes, at, out),
        Node::StoredLazy(snapshot) => match fs_store_lazy::read_at(snapshot, at, out) {
            Ok(n) => n,
            Err(e) => return fail_long(e),
        },
        Node::StoredSnapshot(bytes) => copy_out(bytes, at, out),
        Node::Ram(ram) => copy_out(&ram.bytes.lock(), at, out),
        Node::MountedFile(_) | Node::Socket(_) | Node::LocalStream(_) | Node::EventFd(_) | Node::UsbSerial { .. } | Node::UsbBlk { .. } => unreachable!(), // answered above
    };
    if offset.is_none() {
        *pos = at + len as u64;
    }
    len as isize
}

pub(super) fn write_file(file: &OpenFile, offset: Option<u64>, data: &[u8]) -> isize {
    let _guard = match vault_fs::fd_access(file) { Ok(g) => g, Err(e) => return fail_long(e) };
    let flags = file.flags();
    match &file.node {
        Node::Console { capture } => return write_console(data, *capture),
        Node::Null => {}
        Node::UsbSerial { .. } | Node::UsbBlk { .. } => return usb_io(file, offset, UsbBuffer::Write(data)),
        Node::Socket(_) | Node::LocalStream(_) => {
            return match offset {
                Some(_) => fail_long(ESPIPE),
                None => file.send(data, 0),
            };
        }
        Node::EventFd(event) => {
            if offset.is_some() { return fail_long(ESPIPE); }
            // SAFETY: the slice is as long as said.
            return unsafe { event.write(data.as_ptr(), data.len(), flags & O_NONBLOCK != 0) };
        }
        Node::Epoll(_) => return fail_long(EINVAL),
        Node::MountedFile(mf) if flags & O_ACCMODE != 0 => {
            let mut pos = offset.is_none().then(|| file.pos.lock());
            let start = offset.or_else(|| (flags & O_APPEND == 0).then(|| **pos.as_ref().unwrap()));
            let staging;
            let data = if crate::heap::is_file_map(data.as_ptr(), data.len()) {
                staging = data[..data.len().min(64 * 1024)].to_vec();
                &staging[..]
            } else { data };
            let range = start.map_or(0..u64::MAX, |at| at..at.saturating_add(data.len() as u64));
            let (at, n) = match crate::heap::mapped_io(mf.key(), range, true, || {
                mf.slot.write_file(mf.ino, mf.handle.unwrap(), start, data)
            }) {
                Ok(done) => done,
                Err(e) => return fail_long(e),
            };
            if let Some(pos) = &mut pos { **pos = at + n as u64; }
            return n as isize;
        }
        Node::Ram(ram) if flags & O_ACCMODE != 0 => {
            // Writing nothing changes nothing: the file is not due a write-back.
            if data.is_empty() { return 0; }
            let mut pos = file.pos.lock();
            let mut bytes = ram.bytes.lock();
            let at = match offset {
                Some(at) => at as usize,
                None if flags & O_APPEND != 0 => bytes.len(),
                None => *pos as usize,
            };
            let Some(end) = at.checked_add(data.len()) else { return fail_long(EINVAL) };
            if bytes.len() < end {
                if let Err(e) = vault_fs::resize(&file.path, &mut bytes, end) { return fail_long(e); }
            }
            bytes[at..end].copy_from_slice(data);
            ram.mark_written();
            if offset.is_none() {
                *pos = end as u64;
            }
        }
        _ => return fail_long(EBADF),
    }
    data.len() as isize
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn read(fd: c_int, out: *mut c_void, len: usize) -> isize {
    let Some(file) = file(fd) else { return fail_long(EBADF) };
    // No slice: an eventfd answers a buffer that is not there with `EFAULT`.
    if let Node::EventFd(event) = &file.node { return event.read(out.cast(), len, file.flags() & O_NONBLOCK != 0); }
    read_file(&file, None, core::slice::from_raw_parts_mut(out as *mut u8, len))
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn pread64(fd: c_int, out: *mut c_void, len: usize, offset: i64) -> isize {
    match (file(fd), u64::try_from(offset)) {
        (Some(file), Ok(offset)) => read_file(&file, Some(offset), core::slice::from_raw_parts_mut(out as *mut u8, len)),
        (None, _) => fail_long(EBADF),
        (_, Err(_)) => fail_long(EINVAL),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn pread(fd: c_int, out: *mut c_void, len: usize, offset: i64) -> isize {
    pread64(fd, out, len, offset)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn write(fd: c_int, data: *const c_void, len: usize) -> isize {
    let Some(file) = file(fd) else { return fail_long(EBADF) };
    if let Node::EventFd(event) = &file.node { return event.write(data.cast(), len, file.flags() & O_NONBLOCK != 0); }
    write_file(&file, None, core::slice::from_raw_parts(data as *const u8, len))
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn pwrite64(fd: c_int, data: *const c_void, len: usize, offset: i64) -> isize {
    match (file(fd), u64::try_from(offset)) {
        (Some(file), Ok(offset)) => write_file(&file, Some(offset), core::slice::from_raw_parts(data as *const u8, len)),
        (None, _) => fail_long(EBADF),
        (_, Err(_)) => fail_long(EINVAL),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn pwrite(fd: c_int, data: *const c_void, len: usize, offset: i64) -> isize {
    pwrite64(fd, data, len, offset)
}

use crate::syscall::IoVec;

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn readv(fd: c_int, pieces: *const IoVec, count: c_int) -> isize {
    let Some(file) = file(fd) else { return fail_long(EBADF) };
    if file.socket().is_some() {
        return crate::net_sock::recvmsg_pieces(fd, pieces, count.max(0) as usize, 0);
    }
    let mut total = 0;
    for i in 0..count.max(0) as usize {
        let piece = &*pieces.add(i);
        let got = read_file(&file, None, core::slice::from_raw_parts_mut(piece.base, piece.len));
        if got < 0 {
            return if total != 0 { total } else { got };
        }
        total += got;
        if (got as usize) < piece.len {
            break;
        }
    }
    total
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn writev(fd: c_int, pieces: *const IoVec, count: c_int) -> isize {
    let Some(file) = file(fd) else { return fail_long(EBADF) };
    if file.socket().is_some() {
        return crate::net_sock::sendmsg_pieces(fd, pieces, count.max(0) as usize, 0, None);
    }
    let mut total = 0;
    for i in 0..count.max(0) as usize {
        let piece = &*pieces.add(i);
        let put = write_file(&file, None, core::slice::from_raw_parts(piece.base, piece.len));
        if put < 0 {
            return if total != 0 { total } else { put };
        }
        total += put;
        if (put as usize) < piece.len {
            break;
        }
    }
    total
}

pub(super) fn node_len(node: &Node) -> u64 {
    match node {
        Node::Fixed(bytes) => bytes.len() as u64,
        Node::GitBlob(bytes) => bytes.len() as u64,
        Node::StoredSnapshot(bytes) => bytes.len() as u64,
        Node::StoredLazy(snapshot) => snapshot.len,
        Node::Ram(ram) => ram.bytes.lock().len() as u64,
        Node::UsbBlk { block_size, blocks, .. } => u64::from(*block_size) * blocks,
        _ => 0,
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn lseek64(fd: c_int, offset: i64, whence: c_int) -> i64 {
    let Some(file) = file(fd) else { return fail_long(EBADF) as i64 };
    let _guard = match vault_fs::fd_access(&file) { Ok(g) => g, Err(e) => return fail_long(e) as i64 };
    if !matches!(
        file.node,
        Node::Fixed(_) | Node::GitBlob(_) | Node::StoredSnapshot(_) | Node::StoredLazy(_) | Node::Ram(_) | Node::MountedFile(_) | Node::Null | Node::UsbBlk { .. }
    ) {
        return fail_long(ESPIPE) as i64;
    }
    // A seek on a duplicated block descriptor shares its position with in-flight I/O.
    let _usb_guard = match file.node {
        Node::UsbBlk { dev_id, .. } => Some(UsbBlockGuard::lock(dev_id)),
        _ => None,
    };
    let mut pos = file.pos.lock();
    let base = match whence {
        0 => 0,
        1 => *pos as i64,
        2 => match file.seek_end() { Ok(n) => n as i64, Err(e) => return fail_long(e) as i64 },
        _ => return fail_long(EINVAL) as i64,
    };
    match base.checked_add(offset).filter(|&at| at >= 0) {
        Some(at) => {
            *pos = at as u64;
            at
        }
        None => fail_long(EINVAL) as i64,
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64 {
    lseek64(fd, offset, whence)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn ftruncate64(fd: c_int, len: i64) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    let _guard = match vault_fs::fd_access(&file) { Ok(g) => g, Err(e) => return fail(e) };
    match (&file.node, usize::try_from(len)) {
        (Node::MountedFile(mf), Ok(len)) if file.flags() & O_ACCMODE != 0 => {
            mf.truncate(len as u64).map_or_else(fail, |_| 0)
        }
        (Node::Ram(ram), Ok(len)) if file.flags() & O_ACCMODE != 0 => {
            let mut bytes = ram.bytes.lock();
            // Already that long: nothing to write back.
            if bytes.len() == len { return 0; }
            if let Err(e) = vault_fs::resize(&file.path, &mut bytes, len) { return fail(e); }
            ram.mark_written();
            0
        }
        _ => fail(EINVAL),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn ftruncate(fd: c_int, len: i64) -> c_int {
    ftruncate64(fd, len)
}

/// Hold the open file through a mapping attempt even if another thread reuses the fd.
pub(crate) fn mmap_file(fd: c_int) -> Option<Arc<OpenFile>> {
    file(fd).filter(|f| matches!(f.node, Node::Fixed(_) | Node::GitBlob(_) | Node::StoredSnapshot(_) |
        Node::StoredLazy(_) | Node::Ram(_) | Node::MountedFile(_)))
}

impl OpenFile {
    pub(super) fn seek_end(&self) -> Result<u64, i32> {
        match &self.node {
            Node::MountedFile(mf) => mf.slot.stat_ino(mf.ino).map(|st| st.size),
            node => Ok(node_len(node)),
        }
    }

    pub(crate) fn mapped_inode(&self) -> Option<(u32, u64)> {
        let Node::MountedFile(mf) = &self.node else { return None };
        Some(mf.key())
    }

    pub(crate) fn can_map(&self, shared_write: bool) -> bool {
        let access = self.flags() & O_ACCMODE;
        access != 1 && (!shared_write || access == O_RDWR)
    }

    pub(crate) fn map_len(&self) -> Result<u64, i32> {
        let (slot, ino) = self.volume().ok_or(EBADF)?;
        slot.stat_ino(ino).map(|st| st.size)
    }

    pub(crate) fn map_budget(&self) -> usize {
        self.volume().map_or(PAGE, |(slot, _)| slot.budget())
    }

    pub(crate) fn reserve_mapped(&self, bytes: usize) -> Result<(), i32> {
        self.volume().ok_or(EBADF)?.0.reserve_mapped(bytes)
    }

    pub(crate) fn map_write(&self, offset: u64, src: &[u8]) -> Result<usize, i32> {
        let Node::MountedFile(mf) = &self.node else { return Err(EBADF) };
        mf.slot.write_file(mf.ino, mf.handle.unwrap(), Some(offset), src).map(|(_, n)| n)
    }

    pub(crate) fn map_sync(&self) -> Result<(), i32> {
        self.volume().ok_or(EBADF)?.0.sync()
    }

    pub(crate) fn is_snapshot(&self) -> bool { matches!(self.node, Node::StoredLazy(_) | Node::StoredSnapshot(_)) }
    pub(crate) fn is_secret(&self) -> bool { vault_fs::contains(&self.path) }

    pub(crate) fn pool_snapshot(&self, off: u64, len: usize) -> Option<u64> {
        let Node::StoredLazy(snap) = &self.node else { return None };
        (off.checked_add(len as u64)? <= snap.len && in_pool_namespace(&self.path, false)).then_some(snap.handle)
    }

    pub(crate) fn read_pool_snapshot(&self, off: u64, out: &mut [u8]) -> Result<usize, i32> {
        let Node::StoredLazy(snap) = &self.node else { return Err(EBADF) };
        let got = self.read_at(off, out)?;
        if got == 0 || got != out.len().min(snap.len.saturating_sub(off) as usize) { return Err(EIO); }
        POOLED_MMAP_READS.note(got);
        Ok(got)
    }

    pub(crate) fn map_lazy(&self, off: u64, len: usize, flags: u32, hint: u64) -> Option<u64> {
        let Node::StoredLazy(snap) = &self.node else { return None };
        fs_store_lazy::map(snap, off, len, flags, hint)
    }
    pub(crate) fn read_at(&self, offset: u64, out: &mut [u8]) -> Result<usize, i32> {
        let _guard = vault_fs::fd_access(self)?;
        match &self.node {
            Node::Fixed(bytes) => Ok(copy_out(bytes, offset, out)),
            Node::GitBlob(bytes) | Node::StoredSnapshot(bytes) => Ok(copy_out(bytes, offset, out)),
            Node::StoredLazy(snapshot) => fs_store_lazy::read_at(snapshot, offset, out),
            Node::Ram(ram) => Ok(copy_out(&ram.bytes.lock(), offset, out)),
            Node::MountedFile(mf) => {
                let mut pos = 0usize;
                while pos < out.len() {
                    let at = offset.checked_add(pos as u64).ok_or(EINVAL)?;
                    let got = mf.slot.read_file(mf.ino, mf.handle.unwrap(), at, &mut out[pos..])?;
                    if got == 0 {
                        break;
                    }
                    pos += got;
                }
                if out.is_empty() && !mf.slot.is_mounted() {
                    return Err(ENODEV);
                }
                Ok(pos)
            }
            _ => Err(EINVAL),
        }
    }
}

#[cfg(test)]
pub(super) fn lazy_backing(fd: c_int) -> Option<Arc<LazyStored>> {
    match &file(fd)?.node { Node::StoredLazy(s) => Some(s.clone()), _ => None }
}

pub(super) const POLLIN: i16 = 1;
pub(super) const POLLOUT: i16 = 4;

#[repr(C)]
pub struct PollFd {
    pub(super) fd: c_int,
    pub(super) events: i16,
    pub(super) revents: i16,
}

#[cfg(not(test))]
use crate::net_sock as poll_net;

#[derive(Default)]
struct PollWait {
    socket: Option<(SocketId, i16)>,
    serial: bool,
    local: bool,
}

/// One pass sets each entry's readiness and chooses how to wait for a change.
unsafe fn poll_once(fds: *mut PollFd, count: usize, can_wait: bool) -> (c_int, PollWait) {
    const POLLNVAL: i16 = 0x20;
    let mut ready = 0;
    let mut sleep_on = PollWait::default();
    for i in 0..count {
        let entry = &mut *fds.add(i);
        entry.revents = match file(entry.fd) {
            None if entry.fd >= 0 => POLLNVAL,
            None => 0,
            Some(file) => match &file.node {
                Node::Stdin | Node::Dir { .. } | Node::MountedDir { .. } => 0,
                Node::Console { .. } => entry.events & POLLOUT,
                Node::UsbSerial { port_id, .. } => {
                    sleep_on.serial = true;
                    usb_serial_poll(*port_id, entry.events)
                }
                Node::Socket(handle) => {
                    // Snapshot before checking the first socket. A change to any
                    // descriptor during or after the scan must prevent sleeping.
                    if can_wait && ready == 0 && sleep_on.socket.is_none() {
                        sleep_on.socket = Some(if count == 1 {
                            (handle.0, entry.events)
                        } else {
                            (poll_net::poll_ticket(), 0)
                        });
                    }
                    poll_net::poll_events(handle.0, entry.events)
                }
                Node::LocalStream(end) => {
                    sleep_on.local = true;
                    end.events(entry.events)
                }
                Node::EventFd(event) => {
                    sleep_on.local = true;
                    event.events() & entry.events
                }
                Node::Epoll(epoll) => {
                    sleep_on.local = true;
                    epoll.events() & entry.events
                }
                _ => entry.events & (POLLIN | POLLOUT),
            },
        };
        ready += c_int::from(entry.revents != 0);
    }
    (ready, sleep_on)
}

/// A socket can wait for particular events. Serial POLL returns all ready bits, so an
/// idle but writable port needs a timed recheck when the caller wants only input.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn poll(fds: *mut PollFd, count: u64, timeout_ms: c_int) -> c_int {
    let count = count as usize;
    let deadline = (timeout_ms > 0).then(|| (pal().monotonic_ns)().saturating_add(timeout_ms as u64 * 1_000_000));
    let _polling = (timeout_ms != 0).then(local_pair::Polling::enter);
    loop {
        // A socket pair's change signals the network's poll sets too, but one before the
        // network's ticket was taken shows only here.
        let local_seen = local_pair::generation();
        let (ready, sleep_on) = poll_once(fds, count, timeout_ms != 0);
        if ready != 0 || timeout_ms == 0 {
            return ready;
        }
        if sleep_on.local && local_pair::generation() != local_seen {
            continue;
        }
        let now = (pal().monotonic_ns)();
        if deadline.is_some_and(|end| end <= now) {
            return 0;
        }
        let until = if sleep_on.serial {
            let recheck = now.saturating_add(50_000_000);
            Some(deadline.unwrap_or(recheck).min(recheck))
        } else {
            deadline
        };
        if let Some((on, events)) = sleep_on.socket {
            poll_net::wait(on, events, until);
        } else if sleep_on.local {
            local_pair::wait_change(local_seen, until);
        } else if let Some(end) = until {
            crate::pthread::sleep_ns(end - now);
            if !sleep_on.serial { return 0; }
        } else {
            return crate::pthread::pause();
        }
    }
}

#[cfg(test)]
mod poll_net {
    use super::*;
    use std::cell::Cell;

    // Without a network (`net_sock::NETWORK`) this makes a socket change immediately
    // after its readiness check, before poll gets to sleep.
    std::thread_local! {
        static TRIGGER: Cell<Option<u32>> = const { Cell::new(None) };
        static READY: Cell<Option<u32>> = const { Cell::new(None) };
        static WAIT: Cell<Option<(u32, i16, Option<u64>)>> = const { Cell::new(None) };
    }

    pub(super) fn poll_ticket() -> SocketId {
        if crate::net_sock::is_up() { return crate::net_sock::poll_ticket(); }
        SocketId { id: (1 << 31) | u32::from(READY.get().is_some()), provider: 0 }
    }

    pub(super) fn poll_events(socket: SocketId, want: i16) -> i16 {
        if crate::net_sock::is_up() { return crate::net_sock::poll_events(socket, want); }
        let id = socket.id;
        if READY.get() == Some(id) { return want & POLLIN; }
        if TRIGGER.get() == Some(id) { READY.set(Some(id)); }
        0
    }

    pub(super) fn wait(on: SocketId, want: i16, deadline: Option<u64>) {
        if crate::net_sock::is_up() { return crate::net_sock::wait(on, want); }
        let id = on.id;
        WAIT.set(Some((id, want, deadline)));
        if id == poll_ticket().id || id & (1 << 31) == 0 {
            if let Some(end) = deadline {
                crate::pthread::sleep_ns(end.saturating_sub((pal().monotonic_ns)()));
            }
        }
    }

    #[cfg(feature = "self-tests")]
    #[test]
    fn multi_socket_poll_rechecks_both_descriptors_on_a_racing_wake() {
        let _guard = test_env::TEST_SERIAL.lock().unwrap();
        let mut fds = [1, 2].map(|id| PollFd { fd: install_socket(id, false), events: POLLIN, revents: 0 });
        for id in [1, 2] {
            TRIGGER.set(Some(id));
            READY.set(None);
            let start = (pal().monotonic_ns)();
            // SAFETY: the two entries stay exclusively borrowed for the call.
            assert_eq!(unsafe { poll(fds.as_mut_ptr(), 2, 100) }, 1);
            assert_eq!(WAIT.take(), Some((1 << 31, 0, Some(start + 100_000_000))), "must arm the set before the first check");
            assert_eq!((pal().monotonic_ns)(), start, "a racing wake must prevent sleep");
            assert_eq!(fds[0].revents, if id == 1 { POLLIN } else { 0 });
            assert_eq!(fds[1].revents, if id == 2 { POLLIN } else { 0 });
        }
        TRIGGER.set(None);
        READY.set(None);
        for entry in fds { assert_eq!(close(entry.fd), 0); }
    }
}

/// A writer flushes the USB disk's cache explicitly, even after a positioned write.
fn sync_fd(fd: c_int) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    if let Some((slot, ino)) = file.volume() {
        return crate::heap::flush_maps(slot.id(), Some(ino)).and_then(|_| slot.sync()).map_or_else(fail, |_| 0);
    }
    if let Node::UsbBlk { dev_id, .. } = file.node {
        if file.flags() & O_ACCMODE == 0 { return 0; }
        let _guard = UsbBlockGuard::lock(dev_id);
        let rc = (pal().usb_blk_write)(dev_id, 0, [].as_ptr(), 0, USB_BLK_WRITE_ALLOW | USB_BLK_WRITE_FLUSH);
        return if rc < 0 { fail(-rc) } else { 0 };
    }
    // Only `/home` keeps folder stamps. Any other folder, a vault's too, takes the access check below.
    if matches!(file.node, Node::Dir { .. }) && is_home(&file.path) {
        let synced = namespace(&file.path).and_then(|_ns| sync_dir_stamp(&file.dir_path()));
        return synced.map_or_else(fail, |_| 0);
    }
    match sync_persistent(&file, true) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fsync(fd: c_int) -> c_int {
    sync_fd(fd)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fdatasync(fd: c_int) -> c_int {
    sync_fd(fd)
}

/// Copy a bounded chunk at a time. Only bytes accepted by the destination
/// advance either offset. Lock shared positions in address order.
///
/// # Safety
/// Non-null offset arguments must point to writable i64 values.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn copy_file_range(fd_in: c_int, off_in: *mut i64, fd_out: c_int, off_out: *mut i64, len: usize, flags: u32) -> isize {
    if flags != 0 { return fail_long(EINVAL); }
    let (Some(src), Some(dst)) = (file(fd_in), file(fd_out)) else { return fail_long(EBADF) };
    if src.flags() & O_ACCMODE == 1 || dst.flags() & O_ACCMODE == 0 || dst.flags() & O_APPEND != 0 {
        return fail_long(EBADF);
    }
    let (Node::MountedFile(input), Node::MountedFile(output)) = (&src.node, &dst.node) else {
        return fail_long(EOPNOTSUPP);
    };
    if input.slot.id() != output.slot.id() { return fail_long(EXDEV); }
    if Arc::ptr_eq(&src, &dst) && off_in.is_null() && off_out.is_null() { return fail_long(EINVAL); }
    let lock_in = || off_in.is_null().then(|| src.pos.lock());
    let lock_out = || off_out.is_null().then(|| dst.pos.lock());
    let (mut pos_in, mut pos_out) = if Arc::as_ptr(&src) < Arc::as_ptr(&dst) {
        (lock_in(), lock_out())
    } else {
        let out = lock_out();
        (lock_in(), out)
    };
    // SAFETY: the corresponding position guard is absent only for a supplied pointer.
    let from = pos_in.as_deref().copied().unwrap_or_else(|| unsafe { off_in.read() as u64 });
    let to = pos_out.as_deref().copied().unwrap_or_else(|| unsafe { off_out.read() as u64 });
    if from.max(to).checked_add(len as u64).is_none_or(|n| n > i64::MAX as u64)
        || (input.ino == output.ino && from.abs_diff(to) < len as u64) { return fail_long(EINVAL); }
    let mut buf = alloc::vec![0u8; len.min(64 * 1024)];
    let mut copied = 0;
    while copied < len {
        let want = buf.len().min(len - copied);
        let got = read_file(&src, Some(from + copied as u64), &mut buf[..want]);
        if got < 0 && copied == 0 { return -1; }
        if got <= 0 { break; }
        let n = write_file(&dst, Some(to + copied as u64), &buf[..got as usize]);
        if n < 0 && copied == 0 { return -1; }
        if n > 0 { copied += n as usize; }
        if n != got { break; }
    }
    for (pos, ptr, start) in [(&mut pos_in, off_in, from), (&mut pos_out, off_out, to)] {
        let end = start + copied as u64;
        if let Some(guard) = pos { **guard = end; }
        else {
            // SAFETY: this branch corresponds to a supplied offset.
            unsafe { ptr.write(end as i64); }
        }
    }
    copied as isize
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn sendfile64(_out: c_int, _in: c_int, _offset: *mut i64, _count: usize) -> isize {
    fail_long(ENOSYS)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn splice(_fd_in: c_int, _off_in: *mut i64, _fd_out: c_int, _off_out: *mut i64, _len: usize, _flags: u32) -> isize {
    fail_long(ENOSYS)
}

/// C streams are not offered; the one caller treats a null stream as "no report".
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fopen(_path: *const c_char, _mode: *const c_char) -> *mut c_void {
    set_errno(ENOSYS);
    core::ptr::null_mut()
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fclose(_stream: *mut c_void) -> c_int {
    0
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fflush(_stream: *mut c_void) -> c_int {
    0
}
