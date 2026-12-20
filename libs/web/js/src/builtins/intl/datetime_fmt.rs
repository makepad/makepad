//! Formatting engine for `Intl.DateTimeFormat`: civil date and time of a value, the fields a
//! `Temporal` object shows, and writing out the pattern of a date or a range.

use super::data::transliterate_digits;
use super::datetime::{DateTimeFormat, ResolvedTz};
use super::locales;
use super::patterns::{rewrite, zone_width, Difference, Patterns, Skeleton};
use super::tz_names::Reader;
use super::tz_rules::offset_and_dst_at;
use super::Part;
use crate::builtins::temporal::calendars::{iso_to_cal, CalDate, CalendarId};
use crate::builtins::temporal::iso::{
    epoch_days_from_ymd, ymd_from_epoch_days, IsoDate, IsoDateTime, IsoTime, NS_PER_DAY,
    NS_PER_MS, NS_PER_SEC,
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
    /// The instant, for a value that has one: its zone may have had another name then.
    epoch_ns: i128,
}

fn civil_from_epoch_ns(dtf: &DateTimeFormat, epoch_ns: i128) -> CivilFields {
    let offset_sec = match dtf.tz_resolved {
        ResolvedTz::Named(rec) => offset_and_dst_at(rec, epoch_ns).0,
        ResolvedTz::Offset(mins) => mins * 60,
    };
    let local_ns = epoch_ns + i128::from(offset_sec) * NS_PER_SEC;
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
        epoch_ns,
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
                epoch_ns: 0,
            })
        }
        DtfInput::PlainTime(t) => {
            let ns_subsec = (t.ms as u32) * 1_000_000 + (t.us as u32) * 1_000 + (t.ns as u32);
            Ok(CivilFields {
                year: 1970, month: 1, day: 1, weekday: 4,
                hour: t.hour, minute: t.minute, second: t.second, ns_subsec,
                epoch_ns: 0,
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
                epoch_ns: 0,
            })
        }
        DtfInput::PlainYearMonth(d, obj_cal) => {
            if obj_cal.as_str() != dtf.calendar {
                return Err(cx.vm.range_error("Calendar mismatch for Temporal.PlainYearMonth"));
            }
            Ok(CivilFields {
                year: d.year, month: d.month, day: d.day, weekday: 0,
                hour: 0, minute: 0, second: 0, ns_subsec: 0,
                epoch_ns: 0,
            })
        }
        DtfInput::PlainMonthDay(d, obj_cal) => {
            if obj_cal.as_str() != dtf.calendar {
                return Err(cx.vm.range_error("Calendar mismatch for Temporal.PlainMonthDay"));
            }
            Ok(CivilFields {
                year: d.year, month: d.month, day: d.day, weekday: 0,
                hour: 0, minute: 0, second: 0, ns_subsec: 0,
                epoch_ns: 0,
            })
        }
    }
}

/// The fields a value shows and how wide its names are.
#[derive(Clone, Copy)]
struct Shown {
    skeleton: Skeleton,
    era: Option<&'static str>,
    day_period: Option<&'static str>,
    zone: Option<&'static str>,
    /// The `dateStyle` and `timeStyle` whose own pattern is used.
    style: Option<(Option<char>, Option<char>)>,
}

/// The width of a field in a skeleton.
fn width(value: Option<&str>) -> u8 {
    match value {
        None => 0,
        Some("2-digit") => 2,
        Some("short") => 3,
        Some("long") => 4,
        Some("narrow") => 5,
        Some(_) => 1,
    }
}

impl Shown {
    /// What the options of `dtf` ask for.
    fn new(dtf: &DateTimeFormat) -> Self {
        let letter = |style: Option<&'static str>| style.and_then(|style| style.chars().next());
        let zone = match dtf.time_style {
            Some("full") => Some("long"),
            Some("long") => Some("short"),
            _ => dtf.time_zone_name,
        };
        let style = (dtf.date_style.is_some() || dtf.time_style.is_some()).then(|| (letter(dtf.date_style), letter(dtf.time_style)));
        let skeleton = if let Some((date, time)) = style {
            Skeleton::of(&dtf.patterns().style(date, time, dtf.cycle()))
        } else {
            let h24 = matches!(dtf.cycle(), "h23" | "h24");
            let weekday = width(dtf.weekday);
            let mut skeleton = Skeleton::default()
                .with(b'G', if dtf.era == Some("short") { 1 } else { width(dtf.era) })
                .with(b'y', width(dtf.year))
                .with(b'M', width(dtf.month))
                .with(b'E', if weekday == 3 { 1 } else { weekday })
                .with(b'd', width(dtf.day))
                .with(b'B', u8::from(dtf.day_period.is_some()))
                .with(if h24 { b'H' } else { b'h' }, width(dtf.hour))
                .with(b'm', width(dtf.minute))
                .with(b's', width(dtf.second))
                .with(b'S', dtf.fractional_second_digits.unwrap_or(0) as u8)
                .with(b'z', zone.map_or(0, zone_width));
            if skeleton.has(b'H') {
                skeleton = skeleton.with(b'B', 0);
            }
            skeleton
        };
        Shown { skeleton, era: dtf.era, day_period: dtf.day_period, zone, style }
    }

    /// The pattern of a date and time with these fields.
    fn pattern(&self, dtf: &DateTimeFormat) -> String {
        match self.style {
            Some((date, time)) => dtf.patterns().style(date, time, dtf.cycle()),
            None => dtf.patterns().single(self.skeleton),
        }
    }

    /// The pattern of a range, unless no field shows how its ends differ.
    fn range_pattern(&self, dtf: &DateTimeFormat, difference: Difference) -> Option<String> {
        match self.style {
            Some((date, time)) => dtf.patterns().style_range(date, time, dtf.cycle(), difference),
            None => dtf.patterns().range(self.skeleton, difference),
        }
    }
}

/// The pattern `dtf` uses for a date, with the widths of names spelled out as CLDR does.
pub(crate) fn spelled_pattern(dtf: &DateTimeFormat) -> String {
    let named = |style: Option<&str>, short: usize| match style {
        Some("long") => 4,
        Some("narrow") => 5,
        Some(_) => short,
        None => 1,
    };
    rewrite(&Shown::new(dtf).pattern(dtf), "GBEcz", |c, n, out| {
        let (letter, width) = match c {
            'G' => ('G', named(dtf.era, 3)),
            'B' => ('B', named(dtf.day_period, 1)),
            'z' => match dtf.time_zone_name.unwrap_or("short") {
                "long" => ('z', 4),
                "shortOffset" => ('O', 1),
                "longOffset" => ('O', 4),
                "shortGeneric" => ('v', 1),
                "longGeneric" => ('v', 4),
                _ => ('z', 1),
            },
            _ => (c, usize::from(n).max(3)),
        };
        (0..width).for_each(|_| out.push(letter));
    })
}

/// The fields `input` shows: a `Temporal` object leaves out those it does not have, and brings its
/// own when the options name none (ECMA-402 `HandleDateTimeTemporal*`).
fn shown_for(cx: &mut JsContext<'_>, dtf: &DateTimeFormat, input: &DtfInput) -> JsResult<Shown> {
    let mut shown = Shown::new(dtf);
    let (date_only, time_only) = (dtf.time_style.is_none() && dtf.date_style.is_some(), dtf.date_style.is_none() && dtf.time_style.is_some());
    let (kept, defaults, clashing): (&[u8], &[u8], bool) = match input {
        DtfInput::EpochMs(_) | DtfInput::InvalidTemporal => return Ok(shown),
        DtfInput::Instant(_) => (b"GyMEdBhHmsSz", b"yMdhms", false),
        DtfInput::PlainDateTime(..) => (b"GyMEdBhHmsS", b"yMdhms", false),
        DtfInput::PlainDate(..) => (b"GyMEd", b"yMd", time_only),
        DtfInput::PlainTime(_) => (b"BhHmsS", b"hms", date_only),
        DtfInput::PlainYearMonth(..) => (b"GyM", b"yM", time_only),
        DtfInput::PlainMonthDay(..) => (b"Md", b"Md", time_only),
    };
    let kind = match input {
        DtfInput::PlainDate(..) => "Temporal.PlainDate",
        DtfInput::PlainTime(_) => "Temporal.PlainTime",
        DtfInput::PlainYearMonth(..) => "Temporal.PlainYearMonth",
        DtfInput::PlainMonthDay(..) => "Temporal.PlainMonthDay",
        _ => "Temporal.PlainDateTime",
    };
    if clashing {
        return Err(cx.vm.type_error(&format!("{kind} has none of the fields of the style")));
    }
    if shown.style.is_some() && kept.iter().fold(shown.skeleton, |rest, &letter| rest.with(letter, 0)).is_empty() {
        return Ok(shown);
    }
    // A style with other fields is put together anew from those that are kept.
    shown.style = None;
    let mut skeleton = Skeleton::default();
    if dtf.has_explicit_fields {
        for &letter in kept {
            skeleton = skeleton.with(letter, shown.skeleton.get(letter));
        }
        if skeleton.with(b'z', 0).is_empty() {
            return Err(cx.vm.type_error(&format!("{kind} has none of the fields asked for")));
        }
    } else {
        let hour = if matches!(dtf.cycle(), "h23" | "h24") { b'H' } else { b'h' };
        for &letter in defaults {
            let (letter, width) = if letter == b'h' { (hour, dtf.patterns().usual_hour_width(hour)) } else { (letter, 1) };
            skeleton = skeleton.with(letter, width);
        }
        if kept.contains(&b'z') {
            skeleton = skeleton.with(b'z', shown.skeleton.get(b'z'));
        }
        if kept.contains(&b'G') {
            skeleton = skeleton.with(b'G', shown.skeleton.get(b'G'));
        }
    }
    shown.skeleton = skeleton;
    Ok(shown)
}

/// The eras of a calendar in the order its names are kept in.
fn era_index(calendar: CalendarId, era: Option<&str>) -> usize {
    let eras: &[&str] = match calendar {
        CalendarId::Roc => &["broc", "roc"],
        CalendarId::Japanese => &["meiji", "taisho", "showa", "heisei", "reiwa"],
        CalendarId::Ethiopic => &["aa", "am"],
        CalendarId::IslamicCivil | CalendarId::IslamicTbla | CalendarId::IslamicUmalqura => &["bh", "ah"],
        CalendarId::Gregory | CalendarId::Iso8601 => &["bce", "ce"],
        _ => &[],
    };
    eras.iter().position(|name| Some(*name) == era).unwrap_or(0)
}

/// Writes out the fields of a pattern for one date and time.
struct Writer<'a> {
    dtf: &'a DateTimeFormat,
    shown: &'a Shown,
    /// Whether the pattern has minutes and seconds: noon and midnight last as long as the last unit shown.
    minutes: bool,
    seconds: bool,
}

impl Writer<'_> {
    fn digits(&self, n: i64, two: bool) -> String {
        let text = if two { format!("{n:02}") } else { n.to_string() };
        transliterate_digits(&text, &self.dtf.numbering_system)
    }

    /// A name from a row of the calendar or the locale, at the widest width not over `n`.
    fn name(&self, letter: char, n: u8, index: usize) -> Option<&'static str> {
        let patterns = self.dtf.patterns();
        let pick = |row: &'static str| if row == "#" { None } else { row.split('|').nth(index) };
        let key = format!("{letter}{}", n.max(3));
        if patterns.calendar.is_some_and(|calendar| calendar != "iso8601") && matches!(letter, 'G' | 'M') {
            let english = || Patterns { tables: locales::find("en"), ..patterns };
            let short = format!("{letter}3");
            let row = patterns.calendar_row(&key).or_else(|| patterns.calendar_row(&short));
            return row.or_else(|| english().calendar_row(&key)).or_else(|| english().calendar_row(&short)).and_then(pick);
        }
        patterns.tables.date(&key).and_then(pick)
    }

    fn month(&self, letter: char, n: u8, date: &CalDate) -> String {
        let patterns = self.dtf.patterns();
        let calendar = patterns.calendar;
        let number = usize::from(date.month_num.max(1));
        let digits = |n: u8| self.digits(number as i64, n == 2);
        match calendar {
            Some("hebrew") if n < 3 => return self.digits(i64::from(date.month), n == 2),
            Some("buddhist" | "japanese" | "roc") | None | Some("iso8601") => {
                if n < 3 {
                    return digits(n);
                }
                let own = if letter == 'L' { patterns.tables.date(&format!("L{n}")) } else { None };
                let row = own.or_else(|| patterns.tables.date(&format!("M{n}"))).unwrap_or("");
                return row.split('|').nth(number - 1).map_or_else(|| digits(1), String::from);
            }
            _ => {}
        }
        let index = match (calendar, date.is_leap_month) {
            // Adar I and Adar II of a leap year.
            (Some("hebrew"), true) => 12,
            (Some("hebrew"), false) if date.in_leap_year && number == 6 => 13,
            _ => number - 1,
        };
        let name = if n < 3 { None } else { self.name('M', n, index).map(String::from) };
        let name = name.unwrap_or_else(|| digits(n));
        if !date.is_leap_month || calendar == Some("hebrew") {
            return name;
        }
        let leap = patterns.calendar_row(&format!("leap{}", n.max(1))).or_else(|| patterns.calendar_row("leap")).unwrap_or("{0}bis");
        leap.replace("{0}", &name)
    }

    fn day_period(&self, n: u8, time: &CivilFields) -> &'static str {
        let n = self.shown.day_period.map_or(n, |style| width(Some(style)));
        let exact = (!self.minutes || time.minute == 0) && (!self.seconds || time.second == 0);
        let row = self.dtf.tables.date(&format!("B{}", n.max(3))).unwrap_or("");
        let mut found = "";
        for entry in row.split('|') {
            let Some((hour, text)) = entry.split_once(':') else { continue };
            if let Some(hour) = hour.strip_suffix('!') {
                if exact && hour.parse() == Ok(time.hour) {
                    return text;
                }
            } else if hour.parse().is_ok_and(|hour: u8| hour <= time.hour) {
                found = text;
            }
        }
        found
    }

    /// Adds the text of `pattern` to `parts`.
    fn write(&self, pattern: &str, time: &CivilFields, parts: &mut Vec<(Part, String)>) {
        let calendar = CalendarId::parse(&self.dtf.calendar).unwrap_or(CalendarId::Iso8601);
        let date = iso_to_cal(calendar, IsoDate { year: time.year, month: time.month, day: time.day });
        let year = i64::from(date.era_year.unwrap_or(date.year));
        let cycle_year = (date.year - 4).rem_euclid(60) as usize;
        let mut literal = String::new();
        let mut quoted = false;
        let mut chars = pattern.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\'' {
                // Two quotes are one quote.
                if chars.next_if_eq(&'\'').is_some() {
                    literal.push(c);
                } else {
                    quoted = !quoted;
                }
                continue;
            }
            if quoted || !c.is_ascii_alphabetic() {
                literal.push(c);
                continue;
            }
            let mut n = 1u8;
            while chars.next_if_eq(&c).is_some() {
                n += 1;
            }
            let two = n == 2;
            let (kind, text): (Part, String) = match c {
                'G' => {
                    let n = self.shown.era.map_or(n, |style| width(Some(style)));
                    // The tables have the one Islamic era of ICU; years before it are told apart here.
                    let name = match date.era {
                        Some("bh") => Some("BH"),
                        // A Japanese date before Meiji has the Gregorian eras.
                        Some(era @ ("bce" | "ce")) if calendar == CalendarId::Japanese => {
                            let row = self.dtf.patterns().tables.date(&format!("G{}", n.max(3)));
                            row.and_then(|row| row.split('|').nth(usize::from(era == "ce")))
                        }
                        era => self.name('G', n, era_index(calendar, era)),
                    };
                    ("era", name.unwrap_or("").into())
                }
                'y' if two => ("year", self.digits(year.rem_euclid(100), true)),
                'y' => ("year", self.digits(year, false)),
                'r' => ("relatedYear", self.digits(i64::from(date.year), false)),
                'u' => ("year", self.digits(cycle_year as i64 + 1, false)),
                'U' => ("yearName", self.cycle_name(cycle_year)),
                'M' | 'L' => ("month", self.month(c, n, &date)),
                'E' | 'c' => {
                    let index = usize::from(time.weekday);
                    let own = if c == 'c' { self.name('c', n, index) } else { None };
                    ("weekday", own.or_else(|| self.name('E', n, index)).unwrap_or("").into())
                }
                'd' => ("day", self.digits(i64::from(date.day), two)),
                'D' => ("day", transliterate_digits(&date.day.to_string(), "hanidec")),
                'C' => ("day", traditional_day(date.day)),
                'a' => {
                    let names = self.dtf.tables.date("a").unwrap_or("AM|PM");
                    ("dayPeriod", names.split('|').nth(usize::from(time.hour >= 12)).unwrap_or("").into())
                }
                'B' => ("dayPeriod", self.day_period(n, time).into()),
                'h' | 'H' | 'K' | 'k' => {
                    let hour = match self.dtf.cycle() {
                        "h11" => time.hour % 12,
                        "h12" => (time.hour + 11) % 12 + 1,
                        "h24" => (time.hour + 23) % 24 + 1,
                        _ => time.hour,
                    };
                    ("hour", self.digits(i64::from(hour), two))
                }
                'm' => ("minute", self.digits(i64::from(time.minute), two)),
                's' => ("second", self.digits(i64::from(time.second), two)),
                'S' => {
                    if matches!(self.dtf.numbering_system.as_str(), "arab" | "arabext") && literal.ends_with(['.', ',']) {
                        literal.pop();
                        literal.push('\u{66b}');
                    }
                    let digits = format!("{:03}", time.ns_subsec / 1_000_000);
                    ("fractionalSecond", transliterate_digits(&digits[..usize::from(n.min(3))], &self.dtf.numbering_system))
                }
                _ => {
                    let reader = Reader {
                        tables: self.dtf.tables,
                        numbering_system: &self.dtf.numbering_system,
                        data_locale: &self.dtf.data_locale,
                    };
                    let style = match self.shown.zone {
                        // Inside a range the names are short.
                        Some("long") if c == 'v' => "short",
                        Some("longGeneric") if c == 'v' => "shortGeneric",
                        style => style.unwrap_or("short"),
                    };
                    ("timeZoneName", reader.zone_name(&self.dtf.tz_resolved, style, time.epoch_ns))
                }
            };
            if !literal.is_empty() {
                parts.push(("literal", std::mem::take(&mut literal)));
            }
            if !text.is_empty() {
                parts.push((kind, text));
            }
        }
        if !literal.is_empty() {
            parts.push(("literal", literal));
        }
    }

    /// The name of a year in the sixty-year cycle.
    fn cycle_name(&self, index: usize) -> String {
        const STEMS: [&str; 10] = ["甲", "乙", "丙", "丁", "戊", "己", "庚", "辛", "壬", "癸"];
        const BRANCHES: [&str; 12] = ["子", "丑", "寅", "卯", "辰", "巳", "午", "未", "申", "酉", "戌", "亥"];
        let name = self.dtf.patterns().calendar_row("U").and_then(|names| names.split('|').nth(index));
        name.map_or_else(|| format!("{}{}", STEMS[index % 10], BRANCHES[index % 12]), String::from)
    }
}

/// A day of the month as Chinese calendars count it: 初三, 十六, 廿一.
fn traditional_day(day: u8) -> String {
    const DIGITS: [&str; 11] = ["", "一", "二", "三", "四", "五", "六", "七", "八", "九", "十"];
    let unit = DIGITS[usize::from(day % 10)];
    match day {
        0..=10 => format!("初{}", DIGITS[usize::from(day)]),
        11..=19 => format!("十{unit}"),
        20 => "二十".into(),
        21..=29 => format!("廿{unit}"),
        _ => "三十".into(),
    }
}

fn write_pattern(dtf: &DateTimeFormat, shown: &Shown, pattern: &str, time: &CivilFields, parts: &mut Vec<(Part, String)>) {
    let fields = Skeleton::of(pattern);
    Writer { dtf, shown, minutes: fields.has(b'm'), seconds: fields.has(b's') }.write(pattern, time, parts);
}

pub(crate) fn format_value_parts(
    cx: &mut JsContext<'_>,
    dtf: &DateTimeFormat,
    input: &DtfInput,
) -> JsResult<Vec<(Part, String)>> {
    let civil = resolve_input(cx, dtf, input)?;
    let shown = shown_for(cx, dtf, input)?;
    let mut parts = Vec::new();
    write_pattern(dtf, &shown, &shown.pattern(dtf), &civil, &mut parts);
    Ok(parts)
}

/// The largest field in which two dates differ.
fn difference(dtf: &DateTimeFormat, a: &CivilFields, b: &CivilFields) -> Option<Difference> {
    let calendar = CalendarId::parse(&dtf.calendar).unwrap_or(CalendarId::Iso8601);
    let date = |c: &CivilFields| iso_to_cal(calendar, IsoDate { year: c.year, month: c.month, day: c.day });
    let (x, y) = (date(a), date(b));
    if x.year != y.year || x.era != y.era {
        Some(Difference::Year)
    } else if x.month != y.month {
        Some(Difference::Month)
    } else if x.day != y.day {
        Some(Difference::Day)
    } else if (a.hour < 12) != (b.hour < 12) {
        Some(Difference::HalfDay)
    } else if a.hour != b.hour {
        Some(Difference::Hour)
    } else if a.minute != b.minute {
        Some(Difference::Minute)
    } else if a.second != b.second {
        Some(Difference::Second)
    } else {
        (a.ns_subsec / 1_000_000 != b.ns_subsec / 1_000_000).then_some(Difference::Fraction)
    }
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
    let (first, last) = (resolve_input(cx, dtf, start)?, resolve_input(cx, dtf, end)?);
    let shown = shown_for(cx, dtf, start)?;

    let difference = difference(dtf, &first, &last);
    let Some(pattern) = difference.and_then(|difference| shown.range_pattern(dtf, difference)) else {
        let mut parts = Vec::new();
        write_pattern(dtf, &shown, &shown.pattern(dtf), &first, &mut parts);
        return Ok(parts.into_iter().map(|(kind, text)| (kind, text, "shared")).collect());
    };
    let mut out = Vec::new();
    let mut put = |pattern: &str, time: &CivilFields, source: &'static str| {
        let mut parts = Vec::new();
        write_pattern(dtf, &shown, pattern, time, &mut parts);
        out.extend(parts.into_iter().map(|(kind, text)| (kind, text, source)));
    };
    // `before{start}between{end}after`
    let mut pieces = pattern.split(['{', '}']);
    let mut next = || pieces.next().unwrap_or("");
    put(next(), &first, "shared");
    put(next(), &first, "startRange");
    put(next(), &first, "shared");
    put(next(), &last, "endRange");
    // Some languages repeat a month outside of either end, each with its own.
    put(next(), &last, "shared");
    Ok(out)
}
