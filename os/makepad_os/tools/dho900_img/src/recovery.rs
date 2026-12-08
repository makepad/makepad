//! Pack the Stage-1 arm64 image, factory Stage-2 ramdisk, and Rockchip device tree.
use crate::{bootimg, image, le32, lz4_pack, patch_dtb, rsce, Result};
use makepad_os_core::{
    arm64::{parse_ota_key, BootNetwork},
    dtb::DtbView,
    lz4_boot::{self, MKPLZ4_BLOCK_ENTRY_LEN, MKPLZ4_COMP_RAW_BIT, MKPLZ4_HEADER_LEN},
};

const STAGE1_LIMIT: usize = 160 * 1024;

/// The Android header counts 0–3 zero bytes after the exact-length LZ4 container.
pub fn extract_ramdisk_mkplz4(ramdisk: &[u8]) -> Result<&[u8]> {
    if ramdisk.len() < MKPLZ4_HEADER_LEN || !lz4_boot::is_mkplz4(ramdisk) {
        return Err("missing MKPLZ401 ramdisk header".into());
    }
    if lz4_boot::crc32_ieee(&ramdisk[..64]) != le32(ramdisk, 64) {
        return Err("ramdisk header CRC mismatch".into());
    }
    let table_end = (le32(ramdisk, 28) as usize)
        .checked_mul(MKPLZ4_BLOCK_ENTRY_LEN)
        .and_then(|n| n.checked_add(MKPLZ4_HEADER_LEN))
        .ok_or("ramdisk block table overflows")?;
    let table = ramdisk.get(MKPLZ4_HEADER_LEN..table_end).ok_or("truncated ramdisk block table")?;
    let end = table
        .chunks_exact(MKPLZ4_BLOCK_ENTRY_LEN)
        .try_fold(table_end, |end, entry| end.checked_add((le32(entry, 0) & !MKPLZ4_COMP_RAW_BIT) as usize))
        .ok_or("ramdisk data length overflows")?;
    let pad = ramdisk.get(end..).ok_or("truncated ramdisk payload")?;
    if pad.len() > 3 || pad.iter().any(|&b| b != 0) {
        return Err("invalid padding after the MKPLZ401 ramdisk".into());
    }
    let exact = &ramdisk[..end];
    lz4_boot::parse_header(exact, u64::MAX).map_err(|e| format!("invalid ramdisk: {e:?}"))?;
    Ok(exact)
}

#[derive(Default)]
pub struct NetworkOptions<'a> {
    pub ip: Option<&'a str>,
    pub gw: Option<&'a str>,
    pub mac: Option<&'a str>,
    pub ota_key: Option<&'a str>,
}

fn clean_dtb(input: &[u8], network: NetworkOptions<'_>) -> Result<Vec<u8>> {
    let view = DtbView::parse(input).map_err(|_| "invalid stock FDT")?;
    let overrides =
        [("mkp_ip", network.ip), ("mkp_gw", network.gw), ("mkp_mac", network.mac), ("mkp_ota_key", network.ota_key)];
    if network.ota_key.is_some_and(|key| parse_ota_key(key).is_none()) {
        return Err("expected a 64-digit hexadecimal OTA key".into());
    }
    let args = view.chosen_bootargs().unwrap_or("");
    let mut tokens: Vec<String> = args
        .split_ascii_whitespace()
        .filter(|t| !t.to_ascii_lowercase().contains("oos") && !t.starts_with("rdinit="))
        .filter(|t| {
            !overrides.iter().any(|(name, v)| v.is_some() && t.split_once('=').is_some_and(|(key, _)| key == *name))
        })
        .map(str::to_owned)
        .collect();
    for (name, value) in overrides {
        if let Some(value) = value {
            if value.is_empty() || value.bytes().any(|b| b.is_ascii_whitespace() || b == 0) {
                return Err(format!("invalid value for {name}"));
            }
            tokens.push(format!("{name}={value}"));
        }
    }
    let args = tokens.join(" ");
    BootNetwork::from_bootargs(&args).ok_or("invalid MakepadOS network boot arguments")?;
    let patched = patch_dtb::patch(input, &args, false)?;
    let view = DtbView::parse(&patched).map_err(|_| "invalid patched FDT")?;
    let args = view.chosen_bootargs().ok_or("missing patched bootargs")?;
    if args.to_ascii_lowercase().contains("oos") {
        return Err("OOS token in patched bootargs".into());
    }
    Ok(patched)
}

pub fn build(stage1: Vec<u8>, factory_stage2: Vec<u8>, dtb: &[u8], network: NetworkOptions<'_>) -> Result<Vec<u8>> {
    let kernel = image::load_kernel(stage1)?;
    image::verify_image(&kernel)?;
    if kernel.len() > STAGE1_LIMIT {
        return Err("Stage-1 exceeds 160 KiB".into());
    }
    let stage2 = image::load_kernel(factory_stage2)?;
    image::verify_image(&stage2)?;
    let parts = bootimg::BootParts {
        kernel,
        ramdisk: lz4_pack::compress_mkplz4_verified(&stage2)?,
        second: rsce::build_dtb(&clean_dtb(dtb, network)?)?,
        name: "makepados".into(),
        cmdline: String::new(),
    };
    let bytes = bootimg::build(&parts)?;
    let info = bootimg::verify(&bytes)?;
    let start = bootimg::PAGE + parts.kernel.len().next_multiple_of(bootimg::PAGE);
    if extract_ramdisk_mkplz4(&bytes[start..start + info.ramdisk_size as usize])? != parts.ramdisk {
        return Err("packed recovery ramdisk differs from verified factory image".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_kernel;

    fn stock_dtb() -> Vec<u8> {
        // Empty root and the reserve-map terminator. Populate /chosen with the stock arguments.
        let mut bytes = Vec::new();
        for n in [0xd00dfeedu32, 72, 56, 72, 40, 17, 16, 0, 0, 16] {
            bytes.extend(n.to_be_bytes());
        }
        bytes.extend([0; 16]);
        for n in [1u32, 0, 2, 9] {
            bytes.extend(n.to_be_bytes());
        }
        patch_dtb::patch(
            &bytes,
            "blkdevparts=mmcblk0:16M@252M(oosdata) rdinit=/init console=ttyS2,115200n8 OOs=1",
            false,
        )
        .unwrap()
    }

    #[test]
    fn build_and_verify_zero_oos_recovery_img() {
        let dtb = stock_dtb();
        let stage1 = test_kernel(8192);
        let stage2 = (0..256)
            .map(|size| test_kernel(1024 + size * 4))
            .find(|raw| lz4_pack::encode_mkplz4(raw, 0, 6).len() % 4 != 0)
            .expect("fixture exercises Android word padding");
        let bytes = build(stage1.clone(), stage2.clone(), &dtb, NetworkOptions::default()).unwrap();
        assert!(bytes.len() < 8 << 20);
        assert!(bootimg::verify(&bytes).unwrap().id_ok());
        let parts = bootimg::unpack(&bytes).unwrap();
        assert_eq!(parts.kernel, stage1);
        let entries = rsce::parse(&parts.second).unwrap();
        assert_eq!(entries[0].name, rsce::DTB_ENTRY);
        let view = DtbView::parse(&entries[0].data).unwrap();
        assert_eq!(view.chosen_bootargs(), Some("console=ttyS2,115200n8"));
        let exact = extract_ramdisk_mkplz4(&parts.ramdisk).unwrap();
        assert_ne!(exact.len() % 4, 0);
        assert!((1..=3).contains(&(parts.ramdisk.len() - exact.len())));
        let mut out = vec![0; stage2.len()];
        lz4_boot::decompress_image(exact, &mut out, stage2.len() as u64).unwrap();
        assert_eq!(out, stage2);
        let mut padded = parts.ramdisk;
        padded.extend([0; 4]);
        assert!(extract_ramdisk_mkplz4(&padded).is_err());
        padded.truncate(padded.len() - 4);
        *padded.last_mut().unwrap() = 0xff;
        assert!(extract_ramdisk_mkplz4(&padded).is_err());
        assert!(build(test_kernel(STAGE1_LIMIT + 4), stage2, &dtb, NetworkOptions::default())
            .unwrap_err()
            .contains("160 KiB"));
    }
}
