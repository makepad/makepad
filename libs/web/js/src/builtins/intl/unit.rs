//! The `unit` style of `Intl.NumberFormat` and its `formatRange` and
//! `formatRangeToParts` (ECMA-402 §15.5, §6.6).
//!
//! A unit is one of the sanctioned simple units or `A-per-B` of two of
//! them, held as indices into `UNITS`. Its text follows the number: the
//! numerator's name in the plural form the number takes, then the
//! denominator as ` per <name>` or `/<symbol>`.
//!
//! A range formats both ends and shares what they have in common. The unit
//! or currency name is written once, after the end. Sign, currency symbol,
//! percent sign and compact suffix are written once too when both ends have
//! the same ones and they are more than one character together (`USD 1–2`,
//! `3–5 thousand`); a single character is repeated, with the dash spaced
//! (`$3 – $5`, `3% – 5%`). Ends that format alike collapse to `~` and one
//! of them.

use super::number::{format_number, layers, value_digits, NumberFormat};
use super::{record, text_of, this_data, IntlData, Part, NUMBER};
use crate::builtins::{arg, methods};
use crate::error::JsResult;
use crate::value::JsValue;
use crate::vm::{JsContext, Vm};

/// A numerator and, for `A-per-B`, a denominator: indices into `UNITS`.
pub type Unit = (u8, Option<u8>);

/// Identifier; long singular and plural; short singular and plural with
/// their spacing; narrow; and the symbol after `/` in the short and the
/// narrow display where it is not the short singular (CLDR `en`).
type Row = (&'static str, &'static str, &'static str, &'static str, &'static str, &'static str, &'static str, &'static str);
const UNITS: [Row; 45] = [
    ("acre", "acre", "acres", " ac", " ac", "ac", "", ""),
    ("bit", "bit", "bits", " bit", " bit", "bit", "", ""),
    ("byte", "byte", "bytes", " byte", " byte", "B", "", "B"),
    ("celsius", "degree Celsius", "degrees Celsius", "°C", "°C", "°C", "", ""),
    ("centimeter", "centimeter", "centimeters", " cm", " cm", "cm", "", ""),
    ("day", "day", "days", " day", " days", "d", "d", ""),
    ("degree", "degree", "degrees", " deg", " deg", "°", "", "°"),
    ("fahrenheit", "degree Fahrenheit", "degrees Fahrenheit", "°F", "°F", "°", "", "°"),
    ("fluid-ounce", "fluid ounce", "fluid ounces", " fl oz", " fl oz", "fl oz", "", ""),
    ("foot", "foot", "feet", " ft", " ft", "′", "", ""),
    ("gallon", "gallon", "gallons", " gal", " gal", "gal", "gal US", "gal"),
    ("gigabit", "gigabit", "gigabits", " Gb", " Gb", "Gb", "", ""),
    ("gigabyte", "gigabyte", "gigabytes", " GB", " GB", "GB", "", ""),
    ("gram", "gram", "grams", " g", " g", "g", "", ""),
    ("hectare", "hectare", "hectares", " ha", " ha", "ha", "", ""),
    ("hour", "hour", "hours", " hr", " hr", "h", "h", ""),
    ("inch", "inch", "inches", " in", " in", "″", "", ""),
    ("kilobit", "kilobit", "kilobits", " kb", " kb", "kb", "", ""),
    ("kilobyte", "kilobyte", "kilobytes", " kB", " kB", "kB", "", ""),
    ("kilogram", "kilogram", "kilograms", " kg", " kg", "kg", "", ""),
    ("kilometer", "kilometer", "kilometers", " km", " km", "km", "", ""),
    ("liter", "liter", "liters", " L", " L", "L", "", ""),
    ("megabit", "megabit", "megabits", " Mb", " Mb", "Mb", "", ""),
    ("megabyte", "megabyte", "megabytes", " MB", " MB", "MB", "", ""),
    ("meter", "meter", "meters", " m", " m", "m", "", ""),
    ("microsecond", "microsecond", "microseconds", " μs", " μs", "μs", "", ""),
    ("mile", "mile", "miles", " mi", " mi", "mi", "", ""),
    ("mile-scandinavian", "mile-scandinavian", "miles-scandinavian", " smi", " smi", "smi", "", ""),
    ("milliliter", "milliliter", "milliliters", " mL", " mL", "mL", "", ""),
    ("millimeter", "millimeter", "millimeters", " mm", " mm", "mm", "", ""),
    ("millisecond", "millisecond", "milliseconds", " ms", " ms", "ms", "", ""),
    ("minute", "minute", "minutes", " min", " min", "m", "", ""),
    ("month", "month", "months", " mth", " mths", "m", "m", ""),
    ("nanosecond", "nanosecond", "nanoseconds", " ns", " ns", "ns", "", ""),
    ("ounce", "ounce", "ounces", " oz", " oz", "oz", "", ""),
    ("percent", "percent", "percent", "%", "%", "%", "", ""),
    ("petabyte", "petabyte", "petabytes", " PB", " PB", "PB", "", ""),
    ("pound", "pound", "pounds", " lb", " lb", "#", "", ""),
    ("second", "second", "seconds", " sec", " sec", "s", "s", ""),
    ("stone", "stone", "stones", " st", " st", "st", "", ""),
    ("terabit", "terabit", "terabits", " Tb", " Tb", "Tb", "", ""),
    ("terabyte", "terabyte", "terabytes", " TB", " TB", "TB", "", ""),
    ("week", "week", "weeks", " wk", " wks", "w", "w", ""),
    ("yard", "yard", "yards", " yd", " yd", "yd", "", ""),
    ("year", "year", "years", " yr", " yrs", "y", "y", ""),
];

/// `IsWellFormedUnitIdentifier`, giving the unit.
pub(super) fn parse(identifier: &str) -> Option<Unit> {
    let find = |id: &str| UNITS.iter().position(|row| row.0 == id).map(|at| at as u8);
    match identifier.split_once("-per-") {
        Some((numerator, denominator)) => Some((find(numerator)?, Some(find(denominator)?))),
        None => Some((find(identifier)?, None)),
    }
}

pub(super) fn identifier(unit: Unit) -> String {
    let numerator = UNITS[unit.0 as usize].0;
    match unit.1 {
        Some(denominator) => format!("{numerator}-per-{}", UNITS[denominator as usize].0),
        None => numerator.into(),
    }
}

/// What follows a number of `unit`, with the space before it if it takes
/// one. `one` picks the singular.
pub(super) fn suffix(unit: Unit, display: &str, one: bool) -> String {
    let row = UNITS[unit.0 as usize];
    let own = match display {
        "long" => format!(" {}", if one { row.1 } else { row.2 }),
        "narrow" => row.5.into(),
        _ => String::from(if one { row.3 } else { row.4 }),
    };
    let Some(per) = unit.1.map(|at| UNITS[at as usize]) else { return own };
    let joined = match (row.0, per.0) {
        ("mile", "hour") => "mph",
        ("mile", "gallon") => "mpg",
        _ => "",
    };
    match display {
        "long" => format!("{own} per {}", per.1),
        "short" if !joined.is_empty() => format!(" {joined}"),
        _ if !joined.is_empty() => joined.into(),
        "narrow" if !per.7.is_empty() => format!("{own}/{}", per.7),
        _ if !per.6.is_empty() => format!("{own}/{}", per.6),
        _ => format!("{own}/{}", per.3.trim_start()),
    }
}

/// The parts of the range from `x` to `y`, each with its source. An end is
/// its digits and whether it is negative, as `format_number` takes them.
fn range_parts(nf: &NumberFormat, x: (&str, bool), y: (&str, bool)) -> Vec<(Part, String, &'static str)> {
    let mut out = Vec::new();
    let mut put = |parts: Vec<(Part, String)>, source| out.extend(parts.into_iter().map(|(kind, text)| (kind, text, source)));
    let alone = format_number(nf, x.0, x.1);
    if text_of(&alone) == text_of(&format_number(nf, y.0, y.1)) {
        put(vec![("approximatelySign", "~".into())], "shared");
        put(alone, "shared");
        return out;
    }
    let (a, b) = (layers(nf, x.0, x.1, true), layers(nf, y.0, y.1, true));
    let affixes: usize = a.prefix.iter().chain(&a.suffix).map(|part| part.1.chars().count()).sum();
    let shared = a.prefix == b.prefix && a.suffix == b.suffix && affixes > 1;
    // An affix written at both ends, or an exponent, sets the dash apart.
    let spaced = (!shared && affixes > 0) || a.exponent;
    let dash = vec![("literal", String::from(if spaced { " \u{2013} " } else { "\u{2013}" }))];
    if shared {
        put(a.prefix, "shared");
        put(a.number, "startRange");
        put(dash, "shared");
        put(b.number, "endRange");
        put(b.suffix, "shared");
    } else {
        put(a.prefix, "startRange");
        put(a.number, "startRange");
        put(a.suffix, "startRange");
        put(dash, "shared");
        put(b.prefix, "endRange");
        put(b.number, "endRange");
        put(b.suffix, "endRange");
    }
    put(b.outer, "shared");
    out
}

/// `formatRange(start, end)` and `formatRangeToParts(start, end)`.
fn format_range<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::Number(nf)) = this_data(cx, this, NUMBER)? else { unreachable!() };
    let (start, end) = (arg(args, 0), arg(args, 1));
    if start.is_undefined() || end.is_undefined() {
        return Err(cx.vm.type_error("A range needs a start and an end"));
    }
    let (x, x_negative) = value_digits(cx, start)?;
    let (y, y_negative) = value_digits(cx, end)?;
    if x == "NaN" || y == "NaN" {
        return Err(cx.vm.range_error("A range cannot start or end at NaN"));
    }
    let parts = range_parts(&nf, (&x, x_negative), (&y, y_negative));
    if !PARTS {
        let text: String = parts.iter().map(|part| part.1.as_str()).collect();
        return Ok(cx.vm.new_string(&text));
    }
    let list = cx.vm.new_array(Vec::new());
    cx.root(JsValue::from_obj(list));
    for (kind, text, source) in parts {
        let props = [("type", cx.vm.new_string(kind)), ("value", cx.vm.new_string(&text)), ("source", cx.vm.new_string(source))];
        let part = record(cx.vm, &props);
        cx.push_literal_item(list, part)?;
    }
    Ok(JsValue::from_obj(list))
}

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.intl_protos[NUMBER];
    methods(vm, proto, &[("formatRange", 2, format_range::<false>), ("formatRangeToParts", 2, format_range::<true>)]);
}
