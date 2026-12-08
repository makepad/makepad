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

pub mod adb_tcp;
pub mod bootimg;
pub mod image;
pub mod install;
pub mod lz4_pack;
pub mod ota;
pub mod patch_dtb;
pub mod recovery;
pub mod rsce;
pub mod sd_make;
pub mod sha1;
pub mod store_img;
pub mod usb_make;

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

/// Build a sparse regular file beside the destination, then publish the verified image.
pub(crate) fn write_image<T>(
    path: &std::path::Path,
    len: u64,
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
        match fs::OpenOptions::new().read(true).write(true).create_new(true).open(&temp) {
            Ok(f) => break (temp, f),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", temp.display())),
        }
    };
    let result = (|| {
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
