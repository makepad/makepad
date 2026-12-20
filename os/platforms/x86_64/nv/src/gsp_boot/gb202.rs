//! GB202 companion containers and cold boot records for 570.144 (doc_id nvidia.gb202-gsp).
//! The CRCs detect corruption. Authentication remains the device's responsibility.
#![forbid(unsafe_code)]

use super::{crc32, elf_section_name, le16, le32, NvError};

pub mod boot;
pub mod fsp;

pub struct Fmc<'a> {
    pub hash: &'a [u8],
    pub signature: &'a [u8],
    pub public_key: &'a [u8],
    pub image: &'a [u8],
}

/// Read the ELF32 chain-of-trust v2 envelope. Only the image has variable size.
pub fn parse_fmc(elf: &[u8]) -> Result<Fmc<'_>, NvError> {
    const HEADER: usize = 52;
    const STRIDE: usize = 40;
    const NAMES: usize = HEADER + 6 * STRIDE;
    const NAMES_LEN: usize = 42;
    if elf.len() < NAMES + NAMES_LEN || !elf.starts_with(b"\x7fELF\x01\x01\x01")
        || le32(elf, 16) != 0 || le32(elf, 20) != 1 || le32(elf, 28) != 0 || le16(elf, 44) != 0
        || le32(elf, 32) as usize != HEADER || le16(elf, 40) as usize != HEADER
        || le16(elf, 46) as usize != STRIDE || le16(elf, 48) != 6 || le16(elf, 50) != 1
    {
        return Err(NvError::FirmwareBad("invalid GB202 FMC ELF32 header"));
    }
    let table = &elf[HEADER..NAMES];
    let strings = &table[STRIDE..2 * STRIDE];
    let names = &elf[NAMES..NAMES + NAMES_LEN];
    if table[..STRIDE] != [0; STRIDE] || le32(strings, 4) != 3 || le32(strings, 8) != 0x20
        || le32(strings, 16) as usize != NAMES || le32(strings, 20) as usize != NAMES_LEN
        || names[0] != 0 || names[NAMES_LEN - 1] != 0
    {
        return Err(NvError::FirmwareBad("invalid FMC section name table"));
    }
    elf_section_name(names, le32(strings, 0))?;

    // Look up by name, then walk in file order. The alignment gap after the public
    // key belongs to neither the key nor the image, and is excluded from both CRCs.
    let mut parts = [None; 4];
    for h in table.chunks_exact(STRIDE).skip(2) {
        let index = match elf_section_name(names, le32(h, 0))? {
            b"hash" => 0,
            b"signature" => 1,
            b"publickey" => 2,
            b"image" => 3,
            _ => return Err(NvError::FirmwareBad("unknown FMC section")),
        };
        if parts[index].replace(h).is_some() {
            return Err(NvError::FirmwareBad("duplicate FMC section"));
        }
    }
    let mut end = NAMES + NAMES_LEN;
    let mut section = |index: usize, size: Option<usize>| {
        let h = parts[index].ok_or(NvError::FirmwareBad("missing FMC section"))?;
        let start = le32(h, 16) as usize;
        let len = le32(h, 20) as usize;
        if le32(h, 4) != 1 || le32(h, 8) != 0xfff0_0102 || le32(h, 32) != 4
            || start != end.next_multiple_of(4) || len == 0 || size.is_some_and(|s| len != s)
        {
            return Err(NvError::FirmwareBad("invalid FMC section layout"));
        }
        let bytes = start.checked_add(len).and_then(|next| elf.get(start..next))
            .ok_or(NvError::FirmwareBad("FMC section past end of file"))?;
        if crc32(bytes) != le32(h, 28) {
            return Err(NvError::FirmwareBad("FMC section CRC mismatch"));
        }
        end = start + len;
        Ok(bytes)
    };
    let fmc = Fmc {
        hash: section(0, Some(48))?,
        signature: section(1, Some(96))?,
        public_key: section(2, Some(97))?,
        image: section(3, None)?,
    };
    if end != elf.len() {
        return Err(NvError::FirmwareBad("trailing bytes after FMC image"));
    }
    Ok(fmc)
}

pub struct Bootloader<'a> {
    pub image: &'a [u8],
    pub manifest: &'a [u8],
    pub monitor_data: &'a [u8],
    pub monitor_code: &'a [u8],
    pub tail: &'a [u8],
}

/// The header describes a rounded allocation, but only the unpadded image is on disk.
pub fn parse_bootloader(file: &[u8]) -> Result<Bootloader<'_>, NvError> {
    const HEADER: usize = 24;
    const IMAGE: usize = HEADER + 21 * 4;
    if file.len() < IMAGE || le32(file, 0) != 0x10de || le32(file, 4) != 1
        || le32(file, 8) as usize != file.len().next_multiple_of(256)
        || le32(file, 12) as usize != HEADER || le32(file, 16) as usize != IMAGE
        || le32(file, 20) as usize != file.len() - IMAGE
    {
        return Err(NvError::FirmwareBad("invalid GB202 bootloader header"));
    }
    let descriptor = &file[HEADER..IMAGE];
    let image = &file[IMAGE..];
    if le32(descriptor, 56) != 1 {
        return Err(NvError::FirmwareBad("bootloader monitor disabled"));
    }
    let mut end = 0;
    let mut segment = |field| {
        let start = le32(descriptor, field) as usize;
        let len = le32(descriptor, field + 4) as usize;
        if start != end || len == 0 || len % 256 != 0 {
            return Err(NvError::FirmwareBad("invalid bootloader monitor layout"));
        }
        let bytes = start.checked_add(len).and_then(|next| image.get(start..next))
            .ok_or(NvError::FirmwareBad("bootloader segment past end of image"))?;
        end = start + len;
        Ok(bytes)
    };
    let manifest = segment(32)?;
    let monitor_data = segment(40)?;
    let monitor_code = segment(48)?;
    // The 570.144 image includes bytes beyond the monitor, inside the payload.
    let tail = &image[end..];
    if tail.len() != 1536 {
        return Err(NvError::FirmwareBad("invalid GB202 bootloader tail length"));
    }
    Ok(Bootloader { image, manifest, monitor_data, monitor_code, tail })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn word(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn fmc_elf() -> Vec<u8> {
        let mut elf = vec![0; 590];
        elf[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
        word(&mut elf, 20, 1);
        word(&mut elf, 32, 52);
        for (off, value) in [(40, 52u16), (46, 40), (48, 6), (50, 1)] {
            elf[off..off + 2].copy_from_slice(&value.to_le_bytes());
        }
        let names = &mut elf[92..132];
        for (off, value) in [(0, 1), (4, 3), (8, 0x20), (16, 292), (20, 42)] {
            word(names, off, value);
        }
        elf[292..334].copy_from_slice(b"\0.shstrtab\0hash\0signature\0publickey\0image\0");
        for (i, (name, start, len)) in [(11, 336, 48), (16, 384, 96), (26, 480, 97), (36, 580, 10)].into_iter().enumerate() {
            elf[start] = name as u8;
            let crc = crc32(&elf[start..start + len]);
            let h = &mut elf[132 + i * 40..];
            for (off, v) in [(0, name), (4, 1), (8, 0xfff0_0102), (16, start as u32), (20, len as u32), (28, crc), (32, 4)] {
                word(h, off, v);
            }
        }
        elf
    }

    #[test]
    fn fmc_checks_each_section_and_excludes_padding() {
        let mut elf = fmc_elf();
        elf[577..580].fill(0xa5);
        let fmc = parse_fmc(&elf).unwrap();
        assert_eq!((fmc.hash.len(), fmc.signature.len(), fmc.public_key.len()), (48, 96, 97));
        assert_eq!(fmc.image, &elf[580..]);
        for offset in [336, 384, 480, 589] {
            elf[offset] ^= 1;
            assert_eq!(parse_fmc(&elf).err(), Some(NvError::FirmwareBad("FMC section CRC mismatch")));
            elf[offset] ^= 1;
        }
    }

    #[test]
    fn fmc_rejects_bad_names_ranges_and_headers() {
        let elf = fmc_elf();
        for len in [0, 52, 292, 333, 589] {
            assert!(parse_fmc(&elf[..len]).is_err());
        }
        for (off, value) in [(32, u32::MAX), (108, 0), (132, 16), (132, 42), (140, 0), (148, 292),
            (152, 47), (188, 336), (268, 576), (272, u32::MAX), (272, 0)]
        {
            let mut bad = elf.clone();
            word(&mut bad, off, value);
            assert!(parse_fmc(&bad).is_err(), "offset {off}, value {value}");
        }
    }

    pub(crate) fn loader_file() -> Vec<u8> {
        let mut file = vec![0; 200812];
        for (i, v) in [0x10de, 1, 200960, 24, 108, 200704].into_iter().enumerate() {
            word(&mut file, i * 4, v);
        }
        for (i, v) in [0, 2560, 2560, 43008, 45568, 153600, 1].into_iter().enumerate() {
            word(&mut file, 24 + 32 + i * 4, v);
        }
        file
    }

    #[test]
    fn loader_checks_unpadded_file_and_monitor_coverage() {
        let mut file = loader_file();
        file[200811] = 0xa5;
        let loader = parse_bootloader(&file).unwrap();
        assert_eq!(loader.manifest.len(), 2560);
        assert_eq!(loader.monitor_data.len(), 43008);
        assert_eq!(loader.monitor_code.len(), 153600);
        assert_eq!(loader.monitor_code.as_ptr(), file[108 + 45568..].as_ptr());
        assert_eq!(loader.tail, &file[108 + 199168..]);
        assert_eq!(loader.image.last(), Some(&0xa5));
        for len in [0, 24, 107, 200811] {
            assert!(parse_bootloader(&file[..len]).is_err());
        }
        for (off, value) in [(0, 0), (4, 2), (8, 200812), (12, u32::MAX), (16, 24), (20, 200960),
            (56, 256), (60, 0), (64, 2304), (68, 43009), (72, 45824), (76, 153344), (76, 153856), (80, 0)]
        {
            let mut bad = file.clone();
            word(&mut bad, off, value);
            assert!(parse_bootloader(&bad).is_err(), "offset {off}, value {value}");
        }
    }
}
