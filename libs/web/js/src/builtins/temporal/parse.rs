//! Strict TC39 Temporal / RFC 9557 ISO-8601 string parser for dates, times,
//! instants, zoned date-times, durations, calendars, and time zones.

use super::calendars::{cal_md_from_fields, cal_ym_from_fields, iso_to_cal, CalendarId};
use super::iso::*;

#[derive(Clone, Debug)]
pub struct ParsedIso {
    pub date: Option<IsoDate>,
    pub time: Option<IsoTime>,
    pub z: bool,
    pub offset_ns: Option<i64>,
    pub offset_has_subminute: bool,
    pub tz_annotation: Option<(String, bool)>,
    pub calendar: Option<String>,
}

/// Validates and canonicalizes a bare calendar identifier (`CanonicalizeCalendar`).
pub fn canonicalize_calendar(s: &str) -> Result<CalendarId, &'static str> {
    CalendarId::parse(s).ok_or("Unsupported calendar")
}

/// Parses a bare time zone identifier (no ISO datetime string wrapper).
/// Accepts ASCII case-insensitive IANA names (including `"UTC"`) or `[+-]HH[:MM]` (no seconds!).
pub fn parse_timezone_identifier(s: &str) -> Result<TimeZone, &'static str> {
    if s.eq_ignore_ascii_case("UTC") {
        return Ok(TimeZone::Utc);
    }
    let b = s.as_bytes();
    if let Some((sign, rest)) = parse_sign_prefix(b) {
        let (h, m, rem) = parse_offset_hm(rest).ok_or("Invalid time zone identifier")?;
        if !rem.is_empty() {
            return Err("Invalid time zone identifier");
        }
        let ns = (sign as i64) * ((h as i64) * 3600 + (m as i64) * 60) * 1_000_000_000;
        return Ok(TimeZone::Offset(if ns == 0 { 0 } else { ns }));
    }
    if let Some(rec) = crate::builtins::intl::tz_rules::lookup_tz(s) {
        return Ok(TimeZone::Named(rec));
    }
    Err("Invalid time zone identifier")
}

/// Parses a UTC offset string for ZonedDateTime `offset` fields (allows optional
/// `:SS[.fffffffff]` or `SS[.fffffffff]`).
pub fn parse_offset_string(s: &str) -> Result<i64, &'static str> {
    let b = s.as_bytes();
    let (ns, rest, _) = parse_utc_offset(b, true).ok_or("Invalid UTC offset string")?;
    if !rest.is_empty() {
        return Err("Invalid UTC offset string");
    }
    Ok(ns)
}

/// Accepts ASCII `+` and `-` only (RFC 9557 / TC39 Temporal).
fn parse_sign_prefix(b: &[u8]) -> Option<(i8, &[u8])> {
    if let Some(rest) = b.strip_prefix(b"+") {
        Some((1, rest))
    } else if let Some(rest) = b.strip_prefix(b"-") {
        Some((-1, rest))
    } else {
        None
    }
}

fn parse_digits(b: &[u8], n: usize) -> Option<(u32, &[u8])> {
    if b.len() < n {
        return None;
    }
    let mut v = 0u32;
    for &c in &b[..n] {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (c - b'0') as u32;
    }
    Some((v, &b[n..]))
}

/// Parses `HH`, `HH:MM`, or `HHMM` (no seconds).
fn parse_offset_hm(b: &[u8]) -> Option<(u8, u8, &[u8])> {
    let (h, rest) = parse_digits(b, 2)?;
    if h > 23 {
        return None;
    }
    if let Some(after_colon) = rest.strip_prefix(b":") {
        let (m, rest2) = parse_digits(after_colon, 2)?;
        if m > 59 {
            return None;
        }
        Some((h as u8, m as u8, rest2))
    } else if rest.len() >= 2 && rest[0].is_ascii_digit() && rest[1].is_ascii_digit() {
        let (m, rest2) = parse_digits(rest, 2)?;
        if m > 59 {
            return None;
        }
        Some((h as u8, m as u8, rest2))
    } else {
        Some((h as u8, 0, rest))
    }
}

/// Parses `[+-]HH([:]MM([:]SS([.,]fffffffff)?)?)?`. Returns `(ns, rest, has_subminute)`.
fn parse_utc_offset(b: &[u8], allow_subminute: bool) -> Option<(i64, &[u8], bool)> {
    let (sign, rest) = parse_sign_prefix(b)?;
    let (h, rest) = parse_digits(rest, 2)?;
    if h > 23 {
        return None;
    }
    let (m, rest, extended) = if let Some(r) = rest.strip_prefix(b":") {
        let (m, r2) = parse_digits(r, 2)?;
        if m > 59 { return None; }
        (m, r2, Some(true))
    } else if rest.len() >= 2 && rest[0].is_ascii_digit() {
        let (m, r2) = parse_digits(rest, 2)?;
        if m > 59 { return None; }
        (m, r2, Some(false))
    } else {
        (0, rest, None)
    };
    let mut s = 0u32;
    let mut frac_ns = 0u64;
    let mut has_subminute = false;
    let mut rest = rest;
    if let Some(is_ext) = extended {
        let sec_part = if is_ext {
            rest.strip_prefix(b":")
        } else if rest.len() >= 2 && rest[0].is_ascii_digit() {
            Some(rest)
        } else {
            None
        };
        if let Some(r) = sec_part {
            if !allow_subminute {
                return None;
            }
            let (sec, r2) = parse_digits(r, 2)?;
            if sec > 59 {
                return None;
            }
            s = sec;
            has_subminute = true;
            rest = r2;
            if matches!(rest.first(), Some(b'.' | b',')) {
                let (ns, r3) = parse_fraction(&rest[1..])?;
                frac_ns = ns as u64;
                rest = r3;
            }
        }
    }
    let total = ((h as i64) * 3600 + (m as i64) * 60 + (s as i64)) * 1_000_000_000 + frac_ns as i64;
    let signed = (sign as i64) * total;
    Some((if signed == 0 { 0 } else { signed }, rest, has_subminute))
}

fn parse_fraction(b: &[u8]) -> Option<(u32, &[u8])> {
    let mut count = 0usize;
    let mut ns = 0u32;
    let mut scale = 100_000_000u32;
    while count < b.len() && b[count].is_ascii_digit() {
        if count >= 9 {
            return None;
        }
        ns += (b[count] - b'0') as u32 * scale;
        scale /= 10;
        count += 1;
    }
    if count == 0 {
        return None;
    }
    Some((ns, &b[count..]))
}

/// Parses ISO year: `YYYY` or `[+-]YYYYYY` (rejecting `-000000`).
fn parse_year(b: &[u8]) -> Option<(i32, &[u8])> {
    if let Some((sign, rest)) = parse_sign_prefix(b) {
        let (y, rest2) = parse_digits(rest, 6)?;
        if sign < 0 && y == 0 {
            return None;
        }
        Some(((sign as i32) * (y as i32), rest2))
    } else {
        let (y, rest) = parse_digits(b, 4)?;
        Some((y as i32, rest))
    }
}

/// Parses `YYYY-MM-DD` or `YYYYMMDD` (with extended `±YYYYYY`).
fn parse_date_part(b: &[u8]) -> Option<(IsoDate, &[u8])> {
    let (year, rest) = parse_year(b)?;
    let (month, day, rest) = if let Some(r) = rest.strip_prefix(b"-") {
        let (m, r) = parse_digits(r, 2)?;
        let r = r.strip_prefix(b"-")?;
        let (d, r) = parse_digits(r, 2)?;
        (m, d, r)
    } else {
        let (m, r) = parse_digits(rest, 2)?;
        let (d, r) = parse_digits(r, 2)?;
        (m, d, r)
    };
    if !is_valid_iso_date(year as i64, month as i64, day as i64) {
        return None;
    }
    Some((IsoDate { year, month: month as u8, day: day as u8 }, rest))
}

/// Parses `HH[:MM[:SS[.fffffffff]]]` or `HH[MM[SS[.fffffffff]]]`.
/// Allows leap second `60` (clamped to `59`).
fn parse_time_part(b: &[u8]) -> Option<(IsoTime, &[u8])> {
    let (h, rest) = parse_digits(b, 2)?;
    if h > 23 {
        return None;
    }
    let (m, rest, extended) = if let Some(r) = rest.strip_prefix(b":") {
        let (m, r2) = parse_digits(r, 2)?;
        if m > 59 { return None; }
        (m, r2, Some(true))
    } else if rest.len() >= 2 && rest[0].is_ascii_digit() {
        let (m, r2) = parse_digits(rest, 2)?;
        if m > 59 { return None; }
        (m, r2, Some(false))
    } else {
        return Some((IsoTime { hour: h as u8, ..Default::default() }, rest));
    };
    let sec_start = match extended {
        Some(true) => rest.strip_prefix(b":"),
        Some(false) if rest.len() >= 2 && rest[0].is_ascii_digit() => Some(rest),
        _ => None,
    };
    let Some(r) = sec_start else {
        return Some((IsoTime { hour: h as u8, minute: m as u8, ..Default::default() }, rest));
    };
    let (mut s, mut rest) = parse_digits(r, 2)?;
    if s == 60 {
        s = 59;
    } else if s > 59 {
        return None;
    }
    let mut frac_ns = 0u32;
    if matches!(rest.first(), Some(b'.' | b',')) {
        let (ns, r2) = parse_fraction(&rest[1..])?;
        frac_ns = ns;
        rest = r2;
    }
    let ms = (frac_ns / 1_000_000) as u16;
    let us = ((frac_ns / 1_000) % 1_000) as u16;
    let ns = (frac_ns % 1_000) as u16;
    Some((IsoTime { hour: h as u8, minute: m as u8, second: s as u8, ms, us, ns }, rest))
}

/// Parses RFC 9557 bracketed annotations `[tz]` and `[key=value]` after date/time.
fn parse_annotations(mut rest: &[u8], check_calendar: bool) -> Result<(Option<(String, bool)>, Option<String>), &'static str> {
    let mut tz: Option<(String, bool)> = None;
    let mut calendar: Option<String> = None;
    let mut calendar_critical = false;
    let mut first = true;
    while let Some(after_open) = rest.strip_prefix(b"[") {
        let close = after_open.iter().position(|&c| c == b']').ok_or("Unclosed annotation")?;
        let inner = &after_open[..close];
        rest = &after_open[close + 1..];
        if inner.is_empty() {
            return Err("Empty annotation");
        }
        let (critical, body) = match inner.strip_prefix(b"!") {
            Some(b) => (true, b),
            None => (false, inner),
        };
        if let Some(eq) = body.iter().position(|&c| c == b'=') {
            let key = &body[..eq];
            let val = &body[eq + 1..];
            if !is_valid_annotation_key(key) || !is_valid_annotation_value(val) {
                return Err("Invalid annotation syntax");
            }
            if key == b"u-ca" {
                let cal_str = std::str::from_utf8(val).map_err(|_| "Invalid UTF-8")?;
                if calendar.is_none() {
                    calendar = Some(cal_str.to_string());
                    calendar_critical = critical;
                } else if critical || calendar_critical {
                    return Err("Duplicate critical calendar annotation");
                }
            } else if critical {
                return Err("Unknown critical annotation");
            }
        } else {
            if !first || tz.is_some() {
                return Err("Unexpected time zone annotation");
            }
            let tz_str = std::str::from_utf8(body).map_err(|_| "Invalid UTF-8")?;
            validate_tz_annotation_syntax(tz_str)?;
            tz = Some((tz_str.to_string(), critical));
        }
        first = false;
    }
    if !rest.is_empty() {
        return Err("Trailing characters in ISO string");
    }
    if check_calendar {
        if let Some(ref c) = calendar {
            canonicalize_calendar(c)?;
        }
    }
    Ok((tz, calendar))
}

fn is_valid_annotation_key(k: &[u8]) -> bool {
    if k.is_empty() || !(k[0].is_ascii_lowercase() || k[0] == b'_') {
        return false;
    }
    k.iter().all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

fn is_valid_annotation_value(v: &[u8]) -> bool {
    if v.is_empty() {
        return false;
    }
    for part in v.split(|&c| c == b'-') {
        if part.is_empty() || !part.iter().all(|c| c.is_ascii_alphanumeric()) {
            return false;
        }
    }
    true
}

fn validate_tz_annotation_syntax(s: &str) -> Result<(), &'static str> {
    let b = s.as_bytes();
    if b.is_empty() {
        return Err("Empty time zone annotation");
    }
    if parse_sign_prefix(b).is_some() {
        // Offset time zone annotation: only ±HH[:MM], NO sub-minute offsets!
        let (_, rest) = parse_sign_prefix(b).unwrap();
        let (_, _, rem) = parse_offset_hm(rest).ok_or("Invalid offset time zone annotation")?;
        if !rem.is_empty() {
            return Err("Invalid offset time zone annotation");
        }
        return Ok(());
    }
    // IANA time zone name grammar: TZLeadingChar TZChar* ('/' TZLeadingChar TZChar*)*
    for seg in s.split('/') {
        let sb = seg.as_bytes();
        if sb.is_empty() || sb == b"." || sb == b".." {
            return Err("Invalid IANA time zone syntax");
        }
        if !(sb[0].is_ascii_alphabetic() || sb[0] == b'_' || sb[0] == b'.') {
            return Err("Invalid IANA time zone syntax");
        }
        if !sb.iter().all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'+' | b'-')) {
            return Err("Invalid IANA time zone syntax");
        }
    }
    Ok(())
}

/// Parses a full Temporal DateTime string (optional time, optional Z/offset,
/// optional RFC 9557 annotations).
pub fn parse_iso_date_time_str(s: &str) -> Result<ParsedIso, &'static str> {
    parse_iso_date_time_str_opt(s, true)
}

fn parse_iso_date_time_str_opt(s: &str, check_calendar: bool) -> Result<ParsedIso, &'static str> {
    let b = s.as_bytes();
    let (date, mut rest) = parse_date_part(b).ok_or("Invalid ISO date")?;
    let mut time = None;
    let mut z = false;
    let mut offset_ns = None;
    let mut offset_has_subminute = false;

    if matches!(rest.first(), Some(b'T' | b't' | b' ')) {
        let (t, r) = parse_time_part(&rest[1..]).ok_or("Invalid ISO time")?;
        time = Some(t);
        rest = r;
        if matches!(rest.first(), Some(b'Z' | b'z')) {
            z = true;
            rest = &rest[1..];
        } else if parse_sign_prefix(rest).is_some() {
            let (ns, r2, sub) = parse_utc_offset(rest, true).ok_or("Invalid UTC offset")?;
            offset_ns = Some(ns);
            offset_has_subminute = sub;
            rest = r2;
        }
    }
    let (tz_annotation, calendar) = parse_annotations(rest, check_calendar)?;
    Ok(ParsedIso { date: Some(date), time, z, offset_ns, offset_has_subminute, tz_annotation, calendar })
}

/// Parses an ISO instant string: MUST have date, time, and Z or UTC offset.
/// Calendar annotations are syntax-checked and ignored for Instant.
pub fn parse_iso_instant(s: &str) -> Result<i128, &'static str> {
    let p = parse_iso_date_time_str_opt(s, false)?;
    let _ = &p.calendar;
    let date = p.date.ok_or("Missing date")?;
    let time = p.time.ok_or("Instant string requires a time component")?;
    if !p.z && p.offset_ns.is_none() {
        return Err("Instant string requires Z or UTC offset");
    }
    let offset = if p.z { 0 } else { p.offset_ns.unwrap() as i128 };
    let epoch_ns = epoch_ns_from_dt(IsoDateTime { date, time }) - offset;
    if !instant_within_limits(epoch_ns) {
        return Err("Instant out of range");
    }
    Ok(epoch_ns)
}

/// Parses a `PlainDate` ISO string (rejects `Z`).
pub fn parse_iso_plain_date(s: &str) -> Result<(IsoDate, CalendarId), &'static str> {
    let p = parse_iso_date_time_str(s)?;
    if p.z {
        return Err("PlainDate string cannot contain UTC designator Z");
    }
    let date = p.date.ok_or("Missing date")?;
    if !iso_date_within_limits(date) {
        return Err("PlainDate out of range");
    }
    let cal = match p.calendar {
        Some(ref c) => canonicalize_calendar(c)?,
        None => CalendarId::Iso8601,
    };
    Ok((date, cal))
}

/// Parses a `PlainDateTime` ISO string (rejects `Z`).
pub fn parse_iso_plain_date_time(s: &str) -> Result<(IsoDateTime, CalendarId), &'static str> {
    let p = parse_iso_date_time_str(s)?;
    if p.z {
        return Err("PlainDateTime string cannot contain UTC designator Z");
    }
    let date = p.date.ok_or("Missing date")?;
    let time = p.time.unwrap_or_default();
    let dt = IsoDateTime { date, time };
    if !iso_dt_within_limits(dt) {
        return Err("PlainDateTime out of range");
    }
    let cal = match p.calendar {
        Some(ref c) => canonicalize_calendar(c)?,
        None => CalendarId::Iso8601,
    };
    Ok((dt, cal))
}

/// Parses a `PlainTime` ISO string (either full datetime without Z, or bare
/// `T?HH[:MM[:SS[.fff]]][offset?][annotations?]`). Calendar annotations are ignored.
pub fn parse_iso_plain_time(s: &str) -> Result<IsoTime, &'static str> {
    if let Ok(p) = parse_iso_date_time_str_opt(s, false) {
        if p.z {
            return Err("PlainTime string cannot contain UTC designator Z");
        }
        return p.time.ok_or("PlainTime string requires a time component");
    }
    let b = s.as_bytes();
    let (had_t, rest) = if matches!(b.first(), Some(b'T' | b't')) { (true, &b[1..]) } else { (false, b) };
    if !had_t && is_ambiguous_bare_time(s) {
        return Err("Ambiguous PlainTime string");
    }
    let (time, mut rest) = parse_time_part(rest).ok_or("Invalid PlainTime string")?;
    if matches!(rest.first(), Some(b'Z' | b'z')) {
        return Err("PlainTime string cannot contain UTC designator Z");
    }
    if parse_sign_prefix(rest).is_some() {
        let (_, r2, _) = parse_utc_offset(rest, true).ok_or("Invalid UTC offset")?;
        rest = r2;
    }
    let _ = parse_annotations(rest, false)?;
    Ok(time)
}

fn is_ambiguous_bare_time(s: &str) -> bool {
    parse_ym_bare(s, false).is_ok() || parse_md_bare(s, false).is_ok()
}

fn parse_ym_bare(s: &str, check_calendar: bool) -> Result<(IsoDate, CalendarId), &'static str> {
    let b = s.as_bytes();
    let (year, rest) = parse_year(b).ok_or("Invalid PlainYearMonth string")?;
    let rest = rest.strip_prefix(b"-").unwrap_or(rest);
    let (month, rest) = parse_digits(rest, 2).ok_or("Invalid PlainYearMonth string")?;
    if !(1..=12).contains(&month) {
        return Err("Invalid month");
    }
    let (_, cal_opt) = parse_annotations(rest, check_calendar)?;
    let cal = match cal_opt {
        Some(ref c) if check_calendar => canonicalize_calendar(c)?,
        _ => CalendarId::Iso8601,
    };
    Ok((IsoDate { year, month: month as u8, day: 1 }, cal))
}

fn parse_md_bare(s: &str, check_calendar: bool) -> Result<(IsoDate, CalendarId), &'static str> {
    let b = s.as_bytes();
    let rest = b.strip_prefix(b"--").unwrap_or(b);
    let (month, rest) = parse_digits(rest, 2).ok_or("Invalid PlainMonthDay string")?;
    let rest = rest.strip_prefix(b"-").unwrap_or(rest);
    let (day, rest) = parse_digits(rest, 2).ok_or("Invalid PlainMonthDay string")?;
    if !is_valid_iso_date(1972, month as i64, day as i64) {
        return Err("Invalid PlainMonthDay");
    }
    let (_, cal_opt) = parse_annotations(rest, check_calendar)?;
    let cal = match cal_opt {
        Some(ref c) if check_calendar => canonicalize_calendar(c)?,
        _ => CalendarId::Iso8601,
    };
    Ok((IsoDate { year: 1972, month: month as u8, day: day as u8 }, cal))
}

/// Parses a `PlainYearMonth` ISO string (`YYYY-MM`, `YYYYMM`, or full ISO date without Z).
pub fn parse_iso_plain_year_month(s: &str) -> Result<(IsoDate, CalendarId), &'static str> {
    if let Ok(p) = parse_iso_date_time_str(s) {
        if p.z {
            return Err("PlainYearMonth string cannot contain Z");
        }
        let d = p.date.ok_or("Missing date")?;
        let cal = match p.calendar {
            Some(ref c) => canonicalize_calendar(c)?,
            None => CalendarId::Iso8601,
        };
        if cal == CalendarId::Iso8601 {
            if !iso_ym_within_limits(d.year, d.month) {
                return Err("PlainYearMonth out of range");
            }
            return Ok((IsoDate { year: d.year, month: d.month, day: 1 }, cal));
        }
        if !iso_date_within_limits(d) {
            return Err("PlainYearMonth out of range");
        }
        let c = iso_to_cal(cal, d);
        let mc = c.month_code();
        let ref_d = cal_ym_from_fields(cal, Some(c.year as i64), None, None, None, Some(&mc), Overflow::Constrain)
            .map_err(|_| "PlainYearMonth out of range")?;
        if !iso_ym_within_limits(ref_d.year, ref_d.month) {
            return Err("PlainYearMonth out of range");
        }
        return Ok((ref_d, cal));
    }
    let (d, cal) = parse_ym_bare(s, true)?;
    if cal != CalendarId::Iso8601 {
        return Err("Non-ISO PlainYearMonth string requires a reference ISO day");
    }
    if !iso_ym_within_limits(d.year, d.month) {
        return Err("PlainYearMonth out of range");
    }
    Ok((d, cal))
}

/// Parses a `PlainMonthDay` ISO string (`--MM-DD`, `--MMDD`, `MM-DD`, `MMDD`, or full ISO date without Z).
pub fn parse_iso_plain_month_day(s: &str) -> Result<(IsoDate, CalendarId), &'static str> {
    if let Ok(p) = parse_iso_date_time_str(s) {
        if p.z {
            return Err("PlainMonthDay string cannot contain Z");
        }
        let d = p.date.ok_or("Missing date")?;
        let cal = match p.calendar {
            Some(ref c) => canonicalize_calendar(c)?,
            None => CalendarId::Iso8601,
        };
        if cal == CalendarId::Iso8601 {
            return Ok((IsoDate { year: 1972, month: d.month, day: d.day }, cal));
        }
        if !iso_date_within_limits(d) {
            return Err("PlainMonthDay out of range");
        }
        let c = iso_to_cal(cal, d);
        let mc = c.month_code();
        let ref_d = cal_md_from_fields(cal, None, None, None, None, Some(&mc), Some(c.day as i64), Overflow::Constrain)
            .map_err(|_| "PlainMonthDay out of range")?;
        return Ok((ref_d, cal));
    }
    let (d, cal) = parse_md_bare(s, true)?;
    if cal != CalendarId::Iso8601 {
        return Err("Non-ISO PlainMonthDay string requires a reference ISO year");
    }
    Ok((d, cal))
}

/// Parses a `ZonedDateTime` ISO string (MUST have `[tz]` annotation!).
pub fn parse_iso_zoned_date_time(s: &str) -> Result<(ParsedIso, TimeZone, CalendarId), &'static str> {
    let p = parse_iso_date_time_str(s)?;
    let (ref tz_name, _) = p.tz_annotation.as_ref().ok_or("ZonedDateTime string requires time zone annotation")?;
    let tz = parse_timezone_identifier(tz_name)?;
    let cal = match p.calendar {
        Some(ref c) => canonicalize_calendar(c)?,
        None => CalendarId::Iso8601,
    };
    Ok((p, tz, cal))
}

/// Parses a calendar ID or ISO string carrying a calendar annotation (`ToTemporalCalendarIdentifier`).
pub fn parse_calendar_from_string(s: &str) -> Result<CalendarId, &'static str> {
    if let Ok(c) = canonicalize_calendar(s) {
        return Ok(c);
    }
    if let Ok(p) = parse_iso_date_time_str(s) {
        return match p.calendar {
            Some(ref c) => canonicalize_calendar(c),
            None => Ok(CalendarId::Iso8601),
        };
    }
    if let Ok((_, cal)) = parse_ym_bare(s, true) {
        return Ok(cal);
    }
    if let Ok((_, cal)) = parse_md_bare(s, true) {
        return Ok(cal);
    }
    // Check PlainTime with calendar validation:
    let b = s.as_bytes();
    let (had_t, rest) = if matches!(b.first(), Some(b'T' | b't')) { (true, &b[1..]) } else { (false, b) };
    if had_t || !is_ambiguous_bare_time(s) {
        if let Some((_, mut r)) = parse_time_part(rest) {
            if !matches!(r.first(), Some(b'Z' | b'z')) {
                let ok_off = if parse_sign_prefix(r).is_some() {
                    if let Some((_, r2, _)) = parse_utc_offset(r, true) {
                        r = r2;
                        true
                    } else {
                        false
                    }
                } else {
                    true
                };
                if ok_off {
                    if let Ok((_, cal_opt)) = parse_annotations(r, true) {
                        return match cal_opt {
                            Some(ref c) => canonicalize_calendar(c),
                            None => Ok(CalendarId::Iso8601),
                        };
                    }
                }
            }
        }
    }
    Err("Invalid calendar string")
}

/// Parses a time zone ID or ISO string carrying a time zone annotation, Z, or minute-precision offset.
pub fn parse_timezone_from_string(s: &str) -> Result<TimeZone, &'static str> {
    if let Ok(tz) = parse_timezone_identifier(s) {
        return Ok(tz);
    }
    if let Ok(p) = parse_iso_date_time_str_opt(s, false) {
        if let Some((ref name, _)) = p.tz_annotation {
            return parse_timezone_identifier(name);
        }
        if p.z {
            return Ok(TimeZone::Utc);
        }
        if let Some(off) = p.offset_ns {
            if p.offset_has_subminute {
                return Err("Sub-minute offset is not a valid time zone identifier");
            }
            return Ok(TimeZone::Offset(off));
        }
    }
    Err("Invalid time zone string")
}

/// Parses an ISO-8601 Duration string (`±PnYnMnWnDTnHnMnS` with optional fractional H/M/S).
pub fn parse_iso_duration(s: &str) -> Result<IsoDuration, &'static str> {
    let b = s.as_bytes();
    let (sign, rest) = match parse_sign_prefix(b) {
        Some((sg, r)) => (sg as f64, r),
        None => (1.0, b),
    };
    let mut rest = rest.strip_prefix(b"P").or_else(|| rest.strip_prefix(b"p")).ok_or("Invalid duration string")?;
    if rest.is_empty() {
        return Err("Empty duration string");
    }
    let mut in_time = false;
    let mut seen_any = false;
    let mut stage = 0u8; // Y=1, M=2, W=3, D=4, H=5, Min=6, S=7
    let mut dur = IsoDuration::default();
    let mut had_fraction = false;

    while !rest.is_empty() {
        if matches!(rest[0], b'T' | b't') {
            if in_time {
                return Err("Duplicate T in duration");
            }
            in_time = true;
            rest = &rest[1..];
            if rest.is_empty() {
                return Err("Empty time part in duration");
            }
            continue;
        }
        if had_fraction {
            return Err("Fractional component must be last in duration");
        }
        let mut num_len = 0usize;
        while num_len < rest.len() && rest[num_len].is_ascii_digit() {
            num_len += 1;
        }
        if num_len == 0 {
            return Err("Expected digits in duration");
        }
        let int_str = std::str::from_utf8(&rest[..num_len]).map_err(|_| "Invalid UTF-8")?;
        let int_val: f64 = int_str.parse().map_err(|_| "Invalid duration number")?;
        rest = &rest[num_len..];
        let mut frac_ns: Option<u32> = None;
        if matches!(rest.first(), Some(b'.' | b',')) {
            if !in_time {
                return Err("Fractional date units are not allowed");
            }
            let (ns, r2) = parse_fraction(&rest[1..]).ok_or("Invalid fraction in duration")?;
            frac_ns = Some(ns);
            had_fraction = true;
            rest = r2;
        }
        let &unit = rest.first().ok_or("Missing unit in duration")?;
        rest = &rest[1..];
        seen_any = true;
        if !in_time {
            match unit.to_ascii_uppercase() {
                b'Y' if stage < 1 => { stage = 1; dur.years = sign * int_val; }
                b'M' if stage < 2 => { stage = 2; dur.months = sign * int_val; }
                b'W' if stage < 3 => { stage = 3; dur.weeks = sign * int_val; }
                b'D' if stage < 4 => { stage = 4; dur.days = sign * int_val; }
                _ => return Err("Invalid date unit order in duration"),
            }
        } else {
            match unit.to_ascii_uppercase() {
                b'H' if stage < 5 => {
                    stage = 5;
                    dur.hours = sign * int_val;
                    if let Some(f) = frac_ns {
                        // f is 10^-9 of an hour = f * 3600 ns
                        let total_ns = (f as i128) * 3600;
                        let mins = total_ns / NS_PER_MIN;
                        let rem = total_ns % NS_PER_MIN;
                        let secs = rem / NS_PER_SEC;
                        let rem = rem % NS_PER_SEC;
                        dur.minutes = sign * (mins as f64);
                        dur.seconds = sign * (secs as f64);
                        dur.milliseconds = sign * ((rem / NS_PER_MS) as f64);
                        dur.microseconds = sign * (((rem % NS_PER_MS) / NS_PER_US) as f64);
                        dur.nanoseconds = sign * ((rem % NS_PER_US) as f64);
                    }
                }
                b'M' if stage < 6 => {
                    stage = 6;
                    dur.minutes = sign * int_val;
                    if let Some(f) = frac_ns {
                        // f is 10^-9 of a minute = f * 60 ns
                        let total_ns = (f as i128) * 60;
                        let secs = total_ns / NS_PER_SEC;
                        let rem = total_ns % NS_PER_SEC;
                        dur.seconds = sign * (secs as f64);
                        dur.milliseconds = sign * ((rem / NS_PER_MS) as f64);
                        dur.microseconds = sign * (((rem % NS_PER_MS) / NS_PER_US) as f64);
                        dur.nanoseconds = sign * ((rem % NS_PER_US) as f64);
                    }
                }
                b'S' if stage < 7 => {
                    stage = 7;
                    dur.seconds = sign * int_val;
                    if let Some(f) = frac_ns {
                        dur.milliseconds = sign * ((f / 1_000_000) as f64);
                        dur.microseconds = sign * (((f / 1_000) % 1_000) as f64);
                        dur.nanoseconds = sign * ((f % 1_000) as f64);
                    }
                }
                _ => return Err("Invalid time unit order in duration"),
            }
        }
    }
    if !seen_any {
        return Err("Empty duration");
    }
    let dur = IsoDuration::from_fields(dur.fields());
    if !dur.is_valid() {
        return Err("Duration out of range");
    }
    Ok(dur)
}
