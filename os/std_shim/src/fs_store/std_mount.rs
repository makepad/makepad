//! `/std` from the `MKPSTD01` bundle, for images whose Git pack carries no std.

use super::*;

pub(super) static STD_ONCE: Racy<c_int> = Racy::new(0);
pub(super) static STD_BUNDLE: Racy<Option<Bundle<'static>>> = Racy::new(None);

/// Reads the bundle from its extent into memory of its own. A store without one, or one that
/// does not check out, leaves `/std` absent.
extern "C" fn load_std_bundle() {
    let table = pal();
    let (mut lba, mut blocks, mut bytes) = (0u64, 0u64, 0u64);
    if (table.store_find_extent)(STORE_EXTENT_ID_STD_BUNDLE, &mut lba, &mut blocks, &mut bytes) != 0 {
        return;
    }
    let len = blocks as usize * STORE_BLOCK_SIZE;
    if len == 0 || bytes as usize > len {
        return;
    }
    let base = (table.vm_map_anon)(0, len, PAL_PROT_READ | PAL_PROT_WRITE, 0) as *mut u8;
    if base.is_null() {
        return;
    }
    unsafe { touch(base, len) };
    let mut at = 0;
    while at < len {
        let piece = (len - at).min(1 << 20);
        let read = (table.store_read_ext)(lba + (at / STORE_BLOCK_SIZE) as u64, unsafe { base.add(at) }, piece);
        if read != 0 {
            let _ = writeln!(crate::Console, "makepad-jit: the standard-library bundle was not read (block {}, error {})", lba + (at / STORE_BLOCK_SIZE) as u64, -read);
            (table.vm_unmap)(base as u64, len);
            return;
        }
        at += piece;
    }
    match Bundle::parse(unsafe { core::slice::from_raw_parts(base, bytes as usize) }) {
        Ok(bundle) => {
            (table.vm_protect)(base as u64, len, PAL_PROT_READ);
            unsafe { *STD_BUNDLE.get() = Some(bundle) };
        }
        Err(_) => {
            let _ = writeln!(crate::Console, "makepad-jit: the standard-library bundle in the store is damaged");
            (table.vm_unmap)(base as u64, len);
        }
    }
}

pub(super) fn std_bundle() -> Option<Bundle<'static>> {
    unsafe {
        pthread_once(STD_ONCE.get(), load_std_bundle);
        *STD_BUNDLE.get()
    }
}
