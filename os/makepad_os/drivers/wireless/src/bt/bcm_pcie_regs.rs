//! The Broadcom PCIe Bluetooth functions of Apple's combo Wi-Fi + Bluetooth chips (BCM4377 on
//! Intel T2 Macs; BCM4378, BCM4387 and BCM4388 on Apple Silicon, M1 to M5):
//! their PCI ids, chip profiles, register maps, firmware file names and the `.ptb` calibration
//! format.
//!
//! Register offsets differ between chip steppings; they live in one const table ([`BcmRegMap`])
//! so a stepping confirmed during bring-up changes constants here, never the IPC ring logic in
//! [`super::bcm_pcie`].
//!
//! Firmware is never bundled: the user (or `apple-img stage-brcm-fw` from the Mac's own files)
//! puts `<stem>[-<board>].bin` and `.ptb` into makepad-store's `/firmware/brcm/`.
#![forbid(unsafe_code)]

use alloc::string::String;

pub const PCI_VENDOR_BROADCOM: u16 = 0x14E4;

/// PCI configuration space registers specific to Broadcom PCIe BT cores.
pub const PCI_CFG_BAR0_CORE2_WINDOW: u16 = 0x70;
pub const PCI_CFG_BAR0_WINDOW: u16 = 0x80;
pub const PCI_CFG_SUBSYSTEM_CTRL: u16 = 0x88;
pub const SUBSYS_CTRL_BAR0_CORE2_QUIRK: u32 = 1 << 19;

/// The `.ptb` calibration is sent in vendor commands of at most this many bytes.
pub const PTB_CHUNK_MAX: usize = 240;
/// A `.ptb` larger than this is not a calibration file.
pub const PTB_MAX_BYTES: usize = 64 * 1024;
/// A firmware image larger than this is refused before any DMA buffer is allocated.
pub const FW_MAX_BYTES: usize = 4 * 1024 * 1024;
/// The longest board type a file name takes (`brcm,board-type` from the device tree).
pub const BOARD_TYPE_MAX: usize = 32;
/// Where the firmware files live in makepad-store.
pub const FIRMWARE_DIR: &str = "/firmware/brcm/";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BcmBtFamily {
    Bcm4377,
    Bcm4378,
    Bcm4387,
    Bcm4388,
}

/// Chip-stepping BAR0 / BAR2 MMIO register offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BcmRegMap {
    // BAR0 registers
    /// Interrupt status, write 1 to clear.
    pub bar0_int_status: u32,
    pub bar0_int_mask: u32,
    /// `(ring_id << 16) | index`, bit 31 for a completion ring ([`doorbell_val`]).
    pub bar0_doorbell: u32,
    /// Bit 0: boot / IPC kick.
    pub bar0_fw_doorbell: u32,
    /// The runtime image window (4378 and later; 0 where the chip has none).
    pub bar0_rti_control: u32,
    pub bar0_rti_window_lo: u32,
    pub bar0_rti_window_hi: u32,
    pub bar0_rti_window_size: u32,
    /// [`SLEEP_ASLEEP`] or [`SLEEP_AWAKE`].
    pub bar0_sleep_control: u32,
    // BAR2 shared boot / IPC header offsets
    pub bar2_bootstage: u32,
    pub bar2_ipc_status: u32,
    pub bar2_fw_addr_lo: u32,
    pub bar2_fw_addr_hi: u32,
    pub bar2_fw_size: u32,
    pub bar2_context_addr_lo: u32,
    pub bar2_context_addr_hi: u32,
    pub bar2_ring_state_lo: u32,
    pub bar2_ring_state_hi: u32,
    pub bar2_caps: u32,
}

impl BcmRegMap {
    /// True when the chip has the runtime image window.
    pub const fn has_rti(&self) -> bool {
        self.bar0_rti_control != 0
    }
    /// The BAR0 bytes a driver reaches.
    pub const fn bar0_len(&self) -> u32 {
        let mut end = self.bar0_sleep_control;
        if self.bar0_int_status > end {
            end = self.bar0_int_status;
        }
        end + 4
    }
    /// The BAR2 bytes a driver reaches.
    pub const fn bar2_len(&self) -> u32 {
        self.bar2_caps + 4
    }
}

pub const SLEEP_ASLEEP: u32 = 0x0;
pub const SLEEP_AWAKE: u32 = 0x3;
pub const RTI_ENABLE: u32 = 0x1;
pub const FW_DOORBELL_KICK: u32 = 0x1;

/// BAR2 `bootstage` values.
pub const BOOTSTAGE_IDLE: u32 = 0x0000_0000;
/// The boot ROM waits for the host to name the firmware buffer.
pub const BOOTSTAGE_WAIT_FW: u32 = 0x0000_0002;
/// The host has named the firmware buffer and rung `bar0_fw_doorbell`.
pub const BOOTSTAGE_FW_DOWNLOAD: u32 = 0x0000_0003;
/// The firmware runs and serves the control ring.
pub const BOOTSTAGE_FW_RUNNING: u32 = 0x8000_0000;
/// Firmware panic or bus error.
pub const BOOTSTAGE_IPC_FAULT: u32 = 0xFFFF_FFFF;

/// A BAR0 doorbell value: ring `ring_id`'s new producer (or, for a completion ring, consumer)
/// index.
pub const fn doorbell_val(ring_id: u16, index: u16, is_completion: bool) -> u32 {
    ((is_completion as u32) << 31) | (((ring_id as u32) & 0x7FFF) << 16) | index as u32
}

/// BCM4377: the legacy interrupt status and no runtime image window.
pub const REGS_4377: BcmRegMap = BcmRegMap {
    bar0_int_status: 0x0128,
    bar0_int_mask: 0x0024,
    bar0_doorbell: 0x0120,
    bar0_fw_doorbell: 0x0140,
    bar0_rti_control: 0,
    bar0_rti_window_lo: 0,
    bar0_rti_window_hi: 0,
    bar0_rti_window_size: 0,
    bar0_sleep_control: 0x0154,
    bar2_bootstage: 0x0000,
    bar2_ipc_status: 0x0004,
    bar2_fw_addr_lo: 0x0008,
    bar2_fw_addr_hi: 0x000C,
    bar2_fw_size: 0x0010,
    bar2_context_addr_lo: 0x0014,
    bar2_context_addr_hi: 0x0018,
    bar2_ring_state_lo: 0x001C,
    bar2_ring_state_hi: 0x0020,
    bar2_caps: 0x0024,
};

/// BCM4378, BCM4387 and BCM4388.
pub const REGS_4378: BcmRegMap = BcmRegMap {
    bar0_int_status: 0x0020,
    bar0_rti_control: 0x0144,
    bar0_rti_window_lo: 0x0148,
    bar0_rti_window_hi: 0x014C,
    bar0_rti_window_size: 0x0150,
    ..REGS_4377
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BcmBtPciId {
    pub device: u16,
    pub name: &'static str,
    pub family: BcmBtFamily,
    pub fw_stem: &'static str,
    pub dma_64bit: bool,
    pub send_ptb: bool,
    pub clear_subsys_bit19: bool,
    pub regs: BcmRegMap,
}

pub const BCM_BT_PCI_IDS: [BcmBtPciId; 4] = [
    BcmBtPciId { device: 0x5FA0, name: "BCM4377 Bluetooth", family: BcmBtFamily::Bcm4377, fw_stem: "brcmbt4377b3", dma_64bit: false, send_ptb: false, clear_subsys_bit19: true, regs: REGS_4377 },
    BcmBtPciId { device: 0x5F69, name: "BCM4378 Bluetooth", family: BcmBtFamily::Bcm4378, fw_stem: "brcmbt4378b1", dma_64bit: true, send_ptb: true, clear_subsys_bit19: false, regs: REGS_4378 },
    BcmBtPciId { device: 0x5F71, name: "BCM4387 Bluetooth", family: BcmBtFamily::Bcm4387, fw_stem: "brcmbt4387c2", dma_64bit: true, send_ptb: true, clear_subsys_bit19: false, regs: REGS_4378 },
    BcmBtPciId { device: 0x5F72, name: "BCM4388 Bluetooth", family: BcmBtFamily::Bcm4388, fw_stem: "brcmbt4388c1", dma_64bit: true, send_ptb: true, clear_subsys_bit19: false, regs: REGS_4378 },
];

/// The chip profile of a Broadcom Bluetooth PCI function; `None` for anything else (the Wi-Fi
/// functions of the same chips included).
pub fn match_bcm_bt_pci(vendor: u16, device: u16) -> Option<&'static BcmBtPciId> {
    if vendor != PCI_VENDOR_BROADCOM {
        return None;
    }
    BCM_BT_PCI_IDS.iter().find(|id| id.device == device)
}

impl BcmBtPciId {
    /// The generic firmware image path, the one a missing-firmware error names.
    pub const fn generic_bin_path(&self) -> &'static str {
        match self.family {
            BcmBtFamily::Bcm4377 => "/firmware/brcm/brcmbt4377b3.bin",
            BcmBtFamily::Bcm4378 => "/firmware/brcm/brcmbt4378b1.bin",
            BcmBtFamily::Bcm4387 => "/firmware/brcm/brcmbt4387c2.bin",
            BcmBtFamily::Bcm4388 => "/firmware/brcm/brcmbt4388c1.bin",
        }
    }
    /// The generic calibration path, the one a missing-calibration error names.
    pub const fn generic_ptb_path(&self) -> &'static str {
        match self.family {
            BcmBtFamily::Bcm4377 => "/firmware/brcm/brcmbt4377b3.ptb",
            BcmBtFamily::Bcm4378 => "/firmware/brcm/brcmbt4378b1.ptb",
            BcmBtFamily::Bcm4387 => "/firmware/brcm/brcmbt4387c2.ptb",
            BcmBtFamily::Bcm4388 => "/firmware/brcm/brcmbt4388c1.ptb",
        }
    }
}

/// True for a board type that may go into a file name: 1..=32 bytes of `[a-z0-9,._-]`, not
/// starting with a dot. Anything else (a `/`, `..`, upper case, spaces) is ignored, and the
/// generic files are used.
pub fn board_type_ok(board: &str) -> bool {
    !board.is_empty()
        && board.len() <= BOARD_TYPE_MAX
        && !board.starts_with('.')
        && board.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b',' | b'.' | b'_' | b'-'))
}

/// The paths to try for `ext` (`"bin"` or `"ptb"`), in order: the board's own file, then the
/// generic one. A board type that fails [`board_type_ok`] is skipped.
pub fn firmware_paths(id: &BcmBtPciId, board: Option<&str>, ext: &str) -> [Option<String>; 2] {
    let board = board.filter(|b| board_type_ok(b)).map(|b| alloc::format!("{FIRMWARE_DIR}{}-{b}.{ext}", id.fw_stem));
    [board, Some(alloc::format!("{FIRMWARE_DIR}{}.{ext}", id.fw_stem))]
}

/// Why a `.ptb` file was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtbError {
    Empty,
    TooLarge,
    /// A record's header or value runs past the end of the file.
    Truncated { at: usize },
}

/// The `.ptb` calibration file: a sequence of records `tag: u16`, `len: u16` (little-endian),
/// then `len` value bytes, filling the file exactly. [`PtbChunkIter::new`] checks the whole file
/// once (O(records)); iterating then hands out consecutive slices of at most
/// [`PTB_CHUNK_MAX`] bytes, each one vendor command's payload.
#[derive(Clone, Debug)]
pub struct PtbChunkIter<'a> {
    rest: &'a [u8],
    records: usize,
}

impl<'a> PtbChunkIter<'a> {
    pub fn new(ptb: &'a [u8]) -> Result<Self, PtbError> {
        if ptb.is_empty() {
            return Err(PtbError::Empty);
        }
        if ptb.len() > PTB_MAX_BYTES {
            return Err(PtbError::TooLarge);
        }
        let (mut at, mut records) = (0usize, 0usize);
        while at < ptb.len() {
            let header = ptb.get(at..at + 4).ok_or(PtbError::Truncated { at })?;
            let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
            let end = at + 4 + len;
            if end > ptb.len() {
                return Err(PtbError::Truncated { at });
            }
            at = end;
            records += 1;
        }
        Ok(Self { rest: ptb, records })
    }

    /// The number of records in the file.
    pub fn records(&self) -> usize {
        self.records
    }

    /// The number of chunks still to come.
    pub fn chunks_left(&self) -> usize {
        self.rest.len().div_ceil(PTB_CHUNK_MAX)
    }
}

impl<'a> Iterator for PtbChunkIter<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<&'a [u8]> {
        if self.rest.is_empty() {
            return None;
        }
        let (chunk, rest) = self.rest.split_at(self.rest.len().min(PTB_CHUNK_MAX));
        self.rest = rest;
        Some(chunk)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    #[test]
    fn bcm_ids_paths_doorbells_and_ptb_records_are_checked() {
        assert_eq!(match_bcm_bt_pci(0x14E4, 0x5F72).map(|id| (id.family, id.fw_stem)), Some((BcmBtFamily::Bcm4388, "brcmbt4388c1")));
        assert!(match_bcm_bt_pci(0x14E4, 0x4434).is_none() && match_bcm_bt_pci(0x8086, 0x5F72).is_none(), "Wi-Fi function, other vendor");
        let id4377 = match_bcm_bt_pci(0x14E4, 0x5FA0).unwrap();
        assert!(!id4377.dma_64bit && !id4377.send_ptb && !id4377.regs.has_rti() && id4377.regs.bar0_int_status == 0x128);
        let id = match_bcm_bt_pci(0x14E4, 0x5F72).unwrap();
        assert_eq!((id.regs.bar0_len(), id.regs.bar2_len()), (0x158, 0x28));
        assert_eq!(firmware_paths(id, Some("apple,j773-bt"), "ptb"), [Some("/firmware/brcm/brcmbt4388c1-apple,j773-bt.ptb".into()), Some(id.generic_ptb_path().into())]);
        for bad in ["../x", "a/b", "Upper", "", ".hidden", "a b"] {
            assert_eq!(firmware_paths(id, Some(bad), "bin")[0], None, "board type {bad:?} is not a file name");
        }
        assert_eq!(doorbell_val(8, 63, false), 0x0008_003F);
        assert_eq!(doorbell_val(9, 1, true), 0x8009_0001);
        assert_eq!(doorbell_val(0xFFFF, 0, false), 0x7FFF_0000, "the ring id cannot reach the completion bit");

        let mut ptb = Vec::new();
        for (tag, len) in [(1u16, 200usize), (2, 100), (3, 0)] {
            ptb.extend_from_slice(&tag.to_le_bytes());
            ptb.extend_from_slice(&(len as u16).to_le_bytes());
            ptb.extend((0..len).map(|i| i as u8));
        }
        let it = PtbChunkIter::new(&ptb).unwrap();
        assert_eq!((it.records(), it.chunks_left()), (3, 2));
        let chunks: Vec<&[u8]> = it.collect();
        assert_eq!(chunks.iter().map(|c| c.len()).collect::<Vec<_>>(), [240, ptb.len() - 240]);
        assert_eq!(chunks.concat(), ptb);
        assert_eq!(PtbChunkIter::new(&[]).err(), Some(PtbError::Empty));
        assert_eq!(PtbChunkIter::new(&ptb[..ptb.len() - 5]).err(), Some(PtbError::Truncated { at: 204 }));
        assert_eq!(PtbChunkIter::new(&[1, 0, 9]).err(), Some(PtbError::Truncated { at: 0 }));
    }
}
