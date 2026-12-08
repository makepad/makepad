//! `DisplayListPainter`: a `DisplayList` drawn into `Cx2d`.
//!
//! [`DisplayListPainter::paint`] submits the draws returned by [`plan_paint_with`].
//!
//! Paint order is list order. Draw calls of different shaders are kept in that order by starting
//! a new draw call whenever the kind of item changes, so a page costs one draw call per run of
//! like items, not one per item.
//!
//! Every draw carries its composed local-to-viewport affine. Group opacity is folded into each
//! item's alpha. Axis-aligned rounded clips mask boxes and textures in viewport coordinates.
//!
//! Each filter group composes its matrices once and shares the result with its draws. A gradient
//! submits one instance per four-stop window, independent of tile count. Each decoration line
//! takes one instance, or two for a double stroke.
#![forbid(unsafe_code)]

pub use crate::affine::Affine;
use crate::affine::ColorMatrix;
use crate::draw_web_box::{clip_vectors, premultiplied, DrawWebBox, DrawWebSvg, DrawWebText, DrawWebTexture, RoundedClip};
use crate::draw_web_nv12::DrawWebNv12;
use crate::image_store::{WebResourceStore, WebSvg, WebTexture, WebVideoFrame, WebVideoTextures};
use crate::paint_plan::is_empty;
pub use crate::paint_plan::{item_bounds, plan_paint, plan_paint_with, BackdropPlan, LayerKind, LayerPlan,
    PaintOp, PaintPlan, PaintStats, PlanEnv, PlannedItem};
use crate::svg_tier::{SvgRasterCache, SvgRenderTier};
use crate::text_measurer::{word_spacing_segments, WebFonts};
use crate::wt;
use makepad_svg::values::{AlignAxis, PreserveAspectRatio};
use makepad_widgets::makepad_draw::render_target::RenderTargetFormat;
use makepad_widgets::makepad_draw::text::font_family::FontFamilyId;
use makepad_widgets::*;
use std::collections::HashMap;
use std::sync::{Arc, Once};
use crate::paint_plan::{DrawItem, PlanOp};

/// The longest side of a rendered SVG tile, in device pixels: within every GPU's texture limit.
const MAX_TILE_SIDE: f64 = 8190.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DrawKind {
    #[default]
    None,
    Box,
    Text,
    Image,
    Video,
    Svg,
}

/// Renders a `DisplayList` into Makepad draw calls. See the module comment.
#[derive(Script, ScriptHook)]
pub struct DisplayListPainter {
    #[live]
    pub draw_box: DrawWebBox,
    #[live]
    pub draw_text: DrawWebText,
    #[live]
    pub draw_image: DrawWebTexture,
    #[live]
    pub draw_video: DrawWebNv12,
    #[live]
    pub fonts: WebFonts,
    #[rust]
    video_fence: u64,
    /// One `DrawSvg` per Tier-1 document drawn, so each keeps its tessellated mesh between frames.
    /// Keyed by handle; the generation tells a replaced document from the one the mesh is of.
    #[rust]
    svg_draws: HashMap<wt::SvgHandle, (u64, DrawWebSvg)>,
    /// Cached rasterized textures for Tier-2 (`SvgRenderTier::RasterCached`) documents.
    #[rust]
    svg_rasters: SvgRasterCache,
    #[live]
    pub draw_layer: crate::layers::DrawWebLayer,
    #[live]
    pub draw_blend: crate::draw_web_blend::DrawWebBlend,
    #[live]
    pub draw_fx: crate::draw_web_fx::DrawWebFx,
    /// The targets of the layers, kept between paints.
    #[rust]
    pub layers: crate::layers::LayerPool,
    #[rust]
    last_kind: DrawKind,
    #[rust]
    batch_open: bool,
    /// Scratch buffer for clamped/premultiplied gradient stops; avoids allocating per gradient.
    #[rust]
    gradient_stops: Vec<(f32, Vec4f)>,
    #[rust]
    plan_scratch: crate::paint_plan::PaintPlanScratch,
    #[rust]
    clear_gen: u64,
    /// Resolved run styles for the current font generations.
    #[rust]
    text_styles: TextStyleCache,
    /// What the last `paint` did.
    #[rust]
    pub stats: PaintStats,
    /// Draws the last `paint` skipped because the store had no picture for their handle.
    #[rust]
    pub missing_resources: usize,
    /// Set by the owner to time the next paints; clear, `paint` reads no clock.
    #[rust]
    pub profile_timing: bool,
    /// Microseconds the last timed `paint` spent planning the list, and submitting its draws.
    #[rust]
    pub last_times: [u32; 2],
    /// Tier-2 SVG raster lookups that reused a texture and that rasterized, since creation.
    #[rust]
    svg_raster_lookups: [u64; 2],
}

const TEXT_STYLE_CACHE_SLOTS: usize = 16;

struct TextStyleCacheEntry {
    hash: u64,
    spec: wt::FontSpec,
    style: TextStyle,
    /// The family `style` resolves to: measuring a run looks no style up again.
    family_id: FontFamilyId,
    /// The font's ascent, measured on its first decorated run.
    ascent: Option<f32>,
}

#[derive(Default)]
struct TextStyleCache {
    font_gen: u64,
    res_gen: u64,
    entries: [Option<TextStyleCacheEntry>; TEXT_STYLE_CACHE_SLOTS],
}

impl TextStyleCache {
    fn begin_frame(&mut self, font_gen: u64, res_gen: u64) {
        if (font_gen, res_gen) != (self.font_gen, self.res_gen) {
            self.entries.fill_with(|| None);
            (self.font_gen, self.res_gen) = (font_gen, res_gen);
        }
    }

    fn resolve_entry(&mut self, font: &wt::FontSpec, resolve: impl FnOnce() -> TextStyle) -> &mut TextStyleCacheEntry {
        let hash = crate::text_measurer::font_hash(font);
        let slot = &mut self.entries[hash as usize & (TEXT_STYLE_CACHE_SLOTS - 1)];
        if slot.as_ref().is_none_or(|entry| entry.hash != hash || entry.spec != *font) {
            let style = resolve();
            *slot = Some(TextStyleCacheEntry { hash, spec: font.clone(), family_id: style.font_family_id(), style, ascent: None });
        }
        slot.as_mut().unwrap()
    }

    fn resolve_text_style(&mut self, font: &wt::FontSpec, resolve: impl FnOnce() -> TextStyle) -> &mut TextStyle {
        &mut self.resolve_entry(font, resolve).style
    }
}

/// A run's style, resolved on a [`TextStyleCache`] miss. Resolving a new face can advance the
/// font generation, which the frame's measure caches then follow.
fn resolve_run_style(fonts: &mut WebFonts, cx: &mut Cx, font: &wt::FontSpec, res: &WebResourceStore) -> TextStyle {
    let style = fonts.style_for_with(cx, font, res);
    fonts.sync_for_frame(cx);
    style
}

fn to_makepad_rect(r: wt::Rect) -> Rect {
    Rect { pos: dvec2(r.x as f64, r.y as f64), size: dvec2(r.width as f64, r.height as f64) }
}

fn offset_rect(r: wt::Rect, origin: wt::Point) -> wt::Rect {
    wt::Rect { x: r.x + origin.x, y: r.y + origin.y, ..r }
}

#[derive(Clone, Copy)]
pub(crate) struct ItemColors<'a> {
    pub(crate) opacity: f32,
    pub(crate) matrix: Option<&'a ColorMatrix>,
}

impl ItemColors<'_> {
    pub(crate) fn straight(self, color: wt::Color) -> Vec4f {
        let c = vec4(color.r as f32, color.g as f32, color.b as f32, color.a as f32) / 255.0;
        let mut c = self.matrix.map_or(c, |matrix| matrix.apply(c));
        c.w *= self.opacity;
        c
    }

    pub(crate) fn premul(self, color: wt::Color) -> Vec4f {
        let c = self.straight(color);
        vec4(c.x * c.w, c.y * c.w, c.z * c.w, c.w)
    }
}

impl DisplayListPainter {
    /// Draws `list` with its (0, 0) at `origin`, clipped to its viewport, looking pictures up
    /// in `res`. A handle `res` does not hold draws nothing.
    pub fn paint(&mut self, cx: &mut Cx2d, origin: Vec2d, list: &wt::DisplayList, res: &WebResourceStore) {
        self.paint_with_index(cx, origin, list, None, res);
    }

    /// Like [`Self::paint`], accelerating visibility culling and effect planning with `index`
    /// when provided.
    pub fn paint_with_index(
        &mut self,
        cx: &mut Cx2d,
        origin: Vec2d,
        list: &wt::DisplayList,
        index: Option<&crate::spatial_plan::DisplayListSpatialIndex>,
        res: &WebResourceStore,
    ) {
        let started = self.profile_timing.then(std::time::Instant::now);
        let mut origin = wt::Point { x: origin.x as f32, y: origin.y as f32 };
        let env = PlanEnv { dpi: cx.current_dpi_factor() as f32, ..PlanEnv::default() };
        if self.clear_gen != res.clear_generation() {
            self.clear_document(cx, res.clear_generation());
        }
        self.text_styles.begin_frame(WebFonts::generation(cx), res.fonts_generation());
        self.fonts.sync_for_frame(cx);
        let mut plan = std::mem::take(&mut self.plan_scratch);
        let viewport = crate::paint_plan::viewport_of(list);
        match index {
            Some(idx) => crate::spatial_plan::plan_windowed_into(list, idx, viewport, env, &mut plan),
            None => crate::paint_plan::plan_full_into(list, viewport, env, &mut plan),
        }
        self.stats = plan.stats;
        let planned = started.map(|_| std::time::Instant::now());
        self.layers.next_frame(cx);
        self.missing_resources = 0;
        self.last_kind = DrawKind::None;
        self.batch_open = false;
        self.draw_text.begin_deferred_slug_flush();
        self.svg_draws.retain(|id, (generation, _)| res.svg(*id).is_some_and(|svg| svg.generation == *generation));
        self.svg_rasters.next_frame(res);

        let viewport = wt::Rect { x: origin.x, y: origin.y, width: list.viewport.width, height: list.viewport.height };
        let clipped = !is_empty(viewport);
        // A root layer holds the page background too: a backdrop filter at the root reads it.
        let root = plan.layers.first().is_some_and(|layer| layer.kind == LayerKind::Root && layer.layered);
        let background = |painter: &mut Self, cx: &mut Cx2d, origin: wt::Point| {
            if clipped && list.background.a > 0 {
                painter.begin(cx, DrawKind::Box);
                painter.draw_box.draw_fill(cx, Affine::IDENTITY, wt::Rect { x: origin.x, y: origin.y, ..viewport },
                    wt::BorderRadii::ZERO, premultiplied(list.background, 1.0), None);
            }
        };
        if clipped {
            cx.push_clip_rect(to_makepad_rect(viewport));
        }
        if !root {
            background(self, cx, origin);
        }
        let mut open = Vec::new();
        let mut blend_backdrop = None;
        for op in &plan.ops {
            match op {
                PlanOp::PushClip(rect) => {
                    self.flush_batch(cx);
                    cx.push_clip_rect(to_makepad_rect(offset_rect(*rect, origin)));
                }
                PlanOp::PopClip => {
                    self.flush_batch(cx);
                    cx.pop_clip_rect();
                }
                PlanOp::MaskSource(index) => {
                    self.flush_batch(cx);
                    if let Some(layer) = open.last_mut() { self.mask_source(cx, &plan.layers[*index as usize], layer, origin); }
                }
                PlanOp::BeginLayer(index) => {
                    self.flush_batch(cx);
                    let inherited_host = open.last().and_then(|l| l.host_backdrop.clone());
                    let (layer, inner) = self.begin_layer(cx, &plan.layers[*index as usize], origin, blend_backdrop.take(), inherited_host);
                    open.push(layer);
                    origin = inner;
                    if root && *index == 0 {
                        background(self, cx, origin);
                    }
                }
                PlanOp::EndLayer(index) => {
                    self.flush_batch(cx);
                    if let Some(layer) = open.pop() {
                        origin = self.end_layer(cx, &plan.layers[*index as usize], layer, list);
                    }
                }
                PlanOp::Backdrop { layer, index } => {
                    self.flush_batch(cx);
                    if let Some(layer_open) = open.last() {
                        blend_backdrop = self.backdrop(cx, &plan.layers[*layer as usize], layer_open, *index as usize, origin);
                    }
                }
                PlanOp::Draw(planned) => self.draw_item(cx, origin, planned, &list.items[planned.item], res),
            }
        }
        self.flush_batch(cx);
        if clipped {
            cx.pop_clip_rect();
        }
        self.draw_text.end_deferred_slug_flush(cx);
        self.plan_scratch = plan;
        if let (Some(started), Some(planned)) = (started, planned) {
            let micros = |d: std::time::Duration| d.as_micros().min(u32::MAX as u128) as u32;
            self.last_times = [micros(planned.duration_since(started)), micros(planned.elapsed())];
        } else {
            self.last_times = [0, 0];
        }
    }

    /// The Tier-2 raster of `svg` at `requested` device pixels, counting the lookup. A lookup
    /// that leaves the cache no larger reused a texture; one that evicts exactly one entry at
    /// the cache's cap to make room reads the same, so a full cache undercounts its misses.
    fn svg_raster(&mut self, cx: &mut Cx, svg: wt::SvgHandle, source: &WebSvg, requested: (u32, u32), budget: u64)
        -> Option<(Texture, (u32, u32))> {
        let before = self.svg_rasters.len();
        let raster = self.svg_rasters.get_or_rasterize(cx, svg, source, requested, budget);
        let missed = raster.is_none() || self.svg_rasters.len() > before;
        self.svg_raster_lookups[usize::from(missed)] += 1;
        raster
    }

    /// Hits, misses and entries of the Tier-2 SVG raster cache.
    pub fn svg_raster_counter(&self) -> crate::perf_stats::CacheHitCounter {
        let [hits, misses] = self.svg_raster_lookups;
        crate::perf_stats::CacheHitCounter { hits, misses, entries: self.svg_rasters.len() as u32 }
    }

    pub(crate) fn clear_document(&mut self, cx: &mut Cx, clear_gen: u64) {
        self.clear_gen = clear_gen;
        self.last_times = [0, 0];
        self.text_styles = TextStyleCache::default();
        self.plan_scratch.clear_document();
        self.layers.release_all(cx);
        self.clear_svg_caches();
        self.draw_image.draw_vars.texture_slots.fill(None);
        self.draw_video.draw_vars.texture_slots.fill(None);
        self.draw_layer.draw_vars.texture_slots.fill(None);
        self.draw_fx.draw_vars.texture_slots.fill(None);
        self.draw_blend.draw_vars.texture_slots.fill(None);
    }

    /// Closes any open `many_instances` batch before a clip, pass, or draw-kind transition.
    pub(crate) fn flush_batch(&mut self, cx: &mut Cx2d) {
        if !self.batch_open {
            return;
        }
        self.batch_open = false;
        match self.last_kind {
            DrawKind::Box => self.draw_box.end_many_instances(cx),
            DrawKind::Text => self.draw_text.end_many_instances(cx),
            _ => {}
        }
    }

    /// The pass being drawn changed: the next draw starts a draw call of its own.
    pub(crate) fn pass_changed(&mut self) {
        debug_assert!(!self.batch_open, "batch must be flushed before switching render passes");
        self.last_kind = DrawKind::None;
    }

    /// Keeps draws in list order: a draw of another kind than the last starts a new draw call,
    /// so it is not batched into an earlier call of its own shader, under what came between.
    pub(crate) fn begin(&mut self, cx: &mut Cx2d, kind: DrawKind) {
        if self.last_kind != kind {
            self.flush_batch(cx);
            self.last_kind = kind;
            match kind {
                DrawKind::Box => self.draw_box.new_draw_call(cx),
                DrawKind::Text => self.draw_text.new_draw_call(cx),
                DrawKind::Image => self.draw_image.new_draw_call(cx),
                DrawKind::Video => self.draw_video.new_draw_call(cx),
                // Each SVG mesh is its own draw call already.
                DrawKind::Svg | DrawKind::None => {}
            }
        }
        if !self.batch_open {
            match kind {
                DrawKind::Box => {
                    self.draw_box.draw_vars.append_group_id = cx.draw_call_group_background().0;
                    self.draw_box.begin_many_instances(cx);
                    self.batch_open = true;
                }
                DrawKind::Text => {
                    self.draw_text.begin_many_instances(cx);
                    self.batch_open = true;
                }
                _ => {}
            }
        }
    }

    fn draw_item(&mut self, cx: &mut Cx2d, origin: wt::Point, planned: &DrawItem<usize>, item: &wt::DisplayItem, res: &WebResourceStore) {
        let xf = Affine::translation(origin.x, origin.y).then_inner(&planned.transform);
        let ink = ItemColors { opacity: planned.opacity, matrix: planned.matrix.as_deref() };
        let clip = planned.rounded_clip.map(|clip| RoundedClip { rect: offset_rect(clip.rect, origin), radii: clip.radii });
        match item {
            wt::DisplayItem::FillRect { rect, color, radii } => {
                if color.a == 0 && ink.matrix.is_none() {
                    return;
                }
                self.begin(cx, DrawKind::Box);
                self.draw_box.draw_fill(cx, xf, *rect, *radii, ink.premul(*color), clip);
            }
            wt::DisplayItem::FillGradient { rect, radii, tile, pitch, fill } => {
                let stops = &fill.stops;
                self.gradient_stops.clear();
                self.gradient_stops.reserve(stops.len());
                for stop in stops {
                    // Offsets never go backwards, as CSS fixes them up.
                    let floor = self.gradient_stops.last().map_or(f32::MIN, |last| last.0);
                    let offset = if stop.offset.is_finite() { stop.offset.max(floor) } else { floor.max(0.0) };
                    self.gradient_stops.push((offset, ink.premul(stop.color)));
                }
                self.begin(cx, DrawKind::Box);
                self.draw_box.draw_gradient(cx, xf, *rect, *radii, *tile, *pitch, fill, &self.gradient_stops, clip);
            }
            wt::DisplayItem::BoxShadow { rect, offset, blur, spread, color, radii, inset } => {
                if color.a == 0 && ink.matrix.is_none() {
                    return;
                }
                self.begin(cx, DrawKind::Box);
                self.draw_box.draw_shadow(
                    cx,
                    xf, *rect, *radii,
                    *offset, *blur, *spread,
                    ink.premul(*color),
                    *inset,
                    clip,
                );
            }
            wt::DisplayItem::Border { rect, widths, colors, styles, radii } => {
                self.begin(cx, DrawKind::Box);
                self.draw_box.draw_border(
                    cx,
                    xf, *rect, *radii,
                    *widths,
                    colors.map(|color| ink.premul(color)),
                    *styles,
                    clip,
                );
            }
            wt::DisplayItem::TextRun { pos, max_width, text, font, color, decoration } => {
                self.draw_text_run(cx, res, xf, *pos, *max_width, text, font, *color, *decoration, ink, clip);
            }
            wt::DisplayItem::FillImage { rect, radii, tile, pitch, picture: wt::PictureRef::Image(image) } => {
                let Some(texture) = res.image(*image) else {
                    self.missing_resources += 1;
                    return;
                };
                self.bind_texture(cx, texture, ink);
                let src = wt::Size::new(texture.width as f32, texture.height as f32);
                self.draw_image.draw_tiled(cx, xf, *rect, *radii, *tile, *pitch, src, ink.opacity, clip);
            }
            wt::DisplayItem::DrawImage { rect, image } => match res.image(*image) {
                Some(texture) => self.draw_texture(cx, xf, *rect, texture, ink, clip),
                None => self.missing_resources += 1,
            },
            wt::DisplayItem::DrawCanvas { rect, canvas } => match res.canvas(*canvas) {
                Some(texture) => {
                    // A 3D canvas frame stays leased until the GPU has read it.
                    if let Some(lease) = res.canvas_lease(*canvas) {
                        self.video_fence = self.video_fence.wrapping_add(1).max(1);
                        lease.record_gpu_read_fence(self.video_fence);
                    }
                    self.draw_texture(cx, xf, *rect, texture, ink, clip)
                }
                None => self.missing_resources += 1,
            },
            wt::DisplayItem::DrawVideo { rect, video } => match res.video(*video) {
                Some(frame) => self.draw_video_frame(cx, xf, *rect, frame, ink, clip),
                None => self.missing_resources += 1,
            },
            wt::DisplayItem::DrawSvg { rect, svg }
            | wt::DisplayItem::FillImage { tile: rect, picture: wt::PictureRef::Svg(svg), .. } => {
                let Some(source) = res.svg(*svg) else {
                    self.missing_resources += 1;
                    return;
                };
                let background = match item {
                    wt::DisplayItem::FillImage { rect: area, radii, pitch, tile, .. } => {
                        if is_empty(*tile) { return; }
                        if pitch.width > 0.0 || pitch.height > 0.0 {
                            return self.draw_svg_tiles(cx, xf, *svg, source, (*area, *radii, *tile, *pitch), ink, clip);
                        }
                        Some(RoundedClip { rect: *area, radii: *radii })
                    }
                    _ => None,
                };
                self.draw_svg_direct(cx, xf, *svg, source, *rect, ink, clip, background);
            }
            wt::DisplayItem::FormControl { rect, kind, font_size, disabled, face, accent, ink: text } => {
                let ink = ItemColors { opacity: if *disabled { ink.opacity * 0.5 } else { ink.opacity }, ..ink };
                let look = crate::form_controls::ControlLook { face: *face, accent: *accent, ink: *text };
                self.draw_form_control(cx, res, xf, *rect, kind, *font_size, look, ink, clip);
            }
            // State items never reach a plan as draws.
            _ => {}
        }
    }

    /// Releases cached GPU meshes, rasterized Tier-2 textures, and tile entries for `handle`.
    pub fn remove_svg(&mut self, handle: wt::SvgHandle) {
        self.svg_draws.remove(&handle);
        self.svg_rasters.remove_svg(handle);
        self.layers.tiles.retain(|(h, _), _| *h != handle);
    }

    /// Drops all cached SVG draw meshes and Tier-2 raster textures (e.g. on tab release/clear).
    pub fn clear_svg_caches(&mut self) {
        self.svg_draws.clear();
        self.svg_rasters.clear();
        self.layers.tiles.clear();
    }

    /// Returns `(gpu_draw_cache_entries, raster_cache_entries)` for diagnostics and tests.
    pub fn svg_cache_counts(&self) -> (usize, usize) {
        (self.svg_draws.len(), self.svg_rasters.len())
    }

    fn draw_svg_direct(&mut self, cx: &mut Cx2d, xf: Affine, svg: wt::SvgHandle, source: &WebSvg, rect: wt::Rect,
        ink: ItemColors<'_>, clip: Option<RoundedClip>, background: Option<RoundedClip>) {
        if source.tier == SvgRenderTier::RasterCached {
            let dpi = cx.current_dpi_factor();
            let scale = f64::from(xf.raster_scale()) * dpi;
            let pw = (f64::from(rect.width) * scale).round().clamp(1.0, MAX_TILE_SIDE) as u32;
            let ph = (f64::from(rect.height) * scale).round().clamp(1.0, MAX_TILE_SIDE) as u32;
            let budget = self.stats.texels_left.max(4096 * 4096);
            let Some((tex, px)) = self.svg_raster(cx.cx.cx, svg, source, (pw, ph), budget) else {
                return;
            };
            self.draw_image.draw_vars.set_texture(0, &tex);
            self.begin(cx, DrawKind::Image);
            self.draw_image.set_filter(ink.matrix);
            self.draw_image.src_premul = 0.0;
            if let Some(bg) = background {
                self.draw_image.draw_tiled(
                    cx, xf, bg.rect, bg.radii, rect, wt::Size::ZERO,
                    wt::Size::new(px.0 as f32, px.1 as f32), ink.opacity, clip,
                );
            } else {
                self.draw_image.draw_texture(cx, xf, rect, ink.opacity, clip);
            }
            return;
        }
        self.begin(cx, DrawKind::Svg);
        let par = source.doc.preserve_aspect_ratio;
        let has_vb = source.doc.viewbox.is_some();
        let entry = self.svg_draw(cx, svg, source);
        entry.opacity = ink.opacity;
        entry.set_effects(cx, ink.matrix, clip);
        let scale = xf.raster_scale();
        let axes = xf.normalized_axes(scale);
        let anchor = xf.map_point(wt::Point::new(rect.x, rect.y));
        let (tw, th) = (rect.width * scale, rect.height * scale);
        // Handle non-default preserveAspectRatio alignment/slice directly in the SVG plane.
        let custom_par = match par {
            PreserveAspectRatio::Align { x, y, slice }
                if has_vb && (slice || x != AlignAxis::Mid || y != AlignAxis::Mid)
                    && source.width > 0.0 && source.height > 0.0 =>
            {
                Some((x, y, slice))
            }
            _ => None,
        };
        if let Some((ax, ay, slice)) = custom_par {
            let s = if slice { (tw / source.width).max(th / source.height) } else { (tw / source.width).min(th / source.height) };
            let (dw, dh) = (source.width * s, source.height * s);
            let (ox, oy) = ((tw - dw) * ax.factor(), (th - dh) * ay.factor());
            entry.preserve_aspect = false;
            entry.set_transform(cx, axes, vec2(0.0, 0.0));
            let clip_box = background.unwrap_or(RoundedClip { rect, radii: wt::BorderRadii::ZERO });
            let shifted_tile = wt::Rect::new(rect.x + ox / scale, rect.y + oy / scale, dw / scale, dh / scale);
            entry.set_background_clip(cx, shifted_tile, scale, Some(clip_box));
            if slice {
                // `bg_rect` carries the exact viewport clip; relax `view_size` so slice can overflow into it.
                entry.draw_vars.set_uniform(cx.cx.cx, live_id!(view_size), &[0.0, 0.0]);
            }
            let mapped_ox = axes.x * ox + axes.z * oy;
            let mapped_oy = axes.y * ox + axes.w * oy;
            entry.draw_abs(cx, to_makepad_rect(wt::Rect::new(anchor.x + mapped_ox, anchor.y + mapped_oy, dw, dh)));
        } else {
            entry.preserve_aspect = has_vb && !matches!(par, PreserveAspectRatio::None);
            entry.set_background_clip(cx, rect, scale, background);
            entry.set_transform(cx, axes, vec2(0.0, 0.0));
            entry.draw_abs(cx, to_makepad_rect(wt::Rect::new(anchor.x, anchor.y, tw, th)));
        }
    }

    /// The `DrawSvg` of a Tier-1 document, created on its first draw with zero-clone `Arc<SvgDocument>`.
    fn svg_draw(&mut self, cx: &mut Cx2d, svg: wt::SvgHandle, source: &WebSvg) -> &mut DrawWebSvg {
        let stale = self.svg_draws.get(&svg).is_some_and(|(gen, _)| *gen != source.generation);
        if stale {
            self.svg_draws.remove(&svg);
        }
        &mut self.svg_draws.entry(svg).or_insert_with(|| {
            let mut draw = cx.with_vm(|vm| DrawWebSvg::script_new_with_default(vm));
            draw.set_default_fill_black(true);
            draw.preserve_aspect = source.doc.viewbox.is_some()
                && !matches!(source.doc.preserve_aspect_ratio, PreserveAspectRatio::None);
            // The document's own size is its box: ink bounds would stretch what its viewBox leaves empty.
            draw.load_doc_with_bounds(
                Arc::clone(&source.doc),
                (0.0, 0.0, source.width, source.height),
                dvec2(source.width as f64, source.height as f64),
            );
            (source.generation, draw)
        }).1
    }

    /// A repeated SVG background. Tier-2 documents rasterize once into `svg_rasters`; Tier-1
    /// documents draw one GPU tile into a pool target and tile as a texture.
    fn draw_svg_tiles(&mut self, cx: &mut Cx2d, xf: Affine, svg: wt::SvgHandle, source: &WebSvg,
        (rect, radii, tile, pitch): (wt::Rect, wt::BorderRadii, wt::Rect, wt::Size), ink: ItemColors<'_>, clip: Option<RoundedClip>) {
        let dpi = cx.current_dpi_factor();
        let scale = f64::from(xf.raster_scale()) * dpi;
        let side = |v: f32| (f64::from(v) * scale - 0.01).ceil().max(1.0);
        let (w, h) = (side(tile.width), side(tile.height));
        let requested = (w.min(MAX_TILE_SIDE) as u32, h.min(MAX_TILE_SIDE) as u32);
        if source.tier == SvgRenderTier::RasterCached {
            let budget = self.stats.texels_left.max(4096 * 4096);
            let Some((tex, px)) = self.svg_raster(cx.cx.cx, svg, source, requested, budget) else {
                return;
            };
            self.draw_image.draw_vars.set_texture(0, &tex);
            self.begin(cx, DrawKind::Image);
            self.draw_image.set_filter(ink.matrix);
            self.draw_image.src_premul = 0.0;
            self.draw_image.draw_tiled(cx, xf, rect, radii, tile, pitch, wt::Size::new(px.0 as f32, px.1 as f32), ink.opacity, clip);
            return;
        }
        let key = (svg, requested);
        let (texture, px) = match self.layers.tiles.get(&key) {
            Some(cached) => cached.clone(),
            None => {
                let left = self.stats.texels_left;
                if self.stats.passes_left == 0 || left == 0 {
                    static LOG: Once = Once::new();
                    LOG.call_once(|| log!("web GPU renderer: tile budget exhausted, drawing one clipped SVG tile"));
                    return self.draw_svg_direct(cx, xf, svg, source, tile, ink, clip, Some(RoundedClip { rect, radii }));
                }
                let texels = u64::from(requested.0) * u64::from(requested.1);
                let px = if texels > left {
                    let factor = (left as f64 / texels as f64).sqrt();
                    // When a narrow side rounds up to one, the other side alone must fit.
                    let fit = |n: u32| (f64::from(n) * factor).clamp(1.0, left as f64) as u32;
                    (fit(requested.0), fit(requested.1))
                } else { requested };
                if px != requested || w > MAX_TILE_SIDE || h > MAX_TILE_SIDE {
                    static LOG: Once = Once::new();
                    LOG.call_once(|| log!("web GPU renderer: SVG background tile drawn at reduced resolution"));
                }
                self.flush_batch(cx);
                let index = self.open_target(cx, px, dpi, RenderTargetFormat::Bgra8);
                let size = wt::Rect::new(0.0, 0.0, (px.0 as f64 / dpi) as f32, (px.1 as f64 / dpi) as f32);
                let draw = self.svg_draw(cx, svg, source);
                draw.opacity = 1.0;
                draw.set_effects(cx, None, None);
                draw.set_background_clip(cx, size, 1.0, None);
                draw.set_transform(cx, Affine::IDENTITY.normalized_axes(1.0), vec2(0.0, 0.0));
                draw.draw_abs(cx, to_makepad_rect(size));
                let texture = self.close_target(cx, index);
                self.layers.tiles.insert(key, (texture.clone(), px));
                self.stats.texels_left -= u64::from(px.0) * u64::from(px.1);
                self.stats.passes_left -= 1;
                (texture, px)
            }
        };
        self.draw_image.draw_vars.set_texture(0, &texture);
        self.begin(cx, DrawKind::Image);
        self.draw_image.set_filter(ink.matrix);
        self.draw_image.src_premul = 1.0;
        self.draw_image.draw_tiled(cx, xf, rect, radii, tile, pitch, wt::Size::new(px.0 as f32, px.1 as f32), ink.opacity, clip);
        self.draw_image.src_premul = 0.0;
    }

    fn draw_texture(&mut self, cx: &mut Cx2d, xf: Affine, rect: wt::Rect, texture: &WebTexture, ink: ItemColors<'_>, clip: Option<RoundedClip>) {
        self.bind_texture(cx, texture, ink);
        self.draw_image.draw_texture(cx, xf, rect, ink.opacity, clip);
        self.draw_image.flip_y = 0.0;
    }

    fn draw_video_frame(&mut self, cx: &mut Cx2d, xf: Affine, rect: wt::Rect, frame: &WebVideoFrame, ink: ItemColors<'_>, clip: Option<RoundedClip>) {
        if let Some(lease) = &frame.lease {
            self.video_fence = self.video_fence.wrapping_add(1).max(1);
            lease.record_gpu_read_fence(self.video_fence);
        }
        match &frame.textures {
            WebVideoTextures::Rgba { tex } => {
                self.draw_image.draw_vars.set_texture(0, tex);
                self.begin(cx, DrawKind::Image);
                self.draw_image.set_filter(ink.matrix);
                self.draw_image.draw_texture(cx, xf, rect, ink.opacity, clip);
            }
            WebVideoTextures::TightNv12 { tex } => {
                self.draw_video.set_nv12(tex, frame.width, frame.height, frame.color);
                self.begin(cx, DrawKind::Video);
                self.draw_video.set_filter(ink.matrix);
                self.draw_video.draw_video(cx, xf, rect, ink.opacity, clip);
            }
            WebVideoTextures::BiplanarGpu { y, uv, full_chroma } => {
                self.draw_video.set_planes(y, uv, frame.width, frame.height, frame.color, *full_chroma);
                self.begin(cx, DrawKind::Video);
                self.draw_video.set_filter(ink.matrix);
                self.draw_video.draw_video(cx, xf, rect, ink.opacity, clip);
            }
            WebVideoTextures::ExternalGpu { tex } => {
                self.draw_video.set_external(tex, frame.width, frame.height, frame.color);
                self.begin(cx, DrawKind::Video);
                self.draw_video.set_filter(ink.matrix);
                self.draw_video.draw_video(cx, xf, rect, ink.opacity, clip);
            }
        }
    }

    fn bind_texture(&mut self, cx: &mut Cx2d, texture: &WebTexture, ink: ItemColors<'_>) {
        self.draw_image.draw_vars.set_texture(0, &texture.texture);
        self.begin(cx, DrawKind::Image);
        self.draw_image.flip_y = if texture.flip_y { 1.0 } else { 0.0 };
        self.draw_image.set_filter(ink.matrix);
    }

    /// One run of glyphs, masked by `clip`. Rotated, skewed, mirrored, filtered or extremely
    /// scaled runs always draw as GPU vector (slug) outlines; an axis-aligned run follows the
    /// fonts' `GlyphRendering` policy, so a hybrid policy can put it on the glyph atlas.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn text_at(&mut self, cx: &mut Cx2d, res: &WebResourceStore, xf: Affine, at: wt::Point, font: &wt::FontSpec, color: wt::Color,
        ink: ItemColors<'_>, text: &str, control_clip: Option<wt::Rect>, clip: Option<RoundedClip>) {
        let scale = xf.raster_scale();
        let anchor = xf.map_point(at);
        self.begin(cx, DrawKind::Text);
        // Beyond the raster scale's clamp an atlas glyph would be resampled.
        let axis_aligned_unskewed = (xf.b == 0.0 && xf.c == 0.0)
            && xf.a >= 0.1 && xf.a <= 8.0 && xf.d > 0.0
            && (xf.a - xf.d).abs() < 1e-4 && ink.matrix.is_none();
        self.draw_text.force_slug = !axis_aligned_unskewed;
        self.draw_text.xf_abcd = xf.normalized_axes(scale);
        self.draw_text.xf_anchor = vec2(anchor.x, anchor.y);
        self.draw_text.run_clip = control_clip.map_or(vec4(0.0, 0.0, -1.0, -1.0), |r|
            vec4((r.x - at.x) * scale, (r.y - at.y) * scale, (r.right() - at.x) * scale, (r.bottom() - at.y) * scale));
        (self.draw_text.clip_rect, self.draw_text.clip_radii) = clip_vectors(clip);
        // DrawText owns the style it uses for layout. Lend it the slot for this draw.
        let style = self.text_styles.resolve_text_style(font, || resolve_run_style(&mut self.fonts, cx, font, res));
        std::mem::swap(style, &mut self.draw_text.text_style);
        self.draw_text.font_scale = scale;
        self.draw_text.color = ink.straight(color);
        self.draw_text.set_filter(ink.matrix);
        self.draw_text.bitmap_opacity = ink.opacity;
        self.draw_text.draw_abs(cx, dvec2(anchor.x as f64, anchor.y as f64), text);
        std::mem::swap(style, &mut self.draw_text.text_style);
    }

    /// The family of `font`'s cached style this frame, and its ascent when `ascent` asks: one
    /// style lookup for every measurement of a run. A font of no size measures nothing.
    fn run_metrics(&mut self, cx: &mut Cx2d, font: &wt::FontSpec, res: &WebResourceStore, ascent: bool) -> (Option<FontFamilyId>, f32) {
        if !font.size_px.is_finite() || font.size_px <= 0.0 {
            return (None, 0.0);
        }
        let fonts = &mut self.fonts;
        let entry = self.text_styles.resolve_entry(font, || resolve_run_style(fonts, cx, font, res));
        let family = entry.family_id;
        if !ascent {
            return (Some(family), 0.0);
        }
        let ascent = match entry.ascent {
            Some(ascent) => ascent,
            None => *entry.ascent.insert(fonts.metrics_pre_resolved(cx, Some(family), font, Some(res)).ascent),
        };
        (Some(family), ascent)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_run(
        &mut self,
        cx: &mut Cx2d,
        res: &WebResourceStore,
        xf: Affine,
        at: wt::Point,
        max_width: f32,
        text: &str,
        font: &wt::FontSpec,
        color: wt::Color,
        decoration: wt::TextDecoration,
        ink: ItemColors<'_>,
        clip: Option<RoundedClip>,
    ) {
        if text.is_empty() { return; }
        let zero_size = !font.size_px.is_finite() || font.size_px <= 0.0;
        let deco_only = color.a == 0 && text == " " && max_width.is_finite() && max_width > 0.0;
        let painted = !zero_size && !deco_only && (color.a > 0 || ink.matrix.is_some());
        let letter = if font.letter_spacing.is_finite() { font.letter_spacing } else { 0.0 };
        let word = if font.word_spacing.is_finite() { font.word_spacing } else { 0.0 };
        let has_deco = decoration.underline || decoration.overline || decoration.line_through;
        let deco_metrics = if has_deco {
            let auto = (font.size_px.max(0.0) / 16.0).max(1.0);
            let thickness = decoration.thickness.unwrap_or(auto);
            let line_color = ink.premul(if decoration.color.a > 0 { decoration.color } else { color });
            if thickness > 0.0 && thickness.is_finite() && line_color.w > 0.0 {
                let (family, ascent) = self.run_metrics(cx, font, res, true);
                let width = if deco_only {
                    max_width
                } else if letter != 0.0 {
                    wt::spacing_clusters(text)
                        .map(|c| self.fonts.width_pre_resolved(cx, family, font, c, Some(res)) + font.cluster_spacing(c))
                        .sum()
                } else if word != 0.0 {
                    word_spacing_segments(text)
                        .map(|(seg, is_space)| {
                            self.fonts.width_pre_resolved(cx, family, font, seg, Some(res)) + if is_space { word } else { 0.0 }
                        })
                        .sum()
                } else {
                    self.fonts.width_pre_resolved(cx, family, font, text, Some(res))
                };
                if width > 0.0 {
                    Some((width, ascent, auto, thickness, line_color))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        // CSS 2.1 Appendix E.2: underline and overline paint under the glyphs.
        if let Some((width, ascent, auto, thickness, line_color)) = deco_metrics {
            if decoration.overline || decoration.underline {
                self.begin(cx, DrawKind::Box);
                if decoration.overline {
                    self.draw_box.draw_decoration(cx, xf, wt::Rect::new(at.x, at.y, width, thickness), decoration.style, true, line_color, clip);
                }
                if decoration.underline {
                    let top = at.y + ascent + decoration.underline_offset.unwrap_or(auto);
                    self.draw_box.draw_decoration(cx, xf, wt::Rect::new(at.x, top, width, thickness), decoration.style, false, line_color, clip);
                }
            }
        }
        // The text style has no spacing of its own, so letter-spaced runs draw cluster by cluster
        // and word-spaced runs split only at space separators to preserve intra-word kerning.
        if painted {
            if letter != 0.0 {
                let (family, _) = self.run_metrics(cx, font, res, false);
                let mut x = at.x;
                for cluster in wt::spacing_clusters(text) {
                    self.text_at(cx, res, xf, wt::Point::new(x, at.y), font, color, ink, cluster, None, clip);
                    x += self.fonts.width_pre_resolved(cx, family, font, cluster, Some(res)) + font.cluster_spacing(cluster);
                }
            } else if word != 0.0 {
                let (family, _) = self.run_metrics(cx, font, res, false);
                let mut x = at.x;
                for (seg, is_space) in word_spacing_segments(text) {
                    self.text_at(cx, res, xf, wt::Point::new(x, at.y), font, color, ink, seg, None, clip);
                    x += self.fonts.width_pre_resolved(cx, family, font, seg, Some(res)) + if is_space { word } else { 0.0 };
                }
            } else {
                self.text_at(cx, res, xf, at, font, color, ink, text, None, clip);
            }
        }
        // Line-through paints over the glyphs.
        if let Some((width, ascent, _, thickness, line_color)) = deco_metrics {
            if decoration.line_through {
                self.begin(cx, DrawKind::Box);
                let top = at.y + ascent * 0.68 - thickness * 0.5;
                self.draw_box.draw_decoration(cx, xf, wt::Rect::new(at.x, top, width, thickness), decoration.style, false, line_color, clip);
            }
        }
    }
}

#[cfg(test)]
#[path = "painter_cache_tests.rs"]
mod cache_tests;

#[test]
fn untimed_paint_and_document_clear_discard_previous_raster_times() {
    use makepad_widgets::makepad_draw::cx_draw::CxDraw;
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};

    on_test_cx(|| {
        let mut cx = checkout_test_cx(|vm| { makepad_widgets::script_mod(vm); crate::script_mod(vm); });
        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let store = WebResourceStore::new();
        painter.last_times = [12, 34];
        painter.clear_document(&mut cx, store.clear_generation());
        assert_eq!(painter.last_times, [0, 0], "clearing a document invalidates its sample before another paint");

        painter.last_times = [56, 78];
        let size = dvec2(16., 16.);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, size);
        let mut draws = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut drawing = Cx2d::new(&mut draw);
        drawing.begin_pass(&pass, None);
        draws.begin_always(&mut drawing);
        drawing.begin_root_turtle(size, Layout::flow_down());
        let list = wt::DisplayList { viewport: wt::Size::new(16., 16.), ..Default::default() };
        painter.paint(&mut drawing, dvec2(0., 0.), &list, &store);
        drawing.end_pass_sized_turtle();
        draws.end(&mut drawing);
        drawing.end_pass(&pass);
        assert_eq!(painter.last_times, [0, 0], "an unprofiled paint replaces the previous sample");
    });
}
