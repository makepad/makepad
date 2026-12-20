use crate::makepad_platform::*;

script_mod! {
    use mod.pod.*
    use mod.shader.*
    use mod.geom
    #(DrawDepthReset::script_shader(vm)){
        geom: vertex_buffer(geom.QuadVertex, geom.QuadGeom)
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        depth_write: true
        depth_test_greater: true
        alpha_blend: true

        vertex: fn() {
            self.vertex_pos = vec4(self.geom.pos * 2.0 - vec2(1.0), self.far_depth, 1.0)
        }
        fragment: fn() {
            self.fb0 = vec4(0.0)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawDepthReset {
    #[deref]
    draw_vars: DrawVars,
    // The 2D projection maps world z = -100 to 0.5 - (-100)/200 = 1.
    // Emit that inclusive far clip plane directly with w = 1, independent of
    // camera, list transforms and zbias. LessEqual can pass even at the far plane.
    #[live(1.0)]
    far_depth: f32,
}

pub fn register(vm: &mut ScriptVm) -> ScriptValue {
    if vm.cx().depth_reset_list.is_some() {
        return NIL;
    }
    let mut quad = DrawDepthReset::from_script_mod(vm, script_mod);
    vm.with_cx_mut(|cx| quad.draw_vars.ensure_compiled(cx));
    if let Some(shader) = quad.draw_vars.draw_shader_id {
        let cx = vm.cx_mut();
        let list = DrawList::new(cx);
        let generation = cx.next_uniform_gen();
        let recorded = &mut cx.draw_lists[list.id()];
        recorded.input_transparent = true;
        let item = recorded.append_draw_call(cx.redraw_id, &cx.draw_shaders[shader.index], &quad.draw_vars, 0.0, generation);
        item.instances.as_mut().unwrap().extend_from_slice(quad.draw_vars.as_slice());
        recorded.draw_items.finish_recording();
        cx.depth_reset_list = Some(list);
    }
    NIL
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_reset_draws_one_quad_at_the_far_clip_plane() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::makepad_platform::script::script_mod(vm);
            crate::script_mod(vm);
        });
        let id = cx.depth_reset_list.as_ref().expect("registered reset shader").id();
        let item = &cx.draw_lists[id].draw_items[0];
        let call = item.kind.draw_call().unwrap();
        assert!(call.options.depth_write && call.options.depth_test_greater && call.options.alpha_blend);
        assert_eq!(cx.geometries[call.geometry_id.unwrap()].index_count, 6);
        let mapping = &cx.draw_shaders[call.draw_shader_id.index].mapping.instances;
        let row = item.instances.as_ref().unwrap();
        assert_eq!(row.len(), mapping.total_slots);
        let depth = mapping.find(live_id!(far_depth)).unwrap();
        assert_eq!(row[depth.offset], 1.0);
    }
}
