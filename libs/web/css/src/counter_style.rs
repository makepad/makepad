//! CSS Counter Styles 3. Descriptor validation is shared by the CSSOM and the cascade.
#![forbid(unsafe_code)]

use crate::cssom::css_escape;
use crate::effects::custom_ident;
use crate::parser::{parse_declaration_list, Declaration};
use crate::tokenizer::{serialize, Token};
use crate::values::{comp_ident, comma_items, split_components};
use crate::{ListStyleType, LogicalEdge, MediaQueryList, ViewportCtx};
use makepad_compact_str::CompactStr;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Default)]
enum System {
    #[default]
    Symbolic,
    Cyclic,
    Fixed(i32),
    Numeric,
    Alphabetic,
    Additive,
    Extends(String),
    Builtin(String),
    Disclosure(LogicalEdge, char),
    EastAsian(EastAsian),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Default)]
pub(crate) struct Rule {
    system: System,
    symbols: Vec<String>,
    additive: Vec<(i32, String)>,
    range: Option<Vec<(i64, i64)>>,
    negative: Option<(String, String)>,
    pad: Option<(i32, String)>,
    prefix: Option<String>,
    suffix: Option<String>,
    fallback: Option<String>,
}

pub(crate) fn rule_name(p: &[Token]) -> Option<String> {
    let name = custom_ident(p, &["none", "decimal", "disc", "circle", "square", "disclosure-open", "disclosure-closed"])?;
    Some(canonical_name(name))
}

fn canonical_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if crate::counters::list_style_type(&lower).is_some() || is_predefined(&lower) {
        lower
    } else {
        name.to_owned()
    }
}

fn integer(c: &[Token]) -> Option<i32> {
    crate::calc::parse_integer(c, &Default::default())
}

/// The symbol's text and its specified CSS. An image has no text representation.
fn symbol(c: &[Token]) -> Option<(String, String)> {
    if let [Token::String(s)] = c {
        return Some((s.to_string(), serialize(c)));
    }
    if let Some(s) = custom_ident(c, &[]) {
        return Some((s.into(), css_escape(s)));
    }
    if crate::bg_parse::is_image(c) {
        let cc = crate::color::ColorCtx { current: makepad_web_types::Color::BLACK, dark_mode: false };
        crate::bg_parse::parse_image(c, &Default::default(), cc)?;
        return Some((String::new(), crate::cssom_specified_fx::ser_image_list(c).unwrap_or_else(|| serialize(c))));
    }
    None
}

fn weighted(c: &[Token]) -> Option<((i32, String), String)> {
    let parts = split_components(c);
    let [a, b] = parts.as_slice() else { return None };
    let (n, number, sym) = if let Some(n) = integer(a) { (n, a, b) } else { (integer(b)?, b, a) };
    let n = if matches!(number, [Token::Function(_), ..]) { n.max(0) } else { n };
    let (value, css) = symbol(sym)?;
    (n >= 0).then(|| ((n, value), format!("{n} {css}")))
}

impl Rule {
    /// Invalid declarations do not displace an earlier valid value.
    fn apply(&mut self, d: &Declaration) -> Option<String> {
        if d.important || d.value.iter().any(|t| matches!(t, Token::Function(f)
            if crate::tree_count::needs_element_fn(f) || f.eq_ignore_ascii_case("var") || f.eq_ignore_ascii_case("attr"))) {
            return None;
        }
        let v = &d.value;
        let parts = split_components(v);
        let first = *parts.first()?;
        let ident = |c: &[Token]| custom_ident(c, &["none"]).map(canonical_name);
        match d.name.as_str() {
            "system" => {
                let keyword = comp_ident(first)?.to_ascii_lowercase();
                let mut css = keyword.clone();
                self.system = match (keyword.as_str(), &parts[1..]) {
                    ("cyclic", []) => System::Cyclic,
                    ("symbolic", []) => System::Symbolic,
                    ("alphabetic", []) => System::Alphabetic,
                    ("numeric", []) => System::Numeric,
                    ("additive", []) => System::Additive,
                    ("fixed", []) => System::Fixed(1),
                    ("fixed", [n]) => {
                        let n = integer(n)?;
                        css.push_str(&format!(" {n}"));
                        System::Fixed(n)
                    }
                    ("extends", [s]) => {
                        let name = ident(s)?;
                        css.push_str(&format!(" {}", css_escape(&name)));
                        System::Extends(name)
                    }
                    _ => return None,
                };
                Some(css)
            }
            "negative" | "prefix" | "suffix" | "symbols" => {
                let (values, css): (Vec<_>, Vec<_>) = parts.iter().map(|p| symbol(p)).collect::<Option<Vec<_>>>()?.into_iter().unzip();
                match d.name.as_str() {
                    "symbols" => self.symbols = values,
                    "prefix" if values.len() == 1 => self.prefix = values.into_iter().next(),
                    "suffix" if values.len() == 1 => self.suffix = values.into_iter().next(),
                    "negative" if values.len() <= 2 => self.negative = Some((values[0].clone(), values.get(1).cloned().unwrap_or_default())),
                    _ => return None,
                }
                Some(css.join(" "))
            }
            "additive-symbols" => {
                let mut values = Vec::new();
                let mut css = Vec::new();
                for c in comma_items(v) {
                    let (pair, text) = weighted(c)?;
                    if values.last().is_some_and(|(n, _)| *n <= pair.0) { return None; }
                    values.push(pair);
                    css.push(text);
                }
                self.additive = values;
                Some(css.join(", "))
            }
            "pad" => {
                let (pair, css) = weighted(v)?;
                self.pad = Some(pair);
                Some(css)
            }
            "range" => {
                if crate::shorthand::ident_in(v, &["auto"]) {
                    self.range = Some(Vec::new());
                    return Some("auto".into());
                }
                let bound = |c: &[Token], limit| {
                    if crate::shorthand::ident_in(c, &["infinite"]) { Some((limit, "infinite".to_string())) }
                    else { integer(c).map(|n| (i64::from(n), n.to_string())) }
                };
                let mut ranges = Vec::new();
                let mut css = Vec::new();
                for c in comma_items(v) {
                    let pair = split_components(c);
                    let [a, b] = pair.as_slice() else { return None };
                    let (lo, l) = bound(a, i64::MIN)?;
                    let (hi, h) = bound(b, i64::MAX)?;
                    if lo > hi { return None; }
                    ranges.push((lo, hi));
                    css.push(format!("{l} {h}"));
                }
                self.range = Some(ranges);
                Some(css.join(", "))
            }
            "fallback" | "speak-as" if parts.len() == 1 => {
                let name = ident(first)?;
                if d.name == "fallback" { self.fallback = Some(name.clone()); }
                Some(css_escape(&name))
            }
            _ => None,
        }
    }

    fn valid(&self) -> bool {
        match self.system {
            System::Extends(_) => self.symbols.is_empty() && self.additive.is_empty(),
            System::Numeric | System::Alphabetic => self.symbols.len() >= 2,
            System::Additive => !self.additive.is_empty(),
            _ => !self.symbols.is_empty(),
        }
    }
}

pub(crate) fn css_text(block: &[Token]) -> Option<String> {
    let mut rule = Rule::default();
    let mut decls: Vec<(CompactStr, String)> = Vec::new();
    for d in parse_declaration_list(block) {
        if let Some(css) = rule.apply(&d) {
            // Preserve a textual fallback for consumers without image symbols.
            if !crate::values::components(&d.value).any(crate::bg_parse::is_image) {
                decls.retain(|(name, _)| *name != d.name);
            }
            decls.push((d.name, css));
        }
    }
    rule.valid().then(|| decls.into_iter().map(|(name, css)| format!("{name}: {css};")).collect::<Vec<_>>().join(" "))
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Styles {
    own: HashMap<String, Vec<(Arc<Rule>, Vec<MediaQueryList>, u32)>>,
    pub(crate) outer: Option<Arc<Styles>>,
}

impl Styles {
    pub(crate) fn add(&mut self, name: &str, declarations: &[Declaration], media: &[MediaQueryList], layer: u32) {
        let mut rule = Rule::default();
        for d in declarations {
            if !crate::values::components(&d.value).any(crate::bg_parse::is_image) { rule.apply(d); }
        }
        if rule.valid() {
            self.own.entry(name.to_string()).or_default().push((Arc::new(rule), media.to_vec(), layer));
        }
    }

    /// Stable layer order leaves the last declaration of a name in a layer last.
    pub(crate) fn sort_layers(&mut self, ranks: &[u32]) {
        for declarations in self.own.values_mut() {
            declarations.sort_by_key(|(_, _, layer)| ranks[*layer as usize]);
        }
    }

    fn scopes(&self) -> impl Iterator<Item = &Self> {
        std::iter::successors(Some(self), |scope| scope.outer.as_deref())
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.scopes().any(|scope| scope.own.contains_key(name))
    }

    /// Resolve extends and fallback iteratively. Each member of an extends cycle
    /// extends decimal directly, keeping only its own overrides. Each reference
    /// starts in the tree of the descriptor that supplied it (CSS Shadow §2).
    pub(crate) fn resolve(&self, name: &str, vp: &ViewportCtx) -> Vec<Rule> {
        let find = |(start, name): (usize, &str)| {
            self.scopes().enumerate().skip(start).find_map(|(depth, scope)| {
                scope.own.get(name)?.iter().rev().find(|(_, queries, _)| queries.iter().all(|q| q.matches(vp)))
                    .map(|(rule, _, _)| (depth, rule.as_ref()))
            })
        };
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut next = (0, name.to_owned());
        while seen.insert(next.clone()) {
            let mut path = Vec::new();
            let mut visited = HashMap::new();
            let mut current = (next.0, next.1.as_str());
            let (mut rule, mut fallback_scope) = loop {
                let Some((depth, r)) = find(current) else { break (builtin(current.1), current.0) };
                let key = (depth, current.1);
                if let Some(&start) = visited.get(&key) {
                    path.truncate(start + 1);
                    break (builtin("decimal"), depth);
                }
                visited.insert(key, path.len());
                let System::Extends(parent) = &r.system else { break (r.clone(), depth) };
                path.push((depth, r));
                current = (depth, parent);
            };
            for (depth, r) in path.into_iter().rev() {
                if r.range.is_some() { rule.range.clone_from(&r.range); }
                if r.negative.is_some() { rule.negative.clone_from(&r.negative); }
                if r.pad.is_some() { rule.pad.clone_from(&r.pad); }
                if r.prefix.is_some() { rule.prefix.clone_from(&r.prefix); }
                if r.suffix.is_some() { rule.suffix.clone_from(&r.suffix); }
                if r.fallback.is_some() {
                    rule.fallback.clone_from(&r.fallback);
                    fallback_scope = depth;
                }
            }
            let fallback = rule.fallback.take();
            chain.push(rule);
            let Some(name) = fallback else { break };
            next = (fallback_scope, name);
        }
        chain
    }
}

/// Unicode decimal digit sets with contiguous digits.
fn digits(name: &str) -> Option<char> {
    Some(match name {
        "arabic-indic" => '٠', "bengali" => '০', "cambodian" | "khmer" => '០',
        "devanagari" => '०', "gujarati" => '૦', "gurmukhi" => '੦', "kannada" => '೦',
        "lao" => '໐', "malayalam" => '൦', "mongolian" => '᠐', "myanmar" => '၀',
        "oriya" => '୦', "persian" => '۰', "tamil" => '௦', "telugu" => '౦',
        "thai" => '๐', "tibetan" => '༠',
        _ => return None,
    })
}

pub(crate) fn anonymous(kind: &str, symbols: Vec<String>) -> Option<Rule> {
    let system = match kind {
        "cyclic" => System::Cyclic,
        "numeric" => System::Numeric,
        "alphabetic" => System::Alphabetic,
        "symbolic" => System::Symbolic,
        "fixed" => System::Fixed(1),
        _ => return None,
    };
    let rule = Rule { system, symbols, suffix: Some(" ".into()), ..Rule::default() };
    rule.valid().then_some(rule)
}

/// East Asian numbering groups digits by ten thousands. Chinese retains a
/// single zero across gaps, Japanese and Korean omit empty places.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct EastAsian {
    numbers: &'static str,
    places: &'static str,
    groups: [&'static str; 3],
    negative: &'static str,
    informal: bool,
    chinese: bool,
    korean: bool,
}

impl EastAsian {
    fn for_name(name: &str) -> Option<Self> {
        let (numbers, places, groups, negative) = match name {
            "simp-chinese-informal" => ("零一二三四五六七八九", "十百千", ["万", "亿", "万亿"], "负"),
            "simp-chinese-formal" => ("零壹贰叁肆伍陆柒捌玖", "拾佰仟", ["万", "亿", "万亿"], "负"),
            "trad-chinese-informal" | "cjk-ideographic" => ("零一二三四五六七八九", "十百千", ["萬", "億", "兆"], "負"),
            "trad-chinese-formal" => ("零壹貳參肆伍陸柒捌玖", "拾佰仟", ["萬", "億", "兆"], "負"),
            "japanese-informal" => ("〇一二三四五六七八九", "十百千", ["万", "億", "兆"], "マイナス"),
            "japanese-formal" => ("零壱弐参四伍六七八九", "拾百阡", ["萬", "億", "兆"], "マイナス"),
            "korean-hangul-formal" => ("영일이삼사오육칠팔구", "십백천", ["만", "억", "조"], "마이너스 "),
            "korean-hanja-formal" => ("零壹貳參四五六七八九", "拾百仟", ["萬", "億", "兆"], "마이너스 "),
            "korean-hanja-informal" => ("零一二三四五六七八九", "十百千", ["萬", "億", "兆"], "마이너스 "),
            _ => return None,
        };
        let korean = name.starts_with("korean");
        Some(Self { numbers, places, groups, negative, korean, chinese: !korean && !name.starts_with("japanese"),
            informal: name.ends_with("informal") || name == "cjk-ideographic" })
    }

    fn text(self, value: u64) -> String {
        let number = |i| self.numbers.chars().nth(i).unwrap();
        if value == 0 { return number(0).to_string(); }
        let mut out = String::new();
        let mut gap = false;
        for (group, divisor) in [1, 10_000, 100_000_000, 1_000_000_000_000].into_iter().enumerate().rev() {
            let part = value / divisor % 10000;
            if part == 0 {
                gap |= !out.is_empty();
                continue;
            }
            if self.korean && !out.is_empty() { out.push(' '); }
            for (place, power) in [1, 10, 100, 1000].into_iter().enumerate().rev() {
                let digit = (part / power % 10) as usize;
                if digit == 0 {
                    gap |= !out.is_empty();
                    continue;
                }
                if gap && self.chinese { out.push(number(0)); }
                gap = false;
                let omit_one = self.informal && digit == 1 && if self.chinese {
                    place == 1 && part < 20
                } else {
                    place != 0 || self.korean && group == 1 && part == 1
                };
                if !omit_one { out.push(number(digit)); }
                if place > 0 { out.push(self.places.chars().nth(place - 1).unwrap()); }
            }
            if group > 0 { out.push_str(self.groups[group - 1]); }
        }
        out
    }
}

fn alphabet(name: &str) -> Option<&'static str> {
    Some(match name {
        "hiragana" => "あいうえおかきくけこさしすせそたちつてとなにぬねのはひふへほまみむめもやゆよらりるれろわゐゑをん",
        "katakana" => "アイウエオカキクケコサシスセソタチツテトナニヌネノハヒフヘホマミムメモヤユヨラリルレロワヰヱヲン",
        "hiragana-iroha" => "いろはにほへとちりぬるをわかよたれそつねならむうゐのおくやまけふこえてあさきゆめみしゑひもせす",
        "katakana-iroha" => "イロハニホヘトチリヌルヲワカヨタレソツネナラムウヰノオクヤマケフコエテアサキユメミシヱヒモセス",
        "cjk-earthly-branch" => "子丑寅卯辰巳午未申酉戌亥",
        "cjk-heavenly-stem" => "甲乙丙丁戊己庚辛壬癸",
        _ => return None,
    })
}

fn builtin(name: &str) -> Rule {
    let mut rule = Rule { system: System::Builtin(name.to_owned()), ..Rule::default() };
    if let Some(zero) = digits(name) {
        rule.system = System::Numeric;
        rule.symbols = (0..10).filter_map(|i| char::from_u32(zero as u32 + i)).map(|c| c.to_string()).collect();
    } else if let Some(alphabet) = alphabet(name) {
        if matches!(name, "cjk-earthly-branch" | "cjk-heavenly-stem") {
            rule.system = System::Fixed(1);
            rule.fallback = Some("cjk-decimal".into());
        } else {
            rule.system = System::Alphabetic;
        }
        rule.symbols = alphabet.chars().map(|c| c.to_string()).collect();
        rule.suffix = Some("、".into());
    } else if let Some(east) = EastAsian::for_name(name) {
        rule.system = System::EastAsian(east);
        rule.suffix = Some(if east.korean { ", " } else { "、" }.into());
        rule.negative = Some((east.negative.into(), String::new()));
        rule.fallback = Some("cjk-decimal".into());
    } else if name == "cjk-decimal" {
        rule.system = System::Numeric;
        rule.symbols = "〇一二三四五六七八九".chars().map(|c| c.to_string()).collect();
        rule.range = Some(vec![(0, i64::MAX)]);
        rule.suffix = Some("、".into());
    } else if name == "hebrew" {
        rule.range = Some(vec![(1, 999999)]);
    } else if name == "ethiopic-numeric" {
        rule.range = Some(vec![(1, i64::MAX)]);
        rule.suffix = Some("፦ ".into());
    } else if name == "decimal-leading-zero" {
        rule.system = System::Builtin("decimal".into());
        rule.pad = Some((2, "0".into()));
    } else if matches!(name, "disclosure-open" | "disclosure-closed") {
        let edge = if name == "disclosure-open" { LogicalEdge::BlockEnd } else { LogicalEdge::InlineEnd };
        rule.system = System::Disclosure(edge, disclosure(edge, crate::WritingSpace::default()));
        rule.suffix = Some(" ".into());
    } else if matches!(name, "circle" | "square" | "disc") {
        rule.suffix = Some(" ".into());
    }
    rule
}

fn is_predefined(name: &str) -> bool {
    digits(name).is_some() || EastAsian::for_name(name).is_some() || alphabet(name).is_some()
        || matches!(name, "cjk-decimal" | "lower-armenian" | "hebrew" | "ethiopic-numeric")
}

pub(crate) fn predefined(name: &str) -> Option<Arc<[Rule]>> {
    if !is_predefined(name) { return None; }
    let rule = builtin(name);
    Some(if let Some(fallback) = &rule.fallback {
        let next = builtin(fallback);
        Arc::from([rule, next])
    } else {
        Arc::from([rule])
    })
}

// Use the same repetition limit for symbols(), additive weights and padding.
// Oversized representations use the counter style's fallback.
const MAX_REPETITIONS: usize = 1000;

fn repeated(symbol: &str, count: usize) -> Option<String> {
    if count > MAX_REPETITIONS { return None; }
    let mut text = String::new();
    text.try_reserve_exact(symbol.len().checked_mul(count)?).ok()?;
    for _ in 0..count { text.push_str(symbol); }
    Some(text)
}

fn hebrew(mut value: usize) -> Option<String> {
    if !(1..=999999).contains(&value) { return None }
    let mut out = String::new();
    if value >= 1000 {
        out = hebrew(value / 1000)?;
        out.push('׳');
        value %= 1000;
    }
    while value >= 400 { out.push('ת'); value -= 400; }
    if value >= 100 {
        out.push("קרש".chars().nth(value / 100 - 1)?);
        value %= 100;
    }
    match value {
        15 => out.push_str("טו"),
        16 => out.push_str("טז"),
        _ => {
            if value >= 10 { out.push("יכלמנסעפצ".chars().nth(value / 10 - 1)?); }
            if value % 10 != 0 { out.push("אבגדהוזחט".chars().nth(value % 10 - 1)?); }
        }
    }
    Some(out)
}

/// Base-100 pairs alternate hundreds and ten-thousands separators.
fn ethiopic(value: u64) -> Option<String> {
    if value == 0 { return None }
    let mut out = String::new();
    let top = value.ilog10() / 2;
    for i in (0..=top).rev() {
        let pair = (value / 100u64.pow(i) % 100) as u32;
        let omit_one = pair == 1 && (i % 2 == 1 || i == top && i > 0);
        if pair >= 10 { out.push(char::from_u32(0x1371 + pair / 10)?); }
        if !omit_one && pair % 10 != 0 { out.push(char::from_u32(0x1368 + pair % 10)?); }
        if i > 0 && i % 2 == 0 { out.push('፼'); }
        if i % 2 == 1 && pair != 0 { out.push('፻'); }
    }
    Some(out)
}

pub(crate) fn disclosure(edge: LogicalEdge, space: crate::WritingSpace) -> char {
    ['▴', '▸', '▾', '◂'][space.physical_side(edge)]
}

/// Disclosure symbols point along a logical axis, including through extends
/// and fallback. An inherited chain can change direction at its point of use.
pub(crate) fn orient(chain: &mut Arc<[Rule]>, inherited: &crate::InheritedStyle) -> bool {
    let mut changed = false;
    for i in 0..chain.len() {
        let System::Disclosure(edge, old) = chain[i].system else { continue };
        let glyph = disclosure(edge, inherited.used_writing_space());
        if glyph != old {
            Arc::make_mut(chain)[i].system = System::Disclosure(edge, glyph);
            changed = true;
        }
    }
    changed
}

impl Rule {
    fn representation(&self, value: i64) -> Option<String> {
        let explicit = self.range.as_ref().filter(|r| !r.is_empty());
        if let Some(ranges) = explicit {
            if !ranges.iter().any(|&(lo, hi)| lo <= value && value <= hi) { return None; }
        }
        let signed = match &self.system {
            System::Cyclic | System::Fixed(_) | System::Disclosure(..) => false,
            System::Builtin(n) => !matches!(n.as_str(), "circle" | "square" | "disc"),
            _ => true,
        };
        let n = value.unsigned_abs();
        let count = self.symbols.len() as u64;
        let text = match &self.system {
            System::Disclosure(_, glyph) => glyph.to_string(),
            System::Cyclic => {
                let i = value.rem_euclid(count as i64) as u64;
                self.symbols[(if i == 0 { count } else { i } - 1) as usize].clone()
            }
            System::Fixed(start) => self.symbols.get(usize::try_from(value.checked_sub(i64::from(*start))?).ok()?)?.clone(),
            System::Symbolic if n > 0 && (explicit.is_some() || value > 0) => {
                repeated(&self.symbols[((n - 1) % count) as usize], usize::try_from((n - 1) / count + 1).ok()?)?
            }
            System::Numeric | System::Alphabetic => {
                let alpha = self.system == System::Alphabetic;
                if alpha && (n == 0 || explicit.is_none() && value < 0) { return None; }
                crate::counters::positional_digits(n, count, alpha, |i| self.symbols[i].as_str())
            }
            System::Additive => {
                if explicit.is_none() && value < 0 { return None; }
                let mut rest = n;
                let mut digits = String::new();
                let mut used = false;
                for (weight, sym) in &self.additive {
                    let weight = *weight as u64;
                    if weight == 0 {
                        if n == 0 { digits.push_str(sym); used = true; }
                    } else if rest >= weight {
                        digits.push_str(&repeated(sym, usize::try_from(rest / weight).ok()?)?);
                        rest %= weight;
                        used = true;
                    }
                }
                if !used || rest != 0 { return None; }
                digits
            }
            System::EastAsian(east) if n < 10_000_000_000_000_000 => east.text(n),
            System::Builtin(name) if name == "hebrew" => hebrew(usize::try_from(n).ok()?)?,
            System::Builtin(name) if name == "ethiopic-numeric" => ethiopic(n)?,
            System::Builtin(name) => {
                let lower = name == "lower-armenian";
                let kind = if lower {
                    ListStyleType::Armenian
                } else {
                    crate::counters::list_style_type(&name.to_ascii_lowercase()).unwrap_or(ListStyleType::Decimal)
                };
                match kind {
                    ListStyleType::Decimal => n.to_string(),
                    ListStyleType::UpperRoman | ListStyleType::LowerRoman => {
                        if n == 0 || explicit.is_none() && !(1..=3999).contains(&value) || n / 1000 > MAX_REPETITIONS as u64 { return None; }
                        let roman = crate::counters::roman(n as u32);
                        if kind == ListStyleType::UpperRoman { roman } else { roman.to_ascii_lowercase() }
                    }
                    _ => {
                        if signed && (n == 0 || explicit.is_none() && value < 0) { return None; }
                        let s = crate::counter_text(i64::try_from(n).ok()?, kind);
                        if lower { s.to_lowercase() } else { s }
                    }
                }
            }
            _ => return None,
        };
        let (before, after) = if signed && value < 0 {
            self.negative.as_ref().map_or(("-", ""), |(a, b)| (a.as_str(), b.as_str()))
        } else { ("", "") };
        let pad = if let Some((width, symbol)) = &self.pad {
            let len = [before, &text, after].iter().flat_map(|s| s.chars()).filter(|c| !matches!(c, '\u{300}'..='\u{36f}')).count();
            repeated(symbol, (*width as usize).saturating_sub(len))?
        } else { String::new() };
        Some(format!("{before}{pad}{text}{after}"))
    }
}

pub(crate) fn format(value: i64, chain: &[Rule], marker: bool) -> String {
    let text = chain.iter().find_map(|r| r.representation(value)).unwrap_or_else(|| value.to_string());
    if !marker { return text; }
    let prefix = chain.first().and_then(|r| r.prefix.as_deref()).unwrap_or_default();
    let suffix = chain.first().and_then(|r| r.suffix.as_deref()).unwrap_or(". ");
    format!("{prefix}{text}{suffix}")
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};
    use crate::{counter_text, marker_text, parse_inline_style, parse_stylesheet, Content, CounterState, StyleEngine};

    #[test]
    fn alphabetic_and_numeric_counters_use_distinct_zero_digits() {
        use crate::ListStyleType::{LowerAlpha, LowerGreek, UpperRoman};
        assert_eq!(counter_text(0, LowerAlpha), "0");
        assert_eq!(counter_text(27, LowerAlpha), "aa");
        assert_eq!(counter_text(24, LowerGreek), "ω");
        assert_eq!(counter_text(25, LowerGreek), "αα");
        assert_eq!(marker_text(944, UpperRoman).as_deref(), Some("CMXLIV."));
        for (system, expected) in [("numeric", "yxx"), ("alphabetic", "xy")] {
            let rule = super::anonymous(system, vec!["x".into(), "y".into()]).unwrap();
            assert_eq!(super::format(4, &[rule], false), expected);
        }
    }

    #[test]
    fn exact_integer_declarations_and_chinese_digit_groups() {
        let engine = StyleEngine::new();
        let decls = parse_inline_style("counter-reset: n 123456789 v -2147483647; z-index: 2147483646; order: -16777217");
        let s = engine.compute_style(El("div"), None, &decls, Default::default());
        let mut counters = CounterState::default();
        counters.enter(0, &s, false);
        assert_eq!(counters.value("n"), 123456789);
        assert_eq!(counters.value("v"), -2147483647);
        assert_eq!(read(&s, "counter-reset"), "n 123456789 v -2147483647");
        assert_eq!(read(&s, "z-index"), "2147483646");
        assert_eq!(read(&s, "order"), "-16777217");
        let informal = super::EastAsian::for_name("trad-chinese-informal").unwrap();
        assert_eq!(informal.text(10012), "一萬零十二");
        assert_eq!(informal.text(110), "一百一十");
    }

    #[test]
    fn extended_counter_groups_keep_literal_precision_and_fallback() {
        let engine = StyleEngine::new();
        let css = "counter-reset: a 1000000000000 b 7 c -1000000000000 d 9999999999999999;
            counter-increment: a 100010001 d 1; counter-set: b 1000000010000;
            content: counter(a, japanese-informal) '/' counter(b, korean-hanja-informal)
                '/' counter(c, korean-hangul-formal) '/' counter(d, japanese-formal)";
        let style = engine.compute_style(El("p"), None, &parse_inline_style(css), Default::default());
        assert_eq!(read(&style, "counter-reset"), "a 1000000000000 b 7 c -1000000000000 d 9999999999999999");
        let mut state = CounterState::default();
        state.enter(0, &style, false);
        assert_eq!(state.value("a"), 1_000_100_010_001);
        assert_eq!(state.value("d"), 10_000_000_000_000_000);
        let Content::Items(items) = &style.box_style.misc.content else { panic!() };
        assert_eq!(state.text(items), "一兆一億一万一/一兆 萬/마이너스 일조/一〇〇〇〇〇〇〇〇〇〇〇〇〇〇〇〇");
    }

    #[test]
    fn descriptors_filter_invalid_values_and_normalize_order() {
        let css = super::css_text(&crate::tokenize(r#"system: additive; additive-symbols: V 5, "I" 1;
            additive-symbols: 1 a, 2 b; pad: "*" 3; pad: -1 z; range: 8 5; prefix: inherit;
            negative: "(" ")"; fallback: Foo; speak-as: spell-out; suffix: y !important"#)).unwrap();
        assert_eq!(css, r#"system: additive; additive-symbols: 5 V, 1 "I"; pad: 3 "*"; negative: "(" ")"; fallback: Foo; speak-as: spell-out;"#);
        assert_eq!(super::css_text(&crate::tokenize("system: fixed 1; system: fixed sibling-index(); pad: calc(-1) a; symbols: x")).unwrap(),
            "system: fixed 1; pad: 0 a; symbols: x;");
        for bad in ["system: numeric; symbols: a", "system: extends x; symbols: x", "symbols: default"] {
            assert!(super::css_text(&crate::tokenize(bad)).is_none());
        }
        for name in ["disc", "decimal", "none", "inherit", "hi bye"] {
            assert!(super::rule_name(&crate::tokenize(name)).is_none());
        }
    }

    #[test]
    fn dropping_the_engine_retires_marker_and_curve_handles() {
        let (marker, curve) = {
            let engine = StyleEngine::new();
            let style = engine.compute_style(El("li"), None, &parse_inline_style(
                "list-style-type:'section'; animation:slide 2s linear(0, .8, 1)"), Default::default());
            let marker = style.inherited.list_style_type;
            let timing = style.box_style.anim.as_ref().unwrap().resolved_animations()[0].timing;
            let crate::TimingFunction::Piecewise(curve) = timing else { panic!("expected piecewise easing") };
            assert_eq!(crate::eval_timing(timing, 0.5, false), 0.8);
            assert_eq!(marker_text(1, marker).as_deref(), Some("section"));
            (marker, curve)
        };
        assert_eq!(marker_text(1, marker), None);
        assert!(crate::anim::linear::get(curve).is_none());
    }

    #[test]
    fn markers_use_scoped_layers_ranges_and_cycle_safe_fallbacks() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(r#"
            @counter-style Bin { system: numeric; symbols: "0" "1"; negative: "(" ")"; pad: 5 "0" }
            @counter-style part { system: extends Bin; prefix: "["; suffix: "]"; range: -2 2; fallback: alt }
            @counter-style alt { system: fixed 3; symbols: x y; fallback: part }
            @counter-style pair { system: alphabetic; symbols: A B }
            @counter-style bullet { system: cyclic; symbols: a b }
            @counter-style roman { system: additive; additive-symbols: 5 V, 1 I, 0 Z }
            @counter-style loop { system: extends loop; prefix: sec }
            @layer early { @counter-style pair { symbols: x } }
            @media (width < 0px) { @counter-style pair { symbols: y } }
        "#));
        let style = |name| engine.compute_style(El("li"), None, &parse_inline_style(&format!("list-style-type:{name}")), Default::default()).inherited.list_style_type;
        let part = style("part");
        assert_eq!(marker_text(-2, part).as_deref(), Some("[(010)]"));
        assert_eq!(counter_text(3, part), "x");
        assert_eq!(counter_text(5, part), "5");
        assert_eq!(counter_text(3, style("pair")), "AA");
        assert_eq!(counter_text(-1, style("bullet")), "a");
        assert_eq!(counter_text(7, style("roman")), "VII");
        assert_eq!(counter_text(0, style("roman")), "Z");
        assert_eq!(marker_text(4, style("loop")).as_deref(), Some("sec4. "));
        assert_eq!(counter_text(25, style("arabic-indic")), "٢٥");
        assert_eq!(counter_text(-1006, style("simp-chinese-informal")), "负一千零六");
        assert_eq!(counter_text(10001, style("japanese-informal")), "一万一");
        assert_eq!(marker_text(12, style("korean-hangul-formal")).unwrap(), "일십이, ");
        assert_eq!(marker_text(1, style("hiragana")).unwrap(), "あ、");
        assert_eq!(counter_text(12, style("cjk-earthly-branch")), "亥");
        assert_eq!(counter_text(13, style("cjk-earthly-branch")), "一三");
        assert_eq!(counter_text(101, style("cjk-heavenly-stem")), "一〇一");
        assert_eq!(counter_text(1015, style("hebrew")), "א׳טו");
        assert_eq!(counter_text(10999, style("hebrew")), "י׳תתקצט");
        assert_eq!(counter_text(11000, style("hebrew")), "יא׳");
        assert_eq!(counter_text(15016, style("hebrew")), "טו׳טז");
        assert_eq!(counter_text(999999, style("hebrew")), "תתקצט׳תתקצט");
        assert_eq!(counter_text(1000000, style("hebrew")), "1000000");
        assert_eq!(counter_text(1000001, style("ethiopic-numeric")), "፻፼፩");
        assert_eq!(counter_text(78010092, style("ethiopic-numeric")), "፸፰፻፩፼፺፪");
        assert_eq!(style("bin"), crate::ListStyleType::Decimal);
        assert_eq!(counter_text(2, style("bin")), "2");
        let s = engine.compute_style(El("li"), None, &parse_inline_style("content: counter(i, Bin); counter-reset: i 5"), Default::default());
        let Content::Items(items) = &s.box_style.misc.content else { panic!() };
        let mut counters = CounterState::default();
        counters.enter(1, &s, false);
        assert_eq!(counters.text(items), "00101");
        assert_eq!(read(&s, "content"), "counter(i, Bin)");
    }

    #[test]
    fn counter_styles_follow_declaration_and_descriptor_scopes() {
        let mut document = StyleEngine::new();
        document.add_author_stylesheet(parse_stylesheet("
            @counter-style shared { symbols: outer }
            @counter-style limited { system: fixed 2; symbols: two; fallback: shared }
            div::part(items) { list-style-type: shared }
        "));
        let mut shadow = StyleEngine::new();
        shadow.add_author_stylesheet(parse_stylesheet("
            @counter-style shared { symbols: inner }
            @counter-style derived { system: extends limited }
            @counter-style local { system: extends limited; fallback: shared }
        "));
        shadow.adopt_registry(document.registry(), false);
        let decls = parse_inline_style("list-style-type: derived; content: counter(n, local); counter-reset: n 1");
        let style = shadow.compute_style(El("ol"), None, &decls, Default::default());
        assert_eq!(counter_text(1, style.inherited.list_style_type), "outer");
        assert_eq!(counter_text(2, style.inherited.list_style_type), "two");
        let Content::Items(items) = &style.box_style.misc.content else { panic!() };
        let mut state = CounterState::default();
        state.enter(0, &style, false);
        assert_eq!(state.text(items), "inner");
        let part = crate::PartLevel {
            engine: &document, host: El("div"), names: vec!["items".into()], slotted: false, own: None,
        };
        let ctx = crate::ShadowStyleCtx { parts: &[part], ..Default::default() };
        let list = shadow.compute_style_scoped(El("ol"), None, &[], Default::default(), None, ctx);
        let child = shadow.compute_style(El("li"), Some(&list), &[], Default::default());
        assert_eq!(counter_text(1, child.inherited.list_style_type), "outer");
    }

    #[test]
    fn disclosure_counters_follow_the_element_writing_space() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(r#"
            @counter-style closed { system: extends disclosure-closed; prefix: "("; suffix: ")" }
            @counter-style open { system: extends disclosure-open }
            @counter-style limited { system: fixed 1; symbols: x; fallback: closed }
        "#));
        let decls = parse_inline_style("list-style-type: closed");
        let parent = engine.compute_style(El("ol"), None, &decls, Default::default());
        for (mode, dir, closed, open) in [
            ("horizontal-tb", "rtl", '◂', '▾'),
            ("vertical-rl", "ltr", '▾', '◂'),
            ("vertical-lr", "rtl", '▴', '▸'),
        ] {
            let css = format!("display:list-item; writing-mode:{mode}; direction:{dir};
                content:counter(x, disclosure-closed) counter(x, limited) counter(x, open)");
            let s = engine.compute_style(El("li"), Some(&parent), &parse_inline_style(&css), Default::default());
            let Content::Items(items) = &s.box_style.misc.content else { panic!() };
            assert_eq!(CounterState::default().text(items), format!("{closed}{closed}{open}"));
            assert_eq!(marker_text(0, s.inherited.list_style_type).unwrap(), format!("({closed})"));
        }
        assert_eq!(counter_text(0, parent.inherited.list_style_type), "▸");
    }

    #[test]
    fn generated_content_separates_alternatives_and_inherits_quotes() {
        let engine = StyleEngine::new();
        let parent = engine.compute_style(El("div"), None, &parse_inline_style("quotes: '<' '>'; bookmark-level: 1; bookmark-state: closed"), Default::default());
        let css = r#"content: open-quote counters(i, ".", symbols(symbolic "x")) close-quote / "alt" counter(i, DECIMAL); counter-reset: i 2"#;
        let s = engine.compute_style(El("q"), Some(&parent), &parse_inline_style(css), Default::default());
        assert_eq!(read(&parent, "bookmark-state"), "closed");
        assert_eq!(read(&s, "bookmark-level"), "none");
        assert_eq!(read(&s, "content"), r#"open-quote counters(i, ".", symbols("x")) close-quote / "alt" counter(i)"#);
        let Content::Items(items) = &s.box_style.misc.content else { panic!() };
        let mut counters = CounterState::default();
        counters.enter(0, &s, false);
        assert_eq!(counters.text(items), "<xx>");
        let before = engine.compute_pseudo_style(El("q"), crate::PseudoElement::Before, &s, Default::default()).unwrap();
        assert_eq!(read(&before, "content"), "open-quote");
        assert_eq!(crate::get_inline_property("quotes: Match-Parent", "quotes"), "match-parent");
    }
}
