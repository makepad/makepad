//! `getComputedStyle` serialization (CSSOM §9): resolved values of every
//! property the cascade computes.

use crate::cssom_serialize_fx::{bg_repeat, bg_size, clip_path, filters, images, list_layers, mask, position};
pub(crate) use crate::cssom_serialize_fx::{format_filter, image};
use crate::style::*;
use crate::tokenizer::{serialize, Token};
use crate::values::{LengthOrAuto, LengthPercentage};
use crate::layout_props::{GridAutoFlow, GridLine, TrackBreadth, TrackEntry, TrackRepeat, TrackSize};
use makepad_web_types::{Color, Rect, Size};

/// `top right bottom left`, collapsed to the shortest form that keeps them.
pub(crate) fn sides([top, right, bottom, left]: [String; 4]) -> String {
    if right != left {
        format!("{top} {right} {bottom} {left}")
    } else if top != bottom {
        format!("{top} {right} {bottom}")
    } else if top != right {
        format!("{top} {right}")
    } else {
        top
    }
}

pub(crate) fn color(c: Color) -> String {
    if c.a == 255 {
        format!("rgb({}, {}, {})", c.r, c.g, c.b)
    } else {
        format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, alpha(c.a))
    }
}

/// CSS Color 4 alpha: two decimals when they round-trip to the same byte, else three.
fn alpha(a: u8) -> f64 {
    let v = a as f64 / 255.0;
    let two = (v * 100.0).round() / 100.0;
    if (two * 255.0).round() as u8 == a { two } else { (v * 1000.0).round() / 1000.0 }
}

/// A unit enum's variant name as a CSS keyword (`InlineBlock` → `inline-block`).
pub(crate) fn keyword(value: impl std::fmt::Debug) -> String {
    let mut css = String::new();
    for c in format!("{value:?}").chars() {
        if c.is_ascii_uppercase() && !css.is_empty() {
            css.push('-');
        }
        css.push(c.to_ascii_lowercase());
    }
    css
}

pub(crate) fn format_calc_lp(n: &crate::values::CalcNode) -> String {
    format!("calc({})", fmt_calc_node_inner(n))
}

fn fmt_calc_node_inner(n: &crate::values::CalcNode) -> String {
    fmt_calc_node_ctx(n, false)
}

fn fmt_calc_node_ctx(n: &crate::values::CalcNode, prefer_pct_zero: bool) -> String {
    use crate::values::CalcNode as C;
    match n {
        C::Size => "size".into(),
        C::Value { px: l, percent } => {
            if *percent == 0.0 && *l == 0.0 && (prefer_pct_zero || percent.is_sign_negative()) {
                "0%".to_owned()
            } else if *percent == 0.0 {
                px(*l)
            } else if *l == 0.0 {
                format!("{}%", if *percent == 0.0 { 0.0 } else { *percent })
            } else if *l < 0.0 {
                format!("{percent}% - {}", px(-l))
            } else {
                format!("{percent}% + {}", px(*l))
            }
        }
        C::Min(v) => {
            let pct_zero = v.iter().all(|x| matches!(x, C::Value { px: 0.0, .. }))
                && v.iter().any(|x| matches!(x, C::Value { percent, .. } if *percent != 0.0 || percent.is_sign_negative()));
            format!("min({})", v.iter().map(|x| fmt_calc_node_ctx(x, pct_zero)).collect::<Vec<_>>().join(", "))
        }
        C::Max(v) => {
            // Unwrap the non-negative clamp `max(inner, 0px)` added by `cascade::non_negative`.
            if v.len() == 2
                && matches!(v[1], C::Value { px: 0.0, percent: 0.0 } if !v[1].has_percent())
                && !matches!(v[0], C::Value { px: 0.0, percent } if percent == 0.0)
                && !matches!(v[1], C::Value { percent, .. } if percent.is_sign_negative())
            {
                return fmt_calc_node_ctx(&v[0], prefer_pct_zero);
            }
            let pct_zero = v.iter().all(|x| matches!(x, C::Value { px: 0.0, .. }))
                && v.iter().any(|x| matches!(x, C::Value { percent, .. } if *percent != 0.0 || percent.is_sign_negative()));
            format!("max({})", v.iter().map(|x| fmt_calc_node_ctx(x, pct_zero)).collect::<Vec<_>>().join(", "))
        }
        C::Sum(v) => {
            let mut flat = Vec::new();
            fn push_sum<'a>(terms: &'a [C], out: &mut Vec<&'a C>) {
                for t in terms {
                    if let C::Sum(inner) = t { push_sum(inner, out); } else { out.push(t); }
                }
            }
            push_sum(v, &mut flat);
            let mut pct_sum = 0.0f32;
            let mut px_sum = 0.0f32;
            let mut has_pct = false;
            let mut has_px = false;
            let mut others = Vec::new();
            for t in flat {
                if let C::Value { px: l, percent } = t {
                    if *percent != 0.0 { pct_sum += *percent; has_pct = true; }
                    if *l != 0.0 { px_sum += *l; has_px = true; }
                    if *percent == 0.0 && *l == 0.0 { has_px = true; }
                } else {
                    others.push(t);
                }
            }
            let mut parts: Vec<String> = Vec::new();
            if has_pct { parts.push(format!("{pct_sum}%")); }
            if has_px { parts.push(px(px_sum)); }
            for o in others {
                parts.push(fmt_calc_node_ctx(o, prefer_pct_zero));
            }
            let mut out = String::new();
            for (i, p) in parts.into_iter().enumerate() {
                if i == 0 {
                    out.push_str(&p);
                } else if let Some(rest) = p.strip_prefix('-') {
                    out.push_str(" - ");
                    out.push_str(rest);
                } else {
                    out.push_str(" + ");
                    out.push_str(&p);
                }
            }
            out
        }
        C::Scale(inner, k) => {
            let inner_s = fmt_calc_node_ctx(inner, prefer_pct_zero);
            if matches!(**inner, C::Sum(_)) {
                format!("({} * ({inner_s}))", num(*k))
            } else {
                format!("({} * {inner_s})", num(*k))
            }
        }
        C::Abs(a) => format!("abs({})", fmt_calc_node_ctx(a, prefer_pct_zero)),
        C::Sign(a) => format!("sign({})", fmt_calc_node_ctx(a, prefer_pct_zero)),
        C::Hypot(v) => format!("hypot({})", v.iter().map(|x| fmt_calc_node_ctx(x, prefer_pct_zero)).collect::<Vec<_>>().join(", ")),
        _ => px(n.resolve(0.0)),
    }
}

/// A computed `<length-percentage>`: percentages stay percentages.
pub(crate) fn lp_computed(v: &LengthPercentage) -> String {
    use crate::values::CalcNode as C;
    match v {
        LengthPercentage::Px(p) => px(*p),
        LengthPercentage::Percent(p) => format!("{}%", if *p == 0.0 { 0.0 } else { *p }),
        LengthPercentage::Calc(n) => {
            let inner = match &**n {
                C::Max(v)
                    if v.len() == 2
                        && matches!(v[1], C::Value { px: 0.0, percent: 0.0 })
                        && !matches!(v[0], C::Value { px: 0.0, percent: 0.0 }) => &v[0],
                other => other,
            };
            match inner {
                C::Min(_) | C::Max(_) | C::Abs(_) | C::Sign(_) | C::Hypot(_) => fmt_calc_node_inner(inner),
                C::Value { px: l, percent } if *l == 0.0 && *percent != 0.0 => format!("{percent}%"),
                C::Value { px: l, percent } if *l < 0.0 => format!("calc({percent}% - {})", px(-l)),
                C::Value { px: l, percent } => format!("calc({percent}% + {})", px(*l)),
                _ => format!("calc({})", fmt_calc_node_inner(inner)),
            }
        }
    }
}

fn size_computed(v: &LengthOrAuto, auto: &str) -> String {
    match v {
        LengthOrAuto::Length(l) => lp_computed(l),
        LengthOrAuto::Auto => auto.to_owned(),
        LengthOrAuto::FitContent(Some(l)) => format!("fit-content({})", breadth(&TrackBreadth::Length(l.clone()))),
        LengthOrAuto::FitContent(None) => "fit-content".into(),
        LengthOrAuto::Stretch(Some(l)) => format!("stretch({})", breadth(&TrackBreadth::Length(l.clone()))),
        LengthOrAuto::Stretch(None) => "stretch".into(),
        k => keyword(k),
    }
}

fn counter_list(list: &[(String, i32)]) -> String {
    if list.is_empty() {
        return "none".into();
    }
    list.iter().map(|(n, v)| format!("{n} {v}")).collect::<Vec<_>>().join(" ")
}

fn content_items(items: &[ContentItem]) -> String {
    let style = |s: &ListStyleType| if *s == ListStyleType::Decimal { String::new() } else { format!(", {}", keyword(s)) };
    let one = |i: &ContentItem| match i {
        ContentItem::Text(s) => serialize(&[Token::String(s.clone())]),
        ContentItem::Counter { name, style: s } => format!("counter({name}{})", style(s)),
        ContentItem::Counters { name, sep, style: s } => {
            format!("counters({name}, {}{})", serialize(&[Token::String(sep.clone())]), style(s))
        }
        ContentItem::Attr(name) => format!("attr({name})"),
        ContentItem::Quote { open, visible, .. } => {
            format!("{}{}-quote", if *visible { "" } else { "no-" }, if *open { "open" } else { "close" })
        }
    };
    items.iter().map(one).collect::<Vec<_>>().join(" ")
}

pub(crate) fn px(v: f32) -> String {
    // A top-level calculation censors NaN to zero and clamps infinities to
    // the supported numeric range (CSS Values 4, numeric ranges).
    let v = if v.is_nan() || v == 0.0 { 0.0 } else { v.clamp(f32::MIN, f32::MAX) };
    format!("{v}px")
}

fn num(v: f32) -> String {
    if v == 0.0 {
        return "0".into();
    }
    let vf = f64::from(v);
    let abs = vf.abs();
    if vf.is_finite() && abs >= 1e-6 && abs < 1e6 {
        let exp = abs.log10().floor() as i32;
        let factor = 10f64.powi(5 - exp);
        let r = ((vf * factor).round() / factor) as f32;
        return if r == 0.0 { "0".into() } else { r.to_string() };
    }
    v.to_string()
}

fn lp(v: &LengthPercentage, base: f32) -> String {
    px(v.resolve(base))
}

fn size(v: &LengthOrAuto, base: f32, auto: &str) -> String {
    match v {
        LengthOrAuto::Length(l) => lp(l, base),
        LengthOrAuto::Auto => auto.to_owned(),
        LengthOrAuto::FitContent(Some(l)) => format!("fit-content({})", breadth(&TrackBreadth::Length(l.clone()))),
        LengthOrAuto::FitContent(None) => "fit-content".into(),
        LengthOrAuto::Stretch(Some(l)) => format!("stretch({})", breadth(&TrackBreadth::Length(l.clone()))),
        LengthOrAuto::Stretch(None) => "stretch".into(),
        k => keyword(k),
    }
}

fn breadth(b: &TrackBreadth) -> String {
    match b {
        TrackBreadth::Length(l) => lp_computed(l),
        TrackBreadth::Fr(f) => format!("{f}fr"),
        TrackBreadth::Auto => "auto".into(),
        TrackBreadth::MinContent => "min-content".into(),
        TrackBreadth::MaxContent => "max-content".into(),
    }
}

fn track(t: &TrackSize) -> String {
    match t {
        TrackSize::Single(b) => breadth(b),
        TrackSize::MinMax(a, b) => format!("minmax({}, {})", breadth(a), breadth(b)),
        TrackSize::FitContent(l) => format!("fit-content({})", breadth(&TrackBreadth::Length(l.clone()))),
    }
}

/// `[a b]`.
fn line_names(n: &[String]) -> String {
    format!("[{}]", n.join(" "))
}

/// A grid container's resolved track list (CSSOM §9): used sizes of the
/// explicit tracks with their line names.
/// The track list with used sizes: `sizes` holds one entry per explicit
/// track, the tracks of an auto repeat being all those the fixed entries
/// leave over; line names stay where they were declared.
fn used_tracks(entries: &[TrackEntry], sizes: &[f32], repeat_names: Option<&[(usize, Vec<Vec<String>>)]>) -> String {
    let fixed: usize = entries.iter().map(|e| match e {
        TrackEntry::Size(_) => 1,
        TrackEntry::Repeat(TrackRepeat::Count(n), s) => *n as usize * s.len(),
        _ => 0,
    }).sum();
    let auto = sizes.len().saturating_sub(fixed);
    let mut sizes = sizes.iter();
    let mut out = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    let flush = |pending: &mut Vec<String>, out: &mut Vec<String>| {
        if !pending.is_empty() {
            out.push(line_names(pending));
            pending.clear();
        }
    };
    for (idx, e) in entries.iter().enumerate() {
        match e {
            TrackEntry::LineNames(n) => pending.extend(n.iter().cloned()),
            TrackEntry::Size(_) => {
                flush(&mut pending, &mut out);
                if let Some(v) = sizes.next() {
                    out.push(px(*v));
                }
            }
            TrackEntry::Repeat(rep, s) => {
                let reps = match rep {
                    TrackRepeat::Count(c) => *c as usize,
                    TrackRepeat::AutoFill | TrackRepeat::AutoFit => {
                        if s.is_empty() { 0 } else { auto / s.len() }
                    }
                };
                let lns = repeat_names.and_then(|rn| rn.iter().find(|(i, _)| *i == idx).map(|(_, v)| v.as_slice()));
                for _ in 0..reps {
                    for k in 0..s.len() {
                        if let Some(slot) = lns.and_then(|v| v.get(k)) {
                            pending.extend(slot.iter().cloned());
                        }
                        flush(&mut pending, &mut out);
                        if let Some(v) = sizes.next() {
                            out.push(px(*v));
                        }
                    }
                    if let Some(slot) = lns.and_then(|v| v.get(s.len())) {
                        pending.extend(slot.iter().cloned());
                    }
                }
            }
        }
    }
    flush(&mut pending, &mut out);
    out.join(" ")
}

fn areas(list: &[crate::layout_props::GridArea], dims: Option<(usize, usize)>) -> String {
    let rows = dims.map_or(0, |d| d.0).max(list.iter().map(|a| a.row_end).max().unwrap_or(0));
    let cols = dims.map_or(0, |d| d.1).max(list.iter().map(|a| a.col_end).max().unwrap_or(0));
    let mut grid = vec![vec!["."; cols]; rows];
    for a in list {
        for row in &mut grid[a.row_start..a.row_end] {
            row[a.col_start..a.col_end].fill(&a.name);
        }
    }
    if grid.is_empty() { "none".into() } else { grid.iter().map(|r| format!("\"{}\"", r.join(" "))).collect::<Vec<_>>().join(" ") }
}

fn tracks(entries: &[TrackEntry], repeat_names: Option<&[(usize, Vec<Vec<String>>)]>) -> String {
    if entries.is_empty() {
        return "none".into();
    }
    let list: Vec<String> = entries.iter().enumerate().map(|(idx, e)| match e {
        TrackEntry::LineNames(n) => line_names(n),
        TrackEntry::Size(t) => track(t),
        TrackEntry::Repeat(count, sizes) => {
            let count = match count {
                TrackRepeat::Count(n) => n.to_string(),
                TrackRepeat::AutoFill => "auto-fill".into(),
                TrackRepeat::AutoFit => "auto-fit".into(),
            };
            let lns = repeat_names.and_then(|rn| rn.iter().find(|(i, _)| *i == idx).map(|(_, v)| v.as_slice()));
            let mut inner = Vec::new();
            for (k, sz) in sizes.iter().enumerate() {
                if let Some(slot) = lns.and_then(|v| v.get(k)).filter(|s| !s.is_empty()) {
                    inner.push(line_names(slot));
                }
                inner.push(track(sz));
            }
            if let Some(slot) = lns.and_then(|v| v.get(sizes.len())).filter(|s| !s.is_empty()) {
                inner.push(line_names(slot));
            }
            format!("repeat({count}, {})", inner.join(" "))
        }
    }).collect();
    list.join(" ")
}

fn grid_line(l: &GridLine) -> String {
    match l {
        GridLine::Auto => "auto".into(),
        GridLine::Line(n) => n.to_string(),
        GridLine::Span(n) => format!("span {n}"),
        GridLine::Named(name, 0) => crate::cssom::css_escape(name),
        GridLine::Named(name, n) => format!("{n} {}", crate::cssom::css_escape(name)),
        GridLine::SpanNamed(1, name) => format!("span {}", crate::cssom::css_escape(name)),
        GridLine::SpanNamed(n, name) => format!("span {n} {}", crate::cssom::css_escape(name)),
    }
}

fn grid_pair_short(start: &GridLine, end: &GridLine) -> String {
    let redundant = match start {
        GridLine::Named(_, 0) => end == start,
        _ => *end == GridLine::Auto,
    };
    if redundant { grid_line(start) } else { format!("{} / {}", grid_line(start), grid_line(end)) }
}

fn grid_area_short(rs: &GridLine, cs: &GridLine, re: &GridLine, ce: &GridLine) -> String {
    let matches_default = |from: &GridLine, target: &GridLine| match from {
        GridLine::Named(_, 0) => target == from,
        _ => *target == GridLine::Auto,
    };
    let mut n = 4usize;
    if matches_default(cs, ce) { n = 3; }
    if n == 3 && matches_default(rs, re) { n = 2; }
    if n == 2 && matches_default(rs, cs) { n = 1; }
    let all = [rs, cs, re, ce];
    all[..n].iter().map(|l| grid_line(l)).collect::<Vec<_>>().join(" / ")
}

/// Serializes the resolved value of `prop` (CSSOM §9) for `getComputedStyle`.
/// Lengths come out in `px`, colours as `rgb()`/`rgba()`, keywords lowercase.
/// `border_box`/`content_box` are the element's boxes when it is laid out;
/// `cb_size` is its containing block, which percentages resolve against.
pub fn serialize_computed_property(
    style: &ComputedStyle,
    border_box: Option<Rect>,
    content_box: Option<Rect>,
    cb_size: Size,
    prop: &str,
) -> String {
    serialize_computed_property_with_grid(style, border_box, content_box, cb_size, None, prop)
}

/// [`serialize_computed_property`] for a laid-out grid container:
/// `used_grid` holds the used sizes of its explicit `(columns, rows)`, which
/// `grid-template-columns`/`-rows` report.
pub fn serialize_computed_property_with_grid(
    style: &ComputedStyle,
    border_box: Option<Rect>,
    content_box: Option<Rect>,
    cb_size: Size,
    used_grid: Option<(&[f32], &[f32])>,
    prop: &str,
) -> String {
    let b = &style.box_style;
    let i = &style.inherited;
    if prop.starts_with("--") {
        return style.custom_properties.get(prop).map(|t| serialize(t)).unwrap_or_default();
    }
    let key = prop.to_ascii_lowercase();
    let key = crate::logical::computed_physical_name(&key, i.used_writing_space());
    let (w, h) = (cb_size.width, cb_size.height);
    let side = |name: &str| ["top", "right", "bottom", "left"].iter().position(|s| *s == name);
    let four = |f: &dyn Fn(usize) -> String| sides(std::array::from_fn(|s| f(s)));
    let color_of = |id: PropId, fallback: Color| -> String {
        b.ext.as_ref().and_then(|e| e.computed_color(id)).map(str::to_owned).unwrap_or_else(|| color(fallback))
    };
    let border_color_id = |s: usize| match s {
        0 => PropId::BorderTopColor,
        1 => PropId::BorderRightColor,
        2 => PropId::BorderBottomColor,
        _ => PropId::BorderLeftColor,
    };
    let border_side = |s: usize| format!("{} {} {}", px(edge(b, s)), keyword(b.border_style[s]), color_of(border_color_id(s), b.border_color[s]));
    // Width and height expose the used size when a layout box is available.
    if let Some(ext) = b.ext.as_ref() {
        let exposes_used_size = border_box.is_some() && content_box.is_some()
            && !matches!(b.display, Display::Inline | Display::Contents);
        let stored = matches!(key, "min-width" | "min-height" | "max-width" | "max-height" | "flex-basis" | "text-overflow")
            || (!exposes_used_size && matches!(key, "width" | "height"));
        if stored {
            if let Some(value) = PropId::from_name(key).and_then(|id| ext.extra(id)) {
                return value.to_owned();
            }
        }
    }
    if let Some(s) = crate::align::serialize_computed_align(b, key) {
        return s;
    }
    if let Some(s) = crate::extra_props::serialize_computed_extra(b, i, border_box, key) {
        return s;
    }
    match key {
        "display" => b.ext.as_ref().and_then(|e| e.display_css).map(str::to_owned).unwrap_or_else(|| keyword(b.display)),
        "-webkit-line-clamp" => {
            let cont = crate::props_ext::computed_str(b, i, PropId::Continue);
            let ellipsis = crate::props_ext::computed_str(b, i, PropId::BlockEllipsis);
            match (b.line_clamp, cont, ellipsis) {
                (Some(n), "-webkit-legacy", "ellipsis") => n.to_string(),
                (None, "normal", "no-ellipsis") => "none".into(),
                _ => String::new(),
            }
        }
        "line-clamp" => match &b.std_line_clamp {
            None => "none".into(),
            Some(clamp) => {
                let lines = clamp.lines.map_or_else(|| "auto".to_string(), |n| n.to_string());
                match clamp.ellipsis.as_deref() {
                    Some("\u{2026}") => lines,
                    Some(text) => format!("{lines} {}", serialize(&[Token::String(text.to_string())])),
                    None => format!("{lines} no-ellipsis"),
                }
            }
        },
        "-webkit-box-orient" => if b.box_orient_vertical { "vertical" } else { "horizontal" }.into(),
        "position" => keyword(b.position),
        "float" => b.ext.as_ref().and_then(|e| e.float_logical).map(str::to_owned).unwrap_or_else(|| keyword(b.float)),
        "clear" => b.ext.as_ref().and_then(|e| e.clear_logical).map(str::to_owned).unwrap_or_else(|| keyword(b.clear)),
        "box-sizing" => keyword(b.box_sizing),
        "visibility" => keyword(i.visibility),
        "direction" => keyword(i.direction),
        "text-align" => i.ext.as_ref().and_then(|e| e.text_align_css).map(str::to_owned).unwrap_or_else(|| keyword(i.text_align)),
        "white-space" => if i.white_space == WhiteSpace::NoWrap { "nowrap".into() } else { keyword(i.white_space) },
        "text-transform" => i.ext.as_ref().and_then(|e| e.text_transform_css.clone()).unwrap_or_else(|| keyword(i.text_transform)),
        "overflow-wrap" => keyword(i.overflow_wrap),
        "word-break" => i.ext.as_ref().and_then(|e| e.word_break_css).map(str::to_owned).unwrap_or_else(|| keyword(i.word_break)),
        "cursor" => i.ext.as_ref().and_then(|e| e.extra(PropId::Cursor)).map(str::to_owned).unwrap_or_else(|| keyword(i.cursor)),
        "pointer-events" => keyword(i.pointer_events),
        "list-style-type" | "list-style" => keyword(i.list_style_type),
        "border-collapse" => keyword(i.border_collapse),
        "table-layout" => keyword(b.table_layout),
        "border-spacing" => {
            let (x, y) = (px(i.border_spacing_h), px(i.border_spacing_v));
            if x == y { x } else { format!("{x} {y}") }
        }
        "color" => i.ext.as_ref().and_then(|e| e.color_css.clone()).unwrap_or_else(|| color(i.color)),
        "color-scheme" => i.color_scheme.css(),
        "accent-color" => i.accent_color.map_or_else(|| "auto".into(), color),
        // The resolved value is the used colour (CSS UI 4 §5.1).
        "caret-color" => color(i.caret_color.unwrap_or(i.color)),
        "appearance" => if b.appearance_none { "none" } else { "auto" }.into(),
        "font-family" => i.font_family.join(", "),
        "font-size" => px(i.font_size),
        "font-weight" => i.font_weight.to_string(),
        "font-style" => i.ext.as_ref().and_then(|e| e.extra(PropId::FontStyle)).map(str::to_owned)
            .unwrap_or_else(|| (if i.font_italic { "italic" } else { "normal" }).into()),
        "line-height" => match i.line_height {
            LineHeight::Normal => "normal".into(),
            LineHeight::Number(n) => px(n * i.font_size),
            LineHeight::Px(v) => px(v),
        },
        "font" => format!(
            "{}{} {} / {} {}",
            if i.font_italic { "italic " } else { "" },
            i.font_weight,
            px(i.font_size),
            serialize_computed_property(style, border_box, content_box, cb_size, "line-height"),
            i.font_family.join(", ")
        ),
        "text-indent" => {
            let mut out = lp_computed(&i.text_indent);
            let flags = i.ext.as_ref().map_or(0, |e| e.text_indent_flags);
            if flags & 1 != 0 { out.push_str(" hanging"); }
            if flags & 2 != 0 { out.push_str(" each-line"); }
            out
        }
        "width" | "height" => match (border_box, content_box) {
            (Some(bb), Some(cb)) if !matches!(b.display, Display::Inline | Display::Contents) => {
                let r = if b.box_sizing == BoxSizing::BorderBox { bb } else { cb };
                px(if key == "width" { r.width } else { r.height })
            }
            _ => size_computed(if key == "width" { &b.width } else { &b.height }, "auto"),
        },
        "min-width" => size_computed(&b.min_width, "auto"),
        "min-height" => size_computed(&b.min_height, "auto"),
        "max-width" => size_computed(&b.max_width, "none"),
        "max-height" => size_computed(&b.max_height, "none"),
        "margin" => four(&|s| size(b.margin.side(s), w, "auto")),
        "padding" => four(&|s| lp(b.padding.side(s), w)),
        "inset" => four(&|s| if b.position == Position::Static || border_box.is_none() || b.display == Display::Contents {
            size_computed(b.inset.side(s), "auto")
        } else {
            size(b.inset.side(s), if s % 2 == 0 { h } else { w }, "auto")
        }),
        "border-width" => four(&|s| px(edge(b, s))),
        "border-style" => four(&|s| keyword(b.border_style[s])),
        "border-color" => four(&|s| color_of(border_color_id(s), b.border_color[s])),
        "border-radius" => {
            let h_str = four(&|s| lp_computed(&b.border_radius[s]));
            if let Some(vr) = b.ext.as_ref().and_then(|e| e.border_radius_v.as_ref()) {
                let v_str = four(&|s| lp_computed(&vr[s]));
                if v_str != h_str { format!("{h_str} / {v_str}") } else { h_str }
            } else {
                h_str
            }
        }
        "border" => {
            let all: [String; 4] = std::array::from_fn(border_side);
            if all.iter().all(|s| *s == all[0]) { all[0].clone() } else { String::new() }
        }
        "top" | "bottom" => {
            let s = b.inset.side(side(key).unwrap());
            if b.position == Position::Static || border_box.is_none() || b.display == Display::Contents {
                size_computed(s, "auto")
            } else {
                size(s, h, "auto")
            }
        }
        "left" | "right" => {
            let s = b.inset.side(side(key).unwrap());
            if b.position == Position::Static || border_box.is_none() || b.display == Display::Contents {
                size_computed(s, "auto")
            } else {
                size(s, w, "auto")
            }
        }
        "z-index" => b.z_index.map_or_else(|| "auto".into(), |z| z.to_string()),
        "opacity" => num(b.opacity),
        "overflow" => {
            let (x, y) = (keyword(b.overflow_x), keyword(b.overflow_y));
            if x == y { x } else { format!("{x} {y}") }
        }
        "overflow-x" => keyword(b.overflow_x),
        "overflow-y" => keyword(b.overflow_y),
        "background-color" | "background" => color_of(PropId::BackgroundColor, b.background_color),
        "background-image" => b.ext.as_ref().and_then(|e| e.extra(PropId::BackgroundImage))
            .map(str::to_owned).unwrap_or_else(|| images(&b.background_images)),
        "background-size" => list_layers(&b.background_sizes, bg_size),
        "background-position" => list_layers(&b.background_positions, position),
        "background-repeat" => list_layers(&b.background_repeats, bg_repeat),
        "background-origin" => list_layers(&b.background_origins, |o| keyword(*o)),
        "background-clip" => b.ext.as_ref().and_then(|e| e.bg_clips_css.as_ref())
            .map(|v| v.join(", "))
            .unwrap_or_else(|| list_layers(&b.background_clips, |o| keyword(*o))),
        "mask" | "mask-image" | "mask-size" | "mask-position" | "mask-repeat" | "mask-origin" | "mask-clip" | "mask-mode"
        | "mask-composite" => mask(b, b.mask.as_deref().unwrap_or(&MaskStyle::default()), key),
        "mix-blend-mode" => keyword(b.mix_blend_mode),
        "object-fit" => b.ext.as_ref().and_then(|e| e.object_fit_css).map(str::to_owned).unwrap_or_else(|| keyword(b.object_fit)),
        "object-position" => format!("{} {}", lp_computed(&b.object_position.x), lp_computed(&b.object_position.y)),
        "text-overflow" => b.ext.as_ref().and_then(|e| e.text_overflow_str.as_ref())
            .map(|s| serialize(&[Token::String(s.clone())]))
            .unwrap_or_else(|| keyword(b.text_overflow)),
        "isolation" => keyword(b.isolation),
        "outline-width" => px(b.outline_width),
        "outline-style" if b.outline_auto => "auto".into(),
        "outline-style" => keyword(b.outline_style),
        "outline-color" => color_of(PropId::OutlineColor, b.outline_color),
        "outline-offset" => px(b.outline_offset),
        "outline" => format!("{} {} {}", color_of(PropId::OutlineColor, b.outline_color), if b.outline_auto { "auto".into() } else { keyword(b.outline_style) }, px(b.outline_width)),
        "box-shadow" if b.box_shadow.is_empty() => "none".into(),
        "box-shadow" => b.box_shadow.iter().map(|s| format!(
            "{} {} {} {} {}{}", color(s.color), px(s.offset_x), px(s.offset_y), px(s.blur), px(s.spread),
            if s.inset { " inset" } else { "" }
        )).collect::<Vec<_>>().join(", "),
        "flex-direction" => keyword(b.flex_direction),
        "flex-wrap" => b.ext.as_ref().and_then(|e| e.extra(PropId::FlexWrap)).map(str::to_owned)
            .unwrap_or_else(|| if b.flex_wrap == FlexWrap::NoWrap { "nowrap".into() } else { keyword(b.flex_wrap) }),
        "flex-flow" => {
            let wrap = b.ext.as_ref().and_then(|e| e.extra(PropId::FlexWrap)).map(str::to_owned)
                .unwrap_or_else(|| if b.flex_wrap == FlexWrap::NoWrap { "nowrap".into() } else { keyword(b.flex_wrap) });
            format!("{} {wrap}", keyword(b.flex_direction))
        }
        "flex-grow" => num(b.flex_grow),
        "flex-shrink" => num(b.flex_shrink),
        "flex-basis" | "flex" => {
            let basis = size_computed(&b.flex_basis, "auto");
            if key == "flex" { format!("{} {} {basis}", num(b.flex_grow), num(b.flex_shrink)) } else { basis }
        }
        "aspect-ratio" => crate::layout_props::serialize_aspect_ratio(b.aspect_ratio),
        "grid-template-areas" => areas(&b.grid_template_areas, b.ext.as_ref().and_then(|e| e.grid_areas_dims)),
        "order" => b.order.to_string(),
        "row-gap" => lp(&b.row_gap, h),
        "column-gap" => lp(&b.column_gap, w),
        "gap" => {
            let (r, c) = (lp(&b.row_gap, h), lp(&b.column_gap, w));
            if r == c { r } else { format!("{r} {c}") }
        }
        "vertical-align" => match b.vertical_align {
            VerticalAlign::Length(v) => px(v),
            v => keyword(v),
        },
        "text-decoration-line" | "text-decoration" => {
            let line = b.text_decoration_line;
            let names: Vec<&str> = [(line.underline, "underline"), (line.overline, "overline"), (line.line_through, "line-through")]
                .iter().filter(|(on, _)| *on).map(|(_, n)| *n).collect();
            let names = if names.is_empty() { "none".to_owned() } else { names.join(" ") };
            if key == "text-decoration" {
                format!("{names} {} {}", keyword(b.text_decoration_style), color(b.text_decoration_color.unwrap_or(i.color)))
            } else {
                names
            }
        }
        "text-decoration-color" => color_of(PropId::TextDecorationColor, b.text_decoration_color.unwrap_or(i.color)),
        "content" => if let Some(s) = b.ext.as_ref().and_then(|e| e.extra(PropId::Content)) {
            s.to_owned()
        } else {
            match &b.content {
                Content::Normal => "normal".into(),
                Content::None => "none".into(),
                Content::Text(s) => serialize(&[Token::String(s.clone())]),
                Content::Items(items) => content_items(items),
            }
        },
        "clip-path" => b.ext.as_ref().and_then(|e| e.extra(PropId::ClipPath)).map(str::to_owned).unwrap_or_else(|| clip_path(&b.clip_path)),
        "filter" => b.ext.as_ref().and_then(|e| e.filter_css.clone()).unwrap_or_else(|| filters(&b.filter)),
        "backdrop-filter" => b.ext.as_ref().and_then(|e| e.backdrop_filter_css.clone()).unwrap_or_else(|| filters(&b.backdrop_filter)),
        "container-type" => keyword(b.container_type),
        "container-name" => if b.container_names.is_empty() { "none".into() } else { b.container_names.join(" ") },
        "container" => {
            let names = if b.container_names.is_empty() { "none".into() } else { b.container_names.join(" ") };
            if b.container_type == crate::ContainerType::Normal { names } else { format!("{names} / {}", keyword(b.container_type)) }
        }
        "counter-reset" => counter_list(&b.counter_reset),
        "counter-increment" => counter_list(&b.counter_increment),
        "counter-set" => counter_list(&b.counter_set),
        "quotes" => match &i.quotes {
            crate::counters::Quotes::Auto => "auto".into(),
            crate::counters::Quotes::None => "none".into(),
            crate::counters::Quotes::Pairs(pairs) => {
                let mark = |s: &String| serialize(&[Token::String(s.clone())]);
                pairs.iter().map(|(o, c)| format!("{} {}", mark(o), mark(c))).collect::<Vec<_>>().join(" ")
            }
        },
        "clip" => match b.clip {
            None => "auto".into(),
            Some(edges) => format!("rect({})", edges.map(|e| e.map_or_else(|| "auto".into(), px)).join(", ")),
        },
        "text-decoration-style" => keyword(b.text_decoration_style),
        "text-decoration-thickness" => b.text_decoration_thickness.as_ref().map_or_else(|| "auto".into(), lp_computed),
        "text-underline-offset" => b.text_underline_offset.map_or_else(|| "auto".into(), px),
        "text-wrap" => if i.text_wrap == crate::TextWrap::NoWrap { "nowrap".into() } else { keyword(i.text_wrap) },
        "hyphens" => keyword(i.hyphens),
        "letter-spacing" => if let Some(lp) = i.ext.as_ref().and_then(|e| e.letter_spacing_lp.as_ref()) {
            lp_computed(lp)
        } else if i.letter_spacing == 0.0 {
            "normal".into()
        } else {
            px(i.letter_spacing)
        },
        "word-spacing" => if let Some(lp) = i.ext.as_ref().and_then(|e| e.word_spacing_lp.as_ref()) {
            lp_computed(lp)
        } else {
            px(i.word_spacing)
        },
        "text-shadow" if i.text_shadow.is_empty() => "none".into(),
        "text-shadow" => i.text_shadow.iter().map(|s| {
            format!("{} {} {} {}", color(s.color.unwrap_or(i.color)), px(s.x), px(s.y), px(s.blur))
        }).collect::<Vec<_>>().join(", "),
        "tab-size" => match i.tab_size {
            crate::TabSize::Spaces(n) => n.to_string(),
            crate::TabSize::Px(v) => px(v),
        },
        "transform" => {
            let origin = crate::TransformOrigin { x: LengthPercentage::Px(0.0), y: LengthPercentage::Px(0.0) };
            let (bw, bh) = border_box.map_or((0.0, 0.0), |r| (r.width, r.height));
            let rect = Rect::new(0.0, 0.0, bw, bh);
            match crate::resolve_transform_matrix3d(&b.transform, &origin, rect) {
                Some(m) => format!("matrix3d({})", m.map(num).join(", ")),
                None => crate::resolve_transform_matrix(&b.transform, &origin, rect)
                    .map_or_else(|| "none".into(), |m| format!("matrix({})", m.map(num).join(", "))),
            }
        }
        // CSS Transforms 2 §5: the shortest form that keeps every given component.
        "translate" => b.translate.as_ref().map_or_else(|| "none".into(), |(x, y, z)| match (y, *z != 0.0) {
            (_, true) => format!("{} {} {}", lp_computed(x), lp_computed(y), px(*z)),
            (LengthPercentage::Px(y), _) if *y == 0.0 => lp_computed(x),
            _ => format!("{} {}", lp_computed(x), lp_computed(y)),
        }),
        "rotate" => b.rotate.map_or_else(|| "none".into(), |(axis, angle)| {
            let deg = (f64::from(angle).to_degrees() * 1e4).round() / 1e4;
            let deg = if deg == 0.0 { 0.0 } else { deg };
            let neg = if -deg == 0.0 { 0.0 } else { -deg };
            match axis {
                [x, y, z] if x == 0.0 && y == 0.0 && z > 0.0 => format!("{deg}deg"),
                [x, y, z] if x == 0.0 && y == 0.0 && z < 0.0 => format!("{neg}deg"),
                [x, y, z] if y == 0.0 && z == 0.0 && x > 0.0 => format!("x {deg}deg"),
                [x, y, z] if y == 0.0 && z == 0.0 && x < 0.0 => format!("x {neg}deg"),
                [x, y, z] if x == 0.0 && z == 0.0 && y > 0.0 => format!("y {deg}deg"),
                [x, y, z] if x == 0.0 && z == 0.0 && y < 0.0 => format!("y {neg}deg"),
                [x, y, z] => format!("{x} {y} {z} {deg}deg"),
            }
        }),
        "scale" => b.scale.map_or_else(|| "none".into(), |[x, y, z]| match (x == y, z == 1.0) {
            (_, false) => format!("{} {} {}", num(x), num(y), num(z)),
            (true, _) => num(x),
            _ => format!("{} {}", num(x), num(y)),
        }),
        "backface-visibility" => if b.backface_hidden { "hidden" } else { "visible" }.into(),
        "will-change" => if b.will_change.is_empty() { "auto".into() } else { b.will_change.join(", ") },
        "transform-origin" => {
            let (bw, bh) = border_box.map_or((0.0, 0.0), |r| (r.width, r.height));
            let z = b.ext.as_ref().map_or(0.0, |e| e.transform_origin_z);
            if z != 0.0 {
                format!("{} {} {}", lp(&b.transform_origin.x, bw), lp(&b.transform_origin.y, bh), px(z))
            } else {
                format!("{} {}", lp(&b.transform_origin.x, bw), lp(&b.transform_origin.y, bh))
            }
        }
        "grid-template" => {
            let rows = serialize_computed_property_with_grid(style, border_box, content_box, cb_size, used_grid, "grid-template-rows");
            let cols = serialize_computed_property_with_grid(style, border_box, content_box, cb_size, used_grid, "grid-template-columns");
            let area_s = areas(&b.grid_template_areas, b.ext.as_ref().and_then(|e| e.grid_areas_dims));
            crate::grid_shorthand::rebuild_grid_template(&rows, &cols, &area_s)
        }
        "grid-template-columns" | "grid-template-rows" => {
            let cols = key == "grid-template-columns";
            let prop_id = if cols { PropId::GridTemplateColumns } else { PropId::GridTemplateRows };
            if let Some(sub) = b.ext.as_ref().and_then(|e| e.extra(prop_id)) {
                return sub.to_owned();
            }
            let entries = if cols { &b.grid_template_columns } else { &b.grid_template_rows };
            let rnames = b.ext.as_ref().and_then(|e| {
                if cols { e.grid_col_repeat_names.as_deref() } else { e.grid_row_repeat_names.as_deref() }
            });
            match content_box {
                Some(cb) if matches!(b.display, Display::Grid | Display::InlineGrid) && !entries.is_empty() => match used_grid {
                    // The sizes layout gave the explicit tracks.
                    Some((c, r)) => used_tracks(entries, if cols { c } else { r }, rnames),
                    None => {
                        let (avail, gap) = if cols { (cb.width, &b.column_gap) } else { (cb.height, &b.row_gap) };
                        let stretch = if cols { b.justify_content_stretch } else { b.align_content == AlignContent::Stretch };
                        used_tracks(entries, &crate::layout_props::resolve_template_tracks_px(entries, avail, gap.resolve(avail), stretch), rnames)
                    }
                },
                _ if !matches!(b.display, Display::Grid | Display::InlineGrid)
                    && crate::layout_props::has_intrinsic_auto_repeat(entries) => "none".into(),
                _ => tracks(entries, rnames),
            }
        }
        "grid-auto-columns" => if b.grid_auto_columns.is_empty() { "auto".into() } else { b.grid_auto_columns.iter().map(track).collect::<Vec<_>>().join(" ") },
        "grid-auto-rows" => if b.grid_auto_rows.is_empty() { "auto".into() } else { b.grid_auto_rows.iter().map(track).collect::<Vec<_>>().join(" ") },
        "grid-auto-flow" => match b.grid_auto_flow {
            GridAutoFlow::Row => "row", GridAutoFlow::Column => "column",
            GridAutoFlow::RowDense => "dense", GridAutoFlow::ColumnDense => "column dense",
        }.into(),
        "grid-column-start" => grid_line(&b.grid_column_start),
        "grid-column-end" => grid_line(&b.grid_column_end),
        "grid-row-start" => grid_line(&b.grid_row_start),
        "grid-row-end" => grid_line(&b.grid_row_end),
        "grid-column" => grid_pair_short(&b.grid_column_start, &b.grid_column_end),
        "grid-row" => grid_pair_short(&b.grid_row_start, &b.grid_row_end),
        "grid-area" => grid_area_short(&b.grid_row_start, &b.grid_column_start, &b.grid_row_end, &b.grid_column_end),
        k if k.starts_with("animation") || k.starts_with("transition") => {
            let initial = crate::AnimProps::default();
            let a = b.anim.as_deref().unwrap_or(&initial);
            if matches!(k, "transition" | "animation") {
                a.shorthand_value(k)
            } else {
                PropId::from_name(k).and_then(|id| a.css_value(id)).unwrap_or_default()
            }
        }
        k => {
            let (group, name) = k.split_once('-').unwrap_or((k, ""));
            let s = name.split('-').next().and_then(side);
            match (group, s, name.rsplit('-').next()) {
                ("margin", Some(s), _) => size(b.margin.side(s), w, "auto"),
                ("padding", Some(s), _) => lp(b.padding.side(s), w),
                ("border", Some(s), Some("width")) => px(edge(b, s)),
                ("border", Some(s), Some("style")) => keyword(b.border_style[s]),
                ("border", Some(s), Some("color")) => color_of(border_color_id(s), b.border_color[s]),
                ("border", Some(s), _) if !name.contains('-') => border_side(s),
                ("border", _, Some("radius")) => {
                    let corner = ["top-left", "top-right", "bottom-right", "bottom-left"]
                        .iter().position(|c| name.strip_suffix("-radius") == Some(*c));
                    corner.map(|c| {
                        let hs = lp_computed(&b.border_radius[c]);
                        if let Some(vr) = b.ext.as_ref().and_then(|e| e.border_radius_v.as_ref()) {
                            let vs = lp_computed(&vr[c]);
                            if vs != hs { return format!("{hs} {vs}"); }
                        }
                        hs
                    }).unwrap_or_default()
                }
                _ => String::new(),
            }
        }
    }
}

fn edge(b: &BoxStyle, s: usize) -> f32 {
    let e = b.border_width;
    [e.top, e.right, e.bottom, e.left][s]
}
