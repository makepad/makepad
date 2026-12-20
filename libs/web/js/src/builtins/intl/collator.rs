//! `Intl.Collator` (ECMA-402 §11): its options and the `-u-co-`, `-u-kn-` and `-u-kf-` extensions. The
//! comparison itself is in `collation`.

use super::collation::{defaults, Options, Order};
use super::locale_tag::{match_requested, resolve_keyword};
use super::{get_option, option_value, this_data, IntlData, Props, COLLATOR};
use crate::builtins::{arg, getter};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::cmp::Ordering;

#[derive(Clone)]
pub struct Collator {
    pub locale: String,
    pub data_locale: String,
    pub usage: &'static str,
    pub sensitivity: &'static str,
    pub ignore_punctuation: bool,
    pub collation: String,
    pub numeric: bool,
    pub case_first: &'static str,
    order: Order,
}

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.intl_protos[COLLATOR];
    let key = vm.atoms.intern("compare");
    vm.realm.intl_bound[1] = vm.new_native_fn("", 2, compare, false);
    getter(vm, proto, key, "get compare", |cx, this, _| super::bound_getter(cx, this, COLLATOR, 2));
}

/// Whether a locale has `collation`. `standard` and `search` are no values of the option (ECMA-402 §11.2.3).
fn supports_collation(data_locale: &str, collation: &str) -> bool {
    let languages: &[&str] = match collation {
        "emoji" | "eor" => return true,
        "compat" => &["ar"],
        "dict" => &["si"],
        "phonebk" => &["de"],
        "phonetic" => &["ln"],
        "pinyin" | "stroke" | "zhuyin" => &["zh"],
        "searchjl" => &["ko"],
        "trad" => &["bn", "es", "fi", "kn", "sv", "vi"],
        "unihan" => &["ja", "ko", "zh"],
        _ => &[],
    };
    languages.contains(&language(data_locale))
}

fn language(locale: &str) -> &str {
    locale.split('-').next().unwrap_or(locale)
}

/// The locale a collator reports: the language alone unless the region or script has an order of its own.
fn collation_locale(locale: &str) -> &str {
    match locale {
        "ar-SA" | "bs-Cyrl" | "de-AT" | "en-US" | "fa-AF" | "fr-CA" | "he-IL" | "id-ID" | "kk-Arab" | "nb-NO"
        | "pa-Guru" | "pa-Guru-IN" | "pa-IN" => locale,
        "bs-Cyrl-BA" | "kk-Arab-CN" | "sr-Cyrl-XK" | "sr-Latn-ME" | "sr-Latn-XK" | "sr-XK" | "zh-Hans-HK" | "zh-Hans-MO"
        | "zh-Hans-MY" | "zh-Hant-MY" | "zh-MY" => locale.rsplit_once('-').map_or(locale, |(parent, _)| parent),
        _ if matches!(language(locale), "sr" | "zh") => locale,
        _ => language(locale),
    }
}

/// ECMA-402 §11.1.1 `InitializeCollator` with exact option read order:
/// `usage`, `localeMatcher`, `collation`, `numeric`, `caseFirst`, `sensitivity`, `ignorePunctuation`.
pub(crate) fn options(
    cx: &mut JsContext<'_>,
    requested: &[String],
    o: Option<ObjId>,
) -> JsResult<Collator> {
    let usage = get_option(cx, o, "usage", &["sort", "search"], Some("sort"))?.unwrap();
    get_option(cx, o, "localeMatcher", &["lookup", "best fit"], Some("best fit"))?;

    let opt_col = super::unicode_type_option(cx, o, "collation")?.map(|s| s.to_ascii_lowercase());
    let num_val = option_value(cx, o, "numeric")?;
    let opt_kn = if num_val.is_undefined() {
        None
    } else {
        Some(if cx.vm.truthy(num_val) { "true" } else { "false" })
    };

    let opt_kf = get_option(cx, o, "caseFirst", &["upper", "lower", "false"], None)?;

    let (matched, request) = match_requested(cx.vm.default_locale, requested);
    let data_locale = collation_locale(matched).to_string();
    let (default_collation, default_case, skips_punctuation) = defaults(&data_locale);
    let keyword = |key| request.as_ref().and_then(|p| p.u_keyword(key));
    let supported = |c: &&str| usage == "sort" && supports_collation(&data_locale, c);

    // Extensions are reported in canonical order, independent of option read order.
    let mut suffix = String::new();
    let final_co = resolve_keyword(
        &mut suffix, "co", keyword("co").filter(supported), opt_col.as_deref().filter(supported),
    ).unwrap_or(if usage == "sort" { default_collation } else { "default" }).to_owned();
    let tag_kf = keyword("kf").filter(|v| matches!(*v, "upper" | "lower" | "false"));
    let final_kf = match resolve_keyword(&mut suffix, "kf", tag_kf, opt_kf) {
        Some("upper") => "upper",
        Some("lower") => "lower",
        None if usage == "sort" => default_case,
        _ => "false",
    };
    let tag_kn = keyword("kn")
        .map(|v| if v.is_empty() { "true" } else { v })
        .filter(|v| matches!(*v, "true" | "false"));
    let final_kn = resolve_keyword(&mut suffix, "kn", tag_kn, opt_kn) == Some("true");
    let locale = data_locale.clone() + &suffix;

    let sensitivity = get_option(
        cx,
        o,
        "sensitivity",
        &["base", "accent", "case", "variant"],
        Some("variant"),
    )?
    .unwrap();

    let ip_val = option_value(cx, o, "ignorePunctuation")?;
    let ignore_punctuation = if ip_val.is_undefined() {
        usage == "sort" && skips_punctuation
    } else {
        cx.vm.truthy(ip_val)
    };

    Ok(Collator {
        order: Order::new(&data_locale, &final_co, usage == "search"),
        locale,
        data_locale,
        usage,
        sensitivity,
        ignore_punctuation,
        collation: final_co,
        numeric: final_kn,
        case_first: final_kf,
    })
}

pub(crate) fn resolved(vm: &mut Vm, c: &Collator, props: &mut Props) {
    props.push(("locale", vm.new_string(&c.locale)));
    props.push(("usage", vm.new_string(c.usage)));
    props.push(("sensitivity", vm.new_string(c.sensitivity)));
    props.push(("ignorePunctuation", JsValue::from_bool(c.ignore_punctuation)));
    props.push(("collation", vm.new_string(&c.collation)));
    props.push(("numeric", JsValue::from_bool(c.numeric)));
    props.push(("caseFirst", vm.new_string(c.case_first)));
}

impl Collator {
    pub(in crate::builtins) fn compare(&self, a: &str, b: &str) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        let options = Options {
            sensitivity: self.sensitivity,
            case_first: self.case_first,
            numeric: self.numeric,
            ignore_punctuation: self.ignore_punctuation,
        };
        self.order.compare(a, b, &options)
    }
}

pub(in crate::builtins) fn collator_for(cx: &mut JsContext<'_>, args: &[JsValue]) -> JsResult<Collator> {
    let requested = super::locale_list(cx, arg(args, 0))?;
    let o = super::options_object(cx, arg(args, 1), false)?;
    options(cx, &requested, o)
}

fn compare(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::Collator(collator) = this_data(cx, this, COLLATOR)? else { unreachable!() };
    let x = cx.to_string(arg(args, 0))?;
    let y = cx.to_string(arg(args, 1))?;
    Ok(JsValue::from_i32(collator.compare(&x, &y) as i32))
}
