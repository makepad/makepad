//! The `unit` style of `Intl.NumberFormat` and its `formatRange` / `formatRangeToParts`
//! (ECMA-402 §15.5, §6.6).

use super::number::{format_math_val, layers, NumberFormat};
use super::number_dec::{to_intl_math_value, MathVal};
use super::{record, text_of, this_data, IntlData, Part, NUMBER};
use crate::builtins::{arg, methods};
use crate::error::JsResult;
use crate::value::JsValue;
use crate::vm::{JsContext, Vm};

pub type Unit = (u8, Option<u8>);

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

pub(crate) fn parse(identifier: &str) -> Option<Unit> {
    let find = |id: &str| UNITS.iter().position(|row| row.0 == id).map(|at| at as u8);
    match identifier.split_once("-per-") {
        Some((numerator, denominator)) => Some((find(numerator)?, Some(find(denominator)?))),
        None => Some((find(identifier)?, None)),
    }
}

pub(crate) fn identifier(unit: Unit) -> String {
    let numerator = UNITS[unit.0 as usize].0;
    match unit.1 {
        Some(denominator) => format!("{numerator}-per-{}", UNITS[denominator as usize].0),
        None => numerator.into(),
    }
}

pub(crate) fn affixes_for_locale(unit: Unit, display: &str, one: bool, lang: &str, region: &str) -> (String, String) {
    let row = UNITS[unit.0 as usize];
    let per_opt = unit.1.map(|at| UNITS[at as usize]);
    if let (Some(_), "kilometer", "hour") = (per_opt, row.0, per_opt.map_or("", |p| p.0)) {
        match (lang, region, display) {
            ("de", _, "long") => return (String::new(), " Kilometer pro Stunde".into()),
            ("de", _, _) => return (String::new(), " km/h".into()),
            ("ja", _, "long") => return ("時速".into(), "キロメートル".into()),
            ("ja", _, _) => return (String::new(), " km/h".into()),
            ("ko", _, "long") => return ("시속 ".into(), "킬로미터".into()),
            ("ko", _, _) => return (String::new(), "km/h".into()),
            ("zh", "TW" | "HK", "long") => return ("每小時".into(), " 公里".into()),
            ("zh", "TW" | "HK", "short") => return (String::new(), " 公里/小時".into()),
            ("zh", "TW" | "HK", _) => return (String::new(), "公里/小時".into()),
            _ => {}
        }
    }
    let own = match display {
        "long" => format!(" {}", if one { row.1 } else { row.2 }),
        "narrow" => row.5.into(),
        _ => String::from(if one { row.3 } else { row.4 }),
    };
    let Some(per) = per_opt else { return (String::new(), own) };
    let joined = match (row.0, per.0) {
        ("mile", "hour") => "mph",
        ("mile", "gallon") => "mpg",
        _ => "",
    };
    let suf = match display {
        "long" => format!("{own} per {}", per.1),
        "short" if !joined.is_empty() => format!(" {joined}"),
        _ if !joined.is_empty() => joined.into(),
        "narrow" if !per.7.is_empty() => format!("{own}/{}", per.7),
        _ if !per.6.is_empty() => format!("{own}/{}", per.6),
        _ => format!("{own}/{}", per.3.trim_start()),
    };
    (String::new(), suf)
}

fn range_parts(nf: &NumberFormat, x: &MathVal, y: &MathVal) -> Vec<(Part, String, &'static str)> {
    let mut out = Vec::new();
    let mut put = |parts: Vec<(Part, String)>, source| {
        out.extend(parts.into_iter().map(|(kind, text)| (kind, text, source)));
    };
    let alone = format_math_val(nf, x);
    if text_of(&alone) == text_of(&format_math_val(nf, y)) {
        put(vec![("approximatelySign", "~".into())], "shared");
        put(alone, "shared");
        return out;
    }
    let (a, b) = (layers(nf, x, true), layers(nf, y, true));
    let lang = nf.data_locale.split('-').next().unwrap_or("en");
    let affixes: usize = a.prefix.iter().chain(&a.suffix).map(|part| part.1.chars().count()).sum();
    // Postfix currency locales (like `pt-PT`: `"3 - 5\u{a0}€"`) share postfix currency!
    let postfix_shared = a.prefix == b.prefix && a.suffix == b.suffix && !a.suffix.is_empty() && a.prefix.is_empty() && nf.style == "currency";
    let shared = postfix_shared || (a.prefix == b.prefix && a.suffix == b.suffix && affixes > 1);
    let spaced = (!shared && affixes > 0) || a.exponent || lang == "pt";
    let dash_str = if lang == "pt" {
        " - "
    } else if spaced {
        " \u{2013} "
    } else {
        "\u{2013}"
    };
    let dash = vec![("literal", String::from(dash_str))];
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

fn format_range<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::Number(nf)) = this_data(cx, this, NUMBER)? else { unreachable!() };
    let (start, end) = (arg(args, 0), arg(args, 1));
    if start.is_undefined() || end.is_undefined() {
        return Err(cx.vm.type_error("A range needs a start and an end"));
    }
    let x = to_intl_math_value(cx, start)?;
    let y = to_intl_math_value(cx, end)?;
    if matches!(x, MathVal::NaN) || matches!(y, MathVal::NaN) {
        return Err(cx.vm.range_error("A range cannot start or end at NaN"));
    }
    let parts = range_parts(&nf, &x, &y);
    if !PARTS {
        let text: String = parts.iter().map(|part| part.1.as_str()).collect();
        return Ok(cx.vm.new_string(&text));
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

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.intl_protos[NUMBER];
    methods(
        vm,
        proto,
        &[("formatRange", 2, format_range::<false>), ("formatRangeToParts", 2, format_range::<true>)],
    );
}
