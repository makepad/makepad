//! Correctness dependencies of one compiled body. Unlike the pass eligibility
//! mask, these bits accumulate even when a rewrite removes the original op.

use super::{OpPool, Callee, Cls, Cmp, Conv, FOp, Inst, Mem, Term, VX};
use relax_session::options::CpuFeatures;

pub type IrFeatureMask = u64;

// Stored bit numbers are append-only. Generate the inspection names from the
// same list so they cannot drift from the on-disk mask.
macro_rules! ir_features {
    ($($feature:ident = $bit:literal),+ $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        #[repr(u8)]
        pub enum IrFeature { $($feature = $bit),+ }

        impl IrFeature {
            pub const fn bit(self) -> IrFeatureMask { 1 << (self as u8) }

            pub fn names(mask: IrFeatureMask) -> impl Iterator<Item = &'static str> {
                [$( (Self::$feature.bit(), stringify!($feature)) ),+].into_iter()
                    .filter_map(move |(bit, name)| (mask & bit != 0).then_some(name))
            }
        }
    };
}

ir_features! {
    CoreAbi = 0,
    IntArith = 1,
    Int128 = 2,
    FloatScalar = 3,
    FloatFmaMinMax = 4,
    SimdV128 = 5,
    SimdV256 = 6,
    SimdAvx512 = 7,
    Atomics = 8,
    SwitchJumpTbl = 9,
    TailCall = 10,
    AsyncCoro = 11,
    UnwindEh = 12,
    InlineAsm = 13,
    SroaSubCell = 14,
    SlpVectorize = 15,
    DevirtIc = 16,
    Crc32Clmul = 17,
    ColdSplit = 18,
    TlsAccess = 19,
    AllocatorShim = 20,
    // The instruction-set extensions the body's own instructions use, as its back end emitted
    // them (`isa_features`; AVX-512F + VL is `SimdAvx512`). `IsaExact`: the back end recorded
    // every one, so they are all the body needs; without it that is unknown (`emitted_isa`).
    IsaExact = 21,
    X64Avx = 22,
    X64Avx2 = 23,
    X64Fma = 24,
    X64Avx512Bw = 25,
    X64Avx512Dq = 26,
    X64Bmi1 = 27,
    X64Bmi2 = 28,
    X64Popcnt = 29,
    X64Lzcnt = 30,
    X64Movbe = 31,
    A64Lse = 32,
    A64DotProd = 33,
    ContractBounds = 34,
}

/// The extensions of `isa` (what a back end's encoders noted) as feature bits, and `IsaExact`:
/// a back end that records every extension it emits folds these into its body's features.
pub fn isa_features(isa: &CpuFeatures) -> IrFeatureMask {
    isa_bits().into_iter().filter(|b| (b.1)(isa)).fold(IrFeature::IsaExact.bit(), |m, b| m | b.0.bit())
}

/// What a body with features `used` needs of the CPU (`isa_features` read back; the ARM64
/// extensions as `Some(true)`). None when that is unknown: a back end that does not record its
/// extensions (no `IsaExact`), or inline assembly, whose bytes are the program's own.
pub fn emitted_isa(used: IrFeatureMask) -> Option<CpuFeatures> {
    if used & IrFeature::IsaExact.bit() == 0 || used & IrFeature::InlineAsm.bit() != 0 {
        return None;
    }
    let mut isa = CpuFeatures::default();
    for (f, _, set) in isa_bits() {
        if used & f.bit() != 0 {
            set(&mut isa);
        }
    }
    Some(isa)
}

/// Each extension of `CpuFeatures`: its feature bit, whether `isa` has it, and setting it.
fn isa_bits() -> [(IrFeature, fn(&CpuFeatures) -> bool, fn(&mut CpuFeatures)); 13] {
    use IrFeature::*;
    [
        (X64Avx, |c| c.avx, |c| c.avx = true),
        (X64Avx2, |c| c.avx2, |c| c.avx2 = true),
        (X64Fma, |c| c.fma, |c| c.fma = true),
        (SimdAvx512, |c| c.avx512, |c| c.avx512 = true),
        (X64Avx512Bw, |c| c.avx512bw, |c| c.avx512bw = true),
        (X64Avx512Dq, |c| c.avx512dq, |c| c.avx512dq = true),
        (X64Bmi1, |c| c.bmi1, |c| c.bmi1 = true),
        (X64Bmi2, |c| c.bmi2, |c| c.bmi2 = true),
        (X64Popcnt, |c| c.popcnt, |c| c.popcnt = true),
        (X64Lzcnt, |c| c.lzcnt, |c| c.lzcnt = true),
        (X64Movbe, |c| c.movbe, |c| c.movbe = true),
        (A64Lse, |c| c.arm_lse == Some(true), |c| c.arm_lse = Some(true)),
        (A64DotProd, |c| c.arm_dotprod == Some(true), |c| c.arm_dotprod = Some(true)),
    ]
}

impl Cls {
    pub(super) fn ir_features(self) -> IrFeatureMask {
        match self {
            Self::I => 0,
            Self::F32 | Self::F64 => IrFeature::FloatScalar.bit(),
            Self::V128 => IrFeature::SimdV128.bit(),
            Self::V256 => IrFeature::SimdV256.bit(),
            Self::V512 => IrFeature::SimdAvx512.bit(),
        }
    }
}

impl Inst {
    #[inline]
    pub fn ir_features(&self, ops: &OpPool) -> IrFeatureMask {
        use IrFeature::*;
        match self {
            Self::IBin(op, _, ..) | Self::IBinI(op, _, ..) if op.crc32().is_some() => Crc32Clmul.bit(),
            Self::SelCmp(_, c, ..) if matches!(ops.cmp(*c), Cmp::F(..)) => FloatScalar.bit(),
            Self::IBin(..) | Self::IBinI(..) | Self::INeg(..) | Self::INot(..)
            | Self::IBit(..) | Self::ICmp(..) | Self::ICmpI(..) | Self::SelCmp(..)
            | Self::Conv(Conv::IntToInt(_), ..) => IntArith.bit(),
            Self::FMulAdd(..) | Self::FBin(FOp::Min | FOp::Max | FOp::MinLt | FOp::MaxGt, ..) =>
                FloatScalar.bit() | FloatFmaMinMax.bit(),
            Self::FBin(..) | Self::FUnary(..) | Self::FCmp(..) | Self::Fconst(..) | Self::FpEnv(..)
            | Self::Conv(..) | Self::Load(Mem::F32 | Mem::F64, ..) | Self::LoadX(Mem::F32 | Mem::F64, ..)
            | Self::Store(Mem::F32 | Mem::F64, ..) | Self::StoreX(Mem::F32 | Mem::F64, ..) => FloatScalar.bit(),
            Self::VFma(..) | Self::VX(VX::FMinLt(_) | VX::FMaxGt(_) | VX::FMinNum(_) | VX::FMaxNum(_)
                | VX::FMinNeon(_) | VX::FMaxNeon(_), ..) => FloatFmaMinMax.bit(),
            Self::VX(VX::Clmul(_), ..) => Crc32Clmul.bit(),
            // AVX-512 opmask moves (`legal::lower_vmask` elsewhere)
            Self::VMaskLoad(..) | Self::VMaskStore(..) => SimdAvx512.bit(),
            Self::AtomicLoad(..) | Self::AtomicStore(..) | Self::AtomicRmw(..) | Self::AtomicCas(..)
            | Self::Fence(..) => Atomics.bit(),
            Self::TlsAddr(..) | Self::TlsStatic(..) => TlsAccess.bit(),
            Self::CallExt(id) => match ops.ext_call(*id).callee {
                Callee::Asm(_) => InlineAsm.bit(),
                Callee::Part(_) => ColdSplit.bit(),
                _ => 0,
            },
            // The register class supplies the width of vector instructions.
            _ => 0,
        }
    }
}

impl Term {
    #[inline]
    pub fn ir_features(&self, ops: &OpPool) -> IrFeatureMask {
        match self {
            Self::Invoke(..) | Self::Resume => IrFeature::UnwindEh.bit(),
            Self::Switch(..) => IrFeature::SwitchJumpTbl.bit(),
            Self::BranchCmp(c, ..) if matches!(ops.cmp(*c), Cmp::F(..)) => IrFeature::FloatScalar.bit(),
            Self::BranchCmp(..) => IrFeature::IntArith.bit(),
            _ => 0,
        }
    }
}
