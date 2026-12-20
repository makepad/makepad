//! Feed the binaries produced by the Splash Vulkan path back into the IR.
//! The kernel host ABI supplies sampler state, which lives outside SPIR-V.

use makepad_script::*;
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_ir_compute::*;
use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, draw_spirv, IrCompileOptions};
use makepad_shader::shader_ir::{IrGlobalKind, IrStage};
use makepad_shader::shader_ir_compute_text::compute_text;

#[path = "../../shader/tests/common/spirv_roundtrip.rs"]
pub mod spirv_roundtrip;
#[path = "support/compute_programs.rs"]
mod compute;
#[path = "support/coopmat_programs.rs"]
mod coopmat;
#[path = "support/instance_programs.rs"]
mod instances;
#[path = "support/kernel_variants.rs"]
mod variants;
#[path = "support/ml_programs.rs"]
mod ml;
#[path = "support/texture_programs.rs"]
mod textures;
#[cfg(target_os = "macos")]
#[path = "support/native_shader.rs"]
mod native_shader;

fn with_program(name: &str, source: &str, check: impl FnOnce(&mut ScriptVm, ScriptObject)) {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{source}");
    let value = vm.with_instruction_limit(50_000_000, |vm| vm.eval(ScriptMod::new("", "", name, 0, 0, &code, &[])));
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "{name}: {errors:?}");
    let root = vm.heap_mut().new_object_ref(value.as_object().expect("Splash object"));
    check(&mut vm, root.as_object());
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "{name}: {errors:?}");
}

fn kernel(vm: &mut ScriptVm, name: &str, obj: ScriptObject, flags: u32) {
    eprintln!("{name} (flags {flags})");
    let opts = ComputeCompileOptions { target: ComputeTarget::Spirv, spirv_flags: flags, ..Default::default() };
    let k = compile_compute_kernel_with_result(vm, obj, opts).view().to_kernel()
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "{name}: {errors:?}");
    let read = spirv_roundtrip::roundtrip_words(k.code.as_spirv().unwrap(), false, flags);
    let entry = &read.entries[0];
    assert_eq!(entry.stage, IrStage::Compute);
    assert_eq!(read.ir.workgroup, k.layout.workgroup);
    let slots = |l: &ComputeLayout| l.slots.iter().map(|s| (s.kind, s.offset, s.size)).collect::<Vec<_>>();
    let restored = compute_layout(&read.ir).unwrap();
    assert_eq!(slots(&restored), slots(&k.layout), "{name}");
    assert_eq!(restored.push_size, k.layout.push_size, "{name}");

    let target = compute_target_layout(&read.ir, ComputeTarget::Msl);
    // Metal supports floating-point cooperative matrices. Exercise the
    // integer cases on its scalar fallback as well as native SPIR-V.
    if flags & SPIRV_EMULATE_COOPMAT == 0 && k.layout.cooperative_matrices.iter().any(|m| !m.scalar.is_float()) {
        let diagnostic = target.unwrap_err();
        let limit = if k.layout.workgroup.iter().product::<u32>() % 32 == 0 { "f16, bf16, and f32" } else { "multiple of 32" };
        assert!(diagnostic.contains(limit), "{name}: {diagnostic}");
        return;
    }
    let mut layout = target.unwrap_or_else(|e| panic!("{name}: {e}"));
    let samplers = read.ir.globals.iter().filter(|g| matches!(g.kind, IrGlobalKind::Sampler(_))).count();
    assert_eq!(samplers, k.layout.samplers.len(), "{name}");
    layout.samplers = k.layout.samplers;
    let msl = compute_text(&read.ir, entry.func, &layout).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert!(msl.contains("kernel void kernel_main(") && !msl.contains("compute_kernel_builtin_unsupported"), "{name}: {msl}");
    #[cfg(target_os = "macos")]
    native_shader::metal(&msl, layout.precise_math).unwrap_or_else(|e| panic!("{name}: {e}\n{msl}"));
}

#[test]
fn compute_kernel() {
    with_program("short_circuit", include_str!("support/short_circuit.splash"), |vm, obj| {
        kernel(vm, "short_circuit", obj, 0);
    });
    let params = compute::params(10);
    for (name, body) in [
        ("scale", compute::SCALE),
        ("row_sum", compute::ROW_SUM),
        ("packed", compute::PACKED),
        ("samples", compute::SAMPLES),
        ("implicit", compute::IMPLICIT),
        ("params", params.as_str()),
        ("atomic_barrier", compute::ATOMIC_BARRIER),
        ("atomic_min_max", compute::ATOMIC_MIN_MAX),
        ("storage_textures", compute::STORAGE_TEXTURES),
        ("workgroup_barrier", compute::WORKGROUP_BARRIER),
    ] {
        with_program(name, &format!("{{\n{body}\n}}"), |vm, obj| kernel(vm, name, obj, 0));
    }
}

#[test]
fn compute_param_layouts() {
    for (scalar, vector) in [("f32", "f"), ("u32", "u"), ("i32", "i")] {
        for lanes in 1..=4 {
            let (ty, body) = compute::resource_params(scalar, vector, lanes);
            with_program(&ty, &format!("{{\n{body}\n}}"), |vm, obj| kernel(vm, &ty, obj, 0));
        }
    }
}

#[test]
fn ml_primitives() {
    for (name, body) in [
        ("bf_round", ml::BF_ROUND),
        ("quant_pairs", ml::QUANT_PAIRS),
        ("signed_dot", ml::SIGNED_DOT),
        ("swap_words", ml::SWAP_WORDS),
        ("copy_tiles", ml::COPY_TILES),
        ("wide_bits", ml::WIDE_BITS),
    ] {
        with_program(name, body, |vm, obj| kernel(vm, name, obj, 0));
    }
}

#[test]
fn atomic_float_native_and_emulated() {
    with_program("atomic_regression", variants::ATOMICS, |vm, obj| {
        kernel(vm, "atomic_regression", obj, SPIRV_EMULATE_F32_ATOMIC_BUFFER | SPIRV_EMULATE_F32_ATOMIC_SHARED);
    });
    with_program("atomic_sum", ml::ATOMIC_SUM, |vm, obj| {
        for buffer in [0, SPIRV_EMULATE_F32_ATOMIC_BUFFER] {
            for shared in [0, SPIRV_EMULATE_F32_ATOMIC_SHARED] {
                kernel(vm, "atomic_sum", obj, buffer | shared);
            }
        }
    });
}

#[test]
fn coopmat_emit() {
    for (name, source) in [
        ("f16", coopmat::gemm_source("f16", false)),
        ("bf16", coopmat::gemm_source("bf16", true)),
        ("i8", coopmat::byte_gemm_source("i8", "i32")),
        ("epilogue", coopmat::EPILOGUE.into()),
        ("attention", coopmat::FA2.into()),
    ] {
        with_program(name, &source, |vm, obj| {
            for flags in [0, SPIRV_EMULATE_COOPMAT] {
                kernel(vm, name, obj, flags);
            }
        });
    }
}

fn corpus(file: &str, source: &str) {
    with_program(file, source, |vm, root| {
        let mut count = 0;
        for field in vm.heap().map_entries_ordered(root) {
            let name = field.key.as_id().unwrap().to_string();
            if name.starts_with("reject_") { continue }
            let obj = field.value.as_object().unwrap();
            kernel(vm, &name, obj, 0);
            count += 1;
            if file == "cooperative_test" {
                // The fallback requires whole 32-lane workgroups.
                let obj = if name == "component_conversions" {
                    let specialized = vm.heap_mut().new_with_proto(obj.into());
                    vm.heap_mut().set_value(specialized, LiveId::from_str("workgroup_size").into(), 32u32.into(), NoTrap);
                    kernel(vm, &name, specialized, 0);
                    specialized
                } else { obj };
                kernel(vm, &name, obj, SPIRV_EMULATE_COOPMAT);
            }
        }
        assert!(count > 0, "{file}");
        eprintln!("{file}: {count} kernels");
    });
}

macro_rules! kernel_corpus {
    ($($name:ident),*) => {$(
        #[test]
        fn $name() {
            corpus(stringify!($name), include_str!(concat!("../../../libs/ai/vulkan/kernels/", stringify!($name), ".splash")));
        }
    )*};
}

kernel_corpus!(attention_d64, cooperative_test, elementwise, gemm, gemm_int8, gemm_phone,
    kokoro, llm, textdet, vision, whisper);

#[test]
fn specialized_kernels() {
    let source = include_str!("../../../libs/ai/vulkan/kernels/llm.splash");
    with_program("llm", source, |vm, root| {
        for &(name, constants) in variants::CASES {
            if constants.is_empty() { continue } // Already exercised by the full corpus.
            let obj = variants::specialize(vm, root, name, constants);
            kernel(vm, &format!("{name} {constants:?}"), obj, 0);
        }
    });
}

fn draw(name: &str, source: &str) {
    with_program(name, source, |vm, obj| {
        let opts = IrCompileOptions { use_vulkan: true, backend: ShaderBackend::Glsl, ..Default::default() };
        let output = compile_draw_shader_ir_with(vm, obj, &opts);
        assert!(!output.has_errors, "{name}: {}", output.error_report());
        let variants = draw_spirv(&output, vm).unwrap();
        for (xr, v) in [false, true].into_iter().zip(variants) {
            for (stage, words) in [(IrStage::Vertex, v.vertex), (IrStage::Fragment, v.fragment)] {
                eprintln!("{name} {stage:?} (xr {xr})");
                let (read, second) = spirv_roundtrip::verify_words(&words, xr, 0);
                assert_eq!(read.entries[0].stage, stage);
                if let Some(Err(e)) = shader_ir_spirv::spirv_val(&second) {
                    panic!("{name}: {e}");
                }
            }
        }
    });
}

#[test]
fn spirv_texture_calls() {
    draw("repeated", &format!("{}\nsh", textures::REPEATED));
    draw("volume", &format!("{}\nsh", textures::volume(textures::DIRECT)));
    draw("volume_chain", &format!("{}\nsh", textures::volume(textures::CHAIN)));
}

#[test]
fn instance_records() {
    draw("large", &format!("{}\nsh", instances::large()));
    draw("flat", &format!("{}\nsh", instances::flat()));
}

#[test]
fn draw_storage_buffers() {
    draw("draw_buffers", &compute::draw_buffers(2));
}
