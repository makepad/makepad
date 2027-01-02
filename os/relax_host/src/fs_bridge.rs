//! Host-side bridge connecting `std_shim::mnt` (`/mnt/usb*`), `fs_part::scan_disk`,
//! `driver_pal` (`mkd_blk_*`), and Relax-JIT `fs_*` drivers via `jit::call_jit(fs_dispatch)`.

#![allow(dead_code)]

use fs_common::cache::{BlockCache, PartitionSlice};
use fs_common::{BlockReader, BlockWriter, FsError, FsKind, ReadOnlyFs, DEFAULT_CACHE_BYTES};
use fs_part::{scan_disk, DiskProbe, PartitionTableKind, ProbedPartition};
use makepad_os_core::abi::{check_home_io, KernelPalTable, HOME_BLOCK_SIZE};
use makepad_os_core::{gpt, hal::HalError};
#[cfg(not(test))]
use makepad_os_std_shim as shim;
#[cfg(not(test))]
use fs_common::mount_rw;
#[cfg(not(test))]
use shim::flush_persistent_cache as shim_flush;

#[cfg(test)]
extern crate alloc;
#[cfg(test)]
#[path = "../../std_shim/src/fs_store.rs"]
mod fs_store;
#[cfg(test)]
use fs_store::*;
#[cfg(test)]
use fs_store::{flush_persistent_cache as shim_flush, mnt as shim};
#[cfg(test)]
use fs_common::{path, FileKind, FsStat, ReadWriteFs, Rename};
#[cfg(test)]
#[path = "../../drivers/fs/fs_common/src/native.rs"]
mod native;
#[cfg(test)]
use native::mount_rw;

// Native writable drivers transfer ownership to the shim. The legacy JIT ABI
// remains read-only and never gains block write authority.
pub fn mount_mpfs<B: fs_common::BlockWriter + Send + Sync + 'static>(
    path: &str, disk: B, cache_bytes: usize,
) -> Result<u32, i32> {
    let device = fs_common::SectorDevice::new(disk).map_err(FsError::to_errno)?;
    let fs = fs_common::fs_mpfs::Mpfs::mount(device).map_err(|e| FsError::from(e).to_errno())?;
    mount_rw::<B, _>(path, fs, cache_bytes)
}

pub fn mount_exfat_rw<B: BlockWriter + Send + Sync + 'static>(
    path: &str, disk: B, cache_bytes: usize,
) -> Result<u32, i32> {
    let cache = BlockCache::new(disk, cache_bytes).map_err(FsError::to_errno)?;
    let fs = fs_exfat::ExFatFs::mount_rw(cache).map_err(FsError::to_errno)?;
    mount_rw::<B, _>(path, fs, cache_bytes)
}

pub struct PalHomeBlockDevice {
    pal: &'static KernelPalTable,
    blocks: u64,
}

fn io_status(rc: i32) -> Result<(), FsError> {
    if rc == 0 { Ok(()) } else { Err(FsError::from_i32(rc)) }
}

impl PalHomeBlockDevice {
    fn count(&self, lba: u64, len: usize) -> Result<u32, FsError> {
        let n = u32::try_from(len / HOME_BLOCK_SIZE as usize).map_err(|_| FsError::InvalidArg)?;
        check_home_io(self.blocks, lba, n, len).map_err(FsError::from_i32)?;
        Ok(n)
    }
}

impl BlockReader for PalHomeBlockDevice {
    fn sector_size(&self) -> u32 { HOME_BLOCK_SIZE }
    fn sector_count(&self) -> u64 { self.blocks }

    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        let n = self.count(lba, buf.len())?;
        io_status((self.pal.home_block_read)(lba, n, buf.as_mut_ptr(), buf.len()))
    }
}

impl BlockWriter for PalHomeBlockDevice {
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), FsError> {
        let n = self.count(lba, buf.len())?;
        io_status((self.pal.home_block_write)(lba, n, buf.as_ptr(), buf.len()))
    }

    fn flush(&mut self) -> Result<(), FsError> { io_status((self.pal.home_block_flush)()) }
}

#[derive(Debug, PartialEq, Eq)]
pub enum HomeMountOutcome {
    /// No Home partition: `/home` is the Store's.
    Store,
    Mounted(u32),
    /// There is one, and it does not mount: `/home` is read-only and says so.
    Failed(i32),
}

/// MPFS, or the exFAT volume a PC's installer makes. exFAT holds no links or modes, so the
/// Store's `/home` is not moved onto it and stays in the Store.
fn mount_home(mut disk: PalHomeBlockDevice) -> Result<u32, i32> {
    let mut head = vec![0; HOME_BLOCK_SIZE as usize];
    disk.read_sectors(0, &mut head).map_err(FsError::to_errno)?;
    if head[3..11] == *b"EXFAT   " {
        println!("[fs] the Home partition is exFAT");
        mount_exfat_rw("/home", disk, DEFAULT_CACHE_BYTES)
    } else {
        mount_mpfs("/home", disk, DEFAULT_CACHE_BYTES)
    }
}

/// The shim has already opened the Store's `/home`. Its mount transaction imports those records
/// before publishing MPFS. A Home partition that does not mount never leaves them visible:
/// files written there would vanish behind the partition once it mounts again.
pub fn mount_boot_home_if_present(pal: &'static KernelPalTable) -> HomeMountOutcome {
    let (mut size, mut blocks) = (0, 0);
    let rc = (pal.home_block_info)(&mut size, &mut blocks);
    if rc == FsError::DeviceGone as i32 {
        println!("[fs] no Home partition, using Store /home");
        return HomeMountOutcome::Store;
    }
    let result = if rc != 0 {
        Err(-rc)
    } else if size != HOME_BLOCK_SIZE || blocks == 0 {
        Err(FsError::InvalidArg.to_errno())
    } else {
        mount_home(PalHomeBlockDevice { pal, blocks })
    };
    match result {
        Ok(id) => {
            println!("[fs] mounted /home ({blocks} blocks)");
            HomeMountOutcome::Mounted(id)
        }
        Err(e) => {
            println!("[FAIL] the Home partition does not mount (errno {e}): /home is unavailable and read-only");
            let why = format!("The Home partition of this machine could not be mounted (errno {e}).\nIts files were left as they are. Until it mounts again, /home is read-only and nothing is saved.\n");
            if let Err(e) = shim::mount_unavailable("/home", why) { println!("[FAIL] /home is not guarded (errno {e})"); }
            HomeMountOutcome::Failed(e)
        }
    }
}

/// Writes back every open file and mounted volume. Every restart asks for it first: the kernel
/// resets the machine, and it knows only the Store.
pub fn flush_before_restart() -> Result<(), i32> {
    shim_flush().map(|_| ()).inspect_err(|e| println!("[fs] not everything was written before the restart (errno {e})"))
}

/// Handle to one mounted volume under `/mnt/<mount_name>`.
#[derive(Clone, Debug)]
pub struct MountedVolume {
    pub mount_id: u32,
    pub mount_name: String,
    pub blk_handle: Option<u32>,
    pub driver_name: String,
    pub fs_kind: FsKind,
}

/// Native drivers keep their device until the shim has drained operations
/// and synced the volume. A legacy JIT handle is read-only and can be revoked.
pub fn detach_volume(vol: &MountedVolume) -> Result<(), i32> {
    #[cfg(all(feature = "selftest", not(test)))]
    if let Some(handle) = vol.blk_handle { crate::driver_pal::unbind_block_device(handle); }
    shim::unmount_vfs(vol.mount_id)
}

fn probe<B: BlockReader + Clone>(
    dev_prefix: &str, mut dev: B,
    mut mount: impl FnMut(&str, &DiskProbe, &ProbedPartition, PartitionSlice<B>) -> Result<MountedVolume, String>,
) -> Result<(DiskProbe, Vec<MountedVolume>), String> {
    if dev_prefix.is_empty() || !dev_prefix.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
        return Err("invalid device name".into());
    }
    let probe = scan_disk(&mut dev).map_err(|e| format!("fs_part::scan_disk failed: {e:?}"))?;
    let mut mounted = Vec::new();
    for part in &probe.partitions {
        if part.fs_kind == FsKind::Unknown {
            continue;
        }
        let mount_name = if part.index == 0 {
            dev_prefix.to_string()
        } else {
            format!("{dev_prefix}p{}", part.index)
        };
        let slice = match PartitionSlice::new(dev.clone(), part.start_lba, part.sector_count) {
            Ok(s) => s,
            Err(e) => {
                println!("[fs-bridge] skip /mnt/{mount_name}: invalid slice ({e:?})");
                continue;
            }
        };
        match mount(&mount_name, &probe, part, slice) {
            Ok(vol) => mounted.push(vol),
            Err(e) => println!("[fs-bridge] skip /mnt/{mount_name}: {e}"),
        }
    }
    Ok((probe, mounted))
}

fn writable_partition<B: BlockReader>(mut disk: B, probe: &DiskProbe, part: &ProbedPartition) -> bool {
    struct Reader<B>(B);
    impl<B: BlockReader> gpt::LbaRead for Reader<B> {
        fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
            self.0.read_sectors(lba, buf).map_err(|_| HalError::Io)
        }
    }

    let mut scratch = vec![0; 2 * probe.sector_size as usize];
    if probe.table_kind == PartitionTableKind::Gpt {
        let ns = gpt::NsGeometry { lba_count: probe.total_sectors, lba_shift: probe.sector_size.trailing_zeros() as u8 };
        return gpt::verify_basic_data(&mut Reader(disk), &ns, &mut scratch, part.start_lba, part.sector_count).is_ok();
    }
    if disk.read_sectors(0, &mut scratch).is_err() || fs_part::mbr::has_gpt_protective_entry(&scratch)
        || scratch[probe.sector_size as usize..].starts_with(&gpt::GPT_SIGNATURE) { return false; }
    let mut entries = scratch[gpt::MBR_RECORDS_AT..gpt::MBR_SIGNATURE_AT].chunks_exact(gpt::MBR_RECORD_LEN);
    match probe.table_kind {
        // On an unpartitioned volume this area contains VBR boot code.
        // Refuse a plausible MBR entry even if the VBR signature also fits.
        PartitionTableKind::Superfloppy => !entries.any(|e| matches!(e[0], 0 | 0x80) && e[4] != 0 && e[12..16] != [0; 4]),
        // The probe checks primary extents for overlap. Extended chains can
        // omit inaccessible entries and are suitable only for read-only use.
        PartitionTableKind::Mbr => part.mbr_type == 7 && part.start_lba != 0 && part.index <= 4
            && entries.all(|e| !matches!(e[4], 0x05 | 0x0f | 0x85)),
        _ => false,
    }
}

fn mount_exfat_read_only<B: BlockWriter + Send + Sync + 'static>(
    name: &str, kind: FsKind, disk: PartitionSlice<B>,
) -> Result<MountedVolume, String> {
    if kind != FsKind::ExFat { return Err(format!("{kind:?} requires a read-only driver")); }
    let cache = BlockCache::new(disk, DEFAULT_CACHE_BYTES).map_err(|e| format!("{e:?}"))?;
    let fs = fs_exfat::ExFatFs::mount(cache).map_err(|e| format!("{e:?}"))?;
    let mount_id = mount_rw::<PartitionSlice<B>, _>(name, fs, DEFAULT_CACHE_BYTES)
        .map_err(|e| format!("read-only exFAT mount failed (errno {e})"))?;
    println!("[fs] mounted /mnt/{name} (exFAT, read-only)");
    Ok(MountedVolume {
        mount_id, mount_name: name.into(), blk_handle: None, driver_name: "exfat".into(), fs_kind: kind,
    })
}

/// USB and SD attachment share the partition bounds and naming rules. Only
/// exFAT gets native write authority. Other kinds can use the read-only bridge.
pub fn probe_and_mount_disk_rw<B: BlockWriter + Clone + Send + Sync + 'static>(
    dev_prefix: &str, dev: B,
    mut read_only: impl FnMut(&str, FsKind, PartitionSlice<B>) -> Result<MountedVolume, String>,
) -> Result<(DiskProbe, Vec<MountedVolume>), String> {
    probe(dev_prefix, dev, |name, table, part, slice| {
        let kind = part.fs_kind;
        if kind == FsKind::ExFat && writable_partition(slice.clone().into_inner(), table, part) {
            match mount_exfat_rw(name, slice.clone(), DEFAULT_CACHE_BYTES) {
                Ok(mount_id) => {
                    println!("[fs] mounted /mnt/{name} (exFAT, writable)");
                    return Ok(MountedVolume {
                        mount_id, mount_name: name.into(), blk_handle: None,
                        driver_name: "exfat".into(), fs_kind: kind,
                    });
                }
                Err(e) if e == FsError::ReadOnly.to_errno() => {}
                Err(e) => return Err(format!("exFAT mount failed (errno {e})")),
            }
        }
        read_only(name, kind, slice)
    })
}

/// The shim serializes sub-block read/modify/write on each USB device. Use
/// positioned I/O so that partition handles never share a seek position.
#[cfg(not(test))]
pub fn mount_usb_disks() {
    use makepad_os_core::abi::USB_BLK_WRITE_PROTECTED;
    use std::{fs::{File, OpenOptions}, os::unix::fs::{FileExt, OpenOptionsExt}, sync::Arc};

    #[derive(Clone)]
    struct UsbDisk(Arc<File>, u64);

    impl BlockReader for UsbDisk {
        fn sector_size(&self) -> u32 { 512 }
        fn sector_count(&self) -> u64 { self.1 }
        fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
            let at = lba.checked_mul(512).ok_or(FsError::InvalidArg)?;
            self.0.read_exact_at(buf, at).map_err(|_| FsError::Io)
        }
    }

    impl BlockWriter for UsbDisk {
        fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), FsError> {
            let at = lba.checked_mul(512).ok_or(FsError::InvalidArg)?;
            self.0.write_all_at(buf, at).map_err(|_| FsError::Io)
        }
        fn flush(&mut self) -> Result<(), FsError> { self.0.sync_all().map_err(|_| FsError::Io) }
    }

    for (index, info) in crate::usb_bridge::blk_devices().iter().enumerate() {
        let writable = info.flags & USB_BLK_WRITE_PROTECTED == 0;
        let path = format!("/dev/usb-blk{index}");
        // O_EXCL is the shim's explicit opt-in to a writable block descriptor.
        let file = match OpenOptions::new().read(true).write(writable).custom_flags(if writable { 0o200 } else { 0 }).open(&path) {
            Ok(f) => f,
            Err(e) => { println!("[fs] {path}: {e}"); continue; }
        };
        let sectors = match file.metadata() {
            Ok(m) => m.len() / 512,
            Err(e) => { println!("[fs] {path}: {e}"); continue; }
        };
        let disk = UsbDisk(Arc::new(file), sectors);
        let prefix = format!("usb{index}");
        let result = if writable {
            probe_and_mount_disk_rw(&prefix, disk, mount_exfat_read_only)
        } else {
            probe(&prefix, disk, |name, _, part, slice| mount_exfat_read_only(name, part.fs_kind, slice))
        };
        if let Err(e) = result { println!("[fs] {path}: {e}"); }
    }
}

#[cfg(all(feature = "selftest", not(test)))]
pub use legacy::*;

#[cfg(all(feature = "selftest", not(test)))]
mod legacy {
use super::*;
use crate::{driver_mgr::DriverManager, driver_pal};
use makepad_os_core::driver::DriverCap;
use relax_compiler::jit::{self, Unit};
use std::collections::BTreeMap;
use std::sync::Mutex;

pub const FS_ABI_VERSION: u32 = 1;

const EIO: i32 = 5;
const EINVAL: i32 = 22;

#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FsOp {
    Mount = 1,
    Unmount = 2,
    Lookup = 3,
    Stat = 4,
    ReadDir = 5,
    OpenFile = 6,
    ReadFile = 7,
    CloseFile = 8,
    ReadLink = 9,
    StatFs = 10,
    Resolve = 11,
}

#[repr(C)]
pub struct FsCallReq {
    pub abi_version: u32,
    pub op: u32,
    pub instance_id: u32,
    pub status: i32,
    pub arg0: u64,
    pub arg1: u64,
    pub arg2: u64,
    pub arg3: u64,
    pub arg4: u64,
    pub in_ptr: *const u8,
    pub in_len: usize,
    pub out_ptr: *mut u8,
    pub out_cap: usize,
    pub ret_u64: u64,
    pub out_u64_b: u64,
}

const _: () = assert!(core::mem::size_of::<shim::VfsStat>() == 72);
const _: () = assert!(core::mem::size_of::<shim::VfsStatVfs>() == 112);

struct BridgeRegistry {
    kind_to_driver: BTreeMap<u32, String>,
    active_by_driver: BTreeMap<String, usize>,
}

static REGISTRY: Mutex<BridgeRegistry> = Mutex::new(BridgeRegistry {
    kind_to_driver: BTreeMap::new(),
    active_by_driver: BTreeMap::new(),
});

/// Called by `driver_pal::mkd_fs_register_kind` when a JIT FS driver registers a filesystem kind.
pub fn on_driver_register_kind(fs_kind_tag: u32, driver_name: &str) -> i32 {
    if FsKind::from_u32(fs_kind_tag) == FsKind::Unknown {
        return -EINVAL;
    }
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.kind_to_driver.insert(fs_kind_tag, driver_name.to_string());
    0
}

/// Called by `driver_pal::mkd_fs_unregister_kind` when a JIT FS driver unregisters a filesystem kind.
pub fn on_driver_unregister_kind(fs_kind_tag: u32) -> i32 {
    if FsKind::from_u32(fs_kind_tag) == FsKind::Unknown {
        return -EINVAL;
    }
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.kind_to_driver.remove(&fs_kind_tag);
    0
}

/// Number of currently mounted volumes backed by driver `driver_name`.
pub fn active_mounts_for_driver(driver_name: &str) -> usize {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.active_by_driver.get(driver_name).copied().unwrap_or(0)
}

fn inc_active_mount(driver_name: &str) {
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    *reg.active_by_driver.entry(driver_name.to_string()).or_insert(0) += 1;
}

fn dec_active_mount(driver_name: &str) {
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cnt) = reg.active_by_driver.get_mut(driver_name) {
        *cnt = cnt.saturating_sub(1);
        if *cnt == 0 {
            reg.active_by_driver.remove(driver_name);
        }
    }
}

struct BridgeMount {
    unit: *mut Unit,
    dispatch_entry: u64,
    instance_id: u32,
    blk_handle: u32,
    driver_name: String,
}

unsafe impl Send for BridgeMount {}
unsafe impl Sync for BridgeMount {}

fn new_req(op: FsOp, instance_id: u32) -> FsCallReq {
    FsCallReq {
        abi_version: FS_ABI_VERSION,
        op: op as u32,
        instance_id,
        status: 0,
        arg0: 0,
        arg1: 0,
        arg2: 0,
        arg3: 0,
        arg4: 0,
        in_ptr: core::ptr::null(),
        in_len: 0,
        out_ptr: core::ptr::null_mut(),
        out_cap: 0,
        ret_u64: 0,
        out_u64_b: 0,
    }
}

fn map_fs_status(status: i32) -> i32 {
    if status == 0 {
        0
    } else if status == FsError::Corrupt as i32 {
        -EIO
    } else {
        status
    }
}

fn call_jit_fs(unit: *mut Unit, dispatch_entry: u64, driver_name: &str, req: &mut FsCallReq) -> i32 {
    let _scope = driver_pal::DriverScope::enter(driver_name, &[DriverCap::Storage]);
    match unsafe { jit::call_jit(unit, dispatch_entry, req as *mut FsCallReq as u64) } {
        Ok(_) => map_fs_status(req.status),
        Err(panic) => {
            println!("[fs-bridge] driver `{driver_name}` panicked during op {}: {}", req.op, panic.message);
            -EIO
        }
    }
}

extern "C" fn cb_resolve(ctx: *mut u8, rel: *const u8, rel_len: usize, follow: u32, out: *mut shim::VfsStat) -> i32 {
    let m = unsafe { &*(ctx as *const BridgeMount) };
    let mut req = new_req(FsOp::Resolve, m.instance_id);
    req.arg0 = u64::from(follow);
    req.in_ptr = rel;
    req.in_len = rel_len;
    req.out_ptr = out as *mut u8;
    req.out_cap = core::mem::size_of::<shim::VfsStat>();
    call_jit_fs(m.unit, m.dispatch_entry, &m.driver_name, &mut req)
}

extern "C" fn cb_stat_ino(ctx: *mut u8, ino: u64, out: *mut shim::VfsStat) -> i32 {
    let m = unsafe { &*(ctx as *const BridgeMount) };
    let mut req = new_req(FsOp::Stat, m.instance_id);
    req.arg0 = ino;
    req.out_ptr = out as *mut u8;
    req.out_cap = core::mem::size_of::<shim::VfsStat>();
    call_jit_fs(m.unit, m.dispatch_entry, &m.driver_name, &mut req)
}

extern "C" fn cb_read_dir(
    ctx: *mut u8,
    dir_ino: u64,
    cursor: u64,
    max_entries: usize,
    out_buf: *mut u8,
    out_cap: usize,
    out_written: *mut usize,
    out_next: *mut u64,
) -> i32 {
    let m = unsafe { &*(ctx as *const BridgeMount) };
    let mut req = new_req(FsOp::ReadDir, m.instance_id);
    req.arg0 = dir_ino;
    req.arg1 = cursor;
    req.arg2 = max_entries as u64;
    req.out_ptr = out_buf;
    req.out_cap = out_cap;
    let rc = call_jit_fs(m.unit, m.dispatch_entry, &m.driver_name, &mut req);
    if rc == 0 {
        unsafe {
            if !out_written.is_null() {
                *out_written = req.ret_u64 as usize;
            }
            if !out_next.is_null() {
                *out_next = req.out_u64_b;
            }
        }
    }
    rc
}

extern "C" fn cb_open_file(ctx: *mut u8, ino: u64, out_handle: *mut u64) -> i32 {
    let m = unsafe { &*(ctx as *const BridgeMount) };
    let mut req = new_req(FsOp::OpenFile, m.instance_id);
    req.arg0 = ino;
    let rc = call_jit_fs(m.unit, m.dispatch_entry, &m.driver_name, &mut req);
    if rc == 0 && !out_handle.is_null() {
        unsafe { *out_handle = req.ret_u64 };
    }
    rc
}

extern "C" fn cb_read_file(ctx: *mut u8, handle: u64, offset: u64, out: *mut u8, len: usize, out_read: *mut usize) -> i32 {
    let m = unsafe { &*(ctx as *const BridgeMount) };
    let mut req = new_req(FsOp::ReadFile, m.instance_id);
    req.arg0 = handle;
    req.arg1 = offset;
    req.out_ptr = out;
    req.out_cap = len;
    let rc = call_jit_fs(m.unit, m.dispatch_entry, &m.driver_name, &mut req);
    if rc == 0 && !out_read.is_null() {
        unsafe { *out_read = req.ret_u64 as usize };
    }
    rc
}

extern "C" fn cb_close_file(ctx: *mut u8, handle: u64) -> i32 {
    let m = unsafe { &*(ctx as *const BridgeMount) };
    let mut req = new_req(FsOp::CloseFile, m.instance_id);
    req.arg0 = handle;
    call_jit_fs(m.unit, m.dispatch_entry, &m.driver_name, &mut req)
}

extern "C" fn cb_read_link(ctx: *mut u8, ino: u64, out: *mut u8, cap: usize, out_len: *mut usize) -> i32 {
    let m = unsafe { &*(ctx as *const BridgeMount) };
    let mut req = new_req(FsOp::ReadLink, m.instance_id);
    req.arg0 = ino;
    req.out_ptr = out;
    req.out_cap = cap;
    let rc = call_jit_fs(m.unit, m.dispatch_entry, &m.driver_name, &mut req);
    if rc == 0 && !out_len.is_null() {
        unsafe { *out_len = req.ret_u64 as usize };
    }
    rc
}

extern "C" fn cb_statfs(ctx: *mut u8, out: *mut shim::VfsStatVfs) -> i32 {
    let m = unsafe { &*(ctx as *const BridgeMount) };
    let mut req = new_req(FsOp::StatFs, m.instance_id);
    req.out_ptr = out as *mut u8;
    req.out_cap = core::mem::size_of::<shim::VfsStatVfs>();
    call_jit_fs(m.unit, m.dispatch_entry, &m.driver_name, &mut req)
}

extern "C" fn cb_unmount(ctx: *mut u8) -> i32 {
    let m = unsafe { Box::from_raw(ctx as *mut BridgeMount) };
    let mut req = new_req(FsOp::Unmount, m.instance_id);
    let rc = call_jit_fs(m.unit, m.dispatch_entry, &m.driver_name, &mut req);
    driver_pal::unbind_block_device(m.blk_handle);
    dec_active_mount(&m.driver_name);
    rc
}

/// On-demand compiles/loads the matching FS driver for `fs_kind`, mounts `part_dev` through
/// `makepados_fs_api::fs_dispatch`, and registers `/mnt/<mount_name>` read-only in `std_shim`.
pub fn mount_partition(
    mgr: &mut DriverManager,
    mount_name: &str,
    fs_kind: FsKind,
    part_dev: Box<dyn BlockReader + Send>,
    cache_bytes: usize,
) -> Result<MountedVolume, String> {
    let driver_name = mgr.ensure_fs_driver(fs_kind).map_err(|e| e.to_string())?;
    let dispatch_entry = mgr
        .fs_dispatch_entry()
        .ok_or_else(|| "fs_dispatch entry not initialized".to_string())?;
    let unit = mgr.unit_ptr();
    let sector_size = part_dev.sector_size();
    let sector_count = part_dev.sector_count();
    let blk_handle = driver_pal::bind_block_device(part_dev);

    let mut req = new_req(FsOp::Mount, 0);
    req.arg0 = fs_kind as u32 as u64;
    req.arg1 = u64::from(blk_handle);
    req.arg2 = u64::from(sector_size);
    req.arg3 = sector_count;
    req.arg4 = cache_bytes as u64;
    let rc = call_jit_fs(unit, dispatch_entry, &driver_name, &mut req);
    if rc != 0 {
        driver_pal::unbind_block_device(blk_handle);
        return Err(format!("mount `{mount_name}` ({fs_kind:?}) via `{driver_name}` failed: errno {}", -rc));
    }
    let instance_id = req.ret_u64 as u32;
    let bridge = Box::into_raw(Box::new(BridgeMount {
        unit,
        dispatch_entry,
        instance_id,
        blk_handle,
        driver_name: driver_name.clone(),
    }));
    let ops = shim::MountedFsOps {
        ctx: bridge as *mut u8,
        resolve: cb_resolve,
        stat_ino: cb_stat_ino,
        read_dir: cb_read_dir,
        open_file: cb_open_file,
        read_file: cb_read_file,
        close_file: cb_close_file,
        read_link: cb_read_link,
        statfs: cb_statfs,
        unmount: cb_unmount,
    };
    match unsafe { shim::mount_vfs(mount_name, true, &ops) } {
        Ok(mount_id) => {
            inc_active_mount(&driver_name);
            println!("[fs-bridge] mounted /mnt/{mount_name} ({fs_kind:?} via `{driver_name}`)");
            Ok(MountedVolume {
                mount_id,
                mount_name: mount_name.to_string(),
                blk_handle: Some(blk_handle),
                driver_name,
                fs_kind,
            })
        }
        Err(errno) => {
            let m = unsafe { Box::from_raw(bridge) };
            let mut ureq = new_req(FsOp::Unmount, m.instance_id);
            let _ = call_jit_fs(m.unit, m.dispatch_entry, &m.driver_name, &mut ureq);
            driver_pal::unbind_block_device(m.blk_handle);
            Err(format!("std_shim::mount_vfs(`/mnt/{mount_name}`) failed: errno {errno}"))
        }
    }
}

/// Probes a newly attached block device (`<= 16 KiB` I/O via `fs_part::scan_disk`) and mounts
/// each recognized partition read-only at `/mnt/<dev_prefix>` (superfloppy) or
/// `/mnt/<dev_prefix>p<index>` (GPT/MBR/ISO-hybrid), compiling ONLY the matching FS drivers.
pub fn probe_and_mount_disk<B: BlockReader + Clone + Send + 'static>(
    mgr: &mut DriverManager,
    dev_prefix: &str,
    dev: B,
) -> Result<(DiskProbe, Vec<MountedVolume>), String> {
    probe(dev_prefix, dev, |name, _, part, slice| {
        mount_partition(mgr, name, part.fs_kind, Box::new(slice), DEFAULT_CACHE_BYTES)
    })
}
}

#[cfg(test)]
mod bridge_tests {
    use super::*;
    use fs_common::{cache::MemBlockReader, fs_mpfs::{Mpfs, ROOT}, SectorDevice};
    use fs_store::tests::{home, TestFd};
    use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};

    static HOME: Mutex<Option<MemBlockReader>> = Mutex::new(None);
    static FAIL_WRITE: AtomicBool = AtomicBool::new(false);
    static PAL: KernelPalTable = KernelPalTable {
        home_block_info: info, home_block_read: read_home, home_block_write: write_home,
        home_block_flush: flush_home, ..test_env::MOCK_PAL
    };

    extern "C" fn info(size: *mut u32, blocks: *mut u64) -> i32 {
        let disk = HOME.lock().unwrap();
        let Some(disk) = disk.as_ref() else { return -19 };
        // SAFETY: the probe supplies live, disjoint integer outputs.
        unsafe { size.write(disk.sector_size()); blocks.write(disk.sector_count()); }
        0
    }

    extern "C" fn read_home(lba: u64, count: u32, dst: *mut u8, len: usize) -> i32 {
        let mut disk = HOME.lock().unwrap();
        let Some(disk) = disk.as_mut() else { return -19 };
        if let Err(e) = check_home_io(disk.sector_count(), lba, count, len) { return e; }
        // SAFETY: the adapter borrows this output exclusively for the whole call.
        disk.read_sectors(lba, unsafe { std::slice::from_raw_parts_mut(dst, len) }).map_or_else(|e| e as i32, |_| 0)
    }

    extern "C" fn write_home(lba: u64, count: u32, src: *const u8, len: usize) -> i32 {
        let mut disk = HOME.lock().unwrap();
        let Some(disk) = disk.as_mut() else { return -19 };
        if let Err(e) = check_home_io(disk.sector_count(), lba, count, len) { return e; }
        if FAIL_WRITE.swap(false, Ordering::Relaxed) { return -5; }
        // SAFETY: the adapter lends this initialized input for the whole call.
        disk.write_sectors(lba, unsafe { std::slice::from_raw_parts(src, len) }).map_or_else(|e| e as i32, |_| 0)
    }

    extern "C" fn flush_home() -> i32 {
        let mut disk = HOME.lock().unwrap();
        let Some(disk) = disk.as_mut() else { return -19 };
        disk.flush().map_or_else(|e| e as i32, |_| 0)
    }

    fn home_file(name: &str, expected: &[u8]) {
        let file = TestFd::open(name, false, false, false).unwrap().unwrap();
        let mut buf = vec![0; expected.len()];
        file.read(0, &mut buf).unwrap();
        assert_eq!(buf, expected);
    }

    #[test]
    fn boot_home_fallback_retry_migration_and_reset() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(128);
        assert_eq!(mount_boot_home_if_present(&PAL), HomeMountOutcome::Store);
        let source = TestFd::open("Documents/old", true, true, false).unwrap().unwrap();
        source.write(0, b"before").unwrap();
        source.close().unwrap();
        let old = home("Documents/old");
        let alias = home("Documents/alias");
        let attr = c"user.makepad.quarantine";
        // SAFETY: the C strings and both attribute bytes outlive the calls.
        unsafe {
            assert_eq!(chmod(old.as_ptr(), 0o600), 0);
            assert_eq!(setxattr(old.as_ptr(), attr.as_ptr(), b"ab".as_ptr().cast(), 2, 1), 0);
            assert_eq!(symlink(c"old".as_ptr(), alias.as_ptr()), 0);
        }
        let image = MemBlockReader::new(vec![0; 512 * 4096], 4096).unwrap();
        let fs = Mpfs::format(SectorDevice::new(image).unwrap(), [1; 16], "Home").unwrap();
        *HOME.lock().unwrap() = Some(fs.into_device().into_inner());
        FAIL_WRITE.store(true, Ordering::Relaxed);
        assert_eq!(mount_boot_home_if_present(&PAL), HomeMountOutcome::Failed(5));
        assert!(TestFd::open("Documents/old", false, false, false).is_err(), "neither the Store's file nor its absence");
        assert!(TestFd::open("Documents/new", true, true, false).is_err());
        home_file(shim::UNAVAILABLE_NOTE, b"The Home partition of this machine could not be mounted (errno 5).");
        let mounts = shim::list_mounts();
        assert_eq!(mounts.len(), 1);
        shim::unmount_vfs(mounts[0].0).unwrap();
        home_file("Documents/old", b"before");
        let HomeMountOutcome::Mounted(id) = mount_boot_home_if_present(&PAL) else { panic!("mount") };
        home_file("Documents/old", b"before");
        home_file("Documents/alias", b"before");
        let migrated = HOME.lock().unwrap().clone().unwrap();
        let mut fs = Mpfs::mount(SectorDevice::new(migrated).unwrap()).unwrap();
        let documents = fs.lookup(ROOT, "Documents").unwrap().ino;
        assert_eq!(fs.lookup(documents, "old").unwrap().mode & 0o777, 0o600);
        let link = fs.lookup(documents, "alias").unwrap().ino;
        assert_eq!(fs.readlink(link).unwrap(), "old");
        // SAFETY: the two-byte output lives for the whole call.
        unsafe {
            let mut bytes = [0u8; 2];
            assert_eq!(getxattr(old.as_ptr(), attr.as_ptr(), bytes.as_mut_ptr().cast(), bytes.len()), 2);
            assert_eq!(&bytes, b"ab");
        }
        TestFd::remove("Documents/old").unwrap();
        let file = TestFd::open("new", true, true, false).unwrap().unwrap();
        file.write(0, b"durable").unwrap();
        file.sync().unwrap();
        // Inspect exactly the image at reset, before close or eject can write anything else.
        let image = HOME.lock().unwrap().clone().unwrap();
        let mut recovered = Mpfs::mount(SectorDevice::new(image.clone()).unwrap()).unwrap();
        let ino = recovered.lookup(ROOT, "new").unwrap().ino;
        let mut buf = [0; 7];
        assert_eq!(recovered.read(ino, 0, &mut buf), Ok(7));
        assert_eq!(&buf, b"durable");
        drop(file);
        shim::unmount_vfs(id).unwrap();
        home_file("Documents/old", b"before");
        *HOME.lock().unwrap() = Some(image);
        let HomeMountOutcome::Mounted(id) = mount_boot_home_if_present(&PAL) else { panic!("remount") };
        assert!(TestFd::open("Documents/old", false, false, false).unwrap().is_none());
        home_file("new", b"durable");
        shim::unmount_vfs(id).unwrap();
        *HOME.lock().unwrap() = None;
    }

    #[test]
    fn a_file_too_large_for_home_costs_no_other_file_its_data() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(128);
        let image = MemBlockReader::new(vec![0; 512 * 4096], 4096).unwrap();
        let fs = Mpfs::format(SectorDevice::new(image).unwrap(), [1; 16], "Home").unwrap();
        *HOME.lock().unwrap() = Some(fs.into_device().into_inner());
        let HomeMountOutcome::Mounted(id) = mount_boot_home_if_present(&PAL) else { panic!("mount") };
        let large = TestFd::open("large", true, true, false).unwrap().unwrap();
        let refused = large.write(0, &vec![7; 600 * 4096]).and_then(|()| large.sync()).is_err();
        assert!(refused | large.close().is_err(), "the volume holds 512 blocks");
        TestFd::remove("large").unwrap();
        let notes = TestFd::open("notes", true, true, false).unwrap().unwrap();
        notes.write(0, b"durable").unwrap();
        notes.sync().unwrap();
        // The image at a reset, not after a clean unmount.
        let image = HOME.lock().unwrap().clone();
        notes.close().unwrap();
        shim::unmount_vfs(id).unwrap();
        *HOME.lock().unwrap() = image;
        let HomeMountOutcome::Mounted(id) = mount_boot_home_if_present(&PAL) else { panic!("remount") };
        home_file("notes", b"durable");
        assert!(TestFd::open("large", false, false, false).unwrap().is_none());
        shim::unmount_vfs(id).unwrap();
        *HOME.lock().unwrap() = None;
    }

    /// A PC's installer formats exFAT with 512-byte sectors; the kernel serves Home in 4 KiB blocks.
    #[test]
    fn an_exfat_home_mounts_writable_at_home() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        let files = &[("/images/spare", &[0u8; 16384][..])];
        let mut bytes = vec![0; fs_exfat::format::volume_size(files).unwrap() as usize];
        fs_exfat::format::format(files, 0, |off, data| {
            bytes[off as usize..off as usize + data.len()].copy_from_slice(data);
            Ok(())
        }).unwrap();
        bytes.resize(bytes.len().next_multiple_of(4096), 0);
        *HOME.lock().unwrap() = Some(MemBlockReader::new(bytes, 4096).unwrap());
        let HomeMountOutcome::Mounted(id) = mount_boot_home_if_present(&PAL) else { panic!("mount") };
        TestFd::remove("images/spare").unwrap();
        let file = TestFd::open("model", true, true, false).unwrap().unwrap();
        file.write(0, b"weights").unwrap();
        file.sync().unwrap();
        file.close().unwrap();
        shim::unmount_vfs(id).unwrap();
        let HomeMountOutcome::Mounted(id) = mount_boot_home_if_present(&PAL) else { panic!("remount") };
        home_file("model", b"weights");
        // A restart takes the disk as it is then: a file still open is on it, and a write the
        // disk refuses is an error, not a restart.
        let file = TestFd::open("notes", true, true, false).unwrap().unwrap();
        file.write(0, b"unsynced").unwrap();
        assert_eq!(flush_before_restart(), Ok(()));
        let at_reset = HOME.lock().unwrap().clone();
        file.write(0, b"refused!").unwrap();
        FAIL_WRITE.store(true, Ordering::Relaxed);
        assert_eq!(flush_before_restart(), Err(5));
        FAIL_WRITE.store(false, Ordering::Relaxed);
        file.close().unwrap();
        shim::unmount_vfs(id).unwrap();
        *HOME.lock().unwrap() = at_reset;
        let HomeMountOutcome::Mounted(id) = mount_boot_home_if_present(&PAL) else { panic!("remount") };
        home_file("notes", b"unsynced");
        shim::unmount_vfs(id).unwrap();
        *HOME.lock().unwrap() = None;
    }

    #[derive(Clone)]
    struct Removable(Arc<Mutex<MemBlockReader>>, Arc<AtomicBool>);

    impl BlockReader for Removable {
        fn sector_size(&self) -> u32 { 512 }
        fn sector_count(&self) -> u64 { self.0.lock().unwrap().sector_count() }
        fn read_sectors(&mut self, lba: u64, dst: &mut [u8]) -> Result<(), FsError> {
            self.0.lock().unwrap().read_sectors(lba, dst)
        }
    }

    impl BlockWriter for Removable {
        fn write_sectors(&mut self, lba: u64, src: &[u8]) -> Result<(), FsError> {
            self.0.lock().unwrap().write_sectors(lba, src)
        }
        fn flush(&mut self) -> Result<(), FsError> {
            if self.1.swap(false, Ordering::Relaxed) { return Err(FsError::Io); }
            self.0.lock().unwrap().flush()
        }
    }

    #[test]
    fn exfat_writable_probe_and_durable_eject() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        let files = &[("/images/spare", &[0u8; 16384][..])];
        let mut bytes = vec![0; fs_exfat::format::volume_size(files).unwrap() as usize];
        fs_exfat::format::format(files, 0, |off, data| {
            bytes[off as usize..off as usize + data.len()].copy_from_slice(data);
            Ok(())
        }).unwrap();
        let disk = Removable(Arc::new(Mutex::new(MemBlockReader::new(bytes, 512).unwrap())), Arc::default());
        let (_, vols) = probe_and_mount_disk_rw("usb1", disk.clone(), |_, _, _| panic!("unexpected fallback")).unwrap();
        assert_eq!(vols.len(), 1);
        let vol = &vols[0];
        let a = c"/mnt/usb1/a";
        let b = c"/mnt/usb1/b";
        // SAFETY: all paths are static C strings and buffers cover the exact syscall lengths.
        unsafe {
            assert_eq!(unlink(c"/mnt/usb1/images/spare".as_ptr()), 0);
            let fd = open(a.as_ptr(), 0o102, 0o644);
            assert!(fd >= 0);
            assert_eq!(write(fd, b"data".as_ptr().cast(), 4), 4);
            assert_eq!(detach_volume(vol), Err(16));
            assert_eq!(close(fd), 0);
            assert_eq!(rename(a.as_ptr(), b.as_ptr()), 0);
            let fd = open(b.as_ptr(), 0, 0);
            let mut out = [0u8; 4];
            assert_eq!(read(fd, out.as_mut_ptr().cast(), 4), 4);
            assert_eq!(&out, b"data");
            assert_eq!(close(fd), 0);
            assert_eq!(unlink(b.as_ptr()), 0);
        }
        disk.1.store(true, Ordering::Relaxed);
        assert_eq!(detach_volume(vol), Err(5));
        assert!(shim::mount_info().unwrap().iter().any(|m| m.id == vol.mount_id));
        detach_volume(vol).unwrap();
        assert!(shim::list_mounts().is_empty());
        assert_eq!(disk.0.lock().unwrap().data()[106] & 2, 0, "exFAT VolumeDirty cleared");
        let id = mount_exfat_rw("/mnt/usb1", disk.clone(), DEFAULT_CACHE_BYTES).unwrap();
        // SAFETY: b is still a live C string.
        assert_eq!(unsafe { open(b.as_ptr(), 0, 0) }, -1);
        assert_eq!(test_env::last_errno(), 2);
        shim::unmount_vfs(id).unwrap();
        let before = disk.0.lock().unwrap().data().to_vec();
        let (_, vols) = probe("usb1", disk.clone(), |name, _, part, slice| mount_exfat_read_only(name, part.fs_kind, slice)).unwrap();
        assert!(shim::mount_info().unwrap()[0].read_only);
        // SAFETY: a is a live C string.
        assert_eq!(unsafe { open(a.as_ptr(), 0o102, 0o644) }, -1);
        assert_eq!(test_env::last_errno(), 30);
        detach_volume(&vols[0]).unwrap();
        assert_eq!(disk.0.lock().unwrap().data(), before);
    }
}
