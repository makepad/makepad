#![forbid(unsafe_code)]
//! CSS Anchor Positioning 1 §4.2 `anchor()` and §5.1 `anchor-size()`.
//!
//! `anchor()` is valid in the inset properties; `anchor-size()` in the
//! inset, sizing and margin properties, alone or inside math functions and
//! each other's fallbacks. The cascade validates them and keeps the values of
//! absolutely positioned boxes for layout ([`crate::AnchorStyle`]); on other
//! boxes a function is its fallback, and a value without one is invalid at
//! computed-value time (§4.2.1).

use crate::anchor_style::{AnchorTree, AnchorValue};
use crate::calc::{parse_calc, parse_length_percentage, CalcUnit, CalcVal};
use crate::calc_serialize::serialize_math_fn;
use crate::parser::Declaration;
use crate::prop_id::PropId;
use crate::shorthand::trim;
use crate::style::{ComputedStyle, CustomProperties, ViewportCtx};
use crate::tokenizer::{block_end, serialize, Token};
use crate::values::{comp_ident, split_commas, split_components, LengthCtx, LengthOrAuto, LengthPercentage};
use std::sync::Arc;

/// Where an anchor function is used: which of the two it may be.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    Inset,
    Size,
    Margin,
}

pub(crate) fn place(id: PropId) -> Option<Place> {
    use PropId as P;
    Some(match id {
        P::Top | P::Right | P::Bottom | P::Left => Place::Inset,
        P::Width | P::Height | P::MinWidth | P::MinHeight | P::MaxWidth | P::MaxHeight => Place::Size,
        P::MarginTop | P::MarginRight | P::MarginBottom | P::MarginLeft => Place::Margin,
        _ => return None,
    })
}

/// `Some(true)` for `anchor-size`, `Some(false)` for `anchor`.
fn kind(name: &str) -> Option<bool> {
    if name.eq_ignore_ascii_case("anchor-size") {
        Some(true)
    } else if name.eq_ignore_ascii_case("anchor") {
        Some(false)
    } else {
        None
    }
}

pub(crate) fn contains_anchor_fn(v: &[Token]) -> bool {
    v.iter().any(|t| matches!(t, Token::Function(n) if kind(n).is_some()))
}

/// One parsed call: its canonical text and its fallback tokens.
struct Call<'a> {
    text: String,
    fallback: Option<&'a [Token]>,
}

pub(crate) fn dashed(c: &[Token]) -> Option<String> {
    crate::values::dashed_ident(c).map(|_| serialize(c))
}

/// `<anchor-side>`: a keyword, a `<percentage>` or a math function of one.
fn anchor_side(c: &[Token]) -> Option<String> {
    const SIDES: [&str; 11] =
        ["inside", "outside", "top", "left", "right", "bottom", "start", "end", "self-start", "self-end", "center"];
    if let Some(w) = comp_ident(c) {
        let w = w.to_ascii_lowercase();
        return SIDES.contains(&w.as_str()).then_some(w);
    }
    match c {
        [Token::Percentage(_)] => crate::cssom_specified::ser_lp(c),
        [Token::Function(_), ..] => match parse_calc(c, &LengthCtx::default())? {
            CalcVal::Lin { unit: CalcUnit::Percent, .. } | CalcVal::Node(_, CalcUnit::Percent, _) => serialize_math_fn(c),
            _ => None,
        },
        _ => None,
    }
}

fn anchor_size_kw(c: &[Token]) -> Option<String> {
    let w = comp_ident(c)?.to_ascii_lowercase();
    ["width", "height", "block", "inline", "self-block", "self-inline"].contains(&w.as_str()).then_some(w)
}

/// Parses the arguments of `anchor()` (`size: false`) or `anchor-size()`.
fn parse_call<'a>(size: bool, args: &'a [Token], place: Place) -> Option<Call<'a>> {
    if !size && place != Place::Inset {
        return None;
    }
    let parts = split_commas(args);
    let (head, fallback) = match parts.as_slice() {
        [head] => (trim(head), None),
        [head, fb] if !trim(fb).is_empty() => (trim(head), Some(trim(fb))),
        _ => return None,
    };
    let comps = split_components(head);
    let (mut name, mut what) = (None, None);
    for c in &comps {
        if let Some(d) = dashed(c) {
            name.is_none().then_some(())?;
            name = Some(d);
            continue;
        }
        what.is_none().then_some(())?;
        what = Some(if size { anchor_size_kw(c) } else { anchor_side(c) });
    }
    let (head_text, fallback) = match what {
        // `anchor-size(<length-percentage>)`: no name or size, the fallback alone.
        Some(None) if size && comps.len() == 1 && fallback.is_none() => (String::new(), Some(head)),
        Some(None) => return None,
        Some(Some(w)) => (name.into_iter().chain([w]).collect::<Vec<_>>().join(" "), fallback),
        // A comma needs something before it: `anchor-size(, 10px)` is invalid.
        None if size && (name.is_some() || fallback.is_none()) => (name.unwrap_or_default(), fallback),
        None => return None,
    };
    if let Some(fb) = fallback {
        let checked = substitute(fb, place, false)?;
        parse_length_percentage(&checked, &LengthCtx::default())?;
    }
    let fb_text = match fallback {
        Some(fb) => Some(serialize_lp(fb)?),
        None => None,
    };
    let text = match (head_text.is_empty(), fb_text) {
        (_, None) => format!("{head_text})"),
        (true, Some(fb)) => format!("{fb})"),
        (false, Some(fb)) => format!("{head_text}, {fb})"),
    };
    Some(Call { text: format!("{}({text}", if size { "anchor-size" } else { "anchor" }), fallback })
}

/// The canonical text of the call starting at `call[0]`, when it is a valid
/// `anchor()` or `anchor-size()` for a context that allows both.
pub(crate) fn canonical_call(call: &[Token]) -> Option<String> {
    let Some(Token::Function(name)) = call.first() else { return None };
    let size = kind(name)?;
    let end = block_end(call, 0);
    (end + 1 == call.len()).then_some(())?;
    parse_call(size, &call[1..end], Place::Inset).map(|c| c.text)
}

/// A `<length-percentage>` that may hold anchor functions, in canonical form.
fn serialize_lp(v: &[Token]) -> Option<String> {
    let v = trim(v);
    if matches!(v.first(), Some(Token::Function(n)) if kind(n).is_some()) {
        return canonical_call(v);
    }
    crate::cssom_specified::ser_lp(v)
}

/// `v` with each anchor function replaced: by `0px` (`fallback: false`), to
/// check that the value around it is valid for `place`, or by its computed
/// fallback, `None` when a function has none. `None` too when a function is
/// invalid or not allowed in `place`.
pub(crate) fn substitute(v: &[Token], place: Place, fallback: bool) -> Option<Vec<Token>> {
    let mut out = Vec::with_capacity(v.len());
    let mut i = 0;
    while i < v.len() {
        let Token::Function(name) = &v[i] else {
            out.push(v[i].clone());
            i += 1;
            continue;
        };
        let Some(size) = kind(name) else {
            out.push(v[i].clone());
            i += 1;
            continue;
        };
        let end = block_end(v, i);
        let call = parse_call(size, v.get(i + 1..end)?, place)?;
        if fallback {
            out.extend(substitute(call.fallback?, place, true)?);
        } else {
            out.push(Token::Dimension { value: 0.0, unit: "px".into(), is_integer: true, has_sign: false });
        }
        i = end + 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenizer::tokenize;

    fn ser(prop: &str, v: &str) -> Option<String> {
        crate::validate_declaration(prop, v)?;
        crate::cssom_specified::serialize_specified_property(crate::prop_id::canonical_property(prop), &tokenize(v))
    }

    #[test]
    fn anchor_functions_parse_in_their_properties_and_serialize_canonically() {
        assert_eq!(ser("top", "anchor(left --foo, 0)").as_deref(), Some("anchor(--foo left, 0px)"));
        assert_eq!(ser("inset-block-start", "anchor(calc(50%))").as_deref(), Some("anchor(calc(50%))"));
        assert_eq!(ser("width", "anchor-size(width --foo, anchor-size(--bar block, 1px))").as_deref(),
            Some("anchor-size(--foo width, anchor-size(--bar block, 1px))"));
        assert_eq!(ser("width", "anchor-size()").as_deref(), Some("anchor-size()"));
        assert_eq!(ser("width", "anchor-size(10px)").as_deref(), Some("anchor-size(10px)"));
        assert_eq!(ser("margin-left", "calc(anchor-size(--foo width, 1px) + 10%)").as_deref(),
            Some("calc(10% + anchor-size(--foo width, 1px))"));
        assert_eq!(ser("top", "calc(anchor(--foo left, 0))").as_deref(), Some("anchor(--foo left, 0px)"));
        assert_eq!(ser("top", "calc((anchor(--foo top) + anchor(--bar bottom)) / 2)").as_deref(),
            Some("calc(0.5 * (anchor(--foo top) + anchor(--bar bottom)))"));
        for (prop, bad) in [("width", "anchor(--foo top)"), ("margin-top", "anchor(top)"), ("top", "anchor(--foo)"),
            ("top", "anchor(--a --b top)"), ("top", "anchor(top, auto)"), ("width", "anchor-size(--a width,)"),
            ("padding-left", "anchor-size(width)"), ("width", "anchor-size(top)"), ("top", "anchor(calc(10px))"),
            ("width", "anchor-size(, 10px)"), ("top", "anchor((2 * 20%))")] {
            assert!(crate::validate_declaration(prop, bad).is_none(), "{prop}: {bad}");
        }
    }

    #[test]
    fn anchor_functions_compute_to_their_fallback_or_unset() {
        let ctx = LengthCtx::default();
        let fb = |v: &str| substitute(&tokenize(v), Place::Inset, true).map(|t| serialize(&t));
        assert_eq!(fb("calc(anchor(--a top, 10px) + 5%)").as_deref(), Some("calc(10px + 5%)"));
        assert_eq!(fb("anchor(top, anchor-size(width, 3px))").as_deref(), Some("3px"));
        assert!(fb("anchor(top)").is_none());
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(crate::ua::tests::El("div"), None, &crate::parse_inline_style(css), Default::default());
        let decls = "left: 5px; left: anchor(--a right, 20px); top: 7px; top: anchor(--a top); width: anchor-size(--a width, 30px)";
        let s = style(decls);
        assert_eq!(crate::ua::tests::read(&s, "left"), "20px");
        assert_eq!(crate::ua::tests::read(&s, "top"), "auto");
        assert_eq!(crate::ua::tests::read(&s, "width"), "30px");
        // A positioned box keeps them for layout; a later declaration replaces one.
        let s = style(&format!("position: absolute; {decls}; left: auto"));
        let kept: Vec<_> = s.box_style.ext.as_ref().and_then(|e| e.anchor.as_ref()).expect("kept").values.iter().map(|v| v.id).collect();
        assert_eq!(kept, [PropId::Top, PropId::Width]);
        assert_eq!(crate::ua::tests::read(&s, "width"), "auto");
        // An omitted anchor name without a default is already known to fail.
        let s = style("position:absolute; max-height:calc(20% + anchor-size(height, 2px)); margin-left:anchor-size(width, 10px)");
        assert_eq!(crate::ua::tests::read(&s, "max-height"), "calc(20% + 2px)");
        assert_eq!(crate::ua::tests::read(&s, "margin-left"), "10px");
        assert!(parse_length_percentage(&substitute(&tokenize("anchor(top)"), Place::Inset, false).expect("valid"), &ctx).is_some());
        // Layout resolves the value after the cascade, with the element's own tree
        // counts (an only child), whatever context it runs in.
        let s = style("position: absolute; top: anchor(--a top, calc(10px * sibling-index()))");
        let kept = &s.box_style.ext.as_ref().and_then(|e| e.anchor.as_ref()).expect("kept").values[0];
        let _other = crate::values::UnitExtrasGuard::push(crate::values::UnitExtras {
            sibling_index: Some(3), ..crate::values::unit_extras() });
        assert_eq!(kept.eval(&mut |_| None).map(|v| v.resolve(0.0)), Some(10.0));
    }

    #[test]
    fn position_tries_shadow_names_and_look_up_enclosing_rules() {
        let mut document = crate::StyleEngine::new();
        document.add_author_stylesheet(crate::parse_stylesheet("@position-try --a { left: 10px } @position-try --b { left: 20px }"));
        let mut shadow = crate::StyleEngine::new();
        shadow.add_author_stylesheet(crate::parse_stylesheet("@position-try --b { left: 30px } @position-try --c { left: 40px }"));
        shadow.adopt_registry(document.registry(), false);
        let options = |engine: &crate::StyleEngine| {
            let inline = crate::parse_inline_style("position:absolute; position-try-fallbacks:--a, --b, --c");
            let style = engine.compute_style(crate::ua::tests::El("div"), None, &inline, Default::default());
            let anchor = style.box_style.ext.as_ref().and_then(|e| e.anchor.as_ref()).unwrap();
            anchor.tries.iter().map(|(_, s)| s.box_style.pos.inset.left.resolve(100.).unwrap()).collect::<Vec<_>>()
        };
        assert_eq!(options(&document), [10., 20.]);
        assert_eq!(options(&shadow), [10., 30., 40.]);
    }
}

/// The properties a `@position-try` rule may set (§4.3).
fn position_try_property(id: PropId) -> bool {
    place(id).is_some()
        || matches!(id, PropId::AlignSelf | PropId::JustifySelf | PropId::PositionAnchor | PropId::PositionArea)
}

impl crate::shorthand::Builder<'_> {
    /// Applies a value holding anchor functions: valid when the value is valid
    /// with each function taken as a length. Until [`Builder::finish_anchor`]
    /// the longhand holds `content`, which no declaration can give it, so a
    /// later declaration of the longhand is seen to have replaced this one.
    pub(crate) fn apply_anchor_fns(&mut self, id: PropId, v: &[Token]) -> bool {
        let Some(place) = place(id) else { return false };
        let Some(checked) = substitute(v, place, false) else { return false };
        if !self.apply_checked(id, &checked) {
            return false;
        }
        let ctx = self.ctx;
        *self.bx.box_length_mut(id).expect("anchor property") = LengthOrAuto::Content;
        let ext = self.bx.ext.get_or_insert_with(Default::default);
        let values = &mut ext.anchor.get_or_insert_with(Default::default).values;
        values.retain(|a| a.id != id);
        let extras = crate::values::unit_extras();
        values.push(AnchorValue { id, tree: AnchorTree::default(), tokens: trim(v).into(), ctx,
            tree_counts: (extras.sibling_index, extras.sibling_count) });
        true
    }

    /// Tag only the winning name, keeping serialization independent of the tree.
    pub(crate) fn scope_anchor(&mut self, id: PropId, tree: AnchorTree) {
        if matches!(id, PropId::AnchorName | PropId::AnchorScope | PropId::PositionAnchor) {
            if tree == AnchorTree::default() && self.bx.ext.as_ref().is_none_or(|e| e.anchor.is_none()) {
                return;
            }
            let ext = self.bx.ext.get_or_insert_with(Default::default);
            let anchor = ext.anchor.get_or_insert_with(Default::default);
            match id {
                PropId::AnchorName => anchor.name_tree = tree,
                PropId::AnchorScope => anchor.scope_tree = tree,
                _ => anchor.position_tree = tree,
            }
        } else if let Some(value) = self.bx.ext.as_mut().and_then(|e| e.anchor.as_mut()?.values.last_mut()) {
            if value.id == id { value.tree = tree; }
        }
    }

    /// Keep queries needing layout as `auto` for used-value resolution. Where
    /// no anchor is possible, the fallback (or `unset`) is already known.
    pub(crate) fn finish_anchor(&mut self, out_of_flow: bool) {
        let Some(mut anchor) = self.bx.ext.as_mut().and_then(|e| e.anchor.take()) else { return };
        let extra = |id| self.bx.ext.as_ref().and_then(|e| e.extra(id));
        let may_have_default = match extra(PropId::PositionAnchor).unwrap_or("normal") {
            "none" => false,
            "normal" => extra(PropId::PositionArea).is_some_and(|s| s != "none"),
            _ => true,
        };
        // A try option can change the default. Also keep failures that
        // layout needs to know about to apply the visibility condition.
        let needs_query = may_have_default || extra(PropId::PositionTryFallbacks).is_some_and(|s| s != "none")
            || extra(PropId::PositionVisibility).is_some_and(|s| s.split_ascii_whitespace().any(|w| w == "anchor-valid"));
        anchor.values.retain(|v| {
            if self.bx.box_length(v.id) != Some(&LengthOrAuto::Content) { return false; }
            let margin = place(v.id) == Some(Place::Margin);
            let keep = out_of_flow && (needs_query || v.names().next().is_some());
            let value = if keep {
                LengthOrAuto::Auto
            } else {
                match v.eval(&mut |_| None) {
                    Some(l) if place(v.id) == Some(Place::Size) => LengthOrAuto::Length(crate::cascade::non_negative(l)),
                    Some(l) => LengthOrAuto::Length(l),
                    None if margin => LengthOrAuto::Length(LengthPercentage::ZERO),
                    None => LengthOrAuto::Auto,
                }
            };
            *self.bx.box_length_mut(v.id).expect("anchor property") = value;
            keep
        });
        if *anchor != crate::AnchorStyle::default() {
            self.bx.ext.get_or_insert_with(Default::default).anchor = Some(anchor);
        }
    }

    /// Attaches to an absolutely positioned box the style each
    /// `position-try-fallbacks` entry naming a `@position-try` rule gives it:
    /// the rule's declarations cascade over the box's own, under `!important`.
    pub(crate) fn attach_position_tries(&mut self, custom: &Arc<CustomProperties>) {
        let Some((rules, tree)) = self.try_rules.take() else { return };
        let Some(list) = self.bx.ext.as_ref().and_then(|e| e.extra(PropId::PositionTryFallbacks)) else { return };
        if !list.contains("--") {
            return;
        }
        let list = list.to_owned();
        let vp = ViewportCtx {
            width: self.ctx.viewport_width,
            height: self.ctx.viewport_height,
            dark_mode: self.prefers_dark,
            ..Default::default()
        };
        let mut tries: Vec<(String, Arc<ComputedStyle>)> = Vec::new();
        for entry in list.split(", ") {
            let Some(name) = entry.split(' ').find(|w| w.starts_with("--")) else { continue };
            let mut scopes = std::iter::successors(Some(rules), |r| r.outer.as_deref()).enumerate();
            let Some((rule, depth)) = scopes.find_map(|(depth, scope)| {
                scope.own.iter().rev().find(|(r, media)| r.name == name && media.iter().all(|m| m.matches(&vp)))
                    .map(|(r, _)| (r, depth))
            }) else { continue };
            let mut option = crate::shorthand::Builder {
                inherited: self.inherited.clone(),
                bx: self.bx.clone(),
                try_rules: None,
                ..*self
            };
            option.apply_position_try(&rule.declarations, custom, tree.enclosing(depth));
            option.finish_anchor(true);
            self.reads_parent_box |= option.reads_parent_box;
            let style = ComputedStyle { inherited: option.inherited, box_style: option.bx, custom_properties: custom.clone() };
            tries.push((entry.to_owned(), Arc::new(style)));
        }
        if !tries.is_empty() {
            let ext = self.bx.ext.get_or_insert_with(Default::default);
            ext.anchor.get_or_insert_with(Default::default).tries = tries;
        }
    }

    fn apply_position_try(&mut self, declarations: &[Declaration], custom: &CustomProperties, tree: AnchorTree) {
        let ws = self.inherited.used_writing_space();
        let mut longhands = Vec::new();
        for d in declarations {
            let substituted;
            let value = if crate::attr::contains_subst(&d.value) {
                let attr = |_: &str| None;
                let Some((tokens, _)) = crate::substitute_keyframe_custom(&d.value, custom, &[], &attr) else { continue };
                substituted = tokens;
                &substituted
            } else {
                &d.value
            };
            longhands.clear();
            if !crate::logical::expand_for_direction(&d.name, trim(value), ws, &mut longhands) {
                continue;
            }
            // A shorthand is valid only when every longhand it sets is.
            let mut check = crate::shorthand::Builder::for_validation();
            if !longhands.iter().all(|(id, v)| check.apply_checked(*id, trim(v))) {
                continue;
            }
            for (id, v) in &longhands {
                if position_try_property(*id) && !self.bx.ext.as_ref().is_some_and(|e| e.is_important(*id)) {
                    self.apply(*id, trim(v));
                    self.scope_anchor(*id, tree.clone());
                }
            }
        }
    }
}
