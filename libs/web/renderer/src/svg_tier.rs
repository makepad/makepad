#![forbid(unsafe_code)]
//! Two-tier SVG rendering classification and Tier-2 cached software-raster texture pool.
//!
//! - `SvgRenderTier::GpuDirect`: crisp GPU vector rendering via `DrawWebSvg` (shapes, paths,
//!   transforms, `fill-rule`, dashed strokes, full f32 linear/radial gradients with spread/alpha/focal,
//!   `preserveAspectRatio`, `<use>`, `<style>`, `currentColor`, single-leaf opacity).
//! - `SvgRenderTier::RasterCached`: shared `makepad_svg::SvgDocument` rasterized once per
//!   `(handle, generation, px_size)` via `makepad_web_paint::rasterize_svg_document` into a
//!   cached GPU `Texture` and drawn via `DrawWebTexture` (exact pixel parity with WPT for
//!   `<filter>`, `<mask>`, `<pattern>`, `<clipPath>`, `<text>`/`<foreignObject>`, or overlapping
//!   group opacity).

use crate::image_store::{WebResourceStore, WebSvg};
use crate::wt;
use makepad_svg::document::{SvgDocument, SvgPaint, SvgSceneKind, SvgSceneNode};
use makepad_svg::resolve::{instantiate_use, SvgBudget};
use makepad_widgets::*;
use std::collections::HashMap;

const INLINE_SVG_HANDLE_BIT: u64 = 1 << 63;
const MAX_RASTER_SIDE: u32 = 4096;
const MAX_CACHED_ENTRIES: usize = 64;
const MAX_CACHED_TEXELS: u64 = 64 * 1024 * 1024;
const EVICT_AFTER_PAINTS: u64 = 8;

/// Rendering tier chosen once when an SVG enters [`WebResourceStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvgRenderTier {
    /// Crisp GPU vector rendering via `DrawWebSvg`.
    GpuDirect,
    /// Shared-IR software rasterization cached as a GPU `Texture` per `(handle, generation, px_size)`.
    RasterCached,
}

/// Classifies `doc` into [`SvgRenderTier::GpuDirect`] vs [`SvgRenderTier::RasterCached`] using
/// cycle-safe [`SvgBudget`] traversal.
pub fn classify_svg_tier(doc: &SvgDocument) -> SvgRenderTier {
    if doc.root_background.is_some() || !doc.root_filter.is_empty() {
        return SvgRenderTier::RasterCached;
    }
    let mut budget = SvgBudget::default();
    let basis = doc.viewbox.map_or_else(|| doc.logical_size(), |v| (v.width, v.height));
    let mut needs_raster = false;
    inspect_nodes(doc, &doc.nodes, basis, &mut budget, &mut needs_raster);
    if needs_raster || budget.is_exhausted() {
        SvgRenderTier::RasterCached
    } else {
        SvgRenderTier::GpuDirect
    }
}

fn is_pattern_paint(doc: &SvgDocument, paint: Option<&SvgPaint>) -> bool {
    matches!(paint, Some(SvgPaint::GradientRef(id)) if doc.defs.patterns.contains_key(id))
}

/// Inspects `nodes`, setting `*needs_raster = true` if any node requires Tier-2 rasterization.
/// Returns the count of visible leaf shapes rendered in this subtree (capped at 2) so we can
/// detect `<g opacity < 1>` / `<use opacity < 1>` with overlapping children accurately.
fn inspect_nodes(
    doc: &SvgDocument,
    nodes: &[SvgSceneNode],
    basis: (f32, f32),
    budget: &mut SvgBudget,
    needs_raster: &mut bool,
) -> usize {
    let mut leaves = 0usize;
    for node in nodes {
        if *needs_raster || !budget.enter_node() {
            return leaves;
        }
        if node.style.display_none || node.style.opacity <= 0.0 {
            continue;
        }
        let st = &node.style;
        if !st.filter_steps.is_empty()
            || !st.backdrop_filter_steps.is_empty()
            || st.mask.is_some()
            || st.clip_path.is_some()
            || st.marker_start.is_some()
            || st.marker_mid.is_some()
            || st.marker_end.is_some()
            || is_pattern_paint(doc, st.fill.as_ref())
            || is_pattern_paint(doc, st.stroke.as_ref())
        {
            *needs_raster = true;
            return leaves;
        }
        let sub_leaves = match &node.kind {
            SvgSceneKind::Text { .. } | SvgSceneKind::ForeignObject { .. } | SvgSceneKind::Image { .. } => {
                *needs_raster = true;
                return leaves;
            }
            SvgSceneKind::Group(children) => inspect_nodes(doc, children, basis, budget, needs_raster),
            SvgSceneKind::NestedSvg { overflow_x_visible, overflow_y_visible, children, viewbox, width, height, .. } => {
                if !overflow_x_visible || !overflow_y_visible {
                    *needs_raster = true;
                    return leaves;
                }
                let sub_basis = viewbox.map_or_else(
                    || (width.map_or(basis.0, |l| l.resolve(basis.0)), height.map_or(basis.1, |l| l.resolve(basis.1))),
                    |v| (v.width, v.height),
                );
                inspect_nodes(doc, children, sub_basis, budget, needs_raster)
            }
            SvgSceneKind::Use { href, .. } => {
                if href.is_empty() {
                    0
                } else if let Some(inst) = instantiate_use(doc, href, st, basis, budget) {
                    if budget.push_ref(href) {
                        let n = inspect_nodes(doc, &inst, basis, budget, needs_raster);
                        budget.pop_ref();
                        n
                    } else {
                        0
                    }
                } else {
                    0
                }
            }
            SvgSceneKind::Rect { .. }
            | SvgSceneKind::Circle { .. }
            | SvgSceneKind::Ellipse { .. }
            | SvgSceneKind::Line { .. }
            | SvgSceneKind::Polyline { .. }
            | SvgSceneKind::Polygon { .. }
            | SvgSceneKind::Path { .. } => usize::from(st.visible),
        };
        if st.opacity < 1.0 && sub_leaves > 1 {
            // Isolated group opacity with multiple shapes requires offscreen compositing.
            *needs_raster = true;
            return leaves;
        }
        leaves = (leaves + sub_leaves).min(2);
    }
    leaves
}

/// Software-rasterizes an SVG source string into `width × height` RGBA8 pixels (for favicons/chrome).
pub fn rasterize_svg_rgba(source: &str, width: u32, height: u32) -> Option<(u32, u32, Vec<u8>)> {
    let doc = makepad_svg::parse_svg_with(source, &makepad_svg::SvgParseOptions::web()).ok()?;
    let fb = makepad_web_paint::rasterize_svg_document(&std::sync::Arc::new(doc), width.clamp(1, 128), height.clamp(1, 128), false);
    Some((fb.width, fb.height, fb.rgba))
}

type RasterKey = (wt::SvgHandle, u64, (u32, u32));

/// Cached GPU textures produced by rasterizing Tier-2 [`SvgRenderTier::RasterCached`] documents.
#[derive(Default)]
pub(crate) struct SvgRasterCache {
    entries: HashMap<RasterKey, (Texture, u64)>,
    paint: u64,
}

impl SvgRasterCache {
    pub(crate) fn next_frame(&mut self, res: &WebResourceStore) {
        self.paint += 1;
        let paint = self.paint;
        self.entries.retain(|&(handle, gen, _), &mut (_, last_used)| {
            res.svg(handle).is_some_and(|svg| svg.generation == gen)
                && paint.saturating_sub(last_used) <= EVICT_AFTER_PAINTS
        });
    }

    pub(crate) fn remove_svg(&mut self, handle: wt::SvgHandle) {
        self.entries.retain(|&(h, _, _), _| h != handle);
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn get_or_rasterize(
        &mut self,
        cx: &mut Cx,
        handle: wt::SvgHandle,
        source: &WebSvg,
        requested: (u32, u32),
        max_texels: u64,
    ) -> Option<(Texture, (u32, u32))> {
        let mut pw = requested.0.clamp(1, MAX_RASTER_SIDE);
        let mut ph = requested.1.clamp(1, MAX_RASTER_SIDE);
        let budget = max_texels.clamp(1, MAX_CACHED_TEXELS);
        let area = u64::from(pw) * u64::from(ph);
        if area > budget {
            let scale = (budget as f64 / area as f64).sqrt();
            pw = (f64::from(pw) * scale).floor().clamp(1.0, budget as f64) as u32;
            ph = (f64::from(ph) * scale).floor().clamp(1.0, (budget / u64::from(pw)).max(1) as f64) as u32;
        }
        let px = (pw.max(1), ph.max(1));
        let key = (handle, source.generation, px);
        if let Some((tex, last_used)) = self.entries.get_mut(&key) {
            *last_used = self.paint;
            return Some((tex.clone(), px));
        }

        // Enforce entry and total-texel caps before allocating a new texture.
        self.evict_for(u64::from(px.0) * u64::from(px.1));

        let is_inline = (handle.0 & INLINE_SVG_HANDLE_BIT) != 0;
        let fb = makepad_web_paint::rasterize_svg_document(&source.doc, px.0, px.1, is_inline);
        let buffer = ImageBuffer::new(&fb.rgba, fb.width as usize, fb.height as usize).ok()?;
        let tex = Texture::new_with_format(
            cx,
            TextureFormat::VecBGRAu8_32 {
                width: fb.width as usize,
                height: fb.height as usize,
                data: Some(buffer.data),
                updated: TextureUpdated::Full,
            },
        );
        self.entries.insert(key, (tex.clone(), self.paint));
        Some((tex, (fb.width, fb.height)))
    }

    fn evict_for(&mut self, incoming_texels: u64) {
        let mut total_texels: u64 = self
            .entries
            .keys()
            .map(|&(_, _, (w, h))| u64::from(w) * u64::from(h))
            .sum();
        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_CACHED_ENTRIES || total_texels + incoming_texels > MAX_CACHED_TEXELS)
        {
            let Some((&oldest_key, _)) = self.entries.iter().min_by_key(|&(_, (_, used))| *used) else {
                break;
            };
            self.entries.remove(&oldest_key);
            total_texels = total_texels.saturating_sub(u64::from(oldest_key.2 .0) * u64::from(oldest_key.2 .1));
        }
    }
}
