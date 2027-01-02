//! The device's OTA key for the settings of an on-device app: `__mkp_ota_key_read` shows it and
//! `__mkp_ota_key_rotate` replaces it with six new words. Both are host symbols of the resident
//! app alone. No network service calls them, and nothing here prints a key.

use makepad_os_core::ota_phrase::{canonicalize_ota_key_text, generate_ota_phrase, OtaKeyText, OTA_KEY_PATHS};

const ENXIO: i32 = 6;
const ERANGE: i32 = 34;

#[cfg(not(test))]
pub(crate) use resident::init;

/// The key in force: the first key file there is, if it holds one.
pub fn held(get: impl Fn(&[u8]) -> Option<Vec<u8>>) -> Option<OtaKeyText> {
    OTA_KEY_PATHS.iter().find_map(|path| canonicalize_ota_key_text(std::str::from_utf8(&get(path)?).ok()?))
}

/// Six new words, once `put` stored them. Without hardware random numbers the old key stays.
pub fn rotate(random: Option<[u8; 16]>, put: impl FnOnce(&[u8], &[u8]) -> i32) -> Result<OtaKeyText, i32> {
    let phrase = generate_ota_phrase(&random.ok_or(-ENXIO)?);
    match put(OTA_KEY_PATHS[0], phrase.as_str().as_bytes()) {
        0 => Ok(phrase),
        rc => Err(rc),
    }
}

/// Writes the text and returns its length. `cap` is checked before a rotation, by [`fits`].
///
/// # Safety
/// `out` is valid for `cap` bytes.
unsafe fn answer(text: &OtaKeyText, out: *mut u8, cap: usize) -> i32 {
    let text = text.as_str().as_bytes();
    if out.is_null() || text.len() > cap { return -ERANGE; }
    // SAFETY: the caller's contract, and the length was checked.
    unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), out, text.len()) };
    text.len() as i32
}

/// Room for either form of key.
fn fits(out: *mut u8, cap: usize) -> bool { !out.is_null() && cap >= 64 }

#[cfg(not(test))]
mod resident {
    use super::{answer, fits, held, rotate, ENXIO, ERANGE};
    use crate::{std_shim as shim, KernelPalTable};
    use makepad_os_core::hal::getrandom_crypto_status;
    use std::sync::OnceLock;

    const EPERM: i32 = 1;
    const ENOENT: i32 = 2;

    struct Device {
        pal: &'static KernelPalTable,
        get: fn(&KernelPalTable, &[u8]) -> Option<Vec<u8>>,
        changed: fn(),
    }

    static DEVICE: OnceLock<Device> = OnceLock::new();

    /// `changed` runs after each rotation.
    pub fn init(pal: &'static KernelPalTable, get: fn(&KernelPalTable, &[u8]) -> Option<Vec<u8>>, changed: fn()) {
        let _ = DEVICE.set(Device { pal, get, changed });
        for (name, addr) in [
            ("__mkp_ota_key_read", __mkp_ota_key_read as *const () as usize),
            ("__mkp_ota_key_rotate", __mkp_ota_key_rotate as *const () as usize),
        ] {
            if !shim::register_host_symbol(name, addr) { eprintln!("[ota-net] no place left to register {name}"); }
        }
    }

    /// A lease's program, or a run of the app that a newer one replaced.
    fn barred() -> bool { crate::retired_apps::is_retired() || shim::set_domain_fs_cap::bound() }

    /// Writes the device's OTA key (six hyphenated words, or 64 hex digits) and returns its
    /// length, or a negative errno: `ENOENT` when the store holds no key
    /// (one from the boot arguments alone is the kernel's), `ERANGE` for less than 64 bytes of
    /// room, `EPERM` for a lease.
    ///
    /// # Safety
    /// `out` is valid for `cap` bytes.
    #[no_mangle]
    pub unsafe extern "C" fn __mkp_ota_key_read(out: *mut u8, cap: usize) -> i32 {
        let _kept = relax_compiler::zone_alloc::kept();
        if barred() { return -EPERM; }
        if !fits(out, cap) { return -ERANGE; }
        let Some(device) = DEVICE.get() else { return -ENXIO };
        match held(|path| (device.get)(device.pal, path)) {
            // SAFETY: the caller's contract.
            Some(text) => unsafe { answer(&text, out, cap) },
            None => -ENOENT,
        }
    }

    /// Replaces the device's OTA key with six new words and writes them as
    /// [`__mkp_ota_key_read`] does. The old key opens no new session or request once this
    /// returns. `EBUSY`: an update is running, ask again; `ENXIO`: no hardware random numbers.
    /// It takes a good part of a second: not for the UI thread.
    ///
    /// # Safety
    /// `out` is valid for `cap` bytes.
    #[no_mangle]
    pub unsafe extern "C" fn __mkp_ota_key_rotate(out: *mut u8, cap: usize) -> i32 {
        let _kept = relax_compiler::zone_alloc::kept();
        if barred() { return -EPERM; }
        if !fits(out, cap) { return -ERANGE; }
        let Some(device) = DEVICE.get() else { return -ENXIO };
        let pal = device.pal;
        let mut random = [0; 16];
        let drawn = getrandom_crypto_status(pal.boot_flags, random.len(), || (pal.getrandom)(random.as_mut_ptr(), random.len())) != 0;
        let rotated = rotate(drawn.then_some(random), |key, text| (pal.store_put)(key.as_ptr(), key.len(), text.as_ptr(), text.len()));
        match rotated {
            Ok(text) => {
                (device.changed)();
                println!("[ota-net] /etc/ota.key replaced by six new words");
                // SAFETY: the caller's contract.
                unsafe { answer(&text, out, cap) }
            }
            Err(e) => e,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn a_rotation_stores_what_it_answers_or_changes_nothing() {
        let file = RefCell::new(b"5A5a".repeat(16));
        let read = || held(|path| (path == OTA_KEY_PATHS[0]).then(|| file.borrow().clone()));
        assert_eq!(read().unwrap().as_str(), "5a5a".repeat(16));
        let put = |path: &[u8], text: &[u8]| { assert_eq!(path, b"/etc/ota.key"); *file.borrow_mut() = text.into(); 0 };
        assert_eq!(rotate(None, put), Err(-ENXIO));
        assert_eq!(rotate(Some([9; 16]), |_, _| -16), Err(-16));
        assert_eq!(read().unwrap().as_str(), "5a5a".repeat(16));
        let phrase = rotate(Some([9; 16]), put).unwrap();
        assert_eq!(read(), Some(phrase));
        assert_eq!(phrase.as_str().split('-').count(), 6);
        assert_eq!(held(|path| (path == OTA_KEY_PATHS[1]).then(|| b"5a".repeat(32))).unwrap().key(), [0x5a; 32]);
        assert_eq!(held(|_| None), None);

        let mut out = [0; 64];
        let out_ptr = out.as_mut_ptr();
        // SAFETY: `out` has 64 bytes, and the null and the short buffer are never written.
        let (n, short, null) = unsafe { (answer(&phrase, out_ptr, 64), answer(&phrase, out_ptr, 5), answer(&phrase, std::ptr::null_mut(), 64)) };
        assert_eq!((&out[..n as usize], short, null), (phrase.as_str().as_bytes(), -ERANGE, -ERANGE));
        assert!(fits(out_ptr, 64) && !fits(out_ptr, 63) && !fits(std::ptr::null_mut(), 64));
    }
}
