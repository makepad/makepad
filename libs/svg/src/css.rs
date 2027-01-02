//! SVG `<style>` CSS parser, full simple/compound/combinator selector matcher,
//! `(id, class, tag)` specificity calculation, and `!important` cascade engine.

use crate::scene::SvgProps;
use crate::xml::XmlArena;

const MAX_CSS_BLOCK_DEPTH: usize = 16;

/// CSS specificity tuple `(id, class/attr/pseudo, tag)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Specificity(pub u32, pub u32, pub u32);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttrOp {
    Exists,
    Equals(String),
    Includes(String),
    DashMatch(String),
    Prefix(String),
    Suffix(String),
    Substring(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttrSelector {
    pub name: String,
    pub op: AttrOp,
    pub case_insensitive: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Combinator {
    Descendant,
    Child,
    NextSibling,
    SubsequentSibling,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompoundSelector {
    pub tag: Option<String>,
    pub id: Option<String>,
    pub classes: Vec<String>,
    pub attrs: Vec<AttrSelector>,
    pub universal: bool,
    pub is_root: bool,
    pub unsupported: bool,
}

impl CompoundSelector {
    fn is_empty(&self) -> bool {
        self.tag.is_none()
            && self.id.is_none()
            && self.classes.is_empty()
            && self.attrs.is_empty()
            && !self.universal
            && !self.is_root
            && !self.unsupported
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComplexSelector {
    /// Ordered left-to-right; `parts[0].0` is `None`, subsequent entries carry
    /// the combinator connecting the previous compound to this compound.
    pub parts: Vec<(Option<Combinator>, CompoundSelector)>,
    pub specificity: Specificity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CssDecl {
    pub name: String,
    pub value: String,
    pub important: bool,
}

#[derive(Clone, Debug)]
pub struct CssRule {
    pub selector: ComplexSelector,
    pub decls: Vec<CssDecl>,
    pub order: usize,
}

/// Collects and parses all `<style>` elements in document order across an `XmlArena`.
pub fn collect_style_rules(arena: &XmlArena, root_idx: usize) -> Vec<CssRule> {
    let mut rules = Vec::new();
    let mut stack = vec![root_idx];
    while let Some(idx) = stack.pop() {
        let Some(node) = arena.nodes.get(idx) else { continue };
        if node.tag == "style" {
            parse_stylesheet_into(&node.text, &mut rules);
        }
        for &c in node.children.iter().rev() {
            stack.push(c);
        }
    }
    rules
}

/// Parses a CSS stylesheet string into a list of rules.
pub fn parse_stylesheet(css: &str) -> Vec<CssRule> {
    let mut rules = Vec::new();
    parse_stylesheet_into(css, &mut rules);
    rules
}

fn parse_stylesheet_into(css: &str, out: &mut Vec<CssRule>) {
    let clean = strip_css_comments(css);
    parse_blocks(&clean, out, 0);
}

fn strip_css_comments(css: &str) -> String {
    if !css.contains("/*") {
        return css.to_owned();
    }
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        rest = match rest[start + 2..].find("*/") {
            Some(end) => &rest[start + 2 + end + 2..],
            None => "",
        };
    }
    out.push_str(rest);
    out
}

fn parse_blocks(mut s: &str, out: &mut Vec<CssRule>, depth: usize) {
    if depth >= MAX_CSS_BLOCK_DEPTH {
        return;
    }
    while !s.is_empty() {
        let Some(open) = find_unquoted_byte(s, b'{') else { break };
        let header = s[..open].trim();
        let after = &s[open + 1..];
        let Some(close) = find_matching_brace(after) else { break };
        let body = &after[..close];

        // Skip any preceding top-level `;` statements (like `@import ...;`) in header.
        let sel_header = header.rsplit(';').next().unwrap_or(header).trim();
        if sel_header.starts_with('@') {
            let low = sel_header.to_ascii_lowercase();
            if low.starts_with("@media") || low.starts_with("@layer") || low.starts_with("@scope") || low.starts_with("@supports") {
                parse_blocks(body, out, depth + 1);
            }
        } else if !sel_header.is_empty() {
            let decls = parse_decls(body);
            if !decls.is_empty() {
                for raw_sel in split_selector_list(sel_header) {
                    if let Some(selector) = parse_selector(raw_sel) {
                        let order = out.len();
                        out.push(CssRule { selector, decls: decls.clone(), order });
                    }
                }
            }
        }
        s = &after[close + 1..];
    }
}

fn find_unquoted_byte(s: &str, needle: u8) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut quote: u8 = 0;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' && i + 1 < b.len() {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_matching_brace(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut depth = 1usize;
    let mut quote: u8 = 0;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' && i + 1 < b.len() {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
        } else {
            match c {
                b'"' | b'\'' => quote = c,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn split_selector_list(s: &str) -> Vec<&str> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut bracket = 0usize;
    let mut paren = 0usize;
    let mut quote: u8 = 0;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' && i + 1 < b.len() {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
        } else {
            match c {
                b'"' | b'\'' => quote = c,
                b'[' => bracket += 1,
                b']' => bracket = bracket.saturating_sub(1),
                b'(' => paren += 1,
                b')' => paren = paren.saturating_sub(1),
                b',' if bracket == 0 && paren == 0 => {
                    out.push(s[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    out.push(s[start..].trim());
    out
}

/// Parses semicolon-separated CSS declarations (`prop: value !important; ...`).
pub fn parse_decls(block: &str) -> Vec<CssDecl> {
    let mut out = Vec::new();
    let b = block.as_bytes();
    let mut start = 0usize;
    let mut paren = 0usize;
    let mut quote: u8 = 0;
    let mut i = 0;
    let mut parts = Vec::new();
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' && i + 1 < b.len() {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
        } else {
            match c {
                b'"' | b'\'' => quote = c,
                b'(' => paren += 1,
                b')' => paren = paren.saturating_sub(1),
                b';' if paren == 0 => {
                    parts.push(&block[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    if start < block.len() {
        parts.push(&block[start..]);
    }
    for part in parts {
        if let Some((k, v)) = part.split_once(':') {
            let name = k.trim().to_ascii_lowercase();
            let raw_v = v.trim();
            let (value, important) = strip_important(raw_v);
            if !name.is_empty() && !value.is_empty() {
                out.push(CssDecl { name, value: value.to_owned(), important });
            }
        }
    }
    out
}

fn strip_important(val: &str) -> (&str, bool) {
    let trimmed = val.trim_end();
    if let Some(bang) = trimmed.rfind('!') {
        let after = trimmed[bang + 1..].trim();
        if after.eq_ignore_ascii_case("important") {
            return (trimmed[..bang].trim_end(), true);
        }
    }
    (trimmed, false)
}

/// Parses a single CSS complex selector (`a > b.c#d[x="y"] + e ~ f`).
pub fn parse_selector(s: &str) -> Option<ComplexSelector> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let b = s.as_bytes();
    let mut i = 0;
    let mut parts: Vec<(Option<Combinator>, CompoundSelector)> = Vec::new();
    let mut pending_comb: Option<Combinator> = None;

    while i < b.len() {
        let mut saw_ws = false;
        while i < b.len() && b[i].is_ascii_whitespace() {
            saw_ws = true;
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        if !parts.is_empty() && pending_comb.is_none() {
            match b[i] {
                b'>' => { pending_comb = Some(Combinator::Child); i += 1; continue; }
                b'+' => { pending_comb = Some(Combinator::NextSibling); i += 1; continue; }
                b'~' => { pending_comb = Some(Combinator::SubsequentSibling); i += 1; continue; }
                _ if saw_ws => { pending_comb = Some(Combinator::Descendant); }
                _ => return None,
            }
        }
        let Some(compound) = parse_compound(s, &mut i) else { return None };
        if compound.is_empty() {
            return None;
        }
        let comb = if parts.is_empty() { None } else { Some(pending_comb.take().unwrap_or(Combinator::Descendant)) };
        parts.push((comb, compound));
    }

    if parts.is_empty() || pending_comb.is_some() {
        return None;
    }
    let mut spec = Specificity(0, 0, 0);
    for (_, c) in &parts {
        if c.id.is_some() {
            spec.0 += 1;
        }
        spec.1 += c.classes.len() as u32 + c.attrs.len() as u32 + u32::from(c.is_root);
        if c.tag.is_some() {
            spec.2 += 1;
        }
    }
    Some(ComplexSelector { parts, specificity: spec })
}

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c >= 0x80
}

fn read_ident<'a>(s: &'a str, i: &mut usize) -> &'a str {
    let b = s.as_bytes();
    let start = *i;
    while *i < b.len() && is_ident_byte(b[*i]) {
        *i += 1;
    }
    &s[start..*i]
}

fn parse_compound(s: &str, i: &mut usize) -> Option<CompoundSelector> {
    let b = s.as_bytes();
    let mut comp = CompoundSelector::default();
    if *i < b.len() && b[*i] == b'*' {
        comp.universal = true;
        *i += 1;
    } else if *i < b.len() && is_ident_byte(b[*i]) {
        let tag = read_ident(s, i);
        if !tag.is_empty() {
            comp.tag = Some(tag.to_ascii_lowercase());
        }
    }
    while *i < b.len() {
        match b[*i] {
            b'#' => {
                *i += 1;
                let id = read_ident(s, i);
                if id.is_empty() {
                    return None;
                }
                comp.id = Some(id.to_owned());
            }
            b'.' => {
                *i += 1;
                let cls = read_ident(s, i);
                if cls.is_empty() {
                    return None;
                }
                comp.classes.push(cls.to_owned());
            }
            b'[' => {
                *i += 1;
                let attr = parse_attr_selector(s, i)?;
                comp.attrs.push(attr);
            }
            b':' => {
                *i += 1;
                let double = *i < b.len() && b[*i] == b':';
                if double {
                    *i += 1;
                }
                let pseudo = read_ident(s, i).to_ascii_lowercase();
                if *i < b.len() && b[*i] == b'(' {
                    *i += 1;
                    let mut pdepth = 1usize;
                    while *i < b.len() && pdepth > 0 {
                        if b[*i] == b'(' { pdepth += 1; } else if b[*i] == b')' { pdepth -= 1; }
                        *i += 1;
                    }
                    comp.unsupported = true;
                } else if !double && pseudo == "root" {
                    comp.is_root = true;
                } else {
                    comp.unsupported = true;
                }
            }
            c if c.is_ascii_whitespace() || c == b'>' || c == b'+' || c == b'~' => break,
            _ => return None,
        }
    }
    Some(comp)
}

fn parse_attr_selector(s: &str, i: &mut usize) -> Option<AttrSelector> {
    let b = s.as_bytes();
    while *i < b.len() && b[*i].is_ascii_whitespace() { *i += 1; }
    let name = read_ident(s, i).to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    while *i < b.len() && b[*i].is_ascii_whitespace() { *i += 1; }
    if *i < b.len() && b[*i] == b']' {
        *i += 1;
        return Some(AttrSelector { name, op: AttrOp::Exists, case_insensitive: false });
    }
    let op_tag = if *i + 1 < b.len() && b[*i + 1] == b'=' {
        let tag = b[*i];
        *i += 2;
        tag
    } else if *i < b.len() && b[*i] == b'=' {
        *i += 1;
        b'='
    } else {
        return None;
    };
    while *i < b.len() && b[*i].is_ascii_whitespace() { *i += 1; }
    let val = if *i < b.len() && (b[*i] == b'"' || b[*i] == b'\'') {
        let q = b[*i];
        *i += 1;
        let v0 = *i;
        while *i < b.len() && b[*i] != q { *i += 1; }
        let v = &s[v0..*i];
        if *i < b.len() { *i += 1; }
        v.to_owned()
    } else {
        let v0 = *i;
        while *i < b.len() && !b[*i].is_ascii_whitespace() && b[*i] != b']' { *i += 1; }
        s[v0..*i].to_owned()
    };
    while *i < b.len() && b[*i].is_ascii_whitespace() { *i += 1; }
    let mut ci = false;
    if *i < b.len() && (b[*i] == b'i' || b[*i] == b'I') {
        ci = true;
        *i += 1;
        while *i < b.len() && b[*i].is_ascii_whitespace() { *i += 1; }
    }
    if *i >= b.len() || b[*i] != b']' {
        return None;
    }
    *i += 1;
    let op = match op_tag {
        b'=' => AttrOp::Equals(val),
        b'~' => AttrOp::Includes(val),
        b'|' => AttrOp::DashMatch(val),
        b'^' => AttrOp::Prefix(val),
        b'$' => AttrOp::Suffix(val),
        b'*' => AttrOp::Substring(val),
        _ => return None,
    };
    Some(AttrSelector { name, op, case_insensitive: ci })
}

fn compound_matches(arena: &XmlArena, node_idx: usize, comp: &CompoundSelector) -> bool {
    if comp.unsupported {
        return false;
    }
    let Some(node) = arena.nodes.get(node_idx) else { return false };
    if comp.is_root && node.parent.is_some() {
        return false;
    }
    if let Some(ref tag) = comp.tag {
        if !node.tag.eq_ignore_ascii_case(tag) {
            return false;
        }
    }
    if let Some(ref id) = comp.id {
        if node.attr("id") != Some(id.as_str()) {
            return false;
        }
    }
    if !comp.classes.is_empty() {
        let Some(cls_attr) = node.attr("class") else { return false };
        for req in &comp.classes {
            if !cls_attr.split_ascii_whitespace().any(|w| w == req) {
                return false;
            }
        }
    }
    for attr in &comp.attrs {
        let Some(actual) = node.attr(&attr.name) else { return false };
        let eq = |a: &str, b: &str| if attr.case_insensitive { a.eq_ignore_ascii_case(b) } else { a == b };
        let ok = match &attr.op {
            AttrOp::Exists => true,
            AttrOp::Equals(v) => eq(actual, v),
            AttrOp::Includes(v) => !v.is_empty() && actual.split_ascii_whitespace().any(|w| eq(w, v)),
            AttrOp::DashMatch(v) => {
                eq(actual, v)
                    || (actual.len() > v.len()
                        && actual.is_char_boundary(v.len())
                        && eq(&actual[..v.len()], v)
                        && actual.as_bytes()[v.len()] == b'-')
            }
            AttrOp::Prefix(v) => {
                !v.is_empty()
                    && actual.len() >= v.len()
                    && actual.is_char_boundary(v.len())
                    && eq(&actual[..v.len()], v)
            }
            AttrOp::Suffix(v) => {
                !v.is_empty()
                    && actual.len() >= v.len()
                    && actual.is_char_boundary(actual.len() - v.len())
                    && eq(&actual[actual.len() - v.len()..], v)
            }
            AttrOp::Substring(v) => {
                if v.is_empty() {
                    false
                } else if attr.case_insensitive {
                    actual.to_ascii_lowercase().contains(&v.to_ascii_lowercase())
                } else {
                    actual.contains(v.as_str())
                }
            }
        };
        if !ok {
            return false;
        }
    }
    true
}

/// Matches a complex selector right-to-left against `node_idx` in `arena`.
pub fn selector_matches(arena: &XmlArena, node_idx: usize, sel: &ComplexSelector) -> bool {
    if sel.parts.is_empty() {
        return false;
    }
    match_part(arena, node_idx, &sel.parts, sel.parts.len() - 1, 0)
}

fn match_part(
    arena: &XmlArena,
    node_idx: usize,
    parts: &[(Option<Combinator>, CompoundSelector)],
    part_idx: usize,
    steps: usize,
) -> bool {
    if steps > 256 || !compound_matches(arena, node_idx, &parts[part_idx].1) {
        return false;
    }
    if part_idx == 0 {
        return true;
    }
    let Some(comb) = parts[part_idx].0 else { return false };
    let node = &arena.nodes[node_idx];
    match comb {
        Combinator::Child => node
            .parent
            .is_some_and(|p| match_part(arena, p, parts, part_idx - 1, steps + 1)),
        Combinator::Descendant => {
            let mut cur = node.parent;
            let mut hops = 0;
            while let Some(p) = cur {
                if hops > 256 {
                    break;
                }
                if match_part(arena, p, parts, part_idx - 1, steps + 1) {
                    return true;
                }
                cur = arena.nodes[p].parent;
                hops += 1;
            }
            false
        }
        Combinator::NextSibling => node
            .prev_sibling
            .is_some_and(|s| match_part(arena, s, parts, part_idx - 1, steps + 1)),
        Combinator::SubsequentSibling => {
            let mut cur = node.prev_sibling;
            let mut hops = 0;
            while let Some(s) = cur {
                if hops > 256 {
                    break;
                }
                if match_part(arena, s, parts, part_idx - 1, steps + 1) {
                    return true;
                }
                cur = arena.nodes[s].prev_sibling;
                hops += 1;
            }
            false
        }
    }
}

/// Resolves all cascaded presentation + stylesheet + inline properties for `node_idx`,
/// respecting `(id, class, tag)` specificity and `!important` precedence.
/// Also returns the cascaded CSS `transform` value (if set via stylesheet or inline `style`),
/// separate from the SVG `transform` presentation attribute.
pub fn collect_element_props(
    arena: &XmlArena,
    node_idx: usize,
    rules: &[CssRule],
) -> (SvgProps, Option<String>) {
    let Some(node) = arena.nodes.get(node_idx) else {
        return (SvgProps::default(), None);
    };

    // Lowest priority first: a later value of a property replaces an earlier one.
    let mut props: Vec<(&str, &str)> = Vec::with_capacity(node.attrs.len());

    // 1. Presentation attributes (lowest cascade priority)
    for (k, v) in &node.attrs {
        if k != "style" {
            props.push((k, v));
        }
    }

    // Collect matching stylesheet rules sorted by (specificity, source order)
    let mut matched: Vec<&CssRule> = rules
        .iter()
        .filter(|r| selector_matches(arena, node_idx, &r.selector))
        .collect();
    matched.sort_by_key(|r| (r.selector.specificity, r.order));

    let inline_decls = node.attr("style").map(parse_decls).unwrap_or_default();
    let mut css_transform: Option<String> = None;

    // 2. Normal stylesheet declarations
    for r in &matched {
        for d in &r.decls {
            if !d.important {
                if d.name == "transform" {
                    css_transform = Some(d.value.clone());
                }
                props.push((&d.name, &d.value));
            }
        }
    }
    // 3. Normal inline style declarations
    for d in &inline_decls {
        if !d.important {
            if d.name == "transform" {
                css_transform = Some(d.value.clone());
            }
            props.push((&d.name, &d.value));
        }
    }
    // 4. `!important` stylesheet declarations
    for r in &matched {
        for d in &r.decls {
            if d.important {
                if d.name == "transform" {
                    css_transform = Some(d.value.clone());
                }
                props.push((&d.name, &d.value));
            }
        }
    }
    // 5. `!important` inline style declarations (highest priority)
    for d in &inline_decls {
        if d.important {
            if d.name == "transform" {
                css_transform = Some(d.value.clone());
            }
            props.push((&d.name, &d.value));
        }
    }

    (SvgProps::from_cascade(props), css_transform)
}
