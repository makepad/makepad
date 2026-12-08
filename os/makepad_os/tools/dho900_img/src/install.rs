//! Fail-closed Zero-OOS `backup`, `install`, and `uninstall` transactions over ADB-over-TCP.
//!
//! Transaction ordering (Plan §4.3):
//! 1. Validate `recovery.img` locally before touching the device.
//! 2. Verify root ADB (`id -u == 0`), read `parameter` (8 KiB), verify `ParmTable::verify_dho900()`
//!    and `verify_dho900_for_boot_control()`.
//! 3. Back up `idb`, `parameter`, `uboot`, `trust`, `boot`, `recovery`, `backup[0..32 MiB]`,
//!    `misc` (plus optional `rigol`) with remote-vs-local SHA-256 parity and `manifest.sha256`.
//! 4. Hard Safety Interlock: verify `backup[0..4] == b"KRNL"`, payload size >= 0x1000, and
//!    `boot[4..] == backup[4..]` (allowing `boot[0..4]` to be `KRNL` or `MKPB`). Refuse with zero
//!    writes if violated!
//! 5. Flash `recovery` at LBA 188,416 (`conv=fsync`) and verify readback SHA-256 byte-for-byte.
//! 6. Initialize clean A/B `BootStrikeRecord` in `misc` sectors 128 & 136 and verify CRC-32.
//! 7. Optionally pre-allocate & format `/data/makepad_store.img` (`--internal-store-mib >= 1024`).
//! 8. Final atomic 4-byte flip of `boot` sector 0 (`KRNL` -> `MKPB`) with 512 B readback verify.

use crate::adb_tcp::{AdbClient, AdbError};
use crate::{bootimg, lz4_pack::sha256_hex};
use makepad_os_core::hal::HalError;
use makepad_os_core::store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE};
use makepad_os_rk3399_soc::{
    boot_control::{
        self, BootReason, BootStrikeRecord, KRNL_MAGIC, MISC_STRIKE_SLOT_A_REL_SECTOR,
        MISC_STRIKE_SLOT_B_REL_SECTOR, MKPB_MAGIC,
    },
    dwmmc::{dho900_card::*, ParmTable, SECTOR},
};
use std::{
    collections::BTreeMap,
    fmt,
    fs,
    path::{Path, PathBuf},
};

const IDB_LBA: u64 = 64;
const IDB_SECTORS: u64 = 7104; // 64..7168 (3.5 MiB)
const UBOOT_LBA: u64 = 16_384;
const UBOOT_SECTORS: u64 = 0x2000;
const TRUST_LBA: u64 = 24_576;
const TRUST_SECTORS: u64 = 0x2000;
const RIGOL_SECTORS: u64 = 0xFA000; // 500 MiB

const MMC_DEV: &str = "/dev/block/mmcblk0";
const TMP_PREFIX: &str = "/data/local/tmp/.mkp_";
const TMP_PULL: &str = "/data/local/tmp/.mkp_pull.bin";
const TMP_REC: &str = "/data/local/tmp/.mkp_recovery.img";
const TMP_VERIFY: &str = "/data/local/tmp/.mkp_verify.bin";
const TMP_SEC: &str = "/data/local/tmp/.mkp_sec.bin";
const TMP_STORE_HDR: &str = "/data/local/tmp/.mkp_store_blk.bin";
const INTERNAL_STORE_PATH: &str = "/data/makepad_store.img";
const FILE_MODE_600: u32 = 0o100600;

#[derive(Clone, Debug)]
pub struct InstallPlan {
    pub recovery_img: Vec<u8>,
    pub backup_dir: PathBuf,
    pub max_strikes: u8,
    pub internal_store_mib: u32,
    pub dry_run: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallSummary {
    pub backup_dir: PathBuf,
    pub recovery_sha256: String,
    pub boot_flipped: bool,
    pub internal_store_mib: u32,
    pub dry_run: bool,
}

#[derive(Debug)]
pub enum InstallError {
    Adb(AdbError),
    Io(String),
    InvalidParm(String),
    InvalidBackupPartition(String),
    InvalidRecoveryImage(String),
    Sha256Mismatch { what: String, expected: String, actual: String },
    VerifyFailed(String),
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Adb(e) => write!(f, "{e}"),
            Self::Io(s) => write!(f, "I/O error: {s}"),
            Self::InvalidParm(s) => write!(f, "invalid PARM partition table: {s}"),
            Self::InvalidBackupPartition(s) => write!(f, "safety interlock refused write: {s}"),
            Self::InvalidRecoveryImage(s) => write!(f, "invalid recovery image: {s}"),
            Self::Sha256Mismatch { what, expected, actual } => {
                write!(f, "SHA-256 mismatch for {what}: expected {expected}, got {actual}")
            }
            Self::VerifyFailed(s) => write!(f, "readback verification failed: {s}"),
        }
    }
}

impl std::error::Error for InstallError {}

impl From<AdbError> for InstallError {
    fn from(e: AdbError) -> Self {
        Self::Adb(e)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct BackupGeometry {
    pub idb_sectors: u64,
    pub uboot_sectors: u64,
    pub trust_sectors: u64,
    pub boot_sectors: u64,
    pub recovery_sectors: u64,
    pub backup_sectors: u64,
    pub misc_sectors: u64,
    pub rigol_sectors: u64,
}

impl Default for BackupGeometry {
    fn default() -> Self {
        Self {
            idb_sectors: IDB_SECTORS,
            uboot_sectors: UBOOT_SECTORS,
            trust_sectors: TRUST_SECTORS,
            boot_sectors: BOOT_SECTORS,
            recovery_sectors: RECOVERY_SECTORS,
            backup_sectors: BOOT_SECTORS, // backup[0..32 MiB]
            misc_sectors: MISC_SECTORS,
            rigol_sectors: RIGOL_SECTORS,
        }
    }
}

fn parse_sha256_output(output: &str) -> Option<String> {
    let token = output.split_whitespace().next()?;
    if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(token.to_ascii_lowercase())
    } else {
        None
    }
}

fn remote_sha256(adb: &mut AdbClient, remote_path: &str) -> core::result::Result<String, InstallError> {
    let cmd = format!("sha256sum {remote_path} 2>/dev/null || toybox sha256sum {remote_path} 2>/dev/null");
    let out = adb.shell(&cmd)?;
    parse_sha256_output(&out).ok_or_else(|| {
        InstallError::VerifyFailed(format!("failed to parse remote sha256sum for {remote_path}: {:?}", out.trim()))
    })
}

fn cleanup_remote_tmp(adb: &mut AdbClient) {
    let _ = adb.shell(&format!("rm -f {TMP_PREFIX}*"));
}

fn pull_sectors_verified(
    adb: &mut AdbClient,
    label: &str,
    lba: u64,
    sectors: u64,
) -> core::result::Result<(Vec<u8>, String), InstallError> {
    let cmd = format!("dd if={MMC_DEV} of={TMP_PULL} bs=512 skip={lba} count={sectors} 2>/dev/null");
    let _ = adb.shell(&cmd)?;
    let remote_digest = remote_sha256(adb, TMP_PULL)?;
    let bytes = adb.sync_recv(TMP_PULL)?;
    let expected_len = (sectors as usize)
        .checked_mul(SECTOR)
        .ok_or_else(|| InstallError::VerifyFailed(format!("{label}: sector count overflow")))?;
    if bytes.len() != expected_len {
        return Err(InstallError::VerifyFailed(format!(
            "{label}: expected {expected_len} bytes, pulled {}",
            bytes.len()
        )));
    }
    let local_digest = sha256_hex(&bytes);
    if local_digest != remote_digest {
        return Err(InstallError::Sha256Mismatch {
            what: label.to_owned(),
            expected: remote_digest,
            actual: local_digest,
        });
    }
    Ok((bytes, local_digest))
}

fn push_sectors_verified(
    adb: &mut AdbClient,
    label: &str,
    lba: u64,
    data: &[u8],
) -> core::result::Result<String, InstallError> {
    if data.is_empty() || data.len() % SECTOR != 0 {
        return Err(InstallError::VerifyFailed(format!(
            "{label}: write length {} is not a positive multiple of {SECTOR}",
            data.len()
        )));
    }
    let sectors = (data.len() / SECTOR) as u64;
    let local_digest = sha256_hex(data);
    adb.sync_send(data, TMP_REC, FILE_MODE_600)?;
    let uploaded_digest = remote_sha256(adb, TMP_REC)?;
    if uploaded_digest != local_digest {
        return Err(InstallError::Sha256Mismatch {
            what: format!("{label} upload"),
            expected: local_digest,
            actual: uploaded_digest,
        });
    }
    let write_cmd = format!("dd if={TMP_REC} of={MMC_DEV} bs=512 seek={lba} count={sectors} conv=fsync 2>/dev/null");
    let _ = adb.shell(&write_cmd)?;
    let read_cmd = format!("dd if={MMC_DEV} of={TMP_VERIFY} bs=512 skip={lba} count={sectors} 2>/dev/null");
    let _ = adb.shell(&read_cmd)?;
    let verify_digest = remote_sha256(adb, TMP_VERIFY)?;
    if verify_digest != local_digest {
        return Err(InstallError::Sha256Mismatch {
            what: format!("{label} readback"),
            expected: local_digest,
            actual: verify_digest,
        });
    }
    Ok(local_digest)
}

fn write_single_sector_verified(
    adb: &mut AdbClient,
    label: &str,
    lba: u64,
    sector: &[u8; SECTOR],
) -> core::result::Result<(), InstallError> {
    adb.sync_send(sector, TMP_SEC, FILE_MODE_600)?;
    let _ = adb.shell(&format!("dd if={TMP_SEC} of={MMC_DEV} bs=512 seek={lba} count=1 conv=fsync 2>/dev/null"))?;
    let (readback, _) = pull_sectors_verified(adb, label, lba, 1)?;
    if readback.as_slice() != sector {
        return Err(InstallError::VerifyFailed(format!(
            "{label} at LBA {lba} did not match after write"
        )));
    }
    Ok(())
}

fn read_and_verify_parm(adb: &mut AdbClient) -> core::result::Result<(Vec<u8>, String, ParmTable), InstallError> {
    let (parm_bytes, parm_sha) = pull_sectors_verified(adb, "parameter.bin", PARM_LBA, PARM_READ_SECTORS as u64)?;
    let table = ParmTable::parse(&parm_bytes, PARM_LBA)
        .map_err(|e| InstallError::InvalidParm(format!("PARM parse failed: {e:?}")))?;
    table
        .verify_dho900()
        .map_err(|e| InstallError::InvalidParm(format!("DHO900 layout mismatch: {e:?}")))?;
    boot_control::verify_dho900_for_boot_control(&table)
        .map_err(|e| InstallError::InvalidParm(format!("boot_control layout mismatch: {e:?}")))?;
    Ok((parm_bytes, parm_sha, table))
}

fn verify_backup_interlock(boot: &[u8], backup_boot: &[u8]) -> core::result::Result<(), InstallError> {
    if backup_boot.len() < SECTOR || boot.len() < SECTOR || boot.len() != backup_boot.len() {
        return Err(InstallError::InvalidBackupPartition(
            "boot and backup images have mismatched or truncated lengths".into(),
        ));
    }
    if backup_boot[..4] != KRNL_MAGIC {
        return Err(InstallError::InvalidBackupPartition(format!(
            "backup[0..4] is {:02x?}, expected KRNL",
            &backup_boot[..4]
        )));
    }
    let payload_size = u32::from_le_bytes(backup_boot[4..8].try_into().unwrap());
    if payload_size < 0x1000 {
        return Err(InstallError::InvalidBackupPartition(format!(
            "backup KRNL payload size {payload_size:#x} is implausibly small"
        )));
    }
    if boot[..4] != KRNL_MAGIC && boot[..4] != MKPB_MAGIC {
        return Err(InstallError::InvalidBackupPartition(format!(
            "boot[0..4] is {:02x?}, expected KRNL or MKPB",
            &boot[..4]
        )));
    }
    if boot[4..] != backup_boot[4..] {
        return Err(InstallError::InvalidBackupPartition(
            "boot[4..] diverges from backup[4..]; refusing to modify boot selector".into(),
        ));
    }
    Ok(())
}

/// Sparse 4 KiB block device used to format an initial empty `MKPSTR01` store for large
/// `/data/makepad_store.img` files without allocating the full multi-GiB image in host RAM.
struct SparseStoreDisk {
    blocks: u64,
    written: BTreeMap<u64, Vec<u8>>,
}

impl SparseStoreDisk {
    fn new(blocks: u64) -> Self {
        Self { blocks, written: BTreeMap::new() }
    }
}

impl BlockDevice for SparseStoreDisk {
    fn block_count(&self) -> u64 {
        self.blocks
    }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> core::result::Result<(), HalError> {
        if buf.len() % STORE_BLOCK_SIZE != 0 {
            return Err(HalError::InvalidArg);
        }
        let count = (buf.len() / STORE_BLOCK_SIZE) as u64;
        if start.checked_add(count).is_none_or(|e| e > self.blocks) {
            return Err(HalError::InvalidArg);
        }
        for i in 0..count {
            let dst = &mut buf[i as usize * STORE_BLOCK_SIZE..(i as usize + 1) * STORE_BLOCK_SIZE];
            if let Some(block) = self.written.get(&(start + i)) {
                dst.copy_from_slice(block);
            } else {
                dst.fill(0);
            }
        }
        Ok(())
    }
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> core::result::Result<(), HalError> {
        if buf.len() % STORE_BLOCK_SIZE != 0 {
            return Err(HalError::InvalidArg);
        }
        let count = (buf.len() / STORE_BLOCK_SIZE) as u64;
        if start.checked_add(count).is_none_or(|e| e > self.blocks) {
            return Err(HalError::InvalidArg);
        }
        for i in 0..count {
            let src = &buf[i as usize * STORE_BLOCK_SIZE..(i as usize + 1) * STORE_BLOCK_SIZE];
            self.written.insert(start + i, src.to_vec());
        }
        Ok(())
    }
    fn flush(&mut self) -> core::result::Result<(), HalError> {
        Ok(())
    }
}

fn provision_internal_store(adb: &mut AdbClient, mib: u32) -> core::result::Result<(), InstallError> {
    if mib < 1024 {
        return Err(InstallError::VerifyFailed(format!(
            "--internal-store-mib must be 0 (disabled) or >= 1024 (got {mib})"
        )));
    }
    let blocks = u64::from(mib) * 256;
    let mut ws = vec![0u8; workspace_len(blocks)];
    let mut store = Store::format(SparseStoreDisk::new(blocks), &mut ws)
        .map_err(|e| InstallError::VerifyFailed(format!("format internal MKPSTR01: {e:?}")))?;
    store
        .flush()
        .map_err(|e| InstallError::VerifyFailed(format!("flush internal MKPSTR01: {e:?}")))?;
    let disk = store.into_device();

    // Fully zero-allocate with conv=fsync (never fallocate/unwritten extents!).
    let _ = adb.shell(&format!(
        "dd if=/dev/zero of={INTERNAL_STORE_PATH} bs=1048576 count={mib} conv=fsync 2>/dev/null"
    ))?;
    for (block_idx, block_bytes) in &disk.written {
        adb.sync_send(block_bytes, TMP_STORE_HDR, FILE_MODE_600)?;
        let _ = adb.shell(&format!(
            "dd if={TMP_STORE_HDR} of={INTERNAL_STORE_PATH} bs={STORE_BLOCK_SIZE} seek={block_idx} count=1 conv=notrunc,fsync 2>/dev/null"
        ))?;
    }
    let _ = adb.shell(&format!("chmod 600 {INTERNAL_STORE_PATH} && sync"))?;
    Ok(())
}

pub fn run_backup(
    adb: &mut AdbClient,
    backup_dir: &Path,
    include_rigol: bool,
) -> core::result::Result<Vec<(String, String)>, InstallError> {
    run_backup_with_geometry(adb, backup_dir, include_rigol, BackupGeometry::default())
}

pub(crate) fn run_backup_with_geometry(
    adb: &mut AdbClient,
    backup_dir: &Path,
    include_rigol: bool,
    geo: BackupGeometry,
) -> core::result::Result<Vec<(String, String)>, InstallError> {
    adb.ensure_root()?;
    fs::create_dir_all(backup_dir)
        .map_err(|e| InstallError::Io(format!("{}: {e}", backup_dir.display())))?;
    let result = (|| -> core::result::Result<Vec<(String, String)>, InstallError> {
        let (parm_bytes, parm_sha, _table) = read_and_verify_parm(adb)?;
        let mut manifest = Vec::new();
        let mut save = |name: &str, data: &[u8], sha: String| -> core::result::Result<(), InstallError> {
            let path = backup_dir.join(name);
            fs::write(&path, data).map_err(|e| InstallError::Io(format!("{}: {e}", path.display())))?;
            manifest.push((name.to_owned(), sha));
            Ok(())
        };
        save("parameter.bin", &parm_bytes, parm_sha)?;

        let mut parts: Vec<(&str, u64, u64)> = vec![
            ("idb.bin", IDB_LBA, geo.idb_sectors),
            ("uboot.bin", UBOOT_LBA, geo.uboot_sectors),
            ("trust.bin", TRUST_LBA, geo.trust_sectors),
            ("boot.bin", BOOT_LBA, geo.boot_sectors),
            ("recovery.bin", RECOVERY_LBA, geo.recovery_sectors),
            ("backup_boot.bin", BACKUP_LBA, geo.backup_sectors),
            ("misc.bin", MISC_LBA, geo.misc_sectors),
        ];
        if include_rigol {
            parts.push(("rigol.bin", RIGOL_LBA, geo.rigol_sectors));
        }
        for (name, lba, sectors) in parts {
            let (bytes, sha) = pull_sectors_verified(adb, name, lba, sectors)?;
            save(name, &bytes, sha)?;
        }

        let mut text = String::new();
        for (name, sha) in &manifest {
            text.push_str(&format!("{sha}  {name}\n"));
        }
        let manifest_path = backup_dir.join("manifest.sha256");
        fs::write(&manifest_path, text.as_bytes())
            .map_err(|e| InstallError::Io(format!("{}: {e}", manifest_path.display())))?;
        Ok(manifest)
    })();
    cleanup_remote_tmp(adb);
    result
}

pub fn run_install(adb: &mut AdbClient, plan: &InstallPlan) -> core::result::Result<InstallSummary, InstallError> {
    run_install_with_geometry(adb, plan, BackupGeometry::default())
}

pub(crate) fn run_install_with_geometry(
    adb: &mut AdbClient,
    plan: &InstallPlan,
    geo: BackupGeometry,
) -> core::result::Result<InstallSummary, InstallError> {
    // Validate recovery image locally BEFORE talking to the scope.
    let info = bootimg::verify(&plan.recovery_img)
        .map_err(|e| InstallError::InvalidRecoveryImage(e))?;
    if plan.recovery_img.len() != info.total_len || plan.recovery_img.len() % SECTOR != 0 {
        return Err(InstallError::InvalidRecoveryImage(
            "recovery image must be exact page-aligned output from build-recovery".into(),
        ));
    }
    if plan.internal_store_mib != 0 && plan.internal_store_mib < 1024 {
        return Err(InstallError::VerifyFailed(format!(
            "--internal-store-mib must be 0 or >= 1024 (got {})",
            plan.internal_store_mib
        )));
    }

    adb.ensure_root()?;
    let result = (|| -> core::result::Result<InstallSummary, InstallError> {
        // Step 1: Full pre-flight backup & PARM verification.
        let _manifest = run_backup_with_geometry(adb, &plan.backup_dir, false, geo)?;
        let boot_bytes = fs::read(plan.backup_dir.join("boot.bin"))
            .map_err(|e| InstallError::Io(format!("read boot.bin: {e}")))?;
        let backup_bytes = fs::read(plan.backup_dir.join("backup_boot.bin"))
            .map_err(|e| InstallError::Io(format!("read backup_boot.bin: {e}")))?;

        // Step 2: Hard safety interlock (refuses before any write if backup is not pristine KRNL).
        verify_backup_interlock(&boot_bytes, &backup_bytes)?;

        let recovery_sha256 = sha256_hex(&plan.recovery_img);
        if plan.dry_run {
            return Ok(InstallSummary {
                backup_dir: plan.backup_dir.clone(),
                recovery_sha256,
                boot_flipped: false,
                internal_store_mib: plan.internal_store_mib,
                dry_run: true,
            });
        }

        // Step 3: Flash & SHA-256 verify `recovery`. Abort before boot flip on any mismatch!
        push_sectors_verified(adb, "recovery", RECOVERY_LBA, &plan.recovery_img)?;

        // Step 4: Initialize clean A/B BootStrikeRecord in `misc` sectors 128 & 136 and verify CRC-32.
        let strike = BootStrikeRecord::initial(plan.max_strikes);
        let strike_sec = strike.encode_sector();
        for (name, rel) in [
            ("misc strike slot A", MISC_STRIKE_SLOT_A_REL_SECTOR),
            ("misc strike slot B", MISC_STRIKE_SLOT_B_REL_SECTOR),
        ] {
            let lba = MISC_LBA + rel;
            write_single_sector_verified(adb, name, lba, &strike_sec)?;
            let (verify_sec, _) = pull_sectors_verified(adb, name, lba, 1)?;
            let decoded = BootStrikeRecord::decode_sector(&verify_sec)
                .ok_or_else(|| InstallError::VerifyFailed(format!("{name}: invalid CRC-32 on readback")))?;
            if decoded != strike {
                return Err(InstallError::VerifyFailed(format!("{name}: decoded record mismatch")));
            }
        }

        // Step 5: Optional opt-in standalone internal store `/data/makepad_store.img`.
        if plan.internal_store_mib >= 1024 {
            provision_internal_store(adb, plan.internal_store_mib)?;
        }

        // Step 6: Final atomic 4-byte flip of `boot` sector 0 (`KRNL` -> `MKPB`) + 512 B readback verify.
        let mut stock_sec0 = [0u8; SECTOR];
        stock_sec0.copy_from_slice(&boot_bytes[..SECTOR]);
        let flipped_sec0 = boot_control::make_boot_sector_with_magic(&stock_sec0, MKPB_MAGIC);
        write_single_sector_verified(adb, "boot sector 0", BOOT_LBA, &flipped_sec0)?;
        let (verify_boot0, _) = pull_sectors_verified(adb, "boot sector 0 verify", BOOT_LBA, 1)?;
        if verify_boot0[..4] != MKPB_MAGIC || verify_boot0[4..SECTOR] != backup_bytes[4..SECTOR] {
            return Err(InstallError::VerifyFailed(
                "boot sector 0 final check failed after MKPB flip".into(),
            ));
        }

        let _ = adb.shell("sync");
        Ok(InstallSummary {
            backup_dir: plan.backup_dir.clone(),
            recovery_sha256,
            boot_flipped: true,
            internal_store_mib: plan.internal_store_mib,
            dry_run: false,
        })
    })();
    cleanup_remote_tmp(adb);
    result
}

pub fn run_uninstall(
    adb: &mut AdbClient,
    restore_recovery: Option<&[u8]>,
    remove_internal_store: bool,
) -> core::result::Result<(), InstallError> {
    if let Some(rec) = restore_recovery {
        if rec.is_empty() || rec.len() % SECTOR != 0 || rec.len() > (RECOVERY_SECTORS as usize) * SECTOR {
            return Err(InstallError::InvalidRecoveryImage(
                "restore-recovery blob must be non-empty, sector-aligned, and fit the 64 MiB recovery partition".into(),
            ));
        }
    }
    adb.ensure_root()?;
    let result = (|| -> core::result::Result<(), InstallError> {
        let (_parm_bytes, _parm_sha, _table) = read_and_verify_parm(adb)?;
        let (backup0, _) = pull_sectors_verified(adb, "backup sector 0", BACKUP_LBA, 1)?;
        let (boot0, _) = pull_sectors_verified(adb, "boot sector 0", BOOT_LBA, 1)?;
        if backup0[..4] != KRNL_MAGIC {
            return Err(InstallError::InvalidBackupPartition(
                "backup[0..4] is not KRNL; refusing uninstall boot restore".into(),
            ));
        }
        let mut target_boot0 = [0u8; SECTOR];
        if boot0[4..SECTOR] == backup0[4..SECTOR] {
            target_boot0.copy_from_slice(&boot0);
            target_boot0[..4].copy_from_slice(&KRNL_MAGIC);
        } else {
            target_boot0.copy_from_slice(&backup0);
        }
        write_single_sector_verified(adb, "boot sector 0 restore", BOOT_LBA, &target_boot0)?;

        // Reset A/B strike records in `misc`.
        let (sec_a, _) = pull_sectors_verified(adb, "misc slot A", MISC_LBA + MISC_STRIKE_SLOT_A_REL_SECTOR, 1)?;
        let (sec_b, _) = pull_sectors_verified(adb, "misc slot B", MISC_LBA + MISC_STRIKE_SLOT_B_REL_SECTOR, 1)?;
        let (mut next, next_slot) = boot_control::resolve_ab_sectors(&sec_a, &sec_b);
        next.seq = next.seq.saturating_add(1);
        next.strikes = 0;
        next.flags = 0;
        next.reverts_total = next.reverts_total.saturating_add(1);
        next.last_reason = BootReason::UserRequestedRevert as u8;
        let encoded = next.encode_sector();
        write_single_sector_verified(adb, "misc strike reset", MISC_LBA + next_slot.rel_sector(), &encoded)?;

        if let Some(rec) = restore_recovery {
            push_sectors_verified(adb, "recovery restore", RECOVERY_LBA, rec)?;
        }
        if remove_internal_store {
            let _ = adb.shell(&format!("rm -f {INTERNAL_STORE_PATH}"));
        }
        let _ = adb.shell("sync");
        Ok(())
    })();
    cleanup_remote_tmp(adb);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb_tcp::test_server::{MockAdbServer, MockAdbState};
    use crate::{recovery, sd_make, test_kernel};
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    const STOCK_PARM_TEXT: &str = "FIRMWARE_VER:6.0.1\nMACHINE_MODEL:DHO900\nCMDLINE: console=ttyS2,115200n8 mtdparts=rk29xxnand:0x00002000@0x00000000(parameter),0x00002000@0x00002000(uboot),0x00002000@0x00004000(trust),0x00002000@0x00006000(misc),0x00008000@0x00008000(resource),0x0000C000@0x00010000(kernel),0x00010000@0x0001C000(boot),0x00020000@0x0002C000(recovery),0x00038000@0x0004C000(backup),0x00040000@0x00084000(cache),0x00400000@0x000C4000(system),0x00008000@0x004C4000(metadata),0x00000040@0x004CC000(verity_mode),0x00002000@0x004CC040(baseparamer),0x00000400@0x004CE040(frp),0x000FA000@0x004CE440(rigol),-@0x00600000(userdata)\n";

    /// Sparse 32 GiB virtual `mmcblk0` backing our loopback mock ADB server.
    #[derive(Default)]
    struct VirtualMmc {
        sectors: BTreeMap<u64, [u8; SECTOR]>,
        written_lbas: Vec<u64>,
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

            let stock_rec = vec![0x7Cu8; 32 * SECTOR];
            mmc.write_bytes(RECOVERY_LBA, &stock_rec);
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

    fn test_recovery_img() -> Vec<u8> {
        let mut dtb = Vec::new();
        for n in [0xd00dfeedu32, 72, 56, 72, 40, 17, 16, 0, 0, 16] {
            dtb.extend(n.to_be_bytes());
        }
        dtb.extend([0; 16]);
        for n in [1u32, 0, 2, 9] {
            dtb.extend(n.to_be_bytes());
        }
        let stage1 = test_kernel(4096);
        let stage2 = test_kernel(4096);
        recovery::build(stage1, stage2, &dtb, recovery::NetworkOptions::default()).unwrap()
    }

    fn parse_dd_arg<'a>(cmd: &'a str, key: &str) -> Option<&'a str> {
        cmd.split_whitespace().find_map(|tok| tok.strip_prefix(key))
    }

    fn start_mock_scope(mmc: Arc<Mutex<VirtualMmc>>) -> MockAdbServer {
        let mut st = MockAdbState::default();
        let mmc_ref = Arc::clone(&mmc);
        st.shell_handler = Some(Box::new(move |adb_st, cmd| {
            let cmd = cmd.trim();
            if cmd.starts_with("sha256sum ") {
                let path = cmd.split_whitespace().nth(1).unwrap();
                if let Some(bytes) = adb_st.files.get(path) {
                    return format!("{}  {path}\n", sha256_hex(bytes));
                }
                return String::new();
            }
            if cmd.starts_with("dd ") {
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
                return String::new();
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

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dho900-install-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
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
        run_uninstall(&mut adb, Some(&backed_up_rec), true).unwrap();
        {
            let guard = mmc.lock().unwrap();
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
}
