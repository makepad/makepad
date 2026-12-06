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

pub use crate::affine::Affine;
use crate::affine::ColorMatrix;
use crate::draw_web_box::{clip_vectors, premultiplied, DrawWebBox, DrawWebSvg, DrawWebText, DrawWebTexture, RoundedClip};
use crate::image_store::{WebResourceStore, WebSvg, WebTexture};
use crate::paint_plan::is_empty;
pub use crate::paint_plan::{item_bounds, plan_paint, plan_paint_with, BackdropPlan, LayerKind, LayerPlan,
    PaintOp, PaintPlan, PaintStats, PlanEnv, PlannedItem};
use crate::text_measurer::WebFonts;
use crate::wt;
use makepad_widgets::makepad_draw::render_target::RenderTargetFormat;
use makepad_widgets::*;
use std::collections::HashMap;
use std::sync::Once;

/// The longest side of a rendered SVG tile, in device pixels: within every GPU's texture limit.
const MAX_TILE_SIDE: f64 = 8190.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DrawKind {
    #[default]
    None,
    Box,
    Text,
    Image,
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
    pub fonts: WebFonts,
    /// One `DrawSvg` per document drawn, so each keeps its tessellated mesh between frames.
    /// Keyed by handle; the generation tells a replaced document from the one the mesh is of.
    #[rust]
    svg_draws: HashMap<wt::SvgHandle, (u64, DrawWebSvg)>,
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
    /// What the last `paint` did.
    #[rust]
    pub stats: PaintStats,
    /// Draws the last `paint` skipped because the store had no picture for their handle.
    #[rust]
    pub missing_resources: usize,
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
        let mut origin = wt::Point { x: origin.x as f32, y: origin.y as f32 };
        let plan = plan_paint_with(list, PlanEnv { dpi: cx.current_dpi_factor() as f32, ..PlanEnv::default() });
        self.stats = plan.stats;
        self.layers.next_frame(cx);
        self.missing_resources = 0;
        self.last_kind = DrawKind::None;
        self.svg_draws.retain(|id, (generation, _)| res.svg(*id).is_some_and(|svg| svg.generation == *generation));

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
                PaintOp::PushClip(rect) => cx.push_clip_rect(to_makepad_rect(offset_rect(*rect, origin))),
                PaintOp::PopClip => cx.pop_clip_rect(),
                PaintOp::MaskSource(index) => {
                    if let Some(layer) = open.last_mut() { self.mask_source(cx, &plan.layers[*index as usize], layer, origin); }
                }
                PaintOp::BeginLayer(index) => {
                    let (layer, inner) = self.begin_layer(cx, &plan.layers[*index as usize], origin, blend_backdrop.take());
                    open.push(layer);
                    origin = inner;
                    if root && *index == 0 {
                        background(self, cx, origin);
                    }
                }
                PaintOp::EndLayer(index) => {
                    if let Some(layer) = open.pop() {
                        origin = self.end_layer(cx, &plan.layers[*index as usize], layer);
                    }
                }
                PaintOp::Backdrop { layer, index } => {
                    if let Some(layer_open) = open.last() {
                        blend_backdrop = self.backdrop(cx, &plan.layers[*layer as usize], layer_open, *index as usize, origin);
                    }
                }
                PaintOp::Draw(planned) => self.draw_item(cx, origin, planned, res),
            }
        }
        if clipped {
            cx.pop_clip_rect();
        }
    }

    /// The pass being drawn changed: the next draw starts a draw call of its own.
    pub(crate) fn pass_changed(&mut self) {
        self.last_kind = DrawKind::None;
    }

    /// Keeps draws in list order: a draw of another kind than the last starts a new draw call,
    /// so it is not batched into an earlier call of its own shader, under what came between.
    pub(crate) fn begin(&mut self, cx: &mut Cx2d, kind: DrawKind) {
        if self.last_kind == kind {
            return;
        }
        self.last_kind = kind;
        match kind {
            DrawKind::Box => self.draw_box.new_draw_call(cx),
            DrawKind::Text => self.draw_text.new_draw_call(cx),
            DrawKind::Image => self.draw_image.new_draw_call(cx),
            // Each SVG mesh is its own draw call already.
            DrawKind::Svg | DrawKind::None => {}
        }
    }

    fn draw_item(&mut self, cx: &mut Cx2d, origin: wt::Point, planned: &PlannedItem, res: &WebResourceStore) {
        let xf = Affine::translation(origin.x, origin.y).then_inner(&planned.transform);
        let ink = ItemColors { opacity: planned.opacity, matrix: planned.matrix.as_deref() };
        let clip = planned.rounded_clip.map(|clip| RoundedClip { rect: offset_rect(clip.rect, origin), radii: clip.radii });
        match planned.item {
            wt::DisplayItem::FillRect { rect, color, radii } => {
                if color.a == 0 && ink.matrix.is_none() {
                    return;
                }
                self.begin(cx, DrawKind::Box);
                self.draw_box.draw_fill(cx, xf, *rect, *radii, ink.premul(*color), clip);
            }
            wt::DisplayItem::FillGradient { rect, radii, tile, pitch, fill } => {
                let stops = &fill.stops;
                let mut sorted: Vec<(f32, Vec4f)> = Vec::with_capacity(stops.len());
                for stop in stops {
                    // Offsets never go backwards, as CSS fixes them up.
                    let floor = sorted.last().map_or(f32::MIN, |last| last.0);
                    let offset = if stop.offset.is_finite() { stop.offset.max(floor) } else { floor.max(0.0) };
                    sorted.push((offset, ink.premul(stop.color)));
                }
                self.begin(cx, DrawKind::Box);
                self.draw_box.draw_gradient(cx, xf, *rect, *radii, *tile, *pitch, fill, &sorted, clip);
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
            wt::DisplayItem::TextRun { pos, text, font, color, decoration, .. } => {
                self.draw_text_run(cx, res, xf, *pos, text, font, *color, *decoration, ink, clip);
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
                Some(texture) => self.draw_texture(cx, xf, *rect, texture, ink, clip),
                None => self.missing_resources += 1,
            },
            wt::DisplayItem::DrawSvg { rect, svg }
            | wt::DisplayItem::FillImage { tile: rect, picture: wt::PictureRef::Svg(svg), .. } => {
                let Some(source) = res.svg(*svg) else {
                    self.missing_resources += 1;
                    return;
                };
                let background = match planned.item {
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

    fn draw_svg_direct(&mut self, cx: &mut Cx2d, xf: Affine, svg: wt::SvgHandle, source: &WebSvg, rect: wt::Rect,
        ink: ItemColors<'_>, clip: Option<RoundedClip>, background: Option<RoundedClip>) {
        self.begin(cx, DrawKind::Svg);
        let entry = self.svg_draw(cx, svg, source);
        entry.opacity = ink.opacity;
        entry.set_effects(cx, ink.matrix, clip);
        let scale = xf.raster_scale();
        entry.set_background_clip(cx, rect, scale, background);
        let anchor = xf.map_point(wt::Point::new(rect.x, rect.y));
        entry.set_transform(cx, xf.normalized_axes(scale), vec2(0.0, 0.0));
        entry.draw_abs(cx, to_makepad_rect(wt::Rect::new(anchor.x, anchor.y, rect.width * scale, rect.height * scale)));
    }

    /// The `DrawSvg` of a document, made on its first draw.
    fn svg_draw(&mut self, cx: &mut Cx2d, svg: wt::SvgHandle, source: &WebSvg) -> &mut DrawWebSvg {
        &mut self.svg_draws.entry(svg).or_insert_with(|| {
            let mut draw = cx.with_vm(|vm| DrawWebSvg::script_new_with_default(vm));
            // The document's own size is its box: ink bounds would
            // stretch whatever its viewBox leaves empty.
            draw.content_bounds = (0.0, 0.0, source.width, source.height);
            draw.content_size = dvec2(source.width as f64, source.height as f64);
            draw.has_animations = source.doc.has_animations();
            draw.svg_doc = Some((*source.doc).clone());
            draw.cache_valid = false;
            (source.generation, draw)
        }).1
    }

    /// A repeated SVG background. The tile is drawn once into a pool target at its device size
    /// and tiled as a texture, so the cost is the layer's pixels plus one tile, whatever the
    /// number of tiles. Draws of the same tile at the same size in one pass share the target.
    fn draw_svg_tiles(&mut self, cx: &mut Cx2d, xf: Affine, svg: wt::SvgHandle, source: &WebSvg,
        (rect, radii, tile, pitch): (wt::Rect, wt::BorderRadii, wt::Rect, wt::Size), ink: ItemColors<'_>, clip: Option<RoundedClip>) {
        let dpi = cx.current_dpi_factor();
        let scale = f64::from(xf.raster_scale()) * dpi;
        let side = |v: f32| (f64::from(v) * scale - 0.01).ceil().max(1.0);
        let (w, h) = (side(tile.width), side(tile.height));
        let requested = (w.min(MAX_TILE_SIDE) as u32, h.min(MAX_TILE_SIDE) as u32);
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
    }

    fn bind_texture(&mut self, cx: &mut Cx2d, texture: &WebTexture, ink: ItemColors<'_>) {
        self.draw_image.draw_vars.set_texture(0, &texture.texture);
        self.begin(cx, DrawKind::Image);
        self.draw_image.set_filter(ink.matrix);
    }

    /// One run of glyphs, always as GPU vector (slug) outlines, masked by `clip`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn text_at(&mut self, cx: &mut Cx2d, res: &WebResourceStore, xf: Affine, at: wt::Point, font: &wt::FontSpec, color: wt::Color,
        ink: ItemColors<'_>, text: &str, control_clip: Option<wt::Rect>, clip: Option<RoundedClip>) {
        let scale = xf.raster_scale();
        let anchor = xf.map_point(at);
        self.begin(cx, DrawKind::Text);
        self.draw_text.force_slug = true;
        self.draw_text.xf_abcd = xf.normalized_axes(scale);
        self.draw_text.xf_anchor = vec2(anchor.x, anchor.y);
        self.draw_text.run_clip = control_clip.map_or(vec4(0.0, 0.0, -1.0, -1.0), |r|
            vec4((r.x - at.x) * scale, (r.y - at.y) * scale, (r.right() - at.x) * scale, (r.bottom() - at.y) * scale));
        (self.draw_text.clip_rect, self.draw_text.clip_radii) = clip_vectors(clip);
        self.draw_text.text_style = self.fonts.style_for_with(cx, font, res);
        self.draw_text.font_scale = scale;
        self.draw_text.color = ink.straight(color);
        self.draw_text.set_filter(ink.matrix);
        self.draw_text.bitmap_opacity = ink.opacity;
        self.draw_text.draw_abs(cx, dvec2(anchor.x as f64, anchor.y as f64), text);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_run(
        &mut self,
        cx: &mut Cx2d,
        res: &WebResourceStore,
        xf: Affine,
        at: wt::Point,
        text: &str,
        font: &wt::FontSpec,
        color: wt::Color,
        decoration: wt::TextDecoration,
        ink: ItemColors<'_>,
        clip: Option<RoundedClip>,
    ) {
        if text.is_empty() { return; }
        let painted = color.a > 0 || ink.matrix.is_some();
        // The text style has no spacing of its own, so a spaced run draws cluster by cluster:
        // one draw and one cached layout per cluster, for spaced runs only.
        let mut spaced_width = None;
        if font.is_spaced() {
            let mut x = at.x;
            for cluster in wt::spacing_clusters(text) {
                if painted { self.text_at(cx, res, xf, wt::Point::new(x, at.y), font, color, ink, cluster, None, clip); }
                x += self.fonts.width_with(cx, font, cluster, Some(res)) + font.cluster_spacing(cluster);
            }
            spaced_width = Some(x - at.x);
        } else if painted {
            self.text_at(cx, res, xf, at, font, color, ink, text, None, clip);
        }
        if decoration.underline || decoration.overline || decoration.line_through {
            let auto = (font.size_px / 16.0).max(1.0);
            let thickness = decoration.thickness.unwrap_or(auto);
            let line_color = ink.premul(if decoration.color.a > 0 { decoration.color } else { color });
            if thickness <= 0.0 || !thickness.is_finite() || line_color.w <= 0.0 { return; }
            let laidout = self.fonts.layout_with(cx, font, text, res);
            let Some(row) = laidout.rows.first() else { return };
            let width = spaced_width.unwrap_or_else(|| row.width_without_hanging_in_lpxs());
            let ascent = row.ascender_in_lpxs;
            self.begin(cx, DrawKind::Box);
            let mut line = |top: f32, overline| {
                let rect = wt::Rect::new(at.x, top, width, thickness);
                self.draw_box.draw_decoration(cx, xf, rect, decoration.style, overline, line_color, clip);
            };
            if decoration.overline { line(at.y, true); }
            if decoration.underline {
                line(at.y + ascent + decoration.underline_offset.unwrap_or(auto), false);
            }
            if decoration.line_through {
                line(at.y + ascent * 0.68 - thickness * 0.5, false);
            }
        }
    }
}
