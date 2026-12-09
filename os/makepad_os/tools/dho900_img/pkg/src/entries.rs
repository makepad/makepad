//! Content checks for the well-known package entries, by name. `dho900-img` runs them when it
//! packs and before it installs; the desktop installer's Dry Run runs the same ones, so a
//! simulation refuses what the real run would refuse.
//!
//! What is checked offline: the JIT host is an AArch64 ELF64 (decompressed from its
//! `MKPLZ401` container, every block CRC and the payload SHA-256 verified on the way), the
//! standard library is an `MKPBDL01` bundle, the git packs have valid extent headers, the
//! recovery image starts with an Android boot header (the full loader check is
//! `dho900-img`'s `bootimg::verify`), and the kernel carries the arm64 `Image` magic.

use crate::pkg::names;
use makepad_os_core::arm64::{IMAGE_MAGIC, IMAGE_MAGIC_OFFSET};
use makepad_os_core::lz4_boot;
use makepad_os_core::store::{Bundle, GitPackExtentHeader};

/// The largest JIT host the scope's loader maps (the kernel's limit).
pub const MAX_JIT_BYTES: u64 = 128 << 20;
const EM_AARCH64: u16 = 183;
const ANDROID_PAGE: usize = 2048;

/// An ELF64 little-endian AArch64 file header.
pub fn check_elf_aarch64(elf: &[u8]) -> Result<(), String> {
    if elf.len() < 64 || &elf[..4] != b"\x7fELF" {
        return Err("not an ELF file".into());
    }
    if elf[4] != 2 || elf[5] != 1 {
        return Err("not a 64-bit little-endian ELF file".into());
    }
    match u16::from_le_bytes([elf[18], elf[19]]) {
        EM_AARCH64 => Ok(()),
        machine => Err(format!("ELF machine {machine}, not AArch64 ({EM_AARCH64})")),
    }
}

/// The bytes inside an `MKPLZ401` container, with its header, block CRCs and payload SHA-256
/// verified.
pub fn unpack_jit(container: &[u8]) -> Result<Vec<u8>, String> {
    let bad = |e| format!("invalid MKPLZ401 container: {e:?}");
    let header = lz4_boot::parse_header(container, MAX_JIT_BYTES).map_err(bad)?;
    let mut out = vec![0; header.uncompressed_len as usize];
    let (_, n) = lz4_boot::decompress_image(container, &mut out, MAX_JIT_BYTES).map_err(bad)?;
    out.truncate(n);
    Ok(out)
}

/// A JIT host as `pack` takes it: an ELF file or an `MKPLZ401` container, AArch64 either way.
pub fn check_jit(bytes: &[u8]) -> Result<(), String> {
    if lz4_boot::is_mkplz4(bytes) {
        return check_elf_aarch64(&unpack_jit(bytes)?);
    }
    if bytes.len() as u64 > MAX_JIT_BYTES {
        return Err(format!("larger than the loader's {} MiB", MAX_JIT_BYTES >> 20));
    }
    check_elf_aarch64(bytes)
}

/// What can be checked offline about one entry's content. Unknown names pass.
pub fn check_entry(name: &str, bytes: &[u8]) -> Result<(), String> {
    let result = match name {
        names::JIT_ELF if !lz4_boot::is_mkplz4(bytes) => Err("not an MKPLZ401 container".into()),
        names::JIT_ELF => check_jit(bytes),
        names::STD_BUNDLE => Bundle::parse(bytes).map(|_| ()).map_err(|e| format!("not an MKPBDL01 bundle ({e:?})")),
        names::GIT_PACK | names::COMMERCIAL_PACK => GitPackExtentHeader::decode(bytes, bytes.len() as u64)
            .map(|_| ())
            .map_err(|e| format!("not a MakepadOS git pack ({e:?})")),
        names::RECOVERY if bytes.len() < ANDROID_PAGE || !bytes.starts_with(b"ANDROID!") => {
            Err("not an Android boot image".into())
        }
        names::KERNEL if bytes.get(IMAGE_MAGIC_OFFSET..IMAGE_MAGIC_OFFSET + 4) != Some(&IMAGE_MAGIC.to_le_bytes()[..]) => {
            Err("not an arm64 Image".into())
        }
        _ => Ok(()),
    };
    result.map_err(|e| format!("{name}: {e}"))
}

/// A minimal ELF64 AArch64 header followed by `body`, for tests on both sides.
#[doc(hidden)]
pub fn test_elf(body: &[u8]) -> Vec<u8> {
    let mut elf = vec![0u8; 64];
    elf[..4].copy_from_slice(b"\x7fELF");
    elf[4] = 2;
    elf[5] = 1;
    elf[6] = 1;
    elf[18..20].copy_from_slice(&EM_AARCH64.to_le_bytes());
    elf.extend_from_slice(body);
    elf
}

/// An `MKPLZ401` container that stores `raw` in uncompressed blocks, for tests on both sides.
#[doc(hidden)]
pub fn test_mkplz4(raw: &[u8]) -> Vec<u8> {
    use lz4_boot::{Lz4BootHeader, MKPLZ4_FLAG_BLOCK_CRC, MKPLZ4_FLAG_SHA256, MKPLZ4_HEADER_LEN, MKPLZ4_MIN_BLOCK_SIZE};
    let block = MKPLZ4_MIN_BLOCK_SIZE as usize;
    let chunks: Vec<&[u8]> = raw.chunks(block).collect();
    let header = Lz4BootHeader {
        version: lz4_boot::MKPLZ4_VERSION,
        flags: MKPLZ4_FLAG_SHA256 | MKPLZ4_FLAG_BLOCK_CRC,
        uncompressed_len: raw.len() as u64,
        block_size: block as u32,
        block_count: chunks.len() as u32,
        payload_sha256: crate::sha256(raw),
    };
    let mut head = [0u8; MKPLZ4_HEADER_LEN];
    header.write_to(&mut head);
    let mut out = head.to_vec();
    for c in &chunks {
        let len = c.len() as u32;
        out.extend(lz4_boot::encode_block_entry(len | lz4_boot::MKPLZ4_COMP_RAW_BIT, len, lz4_boot::crc32_ieee(c)));
    }
    for c in &chunks {
        out.extend_from_slice(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_checked_by_content() {
        let elf = test_elf(&[7; 40_000]);
        check_jit(&elf).unwrap();
        let packed = test_mkplz4(&elf);
        assert_eq!(unpack_jit(&packed).unwrap(), elf, "raw blocks round-trip");
        check_entry(names::JIT_ELF, &packed).unwrap();
        assert!(check_entry(names::JIT_ELF, &elf).unwrap_err().contains("MKPLZ401"), "stored JIT is compressed");
        let mut x86 = elf.clone();
        x86[18..20].copy_from_slice(&62u16.to_le_bytes());
        assert!(check_jit(&x86).unwrap_err().contains("not AArch64"));
        assert!(check_jit(&test_mkplz4(&x86)).unwrap_err().contains("not AArch64"), "the ELF inside is checked");
        let mut elf32 = elf.clone();
        elf32[4] = 1;
        assert!(check_jit(&elf32).unwrap_err().contains("64-bit"));
        assert!(check_jit(&packed[..packed.len() - 1]).unwrap_err().contains("MKPLZ401"), "truncated container");
        let mut corrupt = packed.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(check_jit(&corrupt).is_err(), "a flipped payload byte fails the block CRC");
        assert!(check_entry(names::STD_BUNDLE, b"bundle").unwrap_err().contains("std-bundle"));
        assert!(check_entry(names::GIT_PACK, &[3; 300]).unwrap_err().contains("git pack"));
        assert!(check_entry(names::RECOVERY, &[0; 4096]).unwrap_err().contains("Android"));
        assert!(check_entry(names::KERNEL, &[0; 4096]).unwrap_err().contains("arm64"));
        check_entry(names::HOTLOAD_DOC, b"# any text").unwrap();
    }
}
