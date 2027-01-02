// SPDX-License-Identifier: MIT OR Apache-2.0
//! Splash source through the public Apple9 compute backend and checked decoder.
#![forbid(unsafe_code)]

mod common;
// Share the native compute tests' source frontend. It only uses makepad-script.
#[path = "../../../x86_64/nv_sass/llm/src/splash.rs"]
mod splash;

use apple_agx::apple9::compute_isa::{
    Access, AtomicOp, ComputeCapability as Cap, ComputeId, ComputeInstruction as Op,
    DeviceAddress, DeviceBase, DeviceFormat, Exchange, FloatType, MemoryOrder, MemoryScope, MemorySpace,
};
use apple_agx::apple9::isa::{Apple9Float2Op, APPLE9_GPR_COUNT};
use makepad_os_agx_isa::AgxIsaBackend;
use makepad_os_gpu_exec::{IsaBackend, KernelMeta};
use makepad_shader::shader_ir::{FuncId, IrModule};
use makepad_shader::shader_ir_compute::{build_compute_entry, ComputeLayout, ComputeSlotKind};

fn lower(source: &str, name: &str) -> (IrModule, FuncId) {
    let mut kernel = splash::lower_document("compute.splash", source, &[name], &[])
        .unwrap_or_else(|e| panic!("{name}: {e}")).remove(0);
    assert_eq!(kernel.name, name);
    let entry = build_compute_entry(&mut kernel.ir, kernel.main);
    (kernel.ir, entry)
}

fn compile(source: &str, name: &str) -> (ComputeLayout, Vec<Op>) {
    let (ir, entry) = lower(source, name);
    let (kernel, layout) = AgxIsaBackend.compile_compute(&ir, entry)
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    let ops = common::decode(&kernel);
    let KernelMeta::AgxLaunch {
        resource_count, uniform_bytes, registers, workgroup, shared_bytes, scratch_bytes,
    } = kernel.meta else { panic!("expected Apple9 launch metadata") };
    assert_eq!(workgroup, ir.workgroup);
    assert_eq!(layout.workgroup, workgroup);
    assert_eq!((shared_bytes, scratch_bytes), (0, 0));
    assert!((1..=u32::from(APPLE9_GPR_COUNT)).contains(&registers));
    let params = layout.slots.iter().any(|slot| matches!(slot.kind, ComputeSlotKind::Param { .. }));
    assert_eq!(usize::from(resource_count), layout.buffers.len() + usize::from(params));
    assert_eq!(uniform_bytes, if params { layout.push_size } else { 0 });
    for buffer in &layout.buffers {
        let binding = DeviceBase::Uniform(1 + buffer.index as u8);
        assert!(ops.iter().any(|op| match op {
            Op::Load { address, .. } => !buffer.writable && address.base == binding,
            Op::Store { address, .. } => buffer.writable && address.base == binding,
            _ => false,
        }), "{name}: missing access to {}", buffer.name);
    }
    assert!(matches!(ops.as_slice(), [.., Op::DeviceFence { .. }, Op::Stop]));
    (layout, ops)
}

const KERNELS: &str = r#"{
    vec_add: {
        workgroup_size: 64
        a: shader.buffer(f32)
        b: shader.buffer(f32)
        dst: shader.buffer_rw(f32)
        main: fn() {
            let i = global_id().x
            self.dst[i] = self.a[i] + self.b[i]
        }
    }
    scale_bias: {
        x: shader.buffer(f32)
        dst: shader.buffer_rw(f32)
        gain: shader.uniform(f32)
        bias: shader.uniform(f32)
        main: fn() {
            let i = global_id().x
            self.dst[i] = self.x[i] * self.gain + self.bias
        }
    }
    saxpy: {
        x: shader.buffer(f32)
        y: shader.buffer_rw(f32)
        a: shader.uniform(f32)
        main: fn() {
            let i = global_id().x
            self.y[i] = fma(self.a, self.x[i], self.y[i])
        }
    }
    relu: {
        x: shader.buffer(f32)
        y: shader.buffer_rw(f32)
        main: fn() {
            let i = global_id().x
            self.y[i] = max(self.x[i], 0.0)
        }
    }
    cast: {
        x: shader.buffer(f16)
        scale: shader.buffer(f32)
        y: shader.buffer_rw(f32)
        h: shader.buffer_rw(f16)
        main: fn() {
            let i = global_id().x
            let v = f32(self.x[i]) * self.scale[i]
            self.y[i] = v
            self.h[i] = f16(v)
        }
    }
    branch_loop: {
        x: shader.buffer(f32)
        y: shader.buffer_rw(f32)
        n: shader.uniform(u32)
        main: fn() {
            let i = global_id().x
            if i < self.n {
                var sum = 0.0
                for j in 0..4 { sum += self.x[i * 4 + j] }
                if sum > 0.0 {
                    self.y[i] = sum
                } else {
                    self.y[i] = 0.0 - sum
                }
            }
        }
    }
    guarded_id: {
        src: shader.buffer(u32)
        dst: shader.buffer_rw(u32)
        n: shader.uniform(u32)
        main: fn() {
            if self.n > 5 { self.dst[global_id().x] = 7 }
            self.dst[global_id().x] = self.dst[global_id().x] + self.src[global_id().x]
        }
    }
    early_return: {
        dst: shader.buffer_rw(u32)
        main: fn() {
            let i = global_id().x
            for j in 0..3 {
                if i == j { return }
            }
            self.dst[i] = i
        }
    }
    coords: {
        workgroup_size: 8
        workgroup_size_y: 4
        workgroup_size_z: 2
        dst: shader.buffer_rw(u32)
        main: fn() {
            let i = global_id().x + global_id().y * 64 + global_id().z * 1024
            self.dst[i] = group_id().x + group_id().y * group_count().x
        }
    }
}"#;

#[test]
fn vec_add_uses_three_direct_roots() {
    let (layout, ops) = compile(KERNELS, "vec_add");
    assert_eq!(layout.buffers.len(), 3);
    assert_eq!(ops.iter().filter(|op| matches!(op, Op::ReadId { id: ComputeId::GlobalX, .. })).count(), 1);
    assert!(ops.iter().any(|op| matches!(op, Op::Float { op: Apple9Float2Op::Fadd, .. })));
    // Both inputs are in flight before the one wait which covers them.
    let first = ops.iter().position(|op| matches!(op, Op::Load { .. })).unwrap();
    assert!(matches!(ops[first..first + 3], [
        Op::Load { slot: 1, has_next: true, .. }, Op::Load { slot: 1, has_next: false, .. }, Op::Wait(1),
    ]));
    for op in ops {
        if let Op::Load { address, format, .. } | Op::Store { address, format, .. } = op {
            assert_eq!(format, DeviceFormat::new(32, 1).unwrap());
            assert_eq!(address.index_shift, 2);
        }
    }
}

#[test]
fn elementwise_uniform_offsets_and_fused_arithmetic() {
    let (layout, ops) = compile(KERNELS, "scale_bias");
    assert_eq!(layout.push_size, 24);
    for offset in [16, 20] {
        assert!(ops.iter().any(|op| matches!(op, Op::Load {
            address: DeviceAddress { base: DeviceBase::Uniform(3), byte_offset, .. }, ..
        } if *byte_offset == offset)));
    }
    let (_, ops) = compile(KERNELS, "saxpy");
    assert!(ops.iter().any(|op| matches!(op, Op::Fma { .. })));
    let (_, ops) = compile(KERNELS, "relu");
    assert!(ops.iter().any(|op| matches!(op, Op::Compare { .. })));
    let (layout, ops) = compile(include_str!("../../../../../libs/ai/vulkan/kernels/elementwise.splash"), "scale");
    assert_eq!(layout.workgroup, [256, 1, 1]);
    assert!(ops.iter().any(|op| matches!(op, Op::Float { op: Apple9Float2Op::Fmul, .. })));
}

#[test]
fn multi_buffer_half_casts_preserve_transfer_widths() {
    let (layout, ops) = compile(KERNELS, "cast");
    assert_eq!(layout.buffers.len(), 4);
    for bits in [16, 32] {
        let expected = DeviceFormat::new(bits, 1).unwrap();
        assert!(ops.iter().any(|op| matches!(op, Op::Load { format, .. } if *format == expected)));
        assert!(ops.iter().any(|op| matches!(op, Op::Store { format, .. } if *format == expected)));
    }
    for direction in [true, false] {
        assert!(ops.iter().any(|op| matches!(op, Op::HalfConvert { widen, .. } if *widen == direction)));
    }
}

#[test]
fn tail_guard_and_two_arms_around_counted_sum() {
    let (_, ops) = compile(KERNELS, "branch_loop");
    assert_eq!(ops.iter().filter(|op| matches!(op, Op::Float { op: Apple9Float2Op::Fadd, .. })).count(), 4);
    assert_eq!(ops.iter().filter(|op| matches!(op, Op::Store { .. })).count(), 2);
    let guards = ops.iter().filter(|op| matches!(op, Op::Push { .. })).count();
    assert!(guards >= 3);
    assert_eq!(ops.iter().filter(|op| matches!(op, Op::Pop { .. })).count(), guards);
    assert!(ops.iter().any(|op| matches!(op, Op::JumpNone { displacement, .. } if *displacement > 0)));
}

#[test]
fn direct_launch_reserves_root_zero_for_group_counts() {
    let (layout, ops) = compile(KERNELS, "coords");
    assert_eq!(layout.workgroup, [8, 4, 2]);
    use ComputeId::*;
    for expected in [GlobalX, GlobalY, GlobalZ, ThreadgroupX, ThreadgroupY] {
        assert!(ops.iter().any(|op| matches!(op, Op::ReadId { id, .. } if *id == expected)));
    }
    assert!(ops.iter().any(|op| matches!(op, Op::Load {
        address: DeviceAddress { base: DeviceBase::Uniform(0), .. }, ..
    })));
}

#[test]
fn pending_capabilities_fail_deterministically() {
    let word = DeviceFormat::new(32, 1).unwrap();
    for (statement, cap) in [
        ("self.tile[i] = self.dst[i]", Cap::Local(Access::Store, word)),
        ("self.dst[i] = self.tile[i]", Cap::Local(Access::Load, word)),
        ("barrier()\n self.dst[i] = i", Cap::ThreadgroupBarrier),
        ("workgroup_barrier()\n self.dst[i] = i", Cap::ThreadgroupBarrier),
        ("self.dst[i] = local_id().x", Cap::ReadId(ComputeId::LocalX)),
        ("self.dst[i] = local_id().y", Cap::ReadId(ComputeId::LocalY)),
        ("self.dst[i] = local_id().z", Cap::ReadId(ComputeId::LocalZ)),
        ("self.dst[i] = group_id().z", Cap::ReadId(ComputeId::ThreadgroupZ)),
        ("self.dst[i] = subgroup_shuffle(i, 1)", Cap::Exchange(Exchange::Shuffle)),
        ("self.dst[i] = subgroup_shuffle_xor(i, 1)", Cap::Exchange(Exchange::ShuffleXor)),
        ("self.dst[i] = subgroup_shuffle_down(i, 1)", Cap::Exchange(Exchange::ShuffleDown)),
        ("self.dst[i] = subgroup_shuffle_up(i, 1)", Cap::Exchange(Exchange::ShuffleUp)),
        ("self.dst[i] = subgroup_ballot(i < 5)", Cap::Exchange(Exchange::Ballot)),
        ("atomic_add(self.dst[0], i)", Cap::Atomic {
            op: AtomicOp::Add, space: MemorySpace::Device, scope: MemoryScope::Device, order: MemoryOrder::Relaxed,
        }),
        ("self.bf[i] = bf16(self.x[i])", Cap::Convert { from: FloatType::F32, to: FloatType::Bf16 }),
        (r#"let a = coopmat_load(self.A, self.h[0], 16, shader.row_major)
            let b = coopmat_load(self.B, self.h[256], 16, shader.column_major)
            let c = coopmat_mul_add(a, b, coopmat_fill(self.C, 0))
            coopmat_store(c, self.y[0], 16, shader.row_major)"#,
            Cap::Matrix8x8 { input: FloatType::F16, accumulator: FloatType::F32 }),
    ] {
        let source = format!(r#"{{ test: {{
            workgroup_size: 32
            dst: shader.buffer_rw(u32)
            tile: shader.workgroup(u32, 32)
            h: shader.buffer(f16)
            x: shader.buffer(f32)
            y: shader.buffer_rw(f32)
            bf: shader.buffer_rw(bf16)
            A: shader.coopmat(f16, 16, 16, shader.matrix_a)
            B: shader.coopmat(f16, 16, 16, shader.matrix_b)
            C: shader.coopmat(f32, 16, 16, shader.matrix_accumulator)
            main: fn() {{
                let i = global_id().x
                {statement}
            }}
        }} }}"#);
        let (ir, entry) = lower(&source, "test");
        let error = AgxIsaBackend.compile_compute(&ir, entry).unwrap_err();
        assert_eq!(error, AgxIsaBackend.compile_compute(&ir, entry).unwrap_err());
        let expected = format!("{:?}", cap.require().unwrap_err());
        assert!(error.contains(&expected), "{statement} expected {expected}, got {error}");
    }
}

// A single-lane model for the scalar kernels below. The checked decoder already
// verifies jump targets and waits. A lane follows both arms under their masks.
fn run(ops: &[Op], x: u32, buffers: &mut [Vec<u32>]) {
    use apple_agx::apple9::isa::{Apple9Bitop as Bit, Apple9PredCond as Pred};
    use apple_agx::apple9::compute_isa::Source;
    let mut regs = [0u32; APPLE9_GPR_COUNT as usize];
    let mut active = true;
    let mut pred = false;
    let mut saved = Vec::new();
    for &op in ops {
        let r = |s: Source| regs[s.reg as usize];
        let f = |s| f32::from_bits(r(s));
        let address = |a: DeviceAddress| {
            let DeviceBase::Uniform(binding) = a.base else { unreachable!() };
            let byte = (regs[a.index as usize] << a.index_shift) + u32::from(a.byte_offset);
            assert_eq!(byte % 4, 0);
            (binding as usize, (byte / 4) as usize)
        };
        let (dst, bits) = match op {
            Op::Push { bank: 0, invert, .. } => {
                saved.push(active);
                active &= pred ^ invert;
                continue
            }
            Op::Pop { .. } => {
                active = saved.pop().unwrap();
                continue
            }
            Op::JumpNone { .. } | Op::DeviceFence { .. } | Op::Wait(_) | Op::Stop => continue,
            _ if !active => continue,
            Op::Compare { cond, a, b, invert, bank: 0, .. } => {
                pred = invert ^ match cond {
                    Pred::Flt => f(a) < f(b),
                    Pred::Fgt => f(a) > f(b),
                    Pred::Ult => r(a) < r(b),
                    Pred::Ugt => r(a) > r(b),
                    Pred::Ilt => (r(a) as i32) < r(b) as i32,
                    Pred::Igt => (r(a) as i32) > r(b) as i32,
                };
                continue
            }
            Op::Literal { dst, value } => (dst, value),
            Op::ReadId { dst, id: ComputeId::GlobalX, .. } => (dst, x),
            Op::Load { dst, address: a, format, .. } => {
                assert_eq!(format, DeviceFormat::new(32, 1).unwrap());
                let (root, i) = address(a);
                (dst, buffers[root][i])
            }
            Op::Store { data, address: a, format, .. } => {
                assert_eq!(format, DeviceFormat::new(32, 1).unwrap());
                let (root, i) = address(a);
                buffers[root][i] = regs[data as usize];
                continue
            }
            Op::Float { op, dst, a, b, .. } => (dst, match op {
                Apple9Float2Op::Fadd => f(a) + f(b),
                Apple9Float2Op::Fsub => f(a) - f(b),
                Apple9Float2Op::Fmul => f(a) * f(b),
            }.to_bits()),
            Op::Fma { dst, a, b, c, .. } => (dst, f(a).mul_add(f(b), f(c)).to_bits()),
            Op::Bitop { op, dst, a, b } => (dst, match op {
                Bit::And => r(a) & r(b),
                Bit::Xor => r(a) ^ r(b),
                Bit::Or => r(a) | r(b),
            }),
            Op::Iadd { subtract, dst, a, b, shift, .. } => {
                let b = r(b) << shift;
                (dst, if subtract { r(a).wrapping_sub(b) } else { r(a).wrapping_add(b) })
            }
            Op::Imad { dst, a, b, c, .. } => (dst, r(a).wrapping_mul(r(b)).wrapping_add(r(c))),
            Op::Shift { right, dst, src, shift, width: 0, .. } =>
                (dst, if right { r(src) >> shift } else { r(src) << shift }),
            _ => panic!("unexpected instruction {op:?}"),
        };
        regs[dst as usize] = bits;
    }
    assert!(active && saved.is_empty());
}

fn dispatch(kernel: &str, count: u32, buffers: &[(&str, &[u32])], params: &[(&str, u32)], result: &str) -> Vec<u32> {
    use makepad_shader::makepad_live_id::LiveId;
    let (layout, ops) = compile(KERNELS, kernel);
    let root = |name: &str| {
        let binding = layout.buffers.iter().find(|b| b.name == LiveId::from_str(name)).unwrap();
        1 + binding.index as usize
    };
    let mut args = vec![vec![]; 1 + layout.buffers.len()];
    for &(name, data) in buffers { args[root(name)] = data.to_vec(); }
    if !params.is_empty() {
        let mut block = vec![0; layout.push_size as usize / 4];
        for &(name, value) in params {
            let slot = layout.slot(LiveId::from_str(name)).unwrap();
            block[slot.offset as usize / 4] = value;
        }
        args.push(block);
    }
    for x in 0..count { run(&ops, x, &mut args); }
    args.remove(root(result))
}

#[test]
fn decoded_elementwise_results_and_tail_guard() {
    let a = &[1.5f32.to_bits()][..];
    let b = &[(-2.0f32).to_bits()][..];
    let scale = 3f32.to_bits();
    let bias = 2f32.to_bits();
    assert_eq!(dispatch("vec_add", 1, &[("a", a), ("b", b), ("dst", &[0])], &[], "dst"),
        [(-0.5f32).to_bits()]);
    assert_eq!(dispatch("saxpy", 1, &[("x", a), ("y", b)], &[("a", scale)], "y"), [2.5f32.to_bits()]);
    assert_eq!(dispatch("scale_bias", 1, &[("x", a), ("dst", &[0])], &[("gain", scale), ("bias", bias)], "dst"),
        [6.5f32.to_bits()]);
    assert_eq!(dispatch("relu", 1, &[("x", b), ("y", &[u32::MAX])], &[], "y"), [0]);
    let values = [1f32, 2., 3., 4., -1., -2., -4., -8.].map(f32::to_bits);
    assert_eq!(dispatch("branch_loop", 3, &[("x", &values), ("y", &[u32::MAX; 3])], &[("n", 2)], "y"),
        [10f32.to_bits(), 15f32.to_bits(), u32::MAX]);
}

#[test]
fn a_launch_id_read_in_a_skipped_arm_is_read_again_after_it() {
    let src = &[10, 20, 30][..];
    let run = |n| dispatch("guarded_id", 3, &[("src", src), ("dst", &[1, 2, 3])], &[("n", n)], "dst");
    assert_eq!(run(0), [11, 22, 33]);
    assert_eq!(run(6), [17, 27, 37]);
}

#[test]
fn return_in_a_counted_loop_disables_the_remaining_body() {
    assert_eq!(dispatch("early_return", 5, &[("dst", &[9; 5])], &[], "dst"), [9, 9, 9, 3, 4]);
}

#[test]
fn decoded_integer_ops_and_loop_exits() {
    let (_, ops) = compile(r#"{
        bits: {
            src: shader.buffer(u32)
            dst: shader.buffer_rw(u32)
            main: fn() {
                let i = global_id().x
                let v = self.src[i]
                var acc = ((v >> 5) & 255) | ((v ^ 17) << 12)
                for j in 0..5 {
                    if j == i { continue }
                    if j > v { break }
                    acc = acc * 7 - j
                }
                self.dst[i] = acc
            }
        }
    }"#, "bits");
    let src = vec![0u32, 2, 0xace0_3142, u32::MAX];
    let mut buffers = vec![vec![], src.clone(), vec![0; src.len()]];
    for (i, v) in src.into_iter().enumerate() {
        let mut acc = ((v >> 5) & 255) | ((v ^ 17) << 12);
        for j in 0..5 {
            if j == i as u32 { continue }
            if j > v { break }
            acc = acc.wrapping_mul(7).wrapping_sub(j);
        }
        run(&ops, i as u32, &mut buffers);
        assert_eq!(buffers[2][i], acc);
    }
}
