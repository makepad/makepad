#![forbid(unsafe_code)]
//! CSS `mask` / `mask-image` / `mask-mode` / `mask-position` / `mask-size` / `mask-repeat`
//! / `mask-origin` / `mask-clip` / `mask-composite` support for software SVG elements.

use crate::mask::composite::{composite_mask_layer, MaskComposite};
use super::software_svg::rect_from_bbox4;
use super::{intersect, pixel_bounds, Clip, Layer, Raster, RoundedClip};
use makepad_svg::document::{SvgDocument, SvgMaskDef, SvgMaskRef, SvgSceneNode};
use makepad_svg::resolve::{node_stroke_bbox, BboxCache, SvgBudget};
use makepad_svg::transform::TransformBox;
use makepad_svg::values::SvgUnits;
use makepad_web_css::{
    mul_affine, parse_inline_style, BackgroundImage, MaskMode, MaskStyle,
    PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_types::{BorderRadii, DisplayList, Rect, Size, TextMeasurer, MASK_LUMINANCE};
use std::sync::Arc;
use crate::background::{image_layer, layer_tile, Layers};
use makepad_svg::filter::decode_data_svg_url;
use makepad_svg::resolve::{apply_svg_view_fragment, svg_intrinsic_size};

thread_local! {
    static MASK_STYLE_ENGINE: StyleEngine = StyleEngine::new();
}

#[derive(Clone, Debug)]
pub(crate) struct SvgMaskSpec {
    pub(crate) css: Arc<MaskStyle>,
    pub(crate) composites: Option<Vec<&'static str>>,
    pub(crate) origins: Vec<TransformBox>,
    pub(crate) clips: Vec<Option<TransformBox>>,
}

#[derive(Clone, Copy)]
struct DummySvgEl;

impl SelectorElement for DummySvgEl {
    fn local_name(&self) -> &str { "rect" }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, _: &str) -> bool { false }
    fn attr(&self, _: &str) -> Option<&str> { None }
    fn parent_element(self) -> Option<Self> { None }
    fn prev_element_sibling(self) -> Option<Self> { None }
    fn next_element_sibling(self) -> Option<Self> { None }
    fn first_element_child(self) -> Option<Self> { None }
    fn is_empty(self) -> bool { true }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

fn parse_svg_box_list(val: &str, allow_no_clip: bool) -> Vec<Option<TransformBox>> {
    val.split(',').map(|part| match part.trim().to_ascii_lowercase().as_str() {
        "no-clip" if allow_no_clip => None,
        "stroke-box" | "border-box" | "margin-box" => Some(TransformBox::StrokeBox),
        "view-box" => Some(TransformBox::ViewBox),
        _ => Some(TransformBox::FillBox),
    }).collect()
}

/// Parses an `SvgMaskRef` into a resolved `SvgMaskSpec`, reusing a thread-local `StyleEngine`.
pub(crate) fn parse_svg_mask_ref(mask_ref: &SvgMaskRef) -> Option<SvgMaskSpec> {
    if mask_ref.raw_props.len() == 1 {
        let (k, v) = &mask_ref.raw_props[0];
        if (k == "mask" || k == "mask-image") && !v.contains(',') {
            let trimmed = v.trim();
            if let Some(ref id) = mask_ref.url_id {
                if trimmed.ends_with(')') && trimmed.split(')').count() == 2 {
                    let css = MaskStyle {
                        images: vec![BackgroundImage::Url(format!("#{id}"))],
                        modes: vec![MaskMode::MatchSource],
                        ..MaskStyle::default()
                    };
                    return Some(SvgMaskSpec {
                        css: Arc::new(css), composites: None,
                        origins: vec![TransformBox::FillBox], clips: vec![Some(TransformBox::FillBox)],
                    });
                }
            }
        }
    }
    let (mut decl_str, mut origin_raw, mut clip_raw) = (String::new(), None, None);
    for (p, v) in &mask_ref.raw_props {
        if p == "mask-origin" { origin_raw = Some(v.as_str()); }
        else if p == "mask-clip" { clip_raw = Some(v.as_str()); }
        decl_str.push_str(p); decl_str.push(':'); decl_str.push_str(v); decl_str.push(';');
    }
    let decls = parse_inline_style(&decl_str);
    if decls.is_empty() { return None; }
    let computed = MASK_STYLE_ENGINE.with(|eng| eng.compute_style(DummySvgEl, None, &decls, ViewportCtx::default()));
    let mask = computed.box_style.fx.mask.as_ref()?;
    if !mask.images.iter().any(|img| *img != BackgroundImage::None) { return None; }
    let composites = computed.box_style.ext.as_deref().and_then(|e| e.mask_composites_css.clone());
    let origins = origin_raw
        .map(|s| parse_svg_box_list(s, false).into_iter().map(|b| b.unwrap_or(TransformBox::FillBox)).collect())
        .unwrap_or_else(|| vec![TransformBox::StrokeBox]);
    let clips = clip_raw.map(|s| parse_svg_box_list(s, true)).unwrap_or_else(|| vec![Some(TransformBox::StrokeBox)]);
    Some(SvgMaskSpec { css: mask.clone(), composites, origins, clips })
}

/// The concrete intrinsic size of an SVG image in its mask positioning area.
fn mask_image_size(doc: &SvgDocument, area: Rect) -> Option<Size> {
    let n = svg_intrinsic_size(doc);
    let (w, h) = match (n.width, n.height, n.aspect_ratio) {
        (Some(w), Some(h), _) => (w, h),
        (Some(w), None, ratio) => (w, ratio.map_or(area.height, |r| w / r)),
        (None, Some(h), ratio) => (ratio.map_or(area.width, |r| h * r), h),
        (None, None, Some(r)) => {
            let w = area.width.min(area.height * r);
            (w, w / r)
        }
        _ => return None,
    };
    Some(Size::new(w, h))
}

fn layer_coverage(layer: &Layer, luminance: bool, x: i32, y: i32) -> f32 {
    let m = layer.pixel(x, y);
    if luminance {
        let [rw, gw, bw] = MASK_LUMINANCE;
        (rw * m[0] + gw * m[1] + bw * m[2]).clamp(0.0, 1.0)
    } else {
        m[3].clamp(0.0, 1.0)
    }
}

/// CSS Masking 1 §7.1: a single unresolvable `url()` mask reference on SVG behaves as no mask,
/// whereas multi-layer masks treat invalid layers as transparent black.
pub(crate) fn svg_mask_is_effective(doc: &SvgDocument, spec: &SvgMaskSpec) -> bool {
    let imgs = &spec.css.images;
    if imgs.len() == 1 {
        return match &imgs[0] {
            BackgroundImage::None => false,
            BackgroundImage::Gradient(_) => true,
            BackgroundImage::Url(url) => url.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("data:"))
                || url.trim().strip_prefix('#').is_some_and(|id| doc.defs.masks.contains_key(id)),
        };
    }
    imgs.iter().any(|img| *img != BackgroundImage::None)
}

impl Raster<'_> {
    /// Rasterizes a CSS `mask` / `mask-image` stack into a per-pixel coverage slice aligned with `bounds`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn rasterize_svg_mask_spec(
        &self, doc: &SvgDocument, spec: &SvgMaskSpec, node: &SvgSceneNode, bbox: Rect, basis: (f32, f32),
        bounds: [i32; 4], budget: &mut SvgBudget, bbox_cache: &mut BboxCache, measurer: &mut dyn TextMeasurer,
    ) -> Vec<f32> {
        let [x0, y0, x1, y1] = bounds;
        let (w, h) = ((x1 - x0).max(0) as usize, (y1 - y0).max(0) as usize);
        if w == 0 || h == 0 { return Vec::new(); }
        let (mask, count) = (&spec.css, spec.css.images.len());
        let mut acc = vec![0.0f32; w * h];
        for i in (0..count).rev() {
            let mode = mask.modes[i % mask.modes.len()];
            let mut layer_cov = vec![0.0f32; w * h];
            match &mask.images[i] {
                BackgroundImage::None => {}
                BackgroundImage::Url(url) if url.starts_with('#') => {
                    if let Some(def) = doc.defs.masks.get(&url[1..]) {
                        let ml = self.rasterize_svg_mask_def(doc, def, bbox, basis, bounds, budget, measurer);
                        let lum = match mode { MaskMode::Alpha => false, MaskMode::Luminance => true, MaskMode::MatchSource => def.luminance };
                        for y in y0..y1 {
                            for x in x0..x1 { layer_cov[(y - y0) as usize * w + (x - x0) as usize] = layer_coverage(&ml, lum, x, y); }
                        }
                    }
                }
                image => {
                    let mut box_rect = |kind: TransformBox| match kind {
                        TransformBox::ViewBox => Rect::new(0.0, 0.0, basis.0, basis.1),
                        TransformBox::FillBox => bbox,
                        TransformBox::StrokeBox => node_stroke_bbox(doc, node, basis, budget, bbox_cache)
                            .map_or(bbox, rect_from_bbox4),
                    };
                    let origin = box_rect(spec.origins[i % spec.origins.len()]);
                    let clip = spec.clips[i % spec.clips.len()].map(&mut box_rect).or_else(|| {
                        let sp = self.space()?;
                        Some(super::software_layer::map_rect(sp.inv, Rect::new(x0 as f32, y0 as f32, w as f32, h as f32)))
                    }).unwrap_or(Rect::ZERO);
                    let mut sub = Raster {
                        layers: vec![Layer::new(bounds, [0.0; 4], 1.0)], backdrop_hosts: Vec::new(), inline_svg: self.inline_svg,
                        transform: self.transform, clip: Clip { bounds, shapes: Vec::new() },
                        frames: Vec::new(), hidden: 0, res: self.res, pixelated: self.pixelated,
                    };
                    let layers = Layers::mask(mask);
                    if let BackgroundImage::Url(url) = image {
                        if let Some((source, frag)) = decode_data_svg_url(url) {
                            if budget.push_ref(url) {
                                if let Ok(mut image) = makepad_svg::parse_svg_with(&source, &makepad_svg::SvgParseOptions::web()) {
                                    if let Some(fragment) = frag { apply_svg_view_fragment(&mut image, &fragment); }
                                    let natural = mask_image_size(&image, origin);
                                    if natural.is_none_or(|n| n.width > 0. && n.height > 0.) {
                                        if let Some((tile, pitch)) = layer_tile(layers, i, origin, natural) {
                                            sub.fill_svg_document(clip, BorderRadii::ZERO, tile, pitch, &image, budget, measurer);
                                        }
                                    }
                                }
                                budget.pop_ref();
                            }
                        }
                    } else {
                        let mut list = DisplayList::default();
                        image_layer(layers, i, origin, clip, BorderRadii::ZERO, &mut list.items);
                        for item in &list.items { sub.item(&list, item); }
                    }
                    let layer = sub.layers.pop().expect("mask image");
                    for y in y0..y1 {
                        for x in x0..x1 {
                            layer_cov[(y - y0) as usize * w + (x - x0) as usize] = layer_coverage(&layer, mode == MaskMode::Luminance, x, y);
                        }
                    }
                }
            }
            if i + 1 == count { acc = layer_cov; continue; }
            composite_mask_layer(&mut acc, &layer_cov, MaskComposite::for_layer(mask, spec.composites.as_deref(), i));
        }
        acc
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn rasterize_svg_mask_def(
        &self, doc: &SvgDocument, m: &SvgMaskDef, bbox: Rect, basis: (f32, f32),
        bounds: [i32; 4], budget: &mut SvgBudget, measurer: &mut dyn TextMeasurer,
    ) -> Layer {
        let key = format!("mask:{}", m.id);
        if !budget.push_ref(&key) { return Layer::new(bounds, [0.0; 4], 1.0); }
        let mask_rect = match m.units {
            SvgUnits::ObjectBoundingBox => Rect::new(
                bbox.x + m.x.resolve(1.0) * bbox.width, bbox.y + m.y.resolve(1.0) * bbox.height,
                m.width.resolve(1.0) * bbox.width, m.height.resolve(1.0) * bbox.height,
            ),
            SvgUnits::UserSpaceOnUse => Rect::new(m.x.resolve(basis.0), m.y.resolve(basis.1), m.width.resolve(basis.0), m.height.resolve(basis.1)),
        };
        let content_xf = match m.content_units {
            SvgUnits::ObjectBoundingBox => mul_affine(self.transform, [bbox.width, 0.0, 0.0, bbox.height, bbox.x, bbox.y]),
            SvgUnits::UserSpaceOnUse => self.transform,
        };
        let content_basis = if m.content_units == SvgUnits::ObjectBoundingBox { (1.0, 1.0) } else { basis };
        let mut sub = Raster {
            layers: vec![Layer::new(bounds, [0.0; 4], 1.0)], backdrop_hosts: Vec::new(), inline_svg: self.inline_svg,
            transform: self.transform, clip: Clip { bounds, shapes: Vec::new() },
            frames: Vec::new(), hidden: 0, res: self.res, pixelated: self.pixelated,
        };
        if let Some(sp) = sub.space() {
            let clip_b = pixel_bounds(sp.snapped(mask_rect).unwrap_or_else(|| sp.device_rect(mask_rect)), 0.0);
            sub.clip.bounds = intersect(sub.clip.bounds, clip_b);
            if !sp.axis { sub.clip.shapes.push(RoundedClip { space: sp, rect: mask_rect, radii: BorderRadii::ZERO }); }
        }
        sub.transform = content_xf;
        let mut sub_cache = BboxCache::default();
        for child in &m.children { sub.render_svg_node(doc, child, content_basis, budget, &mut sub_cache, measurer); }
        budget.pop_ref();
        sub.layers.pop().unwrap()
    }
}
