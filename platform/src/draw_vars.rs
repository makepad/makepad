#![cfg_attr(relax, relax(hot))]

use crate::{
    area::Area,
    cx::Cx,
    draw_shader::*,
    geometry::GeometryId,
    makepad_math::*,
    makepad_script::mod_shader::ShaderIoType,
    makepad_script::mod_shader::SHADER_IO_DYN_INSTANCE,
    makepad_script::mod_shader::SHADER_IO_DYN_UNIFORM,
    makepad_script::pod::ScriptPodVec,
    makepad_script::pod_heap,
    makepad_script::*,
    script::vm::*,
    texture::Texture,
    uniform_buffer::UniformBuffer,
};

#[cfg(not(all(target_arch = "wasm32", makepad_precompiled_shaders)))]
use crate::makepad_script::{
    shader_compile::CompiledShader,
    shader_backend::ShaderBackend,
};
#[cfg(target_arch = "wasm32")]
use crate::makepad_script::shader_reflection::DrawShaderDesc;
use crate::makepad_script::mod_shader::SHADER_IO_VERTEX_BUFFER;

/// The largest dyn-uniform block a shader may declare, in f32 lanes: 16 KB,
/// the uniform-block size every backend takes (GL/WebGL 2's guaranteed
/// minimum; Metal, D3D11 and WGSL take more). A block is as big as its
/// shader's uniforms (reflection), not this.
pub const DRAW_CALL_MAX_UNIFORM_FLOATS: usize = 4096;
// Combined bindings, not the fragment-stage limit. Full rigid PBR uses
// 16 fragment textures plus one vertex-only morph texture with GI enabled.
// WebGL2 guarantees 16 per stage and at least 32 combined units.
pub const DRAW_CALL_TEXTURE_SLOTS: usize = 17;
pub const DRAW_CALL_UNIFORM_BUFFER_SLOTS: usize = 2;
pub const DRAW_CALL_DYN_INSTANCES: usize = 32;

/// f32 lanes placed before `dyn_instances` so the array ends exactly where
/// `DrawVars` ends. The instance data a draw call uploads is the tail of
/// `dyn_instances` followed directly by the `#[live]` fields of the shader
/// struct that embeds `DrawVars` (`as_slice`), so any padding after the array
/// shifts every one of those fields by a lane. On wasm32 (4-byte pointers and
/// usize) the 8-byte-aligned struct ended 4 bytes past the array: the shader
/// read `char_index` where `texture_index` was, and web text drew as boxes.
/// With the fields before it as they are, a 32-bit native target takes one
/// lane: `storage_buffers`, which wasm32 leaves out, is three 4-byte words
/// there, so where u64 aligns to 8 bytes (armv7 Android) the array would end
/// 4 bytes short of the struct. Where u64 aligns to 4 (32-bit x86) the struct
/// ends with the array either way. No other target takes one (the assert
/// below names a layout change that does).
#[cfg(all(target_pointer_width = "32", not(target_arch = "wasm32")))]
const DRAW_VARS_TAIL_PAD: usize = 1;
#[cfg(not(all(target_pointer_width = "32", not(target_arch = "wasm32"))))]
const DRAW_VARS_TAIL_PAD: usize = 0;

#[derive(Clone, Script, Debug)]
#[repr(C)]
pub struct DrawVars {
    #[rust]
    pub area: Area,
    #[rust]
    pub dyn_instance_start: usize,
    #[rust]
    pub dyn_instance_slots: usize,
    #[rust]
    pub options: CxDrawShaderOptions,
    #[rust]
    pub append_group_id: u64,
    #[rust]
    pub draw_shader_id: Option<DrawShaderId>,
    /// The shader this object's own script value compiled to, whatever variant a holder draws it
    /// through (`draw_shader_id`): what a live edit compares with to tell whether it changed this
    /// draw's shader.
    #[rust]
    pub own_shader_id: Option<DrawShaderId>,
    #[rust]
    pub geometry_id: Option<GeometryId>,
    /// The reload walk (`Cx::reload_generation`, low bits) the shader was bound at: a draw after
    /// a later walk checks whether this object's type default moved (`refresh_after_reload`).
    #[rust]
    pub shader_gen: u32,
    /// One root shared by deferred compilation and type-default reloads.
    #[rust]
    pub shader_default: Option<Box<DrawShaderSource>>,
    /// The shader's dyn-uniform block, `mapping.dyn_uniforms.total_slots`
    /// lanes (sized when the shader is bound).
    #[rust]
    pub dyn_uniforms: Vec<f32>,
    #[rust]
    pub texture_slots: [Option<Texture>; DRAW_CALL_TEXTURE_SLOTS],
    #[rust]
    pub uniform_buffer_slots: [Option<UniformBuffer>; DRAW_CALL_UNIFORM_BUFFER_SLOTS],
    #[cfg(not(target_arch = "wasm32"))]
    #[rust]
    pub storage_buffers: Vec<(LiveId, crate::GpuBuffer)>,
    #[rust([0f32; DRAW_VARS_TAIL_PAD])]
    pub dyn_instances_pad: [f32; DRAW_VARS_TAIL_PAD],
    #[rust([0f32; DRAW_CALL_DYN_INSTANCES])]
    pub dyn_instances: [f32; DRAW_CALL_DYN_INSTANCES],
}

// See DRAW_VARS_TAIL_PAD: the instance fields must follow `dyn_instances`
// with no gap, on every target.
const _: () = assert!(
    core::mem::offset_of!(DrawVars, dyn_instances)
        + core::mem::size_of::<[f32; DRAW_CALL_DYN_INSTANCES]>()
        == core::mem::size_of::<DrawVars>(),
    "DrawVars must end with dyn_instances (adjust DRAW_VARS_TAIL_PAD)"
);

impl ScriptHook for DrawVars {
    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        apply: &Apply,
        _scope: &mut Scope,
        value: ScriptValue,
    ) {
        // Read draw-call level options from the shader object.
        if let Some(io_self) = value.as_object() {
            let group_value = vm.value(io_self, id!(draw_call_group));
            if let Some(id) = group_value.as_id() {
                self.options.draw_call_group = id;
            } else if let Some(v) = group_value.as_f64() {
                self.options.draw_call_group = LiveId(v as u64);
            }

            let depth_write_value = vm.value(io_self, id!(depth_write));
            if let Some(v) = depth_write_value.as_bool() {
                self.options.depth_write = v;
            } else if let Some(v) = depth_write_value.as_f64() {
                self.options.depth_write = v != 0.0;
            }

            if let Some(v) = vm.value(io_self, id!(depth_test_greater)).as_bool() {
                self.options.depth_test_greater = v;
            }

            let alpha_blend_value = vm.value(io_self, id!(alpha_blend));
            if let Some(v) = alpha_blend_value.as_bool() {
                self.options.alpha_blend = v;
            } else if let Some(v) = alpha_blend_value.as_f64() {
                self.options.alpha_blend = v != 0.0;
            }

            let cull_mode = vm.value(io_self, id!(cull_mode));
            if !cull_mode.is_nil() && cull_mode.value_type() != ScriptValueType::ERR_NOT_FOUND {
                self.options.cull_mode = match cull_mode.as_id() {
                    Some(id!(None)) => CullMode::None,
                    Some(id!(Back)) => CullMode::Back,
                    Some(id!(Front)) => CullMode::Front,
                    _ => {
                        crate::error!("invalid cull_mode {:?}, expected @None, @Back or @Front", cull_mode);
                        CullMode::None
                    }
                };
            }

            // Anything but a positive, finite rate means every frame, and a NaN would never batch.
            if let Some(v) = vm.value(io_self, id!(time_fps)).as_f64() {
                self.options.time_fps = if v > 0.0 && v.is_finite() { v } else { 0.0 };
            }
        }
        if apply.is_animate() || apply.is_eval() {
            self.compile_pending(vm);
        }
        // An eval patch can contain just values, with no shader prototype.
        // Such a patch updates the bound shader's inputs in place.
        let values_only = apply.is_eval() && value.as_object().is_some_and(|obj|
            !vm.object_method(obj, id!(vertex)).is_object() && !vm.object_method(obj, id!(fragment)).is_object());
        let mut overrides = None;
        if !apply.is_default() && !apply.is_animate() && !values_only {
            let Some(obj) = value.as_object() else { return };
            Self::prune_stale_object_shader_cache(vm);
            let recording = vm.host.cx().draw_shaders.packs.is_recording();
            #[cfg(not(all(target_arch = "wasm32", makepad_precompiled_shaders)))]
            if recording {
                // A pack needs every applied key, including cache hits.
                Self::record_shader_pack_entry(vm, obj);
            }
            let drawing = self.draw_shader_id.take();
            if drawing.is_none() && !recording && !apply.is_eval() {
                if let Some((_, geometry)) = self.bind_cached_shader(vm, obj) {
                    self.geometry_id = geometry;
                    self.note_shader_source(vm, obj, true);
                    return;
                }
            } else {
                self.compile_shader(vm, apply, value);
            }
            // Another draw may have populated the cache while we were
            // pending. A reapply must still replay our buffered values.
            overrides = self.shader_default.as_mut().and_then(|src| src.pending.take());
            self.note_shader_source(vm, obj, false);
            if let Some(id) = self.draw_shader_id {
                if matches!(apply, Apply::Reload) && self.own_shader_id.is_some_and(|own| own != id) {
                    Self::note_shader_switch(vm, obj);
                }
                self.own_shader_id = Some(id);
            } else {
                self.draw_shader_id = drawing;
            }
        }

        if self.draw_shader_id.is_some() {
            if let Some(io_self) = value.as_object() {
                let (mut host, heap) = vm.host_heap();
                let cx = host.cx_mut();
                // For eval applies, only update values that exist at the top level (shallow)
                // This avoids re-reading all values from the prototype chain
                let shallow = apply.is_eval();
                self.fill_dyn_instances(cx, heap, io_self, shallow);
                self.fill_dyn_uniforms(cx, heap, io_self, shallow);
                if let Some(pending) = overrides { pending.replay(self, cx); }
            }
        } else if apply.is_default() {
            // An animator's state, applied over the object: it fills in when the shader compiles.
            if let (Some(obj), Some(src)) = (value.as_object(), self.shader_default.as_mut()) {
                if src.object.heap_key() == vm.heap_key() {
                    if let Some(pending) = &mut src.pending { pending.default_states.push(vm.new_object_ref(obj)); }
                }
            }
        }
        // Update areas for animated properties only
        if apply.is_animate() || apply.is_eval() {
            if let Some(io_self) = value.as_object() {
                let (mut host, heap) = vm.host_heap();
                let cx = host.cx_mut();
                self.update_instance_areas_when_in_object(cx, heap, io_self);
                self.update_uniform_areas_when_in_object(cx, heap, io_self);
            }
        }
    }
}

/// The draws a live edit changed the shader of, for one report per design re-run
/// ([`Cx::live_shader_switches`]): the reload walk's draws as it applies them, and a draw made from
/// its type's default (kept outside the tree) as it first draws after the walk. A draw counts when
/// the shader its own script object compiles to is another than before (shaders are shared by
/// code, so the same code is the same shader): never for the variant a holder draws it through,
/// nor for a draw whose module only ran again.
#[derive(Debug, Default)]
pub struct LiveShaderSwitches {
    /// The reload walk (`Cx::reload_generation`) these are of.
    generation: u64,
    /// The walk's report went out: a draw first drawn after it is told on a line of its own.
    reported: bool,
    /// Each type's name and how many of its draws switched.
    names: Vec<(String, usize)>,
}

impl LiveShaderSwitches {
    fn at(&mut self, generation: u64) {
        if self.generation != generation {
            *self = Self { generation, ..Self::default() };
        }
    }

    fn note(&mut self, generation: u64, name: String) {
        self.at(generation);
        if self.reported {
            crate::log!("live design: {name} draws the edited shader (first drawn after the edit's report)");
        }
        match self.names.iter_mut().find(|(n, _)| *n == name) {
            Some((_, count)) => *count += 1,
            None => self.names.push((name, 1)),
        }
    }
}

impl Cx {
    /// The draws whose shader the newest reload walk changed, by type name with how many of its
    /// draws: those the walk applied and those made from a type default that drew since.
    pub fn live_shader_switches(&self) -> &[(String, usize)] {
        if self.live_shader_switches.generation == self.reload_generation { &self.live_shader_switches.names } else { &[] }
    }

    /// After the draw that shows a design re-run (`gc_after_draw`): one line naming the draws
    /// whose shader the edit changed, or that it changed none. A re-bake (`Apply::Rebake`, no
    /// design change) says nothing. O(types named).
    pub(crate) fn report_live_shader_switches(&mut self) {
        if !matches!(self.live_edit_apply, Apply::Reload) {
            return;
        }
        let generation = self.reload_generation;
        let switches = &mut self.live_shader_switches;
        switches.at(generation);
        if switches.reported {
            return;
        }
        switches.reported = true;
        if switches.names.is_empty() {
            crate::log!("live design: the edit changed no drawn shader");
        } else {
            let names: Vec<String> = switches.names.iter().map(|(name, n)| if *n > 1 { format!("{name} ({n} draws)") } else { name.clone() }).collect();
            crate::log!("live design: the edit changed the shader of {}", names.join(", "));
        }
    }
}

/// Keep the same single pointer in DrawVars on every target. Once compiled,
/// only objects made from a registered type default need to keep their root.
#[derive(Clone)]
pub struct DrawShaderSource {
    object: ScriptObjectRef,
    default_ty: Option<ScriptTypeId>,
    pending: Option<PendingShader>,
}

#[derive(Clone, Default)]
struct PendingShader {
    /// The objects applied over the draw's own since it was (`Apply::Default`), in order.
    default_states: Vec<ScriptObjectRef>,
    uniforms: Vec<(LiveId, Vec<f32>)>,
    instances: Vec<(LiveId, Vec<f32>)>,
}

impl PendingShader {
    fn replay(self, vars: &mut DrawVars, cx: &Cx) {
        for (id, value) in self.uniforms { vars.set_uniform(cx, id, &value); }
        for (id, value) in self.instances { vars.set_dyn_instance(cx, id, &value); }
    }

    // Setters update a prefix. A shorter second write leaves the rest intact.
    fn write(values: &mut Vec<(LiveId, Vec<f32>)>, id: LiveId, value: &[f32]) {
        if let Some((_, old)) = values.iter_mut().find(|(key, _)| *key == id) {
            if old.len() < value.len() { old.resize(value.len(), 0.0); }
            old[..value.len()].copy_from_slice(value);
        } else {
            values.push((id, value.to_vec()));
        }
    }
}

impl std::fmt::Debug for DrawShaderSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DrawShaderSource({})", self.object.as_object().index())
    }
}

impl DrawVars {
    /// Resolve the draw's mapping before inspecting its instance window.
    #[inline]
    pub fn ensure_shader_ready(&mut self, cx: &mut Cx) {
        if self.draw_shader_id.is_some() && self.shader_gen == cx.reload_generation as u32 {
            return;
        }
        self.resolve_shader(cx);
    }

    /// Materialize a shader for inspection without submitting a draw.
    pub fn ensure_compiled(&mut self, cx: &mut Cx) {
        self.ensure_shader_ready(cx);
    }

    #[inline]
    pub fn refresh_after_reload(&mut self, cx: &mut Cx) {
        self.ensure_shader_ready(cx);
    }

    /// Inspect a freshly applied shader while its VM is already borrowed.
    pub fn shader_id_in(&mut self, vm: &mut ScriptVm) -> Option<DrawShaderId> {
        self.compile_pending(vm);
        self.draw_shader_id
    }

    fn compile_pending(&mut self, vm: &mut ScriptVm) {
        let Some(src) = self.shader_default.as_mut() else { return };
        if src.object.heap_key() != vm.heap_key() { return; }
        let Some(pending) = src.pending.take() else { return };
        let obj = src.object.as_object();
        let keep_default = src.default_ty.is_some();
        let geometry = self.geometry_id;
        Self::prune_stale_object_shader_cache(vm);
        self.compile_shader(vm, &Apply::New, obj.into());
        self.geometry_id = geometry;
        self.own_shader_id = self.draw_shader_id;
        if self.draw_shader_id.is_some() {
            let (mut host, heap) = vm.host_heap();
            let cx = host.cx_mut();
            for obj in std::iter::once(obj).chain(pending.default_states.iter().map(|state| state.as_object())) {
                self.fill_dyn_instances(cx, heap, obj, false);
                self.fill_dyn_uniforms(cx, heap, obj, false);
            }
            pending.replay(self, cx);
        }
        if !keep_default { self.shader_default = None; }
    }

    /// A draw object made from its type's registered default and kept outside the tree a live
    /// edit re-applies (a lazily made draw held in a `#[rust]` field) takes the edit here, on its
    /// first draw after the reload walk: one compare when nothing was reloaded. The shader is
    /// rebuilt from the type's new default. Shader values the edit left alone keep what the
    /// program set, changed ones take the new default (a live struct-field edit's rule). When the
    /// new shader binds what its holder sets by position differently (textures, uniform buffers,
    /// the struct's instance fields), the holder's data cannot follow: the edit is a failed hot
    /// load (`std::relax::hot_load_failed`, the restart with the app's state) and the old shader
    /// draws until then.
    #[cold]
    #[inline(never)]
    fn resolve_shader(&mut self, cx: &mut Cx) {
        let Some(src) = &self.shader_default else {
            self.shader_gen = cx.reload_generation as u32;
            return;
        };
        let heap = src.object.heap_key();
        // Leave the pending root intact if its VM is temporarily unavailable.
        cx.with_vm_of_heap(heap, &mut |vm| {
            self.compile_pending(vm);
            let generation = vm.host.cx().reload_generation as u32;
            if self.shader_gen != generation {
                self.shader_gen = generation;
                self.rebuild_from_default(vm);
            }
        });
    }

    fn rebuild_from_default(&mut self, vm: &mut ScriptVm) {
        let Some(src) = self.shader_default.as_deref() else { return };
        let Some(ty) = src.default_ty else { return };
        let Some(new_obj) = vm.heap().type_default_for_id(ty) else { return };
        let old_obj = src.object.as_object();
        if new_obj == old_obj {
            return;
        }
        let Some(old_id) = self.draw_shader_id else { return };
        let saved = self.clone();
        // the geometry the old default names: a holder that drew another (a mesh it keeps) bound
        // that one itself
        let own_geometry = Self::object_geometry(vm, old_obj);
        let apply = Apply::Reload;
        self.on_after_apply(vm, &apply, &mut Scope::empty(), new_obj.into());
        let Some(new_id) = self.draw_shader_id else {
            // the new shader does not compile (reported loudly): drawn as a tree object would
            // be, not at all
            return;
        };
        // the inputs of both shaders (id, offset, slots), out of the mappings
        let inputs = |m: &DrawShaderInputs| -> Vec<(LiveId, usize, usize)> { m.inputs.iter().map(|i| (i.id, i.offset, i.slots)).collect() };
        let (changed, old_inst, new_inst, old_unif, new_unif) = {
            let cx = vm.host.cx();
            let (old_m, new_m) = (&cx.draw_shaders.shaders[old_id.index].mapping, &cx.draw_shaders.shaders[new_id.index].mapping);
            (Self::bound_by_position_changed(old_m, new_m),
             (old_m.dyn_instances.total_slots, inputs(&old_m.dyn_instances)), (new_m.dyn_instances.total_slots, inputs(&new_m.dyn_instances)),
             inputs(&old_m.dyn_uniforms), inputs(&new_m.dyn_uniforms))
        };
        if let Some(what) = changed {
            let name = vm.heap().object_type_name_in_chain(old_obj).map_or_else(|| "a draw object".to_string(), |n| format!("{n}"));
            let why = format!("{name} (made from its default, kept outside the reloaded tree): the shader's {what} changed, which the object's holder binds by position -- the restart with the app's state applies it");
            *self = saved;
            crate::error!("live edit: {why}");
            #[cfg(relax)]
            std::relax::hot_load_failed(&why);
            return;
        }
        // values the edit did not change keep what the program set
        let heap = vm.heap();
        let unchanged = |id: LiveId| heap.deep_eq(heap.value(old_obj, id.into(), NoTrap), heap.value(new_obj, id.into(), NoTrap));
        let old_base = saved.dyn_instances.len() - old_inst.0;
        let new_base = self.dyn_instances.len() - new_inst.0;
        for &(id, offset, slots) in &new_inst.1 {
            if let Some(&(_, old, _)) = old_inst.1.iter().find(|o| o.0 == id && o.2 == slots) {
                if unchanged(id) {
                    let (from, to) = (old_base + old, new_base + offset);
                    self.dyn_instances[to..to + slots].copy_from_slice(&saved.dyn_instances[from..from + slots]);
                }
            }
        }
        for &(id, offset, slots) in &new_unif {
            if let Some(&(_, old, _)) = old_unif.iter().find(|o| o.0 == id && o.2 == slots) {
                if unchanged(id) && old + slots <= saved.dyn_uniforms.len() && offset + slots <= self.dyn_uniforms.len() {
                    self.dyn_uniforms[offset..offset + slots].copy_from_slice(&saved.dyn_uniforms[old..old + slots]);
                }
            }
        }
        // what the holder bound keeps binding (textures and buffers it sets, by the same slots,
        // and a geometry of its own: an icon's kept mesh, set before the draw call this runs in)
        if saved.geometry_id != own_geometry {
            self.geometry_id = saved.geometry_id;
        }
        self.texture_slots = saved.texture_slots;
        self.uniform_buffer_slots = saved.uniform_buffer_slots;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.storage_buffers = saved.storage_buffers;
        }
        self.area = saved.area;
        self.append_group_id = saved.append_group_id;
        // (whether the edit changed the shader was noted as the new default compiled,
        // `on_after_apply`: against the shader the old default compiled to, never the variant a
        // holder draws it through, a renderer lane's)
    }

    /// A live edit changed the shader `io_self` compiles to: noted for the edit's report
    /// ([`LiveShaderSwitches`]).
    fn note_shader_switch(vm: &mut ScriptVm, io_self: ScriptObject) {
        let name = vm.heap().object_type_name_in_chain(io_self).map_or_else(|| "a draw object".to_string(), |n| format!("{n}"));
        let cx = vm.host.cx_mut();
        let generation = cx.reload_generation;
        cx.live_shader_switches.note(generation, name);
    }

    fn note_shader_source(&mut self, vm: &mut ScriptVm, obj: ScriptObject, defer: bool) {
        self.shader_gen = vm.host.cx().reload_generation as u32;
        let heap = vm.heap();
        let default_ty = heap.object_type_id(obj).filter(|&t| heap.type_default_for_id(t) == Some(obj));
        if !defer && default_ty.is_none() {
            self.shader_default = None;
            return;
        }
        let src = self.shader_default.get_or_insert_with(|| Box::new(DrawShaderSource {
            object: vm.new_object_ref(obj), default_ty, pending: None,
        }));
        if src.object.as_object() != obj || src.object.heap_key() != vm.heap_key() {
            src.object = vm.new_object_ref(obj);
        }
        src.default_ty = default_ty;
        if defer {
            // (the apply that got here applies its own states after)
            src.pending.get_or_insert_with(PendingShader::default).default_states.clear();
        }
    }

    /// What of a shader a holder binds by position differs between `old` and `new`: the
    /// textures, the uniform buffers, or the instance fields of the struct (the `#[live]` fields
    /// after `DrawVars`, laid out by the struct, not by the shader). None: the holder's data fits.
    fn bound_by_position_changed(old: &CxDrawShaderMapping, new: &CxDrawShaderMapping) -> Option<&'static str> {
        if old.textures.len() != new.textures.len() || old.textures.iter().zip(&new.textures).any(|(a, b)| a.id != b.id) {
            return Some("textures");
        }
        if old.uniform_buffers.len() != new.uniform_buffers.len() || old.uniform_buffers.iter().zip(&new.uniform_buffers).any(|(a, b)| a.id != b.id) {
            return Some("uniform buffers");
        }
        let fields = |m: &CxDrawShaderMapping| -> Vec<(LiveId, usize, usize)> {
            let base = m.dyn_instances.total_slots;
            m.instances.inputs.iter().filter(|i| !m.dyn_instances.inputs.iter().any(|d| d.id == i.id)).map(|i| (i.id, i.offset.wrapping_sub(base), i.slots)).collect()
        };
        if old.instances.total_slots - old.dyn_instances.total_slots != new.instances.total_slots - new.dyn_instances.total_slots || fields(old) != fields(new) {
            return Some("instance fields");
        }
        None
    }

    /// Loud report for a failed draw-shader compile. A shader that fails
    /// must never fall back silently: the draw is skipped from then on and
    /// the only on-screen symptom is a flat clear-color region where the
    /// shader should have painted. Names the shader and lists every
    /// collected compile error.
    pub fn log_shader_compile_failure(
        vm: &ScriptVm,
        io_self: ScriptObject,
        output: &crate::makepad_script::shader_compile::CompiledShader,
    ) {
        Self::log_shader_compile_report(vm, io_self, output.error_report());
    }

    fn log_shader_compile_report(vm: &ScriptVm, io_self: ScriptObject, report: &str) {
        let name = vm.heap()
            .object_type_name_in_chain(io_self)
            .map(|id| format!("{}", id))
            .unwrap_or_else(|| format!("<script object {}>", io_self.index()));
        crate::shader_error::note(format!("{name}: {report}"));
        crate::error!(
            "draw shader '{}' failed to compile and will NOT be drawn:\n{}",
            name,
            report
        );
    }

    fn prune_stale_object_shader_cache(vm: &mut ScriptVm) {
        let object_reuse_epoch = vm.heap().object_reuse_epoch();
        let cx = vm.host.cx_mut();
        if cx.draw_shaders.cache_object_reuse_epoch_seen != object_reuse_epoch {
            cx.draw_shaders.cache_object_id_to_shader.clear();
            cx.draw_shaders.cache_object_reuse_epoch_seen = object_reuse_epoch;
        }
    }

    /// Resolve a named binding against this shader's layout, even before its first draw.
    pub fn texture_slot(&mut self, cx: &mut Cx, name: LiveId) -> Option<usize> {
        self.ensure_compiled(cx);
        cx.draw_shaders[self.draw_shader_id?.index].mapping.textures.iter().position(|t| t.id == name)
    }

    pub fn set_texture(&mut self, slot: usize, texture: &Texture) {
        self.texture_slots[slot] = Some(texture.clone());
    }

    pub fn empty_texture(&mut self, slot: usize) {
        self.texture_slots[slot] = None;
    }

    pub fn set_uniform_buffer(&mut self, slot: usize, uniform_buffer: &UniformBuffer) {
        self.uniform_buffer_slots[slot] = Some(uniform_buffer.clone());
    }

    pub fn empty_uniform_buffer(&mut self, slot: usize) {
        self.uniform_buffer_slots[slot] = None;
    }

    #[track_caller]
    pub fn redraw(&self, cx: &mut Cx) {
        self.area.redraw(cx);
    }

    pub fn area(&self) -> Area {
        self.area
    }

    pub fn can_instance(&self) -> bool {
        self.draw_shader_id.is_some() || self.shader_default.as_ref().is_some_and(|s| s.pending.is_some())
    }

    pub fn as_slice(&self) -> &[f32] {
        self.instance_slice(self.dyn_instance_start, self.dyn_instance_slots)
    }

    fn instance_slice(&self, start: usize, slots: usize) -> &[f32] {
        debug_assert!(start <= self.dyn_instances.len());
        // SAFETY: the reflected window starts in dyn_instances and ends
        // in the trailing live fields of the enclosing repr(C) draw.
        unsafe {
            std::slice::from_raw_parts(self.dyn_instances.as_ptr().add(start), slots)
        }
    }

    /// Update instance areas only for inputs that exist on the given script object.
    /// Used during animation to only update animated properties.
    fn update_instance_areas_when_in_object(
        &mut self,
        cx: &mut Cx,
        heap: &ScriptHeap,
        io_self: ScriptObject,
    ) {
        if let Some(draw_shader_id) = self.draw_shader_id {
            if let Some(inst) = self.area.valid_instance(cx) {
                let sh = &cx.draw_shaders[draw_shader_id.index];
                let draw_list = &mut cx.draw_lists[inst.draw_list_id];
                let draw_item = &mut draw_list.draw_items[inst.draw_item_id];
                // A stale area: the item its instance points at has since become
                // a sub-list or a text run. Nothing to write into; the next
                // draw re-emits the call with the values this `DrawVars` holds.
                let Some(draw_call) = draw_item.kind.draw_call_mut() else {
                    return;
                };

                // A call of another shader (the shader changed under this area, e.g. a theme
                // swap): its slot layout is not the one this `DrawVars` writes. Stale too.
                if draw_call.draw_shader_id != draw_shader_id {
                    return;
                }
                let repeat = inst.instance_count;
                let stride = sh.mapping.instances.total_slots;
                let instances = &mut draw_item.instances.as_mut().unwrap()[inst.instance_offset..];
                let inst_slice = self.as_slice();
                let mut any_updated = false;

                for input in &sh.mapping.instances.inputs {
                    let key: ScriptValue = input.id.into();
                    if heap.map_own_value(io_self, key).is_some() {
                        for j in 0..repeat {
                            for i in 0..input.slots {
                                instances[input.offset + i + j * stride] =
                                    inst_slice[input.offset + i]
                            }
                        }
                        any_updated = true;
                    }
                }

                if any_updated {
                    draw_call.instance_dirty = true;
                    if let Some(pass_id) = draw_list.draw_pass_id {
                        cx.passes[pass_id].paint_dirty = true;
                    }
                }
            }
        }
    }

    /// Update uniform areas only for inputs that exist on the given script object.
    /// Used during animation to only update animated properties.
    fn update_uniform_areas_when_in_object(
        &mut self,
        cx: &mut Cx,
        heap: &ScriptHeap,
        io_self: ScriptObject,
    ) {
        if let Some(draw_shader_id) = self.draw_shader_id {
            if let Some(inst) = self.area.valid_instance(cx) {
                let uniforms_gen = cx.next_uniform_gen();
                let sh = &cx.draw_shaders[draw_shader_id.index];
                let draw_list = &mut cx.draw_lists[inst.draw_list_id];
                let draw_item = &mut draw_list.draw_items[inst.draw_item_id];
                // A stale area: the item its instance points at has since become
                // a sub-list or a text run. Nothing to write into; the next
                // draw re-emits the call with the values this `DrawVars` holds.
                let Some(draw_call) = draw_item.kind.draw_call_mut() else {
                    return;
                };

                // A call of another shader (the shader changed under this area, e.g. a theme
                // swap): its slot layout is not the one this `DrawVars` writes. Stale too.
                if draw_call.draw_shader_id != draw_shader_id {
                    return;
                }
                let mut any_updated = false;

                for input in &sh.mapping.dyn_uniforms.inputs {
                    let key: ScriptValue = input.id.into();
                    if heap.map_own_value(io_self, key).is_some() {
                        for i in 0..input.slots {
                            draw_call.dyn_uniforms[input.offset + i] =
                                self.dyn_uniforms.get(input.offset + i).copied().unwrap_or(0.0)
                        }
                        any_updated = true;
                    }
                }

                if any_updated {
                    draw_call.mark_uniforms_dirty(uniforms_gen);
                    if let Some(pass_id) = draw_list.draw_pass_id {
                        cx.passes[pass_id].paint_dirty = true;
                    }
                    self.area.redraw(cx);
                }
            }
        }
    }

    pub fn update_rect(&mut self, cx: &mut Cx, rect: Rect) {
        if let Some(draw_shader_id) = self.draw_shader_id {
            if let Some(inst) = self.area.valid_instance(cx) {
                let sh = &cx.draw_shaders[draw_shader_id.index];
                let draw_list = &mut cx.draw_lists[inst.draw_list_id];
                let draw_item = &mut draw_list.draw_items[inst.draw_item_id];
                // A stale area: the item its instance points at has since become
                // a sub-list or a text run. Nothing to write into; the next
                // draw re-emits the call with the values this `DrawVars` holds.
                let Some(draw_call) = draw_item.kind.draw_call_mut() else {
                    return;
                };

                // A call of another shader (the shader changed under this area, e.g. a theme
                // swap): its slot layout is not the one this `DrawVars` writes. Stale too.
                if draw_call.draw_shader_id != draw_shader_id {
                    return;
                }

                let repeat = inst.instance_count;
                let stride = sh.mapping.instances.total_slots;
                let instances = &mut draw_item.instances.as_mut().unwrap()[inst.instance_offset..];

                for input in &sh.mapping.instances.inputs {
                    if input.id == id!(rect_pos) {
                        for j in 0..repeat {
                            instances[input.offset + 0 + j * stride] = rect.pos.x as f32;
                            instances[input.offset + 1 + j * stride] = rect.pos.y as f32;
                        }
                    }
                    if input.id == id!(rect_size) {
                        for j in 0..repeat {
                            instances[input.offset + 0 + j * stride] = rect.size.x as f32;
                            instances[input.offset + 1 + j * stride] = rect.size.y as f32;
                        }
                    }
                }
                draw_call.instance_dirty = true;
                if let Some(pass_id) = draw_list.draw_pass_id {
                        cx.passes[pass_id].paint_dirty = true;
                    }
            }
        }
    }

    pub fn update_instance_area_value(&mut self, cx: &mut Cx, id: &[LiveId]) {
        if let Some(draw_shader_id) = self.draw_shader_id {
            if let Some(inst) = self.area.valid_instance(cx) {
                let sh = &cx.draw_shaders[draw_shader_id.index];
                let draw_list = &mut cx.draw_lists[inst.draw_list_id];
                let draw_item = &mut draw_list.draw_items[inst.draw_item_id];
                // A stale area: the item its instance points at has since become
                // a sub-list or a text run. Nothing to write into; the next
                // draw re-emits the call with the values this `DrawVars` holds.
                let Some(draw_call) = draw_item.kind.draw_call_mut() else {
                    return;
                };

                // A call of another shader (the shader changed under this area, e.g. a theme
                // swap): its slot layout is not the one this `DrawVars` writes. Stale too.
                if draw_call.draw_shader_id != draw_shader_id {
                    return;
                }

                let repeat = inst.instance_count;
                let stride = sh.mapping.instances.total_slots;
                let instances = &mut draw_item.instances.as_mut().unwrap()[inst.instance_offset..];
                let slice = self.as_slice();
                for input in &sh.mapping.instances.inputs {
                    if input.id == id[0] {
                        for j in 0..repeat {
                            for k in 0..input.slots {
                                instances[input.offset + k + j * stride] = slice[input.offset + k];
                            }
                        }
                    }
                }
                draw_call.instance_dirty = true;
                if let Some(pass_id) = draw_list.draw_pass_id {
                        cx.passes[pass_id].paint_dirty = true;
                    }
            }
        }
    }

    pub fn get_instance(&self, cx: &mut Cx, inst: LiveId, value: &mut [f32]) {
        // An immutable inspection can populate the shader cache. Only the
        // original draw has the live fields following its DrawVars.
        let mut probe;
        let vars = if self.draw_shader_id.is_none() && self.can_instance() {
            probe = self.clone();
            probe.ensure_compiled(cx);
            &probe
        } else {
            self
        };
        let Some(id) = vars.draw_shader_id else { return };
        let mapping = &cx.draw_shaders[id.index].mapping;
        if let Some(input) = mapping.instances.find(inst) {
            let data = if input.offset < mapping.dyn_instances.total_slots {
                &vars.dyn_instances[vars.dyn_instance_start..]
            } else {
                self.instance_slice(vars.dyn_instance_start, vars.dyn_instance_slots)
            };
            let n = value.len().min(input.slots);
            value[..n].copy_from_slice(&data[input.offset..input.offset + n]);
        }
    }

    /// Read an instance value from the currently bound draw area (first instance).
    /// Returns `true` when the instance input exists and a value was read.
    pub fn get_instance_on_area(&self, cx: &Cx, inst: LiveId, value: &mut [f32]) -> bool {
        let Some(draw_shader_id) = self.draw_shader_id else {
            return false;
        };
        let Some(area) = self.area.valid_instance(cx) else {
            return false;
        };

        let sh = &cx.draw_shaders[draw_shader_id.index];
        let Some(input) = sh
            .mapping
            .instances
            .inputs
            .iter()
            .find(|input| input.id == inst)
        else {
            return false;
        };
        let Some(draw_list) = cx.draw_lists.checked_index(area.draw_list_id) else {
            return false;
        };
        let Some(draw_item) = draw_list.draw_items.buffer.get(area.draw_item_id) else {
            return false;
        };
        let Some(instances) = draw_item.instances.as_ref() else {
            return false;
        };

        let stride = sh.mapping.instances.total_slots;
        let available = instances.len().saturating_sub(area.instance_offset);
        let max_count = if stride == 0 { 0 } else { available / stride };
        if area.instance_count == 0 || area.instance_count > max_count {
            return false;
        }

        let base = area.instance_offset + input.offset;
        if base + input.slots > instances.len() {
            return false;
        }
        for i in 0..value.len().min(input.slots) {
            value[i] = instances[base + i];
        }
        true
    }

    /// Set a script-declared instance field (`name: instance(..)`) by name
    /// for the next draw. Pending shaders accept writes before reflection
    /// is available. Bound shaders return false for an unknown field.
    pub fn set_dyn_instance(&mut self, cx: &Cx, instance: LiveId, value: &[f32]) -> bool {
        let mut found = false;
        if let Some(draw_shader_id) = self.draw_shader_id {
            let sh = &cx.draw_shaders[draw_shader_id.index];
            for input in &sh.mapping.dyn_instances.inputs {
                let offset = (self.dyn_instances.len() - sh.mapping.dyn_instances.total_slots)
                    + input.offset;
                let slots = input.slots;
                if input.id == instance {
                    for i in 0..value.len().min(slots) {
                        self.dyn_instances[offset + i] = value[i];
                    }
                    found = true;
                }
            }
        } else if let Some(pending) = self.shader_default.as_mut().and_then(|s| s.pending.as_mut()) {
            PendingShader::write(&mut pending.instances, instance, value);
            return true;
        }
        found
    }

    /// [`Self::set_dyn_instance`], saying whether a lane changed: `false` when every lane already
    /// held `value`, or the shader has no such instance.
    ///
    /// A shader that has not compiled has no lanes to compare: there a value counts as changed
    /// unless the same one is already waiting for it.
    pub fn set_dyn_instance_changed(&mut self, cx: &Cx, instance: LiveId, value: &[f32]) -> bool {
        let held = if let Some(id) = self.draw_shader_id {
            let instances = &cx.draw_shaders[id.index].mapping.dyn_instances;
            let start = self.dyn_instances.len() - instances.total_slots;
            instances.inputs.iter().filter(|input| input.id == instance).all(|input| {
                let len = value.len().min(input.slots);
                self.dyn_instances[start + input.offset..][..len] == value[..len]
            })
        } else {
            self.shader_default.as_ref().and_then(|s| s.pending.as_ref()).is_none_or(|pending| {
                pending.instances.iter().any(|(id, held)| *id == instance && held.starts_with(value))
            })
        };
        !held && self.set_dyn_instance(cx, instance, value)
    }

    /// Grow the dyn-uniform block to `floats` lanes (a shader bound, or
    /// swapped in by its id, has that many).
    pub fn fit_dyn_uniforms(&mut self, floats: usize) {
        if self.dyn_uniforms.len() < floats {
            self.dyn_uniforms.resize(floats, 0.0);
        }
    }

    pub fn get_uniform(&self, cx: &mut Cx, uniform: LiveId, value: &mut [f32]) {
        if let Some(draw_shader_id) = self.draw_shader_id {
            let sh = &cx.draw_shaders[draw_shader_id.index];
            if let Some(input) = sh.mapping.dyn_uniforms.find(uniform) {
                for i in 0..value.len().min(input.slots) {
                    value[i] = self.dyn_uniforms.get(input.offset + i).copied().unwrap_or(0.0);
                }
            }
        } else if let Some(src) = self.shader_default.as_ref() {
            let Some(pending) = &src.pending else { return };
            cx.with_vm_of_heap(src.object.heap_key(), &mut |vm| {
                for obj in std::iter::once(&src.object).chain(&pending.default_states) {
                    let v = Self::extract_shader_io_value(vm.heap(), obj.as_object(), uniform, SHADER_IO_DYN_UNIFORM, false);
                    if !v.is_nil() && !v.is_err() {
                        Self::write_value_to_f32_slots(vm.heap(), v, value, 0, value.len(), DrawShaderAttrFormat::Float);
                    }
                }
            });
            if let Some((_, data)) = pending.uniforms.iter().find(|(id, _)| *id == uniform) {
                let n = data.len().min(value.len());
                value[..n].copy_from_slice(&data[..n]);
            }
        }
    }

    pub fn set_uniform(&mut self, cx: &Cx, uniform: LiveId, value: &[f32]) {
        if let Some(draw_shader_id) = self.draw_shader_id {
            let sh = &cx.draw_shaders[draw_shader_id.index];
            self.fit_dyn_uniforms(sh.mapping.dyn_uniforms.total_slots);
            if let Some(input) = sh.mapping.dyn_uniforms.find(uniform) {
                let n = value.len().min(input.slots);
                self.dyn_uniforms[input.offset..input.offset + n].copy_from_slice(&value[..n]);
            }
        } else if let Some(pending) = self.shader_default.as_mut().and_then(|s| s.pending.as_mut()) {
            PendingShader::write(&mut pending.uniforms, uniform, value);
        }
    }

    /// The dyn-uniform block range `(offset, slots)` of one uniform of this
    /// shader, for callers that patch a retained draw call in place.
    pub fn uniform_range(&self, cx: &Cx, uniform: LiveId) -> Option<(usize, usize)> {
        let draw_shader_id = self.draw_shader_id?;
        let sh = &cx.draw_shaders[draw_shader_id.index];
        sh.mapping.dyn_uniforms.find(uniform).map(|input| (input.offset, input.slots))
    }

    /// Sets a uniform value and also updates the draw call on the area if valid.
    /// This is used to update uniforms after drawing has completed.
    pub fn set_uniform_on_area(&mut self, cx: &mut Cx, id: LiveId, value: &[f32]) {
        if let Some(draw_shader_id) = self.draw_shader_id {
            let sh = &cx.draw_shaders[draw_shader_id.index];
            self.fit_dyn_uniforms(sh.mapping.dyn_uniforms.total_slots);

            // Find the uniform input
            if let Some(input) = sh.mapping.dyn_uniforms.find(id) {
                let slots = input.slots.min(value.len());
                let offset = input.offset;

                // Update local dyn_uniforms
                for i in 0..slots {
                    self.dyn_uniforms[offset + i] = value[i];
                }

                // Update the draw call if we have a valid area
                if let Some(inst) = self.area.valid_instance(cx) {
                    let uniforms_gen = cx.next_uniform_gen();
                    let draw_list = &mut cx.draw_lists[inst.draw_list_id];
                    let draw_item = &mut draw_list.draw_items[inst.draw_item_id];
                    // A stale area: the item its instance points at has since become
                // a sub-list or a text run. Nothing to write into; the next
                // draw re-emits the call with the values this `DrawVars` holds.
                let Some(draw_call) = draw_item.kind.draw_call_mut() else {
                    return;
                };

                // A call of another shader (the shader changed under this area, e.g. a theme
                // swap): its slot layout is not the one this `DrawVars` writes. Stale too.
                if draw_call.draw_shader_id != draw_shader_id {
                    return;
                }

                    for i in 0..slots {
                        draw_call.dyn_uniforms[offset + i] = value[i];
                    }
                    draw_call.mark_uniforms_dirty(uniforms_gen);
                    if let Some(pass_id) = draw_list.draw_pass_id {
                        cx.passes[pass_id].paint_dirty = true;
                    }
                }
            }
        } else {
            self.set_uniform(cx, id, value);
        }
    }

    /// Pushes every dyn uniform and texture slot this `DrawVars` holds onto
    /// the retained draw call behind `area`, and marks its pass for repaint.
    /// The whole-block twin of `set_uniform_on_area`: a widget that keeps
    /// its draw lists across frames re-stamps its staging copy per call
    /// (`set_uniform`, `set_texture`) and hands the result over in one
    /// copy, so a camera move touches uniforms only and never the resident
    /// instance buffers. `false` when the area is stale or belongs to
    /// another shader; nothing is written then.
    pub fn update_uniforms_on_area(&self, cx: &mut Cx, area: Area) -> bool {
        let Some(draw_shader_id) = self.draw_shader_id else {
            return false;
        };
        let Some(inst) = area.valid_instance(cx).copied() else {
            return false;
        };
        let uniforms_gen = cx.next_uniform_gen();
        let draw_list = &mut cx.draw_lists[inst.draw_list_id];
        let draw_item = &mut draw_list.draw_items[inst.draw_item_id];
        let Some(draw_call) = draw_item.kind.draw_call_mut() else {
            return false;
        };
        if draw_call.draw_shader_id != draw_shader_id {
            return false;
        }
        crate::draw_list::copy_dyn_uniforms(&mut draw_call.dyn_uniforms, &self.dyn_uniforms);
        draw_call.texture_slots = self.texture_slots.clone();
        draw_call.uniform_buffer_slots = self.uniform_buffer_slots.clone();
        draw_call.mark_uniforms_dirty(uniforms_gen);
        if let Some(pass_id) = draw_list.draw_pass_id {
            cx.passes[pass_id].paint_dirty = true;
        }
        true
    }

    /// Pushes every dyn uniform and texture slot this `DrawVars` holds onto
    /// EVERY retained draw call of this shader in the draw list `list`, and
    /// marks its pass for repaint: the list-wide twin of
    /// `update_uniforms_on_area`, for a batch a widget recorded once and
    /// re-presents under this frame's camera. `false` when no call took it.
    pub fn update_uniforms_on_draw_list(
        &self,
        cx: &mut Cx,
        list: crate::draw_list::DrawListId,
    ) -> bool {
        let Some(draw_shader_id) = self.draw_shader_id else {
            return false;
        };
        let Some(draw_list) = cx.draw_lists.checked_index(list) else {
            return false;
        };
        let pass_id = draw_list.draw_pass_id;
        let uniform_gen = &mut cx.uniform_gen;
        let draw_list = &mut cx.draw_lists[list];
        let mut touched = false;
        for item in 0..draw_list.draw_items.len() {
            let Some(draw_call) = draw_list.draw_items[item].kind.draw_call_mut() else {
                continue;
            };
            if draw_call.draw_shader_id != draw_shader_id {
                continue;
            }
            crate::draw_list::copy_dyn_uniforms(&mut draw_call.dyn_uniforms, &self.dyn_uniforms);
            draw_call.texture_slots = self.texture_slots.clone();
            draw_call.uniform_buffer_slots = self.uniform_buffer_slots.clone();
            draw_call.mark_uniforms_dirty(Cx::next_uniform_gen_from(uniform_gen));
            touched = true;
        }
        if touched {
            if let Some(pass_id) = pass_id {
                cx.passes[pass_id].paint_dirty = true;
            }
        }
        touched
    }

    /// Writes one uniform into every retained draw call of this shader in
    /// `list`. Identical stored bits leave those calls and the pass untouched;
    /// a real change issues a new uniform generation and marks the pass dirty.
    /// A widget whose instances batch into many calls (texture changes split
    /// them) can move its camera between redraws with this: the standing
    /// buffers re-present under fresh uniforms — nothing is rebuilt.
    pub fn set_uniform_on_draw_list(&mut self, cx: &mut Cx, list: Area, id: LiveId, value: &[f32]) {
        let Some(draw_shader_id) = self.draw_shader_id else { return self.set_uniform(cx, id, value) };
        let Some(draw_list_id) = list.draw_list_id() else { return };
        let sh = &cx.draw_shaders[draw_shader_id.index];
        self.fit_dyn_uniforms(sh.mapping.dyn_uniforms.total_slots);
        let Some(input) = sh.mapping.dyn_uniforms.find(id) else { return };
        let slots = input.slots.min(value.len());
        let offset = input.offset;
        for i in 0..slots {
            self.dyn_uniforms[offset + i] = value[i];
        }
        let uniform_gen = &mut cx.uniform_gen;
        let draw_list = &mut cx.draw_lists[draw_list_id];
        let mut touched = false;
        for item in 0..draw_list.draw_items.len() {
            if draw_list.draw_items.set_dyn_uniform(
                item,
                draw_shader_id,
                offset,
                &value[..slots],
                uniform_gen,
            ) {
                touched = true;
            }
        }
        if touched {
            if let Some(pass_id) = draw_list.draw_pass_id {
                cx.passes[pass_id].paint_dirty = true;
            }
        }
    }

    /// Sets an instance value on all instances in the area.
    /// This is used to update instance data after drawing has completed.
    pub fn set_instance_on_area(&mut self, cx: &mut Cx, id: LiveId, value: &[f32]) {
        if let Some(draw_shader_id) = self.draw_shader_id {
            if let Some(inst) = self.area.valid_instance(cx) {
                let sh = &cx.draw_shaders[draw_shader_id.index];

                // Find the instance input
                if let Some(input) = sh.mapping.instances.inputs.iter().find(|i| i.id == id) {
                    let slots = input.slots.min(value.len());
                    let draw_list = &mut cx.draw_lists[inst.draw_list_id];
                    let draw_item = &mut draw_list.draw_items[inst.draw_item_id];
                    // A stale area: the item its instance points at has since become
                // a sub-list or a text run. Nothing to write into; the next
                // draw re-emits the call with the values this `DrawVars` holds.
                let Some(draw_call) = draw_item.kind.draw_call_mut() else {
                    return;
                };

                // A call of another shader (the shader changed under this area, e.g. a theme
                // swap): its slot layout is not the one this `DrawVars` writes. Stale too.
                if draw_call.draw_shader_id != draw_shader_id {
                    return;
                }

                    let stride = sh.mapping.instances.total_slots;
                    let all_instances = draw_item.instances.as_mut().unwrap();

                    // Validate area bounds
                    let available = all_instances.len().saturating_sub(inst.instance_offset);
                    let max_count = available / stride;
                    if inst.instance_count > max_count {
                        crate::log!(
                            "stale: cnt={} max={} redraw={} list_redraw={}",
                            inst.instance_count,
                            max_count,
                            inst.redraw_id,
                            draw_list.redraw_id
                        );
                        return; // Area is stale, skip update
                    }

                    let instances = &mut all_instances[inst.instance_offset..];

                    // Update all instances in this area
                    for j in 0..inst.instance_count {
                        for i in 0..slots {
                            instances[input.offset + i + j * stride] = value[i];
                        }
                    }

                    draw_call.instance_dirty = true;
                    if let Some(pass_id) = draw_list.draw_pass_id {
                        cx.passes[pass_id].paint_dirty = true;
                    }
                }
            }
        }
    }

    fn fill_dyn_instances(
        &mut self,
        cx: &Cx,
        heap: &ScriptHeap,
        io_self: ScriptObject,
        shallow: bool,
    ) {
        if let Some(draw_shader_id) = self.draw_shader_id {
            let mapping = &cx.draw_shaders.shaders[draw_shader_id.index].mapping;
            let base_offset = self.dyn_instances.len() - mapping.dyn_instances.total_slots;

            for input in &mapping.dyn_instances.inputs {
                let slot_offset = base_offset + input.offset;
                let value = Self::extract_shader_io_value(
                    heap,
                    io_self,
                    input.id,
                    SHADER_IO_DYN_INSTANCE,
                    shallow,
                );
                let wrote_slot = !value.is_nil() && !value.is_err();
                if wrote_slot {
                    Self::write_value_to_f32_slots(
                        heap,
                        value,
                        &mut self.dyn_instances,
                        slot_offset,
                        input.slots,
                        input.attr_format,
                    );
                }
            }
        }
    }

    fn fill_dyn_uniforms(
        &mut self,
        cx: &Cx,
        heap: &ScriptHeap,
        io_self: ScriptObject,
        shallow: bool,
    ) {
        if let Some(draw_shader_id) = self.draw_shader_id {
            let mapping = &cx.draw_shaders.shaders[draw_shader_id.index].mapping;
            self.fit_dyn_uniforms(mapping.dyn_uniforms.total_slots);

            for input in &mapping.dyn_uniforms.inputs {
                let value = Self::extract_shader_io_value(
                    heap,
                    io_self,
                    input.id,
                    SHADER_IO_DYN_UNIFORM,
                    shallow,
                );
                if !value.is_nil() && !value.is_err() {
                    Self::write_value_to_f32_slots(
                        heap,
                        value,
                        &mut self.dyn_uniforms,
                        input.offset,
                        input.slots,
                        DrawShaderAttrFormat::Float,
                    );
                }
            }
        }
    }

    fn extract_shader_io_value(
        heap: &ScriptHeap,
        io_self: ScriptObject,
        id: LiveId,
        expected_io_type: ShaderIoType,
        shallow: bool,
    ) -> ScriptValue {
        // For shallow lookups, only check the object's own map (no prototype chain)
        let value = if shallow {
            heap.map_own_value(io_self, id.into()).unwrap_or(NIL)
        } else {
            heap.value(io_self, id.into(), NoTrap)
        };

        // Check if it's a shader IO object with the expected type
        if let Some(value_obj) = value.as_object() {
            if let Some(io_type) = heap.as_shader_io(value_obj) {
                if io_type == expected_io_type {
                    // The value is stored as the prototype
                    return heap.proto(value_obj);
                }
            }
        }

        // Return the value directly
        value
    }

    /// Write a ScriptValue to f32 slots in an output array at the given offset.
    pub fn write_value_to_f32_slots(
        heap: &ScriptHeap,
        value: ScriptValue,
        output: &mut [f32],
        offset: usize,
        slots: usize,
        attr_format: DrawShaderAttrFormat,
    ) {
        // Try f64 first (most common for abstract numbers)
        if let Some(v) = value.as_f64() {
            let v = match attr_format.f32_write_kind() {
                DrawShaderF32WriteKind::Float => v as f32,
                DrawShaderF32WriteKind::UInt => f32::from_bits(v as u32),
                DrawShaderF32WriteKind::SInt => f32::from_bits(v as i32 as u32),
            };
            for i in 0..slots {
                output[offset + i] = v;
            }
            return;
        }

        // Try u40 (common integer format in script)
        if let Some(v) = value.as_u40() {
            let v = match attr_format.f32_write_kind() {
                DrawShaderF32WriteKind::Float => v as f32,
                DrawShaderF32WriteKind::UInt => f32::from_bits(v as u32),
                DrawShaderF32WriteKind::SInt => f32::from_bits(v as i32 as u32),
            };
            for i in 0..slots {
                output[offset + i] = v;
            }
            return;
        }

        // Try f32
        if let Some(v) = value.as_f32() {
            let v = match attr_format.f32_write_kind() {
                DrawShaderF32WriteKind::Float => v,
                DrawShaderF32WriteKind::UInt => f32::from_bits(v as u32),
                DrawShaderF32WriteKind::SInt => f32::from_bits(v as i32 as u32),
            };
            for i in 0..slots {
                output[offset + i] = v;
            }
            return;
        }

        // Try f16
        if let Some(v) = value.as_f16() {
            let v = match attr_format.f32_write_kind() {
                DrawShaderF32WriteKind::Float => v,
                DrawShaderF32WriteKind::UInt => f32::from_bits(v as u32),
                DrawShaderF32WriteKind::SInt => f32::from_bits(v as i32 as u32),
            };
            for i in 0..slots {
                output[offset + i] = v;
            }
            return;
        }

        // Try u32/i32
        if let Some(v) = value.as_u32() {
            let v = match attr_format.f32_write_kind() {
                DrawShaderF32WriteKind::Float => v as f32,
                DrawShaderF32WriteKind::UInt | DrawShaderF32WriteKind::SInt => f32::from_bits(v),
            };
            for i in 0..slots {
                output[offset + i] = v;
            }
            return;
        }
        if let Some(v) = value.as_i32() {
            let v = match attr_format.f32_write_kind() {
                DrawShaderF32WriteKind::Float => v as f32,
                DrawShaderF32WriteKind::UInt | DrawShaderF32WriteKind::SInt => {
                    f32::from_bits(v as u32)
                }
            };
            for i in 0..slots {
                output[offset + i] = v;
            }
            return;
        }

        // Try bool
        if let Some(v) = value.as_bool() {
            let v = match attr_format.f32_write_kind() {
                DrawShaderF32WriteKind::Float => {
                    if v {
                        1.0
                    } else {
                        0.0
                    }
                }
                DrawShaderF32WriteKind::UInt | DrawShaderF32WriteKind::SInt => {
                    f32::from_bits(if v { 1 } else { 0 })
                }
            };
            for i in 0..slots {
                output[offset + i] = v;
            }
            return;
        }

        // Try color (u32 RGBA)
        if let Some(c) = value.as_color() {
            let v = Vec4f::from_u32(c);
            if slots >= 1 {
                output[offset + 0] = v.x;
            }
            if slots >= 2 {
                output[offset + 1] = v.y;
            }
            if slots >= 3 {
                output[offset + 2] = v.z;
            }
            if slots >= 4 {
                output[offset + 3] = v.w;
            }
            return;
        }

        // An animator state's `snap(..)`: an object standing for the value
        // it carries. A state the animator plays is resolved before it gets
        // here, but a state applied as a widget's default (`hover: {default:
        // @down}`) is handed over as written, and a slot that skipped it
        // left the widget in the state before.
        if let Some(obj) = value.as_object() {
            if heap.has_apply_transform(value) {
                let carried = heap.value(obj, id!(value).into(), NoTrap);
                if !carried.is_nil() && !carried.is_err() && carried.as_object() != Some(obj) {
                    Self::write_value_to_f32_slots(heap, carried, output, offset, slots, attr_format);
                    return;
                }
            }
        }

        // Try repr(u32) enum variant objects used by script APIs.
        // These carry the numeric payload in `_repr_u32_enum_value`.
        if let Some(obj) = value.as_object() {
            let enum_value = heap.value(obj, id!(_repr_u32_enum_value).into(), NoTrap);
            if let Some(v) = enum_value.as_f64() {
                let v = match attr_format.f32_write_kind() {
                    DrawShaderF32WriteKind::Float => v as f32,
                    DrawShaderF32WriteKind::UInt => f32::from_bits(v as u32),
                    DrawShaderF32WriteKind::SInt => f32::from_bits(v as i32 as u32),
                };
                for i in 0..slots {
                    output[offset + i] = v;
                }
                return;
            }
            if let Some(v) = enum_value.as_u32() {
                let v = match attr_format.f32_write_kind() {
                    DrawShaderF32WriteKind::Float => v as f32,
                    DrawShaderF32WriteKind::UInt | DrawShaderF32WriteKind::SInt => f32::from_bits(v),
                };
                for i in 0..slots {
                    output[offset + i] = v;
                }
                return;
            }
        }

        // Try pod (Vec2f, Vec3f, Vec4f, etc.)
        if let Some(pod) = value.as_pod() {
            let (pod_type, data) = heap.pod_data(pod);

            match pod_type.ty().kind() {
                crate::makepad_script::pod::ScriptPodTyTag::F32 => {
                    let v = match attr_format.f32_write_kind() {
                        DrawShaderF32WriteKind::Float => f32::from_bits(data[0]),
                        DrawShaderF32WriteKind::UInt => {
                            f32::from_bits(f32::from_bits(data[0]) as u32)
                        }
                        DrawShaderF32WriteKind::SInt => {
                            f32::from_bits(f32::from_bits(data[0]) as i32 as u32)
                        }
                    };
                    for i in 0..slots {
                        output[offset + i] = v;
                    }
                }
                crate::makepad_script::pod::ScriptPodTyTag::F16 => {
                    let v = pod_heap::f16_to_f32(data[0] as u16);
                    let v = match attr_format.f32_write_kind() {
                        DrawShaderF32WriteKind::Float => v,
                        DrawShaderF32WriteKind::UInt => f32::from_bits(v as u32),
                        DrawShaderF32WriteKind::SInt => f32::from_bits(v as i32 as u32),
                    };
                    for i in 0..slots {
                        output[offset + i] = v;
                    }
                }
                crate::makepad_script::pod::ScriptPodTyTag::U32 | crate::makepad_script::pod::ScriptPodTyTag::AtomicU32 => {
                    let v = match attr_format.f32_write_kind() {
                        DrawShaderF32WriteKind::Float => data[0] as f32,
                        DrawShaderF32WriteKind::UInt | DrawShaderF32WriteKind::SInt => {
                            f32::from_bits(data[0])
                        }
                    };
                    for i in 0..slots {
                        output[offset + i] = v;
                    }
                }
                crate::makepad_script::pod::ScriptPodTyTag::I32 | crate::makepad_script::pod::ScriptPodTyTag::AtomicI32 => {
                    let v = match attr_format.f32_write_kind() {
                        DrawShaderF32WriteKind::Float => data[0] as i32 as f32,
                        DrawShaderF32WriteKind::UInt | DrawShaderF32WriteKind::SInt => {
                            f32::from_bits(data[0])
                        }
                    };
                    for i in 0..slots {
                        output[offset + i] = v;
                    }
                }
                crate::makepad_script::pod::ScriptPodTyTag::Bool => {
                    let v = match attr_format.f32_write_kind() {
                        DrawShaderF32WriteKind::Float => {
                            if data[0] != 0 {
                                1.0
                            } else {
                                0.0
                            }
                        }
                        DrawShaderF32WriteKind::UInt | DrawShaderF32WriteKind::SInt => {
                            f32::from_bits(if data[0] != 0 { 1 } else { 0 })
                        }
                    };
                    for i in 0..slots {
                        output[offset + i] = v;
                    }
                }
                crate::makepad_script::pod::ScriptPodTyTag::Vec => {
                    let vec_ty = pod_type.ty().as_vec().unwrap();
                    let dims = vec_ty.dims();
                    match vec_ty {
                        ScriptPodVec::Vec2f | ScriptPodVec::Vec3f | ScriptPodVec::Vec4f => {
                            for i in 0..dims.min(slots) {
                                output[offset + i] = f32::from_bits(data[i]);
                            }
                        }
                        ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => {
                            for i in 0..dims.min(slots) {
                                if i & 1 == 1 {
                                    output[offset + i] =
                                        pod_heap::f16_to_f32((data[i >> 1] >> 16) as u16);
                                } else {
                                    output[offset + i] = pod_heap::f16_to_f32(data[i >> 1] as u16);
                                }
                            }
                        }
                        ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => {
                            for i in 0..dims.min(slots) {
                                output[offset + i] = match attr_format.f32_write_kind() {
                                    DrawShaderF32WriteKind::Float => data[i] as f32,
                                    DrawShaderF32WriteKind::UInt | DrawShaderF32WriteKind::SInt => {
                                        f32::from_bits(data[i])
                                    }
                                };
                            }
                        }
                        ScriptPodVec::Vec2i | ScriptPodVec::Vec3i | ScriptPodVec::Vec4i => {
                            for i in 0..dims.min(slots) {
                                output[offset + i] = match attr_format.f32_write_kind() {
                                    DrawShaderF32WriteKind::Float => data[i] as i32 as f32,
                                    DrawShaderF32WriteKind::UInt | DrawShaderF32WriteKind::SInt => {
                                        f32::from_bits(data[i])
                                    }
                                };
                            }
                        }
                        ScriptPodVec::Vec2b | ScriptPodVec::Vec3b | ScriptPodVec::Vec4b => {
                            for i in 0..dims.min(slots) {
                                output[offset + i] = match attr_format.f32_write_kind() {
                                    DrawShaderF32WriteKind::Float => {
                                        if data[i] != 0 {
                                            1.0
                                        } else {
                                            0.0
                                        }
                                    }
                                    DrawShaderF32WriteKind::UInt | DrawShaderF32WriteKind::SInt => {
                                        f32::from_bits(if data[i] != 0 { 1 } else { 0 })
                                    }
                                };
                            }
                        }
                    }
                }
                crate::makepad_script::pod::ScriptPodTyTag::Mat => {
                    let mat_ty = pod_type.ty().as_mat().unwrap();
                    // Matrices are stored as f32 arrays (column-major order)
                    let dim = mat_ty.dim();
                    for i in 0..dim.min(slots) {
                        output[offset + i] = f32::from_bits(data[i]);
                    }
                }
                _ => {
                    // For other pod types, default to 0
                    for i in 0..slots {
                        output[offset + i] = 0.0;
                    }
                }
            }
            return;
        }

        // Default: fill with zeros
        for i in 0..slots {
            output[offset + i] = 0.0;
        }
    }

    /// Bind a RAM hit, or return the keys the compiler needs on a miss.
    pub(crate) fn bind_cached_shader(&mut self, vm: &mut ScriptVm, obj: ScriptObject) -> Option<(LiveId, Option<GeometryId>)> {
        let key = (vm.heap_key(), obj);
        let (id, geometry) = if let Some(&cached) = vm.host.cx().draw_shaders.cache_object_id_to_shader.get(&key) {
            #[cfg(not(target_arch = "wasm32"))]
            { vm.host.cx_mut().draw_shaders.compile_stats.object_hits += 1; }
            cached
        } else {
            let geometry = Self::object_geometry(vm, obj);
            let hash = crate::makepad_script::shader_compile::shader_functions_hash(vm.heap(), vm.bx.code_ref(), obj);
            let Some(id) = vm.host.cx().draw_shaders.fn_cached(vm.bx.code_ref(), hash) else {
                return Some((hash, geometry));
            };
            let shaders = &mut vm.host.cx_mut().draw_shaders;
            #[cfg(not(target_arch = "wasm32"))]
            { shaders.compile_stats.function_hits += 1; }
            shaders.cache_object_id_to_shader.insert(key, (id, geometry));
            (id, geometry)
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            vm.host.cx_mut().draw_shaders.compile_stats.compile_calls += 1;
            crate::startup_acc("shader ram hits", 0.0);
        }
        self.finalize_cached_shader(vm, id, geometry);
        None
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn compile_shader(&mut self, vm: &mut ScriptVm, _apply: &Apply, value: ScriptValue) {
        if let Some(io_self) = value.as_object() {
            let Some((fnhash, geometry_id)) = self.bind_cached_shader(vm, io_self) else { return };
            let heap_key = vm.heap_key();
            let pipe = DrawVars::pipeline_state_hash(vm.heap(), io_self);
            // A WebGPU page draws WGSL, compiled without the const table; a WebGL2 page GLSL.
            let webgpu = vm.host.cx().os.gpu_backend == crate::os::web::to_wasm::WebGpuBackend::WebGpu;
            let const_table = !webgpu && vm.host.cx().shader_const_table_mode();
            // A shader pack entry binds the shader without a compile: its GLSL or its WGSL.
            if !vm.host.cx().draw_shaders.packs.is_empty() || cfg!(makepad_precompiled_shaders) {
                let key = crate::makepad_script::shader_pack::shader_pack_key(vm, io_self, const_table);
                let lookup = vm.host.cx().draw_shaders.packs.lookup(key);
                match lookup.entry() {
                    Some(entry) if !webgpu => {
                        let desc = entry.to_desc(vm.heap(), io_self);
                        let code = CxDrawShaderCode::Separate { vertex: entry.vertex().to_owned(), fragment: entry.fragment().to_owned() };
                        self.register_compiled_shader(vm, io_self, code, &desc, (heap_key, geometry_id), (fnhash, None), pipe);
                        return;
                    }
                    Some(entry) => match entry.wgsl() {
                        Some(wgsl) => {
                            let desc = entry.to_wgsl_desc(vm.heap(), io_self);
                            // Recorded without `f16`: any WebGPU device runs it.
                            let layout = crate::os::web::WgslShaderLayout {
                                uses_f16: false,
                                texture_binding_base: wgsl.texture_binding_base,
                                geometry_slots: wgsl.geometry_slots as usize,
                                instance_slots: wgsl.instance_slots as usize,
                                bindings: wgsl.bindings.clone(),
                            };
                            let code = wgsl.code.clone();
                            self.register_wgsl_shader(vm, io_self, code, layout, &desc, (heap_key, geometry_id), (fnhash, None), pipe);
                            return;
                        }
                        None => {
                            Self::log_shader_pack_miss(vm, io_self, key, true);
                            #[cfg(makepad_precompiled_shaders)]
                            return;
                        }
                    },
                    None => {
                        Self::log_shader_pack_miss(vm, io_self, key, false);
                        #[cfg(makepad_precompiled_shaders)]
                        return;
                    }
                }
            }

            #[cfg(not(makepad_precompiled_shaders))]
            {
                if webgpu {
                    self.compile_wgsl(vm, io_self, (heap_key, geometry_id), fnhash, pipe);
                    return;
                }
                let Some((output, code)) = Self::compile_glsl(vm, io_self, const_table) else {
                    return;
                };
                let desc = DrawShaderDesc::from_output(vm.heap(), &output);
                let reached = crate::draw_shader::FnCachedShader::reached(vm, &output);
                self.register_compiled_shader(vm, io_self, code, &desc, (heap_key, geometry_id), (fnhash, Some(reached)), pipe);
            }
        }
    }

    /// A shader the shader pack does not hold (the collect run never applied
    /// it: a widget that creates it from data needs a `scan:` entry), or holds
    /// without the WGSL a WebGPU page draws (`without_wgsl`: the collect run
    /// warned why): say which, and where it is written. Without a compiler it
    /// is not drawn; with one it is compiled now. Once per shader object.
    #[cfg(target_arch = "wasm32")]
    fn log_shader_pack_miss(vm: &ScriptVm, io_self: ScriptObject, key: u64, without_wgsl: bool) {
        let name = vm.heap()
            .object_type_name_in_chain(io_self)
            .map(|id| format!("{}", id))
            .unwrap_or_else(|| format!("<script object {}>", io_self.index()));
        let at = [id!(fragment), id!(pixel), id!(vertex)]
            .iter()
            .find_map(|m| match vm.object_method(io_self, *m).as_object() {
                Some(f) => match vm.heap().fn_script_ip(f) {
                    Some(ip) => vm.ip_to_loc(ip).map(|loc| loc.to_string()),
                    _ => None,
                },
                None => None,
            })
            .unwrap_or_else(|| "unknown".to_string());
        let (what, fix) = match without_wgsl {
            true => ("no WGSL in", "The collect run warned why it has none"),
            false => ("not in", "Add the widget that creates it to a `scan:` list"),
        };
        #[cfg(makepad_precompiled_shaders)]
        {
            crate::shader_error::note(format!("{name}: {what} the shader pack"));
            crate::error!(
                "{} pack: draw shader '{}' ({}, key {:016x}); this build has no shader compiler: it will NOT be drawn. {}",
                what,
                name,
                at,
                key,
                fix
            );
        }
        #[cfg(not(makepad_precompiled_shaders))]
        crate::log!(
            "{} pack: draw shader '{}' ({}, key {:016x}), compiled at run time. {}",
            what,
            name,
            at,
            key,
            fix
        );
    }

    /// The GLSL ES 3.0 compile of a draw shader: the web backend's code, as
    /// the web build runs it and a shader pack recording repeats it. `None`
    /// (logged) when the shader does not compile.
    #[cfg(not(all(target_arch = "wasm32", makepad_precompiled_shaders)))]
    pub(crate) fn compile_glsl(
        vm: &mut ScriptVm,
        io_self: ScriptObject,
        const_table: bool,
    ) -> Option<(CompiledShader, CxDrawShaderCode)> {
        let opts = crate::makepad_script::shader_compile::ShaderCompileOptions::new(ShaderBackend::Glsl, const_table, false, true, false);
        let output = crate::makepad_script::shader_compile::compile_shader(vm, io_self, &opts);
        if output.has_errors() {
            Self::log_shader_compile_failure(vm, io_self, &output);
            return None;
        }
        output.warn_inline_size(vm, io_self);
        let view = output.view();
        let (vertex, fragment) = (view.glsl_vertex.to_owned(), view.glsl_fragment.to_owned());
        Some((output, CxDrawShaderCode::Separate { vertex, fragment }))
    }

    /// The WGSL compile of a draw shader for a WebGPU page: its module and bindings
    /// (`WgslShaderLayout`), mapped by the reflection of the same IR. Logged when it does not
    /// compile. WebXR pages draw with WebGL2, so the module has no XR variant.
    #[cfg(all(target_arch = "wasm32", not(makepad_precompiled_shaders)))]
    fn compile_wgsl(
        &mut self,
        vm: &mut ScriptVm,
        io_self: ScriptObject,
        keys: (usize, Option<GeometryId>),
        fnhash: LiveId,
        pipe: LiveId,
    ) {
        let allow_f16 = vm.host.cx().os.gpu_caps.shader_f16;
        let (output, source) = match crate::makepad_script::shader_pack::compile_webgpu_draw_shader(vm, io_self, allow_f16) {
            Ok(compiled) => compiled,
            Err(report) => {
                Self::log_shader_compile_report(vm, io_self, &report);
                return;
            }
        };
        let desc = DrawShaderDesc::from_output(vm.heap(), &output);
        let reached = crate::draw_shader::FnCachedShader::reached(vm, &output);
        let layout = crate::os::web::WgslShaderLayout {
            uses_f16: source.uses_f16,
            texture_binding_base: source.texture_binding_base,
            geometry_slots: source.geometry_slots,
            instance_slots: source.instance_slots,
            bindings: source.bindings,
        };
        self.register_wgsl_shader(vm, io_self, source.wgsl, layout, &desc, keys, (fnhash, Some(reached)), pipe);
    }

    /// Bind a WGSL draw shader (compiled, or a shader pack's) as
    /// [`Self::register_compiled_shader`] does, with the bindings its WebGPU
    /// pipeline takes.
    #[cfg(target_arch = "wasm32")]
    #[allow(clippy::too_many_arguments)]
    fn register_wgsl_shader(
        &mut self,
        vm: &mut ScriptVm,
        io_self: ScriptObject,
        wgsl: String,
        layout: crate::os::web::WgslShaderLayout,
        desc: &DrawShaderDesc,
        keys: (usize, Option<GeometryId>),
        reached: (LiveId, Option<(Box<[crate::makepad_script::value::ScriptIp]>, u64)>),
        pipe: LiveId,
    ) {
        let registered = vm.host.cx().draw_shaders.shaders.len();
        self.register_compiled_shader(vm, io_self, CxDrawShaderCode::Combined { code: wgsl }, desc, keys, reached, pipe);
        // a new draw shader takes the next index; one of the same code already has its layout
        let cx = vm.host.cx_mut();
        if cx.draw_shaders.shaders.len() > registered {
            cx.os.set_wgsl_layout(registered, layout);
        }
    }

    /// Bind a compiled (or shader pack) draw shader: reuse the shader of the
    /// same code and pipeline state, or build its mapping and register it.
    #[cfg(target_arch = "wasm32")]
    #[allow(clippy::too_many_arguments)]
    fn register_compiled_shader(
        &mut self,
        vm: &mut ScriptVm,
        io_self: ScriptObject,
        code: CxDrawShaderCode,
        desc: &DrawShaderDesc,
        (heap_key, geometry_id): (usize, Option<GeometryId>),
        (fnhash, reached): (LiveId, Option<(Box<[crate::makepad_script::value::ScriptIp]>, u64)>),
        pipe: LiveId,
    ) {
        {
            let cx = vm.host.cx();
            if let Some(shader_id) = cx.draw_shaders.code_hit(&CxDrawShaderKey::Source(code.clone()), pipe, desc.table_consts()) {
                let cx = vm.host.cx_mut();
                cx.draw_shaders
                    .cache_object_id_to_shader
                    .insert((heap_key, io_self), (shader_id, geometry_id));
                cx.draw_shaders
                    .cache_functions_to_shader
                    .insert(fnhash, crate::draw_shader::FnCachedShader { shader: shader_id, reached });
                self.finalize_cached_shader(vm, shader_id, geometry_id);
                return;
            }
        }

        let source = vm.new_object_ref(io_self);
        let mut mapping = CxDrawShaderMapping::from_desc(source, code.clone(), vm, desc);
        mapping.fill_scope_uniforms_buffer(vm.heap(), &vm.trap());

        if !self.bind_dyn_instances(vm, io_self, &mapping) {
            return;
        }
        self.fit_dyn_uniforms(mapping.dyn_uniforms.total_slots);

        // The shader's type name, for GPU diagnostics (`gpu.shaders`).
        let debug_id = vm.heap().object_type_name_in_chain(io_self).unwrap_or(LiveId(0));
        let cx = vm.host.cx_mut();
        mapping.scope_uniforms_gen = cx.next_uniform_gen();
        let index = cx.draw_shaders.shaders.len();
        cx.draw_shaders.shaders.push(CxDrawShader {
            debug_id,
            pipeline_id: None,
            mapping,
            options: self.options.clone(),
        });

        let shader_id = DrawShaderId { index };
        cx.draw_shaders
            .cache_object_id_to_shader
            .insert((heap_key, io_self), (shader_id, geometry_id));
        cx.draw_shaders
            .cache_functions_to_shader
            .insert(fnhash, crate::draw_shader::FnCachedShader { shader: shader_id, reached });
        cx.draw_shaders.cache_code_to_shader.insert((CxDrawShaderKey::Source(code), pipe), shader_id);
        cx.draw_shaders.compile_set.insert(index);

        self.draw_shader_id = Some(shader_id);
        self.geometry_id = geometry_id;
    }

    /// The geometry the vertex buffer of the shader object `io_self` names
    /// (a heap walk, no compile): the object's own, which a cached shader of
    /// the same functions or code, compiled for another object, does not know.
    pub fn object_geometry(vm: &mut ScriptVm, io_self: ScriptObject) -> Option<GeometryId> {
        let vb_obj = Self::find_vertex_buffer_object(vm.heap(), io_self)?;
        let handle = vm.value_trap(vb_obj, id!(buffer)).as_handle()?;
        vm.heap().handle_ref::<crate::geometry::Geometry>(handle).map(|g| g.geometry_id())
    }

    /// The vertex-buffer marker object on the shader object's prototype
    /// chain, if it has one (a heap walk, no compile).
    pub fn find_vertex_buffer_object(heap: &ScriptHeap, io_self: ScriptObject) -> Option<ScriptObject> {
        let mut current = Some(io_self);
        while let Some(obj) = current {
            if let Some(found) = heap.map_entries(obj).into_iter().find_map(|e| {
                let value = e.value;
                let value_obj = value.as_object()?;
                (heap.as_shader_io(value_obj) == Some(SHADER_IO_VERTEX_BUFFER)).then_some(value_obj)
            }) {
                return Some(found);
            }
            current = heap.proto(obj).as_object();
        }
        None
    }

    /// The shader's pipeline state as a hash: its `color_format` and
    /// `blend_op` declarations, which the backends bake into its pipelines,
    /// so two shaders of one code but another state never share an entry.
    pub fn pipeline_state_hash(heap: &ScriptHeap, obj: ScriptObject) -> LiveId {
        let mut hash = LiveId(LiveId::SEED);
        for key in [id!(color_format), id!(blend_op)] {
            hash = hash.id_append(key);
            if let Some(v) = heap.value(obj, key.into(), NoTrap).as_id() {
                hash = hash.id_append(v);
            }
        }
        if heap.value(obj, id!(precise_math).into(), NoTrap).as_bool() == Some(true) {
            hash = hash.id_append(id!(precise_math));
        }
        hash
    }

    /// Point this draw's dyn instance window at a newly compiled shader's
    /// fields (the script-declared `name: instance(..)` values, set by name
    /// with [`Self::set_dyn_instance`]). A shader declaring more of them
    /// than a draw holds ([`DRAW_CALL_DYN_INSTANCES`] floats) fails like a
    /// compile error: reported, never registered, not drawn.
    pub fn bind_dyn_instances(&mut self, vm: &ScriptVm, io_self: ScriptObject, mapping: &CxDrawShaderMapping) -> bool {
        let total = mapping.dyn_instances.total_slots;
        if total > self.dyn_instances.len() {
            let name = vm.heap()
                .object_type_name_in_chain(io_self)
                .map(|id| format!("{}", id))
                .unwrap_or_else(|| format!("<script object {}>", io_self.index()));
            let names: Vec<String> = mapping.dyn_instances.inputs.iter().map(|i| format!("{} ({})", i.id, i.slots)).collect();
            let report = format!(
                "{name}: its instance fields take {total} floats, more than the {} a draw holds: {}",
                self.dyn_instances.len(),
                names.join(", ")
            );
            crate::shader_error::note(report.clone());
            crate::error!("draw shader {report}; it will NOT be drawn");
            return false;
        }
        self.dyn_instance_start = self.dyn_instances.len() - total;
        self.dyn_instance_slots = mapping.instances.total_slots;
        true
    }

    /// The script-declared instance fields of this draw's shader (name,
    /// offset, floats): what [`Self::set_dyn_instance`] can set.
    pub fn dyn_instance_inputs<'a>(&self, cx: &'a Cx) -> &'a [DrawShaderInput] {
        match self.draw_shader_id {
            Some(id) => &cx.draw_shaders.shaders[id.index].mapping.dyn_instances.inputs,
            None => &[],
        }
    }

    /// Bind a cached shader to this draw: its instance and uniform windows,
    /// and `geometry_id`, the draw object's own (`Self::object_geometry`).
    pub fn finalize_cached_shader(&mut self, vm: &mut ScriptVm, shader_id: DrawShaderId, geometry_id: Option<GeometryId>) {
        let cx = vm.host.cx();
        let mapping = &cx.draw_shaders.shaders[shader_id.index].mapping;

        // A registered shader's dyn instances fit (`bind_dyn_instances`).
        self.dyn_instance_start = self.dyn_instances.len() - mapping.dyn_instances.total_slots;
        self.dyn_instance_slots = mapping.instances.total_slots;
        let floats = mapping.dyn_uniforms.total_slots;
        self.fit_dyn_uniforms(floats);

        // Set draw_shader on self
        self.draw_shader_id = Some(shader_id);

        self.geometry_id = geometry_id;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        area::InstanceArea,
        draw_list::{CxDrawCall, CxDrawKind, DrawList},
    };

    #[cfg(not(target_arch = "wasm32"))]
    const LAZY: &str = r#"
use mod.pod.*
use mod.math.*
use mod.shader
{
    depth_write: false
    time_fps: 24.0
    geom: shader.vertex_buffer(vec2f, nil)
    gain: shader.uniform(0.5)
    tint: shader.instance(vec4(1.0, 0.5, 0.25, 1.0))
    vertex_pos: shader.vertex_position(vec4f)
    pixel: shader.fragment_output(0, vec4f)
    vertex: fn() { self.vertex_pos = vec4(self.geom, 0.0, 1.0) }
    fragment: fn() { self.pixel = self.tint * self.gain }
}
"#;

    #[cfg(not(target_arch = "wasm32"))]
    fn lazy_vars(cx: &mut Cx, source: &str) -> DrawVars {
        cx.with_vm(|vm| {
            let value = vm.eval(ScriptMod::new("", "", "lazy", 0, 0, source, &[]));
            assert!(value.is_object());
            DrawVars::script_from_value(vm, value)
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn texture_lookup_resolves_a_pending_shader_once() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let source = LAZY.replace("gain: shader.uniform", "image: shader.texture_2d(float)\n    gain: shader.uniform")
            .replace("self.tint * self.gain", "self.image.sample(vec2(0.5, 0.5)) * self.tint * self.gain");
        let mut vars = lazy_vars(&mut cx, &source);
        assert!(vars.draw_shader_id.is_none());
        assert_eq!(vars.texture_slot(&mut cx, id!(image)), Some(0));
        assert_eq!(vars.texture_slot(&mut cx, id!(other)), None);
        assert_eq!(cx.hal_shader_compile_stats().frontend_compiles, 1);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn undrawn_shader_is_lazy_and_replays_prefix_writes_once() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut vars = lazy_vars(&mut cx, LAZY);
        let mut twin = vars.clone();
        let mut reapplied = vars.clone();
        reapplied.set_uniform(&cx, id!(gain), &[0.9]);
        assert!(vars.can_instance() && vars.draw_shader_id.is_none());
        assert!(!vars.options.depth_write);
        assert_eq!(vars.options.time_fps, 24.0);
        let mut gain = [0.0];
        vars.get_uniform(&mut cx, id!(gain), &mut gain);
        assert_eq!(gain, [0.5]);
        vars.set_uniform(&cx, id!(gain), &[0.2]);
        vars.set_uniform(&cx, id!(gain), &[0.8]);
        vars.get_uniform(&mut cx, id!(gain), &mut gain);
        assert_eq!(gain, [0.8]);
        assert!(vars.set_dyn_instance(&cx, id!(tint), &[0.2, 0.3]));
        assert!(vars.set_dyn_instance(&cx, id!(tint), &[0.4]));
        assert_eq!(cx.hal_shader_compile_stats().frontend_compiles, 0);
        cx.with_vm(|vm| vm.gc());
        vars.ensure_shader_ready(&mut cx);
        assert!(vars.draw_shader_id.is_some());
        assert_eq!(vars.own_shader_id, vars.draw_shader_id);
        let mut gain = [0.0];
        let mut tint = [0.0; 4];
        vars.get_uniform(&mut cx, id!(gain), &mut gain);
        vars.get_instance(&mut cx, id!(tint), &mut tint);
        assert_eq!(gain, [0.8]);
        assert_eq!(tint, [0.4, 0.3, 0.25, 1.0]);
        vars.ensure_shader_ready(&mut cx);
        twin.ensure_compiled(&mut cx);
        twin.get_uniform(&mut cx, id!(gain), &mut gain);
        assert_eq!(gain, [0.5]);
        assert_eq!(twin.draw_shader_id, vars.draw_shader_id);
        let stats = cx.hal_shader_compile_stats();
        assert_eq!((stats.frontend_compiles, stats.object_hits), (1, 1));
        cx.with_vm(|vm| {
            let obj = reapplied.shader_default.as_ref().unwrap().object.as_object();
            reapplied.script_apply(vm, &Apply::ScriptReapply, &mut Scope::empty(), obj.into());
        });
        assert_eq!(reapplied.draw_shader_id, vars.draw_shader_id);
        reapplied.get_uniform(&mut cx, id!(gain), &mut gain);
        assert_eq!(gain, [0.9]);
    }

    /// An animator's state applied before the first draw is there once the shader compiles, in
    /// order with the setters, and a re-apply of the object drops it.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_state_applied_to_a_pending_shader_survives_its_compile() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let gain_of = |cx: &mut Cx, vars: &DrawVars| {
            let mut gain = [0.0];
            vars.get_uniform(cx, id!(gain), &mut gain);
            gain[0]
        };
        let mut vars = lazy_vars(&mut cx, LAZY);
        cx.with_vm(|vm| {
            let state = vm.eval(ScriptMod::new("", "", "state", 0, 0, "{gain: 0.75 tint: #f00}", &[]));
            vars.script_apply(vm, &Apply::Default(0), &mut Scope::empty(), state);
        });
        assert!(vars.draw_shader_id.is_none(), "a state compiles nothing");
        assert_eq!(gain_of(&mut cx, &vars), 0.75);
        let mut set = vars.clone();
        set.set_uniform_on_area(&mut cx, id!(gain), &[0.25]);
        let mut set_on_list = vars.clone();
        set_on_list.set_uniform_on_draw_list(&mut cx, Area::Empty, id!(gain), &[0.125]);
        let mut reapplied = vars.clone();
        cx.with_vm(|vm| {
            let obj = reapplied.shader_default.as_ref().unwrap().object.as_object();
            reapplied.script_apply(vm, &Apply::ScriptReapply, &mut Scope::empty(), obj.into());
            vm.gc();
        });
        for (mut vars, gain, tint) in [
            (vars, 0.75, [1.0, 0.0, 0.0, 1.0]),
            (set, 0.25, [1.0, 0.0, 0.0, 1.0]),
            (set_on_list, 0.125, [1.0, 0.0, 0.0, 1.0]),
            (reapplied, 0.5, [1.0, 0.5, 0.25, 1.0]),
        ] {
            vars.ensure_shader_ready(&mut cx);
            assert!(vars.draw_shader_id.is_some());
            assert_eq!(gain_of(&mut cx, &vars), gain);
            let mut drawn = [0.0; 4];
            vars.get_instance(&mut cx, id!(tint), &mut drawn);
            assert_eq!(drawn, tint);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn lazy_shader_reload_switches_and_compile_errors_are_reported() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut vars = lazy_vars(&mut cx, LAZY);
        vars.ensure_compiled(&mut cx);
        let first = vars.draw_shader_id.unwrap();
        cx.reload_generation += 1;
        cx.with_vm(|vm| {
            let changed = LAZY.replace("self.tint * self.gain", "self.tint + self.tint");
            let value = vm.eval(ScriptMod::new("", "", "changed", 0, 0, &changed, &[]));
            vars.script_apply(vm, &Apply::Reload, &mut Scope::empty(), value);
            vars.script_apply(vm, &Apply::Reload, &mut Scope::empty(), value);
        });
        assert_ne!(vars.draw_shader_id.unwrap(), first);
        assert_eq!(cx.live_shader_switches().len(), 1);
        assert_eq!(cx.live_shader_switches()[0].1, 1);

        let broken = LAZY.replace("self.tint * self.gain", "self.missing_tint");
        let mut vars = lazy_vars(&mut cx, &broken);
        assert!(vars.can_instance() && vars.draw_shader_id.is_none());
        vars.ensure_compiled(&mut cx);
        assert!(!vars.can_instance());
        let error = crate::shader_error::take().expect("failed shader surfaced");
        assert!(error.contains("missing_tint"), "{error}");
        let count = cx.hal_shader_compile_stats().frontend_compiles;
        vars.ensure_compiled(&mut cx);
        assert_eq!(cx.hal_shader_compile_stats().frontend_compiles, count);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn animation_and_eval_resolve_pending_shaders_in_the_active_vm() {
        for apply in [Apply::Animate, Apply::Eval] {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let mut vars = lazy_vars(&mut cx, LAZY);
            cx.with_vm(|vm| {
                let value = vm.eval(ScriptMod::new("", "", "patch", 0, 0, "{gain: 0.75}", &[]));
                vars.script_apply(vm, &apply, &mut Scope::empty(), value);
            });
            assert!(vars.draw_shader_id.is_some());
            let mut gain = [0.0];
            vars.get_uniform(&mut cx, id!(gain), &mut gain);
            assert_eq!(gain, [0.75]);
        }
    }

    #[test]
    fn splash_cull_mode_parses_none_back_front() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            let mut vars = DrawVars::script_new(vm);
            for (source, expected) in [
                ("{}", CullMode::None),
                ("{cull_mode: @Back}", CullMode::Back),
                ("{}", CullMode::Back),
                ("{cull_mode: @None}", CullMode::None),
                ("{cull_mode: @Front}", CullMode::Front),
                ("{cull_mode: @Bogus}", CullMode::None),
            ] {
                let value = vm.eval(ScriptMod::new("", "", "cull_mode", 0, 0, source, &[]));
                assert!(value.is_object(), "{source}");
                vars.script_apply(vm, &Apply::Default(0), &mut Scope::empty(), value);
                assert_eq!(vars.options.cull_mode, expected, "{source}");
            }
        });
    }

    /// A registered shader whose dyn-uniform block is `slots` floats: one
    /// uniform `id` at offset `slots - 4`.
    fn shader_with_uniform(cx: &mut Cx, id: LiveId, slots: usize) -> DrawShaderId {
        let desc = crate::makepad_script::shader_reflection::DrawShaderDesc::default();
        let mut mapping = cx.with_vm(|vm| {
            CxDrawShaderMapping::from_desc(
                ScriptObjectRef::default(),
                CxDrawShaderCode::Combined { code: String::new() },
                vm,
                &desc,
            )
        });
        mapping.dyn_uniforms.push_placed(DrawShaderInput {
            id,
            offset: slots - 4,
            slots: 4,
            attr_format: DrawShaderAttrFormat::F32x1,
            byte_offset: (slots - 4) * 4,
            byte_size: 16,
        });
        mapping.dyn_uniforms.total_slots = slots;
        let index = cx.draw_shaders.shaders.len();
        cx.draw_shaders.shaders.push(CxDrawShader {
            debug_id: id,
            pipeline_id: None,
            mapping,
            options: Default::default(),
        });
        DrawShaderId { index }
    }

    /// A theme swap re-registers a widget's shader with a larger dyn-uniform
    /// block while the area still points at the draw call of the old shader.
    /// Writes through that area are stale (the next draw re-emits the call);
    /// they must not index the old call's smaller block.
    #[test]
    fn area_writes_skip_a_draw_call_of_another_shader() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let old = shader_with_uniform(&mut cx, id!(old_u), 4);
        let new = shader_with_uniform(&mut cx, id!(new_u), 8);
        let list = DrawList::new(&mut cx);
        let redraw_id = cx.draw_lists[list.id()].redraw_id;
        let item = cx.draw_lists[list.id()].draw_items.push_item(
            1,
            CxDrawKind::DrawCall(CxDrawCall {
                draw_shader_id: old,
                options: Default::default(),
                append_group_id: 0,
                total_instance_slots: 0,
                draw_call_uniforms: Default::default(),
                geometry_id: None,
                dyn_uniforms: vec![0.0; 4],
                #[cfg(not(target_arch = "wasm32"))]
                storage_buffers: Vec::new(),
                texture_slots: Default::default(),
                uniform_buffer_slots: Default::default(),
                instance_dirty: false,
                uniforms_dirty: false,
                uniforms_gen: 0,
                turtle_depth: 0.0,
                pick_id: 0,
            }),
        );
        item.instances = Some(Default::default());
        let area = Area::Instance(InstanceArea {
            draw_list_id: list.id(),
            draw_item_id: 0,
            instance_offset: 0,
            instance_count: 1,
            redraw_id,
        });
        let mut vars = DrawVars {
            area,
            dyn_instance_start: 0,
            dyn_instance_slots: 0,
            options: Default::default(),
            append_group_id: 0,
            draw_shader_id: Some(new),
            own_shader_id: None,
            geometry_id: None,
            shader_gen: 0,
            shader_default: None,
            dyn_uniforms: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            storage_buffers: Vec::new(),
            texture_slots: Default::default(),
            uniform_buffer_slots: Default::default(),
            dyn_instances_pad: Default::default(),
            dyn_instances: [0.0; DRAW_CALL_DYN_INSTANCES],
        };
        vars.set_uniform_on_area(&mut cx, id!(new_u), &[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(&vars.dyn_uniforms[4..8], &[1.0, 2.0, 3.0, 4.0]);
        let call = cx.draw_lists[list.id()].draw_items[0].draw_call().unwrap();
        assert_eq!(call.dyn_uniforms, vec![0.0; 4], "the old call is left for the next draw");
        assert!(!call.uniforms_dirty);
    }

    /// A shader rebuilt for an object held outside the reloaded tree keeps the holder's data
    /// only while what it binds by position means the same inputs: a dyn instance or uniform
    /// added moves nothing the holder set, a texture or a struct field of its own does.
    #[test]
    fn a_rebuild_refuses_a_shader_whose_positional_inputs_moved() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let input = |id: LiveId, offset: usize, slots: usize| DrawShaderInput {
            id,
            offset,
            slots,
            attr_format: DrawShaderAttrFormat::F32x1,
            byte_offset: offset * 4,
            byte_size: slots * 4,
        };
        // dyn instances first, then the struct's fields (`fields`: id and slots), and textures
        let mut mapping = |dyn_slots: usize, fields: &[(LiveId, usize)], textures: &[LiveId]| {
            let desc = crate::makepad_script::shader_reflection::DrawShaderDesc::default();
            let mut m = cx.with_vm(|vm| CxDrawShaderMapping::from_desc(ScriptObjectRef::default(), CxDrawShaderCode::Combined { code: String::new() }, vm, &desc));
            if dyn_slots > 0 {
                m.dyn_instances.push_placed(input(id!(color), 0, dyn_slots));
                m.instances.push_placed(input(id!(color), 0, dyn_slots));
            }
            m.dyn_instances.total_slots = dyn_slots;
            let mut at = dyn_slots;
            for &(id, slots) in fields {
                m.instances.push_placed(input(id, at, slots));
                at += slots;
            }
            m.instances.total_slots = at;
            m.textures = textures.iter().map(|&id| DrawShaderTextureInput { id, tex_type: crate::makepad_script::shader::TextureType::Texture2d }).collect();
            m
        };
        let base = mapping(4, &[(id!(rect_pos), 2), (id!(rect_size), 2)], &[id!(aux_tex)]);
        let same = mapping(4, &[(id!(rect_pos), 2), (id!(rect_size), 2)], &[id!(aux_tex)]);
        let more_dyn = mapping(8, &[(id!(rect_pos), 2), (id!(rect_size), 2)], &[id!(aux_tex)]);
        let texture_first = mapping(4, &[(id!(rect_pos), 2), (id!(rect_size), 2)], &[id!(env_tex), id!(aux_tex)]);
        let field_moved = mapping(4, &[(id!(rect_size), 2), (id!(rect_pos), 2)], &[id!(aux_tex)]);
        assert_eq!(DrawVars::bound_by_position_changed(&base, &same), None);
        assert_eq!(DrawVars::bound_by_position_changed(&base, &more_dyn), None);
        assert_eq!(DrawVars::bound_by_position_changed(&base, &texture_first), Some("textures"));
        assert_eq!(DrawVars::bound_by_position_changed(&base, &field_moved), Some("instance fields"));
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl DrawVars {
    pub fn set_storage_buffer(&mut self, name: LiveId, buffer: &crate::GpuBuffer) {
        if let Some(slot) = self.storage_buffers.iter_mut().find(|b| b.0 == name) { slot.1 = buffer.clone(); }
        else { self.storage_buffers.push((name, buffer.clone())); }
    }
}

impl Cx {
    /// Writes one uniform, by name, into every retained draw call in `list` and the lists it
    /// holds whose shader declares it, whatever the shader. Identical stored bits leave a call
    /// untouched; a real change issues a new uniform generation and marks its pass dirty.
    /// Whether any call changed.
    pub fn set_uniform_in_draw_lists(&mut self, list: crate::draw_list::DrawListId, id: LiveId, value: &[f32]) -> bool {
        let mut lists = vec![list];
        let mut any = false;
        while let Some(l) = lists.pop() {
            let mut touched = false;
            for item in 0..self.draw_lists[l].draw_items.len() {
                let kind = &self.draw_lists[l].draw_items[item].kind;
                if let Some(sub) = kind.sub_list() {
                    lists.push(sub);
                    continue;
                }
                let Some(shader) = kind.draw_call().map(|c| c.draw_shader_id) else { continue };
                let Some(input) = self.draw_shaders[shader.index].mapping.dyn_uniforms.find(id) else { continue };
                let (offset, slots) = (input.offset, input.slots.min(value.len()));
                let uniform_gen = &mut self.uniform_gen;
                touched |= self.draw_lists[l].draw_items.set_dyn_uniform(item, shader, offset, &value[..slots], uniform_gen);
            }
            if touched {
                if let Some(pass) = self.draw_lists[l].draw_pass_id {
                    self.passes[pass].paint_dirty = true;
                }
            }
            any |= touched;
        }
        any
    }
}
