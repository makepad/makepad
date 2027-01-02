//! Cx-side shader compilation for the dialect returned by hal_open. Vulkan receives the same
//! SPIR-V stages and descriptor conventions as native Vulkan; Metal receives MSL; D3D11 receives
//! one HLSL source (`vertex_main` / `pixel_main`, registers as shader_ir_hlsl documents); GLES
//! receives the complete GLSL ES 3.00 stages with their reflection (`makepad_hal::glsl`).

use crate::{
    draw_shader::{CxDrawShader, CxDrawShaderCode, CxDrawShaderKey, CxDrawShaderMapping, DrawShaderId, FnCachedShader, HalShaderCompileStats},
    draw_vars::DrawVars,
    makepad_live_id::*,
    makepad_script::{apply::Apply, shader_backend::ShaderBackend, shader_compile::CompiledShader, value::{ScriptObject, ScriptValue}, ScriptVm},
    script::vm::ScriptVmCx,
};

impl HalShaderCompileStats {
    /// A frontend compile that began at `start` (`makepad_hal::clock_ns`); the startup trace
    /// sums it too (`MAKEPAD_TRACE=startup`, printed at the first present).
    fn frontend_since(&mut self, start: u64) {
        let ns = makepad_hal::clock_ns().saturating_sub(start);
        self.frontend_compiles += 1;
        self.frontend_ns += ns;
        crate::startup_acc("shader frontend", ns as f64 / 1e6);
    }

    /// A backend payload compile that began at `start`.
    fn backend_since(&mut self, start: u64) {
        let ns = makepad_hal::clock_ns().saturating_sub(start);
        self.backend_compiles += 1;
        self.backend_ns += ns;
        crate::startup_acc("shader backend", ns as f64 / 1e6);
    }
}

impl DrawVars {
    pub(crate) fn compile_shader(&mut self, vm: &mut ScriptVm, _apply: &Apply, value: ScriptValue) {
        // caches, cheapest first: this exact object, the same functions, the same generated code
        let Some(io_self) = value.as_object() else { return };
        let Some((fnhash, geometry_id)) = self.bind_cached_shader(vm, io_self) else { return };
        vm.host.cx_mut().draw_shaders.compile_stats.compile_calls += 1;
        let heap_key = vm.heap_key();
        let pipe = DrawVars::pipeline_state_hash(vm.heap(), io_self);
        let _phase = crate::thread::ui_phase(crate::thread::UiPhase::ShaderCompile);
        // MAKEPAD_TRACE=shader: why the function cache missed (a design edit that changes no
        // shader should miss none)
        crate::trace!("shader", "compile {} ({}): {}",
            vm.heap().object_type_name_in_chain(io_self).map(|id| format!("{}", id)).unwrap_or_else(|| format!("<script object {}>", io_self.index())),
            fnhash,
            if vm.host.cx().draw_shaders.cache_functions_to_shader.contains_key(&fnhash) { "its functions' reached bodies changed" } else { "functions not seen" });
        let Some((output, code)) = Self::compile_hal_program(vm, io_self) else { return };
        if let Some(shader_id) = vm.host.cx().draw_shaders.code_hit(&code, pipe, output.table_consts()) {
            let entry = FnCachedShader { shader: shader_id, reached: Some(FnCachedShader::reached(vm, &output)) };
            let cx = vm.host.cx_mut();
            cx.draw_shaders.compile_stats.code_hits += 1;
            crate::startup_acc("shader ram hits", 0.0);
            cx.draw_shaders.cache_object_id_to_shader.insert((heap_key, io_self), (shader_id, geometry_id));
            cx.draw_shaders.cache_functions_to_shader.insert(fnhash, entry);
            self.finalize_cached_shader(vm, shader_id, geometry_id);
            return;
        }

        let reached = FnCachedShader::reached(vm, &output);
        let Some(mut mapping) = Self::hal_shader_mapping(vm, io_self, code.clone(), output, None) else { return };
        if !self.bind_dyn_instances(vm, io_self, &mapping) {
            return;
        }

        let index = vm.host.cx().draw_shaders.shaders.len();
        let shader_id = DrawShaderId { index };
        let entry = FnCachedShader { shader: shader_id, reached: Some(reached) };
        let cx = vm.host.cx_mut();
        mapping.scope_uniforms_gen = cx.next_uniform_gen();
        cx.draw_shaders.shaders.push(CxDrawShader { debug_id: LiveId(0), pipeline_id: None, mapping, options: Default::default() });
        cx.draw_shaders.cache_object_id_to_shader.insert((heap_key, io_self), (shader_id, geometry_id));
        cx.draw_shaders.cache_functions_to_shader.insert(fnhash, entry);
        cx.draw_shaders.cache_code_to_shader.insert((code, pipe), shader_id);
        // the frame builder creates the HAL pipeline at the next beat
        cx.draw_shaders.compile_set.insert(index);
        self.draw_shader_id = Some(shader_id);
        self.geometry_id = geometry_id;
    }

    fn compile_hal_program(vm: &mut ScriptVm, io_self: ScriptObject) -> Option<(CompiledShader, CxDrawShaderKey)> {
        // not seen: compile. Uniform buffer indices start at 3 (0 = geometry, 1 = instances,
        // 2 = dyn uniforms)
        let dialect = vm.host.cx().hal.info.map_or(makepad_hal::dialect::NONE, |i| i.dialect);
        let vulkan = dialect == makepad_hal::dialect::SPIRV;
        let gl = dialect == makepad_hal::dialect::GLSL;
        let backend = match dialect {
            makepad_hal::dialect::SPIRV | makepad_hal::dialect::GLSL => ShaderBackend::Glsl,
            makepad_hal::dialect::HLSL => ShaderBackend::Hlsl,
            _ => ShaderBackend::Metal,
        };
        let supports_const_table = vm.host.cx().hal.info.map_or(
            true,
            |i| i.flags & makepad_hal::info_flags::SHADER_CONST_TABLE != 0,
        );
        let mut opts = crate::makepad_script::shader_compile::ShaderCompileOptions::new(
            backend,
            vm.host.cx().shader_const_table_mode() && supports_const_table,
            vulkan,
            false,
            true,
        );
        opts.max_sampler_anisotropy = vm.cx().max_sampler_anisotropy();
        opts.gles_complete = gl;
        opts.emit_source = vm.cx().draw_dialect_slot(dialect).is_none();
        opts.pick = vm.host.cx().pick_variants();
        // the GLSL is Vulkan's dedup key too, so a shader the check below finds needs no SPIR-V
        opts.defer_spirv = vulkan;
        let start = makepad_hal::clock_ns();
        let output = crate::makepad_script::shader_compile::compile_shader(vm, io_self, &opts);
        vm.host.cx_mut().draw_shaders.compile_stats.frontend_since(start);
        if output.has_errors() {
            DrawVars::log_shader_compile_failure(vm, io_self, &output);
            return None;
        }
        let code = if !opts.emit_source {
            CxDrawShaderKey::DialectIr { dialect, digest: output.ir_digest() }
        } else if vulkan || gl {
            let view = output.view();
            CxDrawShaderKey::Source(CxDrawShaderCode::Separate { vertex: view.glsl_vertex.to_owned(), fragment: view.glsl_fragment.to_owned() })
        } else { CxDrawShaderKey::Source(CxDrawShaderCode::Combined { code: output.combined().to_owned() }) };
        Some((output, code))
    }

    fn hal_shader_mapping(
        vm: &mut ScriptVm, io_self: ScriptObject, key: CxDrawShaderKey,
        mut output: CompiledShader, previous: Option<DrawShaderId>,
    ) -> Option<CxDrawShaderMapping> {
        let dialect = vm.cx().hal.info.map_or(makepad_hal::dialect::NONE, |i| i.dialect);
        let vulkan = dialect == makepad_hal::dialect::SPIRV;
        let hlsl = dialect == makepad_hal::dialect::HLSL;
        let gl = dialect == makepad_hal::dialect::GLSL;
        let source = vm.new_object_ref(io_self);
        let (code, dialect_ir) = match key {
            CxDrawShaderKey::Source(code) => (code, None),
            CxDrawShaderKey::DialectIr { dialect, digest } =>
                (CxDrawShaderCode::Combined { code: String::new() }, Some((dialect, digest))),
        };
        let mut mapping = CxDrawShaderMapping::from_shader_output(source, code, vm, &output);
        mapping.dialect_ir = dialect_ir;
        mapping.anisotropic_clamp = output.view().requests_anisotropy.then(|| vm.cx().max_sampler_anisotropy());
        mapping.pick_code = output.pick_code().map(str::to_owned);
        mapping.storage_buffers = output.view().storage_buffers.to_vec();
        mapping.storage_push_size = output.view().storage_push_size;
        if vulkan {
            let payload = |result: &crate::makepad_script::shader_ir_draw::IrDrawSpirvResult, multiview: bool| -> Result<Vec<u8>, String> {
                use crate::makepad_script::shader::{SamplerAddress, SamplerCoord, SamplerFilter, TextureType};
                let view = result.view();
                if let Some(error) = view.error { return Err(error.to_owned()); }
                let stage = &view.stages[0];
                let textures = mapping.textures.iter().map(|t| match t.tex_type {
                    TextureType::Texture2d => Ok(0), TextureType::TextureCube => Ok(1),
                    TextureType::Texture3d => Ok(makepad_hal::TEXTURE_SHAPE_3D), TextureType::Texture2dArray => Ok(2), TextureType::TextureDepth => Ok(3), TextureType::TextureDepthArray => Ok(4),
                    // a combined image sampler (its sampler in the descriptor layout)
                    TextureType::TextureVideo => Ok(6),
                    _ => Err("unsupported HAL Vulkan texture shape".to_owned()),
                }).collect::<Result<Vec<_>, _>>()?;
                let samplers: Vec<_> = mapping.samplers.iter().map(|s| makepad_hal::spirv::SpirvSampler {
                    filter: if s.filter == SamplerFilter::Nearest { 0 } else { 1 },
                    address: match s.address { SamplerAddress::Repeat => 0, SamplerAddress::ClampToEdge => 1, SamplerAddress::ClampToZero => 2, SamplerAddress::MirroredRepeat => 3 },
                    compare: s.compare, pixel: s.coord == SamplerCoord::Pixel, anisotropy: s.anisotropy as u32,
                }).collect();
                // the XR variant: the multiview stages, when its bindings are the window variant's
                // (the HAL binds one descriptor layout for both)
                let xr = &view.stages[1];
                let same = |a: &crate::makepad_script::shader_ir_draw::DrawSpirvView, b: &crate::makepad_script::shader_ir_draw::DrawSpirvView| {
                    a.info.texture_binding_base() == b.info.texture_binding_base() && a.info.sampler_binding_base() == b.info.sampler_binding_base()
                        && a.info.xr_depth_binding() == b.info.xr_depth_binding() && a.info.instance_binding() == b.info.instance_binding()
                        && a.info.pick_binding() == b.info.pick_binding() && a.info.pick_texture_base() == b.info.pick_texture_base()
                };
                let (xr_vertex, xr_fragment) = if multiview && !xr.vertex.is_empty() && same(stage, xr) { (xr.vertex.to_vec(), xr.fragment.to_vec()) } else { (Vec::new(), Vec::new()) };
                if multiview && xr_vertex.is_empty() {
                    crate::log!("Vulkan shader: no multiview stages ({}): its draws are left out of XR passes", if xr.vertex.is_empty() { "none compiled" } else { "bindings differ" });
                }
                Ok(makepad_hal::spirv::SpirvPipeline { xr_vertex, xr_fragment, vertex: stage.vertex.to_vec(), fragment: stage.fragment.to_vec(),
                    texture_base: stage.info.texture_binding_base(), sampler_base: stage.info.sampler_binding_base(),
                    depth_binding: stage.info.xr_depth_binding(), instance_binding: stage.info.instance_binding().unwrap_or(u32::MAX),
                    pick_binding: stage.info.pick_binding().unwrap_or(u32::MAX), pick_texture_base: stage.info.pick_texture_base().unwrap_or(u32::MAX),
                    sampler_textures: stage.info.sampler_textures().to_vec(), textures, samplers }.encode())
            };
            // the multiview stages only where XR passes render multiview: a headset of the HAL's own
            // (a remote one renders its eyes side by side)
            let flags = vm.host.cx().hal.info.map_or(0, |i| i.flags);
            use makepad_hal::info_flags::{MULTIVIEW, XR, XR_OFFSCREEN};
            let multiview = flags & MULTIVIEW != 0 && flags & XR != 0 && flags & XR_OFFSCREEN == 0;
            let start = makepad_hal::clock_ns();
            output.build_spirv(vm, multiview);
            vm.host.cx_mut().draw_shaders.compile_stats.backend_since(start);
            let Some(spirv) = output.spirv() else { return None };
            let normal = match payload(spirv, multiview) { Ok(bytes) => bytes, Err(e) => { crate::error!("Vulkan shader: {e}"); return None; } };
            let pick = match output.view().pick_spirv {
                Some(result) => match payload(result, false) { Ok(bytes) => Some(bytes), Err(e) => { crate::error!("Vulkan pick shader: {e}"); return None; } },
                None => None,
            };
            mapping.hal_code = Some(normal); mapping.hal_pick_code = pick;
        }
        if hlsl {
            use crate::makepad_script::shader::{SamplerAddress, SamplerFilter, TextureType};
            let CxDrawShaderCode::Combined { code: source } = &mapping.code else { return None };
            let textures = match mapping.textures.iter().map(|t| match t.tex_type {
                TextureType::Texture2d | TextureType::TextureVideo => Ok(0), TextureType::TextureCube => Ok(1),
                TextureType::Texture3d => Ok(makepad_hal::TEXTURE_SHAPE_3D), TextureType::Texture2dArray => Ok(2), TextureType::TextureDepth => Ok(3), TextureType::TextureDepthArray => Ok(4),
                _ => Err(()),
            }).collect::<Result<Vec<_>, _>>() {
                Ok(t) => t,
                Err(()) => { crate::error!("D3D11 shader: unsupported texture shape"); return None; }
            };
            let samplers: Vec<_> = mapping.samplers.iter().map(|s| makepad_hal::spirv::SpirvSampler {
                filter: if s.filter == SamplerFilter::Nearest { 0 } else { 1 },
                address: match s.address { SamplerAddress::Repeat => 0, SamplerAddress::ClampToEdge => 1, SamplerAddress::ClampToZero => 2, SamplerAddress::MirroredRepeat => 3 },
                compare: s.compare, pixel: false, anisotropy: s.anisotropy as u32,
            }).collect();
            let payload = |source: &str| makepad_hal::hlsl::HlslPipeline { source: source.to_owned(), textures: textures.clone(), samplers: samplers.clone() }.encode();
            mapping.hal_code = Some(payload(source));
            mapping.hal_pick_code = output.pick_code().map(payload);
        }
        if gl {
            if let Err(e) = set_gl_payloads(&mut mapping, &output) { crate::error!("{e}"); return None; }
        }
        // a dialect whose compiler a backend registered (`Cx::register_draw_dialect`): its payload
        // from the shader's IR, after deduplication by its digest
        if let Some(slot) = vm.cx().draw_dialect_slot(dialect) {
            // Slots identify a particular compiler registration. Replacing the compiler or
            // changing the lowered program after a live edit retries a previous failure.
            thread_local! {
                static FAILED: std::cell::RefCell<std::collections::HashMap<
                    (u64, LiveId), std::collections::HashSet<CxDrawShaderKey>,
                >> = Default::default();
            }
            let key = (slot, Self::pipeline_state_hash(vm.heap(), io_self));
            if FAILED.with(|failed| failed.borrow().get(&key).is_some_and(|codes| codes.contains(&mapping.cache_key()))) {
                return None;
            }
            let start = makepad_hal::clock_ns();
            output.build_dialect(vm, slot);
            vm.host.cx_mut().draw_shaders.compile_stats.backend_since(start);
            if let Some(code) = output.dialect_code() {
                mapping.hal_code = Some(code.to_vec());
            } else {
                FAILED.with(|failed| failed.borrow_mut().entry(key).or_default().insert(mapping.cache_key()));
                let sname = vm.heap().object_type_name_in_chain(io_self)
                    .map(|id| format!("{id}"))
                    .unwrap_or_else(|| format!("<obj {}>", io_self.index()));
                let report = format!("draw dialect {dialect} shader ({sname}): {}", output.dialect_error());
                crate::shader_error::note(report.clone());
                crate::error!("{report}");
                return None;
            }
        }
        if let Some(previous) = previous {
            // A sampler change recompiles from source, which does not contain a
            // live patch's current value. Keep it when the literal is the same.
            let old = &vm.cx().draw_shaders[previous.index].mapping.table_consts;
            for (current, prior) in mapping.table_consts.iter_mut().zip(old) {
                if current.ip == prior.ip && current.site == prior.site && current.doc == prior.doc
                    && current.initial == prior.initial && current.initial_color == prior.initial_color
                    && current.negated == prior.negated
                {
                    current.value = prior.value;
                    current.color = prior.color;
                }
            }
        }
        mapping.fill_scope_uniforms_buffer(vm.heap(), &vm.trap());
        Some(mapping)
    }

    fn recompile_shader_in_place(vm: &mut ScriptVm, index: usize) -> bool {
        let id = DrawShaderId { index };
        let source = vm.cx().draw_shaders[index].mapping.source.as_object();
        let Some((output, code)) = Self::compile_hal_program(vm, source) else { return false };
        let Some(mapping) = Self::hal_shader_mapping(vm, source, code, output, Some(id)) else { return false };
        let pipe = Self::pipeline_state_hash(vm.heap(), source);
        vm.cx_mut().replace_shader_mapping(id, pipe, mapping);
        true
    }
}

impl crate::cx::Cx {
    /// A backend registered with `Hal::register_backend` brings the compiler for its dialect: every
    /// draw shader compiled while the HAL names `dialect` gets its pipeline payload from
    /// `compiler`. A later registration for the same dialect replaces the earlier one. The
    /// dialects the tree compiles itself (MSL, SPIR-V, HLSL, GLSL) take none.
    #[cfg(not(relax))]
    pub fn register_draw_dialect(&mut self, dialect: u32, compiler: crate::makepad_script::shader_compile::DrawDialectCompiler) {
        use makepad_hal::dialect::{GLSL, HLSL, MSL, NONE, SPIRV};
        if matches!(dialect, NONE | MSL | SPIRV | HLSL | GLSL) {
            crate::error!("register_draw_dialect: dialect {dialect} is compiled by the tree's own backend");
            return;
        }
        let slot = crate::makepad_script::shader_compile::register_draw_dialect_slot(compiler);
        match self.hal.draw_dialects.iter_mut().find(|(d, _)| *d == dialect) {
            Some(entry) => entry.1 = slot,
            None => self.hal.draw_dialects.push((dialect, slot)),
        }
    }

    /// The registered compiler slot for `dialect`, if any (per-`Cx` registration first, then
    /// process-wide registration from `register_global_draw_dialect`).
    pub(crate) fn draw_dialect_slot(&self, dialect: u32) -> Option<u64> {
        if let Some((_, slot)) = self.hal.draw_dialects.iter().find(|(d, _)| *d == dialect) {
            return Some(*slot);
        }
        let global = crate::makepad_script::shader_compile::global_draw_dialect_slot(dialect);
        (global != 0).then_some(global)
    }

    /// Rebuild in the VM that owns each source. A draw can outlive that VM.
    pub(crate) fn rebuild_anisotropic_shaders(&mut self, clamp: u8) -> usize {
        let mut by_heap = std::collections::BTreeMap::<usize, Vec<usize>>::new();
        for (index, shader) in self.draw_shaders.shaders.iter().enumerate() {
            if shader.mapping.anisotropic_clamp.is_some_and(|old| old != clamp) {
                by_heap.entry(shader.mapping.source.heap_key()).or_default().push(index);
            }
        }

        let mut rebuilt = 0;
        let mut skipped = 0;
        for (heap, indices) in by_heap {
            let reached = self.with_vm_of_heap(heap, &mut |vm| {
                for &index in &indices {
                    if DrawVars::recompile_shader_in_place(vm, index) {
                        rebuilt += 1;
                    }
                }
            });
            if !reached {
                skipped += indices.len();
            }
        }
        if skipped > 0 {
            crate::log!("sampler clamp {clamp}: {skipped} shaders kept their programs because their source VM was unavailable");
        }
        if rebuilt > 0 {
            crate::log!("sampler clamp {clamp}: rebuilt {rebuilt} shaders in place");
        }
        rebuilt
    }

    /// The HAL draws with GLES now (`BackendChanged`): every draw shader is compiled for it under
    /// the same index, so the draws using it don't change, and makes its pipeline again.
    pub(crate) fn hal_recompile_shaders(&mut self) {
        // a shader that doesn't compile again has no pipeline, so its draws are left out
        for shader in self.draw_shaders.shaders.iter_mut() {
            shader.pipeline_id = None;
        }
        self.draw_shaders.compile_set.clear();
        self.draw_shaders.cache_code_to_shader.clear();
        if self.hal.info.is_none_or(|i| i.dialect != makepad_hal::dialect::GLSL) {
            crate::error!("hal: the HAL moved to a backend shaders can't be compiled for again");
            return;
        }
        // a Splash isolate's shader keeps its source in the isolate's heap, so it compiles there
        let mut heaps: Vec<usize> = self.draw_shaders.shaders.iter().map(|s| s.mapping.source.heap_key()).collect();
        heaps.sort_unstable();
        heaps.dedup();
        for heap in heaps {
            let mut compile = |vm: &mut ScriptVm| for index in 0..vm.host.cx().draw_shaders.shaders.len() {
                if vm.cx().draw_shaders[index].mapping.source.heap_key() == heap {
                    DrawVars::recompile_shader_in_place(vm, index);
                }
            };
            // The app's VM or a live isolate's. A heap no live VM owns compiles nothing.
            self.with_vm_of_heap(heap, &mut compile);
        }
    }
}

/// GLES's `PipelineCreate` payloads of a compiled shader: its own and its pick variant's.
fn set_gl_payloads(mapping: &mut CxDrawShaderMapping, output: &crate::makepad_script::shader_compile::CompiledShader) -> Result<(), String> {
    let view = output.view();
    let sources = view.glsl.ok_or("GL shader: no GLSL was generated")?;
    mapping.hal_code = Some(gl_payload(mapping, sources, false).map_err(|e| format!("GL shader: {e}"))?);
    mapping.hal_pick_code = match view.pick_glsl {
        Some(sources) => Some(gl_payload(mapping, sources, true).map_err(|e| format!("GL pick shader: {e}"))?),
        None => None,
    };
    Ok(())
}

fn gl_payload(mapping: &CxDrawShaderMapping, sources: &crate::makepad_script::shader_ir_glsl::GlslDrawSources, pick: bool) -> Result<Vec<u8>, String> {
    use crate::makepad_script::shader::{SamplerAddress, SamplerCoord, SamplerFilter, TextureType};
    use crate::makepad_script::makepad_shader::shader_output::{pick_twin_name, glsl_texture_uniform_name, GLSL_STAGE_FRAGMENT};
    use makepad_hal::glsl::{Attribute, GlslPipeline, PickTwin, Texture};
    let info = sources.info();
    let mut attributes = Vec::new();
    for (instance, inputs, prefix) in [(false, &mapping.geometries, "geom"), (true, &mapping.instances, "inst")] {
        if info.typed_geometry {
            for input in &inputs.inputs {
                // Matrix columns occupy consecutive attribute locations; the executor splits them.
                for column in 0..input.slots.div_ceil(4) {
                    attributes.push(Attribute { name: format!("{}_{}", prefix, input.id),
                        offset: input.byte_offset as u32 + column as u32 * 16,
                        format: input.attr_format as u32, lanes: (input.slots - column * 4).min(4) as u32, instance });
                }
            }
        } else {
            // the packed vec4 attributes the GL entry points declare; instance vec4s from
            // `instance_fetch_from` on are read from the instance word texture
            let slots = if instance { info.instance_slots } else { info.geometry_slots };
            let vec4s = slots.div_ceil(4);
            let count = if instance { info.instance_fetch_from.map_or(vec4s, |from| from.min(vec4s)) } else { vec4s };
            for i in 0..count {
                attributes.push(Attribute { name: format!("packed_{}_{}", if instance { "instance" } else { "geometry" }, i),
                    offset: i as u32 * 16, format: 3, lanes: (slots - i * 4).min(4) as u32, instance });
            }
        }
    }
    let mut blocks: Vec<String> = ["draw_callUniforms", "passUniforms", "draw_listUniforms", "userUniforms", "liveUniforms"]
        .into_iter().map(str::to_owned).collect();
    blocks.extend(mapping.uniform_buffers.iter().map(|b| b.block_name.clone()));
    let mut textures = Vec::with_capacity(mapping.glsl_texture_bindings.len());
    let mut pick_twins = Vec::new();
    let mut twin_mask = 0u32;
    for b in &mapping.glsl_texture_bindings {
        let t = mapping.textures.get(b.texture_slot as usize).ok_or("invalid GLES texture slot")?;
        let shape = match t.tex_type {
            TextureType::Texture2d | TextureType::TextureVideo => 0, TextureType::TextureCube => 1,
            TextureType::Texture3d => makepad_hal::TEXTURE_SHAPE_3D, TextureType::Texture2dArray => 2, TextureType::TextureDepth => 3, TextureType::TextureDepthArray => 4,
            _ => return Err("unsupported GLES texture shape".to_owned()),
        };
        let s = mapping.samplers.get(b.sampler_index as usize).ok_or("invalid GLES sampler index")?;
        let sampler = makepad_hal::spirv::SpirvSampler {
            filter: if s.filter == SamplerFilter::Nearest { 0 } else { 1 },
            address: match s.address { SamplerAddress::Repeat => 0, SamplerAddress::ClampToEdge => 1, SamplerAddress::ClampToZero => 2, SamplerAddress::MirroredRepeat => 3 },
            compare: s.compare, pixel: s.coord == SamplerCoord::Pixel, anisotropy: s.anisotropy as u32,
        };
        textures.push(Texture { name: b.uniform_name.clone(), slot: b.texture_slot, shape, stages: b.stages, sampler });
        // A size/load-only fragment binding can have no twin at link time.
        if pick && t.tex_type == TextureType::Texture2d && b.stages & GLSL_STAGE_FRAGMENT != 0 && b.texture_slot < 32 {
            let bit = 1u32 << b.texture_slot;
            if twin_mask & bit == 0 {
                pick_twins.push(PickTwin { name: pick_twin_name(&glsl_texture_uniform_name(t.id, 0)), slot: b.texture_slot });
                twin_mask |= bit;
            }
        }
    }
    Ok(GlslPipeline { vertex: sources.vertex().to_owned(), fragment: sources.fragment().to_owned(), blocks, attributes, textures, pick_twins,
        vertex_stride: mapping.geometry_stride_bytes() as u32,
        instance_stride: mapping.instances.total_slots as u32 * 4,
        instance_texture: info.instance_fetch_from.is_some(), pick }.encode())
}

/// The tests' shader: a quad of one tint.
#[cfg(test)]
const QUAD: &str = r#"
use mod.pod.*
use mod.math.*
use mod.shader
{
    geom: shader.vertex_buffer(vec2f, nil)
    rect: shader.instance(vec4f)
    tint: shader.instance(vec4f)
    vertex_pos: shader.vertex_position(vec4f)
    pixel: shader.fragment_output(0, vec4f)
    vertex: fn() { self.vertex_pos = vec4(self.rect.xy + self.geom * self.rect.zw, 0.0, 1.0) }
    fragment: fn() { self.pixel = self.tint }
}
"#;

#[cfg(test)]
mod compile_stats_tests {
    use super::QUAD;
    use crate::{cx::Cx, makepad_script::{apply::Apply, ScriptMod, ScriptNew}, DrawVars};

    /// Each draw object's ask counts by the cache that answered it or by the compiles behind
    /// it, until the stats are taken.
    #[test]
    fn compile_stats_count_cache_hits_and_compiles_until_taken() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        // Vulkan: Cx compiles its backend payload (SPIR-V) itself
        cx.hal_take_info(makepad_hal::HalInfo { dialect: makepad_hal::dialect::SPIRV, ..Default::default() });
        cx.with_vm(|vm| {
            vm.capture_errors();
            let quad = vm.eval(ScriptMod::new("", "", "stats_quad", 0, 0, QUAD, &[]));
            let child = vm.new_with_proto(quad);
            let twin = vm.eval(ScriptMod::new("", "", "stats_quad_twin", 0, 0, QUAD, &[]));
            let mut vars = DrawVars::script_new(vm);
            for value in [quad, quad, child.into(), twin] {
                vars.compile_shader(vm, &Apply::New, value);
            }
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:?}");
        });
        let stats = cx.hal_shader_compile_stats();
        assert_eq!((stats.compile_calls, stats.object_hits, stats.function_hits, stats.code_hits), (4, 1, 1, 1),
            "the quad compiles, then hits as itself, as its child's functions and as its twin's code: {stats:?}");
        assert_eq!((stats.ram_cache_hits(), stats.frontend_compiles, stats.backend_compiles), (3, 2, 1), "{stats:?}");
        assert!(stats.frontend_ns > 0 && stats.backend_ns > 0, "{stats:?}");
        assert!(stats.to_string().starts_with("shaders: calls=4 ram_hits=3 (object=1 functions=1 code=1) frontend=2("), "{stats}");
        assert_eq!(cx.take_hal_shader_compile_stats(), stats);
        assert_eq!(cx.hal_shader_compile_stats(), Default::default(), "taken: counting starts again from zero");
    }
}

#[cfg(all(test, not(relax)))]
mod tests {
    use super::QUAD;
    use crate::{
        cx::Cx,
        draw_shader::{CxDrawShaderCode, CxDrawShaderKey},
        makepad_live_id::*,
        makepad_script::{
            apply::Apply,
            makepad_shader::{shader_ir::IrModule, shader_output::ShaderOutput, shader_types::ShaderTypes},
            ScriptMod, ScriptNew,
        },
        DrawVars,
    };

    /// What the hook saw, as its payload: a marker, the io count, the slots of the `tint`
    /// instance (read through `types`) and whether `ir` holds the shader's functions.
    fn reflect(output: &ShaderOutput, ir: &mut IrModule, types: &dyn ShaderTypes) -> Result<Vec<u8>, String> {
        let tint = output.io.iter().find(|io| io.name == id!(tint)).ok_or("no tint io")?;
        let functions = ir.functions.len();
        // the IR is the compiler's own copy to extend
        ir.functions.clear();
        Ok(vec![b'S', output.io.len() as u8, types.type_data(tint.ty).ty.slots() as u8, (functions > 0) as u8])
    }

    fn refuse(_: &ShaderOutput, _: &mut IrModule, _: &dyn ShaderTypes) -> Result<Vec<u8>, String> {
        Err("refused".to_owned())
    }

    /// The quad compiled by a new Cx whose HAL names `dialect`, after `setup`: its payload and
    /// code, or None when no shader was made.
    fn compile(dialect: u32, setup: impl FnOnce(&mut Cx)) -> Option<(Option<Vec<u8>>, CxDrawShaderKey)> {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.hal_take_info(makepad_hal::HalInfo { dialect, ..Default::default() });
        setup(&mut cx);
        let vars = cx.with_vm(|vm| {
            vm.capture_errors();
            let value = vm.eval(ScriptMod::new("", "", "dialect_quad", 0, 0, QUAD, &[]));
            let mut vars = DrawVars::script_new(vm);
            vars.compile_shader(vm, &Apply::New, value);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:?}");
            vars
        });
        let mapping = &cx.draw_shaders[vars.draw_shader_id?.index].mapping;
        Some((mapping.hal_code.clone(), mapping.cache_key()))
    }

    #[test]
    fn globally_registered_dialect_compiler_serves_each_new_context() {
        use crate::makepad_script::shader_compile::register_global_draw_dialect;
        const CUSTOM: u32 = u32::MAX;
        let slot = register_global_draw_dialect(CUSTOM, reflect);
        for _ in 0..2 {
            let (payload, _) = compile(CUSTOM, |cx| assert_eq!(cx.draw_dialect_slot(CUSTOM), Some(slot))).unwrap();
            assert_eq!(payload.unwrap()[0], b'S');
        }
        assert!(compile(CUSTOM, |cx| cx.register_draw_dialect(CUSTOM, refuse)).is_none());
    }

    #[test]
    fn source_free_dialect_deduplicates_only_equal_programs_and_layouts() {
        let dialect = makepad_hal::dialect::SASS;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.hal_take_info(makepad_hal::HalInfo { dialect, ..Default::default() });
        cx.register_draw_dialect(dialect, reflect);
        cx.with_vm(|vm| {
            let value = vm.eval(ScriptMod::new("", "", "source_free", 0, 0, QUAD, &[]));
            let (output, code) = DrawVars::compile_hal_program(vm, value.as_object().unwrap()).unwrap();
            assert!(output.combined().is_empty() && output.pick_code().is_none() && output.glsl().is_none());
            assert!(matches!(code, CxDrawShaderKey::DialectIr { digest, .. } if digest == output.ir_digest()));
            let changed = QUAD.replace("= self.tint", "= self.tint * 0.5");
            let layout = QUAD.replace("tint:", "extra: shader.uniform(vec4f)\n    tint:");
            let mut vars = DrawVars::script_new(vm);
            for (name, source) in [("first", QUAD), ("second", QUAD), ("changed", &changed), ("layout", &layout)] {
                let value = vm.eval(ScriptMod::new("", "", name, 0, 0, source, &[]));
                vars.compile_shader(vm, &Apply::New, value);
            }
        });
        let stats = cx.hal_shader_compile_stats();
        assert_eq!((stats.code_hits, stats.backend_compiles), (1, 3), "{stats:?}");
        assert_eq!(cx.draw_shaders.cache_code_to_shader.len(), 3);
    }

    #[test]
    fn registered_dialect_compiler_fills_hal_code() {
        use makepad_hal::dialect::{NONE, SASS, SPIRV};
        let (today_payload, today_code) = compile(NONE, |_| {}).expect("the quad compiles with no dialect");
        assert!(today_payload.is_none(), "no dialect: no payload");
        assert!(matches!(&today_code, CxDrawShaderKey::Source(CxDrawShaderCode::Combined { code }) if !code.is_empty()), "no dialect: the text is the shader's code");

        let (payload, code) = compile(SASS, |cx| cx.register_draw_dialect(SASS, reflect)).expect("a registered dialect compiles");
        let bytes = payload.clone().expect("the hook's payload is the shader's HAL code");
        assert_eq!((bytes[0], bytes[2], bytes[3]), (b'S', 4, 1), "the hook's payload: its marker, tint's 4 slots through `types`, the shader's IR");
        assert!(bytes[1] >= 5, "the hook sees every io of the shader (geom, rect, tint, vertex_pos, pixel): {}", bytes[1]);
        assert!(matches!(code, CxDrawShaderKey::DialectIr { dialect: SASS, digest } if digest != [0; 32]));

        let (unregistered, unregistered_code) = compile(SASS, |_| {}).expect("an unregistered dialect compiles as today");
        assert!(unregistered.is_none() && unregistered_code == today_code, "an unregistered dialect behaves as today");

        assert!(compile(SASS, |cx| cx.register_draw_dialect(SASS, refuse)).is_none(), "a refusing hook leaves the shader unmade");
        let (replaced, _) = compile(SASS, |cx| { cx.register_draw_dialect(SASS, refuse); cx.register_draw_dialect(SASS, reflect); }).expect("a later registration replaces");
        assert_eq!(replaced, payload, "the later registration's payload");

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.register_draw_dialect(SPIRV, reflect);
        assert!(cx.draw_dialect_slot(SPIRV).is_none(), "a dialect the tree compiles takes no hook");
    }
}
