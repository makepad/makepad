use crate::{cx_2d::*, draw_list_2d::ManyInstances, makepad_platform::*, turtle::*};

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw
    use mod.geom

    mod.draw.DrawQuad = mod.std.set_type_default() do #(DrawQuad::script_shader(vm)){
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.QuadVertex, geom.QuadGeom)

        pos: varying(vec2f)
        world: varying(vec4f)

        clip_and_transform_vertex: fn(rect_pos, rect_size){
            let clipped = clamp(
                clamp(
                    self.geom.pos * rect_size + rect_pos
                    self.draw_clip.xy
                    self.draw_clip.zw
                )
                + self.draw_list.view_shift
                self.draw_list.view_clip.xy
                self.draw_list.view_clip.zw
            )
            //clipped = self.geom_pos * rect_size + rect_pos;
            self.pos = (clipped - rect_pos) / rect_size
            self.world = self.draw_list.view_transform * vec4(
                clipped.x
                clipped.y
                self.draw_depth + self.draw_call.zbias
                1.
            );
            // only pass the clipped position forward
            return self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }

        transform_vertex: fn(rect_pos, rect_size){
            let clipped = self.geom.pos * rect_size + rect_pos;
            self.pos = (clipped - rect_pos) / rect_size
            // only pass the clipped position forward
            self.world = self.draw_list.view_transform * vec4(
                clipped.x
                clipped.y
                self.draw_depth + self.draw_call.zbias
                1.
            )
            return self.draw_list.camera_projection * (self.draw_list.camera_view * (self.world ))
        }

        vertex: fn() {
            self.vertex_pos = self.clip_and_transform_vertex(self.rect_pos, self.rect_size)
        }

        fragment: fn(){
            self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip)
        }

        pixel: fn(){
            #0000
        }

        // The window-space depth (0..1) the rasteriser gives a world point
        // under this pass's camera, on every backend: what a shader that
        // declares `fragment_depth(..)` writes so its surface and raster
        // geometry occlude each other per pixel (per eye in XR).
        depth_of: fn(world: vec4) -> f32 {
            let clip = self.draw_pass.camera_projection * (self.draw_pass.camera_view * world)
            return clip.z / clip.w
        }
    }

    // A quad placed by a 2D affine map per instance: `affine_m` (a b c d) and
    // `affine_t` (e f) take the quad's own box (0..affine_size) to pixels,
    // x' = a x + c y + e, y' = b x + d y + f. `pos` is 0..1 over the box, as
    // for DrawQuad; `place(p)` maps a point of the box for a vertex fn of its
    // own (a box grown for an edge, say).
    mod.draw.DrawAffineQuad = mod.std.set_type_default() do #(DrawAffineQuad::script_shader(vm)){
        ..mod.draw.DrawQuad

        place: fn(p: vec2) -> vec2 {
            return vec2(
                self.affine_m.x * p.x + self.affine_m.z * p.y + self.affine_t.x
                self.affine_m.y * p.x + self.affine_m.w * p.y + self.affine_t.y
            )
        }

        vertex: fn() {
            let w = self.place(self.geom.pos * self.affine_size)
            self.pos = self.geom.pos
            self.world = self.draw_list.view_transform * vec4(w.x, w.y, self.draw_depth + self.draw_call.zbias, 1.0)
            self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }
    }

    // A quad's cached picture drawn back (View `cache_bg`): `image` holds the
    // pixels the quad's own shader rendered over the same rect, at the same
    // density, its top-left at the texture's origin. A rect that is not a
    // whole number of pixels was rendered into the next whole pixel, so the
    // quad samples the part it covers. One texture read per pixel.
    mod.draw.DrawCachedQuad = mod.std.set_type_default() do #(DrawCachedQuad::script_shader(vm)){
        ..mod.draw.DrawQuad
        image: texture_2d(float)
        scale: varying(vec2f)
        vertex: fn() {
            let dpi = self.draw_pass.dpi_factor
            self.scale = self.rect_size / (ceil(self.rect_size * dpi - vec2(0.01, 0.01)) / dpi)
            self.vertex_pos = self.clip_and_transform_vertex(self.rect_pos, self.rect_size)
        }
        pixel: fn() {
            return self.image.sample(self.pos * self.scale)
        }
    }

    mod.draw.DrawColor = mod.std.set_type_default() do #(DrawColor::script_shader(vm)){
        ..mod.draw.DrawQuad
        pixel: fn(){
            return vec4(self.color.rgb*self.color.a, self.color.a);
        }
    }
}

#[derive(Script, ScriptHook, Debug)]
#[repr(C)]
pub struct DrawQuad {
    #[rust]
    pub many_instances: Option<ManyInstances>,
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub rect_pos: Vec2f,
    #[live]
    pub rect_size: Vec2f,
    #[live]
    pub draw_clip: Vec4f,
    #[live(1.0)]
    pub depth_clip: f32,
    #[live(0.0)]
    pub draw_depth: f32,
    #[live]
    pub pad1: f32,
    #[live]
    pub pad2: f32,
}

#[derive(Script, ScriptHook, Debug)]
#[repr(C)]
pub struct DrawColor {
    #[deref]
    pub draw_super: DrawQuad,
    #[live]
    pub color: Vec4f,
}

/// Draws back the texture a View's `cache_bg` rendered its background into.
#[derive(Script, ScriptHook, Debug)]
#[repr(C)]
pub struct DrawCachedQuad {
    #[deref]
    pub draw_super: DrawQuad,
}

/// A quad of `affine_size` placed by the affine `affine_m` / `affine_t` (see
/// the shader): a turned, sheared or mirrored box in one instance.
#[derive(Script, ScriptHook, Debug)]
#[repr(C)]
pub struct DrawAffineQuad {
    #[deref]
    pub draw_super: DrawQuad,
    #[live]
    pub affine_m: Vec4f,
    #[live]
    pub affine_t: Vec2f,
    #[live]
    pub affine_size: Vec2f,
}

impl DrawAffineQuad {
    /// Place the box `size` (its own units) by `m` = [a, b, c, d, e, f]:
    /// x' = a x + c y + e, y' = b x + d y + f.
    pub fn set_affine(&mut self, m: [f64; 6], size: DVec2) {
        self.affine_m = vec4(m[0] as f32, m[1] as f32, m[2] as f32, m[3] as f32);
        self.affine_t = vec2(m[4] as f32, m[5] as f32);
        self.affine_size = vec2(size.x as f32, size.y as f32);
    }
}

/// The shader of a plain `mod.draw.DrawQuad` (its stock `pixel` is `#0000`),
/// resolved on first use per Cx (`None` until then).
#[derive(Default)]
struct StockQuadShader(Option<Option<DrawShaderId>>);

impl DrawQuad {
    /// Whether drawing this quad changes no pixel: it draws through the plain
    /// DrawQuad shader, whose `pixel` is transparent black, and blends
    /// premultiplied-over, under which transparent black is the identity. A
    /// custom shader (anything overriding `pixel` or `fragment`) is a different
    /// shader and never counts. Its one other trace is the depth it writes in a
    /// 2D pass: ink painted after it lies in front of it by paint order (each
    /// draw raises zbias) unless that ink spends a lower `draw_depth`, and such
    /// ink inside an invisible quad was being cut away by nothing visible.
    /// Such a quad is only an area: a caller that needs the area takes the
    /// turtle's rect instead of a GPU instance.
    pub fn draws_nothing(&mut self, cx: &mut Cx2d) -> bool {
        self.draw_vars.ensure_compiled(cx.cx);
        let Some(shader) = self.draw_vars.draw_shader_id else { return false };
        if !self.draw_vars.options.alpha_blend {
            return false;
        }
        let known = cx.cx.global::<StockQuadShader>().0;
        let stock = match known {
            Some(stock) => stock,
            None => {
                let Some(mut quad) = cx.cx.try_with_vm(|vm| DrawQuad::script_new_with_default(vm)) else { return false };
                quad.draw_vars.ensure_compiled(cx.cx);
                let stock = quad.draw_vars.draw_shader_id;
                cx.cx.global::<StockQuadShader>().0 = Some(stock);
                stock
            }
        };
        stock == Some(shader)
    }

    pub fn begin(&mut self, cx: &mut Cx2d, walk: Walk, layout: Layout) {
        cx.push_draw_call_parent();
        self.draw_vars.append_group_id = cx.draw_call_group_background().0;
        cx.begin_turtle(walk, layout);
        if self.draw_vars.can_instance() {
            let new_area = cx.add_aligned_instance(&mut self.draw_vars);
            self.draw_vars.area = cx.update_area_refs(self.draw_vars.area, new_area);
        }
    }

    pub fn end(&mut self, cx: &mut Cx2d) {
        let rect = cx.end_turtle();
        self.draw_vars.area.set_rect(cx, &rect);
        cx.pop_draw_call_parent();
    }

    pub fn draw_walk(&mut self, cx: &mut Cx2d, walk: Walk) -> Rect {
        let rect = cx.walk_turtle(walk);
        self.rect_pos = rect.pos.into();
        self.rect_size = rect.size.into();
        self.draw(cx);
        rect
    }

    pub fn draw(&mut self, cx: &mut Cx2d) {
        self.draw_vars.append_group_id = cx.draw_call_group_background().0;
        if let Some(mi) = &mut self.many_instances {
            mi.instances.extend_from_slice(self.draw_vars.as_slice());
        } else if self.draw_vars.can_instance() {
            let new_area = cx.add_aligned_instance(&mut self.draw_vars);
            self.draw_vars.area = cx.update_area_refs(self.draw_vars.area, new_area);
        }
    }

    pub fn update_abs(&mut self, cx: &mut Cx, rect: Rect) {
        self.rect_pos = rect.pos.into();
        self.rect_size = rect.size.into();
        self.draw_vars.update_rect(cx, rect);
    }

    pub fn draw_abs(&mut self, cx: &mut Cx2d, rect: Rect) {
        self.rect_pos = rect.pos.into();
        self.rect_size = rect.size.into();
        self.draw(cx);
    }

    pub fn draw_rel(&mut self, cx: &mut Cx2d, rect: Rect) {
        let rect = rect.translate(cx.turtle().origin());
        self.rect_pos = rect.pos.into();
        self.rect_size = rect.size.into();
        self.draw(cx);
    }

    pub fn new_draw_call(&mut self, cx: &mut Cx2d) {
        self.draw_vars.append_group_id = cx.draw_call_group_background().0;
        cx.new_draw_call(&mut self.draw_vars);
    }

    pub fn append_to_draw_call(&mut self, cx: &mut Cx2d) {
        self.draw_vars.append_group_id = cx.draw_call_group_background().0;
        cx.append_to_draw_call(&mut self.draw_vars);
    }

    pub fn begin_many_instances(&mut self, cx: &mut Cx2d) {
        let mi = cx.begin_many_aligned_instances(&mut self.draw_vars);
        self.many_instances = mi;
    }

    pub fn end_many_instances(&mut self, cx: &mut Cx2d) {
        if let Some(mi) = self.many_instances.take() {
            let new_area = cx.end_many_instances(mi);
            self.draw_vars.area = cx.update_area_refs(self.draw_vars.area, new_area);
        }
    }
}

/*
live_design!{
    use link::shaders::*;
    pub DrawQuad = {{DrawQuad}} {
        varying pos: vec2
        varying world: vec4,
        fn clip_and_transform_vertex(self, rect_pos:vec2, rect_size:vec2) -> vec4 {
            let clipped: vec2 = clamp(
                clamp(
                    self.geom_pos * rect_size + rect_pos,
                    self.draw_clip.xy,
                    self.draw_clip.zw
                )
                + self.view_shift,
                self.view_clip.xy,
                self.view_clip.zw
            );
            //clipped = self.geom_pos * rect_size + rect_pos;
            self.pos = (clipped - rect_pos) / rect_size
            self.world = self.view_transform * vec4(
                clipped.x,
                clipped.y,
                self.draw_depth + self.draw_zbias,
                1.
            );
            // only pass the clipped position forward
            return self.camera_projection * (self.camera_view * (self.world))
        }

        fn transform_vertex(self, rect_pos:vec2, rect_size:vec2) -> vec4 {
            let clipped: vec2 = self.geom_pos * rect_size + rect_pos;

            self.pos = (clipped - rect_pos) / rect_size
            // only pass the clipped position forward
            self.world = self.view_transform * vec4(
                clipped.x,
                clipped.y,
                self.draw_depth + self.draw_zbias,
                1.
            );
            return self.camera_projection * (self.camera_view * (self.world ))
        }

        fn vertex(self) -> vec4 {
            return self.clip_and_transform_vertex(self.rect_pos, self.rect_size)
        }

        fn pixel(self)->vec4{
            return #f00
        }

        fn fragment(self) -> vec4 {
            return depth_clip(self.world, self.pixel(), self.depth_clip);
        }
    }
}*/

/*
#[derive(Live, LiveRegister)]
#[repr(C)]
pub struct DrawQuad {
    #[rust] pub many_instances: Option<ManyInstances>,
    #[live] pub geometry: GeometryQuad2D,
    #[deref] pub draw_vars: DrawVars,
    #[calc] pub rect_pos: Vec2f,
    #[calc] pub rect_size: Vec2f,
    #[calc] pub draw_clip: Vec4f,
    #[live(1.0)] pub depth_clip: f32,
    #[live(0.0)] pub draw_depth: f32,
}

impl LiveHook for DrawQuad{
    fn before_apply(&mut self, cx: &mut Cx, apply: &Apply, index: usize, nodes: &[LiveNode]){
        self.draw_vars.before_apply_init_shader(cx, apply, index, nodes, &self.geometry);
    }
    fn after_apply(&mut self, cx: &mut Cx, apply: &Apply, index: usize, nodes: &[LiveNode]) {
        self.draw_vars.after_apply_update_self(cx, apply, index, nodes, &self.geometry);
    }
}

impl DrawQuad {
    pub fn begin(&mut self, cx: &mut Cx2d, walk: Walk, layout: Layout) {
        cx.begin_turtle(walk, layout);
        if self.draw_vars.draw_shader.is_some() {
            let new_area = cx.add_aligned_instance(&mut self.draw_vars);
            self.draw_vars.area = cx.update_area_refs(self.draw_vars.area, new_area);
        }
    }

    pub fn end(&mut self, cx: &mut Cx2d) {
        let rect = cx.end_turtle();
        self.draw_vars.area.set_rect(cx, &rect);
    }

    pub fn draw_walk(&mut self, cx: &mut Cx2d, walk: Walk) -> Rect {
        let rect = cx.walk_turtle(walk);
        self.rect_pos = rect.pos.into();
        self.rect_size = rect.size.into();
        self.draw(cx);
        rect
    }

    pub fn draw(&mut self, cx: &mut Cx2d) {
        if let Some(mi) = &mut self.many_instances {
            mi.instances.extend_from_slice(self.draw_vars.as_slice());
        }
        else if self.draw_vars.can_instance() {
            let new_area = cx.add_aligned_instance(&mut self.draw_vars);
            self.draw_vars.area = cx.update_area_refs(self.draw_vars.area, new_area);
        }
    }

    pub fn update_abs(&mut self, cx: &mut Cx, rect: Rect) {
        self.rect_pos = rect.pos.into();
        self.rect_size = rect.size.into();
        self.draw_vars.update_rect(cx, rect);
    }

    pub fn draw_abs(&mut self, cx: &mut Cx2d, rect: Rect) {
        self.rect_pos = rect.pos.into();
        self.rect_size = rect.size.into();
        self.draw(cx);
    }

    pub fn draw_rel(&mut self, cx: &mut Cx2d, rect: Rect) {
        let rect = rect.translate(cx.turtle().origin());
        self.rect_pos = rect.pos.into();
        self.rect_size = rect.size.into();
        self.draw(cx);
    }

    pub fn new_draw_call(&self, cx: &mut Cx2d) {
        cx.new_draw_call(&mut self.draw_vars);
    }

    pub fn append_to_draw_call(&self, cx: &mut Cx2d) {
        cx.append_to_draw_call(&mut self.draw_vars);
    }

    pub fn begin_many_instances(&mut self, cx: &mut Cx2d) {
        let mi = cx.begin_many_aligned_instances(&mut self.draw_vars);
        self.many_instances = mi;
    }

    pub fn end_many_instances(&mut self, cx: &mut Cx2d) {
        if let Some(mi) = self.many_instances.take() {
            let new_area = cx.end_many_instances(mi);
            self.draw_vars.area = cx.update_area_refs(self.draw_vars.area, new_area);
        }
    }
}
*/

#[cfg(test)]
mod tests {
    use super::{Cx2d, DrawQuad, Layout, Walk};
    use crate::{cx_draw::CxDraw, draw_list_2d::{DrawList2d, DrawListExt}, geometry::geometry_gen::GeometryGen, makepad_platform::*};

    #[test]
    fn begin_records_a_pending_quad_on_its_first_frame() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut quad = cx.with_vm(|vm| {
            crate::makepad_platform::script::script_mod(vm);
            crate::script_mod(vm);
            DrawQuad::script_new_with_default(vm)
        });
        assert!(quad.draw_vars.can_instance() && quad.draw_vars.draw_shader_id.is_none());
        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut cx = Cx2d::new(&mut draw);
        cx.begin_pass(&pass, None);
        list.begin_always(&mut cx);
        cx.begin_root_turtle(dvec2(64.0, 64.0), Layout::flow_down());
        quad.begin(&mut cx, Walk::fixed(32.0, 16.0), Layout::flow_down());
        quad.end(&mut cx);
        assert!(!quad.draw_vars.area.is_empty());
        cx.end_pass_sized_turtle();
        list.end(&mut cx);
        cx.end_pass(&pass);
    }

    /// Draw objects of the same functions share one compiled shader, and each draws its own
    /// geometry: a quad over another geometry, made after the stock quad, keeps that geometry
    /// (the shader caches bound it to the stock quad's).
    #[test]
    fn draws_of_one_shader_keep_their_own_geometry() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::makepad_platform::script::script_mod(vm);
            crate::script_mod(vm);
            let mut stock = DrawQuad::script_new_with_default(vm);
            vm.with_cx_mut(|cx| stock.draw_vars.ensure_compiled(cx));
            let geometry = GeometryGen::from_quad_2d(0.0, 0.0, 2.0, 2.0).into_geometry(vm.cx_mut());
            let own = geometry.geometry_id();
            let handle = geometry.into_script_handle(vm);
            let source = script! {
                use mod.shader.*
                use mod.draw.*
                use mod.geom
                DrawQuad{geom: vertex_buffer(geom.QuadVertex, #(handle))}
            };
            let other = vm.eval(source);
            assert!(stock.draw_vars.draw_shader_id.is_some(), "the stock quad compiles");
            assert_ne!(stock.draw_vars.geometry_id, Some(own));
            for round in ["first", "second"] {
                let mut quad = DrawQuad::script_from_value(vm, other);
                vm.with_cx_mut(|cx| quad.draw_vars.ensure_compiled(cx));
                assert_eq!(quad.draw_vars.draw_shader_id, stock.draw_vars.draw_shader_id, "{round} quad: one shader for the same functions");
                assert_eq!(quad.draw_vars.geometry_id, Some(own), "{round} quad: draws its own geometry");
            }
        });
    }
}
