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

const POINTER_EVENTS: &[&str] = &[
    "auto", "none", "visiblepainted", "visiblefill", "visiblestroke", "visible", "painted", "fill", "stroke",
    "all", "bounding-box",
];

impl Builder<'_> {
    pub(crate) fn set_foreground(&mut self, color: makepad_web_types::Color, css: Option<String>, inherits: bool) {
        self.bx.inherits_color = inherits;
        set_inh!(self, color, color);
        if css.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.color_css.is_some()) {
            let mut ext = self.inherited.ext.as_deref().cloned().unwrap_or_default();
            ext.color_css = css;
            set_inh!(self, ext, Some(Arc::new(ext)));
        }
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
                        if !(-90.0..=90.0).contains(&deg) { return false }
                        let s = if deg == 0.0 {
                            None
                        } else if (deg - 14.0).abs() < 1e-6 {
                            Some("oblique".to_owned())
                        } else {
                            Some(format!("oblique {}deg", if deg == 0.0 { 0.0 } else { deg }))
                        };
                        (deg != 0.0, s)
                    }
                    _ => return false,
                };
                set_inh!(self, font_italic, i);
                if ext_css.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.extra(P::FontStyle).is_some()) {
                    let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
                    e.set_extra(P::FontStyle, ext_css);
                    set_inh!(self, ext, Some(Arc::new(e)));
                }
            }
            P::LineHeight => {
                let lh = if ident_in(v, &["normal"]) {
                    Some(LineHeight::Normal)
                } else if let Some(n) = single(v).and_then(|c| crate::calc::parse_number_with_pct_base(c, &ctx, ctx.font_size)) {
                    (n >= 0.0).then_some(LineHeight::Number(n))
                } else {
                    parse_lp(v, &ctx).map(|l| LineHeight::Px(l.resolve(ctx.font_size)))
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
                    let table = [
                        ("start", TextAlign::Start), ("end", TextAlign::End), ("left", TextAlign::Left),
                        ("right", TextAlign::Right), ("center", TextAlign::Center), ("justify", TextAlign::Justify),
                        ("-webkit-center", TextAlign::Center), ("-moz-center", TextAlign::Center),
                        ("-webkit-left", TextAlign::Left), ("-webkit-right", TextAlign::Right),
                    ];
                    let Some(a) = kw(v, &table) else { return false };
                    a
                };
                set_inh!(self, text_align, a);
                if ext_css.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.text_align_css.is_some()) {
                    let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
                    e.text_align_css = ext_css;
                    set_inh!(self, ext, Some(Arc::new(e)));
                }
            }
            P::TextTransform => {
                let (t, ext_css) = if ident_in(v, &["none"]) {
                    (TextTransform::None, None)
                } else if ident_in(v, &["math-auto"]) {
                    (TextTransform::None, Some("math-auto".to_owned()))
                } else {
                    let (mut case, mut fw, mut kana) = (None, false, false);
                    for c in split_components(v) {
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
                if ext_css.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.text_transform_css.is_some()) {
                    let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
                    e.text_transform_css = ext_css;
                    set_inh!(self, ext, Some(Arc::new(e)));
                }
            }
            P::TextIndent => {
                let (mut len, mut flags) = (None, 0u8);
                for c in split_components(v) {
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
                if flags != 0 || self.inherited.ext.as_ref().is_some_and(|e| e.text_indent_flags != 0) {
                    let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
                    e.text_indent_flags = flags;
                    set_inh!(self, ext, Some(Arc::new(e)));
                }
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
                if ext_css.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.word_break_css.is_some()) {
                    let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
                    e.word_break_css = ext_css;
                    set_inh!(self, ext, Some(Arc::new(e)));
                }
            }
            P::Visibility => {
                let Some(x) = kw(v, &[("visible", Visibility::Visible), ("hidden", Visibility::Hidden), ("collapse", Visibility::Collapse)]) else { return false };
                set_inh!(self, visibility, x);
            }
            P::Cursor => {
                // The last component is the keyword; `url()` fallbacks precede it.
                let parts = crate::values::split_commas(v);
                let (last, images) = parts.split_last().expect("split_commas is never empty");
                let mut url_strs = Vec::with_capacity(images.len());
                for p in images {
                    match split_components(p).as_slice() {
                        [url] => {
                            let Some(u) = crate::bg_parse::url_value(url) else { return false };
                            url_strs.push(format!("url({})", crate::tokenizer::serialize(&[Token::String(u.to_owned())])));
                        }
                        [url, x, y] => {
                            let Some(u) = crate::bg_parse::url_value(url) else { return false };
                            let (Some(xv), Some(yv)) = (parse_number(x, &ctx), parse_number(y, &ctx)) else { return false };
                            url_strs.push(format!("url({}) {xv} {yv}", crate::tokenizer::serialize(&[Token::String(u.to_owned())])));
                        }
                        _ => return false,
                    }
                }
                let word = comp_ident(trim(last)).filter(|w| CURSORS.iter().any(|k| w.eq_ignore_ascii_case(k)));
                let Some(word) = word else { return false };
                let kw_lower = word.to_ascii_lowercase();
                let c = match kw_lower.as_str() {
                    "auto" => Cursor::Auto,
                    "pointer" => Cursor::Pointer,
                    "text" | "vertical-text" => Cursor::Text,
                    "move" | "grab" | "grabbing" | "all-scroll" => Cursor::Move,
                    "crosshair" => Cursor::Crosshair,
                    "not-allowed" | "no-drop" => Cursor::NotAllowed,
                    _ => Cursor::Default,
                };
                set_inh!(self, cursor, c);
                let cursor_css = if !url_strs.is_empty() {
                    url_strs.push(kw_lower);
                    Some(url_strs.join(", "))
                } else {
                    None
                };
                if cursor_css.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.extra(P::Cursor).is_some()) {
                    let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
                    e.set_extra(P::Cursor, cursor_css);
                    Arc::make_mut(&mut self.inherited).ext = Some(Arc::new(e));
                }
            }
            P::PointerEvents => {
                let Some(word) = comp_ident(v).filter(|w| POINTER_EVENTS.iter().any(|k| w.eq_ignore_ascii_case(k))) else { return false };
                let p = if word.eq_ignore_ascii_case("none") {
                    PointerEvents::None
                } else {
                    PointerEvents::Auto
                };
                set_inh!(self, pointer_events, p);
            }
            P::ListStyleType => {
                let Some(t) = comp_ident(v).and_then(list_style_type) else { return false };
                set_inh!(self, list_style_type, t);
            }
            P::Direction => {
                let Some(d) = kw(v, &[("ltr", Direction::Ltr), ("rtl", Direction::Rtl)]) else { return false };
                set_inh!(self, direction, d);
            }
            P::VerticalAlign => {
                let table = [
                    ("baseline", VerticalAlign::Baseline),
                    ("top", VerticalAlign::Top),
                    ("middle", VerticalAlign::Middle),
                    ("bottom", VerticalAlign::Bottom),
                    ("text-top", VerticalAlign::TextTop),
                    ("text-bottom", VerticalAlign::TextBottom),
                    ("sub", VerticalAlign::Sub),
                    ("super", VerticalAlign::Super),
                ];
                let a = kw(v, &table).or_else(|| {
                    // A percentage is of the line height.
                    parse_lp(v, &ctx).map(|l| VerticalAlign::Length(l.resolve(self.inherited.line_height_px(ctx.font_size * 1.2))))
                });
                let Some(a) = a else { return false };
                self.bx.vertical_align = a;
            }
            P::TextDecorationLine => {
                let mut line = TextDecorationLine::default();
                let mut blink = false;
                for c in split_components(v) {
                    match comp_ident(c).map(str::to_ascii_lowercase).as_deref() {
                        Some("none") if ident_in(v, &["none"]) => {}
                        Some("blink") if !blink => blink = true,
                        Some("underline") if !line.underline => line.underline = true,
                        Some("overline") if !line.overline => line.overline = true,
                        Some("line-through") if !line.line_through => line.line_through = true,
                        _ => return false,
                    }
                }
                self.bx.text_decoration_line = line;
            }
            P::TextDecorationColor => {
                let has_cc = crate::color_rcs::contains_currentcolor(v);
                if ident_in(v, &["currentcolor"]) {
                    self.bx.text_decoration_color = None;
                    if let Some(ext) = self.bx.ext.as_mut() { ext.set_computed_color(id, None); }
                    self.bx.ext.get_or_insert_with(Default::default).set_deferred_color(id, Some(Arc::from(v)));
                } else if let Some(pc) = self.parse_color_origin(v, false) {
                    self.bx.text_decoration_color = Some(pc.rgba());
                    let css_opt = (!pc.is_legacy).then(|| pc.serialize_computed());
                    if css_opt.is_some() || has_cc || self.bx.ext.is_some() {
                        let ext = self.bx.ext.get_or_insert_with(Default::default);
                        ext.set_computed_color(id, css_opt);
                        ext.set_deferred_color(id, has_cc.then(|| Arc::from(v)));
                    }
                } else {
                    return false;
                }
            }
            _ => return false,
        }
        true
    }
}
