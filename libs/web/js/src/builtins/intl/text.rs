//! `Intl.PluralRules`, `Intl.RelativeTimeFormat`, `Intl.ListFormat` and
//! `Intl.Collator`, with English rules and patterns.
//!
//! The collator is not CLDR's: letters compare lower-cased by code point and
//! accents are not folded, which ECMA-402 leaves to the implementation.

use super::number::{format_number, NumberFormat};
use super::{get_bool_option, get_option, parts_result, record, text_of, this_data, IntlData, Part, Props};
use super::{COLLATOR, LIST, PLURAL, RELATIVE};
use crate::atom::Atom;
use crate::builtins::number::fixed_digits;
use crate::builtins::{arg, getter, iterator, methods};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::cmp::Ordering;
use std::iter::Peekable;
use std::rc::Rc;

#[derive(Clone, Copy)]
pub struct PluralRules {
    pub ordinal: bool,
    /// The digit options: a number is classified as it would be printed.
    pub digits: NumberFormat,
}

#[derive(Clone, Copy)]
pub struct RelativeFormat {
    pub style: &'static str,
    /// `numeric: "auto"`: "yesterday" for -1 day.
    pub auto: bool,
}

#[derive(Clone, Copy)]
pub struct ListFormat {
    pub kind: &'static str,
    pub style: &'static str,
}

#[derive(Clone, Copy)]
pub struct Collator {
    pub usage: &'static str,
    pub sensitivity: &'static str,
    pub numeric: bool,
    pub case_first: &'static str,
    pub ignore_punctuation: bool,
}

/// The units of a relative time and their short labels.
const UNITS: [(&str, &str); 8] = [
    ("second", "sec."), ("minute", "min."), ("hour", "hr."), ("day", "day"),
    ("week", "wk."), ("month", "mo."), ("quarter", "qtr."), ("year", "yr."),
];

pub(super) fn install(vm: &mut Vm) {
    let protos = vm.realm.intl_protos;
    methods(vm, protos[PLURAL], &[("select", 1, select)]);
    methods(vm, protos[RELATIVE], &[("format", 2, relative::<false>), ("formatToParts", 2, relative::<true>)]);
    methods(vm, protos[LIST], &[("format", 1, list::<false>), ("formatToParts", 1, list::<true>)]);
    let key = vm.atoms.intern("compare");
    vm.realm.intl_bound[1] = vm.new_native_fn("", 2, compare, false);
    getter(vm, protos[COLLATOR], key, "get compare", |cx, this, _| super::bound_getter(cx, this, COLLATOR, 2));
}

pub(super) fn plural_options(cx: &mut JsContext<'_>, o: Option<ObjId>) -> JsResult<PluralRules> {
    let ordinal = get_option(cx, o, "type", &["cardinal", "ordinal"], None)? == Some("ordinal");
    let mut digits = NumberFormat { grouping: "false", sign_display: "never", ..NumberFormat::DECIMAL };
    digits.set_digits(cx, o, 0, 3)?;
    Ok(PluralRules { ordinal, digits })
}

pub(super) fn relative_options(cx: &mut JsContext<'_>, o: Option<ObjId>) -> JsResult<RelativeFormat> {
    let style = get_option(cx, o, "style", &["long", "short", "narrow"], None)?.unwrap_or("long");
    let auto = get_option(cx, o, "numeric", &["always", "auto"], None)? == Some("auto");
    Ok(RelativeFormat { style, auto })
}

pub(super) fn list_options(cx: &mut JsContext<'_>, o: Option<ObjId>) -> JsResult<ListFormat> {
    let kind = get_option(cx, o, "type", &["conjunction", "disjunction", "unit"], None)?.unwrap_or("conjunction");
    let style = get_option(cx, o, "style", &["long", "short", "narrow"], None)?.unwrap_or("long");
    Ok(ListFormat { kind, style })
}

pub(super) fn collator_options(cx: &mut JsContext<'_>, o: Option<ObjId>) -> JsResult<Collator> {
    let usage = get_option(cx, o, "usage", &["sort", "search"], None)?.unwrap_or("sort");
    let numeric = get_bool_option(cx, o, "numeric")?;
    let case_first = get_option(cx, o, "caseFirst", &["upper", "lower", "false"], None)?.unwrap_or("false");
    let sensitivities = ["base", "accent", "case", "variant"];
    let sensitivity = get_option(cx, o, "sensitivity", &sensitivities, None)?.unwrap_or("variant");
    let ignore_punctuation = get_bool_option(cx, o, "ignorePunctuation")?;
    Ok(Collator { usage, sensitivity, numeric, case_first, ignore_punctuation })
}

/// What `resolvedOptions` reports after `locale` for the kinds of this file.
pub(super) fn resolved(vm: &mut Vm, data: &IntlData, props: &mut Props) {
    match data {
        IntlData::Plural(rules) => {
            props.push(("type", vm.new_string(if rules.ordinal { "ordinal" } else { "cardinal" })));
            rules.digits.resolved(vm, props, false);
            let categories: &[&str] = if rules.ordinal { &["one", "two", "few", "other"] } else { &["one", "other"] };
            let categories = categories.iter().map(|c| vm.new_string(c)).collect();
            props.push(("pluralCategories", JsValue::from_obj(vm.new_array(categories))));
        }
        IntlData::Relative(format) => {
            props.push(("style", vm.new_string(format.style)));
            props.push(("numeric", vm.new_string(if format.auto { "auto" } else { "always" })));
            props.push(("numberingSystem", vm.new_string("latn")));
        }
        IntlData::List(format) => {
            props.push(("type", vm.new_string(format.kind)));
            props.push(("style", vm.new_string(format.style)));
        }
        IntlData::Collator(collator) => {
            props.push(("usage", vm.new_string(collator.usage)));
            props.push(("sensitivity", vm.new_string(collator.sensitivity)));
            props.push(("ignorePunctuation", JsValue::from_bool(collator.ignore_punctuation)));
            props.push(("collation", vm.new_string("default")));
            props.push(("numeric", JsValue::from_bool(collator.numeric)));
            props.push(("caseFirst", vm.new_string(collator.case_first)));
        }
        IntlData::Number(_) => {}
    }
}

/// The English plural category of `n`, classified by its printed digits.
fn plural_category(rules: &PluralRules, n: f64) -> &'static str {
    if !n.is_finite() {
        return "other";
    }
    let text = text_of(&format_number(&rules.digits, &fixed_digits(n), false));
    let (int, frac) = text.split_once('.').unwrap_or((&text, ""));
    let int = int.trim_start_matches('0').as_bytes();
    if !rules.ordinal {
        // "1" is one; "1.0" shows a fraction digit and is other.
        return if int == b"1" && frac.is_empty() { "one" } else { "other" };
    }
    let teens = int.len() >= 2 && int[int.len() - 2] == b'1';
    match int.last() {
        _ if teens || frac.bytes().any(|b| b != b'0') => "other",
        Some(b'1') => "one",
        Some(b'2') => "two",
        Some(b'3') => "few",
        _ => "other",
    }
}

fn select(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::Plural(rules)) = this_data(cx, this, PLURAL)? else { unreachable!() };
    let n = cx.to_number(arg(args, 0))?;
    Ok(cx.vm.new_string(plural_category(&rules, n)))
}

/// `format(value, unit)` and `formatToParts(value, unit)` of a relative time.
fn relative<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::Relative(format)) = this_data(cx, this, RELATIVE)? else { unreachable!() };
    let value = cx.to_number(arg(args, 0))?;
    let unit = cx.to_string(arg(args, 1))?;
    if !value.is_finite() {
        return Err(cx.vm.range_error("Invalid relative time value"));
    }
    let singular = unit.strip_suffix('s').unwrap_or(&unit);
    let Some(&(unit, short)) = UNITS.iter().find(|(long, _)| *long == singular) else {
        return Err(cx.vm.range_error("Invalid relative time unit"));
    };
    let long = format.style == "long";
    // `numeric: "auto"` has a phrase for -1, 0 and 1 of most units.
    let phrase = match (unit, value) {
        _ if !format.auto || value.abs() > 1.0 || value.fract() != 0.0 => None,
        ("second", v) => (v == 0.0).then(|| "now".to_string()),
        ("minute" | "hour", v) => (v == 0.0).then(|| format!("this {unit}")),
        ("day", v) => Some(["yesterday", "today", "tomorrow"][(v + 1.0) as usize].to_string()),
        (_, v) => Some(format!("{} {}", ["last", "this", "next"][(v + 1.0) as usize], if long { unit } else { short })),
    };
    let mut parts: Vec<(Part, String)> = Vec::new();
    match phrase {
        Some(phrase) => parts.push(("literal", phrase)),
        None => {
            let mut number = format_number(&NumberFormat::DECIMAL, &fixed_digits(value), false);
            let plural = if text_of(&number) == "1" { "" } else { "s" };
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

/// `format(list)` and `formatToParts(list)`: `list` is an iterable of strings.
/// The elements stay the strings the iterable gave: `format` checks the
/// length of the whole result before it joins them, and `formatToParts`
/// hands each element's own value back.
fn list<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::List(format)) = this_data(cx, this, LIST)? else { unreachable!() };
    let mut items: Vec<(JsValue, Rc<str>)> = Vec::new();
    let source = arg(args, 0);
    if !source.is_undefined() {
        // Roots the elements while the iterable's script runs.
        let keep = cx.vm.new_array(Vec::new());
        cx.root(JsValue::from_obj(keep));
        let method = cx.get_v(source, Atom::SYM_ITERATOR)?;
        iterator::consume(cx, source, method, |cx, item, _| {
            if !item.is_string() {
                return Err(cx.vm.type_error("A list element must be a string"));
            }
            cx.vm.push_literal_item(keep, item)?;
            items.push((item, cx.to_string(item)?));
            Ok(())
        })?;
    }
    // The separator of a pair, the one before the last element, and the rest.
    let (pair, last, middle) = match (format.kind, format.style) {
        ("conjunction", "long") => (" and ", ", and ", ", "),
        ("conjunction", "short") => (" & ", ", & ", ", "),
        ("disjunction", _) => (" or ", ", or ", ", "),
        ("unit", "narrow") => (" ", " ", " "),
        _ => (", ", ", ", ", "),
    };
    let count = items.len();
    let separator = |i: usize| if count == 2 { pair } else if i == count - 1 { last } else { middle };
    if !PARTS {
        let total = items.iter().fold(0usize, |sum, (_, text)| sum.saturating_add(text.len()));
        let total = (1..count).fold(total, |sum, i| sum.saturating_add(separator(i).len()));
        cx.vm.check_string_len(total)?;
        let mut out = String::with_capacity(total);
        for (i, (_, text)) in items.iter().enumerate() {
            if i > 0 {
                out.push_str(separator(i));
            }
            out.push_str(text);
        }
        return Ok(cx.vm.new_string(&out));
    }
    let (literal, element) = (cx.vm.new_string("literal"), cx.vm.new_string("element"));
    let mut parts = Vec::with_capacity(count.saturating_mul(2).min(1 << 16));
    for (i, &(value, _)) in items.iter().enumerate() {
        cx.vm.tick()?;
        if i > 0 {
            let text = cx.vm.new_string(separator(i));
            parts.push(record(cx.vm, &[("type", literal), ("value", text)]));
        }
        parts.push(record(cx.vm, &[("type", element), ("value", value)]));
    }
    Ok(JsValue::from_obj(cx.vm.new_array(parts)))
}

/// Compares the runs of ASCII digits at the front of `x` and `y` by value,
/// consuming exactly the digits: what follows them stays in the caller's
/// own peekables.
fn digit_runs<I, J>(x: &mut Peekable<I>, y: &mut Peekable<J>) -> Ordering
where
    I: Iterator<Item = char>,
    J: Iterator<Item = char>,
{
    while x.next_if_eq(&'0').is_some() {}
    while y.next_if_eq(&'0').is_some() {}
    let mut order = Ordering::Equal;
    loop {
        match (x.next_if(char::is_ascii_digit), y.next_if(char::is_ascii_digit)) {
            (Some(p), Some(q)) => order = order.then(p.cmp(&q)),
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return order,
        }
    }
}

impl Collator {
    /// The collator of `new Intl.Collator()`.
    pub(in crate::builtins) const DEFAULT: Collator =
        Collator { usage: "sort", sensitivity: "variant", numeric: false, case_first: "false", ignore_punctuation: false };

    /// Orders `a` and `b` without allocating. The primary key is the
    /// lower-cased code points, with digit runs by value when `numeric`;
    /// for the `case` and `variant` sensitivities the first case difference
    /// then decides, lower case first unless `caseFirst` is `"upper"`.
    pub(in crate::builtins) fn compare(&self, a: &str, b: &str) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        // Canonically equivalent strings are equal: both compare in NFC,
        // which text below U+0300 is in already.
        let nfc = |s: &str| crate::builtins::normalize::normalized(s, false, true);
        let (composed_a, composed_b) = (nfc(a), nfc(b));
        let (a, b) = (composed_a.as_deref().unwrap_or(a), composed_b.as_deref().unwrap_or(b));
        let kept = |c: &char| !(self.ignore_punctuation && (c.is_ascii_punctuation() || c.is_whitespace()));
        let fold = |c: char| c.to_lowercase().next().unwrap_or(c);
        let (mut x, mut y) = (a.chars().filter(kept).peekable(), b.chars().filter(kept).peekable());
        loop {
            let order = match (x.peek().copied(), y.peek().copied()) {
                (None, None) => break,
                (None, Some(_)) => Ordering::Less,
                (Some(_), None) => Ordering::Greater,
                (Some(p), Some(q)) if self.numeric && p.is_ascii_digit() && q.is_ascii_digit() => {
                    digit_runs(&mut x, &mut y)
                }
                (Some(p), Some(q)) => {
                    x.next();
                    y.next();
                    fold(p).cmp(&fold(q))
                }
            };
            if order != Ordering::Equal {
                return order;
            }
        }
        if matches!(self.sensitivity, "base" | "accent") {
            return Ordering::Equal;
        }
        // Digit runs of one value are equal however they are padded.
        let kept = |c: &char| kept(c) && !(self.numeric && c.is_ascii_digit());
        let differ = a.chars().filter(kept).zip(b.chars().filter(kept)).find(|(p, q)| p != q);
        let order = match differ {
            Some((p, q)) if p.is_lowercase() != q.is_lowercase() => q.is_lowercase().cmp(&p.is_lowercase()),
            Some((p, q)) => p.cmp(&q),
            None => Ordering::Equal,
        };
        if self.case_first == "upper" { order.reverse() } else { order }
    }
}

/// The collator `String.prototype.localeCompare(that, ...args)` describes,
/// with no collator object made.
pub(in crate::builtins) fn collator_for(cx: &mut JsContext<'_>, args: &[JsValue]) -> JsResult<Collator> {
    let o = super::setup(cx, args, false)?;
    collator_options(cx, o)
}

/// The bound `compare(x, y)`.
fn compare(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::Collator(collator)) = this_data(cx, this, COLLATOR)? else { unreachable!() };
    let x = cx.to_string(arg(args, 0))?;
    let y = cx.to_string(arg(args, 1))?;
    Ok(JsValue::from_i32(collator.compare(&x, &y) as i32))
}
