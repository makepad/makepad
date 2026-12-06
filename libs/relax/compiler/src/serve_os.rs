//! OS services for the check server. No entropy derived from clocks or process IDs.
use std::sync::atomic::{AtomicBool, Ordering};
pub static STOP: AtomicBool = AtomicBool::new(false);

pub fn token() -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    #[cfg(target_vendor = "apple")]
    {
        extern "C" { fn getentropy(p: *mut u8, n: usize) -> i32; }
        if unsafe { getentropy(bytes.as_mut_ptr(), bytes.len()) } != 0 { return Err(std::io::Error::last_os_error()); }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        extern "C" { fn getrandom(p: *mut u8, n: usize, flags: u32) -> isize; }
        let mut at = 0;
        while at < bytes.len() {
            let n = unsafe { getrandom(bytes.as_mut_ptr().add(at), bytes.len() - at, 0) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted { continue; }
                return Err(e);
            }
            if n == 0 { return Err(std::io::Error::other("OS entropy returned no bytes")); }
            at += n as usize;
        }
    }
    #[cfg(windows)]
    {
        if unsafe { relax_session::win32::ProcessPrng(bytes.as_mut_ptr(), bytes.len()) } == 0 { return Err(std::io::Error::last_os_error()); }
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 { return false; }
    #[cfg(unix)]
    {
        extern "C" { fn kill(pid: i32, sig: i32) -> i32; }
        unsafe { kill(pid as i32, 0) == 0 }
    }
    #[cfg(windows)]
    {
        use relax_session::win32::{CloseHandle, GetExitCodeProcess, OpenProcess};
        unsafe {
            let h = OpenProcess(0x1000, 0, pid);
            if h == 0 { return false; }
            let mut code = 0;
            let ok = GetExitCodeProcess(h, &mut code) != 0 && code == 259;
            CloseHandle(h); ok
        }
    }
}

/// Stops the process `pid` (a check server's recorded pid): SIGTERM, which takes the server's
/// own cleanup path, on unix; TerminateProcess on windows, whose stale endpoint and lock the next
/// server replaces.
pub fn stop(pid: u32) { send(pid, 15) }

/// Ends the process `pid` without its cleanup (a server that has not taken SIGTERM): SIGKILL on
/// unix; on windows `stop` is already this.
pub fn stop_now(pid: u32) { send(pid, 9) }

fn send(pid: u32, sig: i32) {
    if pid == 0 || pid > i32::MAX as u32 { return; }
    #[cfg(unix)]
    {
        extern "C" { fn kill(pid: i32, sig: i32) -> i32; }
        unsafe { kill(pid as i32, sig); }
    }
    #[cfg(windows)]
    {
        let _ = sig;
        use relax_session::win32::{CloseHandle, OpenProcess, TerminateProcess};
        unsafe {
            let h = OpenProcess(0x0001, 0, pid);
            if h == 0 { return; }
            TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
}

pub fn signals() {
    STOP.store(false, Ordering::Relaxed);
    #[cfg(unix)]
    unsafe {
        extern "C" fn stop(_: i32) { STOP.store(true, Ordering::Relaxed); }
        extern "C" { fn signal(sig: i32, handler: usize) -> usize; }
        signal(2, stop as *const () as usize);
        signal(15, stop as *const () as usize);
    }
    #[cfg(windows)]
    unsafe {
        extern "system" fn stop(kind: u32) -> i32 {
            if matches!(kind, 0 | 1 | 2 | 5 | 6) { STOP.store(true, Ordering::Relaxed); 1 } else { 0 }
        }
        relax_session::win32::SetConsoleCtrlHandler(Some(stop), 1);
    }
}

pub fn detach(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe { cmd.pre_exec(|| {
            extern "C" { fn setsid() -> i32; }
            if setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
        }); }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x00000008 | 0x00000200); // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    }
}

#[cfg(unix)]
pub fn uid() -> u32 {
    extern "C" { fn getuid() -> u32; }
    unsafe { getuid() }
}

/// Whether the other end of a Unix socket runs as this user (the check server's socket is 0600 in
/// an owner-only folder too): `getpeereid` on macOS, `SO_PEERCRED` elsewhere.
#[cfg(unix)]
pub fn own_user_peer(fd: i32) -> bool {
    #[cfg(target_vendor = "apple")]
    {
        extern "C" { fn getpeereid(fd: i32, uid: *mut u32, gid: *mut u32) -> i32; }
        let (mut uid, mut gid) = (u32::MAX, 0u32);
        unsafe { getpeereid(fd, &mut uid, &mut gid) == 0 && uid == self::uid() }
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        extern "C" { fn getsockopt(fd: i32, level: i32, name: i32, val: *mut u8, len: *mut u32) -> i32; }
        // SOL_SOCKET 1, SO_PEERCRED 17: struct ucred { pid, uid, gid }
        let mut cred = [0u32; 3];
        let mut len = 12u32;
        unsafe { getsockopt(fd, 1, 17, cred.as_mut_ptr() as *mut u8, &mut len) == 0 && len >= 8 && cred[1] == self::uid() }
    }
}

/// A short owner-only folder for sockets whose path under the workspace would pass the platform's
/// `sun_path` limit (104 bytes on macOS, 108 on Linux): `/tmp/makepad-serve-<uid>`, made 0700 or
/// accepted only when it is a real folder of this user's with no access for others.
#[cfg(unix)]
pub fn short_socket_dir() -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let dir = std::path::PathBuf::from(format!("/tmp/makepad-serve-{}", uid()));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    let m = std::fs::symlink_metadata(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !m.is_dir() || m.uid() != uid() || m.permissions().mode() & 0o077 != 0 {
        return Err(format!("{} is not an owner-only folder of this user", dir.display()));
    }
    Ok(dir)
}
