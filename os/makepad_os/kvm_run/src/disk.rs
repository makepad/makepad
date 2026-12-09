//! A disk image file as the store's block device and as the VirtIO block device's backend,
//! and the `makepad-kvm disk` subcommands that prepare and inspect one from the host.
//!
//! I/O is `pread`/`pwrite`/`fdatasync` on the file (through `std`); nothing is cached here.

#[path = "git_pack.rs"]
pub mod git_pack;

use makepad_os_core::abi::{BootSlotConfig, SLOT_A, SLOT_B, SLOT_FLAG_CONFIRMED, SLOT_FLAG_LAST_ROLLED_BACK};
use makepad_os_core::hal::HalError;
use makepad_os_core::store::{
    bundle_encode, bundle_len, read_boot_slot, workspace_len, write_boot_slot, BlockDevice, Bundle, Store, EXTENT_KIND_STD_BUNDLE, STORE_BLOCK_SIZE, STORE_EXTENT_ID_STD_BUNDLE,
    STORE_MIN_BLOCKS,
};
use makepad_os_core::virtio::SectorBackend;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::Path;

const BLOCK: u64 = STORE_BLOCK_SIZE as u64;

pub struct DiskFile {
    file: File,
    len: u64, // whole 4 KiB blocks only
}

impl DiskFile {
    pub fn open(path: &str) -> Result<Self, String> {
        let file = OpenOptions::new().read(true).write(true).open(path).map_err(|e| format!("{path}: {e}"))?;
        let len = file.metadata().map_err(|e| format!("{path}: {e}"))?.len() / BLOCK * BLOCK;
        if len < STORE_MIN_BLOCKS * BLOCK {
            return Err(format!("{path}: {len} bytes is too small for a disk image (at least {} KiB)", STORE_MIN_BLOCKS * BLOCK >> 10));
        }
        Ok(Self { file, len })
    }

    /// A new image of `megabytes` MiB, all zero (sparse where the host file system allows).
    pub fn create(path: &str, megabytes: u64) -> Result<Self, String> {
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path).map_err(|e| format!("{path}: {e}"))?;
        file.set_len(megabytes << 20).map_err(|e| format!("{path}: {e}"))?;
        drop(file);
        Self::open(path)
    }
}

impl SectorBackend for DiskFile {
    fn len_bytes(&self) -> u64 {
        self.len
    }
    fn read_at(&mut self, offset: u64, out: &mut [u8]) -> bool {
        self.file.read_exact_at(out, offset).is_ok()
    }
    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        self.file.write_all_at(data, offset).is_ok()
    }
    fn flush(&mut self) -> bool {
        self.file.sync_data().is_ok()
    }
}

impl BlockDevice for DiskFile {
    fn block_count(&self) -> u64 {
        self.len / BLOCK
    }
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        if SectorBackend::read_at(self, start_block * BLOCK, buf) {
            Ok(())
        } else {
            Err(HalError::Io)
        }
    }
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        if SectorBackend::write_at(self, start_block * BLOCK, buf) {
            Ok(())
        } else {
            Err(HalError::Io)
        }
    }
    fn flush(&mut self) -> Result<(), HalError> {
        if SectorBackend::flush(self) {
            Ok(())
        } else {
            Err(HalError::Io)
        }
    }
}

fn slot_name(slot: u8) -> &'static str {
    match slot {
        SLOT_A => "A",
        SLOT_B => "B",
        _ => "?",
    }
}

fn show_boot_slot(disk: &mut DiskFile) -> Result<(), String> {
    let mut block = vec![0u8; STORE_BLOCK_SIZE];
    match read_boot_slot(disk, &mut block).map_err(|e| format!("boot-slot record: {e:?}"))? {
        Some(rec) => println!(
            "boot_slot: seq={} copy={} active={} pending={} tries={} flags={:#x} confirmed={} rolled_back={} boot_epoch={}",
            rec.seq,
            rec.block,
            slot_name(rec.config.active_slot),
            slot_name(rec.config.pending_slot),
            rec.config.pending_tries,
            rec.config.flags,
            if rec.config.flags & SLOT_FLAG_CONFIRMED != 0 { "yes" } else { "no" },
            if rec.config.flags & SLOT_FLAG_LAST_ROLLED_BACK != 0 { "yes" } else { "no" },
            rec.config.boot_epoch
        ),
        None => println!("boot_slot: none"),
    }
    Ok(())
}

fn show(disk: &mut DiskFile) -> Result<(), String> {
    show_boot_slot(disk)?;
    let mut workspace = vec![0u8; workspace_len(disk.block_count())];
    let mut store = match Store::mount(&mut *disk, &mut workspace) {
        Ok(store) => store,
        Err(HalError::NotFound) => {
            println!("store: none");
            return Ok(());
        }
        Err(e) => return Err(format!("store: {e:?}")),
    };
    let sb = *store.superblock();
    println!("store: generation={} blocks={} free={} keys={} extents={}", sb.generation, sb.total_blocks, store.free_blocks(), store.kv_count(), store.extent_count());
    let mut keys = Vec::new();
    store.for_each_kv(b"", |rec| keys.push(*rec)).map_err(|e| format!("key directory: {e:?}"))?;
    for rec in &keys {
        println!("key: name={} bytes={} start_block={} blocks={} crc32={:#010x}", String::from_utf8_lossy(rec.key()), rec.byte_len, rec.start_block, rec.block_count, rec.payload_crc32);
    }
    let mut extents = Vec::new();
    store.for_each_extent(|e| extents.push(*e)).map_err(|e| format!("extent table: {e:?}"))?;
    for e in &extents {
        println!("extent: id={:#x} start_block={} blocks={} bytes={} align_2m={} kind={}", e.id, e.start_block, e.block_count, e.byte_len, e.align_2m, e.kind);
    }
    Ok(())
}

fn get(disk: &mut DiskFile, key: &str) -> Result<(), String> {
    let mut workspace = vec![0u8; workspace_len(disk.block_count())];
    let mut store = Store::mount(&mut *disk, &mut workspace).map_err(|e| format!("store: {e:?}"))?;
    let rec = store.stat_kv(key.as_bytes()).map_err(|e| format!("{key}: {e:?}"))?.ok_or_else(|| format!("{key}: no such key"))?;
    let mut value = vec![0u8; rec.byte_len as usize];
    let len = store.get_kv(key.as_bytes(), &mut value).map_err(|e| format!("{key}: {e:?}"))?;
    std::io::stdout().write_all(&value[..len]).map_err(|e| e.to_string())
}

/// Stores `file`'s bytes under `key`, replacing what the key held.
fn put(disk: &mut DiskFile, key: &str, file: &str) -> Result<(), String> {
    let data = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
    let mut workspace = vec![0u8; workspace_len(disk.block_count())];
    let mut store = Store::mount(&mut *disk, &mut workspace).map_err(|e| format!("store: {e:?}"))?;
    store.put_kv(key.as_bytes(), &data).map_err(|e| format!("{key}: {e:?}"))?;
    let rec = store.stat_kv(key.as_bytes()).map_err(|e| format!("{key}: {e:?}"))?.ok_or_else(|| format!("{key}: not stored"))?;
    println!("key: name={key} bytes={} start_block={} blocks={} crc32={:#010x}", rec.byte_len, rec.start_block, rec.block_count, rec.payload_crc32);
    Ok(())
}

/// Every regular file under `dir`, as (path relative to `root` with `/` separators, bytes).
fn collect_tree(root: &Path, dir: &Path, files: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = entry.path();
        let kind = entry.file_type().map_err(|e| format!("{}: {e}", path.display()))?;
        if kind.is_dir() {
            collect_tree(root, &path, files)?;
        } else if kind.is_file() {
            let relative = path.strip_prefix(root).ok().and_then(Path::to_str).ok_or_else(|| format!("{}: not a UTF-8 path under {}", path.display(), root.display()))?;
            files.push((relative.replace('\\', "/"), std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?));
        } else {
            return Err(format!("{}: only regular files and folders can be packed", path.display()));
        }
    }
    Ok(())
}

/// Packs the folder of standard-library sources into one bundle extent, replacing an earlier
/// one: the JIT reads `/std/<path>` from it.
fn pack_std(disk: &mut DiskFile, dir: &str) -> Result<(), String> {
    let root = Path::new(dir);
    let mut files = Vec::new();
    collect_tree(root, root, &mut files)?;
    if files.is_empty() {
        return Err(format!("{dir}: no files to pack"));
    }
    files.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let refs: Vec<(&[u8], &[u8])> = files.iter().map(|(path, data)| (path.as_bytes(), data.as_slice())).collect();
    let len = bundle_len(refs.iter().map(|(path, data)| (path.len(), data.len())));
    // Extents are written in whole blocks; the tail of the last one stays zero.
    let mut bytes = vec![0u8; len.next_multiple_of(STORE_BLOCK_SIZE)];
    bundle_encode(&refs, &mut bytes).map_err(|e| format!("{dir}: the bundle was not encoded: {e:?}"))?;
    let bundle = Bundle::parse(&bytes).map_err(|e| format!("{dir}: the bundle does not read back: {e:?}"))?;

    let mut workspace = vec![0u8; workspace_len(disk.block_count())];
    let mut store = Store::mount(&mut *disk, &mut workspace).map_err(|e| format!("store: {e:?}"))?;
    if store.find_extent(STORE_EXTENT_ID_STD_BUNDLE).map_err(|e| format!("extent table: {e:?}"))?.is_some() {
        store.free_extent(STORE_EXTENT_ID_STD_BUNDLE).map_err(|e| format!("the old bundle was not freed: {e:?}"))?;
    }
    let extent = store.alloc_extent(STORE_EXTENT_ID_STD_BUNDLE, len as u64, false, EXTENT_KIND_STD_BUNDLE).map_err(|e| format!("no extent of {len} bytes: {e:?}"))?;
    store.write_extent(&extent, 0, &bytes).map_err(|e| format!("the bundle was not written: {e:?}"))?;
    store.flush().map_err(|e| format!("flush: {e:?}"))?;
    println!("std bundle: files={} bytes={len} start_block={} blocks={}", bundle.len(), extent.start_block, extent.block_count);
    Ok(())
}

fn stage(disk: &mut DiskFile, slot: &str, tries: &str) -> Result<(), String> {
    let slot = match slot {
        "a" | "A" => SLOT_A,
        "b" | "B" => SLOT_B,
        other => return Err(format!("slot `{other}`: expected a or b")),
    };
    let tries: u8 = tries.parse().map_err(|_| format!("tries `{tries}`: expected 1..=255"))?;
    let mut block = vec![0u8; STORE_BLOCK_SIZE];
    let current = read_boot_slot(disk, &mut block).map_err(|e| format!("boot-slot record: {e:?}"))?;
    let mut config = current.map_or_else(BootSlotConfig::new_default, |rec| rec.config);
    config.stage_pending_slot(slot, tries, [0; 16]).map_err(|e| format!("stage: {e:?}"))?;
    write_boot_slot(disk, &config, &mut block).map_err(|e| format!("boot-slot record: {e:?}"))?;
    show_boot_slot(disk)
}

pub const USAGE: &str = "makepad-kvm disk create <image> <megabytes>
makepad-kvm disk format <image>
makepad-kvm disk show <image>
makepad-kvm disk get <image> <key>
makepad-kvm disk put <image> <key> <file>
makepad-kvm disk pack-std <image> <std folder>
makepad-kvm disk pack-git [--repo <dir>] [--manifest <file>] [--profile <name>] (--out <image> | --out-extent <file>)
makepad-kvm disk boot-slot <image> stage <a|b> <tries>";

fn pack_git_cmd(args: &[&str]) -> Result<(), String> {
    let mut repo = Path::new(".");
    let mut manifest = None;
    let mut profile = "os-core";
    let mut out_image = None;
    let mut out_extent = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--repo" if i + 1 < args.len() => {
                repo = Path::new(args[i + 1]);
                i += 2;
            }
            "--manifest" if i + 1 < args.len() => {
                manifest = Some(Path::new(args[i + 1]));
                i += 2;
            }
            "--profile" if i + 1 < args.len() => {
                profile = args[i + 1];
                i += 2;
            }
            "--out" if i + 1 < args.len() => {
                out_image = Some(args[i + 1]);
                i += 2;
            }
            "--out-extent" if i + 1 < args.len() => {
                out_extent = Some(args[i + 1]);
                i += 2;
            }
            pos if !pos.starts_with('-') && out_image.is_none() => {
                out_image = Some(pos);
                i += 1;
            }
            other => return Err(format!("pack-git: unknown argument `{other}`")),
        }
    }
    let (path, raw_extent) = match (out_image, out_extent) {
        (Some(path), None) => (path, false),
        (None, Some(path)) => (path, true),
        _ => return Err("pack-git: specify exactly one of --out <store.img> and --out-extent <file>".into()),
    };
    let default_manifest = repo.join("os/makepad_os/sparse-manifest.toml");
    let result = git_pack::build_sparse_git_pack(repo, manifest.unwrap_or(&default_manifest), profile)?;
    let location = if raw_extent {
        let bytes = &result.extent_image[..result.extent_byte_len as usize];
        std::fs::write(path, bytes).map_err(|e| format!("{path}: {e}"))?;
        format!("extent_bytes={}", bytes.len())
    } else {
        let mut disk = DiskFile::open(path)?;
        let (start_block, blocks) = git_pack::install_sparse_git_pack(&mut disk, &result)?;
        format!("start_block={start_block} blocks={blocks}")
    };
    println!(
        "git pack: profile={} mode={} head={} blobs={} trees={} objs={} ofs_deltas={} pack={} idx={} {location}",
        profile,
        if result.real_git_mode { "git" } else { "snapshot" },
        git_pack::oid_to_hex(&result.head_commit_oid),
        result.blob_count,
        result.tree_count,
        result.object_count,
        result.ofs_delta_count,
        result.pack.len(),
        result.idx.len()
    );
    Ok(())
}

/// `makepad-kvm disk ...`. `gpt` and `esp` have their own subcommands (`gpt_image`, `esp_image`).
pub fn command(args: &[String]) -> Result<i32, String> {
    match args.first().map(String::as_str) {
        Some("gpt") => return crate::gpt_image::command(&args[1..]),
        Some("esp") => return crate::esp_image::command(&args[1..]),
        _ => {}
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["create", path, megabytes] => {
            let megabytes: u64 = megabytes.parse().ok().filter(|&m| m != 0).ok_or_else(|| format!("size `{megabytes}`: expected megabytes"))?;
            let disk = DiskFile::create(path, megabytes)?;
            println!("{path}: {} blocks of 4 KiB", disk.block_count());
        }
        ["format", path] => {
            let mut disk = DiskFile::open(path)?;
            let mut workspace = vec![0u8; workspace_len(disk.block_count())];
            Store::format(&mut disk, &mut workspace).map_err(|e| format!("format: {e:?}"))?;
            show(&mut disk)?;
        }
        ["show", path] => show(&mut DiskFile::open(path)?)?,
        ["get", path, key] => get(&mut DiskFile::open(path)?, key)?,
        ["put", path, key, file] => put(&mut DiskFile::open(path)?, key, file)?,
        ["pack-std", path, dir] => pack_std(&mut DiskFile::open(path)?, dir)?,
        ["pack-git", ref rest @ ..] => pack_git_cmd(rest)?,
        ["boot-slot", path, "stage", slot, tries] => stage(&mut DiskFile::open(path)?, slot, tries)?,
        _ => return Err(format!("usage:\n{USAGE}")),
    }
    Ok(0)
}
