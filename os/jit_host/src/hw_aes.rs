//! Optional whole-record AES-128-GCM exports for the resident. No Rust ABI or
//! JIT vector support is required. 1 = success, 0 = unavailable, -1 = bad tag.

#[cfg(all(not(test), target_arch = "aarch64"))]
use crate::apple_aes as native;
#[cfg(not(all(not(test), target_arch = "aarch64")))]
#[path = "apple_aes.rs"]
mod native;

#[cfg(test)]
pub(super) fn available() -> bool {
    native::available()
}

#[cfg(not(test))]
pub fn register_symbols() -> Result<(), String> {
    if !native::available() {
        return Ok(());
    }
    for (name, addr) in [
        ("mkp_aes128_gcm_seal_v1", mkp_aes128_gcm_seal_v1 as *const () as usize),
        ("mkp_aes128_gcm_open_v1", mkp_aes128_gcm_open_v1 as *const () as usize),
    ] {
        if !makepad_os_std_shim::register_host_symbol(name, addr) {
            return Err(format!("no host symbol slot for {name}"));
        }
    }
    Ok(())
}

/// # Safety
/// The caller lends 176 expanded key bytes, 12 nonce bytes, AAD and
/// exclusive payload buffers of the indicated lengths and a disjoint
/// 16-byte tag for this call. The tag is writable for seal.
unsafe fn record<const OPEN: bool>(
    keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize,
    data: *mut u8, len: usize, tag: *mut u8,
) -> i32 {
    // SP 800-38D 5.2.1: at most 2^32 - 2 data blocks and a 64-bit AAD bit count.
    if keys.is_null() || nonce.is_null() || aad.is_null() || data.is_null() || tag.is_null()
        || len as u64 > (u32::MAX as u64 - 1) * 16 || aad_len as u64 > u64::MAX / 8 {
        return 0;
    }
    // SAFETY: the caller's buffers are disjoint and valid for this call.
    // The JIT's expanded keys need not share the host's u128 alignment.
    let (keys, nonce, aad, data) = unsafe {
        (keys.cast::<[u128; 11]>().read_unaligned(), &*nonce.cast::<[u8; 12]>(),
         std::slice::from_raw_parts(aad, aad_len), std::slice::from_raw_parts_mut(data, len))
    };
    if OPEN {
        // SAFETY: read-only tag, never modified on open.
        let tag = unsafe { &*tag.cast::<[u8; 16]>() };
        match native::open(&keys, nonce, aad, data, tag) {
            Some(true) => 1,
            Some(false) => -1,
            None => 0,
        }
    } else {
        // SAFETY: seal has exclusive access to the output tag.
        let tag = unsafe { &mut *tag.cast::<[u8; 16]>() };
        i32::from(native::seal(&keys, nonce, aad, data, tag))
    }
}

/// # Safety
/// The buffer contract is that of `record`, with an exclusive output tag.
pub unsafe extern "C" fn mkp_aes128_gcm_seal_v1(
    keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize,
    data: *mut u8, len: usize, tag: *mut u8,
) -> i32 {
    // SAFETY: forwarded unchanged under the same contract.
    unsafe { record::<false>(keys, nonce, aad, aad_len, data, len, tag) }
}

/// # Safety
/// The buffer contract is that of `record`, with a read-only input tag.
pub unsafe extern "C" fn mkp_aes128_gcm_open_v1(
    keys: *const u8, nonce: *const u8, aad: *const u8, aad_len: usize,
    data: *mut u8, len: usize, tag: *const u8,
) -> i32 {
    // SAFETY: OPEN only reads the tag.
    unsafe { record::<true>(keys, nonce, aad, aad_len, data, len, tag.cast_mut()) }
}
