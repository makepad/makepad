#![forbid(unsafe_code)]
//! HTML boxes that name SVG resources: `filter: url(#f)` (alone or in a chain with filter
//! functions), `clip-path: url(#c)` and `mask: url(#m)` (Filter Effects 1 §5, CSS Masking 1
//! §8.2 and §6.1).
//!
//! The painter emits `PushSvgFilter` / `PushSvgClipPath` / `PushSvgMask`, naming the document's
//! `<defs>` picture (`SvgHandle::DOC_DEFS`, which the runtime builds from the inline `<svg>`s).
//! The rasterizer evaluates the referenced element with the same code that draws SVG content,
//! on the box's own layer. The user space of an HTML box has its origin at the top left of the
//! border box, one unit a CSS pixel; the border box is the object bounding box, and
//! filter percentages in `userSpaceOnUse` resolve against the CSS reference box.
//!
//! Cost: one offscreen layer per referencing box, the size of its visible extent (for a filter,
//! its filter region), and one evaluation of the referenced element per paint.

use super::software_svg::SvgPicture;
use super::software_svg_filter_ops::union_bounds;
use super::{intersect, pixel_bounds, scale, Clip, Frame, Kind, Raster};
use crate::effects::{filter_bounds, filter_ops};
use makepad_svg::filter::{parse_filter_list, SvgFilterStep};
use makepad_svg::resolve::SvgBudget;
use makepad_web_css::{mul_affine, BackgroundImage, BoxStyle, MaskMode, MaskStyle, PropId};
use makepad_web_layout::{PaintNode, PaintableTree};
use makepad_web_types::{Color, DisplayItem, PushFilterData, Rect, SvgClipPathData, SvgFilterData, SvgHandle, SvgMaskData, MASK_LUMINANCE};
use std::sync::Arc;

/// The computed `filter` list when it names an SVG `<filter>`: the chain is then evaluated
/// whole by the SVG filter engine.
pub(crate) fn svg_filter(bs: &BoxStyle) -> Option<&str> {
    bs.ext.as_deref()?.filter_css.as_deref().filter(|css| css.contains("url("))
}

/// The id of a `clip-path: url(#id)`. A `url()` into another document is not one.
pub(crate) fn svg_clip_id(bs: &BoxStyle) -> Option<(SvgHandle, &str)> {
    let css = bs.ext.as_deref()?.extra(PropId::ClipPath)?.trim();
    let url = css.strip_prefix("url(")?.strip_suffix(')')?.trim().trim_matches(|c| c == '"' || c == '\'');
    svg_ref(url)
}

/// The document and id of a `url()` reference: `#id` in the page's own `<defs>`, or
/// `makepad-svg-handle:<handle>#id` in a fetched SVG document the embedder uploaded.
fn svg_ref(url: &str) -> Option<(SvgHandle, &str)> {
    let (svg, id) = match url.strip_prefix("makepad-svg-handle:").and_then(|rest| rest.split_once('#')) {
        Some((handle, id)) => (SvgHandle(handle.parse().ok()?), id),
        None => (SvgHandle::DOC_DEFS, url.strip_prefix('#')?),
    };
    (!id.is_empty()).then_some((svg, id))
}

/// The document, the id and the read mode (`None`: the `<mask>`'s own `mask-type`) of a
/// single-layer `mask: url(#id)`. The document is the page's own `<defs>`, or a fetched SVG
/// document the embedder names as `makepad-svg-handle:<handle>#id`.
pub(crate) fn svg_mask(mask: &MaskStyle) -> Option<(SvgHandle, &str, Option<bool>)> {
    let [BackgroundImage::Url(url)] = mask.images.as_slice() else { return None };
    let (svg, id) = svg_ref(url.trim())?;
    let luminance = match mask.modes.first() {
        Some(MaskMode::Alpha) => Some(false),
        Some(MaskMode::Luminance) => Some(true),
        _ => None,
    };
    Some((svg, id, luminance))
}

/// True when the box has a `filter`: filter functions, or a `url()`.
pub(crate) fn has_filter(bs: &BoxStyle) -> bool {
    !bs.fx.filter.is_empty() || svg_filter(bs).is_some()
}

/// True when the box is clipped by `clip-path` (a shape or a `url()`) or the CSS 2 `clip`.
pub(crate) fn has_clip(bs: &BoxStyle) -> bool {
    bs.fx.clip_path != makepad_web_css::ClipPath::None
        || bs.legacy_clip().is_some()
        || svg_clip_id(bs).is_some()
        || crate::clip_path_fn::has_path_clip(bs)
        || crate::effects::clip_geometry_box(bs).is_some()
}

/// True when an SVG reference, a `path()` or a `shape()` makes the box a stacking context
/// (Filter Effects 1 §5, CSS Masking 1 §8.2), which the typed style alone does not tell.
pub(crate) fn forms_context(bs: &BoxStyle) -> bool {
    svg_filter(bs).is_some()
        || svg_clip_id(bs).is_some()
        || crate::clip_path_fn::has_path_clip(bs)
        || crate::effects::clip_geometry_box(bs).is_some()
}

fn union(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

/// The push of the `filter` of `n` over `bbox` (its border box, or its fragments' union).
/// The bounding box of an SVG filter on a box also holds what overflows it, transformed
/// children included, as browsers draw it (WPT `filter-region-transformed-child-001`).
pub(crate) fn filter_item(n: &PaintNode, bbox: Rect) -> DisplayItem {
    let bs = &n.style.box_style;
    match svg_filter(bs) {
        Some(filter) => DisplayItem::from(SvgFilterData {
            bounds: bbox,
            bbox: if bbox == n.border_box { union(bbox, n.overflow_rect) } else { bbox },
            svg: SvgHandle::DOC_DEFS,
            filter: filter.to_owned(),
            current_color: n.style.inherited.color,
        }),
        None => {
            let ops = filter_ops(&bs.fx.filter);
            DisplayItem::from(PushFilterData { bounds: filter_bounds(bbox, &ops), ops })
        }
    }
}

/// The push of the clip of box `i` over `rect` (its border box, or an inline's fragment),
/// `None` without one.
pub(crate) fn clip_item(tree: &PaintableTree, i: usize, rect: Rect) -> Option<DisplayItem> {
    match svg_clip_id(&tree.nodes[i].style.box_style) {
        Some((svg, id)) => Some(DisplayItem::from(SvgClipPathData { bbox: rect, svg, clip_id: id.to_owned() })),
        None => crate::effects::node_clip_item(tree, i, rect),
    }
}

/// The push of a `mask: url(#id)` on `n`, `None` for a mask of images and gradients.
pub(crate) fn mask_item(n: &PaintNode, mask: &MaskStyle) -> Option<DisplayItem> {
    let (svg, id, luminance) = svg_mask(mask)?;
    let b = n.border_box;
    Some(DisplayItem::from(SvgMaskData { bounds: crate::mask::mask_ink_bounds(n, b), bbox: b, svg, mask_id: id.to_owned(), luminance }))
}

/// The computed `backdrop-filter` of `bs` when it names an SVG `<filter>` (`url(#f)`), which
/// the typed list does not hold.
pub(crate) fn svg_backdrop_filter(bs: &BoxStyle) -> Option<&str> {
    bs.ext.as_deref().and_then(|ext| ext.backdrop_filter_css.as_deref()).filter(|s| s.contains("url("))
}

/// Whether `bs` has a backdrop filter of either kind: it makes a stacking context and a
/// Backdrop Root boundary as `filter` does (Filter Effects 2 §3).
pub(crate) fn has_backdrop_filter(bs: &BoxStyle) -> bool {
    !bs.fx.backdrop_filter.is_empty() || svg_backdrop_filter(bs).is_some()
}

/// An open SVG reference in the rasterizer. `pic` is `None` when the reference did not resolve.
pub(super) enum BridgeFrame {
    /// `source_tainted`: a backdrop was read into the filter's source.
    Filter { outer_clip: Clip, pic: Option<Arc<SvgPicture>>, steps: Vec<SvgFilterStep>, bbox: Rect, basis: (f32, f32), color: (f32, f32, f32, f32), source_tainted: bool },
    Clip { outer_clip: Clip, pic: Option<Arc<SvgPicture>>, id: String, bbox: Rect },
    Mask { outer_clip: Clip, pic: Option<Arc<SvgPicture>>, id: String, bbox: Rect, luminance: Option<bool> },
}

impl BridgeFrame {
    pub(super) fn kind(&self) -> Kind {
        match self {
            BridgeFrame::Filter { .. } => Kind::Filter,
            BridgeFrame::Clip { .. } => Kind::Clip,
            BridgeFrame::Mask { .. } => Kind::Mask,
        }
    }
}

fn color_f32(c: Color) -> (f32, f32, f32, f32) {
    (f32::from(c.r) / 255.0, f32::from(c.g) / 255.0, f32::from(c.b) / 255.0, f32::from(c.a) / 255.0)
}

impl Raster<'_> {
    /// The visible part of the current layer.
    fn visible(&self) -> [i32; 4] {
        intersect(self.clip.bounds, self.layers.last().expect("base layer").domain)
    }

    /// The viewport, the basis of `userSpaceOnUse` percentages.
    fn viewport_basis(&self) -> (f32, f32) {
        let [l, t, r, b] = self.layers[0].bounds;
        ((r - l) as f32, (b - t) as f32)
    }

    /// Runs `f` in the user space of a box with border box `bbox`, giving it the local bbox.
    fn in_user_space<R>(&mut self, bbox: Rect, f: impl FnOnce(&mut Self, Rect) -> R) -> R {
        let saved = self.transform;
        self.transform = mul_affine(saved, [1.0, 0.0, 0.0, 1.0, bbox.x, bbox.y]);
        let out = f(self, Rect::new(0.0, 0.0, bbox.width, bbox.height));
        self.transform = saved;
        out
    }

    pub(super) fn push_bridge(&mut self, item: &DisplayItem) {
        let kind = match item {
            DisplayItem::PushSvgFilter(_) => Kind::Filter,
            DisplayItem::PushSvgClipPath(_) => Kind::Clip,
            DisplayItem::PushSvgMask(_) => Kind::Mask,
            _ => return,
        };
        if self.saturated(kind) {
            return;
        }
        let visible = self.visible();
        let live = self.hidden == 0 && self.space().is_some();
        let frame = match item {
            DisplayItem::PushSvgFilter(f) => {
                let SvgFilterData { bounds, bbox, svg, filter, current_color } = &**f;
                let color = color_f32(*current_color);
                let steps = parse_filter_list(filter, color);
                // Filter Effects 1 §5: a list that names a missing `<filter>` is ignored whole.
                let pic = self.res.svgs.get(svg).cloned().or_else(|| {
                    // A self-contained data URL can be the only SVG resource on the page.
                    steps.iter().any(|s| matches!(s, SvgFilterStep::DataUrl { .. }))
                        .then(|| Arc::new(SvgPicture::default()))
                }).filter(|p| {
                    !steps.is_empty()
                        && steps.iter().all(|s| !matches!(s, SvgFilterStep::Url(id) if !p.doc.defs.filter_defs.contains_key(id)))
                });
                let basis = (bounds.width, bounds.height);
                let domain = match &pic {
                    Some(p) if live => self.in_user_space(*bbox, |r, local| r.svg_filter_capture_domain(&p.doc, &steps, local, basis, visible)),
                    _ => visible,
                };
                // The filter region can reach past what the clip shows: the source is read there too.
                let outer_clip = self.open_layer(if live { union_bounds(domain, visible) } else { [0; 4] });
                BridgeFrame::Filter { outer_clip, pic, steps, bbox: *bbox, basis, color, source_tainted: false }
            }
            DisplayItem::PushSvgClipPath(clip) => {
                let SvgClipPathData { bbox, svg, clip_id } = &**clip;
                let pic = self.res.svgs.get(svg).cloned().filter(|p| p.doc.defs.clip_paths.contains_key(clip_id));
                let outer_clip = self.open_layer(if live { visible } else { [0; 4] });
                BridgeFrame::Clip { outer_clip, pic, id: clip_id.clone(), bbox: *bbox }
            }
            DisplayItem::PushSvgMask(mask) => {
                let SvgMaskData { bounds, bbox, svg, mask_id, luminance } = &**mask;
                let pic = self.res.svgs.get(svg).cloned().filter(|p| p.doc.defs.masks.contains_key(mask_id));
                let domain = match self.space() {
                    Some(sp) if live => intersect(visible, pixel_bounds(sp.device_rect(*bounds), 0.0)),
                    _ => [0; 4],
                };
                let outer_clip = self.open_layer(domain);
                BridgeFrame::Mask { outer_clip, pic, id: mask_id.clone(), bbox: *bbox, luminance: *luminance }
            }
            _ => return,
        };
        self.push(Frame::Bridge(frame));
    }

    pub(super) fn finish_bridge(&mut self, frame: BridgeFrame) {
        let content = self.layers.pop().expect("svg reference layer");
        let (mut budget, mut measurer, basis) = (SvgBudget::default(), self.res.text_measurer(), self.viewport_basis());
        match frame {
            BridgeFrame::Filter { outer_clip, pic, steps, bbox, basis, color, source_tainted } => {
                self.clip = outer_clip;
                let target = self.visible();
                let out = match pic {
                    Some(p) => self.in_user_space(bbox, |r, local| {
                        r.apply_svg_filters(&p.doc, &steps, local, basis, color, content, source_tainted, target, &mut budget, &mut measurer)
                    }),
                    None => content,
                };
                if !out.px.is_empty() {
                    self.blit(out.bounds, &|x, y| out.pixel(x.floor() as i32, y.floor() as i32));
                }
            }
            BridgeFrame::Clip { outer_clip, pic, id, bbox } => {
                self.clip = outer_clip;
                if content.px.is_empty() {
                    return;
                }
                // CSS Masking 1 §8.2: a reference to nothing does not clip.
                let cov = pic.as_ref().and_then(|p| Some((p, p.doc.defs.clip_paths.get(&id)?))).map(|(p, cp)| {
                    self.in_user_space(bbox, |r, local| r.rasterize_svg_clip(&p.doc, cp, local, basis, content.bounds, &mut budget, &mut measurer))
                });
                self.blit(content.bounds, &|x, y| {
                    let i = content.index(x.floor() as i32, y.floor() as i32);
                    scale(content.px[i], cov.as_ref().map_or(1.0, |c| c[i]))
                });
            }
            BridgeFrame::Mask { outer_clip, pic, id, bbox, luminance } => {
                self.clip = outer_clip;
                // CSS Masking 1 §6.1: a reference to nothing is a transparent black mask.
                let Some((p, def)) = pic.as_ref().and_then(|p| Some((p, p.doc.defs.masks.get(&id)?))) else { return };
                if content.px.is_empty() {
                    return;
                }
                let lum = luminance.unwrap_or(def.luminance);
                let ml = self.in_user_space(bbox, |r, local| {
                    r.rasterize_svg_mask_def(&p.doc, def, local, basis, content.bounds, &mut budget, &mut measurer)
                });
                let [rw, gw, bw] = MASK_LUMINANCE;
                self.blit(content.bounds, &|x, y| {
                    let (x, y) = (x.floor() as i32, y.floor() as i32);
                    let m = ml.pixel(x, y);
                    let k = if lum { rw * m[0] + gw * m[1] + bw * m[2] } else { m[3] };
                    scale(content.px[content.index(x, y)], k.clamp(0.0, 1.0))
                });
            }
        }
    }
}
