#![forbid(unsafe_code)]
//! MakepadOS's time zone: one line in a file that local time, and so the bar's clock and every
//! app, follows as soon as it changes. Other systems keep their own time zone and are never
//! written to.

use crate::os_settings_store::write_atomic;
use makepad_os_abi::time_zone::{PosixTz, TIME_ZONE_PATH};
use std::path::PathBuf;

pub struct TimeZoneFile(PathBuf);

impl TimeZoneFile {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        TimeZoneFile(path.into())
    }

    /// This machine's; `None` where the desktop does not set the time zone. Off MakepadOS,
    /// `MAKEPAD_TIME_ZONE_FILE` names a file to stand in for it, to look at the setting: the
    /// system's own clock does not follow that one.
    pub fn system() -> Option<Self> {
        if cfg!(makepad_os) {
            return Some(Self::new(TIME_ZONE_PATH));
        }
        std::env::var_os("MAKEPAD_TIME_ZONE_FILE").map(Self::new)
    }

    /// The zone in force: UTC until one is set, and for a file local time cannot read.
    pub fn current(&self) -> String {
        let text = std::fs::read_to_string(&self.0).unwrap_or_default();
        let zone = text.trim();
        if PosixTz::from_spec(zone.as_bytes()).is_some() { zone } else { "UTC" }.to_string()
    }

    pub fn set(&self, zone: &str) -> Result<(), String> {
        if PosixTz::from_spec(zone.as_bytes()).is_none() {
            return Err(format!("There is no time zone {zone}."));
        }
        write_atomic(&self.0, format!("{}\n", zone.trim()).as_bytes()).map_err(|e| format!("The time zone could not be saved: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::bar::clock_text;

    #[test]
    fn a_zone_is_kept_and_the_clock_shows_its_time() {
        let root = std::env::temp_dir().join(format!("wm-time-zone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let file = TimeZoneFile::new(root.join("etc/tz"));
        // the bar at `utc` in the zone the file names
        let bar = |utc: i64| {
            let offset = PosixTz::from_spec(file.current().as_bytes()).unwrap().offset_at(utc).0;
            clock_text(&makepad_civil_time::utc(utc + i64::from(offset)).into(), false)
        };
        let (winter, summer) = (1_768_519_800, 1_784_158_200); // 2026-01-15 and 2026-07-15, 23:30 UTC
        assert_eq!((file.current().as_str(), bar(winter).as_str()), ("UTC", "Thursday 23:30"));
        file.set("Europe/Amsterdam").unwrap();
        assert_eq!(std::fs::read_to_string(root.join("etc/tz")).unwrap(), "Europe/Amsterdam\n");
        assert_eq!((bar(winter).as_str(), bar(summer).as_str()), ("Friday 00:30", "Thursday 01:30"));
        file.set("Asia/Tokyo").unwrap();
        assert_eq!(bar(winter), "Friday 08:30");
        assert!(file.set("Mars/Olympus").unwrap_err().contains("Mars/Olympus"));
        assert_eq!(file.current(), "Asia/Tokyo", "a refused zone changes nothing");
        std::fs::write(root.join("etc/tz"), "CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        assert_eq!(bar(summer), "Thursday 01:30");
        std::fs::write(root.join("etc/tz"), "nonsense").unwrap();
        assert_eq!(file.current(), "UTC", "what local time makes of it");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(not(makepad_os))]
    #[test]
    fn another_system_keeps_its_own_time_zone() {
        if std::env::var_os("MAKEPAD_TIME_ZONE_FILE").is_none() {
            assert!(TimeZoneFile::system().is_none());
        }
    }
}
