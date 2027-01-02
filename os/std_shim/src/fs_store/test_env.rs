use core::cell::UnsafeCell;
use core::ffi::{c_char, c_int};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use makepad_os_core::abi::{
    CpuTopoEntry, FramebufferInfo, KernelPalTable, PalFaultHandler, PciDeviceDesc, RtThreadConfig, VirtioInputEvent, KERNEL_PAL_MAGIC, KERNEL_PAL_VERSION,
    UsbAudioStreamCfg, UsbBlkDeviceInfo, UsbMidiEvent, UsbSerialConfig, UsbSerialPortInfo,
    UsbVideoFrameMeta, UsbVideoStreamCfg, UsbXferReq, StoreKvSnap, PAL_MAP_DECOMMIT, PAL_MAP_FIXED, PAL_MAP_FIXED_NOREPLACE,
};
use makepad_os_core::abi::{
    code_publish_end, store_pool_namespace, store_source_fence, StoreHold, StoreHoldList, StoreHoldRecord, StoreHolds, StorePublishResult,
    PAL_CODE_SYNC_CHECKED, PAL_POOL_ROOT, PAL_SELECTOR_LEN, PAL_STAGE_CHUNK_MAX, PAL_STAGE_STREAMS, STORE_HOLD_COLLECT, STORE_HOLD_LEASE, STORE_PUBLISH_COMMITTED, STORE_PUBLISH_INDETERMINATE,
    STORE_PUBLISH_MISMATCH,
};
use makepad_os_core::pool_wire::{PoolError, PublishOutcome, SelectorV2};
use makepad_os_core::ota::OtaPatchMeta;
use makepad_os_core::hal::HalError;
use makepad_os_core::store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE};
use std::alloc::Layout;
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::ThreadId;
use std::time::Duration;

pub const EPERM: i32 = 1;
pub const ENOENT: i32 = 2;
pub const EINTR: i32 = 4;
pub const EIO: i32 = 5;
pub const EBADF: i32 = 9;
pub const EAGAIN: i32 = 11;
pub const ENOMEM: i32 = 12;
pub const EACCES: i32 = 13;
pub const EFAULT: i32 = 14;
pub const EBUSY: i32 = 16;
pub const EEXIST: i32 = 17;
pub const EXDEV: i32 = 18;
pub const ENODEV: i32 = 19;
pub const ENOTDIR: i32 = 20;
pub const EISDIR: i32 = 21;
pub const EINVAL: i32 = 22;
pub const EMFILE: i32 = 24;
pub const ENOTTY: i32 = 25;
pub const ENOSPC: i32 = 28;
pub const ESPIPE: i32 = 29;
pub const EROFS: i32 = 30;
pub const ERANGE: i32 = 34;
pub const ENAMETOOLONG: i32 = 36;
pub const ENOSYS: i32 = 38;
pub const ENOTEMPTY: i32 = 39;
pub const ELOOP: i32 = 40;
pub const EBADMSG: i32 = 74;
pub const ENOTSOCK: i32 = 88;
pub const EOPNOTSUPP: i32 = 95;

pub struct Racy<T>(pub UnsafeCell<T>);
unsafe impl<T> Sync for Racy<T> {}
impl<T> Racy<T> {
    pub const fn new(value: T) -> Self {
        Self(UnsafeCell::new(value))
    }
    pub fn get(&self) -> *mut T {
        self.0.get()
    }
}

std::thread_local! {
    static TEST_ERRNO: UnsafeCell<c_int> = const { UnsafeCell::new(0) };
    static TEST_MONOTONIC_NS: core::cell::Cell<u64> = const { core::cell::Cell::new(1_000_000) };
}

pub fn set_errno(val: i32) {
    TEST_ERRNO.with(|e| unsafe { *e.get() = val });
}
pub fn last_errno() -> i32 {
    TEST_ERRNO.with(|e| unsafe { *e.get() })
}
pub extern "C" fn __errno_location() -> *mut c_int {
    TEST_ERRNO.with(|e| e.get())
}
pub fn fail(errno: i32) -> c_int {
    set_errno(errno);
    -1
}
pub fn fail_long(errno: i32) -> isize {
    set_errno(errno);
    -1
}
pub unsafe fn cstr<'a>(text: *const c_char) -> &'a [u8] {
    if text.is_null() {
        return &[];
    }
    let mut len = 0usize;
    while *text.add(len) != 0 {
        len += 1;
    }
    core::slice::from_raw_parts(text as *const u8, len)
}
pub fn console(_bytes: &[u8]) {}
pub struct Console;
impl core::fmt::Write for Console {
    fn write_str(&mut self, _s: &str) -> core::fmt::Result {
        Ok(())
    }
}

pub mod heap {
    use core::ffi::c_void;
    pub unsafe fn malloc(len: usize) -> *mut c_void {
        let mut v = Vec::<u8>::with_capacity(len.max(1));
        v.resize(len.max(1), 0);
        let b = v.into_boxed_slice();
        Box::into_raw(b) as *mut u8 as *mut c_void
    }
    pub unsafe fn free(_ptr: *mut c_void) {}
}

pub mod pthread {
    use crate::heap::TlsAllocCache;
    use core::cell::{Cell, UnsafeCell};
    use core::ffi::c_int;
    use core::sync::atomic::{AtomicU32, Ordering};
    pub const FS_CAP_MAX: usize = 256;
    pub unsafe fn pthread_once(flag: *mut c_int, f: extern "C" fn()) {
        if *flag == 0 {
            *flag = 1;
            f();
        }
    }
    pub fn current_domain_fs_cap(_buf: &mut [u8]) -> Option<&str> {
        None
    }
    // The resident `pthread`'s signal bookkeeping, per host thread: how many of the
    // library's locks the thread holds, and a kick put off until it holds none.
    std::thread_local! {
        static LOCK_DEPTH: Cell<u32> = const { Cell::new(0) };
        static KICK_DEFERRED: Cell<bool> = const { Cell::new(false) };
        /// The thread's `malloc` magazines, as in its resident record; off until a test
        /// turns them on, so the other tests see the shared lists only.
        static TLS_ALLOC_CACHE: UnsafeCell<TlsAllocCache> = const { UnsafeCell::new(TlsAllocCache::new()) };
        /// A test's signal handler (`signal_hook`), and whether it is running: it is not
        /// entered again from inside itself, as `SA_NODEFER` clear keeps it.
        static SIGNAL_HANDLER: Cell<Option<fn()>> = const { Cell::new(None) };
        static IN_SIGNAL_HANDLER: Cell<bool> = const { Cell::new(false) };
        /// How many of the next `hold_signals` take an asynchronous kick, with a signal
        /// raised, while they hold: one each, put off until the holds are released.
        static INJECT_KICKS_ON_HOLD: Cell<usize> = const { Cell::new(0) };
        static INJECTED_PENDING: Cell<usize> = const { Cell::new(0) };
        /// The thread's signal mask, as `pthread_sigmask` keeps it.
        static BLOCKED: Cell<u64> = const { Cell::new(0) };
        /// How many handlers ran on the thread, and the word each bumps (`SignalWatch`).
        static HANDLED: Cell<u32> = const { Cell::new(0) };
        static SIGNAL_WORD: Cell<*const AtomicU32> = const { Cell::new(core::ptr::null()) };
        /// What `pthread_sigmask` fails with; 0: it works.
        pub static SIGMASK_ERRNO: Cell<c_int> = const { Cell::new(0) };
        /// Addresses `copy_guarded` faults on, beside the first page.
        pub static UNMAPPED: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    /// The signal a `kick` raises.
    pub const SIGNAL: c_int = 10;

    pub fn current_alloc_cache() -> Option<*mut TlsAllocCache> {
        Some(TLS_ALLOC_CACHE.with(UnsafeCell::get))
    }

    /// Turns the calling thread's magazines on or off, leaving what they hold in them.
    pub fn set_tls_cache_enabled(enabled: bool) {
        unsafe { (*TLS_ALLOC_CACHE.with(UnsafeCell::get)).enabled = enabled };
    }

    /// The calling thread's end, for its magazines: `heap::flush_thread_cache`.
    pub unsafe fn flush_current_thread_cache() -> usize {
        crate::heap::flush_thread_cache(TLS_ALLOC_CACHE.with(UnsafeCell::get))
    }

    /// Puts the calling thread's signal hook back to none when it goes, panics included,
    /// and forgets the kicks and signals raised for the thread that nothing took.
    pub struct SignalHook(core::marker::PhantomData<*const ()>);

    impl Drop for SignalHook {
        fn drop(&mut self) {
            SIGNAL_HANDLER.with(|handler| handler.set(None));
            IN_SIGNAL_HANDLER.with(|running| running.set(false));
            INJECT_KICKS_ON_HOLD.with(|left| left.set(0));
            INJECTED_PENDING.with(|pending| pending.set(0));
            BLOCKED.set(0);
            super::forget_signals(std::thread::current().id());
        }
    }

    /// Runs `handler` for every signal the calling thread takes (a `kick` for it, or one
    /// injected by `inject_kicks_on_hold`), until the returned hook goes.
    pub fn signal_hook(handler: fn(), inject_kicks_on_hold: usize) -> SignalHook {
        SIGNAL_HANDLER.with(|slot| slot.set(Some(handler)));
        INJECT_KICKS_ON_HOLD.with(|left| left.set(inject_kicks_on_hold));
        SignalHook(core::marker::PhantomData)
    }

    /// The calling thread's next `count` holds each take a kick with a signal raised.
    pub fn inject_kicks_on_hold(count: usize) {
        INJECT_KICKS_ON_HOLD.with(|left| left.set(left.get() + count));
    }

    pub fn hold_signals() {
        LOCK_DEPTH.with(|depth| depth.set(depth.get() + 1));
        let inject = INJECT_KICKS_ON_HOLD.with(Cell::get);
        if inject != 0 && !IN_SIGNAL_HANDLER.with(Cell::get) {
            // What an asynchronous `FAULT_VEC_KICK` does mid-hold: the signal is raised
            // and its handler put off until the thread holds no lock.
            INJECT_KICKS_ON_HOLD.with(|left| left.set(inject - 1));
            assert!(lock_depth() > 0);
            INJECTED_PENDING.with(|pending| pending.set(pending.get() + 1));
            KICK_DEFERRED.with(|kick| kick.set(true));
        }
    }

    pub fn release_signals() {
        let depth = LOCK_DEPTH.with(|depth| {
            let now = depth.get() - 1;
            depth.set(now);
            now
        });
        if depth == 0 && KICK_DEFERRED.with(|kick| kick.replace(false)) {
            run_pending_now();
        }
    }

    pub fn lock_depth() -> u32 {
        LOCK_DEPTH.with(|depth| depth.get())
    }

    /// A kick's handlers: run now when the thread holds no lock, else put off. Inside a
    /// handler nothing runs: what is raised meanwhile waits for the loop below, one level
    /// up, as a signal blocked during its own handler waits for the handler's return.
    fn run_pending_now() {
        if lock_depth() != 0 {
            KICK_DEFERRED.with(|kick| kick.set(true));
            return;
        }
        if IN_SIGNAL_HANDLER.with(Cell::get) {
            return;
        }
        loop {
            let raised = BLOCKED.get() & (1 << (SIGNAL - 1)) == 0 && super::deliver_pending_signal();
            let injected = INJECTED_PENDING.with(|pending| {
                let count = pending.get();
                pending.set(count.saturating_sub(1));
                count != 0
            });
            if !raised && !injected {
                return;
            }
            for _ in 0..usize::from(raised) + usize::from(injected) {
                if let Some(handler) = SIGNAL_HANDLER.with(Cell::get) {
                    IN_SIGNAL_HANDLER.with(|running| running.set(true));
                    handler();
                    IN_SIGNAL_HANDLER.with(|running| running.set(false));
                    HANDLED.set(HANDLED.get().wrapping_add(1));
                    // SAFETY: a `SignalWatch` on this thread borrows the word.
                    if let Some(word) = unsafe { SIGNAL_WORD.get().as_ref() } { word.fetch_add(1, Ordering::SeqCst); }
                }
            }
        }
    }

    /// The resident `pthread::SignalWatch`.
    pub struct SignalWatch<'a> {
        outer: *const AtomicU32,
        handled: u32,
        _word: core::marker::PhantomData<&'a AtomicU32>,
    }

    impl<'a> SignalWatch<'a> {
        pub fn new(word: &'a AtomicU32) -> Self {
            Self { outer: SIGNAL_WORD.replace(word), handled: HANDLED.get(), _word: core::marker::PhantomData }
        }
        pub fn interrupted(&self) -> bool { HANDLED.get() != self.handled }
    }

    impl Drop for SignalWatch<'_> {
        fn drop(&mut self) { SIGNAL_WORD.set(self.outer); }
    }

    /// The resident copy, with the faults a test asks for: nothing is copied then.
    pub unsafe fn copy_guarded(dst: *mut u8, src: *const u8, len: usize) -> bool {
        let (lo, hi) = UNMAPPED.get();
        let there = |at: usize| at >= 4096 && (at + len <= lo || at >= hi);
        if !there(dst as usize) || !there(src as usize) { return false; }
        core::ptr::copy_nonoverlapping(src, dst, len);
        true
    }

    pub fn futex_wait(word: *const u32, expected: u32, timeout_ns: i64) -> i32 {
        let rc = (super::pal().futex_wait)(word, expected, timeout_ns);
        if rc == -super::EINTR {
            run_pending_now();
        }
        rc
    }
    pub fn futex_wake(word: *const u32, count: u32) -> u32 {
        (super::pal().futex_wake)(word, count)
    }
    /// `SIG_SETMASK`. A signal that waited behind the mask is taken at the thread's next interrupt.
    pub unsafe fn pthread_sigmask(_how: c_int, set: *const [u64; 16], old: *mut [u64; 16]) -> c_int {
        if SIGMASK_ERRNO.get() != 0 { return SIGMASK_ERRNO.get(); }
        if !old.is_null() { (*old)[0] = BLOCKED.get(); }
        if !set.is_null() {
            BLOCKED.set((*set)[0]);
            if BLOCKED.get() & (1 << (SIGNAL - 1)) == 0 { super::kick_for_pending(); }
        }
        0
    }
    pub fn sleep_ns(ns: u64) {
        super::TEST_MONOTONIC_NS.with(|clock| clock.set(clock.get() + ns));
    }
    pub fn pause() -> c_int {
        0
    }
}

pub mod net_sock {
    use super::super::SocketId;
    use core::ffi::c_int;
    use core::sync::atomic::{AtomicU64, Ordering};
    static PROVIDER: AtomicU64 = AtomicU64::new(0);
    pub fn provider() -> u64 { PROVIDER.load(Ordering::SeqCst) }
    /// The network goes, as in the resident `unregister_net_ops`.
    pub fn unregister() -> Option<Network> {
        let gone = NETWORK.lock().unwrap().take();
        PROVIDER.fetch_add(1, Ordering::SeqCst);
        super::super::epoll::sockets_down();
        gone
    }
    /// The calls of the network a test brings, or none: `sock_poll_events`, `sock_close`,
    /// `sock_wait` and `sock_set_opt`.
    #[derive(Clone, Copy)]
    pub struct Network {
        pub poll_events: fn(u32, i16) -> i16,
        pub close: fn(u32),
        pub wait: fn(u32, i16, i32) -> i16,
        pub set_opt: fn(u32, u32, i64) -> i32,
    }
    pub static NETWORK: std::sync::Mutex<Option<Network>> = std::sync::Mutex::new(None);
    fn network() -> Option<Network> {
        *NETWORK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub fn on_close(socket: SocketId) {
        if socket.provider != provider() { return; }
        if let Some(net) = network() { (net.close)(socket.id); }
    }
    pub fn recv_from_fd(_socket: SocketId, _nonblock: bool, _out: &mut [u8], _flags: c_int) -> isize {
        -1
    }
    pub fn send_from_fd(_socket: SocketId, _nonblock: bool, _data: &[u8], _flags: c_int) -> isize {
        -1
    }
    pub unsafe fn recvmsg_pieces(_fd: c_int, _pieces: *const super::syscall::IoVec, _count: usize, _flags: c_int) -> isize {
        -1
    }
    pub unsafe fn sendmsg_pieces(_fd: c_int, _pieces: *const super::syscall::IoVec, _count: usize, _flags: c_int, _to: Option<()>) -> isize {
        -1
    }
    pub fn poll_events(socket: SocketId, events: i16) -> i16 {
        if socket.provider != provider() { return 0x18; } // POLLERR | POLLHUP
        network().map_or(0, |net| (net.poll_events)(socket.id, events))
    }
    pub fn is_up() -> bool { network().is_some() }
    pub fn poll_ticket() -> SocketId {
        let generation = network().map_or(0, |net| (net.set_opt)(0, 0x107, 0)) as u32;
        SocketId { id: generation | 1 << 31, provider: provider() }
    }
    pub fn poll_signal() {
        if let Some(net) = network() { (net.set_opt)(0, 0x108, 0); }
    }
    /// Calls of `wait` that reached a network.
    pub static WAITS: AtomicU64 = AtomicU64::new(0);
    /// Without a deadline: the clock of these tests stands still.
    pub fn wait(on: SocketId, events: i16) {
        if on.provider != provider() { return; }
        let Some(net) = network() else { return };
        WAITS.fetch_add(1, Ordering::SeqCst);
        (net.wait)(on.id, events, -1);
    }
}

pub mod syscall {
    pub const PID: i32 = 2;
    #[repr(C)]
    pub struct IoVec {
        pub base: *mut u8,
        pub len: usize,
    }
}

/// In-memory 4 KiB block device backing `makepad_os_core::store::Store` for host VFS tests.
pub struct MemDisk {
    pub bytes: Vec<u8>,
}

/// A device fault the next store commit on this thread meets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskFault {
    None,
    /// The first flush fails, before any superblock is written.
    FirstFlush,
    /// The superblock write fails and never lands.
    SuperblockLost,
    /// The superblock write lands and the flush after it fails.
    FlushAfterSuperblock,
}

std::thread_local! {
    pub static DISK_FAULT: core::cell::Cell<DiskFault> = const { core::cell::Cell::new(DiskFault::None) };
    static SUPERBLOCK_WRITTEN: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Blocks 0 and 1 hold the store's two superblocks.
fn superblock_write(start_block: u64, buf: &[u8]) -> bool {
    start_block < 2 && buf.len() == STORE_BLOCK_SIZE
}

impl MemDisk {
    pub fn new(blocks: usize) -> Self {
        Self { bytes: vec![0u8; blocks * STORE_BLOCK_SIZE] }
    }
}

impl BlockDevice for MemDisk {
    fn block_count(&self) -> u64 {
        (self.bytes.len() / STORE_BLOCK_SIZE) as u64
    }
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let off = start_block as usize * STORE_BLOCK_SIZE;
        if buf.len() % STORE_BLOCK_SIZE != 0 || off + buf.len() > self.bytes.len() {
            return Err(HalError::Io);
        }
        buf.copy_from_slice(&self.bytes[off..off + buf.len()]);
        Ok(())
    }
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        let off = start_block as usize * STORE_BLOCK_SIZE;
        if buf.len() % STORE_BLOCK_SIZE != 0 || off + buf.len() > self.bytes.len() {
            return Err(HalError::Io);
        }
        if superblock_write(start_block, buf) {
            if DISK_FAULT.get() == DiskFault::SuperblockLost {
                DISK_FAULT.set(DiskFault::None);
                return Err(HalError::Io);
            }
            SUPERBLOCK_WRITTEN.set(true);
        }
        self.bytes[off..off + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), HalError> {
        let after_superblock = SUPERBLOCK_WRITTEN.replace(false);
        match DISK_FAULT.get() {
            DiskFault::FirstFlush => {}
            DiskFault::FlushAfterSuperblock if after_superblock => {}
            _ => return Ok(()),
        }
        DISK_FAULT.set(DiskFault::None);
        Err(HalError::Io)
    }
}

pub struct TestStoreState {
    pub disk: MemDisk,
    pub ws: Vec<u8>,
    next_handle: u64,
    pub direct_maps: bool,
    snapshots: BTreeMap<u64, (Vec<u8>, u64)>,
    pub counts: StoreCounts,
}

#[derive(Copy, Clone, Default)]
pub struct StoreCounts {
    pub gets: usize,
    pub lists: usize,
    pub gets_with_buffer: usize,
    pub opens: usize,
    pub range_calls: usize,
    pub range_bytes: usize,
    pub last_range_len: usize,
    pub map_calls: usize,
}

pub fn store_counts() -> StoreCounts { TEST_STORE.lock().unwrap().as_ref().unwrap().counts }

pub fn open_handles() -> usize { TEST_STORE.lock().unwrap().as_ref().unwrap().snapshots.len() }

pub static TEST_STORE: Mutex<Option<TestStoreState>> = Mutex::new(None);
static STORE_SEQ: AtomicU64 = AtomicU64::new(1);
static STORE_SOURCE_SEQ: AtomicU64 = AtomicU64::new(1);
extern "C" fn pal_store_seq() -> u64 { STORE_SEQ.load(Ordering::Acquire) }
extern "C" fn pal_store_source_seq() -> u64 { STORE_SOURCE_SEQ.load(Ordering::Acquire) }
pub static TEST_SERIAL: Mutex<()> = Mutex::new(());

/// The kernel's pool holds, in a list the abi's rules can grow.
pub struct MockHolds(Vec<StoreHoldRecord>);

impl StoreHoldList for MockHolds {
    fn records(&self) -> &[StoreHoldRecord] { &self.0 }
    fn records_mut(&mut self) -> &mut [StoreHoldRecord] { &mut self.0 }
    fn push(&mut self, record: StoreHoldRecord) -> Result<(), i32> {
        self.0.try_reserve(1).map_err(|_| -ENOMEM)?;
        self.0.push(record);
        Ok(())
    }
    fn swap_remove(&mut self, index: usize) { self.0.swap_remove(index); }
}

/// Taken after `TEST_STORE` where both are held, as the kernel takes its holds inside the store lock.
static HOLDS: Mutex<StoreHolds<MockHolds>> = Mutex::new(StoreHolds::new(MockHolds(Vec::new())));
fn holds() -> std::sync::MutexGuard<'static, StoreHolds<MockHolds>> { HOLDS.lock().unwrap_or_else(PoisonError::into_inner) }

/// JIT code ranges `code_publish_sync` accepts, `(base, len)`.
static CODE_RANGES: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
std::thread_local! {
    /// The errno the next `code_publish_sync` on this thread fails with, after its range check.
    pub static CODE_SYNC_ERRNO: core::cell::Cell<i32> = const { core::cell::Cell::new(0) };
}

pub fn add_code_range(base: u64, len: u64) { CODE_RANGES.lock().unwrap().push((base, len)); }

/// The bytes at `ptr`, none when `len` is 0 (where `ptr` may be null).
unsafe fn raw<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 { &[] } else { core::slice::from_raw_parts(ptr, len) }
}

pub fn install_fresh_store(blocks: usize) {
    let mut disk = MemDisk::new(blocks);
    let mut ws = vec![0u8; workspace_len(blocks as u64)];
    Store::format(&mut disk, &mut ws).unwrap();
    install_disk(disk, ws);
}

pub fn remount() {
    let disk = TEST_STORE.lock().unwrap().take().unwrap().disk;
    let mut ws = vec![0; workspace_len(disk.block_count())];
    let mut disk = disk;
    Store::mount(&mut disk, &mut ws).unwrap();
    install_disk(disk, ws);
    super::mount_home().unwrap();
}

fn install_disk(disk: MemDisk, ws: Vec<u8>) {
    crate::heap::clear_file_maps_for_test();
    *super::PERSIST_NS.lock() = super::Namespace { recover: true, seeded: false };
    super::BOOT_SECS.store(0, Ordering::Relaxed);
    // Reset global VFS state cleanly for the test.
    {
        let mut fs = super::FS.lock();
        fs.fds.clear();
        fs.ram.clear();
        fs.dir_mtimes.clear();
        fs.cwd.clear();
    }
    let mut slot = TEST_STORE.lock().unwrap();
    *slot = Some(TestStoreState {
        disk, ws, next_handle: 1,
        direct_maps: false, snapshots: BTreeMap::new(), counts: StoreCounts::default(),
    });
    STORE_SEQ.fetch_add(1, Ordering::Release);
    STORE_SOURCE_SEQ.fetch_add(1, Ordering::Release);
    drop(slot);
    *holds() = StoreHolds::new(MockHolds(Vec::new()));
    stages().clear();
    super::POOL_NAMESPACES.lock().clear();
    CODE_RANGES.lock().unwrap().clear();
    DISK_FAULT.set(DiskFault::None);
    SUPERBLOCK_WRITTEN.set(false);
    CODE_SYNC_ERRNO.set(0);
    *super::MIRROR.write() = None;
    *super::GIT_MOUNT.write() = None;
    for (_, _, slot) in super::NESTED_GIT { *slot.write() = None; }
    super::GIT_MOUNT_TRIED.store(false, Ordering::Release);
    super::GIT_MOUNT_GEN.store(0, Ordering::Release);
    *super::BOOT_ID_CACHE.lock() = None;
    super::mnt::clear_all_mounts();
    unsafe {
        *super::STD_ONCE.get() = 0;
        *super::STD_BUNDLE.get() = None;
    }
    set_errno(0);
}

pub fn with_store<R>(f: impl FnOnce(&mut Store<'_, &mut MemDisk>) -> R) -> R {
    let mut guard = TEST_STORE.lock().unwrap();
    let st = guard.as_mut().expect("test store installed");
    let mut store = Store::mount(&mut st.disk, &mut st.ws).unwrap();
    let before = (store.superblock().generation, store.source_generation());
    let result = f(&mut store);
    let after = (store.superblock().generation, store.source_generation());
    if after.0 != before.0 { STORE_SEQ.fetch_add(after.0 - before.0, Ordering::Release); }
    if after.1 != before.1 { STORE_SOURCE_SEQ.fetch_add(after.1 - before.1, Ordering::Release); }
    result
}

pub fn tamper_disk_byte(byte_offset: usize) {
    let mut guard = TEST_STORE.lock().unwrap();
    let st = guard.as_mut().expect("test store installed");
    st.disk.bytes[byte_offset] ^= 0x55;
}

extern "C" fn pal_store_get(key: *const u8, key_len: usize, out: *mut u8, cap: usize) -> i64 {
    let k = unsafe { core::slice::from_raw_parts(key, key_len) };
    {
        let mut slot = TEST_STORE.lock().unwrap();
        let counts = &mut slot.as_mut().unwrap().counts;
        counts.gets += 1;
        counts.gets_with_buffer += usize::from(cap > 0);
    }
    with_store(|store| match store.stat_kv(k) {
        Ok(Some(rec)) => {
            let len = rec.byte_len as usize;
            if cap == 0 || cap < len {
                return len as i64;
            }
            let dst = unsafe { core::slice::from_raw_parts_mut(out, len) };
            match store.get_kv(k, dst) {
                Ok(n) => n as i64,
                Err(_) => -i64::from(EIO),
            }
        }
        Ok(None) => -i64::from(ENOENT),
        Err(_) => -i64::from(EIO),
    })
}

std::thread_local! {
    pub static PUT_ERRNO: core::cell::Cell<i32> = const { core::cell::Cell::new(0) };
    pub static LIST_ERRNO: core::cell::Cell<i32> = const { core::cell::Cell::new(0) };
    pub static BEFORE_PUT: core::cell::Cell<Option<Box<dyn FnOnce()>>> = const { core::cell::Cell::new(None) };
    pub static RANGE_ERRNO: core::cell::Cell<i32> = const { core::cell::Cell::new(0) };
    pub static BEFORE_SRC_LIST: core::cell::Cell<Option<fn()>> = const { core::cell::Cell::new(None) };
}

extern "C" fn pal_store_put(key: *const u8, key_len: usize, data: *const u8, data_len: usize) -> i32 {
    pal_store_put_ident(key, key_len, data, data_len, core::ptr::null_mut())
}

extern "C" fn pal_store_put_ident(key: *const u8, key_len: usize, data: *const u8, data_len: usize, out: *mut u64) -> i32 {
    let k = unsafe { core::slice::from_raw_parts(key, key_len) };
    if let Some(hook) = BEFORE_PUT.take() { hook(); }
    let err = PUT_ERRNO.with(|e| e.replace(0));
    if err != 0 { return -err; }
    let v = unsafe { core::slice::from_raw_parts(data, data_len) };
    let mut guard = TEST_STORE.lock().unwrap();
    let st = guard.as_mut().unwrap();
    let mut store = Store::mount(&mut st.disk, &mut st.ws).unwrap();
    let protected = holds().protects(k);
    let exists = protected && matches!(store.stat_kv(k), Ok(Some(_)));
    if let Err(e) = holds().check_put(k, exists) { return e; }
    match store.put_kv_ident(k, v) {
        Ok(ident) => {
            STORE_SEQ.fetch_add(1, Ordering::Release);
            if makepad_os_core::store::affects_sources(k) { STORE_SOURCE_SEQ.fetch_add(1, Ordering::Release); }
            if !out.is_null() { unsafe { out.write(ident); } }
            0
        }
        Err(HalError::NoSpace) => -ENOSPC,
        Err(_) => -EIO,
    }
}

extern "C" fn pal_store_kv_stat(key: *const u8, key_len: usize, len: *mut u64, ident: *mut u64) -> i32 {
    let key = unsafe { core::slice::from_raw_parts(key, key_len) };
    with_store(|s| match s.snapshot_kv(key) {
        Ok(snap) => {
            if !len.is_null() { unsafe { len.write(u64::from(snap.byte_len)); } }
            if !ident.is_null() { unsafe { ident.write(snap.ident()); } }
            0
        }
        Err(HalError::NotFound) => -ENOENT,
        Err(_) => -EIO,
    })
}

extern "C" fn pal_store_kv_open(key: *const u8, key_len: usize, out: *mut StoreKvSnap) -> i32 {
    let key = unsafe { core::slice::from_raw_parts(key, key_len) };
    let mut guard = TEST_STORE.lock().unwrap();
    let st = guard.as_mut().unwrap();
    st.counts.opens += 1;
    let mut store = Store::mount(&mut st.disk, &mut st.ws).unwrap();
    let snap = match store.snapshot_kv(key) {
        Ok(snap) => snap,
        Err(HalError::NotFound) => return -ENOENT,
        Err(_) => return -EIO,
    };
    if st.snapshots.len() == 64 { return -ENOMEM; }
    let mut bytes = vec![0; snap.byte_len as usize];
    if store.get_kv(key, &mut bytes).is_err() { return -EIO; }
    let ident = snap.ident();
    let handle = st.next_handle;
    st.next_handle += 1;
    unsafe { out.write(StoreKvSnap { handle, ident, byte_len: bytes.len() as u64 }); }
    st.snapshots.insert(handle, (bytes, ident));
    0
}

extern "C" fn pal_store_read_kv_range(handle: u64, off: u64, out: *mut u8, len: usize) -> i64 {
    let err = RANGE_ERRNO.replace(0);
    if err != 0 { return -i64::from(err); }
    let mut guard = TEST_STORE.lock().unwrap();
    let st = guard.as_mut().unwrap();
    st.counts.range_calls += 1;
    st.counts.last_range_len = len;
    let Some((bytes, _)) = st.snapshots.get(&handle) else { return -i64::from(EBADF) };
    let start = off.min(bytes.len() as u64) as usize;
    let n = len.min(bytes.len() - start);
    if n != 0 { unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr().add(start), out, n) }; }
    st.counts.range_bytes += n;
    n as i64
}

extern "C" fn pal_vm_map_store_kv(handle: u64, off: u64, len: usize, prot: u32, flags: u32, hint: u64) -> u64 {
    let data = {
        let mut store = TEST_STORE.lock().unwrap();
        let st = store.as_mut().unwrap();
        st.counts.map_calls += 1;
        if !st.direct_maps { return 0; }
        let Some((bytes, _)) = st.snapshots.get(&handle) else { return 0 };
        bytes.get(off as usize..).unwrap_or_default().to_vec()
    };
    let va = stub_vm_map(hint, len, prot, flags);
    if va != 0 {
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), va as *mut u8, len.min(data.len())) };
    }
    va
}

extern "C" fn pal_store_kv_close(handle: u64) -> i32 {
    if TEST_STORE.lock().unwrap().as_mut().unwrap().snapshots.remove(&handle).is_some() { 0 } else { -EBADF }
}

extern "C" fn pal_store_delete(key: *const u8, key_len: usize) -> i32 {
    let k = unsafe { core::slice::from_raw_parts(key, key_len) };
    with_store(|store| {
        if let Err(e) = holds().check_delete(k) { return e; }
        delete_status(store.delete_kv(k))
    })
}

extern "C" fn pal_store_delete_prefix(prefix: *const u8, prefix_len: usize) -> i64 {
    let prefix = unsafe { raw(prefix, prefix_len) };
    with_store(|store| {
        if let Err(e) = holds().check_delete_prefix(prefix) { return i64::from(e); }
        store.delete_prefix(prefix).map_or(-i64::from(EIO), i64::from)
    })
}

fn delete_status(result: Result<(), HalError>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(HalError::NotFound) => -ENOENT,
        Err(_) => -EIO,
    }
}

extern "C" fn pal_store_compare_publish(key: *const u8, key_len: usize, expected: *const u8, candidate: *const u8, source_seq: u64, out: *mut StorePublishResult) -> i32 {
    let key = unsafe { raw(key, key_len) };
    let expected = (!expected.is_null()).then(|| unsafe { core::slice::from_raw_parts(expected, PAL_SELECTOR_LEN) });
    let candidate = unsafe { core::slice::from_raw_parts(candidate, PAL_SELECTOR_LEN) };
    let mut result = StorePublishResult::ZERO;
    let status = with_store(|s| {
        if let Err(e) = holds().protect(key) { return e; }
        result.source_seq = STORE_SOURCE_SEQ.load(Ordering::Acquire);
        let fence = store_source_fence(source_seq, result.source_seq, s.source_generation());
        publish_status(s.compare_put_selector(key, expected, fence, candidate), key, &mut result)
    });
    // The next call mounts again, and so may read either generation.
    if status == STORE_PUBLISH_INDETERMINATE { STORE_SEQ.fetch_add(1, Ordering::Release); }
    result.store_seq = STORE_SEQ.load(Ordering::Acquire);
    if status >= 0 && !out.is_null() { unsafe { out.write_unaligned(result) }; }
    status
}

fn publish_status(outcome: Result<PublishOutcome, PoolError>, key: &[u8], result: &mut StorePublishResult) -> i32 {
    match outcome {
        Ok(PublishOutcome::Committed { generation }) => {
            holds().published(key);
            result.generation = generation;
            STORE_PUBLISH_COMMITTED
        }
        Ok(PublishOutcome::Unchanged { observed }) => {
            if let Some(bytes) = observed.and_then(|selector| selector.encode().ok()) {
                result.observed = bytes;
                result.observed_len = PAL_SELECTOR_LEN as u32;
            }
            STORE_PUBLISH_MISMATCH
        }
        Ok(PublishOutcome::Unknown) => {
            holds().published(key);
            STORE_PUBLISH_INDETERMINATE
        }
        Err(PoolError::Wire(_)) => -EBADMSG,
        Err(PoolError::NoSpace) => -ENOSPC,
        Err(PoolError::ReadOnly) => -EROFS,
        Err(_) => -EIO,
    }
}

extern "C" fn pal_store_hold(kind: u32, pool: *const u8, pool_len: usize, key: *const u8, key_len: usize, out: *mut StoreHold) -> i32 {
    let (pool, key) = unsafe { (raw(pool, pool_len), raw(key, key_len)) };
    if let Err(e) = store_pool_namespace(pool) { return e; }
    if out.is_null() { return -EFAULT; }
    let mut hold = StoreHold::ZERO;
    let taken = with_store(|s| {
        if matches!(kind, STORE_HOLD_LEASE | STORE_HOLD_COLLECT) {
            match s.stat_kv(pool) {
                Ok(Some(rec)) if rec.byte_len as usize == PAL_SELECTOR_LEN => {
                    match s.get_kv(pool, &mut hold.selector) {
                        Ok(_) => {}
                        Err(HalError::Corrupt) => return Err(-EBADMSG),
                        Err(_) => return Err(-EIO),
                    }
                    if SelectorV2::decode(&hold.selector).is_err() { return Err(-EBADMSG); }
                    hold.selector_len = PAL_SELECTOR_LEN as u32;
                }
                Ok(Some(_)) => return Err(-EBADMSG),
                Ok(None) if kind == STORE_HOLD_LEASE => return Err(-ENOENT),
                Ok(None) => {}
                Err(_) => return Err(-EIO),
            }
        }
        let bytes = if kind == STORE_HOLD_LEASE { &hold.selector[..] } else { key };
        holds().hold(kind, pool, bytes)
    });
    match taken {
        Ok(handle) => {
            hold.handle = handle;
            unsafe { out.write_unaligned(hold) };
            0
        }
        Err(e) => e,
    }
}

extern "C" fn pal_store_release(handle: u64) -> i32 {
    holds().release(handle).err().unwrap_or(0)
}

extern "C" fn pal_store_list_holds(pool: *const u8, pool_len: usize, out: *mut u8, cap: usize) -> i64 {
    let pool = unsafe { raw(pool, pool_len) };
    let holds = holds();
    let need = match holds.list(pool, &mut []) { Ok(n) => n, Err(e) => return i64::from(e) };
    if need == 0 || need > cap { return need as i64; }
    let dst = unsafe { core::slice::from_raw_parts_mut(out, need) };
    holds.list(pool, dst).map_or_else(i64::from, |n| n as i64)
}

extern "C" fn pal_store_collect_delete(handle: u64, key: *const u8, key_len: usize) -> i32 {
    let k = unsafe { raw(key, key_len) };
    with_store(|store| {
        if let Err(e) = holds().check_collect_delete(handle, k) { return e; }
        delete_status(store.delete_kv(k))
    })
}

/// An open `store_stage_*` stream. The mock store mounts for each call, so a stream gathers its
/// bytes here and is put at close; the kernel streams into reserved blocks (`os/core` tests that).
struct MockStage {
    handle: u64,
    key: Vec<u8>,
    len: u64,
    bytes: Vec<u8>,
}

/// Taken alone: never across `TEST_STORE`.
static STAGES: Mutex<Vec<MockStage>> = Mutex::new(Vec::new());
static NEXT_STAGE: AtomicU64 = AtomicU64::new(1);
fn stages() -> std::sync::MutexGuard<'static, Vec<MockStage>> { STAGES.lock().unwrap_or_else(PoisonError::into_inner) }

/// The streams open now, for tests that check none is left behind.
pub fn open_stage_streams() -> usize { stages().len() }

extern "C" fn pal_store_stage_open(key: *const u8, key_len: usize, total_len: u64, out_handle: *mut u64) -> i32 {
    let key = unsafe { raw(key, key_len) };
    if !key.starts_with(PAL_POOL_ROOT) || total_len > u64::from(u32::MAX) { return -EINVAL; }
    if stages().len() == PAL_STAGE_STREAMS { return -EAGAIN; }
    let refused = with_store(|s| match s.stat_kv(key) {
        Ok(Some(_)) => Some(-EEXIST),
        Ok(None) => holds().check_put(key, false).err(),
        Err(_) => Some(-EIO),
    });
    if let Some(e) = refused { return e; }
    let mut stages = stages();
    if stages.len() == PAL_STAGE_STREAMS { return -EAGAIN; }
    let handle = NEXT_STAGE.fetch_add(1, Ordering::Relaxed);
    stages.push(MockStage { handle, key: key.to_vec(), len: total_len, bytes: Vec::new() });
    unsafe { out_handle.write_unaligned(handle) };
    0
}

extern "C" fn pal_store_stage_write(handle: u64, data: *const u8, len: usize) -> i32 {
    let data = unsafe { raw(data, len) };
    let mut stages = stages();
    let Some(i) = stages.iter().position(|s| s.handle == handle) else { return -EBADF };
    let stage = &mut stages[i];
    let end = stage.bytes.len() as u64 + len as u64;
    let whole = stage.bytes.len() % STORE_BLOCK_SIZE == 0 && (len % STORE_BLOCK_SIZE == 0 || end == stage.len);
    if len > PAL_STAGE_CHUNK_MAX || end > stage.len || !whole {
        stages.swap_remove(i);
        return -EINVAL;
    }
    stage.bytes.extend_from_slice(data);
    0
}

extern "C" fn pal_store_stage_close(handle: u64, commit: u32, out_ident: *mut u64) -> i32 {
    let stage = {
        let mut stages = stages();
        let Some(i) = stages.iter().position(|s| s.handle == handle) else { return -EBADF };
        stages.swap_remove(i)
    };
    if commit == 0 { return 0; }
    if stage.bytes.len() as u64 != stage.len { return -EINVAL; }
    let created = with_store(|s| {
        match s.stat_kv(&stage.key) {
            Ok(Some(_)) => return Err(-EEXIST),
            Ok(None) => holds().check_put(&stage.key, false)?,
            Err(_) => return Err(-EIO),
        }
        s.put_kv_ident(&stage.key, &stage.bytes).map_err(|e| if e == HalError::NoSpace { -ENOSPC } else { -EIO })
    });
    match created {
        Ok(ident) => {
            if !out_ident.is_null() { unsafe { out_ident.write_unaligned(ident) }; }
            0
        }
        Err(e) => e,
    }
}

/// The host never executes what a test publishes: the range check and the injected failure are
/// all there is to it.
extern "C" fn pal_code_publish_sync(rx_addr: u64, len: usize) -> i32 {
    let end = match code_publish_end(rx_addr, len) { Ok(end) => end, Err(e) => return e };
    if !CODE_RANGES.lock().unwrap().iter().any(|&(base, n)| rx_addr >= base && end <= base + n) { return -EFAULT; }
    match CODE_SYNC_ERRNO.replace(0) {
        0 => 0,
        errno => -errno,
    }
}

extern "C" fn pal_code_publish_caps() -> u32 { PAL_CODE_SYNC_CHECKED }

extern "C" fn pal_store_list(prefix: *const u8, prefix_len: usize, out: *mut u8, cap: usize) -> i64 {
    TEST_STORE.lock().unwrap().as_mut().unwrap().counts.lists += 1;
    let p = unsafe { core::slice::from_raw_parts(prefix, prefix_len) };
    let err = LIST_ERRNO.take();
    if err != 0 { return -i64::from(err); }
    if p == b"/src/" {
        if let Some(commit) = BEFORE_SRC_LIST.take() { commit(); }
    }
    with_store(|store| {
        let mut buf = Vec::new();
        if store.for_each_kv(p, |rec| {
            buf.extend_from_slice(rec.key());
            buf.push(0);
        }).is_err() {
            return -i64::from(EIO);
        }
        if cap >= buf.len() && !buf.is_empty() {
            unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), out, buf.len()) };
        }
        buf.len() as i64
    })
}

extern "C" fn pal_store_alloc_ext(id: u64, bytes: u64, align_2m: u32, kind: u8, out_lba: *mut u64) -> i32 {
    with_store(|store| match store.alloc_extent(id, bytes, align_2m != 0, kind) {
        Ok(e) => {
            unsafe { *out_lba = e.start_block };
            0
        }
        Err(HalError::NoSpace) => -ENOSPC,
        Err(_) => -EIO,
    })
}

extern "C" fn pal_store_read_ext(start_lba: u64, dst: *mut u8, bytes: usize) -> i32 {
    let mut guard = TEST_STORE.lock().unwrap();
    let Some(st) = guard.as_mut() else { return -EIO };
    let out = unsafe { core::slice::from_raw_parts_mut(dst, bytes) };
    match st.disk.read_blocks(start_lba, out) {
        Ok(()) => 0,
        Err(_) => -EIO,
    }
}

extern "C" fn pal_store_find_extent(id: u64, out_lba: *mut u64, out_blocks: *mut u64, out_byte_len: *mut u64) -> i32 {
    with_store(|store| match store.find_extent(id) {
        Ok(Some(e)) => {
            unsafe {
                *out_lba = e.start_block;
                *out_blocks = e.block_count;
                *out_byte_len = e.byte_len;
            }
            0
        }
        Ok(None) => -ENOENT,
        Err(_) => -EIO,
    })
}

extern "C" fn stub_wx_reserve(_: u64, _: usize, _: usize, _: *mut u64) -> u64 { 0 }
extern "C" fn stub_wx_protect(_: u64, _: usize, _: u8) -> i32 { 0 }
extern "C" fn stub_wx_retire(_: u64, _: usize, _: usize) {}
extern "C" fn stub_icache(_: u64, _: usize) {}
/// What `vm_map_anon` handed out: page-aligned zeroed memory, by start and length, so a
/// `vm_unmap` of the same range gives it back.
static VM_REGIONS: Mutex<Vec<(u64, usize, Layout)>> = Mutex::new(Vec::new());

// Use the host's page tables to observe ordinary writes in the PAL test.
// The mock owns the entire page-aligned payload, not the allocator metadata.
#[cfg(target_os = "linux")]
extern "C" {
    fn getpagesize() -> c_int;
    fn madvise(addr: *mut core::ffi::c_void, len: usize, advice: c_int) -> c_int;
    fn mincore(addr: *mut core::ffi::c_void, len: usize, out: *mut u8) -> c_int;
}

extern "C" fn stub_vm_mincore(addr: u64, len: u64, out: *mut u8, out_len: u64) -> i32 {
    let page = pal().page_size;
    let pages = match makepad_os_core::abi::mincore_pages(addr, len, out, out_len, page) {
        Err(e) => return e,
        Ok(0) => return 0,
        Ok(n) => n,
    };
    let regions = VM_REGIONS.lock().unwrap_or_else(PoisonError::into_inner);
    if !regions.iter().any(|&(start, size, _)| start <= addr && addr + pages * page <= start + size as u64) {
        return -ENOMEM;
    }
    #[cfg(target_os = "linux")]
    if page == unsafe { getpagesize() } as u64 {
        // SAFETY: the backing is locked. The host checks the caller's vector
        // and returns EFAULT for an inaccessible destination.
        if unsafe { mincore(addr as *mut _, len as usize, out) } == 0 { return 0; }
        return -std::io::Error::last_os_error().raw_os_error().unwrap_or(EFAULT);
    }
    -ENOSYS
}
/// A test's calls in `vm_map_anon` and in `vm_unmap` (`set_vm_hooks`).
static VM_HOOKS: Mutex<(Option<fn()>, Option<fn()>)> = Mutex::new((None, None));
static VM_MAP_CALLS: AtomicUsize = AtomicUsize::new(0);
static VM_UNMAP_CALLS: AtomicUsize = AtomicUsize::new(0);
static VM_UNMAP_RELEASED: AtomicUsize = AtomicUsize::new(0);
pub static LAST_PROTECT: Mutex<(u64, usize, u32)> = Mutex::new((0, 0, 0));

/// `vm_map_anon` calls, `vm_unmap` calls, and the unmaps that gave a whole mapping back.
pub fn vm_counts() -> [usize; 3] {
    [&VM_MAP_CALLS, &VM_UNMAP_CALLS, &VM_UNMAP_RELEASED].map(|n| n.load(Ordering::Relaxed))
}

/// Takes the hooks out again when it goes, panics included.
pub struct VmHooks(());

impl Drop for VmHooks {
    fn drop(&mut self) {
        *VM_HOOKS.lock().unwrap_or_else(PoisonError::into_inner) = (None, None);
    }
}

/// Runs `map` in every `vm_map_anon` and `unmap` in every `vm_unmap`, with no lock of the
/// stubs held, until the returned guard goes.
pub fn set_vm_hooks(map: Option<fn()>, unmap: Option<fn()>) -> VmHooks {
    *VM_HOOKS.lock().unwrap_or_else(PoisonError::into_inner) = (map, unmap);
    VmHooks(())
}

extern "C" fn stub_vm_map(hint: u64, len: usize, prot: u32, flags: u32) -> u64 {
    VM_MAP_CALLS.fetch_add(1, Ordering::Relaxed);
    let hook = VM_HOOKS.lock().unwrap_or_else(PoisonError::into_inner).0;
    if let Some(hook) = hook {
        hook();
    }
    stub_map_bytes(hint, len, flags, &[], prot == 0)
}

pub static LAST_COPY: Mutex<(u64, usize, u32)> = Mutex::new((0, 0, 0));

extern "C" fn stub_vm_map_copy(hint: u64, len: usize, prot: u32, flags: u32, src: *const u8, src_len: usize) -> u64 {
    if !makepad_os_core::abi::valid_map_copy(len, prot, flags, src, src_len) { return 0; }
    let mut bytes = Vec::new();
    if bytes.try_reserve_exact(src_len).is_err() { return 0; }
    if src_len != 0 { bytes.extend_from_slice(unsafe { core::slice::from_raw_parts(src, src_len) }); }
    let va = stub_map_bytes(hint, len, flags, &bytes, false);
    if va != 0 { *LAST_COPY.lock().unwrap() = (va, len, prot); }
    va
}

fn stub_map_bytes(hint: u64, len: usize, flags: u32, bytes: &[u8], reserve: bool) -> u64 {
    let page = pal().page_size as usize;
    let Some(layout) = len.max(1).checked_next_multiple_of(page).and_then(|size| Layout::from_size_align(size, page).ok()) else { return 0 };
    let mut regions = VM_REGIONS.lock().unwrap_or_else(PoisonError::into_inner);
    let fixed = flags & (PAL_MAP_FIXED | PAL_MAP_FIXED_NOREPLACE | PAL_MAP_DECOMMIT) != 0;
    let mut within_backing = false;
    if fixed {
        let Some(end) = hint.checked_add(layout.size() as u64) else { return 0 };
        if hint == 0 || hint % page as u64 != 0 { return 0; }
        for (base, mapped, backing) in &mut *regions {
            let live_end = *base + *mapped as u64;
            let backing_end = *base + backing.size() as u64;
            if hint >= backing_end || end <= *base { continue; }
            if hint < *base || hint > live_end || end > backing_end { return 0; }
            if hint < live_end && flags == PAL_MAP_FIXED_NOREPLACE { return 0; }
            if end > live_end && flags & PAL_MAP_DECOMMIT != 0 { return 0; }
            // A shrink retains the host allocation. Its vacant suffix can be
            // mapped again, including with NOREPLACE.
            *mapped = (*mapped).max((end - *base) as usize);
            within_backing = true;
            break;
        }
    }
    let base = if within_backing { hint } else {
        if flags & PAL_MAP_DECOMMIT != 0 { return 0; }
        // SAFETY: PROT_NONE reservations are inaccessible until the mock
        // fault fills each page with vm_map_copy. Avoid touching sparse holes.
        let base = unsafe {
            if reserve { std::alloc::alloc(layout) } else { std::alloc::alloc_zeroed(layout) }
        } as u64;
        if base == 0 { return 0; }
        if fixed && base != hint {
            unsafe { std::alloc::dealloc(base as *mut u8, layout); }
            return 0;
        }
        regions.push((base, layout.size(), layout));
        base
    };
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), base as *mut u8, bytes.len());
        #[cfg(target_os = "linux")]
        if bytes.is_empty() && page == getpagesize() as usize && (flags & PAL_MAP_DECOMMIT != 0 || !within_backing) {
            // SAFETY: discard only whole pages in this owned allocation. Writing
            // zeroes here would itself make the pages resident.
            if madvise(base as *mut _, layout.size(), 4) == 0 { return base; }
        }
        if within_backing {
            core::ptr::write_bytes((base as *mut u8).add(bytes.len()), 0, layout.size() - bytes.len());
        }
    }
    base
}
extern "C" fn stub_vm_unmap(addr: u64, len: usize) -> i32 {
    VM_UNMAP_CALLS.fetch_add(1, Ordering::Relaxed);
    let hook = VM_HOOKS.lock().unwrap_or_else(PoisonError::into_inner).1;
    if let Some(hook) = hook {
        hook();
    }
    let Some(len) = len.checked_next_multiple_of(pal().page_size as usize) else { return -EINVAL };
    let region = {
        let mut regions = VM_REGIONS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = regions.iter().position(|&(base, mapped, _)| base == addr && mapped == len) {
            Some(regions.swap_remove(at))
        } else {
            // A shrink releases the tail logically; deallocate the original Layout
            // when the remaining prefix is unmapped.
            for (base, mapped, _) in regions.iter_mut() {
                if addr > *base && addr.checked_add(len as u64) == base.checked_add(*mapped as u64) {
                    *mapped = (addr - *base) as usize;
                    break;
                }
            }
            None
        }
    };
    if let Some((base, _, layout)) = region {
        VM_UNMAP_RELEASED.fetch_add(1, Ordering::Relaxed);
        unsafe { std::alloc::dealloc(base as *mut u8, layout) };
    }
    0
}
extern "C" fn stub_vm_protect(addr: u64, len: usize, prot: u32) -> i32 {
    *LAST_PROTECT.lock().unwrap() = (addr, len, prot);
    0
}
extern "C" fn stub_vm_arena() -> u64 { 0 }
extern "C" fn stub_heap_alloc(_: usize, _: usize) -> *mut u8 { core::ptr::null_mut() }
extern "C" fn stub_heap_dealloc(_: *mut u8, _: usize, _: usize) {}
extern "C" fn stub_heap_realloc(_: *mut u8, _: usize, _: usize, _: usize) -> *mut u8 { core::ptr::null_mut() }
extern "C" fn stub_thread_spawn(_: extern "C" fn(*mut u8), _: *mut u8, _: usize, _: u32) -> u64 { 0 }
extern "C" fn stub_thread_join(_: u64) -> i32 { 0 }
extern "C" fn stub_thread_detach(_: u64) -> i32 { 0 }
extern "C" fn stub_thread_cur() -> u64 { 1 }
extern "C" fn stub_thread_yield() {
    THREAD_YIELDS.fetch_add(1, Ordering::Relaxed);
    std::thread::yield_now();
}
extern "C" fn stub_thread_set_name(_: *const u8, _: usize) {}
extern "C" fn stub_thread_get_name(_: u64, _: *mut u8, _: usize) -> usize { 0 }
extern "C" fn stub_thread_kick(_: u64) -> i32 { 0 }
extern "C" fn stub_thread_is_rt() -> u32 { 0 }
std::thread_local! {
    /// What the calling thread's `futex_wait`s fail with; 0: they work.
    pub static FUTEX_ERRNO: core::cell::Cell<i32> = const { core::cell::Cell::new(0) };
}
static FUTEX_WAITS: AtomicUsize = AtomicUsize::new(0);
static FUTEX_WAKES: AtomicUsize = AtomicUsize::new(0);
static THREAD_YIELDS: AtomicUsize = AtomicUsize::new(0);
static FUTEX_EINTRS: AtomicUsize = AtomicUsize::new(0);
static SIGNALS_DELIVERED: AtomicUsize = AtomicUsize::new(0);

/// The kernel's futex queue and kick flags, behind one lock as the kernel's are.
struct Parking {
    /// `(word, its sleeper's wake-up, the sleeper)`.
    waiters: Vec<(usize, Arc<Condvar>, ThreadId)>,
    /// Kicked threads whose kick no `futex_wait` has taken yet (`kick.swap(false)`).
    kicked: Vec<ThreadId>,
    /// Threads with a signal raised and not yet handled.
    signals: Vec<ThreadId>,
}

static WAITERS: Mutex<Parking> = Mutex::new(Parking { waiters: Vec::new(), kicked: Vec::new(), signals: Vec::new() });
static PARKED: Condvar = Condvar::new();

pub fn pal_counts() -> [usize; 3] {
    [&FUTEX_WAITS, &FUTEX_WAKES, &THREAD_YIELDS].map(|n| n.load(Ordering::Relaxed))
}

/// How many `futex_wait`s a kick ended with `EINTR`.
pub fn futex_eintrs() -> usize {
    FUTEX_EINTRS.load(Ordering::Relaxed)
}

/// How many raised signals had their handler run.
pub fn signals_delivered() -> usize {
    SIGNALS_DELIVERED.load(Ordering::Relaxed)
}

/// `pthread_kill`: raises a signal for `thread` and kicks it. A sleeper wakes at once
/// with `EINTR`; a thread that is not asleep takes the kick at its next `futex_wait`.
pub fn kick(thread: ThreadId) {
    let mut parking = WAITERS.lock().unwrap();
    parking.signals.push(thread);
    parking.kicked.push(thread);
    if let Some(at) = parking.waiters.iter().position(|(_, _, t)| *t == thread) {
        parking.waiters.remove(at).1.notify_one();
    }
}

/// Kicks the calling thread when a signal is raised for it.
fn kick_for_pending() {
    let me = std::thread::current().id();
    let mut parking = WAITERS.lock().unwrap();
    if parking.signals.contains(&me) { parking.kicked.push(me); }
}

/// Takes one signal raised for the calling thread (`run_pending`): whether there was one.
/// The kernel's lock is released before its handler runs.
fn deliver_pending_signal() -> bool {
    let me = std::thread::current().id();
    let mut parking = WAITERS.lock().unwrap();
    let Some(at) = parking.signals.iter().position(|t| *t == me) else { return false };
    parking.signals.remove(at);
    drop(parking);
    SIGNALS_DELIVERED.fetch_add(1, Ordering::Relaxed);
    true
}

/// Drops the signals raised for `thread` and the kicks it has not taken.
fn forget_signals(thread: ThreadId) {
    let mut parking = WAITERS.lock().unwrap_or_else(PoisonError::into_inner);
    parking.signals.retain(|t| *t != thread);
    parking.kicked.retain(|t| *t != thread);
}

pub fn await_parked(count: usize) {
    let (parking, _) = PARKED.wait_timeout_while(WAITERS.lock().unwrap(), Duration::from_secs(5),
        |p| p.waiters.len() < count).unwrap();
    let parked = parking.waiters.len();
    drop(parking);
    assert!(parked >= count, "expected {count} parked futex waiters, found {parked}");
}

/// How many threads sleep on a futex now.
pub fn parked() -> usize { WAITERS.lock().unwrap().waiters.len() }

/// Takes the calling thread's kick, as the kernel's `kick.swap(false)` does.
fn take_kick(parking: &mut Parking, me: ThreadId) -> bool {
    match parking.kicked.iter().position(|t| *t == me) {
        Some(at) => {
            parking.kicked.remove(at);
            FUTEX_EINTRS.fetch_add(1, Ordering::Relaxed);
            true
        }
        None => false,
    }
}

extern "C" fn stub_futex_wait(word: *const u32, expected: u32, timeout_ns: i64) -> i32 {
    let me = std::thread::current().id();
    let mut parking = WAITERS.lock().unwrap();
    FUTEX_WAITS.fetch_add(1, Ordering::Relaxed);
    if FUTEX_ERRNO.get() != 0 { return -FUTEX_ERRNO.get(); }
    if take_kick(&mut parking, me) { return -EINTR; }
    if unsafe { &*word.cast::<AtomicU32>() }.load(Ordering::Acquire) != expected { return -EAGAIN; }
    let cv = Arc::new(Condvar::new());
    parking.waiters.push((word as usize, cv.clone(), me));
    PARKED.notify_all();
    let queued = |p: &mut Parking| p.waiters.iter().any(|(_, v, _)| Arc::ptr_eq(v, &cv));
    let mut parking = if timeout_ns < 0 {
        cv.wait_while(parking, queued).unwrap()
    } else {
        let (mut parking, timeout) = cv.wait_timeout_while(parking, Duration::from_nanos(timeout_ns as u64), queued).unwrap();
        if timeout.timed_out() {
            parking.waiters.retain(|(_, v, _)| !Arc::ptr_eq(v, &cv));
            return -110; // ETIMEDOUT
        }
        parking
    };
    if take_kick(&mut parking, me) { -EINTR } else { 0 }
}

extern "C" fn stub_futex_wake(word: *const u32, count: u32) -> u32 {
    let mut parking = WAITERS.lock().unwrap();
    FUTEX_WAKES.fetch_add(1, Ordering::Relaxed);
    let mut woke = 0;
    parking.waiters.retain(|(addr, cv, _)| {
        if *addr == word as usize && woke < count {
            woke += 1;
            cv.notify_one();
            false
        } else {
            true
        }
    });
    woke
}
extern "C" fn stub_monotonic_ns() -> u64 { TEST_MONOTONIC_NS.with(|clock| clock.get()) }
extern "C" fn stub_getrandom(dst: *mut u8, len: usize) -> usize {
    unsafe { core::ptr::write_bytes(dst, 0x42, len) };
    len
}
extern "C" fn stub_sample_drain(_: u64, _: *mut [u64; 2], _: usize) -> usize { 0 }
extern "C" fn stub_install_fault(_: PalFaultHandler) {}
extern "C" fn stub_console_write(_: *const u8, _: usize) {}
extern "C" fn stub_kernel_exit(_: i32) -> ! { panic!("kernel_exit in test") }
extern "C" fn stub_ota_poll(_: *mut OtaPatchMeta, _: *mut u8, _: usize) -> i64 { 0 }
extern "C" fn stub_ota_ack(_: *const OtaPatchMeta, _: u16, _: u32) -> i32 { 0 }
extern "C" fn stub_ota_reply(_: *const OtaPatchMeta, _: u16, _: *const u8, _: usize) -> i32 { 0 }
extern "C" fn stub_net_rx(_: *mut u8, _: usize, _: i64) -> i64 { 0 }
extern "C" fn stub_net_tx(_: *const u8, _: usize) -> i32 { 0 }
extern "C" fn stub_rt_ipi() -> u64 { 0 }
extern "C" fn stub_free_frames() -> u64 { 1024 }
extern "C" fn stub_ota_wait(_: u32, _: i64) -> u32 { 0 }
extern "C" fn stub_input_poll(_: *mut VirtioInputEvent, _: usize, _: i64) -> i64 { 0 }
extern "C" fn stub_net_mac(_: *mut u8) -> i32 { -ENOENT }
extern "C" fn stub_net_link_mbps() -> u32 { 0 }
extern "C" fn stub_h264_id() -> u32 { 0 }
extern "C" fn stub_h264_encode(_: *const makepad_os_core::abi::H264EncodeRequest, _: *mut u8, _: usize, _: *mut u32) -> i64 { -19 }
extern "C" fn stub_wall_secs() -> u64 { 1_767_225_600 }
extern "C" fn stub_pci_count() -> u32 { 0 }
extern "C" fn stub_pci_parent(_: u32, _: *mut u32) -> i32 { -ENOENT }
extern "C" fn stub_pci_power(_: u32, _: u8) -> i32 { -ENOENT }
extern "C" fn stub_pci_info(_: u32, _: *mut PciDeviceDesc) -> i32 { -ENOENT }
extern "C" fn stub_pci_r32(_: u32, _: u16, _: *mut u32) -> i32 { -ENOENT }
extern "C" fn stub_pci_w32(_: u32, _: u16, _: u32) -> i32 { -ENOENT }
extern "C" fn stub_pci_map(_: u32, _: u8, _: u32, _: *mut u64, _: *mut u64) -> i32 { -ENOENT }
extern "C" fn stub_pci_irq(_: u32, _: u16, _: *mut u32) -> i32 { -ENOENT }
extern "C" fn stub_pci_wait(_: u32, _: u32, _: i64) -> i64 { -i64::from(ENOENT) }
extern "C" fn stub_dma_alloc(_: usize, _: u32, _: *mut u64, _: *mut u64) -> i32 { -ENOENT }
extern "C" fn stub_dma_free(_: u64) -> i32 { 0 }
extern "C" fn stub_dma_sync(_: u64, _: usize, _: u32) -> i32 { 0 }
extern "C" fn stub_rt_spawn(_: *const RtThreadConfig, _: extern "C" fn(*mut u8), _: *mut u8) -> u64 { 0 }
extern "C" fn stub_rt_pair(_: *const RtThreadConfig, _: extern "C" fn(*mut u8), _: *mut u8, _: extern "C" fn(*mut u8), _: *mut u8, _: *mut [u64; 2]) -> i32 { -ENOENT }
extern "C" fn stub_rt_stop(_: u64) -> i32 { 0 }
extern "C" fn stub_rt_join(_: u64, _: i64) -> i32 { 0 }
extern "C" fn stub_rt_destroy(_: u64) -> i32 { 0 }
extern "C" fn stub_rt_watchdog() {}
extern "C" fn stub_cpu_topo(_: *mut CpuTopoEntry, _: usize) -> usize { 0 }
extern "C" fn stub_vm_create(_: u32, _: *mut u32) -> i32 { -ENOSYS }
extern "C" fn stub_vm_map_mem(_: u32, _: u64, _: u64, _: u32, _: *mut u64) -> i32 { -ENOSYS }
extern "C" fn stub_vm_vcpu_ctl(_: u32, _: u32, _: u32, _: *mut u8, _: usize) -> i32 { -ENOSYS }
extern "C" fn stub_vm_vcpu_run(_: u32, _: u32, _: *mut makepad_os_core::hv::VcpuRunState) -> i32 { -ENOSYS }
extern "C" fn stub_vm_inject_irq(_: u32, _: u32, _: *const makepad_os_core::hv::IrqInject) -> i32 { -ENOSYS }
extern "C" fn stub_vm_destroy(_: u32) -> i32 { -ENOSYS }
extern "C" fn stub_store_write_ext(_: u64, _: *const u8, _: usize, _: u32) -> i32 { -ENOSYS }

extern "C" fn stub_wall_ns() -> u64 { stub_wall_secs() * 1_000_000_000 + 123_456_789 }
extern "C" fn stub_wall_adjust(_: i64, _: u64, _: u32) -> i32 { -ENOSYS }
extern "C" fn stub_wall_info(out: *mut makepad_os_core::abi::WallClockInfo) -> i32 {
    if out.is_null() || !out.is_aligned() { return -EINVAL; }
    unsafe { out.write(makepad_os_core::abi::WallClockInfo {
        utc_ns: stub_wall_ns(), mono_ns: stub_monotonic_ns(), ..Default::default()
    }) };
    0
}
extern "C" fn stub_tpm(_: *const u8, _: usize, _: *mut u8, _: usize) -> i32 { -ENODEV }

extern "C" fn stub_usb_list<T>(_: *mut T, _: usize) -> usize { 0 }
extern "C" fn stub_usb_audio_open(_: u32, _: *const UsbAudioStreamCfg) -> i32 { -ENODEV }
extern "C" fn stub_usb_audio_io(_: u32, _: *mut f32, _: usize, _: i64) -> i64 { -i64::from(ENODEV) }
extern "C" fn stub_usb_close(_: u32) -> i32 { -ENODEV }
extern "C" fn stub_usb_midi_recv(_: *mut UsbMidiEvent, _: usize, _: i64) -> i64 { -i64::from(ENODEV) }
extern "C" fn stub_usb_midi_send(_: u32, _: *const [u8; 4], _: usize) -> i64 { -i64::from(ENODEV) }
extern "C" fn stub_usb_video_open(_: u32, _: *const UsbVideoStreamCfg) -> i32 { -ENODEV }
extern "C" fn stub_usb_video_read(_: u32, _: *mut UsbVideoFrameMeta, _: *mut u8, _: usize, _: i64) -> i64 { -i64::from(ENODEV) }
extern "C" fn fake_serial_config(id: u32, cfg: *const UsbSerialConfig) -> i32 {
    let mut state = TEST_USB.lock().unwrap();
    let Some(usb) = state.as_mut().filter(|u| matches!(id, 23 | 24) && !u.hangup) else { return -ENODEV };
    // SAFETY: the serial PAL caller passes a live configuration for this call.
    usb.configs.push(unsafe { *cfg });
    0
}
extern "C" fn stub_usb_xfer(_: u32, _: *mut UsbXferReq) -> i32 { -ENODEV }

pub struct UsbDevices {
    pub configs: Vec<UsbSerialConfig>,
    pub serial: Vec<u8>,
    pub serial_timeout: i64,
    pub disk: [u8; 16 * 512],
    pub protected: bool,
    pub flushed: bool,
    pub hangup: bool,
}

pub static TEST_USB: Mutex<Option<UsbDevices>> = Mutex::new(None);

extern "C" fn fake_serial_list(out: *mut UsbSerialPortInfo, cap: usize) -> usize {
    if TEST_USB.lock().unwrap().is_none() { return 0; }
    // SAFETY: the caller provided space for cap records. Put the bridge first so
    // a global index instead of per-transport numbering would break both lookups.
    if cap > 0 { unsafe { out.write(UsbSerialPortInfo { port_id: 24, transport: super::USB_SERIAL_BRIDGE, ..Default::default() }) }; }
    if cap > 1 { unsafe { out.add(1).write(UsbSerialPortInfo { port_id: 23, ..Default::default() }) }; }
    2
}

extern "C" fn fake_serial_io(id: u32, buf: *mut u8, len: usize, flags: u32, timeout: i64) -> i64 {
    use super::{USB_SERIAL_IO_POLL, USB_SERIAL_IO_WRITE, USB_SERIAL_READY_HANGUP, USB_SERIAL_READY_READ, USB_SERIAL_READY_WRITE};
    let mut state = TEST_USB.lock().unwrap();
    if id == 24 && flags == USB_SERIAL_IO_WRITE { return len as i64; }
    let Some(usb) = state.as_mut().filter(|_| id == 23) else { return -i64::from(ENODEV) };
    usb.serial_timeout = timeout;
    match flags {
        USB_SERIAL_IO_POLL if timeout == 0 => {
            if usb.hangup { USB_SERIAL_READY_HANGUP } else if usb.serial.is_empty() {
                USB_SERIAL_READY_WRITE
            } else {
                USB_SERIAL_READY_READ | USB_SERIAL_READY_WRITE
            }
        }
        USB_SERIAL_IO_WRITE => {
            usb.serial.extend_from_slice(unsafe { core::slice::from_raw_parts(buf, len) });
            len as i64
        }
        0 if usb.serial.is_empty() && usb.hangup => 0,
        0 if usb.serial.is_empty() && timeout == 0 => -i64::from(EAGAIN),
        0 if !usb.serial.is_empty() => {
            let n = len.min(usb.serial.len());
            unsafe { core::ptr::copy_nonoverlapping(usb.serial.as_ptr(), buf, n) };
            usb.serial.drain(..n);
            n as i64
        }
        _ => -i64::from(EINVAL),
    }
}

extern "C" fn fake_blk_list(out: *mut UsbBlkDeviceInfo, cap: usize) -> usize {
    let state = TEST_USB.lock().unwrap();
    let Some(usb) = state.as_ref() else { return 0 };
    if cap > 0 {
        let flags = if usb.protected { super::USB_BLK_WRITE_PROTECTED } else { 0 };
        unsafe { out.write(UsbBlkDeviceInfo { dev_id: 42, block_size: 512, blocks: 16, flags, ..Default::default() }) };
    }
    1
}

impl UsbDevices {
    fn blocks(&mut self, start: u64, len: usize) -> Option<&mut [u8]> {
        if len % 512 != 0 { return None; }
        self.disk.get_mut(usize::try_from(start).ok()?.checked_mul(512)?..)?.get_mut(..len)
    }
}

extern "C" fn fake_blk_read(id: u32, start: u64, dst: *mut u8, len: usize) -> i32 {
    let mut state = TEST_USB.lock().unwrap();
    let Some(usb) = state.as_mut().filter(|_| id == 42) else { return -ENODEV };
    let Some(blocks) = usb.blocks(start, len) else { return -EINVAL };
    unsafe { core::ptr::copy_nonoverlapping(blocks.as_ptr(), dst, len) };
    0
}

extern "C" fn fake_blk_write(id: u32, start: u64, src: *const u8, len: usize, flags: u32) -> i32 {
    let mut state = TEST_USB.lock().unwrap();
    let Some(usb) = state.as_mut().filter(|_| id == 42) else { return -ENODEV };
    if usb.protected || flags & super::USB_BLK_WRITE_ALLOW == 0 { return -EROFS; }
    let Some(blocks) = usb.blocks(start, len) else { return -EINVAL };
    if len != 0 { blocks.copy_from_slice(unsafe { core::slice::from_raw_parts(src, len) }); }
    usb.flushed = flags & super::USB_BLK_WRITE_FLUSH != 0;
    0
}

extern "C" fn stub_update_stage(_: *const u8, _: usize, _: *const u8, _: *const u8) -> i32 { -ENOSYS }
extern "C" fn stub_update_kexec(_: u32) -> i32 { -ENOSYS }
extern "C" fn stub_update_commit() -> i32 { -ENOSYS }
extern "C" fn stub_update_status(_: *mut makepad_os_core::abi::SelfUpdateStatus) -> i32 { -ENOSYS }
extern "C" fn stub_thread_set_sched(class: u32, pref: u32) -> i32 {
    use makepad_os_core::abi::{SCHED_CLASS_IDLE, CORE_PREF_LITTLE_ONLY};
    if class <= SCHED_CLASS_IDLE && pref <= CORE_PREF_LITTLE_ONLY { 0 } else { -EINVAL }
}
extern "C" fn stub_thread_current_cpu() -> u32 { 0 }
extern "C" fn reboot_mode(mode: u32) -> i32 {
    if mode > makepad_os_core::abi::REBOOT_MODE_MAX { -EINVAL } else { -ENOSYS }
}

extern "C" fn boot_notify(event: u32) -> i32 {
    use makepad_os_core::abi::{BOOT_NOTIFY_APP_FIRST_FRAME, BOOT_NOTIFY_APP_EXITED, BOOT_NOTIFY_APP_FAILED, BOOT_NOTIFY_APP_VERIFIED};
    match event {
        BOOT_NOTIFY_APP_FIRST_FRAME | BOOT_NOTIFY_APP_EXITED | BOOT_NOTIFY_APP_FAILED | BOOT_NOTIFY_APP_VERIFIED => 0,
        _ => -EINVAL,
    }
}

extern "C" fn stub_thread_cpu_ns() -> u64 { stub_monotonic_ns() }
extern "C" fn stub_vm_freeze(_: u32, _: *mut u32) -> i32 { -ENOSYS }
extern "C" fn stub_vm_clone(_: u32, _: *mut u32) -> i32 { -ENOSYS }
extern "C" fn stub_vm_template_drop(_: u32) -> i32 { -ENOSYS }
extern "C" fn stub_vm_mem_read(_: u32, _: u64, _: *mut u8, _: usize) -> i32 { -ENOSYS }
extern "C" fn stub_vm_mem_write(_: u32, _: u64, _: *const u8, _: usize) -> i32 { -ENOSYS }

extern "C" fn stub_sys_telemetry(_out: *mut makepad_os_core::abi::PalSysTelemetry) -> i32 { -38 }
extern "C" fn stub_cpu_core_stats(_out: *mut makepad_os_core::abi::PalCoreStat, _cap: usize) -> usize { 0 }
extern "C" fn stub_thread_list_stats(_out: *mut makepad_os_core::abi::PalThreadStat, _cap: usize) -> usize { 0 }
extern "C" fn stub_home_info(_: *mut u32, _: *mut u64) -> i32 { -ENODEV }
extern "C" fn stub_home_read(_: u64, _: u32, _: *mut u8, _: usize) -> i32 { -ENODEV }
extern "C" fn stub_home_write(_: u64, _: u32, _: *const u8, _: usize) -> i32 { -ENODEV }
extern "C" fn stub_home_flush() -> i32 { -ENODEV }
pub(crate) static MOCK_PAL: KernelPalTable = KernelPalTable {
    magic: KERNEL_PAL_MAGIC,
    version: KERNEL_PAL_VERSION,
    cpu_count: 4,
    page_size: 4096,
    total_ram_bytes: 256 << 20,
    jit_eh_frame_hdr_va: 0,
    jit_eh_frame_hdr_len: 0,
    jit_image_base: 0,
    jit_image_len: 0,
    fb: FramebufferInfo { present: 0, format: 0, phys_base: 0, size: 0, width: 0, height: 0, stride_pixels: 0, bpp: 0 },
    fb_va: 0,
    jit_phdrs_va: 0,
    jit_phdrs_count: 0,
    jit_phdrs_entsize: 0,
    boot_slot: 0,
    boot_flags: 0,
    boot_epoch: 1,
    wx_reserve_unit: stub_wx_reserve,
    wx_protect_rx: stub_wx_protect,
    wx_retire_unit: stub_wx_retire,
    icache_sync: stub_icache,
    vm_map_anon: stub_vm_map,
    vm_unmap: stub_vm_unmap,
    vm_protect: stub_vm_protect,
    vm_reserve_arena_4g: stub_vm_arena,
    heap_alloc: stub_heap_alloc,
    heap_dealloc: stub_heap_dealloc,
    heap_realloc: stub_heap_realloc,
    thread_spawn: stub_thread_spawn,
    thread_join: stub_thread_join,
    thread_detach: stub_thread_detach,
    thread_current: stub_thread_cur,
    thread_yield: stub_thread_yield,
    thread_set_name: stub_thread_set_name,
    thread_get_name: stub_thread_get_name,
    thread_kick: stub_thread_kick,
    thread_is_rt: stub_thread_is_rt,
    futex_wait: stub_futex_wait,
    futex_wake: stub_futex_wake,
    monotonic_ns: stub_monotonic_ns,
    getrandom: stub_getrandom,
    sample_drain: stub_sample_drain,
    install_fault_hook: stub_install_fault,
    console_write: stub_console_write,
    kernel_exit: stub_kernel_exit,
    store_get: pal_store_get,
    store_put: pal_store_put,
    store_delete: pal_store_delete,
    store_list: pal_store_list,
    store_alloc_ext: pal_store_alloc_ext,
    store_read_ext: pal_store_read_ext,
    store_find_extent: pal_store_find_extent,
    ota_patch_poll: stub_ota_poll,
    ota_patch_ack: stub_ota_ack,
    net_rx_frame: stub_net_rx,
    net_tx_frame: stub_net_tx,
    rt_core_ipi_count: stub_rt_ipi,
    free_frames: stub_free_frames,
    ota_patch_wait: stub_ota_wait,
    input_poll_events: stub_input_poll,
    net_mac: stub_net_mac,
    wall_clock_secs: stub_wall_secs,
    pci_device_count: stub_pci_count,
    pci_device_info: stub_pci_info,
    pci_config_read32: stub_pci_r32,
    pci_config_write32: stub_pci_w32,
    pci_map_bar: stub_pci_map,
    pci_enable_irq: stub_pci_irq,
    pci_irq_wait: stub_pci_wait,
    dma_alloc: stub_dma_alloc,
    dma_free: stub_dma_free,
    rt_thread_spawn: stub_rt_spawn,
    rt_thread_spawn_pair: stub_rt_pair,
    rt_thread_stop: stub_rt_stop,
    rt_thread_join: stub_rt_join,
    rt_thread_destroy: stub_rt_destroy,
    rt_kick_watchdog: stub_rt_watchdog,
    cpu_topology: stub_cpu_topo,
    vm_create: stub_vm_create,
    vm_map_mem: stub_vm_map_mem,
    vm_vcpu_ctl: stub_vm_vcpu_ctl,
    vm_vcpu_run: stub_vm_vcpu_run,
    vm_inject_irq: stub_vm_inject_irq,
    vm_destroy: stub_vm_destroy,
    store_write_ext: stub_store_write_ext,
    wall_clock_ns: stub_wall_ns,
    wall_clock_adjust: stub_wall_adjust,
    wall_clock_info: stub_wall_info,
    tpm_transceive: stub_tpm,
    usb_audio_list: stub_usb_list,
    usb_audio_open: stub_usb_audio_open,
    usb_audio_io: stub_usb_audio_io,
    usb_audio_close: stub_usb_close,
    usb_midi_list: stub_usb_list,
    usb_midi_recv: stub_usb_midi_recv,
    usb_midi_send: stub_usb_midi_send,
    usb_video_list: stub_usb_list,
    usb_video_open: stub_usb_video_open,
    usb_video_read_frame: stub_usb_video_read,
    usb_video_close: stub_usb_close,
    usb_blk_list: fake_blk_list,
    usb_blk_read: fake_blk_read,
    usb_blk_write: fake_blk_write,
    usb_serial_list: fake_serial_list,
    usb_serial_config: fake_serial_config,
    usb_serial_io: fake_serial_io,
    usb_device_list: stub_usb_list,
    usb_device_xfer: stub_usb_xfer,
    kernel_self_update_stage: stub_update_stage,
    kernel_self_update_kexec: stub_update_kexec,
    kernel_self_update_commit: stub_update_commit,
    kernel_self_update_status: stub_update_status,
    thread_set_sched: stub_thread_set_sched,
    thread_current_cpu: stub_thread_current_cpu,
    thread_cpu_ns: stub_thread_cpu_ns,
    reboot_mode,
    boot_notify,
    store_kv_open: pal_store_kv_open,
    store_read_kv_range: pal_store_read_kv_range,
    vm_map_store_kv: pal_vm_map_store_kv,
    store_kv_close: pal_store_kv_close,
    store_seq: pal_store_seq,
    store_source_seq: pal_store_source_seq,
    store_put_ident: pal_store_put_ident,
    store_kv_stat: pal_store_kv_stat,
    vm_map_copy: stub_vm_map_copy,
    vm_freeze: stub_vm_freeze,
    vm_clone: stub_vm_clone,
    vm_template_drop: stub_vm_template_drop,
    vm_mem_read: stub_vm_mem_read,
    vm_mem_write: stub_vm_mem_write,
    sys_telemetry: stub_sys_telemetry,
    cpu_core_stats: stub_cpu_core_stats,
    thread_list_stats: stub_thread_list_stats,
    home_block_info: stub_home_info,
    home_block_read: stub_home_read,
    home_block_write: stub_home_write,
    home_block_flush: stub_home_flush,
    pci_parent_index: stub_pci_parent,
    pci_set_power_state: stub_pci_power,
    dma_sync: stub_dma_sync,
    store_compare_publish: pal_store_compare_publish,
    store_hold: pal_store_hold,
    store_release: pal_store_release,
    store_list_holds: pal_store_list_holds,
    store_collect_delete: pal_store_collect_delete,
    code_publish_sync: pal_code_publish_sync,
    code_publish_caps: pal_code_publish_caps,
    jit_image_sha256: [0; 32],
    store_delete_prefix: pal_store_delete_prefix,
    vm_mincore: stub_vm_mincore,
    store_stage_open: pal_store_stage_open,
    store_stage_write: pal_store_stage_write,
    store_stage_close: pal_store_stage_close,
    net_link_mbps: stub_net_link_mbps,
    ota_patch_reply: stub_ota_reply,
    h264_encoder_id: stub_h264_id,
    h264_encode_dma: stub_h264_encode,
    platform_irq_attach: makepad_os_core::abi::pal_absent::platform_irq_attach,
    platform_irq_wait: makepad_os_core::abi::pal_absent::platform_irq_wait,
    platform_irq_ack: makepad_os_core::abi::pal_absent::platform_irq_ack,
    lease_submit: makepad_os_core::abi::pal_absent::lease_submit,
    lease_return: makepad_os_core::abi::pal_absent::lease_return,
    clock_page_info: makepad_os_core::abi::pal_absent::clock_page_info,
    rt_channel_try_submit: makepad_os_core::abi::pal_absent::rt_channel_try_submit,
    rt_channel_poll: makepad_os_core::abi::pal_absent::rt_channel_poll,
};

static MOCK_PAL_16K: KernelPalTable = KernelPalTable { page_size: 16384, ..MOCK_PAL };
std::thread_local! { pub static USE_16K: core::cell::Cell<bool> = const { core::cell::Cell::new(false) }; }
pub fn pal() -> &'static KernelPalTable {
    if USE_16K.get() { &MOCK_PAL_16K } else { &MOCK_PAL }
}
