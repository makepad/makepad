pub use makepad_shader::shader_ir_wgsl::*;
use crate::{shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions}, vm::ScriptVm, value::ScriptObject};
fn compile_draw_shader_wgsl_source_native(vm: &mut ScriptVm, io_self: ScriptObject, xr: bool, options: &WgslEmitOptions) -> Result<WgslDrawShaderSource, String> {
    let opts = IrCompileOptions { use_vulkan: true, backend: crate::shader_backend::ShaderBackend::Wgsl, ..Default::default() };
    let output = compile_draw_shader_ir_with(vm, io_self, &opts);
    if output.has_errors {
        return Err(format!("shader IR lowering reported errors:\n{}", output.error_report()));
    }
    draw_wgsl_with(&output, vm, xr, options)
}

/// Opaque result: owned error strings stay with the compiler that creates them.
pub struct WgslDrawShaderResult(Result<WgslDrawShaderSource, String>);

impl WgslDrawShaderResult {
    pub fn source(&self) -> Option<&WgslDrawShaderSource> { self.0.as_ref().ok() }
    pub fn error(&self) -> Option<&str> { self.0.as_ref().err().map(String::as_str) }
}

/// A draw shader's WGSL in the one-group layout (`WgslEmitOptions::default`).
pub fn compile_draw_shader_wgsl_result(vm: &mut ScriptVm, io_self: ScriptObject, xr: bool) -> WgslDrawShaderResult {
    compile_draw_shader_wgsl_result_with(vm, io_self, xr, &WgslEmitOptions::default())
}

/// A draw shader's WGSL and bindings as `options` lay them out (`WgslEmitOptions::webgpu`: a
/// WebGPU device's three groups).
pub fn compile_draw_shader_wgsl_result_with(vm: &mut ScriptVm, io_self: ScriptObject, xr: bool, options: &WgslEmitOptions) -> WgslDrawShaderResult {
    WgslDrawShaderResult(compile_draw_shader_wgsl_source_native(vm, io_self, xr, options))
}

pub fn compile_draw_shader_wgsl_source(vm: &mut ScriptVm, io_self: ScriptObject, xr: bool) -> Result<WgslDrawShaderSource, String> {
    compile_draw_shader_wgsl_source_with(vm, io_self, xr, &WgslEmitOptions::default())
}

pub fn compile_draw_shader_wgsl_source_with(vm: &mut ScriptVm, io_self: ScriptObject, xr: bool, options: &WgslEmitOptions) -> Result<WgslDrawShaderSource, String> {
    let result = compile_draw_shader_wgsl_result_with(vm, io_self, xr, options);
    match result.source() {
        Some(source) => Ok(source.clone()),
        None => Err(result.error().unwrap().to_owned()),
    }
}
