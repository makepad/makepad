//! An open store snapshot belongs to its descriptors and their private file mappings.
use crate::pal;
use makepad_os_core::abi::{StoreKvSnap, PAL_PROT_READ};

pub(crate) struct LazyStored {
    pub handle: u64,
    pub len: u64,
    pub ident: u64,
}

impl Drop for LazyStored {
    fn drop(&mut self) { (pal().store_kv_close)(self.handle); }
}

pub(crate) fn open(path: &[u8]) -> Result<LazyStored, i32> {
    let mut snap = StoreKvSnap::default();
    let rc = (pal().store_kv_open)(path.as_ptr(), path.len(), &mut snap);
    if rc < 0 { return Err(-rc); }
    Ok(LazyStored { handle: snap.handle, len: snap.byte_len, ident: snap.ident })
}

pub(crate) fn stat_ident_result(path: &[u8]) -> Result<Option<(u64, u64)>, i32> {
    let (mut len, mut ident) = (0, 0);
    let rc = (pal().store_kv_stat)(path.as_ptr(), path.len(), &mut len, &mut ident);
    if rc == -crate::ENOENT { Ok(None) } else if rc < 0 { Err(-rc) } else { Ok(Some((len, ident))) }
}

pub(crate) fn stat_ident(path: &[u8]) -> Option<(u64, u64)> {
    stat_ident_result(path).ok().flatten()
}

pub(crate) fn read_at(snap: &LazyStored, off: u64, out: &mut [u8]) -> Result<usize, i32> {
    // Keep a whole-record request intact so the PAL checks its CRC across all I/O chunks.
    let len = out.len().min(snap.len.saturating_sub(off) as usize);
    if len == 0 { return Ok(0); }
    let n = (pal().store_read_kv_range)(snap.handle, off, out.as_mut_ptr(), len);
    if n < 0 { Err(-n as i32) } else { Ok(n as usize) }
}

pub(crate) fn map(snap: &LazyStored, off: u64, len: usize, flags: u32, hint: u64) -> Option<u64> {
    let va = (pal().vm_map_store_kv)(snap.handle, off, len, PAL_PROT_READ, flags, hint);
    (va != 0).then_some(va)
}

pub(crate) fn ino(path: &[u8], ident: u64) -> u64 {
    let hash = path.iter().fold(0xCBF2_9CE4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3));
    // Reserve inode zero without throwing away a bit of every record identity.
    (hash ^ ident.rotate_left(32)).max(1)
}
