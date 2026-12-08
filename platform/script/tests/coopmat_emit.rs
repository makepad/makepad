#[path = "coopmat_metal.rs"]
pub mod suite;
#[cfg(target_os = "macos")]
#[path = "support/native_shader.rs"]
mod native_shader;

use makepad_script::makepad_shader::{shader_ir_spirv::spirv_val_env, spirv::*};
use makepad_script::shader_ir_compute::*;
use makepad_script::*;

const COOPERATIVE: &str = include_str!("../../../libs/ai/vulkan/kernels/cooperative_test.splash");
const GEMM: &str = include_str!("../../../libs/ai/vulkan/kernels/gemm.splash");
const GEMM_INT8: &str = include_str!("../../../libs/ai/vulkan/kernels/gemm_int8.splash");
const ARCHES: [PtxArch; 3] = [PtxArch::Sm80, PtxArch::Sm89, PtxArch::Sm120];

fn with_kernel<T>(source: &str, action: impl FnOnce(&mut ScriptVm, ScriptObject) -> T) -> T {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let source = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{source}");
    let root = vm.with_instruction_limit(50_000_000, |vm| vm.eval(ScriptMod::new("", "", "coopmat", 0, 0, &source, &[])));
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "Splash source: {errors:?}");
    let root = vm.heap_mut().new_object_ref(root.as_object().unwrap());
    action(&mut vm, root.as_object())
}

fn compile_object(vm: &mut ScriptVm, kernel: ScriptObject, opts: ComputeCompileOptions) -> Result<CompiledKernel, String> {
    let result = compile_compute_kernel_with_result(vm, kernel, opts).view().to_kernel();
    let errors = vm.take_errors();
    if errors.is_empty() { result } else { Err(format!("{errors:?}")) }
}

fn compile(source: &str, opts: ComputeCompileOptions) -> Result<CompiledKernel, String> {
    with_kernel(source, |vm, obj| compile_object(vm, obj, opts))
}

fn corpus(source: &str, mut check: impl FnMut(&mut ScriptVm, &str, ScriptObject)) {
    with_kernel(source, |vm, root| {
        for field in vm.heap().map_entries_ordered(root) {
            let name = field.key.as_id().unwrap().to_string();
            if !name.starts_with("reject_") {
                check(vm, &name, field.value.as_object().unwrap());
            }
        }
    })
}

fn ptx(arch: PtxArch) -> ComputeCompileOptions {
    ComputeCompileOptions { target: ComputeTarget::Ptx, ptx_arch: arch, ..Default::default() }
}

fn corpus_contract(opts: ComputeCompileOptions) {
    let mut count = 0;
    corpus(COOPERATIVE, |vm, name, obj| {
        count += 1;
        let conversions = name == "component_conversions";
        let native = opts.target == ComputeTarget::Spirv && opts.spirv_flags == 0;
        if conversions {
            let bare = compile_object(vm, obj, opts);
            if native {
                validate(&bare.unwrap(), opts.spirv_flags, name);
            } else {
                assert!(bare.unwrap_err().contains("multiple of 32"), "{name} {opts:?}");
            }
        }
        let obj = if conversions {
            let specialized = vm.heap_mut().new_with_proto(obj.into());
            vm.heap_mut().set_value(specialized, LiveId::from_str("workgroup_size").into(), 32u32.into(), NoTrap);
            specialized
        } else { obj };
        let result = compile_object(vm, obj, opts);
        let expected_error = match (opts.target, name) {
            (ComputeTarget::Ptx, "float32_matrices") => Some("tf32"),
            (ComputeTarget::Msl, "integer_matrices" | "signed_matrices" | "unsigned_matrices" | "component_conversions") => Some("f16, bf16, and f32"),
            _ => None,
        };
        if let Some(expected) = expected_error {
            let error = result.unwrap_err();
            assert!(error.contains(expected), "{name} {opts:?}: {error}");
        } else {
            let k = result.unwrap_or_else(|e| panic!("{name} {opts:?}: {e}"));
            if opts.target == ComputeTarget::Spirv { validate(&k, opts.spirv_flags, name); }
            else { assert!(!k.code.as_text().unwrap().is_empty(), "{name}"); }
        }
    });
    assert_eq!(count, 6);
}

fn instructions(words: &[u32]) -> impl Iterator<Item = (u32, &[u32])> {
    let mut rest = &words[5..];
    std::iter::from_fn(move || {
        let header = *rest.first()?;
        let (instr, next) = rest.split_at((header >> 16) as usize);
        rest = next;
        Some((header & 0xffff, &instr[1..]))
    })
}

fn validate(k: &CompiledKernel, flags: u32, name: &str) {
    let words = k.code.as_spirv().unwrap();
    let fallback = flags & SPIRV_EMULATE_COOPMAT != 0;
    let env = if fallback { "vulkan1.2" } else { "vulkan1.3" };
    spirv_val_env(words, env).unwrap_or_else(|e| panic!("{name} {env}: {e}"));
    for cap in [CAP_COOPERATIVE_MATRIX_KHR, CAP_VULKAN_MEMORY_MODEL] {
        assert_eq!(instructions(words).any(|(op, args)| op == OP_CAPABILITY && args == [cap]), !fallback, "{name} {env} capability {cap}");
    }
    let (_, args) = instructions(words).find(|(op, _)| *op == OP_MEMORY_MODEL).unwrap();
    assert_eq!(args[1], if fallback { 1 } else { 3 }, "{name} memory model");
}

#[test]
fn coopmat_ptx_emit_inspect() {
    for arch in ARCHES {
        let opts = ptx(arch);
        corpus_contract(opts);
        for source in [GEMM, GEMM_INT8] {
            corpus(source, |vm, name, obj| {
                let k = compile_object(vm, obj, opts).unwrap_or_else(|e| panic!("{name} {arch:?}: {e}"));
                let text = k.code.as_text().unwrap();
                if name.contains("_coop_") {
                    assert!(text.contains("mma.sync.aligned"), "{name} {arch:?}");
                }
                if matches!(name, "gemm_coop_8x8x16" | "gemm_coop_16x8x8") {
                    assert!(text.contains("ldmatrix.sync.aligned.m8n8.x2.shared.b16"), "{name} A tile");
                    assert!(!text.contains("ldmatrix.sync.aligned.m8n8.x4"), "{name} reads past its tile");
                }
                if name == "gemm_coop_16x8x8" {
                    assert!(text.contains("mma.sync.aligned.m16n8k8.row.col.f32.f16.f16.f32"));
                }
            });
        }
    }
    for scalar in ["f16", "bf16"] {
        let k = compile(&suite::gemm_source(scalar, false), ptx(PtxArch::Sm80)).unwrap();
        let text = k.code.as_text().unwrap();
        for op in ["ldmatrix.sync.aligned.m8n8.x4.shared.b16", "ldmatrix.sync.aligned.m8n8.x4.trans.shared.b16"] {
            assert!(text.contains(op), "{scalar} missing {op}");
        }
        assert!(text.contains(&format!("mma.sync.aligned.m16n8k16.row.col.f32.{scalar}.{scalar}.f32")));
    }
    let columns = suite::gemm_source("f16", true);
    let alias = columns.replace("shader.column_major", "shader.col_major");
    let opts = ptx(PtxArch::Sm80);
    assert_eq!(compile(&columns, opts).unwrap().code.as_text(), compile(&alias, opts).unwrap().code.as_text());
    for (scalar, acc, operand, dst) in [("i8","i32","s8","s32"), ("u8","u32","u8","s32"), ("f8e4m3","f32","e4m3","f32"), ("f8e5m2","f32","e5m2","f32")] {
        let source = suite::byte_gemm_source(scalar, acc);
        let k = compile(&source, ptx(PtxArch::Sm89)).unwrap();
        assert!(k.code.as_text().unwrap().contains(&format!("mma.sync.aligned.m16n8k32.row.col.{dst}.{operand}.{operand}.{dst}")));
        if acc == "f32" { assert!(compile(&source, ptx(PtxArch::Sm80)).unwrap_err().contains("Sm89")); }
    }
    for (fmt, kind, vec) in [("ue8m0", "mxf4", "2X"), ("ue4m3", "mxf4nvf4", "4X")] {
        let source = suite::fp4_source(&format!("shader.scale_{fmt}"));
        let k = compile(&source, ptx(PtxArch::Sm120)).unwrap();
        let op = format!("mma.sync.aligned.kind::{kind}.block_scale.scale_vec::{vec}.m16n8k64.row.col.f32.e2m1.e2m1.f32.{fmt}");
        assert_eq!(k.code.as_text().unwrap().matches(&op).count(), 2, "{fmt} must cover both halves of N=16");
        assert!(compile(&source, ptx(PtxArch::Sm89)).unwrap_err().contains("Sm100"));
    }
    let k = compile(suite::FA2, ptx(PtxArch::Sm80)).unwrap();
    let text = k.code.as_text().unwrap();
    let mut mma = text.match_indices("mma.sync.aligned");
    let (begin, _) = mma.nth(1).expect("QK right tile");
    let (end, _) = mma.next().expect("PV left tile");
    let between = &text[begin..end];
    assert!(between.contains("shfl.sync.bfly.b32") && between.contains("cvt.rn.f16x2.f32"));
    assert!(!between.contains("st.shared") && !between.contains("ld.shared"));
}

#[test]
fn coopmat_spirv_val_native_and_fallback() {
    for flags in [0, SPIRV_EMULATE_COOPMAT] {
        let opts = ComputeCompileOptions { spirv_flags: flags, ..Default::default() };
        corpus_contract(opts);
        for (name, source) in [("f16", suite::gemm_source("f16", false)), ("bf16", suite::gemm_source("bf16", true)),
            ("i8", suite::byte_gemm_source("i8", "i32")), ("epilogue", suite::EPILOGUE.into()), ("FA2", suite::FA2.into())] {
            let k = compile(&source, opts).unwrap_or_else(|e| panic!("{name} flags={flags}: {e}"));
            validate(&k, flags, name);
        }
    }
}

#[test]
fn coopmat_msl_emit_inspect() {
    let opts = ComputeCompileOptions { target: ComputeTarget::Msl, ..Default::default() };
    corpus_contract(opts);
    for (scalar, name) in [("f16", "half"), ("bf16", "bfloat")] {
        let k = compile(&suite::gemm_source(scalar, true), opts).unwrap();
        let text = k.code.as_text().unwrap();
        assert!(text.contains(&format!("simdgroup_matrix<{name}, 8, 8>")));
        for op in ["simdgroup_matrix<float, 8, 8>", "simdgroup_load", "simdgroup_multiply_accumulate", "simdgroup_store"] {
            assert!(text.contains(op), "{scalar}: {op}");
        }
    }
    for source in [suite::EPILOGUE, suite::FA2] {
        let k = compile(source, opts).unwrap();
        assert_eq!(k.layout.shared_bytes, 16 * 16 * 4);
    }
    assert!(compile(&suite::fp4_source("shader.scale_ue8m0"), opts).unwrap_err().contains("f16, bf16, and f32"));
    #[cfg(target_os = "macos")]
    {
        let k = metal_counter();
        native_shader::metal(k.code.as_text().unwrap(), k.layout.precise_math).unwrap();
    }
}

fn metal_counter() -> CompiledKernel {
    let field = r#"let Counter = struct{padding: u32, count: u32}
    { buf: shader.buffer_rw(Counter)
      main: fn() { atomic_add(self.buf[global_id().x].count, u32(1)) } }"#;
    let k = compile(field, ComputeCompileOptions { target: ComputeTarget::Msl, ..Default::default() }).unwrap();
    let msl = k.code.as_text().unwrap();
    assert_eq!(k.layout.buffers[0].stride, 8);
    assert!(msl.lines().any(|line| line.contains("atomic_fetch_add_explicit") && line.contains("+ 4u")));
    k
}

#[test]
fn slice2_fixforward_emit_regression() {
    let math = r#"{
        wide: shader.buffer_rw(u64)
        bytes: shader.buffer_rw(u8)
        signed: shader.buffer_rw(i8)
        bf: shader.buffer_rw(bf16)
        main: fn() {
            self.wide[1] = abs(self.wide[0])
            self.wide[2] = sign(self.wide[0])
            self.bytes[1] = abs(self.bytes[0])
            self.signed[2] = min(self.signed[0], self.signed[1])
            self.bf[3] = fma(self.bf[0], self.bf[1], self.bf[2])
        }
    }"#;
    let k = compile(math, ptx(PtxArch::Sm80)).unwrap();
    let text = k.code.as_text().unwrap();
    assert!(text.contains("min.s32") && text.contains("fma.rn.f32"));
    for op in ["abs.u64", "abs.u8", "min.s8", "fma.rn.bf16", "setp.lt.u64"] {
        assert!(!text.contains(op), "Sm80: {op}");
    }
    let atomics = r#"{
        workgroup_size: 32
        dst: shader.buffer_rw(f32)
        tmp: shader.workgroup(f32, 1)
        main: fn() {
            atomic_add(self.tmp[0], 1.0)
            subgroup_barrier()
            atomic_add(self.dst[0], self.tmp[0])
        }
    }"#;
    let flags = SPIRV_EMULATE_F32_ATOMIC_BUFFER | SPIRV_EMULATE_F32_ATOMIC_SHARED;
    let k = compile(atomics, ComputeCompileOptions { spirv_flags: flags, ..Default::default() }).unwrap();
    let words = k.code.as_spirv().unwrap();
    spirv_val_env(words, "vulkan1.2").unwrap();
    assert!(!instructions(words).any(|(op, a)| op == OP_CAPABILITY && a == [CAP_ATOMIC_FLOAT32_ADD_EXT]));
    assert_eq!(instructions(words).filter(|(op, _)| *op == OP_ATOMIC_COMPARE_EXCHANGE).count(), 2);
    let (_, barrier) = instructions(words).find(|(op, _)| *op == OP_CONTROL_BARRIER).unwrap();
    assert!(instructions(words).any(|(op, a)| op == OP_CONSTANT && a[1] == barrier[2] && a[2] == 0x108));
    metal_counter();
}

#[test]
fn coopmat_rejects_24x16_tile() {
    // No lane operations: native SPIR-V must reject this shape on its own.
    let source = r#"{
        workgroup_size: 32
        C: shader.coopmat(f32, 24, 16, shader.matrix_accumulator)
        dst: shader.buffer_rw(f32)
        main: fn() { coopmat_store(coopmat_fill(self.C, 0), self.dst[0], 16, 0) }
    }"#;
    for target in [ComputeTarget::Ptx, ComputeTarget::Msl, ComputeTarget::Spirv] {
        let error = compile(source, ComputeCompileOptions { target, ..Default::default() }).unwrap_err();
        assert!(error.contains("multiple of 16 rows"), "{target:?}: {error}");
    }
}

#[test]
fn coopmat_ptx_rejects_i8_to_f16_convert() {
    let source = r#"{
        workgroup_size: 32
        I: shader.coopmat(shader.i8, 16, 32, shader.matrix_a)
        H: shader.coopmat(f16, 16, 32, shader.matrix_a)
        dst: shader.buffer_rw(f16)
        main: fn() {
            let i = coopmat_fill(self.I, 0)
            coopmat_store(coopmat_convert(self.H, i), self.dst[0], 32, 0)
        }
    }"#;
    let error = compile(source, ptx(PtxArch::Sm80)).unwrap_err();
    assert!(error.contains("PTX coopmat_convert between 8-bit and 16/32-bit"), "{error}");
}

fn shared_load_ptx(stride: &str) -> String {
    // Four u32 backing elements align a packed i8 tile to 16 bytes.
    let source = format!(r#"{{
        workgroup_size: 32
        A: shader.coopmat(shader.i8, 16, 32, shader.matrix_a)
        src: shader.workgroup(u32, 256)
        dst: shader.workgroup(u32, 256)
        stride: shader.uniform(u32)
        main: fn() {{
            let a = coopmat_load(self.A, self.src[group_id().x * 4], {stride}, 0)
            coopmat_store(a, self.dst[0], 8, 0)
        }}
    }}"#);
    compile(&source, ptx(PtxArch::Sm80)).unwrap().code.as_text().unwrap().to_owned()
}

#[test]
fn coopmat_ptx_static_aligned_shared_elides_fallback() {
    let code = shared_load_ptx("8");
    assert!(code.contains("ldmatrix.sync.aligned"));
    assert!(!code.lines().any(|line| line.trim_start().starts_with('@') && line.contains("bra ")), "{code}");
    assert!(!code.contains("setp.ne.u32") && !code.contains("setp.ne.u64") && !code.contains("ld.shared.u8"), "{code}");
}

#[test]
fn coopmat_ptx_dynamic_stride_keeps_fallback() {
    let code = shared_load_ptx("self.stride");
    assert!(code.contains("ldmatrix.sync.aligned"));
    assert!(code.contains("or.b32") && code.contains("and.b32") && code.contains("setp.ne.u32") && code.contains("bra $L_"), "{code}");
}

#[test]
fn llm_splash_compiles_all_three_targets() {
    const LLM: &str = include_str!("../../../libs/ai/vulkan/kernels/llm.splash");
    const WG: &str = "workgroup_size";
    // Every kernel the hosts dispatch, with the pipeline constants they specialize.
    const CASES: &[(&str, &[(&str, u32)])] = &[
        ("norm", &[]), ("layer_norm", &[]), ("rms_norm_mul_4d", &[]), ("softmax_mask", &[]), ("rope_multi", &[]),
        ("unary", &[]), ("unary_mul_strided", &[]), ("glu", &[]), ("binary_4d", &[]), ("ssm_conv", &[]),
        ("gated_delta_net", &[]), ("gated_delta_net_checkpoints", &[]), ("gated_delta_net_v4", &[]),
        ("gated_delta_net_v4_checkpoints", &[]), ("gdn_legacy", &[]),
        ("norm_v4", &[]), ("norm_v4", &[(WG, 32), ("simd32", 1)]), ("norm_v4", &[(WG, 256), ("simd32", 1), ("l2_const", 1)]),
        ("norm_v4", &[(WG, 1024), ("simd32", 1)]),
        ("layer_norm_v4", &[]), ("layer_norm_v4", &[(WG, 32), ("simd32", 1)]), ("layer_norm_v4", &[(WG, 1024), ("simd32", 1)]),
        ("rms_norm_mul_4d_v4", &[]), ("rms_norm_mul_4d_v4", &[(WG, 1024), ("simd32", 1), ("has_add_const", 1)]),
        ("rms_norm_mul_4d_v4", &[(WG, 32), ("simd32", 1), ("has_add_const", 1), ("mul_row_bc", 1), ("add_row_bc", 1)]),
        ("softmax_mask_v4", &[]), ("softmax_mask_v4", &[(WG, 32), ("simd32", 1)]),
        ("softmax_mask_v4", &[(WG, 256), ("simd32", 1), ("has_mask_const", 0)]),
        ("glu_v4", &[("op", 0)]), ("glu_v4", &[("op", 1)]), ("glu_v4", &[("op", 2)]), ("glu_v4", &[("op", 4)]),
        ("glu_v4", &[("op", 5)]), ("unary_v4", &[("op", 10)]), ("unary_v4", &[("op", 16)]), ("unary_v4", &[("op", 15)]),
        ("binary_v4", &[("op", 0)]), ("binary_v4", &[("op", 1)]), ("binary_v4", &[("op", 2)]),
        ("binary_v4", &[("op", 3), (WG, 32), ("b_col_bc", 1)]),
        ("ssm_conv_batched", &[("silu", 0)]), ("ssm_conv_batched", &[("silu", 1)]), ("ssm_conv_batched", &[("conv4", 0)]),
        ("gated_delta_net", &[("simd32", 1)]), ("gated_delta_net_v4", &[("simd32", 1), ("gate_mode", 1)]),
        ("gated_delta_net_v4_checkpoints", &[("simd32", 1), ("gate_mode", 2)]),
        ("gated_delta_net_v4_vecg", &[("simd32", 1)]), ("gated_delta_net_v4_vecg_checkpoints", &[("simd32", 1)]),
        ("gated_delta_net_v4_vecg", &[]),
    ];
    with_kernel(LLM, |vm, root| {
        for &(name, consts) in CASES {
            let base = vm.heap().value(root, LiveId::from_str(name).into(), NoTrap).as_object()
                .unwrap_or_else(|| panic!("no kernel {name}"));
            let obj = if consts.is_empty() { base } else {
                let obj = vm.heap_mut().new_with_proto(base.into());
                for &(field, value) in consts {
                    vm.heap_mut().set_value(obj, LiveId::from_str(field).into(), (value as f64).into(), NoTrap);
                }
                obj
            };
            for options in [ptx(PtxArch::Sm80), ptx(PtxArch::Sm100),
                ComputeCompileOptions { target: ComputeTarget::Msl, ..Default::default() },
                ComputeCompileOptions { target: ComputeTarget::Spirv, ..Default::default() }] {
                let k = compile_object(vm, obj, options).unwrap_or_else(|e| panic!("{name} {consts:?} {:?}: {e}", options.target));
                if name.starts_with("layer_norm") {
                    assert!(k.layout.precise_math, "{name} {:?} lost compensated LayerNorm arithmetic", options.target);
                    assert_eq!(k.layout.shared_bytes, 384, "{name} {consts:?} {:?}", options.target);
                }
                if options.target == ComputeTarget::Ptx {
                    let ptx = k.code.as_text().unwrap();
                    if name == "ssm_conv_batched" || (name == "norm_v4" && consts.contains(&(WG, 1024))) {
                        assert!(ptx.contains("bar.sync 0"), "{name} {consts:?}: workgroup_barrier");
                    }
                    if name == "glu_v4" && consts == [("op", 2)] {
                        assert!(!ptx.contains("tanh.approx.f32") && !ptx.contains("0f3eb33333"), "SwiGLU keeps dead arms:\n{ptx}");
                    }
                }
                if options.target == ComputeTarget::Spirv {
                    #[cfg(target_os = "linux")]
                    spirv_val_env(k.code.as_spirv().unwrap(), "vulkan1.2").unwrap_or_else(|e| panic!("{name} {consts:?}: {e}"));
                    if name.starts_with("gated_delta_net") { assert!(k.layout.push_size <= 128, "{name}: {}", k.layout.push_size); }
                    if name == "gdn_legacy" { assert!(k.layout.push_size <= 120); }
                }
                if options.target == ComputeTarget::Msl {
                    let source = k.code.as_text().unwrap();
                    if name == "glu_v4" && consts == [("op", 2)] {
                        assert!(!source.contains("_mp_erf") && !source.contains("tanh"), "SwiGLU keeps dead arms:\n{source}");
                    }
                    #[cfg(target_os = "macos")]
                    native_shader::metal(source, k.layout.precise_math).unwrap_or_else(|e| panic!("{name} {consts:?}: {e}\n{source}"));
                }
            }
        }
    });
}
