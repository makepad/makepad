//! `Intl.PluralRules` (ECMA-402 §16 + NumberFormat V3 `selectRange`, `notation`, rounding).

use super::locale_tag::resolve_locale;
use super::number::{format_decimal_digits, NumberFormat};
use super::number_dec::{math_val_from_f64, Decimal, MathVal};
use super::{get_option, this_data, IntlData, Props, PLURAL};
use crate::builtins::{arg, methods};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

#[derive(Clone)]
pub struct PluralRules {
    pub locale: String,
    pub data_locale: String,
    pub ordinal: bool,
    pub notation: &'static str,
    pub compact_display: &'static str,
    pub digits: NumberFormat,
}

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.intl_protos[PLURAL];
    methods(vm, proto, &[("select", 1, select), ("selectRange", 2, select_range)]);
}

/// Exact ECMA-402 `InitializePluralRules` option read order:
/// `localeMatcher` (already read in setup), `type`, `notation`, `compactDisplay`,
/// then `SetNumberFormatDigitOptions`.
pub(crate) fn options(
    cx: &mut JsContext<'_>,
    requested: &[String],
    o: Option<ObjId>,
) -> JsResult<PluralRules> {
    let res = resolve_locale(requested, &[]);
    let ordinal = get_option(cx, o, "type", &["cardinal", "ordinal"], Some("cardinal"))? == Some("ordinal");
    let notation = get_option(
        cx,
        o,
        "notation",
        &["standard", "scientific", "engineering", "compact"],
        Some("standard"),
    )?
    .unwrap();
    let compact_display = get_option(cx, o, "compactDisplay", &["short", "long"], Some("short"))?.unwrap();

    let mut digits = NumberFormat::decimal_default(res.locale.clone(), res.data_locale.clone(), "latn".into());
    digits.grouping = "false";
    digits.sign_display = "never";
    digits.notation = notation;
    digits.compact_display = compact_display;
    digits.set_digits(cx, o, 0, 3, notation)?;
    Ok(PluralRules {
        locale: res.locale,
        data_locale: res.data_locale,
        ordinal,
        notation,
        compact_display,
        digits,
    })
}

/// Supported CLDR plural categories in canonical CLDR order (`zero`, `one`, `two`, `few`, `many`, `other`).
pub(crate) fn plural_categories(lang: &str, ordinal: bool) -> &'static [&'static str] {
    if ordinal {
        match lang {
            "en" => &["one", "two", "few", "other"],
            "fr" | "it" | "sv" | "uk" | "ga" | "hy" | "lo" | "ms" | "ro" | "sq" | "vi" => {
                &["one", "other"]
            }
            "cy" => &["zero", "one", "two", "few", "many", "other"],
            "az" | "ka" | "mk" | "mr" | "gu" | "hi" | "bn" | "as" => &["one", "two", "few", "many", "other"],
            _ => &["other"],
        }
    } else {
        match lang {
            "ar" => &["zero", "one", "two", "few", "many", "other"],
            "cy" => &["zero", "one", "two", "few", "many", "other"],
            "gv" | "ga" | "br" => &["one", "two", "few", "many", "other"],
            "pl" | "ru" | "uk" | "cs" | "sk" | "lt" => &["one", "few", "many", "other"],
            "fr" | "es" | "it" | "pt" | "ca" => &["one", "many", "other"],
            "sr" | "hr" | "bs" => &["one", "few", "other"],
            "sl" => &["one", "two", "few", "other"],
            "he" => &["one", "two", "other"],
            "lv" => &["zero", "one", "other"],
            "ja" | "zh" | "ko" | "th" | "vi" | "id" | "ms" | "tr" | "my" | "km" | "lo" | "yue" => {
                &["other"]
            }
            _ => &["one", "other"],
        }
    }
}

pub(crate) fn resolved(vm: &mut Vm, rules: &PluralRules, props: &mut Props) {
    props.push(("locale", vm.new_string(&rules.locale)));
    props.push(("type", vm.new_string(if rules.ordinal { "ordinal" } else { "cardinal" })));
    props.push(("notation", vm.new_string(rules.notation)));
    if rules.notation == "compact" {
        props.push(("compactDisplay", vm.new_string(rules.compact_display)));
    }
    let lang = rules.data_locale.split('-').next().unwrap_or("en");
    let cats: Vec<JsValue> = plural_categories(lang, rules.ordinal)
        .iter()
        .map(|c| vm.new_string(c))
        .collect();
    let cats_arr = JsValue::from_obj(vm.new_array(cats));
    rules.digits.resolved_with_mid(vm, props, false, Some(("pluralCategories", cats_arr)));
}

/// Computes CLDR plural operands `(int_str, frac_str, compact_exp)` after applying `rules.digits`.
fn plural_operands(rules: &PluralRules, mv: &MathVal) -> Option<(String, String, i64)> {
    let MathVal::Finite(orig) = mv else {
        return None;
    };
    let mut val = orig.clone();
    val.negative = false;
    let mut exp: i64 = 0;
    if rules.notation == "compact" && !val.is_zero() {
        let e = ((val.exp - 1) / 3) * 3;
        if e >= 3 {
            exp = e.min(12);
            val.exp -= exp;
        }
    } else if rules.notation == "scientific" && !val.is_zero() {
        exp = val.exp - 1;
        val.exp -= exp;
    } else if rules.notation == "engineering" && !val.is_zero() {
        exp = (val.exp - 1).div_euclid(3) * 3;
        val.exp -= exp;
    }
    let (int, frac, rounded) = format_decimal_digits(&rules.digits, &val);
    let eff_c = if rules.notation == "compact" && !rounded.is_zero() { exp } else { 0 };
    // For standard notation with trailing zeros (like 1,000,000 in `fr`/`es`/`it`/`pt`),
    // track `int` and `frac` directly.
    Some((int, frac, eff_c))
}

/// Classifies an integer/fraction string + compact exponent `c` into CLDR plural category.
pub(crate) fn classify(lang: &str, ordinal: bool, int_s: &str, frac_s: &str, c: i64) -> &'static str {
    let int_trimmed = int_s.trim_start_matches('0');
    let v = frac_s.len(); // number of visible fraction digits
    let f_nonzero = frac_s.bytes().any(|b| b != b'0');
    let i_val: u64 = if int_trimmed.is_empty() {
        0
    } else {
        int_trimmed.parse::<u64>().unwrap_or(u64::MAX)
    };
    let mod10 = if int_trimmed.is_empty() { 0 } else { (int_trimmed.as_bytes()[int_trimmed.len() - 1] - b'0') as u64 };
    let mod100 = if int_trimmed.len() >= 2 {
        let b = int_trimmed.as_bytes();
        ((b[b.len() - 2] - b'0') as u64) * 10 + (b[b.len() - 1] - b'0') as u64
    } else {
        mod10
    };
    let mod1000000 = if int_trimmed.len() >= 6 {
        int_trimmed[int_trimmed.len() - 6..].parse::<u64>().unwrap_or(1)
    } else {
        i_val
    };

    if ordinal {
        return match lang {
            "en" => {
                if f_nonzero {
                    "other"
                } else if mod10 == 1 && mod100 != 11 {
                    "one"
                } else if mod10 == 2 && mod100 != 12 {
                    "two"
                } else if mod10 == 3 && mod100 != 13 {
                    "few"
                } else {
                    "other"
                }
            }
            "fr" | "it" => {
                if i_val == 1 && !f_nonzero { "one" } else { "other" }
            }
            _ => "other",
        };
    }

    match lang {
        "ja" | "zh" | "ko" | "th" | "vi" | "id" | "ms" | "tr" | "my" | "km" | "lo" | "yue" => "other",
        "ar" => {
            if i_val == 0 && !f_nonzero {
                "zero"
            } else if i_val == 1 && !f_nonzero {
                "one"
            } else if i_val == 2 && !f_nonzero {
                "two"
            } else if !f_nonzero && (3..=10).contains(&mod100) {
                "few"
            } else if !f_nonzero && (11..=99).contains(&mod100) {
                "many"
            } else {
                "other"
            }
        }
        "fr" => {
            if c == 0 && (i_val == 0 || i_val == 1) {
                "one"
            } else if (c == 0 && i_val != 0 && mod1000000 == 0 && v == 0) || c >= 6 {
                "many"
            } else {
                "other"
            }
        }
        "es" | "it" | "pt" | "ca" => {
            if (lang == "pt" && (i_val == 0 || i_val == 1))
                || (lang != "pt" && i_val == 1 && v == 0)
            {
                "one"
            } else if (c == 0 && i_val != 0 && mod1000000 == 0 && v == 0) || c >= 6 {
                "many"
            } else {
                "other"
            }
        }
        "pl" => {
            if i_val == 1 && v == 0 {
                "one"
            } else if v == 0 && (2..=4).contains(&mod10) && !(12..=14).contains(&mod100) {
                "few"
            } else if v == 0 && ((i_val != 1 && mod10 <= 1) || (5..=9).contains(&mod10) || (12..=14).contains(&mod100)) {
                "many"
            } else {
                "other"
            }
        }
        "ru" | "uk" => {
            if v == 0 && mod10 == 1 && mod100 != 11 {
                "one"
            } else if v == 0 && (2..=4).contains(&mod10) && !(12..=14).contains(&mod100) {
                "few"
            } else if v == 0 && (mod10 == 0 || (5..=9).contains(&mod10) || (11..=14).contains(&mod100)) {
                "many"
            } else {
                "other"
            }
        }
        "cs" | "sk" => {
            if i_val == 1 && v == 0 {
                "one"
            } else if (2..=4).contains(&i_val) && v == 0 {
                "few"
            } else if v != 0 {
                "many"
            } else {
                "other"
            }
        }
        _ => {
            // Default Germanic/English cardinal: `i == 1 && v == 0` -> `"one"`, else `"other"`
            if i_val == 1 && v == 0 { "one" } else { "other" }
        }
    }
}

pub(crate) fn select_val(rules: &PluralRules, mv: &MathVal) -> &'static str {
    let lang = rules.data_locale.split('-').next().unwrap_or("en");
    let Some((int, frac, c)) = plural_operands(rules, mv) else {
        return "other";
    };
    classify(lang, rules.ordinal, &int, &frac, c)
}

fn select(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::Plural(rules)) = this_data(cx, this, PLURAL)? else { unreachable!() };
    let n = cx.to_number(arg(args, 0))?;
    let cat = select_val(&rules, &math_val_from_f64(n));
    Ok(cx.vm.new_string(cat))
}

fn select_range(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::Plural(rules)) = this_data(cx, this, PLURAL)? else { unreachable!() };
    let start_arg = arg(args, 0);
    let end_arg = arg(args, 1);
    if start_arg.is_undefined() || end_arg.is_undefined() {
        return Err(cx.vm.type_error("selectRange requires both start and end arguments"));
    }
    let x = cx.to_number(start_arg)?;
    let y = cx.to_number(end_arg)?;
    if x.is_nan() || y.is_nan() {
        return Err(cx.vm.range_error("selectRange arguments cannot be NaN"));
    }
    let cx_cat = select_val(&rules, &math_val_from_f64(x));
    let cy_cat = select_val(&rules, &math_val_from_f64(y));
    let lang = rules.data_locale.split('-').next().unwrap_or("en");
    // CLDR pluralRanges rule: for `en`, `one + other -> other`, `other + one -> other`,
    // `other + other -> other`, `one + one -> one`; in general end-category unless `en` special.
    let result = match (lang, cx_cat, cy_cat) {
        ("en", "one", "one") => "one",
        ("en", _, _) => "other",
        (_, _, end) => end,
    };
    Ok(cx.vm.new_string(result))
}

pub(crate) fn _keep_dec(_: &Decimal) {}
