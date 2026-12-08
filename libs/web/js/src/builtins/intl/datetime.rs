//! `Intl.DateTimeFormat` (ECMA-402 §11): constructor, option validation in exact spec order,
//! `resolvedOptions`, legacy `FallbackSymbol`, `format`, `formatToParts`, `formatRange`,
//! `formatRangeToParts`, and `Date`/`Temporal` `toLocale*String` entry points.

use super::data::{
    canonical_calendar, default_calendars_for_region, default_hour_cycles, number_symbols,
    numbering_digits,
};
use super::datetime_fmt::{format_range_values, format_value_parts, DtfInput};
use super::locale_tag::{is_valid_unicode_type, locale_list, resolve_locale, ParsedLocale};
use super::tz_rules::{lookup_tz, parse_offset_tz, TzRecord};
use super::{
    get_number_option, get_option, option_value, options_object, parts_result, record,
    supported_locales_of, unwrap_legacy_this, wrap_legacy_this, IntlData, IntlObject, Props,
    DATETIME,
};
use crate::atom::Atom;
use crate::builtins::temporal::TemporalObj;
use crate::builtins::{arg, getter, methods};
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedTz {
    Named(TzRecord),
    Offset(i32),
}

#[derive(Clone)]
pub struct DateTimeFormat {
    pub locale: String,
    pub data_locale: String,
    pub calendar: String,
    pub numbering_system: String,
    pub time_zone: String,
    pub tz_resolved: ResolvedTz,
    pub hour_cycle: Option<&'static str>,
    pub hour12: Option<bool>,
    pub weekday: Option<&'static str>,
    pub era: Option<&'static str>,
    pub year: Option<&'static str>,
    pub month: Option<&'static str>,
    pub day: Option<&'static str>,
    pub day_period: Option<&'static str>,
    pub hour: Option<&'static str>,
    pub minute: Option<&'static str>,
    pub second: Option<&'static str>,
    pub fractional_second_digits: Option<u32>,
    pub time_zone_name: Option<&'static str>,
    pub date_style: Option<&'static str>,
    pub time_style: Option<&'static str>,
    /// Whether any explicit component or dateStyle/timeStyle option was supplied.
    pub has_explicit_fields: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DtfRequired {
    Any,
    Date,
    Time,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DtfDefaults {
    Date,
    Time,
    All,
    ZonedDateTime,
}

pub(super) fn install(vm: &mut Vm, intl: ObjId) {
    let proto = vm.new_object();
    vm.realm.intl_protos[DATETIME] = proto;
    let ctor = vm.new_native_fn("DateTimeFormat", 0, construct, true);
    vm.realm.intl_ctors[1] = ctor;
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let key = vm.atoms.intern("DateTimeFormat");
    vm.define_value(intl, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);

    methods(vm, ctor, &[("supportedLocalesOf", 1, supported_locales_of)]);
    vm.realm.intl_bound[2] = vm.new_native_fn("", 1, format_impl::<false>, false);
    let fmt_key = vm.atoms.intern("format");
    getter(vm, proto, fmt_key, "get format", |cx, this, _| {
        super::bound_getter(cx, this, DATETIME, 1)
    });
    methods(
        vm,
        proto,
        &[
            ("formatToParts", 1, format_impl::<true>),
            ("formatRange", 2, format_range_impl::<false>),
            ("formatRangeToParts", 2, format_range_impl::<true>),
            ("resolvedOptions", 0, resolved_options),
        ],
    );
    let tag = vm.new_string("Intl.DateTimeFormat");
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
}

fn default_host_tz(vm: &Vm) -> (String, ResolvedTz) {
    if let Some(rec) = vm.timezone_iana { return (rec.primary.to_string(), ResolvedTz::Named(rec)); }
    let off = vm.timezone_offset_east_minutes;
    if off == 0 {
        let rec = lookup_tz("UTC").expect("UTC in TZ_ENTRIES");
        ("UTC".to_string(), ResolvedTz::Named(rec))
    } else {
        let sign = if off < 0 { '-' } else { '+' };
        let abs = off.abs();
        (format!("{sign}{:02}:{:02}", abs / 60, abs % 60), ResolvedTz::Offset(off))
    }
}

/// ECMA-402 `CreateDateTimeFormat(locales, options, required, defaults)`.
pub(crate) fn create_dtf(
    cx: &mut JsContext<'_>,
    locales_arg: JsValue,
    options_arg: JsValue,
    required: DtfRequired,
    defaults: DtfDefaults,
    force_tz: Option<(String, ResolvedTz)>,
) -> JsResult<DateTimeFormat> {
    let requested = locale_list(cx, locales_arg)?;
    let o = options_object(cx, options_arg, false)?;

    // Step 4: localeMatcher, calendar, numberingSystem
    get_option(cx, o, "localeMatcher", &["lookup", "best fit"], Some("best fit"))?;

    let cal_val = option_value(cx, o, "calendar")?;
    let opt_ca = if cal_val.is_undefined() {
        None
    } else {
        let s = cx.to_string(cal_val)?.to_string();
        if !is_valid_unicode_type(&s) {
            return Err(cx.vm.range_error("Invalid calendar option"));
        }
        Some(s.to_ascii_lowercase())
    };
    let valid_opt_ca = opt_ca.as_deref().and_then(canonical_calendar);

    let nu_val = option_value(cx, o, "numberingSystem")?;
    let opt_nu = if nu_val.is_undefined() {
        None
    } else {
        let s = cx.to_string(nu_val)?.to_string();
        if !is_valid_unicode_type(&s) {
            return Err(cx.vm.range_error("Invalid numberingSystem option"));
        }
        Some(s.to_ascii_lowercase())
    };
    let valid_opt_nu = opt_nu.as_deref().filter(|s| numbering_digits(s).is_some());

    // Step 12-13: hour12, hourCycle
    let h12_val = option_value(cx, o, "hour12")?;
    let hour12_opt = if h12_val.is_undefined() { None } else { Some(cx.vm.truthy(h12_val)) };
    let opt_hc = get_option(cx, o, "hourCycle", &["h11", "h12", "h23", "h24"], None)?;

    // Resolve locale with relevant keys `ca`, `hc`, `nu` (in alphabetical order!)
    let hc_for_resolve = if hour12_opt.is_some() { None } else { opt_hc };
    let res = resolve_locale(
        &requested,
        &[
            ("ca", valid_opt_ca, |s| canonical_calendar(s).is_some()),
            ("hc", hc_for_resolve, |s| matches!(s, "h11" | "h12" | "h23" | "h24")),
            ("nu", valid_opt_nu, |s| numbering_digits(s).is_some()),
        ],
    );

    // Compute default calendar / numberingSystem / hourCycle from resolved locale
    let parsed_data = ParsedLocale::parse(&res.data_locale);
    let lang = parsed_data.as_ref().map_or("en", |p| p.language.as_str());
    let region = parsed_data
        .as_ref()
        .and_then(|p| p.region.as_deref())
        .unwrap_or_else(|| if lang == "en" { "US" } else { "" });
    let default_cal = default_calendars_for_region(region)[0];
    let calendar = res
        .ext
        .iter()
        .find(|(k, _)| *k == "ca")
        .and_then(|(_, v)| canonical_calendar(v))
        .unwrap_or(default_cal)
        .to_string();
    let default_ns = number_symbols(&res.data_locale).default_ns;
    let numbering_system = res
        .ext
        .iter()
        .find(|(k, _)| *k == "nu")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| default_ns.to_string());

    let default_hc = default_hour_cycles(lang, region)[0];
    let hc_from_ext = res.ext.iter().find(|(k, _)| *k == "hc").map(|(_, v)| match v.as_str() {
        "h11" => "h11",
        "h12" => "h12",
        "h23" => "h23",
        "h24" => "h24",
        _ => default_hc,
    });
    // Strip `-hc-*` from resolved locale if `hour12` was explicitly set!
    let mut resolved_locale = res.locale;
    if hour12_opt.is_some() {
        if let Some(mut p) = ParsedLocale::parse(&resolved_locale) {
            p.u_keywords.retain(|(k, _)| k != "hc");
            resolved_locale = p.format_tag();
        }
    }

    // Step 29: timeZone
    let tz_val = option_value(cx, o, "timeZone")?;
    let (time_zone, tz_resolved) = if tz_val.is_undefined() {
        force_tz.unwrap_or_else(|| default_host_tz(cx.vm))
    } else {
        if force_tz.is_some() {
            return Err(cx.vm.type_error("timeZone option cannot be used with Temporal.ZonedDateTime.toLocaleString"));
        }
        let tz_str = cx.to_string(tz_val)?.to_string();
        if let Some((canon, mins)) = parse_offset_tz(&tz_str) {
            (canon, ResolvedTz::Offset(mins))
        } else if let Some(rec) = lookup_tz(&tz_str) {
            // Preserve `rec.id` (case-normalized, NOT link-canonicalized) per ES2025 `canonical-tz`!
            (rec.id.to_string(), ResolvedTz::Named(rec))
        } else {
            return Err(cx.vm.range_error(&format!("Invalid time zone specified: {tz_str}")));
        }
    };

    // Step 36: Date/time component options in exact spec order
    let weekday = get_option(cx, o, "weekday", &["narrow", "short", "long"], None)?;
    let era = get_option(cx, o, "era", &["narrow", "short", "long"], None)?;
    let year = get_option(cx, o, "year", &["2-digit", "numeric"], None)?;
    let month = get_option(cx, o, "month", &["2-digit", "numeric", "narrow", "short", "long"], None)?;
    let day = get_option(cx, o, "day", &["2-digit", "numeric"], None)?;
    let day_period = get_option(cx, o, "dayPeriod", &["narrow", "short", "long"], None)?;
    let hour = get_option(cx, o, "hour", &["2-digit", "numeric"], None)?;
    let minute = get_option(cx, o, "minute", &["2-digit", "numeric"], None)?;
    let second = get_option(cx, o, "second", &["2-digit", "numeric"], None)?;
    let fractional_second_digits = get_number_option(cx, o, "fractionalSecondDigits", 1, 3)?;
    let time_zone_name = get_option(
        cx,
        o,
        "timeZoneName",
        &["short", "long", "shortOffset", "longOffset", "shortGeneric", "longGeneric"],
        None,
    )?;

    // Step 37: formatMatcher
    get_option(cx, o, "formatMatcher", &["basic", "best fit"], Some("best fit"))?;

    // Step 38-39: dateStyle, timeStyle
    let date_style = get_option(cx, o, "dateStyle", &["full", "long", "medium", "short"], None)?;
    let time_style = get_option(cx, o, "timeStyle", &["full", "long", "medium", "short"], None)?;

    let has_explicit_date = weekday.is_some() || era.is_some() || year.is_some() || month.is_some() || day.is_some();
    let has_explicit_time = day_period.is_some()
        || hour.is_some()
        || minute.is_some()
        || second.is_some()
        || fractional_second_digits.is_some();
    let has_explicit_components = has_explicit_date || has_explicit_time || time_zone_name.is_some();

    if (date_style.is_some() || time_style.is_some()) && has_explicit_components {
        return Err(cx.vm.type_error("Cannot combine dateStyle/timeStyle with individual date/time options"));
    }
    if required == DtfRequired::Date && time_style.is_some() {
        return Err(cx.vm.type_error("timeStyle is not allowed for date-only formatting"));
    }
    if required == DtfRequired::Time && date_style.is_some() {
        return Err(cx.vm.type_error("dateStyle is not allowed for time-only formatting"));
    }

    let mut eff_year = year;
    let mut eff_month = month;
    let mut eff_day = day;
    let mut eff_hour = hour;
    let mut eff_minute = minute;
    let mut eff_second = second;
    let mut eff_tzn = time_zone_name;

    let has_real_date = weekday.is_some() || year.is_some() || month.is_some() || day.is_some();
    let need_defaults = match required {
        DtfRequired::Any => !has_real_date && !has_explicit_time && date_style.is_none() && time_style.is_none(),
        DtfRequired::Date => !has_real_date && date_style.is_none(),
        DtfRequired::Time => !has_explicit_time && time_style.is_none(),
    };
    if need_defaults {
        match defaults {
            DtfDefaults::Date => {
                eff_year = Some("numeric");
                eff_month = Some("numeric");
                eff_day = Some("numeric");
            }
            DtfDefaults::Time => {
                eff_hour = Some("numeric");
                eff_minute = Some("numeric");
                eff_second = Some("numeric");
            }
            DtfDefaults::All => {
                eff_year = Some("numeric");
                eff_month = Some("numeric");
                eff_day = Some("numeric");
                eff_hour = Some("numeric");
                eff_minute = Some("numeric");
                eff_second = Some("numeric");
            }
            DtfDefaults::ZonedDateTime => {
                eff_year = Some("numeric");
                eff_month = Some("numeric");
                eff_day = Some("numeric");
                eff_hour = Some("numeric");
                eff_minute = Some("numeric");
                eff_second = Some("numeric");
                if eff_tzn.is_none() {
                    eff_tzn = Some("short");
                }
            }
        }
    }

    let has_hour = eff_hour.is_some() || time_style.is_some();
    let (hour_cycle, hour12) = if has_hour {
        let hc: &'static str = match hour12_opt {
            Some(true) => if lang == "ja" || default_hc == "h11" { "h11" } else { "h12" },
            Some(false) => if default_hc == "h24" { "h24" } else { "h23" },
            None => opt_hc.or(hc_from_ext).unwrap_or(default_hc),
        };
        let h12 = matches!(hc, "h11" | "h12");
        (Some(hc), Some(h12))
    } else {
        (None, None)
    };

    Ok(DateTimeFormat {
        locale: resolved_locale,
        data_locale: res.data_locale,
        calendar,
        numbering_system,
        time_zone,
        tz_resolved,
        hour_cycle,
        hour12,
        weekday,
        era,
        year: eff_year,
        month: eff_month,
        day: eff_day,
        day_period,
        hour: eff_hour,
        minute: eff_minute,
        second: eff_second,
        fractional_second_digits,
        time_zone_name: eff_tzn,
        date_style,
        time_style,
        has_explicit_fields: has_real_date || has_explicit_time || date_style.is_some() || time_style.is_some(),
    })
}

fn construct(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    let default = cx.vm.realm.intl_protos[DATETIME];
    let proto = if nt.is_undefined() { default } else { cx.prototype_for_new(nt, default)? };
    cx.root(JsValue::from_obj(proto));

    let dtf = create_dtf(cx, arg(args, 0), arg(args, 1), DtfRequired::Any, DtfDefaults::Date, None)?;
    let data = IntlData::DateTime(dtf);
    cx.vm.heap.note_alloc(std::mem::size_of::<IntlObject>());
    let created = cx.vm.alloc_object(Some(proto), ObjectKind::Intl(Box::new(IntlObject { data, bound: None })));
    if nt.is_undefined() {
        let ctor = cx.vm.realm.intl_ctors[1];
        return wrap_legacy_this(cx, this, ctor, created);
    }
    Ok(JsValue::from_obj(created))
}

fn resolved_options(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let ctor = cx.vm.realm.intl_ctors[1];
    let (_, IntlData::DateTime(dtf)) = unwrap_legacy_this(cx, this, DATETIME, ctor)? else { unreachable!() };
    let mut props: Props = vec![
        ("locale", cx.vm.new_string(&dtf.locale)),
        ("calendar", cx.vm.new_string(&dtf.calendar)),
        ("numberingSystem", cx.vm.new_string(&dtf.numbering_system)),
        ("timeZone", cx.vm.new_string(&dtf.time_zone)),
    ];
    if let Some(hc) = dtf.hour_cycle {
        props.push(("hourCycle", cx.vm.new_string(hc)));
    }
    if let Some(h12) = dtf.hour12 {
        props.push(("hour12", JsValue::from_bool(h12)));
    }
    if dtf.date_style.is_none() && dtf.time_style.is_none() {
        let opt_fields: [(&str, Option<&str>); 10] = [
            ("weekday", dtf.weekday),
            ("era", dtf.era),
            ("year", dtf.year),
            ("month", dtf.month),
            ("day", dtf.day),
            ("dayPeriod", dtf.day_period),
            ("hour", dtf.hour),
            ("minute", dtf.minute),
            ("second", dtf.second),
            ("timeZoneName", dtf.time_zone_name),
        ];
        for (name, val) in opt_fields {
            if name == "timeZoneName" {
                if let Some(fsd) = dtf.fractional_second_digits {
                    props.push(("fractionalSecondDigits", JsValue::from_i32(fsd as i32)));
                }
            }
            if let Some(v) = val {
                props.push((name, cx.vm.new_string(v)));
            }
        }
    } else {
        if let Some(ds) = dtf.date_style {
            props.push(("dateStyle", cx.vm.new_string(ds)));
        }
        if let Some(ts) = dtf.time_style {
            props.push(("timeStyle", cx.vm.new_string(ts)));
        }
    }
    Ok(record(cx.vm, &props))
}

fn format_impl<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ctor = cx.vm.realm.intl_ctors[1];
    let (_, IntlData::DateTime(dtf)) = unwrap_legacy_this(cx, this, DATETIME, ctor)? else { unreachable!() };
    let input = DtfInput::from_js(cx, arg(args, 0), true)?;
    let parts = format_value_parts(cx, &dtf, &input)?;
    Ok(parts_result(cx.vm, &parts, PARTS, None))
}

fn format_range_impl<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ctor = cx.vm.realm.intl_ctors[1];
    let (_, IntlData::DateTime(dtf)) = unwrap_legacy_this(cx, this, DATETIME, ctor)? else { unreachable!() };
    let start_arg = arg(args, 0);
    let end_arg = arg(args, 1);
    if start_arg.is_undefined() || end_arg.is_undefined() {
        return Err(cx.vm.type_error("formatRange requires both startDate and endDate"));
    }
    let start = DtfInput::from_js(cx, start_arg, false)?;
    let end = DtfInput::from_js(cx, end_arg, false)?;
    let parts = format_range_values(cx, &dtf, &start, &end)?;
    if !PARTS {
        let s: String = parts.iter().map(|(_, v, _)| v.as_str()).collect();
        return Ok(cx.vm.new_string(&s));
    }
    let list = cx.vm.new_array(Vec::new());
    cx.root(JsValue::from_obj(list));
    for (kind, text, source) in parts {
        let props = [
            ("type", cx.vm.new_string(kind)),
            ("value", cx.vm.new_string(&text)),
            ("source", cx.vm.new_string(source)),
        ];
        let part = record(cx.vm, &props);
        cx.push_literal_item(list, part)?;
    }
    Ok(JsValue::from_obj(list))
}

/// Entry point for `Date.prototype.toLocale{,Date,Time}String`.
pub(in crate::builtins) fn date_to_locale_string(
    cx: &mut JsContext<'_>,
    ms: f64,
    args: &[JsValue],
    required: DtfRequired,
    defaults: DtfDefaults,
) -> JsResult<JsValue> {
    let dtf = create_dtf(cx, arg(args, 0), arg(args, 1), required, defaults, None)?;
    if !ms.is_finite() {
        return Ok(cx.vm.new_string("Invalid Date"));
    }
    let parts = format_value_parts(cx, &dtf, &DtfInput::EpochMs(ms))?;
    Ok(parts_result(cx.vm, &parts, false, None))
}

/// Entry point for `Temporal.*.prototype.toLocaleString`.
pub(in crate::builtins) fn temporal_to_locale_string(
    cx: &mut JsContext<'_>,
    obj: &TemporalObj,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let (required, defaults, force_tz, input) = match obj {
        TemporalObj::Instant(ns) => (DtfRequired::Any, DtfDefaults::All, None, DtfInput::Instant(*ns)),
        TemporalObj::PlainDate { date, cal } => (DtfRequired::Date, DtfDefaults::Date, None, DtfInput::PlainDate(*date, *cal)),
        TemporalObj::PlainTime(t) => (DtfRequired::Time, DtfDefaults::Time, None, DtfInput::PlainTime(*t)),
        TemporalObj::PlainDateTime { dt, cal } => (DtfRequired::Any, DtfDefaults::All, None, DtfInput::PlainDateTime(*dt, *cal)),
        TemporalObj::PlainYearMonth { date, cal } => (DtfRequired::Date, DtfDefaults::Date, None, DtfInput::PlainYearMonth(*date, *cal)),
        TemporalObj::PlainMonthDay { date, cal } => (DtfRequired::Date, DtfDefaults::Date, None, DtfInput::PlainMonthDay(*date, *cal)),
        TemporalObj::ZonedDateTime { epoch_ns, tz, .. } => {
            let tz_id = tz.id();
            let resolved = match tz {
                crate::builtins::temporal::iso::TimeZone::Named(rec) => ResolvedTz::Named(*rec),
                crate::builtins::temporal::iso::TimeZone::Utc => {
                    ResolvedTz::Named(lookup_tz("UTC").expect("UTC in TZ_ENTRIES"))
                }
                crate::builtins::temporal::iso::TimeZone::Offset(off) => {
                    ResolvedTz::Offset((*off / 60_000_000_000) as i32)
                }
            };
            (DtfRequired::Any, DtfDefaults::ZonedDateTime, Some((tz_id, resolved)), DtfInput::Instant(*epoch_ns))
        }
        TemporalObj::Duration(_) => {
            return Err(cx.vm.type_error("Duration uses Intl.DurationFormat"));
        }
    };
    let dtf = create_dtf(cx, arg(args, 0), arg(args, 1), required, defaults, force_tz)?;
    if let TemporalObj::ZonedDateTime { cal, .. } = obj {
        if *cal != crate::builtins::temporal::calendars::CalendarId::Iso8601 && cal.as_str() != dtf.calendar {
            return Err(cx.vm.range_error("Calendar mismatch for Temporal.ZonedDateTime"));
        }
    }
    let parts = format_value_parts(cx, &dtf, &input)?;
    Ok(parts_result(cx.vm, &parts, false, None))
}
