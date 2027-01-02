//! What a dynamic loader would tell the image about itself, and the kernel's code memory.
//!
//! The image is one static executable. libgcc's unwinder asks where its unwind table is
//! (`_dl_find_object`, `dl_iterate_phdr`); code the JIT compiles finds the C library's
//! functions by name (`dlsym`), which is `HOST_SYMBOLS` here: every C name this library
//! exports, but for what only an image that Relax compiles calls (`relax_alloc`, `__mkp_args`,
//! `__mkp_unwind_abort` and the like). Being in that table is also what keeps a function in the
//! image when nothing in the image itself calls it.

use crate::{cstr, pal, Lock, Racy};
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void};
use makepad_os_core::abi::{VA_JIT_RX_BASE, VA_RT_CODE_RX_BASE, WX_ALIAS_DELTA};

const PT_TLS: u32 = 7;

/// How far below the thread pointer the image's thread-local block starts (x86-64 puts it
/// right below, aligned as the `PT_TLS` header says).
#[cfg(target_arch = "x86_64")]
static TLS_BLOCK: Racy<usize> = Racy::new(0);

/// Required alignment of the static TLS segment on AArch64 (Variant I places static TLS above
/// the 16-byte ELF TCB header at `tp + align_up(16, TLS_ALIGN)`).
#[cfg(target_arch = "aarch64")]
static TLS_ALIGN: Racy<usize> = Racy::new(16);

pub(crate) unsafe fn init() {
    let table = pal();
    for i in 0..table.jit_phdrs_count as usize {
        let header = (table.jit_phdrs_va as usize + i * table.jit_phdrs_entsize as usize) as *const u8;
        if (header as *const u32).read_unaligned() == PT_TLS {
            let word = |at: usize| (header.add(at) as *const u64).read_unaligned() as usize;
            #[cfg(target_arch = "x86_64")]
            {
                let (vaddr, memsz, align) = (word(16), word(40), word(48).max(1));
                *TLS_BLOCK.get() = (vaddr + memsz).next_multiple_of(align) - vaddr;
            }
            #[cfg(target_arch = "aarch64")]
            {
                *TLS_ALIGN.get() = word(48).max(1);
            }
        }
    }
}

/// The argument of `__tls_get_addr`: a module (there is one) and an offset into its block.
#[repr(C)]
pub struct TlsIndex {
    module: usize,
    offset: usize,
}

/// The address of a thread-local the linker did not turn into a plain tp-relative access.
#[no_mangle]
pub unsafe extern "C" fn __tls_get_addr(index: *const TlsIndex) -> *mut c_void {
    #[cfg(target_arch = "x86_64")]
    {
        (crate::thread_pointer() - *TLS_BLOCK.get() + (*index).offset) as *mut c_void
    }
    #[cfg(target_arch = "aarch64")]
    {
        (crate::thread_pointer() + 16usize.next_multiple_of(*TLS_ALIGN.get()) + (*index).offset) as *mut c_void
    }
}

/// glibc's `struct dl_phdr_info`, up to the fields every caller reads.
#[repr(C)]
pub struct DlPhdrInfo {
    addr: u64,
    name: *const c_char,
    phdr: *const c_void,
    phnum: u16,
}

/// One object: the image. The size passed is that of the fields above, which tells libgcc
/// that the load counters it would key a shared cache on are not there.
#[no_mangle]
pub unsafe extern "C" fn dl_iterate_phdr(callback: extern "C" fn(*mut DlPhdrInfo, usize, *mut c_void) -> c_int, data: *mut c_void) -> c_int {
    let table = pal();
    let mut info = DlPhdrInfo { addr: 0, name: c"".as_ptr(), phdr: table.jit_phdrs_va as *const c_void, phnum: table.jit_phdrs_count as u16 };
    callback(&mut info, core::mem::size_of::<DlPhdrInfo>(), data)
}

/// glibc's `struct dl_find_object` on x86-64.
#[repr(C)]
pub struct DlFindObject {
    flags: u64,
    map_start: *mut c_void,
    map_end: *mut c_void,
    link_map: *mut c_void,
    eh_frame: *mut c_void,
    reserved: [u64; 7],
}

/// The object that holds `pc` and its `PT_GNU_EH_FRAME`: the image, or nothing (code the JIT
/// wrote is not in any object's table).
#[no_mangle]
pub unsafe extern "C" fn _dl_find_object(pc: *mut c_void, out: *mut DlFindObject) -> c_int {
    let table = pal();
    let (base, end) = (table.jit_image_base, table.jit_image_base + table.jit_image_len);
    if !(base..end).contains(&(pc as u64)) || table.jit_eh_frame_hdr_va == 0 {
        return -1;
    }
    out.write(DlFindObject {
        flags: 0,
        map_start: base as *mut c_void,
        map_end: end as *mut c_void,
        link_map: core::ptr::null_mut(),
        eh_frame: table.jit_eh_frame_hdr_va as *mut c_void,
        reserved: [0; 7],
    });
    0
}

/// glibc's `Dl_info`.
#[repr(C)]
pub struct DlInfo {
    file_name: *const c_char,
    file_base: *mut c_void,
    symbol_name: *const c_char,
    symbol_addr: *mut c_void,
}

/// An address in the image belongs to the image; which function it is in, nobody here knows.
#[no_mangle]
pub unsafe extern "C" fn dladdr(addr: *const c_void, info: *mut DlInfo) -> c_int {
    let table = pal();
    if !(table.jit_image_base..table.jit_image_base + table.jit_image_len).contains(&(addr as u64)) {
        return 0;
    }
    info.write(DlInfo { file_name: c"makepad-jit".as_ptr(), file_base: table.jit_image_base as *mut c_void, symbol_name: core::ptr::null(), symbol_addr: core::ptr::null_mut() });
    1
}

/// No stack walk of this library's own: Rust's and Relax's walkers do theirs.
#[no_mangle]
pub extern "C" fn backtrace(_out: *mut *mut c_void, _cap: c_int) -> c_int {
    0
}

/// The program itself (a null path) can be opened; there are no libraries to load.
#[no_mangle]
pub extern "C" fn dlopen(path: *const c_char, _flags: c_int) -> *mut c_void {
    if path.is_null() {
        HOST_SYMBOLS.as_ptr() as *mut c_void
    } else {
        core::ptr::null_mut()
    }
}

#[no_mangle]
pub extern "C" fn dlclose(_handle: *mut c_void) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn dlerror() -> *const c_char {
    b"dynamic libraries are not supported in MakepadOS\0".as_ptr().cast()
}

/// How many functions of its own the image can add to what `dlsym` serves.
const REGISTERED_MAX: usize = 128;

/// Functions the image registered (`register_host_symbol`), in the order they came.
static REGISTERED: Lock<([(&'static str, usize); REGISTERED_MAX], usize)> = Lock::new(([("", 0); REGISTERED_MAX], 0));

/// Adds a function of the image to what `dlsym` serves, after this library's own names: code
/// the JIT compiles reaches it as an `extern "C"` function called `name`. A name registered
/// before gets the new address. False when all `REGISTERED_MAX` places are taken.
pub fn register_host_symbol(name: &'static str, addr: usize) -> bool {
    let mut registered = REGISTERED.lock();
    let (table, count) = &mut *registered;
    if let Some(entry) = table[..*count].iter_mut().find(|entry| entry.0 == name) {
        entry.1 = addr;
        return true;
    }
    if *count == REGISTERED_MAX {
        return false;
    }
    table[*count] = (name, addr);
    *count += 1;
    true
}

#[no_mangle]
pub unsafe extern "C" fn dlsym(_handle: *mut c_void, name: *const c_char) -> *mut c_void {
    let name = cstr(name);
    match HOST_SYMBOLS.binary_search_by(|symbol| symbol.name.as_bytes().cmp(name)) {
        Ok(i) => HOST_SYMBOLS[i].addr as *mut c_void,
        Err(_) if name == b"environ" => &raw mut crate::environ as *mut c_void,
        Err(_) if name == b"__sF" => &raw mut crate::__sF as *mut c_void,
        Err(_) => {
            let registered = REGISTERED.lock();
            let (table, count) = &*registered;
            table[..*count].iter().find(|entry| entry.0.as_bytes() == name).map_or(core::ptr::null_mut(), |entry| entry.1 as *mut c_void)
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn dlvsym(handle: *mut c_void, name: *const c_char, _version: *const c_char) -> *mut c_void {
    dlsym(handle, name)
}

/// The message for an error number, as `strerror_r` (the POSIX one) writes it.
#[no_mangle]
pub unsafe extern "C" fn __xpg_strerror_r(errno: c_int, out: *mut c_char, cap: usize) -> c_int {
    let known: &[u8] = match errno {
        0 => b"Success",
        1 => b"Operation not permitted",
        2 => b"No such file or directory",
        3 => b"No such process",
        4 => b"Interrupted system call",
        5 => b"Input/output error",
        9 => b"Bad file descriptor",
        10 => b"No child processes",
        11 => b"Resource temporarily unavailable",
        12 => b"Cannot allocate memory",
        13 => b"Permission denied",
        14 => b"Bad address",
        17 => b"File exists",
        crate::ENODEV => b"No such device",
        20 => b"Not a directory",
        21 => b"Is a directory",
        22 => b"Invalid argument",
        24 => b"Too many open files",
        25 => b"Inappropriate ioctl for device",
        28 => b"No space left on device",
        29 => b"Illegal seek",
        30 => b"Read-only file system",
        34 => b"Numerical result out of range",
        36 => b"File name too long",
        38 => b"Function not implemented",
        39 => b"Directory not empty",
        crate::ELOOP => b"Too many levels of symbolic links",
        crate::EPIPE => b"Broken pipe",
        crate::ENOTSOCK => b"Socket operation on non-socket",
        crate::EMSGSIZE => b"Message too long",
        crate::ENOPROTOOPT => b"Protocol not available",
        crate::EOPNOTSUPP => b"Operation not supported",
        97 => b"Address family not supported by protocol",
        crate::EADDRINUSE => b"Address already in use",
        crate::ECONNRESET => b"Connection reset by peer",
        crate::ENOTCONN => b"Transport endpoint is not connected",
        110 => b"Connection timed out",
        crate::ECONNREFUSED => b"Connection refused",
        crate::EINPROGRESS => b"Operation now in progress",
        _ => b"",
    };
    let mut text = [0u8; 32];
    let message = if known.is_empty() {
        // "Unknown error N"
        const HEAD: &[u8] = b"Unknown error ";
        text[..HEAD.len()].copy_from_slice(HEAD);
        let mut digits = [0u8; 12];
        let (mut value, mut count) = (errno.unsigned_abs(), 0);
        loop {
            digits[count] = b'0' + (value % 10) as u8;
            count += 1;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        let mut len = HEAD.len();
        if errno < 0 {
            text[len] = b'-';
            len += 1;
        }
        for i in 0..count {
            text[len + i] = digits[count - 1 - i];
        }
        &text[..len + count]
    } else {
        known
    };
    if cap == 0 {
        return crate::ERANGE;
    }
    let len = message.len().min(cap - 1);
    core::ptr::copy_nonoverlapping(message.as_ptr(), out as *mut u8, len);
    out.add(len).write(0);
    if len < message.len() {
        crate::ERANGE
    } else {
        0
    }
}

// ---------------------------------------------------------------------------------------------
// Code memory
// ---------------------------------------------------------------------------------------------

/// The code parts of the units reserved now, `(base, end)` sorted by base: what has a
/// read-write view next to its code address.
static CODE: Lock<Vec<(u64, u64)>> = Lock::new(Vec::new());

/// `code` bytes of code memory (read+execute at the returned address) and `rest` bytes of
/// read-write data behind it, at `at` (0: anywhere). 0: `at` is taken, or there is no room.
#[no_mangle]
pub extern "C" fn __mkp_wx_reserve_unit(at: u64, code: usize, rest: usize) -> u64 {
    let mut alias = 0u64;
    let base = (pal().wx_reserve_unit)(at, code, rest, &mut alias);
    if base != 0 && code != 0 {
        let mut units = CODE.lock();
        let slot = units.partition_point(|unit| unit.0 < base);
        units.insert(slot, (base, base + code as u64));
    }
    base
}

/// Gives a unit's frames back; its addresses are not handed out again.
#[no_mangle]
pub extern "C" fn __mkp_wx_retire_unit(base: u64, code: usize, rest: usize) {
    CODE.lock().retain(|unit| unit.0 != base);
    (pal().wx_retire_unit)(base, code, rest);
}

/// Where the bytes of code address `addr` are written: its read-write view, a fixed distance
/// above. 0 when `addr` is not code memory.
#[no_mangle]
pub extern "C" fn __mkp_code_alias(addr: u64) -> u64 {
    if !(VA_JIT_RX_BASE..VA_RT_CODE_RX_BASE).contains(&addr) {
        return 0;
    }
    let units = CODE.lock();
    let slot = units.partition_point(|unit| unit.0 <= addr);
    if slot != 0 && addr < units[slot - 1].1 {
        addr + WX_ALIAS_DELTA
    } else {
        0
    }
}

/// Synchronises the data and instruction caches for `[addr, addr + len)` (no-op on x86-64).
#[no_mangle]
pub unsafe extern "C" fn __mkp_icache_sync(addr: u64, len: usize) {
    (pal().icache_sync)(addr, len);
}

/// Makes the JIT code just written through its write view at `[addr, addr + len)` executable, as
/// the kernel's caps (`__mkp_code_publish_caps`) say: 0, or a negative errno (-EINVAL for an empty
/// or wrapping range, -EFAULT for a range that is not all JIT code, -EPERM on a Hard-RT thread).
#[no_mangle]
pub extern "C" fn __mkp_code_publish_sync(addr: u64, len: usize) -> i32 {
    (pal().code_publish_sync)(addr, len)
}

/// The protection of the execute view of whole code pages `[addr, addr + len)`: 0 none, 1 read-only,
/// 2 read and execute. Every core that runs JIT code sees it when this returns, and the write view
/// stays. 0, or a negative errno. (`mprotect` manages anonymous memory and refuses code.)
#[no_mangle]
pub extern "C" fn __mkp_wx_protect_rx(addr: u64, len: usize, prot: u8) -> i32 {
    (pal().wx_protect_rx)(addr, len, prot)
}

/// The `PAL_CODE_SYNC_*` bits `__mkp_code_publish_sync` provides on this kernel.
#[no_mangle]
pub extern "C" fn __mkp_code_publish_caps() -> u32 {
    (pal().code_publish_caps)()
}

// ---------------------------------------------------------------------------------------------
// The C names
// ---------------------------------------------------------------------------------------------

/// A row of the section a reader of the image's file finds the names in (os/core's jit_identity).
#[repr(C)]
pub struct Symbol {
    name: &'static str,
    addr: *const (),
}

unsafe impl Sync for Symbol {}

macro_rules! sym {
    ($name:literal, $function:path) => {
        Symbol { name: $name, addr: $function as *const () }
    };
}

/// Every C function this library exports to code the JIT compiles, sorted by name.
#[used]
#[link_section = "mkp_jit_symbols"]
pub static HOST_SYMBOLS: [Symbol; 337] = [
    sym!("__cxa_thread_atexit_impl", crate::pthread::__cxa_thread_atexit_impl),
    sym!("__errno", crate::__errno),
    sym!("__errno_location", crate::__errno_location),
    sym!("__libc_current_sigrtmax", crate::pthread::__libc_current_sigrtmax),
    sym!("__libc_current_sigrtmin", crate::pthread::__libc_current_sigrtmin),
    sym!("__memset_chk", crate::mem::__memset_chk),
    sym!("__mkp_code_alias", __mkp_code_alias),
    sym!("__mkp_code_publish_caps", __mkp_code_publish_caps),
    sym!("__mkp_code_publish_sync", __mkp_code_publish_sync),
    sym!("__mkp_icache_sync", __mkp_icache_sync),
    sym!("__mkp_store_collect_delete", crate::fs_store::__mkp_store_collect_delete),
    sym!("__mkp_store_compare_publish", crate::fs_store::__mkp_store_compare_publish),
    sym!("__mkp_store_hold", crate::fs_store::__mkp_store_hold),
    sym!("__mkp_store_list_holds", crate::fs_store::__mkp_store_list_holds),
    sym!("__mkp_store_release", crate::fs_store::__mkp_store_release),
    sym!("__mkp_wx_protect_rx", __mkp_wx_protect_rx),
    sym!("__mkp_wx_reserve_unit", __mkp_wx_reserve_unit),
    sym!("__mkp_wx_retire_unit", __mkp_wx_retire_unit),
    sym!("__res_init", crate::net_sock::__res_init),
    sym!("__tls_get_addr", __tls_get_addr),
    sym!("__xpg_strerror_r", __xpg_strerror_r),
    sym!("_dl_find_object", _dl_find_object),
    sym!("_exit", crate::_exit),
    sym!("abort", crate::abort),
    sym!("accept", crate::net_sock::accept),
    sym!("accept4", crate::net_sock::accept4),
    sym!("access", crate::fs_store::access),
    sym!("acos", crate::math::acos),
    sym!("acosf", crate::math::acosf),
    sym!("acosh", crate::math::acosh),
    sym!("acoshf", crate::math::acoshf),
    sym!("asin", crate::math::asin),
    sym!("asinf", crate::math::asinf),
    sym!("asinh", crate::math::asinh),
    sym!("asinhf", crate::math::asinhf),
    sym!("atan", crate::math::atan),
    sym!("atan2", crate::math::atan2),
    sym!("atan2f", crate::math::atan2f),
    sym!("atanf", crate::math::atanf),
    sym!("atexit", crate::atexit),
    sym!("backtrace", backtrace),
    sym!("bcmp", crate::mem::bcmp),
    sym!("bind", crate::net_sock::bind),
    sym!("calloc", crate::heap::calloc),
    sym!("cbrtf", crate::math::cbrtf),
    sym!("chdir", crate::fs_store::chdir),
    sym!("chmod", crate::fs_store::chmod),
    sym!("chroot", crate::net_stub::chroot),
    sym!("clock_gettime", crate::syscall::clock_gettime),
    sym!("clock_nanosleep", crate::syscall::clock_nanosleep),
    sym!("clock_settime", crate::syscall::clock_settime),
    sym!("close", crate::fs_store::close),
    sym!("closedir", crate::fs_store::closedir),
    sym!("connect", crate::net_sock::connect),
    sym!("copy_file_range", crate::fs_store::copy_file_range),
    sym!("cos", crate::math::cos),
    sym!("cosf", crate::math::cosf),
    sym!("cosh", crate::math::cosh),
    sym!("coshf", crate::math::coshf),
    sym!("creat", crate::fs_store::creat),
    Symbol { name: "daylight", addr: (&raw mut crate::time_tz::DAYLIGHT).cast() },
    sym!("dirfd", crate::fs_store::dirfd),
    sym!("dl_iterate_phdr", dl_iterate_phdr),
    sym!("dladdr", dladdr),
    sym!("dlclose", dlclose),
    sym!("dlerror", dlerror),
    sym!("dlopen", dlopen),
    sym!("dlsym", dlsym),
    sym!("dlvsym", dlvsym),
    sym!("dup", crate::fs_store::dup),
    sym!("dup2", crate::fs_store::dup2),
    sym!("dup3", crate::fs_store::dup3),
    sym!("epoll_create", crate::fs_store::epoll_create),
    sym!("epoll_create1", crate::fs_store::epoll_create1),
    sym!("epoll_ctl", crate::fs_store::epoll_ctl),
    sym!("epoll_pwait", crate::fs_store::epoll_pwait),
    sym!("epoll_wait", crate::fs_store::epoll_wait),
    sym!("eventfd", crate::fs_store::eventfd),
    sym!("eventfd_read", crate::fs_store::eventfd_read),
    sym!("eventfd_write", crate::fs_store::eventfd_write),
    sym!("execvp", crate::net_stub::execvp),
    sym!("exit", crate::c_exit),
    sym!("exp", crate::math::exp),
    sym!("exp2", crate::math::exp2),
    sym!("exp2f", crate::math::exp2f),
    sym!("expf", crate::math::expf),
    sym!("expm1", crate::math::expm1),
    sym!("expm1f", crate::math::expm1f),
    sym!("fchmod", crate::fs_store::fchmod),
    sym!("fclose", crate::fs_store::fclose),
    sym!("fcntl", crate::fs_store::fcntl),
    sym!("fdatasync", crate::fs_store::fdatasync),
    sym!("fdim", crate::math::fdim),
    sym!("fdimf", crate::math::fdimf),
    sym!("fdopendir", crate::fs_store::fdopendir),
    sym!("fflush", crate::fs_store::fflush),
    sym!("flock", crate::fs_store::flock),
    sym!("fma", crate::math::fma),
    sym!("fmaf", crate::math::fmaf),
    sym!("fmod", crate::math::fmod),
    sym!("fmodf", crate::math::fmodf),
    sym!("fopen", crate::fs_store::fopen),
    sym!("fork", crate::net_stub::fork),
    sym!("fprintf", crate::fprintf),
    sym!("free", crate::heap::free),
    sym!("freeaddrinfo", crate::net_sock::freeaddrinfo),
    sym!("fstat", crate::fs_store::fstat),
    sym!("fstat64", crate::fs_store::fstat64),
    sym!("fstatat64", crate::fs_store::fstatat64),
    sym!("fsync", crate::fs_store::fsync),
    sym!("ftruncate", crate::fs_store::ftruncate),
    sym!("ftruncate64", crate::fs_store::ftruncate64),
    sym!("futimens", crate::fs_store::futimens),
    sym!("fwrite", crate::fwrite),
    sym!("gai_strerror", crate::net_sock::gai_strerror),
    sym!("getaddrinfo", crate::net_sock::getaddrinfo),
    sym!("getauxval", crate::syscall::getauxval),
    sym!("getcwd", crate::fs_store::getcwd),
    sym!("getentropy", crate::syscall::getentropy),
    sym!("getenv", crate::getenv),
    sym!("geteuid", crate::syscall::geteuid),
    sym!("gethostname", crate::net_stub::gethostname),
    sym!("getpagesize", crate::heap::getpagesize),
    sym!("getpeername", crate::net_sock::getpeername),
    sym!("getpgid", crate::syscall::getpgid),
    sym!("getpid", crate::syscall::getpid),
    sym!("getppid", crate::syscall::getppid),
    sym!("getpriority", crate::syscall::getpriority),
    sym!("getrandom", crate::syscall::getrandom),
    sym!("getrlimit", crate::syscall::getrlimit),
    sym!("getrusage", crate::syscall::getrusage),
    sym!("getsid", crate::syscall::getsid),
    sym!("getsockname", crate::net_sock::getsockname),
    sym!("getsockopt", crate::net_sock::getsockopt),
    sym!("gettid", crate::syscall::gettid),
    sym!("gettimeofday", crate::time_tz::gettimeofday),
    sym!("getuid", crate::syscall::getuid),
    sym!("getxattr", crate::fs_store::getxattr),
    sym!("gmtime_r", crate::time_tz::gmtime_r),
    sym!("gnu_get_libc_version", crate::syscall::gnu_get_libc_version),
    sym!("hypot", crate::math::hypot),
    sym!("hypotf", crate::math::hypotf),
    sym!("inotify_add_watch", crate::net_stub::inotify_add_watch),
    sym!("inotify_init1", crate::net_stub::inotify_init1),
    sym!("inotify_rm_watch", crate::net_stub::inotify_rm_watch),
    sym!("ioctl", crate::fs_store::ioctl),
    sym!("isatty", crate::fs_store::isatty),
    sym!("kill", crate::pthread::kill),
    sym!("linkat", crate::fs_store::linkat),
    sym!("listen", crate::net_sock::listen),
    sym!("listxattr", crate::fs_store::listxattr),
    sym!("localtime_r", crate::time_tz::localtime_r),
    sym!("log", crate::math::log),
    sym!("log10", crate::math::log10),
    sym!("log10f", crate::math::log10f),
    sym!("log1p", crate::math::log1p),
    sym!("log1pf", crate::math::log1pf),
    sym!("log2", crate::math::log2),
    sym!("log2f", crate::math::log2f),
    sym!("logf", crate::math::logf),
    sym!("lseek", crate::fs_store::lseek),
    sym!("lseek64", crate::fs_store::lseek64),
    sym!("lstat", crate::fs_store::lstat),
    sym!("lstat64", crate::fs_store::lstat64),
    sym!("madvise", crate::heap::madvise),
    sym!("makepad_os_git_head_oid", crate::fs_store::makepad_os_git_head_oid),
    sym!("makepad_os_git_tree_oid", crate::fs_store::makepad_os_git_tree_oid),
    sym!("makepad_os_overlay_digest", crate::fs_store::makepad_os_overlay_digest),
    sym!("makepad_os_reload_git_mount", crate::fs_store::makepad_os_reload_git_mount),
    sym!("makepad_os_vault_create", crate::vault_fs::makepad_os_vault_create),
    sym!("makepad_os_vault_enroll_tpm", crate::vault_fs::makepad_os_vault_enroll_tpm),
    sym!("makepad_os_vault_lock", crate::vault_fs::makepad_os_vault_lock),
    sym!("makepad_os_vault_status", crate::vault_fs::makepad_os_vault_status),
    sym!("makepad_os_vault_unlock_passphrase", crate::vault_fs::makepad_os_vault_unlock_passphrase),
    sym!("makepad_os_vault_unlock_tpm", crate::vault_fs::makepad_os_vault_unlock_tpm),
    sym!("mallinfo2", crate::heap::mallinfo2),
    sym!("malloc", crate::heap::malloc),
    sym!("malloc_info", crate::heap::malloc_info),
    sym!("malloc_trim", crate::heap::malloc_trim),
    sym!("malloc_usable_size", crate::heap::malloc_usable_size),
    sym!("memcmp", crate::mem::memcmp),
    sym!("memcpy", crate::mem::memcpy),
    sym!("memfd_create", crate::heap::memfd_create),
    sym!("memmove", crate::mem::memmove),
    sym!("memset", crate::mem::memset),
    sym!("mincore", crate::heap::mincore),
    sym!("mkdir", crate::fs_store::mkdir),
    sym!("mkp_getrandom_crypto", crate::syscall::mkp_getrandom_crypto),
    sym!("mkstemp", crate::fs_store::mkstemp),
    sym!("mktime", crate::time_tz::mktime),
    sym!("mmap", crate::heap::mmap),
    sym!("mmap64", crate::heap::mmap64),
    sym!("mprotect", crate::heap::mprotect),
    sym!("mremap", crate::heap::mremap),
    sym!("munmap", crate::heap::munmap),
    sym!("nanosleep", crate::pthread::nanosleep),
    sym!("open", crate::fs_store::open),
    sym!("open64", crate::fs_store::open64),
    sym!("openat", crate::fs_store::openat),
    sym!("openat64", crate::fs_store::openat64),
    sym!("opendir", crate::fs_store::opendir),
    sym!("pause", crate::pthread::pause),
    sym!("pidfd_getpid", crate::net_stub::pidfd_getpid),
    sym!("pidfd_spawnp", crate::net_stub::pidfd_spawnp),
    sym!("pipe", crate::net_stub::pipe),
    sym!("pipe2", crate::net_stub::pipe2),
    sym!("poll", crate::fs_store::poll),
    sym!("posix_memalign", crate::heap::posix_memalign),
    sym!("posix_spawn", crate::net_stub::posix_spawn),
    sym!("posix_spawn_file_actions_addchdir", crate::net_stub::posix_spawn_file_actions_addchdir),
    sym!("posix_spawn_file_actions_addchdir_np", crate::net_stub::posix_spawn_file_actions_addchdir_np),
    sym!("posix_spawn_file_actions_adddup2", crate::net_stub::posix_spawn_file_actions_adddup2),
    sym!("posix_spawn_file_actions_destroy", crate::net_stub::posix_spawn_file_actions_destroy),
    sym!("posix_spawn_file_actions_init", crate::net_stub::posix_spawn_file_actions_init),
    sym!("posix_spawnattr_destroy", crate::net_stub::posix_spawnattr_destroy),
    sym!("posix_spawnattr_init", crate::net_stub::posix_spawnattr_init),
    sym!("posix_spawnattr_setflags", crate::net_stub::posix_spawnattr_setflags),
    sym!("posix_spawnattr_setpgroup", crate::net_stub::posix_spawnattr_setpgroup),
    sym!("posix_spawnattr_setsigdefault", crate::net_stub::posix_spawnattr_setsigdefault),
    sym!("posix_spawnp", crate::net_stub::posix_spawnp),
    sym!("pow", crate::math::pow),
    sym!("powf", crate::math::powf),
    sym!("prctl", crate::syscall::prctl),
    sym!("pread", crate::fs_store::pread),
    sym!("pread64", crate::fs_store::pread64),
    sym!("process_vm_readv", crate::syscall::process_vm_readv),
    sym!("pthread_attr_destroy", crate::pthread::pthread_attr_destroy),
    sym!("pthread_attr_getguardsize", crate::pthread::pthread_attr_getguardsize),
    sym!("pthread_attr_getstack", crate::pthread::pthread_attr_getstack),
    sym!("pthread_attr_init", crate::pthread::pthread_attr_init),
    sym!("pthread_attr_setguardsize", crate::pthread::pthread_attr_setguardsize),
    sym!("pthread_attr_setstack", crate::pthread::pthread_attr_setstack),
    sym!("pthread_attr_setstacksize", crate::pthread::pthread_attr_setstacksize),
    sym!("pthread_cond_broadcast", crate::pthread::pthread_cond_broadcast),
    sym!("pthread_cond_wait", crate::pthread::pthread_cond_wait),
    sym!("pthread_create", crate::pthread::pthread_create),
    sym!("pthread_detach", crate::pthread::pthread_detach),
    sym!("pthread_getattr_np", crate::pthread::pthread_getattr_np),
    sym!("pthread_getcpuclockid", crate::pthread::pthread_getcpuclockid),
    sym!("pthread_getname_np", crate::pthread::pthread_getname_np),
    sym!("pthread_getspecific", crate::pthread::pthread_getspecific),
    sym!("pthread_join", crate::pthread::pthread_join),
    sym!("pthread_key_create", crate::pthread::pthread_key_create),
    sym!("pthread_key_delete", crate::pthread::pthread_key_delete),
    sym!("pthread_kill", crate::pthread::pthread_kill),
    sym!("pthread_mutex_lock", crate::pthread::pthread_mutex_lock),
    sym!("pthread_mutex_unlock", crate::pthread::pthread_mutex_unlock),
    sym!("pthread_once", crate::pthread::pthread_once),
    sym!("pthread_rwlock_rdlock", crate::pthread::pthread_rwlock_rdlock),
    sym!("pthread_rwlock_unlock", crate::pthread::pthread_rwlock_unlock),
    sym!("pthread_rwlock_wrlock", crate::pthread::pthread_rwlock_wrlock),
    sym!("pthread_self", crate::pthread::pthread_self),
    sym!("pthread_setname_np", crate::pthread::pthread_setname_np),
    sym!("pthread_setspecific", crate::pthread::pthread_setspecific),
    sym!("pthread_sigmask", crate::pthread::pthread_sigmask),
    sym!("putenv", crate::putenv),
    sym!("pwrite", crate::fs_store::pwrite),
    sym!("pwrite64", crate::fs_store::pwrite64),
    sym!("raise", crate::pthread::raise),
    sym!("read", crate::fs_store::read),
    sym!("readdir", crate::fs_store::readdir),
    sym!("readdir64", crate::fs_store::readdir64),
    sym!("readlink", crate::fs_store::readlink),
    sym!("readv", crate::fs_store::readv),
    sym!("realloc", crate::heap::realloc),
    sym!("realpath", crate::fs_store::realpath),
    sym!("recv", crate::net_sock::recv),
    sym!("recvfrom", crate::net_sock::recvfrom),
    sym!("recvmsg", crate::net_sock::recvmsg),
    sym!("removexattr", crate::fs_store::removexattr),
    sym!("rename", crate::fs_store::rename),
    sym!("rewinddir", crate::fs_store::rewinddir),
    sym!("rmdir", crate::fs_store::rmdir),
    sym!("round", crate::math::round),
    sym!("roundf", crate::math::roundf),
    sym!("sched_getaffinity", crate::syscall::sched_getaffinity),
    sym!("sched_getscheduler", crate::syscall::sched_getscheduler),
    sym!("sched_setscheduler", crate::syscall::sched_setscheduler),
    sym!("sched_yield", crate::syscall::sched_yield),
    sym!("sem_close", crate::net_stub::sem_close),
    sym!("sem_open", crate::net_stub::sem_open),
    sym!("sem_post", crate::net_stub::sem_post),
    sym!("sem_unlink", crate::net_stub::sem_unlink),
    sym!("sem_wait", crate::net_stub::sem_wait),
    sym!("send", crate::net_sock::send),
    sym!("sendfile64", crate::fs_store::sendfile64),
    sym!("sendmsg", crate::net_sock::sendmsg),
    sym!("sendto", crate::net_sock::sendto),
    sym!("setenv", crate::setenv),
    sym!("setgid", crate::net_stub::setgid),
    sym!("setgroups", crate::net_stub::setgroups),
    sym!("setpgid", crate::net_stub::setpgid),
    sym!("setpriority", crate::syscall::setpriority),
    sym!("setsid", crate::net_stub::setsid),
    sym!("setsockopt", crate::net_sock::setsockopt),
    sym!("setuid", crate::net_stub::setuid),
    sym!("setxattr", crate::fs_store::setxattr),
    sym!("shutdown", crate::net_sock::shutdown),
    sym!("sigaction", crate::pthread::sigaction),
    sym!("sigaddset", crate::pthread::sigaddset),
    sym!("sigaltstack", crate::pthread::sigaltstack),
    sym!("sigemptyset", crate::pthread::sigemptyset),
    sym!("signal", crate::pthread::signal),
    sym!("sin", crate::math::sin),
    sym!("sincos", crate::math::sincos),
    sym!("sincosf", crate::math::sincosf),
    sym!("sinf", crate::math::sinf),
    sym!("sinh", crate::math::sinh),
    sym!("sinhf", crate::math::sinhf),
    sym!("socket", crate::net_sock::socket),
    sym!("socketpair", crate::fs_store::socketpair),
    sym!("splice", crate::fs_store::splice),
    sym!("stat", crate::fs_store::stat),
    sym!("stat64", crate::fs_store::stat64),
    sym!("statvfs", crate::fs_store::statvfs),
    sym!("statx", crate::fs_store::statx),
    sym!("strlen", crate::mem::strlen),
    sym!("strnlen", crate::mem::strnlen),
    sym!("syscall", crate::syscall::syscall),
    sym!("sysconf", crate::syscall::sysconf),
    sym!("tan", crate::math::tan),
    sym!("tanf", crate::math::tanf),
    sym!("tanh", crate::math::tanh),
    sym!("tanhf", crate::math::tanhf),
    sym!("time", crate::time_tz::time),
    sym!("timegm", crate::time_tz::timegm),
    sym!("timerfd_create", crate::net_stub::timerfd_create),
    Symbol { name: "timezone", addr: (&raw mut crate::time_tz::TIMEZONE).cast() },
    Symbol { name: "tzname", addr: (&raw mut crate::time_tz::TZNAME).cast() },
    sym!("tzset", crate::time_tz::tzset),
    sym!("unlink", crate::fs_store::unlink),
    sym!("unlinkat", crate::fs_store::unlinkat),
    sym!("unsetenv", crate::unsetenv),
    sym!("waitid", crate::net_stub::waitid),
    sym!("waitpid", crate::net_stub::waitpid),
    sym!("write", crate::fs_store::write),
    sym!("writev", crate::fs_store::writev),
];
