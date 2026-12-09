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
    Precision,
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

#[derive(Clone, Debug)]
pub struct GlslField {
    pub name: String,
    pub ty: GlslTypeSpec,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct GlslUniformBlock {
    pub block_name: String,
    pub instance_name: Option<String>,
    pub array_len: Option<GlslExpr>,
    pub fields: Vec<GlslField>,
    pub binding: Option<u32>,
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
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlslQualifiers {
    pub storage: GlslStorage,
    pub interp: GlslInterpQual,
    pub is_const: bool,
    pub location: Option<u32>,
    pub binding: Option<u32>,
    pub std140: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlslParamDir {
    In,
    Out,
    InOut,
}

#[derive(Clone, Debug, PartialEq, Eq)]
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
    Struct(String),
}

impl GlslBaseType {
    pub fn from_builtin_name(s: &str) -> Option<Self> {
        Some(match s {
            "void" => Self::Void,
            "bool" => Self::Bool,
            "int" => Self::Int,
            "uint" => Self::Uint,
            "float" => Self::Float,
            "vec2" => Self::Vec(2),
            "vec3" => Self::Vec(3),
            "vec4" => Self::Vec(4),
            "ivec2" => Self::IVec(2),
            "ivec3" => Self::IVec(3),
            "ivec4" => Self::IVec(4),
            "uvec2" => Self::UVec(2),
            "uvec3" => Self::UVec(3),
            "uvec4" => Self::UVec(4),
            "bvec2" => Self::BVec(2),
            "bvec3" => Self::BVec(3),
            "bvec4" => Self::BVec(4),
            "mat2" | "mat2x2" => Self::Mat(2, 2),
            "mat2x3" => Self::Mat(2, 3),
            "mat2x4" => Self::Mat(2, 4),
            "mat3x2" => Self::Mat(3, 2),
            "mat3" | "mat3x3" => Self::Mat(3, 3),
            "mat3x4" => Self::Mat(3, 4),
            "mat4x2" => Self::Mat(4, 2),
            "mat4x3" => Self::Mat(4, 3),
            "mat4" | "mat4x4" => Self::Mat(4, 4),
            "sampler2D" => Self::Sampler2d,
            "samplerCube" => Self::SamplerCube,
            "sampler3D" => Self::Sampler3d,
            "sampler2DArray" => Self::Sampler2dArray,
            "sampler2DShadow" => Self::Sampler2dShadow,
            "samplerCubeShadow" => Self::SamplerCubeShadow,
            "sampler2DArrayShadow" => Self::Sampler2dArrayShadow,
            "isampler2D" => Self::ISampler2d,
            "usampler2D" => Self::USampler2d,
            "isampler3D" => Self::ISampler3d,
            "usampler3D" => Self::USampler3d,
            "isampler2DArray" => Self::ISampler2dArray,
            "usampler2DArray" => Self::USampler2dArray,
            _ => return None,
        })
    }

    pub fn is_sampler(&self) -> bool {
        matches!(
            self,
            Self::Sampler2d
                | Self::SamplerCube
                | Self::Sampler3d
                | Self::Sampler2dArray
                | Self::Sampler2dShadow
                | Self::SamplerCubeShadow
                | Self::Sampler2dArrayShadow
                | Self::ISampler2d
                | Self::USampler2d
                | Self::ISampler3d
                | Self::USampler3d
                | Self::ISampler2dArray
                | Self::USampler2dArray
        )
    }
}

#[derive(Clone, Debug)]
pub struct GlslTypeSpec {
    pub base: GlslBaseType,
    pub array_len: Option<Box<GlslExpr>>,
    pub unsized_array: bool,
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
