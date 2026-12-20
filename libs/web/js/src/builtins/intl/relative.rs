//! `Intl.RelativeTimeFormat` (ECMA-402 §17): locale-aware relative time formatting
//! with `numberingSystem` support and exact option read order.

use super::locales::form;
use super::number::{layers, resolve_numbering_system, NumberFormat};
use super::number_dec::math_val_from_f64;
use super::plural::category_index;
use super::{get_option, parts_result, this_data, IntlData, Part, Props, RELATIVE};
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

const UNITS: [&str; 8] = ["second", "minute", "hour", "day", "week", "month", "quarter", "year"];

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

/// The parts of `value` `unit`s from now. The pattern or phrase of a width the locale has no words
/// for is that of the next longer one.
pub(crate) fn relative_parts(rf: &RelativeFormat, value: f64, unit: &str) -> Vec<(Part, String)> {
    let mut nf = NumberFormat::decimal_default(rf.locale.clone(), rf.data_locale.clone(), rf.numbering_system.clone());
    nf.rounding_mode = "halfEven";
    let row = |kind: char| {
        let widths = match rf.style {
            "narrow" => &["n", "s", "l"][..],
            "short" => &["s", "l"],
            _ => &["l"],
        };
        widths.iter().find_map(|width| nf.tables.relative_time(&format!("{unit}.{width}{kind}"))).unwrap_or("")
    };
    // A value within half a hundredth of a whole one counts as that one.
    let near = (value * 100.0).round() / 100.0;
    if rf.auto && near.fract() == 0.0 && near.abs() <= 3.0 {
        let phrase = row('=').split('|').find_map(|entry| {
            let (n, text) = entry.split_once(':')?;
            (n.parse() == Ok(near as i32)).then_some(text)
        });
        if let Some(phrase) = phrase {
            return vec![("literal", phrase.into())];
        }
    }
    let number = layers(&nf, &math_val_from_f64(value.abs()));
    let pattern = form(
        row(if value.is_sign_negative() { '-' } else { '+' }),
        category_index(nf.tables.language(), number.category),
    );
    let Some((before, after)) = pattern.split_once('#') else {
        // The words for one and two can stand for the number.
        return vec![("literal", pattern.into())];
    };
    let mut parts = Vec::new();
    if !before.is_empty() {
        parts.push(("literal", before.into()));
    }
    parts.extend(number.number);
    if !after.is_empty() {
        parts.push(("literal", after.into()));
    }
    parts
}

fn relative<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::Relative(rf) = this_data(cx, this, RELATIVE)? else { unreachable!() };
    let value = cx.to_number(arg(args, 0))?;
    let unit = cx.to_string(arg(args, 1))?;
    if !value.is_finite() {
        return Err(cx.vm.range_error("Invalid relative time value"));
    }
    let singular = unit.strip_suffix('s').unwrap_or(&unit);
    let Some(&unit) = UNITS.iter().find(|name| **name == singular) else {
        return Err(cx.vm.range_error("Invalid relative time unit"));
    };
    let parts = relative_parts(&rf, value, unit);
    Ok(parts_result(cx.vm, &parts, PARTS, Some(unit)))
}
