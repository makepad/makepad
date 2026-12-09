#![forbid(unsafe_code)]
//! Wave 3 extended CSS properties (`background-attachment`, CSS Text 4
//! `white-space-collapse`/`text-wrap-mode`/`text-wrap-style`/`white-space-trim`,
//! `reading-flow`, `perspective-origin`, `text-justify`, `transform-box`,
//! `clip-rule`, `mask-type`, `flood-color`, `lighting-color`,
//! `color-interpolation-filters`, `image-rendering`), stored cleanly on
//! `StyleExt` / `InheritedExt` to keep `BoxStyle` / `InheritedStyle` lean and
//! 100% API-compatible.

use crate::bg_parse::{layer_list, parse_position, BackgroundPosition};
use crate::color::ColorCtx;
use crate::color_rcs::{contains_currentcolor, parse_parsed_color};
use crate::color_serialize::serialize_specified_color;
use crate::cssom_specified::ser_position;
use crate::prop_id::PropId;
use crate::shorthand::{ident_in, ident_tok, single, trim, Builder, Longhand};
use crate::style::{BoxStyle, InheritedStyle, TextWrap, WhiteSpace};
use crate::tokenizer::{serialize, tokenize, Token};
use crate::values::{comp_function, comp_ident, split_commas, split_components, LengthCtx, LengthPercentage};
use makepad_web_types::{Color, Rect};
use std::sync::Arc;

/// True when `id` is handled by `extra_props`.
pub(crate) fn is_extra_prop(id: PropId) -> bool {
    use PropId as P;
    matches!(
        id,
        P::BackgroundAttachment | P::WhiteSpaceCollapse | P::TextWrapMode | P::TextWrapStyle
            | P::WhiteSpaceTrim | P::ReadingFlow | P::PerspectiveOrigin | P::TextJustify
            | P::TransformBox | P::ClipRule | P::MaskType | P::FloodColor | P::LightingColor
            | P::ColorInterpolationFilters | P::ImageRendering
    ) || crate::props_ext::def(id).is_some()
}

fn parse_white_space_trim(v: &[Token]) -> Option<String> {
    if ident_in(v, &["none"]) {
        return Some("none".to_owned());
    }
    let (mut before, mut after, mut inner) = (false, false, false);
    for c in split_components(v) {
        match comp_ident(c)?.to_ascii_lowercase().as_str() {
            "discard-before" if !before => before = true,
            "discard-after" if !after => after = true,
            "discard-inner" if !inner => inner = true,
            _ => return None,
        }
    }
    let mut parts = Vec::new();
    if before { parts.push("discard-before"); }
    if after { parts.push("discard-after"); }
    if inner { parts.push("discard-inner"); }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// CSS Flexbox 2 `flex-wrap`: `nowrap | [ [ wrap | wrap-reverse ] || balance ]`.
pub(crate) fn parse_flex_wrap(v: &[Token]) -> Option<(crate::style::FlexWrap, Option<&'static str>)> {
    use crate::style::FlexWrap as F;
    let comps = split_components(v);
    match comps.as_slice() {
        [a] => match comp_ident(a)?.to_ascii_lowercase().as_str() {
            "nowrap" => Some((F::NoWrap, None)),
            "wrap" => Some((F::Wrap, None)),
            "wrap-reverse" => Some((F::WrapReverse, None)),
            "balance" => Some((F::Wrap, Some("balance"))),
            _ => None,
        },
        [a, b] => {
            let (wa, wb) = (comp_ident(a)?.to_ascii_lowercase(), comp_ident(b)?.to_ascii_lowercase());
            match (wa.as_str(), wb.as_str()) {
                ("wrap", "balance") | ("balance", "wrap") => Some((F::Wrap, Some("balance"))),
                ("wrap-reverse", "balance") | ("balance", "wrap-reverse") => Some((F::WrapReverse, Some("wrap-reverse balance"))),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Expands CSS Flexbox 2 `flex-flow` shorthand (including `balance`) into `[FlexDirection, FlexWrap]`.
pub(crate) fn expand_flex_flow(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    use PropId as P;
    let (mut direction, mut dir_idx, mut mode, mut balance) = (None::<&'static str>, None::<usize>, None::<&'static str>, false);
    for (i, c) in comps.iter().enumerate() {
        let Some(w) = comp_ident(c).map(str::to_ascii_lowercase) else { return false };
        match w.as_str() {
            "row" | "row-reverse" | "column" | "column-reverse" if direction.is_none() => {
                direction = Some(match w.as_str() {
                    "row" => "row", "row-reverse" => "row-reverse", "column" => "column", _ => "column-reverse",
                });
                dir_idx = Some(i);
            }
            "nowrap" | "wrap" | "wrap-reverse" if mode.is_none() => {
                mode = Some(match w.as_str() { "nowrap" => "nowrap", "wrap" => "wrap", _ => "wrap-reverse" });
            }
            "balance" if !balance => balance = true,
            _ => return false,
        }
    }
    if (balance && mode == Some("nowrap")) || dir_idx.is_some_and(|i| i != 0 && i + 1 != comps.len()) {
        return false;
    }
    let dir_tok = ident_tok(direction.unwrap_or("row"));
    let wrap_tok = match (mode, balance) {
        (None, false) => ident_tok("nowrap"),
        (Some(m), false) => ident_tok(m),
        (None | Some("wrap"), true) => ident_tok("balance"),
        (Some("wrap-reverse"), true) => vec![Token::Ident("wrap-reverse".into()), Token::Whitespace, Token::Ident("balance".into())],
        _ => return false,
    };
    out.push((P::FlexDirection, dir_tok));
    out.push((P::FlexWrap, wrap_tok));
    true
}

/// Expands CSS Text 4 `white-space` shorthand into `white-space-collapse`,
/// `text-wrap-mode`, and `white-space-trim`.
pub(crate) fn expand_white_space(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    use PropId as P;
    let (collapse, mode, trim_str): (&str, &str, String) = if comps.len() == 1 {
        let Some(w) = comp_ident(comps[0]).map(str::to_ascii_lowercase) else { return false };
        match w.as_str() {
            "normal" => ("collapse", "wrap", "none".to_owned()),
            "pre" => ("preserve", "nowrap", "none".to_owned()),
            "pre-wrap" => ("preserve", "wrap", "none".to_owned()),
            "pre-line" => ("preserve-breaks", "wrap", "none".to_owned()),
            "nowrap" => ("collapse", "nowrap", "none".to_owned()),
            "break-spaces" => ("break-spaces", "wrap", "none".to_owned()),
            "collapse" => ("collapse", "wrap", "none".to_owned()),
            "preserve" => ("preserve", "wrap", "none".to_owned()),
            "preserve-breaks" => ("preserve-breaks", "wrap", "none".to_owned()),
            "wrap" => ("collapse", "wrap", "none".to_owned()),
            "discard-before" | "discard-after" | "discard-inner" => ("collapse", "wrap", w),
            _ => return false,
        }
    } else {
        let (mut col, mut md, mut tb, mut ta, mut ti) = (None, None, false, false, false);
        for c in comps {
            let Some(w) = comp_ident(c).map(str::to_ascii_lowercase) else { return false };
            match w.as_str() {
                "collapse" | "preserve" | "preserve-breaks" | "break-spaces" if col.is_none() => {
                    col = Some(match w.as_str() {
                        "collapse" => "collapse", "preserve" => "preserve",
                        "preserve-breaks" => "preserve-breaks", _ => "break-spaces",
                    });
                }
                "wrap" | "nowrap" if md.is_none() => md = Some(if w == "wrap" { "wrap" } else { "nowrap" }),
                "discard-before" if !tb => tb = true,
                "discard-after" if !ta => ta = true,
                "discard-inner" if !ti => ti = true,
                _ => return false,
            }
        }
        let mut tparts = Vec::new();
        if tb { tparts.push("discard-before"); }
        if ta { tparts.push("discard-after"); }
        if ti { tparts.push("discard-inner"); }
        let ts = if tparts.is_empty() { "none".to_owned() } else { tparts.join(" ") };
        (col.unwrap_or("collapse"), md.unwrap_or("wrap"), ts)
    };
    out.push((P::WhiteSpaceCollapse, ident_tok(collapse)));
    out.push((P::TextWrapMode, ident_tok(mode)));
    let trim_toks: Vec<Token> = trim_str.split(' ').enumerate().flat_map(|(i, s)| {
        let mut v = Vec::new();
        if i > 0 { v.push(Token::Whitespace); }
        v.push(Token::Ident(s.to_owned()));
        v
    }).collect();
    out.push((P::WhiteSpaceTrim, trim_toks));
    true
}

/// Expands CSS Text 4 `text-wrap` shorthand into `text-wrap-mode` + `text-wrap-style`.
pub(crate) fn expand_text_wrap(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    use PropId as P;
    let (mut mode, mut style) = (None, None);
    for c in comps {
        let Some(w) = comp_ident(c).map(str::to_ascii_lowercase) else { return false };
        match w.as_str() {
            "wrap" | "nowrap" if mode.is_none() => mode = Some(if w == "wrap" { "wrap" } else { "nowrap" }),
            "auto" | "balance" | "stable" | "pretty" if style.is_none() => {
                style = Some(match w.as_str() {
                    "auto" => "auto", "balance" => "balance", "stable" => "stable", _ => "pretty",
                });
            }
            _ => return false,
        }
    }
    if mode.is_none() && style.is_none() {
        return false;
    }
    out.push((P::TextWrapMode, ident_tok(mode.unwrap_or("wrap"))));
    out.push((P::TextWrapStyle, ident_tok(style.unwrap_or("auto"))));
    true
}

/// Canonical serialization for `white-space` from `(collapse, mode, trim)`.
pub(crate) fn format_white_space_shorthand(collapse: &str, mode: &str, trim_s: &str) -> String {
    if trim_s == "none" {
        return match (collapse, mode) {
            ("collapse", "wrap") => "normal".to_owned(),
            ("preserve", "nowrap") => "pre".to_owned(),
            ("collapse", "nowrap") => "nowrap".to_owned(),
            ("preserve", "wrap") => "pre-wrap".to_owned(),
            ("preserve-breaks", "wrap") => "pre-line".to_owned(),
            ("break-spaces", "wrap") => "break-spaces".to_owned(),
            _ => format!("{collapse} {mode}"),
        };
    }
    let mut parts = Vec::new();
    if collapse != "collapse" { parts.push(collapse); }
    if mode != "wrap" { parts.push(mode); }
    parts.push(trim_s);
    parts.join(" ")
}

/// Canonical serialization for `text-wrap` from `(mode, style)`.
pub(crate) fn format_text_wrap_shorthand(mode: &str, style: &str) -> String {
    match (mode, style) {
        ("wrap", "auto") => "wrap".to_owned(),
        ("wrap", s) => s.to_owned(),
        ("nowrap", "auto") => "nowrap".to_owned(),
        ("nowrap", s) => format!("nowrap {s}"),
        _ => format!("{mode} {style}"),
    }
}

/// Keeps `InheritedStyle::{white_space, text_wrap}` in sync with the CSS Text 4 longhands.
pub(crate) fn sync_white_space_fields(inh: &mut Arc<InheritedStyle>) {
    let ext = inh.ext.as_deref();
    let col = ext.and_then(|e| e.extra(PropId::WhiteSpaceCollapse)).unwrap_or("collapse");
    let mode = ext.and_then(|e| e.extra(PropId::TextWrapMode)).unwrap_or("wrap");
    let style = ext.and_then(|e| e.extra(PropId::TextWrapStyle)).unwrap_or("auto");
    let ws = match (col, mode) {
        ("collapse", "wrap") => WhiteSpace::Normal,
        ("collapse", "nowrap") => WhiteSpace::NoWrap,
        ("preserve", "nowrap") => WhiteSpace::Pre,
        ("preserve", "wrap") => WhiteSpace::PreWrap,
        ("preserve-breaks", "wrap") => WhiteSpace::PreLine,
        ("break-spaces", "wrap") => WhiteSpace::BreakSpaces,
        ("preserve-breaks", "nowrap") => WhiteSpace::Pre,
        _ => WhiteSpace::Normal,
    };
    let tw = match (mode, style) {
        ("nowrap", _) => TextWrap::NoWrap,
        (_, "balance") => TextWrap::Balance,
        _ => TextWrap::Wrap,
    };
    if inh.white_space != ws || inh.text_wrap != tw {
        let m = Arc::make_mut(inh);
        m.white_space = ws;
        m.text_wrap = tw;
    }
}

fn parse_kw<'a>(v: &[Token], allowed: &'a [&'a str]) -> Option<&'a str> {
    let w = comp_ident(v)?;
    allowed.iter().copied().find(|k| w.eq_ignore_ascii_case(k))
}

impl Builder<'_> {
    /// `white-space-collapse` or `text-wrap-mode` set to its lowercase keyword `w`; the
    /// property's `initial` keyword is stored as no extra.
    pub(crate) fn set_white_space_keyword(&mut self, id: PropId, w: &str, initial: &str) {
        let val = (w != initial).then(|| w.to_owned());
        if val.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.extra(id).is_some()) {
            let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
            e.set_extra(id, val);
            Arc::make_mut(&mut self.inherited).ext = Some(Arc::new(e));
        }
        sync_white_space_fields(&mut self.inherited);
    }

    pub(crate) fn apply_extra_prop(&mut self, id: PropId, v: &[Token]) -> bool {
        use PropId as P;
        let set_box_extra = |bx: &mut BoxStyle, val: Option<String>| {
            if val.is_some() || bx.ext.as_ref().is_some_and(|e| e.extra(id).is_some()) {
                bx.ext.get_or_insert_with(Default::default).set_extra(id, val);
            }
        };
        let set_inh_extra = |inh: &mut Arc<InheritedStyle>, val: Option<String>| {
            if val.is_some() || inh.ext.as_ref().is_some_and(|e| e.extra(id).is_some()) {
                let mut e = inh.ext.as_deref().cloned().unwrap_or_default();
                e.set_extra(id, val);
                Arc::make_mut(inh).ext = Some(Arc::new(e));
            }
        };
        match id {
            P::BackgroundAttachment => {
                let Some(list) = layer_list(v, |c| match c {
                    [one] => parse_kw(one, &["scroll", "fixed", "local"]),
                    _ => None,
                }) else { return false };
                let s = list.join(", ");
                set_box_extra(&mut self.bx, (s != "scroll").then_some(s));
            }
            P::WhiteSpaceCollapse => {
                let Some(w) = parse_kw(v, &["collapse", "discard", "preserve", "preserve-breaks", "break-spaces"]) else { return false };
                self.set_white_space_keyword(id, w, "collapse");
            }
            P::TextWrapMode => {
                let Some(w) = parse_kw(v, &["wrap", "nowrap"]) else { return false };
                self.set_white_space_keyword(id, w, "wrap");
            }
            P::TextWrapStyle => {
                let Some(w) = parse_kw(v, &["auto", "balance", "stable", "pretty"]) else { return false };
                set_inh_extra(&mut self.inherited, (w != "auto").then(|| w.to_owned()));
                sync_white_space_fields(&mut self.inherited);
            }
            P::WhiteSpaceTrim => {
                let Some(s) = parse_white_space_trim(v) else { return false };
                set_box_extra(&mut self.bx, (s != "none").then_some(s));
            }
            P::ReadingFlow => {
                let Some(w) = parse_kw(v, &[
                    "normal", "flex-visual", "flex-flow", "grid-rows", "grid-columns", "grid-order",
                    "source-order", "grid-lanes-flow", "grid-lanes-track", "grid-lanes-order",
                ]) else { return false };
                set_box_extra(&mut self.bx, (w != "normal").then(|| w.to_owned()));
            }
            P::PerspectiveOrigin => {
                let Some(p) = parse_position(&split_components(v), &self.ctx, false) else { return false };
                self.bx.ext.get_or_insert_with(Default::default).perspective_origin = Some(p);
            }
            P::TextJustify => {
                let Some(w) = parse_kw(v, &["auto", "none", "inter-word", "inter-character", "distribute"]) else { return false };
                let canon = if w == "distribute" { "inter-character" } else { w };
                set_inh_extra(&mut self.inherited, (canon != "auto").then(|| canon.to_owned()));
            }
            P::TransformBox => {
                let Some(w) = parse_kw(v, &["content-box", "border-box", "fill-box", "stroke-box", "view-box"]) else { return false };
                set_box_extra(&mut self.bx, (w != "view-box").then(|| w.to_owned()));
            }
            P::ClipRule => {
                let Some(w) = parse_kw(v, &["nonzero", "evenodd"]) else { return false };
                set_inh_extra(&mut self.inherited, (w != "nonzero").then(|| w.to_owned()));
            }
            P::MaskType => {
                let Some(w) = parse_kw(v, &["luminance", "alpha"]) else { return false };
                set_box_extra(&mut self.bx, (w != "luminance").then(|| w.to_owned()));
            }
            P::ColorInterpolationFilters => {
                let Some(w) = parse_kw(v, &["auto", "srgb", "linearrgb"]) else { return false };
                set_inh_extra(&mut self.inherited, (w != "linearrgb").then(|| w.to_owned()));
            }
            P::ImageRendering => {
                let Some(w) = parse_kw(v, &["auto", "smooth", "high-quality", "crisp-edges", "pixelated"]) else { return false };
                set_inh_extra(&mut self.inherited, (w != "auto").then(|| w.to_owned()));
            }
            P::FloodColor | P::LightingColor => {
                let has_cc = contains_currentcolor(v);
                let Some(pc) = self.parse_color_origin(v, false) else { return false };
                let css = pc.serialize_computed();
                let ext = self.bx.ext.get_or_insert_with(Default::default);
                ext.set_extra(id, Some(css));
                ext.set_deferred_color(id, has_cc.then(|| Arc::from(v)));
            }
            _ => {
                let Some(d) = crate::props_ext::def(id) else { return false };
                let cc = ColorCtx { current: self.inherited.color, dark_mode: self.dark_mode };
                let Some(val) = crate::props_ext::parse_computed(d, v, &self.ctx, cc) else { return false };
                let keep = (val.comp != d.initial || id == P::TextAutospace).then_some(val.comp);
                if id.is_inherited() { set_inh_extra(&mut self.inherited, keep) } else { set_box_extra(&mut self.bx, keep) }
            }
        }
        true
    }

    pub(crate) fn copy_extra_prop(&mut self, id: PropId, sb: &BoxStyle, si: &InheritedStyle, inherit: bool) {
        use PropId as P;
        if id.is_inherited() {
            let val = si.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned);
            if val.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.extra(id).is_some()) {
                let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
                e.set_extra(id, val);
                Arc::make_mut(&mut self.inherited).ext = Some(Arc::new(e));
            }
            if matches!(id, P::WhiteSpaceCollapse | P::TextWrapMode | P::TextWrapStyle) {
                sync_white_space_fields(&mut self.inherited);
            }
            return;
        }
        if id == P::PerspectiveOrigin {
            let p = sb.ext.as_ref().and_then(|e| e.perspective_origin.clone());
            if p.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.perspective_origin.is_some()) {
                self.bx.ext.get_or_insert_with(Default::default).perspective_origin = p;
            }
            return;
        }
        if matches!(id, P::FloodColor | P::LightingColor) && inherit {
            if let Some(toks) = sb.ext.as_ref().and_then(|e| e.deferred_color(id)).cloned() {
                let _ = self.apply_extra_prop(id, &toks);
                return;
            }
        }
        let val = sb.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned);
        if val.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.extra(id).is_some()) {
            let ext = self.bx.ext.get_or_insert_with(Default::default);
            ext.set_extra(id, val);
            if matches!(id, P::FloodColor | P::LightingColor) {
                ext.set_deferred_color(id, None);
            }
        }
    }
}

/// Computed-value serialization for all Wave 3 extra properties and the
/// `white-space` / `text-wrap` shorthands.
pub(crate) fn serialize_computed_extra(
    b: &BoxStyle,
    i: &InheritedStyle,
    border_box: Option<Rect>,
    key: &str,
) -> Option<String> {
    use PropId as P;
    let be = |id: PropId, def: &str| b.ext.as_ref().and_then(|e| e.extra(id)).unwrap_or(def).to_owned();
    let ie = |id: PropId, def: &str| i.ext.as_ref().and_then(|e| e.extra(id)).unwrap_or(def).to_owned();
    let px = |v: f32| format!("{}px", if v == 0.0 { 0.0 } else { v });
    Some(match key {
        "background-attachment" => be(P::BackgroundAttachment, "scroll"),
        "white-space-collapse" => ie(P::WhiteSpaceCollapse, "collapse"),
        "text-wrap-mode" => ie(P::TextWrapMode, "wrap"),
        "text-wrap-style" => ie(P::TextWrapStyle, "auto"),
        "white-space-trim" => be(P::WhiteSpaceTrim, "none"),
        "white-space" => format_white_space_shorthand(
            &ie(P::WhiteSpaceCollapse, "collapse"),
            &ie(P::TextWrapMode, "wrap"),
            &be(P::WhiteSpaceTrim, "none"),
        ),
        "text-wrap" => format_text_wrap_shorthand(
            &ie(P::TextWrapMode, "wrap"),
            &ie(P::TextWrapStyle, "auto"),
        ),
        "reading-flow" => be(P::ReadingFlow, "normal"),
        "perspective-origin" => {
            let default = BackgroundPosition { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) };
            let p = b.ext.as_ref().and_then(|e| e.perspective_origin.as_ref()).unwrap_or(&default);
            let (bw, bh) = border_box.map_or((0.0, 0.0), |r| (r.width, r.height));
            format!("{} {}", px(p.x.resolve(bw)), px(p.y.resolve(bh)))
        }
        "text-justify" => ie(P::TextJustify, "auto"),
        "transform-box" => be(P::TransformBox, "view-box"),
        "clip-rule" => ie(P::ClipRule, "nonzero"),
        "mask-type" => be(P::MaskType, "luminance"),
        "flood-color" => b.ext.as_ref().and_then(|e| e.extra(P::FloodColor))
            .map(str::to_owned).unwrap_or_else(|| "rgb(0, 0, 0)".to_owned()),
        "lighting-color" => b.ext.as_ref().and_then(|e| e.extra(P::LightingColor))
            .map(str::to_owned).unwrap_or_else(|| "rgb(255, 255, 255)".to_owned()),
        "color-interpolation-filters" => ie(P::ColorInterpolationFilters, "linearrgb"),
        "image-rendering" => ie(P::ImageRendering, "auto"),
        other => return crate::props_ext::serialize_computed(b, i, other),
    })
}

/// Specified-value canonical serialization for the 15 extra properties + `white-space` + `text-wrap`.
pub(crate) fn serialize_specified_extra(canon: &str, toks: &[Token]) -> Option<String> {
    match canon {
        "background-attachment" => {
            let list: Vec<String> = split_commas(toks)
                .into_iter()
                .map(|p| comp_ident(crate::shorthand::trim(p)).map(str::to_ascii_lowercase))
                .collect::<Option<_>>()?;
            Some(list.join(", "))
        }
        "white-space-collapse" | "text-wrap-mode" | "text-wrap-style"
        | "reading-flow" | "transform-box" | "clip-rule" | "mask-type"
        | "color-interpolation-filters" | "image-rendering" => {
            Some(comp_ident(toks)?.to_ascii_lowercase())
        }
        "text-justify" => {
            let w = comp_ident(toks)?.to_ascii_lowercase();
            Some(if w == "distribute" { "inter-character".to_owned() } else { w })
        }
        "white-space-trim" => parse_white_space_trim(toks),
        "perspective-origin" => ser_position(&split_components(toks), false),
        "flood-color" | "lighting-color" => serialize_specified_color(toks),
        "white-space" => {
            let mut out = Vec::new();
            if !expand_white_space(&split_components(toks), &mut out) || out.len() != 3 {
                return None;
            }
            let c = crate::tokenizer::serialize(&out[0].1);
            let m = crate::tokenizer::serialize(&out[1].1);
            let t = crate::tokenizer::serialize(&out[2].1);
            Some(format_white_space_shorthand(c.trim(), m.trim(), t.trim()))
        }
        "text-wrap" => {
            let mut out = Vec::new();
            if !expand_text_wrap(&split_components(toks), &mut out) || out.len() != 2 {
                return None;
            }
            let m = serialize(&out[0].1);
            let s = serialize(&out[1].1);
            Some(format_text_wrap_shorthand(m.trim(), s.trim()))
        }
        "background" => {
            let mut out = Vec::new();
            if !crate::bg_parse::expand_background(toks, &mut out) || out.len() != 9 {
                return None;
            }
            let vals: Vec<String> = out
                .iter()
                .map(|(id, v)| {
                    let vt = trim(v);
                    crate::cssom_specified::serialize_specified_property(id.name(), vt)
                        .or_else(|| crate::calc_serialize::canonicalize_math_in_tokens(vt))
                        .unwrap_or_else(|| serialize(vt))
                        .trim()
                        .to_owned()
                })
                .collect();
            let s = rebuild_background(&vals);
            (!s.is_empty()).then_some(s)
        }
        "mask" => {
            let mut out = Vec::new();
            if !crate::bg_parse::expand_mask(toks, &mut out) || out.len() != 14 {
                return None;
            }
            let vals: Vec<String> = out
                .iter()
                .map(|(id, v)| {
                    let vt = trim(v);
                    crate::cssom_specified::serialize_specified_property(id.name(), vt)
                        .or_else(|| crate::calc_serialize::canonicalize_math_in_tokens(vt))
                        .unwrap_or_else(|| serialize(vt))
                        .trim()
                        .to_owned()
                })
                .collect();
            let s = crate::mask::rebuild_mask(&vals);
            (!s.is_empty()).then_some(s)
        }
        "content" => {
            let c = single(toks)?;
            let (name, args) = comp_function(c)?;
            if matches!(name.to_ascii_lowercase().as_str(), "image-set" | "-webkit-image-set") {
                serialize_image_set_specified(args)
            } else {
                None
            }
        }
        other => crate::props_ext::serialize_specified(other, toks),
    }
}

fn fmt_res(v: f32) -> String {
    let r = ((v as f64) * 1e6).round() / 1e6;
    if r == 0.0 {
        "0".to_owned()
    } else {
        format!("{r}")
    }
}

/// Serializes `image-set(...)` / `-webkit-image-set(...)` in either specified (`computed = false`)
/// or computed (`computed = true`) CSSOM form (CSS Images 4 §2.2). `keep_current`: see
/// [`crate::gradient_serialize::image_color`].
pub(crate) fn serialize_image_set(args: &[Token], ctx: &LengthCtx, cc: ColorCtx, computed: bool, keep_current: bool) -> Option<String> {
    let parts = split_commas(args);
    let mut items = Vec::with_capacity(parts.len());
    for part in parts {
        let comps = split_components(part);
        let (first, rest) = comps.split_first()?;
        let img_str = if let [Token::String(s)] = *first {
            format!("url({})", serialize(&[Token::String(s.clone())]))
        } else if let Some(request) = crate::url_mod::parse_url_request(first) {
            request.css()
        } else if computed {
            serialize_image_layer_computed(first, ctx, cc, false, keep_current)?
        } else {
            crate::cssom_specified::serialize_specified_property("background-image", first)
                .unwrap_or_else(|| serialize(first).trim().to_owned())
        };
        let (mut res_str, mut type_str) = (None::<String>, None::<String>);
        for opt in rest {
            if let Some((_, fargs)) = comp_function(opt).filter(|(n, _)| n.eq_ignore_ascii_case("type")) {
                let [Token::String(mime)] = trim(fargs) else { return None };
                type_str = Some(format!("type({})", serialize(&[Token::String(mime.clone())])));
            } else if res_str.is_none() {
                res_str = Some(if computed {
                    let r = crate::calc::parse_resolution(opt, ctx)?.max(0.0);
                    format!("{}dppx", fmt_res(r))
                } else if let [Token::Dimension { value, unit, .. }] = *opt {
                    format!("{}{}", fmt_res(*value), unit.to_ascii_lowercase())
                } else if let Some(s) = crate::calc_serialize::serialize_math_fn(opt) {
                    s
                } else {
                    serialize(opt).trim().to_owned()
                });
            } else {
                return None;
            }
        }
        let res = res_str.unwrap_or_else(|| if computed { "1dppx".to_owned() } else { "1x".to_owned() });
        items.push(match type_str {
            Some(t) => format!("{img_str} {res} {t}"),
            None => format!("{img_str} {res}"),
        });
    }
    Some(format!("image-set({})", items.join(", ")))
}

pub(crate) fn serialize_image_set_specified(args: &[Token]) -> Option<String> {
    serialize_image_set(args, &LengthCtx::default(), ColorCtx { current: Color::BLACK, dark_mode: false }, false, false)
}

/// Returns a computed CSS string for `background-image` / `mask-image` when any layer uses
/// `image-set()`, `image()`, `light-dark()`, `cross-fade()`, or a gradient (preserving exact
/// CSS Images 4 `<color-interpolation-method>`, wide-gamut stops, and corner keywords).
pub(crate) fn serialize_bg_images_computed(v: &[Token], ctx: &LengthCtx, cc: ColorCtx) -> Option<String> {
    images_computed(v, ctx, cc, false, false)
}

/// The computed text of an image value with any of the functions above, even
/// where it matches the typed `background-image` serialization: for longhands
/// that store only text (`list-style-image`, `border-image-source`). With
/// `keep_current`, each color whose picked scheme branch keeps a `currentcolor`
/// stays specified in it, for the element that reads the image to resolve
/// with this function again, its own color and a default length context.
pub(crate) fn serialize_images_computed(v: &[Token], ctx: &LengthCtx, cc: ColorCtx, keep_current: bool) -> Option<String> {
    images_computed(v, ctx, cc, true, keep_current)
}

fn images_computed(v: &[Token], ctx: &LengthCtx, cc: ColorCtx, force: bool, keep_current: bool) -> Option<String> {
    let has_special = v.iter().any(|t| {
        matches!(t, Token::Function(n) if {
            let ln = n.to_ascii_lowercase();
            matches!(ln.as_str(), "image-set" | "-webkit-image-set" | "image" | "light-dark" | "cross-fade" | "filter")
                || ln.ends_with("-gradient")
        })
    });
    let has_modifiers = || split_commas(v).into_iter()
        .any(|layer| crate::url_mod::parse_url_request(layer).is_some_and(|r| r.has_modifiers()));
    if !has_special && !has_modifiers() {
        return None;
    }
    let mut needs_override = false;
    let mut out = Vec::new();
    for layer in split_commas(v) {
        let (s, overridden) = serialize_image_layer_computed_flag(trim(layer), ctx, cc, false, keep_current)?;
        needs_override |= overridden;
        out.push(s);
    }
    (needs_override || force).then(|| out.join(", "))
}

pub(crate) fn serialize_image_layer_computed(lt: &[Token], ctx: &LengthCtx, cc: ColorCtx, in_light_dark: bool, keep_current: bool) -> Option<String> {
    serialize_image_layer_computed_flag(lt, ctx, cc, in_light_dark, keep_current).map(|(s, _)| s)
}

fn serialize_image_layer_computed_flag(
    lt: &[Token],
    ctx: &LengthCtx,
    cc: ColorCtx,
    in_light_dark: bool,
    keep_current: bool,
) -> Option<(String, bool)> {
    if in_light_dark && crate::shorthand::ident_in(lt, &["none"]) {
        return Some(("image(rgba(0, 0, 0, 0))".to_owned(), true));
    }
    if let Some((name, args)) = comp_function(lt) {
        let ln = name.to_ascii_lowercase();
        if ln == "light-dark" {
            let parts = split_commas(args);
            let [light, dark] = parts.as_slice() else { return None };
            let (lc, dc) = (split_components(light), split_components(dark));
            let ([l], [d]) = (lc.as_slice(), dc.as_slice()) else { return None };
            crate::bg_parse::parse_image(lt, ctx, cc)?;
            let chosen = if cc.dark_mode { d } else { l };
            return serialize_image_layer_computed_flag(chosen, ctx, cc, true, keep_current).map(|(s, _)| (s, true));
        }
        if matches!(ln.as_str(), "image-set" | "-webkit-image-set") {
            return serialize_image_set(args, ctx, cc, true, keep_current).map(|s| (s, true));
        }
        if ln == "image" {
            return serialize_image_fn_computed(args, ctx, cc, keep_current).map(|s| (s, true));
        }
        if ln == "cross-fade" {
            return crate::gradient_serialize::serialize_cross_fade(args, ctx, cc, None, true, keep_current).map(|s| (s, true));
        }
        if ln == "filter" {
            crate::bg_parse::parse_image(lt, ctx, cc)?;
            let (inner, (list, with_url)) = crate::bg_parse::filter_image_parts(args, ctx, cc.current)?;
            let image = match inner {
                [Token::String(_)] => serialize(inner),
                other => serialize_image_layer_computed(other, ctx, cc, false, keep_current)?,
            };
            let list = with_url.unwrap_or_else(|| crate::cssom_serialize_fx::filters(&list));
            return Some((format!("filter({image}, {list})"), true));
        }
        if ln.ends_with("-gradient") {
            let s = crate::gradient_serialize::serialize_gradient_computed(&ln, args, ctx, cc, None, keep_current)?;
            let fallback = crate::bg_parse::parse_image(lt, ctx, cc).map(|img| crate::cssom_serialize::image(&img));
            let overridden = fallback.as_deref() != Some(s.as_str());
            return Some((s, overridden));
        }
    }
    if let Some(request) = crate::url_mod::parse_url_request(lt).filter(|r| r.has_modifiers()) {
        return Some((request.css(), true));
    }
    let img = crate::bg_parse::parse_image(lt, ctx, cc)?;
    Some((crate::cssom_serialize::image(&img), false))
}

pub(crate) fn serialize_image_fn_computed(args: &[Token], ctx: &LengthCtx, cc: ColorCtx, keep_current: bool) -> Option<String> {
    let parts = split_commas(args);
    let mut items = Vec::with_capacity(parts.len());
    for (idx, part) in parts.iter().enumerate() {
        let comps = split_components(part);
        let last = idx + 1 == parts.len();
        match comps.as_slice() {
            [one] if last && parse_parsed_color(one, cc).is_some() => {
                items.push(crate::gradient_serialize::image_color(one, cc, None, keep_current)?.0);
            }
            [[Token::String(s)]] => {
                items.push(format!("url({})", serialize(&[Token::String(s.clone())])));
            }
            [one] => {
                items.push(serialize_image_layer_computed(one, ctx, cc, false, keep_current)?);
            }
            _ => return None,
        }
    }
    Some(format!("image({})", items.join(", ")))
}

/// Compute a single replacement image. A URL may carry a string-only alternative.
pub(crate) fn parse_content_image_set(v: &[Token], ctx: &LengthCtx, cc: ColorCtx) -> Option<String> {
    let parts = split_components(v);
    let (&c, alt) = parts.split_first()?;
    if matches!(c, [Token::Url(_)]) || comp_function(c).is_some_and(|(name, args)|
        (name.eq_ignore_ascii_case("url") || name.eq_ignore_ascii_case("src")) && matches!(trim(args), [Token::String(_)])) {
        if alt.is_empty() || matches!(alt, [[Token::Delim('/')], strings @ ..] if !strings.is_empty()
            && strings.iter().all(|s| matches!(*s, [Token::String(_)]))) {
            return serialize_image_layer_computed(c, ctx, cc, false, false);
        }
        return None;
    }
    if !alt.is_empty() { return None; }
    let (name, args) = comp_function(c)?;
    if name.eq_ignore_ascii_case("light-dark") {
        return serialize_image_layer_computed(c, ctx, cc, false, false);
    }
    if !matches!(name.to_ascii_lowercase().as_str(), "image-set" | "-webkit-image-set") {
        return None;
    }
    crate::bg_parse::parse_image(c, ctx, cc)?;
    serialize_image_set(args, ctx, cc, true, false)
}

fn split_layer_strings(s: &str) -> Vec<String> {
    let toks = tokenize(s);
    split_commas(&toks).into_iter().map(|p| serialize(trim(p)).trim().to_owned()).collect()
}

/// Reconstructs the canonical `background` shorthand from its 9 longhands:
/// `[color, image, position-x, position-y, size, repeat, attachment, origin, clip]`.
pub(crate) fn rebuild_background(values: &[String]) -> String {
    let wide = ["inherit", "initial", "unset", "revert", "revert-layer", "revert-rule"];
    if values.len() != 9 || values.iter().any(|v| wide.iter().any(|k| v.eq_ignore_ascii_case(k))) {
        return String::new();
    }
    let color = values[0].trim();
    let imgs = split_layer_strings(&values[1]);
    let paired = crate::cssom_specified_fx::pair_position_axes(&values[2], &values[3]);
    if paired.is_empty() {
        return String::new();
    }
    let poss = split_layer_strings(&paired);
    let sizes = split_layer_strings(&values[4]);
    let reps = split_layer_strings(&values[5]);
    let atts = split_layer_strings(&values[6]);
    let origs = split_layer_strings(&values[7]);
    let clips = split_layer_strings(&values[8]);
    let n = imgs.len();
    if n == 0 || poss.len() != n || sizes.len() != n || reps.len() != n || atts.len() != n || origs.len() != n || clips.len() != n {
        return String::new();
    }
    let mut layers = Vec::with_capacity(n);
    for i in 0..n {
        let mut parts: Vec<String> = Vec::new();
        if imgs[i] != "none" {
            parts.push(imgs[i].clone());
        }
        let has_pos = poss[i] != "0% 0%";
        let has_size = sizes[i] != "auto" && sizes[i] != "auto auto";
        if has_size {
            parts.push(format!("{} / {}", poss[i], sizes[i]));
        } else if has_pos {
            parts.push(poss[i].clone());
        }
        if reps[i] != "repeat" {
            parts.push(reps[i].clone());
        }
        if atts[i] != "scroll" {
            parts.push(atts[i].clone());
        }
        let (o, c) = (origs[i].as_str(), clips[i].as_str());
        if o == "padding-box" && c == "border-box" {
            // initial pair: omit both
        } else if matches!(c, "border-area" | "border-area text") {
            if o == "border-box" {
                parts.push(c.to_owned());
            } else {
                parts.push(format!("{o} {c}"));
            }
        } else if o == c {
            parts.push(o.to_owned());
        } else {
            parts.push(format!("{o} {c}"));
        }
        if i + 1 == n && color != "transparent" {
            parts.push(color.to_owned());
        }
        if parts.is_empty() {
            parts.push("none".to_owned());
        }
        layers.push(parts.join(" "));
    }
    layers.join(", ")
}

#[cfg(test)]
#[test]
fn content_url_parses_as_replacement() {
    let computed = |value: &str| {
        let css = crate::parse_inline_style(&format!("content:{value}"));
        let style = crate::StyleEngine::new().compute_style(crate::ua::tests::El("div"), None, &css, Default::default());
        crate::ua::tests::read(&style, "content")
    };
    for css in ["url(a.png)", r#"url(a.png) / "alt""#, r#"src("a.png") / "one" "two""#] {
        assert_eq!(computed(css), r#"url("a.png")"#, "{css}");
    }
    for css in [r#""x" url(a.png)"#, "url(a.png) /", "url(a.png) / 42px", "url(a.png) / counter(i)"] {
        assert_eq!(computed(css), "normal", "{css}");
    }
    assert_eq!(computed(r#"image-set("a.png" 1x)"#), r#"image-set(url("a.png") 1dppx)"#);
    let attr = "url(a.png) / attr(x)";
    let cc = ColorCtx { current: makepad_web_types::Color::BLACK, dark_mode: false };
    assert!(parse_content_image_set(&tokenize(attr), &Default::default(), cc).is_none());
}
