//! The install, backup and uninstall transactions against a mock ADB scope backed by a sparse
//! virtual `mmcblk0`.

use super::*;
use crate::adb_tcp::test_server::{MockAdbServer, MockAdbState};
use crate::install_backup::{check_restore_recovery, restore_file, stock_recovery, BackupState, MANIFEST};
use crate::{recovery, rsce, sd_make, test_kernel};
use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

const STOCK_PARM_TEXT: &str = "FIRMWARE_VER:6.0.1\nMACHINE_MODEL:DHO900\nCMDLINE: console=ttyS2,115200n8 mtdparts=rk29xxnand:0x00002000@0x00000000(parameter),0x00002000@0x00002000(uboot),0x00002000@0x00004000(trust),0x00002000@0x00006000(misc),0x00008000@0x00008000(resource),0x0000C000@0x00010000(kernel),0x00010000@0x0001C000(boot),0x00020000@0x0002C000(recovery),0x00038000@0x0004C000(backup),0x00040000@0x00084000(cache),0x00400000@0x000C4000(system),0x00008000@0x004C4000(metadata),0x00000040@0x004CC000(verity_mode),0x00002000@0x004CC040(baseparamer),0x00000400@0x004CE040(frp),0x000FA000@0x004CE440(rigol),-@0x00600000(userdata)\n";

/// Sparse 32 GiB virtual `mmcblk0` backing our loopback mock ADB server.
#[derive(Default)]
struct VirtualMmc {
    sectors: BTreeMap<u64, [u8; SECTOR]>,
    written_lbas: Vec<u64>,
    shell_cmds: Vec<String>,
    corrupt_recovery_readback: bool,
}

impl VirtualMmc {
    fn new_stock() -> Self {
        let mut mmc = Self::default();
        let parm = sd_make::encode_parm_block(STOCK_PARM_TEXT).unwrap();
        mmc.write_bytes(PARM_LBA, &parm);
        mmc.write_bytes(IDB_LBA, &[0x11; 4 * SECTOR]);
        mmc.write_bytes(UBOOT_LBA, &[0x22; 4 * SECTOR]);
        mmc.write_bytes(TRUST_LBA, &[0x33; 4 * SECTOR]);

        let mut stock_boot = vec![0x5Au8; 8 * SECTOR];
        stock_boot[..4].copy_from_slice(&KRNL_MAGIC);
        stock_boot[4..8].copy_from_slice(&0x10_0000u32.to_le_bytes());
        mmc.write_bytes(BOOT_LBA, &stock_boot);
        mmc.write_bytes(BACKUP_LBA, &stock_boot);

        mmc.write_bytes(RECOVERY_LBA, &stock_recovery_img());
        mmc
    }

    fn write_bytes(&mut self, start_lba: u64, data: &[u8]) {
        for (i, chunk) in data.chunks(SECTOR).enumerate() {
            let mut sec = [0u8; SECTOR];
            sec[..chunk.len()].copy_from_slice(chunk);
            self.sectors.insert(start_lba + i as u64, sec);
        }
    }

    fn read_bytes(&self, start_lba: u64, sectors: u64) -> Vec<u8> {
        let mut out = vec![0u8; (sectors as usize) * SECTOR];
        for i in 0..sectors {
            if let Some(sec) = self.sectors.get(&(start_lba + i)) {
                out[i as usize * SECTOR..(i as usize + 1) * SECTOR].copy_from_slice(sec);
            }
        }
        out
    }
}

fn test_geo() -> BackupGeometry {
    BackupGeometry {
        idb_sectors: 4,
        uboot_sectors: 4,
        trust_sectors: 4,
        boot_sectors: 8,
        recovery_sectors: 32,
        backup_sectors: 8,
        misc_sectors: 16,
        rigol_sectors: 4,
    }
}

fn test_dtb() -> Vec<u8> {
    let mut dtb = Vec::new();
    for n in [0xd00dfeedu32, 72, 56, 72, 40, 17, 16, 0, 0, 16] {
        dtb.extend(n.to_be_bytes());
    }
    dtb.extend([0; 16]);
    for n in [1u32, 0, 2, 9] {
        dtb.extend(n.to_be_bytes());
    }
    dtb
}

/// A MakepadOS recovery loader (named `makepados`).
fn test_recovery_img() -> Vec<u8> {
    let stage1 = test_kernel(4096);
    let stage2 = test_kernel(4096);
    recovery::build(stage1, stage2, &test_dtb(), recovery::NetworkOptions::default()).unwrap()
}

/// A stock-like recovery partition: an Android boot image the loader accepts, padded with
/// zeros to the test geometry's 32 sectors.
fn stock_recovery_img() -> Vec<u8> {
    let parts = bootimg::BootParts {
        kernel: test_kernel(4096),
        ramdisk: vec![0x7C; 64],
        second: rsce::build_dtb(&test_dtb()).unwrap(),
        name: "recovery".into(),
        cmdline: String::new(),
    };
    let mut img = bootimg::build(&parts).unwrap();
    img.resize(32 * SECTOR, 0);
    img
}

fn parse_dd_arg<'a>(cmd: &'a str, key: &str) -> Option<&'a str> {
    cmd.split_whitespace().find_map(|tok| tok.strip_prefix(key))
}

fn start_mock_scope(mmc: Arc<Mutex<VirtualMmc>>) -> MockAdbServer {
    let mut st = MockAdbState::default();
    let mmc_ref = Arc::clone(&mmc);
    st.shell_handler = Some(Box::new(move |adb_st, cmd| {
        let cmd = cmd.trim();
        mmc_ref.lock().unwrap().shell_cmds.push(cmd.to_owned());
        if cmd.starts_with("sha256sum ") {
            let path = cmd.split_whitespace().nth(1).unwrap();
            if let Some(bytes) = adb_st.files.get(path) {
                return format!("{}  {path}\n", sha256_hex(bytes));
            }
            return String::new();
        }
        if let Some(cmd) = cmd
            .strip_prefix("if command -v busybox >/dev/null 2>&1; then busybox dd ")
            .and_then(|rest| rest.split_once(" 2>/dev/null; else "))
            .map(|(args, _)| args)
        {
            let if_path = parse_dd_arg(cmd, "if=").unwrap();
            let of_path = parse_dd_arg(cmd, "of=").unwrap();
            let bs: usize = parse_dd_arg(cmd, "bs=").and_then(|v| v.parse().ok()).unwrap_or(512);
            let skip: u64 = parse_dd_arg(cmd, "skip=").and_then(|v| v.parse().ok()).unwrap_or(0);
            let seek: u64 = parse_dd_arg(cmd, "seek=").and_then(|v| v.parse().ok()).unwrap_or(0);
            let count: u64 = parse_dd_arg(cmd, "count=").and_then(|v| v.parse().ok()).unwrap_or(0);
            if if_path == MMC_DEV {
                assert_eq!(bs, 512);
                let mut data = mmc_ref.lock().unwrap().read_bytes(skip, count);
                if of_path == TMP_VERIFY && skip == RECOVERY_LBA && mmc_ref.lock().unwrap().corrupt_recovery_readback {
                    data[0] ^= 0xFF;
                }
                adb_st.files.insert(of_path.to_owned(), data);
            } else if of_path == MMC_DEV {
                assert_eq!(bs, 512);
                let src = adb_st.files.get(if_path).expect("dd input missing").clone();
                let need = (count as usize) * bs;
                assert_eq!(src.len(), need);
                let mut guard = mmc_ref.lock().unwrap();
                guard.write_bytes(seek, &src);
                for i in 0..count {
                    guard.written_lbas.push(seek + i);
                }
            } else if if_path == "/dev/zero" {
                adb_st.files.insert(of_path.to_owned(), vec![0u8; (count as usize) * bs]);
            } else {
                let src = adb_st.files.get(if_path).unwrap().clone();
                let dst = adb_st.files.entry(of_path.to_owned()).or_default();
                let start = (seek as usize) * bs;
                let end = start + src.len();
                if dst.len() < end {
                    dst.resize(end, 0);
                }
                dst[start..end].copy_from_slice(&src);
            }
            return "__OK__\n".to_owned();
        }
        if let Some(rest) = cmd.strip_prefix("rm -f ") {
            for pat in rest.split_whitespace() {
                if let Some(prefix) = pat.strip_suffix('*') {
                    adb_st.files.retain(|k, _| !k.starts_with(prefix));
                } else {
                    adb_st.files.remove(pat);
                }
            }
            return String::new();
        }
        String::new()
    }));
    MockAdbServer::start(st)
}

fn plan(backup_dir: &Path, dry_run: bool) -> InstallPlan {
    InstallPlan { recovery_img: test_recovery_img(), backup_dir: backup_dir.to_path_buf(), max_strikes: 3, internal_store_mib: 0, dry_run }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dho900-install-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

#[test]
fn internal_store_stops_before_upload_if_dd_lacks_a_success_line() {
    let server = MockAdbServer::start(MockAdbState {
        shell_handler: Some(Box::new(|_, cmd| {
            assert!(cmd.contains("busybox dd if=/dev/zero ") && cmd.ends_with(" && echo __OK__"));
            "dd: conv option disabled\r\n".into()
        })),
        ..MockAdbState::default()
    });
    let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
    assert!(matches!(provision_internal_store(&mut adb, 1024), Err(InstallError::VerifyFailed(_))));
    assert!(server.state.lock().unwrap().files.is_empty(), "allocation failure must abort before uploading metadata");
}

#[test]
fn remote_helpers_include_busybox_fallbacks_for_android_7() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_ref = Arc::clone(&seen);
    let server = MockAdbServer::start(MockAdbState {
        shell_handler: Some(Box::new(move |_, cmd| {
            seen_ref.lock().unwrap().push(cmd.to_owned());
            if cmd.contains("busybox sha256sum ") {
                format!("{}  /data/local/tmp/x\n", "a".repeat(64))
            } else if cmd.contains("busybox dd ") && cmd.ends_with(" && echo __OK__") {
                "__OK__\n".into()
            } else {
                String::new()
            }
        })),
        ..MockAdbState::default()
    });
    let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
    assert_eq!(remote_sha256(&mut adb, "/data/local/tmp/x").unwrap(), "a".repeat(64));
    remote_dd(&mut adb, "t", "if=/a of=/b bs=512 count=1 conv=fsync").unwrap();
    remote_dd(&mut adb, "t", "if=/a of=/b bs=4096 count=1 conv=notrunc,fsync").unwrap();
    let cmds = seen.lock().unwrap();
    assert!(cmds[1].contains("|| (dd if=/a of=/b bs=512 count=1 2>/dev/null && sync)"));
    assert!(!cmds[2].contains("&& sync)"), "must never drop notrunc");
}

#[test]
fn aborts_with_zero_writes_if_backup_partition_not_krnl() {
    let mut stock = VirtualMmc::new_stock();
    // Corrupt backup[0..4] so it is no longer KRNL.
    stock.sectors.get_mut(&BACKUP_LBA).unwrap()[0] = b'X';
    let mmc = Arc::new(Mutex::new(stock));
    let server = start_mock_scope(Arc::clone(&mmc));
    let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
    let backup_dir = temp_dir("bad-backup");
    let plan = InstallPlan {
        recovery_img: test_recovery_img(),
        backup_dir: backup_dir.clone(),
        max_strikes: 3,
        internal_store_mib: 0,
        dry_run: false,
    };
    let err = run_install_with_geometry(&mut adb, &plan, test_geo()).unwrap_err();
    assert!(matches!(err, InstallError::InvalidBackupPartition(_)), "expected InvalidBackupPartition, got {err}");
    assert!(mmc.lock().unwrap().written_lbas.is_empty(), "ZERO sectors may be written when backup is invalid");
    let _ = fs::remove_dir_all(&backup_dir);
}

#[test]
fn aborts_before_boot_flip_if_recovery_verify_fails() {
    let mut stock = VirtualMmc::new_stock();
    stock.corrupt_recovery_readback = true;
    let mmc = Arc::new(Mutex::new(stock));
    let server = start_mock_scope(Arc::clone(&mmc));
    let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
    let backup_dir = temp_dir("rec-fail");
    let plan = InstallPlan {
        recovery_img: test_recovery_img(),
        backup_dir: backup_dir.clone(),
        max_strikes: 3,
        internal_store_mib: 0,
        dry_run: false,
    };
    let err = run_install_with_geometry(&mut adb, &plan, test_geo()).unwrap_err();
    assert!(matches!(err, InstallError::Sha256Mismatch { .. }), "expected Sha256Mismatch, got {err}");
    let boot0 = mmc.lock().unwrap().read_bytes(BOOT_LBA, 1);
    assert_eq!(&boot0[..4], &KRNL_MAGIC, "boot[0..4] MUST remain KRNL when recovery verify fails");
    assert!(!mmc.lock().unwrap().written_lbas.contains(&BOOT_LBA));
    let _ = fs::remove_dir_all(&backup_dir);
}

#[test]
fn dry_run_verifies_and_writes_zero_sectors() {
    let mmc = Arc::new(Mutex::new(VirtualMmc::new_stock()));
    let server = start_mock_scope(Arc::clone(&mmc));
    let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
    let backup_dir = temp_dir("dry-run");
    let plan = InstallPlan {
        recovery_img: test_recovery_img(),
        backup_dir: backup_dir.clone(),
        max_strikes: 3,
        internal_store_mib: 0,
        dry_run: true,
    };
    let summary = run_install_with_geometry(&mut adb, &plan, test_geo()).unwrap();
    assert!(summary.dry_run && !summary.boot_flipped);
    assert!(mmc.lock().unwrap().written_lbas.is_empty(), "dry-run must write zero sectors");
    assert!(!mmc.lock().unwrap().shell_cmds.iter().any(|c| c.contains("reboot")), "dry-run must never reboot");
    assert!(backup_dir.join("manifest.sha256").is_file());
    let _ = fs::remove_dir_all(&backup_dir);
}

#[test]
fn full_install_and_uninstall_roundtrip() {
    let initial = VirtualMmc::new_stock();
    let orig_boot = initial.read_bytes(BOOT_LBA, 8);
    let orig_backup = initial.read_bytes(BACKUP_LBA, 8);
    let orig_rec = initial.read_bytes(RECOVERY_LBA, 32);

    let mmc = Arc::new(Mutex::new(initial));
    let server = start_mock_scope(Arc::clone(&mmc));
    let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
    let backup_dir = temp_dir("full-roundtrip");
    let rec_img = test_recovery_img();
    let plan = InstallPlan {
        recovery_img: rec_img.clone(),
        backup_dir: backup_dir.clone(),
        max_strikes: 3,
        internal_store_mib: 0,
        dry_run: false,
    };
    let summary = run_install_with_geometry(&mut adb, &plan, test_geo()).unwrap();
    assert!(summary.boot_flipped && !summary.dry_run);
    assert_eq!(summary.recovery_sha256, sha256_hex(&rec_img));
    {
        let guard = mmc.lock().unwrap();
        let n = guard.shell_cmds.len();
        assert!(n >= 3, "expected cleanup, sync, and reboot: {:?}", guard.shell_cmds);
        assert!(guard.shell_cmds[n - 3].starts_with("rm -f "));
        assert_eq!(guard.shell_cmds[n - 2], "sync");
        assert!(guard.shell_cmds[n - 1].contains("svc power reboot") && guard.shell_cmds[n - 1].contains("reboot"));
    }

    // Verify backup manifest & files.
    let manifest = fs::read_to_string(backup_dir.join("manifest.sha256")).unwrap();
    for name in ["parameter.bin", "idb.bin", "uboot.bin", "trust.bin", "boot.bin", "recovery.bin", "backup_boot.bin", "misc.bin"] {
        let bytes = fs::read(backup_dir.join(name)).unwrap();
        let expected_line = format!("{}  {name}", sha256_hex(&bytes));
        assert!(manifest.contains(&expected_line), "manifest missing {name}");
    }

    // Verify installed device state: recovery SHA-256, misc A/B CRC-32, boot[0..4]==MKPB, boot[4..]==backup[4..], backup untouched!
    {
        let guard = mmc.lock().unwrap();
        let rec_on_disk = guard.read_bytes(RECOVERY_LBA, (rec_img.len() / SECTOR) as u64);
        assert_eq!(rec_on_disk, rec_img);
        let slot_a = guard.read_bytes(MISC_LBA + MISC_STRIKE_SLOT_A_REL_SECTOR, 1);
        let slot_b = guard.read_bytes(MISC_LBA + MISC_STRIKE_SLOT_B_REL_SECTOR, 1);
        let dec_a = BootStrikeRecord::decode_sector(&slot_a).unwrap();
        let dec_b = BootStrikeRecord::decode_sector(&slot_b).unwrap();
        assert_eq!(dec_a, dec_b);
        assert_eq!((dec_a.strikes, dec_a.max_strikes, dec_a.seq), (0, 3, 1));
        let boot_on_disk = guard.read_bytes(BOOT_LBA, 8);
        assert_eq!(&boot_on_disk[..4], &MKPB_MAGIC);
        assert_eq!(&boot_on_disk[4..], &orig_backup[4..]);
        assert_eq!(guard.read_bytes(BACKUP_LBA, 8), orig_backup, "backup must never be written");
        assert!(!guard.written_lbas.iter().any(|&lba| lba >= BACKUP_LBA && lba < BACKUP_LBA + BACKUP_SECTORS));
    }

    // Uninstall restoring original recovery -> boot & recovery return bit-for-bit to factory state!
    let backed_up_rec = fs::read(backup_dir.join("recovery.bin")).unwrap();
    let before_uninstall_cmds = mmc.lock().unwrap().shell_cmds.len();
    run_uninstall(&mut adb, Some(&backed_up_rec), true).unwrap();
    {
        let guard = mmc.lock().unwrap();
        let tail = &guard.shell_cmds[before_uninstall_cmds..];
        assert!(tail.iter().any(|c| c == "sync") && tail.last().is_some_and(|c| c.contains("reboot")), "uninstall must end with sync + clean reboot: {tail:?}");
        assert_eq!(guard.read_bytes(BOOT_LBA, 8), orig_boot, "boot restored bit-for-bit");
        assert_eq!(guard.read_bytes(RECOVERY_LBA, 32), orig_rec, "recovery restored bit-for-bit");
        let slot_a = guard.read_bytes(MISC_LBA + MISC_STRIKE_SLOT_A_REL_SECTOR, 1);
        let slot_b = guard.read_bytes(MISC_LBA + MISC_STRIKE_SLOT_B_REL_SECTOR, 1);
        let (rec, _) = boot_control::resolve_ab_sectors(&slot_a, &slot_b);
        assert_eq!(rec.strikes, 0);
        assert_eq!(rec.reverts_total, 1);
        assert_eq!(rec.last_reason, BootReason::UserRequestedRevert as u8);
    }
    let _ = fs::remove_dir_all(&backup_dir);
}

#[test]
fn repeat_install_keeps_the_stock_backup_and_restore_flashes_it() {
    let initial = VirtualMmc::new_stock();
    let orig_rec = initial.read_bytes(RECOVERY_LBA, 32);
    let mmc = Arc::new(Mutex::new(initial));
    let server = start_mock_scope(Arc::clone(&mmc));
    let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
    let dir = temp_dir("repeat");
    let first = run_install_with_geometry(&mut adb, &plan(&dir, false), test_geo()).unwrap();
    assert!(first.boot_flipped && !first.backup_kept);
    let manifest = fs::read(dir.join(MANIFEST)).unwrap();
    assert!(matches!(install_backup::inspect(&dir).unwrap(), BackupState::Stock(_)), "the first backup is the stock backup");
    // Again, over an installed scope (boot is MKPB, recovery is MakepadOS): the stock backup stays.
    for dry_run in [true, false] {
        let again = run_install_with_geometry(&mut adb, &plan(&dir, dry_run), test_geo()).unwrap();
        assert!(again.backup_kept, "dry_run={dry_run}");
        assert_eq!(fs::read(dir.join("recovery.bin")).unwrap(), orig_rec, "the stock recovery backup is never replaced");
        assert_eq!(fs::read(dir.join(MANIFEST)).unwrap(), manifest);
    }
    // A plain backup never overwrites it either.
    let err = install_backup::run_backup_with_geometry(&mut adb, &dir, false, test_geo()).unwrap_err();
    assert!(err.to_string().contains("never overwritten"), "{err}");
    // Restore from the folder: the stock recovery goes back bit for bit.
    let rec = stock_recovery(&dir).unwrap();
    assert_eq!(restore_file(&dir.join("recovery.bin")).unwrap(), rec);
    run_uninstall(&mut adb, Some(&rec), false).unwrap();
    assert_eq!(mmc.lock().unwrap().read_bytes(RECOVERY_LBA, 32), orig_rec);
    assert_eq!(&mmc.lock().unwrap().read_bytes(BOOT_LBA, 1)[..4], &KRNL_MAGIC);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unusable_backup_folders_are_refused_before_any_write() {
    let mmc = Arc::new(Mutex::new(VirtualMmc::new_stock()));
    let server = start_mock_scope(Arc::clone(&mmc));
    let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
    let good = temp_dir("good");
    run_install_with_geometry(&mut adb, &plan(&good, true), test_geo()).unwrap();
    let refuse = |tag: &str, edit: &dyn Fn(&Path), want: &str| {
        let dir = temp_dir(tag);
        fs::create_dir_all(&dir).unwrap();
        for entry in fs::read_dir(&good).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), dir.join(entry.file_name())).unwrap();
        }
        edit(&dir);
        let before: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| fs::read(e.unwrap().path()).unwrap()).collect();
        let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
        let err = run_install_with_geometry(&mut adb, &plan(&dir, false), test_geo()).unwrap_err();
        assert!(matches!(err, InstallError::Backup(_)) && err.to_string().contains(want), "{tag}: {err}");
        assert!(mmc.lock().unwrap().written_lbas.is_empty(), "{tag}: zero sectors written");
        let after: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| fs::read(e.unwrap().path()).unwrap()).collect();
        assert_eq!(before, after, "{tag}: the folder is untouched");
        assert!(stock_recovery(&dir).is_err(), "{tag}: Restore refuses it too");
        let _ = fs::remove_dir_all(&dir);
    };
    refuse("no-manifest", &|d| fs::remove_file(d.join(MANIFEST)).unwrap(), "no manifest.sha256");
    refuse("tampered", &|d| fs::write(d.join("recovery.bin"), vec![0u8; 32 * SECTOR]).unwrap(), "does not match its SHA-256");
    refuse("stray", &|d| fs::write(d.join("extra.bin"), b"x").unwrap(), "not listed");
    // Replaces one file and its manifest line, so only the content checks can refuse it.
    let reseal = |d: &Path, name: &str, bytes: &[u8]| {
        fs::write(d.join(name), bytes).unwrap();
        let manifest: String = fs::read_to_string(d.join(MANIFEST))
            .unwrap()
            .lines()
            .map(|l| if l.ends_with(&format!("  {name}")) { format!("{}  {name}\n", sha256_hex(bytes)) } else { format!("{l}\n") })
            .collect();
        fs::write(d.join(MANIFEST), manifest).unwrap();
    };
    refuse("after-install", &|d| {
        let mut boot = fs::read(d.join("boot.bin")).unwrap();
        boot[..4].copy_from_slice(&MKPB_MAGIC);
        reseal(d, "boot.bin", &boot);
    }, "taken after MakepadOS was installed");
    refuse("makepados-recovery", &|d| {
        let mut rec = test_recovery_img();
        rec.resize(32 * SECTOR, 0);
        reseal(d, "recovery.bin", &rec);
    }, "MakepadOS recovery loader");
    // Another scope's stock backup: same layout, a different `backup` partition.
    let foreign = temp_dir("foreign");
    let other = Arc::new(Mutex::new(VirtualMmc::new_stock()));
    {
        let mut guard = other.lock().unwrap();
        let mut backup = guard.read_bytes(BACKUP_LBA, 8);
        backup[100] ^= 0xFF;
        guard.write_bytes(BACKUP_LBA, &backup);
        guard.write_bytes(BOOT_LBA, &backup);
    }
    let other_server = start_mock_scope(Arc::clone(&other));
    let mut other_adb = AdbClient::connect(other_server.addr, Duration::from_secs(5)).unwrap();
    install_backup::run_backup_with_geometry(&mut other_adb, &foreign, false, test_geo()).unwrap();
    let err = run_install_with_geometry(&mut adb, &plan(&foreign, false), test_geo()).unwrap_err();
    assert!(err.to_string().contains("another scope"), "{err}");
    assert!(mmc.lock().unwrap().written_lbas.is_empty(), "zero sectors written to the wrong scope");
    let _ = fs::remove_dir_all(&foreign);
    let _ = fs::remove_dir_all(&good);
}

#[test]
fn restore_refuses_a_makepados_or_mismatched_recovery_before_touching_the_scope() {
    let mmc = Arc::new(Mutex::new(VirtualMmc::new_stock()));
    let server = start_mock_scope(Arc::clone(&mmc));
    let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
    let keyed = recovery::rekey(&test_recovery_img(), recovery::NetworkOptions { ota_key: Some(&"c4".repeat(32)), ..Default::default() }).unwrap();
    for (what, img) in [("MakepadOS", test_recovery_img()), ("MakepadOS", keyed), ("valid recovery boot image", vec![0x7C; 32 * SECTOR])] {
        let err = run_uninstall(&mut adb, Some(&img), false).unwrap_err();
        assert!(matches!(err, InstallError::InvalidRecoveryImage(_)) && err.to_string().contains(what), "{err}");
    }
    assert!(mmc.lock().unwrap().written_lbas.is_empty(), "a refused restore writes nothing");
    check_restore_recovery(&stock_recovery_img()).unwrap();
    // A file whose manifest beside it names another digest is refused.
    let dir = temp_dir("restore-file");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("recovery.bin"), stock_recovery_img()).unwrap();
    assert_eq!(restore_file(&dir.join("recovery.bin")).unwrap(), stock_recovery_img(), "no manifest: the content checks decide");
    fs::write(dir.join(MANIFEST), format!("{}  recovery.bin\n", "0".repeat(64))).unwrap();
    assert!(matches!(restore_file(&dir.join("recovery.bin")), Err(InstallError::Sha256Mismatch { .. })));
    fs::write(dir.join(MANIFEST), format!("{}  boot.bin\n", "0".repeat(64))).unwrap();
    assert!(restore_file(&dir.join("recovery.bin")).unwrap_err().to_string().contains("not listed"));
    let _ = fs::remove_dir_all(&dir);
}
