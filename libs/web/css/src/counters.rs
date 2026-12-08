//! CSS counters (CSS Lists 3 §4): the `counter-reset`, `counter-increment`
//! and `counter-set` properties, `content` with `counter()` and
//! `counters()`, counter scoping over a document-order walk, and the text of
//! counters and list markers.
#![forbid(unsafe_code)]

use crate::effects::custom_ident;
use crate::shorthand::{ident_in, ident_tok, set_inh, Builder, Longhand};
use crate::style::{ComputedStyle, Content, ListStyleType, PropId};
use crate::tokenizer::Token;
use crate::values::{comp_function, comp_ident, split_commas, split_components};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;

pub(crate) fn list_style_type(word: &str) -> Option<ListStyleType> {
    Some(match word.to_ascii_lowercase().as_str() {
        "disc" => ListStyleType::Disc,
        "circle" => ListStyleType::Circle,
        "square" => ListStyleType::Square,
        "decimal" => ListStyleType::Decimal,
        "decimal-leading-zero" => ListStyleType::DecimalLeadingZero,
        "lower-alpha" | "lower-latin" => ListStyleType::LowerAlpha,
        "upper-alpha" | "upper-latin" => ListStyleType::UpperAlpha,
        "lower-roman" => ListStyleType::LowerRoman,
        "upper-roman" => ListStyleType::UpperRoman,
        "lower-greek" => ListStyleType::LowerGreek,
        "armenian" | "upper-armenian" => ListStyleType::Armenian,
        "georgian" => ListStyleType::Georgian,
        "none" => ListStyleType::None,
        _ => return None,
    })
}

pub(crate) fn expand_list_style(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    // `<'list-style-position'> || <'list-style-image'> || <'list-style-type'>`
    // (Lists 3 §3.4); `none` goes to whichever of image and type is otherwise unset.
    let (mut kind, mut position, mut image, mut nones): (Option<&[Token]>, Option<&[Token]>, Option<&[Token]>, usize) =
        (None, None, None, 0);
    for c in comps {
        if ident_in(c, &["none"]) {
            nones += 1;
        } else if ident_in(c, &["inside", "outside"]) && position.is_none() {
            position = Some(c);
        } else if crate::bg_parse::is_image(c) && image.is_none() {
            image = Some(c);
        } else if comp_ident(c).and_then(list_style_type).is_some() && kind.is_none() {
            kind = Some(c);
        } else {
            return false;
        }
    }
    if usize::from(kind.is_some()) + usize::from(image.is_some()) + nones > 2 {
        return false;
    }
    let tok = |c: Option<&[Token]>, none: bool, initial: &str| match c {
        Some(c) => c.to_vec(),
        None => ident_tok(if none { "none" } else { initial }),
    };
    out.push((PropId::ListStyleType, tok(kind, nones > 0, "disc")));
    out.push((PropId::ListStylePosition, tok(position, false, "outside")));
    out.push((PropId::ListStyleImage, tok(image, nones > 0 && (kind.is_some() || nones == 2 || image.is_none()), "none")));
    true
}

/// `list-style` from its longhands, in `shorthand_longhands` order (type,
/// position, image), initial values left out.
pub(crate) fn format_list_style(kind: &str, position: &str, image: &str) -> String {
    let mut parts = Vec::new();
    if position != "outside" {
        parts.push(position);
    }
    if image != "none" {
        parts.push(image);
    }
    if kind != "disc" || (image == "none" && parts.is_empty()) {
        parts.push(kind);
    }
    parts.join(" ")
}

/// One piece of a `content` value that uses a counter function.
#[derive(Clone, Debug, PartialEq)]
pub enum ContentItem {
    Text(String),
    /// `counter(name, style)`: the innermost counter of that name.
    Counter { name: String, style: ListStyleType },
    /// `counters(name, sep, style)`: every counter of that name in scope,
    /// outermost first, joined by `sep`.
    Counters { name: String, sep: String, style: ListStyleType },
    /// `attr(name)`: the element's attribute. The cascade replaces it with its text.
    Attr(String),
    /// `open-quote`, `close-quote` (`visible`) and their `no-` forms. `quotes` is the
    /// element's `quotes` value, filled in by the cascade.
    Quote { open: bool, visible: bool, quotes: Quotes },
}

/// The computed `quotes`: pairs of opening and closing marks, outermost level first.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Quotes {
    /// Typographic marks: curly double quotes, then curly single quotes.
    #[default]
    Auto,
    None,
    Pairs(Arc<[(String, String)]>),
}

impl Quotes {
    /// The mark that opens (or closes) a quotation nested `depth` levels deep; the last
    /// pair repeats for deeper levels.
    fn mark(&self, depth: u32, open: bool) -> &str {
        let pair = match self {
            Quotes::Auto => Some(if depth == 0 { ("\u{201C}", "\u{201D}") } else { ("\u{2018}", "\u{2019}") }),
            Quotes::None => None,
            Quotes::Pairs(pairs) => pairs.get(depth as usize).or(pairs.last()).map(|(o, c)| (o.as_str(), c.as_str())),
        };
        pair.map_or("", |(o, c)| if open { o } else { c })
    }
}

/// `auto | none | [<string> <string>]+`.
pub(crate) fn parse_quotes(v: &[Token]) -> Option<Quotes> {
    if ident_in(v, &["auto"]) {
        return Some(Quotes::Auto);
    }
    if ident_in(v, &["none"]) {
        return Some(Quotes::None);
    }
    let marks: Option<Vec<&String>> = split_components(v).into_iter().map(|c| match c {
        [Token::String(s)] => Some(s),
        _ => None,
    }).collect();
    let marks = marks.filter(|m| !m.is_empty() && m.len() % 2 == 0)?;
    Some(Quotes::Pairs(marks.chunks(2).map(|p| (p[0].clone(), p[1].clone())).collect()))
}

/// Gives the `attr()` and quote items of a computed `content` what they read from the
/// element: its attributes and its `quotes`.
pub(crate) fn resolve_content(style: &mut ComputedStyle, attr: impl Fn(&str) -> Option<String>) {
    let Content::Items(items) = &mut style.box_style.content else { return };
    for item in items {
        match item {
            ContentItem::Attr(name) => *item = ContentItem::Text(attr(name).unwrap_or_default()),
            ContentItem::Quote { quotes, .. } => *quotes = style.inherited.quotes.clone(),
            _ => {}
        }
    }
}

fn counter_fn(c: &[Token]) -> Option<ContentItem> {
    let (name, args) = comp_function(c)?;
    let parts: Vec<Vec<&[Token]>> = split_commas(args).into_iter().map(split_components).collect();
    let one = |i: usize| match parts.get(i).map(Vec::as_slice) {
        Some([c]) => Some(*c),
        _ => None,
    };
    let style = |i: usize| match parts.get(i) {
        None => Some(ListStyleType::Decimal),
        Some(_) => list_style_type(comp_ident(one(i)?)?),
    };
    let counter = custom_ident(one(0)?, &["none"]).unwrap_or_default().to_string();
    if counter.is_empty() && !name.eq_ignore_ascii_case("attr") {
        return None;
    }
    if name.eq_ignore_ascii_case("counter") && parts.len() <= 2 {
        return Some(ContentItem::Counter { name: counter, style: style(1)? });
    }
    if name.eq_ignore_ascii_case("counters") && (2..=3).contains(&parts.len()) {
        let [Token::String(sep)] = one(1)? else { return None };
        return Some(ContentItem::Counters { name: counter, sep: sep.clone(), style: style(2)? });
    }
    if name.eq_ignore_ascii_case("attr") && parts.len() == 1 {
        return Some(ContentItem::Attr(comp_ident(one(0)?)?.to_ascii_lowercase()));
    }
    None
}

/// `normal | none | [<string> | counter() | counters() | attr() | <quote>]+`. A value
/// of strings alone stays one [`Content::Text`].
pub(crate) fn parse_content(v: &[Token]) -> Option<Content> {
    if ident_in(v, &["none"]) {
        return Some(Content::None);
    }
    if ident_in(v, &["normal"]) {
        return Some(Content::Normal);
    }
    let mut items = Vec::new();
    let mut counters = false;
    for c in split_components(v) {
        match c {
            [Token::String(s)] => items.push(ContentItem::Text(s.clone())),
            [Token::Ident(word)] => {
                let quote = [("open-quote", true, true), ("close-quote", false, true), ("no-open-quote", true, false), ("no-close-quote", false, false)];
                let &(_, open, visible) = quote.iter().find(|(name, ..)| word.eq_ignore_ascii_case(name))?;
                items.push(ContentItem::Quote { open, visible, quotes: Quotes::Auto });
                counters = true;
            }
            _ => {
                items.push(counter_fn(c)?);
                counters = true;
            }
        }
    }
    if items.is_empty() {
        return None;
    }
    if counters {
        return Some(Content::Items(items));
    }
    let text = items.iter().map(|i| if let ContentItem::Text(s) = i { s.as_str() } else { "" }).collect();
    Some(Content::Text(text))
}

/// `none | [<counter-name> <integer>?]+`; an omitted integer is `default`.
fn parse_counter_list(v: &[Token], default: i32) -> Option<Vec<(String, i32)>> {
    if ident_in(v, &["none"]) {
        return Some(Vec::new());
    }
    let mut out: Vec<(String, i32)> = Vec::new();
    let mut named = false;
    for c in split_components(v) {
        if named {
            if let Some(n) = crate::calc::parse_integer(c, &crate::LengthCtx::default()) {
                out.last_mut()?.1 = n;
                named = false;
                continue;
            }
        }
        out.push((custom_ident(c, &["none"])?.to_string(), default));
        named = true;
    }
    (!out.is_empty()).then_some(out)
}

impl Builder<'_> {
    pub(crate) fn apply_counters(&mut self, id: PropId, v: &[Token]) -> bool {
        let slot = match id {
            PropId::CounterReset => &mut self.bx.counter_reset,
            PropId::CounterIncrement => &mut self.bx.counter_increment,
            PropId::CounterSet => &mut self.bx.counter_set,
            PropId::Quotes => {
                let Some(quotes) = parse_quotes(v) else { return false };
                set_inh!(self, quotes, quotes);
                return true;
            }
            _ => return false,
        };
        let default = if id == PropId::CounterIncrement { 1 } else { 0 };
        let Some(list) = parse_counter_list(v, default) else { return false };
        *slot = list;
        true
    }
}

fn alpha(mut n: u32, first: u8) -> String {
    let mut out = Vec::new();
    while n > 0 {
        n -= 1;
        out.push((first + (n % 26) as u8) as char);
        n /= 26;
    }
    out.iter().rev().collect()
}

/// An additive system (Counter Styles 3 §3.1.5): the largest weights first.
fn additive(mut n: u32, table: &[(u32, &str)]) -> String {
    let mut out = String::new();
    for &(value, text) in table {
        while n >= value {
            out.push_str(text);
            n -= value;
        }
    }
    out
}

const GREEK: &str = "\u{3B1}\u{3B2}\u{3B3}\u{3B4}\u{3B5}\u{3B6}\u{3B7}\u{3B8}\u{3B9}\u{3BA}\u{3BB}\u{3BC}\u{3BD}\u{3BE}\u{3BF}\u{3C0}\u{3C1}\u{3C3}\u{3C4}\u{3C5}\u{3C6}\u{3C7}\u{3C8}\u{3C9}";
const ARMENIAN: [(u32, &str); 36] = [
    (9000, "\u{554}"), (8000, "\u{553}"), (7000, "\u{552}"), (6000, "\u{551}"), (5000, "\u{550}"), (4000, "\u{54F}"),
    (3000, "\u{54E}"), (2000, "\u{54D}"), (1000, "\u{54C}"), (900, "\u{54B}"), (800, "\u{54A}"), (700, "\u{549}"),
    (600, "\u{548}"), (500, "\u{547}"), (400, "\u{546}"), (300, "\u{545}"), (200, "\u{544}"), (100, "\u{543}"),
    (90, "\u{542}"), (80, "\u{541}"), (70, "\u{540}"), (60, "\u{53F}"), (50, "\u{53E}"), (40, "\u{53D}"),
    (30, "\u{53C}"), (20, "\u{53B}"), (10, "\u{53A}"), (9, "\u{539}"), (8, "\u{538}"), (7, "\u{537}"),
    (6, "\u{536}"), (5, "\u{535}"), (4, "\u{534}"), (3, "\u{533}"), (2, "\u{532}"), (1, "\u{531}"),
];
const GEORGIAN: [(u32, &str); 37] = [
    (10000, "\u{10F5}"), (9000, "\u{10F0}"), (8000, "\u{10EF}"), (7000, "\u{10F4}"), (6000, "\u{10EE}"),
    (5000, "\u{10ED}"), (4000, "\u{10EC}"), (3000, "\u{10EB}"), (2000, "\u{10EA}"), (1000, "\u{10E9}"),
    (900, "\u{10E8}"), (800, "\u{10E7}"), (700, "\u{10E6}"), (600, "\u{10E5}"), (500, "\u{10E4}"), (400, "\u{10F3}"),
    (300, "\u{10E2}"), (200, "\u{10E1}"), (100, "\u{10E0}"), (90, "\u{10DF}"), (80, "\u{10DE}"), (70, "\u{10DD}"),
    (60, "\u{10F2}"), (50, "\u{10DC}"), (40, "\u{10DB}"), (30, "\u{10DA}"), (20, "\u{10D9}"), (10, "\u{10D8}"),
    (9, "\u{10D7}"), (8, "\u{10F1}"), (7, "\u{10D6}"), (6, "\u{10D5}"), (5, "\u{10D4}"), (4, "\u{10D3}"),
    (3, "\u{10D2}"), (2, "\u{10D1}"), (1, "\u{10D0}"),
];

fn roman(mut n: u32) -> String {
    const TABLE: [(u32, &str); 13] = [
        (1000, "M"), (900, "CM"), (500, "D"), (400, "CD"), (100, "C"), (90, "XC"), (50, "L"), (40, "XL"),
        (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I"),
    ];
    let mut out = String::new();
    for (value, text) in TABLE {
        while n >= value {
            out.push_str(text);
            n -= value;
        }
    }
    out
}

/// A counter value in a counter style (CSS Counter Styles 3 §6): a value
/// outside a style's range falls back to decimal; a bullet style gives its glyph.
pub fn counter_text(value: i32, style: ListStyleType) -> String {
    let positive = value.max(0) as u32;
    match style {
        ListStyleType::None => String::new(),
        ListStyleType::Disc => "\u{2022}".to_string(),
        ListStyleType::Circle => "\u{25E6}".to_string(),
        ListStyleType::Square => "\u{25AA}".to_string(),
        ListStyleType::DecimalLeadingZero if value < 0 => format!("-{:02}", value.unsigned_abs()),
        ListStyleType::DecimalLeadingZero => format!("{value:02}"),
        ListStyleType::LowerAlpha if value >= 1 => alpha(positive, b'a'),
        ListStyleType::UpperAlpha if value >= 1 => alpha(positive, b'A'),
        ListStyleType::LowerRoman if (1..=3999).contains(&value) => roman(positive).to_lowercase(),
        ListStyleType::UpperRoman if (1..=3999).contains(&value) => roman(positive),
        ListStyleType::LowerGreek if value >= 1 => {
            // An alphabetic system over the 24 letters.
            let letters: Vec<char> = GREEK.chars().collect();
            let (mut n, mut out) = (positive, Vec::new());
            while n > 0 {
                n -= 1;
                out.push(letters[(n % 24) as usize]);
                n /= 24;
            }
            out.iter().rev().collect()
        }
        ListStyleType::Armenian if (1..=9999).contains(&value) => additive(positive, &ARMENIAN),
        ListStyleType::Georgian if (1..=19999).contains(&value) => additive(positive, &GEORGIAN),
        _ => value.to_string(),
    }
}

/// The text of a list item's marker: a bullet, or the counter followed by
/// a full stop. `None` for `list-style-type: none`.
pub fn marker_text(value: i32, style: ListStyleType) -> Option<String> {
    match style {
        ListStyleType::None => None,
        ListStyleType::Disc | ListStyleType::Circle | ListStyleType::Square => Some(counter_text(value, style)),
        _ => Some(format!("{}.", counter_text(value, style))),
    }
}

/// The counters in scope during a document-order walk of the styled tree.
/// The caller calls [`enter`](Self::enter) on each element that generates a
/// box (`display: none` subtrees are skipped) and [`leave`](Self::leave)
/// after its descendants.
///
/// Cost: a hash lookup per counter an element names; `leave` pops only the
/// instances made below the element, so a walk is linear in the tree.
#[derive(Clone, Debug, Default)]
pub struct CounterState {
    /// Name to its nested instances `(depth made at, value)`, outermost first.
    counters: HashMap<String, Vec<(u32, i32)>>,
    /// Every live instance in creation order; depths never decrease.
    made: Vec<(u32, String)>,
    /// How many quotations are open where the walk stands.
    quote_depth: Cell<u32>,
}

impl CounterState {
    fn instantiate(&mut self, name: &str, depth: u32, value: i32) {
        self.counters.entry(name.to_string()).or_default().push((depth, value));
        self.made.push((depth, name.to_string()));
    }

    /// The innermost instance of `name`, made at `depth` with 0 when none is in scope.
    fn innermost(&mut self, name: &str, depth: u32) -> &mut i32 {
        if self.counters.get(name).is_none_or(Vec::is_empty) {
            self.instantiate(name, depth, 0);
        }
        let stack = self.counters.get_mut(name).expect("instantiated above");
        &mut stack.last_mut().expect("instantiated above").1
    }

    /// Applies the element's `counter-reset`, then `counter-increment`, then
    /// `counter-set`. A reset replaces an instance of the same name made by
    /// an earlier sibling (same depth) and nests inside any other. A list
    /// item that names no `list-item` increment increments it by 1.
    pub fn enter(&mut self, depth: u32, style: &ComputedStyle, is_list_item: bool) {
        let bs = &style.box_style;
        if bs.counter_reset.is_empty() && bs.counter_increment.is_empty() && bs.counter_set.is_empty() && !is_list_item {
            return;
        }
        for (name, value) in &bs.counter_reset {
            match self.counters.get_mut(name).and_then(|s| s.last_mut()) {
                Some(top) if top.0 == depth => top.1 = *value,
                _ => self.instantiate(name, depth, *value),
            }
        }
        for (name, by) in &bs.counter_increment {
            let slot = self.innermost(name, depth);
            *slot = slot.saturating_add(*by);
        }
        if is_list_item && !bs.counter_increment.iter().any(|(n, _)| n == "list-item") {
            let slot = self.innermost("list-item", depth);
            *slot = slot.saturating_add(1);
        }
        for (name, value) in &bs.counter_set {
            *self.innermost(name, depth) = *value;
        }
    }

    /// Ends the scope of every instance made deeper than `depth`.
    pub fn leave(&mut self, depth: u32) {
        while self.made.last().is_some_and(|(d, _)| *d > depth) {
            let Some((_, name)) = self.made.pop() else { break };
            if let Some(stack) = self.counters.get_mut(&name) {
                stack.pop();
            }
        }
    }

    /// The innermost counter of `name`; 0 when none is in scope.
    pub fn value(&self, name: &str) -> i32 {
        self.counters.get(name).and_then(|s| s.last()).map_or(0, |t| t.1)
    }

    /// The text a `content` item list generates here.
    pub fn text(&self, items: &[ContentItem]) -> String {
        let mut out = String::new();
        for item in items {
            match item {
                ContentItem::Text(s) => out.push_str(s),
                ContentItem::Counter { name, style } => out.push_str(&counter_text(self.value(name), *style)),
                ContentItem::Counters { name, sep, style } => match self.counters.get(name).filter(|s| !s.is_empty()) {
                    Some(stack) => {
                        let parts: Vec<String> = stack.iter().map(|(_, v)| counter_text(*v, *style)).collect();
                        out.push_str(&parts.join(sep));
                    }
                    None => out.push_str(&counter_text(0, *style)),
                },
                ContentItem::Attr(_) => {}
                ContentItem::Quote { open, visible, quotes } => {
                    let depth = self.quote_depth.get();
                    // A closing mark without an open quotation shows nothing.
                    let level = if *open { Some(depth) } else { depth.checked_sub(1) };
                    if let Some(level) = level.filter(|_| *visible) {
                        out.push_str(quotes.mark(level, *open));
                    }
                    self.quote_depth.set(if *open { depth.saturating_add(1) } else { depth.saturating_sub(1) });
                }
            }
        }
        out
    }
}
