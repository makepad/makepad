#![forbid(unsafe_code)]
//! Computed values for inherited text, fonts and text decorations.
use crate::shorthand::*;
use crate::style::*;
use crate::tokenizer::Token;
use crate::values::*;
use std::sync::Arc;

const CURSORS: &[&str] = &[
    "auto", "default", "none", "context-menu", "help", "pointer", "progress", "wait", "cell", "crosshair",
    "text", "vertical-text", "alias", "copy", "move", "no-drop", "not-allowed", "grab", "grabbing",
    "e-resize", "n-resize", "ne-resize", "nw-resize", "s-resize", "se-resize", "sw-resize", "w-resize",
    "ew-resize", "ns-resize", "nesw-resize", "nwse-resize", "col-resize", "row-resize", "all-scroll",
    "zoom-in", "zoom-out",
];

pub(crate) const POINTER_EVENTS: &[(&str, PointerEvents)] = &[
    ("auto", PointerEvents::Auto), ("none", PointerEvents::None), ("visiblepainted", PointerEvents::VisiblePainted),
    ("visiblefill", PointerEvents::VisibleFill), ("visiblestroke", PointerEvents::VisibleStroke), ("visible", PointerEvents::Visible),
    ("painted", PointerEvents::Painted), ("fill", PointerEvents::Fill), ("stroke", PointerEvents::Stroke),
    ("all", PointerEvents::All), ("bounding-box", PointerEvents::BoundingBox),
];

/// A cursor image is URL-based. Check both branches of every light-dark(),
/// writing only the selected leaf for computed style. Each token belongs to
/// one branch or one resource, regardless of nesting depth.
fn cursor_image(mut image: &[Token], ctx: &LengthCtx, scheme: Option<bool>) -> Option<String> {
    let mut css = String::new();
    let mut branches = Vec::new();
    let mut active = true;
    loop {
        image = trim(image);
        if matches!(image.first(), Some(Token::Function(n)) if n.eq_ignore_ascii_case("light-dark")) {
            branches.push((active, false));
            if scheme.is_none() { css.push_str("light-dark("); }
            active &= scheme != Some(true);
            image = &image[1..];
            continue;
        }
        let end = match image.first()? {
            Token::Url(_) => 1,
            Token::Function(_) => crate::tokenizer::block_end(image, 0) + 1,
            _ => return None,
        };
        let resource = cursor_resource(image.get(..end)?, ctx, scheme)?;
        if active { css.push_str(&resource); }
        image = &image[end..];
        loop {
            image = trim(image);
            let Some((parent, dark)) = branches.pop() else { return image.is_empty().then_some(css) };
            if !dark {
                image = image.strip_prefix(&[Token::Comma])?;
                branches.push((parent, true));
                active = parent && scheme != Some(false);
                if scheme.is_none() { css.push_str(", "); }
                break;
            }
            image = image.strip_prefix(&[Token::RightParen])?;
            if scheme.is_none() { css.push(')'); }
        }
    }
}

fn cursor_resource(image: &[Token], ctx: &LengthCtx, scheme: Option<bool>) -> Option<String> {
    if let Some(request) = crate::url_mod::parse_url_request(image) { return Some(request.css()); }
    let (name, args) = comp_function(image)?;
    if !name.eq_ignore_ascii_case("image-set") && !name.eq_ignore_ascii_case("-webkit-image-set") {
        return None;
    }
    for entry in comma_items(args) {
        let choices = split_components(entry);
        let first = *choices.first()?;
        if !matches!(first, [Token::String(_)]) && crate::url_mod::url_value(first).is_none() {
            return None;
        }
    }
    let color = ColorCtx { current: makepad_web_types::Color::BLACK, dark_mode: scheme.unwrap_or(false) };
    crate::bg_parse::parse_image(image, ctx, color)?;
    crate::extra_props::serialize_image_set(args, ctx, color, scheme.is_some(), false)
}

pub(crate) fn cursor(v: &[Token], ctx: &LengthCtx, scheme: Option<bool>) -> Option<(Cursor, String)> {
    let parts = split_commas(v);
    let (last, images) = parts.split_last()?;
    let word = comp_ident(trim(last)).filter(|w| CURSORS.iter().any(|k| w.eq_ignore_ascii_case(k)))?;
    let keyword = word.to_ascii_lowercase();
    let mut css = String::new();
    for p in images {
        let parts = split_components(p);
        let (image, hotspot) = parts.split_first()?;
        css.push_str(&cursor_image(image, ctx, scheme)?);
        if !hotspot.is_empty() {
            let [x, y] = hotspot else { return None };
            css.push_str(&format!(" {} {}", parse_number(x, ctx)?, parse_number(y, ctx)?));
        }
        css.push_str(", ");
    }
    let cursor = Cursor::for_keyword(&keyword);
    if css.is_empty() { return Some((cursor, keyword)); }
    css.push_str(&keyword);
    Some((cursor, css))
}

impl Builder<'_> {
    pub(crate) fn set_foreground(&mut self, color: makepad_web_types::Color, css: Option<String>, inherits: bool) {
        self.bx.inherits_color = inherits;
        set_inh!(self, color, color);
        set_inh!(self, ext.color_css, css);
    }

    /// Turns a declared `add()` or `auto-add` into the depth it computes to (MathML Core).
    pub(crate) fn compute_math_depth(&mut self) {
        let extra = |i: &crate::style::InheritedStyle, id| i.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned);
        let Some(declared) = extra(&self.inherited, PropId::MathDepth) else { return };
        let parent = extra(&self.parent.inherited, PropId::MathDepth).and_then(|d| d.parse().ok()).unwrap_or(0);
        let compact = extra(&self.parent.inherited, PropId::MathStyle).as_deref() == Some("compact");
        let Some(depth) = crate::props_ext::computed_math_depth(&declared, parent, compact) else { return };
        self.set_inh_extra(PropId::MathDepth, Some(depth.to_string()));
    }

    pub(crate) fn apply_text(&mut self, id: PropId, v: &[Token]) -> bool {
        use PropId as P;
        let ctx = self.ctx;
        match id {
            P::Color => {
                let Some(pc) = self.parse_color_origin(v, true) else { return false };
                let css = (!pc.is_legacy).then(|| pc.serialize_computed());
                self.set_foreground(pc.rgba(), css, ident_in(v, &["currentcolor"]));
            }
            P::FontFamily => {
                let Some(f) = parse_font_family(v) else { return false };
                set_inh!(self, font_family, f);
            }
            P::FontSize => {
                let Some(s) = self.parse_font_size(v) else { return false };
                self.bx.inherits_font_size = false;
                set_inh!(self, font_size, s);
            }
            P::FontWeight => {
                let Some(w) = self.parse_font_weight(v) else { return false };
                Arc::make_mut(&mut self.inherited).set_computed_font_weight(w);
            }
            P::FontStyle => {
                let (i, ext_css) = match split_components(v).as_slice() {
                    [word] if ident_in(word, &["normal"]) => (false, None),
                    [word] if ident_in(word, &["italic"]) => (true, None),
                    [word] if ident_in(word, &["oblique"]) => (true, Some("oblique".to_owned())),
                    [word, angle] if ident_in(word, &["oblique"]) && !matches!(angle, [Token::Number { .. }]) => {
                        let Some(deg) = crate::values::parse_angle_ctx(angle, &ctx) else { return false };
                        // A literal angle out of range is invalid; a math function's result clamps.
                        if !matches!(angle, [Token::Function(_), ..]) && !(-90.0..=90.0).contains(&deg) { return false }
                        let deg = deg.clamp(-90.0, 90.0);
                        let s = (deg != 0.0).then(|| format!("oblique {}deg", crate::cssom_serialize::num(deg)));
                        (deg != 0.0, s)
                    }
                    _ => return false,
                };
                set_inh!(self, font_italic, i);
                self.set_inh_extra(id, ext_css);
            }
            P::LineHeight => {
                let lh = if ident_in(v, &["normal"]) {
                    Some(LineHeight::Normal)
                } else if let Some(n) = single(v).and_then(|c| crate::calc::parse_number_with_pct_base(c, &ctx, ctx.font_size)) {
                    Some(LineHeight::Number(n.max(0.0)))
                } else {
                    parse_lp(v, &ctx).map(|l| LineHeight::Px(l.resolve(ctx.font_size).max(0.0)))
                };
                let Some(lh) = lh else { return false };
                set_inh!(self, line_height, lh);
            }
            P::TextAlign => {
                let mut ext_css = None;
                let a = if ident_in(v, &["match-parent"]) {
                    if std::ptr::eq(self.parent, self.initial) { TextAlign::Start } else {
                        let r = self.parent.inherited.direction == Direction::Rtl;
                        match self.parent.inherited.text_align {
                            TextAlign::Start => if r { TextAlign::Right } else { TextAlign::Left },
                            TextAlign::End => if r { TextAlign::Left } else { TextAlign::Right },
                            other => other,
                        }
                    }
                } else if ident_in(v, &["justify-all"]) {
                    ext_css = Some("justify-all");
                    TextAlign::Justify
                } else {
                    let Some(a) = kw(v, crate::prepared_fast::TEXT_ALIGN) else { return false };
                    a
                };
                set_inh!(self, text_align, a);
                set_inh!(self, ext.text_align_css, ext_css);
            }
            P::TextTransform => {
                let (t, ext_css) = if ident_in(v, &["none"]) {
                    (TextTransform::None, None)
                } else if ident_in(v, &["math-auto"]) {
                    (TextTransform::None, Some("math-auto".to_owned()))
                } else {
                    let (mut case, mut fw, mut kana) = (None, false, false);
                    for c in components(v) {
                        match comp_ident(c).map(str::to_ascii_lowercase).as_deref() {
                            Some("uppercase") if case.is_none() => case = Some(("uppercase", TextTransform::Uppercase)),
                            Some("lowercase") if case.is_none() => case = Some(("lowercase", TextTransform::Lowercase)),
                            Some("capitalize") if case.is_none() => case = Some(("capitalize", TextTransform::Capitalize)),
                            Some("full-width") if !fw => fw = true,
                            Some("full-size-kana") if !kana => kana = true,
                            _ => return false,
                        }
                    }
                    if case.is_none() && !fw && !kana { return false; }
                    let mut parts = Vec::new();
                    if let Some((s, _)) = case { parts.push(s); }
                    if fw { parts.push("full-width"); }
                    if kana { parts.push("full-size-kana"); }
                    let tt = case.map_or(TextTransform::None, |(_, t)| t);
                    let ext = (fw || kana).then(|| parts.join(" "));
                    (tt, ext)
                };
                set_inh!(self, text_transform, t);
                set_inh!(self, ext.text_transform_css, ext_css);
            }
            P::TextIndent => {
                let (mut len, mut flags) = (None, 0u8);
                for c in components(v) {
                    if ident_in(c, &["hanging"]) && flags & 1 == 0 {
                        flags |= 1;
                    } else if ident_in(c, &["each-line"]) && flags & 2 == 0 {
                        flags |= 2;
                    } else if len.is_none() {
                        let Some(lp) = parse_length_percentage(c, &ctx) else { return false };
                        len = Some(lp);
                    } else {
                        return false;
                    }
                }
                let Some(l) = len else { return false };
                set_inh!(self, text_indent, l);
                set_inh!(self, ext.text_indent_flags, flags);
            }
            P::OverflowWrap => {
                let Some(w) = kw(v, &[("normal", OverflowWrap::Normal), ("anywhere", OverflowWrap::Anywhere), ("break-word", OverflowWrap::BreakWord)]) else { return false };
                set_inh!(self, overflow_wrap, w);
            }
            P::WordBreak => {
                let table = [
                    ("normal", (WordBreak::Normal, None)), ("break-all", (WordBreak::BreakAll, None)),
                    ("keep-all", (WordBreak::KeepAll, None)), ("break-word", (WordBreak::BreakWord, None)),
                    ("auto-phrase", (WordBreak::Normal, Some("auto-phrase"))),
                    ("manual", (WordBreak::Normal, Some("manual"))),
                ];
                let Some((w, ext_css)) = kw(v, &table) else { return false };
                set_inh!(self, word_break, w);
                set_inh!(self, ext.word_break_css, ext_css);
            }
            P::Visibility => {
                let Some(x) = kw(v, crate::prepared_fast::VISIBILITY) else { return false };
                set_inh!(self, visibility, x);
            }
            P::Cursor => {
                let Some((c, css)) = cursor(v, &ctx, Some(self.dark_mode)) else { return false };
                set_inh!(self, cursor, c);
                let exact = matches!(css.as_str(), "auto" | "default" | "pointer" | "text" | "move" | "crosshair" | "not-allowed");
                let cursor_css = (!exact).then_some(css);
                self.set_inh_extra(id, cursor_css);
            }
            P::PointerEvents => {
                let Some(p) = kw(v, POINTER_EVENTS) else { return false };
                set_inh!(self, pointer_events, p);
            }
            P::ListStyleType => {
                let temporary;
                let arena = match self.markers { Some(a) => a, None => { temporary = Default::default(); &temporary } };
                let Some((t, css)) = crate::counters::parse_style_type(v, arena) else { return false };
                let written = (css != crate::cssom_serialize::keyword(t)).then_some(css);
                self.set_inh_extra(id, written);
                set_inh!(self, list_style_type, t);
            }
            P::Direction => {
                let Some(d) = kw(v, &[("ltr", Direction::Ltr), ("rtl", Direction::Rtl)]) else { return false };
                set_inh!(self, direction, d);
            }
            P::VerticalAlign => {
                let height = self.inherited.line_height_px(ctx.font_size * 1.2);
                return crate::svg_props::apply_vertical(&mut self.bx, v, &ctx, height);
            }
            P::TextDecorationLine => {
                let Some(line) = crate::text_props::decoration_line(v) else { return false };
                self.bx.paint_mut().text_decoration_line = line;
            }
            _ => return false,
        }
        true
    }
}
