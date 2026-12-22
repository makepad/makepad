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
    InstallPlan { recovery_img: test_recovery_img(), backup_dir: backup_dir.to_path_buf(), max_strikes: 3, internal_store_mib: 0, internal_store_seed: None, dry_run }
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
    assert!(matches!(provision_internal_store(&mut adb, 1024, None), Err(InstallError::VerifyFailed(_))));
    assert!(server.state.lock().unwrap().files.is_empty(), "allocation failure must abort before uploading metadata");
}

#[test]
fn internal_store_seed_uploads_in_runs_with_superblocks_last_and_mounts_with_the_warm_cache() {
    use dho900_pkg::jit_cache::{JitCache, TableWriter};
    use makepad_os_core::store::GitPackExtentHeader;
    let seal = "ab".repeat(32);
    let (meta, root) = (format!("/cache/codedb/{seal}/{seal}.meta"), format!("/cache/codedb/{seal}/root"));
    let mut cache = TableWriter::default();
    cache.push(&meta, &[8; 50_000]).unwrap();
    cache.push(&root, &[7; 192]).unwrap();
    let cache = cache.finish().unwrap();
    let h = GitPackExtentHeader::new([1; 20], [2; 20], 0, 32, 1072, "refs/heads/work").unwrap();
    let mut pack = vec![0; h.total_len().unwrap() as usize];
    h.encode(&mut pack).unwrap();
    let inputs = |store_mib| crate::usb_make::UsbInputs {
        store_mib,
        jit_elf: b"\x7fELF\r\n\0\xff".repeat(300),
        std_bundle: crate::store_img::encode_std_bundle(&[("core/lib.rs".into(), vec![3; 777])]).unwrap(),
        git_pack: pack.clone(),
        commercial_pack: None,
        kernel: None,
        ota_key: None,
        compress_jit: true,
        web_clients: None,
        jit_cache: Some(crate::store_img::CacheSeed::Legacy(JitCache::decode(cache.clone()).unwrap())),
    };
    assert!(InternalStoreSeed::new(inputs(512)).unwrap_err().contains(">= 1024"));
    let seed = InternalStoreSeed::new(inputs(1024)).unwrap();
    assert!(seed.manifest().ends_with("/cache keys=2 bytes=50192\r\n"), "{}", seed.manifest());

    let mmc = Arc::new(Mutex::new(VirtualMmc::default()));
    let server = start_mock_scope(Arc::clone(&mmc));
    let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
    assert!(matches!(provision_internal_store(&mut adb, 2048, Some(&seed)), Err(InstallError::VerifyFailed(_))));
    provision_internal_store(&mut adb, 1024, Some(&seed)).unwrap();
    let uploads: Vec<String> = mmc.lock().unwrap().shell_cmds.iter()
        .filter(|c| c.contains(&format!("busybox dd if={TMP_STORE_HDR} of={INTERNAL_STORE_PATH} ")))
        .cloned()
        .collect();
    let written = (seed.upload_bytes() / STORE_BLOCK_SIZE as u64) as usize;
    assert!(uploads.len() < written / 4, "{} uploads for {written} blocks: contiguous blocks travel together", uploads.len());
    let (last, body) = uploads.split_last().unwrap();
    assert!(last.contains(" seek=0 count=2 "), "the superblocks go last: {last}");
    assert!(!body.iter().any(|c| c.contains(" seek=0 ") || c.contains(" seek=1 ")));

    let image = server.state.lock().unwrap().files.remove(INTERNAL_STORE_PATH).unwrap();
    assert_eq!(image.len(), 1024 << 20);
    let mut ws = vec![0; workspace_len(1024 * 256)];
    let mut store = Store::mount(crate::store_img::MemDisk(image), &mut ws).unwrap();
    let mut buf = vec![0; 50_000];
    assert_eq!(store.get_kv(meta.as_bytes(), &mut buf), Ok(50_000));
    assert_eq!(buf, [8; 50_000]);
    assert_eq!(store.get_kv(b"/sys/makepad-jit.elf", &mut buf).map(|n| &buf[..n.min(8)]), Ok(&b"MKPLZ401"[..]));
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
        internal_store_seed: None,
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
        internal_store_seed: None,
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
        internal_store_seed: None,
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
        internal_store_seed: None,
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

/// The active strike record on the virtual card.
fn active_strikes(mmc: &Mutex<VirtualMmc>) -> BootStrikeRecord {
    let guard = mmc.lock().unwrap();
    let a = guard.read_bytes(MISC_LBA + MISC_STRIKE_SLOT_A_REL_SECTOR, 1);
    let b = guard.read_bytes(MISC_LBA + MISC_STRIKE_SLOT_B_REL_SECTOR, 1);
    boot_control::resolve_ab_sectors(&a, &b).0
}

fn in_recovery_or_backup(lba: u64) -> bool {
    (RECOVERY_LBA..RECOVERY_LBA + RECOVERY_SECTORS).contains(&lba) || (BACKUP_LBA..BACKUP_LBA + BACKUP_SECTORS).contains(&lba)
}

#[test]
fn boot_select_switches_both_ways_flipping_only_the_selector() {
    let mmc = Arc::new(Mutex::new(VirtualMmc::new_stock()));
    let server = start_mock_scope(Arc::clone(&mmc));
    let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
    let dir = temp_dir("boot-select");
    run_install_with_geometry(&mut adb, &plan(&dir, false), test_geo()).unwrap();
    let (recovery, backup) = {
        let mut guard = mmc.lock().unwrap();
        guard.written_lbas.clear();
        (guard.read_bytes(RECOVERY_LBA, 32), guard.read_bytes(BACKUP_LBA, 8))
    };
    let cmds_since = |from: usize| mmc.lock().unwrap().shell_cmds[from..].to_vec();
    let ends_with_reboot = |cmds: &[String]| {
        let n = cmds.len();
        n >= 3 && cmds[n - 3].starts_with("rm -f ") && cmds[n - 2] == "sync" && cmds[n - 1].contains("svc power reboot")
    };

    // MakepadOS -> stock: the selector first, then the strike reset counted as a revert.
    let mark = mmc.lock().unwrap().shell_cmds.len();
    let s = run_boot_select(&mut adb, BootTarget::Stock, false).unwrap();
    assert_eq!((s.before, s.flipped, s.recovery_sha256.as_deref(), s.dry_run), (MKPB_MAGIC, true, None, false));
    assert!(ends_with_reboot(&cmds_since(mark)), "sync + clean reboot last: {:?}", cmds_since(mark));
    {
        let guard = mmc.lock().unwrap();
        let boot = guard.read_bytes(BOOT_LBA, 8);
        assert_eq!((&boot[..4], &boot[4..]), (&KRNL_MAGIC[..], &backup[4..]));
        let misc_b = MISC_LBA + MISC_STRIKE_SLOT_B_REL_SECTOR;
        assert_eq!(guard.written_lbas, vec![BOOT_LBA, misc_b], "the selector, then one strike slot");
    }
    let r = active_strikes(&mmc);
    assert_eq!((r.seq, r.strikes, r.flags, r.reverts_total, r.last_reason), (2, 0, 0, 1, BootReason::UserRequestedRevert as u8));

    // A MakepadOS boot that struck out and left a one-shot stock request behind.
    {
        let mut stuck = r;
        stuck.seq = 10;
        stuck.strikes = 3;
        stuck.flags = boot_control::STRIKE_FLAG_ONE_SHOT_STOCK;
        mmc.lock().unwrap().write_bytes(MISC_LBA + MISC_STRIKE_SLOT_A_REL_SECTOR, &stuck.encode_sector());
    }
    // Stock -> MakepadOS: the strike reset first (its first boot must not revert), then the selector.
    mmc.lock().unwrap().written_lbas.clear();
    let mark = mmc.lock().unwrap().shell_cmds.len();
    let s = run_boot_select(&mut adb, BootTarget::MakepadOs, false).unwrap();
    assert_eq!((s.before, s.flipped), (KRNL_MAGIC, true));
    assert_eq!(s.recovery_sha256, Some(sha256_hex(&test_recovery_img())), "the loader the install flashed");
    assert!(ends_with_reboot(&cmds_since(mark)));
    {
        let guard = mmc.lock().unwrap();
        let boot = guard.read_bytes(BOOT_LBA, 8);
        assert_eq!((&boot[..4], &boot[4..]), (&MKPB_MAGIC[..], &backup[4..]));
        assert_eq!(guard.written_lbas, vec![MISC_LBA + MISC_STRIKE_SLOT_B_REL_SECTOR, BOOT_LBA], "the strike slot, then the selector");
        assert_eq!(guard.read_bytes(RECOVERY_LBA, 32), recovery, "recovery bit for bit");
        assert_eq!(guard.read_bytes(BACKUP_LBA, 8), backup, "backup bit for bit");
    }
    let r = active_strikes(&mmc);
    assert_eq!((r.seq, r.strikes, r.flags, r.reverts_total, r.last_reason), (11, 0, 0, 1, BootReason::InitialInstall as u8));

    // Already MakepadOS: the strikes are reset, the selector is not written again.
    mmc.lock().unwrap().written_lbas.clear();
    let s = run_boot_select(&mut adb, BootTarget::MakepadOs, false).unwrap();
    assert!(!s.flipped);
    assert_eq!(mmc.lock().unwrap().written_lbas, vec![MISC_LBA + MISC_STRIKE_SLOT_A_REL_SECTOR]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn boot_select_dry_run_reads_and_checks_but_writes_nothing() {
    let mmc = Arc::new(Mutex::new(VirtualMmc::new_stock()));
    let server = start_mock_scope(Arc::clone(&mmc));
    let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
    let dir = temp_dir("boot-select-dry");
    run_install_with_geometry(&mut adb, &plan(&dir, false), test_geo()).unwrap();
    for (target, before) in [(BootTarget::Stock, MKPB_MAGIC), (BootTarget::MakepadOs, MKPB_MAGIC)] {
        let card = mmc.lock().unwrap().sectors.clone();
        mmc.lock().unwrap().written_lbas.clear();
        let mark = mmc.lock().unwrap().shell_cmds.len();
        let s = run_boot_select(&mut adb, target, true).unwrap();
        assert!(s.dry_run && s.before == before && s.flipped == (target == BootTarget::Stock), "{target:?}: {s:?}");
        let guard = mmc.lock().unwrap();
        assert!(guard.written_lbas.is_empty() && guard.sectors == card, "{target:?}: zero sectors written");
        assert!(!guard.shell_cmds[mark..].iter().any(|c| c.contains("reboot")), "{target:?}: a dry run never reboots");
        assert!(guard.shell_cmds.last().is_some_and(|c| c.starts_with("rm -f ")), "{target:?}: temp files cleaned");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn boot_select_refuses_with_zero_writes() {
    let refuse = |tag: &str, edit: &dyn Fn(&mut VirtualMmc), target: BootTarget, want: &str| {
        let mut card = VirtualMmc::new_stock();
        edit(&mut card);
        let mmc = Arc::new(Mutex::new(card));
        let server = start_mock_scope(Arc::clone(&mmc));
        let mut adb = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
        for dry_run in [false, true] {
            let err = run_boot_select(&mut adb, target, dry_run).unwrap_err();
            assert!(err.to_string().contains(want), "{tag}: {err}");
        }
        let guard = mmc.lock().unwrap();
        assert!(guard.written_lbas.is_empty(), "{tag}: zero sectors written");
        assert!(!guard.written_lbas.iter().any(|&l| in_recovery_or_backup(l)));
        assert!(!guard.shell_cmds.iter().any(|c| c.contains("reboot")), "{tag}: no reboot after a refusal");
    };
    // The stock scope was never installed: its recovery is the stock one.
    refuse("not installed", &|_| {}, BootTarget::MakepadOs, "MakepadOS is not installed on this scope (recovery holds the stock recovery)");
    refuse("blank recovery", &|c| c.write_bytes(RECOVERY_LBA, &[0; 4 * SECTOR]), BootTarget::MakepadOs, "no Android boot image");
    refuse("backup not KRNL", &|c| c.sectors.get_mut(&BACKUP_LBA).unwrap()[0] = b'X', BootTarget::Stock, "expected KRNL");
    refuse("backup not KRNL", &|c| c.sectors.get_mut(&BACKUP_LBA).unwrap()[0] = b'X', BootTarget::MakepadOs, "expected KRNL");
    refuse("diverged boot", &|c| c.sectors.get_mut(&BOOT_LBA).unwrap()[100] ^= 0xFF, BootTarget::Stock, "dho900-img uninstall");
    refuse("foreign selector", &|c| c.sectors.get_mut(&BOOT_LBA).unwrap()[..4].copy_from_slice(b"ABCD"), BootTarget::Stock, "expected KRNL or MKPB");
    refuse("bad PARM", &|c| c.sectors.get_mut(&PARM_LBA).unwrap()[0] ^= 0xFF, BootTarget::Stock, "PARM");
}

mod pool {
    use super::*;
    use crate::{pkg_cli, store_img::{self, CacheSeed}};
    use dho900_pkg::{
        entries::{self, PoolArchive, RIGOL_TARGET},
        jit_cache::{V2Entry, V2Kind, V2Reader, V2Writer, V2_MIN_CHUNK},
        pkg::{self, names, Compression, Input},
    };
    use makepad_os_core::{
        jit_manifest::{overlay_hasher, pool_app_seal, pristine_pool_source_seal, PackIdentity, SourcePacks, PoolSealInputs,
            PoolTarget, ReleaseQualification, ReleaseSpec},
        mkpos_img::{inspect_cache_store, seed_pool_cache_store, PoolState},
        pool_wire::{
            frame::PackBuilder,
            index::{encode_index, AppEntry, Binding, FunctionEntry, Identity, Index, PackEntry, Page, Section},
            page::{encode_catalog, encode_page, page_head_len, seal_digest, PageEntry, PageKind, StoredSection},
            recipe::{AppRecipe, Ordinals},
            record::{BodyFeatureStamp, DiagTail, FnRecord, Record, StampedFnRecord, Table, ABI_A64_LSE},
            Digest32, FileId16, FrameLocator, FrontStatus, GenTuple, LaunchVerdict, LoweringMode, NeverCancel,
            PoolFeatureFlags, SectionEncoding, TierRank, TierVerdict, WireReader,
        },
        store::GitPackExtentHeader,
    };

    fn sha(bytes: &[u8]) -> Digest32 { Digest32(dho900_pkg::sha256(bytes)) }

    fn git(marker: u8) -> Vec<u8> {
        let h = GitPackExtentHeader::new([marker; 20], [marker + 1; 20], 0, 32, 1072, "refs/heads/work").unwrap();
        let mut bytes = vec![0; h.total_len().unwrap() as usize];
        h.encode(&mut bytes).unwrap();
        let pack = &mut bytes[h.pack_offset as usize..][..32];
        pack[0] = marker;
        let sum = crate::sha1::sha1(&pack[..12]);
        pack[12..].copy_from_slice(&sum);
        let idx = &mut bytes[h.idx_offset as usize..];
        idx[1032..1052].copy_from_slice(&sum);
        let sum = crate::sha1::sha1(&idx[..1052]);
        idx[1052..].copy_from_slice(&sum);
        bytes
    }

    fn elf() -> Vec<u8> { entries::test_elf(b"resident") }

    fn bundle() -> Vec<u8> {
        store_img::encode_std_bundle(&[("lib.rs".into(), b"std".to_vec())]).unwrap()
    }

    // One shared O3 implementation, with independent app seals and observations.
    fn archive(target: PoolTarget, observations: usize) -> (Vec<u8>, Vec<u8>) {
        archive_with_body(target, observations, target, false)
    }

    fn image_id(digest: Digest32) -> FileId16 {
        let id = sha(&[b"MKPIDXID".as_slice(), &digest.0].concat());
        FileId16(id.0[..FileId16::LEN].try_into().unwrap())
    }

    // Repack the observed selections as one independent image per app. Each
    // has one local slot, and both reference the same physical pack.
    fn image_catalog(index: &Index<'_>, generation: u64) -> (Vec<u8>, Vec<(V2Entry, Vec<u8>)>) {
        let (mut rows, mut refs, mut images) = (Vec::new(), Vec::new(), Vec::new());
        for row in index.bytes(Section::Apps).chunks_exact(AppEntry::LEN) {
            let app = AppEntry::decode(&mut WireReader::new(row)).unwrap();
            let recipe = index.recipe(&app).unwrap();
            let (mut apps, mut bindings, mut recipes) = (Vec::new(), Vec::new(), Vec::new());
            AppEntry { first_binding: 0, recipe_off: 0, ..app }.encode(&mut apps).unwrap();
            index.binding(&app, 0).unwrap().encode(&mut bindings).unwrap();
            recipe.encode(&mut recipes).unwrap();
            let sections: [(Section, &[u8]); 7] = [
                (Section::Packs, index.bytes(Section::Packs)), (Section::Functions, index.bytes(Section::Functions)),
                (Section::Bindings, &bindings), (Section::Symbols, &[0; 8]), (Section::Identities, index.bytes(Section::Identities)),
                (Section::Apps, &apps), (Section::Recipes, &recipes),
            ];
            let sections = sections.map(|(section, bytes)| StoredSection { section, bytes, encoding: SectionEncoding::Raw, raw_len: bytes.len() as u64 });
            let mut bytes = Vec::new();
            encode_page(1, &sections, &sha, &mut bytes).unwrap();
            let sha256 = sha(&bytes);
            let file = image_id(sha256);
            let len = bytes.len() as u64;
            PageEntry { key: app.key, kind: PageKind::Image, seal: seal_digest(&recipe.seal, &sha).unwrap(),
                written: 1, file, file_len: len, head_sha256: sha(&bytes[..page_head_len(&bytes).unwrap()]),
                first_ref: images.len() as u64, ref_count: 1 }.encode(&mut rows).unwrap();
            refs.extend(0u32.to_le_bytes());
            images.push((V2Entry { kind: V2Kind::Page, id: file, len, sha256 }, bytes));
        }
        let mut root = Vec::new();
        encode_catalog(generation, index.bytes(Section::Packs), &rows, &refs, &mut root).unwrap();
        (root, images)
    }

    fn archive_with_body(target: PoolTarget, observations: usize, code: PoolTarget, paged: bool) -> (Vec<u8>, Vec<u8>) {
        let cpu = |t| if t == PoolTarget::Aarch64LinuxLse { ABI_A64_LSE } else { 0 };
        let d = sha(b"family");
        let verdict = TierVerdict { rank: TierRank::O3Baseline, mode: LoweringMode::Normal, verified: true,
            provisional: false, counting_eligible: true, capped: false, profile_present: false, profile_gen: 0 };
        let mut body = FnRecord { object_id: d, fn_code_key: d, cert_digest: d, verdict, target_arch: code.arch(),
            abi_flags: cpu(code), code_align: 4, frame_size: 0, entry_off: 0, text_len: 4, code: &[0; 4],
            syms: Table::new(&[]), relocs: Table::new(&[]), unwind: &[], part: None, diag: DiagTail::EMPTY };
        let mut builder = PackBuilder::new(if paged { 64 } else { 4096 }).unwrap();
        let record = if paged {
            let stamp = BodyFeatureStamp { ir_feature_mask: BodyFeatureStamp::CORE_ABI, feature_epoch: d, core_abi: 1 };
            body.object_id = StampedFnRecord { body, stamp }.digest(&sha).unwrap();
            builder.push_stamped(&StampedFnRecord { body, stamp }).unwrap()
        } else {
            body.object_id = body.digest(&sha).unwrap();
            builder.push(&Record::Fn(body)).unwrap()
        };
        let pack = builder.finish(&sha).unwrap();
        let pack_id = FileId16([7; 16]);
        let mut packs = Vec::new();
        PackEntry { pack_id, file_len: pack.len() as u64, sha256: sha(&pack), pack_flags: 0 }.encode(&mut packs).unwrap();
        let f = FunctionEntry { fn_code_key: d, cert_digest: d, object_id: body.object_id, dep_summary_digest: d,
            locator: FrameLocator { pack_id, frame_id: 0, raw_offset: 0, raw_len: record.len }, cert_locator: None, verdict };
        let (mut functions, mut ids) = (Vec::new(), Vec::new());
        f.encode(&mut functions).unwrap();
        Identity { namespace: d, tag: 1, payload: b"entry" }.encode(&mut ids).unwrap();
        let std = dho900_pkg::hex(&sha(b"relax-std-tree-v1\0\x06\0\0\0\0\0\0\0lib.rs\x03\0\0\0\0\0\0\0std").0);
        let input = PoolSealInputs { app: "wm", target, profile: "release", cpu_features: cpu(target),
            packs: SourcePacks { base: PackIdentity::from_bytes(&git(1)).unwrap(),
                commercial: (target == RIGOL_TARGET).then(|| PackIdentity::from_bytes(&git(3)).unwrap()), apps: None }, std_digest: &std,
            cfgs: &[], binary: makepad_os_core::lz4_boot::elf_merkle_sha256(&elf()),
            codegen_id: [5; 16], front_id: [6; 16], codegen_opts_hash: 1, host_abi: [7; 32],
            overlay_diff_sha256: overlay_hasher().finalize() };
        let source = pristine_pool_source_seal(&input).unwrap();
        let mut inputs = vec![input];
        if target == RIGOL_TARGET { inputs.push(PoolSealInputs { app: "dso", ..input }); }
        inputs.sort_by_key(|i| pool_app_seal(i, &source).unwrap().key);
        let (mut apps, mut recipes, mut bindings, mut symbols) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let empty = Ordinals::new(&[]);
        for (i, input) in inputs.iter().enumerate() {
            let seal = pool_app_seal(input, &source).unwrap();
            let off = recipes.len() as u64;
            AppRecipe { seal, entry: 0, main: 0, lang_item: None, startup: Ordinals::new(&[0]), cold: empty,
                data: empty, statics: empty, vtables: empty, ctors: empty, order: empty }.encode(&mut recipes).unwrap();
            AppEntry { key: seal.key, first_binding: i as u64, binding_count: 1, recipe_off: off,
                recipe_len: recipes.len() as u64 - off }.encode(&mut apps).unwrap();
            Binding { symbol: sha(&ids), identity_off: 0, identity_len: ids.len() as u64, fn_code_key: d,
                mode: LoweringMode::Normal, selected: Some(f.selection()) }.encode(&mut bindings).unwrap();
            symbols.extend(0u64.to_le_bytes());
        }
        let pages = [(Section::Packs, packs), (Section::Functions, functions), (Section::Bindings, bindings),
            (Section::Symbols, symbols), (Section::Identities, ids), (Section::Apps, apps), (Section::Recipes, recipes)];
        let pages = pages.each_ref().map(|(section, bytes)| Page { section: *section, bytes });
        let mut root = Vec::new();
        encode_index(42, PoolFeatureFlags::NONE, PoolFeatureFlags::NONE, &pages, &mut root, &NeverCancel).unwrap();
        let tuple = GenTuple { generation: 42, index_id: FileId16([9; 16]), root_len: root.len() as u64, root_sha256: sha(&root) };
        let index = Index::decode(&root, tuple, &NeverCancel).unwrap();
        let hit = LaunchVerdict { version: LaunchVerdict::VERSION, generation: 42, required: 1, linked: 1, miss: None,
            missing: 0, compiled: 0, demand: 0, urgent: 0, front: FrontStatus::Ready, first_present_us: Some(0), elapsed_us: 0 };
        let mut meta = Vec::new();
        for input in inputs.iter().take(observations) {
            let spec = ReleaseSpec { app: input.app, target };
            ReleaseQualification::qualify(&spec, input, &source, &index, tuple, &hit, &NeverCancel).unwrap().encode(&mut meta).unwrap();
        }
        let (root, tuple, images) = if paged {
            let (catalog, pages) = image_catalog(&index, tuple.generation);
            let root_sha256 = sha(&catalog);
            let tuple = GenTuple { index_id: image_id(root_sha256), root_len: catalog.len() as u64, root_sha256, ..tuple };
            (catalog, tuple, pages)
        } else { (root, tuple, Vec::new()) };
        let mut entries = vec![V2Entry { kind: V2Kind::Index, id: tuple.index_id, len: tuple.root_len, sha256: tuple.root_sha256 },
            V2Entry { kind: V2Kind::Pack, id: pack_id, len: pack.len() as u64, sha256: sha(&pack) }];
        entries.extend(images.iter().map(|(entry, _)| *entry));
        if !meta.is_empty() {
            entries.push(V2Entry { kind: V2Kind::Meta, id: FileId16::ZERO, len: meta.len() as u64, sha256: sha(&meta) });
        }
        let mut writer = V2Writer::new(Vec::new(), V2_MIN_CHUNK, tuple, entries).unwrap();
        for bytes in [&root, &pack].into_iter().chain(images.iter().map(|(_, bytes)| bytes)).chain([&meta]).filter(|b| !b.is_empty()) {
            writer.write(bytes).unwrap();
            writer.end_entry().unwrap();
        }
        (writer.finish().unwrap(), meta)
    }

    #[test]
    fn split_function_and_paged_payload_match_the_cold_store() {
        for paged in [false, true] {
            let bytes = archive_with_body(RIGOL_TARGET, 2, RIGOL_TARGET, paged).0;
            let pool = PoolArchive::open(&bytes[..], true).unwrap();
            let mut image = vec![0; 64 * STORE_BLOCK_SIZE];
            seed_pool_cache_store(&mut image, pool.bytes(), RIGOL_TARGET).unwrap();
            let mut ws = vec![0; workspace_len(64)];
            let mut store = Store::mount(image.as_mut_slice(), &mut ws).unwrap();
            assert_eq!(store.kv_count(), if paged { 5 } else { 3 }, "selector, root, one shared pack and optional app pages");
            let mut blocks = 0u64;
            store.for_each_kv(b"/cache/code/", |rec| blocks += u64::from(rec.block_count)).unwrap();
            assert_eq!(pool.payload_blocks(), blocks);
        }
        let lse = archive_with_body(RIGOL_TARGET, 2, PoolTarget::Aarch64LinuxLse, true).0;
        assert!(PoolArchive::open(lse, true).unwrap_err().contains("LL/SC function record"));
    }

    #[test]
    fn seeded_store_matches_core_and_exports_only_the_pinned_root() {
        let (bytes, _) = archive(RIGOL_TARGET, 2);
        let seed = CacheSeed::decode(bytes.clone(), true).unwrap();
        let mut reference = vec![0; 64 * STORE_BLOCK_SIZE];
        let selected = seed_pool_cache_store(&mut reference, &bytes[..], RIGOL_TARGET).unwrap();
        let (mut image, summary) = store_img::build_seeded(64, &[], &[], &[], None, None, Some(&seed)).unwrap();
        assert_eq!(summary.cache_keys, 3);
        let mut ws = vec![0; workspace_len(64)];
        let mut store = Store::mount(image.as_mut_slice(), &mut ws).unwrap();
        for app in ["dso", "wm"] {
            let state = inspect_cache_store(&mut store, RIGOL_TARGET.tag(), app).unwrap();
            assert!(state.legacy.is_none());
            let PoolState::Warm { current, previous: None } = state.pool else { panic!("missing pool") };
            assert_eq!(current.tuple, selected.current);
            assert_eq!((current.tuple.generation, current.apps, current.packs), (1, 2, 1));
            assert!(current.app.unwrap().o3.complete());
        }
        store.put_kv(b"/cache/code/packs/11111111111111111111111111111111.pack", b"unreachable").unwrap();
        let path = temp_dir("pool-store");
        fs::write(&path, image).unwrap();
        let held = fs::File::open(&path).unwrap();
        held.try_lock().unwrap();
        assert!(store_img::export_pool(&path, &[], None).is_err());
        drop(held);
        let export = store_img::export_pool(&path, &[], None).unwrap();
        let reader = V2Reader::open(export.bytes()).unwrap();
        assert_eq!(reader.head().root, selected.current);
        assert_eq!(reader.entries().len(), 2);
        assert!(store_img::export_warm_cache(&path).is_err());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_wrong_partition_damage_missing_qualification_and_store_overflow() {
        for target in [PoolTarget::Aarch64LinuxLse, PoolTarget::X86_64Linux] {
            let bytes = archive(target, 1).0;
            assert!(entries::check_entry(names::JIT_CACHE, &bytes).is_err());
            assert!(CacheSeed::decode(bytes, false).is_err());
            let mislabeled = archive_with_body(RIGOL_TARGET, 2, target, false).0;
            assert!(PoolArchive::open(mislabeled, true).unwrap_err().contains("LL/SC function record"));
        }
        for paged in [false, true] {
            for count in [0, 1] {
                let bytes = archive_with_body(RIGOL_TARGET, count, RIGOL_TARGET, paged).0;
                PoolArchive::open(bytes.clone(), false).unwrap();
                assert!(PoolArchive::open(bytes, true).unwrap_err().contains("MKPREL02"));
            }
        }
        let (mut bytes, _) = archive(RIGOL_TARGET, 2);
        let seed = CacheSeed::decode(bytes.clone(), true).unwrap();
        assert!(CacheSeed::decode(bytes[..bytes.len() - 1].to_vec(), false).is_err());
        let at = bytes.len() - 50;
        bytes[at] ^= 1;
        assert!(CacheSeed::decode(bytes, false).is_err());
        let extra = [("/other".into(), vec![1; 9 * STORE_BLOCK_SIZE])];
        store_img::build_with_kv(16, &[], &[], &extra).unwrap();
        let err = store_img::build_seeded(16, &[], &[], &extra, None, None, Some(&seed)).unwrap_err();
        assert!(err.contains("seed MKPJCP02"), "{err}");
        let path = temp_dir("pool-capacity");
        store_img::write_seeded(&path, 64, &[], &[], &extra, None, None, &seed).unwrap();
        let before = fs::read(&path).unwrap();
        assert!(store_img::write_seeded(&path, 16, &[], &[], &extra, None, None, &seed).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_file(path).unwrap();
        assert!(store_img::build_seeded(u64::MAX, &[], &[], &[], None, None, Some(&seed)).is_err());
        let extra = [("/cache/code/selector.bin".into(), vec![0; 192])];
        assert!(store_img::build_seeded(64, &[], &[], &extra, None, None, Some(&seed)).is_err());
    }

    #[test]
    fn qualification_is_bound_to_the_actual_package_inputs() {
        let pool = PoolArchive::open(archive(RIGOL_TARGET, 2).0, true).unwrap();
        let jit = entries::test_mkplz4(&elf());
        let commercial = git(3);
        store_img::check_pool_inputs(&pool, &jit, &bundle(), &git(1), Some(&commercial)).unwrap();
        let other = entries::test_mkplz4(&entries::test_elf(b"another host"));
        assert!(store_img::check_pool_inputs(&pool, &other, &bundle(), &git(1), Some(&commercial)).is_err());
        let std = store_img::encode_std_bundle(&[("lib.rs".into(), b"changed".to_vec())]).unwrap();
        assert!(store_img::check_pool_inputs(&pool, &jit, &std, &git(1), Some(&commercial)).is_err());
        assert!(store_img::check_pool_inputs(&pool, &jit, &bundle(), &git(1), None).is_err());
        assert!(store_img::check_pool_inputs(&pool, &jit, &bundle(), &git(2), Some(&commercial)).is_err());
        let mut base = git(1);
        let h = GitPackExtentHeader::decode(&base, base.len() as u64).unwrap();
        base[h.pack_offset as usize] ^= 1;
        assert!(store_img::check_pool_inputs(&pool, &jit, &bundle(), &base, Some(&commercial)).is_err());
    }

    #[test]
    fn put_cache_refuses_a_pool_sealed_to_another_boot_set() {
        let dir = temp_dir("boot-set");
        fs::create_dir(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
        let mut packed = crate::lz4_pack::compress_arm64_jit_verified(&elf()).unwrap();
        fs::write(path("paged"), &packed).unwrap();
        let leaf = makepad_os_core::lz4_boot::MKPLZ4_HEADER_LEN + makepad_os_core::lz4_boot::MKPLZ4_BLOCK_ENTRY_LEN;
        packed[leaf] ^= 1;
        for (name, data) in [("cache", archive(RIGOL_TARGET, 2).0), ("elf", elf()), ("lz4", entries::test_mkplz4(&elf())),
            ("tampered", packed),
            ("other", entries::test_elf(b"another host")), ("std", bundle()), ("base", git(1)), ("commercial", git(3))] {
            fs::write(path(name), data).unwrap();
        }
        let boot_set = |jit: &str, commercial: bool| {
            let mut words = vec!["--jit-elf".to_string(), path(jit), "--std-bundle".into(), path("std"), "--git-pack".into(), path("base")];
            if commercial { words.extend(["--commercial-pack".into(), path("commercial")]); }
            crate::ota::check_boot_set(&path("cache"), &words.iter().map(String::as_str).collect::<Vec<_>>())
        };
        boot_set("elf", true).unwrap();
        boot_set("lz4", true).unwrap();
        let checked = boot_set("paged", true).unwrap();
        assert!(boot_set("tampered", true).unwrap_err().contains("BlockSha256Mismatch"));
        assert!(boot_set("other", true).unwrap_err().contains("rerun jit-prewarm"));
        assert!(boot_set("elf", false).is_err());
        let (cache, key) = (path("cache"), "0c".repeat(32));
        let put = |tail: &[&str]| {
            let args = [&["put-cache", "192.0.2.1", &cache, "--key", &key][..], tail].concat();
            crate::ota::run(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &mut Vec::new())
        };
        assert!(put(&[]).unwrap_err().contains("requires the boot set"));
        assert!(put(&["--jit-elf", &path("other"), "--std-bundle", &path("std"), "--git-pack", &path("base"),
            "--commercial-pack", &path("commercial")]).unwrap_err().contains("rerun jit-prewarm"));
        let original = fs::read(&cache).unwrap();
        fs::write(&cache, b"replaced after verification").unwrap();
        assert_eq!(checked.bytes(), original);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn signed_pool_round_trip_through_usb_and_reference_export() {
        for paged in [false, true] { signed_round_trip(paged); }
    }

    fn signed_round_trip(paged: bool) {
        let dir = temp_dir("signed-pool");
        fs::create_dir(&dir).unwrap();
        let path = |name| dir.join(name).to_str().unwrap().to_string();
        let run = |cmd: fn(&[String], &mut Vec<u8>) -> crate::Result<()>, args: &[&str]| {
            cmd(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &mut Vec::new())
        };
        let (bytes, receipts) = archive_with_body(RIGOL_TARGET, 2, RIGOL_TARGET, paged);
        for (name, data) in [("jit", elf()), ("std", bundle()), ("base", git(1)), ("commercial", git(3)),
            ("cache", bytes.clone()), ("receipts", receipts)] {
            fs::write(path(name), data).unwrap();
        }
        run(pkg_cli::keygen, &["--out-secret", &path("key"), "--out-public", &path("pub")]).unwrap();
        let pack = |extra: &[&str]| {
            let args = ["--out", &path("pkg"), "--sign-key", &path("key"), "--version", "1",
                "--jit-elf", &path("jit"), "--std-bundle", &path("std"), "--git-pack", &path("base"),
                "--commercial-pack", &path("commercial"), "--strict"];
            run(pkg_cli::pack, &[&args[..], extra].concat())
        };
        pack(&["--jit-cache", &path("cache")]).unwrap();
        let public = dho900_pkg::load_key32(&path("pub"), "key").unwrap();
        let signed = fs::read(path("pkg")).unwrap();
        let verified = pkg::verify(&signed, &public).unwrap();
        assert_eq!(verified.entry(names::JIT_CACHE).unwrap(), bytes);
        let install = || run(pkg_cli::install_pkg, &["--pkg", &path("pkg"), "--pubkey", &path("pub"),
            "--usb-out", &path("usb"), "--size-mib", "512", "--strict"]);
        install().unwrap();
        let usb = PathBuf::from(path("usb"));
        let v = pkg::verify_file(Path::new(&path("pkg")), &public).unwrap();
        let mut small = pkg_cli::usb_inputs(&v, 4, None).unwrap();
        small.disk_len().unwrap();
        small.kernel = Some(vec![0; 4 << 20]);
        assert!(small.disk_len().unwrap_err().contains("capacity"));
        small.kernel = None;
        small.jit_elf.resize(4 << 20, 0);
        assert!(small.disk_len().unwrap_err().contains("capacity"));
        let seed = InternalStoreSeed::new(pkg_cli::usb_inputs(&v, 1024, None).unwrap()).unwrap();
        assert!(seed.manifest().contains("MKPJIT02"));
        let mut ws = vec![0; workspace_len(1024 * 256)];
        let mut store = Store::mount(seed.disk, &mut ws).unwrap();
        assert!(matches!(inspect_cache_store(&mut store, RIGOL_TARGET.tag(), "dso").unwrap().pool, PoolState::Warm { .. }));
        run(pkg_cli::export_jit_cache, &["--store", &path("usb"), "--out", &path("export"), "--pool-v2",
            "--qualification", &path("receipts")]).unwrap();
        let exported = PoolArchive::open(fs::read(path("export")).unwrap(), true).unwrap();
        let pages = |archive: &[u8]| V2Reader::open(archive).unwrap().entries().iter()
            .filter(|entry| entry.kind == V2Kind::Page).copied().collect::<Vec<_>>();
        let expected = pages(&bytes);
        assert_eq!(expected.len(), if paged { 2 } else { 0 });
        assert_eq!(pages(exported.bytes()), expected, "export preserves both normalized image pages");
        assert!(pack(&["--warm-store", &path("usb")]).is_err());
        pack(&["--warm-store", &path("usb"), "--qualification", &path("receipts")]).unwrap();
        run(pkg_cli::verify_pkg, &[&path("pkg"), "--pubkey", &path("pub"), "--strict"]).unwrap();

        let mut tampered = signed.clone();
        let signature = pkg::split(&signed).unwrap().signed.len();
        tampered[signature] ^= 1;
        fs::write(path("pkg"), tampered).unwrap();
        assert!(install().unwrap_err().contains("signature"));
        let secret = dho900_pkg::load_key32(&path("key"), "key").unwrap();
        let key = dho900_pkg::ed25519::SigningKey::from_seed(&secret);
        let release = pkg::Release { version: "2".into(), created_unix: 1, min_recovery_version: "1".into(), release_notes: String::new() };
        let mut inputs: Vec<Input> = verified.manifest().entries.iter().map(|e| Input {
            name: e.name.clone(), compression: e.compression, data: verified.entry(&e.name).unwrap().to_vec(),
        }).collect();
        let cache = inputs.iter().position(|i| i.name == names::JIT_CACHE).unwrap();
        assert_eq!(inputs[cache].compression, Compression::None);
        inputs[cache].data = archive_with_body(RIGOL_TARGET, 0, RIGOL_TARGET, paged).0;
        fs::write(path("pkg"), pkg::pack(&release, &inputs, &key).unwrap()).unwrap();
        run(pkg_cli::verify_pkg, &[&path("pkg"), "--pubkey", &path("pub")]).unwrap();
        assert!(run(pkg_cli::verify_pkg, &[&path("pkg"), "--pubkey", &path("pub"), "--strict"]).is_err());
        assert!(install().unwrap_err().contains("MKPREL02"));
        inputs[cache].data = archive(PoolTarget::X86_64Linux, 1).0;
        fs::write(path("pkg"), pkg::pack(&release, &inputs, &key).unwrap()).unwrap();
        assert!(install().unwrap_err().contains("MKPJCP02"));
        assert!(run(pkg_cli::verify_pkg, &[&path("pkg"), "--pubkey", &path("pub")]).is_err());
        assert!(store_img::export_pool(&usb, &[], None).is_ok(), "failed installs preserve the prior USB image");
        fs::remove_dir_all(dir).unwrap();
    }
}
