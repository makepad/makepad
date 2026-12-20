#![forbid(unsafe_code)]
//! The cascade of `::view-transition` and its parts (CSS View Transitions 1 §3, 2 §3).
//!
//! The style engine keeps no arguments of these pseudo-elements, so [`parse_stylesheet`] spells
//! their selectors as conditions on the originating element before it parses a sheet that names
//! them: `html::view-transition-old(a.b)` becomes an `html` with the marks `-ua-vt="old"`,
//! `-ua-vt-name="a"` and `-ua-vt-class~="b"`, carried by a pseudo-element of the same
//! specificity. [`Marked`] is the originating element wearing the marks of the part that is
//! being styled, which is how the one engine of its tree answers for every part. No element has
//! such a mark of its own, and CSSOM serializes a sheet's own text, never this spelling.
//!
//! `::highlight()` is respelled in the same pass ([`crate::highlight_css`]).
//!
//! Cost: two substring searches for each parsed sheet that names neither.
use crate::dom_adapter::DomElement;
use crate::highlight_css::Marked;
use makepad_web_css::{
    css_escape, tokenize, ComputedStyle, CustomProperties, PseudoElement, RuleOriginKind, StyleEngine, Stylesheet, Token, ViewportCtx,
};
use std::borrow::Cow;
use std::sync::Arc;

/// `::view-transition` and the pseudo-elements below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part { Root, Group, ImagePair, Old, New, GroupChildren }

impl Part {
    const ALL: [Part; 6] = [Part::Root, Part::Group, Part::ImagePair, Part::Old, Part::New, Part::GroupChildren];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Part::Root => "view-transition",
            Part::Group => "view-transition-group",
            Part::ImagePair => "view-transition-image-pair",
            Part::Old => "view-transition-old",
            Part::New => "view-transition-new",
            Part::GroupChildren => "view-transition-group-children",
        }
    }

    fn named(name: &str) -> Option<Part> { Self::ALL.into_iter().find(|p| p.name().eq_ignore_ascii_case(name)) }

    /// The pseudo-element as `effect.pseudoElement` and `event.pseudoElement` give it.
    pub(crate) fn selector(self, name: &str) -> String {
        if self == Part::Root { format!("::{}", self.name()) } else { format!("::{}({})", self.name(), css_escape(name)) }
    }
}

/// The custom states of the originating element behind `:active-view-transition` and
/// `:active-view-transition-type()`.
pub(crate) const ACTIVE_STATE: &str = "-ua-view-transition";
pub(crate) fn type_state(name: &str) -> String { format!("-ua-view-transition-type-{name}") }

/// The values the transition gives its pseudo-elements: custom properties of the parent style
/// that [`UA_CSS`] reads, so that an author declaration wins as over any user-agent one.
pub(crate) const VARS: [&str; 16] = [
    "--ua-vt-width", "--ua-vt-height", "--ua-vt-transform", "--ua-vt-writing-mode", "--ua-vt-direction",
    "--ua-vt-text-orientation", "--ua-vt-mix-blend-mode", "--ua-vt-backdrop-filter", "--ua-vt-color-scheme",
    "--ua-vt-animation", "--ua-vt-isolation", "--ua-vt-border-width", "--ua-vt-border-style", "--ua-vt-border-radius",
    "--ua-vt-corner-shape", "--ua-vt-overflow",
];

/// The user-agent rules (CSS View Transitions 1 §3.3). A value that is not set leaves its
/// property at the initial or inherited one. Only the rule for a scope is tried on every element
/// that is styled.
const UA_CSS: &str = "\
:root{view-transition-name:root}\
:where(:active-view-transition:not(:root)){view-transition-name:root;view-transition-group:contain}\
::view-transition,::view-transition-group(*),::view-transition-image-pair(*),::view-transition-old(*),\
::view-transition-new(*),::view-transition-group-children(*){display:block;position:absolute;color:inherit;text-decoration:none;cursor:inherit}\
::view-transition{inset:0}\
::view-transition-group(*){top:0;left:0;width:var(--ua-vt-width);height:var(--ua-vt-height);transform:var(--ua-vt-transform);\
writing-mode:var(--ua-vt-writing-mode);direction:var(--ua-vt-direction);text-orientation:var(--ua-vt-text-orientation);\
mix-blend-mode:var(--ua-vt-mix-blend-mode);backdrop-filter:var(--ua-vt-backdrop-filter);color-scheme:var(--ua-vt-color-scheme);\
animation-name:var(--ua-vt-animation);animation-duration:.25s;animation-fill-mode:both}\
::view-transition-image-pair(*){inset:0;isolation:var(--ua-vt-isolation)}\
::view-transition-group-children(*){inset:0;box-sizing:border-box;border-width:var(--ua-vt-border-width);border-style:var(--ua-vt-border-style);\
border-color:transparent;border-radius:var(--ua-vt-border-radius);corner-shape:var(--ua-vt-corner-shape);overflow:var(--ua-vt-overflow);animation-name:var(--ua-vt-animation)}\
::view-transition-old(*),::view-transition-new(*){inset-block-start:0;inline-size:100%;block-size:auto;animation-name:var(--ua-vt-animation)}\
::view-transition-image-pair(*),::view-transition-group-children(*),::view-transition-old(*),::view-transition-new(*){animation-duration:inherit;animation-fill-mode:inherit;\
animation-delay:inherit;animation-timing-function:inherit;animation-iteration-count:inherit;animation-direction:inherit;animation-play-state:inherit}\
@keyframes -ua-view-transition-fade-out{to{opacity:0}}\
@keyframes -ua-view-transition-fade-in{from{opacity:0}}\
@keyframes -ua-mix-blend-mode-plus-lighter{from{mix-blend-mode:plus-lighter}to{mix-blend-mode:plus-lighter}}";

/// Gives `engine`, of a document or a shadow tree, the user-agent rules.
pub(crate) fn add_ua_rules(engine: &mut StyleEngine) {
    static SHEET: std::sync::OnceLock<Stylesheet> = std::sync::OnceLock::new();
    engine.add_author_stylesheet_with_source(SHEET.get_or_init(|| parse_stylesheet(&[UA_CSS, crate::highlight_css::UA_CSS].concat())).clone(), RuleOriginKind::PresentationalHint);
}

/// The pseudo-element every part is matched as; `:where()` marks tell the parts apart.
pub(crate) const CARRIER: PseudoElement = PseudoElement::ColumnScrollMarker;
pub(crate) const CARRIER_CSS: &str = "::column::scroll-marker";

// ----- selectors -----

/// `makepad_web_css::parse_stylesheet` of a sheet that may style view transitions or name paint images or highlights.
pub(crate) fn parse_stylesheet(css: &str) -> Stylesheet { makepad_web_css::parse_stylesheet(&rewrite(&crate::paint_worklet_css::spell(css))) }

/// Past the comment, string or escape that starts at `i`.
pub(crate) fn skip(b: &[u8], i: usize) -> Option<usize> {
    match b[i] {
        b'\\' => Some((i + 2).min(b.len())),
        b'/' if b.get(i + 1) == Some(&b'*') => {
            Some(b[i + 2..].windows(2).position(|w| w == b"*/").map_or(b.len(), |n| i + n + 4))
        }
        q @ (b'"' | b'\'') => {
            let mut j = i + 1;
            while j < b.len() {
                match b[j] {
                    b'\\' => j += 1,
                    b'\n' => return Some(j),
                    c if c == q => return Some(j + 1),
                    _ => {}
                }
                j += 1;
            }
            Some(b.len())
        }
        _ => None,
    }
}

/// Whether `css` may hold a selector [`rewrite`] spells another way.
fn respelled(css: &str) -> bool { css.contains("view-transition") || css.contains("::highlight") }

/// Spells the view transition and highlight selectors of the style rules of `css` as conditions
/// on the originating element.
fn rewrite(css: &str) -> Cow<'_, str> {
    if !respelled(css) { return Cow::Borrowed(css); }
    let b = css.as_bytes();
    let (mut out, mut copied) = (String::new(), 0);
    let (mut start, mut i, mut depth) = (0, 0, 0usize);
    while i < b.len() {
        if let Some(next) = skip(b, i) { i = next; continue; }
        match b[i] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b';' | b'}' if depth == 0 => start = i + 1,
            b'{' => {
                if !is_at_rule(&css[start..i]) {
                    if let Cow::Owned(new) = rewrite_selector(&css[start..i]) {
                        out.push_str(&css[copied..start]);
                        out.push_str(&new);
                        copied = i;
                    }
                }
                (start, depth) = (i + 1, 0);
            }
            _ => {}
        }
        i += 1;
    }
    if copied == 0 { return Cow::Borrowed(css); }
    out.push_str(&css[copied..]);
    Cow::Owned(out)
}

fn is_at_rule(prelude: &str) -> bool {
    let mut rest = prelude.trim_start();
    while let Some(comment) = rest.strip_prefix("/*") {
        rest = comment.split_once("*/").map_or("", |(_, r)| r).trim_start();
    }
    rest.starts_with('@')
}

/// [`rewrite`] for a selector list on its own (`querySelector()`, `matches()`).
pub(crate) fn rewrite_selector(selector: &str) -> Cow<'_, str> {
    if !respelled(selector) { return Cow::Borrowed(selector); }
    let b = selector.as_bytes();
    let (mut out, mut copied, mut i, mut depth) = (String::new(), 0, 0, 0usize);
    while i < b.len() {
        if let Some(next) = skip(b, i) { i = next; continue; }
        match b[i] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b':' => {
                let element = b.get(i + 1) == Some(&b':');
                let found = if !element { state_at(selector, i + 1) } else if depth > 0 { None } else {
                    part_at(selector, i + 2).or_else(|| crate::highlight_css::selector_at(selector, i))
                };
                if let Some((end, text)) = found {
                    out.push_str(&selector[copied..i]);
                    out.push_str(&text);
                    (i, copied) = (end, end);
                    continue;
                }
                i += usize::from(element);
            }
            _ => {}
        }
        i += 1;
    }
    if copied == 0 { return Cow::Borrowed(selector); }
    out.push_str(&selector[copied..]);
    Cow::Owned(out)
}

/// The identifier at `i` and where it ends.
pub(crate) fn ident_at(s: &str, i: usize) -> (&str, usize) {
    let len = s.as_bytes()[i..].iter().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')).count();
    (&s[i..i + len], i + len)
}

/// The text between the parentheses that open at `i`, and where they end.
pub(crate) fn arguments_at(s: &str, i: usize) -> Option<(&str, usize)> {
    let b = s.as_bytes();
    if b.get(i) != Some(&b'(') { return None; }
    let (mut j, mut depth) = (i + 1, 0usize);
    while j < b.len() {
        if let Some(next) = skip(b, j) { j = next; continue; }
        match b[j] {
            b'(' => depth += 1,
            b')' if depth == 0 => return Some((&s[i + 1..j], j + 1)),
            b')' => depth -= 1,
            _ => {}
        }
        j += 1;
    }
    None
}

/// `:active-view-transition` or `:active-view-transition-type(<custom-ident>#)` whose name starts
/// at `i`, as the custom states behind it.
fn state_at(s: &str, i: usize) -> Option<(usize, String)> {
    let (name, end) = ident_at(s, i);
    if name.eq_ignore_ascii_case("active-view-transition") {
        return (s.as_bytes().get(end) != Some(&b'(')).then(|| (end, format!(":state({ACTIVE_STATE})")));
    }
    if !name.eq_ignore_ascii_case("active-view-transition-type") { return None; }
    let (args, end) = arguments_at(s, end)?;
    let tokens = tokenize(args);
    let types: Option<Vec<&str>> = tokens.split(|t| matches!(t, Token::Comma)).map(|t| match trim(t) {
        [Token::Ident(name)] => Some(name.as_str()),
        _ => None,
    }).collect();
    // A transition can have a reserved type, but no selector finds it.
    let reserved = |name: &str| name.eq_ignore_ascii_case("none") || name.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("-ua-"));
    let states: Vec<String> = types?.into_iter().filter(|name| !reserved(name)).map(|name| format!(":state({})", css_escape(&type_state(name)))).collect();
    Some((end, if states.is_empty() { ":not(*)".to_owned() } else { format!(":is({})", states.join(",")) }))
}

/// The argument of a named part: `[ '*' | <custom-ident> ]? [ '.' <custom-ident> ]*`.
struct NameAndClasses { name: Option<String>, classes: Vec<String> }

pub(crate) fn trim(mut t: &[Token]) -> &[Token] {
    while let [Token::Whitespace, rest @ ..] | [rest @ .., Token::Whitespace] = t { t = rest; }
    t
}

fn custom_ident(name: &str) -> Option<String> {
    let reserved = ["initial", "inherit", "unset", "revert", "revert-layer", "default"];
    (!reserved.iter().any(|w| name.eq_ignore_ascii_case(w))).then(|| name.to_owned())
}

fn name_and_classes(args: &str) -> Option<NameAndClasses> {
    let tokens = tokenize(args);
    let t = trim(&tokens);
    let (name, rest) = match t {
        [Token::Delim('*'), rest @ ..] => (None, rest),
        [Token::Ident(name), rest @ ..] => (Some(custom_ident(name)?), rest),
        [Token::Delim('.'), ..] => (None, t),
        _ => return None,
    };
    let classes: Option<Vec<String>> = rest.chunks(2).map(|c| match c {
        [Token::Delim('.'), Token::Ident(class)] => custom_ident(class),
        _ => None,
    }).collect();
    Some(NameAndClasses { name, classes: classes? })
}

/// The text of `value` inside a double-quoted CSS string.
pub(crate) fn quoted(value: &str) -> String {
    value.chars().fold(String::new(), |mut s, c| {
        if matches!(c, '"' | '\\') { s.push('\\'); }
        if c.is_control() { s.push_str(&format!("\\{:x} ", c as u32)); } else { s.push(c); }
        s
    })
}

/// A part whose name starts at `i`, as marks of its originating element. Anything after it
/// that a part does not take leaves the selector as it is, for the parser to refuse.
fn part_at(s: &str, i: usize) -> Option<(usize, String)> {
    let (name, mut end) = ident_at(s, i);
    let part = Part::named(name)?;
    let mut text = format!(":where([-ua-vt=\"{}\"]", part.name());
    // A part named by `*` alone adds nothing to the specificity.
    let mut typed = part == Part::Root;
    let mut only = false;
    if part != Part::Root {
        let (args, after) = arguments_at(s, end)?;
        let wanted = name_and_classes(args)?;
        end = after;
        typed = wanted.name.is_some() || !wanted.classes.is_empty();
        if let Some(name) = &wanted.name { text += &format!("[-ua-vt-name=\"{}\"]", quoted(name)); }
        for class in &wanted.classes { text += &format!("[-ua-vt-class~=\"{}\"]", quoted(class)); }
        if s.as_bytes().get(end) == Some(&b':') {
            let (class, after) = ident_at(s, end + 1);
            only = class.eq_ignore_ascii_case("only-child");
            if only { end = after; }
        }
    }
    if s.as_bytes().get(end).is_some_and(|c| !c.is_ascii_whitespace() && !matches!(c, b',' | b')' | b'/')) { return None; }
    text.push(')');
    if typed { text += ":is(*,x)"; }
    if only { text += "[-ua-vt-only]"; }
    Some((end, text + CARRIER_CSS))
}

/// `::view-transition` or `::view-transition-*(<custom-ident>)`, as `getComputedStyle()` and
/// `pseudoElement` name one pseudo-element.
pub(crate) fn parse_pseudo(text: &str) -> Option<(Part, String)> {
    let name = text.strip_prefix("::")?;
    let tokens = tokenize(name);
    match &tokens[..] {
        [Token::Ident(name)] if Part::named(name) == Some(Part::Root) => Some((Part::Root, String::new())),
        // A block still open at the end closes there.
        [Token::Function(name), args @ ..] => {
            let args = args.strip_suffix(&[Token::RightParen]).unwrap_or(args);
            let part = Part::named(name).filter(|&p| p != Part::Root)?;
            let [Token::Ident(name)] = trim(args) else { return None };
            Some((part, custom_ident(name)?))
        }
        _ => None,
    }
}

// ----- matching -----

/// What tells one part from the others.
pub(crate) struct Mark { pub part: Part, pub name: String, pub classes: String, pub only: bool }

impl Mark {
    fn attrs(&self) -> Vec<(&str, &str)> {
        let mut marks = vec![("-ua-vt", self.part.name())];
        if self.part != Part::Root { marks.extend([("-ua-vt-name", self.name.as_str()), ("-ua-vt-class", self.classes.as_str())]); }
        if self.only { marks.push(("-ua-vt-only", "")); }
        marks
    }
}

/// The base style of one part of `origin`'s transition under `parent`; `vars` are its values of
/// [`VARS`].
pub(crate) fn part_style(
    engine: &StyleEngine, origin: DomElement<'_>, mark: &Mark, parent: &ComputedStyle, vars: &[(&'static str, String)], vp: ViewportCtx,
) -> ComputedStyle {
    let given = |name: &str| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| Arc::new(tokenize(v)));
    let mut above = parent.clone();
    above.custom_properties = CustomProperties::from_parent(Arc::clone(&parent.custom_properties),
        VARS.iter().map(|&n| (Arc::from(n), given(n))).collect());
    let marks = mark.attrs();
    let mut style = engine.compute_pseudo_style(Marked::new(origin, &marks), CARRIER, &above, vp)
        .unwrap_or_else(|| ComputedStyle { inherited: Arc::clone(&parent.inherited), box_style: Default::default(), custom_properties: Arc::clone(&above.custom_properties) });
    style.custom_properties = if Arc::ptr_eq(&style.custom_properties, &above.custom_properties) {
        Arc::clone(&parent.custom_properties)
    } else {
        CustomProperties::from_parent(style.custom_properties, VARS.iter().map(|&n| (Arc::from(n), None)).collect())
    };
    style
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::parse_selector_str;

    #[test]
    fn selectors_of_parts_become_marks_of_their_originating_element() {
        for (selector, marks, weight) in [
            ("::view-transition", ":where([-ua-vt=\"view-transition\"]):is(*,x)", (0, 0, 3)),
            ("html::view-transition-group(*)", "html:where([-ua-vt=\"view-transition-group\"])", (0, 0, 3)),
            ("::view-transition-old( a\\.b )", ":where([-ua-vt=\"view-transition-old\"][-ua-vt-name=\"a.b\"]):is(*,x)", (0, 0, 3)),
            (":root::view-transition-new(*.x.y):only-child",
                ":root:where([-ua-vt=\"view-transition-new\"][-ua-vt-class~=\"x\"][-ua-vt-class~=\"y\"]):is(*,x)[-ua-vt-only]", (0, 2, 3)),
        ] {
            let spelled = rewrite_selector(selector);
            assert_eq!(*spelled, format!("{marks}{CARRIER_CSS}"));
            let parsed = parse_selector_str(&spelled).expect(selector);
            let s = parsed.selectors[0].specificity;
            assert_eq!((s.0, s.1, s.2), weight, "{selector}");
        }
        // What the parser refuses stays as it is.
        for bad in ["::view-transition(a)", "::view-transition-old()", "::view-transition-old(a b)", "::view-transition-old(a):hover",
            "::view-transition-old(default)", ":not(::view-transition)", "::view-transition-group(*).a"] {
            assert_eq!(*rewrite_selector(bad), *bad);
        }
        assert_eq!(*rewrite_selector(":root:active-view-transition div"), *":root:state(-ua-view-transition) div");
        assert_eq!(*rewrite_selector(":not(:active-view-transition-type(a, b))"),
            *":not(:is(:state(-ua-view-transition-type-a),:state(-ua-view-transition-type-b)))");
        assert_eq!(*rewrite_selector(":root:active-view-transition-type(none, -ua-x)"), *":root:not(*)");
    }

    #[test]
    fn only_the_preludes_of_style_rules_are_rewritten() {
        let css = "a{content:'::view-transition{'}/* ::view-transition{ */@view-transition{navigation:auto}\
            @supports selector(::view-transition){::view-transition{color:red}}b{&::view-transition-old(x),i{c:d}}";
        let new = rewrite(css);
        assert!(new.starts_with("a{content:'::view-transition{'}/* ::view-transition{ */@view-transition{navigation:auto}@supports selector(::view-transition){:where("));
        assert!(new.ends_with("b{&:where([-ua-vt=\"view-transition-old\"][-ua-vt-name=\"x\"]):is(*,x)::column::scroll-marker,i{c:d}}"));
        assert!(matches!(rewrite(".view-transition{color:red}"), Cow::Borrowed(_)));
    }

    #[test]
    fn one_pseudo_element_is_named_without_wildcards_or_classes() {
        assert_eq!(parse_pseudo("::view-transition"), Some((Part::Root, String::new())));
        assert_eq!(parse_pseudo("::view-transition-group(a)"), Some((Part::Group, "a".into())));
        assert_eq!(parse_pseudo("::view-transition-group(a"), Some((Part::Group, "a".into())));
        for bad in ["view-transition", "::view-transition()", "::view-transition-old(*)", "::view-transition-old(a.b)", "::view-transition-new"] {
            assert_eq!(parse_pseudo(bad), None, "{bad}");
        }
        assert_eq!(Part::Old.selector("a.b"), "::view-transition-old(a\\.b)");
    }
}
