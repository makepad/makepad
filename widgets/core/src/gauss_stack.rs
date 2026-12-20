//! Shared Gaussian render passes for windows and layered compositors.
use crate::{
    gauss_chain::GaussChain,
    gauss_view::{GaussBlurSnapshot, GAUSS_VIEW_LEVELS},
    makepad_draw::*,
    window::{DrawGaussDownsample, DrawGaussScene, DrawGaussUpsample},
};
const GAUSS_STACK_LEVELS: usize = GAUSS_VIEW_LEVELS;
pub(crate) struct GaussStack {
    scene_pass: DrawPass,
    scene_draw_list: DrawList2d,
    scene_texture: Texture,
    _scene_depth_texture: Option<Texture>,
    chain: GaussChain,
}

impl GaussStack {
    /// With a depth target, for a window's own content: its draws may order
    /// by `draw_depth`.
    pub(crate) fn new(cx: &mut Cx) -> Self {
        let depth = Texture::new_with_format(
            cx,
            TextureFormat::DepthD32 {
                size: TextureSize::Auto,
                initial: true,
            },
        );
        Self::with_depth(cx, Some(depth))
    }

    /// For a scene composited in painter's order (a compositor's layers of
    /// finished surfaces), which never reads depth: no window-sized depth
    /// target for a backend to allocate and resolve.
    pub(crate) fn new_without_depth(cx: &mut Cx) -> Self {
        Self::with_depth(cx, None)
    }

    fn with_depth(cx: &mut Cx, depth: Option<Texture>) -> Self {
        let scene_pass = DrawPass::new_with_name(cx, "gauss_scene");
        let scene_draw_list = DrawList2d::new(cx);
        let scene_texture = Self::new_render_texture(cx);
        scene_pass.set_color_texture(
            cx,
            &scene_texture,
            DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)),
        );
        if let Some(depth) = &depth {
            scene_pass.set_depth_texture(cx, depth, DrawPassClearDepth::ClearWith(1.0));
        }
        scene_pass.set_live_with_parent(cx, true);

        let chain = GaussChain::new_for_stack(cx);

        Self {
            scene_pass,
            scene_draw_list,
            scene_texture,
            _scene_depth_texture: depth,
            chain,
        }
    }

    /// Paint only when recorded again or when a pass the scene reads paints,
    /// not with every paint of the consumer: a pyramid of content that rarely
    /// changes, sampled for many frames.
    pub(crate) fn hold(&self, cx: &mut Cx) {
        for pass in self.dependencies(GAUSS_STACK_LEVELS) {
            cx.passes[pass].live_with_parent = false;
        }
    }

    fn new_render_texture(cx: &mut Cx) -> Texture {
        Texture::new_with_format(
            cx,
            TextureFormat::RenderBGRAu8 {
                size: TextureSize::Auto,
                initial: true,
            },
        )
    }

    pub(crate) fn begin_scene(&mut self, cx: &mut Cx2d, clear: Vec4f) {
        // The window paints its background by CLEARING to it, so nothing in
        // any draw list puts that colour down. A scene cleared to transparent
        // black therefore had black wherever the page showed, and a glass
        // surface over plain page refracted black rather than page. Clearing
        // the scene to the same colour the window clears to makes the capture
        // look like the window - which is the whole premise of the sample.
        //
        // Only for an opaque window. The scene is composited over the window
        // premultiplied, so a translucent clear would be laid down twice; a
        // window that shows the desktop through itself keeps the transparent
        // scene it always had.
        let clear = if clear.w >= 1.0 { clear } else { vec4(0.0, 0.0, 0.0, 0.0) };
        self.scene_pass.set_color_texture(
            cx,
            &self.scene_texture,
            DrawPassClearColor::ClearWith(clear),
        );
        cx.make_child_pass(&self.scene_pass);
        cx.begin_pass(&self.scene_pass, None);
        self.scene_draw_list.begin_always(cx);
        let size = cx.current_pass_size();
        cx.begin_root_turtle(size, Layout::flow_down());
    }

    pub(crate) fn begin_scene_sized(&mut self, cx: &mut Cx2d, size: Vec2d) {
        let dpi = cx.current_dpi_factor();
        self.scene_pass.set_size(cx, size);
        cx.make_child_pass(&self.scene_pass);
        cx.begin_pass(&self.scene_pass, Some(dpi));
        self.scene_draw_list.begin_always(cx);
        cx.begin_root_turtle(size, Layout::flow_overlay());
    }

    /// The scene pass of a CAPTURE: sized and shifted like the capture pass
    /// it nests in, so a body recorded at window coordinates lands where the
    /// capture has it; the root turtle is the window's, as the capture's is.
    pub(crate) fn begin_scene_shifted(&mut self, cx: &mut Cx2d, size: Vec2d, shift: Vec2d, root_size: Vec2d) {
        let dpi = cx.current_dpi_factor();
        self.scene_pass.set_size(cx, size);
        cx.set_pass_shift_scale(&self.scene_pass, shift, dvec2(1.0, 1.0));
        cx.make_child_pass(&self.scene_pass);
        cx.begin_pass(&self.scene_pass, Some(dpi));
        self.scene_draw_list.begin_always(cx);
        cx.begin_root_turtle(root_size, Layout::flow_overlay());
    }

    /// The pass the scene is recorded into.
    pub(crate) fn scene_pass_id(&self) -> DrawPassId {
        self.scene_pass.draw_pass_id()
    }

    /// Passes in producer-before-consumer order. Layered compositors explicitly
    /// link this chain, so recycled pool IDs cannot reorder texture dependencies.
    pub(crate) fn dependencies(&self, count: usize) -> Vec<DrawPassId> {
        let mut passes = vec![self.scene_pass.draw_pass_id()];
        passes.extend(self.chain.dependencies(count));
        passes
    }

    pub(crate) fn end_scene(&mut self, cx: &mut Cx2d) {
        cx.end_pass_sized_turtle();
        self.scene_draw_list.end(cx);
        cx.end_pass(&self.scene_pass);
    }

    pub(crate) fn snapshot(
        &self,
        root_size: Vec2d,
        source_y_flip: f32,
        dpi_factor: f64,
    ) -> GaussBlurSnapshot {
        GaussBlurSnapshot {
            scene_texture: self.scene_texture.clone(),
            mip_textures: self.chain.mip_textures(),
            source_size: root_size,
            source_y_flip,
            dpi_factor,
        }
    }

    pub(crate) fn draw_mip_chain(
        &mut self,
        cx: &mut Cx2d,
        downsample: &mut DrawGaussDownsample,
        root_size: Vec2d,
    ) {
        self.draw_mip_chain_to(cx, downsample, root_size, GAUSS_STACK_LEVELS);
    }

    pub(crate) fn draw_mip_chain_to(
        &mut self,
        cx: &mut Cx2d,
        downsample: &mut DrawGaussDownsample,
        root_size: Vec2d,
        count: usize,
    ) {
        self.chain
            .draw_mip_chain_to(cx, downsample, &self.scene_texture, root_size, count);
    }

    pub(crate) fn draw_high_blur_chain(
        &mut self,
        cx: &mut Cx2d,
        upsample: &mut DrawGaussUpsample,
        root_size: Vec2d,
    ) {
        self.draw_high_blur_chain_to(cx, upsample, root_size, GAUSS_STACK_LEVELS);
    }

    pub(crate) fn draw_high_blur_chain_to(
        &mut self,
        cx: &mut Cx2d,
        upsample: &mut DrawGaussUpsample,
        root_size: Vec2d,
        count: usize,
    ) {
        self.chain
            .draw_high_blur_chain_to(cx, upsample, root_size, count);
    }

    pub(crate) fn draw_scene(
        &mut self,
        cx: &mut Cx2d,
        scene: &mut DrawGaussScene,
        root_size: Vec2d,
    ) {
        self.draw_scene_region(
            cx,
            scene,
            root_size,
            Rect {
                pos: dvec2(0.0, 0.0),
                size: root_size,
            },
        );
    }

    /// The whole scene texture, drawn at `rect` (a capture's scene back into
    /// the capture, at the capture's own window rect).
    pub(crate) fn draw_scene_at(&mut self, cx: &mut Cx2d, scene: &mut DrawGaussScene, rect: Rect) {
        scene.draw_vars.set_uniform(cx, live_id!(source_offset), &[0.0, 0.0]);
        scene.draw_vars.set_uniform(cx, live_id!(source_scale), &[1.0, 1.0]);
        // A render texture is stored top-left on every backend (the
        // platform's Y law), so the scene is sampled as stored.
        scene.draw_vars.set_uniform(cx, live_id!(source_y_flip), &[0.0]);
        scene.draw_vars.set_texture(0, &self.scene_texture);
        scene.draw_abs(cx, rect);
    }

    pub(crate) fn draw_scene_region(
        &mut self,
        cx: &mut Cx2d,
        scene: &mut DrawGaussScene,
        root_size: Vec2d,
        rect: Rect,
    ) {
        scene.draw_vars.set_uniform(
            cx,
            live_id!(source_offset),
            &[
                (rect.pos.x / root_size.x) as f32,
                (rect.pos.y / root_size.y) as f32,
            ],
        );
        scene.draw_vars.set_uniform(
            cx,
            live_id!(source_scale),
            &[
                (rect.size.x / root_size.x) as f32,
                (rect.size.y / root_size.y) as f32,
            ],
        );
        let source_y_flip = 0.0;
        scene
            .draw_vars
            .set_uniform(cx, live_id!(source_y_flip), &[source_y_flip]);
        scene.draw_vars.set_texture(0, &self.scene_texture);
        scene.draw_abs(cx, rect);
    }
}
