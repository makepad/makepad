//! Masks (CSS Masking 1 §6): `mask-image` and its per-layer companions.
//!
//! The layers are kept in the background layer types, so painting sizes, places and tiles a mask
//! layer with the code that does a background layer. The `mask` shorthand is expanded beside
//! `background`, in `bg_parse`.

use crate::bg_parse::{
    box_kw, layer_list, parse_background_images, parse_background_positions, parse_background_repeats, parse_background_sizes,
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

/// `add` and `intersect`, with their `-webkit-mask-composite` names. `subtract` and `exclude`
/// are not supported, so a declaration with one is dropped.
pub(crate) fn mask_composite(c: &[Token]) -> Option<MaskComposite> {
    use MaskComposite as C;
    kw(c, &[("add", C::Add), ("intersect", C::Intersect), ("source-over", C::Add), ("source-in", C::Intersect)])
}

/// `<coord-box>`: on a box with a CSS layout box `fill-box` is the content box and `stroke-box`
/// and `view-box` are the border box (§6.5).
pub(crate) fn coord_box(c: &[Token]) -> Option<BackgroundClip> {
    use BackgroundClip as B;
    box_kw(c).or_else(|| kw(c, &[("fill-box", B::ContentBox), ("stroke-box", B::BorderBox), ("view-box", B::BorderBox)]))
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
            P::MaskImage => set!(images, parse_background_images(v, &ctx, cc)),
            P::MaskSize => set!(sizes, parse_background_sizes(v, &ctx)),
            P::MaskPosition => set!(positions, parse_background_positions(v, &ctx)),
            P::MaskRepeat => set!(repeats, parse_background_repeats(v)),
            P::MaskOrigin => set!(origins, each(v, coord_box)),
            P::MaskClip => set!(clips, each(v, |c| if ident_in(c, &["no-clip"]) { Some(None) } else { coord_box(c).map(Some) })),
            P::MaskMode => set!(modes, each(v, mask_mode)),
            P::MaskComposite => set!(composites, each(v, mask_composite)),
            _ => unreachable!("not a mask property"),
        }
        self.bx.mask = (mask != MaskStyle::default()).then(|| Arc::new(mask));
        true
    }

    pub(crate) fn copy_mask(&mut self, id: PropId, sb: &BoxStyle) {
        use PropId as P;
        if self.bx.mask.is_none() && sb.mask.is_none() {
            return;
        }
        let from = sb.mask.as_deref().cloned().unwrap_or_default();
        let mut mask = self.bx.mask.as_deref().cloned().unwrap_or_default();
        match id {
            P::MaskImage => mask.images = from.images,
            P::MaskSize => mask.sizes = from.sizes,
            P::MaskPosition => mask.positions = from.positions,
            P::MaskRepeat => mask.repeats = from.repeats,
            P::MaskOrigin => mask.origins = from.origins,
            P::MaskClip => mask.clips = from.clips,
            P::MaskMode => mask.modes = from.modes,
            P::MaskComposite => mask.composites = from.composites,
            _ => unreachable!("not a mask property"),
        }
        self.bx.mask = (mask != MaskStyle::default()).then(|| Arc::new(mask));
    }
}
