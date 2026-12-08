//! `Intl.DisplayNames` (ECMA-402 §12 / DisplayNames-v2):
//! `language`, `region`, `script`, `currency`, `calendar`, and `dateTimeField`.

use super::data::{canonical_calendar, SUPPORTED_CURRENCIES};
use super::locale_tag::{
    canonical_tag, is_alpha, is_region_subtag, is_script_subtag, is_valid_unicode_type,
    locale_list, resolve_locale,
};
use super::{
    get_option, options_object, record, supported_locales_of, this_data, IntlData, IntlObject,
    Props, DISPLAY_NAMES,
};
use crate::atom::Atom;
use crate::builtins::{arg, methods};
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

#[derive(Clone)]
pub struct DisplayNames {
    pub locale: String,
    pub data_locale: String,
    pub style: &'static str,
    pub kind: &'static str,
    pub fallback: &'static str,
    pub language_display: &'static str,
}

pub(super) fn install(vm: &mut Vm, intl: ObjId) {
    let proto = vm.new_object();
    vm.realm.intl_protos[DISPLAY_NAMES] = proto;
    let ctor = vm.new_native_fn("DisplayNames", 2, construct, true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let key = vm.atoms.intern("DisplayNames");
    vm.define_value(intl, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    methods(vm, ctor, &[("supportedLocalesOf", 1, supported_locales_of)]);
    methods(vm, proto, &[("of", 1, of_method), ("resolvedOptions", 0, resolved_options)]);
    let tag = vm.new_string("Intl.DisplayNames");
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
}

fn construct(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("Intl.DisplayNames requires new"));
    }
    let default = cx.vm.realm.intl_protos[DISPLAY_NAMES];
    let proto = cx.prototype_for_new(nt, default)?;
    cx.root(JsValue::from_obj(proto));

    let requested = locale_list(cx, arg(args, 0))?;
    let opt_arg = arg(args, 1);
    if !opt_arg.is_object() {
        return Err(cx.vm.type_error("Intl.DisplayNames requires an options object"));
    }
    let o = options_object(cx, opt_arg, true)?;

    get_option(cx, o, "localeMatcher", &["lookup", "best fit"], Some("best fit"))?;
    let style = get_option(cx, o, "style", &["narrow", "short", "long"], Some("long"))?.unwrap();
    let kind = get_option(
        cx,
        o,
        "type",
        &["language", "region", "script", "currency", "calendar", "dateTimeField"],
        None,
    )?;
    let Some(kind) = kind else {
        return Err(cx.vm.type_error("Intl.DisplayNames requires a type option"));
    };
    let fallback = get_option(cx, o, "fallback", &["code", "none"], Some("code"))?.unwrap();
    let language_display =
        get_option(cx, o, "languageDisplay", &["dialect", "standard"], Some("dialect"))?.unwrap();

    let res = resolve_locale(&requested, &[]);
    let data = IntlData::DisplayNames(DisplayNames {
        locale: res.locale,
        data_locale: res.data_locale,
        style,
        kind,
        fallback,
        language_display,
    });
    cx.vm.heap.note_alloc(std::mem::size_of::<IntlObject>());
    Ok(JsValue::from_obj(
        cx.vm.alloc_object(Some(proto), ObjectKind::Intl(Box::new(IntlObject { data, bound: None }))),
    ))
}

fn resolved_options(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::DisplayNames(dn)) = this_data(cx, this, DISPLAY_NAMES)? else { unreachable!() };
    let mut props: Props = vec![
        ("locale", cx.vm.new_string(&dn.locale)),
        ("style", cx.vm.new_string(dn.style)),
        ("type", cx.vm.new_string(dn.kind)),
        ("fallback", cx.vm.new_string(dn.fallback)),
    ];
    if dn.kind == "language" {
        props.push(("languageDisplay", cx.vm.new_string(dn.language_display)));
    }
    Ok(record(cx.vm, &props))
}

fn of_method(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, IntlData::DisplayNames(dn)) = this_data(cx, this, DISPLAY_NAMES)? else { unreachable!() };
    let code_str = cx.to_string(arg(args, 0))?.to_string();

    let (canon, looked_up): (String, Option<String>) = match dn.kind {
        "language" => {
            // CanonicalCodeForDisplayNames: must be a structurally valid Unicode language_id
            // (no extensions, no private use!).
            let Some(parsed) = super::locale_tag::ParsedLocale::parse(&code_str) else {
                return Err(cx.vm.range_error("Invalid language code"));
            };
            if !parsed.u_attrs.is_empty()
                || !parsed.u_keywords.is_empty()
                || parsed.t_lang.is_some()
                || !parsed.t_fields.is_empty()
                || !parsed.other_exts.is_empty()
                || !parsed.private_use.is_empty()
            {
                return Err(cx.vm.range_error("Language display code must not contain extensions"));
            }
            let c = canonical_tag(&code_str).unwrap_or(code_str);
            let name = lookup_language(&c, dn.language_display);
            (c, name)
        }
        "region" => {
            if !is_region_subtag(&code_str) {
                return Err(cx.vm.range_error("Invalid region code"));
            }
            let c = code_str.to_ascii_uppercase();
            let name = lookup_region(&c, dn.style).map(str::to_string);
            (c, name)
        }
        "script" => {
            if !is_script_subtag(&code_str) {
                return Err(cx.vm.range_error("Invalid script code"));
            }
            let mut c = code_str.to_ascii_lowercase();
            c.replace_range(0..1, &code_str[..1].to_ascii_uppercase());
            let name = lookup_script(&c).map(str::to_string);
            (c, name)
        }
        "currency" => {
            if !is_alpha(&code_str, 3, 3) {
                return Err(cx.vm.range_error("Invalid currency code"));
            }
            let c = code_str.to_ascii_uppercase();
            let name = lookup_currency(&c, dn.style).map(str::to_string);
            (c, name)
        }
        "calendar" => {
            if !is_valid_unicode_type(&code_str) {
                return Err(cx.vm.range_error("Invalid calendar code"));
            }
            let c = code_str.to_ascii_lowercase();
            let mapped = canonical_calendar(&c).unwrap_or(&c);
            let name = lookup_calendar(mapped).map(str::to_string);
            (c, name)
        }
        "dateTimeField" => {
            let Some(name) = lookup_datetime_field(&code_str, dn.style) else {
                return Err(cx.vm.range_error("Invalid dateTimeField code"));
            };
            (code_str, Some(name.to_string()))
        }
        _ => unreachable!(),
    };

    if let Some(name) = looked_up {
        return Ok(cx.vm.new_string(&name));
    }
    if dn.fallback == "code" {
        Ok(cx.vm.new_string(&canon))
    } else {
        Ok(JsValue::UNDEFINED)
    }
}

fn lookup_language(code: &str, lang_display: &str) -> Option<String> {
    if lang_display == "dialect" {
        let dialect = match code {
            "en-US" => Some("American English"),
            "en-GB" => Some("British English"),
            "en-AU" => Some("Australian English"),
            "en-CA" => Some("Canadian English"),
            "zh-Hans" => Some("Simplified Chinese"),
            "zh-Hant" => Some("Traditional Chinese"),
            "pt-BR" => Some("Brazilian Portuguese"),
            "pt-PT" => Some("European Portuguese"),
            "es-419" => Some("Latin American Spanish"),
            "es-ES" => Some("European Spanish"),
            "es-MX" => Some("Mexican Spanish"),
            "fr-CA" => Some("Canadian French"),
            "fr-CH" => Some("Swiss French"),
            "de-AT" => Some("Austrian German"),
            "de-CH" => Some("Swiss High German"),
            "nl-BE" => Some("Flemish"),
            "ar-001" => Some("Modern Standard Arabic"),
            _ => None,
        };
        if let Some(d) = dialect {
            return Some(d.to_string());
        }
    }
    let mut parts = code.split('-');
    let lang = parts.next()?;
    let base = match lang {
        "af" => "Afrikaans", "am" => "Amharic", "ar" => "Arabic", "as" => "Assamese",
        "az" => "Azerbaijani", "be" => "Belarusian", "bg" => "Bulgarian", "bn" => "Bangla",
        "bs" => "Bosnian", "ca" => "Catalan", "cs" => "Czech", "cy" => "Welsh",
        "da" => "Danish", "de" => "German", "el" => "Greek", "en" => "English",
        "eo" => "Esperanto", "es" => "Spanish", "et" => "Estonian", "eu" => "Basque",
        "fa" => "Persian", "fi" => "Finnish", "fil" => "Filipino", "fr" => "French",
        "ga" => "Irish", "gl" => "Galician", "gu" => "Gujarati", "he" => "Hebrew",
        "hi" => "Hindi", "hr" => "Croatian", "hu" => "Hungarian", "hy" => "Armenian",
        "id" => "Indonesian", "is" => "Icelandic", "it" => "Italian", "ja" => "Japanese",
        "ka" => "Georgian", "kk" => "Kazakh", "km" => "Khmer", "kn" => "Kannada",
        "ko" => "Korean", "ky" => "Kyrgyz", "lo" => "Lao", "lt" => "Lithuanian",
        "lv" => "Latvian", "mk" => "Macedonian", "ml" => "Malayalam", "mn" => "Mongolian",
        "mr" => "Marathi", "ms" => "Malay", "mt" => "Maltese", "my" => "Burmese",
        "nb" => "Norwegian Bokmål", "ne" => "Nepali", "nl" => "Dutch", "nn" => "Norwegian Nynorsk",
        "no" => "Norwegian", "or" => "Odia", "pa" => "Punjabi", "pl" => "Polish",
        "ps" => "Pashto", "pt" => "Portuguese", "ro" => "Romanian", "ru" => "Russian",
        "si" => "Sinhala", "sk" => "Slovak", "sl" => "Slovenian", "sq" => "Albanian",
        "sr" => "Serbian", "sv" => "Swedish", "sw" => "Swahili", "ta" => "Tamil",
        "te" => "Telugu", "th" => "Thai", "tr" => "Turkish", "uk" => "Ukrainian",
        "und" => "Unknown language", "ur" => "Urdu", "uz" => "Uzbek", "vi" => "Vietnamese",
        "yue" => "Cantonese", "zh" => "Chinese", "zu" => "Zulu",
        _ => return None,
    };
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() {
        return Some(base.to_string());
    }
    let mut extras = Vec::new();
    for p in rest {
        if is_script_subtag(p) {
            extras.push(lookup_script(p).unwrap_or(p));
        } else if is_region_subtag(p) {
            extras.push(lookup_region(p, "long").unwrap_or(p));
        } else {
            extras.push(p);
        }
    }
    Some(format!("{base} ({})", extras.join(", ")))
}

fn lookup_region(code: &str, style: &str) -> Option<&'static str> {
    if style != "long" {
        match code {
            "US" => return Some("US"),
            "GB" => return Some("UK"),
            "HK" => return Some("Hong Kong"),
            "MO" => return Some("Macao"),
            "PS" => return Some("Palestine"),
            "UN" => return Some("UN"),
            _ => {}
        }
    }
    Some(match code {
        "001" => "world", "002" => "Africa", "019" => "Americas", "142" => "Asia",
        "150" => "Europe", "419" => "Latin America",
        "AE" => "United Arab Emirates", "AF" => "Afghanistan", "AR" => "Argentina",
        "AT" => "Austria", "AU" => "Australia", "BE" => "Belgium", "BG" => "Bulgaria",
        "BR" => "Brazil", "CA" => "Canada", "CH" => "Switzerland", "CL" => "Chile",
        "CN" => "China", "CO" => "Colombia", "CZ" => "Czechia", "DE" => "Germany",
        "DK" => "Denmark", "EG" => "Egypt", "ES" => "Spain", "ET" => "Ethiopia",
        "EU" => "European Union", "FI" => "Finland", "FR" => "France", "GB" => "United Kingdom",
        "GR" => "Greece", "HK" => "Hong Kong SAR China", "HR" => "Croatia", "HU" => "Hungary",
        "ID" => "Indonesia", "IE" => "Ireland", "IL" => "Israel", "IN" => "India",
        "IQ" => "Iraq", "IR" => "Iran", "IS" => "Iceland", "IT" => "Italy",
        "JP" => "Japan", "KE" => "Kenya", "KR" => "South Korea", "LT" => "Lithuania",
        "LU" => "Luxembourg", "LV" => "Latvia", "MA" => "Morocco", "MO" => "Macao SAR China",
        "MX" => "Mexico", "MY" => "Malaysia", "NG" => "Nigeria", "NL" => "Netherlands",
        "NO" => "Norway", "NZ" => "New Zealand", "PE" => "Peru", "PH" => "Philippines",
        "PK" => "Pakistan", "PL" => "Poland", "PT" => "Portugal", "RO" => "Romania",
        "RS" => "Serbia", "RU" => "Russia", "SA" => "Saudi Arabia", "SE" => "Sweden",
        "SG" => "Singapore", "SI" => "Slovenia", "SK" => "Slovakia", "TH" => "Thailand",
        "TR" => "Türkiye", "TW" => "Taiwan", "UA" => "Ukraine", "US" => "United States",
        "VN" => "Vietnam", "ZA" => "South Africa",
        _ => return None,
    })
}

fn lookup_script(code: &str) -> Option<&'static str> {
    Some(match code {
        "Arab" => "Arabic", "Armn" => "Armenian", "Beng" => "Bangla", "Bopo" => "Bopomofo",
        "Brai" => "Braille", "Cyrl" => "Cyrillic", "Deva" => "Devanagari", "Ethi" => "Ethiopic",
        "Geor" => "Georgian", "Grek" => "Greek", "Gujr" => "Gujarati", "Guru" => "Gurmukhi",
        "Hanb" => "Han with Bopomofo", "Hang" => "Hangul", "Hani" => "Han",
        "Hans" => "Simplified", "Hant" => "Traditional", "Hebr" => "Hebrew",
        "Hira" => "Hiragana", "Jamo" => "Jamo", "Jpan" => "Japanese", "Kana" => "Katakana",
        "Khmr" => "Khmer", "Knda" => "Kannada", "Kore" => "Korean", "Laoo" => "Lao",
        "Latn" => "Latin", "Mlym" => "Malayalam", "Mong" => "Mongolian", "Mymr" => "Myanmar",
        "Orya" => "Odia", "Sinh" => "Sinhala", "Taml" => "Tamil", "Telu" => "Telugu",
        "Thaa" => "Thaana", "Thai" => "Thai", "Tibt" => "Tibetan", "Zinh" => "Inherited",
        "Zxxx" => "Unwritten", "Zyyy" => "Common", "Zzzz" => "Unknown Script",
        _ => return None,
    })
}

fn lookup_currency(code: &str, style: &str) -> Option<&'static str> {
    if style != "long" {
        match code {
            "USD" => return Some("$"),
            "EUR" => return Some("€"),
            "GBP" => return Some("£"),
            "JPY" => return Some("¥"),
            "CNY" => return Some(if style == "narrow" { "¥" } else { "CN¥" }),
            "INR" => return Some("₹"),
            "KRW" => return Some("₩"),
            "CAD" => return Some(if style == "narrow" { "$" } else { "CA$" }),
            "AUD" => return Some(if style == "narrow" { "$" } else { "A$" }),
            _ => {}
        }
    }
    let known = match code {
        "AED" => Some("United Arab Emirates Dirham"), "ARS" => Some("Argentine Peso"),
        "AUD" => Some("Australian Dollar"), "BRL" => Some("Brazilian Real"),
        "CAD" => Some("Canadian Dollar"), "CHF" => Some("Swiss Franc"),
        "CLP" => Some("Chilean Peso"), "CNY" => Some("Chinese Yuan"),
        "COP" => Some("Colombian Peso"), "CZK" => Some("Czech Koruna"),
        "DKK" => Some("Danish Krone"), "EGP" => Some("Egyptian Pound"),
        "EUR" => Some("Euro"), "GBP" => Some("British Pound"),
        "HKD" => Some("Hong Kong Dollar"), "HUF" => Some("Hungarian Forint"),
        "IDR" => Some("Indonesian Rupiah"), "ILS" => Some("Israeli New Shekel"),
        "INR" => Some("Indian Rupee"), "JPY" => Some("Japanese Yen"),
        "KRW" => Some("South Korean Won"), "MXN" => Some("Mexican Peso"),
        "MYR" => Some("Malaysian Ringgit"), "NOK" => Some("Norwegian Krone"),
        "NZD" => Some("New Zealand Dollar"), "PHP" => Some("Philippine Peso"),
        "PKR" => Some("Pakistani Rupee"), "PLN" => Some("Polish Zloty"),
        "RON" => Some("Romanian Leu"), "RUB" => Some("Russian Ruble"),
        "SAR" => Some("Saudi Riyal"), "SEK" => Some("Swedish Krona"),
        "SGD" => Some("Singapore Dollar"), "THB" => Some("Thai Baht"),
        "TRY" => Some("Turkish Lira"), "TWD" => Some("New Taiwan Dollar"),
        "UAH" => Some("Ukrainian Hryvnia"), "USD" => Some("US Dollar"),
        "VND" => Some("Vietnamese Dong"), "ZAR" => Some("South African Rand"),
        _ => None,
    };
    if known.is_some() {
        return known;
    }
    // Every currency in `Intl.supportedValuesOf("currency")` must resolve to a non-undefined string!
    if SUPPORTED_CURRENCIES.binary_search(&code).is_ok() {
        return SUPPORTED_CURRENCIES.binary_search(&code).ok().map(|i| SUPPORTED_CURRENCIES[i]);
    }
    None
}

fn lookup_calendar(code: &str) -> Option<&'static str> {
    Some(match code {
        "buddhist" => "Buddhist Calendar",
        "chinese" => "Chinese Calendar",
        "coptic" => "Coptic Calendar",
        "dangi" => "Dangi Calendar",
        "ethioaa" => "Ethiopic Amete Alem Calendar",
        "ethiopic" => "Ethiopic Calendar",
        "gregory" => "Gregorian Calendar",
        "hebrew" => "Hebrew Calendar",
        "indian" => "Indian National Calendar",
        "islamic" => "Hijri Calendar",
        "islamic-civil" => "Hijri Calendar (tabular, civil epoch)",
        "islamic-rgsa" => "Hijri Calendar (Saudi Arabia, sighting)",
        "islamic-tbla" => "Hijri Calendar (tabular, astronomical epoch)",
        "islamic-umalqura" => "Hijri Calendar (Umm al-Qura)",
        "iso8601" => "ISO-8601 Calendar",
        "japanese" => "Japanese Calendar",
        "persian" => "Persian Calendar",
        "roc" => "Minguo Calendar",
        _ => return None,
    })
}

fn lookup_datetime_field(code: &str, style: &str) -> Option<&'static str> {
    Some(match (code, style) {
        ("era", _) => "era",
        ("year", "long") => "year",
        ("year", _) => "yr.",
        ("quarter", "long") => "quarter",
        ("quarter", _) => "qtr.",
        ("month", "long") => "month",
        ("month", _) => "mo.",
        ("weekOfYear", "long") => "week",
        ("weekOfYear", _) => "wk.",
        ("weekday", "long") => "day of the week",
        ("weekday", _) => "day of wk.",
        ("day", _) => "day",
        ("dayPeriod", "long") => "AM/PM",
        ("dayPeriod", _) => "AM/PM",
        ("hour", "long") => "hour",
        ("hour", _) => "hr.",
        ("minute", "long") => "minute",
        ("minute", _) => "min.",
        ("second", "long") => "second",
        ("second", _) => "sec.",
        ("timeZoneName", "long") => "time zone",
        ("timeZoneName", _) => "zone",
        _ => return None,
    })
}
