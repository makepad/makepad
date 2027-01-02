//! CSS counters (CSS Lists 3 §4): the `counter-reset`, `counter-increment`
//! and `counter-set` properties, `content` with `counter()` and
//! `counters()`, counter scoping over a document-order walk, and the text of
//! counters and list markers.
#![forbid(unsafe_code)]

use crate::effects::custom_ident;
use crate::shorthand::{ident_in, ident_tok, set_inh, Builder, Longhand};
use crate::style::{ComputedStyle, Content, ListStyleType, PropId};
use crate::tokenizer::{push_string, quoted_string, serialize, tokenize, Token};
use crate::values::{comp_function, comp_ident, comma_items, components, only_component, split_components};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) fn list_style_type(lower: &str) -> Option<ListStyleType> {
    Some(match lower {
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
        "disclosure-open" => ListStyleType::DisclosureOpen,
        "disclosure-closed" => ListStyleType::DisclosureClosed,
        _ => return None,
    })
}

/// A marker style that carries its own text.
#[derive(Clone, PartialEq, Eq, Hash)]
enum CustomStyle {
    /// `list-style-type: <string>`: the whole marker.
    Text(String),
    /// `symbols()`: the algorithm and its symbols.
    Symbols(String, Arc<[crate::counter_style::Rule]>),
    Named(String, Arc<[crate::counter_style::Rule]>),
    Resolved(String, Arc<[crate::counter_style::Rule]>),
}

/// A style engine owns its custom markers. The process directory only
/// resolves copyable handles, never holding a page's rule chains alive.
#[derive(Default)]
pub(crate) struct MarkerArena {
    entries: Mutex<HashMap<Arc<CustomStyle>, u64>>,
}

static MARKERS: Mutex<std::collections::BTreeMap<u64, Weak<CustomStyle>>> =
    Mutex::new(std::collections::BTreeMap::new());

impl MarkerArena {
    fn intern(&self, style: CustomStyle) -> ListStyleType {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = entries.get(&style) { return ListStyleType::Custom(id); }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let style = Arc::new(style);
        MARKERS.lock().unwrap_or_else(|e| e.into_inner()).insert(id, Arc::downgrade(&style));
        entries.insert(style, id);
        ListStyleType::Custom(id)
    }
}

impl Drop for MarkerArena {
    fn drop(&mut self) {
        let entries = self.entries.get_mut().unwrap_or_else(|e| e.into_inner());
        if entries.is_empty() { return; }
        let mut directory = MARKERS.lock().unwrap_or_else(|e| e.into_inner());
        for id in entries.values() { directory.remove(id); }
    }
}

fn custom_entry(id: u64) -> Option<Arc<CustomStyle>> {
    MARKERS.lock().unwrap_or_else(|e| e.into_inner()).get(&id)?.upgrade()
}

/// `<counter-style> | <string> | none`: the style markers draw with, and the computed text.
/// A name this engine does not know keeps its text and draws with the `decimal` fallback
/// (CSS Counter Styles 3 §3).
pub(crate) fn parse_style_type(c: &[Token], arena: &MarkerArena) -> Option<(ListStyleType, String)> {
    let c = crate::shorthand::trim(c);
    if let [Token::String(text)] = c {
        return Some((arena.intern(CustomStyle::Text(text.to_string())), serialize(c)));
    }
    if let Some((name, args)) = comp_function(c) {
        return name.eq_ignore_ascii_case("symbols").then(|| parse_symbols(args, arena))?;
    }
    let word = comp_ident(c)?;
    let lower = word.to_ascii_lowercase();
    if let Some(known) = list_style_type(&lower) {
        return Some((known, lower));
    }
    let name = crate::counter_style::rule_name(c)?;
    let kind = crate::counter_style::predefined(&name).map_or(ListStyleType::Decimal, |rule| {
        arena.intern(CustomStyle::Named(name.clone(), rule))
    });
    Some((kind, crate::cssom::css_escape(&name)))
}

/// `symbols( <symbols-type>? <string>+ )`; `alphabetic` and `numeric` need two symbols, and the
/// default type, `symbolic`, is left out.
fn parse_symbols(args: &[Token], arena: &MarkerArena) -> Option<(ListStyleType, String)> {
    let mut parts = components(args).peekable();
    let kind = parts.peek().and_then(|c| comp_ident(c)).map(str::to_ascii_lowercase);
    if kind.is_some() { parts.next(); }
    let kind = kind.as_deref().unwrap_or("symbolic");
    let mut css = String::from("symbols(");
    if kind != "symbolic" { css.push_str(kind); }
    let mut symbols = Vec::new();
    for part in parts {
        let [Token::String(s)] = part else { return None };
        if !symbols.is_empty() || kind != "symbolic" { css.push(' '); }
        push_string(&mut css, s);
        symbols.push(s.to_string());
    }
    css.push(')');
    let rule = crate::counter_style::anonymous(kind, symbols)?;
    Some((arena.intern(CustomStyle::Symbols(css.clone(), Arc::new([rule]))), css))
}

pub(crate) fn style_css(style: ListStyleType) -> String {
    if let ListStyleType::Custom(index) = style {
        match custom_entry(index).as_deref() {
            Some(CustomStyle::Named(name, _) | CustomStyle::Resolved(name, _)) => return crate::cssom::css_escape(name),
            Some(CustomStyle::Symbols(css, _)) => return css.clone(),
            Some(CustomStyle::Text(s)) => return quoted_string(s),
            None => {}
        }
    }
    crate::cssom_serialize::keyword(style)
}

pub(crate) fn resolve_styles(style: &mut ComputedStyle, arena: &MarkerArena, marker: Option<&crate::counter_style::Styles>, content: Option<&crate::counter_style::Styles>, vp: &crate::ViewportCtx) {
    let resolve = |kind, written: Option<&str>, inherited: &crate::InheritedStyle, rules: Option<&crate::counter_style::Styles>| {
        let name = match kind {
            ListStyleType::Custom(index) => match custom_entry(index)?.as_ref() {
                CustomStyle::Named(name, _) => name.clone(),
                CustomStyle::Resolved(name, chain) => {
                    let mut chain = Arc::clone(chain);
                    return crate::counter_style::orient(&mut chain, inherited)
                        .then(|| arena.intern(CustomStyle::Resolved(name.clone(), chain)));
                }
                _ => return None,
            },
            ListStyleType::DisclosureClosed | ListStyleType::DisclosureOpen => {
                if inherited.used_writing_space() == crate::WritingSpace::default() { return None; }
                style_css(kind)
            }
            _ if rules.is_none() => return None,
            ListStyleType::Decimal => comp_ident(&tokenize(written?))?.to_owned(),
            ListStyleType::Disc | ListStyleType::Square | ListStyleType::None | ListStyleType::Circle => return None,
            _ => style_css(kind),
        };
        let mut chain = match rules {
            Some(rules) if rules.contains(&name) => rules.resolve(&name, vp),
            _ if matches!(kind, ListStyleType::DisclosureClosed | ListStyleType::DisclosureOpen) =>
                crate::counter_style::Styles::default().resolve(&name, vp),
            _ => return None,
        }.into();
        crate::counter_style::orient(&mut chain, inherited);
        Some(arena.intern(CustomStyle::Resolved(name, chain)))
    };
    let written = style.inherited.ext.as_ref().and_then(|e| e.extra(PropId::ListStyleType));
    if let Some(kind) = resolve(style.inherited.list_style_type, written, &style.inherited, marker).filter(|k| *k != style.inherited.list_style_type) {
        Arc::make_mut(&mut style.inherited).list_style_type = kind;
    }
    if matches!(&style.box_style.misc.content, Content::Items(_)) {
        let Content::Items(items) = &mut style.box_style.misc_mut().content else { return };
        for item in items {
            if let ContentItem::Counter { style: kind, .. } | ContentItem::Counters { style: kind, .. } = item {
                if let Some(resolved) = resolve(*kind, None, &style.inherited, content) { *kind = resolved; }
            }
        }
    }
}

/// The computed `list-style-type`.
pub(crate) fn computed_style_type(i: &crate::style::InheritedStyle) -> String {
    // The kept text counts only while it still names the computed style.
    let written = i.ext.as_ref().and_then(|e| e.extra(PropId::ListStyleType))
        .filter(|css| parse_style_type(&tokenize(css), &MarkerArena::default()).is_some_and(|(t, _)| t == i.list_style_type));
    written.map_or_else(|| style_css(i.list_style_type), str::to_owned)
}

/// The specified `counter-reset`, `counter-increment` or `counter-set`: every name is
/// followed by its number.
pub(crate) fn serialize_specified_counters(toks: &[Token], default: i32) -> Option<String> {
    let mut out: Vec<String> = Vec::new();
    let mut open = false;
    for c in components(toks) {
        let ordinary = comp_ident(c).filter(|n| !n.eq_ignore_ascii_case("none"));
        if let Some(name) = ordinary.map(crate::cssom::css_escape).or_else(|| reversed_entry(c)) {
            if open { out.push(default.to_string()); }
            out.push(name);
            // A reversed counter has no default integer to write out.
            open = ordinary.is_some();
        } else if open {
            out.push(match c {
                [Token::Function(_), ..] => crate::calc_serialize::serialize_math_fn(c)?,
                _ => serialize(c),
            });
            open = false;
        } else if out.last().is_some_and(|last| reversed_name(last).is_some()) {
            out.push(crate::calc::parse_integer(c, &crate::LengthCtx::default())?.to_string());
        } else {
            return None;
        }
    }
    if open {
        out.push(default.to_string());
    }
    (!out.is_empty()).then(|| out.join(" "))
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
        } else if kind.is_none() && parse_style_type(c, &MarkerArena::default()).is_some() {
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
    // A counter style named like a position needs the position written before it.
    if position != "outside" || matches!(kind, "inside" | "outside") {
        parts.push(position);
    }
    if image != "none" {
        parts.push(image);
    }
    if kind != "disc" {
        parts.push(kind);
    }
    if parts.is_empty() {
        parts.push(position);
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
    MatchParent,
    None,
    Pairs(Arc<[(String, String)]>),
}

impl Quotes {
    fn for_language(&self, language: Option<&str>) -> Self {
        if !matches!(self, Quotes::Auto | Quotes::MatchParent) { return self.clone(); }
        let Some(lang) = language else { return Quotes::Auto };
        let lang = lang.to_ascii_lowercase();
        let pairs = match lang.split('-').next().unwrap_or("") {
            "ja" => [("「", "」"), ("『", "』")],
            "zh" if lang.split('-').any(|s| matches!(s, "hant" | "tw" | "hk" | "mo")) => [("「", "」"), ("『", "』")],
            "de" if lang != "de-ch" => [("„", "“"), ("‚", "‘")],
            "fr" if lang != "fr-ch" => [("«", "»"), ("«", "»")],
            "fr" | "de" | "am" | "fa" => [("«", "»"), ("‹", "›")],
            "el" | "es" | "ru" => [("«", "»"), ("“", "”")],
            "fi" | "he" | "sv" => [("”", "”"), ("’", "’")],
            "hu" => [("„", "”"), ("»", "«")],
            "nl" => [("‘", "’"), ("‘", "’")],
            _ => return Quotes::Auto,
        };
        Quotes::Pairs(pairs.into_iter().map(|(a, b)| (a.into(), b.into())).collect())
    }

    /// The mark that opens (or closes) a quotation nested `depth` levels deep; the last
    /// pair repeats for deeper levels.
    fn mark(&self, depth: u32, open: bool) -> &str {
        let pair = match self {
            Quotes::Auto | Quotes::MatchParent => Some(if depth == 0 { ("\u{201C}", "\u{201D}") } else { ("\u{2018}", "\u{2019}") }),
            Quotes::None => None,
            Quotes::Pairs(pairs) => pairs.get(depth as usize).or(pairs.last()).map(|(o, c)| (o.as_str(), c.as_str())),
        };
        pair.map_or("", |(o, c)| if open { o } else { c })
    }
}

/// `auto | none | [<string> <string>]+`.
pub(crate) fn parse_quotes(v: &[Token]) -> Option<Quotes> {
    if ident_in(v, &["match-parent"]) {
        return Some(Quotes::MatchParent);
    }
    if ident_in(v, &["auto"]) {
        return Some(Quotes::Auto);
    }
    if ident_in(v, &["none"]) {
        return Some(Quotes::None);
    }
    let marks: Option<Vec<&str>> = components(v).map(|c| match c {
        [Token::String(s)] => Some(s.as_str()),
        _ => None,
    }).collect();
    let marks = marks.filter(|m| !m.is_empty() && m.len() % 2 == 0)?;
    Some(Quotes::Pairs(marks.chunks(2).map(|p| (p[0].to_owned(), p[1].to_owned())).collect()))
}

/// Gives the `attr()` and quote items of a computed `content` what they read from the
/// element: its attributes and its `quotes`.
pub(crate) fn resolve_content(style: &mut ComputedStyle, parent_lang: Option<&str>, attr: impl Fn(&str) -> Option<String>) {
    // Runs for every element, so the misc group is copied only when an item needs resolving.
    let needs = |i: &ContentItem| matches!(i, ContentItem::Attr(_) | ContentItem::Quote { .. });
    if !matches!(&style.box_style.misc.content, Content::Items(items) if items.iter().any(needs)) { return }
    let Content::Items(items) = &mut style.box_style.misc_mut().content else { return };
    for item in items {
        match item {
            ContentItem::Attr(name) => *item = ContentItem::Text(attr(name).unwrap_or_default()),
            ContentItem::Quote { quotes, .. } => {
                let lang = if style.inherited.quotes == Quotes::MatchParent { parent_lang } else { style.inherited.lang() };
                *quotes = style.inherited.quotes.for_language(lang);
            }
            _ => {}
        }
    }
}

fn counter_fn(c: &[Token], arena: &MarkerArena) -> Option<ContentItem> {
    let (name, args) = comp_function(c)?;
    let mut parts = comma_items(args);
    let first = only_component(parts.next()?)?;
    if name.eq_ignore_ascii_case("attr") {
        if parts.next().is_some() { return None; }
        return Some(ContentItem::Attr(comp_ident(first)?.to_ascii_lowercase()));
    }
    let counter = custom_ident(first, &["none"])?;
    if counter.is_empty() { return None; }
    let separator = if name.eq_ignore_ascii_case("counters") {
        let [Token::String(sep)] = only_component(parts.next()?)? else { return None };
        Some(sep)
    } else if name.eq_ignore_ascii_case("counter") {
        None
    } else {
        return None;
    };
    let style = if let Some(arg) = parts.next() {
        if parts.next().is_some() { return None; }
        let arg = only_component(arg)?;
        if matches!(arg, [Token::String(_)]) { return None; }
        let (style, _) = parse_style_type(arg, arena)?;
        let named = comp_ident(arg).filter(|n| !n.eq_ignore_ascii_case("decimal"));
        match (style, named) {
            (ListStyleType::None, _) => return None,
            (ListStyleType::Decimal, Some(name)) => arena.intern(CustomStyle::Named(name.to_owned(), Arc::from([]))),
            _ => style,
        }
    } else {
        ListStyleType::Decimal
    };
    let name = counter.to_owned();
    Some(match separator {
        Some(sep) => ContentItem::Counters { name, sep: sep.to_string(), style },
        None => ContentItem::Counter { name, style },
    })
}

/// Only the visual list generates content. Keep alternative text and mixed
/// image lists for CSSOM without making the embedder replace a whole box.
pub(crate) struct Generated {
    pub content: Content,
    pub image: Option<String>,
    pub css: Option<String>,
}

impl Generated {
    pub(crate) fn apply(self, b: &mut crate::BoxStyle) {
        b.misc_mut().content = self.content;
        if self.image.is_some() || self.css.is_some() || b.ext.is_some() {
            let ext = b.ext.get_or_insert_with(Default::default);
            ext.set_extra(PropId::Content, self.image);
            ext.content_css = self.css;
        }
    }
}

pub(crate) fn parse_content(v: &[Token], arena: &MarkerArena, compute: Option<(&crate::LengthCtx, crate::color::ColorCtx)>) -> Option<Generated> {
    if ident_in(v, &["normal", "none"]) {
        let content = if ident_in(v, &["normal"]) { Content::Normal } else { Content::None };
        return Some(Generated { content, image: None, css: compute.is_none().then(|| serialize(v).to_ascii_lowercase()) });
    }
    let parts = split_components(v);
    let visual = parts.iter().position(|p| matches!(*p, [Token::Delim('/')])).unwrap_or(parts.len());
    if visual == 0 || visual + 1 == parts.len() { return None; }
    let mixed = parts[..visual].iter().any(|c| crate::bg_parse::is_image(c)) && visual > 1;
    let mut css = (compute.is_none() || mixed || visual < parts.len()).then(Vec::new);
    let mut items = Vec::new();
    let mut image = None;
    for (i, c) in parts.iter().copied().enumerate() {
        let alt = i > visual;
        if i == visual {
            css.as_mut()?.push("/".to_string());
            continue;
        }
        let item = match c {
            [Token::String(s)] => ContentItem::Text(s.to_string()),
            [Token::Ident(word)] if !alt => {
                let quote = [("open-quote", true, true), ("close-quote", false, true), ("no-open-quote", true, false), ("no-close-quote", false, false)];
                let &(_, open, visible) = quote.iter().find(|(name, ..)| word.eq_ignore_ascii_case(name))?;
                ContentItem::Quote { open, visible, quotes: Quotes::Auto }
            }
            _ if !alt && crate::bg_parse::is_image(c) => {
                let s = match compute {
                    Some((ctx, cc)) => crate::extra_props::parse_content_image_set(c, ctx, cc)?,
                    None => crate::cssom_specified_fx::ser_image_list(c).unwrap_or_else(|| serialize(c)),
                };
                if let Some(css) = &mut css { css.push(s.clone()); }
                if !mixed { image = Some(s); }
                continue;
            }
            _ => counter_fn(c, arena)?,
        };
        if let Some(css) = &mut css {
            css.push(crate::cssom_serialize::content_items(std::slice::from_ref(&item)));
        }
        if !alt { items.push(item); }
    }
    let content = if items.is_empty() {
        Content::None
    } else if items.len() == 1 && matches!(items[0], ContentItem::Text(_)) {
        let ContentItem::Text(s) = items.pop()? else { return None };
        Content::Text(s)
    } else {
        Content::Items(items)
    };
    Some(Generated { content, image, css: css.map(|parts| parts.join(" ")) })
}

/// A `reversed(name)` entry with no integer: its initial value is left to the list.
pub(crate) const REVERSED_AUTO: i32 = i32::MIN;

/// The counter name inside `reversed()`, for an entry kept as written.
fn reversed_name(entry: &str) -> Option<&str> {
    entry.strip_prefix("reversed(")?.strip_suffix(')')
}

/// The name of a `reversed(<counter-name>)` component, in the form entries keep it.
fn reversed_entry(c: &[Token]) -> Option<String> {
    let (name, args) = comp_function(c)?;
    let args = crate::shorthand::trim(args);
    (name.eq_ignore_ascii_case("reversed") && args.len() == 1)
        .then(|| custom_ident(args, &["none"]).map(|n| format!("reversed({n})")))?
}

/// A counter declaration list. The page counter interface uses a 32-bit
/// projection. Only declarations with larger literals need overflow storage.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CounterList {
    pub(crate) entries: Vec<(String, i32)>,
    overflow: Option<Box<[(usize, i64)]>>,
}

impl CounterList {
    pub fn push(&mut self, entry: (String, i32)) { self.entries.push(entry); }

    pub fn values(&self) -> impl Iterator<Item = (&str, i64)> {
        let mut wide = self.overflow.as_deref().unwrap_or_default();
        self.entries.iter().enumerate().map(move |(i, (name, value))| {
            if let Some((&(index, n), rest)) = wide.split_first() {
                if index == i {
                    wide = rest;
                    return (name.as_str(), n);
                }
            }
            (name.as_str(), i64::from(*value))
        })
    }
}

impl std::ops::Deref for CounterList {
    type Target = [(String, i32)];
    fn deref(&self) -> &Self::Target { &self.entries }
}

impl<'a> IntoIterator for &'a CounterList {
    type Item = &'a (String, i32);
    type IntoIter = std::slice::Iter<'a, (String, i32)>;
    fn into_iter(self) -> Self::IntoIter { self.entries.iter() }
}

impl Extend<(String, i32)> for CounterList {
    fn extend<T: IntoIterator<Item = (String, i32)>>(&mut self, iter: T) { self.entries.extend(iter); }
}

impl FromIterator<(String, i32)> for CounterList {
    fn from_iter<T: IntoIterator<Item = (String, i32)>>(iter: T) -> Self {
        Self { entries: iter.into_iter().collect(), overflow: None }
    }
}

impl<const N: usize> PartialEq<[(String, i32); N]> for CounterList {
    fn eq(&self, other: &[(String, i32); N]) -> bool { self.overflow.is_none() && self.entries == *other }
}

/// `none | [<counter-name> <integer>?]+`; an omitted integer is `default`. `counter-reset`
/// also takes `reversed(<counter-name>)`.
fn parse_counter_list(v: &[Token], default: i32, reversible: bool) -> Option<CounterList> {
    if ident_in(v, &["none"]) {
        return Some(CounterList::default());
    }
    let mut out: Vec<(String, i32)> = Vec::new();
    let mut overflow = Vec::new();
    let mut named = false;
    for c in components(v) {
        if named {
            if let Some(n) = crate::calc::parse_integer(c, &crate::LengthCtx::default()) {
                out.last_mut()?.1 = n;
                if let [Token::Integer { overflow: Some(digits), .. }] = c {
                    let exact = digits.parse::<i64>().unwrap_or(if n < 0 { i64::MIN } else { i64::MAX });
                    overflow.push((out.len() - 1, exact));
                }
                named = false;
                continue;
            }
        }
        match reversed_entry(c).filter(|_| reversible) {
            Some(entry) => out.push((entry, REVERSED_AUTO)),
            None => out.push((custom_ident(c, &["none"])?.to_string(), default)),
        }
        named = true;
    }
    (!out.is_empty()).then(|| CounterList {
        entries: out, overflow: (!overflow.is_empty()).then(|| overflow.into_boxed_slice()),
    })
}

impl Builder<'_> {
    pub(crate) fn apply_counters(&mut self, id: PropId, v: &[Token]) -> bool {
        let slot = match id {
            PropId::CounterReset => &mut self.bx.misc_mut().counter_reset,
            PropId::CounterIncrement => &mut self.bx.misc_mut().counter_increment,
            PropId::CounterSet => &mut self.bx.misc_mut().counter_set,
            PropId::Quotes => {
                let Some(quotes) = parse_quotes(v) else { return false };
                set_inh!(self, quotes, quotes);
                return true;
            }
            _ => return false,
        };
        let default = if id == PropId::CounterIncrement { 1 } else { 0 };
        let Some(list) = parse_counter_list(v, default, id == PropId::CounterReset) else { return false };
        *slot = list;
        true
    }
}

/// Numeric digits start at zero. Alphabetic digits start at one, so
/// subtract one at each place before taking the remainder.
pub(crate) fn positional_digits<T>(mut value: u64, base: u64, alphabetic: bool, digit: impl Fn(usize) -> T) -> String
where
    String: FromIterator<T>,
{
    let mut digits = Vec::new();
    loop {
        if alphabetic { value -= 1; }
        digits.push(digit((value % base) as usize));
        value /= base;
        if value == 0 { break; }
    }
    digits.into_iter().rev().collect()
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

const GREEK: [char; 24] = [
    'α', 'β', 'γ', 'δ', 'ε', 'ζ', 'η', 'θ', 'ι', 'κ', 'λ', 'μ',
    'ν', 'ξ', 'ο', 'π', 'ρ', 'σ', 'τ', 'υ', 'φ', 'χ', 'ψ', 'ω',
];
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

pub(crate) fn roman(n: u32) -> String {
    const TABLE: [(u32, &str); 13] = [
        (1000, "M"), (900, "CM"), (500, "D"), (400, "CD"), (100, "C"), (90, "XC"), (50, "L"), (40, "XL"),
        (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I"),
    ];
    additive(n, &TABLE)
}

fn custom_text(index: u64, value: i64, marker: bool) -> Option<String> {
    Some(match custom_entry(index)?.as_ref() {
        CustomStyle::Text(text) => text.clone(),
        CustomStyle::Named(_, chain) | CustomStyle::Resolved(_, chain) | CustomStyle::Symbols(_, chain) => {
            crate::counter_style::format(value, chain, marker)
        }
    })
}

/// A counter value in a counter style (CSS Counter Styles 3 §6): a value
/// outside a style's range falls back to decimal; a bullet style gives its glyph.
pub fn counter_text(value: impl Into<i64>, style: ListStyleType) -> String {
    let value = value.into();
    let positive = value.max(0) as u64;
    match style {
        ListStyleType::None => String::new(),
        ListStyleType::Disc => "\u{2022}".to_string(),
        ListStyleType::Circle => "\u{25E6}".to_string(),
        ListStyleType::Square => "\u{25AA}".to_string(),
        ListStyleType::DisclosureOpen => crate::counter_style::disclosure(crate::LogicalEdge::BlockEnd, Default::default()).to_string(),
        ListStyleType::DisclosureClosed => crate::counter_style::disclosure(crate::LogicalEdge::InlineEnd, Default::default()).to_string(),
        ListStyleType::Custom(index) => custom_text(index, value, false).unwrap_or_else(|| value.to_string()),
        ListStyleType::DecimalLeadingZero if value < 0 => format!("-{:02}", value.unsigned_abs()),
        ListStyleType::DecimalLeadingZero => format!("{value:02}"),
        ListStyleType::LowerAlpha | ListStyleType::UpperAlpha if value >= 1 => {
            let first = if style == ListStyleType::LowerAlpha { b'a' } else { b'A' };
            positional_digits(positive, 26, true, |i| (first + i as u8) as char)
        }
        ListStyleType::LowerRoman if (1..=3999).contains(&value) => roman(positive as u32).to_lowercase(),
        ListStyleType::UpperRoman if (1..=3999).contains(&value) => roman(positive as u32),
        ListStyleType::LowerGreek if value >= 1 => positional_digits(positive, GREEK.len() as u64, true, |i| GREEK[i]),
        ListStyleType::Armenian if (1..=9999).contains(&value) => additive(positive as u32, &ARMENIAN),
        ListStyleType::Georgian if (1..=19999).contains(&value) => additive(positive as u32, &GEORGIAN),
        _ => value.to_string(),
    }
}

/// The text of a list item's marker: a bullet, a string, a `symbols()` representation
/// followed by a space, or the counter followed by a full stop. `None` for
/// `list-style-type: none`.
pub fn marker_text(value: impl Into<i64>, style: ListStyleType) -> Option<String> {
    let value = value.into();
    match style {
        ListStyleType::None => None,
        ListStyleType::Disc | ListStyleType::Circle | ListStyleType::Square => Some(counter_text(value, style)),
        ListStyleType::DisclosureOpen | ListStyleType::DisclosureClosed => Some(counter_text(value, style)),
        ListStyleType::Custom(index) => custom_text(index, value, true),
        _ => Some(format!("{}.", counter_text(value, style))),
    }
}

fn counter_sum(value: i64, by: i64) -> i64 {
    if let (Ok(a), Ok(b)) = (i32::try_from(value), i32::try_from(by)) {
        return a.checked_add(b).map_or(value, i64::from);
    }
    value.checked_add(by).unwrap_or(value)
}

/// CSS Lists 3 §4.4.2. Stop counting at the first set, even if it is zero.
#[derive(Clone, Debug, Default)]
struct ReversedStart {
    total: i128,
    last: i128,
    done: bool,
}

impl ReversedStart {
    fn record(&mut self, step: i64, set: Option<i64>) {
        if self.done { return; }
        let negated = -i128::from(step);
        if step != 0 { self.last = negated; }
        self.total += set.map_or(negated, i128::from);
        self.done = set.is_some();
    }

    fn initial(&self) -> i64 {
        (self.total + self.last).clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }
}

#[derive(Clone, Debug)]
struct Instance {
    depth: u32,
    value: i64,
    reversed: bool,
    counting: Option<usize>,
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
    /// Name to its nested instances, outermost first.
    counters: HashMap<String, Vec<Instance>>,
    /// Automatic resets in tree order during counting, then popped in that order.
    starts: Vec<ReversedStart>,
    counting: bool,
    /// Every live instance in creation order; depths never decrease.
    made: Vec<(u32, String)>,
    /// How many quotations are open where the walk stands.
    quote_depth: Cell<u32>,
    /// The style-contained elements the walk stands in (Containment 2 §3.4):
    /// `(depth, quote depth on entry)`, outermost first.
    contained: Vec<(u32, u32)>,
}

impl CounterState {
    /// Whether this style needs a layout-time count of subsequent increments.
    pub fn needs_count(style: &ComputedStyle) -> bool {
        style.box_style.misc.counter_reset.values().any(|(name, n)| n == i64::from(REVERSED_AUTO) && reversed_name(name).is_some())
    }

    /// Begin the counting pass over the flattened tree, using the same scope
    /// and implicit increment rules as the pass that generates content.
    pub fn count_reversed() -> Self {
        Self { counting: true, ..Self::default() }
    }

    /// Repeat the same walk with the automatic initial values now known.
    pub fn with_counted_starts(mut self) -> Self {
        self.starts.reverse();
        Self { starts: self.starts, ..Self::default() }
    }

    fn instantiate(&mut self, name: &str, depth: u32, mut value: i64, reversed: bool) {
        let mut counting = None;
        if reversed && value == i64::from(REVERSED_AUTO) {
            value = if self.counting {
                counting = Some(self.starts.len());
                self.starts.push(ReversedStart::default());
                0
            } else {
                self.starts.pop().map_or(0, |s| s.initial())
            };
        }
        let instance = Instance { depth, value, reversed, counting };
        let stack = self.counters.entry(name.to_string()).or_default();
        if let Some(top) = stack.last_mut().filter(|top| top.depth == depth) {
            *top = instance;
        } else {
            stack.push(instance);
            self.made.push((depth, name.to_string()));
        }
    }

    /// Ends every style containment entered at `depth` or deeper.
    fn close_contained(&mut self, depth: u32) {
        while let Some(&(_, quotes)) = self.contained.last().filter(|c| c.0 >= depth) {
            self.quote_depth.set(quotes);
            self.contained.pop();
        }
    }

    /// The innermost instance of `name`, made at `depth` with 0 when none is in
    /// scope. An instance from outside the enclosing style containment is out
    /// of reach of `counter-increment` and `counter-set`.
    fn change(&mut self, name: &str, depth: u32, increment: Option<i64>, set: Option<i64>) {
        let floor = self.contained.last().map(|c| c.0);
        let top = self.counters.get(name).and_then(|s| s.last());
        if top.is_none_or(|t| floor.is_some_and(|floor| t.depth <= floor)) {
            self.instantiate(name, depth, 0, false);
        }
        let slot = self.counters.get_mut(name).and_then(|s| s.last_mut()).expect("instantiated above");
        let by = increment.unwrap_or(if slot.reversed { -1 } else { 1 });
        if let Some(index) = slot.counting {
            self.starts[index].record(by, set);
        }
        // Keep 32-bit counter overflow semantics (CSS Lists 3 §4.2).
        // A wider literal supplies a wider counter or step.
        slot.value = set.unwrap_or_else(|| counter_sum(slot.value, by));
    }

    /// Applies the element's `counter-reset`, then `counter-increment`, then
    /// `counter-set`. A reset replaces an instance of the same name made by
    /// an earlier sibling (same depth) and nests inside any other. A list
    /// item that names no `list-item` increment increments it by 1.
    pub fn enter(&mut self, depth: u32, style: &ComputedStyle, is_list_item: bool) {
        self.close_contained(depth);
        self.apply(depth, style, is_list_item);
        // The element's own counter properties act outside its containment.
        if style.box_style.has_style_containment() {
            self.contained.push((depth, self.quote_depth.get()));
        }
    }

    fn apply(&mut self, depth: u32, style: &ComputedStyle, is_list_item: bool) {
        let bs = &style.box_style;
        if bs.misc.counter_reset.is_empty() && bs.misc.counter_increment.is_empty() && bs.misc.counter_set.is_empty() && !is_list_item {
            return;
        }
        if matches!(bs.display, crate::Display::None | crate::Display::Contents) { return; }
        for (entry, value) in bs.misc.counter_reset.values() {
            let reversed = reversed_name(entry);
            self.instantiate(reversed.unwrap_or(entry), depth, value, reversed.is_some());
        }
        let increments = &bs.misc.counter_increment;
        let sets = &bs.misc.counter_set;
        let implicit = is_list_item && !increments.iter().any(|(n, _)| n == "list-item");
        // The layout-time count uses the net step and last set *per element*.
        // Ordinary increments still apply in declaration order, including overflow.
        if self.counting && (increments.len() > 1 || !sets.is_empty()) {
            let mut steps = HashMap::<&str, (Option<i64>, Option<i64>)>::new();
            for (name, by) in increments.values() {
                let step = steps.entry(name).or_default().0.get_or_insert(0);
                *step = counter_sum(*step, by);
            }
            if implicit { steps.insert("list-item", (None, None)); }
            for (name, value) in sets.values() {
                steps.entry(name).or_insert((Some(0), None)).1 = Some(value);
            }
            for (name, (by, set)) in steps { self.change(name, depth, by, set); }
        } else {
            for (name, by) in increments.values() { self.change(name, depth, Some(by), None); }
            if implicit { self.change("list-item", depth, None, None); }
            for (name, value) in sets.values() { self.change(name, depth, Some(0), Some(value)); }
        }
    }

    /// Ends the scope of every instance made deeper than `depth`.
    pub fn leave(&mut self, depth: u32) {
        self.close_contained(depth);
        while self.made.last().is_some_and(|(d, _)| *d > depth) {
            let Some((_, name)) = self.made.pop() else { break };
            if let Some(stack) = self.counters.get_mut(&name) {
                stack.pop();
            }
        }
    }

    /// The innermost counter of `name`; 0 when none is in scope.
    pub fn value(&self, name: &str) -> i64 {
        self.counters.get(name).and_then(|s| s.last()).map_or(0, |t| t.value)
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
                        let parts: Vec<String> = stack.iter().map(|slot| counter_text(slot.value, *style)).collect();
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
