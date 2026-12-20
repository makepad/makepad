#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CivilDateTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub weekday: u8,
    pub yday: u16,
}

pub fn leap(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

pub fn month_len(year: i32, month: u8) -> u8 {
    match month {
        2 => 28 + u8::from(leap(year)),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => 0,
    }
}

// March starts each arithmetic year, so its possible leap day is always last.
pub fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = (i64::from(month) + 9) % 12;
    era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * m + 2) / 5 + i64::from(day) - 1 - 719468
}

pub fn civil_to_unix_secs(dt: CivilDateTime) -> Option<i64> {
    if dt.day == 0 || dt.day > month_len(dt.year, dt.month) || dt.hour > 23 || dt.minute > 59 || dt.second > 59 {
        return None;
    }
    Some(days_from_civil(dt.year, dt.month, dt.day) * 86400 + i64::from(dt.hour) * 3600 + i64::from(dt.minute) * 60 + i64::from(dt.second))
}

/// Saturates at the first and last second representable with an i32 civil year.
pub fn unix_secs_to_civil(unix_secs: i64) -> CivilDateTime {
    let secs = unix_secs.clamp(days_from_civil(i32::MIN, 1, 1) * 86400, days_from_civil(i32::MAX, 12, 31) * 86400 + 86399);
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let z = days + 719468;
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let m = (5 * doy + 2) / 153;
    let month = ((m + 2) % 12 + 1) as u8;
    let year = (z.div_euclid(146097) * 400 + yoe + i64::from(month <= 2)) as i32;
    CivilDateTime {
        year,
        month,
        day: (doy - (153 * m + 2) / 5 + 1) as u8,
        hour: (tod / 3600) as u8,
        minute: (tod / 60 % 60) as u8,
        second: (tod % 60) as u8,
        weekday: (days + 4).rem_euclid(7) as u8,
        yday: (days - days_from_civil(year, 1, 1)) as u16,
    }
}
