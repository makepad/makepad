//! `DisplayListPainter`: a `DisplayList` drawn into `Cx2d`.
//!
//! [`DisplayListPainter::paint`] submits the draws returned by [`plan_paint_with`].
//!
//! Paint order is list order. Draw calls of different shaders are kept in that order by starting
//! a new draw call whenever the kind of item changes, so a page costs one draw call per run of
//! like items, not one per item. Boxes after text that touch none of its pixels join the box
//! call before it (see `crate::draw_order`).
//!
//! A GPU that prefers SDF text is a small tiled one, where a pixel costs what its program does:
//! there the common boxes, pictures and runs go to light shaders of their own, and the same
//! rule lets a box join the last call of its shader. Other GPUs keep all boxes in one call.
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
use crate::draw_web_box::{premultiplied, BoxProbe, DrawWebBox, DrawWebImagePlain, DrawWebRoundedFill, DrawWebSolid, DrawWebSolidOpaque,
    DrawWebSvg, DrawWebText, DrawWebTextPlain, DrawWebTexture, LightBox, RoundedClip};
use crate::draw_web_calls::{clip_misses, on_pixels, relative_clip};
use crate::draw_order::{GlyphSlots, InkGuard, UNKNOWN};
use crate::draw_web_nv12::{DrawWebNv12, DrawWebNv12Plain};
use crate::image_store::{oriented_placement, WebResourceStore, WebSvg, WebTexture, WebVideoFrame, WebVideoTextures};
use crate::layers::{SharedList, Subtree};
use crate::paint_plan::{is_empty, snap_rect};
pub use crate::paint_plan::{item_bounds_in, plan_paint, plan_paint_with, BackdropPlan, LayerKind, LayerPlan,
    PaintOp, PaintPlan, PaintStats, PlanEnv, PlanePlan, PlannedItem};
use crate::svg_tier::{SvgRasterCache, SvgRenderTier};
use crate::text_measurer::{width_with_spacing, word_spacing_segments, WebFonts};
use crate::wt;
use makepad_svg::values::{AlignAxis, PreserveAspectRatio};
use makepad_widgets::makepad_draw::render_target::RenderTargetFormat;
use makepad_widgets::makepad_draw::text::font_family::FontFamilyId;
use makepad_widgets::makepad_platform::DrawShaderId;
use makepad_widgets::makepad_platform::video_file::VideoColor;
use makepad_widgets::*;
use std::collections::HashMap;
use std::sync::{Arc, Once};
use crate::paint_plan::{mul3, translation3, DrawItem, PlanOp, IDENTITY3};

/// The longest side of a rendered SVG tile, in device pixels: within every GPU's texture limit.
const MAX_TILE_SIDE: f64 = 8190.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DrawKind {
    #[default]
    None,
    Box,
    Solid,
    SolidOpaque,
    Rounded,
    Text,
    TextPlain,
    Image,
    ImagePlain,
    Video,
    VideoPlain,
    Svg,
}

impl DrawKind {
    fn is_text(self) -> bool { matches!(self, Self::Text | Self::TextPlain) }
    fn is_box(self) -> bool { matches!(self, Self::Box | Self::Solid | Self::SolidOpaque | Self::Rounded) }
}

/// An open batch, in the draw call its kind last started.
struct Lane {
    kind: DrawKind,
    /// What the calls after its own cover. A box that misses it can join the batch.
    over: Option<InkGuard>,
}

/// Values baked into a picture's geometry and shader. A change to any of them
/// needs fresh ink, even when the new picture happens to use the same texture.
#[derive(Clone, Copy, PartialEq)]
enum PictureFormat {
    Video { size: (u32, u32), color: VideoColor, orientation: wt::media::VideoOrientation, layout: VideoLayout },
    Canvas { size: (u32, u32), flip_y: bool },
}

#[derive(Clone, Copy, PartialEq)]
enum VideoLayout { Tight, Biplanar { full_chroma: bool }, External, Rgba }

struct Picture<'a> {
    format: PictureFormat,
    textures: [Option<&'a Texture>; 3],
}

impl<'a> Picture<'a> {
    fn get(res: &'a WebResourceStore, surface: wt::ExternalSurfaceId) -> Option<Self> {
        match surface {
            wt::ExternalSurfaceId::Video(handle) => {
                let frame = res.video(handle)?;
                let (layout, textures) = match &frame.textures {
                    WebVideoTextures::TightNv12 { tex } => (VideoLayout::Tight, [Some(tex), Some(tex), None]),
                    WebVideoTextures::BiplanarGpu { y, uv, full_chroma } =>
                        (VideoLayout::Biplanar { full_chroma: *full_chroma }, [Some(y), Some(uv), None]),
                    WebVideoTextures::ExternalGpu { tex } => (VideoLayout::External, [None, None, Some(tex)]),
                    WebVideoTextures::Rgba { tex } => (VideoLayout::Rgba, [Some(tex), None, None]),
                    WebVideoTextures::Deferred { .. } => return None,
                };
                let format = PictureFormat::Video { size: (frame.width, frame.height), color: frame.color,
                    orientation: frame.orientation, layout };
                Some(Self { format, textures })
            }
            wt::ExternalSurfaceId::Canvas(handle) => {
                let image = res.canvas(handle)?;
                let format = PictureFormat::Canvas { size: (image.width, image.height), flip_y: image.flip_y };
                Some(Self { format, textures: [Some(&image.texture), None, None] })
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SurfaceCall {
    format: PictureFormat,
    draw: OpacityCall,
}

impl SurfaceCall {
    /// Keep each instance and the plane, clip and filter parameters of its recording.
    /// For an in-place CPU upload only the consuming pass needs repainting.
    fn rebind(&self, cx: &mut Cx, picture: &Picture) {
        let Area::Instance(inst) = self.draw.area else { unreachable!() };
        let list = &mut cx.draw_lists[inst.draw_list_id];
        let pass = list.draw_pass_id.unwrap();
        let call = list.draw_items[inst.draw_item_id].kind.draw_call_mut().unwrap();
        let mut changed = false;
        for (slot, texture) in call.texture_slots.iter_mut().zip(picture.textures) {
            if let Some(texture) = texture {
                if slot.as_ref().is_none_or(|old| old.texture_id() != texture.texture_id()) {
                    *slot = Some(texture.clone());
                    changed = true;
                }
            }
        }
        if changed {
            let generation = cx.next_uniform_gen();
            cx.draw_lists[inst.draw_list_id].draw_items[inst.draw_item_id].kind.draw_call_mut().unwrap().mark_uniforms_dirty(generation);
        }
        cx.passes[pass].paint_dirty = true;
    }
}

/// Outcomes of requests to refresh a canvas or video picture without recording a page.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct SurfaceRefreshStats {
    pub rebound: u64,
    pub draws_updated: u64,
    pub offscreen: u64,
    pub pending: u64,
    pub redraws_requested: u64,
}

#[derive(Clone, Copy)]
enum OpacityField {
    Texture,
    TexturePlain,
    Video,
    /// Drawn opaque only: there is no opacity to patch.
    VideoPlain,
    Layer,
    /// Boxes bake their colors after filtering and premultiplication. Retain the
    /// source bytes so every step rounds exactly as it does on a fresh paint.
    Colors([Option<wt::Color>; 4]),
}

#[derive(Clone, Copy)]
pub(crate) struct OpacityCall {
    area: Area,
    recording: u64,
    shader: DrawShaderId,
    stride: usize,
    field: OpacityField,
    offset: usize,
}

impl OpacityCall {
    fn new(cx: &Cx2d, area: Area, vars: &DrawVars, field: OpacityField) -> Option<Self> {
        let inst = area.valid_instance(cx)?;
        if inst.instance_count != 1 || Some(inst.draw_list_id) != cx.get_current_draw_list_id() { return None; }
        let shader = vars.draw_shader_id?;
        let inputs = &cx.draw_shaders[shader.index].mapping.instances;
        let offset = |id, slots| inputs.find(id).filter(|i| i.slots == slots && i.offset + slots <= inputs.total_slots).map(|i| i.offset);
        let offset = match field {
            OpacityField::Texture | OpacityField::Video => offset(id!(xf_txty_op), 4)? + 2,
            OpacityField::Layer | OpacityField::TexturePlain => offset(id!(opacity), 1)?,
            OpacityField::VideoPlain => 0,
            OpacityField::Colors(_) => {
                let first = offset(id!(color0), 4)?;
                for (i, id) in [id!(color1), id!(color2), id!(color3)].into_iter().enumerate() {
                    if offset(id, 4)? != first + (i + 1) * 4 { return None; }
                }
                first
            }
        };
        Some(Self { area, recording: cx.draw_lists[inst.draw_list_id].recording_gen, shader,
            stride: inputs.total_slots, field, offset })
    }

    fn valid(&self, cx: &Cx, painter: &DisplayListPainter, root: DrawPassId, picture: bool) -> bool {
        let Some(inst) = self.area.valid_instance(cx) else { return false };
        let list = &cx.draw_lists[inst.draw_list_id];
        let Some(mut pass) = list.draw_pass_id else { return false };
        if inst.instance_count != 1 || list.recording_gen != self.recording || cx.draw_lists.is_id_freed(inst.draw_list_id)
            || cx.new_draw_event.draw_list_will_redraw(cx, inst.draw_list_id) { return false; }
        let item = &list.draw_items[inst.draw_item_id];
        let Some(call) = item.draw_call() else { return false };
        let vars = match self.field {
            OpacityField::Texture => &painter.draw_image.draw_vars,
            OpacityField::TexturePlain => &painter.draw_image_plain.draw_vars,
            OpacityField::Video => match &painter.draw_video {
                Some(draw) => &draw.draw_vars,
                None => return false,
            },
            OpacityField::VideoPlain => &painter.draw_video_plain.draw_vars,
            OpacityField::Layer => &painter.draw_layer.draw_vars,
            OpacityField::Colors(_) => &painter.draw_box.draw_vars,
        };
        if vars.draw_shader_id != Some(self.shader) || call.draw_shader_id != self.shader
            || call.total_instance_slots != self.stride || inst.instance_offset % self.stride != 0
            || item.instances.as_ref().is_none_or(|buf| buf.refused() || inst.instance_offset + self.stride > buf.len()
                || picture && (inst.instance_offset != 0 || buf.len() != self.stride))
        { return false; }
        while pass != root {
            let p = &cx.passes[pass];
            if cx.pass_attachment_is_stale(pass) || (!picture && p.live_with_parent)
                || p.main_draw_list_id.is_none_or(|id| cx.new_draw_event.draw_list_will_redraw(cx, id))
            { return false; }
            let CxDrawPassParent::DrawPass(parent) = p.parent else { return false };
            pass = parent;
        }
        true
    }

    fn write(&self, cx: &mut Cx, ink: ItemColors) {
        let Area::Instance(inst) = self.area else { unreachable!() };
        let list = &mut cx.draw_lists[inst.draw_list_id];
        let pass = list.draw_pass_id.unwrap();
        let item = &mut list.draw_items[inst.draw_item_id];
        let values = &mut item.instances.as_mut().unwrap()[inst.instance_offset + self.offset..];
        match self.field {
            OpacityField::Colors(colors) => {
                for (i, color) in colors.into_iter().enumerate() {
                    if let Some(color) = color {
                        let c = ink.premul(color);
                        values[i * 4..i * 4 + 4].copy_from_slice(&[c.x, c.y, c.z, c.w]);
                    }
                }
            }
            _ => values[0] = ink.opacity,
        }
        item.kind.draw_call_mut().unwrap().instance_dirty = true;
        cx.repaint_pass(pass);
    }
}

#[derive(Clone, Copy)]
struct RecordingRoot {
    list: DrawListId,
    generation: u64,
    pictures: u64,
    viewport: wt::Rect,
}

pub(crate) struct PaintViewport {
    pub target: wt::Size,
    pub committed: wt::Size,
}

/// Sends the draws of `vars` through homography `plane` (row-major), or leaves them flat.
fn plane_vars(cx: &mut Cx2d, vars: &mut DrawVars, plane: Option<[f32; 9]>) {
    let m = plane.unwrap_or(IDENTITY3);
    vars.set_uniform(cx.cx.cx, id!(plane_x), &[m[0], m[1], m[2], 0.0]);
    vars.set_uniform(cx.cx.cx, id!(plane_y), &[m[3], m[4], m[5], 0.0]);
    vars.set_uniform(cx.cx.cx, id!(plane_w), &[m[6], m[7], m[8], 0.0]);
    vars.set_uniform(cx.cx.cx, id!(plane_on), &[if plane.is_some() { 1.0 } else { 0.0 }]);
    // A plane's depth is its z·w divided back per vertex, so equal-depth draws in it
    // differ by an ulp; its draws are ordered by the plan and do not write depth.
    vars.options.depth_write = plane.is_none();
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
    /// Made by the first video frame that is not RGBA.
    #[rust]
    draw_video: Option<Box<DrawWebNv12>>,
    #[live]
    pub draw_solid: DrawWebSolid,
    #[live]
    pub draw_solid_opaque: DrawWebSolidOpaque,
    #[live]
    pub draw_rounded: DrawWebRoundedFill,
    #[live]
    pub draw_text_plain: DrawWebTextPlain,
    #[live]
    pub draw_image_plain: DrawWebImagePlain,
    #[live]
    pub draw_video_plain: DrawWebNv12Plain,
    #[live]
    pub fonts: WebFonts,
    #[rust]
    pub refresh_stats: SurfaceRefreshStats,
    /// The containing recording can expire independently of a retained child.
    #[rust]
    recording_root: Option<RecordingRoot>,
    /// The answer for the last rounded background drawn in this paint: the next may be of the same box.
    #[rust]
    background_inset: Option<BackgroundInset>,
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
    pub draw_layer_plain: crate::layers::DrawWebLayerPlain,
    #[live]
    pub draw_layer_opaque: crate::layers::DrawWebLayerOpaque,
    #[live]
    pub draw_blend: crate::draw_web_blend::DrawWebBlend,
    #[live]
    pub draw_fx: crate::draw_web_fx::DrawWebFx,
    /// The targets of the layers, kept between paints.
    #[rust]
    pub layers: crate::layers::LayerPool,
    #[rust]
    last_kind: DrawKind,
    /// The homography of the 3D plane being drawn, row-major, in the pass being drawn; `None`
    /// for flat draws.
    #[rust]
    plane: Option<[f32; 9]>,
    /// The open batches in the order of their draw calls, at most one of a kind. The last is of
    /// `last_kind`.
    #[rust]
    lanes: Vec<Lane>,
    /// This GPU takes the light shaders.
    #[rust]
    light: bool,
    /// The item being drawn may take them: it is flat, and no later opacity is written into it.
    #[rust]
    light_item: bool,
    /// Scratch: the light boxes of the item being drawn.
    #[rust]
    light_boxes: Vec<LightBox>,
    /// Where glyph quads sit in the text shader's instances, and its antialiasing pad in device
    /// pixels, for this paint; `None` keeps every box after text in a call of its own.
    #[rust]
    text_ink: Option<(GlyphSlots, f32)>,
    /// Where in its draw call the first box instance of the item being drawn went.
    #[rust]
    box_start: Option<usize>,
    /// Scratch: the widths of a spaced run's clusters or segments, measured once per run.
    #[rust]
    run_widths: Vec<f32>,
    /// Scratch buffer for clamped/premultiplied gradient stops; avoids allocating per gradient.
    #[rust]
    gradient_stops: Vec<(f32, Vec4f)>,
    #[rust]
    plan_scratch: crate::paint_plan::PaintPlanScratch,
    /// Environment of the scratch plan while its display list stays installed.
    #[rust]
    retained_env: Option<PlanEnv>,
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
    /// `None` in the font table, which holds each font once.
    hash: Option<u64>,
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
    /// Fonts the painted list does not hold, by hash.
    entries: [Option<TextStyleCacheEntry>; TEXT_STYLE_CACHE_SLOTS],
    /// The painted list's fonts by [`wt::FontTableId`]: a run's style is one index away.
    table: Vec<Option<TextStyleCacheEntry>>,
}

impl TextStyleCache {
    /// Starts a frame of a list with `fonts` fonts. Styles of other font generations go.
    fn begin_frame(&mut self, font_gen: u64, res_gen: u64, fonts: usize) {
        if (font_gen, res_gen) != (self.font_gen, self.res_gen) {
            self.entries.fill_with(|| None);
            self.table.clear();
            (self.font_gen, self.res_gen) = (font_gen, res_gen);
        }
        self.table.resize_with(fonts, || None);
    }

    /// The entry of `font`, which is font `id` of the list being painted when there is an id.
    /// An entry left by another list's font of that id is replaced.
    fn resolve_entry(&mut self, font: &wt::FontSpec, id: Option<wt::FontTableId>, resolve: impl FnOnce() -> TextStyle)
        -> &mut TextStyleCacheEntry {
        let (slot, hash) = match id.map(|id| id.0 as usize).filter(|&at| at < self.table.len()) {
            Some(at) => (&mut self.table[at], None),
            None => {
                let hash = crate::text_measurer::font_hash(font);
                (&mut self.entries[hash as usize & (TEXT_STYLE_CACHE_SLOTS - 1)], Some(hash))
            }
        };
        if slot.as_ref().is_none_or(|entry| entry.hash != hash || entry.spec != *font) {
            let style = resolve();
            *slot = Some(TextStyleCacheEntry { hash, spec: font.clone(), family_id: style.font_family_id(), style, ascent: None });
        }
        slot.as_mut().unwrap()
    }

    fn resolve_text_style(&mut self, font: &wt::FontSpec, id: Option<wt::FontTableId>, resolve: impl FnOnce() -> TextStyle)
        -> &mut TextStyle {
        &mut self.resolve_entry(font, id, resolve).style
    }
}

/// A run's style, resolved on a [`TextStyleCache`] miss. Resolving a new face can advance the
/// font generation, which the frame's measure caches then follow.
fn resolve_run_style(fonts: &mut WebFonts, cx: &mut Cx, font: &wt::FontSpec, res: &WebResourceStore) -> TextStyle {
    let style = fonts.style_for_with(cx, font, res);
    fonts.sync_for_frame(cx);
    style
}

/// CSS Backgrounds 3 §3.3 rounds border widths down to whole device pixels,
/// keeping at least one pixel. Only translations and uniform zoom stay on grid.
fn snap_widths(w: wt::EdgeSizes, scale: f32) -> wt::EdgeSizes {
    let side = |w: f32| if w > 0.0 && w.is_finite() { (w * scale + 0.01).floor().max(1.0) / scale } else { w };
    wt::EdgeSizes { top: side(w.top), right: side(w.right), bottom: side(w.bottom), left: side(w.left) }
}

/// A decoration line on device pixels. It is as thick wherever it falls, and at least a pixel.
fn snap_line(xf: Affine, dpi: f32, line: wt::Rect) -> wt::Rect {
    let scale = xf.d * dpi;
    wt::Rect { height: (line.height * scale).round().max(1.0) / scale, ..snap_rect(xf, dpi, line) }
}

/// `at` moved up or down to the nearest place where the baseline `ascent` below it is on a device pixel.
fn snap_baseline(xf: Affine, dpi: f32, at: wt::Point, ascent: f32) -> wt::Point {
    let scale = f64::from(xf.d) * f64::from(dpi);
    let baseline = f64::from(at.y + ascent) * scale + f64::from(xf.ty) * f64::from(dpi);
    let y = f64::from(at.y) + ((baseline + 0.5 + 1.0 / 256.0).floor() - baseline) / scale;
    if y.is_finite() { wt::Point::new(at.x, y as f32) } else { at }
}

/// How far the backgrounds of one rounded box draw inside its edge.
#[derive(Clone)]
pub(crate) struct BackgroundInset { items: std::ops::Range<usize>, rect: wt::Rect, radii: wt::BorderRadii, inset: f32 }

impl BackgroundInset {
    /// This depends on intervening property items even when the planner
    /// emits no draw for them. Retained ink must use the same test as paint.
    pub(crate) fn at(cache: &mut Option<Self>, items: &[wt::DisplayItem], idx: usize) -> f32 {
        let (rect, radii) = match &items[idx] {
            wt::DisplayItem::FillRect { rect, radii, .. } => (*rect, *radii),
            wt::DisplayItem::FillGradient(g) => (g.rect, g.radii),
            wt::DisplayItem::FillImage(f) => (f.rect, f.radii),
            _ => return 0.,
        };
        if [radii.tl, radii.tr, radii.br, radii.bl].iter().all(|r| *r <= 0.) { return 0.; }
        if let Some(b) = cache.as_ref().filter(|b| b.items.contains(&idx) && b.rect == rect && b.radii == radii) {
            return b.inset;
        }
        cache.insert(opaque_border_inset(items, idx, rect, radii)).inset
    }
}

/// How far background `items[idx]` of the box `rect` draws inside it, as the box's other
/// backgrounds after it do. Under an opaque solid border of the same rounded box they stop short
/// of the outer edge, where both are antialiased and their colour would show around the border.
fn opaque_border_inset(items: &[wt::DisplayItem], idx: usize, rect: wt::Rect, radii: wt::BorderRadii) -> BackgroundInset {
    use wt::DisplayItem::*;
    let mut found = BackgroundInset { items: idx..idx + 1, rect, radii, inset: 0.0 };
    for next in &items[idx + 1..] {
        match next {
            Border(b) if b.rect == rect && b.radii == radii => {
                let widths = [b.widths.top, b.widths.right, b.widths.bottom, b.widths.left];
                let covers = (0..4).all(|i| widths[i] >= 2.0 && b.styles[i] == wt::BorderStyle::Solid && b.colors[i].a == 255);
                found.inset = if covers { 1.0 } else { 0.0 };
                break;
            }
            // The box's other backgrounds and its inset shadows lie between.
            FillRect { rect: r, .. } if *r == rect => {}
            FillGradient(g) if g.rect == rect => {}
            FillImage(f) if f.rect == rect => {}
            BoxShadow(s) if s.inset => {}
            SetImageRendering { .. } => {}
            _ => break,
        }
        found.items.end += 1;
    }
    found
}

fn inset_rounded(rect: wt::Rect, radii: wt::BorderRadii, inset: f32) -> (wt::Rect, wt::BorderRadii) {
    if inset <= 0.0 { return (rect, radii); }
    let side = |r: f32| (r - inset).max(0.0);
    (wt::Rect::new(rect.x + inset, rect.y + inset, (rect.width - 2.0 * inset).max(0.0), (rect.height - 2.0 * inset).max(0.0)),
        wt::BorderRadii { tl: side(radii.tl), tr: side(radii.tr), br: side(radii.br), bl: side(radii.bl) })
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
    /// in `res`. A handle `res` does not hold draws nothing. A picture `res` evicted from the GPU
    /// (over its budget, or shed in a background tab) is decoded and uploaded again as it is drawn.
    pub fn paint(&mut self, cx: &mut Cx2d, origin: Vec2d, list: &wt::DisplayList, res: &mut WebResourceStore) {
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
        res: &mut WebResourceStore,
    ) {
        let view = PaintViewport { target: list.viewport, committed: list.viewport };
        self.paint_list(cx, origin, view, list, index, res, None);
    }

    pub(crate) fn invalidate_plan(&mut self) {
        self.retained_env = None;
        self.recording_root = None;
    }

    pub(crate) fn patch_opacity(&mut self, index: usize, opacity: f32) {
        if self.retained_env.is_some() && !self.plan_scratch.patch_opacity(index, opacity) {
            self.retained_env = None;
        }
    }

    /// The planner only indexes independent opacity values. A funded enclosing
    /// group keeps its own multiplier on its composite; folded products replan.
    pub(crate) fn refresh_opacity(&mut self, cx: &mut Cx, res: &WebResourceStore, changed: &[usize]) -> bool {
        let Some(RecordingRoot { list, generation, pictures, viewport }) = self.recording_root else { return false };
        let Some(env) = self.retained_env else { return false };
        if pictures != res.picture_gen || cx.draw_lists.is_id_freed(list)
            || cx.draw_lists[list].recording_gen != generation || cx.new_draw_event.draw_list_will_redraw(cx, list)
        { return false; }
        let Some(root) = cx.draw_lists[list].draw_pass_id else { return false };
        let dpi = cx.passes[root].dpi_factor.map_or(env.dpi, |dpi| dpi as f32);
        if PlanEnv::from_hardware(&cx.hardware_budgets(), viewport, dpi) != env
            || self.text_styles.font_gen != WebFonts::generation(cx) || self.text_styles.res_gen != res.fonts_generation()
        { return false; }
        // Validate the entire commit before touching any buffer or retained key.
        for &slot in changed {
            let Some(op) = self.plan_scratch.opacity_op(slot) else { return false };
            if !self.layers.opacity_call(op).is_some_and(|call| call.valid(cx, self, root, false)) { return false; }
        }
        for &slot in changed {
            let op = self.plan_scratch.opacity_op(slot).unwrap();
            let ink = match &self.plan_scratch.ops[op] {
                PlanOp::Draw(draw) => ItemColors { opacity: draw.opacity, matrix: draw.matrix.as_deref() },
                PlanOp::EndLayer(id) => ItemColors { opacity: self.plan_scratch.layers[*id as usize].opacity, matrix: None },
                _ => unreachable!(),
            };
            self.layers.opacity_call(op).unwrap().write(cx, ink);
            self.layers.patch_layer_key(cx, op, ink.opacity);
        }
        true
    }

    /// Only WebSurface owns an installed list and invalidates on replacement or scroll.
    /// Video and canvas draws resolve their current resources when submitted.
    pub(crate) fn paint_list(
        &mut self,
        cx: &mut Cx2d,
        origin: Vec2d,
        PaintViewport { target, committed }: PaintViewport,
        list: &wt::DisplayList,
        index: Option<&crate::spatial_plan::DisplayListSpatialIndex>,
        res: &mut WebResourceStore,
        mut surface: Option<(SharedList, &mut crate::CompositorLayers)>,
    ) {
        let installed = surface.is_some();
        res.draw_surfaces(cx);
        // What workers decoded since the last paint goes up now, within this paint's share.
        res.upload_decoded_images(cx);
        drop(res.retry_canvas_frames(cx));
        let started = self.profile_timing.then(std::time::Instant::now);
        let mut origin = wt::Point { x: origin.x as f32, y: origin.y as f32 };
        // A pending resize changes the clip, never the committed coordinate system.
        // Overscan belongs to the old scroll range, not to the exposed canvas.
        let viewport = wt::Rect::new(0., 0., target.width.min(committed.width), target.height.min(committed.height));
        // The layer and pass budgets of this machine's GPU, at this viewport and density.
        let env = PlanEnv::from_hardware(&cx.hardware_budgets(), viewport, cx.current_dpi_factor() as f32);
        if self.clear_gen != res.clear_generation() {
            self.clear_document(cx, res.clear_generation());
        }
        let fonts = (WebFonts::generation(cx), res.fonts_generation());
        self.text_styles.begin_frame(fonts.0, fonts.1, list.fonts.len());
        self.fonts.sync_for_frame(cx);
        let mut plan = std::mem::take(&mut self.plan_scratch);
        if self.retained_env.take() != Some(env) || !installed || !plan.filters_current(res) {
            if let Some((_, layers)) = &mut surface {
                std::mem::swap(&mut plan.overrides, &mut layers.overrides);
            }
            match index {
                Some(idx) => crate::spatial_plan::plan_windowed_with_resources(list, idx, viewport, env, &mut plan, Some(res)),
                None => crate::paint_plan::plan_full_into(list, viewport, env, &mut plan, Some(res)),
            }
            if let Some((_, layers)) = &mut surface {
                std::mem::swap(&mut plan.overrides, &mut layers.overrides);
            }
        }
        self.stats = plan.stats;
        let planned = started.map(|_| std::time::Instant::now());
        self.layers.next_frame(cx, surface.as_ref().map(|(list, _)| list), env);
        let (shared, layers) = if let Some((list, layers)) = surface {
            self.layers.retain_nodes(layers);
            (Some(list), Some(&*layers))
        } else { (None, None) };
        self.missing_resources = 0;
        self.background_inset = None;
        self.last_kind = DrawKind::None;
        self.lanes.clear();
        self.light = cx.prefers_sdf_text();
        self.light_item = self.light;
        self.text_ink = None;
        self.draw_text.begin_deferred_slug_flush();
        self.svg_draws.retain(|id, (generation, _)| res.svg(*id).is_some_and(|svg| svg.generation == *generation));
        self.svg_rasters.next_frame(res);

        let viewport = wt::Rect { x: origin.x, y: origin.y, ..viewport };
        let clipped = !is_empty(viewport);
        // A root layer holds the page background too: a backdrop filter at the root reads it.
        let root = plan.layers.first().is_some_and(|layer| layer.kind == LayerKind::Root && layer.layered);
        let background = |painter: &mut Self, cx: &mut Cx2d, rect: wt::Rect| {
            if list.background.a > 0 && !is_empty(rect) {
                painter.draw_boxes(cx, |b, cx|
                    b.draw_fill(cx, Affine::IDENTITY, rect, wt::BorderRadii::ZERO, premultiplied(list.background, 1.0), None));
            }
        };
        // A root effect can read the background. Keep the two exposed strips
        // outside that layer and disjoint, including for translucent canvases.
        if target.width > viewport.width || target.height > viewport.height {
            background(self, cx, wt::Rect::new(viewport.right(), origin.y, target.width - viewport.width, target.height));
            background(self, cx, wt::Rect::new(origin.x, viewport.bottom(), viewport.width, target.height - viewport.height));
            self.flush_batch(cx);
        }
        if clipped {
            cx.push_clip_rect(to_makepad_rect(viewport));
        }
        // Keep independently animated pictures and compositor overrides in the
        // ordinary plan, whose draw calls can be patched between recordings.
        let static_root = target == list.viewport && layers.is_some_and(|l| l.overrides.pinch.is_none() && l.overrides.values.is_empty())
            && !res.has_animated_images();
        let mut tiles = None;
        // Tiles that hold the background need none under them where they lie edge to edge.
        let mut covered = crate::paint_plan::hides_background(list, &plan, wt::Rect { x: 0., y: 0., ..viewport });
        if static_root {
            let groups = matches!(shared, Some(SharedList::Scene(_)));
            tiles = crate::paint_plan::scroll_tiles(list, &plan, origin, cx.current_dpi_factor(), groups, &mut self.stats);
            covered |= list.background.a == 255 && matches!(tiles, Some((_, true)));
        }
        if !root && !covered {
            background(self, cx, viewport);
        }
        res.begin_paint_frame();
        let mut open = Vec::new();
        let mut blend_backdrop = None;
        // The origin and homography each open plane replaced, and the homography of the pass
        // each open layer sits in.
        let mut planes_open: Vec<(wt::Point, Option<[f32; 9]>)> = Vec::new();
        let mut layer_planes: Vec<Option<[f32; 9]>> = Vec::new();
        self.recording_root = None;
        let mut cursor = 0;
        if let Some((tiles, _)) = tiles {
            self.flush_batch(cx);
            for tile in &tiles {
                let tree = Subtree { id: 0, tile: Some(tile), source: false, start: 0, ops: &tile.ops,
                    plan: &plan, list, shared: shared.as_ref(), layers, resources: res, fonts };
                let (layer, inner) = self.begin_layer(cx, &tile.layer, origin, None, None, &tree);
                if !layer.kept() {
                    if let Some(ground) = tile.ground {
                        let rect = offset_rect(tile.layer.extent, inner);
                        self.draw_boxes(cx, |b, cx| b.draw_fill(cx, Affine::IDENTITY, rect, wt::BorderRadii::ZERO, premultiplied(ground, 1.), None));
                    }
                    // The groups open around the op, and the origin of its pass.
                    let (mut groups, mut inner, mut at) = (Vec::new(), inner, 0);
                    while at < tile.ops.len() {
                        let op = &tile.ops[at];
                        at += 1;
                        match op {
                            PlanOp::Draw(draw) => self.draw_item(cx, inner, draw, list, &list.items[draw.item], res),
                            PlanOp::PushClip(rect) => {
                                self.flush_batch(cx);
                                cx.push_clip_rect(to_makepad_rect(offset_rect(*rect, inner)));
                            }
                            PlanOp::PopClip => { self.flush_batch(cx); cx.pop_clip_rect(); }
                            PlanOp::BeginLayer(id) => {
                                self.flush_batch(cx);
                                let end = at + tile.ops[at..].iter().position(|op| *op == PlanOp::EndLayer(*id)).unwrap();
                                let tree = Subtree { id: *id, tile: None, source: false, start: at, ops: &tile.ops[at..end],
                                    plan: &plan, list, shared: shared.as_ref(), layers, resources: res, fonts };
                                let (group, origin) = self.begin_layer(cx, &plan.layers[*id as usize], inner, None, None, &tree);
                                if group.kept() { at = end; }
                                groups.push(group);
                                inner = origin;
                            }
                            PlanOp::EndLayer(id) => {
                                self.flush_batch(cx);
                                inner = self.end_layer(cx, &plan.layers[*id as usize], groups.pop().unwrap(), list, res);
                            }
                            _ => unreachable!("scroll tiles contain only ink, clips and opacity groups"),
                        }
                    }
                    self.flush_batch(cx);
                }
                self.end_layer(cx, &tile.layer, layer, list, res);
            }
            cursor = plan.ops.len();
        }
        while cursor < plan.ops.len() {
            let op = &plan.ops[cursor];
            cursor += 1;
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
                    if let Some(layer) = open.last_mut() {
                        let spec = &plan.layers[*index as usize];
                        let end = plan.layer_ranges[*index as usize].end;
                        let tree = Subtree { id: *index, tile: None, source: true, start: cursor, ops: &plan.ops[cursor..end],
                            plan: &plan, list, shared: shared.as_ref(), layers, resources: res, fonts };
                        self.mask_source(cx, spec, layer, origin, &tree);
                        if layer.kept() { cursor = end; }
                    }
                }
                PlanOp::BeginLayer(index) => {
                    self.flush_batch(cx);
                    let inherited_host = open.last().and_then(|l| l.host_backdrop.clone());
                    let spec = &plan.layers[*index as usize];
                    let range = &plan.layer_ranges[*index as usize];
                    // The mask multiplies its content. When culling left no content,
                    // neither its cleared target nor the source can contribute ink.
                    if range.source == Some(cursor) && spec.kind == LayerKind::Mask && !range.live
                        && spec.stages.is_empty() && spec.backdrops.is_empty()
                        && blend_backdrop.is_none() && inherited_host.is_none()
                    {
                        cursor = range.end + 1;
                        continue;
                    }
                    let end = range.source.unwrap_or(range.end);
                    let tree = Subtree { id: *index, tile: None, source: false, start: cursor, ops: &plan.ops[cursor..end],
                        plan: &plan, list, shared: shared.as_ref(), layers, resources: res, fonts };
                    let (layer, inner) = self.begin_layer(cx, spec, origin, blend_backdrop.take(), inherited_host, &tree);
                    if layer.kept() { cursor = end; }
                    open.push(layer);
                    origin = inner;
                    // A layer's content is drawn flat in its own pass; its composite takes the plane.
                    layer_planes.push(self.plane);
                    if self.plane.is_some() { self.set_plane(cx, None); }
                    if root && *index == 0 {
                        background(self, cx, wt::Rect { x: origin.x, y: origin.y, ..viewport });
                    }
                }
                PlanOp::EndLayer(index) => {
                    self.flush_batch(cx);
                    if let Some(plane) = layer_planes.pop().filter(|p| *p != self.plane) { self.set_plane(cx, plane); }
                    if let Some(layer) = open.pop() {
                        let spec = &plan.layers[*index as usize];
                        origin = self.end_layer(cx, spec, layer, list, res);
                        if installed && spec.opacity < 1. && !matches!(spec.kind, LayerKind::Blend(_))
                            && open.iter().all(|l| l.can_refresh())
                        {
                            let vars = &self.draw_layer.draw_vars;
                            if let Some(call) = OpacityCall::new(cx, vars.area(), vars, OpacityField::Layer) {
                                self.layers.record_opacity(cursor - 1, call, open.is_empty());
                            }
                        }
                    }
                }
                PlanOp::Backdrop { layer, index } => {
                    self.flush_batch(cx);
                    if let Some(layer_open) = open.last() {
                        blend_backdrop = self.backdrop(cx, &plan.layers[*layer as usize], layer_open, *index as usize, origin);
                    }
                }
                PlanOp::BeginPlane(index) => {
                    self.flush_batch(cx);
                    let local = plan.planes[*index as usize].homography;
                    let placed = mul3(&mul3(&self.plane.unwrap_or(IDENTITY3), &translation3(origin)), &local);
                    planes_open.push((origin, self.plane));
                    origin = wt::Point::ZERO;
                    self.set_plane(cx, Some(placed));
                }
                PlanOp::EndPlane => {
                    self.flush_batch(cx);
                    if let Some((outer, plane)) = planes_open.pop() {
                        origin = outer;
                        self.set_plane(cx, plane);
                    }
                }
                PlanOp::Draw(planned) => {
                    let item = &list.items[planned.item];
                    let patchable = installed && planned.opacity < 1. && open.iter().all(|l| l.can_refresh());
                    let surface = match item {
                        wt::DisplayItem::DrawVideo { video, .. } if installed => Some(wt::ExternalSurfaceId::Video(*video)),
                        wt::DisplayItem::DrawCanvas { canvas, .. } if installed => Some(wt::ExternalSurfaceId::Canvas(*canvas)),
                        _ => None,
                    };
                    // Each replaceable binding owns its call, including consecutive appearances
                    // of a single video and RGBA pictures next to ordinary images.
                    if surface.is_some() && matches!(self.last_kind, DrawKind::Image | DrawKind::ImagePlain | DrawKind::Video | DrawKind::VideoPlain) {
                        self.last_kind = DrawKind::None;
                    }
                    let missing = self.missing_resources;
                    self.box_start = None;
                    self.light_item = self.light && !patchable && self.plane.is_none();
                    self.draw_item(cx, origin, planned, list, item, res);
                    if patchable || surface.is_some() {
                        let draw = if missing == self.missing_resources { self.draw_opacity_call(cx, item) } else { None };
                        if let Some(call) = draw.filter(|_| patchable) {
                            self.layers.record_opacity(cursor - 1, call, open.is_empty());
                        }
                        if let Some(surface) = surface {
                            let call = draw.and_then(|draw| Some(SurfaceCall { draw, format: Picture::get(res, surface)?.format }));
                            self.layers.record_surface(surface, call);
                            self.last_kind = DrawKind::None;
                        }
                    }
                }
            }
        }
        if self.plane.is_some() { self.set_plane(cx, None); }
        self.light_item = false;
        res.end_paint_frame();
        self.layers.trim(cx, &self.stats);
        self.flush_batch(cx);
        self.clear_texture_bindings();
        if clipped {
            cx.pop_clip_rect();
        }
        self.draw_text.end_deferred_slug_flush(cx);
        self.plan_scratch = plan;
        self.retained_env = installed.then_some(env);
        if installed {
            self.recording_root = cx.get_current_draw_list_id().map(|list_id| RecordingRoot {
                list: list_id, generation: cx.draw_lists[list_id].recording_gen, pictures: res.picture_gen,
                viewport: wt::Rect::new(0., 0., viewport.width, viewport.height),
            });
        }
        if let (Some(started), Some(planned)) = (started, planned) {
            let micros = |d: std::time::Duration| d.as_micros().min(u32::MAX as u128) as u32;
            self.last_times = [micros(planned.duration_since(started)), micros(planned.elapsed())];
        } else {
            self.last_times = [0, 0];
        }
    }

    fn draw_opacity_call(&self, cx: &Cx2d, item: &wt::DisplayItem) -> Option<OpacityCall> {
        use wt::DisplayItem::*;
        let texture = |vars: &DrawVars| OpacityCall::new(cx, vars.area(), vars, OpacityField::Texture);
        let plain = |vars: &DrawVars, field| OpacityCall::new(cx, vars.area(), vars, field);
        let colors = match item {
            DrawCanvas { .. } | DrawVideo { .. } if self.last_kind == DrawKind::ImagePlain =>
                return plain(&self.draw_image_plain.draw_vars, OpacityField::TexturePlain),
            DrawVideo { .. } if self.last_kind == DrawKind::VideoPlain =>
                return plain(&self.draw_video_plain.draw_vars, OpacityField::VideoPlain),
            DrawImage { .. } | DrawCanvas { .. } => return texture(&self.draw_image.draw_vars),
            FillImage(f) if matches!(f.picture, wt::PictureRef::Image(_)) && !is_empty(f.rect) && !is_empty(f.tile) =>
                return texture(&self.draw_image.draw_vars),
            DrawVideo { .. } if self.last_kind == DrawKind::Video => {
                let vars = &self.draw_video.as_ref()?.draw_vars;
                return OpacityCall::new(cx, vars.area(), vars, OpacityField::Video);
            }
            DrawVideo { .. } => return texture(&self.draw_image.draw_vars),
            FillRect { color, .. } => [Some(*color), None, None, None],
            BoxShadow(s) => [Some(s.color), None, None, None],
            Border(b) => {
                let w = self.draw_box.vec_a;
                let widths = [w.x, w.y, w.z, w.w];
                std::array::from_fn(|i| (widths[i] > 0.).then_some(b.colors[i]))
            }
            FillGradient(g) => {
                let stops = &g.fill.stops;
                let last = stops.len().checked_sub(1)?;
                // Degenerate gradients can collapse to the last stop.
                if last > 3 || (g.fill.repeating && self.gradient_stops[last].0 <= self.gradient_stops[0].0)
                    || matches!(g.fill.kind, wt::GradientKind::Radial { radii, .. } if radii.width <= 0. || radii.height <= 0.)
                { return None; }
                std::array::from_fn(|i| Some(stops[i.min(last)].color))
            }
            _ => return None,
        };
        // The batch owns its buffer until flush. Only the single instance added by
        // this item belongs to the slot, never the surrounding run of boxes.
        let batch = self.draw_box.many_instances.as_ref()?;
        let mut inst = batch.instance_area;
        inst.instance_offset = self.box_start?;
        inst.instance_count = 1;
        let vars = &self.draw_box.draw_vars;
        if batch.instances.len() != inst.instance_offset + vars.as_slice().len() { return None; }
        OpacityCall::new(cx, Area::Instance(inst), vars, OpacityField::Colors(colors))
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
        self.invalidate_plan();
        self.plan_scratch.clear_document();
        self.layers.release_all(cx);
        self.clear_svg_caches();
        self.clear_texture_bindings();
    }

    /// The recorded draws own these references. A shader unused after a
    /// scroll must not pin its last offscreen target or video picture.
    fn clear_texture_bindings(&mut self) {
        self.draw_image.draw_vars.texture_slots.fill(None);
        self.draw_image_plain.draw_vars.texture_slots.fill(None);
        if let Some(video) = &mut self.draw_video { video.draw_vars.texture_slots.fill(None); }
        self.draw_video_plain.draw_vars.texture_slots.fill(None);
        self.draw_layer.draw_vars.texture_slots.fill(None);
        self.draw_layer_plain.draw_vars.texture_slots.fill(None);
        self.draw_layer_opaque.draw_vars.texture_slots.fill(None);
        self.draw_fx.draw_vars.texture_slots.fill(None);
        self.draw_blend.draw_vars.texture_slots.fill(None);
    }

    /// Closes the open `many_instances` batches before a clip, pass, or draw-kind transition.
    pub(crate) fn flush_batch(&mut self, cx: &mut Cx2d) {
        while let Some(lane) = self.lanes.pop() { self.close_batch(cx, lane.kind); }
    }

    fn close_batch(&mut self, cx: &mut Cx2d, kind: DrawKind) {
        match kind {
            DrawKind::Text => self.draw_text.end_many_instances(cx),
            DrawKind::TextPlain => self.draw_text_plain.end_many_instances(cx),
            _ => self.box_quad(kind).end_many_instances(cx),
        }
    }

    fn box_quad(&mut self, kind: DrawKind) -> &mut DrawQuad {
        match kind {
            DrawKind::Box => &mut self.draw_box,
            DrawKind::Solid => &mut self.draw_solid,
            DrawKind::SolidOpaque => &mut self.draw_solid_opaque,
            DrawKind::Rounded => &mut self.draw_rounded,
            _ => unreachable!("{kind:?} is no box"),
        }
    }

    /// No homography applies to the next draw.
    pub(crate) fn flat(&self) -> bool { self.plane.is_none() }

    /// Draws from here on go through homography `plane` (row-major), or are flat. The next draw
    /// starts a draw call of its own, which carries it.
    fn set_plane(&mut self, cx: &mut Cx2d, plane: Option<[f32; 9]>) {
        self.plane = plane;
        for vars in [&mut self.draw_box.draw_vars, &mut self.draw_text.draw_vars, &mut self.draw_image.draw_vars,
            &mut self.draw_layer.draw_vars].into_iter().chain(self.draw_video.as_mut().map(|video| &mut video.draw_vars)) {
            plane_vars(cx, vars, plane);
        }
        self.last_kind = DrawKind::None;
    }

    /// The pass being drawn changed: the next draw starts a draw call of its own.
    pub(crate) fn pass_changed(&mut self) {
        debug_assert!(self.lanes.is_empty(), "batch must be flushed before switching render passes");
        self.last_kind = DrawKind::None;
    }

    /// Keeps draws in list order: a draw of another kind than the last starts a new draw call,
    /// so it is not batched into an earlier call of its own shader, under what came between.
    /// The batches that a later box may still join stay open (see [`Self::begin_box`]).
    fn begin(&mut self, cx: &mut Cx2d, kind: DrawKind) {
        if self.last_kind != kind {
            if kind.is_text() && self.text_ink.is_none() {
                // The shader is lazy. Resolve its instance layout on the first run, including the first frame.
                self.draw_text.draw_vars.ensure_shader_ready(cx);
                let aa_pad = self.draw_text.get_aa_pad_px(cx.cx.cx);
                self.text_ink = GlyphSlots::of(cx, &self.draw_text.draw_vars).map(|slots| (slots, aa_pad));
            }
            let joinable = self.plane.is_none() && if kind.is_text() {
                self.text_ink.is_some() && (self.last_kind.is_box() || self.light && self.last_kind.is_text())
            } else {
                self.light && kind.is_box() && (self.last_kind.is_box() || self.last_kind.is_text())
            };
            if joinable {
                // A clip change closed the batches: the last reopens in the call just drawn.
                self.open_batch(cx, self.last_kind);
                if let Some(at) = self.lanes.iter().position(|lane| lane.kind == kind) {
                    self.lanes.remove(at);
                    self.close_batch(cx, kind);
                }
            } else {
                self.flush_batch(cx);
            }
            self.last_kind = kind;
            match kind {
                DrawKind::Text | DrawKind::TextPlain => {
                    // new_draw_call already bound the font atlases and the pass uniforms.
                    // Only reopening after a clip change needs to bind them again.
                    let text = if kind == DrawKind::Text { &mut self.draw_text.draw_super } else { &mut self.draw_text_plain.draw_super.draw_super };
                    text.new_draw_call(cx);
                    text.many_instances = cx.begin_many_aligned_instances(&mut text.draw_vars);
                    self.lanes.push(Lane { kind, over: None });
                }
                DrawKind::Image => self.draw_image.new_draw_call(cx),
                DrawKind::ImagePlain => self.draw_image_plain.new_draw_call(cx),
                DrawKind::Video => self.video(cx).new_draw_call(cx),
                DrawKind::VideoPlain => self.draw_video_plain.new_draw_call(cx),
                // Each SVG mesh is its own draw call already.
                DrawKind::Svg | DrawKind::None => {}
                _ => self.box_quad(kind).new_draw_call(cx),
            }
        }
        self.open_batch(cx, kind);
    }

    fn open_batch(&mut self, cx: &mut Cx2d, kind: DrawKind) {
        if self.lanes.iter().any(|lane| lane.kind == kind) { return; }
        match kind {
            DrawKind::Text => self.draw_text.begin_many_instances(cx),
            DrawKind::TextPlain => self.draw_text_plain.begin_many_instances(cx),
            _ if kind.is_box() => {
                let quad = self.box_quad(kind);
                quad.draw_vars.append_group_id = cx.draw_call_group_background().0;
                quad.begin_many_instances(cx);
            }
            _ => return,
        }
        self.lanes.push(Lane { kind, over: None });
    }

    /// Opens the batch for boxes of `kind` that cover `ink`. When they cover no pixel drawn since
    /// that kind's open batch they join it: under those draws, where list order puts them over,
    /// changes no pixel. Others start a call after them.
    fn begin_box(&mut self, cx: &mut Cx2d, kind: DrawKind, ink: Option<wt::Rect>) {
        let at = self.lanes.iter().position(|lane| lane.kind == kind);
        let joins = at.is_some_and(|at| at + 1 == self.lanes.len()
            || self.lanes[at].over.as_ref().is_none_or(|over| over.clear_of(ink)) && self.box_quad(kind).many_instances.is_some());
        if !joins { self.begin(cx, kind); }
        self.cover(cx, kind, ink);
    }

    /// Notes a draw of `kind` that covers `ink`, for the batches whose calls come before its own.
    fn cover(&mut self, cx: &Cx2d, kind: DrawKind, ink: Option<wt::Rect>) {
        let (dpi, aa_pad) = (cx.current_dpi_factor() as f32, self.text_ink.map_or(1., |(_, aa_pad)| aa_pad));
        for lane in self.lanes.iter_mut().take_while(|lane| lane.kind != kind) {
            lane.over.get_or_insert_with(|| InkGuard::new(dpi, aa_pad)).add(ink);
        }
    }

    /// Draws an item's boxes with `draw`: with the light shaders when those draw all of them,
    /// else with `DrawWebBox`.
    pub(crate) fn draw_boxes(&mut self, cx: &mut Cx2d, mut draw: impl FnMut(&mut DrawWebBox, &mut Cx2d)) {
        let mut ink = None;
        if self.light || self.lanes.len() > 1 {
            let boxes = self.light_item.then(|| std::mem::take(&mut self.light_boxes));
            self.draw_box.probe = Some(BoxProbe { ink: None, light: boxes });
            draw(&mut self.draw_box, cx);
            let probe = self.draw_box.probe.take().unwrap();
            if let Some(mut boxes) = probe.light {
                for b in boxes.drain(..) { self.draw_light_box(cx, b); }
                self.light_boxes = boxes;
                return;
            }
            ink = probe.ink;
        }
        self.begin_box(cx, DrawKind::Box, ink);
        self.box_start = self.draw_box.many_instances.as_ref().map(|batch| batch.instances.len());
        draw(&mut self.draw_box, cx);
    }

    fn draw_light_box(&mut self, cx: &mut Cx2d, LightBox { rect, radii, color }: LightBox) {
        let kind = if radii != Vec4f::default() { DrawKind::Rounded } else if color.w >= 1. { DrawKind::SolidOpaque } else { DrawKind::Solid };
        self.begin_box(cx, kind, Some(rect));
        match kind {
            DrawKind::Rounded => (self.draw_rounded.color, self.draw_rounded.radii) = (color, radii),
            DrawKind::SolidOpaque => self.draw_solid_opaque.color = color,
            _ => self.draw_solid.color = color,
        }
        self.box_quad(kind).draw_abs(cx, to_makepad_rect(rect));
    }

    /// Draws `texture` over `rect` with the light picture shader, or answers false when it needs
    /// `DrawWebTexture`.
    fn draw_plain_picture(&mut self, cx: &mut Cx2d, xf: Affine, rect: wt::Rect, texture: &Texture, flip_y: bool, ink: ItemColors<'_>,
        clip: Option<RoundedClip>) -> bool {
        let dpi = cx.current_dpi_factor() as f32;
        if !self.light_item || ink.matrix.is_some() || self.draw_image.nearest > 0.5 { return false; }
        let Some(rect) = on_pixels(xf, dpi, rect).filter(|&rect| clip_misses(clip, dpi, rect)) else { return false };
        self.draw_image_plain.draw_vars.set_texture(0, texture);
        self.begin(cx, DrawKind::ImagePlain);
        self.draw_image_plain.opacity = ink.opacity;
        self.draw_image_plain.flip_y = if flip_y { 1.0 } else { 0.0 };
        self.draw_image_plain.draw_abs(cx, to_makepad_rect(rect));
        true
    }

    /// Draws `item` of `list` (whose text a run's is) as `planned`.
    fn draw_item(&mut self, cx: &mut Cx2d, origin: wt::Point, planned: &DrawItem<usize>, list: &wt::DisplayList, item: &wt::DisplayItem,
        res: &mut WebResourceStore) {
        let xf = Affine::translation(origin.x, origin.y).then_inner(&planned.transform);
        let ink = ItemColors { opacity: planned.opacity, matrix: planned.matrix.as_deref() };
        let clip = planned.rounded_clip.map(|clip| RoundedClip { rect: offset_rect(clip.rect, origin), radii: clip.radii });
        let dpi = cx.current_dpi_factor() as f32;
        // Where a box of the item is drawn: on the device grid, when its edges are kept there.
        let placed = |rect: wt::Rect| if planned.on_grid { snap_rect(xf, dpi, rect) } else { rect };
        // A background's box, kept out from under the antialiased corners of an opaque border.
        let background = |painter: &mut Self, rect: wt::Rect, radii: wt::BorderRadii| {
            let inset = BackgroundInset::at(&mut painter.background_inset, &list.items, planned.item);
            inset_rounded(placed(rect), radii, inset)
        };
        // The first tile starts on the grid. Repeated tiles keep their size and pitch.
        let placed_tile = |tile: wt::Rect, pitch: wt::Size| {
            let on_grid = placed(tile);
            wt::Rect {
                width: if pitch.width > 0.0 { tile.width } else { on_grid.width },
                height: if pitch.height > 0.0 { tile.height } else { on_grid.height },
                ..on_grid
            }
        };
        self.draw_image.nearest = if planned.pixelated { 1.0 } else { 0.0 };
        match item {
            wt::DisplayItem::FillRect { rect, color, radii } => {
                if color.a == 0 && ink.matrix.is_none() {
                    return;
                }
                let color = ink.premul(*color);
                let (rect, radii) = background(self, *rect, *radii);
                self.draw_boxes(cx, |b, cx| b.draw_fill(cx, xf, rect, radii, color, clip));
            }
            wt::DisplayItem::FillGradient(g) => {
                let wt::FillGradientData { rect, radii, tile, pitch, fill } = &**g;
                let ((rect, radii), tile) = (background(self, *rect, *radii), placed_tile(*tile, *pitch));
                let stops = &fill.stops;
                self.gradient_stops.clear();
                self.gradient_stops.reserve(stops.len());
                for stop in stops {
                    // Offsets never go backwards, as CSS fixes them up.
                    let floor = self.gradient_stops.last().map_or(f32::MIN, |last| last.0);
                    let offset = if stop.offset.is_finite() { stop.offset.max(floor) } else { floor.max(0.0) };
                    self.gradient_stops.push((offset, ink.premul(stop.color)));
                }
                let stops = std::mem::take(&mut self.gradient_stops);
                self.draw_boxes(cx, |b, cx| b.draw_gradient(cx, xf, rect, radii, tile, *pitch, fill, &stops, clip));
                self.gradient_stops = stops;
            }
            wt::DisplayItem::BoxShadow(s) => {
                if s.color.a == 0 && ink.matrix.is_none() {
                    return;
                }
                let color = ink.premul(s.color);
                let rect = placed(s.rect);
                self.draw_boxes(cx, |b, cx| b.draw_shadow(
                    cx,
                    xf, rect, s.radii,
                    s.offset, s.blur, s.spread,
                    color,
                    s.inset,
                    clip,
                ));
            }
            wt::DisplayItem::Border(b) => {
                let colors = b.colors.map(|color| ink.premul(color));
                let rect = placed(b.rect);
                let widths = if planned.on_grid { snap_widths(b.widths, xf.a * dpi) } else { b.widths };
                self.draw_boxes(cx, |draw, cx| draw.draw_border(
                    cx,
                    xf, rect, b.radii,
                    widths,
                    colors,
                    b.styles,
                    clip,
                ));
            }
            wt::DisplayItem::TextRun { font_id, .. } => {
                if let Some(run) = list.text_run_of(item) {
                    let font_id = list.font(*font_id).is_some().then_some(*font_id);
                    let grid = planned.on_grid.then_some(dpi);
                    self.draw_text_run(cx, res, xf, run.pos, run.max_width, run.text, run.font, font_id, run.color, run.decoration, grid, ink, clip);
                }
            }
            wt::DisplayItem::FillImage(f) => match f.picture {
                wt::PictureRef::Image(image) => {
                    if is_empty(f.rect) || is_empty(f.tile) {
                        return;
                    }
                    let Some(texture) = res.ensure_image_for_paint(cx, image) else {
                        self.missing_resources += 1;
                        return;
                    };
                    self.bind_texture(cx, texture, ink);
                    let src = wt::Size::new(texture.width as f32, texture.height as f32);
                    let ((rect, radii), tile) = (background(self, f.rect, f.radii), placed_tile(f.tile, f.pitch));
                    self.draw_image.draw_tiled(cx, xf, rect, radii, tile, f.pitch, src, ink.opacity, clip);
                }
                wt::PictureRef::Svg(svg) => {
                    let Some(source) = res.svg(svg) else {
                        self.missing_resources += 1;
                        return;
                    };
                    if is_empty(f.tile) { return; }
                    let ((rect, radii), tile) = (background(self, f.rect, f.radii), placed_tile(f.tile, f.pitch));
                    if f.pitch.width > 0.0 || f.pitch.height > 0.0 {
                        return self.draw_svg_tiles(cx, xf, svg, source, (rect, radii, tile, f.pitch), ink, clip);
                    }
                    self.draw_svg_direct(cx, xf, svg, source, tile, ink, clip, Some(RoundedClip { rect, radii }));
                }
            },
            wt::DisplayItem::DrawImage { rect, image } => match res.ensure_image_for_paint(cx, *image) {
                Some(texture) => self.draw_texture(cx, xf, placed(*rect), texture, ink, clip),
                None => self.missing_resources += 1,
            },
            wt::DisplayItem::EmbedSurface { surface_id, rect, clip_radii } => {
                if let Some((texture, child)) = res.surface_texture(*surface_id) {
                    // The slot and the child's raster can commit on different turns.
                    let tile = placed(wt::Rect { width: child.viewport.width, height: child.viewport.height, ..*rect });
                    let rect = placed(*rect);
                    if (tile.width < rect.width || tile.height < rect.height) && child.background.a == 255 {
                        self.draw_boxes(cx, |b, cx| b.draw_fill(cx, xf, rect, *clip_radii, ink.premul(child.background), clip));
                    }
                    self.bind_texture(cx, texture, ink);
                    let src = wt::Size::new(texture.width as f32, texture.height as f32);
                    self.draw_image.src_premul = 1.;
                    self.draw_image.draw_tiled(cx, xf, rect, *clip_radii, tile, wt::Size::ZERO, src, ink.opacity, clip);
                    self.draw_image.src_premul = 0.;
                }
            }
            wt::DisplayItem::DrawCanvas { rect, canvas } => match res.canvas_for_paint(cx, *canvas) {
                Some(texture) => {
                    self.draw_texture(cx, xf, placed(*rect), texture, ink, clip);
                    res.surface_drawn(wt::ExternalSurfaceId::Canvas(*canvas));
                }
                None => self.missing_resources += 1,
            },
            wt::DisplayItem::DrawVideo { rect, video } => match res.video_for_paint(cx, *video) {
                Some(frame) => {
                    self.draw_video_frame(cx, xf, placed(*rect), frame, ink, clip);
                    res.surface_drawn(wt::ExternalSurfaceId::Video(*video));
                }
                None => self.missing_resources += 1,
            },
            wt::DisplayItem::DrawSvg { rect, svg } => {
                let Some(source) = res.svg(*svg) else {
                    self.missing_resources += 1;
                    return;
                };
                self.draw_svg_direct(cx, xf, *svg, source, placed(*rect), ink, clip, None);
            }
            wt::DisplayItem::FormControl(c) => {
                let ink = ItemColors { opacity: if c.disabled { ink.opacity * 0.5 } else { ink.opacity }, ..ink };
                let look = crate::form_controls::ControlLook { face: c.face, accent: c.accent, ink: c.ink };
                self.draw_form_control(cx, res, xf, placed(c.rect), &c.kind, c.font_size, look, ink, clip);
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
        // A plane draws pictures through its homography: a document there is drawn as one.
        if source.tier == SvgRenderTier::RasterCached || self.plane.is_some() {
            let dpi = cx.current_dpi_factor();
            let scale = f64::from(xf.raster_scale()) * dpi;
            let pw = (f64::from(rect.width) * scale).round().clamp(1.0, MAX_TILE_SIDE) as u32;
            let ph = (f64::from(rect.height) * scale).round().clamp(1.0, MAX_TILE_SIDE) as u32;
            let budget = self.stats.texels_left.max(4096 * 4096);
            let Some((tex, px)) = self.svg_raster(cx.cx.cx, svg, source, (pw, ph), budget) else {
                return;
            };
            if background.is_none() && self.draw_plain_picture(cx, xf, rect, &tex, false, ink, clip) { return; }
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
                entry.draw_vars.set_uniform(cx.cx.cx, id!(view_size), &[0.0, 0.0]);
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
        if self.draw_plain_picture(cx, xf, rect, &texture.texture, texture.flip_y, ink, clip) { return; }
        self.bind_texture(cx, texture, ink);
        self.draw_picture(cx, xf, rect, wt::Size::new(texture.width as f32, texture.height as f32), ink.opacity, clip);
        self.draw_image.flip_y = 0.0;
    }

    /// The bound texture, of `src` texels, stretched over `rect`.
    fn draw_picture(&mut self, cx: &mut Cx2d, xf: Affine, rect: wt::Rect, src: wt::Size, opacity: f32, clip: Option<RoundedClip>) {
        if self.draw_image.nearest > 0.5 {
            // Nearest texels are picked by their number, as a tile's are.
            self.draw_image.draw_tiled(cx, xf, rect, wt::BorderRadii::ZERO, rect, wt::Size::ZERO, src, opacity, clip);
        } else {
            self.draw_image.draw_texture(cx, xf, rect, opacity, clip);
        }
    }

    /// Only a still-installed recording can prove that a picture has no visible draws.
    pub(crate) fn offscreen(&self, cx: &Cx, id: wt::ExternalSurfaceId) -> bool {
        self.recording_root.is_some_and(|r| !cx.draw_lists.is_id_freed(r.list)
            && cx.draw_lists[r.list].recording_gen == r.generation && self.layers.surface_calls(id).is_none())
    }

    /// Rebind every occurrence of one picture, wherever the planner placed it. A
    /// dirty producer will dirty its live readers and parent up to the window pass.
    pub(crate) fn refresh_surface(&mut self, cx: &mut Cx, res: &mut WebResourceStore, id: wt::ExternalSurfaceId) -> bool {
        let Some(RecordingRoot { list, generation, pictures, .. }) = self.recording_root else { return false };
        if cx.draw_lists.is_id_freed(list) || cx.draw_lists[list].recording_gen != generation { return false; }
        if cx.new_draw_event.draw_list_will_redraw(cx, list) {
            self.refresh_stats.pending += 1;
            return true;
        }
        if pictures != res.picture_gen { return false; }
        let Some(root) = cx.draw_lists[list].draw_pass_id else { return false };
        let Some(calls) = self.layers.surface_calls(id) else {
            self.refresh_stats.offscreen += 1;
            return true;
        };
        let Some(picture) = Picture::get(res, id) else { return false };
        // Validate the entire group before touching any binding. A missing resource
        // in a visible draw must get its first recording when a picture arrives.
        if !calls.iter().all(|call| call.is_some_and(|c| c.format == picture.format && c.draw.valid(cx, self, root, true))) {
            return false;
        }
        for call in calls.iter().flatten() { call.rebind(cx, &picture); }
        self.refresh_stats.rebound += 1;
        self.refresh_stats.draws_updated += calls.len() as u64;
        res.surface_drawn(id);
        true
    }

    fn video(&mut self, cx: &mut Cx2d) -> &mut DrawWebNv12 {
        let plane = self.plane;
        self.draw_video.get_or_insert_with(|| {
            let mut draw = Box::new(cx.with_vm(DrawWebNv12::script_new_with_default));
            plane_vars(cx, &mut draw.draw_vars, plane);
            draw
        })
    }

    fn bind_video(&mut self, cx: &mut Cx2d, frame: &WebVideoFrame) {
        let video = self.video(cx);
        match &frame.textures {
            WebVideoTextures::Rgba { .. } | WebVideoTextures::Deferred { .. } => unreachable!(),
            WebVideoTextures::TightNv12 { tex } => {
                video.set_nv12(tex, frame.width, frame.height, frame.color);
            }
            WebVideoTextures::BiplanarGpu { y, uv, full_chroma } => {
                video.set_planes(y, uv, frame.width, frame.height, frame.color, *full_chroma);
            }
            WebVideoTextures::ExternalGpu { tex } => {
                video.set_external(tex, frame.width, frame.height, frame.color);
            }
        }
    }

    fn draw_video_frame(&mut self, cx: &mut Cx2d, xf: Affine, rect: wt::Rect, frame: &WebVideoFrame, ink: ItemColors<'_>, clip: Option<RoundedClip>) {
        let (xf, rect) = oriented_placement(frame.orientation, xf, rect);
        if let WebVideoTextures::Rgba { tex } = &frame.textures {
            if self.draw_plain_picture(cx, xf, rect, tex, false, ink, clip) { return; }
            self.draw_image.draw_vars.set_texture(0, tex);
            self.begin(cx, DrawKind::Image);
            self.draw_image.set_filter(ink.matrix);
            self.draw_picture(cx, xf, rect, wt::Size::new(frame.width as f32, frame.height as f32), ink.opacity, clip);
        } else {
            self.bind_video(cx, frame);
            let dpi = cx.current_dpi_factor() as f32;
            if self.light_item && ink.matrix.is_none() && ink.opacity == 1. {
                if let Some(rect) = on_pixels(xf, dpi, rect).filter(|&rect| clip_misses(clip, dpi, rect)) {
                    if self.draw_video.as_ref().is_some_and(|video| self.draw_video_plain.take(video)) {
                        self.begin(cx, DrawKind::VideoPlain);
                        self.draw_video_plain.draw_abs(cx, to_makepad_rect(rect));
                        return;
                    }
                }
            }
            self.begin(cx, DrawKind::Video);
            let video = self.video(cx);
            video.set_filter(ink.matrix);
            video.draw_video(cx, xf, rect, ink.opacity, clip);
        }
    }

    fn bind_texture(&mut self, cx: &mut Cx2d, texture: &WebTexture, ink: ItemColors<'_>) {
        self.draw_image.draw_vars.set_texture(0, &texture.texture);
        self.begin(cx, DrawKind::Image);
        self.draw_image.flip_y = if texture.flip_y { 1.0 } else { 0.0 };
        self.draw_image.set_filter(ink.matrix);
    }

    /// One run of glyphs, masked by `clip`, in `font`: font `font_id` of the painted list when
    /// there is an id. Rotated, skewed, mirrored, filtered, extremely scaled or 3D runs always draw
    /// as GPU vector (slug) outlines; an axis-aligned run follows the fonts' `GlyphRendering`
    /// policy, so a hybrid policy can put it on the glyph atlas. On a GPU that prefers SDF text
    /// every run does.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn text_at(&mut self, cx: &mut Cx2d, res: &WebResourceStore, xf: Affine, at: wt::Point, font: &wt::FontSpec,
        font_id: Option<wt::FontTableId>, color: wt::Color, ink: ItemColors<'_>, text: &str, control_clip: Option<wt::Rect>,
        clip: Option<RoundedClip>) {
        let scale = xf.raster_scale();
        let anchor = xf.map_point(at);
        let axes = xf.normalized_axes(scale);
        let plain = self.light_item && axes == vec4(1., 0., 0., 1.) && ink.matrix.is_none() && ink.opacity == 1.
            && control_clip.is_none() && clip.is_none();
        let kind = if plain { DrawKind::TextPlain } else { DrawKind::Text };
        self.begin(cx, kind);
        // Beyond the raster scale's clamp an atlas glyph would be resampled.
        let axis_aligned_unskewed = (xf.b == 0.0 && xf.c == 0.0)
            && xf.a >= 0.1 && xf.a <= 8.0 && xf.d > 0.0
            && (xf.a - xf.d).abs() < 1e-4 && ink.matrix.is_none() && self.plane.is_none();
        let draw_text = if plain { &mut self.draw_text_plain.draw_super } else { &mut self.draw_text };
        draw_text.force_slug = !axis_aligned_unskewed && !cx.prefers_sdf_text();
        draw_text.xf_abcd = axes;
        draw_text.xf_anchor = vec2(anchor.x, anchor.y);
        draw_text.run_clip = control_clip.map_or(vec4(0.0, 0.0, -1.0, -1.0), |r|
            vec4((r.x - at.x) * scale, (r.y - at.y) * scale, (r.right() - at.x) * scale, (r.bottom() - at.y) * scale));
        (draw_text.clip_rect, draw_text.clip_radii) = relative_clip(clip, draw_text.xf_anchor);
        // DrawText owns the style it uses for layout. Lend it the slot for this draw.
        let style = self.text_styles.resolve_text_style(font, font_id, || resolve_run_style(&mut self.fonts, cx, font, res));
        std::mem::swap(style, &mut draw_text.text_style);
        draw_text.font_scale = scale;
        draw_text.color = ink.straight(color);
        draw_text.set_filter(ink.matrix);
        draw_text.bitmap_opacity = ink.opacity;
        let start = draw_text.many_instances.as_ref().map(|batch| batch.instances.len());
        draw_text.draw_abs(cx, dvec2(anchor.x as f64, anchor.y as f64), text);
        std::mem::swap(style, &mut draw_text.text_style);
        // Upright, unclipped glyphs can use their own origins without a run offset.
        if control_clip.is_some() || clip.is_some() || draw_text.xf_abcd != vec4(1., 0., 0., 1.) {
            let origin = draw_text.xf_anchor;
            if let (Some((slots, _)), Some(batch), Some(start)) = (self.text_ink, &mut draw_text.many_instances, start) {
                slots.set_run_offsets(&mut batch.instances[start..], origin);
            }
        }
        if self.lanes.len() > 1 {
            // A turned or skewed vector glyph grows past its quad by more than the margin.
            let batch = draw_text.many_instances.as_ref().filter(|_| xf.b == 0.0 && xf.c == 0.0);
            let ink = match (batch, start, self.text_ink) {
                (Some(batch), Some(start), Some((slots, _))) => batch.instances.as_slice().get(start..)
                    .map_or(Some(UNKNOWN), |glyphs| slots.ink(glyphs, draw_text.xf_abcd, draw_text.xf_anchor)),
                _ => Some(UNKNOWN),
            };
            self.cover(cx, kind, ink);
        }
    }

    /// The family of `font`'s cached style this frame, and its ascent when `ascent` asks: one
    /// style lookup for every measurement of a run. A font of no size measures nothing.
    fn run_metrics(&mut self, cx: &mut Cx2d, font: &wt::FontSpec, font_id: Option<wt::FontTableId>, res: &WebResourceStore, ascent: bool)
        -> (Option<FontFamilyId>, f32) {
        if !font.size_px.is_finite() || font.size_px <= 0.0 {
            return (None, 0.0);
        }
        let fonts = &mut self.fonts;
        let entry = self.text_styles.resolve_entry(font, font_id, || resolve_run_style(fonts, cx, font, res));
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
        font_id: Option<wt::FontTableId>,
        color: wt::Color,
        decoration: wt::TextDecoration,
        // The device pixels per layout pixel of the grid that its lines keep to, if any.
        grid: Option<f32>,
        ink: ItemColors<'_>,
        clip: Option<RoundedClip>,
    ) {
        if text.is_empty() { return; }
        let line_on_grid = |line: wt::Rect| match grid {
            Some(dpi) if matches!(decoration.style, wt::DecorationStyle::Solid | wt::DecorationStyle::Double) =>
                snap_line(xf, dpi, line),
            _ => line,
        };
        let zero_size = !font.size_px.is_finite() || font.size_px <= 0.0;
        let deco_only = color.a == 0 && text == " " && max_width.is_finite() && max_width > 0.0;
        let painted = !zero_size && !deco_only && (color.a > 0 || ink.matrix.is_some());
        let letter = if font.letter_spacing.is_finite() { font.letter_spacing } else { 0.0 };
        let word = if font.word_spacing.is_finite() { font.word_spacing } else { 0.0 };
        // The units of a spaced run are measured once: its decorations and glyphs take the same widths.
        let mut widths = std::mem::take(&mut self.run_widths);
        widths.clear();
        let has_deco = decoration.underline || decoration.overline || decoration.line_through;
        let deco_metrics = if has_deco {
            let auto = (font.size_px.max(0.0) / 16.0).max(1.0);
            let thickness = decoration.thickness.unwrap_or(auto);
            let line_color = ink.premul(if decoration.color.a > 0 { decoration.color } else { color });
            if thickness > 0.0 && thickness.is_finite() && line_color.w > 0.0 {
                let (family, ascent) = self.run_metrics(cx, font, font_id, res, true);
                let width = if deco_only {
                    max_width
                } else {
                    let fonts = &mut self.fonts;
                    width_with_spacing(font, text, |unit| {
                        let width = fonts.width_pre_resolved(cx, family, font, unit, Some(res));
                        widths.push(width);
                        width
                    })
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
                let over = decoration.overline.then(|| line_on_grid(wt::Rect::new(at.x, at.y, width, thickness)));
                let top = at.y + ascent + decoration.underline_offset.unwrap_or(auto);
                let under = decoration.underline.then(|| line_on_grid(wt::Rect::new(at.x, top, width, thickness)));
                self.draw_boxes(cx, |b, cx| {
                    if let Some(line) = over {
                        b.draw_decoration(cx, xf, line, decoration.style, true, line_color, clip);
                    }
                    if let Some(line) = under {
                        b.draw_decoration(cx, xf, line, decoration.style, false, line_color, clip);
                    }
                });
            }
        }
        // The text style has no spacing of its own, so letter-spaced runs draw cluster by cluster
        // and word-spaced runs split only at space separators to preserve intra-word kerning.
        if painted {
            let at = match grid {
                Some(dpi) => snap_baseline(xf, dpi, at, self.run_metrics(cx, font, font_id, res, true).1),
                None => at,
            };
            if letter != 0.0 {
                let (family, _) = self.run_metrics(cx, font, font_id, res, false);
                let mut x = at.x;
                for (i, cluster) in wt::spacing_clusters(text).enumerate() {
                    self.text_at(cx, res, xf, wt::Point::new(x, at.y), font, font_id, color, ink, cluster, None, clip);
                    let width = match widths.get(i) {
                        Some(&width) => width,
                        None => self.fonts.width_pre_resolved(cx, family, font, cluster, Some(res)),
                    };
                    x += width + font.cluster_spacing(cluster);
                }
            } else if word != 0.0 {
                let (family, _) = self.run_metrics(cx, font, font_id, res, false);
                let mut x = at.x;
                for (i, (seg, is_space)) in word_spacing_segments(text).enumerate() {
                    self.text_at(cx, res, xf, wt::Point::new(x, at.y), font, font_id, color, ink, seg, None, clip);
                    let width = match widths.get(i) {
                        Some(&width) => width,
                        None => self.fonts.width_pre_resolved(cx, family, font, seg, Some(res)),
                    };
                    x += width + if is_space { word } else { 0.0 };
                }
            } else {
                self.text_at(cx, res, xf, at, font, font_id, color, ink, text, None, clip);
            }
        }
        self.run_widths = widths;
        // Line-through paints over the glyphs.
        if let Some((width, ascent, _, thickness, line_color)) = deco_metrics {
            if decoration.line_through {
                let line = line_on_grid(wt::Rect::new(at.x, at.y + ascent * 0.68 - thickness * 0.5, width, thickness));
                self.draw_boxes(cx, |b, cx| b.draw_decoration(cx, xf, line, decoration.style, false, line_color, clip));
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
        let mut store = WebResourceStore::new();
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
        painter.paint(&mut drawing, dvec2(0., 0.), &list, &mut store);
        drawing.end_pass_sized_turtle();
        draws.end(&mut drawing);
        drawing.end_pass(&pass);
        assert_eq!(painter.last_times, [0, 0], "an unprofiled paint replaces the previous sample");
    });
}
