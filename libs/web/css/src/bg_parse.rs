#![forbid(unsafe_code)]
//! Background values (Backgrounds 3, Images 3): layered images, sizes, positions, repeats and boxes, the `background`
//! shorthand, `<position>` (shared with `object-position`) and box shadows.

use crate::gradient::{parse_gradient, Gradient};
use crate::layout_props::BackgroundClip;
use crate::shorthand::{ident_in, ident_tok, kw, Longhand};
use crate::style::*;
use crate::tokenizer::Token;
use crate::values::*;
use makepad_web_types::{Color, PictureRef, Size};
use std::sync::Arc;

#[derive(Clone, Debug, Default, PartialEq)]
pub enum BackgroundImage {
    #[default]
    None,
    Url(String),
    Gradient(Gradient),
}

/// A decoded background image supplied at layout time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BgPicture {
    pub picture: PictureRef,
    pub natural: Size,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum BackgroundSize {
    #[default]
    Auto,
    Cover,
    Contain,
    /// `(width, height)`; `Auto` keeps the image's ratio or fills the area.
    Explicit(LengthOrAuto, LengthOrAuto),
}

/// A resolved `<position>`: offsets of the image's top-left corner,
/// percentages taken of the free space.
#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundPosition {
    pub x: LengthPercentage,
    pub y: LengthPercentage,
}

impl Default for BackgroundPosition {
    fn default() -> Self {
        Self { x: LengthPercentage::Percent(0.0), y: LengthPercentage::Percent(0.0) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatAxis {
    Repeat,
    NoRepeat,
    Space,
    Round,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackgroundRepeat {
    pub x: RepeatAxis,
    pub y: RepeatAxis,
}

impl Default for BackgroundRepeat {
    fn default() -> Self {
        Self { x: RepeatAxis::Repeat, y: RepeatAxis::Repeat }
    }
}

pub(crate) fn is_image(c: &[Token]) -> bool {
    match c {
        [Token::Url(_)] => true,
        [Token::Function(name), ..] => {
            let n = name.to_ascii_lowercase();
            n == "url" || n == "src" || n.ends_with("-gradient") || n == "image-set"
                || n == "-webkit-image-set" || n == "image" || n == "light-dark" || n == "cross-fade" || n == "filter"
        }
        _ => false,
    }
}

/// One `<image>` or `none`.
pub(crate) fn parse_image(c: &[Token], ctx: &LengthCtx, cc: ColorCtx) -> Option<BackgroundImage> {
    parse_image_inner(c, ctx, cc, true, true)
}

pub(crate) fn parse_image_inner(c: &[Token], ctx: &LengthCtx, cc: ColorCtx, allow_none: bool, allow_set: bool) -> Option<BackgroundImage> {
    if let Some(url) = crate::url_mod::url_value(c) {
        return Some(BackgroundImage::Url(url.to_owned()));
    }
    if let Some((name, args)) = comp_function(c) {
        let lower = name.to_ascii_lowercase();
        if allow_set && matches!(lower.as_str(), "image-set" | "-webkit-image-set") {
            return parse_image_set(args, ctx, cc);
        }
        if lower == "image" {
            return parse_image_fn(args, ctx, cc, allow_set);
        }
        if lower == "cross-fade" {
            return crate::gradient_serialize::parse_cross_fade(args, ctx, cc, allow_set, 0).map(|fade| fade.fallback().clone());
        }
        if lower == "filter" {
            let (inner, _) = filter_image_parts(args, ctx, cc.current)?;
            let img = match inner {
                [Token::String(url)] => BackgroundImage::Url(url.to_string()),
                other => parse_image_inner(other, ctx, cc, false, allow_set)?,
            };
            return Some(if img == BackgroundImage::None { solid_image(Color::TRANSPARENT) } else { img });
        }
        if lower == "light-dark" {
            let parts = split_commas(args);
            let [light, dark] = parts.as_slice() else { return None };
            let li = parse_image_inner(only_component(light)?, ctx, cc, true, allow_set)?;
            let di = parse_image_inner(only_component(dark)?, ctx, cc, true, allow_set)?;
            let chosen = if cc.dark_mode { di } else { li };
            return Some(if chosen == BackgroundImage::None { solid_image(Color::TRANSPARENT) } else { chosen });
        }
        return parse_gradient(name, args, ctx, cc).map(BackgroundImage::Gradient);
    }
    (allow_none && ident_in(c, &["none"])).then_some(BackgroundImage::None)
}

/// A solid color is a one-stop image. An inner `none` paints transparent.
pub(crate) fn solid_image(color: Color) -> BackgroundImage {
    BackgroundImage::Gradient(Gradient {
        shape: crate::gradient::GradientShape::Linear { angle_deg: 180.0 },
        repeating: false,
        stops: vec![crate::gradient::GradientStopSpec { color, pos: None, hint: None }],
    })
}

/// Filter Effects 1 §12 `filter([<image> | <string>], <filter-value-list>)`: the inner image
/// and its filters. A layer stores the inner image; the filter list stays in the computed
/// string, which the painter reads.
pub(crate) fn filter_image_parts<'a>(args: &'a [Token], ctx: &LengthCtx, current: Color)
    -> Option<(&'a [Token], (Vec<crate::Filter>, Option<String>))>
{
    let parts = split_commas(args);
    let [image, list] = parts.as_slice() else { return None };
    let inner = only_component(image)?;
    let list = crate::shorthand::trim(list);
    if ident_in(list, &["none"]) {
        return None;
    }
    Some((inner, crate::effects::parse_filters_ext(list, ctx, current)?))
}

fn supported_image_mime(mime: &str) -> bool {
    matches!(
        mime.trim().to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/gif" | "image/webp" | "image/bmp"
            | "image/svg+xml" | "image/qoi" | "image/x-icon" | "image/vnd.microsoft.icon"
    )
}

/// CSS Images 4 §2.2 `image-set(<image-set-option>#)`.
fn parse_image_set(args: &[Token], ctx: &LengthCtx, cc: ColorCtx) -> Option<BackgroundImage> {
    let parts = split_commas(args);
    let mut best: Option<(f32, BackgroundImage)> = None;
    for part in parts {
        let comps = split_components(part);
        let Some((first, rest)) = comps.split_first() else { return None };
        let img = match *first {
            [Token::String(s)] => BackgroundImage::Url(s.to_string()),
            other => parse_image_inner(other, ctx, cc, false, false)?,
        };
        let (mut res, mut mime_ok, mut saw_type) = (None::<f32>, true, false);
        for opt in rest {
            if let Some((fname, fargs)) = comp_function(opt).filter(|(n, _)| n.eq_ignore_ascii_case("type")) {
                if saw_type || fname.is_empty() {
                    return None;
                }
                let [Token::String(mime)] = crate::shorthand::trim(fargs) else { return None };
                mime_ok = supported_image_mime(mime);
                saw_type = true;
            } else if res.is_none() {
                let r = crate::calc::parse_resolution(opt, ctx)?;
                // Literal negative resolution is invalid; calc() clamps to 0.
                if matches!(opt, [Token::Dimension { value, .. }] if *value < 0.0) {
                    return None;
                }
                res = Some(r);
            } else {
                return None;
            }
        }
        let r = res.unwrap_or(1.0);
        if mime_ok && r > 0.0 && r.is_finite() {
            let take = match &best {
                None => true,
                Some((br, _)) => {
                    if *br >= 1.0 {
                        r >= 1.0 && r < *br
                    } else {
                        r >= 1.0 || r > *br
                    }
                }
            };
            if take {
                best = Some((r, img));
            }
        }
    }
    Some(best.map_or(BackgroundImage::None, |(_, img)| img))
}

/// CSS Images 4 §2.4 `image(<image-tags>? [<image-src>#, <color>? | <color>])`.
fn parse_image_fn(args: &[Token], ctx: &LengthCtx, cc: ColorCtx, allow_set: bool) -> Option<BackgroundImage> {
    let mut parts = comma_items(args).peekable();
    let mut selected = None;
    while let Some(part) = parts.next() {
        let one = only_component(part)?;
        if parts.peek().is_none() {
            if let Some(color) = parse_color_ctx(one, cc) {
                return Some(selected.unwrap_or_else(|| solid_image(color)));
            }
        }
        if let [Token::String(s)] = one {
            selected.get_or_insert_with(|| BackgroundImage::Url(s.to_string()));
        } else {
            // Validate every alternative, even when the first one was usable.
            let image = parse_image_inner(one, ctx, cc, false, allow_set)?;
            selected.get_or_insert(image);
        }
    }
    selected
}

/// A comma-separated list where each item is parsed by `item` from its components.
pub(crate) fn layer_list<T>(v: &[Token], mut item: impl FnMut(&[&[Token]]) -> Option<T>) -> Option<Vec<T>> {
    comma_items(v).map(|layer| item(&split_components(layer))).collect()
}

pub(crate) fn parse_background_images(v: &[Token], ctx: &LengthCtx, cc: ColorCtx) -> Option<Vec<BackgroundImage>> {
    parse_background_layers(v, ctx, cc).map(|(images, _)| images)
}

pub(crate) fn parse_background_layers(v: &[Token], ctx: &LengthCtx, cc: ColorCtx)
    -> Option<(Vec<BackgroundImage>, Option<Vec<Option<crate::CrossFade>>>)>
{
    let mut blends: Option<Vec<Option<crate::CrossFade>>> = None;
    let mut images = Vec::new();
    for layer in comma_items(v) {
        let value = crate::shorthand::single(crate::shorthand::trim(layer))?;
        if let Some((_, args)) = comp_function(value).filter(|(name, _)| name.eq_ignore_ascii_case("cross-fade")) {
            let blend = crate::gradient_serialize::parse_cross_fade(args, ctx, cc, true, 0)?;
            images.push(blend.fallback().clone());
            blends.get_or_insert_with(|| vec![None; images.len() - 1]).push(Some(blend));
        } else {
            images.push(parse_image(value, ctx, cc)?);
            if let Some(blends) = &mut blends { blends.push(None); }
        }
    }
    if images.as_slice() == [BackgroundImage::None] { images.clear(); }
    Some((images, blends))
}

fn size_value(c: &[Token], ctx: &LengthCtx) -> Option<LengthOrAuto> {
    if ident_in(c, &["auto"]) {
        return Some(LengthOrAuto::Auto);
    }
    if crate::values::negative_literal(c) {
        return None;
    }
    let lp = parse_length_percentage(c, ctx)?;
    Some(LengthOrAuto::Length(crate::cascade::non_negative(lp)))
}

fn background_size(c: &[&[Token]], ctx: &LengthCtx) -> Option<BackgroundSize> {
    let (w, h) = match c {
        [one] if ident_in(one, &["cover"]) => return Some(BackgroundSize::Cover),
        [one] if ident_in(one, &["contain"]) => return Some(BackgroundSize::Contain),
        [w] => (size_value(w, ctx)?, LengthOrAuto::Auto),
        [w, h] => (size_value(w, ctx)?, size_value(h, ctx)?),
        _ => return None,
    };
    // One form for `auto`, the initial value, so that styles compare equal.
    Some(if (&w, &h) == (&LengthOrAuto::Auto, &LengthOrAuto::Auto) { BackgroundSize::Auto } else { BackgroundSize::Explicit(w, h) })
}

pub(crate) fn parse_background_sizes(v: &[Token], ctx: &LengthCtx) -> Option<Vec<BackgroundSize>> {
    layer_list(v, |c| background_size(c, ctx))
}

/// `calc(100% - v)`: an offset from the right or bottom edge.
fn from_end(v: LengthPercentage) -> LengthPercentage {
    match v {
        LengthPercentage::Px(px) => LengthPercentage::Calc(Arc::new(CalcNode::Value { px: -px, percent: 100.0 })),
        LengthPercentage::Percent(p) => LengthPercentage::Percent(100.0 - p),
        LengthPercentage::Calc(n) => LengthPercentage::Calc(Arc::new(CalcNode::Sum(vec![
            CalcNode::Value { px: 0.0, percent: 100.0 },
            CalcNode::Scale(Box::new((*n).clone()), -1.0),
        ]))),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kw {
    Left,
    Right,
    Top,
    Bottom,
    Center,
}

/// The writing mode and direction `x-start`/`y-start` resolve against.
pub(crate) type Flow = (crate::WritingMode, Direction);
pub(crate) const LTR: Flow = (crate::WritingMode::HorizontalTb, Direction::Ltr);

/// A position keyword; `x-*`/`y-*` follow the flow axis that runs along x or y (Values 5 §9.1):
/// the block axis of a vertical mode (right first for `*-rl`), otherwise the inline axis.
fn pos_kw(c: &[Token], (wm, dir): Flow) -> Option<Kw> {
    let x_rev = if wm.is_vertical() { wm.is_block_rtl() } else { dir == Direction::Rtl };
    let y_rev = wm.is_vertical() && wm.is_inline_reversed(dir);
    let (xs, xe) = if x_rev { (Kw::Right, Kw::Left) } else { (Kw::Left, Kw::Right) };
    let (ys, ye) = if y_rev { (Kw::Bottom, Kw::Top) } else { (Kw::Top, Kw::Bottom) };
    kw(c, &[
        ("left", Kw::Left), ("right", Kw::Right), ("top", Kw::Top), ("bottom", Kw::Bottom), ("center", Kw::Center),
        ("x-start", xs), ("x-end", xe), ("y-start", ys), ("y-end", ye),
    ])
}

/// `<position>` (Values 4 §9.1) with the 3-value form of `<bg-position>`
/// when `three` is set: `right 10px bottom 20px` is
/// `calc(100% - 10px) calc(100% - 20px)`.
pub(crate) fn parse_position(c: &[&[Token]], ctx: &LengthCtx, three: bool) -> Option<BackgroundPosition> {
    parse_position_dir(c, ctx, three, LTR)
}

pub(crate) fn parse_position_dir(c: &[&[Token]], ctx: &LengthCtx, three: bool, flow: Flow) -> Option<BackgroundPosition> {
    let [x, y] = position_axes(c, three, flow)?;
    Some(BackgroundPosition { x: x.resolve(ctx, false)?, y: y.resolve(ctx, true)? })
}

/// One authored position axis. An empty axis denotes the implicit center.
/// Keeping the original tokens lets CSSOM retain logical keywords and units.
pub(crate) struct PositionAxis<'a> {
    pub(crate) components: &'a [&'a [Token]],
    keyword: Option<Kw>,
}

impl<'a> PositionAxis<'a> {
    fn new(components: &'a [&'a [Token]], flow: Flow) -> Option<Self> {
        let keyword = match components {
            [] => Some(Kw::Center),
            [first, ..] if comp_ident(first).is_some() => Some(pos_kw(first, flow)?),
            _ => None,
        };
        Some(Self { components, keyword })
    }

    fn horizontal(&self) -> bool {
        matches!(self.keyword, Some(Kw::Left | Kw::Right))
    }

    fn vertical(&self) -> bool {
        matches!(self.keyword, Some(Kw::Top | Kw::Bottom))
    }

    fn resolve(&self, ctx: &LengthCtx, is_y: bool) -> Option<LengthPercentage> {
        use LengthPercentage as L;
        if (is_y && self.horizontal()) || (!is_y && self.vertical()) {
            return None;
        }
        match (self.keyword, self.components) {
            (Some(Kw::Center), [] | [_]) => Some(L::Percent(50.0)),
            (Some(Kw::Left | Kw::Top), [_]) => Some(L::Percent(0.0)),
            (Some(Kw::Right | Kw::Bottom), [_]) => Some(L::Percent(100.0)),
            (Some(Kw::Right | Kw::Bottom), [_, offset]) => Some(from_end(parse_length_percentage(offset, ctx)?)),
            (Some(Kw::Left | Kw::Top), [_, offset]) | (None, [offset]) => parse_length_percentage(offset, ctx),
            _ => None,
        }
    }
}

/// Group a position into horizontal and vertical axes. Only two keywords
/// can swap order. With three or four components each group starts at an edge.
pub(crate) fn position_axes<'a>(
    c: &'a [&'a [Token]],
    three: bool,
    flow: Flow,
) -> Option<[PositionAxis<'a>; 2]> {
    let split = match c.len() {
        1 | 2 => 1,
        3 | 4 if three || c.len() == 4 => if pos_kw(c[1], flow).is_some() { 1 } else { 2 },
        _ => return None,
    };
    let a = PositionAxis::new(&c[..split], flow)?;
    let b = PositionAxis::new(&c[split..], flow)?;
    if a.keyword.is_some() && b.keyword.is_some() {
        if a.vertical() || b.horizontal() {
            return Some([b, a]);
        }
    } else if c.len() > 2 {
        return None;
    }
    Some([a, b])
}

/// A background-position-x or -y list has no implicit center.
pub(crate) fn parse_background_axis(v: &[Token], ctx: &LengthCtx, is_y: bool) -> Option<Vec<LengthPercentage>> {
    layer_list(v, |c| {
        c.first()?;
        PositionAxis::new(c, LTR)?.resolve(ctx, is_y)
    })
}

/// A `<bg-position>#` list as its `background-position-x` and `-y` lists.
fn split_position_list(value: &[Token]) -> Option<(Vec<Token>, Vec<Token>)> {
    let (mut xs, mut ys) = (Vec::new(), Vec::new());
    for (i, layer) in comma_items(value).enumerate() {
        let components = split_components(layer);
        let [x, y] = position_axes(&components, true, LTR)?;
        for (axis, is_y, out) in [(x, false, &mut xs), (y, true, &mut ys)] {
            axis.resolve(&LengthCtx::default(), is_y)?;
            if i > 0 {
                out.extend([Token::Comma, Token::Whitespace]);
            }
            if axis.components.is_empty() {
                out.push(Token::Ident("center".into()));
            }
            for (j, c) in axis.components.iter().enumerate() {
                if j > 0 { out.push(Token::Whitespace); }
                out.extend_from_slice(c);
            }
        }
    }
    Some((xs, ys))
}

/// The `background-position` shorthand (Backgrounds 4 §2.6): each layer's `<bg-position>`
/// sets one `background-position-x` and one `background-position-y` layer.
pub(crate) fn expand_background_position(value: &[Token], out: &mut Vec<Longhand>) -> bool {
    let Some((xs, ys)) = split_position_list(value) else { return false };
    out.extend([(PropId::BackgroundPositionX, xs), (PropId::BackgroundPositionY, ys)]);
    true
}

fn repeat_axis(c: &[Token]) -> Option<RepeatAxis> {
    use RepeatAxis as R;
    kw(c, &[("repeat", R::Repeat), ("no-repeat", R::NoRepeat), ("space", R::Space), ("round", R::Round)])
}

fn background_repeat(c: &[&[Token]]) -> Option<BackgroundRepeat> {
    use RepeatAxis as R;
    Some(match c {
        [one] if ident_in(one, &["repeat-x"]) => BackgroundRepeat { x: R::Repeat, y: R::NoRepeat },
        [one] if ident_in(one, &["repeat-y"]) => BackgroundRepeat { x: R::NoRepeat, y: R::Repeat },
        [one] => {
            let a = repeat_axis(one)?;
            BackgroundRepeat { x: a, y: a }
        }
        [a, b] => BackgroundRepeat { x: repeat_axis(a)?, y: repeat_axis(b)? },
        _ => return None,
    })
}

pub(crate) fn parse_background_repeats(v: &[Token]) -> Option<Vec<BackgroundRepeat>> {
    layer_list(v, background_repeat)
}

pub(crate) fn box_kw(c: &[Token]) -> Option<BackgroundClip> {
    use BackgroundClip as C;
    kw(c, &[("border-box", C::BorderBox), ("padding-box", C::PaddingBox), ("content-box", C::ContentBox)])
}

pub(crate) fn parse_background_boxes(v: &[Token]) -> Option<Vec<BackgroundClip>> {
    layer_list(v, |c| match c {
        [one] => box_kw(one),
        _ => None,
    })
}

fn is_position_part(c: &[Token]) -> bool {
    pos_kw(c, LTR).is_some() || parse_length_percentage(c, &LengthCtx::default()).is_some()
}

/// Background layers have an attachment and allow a color on the last layer.
/// Masks take no color or attachment, add mode and composite, and reset mask-border.
/// Validate the full shorthand before appending any longhands.
pub(crate) fn expand_layers(value: &[Token], mask: bool, out: &mut Vec<Longhand>) -> Option<()> {
    use crate::mask::{coord_box, mask_composite, mask_mode};
    let ctx = LengthCtx::default();
    let cc = ColorCtx { current: Color::BLACK, dark_mode: false };
    let mut layers = comma_items(value).enumerate().peekable();
    let mut lists: [Vec<Token>; 9] = Default::default();
    let mut color: Option<Vec<Token>> = None;
    while let Some((li, layer)) = layers.next() {
        let comps = split_components(layer);
        if comps.is_empty() {
            return None;
        }
        let (mut image, mut pos, mut size, mut repeat) = (None, None, None, None);
        let mut boxes: Vec<&[Token]> = Vec::new();
        let mut extra_clips: Vec<&str> = Vec::new();
        let (mut attachment, mut no_clip, mut composite, mut mode) = (None, false, None, None);
        let mut i = 0;
        while i < comps.len() {
            let c = comps[i];
            if image.is_none() && (is_image(c) || ident_in(c, &["none"])) {
                if parse_image(c, &ctx, cc).is_some() {
                    image = Some(c.to_vec());
                    i += 1;
                    continue;
                }
                // `light-dark(...)` can be either `<image>` or `<color>`; fall
                // through to the `<color>` branch when its args are colors.
                if !matches!(c, [Token::Function(n), ..] if n.eq_ignore_ascii_case("light-dark")) {
                    return None;
                }
            }
            if pos.is_none() && is_position_part(c) {
                let mut j = i;
                while j < comps.len() && j - i < 4 && is_position_part(comps[j]) {
                    j += 1;
                }
                let end = (i + 1..=j).rev().find(|&end| parse_position(&comps[i..end], &ctx, true).is_some())?;
                pos = Some(comps[i..end].join(&Token::Whitespace));
                i = end;
                if comps.get(i) == Some(&&[Token::Delim('/')][..]) {
                    let mut k = i + 1;
                    while k < comps.len() && k - i <= 2 && (ident_in(comps[k], &["auto", "cover", "contain"]) || parse_length_percentage(comps[k], &ctx).is_some()) {
                        k += 1;
                    }
                    let e = (i + 2..=k).rev().find(|&e| background_size(&comps[i + 1..e], &ctx).is_some())?;
                    size = Some(comps[i + 1..e].join(&Token::Whitespace));
                    i = e;
                }
            } else if repeat.is_none() && (repeat_axis(c).is_some() || ident_in(c, &["repeat-x", "repeat-y"])) {
                let two = comps.get(i + 1).is_some_and(|d| repeat_axis(d).is_some()) && repeat_axis(c).is_some();
                let e = i + 1 + usize::from(two);
                background_repeat(&comps[i..e])?;
                repeat = Some(comps[i..e].join(&Token::Whitespace));
                i = e;
            } else if !mask && attachment.is_none() && ident_in(c, &["scroll", "fixed", "local"]) {
                attachment = Some(c.to_vec());
                i += 1;
            } else if boxes.len() + usize::from(!extra_clips.is_empty()) < 2 && if mask { coord_box(c).is_some() } else { box_kw(c).is_some() } {
                boxes.push(c);
                i += 1;
            } else if !mask && boxes.len() < 2 && ident_in(c, &["border-area", "text"]) {
                let w = if ident_in(c, &["border-area"]) { "border-area" } else { "text" };
                if extra_clips.contains(&w) { return None; }
                extra_clips.push(w);
                i += 1;
            } else if mask && !no_clip && ident_in(c, &["no-clip"]) {
                no_clip = true;
                i += 1;
            } else if mask && composite.is_none() && mask_composite(c).is_some() {
                composite = Some(c.to_vec());
                i += 1;
            } else if mask && mode.is_none() && mask_mode(c).is_some() {
                mode = Some(c.to_vec());
                i += 1;
            } else if !mask && layers.peek().is_none() && color.is_none() && parse_color_ctx(c, cc).is_some() {
                color = Some(if ident_in(c, &["currentcolor"]) { ident_tok("currentcolor") } else { c.to_vec() });
                i += 1;
            } else {
                return None;
            }
        }
        if no_clip && boxes.len() == 2 {
            return None;
        }
        let has_border_area = extra_clips.contains(&"border-area");
        let origin = boxes.first().map(|b| b.to_vec()).unwrap_or_else(|| {
            ident_tok(if mask || has_border_area { "border-box" } else { "padding-box" })
        });
        let clip = if !extra_clips.is_empty() {
            if extra_clips.len() == 2 {
                vec![Token::Ident("border-area".into()), Token::Whitespace, Token::Ident("text".into())]
            } else {
                ident_tok(extra_clips[0])
            }
        } else {
            match boxes.get(1).or(boxes.first()) {
                _ if no_clip => ident_tok("no-clip"),
                Some(clip) => clip.to_vec(),
                None => ident_tok("border-box"),
            }
        };
        let parts = [
            image.unwrap_or_else(|| ident_tok("none")),
            pos.unwrap_or_else(|| vec![Token::Percentage(0.0), Token::Whitespace, Token::Percentage(0.0)]),
            size.unwrap_or_else(|| ident_tok("auto")),
            repeat.unwrap_or_else(|| ident_tok("repeat")),
            origin,
            clip,
            composite.unwrap_or_else(|| ident_tok("add")),
            mode.unwrap_or_else(|| ident_tok("match-source")),
            attachment.unwrap_or_else(|| ident_tok("scroll")),
        ];
        for (list, part) in lists.iter_mut().zip(parts) {
            if li > 0 {
                list.push(Token::Comma);
                list.push(Token::Whitespace);
            }
            list.extend(part);
        }
    }
    let [images, positions, sizes, repeats, origins, clips, composites, modes, attachments] = lists;
    use PropId as P;
    if mask {
        out.extend([(P::MaskImage, images), (P::MaskPosition, positions), (P::MaskSize, sizes), (P::MaskRepeat, repeats),
            (P::MaskOrigin, origins), (P::MaskClip, clips), (P::MaskComposite, composites), (P::MaskMode, modes)]);
        // `mask` also resets the mask border (CSS Masking 1 §6.9).
        let initial = crate::mask_border::LONGHANDS.iter().zip(crate::mask_border::INITIAL);
        out.extend(initial.map(|(id, v)| (*id, crate::tokenizer::tokenize(v))));
    } else {
        let (pos_x, pos_y) = split_position_list(&positions)?;
        out.push((P::BackgroundColor, color.unwrap_or_else(|| ident_tok("transparent"))));
        out.extend([(P::BackgroundImage, images), (P::BackgroundPositionX, pos_x), (P::BackgroundPositionY, pos_y), (P::BackgroundSize, sizes),
            (P::BackgroundRepeat, repeats), (P::BackgroundAttachment, attachments), (P::BackgroundOrigin, origins), (P::BackgroundClip, clips)]);
    }
    Some(())
}

/// `cc` resolves colors with the element's foreground and color scheme.
pub(crate) fn parse_box_shadow(v: &[Token], ctx: &LengthCtx, cc: ColorCtx) -> Option<Vec<BoxShadow>> {
    if ident_in(v, &["none"]) {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for layer in comma_items(v) {
        let mut lengths = Vec::new();
        let mut lengths_done = false;
        let mut color = None;
        let mut inset = false;
        for c in components(layer) {
            if ident_in(c, &["inset"]) && !inset {
                if !lengths.is_empty() {
                    lengths_done = true;
                }
                inset = true;
            } else if !lengths_done && parse_length(c, ctx).is_some() {
                let l = parse_length(c, ctx)?;
                // The third length (blur radius) may not be a literal negative.
                if lengths.len() == 2 && matches!(c, [Token::Dimension { value, .. }] if *value < 0.0) {
                    return None;
                }
                lengths.push(l);
            } else if color.is_none() {
                if !lengths.is_empty() {
                    lengths_done = true;
                }
                color = Some(parse_color_ctx(c, cc)?);
            } else {
                return None;
            }
        }
        if !(2..=4).contains(&lengths.len()) {
            return None;
        }
        out.push(BoxShadow {
            offset_x: lengths[0],
            offset_y: lengths[1],
            blur: lengths.get(2).copied().unwrap_or(0.0).max(0.0),
            spread: lengths.get(3).copied().unwrap_or(0.0),
            color: color.unwrap_or(cc.current),
            inset,
        });
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenizer::{serialize, tokenize};

    #[test]
    fn position_axes_keep_keywords_offsets_and_flow() {
        let ctx = LengthCtx::default();
        let tokens = tokenize("top 5px right, y-end x-start, bottom, 40%");
        let (xs, ys) = split_position_list(&tokens).unwrap();
        assert_eq!(serialize(&xs), "right, x-start, center, 40%");
        assert_eq!(serialize(&ys), "top 5px, y-end, bottom, center");
        let tokens = tokenize("Y-End 5px X-Start");
        let c = split_components(&tokens);
        assert!(parse_position(&c, &ctx, false).is_none());
        let rtl = (crate::WritingMode::HorizontalTb, Direction::Rtl);
        let pos = parse_position_dir(&c, &ctx, true, rtl).unwrap();
        assert_eq!(pos.x, LengthPercentage::Percent(100.0));
        assert_eq!(pos.y.resolve(50.0), 45.0);
        assert_eq!(crate::cssom_specified::ser_position(&c, true).unwrap(), "x-start y-end 5px");
        for bad in ["", "top 5px", "10% x-end", "left right", "top center 2px", "right 1px 5px"] {
            let value = tokenize(bad);
            assert!(parse_position(&split_components(&value), &ctx, true).is_none(), "{bad}");
            assert!(split_position_list(&value).is_none(), "{bad}");
        }
    }
}
