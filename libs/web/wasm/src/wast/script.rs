//! The `.wast` script executor: modules, definitions and instances, registration, actions and
//! every assertion form, evaluated against `compile`, `WasmStore` and `Invocation`.
//!
//! Every directive yields at most one [`Check`]. A directive the runner or encoder cannot
//! express is `Unsupported`; it never counts as a pass. Panics are caught per directive and
//! reported as failures.

use super::lexer::{self, Sexpr};
use super::values::{self, Expect};
use super::wat::{self, Encoded};
use super::WatError;
use crate::{compile, compile_fault, CompileFault, CompiledModule, ExternVal, FuncAddr, FuncType, GlobalType, Invocation,
    Limits, Step, TableType, TrapKind, Val, ValType, WasmError, WasmLimits, WasmStore};
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

/// Instruction budget for one invocation; running out is reported as a failure. The engine checks
/// bulk-operation bounds before charging, so the budget only guards against hangs.
pub const FUEL: u64 = 1 << 33;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Status { Pass, Fail, Unsupported }

impl Status {
    pub fn name(self) -> &'static str {
        match self { Status::Pass => "pass", Status::Fail => "fail", Status::Unsupported => "unsupported" }
    }
}

/// The outcome of one directive.
#[derive(Clone, Debug)]
pub struct Check {
    pub line: u32,
    /// `module`, `action`, `assert_return`, `assert_trap`, `assert_exhaustion`, `assert_invalid`,
    /// `assert_malformed` (binary), `assert_malformed_text` (text/quote), `assert_unlinkable`,
    /// `assert_uninstantiable`, `assert_exception` or `directive`.
    pub kind: &'static str,
    pub status: Status,
    /// A stable grouping key; empty on a plain pass.
    pub reason: String,
    /// Specifics: values, messages, names.
    pub detail: String,
    /// Post-2.0 features the checked module uses (text modules only).
    pub features: Vec<&'static str>,
}

pub struct ScriptOutcome { pub checks: Vec<Check>, pub fatal: Option<String> }

#[derive(Clone)]
enum Inst { Ready(usize), Broken(Status, String) }

/// A module definition. `fault` classifies an engine compile error: binary format, validation or limit.
#[derive(Clone)]
struct Def { module: Result<Arc<CompiledModule>, (Status, String, String)>, fault: Option<CompileFault>, features: Vec<&'static str> }

/// `Link` is an import that is missing or does not match; `Resource` is any other store failure
/// (an engine limit or allocation), which is not a link error in the spec's sense.
enum InstError { Link(String), Resource(String), Trap(WasmError), Upstream(Status, String) }

enum ActErr { Status(Status, String, String), Wasm(WasmError) }

struct ModuleSrc { name: Option<String>, definition: bool, text: bool, result: Result<Encoded, WatError> }

const HOST: &[(&str, &[ValType])] = &[
    ("print", &[]), ("print_i32", &[ValType::I32]), ("print_i64", &[ValType::I64]), ("print_f32", &[ValType::F32]),
    ("print_f64", &[ValType::F64]), ("print_i32_f32", &[ValType::I32, ValType::F32]),
    ("print_f64_f64", &[ValType::F64, ValType::F64]),
];

struct Runner {
    store: WasmStore,
    spectest: HashMap<String, ExternVal>,
    registered: HashMap<String, Inst>,
    instances: HashMap<String, Inst>,
    definitions: HashMap<String, Def>,
    last_def: Option<Def>,
    current: Option<Inst>,
    checks: Vec<Check>,
}

/// Replaces numbers and `$names` so that failure reasons group well.
pub fn normalize(reason: &str) -> String {
    let mut out = String::new();
    let mut chars = reason.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            while chars.peek().is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_') { chars.next(); }
            out.push('N');
        } else if c == '$' {
            while chars.peek().is_some_and(|c| !c.is_whitespace() && *c != ')') { chars.next(); }
            out.push_str("$id");
        } else {
            out.push(c);
        }
    }
    out.chars().take(100).collect()
}

fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>().map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "non-string panic".into())
}

/// The spec message families each engine trap satisfies.
pub fn trap_matches(kind: &TrapKind, message: &str) -> bool {
    use TrapKind::*;
    let accepted: &[&str] = match kind {
        Unreachable => &["unreachable"],
        IntDivideByZero => &["integer divide by zero"],
        IntOverflow => &["integer overflow"],
        InvalidConversionToInt => &["invalid conversion to integer"],
        MemoryOutOfBounds => &["out of bounds memory access"],
        TableOutOfBounds => &["out of bounds table access"],
        UndefinedElement => &["undefined element"],
        NullFunction => &["null function reference"],
        NullReference => &["null reference"],
        NullArray => &["null array reference"],
        NullStruct => &["null structure reference"],
        NullI31 => &["null i31 reference"],
        ArrayOutOfBounds => &["out of bounds array access"],
        CastFailure => &["cast failure"],
        UninitializedElement => &["uninitialized element"],
        IndirectCallTypeMismatch => &["indirect call type mismatch"],
        CallStackExhausted => &["call stack exhausted"],
        UncaughtException | BudgetExceeded | HostException => &[],
    };
    accepted.iter().any(|a| message.starts_with(a))
}

/// assert_exhaustion is only the call stack running out, never another trap with a matching message.
fn expected_trap(kind: &str, t: &TrapKind, message: &str) -> bool {
    if kind == "assert_exhaustion" { *t == TrapKind::CallStackExhausted } else { trap_matches(t, message) }
}

fn concat_strings(items: &[Sexpr]) -> Result<Vec<u8>, WatError> {
    let mut out = vec![];
    for s in items {
        match s.string() {
            Some(b) => out.extend_from_slice(b),
            None => return Err(WatError::Malformed(format!("unexpected token {}", s.describe()))),
        }
    }
    Ok(out)
}

fn quote_module(text: &[u8]) -> Result<Encoded, WatError> {
    let sexprs = lexer::read(text)?;
    if let [m] = sexprs.as_slice() {
        if m.is("module") {
            let list = m.list().unwrap();
            let i = if list.get(1).and_then(Sexpr::id).is_some() { 2 } else { 1 };
            if list.get(i).and_then(Sexpr::word) == Some("binary") {
                return Ok(Encoded { bytes: concat_strings(&list[i + 1..])?, features: vec![] });
            }
            return wat::encode_module(&list[i..]);
        }
    }
    wat::encode_module(&sexprs)
}

fn module_source(items: &[Sexpr]) -> ModuleSrc {
    let mut i = 1;
    let definition = items.get(i).and_then(Sexpr::word) == Some("definition");
    if definition { i += 1; }
    let name = items.get(i).and_then(Sexpr::id).map(str::to_string);
    if name.is_some() { i += 1; }
    let (text, result) = match items.get(i).and_then(Sexpr::word) {
        Some("binary") => (false, concat_strings(&items[i + 1..]).map(|bytes| Encoded { bytes, features: vec![] })),
        Some("quote") => (true, concat_strings(&items[i + 1..]).and_then(|t| quote_module(&t))),
        _ => (true, wat::encode_module(&items[i..])),
    };
    ModuleSrc { name, definition, text, result }
}

fn kind_of(head: &str, d: &Sexpr) -> &'static str {
    match head {
        "module" => "module",
        "invoke" | "get" => "action",
        "assert_return" => "assert_return",
        "assert_trap" => "assert_trap",
        "assert_exhaustion" => "assert_exhaustion",
        "assert_invalid" => "assert_invalid",
        "assert_malformed" => {
            let src = d.list().and_then(|l| l.get(1)).and_then(Sexpr::list);
            let binary = src.and_then(|l| l.iter().skip(1).find_map(Sexpr::word)) == Some("binary");
            if binary { "assert_malformed" } else { "assert_malformed_text" }
        }
        "assert_unlinkable" => "assert_unlinkable",
        "assert_uninstantiable" => "assert_uninstantiable",
        "assert_exception" => "assert_exception",
        _ => "directive",
    }
}

impl Runner {
    fn new_with_jit(jit: Option<Arc<dyn crate::jit::WasmJitBackend>>) -> Self {
        let mut store = WasmStore::new(WasmLimits::default());
        store.set_jit_backend(jit);
        let mut spectest = HashMap::new();
        for (id, (name, params)) in HOST.iter().enumerate() {
            let f = store.add_host_func(FuncType { params: params.to_vec(), results: vec![] }, id as u64);
            spectest.insert(name.to_string(), ExternVal::Func(f));
        }
        let globals = [("global_i32", Val::I32(666)), ("global_i64", Val::I64(666)),
            ("global_f32", Val::F32(666.6)), ("global_f64", Val::F64(666.6))];
        for (name, value) in globals {
            let g = store.new_global(GlobalType { value: value.ty(), mutable: false }, value).expect("spectest global");
            spectest.insert(name.to_string(), ExternVal::Global(g));
        }
        for (name, addr) in [("table", ValType::I32), ("table64", ValType::I64)] {
            let limits = crate::AddressLimits { addr, min: 10, max: Some(20) };
            let table = TableType { element: ValType::FuncRef, limits };
            let t = store.new_table(table, Val::FuncRef(None)).expect("spectest table");
            spectest.insert(name.into(), ExternVal::Table(t));
        }
        let m = store.new_memory(Limits { min: 1, max: Some(2) }).expect("spectest memory");
        spectest.insert("memory".into(), ExternVal::Memory(m));
        Self { store, spectest, registered: HashMap::new(), instances: HashMap::new(), definitions: HashMap::new(),
            last_def: None, current: None, checks: vec![] }
    }

    fn record(&mut self, line: u32, kind: &'static str, status: Status, reason: impl Into<String>, detail: impl Into<String>,
        features: &[&'static str]) {
        self.checks.push(Check { line, kind, status, reason: reason.into(), detail: detail.into(), features: features.to_vec() });
    }

    fn call(&mut self, func: FuncAddr, args: &[Val]) -> Result<Vec<Val>, WasmError> {
        let mut inv = Invocation::new(&self.store, func, args)?;
        let mut fuel = FUEL;
        loop {
            match inv.run(&mut self.store, &mut fuel, |_| true)? {
                Step::Done(values) => return Ok(values),
                Step::Host { id, .. } if (id as usize) < HOST.len() => inv.resume(&[])?,
                Step::Host { .. } => return Err(WasmError::Trap(TrapKind::HostException)),
            }
        }
    }

    fn define(&self, result: Result<Encoded, WatError>) -> Def {
        match result {
            Err(WatError::Unsupported(m)) => Def {
                module: Err((Status::Unsupported, format!("runner unsupported: {}", normalize(&m)), m)), fault: None, features: vec![],
            },
            Err(WatError::Malformed(m)) => Def {
                module: Err((Status::Fail, "runner: text module rejected".into(), m)), fault: None, features: vec![],
            },
            Ok(enc) => {
                let compiled = catch_unwind(|| compile(&enc.bytes, WasmLimits::default()));
                let (module, fault) = match compiled {
                    Ok(Ok(m)) => (Ok(Arc::new(m)), None),
                    Ok(Err(e)) => (Err((Status::Fail, format!("compile error: {e}"), String::new())), compile_fault(&e)),
                    Err(p) => (Err((Status::Fail, "engine panic in compile".into(), panic_message(p.as_ref()))), None),
                };
                Def { module, fault, features: enc.features }
            }
        }
    }

    fn registered_module(&self, module: &str) -> Result<Option<&crate::WasmInstance>, InstError> {
        match self.registered.get(module) {
            None => Ok(None),
            Some(Inst::Ready(id)) => Ok(self.store.instances.get(*id)),
            Some(Inst::Broken(status, reason)) => Err(InstError::Upstream(*status, format!("import from unavailable module: {reason}"))),
        }
    }

    fn instantiate(&mut self, module: Arc<CompiledModule>) -> Result<usize, InstError> {
        let mut imports = vec![];
        let mut tags = vec![];
        for imp in module.imports() {
            if matches!(imp.ty, crate::ExternType::Tag) {
                let tag = self.registered_module(&imp.module)?.and_then(|i| i.export_tag(&imp.name));
                tags.push(tag.ok_or_else(|| InstError::Link(format!("unknown import {}.{}", imp.module, imp.name)))?);
                continue;
            }
            let ext = if imp.module == "spectest" { self.spectest.get(&imp.name).copied() }
                else { self.registered_module(&imp.module)?.and_then(|i| i.export(&imp.name)) };
            imports.push(ext.ok_or_else(|| InstError::Link(format!("unknown import {}.{}", imp.module, imp.name)))?);
        }
        let id = self.store.link_with_tags(module, &imports, tags).map_err(|e| match e {
            WasmError::LinkError("import count" | "incompatible import") => InstError::Link(e.to_string()),
            e => InstError::Resource(e.to_string()),
        })?;
        self.store.initialize(id).map_err(InstError::Trap)?;
        if let Some(start) = self.store.instances[id].start() {
            self.call(start, &[]).map_err(InstError::Trap)?;
        }
        Ok(id)
    }

    fn instance_of(&mut self, def: &Def) -> Inst {
        match &def.module {
            Err((status, reason, _)) => Inst::Broken(*status, reason.clone()),
            Ok(m) => match self.instantiate(m.clone()) {
                Ok(id) => Inst::Ready(id),
                Err(InstError::Link(e)) => Inst::Broken(Status::Fail, format!("link error: {}", normalize(&e))),
                Err(InstError::Resource(e)) => Inst::Broken(Status::Fail, format!("store error: {}", normalize(&e))),
                Err(InstError::Trap(e)) => Inst::Broken(Status::Fail, format!("instantiation error: {e}")),
                Err(InstError::Upstream(status, reason)) => Inst::Broken(status, reason),
            },
        }
    }

    fn record_inst(&mut self, line: u32, inst: &Inst, detail: String, features: &[&'static str]) {
        match inst {
            Inst::Ready(_) => self.record(line, "module", Status::Pass, "", "", features),
            Inst::Broken(status, reason) => self.record(line, "module", *status, reason.clone(), detail, features),
        }
    }

    fn module(&mut self, items: &[Sexpr], line: u32) {
        if items.get(1).and_then(Sexpr::word) == Some("instance") { return self.module_instance(items, line); }
        let src = module_source(items);
        let def = self.define(src.result);
        let detail = def.module.as_ref().err().map(|e| e.2.clone()).unwrap_or_default();
        if src.definition {
            match &def.module {
                Ok(_) => self.record(line, "module", Status::Pass, "", "", &def.features),
                Err((status, reason, detail)) => {
                    let (s, r, d) = (*status, reason.clone(), detail.clone());
                    self.record(line, "module", s, r, d, &def.features);
                }
            }
            if let Some(name) = src.name { self.definitions.insert(name, def.clone()); }
            self.last_def = Some(def);
            return;
        }
        let inst = self.instance_of(&def);
        self.record_inst(line, &inst, detail, &def.features);
        if let Some(name) = src.name { self.instances.insert(name, inst.clone()); }
        self.current = Some(inst);
    }

    fn module_instance(&mut self, items: &[Sexpr], line: u32) {
        let mut i = 2;
        let instance_name = items.get(i).and_then(Sexpr::id).map(str::to_string);
        if instance_name.is_some() { i += 1; }
        let def = match items.get(i).and_then(Sexpr::id) {
            Some(name) => self.definitions.get(name).cloned(),
            None => self.last_def.clone(),
        };
        let inst = match &def {
            Some(def) => self.instance_of(def),
            None => Inst::Broken(Status::Fail, "unknown module definition".into()),
        };
        let features = def.map(|d| d.features).unwrap_or_default();
        self.record_inst(line, &inst, String::new(), &features);
        if let Some(name) = instance_name { self.instances.insert(name, inst.clone()); }
        self.current = Some(inst);
    }

    /// A successful registration records no check; a missing target fails, and a broken one
    /// records its module's status (an unsupported module stays unsupported, never a pass).
    fn register(&mut self, items: &[Sexpr], line: u32) {
        let Some(name) = items.get(1).and_then(Sexpr::string).map(|s| String::from_utf8_lossy(s).into_owned()) else {
            return self.record(line, "directive", Status::Fail, "runner: malformed register", "", &[]);
        };
        let target = items.get(2).and_then(Sexpr::id);
        let inst = match target {
            Some(id) => self.instances.get(id).cloned(),
            None => self.current.clone(),
        };
        let inst = inst.unwrap_or_else(|| {
            let missing = target.map_or("no current module".to_string(), |id| format!("unknown instance ${id}"));
            Inst::Broken(Status::Fail, format!("register target missing: {missing}"))
        });
        if let Inst::Broken(status, reason) = &inst {
            let (status, reason) = (*status, format!("register: {reason}"));
            self.record(line, "directive", status, reason, name.clone(), &[]);
        }
        self.registered.insert(name, inst);
    }

    fn action(&mut self, s: &Sexpr) -> Result<(Vec<Val>, ExternVal), ActErr> {
        let fail = |reason: &str, detail: String| ActErr::Status(Status::Fail, reason.to_string(), detail);
        let Some(list) = s.list() else { return Err(fail("runner: malformed action", s.describe())) };
        let head = s.head().unwrap_or("");
        let mut i = 1;
        let inst = match list.get(1).and_then(Sexpr::id) {
            Some(id) => { i = 2; self.instances.get(id).cloned() }
            None => self.current.clone(),
        };
        let id = match inst {
            None => return Err(fail("no module instance", String::new())),
            Some(Inst::Broken(status, reason)) => {
                return Err(ActErr::Status(status, format!("module unavailable: {reason}"), String::new()));
            }
            Some(Inst::Ready(id)) => id,
        };
        let Some(name) = list.get(i).and_then(Sexpr::string).map(|s| String::from_utf8_lossy(s).into_owned()) else {
            return Err(fail("runner: malformed action", s.describe()));
        };
        let export = self.store.instances[id].export(&name);
        match head {
            "invoke" => {
                let Some(ExternVal::Func(f)) = export else { return Err(fail("missing function export", name)) };
                let mut args = vec![];
                for a in &list[i + 1..] {
                    match values::typed_arg(a, &mut self.store, f, args.len()) {
                        Ok(v) => args.push(v),
                        Err(e) if e.starts_with("unsupported") => {
                            return Err(ActErr::Status(Status::Unsupported, "unsupported argument form".into(), e));
                        }
                        Err(e) => return Err(fail("runner: bad argument literal", e)),
                    }
                }
                self.call(f, &args).map(|v| (v, ExternVal::Func(f))).map_err(ActErr::Wasm)
            }
            "get" => match export {
                Some(ExternVal::Global(g)) => Ok((vec![self.store.globals[g].value], ExternVal::Global(g))),
                _ => Err(fail("missing global export", name)),
            },
            other => Err(fail("runner: unknown action", other.to_string())),
        }
    }

    fn record_act_err(&mut self, line: u32, kind: &'static str, err: ActErr) {
        match err {
            ActErr::Status(status, reason, detail) => self.record(line, kind, status, reason, detail, &[]),
            ActErr::Wasm(WasmError::Trap(t)) => self.record(line, kind, Status::Fail, format!("unexpected trap: {t:?}"), "", &[]),
            ActErr::Wasm(e) => self.record(line, kind, Status::Fail, format!("invocation error: {e}"), "", &[]),
        }
    }

    fn assert_return(&mut self, items: &[Sexpr], line: u32) {
        let expects: Result<Vec<Expect>, String> = items[2..].iter().map(values::parse_expect).collect();
        let expects = match expects {
            Ok(e) => e,
            Err(e) => {
                let status = if e.starts_with("unsupported") { Status::Unsupported } else { Status::Fail };
                let reason = if status == Status::Unsupported { "unsupported result form" } else { "runner: bad result literal" };
                return self.record(line, "assert_return", status, reason, e, &[]);
            }
        };
        match self.action(&items[1]) {
            Ok((vals, export)) => {
                let types = match export {
                    ExternVal::Func(f) => self.store.wasm_body(f).map(|(owner, index, _)| {
                        self.store.instances[owner].module.defined_signature(index).results.as_slice()
                    }).unwrap_or_default(),
                    ExternVal::Global(g) => std::slice::from_ref(&self.store.globals[g].value_type),
                    _ => unreachable!(),
                };
                if vals.len() == expects.len() && expects.iter().zip(&vals).enumerate()
                    .all(|(i, (e, v))| values::matches_typed(e, v, types.get(i).copied(), Some(&self.store))) {
                    self.record(line, "assert_return", Status::Pass, "", "", &[]);
                } else {
                    let got: Vec<String> = vals.iter().map(values::show_val).collect();
                    let want: Vec<String> = expects.iter().map(values::show_expect).collect();
                    let detail = format!("got [{}] expected [{}]", got.join(" "), want.join(" "));
                    self.record(line, "assert_return", Status::Fail, "wrong result", detail, &[]);
                }
            }
            Err(e) => self.record_act_err(line, "assert_return", e),
        }
    }

    fn assert_trap_action(&mut self, items: &[Sexpr], line: u32, kind: &'static str) {
        let message = items.last().and_then(Sexpr::string).map(|s| String::from_utf8_lossy(s).into_owned()).unwrap_or_default();
        match self.action(&items[1]) {
            Ok((vals, _)) => {
                let got: Vec<String> = vals.iter().map(values::show_val).collect();
                self.record(line, kind, Status::Fail, "returned instead of trapping", format!("got [{}], expected trap {message:?}", got.join(" ")), &[]);
            }
            Err(ActErr::Wasm(WasmError::Trap(t))) if expected_trap(kind, &t, &message) => {
                self.record(line, kind, Status::Pass, "", "", &[]);
            }
            Err(ActErr::Wasm(WasmError::Trap(t))) => {
                self.record(line, kind, Status::Fail, format!("wrong trap: {t:?} for {}", normalize(&message)), "", &[]);
            }
            Err(e) => self.record_act_err(line, kind, e),
        }
    }

    /// assert_invalid, assert_malformed, assert_unlinkable, assert_uninstantiable and assert_trap (module).
    fn assert_module(&mut self, head: &str, items: &[Sexpr], line: u32, kind: &'static str) {
        let message = items.last().and_then(Sexpr::string).map(|s| String::from_utf8_lossy(s).into_owned()).unwrap_or_default();
        let src = module_source(items[1].list().unwrap_or(&[]));
        let text = src.text;
        let encoded = match src.result {
            Ok(enc) => enc,
            Err(WatError::Unsupported(m)) => {
                return self.record(line, kind, Status::Unsupported, format!("runner unsupported: {}", normalize(&m)), m, &[]);
            }
            Err(WatError::Malformed(m)) if head == "assert_malformed" => {
                return self.record(line, kind, Status::Pass, "", m, &[]);
            }
            Err(WatError::Malformed(m)) => return self.record(line, kind, Status::Fail, "runner: text module rejected", m, &[]),
        };
        let features = encoded.features.clone();
        if head == "assert_malformed" && text {
            return self.record(line, kind, Status::Fail, "runner: text parser accepted malformed text", message, &features);
        }
        let def = self.define(Ok(encoded));
        // assert_malformed needs a binary-format error, assert_invalid a validation error of a
        // well-formed module; the other class, or an engine limit, is a failure.
        let want = if head == "assert_malformed" { CompileFault::Malformed } else { CompileFault::Invalid };
        let module = match (head, def.module, def.fault) {
            ("assert_invalid" | "assert_malformed", Err((_, reason, _)), Some(fault)) if fault == want => {
                return self.record(line, kind, Status::Pass, "", reason, &features);
            }
            ("assert_invalid" | "assert_malformed", Err((_, reason, _)), Some(fault)) => {
                let why = format!("{fault:?} compile error for {}", normalize(&message));
                return self.record(line, kind, Status::Fail, why, reason, &features);
            }
            ("assert_invalid" | "assert_malformed", Ok(_), _) => {
                return self.record(line, kind, Status::Fail, format!("accepted: {}", normalize(&message)), "", &features);
            }
            (_, Err((status, reason, detail)), _) => return self.record(line, kind, status, reason, detail, &features),
            (_, Ok(m), _) => m,
        };
        match (head, self.instantiate(module)) {
            (_, Err(InstError::Upstream(status, reason))) => self.record(line, kind, status, reason, "", &features),
            ("assert_unlinkable", Err(InstError::Link(e))) => self.record(line, kind, Status::Pass, "", e, &features),
            ("assert_unlinkable", Err(InstError::Resource(e))) => {
                self.record(line, kind, Status::Fail, format!("store error instead of link error: {}", normalize(&e)), message, &features);
            }
            ("assert_unlinkable", Err(InstError::Trap(e))) => {
                self.record(line, kind, Status::Fail, format!("trapped instead of link error: {e}"), message, &features);
            }
            ("assert_unlinkable", Ok(_)) => {
                self.record(line, kind, Status::Fail, format!("linked: {}", normalize(&message)), "", &features);
            }
            (_, Err(InstError::Trap(WasmError::Trap(t)))) if trap_matches(&t, &message) => {
                self.record(line, kind, Status::Pass, "", "", &features);
            }
            (_, Err(InstError::Trap(e))) => {
                self.record(line, kind, Status::Fail, format!("wrong instantiation error: {e} for {}", normalize(&message)), "", &features);
            }
            (_, Err(InstError::Link(e) | InstError::Resource(e))) => {
                self.record(line, kind, Status::Fail, format!("link error instead of trap: {}", normalize(&e)), message, &features);
            }
            (_, Ok(_)) => self.record(line, kind, Status::Fail, "instantiated instead of trapping", message, &features),
        }
    }

    fn directive(&mut self, d: &Sexpr) {
        let line = d.line();
        let Some(items) = d.list() else {
            return self.record(line, "directive", Status::Fail, "runner: unexpected token", d.describe(), &[]);
        };
        let head = d.head().unwrap_or("");
        let kind = kind_of(head, d);
        match head {
            "module" => self.module(items, line),
            "register" => self.register(items, line),
            "invoke" | "get" => match self.action(d) {
                Ok(_) => self.record(line, kind, Status::Pass, "", "", &[]),
                Err(e) => self.record_act_err(line, kind, e),
            },
            "assert_return" => self.assert_return(items, line),
            "assert_trap" if items.get(1).is_some_and(|s| s.is("module")) => self.assert_module(head, items, line, kind),
            "assert_trap" | "assert_exhaustion" => self.assert_trap_action(items, line, kind),
            "assert_invalid" | "assert_malformed" | "assert_unlinkable" | "assert_uninstantiable" => {
                self.assert_module(head, items, line, kind);
            }
            "assert_exception" => match self.action(&items[1]) {
                Err(ActErr::Wasm(WasmError::Trap(TrapKind::UncaughtException))) =>
                    self.record(line, kind, Status::Pass, "", "", &[]),
                Err(e) => self.record_act_err(line, kind, e),
                Ok(_) => self.record(line, kind, Status::Fail, "returned instead of throwing", "", &[]),
            },
            other => self.record(line, kind, Status::Unsupported, format!("unsupported directive {other}"), "", &[]),
        }
    }
}

/// Module fields: a script made of these is one inline module.
const FIELDS: &[&str] = &["type", "rec", "import", "func", "table", "memory", "global", "tag", "export", "start", "elem", "data"];

/// Runs a whole `.wast` script and returns one check per directive.
pub fn run_script(src: &[u8]) -> ScriptOutcome {
    run_script_with_jit(src, None)
}

pub fn run_script_with_jit(src: &[u8], jit: Option<Arc<dyn crate::jit::WasmJitBackend>>) -> ScriptOutcome {
    let sexprs = match lexer::read(src) {
        Ok(s) => s,
        Err(e) => return ScriptOutcome { checks: vec![], fatal: Some(format!("script does not lex: {e}")) },
    };
    let mut runner = Runner::new_with_jit(jit);
    if sexprs.first().and_then(Sexpr::head).is_some_and(|h| FIELDS.contains(&h)) {
        let line = sexprs[0].line();
        let result = catch_unwind(AssertUnwindSafe(|| {
            let def = runner.define(wat::encode_module(&sexprs));
            let detail = def.module.as_ref().err().map(|e| e.2.clone()).unwrap_or_default();
            let inst = runner.instance_of(&def);
            runner.record_inst(line, &inst, detail, &def.features);
        }));
        if let Err(p) = result { runner.record(line, "module", Status::Fail, "panic", panic_message(p.as_ref()), &[]); }
        return ScriptOutcome { checks: runner.checks, fatal: None };
    }
    for d in &sexprs {
        let before = runner.checks.len();
        if let Err(p) = catch_unwind(AssertUnwindSafe(|| runner.directive(d))) {
            if runner.checks.len() == before {
                let kind = kind_of(d.head().unwrap_or(""), d);
                runner.record(d.line(), kind, Status::Fail, "panic", panic_message(p.as_ref()), &[]);
            }
        }
    }
    ScriptOutcome { checks: runner.checks, fatal: None }
}
