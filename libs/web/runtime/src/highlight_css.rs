#![forbid(unsafe_code)]
//! The styles of the highlight pseudo-elements (CSS Pseudo-Elements 4 §3), one path for
//! `getComputedStyle()` and for painting.
//!
//! A highlight inherits from the same highlight of the parent element, takes its fonts and custom
//! properties from its originating element, and its `currentcolor` is the colour of what it is
//! painted over. The style engine answers for `::selection` and its kin, but keeps no name of
//! `::highlight()`. So [`crate::view_transitions_css::parse_stylesheet`] spells
//! `p::highlight(a)` as a `p` with the mark `-ua-hl="a"`, carried by another pseudo-element, and
//! [`Marked`] is the originating element wearing the mark.
//!
//! Cost: O(depth) cascades for the first element a [`Cascade`] is asked for, one for each further
//! element below those it knows, and none for a page that shows no highlight.
use crate::cssom_js::{element_style, named_pseudo_style};
use crate::dom_adapter::DomElement;
use crate::js_host::WebHost;
use crate::view_transitions_css::{arguments_at, ident_at, quoted, trim, CARRIER, CARRIER_CSS};
use makepad_web_css::{
    serialize_computed_property, tokenize, ComputedStyle, ContainerScope, Direction, PartLevel, PropId, PseudoElement,
    PseudoState, SelectorElement, ShadowStyleCtx, StyleEngine, TargetRel, Token,
};
use makepad_web_dom::NodeId;
use makepad_web_types::Color;
use std::collections::HashMap;
use std::sync::Arc;

/// A highlight pseudo-element, the one painted first at the top of the list.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind { Named(Arc<str>), GrammarError, SpellingError, TargetText, SearchText, Selection }

impl Kind {
    pub(crate) fn of(pseudo: PseudoElement) -> Option<Kind> {
        Some(match pseudo {
            PseudoElement::GrammarError => Kind::GrammarError,
            PseudoElement::SpellingError => Kind::SpellingError,
            PseudoElement::TargetText => Kind::TargetText,
            PseudoElement::SearchText => Kind::SearchText,
            PseudoElement::Selection => Kind::Selection,
            _ => return None,
        })
    }

    /// `::highlight(<custom-ident>)`, as `getComputedStyle()` names one.
    fn named(text: &str) -> Option<Kind> {
        let tokens = tokenize(text.strip_prefix("::")?);
        let [Token::Function(function), args @ ..] = &tokens[..] else { return None };
        // A block still open at the end closes there.
        let args = args.strip_suffix(&[Token::RightParen]).unwrap_or(args);
        let [Token::Ident(name)] = trim(args) else { return None };
        function.eq_ignore_ascii_case("highlight").then(|| Kind::Named(name.as_str().into()))
    }

    /// The pseudo-element the engine matches, and the name it wears as a mark.
    fn matched(&self) -> (PseudoElement, Option<&str>) {
        match self {
            Kind::Named(name) => (CARRIER, Some(name)),
            Kind::GrammarError => (PseudoElement::GrammarError, None),
            Kind::SpellingError => (PseudoElement::SpellingError, None),
            Kind::TargetText => (PseudoElement::TargetText, None),
            Kind::SearchText => (PseudoElement::SearchText, None),
            Kind::Selection => (PseudoElement::Selection, None),
        }
    }
}

/// What every highlight takes from its parent's beside the inherited properties. A named one
/// keeps the fonts of its originating element whatever is declared, and nothing of its carrier's.
pub(crate) const UA_CSS: &str = "\
::selection,::target-text,::search-text,::spelling-error,::grammar-error,::highlight(*){background-color:inherit;text-decoration:inherit}\
::highlight(*){color:inherit;opacity:inherit;font:inherit!important;letter-spacing:inherit!important;word-spacing:inherit!important}";

const MARK: &str = "-ua-hl";

/// `::highlight()` at `i` of a selector, as a mark of its originating element, and where it ends.
/// `None` where another pseudo-element originates it: such a rule is valid and matches nothing.
pub(crate) fn selector_at(s: &str, i: usize) -> Option<(usize, String)> {
    let (name, end) = ident_at(s, i + 2);
    if !name.eq_ignore_ascii_case("highlight") { return None; }
    let (args, end) = arguments_at(s, end)?;
    let compound = s[..i].rfind(|c: char| c.is_ascii_whitespace() || matches!(c, ',' | '>' | '+' | '~')).map_or(0, |at| at + 1);
    if s[compound..i].contains("::") { return None; }
    // The parser refuses what the empty argument stands for: a highlight takes no state.
    if s.as_bytes().get(end).is_some_and(|c| !c.is_ascii_whitespace() && !matches!(c, b',' | b')' | b'/')) {
        return Some((end, "::highlight()".to_owned()));
    }
    let tokens = tokenize(args);
    // The universal highlight adds less to the specificity than a name.
    let marks = match trim(&tokens) {
        [Token::Delim('*')] => format!(":where([{MARK}])"),
        [Token::Ident(name)] => format!(":where([{MARK}=\"{}\"]):is(*,x)", quoted(name)),
        _ => return None,
    };
    Some((end, marks + CARRIER_CSS))
}

// ----- matching -----

/// An element wearing attributes it does not have. Its relatives wear none.
#[derive(Clone, Copy)]
pub(crate) struct Marked<'m, E> { el: E, marks: &'m [(&'m str, &'m str)] }

impl<'m, E: SelectorElement> Marked<'m, E> {
    pub(crate) fn new(el: E, marks: &'m [(&'m str, &'m str)]) -> Self { Self { el, marks } }
    fn plain(el: E) -> Self { Self { el, marks: &[] } }
    fn mark(&self, name: &str) -> Option<&str> { self.marks.iter().find(|m| m.0 == name).map(|m| m.1) }
}

impl<E: SelectorElement> SelectorElement for Marked<'_, E> {
    fn local_name(&self) -> &str { self.el.local_name() }
    fn id(&self) -> Option<&str> { self.el.id() }
    fn has_class(self, class: &str) -> bool { self.el.has_class(class) }
    fn attr(&self, name: &str) -> Option<&str> { self.mark(name).or_else(|| self.el.attr(name)) }
    fn attr_any_ns(&self, name: &str) -> Option<&str> { self.mark(name).or_else(|| self.el.attr_any_ns(name)) }
    fn each_attr_name(&self, mut f: impl FnMut(&str)) -> bool {
        for (name, _) in self.marks { f(name); }
        self.el.each_attr_name(f)
    }
    fn parent_element(self) -> Option<Self> { self.el.parent_element().map(Self::plain) }
    fn shadow_host_above(self) -> Option<Self> { self.el.shadow_host_above().map(Self::plain) }
    fn shadow_host_argument(self) -> Option<Self> { self.el.shadow_host_argument().map(Self::plain) }
    fn prev_element_sibling(self) -> Option<Self> { self.el.prev_element_sibling().map(Self::plain) }
    fn next_element_sibling(self) -> Option<Self> { self.el.next_element_sibling().map(Self::plain) }
    fn first_element_child(self) -> Option<Self> { self.el.first_element_child().map(Self::plain) }
    fn is_empty(self) -> bool { self.el.is_empty() }
    fn is_root(self) -> bool { self.el.is_root() }
    fn pseudo_state(self) -> PseudoState { self.el.pseudo_state() }
    fn has_custom_state(self, name: &str) -> bool { self.el.has_custom_state(name) }
    fn any_slotted(self, test: &mut dyn FnMut(Option<Self>) -> bool) -> bool { self.el.any_slotted(&mut |el| test(el.map(Self::plain))) }
    fn matches_shadow_host(&self) -> bool { self.el.matches_shadow_host() }
    fn namespace_uri(&self) -> Option<&str> { self.el.namespace_uri() }
    fn focus_within_hint(self) -> Option<bool> { self.el.focus_within_hint() }
    fn scroll_target_rel(&self) -> Option<TargetRel> { self.el.scroll_target_rel() }
    fn control_value(self) -> Option<String> { self.el.control_value() }
    fn is_indeterminate_checkbox(self) -> bool { self.el.is_indeterminate_checkbox() }
    fn is_target(&self) -> bool { self.el.is_target() }
    fn is_modal(self) -> bool { self.el.is_modal() }
    fn is_popover_open(self) -> bool { self.el.is_popover_open() }
    fn is_fullscreen(self) -> bool { self.el.is_fullscreen() }
    fn lang(&self) -> Option<&str> { self.el.lang() }
    fn document_language(&self) -> Option<&str> { self.el.document_language() }
    fn directionality(self) -> Option<Direction> { self.el.directionality() }
    fn nth_cache_keys(self) -> Option<(u64, u64, u64)> { self.el.nth_cache_keys() }
}

/// The style of `el::highlight(name)` under `above`, from its own tree and those `shadow` reaches.
pub(crate) fn named_style(engine: &StyleEngine, el: DomElement<'_>, name: &str, above: &ComputedStyle, vp: makepad_web_css::ViewportCtx,
    shadow: &ShadowStyleCtx<'_, DomElement<'_>>, containers: ContainerScope<'_>) -> Option<ComputedStyle> {
    let marks = [(MARK, name)];
    let parts: Vec<_> = shadow.parts.iter().map(|level| PartLevel {
        engine: level.engine, host: Marked::plain(level.host), names: level.names.clone(), slotted: level.slotted,
        own: level.own.as_ref().map(|(host, names)| (Marked::plain(*host), names.clone())),
    }).collect();
    engine.compute_pseudo_style_scoped_cq(Marked::new(el, &marks), CARRIER, above, vp, ShadowStyleCtx {
        parts: &parts,
        // The host is the element itself, as its own tree sees it.
        host_engine: shadow.host_engine.map(|(engine, el)| (engine, Marked::new(el, &marks))),
        slotted_engine: shadow.slotted_engine.map(|(engine, slot)| (engine, Marked::plain(slot))),
    }, containers)
}

// ----- cascade -----

/// Stand for what no declaration reached, in the style a highlight is cascaded under. No
/// computed value is any of these.
const UNSET_COLOR: &str = "-ua-unset";
const UNSET_BACKGROUND: Color = Color { r: 1, g: 2, b: 3, a: 0 };
const UNSET_OPACITY: f32 = 2.0;

/// The inherited properties of highlights that are kept as text.
const TEXT_PAINTS: [PropId; 6] = [PropId::WebkitTextFillColor, PropId::WebkitTextStrokeWidth, PropId::WebkitTextStrokeColor,
    PropId::Fill, PropId::Stroke, PropId::StrokeWidth];

/// One highlight of one element.
pub(crate) struct HighlightStyle {
    pub style: ComputedStyle,
    /// It has a colour of its own, not that of what it is painted over.
    pub colored: bool,
    /// An author set its colour or its background, so the user agent's do not apply (§3.5).
    pub paired: bool,
}

impl HighlightStyle {
    pub(crate) fn background(&self) -> Color { self.style.box_style.paint.background_color }

    /// The style script sees.
    fn computed(&self) -> ComputedStyle {
        let mut style = self.style.clone();
        if style.box_style.paint.background_color == UNSET_BACKGROUND { style.box_style.paint_mut().background_color = Color::TRANSPARENT; }
        if style.box_style.fx.opacity == UNSET_OPACITY { style.box_style.fx_mut().opacity = 1.0; }
        style
    }
}

fn color_css(style: &ComputedStyle) -> Option<&str> { style.inherited.ext.as_deref()?.color_css.as_deref() }

fn set_color(style: &mut ComputedStyle, color: Color, css: Option<String>) {
    let inherited = Arc::make_mut(&mut style.inherited);
    inherited.color = color;
    Arc::make_mut(inherited.ext.get_or_insert_with(Default::default)).color_css = css;
}

/// What a highlight of an element with style `element` is cascaded under: the element's fonts and
/// custom properties, and all that highlights inherit from `parent`.
fn above(element: &ComputedStyle, parent: Option<&ComputedStyle>, color: Color) -> ComputedStyle {
    let mut style = element.clone();
    style.box_style = parent.map(|p| p.box_style.clone()).unwrap_or_else(|| {
        let mut initial = makepad_web_css::BoxStyle::default();
        initial.paint_mut().background_color = UNSET_BACKGROUND;
        initial.fx_mut().opacity = UNSET_OPACITY;
        initial
    });
    set_color(&mut style, color, Some(UNSET_COLOR.to_owned()));
    let inherited = Arc::make_mut(&mut style.inherited);
    inherited.text_shadow = parent.map_or_else(Default::default, |p| p.inherited.text_shadow.clone());
    let from = parent.and_then(|p| p.inherited.ext.as_deref());
    let ext = Arc::make_mut(inherited.ext.get_or_insert_with(Default::default));
    ext.underline_offset = from.and_then(|e| e.underline_offset.clone());
    for id in TEXT_PAINTS { ext.set_extra(id, from.and_then(|e| e.extra(id)).map(str::to_owned)); }
    style
}

/// The highlight styles of the document in the page's place, each computed once for what it is
/// painted over.
pub(crate) struct Cascade<'h> { h: &'h WebHost, known: HashMap<(NodeId, Kind, Color), Arc<HighlightStyle>> }

impl<'h> Cascade<'h> {
    pub(crate) fn new(h: &'h WebHost) -> Self { Self { h, known: HashMap::new() } }

    /// The highlight `kind` of element `n` over text of colour `below`.
    pub(crate) fn style(&mut self, n: NodeId, kind: &Kind, below: Color) -> Arc<HighlightStyle> {
        let mut chain = Vec::new();
        let (mut at, mut parent) = (Some(n), None);
        while let Some(el) = at {
            parent = self.known.get(&(el, kind.clone(), below)).cloned();
            if parent.is_some() { break; }
            chain.push(el);
            at = crate::relayout_local::flat_parent_element(&self.h.page.dom, el);
        }
        for el in chain.into_iter().rev() {
            let style = Arc::new(self.cascade(el, kind, below, parent.as_deref()));
            self.known.insert((el, kind.clone(), below), Arc::clone(&style));
            parent = Some(style);
        }
        parent.expect("the walk starts at the element itself")
    }

    fn cascade(&self, n: NodeId, kind: &Kind, below: Color, parent: Option<&HighlightStyle>) -> HighlightStyle {
        let element = element_style(self.h, n).unwrap_or_default();
        let (which, name) = kind.matched();
        let inherited = parent.filter(|p| p.colored);
        let color = inherited.map_or(below, |p| p.style.inherited.color);
        let mut over = above(&element, parent.map(|p| &p.style), color);
        let own = named_pseudo_style(self.h, n, which, name, &over);
        let ruled = own.is_some();
        let mut style = own.unwrap_or_else(|| over.clone());
        let undeclared = color_css(&style) == Some(UNSET_COLOR);
        let colored = if undeclared { inherited.is_some() } else { !style.box_style.inherits_color };
        if !undeclared && !colored && color != below {
            // `currentcolor` is the colour below, not the parent highlight's.
            set_color(&mut over, below, Some(UNSET_COLOR.to_owned()));
            style = named_pseudo_style(self.h, n, which, name, &over).expect("the rules that matched before");
        }
        if undeclared || !colored {
            let css = match inherited.filter(|_| undeclared) {
                Some(parent) => color_css(&parent.style),
                None => color_css(&element).filter(|_| element.inherited.color == below),
            }.map(str::to_owned);
            let color = style.inherited.color;
            set_color(&mut style, color, css);
        }
        // A background that rolls back to the user agent's leaves no declaration of an author.
        if ruled && !style.box_style.paint.author_face { style.box_style.paint_mut().background_color = UNSET_BACKGROUND; }
        let paired = parent.is_some_and(|p| p.paired) || !undeclared || style.box_style.paint.background_color != UNSET_BACKGROUND;
        HighlightStyle { style, colored, paired }
    }
}

/// The style of `n`'s highlight `kind` as script reads it, for the document in the page's place.
pub(crate) fn computed_style(h: &WebHost, n: NodeId, kind: &Kind) -> Option<ComputedStyle> {
    let below = element_style(h, n)?.inherited.color;
    Some(Cascade::new(h).style(n, kind, below).computed())
}

/// Whether highlights take `key` (§3.5). What else a rule for one declares has no effect.
fn applies(key: &str) -> bool {
    matches!(key, "color" | "background-color" | "text-shadow" | "fill" | "stroke" | "stroke-width" | "opacity")
        || ["--", "text-decoration", "text-underline-", "-webkit-text-fill-", "-webkit-text-stroke", "animation", "transition"]
            .iter().any(|prefix| key.starts_with(prefix))
}

/// The codes of the named highlights `getComputedStyle()` was asked for, in order.
const NAMED_CODES: u64 = 1 << 24;

impl WebHost {
    /// The code of `::highlight(<name>)` for `getComputedStyle()`.
    pub(crate) fn highlight_code(&mut self, text: &str) -> Option<u64> {
        let kind = Kind::named(text)?;
        let asked = &mut self.sub.highlights.asked;
        let at = asked.iter().position(|k| *k == kind).unwrap_or_else(|| { asked.push(kind); asked.len() - 1 });
        Some(NAMED_CODES + at as u64)
    }

    /// The highlight a code of `getComputedStyle()` names.
    pub(crate) fn highlight_of_code(&self, code: u64) -> Option<Kind> {
        match code.checked_sub(NAMED_CODES) {
            Some(at) => self.sub.highlights.asked.get(at as usize).cloned(),
            None => Kind::of(crate::cssom_extra::pseudo_from_code(code)?),
        }
    }

    /// A computed value of the highlight `kind` of `n`, in the page or in a frame.
    pub(crate) fn highlight_value(&mut self, n: NodeId, kind: &Kind, key: &str) -> Option<String> {
        self.vt_in(self.owner_document(n), |h| {
            let element = element_style(h, n)?;
            let found = Cascade::new(h).style(n, kind, element.inherited.color);
            if key == "opacity" && found.style.box_style.fx.opacity == UNSET_OPACITY { return Some("auto".to_owned()); }
            let style = if applies(key) { found.computed() } else { ComputedStyle { box_style: Default::default(), ..element } };
            Some(serialize_computed_property(&style, None, None, h.viewport, key))
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view_transitions_css::rewrite_selector;
    use makepad_web_css::parse_selector_str;

    #[test]
    fn named_highlights_become_marks_of_their_originating_element() {
        for (selector, marks, weight) in [
            ("::highlight(a)", ":where([-ua-hl=\"a\"]):is(*,x)", (0, 0, 3)),
            ("p::highlight( * )", "p:where([-ua-hl])", (0, 0, 3)),
            (".c::highlight(\\*)", ".c:where([-ua-hl=\"*\"]):is(*,x)", (0, 1, 3)),
            (":is(a, b)::highlight(x)", ":is(a, b):where([-ua-hl=\"x\"]):is(*,x)", (0, 0, 4)),
        ] {
            let spelled = rewrite_selector(selector);
            assert_eq!(*spelled, format!("{marks}{CARRIER_CSS}"));
            let s = parse_selector_str(&spelled).expect(selector).selectors[0].specificity;
            assert_eq!((s.0, s.1, s.2), weight, "{selector}");
        }
        for bad in ["::highlight()", "::highlight(* a)", "::highlight(*.a)", "::highlight(a*)", "::highlight(**)", "::highlight(a):hover",
            "::highlight(a)::after", "::highlight(a).b", "::before::highlight(a)", ":not(::highlight(a))"] {
            assert!(parse_selector_str(&rewrite_selector(bad)).is_err(), "{bad}");
        }
        assert_eq!(*rewrite_selector("::part(p)::highlight(a)"), *"::part(p)::highlight(a)");
    }

    #[test]
    fn one_highlight_is_named_as_script_spells_it() {
        assert_eq!(Kind::named("::highlight(a)"), Some(Kind::Named("a".into())));
        assert_eq!(Kind::named("::highlight( \\* )"), Some(Kind::Named("*".into())));
        assert_eq!(Kind::named("::highlight(a"), Some(Kind::Named("a".into())));
        for bad in [":highlight(a)", "::highlight(*)", "::highlight(a))", "::highlight(a):", "::highlight", "::highlight(a)(b)", "::selection(a)"] {
            assert_eq!(Kind::named(bad), None, "{bad}");
        }
    }
}
