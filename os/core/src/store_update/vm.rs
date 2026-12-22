//! A build VM is one staged update. Large disks are split at Store block
//! boundaries because a single KV has a 32-bit length. The final manifest
//! binds every part and boot file to one complete upload.
use super::{B, HalError, OtaRecord, OverlayEdits, Sha256};
use crate::store::{VM_ROOTFS_EXTENT_ID, VM_TARGET_EXTENT_ID};
use alloc::{format, string::String, vec::Vec};

pub const MANIFEST: &str = "disk/manifest";
pub const PART_BYTES: u64 = u32::MAX as u64 / B as u64 * B as u64;
pub const BOOT_FILES: [&str; 3] = ["vm/Image-arm64", "vm/vmlinux", "vm/initrd"];
pub const DISKS: [u64; 2] = [VM_ROOTFS_EXTENT_ID, VM_TARGET_EXTENT_ID];

/// Only named build disks are eligible for replacement.
pub fn part_name(id: u64, offset: u64) -> Option<String> {
    if !DISKS.contains(&id) || offset % B as u64 != 0 { return None; }
    let bytes = id.to_be_bytes();
    Some(format!("disk/{}/{offset:016x}", core::str::from_utf8(&bytes).ok()?))
}

/// Decode a canonical part name to its extent id and byte offset.
pub fn part(item: &str) -> Option<(u64, u64)> {
    let (disk, offset) = item.strip_prefix("disk/")?.split_once('/')?;
    let id = u64::from_be_bytes(disk.as_bytes().try_into().ok()?);
    if !DISKS.contains(&id) || offset.len() != 16
        || !offset.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) { return None; }
    let offset = u64::from_str_radix(offset, 16).ok()?;
    (offset % B as u64 == 0).then_some((id, offset))
}

fn component(item: &str) -> bool {
    BOOT_FILES.contains(&item) || part(item).is_some()
}

impl OtaRecord {
    /// The first root part starts a new set, including when a shorter
    /// replacement omits the previous initrd. Keep unrelated OTA items.
    pub fn replace_vm(&mut self, item: &str) -> bool {
        if part(item) != Some((VM_ROOTFS_EXTENT_ID, 0)) { return false; }
        self.items.retain(|i| i.item != MANIFEST && !component(&i.item));
        true
    }

    pub fn has_vm_boot_files(&self) -> bool {
        self.items.iter().any(|i| BOOT_FILES.contains(&i.item.as_str()))
    }

    /// Payload sent last by the staging client. Sort the fixed-width offsets
    /// so the store can accept retransmission of any individual part.
    pub fn vm_manifest(&self) -> Result<Vec<u8>, HalError> {
        let mut record = Self::new(OverlayEdits::Refuse);
        record.items.extend(self.items.iter().filter(|i| component(&i.item)).cloned());
        record.items.sort_unstable_by(|a, b| a.item.cmp(&b.item));
        let mut ends = [0u64; 2];
        let mut kernels = 0;
        for item in &record.items {
            if item.len == 0 || item.len > u64::from(u32::MAX) { return Err(HalError::Corrupt); }
            if let Some((id, offset)) = part(&item.item) {
                let end = &mut ends[usize::from(id == VM_TARGET_EXTENT_ID)];
                if offset != *end || item.len % B as u64 != 0 { return Err(HalError::Corrupt); }
                *end = offset.checked_add(item.len).ok_or(HalError::Corrupt)?;
            } else if item.item != "vm/initrd" {
                kernels += 1;
            }
        }
        if ends.contains(&0) || kernels != 1 { return Err(HalError::Corrupt); }
        Ok(record.encode())
    }

    /// Check once before draining leases and again before committing at boot.
    pub fn check_vm(&self) -> Result<bool, HalError> {
        if !self.items.iter().any(|i| i.item.starts_with("disk/")) { return Ok(false); }
        let seal = self.items.iter().find(|i| i.item == MANIFEST).ok_or(HalError::NotFound)?;
        let manifest = self.vm_manifest()?;
        if seal.len != manifest.len() as u64 || seal.sha256 != Sha256::digest(&manifest) {
            return Err(HalError::Corrupt);
        }
        Ok(true)
    }
}

/// The offline builder uses 4 KiB ext2 blocks and a volume label equal to
/// the Store extent id. Reject a short, swapped or truncated staged disk.
pub(super) fn whole(id: u64, block: &[u8], len: u64) -> bool {
    let Some(sb) = block.get(1024..2048) else { return false };
    sb[56..58] == 0xef53u16.to_le_bytes() && sb[24..28] == 2u32.to_le_bytes()
        && sb[120..128] == id.to_be_bytes() && sb[128..136] == [0; 8]
        && len == u64::from(u32::from_le_bytes(sb[4..8].try_into().unwrap())) * B as u64
}
