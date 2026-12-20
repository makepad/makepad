//! `Intl.ListFormat` (ECMA-402 §13): locale-aware list formatting (`conjunction`, `disjunction`, `unit`).

use super::locale_tag::resolve_formatter_locale;
use super::locales;
use super::{get_option, record, this_data, IntlData, Props, LIST};
use crate::atom::Atom;
use crate::builtins::{arg, iterator, methods};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::rc::Rc;

#[derive(Clone)]
pub struct ListFormat {
    pub locale: String,
    pub data_locale: String,
    pub kind: &'static str,
    pub style: &'static str,
}

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.intl_protos[LIST];
    methods(
        vm,
        proto,
        &[("format", 1, list::<false>), ("formatToParts", 1, list::<true>)],
    );
}

pub(crate) fn options(
    cx: &mut JsContext<'_>,
    requested: &[String],
    o: Option<ObjId>,
) -> JsResult<ListFormat> {
    let res = resolve_formatter_locale(cx.vm.default_locale, requested, &[]);
    let kind = get_option(cx, o, "type", &["conjunction", "disjunction", "unit"], Some("conjunction"))?.unwrap();
    let style = get_option(cx, o, "style", &["long", "short", "narrow"], Some("long"))?.unwrap();
    Ok(ListFormat { locale: res.locale, data_locale: res.data_locale, kind, style })
}

pub(crate) fn resolved(vm: &mut Vm, lf: &ListFormat, props: &mut Props) {
    props.push(("locale", vm.new_string(&lf.locale)));
    props.push(("type", vm.new_string(lf.kind)));
    props.push(("style", vm.new_string(lf.style)));
}

/// What goes between the items of a list.
pub(crate) struct Separators {
    pair: &'static str,
    last: &'static str,
    middle: &'static str,
    first: &'static str,
    language: &'static str,
}

impl Separators {
    pub(crate) fn new(data_locale: &str, kind: &str, style: &str) -> Self {
        let tables = locales::find(data_locale);
        let kind = match kind {
            "conjunction" => "and",
            "disjunction" => "or",
            _ => "unit",
        };
        let widths = match style {
            "narrow" => &["n", "s", "l"][..],
            "short" => &["s", "l"],
            _ => &["l"],
        };
        let row = widths.iter().find_map(|width| tables.list(&format!("{kind}.{width}"))).unwrap_or(", |, |, ");
        let mut parts = row.split('|');
        let mut next = || parts.next();
        let (pair, last, middle) = (next().unwrap_or(", "), next().unwrap_or(", "), next().unwrap_or(", "));
        Separators { pair, last, middle, first: next().unwrap_or(middle), language: tables.language() }
    }

    /// The text before item `at` of `count`, which reads `next`.
    pub(crate) fn before(&self, at: usize, count: usize, next: &str) -> &'static str {
        let text = match at {
            _ if count == 2 => self.pair,
            _ if at == count - 1 => self.last,
            1 => self.first,
            _ => self.middle,
        };
        match (self.language, text) {
            // Spanish "y" and "o" give way before the same sound.
            ("es", " y ") if sounds_like_i(next) => " e ",
            ("es", " o ") if sounds_like_o(next) => " u ",
            // The Hebrew "and" is a prefix, set off from anything that is not Hebrew.
            ("he", " ו-" | " ו") => if next.starts_with(is_hebrew) { " ו" } else { " ו-" },
            _ => text,
        }
    }
}

fn is_hebrew(c: char) -> bool {
    matches!(c, '\u{591}'..='\u{5f4}' | '\u{fb1d}'..='\u{fb4f}')
}

fn sounds_like_i(word: &str) -> bool {
    let mut letters = word.chars().map(|c| c.to_ascii_lowercase());
    match letters.next() {
        Some('i') => true,
        Some('h') => letters.next() == Some('i') && !matches!(letters.next(), Some('a' | 'e')),
        _ => false,
    }
}

fn sounds_like_o(word: &str) -> bool {
    let mut letters = word.chars().map(|c| c.to_ascii_lowercase());
    match letters.next() {
        Some('o' | '8') => true,
        Some('h') => letters.next() == Some('o'),
        Some('1') => letters.next() == Some('1') && matches!(letters.next(), None | Some(' ')),
        _ => false,
    }
}

fn list<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::List(format) = this_data(cx, this, LIST)? else { unreachable!() };
    let mut items: Vec<(JsValue, Rc<str>)> = Vec::new();
    let source = arg(args, 0);
    if !source.is_undefined() {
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
    let separators = Separators::new(&format.data_locale, format.kind, format.style);
    let count = items.len();
    let separator = |i: usize| separators.before(i, count, &items[i].1);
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
