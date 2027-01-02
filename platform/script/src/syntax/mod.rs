//! A lossless syntax tree for whole Splash files, and structural edits on it.
//!
//! The tree is built over [`crate::tokenizer::lex`], the tokenizer scripts run
//! on. Every node carries the byte range it was written in; nothing is
//! evaluated and nothing is normalised. Comments and whitespace are the gaps
//! between node ranges, so [`Syntax::print`] (the tree's nodes with the source
//! text between them) is byte-for-byte the source it was parsed from.
//!
//! * [`parse`] reads a file: statements (`let`, `fn`, `use`, `if` / `for` /
//!   `while` / `loop` / `match` / `try` blocks, assignments, expression
//!   statements), calls, objects, arrays and literals.
//! * Queries find nodes by callee path ([`Syntax::find_calls`]), `let` name
//!   ([`Syntax::find_let`]), `id:` field ([`Syntax::find_by_id`]) or path
//!   ([`Syntax::at_path`]) and answer with a [`Loc`], an address into the tree.
//! * Edits ([`edit`]) replace only the bytes that change, parse the result again
//!   and check that the new tree has exactly the intended shape. The text they
//!   insert is written by [`write`] from a Rust [`write::Value`]; that is the
//!   one way text is produced.
//!
//! Operator sequences stay flat, in source order ([`Kind::Chain`]);
//! [`Node::grouped`] applies the VM's precedence ([`operator_order`]). Where the
//! VM decides by evaluation (a `{` after a name is an object only when it follows
//! the name closely or the name is a type) the tree follows the same lexical
//! rules the VM's parser uses.
//!
//! # What operators mean
//!
//! Scripts, kernels and audio programs (AIR) and shaders (shader IR) are read
//! alike. They run on different numbers, so only a zero divisor and an index out
//! of range differ (`compute/tests/semantics.rs` holds all three to this):
//!
//! | | script | kernel, audio | shader |
//! |---|---|---|---|
//! | `-a - b` | `(-a) - b` | `(-a) - b` | `(-a) - b` |
//! | a line starting `-b` / `- b` | a new statement / continues the line above | the same | the same |
//! | float `x / 0.0`, `x % 0.0` | IEEE: an infinity or NaN; NaN | the same | the same in the IR; see below |
//! | integer `n / 0`, `n % 0` | numbers are floats: as above | `0`, `n` | constant: an error; computed: undefined |
//! | index out of range | an error | an array wraps; a host buffer uses its last value | constant: an error; computed: clamps |
//!
//! Inside `( )` and `[ ]` a line break ends nothing, so `[1\n-2]` is one item.
//!
//! What a GPU leaves open stays open in a shader: integer division by zero has
//! no defined result, fast math may assume no infinity or NaN, and a storage
//! buffer or a compute kernel's array is indexed unchecked (it may have no length
//! to clamp to). A shader that can meet such a value guards it. AIR run on the
//! GPU (`compute/src/air_shader.rs`) writes its own rules out as shader ops.

mod parse;
pub mod edit;
pub mod diff;
pub mod literal_class;
pub mod widget;
pub mod quantity;
pub mod write;

use std::ops::Range;
use crate::units::UnitTable;

pub use edit::{At, EditError};
pub use parse::{parse_value, parse_value_with};

/// The VM parser's binding order for a chain operator; lower orders bind tighter.
///
/// Includes the named operators `and`, `or` and `is`, and `>>>` (the unsigned
/// shift of Splash compute kernels) at the order of `>>`. Returns `None` for
/// assignments, operators represented by other node kinds, and unknown spellings.
pub fn operator_order(op: &str) -> Option<u32> {
    operator_info(op).map(|(order, _)| order)
}

fn operator_info(op: &str) -> Option<(u32, bool)> {
    let op = match op {
        "and" => "&&",
        "or" => "||",
        "is" => "is",
        ">>>" => ">>",
        op if parse::BINARY.contains(&op) => op,
        _ => return None,
    };
    let op = crate::makepad_live_id::LiveId::from_str(op);
    let order = crate::parser::State::operator_order(op);
    (order != 0).then_some((order as u32, crate::parser::State::is_short_circuit_op(op)))
}

/// A parse failure: where, and what was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxError {
    pub at: usize,
    pub message: String,
}

impl std::fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (byte {})", self.message, self.at)
    }
}

/// One node as written.
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub span: Range<usize>,
    pub kind: Kind,
}

/// A `Chain` with the VM's precedence applied.
#[derive(Clone, Debug, PartialEq)]
pub enum Grouped<'a> {
    Operand(&'a Node),
    Binary {
        op: &'a str,
        op_span: Range<usize>,
        lhs: Box<Grouped<'a>>,
        rhs: Box<Grouped<'a>>,
    },
}

impl Grouped<'_> {
    /// The source range from the first operand through the last operand.
    pub fn span(&self) -> Range<usize> {
        let mut first = self;
        while let Self::Binary { lhs, .. } = first {
            first = lhs;
        }
        let mut last = self;
        while let Self::Binary { rhs, .. } = last {
            last = rhs;
        }
        match (first, last) {
            (Self::Operand(first), Self::Operand(last)) => first.span.start..last.span.end,
            _ => unreachable!(),
        }
    }
}

/// A `{ ... }` of statements, or a file (no braces).
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    /// Byte offsets of `{` and `}`; `None` for a whole file.
    pub open: Option<usize>,
    pub close: Option<usize>,
    pub stmts: Vec<Node>,
}

/// One entry of an object: `name: value`, `name := value`, `name +: value`,
/// or a bare entry (a value or statement, `name` is `None`).
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub name: Option<String>,
    pub name_span: Range<usize>,
    /// `:`, `:=`, `+:`, ... ; empty for a bare entry.
    pub op: String,
    /// The whole entry, from its name to the end of its value.
    pub span: Range<usize>,
    pub value: Node,
}

/// `+ x` in an operator sequence.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub op: String,
    pub op_span: Range<usize>,
    pub operand: Node,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Param {
    pub name: String,
    /// The parameter with its type annotation.
    pub span: Range<usize>,
}

/// `pattern => body` in a `match`.
#[derive(Clone, Debug, PartialEq)]
pub struct Arm {
    pub pattern: Node,
    pub body: Node,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// An over-nested subtree, preserved verbatim in its source span.
    Error,
    Number(f64),
    /// A string, escapes resolved.
    Str(String),
    /// `@name` (an id: an ease, a mode, an input name).
    Name(String),
    /// `#rrggbb` / `#rgb`, as written without the `#`.
    Color(String),
    /// A bare identifier or dotted path (`true`, `accent`, `mod.motion.Rect`,
    /// `mod.std.*`).
    Ident(String),
    /// `callee(args...)`. A plain path callee is `Ident` (`game.model`).
    Call { callee: Box<Node>, args: Vec<Node>, open: usize, close: usize },
    /// `Type{...}` or a bare `{...}`.
    Object { ty: Option<String>, fields: Vec<Field>, open: usize, close: usize },
    /// `[a, b, ...]`.
    Array { items: Vec<Node>, open: usize, close: usize },
    /// `(a)` / `(a, b)`.
    Paren { items: Vec<Node>, open: usize, close: usize },
    /// `base[index]`.
    Index { base: Box<Node>, index: Box<Node>, open: usize, close: usize },
    /// `base.name` after something that is not a plain path (`f(x).y`, `a[i].b`).
    Member { base: Box<Node>, name: String, name_span: Range<usize> },
    /// `name: value` / `a.b := value` as a statement: a file or block that is the
    /// body of an object.
    Entry { name: String, name_span: Range<usize>, op: String, value: Box<Node> },
    /// `-x`, `!x`, `..x`, `.name` (a field of `me`).
    Unary { op: String, operand: Box<Node> },
    /// `first op operand op operand ...`, in source order.
    Chain { first: Box<Node>, rest: Vec<Link> },
    /// `target op value` with `op` one of `=`, `+=`, `:=` ...
    Assign { target: Box<Node>, op: String, op_span: Range<usize>, value: Box<Node> },
    /// `let a = v`, `var a = v`, `let [a, b] = v`, `let {a, b} = v`.
    Let { keyword: String, names: Vec<String>, pattern_span: Range<usize>, value: Option<Box<Node>> },
    /// `fn name(params) { body }`, `fn(params) { body }`, `|a, b| body`.
    Fn { name: Option<String>, name_span: Range<usize>, params: Vec<Param>, ret: Option<Range<usize>>, body: Box<Node> },
    /// `use path`.
    Use { path: Box<Node> },
    /// A braced statement list.
    Block(Block),
    If { cond: Box<Node>, then: Box<Node>, otherwise: Option<Box<Node>> },
    For { binding: Range<usize>, iter: Box<Node>, body: Box<Node> },
    While { cond: Box<Node>, body: Box<Node> },
    Loop { body: Box<Node> },
    Match { subject: Box<Node>, arms: Vec<Arm>, open: usize, close: usize },
    /// `try body catch handler`.
    Try { body: Box<Node>, handler: Option<Box<Node>> },
    /// `ok body`.
    Ok { body: Box<Node> },
    /// `return v`, `break v`, `continue`.
    Jump { keyword: String, value: Option<Box<Node>> },
}

/// Hands each child of a node to a visitor, with the `push` / `extend` of a list.
struct Push<'f, 'a>(&'f mut dyn FnMut(&'a Node));

impl<'a> Push<'_, 'a> {
    fn push(&mut self, node: &'a Node) {
        (self.0)(node);
    }
    fn extend(&mut self, nodes: impl Iterator<Item = &'a Node>) {
        for node in nodes {
            (self.0)(node);
        }
    }
}

/// An address of a node: child indexes from the root (see [`Node::children`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Loc(pub Vec<usize>);

impl Loc {
    pub fn child(&self, index: usize) -> Loc {
        let mut path = self.0.clone();
        path.push(index);
        Loc(path)
    }
    pub fn parent(&self) -> Option<Loc> {
        let mut path = self.0.clone();
        path.pop()?;
        Some(Loc(path))
    }
}

/// One step of a path into a document: an object field, an element index, or
/// the element whose `id:` field is the string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Field(String),
    Index(usize),
    Id(String),
}

impl Step {
    /// `layers.2.fill` / `layers.#title.fill`: fields, indexes, `#id`s.
    pub fn parse_path(path: &str) -> Vec<Step> {
        path.split('.')
            .filter(|p| !p.is_empty())
            .map(|p| match p.parse::<usize>() {
                Ok(i) => Step::Index(i),
                Err(_) => match p.strip_prefix('#') {
                    Some(id) => Step::Id(id.to_string()),
                    None => Step::Field(p.to_string()),
                },
            })
            .collect()
    }
}

impl Node {
    /// Group a flat chain in linear time, leaving parentheses and other operands intact.
    ///
    /// Equal orders associate left, `**` right. As in the VM, a pending short-circuit
    /// operator keeps a following range inside its right operand.
    /// A manually constructed chain with an unknown operator stays one operand.
    pub fn grouped(&self) -> Grouped<'_> {
        let Kind::Chain { first, rest } = &self.kind else {
            return Grouped::Operand(self);
        };
        let mut value = Grouped::Operand(first);
        let mut pending: Vec<(Grouped<'_>, &Link, u32, bool)> = Vec::new();
        for link in rest {
            let Some((order, short_circuit)) = operator_info(&link.op) else {
                return Grouped::Operand(self);
            };
            let from_right = link.op == "**";
            // Ordinary EmitOps cannot pop past ShortCircuitEnd in the VM parser.
            while pending
                .last()
                .is_some_and(|(_, _, previous_order, previous_short)| {
                    (*previous_order < order || *previous_order == order && !from_right) && (short_circuit || !*previous_short)
                })
            {
                let (lhs, operator, _, _) = pending.pop().unwrap();
                value = Grouped::Binary {
                    op: &operator.op,
                    op_span: operator.op_span.clone(),
                    lhs: Box::new(lhs),
                    rhs: Box::new(value),
                };
            }
            pending.push((value, link, order, short_circuit));
            value = Grouped::Operand(&link.operand);
        }
        while let Some((lhs, operator, _, _)) = pending.pop() {
            value = Grouped::Binary {
                op: &operator.op,
                op_span: operator.op_span.clone(),
                lhs: Box::new(lhs),
                rhs: Box::new(value),
            };
        }
        value
    }

    pub fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.span.clone()]
    }

    pub fn number(&self) -> Option<f64> {
        match self.kind {
            Kind::Number(value) => Some(value),
            _ => None,
        }
    }
    pub fn string(&self) -> Option<&str> {
        match &self.kind {
            Kind::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn name(&self) -> Option<&str> {
        match &self.kind {
            Kind::Name(name) => Some(name),
            _ => None,
        }
    }
    pub fn ident(&self) -> Option<&str> {
        match &self.kind {
            Kind::Ident(name) => Some(name),
            _ => None,
        }
    }

    /// The path of a call's callee when it is a plain dotted path (`game.model`).
    pub fn callee_path(&self) -> Option<&str> {
        match &self.kind {
            Kind::Call { callee, .. } => callee.ident(),
            _ => None,
        }
    }

    /// A call whose callee is a plain path: the path and the arguments.
    pub fn as_call(&self) -> Option<(&str, &[Node])> {
        match &self.kind {
            Kind::Call { callee, args, .. } => Some((callee.ident()?, args)),
            _ => None,
        }
    }

    /// Anything but a literal, a name, a call of a path, an object or an
    /// array: operators, groups, indexing, members of calls, functions,
    /// statements.
    pub fn is_expression(&self) -> bool {
        match &self.kind {
            Kind::Number(_) | Kind::Str(_) | Kind::Name(_) | Kind::Color(_) | Kind::Ident(_) | Kind::Object { .. } | Kind::Array { .. } => false,
            Kind::Call { .. } => self.as_call().is_none(),
            _ => true,
        }
    }

    /// The arguments of a call to the path `which`.
    pub fn call(&self, which: &str) -> Option<&[Node]> {
        match &self.kind {
            Kind::Call { callee, args, .. } if callee.ident() == Some(which) => Some(args),
            _ => None,
        }
    }

    pub fn object(&self) -> Option<(Option<&str>, &[Field])> {
        match &self.kind {
            Kind::Object { ty, fields, .. } => Some((ty.as_deref(), fields)),
            _ => None,
        }
    }

    pub fn items(&self) -> Option<&[Node]> {
        match &self.kind {
            Kind::Array { items, .. } => Some(items),
            _ => None,
        }
    }

    pub fn block(&self) -> Option<&Block> {
        match &self.kind {
            Kind::Block(block) => Some(block),
            _ => None,
        }
    }

    /// The field `name` of an object value.
    pub fn field(&self, name: &str) -> Option<&Field> {
        self.object()?.1.iter().find(|field| field.name.as_deref() == Some(name))
    }

    /// The `let` name this node binds (a simple `let a = ...`).
    pub fn let_name(&self) -> Option<&str> {
        match &self.kind {
            Kind::Let { names, .. } if names.len() == 1 => Some(&names[0]),
            _ => None,
        }
    }

    /// The `id:` of an object: the string (or bare identifier) its `id` field holds.
    pub fn id(&self) -> Option<&str> {
        let field = self.field("id")?;
        match &field.value.kind {
            Kind::Str(s) => Some(s),
            Kind::Ident(s) => Some(s),
            _ => None,
        }
    }

    /// The nodes inside this one, in source order. A [`Loc`] step indexes this list.
    pub fn children(&self) -> Vec<&Node> {
        let mut out: Vec<&Node> = Vec::new();
        self.for_each_child(&mut |child| out.push(child));
        out
    }

    /// Each of [`children`](Self::children) in order, without collecting them.
    pub fn for_each_child<'a>(&'a self, f: &mut dyn FnMut(&'a Node)) {
        let mut out = Push(f);
        match &self.kind {
            Kind::Number(_) | Kind::Str(_) | Kind::Name(_) | Kind::Color(_) | Kind::Ident(_) | Kind::Error => {}
            Kind::Call { callee, args, .. } => {
                out.push(callee);
                out.extend(args.iter());
            }
            Kind::Object { fields, .. } => out.extend(fields.iter().map(|f| &f.value)),
            Kind::Array { items, .. } | Kind::Paren { items, .. } => out.extend(items.iter()),
            Kind::Index { base, index, .. } => {
                out.push(base);
                out.push(index);
            }
            Kind::Member { base, .. } => out.push(base),
            Kind::Entry { value, .. } => out.push(value),
            Kind::Unary { operand, .. } => out.push(operand),
            Kind::Chain { first, rest } => {
                out.push(first);
                out.extend(rest.iter().map(|l| &l.operand));
            }
            Kind::Assign { target, value, .. } => {
                out.push(target);
                out.push(value);
            }
            Kind::Let { value, .. } => out.extend(value.iter().map(|v| &**v)),
            Kind::Fn { body, .. } => out.push(body),
            Kind::Use { path } => out.push(path),
            Kind::Block(block) => out.extend(block.stmts.iter()),
            Kind::If { cond, then, otherwise } => {
                out.push(cond);
                out.push(then);
                out.extend(otherwise.iter().map(|o| &**o));
            }
            Kind::For { iter, body, .. } => {
                out.push(iter);
                out.push(body);
            }
            Kind::While { cond, body } => {
                out.push(cond);
                out.push(body);
            }
            Kind::Loop { body } | Kind::Ok { body } => out.push(body),
            Kind::Match { subject, arms, .. } => {
                out.push(subject);
                for arm in arms {
                    out.push(&arm.pattern);
                    out.push(&arm.body);
                }
            }
            Kind::Try { body, handler } => {
                out.push(body);
                out.extend(handler.iter().map(|h| &**h));
            }
            Kind::Jump { value, .. } => out.extend(value.iter().map(|v| &**v)),
        }
    }

    /// The node at `loc` below this one.
    pub fn at(&self, loc: &[usize]) -> Option<&Node> {
        let mut node = self;
        for &step in loc {
            node = node.child(step)?;
        }
        Some(node)
    }

    /// Child `index` of [`children`](Self::children).
    pub fn child(&self, index: usize) -> Option<&Node> {
        let (mut at, mut found) = (0, None);
        self.for_each_child(&mut |child| {
            if at == index {
                found = Some(child);
            }
            at += 1;
        });
        found
    }

    /// Visit this node and everything inside it, depth first, in source order.
    pub fn walk<'a>(&'a self, loc: &Loc, f: &mut dyn FnMut(&Loc, &'a Node)) {
        self.walk_at(&mut loc.clone(), f);
    }

    /// [`walk`](Self::walk) with one address that each step extends and takes back.
    fn walk_at<'a>(&'a self, loc: &mut Loc, f: &mut dyn FnMut(&Loc, &'a Node)) {
        f(loc, self);
        let mut i = 0;
        self.for_each_child(&mut |child| {
            loc.0.push(i);
            child.walk_at(&mut *loc, &mut *f);
            loc.0.pop();
            i += 1;
        });
    }

    /// The value one step below this one.
    fn step(&self, step: &Step) -> Option<(usize, &Node)> {
        match step {
            Step::Field(name) => {
                let (_, fields) = self.object()?;
                let i = fields.iter().position(|f| f.name.as_deref() == Some(name))?;
                Some((i, &fields[i].value))
            }
            Step::Index(i) => match &self.kind {
                Kind::Array { items, .. } | Kind::Paren { items, .. } => items.get(*i).map(|n| (*i, n)),
                Kind::Call { args, .. } => args.get(*i).map(|n| (*i + 1, n)),
                Kind::Block(block) => block.stmts.get(*i).map(|n| (*i, n)),
                _ => None,
            },
            Step::Id(id) => {
                let elements: Vec<(usize, &Node)> = match &self.kind {
                    Kind::Array { items, .. } | Kind::Paren { items, .. } => items.iter().enumerate().collect(),
                    Kind::Call { args, .. } => args.iter().enumerate().map(|(i, n)| (i + 1, n)).collect(),
                    Kind::Block(block) => block.stmts.iter().enumerate().collect(),
                    Kind::Object { fields, .. } => fields.iter().map(|f| &f.value).enumerate().collect(),
                    _ => return None,
                };
                elements.into_iter().find(|(_, n)| n.id() == Some(id))
            }
        }
    }
}

/// A parsed file: its text and its tree. The text is the tree's source of truth;
/// every edit returns a new `Syntax`.
///
/// The parser sizes the tree for its thread's available stack. Walk, print
/// and drop it on a thread with at least as much stack available as at parse
/// entry, including when moving a tree between threads.
#[derive(Clone, Debug, PartialEq)]
pub struct Syntax {
    diagnostics: Vec<SyntaxError>,
    source: String,
    root: Node,
    units: UnitTable,
}

/// Parse a whole file.
pub fn parse(source: &str) -> Result<Syntax, SyntaxError> {
    parse_with(source, &UnitTable::standard())
}

/// Parse a whole file with the host's registered number suffixes, kept for edits.
pub fn parse_with(source: &str, units: &UnitTable) -> Result<Syntax, SyntaxError> {
    let origin = 0u8;
    let marker = std::hint::black_box(&origin) as *const u8 as usize;
    parse_with_budget(source, units, marker, makepad_stack_budget::native_stack_budget(marker))
}

fn parse_with_budget(source: &str, units: &UnitTable, origin: usize, budget: usize) -> Result<Syntax, SyntaxError> {
    let (root, diagnostics) = parse::parse_file(source, units, origin, budget)?;
    Ok(Syntax { diagnostics, source: source.to_string(), root, units: units.clone() })
}

impl Syntax {
    /// Nodes skipped to keep deeply nested input safe to edit.
    pub fn diagnostics(&self) -> &[SyntaxError] { &self.diagnostics }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// The file as a block of statements.
    pub fn root(&self) -> &Node {
        &self.root
    }

    pub fn statements(&self) -> &[Node] {
        &self.root.block().expect("the root is a block").stmts
    }

    /// The tree written back out: each node's text with the source gaps (comments,
    /// whitespace, separators) between them. Equal to [`source`](Self::source).
    pub fn print(&self) -> String {
        let mut out = String::with_capacity(self.source.len());
        print_node(&self.source, &self.root, 0..self.source.len(), &mut out);
        out
    }

    pub fn text(&self, node: &Node) -> &str {
        node.text(&self.source)
    }

    pub fn node(&self, loc: &Loc) -> Option<&Node> {
        self.root.at(&loc.0)
    }

    /// Visit every node, depth first, in source order.
    pub fn walk<'a>(&'a self, f: &mut dyn FnMut(&Loc, &'a Node)) {
        self.root.walk(&Loc::default(), f);
    }

    /// Every call whose callee is the path `callee` (`game.model`), anywhere in
    /// the file, in source order.
    pub fn find_calls(&self, callee: &str) -> Vec<Loc> {
        let mut out = Vec::new();
        self.walk(&mut |loc, node| {
            if node.callee_path() == Some(callee) {
                out.push(loc.clone());
            }
        });
        out
    }

    /// Every `let name = ...` / `var name = ...` / `fn name(...)` binding `name`.
    pub fn find_lets(&self, name: &str) -> Vec<Loc> {
        let mut out = Vec::new();
        self.walk(&mut |loc, node| match &node.kind {
            Kind::Let { names, .. } if names.iter().any(|n| n == name) => out.push(loc.clone()),
            Kind::Fn { name: Some(n), .. } if n == name => out.push(loc.clone()),
            _ => {}
        });
        out
    }

    /// The first binding of `name` (see [`find_lets`](Self::find_lets)).
    pub fn find_let(&self, name: &str) -> Option<Loc> {
        self.find_lets(name).into_iter().next()
    }

    /// Every object whose `id:` field is `id` (an element of a data list, a
    /// call argument, a field value).
    pub fn find_by_id(&self, id: &str) -> Vec<Loc> {
        let mut out = Vec::new();
        self.walk(&mut |loc, node| {
            if node.id() == Some(id) {
                out.push(loc.clone());
            }
        });
        out
    }

    /// The node `steps` below `from`.
    pub fn at_path(&self, from: &Loc, steps: &[Step]) -> Option<Loc> {
        let mut loc = from.clone();
        let mut node = self.node(from)?;
        for step in steps {
            let (index, next) = node.step(step)?;
            loc = loc.child(index);
            node = next;
        }
        Some(loc)
    }

    /// 1-based line and column of byte `at`.
    pub fn line_col(&self, at: usize) -> (usize, usize) {
        line_col(&self.source, at)
    }
}

fn print_node(source: &str, node: &Node, span: Range<usize>, out: &mut String) {
    // The node's own bytes are its children's bytes with the gaps between.
    let mut at = span.start;
    let put = |out: &mut String, upto: usize, at: &mut usize| {
        out.push_str(&source[*at..upto]);
        *at = upto;
    };
    // Object fields and match arms own bytes the generic child list does not
    // show (names, operators), which fall in the gaps; they are source text.
    for child in node.children() {
        put(out, child.span.start, &mut at);
        print_node(source, child, child.span.clone(), out);
        at = child.span.end;
    }
    put(out, span.end, &mut at);
}

/// 1-based line and column of byte `at` in `source`.
pub fn line_col(source: &str, at: usize) -> (usize, usize) {
    let at = at.min(source.len());
    let before = &source[..at];
    let line = before.matches('\n').count() + 1;
    let col = before.rfind('\n').map_or(before.chars().count(), |nl| before[nl + 1..].chars().count()) + 1;
    (line, col)
}

/// The string the whole tree covers, as one check that nodes nest in order
/// without overlap and stay inside their parent. Returns the first violation.
pub fn check_nesting(syntax: &Syntax) -> Result<(), String> {
    fn visit(node: &Node, parent: &Range<usize>, source: &str) -> Result<(), String> {
        if node.span.start < parent.start || node.span.end > parent.end || node.span.start > node.span.end {
            return Err(format!("node {:?} at {:?} is outside its parent {:?}", node.kind_name(), node.span, parent));
        }
        let mut at = node.span.start;
        for child in node.children() {
            if child.span.start < at {
                return Err(format!("{} at {:?} overlaps the node before it (ends at {at}) in {:?}", child.kind_name(), child.span, source.get(node.span.clone()).unwrap_or("")));
            }
            visit(child, &node.span, source)?;
            at = child.span.end;
        }
        Ok(())
    }
    visit(&syntax.root, &(0..syntax.source.len()), &syntax.source)
}

impl Node {
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            Kind::Error => "error",
            Kind::Number(_) => "number",
            Kind::Str(_) => "string",
            Kind::Name(_) => "name",
            Kind::Color(_) => "color",
            Kind::Ident(_) => "identifier",
            Kind::Call { .. } => "call",
            Kind::Object { .. } => "object",
            Kind::Array { .. } => "array",
            Kind::Paren { .. } => "group",
            Kind::Index { .. } => "index",
            Kind::Member { .. } => "member",
            Kind::Unary { .. } => "unary",
            Kind::Entry { .. } => "entry",
            Kind::Chain { .. } => "operators",
            Kind::Assign { .. } => "assignment",
            Kind::Let { .. } => "let",
            Kind::Fn { .. } => "fn",
            Kind::Use { .. } => "use",
            Kind::Block(_) => "block",
            Kind::If { .. } => "if",
            Kind::For { .. } => "for",
            Kind::While { .. } => "while",
            Kind::Loop { .. } => "loop",
            Kind::Match { .. } => "match",
            Kind::Try { .. } => "try",
            Kind::Ok { .. } => "ok",
            Kind::Jump { .. } => "jump",
        }
    }
}

#[cfg(test)]
mod tests;
