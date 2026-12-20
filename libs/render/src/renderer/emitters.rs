//! The visible faces of the frame's area lights: the rectangle or capsule a
//! lamp emits from, drawn unlit at its radiance, so a lit panel is seen and
//! not only its pool. The geometry is the same one the path tracer meshes
//! ([`LmLight::visit_area_triangles`]). It adds no light, bake or caster.
//!
//! One vertex buffer per renderer, rebuilt only when an emitter changes; a
//! frame without area lights costs one scan of the light list.

use super::*;
use crate::lightmap::{AreaEmitter, LmLight};
use std::hash::{Hash, Hasher};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    mod.draw.DrawAreaEmitter = mod.std.set_type_default() do #(DrawAreaEmitter::script_shader(vm)){
        alpha_blend: false
        cull_mode: @Back
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        // CubeVertex: the position, and the face's radiance in the normal.
        geom: vertex_buffer(geom.CubeVertex, geom.CubeGeom)
        world: varying(vec4f)
        v_radiance: varying(vec3f)

        vertex: fn() {
            let pos = self.geom.geom_pos
            self.v_radiance = self.geom.geom_normal
            self.world = self.draw_list.view_transform * vec4(pos.x, pos.y, pos.z, 1.0)
            self.vertex_pos = self.draw_pass.camera_projection
                * (self.draw_pass.camera_view * self.world)
        }

        pixel: fn() {
            return vec4(self.v_radiance, 1.0)
        }

        fragment: fn() {
            self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawAreaEmitter {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(1.0)]
    pub depth_clip: f32,
}

#[derive(Default)]
pub(super) struct EmitterState {
    draw: Option<Box<DrawAreaEmitter>>,
    geometry: Option<Geometry>,
    /// The emitters the geometry holds.
    built: u64,
}

/// The lights whose face is drawn: a legacy rectangle keeps its unseen
/// diffuse panel, and point and spot lights have no surface.
fn shown(light: &LmLight) -> bool {
    matches!(light.area, Some(AreaEmitter::Rect(_) | AreaEmitter::Tube { .. }))
}

/// A hash of everything the faces are built from; None without an emitter.
fn signature(lights: &[LmLight]) -> Option<u64> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut any = false;
    for light in lights.iter().filter(|l| shown(l)) {
        any = true;
        let numbers = |hasher: &mut std::collections::hash_map::DefaultHasher, v: &[f32]| {
            for n in v {
                n.to_bits().hash(hasher);
            }
        };
        let (p, c, d) = (light.pos, light.color, light.dir);
        numbers(&mut hasher, &[p.x, p.y, p.z, c.x, c.y, c.z, d.x, d.y, d.z]);
        match light.area {
            Some(AreaEmitter::Rect(a)) => numbers(&mut hasher, &[0.0, a.tangent.x, a.tangent.y, a.tangent.z, a.half_width, a.half_height]),
            Some(AreaEmitter::Tube { axis, half_length, radius }) => numbers(&mut hasher, &[1.0, axis.x, axis.y, axis.z, half_length, radius]),
            _ => {}
        }
    }
    any.then(|| hasher.finish())
}

/// Vertices and indices of the shown faces. The radiance of an area light in
/// the lane's units is π times its resolved colour: the lit side multiplies
/// the normalised BRDF by π and integrates the projected area itself.
/// `ceiling` caps it for a display-referred lane.
fn faces(lights: &[LmLight], ceiling: f32) -> (Vec<u32>, Vec<f32>) {
    let (mut indices, mut vertices) = (Vec::new(), Vec::new());
    for light in lights.iter().filter(|l| shown(l)) {
        let radiance = light.color * std::f32::consts::PI;
        let [r, g, b] = [radiance.x, radiance.y, radiance.z].map(|v| v.clamp(0.0, ceiling));
        light.visit_area_triangles(|triangle| {
            for p in triangle {
                indices.push((vertices.len() / 12) as u32);
                vertices.extend_from_slice(&[p.x, p.y, p.z, 0.0, r, g, b, 0.0, 0.0, 0.0, 0.0, 0.0]);
            }
        });
    }
    (indices, vertices)
}

impl Renderer {
    /// Draw the frame's area emitters into the open scene list, depth tested
    /// and written with the opaque world.
    pub(super) fn draw_area_emitters(&mut self, cx: &mut Cx3d) {
        let Some(signature) = signature(&self.frame_lights) else { return };
        if self.emitters.draw.is_none() {
            // Held VM: the next draw makes it.
            self.emitters.draw = cx.cx.try_with_vm(|vm| Box::new(DrawAreaEmitter::script_new_with_default(vm)));
        }
        let Some(draw) = self.emitters.draw.as_deref_mut() else {
            self.items.fallback = true;
            return;
        };
        let geometry = match &mut self.emitters.geometry {
            Some(geometry) => geometry,
            none => none.insert(Geometry::new(cx.cx)),
        };
        // The HDR lane takes the radiance as it is; the display lane clips it.
        let signature = signature ^ self.hdr_output as u64;
        if self.emitters.built != signature {
            let (indices, vertices) = faces(&self.frame_lights, if self.hdr_output { f32::MAX } else { 1.0 });
            geometry.update(cx.cx, indices, vertices);
            self.emitters.built = signature;
        }
        draw.draw_vars.geometry_id = Some(geometry.geometry_id());
        draw.draw_vars.ensure_compiled(cx.cx);
        if draw.draw_vars.draw_shader_id.is_some_and(|id| !cx.draw_shader_ready_here(id) && !cx.cx.draw_shader_failed(id)) {
            self.items.fallback = true;
        }
        if draw.draw_vars.can_instance() {
            cx.add_instance(&mut draw.draw_vars);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lightmap::AreaRect;

    fn light(area: AreaEmitter) -> LmLight {
        let mut light = LmLight::omni(vec3f(1.0, 2.0, 3.0), vec3f(2.0, 1.0, 0.5), 5.0);
        light.dir = vec3f(0.0, -1.0, 0.0);
        light.area = Some(area);
        light
    }

    #[test]
    fn a_rectangle_faces_its_direction_at_pi_times_its_colour() {
        let rect = AreaRect { tangent: vec3f(1.0, 0.0, 0.0), half_width: 0.4, half_height: 0.1 };
        let lights = [light(AreaEmitter::Rect(rect))];
        let (indices, vertices) = faces(&lights, f32::MAX);
        assert_eq!(indices.len(), 6);
        let at = |i: usize| vec3f(vertices[i * 12], vertices[i * 12 + 1], vertices[i * 12 + 2]);
        for t in indices.chunks(3) {
            let [a, b, c] = [at(t[0] as usize), at(t[1] as usize), at(t[2] as usize)];
            assert!(Vec3f::cross(b - a, c - a).dot(vec3f(0.0, -1.0, 0.0)) > 0.0);
        }
        assert!((vertices[4] - 2.0 * std::f32::consts::PI).abs() < 1e-5);
        assert_eq!(faces(&lights, 1.0).1[4], 1.0);
        // A legacy rectangle and a point light show nothing.
        assert!(signature(&[light(AreaEmitter::LegacyRect(rect)), LmLight::default()]).is_none());
        let moved = { let mut l = lights[0].clone(); l.pos.x += 0.1; [l] };
        assert_ne!(signature(&lights), signature(&moved));
    }

    #[test]
    fn a_tube_is_a_closed_capsule_wound_outward() {
        let (half_length, radius) = (0.4, 0.05);
        let lamp = light(AreaEmitter::Tube { axis: vec3f(1.0, 0.0, 0.0), half_length, radius });
        let mut projected = 0.0;
        let mut triangles = 0;
        lamp.visit_area_triangles(|[a, b, c]| {
            let n = Vec3f::cross(b - a, c - a);
            assert!(n.length() > 0.0, "no degenerate pole triangles");
            let centre = (a + b + c) * (1.0 / 3.0) - lamp.pos;
            let on_axis = vec3f(centre.x.clamp(-half_length, half_length), 0.0, 0.0);
            assert!(n.dot(centre - on_axis) > 0.0, "outward");
            // Area seen along +y: the front-facing half.
            projected += (n.y * 0.5).max(0.0);
            triangles += 1;
        });
        assert_eq!(triangles, 16 * (2 * (2 * 4 + 1) - 2));
        let broadside = 4.0 * radius * half_length + std::f32::consts::PI * radius * radius;
        assert!((projected - broadside).abs() < broadside * 0.03, "{projected} {broadside}");
    }
}
