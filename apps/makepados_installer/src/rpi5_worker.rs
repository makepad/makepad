#![forbid(unsafe_code)]
//! Pi jobs share the installer's device worker and elevated USB writer. All
//! staging, hashing, media checks, read-back and cleanup stay on that thread.

use crate::usb_stick::{self, DriveAddr, UsbDrive};
use crate::x86_esp_image::{mib, scratch_dir};
use rpi5_img::{Build, Progress};
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub enum Destination {
    Card(UsbDrive),
    Image(PathBuf),
    Tryboot(PathBuf),
}

pub(crate) fn run(build: &Build, dest: &Destination, dry_run: bool, mut publish: impl FnMut(u8, String)) -> Result<String, String> {
    // At most one update per percentage point of each stage, even for
    // callbacks that report individual files or sectors.
    let mut last = None;
    let mut report = |p: Progress| {
        let percent = (p.done.saturating_mul(100) / p.total.max(1)).min(100) as u8;
        if last == Some((p.stage, percent)) { return; }
        last = Some((p.stage, percent));
        let bytes = if p.bytes > 0 { format!(" · {}", mib(p.bytes)) } else { String::new() };
        publish(percent, format!("{} · {percent}%{bytes}", p.stage));
    };
    if let Destination::Card(drive) = dest {
        if dry_run != (drive.addr == DriveAddr::Sim) {
            return Err("The write mode changed. Refresh the card list and confirm the card again.".into());
        }
    }
    let scratch = if dry_run || matches!(dest, Destination::Card(_)) { Some(scratch_dir("pi5")?) } else { None };
    let result = match dest {
        Destination::Tryboot(path) => {
            let out = scratch.as_ref().map(|dir| dir.join("kit"));
            build.stage_tryboot(out.as_deref().unwrap_or(path), &mut report)
                .map(|()| format!("Kit saved in {}. Copy it to the Pi over SSH and run deploy-tryboot.sh there.", path.display()))
        }
        Destination::Image(path) => {
            let out = scratch.as_ref().map(|dir| dir.join("pi5.img"));
            build.build_sd_image(out.as_deref().unwrap_or(path), &mut report)
                .map(|()| format!("SD image saved to {}.", path.display()))
        }
        Destination::Card(drive) => {
            let image = scratch.as_ref().expect("card writes always use a staging folder").join("pi5.img");
            build.build_sd_image(&image, &mut report).and_then(|()| usb_stick::write_card(&image, drive, dry_run, &mut report))
        }
    };
    if let Some(dir) = scratch {
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            return Err(format!("{} Could not remove {} ({e}).", result.unwrap_or_else(|e| e), dir.display()));
        }
    }
    match result {
        Ok(_) if dry_run && !matches!(dest, Destination::Card(_)) => Ok("Dry run complete. The temporary build was removed.".into()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulated_card_reports_hash_write_and_readback() {
        let dir = scratch_dir("pi5-write-test").unwrap();
        let image = dir.join("card.img");
        std::fs::write(&image, [0x55; 1024]).unwrap();
        let mut completed = vec![];
        let text = usb_stick::write_card(&image, &UsbDrive::simulated(), true, &mut |p| {
            if p.done == p.total {
                assert_eq!(p.bytes, 1024);
                completed.push(p.stage);
            }
        }).unwrap();
        assert_eq!(completed, ["Check image", "Write SD card", "Verify SD card"]);
        assert!(text.contains("SHA-256 matches"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
