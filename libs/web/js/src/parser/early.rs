//! Static semantics of a single function. Each child has already been checked,
//! so only its free names cross the boundary, even when its AST is gone.

use super::*;
use crate::bytecode::{DirectEvalSite, EvalBinding};
use crate::fast_hash::FastHashMap;
use crate::lazy::{LC_ALLOW_SUPER_CALL, LC_CLASS_INITIALIZER, LC_IN_FUNCTION, LC_SELF_BINDING};
use crate::scope::{collect_annex_b_functions, declared_function};

/// The body declarations are invisible to parameter defaults. A named
/// expression's own binding is visible to both and can be shadowed by either.
pub(super) fn check_function(
    ast: &Ast,
    id: FuncNodeId,
    atoms: &AtomTable,
    ctx: u8,
    root: bool,
    imports: &[ImportSpec],
    site: Option<&DirectEvalSite>,
) -> PResult<Box<[Atom]>> {
    let node = ast.func(id);
    let (params, body, vars) = node.parsed();
    let mut check = Check {
        ast, atoms, node, ctx, strict: node.strict, in_params: true, line: node.line,
        arrow: node.kind == FuncKind::Arrow,
        outer_private: root.then(|| site.map_or(&[][..], |s| s.bindings.as_slice())),
        bindings: Vec::new(), head: FastHashMap::default(), labels: Vec::new(),
        loops: 0, switches: 0, pending: Vec::new(),
        free: Vec::new(), seen: FastHashSet::default(),
    };
    if let Some(name) = node.name.filter(|_| ctx & LC_SELF_BINDING != 0) {
        check.bind(name, Binding::Var);
    }
    let body_scope = check.bindings.len();
    let mut names = Vec::new();
    for p in params {
        for &name in p.bound_names(&mut names) {
            check.bind(name, Binding::Var);
        }
    }
    for p in params {
        check.pattern(p, PatternUse::Binding)?;
    }
    check.in_params = false;

    for &name in vars {
        check.bind(name, Binding::Var);
    }
    for import in imports {
        check.declare(import.local, Binding::Lexical, body_scope)?;
    }
    check.hoist(body, body_scope, true)?;
    if let Some(site) = site.filter(|_| !node.strict) {
        // Sloppy eval declares its vars in the caller's variable environment.
        // Object environments and simple catch parameters do not block them.
        for b in &site.bindings {
            if b.kind.is_lexical() && !b.is_simple_catch
                && site.envs[..b.env_depth as usize].iter().all(|env| env.is_with)
                && check.lookup(b.name).is_some_and(|i| check.bindings[i].kind == Binding::Var)
            {
                return check.duplicate(b.name);
            }
        }
    }
    if !node.strict {
        let mut lex = check.bindings[body_scope..].iter()
            .filter(|b| b.kind == Binding::Lexical).map(|b| b.name).collect();
        let mut annex = Vec::new();
        collect_annex_b_functions(ast, body, &mut lex, false, &mut annex);
        for (_, name) in annex { check.bind(name, Binding::Var); }
    }
    check.list(body)?;
    Ok(check.free.into_boxed_slice())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Binding {
    Var,
    Lexical,
    /// Sloppy, plain block functions may be repeated.
    BlockFunction,
    /// A simple catch parameter allows a var unless an outer lexical blocks it.
    SimpleCatch,
}

struct Local {
    name: Atom,
    kind: Binding,
    shadowed: Option<usize>,
}

#[derive(Clone, Copy)]
enum PatternUse {
    Binding,
    Var,
    Assignment,
}

struct Check<'a> {
    ast: &'a Ast,
    atoms: &'a AtomTable,
    node: &'a FuncNode,
    ctx: u8,
    strict: bool,
    arrow: bool,
    /// Only a parse root can reject private references that have escaped
    /// every class. A direct eval can also see its caller's private names.
    outer_private: Option<&'a [EvalBinding]>,
    in_params: bool,
    line: u32,
    bindings: Vec<Local>,
    head: FastHashMap<Atom, usize>,
    labels: Vec<(Atom, bool)>,
    loops: usize,
    switches: usize,
    pending: Vec<ExprId>,
    free: Vec<Atom>,
    seen: FastHashSet<Atom>,
}

/// Short functions typically need neither hash table. Index larger lists
/// once, so a bundle wrapper's declarations and references stay linear.
const LINEAR: usize = 8;

impl Check<'_> {
    fn err<T>(&self, message: impl Into<String>) -> PResult<T> {
        Err(ParseError { message: message.into(), line: self.line })
    }

    fn duplicate<T>(&self, name: Atom) -> PResult<T> {
        self.err(format!("Identifier '{}' has already been declared", self.atoms.to_rc(name)))
    }

    fn lookup(&self, name: Atom) -> Option<usize> {
        if self.head.is_empty() {
            self.bindings.iter().rposition(|b| b.name == name)
        } else {
            self.head.get(&name).copied()
        }
    }

    fn bind(&mut self, name: Atom, kind: Binding) {
        let i = self.bindings.len();
        if i == LINEAR && self.head.is_empty() {
            self.head.extend(self.bindings.iter().enumerate().map(|(i, b)| (b.name, i)));
        }
        let shadowed = if self.head.is_empty() { self.lookup(name) } else { self.head.insert(name, i) };
        self.bindings.push(Local { name, kind, shadowed });
    }

    fn leave(&mut self, mark: usize) {
        if self.head.is_empty() {
            self.bindings.truncate(mark);
            return;
        }
        while self.bindings.len() > mark {
            let b = self.bindings.pop().unwrap();
            if let Some(prev) = b.shadowed {
                self.head.insert(b.name, prev);
            } else {
                self.head.remove(&b.name);
            }
        }
    }

    fn declare(&mut self, name: Atom, kind: Binding, mark: usize) -> PResult<()> {
        if let Some(i) = self.lookup(name).filter(|&i| i >= mark) {
            if self.bindings[i].kind == kind && matches!(kind, Binding::Var | Binding::BlockFunction) {
                return Ok(());
            }
            return self.duplicate(name);
        }
        self.bind(name, kind);
        Ok(())
    }

    fn var(&self, name: Atom) -> PResult<()> {
        let mut at = self.lookup(name);
        while let Some(i) = at {
            let local = &self.bindings[i];
            match local.kind {
                Binding::Var => return Ok(()),
                Binding::SimpleCatch => at = local.shadowed,
                _ => return self.duplicate(name),
            }
        }
        Ok(())
    }

    fn hoist(&mut self, body: &[StmtId], mark: usize, top: bool) -> PResult<()> {
        let ast = self.ast;
        let mut names = Vec::new();
        for &s in body {
            self.line = ast.stmt_lines[s.0 as usize];
            match ast.stmt(s) {
                Stmt::VarDecl(k, decls) if *k != VarKind::Var => {
                    for (p, _) in decls {
                        for &name in p.bound_names(&mut names) {
                            self.declare(name, Binding::Lexical, mark)?;
                        }
                    }
                }
                Stmt::ClassDecl(c) => {
                    if let Some(name) = ast.class(*c).name {
                        self.declare(name, Binding::Lexical, mark)?;
                    }
                }
                Stmt::FuncDecl(_) | Stmt::Labeled(..) => {
                    let Some(f) = declared_function(ast, s) else { continue };
                    let f = ast.func(f);
                    let Some(name) = f.name else { continue };
                    let kind = if top && self.node.kind != FuncKind::Module {
                        Binding::Var
                    } else if !self.strict && !f.is_async && !f.is_generator {
                        Binding::BlockFunction
                    } else {
                        Binding::Lexical
                    };
                    self.declare(name, kind, mark)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn reference(&mut self, name: Atom) -> PResult<()> {
        if name == Atom::ARGUMENTS {
            if self.ctx & LC_CLASS_INITIALIZER != 0 {
                return self.err("arguments is unavailable in class initializers");
            }
            if !matches!(self.node.kind, FuncKind::Script | FuncKind::Module | FuncKind::Arrow) {
                return Ok(());
            }
        }
        if !self.arrow && matches!(name, Atom::THIS | Atom::NEW_TARGET | Atom::ACTIVE_CTOR) {
            return Ok(());
        }
        if self.lookup(name).is_some() { return Ok(()); }
        if let Some(outer) = self.outer_private {
            if self.atoms.as_str(name).is_some_and(|s| s.starts_with('#'))
                && !outer.iter().any(|b| b.name == name)
            {
                return self.err(format!("Private member {} is not declared", self.atoms.to_rc(name)));
            }
        }
        if self.free.len() <= LINEAR {
            if self.free.contains(&name) { return Ok(()); }
            self.free.push(name);
            if self.free.len() > LINEAR { self.seen.extend(self.free.iter().copied()); }
        } else if self.seen.insert(name) {
            self.free.push(name);
        }
        Ok(())
    }

    fn child(&mut self, id: FuncNodeId) -> PResult<()> {
        for &name in self.ast.func(id).free() {
            self.reference(name)?;
        }
        Ok(())
    }

    fn pattern(&mut self, p: &Pattern, usage: PatternUse) -> PResult<()> {
        match p {
            Pattern::Name(n) => match usage {
                PatternUse::Binding => {}
                PatternUse::Var => self.var(*n)?,
                PatternUse::Assignment => self.reference(*n)?,
            },
            Pattern::Target(t) => self.expr(*t)?,
            Pattern::Default(p, value) => {
                self.pattern(p, usage)?;
                self.expr(*value)?;
            }
            Pattern::Rest(p) => self.pattern(p, usage)?,
            Pattern::Array(items) => {
                for p in items.iter().flatten() { self.pattern(p, usage)?; }
            }
            Pattern::Object(props, rest) => {
                for (_, key, p) in props {
                    if let Some(e) = key { self.expr(*e)?; }
                    self.pattern(p, usage)?;
                }
                if let Some(p) = rest { self.pattern(p, usage)?; }
            }
        }
        Ok(())
    }

    fn list(&mut self, body: &[StmtId]) -> PResult<()> {
        for &s in body { self.stmt(s)?; }
        Ok(())
    }

    fn loop_body(&mut self, body: StmtId) -> PResult<()> {
        self.loops += 1;
        self.stmt(body)?;
        self.loops -= 1;
        Ok(())
    }

    fn lexical_pattern(&mut self, p: &Pattern) -> PResult<()> {
        let mark = self.bindings.len();
        for &name in p.bound_names(&mut Vec::new()) {
            self.declare(name, Binding::Lexical, mark)?;
        }
        self.pattern(p, PatternUse::Binding)
    }

    fn head(&mut self, head: &ForInHead, of: bool) -> PResult<()> {
        match head {
            ForInHead::Pattern(p) => self.pattern(p, PatternUse::Assignment),
            ForInHead::Decl(VarKind::Var, p) => self.pattern(p, PatternUse::Var),
            ForInHead::Decl(_, p) => self.lexical_pattern(p),
            ForInHead::VarInit(n, e) => {
                if of { return self.err("Invalid for-of loop initializer"); }
                self.var(*n)?;
                self.expr(*e)
            }
            ForInHead::Target(e) => self.expr(*e),
        }
    }

    fn catch(&mut self, param: &Pattern, handler: StmtId) -> PResult<()> {
        let mark = self.bindings.len();
        if let Some(name) = param.name() {
            self.bind(name, Binding::SimpleCatch);
        } else {
            self.lexical_pattern(param)?;
        }
        // The catch block cannot redeclare the parameter, but its declarations
        // are invisible in defaults of the parameter itself.
        let Stmt::Block(body) = self.ast.stmt(handler) else { unreachable!() };
        self.hoist(body, mark, false)?;
        self.list(body)?;
        self.leave(mark);
        Ok(())
    }

    fn stmt(&mut self, mut id: StmtId) -> PResult<()> {
        let ast = self.ast;
        // The grammar accepts arbitrarily long else-if chains.
        while let Stmt::If(test, then, other) = *ast.stmt(id) {
            self.expr(test)?;
            self.stmt(then)?;
            let Some(other) = other else { return Ok(()) };
            id = other;
        }
        self.line = ast.stmt_lines[id.0 as usize];
        match ast.stmt(id) {
            Stmt::Empty | Stmt::Return(None) => {}
            Stmt::If(..) => unreachable!(),
            Stmt::Expr(e) | Stmt::ExportDefault(e) | Stmt::Throw(e) | Stmt::Return(Some(e)) => self.expr(*e)?,
            Stmt::FuncDecl(f) => self.child(*f)?,
            Stmt::ClassDecl(c) => self.class(*c)?,
            Stmt::VarDecl(kind, decls) => {
                let usage = if *kind == VarKind::Var { PatternUse::Var } else { PatternUse::Binding };
                for (p, value) in decls {
                    self.pattern(p, usage)?;
                    if let Some(e) = value { self.expr(*e)?; }
                }
            }
            Stmt::Block(body) => {
                let mark = self.bindings.len();
                self.hoist(body, mark, false)?;
                self.list(body)?;
                self.leave(mark);
            }
            Stmt::With(obj, body) => {
                self.expr(*obj)?;
                self.stmt(*body)?;
            }
            Stmt::While(test, body) => {
                self.expr(*test)?;
                self.loop_body(*body)?;
            }
            Stmt::DoWhile(body, test) => {
                self.loop_body(*body)?;
                self.expr(*test)?;
            }
            Stmt::For { init, test, update, body } => {
                let mark = self.bindings.len();
                match init {
                    Some(ForInit::Decl(d)) => {
                        self.hoist(std::slice::from_ref(d), mark, false)?;
                        self.stmt(*d)?;
                    }
                    Some(ForInit::Expr(e)) => self.expr(*e)?,
                    None => {}
                }
                if let Some(e) = test { self.expr(*e)?; }
                if let Some(e) = update { self.expr(*e)?; }
                self.loop_body(*body)?;
                self.leave(mark);
            }
            Stmt::ForOf { head, object, body, .. } | Stmt::ForIn { head, object, body } => {
                let mark = self.bindings.len();
                self.head(head, matches!(ast.stmt(id), Stmt::ForOf { .. }))?;
                self.expr(*object)?;
                self.loop_body(*body)?;
                self.leave(mark);
            }
            Stmt::Switch(disc, cases) => {
                self.expr(*disc)?;
                let mark = self.bindings.len();
                for case in cases {
                    self.hoist(&case.body, mark, false)?;
                }
                self.switches += 1;
                for case in cases {
                    if let Some(e) = case.test { self.expr(e)?; }
                    self.list(&case.body)?;
                }
                self.switches -= 1;
                self.leave(mark);
            }
            Stmt::Try { block, param, handler, finalizer } => {
                self.stmt(*block)?;
                if let Some(h) = handler {
                    match param {
                        Some(p) => self.catch(p, *h)?,
                        None => self.stmt(*h)?,
                    }
                }
                if let Some(f) = finalizer { self.stmt(*f)?; }
            }
            Stmt::Labeled(..) => {
                let mark = self.labels.len();
                while let Stmt::Labeled(name, target) = *ast.stmt(id) {
                    self.labels.push((name, false));
                    id = target;
                }
                if matches!(ast.stmt(id), Stmt::For { .. } | Stmt::ForIn { .. } | Stmt::ForOf { .. }
                    | Stmt::While(..) | Stmt::DoWhile(..))
                {
                    for (_, is_loop) in &mut self.labels[mark..] { *is_loop = true; }
                }
                self.stmt(id)?;
                self.labels.truncate(mark);
            }
            Stmt::Break(label) | Stmt::Continue(label) => {
                let cont = matches!(ast.stmt(id), Stmt::Continue(_));
                if let Some(name) = label {
                    if !self.labels.iter().any(|&(n, is_loop)| n == *name && (!cont || is_loop)) {
                        return self.err(format!("Undefined label '{}'", self.atoms.to_rc(*name)));
                    }
                } else if self.loops == 0 {
                    if cont { return self.err("Illegal continue statement: no surrounding iteration statement"); }
                    if self.switches == 0 { return self.err("Illegal break statement"); }
                }
            }
        }
        Ok(())
    }

    fn class(&mut self, id: ClassNodeId) -> PResult<()> {
        let c = self.ast.class(id);
        let mark = self.bindings.len();
        let strict = std::mem::replace(&mut self.strict, true);
        for &d in &c.decorators { self.expr(d)?; }
        if let Some(name) = c.name { self.bind(name, Binding::Lexical); }
        if let Some(base) = c.superclass { self.expr(base)?; }
        // Private names are visible throughout the class body, including in
        // earlier computed keys, but not in the heritage expression.
        for m in &c.members {
            if m.private { self.bind(m.key, Binding::Lexical); }
            if let Some(key) = m.storage { self.bind(key, Binding::Lexical); }
        }
        for (i, m) in c.members.iter().enumerate() {
            if c.ctor_index == i { self.child(c.ctor)?; }
            for &d in &m.decorators { self.expr(d)?; }
            if let Some(key) = m.computed { self.expr(key)?; }
            if let Some(f) = m.func { self.child(f)?; }
            if let Some(f) = m.setter { self.child(f)?; }
            if let Some(value) = m.value {
                // Initializer functions group static and instance fields.
                // Visit their values here in the original declaration order.
                let ctx = std::mem::replace(&mut self.ctx, LC_CLASS_INITIALIZER | LC_IN_FUNCTION);
                let arrow = std::mem::replace(&mut self.arrow, false);
                self.expr(value)?;
                self.ctx = ctx;
                self.arrow = arrow;
            }
        }
        if c.ctor_index == c.members.len() { self.child(c.ctor)?; }
        self.strict = strict;
        self.leave(mark);
        Ok(())
    }

    fn class_init(&mut self, init: &ClassInit) -> PResult<()> {
        match *init {
            ClassInit::Brand(name) | ClassInit::Block(name) => self.reference(name)?,
            ClassInit::Method { key, saved, .. } => {
                self.reference(key)?;
                self.reference(saved)?;
            }
            ClassInit::Field { key, computed, private, value, init_fn } => {
                if private {
                    self.reference(key)?;
                } else if let Some(name) = computed {
                    self.reference(name)?;
                }
                if let Some(e) = value { self.expr(e)?; }
                if let Some(name) = init_fn { self.reference(name)?; }
            }
        }
        Ok(())
    }

    fn object(&mut self, props: &[PropDef]) -> PResult<()> {
        let mut proto = false;
        for p in props {
            if let Some(key) = p.computed { self.expr(key)?; }
            match p.kind {
                PropKind::CoverInit(..) => return self.err("Invalid shorthand property initializer"),
                PropKind::Prototype(value) => {
                    if proto { return self.err("Duplicate __proto__ fields are not allowed in object literals"); }
                    proto = true;
                    self.expr(value)?;
                }
                PropKind::Spread(e) | PropKind::Value(e) => self.expr(e)?,
                PropKind::Method(f) | PropKind::Get(f) | PropKind::Set(f) => self.child(f)?,
            }
        }
        Ok(())
    }

    fn delete(&self, operand: ExprId) -> PResult<()> {
        let last = match self.ast.expr(operand) {
            Expr::Ident(_) if self.strict => return self.err("Delete of an unqualified identifier in strict mode"),
            Expr::Index(_, key) => Some(*key),
            Expr::OptionalChain { parts, .. } => match parts.last() {
                Some((_, ChainPart::Index(key))) => Some(*key),
                _ => None,
            },
            _ => None,
        };
        if last.is_some_and(|k| matches!(self.ast.expr(k), Expr::PrivateKey(_))) {
            return self.err("Cannot delete a private member");
        }
        Ok(())
    }

    fn elements<'a>(&mut self, items: impl DoubleEndedIterator<Item = &'a ExprId>) {
        let ast = self.ast;
        self.pending.extend(items.rev().map(|&id| match ast.expr(id) {
            Expr::Spread(e) => *e,
            _ => id,
        }));
    }

    /// The parser builds operator, assignment and postfix chains iteratively.
    /// Use a stack of pending operands so long chains cost no native frames.
    fn expr(&mut self, id: ExprId) -> PResult<()> {
        let ast = self.ast;
        let mark = self.pending.len();
        self.pending.push(id);
        while self.pending.len() > mark {
            let id = self.pending.pop().unwrap();
            self.line = ast.expr_lines[id.0 as usize];
            match ast.expr(id) {
                Expr::Ident(name) | Expr::PrivateKey(name) => self.reference(*name)?,
                Expr::HasPrivate(name, rhs) => {
                    self.reference(*name)?;
                    self.pending.push(*rhs);
                }
                Expr::This | Expr::SuperMember(_) => self.reference(Atom::THIS)?,
                Expr::SuperIndex(e) => {
                    self.reference(Atom::THIS)?;
                    self.pending.push(*e);
                }
                Expr::NewTarget => {
                    if self.ctx & LC_IN_FUNCTION == 0 { return self.err("new.target outside a function"); }
                    self.reference(Atom::NEW_TARGET)?;
                }
                Expr::SuperCall(args) => {
                    if self.ctx & LC_ALLOW_SUPER_CALL == 0 { return self.err("'super' keyword unexpected here"); }
                    self.reference(Atom::ACTIVE_CTOR)?;
                    self.reference(Atom::NEW_TARGET)?;
                    self.reference(Atom::THIS)?;
                    self.elements(args.iter());
                }
                Expr::Await(e) => {
                    if !self.node.is_async || self.in_params {
                        return self.err("await outside an async function body");
                    }
                    self.pending.push(*e);
                }
                Expr::Yield(value, _) => {
                    if !self.node.is_generator || self.in_params {
                        return self.err("yield outside a generator body");
                    }
                    if let Some(e) = value { self.pending.push(*e); }
                }
                Expr::Spread(_) => return self.err("Unexpected spread expression"),
                Expr::Array(items) => self.elements(items.iter().flatten()),
                Expr::Object(props) => self.object(props)?,
                Expr::Function(f) => self.child(*f)?,
                Expr::Class(c) => self.class(*c)?,
                Expr::ClassInit(init) => self.class_init(init)?,
                Expr::Unary(op, e) => {
                    if *op == UnOp::Delete { self.delete(*e)?; }
                    self.pending.push(*e);
                }
                // Targets have already been checked by the assignment,
                // update and loop-head productions.
                Expr::Update(_, _, e) => self.pending.push(*e),
                Expr::Binary(_, l, r) | Expr::Logical(_, l, r) | Expr::Index(l, r)
                | Expr::Assign(_, l, r) | Expr::LogicalAssign(_, l, r) => {
                    self.pending.extend([*r, *l]);
                }
                Expr::PatternAssign(p, value) => {
                    self.pattern(p, PatternUse::Assignment)?;
                    self.pending.push(*value);
                }
                Expr::Cond(test, yes, no) => self.pending.extend([*no, *yes, *test]),
                Expr::Call(callee, args, _) | Expr::New(callee, args, _) => {
                    self.elements(args.iter());
                    self.pending.push(*callee);
                }
                Expr::Member(e, _) => self.pending.push(*e),
                Expr::OptionalChain { base, parts } => {
                    for (_, part) in parts.iter().rev() {
                        match part {
                            ChainPart::Call(args, _) => self.elements(args.iter()),
                            ChainPart::Index(k) => self.pending.push(*k),
                            ChainPart::Member(_) => {}
                        }
                    }
                    self.pending.push(*base);
                }
                Expr::Template(lit) => {
                    self.pending.extend(lit.values.iter().rev().copied());
                    if let Some((tag, _)) = lit.tag { self.pending.push(tag); }
                }
                Expr::DynamicImport(spec, options, _) => {
                    if let Some(e) = options { self.pending.push(*e); }
                    self.pending.push(*spec);
                }
                Expr::Seq(items) => self.pending.extend(items.iter().rev().copied()),
                Expr::RegExp(_) | Expr::ImportMeta | Expr::Num(_) | Expr::BigInt(_) | Expr::Str(_)
                | Expr::StrUtf16(_) | Expr::Null | Expr::True | Expr::False => {}
            }
        }
        Ok(())
    }
}

#[test]
fn free_names_follow_source_order_across_scope_boundaries() {
    let source = r#"
        const probe = function self(a = initial) {
            var initial;
            { let local = hidden; () => local; }
            if (a) { function annex() { return deep; } }
            try {} catch ({x = fallback}) { x; }
            for (let x of items) { x; }
            switch (x) { case y: let x; break; }
            class C extends Base {
                #secret = field;
                [key]() { return () => this.#secret + method; }
                constructor() { super(ctor); }
                static z = tail;
            }
            return [self, annex, hidden, () => this.v + arguments[0] + new.target];
        };
    "#;
    for lazy in [true, false] {
        let mut atoms = AtomTable::new();
        let (ast, _) = parse_script_with_lazy(source, &mut atoms, lazy).unwrap();
        let name = atoms.intern("self");
        let probe = ast.funcs.iter().find(|f| f.name == Some(name)).unwrap();
        let free: Vec<_> = probe.free().iter().map(|&a| atoms.as_str(a).unwrap()).collect();
        assert_eq!(free, ["initial", "hidden", "deep", "fallback", "items", "x", "y",
            "Base", "field", "key", "method", "ctor", "tail"]);
    }
}

#[test]
fn arrow_free_names_include_implicit_and_private_bindings() {
    let mut atoms = AtomTable::new();
    let source = "class C extends Base { #p; constructor() { const run = () => [super(), this.#p, arguments, new.target]; } }";
    let (ast, _) = parse_script(source, &mut atoms).unwrap();
    let arrow = ast.funcs.iter().find(|f| f.kind == FuncKind::Arrow).unwrap();
    assert_eq!(arrow.free(), &[Atom::ACTIVE_CTOR, Atom::NEW_TARGET, Atom::THIS, atoms.intern("#p"), Atom::ARGUMENTS]);
}
