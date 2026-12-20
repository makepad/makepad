//! The Unicode collation behind `Intl.Collator`.
//!
//! A string becomes a row of elements, each with three weights: the primary says which letter it is, the
//! secondary which accent, the tertiary which form. Two strings compare by all primaries first, then by all
//! secondaries, then by all tertiaries; a weight of zero does not take part. An accent has no primary.
//!
//! A language tailors the root order: it gives letters, or groups such as the Czech `ch`, elements of
//! their own, and puts its own script before the others.

use super::collation_data::{
    ACCENTS, IGNORED, JOINED, LAST_PUNCTUATION, LETTERS, RADICALS, RULES, SCRIPTS, SEARCH, VARIANTS,
};
use super::data::{HANIDEC, NUMBERING_SYSTEMS};
use crate::builtins::normalize::{combining_class, normalized};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Element {
    primary: u32,
    secondary: u16,
    tertiary: u8,
    /// 0 small, 1 mixed, 2 capital.
    case: u8,
}

/// Primary weights between two letters of the root order: room for tailored letters.
const STEP: u32 = 64;
/// Hangul jamo take this many steps, all ideographs the ones after the last letter.
const JAMO_STEPS: u32 = 32;
/// The root order of ideographs starts here, counted from the first; before it is room for tailored ones.
const ROOT_HAN: u32 = 0x1_0000;
/// Ideographs of the later blocks, by code point.
const LATER_HAN: u32 = 0x2_0000;
/// Characters without a place of their own, by code point.
const UNLISTED: u32 = 0x40_0000;

/// The secondary weight of a letter without accent, with room on both sides.
const PLAIN: u16 = 10;
/// Letters that differ from others as an accent does, such as `ø`.
const DISTINCT: u16 = 100;
const ACCENT: u16 = 2000;
const ACCENT_STEP: u16 = 8;

/// Added to the tertiary weight of a capital, and for each tailored form.
const CAPITAL: u8 = 5;
const FORM: u8 = 8;

/// How a language orders ideographs.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Han {
    Root,
    /// An order that also holds for compatibility forms.
    Order(&'static str),
    /// These come before the others.
    Common(&'static str),
    /// Each Hangul syllable with the ideographs read as it.
    Read(&'static str),
}

/// What a locale changes in the root order. The rows and their notation are in `collation_data`.
pub(super) struct Rules {
    pub tag: &'static str,
    pub collation: &'static str,
    pub rules: &'static str,
    /// Scripts that come before the others, each by its first letter.
    pub first: &'static str,
    /// Letters that the root order joins and this one does not.
    pub split: &'static str,
    pub han: Han,
    /// Length and iteration marks repeat the kana before them.
    pub kana: bool,
    /// Letter groups also count as one with only the later letters capital.
    pub mixed_case: bool,
    /// The last accent decides instead of the first.
    pub backward: bool,
    /// These rules hold for searches too.
    pub search: bool,
    pub upper_first: bool,
    pub ignore_punctuation: bool,
}

/// How to compare, after the options of `Intl.Collator`.
pub(super) struct Options {
    pub sensitivity: &'static str,
    pub case_first: &'static str,
    pub numeric: bool,
    pub ignore_punctuation: bool,
}

#[derive(Clone, Copy)]
enum Letter {
    Primary { weight: u32, case: u8 },
    Accent(u16),
    /// Sorts as `base`, `rank` forms or accents away from it.
    Variant { rank: u8, case: u8, base: &'static str },
    Ignored,
}

/// The order every language starts from.
struct Root {
    letters: HashMap<char, Letter>,
    hangul: u32,
    han: u32,
    /// Primaries up to this one are punctuation.
    punctuation: u32,
    first_letter: u32,
    zero: u32,
    /// First letter and primary range of each script.
    scripts: Vec<(char, u32, u32)>,
}

/// The characters of an order, with its runs written out.
fn expand(order: &'static str) -> impl Iterator<Item = char> {
    let mut chars = order.chars().peekable();
    let mut run: Option<(u32, u32)> = None;
    std::iter::from_fn(move || {
        if let Some((at, end)) = run {
            run = (at < end).then_some((at + 1, end));
            return char::from_u32(at);
        }
        let c = chars.next()?;
        if chars.next_if_eq(&'\u{1}').is_some() {
            let end = chars.next()? as u32;
            run = Some((c as u32 + 1, end));
        }
        Some(c)
    })
}

/// Places of the characters of an order, by character.
fn places(order: impl Iterator<Item = char>) -> Vec<(char, u32)> {
    let mut places: Vec<(char, u32)> = order.zip(1..).collect();
    places.sort_unstable();
    places
}

fn place(places: &[(char, u32)], c: char) -> Option<u32> {
    places.binary_search_by_key(&c, |&(key, _)| key).ok().map(|at| places[at].1)
}

fn radicals() -> &'static [(char, u32)] {
    static PLACES: OnceLock<Vec<(char, u32)>> = OnceLock::new();
    PLACES.get_or_init(|| places(expand(RADICALS)))
}

fn decomposed(text: &str) -> Vec<char> {
    normalized(text, false, false).as_deref().unwrap_or(text).chars().collect()
}

fn compatible(c: char) -> Option<String> {
    let mut buffer = [0; 4];
    let text: &str = c.encode_utf8(&mut buffer);
    normalized(text, true, false).filter(|s| s != text)
}

fn is_ideograph(c: char) -> bool {
    matches!(c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0x2_0000..=0x2_A6DF | 0x2_A700..=0x2_EE5D | 0x3_0000..=0x3_3479
        | 0xFA0E | 0xFA0F | 0xFA11 | 0xFA13 | 0xFA14 | 0xFA1F | 0xFA21 | 0xFA23 | 0xFA24 | 0xFA27..=0xFA29)
}

const SMALL_KANA: &str = "ぁぃぅぇぉっゃゅょゎゕゖァィゥェォッャュョヮヵヶㇰㇱㇲㇳㇴㇵㇶㇷㇸㇹㇺㇻㇼㇽㇾㇿｧｨｩｪｫｬｭｮｯ";

/// The case of a character: 2 for a capital. Large kana count as capitals.
fn case_of(c: char) -> u8 {
    match c as u32 {
        0xFF61..=0xFFEF | 0x1_F110..=0x1_F189 => return 2,
        0x3041..=0x30FA => return if SMALL_KANA.contains(c) { 0 } else { 2 },
        _ => {}
    }
    let capital = match compatible(c) {
        Some(parts) => parts.chars().any(char::is_uppercase),
        None => c.is_uppercase(),
    };
    if capital { 2 } else { 0 }
}

/// The place of a conjoining jamo among the Hangul primaries: leading, then vowels, then trailing.
fn jamo(c: char) -> Option<u32> {
    let c = c as u32;
    Some(match c {
        0x1100..=0x115F => c - 0x1100,
        0xA960..=0xA97C => 0x60 + c - 0xA960,
        0x1160..=0x11A7 => 0x100 + c - 0x1160,
        0xD7B0..=0xD7C6 => 0x150 + c - 0xD7B0,
        0x11A8..=0x11FF => 0x200 + c - 0x11A8,
        0xD7CB..=0xD7FB => 0x260 + c - 0xD7CB,
        _ => return None,
    })
}

/// The value of a decimal digit of any script.
fn digit(c: char) -> Option<u32> {
    if c.is_ascii() {
        return c.to_digit(10);
    }
    NUMBERING_SYSTEMS.iter().find_map(|&(_, zero)| {
        let digit = (c as u32).wrapping_sub(zero as u32);
        (zero != HANIDEC[0] && digit < 10).then_some(digit)
    })
}

fn root() -> &'static Root {
    static ROOT: OnceLock<Root> = OnceLock::new();
    ROOT.get_or_init(Root::new)
}

impl Root {
    fn new() -> Root {
        let mut letters = HashMap::new();
        let (mut next, mut hangul, mut han) = (STEP, 0, 0);
        for c in expand(LETTERS) {
            match c {
                '가' => {
                    hangul = next;
                    next += JAMO_STEPS * STEP;
                }
                '一' => {
                    han = next;
                    next += STEP;
                }
                _ => {
                    letters.insert(c, Letter::Primary { weight: next, case: case_of(c) });
                    next += STEP;
                }
            }
        }
        for (group, weight) in ACCENTS.split(' ').zip((ACCENT..).step_by(ACCENT_STEP as usize)) {
            letters.extend(expand(group).map(|c| (c, Letter::Accent(weight))));
        }
        for line in VARIANTS.split('\n') {
            let mut chars = line.chars();
            if let (Some(c), Some(rank)) = (chars.next(), chars.next().and_then(|r| r.to_digit(36))) {
                letters.insert(c, Letter::Variant { rank: rank as u8, case: case_of(c), base: chars.as_str() });
            }
        }
        letters.extend(expand(IGNORED).map(|c| (c, Letter::Ignored)));
        let weight = |c: char| match (c, letters.get(&c)) {
            ('가', _) => hangul,
            ('一', _) => han,
            (_, Some(&Letter::Primary { weight, .. })) => weight,
            _ => 0,
        };
        let starts: Vec<(char, u32)> = SCRIPTS.chars().map(|c| (c, weight(c))).collect();
        let ends = starts.iter().skip(1).map(|&(_, start)| start).chain([han + UNLISTED]);
        let scripts = starts.iter().zip(ends).map(|(&(c, start), end)| (c, start, end)).collect();
        let (punctuation, first_letter, zero) = (weight(LAST_PUNCTUATION), weight('a'), weight('0'));
        Root { letters, hangul, han, punctuation, first_letter, zero, scripts }
    }

    /// Adds the elements of one decomposed character.
    fn push(&self, c: char, order: &Tailoring, out: &mut Vec<Element>) {
        let plain = |primary, case| Element { primary, secondary: PLAIN, tertiary: 1, case };
        match self.letters.get(&c) {
            Some(&Letter::Primary { weight, case }) => return out.push(plain(weight, case)),
            Some(&Letter::Accent(secondary)) => {
                return out.push(Element { primary: 0, secondary, tertiary: 1, case: 0 });
            }
            Some(&Letter::Variant { rank, case, base }) => {
                let (base, distinct) = match base.strip_suffix('\u{2}') {
                    Some(base) => (base, true),
                    None => (base, false),
                };
                let start = out.len();
                base.chars().for_each(|b| self.push(b, order, out));
                for element in &mut out[start..] {
                    if distinct {
                        element.secondary = DISTINCT + u16::from(rank) * 32;
                        element.case = case;
                    } else {
                        element.tertiary += rank;
                        element.case = if element.primary != 0 { case } else { 0 };
                    }
                }
                return;
            }
            Some(Letter::Ignored) => return,
            None if (c as u32) < 9 => return,
            None => {}
        }
        if let Some(at) = jamo(c) {
            return out.push(plain(self.hangul + at, 0));
        }
        if is_ideograph(c) {
            let at = place(radicals(), c).unwrap_or(LATER_HAN + c as u32);
            return out.push(plain(self.han + ROOT_HAN + at, 0));
        }
        let start = out.len();
        let mut lower = c.to_lowercase();
        if let (Some(small), None) = (lower.next(), lower.next()) {
            if small != c {
                self.push(small, order, out);
                for element in &mut out[start..] {
                    element.tertiary += CAPITAL;
                    element.case = if element.primary != 0 { 2 } else { 0 };
                }
                return;
            }
        }
        let Some(parts) = compatible(c) else {
            return out.push(plain(self.han + UNLISTED + c as u32, 0));
        };
        for part in parts.chars() {
            if matches!(order.han, Han::Order(_)) && order.push_ideograph(part, out) {
                continue;
            }
            self.push(part, order, out);
        }
        let rank = match c as u32 {
            0xFF61..=0xFFEF | 0x3200..=0x32FF => 3,
            0x3131..=0x318E => 1,
            _ => 2,
        };
        let case = case_of(c);
        for element in &mut out[start..] {
            element.tertiary += rank;
            element.case = if element.primary != 0 { element.case.max(case) } else { 0 };
        }
    }
}

/// A letter or a group of letters with elements of its own.
struct Entry {
    key: Vec<char>,
    elements: Vec<Element>,
}

/// The order of one locale and collation.
pub(super) struct Tailoring {
    /// By first character, and then the longest first.
    entries: Vec<Entry>,
    han: Han,
    /// Places of the tailored ideographs; for `Han::Read` the syllable and the place in it.
    ideographs: Vec<(char, u32)>,
    /// Primary ranges of the scripts that come first.
    first: Vec<(u32, u32)>,
    kana: bool,
    backward: bool,
    /// The element of each ASCII character, if no two of them form a group.
    ascii: Option<Box<[Element; 128]>>,
}

const ROWS: usize = RULES.len();

/// Names an order: a row of `RULES` or none, for sorting or searching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Order {
    row: Option<usize>,
    search: bool,
}

/// The row of `RULES` for a locale or the nearest one above it.
fn row(locale: &str, collation: &str) -> Option<usize> {
    let mut tag = match locale {
        "zh-TW" | "zh-HK" | "zh-MO" => "zh-Hant",
        _ => locale,
    };
    loop {
        if let Ok(at) = RULES.binary_search_by(|row| (row.tag, row.collation).cmp(&(tag, collation))) {
            return Some(at);
        }
        tag = &tag[..tag.rfind('-')?];
    }
}

/// The collation a locale sorts with if none is asked for, the case it puts first, and if it skips punctuation.
pub(super) fn defaults(locale: &str) -> (&'static str, &'static str, bool) {
    let (upper_first, skips) = row(locale, "").map_or((false, false), |at| (RULES[at].upper_first, RULES[at].ignore_punctuation));
    let collation = match row(locale, "").map(|at| RULES[at].tag) {
        Some("zh") => "pinyin",
        Some("zh-Hant") => "stroke",
        _ => "default",
    };
    (collation, if upper_first { "upper" } else { "false" }, skips)
}

impl Order {
    pub(super) fn new(locale: &str, collation: &str, search: bool) -> Order {
        let row = if search {
            let own = if locale.split('-').next() == Some("de") { "phonebk" } else { "" };
            row(locale, own).filter(|&at| RULES[at].search)
        } else {
            row(locale, collation).or_else(|| row(locale, ""))
        };
        Order { row, search }
    }

    /// The order itself, built when it is first used.
    fn tailoring(self) -> &'static Tailoring {
        static SORTING: [OnceLock<Tailoring>; ROWS + 1] = [const { OnceLock::new() }; ROWS + 1];
        static SEARCHING: [OnceLock<Tailoring>; ROWS + 1] = [const { OnceLock::new() }; ROWS + 1];
        let orders = if self.search { &SEARCHING } else { &SORTING };
        orders[self.row.map_or(ROWS, |at| at)].get_or_init(|| {
            let mut order = Tailoring::root(if self.search { SEARCH.split } else { self.row.map_or("", |at| RULES[at].split) });
            if self.search {
                order.add(&SEARCH);
            }
            if let Some(at) = self.row {
                order.add(&RULES[at]);
            }
            order.finish()
        })
    }

    pub(super) fn compare(self, a: &str, b: &str, options: &Options) -> Ordering {
        let order = self.tailoring();
        if let (Some(ascii), false, false) = (&order.ascii, options.numeric, options.ignore_punctuation) {
            if a.is_ascii() && b.is_ascii() {
                let element = |&c: &u8| ascii[c as usize];
                return order.compare(a.as_bytes().iter().map(element), b.as_bytes().iter().map(element), options);
            }
        }
        let elements = |s: &str| {
            let mut elements = order.elements(decomposed(s), options.numeric);
            if options.ignore_punctuation {
                let last = root().punctuation;
                let mut skipping = false;
                elements.retain(|e| {
                    if e.primary != 0 {
                        skipping = e.secondary != 0 && (STEP..=last).contains(&e.primary);
                    }
                    !skipping
                });
            }
            elements
        };
        order.compare(elements(a).into_iter(), elements(b).into_iter(), options)
    }
}

/// The steps of a chain of rules: each an operator and its operand.
fn steps(mut chain: &str) -> impl Iterator<Item = (&str, &str)> {
    std::iter::from_fn(move || {
        let operand = chain.find(|c| !matches!(c, '<' | '='))?;
        let end = chain[operand..].find(['<', '=']).map_or(chain.len(), |at| operand + at);
        let step = (&chain[..operand], &chain[operand..end]);
        chain = &chain[end..];
        Some(step)
    })
}

/// A letter group with the first letter capital, and with all of them, where these have capitals.
fn capitals(item: &str) -> Option<(String, String)> {
    let upper: String = item.chars().flat_map(char::to_uppercase).collect();
    if upper == item || upper.chars().count() != item.chars().count() {
        return None;
    }
    let first = item.chars().next()?;
    Some((first.to_uppercase().chain(item.chars().skip(1)).collect(), upper))
}

/// The hiragana for a kana of full width, small or large.
fn hiragana(c: char) -> Option<char> {
    match c as u32 {
        0x30A1..=0x30F6 => char::from_u32(c as u32 - 0x60),
        0x30F7..=0x30FA => "わゐゑを".chars().nth(c as usize - 0x30F7),
        0x3041..=0x3096 => Some(c),
        _ => None,
    }
}

/// The same for half width.
fn half_width(c: char) -> Option<char> {
    match c as u32 {
        0xFF66..=0xFF6F | 0xFF71..=0xFF9D => compatible(c)?.chars().next().and_then(hiragana),
        _ => None,
    }
}

/// The vowel a length mark after this hiragana stands for.
fn vowel(c: char) -> Option<char> {
    let rows = [
        ('あ', "あかさたなはまやらわぁゃゎゕ"),
        ('い', "いきしちにひみりゐぃ"),
        ('う', "うくすつぬふむゆるぅゅっ"),
        ('え', "えけせてねへめれゑぇゖ"),
        ('お', "おこそとのほもよろをぉょ"),
    ];
    rows.iter().find(|(_, kana)| kana.contains(c)).map(|&(vowel, _)| vowel)
}

/// Thai and Lao vowels, and those of two related scripts, are written before the consonant they follow.
fn precedes_consonant(vowel: char, consonant: char) -> bool {
    let vowel = matches!(vowel as u32,
        0xE40..=0xE44 | 0xEC0..=0xEC4 | 0xAAB5 | 0xAAB6 | 0xAAB9 | 0xAABB | 0xAABC | 0x19B5..=0x19B7 | 0x19BA);
    vowel && matches!(consonant as u32,
        0xE01..=0xE2E | 0xE81..=0xEAE | 0xEDC..=0xEDF | 0xAA80..=0xAAAF | 0x1980..=0x19AB)
}

impl Tailoring {
    /// The root order, where the letters of `split` are their base letter with an accent.
    fn root(split: &str) -> Tailoring {
        let mut order = Tailoring {
            entries: Vec::new(),
            han: Han::Root,
            ideographs: Vec::new(),
            first: Vec::new(),
            kana: false,
            backward: false,
            ascii: None,
        };
        let mut pairs = JOINED.chars();
        let (mut last, mut place) = (None, 0);
        while let (Some(letter), Some(after)) = (pairs.next(), pairs.next()) {
            place = if last == Some(after) { place + 1 } else { 1 };
            last = Some(after);
            let mut elements = Vec::new();
            root().push(after, &order, &mut elements);
            let primary = elements[0].primary + STEP / 2 + place;
            if split.contains(letter) {
                continue;
            }
            let element = Element { primary, secondary: PLAIN, tertiary: 1, case: 0 };
            order.insert(&letter.to_string(), vec![element]);
            if let Some((capital, _)) = capitals(&letter.to_string()) {
                order.insert(&capital, vec![Element { tertiary: 1 + CAPITAL, case: 2, ..element }]);
            }
        }
        order
    }

    fn insert(&mut self, key: &str, elements: Vec<Element>) {
        let entry = Entry { key: decomposed(key), elements };
        let rank = |key: &[char]| (key[0], usize::MAX - key.len());
        let at = self.entries.partition_point(|e| (rank(&e.key), &e.key) < (rank(&entry.key), &entry.key));
        match self.entries.get_mut(at) {
            Some(old) if old.key == entry.key => *old = entry,
            _ => self.entries.insert(at, entry),
        }
    }

    /// The entries that start with `c`, the longest first.
    fn starting(&self, c: char) -> &[Entry] {
        let start = self.entries.partition_point(|e| e.key[0] < c);
        let len = self.entries[start..].partition_point(|e| e.key[0] == c);
        &self.entries[start..start + len]
    }

    fn add(&mut self, rules: &Rules) {
        self.kana = rules.kana;
        self.backward = rules.backward;
        self.han = rules.han;
        match rules.han {
            Han::Root => {}
            Han::Order(order) | Han::Common(order) => self.ideographs = places(expand(order)),
            Han::Read(order) => {
                let (mut syllable, mut at) = (0, 0);
                for c in order.chars() {
                    if ('가'..='힣').contains(&c) {
                        (syllable, at) = (c as u32, 0);
                    } else {
                        at += 1;
                        self.ideographs.push((c, syllable << 8 | at));
                    }
                }
                self.ideographs.sort_unstable();
            }
        }
        // How many letters each root letter has got after it.
        let mut taken: HashMap<u32, u32> = HashMap::new();
        for chain in rules.rules.split_ascii_whitespace() {
            let before = chain.len() - chain.trim_start_matches('^').len();
            let chain = &chain[before..];
            let end = chain.find(['<', '=', '>']).unwrap_or(chain.len());
            let (anchor, rest) = chain.split_at(end);
            let mut current = self.elements(decomposed(anchor), false);
            if let Some(target) = rest.strip_prefix('>') {
                let mut target = self.elements(decomposed(target), false);
                target.iter_mut().for_each(|e| e.tertiary += 1);
                if let Some((title, upper)) = capitals(anchor) {
                    if anchor.chars().count() > 1 {
                        let mut elements = target.clone();
                        elements.iter_mut().for_each(|e| e.case = 0);
                        elements[0].tertiary += CAPITAL;
                        elements[0].case = 2;
                        self.insert(&title, elements);
                    }
                    let capital = |e: &Element| Element { tertiary: e.tertiary + CAPITAL, case: 2, ..*e };
                    self.insert(&upper, target.iter().map(capital).collect());
                }
                self.insert(anchor, target);
                continue;
            }
            match before {
                0 => {}
                1 => current = vec![Element { primary: current[0].primary - STEP, secondary: PLAIN, tertiary: 1, case: 0 }],
                _ => current.last_mut().expect("an anchor has elements").secondary -= PLAIN / 2,
            }
            for (step, item) in steps(rest) {
                let last = current.last_mut().expect("an anchor has elements");
                match step {
                    "<" => {
                        let after = current[0].primary;
                        let place = taken.entry(after / STEP).or_default();
                        *place += 1;
                        let primary = after - after % STEP + *place;
                        current = vec![Element { primary, secondary: PLAIN, tertiary: 1, case: 0 }];
                    }
                    "<<" => *last = Element { secondary: last.secondary + 1, tertiary: 1, case: 0, ..*last },
                    "<<<" => last.tertiary += FORM,
                    _ => {}
                }
                let with = |tertiary: u8, case: u8| {
                    current.iter().map(|e| Element { tertiary: e.tertiary + tertiary, case, ..*e }).collect::<Vec<_>>()
                };
                let Some((title, upper)) = capitals(item) else {
                    let case = if item.chars().any(char::is_uppercase) { 2 } else { 0 };
                    self.insert(item, with(0, case));
                    continue;
                };
                let letters = item.chars().count();
                if letters > 1 && title != upper {
                    self.insert(&title, with(CAPITAL, 1));
                    if rules.mixed_case {
                        let first = item.chars().next().map_or(0, char::len_utf8);
                        self.insert(&format!("{}{}", &item[..first], item[first..].to_uppercase()), with(1, 1));
                    }
                }
                self.insert(&upper, with(if letters > 1 { CAPITAL + 1 } else { CAPITAL }, 2));
                self.insert(item, with(0, 0));
            }
        }
        for c in rules.first.chars() {
            let range = root().scripts.iter().find(|&&(first, ..)| first == c);
            self.first.extend(range.map(|&(_, start, end)| (start, end)));
        }
    }

    fn finish(mut self) -> Tailoring {
        let groups = self.entries.iter().any(|e| e.key.len() > 1 && e.key.iter().all(char::is_ascii));
        if !groups {
            let mut ascii = Box::new([Element::default(); 128]);
            for (c, element) in (0u8..).zip(ascii.iter_mut()) {
                *element = self.elements(vec![char::from(c)], false).first().copied().unwrap_or_default();
            }
            self.ascii = Some(ascii);
        }
        self
    }

    fn push_ideograph(&self, c: char, out: &mut Vec<Element>) -> bool {
        let Some(at) = place(&self.ideographs, c) else {
            return false;
        };
        if let Han::Read(_) = self.han {
            let syllable = char::from_u32(at >> 8).unwrap_or(c).to_string();
            decomposed(&syllable).into_iter().for_each(|jamo| root().push(jamo, self, out));
            if let Some(last) = out.last_mut() {
                last.secondary = DISTINCT + (at & 0xFF) as u16;
            }
        } else {
            out.push(Element { primary: root().han + at, secondary: PLAIN, tertiary: 1, case: 0 });
        }
        true
    }

    fn push(&self, c: char, out: &mut Vec<Element>) {
        if let Some(entry) = self.starting(c).last().filter(|e| e.key.len() == 1) {
            out.extend_from_slice(&entry.elements);
        } else if !self.push_ideograph(c, out) {
            root().push(c, self, out);
        }
    }

    /// The longest letter group at `at`: the entry, and how many characters of it are adjacent. Accents that
    /// lie between two parts without blocking them are passed over; the parts after them are blanked.
    fn group(&self, text: &mut [char], at: usize) -> Option<(&Entry, usize)> {
        let entries = self.starting(text[at]);
        'entry: for entry in entries.iter().take_while(|e| e.key.len() > 1) {
            let mut taken: Vec<usize> = Vec::new();
            let mut adjacent = 1;
            for (n, &part) in entry.key.iter().enumerate().skip(1) {
                if taken.is_empty() && text.get(at + adjacent) == Some(&part) {
                    adjacent += 1;
                    continue;
                }
                let class = combining_class(part as u32);
                if class == 0 || n > 1 && !entries.iter().any(|e| e.key == entry.key[..n]) {
                    continue 'entry;
                }
                let mut blocked = 0;
                let mut found = None;
                for (i, &c) in text.iter().enumerate().skip(at + adjacent) {
                    if taken.contains(&i) {
                        continue;
                    }
                    let between = combining_class(c as u32);
                    if between == 0 {
                        break;
                    }
                    if c == part && class > blocked {
                        found = Some(i);
                        break;
                    }
                    blocked = blocked.max(between);
                }
                match found {
                    Some(i) => taken.push(i),
                    None => continue 'entry,
                }
            }
            for i in taken {
                text[i] = '\0';
            }
            return Some((entry, adjacent));
        }
        None
    }

    /// The elements of a kana in Japanese order, where scripts and widths do not differ. A length mark
    /// stands for the vowel before it and an iteration mark for the kana.
    fn kana(&self, text: &[char], at: usize, out: &mut Vec<Element>) -> bool {
        let c = text[at];
        let mut push = |kana: char, tertiary: u8, case: u8| {
            let start = out.len();
            root().push(kana, self, out);
            out[start].tertiary = tertiary;
            out[start].case = case;
        };
        if let Some(kana) = hiragana(c).or_else(|| half_width(c)) {
            let small = SMALL_KANA.contains(c);
            push(kana, if small { 2 } else { 4 }, if small { 0 } else { 2 });
            return true;
        }
        if !matches!(c, 'ー' | 'ゝ' | 'ゞ' | 'ヽ' | 'ヾ') {
            let start = out.len();
            let other = matches!(c as u32, 0x3040..=0x30FF | 0x31F0..=0x31FF | 0x32D0..=0x32FE | 0xFF9E | 0xFF9F);
            if !other || matches!(c, '゠' | '・') {
                return false;
            }
            root().push(c, self, out);
            out[start..].iter_mut().filter(|e| e.primary != 0).for_each(|e| e.tertiary += 6);
            return true;
        }
        let back = |n: usize| at.checked_sub(n).map(|i| text[i]);
        let voiced = back(1) == Some('\u{3099}');
        let Some(before) = back(if voiced || back(1) == Some('\u{309A}') { 2 } else { 1 }) else {
            return false;
        };
        if c == 'ー' {
            // The small kana for Ainu stand apart.
            let ainu = "ㇰㇱㇲㇳㇴㇵㇶㇷㇸㇹㇺㇻㇼㇽㇾㇿ".chars().position(|k| k == before);
            let vowel = match ainu {
                Some(i) => "ういうおうあいうえおうあいうえお".chars().nth(i),
                None => hiragana(before).or_else(|| half_width(before)).and_then(vowel),
            };
            vowel.into_iter().for_each(|v| push(v, 1, 0));
            return vowel.is_some();
        }
        let Some(kana) = hiragana(before).filter(|_| matches!(c, 'ゝ' | 'ゞ') == (before < 'ァ')) else {
            return false;
        };
        push(kana, 3, 0);
        if voiced && matches!(kana, 'か' | 'け') {
            root().push('\u{3099}', self, out);
        }
        true
    }

    /// The elements of a decomposed text. With `numeric` a run of digits is one number.
    fn elements(&self, mut text: Vec<char>, numeric: bool) -> Vec<Element> {
        let mut out = Vec::with_capacity(text.len());
        let mut at = 0;
        while at < text.len() {
            let c = text[at];
            if numeric && digit(c).is_some() {
                let digits = text[at..].iter().map_while(|&c| digit(c));
                at += digits.clone().count();
                let number = |weight| Element { primary: 1 + weight, ..Element::default() };
                let value: Vec<Element> = digits.skip_while(|&d| d == 0).map(number).collect();
                // Before all single digits; then the length decides, and then the digits.
                out.push(Element { primary: root().zero - 1, secondary: PLAIN, tertiary: 1, case: 0 });
                out.push(number(value.len() as u32));
                out.extend(value);
                continue;
            }
            if let Some((entry, adjacent)) = self.group(&mut text, at) {
                out.extend_from_slice(&entry.elements);
                at += adjacent;
                continue;
            }
            if self.kana && self.kana(&text, at, &mut out) {
                at += 1;
                continue;
            }
            if text.get(at + 1).is_some_and(|&next| precedes_consonant(c, next)) {
                text.swap(at, at + 1);
                self.push(text[at], &mut out);
                at += 1;
            }
            self.push(text[at], &mut out);
            at += 1;
        }
        out
    }

    fn compare(
        &self,
        a: impl DoubleEndedIterator<Item = Element> + Clone,
        b: impl DoubleEndedIterator<Item = Element> + Clone,
        options: &Options,
    ) -> Ordering {
        let first_letter = root().first_letter;
        let primary = |e: Element| {
            let script = if e.primary < first_letter || self.first.is_empty() {
                0
            } else {
                let own = self.first.iter().position(|&(start, end)| (start..end).contains(&e.primary));
                own.map_or(usize::MAX, |at| at + 1)
            };
            (e.primary != 0).then_some((script, e.primary))
        };
        let order = a.clone().filter_map(primary).cmp(b.clone().filter_map(primary));
        if order.is_ne() || options.sensitivity == "base" {
            return order;
        }
        let case = |e: Element| if options.case_first == "upper" { 2 - e.case } else { e.case };
        if options.sensitivity == "case" {
            let cased = |e: Element| (e.primary != 0 && e.tertiary != 0).then(|| case(e));
            return a.filter_map(cased).cmp(b.filter_map(cased));
        }
        let secondary = |e: Element| (e.secondary != 0).then_some(e.secondary);
        let order = if self.backward {
            a.clone().rev().filter_map(secondary).cmp(b.clone().rev().filter_map(secondary))
        } else {
            a.clone().filter_map(secondary).cmp(b.clone().filter_map(secondary))
        };
        if order.is_ne() || options.sensitivity == "accent" {
            return order;
        }
        let tertiary = |e: Element| {
            let case = if options.case_first == "false" { 0 } else { case(e) };
            (e.tertiary != 0).then_some((case, e.tertiary))
        };
        a.filter_map(tertiary).cmp(b.filter_map(tertiary))
    }
}
