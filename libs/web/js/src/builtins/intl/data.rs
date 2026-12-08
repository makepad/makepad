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
    "big5han", "compat", "dict", "direct", "ducet", "emoji", "eor", "gb2312", "phonebk",
    "phonetic", "pinyin", "reformed", "searchjl", "stroke", "trad", "unihan", "zhuyin",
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
    "USD", "UYU", "UZS", "VED", "VES", "VND", "VUV", "WST", "XAF", "XCD", "XCG", "XDR", "XOF",
    "XPF", "XSU", "YER", "ZAR", "ZMW", "ZWG", "ZWL",
];

/// All 77 CLDR decimal numbering systems with simple 10-digit mappings (sorted).
/// Matches ECMA-402 Table: Numbering System Digits & Unicode 17.0 / CLDR 48.
pub(crate) const NUMBERING_SYSTEMS: &[(&str, &str)] = &[
    ("adlm", "\u{1E950}\u{1E951}\u{1E952}\u{1E953}\u{1E954}\u{1E955}\u{1E956}\u{1E957}\u{1E958}\u{1E959}"),
    ("ahom", "\u{11730}\u{11731}\u{11732}\u{11733}\u{11734}\u{11735}\u{11736}\u{11737}\u{11738}\u{11739}"),
    ("arab", "٠١٢٣٤٥٦٧٨٩"),
    ("arabext", "۰۱۲۳۴۵۶۷۸۹"),
    ("bali", "\u{1B50}\u{1B51}\u{1B52}\u{1B53}\u{1B54}\u{1B55}\u{1B56}\u{1B57}\u{1B58}\u{1B59}"),
    ("beng", "০১২৩৪৫৬৭৮৯"),
    ("bhks", "\u{11C50}\u{11C51}\u{11C52}\u{11C53}\u{11C54}\u{11C55}\u{11C56}\u{11C57}\u{11C58}\u{11C59}"),
    ("brah", "\u{11066}\u{11067}\u{11068}\u{11069}\u{1106A}\u{1106B}\u{1106C}\u{1106D}\u{1106E}\u{1106F}"),
    ("cakm", "\u{11136}\u{11137}\u{11138}\u{11139}\u{1113A}\u{1113B}\u{1113C}\u{1113D}\u{1113E}\u{1113F}"),
    ("cham", "\u{AA50}\u{AA51}\u{AA52}\u{AA53}\u{AA54}\u{AA55}\u{AA56}\u{AA57}\u{AA58}\u{AA59}"),
    ("deva", "०१२३४५६७८९"),
    ("diak", "\u{11950}\u{11951}\u{11952}\u{11953}\u{11954}\u{11955}\u{11956}\u{11957}\u{11958}\u{11959}"),
    ("fullwide", "０１２３４５６７８９"),
    ("gara", "\u{10D40}\u{10D41}\u{10D42}\u{10D43}\u{10D44}\u{10D45}\u{10D46}\u{10D47}\u{10D48}\u{10D49}"),
    ("gong", "\u{11DA0}\u{11DA1}\u{11DA2}\u{11DA3}\u{11DA4}\u{11DA5}\u{11DA6}\u{11DA7}\u{11DA8}\u{11DA9}"),
    ("gonm", "\u{11D50}\u{11D51}\u{11D52}\u{11D53}\u{11D54}\u{11D55}\u{11D56}\u{11D57}\u{11D58}\u{11D59}"),
    ("gujr", "૦૧૨૩૪૫૬૭૮૯"),
    ("gukh", "\u{16130}\u{16131}\u{16132}\u{16133}\u{16134}\u{16135}\u{16136}\u{16137}\u{16138}\u{16139}"),
    ("guru", "੦੧੨੩੪੫੬੭੮੯"),
    ("hanidec", "〇一二三四五六七八九"),
    ("hmng", "\u{16B50}\u{16B51}\u{16B52}\u{16B53}\u{16B54}\u{16B55}\u{16B56}\u{16B57}\u{16B58}\u{16B59}"),
    ("hmnp", "\u{1E140}\u{1E141}\u{1E142}\u{1E143}\u{1E144}\u{1E145}\u{1E146}\u{1E147}\u{1E148}\u{1E149}"),
    ("java", "\u{A9D0}\u{A9D1}\u{A9D2}\u{A9D3}\u{A9D4}\u{A9D5}\u{A9D6}\u{A9D7}\u{A9D8}\u{A9D9}"),
    ("kali", "\u{A900}\u{A901}\u{A902}\u{A903}\u{A904}\u{A905}\u{A906}\u{A907}\u{A908}\u{A909}"),
    ("kawi", "\u{11F50}\u{11F51}\u{11F52}\u{11F53}\u{11F54}\u{11F55}\u{11F56}\u{11F57}\u{11F58}\u{11F59}"),
    ("khmr", "០១២៣៤៥៦៧៨៩"),
    ("knda", "೦೧೨೩೪೫೬೭೮೯"),
    ("krai", "\u{16D70}\u{16D71}\u{16D72}\u{16D73}\u{16D74}\u{16D75}\u{16D76}\u{16D77}\u{16D78}\u{16D79}"),
    ("lana", "\u{1A80}\u{1A81}\u{1A82}\u{1A83}\u{1A84}\u{1A85}\u{1A86}\u{1A87}\u{1A88}\u{1A89}"),
    ("lanatham", "\u{1A90}\u{1A91}\u{1A92}\u{1A93}\u{1A94}\u{1A95}\u{1A96}\u{1A97}\u{1A98}\u{1A99}"),
    ("laoo", "໐໑໒໓໔໕໖໗໘໙"),
    ("latn", "0123456789"),
    ("lepc", "\u{1C40}\u{1C41}\u{1C42}\u{1C43}\u{1C44}\u{1C45}\u{1C46}\u{1C47}\u{1C48}\u{1C49}"),
    ("limb", "\u{1946}\u{1947}\u{1948}\u{1949}\u{194A}\u{194B}\u{194C}\u{194D}\u{194E}\u{194F}"),
    ("mathbold", "\u{1D7CE}\u{1D7CF}\u{1D7D0}\u{1D7D1}\u{1D7D2}\u{1D7D3}\u{1D7D4}\u{1D7D5}\u{1D7D6}\u{1D7D7}"),
    ("mathdbl", "\u{1D7D8}\u{1D7D9}\u{1D7DA}\u{1D7DB}\u{1D7DC}\u{1D7DD}\u{1D7DE}\u{1D7DF}\u{1D7E0}\u{1D7E1}"),
    ("mathmono", "\u{1D7F6}\u{1D7F7}\u{1D7F8}\u{1D7F9}\u{1D7FA}\u{1D7FB}\u{1D7FC}\u{1D7FD}\u{1D7FE}\u{1D7FF}"),
    ("mathsanb", "\u{1D7EC}\u{1D7ED}\u{1D7EE}\u{1D7EF}\u{1D7F0}\u{1D7F1}\u{1D7F2}\u{1D7F3}\u{1D7F4}\u{1D7F5}"),
    ("mathsans", "\u{1D7E2}\u{1D7E3}\u{1D7E4}\u{1D7E5}\u{1D7E6}\u{1D7E7}\u{1D7E8}\u{1D7E9}\u{1D7EA}\u{1D7EB}"),
    ("mlym", "൦൧൨൩൪൫൬൭൮൯"),
    ("modi", "\u{11650}\u{11651}\u{11652}\u{11653}\u{11654}\u{11655}\u{11656}\u{11657}\u{11658}\u{11659}"),
    ("mong", "᠐᠑᠒᠓᠔᠕᠖᠗᠘᠙"),
    ("mroo", "\u{16A60}\u{16A61}\u{16A62}\u{16A63}\u{16A64}\u{16A65}\u{16A66}\u{16A67}\u{16A68}\u{16A69}"),
    ("mtei", "\u{ABF0}\u{ABF1}\u{ABF2}\u{ABF3}\u{ABF4}\u{ABF5}\u{ABF6}\u{ABF7}\u{ABF8}\u{ABF9}"),
    ("mymr", "၀၁၂၃၄၅၆၇၈၉"),
    ("mymrepka", "\u{116DA}\u{116DB}\u{116DC}\u{116DD}\u{116DE}\u{116DF}\u{116E0}\u{116E1}\u{116E2}\u{116E3}"),
    ("mymrpao", "\u{116D0}\u{116D1}\u{116D2}\u{116D3}\u{116D4}\u{116D5}\u{116D6}\u{116D7}\u{116D8}\u{116D9}"),
    ("mymrshan", "\u{1090}\u{1091}\u{1092}\u{1093}\u{1094}\u{1095}\u{1096}\u{1097}\u{1098}\u{1099}"),
    ("mymrtlng", "\u{A9F0}\u{A9F1}\u{A9F2}\u{A9F3}\u{A9F4}\u{A9F5}\u{A9F6}\u{A9F7}\u{A9F8}\u{A9F9}"),
    ("nagm", "\u{1E4F0}\u{1E4F1}\u{1E4F2}\u{1E4F3}\u{1E4F4}\u{1E4F5}\u{1E4F6}\u{1E4F7}\u{1E4F8}\u{1E4F9}"),
    ("newa", "\u{11450}\u{11451}\u{11452}\u{11453}\u{11454}\u{11455}\u{11456}\u{11457}\u{11458}\u{11459}"),
    ("nkoo", "\u{07C0}\u{07C1}\u{07C2}\u{07C3}\u{07C4}\u{07C5}\u{07C6}\u{07C7}\u{07C8}\u{07C9}"),
    ("olck", "\u{1C50}\u{1C51}\u{1C52}\u{1C53}\u{1C54}\u{1C55}\u{1C56}\u{1C57}\u{1C58}\u{1C59}"),
    ("onao", "\u{1E5F1}\u{1E5F2}\u{1E5F3}\u{1E5F4}\u{1E5F5}\u{1E5F6}\u{1E5F7}\u{1E5F8}\u{1E5F9}\u{1E5FA}"),
    ("orya", "୦୧୨୩୪୫୬୭୮୯"),
    ("osma", "\u{104A0}\u{104A1}\u{104A2}\u{104A3}\u{104A4}\u{104A5}\u{104A6}\u{104A7}\u{104A8}\u{104A9}"),
    ("outlined", "\u{1CCF0}\u{1CCF1}\u{1CCF2}\u{1CCF3}\u{1CCF4}\u{1CCF5}\u{1CCF6}\u{1CCF7}\u{1CCF8}\u{1CCF9}"),
    ("rohg", "\u{10D30}\u{10D31}\u{10D32}\u{10D33}\u{10D34}\u{10D35}\u{10D36}\u{10D37}\u{10D38}\u{10D39}"),
    ("saur", "\u{A8D0}\u{A8D1}\u{A8D2}\u{A8D3}\u{A8D4}\u{A8D5}\u{A8D6}\u{A8D7}\u{A8D8}\u{A8D9}"),
    ("segment", "\u{1FBF0}\u{1FBF1}\u{1FBF2}\u{1FBF3}\u{1FBF4}\u{1FBF5}\u{1FBF6}\u{1FBF7}\u{1FBF8}\u{1FBF9}"),
    ("shrd", "\u{111D0}\u{111D1}\u{111D2}\u{111D3}\u{111D4}\u{111D5}\u{111D6}\u{111D7}\u{111D8}\u{111D9}"),
    ("sind", "\u{112F0}\u{112F1}\u{112F2}\u{112F3}\u{112F4}\u{112F5}\u{112F6}\u{112F7}\u{112F8}\u{112F9}"),
    ("sinh", "\u{0DE6}\u{0DE7}\u{0DE8}\u{0DE9}\u{0DEA}\u{0DEB}\u{0DEC}\u{0DED}\u{0DEE}\u{0DEF}"),
    ("sora", "\u{110F0}\u{110F1}\u{110F2}\u{110F3}\u{110F4}\u{110F5}\u{110F6}\u{110F7}\u{110F8}\u{110F9}"),
    ("sund", "\u{1BB0}\u{1BB1}\u{1BB2}\u{1BB3}\u{1BB4}\u{1BB5}\u{1BB6}\u{1BB7}\u{1BB8}\u{1BB9}"),
    ("sunu", "\u{11BF0}\u{11BF1}\u{11BF2}\u{11BF3}\u{11BF4}\u{11BF5}\u{11BF6}\u{11BF7}\u{11BF8}\u{11BF9}"),
    ("takr", "\u{116C0}\u{116C1}\u{116C2}\u{116C3}\u{116C4}\u{116C5}\u{116C6}\u{116C7}\u{116C8}\u{116C9}"),
    ("talu", "\u{19D0}\u{19D1}\u{19D2}\u{19D3}\u{19D4}\u{19D5}\u{19D6}\u{19D7}\u{19D8}\u{19D9}"),
    ("tamldec", "௦௧௨௩௪௫௬௭௮௯"),
    ("telu", "౦౧౨౩౪౫౬౭౮౯"),
    ("thai", "๐๑๒๓๔๕๖๗๘๙"),
    ("tibt", "༠༡༢༣༤༥༦༧༨༩"),
    ("tirh", "\u{114D0}\u{114D1}\u{114D2}\u{114D3}\u{114D4}\u{114D5}\u{114D6}\u{114D7}\u{114D8}\u{114D9}"),
    ("tnsa", "\u{16AC0}\u{16AC1}\u{16AC2}\u{16AC3}\u{16AC4}\u{16AC5}\u{16AC6}\u{16AC7}\u{16AC8}\u{16AC9}"),
    ("tols", "\u{11DE0}\u{11DE1}\u{11DE2}\u{11DE3}\u{11DE4}\u{11DE5}\u{11DE6}\u{11DE7}\u{11DE8}\u{11DE9}"),
    ("vaii", "\u{A620}\u{A621}\u{A622}\u{A623}\u{A624}\u{A625}\u{A626}\u{A627}\u{A628}\u{A629}"),
    ("wara", "\u{118E0}\u{118E1}\u{118E2}\u{118E3}\u{118E4}\u{118E5}\u{118E6}\u{118E7}\u{118E8}\u{118E9}"),
    ("wcho", "\u{1E2F0}\u{1E2F1}\u{1E2F2}\u{1E2F3}\u{1E2F4}\u{1E2F5}\u{1E2F6}\u{1E2F7}\u{1E2F8}\u{1E2F9}"),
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
    "af", "am", "ar", "ar-AE", "ar-EG", "ar-IQ", "ar-SA", "as", "az", "be", "bg", "bn", "bn-BD",
    "bn-IN", "bs", "ca", "cs", "cy", "da", "de", "de-AT", "de-CH", "de-DE", "el", "en", "en-AU",
    "en-CA", "en-GB", "en-IE", "en-IN", "en-NZ", "en-SG", "en-US", "en-ZA", "eo", "es", "es-419",
    "es-AR", "es-CL", "es-CO", "es-ES", "es-MX", "es-US", "et", "eu", "fa", "fa-AF", "fa-IR",
    "fi", "fil", "fr", "fr-BE", "fr-CA", "fr-CH", "fr-FR", "ga", "gl", "gu", "gv", "he", "hi", "hi-IN",
    "hi-Latn", "hr", "hu", "hy", "id", "is", "it", "it-CH", "it-IT", "ja", "ja-JP", "ka", "kk",
    "km", "kn", "ko", "ko-KR", "ky", "ln", "lo", "lt", "lv", "mk", "ml", "mn", "mr", "ms", "mt", "my",
    "nb", "nb-NO", "ne", "nl", "nl-BE", "nl-NL", "nn", "no", "or", "pa", "pa-Arab", "pa-Guru",
    "pl", "pl-PL", "ps", "pt", "pt-BR", "pt-PT", "ro", "ru", "ru-RU", "si", "sk", "sl", "sq",
    "sr", "sr-Cyrl", "sr-Latn", "sv", "sv-SE", "sw", "ta", "te", "th", "th-TH", "tr", "tr-TR",
    "uk", "ur", "ur-IN", "ur-PK", "uz", "vi", "vi-VN", "yue", "zh", "zh-CN", "zh-HK", "zh-Hans",
    "zh-Hans-CN", "zh-Hans-SG", "zh-Hant", "zh-Hant-HK", "zh-Hant-TW", "zh-SG", "zh-TW", "zu",
];

#[inline]
pub(crate) fn numbering_digits(ns: &str) -> Option<&'static str> {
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
    let Some(table) = numbering_digits(ns) else {
        return s.to_string();
    };
    let mut digits = ['0'; 10];
    for (i, ch) in table.chars().take(10).enumerate() {
        digits[i] = ch;
    }
    let mut out = String::with_capacity(s.len() * 2);
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            out.push(digits[(ch as u8 - b'0') as usize]);
        } else {
            out.push(ch);
        }
    }
    out
}

/// Locale-specific number symbols (CLDR).
#[derive(Clone, Copy)]
pub(crate) struct NumberSymbols {
    pub decimal: &'static str,
    pub group: &'static str,
    pub minus: &'static str,
    pub percent: &'static str,
    pub nan: &'static str,
    pub infinity: &'static str,
    pub exp_sep: &'static str,
    pub default_ns: &'static str,
    /// Secondary group size (3 normally, 2 for South Asian `en-IN`/`hi`/`bn`/`ta`...).
    pub secondary_group: usize,
    /// Space before `%` (e.g. `fr`, `de`, `es` use `"\u{a0}"` or `""`).
    pub percent_space: &'static str,
}

pub(crate) const EN_US_SYMBOLS: NumberSymbols = NumberSymbols {
    decimal: ".", group: ",", minus: "-", percent: "%", nan: "NaN", infinity: "∞",
    exp_sep: "E", default_ns: "latn", secondary_group: 3, percent_space: "",
};

/// Returns CLDR number symbols for a canonical locale tag.
pub(crate) fn number_symbols(locale: &str) -> NumberSymbols {
    let base = locale.split("-u-").next().unwrap_or(locale);
    let mut parts = base.split('-');
    let lang = parts.next().unwrap_or("en");
    let mut region = "";
    for p in parts {
        if p.len() == 2 || (p.len() == 3 && p.bytes().all(|b| b.is_ascii_digit())) {
            region = p;
        }
    }
    match (lang, region) {
        ("de", "CH") | ("fr", "CH") | ("it", "CH") => NumberSymbols {
            decimal: ".", group: "\u{2019}", ..EN_US_SYMBOLS
        },
        ("de", _) => NumberSymbols {
            decimal: ",", group: ".", percent_space: "\u{a0}", ..EN_US_SYMBOLS
        },
        ("fr", _) => NumberSymbols {
            decimal: ",", group: "\u{202f}", percent_space: "\u{a0}", ..EN_US_SYMBOLS
        },
        ("es", "MX") | ("es", "US") => EN_US_SYMBOLS,
        ("pt", "PT") => NumberSymbols {
            decimal: ",", group: "\u{a0}", ..EN_US_SYMBOLS
        },
        ("es", _) | ("it", _) | ("nl", _) | ("pt", _) | ("da", _) | ("tr", _) | ("vi", _)
        | ("id", _) | ("el", _) | ("ro", _) | ("hr", _) | ("sl", _) | ("ca", _) | ("sr", _)
        | ("bs", _) | ("is", _) => NumberSymbols {
            decimal: ",", group: ".", ..EN_US_SYMBOLS
        },
        ("ru", _) | ("uk", _) => NumberSymbols {
            decimal: ",", group: "\u{a0}", nan: "не\u{a0}число", ..EN_US_SYMBOLS
        },
        ("pl", _) | ("cs", _) | ("sk", _) | ("hu", _) | ("bg", _) | ("et", _) | ("lv", _)
        | ("lt", _) => NumberSymbols {
            decimal: ",", group: "\u{a0}", ..EN_US_SYMBOLS
        },
        ("sv", _) | ("fi", _) | ("nb", _) | ("nn", _) | ("no", _) => NumberSymbols {
            decimal: ",", group: "\u{a0}", minus: "\u{2212}", ..EN_US_SYMBOLS
        },
        ("zh", "TW") | ("zh", "HK") => NumberSymbols {
            nan: "非數值", ..EN_US_SYMBOLS
        },
        ("zh", _) => NumberSymbols {
            nan: "NaN", ..EN_US_SYMBOLS
        },
        ("ar", "EG") | ("ar", "SA") | ("ar", "IQ") | ("ar", "AE") => NumberSymbols {
            decimal: "\u{066B}", group: "\u{066C}", percent: "\u{066A}",
            nan: "ليس\u{a0}رقمًا", default_ns: "arab", ..EN_US_SYMBOLS
        },
        ("ar", _) => NumberSymbols {
            decimal: ",", group: ".", nan: "ليس\u{a0}رقمًا", ..EN_US_SYMBOLS
        },
        ("fa", _) => NumberSymbols {
            decimal: "\u{066B}", group: "\u{066C}", percent: "\u{066A}",
            default_ns: "arabext", ..EN_US_SYMBOLS
        },
        ("en", "IN") | ("hi", _) | ("bn", _) | ("gu", _) | ("kn", _) | ("ml", _) | ("mr", _)
        | ("or", _) | ("pa", _) | ("ta", _) | ("te", _) => NumberSymbols {
            secondary_group: 2, ..EN_US_SYMBOLS
        },
        _ => EN_US_SYMBOLS,
    }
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
