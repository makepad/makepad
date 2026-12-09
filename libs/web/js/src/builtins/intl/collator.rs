//! `Intl.Collator` (ECMA-402 §11): locale-aware collation with `-u-co-`/`-u-kn-`/`-u-kf-`
//! resolution, per-locale collation support, NFD accent folding, and numeric sorting.

use super::locale_tag::{is_valid_unicode_type, resolve_locale};
use super::{get_bool_option, get_option, option_value, this_data, IntlData, Props, COLLATOR};
use crate::builtins::{arg, getter};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::cmp::Ordering;
use std::iter::Peekable;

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
}

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.intl_protos[COLLATOR];
    let key = vm.atoms.intern("compare");
    vm.realm.intl_bound[1] = vm.new_native_fn("", 2, compare, false);
    getter(vm, proto, key, "get compare", |cx, this, _| super::bound_getter(cx, this, COLLATOR, 2));
}

/// Checks whether `collation` is supported for a resolved base `data_locale`.
/// `"standard"` and `"search"` are explicitly disallowed in `Intl.Collator` (ECMA-402 §11.2.3).
fn supports_collation(data_locale: &str, col: &str) -> bool {
    if col == "standard" || col == "search" {
        return false;
    }
    let lang = data_locale.split('-').next().unwrap_or("en");
    match col {
        "ducet" | "emoji" | "eor" => true,
        "compat" => lang == "ar",
        "phonebk" => lang == "de",
        "trad" => lang == "es",
        "direct" => lang == "hi",
        "searchjl" => lang == "ko",
        "phonetic" => lang == "ln",
        "dict" => lang == "si",
        "reformed" => lang == "sv",
        "big5han" | "gb2312" | "pinyin" | "stroke" | "unihan" | "zhuyin" => lang == "zh",
        _ => false,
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

    let col_val = option_value(cx, o, "collation")?;
    let opt_col = if col_val.is_undefined() {
        None
    } else {
        let s = cx.to_string(col_val)?.to_string();
        if !is_valid_unicode_type(&s) {
            return Err(cx.vm.range_error("Invalid collation option"));
        }
        Some(s.to_ascii_lowercase())
    };

    let num_val = option_value(cx, o, "numeric")?;
    let opt_kn = if num_val.is_undefined() {
        None
    } else {
        Some(if cx.vm.truthy(num_val) { "true" } else { "false" })
    };

    let opt_kf = get_option(cx, o, "caseFirst", &["upper", "lower", "false"], None)?;

    // Determine base data_locale first so `supports_collation` is locale-accurate!
    let base_res = resolve_locale(requested, &[]);
    let data_locale = base_res.data_locale.clone();

    let valid_opt_col = opt_col.as_deref().filter(|c| usage == "sort" && supports_collation(&data_locale, c));

    // Resolve relevant extension keys `co`, `kf`, `kn` in canonical alphabetical order.
    let parsed_req = requested
        .iter()
        .find(|req| super::locale_tag::best_available_locale(req) == Some(data_locale.as_str()))
        .and_then(|req| super::locale_tag::ParsedLocale::parse(req));

    let tag_co = parsed_req
        .as_ref()
        .and_then(|p| p.u_keyword("co"))
        .filter(|c| usage == "sort" && supports_collation(&data_locale, c));
    let tag_kf = parsed_req
        .as_ref()
        .and_then(|p| p.u_keyword("kf"))
        .filter(|v| matches!(*v, "upper" | "lower" | "false"));
    let tag_kn = parsed_req
        .as_ref()
        .and_then(|p| p.u_keyword("kn"))
        .map(|v| if v.is_empty() { "true" } else { v })
        .filter(|v| matches!(*v, "true" | "false"));

    let mut u_suffix = String::new();
    // co
    let final_co = if let Some(ov) = valid_opt_col {
        if tag_co == Some(ov) {
            u_suffix.push_str("-co-");
            u_suffix.push_str(ov);
        }
        ov.to_string()
    } else if let Some(tc) = tag_co {
        u_suffix.push_str("-co-");
        u_suffix.push_str(tc);
        tc.to_string()
    } else {
        "default".to_string()
    };
    // kf
    let final_kf: &'static str = if let Some(ov) = opt_kf {
        if tag_kf == Some(ov) {
            u_suffix.push_str("-kf-");
            u_suffix.push_str(ov);
        }
        ov
    } else if let Some(tk) = tag_kf {
        u_suffix.push_str("-kf-");
        u_suffix.push_str(tk);
        match tk {
            "upper" => "upper",
            "lower" => "lower",
            _ => "false",
        }
    } else {
        "false"
    };
    // kn
    let final_kn: bool = if let Some(ov) = opt_kn {
        if tag_kn == Some(ov) {
            u_suffix.push_str("-kn");
            if ov == "false" {
                u_suffix.push_str("-false");
            }
        }
        ov == "true"
    } else if let Some(tk) = tag_kn {
        u_suffix.push_str("-kn");
        if tk == "false" {
            u_suffix.push_str("-false");
        }
        tk == "true"
    } else {
        false
    };

    let locale = if u_suffix.is_empty() {
        data_locale.clone()
    } else {
        format!("{data_locale}-u{u_suffix}")
    };

    let default_sens = if usage == "sort" { "variant" } else { "variant" };
    let sensitivity = get_option(
        cx,
        o,
        "sensitivity",
        &["base", "accent", "case", "variant"],
        Some(default_sens),
    )?
    .unwrap();

    let ip_val = option_value(cx, o, "ignorePunctuation")?;
    let ignore_punctuation = if ip_val.is_undefined() {
        data_locale.split('-').next() == Some("th")
    } else {
        cx.vm.truthy(ip_val)
    };

    Ok(Collator {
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

#[inline]
fn is_combining_mark(c: char) -> bool {
    let u = c as u32;
    (0x0300..=0x036F).contains(&u)
        || (0x1AB0..=0x1AFF).contains(&u)
        || (0x1DC0..=0x1DFF).contains(&u)
        || (0x20D0..=0x20FF).contains(&u)
        || (0xFE20..=0xFE2F).contains(&u)
}

#[inline]
fn is_punct_or_ws(c: char) -> bool {
    c.is_ascii_punctuation() || c.is_whitespace()
}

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

/// Extracts base (primary) characters by NFD decomposition + stripping combining marks + lowercasing.
/// For German (`de`) with `phonebk` or `search`, expands `ä -> ae`, `ö -> oe`, `ü -> ue`, `ß -> ss`.
fn primary_key(s: &str, ignore_punct: bool, de_expand: bool) -> String {
    let nfd = crate::builtins::normalize::normalized(s, true, false);
    let src = nfd.as_deref().unwrap_or(s);
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    while let Some(c) = chars.next() {
        if ignore_punct && is_punct_or_ws(c) {
            continue;
        }
        if is_combining_mark(c) {
            continue;
        }
        if de_expand {
            if c == 'ß' || c == 'ẞ' {
                out.push_str("ss");
                continue;
            }
            if matches!(c, 'a' | 'A' | 'o' | 'O' | 'u' | 'U') && chars.peek() == Some(&'\u{0308}') {
                chars.next();
                for lc in c.to_lowercase() {
                    out.push(lc);
                }
                out.push('e');
                continue;
            }
        }
        for lc in c.to_lowercase() {
            out.push(lc);
        }
    }
    out
}

/// Secondary (accent) key: NFD lowercased keeping combining marks (so `a` < `á` < `ä` < `ã`).
fn accent_key(s: &str, ignore_punct: bool) -> String {
    let nfd = crate::builtins::normalize::normalized(s, true, false);
    let src = nfd.as_deref().unwrap_or(s);
    let mut out = String::with_capacity(src.len());
    for c in src.chars() {
        if ignore_punct && is_punct_or_ws(c) {
            continue;
        }
        for lc in c.to_lowercase() {
            out.push(lc);
        }
    }
    out
}

impl Collator {
    pub(in crate::builtins) fn default_collator() -> Self {
        Collator {
            locale: "en-US".to_string(),
            data_locale: "en-US".to_string(),
            usage: "sort",
            sensitivity: "variant",
            ignore_punctuation: false,
            collation: "default".to_string(),
            numeric: false,
            case_first: "false",
        }
    }

    pub(in crate::builtins) fn compare(&self, a: &str, b: &str) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        let nfc_a = crate::builtins::normalize::normalized(a, false, true);
        let nfc_b = crate::builtins::normalize::normalized(b, false, true);
        let (a, b) = (nfc_a.as_deref().unwrap_or(a), nfc_b.as_deref().unwrap_or(b));
        if a == b {
            return Ordering::Equal;
        }

        let lang = self.data_locale.split('-').next().unwrap_or("en");
        let de_expand = lang == "de" && (self.collation == "phonebk" || self.usage == "search");

        // Level 1: Primary (base letters, digits by value if numeric)
        let pa = primary_key(a, self.ignore_punctuation, de_expand);
        let pb = primary_key(b, self.ignore_punctuation, de_expand);
        let (mut x, mut y) = (pa.chars().peekable(), pb.chars().peekable());
        loop {
            let ord = match (x.peek().copied(), y.peek().copied()) {
                (None, None) => break,
                (None, Some(_)) => Ordering::Less,
                (Some(_), None) => Ordering::Greater,
                (Some(p), Some(q)) if self.numeric && p.is_ascii_digit() && q.is_ascii_digit() => {
                    digit_runs(&mut x, &mut y)
                }
                (Some(p), Some(q)) => {
                    x.next();
                    y.next();
                    p.cmp(&q)
                }
            };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        if self.sensitivity == "base" {
            return Ordering::Equal;
        }

        // Level 2: Accents (for `accent` and `variant`)
        if matches!(self.sensitivity, "accent" | "variant") {
            let aa = accent_key(a, self.ignore_punctuation);
            let ab = accent_key(b, self.ignore_punctuation);
            if self.numeric {
                let (mut ix, mut iy) = (aa.chars().peekable(), ab.chars().peekable());
                loop {
                    let ord = match (ix.peek().copied(), iy.peek().copied()) {
                        (None, None) => break,
                        (None, Some(_)) => Ordering::Less,
                        (Some(_), None) => Ordering::Greater,
                        (Some(p), Some(q)) if p.is_ascii_digit() && q.is_ascii_digit() => {
                            digit_runs(&mut ix, &mut iy)
                        }
                        (Some(p), Some(q)) => {
                            ix.next();
                            iy.next();
                            p.cmp(&q)
                        }
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
            } else {
                let ord = aa.cmp(&ab);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            if self.sensitivity == "accent" {
                return Ordering::Equal;
            }
        }

        // Level 3: Case (for `case` and `variant`)
        let kept = |c: &char| {
            !(self.ignore_punctuation && is_punct_or_ws(*c))
                && !(self.numeric && c.is_ascii_digit())
                && !is_combining_mark(*c)
        };
        let nfd_a = crate::builtins::normalize::normalized(a, true, false);
        let nfd_b = crate::builtins::normalize::normalized(b, true, false);
        let (sa, sb) = (nfd_a.as_deref().unwrap_or(a), nfd_b.as_deref().unwrap_or(b));
        let differ = sa.chars().filter(kept).zip(sb.chars().filter(kept)).find(|(p, q)| p != q);
        let order = match differ {
            Some((p, q)) if p.is_lowercase() != q.is_lowercase() => {
                q.is_lowercase().cmp(&p.is_lowercase())
            }
            Some((p, q)) => p.cmp(&q),
            None => Ordering::Equal,
        };
        if self.case_first == "upper" { order.reverse() } else { order }
    }
}

pub(in crate::builtins) fn collator_for(cx: &mut JsContext<'_>, args: &[JsValue]) -> JsResult<Collator> {
    let requested = super::locale_list(cx, arg(args, 0))?;
    let o = super::options_object(cx, arg(args, 1), false)?;
    options(cx, &requested, o)
}

fn compare(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::Collator(collator)) = this_data(cx, this, COLLATOR)? else { unreachable!() };
    let x = cx.to_string(arg(args, 0))?;
    let y = cx.to_string(arg(args, 1))?;
    Ok(JsValue::from_i32(collator.compare(&x, &y) as i32))
}

#[allow(dead_code)]
pub(crate) fn _keep_bool(_: fn(&mut JsContext<'_>, Option<ObjId>, &str) -> JsResult<bool>) {
    let _ = get_bool_option;
}
