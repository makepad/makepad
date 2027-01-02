//! Trusted host-bridge crate for on-demand Relax-JIT filesystem drivers.
//!
//! Lazy-loaded once on the first USB filesystem mount (`DriverManager::ensure_fs_runtime`)
//! with `deps = ["fs_common"]`. Safe-Rust (`#![forbid(unsafe_code)]`) filesystem drivers
//! (`fs_fat`, `fs_exfat`, `fs_ext`, `fs_ntfs`, `fs_iso9660`) call [`register_fs`] in their
//! `driver_probe()` and [`unregister_fs`] in their `driver_remove()`.
//!
//! Because `register_fs::<F>` builds a plain function-pointer [`FsOpsTable`] directly
//! referencing every monomorphized method trampoline of `F`, `jit::precompile_o3_from`
//! compiles 100% of the driver at O3 ahead of time and caches it in `/cache/relax`.

use fs_common::cache::BlockCache;
use fs_common::path::resolve_path;
use fs_common::{
    BlockReader, FileKind, FsDirEntry, FsError, FsKind, FsStat, FsStatVfs, ReadOnlyFs,
};
use std::sync::{Arc, Mutex};

extern "C" {
    fn mkd_blk_read(handle: u32, start_lba: u64, dst: *mut u8, len: usize) -> i32;
    fn mkd_fs_register_kind(fs_kind_tag: u32) -> i32;
    fn mkd_fs_unregister_kind(fs_kind_tag: u32) -> i32;
}

pub const FS_ABI_VERSION: u32 = 1;
const MAX_FS_KINDS: usize = 16;
const MAX_INSTANCES: usize = 64;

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
#[derive(Clone, Copy)]
pub struct RawFsStat {
    pub ino: u64,
    pub size: u64,
    pub blocks_512: u64,
    pub atime_sec: i64,
    pub mtime_sec: i64,
    pub ctime_sec: i64,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub kind: u8,
    pub _pad: [u8; 7],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawFsStatVfs {
    pub block_size: u64,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub total_inodes: u64,
    pub free_inodes: u64,
    pub max_name_len: u32,
    pub fs_kind: u32,
    pub read_only: u8,
    pub label_len: u8,
    pub label: [u8; 62],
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

/// Safe block reader backed by the host PAL's capability-checked `mkd_blk_read`.
pub struct PalBlockReader {
    handle: u32,
    sector_size: u32,
    sector_count: u64,
}

impl BlockReader for PalBlockReader {
    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn sector_count(&self) -> u64 {
        self.sector_count
    }

    fn read_sectors(&mut self, start_lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        if buf.is_empty() {
            return Ok(());
        }
        let rc = unsafe { mkd_blk_read(self.handle, start_lba, buf.as_mut_ptr(), buf.len()) };
        if rc == 0 {
            Ok(())
        } else {
            Err(FsError::from_i32(rc))
        }
    }
}

#[derive(Clone, Copy)]
struct FsOpsTable {
    mount: fn(BlockCache<PalBlockReader>) -> Result<*mut (), FsError>,
    unmount: fn(*mut ()),
    kind: fn(*mut ()) -> FsKind,
    root_ino: fn(*mut ()) -> u64,
    lookup: fn(*mut (), u64, &str) -> Result<FsStat, FsError>,
    stat: fn(*mut (), u64) -> Result<FsStat, FsError>,
    read_dir: fn(*mut (), u64, u64, usize, &mut Vec<FsDirEntry>) -> Result<u64, FsError>,
    open_file: fn(*mut (), u64) -> Result<u64, FsError>,
    read_file: fn(*mut (), u64, u64, &mut [u8]) -> Result<usize, FsError>,
    close_file: fn(*mut (), u64),
    read_link: fn(*mut (), u64, &mut Vec<u8>) -> Result<(), FsError>,
    statfs: fn(*mut ()) -> Result<FsStatVfs, FsError>,
    resolve: fn(*mut (), &str, bool) -> Result<FsStat, FsError>,
}

struct MountedInstance {
    ptr: *mut (),
    ops: FsOpsTable,
}

unsafe impl Send for MountedInstance {}

static FACTORIES: Mutex<[Option<FsOpsTable>; MAX_FS_KINDS]> = Mutex::new([None; MAX_FS_KINDS]);
static INSTANCES: Mutex<Vec<Option<Arc<Mutex<Option<MountedInstance>>>>>> = Mutex::new(Vec::new());

fn trampoline_mount<F: ReadOnlyFs<PalBlockReader> + 'static>(
    dev: BlockCache<PalBlockReader>,
) -> Result<*mut (), FsError> {
    let fs = F::mount(dev)?;
    Ok(Box::into_raw(Box::new(fs)) as *mut ())
}

fn trampoline_unmount<F: ReadOnlyFs<PalBlockReader> + 'static>(ptr: *mut ()) {
    if !ptr.is_null() {
        unsafe { drop(Box::from_raw(ptr as *mut F)) };
    }
}

fn trampoline_kind<F: ReadOnlyFs<PalBlockReader> + 'static>(ptr: *mut ()) -> FsKind {
    let fs = unsafe { &*(ptr as *const F) };
    fs.kind()
}

fn trampoline_root_ino<F: ReadOnlyFs<PalBlockReader> + 'static>(ptr: *mut ()) -> u64 {
    let fs = unsafe { &*(ptr as *const F) };
    fs.root_ino()
}

fn trampoline_lookup<F: ReadOnlyFs<PalBlockReader> + 'static>(
    ptr: *mut (),
    dir_ino: u64,
    name: &str,
) -> Result<FsStat, FsError> {
    let fs = unsafe { &mut *(ptr as *mut F) };
    fs.lookup(dir_ino, name)
}

fn trampoline_stat<F: ReadOnlyFs<PalBlockReader> + 'static>(
    ptr: *mut (),
    ino: u64,
) -> Result<FsStat, FsError> {
    let fs = unsafe { &mut *(ptr as *mut F) };
    fs.stat(ino)
}

fn trampoline_read_dir<F: ReadOnlyFs<PalBlockReader> + 'static>(
    ptr: *mut (),
    dir_ino: u64,
    offset: u64,
    max_entries: usize,
    out: &mut Vec<FsDirEntry>,
) -> Result<u64, FsError> {
    let fs = unsafe { &mut *(ptr as *mut F) };
    fs.read_dir(dir_ino, offset, max_entries, out)
}

fn trampoline_open_file<F: ReadOnlyFs<PalBlockReader> + 'static>(
    ptr: *mut (),
    ino: u64,
) -> Result<u64, FsError> {
    let fs = unsafe { &mut *(ptr as *mut F) };
    fs.open_file(ino)
}

fn trampoline_read_file<F: ReadOnlyFs<PalBlockReader> + 'static>(
    ptr: *mut (),
    handle: u64,
    offset: u64,
    dst: &mut [u8],
) -> Result<usize, FsError> {
    let fs = unsafe { &mut *(ptr as *mut F) };
    fs.read_file(handle, offset, dst)
}

fn trampoline_close_file<F: ReadOnlyFs<PalBlockReader> + 'static>(ptr: *mut (), handle: u64) {
    let fs = unsafe { &mut *(ptr as *mut F) };
    fs.close_file(handle);
}

fn trampoline_read_link<F: ReadOnlyFs<PalBlockReader> + 'static>(
    ptr: *mut (),
    ino: u64,
    out: &mut Vec<u8>,
) -> Result<(), FsError> {
    let fs = unsafe { &mut *(ptr as *mut F) };
    fs.read_link(ino, out)
}

fn trampoline_statfs<F: ReadOnlyFs<PalBlockReader> + 'static>(
    ptr: *mut (),
) -> Result<FsStatVfs, FsError> {
    let fs = unsafe { &mut *(ptr as *mut F) };
    fs.statfs()
}

fn trampoline_resolve<F: ReadOnlyFs<PalBlockReader> + 'static>(
    ptr: *mut (),
    rel_path: &str,
    follow_final: bool,
) -> Result<FsStat, FsError> {
    let fs = unsafe { &mut *(ptr as *mut F) };
    resolve_path(fs, rel_path, follow_final)
}

/// Registers safe filesystem driver `F` for each `FsKind` in `kinds`.
pub fn register_fs<F: ReadOnlyFs<PalBlockReader> + 'static>(kinds: &[FsKind]) -> bool {
    let table = FsOpsTable {
        mount: trampoline_mount::<F>,
        unmount: trampoline_unmount::<F>,
        kind: trampoline_kind::<F>,
        root_ino: trampoline_root_ino::<F>,
        lookup: trampoline_lookup::<F>,
        stat: trampoline_stat::<F>,
        read_dir: trampoline_read_dir::<F>,
        open_file: trampoline_open_file::<F>,
        read_file: trampoline_read_file::<F>,
        close_file: trampoline_close_file::<F>,
        read_link: trampoline_read_link::<F>,
        statfs: trampoline_statfs::<F>,
        resolve: trampoline_resolve::<F>,
    };
    let mut reg = FACTORIES.lock().unwrap_or_else(|e| e.into_inner());
    let mut ok = true;
    for &k in kinds {
        let tag = k as u32;
        if tag == 0 || (tag as usize) >= MAX_FS_KINDS {
            ok = false;
            continue;
        }
        reg[tag as usize] = Some(table);
        if unsafe { mkd_fs_register_kind(tag) } != 0 {
            ok = false;
        }
    }
    ok
}

/// Unregisters each `FsKind` in `kinds` (called from `driver_remove`).
pub fn unregister_fs(kinds: &[FsKind]) {
    let mut reg = FACTORIES.lock().unwrap_or_else(|e| e.into_inner());
    for &k in kinds {
        let tag = k as u32;
        if tag > 0 && (tag as usize) < MAX_FS_KINDS {
            reg[tag as usize] = None;
            unsafe {
                let _ = mkd_fs_unregister_kind(tag);
            }
        }
    }
}

fn to_raw_stat(st: FsStat) -> RawFsStat {
    RawFsStat {
        ino: st.ino,
        size: st.size,
        blocks_512: st.blocks_512,
        atime_sec: st.atime_sec,
        mtime_sec: st.mtime_sec,
        ctime_sec: st.ctime_sec,
        mode: st.mode,
        nlink: st.nlink,
        uid: st.uid,
        gid: st.gid,
        kind: st.kind as u8,
        _pad: [0; 7],
    }
}

fn to_raw_statvfs(sv: FsStatVfs) -> RawFsStatVfs {
    let mut label = [0u8; 62];
    let bytes = sv.label.as_bytes();
    let n = bytes.len().min(62);
    label[..n].copy_from_slice(&bytes[..n]);
    RawFsStatVfs {
        block_size: sv.block_size,
        total_blocks: sv.total_blocks,
        free_blocks: sv.free_blocks,
        total_inodes: sv.total_inodes,
        free_inodes: sv.free_inodes,
        max_name_len: sv.max_name_len,
        fs_kind: sv.kind as u32,
        read_only: u8::from(sv.read_only),
        label_len: n as u8,
        label,
    }
}

fn write_raw_stat(req: &mut FsCallReq, st: FsStat) -> Result<(), FsError> {
    if req.out_ptr.is_null() || req.out_cap < core::mem::size_of::<RawFsStat>() {
        return Err(FsError::InvalidArg);
    }
    unsafe { (req.out_ptr as *mut RawFsStat).write(to_raw_stat(st)) };
    Ok(())
}

fn get_instance(id: u32) -> Result<Arc<Mutex<Option<MountedInstance>>>, FsError> {
    if id == 0 {
        return Err(FsError::InvalidArg);
    }
    let table = INSTANCES.lock().unwrap_or_else(|e| e.into_inner());
    table
        .get((id - 1) as usize)
        .and_then(|s| s.clone())
        .ok_or(FsError::DeviceGone)
}

fn dispatch_inner(req: &mut FsCallReq) -> Result<(), FsError> {
    if req.abi_version != FS_ABI_VERSION {
        return Err(FsError::InvalidArg);
    }
    match req.op {
        x if x == FsOp::Mount as u32 => {
            let kind_tag = req.arg0 as usize;
            let ops = {
                let reg = FACTORIES.lock().unwrap_or_else(|e| e.into_inner());
                if kind_tag == 0 || kind_tag >= MAX_FS_KINDS {
                    return Err(FsError::Unsupported);
                }
                reg[kind_tag].ok_or(FsError::Unsupported)?
            };
            let reader = PalBlockReader {
                handle: req.arg1 as u32,
                sector_size: req.arg2 as u32,
                sector_count: req.arg3,
            };
            let cache = BlockCache::new(reader, req.arg4 as usize)?;
            let ptr = (ops.mount)(cache)?;
            let _ = (ops.kind)(ptr);
            let root_ino = (ops.root_ino)(ptr);

            let mut table = INSTANCES.lock().unwrap_or_else(|e| e.into_inner());
            let slot_idx = if let Some((idx, slot)) = table.iter_mut().enumerate().find(|(_, s)| s.is_none()) {
                *slot = Some(Arc::new(Mutex::new(Some(MountedInstance { ptr, ops }))));
                idx
            } else if table.len() < MAX_INSTANCES {
                let idx = table.len();
                table.push(Some(Arc::new(Mutex::new(Some(MountedInstance { ptr, ops })))));
                idx
            } else {
                (ops.unmount)(ptr);
                return Err(FsError::TooManyOpen);
            };
            req.ret_u64 = (slot_idx as u64) + 1;
            req.out_u64_b = root_ino;
            Ok(())
        }
        x if x == FsOp::Unmount as u32 => {
            if req.instance_id == 0 {
                return Err(FsError::InvalidArg);
            }
            let entry = {
                let mut table = INSTANCES.lock().unwrap_or_else(|e| e.into_inner());
                table.get_mut((req.instance_id - 1) as usize).and_then(|s| s.take())
            };
            if let Some(arc) = entry {
                let mut guard = arc.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(inst) = guard.take() {
                    (inst.ops.unmount)(inst.ptr);
                }
            }
            Ok(())
        }
        x if x == FsOp::Lookup as u32 => {
            let name_bytes = if req.in_len == 0 {
                &[][..]
            } else if req.in_ptr.is_null() {
                return Err(FsError::InvalidArg);
            } else {
                unsafe { core::slice::from_raw_parts(req.in_ptr, req.in_len) }
            };
            let name = core::str::from_utf8(name_bytes).map_err(|_| FsError::InvalidArg)?;
            let arc = get_instance(req.instance_id)?;
            let guard = arc.lock().unwrap_or_else(|e| e.into_inner());
            let inst = guard.as_ref().ok_or(FsError::DeviceGone)?;
            let st = (inst.ops.lookup)(inst.ptr, req.arg0, name)?;
            write_raw_stat(req, st)
        }
        x if x == FsOp::Stat as u32 => {
            let arc = get_instance(req.instance_id)?;
            let guard = arc.lock().unwrap_or_else(|e| e.into_inner());
            let inst = guard.as_ref().ok_or(FsError::DeviceGone)?;
            let st = (inst.ops.stat)(inst.ptr, req.arg0)?;
            write_raw_stat(req, st)
        }
        x if x == FsOp::ReadDir as u32 => {
            if req.out_ptr.is_null() || req.out_cap < 266 {
                return Err(FsError::InvalidArg);
            }
            let arc = get_instance(req.instance_id)?;
            let guard = arc.lock().unwrap_or_else(|e| e.into_inner());
            let inst = guard.as_ref().ok_or(FsError::DeviceGone)?;
            // Bound requested entries so every returned entry fits cleanly inside `out_cap`.
            let fit_max = (req.out_cap / 266).max(1);
            let max_entries = (req.arg2 as usize).clamp(1, fit_max);
            let mut entries = Vec::new();
            let next_cursor = (inst.ops.read_dir)(inst.ptr, req.arg0, req.arg1, max_entries, &mut entries)?;
            let dst = unsafe { core::slice::from_raw_parts_mut(req.out_ptr, req.out_cap) };
            let mut pos = 0usize;
            for ent in &entries {
                let nb = ent.name.as_bytes();
                let nlen = nb.len().min(255);
                let need = 10 + nlen;
                if pos + need > dst.len() {
                    break;
                }
                dst[pos..pos + 8].copy_from_slice(&ent.ino.to_le_bytes());
                dst[pos + 8] = match ent.kind {
                    FileKind::Regular => 1,
                    FileKind::Dir => 2,
                    FileKind::Symlink => 3,
                    FileKind::Other => 4,
                };
                dst[pos + 9] = nlen as u8;
                dst[pos + 10..pos + need].copy_from_slice(&nb[..nlen]);
                pos += need;
            }
            req.ret_u64 = pos as u64;
            req.out_u64_b = next_cursor;
            Ok(())
        }
        x if x == FsOp::OpenFile as u32 => {
            let arc = get_instance(req.instance_id)?;
            let guard = arc.lock().unwrap_or_else(|e| e.into_inner());
            let inst = guard.as_ref().ok_or(FsError::DeviceGone)?;
            req.ret_u64 = (inst.ops.open_file)(inst.ptr, req.arg0)?;
            Ok(())
        }
        x if x == FsOp::ReadFile as u32 => {
            if req.out_cap > 0 && req.out_ptr.is_null() {
                return Err(FsError::InvalidArg);
            }
            let arc = get_instance(req.instance_id)?;
            let guard = arc.lock().unwrap_or_else(|e| e.into_inner());
            let inst = guard.as_ref().ok_or(FsError::DeviceGone)?;
            let dst = if req.out_cap == 0 {
                &mut [][..]
            } else {
                unsafe { core::slice::from_raw_parts_mut(req.out_ptr, req.out_cap) }
            };
            req.ret_u64 = (inst.ops.read_file)(inst.ptr, req.arg0, req.arg1, dst)? as u64;
            Ok(())
        }
        x if x == FsOp::CloseFile as u32 => {
            let arc = get_instance(req.instance_id)?;
            let guard = arc.lock().unwrap_or_else(|e| e.into_inner());
            let inst = guard.as_ref().ok_or(FsError::DeviceGone)?;
            (inst.ops.close_file)(inst.ptr, req.arg0);
            Ok(())
        }
        x if x == FsOp::ReadLink as u32 => {
            if req.out_cap > 0 && req.out_ptr.is_null() {
                return Err(FsError::InvalidArg);
            }
            let arc = get_instance(req.instance_id)?;
            let guard = arc.lock().unwrap_or_else(|e| e.into_inner());
            let inst = guard.as_ref().ok_or(FsError::DeviceGone)?;
            let mut buf = Vec::new();
            (inst.ops.read_link)(inst.ptr, req.arg0, &mut buf)?;
            let n = buf.len().min(req.out_cap);
            if n > 0 {
                unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), req.out_ptr, n) };
            }
            req.ret_u64 = n as u64;
            Ok(())
        }
        x if x == FsOp::StatFs as u32 => {
            if req.out_ptr.is_null() || req.out_cap < core::mem::size_of::<RawFsStatVfs>() {
                return Err(FsError::InvalidArg);
            }
            let arc = get_instance(req.instance_id)?;
            let guard = arc.lock().unwrap_or_else(|e| e.into_inner());
            let inst = guard.as_ref().ok_or(FsError::DeviceGone)?;
            let sv = (inst.ops.statfs)(inst.ptr)?;
            unsafe { (req.out_ptr as *mut RawFsStatVfs).write(to_raw_statvfs(sv)) };
            Ok(())
        }
        x if x == FsOp::Resolve as u32 => {
            let rel_bytes = if req.in_len == 0 {
                &[][..]
            } else if req.in_ptr.is_null() {
                return Err(FsError::InvalidArg);
            } else {
                unsafe { core::slice::from_raw_parts(req.in_ptr, req.in_len) }
            };
            let rel = core::str::from_utf8(rel_bytes).map_err(|_| FsError::InvalidArg)?;
            let arc = get_instance(req.instance_id)?;
            let guard = arc.lock().unwrap_or_else(|e| e.into_inner());
            let inst = guard.as_ref().ok_or(FsError::DeviceGone)?;
            let st = (inst.ops.resolve)(inst.ptr, rel, req.arg0 != 0)?;
            write_raw_stat(req, st)
        }
        _ => Err(FsError::InvalidArg),
    }
}

/// Single `call_jit` entry point invoked by `relax_host::fs_bridge` with a `*mut FsCallReq`.
pub fn fs_dispatch(req_ptr: u64) -> u64 {
    if req_ptr == 0 {
        return 1;
    }
    let req = unsafe { &mut *(req_ptr as *mut FsCallReq) };
    match dispatch_inner(req) {
        Ok(()) => {
            req.status = 0;
            0
        }
        Err(e) => {
            req.status = e as i32;
            1
        }
    }
}
