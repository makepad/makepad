//! Pack the Stage-1 arm64 image, factory Stage-2 ramdisk, and Rockchip device tree.
use crate::{bootimg, image, le32, lz4_pack, patch_dtb, rsce, Result};
use makepad_os_core::{
    arm64::{canonicalize_ota_key_text, BootNetwork},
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

#[derive(Clone, Copy, Default)]
pub struct NetworkOptions<'a> {
    pub ip: Option<&'a str>,
    pub gw: Option<&'a str>,
    pub mac: Option<&'a str>,
    pub ota_key: Option<&'a str>,
}

/// A stock boot argument that would start the OOS Linux userland instead of MakepadOS: the
/// `OOs=`/`oos=` switch, the `blkdevparts=` that maps its `oosdata` partition, and `rdinit=`.
/// Only these are dropped; every other argument stays, whatever it contains.
fn is_oos_arg(token: &str) -> bool {
    let key = token.split_once('=').map_or(token, |(key, _)| key);
    key.eq_ignore_ascii_case("oos")
        || key == "rdinit"
        || (key == "blkdevparts" && token.to_ascii_lowercase().contains("oosdata"))
}

const OTA_KEY_ARG: &str = "mkp_ota_key=";

/// Checks `mkp_ip`, `mkp_gw` and `mkp_mac` as the kernel will read them, before any image is
/// touched.
pub fn check_network(n: &NetworkOptions<'_>) -> Result<()> {
    let mut args = Vec::new();
    for (name, value) in [("mkp_ip", n.ip), ("mkp_gw", n.gw), ("mkp_mac", n.mac)] {
        if let Some(v) = value {
            if v.is_empty() || v.bytes().any(|b| b.is_ascii_whitespace() || b == 0) {
                return Err(format!("invalid value for {name}"));
            }
            args.push(format!("{name}={v}"));
        }
    }
    if n.gw.is_some() && n.ip.is_none() {
        return Err("a gateway needs the address too: give the IP/prefix as well".into());
    }
    BootNetwork::from_bootargs(&args.join(" ")).map(|_| ()).ok_or_else(|| {
        "invalid MakepadOS network address: IP as A.B.C.D/PREFIX (prefix 8..30), a gateway inside that network, a unicast MAC as XX:XX:XX:XX:XX:XX".into()
    })
}

fn clean_dtb(input: &[u8], network: NetworkOptions<'_>) -> Result<Vec<u8>> {
    let view = DtbView::parse(input).map_err(|_| "invalid stock FDT")?;
    let ota_key = network.ota_key.map(|key| canonicalize_ota_key_text(key).ok_or_else(|| format!("the OTA key must be {}", crate::ota_key::EXPECTED))).transpose()?;
    let overrides = [("mkp_ip", network.ip), ("mkp_gw", network.gw), ("mkp_mac", network.mac),
        ("mkp_ota_key", ota_key.as_ref().map(|key| key.as_str()))];
    let args = view.chosen_bootargs().unwrap_or("");
    let mut tokens: Vec<String> = args
        .split_ascii_whitespace()
        .filter(|t| !is_oos_arg(t))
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
    if args.split_ascii_whitespace().any(is_oos_arg) {
        return Err("OOS token in patched bootargs".into());
    }
    Ok(patched)
}

/// The `/chosen/bootargs` of a recovery image's device tree.
fn recovery_bootargs(recovery: &[u8]) -> Result<String> {
    let parts = bootimg::unpack(recovery)?;
    let dtb = rsce::parse(&parts.second)?
        .into_iter()
        .find(|e| e.name == rsce::DTB_ENTRY)
        .ok_or("recovery image has no rk-kernel.dtb")?
        .data;
    let view = DtbView::parse(&dtb).map_err(|_| "invalid recovery FDT")?;
    Ok(view.chosen_bootargs().unwrap_or("").to_string())
}

/// True when the recovery image's device tree carries an OTA key (`mkp_ota_key=`). Such an
/// image belongs to one scope; a release never ships one.
pub fn has_ota_key(recovery: &[u8]) -> Result<bool> {
    Ok(recovery_bootargs(recovery)?.split_ascii_whitespace().any(|t| t.starts_with(OTA_KEY_ARG)))
}

/// True when the image is a MakepadOS recovery loader (named `makepados`, or keyed for OTA)
/// rather than the stock Rigol recovery.
pub fn is_makepados(recovery: &[u8]) -> bool {
    bootimg::inspect(recovery).is_ok_and(|info| info.name == "makepados") || has_ota_key(recovery).unwrap_or(false)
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

/// The same recovery image personalised for one scope: `mkp_ota_key`, `mkp_ip`, `mkp_gw` and
/// `mkp_mac`, where given, set in its device tree. The installed loader then accepts OTA frames
/// signed with that key, unless the scope's store holds another, and answers at that address. Kernel, ramdisk, the
/// other boot arguments and every other RSCE resource stay as they were.
pub fn rekey(recovery: &[u8], network: NetworkOptions<'_>) -> Result<Vec<u8>> {
    bootimg::verify(recovery)?;
    let parts = bootimg::unpack(recovery)?;
    let mut resources = rsce::parse(&parts.second)?;
    let dtb = resources.iter_mut().find(|e| e.name == rsce::DTB_ENTRY).ok_or("recovery image has no rk-kernel.dtb")?;
    dtb.data = clean_dtb(&dtb.data, network)?;
    if !dtb.data.starts_with(&[0xd0, 0x0d, 0xfe, 0xed]) {
        return Err("the patched device tree has no FDT magic".into());
    }
    let resources: Vec<(&str, &[u8])> = resources.iter().map(|e| (e.name.as_str(), &e.data[..])).collect();
    let rekeyed = bootimg::BootParts {
        kernel: parts.kernel,
        ramdisk: extract_ramdisk_mkplz4(&parts.ramdisk)?.to_vec(),
        second: rsce::build(&resources)?,
        name: parts.name,
        cmdline: parts.cmdline,
    };
    let bytes = bootimg::build(&rekeyed)?;
    bootimg::verify(&bytes)?;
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
            "blkdevparts=mmcblk0:16M@252M(oosdata) rdinit=/init console=ttyS2,115200n8 OOs=1 boost=on",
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
        assert_eq!(view.chosen_bootargs(), Some("console=ttyS2,115200n8 boost=on"), "only the OOS arguments go");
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

    fn keyed(key: &str) -> NetworkOptions<'_> {
        NetworkOptions { ota_key: Some(key), ..NetworkOptions::default() }
    }

    #[test]
    fn rekey_sets_the_ota_key_and_network_and_keeps_everything_else() {
        let key = "a1".repeat(32);
        let stage2 = test_kernel(2048);
        let original = build(test_kernel(8192), stage2, &stock_dtb(), NetworkOptions::default()).unwrap();
        assert!(!has_ota_key(&original).unwrap() && is_makepados(&original), "a release image: named, not keyed");
        let rekeyed = rekey(&original, keyed(&key)).unwrap();
        assert!(has_ota_key(&rekeyed).unwrap());
        let (a, b) = (bootimg::unpack(&original).unwrap(), bootimg::unpack(&rekeyed).unwrap());
        assert_eq!(a.kernel, b.kernel);
        assert_eq!(a.ramdisk, b.ramdisk);
        let args = recovery_bootargs(&rekeyed).unwrap();
        assert_eq!(args, format!("console=ttyS2,115200n8 boost=on mkp_ota_key={key}"));
        let net = NetworkOptions { ip: Some("192.0.2.20/24"), gw: Some("192.0.2.1"), mac: Some("02:00:00:00:00:20"), ota_key: Some(&key) };
        let again = rekey(&rekeyed, NetworkOptions { ota_key: Some(&"b2".repeat(32)), ..net }).unwrap();
        let args = recovery_bootargs(&again).unwrap();
        assert_eq!(args.matches("mkp_ota_key=").count(), 1, "the old key is replaced: {args}");
        assert!(args.contains("mkp_ip=192.0.2.20/24") && args.contains("mkp_gw=192.0.2.1") && args.contains("mkp_mac=02:00:00:00:00:20"), "{args}");
        assert!(rekey(&original, keyed("not-a-key")).unwrap_err().contains("OTA key"));
        let phrase = recovery_bootargs(&rekey(&original, keyed("Abacus ability above absorb zoology ZUCCHINI")).unwrap()).unwrap();
        assert!(phrase.ends_with(" mkp_ota_key=abacus-ability-above-absorb-zoology-zucchini"), "{phrase}");
        let addressed = rekey(&original, NetworkOptions { ota_key: None, ..net }).unwrap();
        assert!(!has_ota_key(&addressed).unwrap() && recovery_bootargs(&addressed).unwrap().contains("mkp_ip=192.0.2.20/24"));
        assert!(rekey(&original, NetworkOptions { ip: Some("not-an-ip"), ..keyed(&key) }).is_err());
        check_network(&net).unwrap();
        check_network(&NetworkOptions::default()).unwrap();
        for bad in [
            NetworkOptions { ip: Some("192.0.2.20"), ..NetworkOptions::default() },
            NetworkOptions { gw: Some("192.0.2.1"), ..NetworkOptions::default() },
            NetworkOptions { ip: Some("192.0.2.20/24"), gw: Some("198.51.100.1"), ..NetworkOptions::default() },
            NetworkOptions { mac: Some("01:00:00:00:00:20"), ..NetworkOptions::default() },
            NetworkOptions { ip: Some("192.0.2.20/24 mkp_ota_key=00"), ..NetworkOptions::default() },
        ] {
            assert!(check_network(&bad).is_err(), "{:?}", (bad.ip, bad.gw, bad.mac));
        }
        // Other RSCE resources survive the rekey, in order.
        let mut parts = bootimg::unpack(&original).unwrap();
        let dtb = rsce::parse(&parts.second).unwrap().remove(0).data;
        parts.second = rsce::build(&[("logo.bmp", &[7u8; 600][..]), (rsce::DTB_ENTRY, &dtb)]).unwrap();
        parts.ramdisk = extract_ramdisk_mkplz4(&parts.ramdisk).unwrap().to_vec();
        let with_logo = bootimg::build(&parts).unwrap();
        let entries = rsce::parse(&bootimg::unpack(&rekey(&with_logo, keyed(&key)).unwrap()).unwrap().second).unwrap();
        assert_eq!((entries[0].name.as_str(), &entries[0].data[..]), ("logo.bmp", &[7u8; 600][..]));
        assert_eq!(entries[1].name, rsce::DTB_ENTRY);
    }
}
