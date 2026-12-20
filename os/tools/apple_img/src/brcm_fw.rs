//! `apple-img stage-brcm-fw`: copies this Mac's own Broadcom Bluetooth firmware (`.bin`) and
//! calibration (`.ptb`) into a MakepadOS volume's `firmware/brcm/` or store image, delegating to
//! [`makepad_os_apple_installer::host_assets`].
use crate::{installer, Result};
use makepad_os_apple_installer::host_assets::{
    self, BrcmSelection, StagedBrcmFile, BRCM_MANIFEST, BRCM_TARGET_SUBDIR, DEFAULT_BRCM_SOURCE,
};
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

pub use host_assets::BrcmSelection as Selection;
pub use host_assets::StagedBrcmFile as StagedFile;
pub const DEFAULT_SOURCE: &str = DEFAULT_BRCM_SOURCE;
pub const TARGET_SUBDIR: &str = BRCM_TARGET_SUBDIR;
pub const MANIFEST: &str = BRCM_MANIFEST;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn stage(source: &Path, target: &Path, sel: &Selection<'_>) -> Result<Vec<StagedFile>> {
    host_assets::stage_brcm_firmware(source, target, sel).map_err(|e| e.to_string())
}

pub fn stage_into_store(source: &Path, store_path: &Path, sel: &Selection<'_>) -> Result<Vec<StagedFile>> {
    host_assets::stage_brcm_firmware_into_store(source, store_path, sel).map_err(|e| e.to_string())
}

pub const USAGE: &str = "stage-brcm-fw (--auto | --chip <4377|4378|4387|4388> --rev <c2> --board <board>)
                     [--vendor <usi|amkor|all>] [--source <dir>]
                     (--target-volume /Volumes/<name> | --into-store <store.img[.lz4]>)";

pub fn run(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let mut auto = false;
    let mut opts: Vec<(&str, String)> = Vec::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag == "--auto" {
            auto = true;
            continue;
        }
        let key = flag
            .to_str()
            .and_then(|f| f.strip_prefix("--"))
            .filter(|k| ["chip", "rev", "board", "vendor", "source", "target-volume", "into-store"].contains(k));
        let (Some(key), Some(value)) = (key, it.next().and_then(|v| v.to_str())) else {
            return Err(format!("usage: apple-img {USAGE}"));
        };
        opts.push((key, value.to_string()));
    }
    let get = |k: &str| opts.iter().rev().find(|o| o.0 == k).map(|o| o.1.as_str());
    let source = Path::new(get("source").unwrap_or(DEFAULT_SOURCE));
    let target_vol = get("target-volume");
    let into_store = get("into-store");
    if target_vol.is_none() && into_store.is_none() {
        return Err(format!("missing --target-volume or --into-store; usage: apple-img {USAGE}"));
    }

    let auto_sel = if auto {
        let mut detected = host_assets::detect_host_brcm_selection(source, None)
            .ok_or_else(|| format!("could not auto-detect a Broadcom PCIe Bluetooth controller for {}", source.display()))?;
        if let Some(v) = get("vendor") {
            detected.vendor = Some(v.to_string());
        }
        Some(detected)
    } else {
        None
    };

    let need = |k: &str| get(k).ok_or_else(|| format!("missing --{k}; usage: apple-img {USAGE}"));
    let sel = if let Some(ref det) = auto_sel {
        det.as_ref()
    } else {
        BrcmSelection {
            chip: need("chip")?,
            rev: need("rev")?,
            board: need("board")?,
            vendor: get("vendor"),
        }
    };

    if let Some(vol) = target_vol {
        let volume = installer::check_target_path(vol)?;
        let staged: Vec<StagedBrcmFile> = stage(source, &Path::new("/Volumes").join(&volume), &sel)?;
        for f in &staged {
            writeln!(out, "{}  {} ({} bytes) <- {}", hex(&f.sha256), f.name, f.len, f.source.display())
                .map_err(|e| e.to_string())?;
        }
        writeln!(out, "staged {} file(s) and {MANIFEST} into /Volumes/{volume}/{TARGET_SUBDIR}", staged.len())
            .map_err(|e| e.to_string())?;
    }
    if let Some(store) = into_store {
        let staged = stage_into_store(source, Path::new(store), &sel)?;
        for f in &staged {
            writeln!(out, "{}  {} ({} bytes) <- {}", hex(&f.sha256), f.name, f.len, f.source.display())
                .map_err(|e| e.to_string())?;
        }
        writeln!(out, "injected {} file(s) and {MANIFEST} into {store}:/{TARGET_SUBDIR}", staged.len())
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::ota::Sha256;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn apple_img_brcm_fw_stages_matching_bin_and_ptb_only_with_sha256() {
        let root = std::env::temp_dir().join(format!("apple-img-brcm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _dir = Temp(root.clone());
        let (src, vol) = (root.join("bluetooth"), root.join("vol"));
        fs::create_dir(&src).unwrap();
        fs::create_dir(&vol).unwrap();
        let files: [(&str, &[u8]); 9] = [
            ("BCM4388C0_24.2.586.4856_PCIE_macOS_Willamette_Tokara_CLPC_3ANT_OS_USI_20260811.bin", b"tokara usi image"),
            ("BCM4388C0_24.2.586.4800_PCIE_macOS_Willamette_Tokara_CLPC_3ANT_OS_MUR_20260811.bin", b"tokara mur image"),
            ("BCM4388C0_P1_PCIE_macOS_Willamette_Tokara_CLPC_3ANT_OS_USI_K_R_20211117.ptb", b"old calibration"),
            ("BCM4388C0_Final_PCIE_macOS_Willamette_Tokara_CLPC_3ANT_OS_USI_K_R_20230101.ptb", b"new calibration"),
            ("BCM4388C0_24.2.586.4855_PCIE_macOS_Willamette_Miyake_CLPC_3ANT_OS_USI_20260811.bin", b"another board"),
            ("BCM4388C2_24.2.600.1_PCIE_macOS_Tokara_OS_USI_20260811.bin", b"another stepping"),
            ("BCM4387C2_24.2.643.5967_PCIE_macOS_Tokara_CLPC_OS_USI_20260715.bin", b"another chip"),
            ("BCM4388C0_Tokara_OS_USI_20260811.hex", b"not a PCIe image"),
            ("BCM4388C0_Tokara_UART_OS_USI_20260811.bin", b"not PCIe"),
        ];
        for (name, bytes) in files {
            fs::write(src.join(name), bytes).unwrap();
        }
        let tokara = Selection { chip: "4388", rev: "c0", board: "tokara", vendor: None };

        let err = stage(&src, &vol, &tokara).unwrap_err();
        assert!(err.contains("--vendor"), "{err}");
        assert!(!vol.join(TARGET_SUBDIR).exists(), "nothing written before every check passes");

        let usi = Selection { vendor: Some("usi"), ..tokara };
        let staged = stage(&src, &vol, &usi).unwrap();
        let names: Vec<&str> = staged.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["brcmbt4388c0-tokara.bin", "brcmbt4388c0-tokara.ptb"]);
        let out = vol.join(TARGET_SUBDIR);
        assert_eq!(fs::read(out.join(names[0])).unwrap(), b"tokara usi image");
        assert_eq!(fs::read(out.join(names[1])).unwrap(), b"new calibration");
        let sums = fs::read_to_string(out.join(MANIFEST)).unwrap();
        let want = format!(
            "{}  brcmbt4388c0-tokara.bin\n{}  brcmbt4388c0-tokara.ptb\n",
            hex(&Sha256::digest(b"tokara usi image")),
            hex(&Sha256::digest(b"new calibration"))
        );
        assert_eq!(sums, want);
        let mut written: Vec<String> = fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        written.sort();
        assert_eq!(written, ["SHA256SUMS", "brcmbt4388c0-tokara.bin", "brcmbt4388c0-tokara.ptb"]);

        let bad = Selection { board: "../tokara", ..usi };
        assert!(stage(&src, &vol, &bad).is_err());
        assert!(stage(&src, &src, &usi).is_err());
        let outside = root.join("outside.bin");
        fs::write(&outside, b"not macOS firmware").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, src.join("BCM4388C0_9_PCIE_macOS_Tokara_OS_USI_20990101.bin")).unwrap();
            let err = stage(&src, &vol, &usi).unwrap_err();
            assert!(err.contains("outside"), "{err}");
        }

        for target in ["/", "/System", "/usr/share/firmware", "/Library"] {
            assert!(stage(&src, Path::new(target), &usi).is_err(), "{target}");
        }
        for volume in ["/Volumes/Macintosh HD", "/", "/Volumes/Preboot", "/tmp"] {
            let args: Vec<OsString> = [
                "--chip", "4388", "--rev", "c0", "--board", "tokara", "--vendor", "usi",
                "--source", src.to_str().unwrap(), "--target-volume", volume,
            ]
            .iter()
            .map(OsString::from)
            .collect();
            assert!(run(&args, &mut Vec::new()).is_err(), "{volume}");
        }
        assert!(run(&["--chip".into()], &mut Vec::new()).is_err());
    }

    #[test]
    fn apple_img_brcm_fw_stages_bcm4388c2_sakhalin_into_store_image() {
        let root = std::env::temp_dir().join(format!("apple-img-brcm-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _dir = Temp(root.clone());
        let src = root.join("bluetooth");
        fs::create_dir(&src).unwrap();
        fs::write(
            src.join("BCM4388C2_24.2.241.1929_PCIE_macOS_Willamette_Sakhalin_CLPC_3ANT_OS_AMKOR_20260722.bin"),
            b"sakhalin c2 amkor fw",
        )
        .unwrap();
        fs::write(
            src.join("BCM4388C2_24.2.241.1930_PCIE_macOS_Willamette_Sakhalin_CLPC_3ANT_OS_USI_20260722.bin"),
            b"sakhalin c2 usi fw",
        )
        .unwrap();
        fs::write(
            src.join("BCM4388C2_EVTv1_PCIE_macOS_Willamette_Sakhalin_CLPC_3ANT_OS_AMKOR_K_R_20240625.ptb"),
            b"sakhalin c2 shared ptb",
        )
        .unwrap();
        fs::write(
            src.join("BCM4388C2_EVTv1_PCIE_macOS_Willamette_Sakhalin_CLPC_3ANT_OS_USI_K_R_20240625.ptb"),
            b"sakhalin c2 shared ptb",
        )
        .unwrap();
        let store_path = root.join("store.img");
        fs::write(&store_path, crate::store_patch::format_empty_store_for_test(64)).unwrap();

        let args: Vec<OsString> = [
            "--chip", "4388", "--rev", "c2", "--board", "sakhalin", "--vendor", "all",
            "--source", src.to_str().unwrap(),
            "--into-store", store_path.to_str().unwrap(),
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let mut log = Vec::new();
        run(&args, &mut log).unwrap();

        let updated = fs::read(&store_path).unwrap();
        assert_eq!(
            crate::store_patch::read_kv_from_raw_store_for_test(updated.clone(), "/firmware/brcm/brcmbt4388c2-sakhalin-amkor.bin"),
            b"sakhalin c2 amkor fw"
        );
        assert_eq!(
            crate::store_patch::read_kv_from_raw_store_for_test(updated.clone(), "/firmware/brcm/brcmbt4388c2-sakhalin-usi.bin"),
            b"sakhalin c2 usi fw"
        );
        assert_eq!(
            crate::store_patch::read_kv_from_raw_store_for_test(updated.clone(), "/firmware/brcm/brcmbt4388c2-sakhalin.ptb"),
            b"sakhalin c2 shared ptb"
        );
        let sums = crate::store_patch::read_kv_from_raw_store_for_test(updated, "/firmware/brcm/SHA256SUMS");
        let sums_str = core::str::from_utf8(&sums).unwrap();
        assert!(sums_str.contains("brcmbt4388c2-sakhalin-amkor.bin"));
        assert!(sums_str.contains("brcmbt4388c2-sakhalin-usi.bin"));
        assert!(sums_str.contains("brcmbt4388c2-sakhalin.ptb"));
    }
}
