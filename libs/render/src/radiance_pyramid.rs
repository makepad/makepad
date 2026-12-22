//! The scene's radiance pyramid: four halvings of the lit HDR picture, built
//! after the scene each frame and read the next. The screen AO's near-field
//! bounce and the rough reflections take their light from it at the footprint
//! they need, rather than one sharp texel that sparkles as the camera moves.
//! Two sets ping-pong, so a reader never sees a level its own frame writes.

use makepad_draw::*;

/// Levels: half, quarter, eighth and sixteenth of the scene's device size.
pub const RADIANCE_LEVELS: usize = 4;

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw

    mod.draw.DrawRadianceDown = mod.std.set_type_default() do #(DrawRadianceDown::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba16F
        alpha_blend: false
        source: texture_2d(float)
        // xy = one source texel in uv; z = 1 on the first halving, whose taps weigh
        // by 1 / (1 + luma) with a luma cap, so one blazing highlight does not bloom
        // into its whole block (and into every bounce and reflection read from it).
        u_down: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        depth_clip: 0.0

        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(
                self.geom.pos.x * 2.0 - 1.0
                1.0 - self.geom.pos.y * 2.0
                0.0
                1.0
            )
        }

        tap: fn(uv: vec2f) -> vec4f {
            let c = max(self.source.sample_lod(uv, 0.0).xyz, vec3(0.0, 0.0, 0.0))
            if self.u_down.z < 0.5 { return vec4(c, 1.0) }
            let luma = dot(c, vec3(0.2126, 0.7152, 0.0722))
            let w = 1.0 / (1.0 + min(luma, 16.0))
            return vec4(c * (min(1.0, 16.0 / max(luma, 0.0001)) * w), w)
        }

        fragment: fn() {
            // Four bilinear taps a source texel either side: a 4x4 tent.
            let o = self.u_down.xy
            let s = self.tap(self.pos + vec2(0.0 - o.x, 0.0 - o.y)) + self.tap(self.pos + vec2(o.x, 0.0 - o.y))
                + self.tap(self.pos + vec2(0.0 - o.x, o.y)) + self.tap(self.pos + vec2(o.x, o.y))
            self.fb0 = vec4(s.xyz / max(s.w, 0.000001), 1.0)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawRadianceDown {
    #[deref]
    pub draw_super: DrawQuad,
}

struct Level {
    pass: DrawPass,
    list: DrawList,
    draw: Box<DrawRadianceDown>,
}

/// The pyramid's levels' device sizes for a scene of `[width, height]`.
pub fn radiance_level_sizes([width, height]: [u32; 2]) -> [[u32; 2]; RADIANCE_LEVELS] {
    std::array::from_fn(|k| [(width >> (k + 1)).max(1), (height >> (k + 1)).max(1)])
}

#[derive(Default)]
pub struct RadiancePyramid {
    scene_time: Option<f32>,
    levels: Vec<Level>,
    sets: Option<[[Texture; RADIANCE_LEVELS]; 2]>,
    size: [u32; 2],
    /// The set the last record wrote.
    last: usize,
    /// A record ran since [`RadiancePyramid::take_recorded`] last looked.
    recorded: bool,
    /// The last record wrote a whole set (not the first frame after a resize).
    valid: bool,
    /// The level passes are in the frame (recorded, not withdrawn since).
    active: bool,
}

impl RadiancePyramid {
    pub(crate) fn set_scene_time(&mut self, cx: &mut Cx, time: Option<f32>) {
        self.scene_time = time;
        for level in &self.levels { level.pass.set_own_time(cx, time); }
    }

    /// Halve the HDR `scene` (logical `size`) into the next set as child passes
    /// that end under `parent`. Returns the first of them: the scene's own pass
    /// goes under it, so the scene draws first. None while the shader builds.
    pub fn record(&mut self, cx: &mut Cx2d, scene: &Texture, size: DVec2, parent: DrawPassId) -> Option<DrawPassId> {
        let (width, height) = Cx::pass_pixel_size(size, cx.current_dpi_factor());
        let full = [u32::try_from(width).ok()?, u32::try_from(height).ok()?];
        if full[0] < 2 || full[1] < 2 {
            return None;
        }
        while self.levels.len() < RADIANCE_LEVELS {
            let draw = cx.cx.try_with_vm(|vm| Box::new(DrawRadianceDown::script_new_with_default(vm)))?;
            let name = ["radiance 1/2", "radiance 1/4", "radiance 1/8", "radiance 1/16"][self.levels.len()];
            self.levels.push(Level {
                pass: crate::renderer::new_scene_pass(cx.cx, name, self.scene_time),
                list: DrawList::new(cx.cx),
                draw,
            });
        }
        let layout = PassLayout::offscreen(&[TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true }], None);
        let mut ready = true;
        for level in &mut self.levels {
            level.draw.draw_vars.ensure_compiled(cx.cx);
            ready &= level.draw.draw_vars.draw_shader_id.is_some_and(|id| cx.cx.draw_shader_ready_for(id, &layout));
        }
        if !ready {
            return None;
        }
        let sizes = radiance_level_sizes(full);
        if self.sets.is_none() || self.size != full {
            let set = |cx: &mut Cx| std::array::from_fn(|k| Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 {
                size: TextureSize::Fixed { width: sizes[k][0] as usize, height: sizes[k][1] as usize },
                initial: true,
            }));
            self.sets = Some([set(cx.cx), set(cx.cx)]);
            self.size = full;
            self.valid = false;
        }
        let write = 1 - self.last;
        let sets = self.sets.as_ref()?;
        let mut parents = [parent; RADIANCE_LEVELS];
        for (id, next) in parents.iter_mut().zip(self.levels.iter().skip(1)) {
            *id = next.pass.draw_pass_id();
        }
        for (k, level) in self.levels.iter_mut().enumerate() {
            let (source, source_size) = if k == 0 { (scene, full) } else { (&sets[write][k - 1], sizes[k - 1]) };
            let target = &sets[write][k];
            let target_size = dvec2(sizes[k][0] as f64, sizes[k][1] as f64);
            level.draw.draw_vars.set_texture(0, source);
            level.draw.draw_vars.set_uniform(cx.cx, live_id!(u_down), &[
                1.0 / source_size[0] as f32, 1.0 / source_size[1] as f32, if k == 0 { 1.0 } else { 0.0 }, 0.0,
            ]);
            level.pass.set_size(cx, target_size);
            level.pass.clear_color_textures(cx.cx);
            level.pass.add_color_texture(cx.cx, target, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
            level.pass.clear_depth_texture(cx.cx);
            level.pass.set_pass_parent(cx.cx, parents[k]);
            cx.begin_pass(&level.pass, Some(1.0));
            level.pass.set_size(cx, target_size);
            level.list.begin_always(cx);
            cx.begin_root_turtle(cx.current_pass_size(), Layout::flow_overlay());
            level.draw.draw_abs(cx, Rect { pos: dvec2(0.0, 0.0), size: target_size });
            cx.end_pass_sized_turtle();
            level.list.end(cx);
            cx.end_pass(&level.pass);
        }
        self.last = write;
        self.recorded = true;
        self.valid = true;
        self.active = true;
        Some(self.levels[0].pass.draw_pass_id())
    }

    /// The set the last record wrote: a reader later in that record's frame (it
    /// runs after the pyramid) or in the next.
    pub fn latest(&self) -> Option<&[Texture; RADIANCE_LEVELS]> {
        if !self.valid {
            return None;
        }
        self.sets.as_ref().map(|sets| &sets[self.last])
    }

    /// The latest set, only when a record ran since the last call: a pyramid a
    /// frame did not rebuild (its host skipped the post chain) is a stale picture.
    pub fn take_recorded(&mut self) -> Option<&[Texture; RADIANCE_LEVELS]> {
        if !std::mem::take(&mut self.recorded) {
            return None;
        }
        self.latest()
    }

    /// The GPU device was replaced: the sets lived only on it.
    pub fn reset(&mut self) {
        self.sets = None;
        self.valid = false;
        self.recorded = false;
    }

    /// Give back the passes' place in the frame and the targets.
    pub fn release(&mut self, cx: &mut Cx) {
        if !std::mem::take(&mut self.active) {
            return;
        }
        for level in &self.levels {
            level.pass.withdraw(cx);
        }
        self.sets = None;
        self.valid = false;
        self.recorded = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_halve_the_scene_and_never_vanish() {
        assert_eq!(radiance_level_sizes([1920, 1080]), [[960, 540], [480, 270], [240, 135], [120, 67]]);
        assert_eq!(radiance_level_sizes([3, 2]), [[1, 1]; 4]);
    }
}
