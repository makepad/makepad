//! The functions a text can call: every builtin under its Splash name, those that work with lists and functions of the VM
//! itself, the operators [`super::lower()`] writes as calls, and the methods of terms.

use super::value::{self, cell, cell_of, from_expr, key_text, plain_range, range_term, term, to_expr, ExprCell};
use super::{argument, formula, guarded, id_of, parameters, plots, trace, with_env, Shared};
use crate::error::{MathsError, Result};
use crate::expr::arith::{minus, plus, times};
use crate::expr::functions::fill;
use crate::expr::numeric::{elementary, to_real, Field, F1};
use crate::expr::{Env, Expr, Registry, SymId};
use crate::num::{uom, UnitExpr};
use crate::syntax::{comparison, names};
use makepad_script::*;
use std::rc::Rc;

/// A call in progress: the VM, and the arguments by position.
pub(super) struct Call<'c, 'h> {
    pub vm: &'c mut ScriptVm<'h>,
    pub shared: &'c Rc<Shared>,
    pub args: Vec<ScriptValue>,
}

type Answer = Result<ScriptValue>;
/// A builtin that takes functions, ranges or options: from its head and the call.
type Special = fn(&mut Call, &'static str) -> Answer;

pub(super) fn bad<T>(what: impl Into<String>) -> Result<T> {
    Err(MathsError::Argument(what.into()))
}

impl Call<'_, '_> {
    pub fn at(&self, i: usize) -> ScriptValue {
        self.args.get(i).copied().unwrap_or(NIL)
    }

    pub fn heap(&self) -> &ScriptHeap {
        self.vm.heap()
    }

    pub fn is_function(&self, v: ScriptValue) -> bool {
        value::is_function(self.heap(), v)
    }

    pub fn expr(&mut self, v: ScriptValue) -> Result<Expr> {
        argument(self.vm, self.shared, v)
    }

    pub fn exprs(&mut self, from: usize) -> Result<Vec<Expr>> {
        (from..self.args.len()).map(|i| self.expr(self.args[i])).collect()
    }

    pub fn give(&mut self, e: Expr) -> ScriptValue {
        from_expr(self.vm.heap_mut(), self.shared, e)
    }

    pub fn give_term(&mut self, e: Expr) -> ScriptValue {
        term(self.vm.heap_mut(), self.shared, e)
    }

    pub fn list(&mut self, items: impl IntoIterator<Item = ScriptValue>) -> ScriptValue {
        let heap = self.vm.heap_mut();
        let a = heap.new_array();
        items.into_iter().for_each(|v| heap.array_push(a, v, NoTrap));
        a.into()
    }

    pub fn with_env<T>(&mut self, f: impl FnOnce(&mut Env) -> Result<T>) -> Result<T> {
        with_env(self.vm, self.shared, f)
    }

    /// `head[args]`, evaluated.
    pub fn apply(&mut self, head: &str, args: Vec<Expr>) -> Result<Expr> {
        self.with_env(|env| env.apply(&Expr::sym(head), args))
    }

    pub fn call(&mut self, f: ScriptValue, args: &[ScriptValue]) -> Answer {
        guarded(self.vm, self.shared, u64::MAX, |vm| vm.call(f, args))
    }

    /// The elements of a list, a range, or a term that is one.
    pub fn items(&mut self, v: ScriptValue) -> Result<Vec<ScriptValue>> {
        if let Some(a) = v.as_array() {
            return Ok(value::array_values(self.heap(), a));
        }
        if let Some((a, b, step, inclusive)) = plain_range(self.heap(), self.shared, v) {
            let step = step.unwrap_or(1.0);
            if step == 0.0 {
                return bad("a range needs a step that is not 0");
            }
            let mut out = Vec::new();
            let count = (b - a) / step;
            let count = if inclusive { (count + 1e-9).floor() + 1.0 } else { (count - 1e-9).ceil() };
            self.pay(count.max(0.0) as u64)?;
            out.extend((0..count.max(0.0) as u64).map(|i| ScriptValue::from_f64(a + i as f64 * step)));
            return Ok(out);
        }
        let items = cell(self.heap(), v).and_then(|c| c.expr.items().map(|i| i.into_owned()));
        match items {
            Some(items) => Ok(items.into_iter().map(|e| self.give(e)).collect()),
            None => {
                let e = self.expr(v)?;
                bad(format!("`{e}` is no list"))
            }
        }
    }

    pub fn pay(&mut self, cost: u64) -> Result<()> {
        match &mut *self.shared.env.borrow_mut() {
            Some(env) => env.charge(cost),
            None => Ok(()),
        }
    }

    /// Whether the value is an object with fields: options, or data by name.
    pub fn is_record(&self, v: ScriptValue) -> bool {
        v.as_object().is_some_and(|o| cell_of(self.heap(), o).is_none() && !self.heap().is_fn(o) && plain_range(self.heap(), self.shared, v).is_none())
    }

    /// The ends of a range, and how it goes on: `(from, to, step, inclusive)`.
    pub fn range(&self, v: ScriptValue) -> Option<(Expr, Expr, Option<Expr>, bool)> {
        let e = match cell(self.heap(), v) {
            Some(c) => c.expr.clone(),
            None if plain_range(self.heap(), self.shared, v).is_some() => to_expr(self.heap(), self.shared, v).ok()?,
            None => return None,
        };
        match e.as_call()? {
            (head @ ("Span" | "SpanTo"), [a, b, step @ ..]) => Some((a.clone(), b.clone(), step.first().cloned(), head == "SpanTo")),
            _ => None,
        }
    }

    fn symbol(&self, v: ScriptValue) -> Option<SymId> {
        cell(self.heap(), v)?.expr.as_sym().filter(|s| !crate::expr::value::is_constant(s.name()))
    }

    /// The first argument as a formula: of a function's parameters, or of the symbols that follow it.
    pub fn held(&mut self, probe: &[f64], needs_formula: bool) -> Result<Held> {
        let first = self.at(0);
        let mut functions = Vec::new();
        self.functions(first, &mut functions);
        if functions.is_empty() {
            let mut next = 1;
            let mut variables = Vec::new();
            while let Some(x) = self.symbol(self.at(next)) {
                variables.push(x);
                next += 1;
            }
            if let (true, Some(a)) = (variables.is_empty(), self.at(next).as_array()) {
                let named: Option<Vec<SymId>> = value::array_values(self.heap(), a).into_iter().map(|v| self.symbol(v)).collect();
                if let Some(named) = named.filter(|n| !n.is_empty()) {
                    variables = named;
                    next += 1;
                }
            }
            let mut body = self.expr(first)?;
            if let Some([params, inner]) = body.args_of("Function") {
                variables = params.items().unwrap_or_default().iter().filter_map(Expr::as_sym).collect();
                body = inner.clone();
            } else if variables.is_empty() {
                variables = body.variables();
            }
            return Ok(Held { body, variables, next, is_function: false });
        }
        let mut variables = Vec::new();
        for f in &functions {
            let own = parameters(self.vm, *f);
            if own.len() > variables.len() {
                variables = own;
            }
        }
        let body = self.traced(first, &variables, probe, needs_formula)?;
        Ok(Held { body, variables, next: 1, is_function: true })
    }

    fn functions(&self, v: ScriptValue, out: &mut Vec<ScriptValue>) {
        if self.is_function(v) {
            out.push(v);
        } else if let Some(a) = v.as_array() {
            value::array_values(self.heap(), a).into_iter().for_each(|v| self.functions(v, out));
        }
    }

    fn traced(&mut self, v: ScriptValue, variables: &[SymId], probe: &[f64], needs_formula: bool) -> Result<Expr> {
        if self.is_function(v) {
            let n = parameters(self.vm, v).len();
            let own = &variables[..n];
            let args: Vec<Expr> = own.iter().copied().map(Expr::Sym).collect();
            return if needs_formula { trace(self.vm, self.shared, v, &args) } else { formula(self.vm, self.shared, v, own, probe) };
        }
        match v.as_array() {
            Some(a) => {
                let items = value::array_values(self.heap(), a);
                Ok(Expr::list(items.into_iter().map(|v| self.traced(v, variables, probe, needs_formula)).collect::<Result<Vec<_>>>()?))
            }
            None => self.expr(v),
        }
    }

    /// Middles of the ranges among the arguments: where a function of them is defined.
    pub fn probe(&self) -> Vec<f64> {
        let middle = |v: &ScriptValue| {
            let (a, b, ..) = self.range(*v)?;
            match (to_real(&a), to_real(&b)) {
                // Off the centre, where many a function has its pole.
                (Some(a), Some(b)) if a.is_finite() && b.is_finite() => Some(a + 0.4871 * (b - a)),
                (Some(a), _) if a.is_finite() => Some(a + 0.9),
                _ => Some(0.7),
            }
        };
        self.args.iter().filter_map(middle).collect()
    }
}

/// A function as a formula with its variables; `next` is the first argument after it.
pub(super) struct Held {
    pub body: Expr,
    pub variables: Vec<SymId>,
    pub next: usize,
    pub is_function: bool,
}

impl Held {
    /// `[x, a, b]` for variable `i`.
    pub fn spec(&self, i: usize, a: Expr, b: Expr) -> Result<Expr> {
        Ok(Expr::list([self.variable(i)?, a, b]))
    }

    pub fn variable(&self, i: usize) -> Result<Expr> {
        self.variables.get(i).copied().map(Expr::Sym).ok_or_else(|| MathsError::Argument("there are more ranges than variables".into()))
    }

    pub fn only(&self) -> Result<Expr> {
        match self.variables[..] {
            [x] => Ok(Expr::Sym(x)),
            _ => bad("say which variable: write a function `|x| ...`, or name it after the formula"),
        }
    }

    /// A formula in the variables as a function again.
    fn function(&self, e: Expr) -> Expr {
        Expr::call("Function", [Expr::list(self.variables.iter().copied().map(Expr::Sym).collect::<Vec<_>>()), e])
    }
}

/// Registers a native: its errors end the run.
fn native(vm: &mut ScriptVm, shared: &Rc<Shared>, module: ScriptObject, name: &str, f: impl Fn(&mut Call) -> Answer + 'static) {
    let shared = shared.clone();
    vm.add_method(module, id_of(name), &[], move |vm, args| run(vm, &shared, args, false, &f));
}

/// Runs a native with the arguments of a call, after the receiver of a method.
fn run(vm: &mut ScriptVm, shared: &Rc<Shared>, args: ScriptObject, is_method: bool, f: &dyn Fn(&mut Call) -> Answer) -> ScriptValue {
    if shared.error.borrow().is_some() {
        return NIL;
    }
    let heap = vm.heap();
    let mut values: Vec<ScriptValue> = Vec::with_capacity(heap.vec_len(args) + 1);
    if is_method {
        values.push(heap.value(args, id!(self).into(), NoTrap));
    }
    values.extend((0..heap.vec_len(args)).map(|i| heap.vec_value(args, i, NoTrap)));
    match f(&mut Call { vm, shared, args: values }) {
        Ok(v) => v,
        Err(error) => {
            shared.error.borrow_mut().get_or_insert(error);
            vm.bx.stop_run();
            NIL
        }
    }
}

/// Every name of the library, in one object that the texts have behind their own.
pub(super) fn register(vm: &mut ScriptVm, shared: &Rc<Shared>, registry: &Registry) -> ScriptObject {
    let library = vm.new_module(id!(maths));
    // A term, and what its calls run.
    let ty = vm.new_handle_type(id!(maths_term));
    let proto = vm.heap_mut().new_object();
    vm.set_value_def(library, id!(maths_proto), proto);
    let call = {
        let shared = shared.clone();
        native_fn(vm, move |vm, args| run(vm, &shared, args, false, &|c: &mut Call| {
            let callee = c.heap().value(args, id!(maths_term).into(), NoTrap).as_handle();
            let callee = callee.and_then(|h| c.heap().handle_ref::<ExprCell>(h)).map(|c| c.expr.clone());
            callee.map_or(Ok(NIL), |callee| apply_term(c, callee))
        }))
    };
    vm.set_value_def(library, id!(maths_call), call);
    let Some(pointer) = vm.heap().as_fn(call) else { return library };
    shared.kind.set(Some((ty, proto, pointer)));
    let home = term(vm.heap_mut(), shared, Expr::sym("Null"));
    vm.set_value_def(library, id!(maths_home), home);

    for (symbol, name) in names::CONSTANTS.iter().filter(|c| c.1 != "nil") {
        let v = term(vm.heap_mut(), shared, Expr::sym(symbol));
        vm.set_value_def(library, id_of(name), v);
    }
    for symbol in plots::STYLES.iter().copied().chain(crate::graphics::Color::names()) {
        let v = term(vm.heap_mut(), shared, Expr::sym(symbol));
        vm.set_value_def(library, id_of(&names::of_head(symbol)), v);
    }
    for b in registry.all() {
        if matches!(b.name, "List" | "Rule" | "Function" | "Closure" | "InterpolatingFunction") {
            continue;
        }
        let head = b.name;
        let special = special(head, b.attributes.has(crate::expr::Attributes::HOLD_ALL));
        native(vm, shared, library, &names::of_head(head), move |c| special(c, head));
    }
    native(vm, shared, library, "log", |c| builtin(c, "Log"));
    values(vm, shared, library);
    lists(vm, shared, library);
    operators(vm, shared, library);
    for (name, head) in plots::parts() {
        native(vm, shared, library, &name, move |c| plots::primitive(c, head));
    }
    methods(vm, shared, proto);
    // A letter is a variable first: `n` is a symbol that computes where it is called.
    for name in ["n", "q"] {
        let v = term(vm.heap_mut(), shared, Expr::sym(name));
        vm.set_value_def(library, id_of(name), v);
    }
    library
}

fn native_fn(vm: &mut ScriptVm, f: impl Fn(&mut ScriptVm, ScriptObject) -> ScriptValue + 'static) -> ScriptObject {
    vm.add_fn(&[], f)
}

/// How a builtin reads its arguments.
fn special(head: &str, holds: bool) -> Special {
    match head {
        "D" => diff,
        "Integrate" => integrate,
        "NIntegrate" => over_ranges,
        "Limit" => limit,
        "Series" => series,
        "Sum" | "Product" | "NSum" => sum,
        "Solve" | "NSolve" => solve,
        "FindRoot" => find_root,
        "FindMinimum" | "FindMaximum" => find_optimum,
        "NDSolve" => ndsolve,
        "Fit" | "LinearModelFit" => fit,
        "FindFit" => find_fit,
        "Grad" | "Div" | "Curl" | "Laplacian" | "Jacobian" | "Hessian" => vector,
        "Interval" => |c, _| {
            let args = c.exprs(0)?;
            let args = if args.len() == 2 { vec![Expr::list(args)] } else { args };
            c.apply("Interval", args).map(|e| c.give(e))
        },
        "Show" => plots::show,
        "GeoPath" => plots::primitive,
        "Manipulate" => plots::manipulate,
        "AudioGenerate" => plots::plot,
        // Of a function over a range, or of samples.
        "AudioPlot" | "Spectrogram" => |c, head| if c.is_function(c.at(0)) { plots::plot(c, head) } else { builtin(c, head) },
        _ if holds && (head.contains("Plot") || head == "Spectrogram") => plots::plot,
        _ => builtin,
    }
}

/// A builtin of values: the arguments as terms, a record at the end as options.
pub(super) fn builtin(c: &mut Call, head: &'static str) -> Answer {
    if let [x] = c.args[..] {
        if let (Some(x), Some(f)) = (x.as_number(), elementary(head)) {
            // A decimal is a measurement: its value is a number too.
            if c.shared.sampling.get() || x.fract() != 0.0 {
                let y = f64::f1(f, x);
                if !y.is_nan() && !matches!(f, F1::Floor | F1::Ceil | F1::Round | F1::Sign) {
                    return Ok(ScriptValue::from_f64(y));
                }
            }
        }
    }
    let args = plots::with_options(c, head)?;
    let e = c.apply(head, args)?;
    Ok(c.give(e))
}

/// A term that is called: a tabulated or fitted function, a formula with a value for its variable, or a symbol's function.
fn apply_term(c: &mut Call, callee: Expr) -> Answer {
    if let Some(s) = callee.as_sym() {
        let args = c.exprs(0)?;
        match s.name() {
            "Gray" => return Ok(c.give_term(Expr::call("GrayLevel", args))),
            "n" => return builtin(c, "N"),
            "q" => return ratio(c),
            _ => {}
        }
        return Ok(c.give_term(Expr::call(s.name(), args)));
    }
    let mut args = c.exprs(0)?;
    if matches!(&callee, Expr::Call(d, _) if d.args_of("Derivative").is_some()) {
        return Ok(c.give_term(Expr::Call(Box::new(callee), args.into())));
    }
    if matches!(callee.as_call(), Some(("Function" | "InterpolatingFunction" | "FittedModel", _))) {
        for a in &mut args {
            if let Expr::Str(s) = a {
                *a = Expr::string(&names::camel(s));
            }
        }
        let e = c.with_env(|env| env.apply(&callee, args))?;
        return Ok(c.give(e));
    }
    let variables = callee.variables();
    if variables.len() != args.len() {
        return bad(format!("`{callee}` is a formula of {} variables, not a function of {}: write `.eval({{x: ...}})`", variables.len(), args.len()));
    }
    let e = c.with_env(|env| env.evaluate(&fill(&callee, &variables.into_iter().zip(args).collect::<Vec<_>>())))?;
    Ok(c.give(e))
}

// Calculus

fn diff(c: &mut Call, _: &'static str) -> Answer {
    let held = c.held(&[], true)?;
    if held.next == 1 && !held.is_function && c.args.len() == 1 {
        held.only()?;
    }
    // `diff(f, n)`, `diff(e, x, n)`: how often.
    let order = match c.args.get(held.next) {
        Some(n) => Some(c.expr(*n)?),
        None => None,
    };
    let was_function = c.is_function(c.at(0)) || c.at(0).as_array().is_some() && held.is_function || matches!(cell(c.heap(), c.at(0)), Some(t) if t.expr.args_of("Function").is_some());
    let specs: Vec<Expr> = match order {
        Some(n) => match held.variables[..] {
            [.., x] => {
                let mut specs: Vec<Expr> = held.variables[..held.variables.len() - 1].iter().copied().map(Expr::Sym).collect();
                specs.push(Expr::list([Expr::Sym(x), n]));
                specs
            }
            [] => return bad("say by which variable"),
        },
        None => held.variables.iter().copied().map(Expr::Sym).collect(),
    };
    if specs.is_empty() {
        return Ok(c.give(Expr::zero()));
    }
    let args = std::iter::once(held.body.clone()).chain(specs).collect();
    let e = c.apply("D", args)?;
    Ok(if was_function { c.give_term(held.function(e)) } else { c.give(e) })
}

/// Specs `[x, a, b]` of the ranges after the function; the last one may be a number: from 0, or from 1 for a sum.
fn specs(c: &mut Call, held: &Held, is_count: bool) -> Result<Vec<Expr>> {
    let mut out = Vec::new();
    for i in held.next..c.args.len() {
        let v = c.args[i];
        let Some((a, b, step, inclusive)) = c.range(v) else {
            let ends = v.as_array().map(|a| value::array_values(c.heap(), a)).filter(|e| e.len() == 2);
            let Some(ends) = ends else {
                let e = c.expr(v)?;
                return bad(format!("`{e}` is not a range: write `a..b`"));
            };
            let (a, b) = (c.expr(ends[0])?, c.expr(ends[1])?);
            out.push(held.spec(out.len(), a, b)?);
            continue;
        };
        if step.is_some_and(|s| !s.is_one()) {
            return bad("the steps of this range are 1");
        }
        // `1..n` stops before n, as a loop over it does.
        let b = if is_count && !inclusive && !b.is_sym("Infinity") { minus(b, Expr::one())? } else { b };
        out.push(held.spec(out.len(), a, b)?);
    }
    Ok(out)
}

fn integrate(c: &mut Call, head: &'static str) -> Answer {
    let held = c.held(&[], true)?;
    if held.next >= c.args.len() {
        let x = held.only()?;
        let e = c.apply(head, vec![held.body.clone(), x])?;
        return Ok(if held.is_function { c.give_term(held.function(e)) } else { c.give(e) });
    }
    let args = std::iter::once(held.body.clone()).chain(specs(c, &held, false)?).collect();
    let e = c.apply(head, args)?;
    Ok(c.give(e))
}

fn over_ranges(c: &mut Call, head: &'static str) -> Answer {
    let probe = c.probe();
    let held = c.held(&probe, false)?;
    let args = std::iter::once(held.body.clone()).chain(specs(c, &held, false)?).collect();
    let e = c.apply(head, args)?;
    Ok(c.give(e))
}

fn limit(c: &mut Call, head: &'static str) -> Answer {
    let held = c.held(&[], true)?;
    let x = held.only()?;
    let mut rest = c.exprs(held.next)?.into_iter();
    let Some(at) = rest.next() else { return bad("limit(|x| f, a): to where?") };
    let mut args = vec![held.body, Expr::rule(x, at)];
    match rest.next() {
        Some(Expr::Str(side)) if matches!(&*side, "above" | "from_above" | "below" | "from_below") => {
            args.push(Expr::string(if side.ends_with("above") { "from_above" } else { "from_below" }));
        }
        Some(side) => return bad(format!("{side} is no side: \"from_above\" or \"from_below\"")),
        None => {}
    }
    let e = c.apply(head, args)?;
    Ok(c.give(e))
}

fn series(c: &mut Call, head: &'static str) -> Answer {
    let held = c.held(&[], true)?;
    let x = held.only()?;
    let [a, n] = &c.exprs(held.next)?[..] else { return bad("series(|x| f, a, n): around a up to order n") };
    let e = c.apply(head, vec![held.body, Expr::list([x, a.clone(), n.clone()])])?;
    Ok(c.give(e))
}

fn sum(c: &mut Call, head: &'static str) -> Answer {
    // Whole bounds: the terms one by one need no formula.
    let held = match c.held(&[1.0; 4], false) {
        Ok(held) => held,
        Err(error) => return Err(error),
    };
    if held.next >= c.args.len() {
        return bad(format!("{}(|k| f, a..=b): over which range?", names::of_head(head)));
    }
    let args: Vec<Expr> = std::iter::once(held.body.clone()).chain(specs(c, &held, true)?).collect();
    // Up to a slider's name: the value comes later and settles it, so a closed form is not worth its search.
    if args[1..].iter().any(|range| names_one(range, &c.shared.named.borrow())) {
        return Ok(c.give_term(Expr::call(head, args)));
    }
    let e = c.apply(head, args)?;
    Ok(c.give(e))
}

fn names_one(e: &Expr, names: &[SymId]) -> bool {
    e.as_sym().is_some_and(|s| names.contains(&s)) || e.any_child(&mut |c| names_one(c, names))
}

/// `grad(f, [x, y])`, `grad(|x, y| f)`.
fn vector(c: &mut Call, head: &'static str) -> Answer {
    let held = c.held(&[], true)?;
    let variables = Expr::list(held.variables.iter().copied().map(Expr::Sym).collect::<Vec<_>>());
    let e = c.apply(head, vec![held.body.clone(), variables])?;
    Ok(if held.is_function { c.give_term(held.function(e)) } else { c.give(e) })
}

// Equations

/// Rules `rule(x, v)` as the value for one unknown, else as an object with one field for each.
fn solution(c: &mut Call, rules: &Expr, unknowns: usize) -> Option<ScriptValue> {
    let pairs: Option<Vec<(SymId, Expr)>> = rules.items()?.iter().map(|r| Some((r.args_of("Rule")?[0].as_sym()?, r.args_of("Rule")?[1].clone()))).collect();
    let pairs = pairs?;
    if let (1, [(_, v)]) = (unknowns, &pairs[..]) {
        return Some(c.give(v.clone()));
    }
    let o = c.vm.heap_mut().new_object();
    for (x, v) in pairs {
        let v = c.give(v);
        c.vm.set_value_def(o, id_of(&names::of_symbol(x.name())), v);
    }
    Some(o.into())
}

fn solve(c: &mut Call, head: &'static str) -> Answer {
    let held = c.held(&[], true)?;
    if held.variables.is_empty() && held.next == 1 {
        // Settled: a statement without unknowns.
        return Ok(c.list([]));
    }
    let unknowns = Expr::list(held.variables.iter().copied().map(Expr::Sym).collect::<Vec<_>>());
    let e = c.apply(head, vec![held.body.clone(), unknowns])?;
    let Some(all) = e.items().map(|i| i.into_owned()) else { return Ok(c.give(e)) };
    let found: Option<Vec<ScriptValue>> = all.iter().map(|s| solution(c, s, held.variables.len())).collect();
    Ok(match found {
        Some(found) => c.list(found),
        None => c.give(e),
    })
}

/// A start or a range for each variable: `x0`, `a..b`, or a list of those.
fn starts(c: &mut Call, held: &Held) -> Result<Vec<Expr>> {
    let mut given: Vec<ScriptValue> = c.args[held.next..].to_vec();
    if let ([one], true) = (&given[..], held.variables.len() > 1) {
        if let Some(a) = one.as_array() {
            given = value::array_values(c.heap(), a);
        }
    }
    held.variables.iter().enumerate().map(|(i, x)| {
        let mut spec = vec![Expr::Sym(*x)];
        if let Some(v) = given.get(i) {
            match c.range(*v) {
                Some((a, b, ..)) => spec.extend([a, b]),
                None => spec.push(c.expr(*v)?),
            }
        }
        Ok(Expr::list(spec))
    }).collect()
}

/// What a search found; the reason it gives up is the error.
fn found(c: &mut Call, head: &'static str, args: Vec<Expr>) -> Result<Expr> {
    let e = c.apply(head, args)?;
    if e.args_of(head).is_none() {
        return Ok(e);
    }
    match c.with_env(|env| Ok(env.diagnostics.pop()))? {
        Some(why) => Err(MathsError::NoAnswer(why)),
        None => Ok(e),
    }
}

fn find_root(c: &mut Call, head: &'static str) -> Answer {
    let probe = c.probe();
    let held = c.held(&probe, false)?;
    if held.next >= c.args.len() {
        return bad("find_root(|x| f, start), or with a range `a..b` that has the root between");
    }
    let mut specs = starts(c, &held)?;
    let spec = if specs.len() == 1 { specs.remove(0) } else { Expr::list(specs) };
    let e = found(c, head, vec![held.body.clone(), spec])?;
    let found = solution(c, &e, held.variables.len());
    Ok(found.unwrap_or_else(|| c.give(e)))
}

fn find_optimum(c: &mut Call, head: &'static str) -> Answer {
    let probe = c.probe();
    let held = c.held(&probe, false)?;
    let specs = starts(c, &held)?.into_iter().map(|s| match s.args_of("List") {
        Some([x]) => x.clone(),
        _ => s,
    });
    let args = std::iter::once(held.body.clone()).chain(specs).collect();
    let e = found(c, head, args)?;
    let Some([value, at]) = e.args_of("List") else { return Ok(c.give(e)) };
    let o = c.vm.heap_mut().new_object();
    let v = c.give(value.clone());
    c.vm.set_value_def(o, id_of("value"), v);
    let at = solution(c, at, held.variables.len()).unwrap_or(NIL);
    c.vm.set_value_def(o, id_of("at"), at);
    Ok(o.into())
}

/// `ndsolve(|t, x| slope, x0, a..b)`; several unknowns as parameters of their own, or as one list.
fn ndsolve(c: &mut Call, head: &'static str) -> Answer {
    let (f, start, over) = (c.at(0), c.at(1), c.at(2));
    let usage = "ndsolve(|t, x| slope, x0, a..b), with lists of slopes and starts for several unknowns";
    if !c.is_function(f) {
        return bad(usage);
    }
    let Some((a, b, ..)) = c.range(over) else { return bad(usage) };
    let start = c.expr(start)?;
    let starts = start.items().map_or_else(|| vec![start.clone()], |i| i.into_owned());
    let params = parameters(c.vm, f);
    let [t, unknowns @ ..] = &params[..] else { return bad(usage) };
    let n = starts.len();
    let is_list = unknowns.len() == 1 && start.is_list();
    if !is_list && unknowns.len() != n {
        return bad(format!("{} unknowns need as many starting values, not {n}", unknowns.len()));
    }
    let unknowns: Vec<SymId> = if is_list { c.with_env(|env| Ok((0..n).map(|_| env.unique("y")).collect()))? } else { unknowns.to_vec() };
    let slopes = if is_list {
        let state = Expr::list(unknowns.iter().copied().map(Expr::Sym).collect::<Vec<_>>());
        trace(c.vm, c.shared, f, &[Expr::Sym(*t), state])?
    } else {
        let probe: Vec<f64> = std::iter::once(to_real(&a).unwrap_or(0.0)).chain(starts.iter().map(|s| to_real(s).unwrap_or(0.7))).collect();
        formula(c.vm, c.shared, f, &params, &probe)?
    };
    let slopes = slopes.items().map_or_else(|| vec![slopes.clone()], |i| i.into_owned());
    if slopes.len() != n {
        return bad(format!("{n} starting values need as many slopes, not {}", slopes.len()));
    }
    let at = |x: &SymId, t: Expr| Expr::call(x.name(), [t]);
    let state: Vec<(SymId, Expr)> = unknowns.iter().map(|x| (*x, at(x, Expr::Sym(*t)))).collect();
    let mut equations = Vec::new();
    for ((x, slope), from) in unknowns.iter().zip(&slopes).zip(&starts) {
        let derivative = Expr::Call(Box::new(Expr::Call(Box::new(Expr::call("Derivative", [Expr::one()])), [Expr::Sym(*x)].into())), [Expr::Sym(*t)].into());
        equations.push(Expr::call("Equal", [derivative, fill(slope, &state)]));
        equations.push(Expr::call("Equal", [at(x, a.clone()), from.clone()]));
    }
    let mut args = vec![Expr::list(equations), Expr::list(unknowns.iter().copied().map(Expr::Sym).collect::<Vec<_>>()), Expr::list([Expr::Sym(*t), a, b])];
    if c.args.len() > 3 {
        args.extend(plots::options(c, head, c.at(3))?);
    }
    let e = c.apply(head, args)?;
    let found: Option<Vec<Expr>> = e.items().and_then(|s| s.first()?.items().map(|r| r.iter().filter_map(|r| r.args_of("Rule").map(|r| r[1].clone())).collect()));
    match found.as_deref() {
        Some([one]) if !start.is_list() => Ok(c.give_term(one.clone())),
        Some(all) if !all.is_empty() => {
            let all: Vec<ScriptValue> = all.iter().map(|e| c.give_term(e.clone())).collect();
            Ok(c.list(all))
        }
        _ => {
            let why = c.with_env(|env| Ok(env.diagnostics.pop()))?;
            Err(MathsError::NoAnswer(why.unwrap_or_else(|| "the equation has no solution over this range".into())))
        }
    }
}

/// The function after the data, as a formula.
fn model(c: &mut Call) -> Result<(Expr, Held)> {
    let data = c.expr(c.at(0))?;
    c.args.remove(0);
    let held = c.held(&[1.0, 2.0, 3.0], false)?;
    Ok((data, held))
}

fn fit(c: &mut Call, head: &'static str) -> Answer {
    let (data, held) = model(c)?;
    let variables = Expr::list(held.variables.iter().copied().map(Expr::Sym).collect::<Vec<_>>());
    let e = c.apply(head, vec![data, held.body.clone(), variables])?;
    Ok(if head == "Fit" { c.give_term(held.function(e)) } else { c.give_term(e) })
}

fn find_fit(c: &mut Call, head: &'static str) -> Answer {
    let (data, held) = model(c)?;
    let rows = data.items().and_then(|i| i.first().map(|r| r.items().map_or(1, |r| r.len().saturating_sub(1).max(1)))).unwrap_or(1);
    if rows >= held.variables.len() {
        return bad("find_fit(data, |x, a, b| model): the variables of the data, then the parameters");
    }
    let (variables, parameters) = held.variables.split_at(rows);
    let given = c.at(held.next);
    let starts: Vec<Option<Expr>> = match (given.as_array(), given.as_object()) {
        (Some(a), _) => value::array_values(c.heap(), a).into_iter().map(|v| c.expr(v).map(Some)).collect::<Result<_>>()?,
        (_, Some(o)) => {
            let fields = value::fields(c.heap(), o);
            parameters.iter().map(|p| fields.iter().find(|f| f.0 == *names::of_symbol(p.name())).map(|f| c.expr(f.1)).transpose()).collect::<Result<_>>()?
        }
        _ => Vec::new(),
    };
    let parameters: Vec<Expr> = parameters.iter().enumerate().map(|(i, p)| match starts.get(i).cloned().flatten() {
        Some(start) => Expr::list([Expr::Sym(*p), start]),
        None => Expr::Sym(*p),
    }).collect();
    let variables = Expr::list(variables.iter().copied().map(Expr::Sym).collect::<Vec<_>>());
    let e = c.apply(head, vec![data, held.body.clone(), Expr::list(parameters), variables])?;
    let found = solution(c, &e, 0);
    Ok(found.unwrap_or_else(|| c.give(e)))
}

// Values

fn ratio(c: &mut Call) -> Answer {
    let e = match &c.exprs(0)?[..] {
        [Expr::Str(text)] => crate::syntax::formula(text)?,
        [x] => x.clone(),
        [p, q] => crate::expr::arith::divide(p.clone(), q.clone())?,
        _ => return bad("rat(p, q): an exact fraction"),
    };
    Ok(c.give_term(e))
}

fn values(vm: &mut ScriptVm, shared: &Rc<Shared>, library: ScriptObject) {
    let mut add = |name: &str, f: fn(&mut Call) -> Answer| native(vm, shared, library, name, f);
    add("sym", |c| {
        let e = c.expr(c.at(0))?;
        let Expr::Str(name) = e else { return bad("sym(\"x\"): a symbol by its name") };
        Ok(c.give_term(Expr::Sym(value::symbol(&name))))
    });
    add("syms", |c| {
        let mut all = Vec::new();
        for e in c.exprs(0)? {
            let Expr::Str(text) = e else { return bad("syms(\"x y z\"): symbols by their names") };
            all.extend(text.split([' ', ',']).filter(|n| !n.is_empty()).map(|n| Expr::Sym(value::symbol(n))));
        }
        let all: Vec<ScriptValue> = all.into_iter().map(|e| c.give_term(e)).collect();
        Ok(c.list(all))
    });
    add("rat", ratio);
    add("int", |c| {
        let e = match c.expr(c.at(0))? {
            Expr::Str(digits) => value::whole(&digits).ok_or_else(|| MathsError::Argument(format!("\"{digits}\" is no whole number")))?,
            Expr::Real(x) => crate::num::BigInt::from_f64(x.trunc()).map(Expr::Int).ok_or_else(|| MathsError::Argument(format!("{x} is no whole number")))?,
            Expr::Rat(r) => Expr::Int(r.floor()),
            e => e,
        };
        Ok(c.give_term(e))
    });
    add("real", |c| {
        let e = c.expr(c.at(0))?;
        to_real(&e).map(ScriptValue::from_f64).ok_or_else(|| MathsError::Argument(format!("`{e}` is not a real number")))
    });
    // The value; the document draws the slider from the text.
    add("slider", |c| match c.args.len() {
        2 | 3 if c.range(c.at(1)).is_some() => Ok(c.at(0)),
        _ => bad("slider(value, from..to), with a step after it if the values are not continuous"),
    });
    add("func", |c| {
        let mut args = c.exprs(0)?;
        if args.is_empty() || !matches!(args[0], Expr::Str(_)) {
            return bad("func(\"f\", x, ...): f at x, for a function without a definition");
        }
        let Expr::Str(name) = args.remove(0) else { return Ok(NIL) };
        Ok(c.give_term(Expr::call(value::symbol(&name).name(), args)))
    });
    add("rule", |c| {
        let [a, b] = <[Expr; 2]>::try_from(c.exprs(0)?).or_else(|_| bad("rule(a, b)"))?;
        Ok(c.give_term(Expr::rule(a, b)))
    });
    // For the assumptions of a claim: `when element(x, "reals")`.
    add("element", |c| {
        let set = match &c.exprs(0)?[..] {
            [_, Expr::Str(set)] => names::camel(set),
            [_, Expr::Sym(set)] => names::camel(set.name()),
            _ => return bad("element(x, \"reals\"), or \"integers\", \"rationals\", \"complexes\""),
        };
        let x = c.expr(c.at(0))?;
        Ok(c.give_term(Expr::call("Element", [x, Expr::sym(&set)])))
    });
    add("derivative", |c| {
        let args = c.exprs(0)?;
        let (f, n) = match &args[..] {
            [f] => (f.clone(), Expr::one()),
            [f, n] => (f.clone(), n.clone()),
            _ => return bad("derivative(f, n): the n-th derivative of an unknown function f"),
        };
        Ok(c.give_term(Expr::Call(Box::new(Expr::call("Derivative", [n])), [f].into())))
    });
}

/// A call by its head for functions that lists have.
fn each(c: &mut Call, xs: ScriptValue, f: ScriptValue) -> Result<Vec<ScriptValue>> {
    let items = c.items(xs)?;
    c.pay(items.len() as u64)?;
    items.into_iter().map(|x| c.call(f, &[x])).collect()
}

/// A stretch of a list, `None` where the builtin says what is wrong: lists of the VM are cut without a look at their elements.
fn stretch(c: &Call, takes: bool) -> Option<Vec<ScriptValue>> {
    let [xs, n] = c.args[..] else { return None };
    let all = value::array_values(c.heap(), xs.as_array()?);
    let whole = |v: ScriptValue| v.as_number().filter(|n| n.fract() == 0.0 && n.abs() <= all.len() as f64).map(|n| n as i64);
    let (from, to) = match n.as_array() {
        Some(ends) => match value::array_values(c.heap(), ends)[..] {
            [a, b] if takes => (whole(a)?.checked_sub(1)?, whole(b)?),
            _ => return None,
        },
        None => match (whole(n)?, all.len() as i64) {
            (n, len) if n < 0 => if takes { (len + n, len) } else { (0, len + n) },
            (n, len) => if takes { (0, n) } else { (n, len) },
        },
    };
    all.get(usize::try_from(from).ok()?..usize::try_from(to).ok()?).map(<[_]>::to_vec)
}

/// The values of a function over ranges, the last one innermost.
fn tabulate(c: &mut Call, f: ScriptValue, ranges: &[Vec<ScriptValue>], at: &mut Vec<ScriptValue>) -> Answer {
    let Some((first, rest)) = ranges.split_first() else { return c.call(f, at) };
    c.pay(first.len() as u64)?;
    let mut out = Vec::with_capacity(first.len());
    for x in first {
        at.push(*x);
        out.push(tabulate(c, f, rest, at)?);
        at.pop();
    }
    Ok(c.list(out))
}

fn lists(vm: &mut ScriptVm, shared: &Rc<Shared>, library: ScriptObject) {
    let mut add = |name: &str, f: fn(&mut Call) -> Answer| native(vm, shared, library, name, f);
    fn count(c: &mut Call, i: usize) -> Result<usize> {
        let n = c.expr(c.at(i))?;
        n.as_i64().and_then(|n| usize::try_from(n).ok()).ok_or_else(|| MathsError::Argument(format!("`{n}` is no number of times")))
    }
    add("table", |c| {
        let f = c.at(0);
        let mut ranges = Vec::new();
        for i in 1..c.args.len() {
            // `table(f, n)` counts from 1.
            let over = c.at(i);
            ranges.push(match over.as_number() {
                Some(n) => (1..=n.max(0.0) as u64).map(|k| ScriptValue::from_f64(k as f64)).collect(),
                None => match c.range(over) {
                    Some((a, b, step, inclusive)) if plain_range(c.heap(), c.shared, over).is_none() => {
                        let b = if inclusive || step.is_some() { b } else { minus(b, Expr::one())? };
                        let all = c.apply("Range", vec![a, b, step.unwrap_or_else(Expr::one)])?;
                        let all = c.give(all);
                        c.items(all)?
                    }
                    _ => c.items(over)?,
                },
            });
        }
        if ranges.is_empty() {
            return bad("table(|k| f, a..=b): over which range?");
        }
        if c.is_function(f) {
            return tabulate(c, f, &ranges, &mut Vec::new());
        }
        bad("table(|k| f, a..=b): a function of the places")
    });
    add("map", |c| {
        // Either order: `map(xs, f)` as `xs.map(f)`.
        let (xs, f) = if c.is_function(c.at(0)) { (c.at(1), c.at(0)) } else { (c.at(0), c.at(1)) };
        let out = each(c, xs, f)?;
        Ok(c.list(out))
    });
    add("fold", |c| {
        let (xs, mut acc, f) = (c.at(0), c.at(1), c.at(2));
        for x in c.items(xs)? {
            acc = c.call(f, &[acc, x])?;
        }
        Ok(acc)
    });
    add("fold_list", |c| {
        let (xs, mut acc, f) = (c.at(0), c.at(1), c.at(2));
        let mut out = vec![acc];
        for x in c.items(xs)? {
            acc = c.call(f, &[acc, x])?;
            out.push(acc);
        }
        Ok(c.list(out))
    });
    add("nest", |c| {
        let (f, mut x, n) = (c.at(0), c.at(1), count(c, 2)?);
        for _ in 0..n {
            c.pay(1)?;
            x = c.call(f, &[x])?;
        }
        Ok(x)
    });
    add("nest_list", |c| {
        let (f, mut x, n) = (c.at(0), c.at(1), count(c, 2)?);
        let mut out = vec![x];
        for _ in 0..n {
            c.pay(1)?;
            x = c.call(f, &[x])?;
            out.push(x);
        }
        Ok(c.list(out))
    });
    add("select", |c| {
        let (xs, f) = (c.at(0), c.at(1));
        let mut out = Vec::new();
        for x in c.items(xs)? {
            let test = c.call(f, &[x])?;
            if truth(c, test)? {
                out.push(x);
            }
        }
        Ok(c.list(out))
    });
    add("sort_by", |c| {
        let (xs, f) = (c.at(0), c.at(1));
        let items = c.items(xs)?;
        let mut keyed = Vec::with_capacity(items.len());
        for x in items {
            let key = c.call(f, &[x])?;
            keyed.push((c.expr(key)?, x));
        }
        keyed.sort_by(|a, b| match (to_real(&a.0), to_real(&b.0)) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            _ => a.0.cmp(&b.0),
        });
        Ok(c.list(keyed.into_iter().map(|k| k.1)))
    });
    add("first", |c| Ok(c.items(c.at(0))?.first().copied().unwrap_or(NIL)));
    add("last", |c| Ok(c.items(c.at(0))?.last().copied().unwrap_or(NIL)));
    add("take", |c| match stretch(c, true) {
        Some(some) => Ok(c.list(some)),
        None => builtin(c, "Take"),
    });
    add("drop", |c| match stretch(c, false) {
        Some(some) => Ok(c.list(some)),
        None => builtin(c, "Drop"),
    });
    add("length", |c| match (c.at(0).as_array(), c.args.len()) {
        (Some(xs), 1) => Ok(ScriptValue::from_f64(c.heap().array_len(xs) as f64)),
        _ => builtin(c, "Length"),
    });
    add("append", |c| match (c.at(0).as_array(), c.args.len()) {
        (Some(xs), 2) => {
            let all = value::array_values(c.heap(), xs).into_iter().chain([c.at(1)]).collect::<Vec<_>>();
            Ok(c.list(all))
        }
        _ => builtin(c, "Append"),
    });
    add("linspace", |c| {
        let [a, b, n] = <[Expr; 3]>::try_from(c.exprs(0)?).or_else(|_| bad("linspace(a, b, n): n numbers from a to b"))?;
        let e = c.apply("Subdivide", vec![a, b, minus(n, Expr::one())?])?;
        Ok(c.give(e))
    });
    add("list", |c| {
        let items = c.items(c.at(0))?;
        Ok(c.list(items))
    });
}

// What the lowering writes

/// Whether a condition holds. One that a symbol leaves open is an error: a program cannot go both ways.
fn truth(c: &mut Call, v: ScriptValue) -> Result<bool> {
    if let Some(b) = v.as_bool() {
        return Ok(b);
    }
    if v.is_nil() {
        return Ok(false);
    }
    if let Some(x) = v.as_number() {
        return Ok(x != 0.0);
    }
    match c.expr(v)? {
        Expr::Bool(b) => Ok(b),
        e => bad(format!("whether `{e}` holds is not known: use `when(test, a, b)` in a formula")),
    }
}

/// A comparison of two values: known, or a statement.
fn compare(c: &mut Call, head: &'static str) -> Answer {
    let (a, b) = (c.at(0), c.at(1));
    if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
        return Ok(ScriptValue::from_bool(match head {
            "Equal" => x == y,
            "Unequal" => x != y,
            "Less" => x < y,
            "LessEqual" => x <= y,
            "Greater" => x > y,
            _ => x >= y,
        }));
    }
    if matches!(head, "Equal" | "Unequal") && (a.is_nil() || b.is_nil()) {
        return Ok(ScriptValue::from_bool((a.is_nil() == b.is_nil()) == (head == "Equal")));
    }
    let args = vec![c.expr(a)?, c.expr(b)?];
    let e = c.apply(head, args)?;
    Ok(c.give(e))
}

fn connect(c: &mut Call, is_and: bool) -> Answer {
    let (a, rest) = (c.at(0), c.at(1));
    let left = c.expr(a)?;
    if let Expr::Bool(b) = left {
        return if b == is_and { c.call(rest, &[]) } else { Ok(a) };
    }
    let right = c.call(rest, &[])?;
    let right = c.expr(right)?;
    let e = c.apply(if is_and { "And" } else { "Or" }, vec![left, right])?;
    Ok(c.give(e))
}

fn make_range(c: &mut Call, inclusive: bool) -> Answer {
    let (a, b) = (c.at(0), c.at(1));
    if let (Some(x), Some(y), Some(proto)) = (a.as_number(), b.as_number(), c.shared.range_proto.get()) {
        let heap = c.vm.heap_mut();
        let range = heap.new_with_proto(proto.into());
        heap.set_value_def(range, id!(start).into(), ScriptValue::from_f64(x));
        heap.set_value_def(range, id!(end).into(), ScriptValue::from_f64(y));
        if inclusive {
            heap.set_value_def(range, id!(inclusive).into(), true.into());
        }
        return Ok(range.into());
    }
    let (a, b) = (c.expr(a)?, c.expr(b)?);
    Ok(c.give_term(range_term(a, b, None, inclusive)))
}

fn part(c: &mut Call) -> Answer {
    let (v, name) = (c.at(0), c.at(1));
    let name = key_text(c.heap(), name).unwrap_or_default();
    if c.is_record(v) {
        return Ok(v.as_object().map_or(NIL, |o| c.vm.value(o, id_of(&name))));
    }
    c.args.truncate(1);
    builtin(c, match &*name {
        "re" => "Re",
        "im" => "Im",
        "abs" => "Abs",
        "conj" => "Conjugate",
        _ => "Arg",
    })
}

/// `base[index]`: of a list, from its end for a negative index.
fn index(c: &mut Call) -> Answer {
    let (base, at) = (c.at(0), c.at(1));
    if c.is_record(base) {
        if let Some(o) = base.as_object() {
            let key = key_text(c.heap(), at).or_else(|| at.as_number().map(|n| n.to_string()));
            return Ok(key.map_or(NIL, |k| c.vm.value(o, id_of(&k))));
        }
    }
    let whole = |c: &mut Call| -> Result<i64> {
        let e = c.expr(at)?;
        e.as_i64().ok_or_else(|| MathsError::Argument(format!("`{e}` is no place in a list")))
    };
    let place = |i: i64, len: usize| {
        let at = if i < 0 { i + len as i64 } else { i };
        usize::try_from(at).ok().filter(|i| *i < len).ok_or_else(|| MathsError::Argument(format!("there is no element {i} in a list of {len}")))
    };
    if let Some(a) = base.as_array() {
        let i = place(whole(c)?, c.heap().array_len(a))?;
        return Ok(c.heap().array_index(a, i, NoTrap));
    }
    let i = whole(c)?;
    // A place on the Earth and a path of places have their coordinates inside.
    let places = cell(c.heap(), base).and_then(|t| match t.expr.as_call() {
        Some(("GeoPosition" | "GeoPath", args)) => Some(args.to_vec()),
        _ => None,
    });
    if let Some(places) = places {
        let e = places[place(i, places.len())?].clone();
        return Ok(c.give(e));
    }
    let items = c.items(base)?;
    Ok(items[place(i, items.len())?])
}

fn operators(vm: &mut ScriptVm, shared: &Rc<Shared>, library: ScriptObject) {
    for op in ["==", "!=", "<", "<=", ">", ">="] {
        let head = comparison(op);
        native(vm, shared, library, super::lower::call_of(op), move |c| compare(c, head));
    }
    let mut add = |name: &str, f: fn(&mut Call) -> Answer| native(vm, shared, library, name, f);
    add("maths_and", |c| connect(c, true));
    add("maths_or", |c| connect(c, false));
    add("maths_not", |c| {
        let v = c.at(0);
        if let Some(b) = v.as_bool() {
            return Ok(ScriptValue::from_bool(!b));
        }
        if v.is_nil() {
            return Ok(ScriptValue::from_bool(true));
        }
        builtin(c, "Not")
    });
    add("maths_truth", |c| truth(c, c.at(0)).map(ScriptValue::from_bool));
    add("maths_plain", |c| {
        let v = c.at(0);
        match cell(c.heap(), v).map(|t| t.expr.clone()) {
            Some(e) => match to_real(&e) {
                Some(x) => Ok(ScriptValue::from_f64(x)),
                None => bad(format!("`{e}` is no value to choose by")),
            },
            None => Ok(v),
        }
    });
    add("maths_range", |c| make_range(c, false));
    add("maths_range_to", |c| make_range(c, true));
    add("maths_part", part);
    add("maths_index", index);
    add("maths_each", |c| {
        let v = c.at(0);
        if cell(c.heap(), v).is_none() {
            return Ok(v);
        }
        let items = c.items(v)?;
        Ok(c.list(items))
    });
    add("maths_int", |c| {
        let e = c.expr(c.at(0))?;
        let Expr::Str(digits) = e else { return Ok(NIL) };
        Ok(value::whole(&digits).map_or(NIL, |e| c.give_term(e)))
    });
    add("maths_power", |c| {
        let args = c.exprs(0)?;
        let e = c.apply("Power", args)?;
        Ok(c.give(e))
    });
    // A double where it has the whole value; else exact, or complex.
    add("maths_raise", |c| {
        if let (Some(x), Some(y)) = (c.at(0).as_number(), c.at(1).as_number()) {
            let z = x.powf(y);
            let is_whole = x.fract() == 0.0 && y.fract() == 0.0 && y >= 0.0;
            if z.is_finite() && (c.shared.sampling.get() || !is_whole || z.abs() <= 9_007_199_254_740_992.0) {
                return Ok(ScriptValue::from_f64(z));
            }
        }
        let args = c.exprs(0)?;
        let e = c.apply("Power", args)?;
        Ok(c.give(e))
    });
    add("maths_unit", |c| {
        let e = c.expr(c.at(0))?;
        let Expr::Str(name) = e else { return Ok(NIL) };
        // The laws of nature come before the units of the same letter.
        let constant = match &*name {
            "c" | "G" | "h_planck" | "hbar" | "k_B" => uom::constant(&name),
            _ if UnitExpr::named(&name).is_some() => None,
            _ => uom::constant(&name),
        };
        let e = match constant {
            Some(q) => Expr::quantity(q),
            None => c.apply("Quantity", vec![Expr::one(), Expr::Str(name)])?,
        };
        Ok(c.give(e))
    });
}

// Methods

const METHODS: &[(&str, &str)] = &[
    ("n", "N"), ("to", "UnitConvert"), ("simplify", "Simplify"), ("full_simplify", "FullSimplify"), ("expand", "Expand"), ("factor", "Factor"), ("together", "Together"),
    ("cancel", "Cancel"), ("tex", "Tex"), ("re", "Re"), ("im", "Im"), ("abs", "Abs"), ("conj", "Conjugate"), ("arg", "Arg"),
];

fn methods(vm: &mut ScriptVm, shared: &Rc<Shared>, proto: ScriptObject) {
    let mut method = |name: &str, kinds: &[ScriptTypeRedux], f: Special, head: &'static str| {
        let on_term = shared.clone();
        vm.add_method(proto, id_of(name), &[], move |vm, args| run(vm, &on_term, args, true, &|c: &mut Call| f(c, head)));
        for kind in kinds {
            let shared = shared.clone();
            vm.add_type_method(*kind, id_of(name), &[], move |vm, args| run(vm, &shared, args, true, &|c: &mut Call| f(c, head)));
        }
    };
    let number = [ScriptValueType::REDUX_NUMBER];
    for (name, head) in METHODS {
        let plain = [ScriptValueType::REDUX_NUMBER, ScriptValueType::REDUX_ARRAY];
        method(name, &plain, builtin, head);
    }
    // `e.eval()`, `e.eval({x: 2})`: with values for symbols.
    method("eval", &number, |c, _| {
        let e = c.expr(c.at(0))?;
        let given = match c.at(1).as_object() {
            Some(o) => value::fields(c.heap(), o),
            None => Vec::new(),
        };
        let bindings = given.into_iter().map(|(k, v)| Ok((value::symbol(&k), c.expr(v)?))).collect::<Result<Vec<_>>>()?;
        let e = c.with_env(|env| env.evaluate(&fill(&e, &bindings)))?;
        Ok(c.give(e))
    }, "");
    // `f.at(x)`: the value of a function that is a term.
    method("at", &[], |c, _| {
        let f = c.expr(c.at(0))?;
        c.args.remove(0);
        apply_term(c, f)
    }, "");
    // `(a..b).step(d)` where an end is a term.
    method("step", &[], |c, _| {
        let Some((a, b, _, inclusive)) = c.range(c.at(0)) else { return bad("only a range has steps") };
        let step = c.expr(c.at(1))?;
        Ok(c.give_term(range_term(a, b, Some(step), inclusive)))
    }, "");
    method("len", &[], |c, _| Ok(ScriptValue::from_f64(c.items(c.at(0))?.len() as f64)), "");
    method("list", &[], |c, _| {
        let items = c.items(c.at(0))?;
        Ok(c.list(items))
    }, "");
    method("map", &[], |c, _| {
        let out = each(c, c.at(0), c.at(1))?;
        Ok(c.list(out))
    }, "");
    method("to_string", &[], |c, _| {
        let e = c.expr(c.at(0))?;
        Ok(c.give(Expr::string(&e.to_string())))
    }, "");
}

/// Arithmetic with a term or a list on either side: what the VM asks for.
pub(super) fn operate(heap: &mut ScriptHeap, op: ScriptBinOp, a: ScriptValue, b: ScriptValue, _: ScriptIp) -> Option<ScriptValue> {
    let shared = match cell(heap, a).or_else(|| cell(heap, b)) {
        Some(c) => c.shared.clone(),
        None => {
            let library = heap.module(id!(maths));
            let home = heap.object_own_value(library, &id!(maths_home).into())?;
            cell(heap, home)?.shared.clone()
        }
    };
    if shared.error.borrow().is_some() {
        return Some(NIL);
    }
    let result = (|| {
        let read = |v| to_expr(heap, &shared, v).map_err(MathsError::Argument);
        let (x, is_list) = (read(a)?, a.as_array().is_some() || b.as_array().is_some());
        let mut slot = shared.env.borrow_mut();
        let Some(env) = &mut *slot else { return bad("an evaluation is in progress already") };
        let e = match op {
            ScriptBinOp::Neg => times([Expr::int(-1), x])?,
            _ => {
                let y = read(b)?;
                match (op, is_list) {
                    (ScriptBinOp::Add, false) if !x.is_list() && !y.is_list() => plus([x, y])?,
                    (ScriptBinOp::Add, _) => env.apply(&Expr::sym("Plus"), vec![x, y])?,
                    (ScriptBinOp::Sub, _) => env.apply(&Expr::sym("Subtract"), vec![x, y])?,
                    (ScriptBinOp::Mul, _) => env.apply(&Expr::sym("Times"), vec![x, y])?,
                    (ScriptBinOp::Div, _) => env.apply(&Expr::sym("Divide"), vec![x, y])?,
                    (ScriptBinOp::Mod, _) => env.apply(&Expr::sym("Mod"), vec![x, y])?,
                    _ => env.apply(&Expr::sym("Power"), vec![x, y])?,
                }
            }
        };
        env.charge(e.leaf_count() as u64)?;
        Ok(e)
    })();
    Some(match result {
        // Lists and doubles are the VM's own; what is exact stays a term, so that the next operation is exact too.
        Ok(e) if e.is_list() || matches!(e, Expr::Real(_)) => from_expr(heap, &shared, e),
        Ok(e) => term(heap, &shared, e),
        Err(error) => {
            shared.error.borrow_mut().get_or_insert(error);
            shared.stop.interrupt.stop();
            NIL
        }
    })
}
