//! Pipes, event descriptors and other processes: none of them exist here.
//!
//! (Sockets themselves are `net_sock`'s, served by the network domain; socket pairs are
//! `fs_store::local_pair`'s.) There is one address
//! space with one program in it. Each call says so in the way its callers expect (`ENOSYS`,
//! or the error code itself for the `posix_spawn` family), so code that probes for a facility
//! takes its fallback and code that needs one reports a plain error.

use crate::{fail, ECHILD, EBADF, ENOSYS, EPERM};
use core::ffi::{c_char, c_int, c_void};

#[no_mangle]
pub unsafe extern "C" fn gethostname(out: *mut c_char, cap: usize) -> c_int {
    const NAME: &[u8] = b"makepados\0";
    if cap < NAME.len() {
        return fail(crate::ENAMETOOLONG);
    }
    core::ptr::copy_nonoverlapping(NAME.as_ptr(), out as *mut u8, NAME.len());
    0
}

#[no_mangle]
pub extern "C" fn pipe(_out: *mut c_int) -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub extern "C" fn pipe2(_out: *mut c_int, _flags: c_int) -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub extern "C" fn eventfd(_initial: u32, _flags: c_int) -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub extern "C" fn epoll_create1(_flags: c_int) -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub extern "C" fn timerfd_create(_clock: c_int, _flags: c_int) -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub extern "C" fn inotify_init1(_flags: c_int) -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub extern "C" fn inotify_add_watch(_fd: c_int, _path: *const c_char, _mask: u32) -> c_int {
    fail(EBADF)
}

#[no_mangle]
pub extern "C" fn inotify_rm_watch(_fd: c_int, _wd: c_int) -> c_int {
    fail(EBADF)
}

// --- other processes ---

// No process-shared semaphore namespace. sem_open returns SEM_FAILED
// (null on the Linux guest ABI) without inspecting optional creation args.
#[no_mangle]
pub extern "C" fn sem_open(_name: *const c_char, _flags: c_int) -> *mut c_void {
    crate::set_errno(ENOSYS);
    core::ptr::null_mut()
}

#[no_mangle]
pub extern "C" fn sem_unlink(_name: *const c_char) -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub extern "C" fn sem_close(_sem: *mut c_void) -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub extern "C" fn sem_wait(_sem: *mut c_void) -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub extern "C" fn sem_post(_sem: *mut c_void) -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub extern "C" fn fork() -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub extern "C" fn execvp(_file: *const c_char, _argv: *const *const c_char) -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub extern "C" fn waitpid(_pid: c_int, _status: *mut c_int, _options: c_int) -> c_int {
    fail(ECHILD)
}

#[no_mangle]
pub extern "C" fn waitid(_kind: c_int, _id: u32, _info: *mut c_void, _options: c_int) -> c_int {
    fail(ECHILD)
}

#[no_mangle]
pub extern "C" fn posix_spawn(_pid: *mut c_int, _path: *const c_char, _actions: *const c_void, _attr: *const c_void, _argv: *const *const c_char, _envp: *const *const c_char) -> c_int {
    ENOSYS
}

#[no_mangle]
pub extern "C" fn posix_spawnp(_pid: *mut c_int, _file: *const c_char, _actions: *const c_void, _attr: *const c_void, _argv: *const *const c_char, _envp: *const *const c_char) -> c_int {
    ENOSYS
}

#[no_mangle]
pub extern "C" fn pidfd_spawnp(_pidfd: *mut c_int, _file: *const c_char, _actions: *const c_void, _attr: *const c_void, _argv: *const *const c_char, _envp: *const *const c_char) -> c_int {
    ENOSYS
}

#[no_mangle]
pub extern "C" fn pidfd_getpid(_pidfd: c_int) -> c_int {
    fail(EBADF)
}

#[no_mangle]
pub extern "C" fn posix_spawn_file_actions_init(_actions: *mut c_void) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn posix_spawn_file_actions_destroy(_actions: *mut c_void) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn posix_spawn_file_actions_adddup2(_actions: *mut c_void, _fd: c_int, _to: c_int) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn posix_spawn_file_actions_addchdir(_actions: *mut c_void, _path: *const c_char) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn posix_spawn_file_actions_addchdir_np(_actions: *mut c_void, _path: *const c_char) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn posix_spawnattr_init(_attr: *mut c_void) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn posix_spawnattr_destroy(_attr: *mut c_void) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn posix_spawnattr_setflags(_attr: *mut c_void, _flags: i16) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn posix_spawnattr_setpgroup(_attr: *mut c_void, _group: c_int) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn posix_spawnattr_setsigdefault(_attr: *mut c_void, _set: *const c_void) -> c_int {
    0
}

// --- the identity a process may change: there is one user and one session ---

#[no_mangle]
pub extern "C" fn setsid() -> c_int {
    fail(EPERM)
}

#[no_mangle]
pub extern "C" fn setpgid(_pid: c_int, _group: c_int) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn setuid(_uid: u32) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn setgid(_gid: u32) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn setgroups(_count: usize, _groups: *const u32) -> c_int {
    0
}

#[no_mangle]
pub extern "C" fn chroot(_path: *const c_char) -> c_int {
    fail(EPERM)
}
