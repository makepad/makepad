//! ECMA-402 / CLDR static registries: supported values (`calendar`, `collation`,
//! `currency`, `numberingSystem`, `unit`), numbering-system digit maps, and
//! multi-locale CLDR formatting profiles.

/// Canonical calendars required by ECMA-402 & `Intl.Era-monthcode` (sorted).
pub(crate) const SUPPORTED_CALENDARS: &[&str] = &[
    "buddhist", "chinese", "coptic", "dangi", "ethioaa", "ethiopic", "gregory", "hebrew",
    "indian", "islamic-civil", "islamic-tbla", "islamic-umalqura", "iso8601", "japanese",
    "persian", "roc",
];

/// Canonical collations (sorted, excluding `"standard"` and `"search"` per ECMA-402 §11.2.3).
pub(crate) const SUPPORTED_COLLATIONS: &[&str] = &[
    "compat", "dict", "emoji", "eor", "phonebk", "phonetic", "pinyin", "searchjl", "stroke", "trad",
    "unihan", "zhuyin",
];

/// ISO 4217 active currency codes (sorted).
pub(crate) const SUPPORTED_CURRENCIES: &[&str] = &[
    "AED", "AFN", "ALL", "AMD", "ANG", "AOA", "ARS", "AUD", "AWG", "AZN", "BAM", "BBD", "BDT",
    "BGN", "BHD", "BIF", "BMD", "BND", "BOB", "BRL", "BSD", "BTN", "BWP", "BYN", "BZD", "CAD",
    "CDF", "CHF", "CLP", "CNY", "COP", "CRC", "CUC", "CUP", "CVE", "CZK", "DJF", "DKK", "DOP",
    "DZD", "EGP", "ERN", "ETB", "EUR", "FJD", "FKP", "GBP", "GEL", "GHS", "GIP", "GMD", "GNF",
    "GTQ", "GYD", "HKD", "HNL", "HRK", "HTG", "HUF", "IDR", "ILS", "INR", "IQD", "IRR", "ISK",
    "JMD", "JOD", "JPY", "KES", "KGS", "KHR", "KMF", "KPW", "KRW", "KWD", "KYD", "KZT", "LAK",
    "LBP", "LKR", "LRD", "LSL", "LYD", "MAD", "MDL", "MGA", "MKD", "MMK", "MNT", "MOP", "MRU",
    "MUR", "MVR", "MWK", "MXN", "MYR", "MZN", "NAD", "NGN", "NIO", "NOK", "NPR", "NZD", "OMR",
    "PAB", "PEN", "PGK", "PHP", "PKR", "PLN", "PYG", "QAR", "RON", "RSD", "RUB", "RWF", "SAR",
    "SBD", "SCR", "SDG", "SEK", "SGD", "SHP", "SLE", "SLL", "SOS", "SRD", "SSP", "STN", "SVC",
    "SYP", "SZL", "THB", "TJS", "TMT", "TND", "TOP", "TRY", "TTD", "TWD", "TZS", "UAH", "UGX",
    "USD", "UYU", "UZS", "VES", "VND", "VUV", "WST", "XAF", "XCD", "XCG", "XDR", "XOF", "XPF",
    "XSU", "YER", "ZAR", "ZMW", "ZWG", "ZWL",
];

pub(crate) const HANIDEC: [char; 10] = ['〇', '一', '二', '三', '四', '五', '六', '七', '八', '九'];

/// CLDR 48 / Unicode 17.0 decimal numbering systems in ECMA-402 order.
/// Each sequence starts at its zero digit and runs consecutively, except Han.
pub(crate) const NUMBERING_SYSTEMS: &[(&str, char)] = &[
    ("adlm", '\u{1E950}'),
    ("ahom", '\u{11730}'),
    ("arab", '٠'),
    ("arabext", '۰'),
    ("bali", '\u{1B50}'),
    ("beng", '০'),
    ("bhks", '\u{11C50}'),
    ("brah", '\u{11066}'),
    ("cakm", '\u{11136}'),
    ("cham", '\u{AA50}'),
    ("deva", '०'),
    ("diak", '\u{11950}'),
    ("fullwide", '０'),
    ("gara", '\u{10D40}'),
    ("gong", '\u{11DA0}'),
    ("gonm", '\u{11D50}'),
    ("gujr", '૦'),
    ("gukh", '\u{16130}'),
    ("guru", '੦'),
    ("hanidec", HANIDEC[0]),
    ("hmng", '\u{16B50}'),
    ("hmnp", '\u{1E140}'),
    ("java", '\u{A9D0}'),
    ("kali", '\u{A900}'),
    ("kawi", '\u{11F50}'),
    ("khmr", '០'),
    ("knda", '೦'),
    ("krai", '\u{16D70}'),
    ("lana", '\u{1A80}'),
    ("lanatham", '\u{1A90}'),
    ("laoo", '໐'),
    ("latn", '0'),
    ("lepc", '\u{1C40}'),
    ("limb", '\u{1946}'),
    ("mathbold", '\u{1D7CE}'),
    ("mathdbl", '\u{1D7D8}'),
    ("mathmono", '\u{1D7F6}'),
    ("mathsanb", '\u{1D7EC}'),
    ("mathsans", '\u{1D7E2}'),
    ("mlym", '൦'),
    ("modi", '\u{11650}'),
    ("mong", '᠐'),
    ("mroo", '\u{16A60}'),
    ("mtei", '\u{ABF0}'),
    ("mymr", '၀'),
    ("mymrepka", '\u{116DA}'),
    ("mymrpao", '\u{116D0}'),
    ("mymrshan", '\u{1090}'),
    ("mymrtlng", '\u{A9F0}'),
    ("nagm", '\u{1E4F0}'),
    ("newa", '\u{11450}'),
    ("nkoo", '\u{07C0}'),
    ("olck", '\u{1C50}'),
    ("onao", '\u{1E5F1}'),
    ("orya", '୦'),
    ("osma", '\u{104A0}'),
    ("outlined", '\u{1CCF0}'),
    ("rohg", '\u{10D30}'),
    ("saur", '\u{A8D0}'),
    ("segment", '\u{1FBF0}'),
    ("shrd", '\u{111D0}'),
    ("sind", '\u{112F0}'),
    ("sinh", '\u{0DE6}'),
    ("sora", '\u{110F0}'),
    ("sund", '\u{1BB0}'),
    ("sunu", '\u{11BF0}'),
    ("takr", '\u{116C0}'),
    ("talu", '\u{19D0}'),
    ("tamldec", '௦'),
    ("telu", '౦'),
    ("thai", '๐'),
    ("tibt", '༠'),
    ("tirh", '\u{114D0}'),
    ("tnsa", '\u{16AC0}'),
    ("tols", '\u{11DE0}'),
    ("vaii", '\u{A620}'),
    ("wara", '\u{118E0}'),
    ("wcho", '\u{1E2F0}'),
];

/// All 45 ECMA-402 sanctioned simple unit identifiers (sorted).
pub(crate) const SUPPORTED_UNITS: &[&str] = &[
    "acre", "bit", "byte", "celsius", "centimeter", "day", "degree", "fahrenheit", "fluid-ounce",
    "foot", "gallon", "gigabit", "gigabyte", "gram", "hectare", "hour", "inch", "kilobit",
    "kilobyte", "kilogram", "kilometer", "liter", "megabit", "megabyte", "meter", "microsecond",
    "mile", "mile-scandinavian", "milliliter", "millimeter", "millisecond", "minute", "month",
    "nanosecond", "ounce", "percent", "petabyte", "pound", "second", "stone", "terabit",
    "terabyte", "week", "yard", "year",
];

/// Supported locales for `ResolveLocale` & `supportedLocalesOf` (canonical BCP 47).
pub(crate) const AVAILABLE_LOCALES: &[&str] = &[
    "af", "af-NA", "af-ZA", "am", "am-ET", "ar", "ar-001", "ar-AE", "ar-BH", "ar-DJ", "ar-DZ",
    "ar-EG", "ar-EH", "ar-ER", "ar-IL", "ar-IQ", "ar-JO", "ar-KM", "ar-KW", "ar-LB", "ar-LY",
    "ar-MA", "ar-MR", "ar-OM", "ar-PS", "ar-QA", "ar-SA", "ar-SD", "ar-SO", "ar-SS", "ar-SY",
    "ar-TD", "ar-TN", "ar-YE", "as", "as-IN", "az", "az-AZ", "az-Cyrl", "az-Cyrl-AZ", "az-Latn",
    "az-Latn-AZ", "be", "be-BY", "bg", "bg-BG", "bn", "bn-BD", "bn-IN", "bs", "bs-BA", "bs-Cyrl",
    "bs-Cyrl-BA", "bs-Latn", "bs-Latn-BA", "ca", "ca-AD", "ca-ES", "ca-FR", "ca-IT", "cs", "cs-CZ",
    "cy", "cy-GB", "da", "da-DK", "da-GL", "de", "de-AT", "de-BE", "de-CH", "de-DE", "de-IT",
    "de-LI", "de-LU", "el", "el-CY", "el-GR", "en", "en-001", "en-150", "en-AE", "en-AG", "en-AI",
    "en-AS", "en-AT", "en-AU", "en-BB", "en-BE", "en-BI", "en-BM", "en-BS", "en-BW", "en-BZ",
    "en-CA", "en-CC", "en-CH", "en-CK", "en-CM", "en-CX", "en-CY", "en-CZ", "en-DE", "en-DG",
    "en-DK", "en-DM", "en-EE", "en-ER", "en-ES", "en-FI", "en-FJ", "en-FK", "en-FM", "en-FR",
    "en-GB", "en-GD", "en-GE", "en-GG", "en-GH", "en-GI", "en-GM", "en-GS", "en-GU", "en-GY",
    "en-HK", "en-HU", "en-ID", "en-IE", "en-IL", "en-IM", "en-IN", "en-IO", "en-IT", "en-JE",
    "en-JM", "en-JP", "en-KE", "en-KI", "en-KN", "en-KY", "en-LC", "en-LR", "en-LS", "en-LT",
    "en-LV", "en-MG", "en-MH", "en-MO", "en-MP", "en-MS", "en-MT", "en-MU", "en-MV", "en-MW",
    "en-MY", "en-NA", "en-NF", "en-NG", "en-NL", "en-NO", "en-NR", "en-NU", "en-NZ", "en-PG",
    "en-PH", "en-PK", "en-PL", "en-PN", "en-PR", "en-PT", "en-PW", "en-RO", "en-RW", "en-SB",
    "en-SC", "en-SD", "en-SE", "en-SG", "en-SH", "en-SI", "en-SK", "en-SL", "en-SS", "en-SX",
    "en-SZ", "en-TC", "en-TK", "en-TO", "en-TT", "en-TV", "en-TZ", "en-UA", "en-UG", "en-UM",
    "en-US", "en-VC", "en-VG", "en-VI", "en-VU", "en-WS", "en-ZA", "en-ZM", "en-ZW", "eo", "eo-001",
    "es", "es-419", "es-AR", "es-BO", "es-BR", "es-BZ", "es-CL", "es-CO", "es-CR", "es-CU", "es-DO",
    "es-EA", "es-EC", "es-ES", "es-GQ", "es-GT", "es-HN", "es-IC", "es-MX", "es-NI", "es-PA",
    "es-PE", "es-PH", "es-PR", "es-PY", "es-SV", "es-US", "es-UY", "es-VE", "et", "et-EE", "eu",
    "eu-ES", "fa", "fa-AF", "fa-IR", "fi", "fi-FI", "fil", "fil-PH", "fr", "fr-BE", "fr-BF",
    "fr-BI", "fr-BJ", "fr-BL", "fr-CA", "fr-CD", "fr-CF", "fr-CG", "fr-CH", "fr-CI", "fr-CM",
    "fr-DJ", "fr-DZ", "fr-FR", "fr-GA", "fr-GF", "fr-GN", "fr-GP", "fr-GQ", "fr-HT", "fr-KM",
    "fr-LU", "fr-MA", "fr-MC", "fr-MF", "fr-MG", "fr-ML", "fr-MQ", "fr-MR", "fr-MU", "fr-NC",
    "fr-NE", "fr-PF", "fr-PM", "fr-RE", "fr-RW", "fr-SC", "fr-SN", "fr-SY", "fr-TD", "fr-TG",
    "fr-TN", "fr-VU", "fr-WF", "fr-YT", "ga", "ga-GB", "ga-IE", "gl", "gl-ES", "gu", "gu-IN", "gv",
    "gv-IM", "he", "he-IL", "hi", "hi-IN", "hi-Latn", "hi-Latn-IN", "hr", "hr-BA", "hr-HR", "hu",
    "hu-HU", "hy", "hy-AM", "id", "id-ID", "is", "is-IS", "it", "it-CH", "it-IT", "it-SM", "it-VA",
    "ja", "ja-JP", "ka", "ka-GE", "kk", "kk-Arab", "kk-Arab-CN", "kk-CN", "kk-Cyrl", "kk-Cyrl-KZ",
    "kk-KZ", "km", "km-KH", "kn", "kn-IN", "ko", "ko-CN", "ko-KP", "ko-KR", "ky", "ky-KG", "ln",
    "ln-AO", "ln-CD", "ln-CF", "ln-CG", "lo", "lo-LA", "lt", "lt-LT", "lv", "lv-LV", "mk", "mk-MK",
    "ml", "ml-IN", "mn", "mn-MN", "mr", "mr-IN", "ms", "ms-BN", "ms-ID", "ms-MY", "ms-SG", "mt",
    "mt-MT", "my", "my-MM", "nb", "nb-NO", "ne", "ne-IN", "ne-NP", "nl", "nl-AW", "nl-BE", "nl-BQ",
    "nl-CW", "nl-NL", "nl-SR", "nl-SX", "nn", "nn-NO", "no", "no-NO", "or", "or-IN", "pa",
    "pa-Arab", "pa-Arab-PK", "pa-Guru", "pa-Guru-IN", "pa-IN", "pa-PK", "pl", "pl-PL", "ps",
    "ps-AF", "ps-PK", "pt", "pt-AO", "pt-BR", "pt-CH", "pt-CV", "pt-GQ", "pt-GW", "pt-LU", "pt-MO",
    "pt-MZ", "pt-PT", "pt-ST", "pt-TL", "ro", "ro-MD", "ro-RO", "ru", "ru-BY", "ru-KG", "ru-KZ",
    "ru-MD", "ru-RU", "ru-UA", "si", "si-LK", "sk", "sk-SK", "sl", "sl-SI", "sq", "sq-AL", "sq-MK",
    "sq-XK", "sr", "sr-BA", "sr-Cyrl", "sr-Cyrl-BA", "sr-Cyrl-ME", "sr-Cyrl-RS", "sr-Cyrl-XK",
    "sr-Latn", "sr-Latn-BA", "sr-Latn-ME", "sr-Latn-RS", "sr-Latn-XK", "sr-ME", "sr-RS", "sr-XK",
    "sv", "sv-AX", "sv-FI", "sv-SE", "sw", "sw-CD", "sw-KE", "sw-TZ", "sw-UG", "ta", "ta-IN",
    "ta-LK", "ta-MY", "ta-SG", "te", "te-IN", "th", "th-TH", "tr", "tr-CY", "tr-TR", "uk", "uk-UA",
    "ur", "ur-IN", "ur-PK", "uz", "uz-AF", "uz-Arab", "uz-Arab-AF", "uz-Cyrl", "uz-Cyrl-UZ",
    "uz-Latn", "uz-Latn-UZ", "uz-UZ", "vi", "vi-VN", "yue", "yue-CN", "yue-HK", "yue-Hans",
    "yue-Hans-CN", "yue-Hant", "yue-Hant-CN", "yue-Hant-HK", "yue-Hant-MO", "yue-MO", "zh", "zh-CN",
    "zh-HK", "zh-Hans", "zh-Hans-CN", "zh-Hans-HK", "zh-Hans-MO", "zh-Hans-MY", "zh-Hans-SG",
    "zh-Hant", "zh-Hant-HK", "zh-Hant-MO", "zh-Hant-MY", "zh-Hant-TW", "zh-MO", "zh-MY", "zh-SG",
    "zh-TW", "zu", "zu-ZA",
];

#[inline]
pub(crate) fn numbering_zero(ns: &str) -> Option<char> {
    NUMBERING_SYSTEMS.binary_search_by_key(&ns, |&(k, _)| k).ok().map(|i| NUMBERING_SYSTEMS[i].1)
}

#[inline]
pub(crate) fn canonical_calendar(cal: &str) -> Option<&'static str> {
    let lower = cal.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "islamicc" => "islamic-civil",
        "ethiopic-amete-alem" => "ethioaa",
        other => other,
    };
    SUPPORTED_CALENDARS.binary_search(&mapped).ok().map(|i| SUPPORTED_CALENDARS[i])
}

/// Transliterates ASCII digits `0..=9` in `s` to the digits of `ns`.
pub(crate) fn transliterate_digits(s: &str, ns: &str) -> String {
    if ns == "latn" {
        return s.to_string();
    }
    let Some(zero) = numbering_zero(ns) else {
        return s.to_string();
    };
    let mut out = String::with_capacity(s.len() * 2);
    out.extend(s.chars().map(|ch| match ch.to_digit(10) {
        Some(digit) if zero == HANIDEC[0] => HANIDEC[digit as usize],
        Some(digit) => char::from_u32(zero as u32 + digit).expect("decimal digit range"),
        None => ch,
    }));
    out
}

/// Default hour cycles for a locale (`getHourCycles`).
pub(crate) fn default_hour_cycles(lang: &str, region: &str) -> &'static [&'static str] {
    match region {
        "US" | "CA" | "AU" | "NZ" | "PH" | "IN" | "PK" | "EG" | "SA" | "CO" | "MX" | "MY"
        | "SG" | "BD" | "GH" | "IE" | "JM" | "JO" | "KE" | "KW" | "LB" | "NG" | "OM" | "PR"
        | "QA" | "TT" | "TW" | "HK" | "MO" | "KR" => &["h12"],
        "JP" => if lang == "ja" { &["h23"] } else { &["h12"] },
        "CN" | "DE" | "FR" | "GB" | "ES" | "IT" | "NL" | "BE" | "CH" | "AT" | "SE" | "NO"
        | "DK" | "FI" | "PL" | "RU" | "UA" | "BR" | "PT" | "CZ" | "SK" | "HU" | "RO" | "BG"
        | "HR" | "SI" | "RS" | "GR" | "TR" | "IL" | "IR" | "TH" | "VN" | "ID" | "ZA" | "AR"
        | "CL" | "PE" | "UY" | "EC" | "VE" | "IS" | "LT" | "LV" | "EE" => &["h23"],
        _ => match lang {
            "en" => &["h12"],
            _ => &["h23"],
        },
    }
}

/// Preferred calendars for a region (`getCalendars`).
pub(crate) fn default_calendars_for_region(region: &str) -> &'static [&'static str] {
    match region {
        "TH" => &["buddhist", "gregory"],
        "IR" | "AF" => &["persian", "gregory", "islamic-civil", "islamic-tbla"],
        "SA" => &["gregory", "islamic-umalqura", "islamic-rgsa"],
        "IL" => &["gregory", "hebrew"],
        "ET" => &["gregory", "ethiopic"],
        "JP" => &["gregory", "japanese"],
        "TW" => &["gregory", "roc", "chinese"],
        "CN" | "HK" | "MO" | "SG" => &["gregory", "chinese"],
        "KR" => &["gregory", "dangi"],
        "IN" => &["gregory", "indian"],
        "EG" | "IQ" | "JO" | "KW" | "LB" | "LY" | "MA" | "OM" | "PK" | "QA" | "SD" | "SY"
        | "TN" | "YE" | "AE" | "BH" | "DZ" => &["gregory", "islamic-civil", "islamic-tbla"],
        _ => &["gregory"],
    }
}

/// Week info `(first_day_1_to_7, weekend_days)` for a region (CLDR `weekData`).
/// 1=Mon, 2=Tue, 3=Wed, 4=Thu, 5=Fri, 6=Sat, 7=Sun.
pub(crate) fn week_info_for_region(region: &str) -> (u8, &'static [u8]) {
    let first_day = match region {
        "US" | "CA" | "BR" | "JP" | "KR" | "CN" | "TW" | "HK" | "MO" | "IL" | "PH" | "MX"
        | "CO" | "PE" | "VE" | "ZA" | "IN" | "PK" | "BD" | "ID" | "TH" | "SG" | "MY" | "PT"
        | "AR" | "BO" | "CR" | "DO" | "EC" | "GT" | "HN" | "JM" | "KE" | "LA" | "MM" | "NI"
        | "NP" | "PA" | "PR" | "PY" | "SV" | "TT" | "ZW" | "ET" | "SA" | "AE" | "KW" | "QA"
        | "BH" | "EG" | "JO" | "OM" | "SY" | "YE" | "SD" | "LY" | "IQ" | "PS" | "001" => 7,
        "AF" | "DZ" | "DJ" | "IR" | "MV" => 6,
        _ => 1, // Monday (Europe, GB, AU, NZ, RU, etc.)
    };
    let weekend: &'static [u8] = match region {
        "AF" | "IR" => &[4, 5],
        "BH" | "DZ" | "EG" | "IL" | "IQ" | "JO" | "KW" | "LY" | "OM" | "PS" | "QA" | "SA"
        | "SD" | "SY" | "YE" => &[5, 6],
        "IN" | "UG" => &[7],
        "AE" => &[6, 7],
        _ => &[6, 7],
    };
    (first_day, weekend)
}
