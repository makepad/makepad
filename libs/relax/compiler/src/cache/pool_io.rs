//! Desktop storage helpers of the global function pool (relax_pool_wire; pool_desktop.rs): the
//! layout of a pool root, positional reads, the selector lock, `io::Error` to `PoolError`, and the
//! mode and cancellation checks every desktop write takes.
//!
//! ```text
//! <root>/selector.bin              the selector (192 bytes, MKPJIT02), only ever replaced by a rename
//! <root>/selector.tmp              the next selector, written by the publisher holding the lock
//! <root>/selector.lock             held shared to register a lease or stage, exclusive to publish or collect
//! <root>/packs/<id>.pack           immutable files, named by their FileId16 in 32 hex digits
//! <root>/indices/<id>.idx
//! <root>/staging/<pid>-<seq>/      a stage: `owner`, locked shared while the stage lives, and one
//!                                  claim per file it staged, named as that file
//! <root>/leases/<pid>-<seq>.lease  a pinned generation: its selector's 192 bytes, locked shared
//!                                  while the lease lives
//! ```
//!
//! A collector holds the selector lock exclusively, so it never sees a lease or stage half
//! registered; a lease or stage whose lock file it can lock exclusively belongs to no live process.

use super::Mode;
use super::pool_publish::{write_parts, StageFill, StageWriter};
use relax_pool_wire::{Cancel, PoolError, PoolFile, PoolFileKind, SelectorV2, StageOutcome, WireError, SELECTOR_LEN};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// A stage's lock file in its folder.
pub const STAGE_OWNER: &str = "owner";

/// Bytes a stage writes or compares between polls of its cancel flag.
pub const CHUNK: usize = 1 << 20;

/// The paths of one pool root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolLayout {
    root: PathBuf,
}

impl PoolLayout {
    pub fn new(root: &Path) -> PoolLayout {
        PoolLayout { root: root.to_path_buf() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn selector(&self) -> PathBuf {
        self.root.join("selector.bin")
    }

    pub fn selector_tmp(&self) -> PathBuf {
        self.root.join("selector.tmp")
    }

    pub fn selector_lock(&self) -> PathBuf {
        self.root.join("selector.lock")
    }

    /// The folder of `kind`'s files.
    pub fn kind_dir(&self, kind: PoolFileKind) -> PathBuf {
        self.root.join(match kind {
            PoolFileKind::Pack => "packs",
            PoolFileKind::Index => "indices",
        })
    }

    pub fn file(&self, file: PoolFile) -> PathBuf {
        self.kind_dir(file.kind).join(file_name(file))
    }

    pub fn staging(&self) -> PathBuf {
        self.root.join("staging")
    }

    pub fn leases(&self) -> PathBuf {
        self.root.join("leases")
    }

    /// Every folder of the layout, the root first.
    pub fn dirs(&self) -> [PathBuf; 5] {
        [self.root.clone(), self.kind_dir(PoolFileKind::Pack), self.kind_dir(PoolFileKind::Index), self.staging(), self.leases()]
    }
}

/// `<32 hex digits>.pack` or `.idx`: a file's name in its kind's folder and in a stage's claims.
pub fn file_name(file: PoolFile) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(36);
    for b in file.id.0 {
        let _ = write!(s, "{b:02x}");
    }
    s.push_str(match file.kind {
        PoolFileKind::Pack => ".pack",
        PoolFileKind::Index => ".idx",
    });
    s
}

/// Fills `out` from `file` at `offset`, all of it or an error. Positional: no shared file position,
/// so threads reading one handle never race.
#[cfg(unix)]
pub fn read_exact_at(file: &File, offset: u64, out: &mut [u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, out, offset)
}

/// Fills `out` from `file` at `offset`, all of it or an error. Each read names its own offset (an
/// overlapped ReadFile): the handle's position, which it moves, is never read.
#[cfg(not(unix))]
pub fn read_exact_at(file: &File, mut offset: u64, mut out: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !out.is_empty() {
        match file.seek_read(out, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                out = &mut out[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The pool's reading of an OS error: a missing file NotFound, a taken name Exists, a full disk or
/// quota NoSpace, a refused or read-only file system ReadOnly, anything else Io.
pub fn pool_error(e: io::Error) -> PoolError {
    use io::ErrorKind as K;
    match e.kind() {
        K::NotFound => PoolError::NotFound,
        K::AlreadyExists => PoolError::Exists,
        K::StorageFull | K::QuotaExceeded | K::FileTooLarge => PoolError::NoSpace,
        K::PermissionDenied | K::ReadOnlyFilesystem => PoolError::ReadOnly,
        _ => PoolError::Io,
    }
}

/// Err(ReadOnly) for a cache that writes nothing (Mode::ReadOnly, Mode::Verify), checked before
/// any file is touched.
pub fn check_writable(mode: Mode) -> Result<(), PoolError> {
    match mode {
        Mode::On => Ok(()),
        Mode::ReadOnly | Mode::Verify => Err(PoolError::ReadOnly),
    }
}

pub fn check_cancel(cancel: &dyn Cancel) -> Result<(), PoolError> {
    if cancel.cancelled() {
        return Err(PoolError::Cancelled);
    }
    Ok(())
}

/// Makes the names created, linked or renamed in `dir` durable. Windows: NTFS journals folder
/// changes, and a folder opens no handle to flush.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Hands `f`'s content, or a folder's names, to the disk ahead of all the pool writes after it. The
/// order is what a pool needs: a power loss may take its newest generations, and never leaves a
/// selector that names what the disk lacks. (On a Mac `sync_all` waits until the disk's own cache
/// is empty, several times as long.)
pub fn order(f: &File) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        }
        const F_BARRIERFSYNC: i32 = 85;
        // SAFETY: the descriptor is open while `f` is borrowed, and the command takes no argument.
        if unsafe { fcntl(f.as_raw_fd(), F_BARRIERFSYNC) } == 0 { return Ok(()); }
    }
    // (a file system without barriers)
    f.sync_all()
}

/// `order` for the names created, linked or renamed in `dir` (see `sync_dir`).
pub fn order_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        order(&File::open(dir)?)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Creates the folder `dir` owner-only (0700; Windows: it inherits its private parent's DACL).
/// AlreadyExists when it is there.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(dir)
    }
}

/// The pool's selector lock, held until dropped: an flock (Windows: LockFileEx) on
/// `selector.lock`, which a process that dies releases.
pub struct SelectorLock {
    _file: File,
}

impl SelectorLock {
    /// Held by a reader registering its lease and a writer registering its stage.
    pub fn shared(layout: &PoolLayout) -> Result<SelectorLock, PoolError> {
        let file = open_lock(layout)?;
        file.lock_shared().map_err(pool_error)?;
        Ok(SelectorLock { _file: file })
    }

    /// A reader that may write nothing: the shared lock through a read-only handle of a lock file
    /// that is there. None where no pool ever made one (a cold store).
    pub fn shared_readonly(layout: &PoolLayout) -> Result<Option<SelectorLock>, PoolError> {
        let file = match File::open(layout.selector_lock()) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(pool_error(e)),
        };
        file.lock_shared().map_err(pool_error)?;
        Ok(Some(SelectorLock { _file: file }))
    }

    /// Held by a publisher across its compare and replace, and by a collector across its scan and sweep.
    pub fn exclusive(layout: &PoolLayout) -> Result<SelectorLock, PoolError> {
        let file = open_lock(layout)?;
        file.lock().map_err(pool_error)?;
        Ok(SelectorLock { _file: file })
    }
}

fn open_lock(layout: &PoolLayout) -> Result<File, PoolError> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(layout.selector_lock()).map_err(pool_error)
}

/// The pool's selector: None when there is none (a cold store), an error when its bytes do not
/// decode, which is never a cold store. Reads at most one byte past a selector's length.
pub fn read_selector(layout: &PoolLayout) -> Result<Option<SelectorV2>, PoolError> {
    let f = match File::open(layout.selector()) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(pool_error(e)),
    };
    let mut bytes = Vec::with_capacity(SELECTOR_LEN + 1);
    f.take(SELECTOR_LEN as u64 + 1).read_to_end(&mut bytes).map_err(pool_error)?;
    Ok(Some(SelectorV2::decode(&bytes)?))
}

/// What staging `bytes` as `path` finds there: None when nothing, Present when exactly `bytes`,
/// Err(Exists) when other bytes. Compared a chunk at a time, polling `cancel`.
pub fn compare_existing(path: &Path, bytes: &[u8], cancel: &dyn Cancel) -> Result<Option<StageOutcome>, PoolError> {
    compare_stream(path, bytes.len() as u64, &mut write_parts(&[bytes]), cancel)
}

pub(super) fn parts_len(parts: &[&[u8]]) -> Result<u64, WireError> {
    parts.iter().try_fold(0u64, |len, part| len.checked_add(part.len() as u64))
        .ok_or(WireError::Overflow { field: "staged file length" })
}

/// What staging the `len` bytes `fill` writes as `path` finds there: None when nothing, Present
/// when exactly those bytes, Err(Exists) when other bytes. Compared a `CHUNK` at a time, polling
/// `cancel`; `fill` runs only when a file of that length is there.
pub fn compare_stream(path: &Path, len: u64, fill: &mut StageFill<'_>, cancel: &dyn Cancel) -> Result<Option<StageOutcome>, PoolError> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(pool_error(e)),
    };
    if file.metadata().map_err(pool_error)?.len() != len {
        return Err(PoolError::Exists);
    }
    let n = (CHUNK as u64).min(len) as usize;
    let mut buf = Vec::new();
    buf.try_reserve_exact(n).map_err(|_| PoolError::NoSpace)?;
    buf.resize(n, 0);
    let mut compare = CompareWriter { file, offset: 0, left: len, buf, cancel };
    fill(&mut compare)?;
    if compare.left != 0 {
        return Err(staged_len());
    }
    Ok(Some(StageOutcome::Present))
}

/// Compares a staged file's bytes with the file already under its name.
struct CompareWriter<'a> {
    file: File,
    offset: u64,
    left: u64,
    buf: Vec<u8>,
    cancel: &'a dyn Cancel,
}

impl StageWriter for CompareWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), PoolError> {
        if bytes.len() as u64 > self.left {
            return Err(staged_len());
        }
        self.left -= bytes.len() as u64;
        for want in bytes.chunks(CHUNK) {
            check_cancel(self.cancel)?;
            let got = &mut self.buf[..want.len()];
            read_exact_at(&self.file, self.offset, got).map_err(pool_error)?;
            if got != want {
                return Err(PoolError::Exists);
            }
            self.offset += want.len() as u64;
        }
        Ok(())
    }
}

/// A staged file's fill wrote more or fewer bytes than its length.
pub(super) fn staged_len() -> PoolError {
    WireError::Invalid { field: "staged file length" }.into()
}

/// A write, flush, link or rename of staging or publication. A test cuts the sequence after one
/// (`cut_after`): the step done on disk, then an error returned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Step {
    StageWrite,
    StageSync,
    StageLink,
    StageDirSync,
    SelectorWrite,
    SelectorSync,
    SelectorRename,
    SelectorDirSync,
}

#[cfg(test)]
thread_local! {
    static CUT: std::cell::Cell<Option<Step>> = const { std::cell::Cell::new(None) };
}

/// Ok once `step` is done, unless a test on this thread cut the sequence there.
pub(crate) fn after(step: Step) -> io::Result<()> {
    #[cfg(test)]
    if CUT.with(|c| c.get()) == Some(step) {
        return Err(io::Error::other(format!("cut after {step:?}")));
    }
    let _ = step;
    Ok(())
}

/// Cuts this thread's staging and publication after `step` (None: no cut).
#[cfg(test)]
pub(crate) fn cut_after(step: Option<Step>) {
    CUT.with(|c| c.set(step));
}

#[cfg(test)]
mod tests {
    use super::*;
    use relax_pool_wire::FileId16;

    /// Files are named by kind and hex identity; OS errors map to the pool's; read-only and verify
    /// caches refuse writes.
    #[test]
    fn pool_io_layout_errors_and_modes() {
        let l = PoolLayout::new(Path::new("/p"));
        let mut id = [0u8; 16];
        id[0] = 0xab;
        id[15] = 0x01;
        let pack = PoolFile { kind: PoolFileKind::Pack, id: FileId16(id) };
        let index = PoolFile { kind: PoolFileKind::Index, id: FileId16(id) };
        assert_eq!(l.file(pack), Path::new("/p/packs/ab000000000000000000000000000001.pack"));
        assert_eq!(l.file(index), Path::new("/p/indices/ab000000000000000000000000000001.idx"));
        assert_eq!(l.dirs()[0], Path::new("/p"));
        use io::ErrorKind as K;
        for (kind, want) in [(K::NotFound, PoolError::NotFound), (K::AlreadyExists, PoolError::Exists), (K::StorageFull, PoolError::NoSpace),
            (K::QuotaExceeded, PoolError::NoSpace), (K::FileTooLarge, PoolError::NoSpace), (K::PermissionDenied, PoolError::ReadOnly),
            (K::ReadOnlyFilesystem, PoolError::ReadOnly), (K::UnexpectedEof, PoolError::Io), (K::Other, PoolError::Io)] {
            assert_eq!(pool_error(io::Error::from(kind)), want, "{kind:?}");
        }
        assert_eq!(check_writable(Mode::On), Ok(()));
        assert_eq!(check_writable(Mode::ReadOnly), Err(PoolError::ReadOnly));
        assert_eq!(check_writable(Mode::Verify), Err(PoolError::ReadOnly));
        let cancel = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(check_cancel(&cancel), Ok(()));
        cancel.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(check_cancel(&cancel), Err(PoolError::Cancelled));
    }

    /// Many threads reading one handle at their own offsets each get their own bytes; a read past
    /// the end is an error, not a short fill.
    #[test]
    fn pool_io_reads_one_handle_from_many_threads() {
        let path = std::env::temp_dir().join(format!("relax-pool-io-{}-{}", std::process::id(), crate::pack::nonce()));
        let data: Vec<u8> = (0..1u32 << 18).map(|i| (i ^ (i >> 8) ^ (i >> 16)) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let f = File::open(&path).unwrap();
        std::thread::scope(|s| {
            for t in 0..8u64 {
                let (f, data) = (&f, &data);
                s.spawn(move || {
                    let mut buf = vec![0u8; 4099];
                    for i in 0..200u64 {
                        let (offset, len) = ((t * 7919 + i * 104729) % (data.len() as u64 - 4099), 1 + ((t + i) * 31 % 4099) as usize);
                        read_exact_at(f, offset, &mut buf[..len]).unwrap();
                        assert_eq!(&buf[..len], &data[offset as usize..offset as usize + len], "thread {t} read {i}");
                    }
                });
            }
        });
        let mut buf = [0u8; 8];
        assert_eq!(read_exact_at(&f, data.len() as u64 - 4, &mut buf).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        drop(f);
        std::fs::remove_file(&path).unwrap();
    }
}
