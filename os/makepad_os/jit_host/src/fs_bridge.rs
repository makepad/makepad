//! Host-side bridge connecting `std_shim::mnt` (`/mnt/usb*`), `fs_part::scan_disk`,
//! `driver_pal` (`mkd_blk_*`), and Relax-JIT `fs_*` drivers via `jit::call_jit(fs_dispatch)`.

#![allow(dead_code)]

use crate::driver_mgr::DriverManager;
use crate::driver_pal;
use fs_common::cache::PartitionSlice;
use fs_common::{BlockReader, FsError, FsKind, DEFAULT_CACHE_BYTES};
use fs_part::{scan_disk, DiskProbe};
use makepad_os_core::driver::DriverCap;
use makepad_os_std_shim as shim;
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

/// Handle to one mounted volume under `/mnt/<mount_name>`.
#[derive(Clone, Debug)]
pub struct MountedVolume {
    pub mount_id: u32,
    pub mount_name: String,
    pub blk_handle: u32,
    pub driver_name: String,
    pub fs_kind: FsKind,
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
                blk_handle,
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

/// Cleanly unmounts or hot-unplugs `vol`: detaches the block device first so in-flight reads
/// abort immediately with `-ENODEV`, then drains and tears down the `/mnt` VFS mount.
pub fn detach_volume(vol: &MountedVolume) -> Result<(), i32> {
    driver_pal::unbind_block_device(vol.blk_handle);
    shim::unmount_vfs(vol.mount_id)
}

/// Probes a newly attached block device (`<= 16 KiB` I/O via `fs_part::scan_disk`) and mounts
/// each recognized partition read-only at `/mnt/<dev_prefix>` (superfloppy) or
/// `/mnt/<dev_prefix>p<index>` (GPT/MBR/ISO-hybrid), compiling ONLY the matching FS drivers.
pub fn probe_and_mount_disk<B: BlockReader + Clone + Send + 'static>(
    mgr: &mut DriverManager,
    dev_prefix: &str,
    mut dev: B,
) -> Result<(DiskProbe, Vec<MountedVolume>), String> {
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
        match mount_partition(mgr, &mount_name, part.fs_kind, Box::new(slice), DEFAULT_CACHE_BYTES) {
            Ok(vol) => mounted.push(vol),
            Err(e) => println!("[fs-bridge] skip /mnt/{mount_name}: {e}"),
        }
    }
    Ok((probe, mounted))
}
