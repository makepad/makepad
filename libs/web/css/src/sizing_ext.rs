#![forbid(unsafe_code)]
//! CSS Sizing 4, Box 4, Overflow 4 and Images 5 values that layout and paint
//! read: `calc-size()`, `contain-intrinsic-*`, `margin-trim`,
//! `overflow-clip-margin`, `scrollbar-gutter`, `image-orientation`,
//! `object-view-box` and `perspective`.
//!
//! The cascade stores each as its computed CSS string (see `props_ext.rs`);
//! the typed accessors here turn that string back into the value layout and
//! paint use, so a box that never sets these properties pays nothing.

use crate::calc::parse_length_percentage;
use crate::cssom_serialize::{lp_computed, px};
use crate::cssom_specified::ser_lp;
use crate::props_ext::{length, one_of, same, Val};
use crate::prop_id::PropId;
use crate::style::{BoxStyle, Display, InheritedStyle};
use crate::tokenizer::{tokenize, Token};
use crate::values::{comp_function, comp_ident, split_components, CalcNode, LengthCtx, LengthPercentage};
use std::sync::Arc;

/// The basis of `calc-size(<basis>, <expr>)` (CSS Values 5 §8.1).
#[derive(Clone, Debug, PartialEq)]
pub enum CalcSizeBasis {
    Auto,
    MinContent,
    MaxContent,
    FitContent,
    Stretch,
    Any,
    Content,
    Nested(Box<CalcSizeExpr>),
    FitContentLimit(LengthPercentage),
    /// A numeric <calc-sum> basis.
    Length(LengthPercentage),
}

/// `calc-size(<basis>, <expr>)`: `expr` refers to the basis through `size`.
#[derive(Clone, Debug, PartialEq)]
pub struct CalcSizeExpr {
    pub basis: CalcSizeBasis,
    pub expr: CalcNode,
}

impl CalcSizeExpr {
    /// Parse a sizing property's calc-size(), including its property-specific keyword basis.
    pub fn parse(id: PropId, tokens: &[Token], ctx: &LengthCtx) -> Option<Self> {
        use crate::shorthand::trim;
        use CalcSizeBasis as B;
        if !matches!(id, PropId::Width | PropId::Height | PropId::MinWidth | PropId::MinHeight
            | PropId::MaxWidth | PropId::MaxHeight | PropId::FlexBasis) {
            return None;
        }
        // Walk nested bases iteratively so a long chain does not recurse in the parser.
        let mut current = trim(tokens);
        let mut outer = Vec::new();
        let mut result = loop {
            let (name, args) = comp_function(current)?;
            if !name.eq_ignore_ascii_case("calc-size") { return None; }
            let parts = crate::values::split_commas(args);
            let identity;
            let (basis, sum) = match parts.as_slice() {
                [basis, sum] => (*basis, *sum),
                [basis] if crate::shorthand::ident_in(trim(basis), &["auto"]) => {
                    identity = [Token::Ident("size".into())];
                    (*basis, &identity[..])
                }
                _ => return None,
            };
            let basis = trim(basis);
            let keyword = comp_ident(basis).map(str::to_ascii_lowercase);
            let expr = crate::calc::size_sum(sum, ctx, keyword.as_deref() != Some("any"))?;
            let basis = match keyword.as_deref() {
                Some("any") => B::Any,
                Some("auto") if !matches!(id, PropId::MaxWidth | PropId::MaxHeight) => B::Auto,
                Some("content") if id == PropId::FlexBasis => B::Content,
                Some("min-content") => B::MinContent,
                Some("max-content") => B::MaxContent,
                Some("fit-content") => B::FitContent,
                Some("stretch" | "-webkit-fill-available") => B::Stretch,
                Some(_) => return None,
                None => match comp_function(basis) {
                    Some((name, _)) if name.eq_ignore_ascii_case("calc-size") => {
                        if outer.len() + 1 >= crate::calc::MAX_CALC_DEPTH { return None; }
                        current = basis;
                        outer.push(expr);
                        continue;
                    }
                    Some((name, args)) if name.eq_ignore_ascii_case("fit-content") => {
                        let len = parse_length_percentage(trim(args), ctx)?;
                        if matches!(len, LengthPercentage::Percent(n) | LengthPercentage::Px(n) if n < 0.0)
                            && !matches!(trim(args).first(), Some(Token::Function(_))) { return None; }
                        B::FitContentLimit(len)
                    }
                    _ => B::Length(LengthPercentage::Calc(Arc::new(crate::calc::size_sum(basis, ctx, false)?))),
                },
            };
            break Self { basis, expr };
        };
        while let Some(expr) = outer.pop() {
            result = Self { basis: B::Nested(Box::new(result)), expr };
        }
        Some(result)
    }

    /// Canonical CSS text for this property. Pass a length context for computed
    /// text or None to retain relative units in specified text.
    pub fn serialize(id: PropId, tokens: &[Token], ctx: Option<&LengthCtx>) -> Option<String> {
        Self::parse(id, tokens, ctx.unwrap_or(&LengthCtx::default()))?;
        crate::calc_serialize::calc_size_css(tokens, ctx)
    }

    /// Resolve percentages in the basis normally. In the calculation an indefinite
    /// percentage resolves against zero. Layout supplies the keyword's used size.
    pub fn resolve(&self, cb: Option<f32>, keyword: &impl Fn(&CalcSizeBasis) -> Option<f32>) -> Option<f32> {
        let basis = match &self.basis {
            CalcSizeBasis::Any => 0.0,
            CalcSizeBasis::Length(len) => len.resolve_opt(cb)?,
            CalcSizeBasis::Nested(inner) => inner.resolve(cb, keyword)?,
            basis => keyword(basis)?,
        };
        Some(self.expr.resolve_with_size(f64::from(cb.unwrap_or(0.0)), f64::from(basis)) as f32)
    }
}

/// One axis of `contain-intrinsic-size` (CSS Sizing 4 §5.1).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum ContainIntrinsicAxis {
    #[default]
    None,
    Length(f32),
    /// `auto none`: the last remembered size, else none.
    AutoNone,
    /// `auto <length>`: the last remembered size, else the length.
    AutoLength(f32),
}

/// `margin-trim` (CSS Box 4 §3.3) as a bit set of trimmed logical edges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MarginTrim(pub u8);

impl MarginTrim {
    pub const BLOCK_START: u8 = 1;
    pub const BLOCK_END: u8 = 2;
    pub const INLINE_START: u8 = 4;
    pub const INLINE_END: u8 = 8;

    pub fn trims(self, edge: u8) -> bool {
        self.0 & edge != 0
    }
}

/// `image-orientation` (CSS Images 3 §5.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageOrientation {
    #[default]
    FromImage,
    None,
}

/// `object-view-box` (CSS Images 5 §3): `rect()` and `xywh()` lower to insets
/// from the natural size's edges.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ObjectViewBox {
    #[default]
    None,
    /// Insets from the top, right, bottom and left edges.
    Inset { edges: [LengthPercentage; 4] },
}

/// The reference box of `overflow-clip-margin` (CSS Overflow 4 §3.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VisualBox {
    ContentBox,
    #[default]
    PaddingBox,
    BorderBox,
}

/// `margin-trim: none | block | [block-start || block-end]` (the inline values
/// are not part of the current grammar).
pub(crate) fn margin_trim(c: &[&[Token]], _: &LengthCtx) -> Option<Val> {
    if let Some(value) = one_of(c, &["none", "block", "block-start", "block-end"]) {
        return same(value);
    }
    if !crate::shorthand::keyword_pair(c, "block-start", "block-end") { return None; }
    same("block".to_owned())
}

/// Splits `contain-intrinsic-size` components into per-axis values (`auto` binds to the next value).
pub(crate) fn split_intrinsic_values(c: &[&[Token]]) -> Vec<Vec<Token>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let auto = comp_ident(c[i]).is_some_and(|w| w.eq_ignore_ascii_case("auto"));
        if auto && i + 1 < c.len() {
            out.push(c[i..=i + 1].join(&Token::Whitespace));
            i += 2;
        } else {
            out.push(c[i].to_vec());
            i += 1;
        }
    }
    out
}

/// `none | <length [0,∞]> | auto [none | <length [0,∞]>]`.
pub(crate) fn contain_intrinsic_axis(c: &[&[Token]], ctx: &LengthCtx) -> Option<Val> {
    let (auto, rest) = match c {
        [a, rest @ ..] if comp_ident(a).is_some_and(|w| w.eq_ignore_ascii_case("auto")) => (true, rest),
        _ => (false, c),
    };
    let [one] = rest else { return None };
    let (spec, comp) = if comp_ident(one).is_some_and(|w| w.eq_ignore_ascii_case("none")) {
        ("none".to_owned(), "none".to_owned())
    } else {
        let (s, v) = length(one, ctx, Some(0.0))?;
        (s, px(v))
    };
    let pre = if auto { "auto " } else { "" };
    Some(Val { spec: format!("{pre}{spec}"), comp: format!("{pre}{comp}") })
}

/// `<visual-box> || <length>`: `padding-box` and a zero length are omitted.
pub(crate) fn overflow_clip_margin(c: &[&[Token]], ctx: &LengthCtx) -> Option<Val> {
    let (mut bx, mut len) = (None, None);
    for t in c {
        match comp_ident(t).map(str::to_ascii_lowercase) {
            Some(w) if bx.is_none() && matches!(w.as_str(), "content-box" | "padding-box" | "border-box") => bx = Some(w),
            None if len.is_none() => len = Some(length(t, ctx, None)?),
            _ => return None,
        }
    }
    let bx = bx.filter(|b| b != "padding-box");
    let fmt = |l: Option<String>, zero: bool| match (&bx, l) {
        (Some(b), Some(l)) if !zero => format!("{b} {l}"),
        (Some(b), _) => b.clone(),
        (None, Some(l)) => l,
        (None, None) => "0px".to_owned(),
    };
    let zero_spec = len.as_ref().is_some_and(|(s, _)| s == "0px");
    let zero_comp = len.as_ref().is_some_and(|(_, v)| *v == 0.0);
    Some(Val {
        spec: fmt(len.as_ref().map(|(s, _)| s.clone()), zero_spec),
        comp: fmt(len.map(|(_, v)| px(v)), zero_comp),
    })
}

/// `auto | stable && both-edges?`.
pub(crate) fn scrollbar_gutter(c: &[&[Token]], _: &LengthCtx) -> Option<Val> {
    if let Some(value) = one_of(c, &["auto", "stable"]) {
        return same(value);
    }
    if !crate::shorthand::keyword_pair(c, "stable", "both-edges") { return None; }
    same("stable both-edges".to_owned())
}

/// `none | inset() | rect() | xywh()`.
pub(crate) fn object_view_box(c: &[&[Token]], ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if comp_ident(one).is_some_and(|w| w.eq_ignore_ascii_case("none")) {
        return Some(Val { spec: "none".to_owned(), comp: "none".to_owned() });
    }
    let (name, args) = comp_function(one)?;
    let name = name.to_ascii_lowercase();
    let parts = split_components(args);
    let ok_len = match name.as_str() {
        "inset" => (1..=4).contains(&parts.len()),
        "rect" | "xywh" => parts.len() == 4,
        _ => false,
    };
    if !ok_len {
        return None;
    }
    let (mut spec, mut comp) = (Vec::new(), Vec::new());
    for p in &parts {
        if name == "rect" && comp_ident(p).is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
            spec.push("auto".to_owned());
            comp.push("auto".to_owned());
            continue;
        }
        let lp = parse_length_percentage(p, ctx)?;
        spec.push(ser_lp(p)?);
        comp.push(lp_computed(&lp));
    }
    Some(Val { spec: format!("{name}({})", spec.join(" ")), comp: format!("{name}({})", comp.join(" ")) })
}

fn box_extra(b: &BoxStyle, id: PropId) -> Option<&str> {
    b.ext.as_ref().and_then(|e| e.extra(id))
}

/// CSS Sizing 4 §5.2: an automatically skipped box remembers its size on both axes.
pub(crate) fn cv_auto_gains_auto(bx: &mut BoxStyle) {
    let Some(ext) = bx.ext.as_mut() else { return };
    if ext.extra(PropId::ContentVisibility) != Some("auto") { return; }
    for id in [PropId::ContainIntrinsicWidth, PropId::ContainIntrinsicHeight] {
        let v = ext.extra(id).unwrap_or("none");
        if !v.starts_with("auto ") { ext.set_extra(id, Some(format!("auto {v}"))); }
    }
}

fn lp_of(s: &str) -> Option<LengthPercentage> {
    parse_length_percentage(crate::shorthand::trim(&tokenize(s)), &LengthCtx::default())
}

/// `100% - a - b` for `xywh()` right/bottom insets.
fn remaining(a: &LengthPercentage, b: &LengthPercentage) -> LengthPercentage {
    match a.remaining_parts(b) {
        None => LengthPercentage::ZERO,
        Some((px, percent)) if percent == 0.0 => LengthPercentage::Px(px),
        Some((px, percent)) if px == 0.0 => LengthPercentage::Percent(percent),
        Some((px, percent)) => LengthPercentage::Calc(Arc::new(CalcNode::Value { px, percent })),
    }
}

impl BoxStyle {
    /// Block stepping establishes an independent formatting context even
    /// when the step is zero and there is no space to insert.
    pub fn has_block_step(&self) -> bool {
        box_extra(self, PropId::BlockStepSize).is_some_and(|s| s != "none")
            && matches!(self.display, Display::Block | Display::FlowRoot | Display::ListItem
                | Display::Flex | Display::Grid | Display::Table)
            && self.float == crate::Float::None
            && !matches!(self.position, crate::Position::Absolute | crate::Position::Fixed)
    }

    /// CSS Rhythm §3. The margin box is rounded after sizing, before
    /// adjoining margins collapse. Return the used block-start and end margins.
    pub fn block_step_margins(&self, size: f32, start: f32, end: f32) -> Option<(f32, f32)> {
        if !self.has_block_step() || box_extra(self, PropId::BlockStepInsert).unwrap_or("margin-box") != "margin-box" {
            return None;
        }
        let step = box_extra(self, PropId::BlockStepSize)?.strip_suffix("px")?.parse::<f32>().ok()?;
        if step <= 0.0 { return None; }
        let outer = size + start + end;
        let steps = outer / step;
        let count = match box_extra(self, PropId::BlockStepRound) {
            Some("down") => steps.floor(),
            Some("nearest") => steps.round(),
            _ => steps.ceil().max(1.0),
        };
        let space = count * step - outer;
        let before = match box_extra(self, PropId::BlockStepAlign) {
            Some("start") => 0.0,
            Some("end") => space,
            _ => space * 0.5,
        };
        Some((start + before, end + (space - before)))
    }

    pub fn transform_style_preserve_3d(&self) -> bool {
        box_extra(self, PropId::TransformStyle) == Some("preserve-3d")
    }

    fn contain_has(&self, words: &[&str]) -> bool {
        box_extra(self, PropId::Contain).is_some_and(|v| v.split_ascii_whitespace().any(|w| words.contains(&w)))
    }

    /// Whether layout and paint containment can apply to this principal box
    /// (Containment 2 §3.2-3.3): not to internal table boxes other than
    /// cells, nor to internal ruby boxes. A non-atomic inline is exempt too,
    /// which only the box tree knows.
    pub fn takes_layout_containment(&self) -> bool {
        !matches!(self.display, Display::TableRow | Display::TableRowGroup | Display::TableHeaderGroup
            | Display::TableFooterGroup | Display::TableColumn | Display::TableColumnGroup)
            && !self.ext.as_deref().and_then(|e| e.display_css).is_some_and(|s| s.starts_with("ruby-"))
    }

    /// Size containment (§3.1) also leaves tables and their cells alone.
    pub(crate) fn takes_size_containment(&self) -> bool {
        self.takes_layout_containment()
            && !matches!(self.display, Display::Table | Display::InlineTable | Display::TableCell)
    }

    pub fn skips_contents(&self) -> bool {
        box_extra(self, PropId::ContentVisibility) == Some("hidden") && self.takes_layout_containment()
    }

    /// `content-visibility: auto | hidden`, which turns on layout, style and
    /// paint containment.
    fn content_visibility_contains(&self) -> bool {
        matches!(box_extra(self, PropId::ContentVisibility), Some("auto" | "hidden"))
            && self.takes_layout_containment()
    }

    pub fn has_paint_containment(&self) -> bool {
        self.content_visibility_contains()
            || self.contain_has(&["strict", "content", "paint"]) && self.takes_layout_containment()
    }

    /// Layout containment (Containment 2 §3.2): `contain: layout | content |
    /// strict`, or the layout containment `content-visibility: auto | hidden` adds.
    pub fn has_layout_containment(&self) -> bool {
        self.content_visibility_contains()
            || self.contain_has(&["strict", "content", "layout"]) && self.takes_layout_containment()
    }

    /// Style containment (§3.4): counters and quotes are scoped to the subtree.
    /// It applies to every element that generates a box.
    pub fn has_style_containment(&self) -> bool {
        !matches!(self.display, Display::None | Display::Contents)
            && (self.fx.anchored_container || self.content_visibility_contains() || self.contain_has(&["strict", "content", "style"]))
    }

    /// `perspective` other than `none` (CSS Transforms 2 §5), a zero length included.
    pub fn has_perspective(&self) -> bool {
        box_extra(self, PropId::Perspective).is_some_and(|v| v != "none")
    }

    pub fn margin_trim(&self) -> MarginTrim {
        MarginTrim(match box_extra(self, PropId::MarginTrim) {
            Some("block") => MarginTrim::BLOCK_START | MarginTrim::BLOCK_END,
            Some("block-start") => MarginTrim::BLOCK_START,
            Some("block-end") => MarginTrim::BLOCK_END,
            _ => 0,
        })
    }

    /// `contain-intrinsic-width` (`width = true`) or `contain-intrinsic-height`.
    pub fn contain_intrinsic(&self, width: bool) -> ContainIntrinsicAxis {
        let id = if width { PropId::ContainIntrinsicWidth } else { PropId::ContainIntrinsicHeight };
        let Some(s) = box_extra(self, id) else { return ContainIntrinsicAxis::None };
        let (auto, rest) = match s.strip_prefix("auto ") {
            Some(r) => (true, r),
            None => (false, s),
        };
        let len = rest.strip_suffix("px").and_then(|v| v.parse::<f32>().ok());
        match (auto, len) {
            (false, Some(v)) => ContainIntrinsicAxis::Length(v),
            (true, Some(v)) => ContainIntrinsicAxis::AutoLength(v),
            (true, None) => ContainIntrinsicAxis::AutoNone,
            (false, None) => ContainIntrinsicAxis::None,
        }
    }

    /// The content size supplied by containment on this physical axis, when it
    /// can be determined from style alone. A skipped box with an auto override
    /// also needs the element's last remembered size from the rendering lifecycle.
    pub fn contained_intrinsic_size(&self, width: bool, inline_axis: bool) -> Option<f32> {
        use crate::style::ContainerType;
        let skipped = self.skips_contents();
        let contained = self.takes_size_containment() && (self.fx.container_type == ContainerType::Size
            || (inline_axis && self.fx.container_type == ContainerType::InlineSize)
            || skipped || self.contain_has(&["strict", "size"])
            || (inline_axis && self.contain_has(&["inline-size"])));
        if !contained { return None; }
        match self.contain_intrinsic(width) {
            ContainIntrinsicAxis::AutoLength(_) | ContainIntrinsicAxis::AutoNone if skipped => None,
            ContainIntrinsicAxis::Length(px) | ContainIntrinsicAxis::AutoLength(px) => Some(px),
            ContainIntrinsicAxis::None | ContainIntrinsicAxis::AutoNone => Some(0.0),
        }
    }

    /// `overflow-clip-margin`: the reference box and the outset in px.
    pub fn overflow_clip_margin(&self) -> (VisualBox, f32) {
        let Some(s) = box_extra(self, PropId::OverflowClipMargin) else { return (VisualBox::PaddingBox, 0.0) };
        let mut bx = VisualBox::PaddingBox;
        let mut len = 0.0;
        for w in s.split(' ') {
            match w {
                "content-box" => bx = VisualBox::ContentBox,
                "border-box" => bx = VisualBox::BorderBox,
                other => len = other.strip_suffix("px").and_then(|v| v.parse().ok()).unwrap_or(0.0),
            }
        }
        (bx, len)
    }

    /// `perspective` in px, `None` for `none`.
    pub fn perspective(&self) -> Option<f32> {
        box_extra(self, PropId::Perspective)?.strip_suffix("px")?.parse().ok()
    }

    /// `scrollbar-gutter`: `(stable, both_edges)`.
    pub fn scrollbar_gutter(&self) -> (bool, bool) {
        match box_extra(self, PropId::ScrollbarGutter) {
            Some("stable") => (true, false),
            Some("stable both-edges") => (true, true),
            _ => (false, false),
        }
    }

    pub fn object_view_box(&self) -> ObjectViewBox {
        let Some(s) = box_extra(self, PropId::ObjectViewBox) else { return ObjectViewBox::None };
        let Some((name, rest)) = s.split_once('(') else { return ObjectViewBox::None };
        let args: Vec<&str> = rest.trim_end_matches(')').split(' ').collect();
        let lp = |i: usize| args.get(i).and_then(|a| lp_of(a));
        let edges = match name {
            "inset" => {
                let v: Option<Vec<LengthPercentage>> = (0..args.len()).map(lp).collect();
                let Some(v) = v else { return ObjectViewBox::None };
                let pick = |i: usize| v[match v.len() { 1 => 0, 2 => i % 2, 3 => if i == 3 { 1 } else { i }, _ => i }].clone();
                [pick(0), pick(1), pick(2), pick(3)]
            }
            "rect" => {
                // `rect(top right bottom left)` measures right/bottom from the top/left edges; `auto` is the far edge.
                let edge = |i: usize, far: f32| lp(i).unwrap_or(LengthPercentage::Percent(far));
                let (t, r, b, l) = (edge(0, 0.0), edge(1, 100.0), edge(2, 100.0), edge(3, 0.0));
                [t, remaining(&r, &LengthPercentage::ZERO), remaining(&b, &LengthPercentage::ZERO), l]
            }
            "xywh" => {
                let (Some(x), Some(y), Some(w), Some(h)) = (lp(0), lp(1), lp(2), lp(3)) else { return ObjectViewBox::None };
                [y.clone(), remaining(&x, &w), remaining(&y, &h), x]
            }
            _ => return ObjectViewBox::None,
        };
        ObjectViewBox::Inset { edges }
    }
}

impl InheritedStyle {
    pub fn caption_side_bottom(&self) -> bool {
        self.ext.as_ref().and_then(|e| e.extra(PropId::CaptionSide)) == Some("bottom")
    }

    pub fn image_orientation(&self) -> ImageOrientation {
        match self.ext.as_ref().and_then(|e| e.extra(PropId::ImageOrientation)) {
            Some("none") => ImageOrientation::None,
            _ => ImageOrientation::FromImage,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(f: fn(&[&[Token]], &LengthCtx) -> Option<Val>, v: &str) -> Option<(String, String)> {
        let t = tokenize(v);
        let ctx = LengthCtx { font_size: 16.0, ..LengthCtx::default() };
        f(&split_components(&t), &ctx).map(|v| (v.spec, v.comp))
    }

    #[test]
    fn cv_auto_gains_auto_on_both_axes() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        for (cv, size, expected) in [
            ("auto", ";contain-intrinsic-size:10px 20px", "auto 10px auto 20px"),
            ("auto", "", "auto none"),
            ("auto", ";contain-intrinsic-size:auto 5px", "auto 5px"),
            ("visible", ";contain-intrinsic-size:10px 20px", "10px 20px"),
        ] {
            let css = format!("content-visibility:{cv}{size}");
            let style = engine.compute_style(El("div"), None, &crate::parse_inline_style(&css), Default::default());
            assert_eq!(read(&style, "contain-intrinsic-size"), expected, "{css}");
        }
    }

    #[test]
    fn sizing_values_parse_serialize_and_read_back() {
        let s = |a: &str, b: &str| Some((a.to_owned(), b.to_owned()));
        assert_eq!(run(margin_trim, "block-end block-start"), s("block", "block"));
        assert!(run(margin_trim, "inline").is_none() && run(margin_trim, "block block").is_none());
        assert_eq!(run(contain_intrinsic_axis, "auto 2em"), s("auto 2em", "auto 32px"));
        assert!(run(contain_intrinsic_axis, "-1px").is_none());
        assert_eq!(run(overflow_clip_margin, "10px padding-box"), s("10px", "10px"));
        assert_eq!(run(overflow_clip_margin, "0px content-box"), s("content-box", "content-box"));
        assert_eq!(run(overflow_clip_margin, "padding-box"), s("0px", "0px"));
        assert!(run(overflow_clip_margin, "50px 50px").is_none());
        assert_eq!(run(scrollbar_gutter, "both-edges stable"), s("stable both-edges", "stable both-edges"));
        assert_eq!(run(object_view_box, "xywh(1px 10% 100px 50%)").map(|v| v.0).as_deref(), Some("xywh(1px 10% 100px 50%)"));
        assert!(run(object_view_box, "circle(10px)").is_none() && run(object_view_box, "xywh(1px 10%)").is_none());

        let mut b = BoxStyle::default();
        let ext = b.ext.get_or_insert_with(Default::default);
        ext.set_extra(PropId::MarginTrim, Some("block-end".into()));
        ext.set_extra(PropId::ContainIntrinsicWidth, Some("auto 32px".into()));
        ext.set_extra(PropId::OverflowClipMargin, Some("border-box 10px".into()));
        ext.set_extra(PropId::ObjectViewBox, Some("xywh(10px 20% 30px 40%)".into()));
        assert!(b.margin_trim().trims(MarginTrim::BLOCK_END) && !b.margin_trim().trims(MarginTrim::BLOCK_START));
        assert_eq!(b.contain_intrinsic(true), ContainIntrinsicAxis::AutoLength(32.0));
        assert_eq!(b.contain_intrinsic(false), ContainIntrinsicAxis::None);
        assert_eq!(b.overflow_clip_margin(), (VisualBox::BorderBox, 10.0));
        let ObjectViewBox::Inset { edges } = b.object_view_box() else { panic!("xywh lowers to an inset") };
        assert_eq!(edges[0], LengthPercentage::Percent(20.0), "top inset is y");
        assert_eq!(edges[3], LengthPercentage::Px(10.0), "left inset is x");
        assert_eq!(edges[2], LengthPercentage::Percent(40.0), "bottom inset is 100% - y - h");
        assert_eq!(edges[1].resolve(200.0), 160.0, "right inset is 100% - x - w");
    }
}
