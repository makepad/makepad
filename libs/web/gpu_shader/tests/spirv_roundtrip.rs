#![forbid(unsafe_code)]

//! Exercise the same lowered, safety-hardened programs as the frontend and
//! linker suites. Each emitted SPIR-V module contains just one stage.

use std::collections::HashMap;

use makepad_shader::{self, shader_ir::{FuncId, IrModule, IrStage}};
use makepad_web_gpu_shader::{
    compile_webgl_program, compile_wgsl_compute_program, compile_wgsl_module,
    compile_wgsl_render_program, emit::emit_module, CompiledShaderBlob, ShaderCompileLimits,
    ShaderTargetDialect, WgslStageSource,
};
use makepad_web_types::GpuError;

#[path = "../../../../platform/shader/tests/common/spirv_roundtrip.rs"]
pub mod spirv_roundtrip;
#[path = "support/frontends.rs"]
mod frontends;
#[path = "support/linking.rs"]
mod linking;

const LIMITS: ShaderCompileLimits = ShaderCompileLimits::DEFAULT;

fn check(name: &str, ir: &IrModule, stages: &[IrStage]) {
    let mut seen = Vec::new();
    for (i, f) in ir.functions.iter().enumerate() {
        let Some(entry) = &f.entry else { continue };
        let stage = entry.stage;
        let label = format!("spv_{name}_{stage:?}");
        eprintln!("{label}");
        let read = spirv_roundtrip::roundtrip(ir, i as FuncId, false, 0);
        assert_eq!(read.entries[0].stage, stage);
        seen.push(stage);

        let CompiledShaderBlob::Text(msl) = emit_module(&read.ir, ShaderTargetDialect::Msl).unwrap()
            else { panic!("{label}: expected MSL") };
        let entry = match stage {
            IrStage::Vertex => "vertex_main(",
            IrStage::Fragment => "fragment_main(",
            IrStage::Compute => "kernel_main(",
        };
        assert!(msl.contains(entry) && !msl.contains("compute_kernel_builtin_unsupported"), "{label}: {msl}");
        frontends::assert_valid_msl(&label, &msl);
        let hlsl = emit_module(&read.ir, ShaderTargetDialect::Hlsl);
        if name == "storage_texture_cas" {
            let Err(GpuError::ShaderCompile(diagnostic)) = hlsl else {
                panic!("{label}: expected the D3D11 compute backend's AtomicCas diagnostic")
            };
            assert_eq!(diagnostic, "AtomicCas is unsupported by the D3D11 compute backend (cs_5_0)");
            continue;
        }
        let CompiledShaderBlob::Text(hlsl) = hlsl.unwrap()
            else { panic!("{label}: expected HLSL") };
        let entry = if stage == IrStage::Fragment { "pixel_main(" } else { entry };
        assert!(hlsl.contains(entry), "{label}: {hlsl}");
    }
    assert_eq!(seen.len(), stages.len(), "{name}: {seen:?}");
    assert!(stages.iter().all(|s| seen.contains(s)), "{name}: {seen:?}");
}

const DRAW: &[IrStage] = &[IrStage::Vertex, IrStage::Fragment];
const COMPUTE: &[IrStage] = &[IrStage::Compute];

#[test]
fn glsl_es_materials_and_uniform_layouts() {
    for (name, req) in [
        ("mesh_standard", frontends::mesh_standard()),
        ("ubo_mrt", frontends::ubo_mrt()),
        ("std140", frontends::std140()),
        ("light_structs", frontends::light_structs()),
    ] {
        let program = compile_webgl_program(&req, ShaderTargetDialect::SpirV, &LIMITS).unwrap();
        check(name, &program.ir, DRAW);
    }
}

#[test]
fn glsl_es_flow_builtins_and_inout() {
    for (name, req) in [
        ("loop_fuel", frontends::loop_fuel()),
        ("clip_z", frontends::clip_z()),
        ("point_size", frontends::point_size()),
        ("shadow_bias", frontends::shadow_bias()),
    ] {
        let program = compile_webgl_program(&req, ShaderTargetDialect::SpirV, &LIMITS).unwrap();
        check(name, &program.ir, DRAW);
    }
}

#[test]
fn wgsl_render_modules() {
    for (name, source) in [
        ("pbr", frontends::PBR_WGSL),
        ("wgsl_clip_z", frontends::WGSL_CLIP_Z),
        ("render_storage", frontends::RENDER_STORAGE_WGSL),
    ] {
        let program = compile_wgsl_module(source, None, &[], ShaderTargetDialect::SpirV, &LIMITS).unwrap();
        check(name, &program.ir, DRAW);
    }
}

#[test]
fn wgsl_compute_modules() {
    let particles = [("WG_SIZE".into(), 128.0), ("DT".into(), 0.032)];
    for (name, source, entry, overrides) in [
        ("particle", frontends::PARTICLE_COMPUTE, "cs_step", &particles[..]),
        ("storage_texture_cas", frontends::RW_COMPUTE_WGSL, "cs_rw", &[]),
        ("wgsl_loop", frontends::WGSL_LOOP, "main", &[]),
    ] {
        let program = compile_wgsl_module(source, Some(entry), overrides, ShaderTargetDialect::SpirV, &LIMITS).unwrap();
        check(name, &program.ir, COMPUTE);
    }
}

#[test]
fn wgsl_linked_draw_stages() {
    let overrides = [("k".into(), 2.0)];
    for (name, source, fragment, targets, overrides) in [
        ("uniform", linking::MULTI_ENTRY, Some("fa"), !0, &[][..]),
        ("storage", linking::MULTI_ENTRY, Some("fb"), !0, &overrides[..]),
        ("padded", linking::PADDED, Some("fs"), !0, &[]),
        ("dense", linking::DENSE, Some("fs"), 0b1010, &[]),
        ("reserved", linking::RESERVED, None, !0, &[]),
    ] {
        let stage = |entry| WgslStageSource { source, entry: Some(entry), overrides };
        let program = compile_wgsl_render_program(
            stage("vs"), fragment.map(stage), targets, ShaderTargetDialect::SpirV, &LIMITS,
        ).unwrap();
        check(name, &program.ir, if fragment.is_some() { DRAW } else { &[IrStage::Vertex] });
    }
}

#[test]
fn wgsl_linked_compute_stages() {
    for (name, source) in [
        ("sampled", linking::SAMPLED),
        ("view_counts", "@group(0) @binding(0) var t: texture_2d_array<f32>;
            @group(0) @binding(1) var<storage, read_write> dst: array<u32>;
            @compute @workgroup_size(1) fn main() { dst[0] = textureNumLevels(t) + textureNumLayers(t); }"),
        ("halves", linking::HALVES),
        ("workgroup", linking::WORKGROUP),
        ("composite", linking::COMPOSITE),
        ("convert", linking::CONVERT),
        ("zeroed", linking::ZEROED),
    ] {
        let stage = WgslStageSource { source, entry: Some("main"), overrides: &[] };
        let program = compile_wgsl_compute_program(stage, ShaderTargetDialect::SpirV, &LIMITS).unwrap();
        check(name, &program.ir, COMPUTE);
    }
}

/// Panics at an arithmetic, bit, logical or comparison instruction of `words` with an operand
/// of other lanes than its result has. Drivers trust modules to have none.
fn assert_lanes_agree(words: &[u32]) {
    use makepad_shader::spirv::*;
    const GLSL_LANEWISE: [std::ops::RangeInclusive<u32>; 4] = [1..=32, 37..=46, 49..=50, 69..=81];
    let mut lanes: HashMap<u32, u32> = HashMap::new();
    let mut values: HashMap<u32, u32> = HashMap::new();
    let mut at = 5;
    while at < words.len() {
        let (op, len) = (words[at] & 0xffff, (words[at] >> 16) as usize);
        let args = &words[at + 1..at + len];
        at += len;
        match op {
            OP_TYPE_BOOL | OP_TYPE_INT | OP_TYPE_FLOAT => { lanes.insert(args[0], 1); continue; }
            OP_TYPE_VECTOR => { lanes.insert(args[0], args[2]); continue; }
            _ if args.len() < 2 => continue,
            _ => {}
        }
        let Some(&n) = lanes.get(&args[0]) else { continue };
        values.insert(args[1], n);
        let operands = match op {
            OP_EXT_INST if GLSL_LANEWISE.iter().any(|r| r.contains(&args[3])) => &args[4..],
            126..=141 | 164..=191 | 194..=200 | 204..=205 => &args[2..],
            201 => &args[2..4],
            202..=203 => &args[2..3],
            _ => continue,
        };
        for v in operands {
            assert_eq!(values.get(v).unwrap_or(&n), &n, "an operand of instruction {op} {args:?}");
        }
    }
}

#[test]
fn numeric_operations_keep_their_lanes() {
    let floats = "abs(x) acos(x) acosh(x) asin(x) asinh(x) atan(x) atanh(x) ceil(x) cos(x) cosh(x) degrees(x) exp(x) exp2(x) floor(x) fract(x)
        inverseSqrt(x) log(x) log2(x) radians(x) round(x) saturate(x) sign(x) sin(x) sinh(x) sqrt(x) tan(x) tanh(x) trunc(x) length(x)
        atan2(x,x) distance(x,x) max(x,x) min(x,x) pow(x,x) step(x,x) clamp(x,x,x) fma(x,x,x) mix(x,x,x) smoothstep(x,x,x)
        ldexp(x,I(x)) select(x,x,x<x) select(x,x,true) modf(x).whole frexp(x).fract x%x x/x -x";
    let float_vectors = "normalize(x) dot(x,x) reflect(x,x) faceForward(x,x,x) refract(x,x,x[0]) mix(x,x,x[1]) x[0]*x x/x[1] x%x[1] x[0]-x";
    let ints = "abs(x) countLeadingZeros(x) countOneBits(x) countTrailingZeros(x) firstLeadingBit(x) firstTrailingBit(x) reverseBits(x)
        max(x,x) min(x,x) clamp(x,x,x) extractBits(x,1,x0) insertBits(x,x,1,x0) select(x,x,x<x) x/x x%x x<<U(x) x>>U(x) ~x x^x x&x x|x";
    let int_vectors = "dot(x,x) x*x[1] x[0]/x x%x[1]";
    for scalar in ["f32", "f16", "i32", "u32"] {
        let (all, vectors) = if scalar.starts_with('f') { (floats, float_vectors) } else { (ints, int_vectors) };
        let mut body = String::new();
        for n in 1..=4 {
            let of = |s: &str| if n == 1 { s.to_string() } else { format!("vec{n}<{s}>") };
            let (ty, i32s, u32s) = (of(scalar), of("i32"), of("u32"));
            body += &format!("{{ var x = {ty}({scalar}(at)); let x0 = at; ");
            for call in all.split_whitespace().chain(vectors.split_whitespace().filter(|_| n > 1)) {
                let call = call.replace("I(", &format!("{i32s}(")).replace("U(", &format!("{u32s}("));
                body += &format!("x += {call};\n");
            }
            body += &format!("out[{n}] = f32({}); }}\n", if n == 1 { "x" } else { "x[1]" });
        }
        let source = format!("{} @group(0) @binding(0) var<storage, read_write> out: array<f32>;
            @compute @workgroup_size(1) fn main(@builtin(local_invocation_index) at: u32) {{ {body} }}", if scalar == "f16" { "enable f16;" } else { "" });
        let program = compile_wgsl_module(&source, Some("main"), &[], ShaderTargetDialect::SpirV, &LIMITS).unwrap();
        let CompiledShaderBlob::SpirV(words) = &program.blob else { panic!("expected SPIR-V") };
        assert_lanes_agree(words);
    }
}
