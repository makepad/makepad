#![forbid(unsafe_code)]

//! AST definitions for WGSL 1.0 (Three.js `WebGPURenderer` TSL + compute shaders).

use std::collections::HashSet;

use makepad_shader::shader_ir::IrScalar;

use crate::glsl_lex::Span;
use crate::wgsl_check::{CheckedWgslStruct, WgslType};

#[derive(Clone, Debug, Default)]
pub struct WgslAst {
    pub enable_f16: bool,
    /// `createShaderModule`: the overrides still take their values from a pipeline.
    pub unspecialized: bool,
    pub aliases: Vec<WgslAlias>,
    pub structs: Vec<WgslStructDef>,
    pub consts: Vec<WgslConstDecl>,
    pub overrides: Vec<WgslOverrideDecl>,
    pub globals: Vec<WgslGlobalVar>,
    pub functions: Vec<WgslFnDecl>,
    /// The conditions of the module-scope `const_assert`s.
    pub asserts: Vec<WgslExpr>,
    /// The calls whose derivatives a diagnostic lets every invocation reach or not.
    pub unchecked: HashSet<Span>,
}

/// Integer byte operations shared by constant evaluation and shader lowering.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Packed4x8 {
    Pack { signed: bool, clamp: bool },
    Unpack { signed: bool },
    Dot { signed: bool },
}

impl Packed4x8 {
    pub(crate) fn builtin(name: &str) -> Option<Self> {
        Some(match name {
            "pack4xI8" => Self::Pack { signed: true, clamp: false },
            "pack4xU8" => Self::Pack { signed: false, clamp: false },
            "pack4xI8Clamp" => Self::Pack { signed: true, clamp: true },
            "pack4xU8Clamp" => Self::Pack { signed: false, clamp: true },
            "unpack4xI8" => Self::Unpack { signed: true },
            "unpack4xU8" => Self::Unpack { signed: false },
            "dot4I8Packed" => Self::Dot { signed: true },
            "dot4U8Packed" => Self::Dot { signed: false },
            _ => return None,
        })
    }

    pub(crate) fn arity(self) -> usize {
        if matches!(self, Self::Dot { .. }) { 2 } else { 1 }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum WgslDepthMode { Less, Greater }

/// The attributes that take one integer const-expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WgslIntAttr { Group, Binding, Location, Align, Size, Id }

#[derive(Clone, Debug)]
pub enum WgslAttr {
    /// An integer attribute as parsed; the checker replaces it with one of the six below.
    Int(WgslIntAttr, WgslExpr),
    Group(u32),
    Binding(u32),
    Location(u32),
    Builtin(String, Option<WgslDepthMode>),
    Interpolate(String, Option<String>),
    Align(u32),
    Size(u32),
    Id(u32),
    Vertex,
    Fragment,
    Compute,
    WorkgroupSize(WgslExpr, Option<WgslExpr>, Option<WgslExpr>),
    Invariant,
    MustUse,
    /// The rule it controls and whether violations of that rule are errors.
    Diagnostic(String, WgslSeverity),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WgslSeverity { Error, Warning, Info, Off }

impl WgslAttr {
    pub(crate) fn builtin_name(&self) -> Option<&str> {
        if let Self::Builtin(name, _) = self { Some(name) } else { None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WgslAddrSpace {
    Function,
    Private,
    Workgroup,
    Uniform,
    Storage { read_write: bool },
    Handle,
}

/// How a shader may access a storage texture's texels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WgslAccess {
    Read,
    Write,
    ReadWrite,
}

#[derive(Clone, Debug)]
pub struct WgslAlias {
    pub name: String,
    pub ty: WgslTypeExpr,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct WgslStructDef {
    pub name: String,
    pub fields: Vec<WgslFieldDecl>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct WgslFieldDecl {
    pub attrs: Vec<WgslAttr>,
    pub name: String,
    pub ty: WgslTypeExpr,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct WgslConstDecl {
    pub name: String,
    pub ty: Option<WgslTypeExpr>,
    pub init: WgslExpr,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct WgslOverrideDecl {
    pub attrs: Vec<WgslAttr>,
    pub name: String,
    pub ty: Option<WgslTypeExpr>,
    pub init: Option<WgslExpr>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct WgslGlobalVar {
    pub attrs: Vec<WgslAttr>,
    pub space: WgslAddrSpace,
    pub name: String,
    pub ty: Option<WgslTypeExpr>,
    pub init: Option<WgslExpr>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct WgslParam {
    pub attrs: Vec<WgslAttr>,
    pub name: String,
    pub ty: WgslTypeExpr,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct WgslFnDecl {
    pub attrs: Vec<WgslAttr>,
    pub name: String,
    pub params: Vec<WgslParam>,
    pub ret_attrs: Vec<WgslAttr>,
    pub ret_ty: Option<WgslTypeExpr>,
    pub body: Vec<WgslStmt>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum WgslTypeExpr {
    Named(String),
    Vec(u8, Box<WgslTypeExpr>),
    Mat(u8, u8, Box<WgslTypeExpr>),
    Array(Box<WgslTypeExpr>, Option<Box<WgslExpr>>),
    Atomic(Box<WgslTypeExpr>),
    Ptr(WgslAddrSpace, Box<WgslTypeExpr>),
    Texture {
        kind: String,
        arg0: Option<Box<WgslTypeExpr>>,
        arg1: Option<String>,
    },
}

pub(super) fn scalar_type(name: &str) -> Option<WgslType> {
    Some(WgslType::Scalar(match name {
        "bool" => IrScalar::Bool,
        "i32" => IrScalar::I32,
        "u32" => IrScalar::U32,
        "f32" => IrScalar::F32,
        "f16" => IrScalar::F16,
        _ => return None,
    }))
}

pub(super) use crate::lex::{matrix_shape, vector_width};

/// The predeclared aliases for vectors and matrices, such as vec3u and mat2x3h.
pub(super) fn predeclared_alias(name: &str) -> Option<WgslType> {
    let (&suffix, head) = name.as_bytes().split_last()?;
    let elem = match suffix {
        b'f' => IrScalar::F32,
        b'h' => IrScalar::F16,
        b'i' => IrScalar::I32,
        b'u' => IrScalar::U32,
        _ => return None,
    };
    if let Some(n) = vector_width(head) {
        Some(WgslType::Vec(n, elem))
    } else if matches!(elem, IrScalar::F16 | IrScalar::F32) {
        let (c, r) = matrix_shape(head)?;
        Some(WgslType::Mat(c, r, elem))
    } else {
        None
    }
}

/// The type expression naming `ty`, when a variable can have that type.
pub(crate) fn type_expr(ty: &WgslType, structs: &[CheckedWgslStruct]) -> Option<WgslTypeExpr> {
    let scalar = |s: IrScalar| {
        Some(WgslTypeExpr::Named(match s {
            IrScalar::Bool => "bool",
            IrScalar::I32 => "i32",
            IrScalar::U32 => "u32",
            IrScalar::F32 => "f32",
            IrScalar::F16 => "f16",
            _ => return None,
        }.into()))
    };
    Some(match ty {
        WgslType::Scalar(s) => scalar(*s)?,
        WgslType::Vec(n, s) => WgslTypeExpr::Vec(*n, Box::new(scalar(*s)?)),
        WgslType::Mat(c, r, s) => WgslTypeExpr::Mat(*c, *r, Box::new(scalar(*s)?)),
        WgslType::Array(e, Some(n)) => {
            let len = WgslExpr { kind: WgslExprKind::AbstractInt(i64::from(*n)), span: Span::default() };
            WgslTypeExpr::Array(Box::new(type_expr(e, structs)?), Some(Box::new(len)))
        }
        WgslType::Struct(i) => WgslTypeExpr::Named(structs[*i].name.clone()),
        _ => return None,
    })
}

#[derive(Clone, Debug)]
pub enum WgslStmt {
    Block(Vec<WgslStmt>),
    Let { name: String, ty: Option<WgslTypeExpr>, init: WgslExpr },
    Const { name: String, ty: Option<WgslTypeExpr>, init: WgslExpr },
    /// `store`: the type it holds, once checked and when known.
    Var { name: String, ty: Option<WgslTypeExpr>, init: Option<WgslExpr>, store: Option<WgslType> },
    Assign { lhs: WgslExpr, op: WgslAssignOp, rhs: WgslExpr },
    PhonyAssign(WgslExpr),
    ConstAssert(WgslExpr),
    IncDec { target: WgslExpr, is_inc: bool },
    Expr(WgslExpr),
    If {
        cond: WgslExpr,
        then_body: Vec<WgslStmt>,
        else_body: Vec<WgslStmt>,
    },
    Switch {
        expr: WgslExpr,
        cases: Vec<WgslSwitchCase>,
    },
    For {
        init: Option<Box<WgslStmt>>,
        cond: Option<WgslExpr>,
        update: Option<Box<WgslStmt>>,
        body: Vec<WgslStmt>,
    },
    While {
        cond: WgslExpr,
        body: Vec<WgslStmt>,
    },
    Loop {
        body: Vec<WgslStmt>,
        continuing: Vec<WgslStmt>,
        break_if: Option<WgslExpr>,
    },
    Break,
    Continue,
    Return(Option<WgslExpr>),
    Discard,
}

#[derive(Clone, Debug)]
pub struct WgslSwitchCase {
    /// Empty selectors => `default`.
    pub selectors: Vec<WgslExpr>,
    pub is_default: bool,
    pub body: Vec<WgslStmt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WgslUnaryOp {
    Neg, Not, BitNot, Deref, AddrOf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WgslBinOp {
    Add, Sub, Mul, Div, Rem,
    Shl, Shr, BitAnd, BitXor, BitOr,
    Lt, Le, Gt, Ge, Eq, Ne,
    And, Or,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WgslAssignOp {
    Assign, Add, Sub, Mul, Div, Rem, BitAnd, BitOr, BitXor, Shl, Shr,
}

#[derive(Clone, Debug)]
pub struct WgslExpr {
    pub kind: WgslExprKind,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum WgslExprKind {
    BoolLit(bool),
    AbstractInt(i64),
    I32Lit(i32),
    U32Lit(u32),
    AbstractFloat(f64),
    F32Lit(f32),
    F16Lit(f32),
    Ident(String),
    Unary(WgslUnaryOp, Box<WgslExpr>),
    Binary(WgslBinOp, Box<WgslExpr>, Box<WgslExpr>),
    Call {
        callee: String,
        args: Vec<WgslExpr>,
    },
    TypeCall {
        ty: WgslTypeExpr,
        args: Vec<WgslExpr>,
    },
    Bitcast {
        ty: WgslTypeExpr,
        arg: Box<WgslExpr>,
    },
    Index(Box<WgslExpr>, Box<WgslExpr>),
    Field(Box<WgslExpr>, String),
}

/// The lanes a swizzle names: all of `xyzw` or all of `rgba`.
pub(crate) fn swizzle_lanes(name: &str) -> Option<([u8; 4], u8)> {
    let b = name.as_bytes();
    if !(1..=4).contains(&b.len()) {
        return None;
    }
    [b"xyzw", b"rgba"].into_iter().find_map(|set| {
        let mut lanes = [0; 4];
        for (lane, c) in lanes.iter_mut().zip(b) {
            *lane = set.iter().position(|s| s == c)? as u8;
        }
        Some((lanes, b.len() as u8))
    })
}
