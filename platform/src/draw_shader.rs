#[cfg(target_arch = "wasm32")]
use crate::os::web::CxOsDrawShader;
use {
    crate::{
        cx::Cx,
        draw_vars::{DrawVars, DRAW_CALL_UNIFORM_BUFFER_SLOTS},
        geometry::{Geometry, GeometryId},
        makepad_live_id::*,
        makepad_script::heap::ScriptHeap,
        makepad_script::makepad_shader::FnReturnFacts,
        makepad_script::pod::{ScriptPodTy, ScriptPodVec},
        makepad_script::shader::*,
        makepad_script::shader_reflection::DrawShaderDesc,
        makepad_script::literal::{LiteralOrigin, LiteralReach, LiteralSite, LiteralValue},
        makepad_script::value::{ScriptIp, ScriptObject, ScriptPodType},
        makepad_script::NoTrap,
        makepad_script::ScriptVm,
        makepad_script::ScriptObjectRef,
    },
    std::{
        collections::BTreeSet,
        collections::HashMap,
        ops::{Index, IndexMut},
    },
};

// Re-export UniformBufferBindings for use in other modules
pub use makepad_script::shader::UniformBufferBindings;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CullMode {
    #[default]
    None = 0,
    Back = 1,
    Front = 2,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CxDrawShaderOptions {
    pub draw_call_group: LiveId,
    pub debug_id: Option<LiveId>,
    pub depth_write: bool,
    /// Strict greater-than depth test for occluded-surface overlays; default is less-equal.
    pub depth_test_greater: bool,
    /// Enable the shader's [`DrawShaderBlendOp`] for this draw call. `false`
    /// replaces the destination, alpha included. Formats other than default
    /// BGRA8 write raw unless the shader declares `blend_op: @Add` (see
    /// [`DrawShaderColorFormat::blends`]). Add requires a blendable target;
    /// unsupported targets fail the pipeline instead of writing raw.
    /// Honoured per draw call through the HAL's `Draw::BLEND` flag, or the
    /// WebGL blend state. Over/Max retain their backend-specific eligibility.
    pub alpha_blend: bool,
    pub cull_mode: CullMode,
    /// How many times a second a shader that animates from `draw_pass.time` needs its pass repainted,
    /// or 0 to repaint it every frame. A small or slow animation looks the same at far fewer frames.
    pub time_fps: f64,
    /// Scissor rectangle (x, y, width, height) in target pixels, row 0 at
    /// the top; `None` = the whole target. Fragments outside are dropped
    /// before shading, which a `discard` cannot do: a pass that renders
    /// several tiles of one target (the sun's shadow cascades) confines
    /// each draw to its tile with it. Honoured by Metal and Vulkan; the
    /// other backends ignore it, so a draw must stay correct without it.
    pub scissor: Option<[u32; 4]>,
}

impl Default for CxDrawShaderOptions {
    fn default() -> Self {
        Self {
            draw_call_group: LiveId(0),
            debug_id: None,
            depth_write: true,
            depth_test_greater: false,
            alpha_blend: true,
            cull_mode: CullMode::None,
            time_fps: 0.0,
            scissor: None,
        }
    }
}

impl CxDrawShaderOptions {
    /*
    pub fn from_ptr(cx: &Cx, draw_shader_ptr: DrawShaderPtr) -> Self {
        let live_registry_cp = cx.live_registry.clone();
        let live_registry = live_registry_cp.borrow();
        let doc = live_registry.ptr_to_doc(draw_shader_ptr.0);
        let mut ret = Self::default();
        // copy in per-instance settings from the DSL
        let mut node_iter = doc.nodes.first_child(draw_shader_ptr.node_index());
        while let Some(node_index) = node_iter {
            let node = &doc.nodes[node_index];
            match node.id {
                id!(draw_call_group) => if let LiveValue::Id(id) = node.value {
                    ret.draw_call_group = id;
                }
                id!(debug_id) => if let LiveValue::Id(id) = node.value {
                    ret.debug_id = Some(id);
                }
                _ => ()
            }
            node_iter = doc.nodes.next_child(node_index);
        }
        ret
    }*/

    pub fn _appendable_drawcall(&self, other: &Self) -> bool {
        self == other
    }
}

/// A shader cached by its draw object's own functions and fields (`shader_functions_hash`). The
/// functions its compile reached beyond those (a helper fn in another module) are not in that
/// key: `reached` names their bodies with what their code was (`shader_reached_key`), and the
/// shader stands for a later object with that key while that code is the same: a design re-run
/// that gave one of those bodies new text compiles again. (None: not known, a shader pack's
/// entry, which a design re-run drops.)
pub struct FnCachedShader {
    pub shader: DrawShaderId,
    pub reached: Option<(Box<[ScriptIp]>, u64)>,
}

impl FnCachedShader {
    /// What a compile reached: its bodies, and their code now.
    #[cfg(not(all(target_arch = "wasm32", makepad_precompiled_shaders)))]
    pub fn reached(vm: &ScriptVm, output: &crate::makepad_script::shader_compile::CompiledShader) -> (Box<[ScriptIp]>, u64) {
        let mut ips = Vec::new();
        output.reached_bodies_into(vm.heap(), &mut crate::makepad_script::object_heap::ScriptIpsOut::new(&mut ips));
        let key = crate::makepad_script::shader_compile::shader_reached_key(vm.bx.code_ref(), &ips);
        (ips.into_boxed_slice(), key)
    }
}

/*
#[derive(Default)]
pub struct CxDrawShaderItem {
    pub draw_shader_id: usize,
    pub options: CxDrawShaderOptions
}*/

/// What making a context's draw shaders cost: the draw objects that asked for one, those the
/// in-RAM caches answered, and the compiles behind the rest, each with its count and wall time
/// on the HAL's clock: the Splash frontend (parse, types, IR and the shader's MSL, GLSL or HLSL
/// text) and the backend payload of the HAL's dialect (SPIR-V, or the GPU binary of a compiler
/// a backend registered). A driver's own compile of a `PipelineCreate` runs HAL-side and is
/// not in it. The HAL path counts; the web counts nothing. `Display` is one summary line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HalShaderCompileStats {
    /// Draw objects that asked for a shader (`DrawVars::compile_shader`).
    pub compile_calls: u64,
    /// Answered by the object cache: the same draw object again.
    pub object_hits: u64,
    /// Answered by the function cache: another object of the same functions and fields.
    pub function_hits: u64,
    /// Answered by the generated-code cache after a frontend compile: other functions whose
    /// text came out the same, so no backend compile.
    pub code_hits: u64,
    /// Frontend compiles, the in-place recompiles of a sampler clamp or backend change
    /// included, and their time.
    pub frontend_compiles: u64,
    pub frontend_ns: u64,
    /// Backend payload compiles (SPIR-V, a registered dialect's compiler) and their time.
    pub backend_compiles: u64,
    pub backend_ns: u64,
}

impl HalShaderCompileStats {
    /// The calls the in-RAM caches answered: the object and function caches before any
    /// compile, the code cache after the frontend's.
    pub fn ram_cache_hits(&self) -> u64 {
        self.object_hits + self.function_hits + self.code_hits
    }
}

impl std::fmt::Display for HalShaderCompileStats {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let ms = |ns: u64| ns as f64 / 1e6;
        write!(f, "shaders: calls={} ram_hits={} (object={} functions={} code={}) frontend={}({:.2}ms) backend={}({:.2}ms)",
            self.compile_calls, self.ram_cache_hits(), self.object_hits, self.function_hits, self.code_hits,
            self.frontend_compiles, ms(self.frontend_ns), self.backend_compiles, ms(self.backend_ns))
    }
}

#[derive(Default)]
pub struct CxDrawShaders {
    pub shaders: Vec<CxDrawShader>,
    #[cfg(target_arch = "wasm32")]
    pub os_shaders: Vec<CxOsDrawShader>,
    pub compile_set: BTreeSet<usize>,
    /// Explicit const-table mode override; None = decide from the
    /// environment / remote bridge (see `Cx::shader_const_table_mode`).
    pub const_table_mode: Option<bool>,
    /// The context's draw sampler clamp. The default is 16.
    max_sampler_anisotropy: Option<u8>,
    #[cfg(not(target_arch = "wasm32"))]
    sampler_rebuild_pending: bool,

    pub cache_object_reuse_epoch_seen: u64,
    /// Keyed by (heap key, object): an isolate's objects share index space
    /// with the app heap's and must never hit its entries. Each object keeps
    /// its own geometry beside the shader: objects of the same functions
    /// share one shader over different geometries.
    pub cache_object_id_to_shader: HashMap<(usize, ScriptObject), (DrawShaderId, Option<GeometryId>)>,
    pub cache_functions_to_shader: LiveIdMap<LiveId, FnCachedShader>,
    /// Keyed by the generated code and the pipeline state
    /// (`DrawVars::pipeline_state_hash`): one code with another colour
    /// format or blend op is another shader.
    // Every lookup hashes whole generated shader sources, so use a fast hasher.
    pub cache_code_to_shader: HashMap<(CxDrawShaderKey, LiveId), DrawShaderId, foldhash::fast::RandomState>,
    /// Installed shader packs and, on native, a recording
    /// ([`crate::shader_pack`]).
    pub packs: crate::makepad_script::shader_pack::ShaderPacks,
    /// What making this context's draw shaders cost (`Cx::hal_shader_compile_stats`).
    pub(crate) compile_stats: HalShaderCompileStats,
    //pub ptr_to_item: HashMap<DrawShaderPtr, CxDrawShaderItem>,
    //pub fingerprints: Vec<DrawShaderFingerprint>,
    //pub error_set: HashSet<DrawShaderPtr>,
    // pub error_fingerprints: Vec<Vec<LiveNode >>,
}

impl CxDrawShaders {
    pub fn reset_for_live_reload(&mut self) {
        self.cache_object_id_to_shader.clear();
        self.cache_functions_to_shader.clear();
    }

    /// After a design re-run (a `script_mod!` edit): its draw objects are new objects, so the
    /// object-keyed cache goes. The function-keyed cache stays: its keys are the functions'
    /// content (their module's text and their place in it, `fn_content_key`) and the fields'
    /// kinds and types, and an entry stands only while the code its compile reached is the same
    /// (`FnCachedShader`), so a draw object the edit left alone gets the shader it had, and only
    /// the edited modules' shaders generate their code again.
    pub fn reset_for_design_rerun(&mut self) {
        self.cache_object_id_to_shader.clear();
        self.cache_functions_to_shader.retain(|_, e| e.reached.is_some());
    }

    /// The shader cached for draw objects with these functions and fields
    /// (`shader_functions_hash`), while the code its compile reached is the same.
    pub fn fn_cached(&self, code: &crate::makepad_script::vm::ScriptCode, fnhash: LiveId) -> Option<DrawShaderId> {
        let e = self.cache_functions_to_shader.get(&fnhash)?;
        match &e.reached {
            Some((ips, key)) => (crate::makepad_script::shader_compile::shader_reached_key(code, ips) == *key).then_some(e.shader),
            None => Some(e.shader),
        }
    }
}

impl Cx {
    /// What making this context's draw shaders has cost since it was made or last taken.
    pub fn hal_shader_compile_stats(&self) -> HalShaderCompileStats {
        self.draw_shaders.compile_stats
    }

    /// The stats so far, counting again from zero: a host's measure of one stretch (a boot).
    pub fn take_hal_shader_compile_stats(&mut self) -> HalShaderCompileStats {
        std::mem::take(&mut self.draw_shaders.compile_stats)
    }

    pub fn max_sampler_anisotropy(&self) -> u8 {
        self.draw_shaders.max_sampler_anisotropy.unwrap_or(16)
    }

    /// Limit draw samplers to 1–16 anisotropic samples. Returns the number of
    /// native programs rebuilt in place. A held VM defers that work to the
    /// next frame. On wasm this only records the value.
    pub fn set_max_sampler_anisotropy(&mut self, n: u8) -> usize {
        let clamp = n.clamp(1, 16);
        if self.max_sampler_anisotropy() == clamp {
            return 0;
        }
        self.draw_shaders.max_sampler_anisotropy = Some(clamp);
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.is_script_vm_held() {
                self.draw_shaders.sampler_rebuild_pending = self.draw_shaders.shaders.iter()
                    .any(|shader| shader.mapping.anisotropic_clamp.is_some_and(|old| old != clamp));
                if self.draw_shaders.sampler_rebuild_pending {
                    self.redraw_all();
                }
                return 0;
            }
            self.draw_shaders.sampler_rebuild_pending = false;
            let rebuilt = self.rebuild_anisotropic_shaders(clamp);
            if rebuilt > 0 {
                self.redraw_all();
            }
            rebuilt
        }
        #[cfg(target_arch = "wasm32")]
        { 0 }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn apply_pending_sampler_rebuild(&mut self) {
        if self.draw_shaders.sampler_rebuild_pending {
            if self.is_script_vm_held() {
                self.redraw_all();
                return;
            }
            self.draw_shaders.sampler_rebuild_pending = false;
            self.rebuild_anisotropic_shaders(self.max_sampler_anisotropy());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn replace_shader_mapping(&mut self, id: DrawShaderId, pipe: LiveId, mut mapping: CxDrawShaderMapping) {
        mapping.scope_uniforms_gen = self.next_uniform_gen();
        let shaders = &mut self.draw_shaders;
        let shader = &mut shaders.shaders[id.index];
        let old = std::mem::replace(&mut shader.mapping, mapping);
        let old_key = (old.cache_key(), pipe);
        if shaders.cache_code_to_shader.get(&old_key) == Some(&id) {
            shaders.cache_code_to_shader.remove(&old_key);
        }
        shaders.cache_code_to_shader.insert((shader.mapping.cache_key(), pipe), id);
        shader.pipeline_id = None;
        shaders.compile_set.insert(id.index);
    }

    /// The return facts for the unique function with this key name. An unknown shader,
    /// a prebuilt shader, a missing function or an overloaded name yields `None`.
    pub fn draw_shader_return_facts(
        &self,
        shader: DrawShaderId,
        key_name: LiveId,
    ) -> Option<&FnReturnFacts> {
        let mapping = &self.draw_shaders.shaders.get(shader.index)?.mapping;
        let mut matches = mapping.return_facts.iter().filter(|f| f.key_name == key_name);
        let facts = matches.next()?;
        matches.next().is_none().then_some(facts)
    }

    /// Whether draw shaders compile with the constant table: annotated float
    /// literals in fn bodies become hot-patchable scope-uniform slots
    /// instead of folded code. Explicit `set_shader_const_table_mode` wins;
    /// else `MAKEPAD_SHADER_CONST_TABLE=1|0`; else on exactly when the
    /// remote bridge (the tweaker's channel) is active. Off, codegen is
    /// byte-identical to a build without the feature.
    pub fn shader_const_table_mode(&self) -> bool {
        if let Some(on) = self.draw_shaders.const_table_mode {
            return on;
        }
        match std::env::var("MAKEPAD_SHADER_CONST_TABLE").as_deref() {
            Ok("1") | Ok("true") | Ok("on") => true,
            Ok("0") | Ok("false") | Ok("off") => false,
            _ => crate::remote::requested(),
        }
    }

    /// Force the const-table mode. Takes effect for shaders compiled from
    /// now on: the shader caches are dropped so a re-applied draw object
    /// recompiles, but a DrawVars holding a compiled shader keeps it until
    /// it is re-applied (live edit / script reapply).
    pub fn set_shader_const_table_mode(&mut self, on: bool) {
        if self.draw_shaders.const_table_mode == Some(on) {
            return;
        }
        self.draw_shaders.const_table_mode = Some(on);
        self.draw_shaders.reset_for_live_reload();
        self.draw_shaders.cache_code_to_shader.clear();
    }

    /// The hot-patchable constants of a compiled shader (empty when it was
    /// compiled with the table off or has no annotated literals).
    pub fn shader_const_table(&self, shader_id: DrawShaderId) -> &[DrawShaderTableConst] {
        match self.draw_shaders.shaders.get(shader_id.index) {
            Some(sh) => &sh.mapping.table_consts,
            None => &[],
        }
    }

    /// Hot-patch one table constant: the new value reaches the GPU on the
    /// next frame through the scope-uniform buffer — no recompile, and the
    /// shader source is untouched. Every draw sharing this compiled shader
    /// changes together. Returns false for an unknown shader or index.
    pub fn shader_const_patch(&mut self, shader_id: DrawShaderId, index: usize, value: f32) -> bool {
        let uniforms_gen = self.next_uniform_gen();
        let Some(sh) = self.draw_shaders.shaders.get_mut(shader_id.index) else {
            return false;
        };
        if !sh.mapping.patch_table_const(index, value, uniforms_gen) {
            return false;
        }
        self.redraw_all();
        true
    }

    /// Put one table constant back to the literal in the source.
    pub fn shader_const_reset(&mut self, shader_id: DrawShaderId, index: usize) -> bool {
        let initial = match self
            .draw_shaders
            .shaders
            .get(shader_id.index)
            .and_then(|sh| sh.mapping.table_consts.get(index))
        {
            Some(tc) => tc.initial,
            None => return false,
        };
        self.shader_const_patch(shader_id, index, initial)
    }

    /// Edit mode's literal-site map for the files `edited` (the names their
    /// compiled copies' origins give, see [`Self::set_literal_source`];
    /// none = off). On, every float and colour literal a compiled text
    /// copies from an edited file lands somewhere [`Self::patch_literal`]
    /// reaches: shaders read it from a uniform slot, kernels from a hidden
    /// parameter, a running program's VM from its code and what load
    /// stored it in (see [`makepad_script::literal`]). A literal-only edit of
    /// the source then compiles to the same program text (the GPU program
    /// is reused). Off (the default, and for shipped or web playback)
    /// literals fold and compiled code is byte-identical to a build without
    /// the map. Takes effect for what compiles from now on.
    pub fn set_live_literals(&mut self, edited: Vec<String>) {
        if !crate::makepad_script::literal::set_edited(edited) {
            return;
        }
        self.draw_shaders.reset_for_live_reload();
        self.draw_shaders.cache_code_to_shader.clear();
    }

    pub fn live_literals_on(&self) -> bool {
        crate::makepad_script::literal::edit_mode()
    }

    /// Name the rows of compiled text `module` (a `ScriptMod::file`, a
    /// kernel's name) that are copies of an edited file: its literals there
    /// compile live. Replaces what was registered under that name; an empty
    /// list removes it. A host that compiles text copied out of a document
    /// (a layer's shader fn, a pass) registers its origins just before.
    pub fn set_literal_source(&mut self, module: &str, origins: Vec<LiteralOrigin>) {
        // The same text compiled where it now sits names other sites: the
        // function-keyed caches would hand back the old ones.
        if crate::makepad_script::literal::set_source(module, origins) && self.live_literals_on() {
            self.draw_shaders.reset_for_live_reload();
        }
    }

    /// Set the literal at `site` to `value` everywhere it landed, for the
    /// next frame: every compiled shader slot made from it, and every
    /// registered sink (kernel parameters, a running program's VM). What it
    /// reached, and whether a reload is still needed (the literal also fed
    /// a value computed while the program loaded).
    pub fn patch_literal(&mut self, site: &LiteralSite, value: LiteralValue) -> LiteralReach {
        let uniforms_gen = self.next_uniform_gen();
        let mut wrote = 0;
        for sh in self.draw_shaders.shaders.iter_mut() {
            if !sh.mapping.table_consts.is_empty() {
                wrote += sh.mapping.patch_literal(site, value, uniforms_gen);
            }
        }
        let mut reach = crate::makepad_script::literal::patch_sinks(site, value);
        reach.set_places(reach.places() + wrote);
        if self.draw_shaders.shaders.iter().any(|sh| sh.mapping.folded_sites.contains(site)) {
            reach.add_reload("compiled into a shader as a constant (an integer)");
        }
        if reach.places() > 0 {
            self.redraw_all();
        }
        reach
    }

    /// Every live literal site the compiled shaders hold, with its value
    /// now (an editor's or a test's view of what patches will reach).
    pub fn shader_literal_sites(&self) -> Vec<(DrawShaderId, LiteralSite, LiteralValue)> {
        let mut out = Vec::new();
        for (index, sh) in self.draw_shaders.shaders.iter().enumerate() {
            for tc in &sh.mapping.table_consts {
                let Some(site) = &tc.site else { continue };
                let value = match tc.color {
                    Some(c) => LiteralValue::color(c),
                    None => LiteralValue::number(if tc.negated { -tc.value } else { tc.value } as f64),
                };
                out.push((DrawShaderId { index }, site.clone(), value));
            }
        }
        out
    }
}

impl CxDrawShaders {
    /// The shader compiled before from the same code, when it can stand
    /// for this compile. A table constant's value is the shader's own (a
    /// live literal compiles to the same text whatever it says), so a
    /// compile whose table holds other values or sites is a shader of its
    /// own: it gets its own mapping, and the backend reuses the GPU
    /// program by its source.
    pub fn code_hit(&self, code: &CxDrawShaderKey, pipe: LiveId, table: &[ShaderTableConst]) -> Option<DrawShaderId> {
        let id = *self.cache_code_to_shader.get(&(code.clone(), pipe))?;
        let have = &self.shaders.get(id.index)?.mapping.table_consts;
        let same = have.len() == table.len()
            && have.iter().zip(table).all(|(h, t)| {
                h.initial == t.value() as f32 && h.initial_color == t.color() && h.site.as_ref() == t.site() && h.doc == t.doc()
            });
        same.then_some(id)
    }
}

impl Index<usize> for CxDrawShaders {
    type Output = CxDrawShader;
    fn index(&self, index: usize) -> &Self::Output {
        &self.shaders[index]
    }
}

impl IndexMut<usize> for CxDrawShaders {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        &mut self.shaders[index]
    }
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub struct DrawShaderId {
    pub index: usize,
    //pub draw_shader_ptr: DrawShaderPtr
}

impl DrawShaderId {
    pub fn false_compare_check(&self) -> u64 {
        (self.index as u64) << 32 //| self.draw_shader_ptr.0.index as u64
    }
}

pub struct CxDrawShader {
    pub debug_id: LiveId,
    pub pipeline_id: Option<usize>,
    pub mapping: CxDrawShaderMapping,
    /// The draw state of the object it was made for, as its pipelines are built ahead of a draw.
    pub options: CxDrawShaderOptions,
}

#[derive(Clone, Debug)]
pub struct DrawShaderInputs {
    pub inputs: Vec<DrawShaderInput>,
    pub packing_method: DrawShaderInputPacking,
    /// f32-lane count. For the all-F32xN case this is also `stride_bytes / 4`.
    pub total_slots: usize,
    /// Packed byte stride. Equals `total_slots * 4` whenever every input is F32xN.
    pub stride_bytes: usize,
    max_byte_align: usize,
    /// Each input's index by id, built as the inputs are placed: a uniform write by id is one
    /// probe, not a scan of every input (`find`).
    by_id: LiveIdMap<LiveId, u32>,
}

#[derive(Clone, Copy, Debug)]
pub enum DrawShaderInputPacking {
    Attribute,
    UniformsGLSLTight,
    UniformsGLSL140,
    #[allow(dead_code)]
    UniformsHLSL,
    #[allow(dead_code)]
    UniformsMetal,
}

/// Physical vertex/instance fetch format. The existing f32 path is the `F32xN`
/// case of this enum; compact formats convert to `vec2f`/`vec4f` at fetch.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawShaderAttrFormat {
    F32x1,
    F32x2,
    F32x3,
    F32x4,
    F16x2,
    F16x4,
    U16x2,
    I16x2,
    U16x2Norm,
    I16x2Norm,
    U8x4Norm,
    I8x4Norm,
    U32x1,
    I32x1,
}

#[allow(non_upper_case_globals)]
impl DrawShaderAttrFormat {
    /// Old three-variant names kept as aliases so remaining matches compile.
    pub const Float: Self = Self::F32x1;
    pub const UInt: Self = Self::U32x1;
    pub const SInt: Self = Self::I32x1;
}

impl Default for DrawShaderAttrFormat {
    fn default() -> Self {
        Self::F32x1
    }
}

impl DrawShaderAttrFormat {
    pub fn from_slots_f32(slots: usize) -> Self {
        match slots {
            1 => Self::F32x1,
            2 => Self::F32x2,
            3 => Self::F32x3,
            _ => Self::F32x4,
        }
    }

    pub fn is_f32_lane(self) -> bool {
        matches!(self, Self::F32x1 | Self::F32x2 | Self::F32x3 | Self::F32x4)
    }

    pub fn is_compact(self) -> bool {
        !self.is_f32_lane() && !matches!(self, Self::U32x1 | Self::I32x1)
    }

    /// Integer vertexAttribIPointer / DXGI *_UINT/SINT (not normalized).
    pub fn is_integer_fetch(self) -> bool {
        matches!(self, Self::U32x1 | Self::I32x1)
    }

    pub fn byte_align(self) -> usize {
        match self {
            Self::U8x4Norm | Self::I8x4Norm => 1,
            Self::F16x2
            | Self::F16x4
            | Self::U16x2
            | Self::I16x2
            | Self::U16x2Norm
            | Self::I16x2Norm => 2,
            _ => 4,
        }
    }

    pub fn byte_size(self) -> usize {
        match self {
            Self::F32x1 | Self::U32x1 | Self::I32x1 => 4,
            Self::F32x2 => 8,
            Self::F32x3 => 12,
            Self::F32x4 => 16,
            Self::F16x2
            | Self::U16x2
            | Self::I16x2
            | Self::U16x2Norm
            | Self::I16x2Norm
            | Self::U8x4Norm
            | Self::I8x4Norm => 4,
            Self::F16x4 => 8,
        }
    }

    pub fn component_count(self) -> usize {
        match self {
            Self::F32x1 | Self::U32x1 | Self::I32x1 => 1,
            Self::F32x2
            | Self::F16x2
            | Self::U16x2
            | Self::I16x2
            | Self::U16x2Norm
            | Self::I16x2Norm => 2,
            Self::F32x3 => 3,
            Self::F32x4 | Self::F16x4 | Self::U8x4Norm | Self::I8x4Norm => 4,
        }
    }

    pub fn logical_slots(self) -> usize {
        self.component_count()
    }

    pub fn is_normalized(self) -> bool {
        matches!(
            self,
            Self::U16x2Norm | Self::I16x2Norm | Self::U8x4Norm | Self::I8x4Norm
        )
    }

    /// WebGL/OpenGL type token: FLOAT=0, HALF_FLOAT=1, UNSIGNED_SHORT=2,
    /// SHORT=3, UNSIGNED_BYTE=4, BYTE=5, UNSIGNED_INT=6, INT=7.
    pub fn decode_to_f32(self, bytes: &[u8]) -> [f32; 4] {
        fn f16(b: &[u8], i: usize) -> f32 {
            if i + 1 >= b.len() {
                return 0.0;
            }
            crate::f16_bits_to_f32(u16::from_le_bytes([b[i], b[i + 1]]))
        }
        fn u16v(b: &[u8], i: usize) -> u16 {
            if i + 1 >= b.len() {
                return 0;
            }
            u16::from_le_bytes([b[i], b[i + 1]])
        }
        fn i16v(b: &[u8], i: usize) -> i16 {
            if i + 1 >= b.len() {
                return 0;
            }
            i16::from_le_bytes([b[i], b[i + 1]])
        }
        match self {
            Self::F32x1 | Self::F32x2 | Self::F32x3 | Self::F32x4 => {
                let n = self.component_count();
                let mut out = [0.0f32; 4];
                for i in 0..n {
                    let o = i * 4;
                    if o + 3 < bytes.len() {
                        out[i] = f32::from_le_bytes([
                            bytes[o],
                            bytes[o + 1],
                            bytes[o + 2],
                            bytes[o + 3],
                        ]);
                    }
                }
                out
            }
            Self::F16x2 => [f16(bytes, 0), f16(bytes, 2), 0.0, 0.0],
            Self::F16x4 => [f16(bytes, 0), f16(bytes, 2), f16(bytes, 4), f16(bytes, 6)],
            Self::U16x2 => [u16v(bytes, 0) as f32, u16v(bytes, 2) as f32, 0.0, 0.0],
            Self::I16x2 => [i16v(bytes, 0) as f32, i16v(bytes, 2) as f32, 0.0, 0.0],
            Self::U16x2Norm => [
                u16v(bytes, 0) as f32 / 65535.0,
                u16v(bytes, 2) as f32 / 65535.0,
                0.0,
                0.0,
            ],
            Self::I16x2Norm => [
                (i16v(bytes, 0) as f32 / 32767.0).max(-1.0),
                (i16v(bytes, 2) as f32 / 32767.0).max(-1.0),
                0.0,
                0.0,
            ],
            Self::U8x4Norm => {
                let b = |i| bytes.get(i).copied().unwrap_or(0) as f32 / 255.0;
                [b(0), b(1), b(2), b(3)]
            }
            Self::I8x4Norm => {
                let b = |i| {
                    (bytes.get(i).copied().unwrap_or(0) as i8 as f32 / 127.0).max(-1.0)
                };
                [b(0), b(1), b(2), b(3)]
            }
            Self::U32x1 => {
                if bytes.len() >= 4 {
                    [f32::from_bits(u32::from_le_bytes([
                        bytes[0], bytes[1], bytes[2], bytes[3],
                    ])), 0.0, 0.0, 0.0]
                } else {
                    [0.0; 4]
                }
            }
            Self::I32x1 => {
                if bytes.len() >= 4 {
                    [f32::from_bits(i32::from_le_bytes([
                        bytes[0], bytes[1], bytes[2], bytes[3],
                    ]) as u32), 0.0, 0.0, 0.0]
                } else {
                    [0.0; 4]
                }
            }
        }
    }

    pub fn gl_type_code(self) -> u32 {
        match self {
            Self::F32x1 | Self::F32x2 | Self::F32x3 | Self::F32x4 => 0,
            Self::F16x2 | Self::F16x4 => 1,
            Self::U16x2 | Self::U16x2Norm => 2,
            Self::I16x2 | Self::I16x2Norm => 3,
            Self::U8x4Norm => 4,
            Self::I8x4Norm => 5,
            Self::U32x1 => 6,
            Self::I32x1 => 7,
        }
    }

    /// Kind used by the f32 instance/uniform write path (bit-cast ints).
    pub fn f32_write_kind(self) -> DrawShaderF32WriteKind {
        match self {
            Self::U32x1 => DrawShaderF32WriteKind::UInt,
            Self::I32x1 => DrawShaderF32WriteKind::SInt,
            _ => DrawShaderF32WriteKind::Float,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawShaderF32WriteKind {
    Float,
    UInt,
    SInt,
}

#[derive(Clone, Debug)]
pub struct DrawShaderInput {
    pub id: LiveId,
    /// f32-lane offset. For all-F32 inputs this is `byte_offset / 4`.
    pub offset: usize,
    pub slots: usize,
    pub attr_format: DrawShaderAttrFormat,
    pub byte_offset: usize,
    pub byte_size: usize,
}

fn uniform_packing() -> DrawShaderInputPacking {
    #[cfg(any(target_arch = "wasm32"))]
    {
        return DrawShaderInputPacking::UniformsGLSL140;
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        return DrawShaderInputPacking::UniformsGLSL140;
    }

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
    {
        return DrawShaderInputPacking::UniformsMetal;
    }

    #[cfg(target_os = "windows")]
    {
        return DrawShaderInputPacking::UniformsHLSL;
    }
}

impl DrawShaderInputs {
    pub fn new(packing_method: DrawShaderInputPacking) -> Self {
        Self {
            inputs: Vec::new(),
            packing_method,
            total_slots: 0,
            stride_bytes: 0,
            max_byte_align: 1,
            by_id: LiveIdMap::default(),
        }
    }

    /// The input of this id (the first, if a layout repeats one).
    #[inline]
    pub fn find(&self, id: LiveId) -> Option<&DrawShaderInput> {
        self.by_id.get(&id).and_then(|index| self.inputs.get(*index as usize))
    }

    /// Place an input whose offsets the caller computed.
    pub fn push_placed(&mut self, input: DrawShaderInput) {
        self.by_id.entry(input.id).or_insert(self.inputs.len() as u32);
        self.inputs.push(input);
    }

    pub fn has_compact(&self) -> bool {
        self.inputs.iter().any(|i| i.attr_format.is_compact())
    }

    pub fn all_f32_lanes(&self) -> bool {
        !self.inputs.is_empty() && self.inputs.iter().all(|i| i.attr_format.is_f32_lane())
    }

    /// Stable signature of the physical fetch record. Field names are not
    /// included: only byte interpretation and ordering affect buffer safety.
    pub fn layout_signature(&self) -> u64 {
        fn mix(hash: &mut u64, value: usize) {
            for byte in value.to_le_bytes() {
                *hash ^= byte as u64;
                *hash = hash.wrapping_mul(0x100000001b3);
            }
        }

        let mut hash = 0xcbf29ce484222325;
        mix(&mut hash, self.stride_bytes);
        mix(&mut hash, self.total_slots);
        mix(&mut hash, self.inputs.len());
        for input in &self.inputs {
            mix(&mut hash, input.attr_format as usize);
            mix(&mut hash, input.byte_offset);
            mix(&mut hash, input.byte_size);
            mix(&mut hash, input.slots);
        }
        hash
    }

    fn push_input(
        &mut self,
        id: LiveId,
        offset: usize,
        slots: usize,
        attr_format: DrawShaderAttrFormat,
        byte_offset: usize,
        byte_size: usize,
    ) {
        self.push_placed(DrawShaderInput {
            id,
            offset,
            slots,
            attr_format,
            byte_offset,
            byte_size,
        });
    }

    pub fn push(&mut self, id: LiveId, slots: usize, attr_format: DrawShaderAttrFormat) {
        match self.packing_method {
            DrawShaderInputPacking::Attribute => {
                let byte_size = if attr_format.is_f32_lane() || attr_format.is_integer_fetch() {
                    // F32xN / U32x1 / I32x1: size follows the f32-lane count so a
                    // 19-slot f32 blob stays 76 bytes (the packed-geometry path).
                    slots * 4
                } else {
                    attr_format.byte_size()
                };
                let align = attr_format.byte_align();
                self.max_byte_align = self.max_byte_align.max(align);
                if align > 1 && self.stride_bytes % align != 0 {
                    self.stride_bytes += align - (self.stride_bytes % align);
                }
                let byte_offset = self.stride_bytes;
                // Keep the old vec4-slot pad for integer *lane* vectors so
                // existing UInt/SInt f32-slot layouts stay byte-identical.
                let needs_int_align = attr_format.is_integer_fetch() && slots > 1;
                if needs_int_align && (self.total_slots & 3) != 0 {
                    self.total_slots += 4 - (self.total_slots & 3);
                }
                let offset = self.total_slots;
                self.push_input(id, offset, slots, attr_format, byte_offset, byte_size);
                self.stride_bytes += byte_size;
                self.total_slots += slots;
                if needs_int_align && (self.total_slots & 3) != 0 {
                    self.total_slots += 4 - (self.total_slots & 3);
                }
            }
            packing => {
                use crate::makepad_script::makepad_shader::uniform_packing::UniformPacking;
                let packing = match packing {
                    DrawShaderInputPacking::UniformsGLSLTight => UniformPacking::Tight,
                    DrawShaderInputPacking::UniformsGLSL140 => UniformPacking::Std140,
                    DrawShaderInputPacking::UniformsHLSL => UniformPacking::Hlsl,
                    DrawShaderInputPacking::UniformsMetal => UniformPacking::Metal,
                    DrawShaderInputPacking::Attribute => unreachable!(),
                };
                let offset = packing.place(&mut self.total_slots, slots);
                self.push_input(id, offset, slots, attr_format, offset * 4, (self.total_slots - offset) * 4);
                self.stride_bytes = self.total_slots * 4;
            }
        }
    }

    pub fn finalize(&mut self) {
        match self.packing_method {
            DrawShaderInputPacking::Attribute => {
                if self.inputs.iter().all(|i| !i.attr_format.is_compact()) {
                    self.stride_bytes = self.total_slots * 4;
                } else if self.stride_bytes % self.max_byte_align != 0 {
                    self.stride_bytes +=
                        self.max_byte_align - (self.stride_bytes % self.max_byte_align);
                }
            }
            DrawShaderInputPacking::UniformsGLSLTight => {
                self.stride_bytes = self.total_slots * 4;
            }
            DrawShaderInputPacking::UniformsHLSL
            | DrawShaderInputPacking::UniformsMetal
            | DrawShaderInputPacking::UniformsGLSL140 => {
                if self.total_slots & 3 > 0 {
                    self.total_slots += 4 - (self.total_slots & 3);
                }
                self.stride_bytes = self.total_slots * 4;
            }
        }
    }
}

#[derive(Clone)]
pub struct DrawShaderTextureInput {
    pub id: LiveId,
    pub tex_type: TextureType,
}

#[derive(Clone, Debug)]
pub struct DrawShaderUniformBufferInput {
    pub id: LiveId,
    pub block_name: String,
    pub ty: ScriptPodType,
    pub size: usize,
    pub align: usize,
    pub buffer_index: usize,
}

/// The pixel format of the color attachment a shader renders into. Backends
/// that bake the target format into their pipeline state (Metal, D3D,
/// Vulkan) read this when building the pipeline; GL-family backends render
/// to the FBO's format but still use this declaration for blend eligibility
/// and Add capability checks. Declared in the shader DSL as
/// `color_format: @Rf32`; the default is the swapchain's BGRA8.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub enum DrawShaderColorFormat {
    #[default]
    Bgra8Unorm,
    /// BGRA8 with raw component writes unless `blend_op: @Add`, for data passes
    /// whose alpha channel is payload, not opacity (an SDF byte, a coverage
    /// flag). Under the default premultiplied-over pipeline dst alpha can
    /// only ever grow (`a_out = a_src + a_dst·(1-a_src)`), so alpha-as-data
    /// is unwritable without this. Declared as `color_format: @Bgra8NoBlend`.
    Bgra8NoBlend,
    /// Single-channel 32-bit float (pairs with `TextureFormat::RenderRf32`).
    /// Writes raw unless `blend_op: @Add`; Add requires device float blending.
    Rf32,
    /// Four-channel 16-bit float (pairs with `TextureFormat::RenderRGBAf16`).
    /// Writes raw unless `blend_op: @Add`; data passes write whole texels.
    /// Declared as `color_format: @Rgba16F`.
    Rgba16F,
    /// Four-channel 32-bit float (pairs with `TextureFormat::RenderRGBAf32`):
    /// the GPU-simulation state format (particle pos/vel, fluid fields).
    /// Writes raw unless `blend_op: @Add`; Add requires device float blending.
    /// Declared as `color_format: @Rgba32F`.
    Rgba32F,
    /// Single-channel 16-bit float (pairs with `TextureFormat::RenderRf16`):
    /// a filterable data copy. Writes raw unless `blend_op: @Add`. Declared as
    /// `color_format: @Rf16`.
    Rf16,
    /// Two-channel 16-bit float (pairs with `TextureFormat::RenderRGf16`):
    /// a filterable vector field such as screen motion. Writes raw unless
    /// `blend_op: @Add`. Declared as `color_format: @Rgf16`.
    Rgf16,
    /// Single-channel 8-bit unorm (pairs with `TextureFormat::RenderRu8`):
    /// small per-texel data such as slot ids written as `id / 255`.
    /// Writes raw unless `blend_op: @Add`. Declared as `color_format: @Ru8`.
    Ru8,
}

impl DrawShaderColorFormat {
    /// Whether this format blends with Over/Max: only default BGRA8 does.
    /// Other declared formats write raw unless `blend_op: @Add`, which opts
    /// into blending wherever the target supports it. Every op still needs
    /// `alpha_blend` (`Draw::BLEND`) enabled on the draw call.
    pub fn blends(self) -> bool {
        self == Self::Bgra8Unorm
    }
}

/// How a blending pipeline combines a fragment with the target. Declared in
/// the shader DSL as `blend_op: @Max` or `blend_op: @Add`; the default is
/// premultiplied over. Add also enables blending for float-declared shaders,
/// where supported; an unsupported target fails the pipeline.
/// Baked into the shader's pipelines on every backend (a per-shader
/// property, like `color_format`); blending still requires `alpha_blend`
/// (`Draw::BLEND`). Calls with blending disabled write raw.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum DrawShaderBlendOp {
    /// `src + dst * (1 - src.a)` (premultiplied source-over; additive when
    /// the shader outputs alpha 0).
    #[default]
    Over,
    /// Per-channel `max(src, dst)`: overlapping glows and lines keep the
    /// brightest value instead of summing.
    Max,
    /// Per-channel `src + dst`, alpha included (ONE/ONE/ADD).
    Add,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct DrawShaderFlags {
    pub debug_draw: bool,
    pub debug_layout: bool,
    pub debug_code: bool,
    pub draw_call_nocompare: bool,
    pub draw_call_always: bool,
    pub async_compile: bool,
}

#[derive(Clone, Hash, PartialEq, Eq)]
pub enum CxDrawShaderKey {
    Source(CxDrawShaderCode),
    /// A registered native backend consumes IR directly and supplies a HAL payload.
    #[cfg(not(target_arch = "wasm32"))]
    DialectIr { dialect: u32, digest: [u8; 32] },
}

#[derive(Clone, Hash, PartialEq, Eq)]
pub enum CxDrawShaderCode {
    Separate { vertex: String, fragment: String },
    Combined { code: String },
}

/// What fills one scope-uniform slot: a script scope value read from the
/// heap, or one of the shader's table constants.
#[derive(Clone, Copy, Debug)]
pub enum ScopeUniformSlot {
    Scope(ScriptObject, LiveId),
    Const(usize),
    /// A value written when the mapping was built (a prebuilt shader's
    /// recorded value, where its source could not be found again).
    Fixed,
}

/// One io of a draw shader as the mapping reads it: the compiler's
/// `ShaderIo` with its pod type resolved out of the heap, so a mapping is
/// built the same way from a compile and from a prebuilt shader.
/// A hot-patchable shader constant: a float literal in a shader fn body
/// that carried a `/** name [min..max] [step s] */` annotation and was
/// compiled under const-table mode. Patching writes the scope-uniform slot
/// (`input`) and never touches the source; `ip` names the literal for the
/// change ledger.
#[derive(Clone, Debug)]
pub struct DrawShaderTableConst {
    /// Scope-uniform io name (`ct<n>`).
    pub shader_name: LiveId,
    /// Annotation text as written.
    pub doc: String,
    /// Parsed hint: friendly name and optional range/step.
    pub name: String,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub step: Option<f64>,
    /// The literal in the source.
    pub initial: f32,
    /// The live value (what the GPU reads).
    pub value: f32,
    /// Index into `scope_uniforms.inputs`.
    pub input: usize,
    /// The literal's immediate ip (file:line:col via the script code).
    pub ip: ScriptIp,
    /// A live literal's place in its edited file (edit mode, see
    /// `Cx::set_shader_live_literals`); `None` for a tweaker constant.
    pub site: Option<LiteralSite>,
    /// A colour literal's live value (its slot is a vec4); `value` and
    /// `initial` are unused then.
    pub color: Option<[f32; 4]>,
    pub initial_color: Option<[f32; 4]>,
    /// The slot holds the literal negated (`/**x*/ -0.5`).
    pub negated: bool,
}

/// Where a shader's vertices can land, so a draw call that changed knows which pixels it touched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VertexExtent {
    #[default]
    Unknown,
    /// Inside each instance's `rect_pos` and `rect_size`, clipped to its `draw_clip` and the draw list's clip.
    Rect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrawShaderGlslTextureBinding {
    pub uniform_name: String,
    pub texture_slot: u32,
    pub sampler_index: u32,
    pub stages: u8,
}

#[derive(Clone)]
pub struct CxDrawShaderMapping {
    pub source: ScriptObjectRef,
    /// The clamp used for a native program that requested an anisotropic sampler.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) anisotropic_clamp: Option<u8>,
    pub code: CxDrawShaderCode,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) dialect_ir: Option<(u32, [u8; 32])>,
    /// The pick variant's source (`Cx::enable_pick_variants`).
    pub pick_code: Option<String>,
    /// The `PipelineCreate` code payload of the HAL's dialect when it is not the plain combined
    /// source: Vulkan's SPIR-V stages (`makepad_hal::spirv`) or D3D11's HLSL with its texture
    /// shapes and sampler states (`makepad_hal::hlsl`), generated Cx-side by the shader compiler.
    #[cfg(not(target_arch = "wasm32"))]
    pub hal_code: Option<Vec<u8>>,
    #[cfg(not(target_arch = "wasm32"))]
    pub hal_pick_code: Option<Vec<u8>>,
    pub flags: DrawShaderFlags,
    pub instances: DrawShaderInputs,
    pub dyn_instances: DrawShaderInputs,
    pub dyn_uniforms: DrawShaderInputs,
    pub geometries: DrawShaderInputs,
    pub textures: Vec<DrawShaderTextureInput>,
    #[cfg(not(target_arch = "wasm32"))]
    pub storage_buffers: Vec<crate::makepad_script::shader_ir_compute::ComputeBufferBinding>,
    #[cfg(not(target_arch = "wasm32"))]
    pub storage_push_size: u32,
    pub uniform_buffers: Vec<DrawShaderUniformBufferInput>,
    pub samplers: Vec<ShaderSampler>,
    pub glsl_texture_bindings: Vec<DrawShaderGlslTextureBinding>,
    pub uses_time: bool,
    pub return_facts: Box<[FnReturnFacts]>,
    pub rect_pos: Option<usize>,
    pub rect_size: Option<usize>,
    pub draw_clip: Option<usize>,
    pub vertex_extent: VertexExtent,
    /// The stock quad's geometry, which a draw call needs for `vertex_extent` to hold.
    pub stock_rect_geometry: Option<GeometryId>,
    /// Where an instance keeps the depth it is drawn at, when it keeps one:
    /// the slot `Cx2d::lift_align_range` adds to so already-drawn ink wins
    /// the depth test against ink painted after it.
    pub draw_depth: Option<usize>,
    pub uniform_buffer_bindings: UniformBufferBindings,
    pub scope_uniforms: DrawShaderInputs,
    pub scope_uniform_sources: Vec<ScopeUniformSlot>,
    pub scope_uniforms_buf: Vec<f32>,
    /// The shader's hot-patchable constants (annotated literals compiled
    /// under const-table mode), each backed by one scope-uniform slot.
    pub table_consts: Vec<DrawShaderTableConst>,
    /// Live literals compiled in as constants: a patch of one needs a new
    /// program.
    pub folded_sites: Vec<LiteralSite>,
    /// Bumped by every patch of `scope_uniforms_buf`; backends that keep a
    /// GPU-side copy of the buffer re-upload when it moves.
    pub scope_uniforms_gen: u64,
    /// Total f32 slots in the varying buffer (instances + explicit varyings).
    /// Produced by shader compilation for frame-packet reflection.
    pub varying_total_slots: usize,
    /// The color-attachment format this shader's pipeline targets.
    pub color_format: DrawShaderColorFormat,
    /// The blend operation of this shader's blending pipelines.
    pub blend_op: DrawShaderBlendOp,
    /// `precise_math: true`: the pipeline is compiled without fast math and
    /// its float ops are never contracted (bit-exact data passes).
    pub precise_math: bool,
    /// Bit `i` set when the shader declares `fragment_output(i, …)`. In a
    /// pass with several color attachments (MRT) an attachment the shader
    /// does not write keeps its contents: its write mask is off.
    pub fragment_outputs: u8,
    /// The typed instance and vertex fields, for `layout_of`.
    pub reflection: crate::draw_shader_layout::DrawShaderReflection,
    /// `file:line:col` of the shader's script function, for the HAL's ledger and traces (HAL
    /// builds only). Read at registration, see [`Self::read_source`].
    pub source_loc: Option<String>,
}

impl CxDrawShaderMapping {
    pub(crate) fn attr_format_from_pod_type(ty: &ScriptPodTy) -> DrawShaderAttrFormat {
        match ty.kind() {
            crate::makepad_script::pod::ScriptPodTyTag::Packed => match ty.packed().unwrap() {
                crate::makepad_script::pod::ScriptPodPacked::F16x2 => DrawShaderAttrFormat::F16x2,
                crate::makepad_script::pod::ScriptPodPacked::F16x4 => DrawShaderAttrFormat::F16x4,
                crate::makepad_script::pod::ScriptPodPacked::U16x2 => DrawShaderAttrFormat::U16x2,
                crate::makepad_script::pod::ScriptPodPacked::I16x2 => DrawShaderAttrFormat::I16x2,
                crate::makepad_script::pod::ScriptPodPacked::U16x2Norm => {
                    DrawShaderAttrFormat::U16x2Norm
                }
                crate::makepad_script::pod::ScriptPodPacked::I16x2Norm => {
                    DrawShaderAttrFormat::I16x2Norm
                }
                crate::makepad_script::pod::ScriptPodPacked::U8x4Norm => {
                    DrawShaderAttrFormat::U8x4Norm
                }
                crate::makepad_script::pod::ScriptPodPacked::I8x4Norm => {
                    DrawShaderAttrFormat::I8x4Norm
                }
            },
            crate::makepad_script::pod::ScriptPodTyTag::U32 | crate::makepad_script::pod::ScriptPodTyTag::AtomicU32 => DrawShaderAttrFormat::U32x1,
            crate::makepad_script::pod::ScriptPodTyTag::I32 | crate::makepad_script::pod::ScriptPodTyTag::AtomicI32 => DrawShaderAttrFormat::I32x1,
            crate::makepad_script::pod::ScriptPodTyTag::Bool => DrawShaderAttrFormat::U32x1,
            crate::makepad_script::pod::ScriptPodTyTag::F32 | crate::makepad_script::pod::ScriptPodTyTag::F16 => DrawShaderAttrFormat::F32x1,
            crate::makepad_script::pod::ScriptPodTyTag::Vec => match ty.as_vec().unwrap() {
                ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => {
                    DrawShaderAttrFormat::U32x1
                }
                ScriptPodVec::Vec2i | ScriptPodVec::Vec3i | ScriptPodVec::Vec4i => {
                    DrawShaderAttrFormat::I32x1
                }
                ScriptPodVec::Vec2b | ScriptPodVec::Vec3b | ScriptPodVec::Vec4b => {
                    DrawShaderAttrFormat::U32x1
                }
                ScriptPodVec::Vec2f | ScriptPodVec::Vec2h => DrawShaderAttrFormat::F32x2,
                ScriptPodVec::Vec3f | ScriptPodVec::Vec3h => DrawShaderAttrFormat::F32x3,
                ScriptPodVec::Vec4f | ScriptPodVec::Vec4h => DrawShaderAttrFormat::F32x4,
            },
            _ => DrawShaderAttrFormat::from_slots_f32(ty.slots().max(1).min(4)),
        }
    }

    pub(crate) fn push_pod_fields(
        inputs: &mut DrawShaderInputs,
        ty: &ScriptPodTy,
        fallback_id: LiveId,
    ) {
        if let Some(fields) = ty.struct_fields() {
            if ty.has_compact_format() {
                for field in fields {
                    Self::push_pod_fields(inputs, field.ty().data().ty(), field.name());
                }
                return;
            }
        }
        let slots = ty.slots();
        let attr_format = Self::attr_format_from_pod_type(ty);
        inputs.push(fallback_id, slots, attr_format);
    }

    pub fn debug_dump_shader_draw_call(
        backend: &str,
        draw_item_id: usize,
        draw_shader: &CxDrawShader,
        draw_call: &crate::draw_list::CxDrawCall,
        instance_data: &[f32],
        instances: usize,
    ) {
        let instance_slots = draw_shader.mapping.instances.total_slots;
        if instance_slots == 0 {
            crate::log!(
                "debug_draw [{}] item={} shader={} debug_id={:?}: no instance layout",
                backend,
                draw_item_id,
                draw_call.draw_shader_id.index,
                draw_call.options.debug_id.unwrap_or(draw_shader.debug_id)
            );
            return;
        }

        let dyn_slots = draw_shader
            .mapping
            .dyn_uniforms
            .total_slots
            .min(draw_call.dyn_uniforms.len());
        crate::log!(
        "debug_draw [{}] item={} shader={} debug_id={:?} instances={} instance_slots={} dyn_uniform_slots={}",
        backend,
        draw_item_id,
        draw_call.draw_shader_id.index,
        draw_call.options.debug_id.unwrap_or(draw_shader.debug_id),
        instances,
        instance_slots,
        dyn_slots
    );

        for input in &draw_shader.mapping.dyn_uniforms.inputs {
            if input.offset >= dyn_slots {
                continue;
            }
            let end = (input.offset + input.slots).min(dyn_slots);
            crate::log!(
                "debug_draw [{}]   u {:?}: {:?}",
                backend,
                input.id,
                &draw_call.dyn_uniforms[input.offset..end]
            );
        }

        for inst_idx in 0..instances {
            let base = inst_idx * instance_slots;
            if base + instance_slots > instance_data.len() {
                break;
            }
            let mut parts = Vec::new();
            for input in &draw_shader.mapping.instances.inputs {
                let start = base + input.offset;
                let end = start + input.slots;
                if end > instance_data.len() {
                    continue;
                }
                let vals = &instance_data[start..end];
                if input.slots == 1 {
                    parts.push(format!("{:?}={}", input.id, vals[0]));
                } else {
                    parts.push(format!("{:?}={:?}", input.id, vals));
                }
            }
            crate::log!(
                "debug_draw [{}]   i[{}] {}",
                backend,
                inst_idx,
                parts.join(" ")
            );
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn cache_key(&self) -> CxDrawShaderKey {
        match self.dialect_ir {
            Some((dialect, digest)) => CxDrawShaderKey::DialectIr { dialect, digest },
            None => CxDrawShaderKey::Source(self.code.clone()),
        }
    }

    pub fn from_shader_output(
        source: ScriptObjectRef,
        code: CxDrawShaderCode,
        vm: &mut ScriptVm,
        output: &crate::makepad_script::shader_compile::CompiledShader,
    ) -> CxDrawShaderMapping {
        let desc = DrawShaderDesc::from_output(vm.heap(), output);
        Self::from_desc(source, code, vm, &desc)
    }

    /// What is asked later about the shader's script source (where its function is written)
    /// answered now, in `vm`, the VM whose heap holds `source`. A shader compiled while a
    /// Splash isolate is installed keeps its source in the isolate's heap, and the frame is
    /// built with the app VM installed: asked then, the app heap answered for whatever its slot
    /// of that index held (a use-after-free panic every frame in CUT, or a wrong answer).
    fn read_source(vm: &mut ScriptVm, object: ScriptObject) -> Option<String> {
        fn fn_ip(vm: &ScriptVm, object: ScriptObject, name: LiveId) -> Option<ScriptIp> {
            vm.object_method(object, name).as_object().and_then(|f| vm.heap().fn_script_ip(f))
        }
        if cfg!(not(target_arch = "wasm32")) {
            // `pixel` first: every DrawQuad derivative inherits DrawQuad's `fragment`, so its
            // location named them all draw_quad.rs:62; the pixel fn is the shader's own code
            [id!(pixel), id!(fragment), id!(vertex)]
                .iter()
                .find_map(|m| vm.ip_to_loc(fn_ip(vm, object, *m)?).map(|loc| loc.to_string()))
        } else {
            None
        }
    }

    /// The mapping of a draw shader from its io description, a compile's
    /// ([`Self::from_shader_output`]) or a prebuilt shader's: the draw-call
    /// flags and pipeline state come from the shader object, the instance,
    /// uniform and geometry layouts from the io with this target's packing.
    pub fn from_desc(
        source: ScriptObjectRef,
        code: CxDrawShaderCode,
        vm: &mut ScriptVm,
        desc: &DrawShaderDesc,
    ) -> CxDrawShaderMapping {
        let source_loc = Self::read_source(vm, source.as_object());
        let heap = vm.heap();
        let debug_draw = heap
            .value(source.as_object(), id!(debug_draw).into(), NoTrap)
            .as_bool()
            == Some(true);
        let debug_layout = heap
            .value(source.as_object(), id!(debug_layout).into(), NoTrap)
            .as_bool()
            == Some(true);
        let debug_code = heap
            .value(source.as_object(), id!(debug_code).into(), NoTrap)
            .as_bool()
            == Some(true);
        let async_compile = heap
            .value(source.as_object(), id!(async_compile).into(), NoTrap)
            .as_bool()
            == Some(true);
        // Color-attachment format: `color_format: @Rf32` selects the float
        // render-target pipeline; anything else keeps the BGRA8 default.
        let color_format = match heap
            .value(source.as_object(), id!(color_format).into(), NoTrap)
            .as_id()
        {
            Some(id) if id == id!(Rf32) => DrawShaderColorFormat::Rf32,
            Some(id) if id == id!(Rgba16F) => DrawShaderColorFormat::Rgba16F,
            Some(id) if id == id!(Rgba32F) => DrawShaderColorFormat::Rgba32F,
            Some(id) if id == id!(Rf16) => DrawShaderColorFormat::Rf16,
            Some(id) if id == id!(Rgf16) => DrawShaderColorFormat::Rgf16,
            Some(id) if id == id!(Ru8) => DrawShaderColorFormat::Ru8,
            Some(id) if id == id!(Bgra8NoBlend) => DrawShaderColorFormat::Bgra8NoBlend,
            _ => DrawShaderColorFormat::Bgra8Unorm,
        };
        let precise_math = heap.value(source.as_object(), id!(precise_math).into(), NoTrap).as_bool() == Some(true);
        let blend_op = match heap.value(source.as_object(), id!(blend_op).into(), NoTrap).as_id() {
            Some(id) if id == id!(Max) => DrawShaderBlendOp::Max,
            Some(id) if id == id!(Add) => DrawShaderBlendOp::Add,
            _ => DrawShaderBlendOp::Over,
        };
        let fragment_outputs = desc.io().iter().fold(0u8, |mask, io| match io.kind().fragment_output() {
            Some(index) if index < 8 => mask | (1 << index),
            _ => mask,
        });
        // The instance record's word layout (attribute packing), which the
        // backends read by instance index (`ShaderOutput::instance_record`);
        // instances contains ALL instance fields (dyn first, then rust)
        let mut instances = DrawShaderInputs::new(DrawShaderInputPacking::Attribute);
        // dyn_instances tracks just the dynamic portion for offset calculations
        let mut dyn_instances = DrawShaderInputs::new(DrawShaderInputPacking::Attribute);
        // Use platform-specific packing for uniforms
        let mut dyn_uniforms = DrawShaderInputs::new(uniform_packing());
        // Geometries for vertex buffer fields
        let mut geometries = DrawShaderInputs::new(DrawShaderInputPacking::Attribute);
        let mut textures = Vec::new();
        let mut uniform_buffers = Vec::new();

        let mut rect_pos = None;
        let mut rect_size = None;
        let mut draw_clip = None;
        let mut draw_depth = None;

        // Memory layout: DynInstance fields first, then RustInstance fields
        // This matches metal_create_instance_struct

        // 1. Process DynInstance fields first (added to both instances and dyn_instances)
        for io in desc.io() {
            if let ShaderIoKindTag::DynInstance = io.kind().kind() {
                let slots = io.ty().slots();
                let attr_format = Self::attr_format_from_pod_type(io.ty());
                Self::push_pod_fields(&mut instances, io.ty(), io.name());
                dyn_instances.push(io.name(), slots, attr_format);
            }
        }

        // 2. Process RustInstance fields after (already in correct order from pre_collect_rust_instance_io)
        for io in desc.io()
            .iter()
            .filter(|io| matches!(io.kind().kind(), ShaderIoKindTag::RustInstance))
        {
            // Track special field offsets
            if io.name() == id!(rect_pos) {
                rect_pos = Some(instances.total_slots);
            }
            if io.name() == id!(rect_size) {
                rect_size = Some(instances.total_slots);
            }
            if io.name() == id!(draw_clip) {
                draw_clip = Some(instances.total_slots);
            }
            // The depth slot, under either of the two names the shaders in
            // this repo give it: quads, vectors and SVGs call it
            // `draw_depth`, the glyph shaders `glyph_depth`. No shader has
            // both, so one slot names the depth of any instance.
            if io.name() == id!(draw_depth) || io.name() == id!(glyph_depth) {
                draw_depth = Some(instances.total_slots);
            }

            Self::push_pod_fields(&mut instances, io.ty(), io.name());
        }

        // Process Uniform fields
        for io in desc.io() {
            if let ShaderIoKindTag::Uniform = io.kind().kind() {
                dyn_uniforms.push(io.name(), io.ty().slots(), DrawShaderAttrFormat::Float);
            }
        }

        // Process VertexBuffer (geometry) fields. Compact POD structs are
        // flattened to per-field physical formats; all-F32 structs stay one
        // blob so packed_geometry_N codegen remains byte-identical.
        for io in desc.io() {
            if let ShaderIoKindTag::VertexBuffer = io.kind().kind() {
                Self::push_pod_fields(&mut geometries, io.ty(), io.name());
            }
        }

        // Process texture fields.
        for io in desc.io() {
            if let Some(tex_type) = io.kind().as_texture() {
                textures.push(DrawShaderTextureInput {
                    id: io.name(),
                    tex_type,
                });
            }
        }

        for io in desc.io() {
            if let ShaderIoKindTag::UniformBuffer = io.kind().kind() {
                if matches!(
                    io.pod_name(),
                    Some(id!(DrawPassUniforms))
                        | Some(id!(DrawListUniforms))
                        | Some(id!(DrawCallUniforms))
                ) {
                    continue;
                }
                uniform_buffers.push(DrawShaderUniformBufferInput {
                    id: io.name(),
                    block_name: io.block_name().to_owned(),
                    ty: io.pod_type(),
                    size: io.ty().size_of(),
                    align: io.ty().align_of(),
                    buffer_index: io.buffer_index()
                        .expect("UniformBuffer must have buffer_index assigned"),
                });
            }
        }

        if uniform_buffers.len() > DRAW_CALL_UNIFORM_BUFFER_SLOTS {
            panic!(
                "shader {:?} declares {} custom uniform buffers but only {} draw-call slots are available",
                source.as_object(),
                uniform_buffers.len(),
                DRAW_CALL_UNIFORM_BUFFER_SLOTS
            );
        }

        instances.finalize();
        dyn_instances.finalize();
        dyn_uniforms.finalize();
        geometries.finalize();

        let uniform_buffer_bindings = desc.uniform_buffer_bindings().clone();

        // Build scope uniforms layout using DrawShaderInputs (4-byte slot alignment)
        let mut scope_uniforms = DrawShaderInputs::new(uniform_packing());
        let mut scope_uniform_sources = Vec::new();

        // Scope uniforms in the order they appear in the io list.
        let mut table_consts: Vec<DrawShaderTableConst> = Vec::new();
        let mut fixed = Vec::new();
        for su in desc.scope_uniforms() {
            let input = scope_uniforms.inputs.len();
            scope_uniforms.push(su.shader_name(), su.slots(), DrawShaderAttrFormat::Float);
            if let Some(ci) = su.table_const() {
                let tc = &desc.table_consts()[ci];
                let hint = crate::makepad_script::docs::parse_doc_hint(tc.doc());
                scope_uniform_sources.push(ScopeUniformSlot::Const(table_consts.len()));
                table_consts.push(DrawShaderTableConst {
                    shader_name: tc.shader_name(),
                    doc: tc.doc().to_owned(),
                    name: hint.name().to_owned(),
                    min: hint.min(),
                    max: hint.max(),
                    step: hint.step(),
                    initial: tc.value() as f32,
                    value: tc.value() as f32,
                    input,
                    ip: tc.ip(),
                    site: tc.site().cloned(),
                    color: tc.color(),
                    initial_color: tc.color(),
                    negated: tc.negated(),
                });
            } else if let Some(obj) = su.source_obj() {
                scope_uniform_sources.push(ScopeUniformSlot::Scope(obj, su.source_key()));
            } else {
                scope_uniform_sources.push(ScopeUniformSlot::Fixed);
                fixed.push((input, su.fixed()));
            }
        }
        scope_uniforms.finalize();

        // Allocate the buffer for scope uniforms (as f32 slots)
        let mut scope_uniforms_buf = vec![0.0f32; scope_uniforms.total_slots];
        for (input, values) in fixed {
            let input = &scope_uniforms.inputs[input];
            for (slot, value) in values.iter().take(input.slots).enumerate() {
                scope_uniforms_buf[input.offset + slot] = *value;
            }
        }

        if debug_layout {
            crate::log!(
                "debug_layout shader {:?}: flags draw={} layout={} code={} uniform_packing={:?}",
                source.as_object(),
                debug_draw,
                debug_layout,
                debug_code,
                dyn_uniforms.packing_method
            );

            for io in desc.io()
                .iter()
                .filter(|io| matches!(io.kind().kind(), ShaderIoKindTag::DynInstance))
            {
                if let Some(input) = dyn_instances
                    .inputs
                    .iter()
                    .find(|input| input.id == io.name())
                {
                    crate::log!(
                        "debug_layout shader {:?}: dyn_instance {:?} ty={:?} slots={} offset={} attr={:?}",
                        source.as_object(),
                        io.name(),
                        io.ty(),
                        input.slots,
                        input.offset,
                        input.attr_format
                    );
                }
            }

            for io in desc.io()
                .iter()
                .filter(|io| matches!(io.kind().kind(), ShaderIoKindTag::RustInstance))
            {
                if let Some(input) = instances.inputs.iter().find(|input| input.id == io.name()) {
                    crate::log!(
                        "debug_layout shader {:?}: rust_instance {:?} ty={:?} slots={} offset={} attr={:?}",
                        source.as_object(),
                        io.name(),
                        io.ty(),
                        input.slots,
                        input.offset,
                        input.attr_format
                    );
                }
            }

            for io in desc.io()
                .iter()
                .filter(|io| matches!(io.kind().kind(), ShaderIoKindTag::Uniform))
            {
                if let Some(input) = dyn_uniforms.inputs.iter().find(|input| input.id == io.name()) {
                    crate::log!(
                        "debug_layout shader {:?}: dyn_uniform {:?} ty={:?} size={} slots={} offset={} attr={:?}",
                        source.as_object(),
                        io.name(),
                        io.ty(),
                        io.ty().size_of(),
                        input.slots,
                        input.offset,
                        input.attr_format
                    );
                }
            }

            for io in desc.io()
                .iter()
                .filter(|io| matches!(io.kind().kind(), ShaderIoKindTag::VertexBuffer))
            {
                if let Some(input) = geometries.inputs.iter().find(|input| input.id == io.name()) {
                    crate::log!(
                        "debug_layout shader {:?}: vertex_buffer {:?} ty={:?} slots={} offset={} attr={:?}",
                        source.as_object(),
                        io.name(),
                        io.ty(),
                        input.slots,
                        input.offset,
                        input.attr_format
                    );
                }
            }

            for input in &scope_uniforms.inputs {
                crate::log!(
                    "debug_layout shader {:?}: scope_uniform {:?} slots={} offset={} attr={:?}",
                    source.as_object(),
                    input.id,
                    input.slots,
                    input.offset,
                    input.attr_format
                );
            }

            for binding in 0..uniform_buffer_bindings.len() {
                let type_name = uniform_buffer_bindings.binding_name(binding);
                let idx = uniform_buffer_bindings.binding_index(binding);
                crate::log!(
                    "debug_layout shader {:?}: uniform_buffer {} -> b{}",
                    source.as_object(),
                    type_name,
                    idx
                );
            }

            crate::log!(
                "debug_layout shader {:?}: totals dyn_instances={} instances={} dyn_uniforms={} geometries={} scope_uniforms={} textures={}",
                source.as_object(),
                dyn_instances.total_slots,
                instances.total_slots,
                dyn_uniforms.total_slots,
                geometries.total_slots,
                scope_uniforms.total_slots,
                textures.len()
            );
        }

        // The stock `DrawQuad` and `DrawText` vertex functions keep every vertex of their stock quad inside
        // the instance's rect, so we only trust a shader that uses them unchanged.
        let heap = vm.heap();
        let get_fn_ip = |object: ScriptObject, name: LiveId| {
            heap.value(object, name.into(), NoTrap).as_object().and_then(|f| heap.fn_script_ip(f))
        };
        // A shader is shared by objects of different geometries here, so the stock quad is the geometry
        // of the base whose functions it uses unchanged, and a draw call keeps the rect only with that geometry.
        let stock_rect_geometry = if rect_pos.is_some() && rect_size.is_some() {
            heap.value(heap.modules_root(), id!(draw).into(), NoTrap).as_object().and_then(|draw| {
                [(id!(DrawQuad), id!(clip_and_transform_vertex)), (id!(DrawText), id!(slug_dilate))]
                    .into_iter()
                    .find_map(|(base, helper)| {
                        let base = heap.value(draw, base.into(), NoTrap).as_object()?;
                        let stock_fns = [id!(vertex), helper].into_iter().all(|name| {
                            get_fn_ip(base, name).is_some_and(|ip| get_fn_ip(source.as_object(), name) == Some(ip))
                        });
                        if !stock_fns {
                            return None;
                        }
                        heap.value(base, id!(geom).into(), NoTrap)
                            .as_object()
                            .and_then(|geom| heap.value(geom, id!(buffer).into(), NoTrap).as_handle())
                            .and_then(|buffer| heap.handle_ref::<Geometry>(buffer))
                            .map(Geometry::geometry_id)
                    })
            })
        } else {
            None
        };
        let vertex_extent = if stock_rect_geometry.is_some() { VertexExtent::Rect } else { VertexExtent::Unknown };
        CxDrawShaderMapping {
            #[cfg(not(target_arch = "wasm32"))]
            storage_buffers: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            storage_push_size: 0,
            source,
            #[cfg(not(target_arch = "wasm32"))]
            anisotropic_clamp: None,
            #[cfg(not(target_arch = "wasm32"))]
            dialect_ir: None,
            code,
            pick_code: None,
            #[cfg(not(target_arch = "wasm32"))]
            hal_code: None,
            #[cfg(not(target_arch = "wasm32"))]
            hal_pick_code: None,
            flags: DrawShaderFlags {
                debug_draw,
                debug_layout,
                debug_code,
                async_compile,
                ..DrawShaderFlags::default()
            },
            instances,
            dyn_instances,
            dyn_uniforms,
            geometries,
            textures,
            uniform_buffers,
            samplers: desc.samplers().to_vec(),
            glsl_texture_bindings: desc.glsl_texture_bindings().iter().map(|b| DrawShaderGlslTextureBinding {
                uniform_name: b.uniform_name().to_owned(),
                texture_slot: b.texture_slot(),
                sampler_index: b.sampler_index(),
                stages: b.stages(),
            }).collect(),
            uses_time: desc.uses_time(),
            return_facts: desc.return_facts().into(),
            rect_pos,
            rect_size,
            draw_clip,
            vertex_extent,
            stock_rect_geometry,
            draw_depth,
            uniform_buffer_bindings,
            scope_uniforms,
            scope_uniform_sources,
            scope_uniforms_buf,
            table_consts,
            folded_sites: desc.folded_sites().to_vec(),
            scope_uniforms_gen: 0,
            varying_total_slots: 0,
            color_format,
            blend_op,
            precise_math,
            fragment_outputs,
            reflection: crate::draw_shader_layout::DrawShaderReflection::from_desc(desc),
            source_loc,
        }
    }

    /// Shader-side geom stride in bytes. All-F32 shaders report `total_slots * 4`.
    pub fn geometry_stride_bytes(&self) -> usize {
        if self.geometries.stride_bytes != 0 {
            self.geometries.stride_bytes
        } else {
            self.geometries.total_slots.saturating_mul(4)
        }
    }

    pub fn geometry_is_compact(&self) -> bool {
        self.geometries.has_compact()
    }

    /// Write one table constant's live value into its scope-uniform slot
    /// and bump the generation so GPU-side copies refresh. Returns false
    /// for an index the shader does not have.
    pub fn patch_table_const(&mut self, index: usize, value: f32, uniforms_gen: u64) -> bool {
        let Some(tc) = self.table_consts.get_mut(index) else {
            return false;
        };
        tc.value = value;
        let input = &self.scope_uniforms.inputs[tc.input];
        if let Some(slot) = self.scope_uniforms_buf.get_mut(input.offset) {
            *slot = value;
        }
        debug_assert_ne!(uniforms_gen, 0);
        self.scope_uniforms_gen = uniforms_gen;
        true
    }

    /// Write `value` into every live literal slot compiled from `site`;
    /// how many it wrote (a number never lands in a colour's slot, nor the
    /// reverse).
    pub fn patch_literal(&mut self, site: &LiteralSite, value: LiteralValue, uniforms_gen: u64) -> usize {
        let mut wrote = 0;
        for tc in self.table_consts.iter_mut() {
            if tc.site.as_ref() != Some(site) {
                continue;
            }
            let offset = self.scope_uniforms.inputs[tc.input].offset;
            match (value.as_number(), value.as_color(), tc.color.is_some()) {
                (Some(v), _, false) => {
                    let v = if tc.negated { -v } else { v } as f32;
                    tc.value = v;
                    if let Some(slot) = self.scope_uniforms_buf.get_mut(offset) {
                        *slot = v;
                    }
                }
                (_, Some(c), true) => {
                    tc.color = Some(c);
                    if let Some(slots) = self.scope_uniforms_buf.get_mut(offset..offset + 4) {
                        slots.copy_from_slice(&c);
                    }
                }
                _ => continue,
            }
            wrote += 1;
        }
        if wrote > 0 {
            self.scope_uniforms_gen = uniforms_gen;
        }
        wrote
    }

    /// Fill the scope uniform buffer from script values.
    ///
    /// This reads values from the script heap using the source_obj and key for each entry,
    /// converts them to f32 slots, and writes to the buffer.
    pub fn fill_scope_uniforms_buffer(
        &mut self,
        heap: &ScriptHeap,
        trap: &crate::makepad_script::trap::ScriptTrap,
    ) {
        for (i, input) in self.scope_uniforms.inputs.iter().enumerate() {
            if i >= self.scope_uniform_sources.len() {
                break;
            }
            let (source_obj, key) = match self.scope_uniform_sources[i] {
                ScopeUniformSlot::Scope(obj, key) => (obj, key),
                ScopeUniformSlot::Const(ci) => {
                    // A table constant: its live value, never the heap.
                    let tc = &self.table_consts[ci];
                    match tc.color {
                        Some(c) => {
                            if let Some(slots) = self.scope_uniforms_buf.get_mut(input.offset..input.offset + 4) {
                                slots.copy_from_slice(&c);
                            }
                        }
                        None => {
                            if let Some(slot) = self.scope_uniforms_buf.get_mut(input.offset) {
                                *slot = tc.value;
                            }
                        }
                    }
                    continue;
                }
                ScopeUniformSlot::Fixed => continue,
            };

            // Read the value from the heap
            let value = heap.scope_value(source_obj, key, *trap);

            // Write value to buffer at the input's offset
            DrawVars::write_value_to_f32_slots(
                heap,
                value,
                &mut self.scope_uniforms_buf,
                input.offset,
                input.slots,
                DrawShaderAttrFormat::Float,
            );
        }
    }

    /*
    pub fn from_draw_shader_def(draw_shader_def: &DrawShaderDef, const_table: DrawShaderConstTable, uniform_packing: DrawShaderInputPacking) -> CxDrawShaderMapping { //}, options: ShaderCompileOptions, metal_uniform_packing:bool) -> Self {

        let mut geometries = DrawShaderInputs::new(DrawShaderInputPacking::Attribute);
        let mut instances = DrawShaderInputs::new(DrawShaderInputPacking::Attribute);
        let mut var_instances = DrawShaderInputs::new(DrawShaderInputPacking::Attribute);
        let mut live_instances = DrawShaderInputs::new(DrawShaderInputPacking::Attribute);
        let mut draw_call_uniforms = DrawShaderInputs::new(uniform_packing);
        let mut live_uniforms = DrawShaderInputs::new(uniform_packing);
        let mut draw_list_uniforms = DrawShaderInputs::new(uniform_packing);
        let mut draw_call_uniforms = DrawShaderInputs::new(uniform_packing);
        let mut pass_uniforms = DrawShaderInputs::new(uniform_packing);
        let mut textures = Vec::new();
        let mut instance_enums = Vec::new();
        let mut rect_pos = None;
        let mut rect_size = None;
        let mut draw_clip = None;
        for field in &draw_shader_def.fields {
            let ty = field.ty_expr.ty.borrow().as_ref().unwrap().clone();
            match &field.kind {
                DrawShaderFieldKind::Geometry {..} => {
                    geometries.push(field.ident.0, ty, None);
                }
                DrawShaderFieldKind::Instance {var_def_ptr, live_field_kind, ..} => {
                    if field.ident.0 == id!(rect_pos) {
                        rect_pos = Some(instances.total_slots);
                    }
                    if field.ident.0 == id!(rect_size) {
                        rect_size = Some(instances.total_slots);
                    }
                    if field.ident.0 == id!(draw_clip) {
                        draw_clip = Some(instances.total_slots);
                    }
                    if var_def_ptr.is_some() {
                        var_instances.push(field.ident.0, ty.clone(), None,);
                    }
                    if let ShaderTy::Enum{..} = ty{
                        instance_enums.push(instances.total_slots);
                    }
                    instances.push(field.ident.0, ty, None);
                    if let LiveFieldKind::Live = live_field_kind {
                        live_instances.push_placed(instances.inputs.last().unwrap().clone());
                    }
                }
                DrawShaderFieldKind::Uniform {block_ident, ..} => {
                    match block_ident.0 {
                        id!(draw_call) => {
                            draw_call_uniforms.push(field.ident.0, ty, None);
                        }
                        id!(draw_list) => {
                            draw_list_uniforms.push(field.ident.0, ty, None);
                        }
                        id!(pass) => {
                            pass_uniforms.push(field.ident.0, ty, None);
                        }
                        id!(user) => {
                            draw_call_uniforms.push(field.ident.0, ty, None);
                        }
                        _ => ()
                    }
                }
                DrawShaderFieldKind::Texture {..} => {
                    textures.push(DrawShaderTextureInput {
                        ty:ty,
                        id: field.ident.0,
                    });
                }
                _ => ()
            }
        }

        geometries.finalize();
        instances.finalize();
        var_instances.finalize();
        draw_call_uniforms.finalize();
        live_uniforms.finalize();
        draw_list_uniforms.finalize();
        draw_call_uniforms.finalize();
        pass_uniforms.finalize();

        // fill up the default values for the user uniforms

        // ok now the live uniforms
        for (value_node_ptr, ty) in draw_shader_def.all_live_refs.borrow().iter() {
            live_uniforms.push(LiveId(0), ty.clone(), Some(value_node_ptr.0));
        }

        CxDrawShaderMapping {
            #[cfg(not(target_arch = "wasm32"))]
            storage_buffers: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            storage_push_size: 0,
            const_table,
            uses_time: draw_shader_def.uses_time.get(),
            flags: draw_shader_def.flags,
            geometries,
            instances,
            live_uniforms_buf: {let mut r = Vec::new(); r.resize(live_uniforms.total_slots, 0.0); r},
            var_instances,
            live_instances,
            draw_call_uniforms,
            live_uniforms,
            draw_list_uniforms,
            draw_call_uniforms,
            pass_uniforms,
            instance_enums,
            textures,
            rect_pos,
            rect_size,
            draw_clip,
        }
    }*/
    /*
    pub fn update_live_and_user_uniforms(&mut self, cx: &mut Cx, apply: &Apply) {
        // and write em into the live_uniforms buffer
        let live_registry = cx.live_registry.clone();
        let live_registry = live_registry.borrow();

        for input in &self.live_uniforms.inputs {
            let (nodes,index) = live_registry.ptr_to_nodes_index(input.live_ptr.unwrap());
            DrawVars::apply_slots(
                cx,
                input.slots,
                &mut self.live_uniforms_buf,
                input.offset,
                apply,
                index,
                nodes
            );
        }
    }*/
}
