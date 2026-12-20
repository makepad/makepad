//! The `unit` style of `Intl.NumberFormat` and its `formatRange` / `formatRangeToParts`
//! (ECMA-402 §15.5, §6.6).

use super::data::SUPPORTED_UNITS;
use super::locales::{form, Locale};
use super::number::{format_approximately, format_math_val, layers, NumberFormat};
use super::number_dec::{to_intl_math_value, MathVal};
use super::{text_of, IntlData, Part, NUMBER};
use crate::builtins::{arg, methods};
use crate::error::JsResult;
use crate::value::JsValue;
use crate::vm::{JsContext, Vm};

pub type Unit = (u8, Option<u8>);

pub(crate) fn parse(identifier: &str) -> Option<Unit> {
    let find = |id: &str| SUPPORTED_UNITS.binary_search(&id).ok().map(|at| at as u8);
    match identifier.split_once("-per-") {
        Some((numerator, denominator)) => Some((find(numerator)?, Some(find(denominator)?))),
        None => Some((find(identifier)?, None)),
    }
}

pub(crate) fn identifier(unit: Unit) -> String {
    let numerator = SUPPORTED_UNITS[unit.0 as usize];
    match unit.1 {
        Some(denominator) => format!("{numerator}-per-{}", SUPPORTED_UNITS[denominator as usize]),
        None => numerator.into(),
    }
}

/// The pattern of `unit` in a width for the `index`-th plural category, with `#` for the number.
pub(crate) fn pattern(tables: &'static Locale, unit: Unit, display: &str, index: usize) -> String {
    let width = match display {
        "long" => "l",
        "narrow" => "n",
        _ => "s",
    };
    let row = |key: &str| tables.unit(key);
    // A width the locale has no words for borrows those of the next longer one.
    let name = |at: u8| {
        let id = SUPPORTED_UNITS[at as usize];
        let widths = match width {
            "n" => &["n", "s", "l"][..],
            "s" => &["s", "l"],
            _ => &["l"],
        };
        widths.iter().find_map(|w| row(&format!("{id}.{w}"))).unwrap_or("#")
    };
    let (numerator, Some(per)) = unit else { return form(name(unit.0), index).into() };
    if let Some(own) = row(&format!("{}.{width}", identifier(unit))) {
        return form(own, index).into();
    }
    let counted = form(name(numerator), index);
    let per_id = SUPPORTED_UNITS[per as usize];
    if let Some(own) = row(&format!("/{per_id}.{width}")) {
        return own.replace("{0}", counted);
    }
    let one = usize::from(super::plural::plural_categories(tables.language(), false)[0] == "zero");
    let bare = form(name(per), one).replace('#', "");
    row(&format!("per.{width}")).unwrap_or("{0}/{1}").replace("{0}", counted).replace("{1}", bare.trim())
}

/// The parts of `x` to `y`, each with the end it comes from. The ends write their signs and symbols
/// once when those are the same and more than one character; signs left on the first end set the
/// dash off with spaces.
fn range_parts(nf: &NumberFormat, x: &MathVal, y: &MathVal) -> Vec<(Part, String, &'static str)> {
    let mut out = Vec::new();
    let mut put = |parts: Vec<(Part, String)>, source| {
        out.extend(parts.into_iter().map(|(kind, text)| (kind, text, source)));
    };
    let (mut a, b) = (layers(nf, x), layers(nf, y));
    // Ends that differ in sign are two numbers even where no sign is shown, save for the zeros.
    let zero = |end: &MathVal| matches!(end, MathVal::Finite(value) if value.is_zero());
    if (a.negative == b.negative || zero(x) && zero(y)) && text_of(&format_math_val(nf, x)) == text_of(&format_math_val(nf, y)) {
        put(format_approximately(nf, x), "shared");
        return out;
    }
    let category = super::plural::range_category(nf.tables.language(), a.category, b.category);
    super::number::outer_layer(nf, &mut a, Some(category));
    let affixes: usize = a.prefix.iter().chain(&a.suffix).map(|part| part.1.chars().count()).sum();
    let same = a.prefix == b.prefix && a.suffix == b.suffix;
    let shared = same && affixes > 1;
    let mut dash = String::from(nf.tables.number("rng").unwrap_or("–"));
    if ((!shared && affixes > 0) || a.exponent) && !dash.contains(char::is_whitespace) {
        dash = format!(" {dash} ");
    }
    let dash = vec![("literal", dash)];
    put(a.before, "shared");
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
    put(a.after, "shared");
    out
}

fn format_range<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = super::this_id(cx, this, NUMBER)?;
    let IntlData::Number(nf) = super::intl_data(cx.vm, id).clone() else { unreachable!() };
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
    super::range_result::<PARTS>(cx, parts)
}

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.intl_protos[NUMBER];
    methods(
        vm,
        proto,
        &[("formatRange", 2, format_range::<false>), ("formatRangeToParts", 2, format_range::<true>)],
    );
}
