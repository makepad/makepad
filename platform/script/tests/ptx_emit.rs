use makepad_script::shader_ir_compute::*;
use makepad_script::*;

const CORPUS: &[(&str, &str)] = {
    macro_rules! corpus {
        ($($name:literal),*) => { &[$(($name, include_str!(concat!("../../../libs/ai/vulkan/kernels/", $name)))),*] };
    }
    corpus!(
        "elementwise.splash",
        "whisper.splash",
        "kokoro.splash",
        "textdet.splash",
        "vision.splash",
        "llm.splash",
        "gemm_int8.splash"
    )
};

#[test]
fn ptx_emit_all_non_coopmat_vulkan_kernels() {
    for &(file, src) in CORPUS {
        let mut host = ScriptVmHost::new(0i32, ());
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        vm.capture_errors();
        let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{src}");
        let obj = vm
            .with_instruction_limit(50_000_000, |vm| vm.eval(ScriptMod::new("", "", file, 0, 0, &code, &[])))
            .as_object()
            .unwrap();
        let root = vm.heap_mut().new_object_ref(obj);
        assert!(vm.take_errors().is_empty(), "{file}");
        let mut count = 0;
        for field in vm.heap().map_entries_ordered(root.as_object()) {
            let name = field.key.as_id().unwrap();
            let obj = field.value.as_object().unwrap();
            for arch in [PtxArch::Sm80, PtxArch::Sm89, PtxArch::Sm120] {
                let opts = ComputeCompileOptions {
                    target: ComputeTarget::Ptx,
                    ptx_arch: arch,
                    ..Default::default()
                };
                let k = match compile_compute_kernel_with_result(&mut vm, obj, opts).view().to_kernel() {
                    Ok(k) => k,
                    Err(e) if e.contains("cooperative matrices") && file == "gemm_int8.splash" => continue,
                    Err(e) => panic!("{file}/{name} {arch:?}: {e}"),
                };
                assert!(vm.take_errors().is_empty(), "{file}/{name}");
                let KernelCode::Ptx(text) = k.code else { panic!("expected PTX") };
                assert!(text.starts_with(&format!(
                    ".version {}\n.target {}\n.address_size 64",
                    arch.ptx_version(),
                    arch.target_str()
                )));
                assert!(text.contains(".visible .entry kernel_main(") && text.contains(".reg ."));
                assert!(!text.contains("call ") && !text.contains("call.uni "), "{file}/{name}");
                assert!(k.layout.buffers.iter().all(|b| b.class == BufferBindingClass::DeviceAddress));
                assert_eq!(k.layout.param_binding, None);
                count += 1;
            }
        }
        assert!(count >= 3, "{file} compiled no kernels");
    }
}

#[test]
fn ptx_precise_no_contraction_emits_rn() {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    let src="use mod.pod.*\nuse mod.shader\n{ precise_math: true\n min_blocks_per_sm: 2\n dst: shader.buffer_rw(f32)\n main: fn(){ let a=self.dst[0]\n let b=self.dst[1]\n self.dst[0]=a*b+self.dst[2]\n self.dst[1]=a/b } }";
    let obj = vm.eval(ScriptMod::new("", "", "precise", 0, 0, src, &[])).as_object().unwrap();
    for hint in [0, 3] {
        let k = compile_compute_kernel_with(
            &mut vm,
            obj,
            ComputeCompileOptions {
                target: ComputeTarget::Ptx,
                min_blocks_per_sm: hint,
                ..Default::default()
            },
        )
        .unwrap();
        let text = k.code.as_text().unwrap();
        for op in ["mul.rn.f32", "add.rn.f32", "div.rn.f32"] {
            assert!(text.contains(op), "missing {op}");
        }
        assert!(!text.contains("_mp_precise_div"));
        let expected = if hint == 0 { 2 } else { hint };
        assert_eq!(k.layout.min_blocks_per_sm, expected);
        assert!(text.contains(&format!(".minnctapersm {expected}")));
    }
}

#[test]
fn fp4_conversion_selects_byte_registers_only_on_blackwell() {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    let src = r#"use mod.pod.*
use mod.math.*
use mod.shader
{ src: shader.buffer(u32)
  dst: shader.buffer_rw(u32)
  main: fn(){ self.dst[0] = pack_f4e2m1x2(unpack_f4e2m1x2(self.src[0])) } }"#;
    let kernel = vm.eval(ScriptMod::new("", "", "quant", 0, 0, src, &[])).as_object().unwrap();
    for arch in [PtxArch::Sm89, PtxArch::Sm120] {
        let opts = ComputeCompileOptions { target: ComputeTarget::Ptx, ptx_arch: arch, ..Default::default() };
        let compiled = compile_compute_kernel_with(&mut vm, kernel, opts).unwrap();
        let text = compiled.code.as_text().unwrap();
        assert_eq!(text.contains(".reg .b8"), arch == PtxArch::Sm120, "{arch:?}");
        if arch == PtxArch::Sm89 {
            assert!(!text.contains("e2m1x2"), "{arch:?} needs software conversion");
        } else {
            for op in ["cvt.rn.satfinite.e2m1x2.f32", "cvt.rn.f16x2.e2m1x2", "mov.b32"] {
                assert!(text.contains(op), "{arch:?} missing {op}");
            }
        }
    }
}

#[test]
fn ptx_testp_uses_notanumber_and_infinite() {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let src = r#"use mod.pod.*
use mod.math.*
use mod.shader
{
    src: shader.buffer(f32)
    dst: shader.buffer_rw(u32)
    main: fn() {
        let x = self.src[0]
        self.dst[0] = asuint(f32_to_bf16_rn(x))
        self.dst[1] = asuint(f32_to_bf16_trunc(x))
        self.dst[2] = pack_bf16x2(vec2f(x, self.src[1]))
        self.dst[3] = asuint(erf(x))
        if isnan(x) { self.dst[4] = 1 }
        if isinf(x) { self.dst[5] = 1 }
    }
}"#;
    let kernel = vm.eval(ScriptMod::new("", "", "testp", 0, 0, src, &[])).as_object().unwrap();
    let opts = ComputeCompileOptions { target: ComputeTarget::Ptx, ptx_arch: PtxArch::Sm80, ..Default::default() };
    let compiled = compile_compute_kernel_with(&mut vm, kernel, opts).unwrap();
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "{errors:?}");
    let text = compiled.code.as_text().unwrap();
    assert!(!text.contains("testp.nan."), "{text}");
    assert!(!text.contains("testp.inf."), "{text}");
    assert_eq!(text.matches("testp.notanumber.f32").count(), 6, "{text}");
    assert!(text.contains("testp.infinite.f32"), "{text}");
}

#[test]
fn ptx_unsigned_pow2_div_rem_strength_reduction() {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let compile = |vm: &mut ScriptVm, body: &str| -> String {
        let src = format!(
            "use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{{ a: shader.buffer(u32)\n b: shader.buffer(u64)\n c: shader.buffer(i32)\n d: shader.buffer(i64)\n o32: shader.buffer_rw(u32)\n o64: shader.buffer_rw(u64)\n s32: shader.buffer_rw(i32)\n s64: shader.buffer_rw(i64)\n main: fn(){{ let x = self.a[0]\n let y = self.b[0]\n let p = self.c[0]\n let q = self.d[0]\n {body} }} }}"
        );
        let obj = vm.eval(ScriptMod::new("", "", "pow2", 0, 0, &src, &[])).as_object().unwrap();
        let opts = ComputeCompileOptions { target: ComputeTarget::Ptx, ptx_arch: PtxArch::Sm120, ..Default::default() };
        let k = compile_compute_kernel_with(vm, obj, opts).unwrap();
        let errors = vm.take_errors();
        assert!(errors.is_empty(), "{errors:?}");
        k.code.as_text().unwrap().to_string()
    };
    // Unsigned power-of-two divisors, literal and converted: shifts and masks only.
    let text = compile(
        &mut vm,
        "self.o32[0] = x / 1\n self.o32[1] = x / 4\n self.o32[2] = x / 32u\n self.o32[3] = x % 4\n self.o32[4] = x % u32(32)\n self.o32[5] = x % 1\n self.o64[0] = y / 4\n self.o64[1] = y / u64(32)\n self.o64[2] = y % 4\n self.o64[3] = y % 32",
    );
    for op in ["shr.u32", "shr.u64", "and.b32", "and.b64"] {
        assert!(text.contains(op), "pow2 unsigned missing {op}\n{text}");
    }
    assert!(!text.contains("div.") && !text.contains("rem."), "pow2 unsigned kept a divide\n{text}");
    assert!(!text.contains("setp.eq.u"), "pow2 unsigned kept a zero guard\n{text}");
    // Signed operands keep the guarded divide: `/` rounds toward zero and `%` keeps the sign.
    let text = compile(&mut vm, "self.s32[0] = p / 4\n self.s32[1] = p % 4\n self.s64[0] = q / 4\n self.s64[1] = q % 4");
    for op in ["div.s32", "rem.s32", "div.s64", "rem.s64"] {
        assert!(text.contains(op), "signed missing {op}\n{text}");
    }
    // A non-power-of-two unsigned divisor keeps the guarded divide.
    let text = compile(&mut vm, "self.o32[0] = x / 3\n self.o32[1] = x % 3\n self.o64[0] = y / 3");
    for op in ["div.u32", "rem.u32", "div.u64"] {
        assert!(text.contains(op), "non-pow2 missing {op}\n{text}");
    }
}

fn sm120_ptx(vm: &mut ScriptVm, name: &str, kernel: &str) -> String {
    let src = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{{ {kernel} }}");
    let obj = vm.eval(ScriptMod::new("", "", name, 0, 0, &src, &[])).as_object().unwrap();
    let opts = ComputeCompileOptions { target: ComputeTarget::Ptx, ptx_arch: PtxArch::Sm120, ..Default::default() };
    let k = compile_compute_kernel_with(vm, obj, opts).unwrap();
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "{name}: {errors:?}");
    k.code.as_text().unwrap().to_string()
}

#[test]
fn statement_atomic_emits_red_and_value_atomic_emits_atom() {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let head = "workgroup_size: 64\n s: shader.workgroup(u32, 64)\n out: shader.buffer_rw(u32)\n";
    let text = sm120_ptx(
        &mut vm,
        "red",
        &format!("{head} main: fn(){{ let i = local_id().x\n self.s[i] = 0u\n workgroup_barrier()\n atomic_add(self.s[i & 7u], 1u)\n atomic_max(self.out[0], i)\n workgroup_barrier()\n self.out[i + 1u] = self.s[i] }}"),
    );
    assert!(text.contains("red.shared.add.u32") && text.contains("red.global.max.u32"), "no red\n{text}");
    assert!(!text.contains("atom."), "a discarded atomic kept its result\n{text}");
    let text = sm120_ptx(
        &mut vm,
        "atom",
        &format!("{head} main: fn(){{ let i = local_id().x\n self.s[i] = 0u\n workgroup_barrier()\n let old = atomic_add(self.s[i & 7u], 1u)\n self.out[i] = old }}"),
    );
    assert!(text.contains("atom.shared.add.u32"), "used result needs atom\n{text}");
    assert!(!text.lines().any(|l| l.trim_start().starts_with("red.")), "a used atomic became red\n{text}");
}

#[test]
fn uniform_subgroup_add_elides_activemask_and_partial_fallback() {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    // A warp-uniform early return (one warp per y row) keeps the warp whole.
    let text = sm120_ptx(
        &mut vm,
        "uniform",
        "workgroup_size: 32\n workgroup_size_y: 4\n x: shader.buffer(f32)\n out: shader.buffer_rw(f32)\n n: shader.uniform(u32)\n main: fn(){ let row = group_id().x * 4u + local_id().y\n if row >= self.n { return }\n let lane = local_id().x\n let s = subgroup_add(self.x[row * 32u + lane])\n if lane == 0u { self.out[row] = s } }",
    );
    assert!(text.contains("shfl.sync.bfly.b32") && text.contains("0xffffffff"), "no full-mask butterfly\n{text}");
    assert!(!text.contains("activemask.b32") && !text.contains("fns.b32"), "uniform warp kept the partial path\n{text}");
}

#[test]
fn diverged_subgroup_add_keeps_activemask_and_partial_fallback() {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    // A per-thread bound can split a warp: the reduction must see only live lanes.
    let text = sm120_ptx(
        &mut vm,
        "diverged",
        "workgroup_size: 256\n x: shader.buffer(f32)\n out: shader.buffer_rw(f32)\n n: shader.uniform(u32)\n main: fn(){ let i = global_id().x\n if i >= self.n { return }\n let s = subgroup_add(self.x[i])\n self.out[i] = s }",
    );
    assert!(text.contains("activemask.b32") && text.contains("fns.b32"), "divergent warp lost the partial path\n{text}");
}

fn compile_body(body: &str, opts: ComputeCompileOptions) -> Result<String, String> {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let source = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{{ {body} }}");
    let obj = vm.eval(ScriptMod::new("", "", "kernel", 0, 0, &source, &[]));
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "{errors:?}");
    let kernel = compile_compute_kernel_with_result(&mut vm, obj.as_object().unwrap(), opts).view().to_kernel()?;
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "{errors:?}");
    Ok(kernel.code.as_text().expect("expected text output").into())
}

fn emit_for(arch: PtxArch) -> ComputeCompileOptions {
    ComputeCompileOptions { target: ComputeTarget::Ptx, ptx_arch: arch, ..Default::default() }
}

fn assert_ptx_only(body: &str) {
    for opts in [
        ComputeCompileOptions { target: ComputeTarget::Msl, ..Default::default() },
        ComputeCompileOptions { target: ComputeTarget::Spirv, spirv_flags: 0, ..Default::default() },
        ComputeCompileOptions { target: ComputeTarget::Spirv, spirv_flags: SPIRV_EMULATE_COOPMAT, ..Default::default() },
    ] {
        let err = compile_body(body, opts).unwrap_err();
        assert!(err.contains("PTX only"), "{opts:?}: {err}");
    }
}

#[test]
fn ptx_shared_uses_32bit_addressing_and_folds_offsets() {
    for (size, symbol) in [(64, "_smem_"), (16384, "_mp_dyn_smem")] {
        let code = compile_body(&format!(r#"
            s: shader.workgroup(f32, {size})
            dst: shader.buffer_rw(f32)
            main: fn() {{
                let i = local_id().x
                self.dst[0] = self.s[i] + self.s[i + 4u] + self.s[12u]
            }}"#), emit_for(PtxArch::Sm120)).unwrap();
        assert!(code.lines().any(|l| l.contains("mov.u32 %r") && l.contains(symbol)), "{code}");
        for offset in ["+0]", "+16]", "+48]"] {
            assert!(code.lines().any(|l| l.contains("ld.shared.f32") && l.contains("[%r")
                && !l.contains("[%rd") && l.contains(offset)), "missing {offset}\n{code}");
        }
        assert!(code.contains("shl.b32") && code.contains("add.u32"), "{code}");
        assert!(!code.contains("mul.wide") && !code.contains("add.u64"), "{code}");
    }
}

#[test]
fn ptx_global_folds_u64_const_add_and_literals_not_u32() {
    let code = compile_body(r#"
        buf: shader.buffer(u32)
        bytes: shader.buffer(u8)
        dst: shader.buffer_rw(u32)
        main: fn() {
            let i = local_id().x
            let wide = u64(i)
            self.dst[0] = self.buf[2u] + self.buf[u64(1) + (wide + u64(2))]
                + self.buf[i + 3u] + u32(self.bytes[wide])
            self.dst[1] = self.buf[wide + u64(i8(255u))]
            self.dst[2] = self.buf[1073741824u]
        }"#, emit_for(PtxArch::Sm120)).unwrap();
    for off in [8, 12] {
        let suffix = format!("+{off}];");
        assert_eq!(code.lines().filter(|l| l.contains("ld.global.b32") && l.contains("[%rd") && l.ends_with(&suffix)).count(), 1, "{code}");
    }
    assert!(code.contains("add.u32") && code.contains("mul.wide.u32"), "{code}");
    assert!(code.lines().any(|l| l.contains("add.u64") && l.ends_with(", 4294967296;")), "{code}");
    assert!(!code.contains("+1020]"), "signed narrowing lost its sign\n{code}");
    assert!(!code.lines().any(|l| l.contains("mul.lo.u64") && l.ends_with(", 1;")), "{code}");
}

#[test]
fn ptx_shared_atomics_red_async_copy_use_32bit_ptrs() {
    let code = compile_body(r#"
        s: shader.workgroup(u32, 256)
        g: shader.buffer(u32)
        dst: shader.buffer_rw(u32)
        main: fn() {
            let i = local_id().x * 4u
            async_copy_16(self.s[i + 4u], self.g[4], 16u)
            async_wait_all()
            atomic_add(self.s[i + 4u], 1u)
            self.dst[i] = atomic_add(self.s[i + 4u], 1u)
        }"#, emit_for(PtxArch::Sm120)).unwrap();
    for op in ["red.shared.add.u32", "atom.shared.add.u32", "cp.async.cg.shared.global"] {
        let line = code.lines().find(|l| l.contains(op)).unwrap_or_else(|| panic!("missing {op}\n{code}"));
        let (_, ptr) = line.split_once("[%r").unwrap();
        assert!(ptr.starts_with(|c: char| c.is_ascii_digit()), "{line}");
        let regs: Vec<_> = line.split('[').skip(1).map(|p| p.split(']').next().unwrap()).collect();
        for (i, reg) in regs.iter().enumerate() {
            let add = if i == 0 { "add.u32" } else { "add.u64" };
            assert!(code.lines().any(|l| l.contains(&format!("{add} {reg},")) && l.ends_with(", 16;")), "{line}\n{code}");
        }
        if op.starts_with("cp.") { assert!(ptr.contains("], [%rd"), "{line}"); }
    }
}

#[test]
fn ptx_shared_coopmat_ldmatrix_uses_32bit_addressing() {
    let code = compile_body(r#"
        workgroup_size: 32
        A: shader.coopmat(f16, 16, 16, shader.matrix_a)
        C: shader.coopmat(f32, 16, 16, shader.matrix_accumulator)
        s: shader.workgroup(vec4u, 64)
        main: fn() {
            let a = coopmat_load(self.A, self.s[0], 2, shader.row_major)
            coopmat_store(a, self.s[32], 2, shader.row_major)
            let c = coopmat_load(self.C, self.s[0], 4, shader.row_major)
            coopmat_store(c, self.s[0], 4, shader.row_major)
        }"#, emit_for(PtxArch::Sm120)).unwrap();
    assert!(code.lines().any(|l| l.contains("ldmatrix.sync.aligned.m8n8.x4.shared.b16") && l.contains("[%r") && !l.contains("[%rd")), "{code}");
    assert!(code.contains("ld.shared.v2.f32") && code.contains("mad.lo.u32"), "{code}");
    assert!(!code.contains("or.b64") && !code.contains("mad.lo.u64"), "{code}");
}

fn swizzled_load(usage: &str, layout: &str) -> String {
    format!(r#"
        workgroup_size: 32
        M: shader.coopmat(f16, 16, 16, shader.{usage})
        src: shader.workgroup(vec4u, 64)
        dst: shader.workgroup(vec4u, 32)
        main: fn() {{
            let m = coopmat_load(self.M, self.src[10], 2, shader.{layout})
            coopmat_store(m, self.dst[0], 2, shader.row_major)
        }}"#)
}

#[test]
fn ptx_coopmat_swizzle32_row_and_col_major() {
    for (usage, layout) in [("matrix_a", "row_major_swizzle32"), ("matrix_b", "column_major_swizzle32")] {
        let code = compile_body(&swizzled_load(usage, layout), emit_for(PtxArch::Sm120)).unwrap();
        for (op, imm) in [("and.b32", ", 128;"), ("shr.u32", ", 3;")] {
            assert!(code.lines().any(|l| l.contains(op) && l.ends_with(imm)), "{code}");
        }
        assert!(code.contains("xor.b32") && code.contains("ldmatrix.sync.aligned.m8n8.x4.shared.b16"), "{code}");
        assert!(!code.contains("ld.shared.") && !code.contains("setp.ne.u32"), "{code}");
    }
}

#[test]
fn ptx_coopmat_swizzle32_hoists_256b_offsets() {
    let code = compile_body(r#"
        workgroup_size: 32
        M: shader.coopmat(f16, 16, 16, shader.matrix_a)
        buf: shader.workgroup(vec4u, 512)
        main: fn() {
            let stage8 = group_id().x & 1u
            let m = coopmat_load(self.M, self.buf[stage8 * 16u + (2u * 64u + 16u) * 2u], 2u, shader.row_major_swizzle32)
            coopmat_store(m, self.buf[0], 2u, shader.row_major)
        }"#, emit_for(PtxArch::Sm120)).unwrap();
    let (before_load, _) = code.split_once("ldmatrix.sync").expect("missing matrix load");
    let (before_xor, after_xor) = before_load.split_once("xor.b32").expect("missing swizzle");
    let stage_delta = before_xor.lines().filter_map(|line| line.trim().strip_prefix("shl.b32 "))
        .find(|args| args.ends_with(", 8;")).expect("missing stage8 << 8")
        .split(',').next().unwrap();
    let swizzled = after_xor.trim_start().split(',').next().unwrap();
    let mut adds = after_xor.lines().filter_map(|line| line.trim().strip_prefix("add.u32 "));
    for operand in [swizzled, stage_delta, "4608"] {
        assert!(adds.any(|args| args.ends_with(&format!(", {operand};"))),
            "expected root + swizzled offset, then stage delta, then 4608 bytes\n{code}");
    }
}

#[test]
fn ptx_coopmat_swizzle32_rejects_global_or_store() {
    for layout in ["row_major_swizzle32", "column_major_swizzle32"] {
        let body = swizzled_load("matrix_a", layout);
        assert_ptx_only(&body);
        let global = body.replace("shader.workgroup(vec4u, 64)", "shader.buffer(vec4u)");
        let err = compile_body(&global, emit_for(PtxArch::Sm120)).unwrap_err();
        assert!(err.contains("swizzle32 requires a workgroup"), "{err}");
        let store = body.replace("2, shader.row_major)", &format!("2, shader.{layout})"));
        let err = compile_body(&store, emit_for(PtxArch::Sm120)).unwrap_err();
        assert!(err.contains("swizzle32 on coopmat_load"), "{err}");
        let unaligned = body.replace("vec4u, 64", "u32, 256");
        let err = compile_body(&unaligned, emit_for(PtxArch::Sm120)).unwrap_err();
        assert!(err.contains("statically 16-byte aligned"), "{err}");
    }
}

#[test]
fn ptx_coopmat_f16_acc_mma_and_convert() {
    let body = r#"
        workgroup_size: 32
        A: shader.coopmat(f16, 16, 16, shader.matrix_a)
        B: shader.coopmat(f16, 16, 16, shader.matrix_b)
        H: shader.coopmat(f16, 16, 16, shader.matrix_accumulator)
        C: shader.coopmat(f32, 16, 16, shader.matrix_accumulator)
        dst: shader.buffer_rw(f32)
        main: fn() {
            let h = coopmat_convert(self.H, coopmat_fill(self.C, 0))
            let c = coopmat_mul_add(coopmat_fill(self.A, 1), coopmat_fill(self.B, 1), h)
            coopmat_store(coopmat_convert(self.C, c), self.dst[0], 16, 0)
        }"#;
    for arch in [PtxArch::Sm89, PtxArch::Sm120] {
        let code = compile_body(body, emit_for(arch)).unwrap();
        for op in ["mma.sync.aligned.m16n8k16.row.col.f16.f16.f16.f16", "cvt.rn.f16x2.f32", "cvt.f32.f16"] {
            assert!(code.contains(op), "{arch:?}: missing {op}\n{code}");
        }
    }
}

#[test]
fn ptx_coopmat_bf16_to_f16_fragment_convert() {
    for usage in ["matrix_a", "matrix_b"] {
        let body = format!(r#"
            workgroup_size: 32
            H: shader.coopmat(f16, 16, 16, shader.{usage})
            B: shader.coopmat(bf16, 16, 16, shader.{usage})
            src: shader.buffer(bf16)
            dst: shader.buffer_rw(f16)
            main: fn() {{
                let b = coopmat_load(self.B, self.src[0], 16, 0)
                coopmat_store(coopmat_convert(self.H, b), self.dst[0], 16, 0)
            }}"#);
        let code = compile_body(&body, emit_for(PtxArch::Sm120)).unwrap();
        assert!(code.contains("cvt.rn.f16x2.f32"), "{usage}\n{code}");
    }
}

#[test]
fn ptx_coopmat_f16_row_scale_emits_mul_f16x2() {
    let body = r#"
        workgroup_size: 32
        H: shader.coopmat(f16, 16, 16, shader.matrix_accumulator)
        dst: shader.buffer_rw(f16)
        main: fn() {
            let h = coopmat_fill(self.H, 1)
            let pair = vec2f(0.5, 0.25)
            let scaled = coopmat_row_scale(h, pair)
            coopmat_store(scaled, self.dst[0], 16, 0)
        }"#;
    let code = compile_body(body, emit_for(PtxArch::Sm120)).unwrap();
    assert!(code.contains("cvt.rn.f16x2.f32") && code.contains("mul.f16x2"), "{code}");
    assert!(!code.contains("mul.f32") && !code.contains(".local"), "{code}");
    assert_ptx_only(body);
    for reduce in ["coopmat_row_sum(h)", "coopmat_row_max(h, pair)"] {
        let invalid = body.replace("coopmat_row_scale(h, pair)", reduce);
        let err = compile_body(&invalid, emit_for(PtxArch::Sm120)).unwrap_err();
        assert!(err.contains("row operations require an f32 accumulator"), "{err}");
    }
}

#[test]
fn diverged_short_circuit_rhs_keeps_activemask() {
    let code = compile_body(r#"
        workgroup_size: 32
        x: shader.buffer(f32)
        dst: shader.buffer_rw(u32)
        main: fn() {
            if (local_id().x < 16u) && subgroup_any(self.x[local_id().x] > 0.0) {
                self.dst[local_id().x] = 1u
            }
        }"#, emit_for(PtxArch::Sm120)).unwrap();
    assert!(code.contains("activemask.b32") && code.contains("vote.sync.any.pred"), "{code}");
}
