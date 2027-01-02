#![forbid(unsafe_code)]
//! Offscreen layers for the display-list painter.
//!
//! A layer is a pass of its own. Its content is drawn in the layer's coordinates, where the
//! layer's top-left device pixel is the first texel of an 8-bit target, so compositing it is one
//! texel per device pixel. Its filter chain runs as half-float passes over that (`draw_web_fx`),
//! and one quad draws the result into the pass the layer sits in.
//!
//! A pass samples only passes opened inside it, so a layer opens its filter passes first, the
//! last one outermost, and its content innermost. Closing runs the other way: each pass draws
//! its quad once the one it reads is closed.
//!
//! A layer's content is cut into segments where something reads what is drawn so far. A backdrop
//! filter's segment is a new target that starts from the filtered copy of the one before. A
//! blended group's segment is a second pass into the same texture, which keeps its picture
//! (`DrawPassClearColor::InitWith` loads it): between the two only the part under the group is
//! copied aside for the blend to read, so a blended element costs its own size, not its owner's.

use crate::affine::{Affine, ColorMatrix};
use crate::draw_web_box::RoundedClip;
use crate::draw_web_calls::clip_vectors;
use crate::draw_web_fx::{fx_passes, FxChain};
use crate::image_store::WebResourceStore;
use crate::paint_plan::{chain_unit, expand, intersect, reach, snapped_px, snapped_start, BackdropPlan, DrawItem, FxStage, LayerKind, LayerSpec, MaskShape, ShapeMask};
use crate::painter::DisplayListPainter;
use crate::svg_reference::{Coverage, SvgCoverage};
use crate::wt;
use makepad_widgets::makepad_draw::render_target::{RenderTarget, RenderTargetFormat};
use makepad_widgets::*;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

script_mod! {
    use mod.prelude.widgets_internal.*

    // Draws a layer's texture over its rectangle: one texel per device pixel, or a coarser
    // texture resampled as the software reference resamples its coarse blur.
    mod.draw.DrawWebLayer = set_type_default() do #(DrawWebLayer::script_shader(vm)){
        ..mod.draw.DrawQuad
        image: texture_2d(float)
        // A shape clip's mask, or under a backdrop the layer as it was before it.
        aux: texture_2d(float)
        opacity: 1.0
        clip_rect: vec4(0.0, 0.0, 0.0, 0.0)
        clip_radii: vec4(0.0, 0.0, 0.0, 0.0)
        rrect: mod.draw.DrawWebBox.rrect
        plane_x: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        plane_y: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        plane_w: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        plane_on: uniform(float(0.0))
        plane_px: varying(vec3f)
        plane_point: mod.draw.DrawWebBox.plane_point
        place_world: mod.draw.DrawWebBox.place_world
        outside_clip: mod.draw.DrawWebBox.outside_clip
        // In a 3D plane the quad is projected whole; the pass's clip is tested per pixel.
        vertex: fn() {
            if self.plane_on > 0.5 {
                self.pos = self.geom.pos
                self.vertex_pos = self.place_world(self.geom.pos * self.rect_size + self.rect_pos, self.draw_depth + self.draw_call.zbias)
            } else {
                self.vertex_pos = self.clip_and_transform_vertex(self.rect_pos, self.rect_size)
            }
        }
        // The matrix takes straight sRGB and gives it back premultiplied, clamped.
        filter_color: fn(c: vec4) -> vec4 {
            if self.filter_enabled < 0.5 { return c }
            var s = vec4(0.0, 0.0, 0.0, c.w)
            if c.w > 0.0 { s = vec4(c.xyz / c.w, c.w) }
            let product = vec4(dot(self.filter_r, s), dot(self.filter_g, s), dot(self.filter_b, s), dot(self.filter_a, s))
            let q = clamp(product + self.filter_bias, vec4(0.0), vec4(1.0))
            return vec4(q.xyz * q.w, q.w)
        }
        // The texel at whole coordinates `i`; transparent outside the texture.
        texel: fn(i: vec2) -> vec4 {
            let size = self.image.size()
            if i.x < 0.0 || i.y < 0.0 || i.x >= size.x || i.y >= size.y { return vec4(0.0) }
            return self.image.sample_lod((i + vec2(0.5, 0.5)) / size, 0.0)
        }
        // Bilinear at `p` in texels, where texel centres are at halves.
        bilinear: fn(p: vec2) -> vec4 {
            let q = p - vec2(0.5, 0.5)
            let i = floor(q)
            let f = q - i
            let top = mix(self.texel(i), self.texel(i + vec2(1.0, 0.0)), f.x)
            let bottom = mix(self.texel(i + vec2(0.0, 1.0)), self.texel(i + vec2(1.0, 1.0)), f.x)
            return mix(top, bottom, f.y)
        }
        // The part of the pixel at `world` that the box in its own coordinates covers.
        box_cover: fn(world: vec2) -> float {
            let local = self.inv_abcd.xy * world.x + self.inv_abcd.zw * world.y + self.inv_txty
            let half = self.box_rect.zw * 0.5
            let d = self.rrect(local - self.box_rect.xy - half, half, self.box_radii)
            return clamp(0.5 - d * self.box_scale, 0.0, 1.0)
        }
        pixel: fn() {
            let world = self.pos * self.rect_size + self.rect_pos
            if self.plane_on > 0.5 && self.outside_clip(world) { discard() }
            let dpi = max(self.draw_pass.dpi_factor, 0.0001)
            var cover = self.opacity
            if self.clip_rect.z > 0.0 {
                let half = self.clip_rect.zw * 0.5
                let d = self.rrect(world - self.clip_rect.xy - half, half, self.clip_radii)
                cover = cover * clamp(0.5 - d * dpi, 0.0, 1.0)
            }
            if self.aux_mode > 1.5 && self.aux_mode < 2.5 {
                // A backdrop: inside its box the filtered picture replaces the layer so far.
                let below = self.aux.sample_lod(self.pos, 0.0)
                if world.x < self.target.x || world.y < self.target.y || world.x >= self.target.z || world.y >= self.target.w {
                    return below
                }
                let filtered = self.filter_color(self.bilinear((world - self.fx_rect.xy) / self.fx_rect.zw * self.image.size()))
                var cov = 0.0
                if self.box_scale <= 0.0 {
                    // An upright box without radii covers the part of the pixel inside it.
                    let h = vec2(0.5, 0.5) / dpi
                    let lo = max(world - h, self.box_rect.xy)
                    let hi = min(world + h, self.box_rect.xy + self.box_rect.zw)
                    let o = clamp((hi - lo) * dpi, vec2(0.0, 0.0), vec2(1.0, 1.0))
                    cov = o.x * o.y
                } else {
                    cov = self.box_cover(world)
                }
                let f = filtered * (cov * cover)
                return f + below * (1.0 - f.w)
            }
            let c = self.filter_color(self.bilinear(self.pos * self.image.size()))
            if self.aux_mode > 5.5 {
                cover = cover * self.box_cover(world)
            } else if self.aux_mode > 4.5 {
                // An SVG reference stores its coverage.
                cover = cover * self.aux.sample_lod(self.pos, 0.0).x
            } else if self.aux_mode > 2.5 {
                let mask = self.aux.sample_lod(self.pos, 0.0)
                if self.aux_mode > 3.5 {
                    cover = cover * clamp(dot(mask.xyz, vec3(0.2125, 0.7154, 0.0721)), 0.0, 1.0)
                } else { cover = cover * mask.w }
            } else if self.aux_mode > 0.5 {
                // A shape mask stores the count of sixteen covered samples in one byte.
                cover = cover * self.aux.sample_lod(self.pos, 0.0).x * 15.9375
            }
            return c * cover
        }
    }

    // A layer with a texel on every device pixel under it, composited as it is.
    mod.draw.DrawWebLayerPlain = set_type_default() do #(DrawWebLayerPlain::script_shader(vm)){
        ..mod.draw.DrawQuad
        image: texture_2d(float)
        pixel: fn() { return self.image.sample_lod(self.pos, 0.0) }
    }

    // One that hides all behind it.
    mod.draw.DrawWebLayerOpaque = set_type_default() do #(DrawWebLayerOpaque::script_shader(vm)){
        ..mod.draw.DrawWebLayerPlain
        alpha_blend: false
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebLayer {
    #[deref] pub draw_super: DrawQuad,
    #[live(1.0)] pub opacity: f32,
    /// A rounded clip in the coordinates of the pass drawn into; none when its width is 0.
    #[live] pub clip_rect: Vec4f,
    #[live] pub clip_radii: Vec4f,
    #[live] pub filter_enabled: f32,
    #[live] pub filter_r: Vec4f,
    #[live] pub filter_g: Vec4f,
    #[live] pub filter_b: Vec4f,
    #[live] pub filter_a: Vec4f,
    #[live] pub filter_bias: Vec4f,
    /// 0 skips aux, 1 reads a shape mask, 2 merges a backdrop, 3 and 4 read alpha and luminance,
    /// 5 reads the coverage of an SVG reference, and [`AUX_BOX`] cuts to the box without a texture.
    #[live] pub aux_mode: f32,
    /// A backdrop's filtered picture in the layer (x, y, width, height).
    #[live] pub fx_rect: Vec4f,
    /// The pixels a backdrop may change (left, top, right, bottom).
    #[live] pub target: Vec4f,
    /// The box of a backdrop or of a turned clip: in the pass drawn into when `box_scale` is 0, else in its own coordinates, which
    /// `inv_abcd` and `inv_txty` map a position in that pass to, `box_scale` device pixels per unit.
    #[live] pub box_rect: Vec4f,
    #[live] pub box_radii: Vec4f,
    #[live] pub box_scale: f32,
    #[live] pub inv_abcd: Vec4f,
    #[live] pub inv_txty: Vec2f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebLayerPlain {
    #[deref] pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebLayerOpaque {
    #[deref] pub draw_super: DrawWebLayerPlain,
}

const AUX_BOX: f32 = 6.0;

impl DrawWebLayer {
    /// Sets the box that `xf` maps into the pass drawn into. `xf` has an inverse.
    fn set_box(&mut self, xf: Affine, clip: RoundedClip, dpi: f64) {
        let det = xf.a * xf.d - xf.b * xf.c;
        (self.box_rect, self.box_radii) = clip_vectors(Some(clip));
        self.box_scale = det.abs().sqrt() * dpi as f32;
        self.inv_abcd = vec4(xf.d, -xf.b, -xf.c, xf.a) / det;
        self.inv_txty = vec2(-(self.inv_abcd.x * xf.tx + self.inv_abcd.z * xf.ty), -(self.inv_abcd.y * xf.tx + self.inv_abcd.w * xf.ty));
    }

    fn draw_layer(&mut self, cx: &mut Cx2d, texture: &Texture, aux: Option<&Texture>, rect: Rect, opacity: f32,
        matrix: Option<&ColorMatrix>, clip: Option<RoundedClip>) {
        self.opacity = opacity;
        self.filter_enabled = if matrix.is_some() { 1.0 } else { 0.0 };
        if let Some(matrix) = matrix {
            [self.filter_r, self.filter_g, self.filter_b, self.filter_a, self.filter_bias] = matrix.shader_rows();
        }
        (self.clip_rect, self.clip_radii) = clip_vectors(clip);
        if aux.is_none() && self.aux_mode != AUX_BOX { self.aux_mode = 0.0; }
        self.draw_vars.set_texture(0, texture);
        self.draw_vars.set_texture(1, aux.unwrap_or(texture));
        self.new_draw_call(cx);
        self.draw_abs(cx, rect);
        if aux.is_none() { self.aux_mode = 0.0; }
    }
}

fn shift(r: wt::Rect, by: wt::Point) -> wt::Rect {
    wt::Rect { x: r.x + by.x, y: r.y + by.y, ..r }
}

/// A clip shape's coverage over the `px` device pixels whose first is `first` in the viewport's
/// device pixels: a byte per pixel, the count of its sixteen samples inside the shape.
fn shape_mask(shape: &wt::ClipShape, xf: Affine, first: (i32, i32), px: (u32, u32), dpi: f32) -> Vec<u8> {
    let m = [xf.a, xf.b, xf.c, xf.d, xf.tx, xf.ty].map(|v| v * dpi);
    let view = [first.0, first.1, first.0.saturating_add(px.0 as i32), first.1.saturating_add(px.1 as i32)];
    let coverage = match shape {
        wt::ClipShape::Ellipse { center, radii } => wt::ellipse_mask(view, m, *center, *radii),
        wt::ClipShape::Polygon { points, even_odd } => {
            let mut device: Vec<_> = points.iter().map(|p| wt::Point::new(m[0] * p.x + m[2] * p.y + m[4], m[1] * p.x + m[3] * p.y + m[5])).collect();
            if xf.is_axis_aligned() && device.len() >= 3 {
                let rectilinear = device.iter().enumerate().all(|(i, &a)| {
                    let b = device[(i + 1) % device.len()];
                    (a.x - b.x).abs() <= 1e-3 || (a.y - b.y).abs() <= 1e-3
                });
                if rectilinear {
                    for v in &mut device {
                        *v = wt::Point::new(v.x.round(), v.y.round());
                    }
                }
            }
            wt::polygon_mask(view, &device, *even_odd)
        }
    };
    let [l, t, r, b] = coverage.bounds;
    let mut out = vec![0u8; px.0 as usize * px.1 as usize];
    if r <= l || b <= t { return out; }
    let width = (r - l) as usize;
    for y in t..b {
        let src = (y - t) as usize * width;
        let dst = (y - first.1) as usize * px.0 as usize + (l - first.0) as usize;
        out[dst..dst + width].copy_from_slice(&coverage.samples[src..src + width]);
    }
    out
}

#[path = "retained_layer.rs"]
mod retained;
pub(crate) use retained::{SceneInk, SharedList, Subtree};
use retained::{Retention, Reuse};

struct Slot {
    retained: bool,
    /// Dropping an effect returns its slots without a second index of cache keys.
    effect: std::rc::Weak<retained::EffectPasses>,
    target: RenderTarget,
    /// The paint that last took it.
    used: u64,
    /// Another slot's texture that this slot's pass draws into, keeping what is there. The slot
    /// then has no texture of its own.
    shared: Option<Texture>,
}

impl Slot {
    fn bytes(&self) -> u64 {
        let (w, h) = self.target.size();
        let stride = if self.target.format() == RenderTargetFormat::Rgba16f { 8 } else { 4 };
        u64::from(w) * u64::from(h) * stride
    }

    fn held(&self) -> bool {
        self.retained || self.effect.strong_count() != 0
    }

    /// Permit one intervening paint to use a different scratch size.
    fn expired(&self, paint: u64) -> bool {
        paint - self.used > 2
    }

    /// Dropping the recording also drops its references to source textures.
    fn discard_recording(&mut self, cx: &mut Cx) {
        self.retained = false;
        let items = &mut cx.draw_lists[self.target.list.id()].draw_items;
        items.clear();
        items.finish_recording();
    }

    /// Gives its texture back, and lets go of one it shared: the pass names its attachment too.
    fn release(&mut self, cx: &mut Cx) {
        self.retained = false;
        let shared = self.shared.take().is_some();
        if shared || self.target.size() != (0, 0) {
            self.target.release(cx);
            self.discard_recording(cx);
        }
    }
}

struct RasterMask {
    shape: wt::ClipShape,
    transform: Affine,
    first: (i32, i32),
    px: (u32, u32),
    dpi: f32,
    texture: Texture,
    used: u64,
}

/// Color targets owned by this pool, at their logical pixel sizes. A pass
/// sharing another slot's texture adds no allocation. Driver padding, masks,
/// and resources such as images and video textures are outside this count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayerMemoryStats {
    pub active_slots: usize,
    pub active_bytes: u64,
    pub cached_idle_slots: usize,
    pub cached_idle_bytes: u64,
    pub scratch_idle_slots: usize,
    pub scratch_idle_bytes: u64,
}

/// The targets layers draw into, kept from paint to paint. A static page is not painted again,
/// so the textures are kept ones: they hold their picture until a paint replaces it.
#[derive(Default)]
pub struct LayerPool {
    slots: Vec<Slot>,
    retention: Retention,
    paint: u64,
    /// The gesture ended with one more draw pending.
    release_spares: bool,
    /// Shape masks by what they were rasterized from, with the paint that last drew each.
    masks: HashMap<u64, RasterMask>,
    references: SvgCoverage,
    /// The repeated SVG tiles rendered into the pass being drawn, by document and pixel size.
    /// A target is sampled only by the pass it was opened in, so every change of pass clears it.
    pub(crate) tiles: HashMap<(wt::SvgHandle, (u32, u32)), (Texture, (u32, u32))>,
}

impl LayerPool {
    pub(crate) fn memory_stats(&self) -> LayerMemoryStats {
        let mut stats = LayerMemoryStats::default();
        for slot in &self.slots {
            let bytes = slot.bytes();
            if bytes == 0 { continue; }
            if slot.used == self.paint {
                stats.active_slots += 1;
                stats.active_bytes += bytes;
            } else if slot.held() {
                stats.cached_idle_slots += 1;
                stats.cached_idle_bytes += bytes;
            } else {
                stats.scratch_idle_slots += 1;
                stats.scratch_idle_bytes += bytes;
            }
        }
        stats
    }

    /// Gives back the kept layer textures when the owning surface stops painting.
    pub fn release_all(&mut self, cx: &mut Cx) {
        self.release_spares = false;
        self.retention = Retention::default();
        for slot in &mut self.slots { slot.release(cx); }
        self.masks.clear();
        self.references.clear();
        self.tiles.clear();
    }

    /// While scrolling, a spare target can serve the next change of size.
    /// Once the last draw has had that chance, keep only live and cached ink.
    pub(crate) fn scroll_gesture(&mut self, cx: &mut Cx, active: bool, pending: bool) {
        self.release_spares = !active && pending;
        if !active && !pending {
            for slot in &mut self.slots {
                if slot.used != self.paint && !slot.held() { slot.release(cx); }
            }
        }
    }

    /// Start a paint. Retire expired targets newly released from the cache.
    pub(crate) fn next_frame(&mut self, cx: &mut Cx2d, shared: Option<&SharedList>, env: crate::PlanEnv) {
        self.paint += 1;
        self.invalidate_requested(cx, shared, env);
        self.tiles.clear();
        let paint = self.paint;
        for slot in &mut self.slots {
            if !slot.held() && slot.expired(paint) { slot.release(cx); }
        }
        while self.slots.last().is_some_and(|s| !s.held() && s.target.size() == (0, 0) && s.expired(paint)) {
            self.slots.pop();
        }
        self.masks.retain(|_, mask| paint - mask.used <= 2);
        self.references.next_frame();
    }

    /// The mask texture of a shape clip over a layer: rasterized when the shape, its device
    /// position or the layer's pixels change, and kept while paints use it.
    fn mask(&mut self, cx: &mut Cx, shape: &wt::ClipShape, xf: Affine, first: (i32, i32), px: (u32, u32), dpi: f32) -> Texture {
        let mut key = DefaultHasher::new();
        (first, px, dpi.to_bits(), [xf.a, xf.b, xf.c, xf.d, xf.tx, xf.ty].map(f32::to_bits)).hash(&mut key);
        match shape {
            wt::ClipShape::Ellipse { center, radii } => [center.x, center.y, radii.width, radii.height].map(f32::to_bits).hash(&mut key),
            wt::ClipShape::Polygon { points, even_odd } => {
                even_odd.hash(&mut key);
                for p in points { (p.x.to_bits(), p.y.to_bits()).hash(&mut key); }
            }
        }
        let key = key.finish();
        if let Some(entry) = self.masks.get_mut(&key) {
            if entry.transform == xf && entry.first == first && entry.px == px && entry.dpi == dpi && entry.shape == *shape {
                entry.used = self.paint;
                return entry.texture.clone();
            }
        }
        let format = TextureFormat::VecRu8 { width: px.0 as usize, height: px.1 as usize,
            data: Some(shape_mask(shape, xf, first, px, dpi)), unpack_row_length: None, updated: TextureUpdated::Full };
        let texture = Texture::new_with_format(cx, format);
        self.masks.insert(key, RasterMask { shape: shape.clone(), transform: xf, first, px, dpi,
            texture: texture.clone(), used: self.paint });
        texture
    }

    /// Reuse an exact match, an empty slot, or a target idle for two paints.
    fn take(&mut self, cx: &mut Cx, size: (u32, u32), format: RenderTargetFormat) -> usize {
        let paint = self.paint;
        let index = self.slots.iter().position(|s| !s.held() && s.used != paint && s.target.size() == size && s.target.format() == format)
            .or_else(|| self.slots.iter().position(|s| !s.held() && s.used != paint && s.target.size() == (0, 0)))
            .or_else(|| self.slots.iter().position(|s| !s.held() && s.expired(paint)))
            .unwrap_or_else(|| {
                self.slots.push(Slot { retained: false, effect: Default::default(), target: RenderTarget::new(cx, "web layer"), used: 0, shared: None });
                self.slots.len() - 1
            });
        let slot = &mut self.slots[index];
        (slot.used, slot.shared) = (paint, None);
        slot.target.ensure_kept(cx, size, format);
        self.note_target(index);
        index
    }

    /// A slot whose pass draws into the texture of slot `of`: an empty slot, or a new one.
    fn take_shared(&mut self, cx: &mut Cx, of: usize) -> usize {
        let paint = self.paint;
        let texture = self.slots[of].target.texture.clone();
        let index = self.slots.iter().position(|s| !s.held() && s.used != paint && s.target.size() == (0, 0)).unwrap_or_else(|| {
            self.slots.push(Slot { retained: false, effect: Default::default(), target: RenderTarget::new(cx, "web layer"), used: 0, shared: None });
            self.slots.len() - 1
        });
        (self.slots[index].used, self.slots[index].shared) = (paint, Some(texture));
        self.note_target(index);
        index
    }
}

/// The cropped copy of an enclosing layer handed to the next child layer that opens.
pub(crate) struct ParentCrop {
    pub(crate) texture: Texture,
    /// Where the copy sits in the parent layer's pass coordinates.
    pub(crate) rect: Rect,
    /// Where the copy sits in viewport coordinates.
    pub(crate) viewport_rect: Rect,
    /// The render pass that draws the copy, registered as a producer via `cx.read_pass_id`.
    pub(crate) pass_id: DrawPassId,
}

/// A layer being drawn.
pub(crate) struct OpenLayer {
    reuse: Reuse,
    /// The origin of the pass the layer sits in.
    origin: wt::Point,
    /// The layer in that pass.
    rect: Rect,
    px: (u32, u32),
    /// The layer's content: a target per backdrop, each holding the layer up to that backdrop,
    /// filtered inside its box, and what is drawn until the next.
    segments: Vec<usize>,
    mask_content: Option<Texture>,
    /// For a blended group: the copy of its owner under it, and where that copy is in the owner.
    blend_backdrop: Option<(Texture, Rect)>,
    /// The cropped copy of the enclosing `PushBackdropHost` surface, inherited by nested layers.
    pub(crate) host_backdrop: Option<(Texture, Rect, DrawPassId)>,
    /// Its content covers every pixel of it.
    opaque: bool,
    splits: Vec<OpenSplit>,
    post: OpenChain,
}

impl OpenLayer {
    pub(crate) fn kept(&self) -> bool { matches!(self.reuse, Reuse::Kept(_)) }

    /// Only self-contained passes, without a shared attachment or a host crop.
    pub(crate) fn can_refresh(&self) -> bool {
        self.splits.is_empty() && self.host_backdrop.is_none() && self.blend_backdrop.is_none()
    }
}

/// What a split of a layer's content holds open until the list reaches it.
enum OpenSplit {
    /// A backdrop filter's passes.
    Filter(OpenChain),
    /// A blended group's or host-backdrop's copy: its target, its place in the owner, and its viewport rect.
    Crop { slot: usize, rect: Rect, viewport_rect: Rect },
}

/// A filter chain with its targets open, over `rect` of the layer.
struct OpenChain {
    chain: FxChain,
    /// The chain's passes, in chain order.
    passes: Vec<usize>,
    rect: Rect,
    px: (u32, u32),
}

/// The rectangle of a layer in the pass being drawn and its size in device pixels. `extent` is in
/// viewport pixels. It grows outward to whole multiples of `unit` device pixels counted from the
/// viewport's origin, which is where the software reference puts the cells of a coarse blur.
fn layer_rect(extent: wt::Rect, origin: wt::Point, dpi: f64, unit: (f64, f64)) -> (Rect, (u32, u32)) {
    let worst = snapped_px(extent, dpi, unit);
    let axis = |start: f32, worst: u64, origin: f32, unit: f64| {
        let origin = f64::from(origin) * dpi;
        let whole = (origin + 0.01).floor();
        let lo = snapped_start(start, dpi, unit);
        let px = if origin - whole > 0.02 { worst } else { worst.saturating_sub(unit as u64).max(unit as u64) };
        ((whole + lo) / dpi, px)
    };
    let (x, w) = axis(extent.x, worst.0, origin.x, unit.0);
    let (y, h) = axis(extent.y, worst.1, origin.y, unit.1);
    (Rect { pos: dvec2(x, y), size: dvec2(w as f64 / dpi, h as f64 / dpi) }, (w as u32, h as u32))
}

impl DisplayListPainter {
    /// Opens a target of `px` texels as a child of the pass being drawn. Draws until
    /// `close_target` are in its own coordinates, a texel per device pixel at `dpi`.
    pub(crate) fn open_target(&mut self, cx: &mut Cx2d, px: (u32, u32), dpi: f64, format: RenderTargetFormat) -> usize {
        let index = self.layers.take(cx, px, format);
        self.begin_target(cx, index, px, dpi, false);
        index
    }

    /// Starts the pass of slot `index` as a child of the pass being drawn. A slot with a texture
    /// of its own starts cleared; one that shares a texture keeps the picture in it.
    ///
    /// `kept_above` says a pass above this one keeps this one's picture. Such a pass can only
    /// paint again over a fresh picture, so this one then paints again whenever its parent does.
    fn begin_target(&mut self, cx: &mut Cx2d, index: usize, px: (u32, u32), dpi: f64, kept_above: bool) {
        let slot = &mut self.layers.slots[index];
        let target = &mut slot.target;
        let size = dvec2(px.0 as f64 / dpi, px.1 as f64 / dpi);
        let clear = vec4(0.0, 0.0, 0.0, 0.0);
        target.pass.set_size(cx, size);
        match &slot.shared {
            Some(texture) => target.pass.set_color_texture(cx, texture, DrawPassClearColor::InitWith(clear)),
            None => target.pass.set_color_texture(cx, &target.texture, DrawPassClearColor::ClearWith(clear)),
        }
        target.pass.set_live_with_parent(cx, kept_above);
        cx.make_child_pass(&target.pass);
        cx.begin_pass(&target.pass, Some(dpi));
        target.list.begin_always(cx);
        cx.begin_root_turtle(size, Layout::flow_overlay());
        self.pass_changed();
    }

    /// Ends the pass of slot `index`. Returns the texture it drew into.
    pub(crate) fn close_target(&mut self, cx: &mut Cx2d, index: usize) -> Texture {
        let slot = &mut self.layers.slots[index];
        cx.end_pass_sized_turtle();
        slot.target.list.end(cx);
        cx.end_pass(&slot.target.pass);
        let texture = slot.shared.clone().unwrap_or_else(|| slot.target.texture.clone());
        self.pass_changed();
        texture
    }

    fn prepare_chain(stages: &[FxStage], extent: wt::Rect, origin: wt::Point, dpi: f64) -> OpenChain {
        let mut chain = fx_passes(stages, dpi as f32);
        // Snap on the planner's DPI grid, including at a fractional device scale.
        let (rect, px) = layer_rect(extent, origin, f64::from(dpi as f32), chain_unit(&chain));
        for pass in &mut chain.passes {
            if let Some(region) = &mut pass.region {
                region.x += (f64::from(origin.x) - rect.pos.x) as f32;
                region.y += (f64::from(origin.y) - rect.pos.y) as f32;
            }
        }
        OpenChain { chain, passes: Vec::new(), rect, px }
    }

    /// The last pass is outermost. Each begin_target attaches its pass to the current
    /// consumer, so repainting content dirties every filter in order up to the composite.
    /// A cache hit only needs to reattach the outermost pass.
    fn open_chain(&mut self, cx: &mut Cx2d, open: &mut OpenChain) {
        let dpi = cx.current_dpi_factor();
        let px = open.px;
        open.passes = open.chain.passes.iter().rev().map(|pass| {
            let size = ((px.0 as f64 / pass.scale.0) as u32, (px.1 as f64 / pass.scale.1) as u32);
            self.open_target(cx, size, dpi, RenderTargetFormat::Rgba16f)
        }).collect();
        open.passes.reverse();
    }

    /// Runs an open chain over `input`, a texture of the layer whose texel (0, 0) is `offset`
    /// device pixels from the chain's. Each pass draws into its target, which is the pass being
    /// drawn once the one before it has closed. Returns the result and its device pixels per texel.
    fn run_chain(&mut self, cx: &mut Cx2d, open: &OpenChain, input: Texture, offset: Vec2f,
        source_pass: Option<DrawPassId>) -> (Texture, (f64, f64)) {
        let dpi = cx.current_dpi_factor();
        let mut src = (input.clone(), (1.0, 1.0), offset);
        let mut stage = (usize::MAX, src.0.clone(), offset);
        for (i, (pass, &slot)) in open.chain.passes.iter().zip(&open.passes).enumerate() {
            if let Some([a, b]) = pass.inputs {
                // Every earlier target in this chain is still owned by the layer.
                // A named result can feed more than one later primitive.
                let texture = |n: usize| {
                    if n == 0 { return (input.clone(), (1., 1.), offset); }
                    let t = &self.layers.slots[open.passes[n - 1]].target;
                    (t.texture.clone(), open.chain.passes[n - 1].scale, vec2(0., 0.))
                };
                src = texture(a);
                let (content, _, off) = texture(b);
                stage = (pass.stage, content, off);
            } else if pass.stage != stage.0 {
                stage = (pass.stage, src.0.clone(), src.2);
            }
            if i == 0 {
                if let Some(producer) = source_pass {
                    cx.read_pass_id(producer);
                }
            }
            let px = ((open.px.0 as f64 / pass.scale.0) as u32, (open.px.1 as f64 / pass.scale.1) as u32);
            if let Some(r) = pass.region {
                cx.push_clip_rect(Rect {
                    pos: dvec2(f64::from(r.x) / pass.scale.0, f64::from(r.y) / pass.scale.1),
                    size: dvec2(f64::from(r.width) / pass.scale.0, f64::from(r.height) / pass.scale.1),
                });
            }
            self.draw_fx.draw_pass(cx, pass, (&src.0, src.1, src.2), (&stage.1, stage.2), px, dpi);
            if pass.region.is_some() { cx.pop_clip_rect(); }
            src = (self.close_target(cx, slot), pass.scale, vec2(0.0, 0.0));
        }
        (src.0, src.1)
    }

    /// The snapped target and its content origin, shared by painting and retained-pass lookup.
    fn prepare_layer(layer: &LayerSpec, origin: wt::Point, dpi: f64) -> (OpenChain, wt::Point) {
        // A mask's target is also its hard pixel boundary. Snap in the parent pass so a
        // fractional viewport origin cannot expose one of the pool budget's spare edge texels.
        let post = if layer.kind == LayerKind::Mask {
            Self::prepare_chain(&layer.stages, shift(layer.extent, origin), wt::Point::ZERO, dpi)
        } else {
            Self::prepare_chain(&layer.stages, layer.extent, origin, dpi)
        };
        let pos = post.rect.pos;
        (post, wt::Point::new((f64::from(origin.x) - pos.x) as f32, (f64::from(origin.y) - pos.y) as f32))
    }

    /// Opens `layer` in the pass being drawn, whose viewport origin is `origin`. Returns the
    /// origin to draw the layer's content with.
    pub(crate) fn begin_layer(&mut self, cx: &mut Cx2d, layer: &LayerSpec, origin: wt::Point,
        parent_crop: Option<ParentCrop>, inherited_host: Option<(Texture, Rect, DrawPassId)>,
        tree: &Subtree) -> (OpenLayer, wt::Point) {
        self.layers.tiles.clear();
        let (mut post, inner) = Self::prepare_layer(layer, origin, cx.current_dpi_factor());
        let (rect, px) = (post.rect, post.px);
        let splits = if layer.kind == LayerKind::Mask { &layer.backdrops[..layer.content_splits] } else { &layer.backdrops };
        let reuse = if parent_crop.is_some() || inherited_host.is_some() {
            Reuse::Paint
        } else {
            self.layers.lookup(cx, tree, inner, px, &mut self.stats)
        };
        let (segments, splits) = if matches!(reuse, Reuse::Kept(_)) {
            self.pass_changed();
            (Vec::new(), Vec::new())
        } else {
            self.open_chain(cx, &mut post);
            self.open_segments(cx, splits, layer.extent, px, inner)
        };
        let (blend_backdrop, host_backdrop) = match parent_crop {
            Some(crop) => (
                Some((crop.texture.clone(), crop.rect)),
                Some((crop.texture, crop.viewport_rect, crop.pass_id)),
            ),
            None => (None, inherited_host),
        };
        let opaque = tree.tile.is_some_and(|tile| tile.ground.is_some());
        (OpenLayer { reuse, origin, rect, px, segments, splits, post, mask_content: None, blend_backdrop, host_backdrop, opaque }, inner)
    }

    /// Opens the segments of a layer's content and what each split needs between two of them.
    /// A plan without filter stages is a blended group's or host-backdrop's crop split (`Planner::enter`).
    fn open_segments(&mut self, cx: &mut Cx2d, plans: &[BackdropPlan], extent: wt::Rect, px: (u32, u32),
        inner: wt::Point) -> (Vec<usize>, Vec<OpenSplit>) {
        let dpi = cx.current_dpi_factor();
        // The texture of each segment, first segment first: a new one after a backdrop filter,
        // the same one after a crop split.
        let mut textures = vec![self.layers.take(cx, px, RenderTargetFormat::Bgra8)];
        for plan in plans {
            let before = textures[textures.len() - 1];
            textures.push(if plan.stages.is_empty() { before } else { self.layers.take(cx, px, RenderTargetFormat::Bgra8) });
        }
        // Innermost is the first segment; around it, for each split, its passes and its segment.
        let (mut segments, mut splits) = (Vec::new(), Vec::new());
        let mut kept_above = false;
        for (i, plan) in plans.iter().enumerate().rev() {
            let blend = plan.stages.is_empty();
            let slot = if blend { self.layers.take_shared(cx, textures[i]) } else { textures[i + 1] };
            self.begin_target(cx, slot, px, dpi, kept_above);
            segments.push(slot);
            splits.push(if blend {
                // The rectangle the group's own layer or host-backdrop filter will read in this pass.
                let (rect, crop) = layer_rect(plan.extent, inner, f64::from(dpi as f32), (1.0, 1.0));
                let viewport_rect = Rect {
                    pos: dvec2(rect.pos.x - f64::from(inner.x), rect.pos.y - f64::from(inner.y)),
                    size: rect.size,
                };
                let slot = self.layers.take(cx, crop, RenderTargetFormat::Bgra8);
                self.begin_target(cx, slot, crop, dpi, true);
                OpenSplit::Crop { slot, rect, viewport_rect }
            } else {
                let region = plan.host_region.unwrap_or_else(|| intersect(expand(plan.extent, reach(&plan.stages, dpi as f32)), extent));
                let mut chain = Self::prepare_chain(&plan.stages, region, inner, dpi);
                self.open_chain(cx, &mut chain);
                OpenSplit::Filter(chain)
            });
            kept_above = blend;
        }
        self.begin_target(cx, textures[0], px, dpi, kept_above);
        segments.push(textures[0]);
        segments.reverse();
        splits.reverse();
        (segments, splits)
    }

    fn finish_segment(&mut self, cx: &mut Cx2d, open: &OpenLayer) -> Texture {
        if let Reuse::Kept(index) = open.reuse {
            self.pass_changed();
            let slot = &self.layers.slots[index];
            return slot.shared.clone().unwrap_or_else(|| slot.target.texture.clone());
        }
        let index = *open.segments.last().unwrap();
        if matches!(open.reuse, Reuse::Record) {
            self.layers.remember(open.post.passes.last().copied().unwrap_or(index), &self.stats);
        }
        self.close_target(cx, index)
    }

    /// Keep the completed content (including its backdrop merges) and start the mask on transparent.
    pub(crate) fn mask_source(&mut self, cx: &mut Cx2d, layer: &LayerSpec, open: &mut OpenLayer, origin: wt::Point,
        tree: &Subtree) {
        self.layers.tiles.clear();
        open.mask_content = Some(self.finish_segment(cx, open));
        open.reuse = if open.host_backdrop.is_some() {
            Reuse::Paint
        } else {
            self.layers.lookup(cx, tree, origin, open.px, &mut self.stats)
        };
        if !open.kept() {
            (open.segments, open.splits) = self.open_segments(cx, &layer.backdrops[layer.content_splits..], layer.extent, open.px, origin);
        }
    }

    /// Split `index` of the open `layer`: closes the segment drawn so far and starts the next.
    /// For a backdrop filter the next segment starts with the one before, filtered inside the
    /// backdrop's box. For a blended group or host-backdrop split it carries on in the same texture,
    /// and the cropped copy is returned for the child layer to read. `origin` is the layer's content origin.
    pub(crate) fn backdrop(&mut self, cx: &mut Cx2d, layer: &LayerSpec, open: &OpenLayer, index: usize, origin: wt::Point) -> Option<ParentCrop> {
        let plan = &layer.backdrops[index];
        let segment = if open.mask_content.is_some() { index - layer.content_splits } else { index };
        self.layers.tiles.clear();
        let dpi = cx.current_dpi_factor();
        for _ in &plan.open_clips {
            cx.pop_clip_rect();
        }
        let below = self.close_target(cx, open.segments[segment]);
        let whole = Rect { pos: dvec2(0.0, 0.0), size: open.rect.size };
        let copy = match &open.splits[segment] {
            OpenSplit::Filter(chain) => {
                self.merge_backdrop(cx, plan, chain, &below, whole, origin, dpi, open.host_backdrop.as_ref());
                None
            }
            OpenSplit::Crop { slot, rect, viewport_rect } => {
                // The copy's pass is `rect` of the layer: the layer's picture goes into it moved
                // by that corner, a texel per pixel. Closing it leaves the next segment's pass,
                // which already holds the picture.
                let pass_id = self.layers.slots[*slot].target.pass.draw_pass_id();
                let moved = Rect { pos: dvec2(-rect.pos.x, -rect.pos.y), size: whole.size };
                self.draw_layer.draw_layer(cx, &below, None, moved, 1.0, None, None);
                Some(ParentCrop { texture: self.close_target(cx, *slot), rect: *rect, viewport_rect: *viewport_rect, pass_id })
            }
        };
        for rect in &plan.open_clips {
            let r = shift(*rect, origin);
            cx.push_clip_rect(Rect { pos: dvec2(r.x as f64, r.y as f64), size: dvec2(r.width as f64, r.height as f64) });
        }
        copy
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_backdrop(&mut self, cx: &mut Cx2d, plan: &BackdropPlan, chain: &OpenChain, below: &Texture,
        whole: Rect, origin: wt::Point, dpi: f64, host_backdrop: Option<&(Texture, Rect, DrawPassId)>) {
        let xf = Affine::translation(origin.x, origin.y).then_inner(&plan.transform);
        let det = xf.a * xf.d - xf.b * xf.c;
        let host = if plan.host_region.is_some() {
            match host_backdrop {
                Some(h) => Some(h),
                None => {
                    for &slot in &chain.passes { self.close_target(cx, slot); }
                    self.draw_layer.draw_layer(cx, below, None, whole, 1.0, None, None);
                    return;
                }
            }
        } else {
            None
        };
        if det == 0.0 || !det.is_finite() {
            for &slot in &chain.passes { self.close_target(cx, slot); }
            self.draw_layer.draw_layer(cx, below, None, whole, 1.0, None, None);
        } else {
            let (source, offset, source_pass, raw_fx) = match host {
                Some((tex, host_vp, pass_id)) => {
                    let chain_vp = dvec2(chain.rect.pos.x - f64::from(origin.x), chain.rect.pos.y - f64::from(origin.y));
                    let offset = vec2(
                        ((chain_vp.x - host_vp.pos.x) * dpi).round() as f32,
                        ((chain_vp.y - host_vp.pos.y) * dpi).round() as f32,
                    );
                    let raw_fx = Rect {
                        pos: dvec2(host_vp.pos.x + f64::from(origin.x), host_vp.pos.y + f64::from(origin.y)),
                        size: host_vp.size,
                    };
                    (tex.clone(), offset, Some(*pass_id), raw_fx)
                }
                None => {
                    let offset = vec2((chain.rect.pos.x * dpi).round() as f32, (chain.rect.pos.y * dpi).round() as f32);
                    (below.clone(), offset, None, whole)
                }
            };
            let (filtered, _) = self.run_chain(cx, chain, source, offset, source_pass);
            let fx = if chain.passes.is_empty() {
                if let Some(producer) = source_pass {
                    cx.read_pass_id(producer);
                }
                raw_fx
            } else {
                chain.rect
            };
            let draw = &mut self.draw_layer;
            draw.fx_rect = vec4(fx.pos.x as f32, fx.pos.y as f32, fx.size.x as f32, fx.size.y as f32);
            let t = snap_out(shift(plan.extent, origin), dpi as f32);
            draw.target = vec4(t.x, t.y, t.right(), t.bottom());
            draw.set_box(xf, RoundedClip { rect: plan.rect, radii: plan.radii }, dpi);
            if xf.b == 0.0 && xf.c == 0.0 && xf.a > 0.0 && xf.d > 0.0 && draw.box_radii == Vec4f::default() {
                let device = xf.map_bounds(plan.rect);
                (draw.box_rect, draw.box_scale) = (vec4(device.x, device.y, device.width, device.height), 0.0);
            }
            draw.aux_mode = 2.0;
            let clip = plan.rounded_clip.map(|clip| RoundedClip { rect: shift(clip.rect, origin), radii: clip.radii });
            draw.draw_layer(cx, &filtered, Some(below), whole, 1.0, chain.chain.composite.as_deref(), clip);
        }
    }

    /// Closes `open`, runs its filter chain and draws the result into the pass it sits in.
    /// Returns that pass's origin.
    pub(crate) fn end_layer(&mut self, cx: &mut Cx2d, layer: &LayerSpec, open: OpenLayer, list: &wt::DisplayList,
        res: &WebResourceStore) -> wt::Point {
        let dpi = cx.current_dpi_factor();
        let mut opacity = layer.opacity;
        self.layers.tiles.clear();
        let last = self.finish_segment(cx, &open);
        let (content, mask) = if let Some(content) = open.mask_content {
            self.draw_layer.aux_mode = if layer.luminance { 4.0 } else { 3.0 };
            (content, Some(last))
        } else if let Some(shape) = layer.shape.as_ref() {
            let first = (((open.rect.pos.x - f64::from(open.origin.x)) * dpi).round() as i32,
                ((open.rect.pos.y - f64::from(open.origin.y)) * dpi).round() as i32);
            let ShapeMask { shape, transform } = shape.borrowed(list);
            let mask = match shape {
                MaskShape::Shape(shape) => {
                    self.draw_layer.aux_mode = 1.0;
                    Some(self.layers.mask(cx, shape, transform, first, open.px, dpi as f32))
                }
                MaskShape::Box(clip) => {
                    self.draw_layer.aux_mode = AUX_BOX;
                    self.draw_layer.set_box(Affine::translation(open.origin.x, open.origin.y).then_inner(&transform), clip, dpi);
                    None
                }
                MaskShape::SvgClip(_) | MaskShape::SvgMask(_) => {
                    self.draw_layer.aux_mode = 5.0;
                    match self.layers.references.over(cx, res, shape, transform, first, open.px, dpi as f32) {
                        Coverage::Texture(texture) => Some(texture),
                        Coverage::Whole => None,
                        Coverage::Nothing => { opacity = 0.0; None }
                    }
                }
            };
            (last, mask)
        } else { (last, None) };
        let (result, _) = self.run_chain(cx, &open.post, content, vec2(0., 0.), None);
        let clip = layer.outer_clip.map(|clip| RoundedClip { rect: shift(clip.rect, open.origin), radii: clip.radii });
        match (layer.kind, &open.blend_backdrop) {
            (LayerKind::Blend(mode), Some((below, at))) => {
                self.draw_blend.draw_group(cx, &result, (below, at.pos), open.rect, mode, opacity, clip);
            }
            // Nothing but the layer's own pixels, one to one.
            _ if mask.is_none() && self.draw_layer.aux_mode == 0.0 && opacity == 1.0 && clip.is_none() && self.flat()
                && layer.stages.is_empty() && open.post.chain.composite.is_none() =>
            {
                let draw: &mut DrawWebLayerPlain = if open.opaque { &mut self.draw_layer_opaque } else { &mut self.draw_layer_plain };
                draw.draw_vars.set_texture(0, &result);
                draw.new_draw_call(cx);
                draw.draw_abs(cx, open.rect);
            }
            // A blended group that was handed no copy of its owner is composited source-over.
            _ => self.draw_layer.draw_layer(cx, &result, mask.as_ref(), open.rect, opacity, open.post.chain.composite.as_deref(), clip),
        }
        open.origin
    }
}

/// `r` grown outward to whole device pixels.
fn snap_out(r: wt::Rect, dpi: f32) -> wt::Rect {
    let (x, y) = ((r.x * dpi + 0.01).floor() / dpi, (r.y * dpi + 0.01).floor() / dpi);
    wt::Rect::new(x, y, (r.right() * dpi - 0.01).ceil() / dpi - x, (r.bottom() * dpi - 0.01).ceil() / dpi - y)
}

#[cfg(test)]
#[path = "layers_tests.rs"]
mod tests;
