//! A disk image file as the store's block device and as the VirtIO block device's backend,
//! and the `makepad-kvm disk` subcommands that prepare and inspect one from the host.
//!
//! I/O is `pread`/`pwrite`/`fdatasync` on the file (through `std`); nothing is cached here.

#[path = "git_pack.rs"]
pub mod git_pack;

use makepad_os_core::abi::{BootArch, BootSlotConfig, SLOT_A, SLOT_B, SLOT_FLAG_CONFIRMED, SLOT_FLAG_LAST_ROLLED_BACK};
use makepad_os_core::ed25519::{boot_message, verify_boot_signature, SigningKey};
use makepad_os_core::extent_blk::ExtentBlockDevice;
use makepad_os_core::hal::HalError;
use makepad_os_core::jit_cache_pack::{CodeDb, SlabsBundle};
use makepad_os_core::jit_manifest::PoolApp;
use makepad_os_core::mkpos_img::{inspect_mkpos_image, inspect_pool_store, put_codedb, BootConfig, ImageInfo, ImageVolume, PoolState, Slot};
use makepad_os_core::ota::Sha256;
use makepad_os_core::store::{
    bundle_encode, bundle_len, read_boot_slot, workspace_len, write_boot_slot, BlockDevice, Bundle, Store, EXTENT_KIND_STD_BUNDLE, STORE_BLOCK_SIZE, STORE_EXTENT_ID_STD_BUNDLE,
    EXTENT_KIND_VM_DISK, STORE_MIN_BLOCKS, VM_ROOTFS_EXTENT_ID, VM_TARGET_EXTENT_ID,
};
use makepad_os_core::virtio::SectorBackend;
use makepad_os_kvm::cache::{read_cache, read_slabs, stage_vm_pool, vm_target, VmCache};
use makepad_os_vm_img as vm_img;
use makepad_os_vm_runner::{VmArch, VmRunConfig};
use makepad_shared_bytes::HostBuf;
use fs_exfat::image::MakepadVolume;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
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

/// Reserve new runs for both guest volumes. The current superblock still
/// owns the old runs until the kernel, initrd and both new disks commit.
fn install_vm<D: BlockDevice>(mut store: Store<'_, D>, dir: &Path, verified: &[(String, [u8; 32])]) -> Result<(), String> {
    let kernel = vm_img::Arch::X86_64.kernel();
    if !verified.iter().any(|(name, _)| name == kernel) {
        return Err("put-vm requires an x86_64 guest".into());
    }
    let mut buffer = vec![0; 256 << 10];
    for (name, expected) in verified {
        let path = dir.join(name);
        let failure = |e| format!("put-vm {name}: {e}");
        if !path.symlink_metadata().map_err(failure)?.is_file() {
            return Err(format!("put-vm {name}: expected a regular file"));
        }
        let mut file = File::open(&path).map_err(failure)?;
        let len = file.metadata().map_err(failure)?.len();
        let mut hash = Sha256::new();
        let mut fill = |bytes: &mut [u8]| {
            file.read_exact(bytes).map_err(|_| HalError::Io)?;
            hash.update(bytes);
            Ok(())
        };
        let mut write = || -> Result<(), HalError> {
            let id = match name.as_str() {
                vm_img::ROOT => VM_ROOTFS_EXTENT_ID,
                vm_img::TARGET => VM_TARGET_EXTENT_ID,
                _ if name == kernel || name == vm_img::INITRD => {
                    let key = format!("/vm/{name}");
                    let len = usize::try_from(len).map_err(|_| HalError::InvalidArg)?;
                    return store.stage_put_kv_stream(key.as_bytes(), len, &mut buffer, |_, data| fill(data));
                }
                _ => return Err(HalError::InvalidArg),
            };
            if store.find_extent(id)?.is_some() { store.stage_free_extent(id)?; }
            let extent = store.stage_alloc_extent(id, len, false, EXTENT_KIND_VM_DISK)?;
            let mut off = 0;
            while off < len {
                let n = (len - off).min(buffer.len() as u64) as usize;
                let padded = n.next_multiple_of(STORE_BLOCK_SIZE);
                fill(&mut buffer[..n])?;
                buffer[n..padded].fill(0);
                store.write_extent(&extent, off / BLOCK, &buffer[..padded])?;
                off += n as u64;
            }
            Ok(())
        };
        write().map_err(|e| format!("put-vm {name}: {e:?}"))?;
        if file.read(&mut [0]).map_err(failure)? != 0 || hash.finalize() != *expected {
            return Err(format!("put-vm {name}: changed after verification"));
        }
    }
    let stale = b"/vm/initrd";
    if !verified.iter().any(|(name, _)| name == vm_img::INITRD)
        && store.stat_kv(stale).map_err(|e| format!("stat initrd: {e:?}"))?.is_some() {
        store.stage_delete_kv(stale).map_err(|e| format!("remove initrd: {e:?}"))?;
    }
    store.commit().map_err(|e| format!("commit VM images: {e:?}"))
}

fn put_vm(disk: &mut DiskFile, dir: &Path) -> Result<(), String> {
    let verified = vm_img::verified_artifacts(dir).map_err(|e| format!("verify {}: {e}", dir.display()))?;
    disk.file.try_lock().map_err(|e| format!("lock store: {e}"))?;
    let mut workspace = vec![0; workspace_len(disk.block_count())];
    let store = Store::mount(disk, &mut workspace).map_err(|e| format!("mount store: {e:?}"))?;
    install_vm(store, dir, &verified)
}

/// The CodeDB in one transaction, independent of the pool selection.
fn install_cache<D: BlockDevice>(store: &mut Store<'_, D>, cache: &CodeDb) -> Result<(), String> {
    put_codedb(store, cache).map_err(|e| format!("--jit-cache: store: {e:?}"))
}

pub const MAKE_USAGE: &str = "makepad-kvm owner-pk --owner-key FILE
makepad-kvm make-image --arch x86_64|aarch64 --kernel FILE --out FILE.mkpos.img
    [--owner-key FILE | --kernel-sig FILE] [--uefi-loader FILE] [--app wm|dso]
    [--jit-elf FILE] [--std-bundle FILE] [--git-pack FILE] [--commercial-pack FILE]
    [--pool] [--jit-cache FILE [--jit-codedb FILE] [--jit-slabs FILE] | --prewarm] [--qualification FILE] [--home-mib N]
The owner seed file must be private (0600), 32 raw bytes or 64 hex digits.
Set MAKEPAD_OS_INSTALLER to the makepad-app-makepados-installer executable.";

/// The installer formats MPFS and writes the sparse image. Only the detached signature
/// crosses that boundary. Keep the private key out of both the image and the child process.
struct ImageBuild<'a> {
    installer_args: Vec<&'a str>,
    output: &'a str,
    kernel: &'a str,
    owner_key: Option<&'a str>,
    config: BootConfig<'a>,
}

impl<'a> ImageBuild<'a> {
    fn parse(args: &'a [String]) -> Result<Self, String> {
        let mut options = std::collections::BTreeMap::new();
        let mut installer_args = Vec::new();
        let mut args = args.iter().map(String::as_str);
        while let Some(flag) = args.next() {
            let value = match flag {
                "--prewarm" | "--pool" => "",
                "--arch" | "--kernel" | "--owner-key" | "--kernel-sig" | "--uefi-loader" | "--app"
                | "--jit-elf" | "--std-bundle" | "--git-pack" | "--commercial-pack" | "--jit-cache"
                | "--jit-codedb" | "--jit-slabs" | "--qualification" | "--home-mib" | "--out" => args.next().filter(|v| !v.is_empty() && !v.starts_with("--"))
                    .ok_or_else(|| format!("{flag} needs a value"))?,
                _ => return Err(format!("unknown option {flag}\n{MAKE_USAGE}")),
            };
            if options.insert(flag, value).is_some() { return Err(format!("duplicate {flag}")); }
            if flag != "--owner-key" {
                installer_args.push(flag);
                if !value.is_empty() { installer_args.push(value); }
            }
        }
        let get = |flag: &str| options.get(flag).copied();
        let owner_key = get("--owner-key");
        if owner_key.is_some() && get("--kernel-sig").is_some() { return Err("choose --owner-key or --kernel-sig".into()); }
        if get("--jit-cache").is_some() && get("--prewarm").is_some() { return Err("choose --jit-cache or --prewarm".into()); }
        for flag in ["--jit-codedb", "--jit-slabs"] {
            if get(flag).is_some() && get("--jit-cache").is_none() { return Err(format!("{flag} requires --jit-cache POOL")); }
        }
        let vm = makepad_os_kvm::parse_arch(get("--arch").ok_or(MAKE_USAGE)?)?;
        let arch = match vm { VmArch::Aarch64 => BootArch::Aarch64, VmArch::X86_64 => BootArch::X86_64 };
        let target_tag = vm_target(vm).tag();
        if get("--pool").is_some() && get("--app").is_some_and(|app| app != PoolApp::Wm.id()) {
            return Err("VM pools require --app wm".into());
        }
        let config = BootConfig {
            arch, active_slot: Slot::A, default_app: get("--app").unwrap_or("wm"), target_tag,
            bootargs: if get("--jit-elf").is_some() { "" } else { makepad_os_kvm::KERNEL_ONLY },
            next_picker: false,
        };
        Ok(Self {
            installer_args, output: get("--out").ok_or(MAKE_USAGE)?, kernel: get("--kernel").ok_or(MAKE_USAGE)?,
            owner_key, config,
        })
    }

    fn sign(&self, path: &str) -> Result<([u8; 32], [u8; 64]), String> {
        use makepad_os_core::kernel_verify::{verify_arm64_kernel_image, verify_x86_64_kernel_elf};
        let kernel = std::fs::read(self.kernel).map_err(|e| format!("--kernel: {e}"))?;
        match self.config.arch {
            BootArch::X86_64 => verify_x86_64_kernel_elf(&kernel),
            BootArch::Aarch64 => verify_arm64_kernel_image(&kernel),
        }.map_err(|e| format!("--kernel: {e:?}"))?;
        let config = self.config.toml().map_err(|e| format!("boot config: {e:?}"))?;
        let key = owner_key(path, &self.installer_args)?;
        Ok((key.public_key(), key.sign(&boot_message(&kernel, config.as_bytes()))))
    }
}

fn owner_key(path: &str, inputs: &[&str]) -> Result<SigningKey, String> {
    let file = File::open(path).map_err(|e| format!("--owner-key: {e}"))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.mode() & 0o077 != 0 {
        return Err("--owner-key needs a private regular file (chmod 600)".into());
    }
    for &arg in inputs {
        if std::fs::metadata(arg).is_ok_and(|m| (m.dev(), m.ino()) == (meta.dev(), meta.ino())) {
            return Err("owner key must be separate from image inputs".into());
        }
    }
    // At most a hex key with CRLF, plus one byte to detect trailing input.
    let mut bytes = Vec::with_capacity(67);
    let read = file.take(67).read_to_end(&mut bytes);
    let seed = match bytes.len() {
        32 => bytes.as_slice().try_into().ok(),
        64..=66 => std::str::from_utf8(&bytes).ok().and_then(|s| makepad_os_core::arm64::parse_ota_key(s.trim_end())),
        _ => None,
    };
    bytes.fill(0);
    std::hint::black_box(&bytes);
    read.map_err(|e| format!("--owner-key: {e}"))?;
    let mut seed = seed.ok_or("--owner-key needs a 32-byte Ed25519 seed or 64 hex digits")?;
    let key = SigningKey::from_seed(&seed);
    seed.fill(0);
    std::hint::black_box(&seed);
    Ok(key)
}

fn print_pin(owner: &[u8; 32]) {
    let pin: String = owner.iter().map(|byte| format!("{byte:02x}")).collect();
    println!("MAKEPAD_OWNER_PK={pin}");
}

pub fn owner_pk(args: &[String]) -> Result<i32, String> {
    let [flag, path] = args else { return Err(MAKE_USAGE.into()); };
    if flag != "--owner-key" { return Err(MAKE_USAGE.into()); }
    print_pin(&owner_key(path, &[])?.public_key());
    Ok(0)
}

/// Verify what the installer actually serialized, including its exact TOML bytes.
fn verify_signed_image(path: &str, owner: &[u8; 32], expected: &[u8; 64]) -> Result<(), String> {
    let file = File::open(path).map_err(|e| format!("open built image: {e}"))?;
    file.try_lock_shared().map_err(|e| format!("lock built image: {e}"))?;
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    let disk = HostBuf::map_fd_range(file.as_raw_fd(), 0, len.try_into().map_err(|_| "image too large")?)
        .map_err(|e| format!("map built image: {e}"))?;
    let info = inspect_mkpos_image::<MakepadVolume>(&disk).map_err(|e| format!("inspect built image: {e:?}"))?;
    if info.active_slot != Slot::A { return Err("unexpected active slot on fresh image".into()); }
    verify_signed_volume(&disk[info.makepados], info.arch, owner, expected)
}

fn verify_signed_volume(partition: &[u8], arch: BootArch, owner: &[u8; 32], expected: &[u8; 64]) -> Result<(), String> {
    let files = MakepadVolume::inspect(partition).map_err(|e| format!("read boot files: {e:?}"))?;
    let read = |name: &str| {
        let file = files.iter().find(|f| f.path == name).ok_or_else(|| format!("missing {name}"))?;
        let &[(at, len)] = file.runs.as_slice() else { return Err(format!("fragmented {name}")); };
        partition.get(at as usize..).and_then(|rest| rest.get(..len as usize)).ok_or_else(|| format!("truncated {name}"))
    };
    let kernel = match arch { BootArch::X86_64 => "/boot/kernel-x86_64", BootArch::Aarch64 => "/boot/kernel-aarch64" };
    if read(&format!("{kernel}.sig"))? != expected
        || !verify_boot_signature(owner, read(kernel)?, read("/boot/makepados.toml")?, expected) {
        return Err("image signature does not match the owner, kernel and boot config".into());
    }
    Ok(())
}

pub fn make_image(args: &[String]) -> Result<i32, String> {
    let build = ImageBuild::parse(args)?;
    let installer = std::env::var_os("MAKEPAD_OS_INSTALLER").unwrap_or_else(|| "makepad-app-makepados-installer".into());
    let mut command = std::process::Command::new(installer);
    command.arg("make-image").args(&build.installer_args);
    let signed = build.owner_key.map(|path| build.sign(path)).transpose()?;
    let signature_file = std::env::temp_dir().join(format!("makepad-kernel-{}.sig", std::process::id()));
    if let Some((_, signature)) = signed {
        let mut file = File::create_new(&signature_file).map_err(|e| format!("create detached signature: {e}"))?;
        if let Err(e) = file.write_all(&signature) {
            let _ = std::fs::remove_file(&signature_file);
            return Err(format!("write detached signature: {e}"));
        }
        command.arg("--kernel-sig").arg(&signature_file);
    }
    let status = command.status();
    if signed.is_some() { let _ = std::fs::remove_file(&signature_file); }
    let status = status.map_err(|e| format!("start installer (set MAKEPAD_OS_INSTALLER): {e}"))?;
    if !status.success() { return Err(format!("make-image failed: {status}")); }
    if let Some((owner, signature)) = signed {
        verify_signed_image(build.output, &owner, &signature)?;
        print_pin(&owner);
    }
    Ok(0)
}

/// Store can write unselected blocks before discovering fragmentation, a bad
/// trailer or a full selector transaction. Keep only the writes, in order, and
/// preserve every flush barrier when publishing under the exclusive disk lock.
struct Staged<D> {
    dev: D,
    writes: Vec<(u64, Vec<u8>)>, // empty data marks a flush
    latest: HashMap<u64, (usize, usize)>,
}

impl<D: BlockDevice> Staged<D> {
    fn new(dev: D) -> Self {
        Self { dev, writes: Vec::new(), latest: HashMap::new() }
    }

    fn blocks(&self, start: u64, len: usize) -> Result<usize, HalError> {
        let count = len / STORE_BLOCK_SIZE;
        if len % STORE_BLOCK_SIZE != 0 || start > self.block_count() || count as u64 > self.block_count() - start {
            return Err(HalError::InvalidArg);
        }
        Ok(count)
    }

    fn publish(self) -> Result<D, HalError> {
        let mut dev = self.dev;
        for (block, data) in self.writes {
            if data.is_empty() { dev.flush()?; } else { dev.write_blocks(block, &data)?; }
        }
        Ok(dev)
    }
}

impl<D: BlockDevice> BlockDevice for Staged<D> {
    fn block_count(&self) -> u64 { self.dev.block_count() }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        // Reads of a newly imported pack need no disk I/O. For mixed reads
        // fetch the backing range once, then overlay the staged blocks.
        let count = self.blocks(start, buf.len())?;
        let mut backing = false;
        for i in 0..count {
            let at = i * STORE_BLOCK_SIZE;
            if let Some(&(write, offset)) = self.latest.get(&(start + i as u64)) {
                buf[at..at + STORE_BLOCK_SIZE].copy_from_slice(&self.writes[write].1[offset..offset + STORE_BLOCK_SIZE]);
            } else if !backing {
                self.dev.read_blocks(start + i as u64, &mut buf[at..])?;
                backing = true;
            }
        }
        Ok(())
    }

    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
        let count = self.blocks(start, buf.len())?;
        if buf.is_empty() { return Ok(()); }
        self.writes.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
        let mut data = Vec::new();
        data.try_reserve_exact(buf.len()).map_err(|_| HalError::OutOfMemory)?;
        data.extend_from_slice(buf);
        self.latest.try_reserve(count).map_err(|_| HalError::OutOfMemory)?;
        for i in 0..count {
            self.latest.insert(start + i as u64, (self.writes.len(), i * STORE_BLOCK_SIZE));
        }
        self.writes.push((start, data));
        Ok(())
    }

    fn flush(&mut self) -> Result<(), HalError> {
        self.writes.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
        self.writes.push((0, Vec::new()));
        Ok(())
    }
}

fn update_pool<D: BlockDevice>(dev: D, archive: &[u8], arch: VmArch, format: bool, codedb: Option<&CodeDb>, slabs: Option<&SlabsBundle>) -> Result<(), String> {
    let mut work = vec![0; workspace_len(dev.block_count())];
    let staged = Staged::new(dev);
    let mut store = if format { Store::format(staged, &mut work) } else { Store::mount(staged, &mut work) }
        .map_err(|e| format!("cache store: {e:?}"))?;
    if let Some(db) = codedb { install_cache(&mut store, db)?; }
    let selector = stage_vm_pool(&mut store, archive, arch, slabs, None).map_err(|e| format!("--jit-cache: {e}"))?;
    let dev = store.into_device().publish().map_err(|e| format!("cache publication uncertain, remount before retry: {e:?}"))?;
    let mut store = Store::mount(dev, &mut work).map_err(|e| format!("remount cache: {e:?}"))?;
    let state = inspect_pool_store(&mut store, vm_target(arch).tag(), PoolApp::Wm.id()).map_err(|e| e.to_string())?;
    match state {
        PoolState::Warm { current, previous } if current.tuple == selector.current
            && previous.map(|p| p.tuple) == selector.previous => Ok(()),
        _ => Err("remounted cache does not select the installed pool".into()),
    }
}

// A cold store has no selector from which to infer the primary or CPU class.
// Check the actual boot config and exclusive ownership of the inspected run.
fn check_pool_image(bytes: &[u8], info: &ImageInfo, arch: VmArch) -> Result<(), String> {
    let volume = &bytes[info.makepados.clone()];
    let target = vm_target(arch).tag();
    let cache = format!("/images/cache-{target}.mkpcache");
    let mut config = None;
    for file in MakepadVolume::inspect(volume).map_err(|e| format!("image directory: {e:?}"))? {
        let &[(off, len)] = file.runs.as_slice() else { return Err("fragmented image file".into()); };
        let start = info.makepados.start + off as usize;
        let end = start + len as usize;
        if start < info.cache.end && info.cache.start < end && file.path != cache {
            return Err("wrong VM cache target or overlapping image files".into());
        }
        if file.path == "/boot/makepados.toml" {
            config = std::str::from_utf8(&bytes[start..end]).ok();
        }
    }
    let config = config.ok_or("missing boot config")?;
    if !config.lines().any(|line| line == "default_app = \"wm\"")
        || config.lines().any(|line| !matches!(line.split_once(" = ").map(|(key, _)| key),
            Some("active_slot" | "arch" | "default_app" | "target_tag" | "bootargs" | "boot_next"))) {
        return Err("expected a VM boot config with primary wm".into());
    }
    Ok(())
}

/// Only the inspected .mkpcache extent is writable. Never format a GPT disk
/// as a raw Store or write into the adjacent home.mpfs volume.
pub fn inject_image_cache(config: &VmRunConfig, pack: &str) -> Result<(), String> {
    let path = config.image_path.to_str().ok_or("expected a UTF-8 image path")?;
    let cache = VmCache::read(Path::new(pack), config.arch)?;
    let disk = DiskFile::open(path)?;
    disk.file.try_lock().map_err(|e| format!("lock {path}: {e}"))?;
    let len = disk.file.metadata().map_err(|e| format!("{path}: {e}"))?.len();
    let bytes = HostBuf::map_fd_range(disk.file.as_raw_fd(), 0, len.try_into().map_err(|_| "image too large")?)
        .map_err(|e| format!("map {path}: {e}"))?;
    let info = inspect_mkpos_image::<MakepadVolume>(&bytes)
        .map_err(|e| format!("inspect {path}: {e:?}"))?;
    let arch = match info.arch { BootArch::X86_64 => VmArch::X86_64, BootArch::Aarch64 => VmArch::Aarch64 };
    if arch != config.arch || arch != VmRunConfig::default().arch {
        return Err("--jit-cache: image and runner architectures must match the host".into());
    }
    if matches!(cache, VmCache::Pool(_)) { check_pool_image(&bytes, &info, arch)?; }
    drop(bytes);
    let runs = [(info.cache.start as u64, info.cache.len() as u64)];
    let dev = ExtentBlockDevice::new(disk, &runs).map_err(|e| format!("cache extent: {e:?}"))?;
    let cache = match cache {
        VmCache::Pool(archive) => return update_pool(dev, &archive, arch, false, None, None),
        VmCache::CodeDb(cache) => cache,
    };
    let mut work = vec![0; workspace_len(dev.block_count())];
    let mut store = Store::mount(dev, &mut work).map_err(|e| format!("cache store: {e:?}"))?;
    install_cache(&mut store, &cache)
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

/// The same bundle serves as a Store extent and as the unified image's /boot/std.bundle.
fn pack_std(dir: &str, path: &str, raw_extent: bool) -> Result<(), String> {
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
    if raw_extent {
        std::fs::write(path, &bytes[..len]).map_err(|e| format!("{path}: {e}"))?;
        println!("std bundle: files={} bytes={len}", bundle.len());
        return Ok(());
    }

    let mut disk = DiskFile::open(path)?;
    let mut workspace = vec![0u8; workspace_len(disk.block_count())];
    let mut store = Store::mount(&mut disk, &mut workspace).map_err(|e| format!("store: {e:?}"))?;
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
makepad-kvm disk format <image> [--jit-cache <pack> [--jit-codedb <pack>] [--jit-slabs <slabs.bundle>]]
makepad-kvm disk show <image>
makepad-kvm disk get <image> <key>
makepad-kvm disk put <image> <key> <file>
makepad-kvm disk put-vm <image> <verified-guest-dir>
makepad-kvm disk pack-std <image> <std folder>
makepad-kvm disk pack-std --out-extent <file> <std folder>
makepad-kvm disk pack-git [--repo <dir>] [--manifest <file>] [--profile <name>] (--out <image> [--mount apps] | --out-extent <file>)
makepad-kvm disk boot-slot <image> stage <a|b> <tries>";

fn pack_git_cmd(args: &[&str]) -> Result<(), String> {
    let mut repo = Path::new(".");
    let mut manifest = None;
    let mut profile = None;
    let mut out_image = None;
    let mut out_extent = None;
    let mut mount = git_pack::GitMount::Base;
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
                profile = Some(args[i + 1]);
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
            "--mount" if args.get(i + 1) == Some(&"apps") && mount == git_pack::GitMount::Base => {
                mount = git_pack::GitMount::Apps;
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
        (None, Some(_)) if mount != git_pack::GitMount::Base => return Err("pack-git: --mount apps needs --out <store.img>".into()),
        (None, Some(path)) => (path, true),
        _ => return Err("pack-git: specify exactly one of --out <store.img> and --out-extent <file>".into()),
    };
    let default_manifest = repo.join("os/sparse-manifest.toml");
    let manifest = git_pack::SparseManifest::load(manifest.unwrap_or(&default_manifest))?;
    let profile = profile.unwrap_or_else(|| manifest.default_profile());
    let result = git_pack::build_sparse_git_pack(repo, &manifest, profile)?;
    let location = if raw_extent {
        let bytes = &result.extent_image[..result.extent_byte_len as usize];
        std::fs::write(path, bytes).map_err(|e| format!("{path}: {e}"))?;
        format!("extent_bytes={}", bytes.len())
    } else {
        mount.check_sources(repo, profile, &result)?;
        let mut disk = DiskFile::open(path)?;
        disk.file.try_lock().map_err(|e| format!("lock store: {e}"))?;
        let (start_block, blocks) = git_pack::install_sparse_git_pack(&mut disk, &result, mount)?;
        format!("start_block={start_block} blocks={blocks}")
    };
    println!(
        "git pack: profile={} mode={} head={} root={} std={} files={} source_bytes={} blobs={} trees={} objs={} ofs_deltas={} pack={} idx={} {location}",
        profile,
        if result.real_git_mode { "git" } else { "snapshot" },
        git_pack::oid_to_hex(&result.head_commit_oid),
        git_pack::oid_to_hex(&result.root_tree_oid),
        result.contains_std,
        result.materialized_blobs.len(),
        result.raw_source_bytes,
        result.blob_count,
        result.tree_count,
        result.object_count,
        result.ofs_delta_count,
        result.pack.len(),
        result.idx.len()
    );
    Ok(())
}

/// The files of `disk format`'s `--jit-cache`, `--jit-codedb` and `--jit-slabs`.
fn format_options<'a>(args: &[&'a str]) -> Result<[Option<&'a str>; 3], String> {
    let mut files = [None; 3];
    for pair in args.chunks(2) {
        let &[flag, file] = pair else { return Err(format!("usage:\n{USAGE}")); };
        let Some(at) = ["--jit-cache", "--jit-codedb", "--jit-slabs"].iter().position(|f| *f == flag) else { return Err(format!("usage:\n{USAGE}")); };
        if files[at].replace(file).is_some() { return Err(format!("duplicate {flag}")); }
    }
    Ok(files)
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
        ["format", path, ref rest @ ..] => {
            let [cache, db, slabs] = format_options(rest)?;
            let arch = VmRunConfig::default().arch;
            let cache = cache.map(|p| VmCache::read(Path::new(p), arch)).transpose()?;
            for (flag, file) in [("--jit-codedb", db), ("--jit-slabs", slabs)] {
                if file.is_some() && !matches!(cache, Some(VmCache::Pool(_))) { return Err(format!("{flag} requires --jit-cache POOL")); }
            }
            let db = db.map(|p| read_cache(Path::new(p), arch)).transpose()?;
            let slabs = slabs.map(|p| read_slabs(Path::new(p))).transpose()?;
            let mut disk = DiskFile::open(path)?;
            disk.file.try_lock().map_err(|e| format!("lock {path}: {e}"))?;
            let mut first = [0; STORE_BLOCK_SIZE];
            disk.read_blocks(0, &mut first).map_err(|e| format!("disk header: {e:?}"))?;
            if &first[512..520] == b"EFI PART" || (first[450] == 0xee && first[510..512] == [0x55, 0xaa]) {
                return Err("refusing to format a GPT image as a raw Store".into());
            }
            if let Some(VmCache::Pool(archive)) = cache {
                update_pool(&mut disk, &archive, arch, true, db.as_ref(), slabs.as_ref())?;
            } else {
                let mut workspace = vec![0u8; workspace_len(disk.block_count())];
                let mut store = Store::format(&mut disk, &mut workspace).map_err(|e| format!("format: {e:?}"))?;
                if let Some(VmCache::CodeDb(cache)) = cache { install_cache(&mut store, &cache)?; }
            }
            show(&mut disk)?;
        }
        ["show", path] => show(&mut DiskFile::open(path)?)?,
        ["get", path, key] => get(&mut DiskFile::open(path)?, key)?,
        ["put", path, key, file] => put(&mut DiskFile::open(path)?, key, file)?,
        ["put-vm", path, dir] => put_vm(&mut DiskFile::open(path)?, Path::new(dir))?,
        ["pack-std", path, dir] => pack_std(dir, path, false)?,
        ["pack-std", "--out-extent", path, dir] => pack_std(dir, path, true)?,
        ["pack-git", ref rest @ ..] => pack_git_cmd(rest)?,
        ["boot-slot", path, "stage", slot, tries] => stage(&mut DiskFile::open(path)?, slot, tries)?,
        _ => return Err(format!("usage:\n{USAGE}")),
    }
    Ok(0)
}

#[cfg(test)]
#[path = "../../tools/vm_img/tests/support/mod.rs"]
mod vm_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::{jit_cache_pack::{CODEDB_DIR, RELEASE_SELECTOR_KEY}};
    use std::fs;

    struct Temp(std::path::PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("makepad-{name}-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    #[test]
    fn apps_pack_keeps_root_refs_and_requires_msh() {
        use makepad_os_core::store::{STORE_EXTENT_ID_GIT_PACK, STORE_EXTENT_ID_GIT_PACK_APPS};

        let temp = Temp::new("disk-apps-pack");
        let root = temp.0.join("root");
        let apps = root.join("apps/apps");
        for path in [
            "Cargo.toml", "apps/wm/Cargo.toml", "apps/wm/src/main.rs", "libs/relax/compiler/std/core/lib.rs",
            "libs/devhub/client/src/ask.rs", "libs/app_registry/apps.json", "apps/apps/Cargo.toml", "apps/apps/src/lib.rs",
            "apps/apps/msh/Cargo.toml", "apps/apps/msh/src/main.rs", "apps/apps/msh/src/lib.rs", "apps/apps/msh/src/providers/mod.rs",
        ] {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, path).unwrap();
        }
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sparse-manifest.toml");
        let profiles = git_pack::SparseManifest::load(&manifest).unwrap();
        let path = temp.0.join("store.img");
        let path = path.to_str().unwrap();
        let mut disk = DiskFile::create(path, 1).unwrap();
        let mut work = vec![0; workspace_len(disk.block_count())];
        Store::format(&mut disk, &mut work).unwrap();
        let pack = |repo: &Path, profile: &str, nested: bool| {
            let mut args = vec!["--repo", repo.to_str().unwrap(), "--manifest", manifest.to_str().unwrap(),
                "--profile", profile, "--out", path];
            if nested { args.extend(["--mount", "apps"]); }
            pack_git_cmd(&args)
        };
        let nested = || pack(&apps, "apps-msh", true);
        assert!(nested().unwrap_err().contains("msh/src/providers/devhub.rs"));
        let provider = apps.join("msh/src/providers/devhub.rs");
        fs::write(&provider, "shell\n").unwrap();
        assert!(nested().unwrap_err().contains("base Git pack"));
        assert!(pack(&apps, "apps-msh", false).unwrap_err().contains("--mount apps"));
        assert!(pack(&root, "jit-wm-apps", true).unwrap_err().contains("apps repository"));
        pack(&root, "jit-wm-apps", false).unwrap();
        let base = git_pack::build_sparse_git_pack(&root, &profiles, "jit-wm-apps").unwrap();
        assert!(!base.materialized_blobs.iter().any(|(p, _)| p.starts_with("apps/apps/")));
        nested().unwrap();
        let shell = git_pack::build_sparse_git_pack(&apps, &profiles, "apps-msh").unwrap();
        assert_ne!(base.head_commit_oid, shell.head_commit_oid);
        // A checkout edited after its HEAD was packed must not silently
        // publish the older provider, even if its manifest still matches.
        let git = apps.join(".git");
        let packs = git.join("objects/pack");
        fs::create_dir_all(&packs).unwrap();
        fs::write(packs.join("shell.pack"), &shell.pack).unwrap();
        fs::write(packs.join("shell.idx"), &shell.idx).unwrap();
        fs::write(git.join("HEAD"), git_pack::oid_to_hex(&shell.head_commit_oid)).unwrap();
        fs::write(&provider, "shell\r\n").unwrap();
        assert!(nested().unwrap_err().contains("differs from packed HEAD"));
        fs::write(apps.join(".gitattributes"), "*.rs text eol=crlf\n").unwrap();
        nested().unwrap();
        fs::write(&provider, "updated shell\r\n").unwrap();
        assert!(nested().unwrap_err().contains("differs from packed HEAD"));
        let mut store = Store::mount(&mut disk, &mut work).unwrap();
        for (id, expected) in [(STORE_EXTENT_ID_GIT_PACK, &base), (STORE_EXTENT_ID_GIT_PACK_APPS, &shell)] {
            let extent = store.find_extent(id).unwrap().unwrap();
            let mut bytes = vec![0; extent.block_count as usize * STORE_BLOCK_SIZE];
            store.read_extent(&extent, 0, &mut bytes).unwrap();
            assert_eq!(bytes, expected.extent_image);
        }
        let mut buf = [0; 128];
        let head = format!("{}\n", git_pack::oid_to_hex(&base.head_commit_oid));
        for (key, value) in [("/git/HEAD", "ref: refs/heads/main\n"), ("/git/refs/heads/main", head.as_str()), ("/git/shallow", head.as_str())] {
            let len = store.get_kv(key.as_bytes(), &mut buf).unwrap();
            assert_eq!(&buf[..len], value.as_bytes());
        }
    }

    #[test]
    fn put_vm_publishes_verified_kernel_initrd_and_raw_disks_together() {
        let temp = Temp::new("disk-put-vm");
        let dir = vm_fixture::guest(&temp.0, vm_img::Arch::X86_64, true);
        let path = temp.0.join("store.img");
        let path = path.to_str().unwrap();
        let mut disk = DiskFile::create(path, 8).unwrap();
        let mut work = vec![0; workspace_len(disk.block_count())];
        let generation = Store::format(&mut disk, &mut work).unwrap().mounted_generation();
        let args = ["put-vm", path, dir.to_str().unwrap()].map(String::from);
        assert_eq!(command(&args).unwrap(), 0);
        let mut store = Store::mount(&mut disk, &mut work).unwrap();
        assert_eq!(store.mounted_generation(), generation + 1);
        for name in [vm_img::Arch::X86_64.kernel(), vm_img::INITRD] {
            let key = format!("/vm/{name}");
            let bytes = fs::read(dir.join(name)).unwrap();
            let mut out = vec![0; bytes.len()];
            assert_eq!(store.get_kv(key.as_bytes(), &mut out).unwrap(), bytes.len());
            assert_eq!(out, bytes);
            assert_eq!(makepad_os_core::lz4_boot::is_mkplz4(&out), name != vm_img::INITRD);
        }
        for (name, id) in [(vm_img::ROOT, VM_ROOTFS_EXTENT_ID), (vm_img::TARGET, VM_TARGET_EXTENT_ID)] {
            let bytes = fs::read(dir.join(name)).unwrap();
            let extent = store.find_extent(id).unwrap().unwrap();
            assert_eq!((extent.kind, extent.byte_len), (EXTENT_KIND_VM_DISK, bytes.len() as u64));
            let mut out = vec![0; bytes.len()];
            store.read_extent(&extent, 0, &mut out).unwrap();
            assert_eq!(out, bytes);
        }
    }

    #[test]
    fn vm_replacement_discards_stale_initrd_and_rolls_back_changed_inputs() {
        // Exercise the post-verification handoff with short final blocks.
        let temp = Temp::new("disk-replace-vm");
        let dir = &temp.0;
        let kernel = vm_img::Arch::X86_64.kernel();
        let mut verified = Vec::new();
        for (name, len) in [(vm_img::ROOT, (256 << 10) + 512), (vm_img::TARGET, 4096), (kernel, 128)] {
            let bytes = vec![name.as_bytes()[0]; len];
            fs::write(dir.join(name), &bytes).unwrap();
            verified.push((name.to_owned(), Sha256::digest(&bytes)));
        }
        let mut image = vec![0; 1 << 20];
        let mut work = vec![0; workspace_len(image.len() as u64 / BLOCK)];
        let mut store = Store::format(&mut image[..], &mut work).unwrap();
        store.put_kv(b"/vm/initrd", b"stale").unwrap();
        let old_gen = store.superblock().generation;
        install_vm(store, dir, &verified).unwrap();
        let mut store = Store::mount(&mut image[..], &mut work).unwrap();
        assert_eq!(store.mounted_generation(), old_gen + 1);
        assert!(store.stat_kv(b"/vm/initrd").unwrap().is_none());
        let old = store.find_extent(VM_ROOTFS_EXTENT_ID).unwrap().unwrap();
        assert_eq!(old.byte_len, (256 << 10) + 512);
        let mut last = [1; STORE_BLOCK_SIZE];
        store.read_extent(&old, old.block_count - 1, &mut last).unwrap();
        assert_eq!(last[..512], [b'M'; 512]);
        assert_eq!(last[512..], [0; STORE_BLOCK_SIZE - 512]);
        let next = vec![7; old.byte_len as usize];
        fs::write(dir.join(vm_img::ROOT), &next).unwrap();
        verified[0].1 = Sha256::digest(&next);
        fs::write(dir.join(kernel), [4; 128]).unwrap();
        assert!(install_vm(store, dir, &verified).unwrap_err().contains("changed after verification"));
        let mut store = Store::mount(&mut image[..], &mut work).unwrap();
        assert_eq!(store.mounted_generation(), old_gen + 1);
        assert_eq!(store.find_extent(VM_ROOTFS_EXTENT_ID).unwrap(), Some(old));
        store.read_extent(&old, 0, &mut last).unwrap();
        assert_eq!(last, [b'M'; STORE_BLOCK_SIZE]);
        verified[2].0 = vm_img::Arch::Aarch64.kernel().into();
        assert!(install_vm(store, dir, &verified).unwrap_err().contains("x86_64"));
        verified[2].0 = kernel.into();
        let mut small = vec![0; 32 * STORE_BLOCK_SIZE];
        let store = Store::format(&mut small[..], &mut work).unwrap();
        let generation = store.mounted_generation();
        assert!(install_vm(store, dir, &verified).unwrap_err().contains("NoSpace"));
        assert_eq!(Store::mount(&mut small[..], &mut work).unwrap().mounted_generation(), generation);
    }

    #[test]
    fn signed_image_options_bind_the_exact_config_and_seed_both_caches() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let temp = Temp::new("signed-image");
        let dir = &temp.0;
        let kernel_path = dir.join("kernel");
        let key_path = dir.join("owner");
        let pack_path = dir.join("pool.v3");
        let mut kernel = [0; 128];
        kernel[..4].copy_from_slice(&0x1400_0010u32.to_le_bytes());
        kernel[16..24].copy_from_slice(&16384u64.to_le_bytes());
        kernel[56..60].copy_from_slice(b"ARM\x64");
        fs::write(&kernel_path, kernel).unwrap();
        let mut key_file = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&key_path).unwrap();
        key_file.write_all(&[7; 32]).unwrap();
        let seal = "ab".repeat(32);
        let db_path = dir.join("codedb.bundle");
        let archive = pool_archive(vm_target(VmArch::Aarch64), "wm", 1).0;
        let slabs_path = dir.join("slabs.bundle");
        fs::write(&slabs_path, slabs_of(&archive, VmArch::Aarch64).bytes()).unwrap();
        fs::write(&pack_path, archive).unwrap();
        fs::write(&db_path, CodeDb::encode(&[(format!("{CODEDB_DIR}{seal}/root"), b"root".to_vec())]).unwrap()).unwrap();
        let args = ["--arch", "aarch64", "--kernel", kernel_path.to_str().unwrap(), "--jit-elf", "jit",
            "--jit-cache", pack_path.to_str().unwrap(), "--jit-codedb", db_path.to_str().unwrap(),
            "--jit-slabs", slabs_path.to_str().unwrap(), "--owner-key", key_path.to_str().unwrap(),
            "--out", "disk.mkpos.img"].map(String::from);
        for flag in ["--jit-codedb", "--jit-slabs"] {
            assert_eq!(ImageBuild::parse(&[flag, "file"].map(String::from)).err(), Some(format!("{flag} requires --jit-cache POOL")));
        }
        let build = ImageBuild::parse(&args).unwrap();
        assert!(!build.installer_args.contains(&"--owner-key"));
        assert!(!build.installer_args.contains(&key_path.to_str().unwrap()));
        let (owner, sig) = build.sign(build.owner_key.unwrap()).unwrap();
        assert_eq!(owner, SigningKey::from_seed(&[7; 32]).public_key());
        fs::write(&key_path, format!("{}\n", "07".repeat(32))).unwrap();
        let path = key_path.to_str().unwrap();
        assert_eq!(owner_key(path, &[]).unwrap().public_key(), owner);
        assert!(owner_key(path, &[path]).is_err());
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(owner_key(path, &[]).is_err());
        let config = build.config.toml().unwrap();
        assert!(verify_boot_signature(&owner, &kernel, config.as_bytes(), &sig));
        assert!(!verify_boot_signature(&owner, &kernel, b"altered", &sig));
        let arg = |key| Path::new(build.installer_args.windows(2).find(|arg| arg[0] == key).unwrap()[1]);
        let VmCache::Pool(archive) = VmCache::read(arg("--jit-cache"), VmArch::Aarch64).unwrap() else { panic!() };
        let pack = read_cache(arg("--jit-codedb"), VmArch::Aarch64).unwrap();
        let slabs = read_slabs(arg("--jit-slabs")).unwrap();
        let mut image = vec![0; 64 * STORE_BLOCK_SIZE];
        update_pool(&mut image[..], &archive, VmArch::Aarch64, true, Some(&pack), Some(&slabs)).unwrap();
        let files = [
            ("/boot/kernel-aarch64", &kernel[..]), ("/boot/kernel-aarch64.sig", &sig[..]),
            ("/boot/makepados.toml", config.as_bytes()), ("/images/cache-aarch64-linux-lse.mkpcache", &image[..]),
        ];
        let mut volume = vec![0; MakepadVolume::volume_size(&files).unwrap() as usize];
        MakepadVolume::format(&files, 2048, &mut |at, bytes| {
            volume[at as usize..][..bytes.len()].copy_from_slice(bytes);
            Ok(())
        }).unwrap();
        verify_signed_volume(&volume, build.config.arch, &owner, &sig).unwrap();
        let dir = MakepadVolume::inspect(&volume).unwrap();
        let runs = |path: &str| &dir.iter().find(|f| f.path == path).unwrap().runs;
        volume[runs("/boot/kernel-aarch64")[0].0 as usize + 64] ^= 1;
        assert!(verify_signed_volume(&volume, build.config.arch, &owner, &sig).is_err());
        let dev = ExtentBlockDevice::new(&volume[..], runs("/images/cache-aarch64-linux-lse.mkpcache")).unwrap();
        let mut work = vec![0; workspace_len(64)];
        let mut store = Store::mount(dev, &mut work).unwrap();
        assert_eq!(pack.len(), 1);
        assert!(matches!(inspect_pool_store(&mut store, vm_target(VmArch::Aarch64).tag(), "wm").unwrap(), PoolState::Warm { .. }));
        for (key, value) in pack.files().into_iter().chain(slabs.files()) {
            let mut out = vec![0; value.len()];
            let len = store.get_kv(key.as_bytes(), &mut out).unwrap();
            assert_eq!(&out[..len], value);
        }
        assert!(store.stat_kv(RELEASE_SELECTOR_KEY.as_bytes()).unwrap().is_some());
    }

    use makepad_os_core::{
        jit_cache_pack::{fixture, inspect_archive, ArchiveError, SLABS_DIR},
        jit_manifest::{overlay_hasher, pool_app_digest, pool_app_seal, pristine_pool_source_seal, PackIdentity, SourcePacks, PoolSealInputs,
            PoolTarget, ReleaseQualification},
        mkpos_img::seed_cold_cache_store,
        store::KV_FLAG_TOMBSTONE,
        pool_wire::{record::ABI_A64_LSE, slab::SlabKind, LaunchVerdict, NeverCancel},
    };

    /// An archive of `app` for `target`, and the receipt of a launch from it.
    fn pool_archive(target: PoolTarget, app: &str, revision: u8) -> (Vec<u8>, ReleaseQualification) {
        let inputs = PoolSealInputs {
            app: "wm", target, profile: "release", cpu_features: if target == PoolTarget::Aarch64LinuxLse { ABI_A64_LSE } else { 0 },
            packs: SourcePacks { base: PackIdentity { head: [1; 20], root: [2; 20], idx_trailer: [3; 40] }, commercial: None, apps: None }, std_digest: "std",
            cfgs: &[], binary: [4; 32], codegen_id: [5; 16], front_id: [6; 16], codegen_opts_hash: 1, host_abi: [7; 32],
            overlay_diff_sha256: overlay_hasher().finalize(),
        };
        let mut seal = pool_app_seal(&inputs, &pristine_pool_source_seal(&inputs).unwrap()).unwrap();
        seal.key.app_id_digest = pool_app_digest(app);
        let archive = fixture::archive(target.arch(), &[seal], revision);
        // The root is the header's last field.
        let root = makepad_os_core::pool_wire::v3::Header::decode(&archive).unwrap().root;
        let verdict = LaunchVerdict::parse("relax-pool-launch v1 hit gen=1 required=1 linked=1 missing=0 compiled=0 demand=0 urgent=0 front=ready first_present_us=0 elapsed_us=0").unwrap();
        (archive, ReleaseQualification { seal, root, verdict })
    }

    /// The slabs of `archive`'s apps.
    fn slabs_of(archive: &[u8], arch: VmArch) -> SlabsBundle {
        let info = inspect_archive(archive, vm_target(arch), None, &mut [0; STORE_BLOCK_SIZE], &NeverCancel).unwrap();
        SlabsBundle::open(fixture::slabs(&info)).unwrap()
    }

    #[test]
    fn slabs_of_another_archive_are_refused_before_any_write() {
        for arch in [VmArch::X86_64, VmArch::Aarch64] {
            let archives = [1, 2].map(|revision| pool_archive(vm_target(arch), "wm", revision).0);
            let slabs = archives.each_ref().map(|archive| slabs_of(archive, arch));
            let mut disk = vec![0; 64 * STORE_BLOCK_SIZE];
            seed_cold_cache_store(&mut disk).unwrap();
            let before = disk.clone();
            let mut work = vec![0; workspace_len(64)];
            let mut store = Store::mount(&mut disk[..], &mut work).unwrap();
            // (on the store itself: no staged device hides a write)
            let error = stage_vm_pool(&mut store, &archives[0], arch, Some(&slabs[1]), None).unwrap_err();
            assert_eq!(error.to_string(), "prelinked slabs and pool archive mismatch");
            drop(store);
            assert!(disk == before);
            for format in [false, true] {
                assert!(update_pool(&mut disk[..], &archives[0], arch, format, None, Some(&slabs[1])).is_err());
                assert!(disk == before);
            }
            // Each archive's slabs stay with it, and with it as the previous one.
            for (archive, own) in archives.iter().zip(&slabs) {
                update_pool(&mut disk[..], archive, arch, false, None, Some(own)).unwrap();
                let mut store = Store::mount(&mut disk[..], &mut work).unwrap();
                for (key, value) in own.files() {
                    let mut got = vec![0; value.len()];
                    assert_eq!(store.get_kv(key.as_bytes(), &mut got), Ok(value.len()), "{key}");
                    assert_eq!(got, value, "{key}");
                }
            }
        }
    }

    #[test]
    fn new_slabs_of_the_selected_archive_replace_its_old_ones() {
        let arch = VmArch::X86_64;
        let archive = pool_archive(vm_target(arch), "wm", 1).0;
        let info = inspect_archive(&archive[..], vm_target(arch), None, &mut [0; STORE_BLOCK_SIZE], &NeverCancel).unwrap();
        let bundles = [[1, 2], [3, 4]].map(|keys| SlabsBundle::open(SlabsBundle::encode(&[fixture::slab(SlabKind::Base, keys[0], 0),
            fixture::slab(SlabKind::App, keys[1], keys[0]), fixture::slab_launch(&info.apps[0], info.root(), keys)]).unwrap()).unwrap());
        let mut disk = vec![0; 64 * STORE_BLOCK_SIZE];
        seed_cold_cache_store(&mut disk).unwrap();
        let mut work = vec![0; workspace_len(64)];
        let mut selected = None;
        // (none given: the archive keeps the ones it has)
        for (given, held) in [(Some(0), 0), (Some(1), 1), (None, 1), (Some(0), 0)] {
            let mut store = Store::mount(&mut disk[..], &mut work).unwrap();
            let selector = stage_vm_pool(&mut store, &archive, arch, given.map(|i: usize| &bundles[i]), None).unwrap();
            assert_eq!(*selected.get_or_insert(selector), selector);
            drop(store);
            let mut store = Store::mount(&mut disk[..], &mut work).unwrap();
            let mut keys = Vec::new();
            store.for_each_kv(SLABS_DIR.as_bytes(), |rec| {
                if rec.flags & KV_FLAG_TOMBSTONE == 0 { keys.push(String::from_utf8(rec.key().to_vec()).unwrap()); }
            }).unwrap();
            keys.sort();
            let files = bundles[held].files();
            assert!(keys.iter().eq(files.iter().map(|(key, _)| key)), "{keys:?}");
            for (key, value) in files {
                let mut got = vec![0; value.len()];
                assert_eq!(store.get_kv(key.as_bytes(), &mut got), Ok(value.len()), "{key}");
                assert_eq!(got, value, "{key}");
            }
        }
    }

    #[test]
    fn a_pool_is_not_staged_into_an_open_transaction() {
        let arch = VmArch::X86_64;
        let archive = pool_archive(vm_target(arch), "wm", 1).0;
        let slabs = slabs_of(&archive, arch);
        let mut disk = vec![0; 64 * STORE_BLOCK_SIZE];
        seed_cold_cache_store(&mut disk).unwrap();
        let mut work = vec![0; workspace_len(64)];
        let mut store = Store::mount(&mut disk[..], &mut work).unwrap();
        store.stage_put_kv(b"/etc/pending", b"edit").unwrap();
        for slabs in [Some(&slabs), None] {
            assert_eq!(stage_vm_pool(&mut store, &archive, arch, slabs, None), Err(ArchiveError::Store(HalError::InvalidArg)));
            assert!(store.in_transaction());
            let mut got = [0; 4];
            assert_eq!((store.get_kv(b"/etc/pending", &mut got), &got), (Ok(4), b"edit"));
        }
        drop(store);
        let mut store = Store::mount(&mut disk[..], &mut work).unwrap();
        assert_eq!(store.stat_kv(b"/etc/pending"), Ok(None), "it was never committed");
        store.for_each_kv(SLABS_DIR.as_bytes(), |rec| panic!("{:?}", rec.key())).unwrap();
    }

    #[test]
    fn disk_format_takes_slabs_only_with_a_pool_archive() {
        assert_eq!(format_options(&[]), Ok([None; 3]));
        assert_eq!(format_options(&["--jit-cache", "pool"]), Ok([Some("pool"), None, None]));
        assert_eq!(format_options(&["--jit-cache", "pool", "--jit-slabs", "slabs", "--jit-codedb", "db"]), Ok([Some("pool"), Some("db"), Some("slabs")]));
        for bad in [&["--jit-slabs"][..], &["--jit-cache", "a", "--jit-cache", "b"], &["--slabs", "slabs"]] { assert!(format_options(bad).is_err(), "{bad:?}"); }
        // Refused before the disk is opened.
        let alone = ["format", "/no/such/disk", "--jit-slabs", "slabs"].map(String::from);
        assert_eq!(command(&alone).unwrap_err(), "--jit-slabs requires --jit-cache POOL");
    }

    // KVM has no MPFS dependency. Use a known home payload and require every
    // byte to survive inspection. GPT, EFI, exFAT and Store use the real codecs.
    struct TestVolume;
    impl ImageVolume for TestVolume {
        fn check_home(image: &[u8]) -> Result<(), HalError> {
            if image == [3; STORE_BLOCK_SIZE] { Ok(()) } else { Err(HalError::Corrupt) }
        }
        fn volume_size(files: &[(&str, &[u8])]) -> Result<u64, HalError> {
            MakepadVolume::volume_size(files)
        }
        fn format(files: &[(&str, &[u8])], lba: u64, write: &mut makepad_os_core::mkpos_img::WriteAt<'_>) -> Result<(), HalError> {
            MakepadVolume::format(files, lba, write)
        }
        fn inspect(volume: &[u8]) -> Result<Vec<makepad_os_core::mkpos_img::VolumeFile>, HalError> {
            MakepadVolume::inspect(volume)
        }
    }

    #[test]
    fn vm_pool_updates_only_the_cache_extent_and_keeps_the_previous_generation() {
        use makepad_os_core::mkpos_img::{build_mkpos_image, Kernel, MkposImage};
        for arch in [VmArch::X86_64, VmArch::Aarch64] {
            let target = vm_target(arch);
            let mut cold = vec![0; 64 * STORE_BLOCK_SIZE];
            seed_cold_cache_store(&mut cold).unwrap();
            let config = BootConfig {
                arch: match arch { VmArch::X86_64 => BootArch::X86_64, VmArch::Aarch64 => BootArch::Aarch64 },
                active_slot: Slot::A, default_app: "wm", target_tag: target.tag(), bootargs: "", next_picker: false,
            };
            let image = MkposImage {
                disk_guid: [1; 16], config, kernel: Kernel { bytes: b"kernel", signature: None }, previous: None,
                jit_lz4: b"jit", std_bundle: b"std", git_pack: b"git", commercial_pack: None, boot_x64: Some(b"EFI"),
                boot_aa64: Some(b"loader"), cache_store: &cold, home_mpfs: &[3; STORE_BLOCK_SIZE],
            };
            let mut disk = Vec::new();
            build_mkpos_image::<TestVolume>(&image, |offset, bytes| {
                let start = offset as usize;
                let end = start + bytes.len();
                if disk.len() < end { disk.resize(end, 0); }
                disk[start..end].copy_from_slice(bytes);
                Ok(())
            }).unwrap();
            let info = inspect_mkpos_image::<TestVolume>(&disk).unwrap();
            assert_eq!(info.cache_state.pool, PoolState::Cold);
            check_pool_image(&disk, &info, arch).unwrap();
            let runs = [(info.cache.start as u64, info.cache.len() as u64)];
            let before = disk.clone();
            for revision in 1..=2 {
                let (archive, _) = pool_archive(target, "wm", revision);
                update_pool(ExtentBlockDevice::new(&mut disk[..], &runs).unwrap(), &archive, arch, false, None, None).unwrap();
                assert!(disk[..info.cache.start] == before[..info.cache.start]);
                assert!(disk[info.cache.end..] == before[info.cache.end..]);
                let remount = inspect_mkpos_image::<TestVolume>(&disk).unwrap();
                let PoolState::Warm { current, previous } = remount.cache_state.pool else { panic!() };
                assert_eq!(current.tuple.generation, revision as u64);
                assert_eq!(previous.map(|p| p.tuple.generation), (revision == 2).then_some(1));
                let installed = disk[info.cache.clone()].to_vec();
                update_pool(ExtentBlockDevice::new(&mut disk[..], &runs).unwrap(), &archive, arch, false, None, None).unwrap();
                assert!(disk[info.cache.clone()] == installed);
            }
        }
    }

    #[test]
    fn invalid_or_oversized_pool_never_writes_even_unselected_blocks() {
        for arch in [VmArch::X86_64, VmArch::Aarch64] {
            let target = vm_target(arch);
            let other = if arch == VmArch::X86_64 { PoolTarget::Aarch64LinuxLse } else { PoolTarget::X86_64Linux };
            let mut disk = vec![0; 32 * STORE_BLOCK_SIZE];
            seed_cold_cache_store(&mut disk).unwrap();
            let mut damaged = pool_archive(target, "wm", 1).0;
            *damaged.last_mut().unwrap() ^= 1;
            let bad = [pool_archive(other, "wm", 1).0, pool_archive(PoolTarget::Aarch64LinuxLlsc, "wm", 1).0,
                pool_archive(target, "dso", 1).0, damaged];
            for format in [false, true] {
                for archive in &bad {
                    let before = disk.clone();
                    assert!(update_pool(&mut disk[..], archive, arch, format, None, None).is_err());
                    assert_eq!(disk, before);
                }
            }
            let mut work = vec![0; workspace_len(32)];
            let mut store = Store::mount(&mut disk[..], &mut work).unwrap();
            store.put_kv(b"/keep", &vec![7; 22 * STORE_BLOCK_SIZE]).unwrap();
            let before = disk.clone();
            let archive = pool_archive(target, "wm", 1).0;
            let error = update_pool(&mut disk[..], &archive, arch, false, None, None).unwrap_err();
            assert!(error.contains("NoSpace") || error.contains("space"), "{error}");
            assert_eq!(disk, before);
        }
    }

    #[test]
    fn strict_pool_requires_the_observed_launch_of_this_archive() {
        let arch = VmArch::Aarch64;
        let (archive, receipt) = pool_archive(vm_target(arch), "wm", 1);
        let (_, other) = pool_archive(vm_target(arch), "wm", 2);
        let partial = fixture::archive_with(vm_target(arch).arch(), &[receipt.seal], 1, 16, false);
        let root = inspect_archive(&partial[..], vm_target(arch), None, &mut [0; STORE_BLOCK_SIZE], &NeverCancel).unwrap().root();
        let seed = |bytes: &[u8], q| {
            let mut disk = vec![0; 32 * STORE_BLOCK_SIZE];
            let mut work = vec![0; workspace_len(32)];
            let mut store = Store::format(&mut disk[..], &mut work).unwrap();
            stage_vm_pool(&mut store, bytes, arch, None, Some(q))
        };
        let of_partial = ReleaseQualification { root, ..receipt };
        assert!(seed(&partial, &of_partial).is_err(), "a body is left to build at O3");
        assert!(seed(&archive, &other).is_err());
        assert_eq!(seed(&archive, &receipt).unwrap().current.generation, 1);
    }

    #[test]
    fn failed_cache_update_leaves_the_previous_generation_mounted() {
        let mut disk = vec![0; 32 * STORE_BLOCK_SIZE];
        let mut work = vec![0; workspace_len(disk.as_slice().block_count())];
        let mut store = Store::format(&mut disk[..], &mut work).unwrap();
        store.put_kv(b"/keep", b"yes").unwrap();
        let seal = "ab".repeat(32);
        let (root, meta) = (format!("{CODEDB_DIR}{seal}/root"), format!("{CODEDB_DIR}{seal}/{seal}.meta"));
        let pack = |root_bytes: &[u8], extra: &[u8]| {
            let mut files = vec![(root.clone(), root_bytes.to_vec())];
            if !extra.is_empty() { files.push((meta.clone(), extra.to_vec())); }
            CodeDb::open(CodeDb::encode(&files).unwrap()).unwrap()
        };
        install_cache(&mut store, &pack(b"old", &[])).unwrap();
        let generation = store.superblock().generation;
        let large = pack(b"new", &vec![1; 32 * STORE_BLOCK_SIZE]);
        assert!(install_cache(&mut store, &large).unwrap_err().contains("NoSpace"));
        let mut store = Store::mount(store.into_device(), &mut work).unwrap();
        assert_eq!(store.superblock().generation, generation);
        for (key, expected) in [(root.as_str(), b"old"), ("/keep", b"yes")] {
            let mut bytes = [0; 3];
            assert_eq!(store.get_kv(key.as_bytes(), &mut bytes).unwrap(), bytes.len());
            assert_eq!(&bytes, expected);
        }
    }
}
