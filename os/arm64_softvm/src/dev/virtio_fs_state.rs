//! The `virtio-fs` session checkpoint ([`FuseServerState`]) and the host's
//! guarded access to slot 1.
//!
//! A checkpoint is taken only with no request in flight and no notify
//! waiting (the chain of a request in flight is out of the ring and in no
//! snapshot), and restored only into a device with no session up (a fresh
//! destination bound to the restored workspace): restoring over a live
//! mount would leave the guest holding inode numbers of a session the
//! device no longer has. [`VirtioMmio::restore_checkpoint`] restores the
//! transport and the session together. Restore checks the whole session
//! against the bound workspace before it installs anything, the directory
//! cursors included: issued cookies only, one record per cookie, the latest
//! reply contiguous and ending at the next cookie, checkpoints from cookie 3
//! at most [`MARK_EVERY`] apart up to the next cookie, no checkpoint (nor
//! the latest reply's version) newer than its directory, and the checkpoint
//! the latest reply counts on from and every one inside it at that reply's
//! version. A mounted session comes only with a transport whose driver is
//! up. The host changes the workspace only while no session is up.
use super::{
    cow_fs::{try_string, valid_name, CowOverlayFs},
    cow_fs_vfs::MountedWorkspace,
    fallible_map::FallibleMap,
    fuse_wire::*,
    virtio_fs::{busy_err, VirtioFsDevice, FIRST_ENTRY_COOKIE, MARK_EVERY, MAX_DIR_CURSORS, MAX_OPEN_HANDLES},
    virtio_mmio::{status, VirtioMmio, VirtioTransportState},
};
use crate::GuestRam;
use crate::SoftVmError;
use alloc::{string::String, vec::Vec};
use makepad_os_arm64_softvm_accel::VfsKind;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenHandle {
    pub ino: u64,
    pub dir: bool,
    /// The open's access mode (`flags & O_ACCMODE`): 0 read, 1 write, 2 both.
    pub access_mode: u8,
    /// Directories: the cookie the next real entry gets.
    pub next_cookie: u64,
    /// Directories: checkpoint `(cookie, directory version, name)`s,
    /// ascending: every 32nd cookie from 3 and the first cookie of every run
    /// (a reply that does not continue the latest one), so any issued cookie
    /// resumes from a checkpoint at most 31 entries back in its own run, as
    /// long as the directory is still at the version the checkpoint saw.
    pub marks: Vec<(u64, u64, String)>,
    /// Directories: every entry of the latest reply, ascending.
    pub batch: Vec<(u64, String)>,
    /// Directories: the directory's version when the latest reply went out;
    /// a reply continuing it at a newer version starts with a checkpoint.
    pub last_version: u64,
}

impl OpenHandle {
    /// Validates cursor structure before the bound directory version is available.
    pub(crate) fn snapshot_cookies_valid(&self) -> bool {
        (FIRST_ENTRY_COOKIE..u64::MAX).contains(&self.next_cookie)
            && if self.dir {
                cursors_ok(self, u64::MAX)
            } else {
                self.cursors() == 0 && self.next_cookie == FIRST_ENTRY_COOKIE && self.last_version == 0
            }
    }
    pub(super) fn new(ino: u64, dir: bool, access_mode: u8) -> Self {
        Self { ino, dir, access_mode, next_cookie: FIRST_ENTRY_COOKIE, marks: Vec::new(), batch: Vec::new(), last_version: 0 }
    }
    pub(super) fn cursors(&self) -> usize {
        self.marks.len() + self.batch.len()
    }
}

fn oom<E>(_: E) -> SoftVmError {
    SoftVmError::OutOfMemory
}

fn try_clone_handle(h: &OpenHandle) -> Result<OpenHandle, SoftVmError> {
    let (mut marks, mut batch) = (Vec::new(), Vec::new());
    marks.try_reserve_exact(h.marks.len()).map_err(oom)?;
    batch.try_reserve_exact(h.batch.len()).map_err(oom)?;
    for (cookie, version, name) in &h.marks {
        marks.push((*cookie, *version, try_string(name).map_err(oom)?));
    }
    for (cookie, name) in &h.batch {
        batch.push((*cookie, try_string(name).map_err(oom)?));
    }
    let (ino, dir, access_mode, next_cookie, last_version) = (h.ino, h.dir, h.access_mode, h.next_cookie, h.last_version);
    Ok(OpenHandle { ino, dir, access_mode, next_cookie, marks, batch, last_version })
}

/// A directory handle's cursors are consistent (see the module docs).
fn cursors_ok(h: &OpenHandle, dir_version: u64) -> bool {
    let next = h.next_cookie;
    let issued = |c: u64, name: &str| (FIRST_ENTRY_COOKIE..next).contains(&c) && valid_name(name);
    let marks_ok = h.marks.iter().all(|(c, v, name)| issued(*c, name) && *v <= dir_version)
        && h.marks.windows(2).all(|w| w[0].0 < w[1].0 && w[1].0 - w[0].0 <= MARK_EVERY);
    let coverage_ok = match (h.marks.first(), h.marks.last()) {
        (Some(first), Some(last)) => first.0 == FIRST_ENTRY_COOKIE && next.saturating_sub(last.0) <= MARK_EVERY,
        _ => next == FIRST_ENTRY_COOKIE,
    };
    let batch_ok = h.batch.iter().all(|(c, name)| issued(*c, name))
        && h.batch.windows(2).all(|w| w[1].0 == w[0].0 + 1)
        && h.batch.last().is_none_or(|(c, _)| c + 1 == next);
    // A cookie in both lists names the same entry.
    let agree = || h.batch.iter().all(|(c, name)| h.marks.binary_search_by_key(c, |m| m.0).map_or(true, |k| h.marks[k].2 == *name));
    // The latest reply went out at `last_version`, and so did the checkpoint
    // covering its first entry and every one inside it: a continuation at
    // that version counts on from them without a fresh checkpoint.
    let latest_ok = || match (h.batch.first(), h.batch.last()) {
        (Some((first, _)), Some((last, _))) => {
            let k = h.marks.partition_point(|m| m.0 <= *first);
            k > 0 && h.marks[k - 1..].iter().take_while(|m| m.0 <= *last).all(|m| m.1 == h.last_version)
        }
        _ => true,
    };
    marks_ok && coverage_ok && batch_ok && h.last_version <= dir_version && agree() && latest_ok()
}

/// The FUSE session for a `SessionCheckpoint`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FuseServerState {
    pub mounted: bool,
    pub proto_minor: u32,
    pub flags: u32,
    pub max_write: u32,
    pub max_readahead: u32,
    pub next_fh: u64,
    pub open_files: Vec<(u64, OpenHandle)>,
}

impl VirtioFsDevice {
    /// The session, refused while a request is in flight (its chain is out
    /// of the ring and in no snapshot).
    pub fn snapshot_state(&self) -> Result<FuseServerState, SoftVmError> {
        if self.has_request_in_flight() {
            return Err(SoftVmError::NotQuiescent("request in flight"));
        }
        let mut open_files = Vec::new();
        open_files.try_reserve_exact(self.open_files.len()).map_err(oom)?;
        for (&fh, h) in self.open_files.iter() {
            open_files.push((fh, try_clone_handle(h)?));
        }
        Ok(FuseServerState {
            mounted: self.mounted,
            proto_minor: self.proto_minor,
            flags: self.flags,
            max_write: self.max_write,
            max_readahead: self.max_readahead,
            next_fh: self.next_fh,
            open_files,
        })
    }

    /// Restores the session after checking all of it against the bound
    /// workspace first: no session up and no request in flight here (see
    /// the module docs); limits and flags,
    /// `next_fh` neither 0 nor `u64::MAX`, unique handles below it, none
    /// while unmounted, each on a live inode of its kind with an access mode
    /// of at most 2 and `3 <= next_cookie < u64::MAX`, per inode exactly as
    /// many handles as the workspace has opens, and consistent cursors
    /// (directories only, at most [`MAX_DIR_CURSORS`] in all).
    pub(crate) fn restore_state(&mut self, state: &FuseServerState) -> Result<(), SoftVmError> {
        if self.has_request_in_flight() {
            return Err(SoftVmError::NotQuiescent("request in flight"));
        }
        if self.mounted {
            return Err(busy_err());
        }
        let bad = || SoftVmError::InvalidSnapshot("virtio-fs session");
        let ok = !matches!(state.next_fh, 0 | u64::MAX)
            && (state.mounted || state.open_files.is_empty())
            && matches!(state.proto_minor, 0 | FUSE_KERNEL_MINOR)
            && (!state.mounted || state.proto_minor == FUSE_KERNEL_MINOR)
            && state.open_files.len() <= MAX_OPEN_HANDLES
            && state.flags & !SUPPORTED_INIT_FLAGS == 0
            && state.max_write <= FS_MAX_IO
            && state.max_readahead <= FS_MAX_IO;
        if !ok {
            return Err(bad());
        }
        let mut cursors = 0usize;
        for (fh, h) in &state.open_files {
            let kind_ok = self.fs.kind_of(h.ino).is_ok_and(|k| (k == VfsKind::Dir) == h.dir);
            let cookies_ok = (FIRST_ENTRY_COOKIE..u64::MAX).contains(&h.next_cookie)
                && if h.dir {
                    cursors_ok(h, self.fs.dir_version(h.ino))
                } else {
                    h.cursors() == 0 && h.next_cookie == FIRST_ENTRY_COOKIE && h.last_version == 0
                };
            cursors = cursors.saturating_add(h.cursors());
            if *fh == 0 || *fh >= state.next_fh || h.access_mode > 2 || !kind_ok || !cookies_ok {
                return Err(bad());
            }
        }
        if cursors > MAX_DIR_CURSORS {
            return Err(bad());
        }
        // Per inode as many handles as opens.
        let mut inos = Vec::new();
        inos.try_reserve_exact(state.open_files.len()).map_err(oom)?;
        inos.extend(state.open_files.iter().map(|(_, h)| h.ino));
        inos.sort_unstable();
        let opens_ok = inos.chunk_by(|a, b| a == b).all(|run| u64::from(self.fs.open_count(run[0])) == run.len() as u64)
            && self.fs.total_open_count() == inos.len() as u64;
        if !opens_ok {
            return Err(bad());
        }
        let mut open_files = FallibleMap::new();
        for (fh, h) in &state.open_files {
            if open_files.insert(*fh, try_clone_handle(h)?).map_err(oom)?.is_some() {
                return Err(bad());
            }
        }
        if state.mounted {
            self.reserve_teardown().map_err(oom)?;
        }
        self.mounted = state.mounted;
        self.proto_minor = state.proto_minor;
        self.flags = state.flags;
        self.max_write = state.max_write;
        self.max_readahead = state.max_readahead;
        self.next_fh = state.next_fh;
        self.open_files = open_files;
        self.cursor_count = cursors;
        Ok(())
    }
}

/// A transport `status` with its driver up: features accepted, `DRIVER_OK`,
/// neither `FAILED` nor `NEEDS_RESET`. Only such a transport carries a
/// mounted session (a reset always ends it).
fn driver_up(bits: u32) -> bool {
    bits & status::LIVE == status::LIVE && bits & (status::FAILED | status::NEEDS_RESET) == 0
}

impl VirtioMmio<VirtioFsDevice> {
    /// No guest notify waiting (on a stopped device a pending notify is only
    /// the reset's cleanup: no guest request runs before the driver is back)
    /// and no request in flight.
    fn check_quiet(&self) -> Result<(), SoftVmError> {
        if (self.has_pending_notify() && self.is_live()) || self.device().has_request_in_flight() {
            return Err(busy_err());
        }
        Ok(())
    }
    /// No session up either.
    fn check_idle(&self) -> Result<(), SoftVmError> {
        self.check_quiet()?;
        self.device().check_idle()
    }
    /// Binds a new workspace; refused while a session is up, a request is
    /// in flight or a notify waits.
    pub fn set_fs(&mut self, fs: CowOverlayFs) -> Result<(), SoftVmError> {
        self.check_idle()?;
        self.device_mut().set_fs(fs)
    }
    /// Drops every overlay change; refused like [`Self::set_fs`].
    pub fn rollback_workspace(&mut self) -> Result<(), SoftVmError> {
        self.check_idle()?;
        self.device_mut().rollback_workspace()
    }
    /// The workspace to change; refused like [`Self::set_fs`].
    pub fn fs_mut_unmounted(&mut self) -> Result<&mut CowOverlayFs, SoftVmError> {
        self.check_idle()?;
        self.device_mut().fs_mut_unmounted()
    }
    /// The workspace to read and diff, mounted or not.
    pub fn workspace_vfs(&mut self) -> MountedWorkspace<'_> {
        self.device_mut().workspace_vfs()
    }
    /// The session checkpoint; refused while a request is in flight or a
    /// notify waits, and while a mounted session's driver is not up (it has
    /// failed, or the device needs a reset): [`Self::restore_checkpoint`]
    /// would refuse that pair, so none is taken until the driver recovers.
    pub fn snapshot_state(&self) -> Result<FuseServerState, SoftVmError> {
        self.check_quiet()?;
        if self.device().is_mounted() && !driver_up(self.status()) {
            return Err(SoftVmError::NotQuiescent("mounted fuse session on non-live transport"));
        }
        self.device().snapshot_state()
    }
    /// The transport and the session of one checkpoint, refused like
    /// [`Self::snapshot_state`]: what [`Self::restore_checkpoint`] takes.
    pub fn snapshot_checkpoint(&self) -> Result<(VirtioTransportState, FuseServerState), SoftVmError> {
        let state = self.snapshot_state()?;
        Ok((self.snapshot_transport()?, state))
    }
    /// Restores a session checkpoint (see [`VirtioFsDevice::restore_state`]);
    /// refused while a session is up, a request is in flight or a notify waits.
    pub fn restore_state(&mut self, state: &FuseServerState) -> Result<(), SoftVmError> {
        self.check_quiet()?;
        self.device_mut().restore_state(state)
    }
    /// Restores the transport and the session of one checkpoint into this
    /// device, all or nothing: both are checked (against `ram`, the restored
    /// guest RAM, and the bound workspace) before either is installed.
    /// Refused while a session is up or a request is in flight, and for a
    /// mounted session on a transport whose driver is not up (a reset always
    /// ends the session); the checkpoint's own notify flag replaces this
    /// device's.
    pub fn restore_checkpoint(&mut self, transport: &VirtioTransportState, state: &FuseServerState, ram: &GuestRam) -> Result<(), SoftVmError> {
        if self.device().is_mounted() {
            return Err(busy_err());
        }
        if state.mounted && !driver_up(transport.status) {
            return Err(SoftVmError::InvalidSnapshot("mounted fuse session on stopped transport"));
        }
        self.check_transport(transport, ram)?;
        self.device_mut().restore_state(state)?;
        self.install_transport(transport);
        Ok(())
    }
}
