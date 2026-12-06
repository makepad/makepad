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

pub mod bootimg;
pub mod image;
pub mod ota;
pub mod patch_dtb;
pub mod rsce;
pub mod sha1;
pub mod store_img;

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
