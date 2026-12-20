#![forbid(unsafe_code)]
//! What an absolutely positioned box's style keeps for layout: the values
//! holding `anchor()` / `anchor-size()`, which only layout can resolve, and the
//! styles its named `position-try-fallbacks` options give (CSS Anchor
//! Positioning 1 §4–§5).

use crate::prop_id::PropId;
use crate::shorthand::trim;
use crate::style::ComputedStyle;
use crate::tokenizer::{block_end, serialize, Token};
use crate::values::{comp_ident, parse_length_percentage, split_commas, components, unit_extras, LengthCtx, LengthPercentage,
    UnitExtras, UnitExtrasGuard};
use std::sync::Arc;

/// One `@position-try` rule.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PositionTryRule {
    pub(crate) name: String,
    pub(crate) declarations: Vec<crate::parser::Declaration>,
}

/// The declaring tree's shadow hosts, innermost first. These identify a tree
/// even if two shadow roots share the very same stylesheet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnchorTree(Option<Arc<[u64]>>);

impl AnchorTree {
    pub(crate) fn for_declaration<E: crate::SelectorElement>(el: E, context: usize, shadow: &crate::ShadowStyleCtx<'_, E>) -> Self {
        let host_of = |mut root: E| {
            while let Some(parent) = root.parent_element() { root = parent; }
            root.shadow_host_above().and_then(|host| host.shadow_host_argument())
        };
        let host = match context {
            2 => Some(el),
            3 => shadow.slotted_engine.and_then(|(_, slot)| host_of(slot)),
            k if k >= crate::cascade_match::PART_CONTEXT => host_of(shadow.parts[k - crate::cascade_match::PART_CONTEXT].host),
            _ => host_of(el),
        };
        let hosts = std::iter::successors(host, |&h| host_of(h)).filter_map(|h| h.nth_cache_keys().map(|(key, ..)| key));
        Self(host.map(|_| hosts.collect()))
    }

    /// CSS Shadow §4.2: a query can see loosely matched names declared in
    /// its own tree or an enclosing tree. `anchor-scope` uses equality instead.
    pub fn sees(&self, name: &Self) -> bool {
        self.0.as_deref().unwrap_or_default().ends_with(name.0.as_deref().unwrap_or_default())
    }

    pub(crate) fn enclosing(&self, levels: usize) -> Self {
        if levels == 0 { return self.clone(); }
        Self(self.0.as_deref().and_then(|hosts| hosts.get(levels..)).filter(|h| !h.is_empty()).map(Arc::from))
    }
}

/// A tree's `@position-try` rules in ascending cascade order. A reference
/// searches the declaring tree before its enclosing tree.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TryRules {
    pub(crate) own: Vec<(PositionTryRule, Vec<crate::parser::MediaQueryList>)>,
    pub(crate) outer: Option<Arc<TryRules>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnchorStyle {
    /// Tree scopes of `anchor-name`, `anchor-scope` and `position-anchor`.
    pub name_tree: AnchorTree,
    pub scope_tree: AnchorTree,
    pub position_tree: AnchorTree,
    /// Physical longhands declared with anchor functions.
    pub values: Vec<AnchorValue>,
    /// The style under each `position-try-fallbacks` entry that names a
    /// `@position-try` rule, keyed by the entry as computed.
    pub tries: Vec<(String, Arc<ComputedStyle>)>,
    /// On the laid-out style of an anchored query container, the selected option.
    pub fallback: Option<Arc<str>>,
}

/// One longhand's value, with what its relative units resolve against.
#[derive(Clone, Debug, PartialEq)]
pub struct AnchorValue {
    pub id: PropId,
    pub tree: AnchorTree,
    pub(crate) tokens: Arc<[Token]>,
    pub(crate) ctx: LengthCtx,
    /// The element's `sibling-index()` and `sibling-count()`: the value is
    /// resolved in layout, outside the element's cascade.
    pub(crate) tree_counts: (Option<u32>, Option<u32>),
}

/// `<anchor-side>`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AnchorSide {
    Inside,
    Outside,
    Top,
    Left,
    Right,
    Bottom,
    Start,
    End,
    SelfStart,
    SelfEnd,
    Center,
    /// From the start edge (0) to the end edge (1).
    Fraction(f32),
}

/// `<anchor-size>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorDimension {
    Width,
    Height,
    Block,
    Inline,
    SelfBlock,
    SelfInline,
}

/// One `anchor()` or `anchor-size()` call. `name` is `None` for the default anchor.
#[derive(Clone, Debug, PartialEq)]
pub enum AnchorQuery {
    Side(Option<String>, AnchorSide),
    Size(Option<String>, Option<AnchorDimension>),
}

fn side(c: &[Token], ctx: &LengthCtx) -> Option<AnchorSide> {
    use AnchorSide as S;
    if let Some(w) = comp_ident(c) {
        return Some(match w.to_ascii_lowercase().as_str() {
            "inside" => S::Inside,
            "outside" => S::Outside,
            "top" => S::Top,
            "left" => S::Left,
            "right" => S::Right,
            "bottom" => S::Bottom,
            "start" => S::Start,
            "end" => S::End,
            "self-start" => S::SelfStart,
            "self-end" => S::SelfEnd,
            "center" => S::Center,
            _ => return None,
        });
    }
    // A percentage or a math function of percentages: resolved against 100.
    Some(S::Fraction(parse_length_percentage(c, ctx)?.resolve(100.0) / 100.0))
}

fn dimension(c: &[Token]) -> Option<AnchorDimension> {
    use AnchorDimension as D;
    Some(match comp_ident(c)?.to_ascii_lowercase().as_str() {
        "width" => D::Width,
        "height" => D::Height,
        "block" => D::Block,
        "inline" => D::Inline,
        "self-block" => D::SelfBlock,
        "self-inline" => D::SelfInline,
        _ => return None,
    })
}

/// The query and fallback of a call with arguments `args`.
fn query<'a>(size: bool, args: &'a [Token], ctx: &LengthCtx) -> Option<(Option<AnchorQuery>, Option<&'a [Token]>)> {
    let parts = split_commas(args);
    let head = trim(parts.first()?);
    let mut fallback = parts.get(1).map(|f| trim(f));
    let (mut name, mut what) = (None, None);
    for c in components(head) {
        match c {
            [Token::Ident(s)] if s.starts_with("--") => name = Some(serialize(c)),
            _ => what = Some(c),
        }
    }
    if !size {
        return Some((Some(AnchorQuery::Side(name, side(what?, ctx)?)), fallback));
    }
    let dim = match what {
        Some(c) => match dimension(c) {
            Some(d) => Some(d),
            // `anchor-size(<length-percentage>)`: the fallback alone.
            None => {
                fallback = Some(c);
                return Some((None, fallback));
            }
        },
        None => None,
    };
    Some((Some(AnchorQuery::Size(name, dim)), fallback))
}

/// `v` with each anchor function replaced by the length `resolve` gives, else by
/// its fallback; `None` when a function has neither.
fn replace(v: &[Token], ctx: &LengthCtx, resolve: &mut dyn FnMut(&AnchorQuery) -> Option<f32>, out: &mut Vec<Token>) -> Option<()> {
    let mut i = 0;
    while i < v.len() {
        let size = match &v[i] {
            Token::Function(n) if n.eq_ignore_ascii_case("anchor") => false,
            Token::Function(n) if n.eq_ignore_ascii_case("anchor-size") => true,
            t => {
                out.push(t.clone());
                i += 1;
                continue;
            }
        };
        let end = block_end(v, i);
        let (q, fallback) = query(size, v.get(i + 1..end)?, ctx)?;
        match q.and_then(|q| resolve(&q)) {
            Some(px) => out.push(Token::Dimension { value: px, unit: "px".into(), is_integer: false, has_sign: false }),
            None => replace(fallback?, ctx, resolve, out)?,
        }
        i = end + 1;
    }
    Some(())
}

impl AnchorValue {
    /// The value with every anchor function resolved by `resolve`, which
    /// answers `None` for an invalid query; `None` when the declaration is then
    /// invalid at computed-value time.
    pub fn eval(&self, resolve: &mut dyn FnMut(&AnchorQuery) -> Option<f32>) -> Option<LengthPercentage> {
        let mut out = Vec::with_capacity(self.tokens.len());
        let (sibling_index, sibling_count) = self.tree_counts;
        let _counts = UnitExtrasGuard::push(UnitExtras { sibling_index, sibling_count, ..unit_extras() });
        replace(&self.tokens, &self.ctx, resolve, &mut out)?;
        parse_length_percentage(trim(&out), &self.ctx)
    }

    /// The explicit anchor names the value mentions.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.tokens.iter().filter_map(|t| match t {
            Token::Ident(s) if s.starts_with("--") => Some(s.as_str()),
            _ => None,
        })
    }
}

impl ComputedStyle {
    /// Applies a try tactic to `align-self` and `justify-self` (§4.5.1): `swap`
    /// exchanges them, `mirror` then turns the start and end of the resulting
    /// `align-self` and `justify-self` around.
    pub fn flip_self_alignment(&mut self, swap: bool, mirror: [bool; 2], logical: [&str; 2], vertical: bool) {
        use crate::{AlignSelf as A, JustifySelf as J};
        let ext = |id| self.box_style.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned);
        let align = ext(PropId::AlignSelf).unwrap_or_else(|| match self.box_style.align_self {
            A::Auto => "auto", A::Normal => "normal", A::Stretch => "stretch", A::FlexStart => "flex-start",
            A::FlexEnd => "flex-end", A::Center => "center", A::Baseline => "baseline",
        }.to_owned());
        let justify = ext(PropId::JustifySelf).unwrap_or_else(|| match self.box_style.grid.justify_self {
            J::Auto => "auto", J::Normal => "normal", J::Stretch => "stretch", J::Start => "start",
            J::End => "end", J::Center => "center",
        }.to_owned());
        if !swap && !(mirror[0] && align != "auto") && !(mirror[1] && justify != "auto") {
            return;
        }
        // `left` and `right` only exist on `justify-self`: in a vertical containing
        // block, or moving to `align-self`, they take their logical meaning.
        let justify = if swap || vertical {
            justify.split(' ').map(|w| match w { "left" => logical[0], "right" => logical[1], w => w })
                .collect::<Vec<_>>().join(" ")
        } else {
            justify
        };
        let (mut align, mut justify) = if swap { (justify, align) } else { (align, justify) };
        // Computed `flex-start` and `flex-end` are stored as `flow-*`.
        for value in [&mut align, &mut justify] {
            *value = value.replace("flow-", "flex-");
        }
        for (value, mirrored) in [(&mut align, mirror[0]), (&mut justify, mirror[1])] {
            if mirrored {
                *value = value.split(' ').map(|w| match w {
                    "start" => "end", "end" => "start", "self-start" => "self-end", "self-end" => "self-start",
                    "flex-start" => "flex-end", "flex-end" => "flex-start", "left" => "right", "right" => "left",
                    w => w,
                }).collect::<Vec<_>>().join(" ");
            }
        }
        let mut b = crate::shorthand::Builder::for_validation();
        b.inherited = self.inherited.clone();
        b.bx = std::mem::take(&mut self.box_style);
        b.apply(PropId::AlignSelf, &crate::tokenizer::tokenize(&align));
        b.apply(PropId::JustifySelf, &crate::tokenizer::tokenize(&justify));
        self.box_style = b.bx;
    }
}
