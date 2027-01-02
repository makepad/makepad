//! The term reducer: a call's arguments first, then its builtin. It has no language of its own: programs run in Splash
//! ([`crate::splash`]), and what they build is a term that the algebra, the samplers and the plots reduce here.
//!
//! Every step takes fuel and looks at the cancel flag, and nesting is bounded, so no input runs forever or overflows the
//! stack; both end the evaluation with an error, never with a wrong answer.

use crate::error::{MathsError, Result};
use crate::expr::value::{Condition, Conditions, EvalResult, Evidence, Expr, SymId};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// How the reducer treats a head's arguments: a set of flags.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Attributes(pub u16);

impl Attributes {
    pub const NONE: Attributes = Attributes(0);
    pub const HOLD_FIRST: Attributes = Attributes(1);
    pub const HOLD_REST: Attributes = Attributes(2);
    pub const HOLD_ALL: Attributes = Attributes(3);
    /// The order of the arguments does not matter.
    pub const ORDERLESS: Attributes = Attributes(4);
    /// Nested calls open: `f[f[a, b], c]` is `f[a, b, c]`.
    pub const FLAT: Attributes = Attributes(8);
    /// Applies to each element of a list.
    pub const LISTABLE: Attributes = Attributes(32);
    /// A number for numbers.
    pub const NUMERIC_FUNCTION: Attributes = Attributes(64);

    pub const fn with(self, o: Attributes) -> Attributes {
        Attributes(self.0 | o.0)
    }

    pub const fn has(self, o: Attributes) -> bool {
        self.0 & o.0 == o.0
    }
}

/// Computes `head[args]`. The arguments are evaluated (unless the head holds them). `None` leaves the call as it is;
/// a result is taken as finished, so a builtin that builds something to evaluate calls [`Env::evaluate`] on it.
pub type BuiltinFn = fn(&mut Env, &[Expr]) -> Result<Option<Expr>>;

/// Computes `head[params...][args...]`: a head that is itself a call, such as a tabulated function.
pub type OperatorFn = fn(&mut Env, &[Expr], &[Expr]) -> Result<Option<Expr>>;

/// A function the reducer knows.
#[derive(Clone, Copy)]
pub struct Builtin {
    pub name: &'static str,
    pub attributes: Attributes,
    pub run: Option<BuiltinFn>,
    pub apply: Option<OperatorFn>,
    /// Its form and what it does, in one line.
    pub help: &'static str,
}

/// The builtins by name. Modules add theirs with [`Registry::add`]; a later one of the same name replaces the earlier.
#[derive(Clone, Default)]
pub struct Registry {
    builtins: HashMap<SymId, Builtin>,
}

impl Registry {
    /// Every builtin of this crate.
    pub fn standard() -> Arc<Registry> {
        static STANDARD: OnceLock<Arc<Registry>> = OnceLock::new();
        STANDARD
            .get_or_init(|| {
                let mut r = Registry::default();
                crate::expr::functions::register(&mut r);
                crate::expr::collections::register(&mut r);
                crate::cas::register(&mut r);
                crate::graphics::register(&mut r);
                crate::stdlib::register(&mut r);
                Arc::new(r)
            })
            .clone()
    }

    pub fn add(&mut self, builtin: Builtin) {
        self.builtins.insert(SymId::new(builtin.name), builtin);
    }

    /// Adds a function of evaluated arguments.
    pub fn function(&mut self, name: &'static str, help: &'static str, run: BuiltinFn) {
        self.with(name, Attributes::NONE, help, run);
    }

    pub fn with(&mut self, name: &'static str, attributes: Attributes, help: &'static str, run: BuiltinFn) {
        self.add(Builtin { name, attributes, run: Some(run), apply: None, help });
    }

    /// Adds a head whose calls are functions.
    pub fn operator(&mut self, name: &'static str, attributes: Attributes, help: &'static str, apply: OperatorFn) {
        let run = self.get(SymId::new(name)).and_then(|b| b.run);
        self.add(Builtin { name, attributes, run, apply: Some(apply), help });
    }

    pub fn get(&self, name: SymId) -> Option<&Builtin> {
        self.builtins.get(&name)
    }

    /// The builtins by name, for completion and help.
    pub fn all(&self) -> Vec<&Builtin> {
        let mut out: Vec<_> = self.builtins.values().collect();
        out.sort_by_key(|b| b.name);
        out
    }
}

/// Fuel for one evaluation unless its owner sets another amount.
pub const DEFAULT_FUEL: u64 = 200_000_000;

/// How deep evaluations nest. A web page's stack is the smaller one.
#[cfg(not(target_arch = "wasm32"))]
pub const MAX_DEPTH: u32 = 256;
#[cfg(target_arch = "wasm32")]
pub const MAX_DEPTH: u32 = 160;

/// An evaluation's state: the values of names (a document's numbers while a plot samples), the builtins, the fuel, and
/// what the current evaluation found.
#[derive(Clone)]
pub struct Env {
    registry: Arc<Registry>,
    definitions: HashMap<SymId, Expr>,
    /// Fuel each call of [`Env::eval`] starts with.
    pub fuel_limit: u64,
    fuel: u64,
    cancel: Arc<AtomicBool>,
    depth: u32,
    unique: u64,
    pub(crate) conditions: Conditions,
    pub(crate) evidence: Option<Evidence>,
    pub(crate) diagnostics: Vec<String>,
    /// The state of the random numbers.
    pub(crate) random: u64,
}

impl Default for Env {
    fn default() -> Self {
        Self::new()
    }
}

impl Env {
    pub fn new() -> Self {
        Self::with_registry(Registry::standard())
    }

    pub fn with_registry(registry: Arc<Registry>) -> Self {
        Env {
            registry,
            definitions: HashMap::new(),
            fuel_limit: DEFAULT_FUEL,
            fuel: DEFAULT_FUEL,
            cancel: Arc::default(),
            depth: 0,
            unique: 0,
            conditions: Conditions::default(),
            evidence: None,
            diagnostics: Vec::new(),
            random: 0,
        }
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Setting the flag ends the evaluation in progress with [`MathsError::Cancelled`].
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    /// Takes `cost` steps of fuel: every loop over user-sized data pays per element.
    pub fn charge(&mut self, cost: u64) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(MathsError::Cancelled);
        }
        match self.fuel.checked_sub(cost) {
            Some(left) => {
                self.fuel = left;
                Ok(())
            }
            None => {
                self.fuel = 0;
                Err(MathsError::OutOfFuel)
            }
        }
    }

    /// Notes a condition the result rests on.
    pub fn require(&mut self, condition: Condition) {
        self.conditions.add(condition);
    }

    pub fn note(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !self.diagnostics.contains(&text) {
            self.diagnostics.push(text);
        }
    }

    /// The evidence of the statement just checked.
    pub fn set_evidence(&mut self, evidence: Evidence) {
        self.evidence = Some(evidence);
    }

    /// Evaluates with a full tank and reports everything: an error leaves the expression as it was, with a diagnostic.
    pub fn eval(&mut self, e: &Expr) -> EvalResult {
        self.try_eval(e).unwrap_or_else(|error| {
            self.diagnostics.push(error.to_string());
            EvalResult {
                expr: e.clone(),
                conditions: std::mem::take(&mut self.conditions),
                evidence: Evidence::Unknown,
                diagnostics: std::mem::take(&mut self.diagnostics),
            }
        })
    }

    /// Like [`Env::eval`], with an error as an error.
    pub fn try_eval(&mut self, e: &Expr) -> Result<EvalResult> {
        self.begin();
        let expr = self.evaluate(e)?;
        Ok(self.report(expr))
    }

    /// Starts an evaluation: a full tank, and nothing found yet.
    pub(crate) fn begin(&mut self) {
        self.refuel();
        self.conditions = Conditions::default();
        self.evidence = None;
        self.diagnostics.clear();
    }

    /// The result with what was found on the way.
    pub(crate) fn report(&mut self, expr: Expr) -> EvalResult {
        EvalResult {
            expr,
            conditions: std::mem::take(&mut self.conditions),
            evidence: self.evidence.take().unwrap_or(Evidence::Unknown),
            diagnostics: std::mem::take(&mut self.diagnostics),
        }
    }

    /// Another evaluation's state with the same builtins and the same cancel flag.
    pub(crate) fn sibling(&self) -> Env {
        Env { cancel: self.cancel.clone(), ..Env::with_registry(self.registry.clone()) }
    }

    /// The standard builtins under this cancel flag.
    pub(crate) fn with_shared(cancel: &Arc<AtomicBool>) -> Env {
        Env { cancel: cancel.clone(), ..Env::new() }
    }

    /// A full tank for the next computation.
    pub fn refuel(&mut self) {
        self.fuel = self.fuel_limit;
        self.depth = 0;
    }

    /// Leaves at most `budget` fuel for now, and answers how much is set aside.
    pub(crate) fn set_aside(&mut self, budget: u64) -> u64 {
        let aside = self.fuel.saturating_sub(budget);
        self.fuel -= aside;
        aside
    }

    pub(crate) fn put_back(&mut self, aside: u64) {
        self.fuel += aside;
    }

    pub fn is_defined(&self, name: SymId) -> bool {
        self.definitions.contains_key(&name)
    }

    pub fn definition(&self, name: SymId) -> Option<&Expr> {
        self.definitions.get(&name)
    }

    pub fn define(&mut self, name: SymId, value: Expr) {
        self.definitions.insert(name, value);
    }

    pub fn clear(&mut self, name: SymId) {
        self.definitions.remove(&name);
    }

    pub fn attributes(&self, name: SymId) -> Attributes {
        self.registry.get(name).map_or(Attributes::NONE, |b| b.attributes)
    }

    /// A symbol no input can name, for a local variable.
    pub fn unique(&mut self, base: &str) -> SymId {
        self.unique += 1;
        SymId::new(&format!("{base}${}", self.unique))
    }

    /// Runs `f` with `name` holding `value` (or nothing), then restores what it held.
    pub fn with_value<T>(&mut self, name: SymId, value: Option<Expr>, f: impl FnOnce(&mut Env) -> Result<T>) -> Result<T> {
        let old = self.definitions.remove(&name);
        if let Some(value) = value {
            self.define(name, value);
        }
        let result = f(self);
        match old {
            Some(old) => self.definitions.insert(name, old),
            None => self.definitions.remove(&name),
        };
        result
    }

    /// The value of an expression.
    pub fn evaluate(&mut self, e: &Expr) -> Result<Expr> {
        self.charge(1)?;
        match e {
            Expr::Sym(s) => match self.definition(*s).cloned() {
                Some(value) => self.nested(|env| env.evaluate(&value)),
                None => Ok(e.clone()),
            },
            Expr::Call(head, args) => self.nested(|env| env.evaluate_call(head, args)),
            Expr::Assoc(pairs) => self.nested(|env| {
                let pairs = pairs.iter().map(|(k, v)| Ok((env.evaluate(k)?, env.evaluate(v)?))).collect::<Result<Vec<_>>>()?;
                Ok(Expr::Assoc(pairs.into()))
            }),
            _ => Ok(e.clone()),
        }
    }

    fn nested<T>(&mut self, f: impl FnOnce(&mut Env) -> Result<T>) -> Result<T> {
        self.deeper(1, f)
    }

    /// Runs `f` nested by `levels` of the depth an evaluation may have. A recursive method takes as many as its stack
    /// frames are larger than the evaluator's, so no input overflows the stack.
    pub fn deeper<T>(&mut self, levels: u32, f: impl FnOnce(&mut Env) -> Result<T>) -> Result<T> {
        if !self.has_room(levels) {
            return Err(MathsError::TooDeep);
        }
        self.depth += levels;
        let result = f(self);
        self.depth -= levels;
        result
    }

    /// Whether [`Env::deeper`] could still nest by `levels`.
    pub fn has_room(&self, levels: u32) -> bool {
        self.depth + levels <= MAX_DEPTH
    }

    fn evaluate_call(&mut self, head: &Expr, args: &[Expr]) -> Result<Expr> {
        let head = self.evaluate(head)?;
        let attributes = head.as_sym().map_or(Attributes::NONE, |s| self.attributes(s));
        let mut values = Vec::with_capacity(args.len());
        for (i, a) in args.iter().enumerate() {
            let held = attributes.has(if i == 0 { Attributes::HOLD_FIRST } else { Attributes::HOLD_REST });
            values.push(if held { a.clone() } else { self.evaluate(a)? });
        }
        self.dispatch(head, values, attributes)
    }

    /// `f[args...]` for arguments that are evaluated already.
    pub fn apply(&mut self, f: &Expr, args: Vec<Expr>) -> Result<Expr> {
        self.charge(1)?;
        self.nested(|env| {
            let attributes = f.as_sym().map_or(Attributes::NONE, |s| env.attributes(s));
            env.dispatch(f.clone(), args, attributes)
        })
    }

    fn dispatch(&mut self, head: Expr, mut args: Vec<Expr>, attributes: Attributes) -> Result<Expr> {
        let Some(name) = head.as_sym() else {
            if let Some((outer, params)) = head.as_call() {
                if let Some(apply) = self.registry.get(SymId::new(outer)).and_then(|b| b.apply) {
                    if let Some(value) = apply(self, params, &args)? {
                        return Ok(value);
                    }
                }
            }
            return Ok(Expr::Call(Box::new(head), args.into()));
        };
        if attributes.has(Attributes::FLAT) && args.iter().any(|a| a.args_of(name.name()).is_some()) {
            args = args.into_iter().flat_map(|a| a.args_of(name.name()).map_or_else(|| vec![a.clone()], <[Expr]>::to_vec)).collect();
        }
        if attributes.has(Attributes::ORDERLESS) {
            args.sort();
        }
        if attributes.has(Attributes::LISTABLE) {
            if let Some(result) = self.over_lists(name, &head, &args)? {
                return Ok(result);
            }
        }
        if let Some(run) = self.registry.get(name).and_then(|b| b.run) {
            if let Some(value) = run(self, &args)? {
                return Ok(value);
            }
        }
        Ok(Expr::Call(Box::new(head), args.into()))
    }

    /// A listable head over its list arguments.
    fn over_lists(&mut self, name: SymId, head: &Expr, args: &[Expr]) -> Result<Option<Expr>> {
        // One packed argument of an elementary function stays packed.
        if let [Expr::PackedF64(shape, data)] = args {
            let x = SymId::new("x");
            if let Ok(program) = crate::expr::numeric::NumProg::compile(&[Expr::call(name.name(), [Expr::Sym(x)])], &[x]) {
                self.charge(data.len() as u64)?;
                let mut scratch = Vec::new();
                let mut out = Vec::with_capacity(data.len());
                for value in data.iter() {
                    let mut y = [0.0];
                    program.run(&[*value], &mut scratch, &mut y);
                    out.push(y[0]);
                }
                // A NaN is a complex value: leave those to the general path.
                if out.iter().zip(data.iter()).all(|(y, x)| !y.is_nan() || x.is_nan()) {
                    return Ok(Some(Expr::PackedF64(shape.clone(), out.into())));
                }
            }
        }
        let Some(len) = args.iter().find_map(|a| a.items().map(|i| i.len())) else { return Ok(None) };
        let lists: Vec<_> = args.iter().map(Expr::items).collect();
        if lists.iter().flatten().any(|l| l.len() != len) {
            return Err(MathsError::Argument(format!("`{}`: lists of different lengths do not combine element by element", name.name())));
        }
        self.charge(len as u64)?;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            let row = args.iter().zip(&lists).map(|(a, l)| l.as_ref().map_or_else(|| a.clone(), |l| l[i].clone())).collect();
            out.push(self.apply(head, row)?);
        }
        Ok(Some(Expr::list(out)))
    }

    /// `e` with `x` replaced by `value`, evaluated.
    pub fn substitute(&mut self, e: &Expr, x: SymId, value: &Expr) -> Result<Expr> {
        self.evaluate(&e.replace_sym(x, value))
    }
}
