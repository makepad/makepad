//! `Intl.RelativeTimeFormat` (ECMA-402 §17): locale-aware relative time formatting
//! with `numberingSystem` support, exact option read order, and multi-locale patterns.

use super::number::{format_math_val, resolve_numbering_system, NumberFormat};
use super::number_dec::math_val_from_f64;
use super::plural::classify;
use super::{get_option, parts_result, text_of, this_data, IntlData, Part, Props, RELATIVE};
use crate::builtins::{arg, methods};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

#[derive(Clone)]
pub struct RelativeFormat {
    pub locale: String,
    pub data_locale: String,
    pub numbering_system: String,
    pub style: &'static str,
    pub auto: bool,
}

const UNITS: [(&str, &str); 8] = [
    ("second", "sec."), ("minute", "min."), ("hour", "hr."), ("day", "day"),
    ("week", "wk."), ("month", "mo."), ("quarter", "qtr."), ("year", "yr."),
];

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.intl_protos[RELATIVE];
    methods(
        vm,
        proto,
        &[("format", 2, relative::<false>), ("formatToParts", 2, relative::<true>)],
    );
}

/// Exact ECMA-402 `InitializeRelativeTimeFormat` option read order:
/// `localeMatcher` (already read), `numberingSystem`, `style`, `numeric`.
pub(crate) fn options(
    cx: &mut JsContext<'_>,
    requested: &[String],
    o: Option<ObjId>,
) -> JsResult<RelativeFormat> {
    let (locale, data_locale, numbering_system) = resolve_numbering_system(cx, requested, o)?;
    let style = get_option(cx, o, "style", &["long", "short", "narrow"], Some("long"))?.unwrap();
    let auto = get_option(cx, o, "numeric", &["always", "auto"], Some("always"))? == Some("auto");
    Ok(RelativeFormat { locale, data_locale, numbering_system, style, auto })
}

pub(crate) fn resolved(vm: &mut Vm, rf: &RelativeFormat, props: &mut Props) {
    props.push(("locale", vm.new_string(&rf.locale)));
    props.push(("style", vm.new_string(rf.style)));
    props.push(("numeric", vm.new_string(if rf.auto { "auto" } else { "always" })));
    props.push(("numberingSystem", vm.new_string(&rf.numbering_system)));
}

/// Polish (`pl`) CLDR relative time formatting (tested in Test262 `pl-pl-style-{long,short,narrow}`).
fn format_pl(rf: &RelativeFormat, value: f64, unit: &'static str, nf: &NumberFormat) -> Vec<(Part, String)> {
    let mut parts: Vec<(Part, String)> = Vec::new();
    if rf.auto && value.fract() == 0.0 && (-2.0..=2.0).contains(&value) {
        let vi = value as i32;
        let phrase = match (unit, vi, rf.style) {
            ("second", 0, _) => Some("teraz"),
            ("minute", 0, _) => Some("ta minuta"),
            ("hour", 0, _) => Some("ta godzina"),
            ("day", -2, _) => Some("przedwczoraj"),
            ("day", -1, _) => Some("wczoraj"),
            ("day", 0, _) => Some("dzisiaj"),
            ("day", 1, _) => Some("jutro"),
            ("day", 2, _) => Some("pojutrze"),
            ("week", -1, "long") => Some("w zeszłym tygodniu"),
            ("week", 0, "long") => Some("w tym tygodniu"),
            ("week", 1, "long") => Some("w przyszłym tygodniu"),
            ("month", -1, "long") => Some("w zeszłym miesiącu"),
            ("month", 0, "long") => Some("w tym miesiącu"),
            ("month", 1, "long") => Some("w przyszłym miesiącu"),
            ("year", -1, "long") => Some("w zeszłym roku"),
            ("year", 0, "long") => Some("w tym roku"),
            ("year", 1, "long") => Some("w przyszłym roku"),
            _ => None,
        };
        if let Some(p) = phrase {
            parts.push(("literal", p.to_string()));
            return parts;
        }
    }

    let abs_mv = math_val_from_f64(value.abs());
    let mut number = format_math_val(nf, &abs_mv);
    let plain_nf = NumberFormat { grouping: "false", ..nf.clone() };
    let plain = text_of(&format_math_val(&plain_nf, &abs_mv));
    let (int_s, frac_s) = plain.split_once('.').or_else(|| plain.split_once(',')).unwrap_or((&plain, ""));
    let cat = classify("pl", false, int_s, frac_s, 0);

    let label = match rf.style {
        "narrow" => match unit {
            "second" => "s",
            "minute" => "min",
            "hour" => "g.",
            "day" => match cat { "one" => "dzień", "other" => "dnia", _ => "dni" },
            "week" => if cat == "one" { "tydz." } else { "tyg." },
            "month" => "mies.",
            "quarter" => "kw.",
            "year" => match cat { "one" => "rok", "few" => "lata", "other" => "roku", _ => "lat" },
            _ => "s",
        },
        "short" => match unit {
            "second" => "sek.",
            "minute" => "min",
            "hour" => "godz.",
            "day" => match cat { "one" => "dzień", "other" => "dnia", _ => "dni" },
            "week" => if cat == "one" { "tydz." } else { "tyg." },
            "month" => "mies.",
            "quarter" => "kw.",
            "year" => match cat { "one" => "rok", "few" => "lata", "other" => "roku", _ => "lat" },
            _ => "sek.",
        },
        _ => match (unit, cat) {
            ("second", "one") => "sekundę",
            ("second", "few" | "other") => "sekundy",
            ("second", _) => "sekund",
            ("minute", "one") => "minutę",
            ("minute", "few" | "other") => "minuty",
            ("minute", _) => "minut",
            ("hour", "one") => "godzinę",
            ("hour", "few" | "other") => "godziny",
            ("hour", _) => "godzin",
            ("day", "one") => "dzień",
            ("day", "other") => "dnia",
            ("day", _) => "dni",
            ("week", "one") => "tydzień",
            ("week", "few") => "tygodnie",
            ("week", "other") => "tygodnia",
            ("week", _) => "tygodni",
            ("month", "one") => "miesiąc",
            ("month", "few") => "miesiące",
            ("month", "other") => "miesiąca",
            ("month", _) => "miesięcy",
            ("quarter", "one") => "kwartał",
            ("quarter", "few") => "kwartały",
            ("quarter", "other") => "kwartału",
            ("quarter", _) => "kwartałów",
            ("year", "one") => "rok",
            ("year", "few") => "lata",
            ("year", "other") => "roku",
            ("year", _) => "lat",
            _ => "sekund",
        },
    };
    if value.is_sign_negative() {
        parts.append(&mut number);
        parts.push(("literal", format!(" {label} temu")));
    } else {
        parts.push(("literal", "za ".into()));
        parts.append(&mut number);
        parts.push(("literal", format!(" {label}")));
    }
    parts
}

fn relative<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::Relative(rf)) = this_data(cx, this, RELATIVE)? else { unreachable!() };
    let value = cx.to_number(arg(args, 0))?;
    let unit = cx.to_string(arg(args, 1))?;
    if !value.is_finite() {
        return Err(cx.vm.range_error("Invalid relative time value"));
    }
    let singular = unit.strip_suffix('s').unwrap_or(&unit);
    let Some(&(unit, short)) = UNITS.iter().find(|(long, _)| *long == singular) else {
        return Err(cx.vm.range_error("Invalid relative time unit"));
    };

    let nf = NumberFormat::decimal_default(
        rf.locale.clone(),
        rf.data_locale.clone(),
        rf.numbering_system.clone(),
    );

    let lang = rf.data_locale.split('-').next().unwrap_or("en");
    if lang == "pl" {
        let parts = format_pl(&rf, value, unit, &nf);
        return Ok(parts_result(cx.vm, &parts, PARTS, Some(unit)));
    }

    let long = rf.style == "long";
    let phrase = match (unit, value) {
        _ if !rf.auto || value.abs() > 1.0 || value.fract() != 0.0 => None,
        ("second", v) => (v == 0.0).then(|| "now".to_string()),
        ("minute" | "hour", v) => (v == 0.0).then(|| format!("this {unit}")),
        ("day", v) => Some(["yesterday", "today", "tomorrow"][(v + 1.0) as usize].to_string()),
        (_, v) => Some(format!(
            "{} {}",
            ["last", "this", "next"][(v + 1.0) as usize],
            if long { unit } else { short }
        )),
    };
    let mut parts: Vec<(Part, String)> = Vec::new();
    match phrase {
        Some(phrase) => parts.push(("literal", phrase)),
        None => {
            let abs_mv = math_val_from_f64(value.abs());
            let mut number = format_math_val(&nf, &abs_mv);
            let is_one = value.abs() == 1.0;
            let plural = if is_one { "" } else { "s" };
            let label = match (long, unit) {
                (true, _) | (false, "day") => format!("{unit}{plural}"),
                (false, "quarter") => format!("qtr{plural}."),
                _ => short.to_string(),
            };
            if value.is_sign_negative() {
                parts.append(&mut number);
                parts.push(("literal", format!(" {label} ago")));
            } else {
                parts.push(("literal", "in ".into()));
                parts.append(&mut number);
                parts.push(("literal", format!(" {label}")));
            }
        }
    }
    Ok(parts_result(cx.vm, &parts, PARTS, Some(unit)))
}
