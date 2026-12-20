//! Shared Apple Silicon installer and USB companion for the desktop and CLI.
pub mod apfs;
pub mod boot_select;
pub mod dedicated_stub;
mod dedicated_update;
pub mod elevated;
pub mod host;
pub mod host_assets;
pub mod ipsw_range;
pub mod plist;
pub(crate) mod progress_stream;
pub mod scripts;
pub mod sim;
pub mod staging;
mod store_image;
mod store_frame;
pub mod stub;
pub mod usb_companion;

pub use apfs::*;
pub use boot_select::{StartupAction, StartupChoice, StartupDisks, StartupOs, StartupVolume};
pub use dedicated_stub::*;
pub use dedicated_update::*;
pub use elevated::{run_privileged_op, PrivilegedOpRequest};
pub use host::*;
pub use host_assets::{
    HostCompanionOptions, HostCompanionSummary, StagedBrcmFile, StagedFleetIdentity,
};
#[cfg(feature = "ipsw-fetch")]
pub use ipsw_range::HttpRangeSource;
pub use ipsw_range::{extract_zip64_entry_verified, read_zip64_central_directory, RangeSource, Zip64Entry};
pub use plist::{parse_plist, Plist};
pub use staging::*;
use std::sync::atomic::Ordering;
pub use stub::*;
pub use usb_companion::*;

pub type Result<T> = std::result::Result<T, InstallerError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallerError {
    ProtectedTarget { target: String, reason: &'static str },
    InvalidVolumeName(String),
    InvalidTargetPath(String),
    InvalidPayload(String),
    InsufficientSpace { free_bytes: u64, need_bytes: u64 },
    MissingPrebootLocalPolicy { volume: String },
    SealedSystemWithoutData { volume: String },
    ToolFailed { tool: &'static str, detail: String },
    ElevatedRejected(String),
    Network(String),
    Zip64(String),
    Usb(String),
    Cancelled,
    Io(String),
}

#[derive(Clone, Debug)]
pub struct ProgressEvent {
    pub phase: String,
    pub percent: u8, // 0..=100
    pub detail: String,
    pub simulated: bool,
}

#[derive(Default)]
struct Cancellation {
    cancelled: std::sync::atomic::AtomicBool,
    #[cfg(target_os = "macos")]
    transfers: std::sync::Mutex<Vec<std::sync::Weak<std::fs::File>>>,
}
#[derive(Clone, Default)]
pub struct CancelFlag {
    state: std::sync::Arc<Cancellation>,
    #[cfg(target_os = "macos")]
    parent: Option<std::sync::Arc<std::fs::File>>,
}
#[cfg(target_os = "macos")]
fn transfer_lock(file: &std::fs::File, op: i32) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    if unsafe { flock(file.as_raw_fd(), op) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
impl CancelFlag {
    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::Release);
        #[cfg(target_os = "macos")]
        for lease in self.state.transfers.lock().unwrap().drain(..).filter_map(|f| f.upgrade()) {
            let _ = transfer_lock(&lease, 8); // LOCK_UN, wakes no blocking installer calls.
        }
    }
    pub fn is_cancelled(&self) -> bool {
        if self.state.cancelled.load(Ordering::Acquire) {
            return true;
        }
        #[cfg(target_os = "macos")]
        if let Some(parent) = &self.parent {
            // The caller holds the lock until cancellation or exit. A released
            // lock can only stop a transaction, never authorize a disk operation.
            match transfer_lock(parent, 2 | 4) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return false,
                Ok(()) => { let _ = transfer_lock(parent, 8); }
                Err(_) => {}
            }
            self.state.cancelled.store(true, Ordering::Release);
            return true;
        }
        false
    }
    #[cfg(target_os = "macos")]
    pub(crate) fn hold_transfer(&self, path: &std::path::Path) -> Result<std::sync::Arc<std::fs::File>> {
        let file = std::sync::Arc::new(std::fs::File::open(path)?);
        transfer_lock(&file, 2 | 4)?;
        let mut transfers = self.state.transfers.lock().unwrap();
        self.check()?;
        transfers.retain(|f| f.strong_count() > 0);
        transfers.push(std::sync::Arc::downgrade(&file));
        Ok(file)
    }
    #[cfg(target_os = "macos")]
    pub(crate) fn watch_transfer(path: &std::path::Path) -> Result<Self> {
        let flag = Self { parent: Some(std::sync::Arc::new(std::fs::File::open(path)?)), ..Default::default() };
        flag.check()?;
        Ok(flag)
    }
    pub(crate) fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(InstallerError::Cancelled)
        } else {
            Ok(())
        }
    }
}

impl std::fmt::Display for InstallerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use InstallerError::*;
        match self {
            ProtectedTarget { target, reason } => write!(f, "Protected target {target}: {reason}"),
            InvalidVolumeName(s) => write!(f, "Invalid APFS volume name {s:?}"),
            InvalidTargetPath(s) => write!(f, "Invalid target path {s:?}"),
            InsufficientSpace { free_bytes, need_bytes } => {
                write!(f, "{need_bytes} bytes required, {free_bytes} available")
            }
            MissingPrebootLocalPolicy { volume } => write!(f, "{volume} needs a paired Recovery installation"),
            SealedSystemWithoutData { volume } => write!(f, "{volume} needs its mounted writable Data volume"),
            ToolFailed { tool, detail } => write!(f, "{tool}: {detail}"),
            InvalidPayload(s) | ElevatedRejected(s) | Network(s) | Zip64(s) | Usb(s) | Io(s) => f.write_str(s),
            Cancelled => f.write_str("Cancelled"),
        }
    }
}

impl std::error::Error for InstallerError {}
impl From<std::io::Error> for InstallerError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(out, "{b:02x}").unwrap();
    }
    out
}

#[cfg(test)]
pub(crate) struct TestDir(pub std::path::PathBuf);
#[cfg(test)]
impl TestDir {
    pub fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "makepad-installer-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("test directory: {e}"),
            }
        }
    }
}

#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

// SHA-384 for the ticket named by boot/active, using the FIPS 180-4 compression from net/src/hash_ext.rs.
// Stream the ticket from its pinned file, including the final length block.
#[cfg(unix)]
pub(crate) fn ticket_sha384(mut input: impl std::io::Read) -> Result<String> {
    const SHA384_INIT: [u64; 8] = [
        0xcbbb9d5dc1059ed8,
        0x629a292a367cd507,
        0x9159015a3070dd17,
        0x152fecd8f70e5939,
        0x67332667ffc00b31,
        0x8eb44a8768581511,
        0xdb0c2e0d64f98fa7,
        0x47b5481dbefa4fa4,
    ];

    const SHA512_K: [u64; 80] = [
        0x428a2f98d728ae22,
        0x7137449123ef65cd,
        0xb5c0fbcfec4d3b2f,
        0xe9b5dba58189dbbc,
        0x3956c25bf348b538,
        0x59f111f1b605d019,
        0x923f82a4af194f9b,
        0xab1c5ed5da6d8118,
        0xd807aa98a3030242,
        0x12835b0145706fbe,
        0x243185be4ee4b28c,
        0x550c7dc3d5ffb4e2,
        0x72be5d74f27b896f,
        0x80deb1fe3b1696b1,
        0x9bdc06a725c71235,
        0xc19bf174cf692694,
        0xe49b69c19ef14ad2,
        0xefbe4786384f25e3,
        0x0fc19dc68b8cd5b5,
        0x240ca1cc77ac9c65,
        0x2de92c6f592b0275,
        0x4a7484aa6ea6e483,
        0x5cb0a9dcbd41fbd4,
        0x76f988da831153b5,
        0x983e5152ee66dfab,
        0xa831c66d2db43210,
        0xb00327c898fb213f,
        0xbf597fc7beef0ee4,
        0xc6e00bf33da88fc2,
        0xd5a79147930aa725,
        0x06ca6351e003826f,
        0x142929670a0e6e70,
        0x27b70a8546d22ffc,
        0x2e1b21385c26c926,
        0x4d2c6dfc5ac42aed,
        0x53380d139d95b3df,
        0x650a73548baf63de,
        0x766a0abb3c77b2a8,
        0x81c2c92e47edaee6,
        0x92722c851482353b,
        0xa2bfe8a14cf10364,
        0xa81a664bbc423001,
        0xc24b8b70d0f89791,
        0xc76c51a30654be30,
        0xd192e819d6ef5218,
        0xd69906245565a910,
        0xf40e35855771202a,
        0x106aa07032bbd1b8,
        0x19a4c116b8d2d0c8,
        0x1e376c085141ab53,
        0x2748774cdf8eeb99,
        0x34b0bcb5e19b48a8,
        0x391c0cb3c5c95a63,
        0x4ed8aa4ae3418acb,
        0x5b9cca4f7763e373,
        0x682e6ff3d6b2b8a3,
        0x748f82ee5defb2fc,
        0x78a5636f43172f60,
        0x84c87814a1f0ab72,
        0x8cc702081a6439ec,
        0x90befffa23631e28,
        0xa4506cebde82bde9,
        0xbef9a3f7b2c67915,
        0xc67178f2e372532b,
        0xca273eceea26619c,
        0xd186b8c721c0c207,
        0xeada7dd6cde0eb1e,
        0xf57d4f7fee6ed178,
        0x06f067aa72176fba,
        0x0a637dc5a2c898a6,
        0x113f9804bef90dae,
        0x1b710b35131c471b,
        0x28db77f523047d84,
        0x32caab7b40c72493,
        0x3c9ebe0a15c9bebc,
        0x431d67c49c100d4c,
        0x4cc5d4becb3e42b6,
        0x597f299cfc657e2a,
        0x5fcb6fab3ad6faec,
        0x6c44198c4a475817,
    ];

    fn sha512_compress(state: &mut [u64; 8], block: &[u8; 128]) {
        let mut w = [0u64; 80];
        for i in 0..16 {
            let o = i * 8;
            w[i] = u64::from_be_bytes([
                block[o],
                block[o + 1],
                block[o + 2],
                block[o + 3],
                block[o + 4],
                block[o + 5],
                block[o + 6],
                block[o + 7],
            ]);
        }
        for i in 16..80 {
            let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
            let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..80 {
            let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
            let ch = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA512_K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }

    let mut state = SHA384_INIT;
    let mut block = [0; 128];
    let mut used = 0;
    let mut length = 0u128;
    loop {
        let n = input.read(&mut block[used..])?;
        if n == 0 {
            break;
        }
        length += n as u128;
        used += n;
        if used == block.len() {
            sha512_compress(&mut state, &block);
            used = 0;
        }
    }
    block[used..].fill(0);
    block[used] = 0x80;
    if used >= 112 {
        sha512_compress(&mut state, &block);
        block.fill(0);
    }
    block[112..].copy_from_slice(&(length * 8).to_be_bytes());
    sha512_compress(&mut state, &block);
    Ok(state[..6].iter().map(|w| format!("{w:016X}")).collect())
}
