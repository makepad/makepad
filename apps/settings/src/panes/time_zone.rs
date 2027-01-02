//! The time zone row of General: the zones to pick from, each with its time now.

use super::hardware::{Card, Control, Row};
use makepad_civil_time::LocalDateTime;
use makepad_os_abi::time_zone::PosixTz;
use makepad_wm_api::os_settings::HardwareAction;

/// One zone or two for each time kept somewhere, west to east. The desktop takes any IANA name;
/// one set elsewhere shows at the top.
pub const ZONES: [&str; 54] = [
    "Pacific/Honolulu", "America/Anchorage", "America/Los_Angeles", "America/Vancouver", "America/Phoenix", "America/Denver",
    "America/Chicago", "America/Mexico_City", "America/New_York", "America/Toronto", "America/Bogota", "America/Lima",
    "America/Halifax", "America/Santiago", "America/St_Johns", "America/Sao_Paulo", "America/Argentina/Buenos_Aires",
    "Atlantic/Azores", "UTC", "Europe/London", "Europe/Dublin", "Europe/Lisbon", "Africa/Lagos", "Europe/Amsterdam",
    "Europe/Berlin", "Europe/Madrid", "Europe/Paris", "Europe/Rome", "Europe/Stockholm", "Europe/Zurich", "Europe/Athens",
    "Europe/Helsinki", "Africa/Cairo", "Africa/Johannesburg", "Asia/Jerusalem", "Europe/Istanbul", "Europe/Moscow",
    "Africa/Nairobi", "Asia/Tehran", "Asia/Dubai", "Asia/Karachi", "Asia/Kolkata", "Asia/Kathmandu", "Asia/Dhaka",
    "Asia/Bangkok", "Asia/Shanghai", "Asia/Hong_Kong", "Asia/Singapore", "Australia/Perth", "Asia/Tokyo", "Asia/Seoul",
    "Australia/Brisbane", "Australia/Sydney", "Pacific/Auckland",
];

/// The clock in `zone` at `now`; UTC for a zone nothing knows.
fn local(zone: &str, now: i64) -> LocalDateTime {
    let offset = PosixTz::from_spec(zone.as_bytes()).unwrap_or(PosixTz::UTC).offset_at(now).0;
    LocalDateTime { offset, zoned: true, ..makepad_civil_time::utc(now + i64::from(offset)) }
}

/// `America/Los_Angeles` is Los Angeles; of a POSIX rule, the part before its dates.
fn city(zone: &str) -> String {
    zone.split(',').next().unwrap_or(zone).rsplit('/').next().unwrap_or(zone).replace('_', " ")
}

/// `UTC+5:30`.
fn offset_text(offset: i32) -> String {
    let minutes = offset.abs() / 60;
    match (offset, minutes % 60) {
        (0, _) => "UTC".into(),
        (_, 0) => format!("UTC{}{}", if offset < 0 { '\u{2212}' } else { '+' }, minutes / 60),
        (_, rest) => format!("UTC{}{}:{rest:02}", if offset < 0 { '\u{2212}' } else { '+' }, minutes / 60),
    }
}

/// `zone` is the desktop's; `None` where it does not set one.
pub fn card(zone: Option<&str>, now: i64) -> Card {
    let row = Row::new("Time zone");
    let row = match zone {
        None => row.note("This computer keeps its own time zone; its system settings change it."),
        Some(zone) => {
            let known = ZONES.iter().position(|z| *z == zone);
            let zones: Vec<&str> = known.is_none().then_some(zone).into_iter().chain(ZONES).collect();
            let here = local(zone, now);
            let name = if zone == "UTC" { String::new() } else { format!(" \u{00b7} {zone}") };
            row.note(format!("{}, {}{name} ({})", here.date_text(), here.hm(), offset_text(here.offset))).control(Control::Choice {
                labels: zones.iter().map(|z| format!("{} \u{00b7} {}", city(z), local(z, now).hm())).collect(),
                selected: known.unwrap_or(0),
                actions: zones.iter().map(|z| HardwareAction::SetTimeZone(z.to_string())).collect(),
            })
        }
    };
    Card::new("card_time", "Date & Time", vec![row])
}
