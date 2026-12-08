//! Splash source to shader IR for the tests, through `makepad_script`'s own lowering (the same
//! steps `compile_compute_kernel_with` takes), plus the PTX oracle of the existing backend.
#![allow(dead_code)]

pub mod cuda_ffi;

use makepad_os_nv_sass::{compile_ir, CompileOptions, CompiledSass};
use makepad_script::makepad_shader::shader_ir::{FuncId, IrModule};
use makepad_script::shader::{ShaderMode, ShaderType};
use makepad_script::shader_ir_compute::{build_compute_entry, compile_compute_ir, compute_target_layout, ComputeLayout, ComputeTarget, KernelCode};
use makepad_script::shader_lower::IrFnCompiler;
use makepad_script::shader_output::ShaderOutput;
use makepad_script::*;

/// One kernel of a Splash document, lowered to IR (its `main`, before the entry wrapper).
#[derive(Clone)]
pub struct SplashKernel {
    pub name: String,
    pub ir: IrModule,
    pub main: FuncId,
}

/// The kernels sources the tests take from the repository, unmodified.
pub const ELEMENTWISE: &str = include_str!("../../../../../libs/ai/vulkan/kernels/elementwise.splash");
pub const ATTENTION_D64: &str = include_str!("../../../../../libs/ai/vulkan/kernels/attention_d64.splash");
pub const GEMM: &str = include_str!("../../../../../libs/ai/vulkan/kernels/gemm.splash");
pub const LLM: &str = include_str!("../../../../../libs/ai/vulkan/kernels/llm.splash");

/// Evaluates a Splash document (an object of kernels) and lowers the named kernels to IR.
/// `constants` override compile-time fields (`workgroup_size` ...) of every named kernel.
pub fn compile_splash(src: &str, names: &[&str]) -> Result<Vec<SplashKernel>, String> {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{src}");
    let value = vm.with_instruction_limit(50_000_000, |vm| vm.eval(ScriptMod::new("", "", "test.splash", 0, 0, &code, &[])));
    let errors = vm.take_errors();
    if !errors.is_empty() {
        return Err(format!("splash: {errors:?}"));
    }
    let doc = value.as_object().ok_or("the document must evaluate to an object of kernels")?;
    let mut out = Vec::new();
    for &name in names {
        let kernel = vm.bx.heap.value(doc, LiveId::from_str(name).into(), NoTrap).as_object().ok_or_else(|| format!("no kernel `{name}`"))?;
        out.push(lower_kernel(&mut vm, kernel, name)?);
    }
    let errors = vm.take_errors();
    if !errors.is_empty() {
        return Err(format!("splash: {errors:?}"));
    }
    Ok(out)
}

fn size_field(vm: &ScriptVm, kernel: ScriptObject, name: LiveId) -> Result<u32, String> {
    let v = vm.bx.heap.value(kernel, name.into(), NoTrap);
    if v.is_nil() || v.is_err() {
        return Ok(1);
    }
    v.as_number().filter(|n| *n >= 1.0 && n.fract() == 0.0 && *n <= 1024.0).map(|n| n as u32).ok_or_else(|| format!("bad {name}"))
}

fn lower_kernel(vm: &mut ScriptVm, kernel: ScriptObject, name: &str) -> Result<SplashKernel, String> {
    let workgroup = [
        size_field(vm, kernel, id!(workgroup_size))?,
        size_field(vm, kernel, id!(workgroup_size_y))?,
        size_field(vm, kernel, id!(workgroup_size_z))?,
    ];
    let mut output = ShaderOutput::default();
    output.compiled.use_vulkan = true;
    output.mode = ShaderMode::Compute;
    let main = vm.bx.heap.object_method(kernel, id!(main).into(), vm.thread().trap.pass()).as_object().ok_or("a kernel needs a `main: fn() { ... }`")?;
    let (_, main) = IrFnCompiler::compile_shader_def(vm, &mut output, NoTrap, id!(main), main, ShaderType::IoSelf(kernel), vec![]);
    if output.compiled.has_errors {
        return Err(output.compiled.errors.join("\n"));
    }
    let main = main.ok_or("the kernel's main fn did not compile")?;
    output.compiled.ir.refresh_struct_names(&vm.bx.heap);
    let mut ir = output.compiled.ir.clone();
    ir.workgroup = workgroup;
    ir.precise = vm.bx.heap.value(kernel, id!(precise_math).into(), NoTrap).as_bool().unwrap_or(false);
    Ok(SplashKernel { name: name.to_string(), ir, main })
}

impl SplashKernel {
    /// The entry wrapper and the common parameter layout (the PTX one: device addresses in the
    /// parameter block, no binding).
    pub fn sass_inputs(&self) -> Result<(IrModule, FuncId, ComputeLayout), String> {
        let mut ir = self.ir.clone();
        let entry = build_compute_entry(&mut ir, self.main);
        // the same pruning `compile_compute_ir` applies before every target
        makepad_script::makepad_shader::shader_ir_compute::prune_const_ifs(&mut ir, entry);
        let layout = compute_target_layout(&ir, ComputeTarget::Ptx)?;
        Ok((ir, entry, layout))
    }

    pub fn sass(&self, opts: CompileOptions) -> Result<CompiledSass, String> {
        let (ir, entry, layout) = self.sass_inputs()?;
        compile_ir(&ir, entry, &layout, opts).map_err(|e| format!("{}: {e}", self.name))
    }

    /// The oracle: the existing PTX backend's text and layout for the same kernel.
    pub fn ptx(&self) -> Result<(String, ComputeLayout), String> {
        let mut ir = self.ir.clone();
        let compiled = compile_compute_ir(&mut ir, self.main, ComputeTarget::Ptx)?;
        match compiled.code {
            KernelCode::Ptx(text) => Ok((text, compiled.layout)),
            _ => Err("not PTX".into()),
        }
    }
}

/// Packs a parameter block by slot name: buffer addresses and 32-bit params.
pub fn pack_params(layout: &ComputeLayout, values: &[(&str, u64)]) -> Vec<u8> {
    let mut out = vec![0u8; layout.push_size as usize];
    for (name, v) in values {
        let slot = layout.slot(LiveId::from_str(name)).unwrap_or_else(|| panic!("no slot {name}"));
        let at = slot.offset as usize;
        match slot.size {
            8 => out[at..at + 8].copy_from_slice(&v.to_le_bytes()),
            4 => out[at..at + 4].copy_from_slice(&(*v as u32).to_le_bytes()),
            n => panic!("slot {name} has {n} bytes"),
        }
    }
    out
}

/// The test's own kernels (the plan's `vec_add`, `fma_axpy`, `branch_loop`, `silu_act`,
/// `multi_width_mem`); the others come from the repository's kernel files unmodified.
pub const TEST_KERNELS: &str = r#"{
    vec_add: {
        workgroup_size: 256
        a: shader.buffer(f32)
        b: shader.buffer(f32)
        c: shader.buffer_rw(f32)
        n: shader.uniform(u32)
        main: fn() {
            let i = global_id().x
            if i < self.n { self.c[i] = self.a[i] + self.b[i] }
        }
    }
    fma_axpy: {
        workgroup_size: 128
        x: shader.buffer(f32)
        y: shader.buffer_rw(f32)
        n: shader.uniform(u32)
        alpha: shader.uniform(f32)
        main: fn() {
            let i = global_id().x
            if i < self.n { self.y[i] = fma(self.alpha, self.x[i], self.y[i]) }
        }
    }
    branch_loop: {
        workgroup_size: 64
        src: shader.buffer(u32)
        dst: shader.buffer_rw(f32)
        n: shader.uniform(u32)
        main: fn() {
            let i = global_id().x
            if i >= self.n { return }
            let v = self.src[i]
            var acc = 0.0
            if (v & u32(1)) == u32(1) {
                for j in 0..(v % u32(7)) {
                    if j == u32(3) { continue }
                    acc += float(j * (v / u32(3)))
                }
            } else {
                var k = v
                while k > u32(0) {
                    if k % u32(5) == u32(0) { break }
                    if (k & u32(2)) == u32(2) {
                        acc = acc * 0.5 + float(k >> u32(1))
                    } else {
                        acc = acc - float(k << u32(2))
                    }
                    k = k / u32(3)
                }
            }
            let s = i32(v) - 1000
            acc += float(s / 7 + s % 7) + float(max(s, -3) * min(s, 9))
            self.dst[i] = acc
        }
    }
    silu: {
        workgroup_size: 256
        x: shader.buffer(f32)
        y: shader.buffer_rw(f32)
        n: shader.uniform(u32)
        main: fn() {
            let i = global_id().x
            if i < self.n {
                let v = self.x[i]
                self.y[i] = v / (1.0 + exp(-v))
            }
        }
    }
    multi_width: {
        workgroup_size: 64
        bytes: shader.buffer(u8)
        sbytes: shader.buffer(i8)
        words: shader.buffer(u32)
        v4: shader.buffer(vec4f)
        out4: shader.buffer_rw(vec4f)
        outb: shader.buffer_rw(u8)
        outi: shader.buffer_rw(i32)
        n: shader.uniform(u32)
        main: fn() {
            let i = global_id().x
            if i < self.n {
                let a = self.v4[i]
                let fb = float(self.bytes[i])
                let fs = float(self.sbytes[i])
                let w = self.words[i]
                self.out4[i] = vec4f(floor(a.x * fb), min(a.y, fs), max(a.z, float(w & u32(255))), a.w * 0.25)
                self.outb[i] = self.bytes[i] + u8(w & u32(15))
                self.outi[i] = i32(a.x * 3.0) + i32(fs) + i32(u32(a.y * 7.0))
            }
        }
    }
}"#;

/// Every Splash kernel the gates run, by name: the test's own and the repository's.
pub fn all_kernels() -> Result<Vec<SplashKernel>, String> {
    let mut out = compile_splash(TEST_KERNELS, &["vec_add", "fma_axpy", "branch_loop", "silu", "multi_width"])?;
    out.extend(compile_splash(ELEMENTWISE, &["scale", "add_row_bias", "row_sum"])?);
    out.extend(compile_splash(LLM, &["norm"])?);
    Ok(out)
}

pub fn s3c_kernels() -> Result<Vec<SplashKernel>, String> {
    let mut kernels = compile_splash(LLM, &["norm_v4", "softmax_mask_v4", "glu_v4", "rope_multi", "gemv_q80"])?;
    kernels.extend(compile_splash(GEMM, &["gemm_shared", "gemm_coop_16x16x16"])?);
    kernels.extend(compile_splash(BF16_KERNELS, &["bf16_matvec", "bf16_gemm_coop_16x16x16"])?);
    Ok(kernels)
}

pub fn kernel<'a>(all: &'a [SplashKernel], name: &str) -> &'a SplashKernel {
    all.iter().find(|k| k.name == name).unwrap_or_else(|| panic!("no kernel {name}"))
}

/// The canary (Gate 1): a hand-built machine IR storing `value` at the first parameter's
/// address; one buffer slot of 8 bytes, one thread.
pub fn canary(value: u32, sched_mode: makepad_os_nv_sass::SchedMode) -> Result<CompiledSass, String> {
    use makepad_os_nv_sass::isa::{MemWidth, Opc, Src};
    use makepad_os_nv_sass::mir::{MNode, MirFunc, VRef};
    use makepad_os_nv_sass::{isa_for, Inst, SassArch};
    let isa = isa_for(SassArch::Sm120)?;
    let mut m = MirFunc::default();
    let addr = VRef { v: m.vreg(2), c: 0 };
    let val = VRef { v: m.vreg(1), c: 0 };
    let desc = Inst::new(Opc::LdcuDesc { offset: isa.mem_desc_cbank_offset() });
    let mut ldc = Inst::new(Opc::Ldc { offset: isa.param_cbank_offset(), wide: true });
    ldc.d = Some(addr);
    let mut mov = Inst::new(Opc::Mov);
    mov.d = Some(val);
    mov.b = Src::Imm(value);
    let mut stg = Inst::new(Opc::Stg { width: MemWidth::B32, offset: 0 });
    stg.a = Some(addr);
    stg.b = Src::Reg(val);
    m.body = [desc, ldc, mov, stg].into_iter().map(MNode::Inst).collect();
    let layout = ComputeLayout { push_size: 8, workgroup: [1, 1, 1], ..Default::default() };
    makepad_os_nv_sass::compile_mir(m, &layout, CompileOptions { sched_mode, ..Default::default() })
}

pub const BF16_KERNELS: &str = r#"{
    bf16_gemm_coop_16x16x16: {
        workgroup_size: 32
        A: shader.coopmat(bf16,16,16,shader.matrix_a)
        B: shader.coopmat(bf16,16,16,shader.matrix_b)
        C: shader.coopmat(f32,16,16,shader.matrix_accumulator)
        w: shader.buffer(f32)
        x: shader.buffer(f32)
        dst: shader.buffer_rw(f32)
        n: shader.uniform(u32)
        k: shader.uniform(u32)
        m: shader.uniform(u32)
        wt: shader.workgroup(bf16,256)
        xt: shader.workgroup(bf16,256)
        out: shader.workgroup(f32,256)
        main: fn() {
            let lane = local_id().x
            let rn = group_id().x * 16
            let cm = group_id().y * 16
            var c = coopmat_fill(self.C, 0)
            var k0 = u32(0)
            while k0 < self.k {
                var j = lane
                while j < 256 {
                    let r = j / 16
                    let d = j % 16
                    var w = 0.0
                    var x = 0.0
                    if rn+r < self.n && k0+d < self.k { w = self.w[(rn+r)*self.k+k0+d] }
                    if k0+r < self.k && cm+d < self.m { x = self.x[(k0+r)*self.m+cm+d] }
                    self.wt[j] = bf16(w)
                    self.xt[j] = bf16(x)
                    j += 32
                }
                barrier()
                let a = coopmat_load(self.A, self.wt[0], 16, 0)
                let b = coopmat_load(self.B, self.xt[0], 16, 0)
                c = coopmat_mul_add(a,b,c)
                barrier()
                k0 += 16
            }
            if rn+16 <= self.n && cm+16 <= self.m {
                coopmat_store(c,self.dst[rn*self.m+cm],self.m,0)
            } else {
                coopmat_store(c,self.out[0],16,0)
                barrier()
                var j = lane
                while j < 256 {
                    let r = rn+j/16
                    let col = cm+j%16
                    if r < self.n && col < self.m { self.dst[r*self.m+col] = self.out[j] }
                    j += 32
                }
            }
        }
    }
    bf16_matvec: {
        workgroup_size: 32
        w4: shader.buffer(vec4u)
        x: shader.buffer(vec2f)
        dst: shader.buffer_rw(f32)
        k: shader.uniform(u32)
        main: fn() {
            let row = group_id().x
            let lane = local_id().x
            var acc = 0.0
            var j = lane
            while j < self.k / 8 {
                let w = self.w4[row * (self.k / 8) + j]
                for i in 0..4 {
                    let pair = unpack_bf16x2(w[i])
                    let x = unpack_bf16x2(pack_bf16x2(self.x[4*j+i]))
                    acc = fma(pair.x, x.x, fma(pair.y, x.y, acc))
                }
                j += 32
            }
            let v = subgroup_add(acc)
            if lane == 0 { self.dst[row] = v }
        }
    }
}"#;
