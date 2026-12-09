//! HDA BAR0 offsets in bytes.
use crate::HdaError;

pub const REG_GCAP: u32 = 0x00;
pub const REG_VMIN: u32 = 0x02;
pub const REG_VMAJ: u32 = 0x03;
pub const REG_GCTL: u32 = 0x08;
pub const REG_WAKEEN: u32 = 0x0c;
pub const REG_STATESTS: u32 = 0x0e;
pub const REG_INTCTL: u32 = 0x20;
pub const REG_INTSTS: u32 = 0x24;
pub const REG_WALCLK: u32 = 0x30;
pub const REG_CORBLBASE: u32 = 0x40;
pub const REG_CORBUBASE: u32 = 0x44;
pub const REG_CORBWP: u32 = 0x48;
pub const REG_CORBRP: u32 = 0x4a;
pub const REG_CORBCTL: u32 = 0x4c;
pub const REG_CORBSTS: u32 = 0x4d;
pub const REG_CORBSIZE: u32 = 0x4e;
pub const REG_RIRBLBASE: u32 = 0x50;
pub const REG_RIRBUBASE: u32 = 0x54;
pub const REG_RIRBWP: u32 = 0x58;
pub const REG_RINTCNT: u32 = 0x5a;
pub const REG_RIRBCTL: u32 = 0x5c;
pub const REG_RIRBSTS: u32 = 0x5d;
pub const REG_RIRBSIZE: u32 = 0x5e;
pub const REG_DPLBASE: u32 = 0x70;
pub const REG_DPUBASE: u32 = 0x74;
pub const SD_BASE: u32 = 0x80;
pub const SD_STRIDE: u32 = 0x20;
pub const SD_CTL: u32 = 0;
pub const SD_TAG: u32 = 2;
pub const SD_STS: u32 = 3;
pub const SD_LPIB: u32 = 4;
pub const SD_CBL: u32 = 8;
pub const SD_LVI: u32 = 0x0c;
pub const SD_FMT: u32 = 0x12;
pub const SD_BDPL: u32 = 0x18;
pub const SD_BDPU: u32 = 0x1c;
pub const SD_SRST: u16 = 1;
pub const SD_RUN: u16 = 2;
pub const SD_IRQS: u8 = 0x1c;
pub const GCTL_CRST: u32 = 1;
pub const GCTL_UNSOL: u32 = 1 << 8;
pub const INT_GLOBAL: u32 = 1 << 31;
pub const INT_CONTROLLER: u32 = 1 << 30;

pub const fn sd_base(index: u8) -> u32 {
    SD_BASE + index as u32 * SD_STRIDE
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamFormat {
    pub sample_rate_hz: u32,
    pub bits_per_sample: u8,
    pub channels: u8,
}

impl StreamFormat {
    pub const PCM_48KHZ_S16_STEREO: Self = Self { sample_rate_hz: 48_000, bits_per_sample: 16, channels: 2 };

    pub const fn encode(self) -> Result<u16, HdaError> {
        let rate = match self.sample_rate_hz {
            44_100 => 1 << 14,
            48_000 => 0,
            96_000 => 1 << 11,
            192_000 => 3 << 11,
            _ => return Err(HdaError::InvalidFormat),
        };
        let depth = match self.bits_per_sample {
            16 => 1,
            20 => 2,
            24 => 3,
            32 => 4,
            _ => return Err(HdaError::InvalidFormat),
        };
        if self.channels == 0 || self.channels > 16 {
            return Err(HdaError::InvalidFormat);
        }
        Ok(rate | (depth << 4) | (self.channels as u16 - 1))
    }

    /// The controller uses 32-bit memory containers for precision above 16 bits.
    pub const fn frame_bytes(self) -> usize {
        self.channels as usize * if self.bits_per_sample <= 16 { 2 } else { 4 }
    }
}
