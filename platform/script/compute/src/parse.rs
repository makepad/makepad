//! The compiled subset of Splash, part 1: the typed syntax tree. Splash has
//! one parser (`makepad_script::syntax`, over the VM's own tokenizer); this
//! file takes its tree to the items, statements and expressions a compiled
//! program may hold, and says where and why anything else is refused. Spans
//! are byte offsets into the program's text, so an editor can underline an
//! error in place.

use crate::ShaderError;
use makepad_script::syntax::{self, Field, Grouped, Kind, Node, Param};
use makepad_script::units::UnitTable;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq)]
#[repr(u8)]
pub enum TypeAnn {
    F32,
    F64,
    I32,
    Bool,
    Vec2,
    Vec3,
    Vec4,
    Mat4,
}

#[derive(Clone, Debug)]
pub enum Item {
    Decl { name: String, args: Vec<Expr>, span: Span },
    Let { name: String, ann: Option<TypeAnn>, value: Expr, span: Span },
    Var { name: String, ann: Option<TypeAnn>, value: Expr, span: Span },
    Struct { name: String, fields: Vec<(String, Expr)>, span: Span },
    Fn(FnDecl),
    /// `use path.*` (glob), `use path as alias`, `use path` (alias: the
    /// last part), `use lib("id", "rev") as alias` (path `lib:id@rev`).
    Use { path: String, glob: bool, alias: Option<String>, span: Span },
}

impl Item {
    pub fn name(&self) -> &str {
        match self {
            Item::Decl { name, .. } | Item::Let { name, .. } | Item::Var { name, .. } | Item::Struct { name, .. } => name,
            Item::Fn(f) => &f.name,
            Item::Use { path, .. } => path,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FnDecl {
    pub name: String,
    pub params: Vec<(String, Option<TypeAnn>)>,
    pub body: Vec<Stmt>,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AssignOp {
    Set,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Let { name: String, ann: Option<TypeAnn>, value: Expr, span: Span },
    Assign { target: Expr, op: AssignOp, value: Expr, span: Span },
    Expr(Expr),
    For { var: String, from: Expr, to: Expr, body: Vec<Stmt>, span: Span },
    While { cond: Expr, body: Vec<Stmt>, span: Span },
    Loop { body: Vec<Stmt>, span: Span },
    Break(Span),
    Continue(Span),
    Return(Option<Expr>, Span),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    And,
    Or,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    /// `>>>`: logical (unsigned) shift right.
    ShrU,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Num(f64, bool),
    Bool(bool),
    Ident(String),
    Str(String),
    Field(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Call(String, Vec<Expr>),
    Neg(Box<Expr>),
    Not(Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    /// `if c {..} elif c {..} else {..}`: (cond, body) pairs and the else.
    If(Vec<(Expr, Vec<Stmt>)>, Option<Vec<Stmt>>),
    /// Arms: (patterns, body); a `None` pattern list is `_`.
    Match(Box<Expr>, Vec<(Option<Vec<Expr>>, Vec<Stmt>)>),
    Block(Vec<Stmt>),
    ArrayRepeat(Box<Expr>, Box<Expr>),
    ArrayList(Vec<Expr>),
    /// `Name { field: value }`; an empty name is a plain object
    /// `{ field: value }` (its fields give its shape).
    StructLit(String, Vec<(String, Expr)>),
    /// Why a field value could not be parsed. Reading that field reports
    /// the error. The object's other fields stay readable.
    Unreadable(String),
    /// A function value `fn(a, b) { .. }`: bound by `let`, then called.
    Lambda(Box<FnDecl>),
}

impl ExprKind {
    pub(crate) fn unreadable_reason(&self) -> Option<&str> {
        match self {
            Self::Str(_) => Some("a string: kernels have no strings"),
            Self::Unreadable(why) => Some(why),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

/// The math methods a value takes (`p.length()`, `a.dot(b)`): the method
/// form of the builtin, with the receiver as its first argument.
pub const VALUE_METHODS: &[(&str, &str)] =
    &[("length", "length"), ("dot", "dot"), ("cross", "cross"), ("normalize", "normalize"), ("normalized", "normalize"), ("mix", "mix")];

/// The builtin a value method calls.
pub fn value_method(name: &str) -> Option<&'static str> {
    VALUE_METHODS.iter().find(|(m, _)| *m == name).map(|(_, f)| *f)
}

/// `a` or `a.b.c` (plain names only): the module path of a qualified call.
fn dotted(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::Ident(n) => Some(n.clone()),
        ExprKind::Field(b, n) => dotted(b).map(|q| format!("{}.{}", q, n)),
        _ => None,
    }
}

/// A colour (`0xRRGGBBAA`) as the kernel language reads it: `vec4(r, g, b,
/// a)`, each channel / 255 (what the VM and shaders give a colour literal).
pub(crate) fn color_value(c: u32, span: Span) -> ExprKind {
    let ch = |k: u32| Expr { kind: ExprKind::Num(((c >> (24 - 8 * k)) & 0xff) as f64 / 255.0, false), span };
    ExprKind::Call("vec4".into(), vec![ch(0), ch(1), ch(2), ch(3)])
}

/// A type annotation's name (`f32`, `vec3`, …) as the annotation it is.
pub(crate) fn type_ann_named(name: &str) -> Option<TypeAnn> {
    Some(match name {
        "f32" | "float" => TypeAnn::F32,
        "f64" => TypeAnn::F64,
        "i32" | "int" | "u32" => TypeAnn::I32,
        "bool" => TypeAnn::Bool,
        "vec2" | "vec2f" => TypeAnn::Vec2,
        "vec3" | "vec3f" => TypeAnn::Vec3,
        "vec4" | "vec4f" => TypeAnn::Vec4,
        "mat4" | "mat4f" => TypeAnn::Mat4,
        _ => return None,
    })
}

type PResult<T> = Result<T, ShaderError>;

fn refuse<T>(at: &Range<usize>, message: impl Into<String>) -> PResult<T> {
    Err(ShaderError::new(at.start, at.end.max(at.start + 1), message.into()))
}

/// Where a program's spans are placed.
#[derive(Clone, Copy)]
pub enum Place {
    /// Its text starts at this offset (libraries sit past the user's code).
    At(usize),
    /// Every span is this one: the user's code that brought the text in.
    Site(Span),
}

/// The items of a program's text.
pub fn parse(src: &str) -> PResult<Vec<Item>> {
    parse_at(src, Place::At(0))
}

/// [`parse`], the items' spans at `place`. An error's span is in `src` itself.
pub fn parse_at(src: &str, place: Place) -> PResult<Vec<Item>> {
    let tree = syntax::parse(src).map_err(|e| syntax_error(src, &e))?;
    match tree.diagnostics().first() {
        Some(e) => Err(syntax_error(src, e)),
        None => Lower { src, place, units: &UnitTable::standard() }.items(tree.statements()),
    }
}

/// A fn value's text (`fn(a) { .. }`, `|a| a * 2.0`) as the fn `name`, read
/// with the number suffixes of the VM that holds it.
#[cfg(feature = "vm")]
pub(crate) fn parse_fn(src: &str, name: &str, base: usize, units: &UnitTable) -> PResult<FnDecl> {
    let node = syntax::parse_value_with(src, units).map_err(|e| syntax_error(src, &e))?;
    Ok(FnDecl { name: name.into(), ..Lower { src, place: Place::At(base), units }.fn_decl(&node)? })
}

/// The parser's error over the whole word it points at.
fn syntax_error(src: &str, e: &syntax::SyntaxError) -> ShaderError {
    let rest = &src[e.at.min(src.len())..];
    let word = rest.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(rest.len());
    let len = if word == 0 { rest.chars().next().map_or(1, char::len_utf8) } else { word };
    ShaderError::new(e.at, e.at + len, e.message.clone())
}

struct Lower<'a> {
    src: &'a str,
    place: Place,
    units: &'a UnitTable,
}

impl Lower<'_> {
    fn span(&self, at: &Range<usize>) -> Span {
        match self.place {
            Place::At(base) => Span { start: at.start + base, end: at.end + base },
            Place::Site(site) => site,
        }
    }

    fn items(&self, nodes: &[Node]) -> PResult<Vec<Item>> {
        let mut items = Vec::new();
        let mut nodes = nodes.iter().peekable();
        while let Some(node) = nodes.next() {
            let span = self.span(&node.span);
            items.push(match &node.kind {
                Kind::Let { keyword, .. } => {
                    let (name, ann, value) = self.binding(node, true)?;
                    match value.kind {
                        // `let f = fn(a) { .. }` (the documents' way): a function.
                        ExprKind::Lambda(f) if keyword != "var" && ann.is_none() => Item::Fn(FnDecl { name, span, ..*f }),
                        _ if keyword == "var" => Item::Var { name, ann, value, span },
                        _ => Item::Let { name, ann, value, span },
                    }
                }
                Kind::Fn { name: Some(_), .. } => Item::Fn(self.fn_decl(node)?),
                // `struct Name {field: zero ..}`: a word, then an object.
                Kind::Ident(word) if word == "struct" => match nodes.next() {
                    Some(Node { kind: Kind::Object { ty: Some(name), fields, .. }, span: end }) => {
                        Item::Struct { name: name.clone(), fields: self.fields(fields)?, span: self.span(&(node.span.start..end.end)) }
                    }
                    _ => return refuse(&node.span, "a record type is `struct Name {field: 0.0 ..}`"),
                },
                Kind::Use { path } => {
                    let mut end = node.span.end;
                    let mut alias = None;
                    // `as name`: two words after the path.
                    if nodes.next_if(|n| n.ident() == Some("as")).is_some() {
                        let Some(name) = nodes.next().filter(|n| n.ident().is_some()) else { return refuse(&node.span, "`as` takes a name") };
                        end = name.span.end;
                        alias = name.ident().map(str::to_string);
                    }
                    let (path, glob) = self.use_path(path)?;
                    if glob && alias.is_some() {
                        return refuse(&(node.span.start..end), "`use m.*` brings the names in unqualified; `use m as a` names the module: not both");
                    }
                    Item::Use { path, glob, alias, span: self.span(&(node.span.start..end)) }
                }
                Kind::Call { callee, args, .. } if callee.ident().is_some() => Item::Decl { name: callee.ident().unwrap_or_default().into(), args: self.exprs(args)?, span },
                _ => return refuse(&node.span, "expected a declaration, `let`, `const`, `var`, `struct`, `fn` or `use` at the top level"),
            });
        }
        Ok(items)
    }

    /// `a.b`, `a.b.*`, `lib("id", "rev")` or `lib("id", "rev").*`.
    fn use_path(&self, path: &Node) -> PResult<(String, bool)> {
        match &path.kind {
            Kind::Ident(p) => Ok(p.strip_suffix(".*").map_or((p.clone(), false), |p| (p.into(), true))),
            Kind::Member { base, name, .. } if name == "*" => self.use_path(base).map(|(p, _)| (p, true)),
            _ => match path.call("lib").map(|args| args.iter().map(Node::string).collect::<Option<Vec<_>>>()) {
                Some(Some(parts)) if matches!(parts.len(), 1 | 2) => Ok((format!("lib:{}", parts.join("@")), false)),
                _ => refuse(&path.span, "`use` takes a module path or lib(\"id\", \"rev\")"),
            },
        }
    }

    /// A `let` / `var`: its name, type annotation and value.
    fn binding(&self, node: &Node, top: bool) -> PResult<(String, Option<TypeAnn>, Expr)> {
        let Kind::Let { names, pattern_span, value, .. } = &node.kind else { unreachable!("a let node") };
        let (name, ann) = self.typed_name(pattern_span)?;
        if names.len() != 1 || names[0] != name {
            return refuse(pattern_span, "a kernel binds one name at a time");
        }
        let Some(value) = value else { return refuse(&node.span, format!("`{name}` needs a value")) };
        match value.call("param") {
            Some(args) if top => Ok((name, ann, self.param(args, &value.span)?)),
            _ => Ok((name, ann, self.expr(value)?)),
        }
    }

    /// `name` or `name: type`.
    fn typed_name(&self, at: &Range<usize>) -> PResult<(String, Option<TypeAnn>)> {
        let text = &self.src[at.clone()];
        let (name, ty) = text.split_once(':').map_or((text, None), |(name, ty)| (name, Some(ty.trim())));
        let name = name.trim();
        if name.starts_with(|c: char| c.is_ascii_digit()) || !name.chars().all(|c| c.is_alphanumeric() || c == '_') || name.is_empty() {
            return refuse(at, format!("expected a name, found `{name}`"));
        }
        let Some(ty) = ty else { return Ok((name.into(), None)) };
        match type_ann_named(ty) {
            Some(ann) => Ok((name.into(), Some(ann))),
            None => refuse(&(at.end - ty.len()..at.end), format!("unknown type `{ty}` (f32, f64, i32, bool, vec2, vec3, vec4, mat4)")),
        }
    }

    /// `param(default, {info}, ..)`: names in its info are literal text, also
    /// when a fused node declares a variable of the same name. Numeric fields
    /// are expressions and follow the usual name resolution.
    fn param(&self, nodes: &[Node], span: &Range<usize>) -> PResult<Expr> {
        let mut args: Vec<Expr> = Vec::with_capacity(nodes.len());
        for (k, node) in nodes.iter().enumerate() {
            let Some((None, fields)) = node.object().filter(|_| matches!(k, 1 | 3)) else {
                args.push(self.expr(node)?);
                continue;
            };
            let mut info = Vec::with_capacity(fields.len());
            for f in fields {
                let text = |n: &Node| match n.ident().or(n.string()) {
                    Some(s) => Ok(ExprKind::Str(s.into())),
                    None => refuse(&n.span, "expected a word or a quoted string"),
                };
                let name = f.name.as_deref().unwrap_or_default();
                let kind = match name {
                    "unit" | "curve" if f.value.ident().is_some() || (name == "unit" && f.value.string() == Some("%")) => text(&f.value)?,
                    "unit" | "curve" => return refuse(&f.span, format!("expected a {name} word")),
                    "label" | "group" => text(&f.value)?,
                    "choices" => {
                        let names = f.value.items().unwrap_or_default();
                        if names.len() < 2 {
                            return refuse(&f.span, "choices needs at least two names");
                        }
                        if let ExprKind::Ident(word) = &args[0].kind {
                            args[0].kind = ExprKind::Str(word.clone());
                        }
                        ExprKind::ArrayList(names.iter().map(|n| Ok(Expr { kind: text(n)?, span: self.span(&n.span) })).collect::<PResult<_>>()?)
                    }
                    "step" | "smooth" => self.expr(&f.value)?.kind,
                    _ => return refuse(&f.name_span, format!("unknown param field `{name}` (unit, curve, step, label, group, choices, smooth)")),
                };
                info.push((name.to_string(), Expr { kind, span: self.span(&f.span) }));
            }
            args.push(Expr { kind: ExprKind::StructLit(String::new(), info), span: self.span(&node.span) });
        }
        Ok(Expr { kind: ExprKind::Call("param".into(), args), span: self.span(span) })
    }

    /// A fn or closure; an expression body returns its value.
    fn fn_decl(&self, node: &Node) -> PResult<FnDecl> {
        let Kind::Fn { name, params, body, .. } = &node.kind else { return refuse(&node.span, "expected a fn") };
        let params = params.iter().map(|p: &Param| self.typed_name(&p.span)).collect::<PResult<_>>()?;
        let body = match &body.kind {
            Kind::Block(b) => self.stmts(&b.stmts)?,
            _ => vec![Stmt::Return(Some(self.expr(body)?), self.span(&body.span))],
        };
        Ok(FnDecl { name: name.clone().unwrap_or_else(|| "fn".into()), params, body, span: self.span(&node.span) })
    }

    fn stmts(&self, nodes: &[Node]) -> PResult<Vec<Stmt>> {
        nodes.iter().map(|n| self.stmt(n)).collect()
    }

    /// A construct's body: its block, or the one value it gives.
    fn body(&self, node: &Node) -> PResult<Vec<Stmt>> {
        match &node.kind {
            Kind::Block(b) => self.stmts(&b.stmts),
            _ => Ok(vec![self.stmt(node)?]),
        }
    }

    fn stmt(&self, node: &Node) -> PResult<Stmt> {
        let span = self.span(&node.span);
        Ok(match &node.kind {
            Kind::Let { .. } => {
                let (name, ann, value) = self.binding(node, false)?;
                Stmt::Let { name, ann, value, span }
            }
            // `fn name(a) { .. }` inside a body: a local function.
            Kind::Fn { name: Some(name), .. } => Stmt::Let { name: name.clone(), ann: None, value: Expr { kind: ExprKind::Lambda(Box::new(self.fn_decl(node)?)), span }, span },
            Kind::For { binding, iter, body } => {
                let Grouped::Binary { op: "..", lhs, rhs, .. } = iter.grouped() else { return refuse(&iter.span, "`for` counts over a range `from..to`") };
                let (var, None) = self.typed_name(binding)? else { return refuse(binding, "a loop variable is an i32") };
                Stmt::For { var, from: self.grouped(&lhs)?, to: self.grouped(&rhs)?, body: self.body(body)?, span }
            }
            Kind::While { cond, body } => Stmt::While { cond: self.expr(cond)?, body: self.body(body)?, span },
            Kind::Loop { body } => Stmt::Loop { body: self.body(body)?, span },
            Kind::Jump { keyword, value } => match (keyword.as_str(), value) {
                ("return", value) => Stmt::Return(value.as_ref().map(|v| self.expr(v)).transpose()?, span),
                ("break", None) => Stmt::Break(span),
                ("continue", None) => Stmt::Continue(span),
                _ => return refuse(&node.span, "a kernel's `break` carries no value"),
            },
            Kind::Assign { target, op, op_span, value } => {
                let op = match op.as_str() {
                    "=" => AssignOp::Set,
                    "+=" => AssignOp::Add,
                    "-=" => AssignOp::Sub,
                    "*=" => AssignOp::Mul,
                    "/=" => AssignOp::Div,
                    "%=" => AssignOp::Rem,
                    _ => return refuse(op_span, format!("kernels have no `{op}`")),
                };
                Stmt::Assign { target: self.expr(target)?, op, value: self.expr(value)?, span }
            }
            _ => Stmt::Expr(self.expr(node)?),
        })
    }

    fn exprs(&self, nodes: &[Node]) -> PResult<Vec<Expr>> {
        nodes.iter().map(|n| self.expr(n)).collect()
    }

    fn boxed(&self, node: &Node) -> PResult<Box<Expr>> {
        self.expr(node).map(Box::new)
    }

    /// `name: value` pairs.
    fn fields(&self, fields: &[Field]) -> PResult<Vec<(String, Expr)>> {
        fields.iter().map(|f| match &f.name {
            Some(name) if f.op == ":" => Ok((name.clone(), self.expr(&f.value)?)),
            _ => refuse(&f.span, "expected `name: value`"),
        }).collect()
    }

    /// Operators at the VM's precedence ([`Node::grouped`]).
    fn grouped(&self, g: &Grouped<'_>) -> PResult<Expr> {
        let (op, op_span, lhs, rhs) = match g {
            Grouped::Operand(node) => return self.expr(node),
            Grouped::Binary { op, op_span, lhs, rhs } => (*op, op_span, lhs, rhs),
        };
        let op = match op {
            "||" | "or" => BinOp::Or,
            "&&" | "and" => BinOp::And,
            "==" => BinOp::Eq,
            "!=" => BinOp::Ne,
            "<" => BinOp::Lt,
            "<=" => BinOp::Le,
            ">" => BinOp::Gt,
            ">=" => BinOp::Ge,
            "|" => BinOp::BitOr,
            "^" => BinOp::BitXor,
            "&" => BinOp::BitAnd,
            "<<" => BinOp::Shl,
            ">>" => BinOp::Shr,
            ">>>" => BinOp::ShrU,
            "+" => BinOp::Add,
            "-" => BinOp::Sub,
            "*" => BinOp::Mul,
            "/" => BinOp::Div,
            "%" => BinOp::Rem,
            _ => return refuse(op_span, format!("kernels have no `{op}` here")),
        };
        let (lhs, rhs) = (self.grouped(lhs)?, self.grouped(rhs)?);
        let span = Span { start: lhs.span.start, end: rhs.span.end };
        Ok(Expr { kind: ExprKind::Bin(op, Box::new(lhs), Box::new(rhs)), span })
    }

    fn expr(&self, node: &Node) -> PResult<Expr> {
        let span = self.span(&node.span);
        let text = node.text(self.src);
        let kind = match &node.kind {
            Kind::Number(v) => self.number(*v, &node.span)?,
            Kind::Color(digits) => match makepad_script::colorhex::hex_bytes_to_u32(digits.as_bytes()) {
                Ok(c) => color_value(c, span),
                Err(()) => return refuse(&node.span, format!("bad colour `{text}`: a colour is `#` and 1, 2, 3, 4, 6 or 8 hex digits")),
            },
            Kind::Ident(path) => return self.path(path, &node.span),
            Kind::Call { callee, args, .. } => return self.call(callee, args, &node.span),
            Kind::Member { base, name, .. } => ExprKind::Field(self.boxed(base)?, name.clone()),
            Kind::Index { base, index, .. } => ExprKind::Index(self.boxed(base)?, self.boxed(index)?),
            Kind::Unary { op, operand } if matches!(op.as_str(), "-" | "!") => {
                let e = self.boxed(operand)?;
                let span = Span { start: span.start, end: e.span.end };
                return Ok(Expr { kind: if op == "-" { ExprKind::Neg(e) } else { ExprKind::Not(e) }, span });
            }
            Kind::Chain { .. } => return self.grouped(&node.grouped()),
            Kind::Paren { items, .. } if items.len() == 1 => return self.expr(&items[0]),
            // `{value}`: a block; `{name: value ..}`: a plain object.
            Kind::Object { ty: None, fields, .. } if fields.iter().all(|f| f.name.is_none()) => ExprKind::Block(fields.iter().map(|f| self.stmt(&f.value)).collect::<PResult<_>>()?),
            Kind::Object { ty: None, fields, .. } => ExprKind::StructLit(String::new(), fields.iter().map(|f| self.object_field(f)).collect::<PResult<_>>()?),
            Kind::Object { ty: Some(name), fields, .. } => ExprKind::StructLit(name.clone(), self.fields(fields)?),
            Kind::Block(b) => ExprKind::Block(self.stmts(&b.stmts)?),
            Kind::Array { items, .. } => match items.as_slice() {
                [] => return refuse(&node.span, "empty array: give a size, `[0.0; 64]`"),
                // The VM reads `;` as it reads `,`; here it repeats the value.
                [value, count] if self.src[value.span.end..].trim_start().starts_with(';') => ExprKind::ArrayRepeat(self.boxed(value)?, self.boxed(count)?),
                items => ExprKind::ArrayList(self.exprs(items)?),
            },
            Kind::If { .. } => {
                let (mut arms, mut otherwise) = (Vec::new(), Some(node));
                while let Some(Node { kind: Kind::If { cond, then, otherwise: next }, .. }) = otherwise {
                    arms.push((self.expr(cond)?, self.body(then)?));
                    otherwise = next.as_deref();
                }
                ExprKind::If(arms, otherwise.map(|n| self.body(n)).transpose()?)
            }
            Kind::Match { subject, arms, .. } => ExprKind::Match(self.boxed(subject)?, arms.iter().map(|a| {
                let mut patterns = Vec::new();
                self.patterns(&a.pattern.grouped(), &mut patterns)?;
                Ok(((a.pattern.ident() != Some("_")).then_some(patterns), self.body(&a.body)?))
            }).collect::<PResult<_>>()?),
            Kind::Fn { name: None, .. } => ExprKind::Lambda(Box::new(self.fn_decl(node)?)),
            Kind::Str(_) => return refuse(&node.span, "no strings here (a string only names a library: `use lib(\"id\", \"rev\")`)"),
            Kind::Name(name) => return refuse(&node.span, format!("`@{name}` is no value: only `ease(@name, u)` takes a name")),
            _ => {
                let word = text.split(|c: char| c.is_whitespace() || c == '{').next().unwrap_or(text);
                return refuse(&(node.span.start..node.span.start + word.len()), format!("`{word}` cannot be used as a value here"));
            }
        };
        Ok(Expr { kind, span })
    }

    /// `a | b` in a `match` arm: each pattern of it.
    fn patterns(&self, g: &Grouped<'_>, out: &mut Vec<Expr>) -> PResult<()> {
        if let Grouped::Binary { op: "|", lhs, rhs, .. } = g {
            self.patterns(lhs, out)?;
            return self.patterns(rhs, out);
        }
        out.push(self.grouped(g)?);
        Ok(())
    }

    /// A plain object's field. A value a kernel cannot hold makes this field
    /// unreadable: an error only where a kernel reads it.
    fn object_field(&self, f: &Field) -> PResult<(String, Expr)> {
        let Some(name) = f.name.clone().filter(|_| f.op == ":") else { return refuse(&f.span, "expected `name: value`") };
        let span = self.span(&f.value.span);
        Ok((name, match &f.value.kind {
            Kind::Str(s) => Expr { kind: ExprKind::Str(s.clone()), span },
            _ => self.expr(&f.value).unwrap_or_else(|e| Expr { kind: ExprKind::Unreadable(format!("a value kernel code cannot hold ({})", e.message)), span }),
        }))
    }

    /// A number as written: whole (`1`, `0xff`, its 32 bits an i32) or not
    /// (`1.0`, `1e3`, `2ms`). The parser folds a `-` against its digits in.
    fn number(&self, v: f64, at: &Range<usize>) -> PResult<ExprKind> {
        let text = &self.src[at.clone()];
        if let Some(digits) = text.strip_prefix('-') {
            let at = at.end - digits.len()..at.end;
            let span = self.span(&at);
            return Ok(ExprKind::Neg(Box::new(Expr { kind: self.number(-v, &at)?, span })));
        }
        // `2.0.5`: the tokenizer makes two numbers of it.
        let rest = &self.src[at.end..];
        if rest.strip_prefix('.').unwrap_or(rest).starts_with(|c: char| c.is_ascii_digit()) || rest.starts_with(|c: char| c.is_alphabetic()) {
            let more = rest.find(|c: char| !c.is_alphanumeric() && c != '.').unwrap_or(rest.len());
            return refuse(&(at.start..at.end + more), format!("bad number `{text}{}`", &rest[..more]));
        }
        let radix = matches!(text.as_bytes(), [b'0', b'x' | b'X' | b'b' | b'B' | b'o' | b'O', ..]);
        let suffix = text.trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | '_'));
        if !radix && self.units.lookup(suffix).is_some() {
            return Ok(ExprKind::Num(v, false));
        }
        if text.contains(['u', 'i', 'h']) || (!radix && text.contains('f')) {
            return refuse(at, "a typed number literal: kernels read plain numbers");
        }
        if !radix {
            return Ok(ExprKind::Num(v, !text.contains(['.', 'e', 'E'])));
        }
        match u32::try_from(v as u64) {
            Ok(bits) => Ok(ExprKind::Num(bits as i32 as f64, true)),
            Err(_) => refuse(at, format!("`{text}` does not fit 32 bits")),
        }
    }

    /// `true`, `name` or `a.b.c` (fields of `a`).
    fn path(&self, path: &str, at: &Range<usize>) -> PResult<Expr> {
        let mut parts = path.split('.');
        let first = parts.next().unwrap_or_default();
        let mut end = at.start + first.len();
        let kind = match first {
            "true" | "false" => ExprKind::Bool(first == "true"),
            "not" => return refuse(&(at.start..end), "Splash has no `not`: write `!`"),
            _ if !first.starts_with(|c: char| c.is_alphabetic() || c == '_') => return refuse(at, "a value injected from Rust: kernels read document values"),
            _ => ExprKind::Ident(first.into()),
        };
        let mut e = Expr { kind, span: self.span(&(at.start..end)) };
        for name in parts {
            end += 1 + name.len();
            e = Expr { kind: ExprKind::Field(Box::new(e), name.into()), span: self.span(&(at.start..end)) };
        }
        Ok(e)
    }

    fn call(&self, callee: &Node, args: &[Node], at: &Range<usize>) -> PResult<Expr> {
        let span = self.span(at);
        let of = |name: String, args| Ok(Expr { kind: ExprKind::Call(name, args), span });
        match &callee.kind {
            Kind::Ident(name) if name == "ease" && args.first().is_some_and(|a| a.name().is_some()) => self.ease(args, at),
            Kind::Ident(name) => of(name.clone(), self.exprs(args)?),
            Kind::Member { base, name, name_span } => {
                let base = self.expr(base)?;
                if let Some(module) = dotted(&base) {
                    return of(format!("{module}.{name}"), self.exprs(args)?);
                }
                // `expr.length()`: a value method on a computed value (a plain
                // path is a qualified call, resolved in lowering).
                let Some(f) = value_method(name) else { return refuse(name_span, format!("a value has no method `{name}`")) };
                let mut all = vec![base];
                all.extend(self.exprs(args)?);
                of(f.into(), all)
            }
            _ => refuse(&callee.span, "only a named fn can be called"),
        }
    }

    /// `ease(@name, u)` as documents write it: the std.ease curve of that
    /// name (`ease(@ease_out_cubic, u)` is `ease.out_cubic(u)`), so one
    /// spelling eases in a document and in the kernels compiled from it.
    fn ease(&self, args: &[Node], at: &Range<usize>) -> PResult<Expr> {
        let span = self.span(at);
        let [name, u] = args else { return refuse(at, "a kernel eases by name: `ease(@ease_out_cubic, u)`") };
        let (name, u) = (name.name().unwrap_or_default(), self.expr(u)?);
        let curve = match name {
            "linear" => {
                let num = |v| Expr { kind: ExprKind::Num(v, false), span };
                return Ok(Expr { kind: ExprKind::Call("clamp".into(), vec![u, num(0.0), num(1.0)]), span });
            }
            "ease_in" => "in_quad",
            "ease_out" => "out_quad",
            "ease_in_out" => "in_out_quad",
            _ => match name.strip_prefix("ease_") {
                Some(c) if ["in_", "out_", "in_out_"].iter().any(|d| c.starts_with(d)) => c,
                _ => return refuse(at, format!("`@{name}` is not an ease a kernel takes: @linear, @ease_in, @ease_out, @ease_in_out, @ease_{{in,out,in_out}}_<curve>")),
            },
        };
        Ok(Expr { kind: ExprKind::Call(format!("ease.{curve}"), vec![u]), span })
    }
}
