//! Hardware-seeded randomness for the C library and the resident JIT.

use super::{fail, pal, EFAULT, EIO};
use core::ffi::{c_int, c_void};
use makepad_os_core::abi::KernelPalTable;

fn crypto_draw(table: &KernelPalTable, out: *mut u8, len: usize) -> u32 {
    makepad_os_core::hal::getrandom_crypto_status(table.boot_flags, len, || (table.getrandom)(out, len))
}

/// Returns 1 for a complete hardware-seeded draw, 0 otherwise.
///
/// # Safety
/// `out` must be writable for `len` bytes for the duration of this call.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn mkp_getrandom_crypto(out: *mut u8, len: usize) -> u32 {
    crypto_draw(pal(), out, len)
}

fn getentropy_from(table: &KernelPalTable, out: *mut c_void, len: usize) -> c_int {
    if len > 256 { return fail(EIO); }
    if len == 0 { return 0; }
    if out.is_null() || (out as usize).checked_add(len).is_none() { return fail(EFAULT); }
    if crypto_draw(table, out.cast(), len) == 1 { 0 } else { fail(EIO) }
}

/// Fills up to 256 bytes in a single PAL draw.
///
/// # Safety
/// A non-null `out` must be writable for the requested bytes.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn getentropy(out: *mut c_void, len: usize) -> c_int {
    getentropy_from(pal(), out, len)
}

#[cfg(feature = "self-tests")]
#[test]
fn getentropy_requires_a_complete_hardware_seeded_draw() {
    use super::test_env::{last_errno, set_errno, MOCK_PAL};
    use makepad_os_core::abi::BOOT_FLAG_HW_CSPRNG;
    let mut bytes = [0u8; 257];
    let dst = bytes.as_mut_ptr().cast();
    set_errno(17);
    // SAFETY: the empty request touches nothing. The second has a writable buffer.
    unsafe {
        assert_eq!(getentropy(core::ptr::null_mut(), 0), 0);
        assert_eq!(last_errno(), 17);
        assert_eq!(getentropy(dst, 256), -1);
        assert_eq!(last_errno(), EIO);
    }
    let seeded = KernelPalTable { boot_flags: BOOT_FLAG_HW_CSPRNG, ..MOCK_PAL };
    assert_eq!(getentropy_from(&seeded, core::ptr::null_mut(), 1), -1);
    assert_eq!(last_errno(), EFAULT);
    assert_eq!(getentropy_from(&seeded, dst, 257), -1);
    assert_eq!(last_errno(), EIO);
    assert_eq!(bytes, [0; 257]);
    assert_eq!(getentropy_from(&seeded, dst, 256), 0);
    assert_eq!(&bytes[..256], &[0x42; 256]);
    assert_eq!(bytes[256], 0);
    extern "C" fn short(_: *mut u8, len: usize) -> usize { len / 2 }
    let short = KernelPalTable { getrandom: short, ..seeded };
    assert_eq!(getentropy_from(&short, dst, 32), -1);
    assert_eq!(last_errno(), EIO);
}
