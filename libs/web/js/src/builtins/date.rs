//! ECMAScript dates. Civil calendar conversion uses Howard Hinnant's March-based eras.
use super::{arg, constructor, methods};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{Hint, JsValue};
use crate::vm::{JsContext, Vm};
use std::time::{SystemTime, UNIX_EPOCH};

const DAY: i64 = 86_400_000;
const LIMIT: f64 = 8.64e15;
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const WEEK: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

fn clip(t: f64) -> f64 {
    if t.abs() <= LIMIT {
        t.trunc() + 0.0
    } else {
        f64::NAN
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = if month > 2 { month - 3 } else { month + 9 };
    era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * m + 2) / 5 + day - 1 - 719468
}

fn parts(millis: i64) -> [i64; 7] {
    let z = millis.div_euclid(DAY) + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    [
        yoe + era * 400 + i64::from(month <= 2),
        month - 1,
        doy - (153 * mp + 2) / 5 + 1,
        millis.div_euclid(3_600_000).rem_euclid(24),
        millis.div_euclid(60_000).rem_euclid(60),
        millis.div_euclid(1000).rem_euclid(60),
        millis.rem_euclid(1000),
    ]
}

fn wall_time(p: [f64; 7], offset: i32) -> f64 {
    if !p.iter().all(|v| v.is_finite()) {
        return f64::NAN;
    }
    let [y, m, d, h, min, s, ms] = p.map(f64::trunc);
    let year = y + (m / 12.).floor();
    // Above this range even the integral day count cannot be represented in an i64.
    if year.abs() >= (i64::MAX / 366) as f64 {
        return f64::NAN;
    }
    let days = days_from_civil(year as i64, m.rem_euclid(12.) as i64 + 1, 1) as f64 + (d - 1.);
    // ECMA-262 MakeTime: ((h * msPerHour + m * msPerMinute) + s * msPerSecond) + ms.
    let time = ((h * 3_600_000. + (min - f64::from(offset)) * 60_000.) + s * 1_000.) + ms;
    days * DAY as f64 + time
}

fn make(p: [f64; 7], offset: i32) -> f64 {
    clip(wall_time(p, offset))
}

pub(crate) fn now(vm: &mut Vm) -> f64 {
    clip(match vm.clock_hook.as_mut() {
        Some(clock) => clock(),
        None => match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_millis() as f64,
            Err(e) => -(e.duration().as_millis() as f64),
        },
    })
}

fn fields(cx: &mut JsContext<'_>, args: &[JsValue]) -> JsResult<[f64; 7]> {
    let mut p = [f64::NAN, 0., 1., 0., 0., 0., 0.];
    for (field, &v) in p.iter_mut().zip(args) {
        *field = cx.to_number(v)?;
    }
    if (0.0..=99.).contains(&p[0].trunc()) {
        p[0] = 1900. + p[0].trunc();
    }
    Ok(p)
}

fn value(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<f64> {
    if let Some(o) = this.as_obj() {
        if let ObjectKind::Date(t) = cx.vm.heap.obj(o).kind {
            return Ok(t);
        }
    }
    Err(cx.vm.type_error("Incompatible Date receiver"))
}

fn date(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        let t = now(cx.vm);
        return Ok(cx.vm.new_string(&format_date(t, cx.vm.local_offset_east_minutes_at(t), Format::Local)));
    }
    let t = match args {
        [] => now(cx.vm),
        &[v] => {
            if let Some(ObjectKind::Date(t)) = v.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
                *t
            } else {
                let v = cx.to_primitive(v, Hint::Default)?;
                if let Some(id) = v.as_str_id() {
                    parse_time(cx.vm.str_of(id), cx.vm)
                } else {
                    clip(cx.to_number(v)?)
                }
            }
        }
        _ => {
            let wall = wall_time(fields(cx, args)?, 0);
            clip(cx.vm.local_wall_to_utc_ms(wall))
        }
    };
    let proto = cx.prototype_for_new(nt, cx.vm.realm.date_proto)?;
    Ok(JsValue::from_obj(cx.vm.alloc_object(Some(proto), ObjectKind::Date(t))))
}

fn number_range(s: &str, min_d: usize, max_d: usize) -> Option<i64> {
    if (min_d..=max_d).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

fn number(s: &str, digits: usize) -> Option<i64> {
    number_range(s, digits, digits)
}

fn timezone(s: &str, colon: bool, allow_hour_only: bool) -> Option<i32> {
    if matches!(s, "Z" | "GMT" | "UTC" | "UT") {
        return Some(0);
    }
    let sign = match s.as_bytes().first()? {
        b'-' => -1,
        b'+' => 1,
        _ => return None,
    };
    if allow_hour_only && s.len() == 3 {
        let h = number(s.get(1..3)?, 2)?;
        return (h <= 23).then_some(sign * (h * 60) as i32);
    }
    if colon && s.as_bytes().get(3) != Some(&b':') {
        return None;
    }
    let h = number(s.get(1..3)?, 2)?;
    let m = number(s.get(if colon { 4.. } else { 3.. })?, 2)?;
    if h > 23 || m > 59 {
        return None;
    }
    Some(sign * (h * 60 + m) as i32)
}

fn parse_clock(s: &str, lax: bool) -> Option<[f64; 4]> {
    let min_d = if lax { 1 } else { 2 };
    let mut split = s.split(':');
    let h = number_range(split.next()?, min_d, 2)?;
    let min = number_range(split.next()?, min_d, 2)?;
    let sec = split.next().unwrap_or("00");
    if split.next().is_some() {
        return None;
    }
    let (sec, ms) = match sec.split_once('.') {
        None => (sec, 0),
        Some((a, b)) if !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit()) => {
            let mut frac = 0;
            for i in 0..3 {
                frac = 10 * frac + b.as_bytes().get(i).map_or(0, |x| i64::from(*x - b'0'));
            }
            (a, frac)
        }
        _ => return None,
    };
    let sec = number_range(sec, min_d, 2)?;
    if min > 59 || sec > 59 || h > 24 || (h == 24 && min + sec + ms != 0) {
        return None;
    }
    Some([h as f64, min as f64, sec as f64, ms as f64])
}

fn iso(s: &str, vm: &Vm) -> Option<f64> {
    let ylen = if s.starts_with(['+', '-']) { 7 } else { 4 };
    let text = s.get(..ylen)?;
    let year = if ylen == 4 {
        number(text, 4)?
    } else {
        let n = number(&text[1..], 6)?;
        if text.starts_with('-') {
            if n == 0 {
                return None;
            }
            -n
        } else {
            n
        }
    };
    let rest = &s[ylen..];
    let (date, time, lax) = if let Some((a, b)) = rest.split_once('T') {
        (a, Some(b), false)
    } else if let Some((a, b)) = rest.split_once(' ') {
        (a, Some(b.trim_start()), true)
    } else {
        (rest, None, false)
    };
    let min_d = if lax { 1 } else { 2 };
    let mut parts = date.split('-');
    if parts.next() != Some("") {
        return None;
    }
    let month = parts.next().map(|s| number_range(s, min_d, 2)).unwrap_or(Some(1))?;
    let day = parts.next().map(|s| number_range(s, min_d, 2)).unwrap_or(Some(1))?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (clock, off) = match time {
        None => ([0.; 4], Some(0)),
        Some(t) => {
            let cut = t.find(['Z', '+', '-']).unwrap_or(t.len());
            let tz = &t[cut..];
            let off = if tz.is_empty() { None } else { Some(timezone(tz, tz.contains(':'), lax)?) };
            (parse_clock(&t[..cut], lax)?, off)
        }
    };
    let wall = wall_time([year as f64, (month - 1) as f64, day as f64, clock[0], clock[1], clock[2], clock[3]], off.unwrap_or(0));
    Some(clip(if off.is_some() { wall } else { vm.local_wall_to_utc_ms(wall) }))
}

fn rfc(s: &str) -> Option<f64> {
    let mut it = s.split_ascii_whitespace();
    let first = it.next()?;
    let first =
        if WEEK.iter().any(|d| d.eq_ignore_ascii_case(first.trim_end_matches(','))) { it.next()? } else { first };
    let next = it.next()?;
    let (mon, day) = if first.parse::<u8>().is_ok() { (next, first) } else { (first, next) };
    let month = MONTHS.iter().position(|m| m.eq_ignore_ascii_case(mon))?;
    let day = day.parse::<u8>().ok()?;
    if !(1..=31).contains(&day) {
        return None;
    }
    let mut y = it.next()?.parse::<i64>().ok()?;
    if (0..50).contains(&y) {
        y += 2000;
    } else if (50..100).contains(&y) {
        y += 1900;
    }
    let [h, m, sec, ms] = parse_clock(it.next()?, false)?;
    let z = it.next()?;
    let zone = z.strip_prefix("GMT").filter(|v| !v.is_empty()).unwrap_or(z);
    let off = timezone(zone, zone.contains(':'), false)?;
    if it.next().is_some() {
        return None;
    }
    Some(make([y as f64, month as f64, day as f64, h, m, sec, ms], off))
}

fn parse_time(s: &str, zone: &Vm) -> f64 {
    if !s.is_ascii() {
        return f64::NAN;
    }
    let s = s.trim();
    iso(s, zone).or_else(|| rfc(s)).unwrap_or(f64::NAN)
}

#[derive(Clone, Copy)]
enum Format {
    Iso,
    Utc,
    Local,
    Date,
    Time,
}

fn format_date(t: f64, offset: i32, fmt: Format) -> String {
    if !t.is_finite() {
        return "Invalid Date".into();
    }
    let ms = t as i64 + i64::from(offset) * 60_000;
    let [y, m, d, h, min, s, frac] = parts(ms);
    let weekday = WEEK[(ms.div_euclid(DAY) + 4).rem_euclid(7) as usize];
    let month = MONTHS[m as usize];
    if matches!(fmt, Format::Iso) {
        let y = if (0..=9999).contains(&y) { format!("{y:04}") } else { format!("{y:+07}") };
        return format!("{y}-{month:02}-{d:02}T{h:02}:{min:02}:{s:02}.{frac:03}Z", month = m + 1);
    }
    // At least four digits of the year, after the sign of a negative one.
    let y = if y < 0 { format!("-{:04}", -y) } else { format!("{y:04}") };
    if matches!(fmt, Format::Utc) {
        return format!("{weekday}, {d:02} {month} {y} {h:02}:{min:02}:{s:02} GMT");
    }
    let date = format!("{weekday} {month} {d:02} {y}");
    let sign = if offset < 0 { '-' } else { '+' };
    let off = offset.unsigned_abs();
    let time = format!("{h:02}:{min:02}:{s:02} GMT{sign}{:02}{:02}", off / 60, off % 60);
    match fmt {
        Format::Date => date,
        Format::Time => time,
        _ => format!("{date} {time}"),
    }
}

fn get<const I: usize, const UTC: bool>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let t = value(cx, this)?;
    if !t.is_finite() || I == 9 {
        return Ok(JsValue::number(t));
    }
    let offset = if UTC { 0 } else { cx.vm.local_offset_east_minutes_at(t) };
    let ms = t as i64 + if UTC { 0 } else { i64::from(offset) * 60_000 };
    let v = match I {
        7 => (ms.div_euclid(DAY) + 4).rem_euclid(7),
        8 => -i64::from(offset),
        10 => parts(ms)[0] - 1900,
        _ => parts(ms)[I],
    };
    Ok(JsValue::number(v as f64))
}

fn set<const I: usize, const N: usize, const UTC: bool>(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let old = value(cx, this)?;
    let off = if UTC { 0 } else { cx.vm.local_offset_east_minutes_at(old) };
    let base = if old.is_nan() { 0 } else { old as i64 + i64::from(off) * 60_000 };
    let mut p = parts(base).map(|v| v as f64);
    let first = cx.to_number(arg(args, 0))?;
    let t = if I == 9 {
        clip(first)
    } else {
        let i = if I == 10 { 0 } else { I };
        p[i] = if I == 10 && (0.0..=99.).contains(&first.trunc()) { 1900. + first.trunc() } else { first };
        for (dst, &v) in p[i + 1..].iter_mut().zip(args.iter().skip(1).take(N - 1)) {
            *dst = cx.to_number(v)?;
        }
        if old.is_nan() && i != 0 {
            // The arguments were converted first; an invalid date stays
            // whatever those conversions left it.
            return Ok(JsValue::number(f64::NAN));
        }
        let wall = wall_time(p, 0);
        clip(if UTC { wall } else { cx.vm.local_wall_to_utc_ms(wall) })
    };
    cx.vm.set_object_kind(this.as_obj().unwrap(), ObjectKind::Date(t));
    Ok(JsValue::number(t))
}

fn primitive(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let Some(o) = this.as_obj() else {
        return Err(cx.vm.type_error("Expected an object"));
    };
    let hint = arg(args, 0).as_str_id().map(|id| cx.vm.str_of(id).clone());
    let hint = match hint.as_deref() {
        Some("default" | "string") => Hint::String,
        Some("number") => Hint::Number,
        _ => return Err(cx.vm.type_error("Invalid primitive hint")),
    };
    cx.ordinary_to_primitive(o, this, hint)
}

fn to_json(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let obj = cx.to_object(this)?;
    let obj = cx.root(JsValue::from_obj(obj));
    let v = cx.to_primitive(obj, Hint::Number)?;
    if v.is_number() && !cx.to_number(v)?.is_finite() {
        return Ok(JsValue::NULL);
    }
    let k = cx.vm.atoms.intern("toISOString");
    let f = cx.get_v(obj, k)?;
    cx.call(f, obj, &[])
}

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.new_object();
    vm.realm.date_proto = proto;
    let ctor = constructor(vm, "Date", 7, date, proto);
    methods(
        vm,
        ctor,
        &[
            ("now", 0, |cx, _, _| Ok(JsValue::number(now(cx.vm)))),
            ("parse", 1, |cx, _, a| {
                let s = cx.to_string(arg(a, 0))?;
                Ok(JsValue::number(parse_time(&s, cx.vm)))
            }),
            ("UTC", 7, |cx, _, a| Ok(JsValue::number(make(fields(cx, a)?, 0)))),
        ],
    );
    methods(
        vm,
        proto,
        &[
            ("valueOf", 0, get::<9, true>),
            ("getTime", 0, get::<9, true>),
            ("setTime", 1, set::<9, 1, true>),
            ("getYear", 0, get::<10, false>),
            ("setYear", 1, set::<10, 1, false>),
            ("getTimezoneOffset", 0, get::<8, false>),
            ("toJSON", 1, to_json),
            ("toISOString", 0, |cx, t, _| {
                let n = value(cx, t)?;
                if n.is_nan() {
                    return Err(cx.vm.range_error("Invalid time value"));
                }
                Ok(cx.vm.new_string(&format_date(n, 0, Format::Iso)))
            }),
        ],
    );
    macro_rules! fields {($(($name:literal,$i:literal,$n:literal)),*)=>{$(
        methods(vm,proto,&[(concat!("get",$name),0,get::<$i,false>),(concat!("getUTC",$name),0,get::<$i,true>),
          (concat!("set",$name),$n,set::<$i,$n,false>),(concat!("setUTC",$name),$n,set::<$i,$n,true>)]);
    )*}}
    fields!(
        ("FullYear", 0, 3),
        ("Month", 1, 2),
        ("Date", 2, 1),
        ("Hours", 3, 4),
        ("Minutes", 4, 3),
        ("Seconds", 5, 2),
        ("Milliseconds", 6, 1)
    );
    methods(vm, proto, &[("getDay", 0, get::<7, false>), ("getUTCDay", 0, get::<7, true>)]);
    macro_rules! formatter {
        ($name:literal,$fmt:ident,$utc:literal) => {
            methods(
                vm,
                proto,
                &[($name, 0, |cx, t, _| {
                    let n = value(cx, t)?;
                    let off = if $utc { 0 } else { cx.vm.local_offset_east_minutes_at(n) };
                    Ok(cx.vm.new_string(&format_date(n, off, Format::$fmt)))
                })],
            )
        };
    }
    formatter!("toString", Local, false);
    formatter!("toUTCString", Utc, true);
    formatter!("toDateString", Date, false);
    formatter!("toTimeString", Time, false);
    methods(
        vm,
        proto,
        &[
            ("toLocaleString", 0, |cx, t, args| {
                let n = value(cx, t)?;
                super::intl::datetime::date_to_locale_string(
                    cx,
                    n,
                    args,
                    super::intl::datetime::DtfRequired::Any,
                    super::intl::datetime::DtfDefaults::All,
                )
            }),
            ("toLocaleDateString", 0, |cx, t, args| {
                let n = value(cx, t)?;
                super::intl::datetime::date_to_locale_string(
                    cx,
                    n,
                    args,
                    super::intl::datetime::DtfRequired::Date,
                    super::intl::datetime::DtfDefaults::Date,
                )
            }),
            ("toLocaleTimeString", 0, |cx, t, args| {
                let n = value(cx, t)?;
                super::intl::datetime::date_to_locale_string(
                    cx,
                    n,
                    args,
                    super::intl::datetime::DtfRequired::Time,
                    super::intl::datetime::DtfDefaults::Time,
                )
            }),
        ],
    );
    let utc = vm.atoms.intern("toUTCString");
    let alias = vm.atoms.intern("toGMTString");
    if let Some((crate::object::SlotValue::Data(f), _)) = vm.get_own(proto, utc) {
        vm.define_value(proto, alias, f, PropFlags::HIDDEN);
    }
    let f = vm.new_native_fn("[Symbol.toPrimitive]", 1, primitive, false);
    vm.define_value(proto, Atom::SYM_TO_PRIMITIVE, JsValue::from_obj(f), PropFlags(PropFlags::CONFIGURABLE));
}
