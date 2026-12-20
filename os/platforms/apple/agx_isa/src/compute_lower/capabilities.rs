// SPDX-License-Identifier: MIT OR Apache-2.0
//! Check live operations before layout restrictions or optimizations obscure
//! the requested capability. Access direction and SR components are resolved
//! during place and swizzle lowering.
use super::*;
use apple_agx::apple9::compute_isa::{AtomicOp, Exchange, MemoryOrder, MemoryScope, MemorySpace};

pub(super) fn root(f: &IrFunction, mut e: ExprId) -> Option<GlobalId> {
    loop {
        match f.exprs[e as usize].kind {
            ExprKind::Global(g) => return Some(g),
            ExprKind::Field(p, _) | ExprKind::Index(p, _) | ExprKind::Swizzle(p, ..)
            | ExprKind::AddrOf(p) => e = p,
            _ => return None,
        }
    }
}

fn matrix(m: &IrModule, ty: TyId) -> Result<FloatType> {
    let IrTy::CooperativeMatrix(cm) = m.get(ty) else { return Err("expected cooperative matrix".into()) };
    match cm.scalar {
        CooperativeScalar::F16 => Ok(FloatType::F16),
        CooperativeScalar::BF16 => Ok(FloatType::Bf16),
        CooperativeScalar::F32 => Ok(FloatType::F32),
        s => Err(format!("unverified Apple9 matrix type {s:?}").into()),
    }
}

pub(super) fn check(m: &IrModule, f: &IrFunction) -> Result<()> {
    use Builtin::*;
    let mut tile = None;
    for e in &f.exprs {
        if matches!(m.get(e.ty), IrTy::CooperativeMatrix(_)) { tile = Some(e.ty); }
        let ExprKind::Builtin(op, args) = &e.kind else { continue };
        let cap = match op {
            CooperativeMulAdd | CooperativeMulAddScaled => Cap::Matrix8x8 {
                input: matrix(m, f.ty_of(args[0]))?, accumulator: matrix(m, e.ty)?,
            },
            Barrier | WorkgroupBarrier => Cap::ThreadgroupBarrier,
            SubgroupBarrier => Cap::MemoryBarrier { space: MemorySpace::Threadgroup, scope: MemoryScope::SimdGroup },
            SubgroupShuffle | SubgroupFirst => Cap::Exchange(Exchange::Shuffle),
            SubgroupShuffleDown => Cap::Exchange(Exchange::ShuffleDown),
            SubgroupShuffleUp => Cap::Exchange(Exchange::ShuffleUp),
            SubgroupShuffleXor | SubgroupAdd | SubgroupMax | SubgroupMin => Cap::Exchange(Exchange::ShuffleXor),
            SubgroupBallot | SubgroupAny | SubgroupAll => Cap::Exchange(Exchange::Ballot),
            SubgroupLane => Cap::ReadId(ComputeId::SimdLane),
            SubgroupId => Cap::ReadId(ComputeId::SimdGroup),
            LocalIndex => Cap::ReadId(ComputeId::LocalX),
            F32ToBf16Rn | F32ToBf16Trunc | PackBf16x2 => Cap::Convert { from: FloatType::F32, to: FloatType::Bf16 },
            UnpackBf16x2 => Cap::Convert { from: FloatType::Bf16, to: FloatType::F32 },
            AtomicAdd | AtomicSub | AtomicCas | AtomicExch | AtomicMax | AtomicMin |
            AtomicAnd | AtomicOr | AtomicXor | AtomicLoad | AtomicStore => {
                let g = root(f, args[0]).ok_or("atomic requires a buffer or threadgroup address")?;
                let (space, scope) = if m.globals[g as usize].kind == IrGlobalKind::Io(IrIo::Workgroup) {
                    (MemorySpace::Threadgroup, MemoryScope::Threadgroup)
                } else {
                    (MemorySpace::Device, MemoryScope::Device)
                };
                let order = MemoryOrder::Relaxed;
                // Subtraction requires atomic add of the negated operand.
                // Remaining RMW operations require the CAS fallback.
                let atomic = match op {
                    AtomicAdd | AtomicSub => AtomicOp::Add,
                    AtomicMin => AtomicOp::Min,
                    AtomicMax => AtomicOp::Max,
                    AtomicExch | AtomicStore => AtomicOp::Exchange,
                    _ => AtomicOp::CompareExchange { failure: order },
                };
                Cap::Atomic { op: atomic, space, scope, order }
            }
            _ => continue,
        };
        cap.require().map_err(|error| CompileError::Builtin { op: *op, error })?;
    }
    if let Some(ty) = tile { Cap::MatrixLaneLayout(matrix(m, ty)?).require()?; }
    Ok(())
}
