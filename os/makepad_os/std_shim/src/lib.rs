//! The C library layer of MakepadOS's resident JIT image.
//!
//! The image is a Linux x86-64 build of Rust's prebuilt `std` and the Relax compiler. What
//! that code asks of glibc (memory, threads, signals, files, clocks, the dynamic loader's
//! tables for the unwinder) is answered here, on the kernel's `KernelPalTable`: plain
//! function calls in the one address space, no system calls.
//!
//! - memory (`heap`): `malloc` and friends over demand-paged kernel mappings, and `mmap`;
//! - threads and signals (`pthread`): kernel threads with the image's thread-local block, and
//!   POSIX signals rebuilt from the kernel's fault upcall;
//! - files (`fs_store`): the store's bundle of standard-library sources under `/std`, the
//!   store's keys as files, and files in RAM for everything the image writes;
//! - `unwind`: what libgcc's unwinder and `dlsym` users ask of a dynamic loader.
//!
//! Every exported C name is also in `unwind::HOST_SYMBOLS`, which is what `dlsym` serves to
//! code the JIT compiles.
#![cfg_attr(not(test), no_std)]
#![no_builtins]
#![allow(clippy::missing_safety_doc)]

extern crate alloc;

mod fs_store;
pub use fs_store::vault_fs;
#[cfg(not(test))]
mod math;
#[cfg(test)]
pub mod math;
mod time_tz;

#[cfg(test)]
fn env_tz() -> Option<makepad_os_core::wall_clock::PosixTz> {
    std::env::var("TZ").ok().and_then(|spec| makepad_os_core::wall_clock::PosixTz::parse(spec.as_bytes()))
}

#[cfg(test)]
pub(crate) use fs_store::{__errno_location, net_sock, pal, pthread, set_errno, syscall, Console, Lock, LOCK_SPIN_LIMIT,
    EEXIST, EFAULT, EINVAL, ENODEV, ENOENT, ENOSPC, ENOTSOCK};

// The host test harness uses its own libc and thread pointer. Only the resident
// image exports malloc, pthread, exit and the other kernel-backed C entry points.
#[cfg(not(test))]
pub use resident::*;
#[cfg(not(test))]
#[path = ""]
mod resident {
use super::fs_store;
#[path = "alloc.rs"]
pub(crate) mod heap;
pub(crate) mod mem;
pub(crate) mod mnt;
pub(crate) mod net_sock;
pub(crate) mod net_stub;
pub(crate) mod pthread;
pub(crate) mod syscall;
pub(crate) mod unwind;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ffi::{c_char, c_int, c_void};
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
#[cfg(target_arch = "aarch64")]
use makepad_os_core::abi::JIT_TCB_SIZE;
use makepad_os_core::abi::{KernelPalTable, JIT_TCB_ERRNO, KERNEL_PAL_MAGIC, KERNEL_PAL_VERSION};

pub use fs_store::{
    flush_persistent_cache, git_commercial_head_oid, git_commercial_tree_oid, git_head_oid,
    git_tree_oid, invalidate_ram_path,
    makepad_os_git_head_oid, makepad_os_git_tree_oid, makepad_os_overlay_digest,
    makepad_os_reload_git_mount, overlay_diff_sha256, store_free_bytes,
};
pub use mnt::{
    list_mounts, mount_vfs, unmount_vfs, MountedFsOps, VfsStat, VfsStatVfs, VFS_KIND_DIR,
    VFS_KIND_OTHER, VFS_KIND_REGULAR, VFS_KIND_SYMLINK,
};
pub use net_sock::{register_net_ops, unregister_net_ops, NetSocketOps};
pub use pthread::{current_domain_fs_cap, set_domain_fs_cap};
pub use unwind::register_host_symbol;

// errno values (Linux x86-64).
pub(crate) const EPERM: i32 = 1;
pub(crate) const ENOENT: i32 = 2;
pub(crate) const ESRCH: i32 = 3;
pub(crate) const EINTR: i32 = 4;
pub(crate) const EIO: i32 = 5;
pub(crate) const EBADF: i32 = 9;
pub(crate) const ECHILD: i32 = 10;
pub(crate) const EAGAIN: i32 = 11;
pub(crate) const ENOMEM: i32 = 12;
pub(crate) const EACCES: i32 = 13;
pub(crate) const EFAULT: i32 = 14;
pub(crate) const EEXIST: i32 = 17;
pub(crate) const EXDEV: i32 = 18;
pub(crate) const ENODEV: i32 = 19;
pub(crate) const ENOTDIR: i32 = 20;
pub(crate) const EISDIR: i32 = 21;
pub(crate) const EINVAL: i32 = 22;
pub(crate) const EMFILE: i32 = 24;
pub(crate) const ENOTTY: i32 = 25;
pub(crate) const ENOSPC: i32 = 28;
pub(crate) const ESPIPE: i32 = 29;
pub(crate) const EROFS: i32 = 30;
pub(crate) const EPIPE: i32 = 32;
pub(crate) const ERANGE: i32 = 34;
pub(crate) const ENAMETOOLONG: i32 = 36;
pub(crate) const ENOSYS: i32 = 38;
pub(crate) const ENOTEMPTY: i32 = 39;
pub(crate) const ELOOP: i32 = 40;
pub(crate) const ENOTSOCK: i32 = 88;
pub(crate) const EMSGSIZE: i32 = 90;
pub(crate) const ENOPROTOOPT: i32 = 92;
pub(crate) const EOPNOTSUPP: i32 = 95;
pub(crate) const EAFNOSUPPORT: i32 = 97;
pub(crate) const EADDRINUSE: i32 = 98;
pub(crate) const ECONNRESET: i32 = 104;
pub(crate) const ENOTCONN: i32 = 107;
pub(crate) const ETIMEDOUT: i32 = 110;
pub(crate) const ECONNREFUSED: i32 = 111;
pub(crate) const EINPROGRESS: i32 = 115;
#[allow(dead_code)] // the same number, by the name sockets use
pub(crate) const EWOULDBLOCK: i32 = EAGAIN;

static PAL: AtomicPtr<KernelPalTable> = AtomicPtr::new(core::ptr::null_mut());

/// The kernel's table. Valid from `init` on, for as long as the kernel runs.
#[inline]
pub(crate) fn pal() -> &'static KernelPalTable {
    unsafe { &*PAL.load(Ordering::Relaxed) }
}

/// A value several threads reach that the code around it keeps consistent itself.
pub(crate) struct Racy<T>(pub UnsafeCell<T>);

unsafe impl<T> Sync for Racy<T> {}

impl<T> Racy<T> {
    pub const fn new(value: T) -> Self {
        Self(UnsafeCell::new(value))
    }
    pub fn get(&self) -> *mut T {
        self.0.get()
    }
}

pub(crate) const LOCK_SPIN_LIMIT: u32 = 16;

/// A short lock for this library's own tables. Whoever holds one is never interrupted by a
/// signal handler (`pthread::hold_signals`): a handler that calls back into the library finds
/// every lock free. Nothing sleeps or calls out to the image's code while holding one.
pub(crate) struct Lock<T> {
    state: AtomicU32,
    value: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for Lock<T> {}
unsafe impl<T: Send> Send for Lock<T> {}

pub(crate) struct Guard<'a, T> {
    lock: &'a Lock<T>,
}

impl<T> Lock<T> {
    pub const fn new(value: T) -> Self {
        Self { state: AtomicU32::new(0), value: UnsafeCell::new(value) }
    }

    pub fn lock(&self) -> Guard<'_, T> {
        pthread::hold_signals();
        if self.state.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            return Guard { lock: self };
        }
        self.lock_slow();
        Guard { lock: self }
    }

    #[cold]
    fn lock_slow(&self) {
        for _ in 0..LOCK_SPIN_LIMIT {
            core::hint::spin_loop();
            if self.state.load(Ordering::Relaxed) == 0
                && self.state.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed).is_ok()
            {
                return;
            }
        }
        while self.state.swap(2, Ordering::Acquire) != 0 {
            pthread::release_signals();
            let rc = pthread::futex_wait(self.state.as_ptr(), 2, -1);
            pthread::hold_signals();
            if rc == -EINVAL { core::hint::spin_loop(); }
        }
    }
}

impl<T> Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        if self.lock.state.swap(0, Ordering::Release) == 2 {
            pthread::futex_wake(self.lock.state.as_ptr(), 1);
        }
        pthread::release_signals();
    }
}

/// The thread pointer: `fs:[0]` holds its own address on x86-64, `tpidr_el0` on AArch64.
#[inline]
pub(crate) fn thread_pointer() -> usize {
    let tp: usize;
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("mov {}, qword ptr fs:[0]", out(reg) tp, options(nostack, readonly, preserves_flags));
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("mrs {}, tpidr_el0", out(reg) tp, options(nostack, readonly, preserves_flags));
    }
    tp
}

/// Base of the `JIT_TCB_*` block: at `tp` on x86-64 (Variant II), immediately below `tp` on
/// AArch64 (Variant I puts the 16-byte ELF TCB header and static TLS at and above `tp`).
#[inline]
pub(crate) fn tcb_base() -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        thread_pointer()
    }
    #[cfg(target_arch = "aarch64")]
    {
        thread_pointer() - JIT_TCB_SIZE
    }
}

#[inline]
pub(crate) fn set_errno(value: i32) {
    unsafe { ((tcb_base() + JIT_TCB_ERRNO) as *mut i32).write(value) }
}

/// Sets `errno` and gives the `-1` a failed call returns.
#[inline]
pub(crate) fn fail(errno: i32) -> c_int {
    set_errno(errno);
    -1
}

#[inline]
pub(crate) fn fail_long(errno: i32) -> isize {
    set_errno(errno);
    -1
}

/// A PAL status (0 or a negative errno) as a C library result.
#[inline]
pub(crate) fn status(result: i32) -> c_int {
    if result < 0 {
        fail(-result)
    } else {
        result
    }
}

#[no_mangle]
pub extern "C" fn __errno_location() -> *mut c_int {
    (tcb_base() + JIT_TCB_ERRNO) as *mut c_int
}

/// Bionic's `errno` accessor (called by the static NDK `libunwind.a` on aarch64).
#[no_mangle]
pub extern "C" fn __errno() -> *mut c_int {
    __errno_location()
}

/// Bionic's `FILE __sF[3]` table (`stdin`/`stdout`/`stderr`, 152 bytes each), referenced by
/// the static NDK `libunwind.a` when reporting fatal unwind errors.
#[no_mangle]
pub static mut __sF: [u8; 3 * 152] = [0; 3 * 152];

/// Minimal diagnostic `fprintf` (writes the format string to the kernel console).
#[no_mangle]
pub unsafe extern "C" fn fprintf(_stream: *mut c_void, fmt: *const c_char) -> c_int {
    let bytes = cstr(fmt);
    console(bytes);
    bytes.len() as c_int
}

/// Minimal diagnostic `fwrite` (writes raw bytes to the kernel console).
#[no_mangle]
pub unsafe extern "C" fn fwrite(ptr: *const c_void, size: usize, nmemb: usize, _stream: *mut c_void) -> usize {
    if ptr.is_null() || size == 0 || nmemb == 0 {
        return 0;
    }
    if let Some(total) = size.checked_mul(nmemb) {
        console(core::slice::from_raw_parts(ptr as *const u8, total));
        nmemb
    } else {
        0
    }
}

/// The bytes of a C string, without its terminator. Empty for a null pointer.
pub(crate) unsafe fn cstr<'a>(text: *const c_char) -> &'a [u8] {
    if text.is_null() {
        return &[];
    }
    core::slice::from_raw_parts(text as *const u8, mem::strlen(text))
}

pub(crate) fn console(bytes: &[u8]) {
    if !bytes.is_empty() {
        (pal().console_write)(bytes.as_ptr(), bytes.len());
    }
}

/// `core::fmt` output straight to the kernel's console, for this library's own few messages.
pub(crate) struct Console;

impl core::fmt::Write for Console {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        console(text.as_bytes());
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// The environment
// ---------------------------------------------------------------------------------------------

/// What `environ` points at: `NAME=value` strings, then a null. Every string is its own
/// `malloc` block and is never freed, because `getenv` hands out pointers into it.
struct Env {
    vars: Vec<*mut c_char>,
}

unsafe impl Send for Env {}

static ENV: Lock<Env> = Lock::new(Env { vars: Vec::new() });

#[no_mangle]
pub static mut environ: *mut *mut c_char = core::ptr::null_mut();

pub(crate) fn env_tz() -> Option<makepad_os_core::wall_clock::PosixTz> {
    let env = ENV.lock();
    unsafe {
        let entry = env.vars[env.find(b"TZ")?];
        let spec = &cstr(entry)[3..];
        if spec.is_empty() { Some(makepad_os_core::wall_clock::PosixTz::UTC) }
        else { makepad_os_core::wall_clock::PosixTz::parse(spec) }
    }
}

/// What the image starts with: a home at the root, a temp folder in RAM, and the word to the
/// compiler that code it emits stays within SSE: the kernel saves the FXSAVE state only.
const INITIAL_ENV: [&[u8]; 6] = [b"HOME=/", b"PATH=/", b"TMPDIR=/tmp", b"USER=makepad", b"RELAX_NO_AVX=1", b"RELAX_NO_AVX512=1"];

static ARGV: Racy<[*const u8; 2]> = Racy::new([b"makepad-jit\0".as_ptr(), core::ptr::null()]);

impl Env {
    /// The index of `name`'s entry.
    unsafe fn find(&self, name: &[u8]) -> Option<usize> {
        self.vars.iter().position(|&var| {
            let entry = cstr(var);
            !var.is_null() && entry.len() > name.len() && &entry[..name.len()] == name && entry[name.len()] == b'='
        })
    }

    unsafe fn publish(&mut self) {
        if self.vars.last().is_none_or(|last| !last.is_null()) {
            self.vars.push(core::ptr::null_mut());
        }
        environ = self.vars.as_mut_ptr();
    }

    /// Takes over `entry` (a `NAME=value` string that stays alive) for its name.
    unsafe fn put(&mut self, entry: *mut c_char, name_len: usize) {
        let name = &cstr(entry)[..name_len];
        match self.find(name) {
            Some(i) => self.vars[i] = entry,
            None => {
                self.vars.pop(); // the terminator
                self.vars.push(entry);
            }
        }
        self.publish();
        if name == b"TZ" { crate::time_tz::invalidate(); }
    }

    unsafe fn set(&mut self, name: &[u8], value: &[u8]) -> bool {
        let entry = heap::malloc(name.len() + value.len() + 2) as *mut u8;
        if entry.is_null() {
            return false;
        }
        core::ptr::copy_nonoverlapping(name.as_ptr(), entry, name.len());
        entry.add(name.len()).write(b'=');
        core::ptr::copy_nonoverlapping(value.as_ptr(), entry.add(name.len() + 1), value.len());
        entry.add(name.len() + 1 + value.len()).write(0);
        self.put(entry as *mut c_char, name.len());
        true
    }
}

#[no_mangle]
pub unsafe extern "C" fn getenv(name: *const c_char) -> *mut c_char {
    let name = cstr(name);
    let env = ENV.lock();
    match env.find(name) {
        Some(i) => env.vars[i].add(name.len() + 1),
        None => core::ptr::null_mut(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn setenv(name: *const c_char, value: *const c_char, overwrite: c_int) -> c_int {
    let (name, value) = (cstr(name), cstr(value));
    if name.is_empty() || name.contains(&b'=') {
        return fail(EINVAL);
    }
    let mut env = ENV.lock();
    if overwrite == 0 && env.find(name).is_some() {
        return 0;
    }
    if env.set(name, value) {
        0
    } else {
        drop(env);
        fail(ENOMEM)
    }
}

#[no_mangle]
pub unsafe extern "C" fn unsetenv(name: *const c_char) -> c_int {
    let name = cstr(name);
    if name.is_empty() || name.contains(&b'=') {
        return fail(EINVAL);
    }
    let mut env = ENV.lock();
    while let Some(i) = env.find(name) {
        env.vars.remove(i);
    }
    env.publish();
    if name == b"TZ" { crate::time_tz::invalidate(); }
    0
}

#[no_mangle]
pub unsafe extern "C" fn putenv(entry: *mut c_char) -> c_int {
    let text = cstr(entry);
    let mut env = ENV.lock();
    match text.iter().position(|&b| b == b'=') {
        Some(name_len) if name_len != 0 => env.put(entry, name_len),
        // glibc: a string without `=` removes the name.
        _ => {
            while let Some(i) = env.find(text) {
                env.vars.remove(i);
            }
            env.publish();
            if text == b"TZ" { crate::time_tz::invalidate(); }
        }
    }
    0
}

// ---------------------------------------------------------------------------------------------
// Start and exit
// ---------------------------------------------------------------------------------------------

static EXIT_HANDLERS: Lock<Vec<extern "C" fn()>> = Lock::new(Vec::new());
static EXITING: AtomicBool = AtomicBool::new(false);

#[no_mangle]
pub extern "C" fn atexit(handler: extern "C" fn()) -> c_int {
    EXIT_HANDLERS.lock().push(handler);
    0
}

/// C `exit`: the registered handlers in reverse order, then the end of the image.
#[export_name = "exit"]
pub extern "C" fn c_exit(code: c_int) -> ! {
    if !EXITING.swap(true, Ordering::AcqRel) {
        loop {
            let next = EXIT_HANDLERS.lock().pop();
            match next {
                Some(handler) => handler(),
                None => break,
            }
        }
    }
    _exit(code)
}

#[no_mangle]
pub extern "C" fn _exit(code: c_int) -> ! {
    let lock_result = crate::vault_fs::lock_for_exit();
    (pal().kernel_exit)(if lock_result < 0 && code == 0 { 1 } else { code })
}

#[no_mangle]
pub extern "C" fn abort() -> ! {
    console(b"makepad-jit: abort\n");
    pthread::raise_fatal(pthread::SIGABRT)
}

/// Brings the library up on the image's first thread, before any other call into it.
///
/// # Safety
/// `table` is the kernel's table, handed to the image's entry point; called once.
pub unsafe fn init(table: *const KernelPalTable) {
    PAL.store(table as *mut KernelPalTable, Ordering::Release);
    if table.is_null() || (*table).magic != KERNEL_PAL_MAGIC {
        // Nothing can be said without a table; an entry of a wrong one is not called.
        loop {
            core::hint::spin_loop();
        }
    }
    if (*table).version != KERNEL_PAL_VERSION {
        // A kernel of another build: the entries both versions have keep their places, so it
        // can be told and asked to end the image; none of the others is called.
        let line = b"[shim] makepad-jit requires kernel PAL v7\n";
        ((*table).console_write)(line.as_ptr(), line.len());
        ((*table).kernel_exit)(1);
    }
    pthread::init_main_thread();
    unwind::init();
    {
        let mut env = ENV.lock();
        for entry in INITIAL_ENV {
            let at = entry.iter().position(|&b| b == b'=').unwrap_or(entry.len());
            env.set(&entry[..at], &entry[(at + 1).min(entry.len())..]);
        }
        env.publish();
    }
    (pal().install_fault_hook)(pthread::fault_hook);
}

/// `argv` for the image's constructors: the program's name, then a null.
pub fn argv() -> *const *const u8 {
    ARGV.get() as *const *const u8
}

/// `envp` for the image's constructors.
pub fn environ_ptr() -> *const *const u8 {
    unsafe { environ as *const *const u8 }
}

/// Ends the image with `code` (0: the run passed), after the `atexit` handlers.
pub fn exit(code: i32) -> ! {
    c_exit(code)
}

/// How many bytes the image has written to its standard output so far.
pub fn stdout_total() -> u64 {
    fs_store::stdout_total()
}

/// Copies what was written to standard output since `since` (a `stdout_total` taken earlier)
/// into `out`, the newest bytes when there are more than fit or than are kept, and returns
/// how many.
pub fn stdout_tail(since: u64, out: &mut [u8]) -> usize {
    fs_store::stdout_tail(since, out)
}
}
