//! `Intl.DurationFormat` (ECMA-402 Stage 4 / ES2025):
//! full duration formatting (`long`, `short`, `narrow`, `digital`), per-unit styles/displays,
//! `fractionalDigits`, subsecond folding, `format`, `formatToParts`, and `Temporal.Duration` input.

use super::list::Separators;
use super::locale_tag::locale_list;
use super::number::{format_math_val, resolve_numbering_system, NumberFormat, RoundingType};
use super::number_dec::{Decimal, MathVal};
use super::{
    get_number_option, get_option, options_object, record, this_data,
    IntlData, Part, Props, DURATION_FORMAT,
};
use crate::builtins::temporal::duration::{read_duration_fields, UNIT_NAMES};
use crate::builtins::temporal::iso::{
    IsoDuration, MAX_TIME_DURATION_NS, NS_PER_DAY, NS_PER_HOUR, NS_PER_MIN, NS_PER_MS, NS_PER_SEC, NS_PER_US,
};
use crate::builtins::temporal::{get_temporal, TemporalObj};
use crate::builtins::{arg, methods};
use crate::error::JsResult;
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
    let proto = super::install_ctor::<DURATION_FORMAT>(vm, intl, 0);
    methods(
        vm,
        proto,
        &[
            ("format", 1, format_method::<false>),
            ("formatToParts", 1, format_method::<true>),
            ("resolvedOptions", 0, resolved_options),
        ],
    );
    vm.define_tag(proto, "Intl.DurationFormat");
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
    let style_opt = get_option(cx, o, UNIT_NAMES[i], styles, None)?;
    let display_opt = get_option(cx, o, DISPLAY_NAMES[i], &["auto", "always"], None)?;
    let numeric = matches!(prev_style, "numeric" | "2-digit");
    let digital = base_style == "digital";
    let style = match style_opt {
        Some(s) => s,
        None if numeric && matches!(i, 5 | 6) => "2-digit",
        None if digital && i < 4 => "short",
        None if digital || numeric => "numeric",
        None => base_style,
    };

    // Numeric subseconds are folded into the preceding unit.
    if i >= 7 && style == "numeric" {
        if display_opt == Some("always") {
            return Err(cx.vm.range_error("Subsecond unit with numeric style cannot have display 'always'"));
        }
        return Ok((style, "auto"));
    }
    if numeric && matches!(i, 5 | 6) && !matches!(style, "numeric" | "2-digit") {
        return Err(cx.vm.range_error("Incompatible duration unit style after numeric/2-digit"));
    }
    if numeric && i >= 7 {
        return Err(cx.vm.range_error("Subsecond unit must be numeric when previous unit is numeric"));
    }
    let always = style_opt.is_some() || (digital && (4..=6).contains(&i));
    Ok((style, display_opt.unwrap_or(if always { "always" } else { "auto" })))
}

pub(super) fn options(cx: &mut JsContext<'_>, args: &[JsValue]) -> JsResult<DurationFormat> {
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

    Ok(DurationFormat {
        locale,
        data_locale,
        numbering_system,
        style,
        unit_styles,
        unit_displays,
        fractional_digits,
    })
}

fn resolved_options(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::DurationFormat(df) = this_data(cx, this, DURATION_FORMAT)? else { unreachable!() };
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
        return crate::builtins::temporal::parse::parse_iso_duration(&s)
            .map_err(|_| cx.vm.range_error("Invalid ISO duration string"));
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("Duration must be an object or ISO duration string"));
    }
    cx.root(v);
    let d = read_duration_fields(cx, v, [0.0; 10], |cx, name, value| {
        let n = cx.to_number(value)?;
        if !n.is_finite() || n.fract() != 0.0 {
            return Err(cx.vm.range_error(&format!("Invalid duration field {name}")));
        }
        Ok(n)
    })?.ok_or_else(|| cx.vm.type_error("Duration object must have at least one duration property"))?;
    if !is_valid_duration(&d) {
        return Err(cx.vm.range_error("Invalid duration values (mixed signs or out of range)"));
    }
    Ok(d)
}

fn is_valid_duration(d: &IsoDuration) -> bool {
    if !d.has_valid_fields() {
        return false;
    }
    // Normalized time must fit within ±2^53 seconds.
    let total_ns = (d.days as i128) * NS_PER_DAY
        + (d.hours as i128) * NS_PER_HOUR
        + (d.minutes as i128) * NS_PER_MIN
        + (d.seconds as i128) * NS_PER_SEC
        + (d.milliseconds as i128) * NS_PER_MS
        + (d.microseconds as i128) * NS_PER_US
        + (d.nanoseconds as i128);
    total_ns.abs() < MAX_TIME_DURATION_NS
}

/// Builds `(type, value, optional_unit)` parts for `DurationFormat`.
fn partition_duration(df: &DurationFormat, d: &IsoDuration) -> Vec<(Part, String, Option<&'static str>)> {
    let values = d.fields();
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
                        dig_parts.push(("literal", super::locales::find(&df.data_locale).number("tsep").unwrap_or(":").into(), None));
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
    let separators = Separators::new(&df.data_locale, "unit", list_style);
    let count = elements.len();
    let mut out = Vec::new();
    for (idx, elem) in elements.into_iter().enumerate() {
        if idx > 0 {
            let next = elem.first().map_or("", |part| part.1.as_str());
            let separator = separators.before(idx, count, next);
            if !separator.is_empty() {
                out.push(("literal", separator.to_string(), None));
            }
        }
        out.extend(elem);
    }
    out
}

fn format_method<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::DurationFormat(df) = this_data(cx, this, DURATION_FORMAT)? else { unreachable!() };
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
    let df = options(cx, args)?;
    let parts = partition_duration(&df, dur);
    let s: String = parts.iter().map(|(_, v, _)| v.as_str()).collect();
    Ok(cx.vm.new_string(&s))
}
