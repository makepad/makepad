//! Namespace reads, advisory locks and descriptor controls.

use super::*;

/// The last source generation at which each root had no RAM entries, including
/// tombstones. Source namespace mutations advance the generation under FS. Changes
/// to descriptors, the working directory and /tmp leave both proofs valid.
static EMPTY_SRC: AtomicU64 = AtomicU64::new(0);
static EMPTY_STD: AtomicU64 = AtomicU64::new(0);

/// Skip the RAM layer when the immutable mount and the store mirror suffice.
/// Never hold FS while consulting either of them.
pub(super) fn ram_for_lookup(path: &[u8]) -> Option<crate::sync::SignalMutexGuard<'static, Fs>> {
    use core::ops::Bound::{Included, Unbounded};
    let (empty, root, prefix) = if src_relative(path).is_some() {
        if source_edits_hidden() { return None; }
        (&EMPTY_SRC, SRC_ROOT, b"/src/")
    } else if std_relative(path).is_some() {
        (&EMPTY_STD, STD_ROOT, b"/std/")
    } else {
        return Some(FS.lock());
    };
    if empty.load(Ordering::Acquire) == source_overlay_gen() { return None; }
    let fs = FS.lock();
    let generation = source_overlay_gen();
    if fs.ram.contains_key(root) || fs.ram.range::<[u8], _>((Included(&prefix[..]), Unbounded))
        .next().is_some_and(|(key, _)| key.starts_with(prefix)) {
        return Some(fs);
    }
    empty.store(generation, Ordering::Release);
    None
}

pub(super) const F_RDLCK: i16 = 0;
pub(super) const F_WRLCK: i16 = 1;
pub(super) const F_UNLCK: i16 = 2;

#[repr(C)]
pub(super) struct Flock {
    pub(super) kind: i16,
    pub(super) whence: i16,
    pub(super) start: i64,
    pub(super) len: i64,
    pub(super) pid: i32,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum LockKey {
    Mounted(u32, u64),
    Ram(usize),
    Stored(u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LockOwner {
    Process,
    Ofd(usize),
    Flock(usize),
}

#[derive(Clone, Copy)]
pub(super) struct ByteLock {
    pub(super) owner: LockOwner,
    pub(super) kind: i16,
    pub(super) start: u64,
    pub(super) end: u64,
}

impl ByteLock {
    fn conflicts(self, other: &Self) -> bool {
        // Linux flock and record locks are independent lock spaces.
        self.kind != F_UNLCK && self.owner != other.owner
            && matches!(self.owner, LockOwner::Flock(_)) == matches!(other.owner, LockOwner::Flock(_))
            && (self.kind == F_WRLCK || other.kind == F_WRLCK)
            && self.start < other.end && other.start < self.end
    }

    pub(super) fn replace(mut self, held: &mut Vec<Self>) -> bool {
        let mut changed = false;
        for i in (0..held.len()).rev() {
            let old = held[i];
            if old.owner != self.owner || old.start > self.end || self.start > old.end { continue; }
            if old.kind == self.kind {
                // Coalesce adjacent records, including a bridge between two ranges.
                self.start = self.start.min(old.start);
                self.end = self.end.max(old.end);
            } else {
                if old.start == self.end || self.start == old.end { continue; }
                // A conversion or unlock preserves both outside parts.
                if old.start < self.start { held.push(Self { end: self.start, ..old }); }
                if self.end < old.end { held.push(Self { start: self.end, ..old }); }
                changed = true;
            }
            held.swap_remove(i);
        }
        if self.kind != F_UNLCK { held.push(self); }
        changed
    }
}

pub(super) struct InodeLocks {
    pub(super) held: Lock<Vec<ByteLock>>,
    pub(super) epoch: AtomicU32,
}

impl InodeLocks {
    pub(super) fn wake(&self) {
        self.epoch.fetch_add(1, Ordering::Release);
        crate::pthread::futex_wake(self.epoch.as_ptr(), i32::MAX as u32);
    }
}

pub(super) static INODE_LOCKS: Lock<BTreeMap<LockKey, Arc<InodeLocks>>> = Lock::new(BTreeMap::new());

pub(crate) fn wake_mount_locks(id: u32) {
    for (_, inode) in INODE_LOCKS.lock().range(LockKey::Mounted(id, 0)..=LockKey::Mounted(id, u64::MAX)) {
        inode.wake();
    }
}

impl OpenFile {
    pub(super) fn lock_key(&self) -> LockKey {
        match &self.node {
            Node::MountedFile(mf) => LockKey::Mounted(mf.slot.id(), mf.ino),
            Node::MountedDir { slot, ino, .. } => LockKey::Mounted(slot.id(), *ino),
            // The namespace shares this allocation across opens and renames.
            Node::Ram(ram) => LockKey::Ram(Arc::as_ptr(ram) as usize),
            Node::StoredLazy(snap) => LockKey::Stored(fs_store_lazy::ino(&self.path, snap.ident)),
            _ => LockKey::Stored(fs_store_lazy::ino(&self.path, 0)),
        }
    }

    /// The table owns one reference. Each operation (including a sleeper) pins
    /// its entry until it returns, without holding the table across the call.
    fn with_locks<T>(&self, create: bool, op: impl FnOnce(&InodeLocks) -> T) -> Option<T> {
        let inode = {
            let mut table = INODE_LOCKS.lock();
            if !create && table.is_empty() { return None; }
            let key = self.lock_key();
            let entry = if create {
                table.entry(key).or_insert_with(|| Arc::new(InodeLocks {
                    held: Lock::new(Vec::new()), epoch: AtomicU32::new(0),
                }))
            } else {
                table.get_mut(&key)?
            };
            entry.clone()
        };
        let result = op(&inode);
        let mut table = INODE_LOCKS.lock();
        if Arc::strong_count(&inode) == 2 && inode.held.lock().is_empty() {
            table.remove(&self.lock_key());
        }
        // Release the operation pin under the table lock so concurrent exits
        // cannot both mistake the other for the last operation.
        drop(inode);
        Some(result)
    }

    pub(super) fn close_descriptor(&self) {
        let last = self.descriptors.fetch_sub(1, Ordering::AcqRel) == 1;
        if last { self.end_watches(); }
        let owner = self as *const Self as usize;
        let _ = self.with_locks(false, |inode| {
            let mut held = inode.held.lock();
            let count = held.len();
            held.retain(|l| match l.owner {
                LockOwner::Process => false, // any close by the guest process
                LockOwner::Ofd(id) | LockOwner::Flock(id) => !last || id != owner,
            });
            let changed = count != held.len();
            drop(held);
            // A wait on the closing description must also observe EBADF.
            if changed || last { inode.wake(); }
        });
    }

    fn advisory_lock(&self, request: ByteLock, query: bool, wait: bool) -> Result<Option<ByteLock>, i32> {
        if matches!(self.node, Node::Socket(_) | Node::LocalStream(_) | Node::EventFd(_) | Node::Epoll(_) | Node::Stdin | Node::Console { .. }) {
            return Err(EOPNOTSUPP);
        }
        self.with_locks(true, |inode| loop {
            // Access may have been revoked while asleep. Never retain the
            // vault guard or an inode lock across a blocking futex wait.
            drop(vault_fs::fd_access(self)?);
            let mut held = inode.held.lock();
            let epoch = inode.epoch.load(Ordering::Acquire);
            if self.descriptors.load(Ordering::Acquire) == 0 { return Err(EBADF); }
            match &self.node {
                Node::MountedFile(mf) if !mf.slot.is_mounted() => return Err(ENODEV),
                Node::MountedDir { slot, .. } if !slot.is_mounted() => return Err(ENODEV),
                _ => {}
            }
            if query {
                return Ok(held.iter().filter(|l| request.conflicts(l)).min_by_key(|l| l.start).copied());
            }
            if !held.iter().any(|l| request.conflicts(l)) {
                let changed = request.replace(&mut held);
                drop(held);
                if changed { inode.wake(); }
                return Ok(None);
            }
            // flock conversion drops the old shared lock before waiting.
            // Two concurrent upgrades must not wait on each other forever.
            if matches!(request.owner, LockOwner::Flock(_)) {
                if let Some(i) = held.iter().position(|l| l.owner == request.owner) {
                    held.swap_remove(i);
                    drop(held);
                    inode.wake();
                    if !wait { return Err(EAGAIN); }
                    continue;
                }
            }
            if !wait { return Err(EAGAIN); }
            drop(held);
            let rc = crate::pthread::futex_wait(inode.epoch.as_ptr(), epoch, -1);
            if rc < 0 && rc != -EAGAIN { return Err(-rc); }
        }).expect("created inode lock table entry")
    }

    unsafe fn record_lock(&self, command: c_int, arg: usize) -> c_int {
        if arg == 0 { return fail(EFAULT); }
        let ptr = arg as *mut Flock;
        let query = matches!(command, 5 | 36);
        let ofd = command >= 36;
        // SAFETY: the caller provided flock input fields. For traditional
        // locks l_pid is only an output and need not be initialized.
        let request = unsafe {
            Flock {
                kind: (&raw const (*ptr).kind).read_unaligned(),
                whence: (&raw const (*ptr).whence).read_unaligned(),
                start: (&raw const (*ptr).start).read_unaligned(),
                len: (&raw const (*ptr).len).read_unaligned(),
                pid: if ofd { (&raw const (*ptr).pid).read_unaligned() } else { 0 },
            }
        };
        if !matches!(request.kind, F_RDLCK | F_WRLCK | F_UNLCK)
            || (query && request.kind == F_UNLCK) || (ofd && request.pid != 0) {
            return fail(EINVAL);
        }
        let base = match request.whence {
            0 => 0,
            1 => *self.pos.lock(),
            2 => match self.seek_end() { Ok(len) => len, Err(e) => return fail(e) },
            _ => return fail(EINVAL),
        };
        let Some(at) = base.checked_add_signed(request.start) else { return fail(EINVAL) };
        let Some(other) = at.checked_add_signed(request.len) else { return fail(EINVAL) };
        if at > i64::MAX as u64 || other > i64::MAX as u64 { return fail(EINVAL); }
        let start = at.min(other);
        let end = if request.len == 0 { u64::MAX } else { at.max(other) };
        let owner = if ofd { LockOwner::Ofd(self as *const Self as usize) } else { LockOwner::Process };
        if !query && ((request.kind == F_WRLCK && self.flags() & O_ACCMODE == 0)
            || (request.kind == F_RDLCK && self.flags() & O_ACCMODE == 1)) {
            return fail(EBADF);
        }
        let lock = ByteLock { owner, kind: request.kind, start, end };
        match self.advisory_lock(lock, query, matches!(command, 7 | 38)) {
            Err(e) => return fail(e),
            Ok(Some(l)) => {
                let blocked = Flock {
                    kind: l.kind, whence: 0, start: l.start as i64,
                    len: if l.end == u64::MAX { 0 } else { (l.end - l.start) as i64 },
                    pid: if l.owner == LockOwner::Process { crate::syscall::PID } else { -1 },
                };
                // SAFETY: GET returns the blocking range through the caller's struct.
                unsafe { ptr.write_unaligned(blocked) };
            }
            Ok(None) if query => {
                // SAFETY: GET supplied a writable flock. Keep all other fields.
                unsafe { ptr.cast::<i16>().write_unaligned(F_UNLCK) };
            }
            Ok(None) => {}
        }
        0
    }
}

/// # Safety
/// For a lock command a non-null arg must point to a readable Linux struct
/// flock with its input fields initialized, also writable for a GET.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn fcntl(fd: c_int, command: c_int, arg: usize) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    match command {
        0 | 1030 => duplicate(fd, arg), // F_DUPFD, F_DUPFD_CLOEXEC
        3 => file.flags(),              // F_GETFL
        4 => {
            // F_SETFL: of the status flags only `O_NONBLOCK` changes on an open file.
            file.set_nonblock(arg as c_int & O_NONBLOCK != 0);
            0
        }
        1 | 2 => 0, // F_GETFD, F_SETFD
        // SAFETY: these are precisely the flock commands in our contract.
        5 | 6 | 7 | 36 | 37 | 38 => unsafe { file.record_lock(command, arg) },
        _ => fail(EINVAL),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn ioctl(fd: c_int, request: u64, arg: usize) -> c_int {
    let Some(opened) = file(fd) else { return fail(EBADF) };
    match request {
        0x5450 | 0x5451 => 0, // FIONCLEX, FIOCLEX
        // FIONBIO: `arg` points at an int, non-zero for non-blocking.
        0x5421 if arg == 0 => fail(crate::EFAULT),
        0x5421 => {
            opened.set_nonblock((arg as *const c_int).read() != 0);
            0
        }
        _ => match &opened.node {
            Node::UsbSerial { port_id, line } => {
                // SAFETY: the C caller supplies the pointer associated with this ioctl.
                unsafe { usb_tty::ioctl(*port_id, line, request, arg) }.map_or_else(fail, |()| 0)
            }
            _ => fail(ENOTTY),
        },
    }
}

/// The console is a serial line with a log behind it, not a terminal anybody types at.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn isatty(fd: c_int) -> c_int {
    set_errno(if file(fd).is_some() { ENOTTY } else { EBADF });
    0
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn flock(fd: c_int, operation: c_int) -> c_int {
    const LOCK_NB: c_int = 4;
    let Some(file) = file(fd) else { return fail(EBADF) };
    let kind = match operation & !LOCK_NB {
        1 => F_RDLCK, // LOCK_SH
        2 => F_WRLCK, // LOCK_EX
        8 => F_UNLCK, // LOCK_UN
        _ => return fail(EINVAL),
    };
    let lock = ByteLock { owner: LockOwner::Flock(Arc::as_ptr(&file) as usize), kind, start: 0, end: u64::MAX };
    file.advisory_lock(lock, false, operation & LOCK_NB == 0).map_or_else(fail, |_| 0)
}
