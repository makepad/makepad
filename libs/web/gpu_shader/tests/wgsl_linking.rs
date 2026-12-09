#![forbid(unsafe_code)]

//! WGSL pipeline linking: which bindings a program registers, how stages' declarations of one
//! binding merge, struct layout padding, reserved names, overrides, compute samplers, vertex-only
//! Metal programs, output-less fragments and `f16` storage, and the checks that belong to
//! pipeline creation (override-sized workgroups and arrays, storage writes by stage).

use makepad_web_gpu_shader::{
    compile_wgsl_compute_program, compile_wgsl_module, compile_wgsl_render_program,
    emit::validate_spirv_module,
    CompiledShaderBlob, CompiledWgslProgram, ShaderCompileLimits, ShaderTargetDialect,
    WgslResourceKind, WgslStageSource,
};
use makepad_web_types::GpuError;

const LIMITS: ShaderCompileLimits = ShaderCompileLimits::DEFAULT;

fn stage<'a>(source: &'a str, entry: &'a str, overrides: &'a [(String, f64)]) -> WgslStageSource<'a> {
    WgslStageSource { source, entry: Some(entry), overrides }
}

fn msl(prog: &CompiledWgslProgram) -> &str {
    match &prog.blob {
        CompiledShaderBlob::Text(s) => s,
        CompiledShaderBlob::SpirV(_) => panic!("expected MSL text"),
    }
}

fn render(vs: WgslStageSource<'_>, fs: Option<WgslStageSource<'_>>) -> Result<CompiledWgslProgram, GpuError> {
    compile_wgsl_render_program(vs, fs, ShaderTargetDialect::Msl, &LIMITS)
}

fn bindings(prog: &CompiledWgslProgram) -> Vec<(u32, u32, WgslResourceKind, u64)> {
    prog.layout.resources.iter().map(|r| (r.group, r.binding, r.kind, r.min_size)).collect()
}

fn validation(r: Result<CompiledWgslProgram, GpuError>, what: &str) -> String {
    match r {
        Err(GpuError::Validation(m)) => m,
        other => panic!("{what}: expected a validation error, got {:?}", other.map(|p| bindings(&p))),
    }
}

/// One module, two fragment entries: each reads its own binding and only `fb` needs the
/// override `k`, which has no initializer.
const MULTI_ENTRY: &str = r#"
struct U { a: vec4<f32>, b: f32 };
@group(0) @binding(0) var<uniform> u: U;
@group(0) @binding(1) var<storage, read> s: array<vec4<f32>>;
override k: f32;
@vertex fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    return vec4<f32>(f32(vi), 0.0, 0.0, 1.0);
}
@fragment fn fa() -> @location(0) vec4<f32> { return u.a; }
fn helper_b() -> vec4<f32> { return s[0] * k; }
@fragment fn fb() -> @location(0) vec4<f32> { return helper_b(); }
"#;

#[test]
fn wgsl_link_registers_entry_bindings_and_merges_stages_strictly() {
    let uniform = (0, 0, WgslResourceKind::UniformBuffer, 32);
    let storage = (0, 1, WgslResourceKind::StorageBuffer { writable: false }, 16);
    let fa = render(stage(MULTI_ENTRY, "vs", &[]), Some(stage(MULTI_ENTRY, "fa", &[]))).expect("fa links");
    assert_eq!(bindings(&fa), [uniform], "fa binds only u (min size 32: vec4 + f32 rounded to 16)");
    assert!(fa.layout.bounds_global.is_none(), "fa reads no storage buffer, so no bounds block");
    let set = [("k".to_string(), 2.0)];
    let fb = render(stage(MULTI_ENTRY, "vs", &set), Some(stage(MULTI_ENTRY, "fb", &set))).expect("fb links");
    assert_eq!(bindings(&fb), [storage], "fb binds only s, through its helper (one runtime element: 16 bytes)");
    let msg = validation(render(stage(MULTI_ENTRY, "vs", &[]), Some(stage(MULTI_ENTRY, "fb", &[]))), "unset override");
    assert!(msg.contains("'k'") && msg.contains("no initializer"), "an override fb reads needs a value: {msg}");

    // A separate fragment module may redeclare a binding with another type of the same class:
    // each stage keeps its own global, both bound to the one resource, each with its own
    // minimum size (the pipeline binds the larger).
    let vs = "struct A { x: vec4<f32> };
        @group(0) @binding(0) var<uniform> a: A;
        @vertex fn vs() -> @builtin(position) vec4<f32> { return a.x; }";
    let fs_bigger = "struct B { x: vec4<f32>, y: vec4<f32> };
        @group(0) @binding(0) var<uniform> b: B;
        @fragment fn fs() -> @location(0) vec4<f32> { return b.y; }";
    let merged = render(stage(vs, "vs", &[]), Some(stage(fs_bigger, "fs", &[]))).expect("compatible redeclaration links");
    let ub = WgslResourceKind::UniformBuffer;
    assert_eq!(bindings(&merged), [(0, 0, ub, 16), (0, 0, ub, 32)], "binding (0, 0) as A (16 bytes) and as B (32)");
    let fs_storage = "@group(0) @binding(0) var<storage, read> b: array<vec4<f32>>;
        @fragment fn fs() -> @location(0) vec4<f32> { return b[0]; }";
    let msg = validation(render(stage(vs, "vs", &[]), Some(stage(fs_storage, "fs", &[]))), "uniform vs storage");
    assert!(msg.contains("incompatible binding types"), "a uniform and a storage buffer cannot share a binding: {msg}");
}

#[test]
fn wgsl_link_pads_explicit_layouts_and_keeps_reserved_names_apart() {
    // `@size(8)` puts `b` at byte 8: the IR struct needs a padding field to keep it there.
    let padded = "struct P { @size(8) a: f32, b: f32, @align(16) c: f32 };
        @group(0) @binding(0) var<uniform> p: P;
        @vertex fn vs() -> @builtin(position) vec4<f32> { return vec4<f32>(p.a, p.b, p.c, 1.0); }
        @fragment fn fs() -> @location(0) vec4<f32> { return vec4<f32>(P(1.0, 2.0, 3.0).b); }";
    let prog = render(stage(padded, "vs", &[]), Some(stage(padded, "fs", &[]))).expect("padded struct links");
    assert_eq!(bindings(&prog), [(0, 0, WgslResourceKind::UniformBuffer, 32)], "P is 32 bytes: c at 16, size rounded to 16");
    let text = msl(&prog);
    assert!(text.contains("_mp_pad"), "padding fields hold b at 8 and c at 16:\n{text}");

    // User names equal to the linker's hidden bounds block, next to a storage buffer that
    // makes the linker declare that block.
    let reserved = "struct MpWgpuBounds { x: f32 };
        var<private> mp_wgpu_bounds: MpWgpuBounds;
        @group(0) @binding(0) var<storage, read> s: array<f32>;
        @vertex fn vs() -> @builtin(position) vec4<f32> { mp_wgpu_bounds.x = s[0]; return vec4<f32>(mp_wgpu_bounds.x); }";
    let prog = render(stage(reserved, "vs", &[]), None).expect("user mp_wgpu_bounds links");
    let named = |want: &str| prog.ir.globals.iter().filter(|g| g.name.as_string(|s| s == Some(want))).count();
    assert_eq!(named("mp_wgpu_bounds"), 1, "the user global is renamed away from the hidden block");
    assert!(prog.layout.bounds_global.is_some(), "the storage buffer still gets its bounds block");
    let text = msl(&prog);
    assert_eq!(text.matches("struct MpWgpuBounds {").count(), 1, "the hidden block keeps its name:\n{text}");
    assert!(text.contains("struct MpWgpuBounds_1 {"), "the user struct is renamed:\n{text}");
    assert!(text.contains("fragment_main"), "a vertex-only Metal program still declares fragment_main:\n{text}");

    // A fragment writing no colour (depth/stencil only) that discards: its entry is `void`,
    // so the returns after each discard carry no value (CTS `readonly_depth_stencil`).
    let silent = "@group(0) @binding(0) var t: texture_2d<u32>;
        @vertex fn vs() -> @builtin(position) vec4<f32> { return vec4<f32>(0.0, 0.0, 0.0, 1.0); }
        @fragment fn fs(@builtin(position) pos: vec4<f32>) {
            if textureLoad(t, vec2<u32>(pos.xy), 0).r > 2u { discard; }
        }";
    let prog = render(stage(silent, "vs", &[]), Some(stage(silent, "fs", &[]))).expect("output-less fragment links");
    let text = msl(&prog);
    assert!(text.contains("fragment void fragment_main("), "no colour output: a void Metal fragment:\n{text}");
    assert!(!text.contains("_MpFragmentOut out_data"), "and no output struct to return:\n{text}");
    let hlsl = compile_wgsl_render_program(stage(silent, "vs", &[]), Some(stage(silent, "fs", &[])), ShaderTargetDialect::Hlsl, &LIMITS)
        .expect("output-less fragment links for HLSL");
    match &hlsl.blob {
        CompiledShaderBlob::Text(t) => assert!(t.contains("void pixel_main("), "a void HLSL pixel entry:\n{t}"),
        CompiledShaderBlob::SpirV(_) => panic!("expected HLSL text"),
    }
}

#[test]
fn wgsl_compute_samplers_and_f16_storage() {
    let sampled = "@group(0) @binding(0) var t: texture_2d<f32>;
        @group(0) @binding(1) var smp: sampler;
        @group(0) @binding(2) var<storage, read_write> out: array<vec4<f32>>;
        @compute @workgroup_size(1) fn main() { out[0] = textureSampleLevel(t, smp, vec2<f32>(0.5), 0.0); }";
    let prog = compile_wgsl_compute_program(stage(sampled, "main", &[]), ShaderTargetDialect::Msl, &LIMITS)
        .expect("sampling compute kernel");
    assert!(!prog.ir.dynamic_samplers, "a dispatch binds no samplers");
    let text = msl(&prog);
    assert!(text.contains("constexpr sampler"), "the Metal kernel declares its sampler:\n{text}");
    assert!(!text.contains("[[sampler("), "no sampler argument a dispatch would leave unbound:\n{text}");

    // Two halves per word: h[1] is the high half of word 0, h[2] the low half of word 1.
    let halves = "enable f16;
        @group(0) @binding(0) var<storage, read> h: array<f16>;
        @group(0) @binding(1) var<storage, read_write> out: array<f32>;
        @compute @workgroup_size(1) fn main() {
            out[0] = f32(h[1]) + f32(h[2]);
            out[1] = f32(arrayLength(&h));
        }";
    compile_wgsl_compute_program(stage(halves, "main", &[]), ShaderTargetDialect::Msl, &LIMITS).expect("f16 storage on Metal");
    let prog = compile_wgsl_compute_program(stage(halves, "main", &[]), ShaderTargetDialect::SpirV, &LIMITS)
        .expect("f16 storage on SPIR-V");
    match prog.blob {
        CompiledShaderBlob::SpirV(words) => validate_spirv_module(&words).expect("valid f16 SPIR-V"),
        CompiledShaderBlob::Text(_) => panic!("expected SPIR-V"),
    }
}

#[test]
fn wgsl_pipeline_checks_override_sizes_and_storage_stages() {
    let msl_t = ShaderTargetDialect::Msl;
    let n4 = [("n".to_string(), 4.0)];
    // A workgroup size from an override is checked with the pipeline's value.
    let wg = "override n: u32 = 0;\n@compute @workgroup_size(n, 2) fn main() {}";
    compile_wgsl_module(wg, None, &[], msl_t, &LIMITS).expect("an override workgroup size is the pipeline's to check");
    let msg = validation(compile_wgsl_compute_program(stage(wg, "main", &[]), msl_t, &LIMITS), "n = 0");
    assert!(msg.contains("not positive"), "workgroup_size(0) at pipeline creation: {msg}");
    let prog = compile_wgsl_compute_program(stage(wg, "main", &n4), msl_t, &LIMITS).expect("n = 4");
    assert_eq!(prog.ir.workgroup, [4, 2, 1], "the specialised workgroup size");

    // An initializer-free override sizes a workgroup array: the module compiles, the pipeline
    // needs its value.
    let arr = "override n: u32;\nvar<workgroup> a: array<u32, n>;\n@compute @workgroup_size(1) fn main() { a[0] = 1u; }";
    compile_wgsl_module(arr, None, &[], msl_t, &LIMITS).expect("createShaderModule leaves n to the pipeline");
    let msg = validation(compile_wgsl_compute_program(stage(arr, "main", &[]), msl_t, &LIMITS), "unset n");
    assert!(msg.contains("'n'") && msg.contains("no initializer"), "the array length needs n: {msg}");
    compile_wgsl_compute_program(stage(arr, "main", &n4), msl_t, &LIMITS).expect("n = 4 sizes the array");

    // A vertex stage cannot reach read_write storage; a fragment stage writes it on MSL and HLSL
    // (SPIR-V's draw ABI binds storage read-only: an error, never a silent read-only binding).
    let rw = "@group(0) @binding(0) var<storage, read_write> buf: array<u32>;
        @vertex fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> { buf[vi] = vi; return vec4<f32>(0.0); }
        @vertex fn vs_plain() -> @builtin(position) vec4<f32> { return vec4<f32>(0.0, 0.0, 0.0, 1.0); }
        @fragment fn fs() -> @location(0) vec4<f32> { buf[0] = 1u; return vec4<f32>(1.0); }";
    compile_wgsl_module(rw, None, &[], msl_t, &LIMITS).expect("the module itself is valid");
    let msg = validation(render(stage(rw, "vs", &[]), Some(stage(rw, "fs", &[]))), "vertex read_write");
    assert!(msg.contains("vertex") && msg.contains("'buf'"), "vertex storage writes fail the pipeline: {msg}");
    let writable = (0, 0, WgslResourceKind::StorageBuffer { writable: true }, 4);
    match compile_wgsl_render_program(stage(rw, "vs_plain", &[]), Some(stage(rw, "fs", &[])), ShaderTargetDialect::SpirV, &LIMITS) {
        Err(GpuError::Unsupported(m)) => assert!(m.contains("SPIR-V"), "SPIR-V names its limit: {m}"),
        other => panic!("SPIR-V fragment storage writes must be unsupported, got {other:?}"),
    }
    for target in [ShaderTargetDialect::Msl, ShaderTargetDialect::Hlsl] {
        let prog = compile_wgsl_render_program(stage(rw, "vs_plain", &[]), Some(stage(rw, "fs", &[])), target, &LIMITS)
            .unwrap_or_else(|e| panic!("{target:?}: a fragment storage write links: {e:?}"));
        assert_eq!(bindings(&prog), [writable], "{target:?}: the fragment's buffer binds writable");
        if let (ShaderTargetDialect::Hlsl, CompiledShaderBlob::Text(t)) = (target, &prog.blob) {
            assert!(t.contains("RWByteAddressBuffer"), "HLSL declares the written buffer as a UAV:\n{t}");
        }
    }
}
