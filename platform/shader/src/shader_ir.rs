//! The shader IR: what the shader compiler lowers a Splash shader's bytecode
//! to, once, and what every backend prints (SPIR-V, WGSL, GLSL, HLSL,
//! Metal, Rust). Typed and structured: every expression knows its exact
//! type (abstract numbers are resolved during lowering), control flow is
//! if / for / loop with break and continue, and IO is named globals whose
//! kind says what they are (an instance field, a uniform, a varying ...).
use relax_api::relax_api;

use crate::shader_ids::*;
use crate::shader_types::ShaderTypes;
use crate::shader_schema::{ShaderTypeKind, ShaderTypeInline};
use crate::shader_output::TextureType;

use makepad_live_id::LiveId;
use std::collections::HashMap;

pub type TyId = u32;
pub type ExprId = u32;
pub type GlobalId = u32;
pub type FuncId = u32;
pub type LocalId = u32;

/// No expression: a stack value with no IR (a type name, `self`, a scope
/// object ...).
pub const NO_EXPR: ExprId = u32::MAX;

#[relax_api(plain)]
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum IrScalar {
    Bool = 0,
    F32 = 1,
    F16 = 2,
    I32 = 3,
    U32 = 4,
    BF16 = 5,
    I8 = 6,
    U8 = 7,
    I16 = 8,
    U16 = 9,
    I64 = 10,
    U64 = 11,
}

impl IrScalar {
    pub fn is_float(self) -> bool {
        matches!(self, Self::F32 | Self::F16 | Self::BF16)
    }
    pub fn is_int(self) -> bool {
        matches!(self, Self::I8 | Self::U8 | Self::I16 | Self::U16 | Self::I32 | Self::U32 | Self::I64 | Self::U64)
    }
    pub fn is_signed(self) -> bool {
        matches!(self, Self::I8 | Self::I16 | Self::I32 | Self::I64)
    }
    pub fn width(self) -> u32 {
        match self {
            Self::I8 | Self::U8 => 1,
            Self::F16 | Self::BF16 | Self::I16 | Self::U16 => 2,
            Self::I64 | Self::U64 => 8,
            Self::Bool | Self::F32 | Self::I32 | Self::U32 => 4,
        }
    }
    pub const fn ty_id(self) -> TyId {
        match self {
            Self::Bool => TY_BOOL,
            Self::F32 => TY_F32,
            Self::F16 => TY_F16,
            Self::I32 => TY_I32,
            Self::U32 => TY_U32,
            Self::BF16 => TY_BF16,
            Self::I8 => TY_I8,
            Self::U8 => TY_U8,
            Self::I16 => TY_I16,
            Self::U16 => TY_U16,
            Self::I64 => TY_I64,
            Self::U64 => TY_U64,
        }
    }
}

// Ascending coefficients. On [0,1), erf(a) = a + a*P(a² - 0.5).
// On [1,4), erf(a) = 1 - exp(-a²)*Q(1/(1+a) - 0.35).
pub(crate) const ERF_SMALL: [f32; 7] = [
    -0.034531262, -0.2810722, 0.07940999, -0.018283356, 0.0034802167, -0.0005654102, 0.00007875875,
];
pub(crate) const ERF_TAIL: [f32; 7] = [
    0.2715529, 0.97758424, 0.4823566, -0.4109098, -0.22188841, 0.5433298, -0.18135148,
];

/// Round an f32 to the nearest even bfloat16 encoding, preserving signed zero
/// and quieting NaNs even when all payload bits are below the retained half.
pub fn bf16_bits(value: f32) -> u16 {
    let bits = value.to_bits();
    if value.is_nan() {
        return (bits >> 16) as u16 | 0x40;
    }
    ((bits + 0x7fff + ((bits >> 16) & 1)) >> 16) as u16
}

#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub enum IrTy {
    Void,
    Scalar(IrScalar),
    /// A literal (or a fold of literals) not yet given a type.
    AbstractInt,
    AbstractFloat,
    Vec(u8, IrScalar),
    /// Columns, rows; f32 elements.
    Mat(u8, u8),
    /// A compute-only matrix distributed over a subgroup, with opaque
    /// per-invocation storage. It has no host-shareable layout.
    CooperativeMatrix(CooperativeMatrix),
    /// Element and length; 0 is a runtime-sized array.
    Array(TyId, u32),
    Struct(u32),
    Texture(TextureType),
    /// A comparison sampler when true.
    Sampler(bool),
}

#[relax_api(plain)]
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum CooperativeScalar {
    F16 = 0,
    F32 = 1,
    I8 = 2,
    U8 = 3,
    I32 = 4,
    U32 = 5,
    BF16 = 6,
    TF32 = 7,
    F8E4M3 = 8,
    F8E5M2 = 9,
    F4E2M1 = 10,
}

impl CooperativeScalar {
    /// Element bit width (4 for F4E2M1; avoids zero byte-width bugs).
    pub const fn bits(self) -> u32 {
        match self {
            Self::F4E2M1 => 4,
            Self::I8 | Self::U8 | Self::F8E4M3 | Self::F8E5M2 => 8,
            Self::F16 | Self::BF16 => 16,
            Self::F32 | Self::TF32 | Self::I32 | Self::U32 => 32,
        }
    }
    /// Byte width for byte-addressable scalars; returns 1 for F4E2M1 (callers handling FP4 MUST use `bits()`).
    pub const fn width(self) -> u32 {
        (self.bits() + 7) / 8
    }
    pub const fn is_float(self) -> bool {
        matches!(self, Self::F16 | Self::BF16 | Self::F32 | Self::TF32 | Self::F8E4M3 | Self::F8E5M2 | Self::F4E2M1)
    }
    pub const fn is_signed(self) -> bool {
        matches!(self, Self::I8 | Self::I32)
    }
    /// Splash IR scalar used by `coopmat_get`/`coopmat_set` and host scalar conversions.
    pub const fn ir_scalar(self) -> Option<IrScalar> {
        match self {
            Self::F16 => Some(IrScalar::F16),
            Self::BF16 => Some(IrScalar::BF16),
            Self::F32 | Self::TF32 => Some(IrScalar::F32),
            Self::I8 => Some(IrScalar::I8),
            Self::U8 => Some(IrScalar::U8),
            Self::I32 => Some(IrScalar::I32),
            Self::U32 => Some(IrScalar::U32),
            Self::F8E4M3 | Self::F8E5M2 | Self::F4E2M1 => None,
        }
    }
}

#[relax_api(plain)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum CooperativeUse {
    A,
    B,
    Accumulator,
}

#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct CooperativeMatrix {
    pub scalar: CooperativeScalar,
    pub rows: u32,
    pub cols: u32,
    pub usage: CooperativeUse,
}

#[relax_api(plain)]
#[derive(Clone, Debug)]
pub struct IrField {
    pub name: LiveId,
    pub ty: TyId,
}

#[derive(Clone, Debug)]
pub struct IrStruct {
    pub name: LiveId,
    /// The name of a struct the compiler makes (no pod type).
    pub synth: Option<&'static str>,
    pub pod: ShaderTypeId,
    pub fields: Vec<IrField>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum IrIo {
    /// The geometry record (a struct of the vertex buffer's fields).
    Geometry,
    DynInstance,
    RustInstance,
    Uniform,
    ScopeUniform,
    UniformBuffer,
    Varying,
    FragmentOutput(u8),
    /// The fragment depth output (one f32 global; the entry writes it to the
    /// FragDepth builtin).
    FragmentDepth,
    /// The fragment's position (one vec4 global; the fragment entry sets it from the position
    /// builtin before the fragment function runs, `ShaderIoKind::FragmentPosition`).
    FragmentPosition,
    Texture(TextureType),
    /// A device buffer (writable when true). Either an array or a block
    /// whose final field may be a runtime-sized array.
    Storage(bool),
    /// A compute kernel's workgroup-shared array (`shader.workgroup`).
    Workgroup,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum IrGlobalKind {
    Io(IrIo),
    StorageTexture(crate::shader_ir_compute::StorageTextureFormat),
    /// `self.vertex_pos`: the clip position the vertex stage writes.
    VertexPosition,
    /// `_mp_iter`: the invocation's shared loop-pass counter
    /// (shader_lower_control::SHADER_ITERATION_BUDGET).
    IterCounter,
    /// The XR view index (0 outside XR).
    ViewId,
    /// The instance-record storage buffer (`array<u32>`), entry code only.
    InstanceBuffer,
    /// The XR depth texture `depth_clip` reads.
    XrDepth,
    /// A sampler of `ShaderOutput::samplers`.
    Sampler(u32),
    /// The vertex instance index (`InstanceIndex` reads it), set by the
    /// entry code.
    InstanceIndex,
    /// The uniform block holding the dyn uniforms / the scope uniforms
    /// (entry code copies them into their globals).
    DynUniformBlock,
    ScopeUniformBlock,
    /// GL: the host's clip-space Y flip for bottom-up render targets.
    ClipYFlip,
    /// GL: the host's row origin for `fragment_position()` (vec2: y = x + y * gl_FragCoord.y).
    FragYOrigin,
    /// HLSL: the draw's first instance. `SV_InstanceID` starts at zero for every draw, so the
    /// host passes the first instance (`StartInstanceLocation` is not seen by the shader) in a
    /// constant buffer at b13; an unbound buffer reads zero.
    InstanceBase,
}

#[derive(Clone, Debug)]
pub struct IrGlobal {
    pub kind: IrGlobalKind,
    pub name: LiveId,
    pub ty: TyId,
    /// Descriptor binding (set 0), assigned by the entry builder.
    pub binding: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum IrLit {
    Bool(bool),
    F32(f32),
    F16(f32),
    I32(i32),
    U32(u32),
    AbstractInt(i64),
    AbstractFloat(f64),
    BF16(f32),
    I8(i8),
    U8(u8),
    I16(i16),
    U16(u16),
    I64(i64),
    U64(u64),
}

#[relax_api(plain)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnOp {
    Neg,
    Not,
    BitNot,
}

#[relax_api(plain)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Shl,
    Shr,
    BitAnd,
    BitOr,
    BitXor,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    LogicAnd,
    LogicOr,
}

impl BinOp {
    pub fn is_compare(self) -> bool {
        matches!(self, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge)
    }
    pub fn text(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Rem => "%",
            BinOp::Shl => "<<",
            BinOp::Shr => ">>",
            BinOp::BitAnd => "&",
            BinOp::BitOr => "|",
            BinOp::BitXor => "^",
            BinOp::Eq => "==",
            BinOp::Ne => "!=",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
            BinOp::LogicAnd => "&&",
            BinOp::LogicOr => "||",
        }
    }
}

/// The Splash shader builtins (shader_builtins.rs) and the few helpers the
/// entry code uses.
#[relax_api(plain)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Builtin {
    Abs,
    Acos,
    Acosh,
    Asin,
    Asinh,
    Atan,
    Atanh,
    Atan2,
    Ceil,
    Clamp,
    Cos,
    Cosh,
    Cross,
    Degrees,
    Distance,
    Dot,
    Exp,
    Exp2,
    Floor,
    Fma,
    Fract,
    Inverse,
    InverseSqrt,
    Length,
    Log,
    Log2,
    Max,
    Min,
    Mix,
    Normalize,
    Pow,
    Radians,
    Round,
    Sign,
    Sin,
    Sinh,
    Smoothstep,
    Sqrt,
    Step,
    Tan,
    Tanh,
    Trunc,
    Dpdx,
    Dpdy,
    /// One f32 carrying two f16s / four unorm8 (packed vertex formats).
    Unpack2f16,
    Unpack4u8,
    Unpack2x16Float,
    Unpack2x16Unorm,
    Unpack2x16Snorm,
    Unpack4x8Unorm,
    Unpack4x8Snorm,
    // ---- compute kernels (shader_ir_compute.rs) ----
    /// `global_id()` / `local_id()` / `group_id()` / `group_count()`: vec3u.
    GlobalId,
    LocalId,
    GroupId,
    GroupCount,
    /// `local_index()`: the flattened local id.
    LocalIndex,
    /// `subgroup_size()`, `subgroup_lane()` (the invocation's lane),
    /// `subgroup_id()` (the subgroup's index in the workgroup): u32.
    SubgroupSize,
    SubgroupLane,
    SubgroupId,
    /// `barrier()`: a workgroup execution and workgroup-memory barrier.
    Barrier,
    /// `workgroup_barrier()`: workgroup execution + shared-memory-only fence (no device/L1 flush).
    WorkgroupBarrier,
    /// `subgroup_add/min/max(x)`: the reduction over the subgroup.
    SubgroupAdd,
    SubgroupMin,
    SubgroupMax,
    /// `subgroup_shuffle(x, lane)` / `subgroup_shuffle_xor(x, mask)`.
    SubgroupShuffle,
    SubgroupShuffleXor,
    /// `subgroup_first(x)`: x of the lowest active lane.
    SubgroupFirst,
    /// `pack_half2(v: vec2f) -> u32`.
    PackHalf2,
    /// `extract_bits(x, offset, count)`: unsigned bit field.
    ExtractBits,
    /// `dot4_u8(a, b)`: the dot product of two words of four packed
    /// unsigned bytes, as u32.
    Dot4U8,
    /// `atomic_add(buffer[i], v)`: returns the old value (u32 / i32).
    AtomicAdd,
    /// `atomic_sub(buffer[i], v)`: returns the old value (u32 / i32).
    AtomicSub,
    /// `atomic_min(buffer[i], v)` / `atomic_max(buffer[i], v)`: returns the old value (u32 / i32).
    AtomicMin,
    AtomicMax,
    /// Bitwise / load / store atomics (u32 / i32).
    AtomicAnd,
    AtomicOr,
    AtomicXor,
    AtomicLoad,
    AtomicStore,
    /// Write-only / read-write 2D storage image operations.
    StorageTextureWrite,
    StorageTextureRead,
    /// Compute-only operations; load/store's first argument is a place.
    CooperativeLoad,
    CooperativeStore,
    CooperativeMulAdd,
    CooperativeScale,
    Erf,
    IsNan,
    IsInf,
    PopCount,
    Clz,
    BitReverse,
    BytePerm,
    MulHi,
    Dot4I8,
    Dot4U8I8,
    F32ToBf16Rn,
    F32ToBf16Trunc,
    PackBf16x2,
    UnpackBf16x2,
    UnpackF8E4M3x2,
    PackF8E4M3x2,
    UnpackF4E2M1x2,
    PackF4E2M1x2,
    SubgroupShuffleDown,
    SubgroupShuffleUp,
    SubgroupBallot,
    SubgroupAny,
    SubgroupAll,
    SubgroupBarrier,
    AtomicCas,
    AtomicExch,
    AsyncCopy16,
    AsyncCopy8,
    AsyncCommit,
    AsyncWait,
    AsyncWaitAll,
    CooperativeLen,
    CooperativeGet,
    CooperativeSet,
    CooperativeRowOf,
    CooperativeColOf,
    CooperativeRowMax,
    CooperativeRowSum,
    CooperativeRowScale,
    CooperativeRepackCToA,
    CooperativeMulAddScaled,
    /// Runtime element count of a storage array or block's final array, as a u32.
    ArrayLength,
    /// Mip levels or array layers visible through a texture view, as a u32.
    TextureNumLevels,
    TextureNumLayers,
}

impl Builtin {
    /// Safe to evaluate where the program skips it: no memory access, no effect, nothing
    /// that depends on which lanes run it. (No wildcard: a new builtin decides here.)
    pub fn speculatable(self) -> bool {
        use Builtin::*;
        match self {
            Abs | Acos | Acosh | Asin | Asinh | Atan | Atanh | Atan2 | Ceil | Clamp | Cos | Cosh | Cross
            | Degrees | Distance | Dot | Exp | Exp2 | Floor | Fma | Fract | Inverse | InverseSqrt | Length
            | Log | Log2 | Max | Min | Mix | Normalize | Pow | Radians | Round | Sign | Sin | Sinh
            | Smoothstep | Sqrt | Step | Tan | Tanh | Trunc | Dpdx | Dpdy | Unpack2f16 | Unpack4u8
            | Unpack2x16Float | Unpack2x16Unorm | Unpack2x16Snorm | Unpack4x8Unorm | Unpack4x8Snorm
            | GlobalId | LocalId | GroupId | GroupCount | LocalIndex | SubgroupSize | SubgroupLane | ArrayLength
            | TextureNumLevels | TextureNumLayers | SubgroupId | PackHalf2 | ExtractBits | Dot4U8
            | Erf | IsNan | IsInf | PopCount | Clz | BitReverse | BytePerm | MulHi | Dot4I8 | Dot4U8I8
            | F32ToBf16Rn | F32ToBf16Trunc | PackBf16x2 | UnpackBf16x2 | UnpackF8E4M3x2
            | PackF8E4M3x2 | UnpackF4E2M1x2 | PackF4E2M1x2 => true,
            Barrier | WorkgroupBarrier | SubgroupAdd | SubgroupMin | SubgroupMax | SubgroupShuffle | SubgroupShuffleXor
            | SubgroupFirst | AtomicAdd | AtomicSub | AtomicMin | AtomicMax | AtomicAnd | AtomicOr
            | AtomicXor | AtomicLoad | AtomicStore | StorageTextureWrite | StorageTextureRead | CooperativeLoad
            | CooperativeStore | CooperativeMulAdd | CooperativeScale | SubgroupShuffleDown | SubgroupShuffleUp
            | SubgroupBallot | SubgroupAny | SubgroupAll | SubgroupBarrier | AtomicCas | AtomicExch
            | AsyncCopy16 | AsyncCopy8 | AsyncCommit | AsyncWait | AsyncWaitAll
            | CooperativeLen | CooperativeGet | CooperativeSet
            | CooperativeRowOf | CooperativeColOf | CooperativeRowMax
            | CooperativeRowSum | CooperativeRowScale | CooperativeRepackCToA
            | CooperativeMulAddScaled => false,
        }
    }

    /// Arguments whose address is consumed by the operation.
    pub fn place_arg(self, i: usize) -> bool {
        use Builtin::*;
        match self {
            AtomicAdd | AtomicSub | AtomicCas | AtomicExch | AtomicMin | AtomicMax
            | AtomicAnd | AtomicOr | AtomicXor | AtomicLoad | AtomicStore | CooperativeLoad
            | CooperativeStore | StorageTextureWrite | StorageTextureRead | ArrayLength
            | TextureNumLevels | TextureNumLayers => i == 0,
            AsyncCopy16 | AsyncCopy8 => i < 2,
            _ => false,
        }
    }

    pub fn is_ml_compute(self) -> bool {
        use Builtin::*;
        matches!(self, Erf | IsNan | IsInf | PopCount | Clz | BitReverse | BytePerm | MulHi
            | Dot4I8 | Dot4U8I8 | F32ToBf16Rn | F32ToBf16Trunc | PackBf16x2 | UnpackBf16x2
            | UnpackF8E4M3x2 | PackF8E4M3x2 | UnpackF4E2M1x2 | PackF4E2M1x2 | SubgroupShuffleDown
            | SubgroupShuffleUp | SubgroupBallot | SubgroupAny | SubgroupAll | SubgroupBarrier
            | AtomicCas | AtomicExch | AsyncCopy16 | AsyncCopy8 | AsyncCommit | AsyncWait | AsyncWaitAll
            | CooperativeLen | CooperativeGet | CooperativeSet
            | CooperativeRowOf | CooperativeColOf | CooperativeRowMax
            | CooperativeRowSum | CooperativeRowScale | CooperativeRepackCToA
            | CooperativeMulAddScaled)
    }

    pub fn from_name(name: LiveId) -> Option<Builtin> {
        use makepad_live_id::id;
        Some(match name {
            id!(abs) => Builtin::Abs,
            id!(acos) => Builtin::Acos,
            id!(acosh) => Builtin::Acosh,
            id!(asin) => Builtin::Asin,
            id!(asinh) => Builtin::Asinh,
            id!(atan) => Builtin::Atan,
            id!(atanh) => Builtin::Atanh,
            id!(atan2) => Builtin::Atan2,
            id!(ceil) => Builtin::Ceil,
            id!(clamp) => Builtin::Clamp,
            id!(cos) => Builtin::Cos,
            id!(cosh) => Builtin::Cosh,
            id!(cross) => Builtin::Cross,
            id!(degrees) => Builtin::Degrees,
            id!(distance) => Builtin::Distance,
            id!(dot) => Builtin::Dot,
            id!(exp) => Builtin::Exp,
            id!(exp2) => Builtin::Exp2,
            id!(floor) => Builtin::Floor,
            id!(fma) => Builtin::Fma,
            id!(fract) => Builtin::Fract,
            id!(inverse) => Builtin::Inverse,
            id!(inverseSqrt) => Builtin::InverseSqrt,
            id!(length) => Builtin::Length,
            id!(log) => Builtin::Log,
            id!(log2) => Builtin::Log2,
            id!(max) => Builtin::Max,
            id!(min) => Builtin::Min,
            id!(mix) => Builtin::Mix,
            id!(normalize) => Builtin::Normalize,
            id!(pow) => Builtin::Pow,
            id!(radians) => Builtin::Radians,
            id!(round) => Builtin::Round,
            id!(sign) => Builtin::Sign,
            id!(sin) => Builtin::Sin,
            id!(sinh) => Builtin::Sinh,
            id!(smoothstep) => Builtin::Smoothstep,
            id!(sqrt) => Builtin::Sqrt,
            id!(step) => Builtin::Step,
            id!(tan) => Builtin::Tan,
            id!(tanh) => Builtin::Tanh,
            id!(trunc) => Builtin::Trunc,
            id!(dFdx) => Builtin::Dpdx,
            id!(dFdy) => Builtin::Dpdy,
            id!(unpack2f16) => Builtin::Unpack2f16,
            id!(unpack4u8) => Builtin::Unpack4u8,
            id!(unpack_half2) => Builtin::Unpack2x16Float,
            id!(global_id) => Builtin::GlobalId,
            id!(local_id) => Builtin::LocalId,
            id!(group_id) => Builtin::GroupId,
            id!(group_count) => Builtin::GroupCount,
            id!(local_index) => Builtin::LocalIndex,
            id!(subgroup_size) => Builtin::SubgroupSize,
            id!(subgroup_lane) => Builtin::SubgroupLane,
            id!(subgroup_id) => Builtin::SubgroupId,
            id!(barrier) => Builtin::Barrier,
            id!(workgroup_barrier) => Builtin::WorkgroupBarrier,
            id!(subgroup_add) => Builtin::SubgroupAdd,
            id!(subgroup_min) => Builtin::SubgroupMin,
            id!(subgroup_max) => Builtin::SubgroupMax,
            id!(subgroup_shuffle) => Builtin::SubgroupShuffle,
            id!(subgroup_shuffle_xor) => Builtin::SubgroupShuffleXor,
            id!(subgroup_first) => Builtin::SubgroupFirst,
            id!(pack_half2) => Builtin::PackHalf2,
            id!(extract_bits) => Builtin::ExtractBits,
            id!(dot4_u8) => Builtin::Dot4U8,
            id!(atomic_add) => Builtin::AtomicAdd,
            id!(atomic_sub) => Builtin::AtomicSub,
            id!(atomic_min) => Builtin::AtomicMin,
            id!(atomic_max) => Builtin::AtomicMax,
            id!(atomic_and) => Builtin::AtomicAnd,
            id!(atomic_or) => Builtin::AtomicOr,
            id!(atomic_xor) => Builtin::AtomicXor,
            id!(atomic_load) => Builtin::AtomicLoad,
            id!(atomic_store) => Builtin::AtomicStore,
            id!(storage_texture_read) => Builtin::StorageTextureRead,
            id!(coopmat_load) => Builtin::CooperativeLoad,
            id!(coopmat_store) => Builtin::CooperativeStore,
            id!(coopmat_mul_add) => Builtin::CooperativeMulAdd,
            id!(coopmat_len) => Builtin::CooperativeLen,
            id!(coopmat_get) => Builtin::CooperativeGet,
            id!(coopmat_set) => Builtin::CooperativeSet,
            id!(coopmat_row_of) => Builtin::CooperativeRowOf,
            id!(coopmat_col_of) => Builtin::CooperativeColOf,
            id!(coopmat_row_max) => Builtin::CooperativeRowMax,
            id!(coopmat_row_sum) => Builtin::CooperativeRowSum,
            id!(coopmat_row_scale) => Builtin::CooperativeRowScale,
            id!(coopmat_repack_c_to_a) => Builtin::CooperativeRepackCToA,
            id!(coopmat_mul_add_scaled) => Builtin::CooperativeMulAddScaled,
            id!(coopmat_scale) => Builtin::CooperativeScale,
            id!(erf) => Builtin::Erf,
            id!(isnan) => Builtin::IsNan,
            id!(isinf) => Builtin::IsInf,
            id!(popcount) => Builtin::PopCount,
            id!(clz) => Builtin::Clz,
            id!(bitreverse) => Builtin::BitReverse,
            id!(byte_perm) => Builtin::BytePerm,
            id!(mul_hi) => Builtin::MulHi,
            id!(dot4_i8) => Builtin::Dot4I8,
            id!(dot4_u8_i8) => Builtin::Dot4U8I8,
            id!(f32_to_bf16_rn) => Builtin::F32ToBf16Rn,
            id!(f32_to_bf16_trunc) => Builtin::F32ToBf16Trunc,
            id!(pack_bf16x2) => Builtin::PackBf16x2,
            id!(unpack_bf16x2) => Builtin::UnpackBf16x2,
            id!(unpack_f8e4m3x2) => Builtin::UnpackF8E4M3x2,
            id!(pack_f8e4m3x2) => Builtin::PackF8E4M3x2,
            id!(unpack_f4e2m1x2) => Builtin::UnpackF4E2M1x2,
            id!(pack_f4e2m1x2) => Builtin::PackF4E2M1x2,
            id!(subgroup_shuffle_down) => Builtin::SubgroupShuffleDown,
            id!(subgroup_shuffle_up) => Builtin::SubgroupShuffleUp,
            id!(subgroup_ballot) => Builtin::SubgroupBallot,
            id!(subgroup_any) => Builtin::SubgroupAny,
            id!(subgroup_all) => Builtin::SubgroupAll,
            id!(subgroup_barrier) => Builtin::SubgroupBarrier,
            id!(atomic_cas) => Builtin::AtomicCas,
            id!(atomic_exch) => Builtin::AtomicExch,
            id!(async_copy_16) => Builtin::AsyncCopy16,
            id!(async_copy_8) => Builtin::AsyncCopy8,
            id!(async_commit) => Builtin::AsyncCommit,
            id!(async_wait) => Builtin::AsyncWait,
            id!(async_wait_all) => Builtin::AsyncWaitAll,
            _ => return None,
        })
    }
}

#[relax_api(plain)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PassMatrix {
    CameraProjection,
    CameraView,
    DepthProjection,
    DepthView,
    CameraInv,
}

#[relax_api(plain)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SampleKind {
    /// Implicit lod (`sample`, `sample_repeat`, `sample_nearest` without a
    /// lod).
    Implicit,
    /// Explicit lod in `lod`.
    Lod,
    /// Implicit lod with an additive bias in `lod`.
    Bias,
    /// Explicit gradients in `dx`, `dy`.
    Grad,
    /// A depth comparison at lod 0 against `reference`.
    CompareLevel0,
    /// A video (external) texture.
    Video,
}

#[relax_api(plain)]
#[derive(Clone, Debug)]
pub struct IrSample {
    pub tex: ExprId,
    pub tex_type: TextureType,
    pub sampler: u32,
    pub kind: SampleKind,
    /// `sample_nearest` / `sample_repeat` / `sample` / `sample_lod` ... as
    /// written (the Rust shader backend keeps the sampler state in the call).
    pub method: LiveId,
    pub coord: ExprId,
    pub lod: ExprId,
    pub dx: ExprId,
    pub dy: ExprId,
    pub reference: ExprId,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Lit(IrLit),
    Local(LocalId),
    Param(u32),
    Global(GlobalId),
    Field(ExprId, u32),
    /// Components (x=0..w=3) and their count.
    Swizzle(ExprId, [u8; 4], u8),
    Index(ExprId, ExprId),
    /// The value behind an `inout` (pointer) param.
    Deref(ExprId),
    Unary(UnOp, ExprId),
    Binary(BinOp, ExprId, ExprId),
    /// A numeric conversion to the node's type (same shape).
    Convert(ExprId),
    Bitcast(ExprId),
    /// A vector, matrix, struct or array built from its arguments (a single
    /// scalar argument of a vector splats).
    Construct(Vec<ExprId>),
    Call(FuncId, Vec<ExprId>),
    Builtin(Builtin, Vec<ExprId>),
    /// A place passed to an `inout` param.
    AddrOf(ExprId),
    Select(ExprId, ExprId, ExprId),
    Sample(Box<IrSample>),
    TexSize(ExprId),
    /// `textureLoad(tex, coord, layer, lod)` of an integer coordinate
    /// (layer NO_EXPR outside array textures).
    TexLoad(ExprId, ExprId, ExprId, ExprId),
    PassMatrix(PassMatrix),
    InstanceIndex,
    /// GL: word `slot` of this instance's record as f32 bits, from the
    /// instance data texture (records past the vertex attributes).
    InstanceTexWord(u32),
    DepthClip(ExprId, ExprId, ExprId),
    /// An entry point's input / output (entry functions only).
    EntryIn(u32),
    EntryOut(u32),
    /// Statement-only value (an assignment or a discard already emitted).
    Nop,
    /// A range `start..end` while a `for` collects it.
    Range(ExprId, ExprId),
    Error,
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub ty: TyId,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    /// A local's declaration with its initial value.
    Local(LocalId, ExprId),
    Assign(ExprId, ExprId),
    CompoundAssign(ExprId, BinOp, ExprId),
    Expr(ExprId),
    If(ExprId, Vec<Stmt>, Vec<Stmt>),
    /// `for var in start..end` over u32 (start and end evaluated once).
    For(LocalId, ExprId, ExprId, Vec<Stmt>),
    Loop(Vec<Stmt>),
    Break,
    Continue,
    Return(ExprId),
    Discard,
}

#[relax_api(plain)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LocalKind {
    /// A `let` / `var` of the source (by name and shadow).
    User,
    /// An if/else value.
    Phi,
    /// A loop guard counter.
    Guard,
    /// A runtime loop bound evaluated once.
    LoopEnd,
    /// Entry code.
    Temp,
}

#[relax_api(plain)]
#[derive(Clone, Debug)]
pub struct IrLocal {
    pub name: LiveId,
    pub shadow: u32,
    pub index: u32,
    pub ty: TyId,
    pub mutable: bool,
    pub kind: LocalKind,
}

#[relax_api(plain)]
#[derive(Clone, Debug)]
pub struct IrParam {
    pub name: LiveId,
    pub shadow: u32,
    pub ty: TyId,
    /// A pod method's `self`: passed by reference.
    pub inout: bool,
}

#[relax_api(plain)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IrBuiltinIo {
    Position,
    VertexIndex,
    InstanceIndex,
    ViewIndex,
    FrontFacing,
    PointSize,
    PointCoord,
    FragDepth,
    /// FragDepth with the promise depth >= the rasterised depth (conservative).
    FragDepthGreater,
    /// FragDepth with the promise depth <= the rasterised depth (conservative).
    FragDepthLess,
}

#[relax_api(plain)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
pub enum IrInterp {
    #[default]
    Perspective,
    Flat,
    Linear,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IrIoBinding {
    Builtin(IrBuiltinIo),
    Location(u32),
}

#[derive(Clone, Debug)]
pub struct IrEntryIo {
    pub name: String,
    pub ty: TyId,
    pub binding: IrIoBinding,
}

#[relax_api(plain)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IrStage {
    Vertex,
    Fragment,
    Compute,
}

#[derive(Clone, Debug)]
pub struct IrEntry {
    pub stage: IrStage,
    pub inputs: Vec<IrEntryIo>,
    pub outputs: Vec<IrEntryIo>,
}

#[derive(Clone, Debug)]
pub struct IrFunction {
    /// The emitted name's base (`io_vertex`, `Sdf2d_box`, `scope0_premul`,
    /// `_f1...` for an overload), as the text compiler names it.
    pub name: String,
    pub key_name: LiveId,
    pub overload: usize,
    pub fnobj: ShaderFnId,
    pub arg_pods: Vec<ShaderTypeId>,
    pub params: Vec<IrParam>,
    pub ret: TyId,
    pub ret_pod: ShaderTypeId,
    pub locals: Vec<IrLocal>,
    pub exprs: Vec<Expr>,
    pub body: Vec<Stmt>,
    pub cost: u64,
    pub entry: Option<IrEntry>,
}

impl IrFunction {
    pub fn new(name: String, ret: TyId) -> IrFunction {
        IrFunction {
            name,
            key_name: LiveId(0),
            overload: 0,
            fnobj: ShaderFnId::default(),
            arg_pods: Vec::new(),
            params: Vec::new(),
            ret,
            ret_pod: ShaderTypeId::VOID,
            locals: Vec::new(),
            exprs: Vec::new(),
            body: Vec::new(),
            cost: 0,
            entry: None,
        }
    }

    pub fn expr(&mut self, kind: ExprKind, ty: TyId) -> ExprId {
        self.exprs.push(Expr { kind, ty });
        (self.exprs.len() - 1) as ExprId
    }

    /// Whether `e` is a zero that needs no run of the program: a literal, or one that bounds and
    /// conversions leave so.
    pub fn is_const_zero(&self, e: ExprId) -> bool {
        self.const_number(e, 8) == Some(0.0)
    }

    fn const_number(&self, e: ExprId, depth: u32) -> Option<f64> {
        let depth = depth.checked_sub(1)?;
        match &self.exprs.get(e as usize)?.kind {
            // The backends' `min` and `max` differ on a NaN.
            ExprKind::Lit(lit) => Some(match *lit {
                IrLit::F32(v) => v as f64,
                IrLit::I32(v) => v as f64,
                IrLit::U32(v) => v as f64,
                IrLit::AbstractInt(v) => v as f64,
                IrLit::AbstractFloat(v) => v,
                _ => return None,
            }).filter(|v| v.is_finite()),
            // Zero converts to zero. Another value can change on the way.
            ExprKind::Convert(a) => self.const_number(*a, depth).filter(|v| *v == 0.0),
            ExprKind::Builtin(Builtin::Min, args) if args.len() == 2 => Some(self.const_number(args[0], depth)?.min(self.const_number(args[1], depth)?)),
            ExprKind::Builtin(Builtin::Max, args) if args.len() == 2 => Some(self.const_number(args[0], depth)?.max(self.const_number(args[1], depth)?)),
            _ => None,
        }
    }

    pub fn local(&mut self, name: LiveId, shadow: u32, ty: TyId, mutable: bool, kind: LocalKind) -> LocalId {
        let index = self.locals.len() as u32;
        self.locals.push(IrLocal { name, shadow, index, ty, mutable, kind });
        index
    }

    pub fn ty_of(&self, e: ExprId) -> TyId {
        self.exprs[e as usize].ty
    }

    /// Expressions safe to evaluate even when a scalar logical guard skips them,
    /// so a logical op keeps its plain (eager, branch-free) form: arithmetic,
    /// comparisons, math builtins, uniform reads and filtered samples. What can
    /// fault or has effects is guarded: an indexed read, a texel fetch, a call,
    /// an atomic, barrier or cross-lane op, an integer division by a variable.
    pub fn trivially_pure(&self, e: ExprId) -> bool {
        let pure = |e: ExprId| e == NO_EXPR || self.trivially_pure(e);
        match &self.exprs[e as usize].kind {
            ExprKind::Lit(_) | ExprKind::Local(_) | ExprKind::Param(_) | ExprKind::Global(_)
            | ExprKind::PassMatrix(_) | ExprKind::InstanceIndex | ExprKind::InstanceTexWord(_)
            | ExprKind::EntryIn(_) | ExprKind::EntryOut(_) => true,
            ExprKind::Field(a, _) | ExprKind::Swizzle(a, _, _) | ExprKind::Deref(a) | ExprKind::TexSize(a)
            | ExprKind::Unary(_, a) | ExprKind::Convert(a) | ExprKind::Bitcast(a) => pure(*a),
            ExprKind::Binary(BinOp::Div | BinOp::Rem, a, b) => pure(*a) && pure(*b) && self.defined_divisor(*b),
            ExprKind::Binary(_, a, b) => pure(*a) && pure(*b),
            ExprKind::Select(a, b, c) | ExprKind::DepthClip(a, b, c) => pure(*a) && pure(*b) && pure(*c),
            ExprKind::Construct(args) => args.iter().all(|a| pure(*a)),
            ExprKind::Builtin(op, args) => op.speculatable() && args.iter().all(|a| pure(*a)),
            // A sampler clamps or wraps; implicit derivatives also want it outside divergent flow.
            ExprKind::Sample(s) => [s.coord, s.lod, s.dx, s.dy, s.reference].into_iter().all(pure),
            _ => false,
        }
    }

    /// A divisor no value of which makes the division undefined: a float, or a nonzero literal.
    fn defined_divisor(&self, b: ExprId) -> bool {
        let ex = &self.exprs[b as usize];
        matches!(ex.ty, TY_F32 | TY_F16 | TY_BF16 | TY_AFLOAT) || match ex.kind {
            ExprKind::Lit(IrLit::I32(v)) => v != 0,
            ExprKind::Lit(IrLit::U32(v)) => v != 0,
            ExprKind::Lit(IrLit::I8(v)) => v != 0,
            ExprKind::Lit(IrLit::U8(v)) => v != 0,
            ExprKind::Lit(IrLit::I16(v)) => v != 0,
            ExprKind::Lit(IrLit::U16(v)) => v != 0,
            ExprKind::Lit(IrLit::I64(v)) => v != 0,
            ExprKind::Lit(IrLit::U64(v)) => v != 0,
            ExprKind::Lit(IrLit::AbstractInt(v)) => v != 0,
            ExprKind::Lit(IrLit::F32(_) | IrLit::F16(_) | IrLit::BF16(_) | IrLit::AbstractFloat(_)) => true,
            _ => false,
        }
    }

    pub fn needs_short_circuit(&self, e: ExprId) -> bool {
        matches!(self.exprs[e as usize], Expr { ty: TY_BOOL, kind: ExprKind::Binary(BinOp::LogicAnd | BinOp::LogicOr, _, b) } if !self.trivially_pure(b))
    }
}

/// A shader as IR: its types, globals and functions. Built by the lowering
/// (shader_lower*.rs) and the draw entry builder (shader_ir_draw.rs).
#[derive(Clone, Debug)]
pub struct IrModule {
    pub types: Vec<IrTy>,
    ty_map: HashMap<IrTy, TyId>,
    pub structs: Vec<IrStruct>,
    pod_map: HashMap<ShaderTypeId, TyId>,
    pub globals: Vec<IrGlobal>,
    pub functions: Vec<IrFunction>,
    /// A compute kernel's workgroup size (x, y, z).
    pub workgroup: [u32; 3],
    pub min_blocks_per_sm: u32,
    /// `precise_math: true`: float arithmetic keeps its written order and
    /// rounding (no fma contraction, no reassociation, IEEE division and
    /// sqrt where the backend offers them), so a kernel can match a CPU
    /// reference bit for bit.
    pub precise: bool,
    /// When true, Metal emits dynamic `sampler _s{i} [[sampler({i})]]` parameters
    /// instead of `constexpr sampler _s{i}(...)` declarations.
    pub dynamic_samplers: bool,
    /// Integer sampled texture declarations, including views used only in queries.
    pub integer_textures: HashMap<GlobalId, IrScalar>,
    /// Per-varying location interpolation overrides (defaults to `IrInterp::Perspective`).
    pub location_interp: HashMap<u32, IrInterp>,
}

pub const TY_VOID: TyId = 0;
pub const TY_BOOL: TyId = 1;
pub const TY_F32: TyId = 2;
pub const TY_F16: TyId = 3;
pub const TY_I32: TyId = 4;
pub const TY_U32: TyId = 5;
pub const TY_AINT: TyId = 6;
pub const TY_AFLOAT: TyId = 7;
pub const TY_BF16: TyId = 8;
pub const TY_I8: TyId = 9;
pub const TY_U8: TyId = 10;
pub const TY_I16: TyId = 11;
pub const TY_U16: TyId = 12;
pub const TY_I64: TyId = 13;
pub const TY_U64: TyId = 14;

impl Default for IrModule {
    fn default() -> IrModule {
        IrModule::new()
    }
}

impl IrModule {
    pub fn new() -> IrModule {
        let mut m = IrModule {
            types: Vec::new(),
            ty_map: HashMap::new(),
            structs: Vec::new(),
            pod_map: HashMap::new(),
            globals: Vec::new(),
            functions: Vec::new(),
            workgroup: [1, 1, 1],
            min_blocks_per_sm: 0,
            precise: false,
            dynamic_samplers: false,
            integer_textures: HashMap::new(),
            location_interp: HashMap::new(),
        };
        m.ty(IrTy::Void);
        m.ty(IrTy::Scalar(IrScalar::Bool));
        m.ty(IrTy::Scalar(IrScalar::F32));
        m.ty(IrTy::Scalar(IrScalar::F16));
        m.ty(IrTy::Scalar(IrScalar::I32));
        m.ty(IrTy::Scalar(IrScalar::U32));
        m.ty(IrTy::AbstractInt);
        m.ty(IrTy::AbstractFloat);
        m.ty(IrTy::Scalar(IrScalar::BF16));
        m.ty(IrTy::Scalar(IrScalar::I8));
        m.ty(IrTy::Scalar(IrScalar::U8));
        m.ty(IrTy::Scalar(IrScalar::I16));
        m.ty(IrTy::Scalar(IrScalar::U16));
        m.ty(IrTy::Scalar(IrScalar::I64));
        m.ty(IrTy::Scalar(IrScalar::U64));
        m
    }

    pub fn set_location_interp(&mut self, location: u32, interp: IrInterp) {
        if interp == IrInterp::Perspective {
            self.location_interp.remove(&location);
        } else {
            self.location_interp.insert(location, interp);
        }
    }

    pub fn io_interp(&self, io: &IrEntryIo) -> IrInterp {
        match io.binding {
            IrIoBinding::Location(loc) => self.location_interp.get(&loc).copied().unwrap_or(IrInterp::Perspective),
            IrIoBinding::Builtin(_) => IrInterp::Perspective,
        }
    }

    pub fn ty(&mut self, ty: IrTy) -> TyId {
        if let Some(id) = self.ty_map.get(&ty) {
            return *id;
        }
        let id = self.types.len() as TyId;
        self.types.push(ty.clone());
        self.ty_map.insert(ty, id);
        id
    }

    pub fn get(&self, ty: TyId) -> &IrTy {
        &self.types[ty as usize]
    }

    pub fn scalar_ty(&mut self, s: IrScalar) -> TyId {
        s.ty_id()
    }

    pub fn vec_ty(&mut self, n: u8, s: IrScalar) -> TyId {
        if n == 1 {
            return self.scalar_ty(s);
        }
        self.ty(IrTy::Vec(n, s))
    }

    /// The scalar of a scalar, vector or matrix type.
    pub fn scalar_of(&self, ty: TyId) -> Option<IrScalar> {
        match self.get(ty) {
            IrTy::Scalar(s) | IrTy::Vec(_, s) => Some(*s),
            IrTy::Mat(..) => Some(IrScalar::F32),
            _ => None,
        }
    }

    /// Lanes of a scalar (1) or vector type, 0 for anything else.
    pub fn lanes(&self, ty: TyId) -> u32 {
        match self.get(ty) {
            IrTy::Scalar(_) => 1,
            IrTy::Vec(n, _) => *n as u32,
            _ => 0,
        }
    }

    /// The same shape with another scalar.
    pub fn with_scalar(&mut self, ty: TyId, s: IrScalar) -> TyId {
        match self.get(ty).clone() {
            IrTy::Vec(n, _) => self.ty(IrTy::Vec(n, s)),
            _ => self.scalar_ty(s),
        }
    }

    pub fn is_abstract(&self, ty: TyId) -> bool {
        ty == TY_AINT || ty == TY_AFLOAT
    }

    /// The IR type of a pod type. Compact fetch formats are their logical
    /// vec2f / vec4f; a struct is registered with its fields.
    pub fn pod_ty(&mut self, heap: &impl ShaderTypes, pod: ShaderTypeId) -> TyId {
        if let Some(t) = self.pod_map.get(&pod) {
            return *t;
        }
        let data = heap.type_data(pod).clone();
        let inline = ShaderTypeInline { id: pod, data };
        let t = self.pod_inline_ty(heap, &inline);
        self.pod_map.insert(pod, t);
        t
    }

    pub fn pod_inline_ty(&mut self, heap: &impl ShaderTypes, ty: &ShaderTypeInline) -> TyId {
        use crate::shader_schema::ShaderVec as V;
        match &ty.data.ty {
            ShaderTypeKind::Void => TY_VOID,
            ShaderTypeKind::F32 => TY_F32,
            ShaderTypeKind::F16 => TY_F16,
            ShaderTypeKind::BF16 => TY_BF16,
            ShaderTypeKind::I8 => TY_I8,
            ShaderTypeKind::U8 => TY_U8,
            ShaderTypeKind::I16 => TY_I16,
            ShaderTypeKind::U16 => TY_U16,
            ShaderTypeKind::I64 => TY_I64,
            ShaderTypeKind::U64 => TY_U64,
            ShaderTypeKind::U32 | ShaderTypeKind::AtomicU32 => TY_U32,
            ShaderTypeKind::I32 | ShaderTypeKind::AtomicI32 => TY_I32,
            ShaderTypeKind::Bool => TY_BOOL,
            ShaderTypeKind::Vec(v) => {
                let (n, s) = match v {
                    V::Vec2f => (2, IrScalar::F32),
                    V::Vec3f => (3, IrScalar::F32),
                    V::Vec4f => (4, IrScalar::F32),
                    V::Vec2h => (2, IrScalar::F16),
                    V::Vec3h => (3, IrScalar::F16),
                    V::Vec4h => (4, IrScalar::F16),
                    V::Vec2u => (2, IrScalar::U32),
                    V::Vec3u => (3, IrScalar::U32),
                    V::Vec4u => (4, IrScalar::U32),
                    V::Vec2i => (2, IrScalar::I32),
                    V::Vec3i => (3, IrScalar::I32),
                    V::Vec4i => (4, IrScalar::I32),
                    V::Vec2b => (2, IrScalar::Bool),
                    V::Vec3b => (3, IrScalar::Bool),
                    V::Vec4b => (4, IrScalar::Bool),
                };
                self.ty(IrTy::Vec(n, s))
            }
            ShaderTypeKind::Mat(m) => {
                use crate::shader_schema::ShaderMat as M;
                let (c, r) = match m {
                    M::Mat2x2f => (2, 2),
                    M::Mat2x3f => (2, 3),
                    M::Mat2x4f => (2, 4),
                    M::Mat3x2f => (3, 2),
                    M::Mat3x3f => (3, 3),
                    M::Mat3x4f => (3, 4),
                    M::Mat4x2f => (4, 2),
                    M::Mat4x3f => (4, 3),
                    M::Mat4x4f => (4, 4),
                };
                self.ty(IrTy::Mat(c, r))
            }
            ShaderTypeKind::Packed(p) => {
                let n = if p.is_vec4() { 4 } else { 2 };
                self.ty(IrTy::Vec(n, IrScalar::F32))
            }
            ShaderTypeKind::FixedArray { ty: inner, len, .. } => {
                let e = self.pod_inline_ty(heap, inner);
                self.ty(IrTy::Array(e, *len as u32))
            }
            ShaderTypeKind::VariableArray { ty: inner, .. } => {
                let e = self.pod_inline_ty(heap, inner);
                self.ty(IrTy::Array(e, 0))
            }
            ShaderTypeKind::Struct { fields, .. } => {
                if let Some(t) = self.pod_map.get(&ty.id) {
                    return *t;
                }
                let index = self.structs.len() as u32;
                self.structs.push(IrStruct {
                    name: ty.data.name.unwrap_or(LiveId(0)),
                    synth: None,
                    pod: ty.id,
                    fields: Vec::new(),
                });
                let t = self.ty(IrTy::Struct(index));
                self.pod_map.insert(ty.id, t);
                let mut out = Vec::new();
                for f in fields {
                    let ft = self.pod_inline_ty(heap, &f.ty);
                    out.push(IrField { name: f.name, ty: ft });
                }
                self.structs[index as usize].fields = out;
                t
            }
            // Enums and the builder markers have no shader type.
            _ => TY_VOID,
        }
    }

    /// The struct's name may be set on the heap after it was registered
    /// (a uniform's type takes the uniform's name): refresh them.
    pub fn refresh_struct_names(&mut self, heap: &impl ShaderTypes) {
        for s in &mut self.structs {
            if s.pod == ShaderTypeId::VOID {
                continue;
            }
            if let Some(name) = heap.type_data(s.pod).name {
                s.name = name;
            }
        }
    }

    /// A struct the compiler makes (uniform blocks), not from a pod type.
    pub fn synthetic_struct(&mut self, name: &'static str, fields: Vec<IrField>) -> TyId {
        let index = self.structs.len() as u32;
        self.structs.push(IrStruct { name: LiveId(0), synth: Some(name), pod: ShaderTypeId::VOID, fields });
        self.ty(IrTy::Struct(index))
    }

    pub fn global(&mut self, kind: IrGlobalKind, name: LiveId, ty: TyId) -> GlobalId {
        for (i, g) in self.globals.iter().enumerate() {
            if g.kind == kind && g.name == name {
                return i as GlobalId;
            }
        }
        self.globals.push(IrGlobal { kind, name, ty, binding: None });
        (self.globals.len() - 1) as GlobalId
    }

    /// Remove unused globals and update references. Returns the new indices
    /// for the caller's binding tables. No removed global may be live.
    pub fn retain_globals(&mut self, mut keep: impl FnMut(GlobalId, &IrGlobal) -> bool) -> Vec<Option<GlobalId>> {
        let mut remap = Vec::with_capacity(self.globals.len());
        let mut next = 0;
        self.globals.retain(|global| {
            let retained = keep(remap.len() as GlobalId, global);
            remap.push(retained.then_some(next));
            next += u32::from(retained);
            retained
        });
        for expr in self.functions.iter_mut().flat_map(|f| &mut f.exprs) {
            if let ExprKind::Global(g) = expr.kind {
                expr.kind = remap[g as usize].map_or(ExprKind::Nop, ExprKind::Global);
            }
        }
        self.integer_textures = self.integer_textures.drain()
            .filter_map(|(g, scalar)| Some((remap[g as usize]?, scalar))).collect();
        remap
    }

    pub fn find_global(&self, kind: IrGlobalKind, name: LiveId) -> Option<GlobalId> {
        for (i, g) in self.globals.iter().enumerate() {
            if g.kind == kind && g.name == name {
                return Some(i as GlobalId);
            }
        }
        None
    }

    /// The runtime array type and its field index, if inside a storage block.
    pub(crate) fn storage_array(&self, g: GlobalId) -> Option<(TyId, Option<u32>)> {
        let global = self.globals.get(g as usize)?;
        if !matches!(global.kind, IrGlobalKind::Io(IrIo::Storage(_))) { return None }
        let (ty, field) = match self.types.get(global.ty as usize)? {
            IrTy::Struct(s) => {
                let fields = &self.structs.get(*s as usize)?.fields;
                (fields.last()?.ty, Some((fields.len() - 1) as u32))
            }
            _ => (global.ty, None),
        };
        matches!(self.types.get(ty as usize), Some(IrTy::Array(_, 0))).then_some((ty, field))
    }

    /// The buffer queried by an `ArrayLength` builtin. Its array is a place,
    /// never a value to be loaded or copied.
    pub fn array_length_global(&self, f: &IrFunction, args: &[ExprId]) -> Option<GlobalId> {
        let &[arg] = args else { return None };
        let e = f.exprs.get(arg as usize)?;
        let (base, field) = match e.kind {
            ExprKind::Field(base, k) => (f.exprs.get(base as usize)?, Some(k)),
            _ => (e, None),
        };
        let ExprKind::Global(g) = base.kind else { return None };
        (self.storage_array(g)? == (e.ty, field) && self.globals[g as usize].ty == base.ty).then_some(g)
    }

    pub fn function_by_name(&self, name: &str) -> Option<FuncId> {
        for (i, f) in self.functions.iter().enumerate() {
            if f.name == name {
                return Some(i as FuncId);
            }
        }
        None
    }

    /// The functions reachable from `root` (itself included).
    pub fn reachable(&self, root: FuncId) -> Vec<FuncId> {
        let mut seen = vec![false; self.functions.len()];
        let mut order = Vec::new();
        let mut stack = vec![root];
        while let Some(f) = stack.pop() {
            if seen[f as usize] {
                continue;
            }
            seen[f as usize] = true;
            order.push(f);
            let func = &self.functions[f as usize];
            let live = live_exprs(func);
            for (i, e) in func.exprs.iter().enumerate() {
                if !live[i] {
                    continue;
                }
                let callee = match &e.kind {
                    ExprKind::Call(callee, _) => Some(*callee),
                    // the XR depth clip calls its helper (made with a draw's entry points), which
                    // the backends that run it write out as a function of the module
                    ExprKind::DepthClip(..) => self.function_by_name("depth_clip"),
                    _ => None,
                };
                if let Some(callee) = callee.filter(|c| !seen[*c as usize]) {
                    stack.push(callee);
                }
            }
        }
        order
    }

    /// The globals the statements of `funcs` read or write.
    pub fn globals_used(&self, funcs: &[FuncId]) -> Vec<bool> {
        let mut used = vec![false; self.globals.len()];
        for f in funcs {
            let func = &self.functions[*f as usize];
            let live = live_exprs(func);
            for (i, e) in func.exprs.iter().enumerate() {
                if !live[i] {
                    continue;
                }
                if let ExprKind::Global(g) = e.kind {
                    used[g as usize] = true;
                }
            }
        }
        used
    }
}

/// Size and alignment by the host-shareable layout rules (std140/std430 as
/// WGSL defines them for everything the draw path uploads).
pub fn ir_layout(m: &IrModule, ty: TyId) -> (u32, u32) {
    match m.get(ty) {
        IrTy::Scalar(s) => (s.width(), s.width()),
        IrTy::Vec(n, s) => {
            let w = s.width();
            match n {
                2 => (2 * w, 2 * w),
                3 => (3 * w, 4 * w),
                _ => (4 * w, 4 * w),
            }
        }
        IrTy::Mat(c, r) => {
            let col = if *r == 2 { 8 } else { 16 };
            (*c as u32 * col, col)
        }
        IrTy::Array(e, n) => {
            let (size, align) = ir_layout(m, *e);
            (round_up(size, align) * (*n).max(1), align)
        }
        IrTy::Struct(i) => {
            let mut offset = 0u32;
            let mut align = 1u32;
            for f in &m.structs[*i as usize].fields {
                let (sz, al) = ir_layout(m, f.ty);
                offset = round_up(offset, al);
                offset += sz;
                align = align.max(al);
            }
            (round_up(offset.max(1), align), align)
        }
        _ => (4, 4),
    }
}

pub fn ir_array_stride(m: &IrModule, elem: TyId) -> u32 {
    let (es, ea) = ir_layout(m, elem);
    round_up(es, ea)
}

/// Byte offsets of a struct's fields.
pub fn ir_struct_offsets(m: &IrModule, s: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut offset = 0u32;
    for f in &m.structs[s as usize].fields {
        let (sz, al) = ir_layout(m, f.ty);
        offset = round_up(offset, al);
        out.push(offset);
        offset += sz;
    }
    out
}

pub fn round_up(v: u32, align: u32) -> u32 {
    (v + align - 1) / align * align
}

/// The expressions a function's statements reach (the arena also holds
/// values the lowering built and dropped).
pub fn live_exprs(f: &IrFunction) -> Vec<bool> {
    let mut live = vec![false; f.exprs.len()];
    let mut stack = Vec::new();
    live_stmts(&f.body, &mut stack);
    while let Some(e) = stack.pop() {
        if e == NO_EXPR || live[e as usize] {
            continue;
        }
        live[e as usize] = true;
        expr_children(&f.exprs[e as usize].kind, &mut stack);
    }
    live
}

fn live_stmts(stmts: &[Stmt], out: &mut Vec<ExprId>) {
    for s in stmts {
        match s {
            Stmt::Local(_, e) | Stmt::Expr(e) | Stmt::Return(e) => out.push(*e),
            Stmt::Assign(a, b) | Stmt::CompoundAssign(a, _, b) => {
                out.push(*a);
                out.push(*b);
            }
            Stmt::If(c, a, b) => {
                out.push(*c);
                live_stmts(a, out);
                live_stmts(b, out);
            }
            Stmt::For(_, a, b, body) => {
                out.push(*a);
                out.push(*b);
                live_stmts(body, out);
            }
            Stmt::Loop(body) => live_stmts(body, out),
            Stmt::Break | Stmt::Continue | Stmt::Discard => {}
        }
    }
}

/// The sub-expressions of an expression.
pub fn expr_children(kind: &ExprKind, out: &mut Vec<ExprId>) {
    match kind {
        ExprKind::Field(a, _)
        | ExprKind::Swizzle(a, _, _)
        | ExprKind::Deref(a)
        | ExprKind::Unary(_, a)
        | ExprKind::Convert(a)
        | ExprKind::Bitcast(a)
        | ExprKind::AddrOf(a)
        | ExprKind::TexSize(a) => out.push(*a),
        ExprKind::Index(a, b) | ExprKind::Binary(_, a, b) | ExprKind::Range(a, b) => {
            out.push(*a);
            out.push(*b);
        }
        ExprKind::Select(a, b, c) | ExprKind::DepthClip(a, b, c) => {
            out.push(*a);
            out.push(*b);
            out.push(*c);
        }
        ExprKind::TexLoad(a, b, c, d) => {
            out.push(*a);
            out.push(*b);
            out.push(*c);
            out.push(*d);
        }
        ExprKind::Construct(args) | ExprKind::Call(_, args) | ExprKind::Builtin(_, args) => {
            for a in args {
                out.push(*a);
            }
        }
        ExprKind::Sample(s) => {
            out.push(s.tex);
            out.push(s.coord);
            out.push(s.lod);
            out.push(s.dx);
            out.push(s.dy);
            out.push(s.reference);
        }
        _ => {}
    }
}

/// Scalar destinations in a backend uniform block, in 32-bit lanes.
#[derive(Clone)]
pub struct IrUniformLayout { pub size: usize, pub align: usize, pub lanes: Vec<usize> }
fn round(value: usize, align: usize) -> usize { value.div_ceil(align) * align }
pub fn place_uniform(offset: usize, layout: &IrUniformLayout, backend: crate::shader_backend::ShaderBackend) -> usize {
    let offset = round(offset, layout.align);
    if backend == crate::shader_backend::ShaderBackend::Hlsl && layout.size <= 4 && offset % 4 + layout.size > 4 {
        round(offset, 4)
    } else { offset }
}
pub fn ir_uniform_layout(ir: &IrModule, ty: TyId, backend: crate::shader_backend::ShaderBackend) -> IrUniformLayout {
    let std140 = matches!(backend, crate::shader_backend::ShaderBackend::Glsl | crate::shader_backend::ShaderBackend::Hlsl);
    match ir.get(ty) {
        IrTy::Scalar(scalar) => {
            assert_eq!(scalar.width(), 4, "draw uniforms require 32-bit scalar lanes");
            IrUniformLayout { size: 1, align: 1, lanes: vec![0] }
        }
        IrTy::Vec(n, scalar) => {
            assert_eq!(scalar.width(), 4, "draw uniforms require 32-bit vector lanes");
            let n = *n as usize;
            IrUniformLayout { size: if backend == crate::shader_backend::ShaderBackend::Metal && n == 3 { 4 } else { n },
                align: if backend == crate::shader_backend::ShaderBackend::Hlsl { 1 } else if n == 2 { 2 } else { 4 }, lanes: (0..n).collect() }
        }
        IrTy::Mat(columns, rows) => {
            let stride = if std140 || *rows != 2 { 4 } else { 2 };
            IrUniformLayout { size: *columns as usize * stride, align: stride,
                lanes: (0..*columns as usize).flat_map(|column| (0..*rows as usize).map(move |row| column * stride + row)).collect() }
        }
        IrTy::Array(element, count) => {
            assert!(*count > 0, "uniform arrays require a static length");
            let element = ir_uniform_layout(ir, *element, backend);
            let align = if std140 { element.align.max(4) } else { element.align };
            let stride = round(element.size, align);
            IrUniformLayout { size: stride * *count as usize, align,
                lanes: (0..*count as usize).flat_map(|index| element.lanes.iter().map(move |lane| index * stride + lane)).collect() }
        }
        IrTy::Struct(index) => {
            let mut size = 0;
            let mut align = if std140 { 4 } else { 1 };
            let mut lanes = Vec::new();
            for field in &ir.structs[*index as usize].fields {
                let field = ir_uniform_layout(ir, field.ty, backend);
                size = place_uniform(size, &field, backend);
                lanes.extend(field.lanes.iter().map(|lane| size + lane));
                size += field.size;
                align = align.max(field.align);
            }
            IrUniformLayout { size: round(size, align), align, lanes }
        }
        other => panic!("unsupported uniform IR type {other:?}"),
    }
}

#[test]
fn only_finite_literals_prove_a_zero() {
    let mut f = IrFunction::new("main".into(), TY_VOID);
    let mut lit = |v| f.expr(ExprKind::Lit(v), TY_F32);
    let [zero, one] = [0.0, 1.0].map(|v| lit(IrLit::F32(v)));
    let others = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY].map(|v| lit(IrLit::F32(v)));
    let wide = lit(IrLit::AbstractFloat(f64::NAN));
    let mut bound = |op, a, b| {
        let e = f.expr(ExprKind::Builtin(op, vec![a, b]), TY_F32);
        f.is_const_zero(e)
    };
    assert!(bound(Builtin::Min, zero, one) && bound(Builtin::Max, zero, zero) && !bound(Builtin::Max, zero, one));
    for other in others.into_iter().chain([wide]) {
        for op in [Builtin::Min, Builtin::Max] {
            assert!(!bound(op, other, zero) && !bound(op, zero, other));
        }
    }
}
