//! The stock backup folder that `backup` and `install` write, and the checks that make it safe
//! to trust later.
//!
//! A backup is written once, into a folder that holds no backup yet, and is never overwritten.
//! Each file is staged under a hidden temporary name created exclusively, synced, and renamed
//! into place only while its name is still free; `manifest.sha256` comes last, so an
//! interrupted backup has no manifest and is never mistaken for a complete one. Backup files
//! are never written or read through a symbolic link.
//!
//! A *stock* backup is one whose manifest lists every partition with its SHA-256, whose files
//! all match it, whose `boot.bin` starts with the stock `KRNL` selector (it was taken before
//! MakepadOS was installed) and whose `recovery.bin` is not a MakepadOS loader. A repeat
//! install keeps such a folder as it is and checks the scope against it; Restore flashes its
//! `recovery.bin` only after the same checks, and only if it passes every check the stock
//! loader makes.

use crate::install::{
    cleanup_remote_tmp, pull_sectors_verified, read_and_verify_parm, BackupGeometry, InstallError, IDB_LBA, TRUST_LBA, UBOOT_LBA,
};
use crate::{adb_tcp::AdbClient, bootimg, lz4_pack::sha256_hex, recovery, sha1::hex};
use makepad_os_rk3399_soc::{
    boot_control::KRNL_MAGIC,
    dwmmc::{dho900_card::*, SECTOR},
};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const MANIFEST: &str = "manifest.sha256";
/// The partitions every backup holds (`rigol.bin` is optional).
pub const PARTS: [&str; 8] =
    ["parameter.bin", "idb.bin", "uboot.bin", "trust.bin", "boot.bin", "recovery.bin", "backup_boot.bin", "misc.bin"];
const MAX_MANIFEST_BYTES: u64 = 64 << 10;
const CHUNK: usize = 1 << 20;

type Result<T> = core::result::Result<T, InstallError>;

/// A verified stock backup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StockBackup {
    pub dir: PathBuf,
    /// File name and lowercase SHA-256 hex, in manifest order.
    pub files: Vec<(String, String)>,
}

impl StockBackup {
    pub fn sha256(&self, name: &str) -> Option<&str> {
        self.files.iter().find(|(n, _)| n == name).map(|(_, sha)| sha.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackupState {
    /// No folder, or a folder without backup files: a backup may be written into it.
    Empty,
    Stock(StockBackup),
    /// Backup files that are not a verified stock backup, and why. Never written to, never
    /// restored from.
    Unusable(String),
}

fn io_err(path: &Path, e: impl std::fmt::Display) -> InstallError {
    InstallError::Io(format!("{}: {e}", path.display()))
}

pub(crate) fn refused(dir: &Path, why: &str) -> InstallError {
    InstallError::Backup(format!(
        "{} holds files that are not a verified stock backup ({why}); nothing was written. Use this scope's original \
         backup folder, or an empty folder for a new backup",
        dir.display()
    ))
}

/// Opens a backup file for reading: a regular file, never through a symbolic link.
fn open_regular(path: &Path) -> Result<(File, u64)> {
    let link = fs::symlink_metadata(path).map_err(|e| io_err(path, e))?;
    if !link.file_type().is_file() {
        return Err(InstallError::Backup(format!("{}: not a regular file (symbolic links are refused)", path.display())));
    }
    let file = File::open(path).map_err(|e| io_err(path, e))?;
    let meta = file.metadata().map_err(|e| io_err(path, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.dev(), meta.ino()) != (link.dev(), link.ino()) {
            return Err(InstallError::Backup(format!("{}: replaced while it was opened", path.display())));
        }
    }
    Ok((file, meta.len()))
}

/// A backup file's bytes (see `open_regular`).
pub fn read_file(path: &Path) -> Result<Vec<u8>> {
    let (mut file, len) = open_regular(path)?;
    let mut out = Vec::with_capacity(len as usize);
    file.read_to_end(&mut out).map_err(|e| io_err(path, e))?;
    Ok(out)
}

/// A backup file's SHA-256, streamed in 1 MiB chunks.
fn sha256_file(path: &Path) -> Result<String> {
    let (mut file, _) = open_regular(path)?;
    let (mut h, mut buf) = (makepad_os_core::ota::Sha256::new(), vec![0u8; CHUNK]);
    loop {
        match file.read(&mut buf).map_err(|e| io_err(path, e))? {
            0 => return Ok(hex(&h.finalize())),
            n => h.update(&buf[..n]),
        }
    }
}

/// Writes `name` into `dir` without ever writing through an existing path.
fn write_new(dir: &Path, name: &str, data: &[u8]) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = dir.join(name);
    let taken = || std::io::Error::new(std::io::ErrorKind::AlreadyExists, "already exists; a backup is never overwritten");
    let temp = dir.join(format!(".{name}.partial-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let result = (|| {
        if fs::symlink_metadata(&path).is_ok() {
            return Err(taken());
        }
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
        f.write_all(data)?;
        f.sync_all()?;
        if fs::symlink_metadata(&path).is_ok() {
            return Err(taken());
        }
        fs::rename(&temp, &path)
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&temp);
        return Err(io_err(&path, e));
    }
    Ok(())
}

/// `<64 lowercase hex>  <name>` lines; names are plain `.bin` file names, each listed once.
pub fn parse_manifest(text: &[u8]) -> core::result::Result<Vec<(String, String)>, String> {
    let text = std::str::from_utf8(text).map_err(|_| format!("{MANIFEST} is not text"))?;
    let mut files = Vec::new();
    let mut seen = BTreeSet::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let (sha, name) = line.split_once("  ").ok_or_else(|| format!("{MANIFEST}: malformed line {line:?}"))?;
        let plain = name.ends_with(".bin")
            && !name.starts_with('.')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if sha.len() != 64 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) || !plain {
            return Err(format!("{MANIFEST}: malformed line {line:?}"));
        }
        if !seen.insert(name) {
            return Err(format!("{MANIFEST} lists {name} twice"));
        }
        files.push((name.to_string(), sha.to_string()));
    }
    Ok(files)
}

/// What the folder holds. Refuses nothing itself; `Unusable` says why it cannot be trusted.
pub fn inspect(dir: &Path) -> Result<BackupState> {
    let meta = match fs::metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BackupState::Empty),
        Err(e) => return Err(io_err(dir, e)),
        Ok(m) => m,
    };
    if !meta.is_dir() {
        return Ok(BackupState::Unusable("it is not a folder".into()));
    }
    let mut present = BTreeSet::new();
    for entry in fs::read_dir(dir).map_err(|e| io_err(dir, e))? {
        let name = entry.map_err(|e| io_err(dir, e))?.file_name().to_string_lossy().into_owned();
        if name == MANIFEST || name.ends_with(".bin") {
            present.insert(name);
        }
    }
    if present.is_empty() {
        return Ok(BackupState::Empty);
    }
    Ok(match classify(dir, &present) {
        Ok(b) => BackupState::Stock(b),
        Err(why) => BackupState::Unusable(why),
    })
}

fn classify(dir: &Path, present: &BTreeSet<String>) -> core::result::Result<StockBackup, String> {
    if !present.contains(MANIFEST) {
        return Err(format!("{} partition file(s) but no {MANIFEST}: an interrupted or foreign backup", present.len()));
    }
    let manifest_path = dir.join(MANIFEST);
    let (_, len) = open_regular(&manifest_path).map_err(|e| e.to_string())?;
    if len > MAX_MANIFEST_BYTES {
        return Err(format!("{MANIFEST} is too large"));
    }
    let files = parse_manifest(&read_file(&manifest_path).map_err(|e| e.to_string())?)?;
    if let Some(missing) = PARTS.iter().find(|p| !files.iter().any(|(n, _)| n == *p)) {
        return Err(format!("{MANIFEST} does not list {missing}"));
    }
    if let Some(stray) = present.iter().find(|n| *n != MANIFEST && !files.iter().any(|(f, _)| f == *n)) {
        return Err(format!("{stray} is not listed in {MANIFEST}"));
    }
    for (name, sha) in &files {
        let actual = sha256_file(&dir.join(name)).map_err(|e| e.to_string())?;
        if actual != *sha {
            return Err(format!("{name} does not match its SHA-256 in {MANIFEST}"));
        }
    }
    let mut selector = [0u8; 4];
    open_regular(&dir.join("boot.bin"))
        .and_then(|(mut f, _)| f.read_exact(&mut selector).map_err(|e| io_err(&dir.join("boot.bin"), e)))
        .map_err(|e| e.to_string())?;
    if selector != KRNL_MAGIC {
        return Err("boot.bin does not start with the stock KRNL selector: this backup was taken after MakepadOS was installed".into());
    }
    if recovery::is_makepados(&read_file(&dir.join("recovery.bin")).map_err(|e| e.to_string())?) {
        return Err("recovery.bin holds a MakepadOS recovery loader, not the stock recovery".into());
    }
    Ok(StockBackup { dir: dir.to_path_buf(), files })
}

/// Refuses a folder that already holds backup files: a backup is never overwritten.
pub(crate) fn require_empty(dir: &Path) -> Result<()> {
    match inspect(dir)? {
        BackupState::Empty => Ok(()),
        BackupState::Stock(_) => Err(InstallError::Backup(format!(
            "{} already holds a verified stock backup; it is never overwritten (back up into a new empty folder)",
            dir.display()
        ))),
        BackupState::Unusable(why) => Err(refused(dir, &why)),
    }
}

/// The backup partitions and boot and backup bytes `backup_into` read.
pub(crate) struct Pulled {
    pub manifest: Vec<(String, String)>,
    pub boot: Vec<u8>,
    pub backup_boot: Vec<u8>,
}

/// Pulls every partition with remote-vs-local SHA-256 parity and writes the backup into `dir`,
/// which must hold no backup yet; `manifest.sha256` is written last.
pub(crate) fn backup_into(adb: &mut AdbClient, dir: &Path, include_rigol: bool, geo: BackupGeometry) -> Result<Pulled> {
    require_empty(dir)?;
    fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
    let (parm_bytes, parm_sha, _table) = read_and_verify_parm(adb)?;
    write_new(dir, "parameter.bin", &parm_bytes)?;
    let mut pulled = Pulled { manifest: vec![("parameter.bin".into(), parm_sha)], boot: Vec::new(), backup_boot: Vec::new() };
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
        write_new(dir, name, &bytes)?;
        pulled.manifest.push((name.to_owned(), sha));
        match name {
            "boot.bin" => pulled.boot = bytes,
            "backup_boot.bin" => pulled.backup_boot = bytes,
            _ => {}
        }
    }
    let text: String = pulled.manifest.iter().map(|(name, sha)| format!("{sha}  {name}\n")).collect();
    write_new(dir, MANIFEST, text.as_bytes())?;
    Ok(pulled)
}

pub fn run_backup(adb: &mut AdbClient, dir: &Path, include_rigol: bool) -> Result<Vec<(String, String)>> {
    run_backup_with_geometry(adb, dir, include_rigol, BackupGeometry::default())
}

pub(crate) fn run_backup_with_geometry(
    adb: &mut AdbClient,
    dir: &Path,
    include_rigol: bool,
    geo: BackupGeometry,
) -> Result<Vec<(String, String)>> {
    require_empty(dir)?;
    adb.ensure_root()?;
    let result = backup_into(adb, dir, include_rigol, geo).map(|p| p.manifest);
    cleanup_remote_tmp(adb);
    result
}

/// Checks the scope against a kept stock backup: its live PARM table and `backup` partition
/// must be the ones the backup recorded. Returns the live `boot` and `backup` partitions.
pub(crate) fn check_device(adb: &mut AdbClient, b: &StockBackup, geo: BackupGeometry) -> Result<(Vec<u8>, Vec<u8>)> {
    let (_, parm_sha, _table) = read_and_verify_parm(adb)?;
    let (boot, _) = pull_sectors_verified(adb, "boot.bin", BOOT_LBA, geo.boot_sectors)?;
    let (backup_boot, backup_sha) = pull_sectors_verified(adb, "backup_boot.bin", BACKUP_LBA, geo.backup_sectors)?;
    for (name, live) in [("parameter.bin", &parm_sha), ("backup_boot.bin", &backup_sha)] {
        if b.sha256(name) != Some(live.as_str()) {
            return Err(InstallError::Backup(format!(
                "{name} in {} does not match this scope: the folder holds another scope's backup (use this scope's own \
                 backup folder, or an empty one)",
                b.dir.display()
            )));
        }
    }
    Ok((boot, backup_boot))
}

/// What may be flashed back into `recovery`: sector-aligned, within the partition, passing every
/// check the stock loader makes, and not a MakepadOS recovery loader.
pub fn check_restore_recovery(rec: &[u8]) -> Result<()> {
    if rec.is_empty() || rec.len() % SECTOR != 0 || rec.len() > RECOVERY_SECTORS as usize * SECTOR {
        return Err(InstallError::InvalidRecoveryImage(
            "restore-recovery blob must be non-empty, sector-aligned, and fit the 64 MiB recovery partition".into(),
        ));
    }
    bootimg::verify(rec)
        .map_err(|e| InstallError::InvalidRecoveryImage(format!("the restore image is not a valid recovery boot image: {e}")))?;
    if recovery::is_makepados(rec) {
        return Err(InstallError::InvalidRecoveryImage(
            "the restore image is a MakepadOS recovery loader, not the stock recovery: restore from the stock backup folder".into(),
        ));
    }
    Ok(())
}

/// `recovery.bin` from a verified stock backup folder, checked against its manifest and by
/// `check_restore_recovery`.
pub fn stock_recovery(dir: &Path) -> Result<Vec<u8>> {
    let backup = match inspect(dir)? {
        BackupState::Stock(b) => b,
        BackupState::Empty => return Err(InstallError::Backup(format!("{} holds no backup", dir.display()))),
        BackupState::Unusable(why) => return Err(refused(dir, &why)),
    };
    let rec = read_file(&dir.join("recovery.bin"))?;
    let actual = sha256_hex(&rec);
    let expected = backup.sha256("recovery.bin").unwrap_or_default().to_string();
    if actual != expected {
        return Err(InstallError::Sha256Mismatch { what: "recovery.bin".into(), expected, actual });
    }
    check_restore_recovery(&rec)?;
    Ok(rec)
}

/// A `--restore-recovery` file: never read through a symbolic link, and checked against the
/// `manifest.sha256` beside it when there is one.
pub fn restore_file(path: &Path) -> Result<Vec<u8>> {
    let rec = read_file(path)?;
    let manifest = path.parent().unwrap_or(Path::new("")).join(MANIFEST);
    if fs::symlink_metadata(&manifest).is_ok() {
        let files = parse_manifest(&read_file(&manifest)?).map_err(InstallError::Backup)?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let expected = files
            .into_iter()
            .find(|(n, _)| *n == name)
            .map(|(_, sha)| sha)
            .ok_or_else(|| InstallError::Backup(format!("{name} is not listed in {}", manifest.display())))?;
        let actual = sha256_hex(&rec);
        if actual != expected {
            return Err(InstallError::Sha256Mismatch { what: name, expected, actual });
        }
    }
    Ok(rec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dho900-backup-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn backup_files_are_written_once_and_never_through_links() {
        let dir = scratch("write");
        write_new(&dir, "a.bin", b"first").unwrap();
        assert!(write_new(&dir, "a.bin", b"second").unwrap_err().to_string().contains("never overwritten"));
        assert_eq!(read_file(&dir.join("a.bin")).unwrap(), b"first");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left behind");
        assert!(matches!(inspect(&dir).unwrap(), BackupState::Unusable(why) if why.contains("no manifest.sha256")));
        assert!(require_empty(&dir).unwrap_err().to_string().contains("nothing was written"));
        assert_eq!(inspect(&dir.join("missing")).unwrap(), BackupState::Empty);
        let other = scratch("other");
        fs::write(other.join("notes.txt"), b"x").unwrap();
        assert_eq!(inspect(&other).unwrap(), BackupState::Empty, "only .bin files and the manifest count");
        fs::remove_dir_all(&other).unwrap();
        #[cfg(unix)]
        {
            let outside = dir.join("outside.txt");
            fs::write(&outside, b"keep").unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("recovery.bin")).unwrap();
            assert!(write_new(&dir, "recovery.bin", b"clobber").is_err(), "a link in the way is refused");
            assert_eq!(fs::read(&outside).unwrap(), b"keep", "nothing is written through the link");
            assert!(read_file(&dir.join("recovery.bin")).unwrap_err().to_string().contains("symbolic links are refused"));
            assert!(restore_file(&dir.join("recovery.bin")).is_err());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn manifests_are_strict() {
        let sha = "ab".repeat(32);
        assert_eq!(parse_manifest(format!("{sha}  boot.bin\n").as_bytes()).unwrap(), vec![("boot.bin".to_string(), sha.clone())]);
        for bad in [
            format!("{sha} boot.bin"),
            format!("{sha}  ../boot.bin"),
            format!("{sha}  boot.img"),
            format!("{}  boot.bin", "AB".repeat(32)),
            format!("{sha}  boot.bin\n{sha}  boot.bin"),
        ] {
            assert!(parse_manifest(bad.as_bytes()).is_err(), "{bad:?}");
        }
    }
}
