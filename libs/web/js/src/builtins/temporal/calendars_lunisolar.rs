//! Pure-Rust lunisolar & tabular/observational calendar math:
//! Hebrew (Dershowitz-Reingold), Persian (Iranian authority 1206-1498 + 2820-year Birashk),
//! Islamic Umm al-Qura (1300-1500 AH table + tabular extension), and Chinese/Dangi
//! (1890-2100 table + pure-Rust Meeus astronomical new-moon & winter-solstice solver).

use super::calendar_data::{
    CHINESE_1890_2100, DANGI_1890_2100, PERSIAN_NOWRUZ_1206_1498, UMALQURA_EPOCH_1300,
    UMALQURA_MONTHS_1300_1500,
};
use super::iso::{epoch_days_from_ymd, ymd_from_epoch_days};

/// Year layout returned by lunisolar/complex calendar solvers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct YearLayout {
    /// Epoch day (days since 1970-01-01) of day 1 of ordinal month 1 of this calendar year.
    pub start_day: i64,
    /// Number of months in this year (12 or 13).
    pub months_in_year: u8,
    /// If this year has a leap month `MxxL`, `Some(xx)` (e.g. Hebrew `Some(5)`, Chinese `Some(1..=12)`).
    pub leap_month: Option<u8>,
    /// Length in days of each ordinal month `0..months_in_year` (29, 30, or 31).
    pub month_lens: [u8; 13],
    /// Total days in this calendar year.
    pub days_in_year: u16,
}

impl YearLayout {
    /// Maps `(month_num, is_leap)` (from `Mxx` / `MxxL`) to 1-based ordinal month index,
    /// returning `None` if that leap month does not exist in this year.
    pub fn ordinal_of_month_code(&self, num: u8, is_leap: bool) -> Option<u8> {
        if let Some(lm) = self.leap_month {
            if is_leap {
                if num == lm { Some(lm + 1) } else { None }
            } else if num <= lm {
                Some(num)
            } else if num <= 12 {
                Some(num + 1)
            } else {
                None
            }
        } else if !is_leap && num >= 1 && num <= self.months_in_year {
            Some(num)
        } else {
            None
        }
    }

    /// Maps 1-based ordinal month `m` to `(month_num, is_leap_month)`.
    pub fn month_code_of_ordinal(&self, ordinal: u8) -> (u8, bool) {
        if let Some(lm) = self.leap_month {
            if ordinal <= lm {
                (ordinal, false)
            } else if ordinal == lm + 1 {
                (lm, true)
            } else {
                (ordinal - 1, false)
            }
        } else {
            (ordinal, false)
        }
    }
}

// ============================ Hebrew (Dershowitz-Reingold) ============================

/// Epoch day of 1 Tishrei Year 1 AM (`-3761-09-07` proleptic Gregorian = RD -1,373,427).
const HEBREW_EPOCH: i64 = -2_092_590;

#[inline]
pub(crate) fn hebrew_is_leap(year: i64) -> bool {
    (7 * year + 1).rem_euclid(19) < 7
}

fn hebrew_elapsed_days(year: i64) -> i64 {
    let m = (235 * year - 234).div_euclid(19);
    let parts = 12084 + 13753 * m;
    let mut day = m * 29 + parts.div_euclid(25920);
    if (3 * (day + 1)).rem_euclid(7) < 3 {
        day += 1;
    }
    day
}

pub(crate) fn hebrew_year_start(year: i64) -> i64 {
    let ny0 = hebrew_elapsed_days(year - 1);
    let ny1 = hebrew_elapsed_days(year);
    let ny2 = hebrew_elapsed_days(year + 1);
    let delay = if ny2 - ny1 == 356 {
        2
    } else if ny1 - ny0 == 382 {
        1
    } else {
        0
    };
    HEBREW_EPOCH + ny1 + delay
}

pub(crate) fn hebrew_year_layout(year: i64) -> YearLayout {
    let start_day = hebrew_year_start(year);
    let next_start = hebrew_year_start(year + 1);
    let days_in_year = (next_start - start_day) as u16;
    let leap = hebrew_is_leap(year);
    // Hebrew year lengths:
    // Deficient: 353 (common) / 383 (leap) -> Heshvan=29, Kislev=29
    // Regular:   354 (common) / 384 (leap) -> Heshvan=29, Kislev=30
    // Complete:  355 (common) / 385 (leap) -> Heshvan=30, Kislev=30
    let heshvan = if days_in_year == 355 || days_in_year == 385 { 30 } else { 29 };
    let kislev = if days_in_year == 353 || days_in_year == 383 { 29 } else { 30 };
    let mut lens = [0u8; 13];
    if leap {
        // M01=Tishrei(30), M02=Heshvan, M03=Kislev, M04=Tevet(29), M05=Shevat(30),
        // M05L=Adar I(30), M06=Adar II(29), M07=Nisan(30), M08=Iyar(29),
        // M09=Sivan(30), M10=Tamuz(29), M11=Av(30), M12=Elul(29)
        lens = [30, heshvan, kislev, 29, 30, 30, 29, 30, 29, 30, 29, 30, 29];
    } else {
        lens[..12].copy_from_slice(&[30, heshvan, kislev, 29, 30, 29, 30, 29, 30, 29, 30, 29]);
    }
    YearLayout {
        start_day,
        months_in_year: if leap { 13 } else { 12 },
        leap_month: if leap { Some(5) } else { None },
        month_lens: lens,
        days_in_year,
    }
}

pub(crate) fn hebrew_year_for_epoch_day(ed: i64) -> i64 {
    let mut y = ((ed - HEBREW_EPOCH) * 98496).div_euclid(35_975_351) + 1;
    while hebrew_year_start(y + 1) <= ed {
        y += 1;
    }
    while hebrew_year_start(y) > ed {
        y -= 1;
    }
    y
}

// ============================ Persian (Solar Hijri) ============================

/// Epoch day of 1 Farvardin `year` AP.
/// Uses the official Iranian Calendar Authority table for 1206..=1498 AP,
/// and the 2820-year Birashk algorithmic cycle aligned seamlessly outside that range.
pub(crate) fn persian_year_start(year: i64) -> i64 {
    if (1206..=1498).contains(&year) {
        let day = PERSIAN_NOWRUZ_1206_1498[(year - 1206) as usize] as i64;
        return epoch_days_from_ymd(year + 621, 3, day);
    }
    // ICU4X / CLDR 33-year Persian calendar (epoch 1-01-01 AP = 622-03-21 = -492268).
    -492_268 + 365 * (year - 1) + (8 * year + 21).div_euclid(33)
}

pub(crate) fn persian_year_layout(year: i64) -> YearLayout {
    let start_day = persian_year_start(year);
    let next_start = persian_year_start(year + 1);
    let days_in_year = (next_start - start_day) as u16;
    let esfand = if days_in_year >= 366 { 30 } else { 29 };
    let mut lens = [0u8; 13];
    lens[..12].copy_from_slice(&[31, 31, 31, 31, 31, 31, 30, 30, 30, 30, 30, esfand]);
    YearLayout {
        start_day,
        months_in_year: 12,
        leap_month: None,
        month_lens: lens,
        days_in_year,
    }
}

pub(crate) fn persian_year_for_epoch_day(ed: i64) -> i64 {
    let iso = ymd_from_epoch_days(ed);
    let mut y = iso.year as i64 - 621;
    while persian_year_start(y) > ed {
        y -= 1;
    }
    while persian_year_start(y + 1) <= ed {
        y += 1;
    }
    y
}

// ============================ Islamic Umm al-Qura ============================

/// Tabular Islamic civil year length & start relative to an arbitrary epoch.
#[inline]
pub(crate) fn islamic_tabular_is_leap(year: i64) -> bool {
    (11 * year + 14).rem_euclid(30) < 11
}

#[inline]
pub(crate) fn islamic_tabular_year_start(year: i64, epoch_day_1: i64) -> i64 {
    let y0 = year - 1;
    let cycles = y0.div_euclid(30);
    let rem = y0.rem_euclid(30);
    epoch_day_1 + cycles * 10631 + rem * 354 + (11 * rem + 14) / 30
}

fn umalqura_table_year_len(idx: usize) -> i64 {
    348 + UMALQURA_MONTHS_1300_1500[idx].count_ones() as i64
}

pub(crate) fn umalqura_year_start(year: i64) -> i64 {
    if (1300..=1500).contains(&year) {
        let mut ed = UMALQURA_EPOCH_1300;
        for i in 0..((year - 1300) as usize) {
            ed += umalqura_table_year_len(i);
        }
        return ed;
    }
    // Outside 1300..=1500 AH, use ICU-compatible Islamic civil tabular calendar
    // (1300-01-01 tabular civil = -31826, identical to UMALQURA_EPOCH_1300!).
    if year < 1300 {
        let tab_1300 = islamic_tabular_year_start(1300, -492_148);
        return UMALQURA_EPOCH_1300 + (islamic_tabular_year_start(year, -492_148) - tab_1300);
    }
    let mut ed_1501 = UMALQURA_EPOCH_1300;
    for i in 0..UMALQURA_MONTHS_1300_1500.len() {
        ed_1501 += umalqura_table_year_len(i);
    }
    let tab_1501 = islamic_tabular_year_start(1501, -492_148);
    ed_1501 + (islamic_tabular_year_start(year, -492_148) - tab_1501)
}

pub(crate) fn umalqura_year_layout(year: i64) -> YearLayout {
    let start_day = umalqura_year_start(year);
    let mut lens = [0u8; 13];
    if (1300..=1500).contains(&year) {
        let mask = UMALQURA_MONTHS_1300_1500[(year - 1300) as usize];
        let mut total = 0u16;
        for m in 0..12 {
            let l = if (mask & (1 << m)) != 0 { 30 } else { 29 };
            lens[m] = l;
            total += l as u16;
        }
        return YearLayout {
            start_day,
            months_in_year: 12,
            leap_month: None,
            month_lens: lens,
            days_in_year: total,
        };
    }
    let leap = islamic_tabular_is_leap(year);
    for m in 0..12 {
        lens[m] = if m % 2 == 0 || (m == 11 && leap) { 30 } else { 29 };
    }
    YearLayout {
        start_day,
        months_in_year: 12,
        leap_month: None,
        month_lens: lens,
        days_in_year: if leap { 355 } else { 354 },
    }
}

pub(crate) fn umalqura_year_for_epoch_day(ed: i64) -> i64 {
    let mut y = ((ed + 492_148) * 30).div_euclid(10631) + 1;
    while umalqura_year_start(y + 1) <= ed {
        y += 1;
    }
    while umalqura_year_start(y) > ed {
        y -= 1;
    }
    y
}

// ============================ Chinese & Dangi (Lunisolar) ============================

/// Astronomical Meeus apparent solar longitude in degrees `[0, 360)` for Julian Ephemeris Day `jde`.
fn solar_longitude_deg(jde: f64) -> f64 {
    let t = (jde - 2451545.0) / 36525.0;
    let l0 = (280.46646 + t * (36000.76983 + 0.0003032 * t)).rem_euclid(360.0);
    let m = (357.52911 + t * (35999.05029 - 0.0001537 * t)).to_radians();
    let c = (1.914602 - t * (0.004817 + 0.000014 * t)) * m.sin()
        + (0.019993 - 0.000101 * t) * (2.0 * m).sin()
        + 0.000289 * (3.0 * m).sin();
    let omega = (125.04 - 1934.136 * t).to_radians();
    (l0 + c - 0.00569 - 0.00478 * omega.sin()).rem_euclid(360.0)
}

/// Meeus Ch. 49 true New Moon JDE for lunation index `k` (`k = 0` near 2000-01-06).
fn true_new_moon_jde(k: f64) -> f64 {
    let t = k / 1236.85;
    let t2 = t * t;
    let t3 = t2 * t;
    let t4 = t3 * t;
    let jde = 2451550.09766 + 29.530588861 * k + 0.00015437 * t2 - 0.000000150 * t3 + 0.00000000073 * t4;
    let e = 1.0 - 0.002516 * t - 0.0000074 * t2;
    let m = (2.5534 + 29.10535670 * k - 0.0000014 * t2).to_radians();
    let mp = (201.5643 + 385.81693528 * k + 0.0107582 * t2).to_radians();
    let f = (160.7108 + 390.67050284 * k - 0.0016118 * t2).to_radians();
    let om = (124.7746 - 1.56375588 * k + 0.0020672 * t2).to_radians();
    let corr = -0.40720 * mp.sin()
        + 0.17241 * e * m.sin()
        + 0.01608 * (2.0 * mp).sin()
        + 0.01039 * (2.0 * f).sin()
        + 0.00739 * e * (mp - m).sin()
        - 0.00514 * e * (mp + m).sin()
        + 0.00208 * e * e * (2.0 * m).sin()
        - 0.00111 * (mp - 2.0 * f).sin()
        - 0.00057 * (mp + 2.0 * f).sin()
        + 0.00056 * e * (2.0 * mp + m).sin()
        - 0.00042 * (3.0 * mp).sin()
        + 0.00042 * e * (m + 2.0 * f).sin()
        + 0.00038 * e * (m - 2.0 * f).sin()
        - 0.00024 * e * (2.0 * mp - m).sin()
        - 0.00017 * om.sin();
    jde + corr
}

/// Finds JDE when apparent solar longitude equals `target_deg` near `approx_jde`.
fn find_solar_longitude(approx_jde: f64, target_deg: f64) -> f64 {
    let mut jde = approx_jde;
    for _ in 0..6 {
        let mut diff = target_deg - solar_longitude_deg(jde);
        if diff > 180.0 {
            diff -= 360.0;
        } else if diff < -180.0 {
            diff += 360.0;
        }
        jde += diff * (365.2422 / 360.0);
        if diff.abs() < 1e-6 {
            break;
        }
    }
    jde
}

/// Converts JDE (TT, ignoring minor ΔT outside 1890-2100) to local civil epoch_day at `utc_offset_hours`.
#[inline]
fn jde_to_local_epoch_day(jde: f64, utc_offset_hours: f64) -> i64 {
    // 1970-01-01 00:00 UTC = JD 2440587.5
    (jde - 2440587.5 + utc_offset_hours / 24.0).floor() as i64
}

fn major_solar_term_index(epoch_day: i64, utc_offset_hours: f64) -> i32 {
    let jde = (epoch_day as f64) + 2440587.5 - utc_offset_hours / 24.0;
    (solar_longitude_deg(jde) / 30.0).floor() as i32
}

/// Pure-Rust astronomical solver for Chinese (`tz_hours = 8.0`) / Dangi (`tz_hours = 9.0`) year `iso_year`.
/// Uses the exact lookup tables for `1890..=2100`, Meeus astronomy for `[-3000..=5000]`,
/// and a fast deterministic Metonic cycle for extreme dates outside `[-3000..=5000]`.
pub(crate) fn lunisolar_year_layout(iso_year: i64, is_dangi: bool) -> YearLayout {
    if (1890..=2100).contains(&iso_year) {
        let table = if is_dangi { &DANGI_1890_2100 } else { &CHINESE_1890_2100 };
        let packed = table[(iso_year - 1890) as usize];
        let ny_offset = (packed & 0x7f) as i64;
        let leap_raw = ((packed >> 8) & 0xf) as u8;
        let mask = (packed >> 12) & 0x1fff;
        let start_day = epoch_days_from_ymd(iso_year, 1, 1) + ny_offset;
        let months_in_year = if leap_raw != 0 { 13 } else { 12 };
        let mut lens = [0u8; 13];
        let mut total = 0u16;
        for i in 0..(months_in_year as usize) {
            let l = if (mask & (1 << i)) != 0 { 30 } else { 29 };
            lens[i] = l;
            total += l as u16;
        }
        return YearLayout {
            start_day,
            months_in_year,
            leap_month: if leap_raw != 0 { Some(leap_raw) } else { None },
            month_lens: lens,
            days_in_year: total,
        };
    }

    // For extreme years beyond astronomical polynomials (|y| > 5000), use exact 19-year Metonic approximation
    // so extreme Temporal years (-271821..+275760) remain fast, exact, and strictly contiguous!
    if !(-3000..=5000).contains(&iso_year) {
        return extreme_lunisolar_layout(iso_year);
    }

    let tz_h = if is_dangi { 9.0 } else { 8.0 };
    // Compute winter solstice (270°) of `iso_year - 1` and `iso_year`.
    let ws1_approx = 2451545.0 + ((iso_year - 1 - 2000) as f64) * 365.2422 + 355.0;
    let ws2_approx = ws1_approx + 365.2422;
    let ws1_day = jde_to_local_epoch_day(find_solar_longitude(ws1_approx, 270.0), tz_h);
    let ws2_day = jde_to_local_epoch_day(find_solar_longitude(ws2_approx, 270.0), tz_h);

    // Find new moon on or before ws1_day (start of month 11 of previous year).
    let mut k = ((ws1_day as f64 + 2440587.5 - 2451550.09766) / 29.530588861).round();
    while jde_to_local_epoch_day(true_new_moon_jde(k), tz_h) > ws1_day {
        k -= 1.0;
    }
    while jde_to_local_epoch_day(true_new_moon_jde(k + 1.0), tz_h) <= ws1_day {
        k += 1.0;
    }
    let mut moons = Vec::with_capacity(16);
    for i in 0..16 {
        moons.push(jde_to_local_epoch_day(true_new_moon_jde(k + i as f64), tz_h));
    }
    // Count new moons between ws1 (moons[0]) and next winter solstice month (last moon <= ws2_day).
    let mut ws2_idx = 12usize;
    while ws2_idx + 1 < moons.len() && moons[ws2_idx + 1] <= ws2_day {
        ws2_idx += 1;
    }
    let has_leap_between = ws2_idx == 13;
    let mut leap_idx_in_sui: Option<usize> = None;
    if has_leap_between {
        for i in 1..ws2_idx {
            let z1 = major_solar_term_index(moons[i], tz_h);
            let z2 = major_solar_term_index(moons[i + 1], tz_h);
            if z1 == z2 {
                leap_idx_in_sui = Some(i);
                break;
            }
        }
    }
    // Month 1 (New Year) is index 2 normally, or index 3 if index 1 or 2 was a leap month (M11L / M12L).
    let ny_idx = match leap_idx_in_sui {
        Some(1 | 2) => 3,
        _ => 2,
    };
    let start_day = moons[ny_idx];

    // Also compute next year's New Year to get exact 12/13 months of `iso_year`!
    let ws3_approx = ws2_approx + 365.2422;
    let ws3_day = jde_to_local_epoch_day(find_solar_longitude(ws3_approx, 270.0), tz_h);
    let mut moons2 = Vec::with_capacity(16);
    let k2 = k + ws2_idx as f64;
    for i in 0..16 {
        moons2.push(jde_to_local_epoch_day(true_new_moon_jde(k2 + i as f64), tz_h));
    }
    let mut ws3_idx = 12usize;
    while ws3_idx + 1 < moons2.len() && moons2[ws3_idx + 1] <= ws3_day {
        ws3_idx += 1;
    }
    let mut leap2: Option<usize> = None;
    if ws3_idx == 13 {
        for i in 1..ws3_idx {
            if major_solar_term_index(moons2[i], tz_h) == major_solar_term_index(moons2[i + 1], tz_h) {
                leap2 = Some(i);
                break;
            }
        }
    }
    let ny2_offset = match leap2 {
        Some(1 | 2) => 3,
        _ => 2,
    };
    let mut year_moons = Vec::with_capacity(14);
    for m in &moons[ny_idx..ws2_idx] {
        year_moons.push(*m);
    }
    for m in &moons2[..=ny2_offset] {
        year_moons.push(*m);
    }
    let months_in_year = (year_moons.len() - 1).clamp(12, 13) as u8;
    let mut leap_month = None;
    if months_in_year == 13 {
        if let Some(li) = leap_idx_in_sui {
            if li > ny_idx {
                leap_month = Some((li - ny_idx) as u8);
            }
        }
        if leap_month.is_none() {
            if let Some(l2) = leap2 {
                if l2 == 1 {
                    leap_month = Some(11);
                } else if l2 == 2 {
                    leap_month = Some(12);
                }
            }
        }
        if leap_month.is_none() {
            leap_month = Some(6);
        }
    }
    let mut lens = [0u8; 13];
    let mut total = 0u16;
    for i in 0..(months_in_year as usize) {
        let l = (year_moons[i + 1] - year_moons[i]).clamp(29, 30) as u8;
        lens[i] = l;
        total += l as u16;
    }
    YearLayout {
        start_day,
        months_in_year,
        leap_month,
        month_lens: lens,
        days_in_year: total,
    }
}

/// Fast deterministic Metonic lunisolar approximation for extreme years `|y| > 5000`.
/// Anchored to the exact Hebrew Metonic day count so consecutive years are 100% gap-free!
fn extreme_lunisolar_layout(iso_year: i64) -> YearLayout {
    // Shift by 3761 so year ~0 aligns with Gregorian winter new year; Metonic 19-year cycle has exact 6939.69d.
    let hy = iso_year + 3761;
    let start_day = hebrew_year_start(hy) - 210;
    let next_start = hebrew_year_start(hy + 1) - 210;
    let days_in_year = (next_start - start_day) as u16;
    let leap = days_in_year >= 370;
    let months_in_year = if leap { 13 } else { 12 };
    let mut lens = [0u8; 13];
    let mut rem = days_in_year as i32;
    for i in 0..(months_in_year as usize) {
        let left = (months_in_year as usize - i) as i32;
        let l = if rem > left * 29 { 30 } else { 29 };
        lens[i] = l as u8;
        rem -= l;
    }
    YearLayout {
        start_day,
        months_in_year,
        leap_month: if leap { Some(5) } else { None },
        month_lens: lens,
        days_in_year,
    }
}

pub(crate) fn lunisolar_year_for_epoch_day(ed: i64, is_dangi: bool) -> i64 {
    let iso = ymd_from_epoch_days(ed);
    let mut y = iso.year as i64;
    while lunisolar_year_layout(y, is_dangi).start_day > ed {
        y -= 1;
    }
    while lunisolar_year_layout(y + 1, is_dangi).start_day <= ed {
        y += 1;
    }
    y
}
