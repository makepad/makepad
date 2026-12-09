//! The arena AST the parser builds and the compiler consumes. Nodes refer to
//! each other by index; the whole arena is dropped once bytecode is emitted.

use crate::atom::Atom;
use crate::bytecode::FuncKind;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExprId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StmtId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FuncNodeId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassNodeId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Pos,
    Not,
    BitNot,
    Typeof,
    Void,
    Delete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
    Eq,
    Neq,
    StrictEq,
    StrictNeq,
    Lt,
    Le,
    Gt,
    Ge,
    Instanceof,
    In,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogOp {
    Nullish,
    And,
    Or,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VarKind {
    Var,
    Let,
    Const,
    /// `using x = e`: a `const` whose value is disposed when its block ends.
    Using,
    AwaitUsing,
}

impl VarKind {
    /// `Some(is_async)` for `using` and `await using`.
    pub fn using(self) -> Option<bool> {
        match self {
            VarKind::Using => Some(false),
            VarKind::AwaitUsing => Some(true),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum PropKind {
    Spread(ExprId),
    CoverInit(Atom,ExprId),
    Method(FuncNodeId),
    Prototype(ExprId),
    Value(ExprId),
    Get(FuncNodeId),
    Set(FuncNodeId),
}

#[derive(Clone, Debug)]
pub struct PropDef {
    pub computed: Option<ExprId>,
    pub key: Atom,
    pub kind: PropKind,
}

#[derive(Clone, Debug)]
pub enum ChainPart {
    Member(Atom), Index(ExprId), Call(Vec<ExprId>),
}

#[derive(Clone, Debug)]
pub enum Expr {
    RegExp(Rc<crate::regexp::CompiledRegExp>),
    Yield(Option<ExprId>,bool),
    Await(ExprId),
    ImportMeta,
    DynamicImport(ExprId, Option<ExprId>, crate::module::ImportPhase),
    PrivateKey(Atom),
    HasPrivate(Atom, ExprId),
    ClassInit(ClassInit),
    Spread(ExprId),
    Template { tag: Option<ExprId>, cooked: Vec<Option<crate::wtf16::LiteralStr>>, raw: Vec<Rc<str>>, values: Vec<ExprId> },
    OptionalChain { base: ExprId, parts: Vec<(bool, ChainPart)> },
    PatternAssign(Box<Pattern>, ExprId),
    LogicalAssign(LogOp, ExprId, ExprId),
    Num(f64),
    /// A BigInt literal: decimal or `0x`/`0o`/`0b` digits.
    BigInt(Rc<str>),
    Str(Rc<str>),
    StrUtf16(Rc<[u16]>),
    Ident(Atom),
    This,
    Null,
    True,
    False,
    NewTarget,
    /// `None` is an elision (a hole).
    Array(Vec<Option<ExprId>>),
    Object(Vec<PropDef>),
    Function(FuncNodeId),
    Class(ClassNodeId),
    Unary(UnOp, ExprId),
    /// `++x`, `x--`: (is increment, is prefix, target).
    Update(bool, bool, ExprId),
    Binary(BinOp, ExprId, ExprId),
    Logical(LogOp, ExprId, ExprId),
    /// `target = value`, or `target op= value`.
    Assign(Option<BinOp>, ExprId, ExprId),
    Cond(ExprId, ExprId, ExprId),
    Call(ExprId, Vec<ExprId>),
    New(ExprId, Vec<ExprId>),
    Member(ExprId, Atom),
    Index(ExprId, ExprId),
    SuperMember(Atom),
    SuperIndex(ExprId),
    SuperCall(Vec<ExprId>),
    Seq(Vec<ExprId>),
}

#[derive(Clone, Debug)]
pub enum ForInit {
    Decl(StmtId),
    Expr(ExprId),
}

#[derive(Clone, Debug)]
pub enum Pattern {
    Name(Atom),
    Target(ExprId),
    Default(Box<Pattern>, ExprId),
    Rest(Box<Pattern>),
    Array(Vec<Option<Pattern>>),
    Object(Vec<(Atom, Option<ExprId>, Pattern)>, Option<Box<Pattern>>),
}

impl Pattern {
    pub fn names(&self, out: &mut Vec<Atom>) {
        match self {
            Pattern::Name(n) => out.push(*n),
            Pattern::Default(p,_) | Pattern::Rest(p) => p.names(out),
            Pattern::Array(items) => { for p in items.iter().flatten() { p.names(out); } }
            Pattern::Object(props,rest) => {
                for (_,_,p) in props { p.names(out); }
                if let Some(p) = rest { p.names(out); }
            }
            Pattern::Target(_) => {}
        }
    }

    pub fn name(&self) -> Option<Atom> { if let Self::Name(n) = self { Some(*n) } else { None } }
}

#[derive(Clone, Debug)]
pub enum ForInHead {
    Pattern(Pattern),
    Decl(VarKind, Pattern),
    /// Annex B §B.3.5: non-strict `for (var ident = init in expr)`.
    VarInit(Atom, ExprId),
    Target(ExprId),
}

#[derive(Clone, Debug)]
pub struct SwitchCase {
    /// `None` is `default:`.
    pub test: Option<ExprId>,
    pub body: Vec<StmtId>,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Empty,
    ExportDefault(ExprId),
    Expr(ExprId),
    VarDecl(VarKind, Vec<(Pattern, Option<ExprId>)>),
    FuncDecl(FuncNodeId),
    ClassDecl(ClassNodeId),
    Return(Option<ExprId>),
    If(ExprId, StmtId, Option<StmtId>),
    Block(Vec<StmtId>),
    For { init: Option<ForInit>, test: Option<ExprId>, update: Option<ExprId>, body: StmtId },
    ForOf { awaiting: bool, head: ForInHead, object: ExprId, body: StmtId },
    ForIn { head: ForInHead, object: ExprId, body: StmtId },
    While(ExprId, StmtId),
    DoWhile(StmtId, ExprId),
    Break(Option<Atom>),
    Continue(Option<Atom>),
    Throw(ExprId),
    Try { block: StmtId, param: Option<Pattern>, handler: Option<StmtId>, finalizer: Option<StmtId> },
    Switch(ExprId, Vec<SwitchCase>),
    Labeled(Atom, StmtId),
    /// `with (object) body` (sloppy code only).
    With(ExprId, StmtId),
}

#[derive(Clone, Debug)]
pub struct FuncNode {
    pub class_initializer: bool,
    pub is_async: bool,
    pub is_generator: bool,
    pub name: Option<Atom>,
    pub params: Vec<Pattern>,
    pub body: Vec<StmtId>,
    pub kind: FuncKind,
    pub strict: bool,
    /// Every `var` name declared anywhere in the body, nested blocks
    /// included, nested functions excluded.
    pub var_names: Vec<Atom>,
    /// The body, or an arrow function inside it, names `arguments`.
    pub uses_arguments: bool,
    pub param_has_direct_eval: bool,
    pub body_has_direct_eval: bool,
    pub captures_receiver: bool,
    /// A derived class without a constructor: forwards its arguments to the
    /// parent constructor.
    pub implicit_super: bool,
    pub line: u32,
}

/// Where a function's source text lives: a span of one of the parse's
/// shared sources, or a text of its own.
#[derive(Clone, Debug)]
pub enum FnSource {
    Span { source: u8, start: u32, end: u32 },
    Text(Rc<str>),
}

impl FuncNode {
    pub fn has_direct_eval(&self) -> bool {
        self.param_has_direct_eval || self.body_has_direct_eval
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberKind {
    Method,
    Get,
    Set,
    Accessor,
}

#[derive(Clone, Debug)]
pub enum ClassInit {
    Brand(Atom),
    Field { key: Atom, computed: Option<Atom>, private: bool, value: Option<ExprId>, init_fn: Option<Atom> },
    Method { key: Atom, saved: Atom, kind: MemberKind },
    Block(Atom),
}

#[derive(Clone, Debug)]
pub struct ClassMember {
    pub private: bool,
    pub saved: Option<Atom>,
    pub saved_set: Option<Atom>,
    pub storage: Option<Atom>,
    pub init_fn: Option<Atom>,
    pub computed: Option<ExprId>,
    pub key: Atom,
    pub is_static: bool,
    pub kind: MemberKind,
    pub func: Option<FuncNodeId>,
    pub setter: Option<FuncNodeId>,
    pub decorators: Vec<ExprId>,
}

#[derive(Clone, Debug)]
pub struct ClassNode {
    pub name: Option<Atom>,
    pub superclass: Option<ExprId>,
    pub ctor: FuncNodeId,
    pub initializers: [Option<FuncNodeId>; 2],
    pub brands: [Option<Atom>; 2],
    pub members: Vec<ClassMember>,
    pub decorators: Vec<ExprId>,
}

pub use crate::module::ImportName as ModuleImportKind;

pub struct ImportSpec {
    pub request: u32,
    pub name: ModuleImportKind,
    pub local: Atom,
}

pub enum ExportSpec {
    Local { local: Atom, name: Atom },
    Indirect { request: u32, import: ModuleImportKind, name: Atom },
    Star(u32),
}

pub struct ParsedModule {
    pub ast: Ast,
    pub root: FuncNodeId,
    pub requests: Vec<Rc<str>>,
    /// The `type` attribute of each request.
    pub request_types: Vec<crate::module::ModuleType>,
    /// The sorted `(key, value)` import attributes of each request.
    pub request_attributes: Vec<Vec<(Rc<str>, Rc<str>)>>,
    /// The evaluation phase (`Evaluation` or `Defer`) of each request.
    pub request_phases: Vec<crate::module::ImportPhase>,
    pub imports: Vec<ImportSpec>,
    pub exports: Vec<ExportSpec>,
}

#[derive(Default)]
pub struct Ast {
    pub exprs: Vec<Expr>,
    pub expr_lines: Vec<u32>,
    pub stmts: Vec<Stmt>,
    pub stmt_lines: Vec<u32>,
    pub funcs: Vec<FuncNode>,
    pub classes: Vec<ClassNode>,
    /// The texts this AST was parsed from: one for a script, the parameter
    /// list and the body for a `Function` constructor call.
    pub sources: Vec<Rc<str>>,
    /// The source span of each function that has one, by function index.
    pub func_spans: Vec<Option<FnSource>>,
    /// How to parse each function again for a deferred compile, by function
    /// index (`lazy.rs`); `None` for one that cannot be.
    pub lazy_parse: Vec<Option<crate::lazy::LazyParse>>,
    /// Expression indices wrapped in parentheses (suppresses `IsIdentifierRef`
    /// and destructuring-literal reinterpretation).
    pub parenthesized: std::collections::HashSet<u32>,
    /// Byte span `start..end`, in the text being parsed, of each callee of a
    /// call, `new` or tagged template, by callee expression index; a call
    /// inside an optional chain is keyed by `chain_callee_key`. A compiled
    /// function names a callee by its span when the text reads as the
    /// "not a function" message would (`compiler/diag.rs`).
    pub callee_spans: crate::fast_hash::FastHashMap<u64, (u32, u32)>,
}

impl Ast {
    /// The `callee_spans` key of the call that is part `part` of the optional
    /// chain over `base` (callee keys stay below `1 << 32`).
    #[inline]
    pub fn chain_callee_key(base: ExprId, part: usize) -> u64 {
        ((base.0 as u64 + 1) << 32) | (part as u64 + 1)
    }

    pub fn add_expr(&mut self, e: Expr, line: u32) -> ExprId {
        self.exprs.push(e);
        self.expr_lines.push(line);
        ExprId(self.exprs.len() as u32 - 1)
    }

    pub fn add_stmt(&mut self, s: Stmt, line: u32) -> StmtId {
        self.stmts.push(s);
        self.stmt_lines.push(line);
        StmtId(self.stmts.len() as u32 - 1)
    }

    pub fn add_func(&mut self, f: FuncNode) -> FuncNodeId {
        self.funcs.push(f);
        FuncNodeId(self.funcs.len() as u32 - 1)
    }

    /// Records that function `id` is bytes `start..end` of source `source`.
    pub fn set_func_span(&mut self, id: FuncNodeId, source: u8, start: usize, end: usize) {
        let at = id.0 as usize;
        if self.func_spans.len() <= at {
            self.func_spans.resize(at + 1, None);
        }
        self.func_spans[at] = Some(FnSource::Span { source, start: start as u32, end: end as u32 });
    }

    pub fn set_lazy_parse(&mut self, id: FuncNodeId, info: crate::lazy::LazyParse) {
        let at = id.0 as usize;
        if self.lazy_parse.len() <= at {
            self.lazy_parse.resize(at + 1, None);
        }
        self.lazy_parse[at] = Some(info);
    }

    pub fn lazy_parse(&self, id: FuncNodeId) -> Option<crate::lazy::LazyParse> {
        self.lazy_parse.get(id.0 as usize).copied().flatten()
    }

    /// Where `Function.prototype.toString` finds the text of function `id`.
    pub fn func_source(&self, id: FuncNodeId) -> Option<FnSource> {
        self.func_spans.get(id.0 as usize).cloned().flatten()
    }

    pub fn add_class(&mut self, c: ClassNode) -> ClassNodeId {
        self.classes.push(c);
        ClassNodeId(self.classes.len() as u32 - 1)
    }

    #[inline]
    pub fn expr(&self, id: ExprId) -> &Expr {
        &self.exprs[id.0 as usize]
    }

    #[inline]
    pub fn stmt(&self, id: StmtId) -> &Stmt {
        &self.stmts[id.0 as usize]
    }

    #[inline]
    pub fn func(&self, id: FuncNodeId) -> &FuncNode {
        &self.funcs[id.0 as usize]
    }

    #[inline]
    pub fn class(&self, id: ClassNodeId) -> &ClassNode {
        &self.classes[id.0 as usize]
    }
}
