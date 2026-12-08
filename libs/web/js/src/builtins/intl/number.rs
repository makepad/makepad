//! `Intl.NumberFormat`: the digit options, rounding and the `en-US` patterns.
//!
//! A value is formatted from its exact decimal digits. Rounding is half away
//! from zero on the digit string, and percent, compact and scientific
//! notation move the decimal point: no floating-point arithmetic is done.
//! Cost: linear in the digits of the value.

use super::{get_number_option, get_option, option_value, parts_result, this_data, IntlData, Part, Props, NUMBER};
use crate::builtins::number::fixed_digits;
use crate::builtins::{arg, getter, methods};
use crate::error::JsResult;
use crate::value::{Hint, JsValue, ObjId};
use crate::vm::{JsContext, Vm};

/// The resolved options, each by its ECMA-402 name.
#[derive(Clone, Copy)]
pub struct NumberFormat {
    pub style: &'static str,
    /// An upper-case ISO 4217 code; blank unless `style` is `"currency"`.
    pub currency: [u8; 3],
    pub currency_display: &'static str,
    pub currency_sign: &'static str,
    pub min_int: u32,
    pub min_frac: u32,
    pub max_frac: u32,
    /// The significant digit limits, which then replace the fraction ones.
    pub significant: Option<(u32, u32)>,
    /// Compact notation without digit options: two significant digits under
    /// 10, else an integer.
    pub compact_rounding: bool,
    /// `"auto"`, `"always"`, `"min2"` or `"false"`.
    pub grouping: &'static str,
    pub notation: &'static str,
    pub compact_display: &'static str,
    pub sign_display: &'static str,
    /// Set when `style` is `"unit"`.
    pub unit: Option<super::unit::Unit>,
    pub unit_display: &'static str,
}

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

/// The ISO 4217 minor units that are not 2.
const MINOR_UNITS: &[(&str, u32)] = &[
    ("BIF", 0), ("CLP", 0), ("DJF", 0), ("GNF", 0), ("ISK", 0), ("JPY", 0), ("KMF", 0), ("KRW", 0), ("PYG", 0),
    ("RWF", 0), ("UGX", 0), ("VND", 0), ("VUV", 0), ("XAF", 0), ("XOF", 0), ("XPF", 0), ("BHD", 3), ("IQD", 3),
    ("JOD", 3), ("KWD", 3), ("LYD", 3), ("OMR", 3), ("TND", 3), ("CLF", 4), ("UYW", 4),
];

/// Short and long compact suffixes, by thousands.
const COMPACT: [(&str, &str); 4] = [("K", "thousand"), ("M", "million"), ("B", "billion"), ("T", "trillion")];

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.intl_protos[NUMBER];
    let key = vm.atoms.intern("format");
    vm.realm.intl_bound[0] = vm.new_native_fn("", 1, format::<false>, false);
    getter(vm, proto, key, "get format", |cx, this, _| super::bound_getter(cx, this, NUMBER, 1));
    methods(vm, proto, &[("formatToParts", 1, format::<true>)]);
    super::unit::install(vm);
}

impl NumberFormat {
    /// The format of `new Intl.NumberFormat()`.
    pub(in crate::builtins) const DECIMAL: NumberFormat = NumberFormat {
        style: "decimal", currency: *b"   ", currency_display: "symbol", currency_sign: "standard", min_int: 1,
        min_frac: 0, max_frac: 3, significant: None, compact_rounding: false, grouping: "auto", notation: "standard",
        compact_display: "short", sign_display: "auto", unit: None, unit_display: "short",
    };

    fn currency_code(&self) -> &str {
        std::str::from_utf8(&self.currency).unwrap_or("")
    }

    /// `SetNumberFormatDigitOptions`, with the style's fraction defaults.
    pub(super) fn set_digits(&mut self, cx: &mut JsContext<'_>, o: Option<ObjId>, min_default: u32, max_default: u32) -> JsResult<()> {
        self.min_int = get_number_option(cx, o, "minimumIntegerDigits", 1, 21)?.unwrap_or(1);
        let min_frac = get_number_option(cx, o, "minimumFractionDigits", 0, 100)?;
        let max_frac = get_number_option(cx, o, "maximumFractionDigits", 0, 100)?;
        let min_sig = get_number_option(cx, o, "minimumSignificantDigits", 1, 21)?;
        let max_sig = get_number_option(cx, o, "maximumSignificantDigits", 1, 21)?;
        (self.min_frac, self.max_frac) = (min_default, max_default);
        if min_sig.is_some() || max_sig.is_some() {
            let (min, max) = (min_sig.unwrap_or(1), max_sig.unwrap_or(21));
            if min > max {
                return Err(cx.vm.range_error("maximumSignificantDigits value is out of range"));
            }
            self.significant = Some((min, max));
        } else if min_frac.is_some() || max_frac.is_some() {
            let min = min_frac.unwrap_or_else(|| min_default.min(max_frac.unwrap_or(0)));
            let max = max_frac.unwrap_or_else(|| max_default.max(min));
            if min > max {
                return Err(cx.vm.range_error("maximumFractionDigits value is out of range"));
            }
            (self.min_frac, self.max_frac) = (min, max);
        } else if self.notation == "compact" {
            (self.compact_rounding, self.min_frac, self.max_frac) = (true, 0, 0);
        }
        Ok(())
    }

    /// The properties `resolvedOptions` reports; `full` adds those only a
    /// NumberFormat has.
    pub(super) fn resolved(&self, vm: &mut Vm, props: &mut Props, full: bool) {
        let number = |n: u32| JsValue::from_i32(n as i32);
        if full {
            props.push(("numberingSystem", vm.new_string("latn")));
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
        props.push(("minimumIntegerDigits", number(self.min_int)));
        match self.significant {
            Some((min, max)) => props.extend([("minimumSignificantDigits", number(min)), ("maximumSignificantDigits", number(max))]),
            None => props.extend([("minimumFractionDigits", number(self.min_frac)), ("maximumFractionDigits", number(self.max_frac))]),
        }
        if full {
            let grouping = if self.grouping == "false" { JsValue::FALSE } else { vm.new_string(self.grouping) };
            props.push(("useGrouping", grouping));
            props.push(("notation", vm.new_string(self.notation)));
            if self.notation == "compact" {
                props.push(("compactDisplay", vm.new_string(self.compact_display)));
            }
            props.push(("signDisplay", vm.new_string(self.sign_display)));
            props.push(("roundingMode", vm.new_string("halfExpand")));
        }
    }
}

/// The options of `new Intl.NumberFormat(locales, o)`, read in the order
/// ECMA-402 gives.
pub(super) fn options(cx: &mut JsContext<'_>, o: Option<ObjId>) -> JsResult<NumberFormat> {
    let mut format = NumberFormat::DECIMAL;
    format.style = get_option(cx, o, "style", &["decimal", "percent", "currency", "unit"], None)?.unwrap_or("decimal");
    let code = option_value(cx, o, "currency")?;
    if code.is_undefined() && format.style == "currency" {
        return Err(cx.vm.type_error("The currency style requires a currency code"));
    }
    if !code.is_undefined() {
        let text = cx.to_string(code)?;
        if text.len() != 3 || !text.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(cx.vm.range_error("Invalid currency code"));
        }
        format.currency.copy_from_slice(text.to_ascii_uppercase().as_bytes());
    }
    let display = ["code", "symbol", "narrowSymbol", "name"];
    format.currency_display = get_option(cx, o, "currencyDisplay", &display, None)?.unwrap_or("symbol");
    format.currency_sign = get_option(cx, o, "currencySign", &["standard", "accounting"], None)?.unwrap_or("standard");
    let unit = option_value(cx, o, "unit")?;
    if unit.is_undefined() && format.style == "unit" {
        return Err(cx.vm.type_error("The unit style requires a unit"));
    }
    if !unit.is_undefined() {
        let text = cx.to_string(unit)?;
        let Some(unit) = super::unit::parse(&text) else { return Err(cx.vm.range_error("Invalid unit identifier")) };
        format.unit = Some(unit).filter(|_| format.style == "unit");
    }
    format.unit_display = get_option(cx, o, "unitDisplay", &["short", "narrow", "long"], None)?.unwrap_or("short");
    let (min_default, max_default) = match format.style {
        "currency" => {
            let code = format.currency_code();
            let minor = MINOR_UNITS.iter().find(|(c, _)| *c == code).map_or(2, |(_, digits)| *digits);
            (minor, minor)
        }
        "percent" => (0, 0),
        _ => (0, 3),
    };
    let notations = ["standard", "scientific", "engineering", "compact"];
    format.notation = get_option(cx, o, "notation", &notations, None)?.unwrap_or("standard");
    format.set_digits(cx, o, min_default, max_default)?;
    format.compact_display = get_option(cx, o, "compactDisplay", &["short", "long"], None)?.unwrap_or("short");
    let default_grouping = if format.notation == "compact" { "min2" } else { "auto" };
    let grouping = option_value(cx, o, "useGrouping")?;
    format.grouping = if grouping.is_undefined() {
        default_grouping
    } else if grouping == JsValue::TRUE {
        "always"
    } else if !cx.vm.truthy(grouping) {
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
    format.sign_display = get_option(cx, o, "signDisplay", &signs, None)?.unwrap_or("auto");
    Ok(format)
}

/// A non-negative decimal `0.d₁d₂… × 10^exp` with neither a leading nor a
/// trailing zero digit; zero has no digits.
struct Decimal {
    digits: Vec<u8>,
    exp: i64,
}

impl Decimal {
    /// `text` is digits with at most one `.`.
    fn parse(text: &str) -> Decimal {
        let (int, frac) = text.split_once('.').unwrap_or((text, ""));
        let digits = int.bytes().chain(frac.bytes()).map(|b| b - b'0').collect();
        let mut value = Decimal { digits, exp: int.len() as i64 };
        value.normalize();
        value
    }

    fn normalize(&mut self) {
        let leading = self.digits.iter().take_while(|d| **d == 0).count();
        self.digits.drain(..leading);
        self.exp -= leading as i64;
        while self.digits.last() == Some(&0) {
            self.digits.pop();
        }
        if self.digits.is_empty() {
            self.exp = 0;
        }
    }

    /// Keeps the first `keep` digits, rounding half away from zero. A `keep`
    /// of 0 or less rounds at or above the first digit.
    fn round(&mut self, keep: i64) {
        if keep >= self.digits.len() as i64 {
            return;
        }
        let up = keep >= 0 && self.digits[keep as usize] >= 5;
        self.digits.truncate(keep.max(0) as usize);
        let mut at = self.digits.len();
        while up {
            if at == 0 {
                self.digits.insert(0, 1);
                self.exp += 1;
                break;
            }
            at -= 1;
            if self.digits[at] < 9 {
                self.digits[at] += 1;
                break;
            }
            self.digits[at] = 0;
        }
        self.normalize();
    }

    /// The integer and fraction digits, zero-padded to the two minimums.
    fn render(&self, min_int: usize, min_frac: i64) -> (String, String) {
        let digit = |at: i64| match usize::try_from(at).ok().and_then(|at| self.digits.get(at)) {
            Some(d) => (b'0' + d) as char,
            None => '0',
        };
        let int: String = (0..self.exp).map(digit).collect();
        let fraction = (self.digits.len() as i64 - self.exp).max(min_frac);
        let frac = (0..fraction).map(|at| digit(self.exp + at)).collect();
        (format!("{int:0>min_int$}"), frac)
    }
}

/// A formatted number, in the layers the two ends of a range can share.
pub(super) struct Layers {
    /// The sign and the currency symbol.
    pub prefix: Vec<(Part, String)>,
    /// The digits, with the exponent of scientific notation.
    pub number: Vec<(Part, String)>,
    /// The compact suffix, the percent sign and an accounting bracket.
    pub suffix: Vec<(Part, String)>,
    /// The unit, or the currency by name.
    pub outer: Vec<(Part, String)>,
    pub exponent: bool,
}

/// The parts of a formatted number. `digits` is the absolute value in
/// decimal with at most one `.`, or `"NaN"` or `"Infinity"`.
pub fn format_number(nf: &NumberFormat, digits: &str, negative: bool) -> Vec<(Part, String)> {
    let Layers { mut prefix, number, suffix, outer, .. } = layers(nf, digits, negative, false);
    prefix.extend(number.into_iter().chain(suffix).chain(outer));
    prefix
}

/// `format_number` by layer. In a `range` a name is in the plural.
pub(super) fn layers(nf: &NumberFormat, digits: &str, negative: bool, range: bool) -> Layers {
    let mut number: Vec<(Part, String)> = Vec::new();
    let mut suffix: Vec<(Part, String)> = Vec::new();
    // Whether the rounded value is zero, and whether it prints as plain "1".
    let (mut zero, mut one) = (false, false);
    // Whether the notation took a power of ten out of the value.
    let mut scaled = false;
    match digits {
        "NaN" => number.push(("nan", "NaN".into())),
        "Infinity" => number.push(("infinity", "∞".into())),
        _ => {
            let mut value = Decimal::parse(digits);
            if nf.style == "percent" && !value.digits.is_empty() {
                value.exp += 2;
            }
            // The power of ten the notation takes out of the value.
            let step = match nf.notation {
                "scientific" => 1,
                "engineering" | "compact" => 3,
                _ => 0,
            };
            let mut exponent = 0;
            if step != 0 && !value.digits.is_empty() {
                exponent = (value.exp - 1).div_euclid(step) * step;
                if nf.notation == "compact" {
                    exponent = exponent.clamp(0, 12);
                }
            }
            value.exp -= exponent;
            value.round(match nf.significant {
                Some((_, max)) => i64::from(max),
                None if nf.compact_rounding => value.exp.max(2),
                None => value.exp + i64::from(nf.max_frac),
            });
            // A mantissa that rounded up to the next power moves there:
            // 999,999 is "1M".
            if step != 0 && value.exp > step && (nf.notation != "compact" || exponent < 12) {
                exponent += step;
                value.exp -= step;
            }
            zero = value.digits.is_empty();
            let min_frac = match nf.significant {
                Some((min, _)) => (i64::from(min) - if zero { 1 } else { value.exp }).max(0),
                None => i64::from(nf.min_frac),
            };
            let (int, frac) = value.render(nf.min_int as usize, min_frac);
            one = int == "1" && frac.is_empty();
            let grouped = match nf.grouping {
                "false" => false,
                "min2" => int.len() >= 5,
                _ => int.len() >= 4,
            };
            let head = if grouped { (int.len() - 1) % 3 + 1 } else { int.len() };
            number.push(("integer", int[..head].into()));
            for at in (head..int.len()).step_by(3) {
                number.push(("group", ",".into()));
                number.push(("integer", int[at..at + 3].into()));
            }
            if !frac.is_empty() {
                number.push(("decimal", ".".into()));
                number.push(("fraction", frac));
            }
            scaled = exponent != 0;
            if nf.notation == "compact" && exponent > 0 {
                let (short, long) = COMPACT[(exponent / 3 - 1) as usize];
                if nf.compact_display == "long" {
                    suffix.push(("literal", " ".into()));
                }
                suffix.push(("compact", if nf.compact_display == "long" { long } else { short }.into()));
            } else if step != 0 && nf.notation != "compact" {
                number.push(("exponentSeparator", "E".into()));
                if exponent < 0 {
                    number.push(("exponentMinusSign", "-".into()));
                }
                number.push(("exponentInteger", exponent.abs().to_string()));
            }
        }
    }
    // `Some(true)` is a minus sign, `Some(false)` a plus sign.
    let sign = match nf.sign_display {
        "never" => None,
        "always" => Some(negative),
        "exceptZero" => (!zero && digits != "NaN").then_some(negative),
        "negative" => (negative && !zero).then_some(true),
        _ => negative.then_some(true),
    };
    let currency = nf.style == "currency";
    let accounting = currency && nf.currency_sign == "accounting" && sign == Some(true);
    let mut prefix: Vec<(Part, String)> = Vec::new();
    match sign {
        Some(true) if accounting => prefix.push(("literal", "(".into())),
        Some(true) => prefix.push(("minusSign", "-".into())),
        Some(false) => prefix.push(("plusSign", "+".into())),
        None => {}
    }
    let code = nf.currency_code();
    let (_, symbol, narrow, singular, plural) =
        CURRENCIES.iter().copied().find(|row| row.0 == code).unwrap_or((code, code, code, code, code));
    if currency && nf.currency_display != "name" {
        let symbol = match nf.currency_display {
            "code" => code,
            "narrowSymbol" => narrow,
            _ => symbol,
        };
        prefix.push(("currency", symbol.into()));
        // A symbol that ends in a letter stands apart from the digits.
        if symbol.ends_with(char::is_alphabetic) {
            prefix.push(("literal", "\u{a0}".into()));
        }
    }
    if nf.style == "percent" {
        suffix.push(("percentSign", "%".into()));
    }
    let mut outer: Vec<(Part, String)> = Vec::new();
    if currency && nf.currency_display == "name" {
        outer.push(("literal", " ".into()));
        outer.push(("currency", if one && !range { singular } else { plural }.into()));
    }
    if let Some(unit) = nf.unit {
        let text = super::unit::suffix(unit, nf.unit_display, one && !scaled && !range);
        if let Some(name) = text.strip_prefix(' ') {
            outer.push(("literal", " ".into()));
            outer.push(("unit", name.into()));
        } else {
            outer.push(("unit", text));
        }
    }
    if accounting {
        // It closes after a currency name, and before nothing else.
        if outer.is_empty() { &mut suffix } else { &mut outer }.push(("literal", ")".into()));
    }
    let exponent = number.iter().any(|part| part.0 == "exponentSeparator");
    Layers { prefix, number, suffix, outer, exponent }
}

/// The decimal digits and the sign of `ToNumeric(v)`, as `format_number`
/// takes them. A BigInt is charged for its radix conversion.
pub(super) fn value_digits(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<(String, bool)> {
    let p = cx.to_primitive(v, Hint::Number)?;
    if p.is_bigint() {
        let text = cx.vm.bigint_to_string(p, 10)?;
        return Ok(match text.strip_prefix('-') {
            Some(digits) => (digits.to_string(), true),
            None => (text, false),
        });
    }
    let n = cx.to_number(p)?;
    Ok(if n.is_nan() {
        ("NaN".into(), false)
    } else if n.is_infinite() {
        ("Infinity".into(), n < 0.0)
    } else {
        (fixed_digits(n), n.is_sign_negative())
    })
}

/// `format(value)` (through its bound function) and `formatToParts(value)`.
fn format<const PARTS: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::Number(nf)) = this_data(cx, this, NUMBER)? else { unreachable!() };
    let (digits, negative) = value_digits(cx, arg(args, 0))?;
    Ok(parts_result(cx.vm, &format_number(&nf, &digits, negative), PARTS, None))
}

/// `Number.prototype.toLocaleString` and `BigInt.prototype.toLocaleString`:
/// `value` through the format `args` describe, with no format object made.
pub(in crate::builtins) fn to_locale_string(cx: &mut JsContext<'_>, value: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let o = super::setup(cx, args, false)?;
    let nf = options(cx, o)?;
    let (digits, negative) = value_digits(cx, value)?;
    Ok(parts_result(cx.vm, &format_number(&nf, &digits, negative), false, None))
}
