use crate::{
    cx_2d::*,
    makepad_platform::*,
    shader::draw_vector::{DrawVector, FeatherSide, FeatherTextures},
    svg::{self, SvgDocument, SvgParseOptions},
    turtle::*,
};
use std::sync::Arc;

/// Parses a picture's SVG with `opts`, logging once when deeply nested groups folded into the depth bound.
fn parse_svg_logged(svg_str: &str, opts: &SvgParseOptions) -> SvgDocument {
    let doc = svg::parse_svg_with(svg_str, opts).unwrap_or_default();
    if let Some(c) = &doc.collapse {
        log!(
            "SVG: {} nested groups, {} folded into level {}; {} animations on folded groups not shown",
            c.deepest,
            c.groups,
            makepad_svg::parse::MAX_GROUP_DEPTH,
            c.animations_dropped
        );
    }
    doc
}

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw
    use mod.geom
    use mod.res

    mod.draw.DrawSvg = mod.std.set_type_default() do #(DrawSvg::script_shader(vm)){
        ..mod.draw.DrawVector

        // color: vec4(-1,-1,-1,-1) means "use original SVG colors"
        // Any non-negative color replaces the SVG color, preserving per-vertex alpha.
        color: vec4(-1.0, -1.0, -1.0, -1.0)
        opacity: 1.0

        // GPU-side transform for cached SVG geometry
        svg_scale: uniform(vec2(1.0, 1.0))
        svg_offset: uniform(vec2(0.0, 0.0))

        // Animation time in seconds, available for custom shader effects
        svg_time: uniform(float(0.0))
        // A turn about the rect's centre, in radians (`DrawSvg::rotation`):
        // an app icon's jiggle in a home screen's edit mode.
        svg_rotation: uniform(float(0.0))

        // Hook to allow custom transformations on the SVG geometry. The
        // default turns the geometry by `svg_rotation` about the rect's centre.
        transform_svg_point: fn(pos: vec2) -> vec2 {
            let c = self.rect_size * 0.5
            let d = pos - c
            let s = sin(self.svg_rotation)
            let co = cos(self.svg_rotation)
            return vec2(d.x * co - d.y * s, d.x * s + d.y * co) + c
        }

        // Recover exact SVG content-space coordinates from `v_world` for f32 metadata gradients.
        grad_eval_pos: fn() -> vec2 {
            var local = self.v_world - self.draw_list.view_shift - self.rect_pos;
            if abs(self.svg_rotation) > 0.000001 {
                let c = self.rect_size * 0.5;
                let d = local - c;
                let s = sin(-self.svg_rotation);
                let co = cos(-self.svg_rotation);
                local = vec2(d.x * co - d.y * s, d.x * s + d.y * co) + c;
            }
            var sx = 1.0;
            if abs(self.svg_scale.x) > 0.000001 { sx = self.svg_scale.x }
            var sy = 1.0;
            if abs(self.svg_scale.y) > 0.000001 { sy = self.svg_scale.y }
            return (local - self.svg_offset) / vec2(sx, sy)
        }

        vertex: fn() {
            var pos = vec2(self.geom.x, self.geom.y);
            // Keep tessellated SVG geometry relative and apply rect_pos as the
            // final anchor so turtle alignment can move it like DrawQuad.
            let transformed_local = self.transform_svg_point(pos * self.svg_scale + self.svg_offset);
            let transformed = transformed_local + self.rect_pos;
            let g_uv = unpack2f16(self.geom.uv)
            let g_color = unpack4u8(self.geom.color)
            let g_p0s = unpack2f16(self.geom.p0s)
            let g_p12 = unpack2f16(self.geom.p12)
            let g_p3c = unpack2f16(self.geom.p3c)
            self.v_tcoord = g_uv;
            self.v_color = g_color;
            self.v_stroke_mult = self.geom.stroke_mult;
            self.v_stroke_dist = self.geom.stroke_dist;
            self.v_shape_id = g_p0s.y;
            self.v_param0 = g_p0s.x;
            self.v_param5 = self.geom.param5;
            // Transform legacy preview gradient/effect params by svg_scale/svg_offset
            let grad_type = g_p0s.x;
            if grad_type > 0.5 && grad_type < 1.5 {
                let p0 = self.transform_svg_point(g_p12 * self.svg_scale + self.svg_offset) + self.rect_pos;
                let p1 = self.transform_svg_point(vec2(g_p3c.x, self.geom.param4) * self.svg_scale + self.svg_offset) + self.rect_pos;
                self.v_param1 = p0.x;
                self.v_param2 = p0.y;
                self.v_param3 = p1.x;
                self.v_param4 = p1.y;
            } else if grad_type > 1.5 {
                let center = self.transform_svg_point(g_p12 * self.svg_scale + self.svg_offset) + self.rect_pos;
                self.v_param1 = center.x;
                self.v_param2 = center.y;
                self.v_param3 = g_p3c.x * self.svg_scale.x;
                self.v_param4 = self.geom.param4 * self.svg_scale.y;
            } else if g_p0s.y > 0.5 {
                let bbox_min = self.transform_svg_point(g_p12 * self.svg_scale + self.svg_offset) + self.rect_pos;
                let bbox_max = self.transform_svg_point(vec2(g_p3c.x, self.geom.param4) * self.svg_scale + self.svg_offset) + self.rect_pos;
                self.v_param1 = bbox_min.x;
                self.v_param2 = bbox_min.y;
                self.v_param3 = bbox_max.x;
                self.v_param4 = bbox_max.y;
            } else {
                self.v_param1 = g_p12.x;
                self.v_param2 = g_p12.y;
                self.v_param3 = g_p3c.x;
                self.v_param4 = self.geom.param4;
            }
            let shifted = transformed + self.draw_list.view_shift;
            self.v_world = shifted;

            // Early clip rejection in final draw space.
            let cr = g_p3c.y * max(abs(self.svg_scale.x), abs(self.svg_scale.y));
            let is_shadow = self.geom.stroke_mult < -0.5;
            if cr > 0.0 && !is_shadow {
                let clip = vec4(
                    max(self.draw_clip.x, self.draw_list.view_clip.x - self.draw_list.view_shift.x),
                    max(self.draw_clip.y, self.draw_list.view_clip.y - self.draw_list.view_shift.y),
                    min(self.draw_clip.z, self.draw_list.view_clip.z - self.draw_list.view_shift.x),
                    min(self.draw_clip.w, self.draw_list.view_clip.w - self.draw_list.view_shift.y)
                );
                if transformed.x + cr < clip.x || transformed.y + cr < clip.y
                    || transformed.x - cr > clip.z || transformed.y - cr > clip.w {
                    self.vertex_pos = vec4(2.0, 2.0, 2.0, 1.0);
                    return
                }
            }

            let world = self.draw_list.view_transform * vec4(
                shifted.x
                shifted.y
                self.draw_depth + self.draw_call.zbias + self.geom.zbias
                1.
            );
            self.v_world_clip = world;
            self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * world)
        }

        get_color: fn() {
            let base = self.eval_gradient()
            if self.color.x >= 0.0 {
                return vec4(self.color.rgb * self.color.a * base.a, self.color.a * base.a) * self.opacity
            }
            return base * self.opacity
        }
    }
}

/// One tessellation of the document at one device scale, on the GPU.
#[derive(Debug)]
struct SvgMesh {
    scale: f32,
    feather: Option<(f32, FeatherSide)>,
    geometry: Geometry,
    feather_textures: FeatherTextures,
    last_drawn: u64,
}

enum SvgDraw {
    Pool,
    Kept(usize),
    Keep(Geometry),
    Once(Geometry),
    Nothing,
}

enum ActiveDoc {
    Owned(SvgDocument),
    Shared(Arc<SvgDocument>),
}

impl ActiveDoc {
    fn as_ref(&self) -> &SvgDocument {
        match self {
            ActiveDoc::Owned(d) => d,
            ActiveDoc::Shared(d) => d,
        }
    }
}

#[derive(Script, ScriptHook, Debug)]
#[repr(C)]
pub struct DrawSvg {
    #[live]
    pub svg: Option<ScriptHandleRef>,
    /// Owned parsed SVG document (retained for mutable widget callers like `SvgSelect` and `Vector`).
    #[rust]
    pub svg_doc: Option<SvgDocument>,
    /// Zero-clone shared SVG document (set via [`Self::load_doc`] / [`Self::load_doc_with_bounds`]).
    #[rust]
    pub shared_doc: Option<Arc<SvgDocument>>,
    /// When `true`, `load_svg` parses in SVG 2 web mode (`default_fill_black: true`, `<style>`).
    /// Defaults to `false` (Makepad dark-theme UI icon compat mode).
    #[rust]
    pub default_fill_black: bool,
    #[rust]
    loaded_handle: Option<(usize, ScriptHandle)>,
    #[rust]
    pub content_bounds: (f32, f32, f32, f32), // (min_x, min_y, max_x, max_y)
    #[rust]
    pub rotation: f32,
    #[rust]
    feather: Option<(f32, FeatherSide)>,
    #[rust]
    pub content_size: DVec2,
    #[rust]
    meshes: Vec<SvgMesh>,
    #[rust]
    pub cache_valid: bool,
    #[rust]
    pub has_animations: bool,
    #[live(true)]
    pub preserve_aspect: bool,
    #[live(1.0)]
    pub scale: f64,
    #[deref]
    pub draw_super: DrawVector,
    #[live(vec4(-1.0, -1.0, -1.0, -1.0))]
    pub color: Vec4f,
    #[live(1.0)]
    pub opacity: f32,
}

fn device_anchor(pos: f64, offset: f32, dpi: f32) -> f32 {
    let dpi = dpi.max(0.0001) as f64;
    let origin = pos + offset as f64;
    (offset as f64 + (origin * dpi).round() / dpi - origin) as f32
}

impl DrawSvg {
    pub fn has_doc(&self) -> bool {
        self.svg_doc.is_some() || self.shared_doc.is_some()
    }

    pub fn active_doc(&self) -> Option<&SvgDocument> {
        self.svg_doc.as_ref().or(self.shared_doc.as_deref())
    }

    pub fn set_default_fill_black(&mut self, web_mode: bool) {
        self.default_fill_black = web_mode;
    }

    /// Shares an already-parsed `Arc<SvgDocument>` without deep-cloning it.
    pub fn load_doc(&mut self, doc: Arc<SvgDocument>) {
        self.set_doc_bounds(&doc);
        self.has_animations = doc.has_animations();
        self.svg_doc = None;
        self.shared_doc = Some(doc);
        self.loaded_handle = None;
        self.cache_valid = false;
    }

    /// Shares an `Arc<SvgDocument>` with caller-specified viewport bounds (e.g. CSS box sizing).
    pub fn load_doc_with_bounds(
        &mut self,
        doc: Arc<SvgDocument>,
        content_bounds: (f32, f32, f32, f32),
        content_size: DVec2,
    ) {
        self.content_bounds = content_bounds;
        self.content_size = content_size;
        self.has_animations = doc.has_animations();
        self.svg_doc = None;
        self.shared_doc = Some(doc);
        self.loaded_handle = None;
        self.cache_valid = false;
    }

    pub fn draw_walk(&mut self, cx: &mut Cx2d, walk: Walk) -> Rect {
        self.load_svg(cx);
        if !self.has_doc() {
            return Rect::default();
        }
        let walk = cx.resolve_walk(walk, ResolveAt::BeforeBegin);
        let walk = self.resolve_walk(walk);
        let rect = cx.walk_turtle(walk);
        self.render_to_rect(cx, &rect, 0.0);
        rect
    }

    pub fn draw_walk_time(&mut self, cx: &mut Cx2d, walk: Walk, time: f32) -> Rect {
        self.load_svg(cx);
        if !self.has_doc() {
            return Rect::default();
        }
        let walk = cx.resolve_walk(walk, ResolveAt::BeforeBegin);
        let walk = self.resolve_walk(walk);
        let rect = cx.walk_turtle(walk);
        self.render_to_rect(cx, &rect, time);
        rect
    }

    pub fn draw_abs(&mut self, cx: &mut Cx2d, rect: Rect) {
        self.load_svg(cx);
        if !self.has_doc() {
            return;
        }
        self.render_to_rect(cx, &rect, 0.0);
    }

    pub fn set_feather(&mut self, sigma: f32, side: FeatherSide) {
        self.feather = (sigma > 0.0).then_some((sigma, side));
    }

    pub fn clear_feather(&mut self) {
        self.feather = None;
    }

    pub fn render_to_rect(&mut self, cx: &mut Cx2d, rect: &Rect, time: f32) {
        self.draw_super.rect_pos = rect.pos.into();
        self.draw_super.rect_size = rect.size.into();

        // Check `svg_doc` first so legacy callers that directly populate `svg_doc` take priority.
        let active = if let Some(doc) = self.svg_doc.take() {
            ActiveDoc::Owned(doc)
        } else if let Some(shared) = self.shared_doc.as_ref() {
            ActiveDoc::Shared(Arc::clone(shared))
        } else {
            return;
        };

        let (lw, lh) = active.as_ref().logical_size();
        let cbw = self.content_bounds.2 - self.content_bounds.0;
        let cbh = self.content_bounds.3 - self.content_bounds.1;
        let dpi = cx.current_dpi_factor() as f32;
        let device_scale = if cbw > 0.0 && cbh > 0.0 {
            let tw = rect.size.x as f32;
            let th = rect.size.y as f32;
            let s = if self.preserve_aspect {
                (tw / cbw).min(th / cbh)
            } else {
                ((tw / cbw) * (th / cbh)).max(0.0).sqrt()
            };
            (s * dpi).max(0.0001)
        } else {
            dpi.max(0.0001)
        };
        let content_ref = cbw.min(cbh).max(1.0);
        let fill_aa = (1.0 / device_scale).clamp(0.2, (content_ref / 6.0).max(4.0));
        let tolerance = (0.05 / device_scale).clamp(0.01, 0.25);
        let feather = self.feather.map(|(sigma, side)| (sigma * dpi / device_scale, side));

        let redraw_id = cx.cx.cx.redraw_id;
        if !self.cache_valid {
            self.meshes.clear();
            self.cache_valid = true;
        }
        let plan = if self.has_animations {
            self.tessellate(active.as_ref(), lw, lh, fill_aa, tolerance, time, feather);
            SvgDraw::Pool
        } else if let Some(index) = self
            .meshes
            .iter()
            .position(|mesh| mesh.feather == feather && (mesh.scale - device_scale).abs() <= device_scale * 0.05)
        {
            self.meshes[index].last_drawn = redraw_id;
            SvgDraw::Kept(index)
        } else {
            self.tessellate(active.as_ref(), lw, lh, fill_aa, tolerance, time, feather);
            if !self.draw_super.has_geometry() {
                SvgDraw::Nothing
            } else if self.meshes.len() < Self::MAX_MESHES {
                SvgDraw::Keep(Geometry::new(cx.cx.cx))
            } else if let Some(oldest) = self
                .meshes
                .iter()
                .enumerate()
                .filter(|(_, mesh)| mesh.last_drawn != redraw_id)
                .min_by_key(|(_, mesh)| mesh.last_drawn)
                .map(|(index, _)| index)
            {
                self.meshes.swap_remove(oldest);
                SvgDraw::Keep(Geometry::new(cx.cx.cx))
            } else {
                SvgDraw::Once(Geometry::new(cx.cx.cx))
            }
        };

        // The uniforms below are written by position, which the compile would fill over.
        self.draw_super.draw_vars.ensure_shader_ready(cx.cx.cx);
        let (bmin_x, bmin_y, bmax_x, bmax_y) = self.content_bounds;
        let bw = bmax_x - bmin_x;
        let bh = bmax_y - bmin_y;

        if bw > 0.0 && bh > 0.0 {
            let tw = rect.size.x as f32;
            let th = rect.size.y as f32;

            let (sx, sy) = if self.preserve_aspect {
                let s = (tw / bw).min(th / bh);
                (s, s)
            } else {
                (tw / bw, th / bh)
            };

            let offset_x = device_anchor(rect.pos.x, (tw - bw * sx) * 0.5 - bmin_x * sx, dpi);
            let offset_y = device_anchor(rect.pos.y, (th - bh * sy) * 0.5 - bmin_y * sy, dpi);

            self.draw_super.draw_vars.fit_dyn_uniforms(6);
            let uniforms = &mut self.draw_super.draw_vars.dyn_uniforms;
            uniforms[0] = sx;
            uniforms[1] = sy;
            uniforms[2] = offset_x;
            uniforms[3] = offset_y;
            uniforms[4] = time;
            uniforms[5] = self.rotation;
        } else {
            self.draw_super.draw_vars.fit_dyn_uniforms(6);
            let uniforms = &mut self.draw_super.draw_vars.dyn_uniforms;
            uniforms[0] = 1.0;
            uniforms[1] = 1.0;
            uniforms[2] = 0.0;
            uniforms[3] = 0.0;
            uniforms[4] = time;
            uniforms[5] = self.rotation;
        }

        match plan {
            SvgDraw::Pool => self.draw_super.end(cx),
            SvgDraw::Kept(index) => {
                let mesh = &self.meshes[index];
                self.draw_super.feather_textures = mesh.feather_textures.clone();
                self.draw_super.submit_geometry(cx, mesh.geometry.geometry_id());
            }
            SvgDraw::Keep(geometry) => {
                self.draw_super.end_into(cx, &geometry);
                self.meshes.push(SvgMesh {
                    scale: device_scale,
                    feather,
                    geometry,
                    feather_textures: self.draw_super.feather_textures.clone(),
                    last_drawn: redraw_id,
                });
            }
            SvgDraw::Once(geometry) => self.draw_super.end_into(cx, &geometry),
            SvgDraw::Nothing => {}
        }
        if let ActiveDoc::Owned(doc) = active {
            self.svg_doc = Some(doc);
        }
    }

    const MAX_MESHES: usize = 4;

    #[allow(clippy::too_many_arguments)]
    fn tessellate(
        &mut self,
        doc: &SvgDocument,
        lw: f32,
        lh: f32,
        fill_aa: f32,
        tolerance: f32,
        time: f32,
        feather: Option<(f32, FeatherSide)>,
    ) {
        self.draw_super.cur_fill_aa = fill_aa;
        self.draw_super.cur_stroke_aa = fill_aa;
        self.draw_super.cur_tolerance = tolerance;
        self.draw_super.begin();
        if let Some((sigma, side)) = feather {
            self.draw_super.set_feather(sigma, side);
        }
        svg::render_svg(&mut self.draw_super, doc, 0.0, 0.0, lw, lh, time);
        self.draw_super.clear_feather();
    }

    fn resolve_walk(&self, walk: Walk) -> Walk {
        svg::resolve_svg_walk(walk, self.content_size, self.scale, self.preserve_aspect)
    }

    fn load_svg(&mut self, cx: &mut Cx) {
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

        let svg_str = match std::str::from_utf8(&data) {
            Ok(s) => s,
            Err(_) => return,
        };

        let opts = if self.default_fill_black {
            SvgParseOptions::web()
        } else {
            SvgParseOptions::compat()
        };
        let doc = parse_svg_logged(svg_str, &opts);
        self.set_doc_bounds(&doc);
        self.has_animations = doc.has_animations();
        self.svg_doc = Some(doc);
        self.shared_doc = None;
        self.cache_valid = false;
    }

    /// Loads SVG markup using current mode (default UI compat unless `default_fill_black` is set).
    pub fn load_from_str(&mut self, svg_str: &str) {
        let opts = if self.default_fill_black {
            SvgParseOptions::web()
        } else {
            SvgParseOptions::compat()
        };
        self.load_from_str_with(svg_str, &opts);
    }

    /// Loads SVG markup in spec-conforming web mode (`default_fill_black: true` + `<style>`).
    pub fn load_from_str_web(&mut self, svg_str: &str) {
        self.load_from_str_with(svg_str, &SvgParseOptions::web());
    }

    /// Loads SVG markup with explicit `SvgParseOptions`.
    pub fn load_from_str_with(&mut self, svg_str: &str, opts: &SvgParseOptions) {
        let doc = parse_svg_logged(svg_str, opts);
        self.set_doc_bounds(&doc);
        self.has_animations = doc.has_animations();
        self.svg_doc = Some(doc);
        self.shared_doc = None;
        self.loaded_handle = None;
        self.cache_valid = false;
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

    pub fn measure(&mut self, cx: &mut Cx, walk: Walk) -> Option<DVec2> {
        self.load_svg(cx);
        if !self.has_doc() {
            return None;
        }
        match self.resolve_walk(walk) {
            Walk { width: Size::Fixed(w), height: Size::Fixed(h), .. } => Some(dvec2(w, h)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cx_draw::CxDraw, draw_list_2d::{DrawList2d, DrawListExt}};

    #[test]
    fn an_icon_origin_lands_on_a_device_pixel() {
        for dpi in [1.0f32, 1.5, 2.0, 3.0] {
            for (pos, offset) in [(10.25, 3.0f32), (7.7, 0.0), (0.0, 1.33), (101.49, -2.6)] {
                let snapped = device_anchor(pos, offset, dpi);
                let origin = (pos + snapped as f64) * dpi as f64;
                assert!((origin - origin.round()).abs() < 1e-3, "dpi {dpi} pos {pos}: origin at {origin} device px");
                assert!(((snapped - offset) * dpi).abs() <= 0.5 + 1e-4);
            }
        }
    }

    #[test]
    fn a_held_icon_draws_its_kept_mesh_after_a_reload_and_a_revert() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let register = |vm: &mut ScriptVm| {
            crate::makepad_platform::script::script_mod(vm);
            crate::script_mod(vm);
        };
        cx.with_vm(register);
        let mut icon = cx.with_vm(|vm| DrawSvg::script_new_with_default(vm));
        icon.load_from_str(r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect x="1" y="1" width="8" height="8" fill="#fff"/></svg>"##);
        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList2d::new(&mut cx);
        let mut frame = |cx: &mut Cx, icon: &mut DrawSvg| {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&pass, None);
            list.begin_always(&mut cx);
            cx.begin_root_turtle(dvec2(64.0, 64.0), Layout::flow_down());
            icon.draw_abs(&mut cx, Rect { pos: dvec2(8.0, 8.0), size: dvec2(48.0, 48.0) });
            cx.end_pass_sized_turtle();
            list.end(&mut cx);
            cx.end_pass(&pass);
        };
        let reload = |cx: &mut Cx| {
            cx.draw_shaders.reset_for_design_rerun();
            cx.reload_generation += 1;
            cx.with_vm(|vm| vm.with_reload(register));
        };
        frame(&mut cx, &mut icon);
        assert_eq!(icon.meshes.len(), 1, "the first frame keeps one mesh");
        let kept = icon.meshes[0].geometry.geometry_id();
        assert_eq!(icon.draw_super.draw_vars.geometry_id, Some(kept), "the first frame draws the kept mesh");
        for step in ["reload", "revert"] {
            reload(&mut cx);
            frame(&mut cx, &mut icon);
            assert!(icon.draw_super.draw_vars.draw_shader_id.is_some(), "after the {step}: the icon has a shader");
            assert_eq!(icon.draw_super.draw_vars.geometry_id, Some(kept), "after the {step}: its first frame draws the kept mesh");
        }
    }
}
