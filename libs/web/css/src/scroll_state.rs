#![forbid(unsafe_code)]
//! `scroll-state()` container queries (CSS Conditional 5 §6): the state a
//! `container-type: scroll-state` box is in, and the features that ask for it.
//! The runtime reads the state from layout and hands it to the style engine.

use crate::selector::SelectorElement;
use crate::tokenizer::Token;
use crate::writing_mode::{LogicalEdge, WritingSpace, BOTTOM, LEFT, RIGHT, TOP};

/// A set of physical edges, one bit per side index.
pub type EdgeBits = u8;

pub const EDGE_TOP: EdgeBits = 1 << TOP;
pub const EDGE_RIGHT: EdgeBits = 1 << RIGHT;
pub const EDGE_BOTTOM: EdgeBits = 1 << BOTTOM;
pub const EDGE_LEFT: EdgeBits = 1 << LEFT;
/// Snapped on the horizontal and the vertical axis.
pub const AXIS_X: u8 = 1;
pub const AXIS_Y: u8 = 2;

/// What a scroll-state container answers, in physical terms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollState {
    /// The edges a sticky box is held at.
    pub stuck: EdgeBits,
    /// The edges a scroll container can be scrolled towards.
    pub scrollable: EdgeBits,
    /// The edges the last scroll of a scroll container went towards.
    pub scrolled: EdgeBits,
    /// The axes a snap target is snapped on (`AXIS_X`, `AXIS_Y`).
    pub snapped: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrollName {
    Stuck,
    Snapped,
    Scrollable,
    Scrolled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollValue {
    /// The boolean context: any value but `none`.
    Any,
    None,
    Side(usize),
    Logical(LogicalEdge),
    X,
    Y,
    Block,
    Inline,
    Both,
}

/// One `<scroll-state-feature>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScrollFeature {
    name: ScrollName,
    value: ScrollValue,
}

impl ScrollFeature {
    /// `name` or `name: value`, `None` when this engine does not know it.
    pub(crate) fn parse(tokens: &[Token]) -> Option<Self> {
        let mut parts = tokens.iter().filter(|t| !matches!(t, Token::Whitespace));
        let Some(Token::Ident(name)) = parts.next() else { return None };
        let name = match name.to_ascii_lowercase().as_str() {
            "stuck" => ScrollName::Stuck,
            "snapped" => ScrollName::Snapped,
            "scrollable" => ScrollName::Scrollable,
            "scrolled" => ScrollName::Scrolled,
            _ => return None,
        };
        let value = match (parts.next(), parts.next(), parts.next()) {
            (None, ..) => ScrollValue::Any,
            (Some(Token::Colon), Some(Token::Ident(value)), None) => {
                Self::value(name, &value.to_ascii_lowercase())?
            }
            _ => return None,
        };
        Some(Self { name, value })
    }

    fn value(name: ScrollName, word: &str) -> Option<ScrollValue> {
        use ScrollValue::*;
        let value = match word {
            "none" => None,
            "x" => X,
            "y" => Y,
            "block" => Block,
            "inline" => Inline,
            "both" => Both,
            "top" => Side(TOP),
            "right" => Side(RIGHT),
            "bottom" => Side(BOTTOM),
            "left" => Side(LEFT),
            "block-start" => Logical(LogicalEdge::BlockStart),
            "block-end" => Logical(LogicalEdge::BlockEnd),
            "inline-start" => Logical(LogicalEdge::InlineStart),
            "inline-end" => Logical(LogicalEdge::InlineEnd),
            _ => return Option::None,
        };
        let allowed = match value {
            None => true,
            Both => name == ScrollName::Snapped,
            X | Y | Block | Inline => name != ScrollName::Stuck,
            Side(_) | Logical(_) => name != ScrollName::Snapped,
            Any => false,
        };
        allowed.then_some(value)
    }

    pub(crate) fn matches(self, state: ScrollState, space: WritingSpace) -> bool {
        use ScrollValue::*;
        let side = |edge| 1u8 << space.physical_side(edge);
        if self.name == ScrollName::Snapped {
            let (block, inline) = if space.inline_is_y() { (AXIS_X, AXIS_Y) } else { (AXIS_Y, AXIS_X) };
            let on = |axis: u8| state.snapped & axis != 0;
            return match self.value {
                Any => state.snapped != 0,
                None => state.snapped == 0,
                X => on(AXIS_X),
                Y => on(AXIS_Y),
                Block => on(block),
                Inline => on(inline),
                Both => on(AXIS_X) && on(AXIS_Y),
                Side(_) | Logical(_) => false,
            };
        }
        let edges = match self.name {
            ScrollName::Stuck => state.stuck,
            ScrollName::Scrollable => state.scrollable,
            ScrollName::Scrolled => state.scrolled,
            ScrollName::Snapped => 0,
        };
        let wanted = match self.value {
            Any => return edges != 0,
            None => return edges == 0,
            X => EDGE_LEFT | EDGE_RIGHT,
            Y => EDGE_TOP | EDGE_BOTTOM,
            Block => side(LogicalEdge::BlockStart) | side(LogicalEdge::BlockEnd),
            Inline => side(LogicalEdge::InlineStart) | side(LogicalEdge::InlineEnd),
            Side(s) => 1 << s,
            Logical(edge) => side(edge),
            Both => 0,
        };
        edges & wanted != 0
    }
}

/// The identity the runtime files a container's state under.
pub fn scroll_state_key<E: SelectorElement>(el: E) -> u64 {
    let key = crate::random_fn::element_key(el);
    // A shadow tree's elements are told apart by their host.
    let top = std::iter::successors(Some(el), |e| e.parent_element()).last();
    match top.and_then(|e| e.shadow_host_above()) {
        Some(host) => key.rotate_left(17) ^ crate::random_fn::element_key(host),
        None => key,
    }
}
