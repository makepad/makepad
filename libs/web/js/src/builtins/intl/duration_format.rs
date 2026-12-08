//! `Intl.DurationFormat` (ECMA-402 Stage 4 / ES2025):
//! full duration formatting (`long`, `short`, `narrow`, `digital`), per-unit styles/displays,
//! `fractionalDigits`, subsecond folding, `format`, `formatToParts`, and `Temporal.Duration` input.

use super::list::list_separators;
use super::locale_tag::locale_list;
use super::number::{format_math_val, resolve_numbering_system, NumberFormat, RoundingType};
use super::number_dec::{Decimal, MathVal};
use super::{
    get_number_option, get_option, options_object, record, supported_locales_of, this_data,
    IntlData, IntlObject, Part, Props, DURATION_FORMAT,
};
use crate::atom::Atom;
use crate::builtins::temporal::iso::IsoDuration;
use crate::builtins::temporal::{get_temporal, TemporalObj};
use crate::builtins::{arg, methods};
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

#[derive(Clone)]
pub struct DurationFormat {
    pub locale: String,
    pub data_locale: String,
    pub numbering_system: String,
    pub style: &'static str,
    /// `[years, months, weeks, days, hours, minutes, seconds, milliseconds, microseconds, nanoseconds]`
    pub unit_styles: [&'static str; 10],
    pub unit_displays: [&'static str; 10],
    pub fractional_digits: Option<u32>,
}

const UNIT_NAMES: [&str; 10] = [
    "years", "months", "weeks", "days", "hours", "minutes", "seconds",
    "milliseconds", "microseconds", "nanoseconds",
];
const UNIT_SINGULAR: [&str; 10] = [
    "year", "month", "week", "day", "hour", "minute", "second",
    "millisecond", "microsecond", "nanosecond",
];
const DISPLAY_NAMES: [&str; 10] = [
    "yearsDisplay", "monthsDisplay", "weeksDisplay", "daysDisplay", "hoursDisplay",
    "minutesDisplay", "secondsDisplay", "millisecondsDisplay", "microsecondsDisplay",
    "nanosecondsDisplay",
];

pub(super) fn install(vm: &mut Vm, intl: ObjId) {
    let proto = vm.new_object();
    vm.realm.intl_protos[DURATION_FORMAT] = proto;
    let ctor = vm.new_native_fn("DurationFormat", 0, construct, true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let key = vm.atoms.intern("DurationFormat");
    vm.define_value(intl, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    methods(vm, ctor, &[("supportedLocalesOf", 1, supported_locales_of)]);
    methods(
        vm,
        proto,
        &[
            ("format", 1, format_method::<false>),
            ("formatToParts", 1, format_method::<true>),
            ("resolvedOptions", 0, resolved_options),
        ],
    );
    let tag = vm.new_string("Intl.DurationFormat");
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
}

/// ECMA-402 `GetDurationUnitOptions` for unit index `i` (0..10).
fn read_unit_option(
    cx: &mut JsContext<'_>,
    o: Option<ObjId>,
    i: usize,
    base_style: &'static str,
    prev_style: &'static str,
) -> JsResult<(&'static str, &'static str)> {
    let styles: &[&'static str] = match i {
        0..=3 => &["long", "short", "narrow"],
        4..=6 => &["long", "short", "narrow", "numeric", "2-digit"],
        _ => &["long", "short", "narrow", "numeric"],
    };
    let digital_base: &'static str = match i {
        0..=3 => "short",
        4..=6 => "numeric",
        _ => "numeric",
    };
    let style_opt = get_option(cx, o, UNIT_NAMES[i], styles, None)?;
    let display_default: &'static str = if style_opt.is_some() {
        "always"
    } else if base_style == "digital" && (4..=6).contains(&i) {
        "always"
    } else {
        "auto"
    };
    let display_opt = get_option(cx, o, DISPLAY_NAMES[i], &["auto", "always"], None)?;
    let display = display_opt.unwrap_or(display_default);

    let style = match style_opt {
        Some(s) => s,
        None => {
            if base_style == "digital" {
                digital_base
            } else if prev_style == "numeric" || prev_style == "2-digit" {
                if i == 5 || i == 6 {
                    "2-digit"
                } else {
                    "numeric"
                }
            } else {
                base_style
            }
        }
    };

    // Spec conflict checks:
    // 1. If display is "always" and style is "numeric" for subseconds (ms/us/ns), RangeError!
    if i >= 7 && style == "numeric" && display == "always" && display_opt.is_some() {
        return Err(cx.vm.range_error("Subsecond unit with numeric style cannot have display 'always'"));
    }
    // 2. If previous unit is "numeric" or "2-digit", minutes/seconds MUST be "numeric" or "2-digit"
    //    and subseconds MUST be "numeric"!
    if prev_style == "numeric" || prev_style == "2-digit" {
        if i == 5 || i == 6 {
            if style != "numeric" && style != "2-digit" {
                return Err(cx.vm.range_error("Incompatible duration unit style after numeric/2-digit"));
            }
            // In digital/numeric sequences, minutes/seconds default to "2-digit" if unspecified
        } else if i >= 7 && style != "numeric" {
            return Err(cx.vm.range_error("Subsecond unit must be numeric when previous unit is numeric"));
        }
    }
    // 3. `seconds`/`minutes` as `"numeric"`/`"2-digit"` or subseconds as `"numeric"` with incompatible display
    let final_style = if style_opt.is_none() && (i == 5 || i == 6) && (prev_style == "numeric" || prev_style == "2-digit") {
        "2-digit"
    } else {
        style
    };
    let final_display = if i >= 7 && final_style == "numeric" { "auto" } else { display };
    Ok((final_style, final_display))
}

fn construct(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("Intl.DurationFormat requires new"));
    }
    let default = cx.vm.realm.intl_protos[DURATION_FORMAT];
    let proto = cx.prototype_for_new(nt, default)?;
    cx.root(JsValue::from_obj(proto));

    let requested = locale_list(cx, arg(args, 0))?;
    let o = options_object(cx, arg(args, 1), true)?;

    get_option(cx, o, "localeMatcher", &["lookup", "best fit"], Some("best fit"))?;
    let (locale, data_locale, numbering_system) = resolve_numbering_system(cx, &requested, o)?;
    let style = get_option(cx, o, "style", &["long", "short", "narrow", "digital"], Some("short"))?.unwrap();

    let mut unit_styles = ["short"; 10];
    let mut unit_displays = ["auto"; 10];
    let mut prev_style = "";
    for i in 0..10 {
        let (us, ud) = read_unit_option(cx, o, i, style, prev_style)?;
        unit_styles[i] = us;
        unit_displays[i] = ud;
        prev_style = us;
    }
    let fractional_digits = get_number_option(cx, o, "fractionalDigits", 0, 9)?;

    let data = IntlData::DurationFormat(DurationFormat {
        locale,
        data_locale,
        numbering_system,
        style,
        unit_styles,
        unit_displays,
        fractional_digits,
    });
    cx.vm.heap.note_alloc(std::mem::size_of::<IntlObject>());
    Ok(JsValue::from_obj(
        cx.vm.alloc_object(Some(proto), ObjectKind::Intl(Box::new(IntlObject { data, bound: None }))),
    ))
}

fn resolved_options(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::DurationFormat(df)) = this_data(cx, this, DURATION_FORMAT)? else { unreachable!() };
    let mut props: Props = vec![
        ("locale", cx.vm.new_string(&df.locale)),
        ("numberingSystem", cx.vm.new_string(&df.numbering_system)),
        ("style", cx.vm.new_string(df.style)),
    ];
    for i in 0..10 {
        props.push((UNIT_NAMES[i], cx.vm.new_string(df.unit_styles[i])));
        props.push((DISPLAY_NAMES[i], cx.vm.new_string(df.unit_displays[i])));
    }
    if let Some(fd) = df.fractional_digits {
        props.push(("fractionalDigits", JsValue::from_i32(fd as i32)));
    }
    Ok(record(cx.vm, &props))
}

/// ECMA-402 `ToDurationRecord(input)`: accepts `Temporal.Duration`, ISO duration string,
/// or duration-like object (reading keys in alphabetical order!).
fn to_duration_record(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<IsoDuration> {
    if let Some(TemporalObj::Duration(d)) = get_temporal(cx.vm, v) {
        return Ok(*d);
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        let Ok(d) = crate::builtins::temporal::parse::parse_iso_duration(&s) else {
            return Err(cx.vm.range_error("Invalid ISO duration string"));
        };
        if !is_valid_duration(&d) {
            return Err(cx.vm.range_error("Duration out of valid range"));
        }
        return Ok(d);
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Duration must be an object or ISO duration string"));
    }
    let obj = v.as_obj().unwrap();
    cx.root(v);
    // Exact alphabetical read order per ECMA-402 ToDurationRecord:
    // days, hours, microseconds, milliseconds, minutes, months, nanoseconds, seconds, weeks, years
    let mut any = false;
    let mut read_int = |name: &str| -> JsResult<f64> {
        let val = cx.get_named(JsValue::from_obj(obj), name)?;
        if val.is_undefined() {
            return Ok(0.0);
        }
        any = true;
        let n = cx.to_number(val)?;
        if !n.is_finite() || n.fract() != 0.0 {
            return Err(cx.vm.range_error(&format!("Invalid duration field {name}")));
        }
        Ok(if n == 0.0 { 0.0 } else { n })
    };
    let days = read_int("days")?;
    let hours = read_int("hours")?;
    let microseconds = read_int("microseconds")?;
    let milliseconds = read_int("milliseconds")?;
    let minutes = read_int("minutes")?;
    let months = read_int("months")?;
    let nanoseconds = read_int("nanoseconds")?;
    let seconds = read_int("seconds")?;
    let weeks = read_int("weeks")?;
    let years = read_int("years")?;
    if !any {
        return Err(cx.vm.type_error("Duration object must have at least one duration property"));
    }
    let d = IsoDuration {
        years, months, weeks, days, hours, minutes, seconds, milliseconds, microseconds, nanoseconds,
    };
    if !is_valid_duration(&d) {
        return Err(cx.vm.range_error("Invalid duration values (mixed signs or out of range)"));
    }
    Ok(d)
}

fn is_valid_duration(d: &IsoDuration) -> bool {
    let vals = [
        d.years, d.months, d.weeks, d.days, d.hours, d.minutes, d.seconds,
        d.milliseconds, d.microseconds, d.nanoseconds,
    ];
    let mut sign = 0i8;
    for v in vals {
        if !v.is_finite() {
            return false;
        }
        if v > 0.0 {
            if sign < 0 { return false; }
            sign = 1;
        } else if v < 0.0 {
            if sign > 0 { return false; }
            sign = -1;
        }
    }
    if d.years.abs() >= 4_294_967_296.0
        || d.months.abs() >= 4_294_967_296.0
        || d.weeks.abs() >= 4_294_967_296.0
    {
        return false;
    }
    // Normalized time seconds must fit within ±2^53 seconds
    let total_ns: i128 = (d.days as i128) * 86_400_000_000_000i128
        + (d.hours as i128) * 3_600_000_000_000i128
        + (d.minutes as i128) * 60_000_000_000i128
        + (d.seconds as i128) * 1_000_000_000i128
        + (d.milliseconds as i128) * 1_000_000i128
        + (d.microseconds as i128) * 1_000i128
        + (d.nanoseconds as i128);
    total_ns.abs() < 9_007_199_254_740_992i128 * 1_000_000_000i128
}

/// Builds `(type, value, optional_unit)` parts for `DurationFormat`.
fn partition_duration(df: &DurationFormat, d: &IsoDuration) -> Vec<(Part, String, Option<&'static str>)> {
    let values = [
        d.years, d.months, d.weeks, d.days, d.hours, d.minutes, d.seconds,
        d.milliseconds, d.microseconds, d.nanoseconds,
    ];
    let is_neg = values.iter().any(|&v| v < 0.0);

    // Collect formatted element groups; each group is `Vec<(Part, String, Option<&'static str>)>`
    // to be joined by ListFormat(type: "unit", style: df.style or "short" for digital).
    let mut elements: Vec<Vec<(Part, String, Option<&'static str>)>> = Vec::new();
    let mut sign_displayed = false;
    let mut i = 0usize;

    while i < 10 {
        let style = df.unit_styles[i];
        let display = df.unit_displays[i];

        // Check if we are entering a `numeric`/`2-digit` digital clock run (hours..seconds)
        if (i == 4 || i == 5 || i == 6) && (style == "numeric" || style == "2-digit") {
            let mut dig_parts: Vec<(Part, String, Option<&'static str>)> = Vec::new();
            let mut j = i;
            let mut any_shown = false;
            while j <= 6 && (df.unit_styles[j] == "numeric" || df.unit_styles[j] == "2-digit") {
                let mut val = values[j];
                let mut sub_frac: Option<Decimal> = None;
                let mut stop_after_j = false;
                if j == 6 && df.unit_styles[7] == "numeric" {
                    // Fold ms + us + ns into seconds as exact decimal
                    let total_ns: i128 = (values[6] as i128) * 1_000_000_000i128
                        + (values[7] as i128) * 1_000_000i128
                        + (values[8] as i128) * 1_000i128
                        + (values[9] as i128);
                    let neg_sub = total_ns < 0 || (total_ns == 0 && is_neg && !sign_displayed);
                    let abs_s = total_ns.unsigned_abs().to_string();
                    let mut dec = Decimal::parse_unsigned(&abs_s, neg_sub).unwrap_or_else(|| Decimal::zero(neg_sub));
                    if !dec.is_zero() {
                        dec.exp -= 9;
                    }
                    sub_frac = Some(dec);
                    val = if total_ns != 0 { 1.0 } else { 0.0 };
                    stop_after_j = true;
                }
                let must_show = df.unit_displays[j] == "always"
                    || val != 0.0
                    || (j == 5 && any_shown && (values[6] != 0.0 || df.unit_displays[6] == "always" || (df.unit_styles[7] == "numeric" && (values[7] != 0.0 || values[8] != 0.0 || values[9] != 0.0))));
                if must_show {
                    if any_shown {
                        dig_parts.push(("literal", ":".into(), None));
                    }
                    let mut nf = NumberFormat::decimal_default(
                        df.locale.clone(),
                        df.data_locale.clone(),
                        df.numbering_system.clone(),
                    );
                    nf.grouping = "false";
                    if df.unit_styles[j] == "2-digit" || (any_shown && (j == 5 || j == 6)) {
                        nf.min_int = 2;
                    }
                    if let Some(fd) = df.fractional_digits {
                        if stop_after_j {
                            nf.min_frac = fd;
                            nf.max_frac = fd;
                            nf.rounding_mode = "trunc";
                        }
                    } else if stop_after_j {
                        nf.min_frac = 0;
                        nf.max_frac = 9;
                        nf.rounding_mode = "trunc";
                    }
                    let mv = if let Some(mut dec) = sub_frac {
                        if sign_displayed {
                            dec.negative = false;
                        } else if is_neg {
                            dec.negative = true;
                            sign_displayed = true;
                        }
                        MathVal::Finite(dec)
                    } else {
                        let abs_v = values[j].abs();
                        let neg_here = if !sign_displayed && is_neg {
                            sign_displayed = true;
                            true
                        } else {
                            false
                        };
                        let s = (abs_v as u128).to_string();
                        MathVal::Finite(Decimal::parse_unsigned(&s, neg_here).unwrap_or_else(|| Decimal::zero(neg_here)))
                    };
                    let formatted = format_math_val(&nf, &mv);
                    for (k, txt) in formatted {
                        dig_parts.push((k, txt, Some(UNIT_SINGULAR[j])));
                    }
                    any_shown = true;
                }
                j += 1;
                if stop_after_j {
                    j = 10;
                    break;
                }
            }
            if !dig_parts.is_empty() {
                elements.push(dig_parts);
            }
            i = j;
            continue;
        }

        // Standard unit formatting (or subsecond fractional fold when next unit is "numeric")
        let mut combined_dec: Option<Decimal> = None;
        let mut advance_to = i + 1;
        if (i == 6 || i == 7 || i == 8) && i + 1 < 10 && df.unit_styles[i + 1] == "numeric" {
            let total_ns: i128 = match i {
                6 => (values[6] as i128) * 1_000_000_000i128 + (values[7] as i128) * 1_000_000i128 + (values[8] as i128) * 1_000i128 + (values[9] as i128),
                7 => (values[7] as i128) * 1_000_000i128 + (values[8] as i128) * 1_000i128 + (values[9] as i128),
                _ => (values[8] as i128) * 1_000i128 + (values[9] as i128),
            };
            let shift = match i { 6 => 9, 7 => 6, _ => 3 };
            let neg_sub = total_ns < 0;
            let abs_s = total_ns.unsigned_abs().to_string();
            let mut dec = Decimal::parse_unsigned(&abs_s, neg_sub).unwrap_or_else(|| Decimal::zero(neg_sub));
            if !dec.is_zero() {
                dec.exp -= shift;
            }
            combined_dec = Some(dec);
            advance_to = 10;
        }

        let is_zero = match &combined_dec {
            Some(dec) => dec.is_zero(),
            None => values[i] == 0.0,
        };
        if is_zero && display == "auto" {
            i = advance_to;
            continue;
        }

        let mut nf = NumberFormat::decimal_default(
            df.locale.clone(),
            df.data_locale.clone(),
            df.numbering_system.clone(),
        );
        nf.style = "unit";
        nf.unit = super::unit::parse(UNIT_SINGULAR[i]);
        nf.unit_display = match style {
            "long" => "long",
            "narrow" => "narrow",
            _ => "short",
        };
        nf.rounding_type = RoundingType::FractionDigits;
        if combined_dec.is_some() {
            nf.rounding_mode = "trunc";
            if let Some(fd) = df.fractional_digits {
                nf.min_frac = fd;
                nf.max_frac = fd;
            } else {
                nf.min_frac = 0;
                nf.max_frac = 9;
            }
        } else {
            nf.min_frac = 0;
            nf.max_frac = 0;
        }

        let mv = if let Some(mut dec) = combined_dec {
            if sign_displayed {
                dec.negative = false;
            } else if is_neg {
                dec.negative = true;
                sign_displayed = true;
            }
            MathVal::Finite(dec)
        } else {
            let neg_here = if !sign_displayed && is_neg {
                sign_displayed = true;
                true
            } else {
                false
            };
            let abs_s = (values[i].abs() as u128).to_string();
            MathVal::Finite(Decimal::parse_unsigned(&abs_s, neg_here).unwrap_or_else(|| Decimal::zero(neg_here)))
        };

        let formatted = format_math_val(&nf, &mv);
        let group: Vec<(Part, String, Option<&'static str>)> = formatted
            .into_iter()
            .map(|(k, txt)| (k, txt, Some(UNIT_SINGULAR[i])))
            .collect();
        elements.push(group);
        i = advance_to;
    }

    // Join elements using ListFormat(type: "unit", style: list_style)
    let list_style = if df.style == "digital" { "short" } else { df.style };
    let lang = df.data_locale.split('-').next().unwrap_or("en");
    let (pair, last, middle) = list_separators(lang, "unit", list_style);
    let count = elements.len();
    let mut out = Vec::new();
    for (idx, elem) in elements.into_iter().enumerate() {
        if idx > 0 {
            let sep = if count == 2 { pair } else if idx == count - 1 { last } else { middle };
            out.push(("literal", sep.to_string(), None));
        }
        out.extend(elem);
    }
    out
}

fn format_method<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::DurationFormat(df)) = this_data(cx, this, DURATION_FORMAT)? else { unreachable!() };
    let dur = to_duration_record(cx, arg(args, 0))?;
    let parts = partition_duration(&df, &dur);
    if !PARTS {
        let s: String = parts.iter().map(|(_, v, _)| v.as_str()).collect();
        return Ok(cx.vm.new_string(&s));
    }
    let mut items = Vec::with_capacity(parts.len());
    for (kind, value, unit) in parts {
        let mut props: Props = vec![
            ("type", cx.vm.new_string(kind)),
            ("value", cx.vm.new_string(&value)),
        ];
        if let Some(u) = unit {
            props.push(("unit", cx.vm.new_string(u)));
        }
        items.push(record(cx.vm, &props));
    }
    Ok(JsValue::from_obj(cx.vm.new_array(items)))
}

/// Entry point for `Temporal.Duration.prototype.toLocaleString(locales, options)`.
pub(in crate::builtins) fn duration_to_locale_string(
    cx: &mut JsContext<'_>,
    dur: &IsoDuration,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let requested = locale_list(cx, arg(args, 0))?;
    let o = options_object(cx, arg(args, 1), true)?;
    get_option(cx, o, "localeMatcher", &["lookup", "best fit"], Some("best fit"))?;
    let (locale, data_locale, numbering_system) = resolve_numbering_system(cx, &requested, o)?;
    let style = get_option(cx, o, "style", &["long", "short", "narrow", "digital"], Some("short"))?.unwrap();
    let mut unit_styles = ["short"; 10];
    let mut unit_displays = ["auto"; 10];
    let mut prev_style = "";
    for i in 0..10 {
        let (us, ud) = read_unit_option(cx, o, i, style, prev_style)?;
        unit_styles[i] = us;
        unit_displays[i] = ud;
        prev_style = us;
    }
    let fractional_digits = get_number_option(cx, o, "fractionalDigits", 0, 9)?;
    let df = DurationFormat {
        locale,
        data_locale,
        numbering_system,
        style,
        unit_styles,
        unit_displays,
        fractional_digits,
    };
    let parts = partition_duration(&df, dur);
    let s: String = parts.iter().map(|(_, v, _)| v.as_str()).collect();
    Ok(cx.vm.new_string(&s))
}
