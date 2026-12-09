//! Where the wireless drivers' firmware comes from: files the user put into makepad-store's
//! `/firmware/` (Intel `iwlwifi-*.ucode`, Broadcom `brcm/*.bin` and `.ptb`). Firmware is never
//! bundled with MakepadOS or downloaded by it; a missing file leaves its device quiescent and
//! the error names the file to add.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

pub trait FirmwareStore {
    /// Reads user-supplied firmware bytes (e.g. `/firmware/iwlwifi-ty-a0-gf-a0-89.ucode`,
    /// `/firmware/brcm/brcmbt4388c1.bin`) from makepad-store; `None` when the file is absent.
    fn load_firmware(&self, path: &str) -> Option<Vec<u8>>;
}
