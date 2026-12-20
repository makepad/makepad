//! The Android boot image, header version 0, that the DHO900's stock Rockchip loader takes
//! from the `recovery` partition: a 2048-byte header page, then the kernel, the RAM disk and
//! the second stage (here the `RSCE` with the device tree), each padded to whole pages.
//!
//! Header (little-endian): magic `ANDROID!` at 0, kernel size and address at 8 and 12, RAM
//! disk size and address at 16 and 20, second size and address at 24 and 28, tags address at
//! 32, page size at 36, header version at 40, OS version at 44, name at 48 (16 bytes), command
//! line at 64 (512), id at 576 (32), extra command line at 608 (1024).
//!
//! The id is SHA-1 over each section followed by its length (le32), then header bytes 32..576,
//! zero-padded to 32 bytes; the loader refuses an image whose id does not match. It hashes
//! with the SoC's crypto engine, so each section's length is a multiple of 4.

use crate::sha1::Sha1;
use crate::{c_str, image, le32, put_le32, rsce, Result};

pub const MAGIC: &[u8; 8] = b"ANDROID!";
pub const PAGE: usize = 2048;
pub const KERNEL_ADDR: u32 = image::KERNEL_ADDR as u32;
pub const RAMDISK_ADDR: u32 = 0x04BF_0000;
/// RAM disk and second stage together.
pub const RAMDISK_SECOND_LIMIT: usize = 0x0300_0000;
/// The `recovery` partition: 0x20000 sectors.
pub const RECOVERY_BYTES: usize = 0x20000 * 512;
const NAME_AT: usize = 48;
const CMDLINE_AT: usize = 64;
const ID_AT: usize = 576;
const HEADER_END: usize = 1632;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootParts {
    pub kernel: Vec<u8>,
    pub ramdisk: Vec<u8>,
    pub second: Vec<u8>,
    pub name: String,
    pub cmdline: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootInfo {
    pub kernel_size: u32,
    pub kernel_addr: u32,
    pub ramdisk_size: u32,
    pub ramdisk_addr: u32,
    pub second_size: u32,
    pub second_addr: u32,
    pub page_size: u32,
    pub header_version: u32,
    pub name: String,
    pub cmdline: String,
    pub id: [u8; 32],
    /// The id recomputed from the sections.
    pub computed_id: [u8; 32],
    pub total_len: usize,
}

impl BootInfo {
    pub fn id_ok(&self) -> bool {
        self.id == self.computed_id
    }
}

/// The id over the sections and the header's address fields (bytes 32..576 of the header).
pub fn compute_id(kernel: &[u8], ramdisk: &[u8], second: &[u8], header: &[u8]) -> [u8; 32] {
    let mut h = Sha1::new();
    for part in [kernel, ramdisk, second] {
        h.update(part);
        h.update(&(part.len() as u32).to_le_bytes());
    }
    h.update(&header[32..ID_AT]);
    let mut id = [0u8; 32];
    id[..20].copy_from_slice(&h.finish());
    id
}

fn pad_page(out: &mut Vec<u8>) {
    out.resize(out.len().next_multiple_of(PAGE), 0);
}

/// Builds the image. The kernel must pass the `Image` check; the RAM disk is zero-padded to a
/// multiple of 4; the second stage must be an `RSCE` with `rk-kernel.dtb`.
pub fn build(parts: &BootParts) -> Result<Vec<u8>> {
    image::verify_image(&parts.kernel)?;
    let entries = rsce::parse(&parts.second)?;
    if !entries.iter().any(|e| e.name == rsce::DTB_ENTRY) {
        return Err(format!("the second stage has no {}", rsce::DTB_ENTRY));
    }
    if parts.second.len() % 4 != 0 {
        return Err("the second stage's length is not a multiple of 4".into());
    }
    let mut ramdisk = parts.ramdisk.clone();
    ramdisk.resize(ramdisk.len().next_multiple_of(4), 0);
    if ramdisk.len() + parts.second.len() > RAMDISK_SECOND_LIMIT {
        return Err(format!("RAM disk and second stage take {:#x} bytes; the loader allows {RAMDISK_SECOND_LIMIT:#x}", ramdisk.len() + parts.second.len()));
    }
    if parts.name.len() >= 16 || parts.cmdline.len() >= 512 {
        return Err("the name takes at most 15 bytes and the command line 511".into());
    }

    let mut header = vec![0u8; PAGE];
    header[..8].copy_from_slice(MAGIC);
    put_le32(&mut header, 8, parts.kernel.len() as u32);
    put_le32(&mut header, 12, KERNEL_ADDR);
    put_le32(&mut header, 16, ramdisk.len() as u32);
    put_le32(&mut header, 20, RAMDISK_ADDR);
    put_le32(&mut header, 24, parts.second.len() as u32);
    // Second-stage address, tags address: 0. Header version and OS version: 0.
    put_le32(&mut header, 36, PAGE as u32);
    header[NAME_AT..NAME_AT + parts.name.len()].copy_from_slice(parts.name.as_bytes());
    header[CMDLINE_AT..CMDLINE_AT + parts.cmdline.len()].copy_from_slice(parts.cmdline.as_bytes());
    let id = compute_id(&parts.kernel, &ramdisk, &parts.second, &header);
    header[ID_AT..ID_AT + 32].copy_from_slice(&id);

    let mut out = header;
    for part in [&parts.kernel[..], &ramdisk[..], &parts.second[..]] {
        out.extend_from_slice(part);
        pad_page(&mut out);
    }
    if out.len() > RECOVERY_BYTES {
        return Err(format!("{:#x} bytes do not fit the recovery partition ({RECOVERY_BYTES:#x})", out.len()));
    }
    Ok(out)
}

fn sections(bytes: &[u8]) -> Result<(BootInfo, [std::ops::Range<usize>; 3])> {
    if bytes.len() < PAGE || &bytes[..8] != MAGIC {
        return Err("no ANDROID! boot image header".into());
    }
    let page = le32(bytes, 36) as usize;
    if page != PAGE {
        return Err(format!("page size {page}: the loader uses {PAGE}"));
    }
    let header_version = le32(bytes, 40);
    if header_version != 0 {
        return Err(format!("header version {header_version}: only version 0 is read here"));
    }
    let sizes = [le32(bytes, 8) as usize, le32(bytes, 16) as usize, le32(bytes, 24) as usize];
    let mut at = PAGE;
    let mut ranges = [0..0, 0..0, 0..0];
    for (r, &size) in ranges.iter_mut().zip(&sizes) {
        if at + size > bytes.len() {
            return Err("a section runs past the end of the file".into());
        }
        *r = at..at + size;
        at = (at + size).next_multiple_of(PAGE);
    }
    let text = |r: std::ops::Range<usize>| String::from_utf8_lossy(c_str(&bytes[r])).into_owned();
    let mut id = [0u8; 32];
    id.copy_from_slice(&bytes[ID_AT..ID_AT + 32]);
    let computed_id = compute_id(&bytes[ranges[0].clone()], &bytes[ranges[1].clone()], &bytes[ranges[2].clone()], &bytes[..HEADER_END]);
    let info = BootInfo {
        kernel_size: sizes[0] as u32,
        kernel_addr: le32(bytes, 12),
        ramdisk_size: sizes[1] as u32,
        ramdisk_addr: le32(bytes, 20),
        second_size: sizes[2] as u32,
        second_addr: le32(bytes, 28),
        page_size: page as u32,
        header_version,
        name: text(NAME_AT..CMDLINE_AT),
        cmdline: text(CMDLINE_AT..ID_AT),
        id,
        computed_id,
        total_len: at,
    };
    Ok((info, ranges))
}

pub fn inspect(bytes: &[u8]) -> Result<BootInfo> {
    sections(bytes).map(|(info, _)| info)
}

/// Every check the loader makes, and the ones that keep the kernel bootable: id, addresses,
/// the kernel `Image`, the `RSCE` with its device tree, the size limits.
pub fn verify(bytes: &[u8]) -> Result<BootInfo> {
    let (info, r) = sections(bytes)?;
    if !info.id_ok() {
        return Err("the id does not match the sections (the loader would refuse it)".into());
    }
    if (info.kernel_addr, info.ramdisk_addr) != (KERNEL_ADDR, RAMDISK_ADDR) {
        return Err(format!("addresses kernel {:#x} RAM disk {:#x}: the loader expects {KERNEL_ADDR:#x} and {RAMDISK_ADDR:#x}", info.kernel_addr, info.ramdisk_addr));
    }
    if [info.kernel_size, info.ramdisk_size, info.second_size].iter().any(|s| s % 4 != 0) {
        return Err("a section's length is not a multiple of 4".into());
    }
    image::verify_image(&bytes[r[0].clone()])?;
    if !rsce::parse(&bytes[r[2].clone()])?.iter().any(|e| e.name == rsce::DTB_ENTRY) {
        return Err(format!("the second stage has no {}", rsce::DTB_ENTRY));
    }
    if info.ramdisk_size as usize + info.second_size as usize > RAMDISK_SECOND_LIMIT || info.total_len > RECOVERY_BYTES {
        return Err("the image is larger than the loader or the recovery partition allows".into());
    }
    Ok(info)
}

pub fn unpack(bytes: &[u8]) -> Result<BootParts> {
    let (info, r) = sections(bytes)?;
    Ok(BootParts { kernel: bytes[r[0].clone()].to_vec(), ramdisk: bytes[r[1].clone()].to_vec(), second: bytes[r[2].clone()].to_vec(), name: info.name, cmdline: info.cmdline })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha1::sha1;
    use makepad_os_core::arm64::{branch_to, ImageHeader, IMAGE_FLAGS_4K_ANYWHERE, IMAGE_HEADER_LEN};

    fn kernel() -> Vec<u8> {
        let h = ImageHeader { code0: branch_to(64), text_offset: 0, image_size: 0x8000, flags: IMAGE_FLAGS_4K_ANYWHERE };
        let mut k: Vec<u8> = (0..0x3004u32).map(|i| (i * 7) as u8).collect();
        k[..IMAGE_HEADER_LEN].copy_from_slice(&h.encode());
        k
    }

    #[test]
    fn bootimg_pack_inspect_verify_id_and_unpack_round_trip() {
        let dtb = [&[0xD0u8, 0x0D, 0xFE, 0xED][..], &[0x11; 300]].concat();
        let parts = BootParts { kernel: kernel(), ramdisk: vec![0x5A; 4097], second: rsce::build_dtb(&dtb).unwrap(), name: "makepados".into(), cmdline: String::new() };
        let img = build(&parts).unwrap();
        assert_eq!(img.len() % PAGE, 0, "whole pages");
        assert_eq!(img.len(), PAGE + 0x3800 + 0x1800 + PAGE, "header, kernel, padded RAM disk, RSCE");

        let info = verify(&img).expect("the built image passes every check");
        assert_eq!((info.kernel_addr, info.ramdisk_addr, info.second_addr, info.page_size), (KERNEL_ADDR, RAMDISK_ADDR, 0, 2048), "addresses");
        assert_eq!((info.kernel_size, info.ramdisk_size, info.name.as_str()), (0x3004, 4100, "makepados"), "sizes (RAM disk padded to 4) and name");

        // The id, recomputed here by hand from the bytes the image holds.
        let mut manual = Vec::new();
        for part in [&parts.kernel[..], &[&parts.ramdisk[..], &[0u8; 3]].concat(), &parts.second[..]] {
            manual.extend_from_slice(part);
            manual.extend_from_slice(&(part.len() as u32).to_le_bytes());
        }
        manual.extend_from_slice(&img[32..576]);
        assert_eq!(&info.id[..20], &sha1(&manual), "id is SHA-1 of the sections, their lengths and header[32..576]");
        assert_eq!(&info.id[20..], &[0u8; 12], "id zero-padded to 32 bytes");

        let back = unpack(&img).unwrap();
        assert_eq!(back.kernel, parts.kernel, "kernel round trip");
        assert_eq!(&back.ramdisk[..4097], &parts.ramdisk[..], "RAM disk round trip");
        assert_eq!(rsce::parse(&back.second).unwrap()[0].data, dtb, "device tree round trip");
        assert_eq!(build(&back).unwrap(), img, "rebuilding the unpacked parts gives the same bytes");

        let mut tampered = img.clone();
        tampered[PAGE + 100] ^= 1;
        assert!(verify(&tampered).unwrap_err().contains("id"), "a changed kernel byte breaks the id");
        assert!(inspect(&tampered).is_ok_and(|i| !i.id_ok()), "inspect still reads it");

        let mut no_dtb = parts.clone();
        no_dtb.second = rsce::build(&[("other", b"x")]).unwrap();
        assert!(build(&no_dtb).is_err(), "a second stage without rk-kernel.dtb is refused");
        let mut huge = parts.clone();
        huge.ramdisk = vec![0; RAMDISK_SECOND_LIMIT];
        assert!(build(&huge).unwrap_err().contains("allows"), "RAM disk limit");
    }
}
