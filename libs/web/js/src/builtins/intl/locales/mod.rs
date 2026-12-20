//! Locale tables: what `Intl` formatters look words and patterns up in.
//!
//! A table holds sorted `key value` rows. A regional locale stores only differences
//! from its parent. Base languages share identical patterns through `common`.
//! Tagged rows are `key tag tag: value`, where the tags are languages in `common`
//! and calendar names in `calendars`. Display names, cities and currencies with
//! a common set of keys share an index in `words` or `currencies`.
//!
//! Forms of a value are joined with `|`. In number patterns `#` is the number, `¤` the
//! currency and `-` `+` `%` the signs. Date patterns use the CLDR field letters.
//!
//! The data was observed through the `Intl` API of Node 26 (ICU 78, CLDR 48), not copied from CLDR.

macro_rules! table {
    ($($row:literal,)*) => {
        super::Table {
            text: concat!($($row,)*),
            index: &super::Table::index([$($row,)*]),
        }
    };
}

mod ar;
mod bg;
mod ca;
mod common;
mod cs;
mod currencies;
mod da;
mod de;
mod el;
mod en;
mod es;
mod fa;
mod fi;
mod fr;
mod he;
mod hi;
mod hr;
mod hu;
mod id;
mod it;
mod ja;
mod ko;
mod nb;
mod nl;
mod pl;
mod pt;
mod ro;
mod ru;
mod sk;
mod sv;
mod th;
mod tr;
mod uk;
mod vi;
mod words;
mod zh;

#[derive(Debug)]
pub struct Locale {
    pub tag: &'static str,
    pub parent: Option<&'static Locale>,
    /// Month, weekday and era names, date and time patterns by skeleton, and range patterns.
    dates: Table,
    /// Calendar overrides by skeleton. Calendars with the same pattern share one row.
    calendars: Table,
    /// Number symbols, sign and currency patterns, compact forms.
    numbers: Table,
    /// `symbol|narrow symbol|name|plural names…` by currency code.
    /// Empty plural forms use the name.
    currencies: Words,
    /// Unit patterns by `unit.width` (`l`, `s`, `n`), one for each plural category.
    units: Table,
    /// Relative-time patterns by `unit.width` and `-`, `+`, or `=` for the phrases.
    relative: Table,
    /// List separators: two items, last, middle, and the first where it differs.
    lists: Table,
    /// Display names of languages, regions, scripts, calendars, date fields and `@` cities.
    words: Words,
    /// Time-zone names: `%` metazones and how an offset or a place is written.
    zones: Table,
}

#[derive(Debug)]
struct Table {
    text: &'static str,
    index: &'static [(u32, u32)],
}

impl Table {
    // Pack rows into one string without per-row pointers. Store each key's
    // byte range so binary searches never scan through the translations.
    const fn index<const N: usize>(rows: [&str; N]) -> [(u32, u32); N] {
        let mut result = [(0, 0); N];
        let mut offset = 0;
        let mut i = 0;
        while i < N {
            let row = rows[i].as_bytes();
            let mut key_len = 0;
            while row[key_len] != b' ' {
                key_len += 1;
            }
            result[i] = (offset as u32, (offset + key_len) as u32);
            offset += row.len();
            i += 1;
        }
        assert!(offset <= u32::MAX as usize);
        result
    }

    fn key(&self, (start, end): (u32, u32)) -> &'static str {
        &self.text[start as usize..end as usize]
    }

    fn row(&self, i: usize) -> &'static str {
        let start = self.index[i].1 as usize + 1;
        let end = self.index.get(i + 1).map_or(self.text.len(), |&(next, _)| next as usize);
        &self.text[start..end]
    }

    fn lookup(&self, key: &str) -> Option<&'static str> {
        let i = self.index.binary_search_by_key(&key, |&at| self.key(at)).ok()?;
        Some(self.row(i))
    }

    /// Each row with this key lists the tags that use its value.
    fn tagged(&self, key: &str, tag: &str) -> Option<&'static str> {
        let start = self.index.partition_point(|&at| self.key(at) < key);
        for (i, &bounds) in self.index.iter().enumerate().skip(start) {
            if self.key(bounds) != key {
                break;
            }
            let (tags, value) = self.row(i).split_once(": ")?;
            if tags == "*" || tags == tag || tags.split_ascii_whitespace().any(|t| t == tag) {
                return Some(value);
            }
        }
        None
    }
}

#[derive(Clone, Copy, Debug)]
enum Words {
    Local(&'static Table),
    Shared(&'static Table, usize),
}

impl Words {
    fn lookup(self, key: &str) -> Option<&'static str> {
        let (row, column) = match self {
            Self::Local(rows) => return rows.lookup(key),
            Self::Shared(table, index) => (table.lookup(key)?, index),
        };
        let mut columns = row.split('~');
        let first = columns.next()?.trim_end_matches(' ');
        let value = if column == 0 || first.len() == row.len() {
            first
        } else {
            columns.nth(column - 1)?.trim_matches(' ')
        };
        match value {
            "-" => None,
            "=" => Some(first),
            _ => Some(value),
        }
    }
}

/// Every locale with tables, sorted by tag.
static LOCALES: &[&Locale] = &[
    &ar::AR, &ar::AR_AE, &ar::AR_IQ, &ar::AR_SA, &bg::BG, &ca::CA, &cs::CS, &da::DA, &de::DE,
    &de::DE_AT, &de::DE_CH, &el::EL, &en::EN, &en::EN_001, &en::EN_AU, &en::EN_CA, &en::EN_GB,
    &en::EN_IE, &en::EN_IN, &en::EN_NZ, &en::EN_SG, &en::EN_ZA, &es::ES, &es::ES_419, &es::ES_AR,
    &es::ES_CL, &es::ES_CO, &es::ES_MX, &es::ES_US, &fa::FA, &fi::FI, &fr::FR, &fr::FR_BE,
    &fr::FR_CA, &fr::FR_CH, &he::HE, &hi::HI, &hr::HR, &hu::HU, &id::ID, &it::IT, &it::IT_CH,
    &ja::JA, &ko::KO, &nb::NB, &nl::NL, &nl::NL_BE, &pl::PL, &pt::PT, &pt::PT_PT, &ro::RO, &ru::RU,
    &sk::SK, &sv::SV, &th::TH, &tr::TR, &uk::UK, &vi::VI, &zh::ZH, &zh::ZH_HANT, &zh::ZH_HANT_HK,
];

/// The locale a regional one without tables is closest to.
fn relative(tag: &str) -> Option<&'static str> {
    let (language, region) = tag.split_once('-')?;
    Some(match (language, region) {
        ("ar", "IL" | "JO" | "LB" | "PS" | "SY") => "ar-IQ",
        ("ar", "001" | "DZ" | "EH" | "LY" | "MA" | "TN") => "ar-AE",
        ("ar", "EG") => "ar",
        ("ar", _) => "ar-SA",
        ("de", "LI") => "de-CH",
        ("en", "AS" | "BI" | "GU" | "JP" | "MH" | "MP" | "PH" | "PR" | "UM" | "US" | "VI") => "en",
        ("en", _) => "en-001",
        ("es", "EA" | "ES" | "GQ" | "IC" | "PH") => "es",
        ("es", _) => "es-419",
        ("nn" | "no", _) => "nb",
        ("pt", "BR") => "pt",
        ("pt", _) => "pt-PT",
        ("zh", "TW") => "zh-Hant",
        ("zh", "HK" | "MO" | "Hant-MO") => "zh-Hant-HK",
        _ => return None,
    })
}

/// The tables for a canonical locale tag: its own, its closest relative's, its language's, else English.
pub(crate) fn find(tag: &str) -> &'static Locale {
    let table = |tag: &str| LOCALES.binary_search_by_key(&tag, |locale| locale.tag).ok().map(|at| LOCALES[at]);
    let mut name = match tag {
        // The table for `ar` is the Egyptian one, with Arabic digits.
        "ar" => "ar-AE",
        "nn" | "no" => "nb",
        _ => tag,
    };
    loop {
        if let Some(locale) = table(name).or_else(|| relative(name).and_then(table)) {
            return locale;
        }
        match name.rfind('-') {
            Some(end) => name = &name[..end],
            None => return &en::EN,
        }
    }
}

impl Locale {
    fn resolve(&'static self, lookup: impl Fn(&'static Locale) -> Option<&'static str>) -> Option<&'static str> {
        let mut locale = self;
        loop {
            if let Some(value) = lookup(locale) {
                return Some(value);
            }
            locale = locale.parent?;
        }
    }

    pub(crate) fn list(&'static self, key: &str) -> Option<&'static str> {
        self.resolve(|locale| locale.lists.lookup(key))
    }

    pub(crate) fn relative_time(&'static self, key: &str) -> Option<&'static str> {
        self.resolve(|locale| locale.relative.lookup(key))
    }

    fn shared(&self, table: &Table, key: &str) -> Option<&'static str> {
        if self.parent.is_some() {
            return None;
        }
        table.tagged(key, self.tag)
    }

    pub(crate) fn date(&'static self, key: &str) -> Option<&'static str> {
        let split = key.split_once(':');
        self.resolve(|locale| {
            let local = match split {
                Some((calendar, name)) => locale.calendars.tagged(name, calendar),
                None => locale.dates.lookup(key),
            };
            local.or_else(|| locale.shared(&common::DATES, key))
        })
    }

    pub(crate) fn unit(&'static self, key: &str) -> Option<&'static str> {
        self.resolve(|locale| {
            locale.units.lookup(key).or_else(|| locale.shared(&common::UNITS, key))
        })
    }

    pub(crate) fn number(&'static self, key: &str) -> Option<&'static str> {
        self.resolve(|locale| locale.numbers.lookup(key))
    }

    pub(crate) fn currency(&'static self, code: &str) -> Option<&'static str> {
        self.resolve(|locale| locale.currencies.lookup(code))
    }

    /// A display name. A locale without any has the English ones.
    pub(crate) fn name(&'static self, key: &str) -> Option<&'static str> {
        if key.starts_with('@') {
            return None;
        }
        self.resolve(|locale| match locale.words {
            Words::Local(rows) if rows.index.is_empty() && locale.parent.is_none() => {
                en::EN.words.lookup(key)
            }
            words => words.lookup(key),
        })
    }

    pub(crate) fn zone(&'static self, key: &str) -> Option<&'static str> {
        if key.starts_with('@') {
            self.resolve(|locale| locale.words.lookup(key))
        } else {
            self.resolve(|locale| locale.zones.lookup(key))
        }
    }

    /// The language whose plural rules the forms in these tables follow.
    pub(crate) fn language(&self) -> &'static str {
        super::plural::rules_language(self.tag)
    }
}

/// The form of a `|`-joined value for the `index`-th plural category; a single form serves all.
pub(crate) fn form(value: &'static str, index: usize) -> &'static str {
    let mut forms = value.split('|');
    let first = forms.next().unwrap_or("");
    if index == 0 { first } else { forms.nth(index - 1).unwrap_or(if value.contains('|') { "" } else { first }) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_index(table: &Table, tag: &str) {
        let mut last = "";
        for (i, &bounds) in table.index.iter().enumerate() {
            let key = table.key(bounds);
            assert!(last < key, "{tag} is unsorted at {key}");
            assert_eq!(table.lookup(key), Some(table.row(i)));
            last = key;
        }
    }

    fn check_tagged(table: &Table, mut check: impl FnMut(&str, &str, &str)) {
        let mut last = "";
        let mut seen = std::collections::HashSet::new();
        for (i, &bounds) in table.index.iter().enumerate() {
            let key = table.key(bounds);
            assert!(!key.is_empty() && last <= key, "unsorted at {key}");
            if key != last {
                seen.clear();
                last = key;
            }
            let (tags, value) = table.row(i).split_once(": ").unwrap();
            let mut verify = |tag: &'static str| {
                assert!(seen.insert(tag), "duplicate {tag} {key}");
                assert_eq!(table.tagged(key, tag), Some(value));
                check(tag, key, value);
            };
            if tags == "*" {
                for locale in LOCALES.iter().filter(|l| l.parent.is_none()) {
                    verify(locale.tag);
                }
            } else {
                assert!(!tags.is_empty());
                tags.split_ascii_whitespace().for_each(verify);
            }
        }
    }

    #[test]
    fn common_patterns_resolve_in_the_listed_languages() {
        type Lookup = fn(&'static Locale, &str) -> Option<&'static str>;
        for (table, resolve) in [
            (&common::DATES, Locale::date as Lookup),
            (&common::UNITS, Locale::unit),
        ] {
            check_tagged(table, |tag, key, value| {
                let base = LOCALES.iter().find(|l| l.tag == tag && l.parent.is_none()).expect(tag);
                assert_eq!(resolve(base, key), Some(value), "{tag} {key}");
            });
        }
    }

    #[test]
    fn tables_are_sorted_and_complete() {
        assert!(LOCALES.windows(2).all(|pair| pair[0].tag < pair[1].tag));
        for locale in LOCALES {
            for table in [
                &locale.dates, &locale.numbers, &locale.units,
                &locale.relative, &locale.lists, &locale.zones,
            ] {
                check_index(table, locale.tag);
            }
            check_tagged(&locale.calendars, |calendar, key, value| {
                let full = format!("{calendar}:{key}");
                assert_eq!(locale.date(&full), Some(value), "{} {}", locale.tag, full);
            });
            for words in [locale.words, locale.currencies] {
                let table = match words {
                    Words::Local(table) | Words::Shared(table, _) => table,
                };
                check_index(table, locale.tag);
                if let Words::Shared(_, column) = words {
                    for (i, &bounds) in table.index.iter().enumerate() {
                        let key = table.key(bounds);
                        let forms: Vec<_> = table.row(i).split(" ~ ").collect();
                        let value = if forms.len() > 1 { forms[column] } else { forms[0] };
                        let expected = match value {
                            "-" => None,
                            "=" => Some(forms[0]),
                            _ => Some(value),
                        };
                        assert_eq!(words.lookup(key), expected, "{} {}", locale.tag, key);
                    }
                }
            }
            match locale.words {
                Words::Shared(..) => assert!(locale.words.lookup("lp").is_some(), "{}", locale.tag),
                Words::Local(table) if locale.parent.is_none() => {
                    assert!(table.index.is_empty(), "{} needs a base display-name table", locale.tag);
                }
                _ => {}
            }
            for code in ["USD", "EUR", "JPY"] {
                assert!(locale.currency(code).is_some(), "{} {}", locale.tag, code);
            }
            // Languages that number their months have no names for them.
            let months = locale.date("M3").filter(|names| !names.is_empty());
            assert!(months.is_none_or(|names| names.split('|').count() == 12), "{}", locale.tag);
            assert!(locale.number("sym").is_some() && locale.date("js").is_some(), "{}", locale.tag);
        }
    }
}
