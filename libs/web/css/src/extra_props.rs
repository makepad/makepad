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
use crate::color_rcs::contains_currentcolor;
use crate::color_serialize::serialize_specified_color;
use crate::cssom_specified::ser_position;
use crate::prop_id::PropId;
use crate::props_ext::{any_order, join_keywords};
use crate::shorthand::{ident_in, ident_tok, keyword_in, keyword_pair, keyword_tokens, single, trim, Builder, Longhand};
use crate::style::{BoxStyle, FlexWrap, InheritedStyle, TextWrap, WhiteSpace};
use crate::tokenizer::{quoted_function, serialize, tokenize, Token};
use crate::values::{comp_function, comp_ident, comma_items, split_commas, split_components, LengthCtx, LengthPercentage};
use makepad_web_types::Rect;
use std::sync::Arc;

const COLLAPSE: &[&str] = &["collapse", "discard", "preserve", "preserve-breaks", "preserve-spaces", "break-spaces"];
const WRAP_MODE: &[&str] = &["wrap", "nowrap"];
const WRAP_STYLE: &[&str] = &["auto", "balance", "stable", "pretty"];
const TRIM: [&[&str]; 3] = [&["discard-before"], &["discard-after"], &["discard-inner"]];

impl PropId {
    /// Extra longhands that accept a single keyword. The first is the
    /// initial value, so the common case needs no sparse storage.
    pub(crate) fn extra_keywords(self) -> &'static [&'static str] {
        use PropId as P;
        match self {
            P::WhiteSpaceCollapse => COLLAPSE,
            P::TextWrapMode => WRAP_MODE,
            P::TextWrapStyle => WRAP_STYLE,
            P::ReadingFlow => &[
                "normal", "flex-visual", "flex-flow", "grid-rows", "grid-columns", "grid-order",
                "source-order", "grid-lanes-flow", "grid-lanes-track", "grid-lanes-order",
            ],
            P::TextJustify => &["auto", "none", "inter-word", "inter-character", "distribute"],
            P::TransformBox => &["view-box", "content-box", "border-box", "fill-box", "stroke-box"],
            P::ClipRule => &["nonzero", "evenodd"],
            P::MaskType => &["luminance", "alpha"],
            P::ColorInterpolationFilters => &["linearrgb", "auto", "srgb"],
            P::ImageRendering => &["auto", "smooth", "high-quality", "crisp-edges", "pixelated"],
            _ => &[],
        }
    }
}

pub(crate) fn is_extra_prop(id: PropId) -> bool {
    use PropId as P;
    matches!(id, P::BackgroundAttachment | P::WhiteSpaceTrim | P::PerspectiveOrigin | P::FloodColor | P::LightingColor)
        || !id.extra_keywords().is_empty() || crate::props_ext::def(id).is_some()
}

fn parse_white_space_trim(v: &[Token]) -> Option<String> {
    if ident_in(v, &["none"]) {
        return Some("none".to_owned());
    }
    let parts = any_order(crate::values::components(v), &TRIM)?;
    parts.iter().any(Option::is_some).then(|| join_keywords(parts))
}

/// CSS Flexbox 2: balance implies wrap and can combine with wrap-reverse.
pub(crate) fn parse_flex_wrap(c: &[&[Token]]) -> Option<(FlexWrap, Option<&'static str>)> {
    use FlexWrap as F;
    Some(match c {
        [one] if ident_in(one, &["balance"]) => (F::Wrap, Some("balance")),
        [one] => (crate::shorthand::kw(one, crate::prepared_fast::FLEX_WRAP)?, None),
        pair if keyword_pair(pair, "wrap", "balance") => (F::Wrap, Some("balance")),
        pair if keyword_pair(pair, "wrap-reverse", "balance") => (F::WrapReverse, Some("wrap-reverse balance")),
        _ => return None,
    })
}

pub(crate) fn flex_wrap_css(mode: FlexWrap, extra: Option<&str>) -> &str {
    extra.unwrap_or(match mode {
        FlexWrap::NoWrap => "nowrap",
        FlexWrap::Wrap => "wrap",
        FlexWrap::WrapReverse => "wrap-reverse",
    })
}

/// The direction can precede or follow a complete wrap value.
pub(crate) fn flex_flow(comps: &[&[Token]]) -> Option<(&'static str, &'static str)> {
    let direction = |c: &&[Token]| {
        let w = comp_ident(c)?;
        crate::prepared_fast::FLEX_DIRECTION.iter().find(|(k, _)| w.eq_ignore_ascii_case(k)).map(|&(k, _)| k)
    };
    let (dir, wrap) = if let Some(d) = comps.first().and_then(direction) {
        (d, &comps[1..])
    } else if let Some(d) = comps.last().and_then(direction) {
        (d, &comps[..comps.len() - 1])
    } else {
        ("row", comps)
    };
    if wrap.is_empty() { return Some((dir, "nowrap")); }
    let (mode, extra) = parse_flex_wrap(wrap)?;
    Some((dir, flex_wrap_css(mode, extra)))
}

pub(crate) fn expand_flex_flow(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    let Some((direction, wrap)) = flex_flow(comps) else { return false };
    out.push((PropId::FlexDirection, ident_tok(direction)));
    out.push((PropId::FlexWrap, keyword_tokens(wrap)));
    true
}

pub(crate) fn format_flex_flow(direction: &str, wrap: &str) -> String {
    match (direction, wrap) {
        (d, "nowrap") => d.to_owned(),
        ("row", w) => w.to_owned(),
        (d, w) => format!("{d} {w}"),
    }
}

/// Single-keyword forms shared by shorthand parsing and serialization.
const WHITE_SPACE: &[(&str, &str, &str)] = &[
    ("normal", "collapse", "wrap"),
    ("pre", "preserve", "nowrap"),
    ("nowrap", "collapse", "nowrap"),
    ("pre-wrap", "preserve", "wrap"),
    ("pre-line", "preserve-breaks", "wrap"),
    ("preserve-spaces", "preserve-spaces", "wrap"),
    ("break-spaces", "break-spaces", "wrap"),
];

fn white_space(c: &[&[Token]]) -> Option<(&'static str, &'static str, String)> {
    if let [one] = c {
        let w = comp_ident(one)?;
        if let Some(&(_, collapse, mode)) = WHITE_SPACE.iter().find(|(name, ..)| w.eq_ignore_ascii_case(name)) {
            return Some((collapse, mode, "none".into()));
        }
    }
    let [collapse, mode, before, after, inner] = any_order(c, &[COLLAPSE, WRAP_MODE, TRIM[0], TRIM[1], TRIM[2]])?;
    // The collapse longhand accepts discard, but the shorthand does not.
    if collapse == Some("discard") { return None; }
    let trim = join_keywords([before, after, inner]);
    let trim = if trim.is_empty() { "none".into() } else { trim };
    Some((collapse.unwrap_or(COLLAPSE[0]), mode.unwrap_or(WRAP_MODE[0]), trim))
}

pub(crate) fn expand_white_space(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    let Some((collapse, mode, trim)) = white_space(comps) else { return false };
    out.push((PropId::WhiteSpaceCollapse, ident_tok(collapse)));
    out.push((PropId::TextWrapMode, ident_tok(mode)));
    out.push((PropId::WhiteSpaceTrim, keyword_tokens(&trim)));
    true
}

fn text_wrap(c: &[&[Token]]) -> Option<(&'static str, &'static str)> {
    c.first()?;
    let [mode, style] = any_order(c, &[WRAP_MODE, WRAP_STYLE])?;
    Some((mode.unwrap_or(WRAP_MODE[0]), style.unwrap_or(WRAP_STYLE[0])))
}

pub(crate) fn expand_text_wrap(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    let Some((mode, style)) = text_wrap(comps) else { return false };
    out.push((PropId::TextWrapMode, ident_tok(mode)));
    out.push((PropId::TextWrapStyle, ident_tok(style)));
    true
}

/// Canonical serialization for `white-space` from `(collapse, mode, trim)`.
pub(crate) fn format_white_space_shorthand(collapse: &str, mode: &str, trim_s: &str) -> String {
    if trim_s == "none" {
        return WHITE_SPACE.iter().find(|(_, c, m)| *c == collapse && *m == mode)
            .map_or_else(|| format!("{collapse} {mode}"), |(name, ..)| (*name).to_owned());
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
        ("preserve" | "preserve-spaces", "nowrap") => WhiteSpace::Pre,
        ("preserve" | "preserve-spaces", "wrap") => WhiteSpace::PreWrap,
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

impl Builder<'_> {
    pub(crate) fn set_extra_keyword(&mut self, id: PropId, word: &str) {
        use PropId as P;
        let word = if id == P::TextJustify && word == "distribute" { "inter-character" } else { word };
        let value = (word != id.extra_keywords()[0]).then(|| word.to_owned());
        if id.is_inherited() {
            self.set_inh_extra(id, value);
            if matches!(id, P::WhiteSpaceCollapse | P::TextWrapMode | P::TextWrapStyle) {
                sync_white_space_fields(&mut self.inherited);
            }
        } else {
            self.bx.set_extra(id, value);
        }
    }

    pub(crate) fn apply_extra_prop(&mut self, id: PropId, v: &[Token]) -> bool {
        use PropId as P;
        let keywords = id.extra_keywords();
        if !keywords.is_empty() {
            let Some(word) = keyword_in(v, keywords) else { return false };
            self.set_extra_keyword(id, word);
            return true;
        }
        match id {
            P::BackgroundAttachment => {
                let Some(list) = layer_list(v, |c| match c {
                    [one] => keyword_in(one, &["scroll", "fixed", "local"]),
                    _ => None,
                }) else { return false };
                let s = list.join(", ");
                self.bx.set_extra(id, (s != "scroll").then_some(s));
            }
            P::WhiteSpaceTrim => {
                let Some(s) = parse_white_space_trim(v) else { return false };
                self.bx.set_extra(id, (s != "none").then_some(s));
            }
            P::PerspectiveOrigin => {
                let Some(p) = parse_position(&split_components(v), &self.ctx, false) else { return false };
                self.bx.ext.get_or_insert_with(Default::default).perspective_origin = Some(p);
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
                let parsed = match id {
                    P::ColumnRuleWidth | P::RowRuleWidth => crate::gaps_props::computed_widths(v, self),
                    _ => crate::props_ext::parse_computed(d, v, &self.ctx, cc),
                };
                let Some(val) = parsed else { return false };
                if crate::shadow_props::COMPONENTS.contains(&id) {
                    self.set_shadow_component(id, val.comp);
                    return true;
                }
                let val = if id == P::TextEmphasisStyle {
                    let vertical = self.inherited.writing_mode().is_vertical();
                    crate::decor_props::computed_emphasis_shape(val.comp, vertical)
                } else {
                    val.comp
                };
                if id == P::Appearance {
                    self.bx.paint_mut().appearance_none = matches!(val.as_str(), "none" | "base" | "base-select");
                }
                let keep = (val != d.initial || id == P::TextAutospace).then_some(val);
                crate::svg_props::override_vertical(&mut self.bx, id);
                if id.is_inherited() { self.set_inh_extra(id, keep) } else { self.bx.set_extra(id, keep) }
            }
        }
        true
    }

    pub(crate) fn copy_extra_prop(&mut self, id: PropId, sb: &BoxStyle, si: &InheritedStyle, inherit: bool) {
        use PropId as P;
        if id.is_inherited() {
            self.copy_inh_extra(id, si);
            if matches!(id, P::WhiteSpaceCollapse | P::TextWrapMode | P::TextWrapStyle) {
                sync_white_space_fields(&mut self.inherited);
            }
            return;
        }
        if crate::shadow_props::COMPONENTS.contains(&id) {
            let css = crate::shadow_props::component(sb, id)
                .unwrap_or_else(|| crate::props_ext::def(id).unwrap().initial.to_owned());
            self.set_shadow_component(id, css);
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
        let val = if matches!(id, P::BaselineShift | P::AlignmentBaseline) {
            crate::svg_props::override_vertical(&mut self.bx, id);
            let component = crate::svg_props::vertical_component(sb, id);
            (component != crate::props_ext::def(id).unwrap().initial).then_some(component)
        } else {
            sb.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned)
        };
        if id == P::Appearance {
            self.bx.paint_mut().appearance_none = matches!(val.as_deref(), None | Some("base" | "base-select"));
        }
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
    let stored = |id: PropId| {
        if id.is_inherited() {
            i.ext.as_ref().and_then(|e| e.extra(id))
        } else {
            b.ext.as_ref().and_then(|e| e.extra(id))
        }
    };
    let keyword = |id: PropId| stored(id).unwrap_or_else(|| id.extra_keywords()[0]);
    let px = |v: f32| format!("{}px", if v == 0.0 { 0.0 } else { v });
    Some(match key {
        "background-attachment" => stored(P::BackgroundAttachment).unwrap_or("scroll").to_owned(),
        "white-space-collapse" | "text-wrap-mode" | "text-wrap-style" | "reading-flow" | "text-justify"
        | "transform-box" | "clip-rule" | "mask-type" | "color-interpolation-filters" | "image-rendering" => {
            keyword(P::from_name(key)?).to_owned()
        }
        "white-space-trim" => stored(P::WhiteSpaceTrim).unwrap_or("none").to_owned(),
        "white-space" => format_white_space_shorthand(
            keyword(P::WhiteSpaceCollapse), keyword(P::TextWrapMode), stored(P::WhiteSpaceTrim).unwrap_or("none"),
        ),
        "text-wrap" => format_text_wrap_shorthand(keyword(P::TextWrapMode), keyword(P::TextWrapStyle)),
        "perspective-origin" => {
            let default = BackgroundPosition { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) };
            let p = b.ext.as_ref().and_then(|e| e.perspective_origin.as_ref()).unwrap_or(&default);
            let (bw, bh) = border_box.map_or((0.0, 0.0), |r| (r.width, r.height));
            format!("{} {}", px(p.x.resolve(bw)), px(p.y.resolve(bh)))
        }
        "flood-color" => stored(P::FloodColor).unwrap_or("rgb(0, 0, 0)").to_owned(),
        "lighting-color" => stored(P::LightingColor).unwrap_or("rgb(255, 255, 255)").to_owned(),
        other => return crate::props_ext::serialize_computed(b, i, other),
    })
}

/// Specified-value canonical serialization for the 15 extra properties + `white-space` + `text-wrap`.
pub(crate) fn serialize_specified_extra(canon: &str, toks: &[Token]) -> Option<String> {
    match canon {
        "background-attachment" => {
            let list: Vec<String> = comma_items(toks)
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
            let (collapse, mode, trim) = white_space(&split_components(toks))?;
            Some(format_white_space_shorthand(collapse, mode, &trim))
        }
        "text-wrap" => {
            let (mode, style) = text_wrap(&split_components(toks))?;
            Some(format_text_wrap_shorthand(mode, style))
        }
        "background" | "mask" => {
            let mut out = Vec::new();
            crate::bg_parse::expand_layers(toks, canon == "mask", &mut out)?;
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
            let s = rebuild_layers(canon, &vals);
            (!s.is_empty()).then_some(s)
        }
        "content" => crate::counters::parse_content(toks, &Default::default(), None)?.css,
        "quotes" if comp_ident(toks).is_some() => Some(comp_ident(toks)?.to_ascii_lowercase()),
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
            quoted_function("url", s)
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
                type_str = Some(quoted_function("type", mime));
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
            matches!(ln.as_str(), "light-dark" | "filter") || crate::gradient_serialize::ImageCss::handles(&ln)
        })
    });
    let has_modifiers = || comma_items(v)
        .any(|layer| crate::url_mod::parse_url_request(layer).is_some_and(|r| r.has_modifiers()));
    if !has_special && !has_modifiers() {
        return None;
    }
    let mut needs_override = false;
    let mut out = Vec::new();
    for layer in comma_items(v) {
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
            crate::bg_parse::parse_image(lt, ctx, cc)?;
            let chosen = crate::values::only_component(if cc.dark_mode { dark } else { light })?;
            return serialize_image_layer_computed_flag(chosen, ctx, cc, true, keep_current).map(|(s, _)| (s, true));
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
        if crate::gradient_serialize::ImageCss::handles(&ln) {
            let css = crate::gradient_serialize::ImageCss::computed(ctx, cc, keep_current);
            let text = css.function(&ln, args, 0)?;
            let overridden = !ln.ends_with("-gradient") || crate::bg_parse::parse_image(lt, ctx, cc)
                .is_none_or(|img| crate::cssom_serialize::image(&img) != text);
            return Some((text, overridden));
        }
    }
    if let Some(request) = crate::url_mod::parse_url_request(lt).filter(|r| r.has_modifiers()) {
        return Some((request.css(), true));
    }
    let img = crate::bg_parse::parse_image(lt, ctx, cc)?;
    Some((crate::cssom_serialize::image(&img), false))
}

pub(crate) fn serialize_image_fn_computed(args: &[Token], ctx: &LengthCtx, cc: ColorCtx, keep_current: bool) -> Option<String> {
    let mut parts = comma_items(args).peekable();
    let mut items = Vec::new();
    while let Some(part) = parts.next() {
        let one = crate::values::only_component(part)?;
        if parts.peek().is_none() {
            if let Some((color, _)) = crate::gradient_serialize::image_color(one, cc, keep_current) {
                items.push(color);
                break;
            }
        }
        items.push(match one {
            [Token::String(_)] => format!("url({})", serialize(one)),
            _ => serialize_image_layer_computed(one, ctx, cc, false, keep_current)?,
        });
    }
    Some(format!("image({})", items.join(", ")))
}

/// Compute a single image in a generated content list.
pub(crate) fn parse_content_image_set(v: &[Token], ctx: &LengthCtx, cc: ColorCtx) -> Option<String> {
    let c = single(v)?;
    if comp_function(c).is_some_and(|(n, _)| matches!(n.to_ascii_lowercase().as_str(), "image-set" | "-webkit-image-set")) {
        crate::bg_parse::parse_image(c, ctx, cc)?;
    }
    serialize_image_layer_computed(c, ctx, cc, false, false)
}

pub(crate) fn split_layer_strings(s: &str) -> Vec<String> {
    let toks = tokenize(s);
    comma_items(&toks).map(|p| serialize(trim(p)).trim().to_owned()).collect()
}

/// Background and mask shorthands need equally long lists for every layer.
/// The background color is last. A mask can only reset its border to the initial values.
pub(crate) fn rebuild_layers(name: &str, values: &[String]) -> String {
    enum Extras<'a> {
        Background { color: &'a str, attachments: Vec<String> },
        Mask { composites: Vec<String>, modes: Vec<String> },
    }

    if values.iter().any(|v| crate::shorthand::is_css_wide(v)) {
        return String::new();
    }
    let paired;
    let (common, extras) = match (name, values) {
        ("background", [color, image, x, y, size, repeat, attachment, origin, clip]) => {
            paired = crate::cssom_specified_fx::pair_position_axes(x, y);
            if paired.is_empty() { return String::new(); }
            let extras = Extras::Background { color: color.trim(), attachments: split_layer_strings(attachment) };
            ([image, &paired, size, repeat, origin, clip], extras)
        }
        ("mask", [image, position, size, repeat, origin, clip, composite, mode, border @ ..])
            if *border == crate::mask_border::INITIAL => {
            let extras = Extras::Mask { composites: split_layer_strings(composite), modes: split_layer_strings(mode) };
            ([image, position, size, repeat, origin, clip], extras)
        }
        _ => return String::new(),
    };
    let columns = common.map(|s| split_layer_strings(s));
    let n = columns[0].len();
    let aligned = match &extras {
        Extras::Background { attachments, .. } => attachments.len() == n,
        Extras::Mask { composites, modes } => composites.len() == n && modes.len() == n,
    };
    if !aligned || columns.iter().any(|column| column.len() != n) {
        return String::new();
    }

    let mut out = String::new();
    for i in 0..n {
        let [image, pos, size, repeat, origin, clip] = columns.each_ref().map(|column| column[i].as_str());
        if i > 0 { out.push_str(", "); }
        let mut empty = true;
        let mut push = |part: &str| {
            if !empty { out.push(' '); }
            out.push_str(part);
            empty = false;
        };
        if image != "none" { push(image); }
        if !matches!(size, "auto" | "auto auto") {
            push(pos);
            push("/");
            push(size);
        } else if pos != "0% 0%" {
            push(pos);
        }
        if repeat != "repeat" { push(repeat); }
        let (initial_origin, single_clip) = match &extras {
            Extras::Background { attachments, .. } => {
                if attachments[i] != "scroll" { push(&attachments[i]); }
                let implied = if matches!(clip, "border-area" | "border-area text") { "border-box" } else { clip };
                ("padding-box", origin == implied)
            }
            Extras::Mask { .. } => ("border-box", origin == clip || (origin == "border-box" && clip == "no-clip")),
        };
        if origin != initial_origin || clip != "border-box" {
            if !single_clip { push(origin); }
            push(clip);
        }
        match &extras {
            Extras::Background { color, .. } => {
                if i + 1 == n && *color != "transparent" { push(color); }
            }
            Extras::Mask { composites, modes } => {
                if composites[i] != "add" { push(&composites[i]); }
                if modes[i] != "match-source" { push(&modes[i]); }
            }
        }
        if empty { out.push_str("none"); }
    }
    out
}

#[cfg(test)]
#[test]
fn white_space_and_wrap_preserve_aliases_and_exclusive_groups() {
    use crate::cssom::{get_inline_property, validate_declaration};
    for &(alias, collapse, mode) in WHITE_SPACE {
        let css = format!("white-space:{alias}");
        assert_eq!(get_inline_property(&css, "white-space-collapse"), collapse);
        assert_eq!(get_inline_property(&css, "text-wrap-mode"), mode);
        assert_eq!(get_inline_property(&css, "white-space"), alias);
    }
    let css = "white-space:discard-inner nowrap discard-before preserve";
    assert_eq!(get_inline_property(css, "white-space"), "preserve nowrap discard-before discard-inner");
    assert_eq!(get_inline_property("text-wrap:balance NOWRAP", "text-wrap"), "nowrap balance");
    assert!(validate_declaration("white-space-collapse", "discard").is_some());
    assert_eq!(get_inline_property("flex-flow: balance wrap-reverse column", "flex-flow"), "column wrap-reverse balance");
    assert_eq!(get_inline_property("flex-flow: row wrap balance", "flex-flow"), "balance");
    assert!(validate_declaration("flex-flow", "wrap row balance").is_none());
    assert!(validate_declaration("flex-flow", "nowrap balance").is_none());
    for invalid in ["discard", "pre-line wrap", "discard-after discard-after", "nowrap wrap"] {
        assert!(validate_declaration("white-space", invalid).is_none());
    }
}

#[cfg(test)]
#[test]
fn layer_shorthands_keep_box_defaults_and_match_lists() {
    let mut bg = [
        "red", "linear-gradient(red, blue), none", "0%, 0%", "0%, 0%", "auto, cover",
        "repeat, repeat", "scroll, fixed", "padding-box, border-box", "border-box, border-area text",
    ].map(str::to_owned);
    assert_eq!(rebuild_layers("background", &bg), "linear-gradient(red, blue), 0% 0% / cover fixed border-area text red");
    bg[3] = "0%".to_owned();
    assert_eq!(rebuild_layers("background", &bg), "");

    let mut mask = [
        "none, none", "0% 0%, 0% 0%", "auto, auto auto", "repeat, repeat", "border-box, content-box",
        "border-box, no-clip", "add, exclude", "match-source, luminance",
    ].map(str::to_owned).to_vec();
    mask.extend(crate::mask_border::INITIAL.map(str::to_owned));
    assert_eq!(rebuild_layers("mask", &mask), "none, content-box no-clip exclude luminance");
    mask[9] = "20%".to_owned();
    assert_eq!(rebuild_layers("mask", &mask), "");
}

#[cfg(test)]
#[test]
fn content_url_parses_as_replacement() {
    let computed = |value: &str| {
        let css = crate::parse_inline_style(&format!("content:{value}"));
        let style = crate::StyleEngine::new().compute_style(crate::ua::tests::El("div"), None, &css, Default::default());
        crate::ua::tests::read(&style, "content")
    };
    for (css, expected) in [
        ("url(a.png)", r#"url("a.png")"#),
        (r#"url(a.png) / "alt""#, r#"url("a.png") / "alt""#),
        (r#"src("a.png") / "one" "two""#, r#"url("a.png") / "one" "two""#),
        ("url(a.png) / counter(i)", r#"url("a.png") / counter(i)"#),
    ] {
        assert_eq!(computed(css), expected, "{css}");
        let style = crate::StyleEngine::new().compute_style(crate::ua::tests::El("div"), None,
            &crate::parse_inline_style(&format!("content:{css}")), Default::default());
        assert_eq!(style.box_style.ext.as_ref().unwrap().extra(PropId::Content), Some(r#"url("a.png")"#));
    }
    assert_eq!(computed(r#""x" url(a.png)"#), r#""x" url("a.png")"#);
    for css in ["url(a.png) /", "url(a.png) / 42px", "url(a.png) / open-quote", "url(a.png) / counter()"] {
        assert_eq!(computed(css), "normal", "{css}");
    }
    assert_eq!(computed(r#"image-set("a.png" 1x)"#), r#"image-set(url("a.png") 1dppx)"#);
    let attr = "url(a.png) / attr(x)";
    let cc = ColorCtx { current: makepad_web_types::Color::BLACK, dark_mode: false };
    assert!(parse_content_image_set(&tokenize(attr), &Default::default(), cc).is_none());
}
