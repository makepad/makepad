#![forbid(unsafe_code)]

//! Pure-Rust GLSL ES 1.00/3.00 and WGSL frontends lowering untrusted web shaders
//! through `makepad_shader::shader_ir::IrModule` and mandatory safety passes.

pub mod emit;
pub mod glsl_ast;
pub mod glsl_check;
mod glsl_check_builtins;
mod glsl_check_reflect;
mod glsl_check_sema;
pub mod glsl_lex;
pub mod glsl_lower;
mod glsl_lower_builtins;
mod glsl_lower_expr;
mod glsl_lower_sampler;
mod glsl_lower_ubo;
pub mod glsl_parse;
mod glsl_check_decl;
pub mod glsl_check_link;
mod glsl_check_loops;
mod glsl_fold;
pub mod glsl_raster;
mod glsl_struct_samplers;
mod glsl_keywords;
mod glsl_parse_expr;
pub mod glsl_pp;
mod glsl_pp_expr;
mod glsl_pp_macro;
mod glsl_pp_tok;
mod lex;
mod lower;
mod matrix;
mod operators;
pub mod safety;
pub mod slots;
pub mod wgsl_ast;
pub mod wgsl_check;
pub mod wgsl_const;
mod wgsl_const_fns;
mod wgsl_expand;
pub mod wgsl_lex;
pub mod wgsl_link;
pub mod wgsl_lower;
mod wgsl_lower_builtins;
mod wgsl_lower_const;
mod wgsl_lower_expr;
mod wgsl_lower_math;
pub mod wgsl_parse;
mod wgsl_sema;
mod wgsl_uniformity;

use std::time::Instant;

use makepad_live_id::LiveId;
use makepad_shader::shader_ir::IrModule;
use makepad_shader::shader_ir::{BinOp, ExprId, ExprKind, IrFunction, IrIoBinding, IrStage, TY_BOOL};
use makepad_web_types::{
    GpuError, GpuShaderStage, WebGlProgramCompileReq, WebGlProgramReflection, WebGlShaderVersion,
    WgslModuleReflection, GLSL_EXT_ALL_WEBGL1,
};

pub use glsl_keywords::MAX_DRAW_BUFFERS;
pub use slots::{render_slots, RenderSlots};
pub use wgsl_link::{WgslResourceBinding, WgslResourceKind, WgslResourceLayout};

/// Intern a shader identifier into a `LiveId` registered in the string LUT so
/// text shader backends (`MSL`, `HLSL`, `GLSL`, `WGSL`) emit valid names.
pub fn shader_ident_id(name: &str) -> LiveId {
    LiveId::from_str_with_lut(name).unwrap_or_else(|_| LiveId::from_str(name))
}

/// Whether one of `conds` holds. The operations form a balanced tree, as Metal refuses more
/// than 256 nested brackets.
pub(crate) fn any_of(f: &mut IrFunction, mut conds: Vec<ExprId>) -> Option<ExprId> {
    while conds.len() > 1 {
        conds = conds.chunks(2).map(|pair| match *pair {
            [a, b] => f.expr(ExprKind::Binary(BinOp::LogicOr, a, b), TY_BOOL),
            _ => pair[0],
        }).collect();
    }
    conds.pop()
}

/// Mandatory per-invocation loop-fuel cap (`_mp_iter`) preventing GPU hang / TDR.
pub const WEB_SHADER_MAX_LOOP_ITERS: u32 = 1_048_576;

/// Hard complexity and resource limits enforced during untrusted web shader compilation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShaderCompileLimits {
    pub max_source_bytes: usize,
    pub max_preprocessed_bytes: usize,
    pub max_ast_nodes: usize,
    pub max_nesting_depth: usize,
    pub max_ir_functions: usize,
    pub max_ir_exprs: usize,
    pub max_struct_fields: usize,
    pub max_local_array_bytes: usize,
    pub max_private_memory_bytes: usize,
    pub max_workgroup_storage_bytes: usize,
    pub max_compile_ms: u64,
}

impl ShaderCompileLimits {
    pub const DEFAULT: Self = Self {
        max_source_bytes: 512 * 1024,
        max_preprocessed_bytes: 2 * 1024 * 1024,
        max_ast_nodes: 65_536,
        max_nesting_depth: 64,
        max_ir_functions: 512,
        max_ir_exprs: 131_072,
        max_struct_fields: 1024,
        max_local_array_bytes: 16_384,
        max_private_memory_bytes: 65_536,
        max_workgroup_storage_bytes: 32_768,
        max_compile_ms: 2_000,
    };

    /// WebGL compiles run in the background, and pages generate shaders of several megabytes.
    pub const WEBGL: Self = Self {
        max_source_bytes: 12 * 1024 * 1024,
        max_preprocessed_bytes: 48 * 1024 * 1024,
        max_ast_nodes: 4 * 1024 * 1024,
        max_ir_exprs: 4 * 1024 * 1024,
        max_compile_ms: 5_000,
        ..Self::DEFAULT
    };
}

impl Default for ShaderCompileLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Target HAL shader dialect emitted from the safety-hardened `IrModule`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShaderTargetDialect {
    Msl,
    SpirV,
    Hlsl,
    GlslEs300,
}

/// Backend driver shader artifact produced after mandatory IR security passes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledShaderBlob {
    Text(String),
    SpirV(Vec<u32>),
}

/// Output of compiling and safety-hardening a WebGL 1/2 vertex + fragment program.
#[derive(Clone, Debug)]
pub struct CompiledWebGlProgram {
    pub ir: IrModule,
    pub reflection: WebGlProgramReflection,
    pub blob: CompiledShaderBlob,
    pub interface: emit::ShaderInterface,
}

/// Output of compiling and safety-hardening a WebGPU WGSL shader module.
#[derive(Clone, Debug)]
pub struct CompiledWgslModule {
    pub ir: IrModule,
    pub reflection: WgslModuleReflection,
    pub blob: CompiledShaderBlob,
}

/// One stage of a WGSL program: its module source, entry point (the stage's first when `None`)
/// and pipeline-overridable constants.
#[derive(Clone, Copy, Debug)]
pub struct WgslStageSource<'a> {
    pub source: &'a str,
    pub entry: Option<&'a str>,
    pub overrides: &'a [(String, f64)],
}

/// A WGSL render or compute program linked for one pipeline: its safety-hardened IR, the
/// emitted blob, and the merged `(group, binding)` resource table the pipeline binds by.
#[derive(Clone, Debug)]
pub struct CompiledWgslProgram {
    pub ir: IrModule,
    pub blob: CompiledShaderBlob,
    pub layout: WgslResourceLayout,
    /// The compute entry point's workgroup storage bytes with the pipeline's constants (as
    /// WebGPU counts them); 0 for a render program.
    pub workgroup_storage_size: u32,
    /// Compute volume texture global and its tile geometry parameter.
    pub volume_params: Vec<(u32, u32)>,
}

/// Compile, validate, safety-harden, and emit a GLSL ES 1.00 / 3.00 WebGL program.
pub fn validate_webgl_shader(
    source: &str,
    stage: GpuShaderStage,
    is_webgl2: bool,
    limits: &ShaderCompileLimits,
) -> Result<(), GpuError> {
    validate_webgl_shader_with_exts(source, stage, is_webgl2, GLSL_EXT_ALL_WEBGL1, limits)
}

/// Validate a single GLSL ES 1.00 / 3.00 shader stage with extension bitmask `glsl_exts`.
pub fn validate_webgl_shader_with_exts(
    source: &str,
    stage: GpuShaderStage,
    is_webgl2: bool,
    glsl_exts: u32,
    limits: &ShaderCompileLimits,
) -> Result<(), GpuError> {
    let started = Instant::now();
    let pp = glsl_pp::preprocess_glsl_with_exts(source, is_webgl2, glsl_exts, limits, started)?;
    let toks = glsl_lex::lex_glsl(&pp.source, pp.version == WebGlShaderVersion::Es300)?;
    let ast = glsl_parse::parse_glsl(&toks, limits)?;
    glsl_check_sema::check_glsl_stage(&ast, stage, pp.version, is_webgl2, &pp.extensions, pp.pragma_invariant_all, limits)
}

/// Compile, validate, safety-harden, and emit a GLSL ES 1.00 / 3.00 WebGL program.
pub fn compile_webgl_program(
    req: &WebGlProgramCompileReq,
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<CompiledWebGlProgram, GpuError> {
    compile_webgl_program_with_exts(req, 0, if req.is_webgl2 { 0 } else { GLSL_EXT_ALL_WEBGL1 }, target, limits)
}

/// Link with the extension masks in effect when each stage was compiled.
pub fn compile_webgl_program_with_exts(
    req: &WebGlProgramCompileReq,
    vs_glsl_exts: u32,
    fs_glsl_exts: u32,
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<CompiledWebGlProgram, GpuError> {
    let started = Instant::now();
    let vs_pp = glsl_pp::preprocess_glsl_with_exts(&req.vertex_source, req.is_webgl2, vs_glsl_exts, limits, started)?;
    let fs_pp = glsl_pp::preprocess_glsl_with_exts(&req.fragment_source, req.is_webgl2, fs_glsl_exts, limits, started)?;
    if vs_pp.version != fs_pp.version {
        return Err(GpuError::ShaderCompile(
            "vertex and fragment GLSL #version mismatch".into(),
        ));
    }
    let version = vs_pp.version;
    if version == WebGlShaderVersion::Es300 && !req.is_webgl2 {
        return Err(GpuError::ShaderCompile(
            "GLSL ES 3.00 shaders require WebGL 2".into(),
        ));
    }
    let vs_toks = glsl_lex::lex_glsl(&vs_pp.source, version == WebGlShaderVersion::Es300)?;
    let fs_toks = glsl_lex::lex_glsl(&fs_pp.source, version == WebGlShaderVersion::Es300)?;
    let mut vs_ast = glsl_parse::parse_glsl(&vs_toks, limits)?;
    let mut fs_ast = glsl_parse::parse_glsl(&fs_toks, limits)?;
    glsl_check_sema::check_glsl_stage(&vs_ast, GpuShaderStage::VERTEX, version, req.is_webgl2, &vs_pp.extensions, vs_pp.pragma_invariant_all, limits)?;
    glsl_check_sema::check_glsl_stage(&fs_ast, GpuShaderStage::FRAGMENT, version, req.is_webgl2, &fs_pp.extensions, fs_pp.pragma_invariant_all, limits)?;
    let es3 = version == WebGlShaderVersion::Es300;
    for (ast, pp) in [(&mut vs_ast, &vs_pp), (&mut fs_ast, &fs_pp)] {
        let draw_buffers = pp.extensions.iter().any(|e| e == "GL_EXT_draw_buffers");
        let consts = glsl_fold::global_consts(ast, es3, draw_buffers);
        glsl_fold::fold_local_array_sizes(ast, &consts);
        glsl_struct_samplers::hoist_struct_samplers(ast, &consts)?;
    }
    let mut checked = glsl_check::check_glsl_program(
        version,
        vs_ast,
        fs_ast,
        &req.explicit_attrib_locations,
        vs_pp.pragma_invariant_all,
        limits,
    )?;
    checked.fs_draw_buffers_ext = fs_glsl_exts & makepad_web_types::GLSL_EXT_EXT_DRAW_BUFFERS != 0;
    let mut ir = glsl_lower::lower_glsl_program(&checked, limits, started)?;
    safety::run_safety_passes(&mut ir, limits, started)?;
    let mut interface = emit::ShaderInterface::default();
    for v in &checked.varyings {
        let slots = interface.sampling.iter_mut().skip(v.location as usize).take(v.ty.attrib_slots() as usize);
        slots.for_each(|s| *s = v.sampling);
    }
    let blob = emit::emit_program(&ir, target, &interface, u32::MAX)?;
    Ok(CompiledWebGlProgram {
        ir,
        reflection: checked.reflection,
        blob,
        interface,
    })
}

/// WebGPU permits modules containing only declarations. Validate their helper bodies and
/// limits too, but there is no shader stage to emit until a pipeline picks an entry point.
pub fn validate_wgsl_module(
    source: &str,
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<WgslModuleReflection, GpuError> {
    let (ir, reflection, interface) = prepare_wgsl_module(source, None, &[], target, limits)?;
    // Vulkan draw buffers need the pipeline layout and attachment state before emission.
    let defer = target == ShaderTargetDialect::SpirV && ir.globals.iter().any(|g| {
        use makepad_shader::shader_ir::{IrGlobalKind, IrIo};
        g.kind == IrGlobalKind::Io(IrIo::Storage(true))
    }) && ir.functions.iter().any(|f| f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Fragment));
    if !defer && !reflection.entry_points.is_empty() {
        emit::emit_program(&ir, target, &interface, u32::MAX)?;
    }
    Ok(reflection)
}

/// Compile, validate, safety-harden, and emit a WGSL WebGPU module.
pub fn compile_wgsl_module(
    source: &str,
    entry_point: Option<&str>,
    overrides: &[(String, f64)],
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<CompiledWgslModule, GpuError> {
    let (ir, reflection, interface) = prepare_wgsl_module(source, entry_point, overrides, target, limits)?;
    let blob = emit::emit_program(&ir, target, &interface, u32::MAX)?;
    Ok(CompiledWgslModule { ir, reflection, blob })
}

fn prepare_wgsl_module(
    source: &str,
    entry_point: Option<&str>,
    overrides: &[(String, f64)],
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<(IrModule, WgslModuleReflection, emit::ShaderInterface), GpuError> {
    let started = Instant::now();
    let mut checked = check_wgsl_source(source, overrides, overrides.is_empty(), limits)?;
    // `createShaderModule`: an override with no initializer gets its value at pipeline
    // creation, which rejects it when still unset. Here it lowers as its type's zero.
    checked.unset_overrides.clear();
    let (mut ir, sampling) = wgsl_lower::lower_wgsl_module(&checked, entry_point, allow_f16(target), limits)?;
    safety::run_safety_passes(&mut ir, limits, started)?;
    Ok((ir, checked.reflection, emit::ShaderInterface { sampling, ..Default::default() }))
}

fn allow_f16(target: ShaderTargetDialect) -> bool {
    matches!(target, ShaderTargetDialect::Msl | ShaderTargetDialect::SpirV)
}


fn check_wgsl_source(
    source: &str,
    overrides: &[(String, f64)],
    unspecialized: bool,
    limits: &ShaderCompileLimits,
) -> Result<wgsl_check::CheckedWgslModule, GpuError> {
    if source.len() > limits.max_source_bytes {
        return Err(GpuError::ShaderCompile(format!(
            "WGSL source size {} exceeds limit {}",
            source.len(),
            limits.max_source_bytes
        )));
    }
    let toks = wgsl_lex::lex_wgsl(source)?;
    let mut ast = wgsl_parse::parse_wgsl(&toks, limits)?;
    ast.unspecialized = unspecialized;
    wgsl_check::check_wgsl_module(ast, overrides, limits)
}

/// Compile a WebGPU render pipeline's WGSL stages into one program. The vertex and fragment
/// stages may come from separate modules, each with its own entry point and overrides: both
/// are checked, linked into one `IrModule` (shared bindings merged, names kept apart), safety
/// hardened and emitted together. `fragment: None` builds a vertex-only program.
/// `color_targets`: bit `l` set when the pipeline has a colour target at location `l`; the
/// fragment outputs are renumbered to the dense attachments a pass renders those into.
pub fn compile_wgsl_render_program(
    vertex: WgslStageSource<'_>,
    fragment: Option<WgslStageSource<'_>>,
    color_targets: u32,
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<CompiledWgslProgram, GpuError> {
    let LinkedWgslRenderProgram { ir, layout, .. } = link_wgsl_render_program(vertex, fragment, color_targets, target, limits)?;
    let blob = emit::emit_program(&ir, target, &layout.shader_interface()?, u32::MAX)?;
    Ok(CompiledWgslProgram { ir, blob, layout, workgroup_storage_size: 0, volume_params: Vec::new() })
}

/// Linked, safety-checked stages before backend vertex fetch and binding assignment.
pub struct LinkedWgslRenderProgram {
    pub ir: IrModule,
    pub layout: WgslResourceLayout,
    /// The selected fragment entry declares a sample mask output, which the IR does not retain.
    pub writes_sample_mask: bool,
}

pub fn link_wgsl_render_program(
    vertex: WgslStageSource<'_>,
    fragment: Option<WgslStageSource<'_>>,
    color_targets: u32,
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<LinkedWgslRenderProgram, GpuError> {
    let started = Instant::now();
    let vs = check_wgsl_source(vertex.source, vertex.overrides, false, limits)?;
    let one_module = fragment
        .as_ref()
        .is_some_and(|f| f.source == vertex.source && f.overrides == vertex.overrides);
    let fs = match &fragment {
        Some(f) if !one_module => Some(check_wgsl_source(f.source, f.overrides, false, limits)?),
        _ => None,
    };
    let (vf, _) = wgsl_link::pick_entry(&vs, GpuShaderStage::VERTEX, vertex.entry)?;
    let mut parts = vec![wgsl_link::LinkPart {
        checked: &vs,
        entries: vec![(IrStage::Vertex, vf)],
        prefix: "",
        workgroup: [1, 1, 1],
    }];
    let mut writes_sample_mask = false;
    if let Some(f) = &fragment {
        let module = fs.as_ref().unwrap_or(&vs);
        let (ff, _) = wgsl_link::pick_entry(module, GpuShaderStage::FRAGMENT, f.entry)?;
        writes_sample_mask = wgsl_link::outputs_builtin(module, ff, "sample_mask")?;
        if one_module {
            parts[0].entries.push((IrStage::Fragment, ff));
        } else {
            parts[0].prefix = "vs_";
            parts.push(wgsl_link::LinkPart {
                checked: module,
                entries: vec![(IrStage::Fragment, ff)],
                prefix: "fs_",
                workgroup: [1, 1, 1],
            });
        }
    }
    let (mut ir, layout) = wgsl_link::link_wgsl(&parts, allow_f16(target), true, limits)?;
    renumber_color_outputs(&mut ir, color_targets);
    safety::run_safety_passes(&mut ir, limits, started)?;
    Ok(LinkedWgslRenderProgram { ir, layout, writes_sample_mask })
}

/// Renumbers the fragment outputs of `ir` to dense colour attachments: an output at a location
/// with a colour target (bit set in `targets`) takes that target's rank among them, so a pass
/// leaves out the empty slots; an output with no target goes past them and writes nowhere.
fn renumber_color_outputs(ir: &mut IrModule, targets: u32) {
    let mut spare = targets.count_ones();
    let entries = ir.functions.iter_mut().filter_map(|f| f.entry.as_mut()).filter(|e| e.stage == IrStage::Fragment);
    for out in entries.flat_map(|e| e.outputs.iter_mut()) {
        let IrIoBinding::Location(l) = &mut out.binding else { continue };
        if *l == emit::SAMPLE_MASK_LOCATION { continue; }
        *l = match 1u32.checked_shl(*l) {
            Some(bit) if targets & bit != 0 => (targets & (bit - 1)).count_ones(),
            _ => {
                spare += 1;
                spare - 1
            }
        };
    }
}

/// Compile a WebGPU compute pipeline's WGSL entry point with its overrides.
pub fn compile_wgsl_compute_program(
    stage: WgslStageSource<'_>,
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<CompiledWgslProgram, GpuError> {
    let LinkedWgslComputeProgram { ir, layout, workgroup_storage_size, volume_params } = link_wgsl_compute_program(stage, target, limits)?;
    let blob = emit::emit_program(&ir, target, &layout.shader_interface()?, u32::MAX)?;
    Ok(CompiledWgslProgram { ir, blob, layout, workgroup_storage_size, volume_params })
}

/// A checked compute entry before the device assigns its dispatch parameters.
pub struct LinkedWgslComputeProgram {
    pub ir: IrModule,
    pub layout: WgslResourceLayout,
    pub workgroup_storage_size: u32,
    pub volume_params: Vec<(u32, u32)>,
}

pub fn link_wgsl_compute_program(
    stage: WgslStageSource<'_>,
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<LinkedWgslComputeProgram, GpuError> {
    let started = Instant::now();
    let checked = check_wgsl_source(stage.source, stage.overrides, false, limits)?;
    let (cf, workgroup) = wgsl_link::pick_entry(&checked, GpuShaderStage::COMPUTE, stage.entry)?;
    let workgroup_storage_size = checked.reflection.entry_points.iter()
        .find(|e| e.name == cf.name && e.stage == GpuShaderStage::COMPUTE)
        .map_or(0, |e| e.workgroup_storage_size);
    let part = wgsl_link::LinkPart {
        checked: &checked,
        entries: vec![(IrStage::Compute, cf)],
        prefix: "",
        workgroup,
    };
    let (mut ir, layout) = wgsl_link::link_wgsl(&[part], allow_f16(target), true, limits)?;
    let volume_params = if target == ShaderTargetDialect::SpirV { emit::lower_volume_loads(&mut ir)? } else { Vec::new() };
    safety::run_safety_passes(&mut ir, limits, started)?;
    Ok(LinkedWgslComputeProgram { ir, layout, workgroup_storage_size, volume_params })
}
