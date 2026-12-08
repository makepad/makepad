#![forbid(unsafe_code)]

//! Pure-Rust GLSL ES 1.00/3.00 and WGSL frontends lowering untrusted web shaders
//! through `makepad_shader::shader_ir::IrModule` and mandatory safety passes.

pub mod emit;
pub mod glsl_ast;
pub mod glsl_check;
pub mod glsl_lex;
pub mod glsl_lower;
mod glsl_lower_builtins;
mod glsl_lower_expr;
pub mod glsl_parse;
pub mod glsl_pp;
pub mod safety;
pub mod wgsl_ast;
pub mod wgsl_check;
pub mod wgsl_lex;
pub mod wgsl_lower;
mod wgsl_lower_builtins;
mod wgsl_lower_expr;
pub mod wgsl_parse;

use std::time::Instant;

use makepad_live_id::LiveId;
use makepad_shader::shader_ir::IrModule;
use makepad_web_types::{
    GpuError, WebGlProgramCompileReq, WebGlProgramReflection, WebGlShaderVersion,
    WgslModuleReflection,
};

/// Intern a shader identifier into a `LiveId` registered in the string LUT so
/// text shader backends (`MSL`, `HLSL`, `GLSL`, `WGSL`) emit valid names.
pub fn shader_ident_id(name: &str) -> LiveId {
    LiveId::from_str_with_lut(name).unwrap_or_else(|_| LiveId::from_str(name))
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
        max_struct_fields: 256,
        max_local_array_bytes: 16_384,
        max_private_memory_bytes: 65_536,
        max_workgroup_storage_bytes: 32_768,
        max_compile_ms: 2_000,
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
}

/// Output of compiling and safety-hardening a WebGPU WGSL shader module.
#[derive(Clone, Debug)]
pub struct CompiledWgslModule {
    pub ir: IrModule,
    pub reflection: WgslModuleReflection,
    pub blob: CompiledShaderBlob,
}

/// Compile, validate, safety-harden, and emit a GLSL ES 1.00 / 3.00 WebGL program.
pub fn compile_webgl_program(
    req: &WebGlProgramCompileReq,
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<CompiledWebGlProgram, GpuError> {
    let started = Instant::now();
    let vs_pp = glsl_pp::preprocess_glsl(&req.vertex_source, req.is_webgl2, limits, started)?;
    let fs_pp = glsl_pp::preprocess_glsl(&req.fragment_source, req.is_webgl2, limits, started)?;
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
    let vs_toks = glsl_lex::lex_glsl(&vs_pp.source)?;
    let fs_toks = glsl_lex::lex_glsl(&fs_pp.source)?;
    let vs_ast = glsl_parse::parse_glsl(&vs_toks, limits)?;
    let fs_ast = glsl_parse::parse_glsl(&fs_toks, limits)?;
    let checked = glsl_check::check_glsl_program(
        version,
        vs_ast,
        fs_ast,
        &req.explicit_attrib_locations,
        limits,
    )?;
    let mut ir = glsl_lower::lower_glsl_program(&checked)?;
    safety::run_safety_passes(&mut ir, limits, started)?;
    let blob = emit::emit_module(&ir, target)?;
    Ok(CompiledWebGlProgram {
        ir,
        reflection: checked.reflection,
        blob,
    })
}

/// Compile, validate, safety-harden, and emit a WGSL WebGPU module.
pub fn compile_wgsl_module(
    source: &str,
    entry_point: Option<&str>,
    overrides: &[(String, f64)],
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<CompiledWgslModule, GpuError> {
    let started = Instant::now();
    if source.len() > limits.max_source_bytes {
        return Err(GpuError::ShaderCompile(format!(
            "WGSL source size {} exceeds limit {}",
            source.len(),
            limits.max_source_bytes
        )));
    }
    let toks = wgsl_lex::lex_wgsl(source)?;
    let ast = wgsl_parse::parse_wgsl(&toks, limits)?;
    let checked = wgsl_check::check_wgsl_module(ast, overrides, limits)?;
    let allow_f16 = matches!(target, ShaderTargetDialect::Msl | ShaderTargetDialect::SpirV);
    let mut ir = wgsl_lower::lower_wgsl_module(&checked, entry_point, allow_f16)?;
    safety::run_safety_passes(&mut ir, limits, started)?;
    let blob = emit::emit_module(&ir, target)?;
    Ok(CompiledWgslModule {
        ir,
        reflection: checked.reflection,
        blob,
    })
}
