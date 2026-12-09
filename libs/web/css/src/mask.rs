//! Masks (CSS Masking 1 §6): `mask-image` and its per-layer companions.
//!
//! The layers are kept in the background layer types, so painting sizes, places and tiles a mask
//! layer with the code that does a background layer. The `mask` shorthand is expanded beside
//! `background`, in `bg_parse`.
#![forbid(unsafe_code)]

use crate::bg_parse::{
    layer_list, parse_background_images, parse_background_repeats, parse_background_sizes,
};
use crate::layout_props::BackgroundClip;
use crate::shorthand::{ident_in, kw, Builder};
use crate::style::*;
use crate::tokenizer::Token;
use crate::values::ColorCtx;
use std::sync::Arc;

/// What of a mask layer is its coverage (§6.2). An `<image>` matches as alpha.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MaskMode {
    Alpha,
    Luminance,
    #[default]
    MatchSource,
}

/// How a mask layer combines with the layers below it (§6.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MaskComposite {
    #[default]
    Add,
    Intersect,
}

/// The computed mask properties of a box. Every list but `images` and `pictures` repeats to the
/// number of images.
#[derive(Clone, Debug, PartialEq)]
pub struct MaskStyle {
    /// Top layer first; empty for `none`.
    pub images: Vec<BackgroundImage>,
    /// The decoded picture of each URL layer, supplied by the embedder. A URL layer without one
    /// is transparent black, so it masks everything out (§6.1).
    pub pictures: Vec<Option<BgPicture>>,
    pub sizes: Vec<BackgroundSize>,
    pub positions: Vec<BackgroundPosition>,
    pub repeats: Vec<BackgroundRepeat>,
    pub origins: Vec<BackgroundClip>,
    /// `None` is `no-clip`.
    pub clips: Vec<Option<BackgroundClip>>,
    pub modes: Vec<MaskMode>,
    pub composites: Vec<MaskComposite>,
}

impl Default for MaskStyle {
    fn default() -> Self {
        Self {
            images: Vec::new(),
            pictures: Vec::new(),
            sizes: vec![BackgroundSize::Auto],
            positions: vec![BackgroundPosition::default()],
            repeats: vec![BackgroundRepeat::default()],
            origins: vec![BackgroundClip::BorderBox],
            clips: vec![Some(BackgroundClip::BorderBox)],
            modes: vec![MaskMode::MatchSource],
            composites: vec![MaskComposite::Add],
        }
    }
}

impl MaskStyle {
    /// True when layer `i` masks by its luminance.
    pub fn luminance(&self, i: usize) -> bool {
        self.modes.get(i % self.modes.len().max(1)) == Some(&MaskMode::Luminance)
    }

    /// True when layer `i` intersects the layers below it.
    pub fn intersects(&self, i: usize) -> bool {
        self.composites.get(i % self.composites.len().max(1)) == Some(&MaskComposite::Intersect)
    }
}

impl BoxStyle {
    /// The mask of the box when it has an image layer. Such a box is a stacking context.
    pub fn mask(&self) -> Option<&MaskStyle> {
        self.mask.as_deref().filter(|m| m.images.iter().any(|image| *image != BackgroundImage::None))
    }
}

pub(crate) fn mask_mode(c: &[Token]) -> Option<MaskMode> {
    kw(c, &[("alpha", MaskMode::Alpha), ("luminance", MaskMode::Luminance), ("match-source", MaskMode::MatchSource)])
}

/// Standard CSS Masking 1 §6.8 `mask-composite` keywords (`add | subtract | intersect | exclude`).
pub(crate) fn mask_composite_ext(c: &[Token]) -> Option<(MaskComposite, &'static str)> {
    use MaskComposite as C;
    kw(c, &[("add", (C::Add, "add")), ("subtract", (C::Add, "subtract")),
        ("intersect", (C::Intersect, "intersect")), ("exclude", (C::Add, "exclude"))])
}

pub(crate) fn mask_composite(c: &[Token]) -> Option<MaskComposite> {
    mask_composite_ext(c).map(|(m, _)| m)
}

/// `<coord-box>`: on a box with a CSS layout box `fill-box` is the content box and `stroke-box`
/// and `view-box` are the border box (§6.5). Returns `(paint_box, canonical_css_name)`.
pub(crate) fn coord_box_ext(c: &[Token]) -> Option<(BackgroundClip, &'static str)> {
    use BackgroundClip as B;
    kw(c, &[
        ("border-box", (B::BorderBox, "border-box")),
        ("padding-box", (B::PaddingBox, "padding-box")),
        ("content-box", (B::ContentBox, "content-box")),
        ("fill-box", (B::ContentBox, "fill-box")),
        ("stroke-box", (B::BorderBox, "stroke-box")),
        ("view-box", (B::BorderBox, "view-box")),
    ])
}

pub(crate) fn coord_box(c: &[Token]) -> Option<BackgroundClip> {
    coord_box_ext(c).map(|(b, _)| b)
}

fn each<T>(v: &[Token], item: impl Fn(&[Token]) -> Option<T>) -> Option<Vec<T>> {
    layer_list(v, |c| match c {
        [one] => item(one),
        _ => None,
    })
}

impl Builder<'_> {
    pub(crate) fn apply_mask(&mut self, id: PropId, v: &[Token]) -> bool {
        use PropId as P;
        let ctx = self.ctx;
        let cc = ColorCtx { current: self.inherited.color, dark_mode: self.dark_mode };
        let mut mask = self.bx.mask.as_deref().cloned().unwrap_or_default();
        macro_rules! set {
            ($field:ident, $expr:expr) => {{
                let Some(value) = $expr else { return false };
                mask.$field = value;
            }};
        }
        match id {
            P::MaskImage => {
                set!(images, parse_background_images(v, &ctx, cc));
                let css = crate::extra_props::serialize_bg_images_computed(v, &ctx, cc);
                if css.is_some() || self.bx.ext.is_some() {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(P::MaskImage, css);
                }
            }
            P::MaskSize => set!(sizes, parse_background_sizes(v, &ctx)),
            P::MaskPosition => set!(positions, layer_list(v, |c| crate::bg_parse::parse_position(c, &ctx, false))),
            P::MaskRepeat => set!(repeats, parse_background_repeats(v)),
            P::MaskOrigin => {
                let Some(pairs) = each(v, coord_box_ext) else { return false };
                mask.origins = pairs.iter().map(|(b, _)| *b).collect();
                let has_svg = pairs.iter().any(|(_, s)| matches!(*s, "fill-box" | "stroke-box" | "view-box"));
                let css = has_svg.then(|| pairs.iter().map(|(_, s)| *s).collect::<Vec<_>>().join(", "));
                if css.is_some() || self.bx.ext.is_some() {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(P::MaskOrigin, css);
                }
            }
            P::MaskClip => {
                let Some(pairs) = each(v, |c| {
                    if ident_in(c, &["no-clip"]) {
                        Some((None, "no-clip"))
                    } else {
                        coord_box_ext(c).map(|(b, s)| (Some(b), s))
                    }
                }) else { return false };
                mask.clips = pairs.iter().map(|(b, _)| *b).collect();
                let has_svg = pairs.iter().any(|(_, s)| matches!(*s, "fill-box" | "stroke-box" | "view-box"));
                let css = has_svg.then(|| pairs.iter().map(|(_, s)| *s).collect::<Vec<_>>().join(", "));
                if css.is_some() || self.bx.ext.is_some() {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(P::MaskClip, css);
                }
            }
            P::MaskMode => set!(modes, each(v, mask_mode)),
            P::MaskComposite => {
                let Some(pairs) = each(v, mask_composite_ext) else { return false };
                mask.composites = pairs.iter().map(|(m, _)| *m).collect();
                let has_ext = pairs.iter().any(|(_, s)| matches!(*s, "subtract" | "exclude"));
                let css_opt = has_ext.then(|| pairs.iter().map(|(_, s)| *s).collect());
                if css_opt.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.mask_composites_css.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).mask_composites_css = css_opt;
                }
            }
            _ => unreachable!("not a mask property"),
        }
        self.bx.mask = (mask != MaskStyle::default()).then(|| Arc::new(mask));
        true
    }

    pub(crate) fn copy_mask(&mut self, id: PropId, sb: &BoxStyle) {
        use PropId as P;
        // `exclude`, `subtract` and the SVG boxes live only in `ext`, so a box without
        // a mask layer can still carry a value to copy.
        let ext_css = sb.ext.as_ref().is_some_and(|e| e.extra(id).is_some() || e.mask_composites_css.is_some())
            || self.bx.ext.as_ref().is_some_and(|e| e.extra(id).is_some() || e.mask_composites_css.is_some());
        if self.bx.mask.is_none() && sb.mask.is_none() && !ext_css {
            return;
        }
        let from = sb.mask.as_deref().cloned().unwrap_or_default();
        let mut mask = self.bx.mask.as_deref().cloned().unwrap_or_default();
        match id {
            P::MaskImage => {
                mask.images = from.images;
                let css = sb.ext.as_ref().and_then(|e| e.extra(P::MaskImage)).map(str::to_owned);
                if css.is_some() || self.bx.ext.is_some() {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(P::MaskImage, css);
                }
            }
            P::MaskSize => mask.sizes = from.sizes,
            P::MaskPosition => mask.positions = from.positions,
            P::MaskRepeat => mask.repeats = from.repeats,
            P::MaskOrigin => {
                mask.origins = from.origins;
                let css = sb.ext.as_ref().and_then(|e| e.extra(P::MaskOrigin)).map(str::to_owned);
                if css.is_some() || self.bx.ext.is_some() {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(P::MaskOrigin, css);
                }
            }
            P::MaskClip => {
                mask.clips = from.clips;
                let css = sb.ext.as_ref().and_then(|e| e.extra(P::MaskClip)).map(str::to_owned);
                if css.is_some() || self.bx.ext.is_some() {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(P::MaskClip, css);
                }
            }
            P::MaskMode => mask.modes = from.modes,
            P::MaskComposite => {
                mask.composites = from.composites;
                let css = sb.ext.as_ref().and_then(|e| e.mask_composites_css.clone());
                if css.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.mask_composites_css.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).mask_composites_css = css;
                }
            }
            _ => unreachable!("not a mask property"),
        }
        self.bx.mask = (mask != MaskStyle::default()).then(|| Arc::new(mask));
    }
}

/// Reconstructs the canonical `mask` shorthand from its longhands:
/// `[image, position, size, repeat, origin, clip, composite, mode]`, then the
/// six mask-border longhands, which must hold their initial values.
pub(crate) fn rebuild_mask(values: &[String]) -> String {
    let wide = ["inherit", "initial", "unset", "revert", "revert-layer", "revert-rule"];
    if values.len() != 14 || values.iter().any(|v| wide.iter().any(|k| v.eq_ignore_ascii_case(k))) {
        return String::new();
    }
    if values[8..] != crate::mask_border::INITIAL {
        return String::new();
    }
    let split = |s: &str| -> Vec<String> {
        let toks = crate::tokenizer::tokenize(s);
        crate::values::split_commas(&toks)
            .into_iter()
            .map(|p| crate::tokenizer::serialize(crate::shorthand::trim(p)).trim().to_owned())
            .collect()
    };
    let imgs = split(&values[0]);
    let poss = split(&values[1]);
    let sizes = split(&values[2]);
    let reps = split(&values[3]);
    let origs = split(&values[4]);
    let clips = split(&values[5]);
    let comps = split(&values[6]);
    let modes = split(&values[7]);
    let n = imgs.len();
    if n == 0 || poss.len() != n || sizes.len() != n || reps.len() != n || origs.len() != n || clips.len() != n || comps.len() != n || modes.len() != n {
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
        let (o, c) = (origs[i].as_str(), clips[i].as_str());
        if o == "border-box" && c == "border-box" {
            // initial pair: omit both
        } else if o == "border-box" && c == "no-clip" {
            parts.push("no-clip".to_owned());
        } else if o == c {
            parts.push(o.to_owned());
        } else {
            parts.push(format!("{o} {c}"));
        }
        if comps[i] != "add" {
            parts.push(comps[i].clone());
        }
        if modes[i] != "match-source" {
            parts.push(modes[i].clone());
        }
        if parts.is_empty() {
            parts.push("none".to_owned());
        }
        layers.push(parts.join(" "));
    }
    layers.join(", ")
}
