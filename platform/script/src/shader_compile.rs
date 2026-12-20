//! Complete shader operations. Compiler state never leaves this module's result.
use relax_api::{relax_api, sync::Mutex};
use crate::{
    heap::ScriptHeap,
    shader_backend::ShaderBackend,
    shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions},
    shader_output::{
        ScopeUniformSource, ShaderIo, ShaderOutput, ShaderSampler, ShaderTableConst,
        UniformBufferBindings,
    },
    value::{ScriptObject, ScriptValue},
    vm::ScriptVm,
};
use makepad_live_id::*;

/// A shader fn whose body the host builds as IR ([`ScriptVm::set_shader_ir_fn`]):
/// code the host has as data (a compiled kernel's program), never as source
/// text. The script fn gives the name and the parameters; the body returns f32.
pub trait ShaderIrFn {
    /// The body's identity: shaders with equal keys compile equal bodies.
    fn key(&self) -> u64;
    /// Builds `f`'s body (its params are set from the script fn's
    /// signature, its result type is f32). Helper functions it calls go
    /// into `ir` first.
    fn build(&self, ir: &mut makepad_shader::shader_ir::IrModule, f: &mut makepad_shader::shader_ir::IrFunction) -> Result<(), String>;
}

/// Builds a HAL pipeline payload for a dialect the tree's own backends do not cover
/// (`Cx::register_draw_dialect`): `output` is the compiled shader (the shader crate's output, as
/// `NvDrawBinary::compile` takes it), `ir` a copy of its module the compiler may extend with its
/// own entries, `types` the types its ios name. An `Err` is the compiler's own text; the shader
/// then has no pipeline.
pub type DrawDialectCompiler = fn(
    output: &makepad_shader::shader_output::ShaderOutput,
    ir: &mut makepad_shader::shader_ir::IrModule,
    types: &dyn makepad_shader::shader_types::ShaderTypes,
) -> Result<Vec<u8>, String>;

#[relax_api(loader = "native host registers draw dialect compilers; JIT code calls CompiledShader::build_dialect by slot id")]
static DRAW_DIALECT_COMPILERS: Mutex<Vec<DrawDialectCompiler>> = Mutex::new(Vec::new());

#[relax_api(loader = "native host registers process-wide dialect -> compiler slot mappings; JIT code queries them by dialect id")]
static GLOBAL_DRAW_DIALECTS: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());

/// Registers `compiler` on the owning side and returns its opaque non-zero slot token so
/// [`CompiledShader::build_dialect`] can invoke it across the Relax boundary with plain data.
#[relax_api(loader = "native host registers draw dialect compilers; JIT code calls CompiledShader::build_dialect by slot id")]
pub fn register_draw_dialect_slot(compiler: DrawDialectCompiler) -> u64 {
    let mut table = DRAW_DIALECT_COMPILERS.lock().unwrap_or_else(|e| e.into_inner());
    relax_api::process_heap(|| table.push(compiler));
    table.len() as u64
}

/// Registers `compiler` for `dialect` process-wide so every `Cx` opened against that HAL dialect
/// compiles draw shaders with `compiler` (unless overridden per `Cx`).
#[relax_api(loader = "native host registers process-wide draw dialect compilers; JIT code resolves them via global_draw_dialect_slot")]
pub fn register_global_draw_dialect(dialect: u32, compiler: DrawDialectCompiler) -> u64 {
    let slot = register_draw_dialect_slot(compiler);
    let mut map = GLOBAL_DRAW_DIALECTS.lock().unwrap_or_else(|e| e.into_inner());
    match map.iter_mut().find(|(d, _)| *d == dialect) {
        Some(entry) => entry.1 = slot,
        None => relax_api::process_heap(|| map.push((dialect, slot))),
    }
    slot
}

/// Returns the process-wide compiler slot registered for `dialect`, or `0` if none.
#[relax_api(run)]
pub fn global_draw_dialect_slot(dialect: u32) -> u64 {
    let map = GLOBAL_DRAW_DIALECTS.lock().unwrap_or_else(|e| e.into_inner());
    map.iter().find(|(d, _)| *d == dialect).map_or(0, |(_, slot)| *slot)
}

/// Platform policy; all compiler work executes on the owning side.
#[relax_api(plain, run)]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ShaderCompileOptions {
    pub backend: ShaderBackend,
    /// Maximum anisotropy allowed for draw-shader texture samples.
    pub max_sampler_anisotropy: u8,
    pub const_table: bool,
    pub use_vulkan: bool,
    pub glsl_webgl2: bool,
    pub gles_complete: bool,
    pub live_literals: bool,
    pub pick: bool,
    /// Also builds the XR variant: WGSL's multiview source, or SPIR-V's multiview stages.
    pub xr: bool,
    /// Vulkan: leaves the SPIR-V for [`CompiledShader::build_spirv`], once the GLSL (the dedup key)
    /// shows the shader is new.
    pub defer_spirv: bool,
    pub emit_source: bool,
    pub uniform_packing: makepad_shader::uniform_packing::UniformPacking,
}
impl ShaderCompileOptions {
    #[inline]
    pub fn new(
        backend: ShaderBackend,
        const_table: bool,
        use_vulkan: bool,
        glsl_webgl2: bool,
        live_literals: bool,
    ) -> Self {
        Self {
            backend,
            max_sampler_anisotropy: 16,
            const_table,
            use_vulkan,
            glsl_webgl2,
            gles_complete: false,
            live_literals,
            pick: false,
            xr: false,
            defer_spirv: false,
            emit_source: true,
            uniform_packing: makepad_shader::uniform_packing::UniformPacking::Std140,
        }
    }
}

/// Finished code and reflection, with no public path back to AST/IR state.
/// References returned by accessors borrow this owner.
#[relax_api(handle, run)]
pub struct CompiledShader {
    state: ShaderOutput,
    ir_digest: [u8; 32],
    diagnostics: String,
    combined: String,
    pick_code: Option<String>,
    glsl: Option<makepad_shader::shader_ir_glsl::GlslDrawSources>,
    pick_glsl: Option<makepad_shader::shader_ir_glsl::GlslDrawSources>,
    spirv: Option<makepad_shader::shader_ir_draw::IrDrawSpirvResult>,
    pick_spirv: Option<makepad_shader::shader_ir_draw::IrDrawSpirvResult>,
    rust: Option<makepad_shader::shader_ir_rust::RustShaderSource>,
    dialect_code: Option<Vec<u8>>,
    dialect_error: String,
    bindings: UniformBufferBindings,
    varying_total_slots: usize,
}

/// [`CompiledShader::view`]: a finished compile as plain data (borrowed from the owner).
#[relax_api(plain, run)]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CompiledShaderView<'a> {
    pub storage_buffers: &'a [makepad_shader::shader_ir_compute::ComputeBufferBinding],
    pub storage_push_size: u32,
    pub has_errors: bool,
    pub requests_anisotropy: bool,
    pub error_report: &'a str,
    pub combined: &'a str,
    pub pick_code: Option<&'a str>,
    pub glsl: Option<&'a makepad_shader::shader_ir_glsl::GlslDrawSources>,
    pub pick_glsl: Option<&'a makepad_shader::shader_ir_glsl::GlslDrawSources>,
    pub spirv: Option<&'a makepad_shader::shader_ir_draw::IrDrawSpirvResult>,
    pub pick_spirv: Option<&'a makepad_shader::shader_ir_draw::IrDrawSpirvResult>,
    pub rust: Option<&'a makepad_shader::shader_ir_rust::RustShaderSource>,
    pub table_consts: &'a [ShaderTableConst],
    pub varying_total_slots: usize,
    /// GLSL backend: the two stages ("" for other backends).
    pub glsl_vertex: &'a str,
    pub glsl_fragment: &'a str,
    pub dialect_code: &'a [u8],
    pub has_dialect_code: bool,
    pub dialect_error: &'a str,
}

#[inline]
#[relax_api(run)]
pub fn compile_shader(
    vm: &mut ScriptVm,
    shader: ScriptObject,
    options: &ShaderCompileOptions,
) -> CompiledShader {
    let mut opts = IrCompileOptions::new(
        options.backend,
        options.const_table,
        options.use_vulkan,
        options.glsl_webgl2,
        options.live_literals,
    );
    opts.max_sampler_anisotropy = options.max_sampler_anisotropy;
    let mut state = compile_draw_shader_ir_with(vm, shader, &opts);
    state.set_pick(options.pick);
    let mut combined = String::new();
    let mut pick_code = None;
    let mut glsl = None;
    let mut pick_glsl = None;
    let mut spirv = None;
    let mut pick_spirv = None;
    let mut rust = None;
    if !state.has_errors() && options.emit_source {
        match options.backend {
            ShaderBackend::Metal => {
                combined = makepad_shader::shader_ir_metal::metal_draw_source(&state, vm, false);
                if options.pick {
                    pick_code = Some(makepad_shader::shader_ir_metal::metal_draw_source(
                        &state, vm, true,
                    ));
                }
            }
            ShaderBackend::Hlsl => {
                combined = makepad_shader::shader_ir_hlsl::hlsl_draw_source(&state, vm);
                if options.pick {
                    pick_code = Some(makepad_shader::shader_ir_hlsl::hlsl_draw_pick_source(&state, vm));
                }
            }
            ShaderBackend::Glsl => {
                if options.use_vulkan && !options.defer_spirv {
                    spirv = Some(makepad_shader::shader_ir_draw::draw_spirv_result(
                        &state, vm, options.xr,
                    ));
                    if options.pick {
                        pick_spirv = Some(makepad_shader::shader_ir_draw::draw_pick_spirv_result(&state, vm));
                    }
                }
                // Vulkan also uses the GLSL source as its existing platform cache key.
                glsl = Some(if options.gles_complete {
                    makepad_shader::shader_ir_glsl::gles_draw_sources(&mut state, vm, false)
                } else {
                    makepad_shader::shader_ir_glsl::glsl_draw_sources(&mut state, vm)
                });
                if options.gles_complete && options.pick {
                    pick_glsl = Some(makepad_shader::shader_ir_glsl::gles_draw_sources(&mut state, vm, true));
                }
            }
            ShaderBackend::Wgsl => {
                match makepad_shader::shader_ir_wgsl::draw_wgsl(&state, vm, options.xr) {
                    Ok((source, _)) => combined = source,
                    Err(error) => state.push_error(error),
                }
            }
            ShaderBackend::Rust => {
                rust = Some(makepad_shader::shader_ir_rust::rust_shader_source(
                    &state, vm,
                ))
            }
        }
    }
    if !state.has_errors() {
        let ir = &state.ir;
        state.compiled.return_facts = ir
            .functions
            .iter()
            .filter(|func| func.entry.is_none())
            .filter_map(|func| makepad_shader::return_facts(func, ir))
            .collect();
    }
    let bindings = state.get_uniform_buffer_bindings(vm.heap());
    let diagnostics = if state.has_errors() {
        state.error_report()
    } else {
        String::new()
    };
    let ir_digest = if !options.emit_source && !state.has_errors() {
        draw_ir_digest(&state.compiled, &bindings, vm)
    } else {
        [0; 32]
    };
    let result = CompiledShader {
        ir_digest,
        state,
        diagnostics,
        combined,
        pick_code,
        glsl,
        pick_glsl,
        spirv,
        pick_spirv,
        rust,
        dialect_code: None,
        dialect_error: String::new(),
        bindings,
        varying_total_slots: 0,
    };
    result
}

#[relax_api(run)]
impl CompiledShader {
    /// In-process code identity of a source-free compile, zero for text backends.
    #[relax_api(run)]
    pub fn ir_digest(&self) -> [u8; 32] {
        self.ir_digest
    }


    /// Say when a shader inlines to more source than a D3D compile handles
    /// quickly. ANGLE on D3D (Windows browsers) and native D3D inline every
    /// call, so a helper called at several sites is compiled once per site:
    /// measured cold on ANGLE D3D11, about 40 KB inlined links in under a
    /// second while 350-500 KB takes 5-13 s, which stalls the frame that
    /// first draws it. The fix is in the shader: one call site in a loop over
    /// its arguments instead of several (a normal from 4 offsets, two rays a
    /// pixel), so the heaviest functions are named with their copy counts.
    #[relax_api(run)]
    pub fn warn_inline_size(&self, vm: &ScriptVm, io_self: ScriptObject) {
        const WARN_INLINED_BYTES: usize = 128 * 1024;
        let Some(src) = self.glsl() else {
            return;
        };
        let total = src.inline_bytes();
        if total <= WARN_INLINED_BYTES {
            return;
        }
        let name = vm
            .heap()
            .object_type_name_in_chain(io_self)
            .map(|id| format!("{}", id))
            .unwrap_or_else(|| format!("<script object {}>", io_self.index()));
        let heaviest: Vec<String> = (0..src.inline_function_count())
            .map(|i| {
                format!(
                    "{} inlined {}x ({} B each)",
                    src.inline_function_name(i),
                    src.inline_function_copies(i),
                    src.inline_function_bytes(i)
                )
            })
            .collect();
        makepad_error_log::warning!(
            "shader '{}' inlines to {} KB (D3D compiles every call site: seconds on Windows browsers; keep it under {} KB): {}",
            name,
            total / 1024,
            WARN_INLINED_BYTES / 1024,
            heaviest.join(", ")
        );
    }

    /// The SPIR-V a `defer_spirv` compile left out, with the XR stages when `xr`.
    #[relax_api(run)]
    pub fn build_spirv(&mut self, vm: &ScriptVm, xr: bool) {
        if self.state.has_errors() {
            return;
        }
        self.spirv = Some(makepad_shader::shader_ir_draw::draw_spirv_result(&self.state, vm, xr));
        if self.state.pick() {
            self.pick_spirv = Some(makepad_shader::shader_ir_draw::draw_pick_spirv_result(&self.state, vm));
        }
    }

    /// Runs the dialect compiler registered at `slot` on a copy of this shader's IR, storing the
    /// payload in `dialect_code` or the error message in `dialect_error`. Crosses Relax with plain
    /// arguments only (like `build_spirv`).
    #[relax_api(run)]
    pub fn build_dialect(&mut self, vm: &ScriptVm, slot: u64) {
        self.dialect_code = None;
        self.dialect_error.clear();
        if self.state.has_errors() {
            self.dialect_error = self.diagnostics.clone();
            return;
        }
        let compiler = {
            let table = DRAW_DIALECT_COMPILERS.lock().unwrap_or_else(|e| e.into_inner());
            slot.checked_sub(1).and_then(|i| table.get(i as usize).copied())
        };
        let Some(compiler) = compiler else {
            self.dialect_error = format!("unregistered draw dialect slot {slot}");
            return;
        };
        // The compiler is the host's, and what it keeps (a shader cache) outlives this program:
        // it runs on the process heap, and its result is copied into the program's heap, where
        // this shader lives (a free goes by address, so the host's copy drops from here).
        let result = relax_api::process_heap(|| {
            let mut ir = self.state.ir.clone();
            compiler(&self.state.compiled, &mut ir, vm)
        });
        match result {
            Ok(bytes) => self.dialect_code = Some(bytes.as_slice().to_vec()),
            Err(err) => self.dialect_error.push_str(&err),
        }
    }

    /// The finished compile as plain data, in one call: the code, diagnostics and table
    /// constants a platform needs (the accessors below read it; under Relax they are compiled on
    /// the caller's side, so this is the only crossing).
    #[inline]
    #[relax_api(run)]
    pub fn view(&self) -> CompiledShaderView<'_> {
        CompiledShaderView {
            storage_buffers: &self.state.storage_buffers,
            storage_push_size: self.state.storage_push_size,
            has_errors: self.state.has_errors(),
            requests_anisotropy: self.state.requests_anisotropy,
            error_report: &self.diagnostics,
            combined: &self.combined,
            pick_code: self.pick_code.as_deref(),
            glsl: self.glsl.as_ref(),
            pick_glsl: self.pick_glsl.as_ref(),
            spirv: self.spirv.as_ref(),
            pick_spirv: self.pick_spirv.as_ref(),
            rust: self.rust.as_ref(),
            table_consts: self.state.table_consts(),
            varying_total_slots: self.varying_total_slots,
            glsl_vertex: self.glsl.as_ref().map_or("", |g| g.vertex()),
            glsl_fragment: self.glsl.as_ref().map_or("", |g| g.fragment()),
            dialect_code: self.dialect_code.as_deref().unwrap_or(&[]),
            has_dialect_code: self.dialect_code.is_some(),
            dialect_error: &self.dialect_error,
        }
    }
    #[inline(always)]
    pub fn varying_total_slots(&self) -> usize {
        self.view().varying_total_slots
    }
    pub fn ast_function_count(&self) -> usize {
        self.state.ast_functions
    }
    pub fn function_count(&self) -> usize {
        self.state.ir.functions.len()
    }
    #[inline(always)]
    pub fn has_errors(&self) -> bool {
        self.view().has_errors
    }
    #[inline(always)]
    pub fn error_report(&self) -> &str {
        self.view().error_report
    }
    #[inline(always)]
    pub fn combined(&self) -> &str {
        self.view().combined
    }
    #[inline(always)]
    pub fn pick_code(&self) -> Option<&str> {
        self.view().pick_code
    }
    #[inline(always)]
    pub fn glsl(&self) -> Option<&makepad_shader::shader_ir_glsl::GlslDrawSources> {
        self.view().glsl
    }
    #[inline(always)]
    pub fn spirv(&self) -> Option<&makepad_shader::shader_ir_draw::IrDrawSpirvResult> {
        self.view().spirv
    }
    #[inline(always)]
    pub fn rust(&self) -> Option<&makepad_shader::shader_ir_rust::RustShaderSource> {
        self.view().rust
    }
    #[inline(always)]
    pub fn dialect_code(&self) -> Option<&[u8]> {
        let v = self.view();
        v.has_dialect_code.then_some(v.dialect_code)
    }
    #[inline(always)]
    pub fn dialect_error(&self) -> &str {
        self.view().dialect_error
    }
    pub(crate) fn io(&self) -> &[ShaderIo] {
        self.state.io()
    }
    pub(crate) fn samplers(&self) -> &[ShaderSampler] {
        self.state.samplers()
    }
    pub(crate) fn scope_uniforms(&self) -> &[ScopeUniformSource] {
        self.state.scope_uniforms()
    }
    #[inline(always)]
    pub fn table_consts(&self) -> &[ShaderTableConst] {
        self.view().table_consts
    }
    pub(crate) fn folded_sites(&self) -> &[crate::literal::LiteralSite] {
        self.state.folded_sites()
    }
    pub(crate) fn uniform_buffer_bindings(&self) -> &UniformBufferBindings {
        &self.bindings
    }
    pub(crate) fn backend(&self) -> ShaderBackend {
        self.state.backend()
    }
    pub(crate) fn glsl_texture_bindings(&self) -> &[makepad_shader::shader_output::GlslTextureBinding] {
        &self.state.glsl_texture_bindings
    }
    pub(crate) fn uses_time(&self) -> bool {
        self.state.uses_time()
    }
    pub(crate) fn return_facts(&self) -> &[makepad_shader::FnReturnFacts] {
        self.state.return_facts()
    }
    #[relax_api(run)]
    pub fn find_vertex_buffer_object(
        &self,
        vm: &ScriptVm,
        shader: ScriptObject,
    ) -> Option<ScriptObject> {
        self.state.find_vertex_buffer_object(vm, shader)
    }
    #[cfg(not(all(target_arch = "wasm32", makepad_precompiled_shaders)))]
    pub(crate) fn reached_functions(&self) -> impl Iterator<Item = ScriptObject> + '_ {
        self.state
            .ir
            .functions
            .iter()
            .filter_map(|f| self.state.function_object(f.fnobj))
    }
    /// The script bodies whose functions this compile reached, one of those functions' ips per
    /// body, appended to `out`: with `shader_reached_key`, what a shader cached by its draw
    /// object's own functions (`shader_functions_hash`) also depends on (a helper fn in another
    /// module is reached, but not in that hash).
    #[cfg(not(all(target_arch = "wasm32", makepad_precompiled_shaders)))]
    #[relax_api(run)]
    pub fn reached_bodies_into(&self, heap: &ScriptHeap, out: &mut crate::object_heap::ScriptIpsOut) {
        let mut bodies = Vec::new();
        for ip in self.reached_functions().filter_map(|f| heap.as_fn(f)?.script_ip()) {
            if !bodies.contains(&ip.body) {
                bodies.push(ip.body);
                out.push(&ip);
            }
        }
    }
}

/// What the code at `ips` is now (`ScriptCode::fn_content_key` of each, folded): equal to the
/// key taken at a compile while none of their bodies got new text since
/// (`CompiledShader::reached_bodies_into`).
#[relax_api(run)]
pub fn shader_reached_key(code: &crate::vm::ScriptCode, ips: &[crate::value::ScriptIp]) -> u64 {
    let mut key = LiveId(LiveId::SEED);
    for &ip in ips {
        key = key.bytes_append(&code.fn_content_key(ip).to_le_bytes());
    }
    key.0
}

#[relax_api(run)]
pub fn shader_functions_hash(
    heap: &ScriptHeap,
    code: &crate::vm::ScriptCode,
    obj: ScriptObject,
) -> LiveId {
    let mut hash = LiveId(LiveId::SEED);
    for key in [id!(color_format), id!(blend_op)] {
        hash = hash.id_append(key);
        if let Some(v) = heap.value(obj, key.into(), crate::trap::NoTrap).as_id() {
            hash = hash.id_append(v);
        }
    }
    if heap.value(obj, id!(precise_math).into(), crate::trap::NoTrap).as_bool() == Some(true) {
        hash = hash.id_append(id!(precise_math));
    }
    // The shader inputs the object declares (`instance(..)`, `uniform(..)`, ..), each by its
    // nearest declaration: the kind and type of each are code too (`color: instance(..)` made
    // `uniform(..)` in a module that defines none of these functions is another shader). A plain
    // value is not: objects that only set values share their base's shader.
    let mut declared: Vec<(LiveId, u64, u64)> = Vec::new();
    let pods = &code.builtins.pod;
    // the pod type the shader gives a value (`get_scope_value_pod_type`)
    let type_of = |v: ScriptValue| -> u64 {
        let ty = pods.value_to_exact_type(v)
            .or_else(|| v.is_color().then_some(pods.pod_vec4f))
            .or_else(|| v.as_pod().map(|p| heap.pods[p].ty));
        ty.map_or(0, |ty| 1 + ty.index as u64)
    };
    let mut current = Some(obj);
    while let Some(obj) = current {
        for entry in heap.map_entries(obj) {
            if let Some(fn_obj) = entry.value.as_object() {
                if let Some(fn_ptr) = heap.as_fn(fn_obj) {
                    if let Some(key) = entry.key.as_id() {
                        hash = hash.id_append(key);
                    }
                    if let Some(ip) = fn_ptr.script_ip() {
                        hash = hash.bytes_append(&code.fn_content_key(ip).to_le_bytes());
                    }
                    if let Some(ext) = code.shader_ir_fns.borrow().get(&fn_obj) {
                        hash = hash.bytes_append(&ext.key().to_le_bytes());
                    }
                    continue;
                }
            }
            let Some(key) = entry.key.as_id() else { continue };
            let Some((io, proto)) = entry.value.as_object().and_then(|o| Some((heap.as_shader_io(o)?, heap.proto(o)))) else { continue };
            if !declared.iter().any(|d| d.0 == key) {
                declared.push((key, io.0 as u64, type_of(proto)));
            }
        }
        current = heap.proto(obj).as_object();
    }
    // by name: where in the chain a declaration sits is not code
    declared.sort_unstable_by_key(|d| d.0 .0);
    for (key, io, ty) in declared {
        hash = hash.id_append(key).bytes_append(&io.to_le_bytes()).bytes_append(&ty.to_le_bytes());
    }
    hash
}

/// Hash the lowered program in declaration order. Function objects and pod ids
/// belong to a particular heap, so use IR indices and resolved layouts instead.
/// This key lives only as long as the process (no persisted hash ABI).
fn draw_ir_digest(
    output: &makepad_shader::shader_output::ShaderOutput,
    bindings: &UniformBufferBindings,
    types: &dyn makepad_shader::shader_types::ShaderTypes,
) -> [u8; 32] {
    use makepad_shader::{
        shader_ir::{ExprKind, IrIoBinding, IrLit, Stmt},
        shader_schema::{ShaderEnumVariant, ShaderField, ShaderTypeData, ShaderTypeKind},
    };
    use std::{collections::hash_map::DefaultHasher, hash::{Hash, Hasher}, mem::discriminant};

    // Four domain-separated streams over the same fields, without allocating
    // a serialization or formatting floats or names.
    struct Digest([DefaultHasher; 4]);
    impl Hasher for Digest {
        fn write(&mut self, bytes: &[u8]) {
            for lane in &mut self.0 { lane.write(bytes); }
        }
        fn finish(&self) -> u64 { self.0[0].finish() }
    }
    fn fields(h: &mut Digest, fields: &[ShaderField]) {
        fields.len().hash(h);
        for f in fields {
            f.name.hash(h);
            layout(h, &f.ty.data);
        }
    }
    fn layout(h: &mut Digest, data: &ShaderTypeData) {
        use ShaderTypeKind::*;
        (data.name, discriminant(&data.ty)).hash(h);
        match &data.ty {
            Vec(v) => (*v as u8).hash(h),
            Mat(m) => (*m as u8).hash(h),
            Packed(p) => (*p as u8).hash(h),
            Struct { align_of, size_of, fields: members } => {
                (align_of, size_of).hash(h);
                fields(h, members);
            }
            Enum { align_of, size_of, variants } => {
                (align_of, size_of, variants.len()).hash(h);
                for v in variants {
                    (v.name, discriminant(&v.variant)).hash(h);
                    match &v.variant {
                        ShaderEnumVariant::Bare => {}
                        ShaderEnumVariant::Named { fields: members } => fields(h, members),
                        ShaderEnumVariant::Tuple { items } => {
                            items.len().hash(h);
                            for item in items { layout(h, &item.data); }
                        }
                    }
                }
            }
            FixedArray { align_of, size_of, len, ty } => {
                (align_of, size_of, len).hash(h);
                layout(h, &ty.data);
            }
            VariableArray { align_of, ty } => {
                align_of.hash(h);
                layout(h, &ty.data);
            }
            Void | ArrayBuilder | UndefinedStruct | F32 | F16 | U32 | I32 | Bool | AtomicU32 |
            AtomicI32 | BF16 | I8 | U8 | I16 | U16 | I64 | U64 => {}
        }
    }
    fn statements(h: &mut Digest, body: &[Stmt]) {
        use Stmt::*;
        body.len().hash(h);
        for stmt in body {
            discriminant(stmt).hash(h);
            match stmt {
                Local(a, b) | Assign(a, b) => (a, b).hash(h),
                CompoundAssign(a, op, b) => (a, *op as u8, b).hash(h),
                Expr(e) | Return(e) => e.hash(h),
                If(e, yes, no) => { e.hash(h); statements(h, yes); statements(h, no); }
                For(i, a, b, block) => { (i, a, b).hash(h); statements(h, block); }
                Loop(block) => statements(h, block),
                Break | Continue | Discard => {}
            }
        }
    }
    let h = &mut Digest(std::array::from_fn(|i| {
        let mut lane = DefaultHasher::new();
        lane.write_u8(i as u8);
        lane
    }));
    (output.pick, output.uses_time, output.uses_derivatives, output.io.len()).hash(h);
    for io in &output.io {
        (io.name, io.buffer_index, io.instance_lane, io.kind.kind() as u8, io.kind.as_texture(),
            io.kind.fragment_output(), io.kind.fragment_depth(),
            io.kind.storage_flags().map(|f| (f.is_read(), f.is_write()))).hash(h);
        layout(h, types.type_data(io.ty));
    }
    (bindings.bindings(), bindings.scope_uniform_buffer_index(), &output.samplers,
        output.storage_push_size, output.storage_buffers.len()).hash(h);
    for b in &output.storage_buffers {
        (b.name, b.global, b.class as u8, b.index, b.offset, b.stride, b.alignment, b.scalar, b.lanes, b.writable).hash(h);
    }
    let ir = &output.ir;
    (ir.workgroup, ir.min_blocks_per_sm, ir.precise, ir.dynamic_samplers, &ir.types).hash(h);
    let mut textures: Vec<_> = ir.integer_textures.iter().collect();
    textures.sort_unstable_by_key(|(id, _)| **id);
    let mut interp: Vec<_> = ir.location_interp.iter().collect();
    interp.sort_unstable_by_key(|(id, _)| **id);
    (textures, interp, ir.structs.len()).hash(h);
    for s in &ir.structs {
        (s.name, s.synth, s.fields.len()).hash(h);
        for f in &s.fields { (f.name, f.ty).hash(h); }
    }
    ir.globals.len().hash(h);
    for g in &ir.globals { (g.kind, g.name, g.ty, g.binding).hash(h); }
    ir.functions.len().hash(h);
    for f in &ir.functions {
        (&f.name, f.key_name, f.overload, f.ret, f.params.len()).hash(h);
        for p in &f.params { (p.name, p.shadow, p.ty, p.inout).hash(h); }
        f.locals.len().hash(h);
        for l in &f.locals { (l.name, l.shadow, l.index, l.ty, l.mutable, l.kind as u8).hash(h); }
        f.exprs.len().hash(h);
        for e in &f.exprs {
            use ExprKind::*;
            (e.ty, discriminant(&e.kind)).hash(h);
            match &e.kind {
                Lit(v) => {
                    use IrLit::*;
                    discriminant(v).hash(h);
                    match v {
                        F32(x) | F16(x) | BF16(x) => x.to_bits().hash(h),
                        AbstractFloat(x) => x.to_bits().hash(h),
                        AbstractInt(x) | I64(x) => x.hash(h),
                        Bool(x) => x.hash(h),
                        I8(x) => x.hash(h), U8(x) => x.hash(h),
                        I16(x) => x.hash(h), U16(x) => x.hash(h),
                        I32(x) => x.hash(h), U32(x) => x.hash(h), U64(x) => x.hash(h),
                    }
                }
                Local(x) | Param(x) | Global(x) | Deref(x) | Convert(x) | Bitcast(x) | AddrOf(x) |
                TexSize(x) | InstanceTexWord(x) | EntryIn(x) | EntryOut(x) => x.hash(h),
                Field(a, b) | Index(a, b) | Range(a, b) => (a, b).hash(h),
                Swizzle(x, lanes, count) => (x, lanes, count).hash(h),
                Unary(op, x) => (*op as u8, x).hash(h),
                Binary(op, a, b) => (*op as u8, a, b).hash(h),
                Construct(args) => args.hash(h),
                Call(id, args) => (id, args).hash(h),
                Builtin(op, args) => (*op as u32, args).hash(h),
                Select(a, b, c) | DepthClip(a, b, c) => (a, b, c).hash(h),
                Sample(s) => (s.tex, s.tex_type, s.sampler, s.kind as u8, s.method,
                    s.coord, s.lod, s.dx, s.dy, s.reference).hash(h),
                TexLoad(a, b, c, d) => (a, b, c, d).hash(h),
                PassMatrix(m) => (*m as u8).hash(h),
                InstanceIndex | Nop | Error => {}
            }
        }
        statements(h, &f.body);
        f.entry.is_some().hash(h);
        if let Some(entry) = &f.entry {
            (entry.stage as u8).hash(h);
            for fields in [&entry.inputs, &entry.outputs] {
                fields.len().hash(h);
                for io in fields {
                    (&io.name, io.ty, discriminant(&io.binding)).hash(h);
                    match io.binding {
                        IrIoBinding::Builtin(b) => (b as u8).hash(h),
                        IrIoBinding::Location(loc) => loc.hash(h),
                    }
                }
            }
        }
    }
    let mut digest = [0; 32];
    for (bytes, lane) in digest.chunks_exact_mut(8).zip(&h.0) {
        bytes.copy_from_slice(&lane.finish().to_le_bytes());
    }
    digest
}
