//! The host's CSPRNG as an [`EntropySource`]: what backs the guest's
//! `RNDR`/`RNDRRS` and the 64 bytes of every `ResumeSeed`.
//!
//! It fails closed. On Unix it reads `/dev/urandom` (the opened descriptor
//! must be a character device) with `read_exact`; any error or short read
//! makes `fill_bytes` return `false`, and the caller refuses to resume. On
//! Linux it first reads one byte from `/dev/random` (also a character
//! device), which waits until the kernel CRNG is initialised (Linux 5.6+),
//! so an early-boot host never serves an unseeded `/dev/urandom`. It never
//! falls back to a time-based or other weak seed. On MakepadOS the host
//! checks the kernel's hardware entropy flag before every draw.
use makepad_os_arm64_softvm::EntropySource;
use std::io;

/// Static platform limitations. Hardware readiness on MakepadOS is checked at run time.
pub const UNSUPPORTED_REASON: Option<&str> = if cfg!(any(unix, makepad_os)) {
    None
} else {
    Some("no OS CSPRNG source on this platform")
};

/// The host operating system's CSPRNG.
#[derive(Debug, Default)]
pub struct OsEntropySource {
    #[cfg(all(unix, not(makepad_os)))]
    urandom: Option<std::fs::File>,
}

impl OsEntropySource {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fills `dst`, or says why it could not.
    pub fn try_fill(&mut self, dst: &mut [u8]) -> io::Result<()> {
        #[cfg(makepad_os)]
        {
            if makepad_os_core::hal::try_fill_crypto(dst) {
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::Unsupported, "MakepadOS hardware-seeded CSPRNG unavailable"))
            }
        }
        #[cfg(all(unix, not(makepad_os)))]
        {
            use std::io::Read;
            use std::os::unix::fs::FileTypeExt;
            let open_char_device = |path: &str| -> io::Result<std::fs::File> {
                let file = std::fs::File::open(path)?;
                if !file.metadata()?.file_type().is_char_device() {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{path} is not a character device")));
                }
                Ok(file)
            };
            if self.urandom.is_none() {
                #[cfg(target_os = "linux")]
                open_char_device("/dev/random")?.read_exact(&mut [0u8; 1])?;
                self.urandom = Some(open_char_device("/dev/urandom")?);
            }
            let result = self.urandom.as_mut().map_or(Ok(()), |file| file.read_exact(dst));
            if result.is_err() {
                // Reopened on the next call rather than trusted again.
                self.urandom = None;
            }
            result
        }
        #[cfg(not(any(unix, makepad_os)))]
        {
            let _ = dst;
            Err(io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED_REASON.unwrap_or("unsupported")))
        }
    }
}

impl EntropySource for OsEntropySource {
    fn fill_bytes(&mut self, dst: &mut [u8]) -> bool {
        self.try_fill(dst).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makepad_os_requires_hardware_entropy_and_a_complete_draw() {
        use makepad_os_core::abi::{BOOT_FLAG_HW_CSPRNG, BOOT_FLAG_KVM};
        use makepad_os_core::hal::getrandom_crypto_status;

        let mut seed = [0xa5u8; 64];
        for len in [0, seed.len()] {
            assert_eq!(getrandom_crypto_status(BOOT_FLAG_KVM, len, || panic!("weak draw")), 0);
        }
        let ready = BOOT_FLAG_KVM | BOOT_FLAG_HW_CSPRNG;
        assert_eq!(getrandom_crypto_status(ready, 0, || 0), 1);
        for count in [0, seed.len() - 1, seed.len() + 1] {
            assert_eq!(getrandom_crypto_status(ready, seed.len(), || count), 0);
        }
        assert_eq!(getrandom_crypto_status(ready, seed.len(), || {
            seed.fill(0x37);
            seed.len()
        }), 1);
        assert_eq!(seed, [0x37; 64]);
    }

    #[test]
    fn os_entropy_is_non_degenerate_and_fails_closed_only_where_unsupported() {
        let mut source = OsEntropySource::new();
        if UNSUPPORTED_REASON.is_some() || (cfg!(makepad_os) && !source.fill_bytes(&mut [])) {
            let mut buf = [0u8; 64];
            assert_eq!(source.try_fill(&mut buf).unwrap_err().kind(), io::ErrorKind::Unsupported);
            assert!(!source.fill_bytes(&mut buf), "an unsupported platform must refuse, not invent entropy");
            assert_eq!(buf, [0u8; 64]);
            return;
        }
        // Two 64-byte draws (a ResumeSeed's size): both succeed, neither is
        // all zero, and they differ. Each failing by chance is 2^-512.
        let (mut a, mut b) = ([0u8; 64], [0u8; 64]);
        assert!(source.fill_bytes(&mut a));
        assert!(source.fill_bytes(&mut b));
        assert_ne!(a, [0u8; 64]);
        assert_ne!(b, [0u8; 64]);
        assert_ne!(a, b, "consecutive draws must differ");
        // Byte values spread: 4 KiB of output takes most of the 256 values.
        let mut big = vec![0u8; 4096];
        assert!(source.fill_bytes(&mut big));
        let mut seen = [false; 256];
        for byte in &big {
            seen[*byte as usize] = true;
        }
        assert!(seen.iter().filter(|s| **s).count() > 200, "4 KiB of CSPRNG output covers most byte values");
        // The trait's helper works on top.
        assert!(source.next_u64().is_some());
        // An empty fill is fine.
        assert!(source.fill_bytes(&mut []));
    }
}
