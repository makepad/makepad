//! The language of this crate: Splash, with terms as values.
//!
//! A [`Runtime`] is a Splash VM whose functions are the builtins of an [`Env`], under their Splash names ([`names`]).
//! Numbers, texts, lists and objects are the VM's own. What they cannot say (`1/3`, `pi`, `x**2`, a quantity, a picture) is a
//! term: an object that holds an [`Expr`], with arithmetic, calls and methods.
//!
//! A function of mathematics is a Splash function. One that is needed as a formula (to differentiate, to compile for a plot) is
//! called once with symbols for its parameters, and what it returns is the formula. A function that decides by its argument has
//! no formula: numeric methods call it for each value ([`sample`]).

mod library;
mod lower;
mod plots;
mod value;

pub use lower::{lower, Free, Lowered};
pub use value::exact;

use crate::error::{MathsError, Result};
use crate::expr::numeric::{to_complex, to_real, SplashFn};
use crate::expr::{Env, EvalResult, Expr, Registry, SymId};
use crate::num::Cx;
use crate::syntax::names;
use makepad_script::*;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;

/// How far functions that call the VM from the algebra nest.
const MAX_NESTING: u32 = 24;

/// The work that finding the formula of a function may take, in terms built.
const LONGEST_FORMULA: u64 = 200_000;

/// What the natives, the terms and the numeric methods of one runtime share. The evaluation's state is in one place at a time:
/// here while the VM runs, and with the builtin while that runs.
pub(crate) struct Shared {
    env: RefCell<Option<Env>>,
    /// The VM while a builtin runs that may call a Splash function.
    vm: RefCell<Option<Box<ScriptVmBase>>>,
    /// The type of the handles, the prototype and the call of a term.
    kind: Cell<Option<(ScriptHandleType, ScriptObject, ScriptFnPtr)>>,
    range_proto: Cell<Option<ScriptObject>>,
    /// The Splash functions that numeric methods call, by number, with the source text they belong to.
    functions: RefCell<HashMap<i64, (Rc<str>, ScriptObjectRef)>>,
    /// The last sampled function, its arguments and value: a list is asked for once per element.
    last: RefCell<Option<(i64, Vec<Expr>, Expr)>>,
    /// The first error of a run: the VM has only stopped.
    error: RefCell<Option<MathsError>>,
    stop: Stop,
    /// Numbers stay doubles: a function is being sampled.
    sampling: Cell<bool>,
    /// Decimals stay decimals: a value is being shown.
    showing: Cell<bool>,
    /// Pictures stay calls: a formula is being made of them.
    holding: Cell<bool>,
    nesting: Cell<u32>,
    /// The numbers the texts defined: what a plot keeps by name, so that it need not compile anew for another value.
    numbers: RefCell<BTreeMap<String, Expr>>,
    /// The numbers whose names are symbols now ([`with_symbols`]).
    named: RefCell<Vec<SymId>>,
    /// The points the texts defined, for the same reason: a short list of numbers, which a reader may drag.
    points: RefCell<BTreeMap<String, Vec<Expr>>>,
    globals: Cell<ScriptObject>,
    /// The source text that runs.
    key: RefCell<Rc<str>>,
}

thread_local! {
    /// The runtimes of the functions by number: a compiled formula knows no more than that.
    static FUNCTIONS: RefCell<HashMap<i64, Weak<Shared>>> = RefCell::default();
}

/// Ends a run from anywhere, any thread too.
#[derive(Clone)]
pub struct Stop {
    flag: Arc<AtomicBool>,
    interrupt: interrupt::ScriptInterrupt,
}

impl Stop {
    /// The run in progress ends with [`MathsError::Cancelled`], and so does every later one until [`Stop::clear`].
    pub fn stop(&self) {
        self.flag.store(true, Ordering::Relaxed);
        self.interrupt.stop();
    }

    pub fn clear(&self) {
        self.flag.store(false, Ordering::Relaxed);
        self.interrupt.clear();
    }

    pub fn is_stopped(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
}

/// A Splash VM for mathematics, with the names its texts defined.
///
/// ```
/// use makepad_maths_core::Runtime;
/// let mut r = Runtime::new();
/// assert_eq!(r.run("sin(pi / 6)").unwrap().expr.to_string(), "1/2");
/// assert_eq!(r.run("integrate(|x| x**2, 0..3)").unwrap().expr.to_string(), "9");
/// ```
pub struct Runtime {
    /// `None` only while a run has it.
    vm: Option<Box<ScriptVmBase>>,
    env: Env,
    shared: Rc<Shared>,
    library: ScriptObjectRef,
    globals: ScriptObjectRef,
    defined: HashSet<String>,
    runs: u32,
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let ids: Vec<i64> = self.shared.functions.borrow_mut().drain().map(|f| f.0).collect();
        // The thread may be ending, and its table gone.
        let _ = FUNCTIONS.try_with(|all| ids.iter().for_each(|id| drop(all.borrow_mut().remove(id))));
    }
}

impl Runtime {
    pub fn new() -> Self {
        Self::with_registry(Registry::standard())
    }

    /// A runtime with these builtins: a host replaces one (a plot) before it makes the runtime.
    pub fn with_registry(registry: Arc<Registry>) -> Self {
        let env = Env::with_registry(registry);
        let base = Box::new(ScriptVmBase::new());
        let shared = Rc::new(Shared {
            env: RefCell::default(),
            vm: RefCell::default(),
            kind: Cell::default(),
            range_proto: Cell::new(Some(base.range_proto())),
            functions: RefCell::default(),
            last: RefCell::default(),
            error: RefCell::default(),
            stop: Stop { flag: env.cancel_flag(), interrupt: base.interrupt_handle() },
            sampling: Cell::default(),
            showing: Cell::default(),
            holding: Cell::default(),
            nesting: Cell::default(),
            numbers: RefCell::default(),
            named: RefCell::default(),
            points: RefCell::default(),
            globals: Cell::new(ScriptObject::ZERO),
            key: RefCell::new("".into()),
        });
        let mut host = ScriptVmHost::new((), ());
        let mut vm = ScriptVm { host: host.host_context(), bx: base };
        vm.set_bail_on_uncaught_error(true);
        let library = library::register(&mut vm, &shared, env.registry());
        vm.set_object_op_hook(Some(library::operate));
        let globals = vm.heap_mut().new_with_proto(library.into());
        shared.globals.set(globals);
        let (library, globals) = (vm.new_object_ref(library), vm.new_object_ref(globals));
        Runtime { vm: Some(vm.bx), env, shared, library, globals, defined: HashSet::new(), runs: 0 }
    }

    /// The builtins and the limits.
    pub fn env(&self) -> &Env {
        &self.env
    }

    pub fn env_mut(&mut self) -> &mut Env {
        &mut self.env
    }

    /// What ends a run from another thread.
    pub fn stop_handle(&self) -> Stop {
        self.shared.stop.clone()
    }

    /// Runs a text and reports the value of its last statement. What it defines stays defined.
    pub fn run(&mut self, source: &str) -> Result<EvalResult> {
        self.runs += 1;
        self.run_as(&format!("input {}", self.runs), source)
    }

    /// Runs a text in the place of the one that ran under the same key before.
    pub fn run_as(&mut self, key: &str, source: &str) -> Result<EvalResult> {
        self.run_text(key, source, true)
    }

    /// The value of a text; what it defines is gone afterwards.
    pub fn eval(&mut self, key: &str, source: &str) -> Result<EvalResult> {
        self.run_text(key, source, false)
    }

    fn run_text(&mut self, key: &str, source: &str, keeps: bool) -> Result<EvalResult> {
        let lowered = lower(source, !self.defined.contains("u"))?;
        self.admit(&lowered)?;
        self.forget(key);
        self.shared.key.replace(key.into());
        self.env.begin();
        let module = ScriptMod::new("", "maths", key, 0, 0, &lowered.code, &[]);
        let defines = if keeps { &lowered.defines[..] } else { &[] };
        let expr = self.enter(|vm, shared, globals| {
            let value = guarded(vm, shared, u64::MAX, |vm| vm.eval_in_scope(module, globals))?;
            let scope = vm.body_by_file(key, None).and_then(|body| vm.body_end_scope(body));
            for name in defines {
                let id = id_of(name);
                let value = scope.map_or(NIL, |s| vm.value(s, id));
                vm.set_value_def(globals, id, value);
                shared.note_value(name, value::to_expr(vm.heap(), shared, value).ok().as_ref());
            }
            if value::is_function(vm.heap(), value) {
                // Its formula has the names of the numbers in it, not their values.
                let own = parameters(vm, value);
                let args: Vec<Expr> = own.iter().copied().map(Expr::Sym).collect();
                let notes = shared.notes();
                let body = match with_symbols(vm, shared, &own, false, |vm| trace(vm, shared, value, &args)) {
                    Err(error) if error.is_stop() => return Err(error),
                    Err(_) => formula(vm, shared, value, &own, &[]),
                    found => found,
                };
                // A function of lists or objects does nothing with a symbol or a number. What is wrong with it, its calls say.
                let body = match body {
                    Err(error) if error.is_stop() => return Err(error),
                    Err(_) => {
                        let id = keep(vm, shared, value)?;
                        Expr::Call(Box::new(Expr::call("Closure", [Expr::int(id)])), args.clone().into())
                    }
                    Ok(body) => body,
                };
                // Nor does it matter that a symbol is no point of a picture.
                shared.env.borrow_mut().iter_mut().for_each(|env| env.diagnostics.truncate(notes));
                return Ok(Expr::call("Function", [Expr::list(args), body]));
            }
            shared.showing.set(true);
            let shown = argument(vm, shared, value);
            shared.showing.set(false);
            shown
        })?;
        self.defined.extend(defines.iter().cloned());
        if let Some(vm) = &mut self.vm {
            vm.gc_if_needed();
        }
        Ok(self.env.report(expr))
    }

    /// The number a name has.
    pub fn number(&self, name: &str) -> Option<Expr> {
        self.shared.numbers.borrow().get(name).cloned()
    }

    /// Evaluates terms while the numbers and points of the texts have their values: a plot, and the picture of a
    /// `manipulate`, keep them by name.
    pub fn with_values<T>(&mut self, f: impl FnOnce(&mut Env) -> T) -> T {
        let values = self.shared.values();
        values.during(&mut self.env, f)
    }

    /// Does something while these names are symbols without a value.
    pub fn with_free<T>(&mut self, names: &[SymId], f: impl FnOnce(&mut Runtime) -> T) -> T {
        let globals = self.globals.as_object();
        let mut were = Vec::new();
        for name in names {
            let (id, number) = (id_of(name.name()), self.shared.numbers.borrow_mut().remove(name.name()));
            let _ = self.enter(|vm, shared, globals| {
                were.push((id, vm.value(globals, id), number));
                let v = value::term(vm.heap_mut(), shared, Expr::Sym(value::symbol(name.name())));
                vm.set_value_def(globals, id, v);
                Ok(())
            });
        }
        let kept: Vec<ScriptObjectRef> = self.vm.iter_mut().flat_map(|vm| were.iter().filter_map(|w| w.1.as_object().map(|o| vm.heap_mut().new_object_ref(o))).collect::<Vec<_>>()).collect();
        let result = f(self);
        for (name, (id, value, number)) in names.iter().zip(were) {
            let _ = self.enter(|vm, _, _| {
                vm.set_value_def(globals, id, value);
                Ok(())
            });
            if let Some(number) = number {
                self.shared.numbers.borrow_mut().insert(name.name().into(), number);
            }
        }
        drop(kept);
        result
    }

    /// Checks the names of a text, and makes symbols of those that nothing defines.
    fn admit(&mut self, text: &Lowered) -> Result<()> {
        let wrong = |span: std::ops::Range<usize>, message: String| Err(MathsError::parse(span, message));
        if let Some(name) = text.defines.iter().find(|d| self.is_builtin(d) && !names::is_shadowable(d)) {
            return wrong(0..0, format!("`{name}` is built in and cannot be redefined"));
        }
        for f in &text.free {
            // `u` alone is a letter; units are `u.km`.
            if self.defined.contains(&f.name) || self.is_builtin(&f.name) && f.name != "u" {
                continue;
            }
            if f.called {
                let near = self.names().into_iter().find(|n| n.replace('_', "") == f.name.to_lowercase().replace('_', ""));
                return wrong(f.span.clone(), format!("there is no function `{}`{}", f.name, near.map_or(String::new(), |n| format!(": did you mean `{n}`?"))));
            }
            let (symbol, id) = (Expr::Sym(value::symbol(&f.name)), id_of(&f.name));
            self.enter(|vm, shared, globals| {
                let v = value::term(vm.heap_mut(), shared, symbol);
                vm.set_value_def(globals, id, v);
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Whether the library has the name.
    pub fn is_builtin(&self, name: &str) -> bool {
        self.vm.as_ref().is_some_and(|vm| vm.heap_ref().object_own_value(self.library.as_object(), &id_of(name).into()).is_some()) || name == "u"
    }

    /// The names of the library, in order.
    pub fn names(&self) -> Vec<String> {
        let Some(vm) = &self.vm else { return Vec::new() };
        let mut out: Vec<String> = value::fields(vm.heap_ref(), self.library.as_object()).into_iter().map(|f| f.0).filter(|n| !n.starts_with("maths_")).collect();
        out.sort();
        out
    }

    /// The value of an expression, with a method's failure as an error.
    pub fn value_of(&mut self, source: &str) -> Result<Expr> {
        self.run(source).map(|r| r.expr)
    }

    /// Whether a text or the host defined the name.
    pub fn is_defined(&self, name: &str) -> bool {
        self.defined.contains(name)
    }

    /// Gives a name a value.
    pub fn define(&mut self, name: &str, value: Expr) {
        let id = id_of(name);
        self.shared.note_value(name, Some(&value));
        let _ = self.enter(|vm, shared, globals| {
            let v = value::from_expr(vm.heap_mut(), shared, value);
            vm.set_value_def(globals, id, v);
            Ok(())
        });
        self.defined.insert(name.into());
    }

    /// Takes a name's value: it is a symbol again.
    pub fn clear(&mut self, name: &str) {
        if self.defined.remove(name) {
            self.shared.note_value(name, None);
            let id = id_of(name);
            // A builtin of the same name is there again.
            let value = self.vm.as_ref().and_then(|vm| vm.heap_ref().object_own_value(self.library.as_object(), &id.into()));
            let symbol = Expr::Sym(value::symbol(name));
            let _ = self.enter(|vm, shared, globals| {
                let v = value.unwrap_or_else(|| value::term(vm.heap_mut(), shared, symbol));
                vm.set_value_def(globals, id, v);
                Ok(())
            });
        }
    }

    /// Lets go of the functions that belong to a text.
    pub fn forget(&mut self, key: &str) {
        self.shared.functions.borrow_mut().retain(|id, (of, _)| {
            let stays = **of != *key;
            if !stays {
                FUNCTIONS.with(|all| all.borrow_mut().remove(id));
            }
            stays
        });
        self.shared.last.take();
    }

    fn enter<T>(&mut self, f: impl FnOnce(&mut ScriptVm, &Rc<Shared>, ScriptObject) -> Result<T>) -> Result<T> {
        let Some(bx) = self.vm.take() else { return Err(MathsError::NoAnswer("the last run did not end".into())) };
        let sibling = self.env.sibling();
        self.shared.env.replace(Some(std::mem::replace(&mut self.env, sibling)));
        let mut host = ScriptVmHost::new((), ());
        let mut vm = ScriptVm { host: host.host_context(), bx };
        let result = f(&mut vm, &self.shared, self.globals.as_object());
        self.vm = Some(vm.bx);
        if let Some(env) = self.shared.env.take() {
            self.env = env;
        }
        result
    }
}

fn id_of(name: &str) -> LiveId {
    LiveId::from_str_with_lut(name).unwrap_or_else(|_| LiveId::from_str(name))
}

impl Shared {
    /// How many notes the evaluation has made.
    fn notes(&self) -> usize {
        self.env.borrow().as_ref().map_or(0, |env| env.diagnostics.len())
    }

    /// Keeps what a plot may read by name: a number, or a point.
    fn note_value(&self, name: &str, value: Option<&Expr>) {
        let (mut numbers, mut points) = (self.numbers.borrow_mut(), self.points.borrow_mut());
        numbers.remove(name);
        points.remove(name);
        match value {
            Some(e) if e.is_number() || matches!(e, Expr::Quantity(_)) => {
                numbers.insert(name.into(), e.clone());
            }
            Some(e) => if let Some(items) = e.items().filter(|i| (2..=3).contains(&i.len()) && i.iter().all(|x| to_real(x).is_some())) {
                points.insert(name.into(), items.into_owned());
            },
            None => {}
        }
    }
}

/// The numbers and coordinates of the texts, under the names that formulas keep.
struct Values(Vec<(SymId, Expr)>);

impl Shared {
    fn values(&self) -> Values {
        let mut all: Vec<(SymId, Expr)> = self.numbers.borrow().iter().map(|(n, e)| (value::symbol(n), e.clone())).collect();
        for (name, at) in self.points.borrow().iter() {
            all.extend(at.iter().enumerate().map(|(i, x)| (coordinate(name, i), x.clone())));
        }
        Values(all)
    }
}

impl Values {
    fn during<T>(self, env: &mut Env, f: impl FnOnce(&mut Env) -> T) -> T {
        let names: Vec<SymId> = self.0.iter().map(|n| n.0).collect();
        self.0.into_iter().for_each(|(name, e)| env.define(name, e));
        let result = f(env);
        names.into_iter().for_each(|n| env.clear(n));
        result
    }
}

/// The symbol of a point's coordinate.
fn coordinate(name: &str, i: usize) -> SymId {
    SymId::new(&format!("{name}${}", i + 1))
}

/// Runs something while the names of numbers, but for these, are symbols, and with `points` the coordinates of points too.
fn with_symbols<T>(vm: &mut ScriptVm, shared: &Rc<Shared>, but: &[SymId], points: bool, f: impl FnOnce(&mut ScriptVm) -> T) -> T {
    let mut names: Vec<(LiveId, SymId, Expr)> = shared.numbers.borrow().keys().map(|n| (id_of(n), value::symbol(n), Expr::Sym(value::symbol(n)))).collect();
    if points {
        let all = shared.points.borrow();
        names.extend(all.iter().map(|(n, at)| (id_of(n), value::symbol(n), Expr::list((0..at.len()).map(|i| Expr::Sym(coordinate(n, i))).collect::<Vec<_>>()))));
    }
    names.retain(|n| !but.contains(&n.1));
    let named = names.iter().map(|n| n.1).collect();
    let globals = shared.globals.get();
    let mut were = Vec::with_capacity(names.len());
    for (id, _, stand_in) in names {
        were.push((id, vm.value(globals, id)));
        let v = value::from_expr(vm.heap_mut(), shared, stand_in);
        vm.set_value_def(globals, id, v);
    }
    let outer = shared.named.replace(named);
    let result = f(vm);
    shared.named.replace(outer);
    for (id, v) in were {
        vm.set_value_def(globals, id, v);
    }
    result
}

/// Runs something in the VM: its errors, or the first one of a builtin, are the result's.
fn guarded(vm: &mut ScriptVm, shared: &Shared, limit: u64, run: impl FnOnce(&mut ScriptVm) -> ScriptValue) -> Result<ScriptValue> {
    if shared.stop.is_stopped() {
        return Err(MathsError::Cancelled);
    }
    let limit = limit.min(shared.env.borrow().as_ref().map_or(u64::MAX, |env| env.fuel_limit));
    vm.capture_errors_nested();
    let _ = vm.bx.take_limit_hit();
    let value = vm.with_instruction_limit(limit, run);
    let records = vm.take_error_records();
    vm.capture_errors_restore();
    let is_out = vm.bx.take_limit_hit().is_some();
    let error = shared.error.take();
    if shared.stop.is_stopped() {
        return Err(MathsError::Cancelled);
    }
    shared.stop.interrupt.clear();
    if let Some(error) = error {
        return Err(error);
    }
    if is_out {
        return Err(MathsError::OutOfFuel);
    }
    match records.first() {
        Some(e) => Err(MathsError::Script { line: e.loc().map_or(0, |l| l.line()), message: e.message().to_string() }),
        None if value.is_err() => Err(MathsError::Script { line: 0, message: "the text has no value".into() }),
        None => Ok(value),
    }
}

/// Runs a builtin: it has the evaluation's state, and the VM waits in case it calls a function.
fn with_env<T>(vm: &mut ScriptVm, shared: &Shared, f: impl FnOnce(&mut Env) -> Result<T>) -> Result<T> {
    let Some(mut env) = shared.env.take() else { return Err(MathsError::NoAnswer("an evaluation is in progress already".into())) };
    let waits = !shared.functions.borrow().is_empty();
    if waits {
        shared.vm.replace(Some(std::mem::replace(&mut vm.bx, Box::new(ScriptVmBase::empty()))));
    }
    let result = f(&mut env);
    if waits {
        if let Some(bx) = shared.vm.take() {
            vm.bx = bx;
        }
    }
    shared.env.replace(Some(env));
    result
}

/// The value of a Splash function for these arguments; `None` where they are no numbers, so that the call stays.
pub(crate) fn call(f: SplashFn, args: &[Expr]) -> Result<Option<Expr>> {
    if args.iter().any(|a| !a.is_number() && !matches!(a, Expr::Quantity(_) | Expr::Bool(_) | Expr::Str(_)) && !(a.is_list() && a.variables().is_empty())) {
        return Ok(None);
    }
    let shared = FUNCTIONS.with(|all| all.borrow().get(&f.id).and_then(Weak::upgrade));
    let Some(shared) = shared else { return Err(MathsError::NoAnswer("the function is no longer there".into())) };
    let part = |value: &Expr| match f.part {
        Some(i) => value.items().and_then(|v| v.get(i as usize).cloned()),
        None => Some(value.clone()),
    };
    if let Some((id, at, value)) = &*shared.last.borrow() {
        if *id == f.id && at[..] == *args && at.iter().zip(args).all(|(a, b)| std::mem::discriminant(a) == std::mem::discriminant(b)) {
            return Ok(part(value));
        }
    }
    let Some(function) = shared.functions.borrow().get(&f.id).map(|f| f.1.as_object()) else { return Ok(None) };
    if shared.nesting.get() >= MAX_NESTING {
        return Err(MathsError::TooDeep);
    }
    let Some(bx) = shared.vm.take() else { return Ok(None) };
    // The builtin that asks has the state: what the function computes needs one of its own.
    let registry_env = Env::with_shared(&shared.stop.flag);
    let outer = shared.env.replace(Some(registry_env));
    shared.nesting.set(shared.nesting.get() + 1);
    let sampling = shared.sampling.replace(args.iter().any(|a| matches!(a, Expr::Real(_) | Expr::Complex(..))));
    let mut host = ScriptVmHost::new((), ());
    let mut vm = ScriptVm { host: host.host_context(), bx };
    let values: Vec<ScriptValue> = args.iter().map(|a| value::from_expr(vm.heap_mut(), &shared, a.clone())).collect();
    let result = guarded(&mut vm, &shared, u64::MAX, |vm| vm.call(function.into(), &values)).and_then(|v| argument(&mut vm, &shared, v));
    shared.sampling.set(sampling);
    shared.nesting.set(shared.nesting.get() - 1);
    shared.env.replace(outer);
    shared.vm.replace(Some(vm.bx));
    let value = result?;
    let out = part(&value);
    shared.last.replace(Some((f.id, args.to_vec(), value)));
    Ok(out)
}

/// The number a Splash function has for numbers; `None` where it has none.
pub(crate) fn sample(f: SplashFn, args: &[Expr]) -> Option<Cx> {
    match call(f, args).ok()?? {
        Expr::Bool(b) => Some(Cx::real(f64::from(u8::from(b)))),
        value => to_complex(&value),
    }
}

/// The term a value is, with a function as `function(parameters, formula)`.
fn argument(vm: &mut ScriptVm, shared: &Rc<Shared>, v: ScriptValue) -> Result<Expr> {
    if value::is_function(vm.heap(), v) {
        let params = parameters(vm, v);
        let body = formula(vm, shared, v, &params, &[])?;
        return Ok(Expr::call("Function", [Expr::list(params.into_iter().map(Expr::Sym).collect::<Vec<_>>()), body]));
    }
    // Functions may be inside lists.
    if let Some(a) = v.as_array() {
        let items = value::array_values(vm.heap(), a);
        if items.iter().any(|i| i.as_array().is_some() || i.as_object().is_some()) {
            return Ok(crate::expr::collections::pack(items.into_iter().map(|i| argument(vm, shared, i)).collect::<Result<_>>()?));
        }
    }
    if let Some(o) = v.as_object().filter(|_| value::cell(vm.heap(), v).is_none() && value::plain_range(vm.heap(), shared, v).is_none()) {
        let fields = value::fields(vm.heap(), o);
        return Ok(Expr::Assoc(fields.into_iter().map(|(k, v)| Ok((Expr::string(&k), argument(vm, shared, v)?))).collect::<Result<Vec<_>>>()?.into()));
    }
    value::to_expr(vm.heap(), shared, v).map_err(MathsError::Argument)
}

/// The parameters of a function as symbols.
fn parameters(vm: &ScriptVm, f: ScriptValue) -> Vec<SymId> {
    let Some(o) = f.as_object() else { return Vec::new() };
    let heap = vm.heap();
    (0..heap.vec_len(o)).map(|i| heap.vec_key_value(o, i, NoTrap).key).filter_map(|k| value::key_text(heap, k)).map(|n| value::symbol(&n)).collect()
}

/// What a function returns for symbols: its formula.
fn trace(vm: &mut ScriptVm, shared: &Rc<Shared>, f: ScriptValue, args: &[Expr]) -> Result<Expr> {
    let (sampling, showing) = (shared.sampling.replace(false), shared.showing.replace(false));
    let aside = shared.env.borrow_mut().as_mut().map_or(0, |env| env.set_aside(LONGEST_FORMULA));
    let values: Vec<ScriptValue> = args.iter().map(|a| value::from_expr(vm.heap_mut(), shared, a.clone())).collect();
    let found = guarded(vm, shared, 50_000_000, |vm| vm.call(f, &values)).and_then(|v| argument(vm, shared, v));
    shared.sampling.set(sampling);
    shared.showing.set(showing);
    if let Some(env) = &mut *shared.env.borrow_mut() {
        env.put_back(aside);
    }
    let found = match found {
        // A loop whose terms double with every turn: a program, though it has a formula.
        Err(MathsError::OutOfFuel) if aside > 0 => return Err(MathsError::Argument("the formula of this function is too long".into())),
        found => found?,
    };
    match found {
        e if e.is_sym("Null") => Err(MathsError::Argument("the function returns nothing".into())),
        e => Ok(e),
    }
}

/// Keeps a function to be called by its number.
fn keep(vm: &mut ScriptVm, shared: &Rc<Shared>, f: ScriptValue) -> Result<i64> {
    let Some(o) = f.as_object() else { return Err(MathsError::Argument("this is no function".into())) };
    static NEXT: AtomicI64 = AtomicI64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = vm.new_object_ref(o);
    shared.functions.borrow_mut().insert(id, (shared.key.borrow().clone(), root));
    FUNCTIONS.with(|all| all.borrow_mut().insert(id, Rc::downgrade(shared)));
    Ok(id)
}

/// The formula of a function in these variables, or calls of it for each value where it has none. `probe` is a place where it
/// is defined.
fn formula(vm: &mut ScriptVm, shared: &Rc<Shared>, f: ScriptValue, variables: &[SymId], probe: &[f64]) -> Result<Expr> {
    let args: Vec<Expr> = variables.iter().copied().map(Expr::Sym).collect();
    let why = match trace(vm, shared, f, &args) {
        Ok(e) => return Ok(e),
        Err(error) if error.is_stop() => return Err(error),
        Err(error) => error,
    };
    // How it answers a number tells whether it is a function of numbers, and how many it gives.
    let sampling = shared.sampling.replace(true);
    let values: Vec<ScriptValue> = (0..variables.len()).map(|i| ScriptValue::from_f64(probe.get(i).copied().unwrap_or(0.7))).collect();
    let answer = guarded(vm, shared, 50_000_000, |vm| vm.call(f, &values)).and_then(|v| argument(vm, shared, v));
    shared.sampling.set(sampling);
    let answer = answer.map_err(|error| if matches!(error, MathsError::Script { .. }) || error.is_stop() { error } else { why.clone() })?;
    let id = keep(vm, shared, f)?;
    let call = |params: Vec<Expr>| Expr::Call(Box::new(Expr::call("Closure", params)), args.clone().into());
    match answer.items() {
        Some(parts) => Ok(Expr::list((0..parts.len()).map(|i| call(vec![Expr::int(id), Expr::int(i as i64)])).collect::<Vec<_>>())),
        None if answer.is_sym("Null") => Err(why),
        None => Ok(call(vec![Expr::int(id)])),
    }
}
