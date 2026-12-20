//! `apple-img stage-bt-keys`, `stage-fleet-keys`, and `sync-host-assets`:
//!
//! - `stage-bt-keys`: exports macOS Bluetooth Classic BR/EDR link keys and BLE LTKs into a
//!   pre-unlock MakepadOS `MKPBT001` paired-device blob (`/etc/bt/paired.bin`) and optional local
//!   controller `BD_ADDR` (`/etc/bt/bd_addr`, mode `0600`).
//! - `stage-fleet-keys`: copies the target's DeskLink fleet identity (`~/.makepad/fleet/{root.pub,
//!   id.key,id.cred[,revoked]}`) and its credential name into `/etc/fleet/` and `/etc/hostname`.
//!   Issue a cross-machine node leaf once with `fleet-id issue <name> node --out <new-dir>`,
//!   then reuse it with `--fleet-dir <new-dir> --hostname <name>`.
//!
//! A whole-store flash replaces Bluetooth records as well. Stage the target Mac's export
//! using `stage-bt-keys --from-xml-dir <directory> --into-store <image>`, or import a saved
//! target database with `patch-store --store <image> --put /etc/bt/paired.bin=<backup>`.
//! Include its saved `/etc/bt/bd_addr` when the controller address was overridden.
//! For a new HID, put it in pairing mode and stage a one-shot request in the image with
//! `patch-store --store <image> --put-str "/etc/bt/pair-once=classic <peer-address>"`.
//! Use `le-public` or `le-random` for LE and the usual colon-separated address order.
//! A keyboard can request a passkey, which is displayed on the target's USB console.
//!
//! - `sync-host-assets`: one-shot updater running `stage-brcm-fw --auto`, `stage-bt-keys
//!   --from-macos`, and `stage-fleet-keys` onto `/Volumes/<name>` and/or `--into-store`.
//!
//! Security: secret key bytes (`LinkKey`, `LTK`, `EDIV`, `RAND`, `id.key`) and MAC addresses are
//! NEVER printed or logged.
use crate::{installer, Result};
use makepad_os_apple_installer::host_assets::{
    self, BtKeyExtractReport, HostCompanionOptions, FLEET_REL_DIR,
};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use wireless::bt::pairing::{encode_paired_db, PairedDevice, MAX_PAIRED_DEVICES, PAIRED_DB_PATH};

pub const USAGE: &str = "stage-bt-keys [--from-macos | --from-xml-dir <dir>] [--filter <substr>]
                      [--local-bd-addr <AA:BB:CC:DD:EE:FF>] [--reverse-link-key]
                      (--target-volume /Volumes/<name> | --into-store <store.img[.lz4]>)";

pub const FLEET_USAGE: &str = "stage-fleet-keys [--fleet-dir <dir>] [--hostname <name>]
                         (--target-volume /Volumes/<name> | --into-store <store.img[.lz4]>)";

pub const SYNC_USAGE: &str = "sync-host-assets [--no-bt-fw] [--no-bt-keys] [--no-fleet-keys]
                         [--reverse-link-key] [--brcm-source <dir>] [--fleet-dir <dir>]
                         [--hostname <name>] [--bt-xml-dir <dir>]
                         (--target-volume /Volumes/<name> | --into-store <store.img[.lz4]>)";

fn filter_devices(devices: Vec<PairedDevice>, filter: Option<&str>) -> Vec<PairedDevice> {
    let Some(needle) = filter else { return devices };
    let want = needle.to_ascii_lowercase();
    devices
        .into_iter()
        .filter(|d| {
            let mut be = d.addr;
            be.reverse();
            let mac = format!(
                "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                be[0], be[1], be[2], be[3], be[4], be[5]
            );
            d.name().to_ascii_lowercase().contains(&want) || mac.contains(&want)
        })
        .collect()
}

pub fn run(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let mut from_macos = false;
    let mut xml_dir: Option<String> = None;
    let mut filter: Option<String> = None;
    let mut local_bd_override: Option<[u8; 6]> = None;
    let mut reverse_link_key = false;
    let mut target_volume: Option<String> = None;
    let mut into_store: Option<String> = None;

    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.to_str() {
            Some("--from-macos") => from_macos = true,
            Some("--reverse-link-key") => reverse_link_key = true,
            Some("--from-xml-dir") => {
                xml_dir = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --from-xml-dir value")?
                        .to_string(),
                )
            }
            Some("--filter") => {
                filter = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --filter value")?
                        .to_string(),
                )
            }
            Some("--local-bd-addr") => {
                let s = it.next().and_then(|v| v.to_str()).ok_or("missing --local-bd-addr value")?;
                local_bd_override =
                    Some(host_assets::parse_mac_be(s).ok_or_else(|| format!("invalid --local-bd-addr {s:?}"))?);
            }
            Some("--target-volume") => {
                target_volume = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --target-volume value")?
                        .to_string(),
                )
            }
            Some("--into-store") => {
                into_store = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --into-store value")?
                        .to_string(),
                )
            }
            _ => return Err(format!("usage: apple-img {USAGE}")),
        }
    }
    if target_volume.is_none() && into_store.is_none() {
        return Err(format!("specify --target-volume or --into-store; usage: apple-img {USAGE}"));
    }
    if from_macos && xml_dir.is_some() {
        return Err("choose either --from-macos or --from-xml-dir, not both".into());
    }

    let report = if let Some(dir) = xml_dir {
        BtKeyExtractReport {
            devices: host_assets::load_bt_keys_from_xml_dir(Path::new(&dir), reverse_link_key)
                .map_err(|e| e.to_string())?,
            ..Default::default()
        }
    } else {
        host_assets::load_bt_keys_from_macos(reverse_link_key).map_err(|e| e.to_string())?
    };

    let local_mac = local_bd_override.or(report.local_mac);
    let mut devices = filter_devices(report.devices, filter.as_deref());
    if devices.is_empty() {
        if report.keychain_access_denied > 0 {
            return Err(format!(
                "found {} paired Bluetooth item(s) in macOS System.keychain, but Keychain access was denied for {} item(s) — re-run with sudo in Terminal or approve the macOS Keychain access prompt",
                report.keychain_items_seen, report.keychain_access_denied
            ));
        }
        return Err("no matching paired Bluetooth devices found".into());
    }
    devices.truncate(MAX_PAIRED_DEVICES);
    let blob = encode_paired_db(&devices);

    if let Some(vol) = target_volume {
        let name = installer::check_target_path(&vol)?;
        let root = Path::new("/Volumes").join(&name);
        let dest = host_assets::write_bt_keys_to_target(&root, &blob, local_mac)
            .map_err(|e| e.to_string())?;
        writeln!(
            out,
            "staged {} paired device(s) ({} bytes){} -> {}",
            devices.len(),
            blob.len(),
            if local_mac.is_some() { " + local BD_ADDR" } else { "" },
            dest.display()
        )
        .map_err(|e| e.to_string())?;
    }
    if let Some(store) = into_store {
        host_assets::write_bt_keys_into_store(Path::new(&store), &blob, local_mac)
            .map_err(|e| e.to_string())?;
        writeln!(
            out,
            "injected {} paired device(s) ({} bytes){} -> {}:{PAIRED_DB_PATH}",
            devices.len(),
            blob.len(),
            if local_mac.is_some() { " + local BD_ADDR" } else { "" },
            store
        )
        .map_err(|e| e.to_string())?;
    }
    if report.keychain_access_denied > 0 {
        writeln!(
            out,
            "note: macOS Keychain denied {} additional item(s); re-run with sudo or approve the macOS Keychain prompt to include them",
            report.keychain_access_denied
        )
        .map_err(|e| e.to_string())?;
    }
    // Print non-secret summary only (never key bytes or MAC addresses).
    for d in &devices {
        let transport = if d.is_ble() { "BLE" } else { "BR/EDR" };
        let label = if d.name().is_empty() { "<unnamed>" } else { d.name() };
        writeln!(
            out,
            "  [{transport}] {label} vid={:#06x} pid={:#06x} cod={:#08x} auto={}",
            d.identity.vendor_id, d.identity.product_id, d.cod, d.auto_connect
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn run_stage_fleet_keys(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let mut fleet_dir: Option<PathBuf> = None;
    let mut hostname: Option<String> = None;
    let mut target_volume: Option<String> = None;
    let mut into_store: Option<String> = None;

    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.to_str() {
            Some("--fleet-dir") => {
                fleet_dir = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --fleet-dir value")?
                        .into(),
                )
            }
            Some("--hostname") => {
                hostname = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --hostname value")?
                        .to_string(),
                )
            }
            Some("--target-volume") => {
                target_volume = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --target-volume value")?
                        .to_string(),
                )
            }
            Some("--into-store") => {
                into_store = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --into-store value")?
                        .to_string(),
                )
            }
            _ => return Err(format!("usage: apple-img {FLEET_USAGE}")),
        }
    }
    if target_volume.is_none() && into_store.is_none() {
        return Err(format!("specify --target-volume or --into-store; usage: apple-img {FLEET_USAGE}"));
    }
    let src = fleet_dir
        .or_else(|| host_assets::default_fleet_dir(None))
        .ok_or("cannot locate ~/.makepad/fleet (pass --fleet-dir <dir>)")?;

    if let Some(vol) = target_volume {
        let name = installer::check_target_path(&vol)?;
        let root = Path::new("/Volumes").join(&name);
        let staged = host_assets::stage_fleet_identity(&src, &root, hostname.as_deref())
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no valid DeskLink fleet identity (root.pub, id.key, id.cred) in {}", src.display()))?;
        writeln!(
            out,
            "staged DeskLink fleet identity ({}) -> /Volumes/{name}/{FLEET_REL_DIR}",
            staged.files.join(", ")
        )
        .map_err(|e| e.to_string())?;
    }
    if let Some(store) = into_store {
        let staged = host_assets::stage_fleet_identity_into_store(&src, Path::new(&store), hostname.as_deref())
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no valid DeskLink fleet identity (root.pub, id.key, id.cred) in {}", src.display()))?;
        writeln!(
            out,
            "injected DeskLink fleet identity ({}) -> {store}:/{FLEET_REL_DIR}",
            staged.files.join(", ")
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn run_sync_host_assets(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let mut opts = HostCompanionOptions::default();
    let mut target_volume: Option<String> = None;

    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.to_str() {
            Some("--no-bt-fw") => opts.stage_brcm_fw = false,
            Some("--no-bt-keys") => opts.stage_bt_keys = false,
            Some("--no-fleet-keys") => opts.stage_fleet_keys = false,
            Some("--keep-fleet-keys") => opts.stage_fleet_keys = true,
            Some("--reverse-link-key") => opts.reverse_link_key = true,
            Some("--brcm-source") => {
                opts.brcm_source_dir = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --brcm-source value")?
                        .into(),
                )
            }
            Some("--fleet-dir") => {
                opts.fleet_dir = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --fleet-dir value")?
                        .into(),
                )
            }
            Some("--hostname") => {
                opts.hostname_override = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --hostname value")?
                        .to_string(),
                )
            }
            Some("--bt-xml-dir") => {
                opts.bt_xml_dir = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --bt-xml-dir value")?
                        .into(),
                )
            }
            Some("--target-volume") => {
                target_volume = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --target-volume value")?
                        .to_string(),
                )
            }
            Some("--into-store") => {
                opts.into_store = Some(
                    it.next()
                        .and_then(|v| v.to_str())
                        .ok_or("missing --into-store value")?
                        .into(),
                )
            }
            _ => return Err(format!("usage: apple-img {SYNC_USAGE}")),
        }
    }
    if target_volume.is_none() && opts.into_store.is_none() {
        return Err(format!("specify --target-volume or --into-store; usage: apple-img {SYNC_USAGE}"));
    }

    let vol_path = match target_volume {
        Some(ref v) => {
            let name = installer::check_target_path(v)?;
            Some(Path::new("/Volumes").join(name))
        }
        None => None,
    };

    let summary = host_assets::stage_host_companion_assets(vol_path.as_deref(), &opts)
        .map_err(|e| e.to_string())?;
    writeln!(out, "{}", summary.summary_line()).map_err(|e| e.to_string())?;
    for note in [&summary.brcm_note, &summary.bt_note, &summary.fleet_note] {
        if !note.is_empty() {
            writeln!(out, "  - {note}").map_err(|e| e.to_string())?;
        }
    }
    for warn in &summary.warnings {
        writeln!(out, "  warning: {warn}").map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use wireless::bt::pairing::decode_paired_db;

    #[test]
    fn stage_bt_keys_and_fleet_keys_cli_inject_into_store_under_etc() {
        let root = std::env::temp_dir().join(format!("apple-img-bt-fleet-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _t = Temp(root.clone());

        let xml_dir = root.join("xml");
        let fleet_dir = root.join("fleet");
        fs::create_dir(&xml_dir).unwrap();
        fs::create_dir(&fleet_dir).unwrap();
        fs::write(
            xml_dir.join("AA:BB:CC:DD:EE:FF.plist"),
            r#"<?xml version="1.0"?><plist version="1.0"><dict><key>LinkKey</key><string>01-02-03-04-05-06-07-08-09-0A-0B-0C-0D-0E-0F-10</string></dict></plist>"#,
        )
        .unwrap();
        fs::write(fleet_dir.join("root.pub"), "root-pub-fixture\n").unwrap();
        fs::write(fleet_dir.join("id.key"), "id-key-fixture\n").unwrap();
        fs::write(fleet_dir.join("id.cred"), "mkid1.test-host.fixture\n").unwrap();

        let store = root.join("store.img");
        fs::write(&store, crate::store_patch::format_empty_store_for_test(64)).unwrap();

        let mut out = Vec::new();
        let bt_args: Vec<OsString> = [
            "--from-xml-dir", xml_dir.to_str().unwrap(),
            "--local-bd-addr", "10:20:30:40:50:60",
            "--into-store", store.to_str().unwrap(),
        ]
        .iter()
        .map(OsString::from)
        .collect();
        run(&bt_args, &mut out).unwrap();
        let log = String::from_utf8(out).unwrap();
        assert!(log.contains("/etc/bt/paired.bin"), "{log}");
        assert!(!log.contains("0102030405"), "must never print key bytes");

        let mut fleet_out = Vec::new();
        let fleet_args: Vec<OsString> = [
            "--fleet-dir", fleet_dir.to_str().unwrap(),
            "--hostname", "test-host",
            "--into-store", store.to_str().unwrap(),
        ]
        .iter()
        .map(OsString::from)
        .collect();
        run_stage_fleet_keys(&fleet_args, &mut fleet_out).unwrap();

        let raw = fs::read(&store).unwrap();
        let paired = crate::store_patch::read_kv_from_raw_store_for_test(raw.clone(), "/etc/bt/paired.bin");
        assert_eq!(decode_paired_db(&paired).unwrap().len(), 1);
        assert_eq!(
            crate::store_patch::read_kv_from_raw_store_for_test(raw.clone(), "/etc/bt/bd_addr"),
            vec![0x10, 0x20, 0x30, 0x40, 0x50, 0x60]
        );
        assert_eq!(
            crate::store_patch::read_kv_from_raw_store_for_test(raw.clone(), "/etc/fleet/id.cred"),
            b"mkid1.test-host.fixture\n"
        );
        assert_eq!(
            crate::store_patch::read_kv_from_raw_store_for_test(raw, "/etc/hostname"),
            b"test-host\n"
        );
    }
}
