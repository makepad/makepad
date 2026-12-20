#![forbid(unsafe_code)]

//! GLSL ES 1.00 / 3.00 AST definitions and node/nesting budget guard.

use makepad_web_types::GpuError;

use crate::glsl_lex::Span;

#[derive(Clone, Copy, Debug)]
pub struct AstBudget {
    pub nodes: usize,
    pub max_nodes: usize,
    pub depth: usize,
    pub max_depth: usize,
}

impl AstBudget {
    pub fn new(max_nodes: usize, max_depth: usize) -> Self {
        Self { nodes: 0, max_nodes, depth: 0, max_depth }
    }

    pub fn node(&mut self) -> Result<(), GpuError> {
        self.nodes += 1;
        if self.nodes > self.max_nodes {
            return Err(GpuError::ShaderCompile(format!(
                "shader AST node count exceeds limit ({})",
                self.max_nodes
            )));
        }
        Ok(())
    }

    pub fn enter(&mut self) -> Result<(), GpuError> {
        self.depth += 1;
        if self.depth > self.max_depth {
            return Err(GpuError::ShaderCompile(format!(
                "shader nesting depth exceeds limit ({})",
                self.max_depth
            )));
        }
        Ok(())
    }

    pub fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlslStage {
    Vertex,
    Fragment,
}

#[derive(Clone, Debug)]
pub struct GlslUnit {
    pub decls: Vec<GlslDecl>,
}

#[derive(Clone, Debug)]
pub enum GlslDecl {
    Precision(GlslPrec, GlslBaseType),
    Invariant(String),
    StructDef(GlslStructDef),
    UniformBlock(GlslUniformBlock),
    GlobalVar(GlslVarDecl),
    Function(GlslFunction),
}

#[derive(Clone, Debug)]
pub struct GlslStructDef {
    pub name: String,
    pub fields: Vec<GlslField>,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlslPrec {
    Lowp,
    Mediump,
    Highp,
}

#[derive(Clone, Debug)]
pub struct GlslField {
    pub name: String,
    pub ty: GlslTypeSpec,
    pub prec: Option<GlslPrec>,
    pub is_row_major: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct GlslUniformBlock {
    pub block_name: String,
    pub instance_name: Option<String>,
    pub array_len: Option<GlslExpr>,
    pub fields: Vec<GlslField>,
    pub binding: Option<u32>,
    pub layout_disallowed: bool,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GlslStorage {
    #[default]
    None,
    Uniform,
    Attribute,
    Varying,
    In,
    Out,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GlslInterpQual {
    #[default]
    Smooth,
    Flat,
    NoPerspective,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlslDepthQual {
    Any,
    Greater,
    Less,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlslQualifiers {
    pub storage: GlslStorage,
    pub interp: GlslInterpQual,
    pub depth: Option<GlslDepthQual>,
    pub is_const: bool,
    pub is_invariant: bool,
    pub is_centroid: bool,
    pub is_sample: bool,
    pub has_precision: bool,
    pub prec: Option<GlslPrec>,
    pub location: Option<u32>,
    pub binding: Option<u32>,
    pub std140: bool,
    pub is_row_major: Option<bool>,
    pub layout_disallowed: bool,
    /// A layout identifier this compiler does not know.
    pub layout_unknown: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlslParamDir {
    In,
    Out,
    InOut,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GlslBaseType {
    Void,
    Bool,
    Int,
    Uint,
    Float,
    Vec(u8),
    IVec(u8),
    UVec(u8),
    BVec(u8),
    Mat(u8, u8),
    Sampler2d,
    SamplerCube,
    Sampler3d,
    Sampler2dArray,
    Sampler2dShadow,
    SamplerCubeShadow,
    Sampler2dArrayShadow,
    ISampler2d,
    USampler2d,
    ISampler3d,
    USampler3d,
    ISampler2dArray,
    USampler2dArray,
    ISamplerCube,
    USamplerCube,
    Struct(String),
}

impl GlslBaseType {
    pub fn from_builtin_name(s: &str) -> Option<Self> {
        if s == "void" { Some(Self::Void) } else { Self::constructor(s, true) }
    }

    /// The lexer and constructor checker must agree on which type names exist in this
    /// version. ES 1.00 reserves sampler3D and sampler2DShadow for extensions.
    pub(crate) fn constructor(s: &str, es3: bool) -> Option<Self> {
        use crate::lex::{matrix_shape, vector_width};

        Some(match s.as_bytes() {
            b"bool" => Self::Bool,
            b"int" => Self::Int,
            b"float" => Self::Float,
            b"uint" if es3 => Self::Uint,
            vector @ [b'v', ..] => Self::Vec(vector_width(vector)?),
            [prefix, vector @ ..] if vector.starts_with(b"vec") => {
                let width = vector_width(vector)?;
                match prefix {
                    b'i' => Self::IVec(width),
                    b'b' => Self::BVec(width),
                    b'u' if es3 => Self::UVec(width),
                    _ => return None,
                }
            }
            [b'm', b'a', b't', n @ b'2'..=b'4'] => Self::Mat(n - b'0', n - b'0'),
            matrix @ [b'm', ..] if es3 => {
                let (columns, rows) = matrix_shape(matrix)?;
                Self::Mat(columns, rows)
            }
            _ => return Self::sampler_constructor(s, es3),
        })
    }

    pub fn is_sampler(&self) -> bool {
        self.sampler_kind().is_some()
    }
}

#[derive(Clone, Debug)]
pub struct GlslTypeSpec {
    pub base: GlslBaseType,
    pub array_len: Option<Box<GlslExpr>>,
    pub unsized_array: bool,
    pub has_precision: bool,
}

impl GlslTypeSpec {
    pub(crate) fn is_array(&self) -> bool {
        self.array_len.is_some() || self.unsized_array
    }
}

#[derive(Clone, Debug)]
pub struct GlslVarDecl {
    pub qualifiers: GlslQualifiers,
    pub ty: GlslTypeSpec,
    pub name: String,
    pub init: Option<GlslExpr>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct GlslParam {
    pub dir: GlslParamDir,
    pub is_const: bool,
    pub ty: GlslTypeSpec,
    pub name: String,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct GlslFunction {
    pub ret: GlslTypeSpec,
    pub name: String,
    pub params: Vec<GlslParam>,
    pub body: Option<Vec<GlslStmt>>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum GlslStmt {
    Block(Vec<GlslStmt>),
    VarDecl(Vec<GlslVarDecl>),
    Expr(GlslExpr),
    Empty,
    /// Default precision for the rest of the enclosing scope.
    Precision(GlslPrec, GlslBaseType),
    If {
        cond: GlslExpr,
        then_br: Box<GlslStmt>,
        else_br: Option<Box<GlslStmt>>,
    },
    For {
        init: Option<Box<GlslStmt>>,
        cond: Option<GlslExpr>,
        step: Option<GlslExpr>,
        body: Box<GlslStmt>,
    },
    While {
        cond: GlslExpr,
        body: Box<GlslStmt>,
    },
    DoWhile {
        body: Box<GlslStmt>,
        cond: GlslExpr,
    },
    Switch {
        expr: GlslExpr,
        cases: Vec<GlslSwitchCase>,
    },
    Break,
    Continue,
    Return(Option<GlslExpr>),
    Discard,
}

#[derive(Clone, Debug)]
pub struct GlslSwitchCase {
    pub label: Option<GlslExpr>, // None => default
    pub stmts: Vec<GlslStmt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlslUnaryOp {
    Neg,
    Pos,
    Not,
    BitNot,
    PreInc,
    PreDec,
    PostInc,
    PostDec,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlslBinOp {
    Add, Sub, Mul, Div, Rem,
    Shl, Shr,
    BitAnd, BitXor, BitOr,
    Lt, Le, Gt, Ge, Eq, Ne,
    And, Or, Xor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlslAssignOp {
    Assign, Add, Sub, Mul, Div, Rem, BitAnd, BitOr, BitXor, Shl, Shr,
}

#[derive(Clone, Debug)]
pub struct GlslExpr {
    pub kind: GlslExprKind,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum GlslExprKind {
    BoolLit(bool),
    IntLit(i64),
    UintLit(u64),
    FloatLit(f64),
    Ident(String),
    Unary(GlslUnaryOp, Box<GlslExpr>),
    Binary(GlslBinOp, Box<GlslExpr>, Box<GlslExpr>),
    Assign(GlslAssignOp, Box<GlslExpr>, Box<GlslExpr>),
    Ternary(Box<GlslExpr>, Box<GlslExpr>, Box<GlslExpr>),
    Comma(Box<GlslExpr>, Box<GlslExpr>),
    Call {
        callee: String,
        args: Vec<GlslExpr>,
    },
    ArrayCtor {
        elem: GlslBaseType,
        len: Option<Box<GlslExpr>>,
        args: Vec<GlslExpr>,
    },
    Index(Box<GlslExpr>, Box<GlslExpr>),
    Field(Box<GlslExpr>, String),
    MethodCall {
        receiver: Box<GlslExpr>,
        method: String,
        args: Vec<GlslExpr>,
    },
}

/// Which expressions take part in an analysis. Loop-index writes concern
/// values, while sampler unrolling must also see array lengths and case labels.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ExprScope { Values, All }

impl ExprScope {
    pub(super) fn any(self, e: &GlslExpr, pred: &mut dyn FnMut(&GlslExpr) -> bool) -> bool {
        if pred(e) {
            return true;
        }
        let mut visit = |e: &GlslExpr| self.any(e, pred);
        match &e.kind {
            GlslExprKind::Unary(_, a) | GlslExprKind::Field(a, _) => visit(a),
            GlslExprKind::Binary(_, a, b)
            | GlslExprKind::Assign(_, a, b)
            | GlslExprKind::Comma(a, b)
            | GlslExprKind::Index(a, b) => visit(a) || visit(b),
            GlslExprKind::Ternary(a, b, c) => visit(a) || visit(b) || visit(c),
            GlslExprKind::Call { args, .. } => args.iter().any(visit),
            GlslExprKind::ArrayCtor { len, args, .. } => {
                self == Self::All && len.as_deref().is_some_and(&mut visit) || args.iter().any(visit)
            }
            GlslExprKind::MethodCall { receiver, args, .. } => visit(receiver) || args.iter().any(visit),
            _ => false,
        }
    }

    pub(super) fn any_in(self, stmt: &GlslStmt, pred: &mut dyn FnMut(&GlslExpr) -> bool) -> bool {
        match stmt {
            GlslStmt::Block(list) => list.iter().any(|s| self.any_in(s, pred)),
            GlslStmt::VarDecl(vars) => vars.iter().filter_map(|v| v.init.as_ref()).any(|e| self.any(e, pred)),
            GlslStmt::Expr(e) | GlslStmt::Return(Some(e)) => self.any(e, pred),
            GlslStmt::If { cond, then_br, else_br } => {
                self.any(cond, pred) || self.any_in(then_br, pred) || else_br.as_deref().is_some_and(|s| self.any_in(s, pred))
            }
            GlslStmt::For { init, cond, step, body } => {
                init.as_deref().is_some_and(|s| self.any_in(s, pred))
                    || cond.iter().chain(step).any(|e| self.any(e, pred))
                    || self.any_in(body, pred)
            }
            GlslStmt::While { cond, body } | GlslStmt::DoWhile { body, cond } => {
                self.any(cond, pred) || self.any_in(body, pred)
            }
            GlslStmt::Switch { expr, cases } => {
                self.any(expr, pred) || cases.iter().any(|case| {
                    self == Self::All && case.label.as_ref().is_some_and(|e| self.any(e, pred))
                        || case.stmts.iter().any(|s| self.any_in(s, pred))
                })
            }
            _ => false,
        }
    }
}

/// Push the same children in shared and mutable walks. Array lengths belong to
/// the type and are handled at the constructor, before its argument values.
macro_rules! push_values {
    ($kind:expr, $work:ident) => {
        match $kind {
            GlslExprKind::Unary(_, a) | GlslExprKind::Field(a, _) => $work.push(a),
            GlslExprKind::Binary(_, a, b)
            | GlslExprKind::Assign(_, a, b)
            | GlslExprKind::Comma(a, b)
            | GlslExprKind::Index(a, b) => {
                $work.push(a);
                $work.push(b);
            }
            GlslExprKind::Ternary(c, t, f) => {
                $work.push(c);
                $work.push(t);
                $work.push(f);
            }
            GlslExprKind::Call { args, .. } | GlslExprKind::ArrayCtor { args, .. } => $work.extend(args),
            GlslExprKind::MethodCall { receiver, args, .. } => {
                $work.push(receiver);
                $work.extend(args);
            }
            _ => {}
        }
    };
}

impl GlslExpr {
    /// The variable an access path starts at.
    pub(super) fn root_ident(&self) -> Option<&str> {
        let mut expr = self;
        while let GlslExprKind::Field(base, _) | GlslExprKind::Index(base, _) = &expr.kind {
            expr = base;
        }
        if let GlslExprKind::Ident(n) = &expr.kind { Some(n) } else { None }
    }

    pub(super) fn push_values<'a>(&'a self, work: &mut Vec<&'a GlslExpr>) {
        push_values!(&self.kind, work);
    }

    pub(super) fn visit_values_mut(&mut self, mut visit: impl FnMut(&mut GlslExprKind)) {
        let mut work = vec![self];
        while let Some(e) = work.pop() {
            visit(&mut e.kind);
            push_values!(&mut e.kind, work);
        }
    }
}

impl Drop for GlslExpr {
    /// Drains nested subexpressions iteratively so long expression chains never overflow the stack.
    fn drop(&mut self) {
        let mut work = Vec::new();
        let take_children = |kind: &mut GlslExprKind, dst: &mut Vec<Box<GlslExpr>>| {
            let empty = GlslExprKind::BoolLit(false);
            match std::mem::replace(kind, empty) {
                GlslExprKind::Unary(_, a) | GlslExprKind::Field(a, _) => dst.push(a),
                GlslExprKind::Binary(_, a, b)
                | GlslExprKind::Assign(_, a, b)
                | GlslExprKind::Comma(a, b)
                | GlslExprKind::Index(a, b) => {
                    dst.push(a);
                    dst.push(b);
                }
                GlslExprKind::Ternary(c, t, f) => {
                    dst.push(c);
                    dst.push(t);
                    dst.push(f);
                }
                GlslExprKind::Call { args, .. } => {
                    for a in args { dst.push(Box::new(a)); }
                }
                GlslExprKind::ArrayCtor { len, args, .. } => {
                    if let Some(l) = len { dst.push(l); }
                    for a in args { dst.push(Box::new(a)); }
                }
                GlslExprKind::MethodCall { receiver, args, .. } => {
                    dst.push(receiver);
                    for a in args { dst.push(Box::new(a)); }
                }
                _ => {}
            }
        };
        take_children(&mut self.kind, &mut work);
        while let Some(mut node) = work.pop() {
            take_children(&mut node.kind, &mut work);
        }
    }
}
