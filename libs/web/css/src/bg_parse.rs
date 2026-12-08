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
            n == "url" || n.ends_with("-gradient") || n == "image-set" || n == "image"
        }
        _ => false,
    }
}

pub(crate) fn url_value(c: &[Token]) -> Option<&str> {
    match c {
        [Token::Url(url)] => Some(url),
        _ => {
            let (name, args) = comp_function(c)?;
            match crate::shorthand::trim(args) {
                [Token::String(url)] if name.eq_ignore_ascii_case("url") => Some(url),
                _ => None,
            }
        }
    }
}

/// One `<image>` or `none`.
pub(crate) fn parse_image(c: &[Token], ctx: &LengthCtx, cc: ColorCtx) -> Option<BackgroundImage> {
    if let Some(url) = url_value(c) {
        return Some(BackgroundImage::Url(url.to_owned()));
    }
    if let Some((name, args)) = comp_function(c) {
        return parse_gradient(name, args, ctx, cc).map(BackgroundImage::Gradient);
    }
    ident_in(c, &["none"]).then_some(BackgroundImage::None)
}

/// A comma-separated list where each item is parsed by `item` from its components.
pub(crate) fn layer_list<T>(v: &[Token], mut item: impl FnMut(&[&[Token]]) -> Option<T>) -> Option<Vec<T>> {
    split_commas(v).into_iter().map(|layer| item(&split_components(layer))).collect()
}

pub(crate) fn parse_background_images(v: &[Token], ctx: &LengthCtx, cc: ColorCtx) -> Option<Vec<BackgroundImage>> {
    let list = layer_list(v, |c| match c {
        [one] => parse_image(one, ctx, cc),
        _ => None,
    })?;
    // A lone `none` is the empty list, the initial value.
    Some(if list.iter().all(|i| *i == BackgroundImage::None) && list.len() == 1 { Vec::new() } else { list })
}

fn size_value(c: &[Token], ctx: &LengthCtx) -> Option<LengthOrAuto> {
    if ident_in(c, &["auto"]) {
        return Some(LengthOrAuto::Auto);
    }
    let lp = parse_length_percentage(c, ctx)?;
    let negative = match &lp {
        LengthPercentage::Px(v) | LengthPercentage::Percent(v) => *v < 0.0,
        LengthPercentage::Calc(_) => false,
    };
    (!negative).then_some(LengthOrAuto::Length(lp))
}

fn background_size(c: &[&[Token]], ctx: &LengthCtx) -> Option<BackgroundSize> {
    Some(match c {
        [one] if ident_in(one, &["cover"]) => BackgroundSize::Cover,
        [one] if ident_in(one, &["contain"]) => BackgroundSize::Contain,
        [w] => BackgroundSize::Explicit(size_value(w, ctx)?, LengthOrAuto::Auto),
        [w, h] => BackgroundSize::Explicit(size_value(w, ctx)?, size_value(h, ctx)?),
        _ => return None,
    })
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

fn pos_kw(c: &[Token]) -> Option<Kw> {
    kw(c, &[("left", Kw::Left), ("right", Kw::Right), ("top", Kw::Top), ("bottom", Kw::Bottom), ("center", Kw::Center)])
}

/// `<position>` (Values 4 §9.1) with the 3-value form of `<bg-position>`
/// when `three` is set: `right 10px bottom 20px` is
/// `calc(100% - 10px) calc(100% - 20px)`.
pub(crate) fn parse_position(c: &[&[Token]], ctx: &LengthCtx, three: bool) -> Option<BackgroundPosition> {
    use LengthPercentage as L;
    let at = |k: Kw, off: Option<L>| -> L {
        match (k, off) {
            (Kw::Left | Kw::Top, o) => o.unwrap_or(L::Percent(0.0)),
            (Kw::Right | Kw::Bottom, Some(o)) => from_end(o),
            (Kw::Right | Kw::Bottom, None) => L::Percent(100.0),
            (Kw::Center, _) => L::Percent(50.0),
        }
    };
    let horizontal = |k: Kw| matches!(k, Kw::Left | Kw::Right);
    let vertical = |k: Kw| matches!(k, Kw::Top | Kw::Bottom);
    let lp = |t: &[Token]| parse_length_percentage(t, ctx);
    let (x, y) = match c {
        [a] => match pos_kw(a) {
            Some(k) if vertical(k) => (L::Percent(50.0), at(k, None)),
            Some(k) => (at(k, None), L::Percent(50.0)),
            None => (lp(a)?, L::Percent(50.0)),
        },
        [a, b] => match (pos_kw(a), pos_kw(b)) {
            (Some(ka), Some(kb)) => {
                if horizontal(ka) && horizontal(kb) || vertical(ka) && vertical(kb) {
                    return None;
                }
                if vertical(ka) || horizontal(kb) {
                    (at(kb, None), at(ka, None))
                } else {
                    (at(ka, None), at(kb, None))
                }
            }
            (Some(ka), None) if !vertical(ka) => (at(ka, None), lp(b)?),
            (None, Some(kb)) if !horizontal(kb) => (lp(a)?, at(kb, None)),
            (None, None) => (lp(a)?, lp(b)?),
            _ => return None,
        },
        _ if c.len() == 4 || (three && c.len() == 3) => {
            // Keyword groups, each with an optional offset (not after `center`).
            let mut groups: Vec<(Kw, Option<L>)> = Vec::new();
            let mut i = 0;
            while i < c.len() {
                let k = pos_kw(c[i])?;
                let off = match c.get(i + 1) {
                    Some(t) if pos_kw(t).is_none() => Some(lp(t)?),
                    _ => None,
                };
                if k == Kw::Center && off.is_some() {
                    return None;
                }
                i += 1 + usize::from(off.is_some());
                groups.push((k, off));
            }
            let [(ka, oa), (kb, ob)] = <[_; 2]>::try_from(groups).ok()?;
            if horizontal(ka) && horizontal(kb) || vertical(ka) && vertical(kb) || ka == Kw::Center && kb == Kw::Center {
                return None;
            }
            if vertical(ka) || horizontal(kb) {
                (at(kb, ob), at(ka, oa))
            } else {
                (at(ka, oa), at(kb, ob))
            }
        }
        _ => return None,
    };
    Some(BackgroundPosition { x, y })
}

pub(crate) fn parse_background_positions(v: &[Token], ctx: &LengthCtx) -> Option<Vec<BackgroundPosition>> {
    layer_list(v, |c| parse_position(c, ctx, true))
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

fn join(comps: &[&[Token]]) -> Vec<Token> {
    let mut out = Vec::new();
    for (i, c) in comps.iter().enumerate() {
        if i > 0 {
            out.push(Token::Whitespace);
        }
        out.extend(c.iter().cloned());
    }
    out
}

fn is_position_part(c: &[Token]) -> bool {
    pos_kw(c).is_some() || parse_length_percentage(c, &LengthCtx::default()).is_some()
}

/// The `background` shorthand: comma-separated layers of
/// `<image> || <position> [/ <size>]? || <repeat> || <attachment> || <box>{1,2}`,
/// plus a colour in the final layer. Resets all seven longhands together.
pub(crate) fn expand_background(value: &[Token], out: &mut Vec<Longhand>) -> bool {
    expand_layers(value, false, out)
}

/// The `mask` shorthand (CSS Masking 1 §6.9): the layers of `background` without a colour or an
/// attachment, each also taking `no-clip`, a compositing operator and a masking mode. One box
/// sets the origin and the clip.
pub(crate) fn expand_mask(value: &[Token], out: &mut Vec<Longhand>) -> bool {
    expand_layers(value, true, out)
}

fn expand_layers(value: &[Token], mask: bool, out: &mut Vec<Longhand>) -> bool {
    let mut longhands = Vec::new();
    let ok = shorthand_layers(value, mask, &mut longhands).is_some();
    if ok {
        out.extend(longhands);
    }
    ok
}

fn shorthand_layers(value: &[Token], mask: bool, out: &mut Vec<Longhand>) -> Option<()> {
    use crate::mask::{coord_box, mask_composite, mask_mode};
    let ctx = LengthCtx::default();
    let cc = ColorCtx { current: Color::BLACK, dark_mode: false };
    let layers = split_commas(value);
    let n = layers.len();
    let mut lists: [Vec<Token>; 8] = Default::default();
    let mut color: Option<Vec<Token>> = None;
    for (li, layer) in layers.iter().enumerate() {
        let comps = split_components(layer);
        if comps.is_empty() {
            return None;
        }
        let (mut image, mut pos, mut size, mut repeat) = (None, None, None, None);
        let mut boxes: Vec<&[Token]> = Vec::new();
        let (mut attachment, mut no_clip, mut composite, mut mode) = (false, false, None, None);
        let mut i = 0;
        while i < comps.len() {
            let c = comps[i];
            if image.is_none() && (is_image(c) || ident_in(c, &["none"])) {
                parse_image(c, &ctx, cc)?;
                image = Some(c.to_vec());
                i += 1;
            } else if pos.is_none() && is_position_part(c) {
                let mut j = i;
                while j < comps.len() && j - i < 4 && is_position_part(comps[j]) {
                    j += 1;
                }
                let mut parsed = None;
                let mut end = j;
                while end > i {
                    if parse_position(&comps[i..end], &ctx, true).is_some() {
                        parsed = Some(end);
                        break;
                    }
                    end -= 1;
                }
                let end = parsed?;
                pos = Some(join(&comps[i..end]));
                i = end;
                if comps.get(i) == Some(&&[Token::Delim('/')][..]) {
                    let mut k = i + 1;
                    while k < comps.len() && k - i <= 2 && (ident_in(comps[k], &["auto", "cover", "contain"]) || parse_length_percentage(comps[k], &ctx).is_some()) {
                        k += 1;
                    }
                    let mut found = None;
                    for e in (i + 2..=k).rev() {
                        if background_size(&comps[i + 1..e], &ctx).is_some() {
                            found = Some(e);
                            break;
                        }
                    }
                    let e = found?;
                    size = Some(join(&comps[i + 1..e]));
                    i = e;
                }
            } else if repeat.is_none() && (repeat_axis(c).is_some() || ident_in(c, &["repeat-x", "repeat-y"])) {
                let two = comps.get(i + 1).is_some_and(|d| repeat_axis(d).is_some()) && repeat_axis(c).is_some();
                let e = i + 1 + usize::from(two);
                background_repeat(&comps[i..e])?;
                repeat = Some(join(&comps[i..e]));
                i = e;
            } else if !mask && !attachment && ident_in(c, &["scroll", "fixed", "local"]) {
                attachment = true;
                i += 1;
            } else if boxes.len() < 2 && if mask { coord_box(c).is_some() } else { box_kw(c).is_some() } {
                boxes.push(c);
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
            } else if !mask && li + 1 == n && color.is_none() && parse_color_ctx(c, cc).is_some() {
                color = Some(if ident_in(c, &["currentcolor"]) { ident_tok("currentcolor") } else { c.to_vec() });
                i += 1;
            } else {
                return None;
            }
        }
        if no_clip && boxes.len() == 2 {
            return None;
        }
        let origin = boxes.first().map(|b| b.to_vec()).unwrap_or_else(|| ident_tok(if mask { "border-box" } else { "padding-box" }));
        let clip = match boxes.get(1).or(boxes.first()) {
            _ if no_clip => ident_tok("no-clip"),
            Some(clip) => clip.to_vec(),
            None => ident_tok("border-box"),
        };
        let parts = [
            image.unwrap_or_else(|| ident_tok("none")),
            pos.unwrap_or_else(|| join(&[&[Token::Percentage(0.0)], &[Token::Percentage(0.0)]])),
            size.unwrap_or_else(|| ident_tok("auto")),
            repeat.unwrap_or_else(|| ident_tok("repeat")),
            origin,
            clip,
            composite.unwrap_or_else(|| ident_tok("add")),
            mode.unwrap_or_else(|| ident_tok("match-source")),
        ];
        for (list, part) in lists.iter_mut().zip(parts) {
            if li > 0 {
                list.push(Token::Comma);
            }
            list.extend(part);
        }
    }
    let [images, positions, sizes, repeats, origins, clips, composites, modes] = lists;
    use PropId as P;
    if mask {
        out.extend([(P::MaskImage, images), (P::MaskPosition, positions), (P::MaskSize, sizes), (P::MaskRepeat, repeats),
            (P::MaskOrigin, origins), (P::MaskClip, clips), (P::MaskComposite, composites), (P::MaskMode, modes)]);
    } else {
        out.push((P::BackgroundColor, color.unwrap_or_else(|| ident_tok("transparent"))));
        out.extend([(P::BackgroundImage, images), (P::BackgroundPosition, positions), (P::BackgroundSize, sizes),
            (P::BackgroundRepeat, repeats), (P::BackgroundOrigin, origins), (P::BackgroundClip, clips)]);
    }
    Some(())
}

pub(crate) fn parse_box_shadow(v: &[Token], ctx: &LengthCtx, current: Color) -> Option<Vec<BoxShadow>> {
    if ident_in(v, &["none"]) {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for layer in split_commas(v) {
        let mut lengths = Vec::new();
        let mut color = None;
        let mut inset = false;
        for c in split_components(layer) {
            if ident_in(c, &["inset"]) && !inset {
                inset = true;
            } else if let Some(l) = parse_length(c, ctx) {
                lengths.push(l);
            } else if color.is_none() {
                color = Some(parse_color(c, current)?);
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
            color: color.unwrap_or(current),
            inset,
        });
    }
    Some(out)
}
