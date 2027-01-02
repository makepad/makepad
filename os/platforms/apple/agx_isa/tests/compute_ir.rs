// SPDX-License-Identifier: MIT OR Apache-2.0
#![forbid(unsafe_code)]

mod common;

use apple_agx::apple9::compute_isa::{ComputeCapability as Cap, ComputeError, ComputeInstruction as Op,
    DeviceAddress, DeviceBase, DeviceFormat, FloatOp, FloatType};
use makepad_os_agx_isa::{compile_compute_ir, AgxIsaBackend, CompileError};
use makepad_os_gpu_exec::{IsaBackend, KernelMeta};
use makepad_shader::{makepad_live_id::LiveId, shader_ir::*};

fn entry() -> IrFunction {
    let mut f = IrFunction::new("compute".into(), TY_VOID);
    f.entry = Some(IrEntry { stage: IrStage::Compute, inputs: vec![], outputs: vec![] });
    f
}

fn global(m: &mut IrModule, f: &mut IrFunction, kind: IrIo, ty: TyId) -> ExprId {
    let g = m.global(IrGlobalKind::Io(kind), LiveId(m.globals.len() as u64 + 1), ty);
    f.expr(ExprKind::Global(g), ty)
}

fn buffer(m: &mut IrModule, f: &mut IrFunction, elem: TyId, writable: bool) -> ExprId {
    let arr = m.ty(IrTy::Array(elem, 0));
    global(m, f, IrIo::Storage(writable), arr)
}

fn copy_module(s: IrScalar, n: u8) -> IrModule {
    let mut m = IrModule::new();
    let mut f = entry();
    let ty = m.vec_ty(n, s);
    let src = buffer(&mut m, &mut f, ty, false);
    let dst = buffer(&mut m, &mut f, ty, true);
    let vec3 = m.vec_ty(3, IrScalar::U32);
    let id = f.expr(ExprKind::Builtin(Builtin::GlobalId, vec![]), vec3);
    let i = f.expr(ExprKind::Swizzle(id, [0; 4], 1), TY_U32);
    let a = f.expr(ExprKind::Index(src, i), ty);
    let b = f.expr(ExprKind::Index(dst, i), ty);
    f.body.push(Stmt::Assign(b, a));
    m.functions.push(f);
    m
}

#[test]
fn every_verified_device_format_uses_its_aligned_array_stride() {
    for fmt in DeviceFormat::ALL {
        let scalar = match fmt.bits() {
            8 => IrScalar::U8,
            16 => IrScalar::F16,
            32 => IrScalar::F32,
            _ => unreachable!(),
        };
        let m = copy_module(scalar, fmt.components());
        let (kernel, layout) = AgxIsaBackend.compile_compute(&m, 0).unwrap();
        let stride = u32::from(fmt.bits() / 8) * u32::from(fmt.components().next_power_of_two());
        assert_eq!(layout.buffers[0].stride, stride);
        let mut transfers = Vec::new();
        for op in common::decode(&kernel) {
            match op {
                Op::Load { format, address, .. } | Op::Store { format, address, .. } => {
                    assert_eq!(format, fmt);
                    assert_eq!(1 << address.index_shift, stride);
                    transfers.push(address.base);
                }
                _ => {}
            }
        }
        assert_eq!(transfers, [DeviceBase::Uniform(1), DeviceBase::Uniform(2)]);
    }
}

#[test]
fn exponential_call_trees_are_refused() {
    let doubling = |levels: u32| {
        let mut m = IrModule::new();
        let mut f = entry();
        let dst = buffer(&mut m, &mut f, TY_U32, true);
        let zero = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
        let place = f.expr(ExprKind::Index(dst, zero), TY_U32);
        let call = f.expr(ExprKind::Call(1, vec![]), TY_U32);
        f.body.push(Stmt::Assign(place, call));
        m.functions.push(f);
        for k in 1..=levels {
            let mut f = IrFunction::new(format!("f{k}"), TY_U32);
            let value = if k == levels {
                f.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32)
            } else {
                let [a, b] = [(); 2].map(|_| f.expr(ExprKind::Call(k + 1, vec![]), TY_U32));
                f.expr(ExprKind::Binary(BinOp::Add, a, b), TY_U32)
            };
            f.body.push(Stmt::Return(value));
            m.functions.push(f);
        }
        m
    };
    AgxIsaBackend.compile_compute(&doubling(4), 0).unwrap();
    let error = AgxIsaBackend.compile_compute(&doubling(40), 0).map(|_| ()).unwrap_err();
    assert!(format!("{error:?}").contains("expanded entry exceeds"), "{error:?}");
}

/// The SPIR-V reader bounds nesting. The compiler recurses along it and must
/// reach that bound on the stack that a guest's GPU worker has.
#[test]
fn deepest_accepted_nesting_fits_the_worker_stack() {
    let deepest = |build: fn(usize) -> IrModule| {
        let (mut low, mut high) = (1, 4096);
        while high - low > 1 {
            let mid = (low + high) / 2;
            if makepad_shader::spirv_read::ir_check(&build(mid)).is_ok() { low = mid } else { high = mid }
        }
        assert!(low > 200, "{low}");
        build(low)
    };
    let expression = |levels| {
        let mut m = IrModule::new();
        let mut f = entry();
        let dst = buffer(&mut m, &mut f, TY_U32, true);
        let zero = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
        let place = f.expr(ExprKind::Index(dst, zero), TY_U32);
        let mut value = place;
        for _ in 0..levels { value = f.expr(ExprKind::Unary(UnOp::BitNot, value), TY_U32); }
        f.body.push(Stmt::Assign(place, value));
        m.functions.push(f);
        m
    };
    let calls = |levels| {
        let mut m = IrModule::new();
        let mut f = entry();
        let dst = buffer(&mut m, &mut f, TY_U32, true);
        let zero = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
        let place = f.expr(ExprKind::Index(dst, zero), TY_U32);
        let call = f.expr(ExprKind::Call(1, vec![]), TY_U32);
        f.body.push(Stmt::Assign(place, call));
        m.functions.push(f);
        for k in 1..=levels as u32 {
            let mut f = IrFunction::new(format!("f{k}"), TY_U32);
            let kind = if k == levels as u32 { ExprKind::Lit(IrLit::U32(1)) } else { ExprKind::Call(k + 1, vec![]) };
            let value = f.expr(kind, TY_U32);
            f.body.push(Stmt::Return(value));
            m.functions.push(f);
        }
        m
    };
    for m in [deepest(expression), deepest(calls)] {
        std::thread::Builder::new().stack_size(16 << 20)
            .spawn(move || AgxIsaBackend.compile_compute(&m, 0).map(|_| ()).unwrap()).unwrap().join().unwrap();
    }
}

#[test]
fn uniform_block_and_struct_parameter_use_the_shared_field_layout() {
    let mut m = IrModule::new();
    let mut f = entry();
    let vec3 = m.vec_ty(3, IrScalar::F32);
    let ty = m.synthetic_struct("Input", vec![
        IrField { name: LiveId(1), ty: vec3 },
        IrField { name: LiveId(2), ty: TY_U32 },
    ]);
    let block = global(&mut m, &mut f, IrIo::UniformBuffer, ty);
    m.globals[0].binding = Some(5);
    let param = global(&mut m, &mut f, IrIo::Uniform, ty);
    let dst = buffer(&mut m, &mut f, TY_U32, true);
    let a = f.expr(ExprKind::Field(block, 1), TY_U32);
    let b = f.expr(ExprKind::Field(param, 1), TY_U32);
    let target = f.expr(ExprKind::Index(dst, a), TY_U32);
    f.body.push(Stmt::Assign(target, b));
    m.functions.push(f);
    let (kernel, layout) = AgxIsaBackend.compile_compute(&m, 0).unwrap();
    assert_eq!(layout.param_binding, Some(3));
    assert_eq!(layout.param_binding_size, 32);
    assert!(matches!(kernel.meta, KernelMeta::AgxLaunch { resource_count: 3, uniform_bytes: 32, .. }));
    let ops = common::decode(&kernel);
    for (binding, offset) in [(1, 12), (3, 28)] {
        assert!(ops.iter().any(|op| matches!(op, Op::Load { address: DeviceAddress {
            base: DeviceBase::Uniform(b), byte_offset, .. }, .. } if *b == binding && *byte_offset == offset)));
    }
}

#[test]
fn queried_length_needs_a_parameter_root_even_without_uniforms() {
    let mut m = copy_module(IrScalar::U32, 1);
    let f = &mut m.functions[0];
    let Stmt::Assign(target, _) = f.body[0] else { unreachable!() };
    let length = f.expr(ExprKind::Builtin(Builtin::ArrayLength, vec![0]), TY_U32);
    f.body[0] = Stmt::Assign(target, length);
    let (kernel, layout) = AgxIsaBackend.compile_compute(&m, 0).unwrap();
    assert_eq!(layout.array_length_offset(0), Some(16));
    assert!(matches!(kernel.meta, KernelMeta::AgxLaunch { resource_count: 3, uniform_bytes: 24, .. }));
    assert!(common::decode(&kernel).iter().any(|op| matches!(op, Op::Load { address: DeviceAddress {
        base: DeviceBase::Uniform(3), byte_offset: 16, .. }, .. })));
}

#[test]
fn launch_limits_include_the_parameter_root_and_reject_bad_entries() {
    let mut m = copy_module(IrScalar::U32, 1);
    for i in 2..18 { m.global(IrGlobalKind::Io(IrIo::Storage(false)), LiveId(i + 1), m.globals[0].ty); }
    m.workgroup = [32, 32, 1];
    let (kernel, _) = AgxIsaBackend.compile_compute(&m, 0).unwrap();
    common::decode(&kernel);
    assert!(matches!(kernel.meta, KernelMeta::AgxLaunch { resource_count: 18, uniform_bytes: 0, .. }));
    let err = |m: &IrModule| AgxIsaBackend.compile_compute(m, 0).unwrap_err();
    for wg in [[0, 1, 1], [32, 33, 1], [u32::MAX, 2, 1]] {
        m.workgroup = wg;
        assert!(err(&m).contains("workgroup"));
    }
    m.workgroup = [1; 3];
    m.global(IrGlobalKind::Io(IrIo::Uniform), LiveId(19), TY_F32);
    assert!(err(&m).contains("19 resources"));
    m.functions[0].entry.as_mut().unwrap().stage = IrStage::Fragment;
    assert!(err(&m).contains("compute entry"));
    assert!(AgxIsaBackend.compile_compute(&m, 1).unwrap_err().contains("invalid compute entry"));
    let mut empty = IrModule::new();
    empty.functions.push(entry());
    assert!(err(&empty).contains("at least one resource"));
}

#[test]
fn packed_alu_and_unbounded_control_flow_fail_closed() {
    for (s, kind) in [(IrScalar::F16, FloatType::F16), (IrScalar::BF16, FloatType::Bf16)] {
        let mut m = copy_module(s, 2);
        let f = &mut m.functions[0];
        let Stmt::Assign(dst, src) = f.body[0] else { unreachable!() };
        let sum = f.expr(ExprKind::Binary(BinOp::Add, src, src), f.ty_of(src));
        f.body[0] = Stmt::Assign(dst, sum);
        assert_eq!(compile_compute_ir(&m, 0).unwrap_err(), CompileError::Encoding(
            ComputeError::UnverifiedEncoding(Cap::Packed(kind, FloatOp::Add))));
    }
    let mut m = copy_module(IrScalar::U32, 1);
    let f = &mut m.functions[0];
    f.body = vec![Stmt::Loop(std::mem::take(&mut f.body))];
    assert!(AgxIsaBackend.compile_compute(&m, 0).unwrap_err().contains("backward branch"));
}

#[test]
fn short_lived_locals_reuse_gprs_across_a_long_block() {
    let mut m = copy_module(IrScalar::U32, 1);
    let f = &mut m.functions[0];
    let Stmt::Assign(dst, src) = f.body.remove(0) else { unreachable!() };
    for _ in 0..128 {
        let local = f.local(LiveId(0), 0, TY_U32, true, LocalKind::User);
        let value = f.expr(ExprKind::Local(local), TY_U32);
        f.body.extend([Stmt::Local(local, src), Stmt::Assign(dst, value)]);
    }
    let (kernel, _) = AgxIsaBackend.compile_compute(&m, 0).unwrap();
    let ops = common::decode(&kernel);
    assert_eq!(ops.iter().filter(|op| matches!(op, Op::Store { .. })).count(), 128);
    assert!(matches!(kernel.meta, KernelMeta::AgxLaunch { scratch_bytes: 0, .. }));
}

#[test]
fn dynamic_ranges_and_oversized_unrolling_are_rejected() {
    let mut m = copy_module(IrScalar::U32, 1);
    let end = m.global(IrGlobalKind::Io(IrIo::Uniform), LiveId(3), TY_U32);
    let f = &mut m.functions[0];
    let bound = f.expr(ExprKind::Global(end), TY_U32);
    let start = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
    let i = f.local(LiveId(0), 0, TY_U32, false, LocalKind::User);
    f.body = vec![Stmt::For(i, start, bound, std::mem::take(&mut f.body))];
    assert!(AgxIsaBackend.compile_compute(&m, 0).unwrap_err().contains("backward branch"));
    m.functions[0].exprs[bound as usize].kind = ExprKind::Lit(IrLit::U32(u32::MAX));
    assert!(AgxIsaBackend.compile_compute(&m, 0).unwrap_err().contains("compute arena"));
}

#[test]
fn pack_and_unpack_use_both_half_selectors() {
    let mut m = copy_module(IrScalar::U32, 1);
    let vec2f = m.vec_ty(2, IrScalar::F32);
    let f = &mut m.functions[0];
    let Stmt::Assign(dst, src) = f.body[0] else { unreachable!() };
    let halves = f.expr(ExprKind::Builtin(Builtin::Unpack2x16Float, vec![src]), vec2f);
    let packed = f.expr(ExprKind::Builtin(Builtin::PackHalf2, vec![halves]), TY_U32);
    f.body[0] = Stmt::Assign(dst, packed);
    let (kernel, _) = AgxIsaBackend.compile_compute(&m, 0).unwrap();
    let ops = common::decode(&kernel);
    let halves = ops.iter().filter_map(|op| match op {
        Op::HalfConvert { widen: true, high, .. } => Some(*high),
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(halves, [false, true]);
    assert_eq!(ops.iter().filter(|op| matches!(op, Op::HalfConvert { widen: false, .. })).count(), 2);
}
