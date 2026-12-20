//! `Intl.PluralRules` (ECMA-402 §16 + NumberFormat V3 `selectRange`, `notation`, rounding).

use super::locale_tag::resolve_locale;
use super::number::{format_decimal_digits, NumberFormat};
use super::number_dec::{math_val_from_f64, MathVal};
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
    let res = resolve_locale(cx.vm.default_locale, requested, &[]);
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
    // The rules depend on the language alone, which is what the resolved locale says.
    let locale = rules_language(&res.data_locale).to_string();
    Ok(PluralRules {
        locale,
        data_locale: res.data_locale,
        ordinal,
        notation,
        compact_display,
        digits,
    })
}

/// The plural categories in CLDR order.
const CATEGORIES: [&str; 6] = ["zero", "one", "two", "few", "many", "other"];

/// The categories `lang` uses, in CLDR order.
pub(crate) fn plural_categories(lang: &str, ordinal: bool) -> &'static [&'static str] {
    if ordinal {
        return match lang {
            "cy" => &CATEGORIES,
            "as" | "bn" | "gu" | "hi" | "or" => &["one", "two", "few", "many", "other"],
            "ca" | "en" | "gd" | "mr" => &["one", "two", "few", "other"],
            "az" => &["one", "few", "many", "other"],
            "mk" => &["one", "two", "many", "other"],
            "ka" | "kw" | "sq" => &["one", "many", "other"],
            "fil" | "fr" | "ga" | "hu" | "hy" | "lo" | "ms" | "ne" | "ro" | "sv" | "tl" | "vi" => &["one", "other"],
            "be" | "tk" | "uk" => &["few", "other"],
            "it" | "kk" | "lij" | "sc" | "scn" => &["many", "other"],
            _ => &["other"],
        };
    }
    match lang {
        "ar" | "cy" | "kw" => &CATEGORIES,
        "br" | "ga" | "gv" | "mt" => &["one", "two", "few", "many", "other"],
        "dsb" | "gd" | "hsb" | "sl" => &["one", "two", "few", "other"],
        "be" | "cs" | "lt" | "pl" | "ru" | "sk" | "uk" => &["one", "few", "many", "other"],
        "ca" | "es" | "fr" | "it" | "lld" | "pt" | "pt-PT" | "scn" | "vec" => &["one", "many", "other"],
        "bs" | "hr" | "mo" | "ro" | "sh" | "shi" | "sr" => &["one", "few", "other"],
        "he" | "iu" | "naq" | "sat" | "se" | "sma" | "smi" | "smj" | "smn" | "sms" => &["one", "two", "other"],
        "ksh" | "lag" | "lv" | "prg" => &["zero", "one", "other"],
        "bm" | "bo" | "dz" | "id" | "ig" | "ii" | "ja" | "jbo" | "jv" | "kde" | "kea" | "km" | "ko" | "lkt"
        | "lo" | "ms" | "my" | "nqo" | "osa" | "sah" | "ses" | "sg" | "su" | "th" | "to" | "tpi" | "vi" | "wo"
        | "yo" | "yue" | "zh" => &["other"],
        _ => &["one", "other"],
    }
}

/// The language plural rules are kept under: a base language, or `pt-PT`.
pub(crate) fn rules_language(tag: &str) -> &str {
    if tag == "pt-PT" || tag.starts_with("pt-PT-") { "pt-PT" } else { tag.split('-').next().unwrap_or("en") }
}

/// Where `category` stands among the forms a locale table gives for each cardinal category.
pub(crate) fn category_index(lang: &str, category: &str) -> usize {
    plural_categories(lang, false).iter().position(|c| *c == category).unwrap_or(0)
}

pub(crate) fn resolved(vm: &mut Vm, rules: &PluralRules, props: &mut Props) {
    props.push(("locale", vm.new_string(&rules.locale)));
    props.push(("type", vm.new_string(if rules.ordinal { "ordinal" } else { "cardinal" })));
    props.push(("notation", vm.new_string(rules.notation)));
    if rules.notation == "compact" {
        props.push(("compactDisplay", vm.new_string(rules.compact_display)));
    }
    let cats: Vec<JsValue> = plural_categories(rules_language(&rules.data_locale), rules.ordinal)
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
    if rules.notation == "standard" || val.is_zero() {
        let (int, frac, _) = format_decimal_digits(&rules.digits, &val);
        return Some((int, frac, 0));
    }
    let scaled = super::number::scale(&rules.digits, &val);
    Some((scaled.int, scaled.frac, scaled.exponent))
}

/// The CLDR operands of a formatted number, with its exponent worked in: `i` the integer and `f` the
/// visible fraction digits as a number, `t` the same without trailing zeros, `v` how many there are,
/// `c` the exponent.
struct Operands {
    /// The last 18 digits, as ICU has it.
    i: u64,
    /// Whether there were more.
    long: bool,
    v: usize,
    f: u64,
    t: u64,
    c: i64,
}

impl Operands {
    fn new(int: &str, frac: &str, c: i64) -> Self {
        // 7.6 thousand is 7600 for the rules.
        let moved = usize::try_from(c).unwrap_or(0);
        let zeros = moved.saturating_sub(frac.len());
        let (shown, frac) = frac.split_at(moved.min(frac.len()));
        let int = format!("{int}{shown}{}", "0".repeat(zeros));
        let int = int.trim_start_matches('0');
        let i = int[int.len().saturating_sub(18)..].parse().unwrap_or(0);
        let digits = |s: &str| s[..s.len().min(18)].parse().unwrap_or(0);
        Operands { i, long: int.len() > 18, v: frac.len(), f: digits(frac), t: digits(frac.trim_end_matches('0')), c }
    }

    /// `n` when it is an integer.
    fn n(&self) -> Option<u64> {
        const LARGE: u64 = 1_000_000_000_000_000_000;
        (self.t == 0).then_some(if self.long { LARGE + self.i } else { self.i })
    }

    fn n_is(&self, test: impl Fn(u64) -> bool) -> bool {
        self.n().is_some_and(test)
    }

    /// `i` when no fraction digits show.
    fn whole(&self, test: impl Fn(u64) -> bool) -> bool {
        self.v == 0 && test(self.i)
    }

    /// The `many` of the Romance languages: whole millions.
    fn millions(&self) -> bool {
        self.c >= 6 || (self.c == 0 && self.i != 0 && self.i % 1_000_000 == 0 && self.v == 0)
    }
}

/// Ends in `unit`, but not as part of `1x` (11, 12, …).
fn ends(n: u64, unit: std::ops::RangeInclusive<u64>) -> bool {
    unit.contains(&(n % 10)) && n % 100 / 10 != 1
}

/// The CLDR plural category of a formatted number in `lang` (see `rules_language`).
pub(crate) fn classify(lang: &str, ordinal: bool, int: &str, frac: &str, c: i64) -> &'static str {
    let o = Operands::new(int, frac, c);
    if ordinal { ordinal_category(lang, &o) } else { cardinal_category(lang, &o) }
}

fn ordinal_category(lang: &str, o: &Operands) -> &'static str {
    let Some(n) = o.n() else { return "other" };
    match lang {
        "en" => match n % 10 {
            1 if n % 100 != 11 => "one",
            2 if n % 100 != 12 => "two",
            3 if n % 100 != 13 => "few",
            _ => "other",
        },
        "sv" if ends(n, 1..=2) => "one",
        "fil" | "fr" | "ga" | "hy" | "lo" | "mo" | "ms" | "ro" | "tl" | "vi" if n == 1 => "one",
        "hu" if n == 1 || n == 5 => "one",
        "ne" if (1..=4).contains(&n) => "one",
        "be" if ends(n, 2..=3) => "few",
        "uk" if ends(n, 3..=3) => "few",
        "tk" if matches!(n % 10, 6 | 9) || n == 10 => "few",
        "kk" if matches!(n % 10, 6 | 9) || (n % 10 == 0 && n != 0) => "many",
        "it" | "sc" | "scn" if matches!(n, 8 | 11 | 80 | 800) => "many",
        "lij" if matches!(n, 8 | 11 | 80..=89 | 800..=899) => "many",
        "ka" => match n {
            1 => "one",
            _ if n == 0 || matches!(n % 100, 2..=20 | 40 | 60 | 80) => "many",
            _ => "other",
        },
        "sq" => match n {
            1 => "one",
            _ if ends(n, 4..=4) => "many",
            _ => "other",
        },
        "kw" => match n {
            1..=4 => "one",
            _ if matches!(n % 100, 1..=4 | 21..=24 | 41..=44 | 61..=64 | 81..=84) => "one",
            _ if n % 100 == 5 => "many",
            _ => "other",
        },
        "mr" => match n {
            1 => "one",
            2 | 3 => "two",
            4 => "few",
            _ => "other",
        },
        "gd" => match n {
            1 | 11 => "one",
            2 | 12 => "two",
            3 | 13 => "few",
            _ => "other",
        },
        "ca" => match n {
            1 | 3 => "one",
            2 => "two",
            4 => "few",
            _ => "other",
        },
        "mk" => match n % 10 {
            1 if n % 100 != 11 => "one",
            2 if n % 100 != 12 => "two",
            7 | 8 if !matches!(n % 100, 17 | 18) => "many",
            _ => "other",
        },
        "az" => {
            if matches!(n % 10, 1 | 2 | 5 | 7 | 8) || matches!(n % 100, 20 | 50 | 70 | 80) {
                "one"
            } else if matches!(n % 10, 3 | 4) || (n % 100 == 0 && n % 1000 != 0) {
                "few"
            } else if n == 0 || n % 10 == 6 || matches!(n % 100, 40 | 60 | 90) {
                "many"
            } else {
                "other"
            }
        }
        "gu" | "hi" => match n {
            1 => "one",
            2 | 3 => "two",
            4 => "few",
            6 => "many",
            _ => "other",
        },
        "as" | "bn" => match n {
            1 | 5 | 7..=10 => "one",
            2 | 3 => "two",
            4 => "few",
            6 => "many",
            _ => "other",
        },
        "or" => match n {
            1 | 5 | 7..=9 => "one",
            2 | 3 => "two",
            4 => "few",
            6 => "many",
            _ => "other",
        },
        "cy" => match n {
            0 | 7..=9 => "zero",
            1 => "one",
            2 => "two",
            3 | 4 => "few",
            5 | 6 => "many",
            _ => "other",
        },
        _ => "other",
    }
}

fn cardinal_category(lang: &str, o: &Operands) -> &'static str {
    let one_or_other = |one: bool| if one { "one" } else { "other" };
    if plural_categories(lang, false).len() == 1 {
        return "other";
    }
    match lang {
        "am" | "as" | "bn" | "doi" | "fa" | "gu" | "hi" | "kn" | "pcm" | "zu" => {
            one_or_other(o.i == 0 || o.n() == Some(1))
        }
        "ff" | "hy" | "kab" => one_or_other(o.i <= 1),
        "ast" | "de" | "en" | "et" | "fi" | "fy" | "gl" | "ia" | "ie" | "io" | "lij" | "nl" | "sc" | "sv" | "sw"
        | "ur" | "yi" => one_or_other(o.i == 1 && o.v == 0),
        "si" => one_or_other(o.n_is(|n| n <= 1) || (o.i == 0 && o.f == 1)),
        "ak" | "bho" | "csw" | "guw" | "ln" | "mg" | "nso" | "pa" | "ti" | "wa" => one_or_other(o.n_is(|n| n <= 1)),
        "tzm" => one_or_other(o.n_is(|n| n <= 1 || (11..=99).contains(&n))),
        "da" => one_or_other(o.n() == Some(1) || (o.t != 0 && o.i <= 1)),
        "is" => one_or_other((o.t == 0 && ends(o.i, 1..=1)) || ends(o.t, 1..=1)),
        "mk" => one_or_other(o.whole(|i| ends(i, 1..=1)) || ends(o.f, 1..=1)),
        "ceb" | "fil" | "tl" => one_or_other(
            o.whole(|i| (1..=3).contains(&i) || !matches!(i % 10, 4 | 6 | 9)) || (o.v != 0 && !matches!(o.f % 10, 4 | 6 | 9)),
        ),
        "lv" | "prg" => {
            if o.n_is(|n| n % 10 == 0 || (11..=19).contains(&(n % 100))) || (o.v == 2 && (11..=19).contains(&(o.f % 100))) {
                "zero"
            } else {
                one_or_other(o.n_is(|n| ends(n, 1..=1)) || (o.v == 2 && ends(o.f, 1..=1)) || (o.v != 2 && o.f % 10 == 1))
            }
        }
        "lag" => if o.n() == Some(0) { "zero" } else { one_or_other(o.i <= 1) },
        "ksh" => if o.n() == Some(0) { "zero" } else { one_or_other(o.n() == Some(1)) },
        "he" => {
            if (o.i == 1 && o.v == 0) || (o.i == 0 && o.v != 0) {
                "one"
            } else if o.i == 2 && o.v == 0 {
                "two"
            } else {
                "other"
            }
        }
        "iu" | "naq" | "sat" | "se" | "sma" | "smi" | "smj" | "smn" | "sms" => match o.n() {
            Some(1) => "one",
            Some(2) => "two",
            _ => "other",
        },
        "shi" => {
            if o.i == 0 || o.n() == Some(1) {
                "one"
            } else if o.n_is(|n| (2..=10).contains(&n)) {
                "few"
            } else {
                "other"
            }
        }
        "mo" | "ro" => {
            if o.i == 1 && o.v == 0 {
                "one"
            } else if o.v != 0 || o.i == 0 || (1..=19).contains(&(o.i % 100)) {
                "few"
            } else {
                "other"
            }
        }
        "bs" | "hr" | "sh" | "sr" => {
            if o.whole(|i| ends(i, 1..=1)) || ends(o.f, 1..=1) {
                "one"
            } else if o.whole(|i| ends(i, 2..=4)) || ends(o.f, 2..=4) {
                "few"
            } else {
                "other"
            }
        }
        "fr" | "pt" | "ca" | "it" | "lld" | "pt-PT" | "scn" | "vec" | "es" => {
            let one = match lang {
                "fr" | "pt" => o.i <= 1,
                "es" => o.n() == Some(1),
                _ => o.i == 1 && o.v == 0,
            };
            if one && o.c == 0 {
                "one"
            } else if o.millions() {
                "many"
            } else {
                one_or_other(one)
            }
        }
        "gd" => match o.n() {
            Some(1 | 11) => "one",
            Some(2 | 12) => "two",
            Some(3..=10 | 13..=19) => "few",
            _ => "other",
        },
        "dsb" | "hsb" | "sl" => {
            let sorbian = lang != "sl";
            let digits = |test: fn(u64) -> bool| o.whole(|i| test(i % 100)) || (sorbian && o.v != 0 && test(o.f % 100));
            if digits(|d| d == 1) {
                "one"
            } else if digits(|d| d == 2) {
                "two"
            } else if digits(|d| d == 3 || d == 4) || (!sorbian && o.v != 0) {
                "few"
            } else {
                "other"
            }
        }
        "cs" | "sk" => match (o.v, o.i) {
            (0, 1) => "one",
            (0, 2..=4) => "few",
            (0, _) => "other",
            _ => "many",
        },
        "pl" => {
            if o.v != 0 {
                "other"
            } else if o.i == 1 {
                "one"
            } else if ends(o.i, 2..=4) {
                "few"
            } else {
                "many"
            }
        }
        "ru" | "uk" | "be" => {
            let digits = if lang == "be" { o.n() } else { (o.v == 0).then_some(o.i) };
            match digits {
                None => "other",
                Some(n) if ends(n, 1..=1) => "one",
                Some(n) if ends(n, 2..=4) => "few",
                Some(_) => "many",
            }
        }
        "lt" => {
            if o.n_is(|n| ends(n, 1..=1)) {
                "one"
            } else if o.n_is(|n| ends(n, 2..=9)) {
                "few"
            } else if o.f != 0 {
                "many"
            } else {
                "other"
            }
        }
        "br" => match o.n() {
            Some(n) if n % 10 == 1 && !matches!(n % 100, 11 | 71 | 91) => "one",
            Some(n) if n % 10 == 2 && !matches!(n % 100, 12 | 72 | 92) => "two",
            Some(n) if matches!(n % 10, 3 | 4 | 9) && !matches!(n % 100 / 10, 1 | 7 | 9) => "few",
            Some(n) if n != 0 && n % 1_000_000 == 0 => "many",
            _ => "other",
        },
        "mt" => match o.n() {
            Some(1) => "one",
            Some(2) => "two",
            Some(n) if n == 0 || (3..=10).contains(&(n % 100)) => "few",
            Some(n) if (11..=19).contains(&(n % 100)) => "many",
            _ => "other",
        },
        "ga" => match o.n() {
            Some(1) => "one",
            Some(2) => "two",
            Some(3..=6) => "few",
            Some(7..=10) => "many",
            _ => "other",
        },
        "gv" => match (o.v, o.i % 10) {
            (0, 1) => "one",
            (0, 2) => "two",
            (0, 0) if o.i % 20 == 0 => "few",
            (0, _) => "other",
            _ => "many",
        },
        "kw" => match o.n() {
            Some(0) => "zero",
            Some(1) => "one",
            Some(n) if matches!(n % 100, 2 | 22 | 42 | 62 | 82)
                || (n % 1000 == 0 && matches!(n % 100_000, 1000..=20_000 | 40_000 | 60_000 | 80_000))
                || (n != 0 && n % 1_000_000 == 100_000) => "two",
            Some(n) if matches!(n % 100, 3 | 23 | 43 | 63 | 83) => "few",
            Some(n) if matches!(n % 100, 1 | 21 | 41 | 61 | 81) => "many",
            _ => "other",
        },
        "ar" => match o.n() {
            Some(0) => "zero",
            Some(1) => "one",
            Some(2) => "two",
            Some(n) if (3..=10).contains(&(n % 100)) => "few",
            Some(n) if n % 100 >= 11 => "many",
            _ => "other",
        },
        "cy" => match o.n() {
            Some(0) => "zero",
            Some(1) => "one",
            Some(2) => "two",
            Some(3) => "few",
            Some(6) => "many",
            _ => "other",
        },
        _ => one_or_other(o.n() == Some(1)),
    }
}

/// The category of a range from the categories of its ends.
pub(crate) fn range_category(lang: &str, start: &str, end: &'static str) -> &'static str {
    let place = |category: &str| CATEGORIES.iter().position(|known| *known == category);
    let grows = place(start) < place(end);
    match (lang, start, end) {
        ("be" | "bs" | "da" | "fil" | "hr" | "is" | "lt" | "pa" | "ru" | "sr" | "uk", ..) => end,
        ("am" | "as" | "bn" | "fr" | "gu" | "hi" | "hy" | "kn" | "mr" | "ps" | "pt" | "pt-PT" | "si" | "zu", "one", "one") => "one",
        ("ak" | "az" | "de" | "el" | "fa" | "gl" | "gsw" | "hu" | "it" | "kk" | "ky" | "lij" | "ml" | "mn" | "ne" | "nl" | "or"
            | "sc" | "scn" | "sd" | "sq" | "sw" | "ta" | "te" | "tk" | "tr" | "ug" | "uz", "other", "one") => "one",
        ("ar", _, "few" | "many") => end,
        ("ar", "zero", "one" | "two") => "zero",
        ("cs" | "pl" | "sk", "one" | "few", "one") => "other",
        ("cs" | "pl" | "sk", ..) => end,
        ("cy", "other", "zero") => "other",
        ("cy", ..) if grows || start == "other" => end,
        ("ga", ..) if grows || start == "other" || (start == end && matches!(end, "few" | "many")) => end,
        ("ka", "one", "other") => "one",
        ("lv", _, "one") => "one",
        ("ro", _, "few") | ("ro", "few", "one") => "few",
        ("sl", _, "one") => "few",
        ("sl", ..) => end,
        _ => "other",
    }
}

/// The category of `mv`, rounded by `rules`.
pub(crate) fn select_val(rules: &PluralRules, mv: &MathVal) -> &'static str {
    match plural_operands(rules, mv) {
        Some((int, frac, c)) => classify(rules_language(&rules.data_locale), rules.ordinal, &int, &frac, c),
        None => "other",
    }
}

fn select(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::Plural(rules) = this_data(cx, this, PLURAL)? else { unreachable!() };
    let n = cx.to_number(arg(args, 0))?;
    let cat = select_val(&rules, &math_val_from_f64(n));
    Ok(cx.vm.new_string(cat))
}

fn select_range(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::Plural(rules) = this_data(cx, this, PLURAL)? else { unreachable!() };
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
    let start = select_val(&rules, &math_val_from_f64(x));
    let end = select_val(&rules, &math_val_from_f64(y));
    // CLDR has no range rules for ordinals.
    let result = if rules.ordinal { "other" } else { range_category(rules_language(&rules.data_locale), start, end) };
    Ok(cx.vm.new_string(result))
}
