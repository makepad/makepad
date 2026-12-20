#![forbid(unsafe_code)]

//! WGSL pipeline linking: which bindings a program registers, how stages' declarations of one
//! binding merge, struct layout padding, reserved names, overrides, compute samplers, vertex-only
//! Metal programs, output-less fragments and `f16` storage and expression shaders, dense colour
//! outputs, texel formats, Unicode names, composite storage and workgroup values, matrix
//! conversions, the checks that belong to pipeline creation (override-sized workgroups and
//! arrays, storage writes by stage, pipeline constant keys and ranges, override initializer
//! errors), and the argument counts of calls.

use makepad_web_gpu_shader::{
    compile_wgsl_compute_program, compile_wgsl_module, compile_wgsl_render_program,
    emit::validate_spirv_module, validate_wgsl_module,
    CompiledShaderBlob, CompiledWgslProgram, ShaderCompileLimits, ShaderTargetDialect,
    WgslResourceKind, WgslStageSource,
};
use makepad_shader::shader_ir::{IrIoBinding, IrStage};
use makepad_web_types::{GpuError, GpuTextureFormat};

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
    compile_wgsl_render_program(vs, fs, !0, ShaderTargetDialect::Msl, &LIMITS)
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

#[path = "support/linking.rs"]
mod linking;
use linking::MULTI_ENTRY;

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
fn wgsl_shared_bindings_keep_sampler_slots_and_largest_storage_range() {
    let vs = "@group(0) @binding(2) var<storage, read> a: array<vec4f, 1>;
        @group(0) @binding(0) var t: texture_2d<f32>;
        @group(0) @binding(1) var s: sampler;
        @vertex fn vs() -> @builtin(position) vec4f {
            return a[0] + textureSampleLevel(t, s, vec2f(0), 0);
        }";
    let fs = "@group(0) @binding(1) var other: sampler;
        @group(0) @binding(2) var<storage, read> b: array<vec4f, 2>;
        @group(0) @binding(0) var u: texture_2d<f32>;
        @fragment fn fs() -> @location(0) vec4f {
            return b[1] + textureSample(u, other, vec2f(0));
        }";
    let linked = render(stage(vs, "vs", &[]), Some(stage(fs, "fs", &[]))).unwrap();
    assert_eq!(bindings(&linked), [
        (0, 0, WgslResourceKind::Texture, 0),
        (0, 1, WgslResourceKind::Sampler { comparison: false }, 0),
        (0, 2, WgslResourceKind::StorageBuffer { writable: false }, 32),
    ]);
    assert_eq!(linked.layout.resources[2].words_field, Some(0));
}

#[test]
fn wgsl_stage_matching_includes_interpolation_and_sampling() {
    let vs = "struct V { @builtin(position) pos: vec4f, @location(1) value: f32, @location(2) @interpolate(linear) uv: vec2f }
        @vertex fn vs() -> V { return V(vec4f(0.0), 0.0, vec2f(0.0)); }";
    let link = |params: &str| {
        let fs = format!("@fragment fn fs({params}) -> @location(0) vec4f {{ return vec4f(1.0); }}");
        render(stage(vs, "vs", &[]), Some(stage(&fs, "fs", &[])))
    };
    let max = makepad_web_gpu_shader::wgsl_link::MAX_INTER_STAGE_SHADER_VARIABLES;
    let past = vs.replace("@location(2)", &format!("@location({max})"));
    assert!(validation(render(stage(&past, "vs", &[]), None), "location out of range").contains("maxInterStageShaderVariables"));
    link("@location(2) @interpolate(linear, center) uv: vec2f").expect("implicit center");
    link("@location(1) @interpolate(perspective) value: f32").expect("implicit perspective");
    for bad in [
        "@location(2) uv: vec2f",
        "@location(2) @interpolate(linear, sample) uv: vec2f",
        "@location(1) @interpolate(flat, either) value: f32",
        "@location(1) value: vec2f",
        "@location(0) value: f32",
    ] {
        assert!(validation(link(bad), bad).contains("fragment input"));
    }
    assert!(matches!(link("@location(1) @interpolate(flat, sample) value: f32"), Err(GpuError::ShaderCompile(_))));
}

#[test]
fn wgsl_sampling_qualifies_fragment_inputs_only() {
    use makepad_shader::spirv::*;
    use makepad_web_gpu_shader::emit::unpack_spirv_stages;
    let src = "
        struct V {
            @builtin(position) pos: vec4f,
            @location(0) @interpolate(linear, sample) a: f32,
            @location(1) @interpolate(perspective, centroid) b: f32,
        }
        @vertex fn vs() -> V { return V(vec4f(0.0), 0.0, 1.0); }
        @fragment fn fs(
            @location(0) @interpolate(linear, sample) a: f32,
            @location(1) @interpolate(perspective, centroid) b: f32
        ) -> @location(0) vec4f { return vec4f(a, b, a, b); }";
    let compile = |target| compile_wgsl_render_program(stage(src, "vs", &[]), Some(stage(src, "fs", &[])), 1, target, &LIMITS).unwrap();
    let metal = compile(ShaderTargetDialect::Msl);
    assert!(msl(&metal).contains("v_loc0 [[sample_no_perspective]]"));
    assert!(msl(&metal).contains("v_loc1 [[centroid_perspective]]"));
    let CompiledShaderBlob::Text(hlsl) = compile(ShaderTargetDialect::Hlsl).blob else { panic!("expected HLSL") };
    assert!(hlsl.contains("noperspective sample float v_loc0"));
    assert!(hlsl.contains("centroid float v_loc1"));

    // The stand-alone fragment module gets the same qualifiers without a vertex declaration.
    let fragment = compile_wgsl_module(src, Some("fs"), &[], ShaderTargetDialect::Msl, &LIMITS).unwrap();
    let CompiledShaderBlob::Text(text) = fragment.blob else { panic!("expected MSL") };
    assert!(text.contains("v_loc0 [[sample_no_perspective]]"));
    assert!(text.contains("v_loc1 [[centroid_perspective]]"));

    let CompiledShaderBlob::SpirV(words) = compile(ShaderTargetDialect::SpirV).blob else { panic!("expected SPIR-V") };
    let stages = unpack_spirv_stages(&words).unwrap();
    let mut inputs = Vec::new();
    let mut decorated = Vec::new();
    let mut sample_rate = false;
    let mut words = &stages.fragment.unwrap()[5..];
    while !words.is_empty() {
        let (inst, rest) = words.split_at((words[0] >> 16) as usize);
        match (inst[0] & 0xffff, &inst[1..]) {
            (OP_CAPABILITY, [35]) => sample_rate = true,
            (OP_VARIABLE, [_, id, SC_INPUT, ..]) => inputs.push(*id),
            (OP_DECORATE, [id, mode @ (DECO_NOPERSPECTIVE | DECO_CENTROID | DECO_SAMPLE)]) => decorated.push((*id, *mode)),
            _ => {}
        }
        words = rest;
    }
    assert!(sample_rate);
    assert_eq!(decorated.len(), 3);
    assert!(decorated.contains(&(inputs[0], DECO_NOPERSPECTIVE)));
    assert!(decorated.contains(&(inputs[0], DECO_SAMPLE)));
    assert!(decorated.contains(&(inputs[1], DECO_CENTROID)));
}

#[test]
fn wgsl_sample_rate_fragment_position_uses_pixel_centres() {
    use makepad_shader::shader_ir::{Builtin, ExprKind};
    let src = "
        struct Input {
            @builtin(position) pos: vec4f,
            @location(0) @interpolate(linear, sample) value: f32,
        }
        @fragment fn sampled(v: Input) -> @location(0) vec4f { return v.pos; }
        @fragment fn indexed(@builtin(position) pos: vec4f, @builtin(sample_index) i: u32)
            -> @location(0) vec4f { return pos; }
        @fragment fn plain(@builtin(position) pos: vec4f) -> @location(0) vec4f { return pos; }";
    for (entry, sample_rate) in [("sampled", true), ("indexed", true), ("plain", false)] {
        let module = compile_wgsl_module(src, Some(entry), &[], ShaderTargetDialect::SpirV, &LIMITS).unwrap();
        let exprs = module.ir.functions.iter().flat_map(|f| &f.exprs);
        assert_eq!(exprs.clone().any(|e| matches!(e.kind, ExprKind::Builtin(Builtin::Floor, _))), sample_rate);
        assert_eq!(exprs.clone().any(|e| matches!(e.kind, ExprKind::Swizzle(_, [2, 3, 0, 0], 2))), sample_rate);
    }
}

#[test]
fn wgsl_link_pads_explicit_layouts_and_keeps_reserved_names_apart() {
    // `@size(8)` puts `b` at byte 8: the IR struct needs a padding field to keep it there.
    let padded = linking::PADDED;
    let prog = render(stage(padded, "vs", &[]), Some(stage(padded, "fs", &[]))).expect("padded struct links");
    assert_eq!(bindings(&prog), [(0, 0, WgslResourceKind::UniformBuffer, 32)], "P is 32 bytes: c at 16, size rounded to 16");
    let text = msl(&prog);
    assert!(text.contains("_mp_pad"), "padding fields hold b at 8 and c at 16:\n{text}");

    // User names equal to the linker's hidden bounds block, next to a storage buffer that
    // makes the linker declare that block.
    let reserved = linking::RESERVED;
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
    let hlsl = compile_wgsl_render_program(stage(silent, "vs", &[]), Some(stage(silent, "fs", &[])), !0, ShaderTargetDialect::Hlsl, &LIMITS)
        .expect("output-less fragment links for HLSL");
    match &hlsl.blob {
        CompiledShaderBlob::Text(t) => assert!(t.contains("void pixel_main("), "a void HLSL pixel entry:\n{t}"),
        CompiledShaderBlob::SpirV(_) => panic!("expected HLSL text"),
    }
}

#[test]
fn wgsl_integer_dot_preserves_word_bits_and_vector_widths() {
    use makepad_shader::shader_ir::{BinOp, Builtin, ExprKind, IrScalar, IrTy};
    let src = "
        @group(0) @binding(0) var<storage, read_write> dst: array<u32>;
        @compute @workgroup_size(1) fn main(@builtin(global_invocation_id) id: vec3u) {
            let pair: i32 = dot(vec2i(id.xy), vec2i(-7, 11));
            let triple: u32 = dot(vec3(2, 4, 8), id);
            let word: u32 = dot(vec4u(id, dst[0]), vec4u(1, 256, 65536, 16777216));
            dst[1] = bitcast<u32>(pair) + triple + word;
        }";
    let compile = |target| compile_wgsl_compute_program(stage(src, "main", &[]), target, &LIMITS).unwrap();
    let metal = compile(ShaderTargetDialect::Msl);
    let mut widths = Vec::new();
    for expr in metal.ir.functions.iter().flat_map(|f| &f.exprs) {
        assert!(!matches!(expr.kind, ExprKind::Builtin(Builtin::Dot, _)));
        if let (ExprKind::Binary(BinOp::Mul, ..), IrTy::Vec(n, s)) = (&expr.kind, metal.ir.get(expr.ty)) {
            assert_eq!(*s, IrScalar::U32);
            widths.push(*n);
        }
    }
    assert_eq!(widths, [2, 3, 4]);
    let CompiledShaderBlob::SpirV(words) = compile(ShaderTargetDialect::SpirV).blob else { panic!("expected SPIR-V") };
    validate_spirv_module(&words).unwrap();
    for bad in [
        "const x = dot(2, 3);",
        "const x = dot(vec2u(1), vec2i(1));",
        "fn f(v: vec3u) { let x = dot(v, vec2u(1)); }",
        "fn f(v: vec3u) { let x = dot(v, vec3f(1)); }",
        "fn f(v: vec3f) { dot(v, v); }",
    ] {
        assert!(validate_wgsl_module(bad, ShaderTargetDialect::Msl, &LIMITS).is_err(), "{bad}");
    }
}

#[test]
fn compute_loads_use_the_hal_image_shape() {
    let source = "
        @group(0) @binding(0) var line: texture_1d<f32>;
        @group(0) @binding(1) var volume: texture_3d<f32>;
        @group(0) @binding(2) var<storage, read_write> dst: array<u32>;
        @compute @workgroup_size(1) fn main() {
            let x = textureDimensions(line) - 1u;
            let xyz = textureDimensions(volume, 0) - vec3u(1);
            dst[0] = pack4x8unorm(textureLoad(line, x, 0) + textureLoad(volume, xyz, 0));
        }";
    let compile = |s: &str| compile_wgsl_compute_program(stage(s, "main", &[]), ShaderTargetDialect::SpirV, &LIMITS);
    let p = compile(source).unwrap();
    assert_eq!(p.volume_params.len(), 1);
    use makepad_shader::shader_ir::{Builtin, ExprKind, TY_AINT};
    for f in &p.ir.functions {
        for expr in &f.exprs {
            if let ExprKind::Builtin(Builtin::Min | Builtin::Max, args) = &expr.kind {
                assert!(args.iter().all(|&a| f.ty_of(a) != TY_AINT), "bounds checks require concrete integers");
            }
        }
    }
    let CompiledShaderBlob::SpirV(words) = p.blob else { panic!("expected SPIR-V") };
    validate_spirv_module(&words).unwrap();
    assert!(matches!(compile(&source.replace("xyz, 0", "xyz, 1")), Err(GpuError::Unsupported(_))));
    assert!(compile(&source.replace("pack4x8unorm(textureLoad(line, x, 0) + textureLoad(volume, xyz, 0))", "pack4x8unorm(x)")).is_err());

    // Texels of another type are declared as such: the sampled type of each OpTypeImage is the
    // OpTypeInt its texels are. A storage image is of its own format, though the IR lacks it.
    let source = "
        @group(0) @binding(0) var volume: texture_3d<u32>;
        @group(0) @binding(1) var flat_: texture_2d<f32>;
        @group(0) @binding(2) var dst: texture_storage_2d<rgba8sint, write>;
        @compute @workgroup_size(1) fn main() {
            let texel = textureLoad(volume, vec3u(0), 0) + vec4u(textureLoad(flat_, vec2u(0), 0));
            textureStore(dst, vec2u(0), vec4i(texel));
        }";
    let CompiledShaderBlob::SpirV(words) = compile(source).unwrap().blob else { panic!("expected SPIR-V") };
    let words = &words[..];
    let insts = |op: u32| {
        let mut at = 5;
        std::iter::from_fn(move || {
            let start = at;
            at += (*words.get(start)? >> 16) as usize;
            Some(&words[start..at])
        }).filter(move |inst| inst[0] & 0xffff == op).collect::<Vec<_>>()
    };
    let int = |signed: u32| insts(21).iter().find(|i| i[2..] == [32, signed]).map(|i| i[1]).expect("OpTypeInt");
    let images: Vec<_> = insts(25).iter().map(|i| (i[2], i[7], i[8])).collect();
    assert!(images.contains(&(int(0), 1, 0)), "the volume is sampled as u32: {images:?}");
    assert!(images.contains(&(int(1), 2, 23)), "the storage image is Rgba8i: {images:?}");
    assert!(images.contains(&(insts(22)[0][1], 1, 0)), "the 2D image keeps its float texels: {images:?}");
}

#[test]
fn wgsl_compute_samplers_and_f16_storage() {
    let sampled = linking::SAMPLED;
    let prog = compile_wgsl_compute_program(stage(sampled, "main", &[]), ShaderTargetDialect::Msl, &LIMITS)
        .expect("sampling compute kernel");
    assert!(!prog.ir.dynamic_samplers, "a dispatch binds no samplers");
    let text = msl(&prog);
    assert!(text.contains("constexpr sampler"), "the Metal kernel declares its sampler:\n{text}");
    assert!(!text.contains("[[sampler("), "no sampler argument a dispatch would leave unbound:\n{text}");

    // Two halves per word: h[1] is the high half of word 0, h[2] the low half of word 1.
    let halves = linking::HALVES;
    compile_wgsl_compute_program(stage(halves, "main", &[]), ShaderTargetDialect::Msl, &LIMITS).expect("f16 storage on Metal");
    let prog = compile_wgsl_compute_program(stage(halves, "main", &[]), ShaderTargetDialect::SpirV, &LIMITS)
        .expect("f16 storage on SPIR-V");
    match prog.blob {
        CompiledShaderBlob::SpirV(words) => validate_spirv_module(&words).expect("valid f16 SPIR-V"),
        CompiledShaderBlob::Text(_) => panic!("expected SPIR-V"),
    }
}

#[test]
fn f16_expression_shaders_with_sized_members_and_padding_compile_on_metal() {
    // The shapes of the CTS's f16 expression shaders: `@size`d members, an `f16` or `i32` pad
    // making a uniform element 16 bytes, matrices and vectors of halves (by alias and by
    // inferred constructor), const inputs.
    let shaders = [
        "struct Input { @size(2) lhs: f16, @size(2) rhs: f16, };
        struct Output { @size(2) value: f16 };
        @group(0) @binding(0) var<storage, read_write> outputs: array<Output, 4>;
        @group(0) @binding(1) var<storage, read> inputs: array<Input, 4>;
        @compute @workgroup_size(1) fn main() {
            for (var i = 0u; i < 4; i++) { let ret = (inputs[i].lhs + inputs[i].rhs); outputs[i].value = f16(ret); }
        }",
        "struct Input { @size(2) lhs: f16, @size(2) rhs: f16, @size(12) padding: i32, };
        struct Output { @size(4) value: u32 };
        @group(0) @binding(0) var<storage, read_write> outputs: array<Output, 4>;
        @group(0) @binding(1) var<uniform> inputs: array<Input, 4>;
        @compute @workgroup_size(1) fn main() {
            for (var i = 0u; i < 4; i++) { outputs[i].value = u32(inputs[i].lhs < inputs[i].rhs); }
        }",
        "struct Input { @size(16) lhs: mat3x2<f16>, @size(8) rhs: f16, @size(8) padding: i32, };
        struct Output { @size(16) value: mat3x2<f16> };
        @group(0) @binding(0) var<storage, read_write> outputs: array<Output, 2>;
        @group(0) @binding(1) var<uniform> inputs: array<Input, 2>;
        @compute @workgroup_size(1) fn main() {
            for (var i = 0u; i < 2; i++) { outputs[i].value = inputs[i].lhs * inputs[i].rhs + inputs[i].lhs; }
        }",
        "struct Input { @size(8) lhs: vec3<f16>, @size(6) rhs: f16, @size(2) padding: f16, };
        struct Output { @size(8) value: vec3<f16> };
        @group(0) @binding(0) var<storage, read_write> outputs: array<Output, 2>;
        const values = array(Input(vec3h(1.0h, -2.0h, 65504.0h), 0.5h, 0.0h), Input(vec3(0.0h), 2.0, 0.0h));
        @compute @workgroup_size(1) fn main() {
            for (var i = 0u; i < 2; i++) { outputs[i].value = values[i].lhs % values[i].rhs; }
        }",
        "@group(0) @binding(0) var<storage, read_write> outputs: array<mat2x3h, 2>;
        @compute @workgroup_size(1) fn main() {
            let a: mat3x2h = mat3x2(1.0h, 2.0h, 3.0h, 4.0h, 5.0h, 6.0h);
            outputs[0] = mat2x3(a[0].x, a[0].y, a[1].x, a[1].y, a[2].x, a[2].y);
            outputs[1] = mat2x3h(vec3(1.0h), vec3(f16(vec2(3u, 4u).y / 8u)));
        }",
    ];
    let failures: Vec<String> = shaders
        .iter()
        .map(|body| format!("enable f16;\n{body}"))
        .filter_map(|src| match compile_wgsl_compute_program(stage(&src, "main", &[]), ShaderTargetDialect::Msl, &LIMITS) {
            Ok(prog) if msl(&prog).contains("half") => None,
            Ok(prog) => Some(format!("{src}\n-> no half in:\n{}", msl(&prog))),
            Err(e) => Some(format!("{src}\n-> {e}")),
        })
        .collect();
    assert!(failures.is_empty(), "f16 shaders that do not compile to Metal halves:\n{}", failures.join("\n\n"));
    // A struct of one f16 is 2 bytes: four outputs bind 8 bytes, four two-half inputs 16.
    let prog = compile_wgsl_compute_program(stage(&format!("enable f16;\n{}", shaders[0]), "main", &[]), ShaderTargetDialect::Msl, &LIMITS)
        .expect("f16 outputs");
    let sizes: Vec<u64> = prog.layout.resources.iter().map(|r| r.min_size).collect();
    assert_eq!(sizes, [8, 16], "outputs and inputs fit their WGSL sizes");
}

#[test]
fn entry_private_values_are_initialized_per_invocation() {
    let src = r#"
        var<private> pair: vec2u = vec2u(11u, 3u);
        var<private> values: array<u32, 2>;
        @group(0) @binding(0) var<storage, read_write> out_data: array<u32>;
        @compute @workgroup_size(2) fn main(@builtin(local_invocation_index) i: u32) {
            values[i] = pair[i];
            out_data[i] = values[0] + values[1];
        }
    "#;
    for target in [ShaderTargetDialect::Msl, ShaderTargetDialect::Hlsl, ShaderTargetDialect::SpirV] {
        let prog = compile_wgsl_compute_program(stage(src, "main", &[]), target, &LIMITS).unwrap();
        assert_eq!(prog.layout.resources.len(), 1);
        match prog.blob {
            CompiledShaderBlob::SpirV(words) => validate_spirv_module(&words).unwrap(),
            CompiledShaderBlob::Text(t) => assert!(t.contains("11"), "{t}"),
        }
    }
}

#[test]
fn workgroup_matrices_structs_and_bools_live_in_words() {
    let src = linking::WORKGROUP;
    for target in [ShaderTargetDialect::Msl, ShaderTargetDialect::Hlsl, ShaderTargetDialect::SpirV] {
        let prog = compile_wgsl_compute_program(stage(src, "main", &[]), target, &LIMITS)
            .unwrap_or_else(|e| panic!("{target:?}: workgroup composites link: {e:?}"));
        if let CompiledShaderBlob::SpirV(words) = &prog.blob {
            validate_spirv_module(words).expect("valid workgroup word SPIR-V");
        }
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

    // WebGPU counts the workgroup variables an entry point uses, each rounded up to 16 bytes.
    let wg = "var<workgroup> a: array<vec3f, 3>;
        var<workgroup> b: f32;
        var<workgroup> unused: array<vec4f, 64>;
        @compute @workgroup_size(1) fn main() { a[0] = vec3f(b); }";
    let refl = compile_wgsl_module(wg, None, &[], msl_t, &LIMITS).expect("workgroup variables").reflection;
    assert_eq!(refl.entry_points[0].workgroup_storage_size, 48 + 16, "a is 3 x 16 bytes, b rounds up to 16");
    let sized = "override n: u32;\nvar<workgroup> d: array<vec4f, n>;\n@compute @workgroup_size(1) fn main() { _ = d[0]; }";
    let prog = compile_wgsl_compute_program(stage(sized, "main", &[("n".to_string(), 1025.0)]), msl_t, &LIMITS).expect("n = 1025");
    assert_eq!(prog.workgroup_storage_size, 1025 * 16, "the pipeline's n sizes the workgroup storage");

    // A vertex stage cannot reach read_write storage; a fragment stage writes it.
    let vs = "@vertex fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> { buf[vi] = vi; return vec4<f32>(0.0); }";
    let rw = "@group(0) @binding(0) var<storage, read_write> buf: array<u32>;
        @vertex fn vs_plain() -> @builtin(position) vec4<f32> { return vec4<f32>(0.0, 0.0, 0.0, 1.0); }
        @fragment fn fs() -> @location(0) vec4<f32> { buf[0] = 1u; return vec4<f32>(1.0); }";
    compile_wgsl_module(rw, None, &[], msl_t, &LIMITS).expect("the module itself is valid");
    match compile_wgsl_module(&format!("{rw}\n{vs}"), None, &[], msl_t, &LIMITS) {
        Err(GpuError::ShaderCompile(msg)) => assert!(msg.contains("vertex") && msg.contains("'buf'"), "{msg}"),
        _ => panic!("a vertex storage write fails the module"),
    }
    let writable = (0, 0, WgslResourceKind::StorageBuffer { writable: true }, 4);
    for target in [ShaderTargetDialect::Msl, ShaderTargetDialect::Hlsl, ShaderTargetDialect::SpirV] {
        let prog = compile_wgsl_render_program(stage(rw, "vs_plain", &[]), Some(stage(rw, "fs", &[])), !0, target, &LIMITS)
            .unwrap_or_else(|e| panic!("{target:?}: a fragment storage write links: {e:?}"));
        assert_eq!(bindings(&prog), [writable], "{target:?}: the fragment's buffer binds writable");
        if let (ShaderTargetDialect::Hlsl, CompiledShaderBlob::Text(t)) = (target, &prog.blob) {
            assert!(t.contains("RWByteAddressBuffer"), "HLSL declares the written buffer as a UAV:\n{t}");
        }
    }
}

#[test]
fn fragment_outputs_render_into_their_targets_dense_attachments() {
    let src = linking::DENSE;
    let locations = |targets: u32| {
        let prog = compile_wgsl_render_program(stage(src, "vs", &[]), Some(stage(src, "fs", &[])), targets, ShaderTargetDialect::Msl, &LIMITS)
            .expect("the program links");
        let fragment = prog.ir.functions.iter().filter_map(|f| f.entry.as_ref()).find(|e| e.stage == IrStage::Fragment).expect("a fragment entry");
        fragment.outputs.iter().map(|o| o.binding).collect::<Vec<_>>()
    };
    let at = IrIoBinding::Location;
    assert_eq!(locations(!0), [at(0), at(1), at(3)], "targets at every location keep the outputs where they are");
    // targets at 1 and 3 render into attachments 0 and 1; location 0 has none and goes past them
    assert_eq!(locations(0b1010), [at(2), at(0), at(1)], "outputs take their target's rank");
}

#[test]
fn wgsl_any_texel_format_unicode_names_and_composite_storage_values() {
    let msl_t = ShaderTargetDialect::Msl;
    // WGSL names every texel format, and a pipeline stores to each, whether the IR has a storage
    // image of it or not.
    let tier1 = "@group(0) @binding(0) var t: texture_storage_2d<r8unorm, write>;
        fn touch() { textureStore(t, vec2u(0u), vec4f(1.0)); }
        @compute @workgroup_size(1) fn main() { touch(); }";
    compile_wgsl_module(tier1, None, &[], msl_t, &LIMITS).expect("an r8unorm storage texture is valid WGSL");
    let prog = compile_wgsl_compute_program(stage(tier1, "main", &[]), msl_t, &LIMITS).expect("a pipeline storing to r8unorm");
    assert_eq!(bindings(&prog), [(0, 0, WgslResourceKind::StorageTexture { format: GpuTextureFormat::R8Unorm }, 0)]);

    // A phony assignment without effect evaluates nothing (here a gather the IR has no op for);
    // the resources only it names stay in the layout and out of the program.
    let phony = "@group(0) @binding(0) var tx: texture_2d<f32>;
        @group(0) @binding(1) var s: sampler;
        @vertex fn vs() -> @builtin(position) vec4<f32> { return vec4<f32>(0.0, 0.0, 0.0, 1.0); }
        @fragment fn fs() -> @location(0) vec4<f32> { _ = textureGather(0, tx, s, vec2<f32>(0.0)); _ = s; return vec4<f32>(1.0); }";
    let prog = render(stage(phony, "vs", &[]), Some(stage(phony, "fs", &[]))).expect("a phony gather links");
    assert!(bindings(&prog).is_empty(), "the program binds neither");
    let refl = compile_wgsl_module(phony, None, &[], msl_t, &LIMITS).expect("a phony gather compiles").reflection;
    let fs = refl.entry_points.iter().find(|e| e.name == "fs").expect("fs");
    assert_eq!(fs.bind_groups[0].1.len(), 2, "the layout has the texture and the sampler");
    let names = "fn 数() -> u32 { return 1u; }
        @compute @workgroup_size(1) fn main() { let séquençage = 数(); _ = séquençage; }";
    compile_wgsl_module(names, None, &[], msl_t, &LIMITS).expect("identifiers outside ASCII");

    // Whole arrays load from storage; matrices and arrays store column by column, element by element.
    let composite = linking::COMPOSITE;
    for target in [ShaderTargetDialect::Msl, ShaderTargetDialect::Hlsl, ShaderTargetDialect::SpirV] {
        compile_wgsl_compute_program(stage(composite, "main", &[]), target, &LIMITS)
            .unwrap_or_else(|e| panic!("{target:?}: composite storage values link: {e:?}"));
    }

    // A matrix converts to its type as a whole; only the column constructor builds one.
    let conv = linking::CONVERT;
    let prog = compile_wgsl_compute_program(stage(conv, "main", &[]), msl_t, &LIMITS).expect("matrix conversions link");
    assert_eq!(msl(&prog).matches("float2x2(").count(), 1, "{}", msl(&prog));
}

#[test]
fn declaration_only_modules_validate_helpers_but_have_no_pipeline_entry() {
    let target = ShaderTargetDialect::SpirV;
    let source = "fn twice(n: u32) -> u32 { return n * 2u; }";
    let refl = validate_wgsl_module(source, target, &LIMITS).expect("a helper requires no stage");
    assert!(refl.entry_points.is_empty());
    assert!(compile_wgsl_compute_program(stage(source, "twice", &[]), target, &LIMITS).is_err());
    for bad in ["fn f() { f(); }", "fn f() { var a: array<u32, 5000>; }"] {
        assert!(matches!(validate_wgsl_module(bad, target, &LIMITS), Err(GpuError::ShaderCompile(_))), "{bad}");
    }
}

#[test]
fn overrides_are_scalar_acyclic_and_only_size_outer_workgroup_arrays() {
    let validate = |s| validate_wgsl_module(s, ShaderTargetDialect::Msl, &LIMITS);
    let module = validate("@id(65535) override n: u32 = m + 1u; @id(0) override m: u32 = 3u;
        var<workgroup> data: array<u32, n>; @compute @workgroup_size(n) fn main() {}").unwrap();
    assert_eq!(module.entry_points[0].workgroup_size, [4, 1, 1]);
    let logic = validate("override n: u32 = 9u; override in_range = n >= 5 && n < 12;
        override outside: bool = n == 0 || !in_range;").unwrap();
    let default = |name| logic.overrides.iter().find(|o| o.name == name).unwrap().default_value;
    assert_eq!(default("in_range"), 1.0);
    assert_eq!(default("outside"), 0.0);
    validate("override n = 2; fn f(a: ptr<workgroup, array<u32, n>>) {}").unwrap();
    validate("const n = 2; var<private> data: array<u32, n>;").unwrap();
    for bad in [
        "override a = a;", "override a = b; override b = a;",
        "@id(65536) override n = 1;", "@id(4294967296) override n = 1;",
        "@id(0) override a = 1; @id(0) override b = 2;", "@id(1) @id(2) override n = 1;",
        "override a;", "override a: vec2f;", "override a: u32 = 1i;", "override a = vec2i();",
        "var<private> a = 1; override b = a;", "override a = f(); fn f() -> u32 { return 1u; }",
        "var<private> a: array<u32, n>; override n = 2;",
        "override n = 2; var<workgroup> a: array<array<u32, n>, 2>;",
        "override n = 2; fn f() { var a: array<u32, n>; }",
    ] {
        assert!(matches!(validate(bad), Err(GpuError::ShaderCompile(_))), "{bad}");
    }
}

#[test]
fn pipeline_constants_name_overrides_fit_their_types_and_fail_entry_points_reading_errors() {
    let msl_t = ShaderTargetDialect::Msl;
    let over = "override cu: u32 = 0u;
        override cx: u32 = 1u / cu;
        @compute @workgroup_size(1) fn ok() { _ = cu; }
        @compute @workgroup_size(1) fn bad() { _ = cx; }";
    compile_wgsl_compute_program(stage(over, "ok", &[]), msl_t, &LIMITS).expect("cx is not read");
    validation(compile_wgsl_compute_program(stage(over, "bad", &[]), msl_t, &LIMITS), "_ = cx divides by zero");
    let one = [("cu".to_string(), 1.0)];
    compile_wgsl_compute_program(stage(over, "bad", &one), msl_t, &LIMITS).expect("cx = 1u / 1u");

    // An override beside run-time operands fails the pipelines that run them.
    let beside = "override n: i32; var<private> p: i32;
        fn f() -> i32 { return p / n + p << u32(n); }
        @compute @workgroup_size(1) fn ok() { _ = n != 0 && 1 / n == 0; _ = clamp(p, 0, 40); }
        @compute @workgroup_size(1) fn bad() { _ = clamp(f(), n, 40); }";
    for (n, ok) in [(3.0, true), (0.0, false), (32.0, false), (41.0, false)] {
        let set = [("n".to_string(), n)];
        compile_wgsl_compute_program(stage(beside, "ok", &set), msl_t, &LIMITS).expect("none of it runs");
        let r = compile_wgsl_compute_program(stage(beside, "bad", &set), msl_t, &LIMITS);
        if ok { r.expect("n = 3"); } else { validation(r, &format!("n = {n}")); }
    }

    // A key is the override's @id when it has one, else its name; integers truncate and must fit.
    let keyed = "@id(1000) override c2: u32 = 10u;
        override c1: u32 = 0u;
        override ci: i32 = 0;
        override cf: f32 = 0.0;
        @compute @workgroup_size(1) fn main() { _ = c1; _ = c2; _ = ci; _ = cf; }";
    for (key, v, ok) in [
        ("1000", 1.0, true),
        ("c2", 1.0, false),
        ("c9", 0.0, false),
        ("c1", 4294967295.0, true),
        ("c1", -1.0, false),
        ("c1", 4294967296.0, false),
        ("ci", -2147483648.5, true),
        ("ci", 2147483648.0, false),
        ("cf", 3.4028234663852886e38, true),
        ("cf", 3.4028235677973366e38, false),
    ] {
        let set = [(key.to_string(), v)];
        let r = compile_wgsl_compute_program(stage(keyed, "main", &set), msl_t, &LIMITS);
        if ok {
            r.unwrap_or_else(|e| panic!("{key} = {v}: {e:?}"));
        } else {
            validation(r, &format!("{key} = {v}"));
        }
    }
}

#[test]
fn compute_modules_and_pipelines_take_every_texture_kind() {
    let kinds = [
        "texture_1d<f32>", "texture_2d_array<i32>", "texture_3d<u32>", "texture_cube<f32>",
        "texture_cube_array<f32>", "texture_multisampled_2d<f32>", "texture_depth_2d",
        "texture_depth_2d_array", "texture_depth_cube", "texture_depth_cube_array",
        "texture_depth_multisampled_2d", "texture_storage_1d<r32sint, write>",
        "texture_storage_2d<r32sint, write>", "texture_storage_3d<r32float, write>",
    ];
    let mut failed = Vec::new();
    for kind in kinds {
        let src = format!("@group(0) @binding(0) var res: {kind};\n@compute @workgroup_size(1) fn main() {{ _ = res; }}");
        for target in [ShaderTargetDialect::Msl, ShaderTargetDialect::Hlsl, ShaderTargetDialect::SpirV] {
            if let Err(e) = compile_wgsl_module(&src, None, &[], target, &LIMITS) {
                failed.push(format!("module {kind} {target:?}: {e:?}"));
            }
            if let Err(e) = compile_wgsl_compute_program(stage(&src, "main", &[]), target, &LIMITS) {
                failed.push(format!("pipeline {kind} {target:?}: {e:?}"));
            }
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

#[test]
fn oversized_types_fail_to_compile_and_workgroup_memory_starts_zeroed() {
    let compute = |src: &str| compile_wgsl_compute_program(stage(src, "main", &[]), ShaderTargetDialect::Msl, &LIMITS);
    let compile_error = |src: &str, what: &str| match compute(src) {
        Err(GpuError::ShaderCompile(m)) => m,
        other => panic!("{what}: expected a compile error, got {:?}", other.map(|p| bindings(&p))),
    };
    let huge = "struct S { a: array<array<vec4f, 65536>, 65536> };
        @group(0) @binding(0) var<storage, read_write> out: array<S>;
        @compute @workgroup_size(1) fn main() { out[0].a[0][0] = vec4f(1.0); }";
    assert!(compile_error(huge, "a struct past u32 bytes").contains("too large"));
    let copy = "@group(0) @binding(0) var<storage, read_write> a: array<array<f32, 65536>, 2>;
        @compute @workgroup_size(1) fn main() { a[0] = a[1]; }";
    let m = compile_error(copy, "a composite copy past the IR budget");
    assert!(m.contains("IR expressions"), "{m}");

    let barrier = "threadgroup_barrier(mem_flags::mem_threadgroup)";
    let zeroed = linking::ZEROED;
    let prog = compute(zeroed).expect("workgroup words link");
    assert!(msl(&prog).contains(barrier), "the invocations clear the workgroup words, then meet at a barrier:\n{}", msl(&prog));
    let plain = "@group(0) @binding(0) var<storage, read_write> out: array<f32>;
        @compute @workgroup_size(4) fn main() { out[0] = 1.0; }";
    assert!(!msl(&compute(plain).expect("plain compute links")).contains(barrier), "no workgroup memory, no prologue");
}

#[test]
fn calls_take_their_argument_counts_and_multisampled_textures_count_their_samples() {
    let compute = |body: &str, target| {
        let src = format!("@group(0) @binding(0) var ms: texture_multisampled_2d<f32>;
            @group(0) @binding(1) var layers: texture_2d_array<f32>;
            @group(0) @binding(2) var s: sampler;
            @group(0) @binding(3) var<storage, read_write> out: array<u32>;
            fn half(x: f32) -> f32 {{ return x * 0.5; }}
            @compute @workgroup_size(1) fn main() {{ {body} }}");
        compile_wgsl_compute_program(stage(&src, "main", &[]), target, &LIMITS)
    };
    for target in [ShaderTargetDialect::Msl, ShaderTargetDialect::Hlsl, ShaderTargetDialect::SpirV] {
        assert!(compute("out[0] = textureNumSamples(ms) + u32(half(2.0));", target).is_ok(), "{target:?}");
        let p = compute("out[0] = u32(textureLoad(ms, vec2i(1), 3).x);", target).unwrap();
        use makepad_shader::shader_ir::{Builtin, ExprKind, IrLit};
        let mut loads = 0;
        for f in &p.ir.functions {
            for e in &f.exprs {
                let ExprKind::TexLoad(_, _, _, mut lod) = e.kind else { continue };
                // Look through the shader safety pass's bounds clamps.
                while let ExprKind::Builtin(Builtin::Min | Builtin::Max, args) = &f.exprs[lod as usize].kind {
                    lod = args[0];
                }
                assert!(matches!(f.exprs[lod as usize].kind, ExprKind::Lit(IrLit::I32(0))));
                loads += 1;
            }
        }
        assert_eq!(loads, 1);
    }
    for bad in [
        "out[0] = textureNumSamples();",
        "out[0] = u32(textureLoad(ms, vec2i(1)).x);",
        "out[0] = u32(textureLoad(ms, vec2i(1), 0.5).x);",
        "out[0] = textureDimensions().x;",
        "out[0] = u32(half());",
        "out[0] = u32(half(1.0, 2.0));",
        "out[0] = u32(min(1.0));",
        "out[0] = u32(textureSampleLevel(layers, s, vec2f(0.5), 0).x);",
        "out[0] = textureNumLevels();",
        "out[0] = textureNumLayers(layers, 1);",
        "out[0] = textureNumLevels(ms);",
        "out[0] = textureNumLayers(ms);",
        "out[0] = textureNumSamples(layers);",
        "_ = textureNumLevels(ms);",
        "_ = textureNumLayers(layers, 1);",
        "let wrong: i32 = textureNumLevels(layers);",
        "let wrong: vec2u = textureNumLayers(layers);",
        "textureNumLevels(layers);",
    ] {
        assert!(matches!(compute(bad, ShaderTargetDialect::SpirV), Err(GpuError::ShaderCompile(_))), "{bad}");
    }
}

#[test]
fn texture_counts_query_native_views_in_all_three_backends() {
    use makepad_shader::shader_ir_compute::StorageTextureFormat;
    use makepad_shader::spirv::*;
    assert_eq!(StorageTextureFormat::Rg32f.spirv_format(), 6);
    let src = "@group(0) @binding(0) var layers: texture_2d_array<u32>;
        @group(0) @binding(1) var cubes: texture_depth_cube_array;
        @group(0) @binding(2) var img: texture_storage_2d_array<rg32float, write>;
        @group(0) @binding(3) var<storage, read_write> dst: array<u32>;
        fn count() -> u32 { return textureNumLayers(layers) + textureNumLevels(layers); }
        @compute @workgroup_size(1) fn main() {
            dst[0] = count() + textureNumLevels(cubes) + textureNumLayers(cubes) + textureNumLayers(img);
        }";
    let compile = |target| compile_wgsl_compute_program(stage(src, "main", &[]), target, &LIMITS).unwrap();
    let metal = compile(ShaderTargetDialect::Msl);
    let text = msl(&metal);
    assert!(text.contains("texture2d_array<uint>") && text.contains("texturecube_array<float>"), "{text}");
    assert_eq!(text.matches(".get_num_mip_levels()").count(), 2);
    assert_eq!(text.matches(".get_array_size()").count(), 3);
    let CompiledShaderBlob::Text(hlsl) = compile(ShaderTargetDialect::Hlsl).blob else { panic!("expected HLSL") };
    assert!(hlsl.contains("Texture2DArray<uint4>") && hlsl.contains("RWTexture2DArray<float2>"), "{hlsl}");
    assert_eq!(hlsl.matches(".GetDimensions(0u, w, h, z, levels)").count(), 2, "{hlsl}");
    assert!(hlsl.contains("image_img.GetDimensions(w, h, z)"), "{hlsl}");
    let CompiledShaderBlob::SpirV(words) = compile(ShaderTargetDialect::SpirV).blob else { panic!("expected SPIR-V") };
    validate_spirv_module(&words).unwrap();
    let mut ops = Vec::new();
    let mut pos = 5;
    while pos < words.len() {
        let start = pos;
        pos += (words[pos] >> 16) as usize;
        ops.push((words[start] & 0xffff, &words[start + 1..pos]));
    }
    let count = |op| ops.iter().filter(|(o, _)| *o == op).count();
    assert_eq!(count(OP_IMAGE_QUERY_LEVELS), 2);
    assert_eq!(count(OP_IMAGE_QUERY_SIZE_LOD), 2);
    assert_eq!(count(OP_IMAGE_QUERY_SIZE), 1);
    assert!(ops.iter().any(|&(op, a)| op == OP_TYPE_IMAGE && a[2..] == [DIM_2D, 0, 1, 0, 2, 6]));
    assert!(ops.iter().any(|&(op, a)| op == OP_CAPABILITY && a == [CAP_IMAGE_QUERY]));
    for bad in ["texture_external", "texture_storage_2d<rgba8unorm, write>", "texture_depth_multisampled_2d"] {
        let src = format!("@group(0) @binding(0) var t: {bad}; fn count() -> u32 {{ return textureNumLevels(t); }}");
        assert!(validate_wgsl_module(&src, ShaderTargetDialect::SpirV, &LIMITS).is_err(), "{bad}");
    }
}

#[test]
fn linear_indices_use_the_dispatch_dimensions() {
    let src = "
        requires linear_indexing;
        struct Input { @builtin(workgroup_index) group: u32 }
        @group(0) @binding(0) var<storage, read_write> b: array<u32>;
        @compute @workgroup_size(3, 5, 2)
        fn main(input: Input, @builtin(global_invocation_index) index: u32) {
            b[index] = input.group;
        }";
    let compile = |target| compile_wgsl_compute_program(stage(src, "main", &[]), target, &LIMITS).unwrap();
    assert!(msl(&compile(ShaderTargetDialect::Msl)).contains("threadgroups_per_grid"));
    compile(ShaderTargetDialect::Hlsl);
    let CompiledShaderBlob::SpirV(words) = compile(ShaderTargetDialect::SpirV).blob else { panic!("expected SPIR-V") };
    validate_spirv_module(&words).unwrap();

    for bad in [
        "@compute @workgroup_size(1) fn main(@builtin(workgroup_index) x: i32) {}",
        "@fragment fn fs(@builtin(global_invocation_index) x: u32) {}",
        "struct A { @builtin(workgroup_index) a: u32 }
         @compute @workgroup_size(1) fn main(a: A, @builtin(workgroup_index) b: u32) {}",
    ] {
        assert!(validate_wgsl_module(bad, ShaderTargetDialect::Msl, &LIMITS).is_err(), "{bad}");
    }
}

#[test]
fn fragment_depth_mode_survives_linking() {
    use makepad_shader::spirv::{EXEC_MODE_DEPTH_GREATER, EXEC_MODE_DEPTH_LESS, EXEC_MODE_DEPTH_REPLACING, OP_EXECUTION_MODE};
    use makepad_web_gpu_shader::emit::unpack_spirv_stages;
    let vs = "@vertex fn vs() -> @builtin(position) vec4f { return vec4f(0.0, 0.0, 0.5, 1.0); }";
    for (mode, depth, exec) in [("less", "0.25", EXEC_MODE_DEPTH_LESS), ("greater", "0.75", EXEC_MODE_DEPTH_GREATER)] {
        let fs = format!("requires fragment_depth; @fragment fn fs() -> @builtin(frag_depth, {mode},) f32 {{ return {depth}; }}");
        let compile = |target| compile_wgsl_render_program(stage(vs, "vs", &[]), Some(stage(&fs, "fs", &[])), 0, target, &LIMITS).unwrap();
        assert!(msl(&compile(ShaderTargetDialect::Msl)).contains(&format!("[[depth({mode})]]")));
        let CompiledShaderBlob::SpirV(words) = compile(ShaderTargetDialect::SpirV).blob else { panic!("expected SPIR-V") };
        let fragment = unpack_spirv_stages(&words).unwrap().fragment.unwrap();
        let mut words = &fragment[5..];
        let mut modes = Vec::new();
        while !words.is_empty() {
            let (inst, rest) = words.split_at((words[0] >> 16) as usize);
            if inst[0] & 0xffff == OP_EXECUTION_MODE { modes.push(inst[2]); }
            words = rest;
        }
        assert!(modes.contains(&EXEC_MODE_DEPTH_REPLACING) && modes.contains(&exec));
    }
    for bad in [
        "@fragment fn fs() -> @builtin(frag_depth, equal) f32 { return 0.0; }",
        "@fragment fn fs() -> @builtin(frag_depth, less) u32 { return 0u; }",
        "@fragment fn fs(@builtin(frag_depth, less) depth: f32) {}",
        "@fragment fn fs(@builtin(position, greater) pos: vec4f) {}",
    ] {
        assert!(validate_wgsl_module(bad, ShaderTargetDialect::Msl, &LIMITS).is_err(), "{bad}");
    }
}
