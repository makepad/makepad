//! One cache line shared by the desktop and its compute workers. Only the
//! opener touches the filesystem. Deadlines use the same clock in both processes.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

const MAGIC: u32 = 0x4d4b_5051;
const VERSION: u32 = 1;
pub const ACTIVE_NS: u64 = 250_000_000;

#[repr(C, align(64))]
pub struct SharedGpuPacing {
    pub magic: u32,
    pub version: u32,
    pub ui_active_until_ns: AtomicU64,
    pub target_frame_ns: AtomicU64,
    pub realtime_ai_active: AtomicU32,
    pub seq: AtomicU32,
    /// When the compositor's next frame is due; 0: never published.
    pub next_deadline_ns: AtomicU64,
    pub ai_yield_count: AtomicU32,
    pub compositor_miss_count: AtomicU32,
}

const PAGE_BYTES: usize = std::mem::size_of::<SharedGpuPacing>();
const _: () = assert!(PAGE_BYTES == 64);

impl Default for SharedGpuPacing {
    fn default() -> Self {
        Self {
            magic: MAGIC,
            version: VERSION,
            ui_active_until_ns: AtomicU64::new(0),
            target_frame_ns: AtomicU64::new(1_000_000_000 / 120),
            realtime_ai_active: AtomicU32::new(0),
            seq: AtomicU32::new(0),
            next_deadline_ns: AtomicU64::new(0),
            ai_yield_count: AtomicU32::new(0),
            compositor_miss_count: AtomicU32::new(0),
        }
    }
}

#[cfg_attr(relax, makepad::no_alloc)]
#[cfg_attr(relax, makepad::no_lock)]
#[cfg_attr(relax, makepad::bounded_loop)]
impl SharedGpuPacing {
    #[inline]
    pub fn stamp(&self, now_ns: u64) {
        self.ui_active_until_ns.store(now_ns.saturating_add(ACTIVE_NS), Ordering::Relaxed);
    }

    #[inline]
    pub fn stamp_deadline(&self, deadline_ns: u64) {
        self.next_deadline_ns.store(deadline_ns, Ordering::Relaxed);
    }

    /// The published deadline while it is still ahead. One further out than [`ACTIVE_NS`] is
    /// left over from another boot.
    #[inline]
    pub fn next_deadline(&self, now_ns: u64) -> Option<u64> {
        let deadline = self.next_deadline_ns.load(Ordering::Relaxed);
        let left = deadline.saturating_sub(now_ns);
        (left != 0 && left <= ACTIVE_NS).then_some(deadline)
    }

    #[inline]
    pub fn is_ui_active(&self, now_ns: u64) -> bool {
        // A persistent file may still carry a deadline from a previous boot.
        let remaining = self.ui_active_until_ns.load(Ordering::Relaxed).saturating_sub(now_ns);
        remaining != 0 && remaining <= ACTIVE_NS
    }
}

pub struct PacingMap(NonNull<SharedGpuPacing>);

// SAFETY: the mapping owns its lifetime independently of the opening thread.
// The header is immutable after publication and all mutable fields are atomic.
unsafe impl Send for PacingMap {}
unsafe impl Sync for PacingMap {}

impl PacingMap {
    pub fn open() -> io::Result<Self> {
        Self::open_at(&crate::home::run_dir().join("gpu_pacing.shm"))
    }

    fn open_at(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        // Serialize first publication only. Never truncate or reset a live page.
        file.lock()?;
        let size = file.metadata()?.len();
        if size == 0 {
            file.set_len(PAGE_BYTES as u64)?;
        } else if size != PAGE_BYTES as u64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid GPU pacing page size"));
        }
        let page = Self(os::map(&file)?);
        if size == 0 {
            // SAFETY: the new, page-aligned mapping is exclusively held until unlock.
            unsafe { page.0.as_ptr().write(SharedGpuPacing::default()) };
        } else if page.magic != MAGIC || page.version != VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown GPU pacing page"));
        }
        // A shared mapping can keep the open file description (and hence
        // its lock) alive after the last descriptor closes.
        file.unlock()?;
        Ok(page)
    }
}

impl std::ops::Deref for PacingMap {
    type Target = SharedGpuPacing;
    fn deref(&self) -> &Self::Target {
        // SAFETY: open_at validated the aligned, initialized page. Only Drop unmaps it.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for PacingMap {
    fn drop(&mut self) {
        // SAFETY: the last borrow is gone and this owner releases exactly its view.
        unsafe { os::unmap(self.0) };
    }
}

pub use os::monotonic_ns;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod os {
    use super::*;
    use std::ffi::{c_int, c_long, c_void};
    use std::os::fd::AsRawFd;

    #[repr(C)]
    struct Timespec { sec: c_long, nsec: c_long }

    extern "C" {
        fn clock_gettime(clock: c_int, ts: *mut Timespec) -> c_int;
        fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
    }

    pub fn monotonic_ns() -> u64 {
        #[cfg(target_os = "linux")]
        const CLOCK_MONOTONIC: c_int = 1;
        #[cfg(target_os = "macos")]
        const CLOCK_MONOTONIC: c_int = 6;
        let mut ts = Timespec { sec: 0, nsec: 0 };
        // SAFETY: ts holds one writable timespec for the platform clock.
        unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
        ts.sec as u64 * 1_000_000_000 + ts.nsec as u64
    }

    pub(super) fn map(file: &File) -> io::Result<NonNull<SharedGpuPacing>> {
        const PROT_READ_WRITE: c_int = 1 | 2;
        const MAP_SHARED: c_int = 1;
        // SAFETY: file is open read/write and has exactly PAGE_BYTES bytes.
        let ptr = unsafe { mmap(std::ptr::null_mut(), PAGE_BYTES, PROT_READ_WRITE, MAP_SHARED, file.as_raw_fd(), 0) };
        if ptr as isize == -1 { return Err(io::Error::last_os_error()); }
        NonNull::new(ptr.cast()).ok_or_else(io::Error::last_os_error)
    }

    pub(super) unsafe fn unmap(ptr: NonNull<SharedGpuPacing>) {
        munmap(ptr.as_ptr().cast(), PAGE_BYTES);
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use makepad_windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use makepad_windows_sys::Win32::System::Memory::*;
    use makepad_windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    use std::os::windows::io::AsRawHandle;

    pub fn monotonic_ns() -> u64 {
        static HZ: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
        let hz = HZ.get_or_init(|| {
            let mut hz = 0;
            // SAFETY: both performance queries write a single i64.
            unsafe { QueryPerformanceFrequency(&mut hz) }.unwrap();
            hz
        });
        let mut ticks = 0;
        unsafe { QueryPerformanceCounter(&mut ticks) }.unwrap();
        (ticks as u128 * 1_000_000_000 / *hz as u128) as u64
    }

    pub(super) fn map(file: &File) -> io::Result<NonNull<SharedGpuPacing>> {
        const FILE_MAP_WRITE: FILE_MAP = FILE_MAP(2);
        // SAFETY: the sized file is live throughout. The view retains the
        // mapping after its handle closes, until UnmapViewOfFile.
        unsafe {
            let mapping = CreateFileMappingW(HANDLE(file.as_raw_handle()), None, PAGE_READWRITE, 0, 0, None)
                .map_err(|_| io::Error::last_os_error())?;
            let view = MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, PAGE_BYTES)
                .map_err(|_| io::Error::last_os_error());
            let _ = CloseHandle(mapping);
            NonNull::new(view?.0.cast()).ok_or_else(io::Error::last_os_error)
        }
    }

    pub(super) unsafe fn unmap(ptr: NonNull<SharedGpuPacing>) {
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS(ptr.as_ptr().cast()));
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod os {
    use super::*;

    pub fn monotonic_ns() -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
    }

    pub(super) fn map(_: &File) -> io::Result<NonNull<SharedGpuPacing>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) unsafe fn unmap(_: NonNull<SharedGpuPacing>) {}
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests {
    use super::*;

    #[test]
    fn atomic_roundtrip_and_idle_expiry() {
        assert_eq!(PAGE_BYTES, 64);
        assert_eq!(std::mem::align_of::<SharedGpuPacing>(), 64);
        let path = std::env::temp_dir().join(format!("gpu-pacing-{}-{}", std::process::id(), monotonic_ns()));
        let wm = PacingMap::open_at(&path).unwrap();
        let now = monotonic_ns().max(1);
        wm.stamp(now);
        // A live view must not keep the next opener waiting.
        let probe = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        probe.try_lock().unwrap();
        probe.unlock().unwrap();
        drop(probe);
        let hub = PacingMap::open_at(&path).unwrap();
        assert_eq!(hub.ui_active_until_ns.load(Ordering::Relaxed), now + ACTIVE_NS);
        assert!(hub.is_ui_active(now));
        hub.realtime_ai_active.store(1, Ordering::Relaxed);
        assert_eq!(wm.realtime_ai_active.load(Ordering::Relaxed), 1);
        assert_eq!(hub.next_deadline(now), None);
        wm.stamp_deadline(now + 8);
        assert_eq!(hub.next_deadline(now), Some(now + 8));
        assert_eq!(hub.next_deadline(now + 8), None);
        assert_eq!(hub.next_deadline(0), None, "stale boot");
        drop(wm);
        assert!(hub.is_ui_active(now + ACTIVE_NS - 1));
        assert!(!hub.is_ui_active(now + ACTIVE_NS));
        assert!(!hub.is_ui_active(0), "stale boot");
        drop(hub);
        std::fs::remove_file(path).unwrap();
    }
}
