//! The arm64 `Image` the loader starts: its 64-byte header (Documentation of the arm64 boot
//! protocol: `code0`, `text_offset`, `image_size`, `flags`, magic `ARM\x64` at 0x38) and the
//! flattening of the kernel's ELF into one.

use crate::Result;
use makepad_os_core::arm64::{ImageHeader, IMAGE_HEADER_LEN};
use makepad_os_core::elf::{ParsedElf64, EM_AARCH64};

/// Where the stock loader puts the kernel, and the end of the room it gives it.
pub const KERNEL_ADDR: u64 = 0x0028_0000;
pub const KERNEL_LIMIT: u64 = 0x0020_0000 + 0x0380_0000;

/// What the check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    pub header: ImageHeader,
    pub file_len: usize,
    /// The bytes the kernel takes in RAM: `image_size`, or the file when that is 0.
    pub ram_len: u64,
}

pub fn verify_image(bytes: &[u8]) -> Result<ImageInfo> {
    if bytes.len() < IMAGE_HEADER_LEN {
        return Err(format!("{} bytes: shorter than the 64-byte arm64 Image header", bytes.len()));
    }
    let header = ImageHeader::parse(bytes).map_err(|_| "no arm64 Image magic (ARM\\x64 at 0x38)".to_string())?;
    if header.text_offset != 0 {
        return Err(format!("text_offset {:#x}: the loader enters at {KERNEL_ADDR:#x}, so it must be 0", header.text_offset));
    }
    if bytes.len() % 4 != 0 {
        return Err(format!("{} bytes: the loader hashes with the crypto engine, so the length must be a multiple of 4", bytes.len()));
    }
    if !header.code0_is_branch() {
        return Err(format!("code0 {:#010x} is not a branch past the header", header.code0));
    }
    let ram_len = (bytes.len() as u64).max(header.image_size);
    if header.image_size != 0 && header.image_size < bytes.len() as u64 {
        return Err(format!("image_size {:#x} is smaller than the file ({:#x})", header.image_size, bytes.len()));
    }
    if KERNEL_ADDR + ram_len > KERNEL_LIMIT {
        return Err(format!("{ram_len:#x} bytes from {KERNEL_ADDR:#x} run past the loader's kernel limit {KERNEL_LIMIT:#x}"));
    }
    Ok(ImageInfo { header, file_len: bytes.len(), ram_len })
}

/// The `Image` of a linked kernel: every `PT_LOAD`'s file bytes at its offset from the lowest
/// one, padded to 4 bytes. BSS is not in the file; the header's `image_size` covers it.
pub fn elf_to_image(elf: &[u8]) -> Result<Vec<u8>> {
    let parsed = ParsedElf64::parse_in_range(elf, EM_AARCH64, 0, u64::MAX).map_err(|e| format!("not a loadable arm64 ELF: {e:?}"))?;
    let segs = parsed.segments();
    let base = segs.iter().map(|s| s.vaddr).min().ok_or("the ELF has no PT_LOAD segment")?;
    let end = segs.iter().filter(|s| s.filesz != 0).map(|s| s.vaddr + s.filesz).max().unwrap_or(base);
    let len = usize::try_from(end - base).map_err(|_| "the segments span too much")?;
    let mut out = vec![0u8; len.next_multiple_of(4)];
    for s in segs.iter().filter(|s| s.filesz != 0) {
        let at = (s.vaddr - base) as usize;
        let from = s.offset as usize;
        out[at..at + s.filesz as usize].copy_from_slice(&elf[from..from + s.filesz as usize]);
    }
    Ok(out)
}

/// An `Image` from either form: ELF files are flattened, anything else is taken as is.
pub fn load_kernel(bytes: Vec<u8>) -> Result<Vec<u8>> {
    if bytes.starts_with(b"\x7fELF") {
        elf_to_image(&bytes)
    } else {
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::arm64::{branch_to, IMAGE_FLAGS_4K_ANYWHERE};

    fn image(len: usize, image_size: u64) -> Vec<u8> {
        let h = ImageHeader { code0: branch_to(64), text_offset: 0, image_size, flags: IMAGE_FLAGS_4K_ANYWHERE };
        let mut b = vec![0u8; len];
        b[..IMAGE_HEADER_LEN].copy_from_slice(&h.encode());
        b
    }

    #[test]
    fn image_check_accepts_a_kernel_and_names_each_defect() {
        let good = image(0x2000, 0x10_0000);
        let info = verify_image(&good).expect("a well-formed Image");
        assert_eq!((info.file_len, info.ram_len, info.header.flags), (0x2000, 0x10_0000, 0xA), "sizes and flags read back");

        let mut bad_magic = good.clone();
        bad_magic[0x38] = b'X';
        assert!(verify_image(&bad_magic).unwrap_err().contains("magic"), "magic");

        let mut offset = good.clone();
        offset[8] = 0x80; // text_offset 0x80
        assert!(verify_image(&offset).unwrap_err().contains("text_offset"), "text_offset");

        let mut odd = good.clone();
        odd.push(0);
        assert!(verify_image(&odd).unwrap_err().contains("multiple of 4"), "length");

        let too_big = image(0x2000, KERNEL_LIMIT);
        assert!(verify_image(&too_big).unwrap_err().contains("limit"), "kernel limit");

        assert!(verify_image(&good[..32]).unwrap_err().contains("shorter"), "truncated");

        let mut no_branch = good.clone();
        no_branch[..4].copy_from_slice(&0xD503_201Fu32.to_le_bytes()); // nop
        assert!(verify_image(&no_branch).unwrap_err().contains("branch"), "code0");

        assert_eq!(load_kernel(good.clone()).unwrap(), good, "a raw Image passes through");
    }
}
