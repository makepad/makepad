#![forbid(unsafe_code)]

//! CSS Overflow 5 carousels: `scroll-marker-group` and `scroll-target-group`
//! with their typed accessors, the `::scroll-button()` argument grammar and
//! its logical-to-physical mapping, and the state that pseudo-classes written
//! after a pseudo-element (`::scroll-marker:target-current`,
//! `::scroll-button(up):disabled`, `::before:hover`) match against.

use crate::props_ext::{same, words, Comps, Val};
use crate::prop_id::PropId;
use crate::selector::{ComplexSelector, PseudoClass, PseudoElement, SelectorList, SimpleSelector};
use crate::style::{BoxStyle, Direction, InheritedStyle};
use crate::tokenizer::Token;
use crate::values::LengthCtx;
use crate::writing_mode::WritingMode;

/// The state of one generated pseudo-element that the pseudo-classes after
/// it in a selector test. The default (every flag false) is a pseudo-element
/// nobody hovers, focuses or targets: `::before:hover` does not match it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PseudoElemState {
    pub search_current: bool,
    pub target_current: bool,
    pub target_before: bool,
    pub target_after: bool,
    pub disabled: bool,
    pub hover: bool,
    pub active: bool,
    pub focus: bool,
    pub focus_within: bool,
}

/// Where `scroll-marker-group` puts the marker group box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrollMarkerGroupPos {
    #[default]
    None,
    Before,
    After,
}

/// How the scroll markers of a group behave (`tabs` or `links`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrollMarkerGroupMode {
    #[default]
    Tabs,
    Links,
}

/// `scroll-marker-group: none | [ before | after ] [ links | tabs ]?`. The
/// computed value names the mode, `links` when omitted.
pub(crate) fn scroll_marker_group(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let ws = words(c)?;
    match ws.as_slice() {
        [w] if w == "none" => same("none".to_owned()),
        [pos] if matches!(pos.as_str(), "before" | "after") => Some(Val { spec: pos.clone(), comp: format!("{pos} links") }),
        [pos, mode] if matches!(pos.as_str(), "before" | "after") && matches!(mode.as_str(), "links" | "tabs") => {
            same(format!("{pos} {mode}"))
        }
        _ => None,
    }
}

impl BoxStyle {
    /// `scroll-marker-group` as `(position, mode)`; `(None, Tabs)` for `none`.
    pub fn scroll_marker_group(&self) -> (ScrollMarkerGroupPos, ScrollMarkerGroupMode) {
        let Some(v) = self.ext.as_ref().and_then(|e| e.extra(PropId::ScrollMarkerGroup)) else {
            return Default::default();
        };
        let mut words = v.split(' ');
        let pos = match words.next() {
            Some("before") => ScrollMarkerGroupPos::Before,
            Some("after") => ScrollMarkerGroupPos::After,
            _ => return Default::default(),
        };
        let mode = if words.next() == Some("tabs") { ScrollMarkerGroupMode::Tabs } else { ScrollMarkerGroupMode::Links };
        (pos, mode)
    }

    /// True for `scroll-target-group: auto`.
    pub fn scroll_target_group(&self) -> bool {
        self.ext.as_ref().and_then(|e| e.extra(PropId::ScrollTargetGroup)) == Some("auto")
    }
}

/// `::scroll-button( * | <scroll-button-direction> )`: exactly one keyword
/// argument, case-insensitive, whitespace around it ignored.
pub(crate) fn scroll_button_named(args: &[Token]) -> Option<PseudoElement> {
    use PseudoElement as P;
    let [arg] = crate::shorthand::trim(args) else { return None };
    Some(match arg {
        Token::Delim('*') => P::ScrollButtonAny,
        Token::Ident(w) => match w.to_ascii_lowercase().as_str() {
            "up" => P::ScrollButtonUp,
            "down" => P::ScrollButtonDown,
            "left" => P::ScrollButtonLeft,
            "right" => P::ScrollButtonRight,
            "block-start" => P::ScrollButtonBlockStart,
            "block-end" => P::ScrollButtonBlockEnd,
            "inline-start" => P::ScrollButtonInlineStart,
            "inline-end" => P::ScrollButtonInlineEnd,
            _ => return None,
        },
        _ => None?,
    })
}

/// A physical edge of a scroll container: top, right, bottom, left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicalEdge {
    Top,
    Right,
    Bottom,
    Left,
}

impl PseudoElement {
    /// True for every `::scroll-button()` form, `*` included.
    pub fn is_scroll_button(self) -> bool {
        use PseudoElement as P;
        matches!(self, P::ScrollButtonAny | P::ScrollButtonUp | P::ScrollButtonDown | P::ScrollButtonLeft
            | P::ScrollButtonRight | P::ScrollButtonBlockStart | P::ScrollButtonBlockEnd
            | P::ScrollButtonInlineStart | P::ScrollButtonInlineEnd)
    }

    /// The edge a directional `::scroll-button()` scrolls toward, its logical
    /// directions mapped through the scroll container's writing mode and
    /// direction (CSS Overflow 5 §4.1). `None` for `*` and other pseudos.
    pub fn scroll_button_edge(self, mode: WritingMode, dir: Direction) -> Option<PhysicalEdge> {
        use PseudoElement as P;
        use PhysicalEdge as E;
        let vertical = mode.is_vertical();
        let inline_rev = mode.is_inline_reversed(dir);
        let (inline_start, inline_end) = match (vertical, inline_rev) {
            (false, false) => (E::Left, E::Right),
            (false, true) => (E::Right, E::Left),
            (true, false) => (E::Top, E::Bottom),
            (true, true) => (E::Bottom, E::Top),
        };
        let (block_start, block_end) = match (vertical, mode.is_block_rtl()) {
            (false, _) => (E::Top, E::Bottom),
            (true, true) => (E::Right, E::Left),
            (true, false) => (E::Left, E::Right),
        };
        Some(match self {
            P::ScrollButtonUp => E::Top,
            P::ScrollButtonDown => E::Bottom,
            P::ScrollButtonLeft => E::Left,
            P::ScrollButtonRight => E::Right,
            P::ScrollButtonInlineStart => inline_start,
            P::ScrollButtonInlineEnd => inline_end,
            P::ScrollButtonBlockStart => block_start,
            P::ScrollButtonBlockEnd => block_end,
            _ => return None,
        })
    }

    /// The `::scroll-button()` pseudo-elements whose rules cascade into this
    /// one for an originating element styled `origin`: `*` and every form
    /// naming the same physical button. Empty for other pseudos.
    pub fn scroll_button_aliases(self, origin: &InheritedStyle) -> Vec<PseudoElement> {
        if !self.is_scroll_button() {
            return Vec::new();
        }
        let (mode, dir) = (origin.writing_mode(), origin.direction);
        let edge = self.scroll_button_edge(mode, dir);
        SCROLL_BUTTONS.iter().copied()
            .filter(|p| *p != self && (*p == PseudoElement::ScrollButtonAny || (edge.is_some() && p.scroll_button_edge(mode, dir) == edge)))
            .collect()
    }
}

/// The `PseudoElement::mask` bits of the rules that cascade into `pe` besides
/// its own: `::scroll-button(*)` for any directional scroll button, plus the
/// `aliases` bits computed from the originating style (`u64::MAX`: every
/// scroll button). 0 for other pseudo-elements.
pub(crate) fn alias_mask(pe: PseudoElement, aliases: u64) -> u64 {
    if !pe.is_scroll_button() {
        return 0;
    }
    let every = SCROLL_BUTTONS.iter().fold(0, |m, p| m | p.mask());
    (PseudoElement::ScrollButtonAny.mask() | (aliases & every)) & !pe.mask()
}

const SCROLL_BUTTONS: [PseudoElement; 9] = [
    PseudoElement::ScrollButtonAny, PseudoElement::ScrollButtonUp, PseudoElement::ScrollButtonDown,
    PseudoElement::ScrollButtonLeft, PseudoElement::ScrollButtonRight, PseudoElement::ScrollButtonBlockStart,
    PseudoElement::ScrollButtonBlockEnd, PseudoElement::ScrollButtonInlineStart, PseudoElement::ScrollButtonInlineEnd,
];

/// May `pc` follow pseudo-element `pe` (Selectors 4 §3.6.3, CSS Overflow 5
/// §4)? User-action pseudo-classes follow any pseudo-element; `:disabled` /
/// `:enabled` a scroll button; `:target-*` a scroll marker; `:not()`, `:is()`
/// and `:where()` whatever their arguments may.
pub(crate) fn post_pseudo_allowed(pe: PseudoElement, pc: &PseudoClass) -> bool {
    use PseudoClass as C;
    if matches!(pe, PseudoElement::ViewTransition | PseudoElement::ViewTransitionPart) {
        return pe == PseudoElement::ViewTransitionPart && matches!(pc, C::OnlyChild);
    }
    match pc {
        C::Hover | C::Active | C::Focus | C::FocusVisible | C::FocusWithin => true,
        C::Disabled | C::Enabled => pe.is_scroll_button(),
        C::TargetCurrent | C::TargetBefore | C::TargetAfter => {
            matches!(pe, PseudoElement::ScrollMarker | PseudoElement::ColumnScrollMarker)
        }
        C::Not(l) | C::Is(l) | C::Where(l) => !l.selectors.is_empty() && l.selectors.iter().all(|s| {
            s.pseudo_element.is_none() && s.slotted.is_none() && s.part.is_none() && s.compounds.len() == 1
                && s.compounds[0].simples.iter().all(|x| matches!(x, SimpleSelector::Pseudo(p) if post_pseudo_allowed(pe, p)))
        }),
        _ => false,
    }
}

fn state_matches(pc: &PseudoClass, st: PseudoElemState) -> bool {
    use PseudoClass as C;
    let list = |l: &SelectorList| l.selectors.iter().any(|s| {
        s.compounds.iter().all(|c| c.simples.iter().all(|x| match x {
            SimpleSelector::Pseudo(p) | SimpleSelector::PostPseudo(p) => state_matches(p, st),
            _ => false,
        }))
    });
    match pc {
        C::Hover => st.hover,
        C::Active => st.active,
        C::Focus | C::FocusVisible => st.focus,
        C::FocusWithin => st.focus_within || st.focus,
        C::Disabled => st.disabled,
        C::Enabled => !st.disabled,
        C::SearchCurrent(current) => st.search_current == *current,
        C::TargetCurrent => st.target_current,
        C::TargetBefore => st.target_before,
        C::TargetAfter => st.target_after,
        C::Not(l) => !list(l),
        C::Is(l) | C::Where(l) => list(l),
        _ => false,
    }
}

impl ComplexSelector {
    /// The pseudo-classes written after this selector's pseudo-element.
    pub fn post_pseudo_classes(&self) -> impl Iterator<Item = &PseudoClass> {
        self.compounds.first().into_iter().flat_map(|c| c.simples.iter()).filter_map(|s| match s {
            SimpleSelector::PostPseudo(p) => Some(p),
            _ => None,
        })
    }

    /// True when every pseudo-class after the pseudo-element holds in `state`.
    pub fn matches_post_pseudo_state(&self, state: PseudoElemState) -> bool {
        self.matches_pseudo(state, "")
    }

    pub(crate) fn matches_pseudo(&self, state: PseudoElemState, highlight: &str) -> bool {
        self.post_pseudo_classes().all(|p| match p {
            PseudoClass::HighlightName(name) => name == highlight,
            _ => state_matches(p, state),
        })
    }

    /// True when the selector has pseudo-classes after its pseudo-element.
    pub(crate) fn has_post_pseudo(&self) -> bool {
        self.post_pseudo_classes().next().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_selector_str;
    use crate::selector::Specificity;

    #[test]
    fn carousel_pseudo_elements_and_post_pseudo_classes_specificity() {
        let sel = |s: &str| parse_selector_str(s).map(|l| l.selectors[0].clone());
        let spec = |s: &str| sel(s).unwrap_or_else(|_| panic!("{s} must parse")).specificity;
        for (s, pe) in [
            ("::scroll-marker-group", PseudoElement::ScrollMarkerGroup),
            ("::scroll-marker", PseudoElement::ScrollMarker),
            ("::scroll-button(*)", PseudoElement::ScrollButtonAny),
            ("::scroll-button( UP )", PseudoElement::ScrollButtonUp),
            ("::scroll-button(inline-end)", PseudoElement::ScrollButtonInlineEnd),
            ("::column", PseudoElement::Column),
            ("::column::scroll-marker", PseudoElement::ColumnScrollMarker),
            (":root::view-transition", PseudoElement::ViewTransition),
            ("::view-transition-group(*)", PseudoElement::ViewTransitionPart),
            ("::view-transition-old(\\*.a.b):only-child", PseudoElement::ViewTransitionPart),
            ("div ::view-transition-new(.a)", PseudoElement::ViewTransitionPart),
        ] {
            assert_eq!(sel(s).map(|c| c.pseudo_element), Ok(Some(pe)), "{s}");
        }
        for bad in ["::scroll-button", "::scroll-button()", "::scroll-button('up')", "::scroll-button(up, down)",
            "::scroll-button(north)", "::scroll-button(5051)", "::scroll-marker:checked", "::before:disabled",
            "::scroll-button(up):target-current", "::column::before", "::scroll-marker::column",
            "::view-transition(*)", "::view-transition:only-child", "::view-transition-group", "::view-transition-group()",
            "::view-transition-old(default)", "::view-transition-new(a b)", "::view-transition-new(*. a)",
            "::view-transition-new(*.*)", "::view-transition-group(x):hover", "::view-transition-group(x).a"] {
            assert!(sel(bad).is_err(), "{bad} must be invalid");
        }
        assert_eq!(spec("::scroll-marker:target-current"), Specificity(0, 1, 1));
        assert_eq!(spec("div::scroll-button(inline-end):disabled"), Specificity(0, 1, 2));
        assert_eq!(spec("::column::scroll-marker:focus"), Specificity(0, 1, 2), "two chained pseudo-elements count twice");
        assert_eq!(spec("::scroll-marker:not(:target-current)"), Specificity(0, 1, 1));
        let s = sel("#a::scroll-marker:target-current").unwrap();
        assert_eq!(s.post_pseudo_classes().collect::<Vec<_>>(), [&PseudoClass::TargetCurrent]);
        assert!(!s.matches_post_pseudo_state(PseudoElemState::default()));
        assert!(s.matches_post_pseudo_state(PseudoElemState { target_current: true, ..Default::default() }));
        let not = sel("::scroll-marker:not(:target-current)").unwrap();
        assert!(not.matches_post_pseudo_state(PseudoElemState::default()));
        assert!(!not.matches_post_pseudo_state(PseudoElemState { target_current: true, ..Default::default() }));
        for (selector, current) in [("::search-text:current", true), ("::search-text:not(:current)", false)] {
            let search = sel(selector).unwrap();
            assert_eq!(spec(selector), Specificity(0, 1, 1));
            for search_current in [true, false] {
                assert_eq!(search.matches_post_pseudo_state(PseudoElemState { search_current, ..Default::default() }),
                    current == search_current);
            }
        }
        let hover = sel("p::before:hover").unwrap();
        assert!(!hover.matches_post_pseudo_state(PseudoElemState::default()), "::before:hover needs hover state");
        assert!(sel("p::before").unwrap().matches_post_pseudo_state(PseudoElemState::default()));
        let en = sel("::scroll-button(up):enabled").unwrap();
        assert!(en.matches_post_pseudo_state(PseudoElemState::default()));
        assert!(!en.matches_post_pseudo_state(PseudoElemState { disabled: true, ..Default::default() }));
    }

    #[test]
    fn scroll_button_logical_directions_map_through_writing_mode() {
        use PseudoElement as P;
        let ltr = WritingMode::HorizontalTb;
        assert_eq!(P::ScrollButtonInlineStart.scroll_button_edge(ltr, Direction::Ltr), Some(PhysicalEdge::Left));
        assert_eq!(P::ScrollButtonInlineStart.scroll_button_edge(ltr, Direction::Rtl), Some(PhysicalEdge::Right));
        assert_eq!(P::ScrollButtonInlineStart.scroll_button_edge(WritingMode::VerticalRl, Direction::Ltr), Some(PhysicalEdge::Top));
        assert_eq!(P::ScrollButtonBlockStart.scroll_button_edge(WritingMode::VerticalRl, Direction::Ltr), Some(PhysicalEdge::Right));
        assert_eq!(P::ScrollButtonBlockStart.scroll_button_edge(WritingMode::VerticalLr, Direction::Ltr), Some(PhysicalEdge::Left));
        let origin = InheritedStyle::default();
        let aliases = P::ScrollButtonLeft.scroll_button_aliases(&origin);
        assert!(aliases.contains(&P::ScrollButtonAny) && aliases.contains(&P::ScrollButtonInlineStart));
        assert!(!aliases.contains(&P::ScrollButtonUp) && !aliases.contains(&P::ScrollButtonLeft));
        assert!(P::Before.scroll_button_aliases(&origin).is_empty());
    }
}
