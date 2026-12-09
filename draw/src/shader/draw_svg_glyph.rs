use crate::{
    cx_2d::*,
    makepad_platform::*,
    shader::draw_glyph::{DrawGlyph, GlyphShape, GlyphShapeId},
    svg::{self, SvgBudget, SvgDocument, SvgParseOptions},
    turtle::*,
};
use std::sync::Arc;

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw
    use mod.geom
    use mod.res

    mod.draw.DrawSvgGlyph = mod.std.set_type_default() do #(DrawSvgGlyph::script_shader(vm)){
        ..mod.draw.DrawGlyph
        // color: vec4(-1,-1,-1,-1) means "use original SVG colors"
        // Any non-negative color overrides layer RGB while preserving per-layer alpha.
        color: vec4(-1.0, -1.0, -1.0, -1.0)
    }
}

#[derive(Script, ScriptHook, Debug)]
#[repr(C)]
pub struct DrawSvgGlyph {
    #[live]
    pub svg: Option<ScriptHandleRef>,
    #[rust]
    pub svg_doc: Option<SvgDocument>,
    /// Zero-clone shared SVG document (set via [`Self::load_doc`]).
    #[rust]
    pub shared_doc: Option<Arc<SvgDocument>>,
    /// The resource handle currently parsed into `svg_doc`, enabling reload detection on handle swap.
    #[rust]
    loaded_handle: Option<(usize, ScriptHandle)>,
    #[rust]
    pub content_bounds: (f32, f32, f32, f32), // (min_x, min_y, max_x, max_y)
    #[rust]
    pub content_size: DVec2,
    #[rust]
    pub cache_valid: bool,
    #[rust]
    pub cached_shape: Option<GlyphShapeId>,
    #[live(true)]
    pub preserve_aspect: bool,
    #[live(1.0)]
    pub scale: f64,
    #[deref]
    pub draw_super: DrawGlyph,
}

impl DrawSvgGlyph {
    pub fn has_doc(&self) -> bool {
        self.svg_doc.is_some() || self.shared_doc.is_some()
    }

    pub fn active_doc(&self) -> Option<&SvgDocument> {
        self.svg_doc.as_ref().or(self.shared_doc.as_deref())
    }

    pub fn draw_walk(&mut self, cx: &mut Cx2d, walk: Walk) -> Rect {
        self.load_svg(cx.cx.cx);
        if !self.has_doc() {
            return Rect::default();
        }
        let walk = cx.resolve_walk(walk, ResolveAt::BeforeBegin);
        let walk = svg::resolve_svg_walk(walk, self.content_size, self.scale, self.preserve_aspect);
        let rect = cx.walk_turtle(walk);
        self.render_to_rect(cx, &rect);
        rect
    }

    pub fn draw_abs(&mut self, cx: &mut Cx2d, rect: Rect) {
        self.load_svg(cx.cx.cx);
        if !self.has_doc() {
            return;
        }
        self.render_to_rect(cx, &rect);
    }

    pub fn render_to_rect(&mut self, cx: &mut Cx2d, rect: &Rect) {
        self.rebuild_cache();
        let Some(shape_id) = self.cached_shape else {
            return;
        };
        let Some(shape) = self.draw_super.shape(shape_id) else {
            return;
        };

        let override_color = self.draw_super.color;
        let content_rect = self.compute_render_rect(rect);
        let shape_rect = self.map_shape_to_content_rect(&content_rect, shape);
        if override_color.x >= 0.0 {
            let mut layers = shape.layers.clone();
            for layer in &mut layers {
                layer.color = vec4(
                    override_color.x,
                    override_color.y,
                    override_color.z,
                    override_color.w * layer.color.w,
                );
            }
            self.draw_super.draw_layers_abs(cx, shape_rect, &layers);
        } else {
            self.draw_super.draw_shape_abs(cx, shape_id, shape_rect);
        }
        self.draw_super.color = override_color;
    }

    fn compute_render_rect(&self, target_rect: &Rect) -> Rect {
        if !self.preserve_aspect {
            return *target_rect;
        }
        let sw = self.content_size.x as f32;
        let sh = self.content_size.y as f32;
        if sw <= 0.0 || sh <= 0.0 {
            return *target_rect;
        }
        let tw = target_rect.size.x as f32;
        let th = target_rect.size.y as f32;
        let scale = (tw / sw).min(th / sh);
        let rw = sw * scale;
        let rh = sh * scale;
        let rx = target_rect.pos.x as f32 + (tw - rw) * 0.5;
        let ry = target_rect.pos.y as f32 + (th - rh) * 0.5;
        rect(rx as f64, ry as f64, rw as f64, rh as f64)
    }

    fn map_shape_to_content_rect(&self, content_rect: &Rect, shape: &GlyphShape) -> Rect {
        let (min_x, min_y, max_x, max_y) = self.content_bounds;
        let content_w = (max_x - min_x) as f64;
        let content_h = (max_y - min_y) as f64;
        if content_w <= 0.0 || content_h <= 0.0 {
            return *content_rect;
        }
        let shape_w = shape.size.x as f64;
        let shape_h = shape.size.y as f64;
        if shape_w <= 0.0 || shape_h <= 0.0 {
            return *content_rect;
        }
        let sx = content_rect.size.x / content_w;
        let sy = content_rect.size.y / content_h;
        let x = content_rect.pos.x + (shape.origin.x as f64 - min_x as f64) * sx;
        let y = content_rect.pos.y + (shape.origin.y as f64 - min_y as f64) * sy;
        rect(x, y, shape_w * sx, shape_h * sy)
    }

    pub fn rebuild_cache(&mut self) {
        let mut budget = SvgBudget::default();
        self.rebuild_cache_with_budget(&mut budget);
    }

    /// Rebuilds the cached Slug `GlyphShape` from the active document within `budget`.
    pub fn rebuild_cache_with_budget(&mut self, budget: &mut SvgBudget) {
        if self.cache_valid {
            return;
        }
        let owned = self.svg_doc.take();
        let shared = if owned.is_none() { self.shared_doc.clone() } else { None };
        let Some(doc) = owned.as_ref().or(shared.as_deref()) else {
            self.cached_shape = None;
            return;
        };

        self.draw_super.clear_shapes();
        self.draw_super.begin_shape();
        svg::emit_svg_to_glyph(&mut self.draw_super, doc, budget);
        self.cached_shape = self.draw_super.commit_shape(None);
        self.cache_valid = true;

        if let Some(doc) = owned {
            self.svg_doc = Some(doc);
        }
    }

    /// Loads or reloads the SVG resource whenever `self.svg`'s `(heap_key, ScriptHandle)` changes.
    pub fn load_svg(&mut self, cx: &mut Cx) {
        let current_handle = self.svg.as_ref().map(|h| (h.heap_key(), h.as_handle()));
        if self.loaded_handle == current_handle {
            return;
        }
        let Some((heap_key, handle)) = current_handle else {
            self.loaded_handle = None;
            return;
        };
        let data = if let Some(data) = cx.get_resource(heap_key, handle) {
            data
        } else {
            cx.load_script_resource(heap_key, handle);
            match cx.get_resource(heap_key, handle) {
                Some(data) => data,
                None => return,
            }
        };
        self.loaded_handle = Some((heap_key, handle));
        let Ok(svg_str) = std::str::from_utf8(&data) else {
            return;
        };
        let doc = svg::parse_svg(svg_str);
        self.set_doc_bounds(&doc);
        self.svg_doc = Some(doc);
        self.shared_doc = None;
        self.cache_valid = false;
        self.cached_shape = None;
    }

    pub fn load_from_str(&mut self, svg_str: &str) {
        let doc = svg::parse_svg(svg_str);
        self.set_doc_bounds(&doc);
        self.svg_doc = Some(doc);
        self.shared_doc = None;
        self.loaded_handle = None;
        self.cache_valid = false;
        self.cached_shape = None;
    }

    pub fn load_from_str_web(&mut self, svg_str: &str) {
        let doc = svg::parse_svg_with(svg_str, &SvgParseOptions::web()).unwrap_or_default();
        self.set_doc_bounds(&doc);
        self.svg_doc = Some(doc);
        self.shared_doc = None;
        self.loaded_handle = None;
        self.cache_valid = false;
        self.cached_shape = None;
    }

    pub fn load_doc(&mut self, doc: Arc<SvgDocument>) {
        self.set_doc_bounds(&doc);
        self.svg_doc = None;
        self.shared_doc = Some(doc);
        self.loaded_handle = None;
        self.cache_valid = false;
        self.cached_shape = None;
    }

    pub fn set_doc_bounds(&mut self, doc: &SvgDocument) {
        let (bounds, size) = svg::compute_doc_bounds(doc);
        self.content_bounds = bounds;
        self.content_size = size;
    }

    pub fn svg_size(&self) -> Option<DVec2> {
        if self.has_doc() {
            Some(self.content_size)
        } else {
            None
        }
    }
}
