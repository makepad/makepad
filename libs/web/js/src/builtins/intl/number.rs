//! `Intl.NumberFormat` (ECMA-402 §15 + NumberFormat V3):
//! exact decimal rounding (all 9 modes, all 15 increments, `roundingPriority`,
//! `trailingZeroDisplay`), numbering-system digit transliteration, and multi-locale patterns.

use super::data::{numbering_zero, transliterate_digits};
use super::locales::{self, Locale};
use super::locale_tag::resolve_formatter_locale;
use super::number_dec::{to_intl_math_value, Decimal, MathVal};
use super::{
    get_number_option, get_option, option_value, parts_result, this_data, IntlData, Part,
    Props, NUMBER,
};
use crate::builtins::{arg, getter, methods};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundingType {
    FractionDigits,
    SignificantDigits,
    MorePrecision,
    LessPrecision,
}

/// The resolved options of an `Intl.NumberFormat` instance.
#[derive(Clone)]
pub struct NumberFormat {
    pub locale: String,
    pub data_locale: String,
    pub numbering_system: String,
    pub style: &'static str,
    pub currency: [u8; 3],
    pub currency_display: &'static str,
    pub currency_sign: &'static str,
    pub min_int: u32,
    pub min_frac: u32,
    pub max_frac: u32,
    pub significant: Option<(u32, u32)>,
    pub rounding_type: RoundingType,
    pub rounding_increment: u32,
    pub rounding_mode: &'static str,
    pub rounding_priority: &'static str,
    pub trailing_zero_display: &'static str,
    pub grouping: &'static str,
    pub notation: &'static str,
    pub compact_display: &'static str,
    pub sign_display: &'static str,
    pub unit: Option<super::unit::Unit>,
    pub unit_display: &'static str,
    /// The tables behind `data_locale`.
    pub tables: &'static Locale,
}

const VALID_INCREMENTS: [u32; 15] = [1, 2, 5, 10, 20, 25, 50, 100, 200, 250, 500, 1000, 2000, 2500, 5000];
const ROUNDING_MODES: [&str; 9] = [
    "ceil", "floor", "expand", "trunc", "halfCeil", "halfFloor", "halfExpand", "halfTrunc", "halfEven",
];

/// Currencies whose amounts are not written with two fraction digits, by how many they have.
const FRACTION_DIGITS: [(u32, &str); 3] = [
    (
        0,
        "ADP AFN ALL BIF BYR CLP COP DJF ESP GNF HUF IDR IQD IRR ISK ITL JPY KMF KPW KRW LAK LBP LUF MGA MGF MMK MRO \
         PKR PYG RWF SLL SOS STD SYP TMM TRL UGX UYI VND VUV XAF XOF XPF YER ZMK ZWD",
    ),
    (3, "BHD JOD KWD LYD OMR TND"),
    (4, "CLF UYW"),
];

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.intl_protos[NUMBER];
    let key = vm.atoms.intern("format");
    vm.realm.intl_bound[0] = vm.new_native_fn("", 1, format::<false>, false);
    getter(vm, proto, key, "get format", |cx, this, _| super::bound_getter(cx, this, NUMBER, 1));
    methods(vm, proto, &[("formatToParts", 1, format::<true>)]);
    super::unit::install(vm);
}

impl NumberFormat {
    pub(crate) fn decimal_default(locale: String, data_locale: String, numbering_system: String) -> Self {
        NumberFormat {
            tables: locales::find(&data_locale),
            locale,
            data_locale,
            numbering_system,
            style: "decimal",
            currency: *b"   ",
            currency_display: "symbol",
            currency_sign: "standard",
            min_int: 1,
            min_frac: 0,
            max_frac: 3,
            significant: None,
            rounding_type: RoundingType::FractionDigits,
            rounding_increment: 1,
            rounding_mode: "halfExpand",
            rounding_priority: "auto",
            trailing_zero_display: "auto",
            grouping: "auto",
            notation: "standard",
            compact_display: "short",
            sign_display: "auto",
            unit: None,
            unit_display: "short",
        }
    }

    pub(crate) fn currency_code(&self) -> &str {
        std::str::from_utf8(&self.currency).unwrap_or("")
    }

    /// ECMA-402 §15.1.1 `SetNumberFormatDigitOptions` (V3).
    pub(crate) fn set_digits(
        &mut self,
        cx: &mut JsContext<'_>,
        o: Option<ObjId>,
        min_default: u32,
        max_default: u32,
        notation: &str,
    ) -> JsResult<()> {
        self.min_int = get_number_option(cx, o, "minimumIntegerDigits", 1, 21)?.unwrap_or(1);
        let mnfd = option_value(cx, o, "minimumFractionDigits")?;
        let mxfd = option_value(cx, o, "maximumFractionDigits")?;
        let mnsd = option_value(cx, o, "minimumSignificantDigits")?;
        let mxsd = option_value(cx, o, "maximumSignificantDigits")?;

        let inc_val = option_value(cx, o, "roundingIncrement")?;
        let rounding_increment = if inc_val.is_undefined() {
            1
        } else {
            let n = cx.to_number(inc_val)?;
            if !(1.0..=5000.0).contains(&n) {
                return Err(cx.vm.range_error("roundingIncrement value is out of range"));
            }
            let f = n.floor() as u32;
            if !VALID_INCREMENTS.contains(&f) {
                return Err(cx.vm.range_error("Invalid roundingIncrement value"));
            }
            f
        };
        let rounding_mode = get_option(cx, o, "roundingMode", &ROUNDING_MODES, Some("halfExpand"))?.unwrap();
        let rounding_priority =
            get_option(cx, o, "roundingPriority", &["auto", "morePrecision", "lessPrecision"], Some("auto"))?.unwrap();
        let trailing_zero_display =
            get_option(cx, o, "trailingZeroDisplay", &["auto", "stripIfInteger"], Some("auto"))?.unwrap();

        let has_sd = !mnsd.is_undefined() || !mxsd.is_undefined();
        let has_fd = !mnfd.is_undefined() || !mxfd.is_undefined();

        let need_sd = has_sd || rounding_priority != "auto";
        let need_fd = (!has_sd && (has_fd || notation != "compact")) || rounding_priority != "auto";

        let mut parsed_mnfd = min_default;
        let mut parsed_mxfd = max_default;
        if has_fd {
            let mn = if mnfd.is_undefined() {
                None
            } else {
                let n = cx.to_number(mnfd)?;
                if !(0.0..=100.0).contains(&n) {
                    return Err(cx.vm.range_error("minimumFractionDigits value is out of range"));
                }
                Some(n.floor() as u32)
            };
            let mx = if mxfd.is_undefined() {
                None
            } else {
                let n = cx.to_number(mxfd)?;
                if !(0.0..=100.0).contains(&n) {
                    return Err(cx.vm.range_error("maximumFractionDigits value is out of range"));
                }
                Some(n.floor() as u32)
            };
            let mn_final = mn.unwrap_or_else(|| min_default.min(mx.unwrap_or(min_default)));
            let mx_final = mx.unwrap_or_else(|| max_default.max(mn_final));
            if mn_final > mx_final {
                return Err(cx.vm.range_error("maximumFractionDigits value is out of range"));
            }
            parsed_mnfd = mn_final;
            parsed_mxfd = mx_final;
        }

        let mut parsed_sd: Option<(u32, u32)> = None;
        if has_sd {
            let mn = if mnsd.is_undefined() {
                1
            } else {
                let n = cx.to_number(mnsd)?;
                if !(1.0..=21.0).contains(&n) {
                    return Err(cx.vm.range_error("minimumSignificantDigits value is out of range"));
                }
                n.floor() as u32
            };
            let mx = if mxsd.is_undefined() {
                21
            } else {
                let n = cx.to_number(mxsd)?;
                if !(1.0..=21.0).contains(&n) {
                    return Err(cx.vm.range_error("maximumSignificantDigits value is out of range"));
                }
                n.floor() as u32
            };
            if mn > mx {
                return Err(cx.vm.range_error("maximumSignificantDigits value is out of range"));
            }
            parsed_sd = Some((mn, mx));
        }

        self.rounding_increment = rounding_increment;
        self.rounding_mode = rounding_mode;
        self.rounding_priority = rounding_priority;
        self.trailing_zero_display = trailing_zero_display;

        if rounding_increment != 1 {
            if has_sd || rounding_priority != "auto" || (notation == "compact" && !has_fd) {
                return Err(cx.vm.type_error("roundingIncrement cannot be combined with significant digits or compact default"));
            }
            if parsed_mnfd != parsed_mxfd {
                return Err(cx.vm.range_error("roundingIncrement requires minimumFractionDigits == maximumFractionDigits"));
            }
        }

        if has_sd && has_fd && rounding_priority != "auto" {
            self.min_frac = parsed_mnfd;
            self.max_frac = parsed_mxfd;
            self.significant = parsed_sd;
            self.rounding_type = if rounding_priority == "morePrecision" {
                RoundingType::MorePrecision
            } else {
                RoundingType::LessPrecision
            };
        } else if has_sd {
            self.significant = parsed_sd;
            self.rounding_type = RoundingType::SignificantDigits;
            if need_fd {
                self.min_frac = parsed_mnfd;
                self.max_frac = parsed_mxfd;
            }
        } else if has_fd {
            self.min_frac = parsed_mnfd;
            self.max_frac = parsed_mxfd;
            self.significant = None;
            self.rounding_type = RoundingType::FractionDigits;
            if need_sd && rounding_priority != "auto" {
                self.significant = Some((1, 21));
                self.rounding_type = if rounding_priority == "morePrecision" {
                    RoundingType::MorePrecision
                } else {
                    RoundingType::LessPrecision
                };
            }
        } else if notation == "compact" {
            self.min_frac = 0;
            self.max_frac = 0;
            self.significant = Some((1, 2));
            self.rounding_type = RoundingType::MorePrecision;
        } else {
            self.min_frac = min_default;
            self.max_frac = max_default;
            self.significant = None;
            self.rounding_type = RoundingType::FractionDigits;
            if rounding_priority != "auto" {
                self.significant = Some((1, 21));
                self.rounding_type = if rounding_priority == "morePrecision" {
                    RoundingType::MorePrecision
                } else {
                    RoundingType::LessPrecision
                };
            }
        }
        Ok(())
    }

    /// Populates `resolvedOptions()`. `full` is true for `NumberFormat`, false for `PluralRules`.
    pub(crate) fn resolved(&self, vm: &mut Vm, props: &mut Props, full: bool) {
        self.resolved_with_mid(vm, props, full, None);
    }

    pub(crate) fn resolved_with_mid(
        &self,
        vm: &mut Vm,
        props: &mut Props,
        full: bool,
        mid: Option<(&'static str, JsValue)>,
    ) {
        let num = |n: u32| JsValue::from_i32(n as i32);
        if full {
            props.push(("numberingSystem", vm.new_string(&self.numbering_system)));
            props.push(("style", vm.new_string(self.style)));
            if self.style == "currency" {
                props.push(("currency", vm.new_string(self.currency_code())));
                props.push(("currencyDisplay", vm.new_string(self.currency_display)));
                props.push(("currencySign", vm.new_string(self.currency_sign)));
            }
            if let Some(unit) = self.unit {
                props.push(("unit", vm.new_string(&super::unit::identifier(unit))));
                props.push(("unitDisplay", vm.new_string(self.unit_display)));
            }
        }
        props.push(("minimumIntegerDigits", num(self.min_int)));
        match self.rounding_type {
            RoundingType::FractionDigits => {
                props.push(("minimumFractionDigits", num(self.min_frac)));
                props.push(("maximumFractionDigits", num(self.max_frac)));
            }
            RoundingType::SignificantDigits => {
                let (mn, mx) = self.significant.unwrap_or((1, 21));
                props.push(("minimumSignificantDigits", num(mn)));
                props.push(("maximumSignificantDigits", num(mx)));
            }
            RoundingType::MorePrecision | RoundingType::LessPrecision => {
                props.push(("minimumFractionDigits", num(self.min_frac)));
                props.push(("maximumFractionDigits", num(self.max_frac)));
                let (mn, mx) = self.significant.unwrap_or((1, 21));
                props.push(("minimumSignificantDigits", num(mn)));
                props.push(("maximumSignificantDigits", num(mx)));
            }
        }
        if let Some(m) = mid {
            props.push(m);
        }
        if full {
            let grouping = if self.grouping == "false" {
                JsValue::FALSE
            } else {
                vm.new_string(self.grouping)
            };
            props.push(("useGrouping", grouping));
            props.push(("notation", vm.new_string(self.notation)));
            if self.notation == "compact" {
                props.push(("compactDisplay", vm.new_string(self.compact_display)));
            }
            props.push(("signDisplay", vm.new_string(self.sign_display)));
        }
        props.push(("roundingIncrement", num(self.rounding_increment)));
        props.push(("roundingMode", vm.new_string(self.rounding_mode)));
        props.push(("roundingPriority", vm.new_string(match self.rounding_type {
            RoundingType::MorePrecision => "morePrecision",
            RoundingType::LessPrecision => "lessPrecision",
            _ => "auto",
        })));
        props.push(("trailingZeroDisplay", vm.new_string(self.trailing_zero_display)));
    }
}

/// The digits a locale writes numbers with unless asked otherwise.
pub(crate) fn default_numbering_system(data_locale: &str) -> &'static str {
    let (language, region) = data_locale.split_once('-').unwrap_or((data_locale, ""));
    match (language, region) {
        // Languages without tables.
        ("as" | "bn", _) => "beng",
        ("mr" | "ne", _) => "deva",
        ("my", _) => "mymr",
        ("ps", _) | ("pa", "PK" | "Arab" | "Arab-PK") | ("ur", "IN") | ("uz", "AF" | "Arab" | "Arab-AF") => "arabext",
        _ => locales::find(data_locale).number("ns").unwrap_or("latn"),
    }
}

/// Resolves `numberingSystem` option + `-u-nu-` extension + locale default.
pub(crate) fn resolve_numbering_system(
    cx: &mut JsContext<'_>,
    requested: &[String],
    o: Option<ObjId>,
) -> JsResult<(String, String, String)> {
    let opt_nu = super::unicode_type_option(cx, o, "numberingSystem")?;
    let valid_opt = opt_nu.as_deref().filter(|s| numbering_zero(s).is_some());
    let res = resolve_formatter_locale(cx.vm.default_locale, requested, &[("nu", valid_opt, |s| numbering_zero(s).is_some())]);
    let ns = res.numbering_system();
    Ok((res.locale, res.data_locale, ns))
}

/// ECMA-402 §15.1.1 `InitializeNumberFormat`.
pub(crate) fn options_with_locales(
    cx: &mut JsContext<'_>,
    requested: &[String],
    o: Option<ObjId>,
) -> JsResult<NumberFormat> {
    let (locale, data_locale, ns) = resolve_numbering_system(cx, requested, o)?;
    let mut format = NumberFormat::decimal_default(locale, data_locale, ns);

    format.style = get_option(cx, o, "style", &["decimal", "percent", "currency", "unit"], Some("decimal"))?.unwrap();
    let code = option_value(cx, o, "currency")?;
    if !code.is_undefined() {
        let text = cx.to_string(code)?;
        if text.len() != 3 || !text.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(cx.vm.range_error("Invalid currency code"));
        }
        format.currency.copy_from_slice(text.to_ascii_uppercase().as_bytes());
    }
    if code.is_undefined() && format.style == "currency" {
        return Err(cx.vm.type_error("The currency style requires a currency code"));
    }
    let display = ["code", "symbol", "narrowSymbol", "name"];
    format.currency_display = get_option(cx, o, "currencyDisplay", &display, Some("symbol"))?.unwrap();
    format.currency_sign = get_option(cx, o, "currencySign", &["standard", "accounting"], Some("standard"))?.unwrap();
    let unit = option_value(cx, o, "unit")?;
    if !unit.is_undefined() {
        let text = cx.to_string(unit)?;
        let Some(u) = super::unit::parse(&text) else {
            return Err(cx.vm.range_error("Invalid unit identifier"));
        };
        if format.style == "unit" {
            format.unit = Some(u);
        }
    }
    if unit.is_undefined() && format.style == "unit" {
        return Err(cx.vm.type_error("The unit style requires a unit"));
    }
    format.unit_display = get_option(cx, o, "unitDisplay", &["short", "narrow", "long"], Some("short"))?.unwrap();

    let notations = ["standard", "scientific", "engineering", "compact"];
    format.notation = get_option(cx, o, "notation", &notations, Some("standard"))?.unwrap();
    let (min_default, max_default) = match (format.style, format.notation) {
        ("currency", "standard") => {
            let c = format.currency_code();
            let minor = FRACTION_DIGITS.iter().find(|(_, codes)| codes.split(' ').any(|code| code == c)).map_or(2, |(d, _)| *d);
            (minor, minor)
        }
        ("percent", _) => (0, 0),
        _ => (0, 3),
    };
    format.set_digits(cx, o, min_default, max_default, format.notation)?;
    format.compact_display = get_option(cx, o, "compactDisplay", &["short", "long"], Some("short"))?.unwrap();

    let default_grouping = if format.notation == "compact" { "min2" } else { "auto" };
    let grouping = option_value(cx, o, "useGrouping")?;
    format.grouping = if grouping.is_undefined() {
        default_grouping
    } else if grouping == JsValue::TRUE {
        "always"
    } else if grouping == JsValue::FALSE || !cx.vm.truthy(grouping) {
        "false"
    } else {
        match &*cx.to_string(grouping)? {
            "true" | "false" => default_grouping,
            "min2" => "min2",
            "auto" => "auto",
            "always" => "always",
            _ => return Err(cx.vm.range_error("Invalid value for option useGrouping")),
        }
    };
    let signs = ["auto", "never", "always", "exceptZero", "negative"];
    format.sign_display = get_option(cx, o, "signDisplay", &signs, Some("auto"))?.unwrap();
    Ok(format)
}

/// Computes rounded `(int_digits, frac_digits, rounded_decimal)` for `val` per `nf`'s digit options.
pub(crate) fn format_decimal_digits(nf: &NumberFormat, val: &Decimal) -> (String, String, Decimal) {
    let strip = nf.trailing_zero_display == "stripIfInteger";
    match nf.rounding_type {
        RoundingType::FractionDigits => {
            let mut d = val.clone();
            d.round_to_increment(i64::from(nf.max_frac), nf.rounding_increment, nf.rounding_mode);
            let (i, f) = d.render(nf.min_int as usize, i64::from(nf.min_frac), strip);
            (i, f, d)
        }
        RoundingType::SignificantDigits => {
            let (mn, mx) = nf.significant.unwrap_or((1, 21));
            let mut d = val.clone();
            d.round_digits(i64::from(mx), nf.rounding_mode);
            let min_f = (i64::from(mn) - if d.is_zero() { 1 } else { d.exp }).max(0);
            let (i, f) = d.render(nf.min_int as usize, min_f, strip);
            (i, f, d)
        }
        RoundingType::MorePrecision | RoundingType::LessPrecision => {
            let (mn_s, mx_s) = nf.significant.unwrap_or((1, 21));
            let mut d_fd = val.clone();
            d_fd.round_to_increment(i64::from(nf.max_frac), 1, nf.rounding_mode);
            let mag_fd = -(i64::from(nf.max_frac));

            let mut d_sd = val.clone();
            d_sd.round_digits(i64::from(mx_s), nf.rounding_mode);
            let sd_exp = if d_sd.is_zero() { 0 } else { d_sd.exp - 1 };
            let mag_sd = sd_exp - i64::from(mx_s) + 1;

            let use_sd = match nf.rounding_type {
                RoundingType::MorePrecision => mag_sd < mag_fd,
                RoundingType::LessPrecision => mag_sd > mag_fd,
                _ => false,
            };
            if use_sd {
                let min_f = (i64::from(mn_s) - if d_sd.is_zero() { 1 } else { d_sd.exp }).max(0);
                let (i, f) = d_sd.render(nf.min_int as usize, min_f, strip);
                (i, f, d_sd)
            } else {
                let (i, f) = d_fd.render(nf.min_int as usize, i64::from(nf.min_frac), strip);
                (i, f, d_fd)
            }
        }
    }
}

/// A number brought to its notation and rounded: the digits shown and the power of ten taken out.
pub(crate) struct Scaled {
    pub int: String,
    pub frac: String,
    pub rounded: Decimal,
    pub exponent: i64,
    /// The power of ten the compact form was chosen for.
    power: i64,
}

/// The compact form for numbers from `10^power`: the pattern for `category`, or for exactly one where
/// the locale has a word of its own, with a `0` for each integer digit it shows. A lone `0` leaves the
/// number as it is.
fn compact_pattern(nf: &NumberFormat, power: i64, category: &str, exactly_one: bool) -> Option<&'static str> {
    let table = if nf.style == "currency" && nf.currency_display != "name" {
        "kc"
    } else if nf.compact_display == "long" {
        "kl"
    } else {
        "ks"
    };
    let forms = nf.tables.number(table)?;
    let at = usize::try_from(power - 3).ok()?.min(forms.split('|').count() - 1);
    let entry = |forms: &'static str| forms.split('|').nth(at).filter(|form| !form.is_empty());
    let own = |kind: &str| nf.tables.number(&format!("{table}.{kind}")).and_then(entry);
    let special = if exactly_one { own("1") } else { None };
    special.or_else(|| own(category)).or_else(|| entry(forms)).filter(|form| *form != "0")
}

/// The last power of ten a compact form has a word of its own for.
fn last_compact_power(nf: &NumberFormat) -> i64 {
    nf.tables.number("ks").map_or(0, |forms| forms.split('|').count() as i64 + 2)
}

/// The power of ten the notation of `nf` takes out of a number in `10^power..10^(power + 1)`.
fn notation_exponent(nf: &NumberFormat, power: i64) -> i64 {
    match nf.notation {
        "scientific" => power,
        "engineering" => power.div_euclid(3) * 3,
        "compact" => compact_pattern(nf, power, "other", false).map_or(0, |form| {
            power.min(last_compact_power(nf)) + 1 - form.bytes().filter(|&b| b == b'0').count() as i64
        }),
        _ => 0,
    }
}

/// Scales and rounds `value`. Rounding up to the next power of ten can call for another form.
pub(crate) fn scale(nf: &NumberFormat, value: &Decimal) -> Scaled {
    let mut power = value.exp - 1;
    loop {
        let exponent = if value.is_zero() { 0 } else { notation_exponent(nf, power) };
        let mut scaled = value.clone();
        scaled.exp -= exponent;
        let (int, frac, rounded) = format_decimal_digits(nf, &scaled);
        if !rounded.is_zero() && rounded.exp + exponent - 1 > power && nf.notation != "standard" {
            power = rounded.exp + exponent - 1;
            continue;
        }
        return Scaled { int, frac, rounded, exponent, power };
    }
}

/// A formatted number in layers. A range writes what its ends have in common once, from outside in.
#[derive(Default)]
pub(super) struct Layers {
    pub before: Vec<(Part, String)>,
    pub prefix: Vec<(Part, String)>,
    pub number: Vec<(Part, String)>,
    pub suffix: Vec<(Part, String)>,
    pub after: Vec<(Part, String)>,
    pub exponent: bool,
    /// Whether the number is below zero, or rounded from below to it, shown or not.
    pub negative: bool,
    /// The plural category of the number.
    pub category: &'static str,
}

pub(crate) fn format_math_val(nf: &NumberFormat, mv: &MathVal) -> Vec<(Part, String)> {
    all_parts(nf, layers(nf, mv))
}

/// `mv` with the sign for a number that is only about right.
pub(super) fn format_approximately(nf: &NumberFormat, mv: &MathVal) -> Vec<(Part, String)> {
    all_parts(nf, signed_layers(nf, mv, true))
}

fn all_parts(nf: &NumberFormat, mut layers: Layers) -> Vec<(Part, String)> {
    outer_layer(nf, &mut layers, None);
    let Layers { mut before, prefix, number, suffix, after, .. } = layers;
    for (kind, text) in prefix.into_iter().chain(number).chain(suffix).chain(after) {
        match before.last_mut() {
            Some(("literal", last)) if kind == "literal" => last.push_str(&text),
            _ => before.push((kind, text)),
        }
    }
    before
}

fn is_mark(c: char) -> bool {
    matches!(c, '\u{200e}' | '\u{200f}' | '\u{61c}')
}

/// Adds a piece of pattern text as `kind`, with the space and direction marks around it as literals.
fn push_text(parts: &mut Vec<(Part, String)>, text: &str, kind: Part) {
    let edge = |c: char| c.is_whitespace() || is_mark(c);
    let inner = text.trim_matches(edge);
    let mut literal = |text: &str| {
        if !text.is_empty() {
            parts.push(("literal", text.into()));
        }
    };
    if inner.is_empty() {
        return literal(text);
    }
    let start = text.len() - text.trim_start_matches(edge).len();
    literal(&text[..start]);
    parts.push((kind, inner.into()));
    let end = start + inner.len();
    if end < text.len() {
        parts.push(("literal", text[end..].into()));
    }
}

impl NumberFormat {
    /// A number pattern or symbol row, preferring the one for the digits in use.
    fn row(&self, key: &str) -> Option<&'static str> {
        let native = if self.numbering_system == "latn" {
            None
        } else {
            self.tables.number(&format!("{key}:{}", self.numbering_system))
        };
        native.or_else(|| self.tables.number(key))
    }

    /// The symbols in the order decimal, group, minus, plus, percent, NaN, infinity, exponent.
    fn symbols(&self) -> [&'static str; 8] {
        let row = match self.numbering_system.as_str() {
            // Arabic digits bring their own separators to languages that do not use them.
            "arab" => self.tables.number("sym:arab").or_else(|| locales::find("ar").number("sym:arab")),
            "arabext" => self.tables.number("sym:arabext").or_else(|| locales::find("fa").number("sym:arabext")),
            _ => None,
        };
        let own = self.tables.number("sym").unwrap_or(".|,|-|+|%|NaN|∞|E");
        let mut out = [""; 8];
        for (slot, text) in out.iter_mut().zip(row.unwrap_or(own).split('|')) {
            *slot = text;
        }
        if row.is_some() {
            for at in [5, 6] {
                out[at] = own.split('|').nth(at).unwrap_or(out[at]);
            }
        } else if self.style == "currency" {
            // Some locales write amounts of money with other separators.
            for (slot, text) in out.iter_mut().zip(self.tables.number("symc").unwrap_or("").split('|')) {
                if !text.is_empty() {
                    *slot = text;
                }
            }
        }
        out
    }

    /// The pattern of a style with a sign: `Some(true)` is minus, `Some(false)` plus.
    fn signed_pattern(&self, style: &str, sign: Option<bool>) -> String {
        let plain = match style {
            "dec" => "#",
            "acc" => self.row("acc").or_else(|| self.row("cur")).unwrap_or("¤#"),
            _ => self.row(style).unwrap_or("#"),
        };
        let Some(negative) = sign else { return plain.into() };
        let minus = match (self.row(&format!("{style}-")), style) {
            (Some(pattern), _) => pattern.into(),
            (None, "acc") => self.row("cur-").map_or_else(|| format!("-{plain}"), String::from),
            _ => format!("-{plain}"),
        };
        if negative {
            return minus;
        }
        match self.row(&format!("{style}+")) {
            Some(pattern) => pattern.into(),
            None if minus.contains('-') => minus.replacen('-', "+", 1),
            None => format!("+{plain}"),
        }
    }

    /// The text standing for `¤`.
    fn currency_text(&self) -> String {
        let code = self.currency_code();
        let row = self.tables.currency(code).unwrap_or("");
        let field = |at: usize| row.split('|').nth(at).filter(|text| !text.is_empty());
        match self.currency_display {
            "code" => None,
            "narrowSymbol" => field(1).or_else(|| field(0)),
            _ => field(0),
        }
        .unwrap_or(code)
        .into()
    }

    /// Whether amounts are written as accountants do. Without a sign there is nothing to write their way.
    fn accounts(&self) -> bool {
        self.currency_sign == "accounting" && self.sign_display != "never"
    }

    /// Whether the number is written with the percent sign of its numbering system, as percentages are,
    /// and so are units of percent that are not spelled out, whatever they are per.
    fn signs_percent(&self) -> bool {
        let unit = self.unit_display != "long" && self.unit.is_some_and(|unit| super::unit::identifier((unit.0, None)) == "percent");
        self.notation != "compact" && (self.style == "percent" || unit)
    }

    /// Whether the currency's sign is written along with its name, as Turkish does for the lira and
    /// Turkey for every currency.
    fn names_and_signs_currency(&self) -> bool {
        self.notation != "compact" && (self.data_locale == "tr-TR" || (self.tables.tag == "tr" && self.currency == *b"TRY"))
    }

    /// The name of the currency for an amount of plural `category`.
    fn currency_name(&self, category: &str) -> String {
        let code = self.currency_code();
        let Some(row) = self.tables.currency(code) else { return code.into() };
        let mut fields = row.splitn(4, '|').skip(2);
        let name = fields.next().filter(|text| !text.is_empty()).unwrap_or(code);
        let Some(forms) = fields.next() else { return name.into() };
        let form = locales::form(forms, super::plural::category_index(self.tables.language(), category));
        if form.is_empty() { name.into() } else { form.into() }
    }
}

/// The digits, sign, and the signs and words that belong to them, without unit or currency names.
pub(super) fn layers(nf: &NumberFormat, mv: &MathVal) -> Layers {
    signed_layers(nf, mv, false)
}

fn signed_layers(nf: &NumberFormat, mv: &MathVal, approximately: bool) -> Layers {
    let [decimal, group, minus, plus, percent, nan, infinity, exp_sep] = nf.symbols();
    let tr = |s: &str| transliterate_digits(s, &nf.numbering_system);
    let mut number: Vec<(Part, String)> = Vec::new();
    let (mut zero, mut negative, mut category) = (false, false, "other");
    let mut compact = None;
    match mv {
        MathVal::NaN => {
            zero = true;
            number.push(("nan", nan.into()));
        }
        MathVal::Infinity { negative: neg } => {
            negative = *neg;
            number.push(("infinity", infinity.into()));
        }
        MathVal::Finite(value) => {
            let mut value = value.clone();
            negative = value.negative;
            if nf.style == "percent" && !value.is_zero() {
                value.exp += 2;
            }
            let Scaled { int, frac, rounded, exponent, power } = scale(nf, &value);
            zero = rounded.is_zero();
            let power_shown = if nf.notation == "standard" { 0 } else { exponent };
            category = super::plural::classify(nf.tables.language(), false, &int, &frac, power_shown);
            if nf.notation == "compact" && !zero {
                // The word goes by the digits shown, what follows it by the number it stands for.
                let shown = super::plural::classify(nf.tables.language(), false, &int, &frac, 0);
                let one = !negative && int == "1" && frac.bytes().all(|digit| digit == b'0');
                compact = compact_pattern(nf, power, shown, one);
            }
            push_integer(nf, &mut number, &int, group);
            if !frac.is_empty() {
                number.push(("decimal", decimal.into()));
                number.push(("fraction", tr(&frac)));
            }
            if matches!(nf.notation, "scientific" | "engineering") {
                number.push(("exponentSeparator", exp_sep.into()));
                if exponent < 0 {
                    // The minus brings its direction mark along.
                    let signed = nf.signed_pattern("dec", Some(true));
                    let before = signed.split('-').next().unwrap_or("");
                    let mark: String = before.chars().filter(|c| is_mark(*c)).collect();
                    if !mark.is_empty() {
                        number.push(("literal", mark));
                    }
                    number.push(("exponentMinusSign", minus.into()));
                }
                number.push(("exponentInteger", tr(&exponent.abs().to_string())));
            }
        }
    }
    let sign = match nf.sign_display {
        "never" => None,
        "always" => Some(negative),
        "exceptZero" => (!zero).then_some(negative),
        "negative" => (negative && !zero).then_some(true),
        _ => negative.then_some(true),
    };

    // Around the number: the currency or percent sign with the sign, and inside them the compact word.
    let symbol_currency = nf.style == "currency" && (nf.currency_display != "name" || nf.names_and_signs_currency());
    let form = compact.map(|form| form.replace("00", "0").replace("00", "0").replacen('0', "#", 1));
    let signed = |style: &str| {
        if approximately { approximate_pattern(&nf.signed_pattern(style, sign.or(Some(false))), sign.is_some()) } else { nf.signed_pattern(style, sign) }
    };
    let pattern = if symbol_currency {
        match form {
            Some(form) => signed("dec").replace('#', &form),
            None => signed(if nf.accounts() { "acc" } else { "cur" }),
        }
    } else {
        let outer = signed(if nf.signs_percent() { "pct" } else { "dec" });
        form.map_or(outer.clone(), |form| outer.replace('#', &form))
    };
    let currency = if symbol_currency { nf.currency_text() } else { String::new() };
    let digit_edge = |part: Option<&(Part, String)>| part.is_some_and(|(kind, _)| !matches!(*kind, "nan" | "infinity"));
    // A currency that ends in a letter does not touch the digits.
    let spaced = |edge: Option<char>| edge.is_some_and(|c| !c.is_whitespace() && !is_symbol(c));
    let (left, right) = pattern.split_once('#').unwrap_or_else(|| {
        // Some words say the number themselves.
        number.clear();
        ("", &pattern)
    });
    let mut prefix = Vec::new();
    let mut suffix = Vec::new();
    for (text, out, before) in [(left, &mut prefix, true), (right, &mut suffix, false)] {
        let mut rest = text;
        while !rest.is_empty() {
            let at = rest.find(['-', '+', '%', '¤', '~']).unwrap_or(rest.len());
            if at > 0 {
                // Letters in a pattern are the compact word; anything else is punctuation.
                let kind = if compact.is_some() && rest[..at].contains(char::is_alphabetic) { "compact" } else { "literal" };
                push_text(out, &rest[..at], kind);
                rest = &rest[at..];
                continue;
            }
            let Some(sign) = rest.chars().next() else { break };
            rest = &rest[sign.len_utf8()..];
            match sign {
                '-' => out.push(("minusSign", minus.into())),
                '+' => out.push(("plusSign", plus.into())),
                '~' => out.push(("approximatelySign", nf.tables.number("apx").unwrap_or("~").into())),
                '%' => out.push((if nf.unit.is_some() { "unit" } else { "percentSign" }, percent.into())),
                _ => {
                    if !before && text.starts_with('¤') && out.is_empty() && spaced(currency.chars().next()) && digit_edge(number.last()) {
                        out.push(("literal", "\u{a0}".into()));
                    }
                    push_text(out, &currency, "currency");
                    if before && rest.is_empty() && spaced(currency.chars().next_back()) && digit_edge(number.first()) {
                        out.push(("literal", "\u{a0}".into()));
                    }
                }
            }
        }
    }
    let exponent = number.iter().any(|part| part.0 == "exponentSeparator");
    Layers { prefix, number, suffix, exponent, negative, category, ..Layers::default() }
}

/// `pattern` with `~` before its sign and the direction mark the sign brings, or in place of a sign
/// that is not `shown`. Accountants' brackets leave no room for one.
fn approximate_pattern(pattern: &str, shown: bool) -> String {
    let Some(at) = pattern.find(['-', '+']) else { return pattern.into() };
    let start = pattern[..at].char_indices().next_back().filter(|(_, c)| is_mark(*c)).map_or(at, |(start, _)| start);
    format!("{}~{}", &pattern[..start], &pattern[if shown { start } else { at + 1 }..])
}

/// Whether `c` is a symbol, such as a currency sign, rather than a letter or a full stop.
fn is_symbol(c: char) -> bool {
    matches!(c, '$' | '+' | '<'..='>' | '^' | '`' | '|' | '~' | '¢'..='¦' | '¨' | '©' | '¬' | '®'..='±' | '´' | '¸' | '×' | '÷'
        | '֏' | '؋' | '৲' | '৳' | '৻' | '૱' | '௹' | '฿' | '៛' | '\u{20a0}'..='\u{20cf}' | '﷼' | '﹩' | '＄' | '￠'..='￦')
}

/// Writes the integer digits in groups.
fn push_integer(nf: &NumberFormat, number: &mut Vec<(Part, String)>, int: &str, group: &str) {
    let tr = |s: &str| transliterate_digits(s, &nf.numbering_system);
    let locale_minimum = if nf.tables.number("min") == Some("2") { 5 } else { 4 };
    let min_digits = match nf.grouping {
        "false" => usize::MAX,
        "always" => 4,
        "min2" => 5,
        "auto" if nf.notation == "compact" => 5,
        _ => locale_minimum,
    };
    if int.len() < min_digits {
        number.push(("integer", tr(int)));
        return;
    }
    // The last group has three digits; South Asian languages go on in pairs.
    let accounts = nf.style == "currency" && nf.accounts();
    let pairs = accounts.then(|| nf.tables.number("inda")).flatten().or_else(|| nf.tables.number("ind"));
    let step = if pairs == Some("2") { 2 } else { 3 };
    let tail = int.len() - 3;
    let mut at = (tail - 1) % step + 1;
    number.push(("integer", tr(&int[..at])));
    while at < int.len() {
        let end = if at < tail { at + step } else { int.len() };
        number.push(("group", group.into()));
        number.push(("integer", tr(&int[at..end])));
        at = end;
    }
}

/// Adds the unit or the currency name. `category` is the plural category of a whole range.
pub(super) fn outer_layer(nf: &NumberFormat, layers: &mut Layers, category: Option<&'static str>) {
    let category = category.unwrap_or(layers.category);
    let index = super::plural::category_index(nf.tables.language(), category);
    // In compact notation a percentage is a unit like any other.
    let percent = if nf.style == "percent" { super::unit::parse("percent") } else { None };
    let (pattern, kind, name) = if nf.signs_percent() {
        return;
    } else if let Some(unit) = percent.or(nf.unit) {
        let display = if percent.is_some() { "short" } else { nf.unit_display };
        (super::unit::pattern(nf.tables, unit, display, index), "unit", String::new())
    } else if nf.style == "currency" && nf.currency_display == "name" {
        let pattern = locales::form(nf.tables.number("cnm").unwrap_or("# ¤"), index);
        (if pattern.is_empty() { "# ¤" } else { pattern }.into(), "currency", nf.currency_name(category))
    } else {
        return;
    };
    let Some((left, right)) = pattern.split_once('#') else {
        // The words for one and two of a unit can stand for the number and its sign.
        let words = &mut layers.number;
        words.clear();
        push_text(words, &pattern, kind);
        layers.prefix.clear();
        layers.suffix.clear();
        return;
    };
    push_text(&mut layers.before, &left.replace('¤', &name), kind);
    push_text(&mut layers.after, &right.replace('¤', &name), kind);
}

fn format<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::Number(nf) = this_data(cx, this, NUMBER)? else { unreachable!() };
    let mv = to_intl_math_value(cx, arg(args, 0))?;
    Ok(parts_result(cx.vm, &format_math_val(&nf, &mv), PARTS, None))
}

/// `Number.prototype.toLocaleString` and `BigInt.prototype.toLocaleString`.
pub(in crate::builtins) fn to_locale_string(cx: &mut JsContext<'_>, value: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let requested = super::locale_list(cx, arg(args, 0))?;
    let o = super::options_object(cx, arg(args, 1), false)?;
    super::get_option(cx, o, "localeMatcher", &["lookup", "best fit"], None)?;
    let nf = options_with_locales(cx, &requested, o)?;
    let mv = to_intl_math_value(cx, value)?;
    Ok(parts_result(cx.vm, &format_math_val(&nf, &mv), false, None))
}
