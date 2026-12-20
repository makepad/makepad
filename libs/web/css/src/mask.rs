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
use std::sync::{Arc, OnceLock};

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
    /// Share the initial layer lists across resets, comparisons and CSSOM reads.
    pub(crate) fn initial() -> &'static Self {
        static INITIAL_MASK: OnceLock<MaskStyle> = OnceLock::new();
        INITIAL_MASK.get_or_init(Self::default)
    }

    /// Copy the typed list of one mask longhand. Resolved image handles
    /// and CSS spellings are managed separately from the computed layers.
    pub fn copy_list(&mut self, id: PropId, from: &Self) {
        use PropId as P;
        match id {
            P::MaskImage => self.images.clone_from(&from.images),
            P::MaskSize => self.sizes.clone_from(&from.sizes),
            P::MaskPosition => self.positions.clone_from(&from.positions),
            P::MaskRepeat => self.repeats.clone_from(&from.repeats),
            P::MaskOrigin => self.origins.clone_from(&from.origins),
            P::MaskClip => self.clips.clone_from(&from.clips),
            P::MaskMode => self.modes.clone_from(&from.modes),
            P::MaskComposite => self.composites.clone_from(&from.composites),
            _ => unreachable!("not a mask property"),
        }
    }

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
    fn update_mask(&mut self, update: impl FnOnce(&mut MaskStyle)) {
        let mask = &mut self.fx_mut().mask;
        let value = Arc::make_mut(mask.get_or_insert_with(Default::default));
        update(value);
        if *value == *MaskStyle::initial() {
            *mask = None;
        }
    }

    pub fn set_mask_composites(&mut self, css: Option<Vec<&'static str>>) {
        if css.is_some() || self.ext.is_some() {
            self.ext.get_or_insert_with(Default::default).mask_composites_css = css;
        }
    }

    /// Computed mask values, including longhands set without an image.
    pub fn mask_layers(&self) -> &MaskStyle {
        self.fx.mask.as_deref().unwrap_or_else(|| MaskStyle::initial())
    }

    /// The mask of the box when it has an image layer. Such a box is a stacking context.
    pub fn mask(&self) -> Option<&MaskStyle> {
        self.fx.mask.as_deref().filter(|m| m.images.iter().any(|image| *image != BackgroundImage::None))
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

/// Retain CSS keywords only when painting collapses distinct values.
fn named_layers<T>(
    v: &[Token],
    parse: impl Fn(&[Token]) -> Option<(T, &'static str)>,
    extra: &[&str],
) -> Option<(Vec<T>, Option<Vec<&'static str>>)> {
    let pairs = each(v, parse)?;
    let retain = pairs.iter().any(|(_, name)| extra.contains(name));
    let css = retain.then(|| pairs.iter().map(|(_, name)| *name).collect());
    Some((pairs.into_iter().map(|(value, _)| value).collect(), css))
}

impl Builder<'_> {
    pub(crate) fn apply_mask(&mut self, id: PropId, v: &[Token]) -> bool {
        use PropId as P;
        let ctx = self.ctx;
        let cc = ColorCtx { current: self.inherited.color, dark_mode: self.dark_mode };
        const SVG_BOXES: &[&str] = &["fill-box", "stroke-box", "view-box"];
        macro_rules! set {
            ($field:ident, $expr:expr) => {{
                let Some(value) = $expr else { return false };
                self.bx.update_mask(|mask| mask.$field = value);
            }};
        }
        match id {
            P::MaskImage => {
                set!(images, parse_background_images(v, &ctx, cc));
                let css = crate::extra_props::serialize_bg_images_computed(v, &ctx, cc);
                self.bx.set_extra(P::MaskImage, css);
            }
            P::MaskSize => set!(sizes, parse_background_sizes(v, &ctx)),
            P::MaskPosition => set!(positions, layer_list(v, |c| crate::bg_parse::parse_position(c, &ctx, false))),
            P::MaskRepeat => set!(repeats, parse_background_repeats(v)),
            P::MaskOrigin => {
                let Some((origins, css)) = named_layers(v, coord_box_ext, SVG_BOXES) else { return false };
                self.bx.update_mask(|mask| mask.origins = origins);
                self.bx.set_extra(id, css.map(|names| names.join(", ")));
            }
            P::MaskClip => {
                let clip = |c: &[Token]| {
                    if ident_in(c, &["no-clip"]) {
                        Some((None, "no-clip"))
                    } else {
                        coord_box_ext(c).map(|(b, s)| (Some(b), s))
                    }
                };
                let Some((clips, css)) = named_layers(v, clip, SVG_BOXES) else { return false };
                self.bx.update_mask(|mask| mask.clips = clips);
                self.bx.set_extra(id, css.map(|names| names.join(", ")));
            }
            P::MaskMode => set!(modes, each(v, mask_mode)),
            P::MaskComposite => {
                let extra = &["subtract", "exclude"];
                let Some((composites, css)) = named_layers(v, mask_composite_ext, extra) else { return false };
                self.bx.update_mask(|mask| mask.composites = composites);
                self.bx.set_mask_composites(css);
            }
            _ => unreachable!("not a mask property"),
        }
        true
    }

    pub(crate) fn copy_mask(&mut self, id: PropId, sb: &BoxStyle) {
        use PropId as P;
        if self.bx.fx.mask.is_some() || sb.fx.mask.is_some() {
            let from = sb.mask_layers();
            self.bx.update_mask(|mask| mask.copy_list(id, from));
        }
        // Exclude, subtract and SVG boxes can have CSS even without a paint layer.
        match id {
            P::MaskImage | P::MaskOrigin | P::MaskClip => {
                self.bx.set_extra(id, sb.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned));
            }
            P::MaskComposite => {
                self.bx.set_mask_composites(sb.ext.as_ref().and_then(|e| e.mask_composites_css.clone()));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
#[test]
fn resetting_a_shared_mask_leaves_the_original_intact() {
    let mut parent = BoxStyle::default();
    parent.update_mask(|m| m.clips[0] = None);
    let mut copy = parent.clone();
    copy.update_mask(|m| m.clips[0] = Some(BackgroundClip::BorderBox));
    assert!(copy.fx.mask.is_none());
    assert_eq!(parent.fx.mask.as_ref().unwrap().clips, [None]);
    assert_eq!(MaskStyle::initial().clips, [Some(BackgroundClip::BorderBox)]);
}
