#![forbid(unsafe_code)]

//! WGSL's uniformity analysis: barriers and derivatives must be reached by all invocations
//! together or by none.
//!
//! A function becomes a graph. Its nodes are values, the contents of variables and points in
//! control flow, each with an edge to whatever it can differ between invocations by. A call that
//! needs uniformity fails when its node leads to [`NONUNIFORM`]; when it leads to what the
//! caller decides, the need becomes part of the function's [`Summary`] and is checked there.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use makepad_web_types::GpuError;

use crate::glsl_lex::Span;
use crate::wgsl_ast::*;
use crate::wgsl_check::{resolve_wgsl_type, CheckedWgslGlobal, WgslType};
use crate::wgsl_sema::{fail, ModuleDecls, BREAK, CONTINUE, NEXT, RETURN};

type Node = usize;

/// What may differ between invocations for any reason.
const NONUNIFORM: Node = 0;
/// The control flow a function is called in.
const ENTRY: Node = 1;

/// The value of parameter `i`.
const fn argument(i: usize) -> Node { 2 + 2 * i }

/// What the pointer parameter `i` points at when its function is called.
const fn contents(i: usize) -> Node { 3 + 2 * i }

/// What a function's caller must know, as the nodes its caller decides: those up to
/// `contents` of the last parameter.
struct Summary {
    /// These must be uniform.
    needs: Vec<Node>,
    /// The result differs with these.
    result: Vec<Node>,
    /// For each pointer parameter the function writes through: what it then points at.
    writes: Vec<(usize, Vec<Node>)>,
}

#[derive(Clone, Copy)]
enum Root {
    /// A function variable, or what a pointer parameter points at.
    Var(usize),
    /// Memory every invocation reads the same values from.
    Uniform,
    NonUniform,
}

/// A reference to `root` or (not `whole`) a part of it that `node` selects.
#[derive(Clone, Copy)]
struct Place {
    root: Root,
    node: Node,
    whole: bool,
}

#[derive(Clone, Copy)]
enum Val {
    Value(Node),
    Ref(Place),
    Ptr(Place),
}

enum Binding {
    /// A constant.
    Const,
    Value(Node),
    Ptr(Place),
    Var(usize),
    /// An entry point's parameter of this struct type.
    Inputs(usize),
    /// A parameter for a storage texture that shaders write too.
    Written,
}

#[derive(Clone, Copy)]
struct Variable {
    holds: Node,
    set_in: usize,
    /// Length of the undo log just after the assignment.
    written: usize,
}

/// Values of one variable on paths reaching the same point.
#[derive(Default)]
struct Incoming {
    /// At least one path left the variable as it was at the split.
    initial: bool,
    values: BTreeSet<Node>,
}

/// Paths that come together at one point.
struct Meet {
    /// The length of `log` where the paths part.
    log: usize,
    /// The number of variables there.
    vars: usize,
    /// Changes up to here have already contributed to a path.
    cursor: usize,
    reached: bool,
    incoming: BTreeMap<usize, Incoming>,
}

struct Analysis<'a> {
    ast: &'a WgslAst,
    decls: &'a ModuleDecls<'a>,
    globals: HashMap<&'a str, &'a CheckedWgslGlobal>,
    done: HashMap<&'a str, Rc<Summary>>,
    /// The index of each node's first edge, plus one.
    first: Vec<usize>,
    /// The target of each edge, and the next edge of the same node as in `first`.
    edges: Vec<(Node, usize)>,
    /// Remaining module budget. None means an edge exceeded the limit.
    edges_left: Option<usize>,
    scopes: Vec<HashMap<&'a str, Binding>>,
    /// What each variable holds, and the number of loops that was set in.
    vars: Vec<Variable>,
    /// What variables held before they were set.
    log: Vec<(usize, Variable)>,
    /// Assignments and restorations, so successive exits only visit what changed.
    changes: Vec<usize>,
    /// For the loops around here: what a variable holds when an iteration starts.
    loops: Vec<HashMap<usize, Node>>,
    breaks: Vec<Meet>,
    continues: Vec<Meet>,
    needs: Vec<(Node, &'a str, Span)>,
    results: Vec<Node>,
    /// The function's pointer parameters as (parameter, variable), with what they hold when it returns.
    pointers: Vec<(usize, usize, Vec<Node>)>,
}

/// Fails where a barrier or a derivative can be reached by only some invocations. `order`: the
/// functions, after those they call.
pub(crate) fn check_uniformity(ast: &WgslAst, decls: &ModuleDecls<'_>, order: &[usize]) -> Result<(), GpuError> {
    let mut a = Analysis {
        ast, decls, globals: decls.globals.iter().map(|g| (g.name.as_str(), g)).collect(), done: HashMap::new(),
        first: Vec::new(), edges: Vec::new(), edges_left: Some(decls.limits.max_ir_exprs), scopes: Vec::new(),
        vars: Vec::new(), log: Vec::new(), changes: Vec::new(), loops: Vec::new(),
        breaks: Vec::new(), continues: Vec::new(), needs: Vec::new(), results: Vec::new(), pointers: Vec::new(),
    };
    for &f in order {
        let f = &ast.functions[f];
        let summary = a.function(f)?;
        a.done.insert(&f.name, Rc::new(summary));
    }
    Ok(())
}

fn uniform_input(attrs: &[WgslAttr]) -> bool {
    attrs.iter().any(|a| matches!(a.builtin_name(), Some("workgroup_id" | "num_workgroups")))
}

fn is_written(ty: &WgslType) -> bool {
    matches!(ty, WgslType::StorageTexture { access: WgslAccess::ReadWrite, .. })
}

fn root_of(space: WgslAddrSpace) -> Root {
    match space {
        WgslAddrSpace::Uniform | WgslAddrSpace::Handle | WgslAddrSpace::Storage { read_write: false } => Root::Uniform,
        _ => Root::NonUniform,
    }
}

impl<'a> Analysis<'a> {
    fn function(&mut self, f: &'a WgslFnDecl) -> Result<Summary, GpuError> {
        let entry = f.attrs.iter().any(|a| matches!(a, WgslAttr::Vertex | WgslAttr::Fragment | WgslAttr::Compute));
        let given = argument(f.params.len());
        self.first.clear();
        self.first.resize(given, 0);
        self.edges.clear();
        self.vars.clear();
        self.log.clear();
        self.changes.clear();
        self.needs.clear();
        self.results.clear();
        self.pointers.clear();
        let mut scope = HashMap::new();
        for (i, p) in f.params.iter().enumerate() {
            let ty = resolve_wgsl_type(&p.ty, self.decls.aliases, self.decls.struct_map, self.decls.consts).ok();
            let binding = match ty {
                Some(WgslType::Struct(s)) if entry => Binding::Inputs(s),
                _ if entry && uniform_input(&p.attrs) => Binding::Const,
                _ if entry => Binding::Value(NONUNIFORM),
                Some(WgslType::Ptr(space, _)) => {
                    let root = if space == WgslAddrSpace::Function {
                        let var = self.var(contents(i));
                        self.pointers.push((i, var, Vec::new()));
                        Root::Var(var)
                    } else {
                        root_of(space)
                    };
                    Binding::Ptr(Place { root, node: argument(i), whole: true })
                }
                Some(ty) if is_written(&ty) => Binding::Written,
                _ => Binding::Value(argument(i)),
            };
            scope.insert(p.name.as_str(), binding);
        }
        self.scopes = vec![scope];
        let (_, exits) = self.block(ENTRY, &f.body);
        if exits & NEXT != 0 { self.leave(); }
        if self.edges_left.is_none() {
            return fail(f.span, format!("uniformity graph exceeds the edge limit of {}", self.decls.limits.max_ir_exprs));
        }

        let mut seen = vec![false; self.first.len()];
        for &(n, callee, span) in &self.needs {
            self.reach(n, &mut seen);
            if seen[NONUNIFORM] {
                return fail(span, format!("'{callee}' is called with values or in control flow that can differ between invocations"));
            }
        }
        let reached = |from: &[Node]| {
            let mut seen = vec![false; self.first.len()];
            for &n in from { self.reach(n, &mut seen); }
            (0..given).filter(|&n| seen[n]).collect()
        };
        Ok(Summary {
            needs: (0..given).filter(|&n| seen[n]).collect(),
            result: reached(&self.results),
            writes: self.pointers.iter()
                .filter(|(i, _, ends)| ends.iter().any(|&n| n != contents(*i)))
                .map(|(i, _, ends)| (*i, reached(ends)))
                .collect(),
        })
    }

    /// Marks in `seen` the nodes `from` leads to.
    fn reach(&self, from: Node, seen: &mut [bool]) {
        let mut open = vec![from];
        while let Some(n) = open.pop() {
            if std::mem::replace(&mut seen[n], true) { continue; }
            let mut edge = self.first[n];
            while edge != 0 {
                let (to, next) = self.edges[edge - 1];
                if !seen[to] { open.push(to); }
                edge = next;
            }
        }
    }

    /// A new node with edges to `to`.
    fn node(&mut self, to: &[Node]) -> Node {
        self.first.push(0);
        let n = self.first.len() - 1;
        for &t in to { self.edge(n, t); }
        n
    }

    fn edge(&mut self, from: Node, to: Node) {
        self.edges_left = self.edges_left.and_then(|left| left.checked_sub(1));
        if self.edges_left.is_none() { return; }
        self.edges.push((to, self.first[from]));
        self.first[from] = self.edges.len();
    }

    /// A node that differs between invocations when one of `of` does.
    fn join(&mut self, of: &[Node]) -> Node {
        if of.contains(&NONUNIFORM) { return NONUNIFORM; }
        if of.iter().all(|&n| n == of[0]) { return of[0]; }
        self.node(of)
    }

    // --- Variables ---

    fn var(&mut self, holds: Node) -> usize {
        self.vars.push(Variable { holds, set_in: self.loops.len(), written: 0 });
        self.vars.len() - 1
    }

    fn set(&mut self, var: usize, holds: Node) {
        self.log.push((var, self.vars[var]));
        self.changes.push(var);
        self.vars[var] = Variable { holds, set_in: self.loops.len(), written: self.log.len() };
    }

    fn read(&mut self, var: usize) -> Node {
        let Variable { mut holds, set_in, .. } = self.vars[var];
        for l in set_in..self.loops.len() {
            holds = match self.loops[l].get(&var) {
                Some(&n) => n,
                None => {
                    let n = self.node(&[holds]);
                    self.loops[l].insert(var, n);
                    n
                }
            };
        }
        holds
    }

    fn meet(&self) -> Meet {
        Meet { log: self.log.len(), vars: self.vars.len(), cursor: self.changes.len(), reached: false, incoming: BTreeMap::new() }
    }

    /// Merge the changes since the previous path. A rollback can expose an earlier
    /// assignment, or the value at the split if this path made no assignment.
    fn path(&mut self, meet: &mut Meet) {
        for i in meet.cursor..self.changes.len() {
            let var = self.changes[i];
            if var >= meet.vars { continue; }
            if self.vars[var].written <= meet.log {
                if let Some(input) = meet.incoming.get_mut(&var) { input.initial = true; }
            } else {
                let input = meet.incoming.entry(var).or_insert_with(|| Incoming { initial: meet.reached, ..Default::default() });
                input.values.insert(self.read(var));
            }
        }
        meet.cursor = self.changes.len();
        meet.reached = true;
    }

    /// Goes back to where the paths of `meet` part.
    fn part(&mut self, meet: &Meet) {
        while self.log.len() > meet.log {
            let Some((var, held)) = self.log.pop() else { break };
            self.vars[var] = held;
            self.changes.push(var);
        }
    }

    /// What the variables hold where the paths of `meet` come together, from where they part.
    fn met(&mut self, meet: Meet) -> Vec<(usize, Node)> {
        meet.incoming.into_iter().map(|(var, mut input)| {
            if input.initial { input.values.insert(self.read(var)); }
            let of: Vec<_> = input.values.into_iter().collect();
            (var, self.join(&of))
        }).collect()
    }

    fn resume(&mut self, meet: Meet) {
        self.part(&meet);
        for (var, n) in self.met(meet) { self.set(var, n); }
    }

    // --- Statements: where control flow stands after them, and how it can leave them ---

    fn block(&mut self, at: Node, body: &'a [WgslStmt]) -> (Node, u8) {
        self.scopes.push(HashMap::new());
        let end = self.stmts(at, body);
        self.scopes.pop();
        end
    }

    fn stmts(&mut self, mut at: Node, body: &'a [WgslStmt]) -> (Node, u8) {
        let mut exits = NEXT;
        for s in body {
            if self.edges_left.is_none() { break; }
            let (end, of) = self.stmt(at, s);
            at = end;
            exits = exits & !NEXT | of;
            if of & NEXT == 0 { break; }
        }
        (at, exits)
    }

    fn bind(&mut self, name: &'a str, b: Binding) {
        if let Some(scope) = self.scopes.last_mut() { scope.insert(name, b); }
    }

    fn stmt(&mut self, at: Node, s: &'a WgslStmt) -> (Node, u8) {
        match s {
            WgslStmt::Block(b) => return self.block(at, b),
            WgslStmt::Let { name, init, .. } => {
                let b = match self.expr(at, init) {
                    Val::Ptr(p) => Binding::Ptr(p),
                    v => Binding::Value(self.load(at, v)),
                };
                self.bind(name, b);
            }
            WgslStmt::Const { name, .. } => self.bind(name, Binding::Const),
            WgslStmt::Var { name, init, .. } => {
                let holds = init.as_ref().map_or(at, |e| self.value(at, e));
                let var = self.var(holds);
                self.bind(name, Binding::Var(var));
            }
            WgslStmt::Assign { lhs, op, rhs } => {
                let to = self.expr(at, lhs);
                let v = self.value(at, rhs);
                self.store(at, to, v, *op != WgslAssignOp::Assign);
            }
            WgslStmt::IncDec { target, .. } => {
                let to = self.expr(at, target);
                self.store(at, to, at, true);
            }
            WgslStmt::PhonyAssign(e) | WgslStmt::Expr(e) => { self.expr(at, e); }
            WgslStmt::ConstAssert(_) | WgslStmt::Discard => {}
            WgslStmt::If { cond, then_body, else_body } => {
                let by = self.value(at, cond);
                return self.branches(at, by, &[then_body, else_body]);
            }
            WgslStmt::Switch { expr, cases } => {
                let by = self.value(at, expr);
                let bodies: Vec<&[WgslStmt]> = cases.iter().map(|c| c.body.as_slice()).collect();
                self.breaks.push(self.meet());
                let (end, of) = self.branches(at, by, &bodies);
                let Some(meet) = self.breaks.pop() else { return (end, of) };
                return self.after_switch(at, end, of, meet);
            }
            WgslStmt::While { cond, body } => return self.looped(at, Some(cond), body, &[], None, None),
            WgslStmt::For { init, cond, update, body } => {
                self.scopes.push(HashMap::new());
                if let Some(init) = init { self.stmt(at, init); }
                let end = self.looped(at, cond.as_ref(), body, &[], update.as_deref(), None);
                self.scopes.pop();
                return end;
            }
            WgslStmt::Loop { body, continuing, break_if } => return self.looped(at, None, body, continuing, None, break_if.as_ref()),
            WgslStmt::Break | WgslStmt::Continue => {
                let leaves = matches!(s, WgslStmt::Break);
                let Some(mut meet) = (if leaves { &mut self.breaks } else { &mut self.continues }).pop() else { return (at, NEXT) };
                self.path(&mut meet);
                (if leaves { &mut self.breaks } else { &mut self.continues }).push(meet);
                return (at, if leaves { BREAK } else { CONTINUE });
            }
            WgslStmt::Return(e) => {
                if let Some(e) = e {
                    let v = self.value(at, e);
                    self.results.push(v);
                }
                self.leave();
                return (at, RETURN);
            }
        }
        (at, NEXT)
    }

    /// Records what the pointer parameters point at as the function returns.
    fn leave(&mut self) {
        for i in 0..self.pointers.len() {
            let holds = self.read(self.pointers[i].1);
            self.pointers[i].2.push(holds);
        }
    }

    fn store(&mut self, at: Node, to: Val, v: Node, reads: bool) {
        let Val::Ref(Place { root: Root::Var(var), node, whole }) = to else { return };
        let mut of = vec![at, node, v];
        if reads || !whole { of.push(self.read(var)); }
        let holds = self.join(&of);
        self.set(var, holds);
    }

    /// Runs one of `bodies`, chosen by the value `by`.
    fn branches(&mut self, at: Node, by: Node, bodies: &[&'a [WgslStmt]]) -> (Node, u8) {
        let mut meet = self.meet();
        let mut ends = Vec::with_capacity(bodies.len());
        let mut exits = 0;
        for body in bodies {
            let (end, of) = self.block(by, body);
            if of & NEXT != 0 { self.path(&mut meet); }
            self.part(&meet);
            ends.push(end);
            exits |= of;
        }
        self.resume(meet);
        (if exits == NEXT { at } else { self.join(&ends) }, exits)
    }

    /// Lets the cases that `break` join those that end.
    fn after_switch(&mut self, at: Node, end: Node, exits: u8, mut breaks: Meet) -> (Node, u8) {
        if exits & BREAK == 0 { return (end, exits); }
        if exits & NEXT != 0 { self.path(&mut breaks); }
        self.resume(breaks);
        let exits = exits & !BREAK | NEXT;
        (if exits == NEXT { at } else { end }, exits)
    }

    /// `for` and `while` are a `loop` whose body starts with `if !cond { break; }`.
    fn looped(
        &mut self, at: Node, cond: Option<&'a WgslExpr>, body: &'a [WgslStmt], continuing: &'a [WgslStmt],
        update: Option<&'a WgslStmt>, break_if: Option<&'a WgslExpr>,
    ) -> (Node, u8) {
        let head = self.node(&[at]);
        self.loops.push(HashMap::new());
        self.scopes.push(HashMap::new());
        let mut exit = self.meet();
        let mut start = head;
        if let Some(cond) = cond {
            start = self.value(head, cond);
            self.path(&mut exit);
        }
        self.breaks.push(exit);
        self.continues.push(self.meet());
        let (mut end, exits) = self.stmts(start, body);
        let (Some(mut next), Some(mut exit)) = (self.continues.pop(), self.breaks.pop()) else { return (at, NEXT) };
        if exits & NEXT != 0 { self.path(&mut next); }
        // What the body never reaches does not run.
        let mut last = BTreeMap::new();
        if next.reached {
            self.resume(next);
            self.scopes.push(HashMap::new());
            end = self.stmts(end, continuing).0;
            if let Some(update) = update { end = self.stmt(end, update).0; }
            if let Some(e) = break_if { end = self.value(end, e); }
            self.scopes.pop();
            for &(var, _) in &self.log[exit.log..] {
                if var < exit.vars { last.insert(var, self.vars[var].holds); }
            }
            if break_if.is_some() { self.path(&mut exit); }
        }
        self.scopes.pop();
        self.edge(head, end);
        let ends = exit.reached;
        self.part(&exit);
        let mut met = self.met(exit);
        // A path that leaves without setting a variable leaves what an iteration before it set.
        let left: Vec<usize> = last.keys().copied().filter(|var| met.binary_search_by_key(var, |m| m.0).is_err()).collect();
        for var in left { met.push((var, self.read(var))); }
        let heads = self.loops.pop().unwrap_or_default();
        for (var, n) in last {
            if let Some(&h) = heads.get(&var) { self.edge(h, n); }
        }
        for (var, n) in met { self.set(var, n); }
        let exits = exits & RETURN | if ends { NEXT } else { 0 };
        (if exits == NEXT { at } else { head }, exits)
    }

    // --- Expressions, evaluated in control flow `at` ---

    fn value(&mut self, at: Node, e: &'a WgslExpr) -> Node {
        let v = self.expr(at, e);
        self.load(at, v)
    }

    fn load(&mut self, at: Node, v: Val) -> Node {
        match v {
            Val::Value(n) | Val::Ptr(Place { node: n, .. }) => n,
            Val::Ref(p) => {
                let holds = self.holds(at, p);
                self.join(&[at, p.node, holds])
            }
        }
    }

    /// What `p`'s root holds.
    fn holds(&mut self, at: Node, p: Place) -> Node {
        match p.root {
            Root::Var(var) => self.read(var),
            Root::Uniform => at,
            Root::NonUniform => NONUNIFORM,
        }
    }

    fn lookup(&self, name: &str) -> Option<&Binding> {
        self.scopes.iter().rev().find_map(|s| s.get(name))
    }

    fn expr(&mut self, at: Node, e: &'a WgslExpr) -> Val {
        match &e.kind {
            WgslExprKind::Ident(name) => self.ident(at, name),
            WgslExprKind::Unary(WgslUnaryOp::AddrOf, a) => match self.expr(at, a) {
                Val::Ref(p) => Val::Ptr(p),
                v => v,
            },
            WgslExprKind::Unary(WgslUnaryOp::Deref, a) => match self.expr(at, a) {
                Val::Ptr(p) => Val::Ref(p),
                v => v,
            },
            WgslExprKind::Unary(_, a) | WgslExprKind::Bitcast { arg: a, .. } => Val::Value(self.value(at, a)),
            WgslExprKind::Binary(WgslBinOp::And | WgslBinOp::Or, a, b) => {
                let by = self.value(at, a);
                Val::Value(self.value(by, b))
            }
            WgslExprKind::Binary(_, a, b) => {
                let (a, b) = (self.value(at, a), self.value(at, b));
                Val::Value(self.join(&[a, b]))
            }
            WgslExprKind::Index(base, i) => {
                let base = self.expr(at, base);
                let i = self.value(at, i);
                self.select(base, i)
            }
            WgslExprKind::Field(base, member) => {
                if let WgslExprKind::Ident(name) = &base.kind {
                    if let Some(&Binding::Inputs(s)) = self.lookup(name) {
                        let of = &self.ast.structs[s].fields;
                        return Val::Value(if of.iter().any(|f| f.name == *member && uniform_input(&f.attrs)) { at } else { NONUNIFORM });
                    }
                }
                let base = self.expr(at, base);
                self.select(base, at)
            }
            WgslExprKind::Call { callee, args } => self.call(at, callee, args, e.span),
            WgslExprKind::TypeCall { args, .. } => {
                let mut of = vec![at];
                for a in args { of.push(self.value(at, a)); }
                Val::Value(self.join(&of))
            }
            _ => Val::Value(at),
        }
    }

    fn ident(&mut self, at: Node, name: &str) -> Val {
        let place = |root| Val::Ref(Place { root, node: at, whole: true });
        match self.lookup(name) {
            Some(Binding::Const | Binding::Written) => Val::Value(at),
            Some(&Binding::Value(n)) => Val::Value(self.join(&[at, n])),
            Some(&Binding::Ptr(p)) => Val::Ptr(Place { node: self.join(&[at, p.node]), ..p }),
            Some(&Binding::Var(var)) => place(Root::Var(var)),
            Some(Binding::Inputs(_)) => Val::Value(NONUNIFORM),
            None => match self.globals.get(name) {
                Some(g) if g.space != WgslAddrSpace::Handle => place(root_of(g.space)),
                _ => Val::Value(at),
            },
        }
    }

    /// A part of `base`, chosen by `by`.
    fn select(&mut self, base: Val, by: Node) -> Val {
        match base {
            Val::Value(n) => Val::Value(self.join(&[n, by])),
            Val::Ref(p) | Val::Ptr(p) => Val::Ref(Place { node: self.join(&[p.node, by]), whole: false, ..p }),
        }
    }

    fn call(&mut self, at: Node, callee: &'a str, args: &'a [WgslExpr], span: Span) -> Val {
        let vals: Vec<Val> = args.iter().map(|a| self.expr(at, a)).collect();
        let Some(summary) = self.done.get(callee).cloned() else {
            let of: Vec<Node> = vals.into_iter().map(|v| self.load(at, v)).chain([at]).collect();
            return self.builtin(at, callee, args, &of, span);
        };
        // The callee's nodes as they are for this call.
        let mut given = vec![NONUNIFORM, at];
        for &v in &vals {
            given.push(self.load(at, v));
            given.push(if let Val::Ptr(p) = v { self.holds(at, p) } else { at });
        }
        self.needs.extend(summary.needs.iter().map(|&n| (given[n], callee, span)));
        for (i, holds) in &summary.writes {
            let Val::Ptr(Place { root: Root::Var(var), node, whole }) = vals[*i] else { continue };
            let mut of: Vec<Node> = holds.iter().map(|&n| given[n]).chain([at, node]).collect();
            if !whole { of.push(given[contents(*i)]); }
            let holds = self.join(&of);
            self.set(var, holds);
        }
        let of: Vec<Node> = summary.result.iter().map(|&n| given[n]).chain([at]).collect();
        Val::Value(self.join(&of))
    }

    /// `of`: its arguments and `at`.
    fn builtin(&mut self, at: Node, name: &'a str, args: &[WgslExpr], of: &[Node], span: Span) -> Val {
        Val::Value(match name {
            "workgroupBarrier" | "storageBarrier" | "textureBarrier" => {
                self.needs.push((at, name, span));
                at
            }
            "workgroupUniformLoad" => {
                self.needs.extend(of.iter().map(|&n| (n, name, span)));
                at
            }
            "textureSample" | "textureSampleBias" | "textureSampleCompare" | "dpdx" | "dpdy" | "fwidth" | "dpdxCoarse" | "dpdyCoarse"
            | "fwidthCoarse" | "dpdxFine" | "dpdyFine" | "fwidthFine" => {
                if !self.ast.unchecked.contains(&span) { self.needs.push((at, name, span)); }
                NONUNIFORM
            }
            "textureLoad" if matches!(args.first().map(|a| &a.kind), Some(WgslExprKind::Ident(t)) if self.is_written(t)) => NONUNIFORM,
            _ if name.starts_with("atomic") => NONUNIFORM,
            _ => self.join(of),
        })
    }

    /// Whether `texture` is a storage texture that shaders write too.
    fn is_written(&self, texture: &str) -> bool {
        match self.lookup(texture) {
            Some(b) => matches!(b, Binding::Written),
            None => self.globals.get(texture).is_some_and(|g| is_written(&g.ty)),
        }
    }
}
