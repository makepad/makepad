#![forbid(unsafe_code)]
//! `CSSStyleDeclaration.cssText` (CSSOM §6.7.2, "serialize a CSS declaration block").
//!
//! Each declaration is expanded to the longhands it sets; a later declaration of a longhand
//! takes it over (an `!important` one keeps it against a normal one), and it moves to the end.
//! A shorthand whose longhands all still come from it serializes as written; one that lost a
//! longhand serializes its remaining longhands, folded into each listed shorthand they still
//! fill completely (`grid-template` out of a `grid` that lost `grid-auto-flow`). Legacy alias
//! names serialize as the property they alias (`word-wrap` as `overflow-wrap`), and the
//! `size` shorthands always as their longhands (CSS Sizing 4 §3.2).
use crate::cssom_js::{initial_longhands, logical_names};
use makepad_web_css::cssom::{inline_longhands, inline_property, listed_longhands};
use makepad_web_css::{get_inline_property, parse_inline_style, Declaration};
use std::sync::OnceLock;

/// Shorthands a split shorthand's longhands fold back into, widest first per family.
const FOLDS: [&str; 40] = [
    "grid", "grid-template", "grid-area", "grid-row", "grid-column", "margin", "padding", "inset",
    "border", "border-top", "border-right", "border-bottom", "border-left", "border-width", "border-style",
    "border-color", "border-radius", "outline", "overflow", "gap", "place-content", "place-items",
    "place-self", "flex", "flex-flow", "background", "list-style", "text-decoration", "columns",
    "column-rule", "font", "transition", "animation", "border-image",
    "margin-inline", "margin-block", "padding-inline", "padding-block", "inset-inline", "inset-block",
];

/// The [`FOLDS`] whose longhands all belong to a wider one too.
const PARTS: [&str; 11] = ["border-top", "border-right", "border-bottom", "border-left", "border-width", "border-style",
    "border-color", "grid-template", "grid-area", "grid-row", "grid-column"];

/// Shorthands that never serialize as themselves.
const NEVER_FOLDED: [&str; 3] = ["size", "min-size", "max-size"];

struct Item {
    name: String,
    important: bool,
    value: String,
    /// The index of the declaration that set it.
    origin: usize,
}

/// `kept` holds the valid declarations in order; `css_props[i]` says whether declaration `i`
/// is one this engine expands (not a custom property, nor an SVG or extra property).
pub(super) fn serialize_declarations(kept: &[Declaration], css_props: &[bool]) -> String {
    let mut block = String::new();
    let mut items: Vec<Item> = Vec::new();
    // A shorthand is intact while all its members still have this origin.
    let mut origins = Vec::with_capacity(kept.len());
    for (origin, d) in kept.iter().enumerate() {
        let start = block.len();
        block.push_str(&super::format_decl(d));
        block.push(';');
        let lower = d.name.to_ascii_lowercase();
        let single = if css_props[origin] { parse_inline_style(&block[start..]) } else { Vec::new() };
        let mut longhands = logical_names(&lower, inline_longhands(&single));
        // A shorthand pending substitution (`var()`) still sets every longhand it names.
        if css_props[origin] && (longhands.is_empty() || (longhands.len() == 1 && longhands[0] == lower)) {
            let all = initial_longhands(&lower);
            if all.len() > 1 { longhands = all; }
        }
        let canonical = canonical_shorthand(&lower, &longhands).unwrap_or(&lower);
        origins.push((canonical.to_owned(), longhands.len().max(1)));
        let raw = || {
            let raw = d.declaration_value_text();
            if d.name.starts_with("--") && raw.trim().is_empty() { " ".to_owned() } else { raw.trim().to_owned() }
        };
        let mut set = |name, value| {
            if let Some(pos) = items.iter().position(|i| i.name == name) {
                if items[pos].important && !d.important { return; }
                items.remove(pos);
            }
            items.push(Item { name, important: d.important, value, origin });
        };
        match longhands.as_slice() {
            [] => set(d.name.to_string(), raw()),
            // A logical longhand stays itself: only a legacy alias names the property it aliases.
            [one] if is_longhand_decl(d, one) => set(if legacy_alias(&lower) { one.clone() } else { lower }, raw()),
            _ => for name in longhands {
                let value = inline_property(&single, &name);
                set(name, value);
            },
        }
    }
    // Only split shorthands need the whole declaration block. Parse it once
    // even when several wider shorthands have to be considered.
    let parsed = std::cell::OnceCell::new();
    let read = |name: &str| inline_property(parsed.get_or_init(|| parse_inline_style(&block)), name);
    let all = all_keyword(&items);
    let mut out: Vec<String> = Vec::new();
    let mut done = vec![false; items.len()];
    for i in 0..items.len() {
        if done[i] {
            continue;
        }
        let it = &items[i];
        if let Some((longhands, value, important)) = all {
            // `all` also stands for the logical longhands, but never for `direction`,
            // `unicode-bidi` or a custom property.
            let covered = |x: &Item| x.value == value && x.important == important
                && !x.name.starts_with("--") && !matches!(x.name.as_str(), "direction" | "unicode-bidi");
            if longhands.contains(&it.name.as_str()) {
                let bang = if important { " !important" } else { "" };
                out.push(format!("all: {value}{bang};"));
                mark(&items, &mut done, covered);
                continue;
            }
        }
        let d = &kept[it.origin];
        let bang = if it.important { " !important" } else { "" };
        let (canonical, count) = &origins[it.origin];
        let shorthand = *count > 1 || !is_longhand_decl(d, &it.name);
        let lower = d.name.to_ascii_lowercase();
        let intact = shorthand && !NEVER_FOLDED.contains(&lower.as_str())
            && items.iter().zip(&done).filter(|(x, used)| !**used && x.origin == it.origin).count() == *count;
        // Other declarations can complete a shorthand that also covers this one.
        let part = intact && items.len() > *count && PARTS.contains(&lower.as_str());
        let wider = if part { fold(&items, &done, &read, it, &lower) } else { None }
            .filter(|(_, longhands, _)| longhands.len() > *count);
        if intact && wider.is_none() {
            let written = super::format_decl(d);
            match canonical_value(d, &lower) {
                Some(value) => out.push(format!("{canonical}: {value}{bang};")),
                None => out.push(format!("{canonical}{};", &written[d.name.len()..])),
            }
            mark(&items, &mut done, |x| x.origin == it.origin);
            continue;
        }
        if let Some((name, longhands, value)) = wider.or_else(|| fold(&items, &done, &read, it, canonical)) {
            out.push(format!("{name}: {value}{bang};"));
            mark(&items, &mut done, |x| longhands.contains(&x.name));
            continue;
        }
        let canonical = (!shorthand).then(|| canonical_value(d, &lower)).flatten();
        out.push(format!("{}: {}{bang};", super::escaped_name(&it.name), canonical.as_deref().unwrap_or(&it.value)));
        done[i] = true;
    }
    out.join(" ")
}

/// The longhands, value and importance of `all`, when every longhand it covers is declared
/// with one CSS-wide keyword and one importance.
fn all_keyword(items: &[Item]) -> Option<(&'static [&'static str], &str, bool)> {
    static ALL: OnceLock<Vec<&str>> = OnceLock::new();
    let longhands = ALL.get_or_init(|| listed_longhands("all").unwrap().collect());
    if items.len() < longhands.len() {
        return None;
    }
    let first = items.iter().find(|i| longhands.first().copied() == Some(i.name.as_str()))?;
    let keyword = ["inherit", "initial", "unset", "revert", "revert-layer"].contains(&first.value.as_str());
    let declared: std::collections::HashSet<&str> = items.iter()
        .filter(|i| i.value == first.value && i.important == first.important).map(|i| i.name.as_str()).collect();
    (keyword && longhands.iter().all(|l| declared.contains(*l)))
        .then_some((longhands.as_slice(), first.value.as_str(), first.important))
}

/// `d` as a block that script wrote keeps it: its value canonical where that loses nothing,
/// else the `written` declaration.
pub(super) fn stored(d: &Declaration, written: String) -> String {
    let name = d.name.to_ascii_lowercase();
    let canonical = canonical_value(d, &name).filter(|_| name == "font" || parsed_whole(&d.declaration_value_text()));
    canonical.map_or(written, |value| format!("{}: {value}{}", d.name, if d.important { " !important" } else { "" }))
}

/// Whether parsing resolves all of `value`: it holds no math and no color that keeps its parts
/// (`color-mix()`, `none` channels, a relative color) for the computed value.
fn parsed_whole(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let rgb = lower.match_indices('(').all(|(at, _)| lower[..at].ends_with("rgb") || lower[..at].ends_with("rgba"));
    !lower.contains('(') || rgb && !lower.contains("from") && !lower.contains("none")
}

/// The serialization of a declaration whose written text is not canonical: a specified color,
/// the sides of `margin` / `padding`, the parts of a border, the spacing of `font`'s `/`. `None` keeps the text.
fn canonical_value(d: &Declaration, name: &str) -> Option<String> {
    let color = name == "color" || name.ends_with("-color") && !matches!(name, "border-color" | "scrollbar-color");
    if !color && !matches!(name, "font" | "margin" | "padding" | "border" | "border-top" | "border-right" | "border-bottom" | "border-left") {
        return None;
    }
    let written = d.declaration_value_text();
    if waits(&written) {
        return None;
    }
    if name == "font" {
        let parts: Vec<&str> = components(&written);
        let slashed = parts.iter().any(|p| !p.starts_with(['"', '\'']) && p.contains('/') && !p.contains('('));
        return slashed.then(|| parts.iter().map(|p| {
            if p.starts_with(['"', '\'']) || p.contains('(') { (*p).to_owned() }
            else { p.split('/').map(str::trim).collect::<Vec<_>>().join(" / ").trim().to_owned() }
        }).collect::<Vec<_>>().join(" "));
    }
    let value = get_inline_property(&format!("{};", super::format_decl(d)), name);
    (!value.is_empty()).then_some(value)
}

/// True when `d` sets just `longhand` under its own name or a legacy alias of it.
fn is_longhand_decl(d: &Declaration, longhand: &str) -> bool {
    !FOLDS.iter().chain(&NEVER_FOLDED).any(|s| d.name.eq_ignore_ascii_case(s)) && !longhand.is_empty()
}

/// The widest shorthand among the written one and [`FOLDS`] that holds `it`, whose longhands
/// are all unserialized with `it`'s importance and have a value in the declaration block.
fn fold(items: &[Item], done: &[bool], read: &impl Fn(&str) -> String, it: &Item, written: &str) -> Option<(String, Vec<String>, String)> {
    static GROUPS: OnceLock<[Vec<String>; FOLDS.len()]> = OnceLock::new();
    let groups = GROUPS.get_or_init(|| FOLDS.map(initial_longhands));
    let candidates = FOLDS.into_iter().zip(groups.iter().map(Vec::as_slice));
    let own = initial_longhands(written);
    let mut best: Option<(&str, &[String], String)> = None;
    for (s, longhands) in std::iter::once((written, own.as_slice())).chain(candidates) {
        if NEVER_FOLDED.contains(&s) {
            continue;
        }
        if longhands.len() < 2 || !longhands.contains(&it.name) || best.as_ref().is_some_and(|b| b.1.len() >= longhands.len()) {
            continue;
        }
        let complete = longhands.iter().all(|l| {
            items.iter().enumerate().any(|(j, x)| x.name == *l && !done[j] && x.important == it.important)
        });
        let logical = longhands.iter().all(|l| logical_group(l).is_some_and(|(_, logical)| logical));
        if !complete || crosses_logical(items, longhands, logical) {
            continue;
        }
        // The engine reads logical longhands as physical ones, so only these are looked at.
        let value = if logical {
            let own = items.iter().filter(|x| longhands.contains(&x.name)).map(|x| format!("{}: {};", x.name, x.value));
            get_inline_property(&own.collect::<String>(), s)
        } else { read(s) };
        if !value.is_empty() {
            best = Some((s, longhands, value));
        }
    }
    best.map(|(name, longhands, value)| (name.to_owned(), longhands.to_vec(), value))
}

/// Whether a declaration of the other mapping logic of a group `longhands` belong to sits
/// between the first and the last of them (CSSOM §6.7.2 "serialize a CSS declaration
/// block"): folding would move a side past it and change which one wins. The sides of the
/// other axis count too for a logical shorthand.
fn crosses_logical(items: &[Item], longhands: &[String], logical_only: bool) -> bool {
    let mut members = items.iter().enumerate().filter(|(_, x)| longhands.contains(&x.name));
    let (Some((lo, _)), Some((hi, _))) = (members.next(), members.next_back()) else { return false };
    let groups: Vec<_> = longhands.iter().filter_map(|l| logical_group(l)).collect();
    items[lo..=hi].iter().filter(|x| !longhands.contains(&x.name)).filter_map(|x| logical_group(&x.name))
        .any(|(g, logical)| groups.iter().any(|(lg, ll)| *lg == g && (logical_only || *ll != logical)))
}

/// The standard shorthand a vendor-prefixed one aliases (`-webkit-flex` for `flex`): the
/// listed shorthand that sets the same longhands.
fn canonical_shorthand(name: &str, longhands: &[String]) -> Option<&'static str> {
    if !name.starts_with('-') || longhands.len() < 2 {
        return None;
    }
    FOLDS.iter().copied().find(|s| listed_longhands(s).is_some_and(|ids| ids.eq(longhands.iter().map(String::as_str))))
}

fn mark(items: &[Item], done: &mut [bool], covered: impl Fn(&Item) -> bool) {
    for (item, used) in items.iter().zip(done) {
        *used |= covered(item);
    }
}

/// What taking the longhands `targets` out of the declaration `d` leaves of it (CSSOM §6.7.2:
/// a block holds longhands, so `removeProperty()` takes a shorthand's longhands from it, and
/// `setProperty()` replaces them in place). `None` keeps `d` as written: it covers none of them.
/// `Some` lists the declarations that replace it, empty when `d` is gone. A longhand still
/// waiting on the shorthand's `var()` has no value of its own, so it goes too.
pub(super) fn without_longhands(d: &Declaration, targets: &[String]) -> Option<Vec<String>> {
    if targets.is_empty() || d.name.starts_with("--") {
        return None;
    }
    let important = if d.important { " !important" } else { "" };
    let members = initial_longhands(&d.name);
    if !members.iter().any(|m| targets.contains(m)) {
        return None;
    }
    if members.len() == 1 {
        return Some(Vec::new());
    }
    let single = super::format_decl(d);
    let pending = waits(&single);
    let single = parse_inline_style(&single);
    let mut out = Vec::new();
    for m in members.iter().filter(|m| !targets.contains(m)) {
        let v = inline_property(&single, m);
        if !v.is_empty() {
            out.push(format!("{m}: {v}{important}"));
        } else if !pending {
            return None;
        }
    }
    Some(out)
}

/// Logical and physical properties are distinct in a declaration block (CSS Logical 1 §4).
/// Only those reads require a separate block with the other mapping removed.
pub(super) fn read_property(declarations: &[Declaration], key: &str) -> String {
    let logical = |name: &str| ["inline", "block", "-start-", "-end-"].iter().any(|part| name.contains(part));
    if key.starts_with("--") || key.eq_ignore_ascii_case("all") || !(logical(key) || declarations.iter().any(|d| logical(&d.name))) {
        return inline_property(declarations, key);
    }
    let read = initial_longhands(key);
    let sets = |d: &&Declaration| d.name.eq_ignore_ascii_case(key)
        || !d.name.starts_with("--") && initial_longhands(&d.name).iter().any(|l| read.contains(l));
    let subset: String = declarations.iter().filter(sets).map(|d| format!("{};", super::format_decl(d))).collect();
    get_inline_property(&subset, key)
}

/// Whether a value waits on a substitution (CSS Variables 1 §3): its longhands have none yet.
fn waits(css: &str) -> bool {
    let lower = css.to_ascii_lowercase();
    ["var(", "env(", "attr("].iter().any(|f| lower.contains(f))
}

/// The top-level, whitespace-separated component values of `raw`.
fn components(raw: &str) -> Vec<&str> {
    let (mut out, mut depth, mut start, mut quote) = (Vec::new(), 0i32, None, None);
    for (i, c) in raw.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => { quote = Some(c); start.get_or_insert(i); }
            (None, '(') => { depth += 1; start.get_or_insert(i); }
            (None, ')') => depth -= 1,
            (None, c) if c.is_whitespace() && depth == 0 => {
                if let Some(s) = start.take() { out.push(&raw[s..i]); }
            }
            _ => { start.get_or_insert(i); }
        }
    }
    out.extend(start.map(|s| &raw[s..]));
    out
}

#[derive(PartialEq)]
enum LogicalGroup<'a> {
    Size(&'a str),
    Side(&'a str, &'a str),
}

/// The shared group of physical and logical declarations (CSS Logical 1 §4)
/// and whether this member is logical. The group omits the side or axis.
fn logical_group(name: &str) -> Option<(LogicalGroup<'_>, bool)> {
    let logical = name.split('-').any(|s| s == "block" || s == "inline");
    if matches!(name, "top" | "right" | "bottom" | "left") {
        return Some((LogicalGroup::Side("inset", ""), false));
    }
    for size in ["width", "height", "inline-size", "block-size"] {
        if let Some(prefix) = name.strip_suffix(size).filter(|p| matches!(*p, "" | "min-" | "max-")) {
            return Some((LogicalGroup::Size(prefix), logical));
        }
    }
    for side in ["-block-start", "-block-end", "-inline-start", "-inline-end", "-top", "-right", "-bottom", "-left"] {
        let Some((prefix, suffix)) = name.split_once(side) else { continue };
        if suffix.is_empty() || suffix.starts_with('-') {
            return Some((LogicalGroup::Side(prefix, suffix), logical));
        }
    }
    None
}

/// A legacy name the style engine expands to the property it aliases (CSS Cascade 5 §3.2):
/// `-webkit-` aliases, `word-wrap`, the `grid-*gap` names and `page-break-*`.
fn legacy_alias(lower: &str) -> bool {
    lower.starts_with("-webkit-") || matches!(lower, "word-wrap" | "grid-gap" | "grid-row-gap" | "grid-column-gap"
        | "page-break-before" | "page-break-after" | "page-break-inside")
}
