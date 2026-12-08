//! The few OS calls the local carriers need, kept here so this crate does not depend on the
//! network stack.

use std::io::{self, Write};
use std::path::Path;

/// OS randomness: `/dev/urandom` on unix, `ProcessPrng` on Windows.
pub(crate) fn os_random(buf: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")?.read_exact(buf)
    }
    #[cfg(windows)]
    {
        #[link(name = "bcryptprimitives", kind = "raw-dylib")]
        extern "system" {
            fn ProcessPrng(data: *mut u8, len: usize) -> i32;
        }
        // Documented to always succeed (returns TRUE).
        unsafe { ProcessPrng(buf.as_mut_ptr(), buf.len()) };
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = buf;
        Err(io::Error::new(io::ErrorKind::Unsupported, "no OS randomness on this target"))
    }
}

/// A second handle on a TCP socket that stays in this process: what `try_clone` returns is
/// inheritable on Windows, and `Command` passes every inheritable handle on. The same as
/// `makepad_network::clone_tcp` (which says why); keep the two alike.
pub(crate) fn clone_tcp(s: &std::net::TcpStream) -> io::Result<std::net::TcpStream> {
    let clone = s.try_clone()?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT};
        unsafe { SetHandleInformation(HANDLE(clone.as_raw_socket() as *mut core::ffi::c_void), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }
            .map_err(|_| io::Error::last_os_error())?;
    }
    Ok(clone)
}

/// Writes a secret readable only by its owner (unix mode 0600; on Windows the directory's ACL
/// governs).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// Sets CREATE_NO_WINDOW on Windows. Call before configuring any additional flags.
pub(crate) fn no_console_window(command: &mut std::process::Command) {
    #[cfg(windows)]
    windows::process::no_window(command, 0);
    #[cfg(not(windows))]
    let _ = command;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_random_fills_and_write_private_is_owner_only() {
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        os_random(&mut a).unwrap();
        os_random(&mut b).unwrap();
        assert_ne!(a, [0u8; 32], "os_random left the buffer untouched");
        assert_ne!(a, b, "os_random gave the same bytes twice");

        let dir = crate::carrier::unix::test_root().join(format!("os-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secret.txt");
        write_private(&path, b"one").unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two", "write_private replaces the file");
        assert!(!path.with_extension("tmp").exists(), "write_private left its temp file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600, "write_private's file is readable by others");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
