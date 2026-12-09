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
use makepad_web_css::{declared_longhands, get_inline_property, Declaration};

/// Shorthands a split shorthand's longhands fold back into, widest first per family.
const FOLDS: [&str; 33] = [
    "grid", "grid-template", "grid-area", "grid-row", "grid-column", "margin", "padding", "inset",
    "border", "border-top", "border-right", "border-bottom", "border-left", "border-width", "border-style",
    "border-color", "border-radius", "outline", "overflow", "gap", "place-content", "place-items",
    "place-self", "flex", "flex-flow", "background", "list-style", "text-decoration", "columns",
    "column-rule", "font", "transition", "animation",
];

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
    let block: String = kept.iter().map(|d| format!("{};", super::format_decl(d))).collect();
    let mut items: Vec<Item> = Vec::new();
    let mut covers: Vec<Vec<String>> = Vec::with_capacity(kept.len());
    let mut names: Vec<String> = Vec::with_capacity(kept.len());
    for (origin, d) in kept.iter().enumerate() {
        let single = format!("{};", super::format_decl(d));
        let lower = d.name.to_ascii_lowercase();
        let mut longhands = if css_props[origin] { declared_longhands(&single) } else { Vec::new() };
        // A shorthand pending substitution (`var()`) still sets every longhand it names.
        if css_props[origin] && (longhands.is_empty() || (longhands.len() == 1 && longhands[0] == lower)) {
            let all = declared_longhands(&format!("{lower}: initial;"));
            if all.len() > 1 { longhands = all; }
        }
        names.push(canonical_shorthand(&lower, &longhands).unwrap_or(&lower).to_owned());
        let raw = || {
            let raw = d.declaration_value_text();
            if d.name.starts_with("--") && raw.trim().is_empty() { " ".to_owned() } else { raw.trim().to_owned() }
        };
        let set: Vec<(String, String)> = match longhands.as_slice() {
            [] => vec![(if d.name.starts_with("--") { d.name.clone() } else { d.name.to_ascii_lowercase() }, raw())],
            // A logical longhand stays itself: only a legacy alias names the property it aliases.
            [one] if is_longhand_decl(d, one) => vec![(if legacy_alias(&lower) { one.clone() } else { lower.clone() }, raw())],
            many => many.iter().map(|l| (l.clone(), get_inline_property(&single, l))).collect(),
        };
        covers.push(set.iter().map(|(l, _)| l.clone()).collect());
        for (name, value) in set {
            if let Some(pos) = items.iter().position(|i| i.name == name) {
                if items[pos].important && !d.important {
                    continue;
                }
                items.remove(pos);
            }
            items.push(Item { name, important: d.important, value, origin });
        }
    }
    let mut out: Vec<String> = Vec::new();
    let mut done = vec![false; items.len()];
    for i in 0..items.len() {
        if done[i] {
            continue;
        }
        let it = &items[i];
        let d = &kept[it.origin];
        let bang = if it.important { " !important" } else { "" };
        let shorthand = covers[it.origin].len() > 1 || !is_longhand_decl(d, &it.name);
        let lower = d.name.to_ascii_lowercase();
        let intact = shorthand && !NEVER_FOLDED.contains(&lower.as_str())
            && covers[it.origin].iter().all(|l| items.iter().any(|x| x.name == *l && x.origin == it.origin));
        if intact {
            let written = super::format_decl(d);
            out.push(format!("{}{};", names[it.origin], &written[d.name.len()..]));
            mark(&items, &mut done, &covers[it.origin]);
            continue;
        }
        {
            if let Some((name, longhands, value)) = fold(&items, &done, &block, it, &names[it.origin]) {
                out.push(format!("{name}: {value}{bang};"));
                mark(&items, &mut done, &longhands);
                continue;
            }
        }
        out.push(format!("{}: {}{bang};", it.name, it.value));
        done[i] = true;
    }
    out.join(" ")
}

/// True when `d` sets just `longhand` under its own name or a legacy alias of it.
fn is_longhand_decl(d: &Declaration, longhand: &str) -> bool {
    !FOLDS.iter().chain(&NEVER_FOLDED).any(|s| d.name.eq_ignore_ascii_case(s)) && !longhand.is_empty()
}

/// The widest shorthand among the written one and [`FOLDS`] that holds `it`, whose longhands
/// are all unserialized with `it`'s importance, and that has a value over `block`.
fn fold(items: &[Item], done: &[bool], block: &str, it: &Item, written: &str) -> Option<(String, Vec<String>, String)> {
    let mut best: Option<(String, Vec<String>, String)> = None;
    for s in std::iter::once(written).chain(FOLDS.iter().copied()) {
        if NEVER_FOLDED.contains(&s) {
            continue;
        }
        let longhands = declared_longhands(&format!("{s}: initial;"));
        if longhands.len() < 2 || !longhands.contains(&it.name) || best.as_ref().is_some_and(|b| b.1.len() >= longhands.len()) {
            continue;
        }
        let complete = longhands.iter().all(|l| {
            items.iter().enumerate().any(|(j, x)| x.name == *l && !done[j] && x.important == it.important)
        });
        if !complete || crosses_logical(items, &longhands) {
            continue;
        }
        let value = get_inline_property(block, s);
        if !value.is_empty() {
            best = Some((s.to_owned(), longhands, value));
        }
    }
    best
}

/// Whether a declaration of the other mapping logic of a group `longhands` belong to sits
/// between the first and the last of them (CSSOM §6.7.2 "serialize a CSS declaration
/// block"): folding would move a side past it and change which one wins.
fn crosses_logical(items: &[Item], longhands: &[String]) -> bool {
    let at: Vec<usize> = items.iter().enumerate().filter(|(_, x)| longhands.contains(&x.name)).map(|(j, _)| j).collect();
    let (Some(&lo), Some(&hi)) = (at.first(), at.last()) else { return false };
    let groups: Vec<(String, bool)> = longhands.iter().filter_map(|l| logical_group(l)).collect();
    items[lo..=hi].iter().filter(|x| !longhands.contains(&x.name)).filter_map(|x| logical_group(&x.name))
        .any(|(g, logical)| groups.iter().any(|(lg, ll)| *lg == g && *ll != logical))
}

/// The standard shorthand a vendor-prefixed one aliases (`-webkit-flex` for `flex`): the
/// listed shorthand that sets the same longhands.
fn canonical_shorthand(name: &str, longhands: &[String]) -> Option<&'static str> {
    if !name.starts_with('-') || longhands.len() < 2 {
        return None;
    }
    FOLDS.iter().copied().find(|s| declared_longhands(&format!("{s}: initial;")) == longhands)
}

fn mark(items: &[Item], done: &mut [bool], longhands: &[String]) {
    for (j, x) in items.iter().enumerate() {
        if longhands.contains(&x.name) {
            done[j] = true;
        }
    }
}

/// What taking the longhands `targets` of the property `key` out of the declaration `d` leaves
/// of it (CSSOM §6.7.2: a block holds longhands, so `removeProperty()` takes a shorthand's
/// longhands from it, and `setProperty()` replaces them in place). `None` keeps `d` as written:
/// it covers none of them. `Some` lists the declarations that replace it, empty when `d` is
/// gone. A longhand still waiting on the shorthand's `var()` has no value of its own, so it
/// goes too. Logical and physical properties are distinct in a declaration block (CSS
/// Logical 1 §4): a logical one only goes with its own name or its own logical shorthand.
pub(super) fn without_longhands(d: &Declaration, key: &str, targets: &[String]) -> Option<Vec<String>> {
    if targets.is_empty() || d.name.starts_with("--") {
        return None;
    }
    let (key, name) = (key.to_ascii_lowercase(), d.name.to_ascii_lowercase());
    let important = if d.important { " !important" } else { "" };
    if logical_pair(&key).is_some_and(|parts| parts.contains(&name)) {
        return Some(Vec::new());
    }
    if let Some(parts) = logical_pair(&name) {
        let gone = parts.iter().position(|p| *p == key)?;
        let raw = d.declaration_value_text();
        let values = components(&raw);
        // `margin-inline: <start> <end>?`: the end defaults to the start.
        let kept = if gone == 0 { values.get(1).or(values.first()) } else { values.first() };
        return Some(match kept.filter(|_| !waits(&raw) && values.len() <= 2) {
            Some(v) => vec![format!("{}: {v}{important}", parts[1 - gone])],
            None => Vec::new(),
        });
    }
    if logical(&key, targets) {
        return None;
    }
    let members = declared_longhands(&format!("{}: initial;", d.name));
    if logical(&name, &members) || !members.iter().any(|m| targets.contains(m)) {
        return None;
    }
    if members.len() == 1 {
        return Some(Vec::new());
    }
    let single = super::format_decl(d);
    let pending = waits(&single);
    let mut out = Vec::new();
    for m in members.iter().filter(|m| !targets.contains(m)) {
        let v = get_inline_property(&single, m);
        if !v.is_empty() {
            out.push(format!("{m}: {v}{important}"));
        } else if !pending {
            return None;
        }
    }
    Some(out)
}

/// The longhands of a two-value logical shorthand (CSS Logical 1 §4.2–§4.4).
fn logical_pair(lower: &str) -> Option<[String; 2]> {
    matches!(lower, "margin-inline" | "margin-block" | "padding-inline" | "padding-block" | "inset-inline" | "inset-block")
        .then(|| [format!("{lower}-start"), format!("{lower}-end")])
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

/// The logical property group of the longhand `name` (CSS Logical 1 §4: `margin-top` and
/// `margin-inline-start` share `margin-*`) and whether `name` is its logical member.
fn logical_group(name: &str) -> Option<(String, bool)> {
    let logical = name.split('-').any(|s| s == "block" || s == "inline");
    let name = if matches!(name, "top" | "right" | "bottom" | "left") { format!("inset-{name}") } else { name.to_owned() };
    for size in ["width", "height", "inline-size", "block-size"] {
        if let Some(prefix) = name.strip_suffix(size).filter(|p| matches!(*p, "" | "min-" | "max-")) {
            return Some((format!("{prefix}size"), logical));
        }
    }
    for side in ["block-start", "block-end", "inline-start", "inline-end", "top", "right", "bottom", "left"] {
        let Some(at) = name.find(&format!("-{side}")) else { continue };
        let rest = &name[at + 1 + side.len()..];
        if rest.is_empty() || rest.starts_with('-') {
            return Some((format!("{}-*{rest}", &name[..at]), logical));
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

/// Whether the property `lower`, which sets `longhands`, is a logical one: a longhand the
/// engine maps to a physical one that is not an alias of it, or a `block` / `inline` shorthand.
fn logical(lower: &str, longhands: &[String]) -> bool {
    match longhands {
        [one] => one != lower && !legacy_alias(lower),
        _ => lower.split('-').any(|s| s == "block" || s == "inline"),
    }
}
