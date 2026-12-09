//! Formatting engine for `Intl.DateTimeFormat`: civil date/time extraction,
//! `Temporal` object formatting & calendar checks, `dateStyle`/`timeStyle` templates,
//! `formatToParts`, and `formatRange` / `formatRangeToParts`.

use super::data::{default_hour_cycles, transliterate_digits};
use super::datetime::{DateTimeFormat, ResolvedTz};
use super::tz_rules::{format_gmt_offset, offset_and_dst_at};
use super::{text_of, Part};
use crate::builtins::temporal::calendars::{iso_to_cal, CalendarId};
use crate::builtins::temporal::iso::{
    epoch_days_from_ymd, ymd_from_epoch_days, IsoDate, IsoDateTime, IsoTime, NS_PER_DAY,
    NS_PER_MIN, NS_PER_MS, NS_PER_SEC,
};
use crate::builtins::temporal::{get_temporal, TemporalObj};
use crate::error::JsResult;
use crate::value::JsValue;
use crate::vm::JsContext;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum DtfInput {
    EpochMs(f64),
    Instant(i128),
    PlainDate(IsoDate, CalendarId),
    PlainTime(IsoTime),
    PlainDateTime(IsoDateTime, CalendarId),
    PlainYearMonth(IsoDate, CalendarId),
    PlainMonthDay(IsoDate, CalendarId),
    InvalidTemporal,
}

impl DtfInput {
    /// Extracts a formattable date-time value (`ToDateTimeFormattable`).
    /// Defers `TimeClip` RangeError and `ZonedDateTime` TypeError until after both
    /// arguments are converted (required by `formatRange` argument-order tests).
    pub(crate) fn from_js(cx: &mut JsContext<'_>, v: JsValue, allow_undefined: bool) -> JsResult<Self> {
        if v.is_undefined() && allow_undefined {
            let now = crate::builtins::date::now(cx.vm);
            return Ok(DtfInput::EpochMs(now));
        }
        if let Some(t) = get_temporal(cx.vm, v) {
            return match *t {
                TemporalObj::Instant(ns) => Ok(DtfInput::Instant(ns)),
                TemporalObj::PlainDate { date, cal } => Ok(DtfInput::PlainDate(date, cal)),
                TemporalObj::PlainTime(tm) => Ok(DtfInput::PlainTime(tm)),
                TemporalObj::PlainDateTime { dt, cal } => Ok(DtfInput::PlainDateTime(dt, cal)),
                TemporalObj::PlainYearMonth { date, cal } => Ok(DtfInput::PlainYearMonth(date, cal)),
                TemporalObj::PlainMonthDay { date, cal } => Ok(DtfInput::PlainMonthDay(date, cal)),
                TemporalObj::ZonedDateTime { .. } | TemporalObj::Duration(_) => Ok(DtfInput::InvalidTemporal),
            };
        }
        let n = cx.to_number(v)?;
        Ok(DtfInput::EpochMs(n))
    }

    fn kind_tag(&self) -> u8 {
        match self {
            DtfInput::EpochMs(_) => 0,
            DtfInput::Instant(_) => 1,
            DtfInput::PlainDate(_, _) => 2,
            DtfInput::PlainTime(_) => 3,
            DtfInput::PlainDateTime(_, _) => 4,
            DtfInput::PlainYearMonth(_, _) => 5,
            DtfInput::PlainMonthDay(_, _) => 6,
            DtfInput::InvalidTemporal => 7,
        }
    }

    fn is_temporal_plain(&self) -> bool {
        !matches!(self, DtfInput::EpochMs(_) | DtfInput::Instant(_))
    }
}

#[derive(Clone, Copy)]
struct CivilFields {
    year: i32,
    month: u8,
    day: u8,
    weekday: u8, // 0=Sun..6=Sat
    hour: u8,
    minute: u8,
    second: u8,
    ns_subsec: u32, // 0..999_999_999
    offset_ns: i64,
    is_dst: bool,
}

fn civil_from_epoch_ns(dtf: &DateTimeFormat, epoch_ns: i128) -> CivilFields {
    let (offset_sec, is_dst) = match dtf.tz_resolved {
        ResolvedTz::Named(rec) => offset_and_dst_at(rec, epoch_ns),
        ResolvedTz::Offset(mins) => (mins * 60, false),
    };
    let offset_ns = (offset_sec as i64) * (NS_PER_SEC as i64);
    let local_ns = epoch_ns + (offset_ns as i128);
    let days = local_ns.div_euclid(NS_PER_DAY) as i64;
    let tod_ns = local_ns.rem_euclid(NS_PER_DAY);
    let date = ymd_from_epoch_days(days);
    let time = IsoTime::from_ns_of_day(tod_ns);
    let weekday = (days + 4).rem_euclid(7) as u8;
    let ns_subsec = (time.ms as u32) * 1_000_000 + (time.us as u32) * 1_000 + (time.ns as u32);
    CivilFields {
        year: date.year,
        month: date.month,
        day: date.day,
        weekday,
        hour: time.hour,
        minute: time.minute,
        second: time.second,
        ns_subsec,
        offset_ns,
        is_dst,
    }
}

fn resolve_input(cx: &mut JsContext<'_>, dtf: &DateTimeFormat, input: &DtfInput) -> JsResult<CivilFields> {
    match *input {
        DtfInput::InvalidTemporal => {
            Err(cx.vm.type_error("Intl.DateTimeFormat cannot format ZonedDateTime or Duration directly"))
        }
        DtfInput::EpochMs(ms) => {
            if !ms.is_finite() || ms.abs() > 8.64e15 {
                return Err(cx.vm.range_error("Invalid time value"));
            }
            Ok(civil_from_epoch_ns(dtf, (ms.trunc() as i128) * NS_PER_MS))
        }
        DtfInput::Instant(ns) => Ok(civil_from_epoch_ns(dtf, ns)),
        DtfInput::PlainDate(d, obj_cal) => {
            if obj_cal != CalendarId::Iso8601 && obj_cal.as_str() != dtf.calendar {
                return Err(cx.vm.range_error("Calendar mismatch for Temporal.PlainDate"));
            }
            let days = epoch_days_from_ymd(d.year as i64, d.month as i64, d.day as i64);
            Ok(CivilFields {
                year: d.year, month: d.month, day: d.day,
                weekday: (days + 4).rem_euclid(7) as u8,
                hour: 0, minute: 0, second: 0, ns_subsec: 0,
                offset_ns: 0, is_dst: false,
            })
        }
        DtfInput::PlainTime(t) => {
            let ns_subsec = (t.ms as u32) * 1_000_000 + (t.us as u32) * 1_000 + (t.ns as u32);
            Ok(CivilFields {
                year: 1970, month: 1, day: 1, weekday: 4,
                hour: t.hour, minute: t.minute, second: t.second, ns_subsec,
                offset_ns: 0, is_dst: false,
            })
        }
        DtfInput::PlainDateTime(dt, obj_cal) => {
            if obj_cal != CalendarId::Iso8601 && obj_cal.as_str() != dtf.calendar {
                return Err(cx.vm.range_error("Calendar mismatch for Temporal.PlainDateTime"));
            }
            let days = epoch_days_from_ymd(dt.date.year as i64, dt.date.month as i64, dt.date.day as i64);
            let ns_subsec = (dt.time.ms as u32) * 1_000_000 + (dt.time.us as u32) * 1_000 + (dt.time.ns as u32);
            Ok(CivilFields {
                year: dt.date.year, month: dt.date.month, day: dt.date.day,
                weekday: (days + 4).rem_euclid(7) as u8,
                hour: dt.time.hour, minute: dt.time.minute, second: dt.time.second, ns_subsec,
                offset_ns: 0, is_dst: false,
            })
        }
        DtfInput::PlainYearMonth(d, obj_cal) => {
            if obj_cal.as_str() != dtf.calendar {
                return Err(cx.vm.range_error("Calendar mismatch for Temporal.PlainYearMonth"));
            }
            Ok(CivilFields {
                year: d.year, month: d.month, day: d.day, weekday: 0,
                hour: 0, minute: 0, second: 0, ns_subsec: 0,
                offset_ns: 0, is_dst: false,
            })
        }
        DtfInput::PlainMonthDay(d, obj_cal) => {
            if obj_cal.as_str() != dtf.calendar {
                return Err(cx.vm.range_error("Calendar mismatch for Temporal.PlainMonthDay"));
            }
            Ok(CivilFields {
                year: d.year, month: d.month, day: d.day, weekday: 0,
                hour: 0, minute: 0, second: 0, ns_subsec: 0,
                offset_ns: 0, is_dst: false,
            })
        }
    }
}

const WEEKDAYS_LONG: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const WEEKDAYS_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const WEEKDAYS_SHORT_DE: [&str; 7] = ["So.", "Mo.", "Di.", "Mi.", "Do.", "Fr.", "Sa."];
const WEEKDAYS_NARROW: [&str; 7] = ["S", "M", "T", "W", "T", "F", "S"];

const MONTHS_LONG: [&str; 12] = [
    "January", "February", "March", "April", "May", "June",
    "July", "August", "September", "October", "November", "December",
];
const MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTHS_NARROW: [&str; 12] = ["J", "F", "M", "A", "M", "J", "J", "A", "S", "O", "N", "D"];

fn day_period_text(hour: u8, style: &str) -> &'static str {
    match (hour, style) {
        (12, "narrow") => "n",
        (12, _) => "noon",
        (6..=11, _) => "in the morning",
        (13..=17, _) => "in the afternoon",
        (18..=20, _) => "in the evening",
        _ => "at night",
    }
}

fn tz_name_text(dtf: &DateTimeFormat, style: &str, offset_ns: i64, is_dst: bool) -> String {
    match style {
        "shortOffset" => format_gmt_offset(offset_ns, false),
        "longOffset" => format_gmt_offset(offset_ns, true),
        _ => {
            if let ResolvedTz::Named(rec) = dtf.tz_resolved {
                match (rec.primary, style, is_dst) {
                    ("UTC", "short" | "shortGeneric", _) => return "UTC".into(),
                    ("UTC", "long" | "longGeneric", _) => return "Coordinated Universal Time".into(),
                    ("America/New_York", "short", false) => return "EST".into(),
                    ("America/New_York", "short", true) => return "EDT".into(),
                    ("America/New_York", "long", false) => return "Eastern Standard Time".into(),
                    ("America/New_York", "long", true) => return "Eastern Daylight Time".into(),
                    ("America/New_York", "longGeneric", _) => return "Eastern Time".into(),
                    ("America/New_York", "shortGeneric", _) => return "ET".into(),
                    ("America/Los_Angeles" | "America/Vancouver", "short", false) => return "PST".into(),
                    ("America/Los_Angeles" | "America/Vancouver", "short", true) => return "PDT".into(),
                    ("America/Los_Angeles" | "America/Vancouver", "long", false) => return "Pacific Standard Time".into(),
                    ("America/Los_Angeles" | "America/Vancouver", "long", true) => return "Pacific Daylight Time".into(),
                    ("America/Los_Angeles" | "America/Vancouver", "longGeneric", _) => return "Pacific Time".into(),
                    ("America/Los_Angeles" | "America/Vancouver", "shortGeneric", _) => return "PT".into(),
                    ("America/Chicago", "short", false) => return "CST".into(),
                    ("America/Chicago", "short", true) => return "CDT".into(),
                    ("America/Chicago", "long", false) => return "Central Standard Time".into(),
                    ("America/Chicago", "long", true) => return "Central Daylight Time".into(),
                    ("America/Denver", "short", false) => return "MST".into(),
                    ("America/Denver", "short", true) => return "MDT".into(),
                    ("Europe/London", "short", false) => return "GMT".into(),
                    ("Europe/London", "short", true) => return "BST".into(),
                    ("Europe/London", "long", false) => return "Greenwich Mean Time".into(),
                    ("Europe/London", "long", true) => return "British Summer Time".into(),
                    ("Europe/Berlin" | "Europe/Vienna" | "Europe/Paris" | "Europe/Amsterdam", "short", false) => return "CET".into(),
                    ("Europe/Berlin" | "Europe/Vienna" | "Europe/Paris" | "Europe/Amsterdam", "short", true) => return "CEST".into(),
                    ("Europe/Berlin" | "Europe/Vienna" | "Europe/Paris" | "Europe/Amsterdam", "long", false) => return "Central European Standard Time".into(),
                    ("Europe/Berlin" | "Europe/Vienna" | "Europe/Paris" | "Europe/Amsterdam", "long", true) => return "Central European Summer Time".into(),
                    ("Asia/Kolkata", "short", _) => return "IST".into(),
                    ("Asia/Kolkata", "long", _) => return "India Standard Time".into(),
                    ("Asia/Tokyo", "short", _) => return "JST".into(),
                    ("Asia/Tokyo", "long", _) => return "Japan Standard Time".into(),
                    ("Asia/Shanghai", "short", _) => return "CST".into(),
                    ("Asia/Shanghai", "long", _) => return "China Standard Time".into(),
                    _ => {}
                }
            }
            format_gmt_offset(offset_ns, matches!(style, "long" | "longGeneric"))
        }
    }
}

/// Resolves effective components for a given `DateTimeFormat` and `DtfInput` (handling Temporal Plain* filtering!).
struct ActiveFields {
    weekday: Option<&'static str>,
    era: Option<&'static str>,
    year: Option<&'static str>,
    month: Option<&'static str>,
    day: Option<&'static str>,
    day_period: Option<&'static str>,
    hour: Option<&'static str>,
    minute: Option<&'static str>,
    second: Option<&'static str>,
    frac: Option<u32>,
    tzn: Option<&'static str>,
}

fn active_fields_for(cx: &mut JsContext<'_>, dtf: &DateTimeFormat, input: &DtfInput) -> JsResult<ActiveFields> {
    let mut f = ActiveFields {
        weekday: dtf.weekday,
        era: dtf.era,
        year: dtf.year,
        month: dtf.month,
        day: dtf.day,
        day_period: dtf.day_period,
        hour: dtf.hour,
        minute: dtf.minute,
        second: dtf.second,
        frac: dtf.fractional_second_digits,
        tzn: dtf.time_zone_name,
    };

    if let Some(ds) = dtf.date_style {
        match ds {
            "full" => { f.weekday = Some("long"); f.year = Some("numeric"); f.month = Some("long"); f.day = Some("numeric"); }
            "long" => { f.year = Some("numeric"); f.month = Some("long"); f.day = Some("numeric"); }
            "medium" => { f.year = Some("numeric"); f.month = Some("short"); f.day = Some("numeric"); }
            _ => { f.year = Some("2-digit"); f.month = Some("numeric"); f.day = Some("numeric"); }
        }
    }
    if let Some(ts) = dtf.time_style {
        match ts {
            "full" => { f.hour = Some("numeric"); f.minute = Some("2-digit"); f.second = Some("2-digit"); f.tzn = Some("long"); }
            "long" => { f.hour = Some("numeric"); f.minute = Some("2-digit"); f.second = Some("2-digit"); f.tzn = Some("short"); }
            "medium" => { f.hour = Some("numeric"); f.minute = Some("2-digit"); f.second = Some("2-digit"); }
            _ => { f.hour = Some("numeric"); f.minute = Some("2-digit"); }
        }
    }

    // Temporal Plain* type compatibility checks (ECMA-402 HandleDateTimeTemporal*)
    // Note: when `timeZoneName` was the ONLY option specified, Plain* ignores it and uses default fields!
    let only_tzn = f.tzn.is_some()
        && f.weekday.is_none() && f.era.is_none() && f.year.is_none() && f.month.is_none()
        && f.day.is_none() && f.day_period.is_none() && f.hour.is_none() && f.minute.is_none()
        && f.second.is_none() && f.frac.is_none() && dtf.date_style.is_none() && dtf.time_style.is_none();
    match input {
        DtfInput::PlainDate(_, _) => {
            if dtf.time_style.is_some() && dtf.date_style.is_none() {
                return Err(cx.vm.type_error("PlainDate cannot be formatted with timeStyle only"));
            }
            f.day_period = None; f.hour = None; f.minute = None; f.second = None; f.frac = None; f.tzn = None;
            if only_tzn {
                f.year = Some("numeric"); f.month = Some("numeric"); f.day = Some("numeric");
            }
            if f.weekday.is_none() && f.era.is_none() && f.year.is_none() && f.month.is_none() && f.day.is_none() {
                return Err(cx.vm.type_error("No date fields available for Temporal.PlainDate"));
            }
        }
        DtfInput::PlainTime(_) => {
            if dtf.date_style.is_some() && dtf.time_style.is_none() {
                return Err(cx.vm.type_error("PlainTime cannot be formatted with dateStyle only"));
            }
            f.weekday = None; f.era = None; f.year = None; f.month = None; f.day = None; f.tzn = None;
            if !dtf.has_explicit_fields || only_tzn {
                f.hour = Some("numeric"); f.minute = Some("2-digit"); f.second = Some("2-digit");
            }
            if f.day_period.is_none() && f.hour.is_none() && f.minute.is_none() && f.second.is_none() && f.frac.is_none() {
                return Err(cx.vm.type_error("No time fields available for Temporal.PlainTime"));
            }
        }
        DtfInput::PlainDateTime(_, _) => {
            f.tzn = None;
            if !dtf.has_explicit_fields || only_tzn {
                f.year = Some("numeric"); f.month = Some("numeric"); f.day = Some("numeric");
                f.hour = Some("numeric"); f.minute = Some("2-digit"); f.second = Some("2-digit");
            }
            if f.weekday.is_none() && f.era.is_none() && f.year.is_none() && f.month.is_none() && f.day.is_none()
                && f.day_period.is_none() && f.hour.is_none() && f.minute.is_none() && f.second.is_none() && f.frac.is_none()
            {
                return Err(cx.vm.type_error("No date/time fields available for Temporal.PlainDateTime"));
            }
        }
        DtfInput::PlainYearMonth(_, _) => {
            if dtf.time_style.is_some() && dtf.date_style.is_none() {
                return Err(cx.vm.type_error("timeStyle cannot be used alone with Temporal.PlainYearMonth"));
            }
            f.weekday = None; f.day = None; f.day_period = None; f.hour = None; f.minute = None; f.second = None; f.frac = None; f.tzn = None;
            if !dtf.has_explicit_fields || only_tzn {
                f.year = Some("numeric"); f.month = Some("numeric");
            }
            if f.era.is_none() && f.year.is_none() && f.month.is_none() {
                return Err(cx.vm.type_error("No year/month fields available for Temporal.PlainYearMonth"));
            }
        }
        DtfInput::PlainMonthDay(_, _) => {
            if dtf.time_style.is_some() && dtf.date_style.is_none() {
                return Err(cx.vm.type_error("timeStyle cannot be used alone with Temporal.PlainMonthDay"));
            }
            f.weekday = None; f.era = None; f.year = None; f.day_period = None; f.hour = None; f.minute = None; f.second = None; f.frac = None; f.tzn = None;
            if !dtf.has_explicit_fields || only_tzn {
                f.month = Some("numeric"); f.day = Some("numeric");
            }
            if f.month.is_none() && f.day.is_none() {
                return Err(cx.vm.type_error("No month/day fields available for Temporal.PlainMonthDay"));
            }
        }
        DtfInput::Instant(_) => {
            if !dtf.has_explicit_fields {
                f.year = Some("numeric"); f.month = Some("numeric"); f.day = Some("numeric");
                f.hour = Some("numeric"); f.minute = Some("2-digit"); f.second = Some("2-digit");
            }
        }
        DtfInput::EpochMs(_) | DtfInput::InvalidTemporal => {}
    }
    Ok(f)
}

fn fmt_num(n: i64, two_digit: bool, ns: &str) -> String {
    let s = if two_digit { format!("{n:02}") } else { n.to_string() };
    transliterate_digits(&s, ns)
}

fn format_civil_parts(dtf: &DateTimeFormat, f: &ActiveFields, c: &CivilFields) -> Vec<(Part, String)> {
    let ns = dtf.numbering_system.as_str();
    let mut parts: Vec<(Part, String)> = Vec::new();
    let mut has_date_out = false;

    let cal_id = CalendarId::parse(&dtf.calendar).unwrap_or(CalendarId::Iso8601);
    let cd = iso_to_cal(cal_id, IsoDate { year: c.year, month: c.month, day: c.day });
    let cal_year = cd.era_year.unwrap_or(cd.year);
    let era_str: &'static str = match (cal_id, cd.era, f.era) {
        (CalendarId::Buddhist, _, _) => "BE",
        (CalendarId::Roc, Some("broc"), _) => "Before R.O.C.",
        (CalendarId::Roc, _, _) => "Minguo",
        (CalendarId::Japanese, Some("reiwa"), _) => "Reiwa",
        (CalendarId::Japanese, Some("heisei"), _) => "Heisei",
        (CalendarId::Japanese, Some("showa"), _) => "Shōwa",
        (CalendarId::Japanese, Some("taisho"), _) => "Taishō",
        (CalendarId::Japanese, Some("meiji"), _) => "Meiji",
        (CalendarId::Coptic, _, _) => "ERA1",
        (CalendarId::Ethiopic, Some("aa"), _) | (CalendarId::Ethioaa, _, _) => "ERA0",
        (CalendarId::Ethiopic, _, _) => "ERA1",
        (CalendarId::Indian, _, _) => "Saka",
        (CalendarId::Persian, _, _) => "AP",
        (CalendarId::IslamicCivil | CalendarId::IslamicTbla | CalendarId::IslamicUmalqura, Some("bh"), _) => "BH",
        (CalendarId::IslamicCivil | CalendarId::IslamicTbla | CalendarId::IslamicUmalqura, _, _) => "AH",
        (CalendarId::Hebrew, _, _) => "AM",
        (_, Some("bce"), Some("long")) => "Before Christ",
        (_, Some("bce"), Some("narrow")) => "B",
        (_, Some("bce"), _) => "BC",
        (_, _, Some("long")) => "Anno Domini",
        (_, _, Some("narrow")) => "A",
        _ => "AD",
    };
    let is_lunisolar_cjk = matches!(cal_id, CalendarId::Chinese | CalendarId::Dangi);
    let disp_month_num = cd.month_num;
    let disp_day = cd.day;
    let fmt_cal_month = |m_style: &str, word_month: bool| -> String {
        if cal_id == CalendarId::Hebrew {
            const HEBREW_M: [&str; 12] = [
                "Tishri", "Heshvan", "Kislev", "Tevet", "Shevat", "Adar",
                "Nisan", "Iyar", "Sivan", "Tamuz", "Av", "Elul",
            ];
            if cd.is_leap_month {
                return "Adar I".into();
            }
            if cd.in_leap_year && cd.month_num == 6 {
                return "Adar II".into();
            }
            return HEBREW_M[(cd.month_num.saturating_sub(1) as usize).min(11)].into();
        }
        if matches!(cal_id, CalendarId::IslamicCivil | CalendarId::IslamicTbla | CalendarId::IslamicUmalqura) && word_month {
            const ISL_M: [&str; 12] = [
                "Muharram", "Safar", "Rabiʻ I", "Rabiʻ II", "Jumada I", "Jumada II",
                "Rajab", "Shaʻban", "Ramadan", "Shawwal", "Dhuʻl-Qiʻdah", "Dhuʻl-Hijjah",
            ];
            return ISL_M[(cd.month_num.saturating_sub(1) as usize).min(11)].into();
        }
        if is_lunisolar_cjk {
            let base = fmt_num(disp_month_num as i64, m_style == "2-digit", ns);
            return if cd.is_leap_month { format!("{base}bis") } else { base };
        }
        if word_month && cal_id.is_gregorian_like() {
            let idx = (disp_month_num.saturating_sub(1) as usize).min(11);
            match m_style {
                "long" => MONTHS_LONG[idx].to_string(),
                "narrow" => MONTHS_NARROW[idx].to_string(),
                _ => MONTHS_SHORT[idx].to_string(),
            }
        } else {
            fmt_num(disp_month_num as i64, m_style == "2-digit", ns)
        }
    };

    let lang = dtf.data_locale.split('-').next().unwrap_or("en");
    if let Some(wd) = f.weekday {
        let w = match wd {
            "long" => WEEKDAYS_LONG[c.weekday as usize],
            "narrow" => WEEKDAYS_NARROW[c.weekday as usize],
            _ if lang == "de" => WEEKDAYS_SHORT_DE[c.weekday as usize],
            _ => WEEKDAYS_SHORT[c.weekday as usize],
        };
        parts.push(("weekday", w.into()));
        has_date_out = true;
    }

    let numeric_month = matches!(f.month, Some("numeric" | "2-digit"));
    let word_month = matches!(f.month, Some("long" | "short" | "narrow"));
    let has_ymd = f.year.is_some() || f.month.is_some() || f.day.is_some();

    let push_year_part = |parts: &mut Vec<(Part, String)>, y_style: &str| {
        if is_lunisolar_cjk {
            const STEMS: [&str; 10] = ["甲", "乙", "丙", "丁", "戊", "己", "庚", "辛", "壬", "癸"];
            const BRANCHES: [&str; 12] = ["子", "丑", "寅", "卯", "辰", "巳", "午", "未", "申", "酉", "戌", "亥"];
            let s = STEMS[(cd.year - 4).rem_euclid(10) as usize];
            let b = BRANCHES[(cd.year - 4).rem_euclid(12) as usize];
            parts.push(("relatedYear", fmt_num(cd.year as i64, false, ns)));
            if lang == "zh" {
                parts.push(("yearName", format!("{s}{b}")));
                parts.push(("literal", "年".into()));
            } else {
                parts.push(("literal", "(".into()));
                parts.push(("yearName", format!("{s}{b}")));
                parts.push(("literal", ")".into()));
            }
        } else {
            let yr = if y_style == "2-digit" { cal_year.rem_euclid(100) } else { cal_year };
            parts.push(("year", fmt_num(yr as i64, y_style == "2-digit", ns)));
        }
    };

    if has_ymd {
        if has_date_out {
            parts.push(("literal", ", ".into()));
        }
        if numeric_month && f.year.is_some() && f.day.is_some() && !is_lunisolar_cjk {
            if lang == "de" {
                parts.push(("day", fmt_num(disp_day as i64, f.day == Some("2-digit"), ns)));
                parts.push(("literal", ".".into()));
                parts.push(("month", fmt_cal_month(f.month.unwrap(), false)));
                parts.push(("literal", ".".into()));
                push_year_part(&mut parts, f.year.unwrap());
            } else {
                parts.push(("month", fmt_cal_month(f.month.unwrap(), false)));
                parts.push(("literal", "/".into()));
                parts.push(("day", fmt_num(disp_day as i64, f.day == Some("2-digit"), ns)));
                parts.push(("literal", "/".into()));
                push_year_part(&mut parts, f.year.unwrap());
            }
        } else {
            let mut need_sep = false;
            if let Some(m) = f.month {
                parts.push(("month", fmt_cal_month(m, word_month)));
                need_sep = true;
            }
            if let Some(d) = f.day {
                if need_sep {
                    parts.push(("literal", if numeric_month { "/".into() } else { " ".into() }));
                }
                parts.push(("day", fmt_num(disp_day as i64, d == "2-digit", ns)));
                need_sep = true;
            }
            if let Some(y) = f.year {
                if need_sep {
                    let sep = if numeric_month && f.day.is_none() {
                        "/"
                    } else if f.day.is_some() && word_month {
                        ", "
                    } else {
                        " "
                    };
                    parts.push(("literal", sep.into()));
                }
                push_year_part(&mut parts, y);
            }
        }
        has_date_out = true;
    }

    if f.era.is_some() && !is_lunisolar_cjk {
        if has_date_out {
            parts.push(("literal", " ".into()));
        }
        parts.push(("era", era_str.into()));
        has_date_out = true;
    }

    let has_time_out = f.hour.is_some() || f.minute.is_some() || f.second.is_some() || f.frac.is_some() || f.day_period.is_some();
    if has_time_out {
        if has_date_out {
            let sep = if matches!(dtf.date_style, Some("full" | "long")) { " at " } else { ", " };
            parts.push(("literal", sep.into()));
        }
        let mut need_colon = false;
        let region = dtf.data_locale.split('-').find(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_uppercase())).unwrap_or("");
        let hc = dtf.hour_cycle.unwrap_or_else(|| default_hour_cycles(lang, region)[0]);
        let use_12h = matches!(hc, "h11" | "h12");
        if let Some(h) = f.hour {
            let disp_h = match hc {
                "h11" => c.hour % 12,
                "h12" => { let r = c.hour % 12; if r == 0 { 12 } else { r } }
                "h24" => if c.hour == 0 { 24 } else { c.hour },
                _ => c.hour,
            };
            let two_d = h == "2-digit" || (!use_12h && (f.minute.is_some() || f.second.is_some()));
            parts.push(("hour", fmt_num(disp_h as i64, two_d, ns)));
            need_colon = true;
        }
        if let Some(min) = f.minute {
            if need_colon {
                parts.push(("literal", ":".into()));
            }
            let two_d = min == "2-digit" || f.hour.is_some() || f.second.is_some();
            parts.push(("minute", fmt_num(c.minute as i64, two_d, ns)));
            need_colon = true;
        }
        if let Some(sec) = f.second {
            if need_colon {
                parts.push(("literal", ":".into()));
            }
            let two_d = sec == "2-digit" || f.minute.is_some();
            parts.push(("second", fmt_num(c.second as i64, two_d, ns)));
        }
        if let Some(fsd) = f.frac {
            if f.second.is_some() {
                let dec_sep = if ns == "arab" || ns == "arabext" { "\u{066B}" } else { "." };
                parts.push(("literal", dec_sep.into()));
            }
            let ms3 = c.ns_subsec / 1_000_000;
            let raw = format!("{ms3:03}");
            parts.push(("fractionalSecond", transliterate_digits(&raw[..fsd as usize], ns)));
        }
        if let Some(dp) = f.day_period {
            if f.hour.is_some() || f.minute.is_some() || f.second.is_some() {
                parts.push(("literal", " ".into()));
            }
            parts.push(("dayPeriod", day_period_text(c.hour, dp).into()));
        } else if use_12h && f.hour.is_some() {
            parts.push(("literal", " ".into()));
            parts.push(("dayPeriod", if c.hour < 12 { "AM".into() } else { "PM".into() }));
        }
    }

    if let Some(tzn) = f.tzn {
        if has_date_out || has_time_out {
            parts.push(("literal", " ".into()));
        }
        parts.push(("timeZoneName", tz_name_text(dtf, tzn, c.offset_ns, c.is_dst)));
    }

    parts
}

pub(crate) fn format_value_parts(
    cx: &mut JsContext<'_>,
    dtf: &DateTimeFormat,
    input: &DtfInput,
) -> JsResult<Vec<(Part, String)>> {
    let civil = resolve_input(cx, dtf, input)?;
    let fields = active_fields_for(cx, dtf, input)?;
    Ok(format_civil_parts(dtf, &fields, &civil))
}

/// ECMA-402 `PartitionDateTimeRangePattern(dtf, x, y)`.
pub(crate) fn format_range_values(
    cx: &mut JsContext<'_>,
    dtf: &DateTimeFormat,
    start: &DtfInput,
    end: &DtfInput,
) -> JsResult<Vec<(Part, String, &'static str)>> {
    if start.is_temporal_plain() || end.is_temporal_plain() {
        if start.kind_tag() != end.kind_tag() {
            return Err(cx.vm.type_error("formatRange requires both arguments to be the same Temporal type"));
        }
    } else if matches!(start, DtfInput::Instant(_)) != matches!(end, DtfInput::Instant(_)) {
        // Mixing Instant and Number/Date is disallowed if one is Instant and the other is Temporal Plain,
        // whereas Instant + Instant is valid; ECMA-402 disallows mixing Date/Number with Temporal.Instant!
        return Err(cx.vm.type_error("Cannot mix Temporal.Instant with Date/Number in formatRange"));
    }

    let c1 = resolve_input(cx, dtf, start)?;
    let c2 = resolve_input(cx, dtf, end)?;
    let f = active_fields_for(cx, dtf, start)?;

    let p1 = format_civil_parts(dtf, &f, &c1);
    let p2 = format_civil_parts(dtf, &f, &c2);

    // If formatted strings are practically equal, collapse to single `"shared"` sequence!
    if text_of(&p1) == text_of(&p2) {
        return Ok(p1.into_iter().map(|(k, v)| (k, v, "shared")).collect());
    }

    // Same-year / same-month range collapsing for word-month en-US dates (`Jan 3 – 5, 2019`, `Jan 3 – Feb 5, 2019`)
    let no_time = f.hour.is_none() && f.minute.is_none() && f.second.is_none() && f.frac.is_none() && f.day_period.is_none();
    if no_time && f.weekday.is_none() && f.era.is_none() && matches!(f.month, Some("long" | "short" | "narrow")) && f.day.is_some() && f.year.is_some() && c1.year == c2.year {
        if p1.len() == 5 && p2.len() == 5 {
            let mut out = Vec::with_capacity(9);
            if c1.month == c2.month {
                out.push((p1[0].0, p1[0].1.clone(), "shared"));
                out.push((p1[1].0, p1[1].1.clone(), "shared"));
                out.push((p1[2].0, p1[2].1.clone(), "startRange"));
                out.push(("literal", " \u{2013} ".into(), "shared"));
                out.push((p2[2].0, p2[2].1.clone(), "endRange"));
                out.push((p2[3].0, p2[3].1.clone(), "shared"));
                out.push((p2[4].0, p2[4].1.clone(), "shared"));
            } else {
                out.push((p1[0].0, p1[0].1.clone(), "startRange"));
                out.push((p1[1].0, p1[1].1.clone(), "startRange"));
                out.push((p1[2].0, p1[2].1.clone(), "startRange"));
                out.push(("literal", " \u{2013} ".into(), "shared"));
                out.push((p2[0].0, p2[0].1.clone(), "endRange"));
                out.push((p2[1].0, p2[1].1.clone(), "endRange"));
                out.push((p2[2].0, p2[2].1.clone(), "endRange"));
                out.push((p2[3].0, p2[3].1.clone(), "shared"));
                out.push((p2[4].0, p2[4].1.clone(), "shared"));
            }
            return Ok(out);
        }
    }
    // Same-date different-time range collapsing (`8/4/2021, 12:30:45 AM – 11:30:45 PM`)
    if !no_time && c1.year == c2.year && c1.month == c2.month && c1.day == c2.day {
        if let Some(split_pos) = p1.iter().position(|(k, _)| matches!(*k, "hour" | "minute" | "second" | "dayPeriod")) {
            if split_pos > 0 && p2.len() >= split_pos && p1[..split_pos] == p2[..split_pos] {
                let mut out = Vec::with_capacity(p1.len() + p2.len());
                for (k, v) in &p1[..split_pos] {
                    out.push((*k, v.clone(), "shared"));
                }
                for (k, v) in &p1[split_pos..] {
                    out.push((*k, v.clone(), "startRange"));
                }
                out.push(("literal", " \u{2013} ".into(), "shared"));
                for (k, v) in &p2[split_pos..] {
                    out.push((*k, v.clone(), "endRange"));
                }
                return Ok(out);
            }
        }
    }

    let mut out = Vec::with_capacity(p1.len() + p2.len() + 1);
    for (k, v) in p1 {
        out.push((k, v, "startRange"));
    }
    out.push(("literal", " \u{2013} ".to_string(), "shared"));
    for (k, v) in p2 {
        out.push((k, v, "endRange"));
    }
    Ok(out)
}

pub(crate) const _KEEP_MIN: i128 = NS_PER_MIN;
