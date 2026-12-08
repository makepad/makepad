//! `Intl.ListFormat` (ECMA-402 §13): locale-aware list formatting (`conjunction`, `disjunction`, `unit`).

use super::locale_tag::resolve_locale;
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
    let res = resolve_locale(requested, &[]);
    let kind = get_option(cx, o, "type", &["conjunction", "disjunction", "unit"], Some("conjunction"))?.unwrap();
    let style = get_option(cx, o, "style", &["long", "short", "narrow"], Some("long"))?.unwrap();
    Ok(ListFormat { locale: res.locale, data_locale: res.data_locale, kind, style })
}

pub(crate) fn resolved(vm: &mut Vm, lf: &ListFormat, props: &mut Props) {
    props.push(("locale", vm.new_string(&lf.locale)));
    props.push(("type", vm.new_string(lf.kind)));
    props.push(("style", vm.new_string(lf.style)));
}

/// Returns `(pair_sep, last_sep, middle_sep)` for the locale, type, and style.
pub(crate) fn list_separators(lang: &str, kind: &str, style: &str) -> (&'static str, &'static str, &'static str) {
    match (lang, kind, style) {
        ("es", "conjunction", "long" | "short") => (" y ", " y ", ", "),
        ("es", "unit", "long") => (" y ", " y ", ", "),
        ("es", "unit", "short") => (" y ", ", ", ", "),
        ("es", "disjunction", _) => (" o ", " o ", ", "),
        ("es", "unit", "narrow") => (" ", " ", " "),
        ("de", "conjunction", "long") => (" und ", " und ", ", "),
        ("de", "conjunction", "short") => (" und ", " und ", ", "),
        ("de", "disjunction", _) => (" oder ", " oder ", ", "),
        ("fr", "conjunction", "long") => (" et ", " et ", ", "),
        ("fr", "disjunction", _) => (" ou ", " ou ", ", "),
        ("ja" | "zh", "conjunction", _) => ("、", "、", "、"),
        ("ja", "disjunction", _) => ("または", "または", "、"),
        ("zh", "disjunction", _) => ("或", "或", "、"),
        (_, "conjunction", "long") => (" and ", ", and ", ", "),
        (_, "conjunction", "short") => (" & ", ", & ", ", "),
        (_, "disjunction", _) => (" or ", ", or ", ", "),
        (_, "unit", "narrow") => (" ", " ", " "),
        _ => (", ", ", ", ", "),
    }
}

fn list<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::List(format)) = this_data(cx, this, LIST)? else { unreachable!() };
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
    let lang = format.data_locale.split('-').next().unwrap_or("en");
    let (pair, last, middle) = list_separators(lang, format.kind, format.style);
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
