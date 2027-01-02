#![forbid(unsafe_code)]
//! What System Settings (`apps/settings`, a module of this process) is told
//! about the machine beyond the saved settings, and what it asks of it: the
//! encrypted vault, the crash reports, the time zone, the drives a person plugged
//! in and the O3 pre-warm. The window is the settings app's; nothing here draws.

pub mod crashes;
pub mod time_zone;
pub mod vault;

use makepad_wm_api::os_settings::{CacheClear, PrewarmState, PrewarmStatus, VolumeRow};

/// The drives a person plugged in, from `/proc/mounts`: what is mounted under
/// `/mnt` or `/media`. Sizes are not in that table.
pub fn mounted_volumes(mounts: &str) -> Vec<VolumeRow> {
    mounts
        .lines()
        .filter_map(|line| {
            let path = line.split_whitespace().nth(1)?.replace("\\040", " ");
            if !(path.starts_with("/mnt/") || path.starts_with("/media/")) {
                return None;
            }
            let label = path.rsplit('/').next().unwrap_or_default().to_string();
            Some(VolumeRow { label, path, ..Default::default() })
        })
        .collect()
}

/// The O3 pre-warm coordinator's JSON report (`PrewarmStatusSnapshot::to_json`).
pub fn prewarm_status(json: &str) -> Option<PrewarmStatus> {
    let report = makepad_strict_json::parse(json.as_bytes()).ok()?;
    let count = |key: &str| report.get(key).and_then(|v| v.as_u64()).map(|n| u32::try_from(n).unwrap_or(u32::MAX));
    let state = match report.get("state")?.as_str()? {
        "running" => PrewarmState::Running,
        "paused" => PrewarmState::Paused,
        _ => PrewarmState::Idle,
    };
    Some(PrewarmStatus {
        state,
        done: count("done")?,
        total: count("total")?,
        cached: count("already_compiled")?.saturating_add(count("linked_from_cache")?),
    })
}

/// The same report's word on clearing the cache; a host that has none cannot clear it.
pub fn cache_clear(json: &str) -> Option<CacheClear> {
    let report = makepad_strict_json::parse(json.as_bytes()).ok()?;
    let text = |key: &str| report.get(key).and_then(|v| v.as_str()).unwrap_or_default();
    Some(match text("cache_clear") {
        "idle" => CacheClear::Ready,
        "running" => CacheClear::Running,
        "done" => CacheClear::Done,
        "reclaiming" => CacheClear::Reclaiming,
        "failed" => CacheClear::Failed(text("cache_clear_error").to_string()),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drives_are_what_is_mounted_for_a_person() {
        let mounts = "/dev/root / ext4 rw 0 0\n/dev/sda1 /mnt/usb0 vfat rw 0 0\n/dev/sdb1 /media/a/My\\040Card exfat rw 0 0\nproc /proc proc rw 0 0\n";
        let found = mounted_volumes(mounts);
        assert_eq!(found.iter().map(|v| (v.label.as_str(), v.path.as_str())).collect::<Vec<_>>(), [("usb0", "/mnt/usb0"), ("My Card", "/media/a/My Card")]);
        assert!(found.iter().all(|v| !v.can_eject && v.total_bytes.is_none()));
    }

    #[test]
    fn the_prewarm_report_is_read() {
        let json = r#"{"state":"paused","app":"code","done":7,"total":12,"already_compiled":2,"linked_from_cache":3,"paused":true}"#;
        assert_eq!(prewarm_status(json), Some(PrewarmStatus { state: PrewarmState::Paused, done: 7, total: 12, cached: 5 }));
        assert_eq!(prewarm_status("{}"), None);
        for (report, clear) in [
            ("{}", None),
            (r#"{"cache_clear":"idle","cache_clear_error":""}"#, Some(CacheClear::Ready)),
            (r#"{"cache_clear":"running"}"#, Some(CacheClear::Running)),
            (r#"{"cache_clear":"done"}"#, Some(CacheClear::Done)),
            (r#"{"cache_clear":"reclaiming"}"#, Some(CacheClear::Reclaiming)),
            (r#"{"cache_clear":"failed","cache_clear_error":"no store"}"#, Some(CacheClear::Failed("no store".into()))),
        ] {
            assert_eq!(cache_clear(report), clear, "{report}");
        }
    }

    /// The text the host's `the_first_report_offers_the_desktop_a_prewarm_and_a_clear` pins.
    #[test]
    fn the_hosts_first_report_offers_both_actions() {
        let json = r#"{"state":"idle","app":"","done":0,"total":0,"already_compiled":0,"linked_from_cache":0,"compiled_o3":0,"compiled_fallback":0,"elapsed_ms":0,"paused":false,"workers":4,"queued":[],"completed":[],"last_error":null,"pause_reason":null,"apps_ready":0,"apps_total":0,"cache_clear":"idle","cache_clear_error":""}"#;
        assert_eq!(prewarm_status(json), Some(PrewarmStatus { state: PrewarmState::Idle, done: 0, total: 0, cached: 0 }));
        assert_eq!(cache_clear(json), Some(CacheClear::Ready));
    }
}
