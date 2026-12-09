//! `Intl.NumberFormat` (ECMA-402 §15 + NumberFormat V3):
//! exact decimal rounding (all 9 modes, all 15 increments, `roundingPriority`,
//! `trailingZeroDisplay`), numbering-system digit transliteration, and multi-locale patterns.

use super::data::{number_symbols, numbering_digits, transliterate_digits};
use super::locale_tag::{is_valid_unicode_type, resolve_locale};
use super::number_dec::{to_intl_math_value, Decimal, MathVal};
use super::{
    get_number_option, get_option, option_value, parts_result, unwrap_legacy_this, IntlData, Part,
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
}

const VALID_INCREMENTS: [u32; 15] = [1, 2, 5, 10, 20, 25, 50, 100, 200, 250, 500, 1000, 2000, 2500, 5000];
const ROUNDING_MODES: [&str; 9] = [
    "ceil", "floor", "expand", "trunc", "halfCeil", "halfFloor", "halfExpand", "halfTrunc", "halfEven",
];

/// Code, symbol, narrow symbol, singular and plural name (CLDR `en`).
const CURRENCIES: &[(&str, &str, &str, &str, &str)] = &[
    ("USD", "$", "$", "US dollar", "US dollars"),
    ("EUR", "€", "€", "euro", "euros"),
    ("GBP", "£", "£", "British pound", "British pounds"),
    ("JPY", "¥", "¥", "Japanese yen", "Japanese yen"),
    ("CNY", "CN¥", "¥", "Chinese yuan", "Chinese yuan"),
    ("INR", "₹", "₹", "Indian rupee", "Indian rupees"),
    ("KRW", "₩", "₩", "South Korean won", "South Korean won"),
    ("CAD", "CA$", "$", "Canadian dollar", "Canadian dollars"),
    ("AUD", "A$", "$", "Australian dollar", "Australian dollars"),
    ("MXN", "MX$", "$", "Mexican peso", "Mexican pesos"),
    ("BRL", "R$", "R$", "Brazilian real", "Brazilian reals"),
    ("NZD", "NZ$", "$", "New Zealand dollar", "New Zealand dollars"),
    ("HKD", "HK$", "$", "Hong Kong dollar", "Hong Kong dollars"),
    ("TWD", "NT$", "$", "New Taiwan dollar", "New Taiwan dollars"),
    ("ILS", "₪", "₪", "Israeli new shekel", "Israeli new shekels"),
    ("VND", "₫", "₫", "Vietnamese dong", "Vietnamese dong"),
    ("PHP", "₱", "₱", "Philippine peso", "Philippine pesos"),
    ("CHF", "CHF", "CHF", "Swiss franc", "Swiss francs"),
    ("SEK", "SEK", "kr", "Swedish krona", "Swedish kronor"),
    ("NOK", "NOK", "kr", "Norwegian krone", "Norwegian kroner"),
    ("DKK", "DKK", "kr", "Danish krone", "Danish kroner"),
    ("PLN", "PLN", "zł", "Polish zloty", "Polish zlotys"),
];

const MINOR_UNITS: &[(&str, u32)] = &[
    ("BIF", 0), ("CLP", 0), ("DJF", 0), ("GNF", 0), ("ISK", 0), ("JPY", 0), ("KMF", 0), ("KRW", 0), ("PYG", 0),
    ("RWF", 0), ("UGX", 0), ("VND", 0), ("VUV", 0), ("XAF", 0), ("XOF", 0), ("XPF", 0), ("BHD", 3), ("IQD", 3),
    ("JOD", 3), ("KWD", 3), ("LYD", 3), ("OMR", 3), ("TND", 3), ("CLF", 4), ("UYW", 4),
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
                if self.rounding_priority != "auto" {
                    let (mn, mx) = self.significant.unwrap_or((1, 21));
                    props.push(("minimumSignificantDigits", num(mn)));
                    props.push(("maximumSignificantDigits", num(mx)));
                }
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
        props.push(("roundingPriority", vm.new_string(self.rounding_priority)));
        props.push(("trailingZeroDisplay", vm.new_string(self.trailing_zero_display)));
    }
}

/// Resolves `numberingSystem` option + `-u-nu-` extension + locale default.
pub(crate) fn resolve_numbering_system(
    cx: &mut JsContext<'_>,
    requested: &[String],
    o: Option<ObjId>,
) -> JsResult<(String, String, String)> {
    let nu_val = option_value(cx, o, "numberingSystem")?;
    let opt_nu = if nu_val.is_undefined() {
        None
    } else {
        let s = cx.to_string(nu_val)?.to_string();
        if !is_valid_unicode_type(&s) {
            return Err(cx.vm.range_error("Invalid numberingSystem option"));
        }
        Some(s)
    };
    let valid_opt = opt_nu.as_deref().filter(|s| numbering_digits(s).is_some());
    let res = resolve_locale(requested, &[("nu", valid_opt, |s| numbering_digits(s).is_some())]);
    let default_ns = number_symbols(&res.data_locale).default_ns;
    let ns = res
        .ext
        .iter()
        .find(|(k, _)| *k == "nu")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| default_ns.to_string());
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
            let minor = MINOR_UNITS.iter().find(|(k, _)| *k == c).map_or(2, |(_, d)| *d);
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

/// Compact scale step & suffix for locale (`de`, `ja`, `ko`, `zh-TW`, `en`).
fn compact_info(lang: &str, region: &str, exp: i64, display: &str, is_one: bool) -> Option<(i64, &'static str, &'static str)> {
    // Returns `(divisor_exp, sep_literal, compact_text)`
    match (lang, region) {
        ("ja", _) => {
            let e = (exp / 4) * 4;
            if e < 4 { return None; }
            let e = e.min(12);
            let sym = match e { 4 => "万", 8 => "億", _ => "兆" };
            Some((e, "", sym))
        }
        ("ko", _) => {
            if exp < 3 { return None; }
            if exp == 3 { return Some((3, "", "천")); }
            let e = ((exp / 4) * 4).min(12);
            let sym = match e { 4 => "만", 8 => "억", _ => "조" };
            Some((e, "", sym))
        }
        ("zh", "TW" | "HK") => {
            let e = (exp / 4) * 4;
            if e < 4 { return None; }
            let e = e.min(12);
            let sym = match e { 4 => "萬", 8 => "億", _ => "兆" };
            Some((e, "", sym))
        }
        ("zh", _) => {
            let e = (exp / 4) * 4;
            if e < 4 { return None; }
            let e = e.min(12);
            let sym = match e { 4 => "万", 8 => "亿", _ => "万亿" };
            Some((e, "", sym))
        }
        ("de", _) => {
            let e = (exp / 3) * 3;
            let min_e = if display == "long" { 3 } else { 6 };
            if e < min_e { return None; }
            let e = e.min(12);
            let sep = if display == "long" { " " } else { "\u{a0}" };
            let sym = match (e, display, is_one) {
                (3, _, _) => "Tausend",
                (6, "short", _) => "Mio.",
                (9, "short", _) => "Mrd.",
                (12, "short", _) => "Bio.",
                (6, _, true) => "Million",
                (6, _, false) => "Millionen",
                (9, _, true) => "Milliarde",
                (9, _, false) => "Milliarden",
                (12, _, true) => "Billion",
                _ => "Billionen",
            };
            Some((e, sep, sym))
        }
        ("en", "IN") => {
            if exp < 3 { return None; }
            if exp < 5 {
                return Some((3, if display == "long" { " " } else { "" }, if display == "long" { "thousand" } else { "K" }));
            }
            if exp < 7 {
                return Some((5, if display == "long" { " " } else { "" }, if display == "long" { "lakh" } else { "L" }));
            }
            Some((7, if display == "long" { " " } else { "" }, if display == "long" { "crore" } else { "Cr" }))
        }
        _ => {
            let e = (exp / 3) * 3;
            if e < 3 { return None; }
            let e = e.min(12);
            let (short, long) = match e {
                3 => ("K", "thousand"),
                6 => ("M", "million"),
                9 => ("B", "billion"),
                _ => ("T", "trillion"),
            };
            if display == "long" {
                Some((e, " ", long))
            } else {
                Some((e, "", short))
            }
        }
    }
}

pub(super) struct Layers {
    pub prefix: Vec<(Part, String)>,
    pub number: Vec<(Part, String)>,
    pub suffix: Vec<(Part, String)>,
    pub outer: Vec<(Part, String)>,
    pub exponent: bool,
}

pub(crate) fn format_math_val(nf: &NumberFormat, mv: &MathVal) -> Vec<(Part, String)> {
    let Layers { mut prefix, number, suffix, outer, .. } = layers(nf, mv, false);
    prefix.extend(number.into_iter().chain(suffix).chain(outer));
    prefix
}

pub(super) fn layers(nf: &NumberFormat, mv: &MathVal, range: bool) -> Layers {
    let sym = number_symbols(&nf.data_locale);
    let mut base_parts = nf.data_locale.split('-');
    let lang = base_parts.next().unwrap_or("en");
    let region = base_parts.find(|p| p.len() == 2).unwrap_or("");
    let ns = nf.numbering_system.as_str();
    let tr = |s: &str| transliterate_digits(s, ns);

    let mut number: Vec<(Part, String)> = Vec::new();
    let mut suffix: Vec<(Part, String)> = Vec::new();
    let (mut zero, mut one, mut scaled, mut negative) = (false, false, false, false);
    let mut is_nan = false;

    match mv {
        MathVal::NaN => {
            is_nan = true;
            number.push(("nan", sym.nan.into()));
        }
        MathVal::Infinity { negative: neg } => {
            negative = *neg;
            number.push(("infinity", sym.infinity.into()));
        }
        MathVal::Finite(orig) => {
            let mut value = orig.clone();
            negative = value.negative;
            if nf.style == "percent" && !value.is_zero() {
                value.exp += 2;
            }
            let mut exponent: i64 = 0;
            let mut compact_suf: Option<(&'static str, &'static str)> = None;
            if nf.notation == "compact" && !value.is_zero() {
                let raw_exp = value.exp - 1;
                if let Some((div_e, sep, ctxt)) = compact_info(lang, region, raw_exp, nf.compact_display, false) {
                    exponent = div_e;
                    compact_suf = Some((sep, ctxt));
                    value.exp -= exponent;
                }
            } else if nf.notation == "scientific" && !value.is_zero() {
                exponent = value.exp - 1;
                value.exp -= exponent;
            } else if nf.notation == "engineering" && !value.is_zero() {
                exponent = (value.exp - 1).div_euclid(3) * 3;
                value.exp -= exponent;
            }

            let (mut int, mut frac, mut rounded) = format_decimal_digits(nf, &value);
            // Re-check carry to next power of 10 in scientific/engineering/compact
            if !rounded.is_zero() {
                if nf.notation == "scientific" && rounded.exp > 1 {
                    exponent += 1;
                    let mut v2 = value.clone();
                    v2.exp -= 1;
                    let r2 = format_decimal_digits(nf, &v2);
                    int = r2.0; frac = r2.1; rounded = r2.2;
                } else if nf.notation == "engineering" && rounded.exp > 3 {
                    exponent += 3;
                    let mut v2 = value.clone();
                    v2.exp -= 3;
                    let r2 = format_decimal_digits(nf, &v2);
                    int = r2.0; frac = r2.1; rounded = r2.2;
                } else if nf.notation == "compact" {
                    let eff_exp = exponent + rounded.exp - 1;
                    if let Some((new_e, sep, ctxt)) = compact_info(lang, region, eff_exp, nf.compact_display, false) {
                        if new_e > exponent {
                            let shift = new_e - exponent;
                            exponent = new_e;
                            let mut v2 = value.clone();
                            v2.exp -= shift;
                            let r2 = format_decimal_digits(nf, &v2);
                            int = r2.0; frac = r2.1; rounded = r2.2;
                            compact_suf = Some((sep, ctxt));
                        }
                    }
                }
            }

            zero = rounded.is_zero();
            one = int == "1" && frac.is_empty();
            if nf.notation == "compact" && exponent > 0 {
                if let Some((_, sep, ctxt)) = compact_info(lang, region, exponent, nf.compact_display, one) {
                    compact_suf = Some((sep, ctxt));
                }
            }

            // Grouping: `min2` requires >= 5 digits (or >= 5 in `pl`/`es` default)
            let min_group_digits = match nf.grouping {
                "false" => usize::MAX,
                "always" => 4,
                "min2" => 5,
                _ => if matches!(lang, "pl" | "es" | "pt" | "bg" | "lv" | "et") && region != "MX" && region != "BR" && region != "419" {
                    5
                } else {
                    4
                },
            };
            let grouped = int.len() >= min_group_digits;
            if !grouped {
                number.push(("integer", tr(&int)));
            } else if sym.secondary_group == 2 && int.len() > 3 {
                // Indian 3,2,2 grouping: last 3 digits, preceding pairs of 2
                let split = int.len() - 3;
                let head = if split % 2 == 0 { 2 } else { 1 };
                number.push(("integer", tr(&int[..head])));
                for at in (head..split).step_by(2) {
                    number.push(("group", sym.group.into()));
                    number.push(("integer", tr(&int[at..at + 2])));
                }
                number.push(("group", sym.group.into()));
                number.push(("integer", tr(&int[split..])));
            } else {
                let head = (int.len() - 1) % 3 + 1;
                number.push(("integer", tr(&int[..head])));
                for at in (head..int.len()).step_by(3) {
                    number.push(("group", sym.group.into()));
                    number.push(("integer", tr(&int[at..at + 3])));
                }
            }
            if !frac.is_empty() {
                number.push(("decimal", sym.decimal.into()));
                number.push(("fraction", tr(&frac)));
            }
            scaled = exponent != 0;
            if let Some((sep, ctxt)) = compact_suf {
                if !sep.is_empty() {
                    suffix.push(("literal", sep.into()));
                }
                suffix.push(("compact", ctxt.into()));
            } else if matches!(nf.notation, "scientific" | "engineering") {
                number.push(("exponentSeparator", sym.exp_sep.into()));
                if exponent < 0 {
                    number.push(("exponentMinusSign", sym.minus.into()));
                }
                number.push(("exponentInteger", tr(&exponent.abs().to_string())));
            }
        }
    }

    // Sign calculation (`Some(true)` = minus, `Some(false)` = plus, `None` = no sign)
    let sign = match nf.sign_display {
        "never" => None,
        "always" => Some(negative),
        "exceptZero" => (!zero && !is_nan).then_some(negative),
        "negative" => (negative && !zero && !is_nan).then_some(true),
        _ => (negative && !is_nan).then_some(true),
    };

    let currency = nf.style == "currency";
    let postfix_currency = currency && matches!(lang, "de" | "fr" | "es" | "pt" | "it" | "pl" | "ru" | "sv" | "fi" | "cs" | "sk" | "hu" | "ro" | "vi");
    // In de-DE, accounting currency still uses `-` (not `(...)`)!
    let accounting = currency && nf.currency_sign == "accounting" && sign == Some(true) && !postfix_currency;

    let mut prefix: Vec<(Part, String)> = Vec::new();
    match sign {
        Some(true) if accounting => prefix.push(("literal", "(".into())),
        Some(true) => prefix.push(("minusSign", sym.minus.into())),
        Some(false) => prefix.push(("plusSign", "+".into())),
        None => {}
    }

    let code = nf.currency_code();
    let (_, base_sym, narrow, singular, plural) =
        CURRENCIES.iter().copied().find(|row| row.0 == code).unwrap_or((code, code, code, code, code));
    // Non-US locales display USD symbol as `US$` (e.g. ko-KR, zh-TW, en-CA)
    let loc_sym = if code == "USD" && matches!(lang, "ko" | "zh") { "US$" } else { base_sym };

    if currency && nf.currency_display != "name" {
        let csym = match nf.currency_display {
            "code" => code,
            "narrowSymbol" => narrow,
            _ => loc_sym,
        };
        if postfix_currency {
            suffix.push(("literal", "\u{a0}".into()));
            suffix.push(("currency", csym.into()));
        } else {
            prefix.push(("currency", csym.into()));
            if csym.ends_with(char::is_alphabetic) {
                prefix.push(("literal", "\u{a0}".into()));
            }
        }
    }
    if nf.style == "percent" {
        if !sym.percent_space.is_empty() {
            suffix.push(("literal", sym.percent_space.into()));
        }
        suffix.push(("percentSign", sym.percent.into()));
    }

    let mut outer: Vec<(Part, String)> = Vec::new();
    if currency && nf.currency_display == "name" {
        outer.push(("literal", " ".into()));
        outer.push(("currency", if one && !range { singular } else { plural }.into()));
    }
    if let Some(unit) = nf.unit {
        let (pre_u, suf_u) = super::unit::affixes_for_locale(unit, nf.unit_display, one && !scaled && !range, lang, region);
        if !pre_u.is_empty() {
            let mut unit_pre: Vec<(Part, String)> = Vec::new();
            if let Some(u_body) = pre_u.strip_suffix(' ') {
                unit_pre.push(("unit", u_body.into()));
                unit_pre.push(("literal", " ".into()));
            } else {
                unit_pre.push(("unit", pre_u));
            }
            unit_pre.append(&mut prefix);
            prefix = unit_pre;
        }
        if let Some(name) = suf_u.strip_prefix(' ') {
            outer.push(("literal", " ".into()));
            outer.push(("unit", name.into()));
        } else if let Some(name) = suf_u.strip_prefix('\u{a0}') {
            outer.push(("literal", "\u{a0}".into()));
            outer.push(("unit", name.into()));
        } else if !suf_u.is_empty() {
            outer.push(("unit", suf_u));
        }
    }
    if accounting {
        if outer.is_empty() { &mut suffix } else { &mut outer }.push(("literal", ")".into()));
    }
    let exponent = number.iter().any(|part| part.0 == "exponentSeparator");
    Layers { prefix, number, suffix, outer, exponent }
}

fn format<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ctor = cx.vm.realm.intl_ctors[0];
    let (_, IntlData::Number(nf)) = unwrap_legacy_this(cx, this, NUMBER, ctor)? else { unreachable!() };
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
