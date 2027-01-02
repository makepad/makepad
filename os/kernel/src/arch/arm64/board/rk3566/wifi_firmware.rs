//! The Wi-Fi chip's firmware files of the stock system, docs/hw-specs/wq9201s-sdio.md "Owner's
//! files": whether they are all there, with the sizes of the known release, and the contents of the five
//! images among them. Those stay in memory: nothing of them is logged or stored.
#![forbid(unsafe_code)]

use super::emmc_log::{self, Fault};
use core::fmt;
use wireless::sdio::wq9201s::firmware::FirmwareSet;

/// In `/lib/firmware`, with their sizes in bytes.
pub const FILES: [(&str, u64); 6] = [("wq9201_fw_wifi_1_1_sdio.bin", 330_396), ("wq9201_fw_dtop_1_1_sdio.bin", 106_612), ("wq9201_fw_bt_1_1_uart.bin", 51_324),
    ("wq9201_phy_1_1_4366_0102.bin", 12_288), ("wq9201_oem_1_1_0366.bin", 256), ("wq_wlan_settings.ini", 231)];

/// The first of [`FILES`] are the images that the chip gets.
const IMAGES: usize = 5;
/// For all of them, one behind the other.
pub const ROOM: usize = {
    let (mut room, mut n) = (0, 0);
    while n < IMAGES {
        room += FILES[n].1 as usize;
        n += 1;
    }
    room
};
/// Both names of the folder. The first may lead over a link that the reader does not follow.
const FOLDERS: [&str; 2] = ["/lib/firmware/", "/usr/lib/firmware/"];
const LONGEST_PATH: usize = 64;

/// Why the images are not complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadFault {
    NoMemory,
    /// Less than [`TRIAL_LEFT_NS`] of the trial is left.
    TrialEnds,
    /// This file could not be read, in the second of the two folders.
    File(&'static str, Fault),
    /// This file is shorter than in the known release.
    Size(&'static str, usize),
}

/// The radio is only booted with this much of a boot trial left.
pub const TRIAL_LEFT_NS: u64 = super::sdio::WIFI_BUDGET_US * 1000;

/// Reads the five images into `room`, which has [`ROOM`] bytes, with `read`: it fills the front of a buffer
/// with the file at a path and returns its size. Whether the contents are right is for the loader to check.
pub fn read_images(room: &mut [u8], mut read: impl FnMut(&str, &mut [u8]) -> Result<usize, Fault>) -> Result<FirmwareSet<'_>, LoadFault> {
    let mut images: [&[u8]; IMAGES] = [&[]; IMAGES];
    let mut rest = room;
    for (image, (name, size)) in images.iter_mut().zip(FILES) {
        let (to, behind) = rest.split_at_mut_checked(size as usize).ok_or(LoadFault::NoMemory)?;
        rest = behind;
        let mut found = Err(Fault::Ext4("path too long"));
        for folder in FOLDERS {
            let mut path = [0; LONGEST_PATH];
            let Some(path) = join(&mut path, folder, name) else { break };
            found = read(path, to);
            if found.is_ok() { break; }
        }
        let len = found.map_err(|e| LoadFault::File(name, e))?;
        if len != to.len() { return Err(LoadFault::Size(name, len)); }
        *image = to;
    }
    let [wifi, dtop, bt, phy, oem] = images;
    Ok(FirmwareSet { dtop, oem, bt, phy, wifi })
}

fn join<'a>(path: &'a mut [u8; LONGEST_PATH], folder: &str, name: &str) -> Option<&'a str> {
    let len = folder.len() + name.len();
    let path = path.get_mut(..len)?;
    let (front, back) = path.split_at_mut(folder.len());
    front.copy_from_slice(folder.as_bytes());
    back.copy_from_slice(name.as_bytes());
    core::str::from_utf8(path).ok()
}

/// The size of each of `FILES`, `None` for one that is missing, or why nobody knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found(pub Result<emmc_log::Sizes<{ FILES.len() }>, Fault>);

impl Found {
    pub fn is_match(&self) -> bool { self.0.is_ok_and(|sizes| sizes == FILES.map(|(_, size)| Some(size))) }
}

impl fmt::Display for Found {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sizes = match &self.0 {
            Ok(sizes) => sizes,
            Err(e) => return write!(f, "not checked, match=false: {e:?}"),
        };
        write!(f, "found={}/{} sizes=[", sizes.iter().flatten().count(), sizes.len())?;
        for (n, size) in sizes.iter().enumerate() {
            if n != 0 { f.write_str(", ")?; }
            match size {
                Some(size) => write!(f, "{size}")?,
                None => f.write_str("missing")?,
            }
        }
        write!(f, "] match={}", self.is_match())
    }
}
