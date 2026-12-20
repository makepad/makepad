#![forbid(unsafe_code)]
//! `getComputedStyle` serialization (CSSOM §9): resolved values of every
//! property the cascade computes.

use crate::cssom_serialize_fx::{clip_path, filters};
pub(crate) use crate::cssom_serialize_fx::{format_filter, image};
use crate::style::*;
use crate::tokenizer::{quoted_string, serialize};
use crate::values::{LengthOrAuto, LengthPercentage};
use crate::grid_tracks::RepeatNames;
use crate::layout_props::{GridLine, TrackBreadth, TrackEntry, TrackRepeat, TrackSize};
use makepad_web_types::{Color, Rect, Size};
use std::ops::Range;

/// `top right bottom left`, collapsed to the shortest form that keeps them.
pub(crate) fn sides<T>([top, right, bottom, left]: [T; 4]) -> String
where
    T: std::fmt::Display + PartialEq + Into<String>,
{
    if right != left {
        format!("{top} {right} {bottom} {left}")
    } else if top != bottom {
        format!("{top} {right} {bottom}")
    } else if top != right {
        format!("{top} {right}")
    } else {
        top.into()
    }
}

pub(crate) fn color(c: Color) -> String {
    if c.a == 255 {
        format!("rgb({}, {}, {})", c.r, c.g, c.b)
    } else {
        format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, alpha(c.a))
    }
}

pub(crate) fn color_of(style: &ComputedStyle, id: PropId, fallback: Color) -> String {
    let b = &style.box_style;
    if id == PropId::OutlineColor && b.paint.outline_auto && b.paint.outline_color_current
        && b.ext.as_ref().and_then(|e| e.deferred_color(id)).is_none_or(|v| crate::shorthand::ident_in(v, &["auto"]))
    {
        return "auto".into();
    }
    style.color_css(id).map(str::to_owned).unwrap_or_else(|| color(fallback))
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
        C::WithZeroPercent(l) if *l < 0.0 => format!("0% - {}", px(-l)),
        C::WithZeroPercent(l) => format!("0% + {}", px(*l)),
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
        C::Random { fixed, bounds } => {
            let args = [&bounds.0, &bounds.1].into_iter().chain(bounds.2.as_ref());
            let percent = args.clone().all(|a| matches!(a, C::Value { px: 0.0, .. }));
            let bounds = args.map(|a| fmt_calc_node_ctx(a, percent)).collect::<Vec<_>>().join(", ");
            format!("random(fixed {fixed}, {bounds})")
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
                C::Min(_) | C::Max(_) | C::Abs(_) | C::Sign(_) | C::Hypot(_) | C::Random { .. } => fmt_calc_node_inner(inner),
                C::Value { px: l, percent } if *l == 0.0 && *percent != 0.0 => format!("{percent}%"),
                C::Value { px: l, percent } if *l < 0.0 => format!("calc({percent}% - {})", px(-l)),
                C::Value { px: l, percent } => format!("calc({percent}% + {})", px(*l)),
                _ => format!("calc({})", fmt_calc_node_inner(inner)),
            }
        }
    }
}

pub(crate) fn size_computed(v: &LengthOrAuto, auto: &str) -> String {
    match v {
        LengthOrAuto::Length(l) => lp_computed(l),
        LengthOrAuto::Auto => auto.to_owned(),
        LengthOrAuto::FitContent(Some(l)) => format!("fit-content({})", lp_computed(l)),
        LengthOrAuto::FitContent(None) => "fit-content".into(),
        LengthOrAuto::Stretch(Some(l)) => format!("stretch({})", lp_computed(l)),
        LengthOrAuto::Stretch(None) => "stretch".into(),
        k => keyword(k),
    }
}

fn counter_list(list: &crate::counters::CounterList) -> String {
    if list.is_empty() {
        return "none".into();
    }
    let one = |(n, v): (&str, i64)| {
        if v == i64::from(crate::counters::REVERSED_AUTO) && n.starts_with("reversed(") { n.to_owned() } else { format!("{n} {v}") }
    };
    list.values().map(one).collect::<Vec<_>>().join(" ")
}

pub(crate) fn content_items(items: &[ContentItem]) -> String {
    let style = |s: &ListStyleType| if *s == ListStyleType::Decimal { String::new() } else { format!(", {}", crate::counters::style_css(*s)) };
    let one = |i: &ContentItem| match i {
        ContentItem::Text(s) => quoted_string(s),
        ContentItem::Counter { name, style: s } => format!("counter({}{})", crate::cssom::css_escape(name), style(s)),
        ContentItem::Counters { name, sep, style: s } => {
            format!("counters({}, {}{})", crate::cssom::css_escape(name), quoted_string(sep), style(s))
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

pub(crate) fn num(v: f32) -> String {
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

pub(crate) fn lp(v: &LengthPercentage, base: f32) -> String {
    px(v.resolve(base))
}

pub(crate) fn size(v: &LengthOrAuto, base: f32, auto: &str) -> String {
    match v {
        LengthOrAuto::Length(l) => lp(l, base),
        _ => size_computed(v, auto),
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
        TrackSize::FitContent(l) => format!("fit-content({})", lp_computed(l)),
    }
}

/// `[a b]`.
fn line_names(n: &[impl std::borrow::Borrow<str>]) -> String {
    format!("[{}]", n.join(" "))
}

/// The parser stores repeat names in template order. Walk both lists together,
/// preserving first-match lookup for manually populated, unordered styles.
fn track_entries<'a>(entries: &'a [TrackEntry], names: Option<&'a [RepeatNames]>)
    -> impl Iterator<Item = (&'a TrackEntry, &'a [Vec<String>])>
{
    let mut groups = names.unwrap_or_default();
    let ordered = groups.is_sorted_by_key(|group| group.0);
    entries.iter().enumerate().map(move |(index, entry)| {
        let group = if !matches!(entry, TrackEntry::Repeat(..)) {
            None
        } else if ordered {
            while groups.first().is_some_and(|g| g.0 < index) { groups = &groups[1..]; }
            groups.first().filter(|g| g.0 == index)
        } else {
            groups.iter().find(|g| g.0 == index)
        };
        (entry, group.map(|g| g.1.as_slice()).unwrap_or_default())
    })
}

/// A grid container's resolved track list (CSSOM §9): used sizes of the
/// explicit tracks with their line names.
/// The track list with used sizes: `sizes` holds one entry per explicit
/// track, the tracks of an auto repeat being all those the fixed entries
/// leave over; line names stay where they were declared.
fn used_tracks(entries: &[TrackEntry], sizes: &[f32], repeat_names: Option<&[RepeatNames]>) -> String {
    let fixed: usize = entries.iter().map(|e| match e {
        TrackEntry::Size(_) => 1,
        TrackEntry::Repeat(TrackRepeat::Count(n), s) => *n as usize * s.len(),
        _ => 0,
    }).sum();
    let auto = sizes.len().saturating_sub(fixed);
    let mut sizes = sizes.iter();
    let mut out = Vec::new();
    let mut pending: Vec<&str> = Vec::new();
    let flush = |pending: &mut Vec<&str>, out: &mut Vec<String>| {
        if !pending.is_empty() {
            out.push(line_names(pending));
            pending.clear();
        }
    };
    for (entry, lines) in track_entries(entries, repeat_names) {
        let (count, repeats) = match entry {
            TrackEntry::LineNames(names) => {
                pending.extend(names.iter().map(String::as_str));
                continue;
            }
            TrackEntry::Size(_) => (1, 1),
            TrackEntry::Repeat(TrackRepeat::Count(n), tracks) => (tracks.len(), *n as usize),
            TrackEntry::Repeat(_, tracks) => (tracks.len(), auto.checked_div(tracks.len()).unwrap_or(0)),
        };
        for _ in 0..repeats {
            for i in 0..=count {
                if let Some(slot) = lines.get(i) {
                    pending.extend(slot.iter().map(String::as_str));
                }
                if i < count {
                    flush(&mut pending, &mut out);
                    if let Some(v) = sizes.next() { out.push(px(*v)); }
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

fn tracks(entries: &[TrackEntry], repeat_names: Option<&[RepeatNames]>) -> String {
    if entries.is_empty() {
        return "none".into();
    }
    let list: Vec<String> = track_entries(entries, repeat_names).map(|(entry, lines)| match entry {
        TrackEntry::LineNames(n) => line_names(n),
        TrackEntry::Size(t) => track(t),
        TrackEntry::Repeat(count, sizes) => {
            let count = match count {
                TrackRepeat::Count(n) => n.to_string(),
                TrackRepeat::AutoFill => "auto-fill".into(),
                TrackRepeat::AutoFit => "auto-fit".into(),
            };
            let mut inner = Vec::new();
            for i in 0..=sizes.len() {
                if let Some(slot) = lines.get(i).filter(|s| !s.is_empty()) {
                    inner.push(line_names(slot));
                }
                if let Some(size) = sizes.get(i) { inner.push(track(size)); }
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

fn placed_lines(lines: &[&GridLine]) -> String {
    grid_placement(lines, GridLine::is_bare_name, grid_line)
}

/// Drop trailing grid lines whose values would follow from the remaining
/// ones. Specified lines can contain unevaluated math, unlike computed lines.
pub(crate) fn grid_placement<T: Default + PartialEq>(
    lines: &[&T],
    is_bare_name: impl Fn(&T) -> bool,
    text: impl Fn(&T) -> String,
) -> String {
    let mut n = lines.len();
    while n > 1 {
        let source = lines[crate::grid_tracks::placement_source(n - 1)];
        let last = lines[n - 1];
        let implied = if is_bare_name(source) { last == source } else { *last == T::default() };
        if !implied { break; }
        n -= 1;
    }
    let mut out = text(lines[0]);
    for line in &lines[1..n] {
        out.push_str(" / ");
        out.push_str(&text(line));
    }
    out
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
    let ranged = used_grid.map(|(c, r)| (c, r, 0..c.len(), 0..r.len()));
    serialize_computed_property_with_grid_range(style, border_box, content_box, cb_size, ranged, prop)
}

fn decoration_thickness(b: &crate::BoxStyle) -> Option<String> {
    b.paint.text_decoration_thickness.as_ref().map(lp_computed)
        .or_else(|| b.ext.as_ref()?.extra(PropId::TextDecorationThickness).map(str::to_owned))
}

/// [`serialize_computed_property_with_grid`] with every used track of the grid:
/// `used_grid` is `(columns, rows, explicit columns, explicit rows)`. CSS Grid 2
/// §7.2.6: the resolved value lists each track, implicit ones included, so the
/// leading implicit tracks come before the explicit ones and the trailing ones after.
pub fn serialize_computed_property_with_grid_range(
    style: &ComputedStyle,
    border_box: Option<Rect>,
    content_box: Option<Rect>,
    cb_size: Size,
    used_grid: Option<(&[f32], &[f32], Range<usize>, Range<usize>)>,
    prop: &str,
) -> String {
    let b = &style.box_style;
    let i = &style.inherited;
    if prop.starts_with("--") {
        if prop.starts_with(crate::mixin::PRIVATE) { return String::new() }
        let Some(tokens) = style.custom_properties.get(prop) else { return String::new() };
        if let Some(spans) = style.custom_properties.spelling(prop) {
            return crate::tokenizer::serialize_spelled(tokens, spans.iter().map(|(r, s)| (r.clone(), s.as_ref())));
        }
        return serialize(tokens);
    }
    let key = prop.to_ascii_lowercase();
    let key = crate::logical::computed_physical_name(&key, i.used_writing_space());
    // Shorthands recurse with the original geometry. Convert only on entry
    // to the longhand serializer so nested reads never divide twice.
    let zoom = (i.effective_zoom() as f32).max(f32::MIN_POSITIVE);
    let local = |r: Rect| Rect::new(r.x / zoom, r.y / zoom, r.width / zoom, r.height / zoom);
    let local_cb = Size::new(cb_size.width / zoom, cb_size.height / zoom);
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
    if matches!(key, "alignment-baseline" | "baseline-shift") {
        return crate::svg_props::vertical_component(b, PropId::from_name(key).unwrap());
    }
    if let Some(s) = crate::extra_props::serialize_computed_extra(b, i, border_box.map(local), key) {
        return s;
    }
    if let Some(s) = crate::cssom_serialize_bg::serialize_edges_and_layers(style, border_box.map(local), local_cb, key) {
        return s;
    }
    match key {
        // A discrete position or float animation can put an inline box out
        // of flow after the cascade's display transformations.
        "display" => b.ext.as_ref().and_then(|e| e.display_css).map(str::to_owned).unwrap_or_else(|| {
            let display = if style.is_out_of_flow() || b.float != crate::Float::None { b.display.blockify() } else { b.display };
            if let Some(name) = b.ext.as_ref().and_then(|e| e.layout_name.as_deref()) {
                return crate::layout_props::layout_css(display, name);
            }
            keyword(display)
        }),
        "-webkit-line-clamp" => {
            let cont = crate::props_ext::computed_str(b, i, PropId::Continue);
            let ellipsis = crate::props_ext::computed_str(b, i, PropId::BlockEllipsis);
            let lines = crate::props_ext::computed_str(b, i, PropId::MaxLines);
            match (b.misc.line_clamp, cont, ellipsis) {
                (Some(n), "-webkit-legacy", "ellipsis") if lines == n.to_string() => n.to_string(),
                (None, "normal", "no-ellipsis") => "none".into(),
                _ => String::new(),
            }
        }
        "line-clamp" => match &b.misc.std_line_clamp {
            None => "none".into(),
            Some(clamp) => {
                let lines = match clamp.lines {
                    Some(n) if b.misc.std_line_clamp_auto => format!("{n} auto"),
                    Some(n) => n.to_string(),
                    None => "auto".into(),
                };
                match clamp.ellipsis.as_deref() {
                    Some("\u{2026}") => lines,
                    Some(text) => format!("{lines} {}", quoted_string(text)),
                    None => format!("{lines} no-ellipsis"),
                }
            }
        },
        "-webkit-box-orient" => if b.misc.box_orient_vertical { "vertical" } else { "horizontal" }.into(),
        "position" => keyword(b.position),
        "float" => b.ext.as_ref().and_then(|e| e.float_logical).map(str::to_owned).unwrap_or_else(|| keyword(b.float)),
        "clear" => b.ext.as_ref().and_then(|e| e.clear_logical).map(str::to_owned).unwrap_or_else(|| keyword(b.clear)),
        "box-sizing" => keyword(b.limits.box_sizing),
        "visibility" => keyword(i.visibility),
        "direction" => keyword(i.direction),
        "text-align" => i.ext.as_ref().and_then(|e| e.text_align_css).map(str::to_owned).unwrap_or_else(|| keyword(i.text_align)),
        "white-space" => if i.white_space == WhiteSpace::NoWrap { "nowrap".into() } else { keyword(i.white_space) },
        "text-transform" => i.ext.as_ref().and_then(|e| e.text_transform_css.clone()).unwrap_or_else(|| keyword(i.text_transform)),
        "overflow-wrap" => keyword(i.overflow_wrap),
        "word-break" => i.ext.as_ref().and_then(|e| e.word_break_css).map(str::to_owned).unwrap_or_else(|| keyword(i.word_break)),
        // The stored text names the cursor only while its keyword still maps to `i.cursor`.
        "cursor" => i.ext.as_ref().and_then(|e| e.extra(PropId::Cursor))
            .filter(|s| crate::Cursor::for_keyword(s.rsplit([',', ' ']).next().unwrap_or(s)) == i.cursor)
            .map(str::to_owned).unwrap_or_else(|| keyword(i.cursor)),
        "pointer-events" => crate::cascade_text::POINTER_EVENTS.iter()
            .find(|(_, value)| *value == i.pointer_events).expect("pointer-events keyword").0.to_owned(),
        "list-style-type" => crate::counters::computed_style_type(i),
        "list-style" => {
            let kind = crate::counters::computed_style_type(i);
            let position = crate::props_ext::computed_str(b, i, PropId::ListStylePosition);
            let image = crate::props_ext::computed_color(b, i, PropId::ListStyleImage);
            if b.ext.as_ref().is_some_and(|e| e.is_marker) {
                format!("{position} {image} {kind}")
            } else {
                crate::counters::format_list_style(&kind, position, &image)
            }
        }
        "border-collapse" => keyword(i.border_collapse),
        "table-layout" => keyword(b.misc.table_layout),
        "border-spacing" => {
            let (x, y) = (px(i.border_spacing_h), px(i.border_spacing_v));
            if x == y { x } else { format!("{x} {y}") }
        }
        "color" => color_of(style, PropId::Color, i.color),
        "color-scheme" => i.ext.as_ref().and_then(|e| e.extra(PropId::ColorScheme))
            .map(str::to_owned).unwrap_or_else(|| i.color_scheme.css()),
        "accent-color" if style.is_current_color(PropId::AccentColor) =>
            color_of(style, PropId::Color, i.color),
        "accent-color" => i.accent_color.map_or_else(|| "auto".into(), color),
        // The resolved value is the used colour (CSS UI 4 §5.1).
        "caret-color" => {
            let caret = if style.is_current_color(PropId::CaretColor) || i.caret_color.is_none() {
                color_of(style, PropId::Color, i.color)
            } else { color(i.caret_color.unwrap_or(i.color)) };
            match i.ext.as_ref().and_then(|e| e.extra(PropId::CaretColor)) {
                Some(text) => format!("{caret} {text}"),
                None => caret,
            }
        }
        "font-family" => crate::fonts_props::computed_family(i),
        "font-size" => px(i.font_size),
        "font-weight" => i.computed_font_weight().to_string(),
        "font-style" => i.ext.as_ref().and_then(|e| e.extra(PropId::FontStyle)).map(str::to_owned)
            .unwrap_or_else(|| (if i.font_italic { "italic" } else { "normal" }).into()),
        "line-height" => match i.line_height {
            LineHeight::Normal => "normal".into(),
            LineHeight::Number(n) => px(n * i.font_size),
            LineHeight::Px(v) => px(v),
        },
        "font" => {
            let core = |name| serialize_computed_property(style, border_box, content_box, cb_size, name);
            crate::fonts_props::computed_font(
                [core("font-style"), core("font-weight"), core("font-size"), core("line-height"), core("font-family")],
                i, b,
            )
        }
        "text-indent" => {
            let mut out = lp_computed(&i.text_indent);
            let flags = i.ext.as_ref().map_or(0, |e| e.text_indent_flags);
            if flags & 1 != 0 { out.push_str(" hanging"); }
            if flags & 2 != 0 { out.push_str(" each-line"); }
            out
        }
        "width" | "height" => match (border_box, content_box) {
            (Some(bb), Some(cb)) if !matches!(b.display, Display::Inline | Display::Contents) => {
                let r = if b.limits.box_sizing == BoxSizing::BorderBox { bb } else { cb };
                px((if key == "width" { r.width } else { r.height }) / zoom)
            }
            _ => size_computed(if key == "width" { &b.width } else { &b.height }, "auto"),
        },
        "min-width" => size_computed(&b.limits.min_width, "auto"),
        "min-height" => size_computed(&b.limits.min_height, "auto"),
        "max-width" => size_computed(&b.limits.max_width, "none"),
        "max-height" => size_computed(&b.limits.max_height, "none"),
        "z-index" => b.pos.z_index.map_or_else(|| "auto".into(), |z| z.to_string()),
        "opacity" if b.ext.as_ref().and_then(|e| e.extra(crate::PropId::Opacity)) == Some("auto") => "auto".into(),
        "opacity" => num(b.fx.opacity),
        "mix-blend-mode" => keyword(b.fx.mix_blend_mode),
        "object-fit" => b.ext.as_ref().and_then(|e| e.object_fit_css).map(str::to_owned).unwrap_or_else(|| keyword(b.misc.object_fit)),
        "object-position" => format!("{} {}", lp_computed(&b.misc.object_position.x), lp_computed(&b.misc.object_position.y)),
        "text-overflow" => b.ext.as_ref().and_then(|e| e.text_overflow_str.as_deref())
            .map(quoted_string)
            .unwrap_or_else(|| keyword(b.misc.text_overflow)),
        "isolation" => keyword(b.fx.isolation),
        "outline-width" => px(b.paint.outline_width),
        "outline-style" => b.outline_style_css(),
        "outline-color" => color_of(style, PropId::OutlineColor, b.paint.outline_color),
        "outline-offset" => b.ext.as_ref().and_then(|e| e.extra(PropId::OutlineOffset))
            .map_or_else(|| px(b.paint.outline_offset), str::to_owned),
        "outline" => format!(
            "{} {} {}", px(b.paint.outline_width), b.outline_style_css(),
            color_of(style, PropId::OutlineColor, b.paint.outline_color),
        ),
        "box-shadow" if b.paint.box_shadow.is_empty() => "none".into(),
        "box-shadow" => b.paint.box_shadow.iter().map(|s| format!(
            "{} {} {} {} {}{}", color(s.color), px(s.offset_x), px(s.offset_y), px(s.blur), px(s.spread),
            if s.inset { " inset" } else { "" }
        )).collect::<Vec<_>>().join(", "),
        "flex-direction" => keyword(b.flex_direction),
        "flex-wrap" | "flex-flow" => {
            let extra = b.ext.as_ref().and_then(|e| e.extra(PropId::FlexWrap));
            let wrap = crate::extra_props::flex_wrap_css(b.flex_wrap, extra);
            if key == "flex-flow" { format!("{} {wrap}", keyword(b.flex_direction)) } else { wrap.to_owned() }
        }
        "flex-grow" => num(b.limits.flex_grow),
        "flex-shrink" => num(b.limits.flex_shrink),
        "flex-basis" | "flex" => {
            let basis = size_computed(&b.limits.flex_basis, "auto");
            if key == "flex" { format!("{} {} {basis}", num(b.limits.flex_grow), num(b.limits.flex_shrink)) } else { basis }
        }
        "aspect-ratio" => crate::layout_props::serialize_aspect_ratio(b.limits.aspect_ratio),
        "grid-template-areas" => areas(&b.grid.grid_template_areas, b.ext.as_ref().and_then(|e| e.grid_areas_dims)),
        "order" => b.pos.order.to_string(),
        "row-gap" | "column-gap" | "gap" => {
            let row = || if b.row_gap_is_normal() { "normal".to_owned() } else { lp_computed(&b.limits.row_gap) };
            let col = || if b.column_gap_is_normal() { "normal".to_owned() } else { lp_computed(&b.limits.column_gap) };
            match key {
                "row-gap" => row(),
                "column-gap" => col(),
                _ => crate::props_ext::format_pair(&row(), &col()),
            }
        }
        "vertical-align" => {
            let parts = crate::svg_props::VERTICAL.map(|id| crate::svg_props::vertical_component(b, id));
            crate::svg_props::format_vertical(parts.each_ref().map(String::as_str))
        }
        "text-decoration-line" => b.paint.text_decoration_line.css(),
        "text-decoration" => {
            // Line, thickness, style and color, leaving out initial values.
            let p = &b.paint;
            let parts = [
                Some(p.text_decoration_line.css()).filter(|l| l != "none"),
                decoration_thickness(b),
                Some(keyword(p.text_decoration_style)).filter(|s| s != "solid"),
                p.text_decoration_color.map(color),
            ];
            let parts: Vec<String> = parts.into_iter().flatten().collect();
            if parts.is_empty() { "none".into() } else { parts.join(" ") }
        }
        "text-decoration-color" => color_of(style, PropId::TextDecorationColor, b.paint.text_decoration_color.unwrap_or(i.color)),
        "content" => if let Some(s) = b.ext.as_ref().and_then(|e| e.content_css.as_deref().or_else(|| e.extra(PropId::Content))) {
            s.to_owned()
        } else {
            match &b.misc.content {
                Content::Normal => "normal".into(),
                Content::None => "none".into(),
                Content::Text(s) => quoted_string(s),
                Content::Items(items) => content_items(items),
            }
        },
        "clip-path" => b.ext.as_ref().and_then(|e| e.extra(PropId::ClipPath)).map(str::to_owned).unwrap_or_else(|| clip_path(&b.fx.clip_path)),
        "filter" => b.ext.as_ref().and_then(|e| e.filter_css.clone()).unwrap_or_else(|| filters(&b.fx.filter)),
        "backdrop-filter" => b.ext.as_ref().and_then(|e| e.backdrop_filter_css.clone()).unwrap_or_else(|| filters(&b.fx.backdrop_filter)),
        "container-type" => crate::container::serialize_container_type(b.fx.container_type, b.fx.scroll_state_container, b.fx.anchored_container),
        "container-name" => container_names(&b.fx.container_names),
        "container" => {
            let names = container_names(&b.fx.container_names);
            let kind = crate::container::serialize_container_type(b.fx.container_type, b.fx.scroll_state_container, b.fx.anchored_container);
            if kind == "normal" { names } else { format!("{names} / {kind}") }
        }
        "counter-reset" => counter_list(&b.misc.counter_reset),
        "counter-increment" => counter_list(&b.misc.counter_increment),
        "counter-set" => counter_list(&b.misc.counter_set),
        "quotes" => match &i.quotes {
            crate::counters::Quotes::Auto => "auto".into(),
            crate::counters::Quotes::MatchParent => "match-parent".into(),
            crate::counters::Quotes::None => "none".into(),
            crate::counters::Quotes::Pairs(pairs) => {
                pairs.iter().flat_map(|(open, close)| [quoted_string(open), quoted_string(close)]).collect::<Vec<_>>().join(" ")
            }
        },
        "clip" => match b.fx.clip {
            None => "auto".into(),
            Some(edges) => format!("rect({})", edges.map(|e| e.map_or_else(|| "auto".into(), px)).join(", ")),
        },
        "text-decoration-style" => keyword(b.paint.text_decoration_style),
        "text-decoration-thickness" => decoration_thickness(b).unwrap_or_else(|| "auto".into()),
        "text-underline-offset" => i.underline_offset().map_or_else(|| "auto".into(), lp_computed),
        "text-emphasis-color" => crate::props_ext::computed_color(b, i, PropId::TextEmphasisColor),
        "text-emphasis" => format!(
            "{} {}",
            i.ext.as_ref().and_then(|e| e.extra(PropId::TextEmphasisStyle)).unwrap_or("none"),
            crate::props_ext::computed_color(b, i, PropId::TextEmphasisColor),
        ),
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
            let (bw, bh) = border_box.map(local).map_or((0.0, 0.0), |r| (r.width, r.height));
            let rect = Rect::new(0.0, 0.0, bw, bh);
            match crate::resolve_transform_matrix3d(&b.fx.transform, &origin, rect) {
                // CSS Transforms 2 §12: a matrix that is 2D serializes as `matrix()`.
                Some(m) if [2, 3, 6, 7, 8, 9, 11, 14].iter().all(|&k| m[k] == 0.0) && m[10] == 1.0 && m[15] == 1.0 => {
                    format!("matrix({})", [m[0], m[1], m[4], m[5], m[12], m[13]].map(num).join(", "))
                }
                Some(m) => format!("matrix3d({})", m.map(num).join(", ")),
                None => crate::resolve_transform_matrix(&b.fx.transform, &origin, rect)
                    .map_or_else(|| "none".into(), |m| format!("matrix({})", m.map(num).join(", "))),
            }
        }
        // CSS Transforms 2 §5: the shortest form that keeps every given component.
        "translate" => b.fx.translate.as_ref().map_or_else(|| "none".into(), |(x, y, z)| match (y, *z != 0.0) {
            (_, true) => format!("{} {} {}", lp_computed(x), lp_computed(y), px(*z)),
            (LengthPercentage::Px(y), _) if *y == 0.0 => lp_computed(x),
            _ => format!("{} {}", lp_computed(x), lp_computed(y)),
        }),
        "rotate" => b.fx.rotate.map_or_else(|| "none".into(), |(axis, angle)| {
            let deg = (f64::from(angle).to_degrees() * 1e4).round() / 1e4;
            let deg = if deg == 0.0 { 0.0 } else { deg };
            if let Some((prefix, negate)) = crate::transform::rotation_prefix(axis) {
                let deg = if negate && deg != 0.0 { -deg } else { deg };
                format!("{prefix}{deg}deg")
            } else {
                let [x, y, z] = axis;
                format!("{x} {y} {z} {deg}deg")
            }
        }),
        "scale" => b.fx.scale.map_or_else(|| "none".into(), |[x, y, z]| match (x == y, z == 1.0) {
            (_, false) => format!("{} {} {}", num(x), num(y), num(z)),
            (true, _) => num(x),
            _ => format!("{} {}", num(x), num(y)),
        }),
        "backface-visibility" => if b.fx.backface_hidden { "hidden" } else { "visible" }.into(),
        "will-change" => if b.fx.will_change.is_empty() { "auto".into() } else { b.fx.will_change.join(", ") },
        "transform-origin" => {
            let (bw, bh) = border_box.map(local).map_or((0.0, 0.0), |r| (r.width, r.height));
            let z = b.ext.as_ref().map_or(0.0, |e| e.transform_origin_z);
            if z != 0.0 {
                format!("{} {} {}", lp(&b.fx.transform_origin.x, bw), lp(&b.fx.transform_origin.y, bh), px(z))
            } else {
                format!("{} {}", lp(&b.fx.transform_origin.x, bw), lp(&b.fx.transform_origin.y, bh))
            }
        }
        "grid-template" => {
            let rows = serialize_computed_property_with_grid_range(style, border_box, content_box, cb_size, used_grid.clone(), "grid-template-rows");
            let cols = serialize_computed_property_with_grid_range(style, border_box, content_box, cb_size, used_grid, "grid-template-columns");
            let area_s = areas(&b.grid.grid_template_areas, b.ext.as_ref().and_then(|e| e.grid_areas_dims));
            crate::grid_shorthand::rebuild_grid_template(&rows, &cols, &area_s)
        }
        "grid-lanes" => {
            let read = |k| serialize_computed_property_with_grid_range(style, border_box, content_box, cb_size, used_grid.clone(), k);
            let (cols, rows) = (read("grid-template-columns"), read("grid-template-rows"));
            crate::grid_shorthand::format_grid_lanes_shorthand(&cols, &rows, &read("grid-template-areas"), &read("grid-lanes-direction"))
        }
        "grid-template-columns" | "grid-template-rows" => {
            let cols = key == "grid-template-columns";
            let axis = used_grid.map(|(c, r, ec, er)| if cols { (c, ec) } else { (r, er) });
            if let Some(sub) = crate::grid_shorthand::resolved_subgrid(b, cols, axis.clone(), content_box.is_some()) {
                return sub;
            }
            let (entries, rnames) = b.template_tracks(cols);
            let laid_out = !entries.is_empty() || axis.as_ref().is_some_and(|(sizes, _)| !sizes.is_empty());
            let scaled;
            let axis = if zoom == 1.0 { axis } else if let Some((sizes, range)) = axis {
                scaled = sizes.iter().map(|n| n / zoom).collect::<Vec<_>>();
                Some((scaled.as_slice(), range))
            } else { None };
            match content_box.map(local) {
                Some(cb) if matches!(b.display, Display::Grid | Display::InlineGrid) && laid_out => match axis {
                    // The sizes layout gave the tracks: implicit ones around the explicit grid.
                    Some((sizes, explicit)) => {
                        let end = explicit.end.min(sizes.len());
                        let start = explicit.start.min(end);
                        let mut out: Vec<String> = sizes[..start].iter().map(|v| px(*v)).collect();
                        if entries.is_empty() {
                            // Explicit tracks made by `grid-template-areas` alone have no entries.
                            out.extend(sizes[start..end].iter().map(|v| px(*v)));
                        } else {
                            let middle = used_tracks(entries, &sizes[start..end], rnames);
                            if !middle.is_empty() {
                                out.push(middle);
                            }
                        }
                        out.extend(sizes[end..].iter().map(|v| px(*v)));
                        out.join(" ")
                    }
                    None => {
                        let (avail, gap) = if cols { (cb.width, &b.limits.column_gap) } else { (cb.height, &b.limits.row_gap) };
                        let stretch = if cols { b.justify_content_stretch } else { b.align_content == AlignContent::Stretch };
                        used_tracks(entries, &crate::layout_props::resolve_template_tracks_px(entries, avail, gap.resolve(avail), stretch), rnames)
                    }
                },
                _ if !matches!(b.display, Display::Grid | Display::InlineGrid)
                    && crate::layout_props::has_intrinsic_auto_repeat(entries) => "none".into(),
                _ => tracks(entries, rnames),
            }
        }
        "grid-auto-columns" => if b.grid.grid_auto_columns.is_empty() { "auto".into() } else { b.grid.grid_auto_columns.iter().map(track).collect::<Vec<_>>().join(" ") },
        "grid-auto-rows" => if b.grid.grid_auto_rows.is_empty() { "auto".into() } else { b.grid.grid_auto_rows.iter().map(track).collect::<Vec<_>>().join(" ") },
        "grid-auto-flow" => b.grid.grid_auto_flow.css().into(),
        "grid-column-start" => grid_line(&b.grid.grid_column_start),
        "grid-column-end" => grid_line(&b.grid.grid_column_end),
        "grid-row-start" => grid_line(&b.grid.grid_row_start),
        "grid-row-end" => grid_line(&b.grid.grid_row_end),
        "grid-column" => placed_lines(&[&b.grid.grid_column_start, &b.grid.grid_column_end]),
        "grid-row" => placed_lines(&[&b.grid.grid_row_start, &b.grid.grid_row_end]),
        "grid-area" => placed_lines(&[&b.grid.grid_row_start, &b.grid.grid_column_start, &b.grid.grid_row_end, &b.grid.grid_column_end]),
        k if k.starts_with("animation") || k.starts_with("transition") => {
            let initial = crate::AnimProps::default();
            let a = b.anim.as_deref().unwrap_or(&initial);
            if k == "animation-duration" && crate::props_ext::computed_str(b, i, PropId::AnimationTimeline) != "auto" {
                return if a.animation_duration.is_empty() { "auto".into() } else {
                    a.animation_duration.iter().map(|d| d.map_or_else(|| "auto".into(), |v| format!("{v}s")))
                        .collect::<Vec<_>>().join(", ")
                };
            }
            if matches!(k, "transition" | "animation") {
                a.shorthand_value(k)
            } else {
                PropId::from_name(k).and_then(|id| a.css_value(id)).unwrap_or_default()
            }
        }
        _ => crate::logical::computed_shorthand(key, i.used_writing_space(), |name| {
            serialize_computed_property(style, border_box, content_box, cb_size, name)
        }).unwrap_or_default(),
    }
}

fn container_names(names: &[String]) -> String {
    if names.is_empty() {
        return "none".into();
    }
    names.iter().map(|n| crate::cssom::css_escape(n)).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ua::tests::El;
    use crate::{parse_inline_style, StyleEngine};

    #[test]
    fn named_repeats_keep_first_match_and_merge_adjacent_lines() {
        let size = TrackSize::Single(TrackBreadth::Auto);
        let entries = [
            TrackEntry::LineNames(vec!["lead".into()]),
            TrackEntry::Repeat(TrackRepeat::Count(2), vec![size.clone(), size.clone()]),
            TrackEntry::Size(size.clone()),
            TrackEntry::Repeat(TrackRepeat::Count(1), vec![size]),
        ];
        let mut names: Vec<RepeatNames> = vec![
            (3, vec![vec!["end".into()], vec![]]),
            (1, vec![vec!["a".into()], vec!["b".into()], vec!["c".into()]]),
            (1, vec![vec!["later".into()]]),
        ];
        let check = |names: &[RepeatNames]| {
            assert_eq!(tracks(&entries, Some(names)), "[lead] repeat(2, [a] auto [b] auto [c]) auto repeat(1, [end] auto)");
            assert_eq!(used_tracks(&entries, &[1., 2., 3., 4., 5., 6.], Some(names)),
                "[lead a] 1px [b] 2px [c a] 3px [b] 4px [c] 5px [end] 6px");
        };
        check(&names);
        names.sort_by_key(|group| group.0);
        check(&names);
    }

    #[test]
    fn grid_placement_omits_only_implied_lines() {
        let engine = StyleEngine::new();
        for (name, value, specified, computed) in [
            ("grid-area", "hero", "hero", "hero"),
            ("grid-area", "hero / nav / hero / nav", "hero / nav", "hero / nav"),
            ("grid-area", "hero / nav / hero / auto", "hero / nav / hero / auto", "hero / nav / hero / auto"),
            ("grid-area", "2 / 3 / auto / auto", "2 / 3", "2 / 3"),
            ("grid-column", "hero / auto", "hero / auto", "hero / auto"),
            ("grid-column", "span 1 hero / auto", "span hero", "span hero"),
            ("grid-row", "calc(2) / auto", "calc(2)", "2"),
        ] {
            let declarations = parse_inline_style(&format!("{name}: {value}"));
            assert_eq!(crate::cssom::inline_property(&declarations, name), specified, "{name}: {value}");
            let style = engine.compute_style(El("div"), None, &declarations, Default::default());
            assert_eq!(serialize_computed_property(&style, None, None, Size::new(0., 0.), name), computed, "{name}: {value}");
        }
        let tracks = crate::tokenize("[] repeat(2, [] 2em [a]) []");
        let text = crate::cssom_specified::serialize_specified_property("grid-template-columns", &tracks);
        assert_eq!(text.as_deref(), Some("repeat(2, 2em [a])"));
    }

    #[test]
    fn used_tracks_serializes_leading_and_trailing_implicit_tracks() {
        let css = "display: grid; grid-template-columns: [a] 100px [b] 200px [c]";
        let s = StyleEngine::new().compute_style(El("div"), None, &parse_inline_style(css), Default::default());
        let cb = Rect::new(0.0, 0.0, 400.0, 300.0);
        let read = |grid: Option<(&[f32], &[f32], Range<usize>, Range<usize>)>, prop: &str| {
            serialize_computed_property_with_grid_range(&s, Some(cb), Some(cb), Size::new(400.0, 300.0), grid, prop)
        };
        let (cols, rows): (&[f32], &[f32]) = (&[10.0, 100.0, 200.0, 30.0, 40.0], &[50.0, 60.0]);
        // CSS Grid 2 §7.2.6: implicit tracks before and after the explicit grid are listed too;
        // the explicit ones keep their line names.
        assert_eq!(read(Some((cols, rows, 1..3, 0..0)), "grid-template-columns"), "10px [a] 100px [b] 200px [c] 30px 40px");
        assert_eq!(read(Some((cols, rows, 1..3, 0..0)), "grid-template-rows"), "50px 60px", "implicit-only rows list their sizes");
        assert_eq!(
            read(Some((cols, rows, 1..3, 0..0)), "grid-template"),
            "50px 60px / 10px [a] 100px [b] 200px [c] 30px 40px",
        );
        // The explicit-only wrapper keeps its old output.
        let wrapped = |prop| serialize_computed_property_with_grid(&s, Some(cb), Some(cb), Size::new(400.0, 300.0), Some((&cols[1..3], &[])), prop);
        assert_eq!(wrapped("grid-template-columns"), "[a] 100px [b] 200px [c]");
        assert_eq!(wrapped("grid-template-rows"), "none", "no rows at all is none");
        assert_eq!(read(Some((cols, rows, 9..12, 0..0)), "grid-template-columns"), "10px 100px 200px 30px 40px [a] [b] [c]",
            "an explicit range past the end clamps");
    }
}
