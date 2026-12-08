#![forbid(unsafe_code)]

//! AST definitions for WGSL 1.0 (Three.js `WebGPURenderer` TSL + compute shaders).

use crate::glsl_lex::Span;

#[derive(Clone, Debug, Default)]
pub struct WgslAst {
    pub enable_f16: bool,
    pub aliases: Vec<WgslAlias>,
    pub structs: Vec<WgslStructDef>,
    pub consts: Vec<WgslConstDecl>,
    pub overrides: Vec<WgslOverrideDecl>,
    pub globals: Vec<WgslGlobalVar>,
    pub functions: Vec<WgslFnDecl>,
}

#[derive(Clone, Debug)]
pub enum WgslAttr {
    Group(u32),
    Binding(u32),
    Location(u32),
    Builtin(String),
    Interpolate(String, Option<String>),
    Align(u32),
    Size(u32),
    Id(u32),
    Vertex,
    Fragment,
    Compute,
    WorkgroupSize(WgslExpr, Option<WgslExpr>, Option<WgslExpr>),
    Invariant,
    Other(String),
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

#[derive(Clone, Debug)]
pub enum WgslStmt {
    Block(Vec<WgslStmt>),
    Let { name: String, ty: Option<WgslTypeExpr>, init: WgslExpr },
    Const { name: String, ty: Option<WgslTypeExpr>, init: WgslExpr },
    Var { name: String, ty: Option<WgslTypeExpr>, init: Option<WgslExpr> },
    Assign { lhs: WgslExpr, op: WgslAssignOp, rhs: WgslExpr },
    PhonyAssign(WgslExpr),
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
