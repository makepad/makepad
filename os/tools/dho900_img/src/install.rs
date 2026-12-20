//! Fail-closed Zero-OOS `backup`, `install`, `uninstall` and `boot-select` transactions over
//! ADB-over-TCP.
//!
//! `boot-select` switches an installed scope between MakepadOS and the stock firmware without
//! reinstalling: it checks PARM, the `KRNL` copy in `backup` and (for MakepadOS) the loader
//! already in `recovery`, resets the strike records in `misc`, flips only the 4-byte `boot`
//! selector with a readback check, and reboots cleanly. It never writes `recovery` or `backup`.
//!
//! Transaction ordering (Plan §4.3):
//! 1. Validate `recovery.img` locally before touching the device.
//! 2. Verify root ADB (`id -u == 0`), read `parameter` (8 KiB), verify `ParmTable::verify_dho900()`
//!    and `verify_dho900_for_boot_control()`.
//! 3. Back up `idb`, `parameter`, `uboot`, `trust`, `boot`, `recovery`, `backup[0..32 MiB]`,
//!    `misc` (plus optional `rigol`) with remote-vs-local SHA-256 parity and `manifest.sha256`
//!    into a folder that holds no backup yet. A folder that already holds this scope's verified
//!    stock backup is kept as it is: the live PARM table and `backup` partition are checked
//!    against it instead. Any other backup files refuse the install (`install_backup`).
//! 4. Hard Safety Interlock: verify `backup[0..4] == b"KRNL"`, payload size >= 0x1000, and
//!    `boot[4..] == backup[4..]` (allowing `boot[0..4]` to be `KRNL` or `MKPB`). Refuse with zero
//!    writes if violated!
//! 5. Flash `recovery` at LBA 188,416 (`conv=fsync`) and verify readback SHA-256 byte-for-byte.
//! 6. Initialize clean A/B `BootStrikeRecord` in `misc` sectors 128 & 136 and verify CRC-32.
//! 7. Optionally pre-allocate & format `/data/makepad_store.img` (`--internal-store-mib >= 1024`),
//!    seeded from a package with the JIT, its sources and the warm JIT cache (`InternalStoreSeed`).
//! 8. Final atomic 4-byte flip of `boot` sector 0 (`KRNL` -> `MKPB`) with 512 B readback verify.

use crate::adb_tcp::{AdbClient, AdbError};
use crate::install_backup::{self, BackupState};
use crate::{bootimg, lz4_pack::sha256_hex, recovery, usb_make};
use makepad_os_core::hal::HalError;
use makepad_os_core::store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE, STORE_SUPERBLOCK_A, STORE_SUPERBLOCK_B};
use makepad_os_rk3399_soc::{
    boot_control::{
        self, BootReason, BootStrikeRecord, KRNL_MAGIC, MISC_STRIKE_SLOT_A_REL_SECTOR,
        MISC_STRIKE_SLOT_B_REL_SECTOR, MKPB_MAGIC,
    },
    dwmmc::{dho900_card::*, ParmTable, SECTOR},
};
use std::{collections::BTreeMap, fmt, path::PathBuf};

pub(crate) const IDB_LBA: u64 = 64;
const IDB_SECTORS: u64 = 7104; // 64..7168 (3.5 MiB)
pub(crate) const UBOOT_LBA: u64 = 16_384;
const UBOOT_SECTORS: u64 = 0x2000;
pub(crate) const TRUST_LBA: u64 = 24_576;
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

/// The most store blocks one upload carries to the scope (4 MiB).
const UPLOAD_RUN_BLOCKS: usize = 1024;

#[derive(Clone, Debug)]
pub struct InstallPlan {
    pub recovery_img: Vec<u8>,
    pub backup_dir: PathBuf,
    pub max_strikes: u8,
    pub internal_store_mib: u32,
    /// What the internal store starts with; `None` formats it empty.
    pub internal_store_seed: Option<InternalStoreSeed>,
    pub dry_run: bool,
}

/// A filled internal store, laid out before the scope is touched: a package's JIT, kernel,
/// source packs and warm JIT cache (`usb_make::populate_boot_store`), held as the blocks it wrote.
#[derive(Clone)]
pub struct InternalStoreSeed {
    disk: SparseStoreDisk,
    manifest: String,
}

impl InternalStoreSeed {
    /// Lays out an internal store of `inputs.store_mib` (at least 1024) from `inputs`.
    pub fn new(inputs: usb_make::UsbInputs) -> Result<Self, String> {
        if inputs.store_mib < 1024 {
            return Err(format!("--internal-store-mib must be 0 (disabled) or >= 1024 (got {})", inputs.store_mib));
        }
        let blocks = inputs.store_mib * 256;
        let (disk, manifest) = usb_make::populate_boot_store(SparseStoreDisk::new(blocks), inputs)?;
        Ok(Self { disk, manifest })
    }

    /// What the store holds, one `CRLF`-ended line per item (as a stick's VERSION.TXT).
    pub fn manifest(&self) -> &str {
        &self.manifest
    }

    /// The bytes an install uploads: every block the store wrote.
    pub fn upload_bytes(&self) -> u64 {
        self.disk.written.len() as u64 * STORE_BLOCK_SIZE as u64
    }
}

impl fmt::Debug for InternalStoreSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InternalStoreSeed({} of {} blocks)", self.disk.written.len(), self.disk.blocks)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallSummary {
    pub backup_dir: PathBuf,
    pub recovery_sha256: String,
    pub boot_flipped: bool,
    pub internal_store_mib: u32,
    pub dry_run: bool,
    /// The backup folder already held this scope's stock backup, which was kept as it was.
    pub backup_kept: bool,
}

#[derive(Debug)]
pub enum InstallError {
    Adb(AdbError),
    Io(String),
    /// The backup folder cannot be written or trusted.
    Backup(String),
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
            Self::Backup(s) => write!(f, "backup folder: {s}"),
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
    let cmd = format!(
        "sha256sum {remote_path} 2>/dev/null || toybox sha256sum {remote_path} 2>/dev/null || busybox sha256sum {remote_path} 2>/dev/null"
    );
    let out = adb.shell(&cmd)?;
    parse_sha256_output(&out).ok_or_else(|| {
        InstallError::VerifyFailed(format!("failed to parse remote sha256sum for {remote_path}: {:?}", out.trim()))
    })
}

/// Legacy ADB shell returns output even when the program exits unsuccessfully.
/// Stock Rigol Android 7.1.2 toolbox `dd` rejects `conv=fsync`, while `busybox dd` supports it.
fn remote_dd(adb: &mut AdbClient, label: &str, args: &str) -> core::result::Result<(), InstallError> {
    let fallback = if let Some(no_fsync) = args.strip_suffix(" conv=fsync") {
        format!("(dd {args} 2>/dev/null || (dd {no_fsync} 2>/dev/null && sync))")
    } else {
        format!("dd {args} 2>/dev/null")
    };
    let cmd = format!(
        "if command -v busybox >/dev/null 2>&1; then busybox dd {args} 2>/dev/null; else {fallback}; fi && echo __OK__"
    );
    let output = adb.shell(&cmd)?;
    if output.lines().any(|line| line.trim() == "__OK__") {
        Ok(())
    } else {
        Err(InstallError::VerifyFailed(format!("{label}: remote dd did not confirm success")))
    }
}

pub(crate) fn cleanup_remote_tmp(adb: &mut AdbClient) {
    let _ = adb.shell(&format!("rm -f {TMP_PREFIX}*"));
}

/// Removes temporary files, flushes dirty buffers, and triggers a clean Android reboot so
/// `/data` unmounts and clears `EXT4_FEATURE_INCOMPAT_RECOVER` (`DirtyJournal`) before U-Boot
/// starts MakepadOS. Cutting power while stock Android is running leaves `/data` dirty.
fn clean_android_reboot(adb: &mut AdbClient) {
    cleanup_remote_tmp(adb);
    let _ = adb.shell("sync");
    // A clean reboot drops the ADB TCP stream as adbd stops; disconnect I/O is expected.
    let _ = adb.shell("svc power reboot || setprop sys.powerctl reboot || reboot");
}

pub(crate) fn pull_sectors_verified(
    adb: &mut AdbClient,
    label: &str,
    lba: u64,
    sectors: u64,
) -> core::result::Result<(Vec<u8>, String), InstallError> {
    remote_dd(adb, label, &format!("if={MMC_DEV} of={TMP_PULL} bs=512 skip={lba} count={sectors}"))?;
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
    remote_dd(adb, label, &format!("if={TMP_REC} of={MMC_DEV} bs=512 seek={lba} count={sectors} conv=fsync"))?;
    remote_dd(adb, label, &format!("if={MMC_DEV} of={TMP_VERIFY} bs=512 skip={lba} count={sectors}"))?;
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
    remote_dd(adb, label, &format!("if={TMP_SEC} of={MMC_DEV} bs=512 seek={lba} count=1 conv=fsync"))?;
    let (readback, _) = pull_sectors_verified(adb, label, lba, 1)?;
    if readback.as_slice() != sector {
        return Err(InstallError::VerifyFailed(format!(
            "{label} at LBA {lba} did not match after write"
        )));
    }
    Ok(())
}

pub(crate) fn read_and_verify_parm(adb: &mut AdbClient) -> core::result::Result<(Vec<u8>, String, ParmTable), InstallError> {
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

/// Sparse 4 KiB block device used to lay out an initial `MKPSTR01` store for large
/// `/data/makepad_store.img` files without allocating the full multi-GiB image in host RAM.
#[derive(Clone)]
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

/// Writes `/data/makepad_store.img`: `mib` MiB of zeros, then the store `seed` laid out (else an
/// empty one) in runs of contiguous blocks, its two superblocks last so the file is a store only
/// once every block they point at is on the scope.
fn provision_internal_store(adb: &mut AdbClient, mib: u32, seed: Option<&InternalStoreSeed>) -> core::result::Result<(), InstallError> {
    if mib < 1024 {
        return Err(InstallError::VerifyFailed(format!(
            "--internal-store-mib must be 0 (disabled) or >= 1024 (got {mib})"
        )));
    }
    let blocks = u64::from(mib) * 256;
    let empty;
    let disk = match seed {
        Some(seed) if seed.disk.blocks == blocks => &seed.disk,
        Some(seed) => {
            return Err(InstallError::VerifyFailed(format!(
                "the internal store seed has {} blocks, not the {blocks} of a {mib} MiB store",
                seed.disk.blocks
            )))
        }
        None => {
            let mut ws = vec![0u8; workspace_len(blocks)];
            let mut store = Store::format(SparseStoreDisk::new(blocks), &mut ws)
                .map_err(|e| InstallError::VerifyFailed(format!("format internal MKPSTR01: {e:?}")))?;
            store
                .flush()
                .map_err(|e| InstallError::VerifyFailed(format!("flush internal MKPSTR01: {e:?}")))?;
            empty = store.into_device();
            &empty
        }
    };

    // Fully zero-allocate with conv=fsync (never fallocate/unwritten extents!).
    remote_dd(adb, "internal store", &format!(
        "if=/dev/zero of={INTERNAL_STORE_PATH} bs=1048576 count={mib} conv=fsync"
    ))?;
    let superblock = |block: &u64| [STORE_SUPERBLOCK_A, STORE_SUPERBLOCK_B].contains(block);
    let body = disk.written.iter().filter(|(block, _)| !superblock(block));
    let superblocks = disk.written.iter().filter(|(block, _)| superblock(block));
    let mut run: Vec<u8> = Vec::new();
    let mut run_start = 0;
    let upload = |adb: &mut AdbClient, start: u64, bytes: &[u8]| -> core::result::Result<(), InstallError> {
        adb.sync_send(bytes, TMP_STORE_HDR, FILE_MODE_600)?;
        remote_dd(adb, "internal store", &format!(
            "if={TMP_STORE_HDR} of={INTERNAL_STORE_PATH} bs={STORE_BLOCK_SIZE} seek={start} count={} conv=notrunc,fsync",
            bytes.len() / STORE_BLOCK_SIZE
        ))
    };
    for (&block, bytes) in body.chain(superblocks) {
        let run_blocks = (run.len() / STORE_BLOCK_SIZE) as u64;
        if !run.is_empty() && (block != run_start + run_blocks || run_blocks as usize == UPLOAD_RUN_BLOCKS) {
            upload(adb, run_start, &run)?;
            run.clear();
        }
        if run.is_empty() {
            run_start = block;
        }
        run.extend_from_slice(bytes);
    }
    if !run.is_empty() {
        upload(adb, run_start, &run)?;
    }
    let _ = adb.shell(&format!("chmod 600 {INTERNAL_STORE_PATH} && sync"))?;
    Ok(())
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

    // The backup folder: empty (back up into it), this scope's stock backup (keep it), or
    // refused before the scope is touched.
    let kept = match install_backup::inspect(&plan.backup_dir)? {
        BackupState::Empty => None,
        BackupState::Stock(b) => Some(b),
        BackupState::Unusable(why) => return Err(install_backup::refused(&plan.backup_dir, &why)),
    };

    adb.ensure_root()?;
    let result = (|| -> core::result::Result<InstallSummary, InstallError> {
        // Step 1: Full pre-flight backup & PARM verification, or the live PARM and `backup`
        // partition checked against the kept stock backup.
        let (boot_bytes, backup_bytes) = match &kept {
            None => {
                let pulled = install_backup::backup_into(adb, &plan.backup_dir, false, geo)?;
                (pulled.boot, pulled.backup_boot)
            }
            Some(b) => install_backup::check_device(adb, b, geo)?,
        };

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
                backup_kept: kept.is_some(),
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
            provision_internal_store(adb, plan.internal_store_mib, plan.internal_store_seed.as_ref())?;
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

        Ok(InstallSummary {
            backup_dir: plan.backup_dir.clone(),
            recovery_sha256,
            boot_flipped: true,
            internal_store_mib: plan.internal_store_mib,
            dry_run: false,
            backup_kept: kept.is_some(),
        })
    })();
    if result.as_ref().is_ok_and(|s| !s.dry_run) {
        clean_android_reboot(adb);
    } else {
        cleanup_remote_tmp(adb);
    }
    result
}

/// Flips `boot` back to `KRNL` and resets the strike records; with `restore_recovery`, also
/// flashes the stock recovery, which must pass `install_backup::check_restore_recovery` (a
/// valid boot image, not a MakepadOS loader) before the scope is touched.
pub fn run_uninstall(
    adb: &mut AdbClient,
    restore_recovery: Option<&[u8]>,
    remove_internal_store: bool,
) -> core::result::Result<(), InstallError> {
    if let Some(rec) = restore_recovery {
        install_backup::check_restore_recovery(rec)?;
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
        Ok(())
    })();
    if result.is_ok() {
        clean_android_reboot(adb);
    } else {
        cleanup_remote_tmp(adb);
    }
    result
}

/// Which firmware the scope boots. The stock loader starts `boot` when its first 4 bytes read
/// `KRNL`; with `MKPB` it falls back to `recovery`, which holds the MakepadOS loader after an
/// install.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootTarget {
    MakepadOs,
    Stock,
}

impl BootTarget {
    /// `makepados` or `stock`, as the command line names them.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "makepados" => Some(Self::MakepadOs),
            "stock" => Some(Self::Stock),
            _ => None,
        }
    }

    pub fn magic(self) -> [u8; 4] {
        match self {
            Self::MakepadOs => MKPB_MAGIC,
            Self::Stock => KRNL_MAGIC,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::MakepadOs => "MakepadOS",
            Self::Stock => "the stock Rigol firmware",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootSelectSummary {
    pub target: BootTarget,
    /// The selector found on the scope: `KRNL` or `MKPB`.
    pub before: [u8; 4],
    /// The selector changed (in a dry run: it would).
    pub flipped: bool,
    /// The SHA-256 of the MakepadOS loader `recovery` holds (switching to MakepadOS only).
    pub recovery_sha256: Option<String>,
    pub dry_run: bool,
}

/// The MakepadOS loader in `recovery`, read back: its header page first, then exactly the image
/// the header describes. Refused (before any write) when `recovery` holds anything else.
fn read_makepados_recovery(adb: &mut AdbClient) -> core::result::Result<Vec<u8>, InstallError> {
    let not_installed = |what: &str| {
        InstallError::InvalidRecoveryImage(format!(
            "MakepadOS is not installed on this scope (recovery holds {what}): run Install Dual-Boot first"
        ))
    };
    let (head, _) = pull_sectors_verified(adb, "recovery header", RECOVERY_LBA, (bootimg::PAGE / SECTOR) as u64)?;
    if &head[..8] != bootimg::MAGIC || crate::le32(&head, 36) as usize != bootimg::PAGE {
        return Err(not_installed("no Android boot image"));
    }
    let len = [8, 16, 24].iter().fold(bootimg::PAGE as u64, |at, &field| {
        at + u64::from(crate::le32(&head, field)).next_multiple_of(bootimg::PAGE as u64)
    });
    if len > bootimg::RECOVERY_BYTES as u64 {
        return Err(not_installed("a boot image header larger than the partition"));
    }
    let (image, _) = pull_sectors_verified(adb, "recovery", RECOVERY_LBA, len / SECTOR as u64)?;
    if let Err(e) = bootimg::verify(&image) {
        return Err(not_installed(&format!("no valid boot image: {e}")));
    }
    if !recovery::is_makepados(&image) {
        return Err(not_installed("the stock recovery"));
    }
    Ok(image)
}

/// Resets the A/B strike record in `misc` for a switch to `target`, written to the next slot and
/// decoded back. A switch that changes the selector is counted as MakepadOS's own activation
/// does (`InitialInstall`) or as a revert to stock (`UserRequestedRevert`, one more revert).
fn reset_strikes(adb: &mut AdbClient, target: BootTarget, flipping: bool) -> core::result::Result<(), InstallError> {
    let (sec_a, _) = pull_sectors_verified(adb, "misc slot A", MISC_LBA + MISC_STRIKE_SLOT_A_REL_SECTOR, 1)?;
    let (sec_b, _) = pull_sectors_verified(adb, "misc slot B", MISC_LBA + MISC_STRIKE_SLOT_B_REL_SECTOR, 1)?;
    let (mut next, slot) = boot_control::resolve_ab_sectors(&sec_a, &sec_b);
    next.seq = next.seq.saturating_add(1);
    next.strikes = 0;
    next.flags = 0;
    match target {
        BootTarget::MakepadOs => next.last_reason = BootReason::InitialInstall as u8,
        BootTarget::Stock if flipping => {
            next.reverts_total = next.reverts_total.saturating_add(1);
            next.last_reason = BootReason::UserRequestedRevert as u8;
        }
        BootTarget::Stock => {}
    }
    let encoded = next.encode_sector();
    next.crc32 = u32::from_le_bytes(encoded[60..64].try_into().unwrap());
    let lba = MISC_LBA + slot.rel_sector();
    write_single_sector_verified(adb, "misc strike reset", lba, &encoded)?;
    let (readback, _) = pull_sectors_verified(adb, "misc strike reset", lba, 1)?;
    if BootStrikeRecord::decode_sector(&readback) != Some(next) {
        return Err(InstallError::VerifyFailed("misc strike reset: decoded record mismatch".into()));
    }
    Ok(())
}

/// Writes `target`'s 4-byte magic over `boot` sector 0 and checks the 512 B readback: the magic,
/// then the stock copy's bytes after it.
fn write_boot_selector(adb: &mut AdbClient, boot0: &[u8], backup0: &[u8], target: BootTarget) -> core::result::Result<(), InstallError> {
    let mut sec0 = [0u8; SECTOR];
    sec0.copy_from_slice(&boot0[..SECTOR]);
    let flipped = boot_control::make_boot_sector_with_magic(&sec0, target.magic());
    write_single_sector_verified(adb, "boot sector 0", BOOT_LBA, &flipped)?;
    let (verify, _) = pull_sectors_verified(adb, "boot sector 0 verify", BOOT_LBA, 1)?;
    if verify[..4] != target.magic() || verify[4..SECTOR] != backup0[4..SECTOR] {
        return Err(InstallError::VerifyFailed(format!(
            "boot sector 0 final check failed after the {} flip",
            String::from_utf8_lossy(&target.magic())
        )));
    }
    Ok(())
}

/// Switches an installed scope that runs its stock firmware to boot `target` next, without
/// reinstalling. Refuses with zero writes unless PARM verifies, `backup` holds the stock `KRNL`
/// kernel, `boot` is that kernel with a `KRNL` or `MKPB` selector and, for MakepadOS, `recovery`
/// already holds a valid MakepadOS loader. Then resets the strike records and flips only the
/// selector (MakepadOS: strikes first, so its first boot does not revert; stock: selector
/// first), and ends with a clean Android reboot. A dry run reads and checks everything, writes
/// nothing and does not reboot.
pub fn run_boot_select(adb: &mut AdbClient, target: BootTarget, dry_run: bool) -> core::result::Result<BootSelectSummary, InstallError> {
    adb.ensure_root()?;
    let result = (|| -> core::result::Result<BootSelectSummary, InstallError> {
        read_and_verify_parm(adb)?;
        let (backup0, _) = pull_sectors_verified(adb, "backup sector 0", BACKUP_LBA, 1)?;
        let (boot0, _) = pull_sectors_verified(adb, "boot sector 0", BOOT_LBA, 1)?;
        if backup0[..4] == KRNL_MAGIC && boot0[4..SECTOR] != backup0[4..SECTOR] {
            return Err(InstallError::InvalidBackupPartition(
                "boot sector 0 differs from the stock copy in backup beyond its 4-byte selector: boot-select changes only the \
                 selector; Restore Stock Rigol (dho900-img uninstall) rewrites it from backup"
                    .into(),
            ));
        }
        verify_backup_interlock(&boot0, &backup0)?;
        let recovery_sha256 = match target {
            BootTarget::MakepadOs => Some(sha256_hex(&read_makepados_recovery(adb)?)),
            BootTarget::Stock => None,
        };
        let before: [u8; 4] = boot0[..4].try_into().unwrap();
        let flipped = before != target.magic();
        let summary = BootSelectSummary { target, before, flipped, recovery_sha256, dry_run };
        if dry_run {
            return Ok(summary);
        }
        match target {
            BootTarget::MakepadOs => {
                reset_strikes(adb, target, flipped)?;
                if flipped {
                    write_boot_selector(adb, &boot0, &backup0, target)?;
                }
            }
            BootTarget::Stock => {
                if flipped {
                    write_boot_selector(adb, &boot0, &backup0, target)?;
                }
                reset_strikes(adb, target, flipped)?;
            }
        }
        Ok(summary)
    })();
    if result.as_ref().is_ok_and(|s| !s.dry_run) {
        clean_android_reboot(adb);
    } else {
        cleanup_remote_tmp(adb);
    }
    result
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;
