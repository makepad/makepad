//! The Broadcom PCIe Bluetooth functions of Apple's combo Wi-Fi + Bluetooth chips (BCM4377 on
//! Intel T2 Macs; BCM4378, BCM4387 and BCM4388 on Apple Silicon, M1 to M5):
//! their PCI ids, chip profiles, PCI config backplane windows, BAR0/BAR2 register maps, BAR0 OTP
//! stepping/vendor TLV parser, firmware path resolution and `.ptb` chunk framing.
//!
//! Register offsets and window values follow `docs/hw-specs/apple-m4-bcm4388-bt.md`.
//!
//! Firmware is never bundled: the user (or `apple-img stage-brcm-fw` from the Mac's own files)
//! puts `<stem>[-<board>[-<vendor>]].bin` and `.ptb` into makepad-store's `/firmware/brcm/`.
#![forbid(unsafe_code)]

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

pub const PCI_VENDOR_BROADCOM: u16 = 0x14E4;

/// PCI configuration space registers specific to Broadcom PCIe BT cores (`docs/hw-specs/apple-m4-bcm4388-bt.md` §2.1).
pub const PCI_CFG_BAR0_WINDOW2: u16 = 0x70;
pub const PCI_CFG_BAR0_CORE2_WINDOW1: u16 = 0x74;
pub const PCI_CFG_BAR0_CORE2_WINDOW2: u16 = 0x78;
pub const PCI_CFG_BAR0_WINDOW1: u16 = 0x80;
pub const PCI_CFG_BAR2_WINDOW: u16 = 0x84;
pub const PCI_CFG_SUBSYSTEM_CTRL: u16 = 0x88;

/// Set bit 16 on all Apple Broadcom PCIe BT cores; clear bit 19 only on BCM4387.
/// Bit 13 (`ssResetStatus`) stays set after FLR while the BT subsystem behind BAR2 is in reset;
/// bit 15 signals that BAR0 wrap interrupt mask (`BAR0_WRAP_IRQ_MASK`) should be cleared.
pub const SUBSYS_CTRL_RESET_BUSY: u32 = 1 << 13;
pub const SUBSYS_CTRL_WRAP_IRQ: u32 = 1 << 15;
pub const SUBSYS_CTRL_SET_BIT16: u32 = 1 << 16;
pub const SUBSYS_CTRL_CLEAR_BIT19: u32 = 1 << 19;

/// BAR0 PCIe core wrap interrupt mask cleared post-FLR when `SUBSYS_CTRL_WRAP_IRQ` is set.
pub const BAR0_WRAP_IRQ_MASK: u32 = 0x6C14;

/// Mandatory post-FLR settling time before touching BAR0/BAR2 (milliseconds).
pub const POST_FLR_DELAY_MS: u64 = 100;

/// Maximum DMA window size supported by Broadcom Converged IPC (aligned down to `0x200`).
pub const DMA_WINDOW_MAX_SIZE: u64 = 0xFFFF_FE00;
pub const DMA_WINDOW_ALIGN: u64 = 0x200;

/// Length of the BAR0 OTP TLV window (`0xe0` = 224 bytes).
pub const BAR0_OTP_LEN: usize = 0xE0;

/// `.ptb` chunking for `HCI_BCM_WRITE_PTB` (`0xFE0D`): 207 raw bytes per chunk inside a fixed
/// 209-byte parameter payload `[blocks_left_le16, data[207]]` (zero-padded on the last chunk).
pub const PTB_CHUNK_DATA_LEN: usize = 0xCF;
pub const PTB_CMD_PARAM_LEN: usize = 0xD1;
/// A `.ptb` larger than this is not a calibration file.
pub const PTB_MAX_BYTES: usize = 64 * 1024;
/// A firmware image larger than this is refused before any DMA buffer is allocated.
pub const FW_MAX_BYTES: usize = 4 * 1024 * 1024;
/// The longest board type a file name takes (`apple,bt-board` / `module-instance` from ADT).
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

/// Mandatory PCI configuration space backplane window writes (`docs/hw-specs/apple-m4-bcm4388-bt.md` §2.1–2.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BcmPciWindows {
    pub bar0_window1: u32,
    pub bar0_window2: u32,
    pub bar0_core2_window1: u32,
    pub bar0_core2_window2: Option<u32>,
    pub bar2_window: u32,
    pub clear_subsys_bit19: bool,
}

/// Chip-family BAR0 / BAR2 MMIO register offsets (`docs/hw-specs/apple-m4-bcm4388-bt.md` §2.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BcmRegMap {
    // BAR0 registers
    /// Write `0` after programming `FW_LO`/`FW_HI`/`FW_SIZE` to start ROM firmware DMA & boot.
    pub bar0_fw_doorbell: u32,
    /// Write `1` for RTI stage 1, `2` for RTI stage 2.
    pub bar0_rti_control: u32,
    /// `0` = UNQUIESCE, `2` = AWAKE (write before every H2D doorbell), `3` = QUIESCE.
    pub bar0_sleep_control: u32,
    /// `(head << 16) | (db_idx << 8) | (1 << 5)`.
    pub bar0_doorbell: u32,
    /// Boot DMA window (low/high base IOVA and size `<= 0xffff_fe00`).
    pub bar0_host_window_lo: u32,
    pub bar0_host_window_hi: u32,
    pub bar0_host_window_size: u32,
    /// Broadcom OTP CIS / `SYS_VENDOR` TLV region (`BAR0_OTP_LEN` bytes, 8-bit reads).
    pub bar0_otp: u32,
    // BAR2 registers (`+0x200000` shifted on BCM4388)
    pub bar2_context_addr_hi: u32,
    pub bar2_bootstage: u32,
    pub bar2_rti_status: u32,
    pub bar2_fw_addr_lo: u32,
    pub bar2_fw_addr_hi: u32,
    pub bar2_fw_size: u32,
    pub bar2_context_addr_lo: u32,
    pub bar2_rti_window_lo: u32,
    pub bar2_rti_window_hi: u32,
    pub bar2_rti_window_size: u32,
}

impl BcmRegMap {
    /// Minimum BAR0 byte span needed to reach all BAR0 registers including OTP.
    pub const fn bar0_len(&self) -> u32 {
        self.bar0_otp + BAR0_OTP_LEN as u32
    }
    /// Minimum BAR2 byte span needed to reach all BAR2 boot/RTI registers.
    pub const fn bar2_len(&self) -> u32 {
        self.bar2_rti_window_size + 4
    }
}

/// BAR0 `SLEEP_CONTROL` (`0x0150`) values.
pub const SLEEP_UNQUIESCE: u32 = 0;
pub const SLEEP_AWAKE: u32 = 2;
pub const SLEEP_QUIESCE: u32 = 3;

/// BAR0 `RTI_CONTROL` (`0x0144`) stage commands.
pub const RTI_CTRL_STAGE1: u32 = 1;
pub const RTI_CTRL_STAGE2: u32 = 2;

/// BAR0 `FW_DOORBELL` (`0x0140`) kick value (`0`).
pub const FW_DOORBELL_KICK: u32 = 0;

/// BAR2 `BOOTSTAGE` values (`0` = waiting for firmware, `2` = firmware running & ready for RTI).
pub const BOOTSTAGE_IDLE: u32 = 0;
pub const BOOTSTAGE_RUNNING: u32 = 2;

/// BAR2 `RTI_STATUS` values (`0` = idle, `1` = ready for RTI window+context, `2` = IPC active, `> 2` = fault).
pub const RTI_STATUS_IDLE: u32 = 0;
pub const RTI_STATUS_WINDOW_READY: u32 = 1;
pub const RTI_STATUS_ACTIVE: u32 = 2;

/// BAR0 `BAR0_DOORBELL` (`0x0174`) encoding: `[31:16] = new_head`, `[15:8] = doorbell_idx`, `BIT(5) = RING`.
pub const fn doorbell_val(doorbell_idx: u8, head: u16) -> u32 {
    ((head as u32) << 16) | ((doorbell_idx as u32) << 8) | (1 << 5)
}

const fn reg_map(bar0_otp: u32, bar2_delta: u32) -> BcmRegMap {
    BcmRegMap {
        bar0_fw_doorbell: 0x0140,
        bar0_rti_control: 0x0144,
        bar0_sleep_control: 0x0150,
        bar0_doorbell: 0x0174,
        bar0_host_window_lo: 0x0590,
        bar0_host_window_hi: 0x0594,
        bar0_host_window_size: 0x0598,
        bar0_otp,
        bar2_context_addr_hi: 0x20_0490 + bar2_delta,
        bar2_bootstage: 0x20_0454 + bar2_delta,
        bar2_rti_status: 0x20_045C + bar2_delta,
        bar2_fw_addr_lo: 0x20_0478 + bar2_delta,
        bar2_fw_addr_hi: 0x20_047C + bar2_delta,
        bar2_fw_size: 0x20_0480 + bar2_delta,
        bar2_context_addr_lo: 0x20_048C + bar2_delta,
        bar2_rti_window_lo: 0x20_0494 + bar2_delta,
        bar2_rti_window_hi: 0x20_0498 + bar2_delta,
        bar2_rti_window_size: 0x20_049C + bar2_delta,
    }
}

pub const REGS_4377: BcmRegMap = reg_map(0x4120, 0);
pub const REGS_4378: BcmRegMap = reg_map(0x4120, 0);
pub const REGS_4387: BcmRegMap = reg_map(0x413C, 0);
pub const REGS_4388: BcmRegMap = reg_map(0x415C, 0x20_0000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BcmBtPciId {
    pub device: u16,
    pub name: &'static str,
    pub family: BcmBtFamily,
    /// Numeric chip identifier (`"4377"`, `"4378"`, `"4387"`, `"4388"`).
    pub chip_num: &'static str,
    /// Default stepping when OTP does not specify `s=` (`"b3"`, `"b1"`, `"c2"`, `"c2"`).
    pub default_stepping: &'static str,
    /// Default stem `brcmbt<chip><default_stepping>`.
    pub fw_stem: &'static str,
    pub dma_64bit: bool,
    pub send_ptb: bool,
    /// True for `0xFE0D` chunked PTB (4378/4387/4388); false for `0xFD98` single PTB (4377).
    pub ptb_chunked: bool,
    pub windows: BcmPciWindows,
    pub regs: BcmRegMap,
}

pub const BCM_BT_PCI_IDS: [BcmBtPciId; 4] = [
    BcmBtPciId {
        device: 0x5FA0,
        name: "BCM4377 Bluetooth",
        family: BcmBtFamily::Bcm4377,
        chip_num: "4377",
        default_stepping: "b3",
        fw_stem: "brcmbt4377b3",
        dma_64bit: false,
        send_ptb: false,
        ptb_chunked: false,
        windows: BcmPciWindows {
            bar0_window1: 0x1800_B000,
            bar0_window2: 0x1810_C000,
            bar0_core2_window1: 0x1801_1000,
            bar0_core2_window2: None,
            bar2_window: 0x1900_0000,
            clear_subsys_bit19: false,
        },
        regs: REGS_4377,
    },
    BcmBtPciId {
        device: 0x5F69,
        name: "BCM4378 Bluetooth",
        family: BcmBtFamily::Bcm4378,
        chip_num: "4378",
        default_stepping: "b1",
        fw_stem: "brcmbt4378b1",
        dma_64bit: true,
        send_ptb: true,
        ptb_chunked: true,
        windows: BcmPciWindows {
            bar0_window1: 0x1800_2000,
            bar0_window2: 0x1810_A000,
            bar0_core2_window1: 0x1801_1000,
            bar0_core2_window2: Some(0x1810_7000),
            bar2_window: 0x1900_0000,
            clear_subsys_bit19: false,
        },
        regs: REGS_4378,
    },
    BcmBtPciId {
        device: 0x5F71,
        name: "BCM4387 Bluetooth",
        family: BcmBtFamily::Bcm4387,
        chip_num: "4387",
        default_stepping: "c2",
        fw_stem: "brcmbt4387c2",
        dma_64bit: true,
        send_ptb: true,
        ptb_chunked: true,
        windows: BcmPciWindows {
            bar0_window1: 0x1800_2000,
            bar0_window2: 0x1810_9000,
            bar0_core2_window1: 0x1801_1000,
            bar0_core2_window2: Some(0x1810_6000),
            bar2_window: 0x1900_0000,
            clear_subsys_bit19: true,
        },
        regs: REGS_4387,
    },
    BcmBtPciId {
        device: 0x5F72,
        name: "BCM4388 Bluetooth",
        family: BcmBtFamily::Bcm4388,
        chip_num: "4388",
        default_stepping: "c2",
        fw_stem: "brcmbt4388c2",
        dma_64bit: true,
        send_ptb: true,
        ptb_chunked: true,
        windows: BcmPciWindows {
            bar0_window1: 0x1800_2000,
            bar0_window2: 0x1810_9000,
            bar0_core2_window1: 0x1801_1000,
            bar0_core2_window2: Some(0x1810_6000),
            bar2_window: 0x1900_0000,
            clear_subsys_bit19: false,
        },
        regs: REGS_4388,
    },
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
            BcmBtFamily::Bcm4388 => "/firmware/brcm/brcmbt4388c2.bin",
        }
    }
    /// The generic calibration path, the one a missing-calibration error names.
    pub const fn generic_ptb_path(&self) -> &'static str {
        match self.family {
            BcmBtFamily::Bcm4377 => "/firmware/brcm/brcmbt4377b3.ptb",
            BcmBtFamily::Bcm4378 => "/firmware/brcm/brcmbt4378b1.ptb",
            BcmBtFamily::Bcm4387 => "/firmware/brcm/brcmbt4387c2.ptb",
            BcmBtFamily::Bcm4388 => "/firmware/brcm/brcmbt4388c2.ptb",
        }
    }
}

/// Stepping and module vendor extracted from the BAR0 OTP `SYS_VENDOR` (`0x15`) TLV
/// (`docs/hw-specs/apple-m4-bcm4388-bt.md` §2.7).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OtpInfo {
    /// Lowercased silicon stepping from `s=` (e.g. `"c2"`).
    pub stepping: Option<String>,
    /// Canonical lowercased module vendor from `V=` (`V=a` -> `"amkor"`, `V=u` -> `"usi"`, `V=m` -> `"mur"`).
    pub vendor: Option<String>,
    /// Raw module tag from `M=` (e.g. `"WLMT"`).
    pub module: Option<String>,
}

fn map_otp_vendor(code: &str) -> String {
    match code {
        "a" | "A" => String::from("amkor"),
        "u" | "U" => String::from("usi"),
        "m" | "M" => String::from("mur"),
        other => other.to_ascii_lowercase(),
    }
}

fn token_ok(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Parses sequential TLV records from the `BAR0_OTP_LEN`-byte BAR0 OTP dump (`type == 0x15`,
/// `le32(payload[0..4]) == 8`, followed by NUL-terminated `chip_params` and `board_params`).
pub fn parse_otp(otp: &[u8]) -> OtpInfo {
    let mut info = OtpInfo::default();
    let mut i = 0usize;
    while i + 2 <= otp.len() {
        let kind = otp[i];
        let len = usize::from(otp[i + 1]);
        if kind == 0 || i + 2 + len > otp.len() {
            break;
        }
        let payload = &otp[i + 2..i + 2 + len];
        if kind == 0x15 && payload.len() >= 6 {
            let tag = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
            if tag == 8 {
                let tail = &payload[4..];
                let mut parts = tail.split(|&b| b == 0);
                if let Some(chip_bytes) = parts.next() {
                    if let Ok(s) = core::str::from_utf8(chip_bytes) {
                        for tok in s.split_ascii_whitespace() {
                            if let Some(val) = tok.strip_prefix("s=") {
                                let lower = val.to_ascii_lowercase();
                                if token_ok(&lower, 4) {
                                    info.stepping = Some(lower);
                                }
                            }
                        }
                    }
                }
                if let Some(board_bytes) = parts.next() {
                    if let Ok(s) = core::str::from_utf8(board_bytes) {
                        for tok in s.split_ascii_whitespace() {
                            if let Some(val) = tok.strip_prefix("V=") {
                                let mapped = map_otp_vendor(val);
                                if token_ok(&mapped, 16) {
                                    info.vendor = Some(mapped);
                                }
                            } else if let Some(val) = tok.strip_prefix("M=") {
                                if token_ok(val, 16) {
                                    info.module = Some(String::from(val));
                                }
                            }
                        }
                    }
                }
            }
        }
        i += 2 + len;
    }
    info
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

/// Candidate firmware paths for `ext` (`"bin"` or `"ptb"`), ordered most-specific first:
/// 1. `brcmbt<chip><step>-<board>-<vendor>.<ext>` (when OTP supplied `vendor` and `board` is valid)
/// 2. `brcmbt<chip><step>-<board>.<ext>` (when `board` is valid)
/// 3. `brcmbt<chip><step>.<ext>`
/// 4. Default stepping fallbacks if OTP reported a different stepping.
pub fn firmware_paths_for(id: &BcmBtPciId, otp: &OtpInfo, board: Option<&str>, ext: &str) -> Vec<String> {
    let mut out = Vec::new();
    let board = board.filter(|b| board_type_ok(b));
    let vendor = otp.vendor.as_deref().filter(|v| token_ok(v, 16));
    let mut push_unique = |p: String| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    let steps: [Option<&str>; 2] = [otp.stepping.as_deref(), Some(id.default_stepping)];
    for step in steps.into_iter().flatten() {
        let stem = format!("brcmbt{}{step}", id.chip_num);
        if let Some(b) = board {
            if let Some(v) = vendor {
                push_unique(format!("{FIRMWARE_DIR}{stem}-{b}-{v}.{ext}"));
            }
            push_unique(format!("{FIRMWARE_DIR}{stem}-{b}.{ext}"));
        }
        push_unique(format!("{FIRMWARE_DIR}{stem}.{ext}"));
    }
    out
}

/// Compatibility helper returning `[board_path, generic_path]` for default stepping without OTP vendor.
pub fn firmware_paths(id: &BcmBtPciId, board: Option<&str>, ext: &str) -> [Option<String>; 2] {
    let board = board.filter(|b| board_type_ok(b)).map(|b| format!("{FIRMWARE_DIR}{}-{b}.{ext}", id.fw_stem));
    [board, Some(format!("{FIRMWARE_DIR}{}.{ext}", id.fw_stem))]
}

/// Why a `.ptb` file was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtbError {
    Empty,
    TooLarge,
}

/// Splits a raw `.ptb` regulatory power table into fixed `PTB_CMD_PARAM_LEN` (`0xD1` = 209)-byte
/// parameter blocks for `HCI_BCM_WRITE_PTB` (`0xFE0D`):
/// - `+0x00 u16 LE blocks_left` (`chunks - 1 - i`, counting down to `0`)
/// - `+0x02 u8 data[0xCF]` (`207` raw bytes, zero-padded on the final chunk).
#[derive(Clone, Debug)]
pub struct PtbChunkIter<'a> {
    ptb: &'a [u8],
    offset: usize,
    total_chunks: usize,
    chunk_index: usize,
}

impl<'a> PtbChunkIter<'a> {
    pub fn new(ptb: &'a [u8]) -> Result<Self, PtbError> {
        if ptb.is_empty() {
            return Err(PtbError::Empty);
        }
        if ptb.len() > PTB_MAX_BYTES {
            return Err(PtbError::TooLarge);
        }
        let total_chunks = ptb.len().div_ceil(PTB_CHUNK_DATA_LEN);
        Ok(Self { ptb, offset: 0, total_chunks, chunk_index: 0 })
    }

    pub fn total_chunks(&self) -> usize {
        self.total_chunks
    }

    pub fn chunks_left(&self) -> usize {
        self.total_chunks.saturating_sub(self.chunk_index)
    }
}

impl<'a> Iterator for PtbChunkIter<'a> {
    type Item = [u8; PTB_CMD_PARAM_LEN];

    fn next(&mut self) -> Option<Self::Item> {
        if self.chunk_index >= self.total_chunks {
            return None;
        }
        let blocks_left = (self.total_chunks - 1 - self.chunk_index) as u16;
        let end = (self.offset + PTB_CHUNK_DATA_LEN).min(self.ptb.len());
        let slice = &self.ptb[self.offset..end];
        let mut payload = [0u8; PTB_CMD_PARAM_LEN];
        payload[0..2].copy_from_slice(&blocks_left.to_le_bytes());
        payload[2..2 + slice.len()].copy_from_slice(slice);
        self.offset = end;
        self.chunk_index += 1;
        Some(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn bcm_ids_regs_otp_paths_doorbells_and_ptb_chunks_match_m4_spec() {
        let id = match_bcm_bt_pci(0x14E4, 0x5F72).unwrap();
        assert_eq!((id.family, id.fw_stem), (BcmBtFamily::Bcm4388, "brcmbt4388c2"));
        assert!(match_bcm_bt_pci(0x14E4, 0x4434).is_none() && match_bcm_bt_pci(0x8086, 0x5F72).is_none());
        // BCM4388 +0x200000 BAR2 offset shift & BAR0 OTP 0x415c.
        assert_eq!(id.regs.bar0_otp, 0x415C);
        assert_eq!(id.regs.bar0_len(), 0x423C);
        assert_eq!(id.regs.bar2_context_addr_hi, 0x40_0490);
        assert_eq!(id.regs.bar2_bootstage, 0x40_0454);
        assert_eq!(id.regs.bar2_rti_status, 0x40_045C);
        assert_eq!(id.regs.bar2_fw_addr_lo, 0x40_0478);
        assert_eq!(id.regs.bar2_context_addr_lo, 0x40_048C);
        assert_eq!(id.regs.bar2_rti_window_lo, 0x40_0494);
        assert_eq!(id.regs.bar2_len(), 0x40_04A0);
        assert!(!id.windows.clear_subsys_bit19);
        assert!(match_bcm_bt_pci(0x14E4, 0x5F71).unwrap().windows.clear_subsys_bit19);

        // Doorbell encoding: (head << 16) | (db_idx << 8) | BIT(5)
        assert_eq!(doorbell_val(0, 1), 0x0001_0020);
        assert_eq!(doorbell_val(4, 0x000F), 0x000F_0420);

        // OTP TLV parsing: CIS(0x80) skipped, SYS_VENDOR(0x15) le32==8 parsed.
        let mut otp = vec![0u8; BAR0_OTP_LEN];
        let mut pos = 0;
        otp[pos] = 0x80;
        otp[pos + 1] = 2;
        otp[pos + 2..pos + 4].copy_from_slice(&[0xAA, 0xBB]);
        pos += 4;
        let payload = b"\x08\x00\x00\x00s=C2 p=1\0M=WLMT V=a m=4.9\0";
        otp[pos] = 0x15;
        otp[pos + 1] = payload.len() as u8;
        otp[pos + 2..pos + 2 + payload.len()].copy_from_slice(payload);
        let parsed = parse_otp(&otp);
        assert_eq!(parsed, OtpInfo { stepping: Some("c2".into()), vendor: Some("amkor".into()), module: Some("WLMT".into()) });

        let paths = firmware_paths_for(id, &parsed, Some("sakhalin"), "bin");
        assert_eq!(
            paths,
            vec![
                "/firmware/brcm/brcmbt4388c2-sakhalin-amkor.bin",
                "/firmware/brcm/brcmbt4388c2-sakhalin.bin",
                "/firmware/brcm/brcmbt4388c2.bin",
            ]
        );
        for bad in ["../x", "a/b", "Upper", "", ".hidden", "a b"] {
            assert_eq!(firmware_paths(id, Some(bad), "bin")[0], None);
        }

        // Real Sakhalin PTB size: 3728 bytes -> ceil(3728 / 207) = 19 chunks of 209 bytes.
        let ptb: Vec<u8> = (0..3728usize).map(|i| (i & 0xFF) as u8).collect();
        let chunks: Vec<[u8; PTB_CMD_PARAM_LEN]> = PtbChunkIter::new(&ptb).unwrap().collect();
        assert_eq!(chunks.len(), 19);
        assert_eq!(u16::from_le_bytes([chunks[0][0], chunks[0][1]]), 18);
        assert_eq!(u16::from_le_bytes([chunks[18][0], chunks[18][1]]), 0);
        // 18 * 207 = 3726 -> final chunk carries 2 real bytes + 205 zero padding bytes.
        assert_eq!(&chunks[18][2..4], &ptb[3726..3728]);
        assert!(chunks[18][4..].iter().all(|&b| b == 0));
        let mut rebuilt = Vec::new();
        for c in &chunks {
            rebuilt.extend_from_slice(&c[2..]);
        }
        assert_eq!(&rebuilt[..ptb.len()], ptb.as_slice());
        assert_eq!(PtbChunkIter::new(&[]).err(), Some(PtbError::Empty));
    }
}
