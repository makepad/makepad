//! Read-only EFUSE access (`usb.rtl8822bu`, "EFUSE"). Nothing here writes the data field, an
//! access grant or the programming supply on: programming is irreversible.
use crate::regs::{self as r, Bus};
use crate::Error;
use alloc::{boxed::Box, vec};
use makepad_os_core::{drv::Clock, safe_hw::UsbDeviceCap};

const MAP_BYTES: usize = 768;
/// The array's 1024 bytes less the protected area at its end.
const PHYSICAL_BYTES: u16 = 928;
const FLAG: u32 = 1 << 31;

/// TX power base indices of one RF path.
pub type PowerRecord = [u8; 42];

#[derive(Clone, PartialEq, Eq)]
pub struct Efuse {
    map: Box<[u8]>,
}

/// Decodes the packed records into the logical map, reading no further than the end marker.
/// `None`: a record passes the physical limit or the map.
pub(crate) fn decode<E>(mut read: impl FnMut(u16) -> Result<u8, E>) -> Result<Option<Efuse>, E> {
    let mut map = vec![0xff; MAP_BYTES].into_boxed_slice();
    let mut at = 0;
    let mut next = || -> Result<Option<u8>, E> {
        if at == PHYSICAL_BYTES {
            return Ok(None);
        }
        at += 1;
        read(at - 1).map(Some)
    };
    loop {
        // A full array ends without a marker.
        let Some(first) = next()?.filter(|&b| b != 0xff) else { return Ok(Some(Efuse { map })) };
        let (block, enables) = if first & 0x1f == 0x0f {
            let Some(second) = next()? else { return Ok(None) };
            if second == 0xff {
                return Ok(Some(Efuse { map }));
            }
            (usize::from(first >> 5) | usize::from(second >> 4) << 3, second & 15)
        } else {
            (usize::from(first >> 4), first & 15)
        };
        for word in (0..4).filter(|w| enables & 1 << w == 0) {
            let (Some(lo), Some(hi)) = (next()?, next()?) else { return Ok(None) };
            let at = block * 8 + word * 2;
            let Some(slot) = map.get_mut(at..at + 2) else { return Ok(None) };
            slot.copy_from_slice(&[lo, hi]);
        }
    }
}

impl Efuse {
    /// What an unprogrammed array decodes to.
    pub fn erased() -> Self {
        Self { map: vec![0xff; MAP_BYTES].into_boxed_slice() }
    }

    fn programmed(&self, at: usize) -> Option<u8> {
        Some(self.map[at]).filter(|&b| b != 0xff)
    }

    /// The station address, unless it is erased, zero or multicast. Private: never log it.
    pub fn mac(&self) -> Option<[u8; 6]> {
        let mac: [u8; 6] = self.map[0x107..0x10d].try_into().ok()?;
        (mac != [0; 6] && mac[0] & 1 == 0).then_some(mac)
    }
    /// The front-end type. An erased one is unknown, and the radio must not transmit.
    pub fn rfe_type(&self) -> Option<u8> {
        self.programmed(0x0ca)
    }
    pub fn crystal_cap(&self) -> u8 {
        self.programmed(0x0b9).unwrap_or(0) & 0x3f
    }
    pub fn channel_plan(&self) -> u8 {
        self.programmed(0x0b8).unwrap_or(0x7f)
    }
    pub fn thermal_baseline(&self) -> Option<u8> {
        self.programmed(0x0ba)
    }
    pub fn board_option(&self) -> u8 {
        self.programmed(0x0c1).unwrap_or(0)
    }
    /// Whether Bluetooth, fitted or not, would use WLAN's antenna.
    pub fn shared_antenna(&self) -> bool {
        self.programmed(0x0c3).is_some_and(|b| b & 1 != 0)
    }
    pub fn feature_option(&self) -> Option<u8> {
        self.programmed(0x0c2)
    }
    pub fn usb_mode_switch(&self) -> bool {
        self.programmed(0x006).is_some_and(|b| b & 0x80 != 0)
    }
    /// Paths A to D; this chip has the first two.
    pub fn power_record(&self, path: usize) -> &PowerRecord {
        self.map[0x010 + path * 42..][..42].try_into().unwrap()
    }
}

impl<D: UsbDeviceCap, C: Clock> Bus<D, C> {
    pub fn read_efuse(&mut self) -> Result<Option<Efuse>, Error> {
        // The programming supply first, then the Wi-Fi bank.
        self.clear8(r::LDO_EFUSE_CTRL + 3, 0x80)?;
        self.clear8(r::LDO_EFUSE_CTRL + 1, 3)?;
        let idle = self.read32(r::EFUSE_CTRL)? & !(FLAG | 0x3_ffff);
        decode(|at| {
            self.write32(r::EFUSE_CTRL, idle | u32::from(at) << 8)?;
            let mut value = 0;
            self.poll("EFUSE read", 10, 100_000, |bus| {
                value = bus.read32(r::EFUSE_CTRL)?;
                Ok(value & FLAG != 0)
            })?;
            Ok(value as u8)
        })
    }
}
