use super::*;
use crate::{jit::Unit, program::Program, serve::Session, tcx::Tcx};
use std::sync::Arc;

fn fixture(src: &str) -> Session {
    load(src, false)
}

fn load(src: &str, with_library: bool) -> Session {
    let (session, dir) = load_kept(&[("lib.rs", src)], with_library);
    std::fs::remove_dir_all(dir).unwrap();
    session
}

/// The first file is the crate root. The caller removes the folder.
fn load_kept(files: &[(&str, &str)], with_library: bool) -> (Session, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("relax-code-view-{}-{}", std::process::id(), crate::clock::wall_ns()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, src) in files { std::fs::write(dir.join(name), src).unwrap(); }
    let dir = std::fs::canonicalize(dir).unwrap();
    let path = dir.join(files[0].0);
    let mut options = crate::Session::default();
    options.options.source_eager = true;
    let sess = Arc::new(options);
    let mut p = Program::new(&sess);
    let mut cfg = crate::cfg::CfgSet::host(&sess, &[]);
    if with_library {
        p.load_crate("demo", path.to_str().unwrap(), 2021, cfg.clone(), vec![]).unwrap();
    }
    cfg.set.push("test".into());
    let root = p.load_crate("demo", path.to_str().unwrap(), 2021, cfg, vec![]).unwrap();
    p.resolve_imports();
    p.own_crates = vec![true; p.crates.len()];
    let mut tcx = Tcx::new();
    tcx.collect(&p);
    let mut session = Session::new(Unit::new(p, tcx, root), root, vec![]);
    if with_library { session.own_crates = vec![0, root]; }
    (session, dir)
}

#[test]
fn code_view_test_and_library_identity() {
    isolated_test!(code_view_test_and_library_identity);
    let mut s = load("#![no_std]\npub fn f() {}\n#[test] fn covers() { f() }\n", true);
    let tree = ask(&mut s, "tree", "", "");
    assert_eq!(tree.matches("crate demo").count(), 1, "{tree}");
    assert!(tree.contains("fn covers()"), "{tree}");
    assert_eq!(ask(&mut s, "tests", "f", ""), "test demo::covers\n");
    let item = ask(&mut s, "item", "demo::f", "");
    let key = item.split_once("key=").unwrap().1.lines().next().unwrap();
    assert_eq!(ask(&mut s, "tests", key, ""), "test demo::covers\n");
    assert!(ask(&mut s, "slice", "f", "").contains("caller demo::covers"));
}

fn ask(s: &mut Session, op: &str, target: &str, extra: &str) -> String {
    let params = format!("{{\"json\":false,\"target\":{}{extra}}}", quote(target));
    let params = crate::json::parse(params.as_bytes()).unwrap();
    let result = s.code_query(&format!("code.{op}"), &params).unwrap();
    crate::json::parse(result.as_bytes()).unwrap().str().into()
}

#[test]
fn code_view_round_trip() {
    isolated_test!(code_view_round_trip);
    let mut s = fixture("#![no_std]\npub fn f() {}\npub fn g() { f() }\n");
    let rpc = |s: &mut Session| {
        let params = crate::json::parse(br#"{"target":"f"}"#).unwrap();
        let envelope = schema_params("demo", "code.callers", &params);
        let wire = crate::json::parse(envelope.as_bytes()).unwrap();
        let response = crate::serve::schema(s, wire.get("path").unwrap().str()).unwrap();
        let value = crate::json::parse(response.as_bytes()).unwrap();
        value.arr().iter().map(|r| r.get("path").unwrap().str().to_string()).collect::<Vec<_>>()
    };
    assert_eq!(rpc(&mut s), ["demo::f", "demo::g"]);
    let key = ask(&mut s, "item", "g", "").split_once("key=").unwrap().1.lines().next().unwrap().to_string();
    let a = ask(&mut s, "callers", "f", "");
    assert!(a.contains("demo::g"), "{a}");
    let file = s.unit.prog.crates[s.root as usize].root_path().to_owned();
    s.did_change(file.clone(), "#![no_std]\n//! @invariant(io): input checked\npub fn f() {}\npub fn g() {\n f() }\n".into());
    let sites = ask(&mut s, "uses", "f", "");
    assert!(sites.contains("lib.rs:5:"), "{sites}");
    let meta = s.code_query("code.invariants", &Json::Obj(Vec::new())).unwrap();
    let rows = crate::json::parse(meta.as_bytes()).unwrap();
    assert_eq!(rows.arr()[0].get("id").unwrap().str(), "io");
    assert_eq!(rows.arr()[0].get("governs").unwrap().str(), "demo");
    s.did_change(file, "#![no_std]\npub fn f() {}\npub fn g() { }\n".into());
    assert!(s.code_view.is_some(), "body edit discarded the resident index");
    assert_eq!(rpc(&mut s), ["demo::f"]);
    assert!(ask(&mut s, "invariants", "", "").is_empty());
    assert!(ask(&mut s, "item", &key, "").contains("fn g() { }"));
    let b = ask(&mut s, "callers", "f", "");
    assert!(!b.contains("demo::g"), "{b}");
}

const GRAPH: &str = r#"#![no_std]
#![forbid(unsafe_code)]
//! @invariant(root): inputs are bounded
pub mod graph {
    /// Accumulated state.
    #[repr(C)]
    pub struct Data { pub x: u32 }
    /// @invariant(value): preserve x
    pub fn value(d: &Data) -> u32 { leaf(d.x) }
    pub fn leaf(n: u32) -> u32 { n }
    pub fn start(d: &Data) -> u32 { detour(d); value(d) }
    fn detour(d: &Data) { value(d); }
    pub fn cycle() { next() }
    fn next() { cycle() }
}
pub mod other { pub fn leaf() {} }
#[test] fn covers() { graph::start(&graph::Data { x: 2 }); }
#[test] fn unrelated() { other::leaf(); }
"#;

#[test]
fn code_view_navigation_and_budget() {
    isolated_test!(code_view_navigation_and_budget);
    let mut s = fixture(GRAPH);
    let tree = ask(&mut s, "tree", "", ",\"depth\":1");
    assert!(tree.contains("crate demo") && tree.contains("no_std") && tree.contains("forbid(unsafe_code)"), "{tree}");
    assert!(tree.contains("pub mod graph {+7 items}"), "{tree}");
    let outline = ask(&mut s, "outline", "graph", "");
    assert!(outline.contains("Accumulated state.") && outline.contains("pub fn value(d: &Data) -> u32"), "{outline}");
    assert!(!outline.contains("leaf(d.x)"));
    for op in ["tree", "outline"] {
        for n in [2, 11, 24, 64, 128, 256, 512] {
            let text = ask(&mut s, op, "graph", &format!(",\"budget_tokens\":{n}"));
            assert!(text.len() <= n);
            let input = format!("{{\"target\":\"graph\",\"budget\":{n}}}");
            let json = s.code_query(op, &crate::json::parse(input.as_bytes()).unwrap()).unwrap();
            assert!(json.len() <= n && crate::json::parse(json.as_bytes()).is_ok(), "{n} {json}");
        }
        let folded = ask(&mut s, op, "graph", ",\"budget\":42");
        assert!(folded.contains("{+7 items}"), "{folded}");
    }
    let params = crate::json::parse(br#"{"target":"leaf"}"#).unwrap();
    let err = s.code_query("code.item", &params).unwrap_err();
    assert!(err.contains("other::leaf") && err.contains("graph::leaf"), "{err}");
    let small = crate::json::parse(br#"{"target":"leaf","budget":40}"#).unwrap();
    assert!(s.code_query("code.item", &small).unwrap_err().len() <= 40);
    assert!(ask(&mut s, "item", "Data", "").contains("#[repr(C)]"));
    assert!(ask(&mut s, "item", "Data::x", "").contains("pub x: u32"));
    let item = ask(&mut s, "item", "graph::leaf", "");
    assert!(item.contains("lib.rs:") && item.contains("pub fn leaf(n: u32) -> u32 { n }"), "{item}");
    let key = item.split_once("key=").unwrap().1.lines().next().unwrap();
    assert_eq!(ask(&mut s, "item", key, ""), item);
}

#[test]
fn code_view_slices_and_reachability() {
    isolated_test!(code_view_slices_and_reachability);
    let mut s = fixture(GRAPH);
    let slice = ask(&mut s, "slice", "value", "");
    for text in ["leaf(d.x)", "caller demo::graph::start", "callee demo::graph::leaf", "struct Data", "@invariant(root)", "@invariant(value)", "test demo::covers"] {
        assert!(slice.contains(text), "{text} missing in {slice}");
    }
    assert!(!slice.contains("{ n }") && !slice.contains("unrelated"), "{slice}");
    let input = crate::json::parse(br#"{"target":"value"}"#).unwrap();
    let json = s.code_query("code.slice", &input).unwrap();
    let rows = crate::json::parse(json.as_bytes()).unwrap();
    let callee = rows.arr().iter().find(|r| r.get("kind").is_some_and(|k| k.str() == "callee")).unwrap();
    let fetched = ask(&mut s, "item", callee.get("key").unwrap().str(), "");
    assert!(fetched.contains(callee.get("signature").unwrap().str()), "{fetched}");
    let invariants = ask(&mut s, "invariants", "graph", "");
    assert!(invariants.contains("preserve x") && !invariants.contains("bounded"), "{invariants}");
    let tests = ask(&mut s, "tests", "graph::leaf", "");
    assert_eq!(tests, "test demo::covers\n");
    let impact = ask(&mut s, "impact", "graph::leaf", "");
    assert!(impact.contains("transitive demo::graph::start") && impact.contains("crates demo"), "{impact}");
    assert!(ask(&mut s, "impact", "Data", "").contains("repr(C)"));
    let direct = ask(&mut s, "callees", "start", "");
    assert!(direct.contains("static demo::graph::value") && !direct.contains("::leaf"), "{direct}");
    let cycle = ask(&mut s, "callers", "cycle", ",\"depth\":1000");
    assert_eq!(cycle.lines().count(), 2, "{cycle}");
    let shortest = ask(&mut s, "path", "start", ",\"to\":\"graph::leaf\"");
    assert!(shortest.contains("::start -> demo::graph::value -> demo::graph::leaf") && !shortest.contains("detour"), "{shortest}");
    assert!(ask(&mut s, "path", "start", ",\"to\":\"graph::leaf\",\"max_depth\":1").contains("unreachable"));
    assert!(ask(&mut s, "path", "cycle", ",\"to\":\"value\"").contains("unreachable"));
    let types = ask(&mut s, "uses", "Data", ",\"kind\":\"type\"");
    assert!(types.contains("::value") && types.contains("::start"), "{types}");
    let calls = ask(&mut s, "uses", "value", ",\"kind\":\"call\"");
    assert!(calls.contains("::start") && calls.contains("::detour"), "{calls}");
}

#[test]
fn code_view_places_patterns_and_impls() {
    isolated_test!(code_view_places_patterns_and_impls);
    let mut s = fixture(r#"#![no_std]
pub struct State { pub x: u32 }
pub struct Other { pub x: u32 }
pub static mut COUNT: u32 = 0;
pub trait Get { fn get(&self) -> u32; }
impl Get for State { fn get(&self) -> u32 { self.x } }
impl State {
    pub fn read(&self) -> &u32 { &self.x }
    pub fn edit(&mut self) -> &mut u32 { &mut self.x }
    pub fn set(&mut self) { self.x = 2; }
}
pub fn different(o: &mut Other) { o.x = 8; }
pub fn load() -> u32 { unsafe { COUNT } }
pub fn store() { unsafe { COUNT = 5; } }
pub enum Mode {
    Idle,
    /// Includes a count.
    Busy(u32)
}
pub fn make() -> Mode { Mode::Busy(1) }
pub fn new_state() -> State { State { x: 2 } }
pub fn inspect(m: Mode) -> u32 { match m { Mode::Busy(n) => n, _ => 0 } }
pub fn generic<T: Get>(t: &T) -> u32 { t.get() }
pub fn indirect(f: fn()) { f() }
pub fn invoke() { let run = || load(); run(); }
pub fn direct(s: &State) -> u32 { s.get() }
"#);
    let writes = ask(&mut s, "writers", "State::x", "");
    assert!(writes.contains("::edit &mut") && writes.contains("::set store") && !writes.contains("::read") && !writes.contains("different"), "{writes}");
    let reads = ask(&mut s, "readers", "State::x", "");
    assert!(reads.contains("::read") && reads.contains("::get") && !reads.contains("::edit") && !reads.contains("::set"), "{reads}");
    assert_eq!(writes, ask(&mut s, "uses", "State::x", ",\"kind\":\"write\""));
    let stores = ask(&mut s, "writers", "COUNT", "");
    let loads = ask(&mut s, "readers", "COUNT", "");
    assert!(stores.contains("::store") && !stores.contains("::load"), "{stores}");
    assert!(loads.contains("::load") && !loads.contains("::store"), "{loads}");
    let ctors = ask(&mut s, "constructors", "Mode::Busy", "");
    assert!(ctors.contains("::make") && !ctors.contains("inspect"), "{ctors}");
    assert!(ask(&mut s, "item", "Mode::Idle", "").ends_with("\nIdle\n"));
    assert!(ask(&mut s, "item", "Mode::Busy", "").ends_with("\nBusy(u32)\n"));
    assert!(ask(&mut s, "constructors", "State", "").contains("::new_state"));
    let patterns = ask(&mut s, "matchers", "Mode", "");
    assert!(patterns.contains("::inspect _") && !patterns.contains("::make"), "{patterns}");
    assert!(ask(&mut s, "matchers", "Mode::Busy", "").contains("::inspect"));
    assert!(ask(&mut s, "matchers", "Mode::Idle", "").contains("::inspect _"));
    assert!(ask(&mut s, "impls", "Get", "").contains("impl Get for State"));
    assert!(ask(&mut s, "impls", "State", "").contains("impl State"));
    assert!(ask(&mut s, "impls", "Get::get", "").contains("State::get"));
    let dispatch = ask(&mut s, "callees", "generic", "");
    assert!(dispatch.contains("trait-method") && dispatch.contains("Get::get"), "{dispatch}");
    let direct = ask(&mut s, "callees", "direct", "");
    assert!(direct.contains("trait-method") && direct.contains("State::get"), "{direct}");
    assert!(ask(&mut s, "uses", "Get", ",\"kind\":\"type\"").contains("generic"));
    assert!(ask(&mut s, "callees", "indirect", "").contains("fn-ptr"));
    let closure = ask(&mut s, "callees", "invoke", "");
    assert!(closure.contains("closure") && closure.contains("load"), "{closure}");
    assert!(ask(&mut s, "path", "indirect", ",\"to\":\"different\"").contains("unknown"));
}

#[test]
fn code_view_audits_and_splash() {
    isolated_test!(code_view_audits_and_splash);
    let mut s = fixture(r#"#![no_std]
pub struct HostMutex;
pub struct MutexGuard;
impl HostMutex { pub fn lock(&self) -> MutexGuard { MutexGuard } }
pub struct Vec;
impl Vec { pub fn new() -> Vec { Vec } }
pub unsafe fn raw() {}
pub fn inside() { Vec::new(); }
pub fn outside() {}
pub fn critical(a: &HostMutex, b: &HostMutex) {
    {
        let _ga = a.lock();
        inside();
        let _gb = b.lock();
        // SAFETY: the guard protects this access
        unsafe { raw() }
    }
    outside();
}
pub fn entry(a: &HostMutex, b: &HostMutex) { critical(a, b); }
pub fn forever() { loop {} }
pub struct Path;
impl Path { pub fn join(&self) {} }
pub struct JoinHandle;
impl JoinHandle { pub fn join(self) {} }
pub fn joins(path: &Path, worker: JoinHandle) { path.join(); worker.join(); }
#[derive(Script)]
pub struct Panel { #[deref] pub base: u32, #[live] pub padding: u32 }
macro_rules! script_mod { ($($t:tt)*) => {} }
script_mod! { mod.widgets.Panel = Panel {
    color: uniform(theme.ink) hover: instance(0.0)
    text: "theme.not_a_token" /* unused: uniform(theme.unused) */
} }
"#);
    let locks = ask(&mut s, "locks", "critical", "");
    assert!(locks.contains("held") && locks.contains("inside") && locks.contains("lock-order") && !locks.contains("outside"), "{locks}");
    let safety = ask(&mut s, "unsafe-surface", "entry", "");
    assert!(safety.contains("SAFETY: the guard protects") && safety.contains("::entry -> demo::critical") && safety.contains("unsafe fn"), "{safety}");
    let hot = ask(&mut s, "hot-check", "entry", "");
    assert!(hot.contains("alloc") && hot.contains("lock") && hot.contains("::inside"), "{hot}");
    assert!(ask(&mut s, "hot-check", "forever", "").contains("unbounded"));
    let joins = ask(&mut s, "hot-check", "joins", "");
    assert!(joins.contains("JoinHandle::join") && !joins.contains("Path::join"), "{joins}");
    let splash = ask(&mut s, "splash", "Panel", "");
    assert!(!splash.contains("unused") && !splash.contains("not_a_token"), "{splash}");
    for part in ["derive(Script)", "deref", "padding", "theme.ink", "uniform color", "instance hover"] {
        assert!(splash.contains(part), "{part} missing in {splash}");
    }
}

fn request(s: &mut Session, op: &str, params: &str) -> String {
    let params = crate::json::parse(params.as_bytes()).unwrap();
    let result = s.code_query(&format!("code.{op}"), &params).unwrap();
    crate::json::parse(result.as_bytes()).unwrap().str().into()
}

#[test]
fn code_view_slice_budget_keeps_the_graph() {
    isolated_test!(code_view_slice_budget_keeps_the_graph);
    let body = "    let n = n + 1;\n".repeat(120);
    let mut s = fixture(&format!("#![no_std]\n//! @invariant(root): inputs are bounded\n\
        pub fn leaf(n: u32) -> u32 {{ n }}\n/// @invariant(big): stays monotonic\n\
        pub fn big(n: u32) -> u32 {{\n{body}    leaf(n)\n}}\npub fn start() -> u32 {{ big(1) }}\n#[test] fn covers() {{ start(); }}\n"));
    for budget in [900, 1500, 2500] {
        let slice = ask(&mut s, "slice", "big", &format!(",\"budget\":{budget}"));
        assert!(slice.len() <= budget, "{budget}: {}", slice.len());
        for part in ["pub fn big", "[truncated ", "@invariant(root)", "@invariant(big)", "caller demo::start",
            "callee demo::leaf", "test demo::covers"] {
            assert!(slice.contains(part), "{budget}: {part} missing in {slice}");
        }
        let params = crate::json::parse(format!("{{\"target\":\"big\",\"budget\":{budget}}}").as_bytes()).unwrap();
        let json = s.code_query("code.slice", &params).unwrap();
        assert!(json.len() <= budget && json.contains("truncated") && json.contains("demo::covers"), "{json}");
        crate::json::parse(json.as_bytes()).unwrap();
    }
    assert!(!ask(&mut s, "slice", "big", "").contains("truncated"));
}

#[test]
fn code_view_files() {
    isolated_test!(code_view_files);
    let source = format!("#![no_std]\n//! @invariant(root): bounded\n{}pub fn f() {{}}\n/// Doubles.\npub fn g(n: u32) -> u32 {{\n    n * 2\n}}\n", "// filler\n".repeat(20));
    let mut s = fixture(&source);
    let whole = ask(&mut s, "file", "lib.rs", ",\"raw\":true");
    assert!(whole.contains("lib.rs lines 1-27 of 27\n") && whole.ends_with("pub fn g(n: u32) -> u32 {\n    n * 2\n}\n"), "{whole}");
    let part = ask(&mut s, "file", "lib.rs", ",\"lines\":\"10:20\"");
    assert_eq!(part.lines().count(), 12, "{part}");
    assert!(part.contains("lines 10-20 of 27\n10| // filler\n"), "{part}");
    let symbol = ask(&mut s, "file", "g", ",\"outline\":true");
    assert!(symbol.contains("pub fn f()") && symbol.contains("@invariant(root)") && symbol.contains("25| pub fn g"), "{symbol}");
    let params = crate::json::parse(br#"{"target":"g"}"#).unwrap();
    let rows = crate::json::parse(s.code_query("code.file", &params).unwrap().as_bytes()).unwrap();
    assert_eq!((rows.arr()[0].get("focus").unwrap().num(), rows.arr()[0].get("focus_end").unwrap().num()), (25.0, 27.0));
    let missing = crate::json::parse(br#"{"target":"other.rs"}"#).unwrap();
    assert!(s.code_query("code.file", &missing).unwrap_err().contains("not a source file"));
}

#[test]
fn code_view_effects_and_badges() {
    isolated_test!(code_view_effects_and_badges);
    let mut s = fixture(r#"#![no_std]
pub struct Vec;
impl Vec { pub fn new() -> Vec { Vec } }
fn helper() { Vec::new(); }
#[makepad::no_alloc]
pub fn strict() {}
#[makepad::pure]
pub fn value(n: u32) -> u32 { n }
#[makepad::allow_effect(alloc, reason = "setup only")]
pub fn setup() { helper(); }
"#);
    let outline = ask(&mut s, "tree", "", "");
    assert!(outline.contains("pub fn strict() [no_alloc]") && outline.contains("[pure]") && outline.contains("allow_effect("), "{outline}");
    let item = ask(&mut s, "item", "strict", "");
    assert!(item.contains("#[makepad::no_alloc]\npub fn strict() {}"), "{item}");
    let effects = ask(&mut s, "effects", "", "");
    for part in ["contract demo::strict no_alloc: forbids alloc, dealloc", "contract demo::value pure: forbids",
        "allow_effect demo::setup alloc: setup only", "effect alloc demo::helper: "] {
        assert!(effects.contains(part), "{part} missing in {effects}");
    }
    assert!(!effects.contains("violation"), "{effects}");
    let witness = ask(&mut s, "effects", "setup", "");
    assert!(witness.contains("effect alloc demo::setup -> demo::helper: "), "{witness}");
}

#[test]
fn code_view_patch_keeps_every_other_byte() {
    isolated_test!(code_view_patch_keeps_every_other_byte);
    let source = "#![no_std]\n// keep   this\n/// Doc.\n#[inline]\npub fn f() -> u32 {   1 }\n\npub fn g() -> u32 { f() }  // and this\n";
    let (mut s, dir) = load_kept(&[("lib.rs", source)], false);
    let file = dir.join("lib.rs");
    let params = |apply: bool| format!("{{\"json\":false,\"target\":\"f\",\"text\":\"pub fn f() -> u32 {{ 2 }}\\n\",\"apply\":{apply}}}");
    let preview = request(&mut s, "patch", &params(false));
    assert!(preview.contains("-pub fn f() -> u32 {   1 }\n+pub fn f() -> u32 { 2 }\n") && preview.contains("-5,1 +5,1 @@"), "{preview}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), source);
    let applied = request(&mut s, "patch", &params(true));
    assert!(applied.contains("applied ") && applied.contains("checked no diagnostics"), "{applied}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), source.replace("{   1 }", "{ 2 }"));
    assert!(ask(&mut s, "item", "f", "").contains("#[inline]\npub fn f() -> u32 { 2 }"));
    // A replacement with its own doc takes the old doc and attributes with it.
    request(&mut s, "patch", r#"{"json":false,"apply":true,"target":"f","text":"/// New.\npub fn f() -> u32 { 3 }"}"#);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), source.replace("/// Doc.\n#[inline]\npub fn f() -> u32 {   1 }", "/// New.\npub fn f() -> u32 { 3 }"));
    // Bytes the session has not seen are never overwritten.
    std::fs::write(&file, "#![no_std]\n").unwrap();
    let stale = crate::json::parse(params(true).as_bytes()).unwrap();
    assert!(s.code_query("code.patch", &stale).unwrap_err().contains("differs"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn code_view_rename_resolved_sites() {
    isolated_test!(code_view_rename_resolved_sites);
    let root = r#"#![no_std]
pub mod a;
use a::{helper, Data};
// helper Data stay in comments
pub struct Other { pub helper: u32 }
pub fn use_it(d: &Data) -> u32 {
    let _text = "helper Data";
    let o = Other { helper: 1 };
    helper(d) + a::helper(&Data { x: o.helper })
}
pub mod b { pub fn helper() {} pub fn run() { helper() } }
pub fn shadow() -> u32 { let helper = 4; helper }
"#;
    let module = "pub struct Data { pub x: u32 }\npub fn helper(d: &Data) -> u32 { d.x }\n";
    let (mut s, dir) = load_kept(&[("lib.rs", root), ("a.rs", module)], false);
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    let preview = request(&mut s, "rename", r#"{"json":false,"target":"a::helper","to":"assist"}"#);
    assert!(preview.contains("helper -> assist") && !preview.contains("manual"), "{preview}");
    assert_eq!((read("lib.rs"), read("a.rs")), (root.into(), module.into()));
    let applied = request(&mut s, "rename", r#"{"json":false,"apply":true,"target":"a::helper","to":"assist"}"#);
    assert!(applied.contains("checked no diagnostics"), "{applied}");
    let want = root.replace("use a::{helper,", "use a::{assist,").replace("    helper(d) + a::helper(", "    assist(d) + a::assist(");
    assert_eq!(read("lib.rs"), want);
    assert_eq!(read("a.rs"), module.replace("fn helper", "fn assist"));
    let applied = request(&mut s, "rename", r#"{"json":false,"apply":true,"target":"a::Data","to":"Record"}"#);
    assert!(applied.contains("checked no diagnostics"), "{applied}");
    assert_eq!(read("lib.rs"), want.replace("Data}", "Record}").replace("&Data", "&Record").replace("&Record {", "&Record {").replace("Data { x", "Record { x"));
    assert_eq!(read("a.rs"), module.replace("fn helper", "fn assist").replace("Data", "Record"));
    let applied = request(&mut s, "rename", r#"{"json":false,"apply":true,"target":"Record::x","to":"size"}"#);
    assert!(applied.contains("checked no diagnostics"), "{applied}");
    assert!(read("lib.rs").contains("Record { size: o.helper }") && read("a.rs").contains("pub size: u32") && read("a.rs").contains("d.size"));
    for bad in ["fn", "a b", "1x", "_", "try"] {
        let params = crate::json::parse(format!("{{\"target\":\"assist\",\"to\":\"{bad}\"}}").as_bytes()).unwrap();
        assert!(s.code_query("code.rename", &params).is_err(), "{bad}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn code_view_affected_tests() {
    isolated_test!(code_view_affected_tests);
    let root = "#![no_std]\npub mod a;\npub mod b;\n#[test] fn test_a() { a::outer() }\n#[test] fn test_b() { b::helper_b() }\n\
        #[test] fn test_value() { let f: fn() = a::callback; f() }\n";
    let (mut s, dir) = load_kept(&[("lib.rs", root), ("a.rs", "pub fn outer() { helper_a() }\nfn helper_a() {}\npub fn callback() {}\n"),
        ("b.rs", "pub fn helper_b() {}\n")], false);
    let mut affected = |file: &str| {
        let params = format!("{{\"json\":false,\"paths\":[{}]}}", quote(&dir.join(file).display().to_string()));
        request(&mut s, "affected", &params)
    };
    let a = affected("a.rs");
    assert!(a.contains("test test_a ") && a.contains("test test_value ") && !a.contains("test_b") && a.contains("2 affected of 3"), "{a}");
    let b = affected("b.rs");
    assert!(b.contains("test test_b ") && !b.contains("test_a") && b.contains("1 affected of 3"), "{b}");
    let other = affected("../unrelated.rs");
    assert!(other.contains("0 affected of 3") && other.contains("outside"), "{other}");
    std::fs::remove_dir_all(dir).unwrap();
}

const COMPILED: &str = r#"#![no_std]
pub fn at(v: &[u32], i: usize) -> u32 { v[i] }
pub fn total(v: &[u32; 64]) -> u32 {
    let mut sum = 0u32;
    let mut i = 0;
    while i < 64 { sum = sum.wrapping_add(v[i]); i += 1; }
    sum
}
#[cfg(target_arch = "aarch64")]
pub fn lanes(a: &[u32; 4], b: &[u32; 4], out: &mut [u32; 4]) {
    use core::arch::aarch64::*;
    unsafe { vst1q_u32(out.as_mut_ptr(), vaddq_u32(vld1q_u32(a.as_ptr()), vld1q_u32(b.as_ptr()))) }
}
#[cfg(target_arch = "x86_64")]
pub fn lanes(a: &[u32; 4], b: &[u32; 4], out: &mut [u32; 4]) {
    use core::arch::x86_64::*;
    unsafe {
        let sum = _mm_add_epi32(_mm_loadu_si128(a.as_ptr().cast()), _mm_loadu_si128(b.as_ptr().cast()));
        _mm_storeu_si128(out.as_mut_ptr().cast(), sum)
    }
}
pub fn same<T>(x: T) -> T { x }
pub struct Plain;
"#;

fn compiled(s: &mut Session, op: &str, params: &str) -> Result<String, String> {
    let params = crate::json::parse(format!("{{\"one_shot\":true,{params}}}").as_bytes()).unwrap();
    s.code_query(&format!("code.{op}"), &params)
}

#[test]
fn code_view_ir_and_asm() {
    isolated_test!(code_view_ir_and_asm);
    // loaded as the command line loads a package: the slice index needs core's panic path
    let dir = std::env::temp_dir().join(format!("relax-code-ir-{}-{}", std::process::id(), crate::clock::wall_ns()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[workspace]\n").unwrap();
    std::fs::write(dir.join("lib.rs"), COMPILED).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
    if std::env::var_os("RELAX_STD").is_none() { std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std")); }
    let sess = crate::session_from_env(&[]).unwrap();
    crate::diag::enable();
    let mut s = Session::load(&sess, &["--json".into(), "demo".into()]).unwrap();
    s.check();
    for tier in ["o1", "o3"] {
        for (target, bounds) in [("at", 1.0), ("total", 0.0)] {
            for op in ["ir", "asm"] {
                let out = compiled(&mut s, op, &format!("\"target\":\"{target}\",\"tier\":\"{tier}\"")).unwrap();
                let v = crate::json::parse(out.as_bytes()).unwrap();
                let num = |key: &str| v.get(key).unwrap_or_else(|| panic!("no {key}: {out}")).num();
                assert_eq!(v.get("symbol").unwrap().str(), format!("demo::{target}"));
                assert_eq!(v.get("tier").unwrap().str(), if tier == "o1" { "O1" } else { "O3-static" });
                assert_eq!(v.get("arch").unwrap().str(), std::env::consts::ARCH);
                assert_eq!(v.get("source").unwrap().str(), "compiled");
                assert!(num("code_bytes") >= num("text_bytes") && num("text_bytes") > 0.0, "{out}");
                assert!(num("instructions") > 0.0 && num("frame_bytes") >= 0.0, "{out}");
                for key in ["panic_calls", "stack_loads", "stack_stores", "vector_ops", "vector_mem_ops"] { num(key); }
                if tier == "o3" { assert_eq!(num("bounds_checks"), bounds, "{out}"); }
                assert!(!matches!(v.get("truncated"), Some(Json::Bool(true))), "{out}");
                let body = v.get(op).unwrap().str();
                if op == "ir" { assert!(body.contains("fn ") && body.contains("b0:"), "{out}"); }
                else { assert!(body.contains("0x0000: ") && body.contains("ret") && !body.contains(".byte") && !body.contains(".word"), "{out}"); }
            }
        }
    }
    let out = compiled(&mut s, "asm", "\"target\":\"lanes\"").unwrap();
    let v = crate::json::parse(out.as_bytes()).unwrap();
    assert!(v.get("vector_ops").unwrap().num() >= 1.0 && v.get("vector_mem_ops").unwrap().num() >= 3.0, "{out}");
    assert_eq!(v.get("bounds_checks").unwrap().num(), 0.0, "{out}");
    assert!(v.get("asm").unwrap().str().contains("; "), "source lines: {out}");
    let text = compiled(&mut s, "asm", "\"target\":\"total\",\"json\":false,\"budget\":400").unwrap();
    let text = crate::json::parse(text.as_bytes()).unwrap().str().to_owned();
    assert!(text.starts_with("demo::total tier=O3-static arch=") && text.contains("bounds checks 0"), "{text}");
    assert!(text.contains("... [truncated ") && text.len() <= 400, "{text}");
    let tiny = compiled(&mut s, "ir", "\"target\":\"total\",\"budget\":2").unwrap();
    let tiny = crate::json::parse(tiny.as_bytes()).unwrap();
    assert!(matches!(tiny.get("truncated"), Some(Json::Bool(true))) && tiny.get("omitted_lines").unwrap().num() > 0.0);
    for (params, expected) in [
        ("\"target\":\"same\"", "is generic"),
        ("\"target\":\"Plain\"", "is not a function"),
        ("\"target\":\"at\",\"tier\":\"o2\"", "--tier expects"),
        ("\"target\":\"at\",\"arch\":\"riscv64\"", "is not available"),
    ] {
        let error = compiled(&mut s, "asm", params).unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
    let params = crate::json::parse(br#"{"target":"at"}"#).unwrap();
    assert!(s.code_query("code.asm", &params).unwrap_err().contains("own session"));
    std::mem::forget(s);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn code_view_counts_panic_paths() {
    use super::ir_asm::panic_kind;
    assert_eq!(panic_kind("panic_bounds"), Some(true));
    assert_eq!(panic_kind("panic_site"), Some(false));
    assert_eq!(panic_kind("core::panicking::panic_bounds_check"), Some(true));
    assert_eq!(panic_kind("catch_panic"), None);
    assert_eq!(panic_kind("core::slice::index::slice_end_index_len_fail"), Some(true));
    assert_eq!(panic_kind("core::option::unwrap_failed"), Some(false));
    assert_eq!(panic_kind("core::panicking::panic_const::panic_const_add_overflow"), Some(false));
    assert_eq!(panic_kind("demo::do_not_panic_here"), None);
}
