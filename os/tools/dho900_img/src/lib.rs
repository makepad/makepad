#![forbid(unsafe_code)]

//! Image tool for MakepadOS on the Rigol DHO900 (RK3399).
//!
//! - `sha1`: SHA-1 (RFC 3174), for the boot image's id.
//! - `image`: the arm64 `Image` check (magic `ARM\x64` at 0x38, `text_offset` 0, 4-byte
//!   length, fits below the loader's kernel limit) and the flattening of the kernel ELF into
//!   an `Image`.
//! - `rsce`: the Rockchip resource container that carries `rk-kernel.dtb`.
//! - `bootimg`: the Android boot image, header version 0, the stock loader takes from the
//!   `recovery` partition.
//! - `store_img`: a `makepad-store` image (the standard-library bundle and the driver sources
//!   under `/drivers/`) to ride as the boot image's RAM disk.
//! - `ed25519`, `pkg` (from `makepad-os-dho900-pkg` in `pkg/`): the signed `.mkp-dho900` release
//!   package; `pkg_cli`: its `keygen`, `pack`, `verify-pkg`, `inspect-pkg` and `install-pkg`.
//! - `wifi_fw`: the RTL8822BU adapter's firmware and radio profile, from outside MakepadOS.

/// The signed-package code lives in the dependency-free `pkg/` crate so the desktop installer
/// can link it without this crate's RK3399 driver dependency.
pub use dho900_pkg::{ed25519, jit_cache, pkg};

pub mod adb_tcp;
pub mod bootimg;
pub mod flags;
pub mod image;
pub mod install;
pub mod install_backup;
pub mod lz4_pack;
pub mod ota;
pub mod ota_key;
pub mod patch_dtb;
pub mod pkg_cli;
pub mod recovery;
pub mod rsce;
pub mod sd_make;
pub mod sha1;
pub mod store_img;
pub mod terminal_initramfs;
pub mod usb_make;
pub mod wifi_fw;

/// What went wrong, in words for the command line.
pub type Result<T> = core::result::Result<T, String>;

pub(crate) fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub(crate) fn put_le32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// A NUL-padded field's text up to its first NUL.
pub(crate) fn c_str(field: &[u8]) -> &[u8] {
    &field[..field.iter().position(|&c| c == 0).unwrap_or(field.len())]
}

/// Build a sparse regular file beside the destination, then publish the verified image. A
/// `private` image (one that carries a key) is created `0600` on Unix, before any byte is in it.
pub fn write_image<T>(
    path: &std::path::Path,
    len: u64,
    private: bool,
    build: impl FnOnce(&mut std::fs::File) -> Result<T>,
) -> Result<T> {
    use std::{
        fs,
        io::ErrorKind,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    match fs::symlink_metadata(path) {
        Ok(info) if !info.is_file() => return Err(format!("{}: expected a regular image file", path.display())),
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.to_string()),
        _ => {}
    }
    let (temp, mut file) = loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_file_name(format!(".dho900-img-{}-{n}.tmp", std::process::id()));
        if temp == path {
            continue;
        }
        let mut opts = fs::OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&temp) {
            Ok(f) => break (temp, f),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", temp.display())),
        }
    };
    let result = (|| {
        #[cfg(unix)]
        if private {
            // The umask can only clear bits at creation: pin the mode to exactly 0600.
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600)).map_err(|e| format!("protect image: {e}"))?;
        }
        #[cfg(not(unix))]
        let _ = private;
        file.set_len(len).map_err(|e| format!("size image: {e}"))?;
        let result = build(&mut file)?;
        file.sync_all().map_err(|e| format!("flush image: {e}"))?;
        drop(file);
        fs::rename(&temp, path).map_err(|e| format!("publish {}: {e}", path.display()))?;
        Ok(result)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
pub(crate) fn test_kernel(len: usize) -> Vec<u8> {
    use makepad_os_core::arm64::{branch_to, ImageHeader, IMAGE_FLAGS_4K_ANYWHERE, IMAGE_HEADER_LEN};
    let mut image = vec![0xdb; len];
    image[..IMAGE_HEADER_LEN].copy_from_slice(
        &ImageHeader { code0: branch_to(64), text_offset: 0, image_size: len as u64, flags: IMAGE_FLAGS_4K_ANYWHERE }
            .encode(),
    );
    image
}
