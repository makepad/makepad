//! DOD-10: a stub compiled on its first call gets exactly the code its
//! eager compile had, for every function of the built-in conformance corpus
//! and a set of scoping edge cases.

use crate::atom::AtomTable;
use crate::bytecode::FunctionBytecode;
use crate::value::JsValue;
use crate::gc::GcHeap;
use crate::value::FuncId;
use std::rc::Rc;

/// Edge cases the corpus may not hold: an arrow in a `for` head, Annex B
/// block functions, a class's computed keys, nested strictness.
const EXTRA: &[&str] = &[
    "var seen = []; for (var h = () => { return 'q' in { q: 1 } && [1, 2, 3, 4, 5].map(String).join('-'); }, j = 0; j < 1; j++) seen.push(h());",
    "for (var a2 = (o) => [o.a, o.b, o.c, o.d, o.e, o.f, o.g].map(String).join(o.sep) in { x: 1 }) ;",
    "function outer(a, b) { if (a) { function blk(c) { return [a, b, c, a + b + c, a * b * c].join(); } } return typeof blk === 'function' && blk(3); }",
    "let k = 'm'; class C extends Object { [k + 1](x) { return super.toString() + [x, x * 2, x * 3, x * 4].join(); } static #s = 2; static get s() { return C.#s + [1, 2, 3].length; } }",
    "function st() { 'use strict'; return function inner(x, y) { return [this, x, y, typeof x, typeof y, x + y].join(); }; }",
    "function gen() { return function* g(n) { let t = 0; for (let i = 0; i < n; i++) { t += yield [i, t, n].join(); } return t; }; }",
    "function cap(a) { let b = a; { let c = b; return () => () => [a, b, c, a + b + c, a * b * c].join(); } }",
    "async function as(a) { const r = await Promise.all([a, a + 1, a + 2]); return r.map((x) => x * 2).join(); }",
    // The parent's regular expression follows a skipped child containing its own.
    "function rx(s) { function kid(t) { return /a+b/g.test(t) && [t, s, t + s].join(); } return [kid(s), /c[d-f]/.source, s, s + 1].join(); }",
    // `in` in a parameter default inside a `for (` head.
    "for (var pd = function (a = 'q' in { q: 1 }) { return [a, a, a, a, a, a, a].join(); }; false;) {}",
    // Text after an arrow's last token is not read again.
    "var tail = () => { return [1, 2, 3, 4, 5, 6, 7, 8].join(); } /* trailing */, after = tail;",
    "function wrap(a) { return function self(n) { return n ? self(n - 1) : () => [a, arguments, this, new.target]; }; }",
    "function make(B) { return class extends B { #value = 1; constructor(x) { (() => super(x))(); } m() { return () => this.#value + super.x; } }; }",
    "function before() { return get(); let value; function get() { return value; } }",
    "function shadow(x) { return function (f = () => x) { var x = 1; return [f(), () => x]; }; }",
    "function child() { let k = 'method'; return { [k](x = () => k) { return x; }, get key() { return k; } }; }",
    "function tail() { return `before ${() => 123} after ${/x/.test('x')}`; }",
    "function assign() { let f, g; f = g = async x => x; return [f, g]; }",
    "function w(){return (()=>{{function arguments(){}} return typeof arguments})()} w()",
    "function w(){let arguments=7;return arguments} w()",
    "function wrap(){ return [(x=this)=>x,(y=new.target)=>y,async (p=()=>arguments)=>p]; }",
    "function outer(){ return class C { static { this.f = () => C } x = () => C; constructor() { this.a = () => 1 } } }",
    "function many(a) { return [() => a, () => () => a, { method() { return a; } }]; }",
];

// Eval and with force the whole enclosing skim back to eager code.
const DYNAMIC: &[&str] = &[
    "let factory = (cb = () => x) => { eval('var x = 1'); return cb() };",
    "class C { f = () => this; x = eval('this') }",
    "const f = () => x; eval('var x = 1');",
    "(function(){ var f = () => x; eval('var x = 1'); return f() })();",
    "function w(){ var f=function(){return x}; eval('var x=1'); return f(); }",
    "function w(o){ with(o){ return function(){ return y } } }",
    "function w(){ var g=function(){ var h=function(){return z}; eval('var z=2'); return h() }; return g() }",
];

fn compile(src: &str, atoms: &mut AtomTable, lazy: bool) -> Option<(GcHeap, FuncId)> {
    let mut heap = GcHeap::new();
    heap.lazy_functions = lazy;
    let name = heap.alloc_string("diff.js".into());
    let (ast, root) = crate::parser::parse_script_with_lazy(src, atoms, lazy).ok()?;
    let script = crate::compiler::compile_script(&ast, root, atoms, &mut heap, name).ok()?;
    Some((heap, script))
}

fn same_const(eh: &GcHeap, e: &JsValue, lh: &GcHeap, l: &JsValue) -> bool {
    if let (Some(a), Some(b)) = (e.as_str_id(), l.as_str_id()) {
        return eh.str(a) == lh.str(b);
    }
    if let (Some(a), Some(b)) = (e.as_bigint(), l.as_bigint()) {
        return eh.bigint(a) == lh.bigint(b);
    }
    // Numbers are their bits.
    e.bits() == l.bits() && e.as_str_id().is_none() && e.as_bigint().is_none()
}

/// Compares the eager `e` with `l`, the same function compiled lazily.
fn assert_same(case: &str, eh: &GcHeap, e: &FunctionBytecode, lh: &GcHeap, l: &FunctionBytecode) {
    let what = |field: &str| format!("{case}: function {:?} differs in {field}", eh.str(e.name_str));
    // Function and string slots are allocated in different orders. Pair each
    // child by span within this parent, preserving even synthetic child order.
    let span = |f: &FunctionBytecode| f.source().map(|s| (s.start, s.end));
    assert_eq!(e.children.len(), l.children.len(), "{}", what("children"));
    let mut ids = std::collections::HashMap::new();
    for (&ei, &li) in e.children.iter().zip(&l.children) {
        assert_eq!(span(eh.func(ei)), span(lh.func(li)), "{}", what("child span"));
        assert!(ids.insert(li, ei).is_none(), "{}", what("duplicate child"));
    }
    // `MakeClosure` names a child by its index, and the children pair up.
    assert_eq!(&*e.ops, &*l.ops, "{}", what("ops"));
    assert_eq!(e.frame_size, l.frame_size, "{}", what("frame size"));
    assert_eq!(e.handlers(), l.handlers(), "{}", what("exception handlers"));
    assert_eq!(e.cold_atoms(), l.cold_atoms(), "{}", what("cold atoms"));
    assert_eq!(e.global_decls(), l.global_decls(), "{}", what("global declarations"));
    let regexps = |f: &FunctionBytecode| -> Vec<_> {
        f.regexps().iter().map(|r| (r.pattern.clone(), r.flags_str.clone(), r.ops.len())).collect()
    };
    assert_eq!(regexps(e), regexps(l), "{}", what("regexps"));
    assert_eq!(e.ic_atoms, l.ic_atoms, "{}", what("ic_atoms"));
    assert_eq!(e.gc_atoms, l.gc_atoms, "{}", what("gc_atoms"));
    assert_eq!(e.consts.len(), l.consts.len(), "{}", what("consts"));
    assert!(e.consts.iter().zip(l.consts.iter()).all(|(a, b)| same_const(eh, a, lh, b)), "{}", what("const values"));
    assert_eq!(e.upvalue_descs, l.upvalue_descs, "{}", what("upvalue_descs"));
    let names = |h: &GcHeap, f: &FunctionBytecode| (f.name, h.str_rc(f.name_str), h.str_rc(f.source_name));
    assert_eq!(names(eh, e), names(lh, l), "{}", what("names"));
    let shape = |f: &FunctionBytecode| (f.formal_length, f.param_count, f.frame_size, f.const_base, f.const_regs, f.kind, f.flags);
    assert_eq!(shape(e), shape(l), "{}", what("lengths, kind or flags"));
    assert_eq!(span(e), span(l), "{}", what("source"));
    assert_eq!(e.source().map(|s| eh.str(s.text)), l.source().map(|s| lh.str(s.text)), "{}", what("source text"));
    let cold = |h: &GcHeap, f: &FunctionBytecode| f.cold.as_deref().map(|c| {
        (c.line_table.clone(), c.callee_spans.clone(), c.callee_src.map(|s| h.str_rc(s)), c.callee_pool.clone())
    });
    assert_eq!(cold(eh, e), cold(lh, l), "{}", what("line table or callee names"));
    assert_eq!(e.module_id(), l.module_id(), "{}", what("module"));
    assert_eq!((e.this_slot(), e.mapped_params(), e.strict_ranges()), (l.this_slot(), l.mapped_params(), l.strict_ranges()), "{}", what("rare metadata"));
    assert_eq!(e.dynamic_vars(), l.dynamic_vars(), "{}", what("dynamic vars"));
    let sites = |h: &GcHeap, f: &FunctionBytecode| -> Vec<(Vec<Option<Rc<str>>>, Vec<Rc<str>>)> {
        let s = |id| h.str_rc(id);
        f.template_sites().iter().map(|(c, r)| (c.iter().map(|c| c.map(s)).collect(), r.iter().map(|&r| s(r)).collect())).collect()
    };
    assert_eq!(sites(eh, e), sites(lh, l), "{}", what("template sites"));
    assert_eq!(e.eval_sites().len(), l.eval_sites().len(), "{}", what("eval sites"));
    for (a, b) in e.eval_sites().iter().zip(l.eval_sites()) {
        assert_eq!(a.bindings, b.bindings, "{}", what("eval bindings"));
        assert_eq!(a.envs, b.envs, "{}", what("eval environments"));
        let context = |s: &crate::bytecode::DirectEvalSite| {
            (s.module_id, s.class_initializer, s.allow_super_call, s.has_own_eval_env, s.own_eval_env_index, s.in_function)
        };
        assert_eq!(context(a), context(b), "{}", what("eval context"));
    }
    assert!(l.lazy().is_none(), "{}", what("lazy body (compiled code has none)"));
}

/// Compiles `src` both ways, then every stub of the lazy compile on its
/// own, and compares each function with its eager twin. Returns the stubs.
fn diff(case: &str, src: &str, atoms: &mut AtomTable) -> Option<usize> {
    let Some((eh, e_root)) = compile(src, atoms, false) else {
        assert!(compile(src, atoms, true).is_none(), "{case}: lazy accepted invalid eager input");
        return None;
    };
    let (mut lh, l_root) = compile(src, atoms, true).unwrap_or_else(|| panic!("{case}: lazy compile failed"));
    assert_eq!(eh.lazy_func_stats().uncompiled, 0, "{case}: eager makes no stubs");
    assert!(lh.func(l_root).lazy().is_none(), "{case}: the root is never a stub");
    let mut stubs = 0;
    let mut compared = 0;
    let mut pending = vec![(e_root, l_root)];
    while let Some((ei, li)) = pending.pop() {
        let e = eh.func(ei);
        let stub = lh.func(li).clone();
        let code = if let Some(body) = stub.lazy() {
            assert!(stub.children.is_empty() && stub.frame_size == 0, "{case}: stub already compiled");
            let source = stub.source().expect("a stub keeps its source");
            let text = lh.str_rc(source.text);
            let (ast, root) = crate::parser::parse_lazy(&text, source.start, &stub, body, atoms, None)
                .unwrap_or_else(|err| panic!("{case}: reparse at {} failed: {}", source.start, err.message));
            let code = crate::compiler::compile_lazy(&ast, root, atoms, &mut lh, &stub, body)
                .unwrap_or_else(|err| panic!("{case}: deferred compile at {} failed: {}", source.start, err.message));
            stubs += 1;
            Rc::new(code)
        } else {
            stub
        };
        assert_same(case, &eh, e, &lh, &code);
        pending.extend(e.children.iter().copied().zip(code.children.iter().copied()));
        compared += 1;
    }
    assert_eq!(compared, eh.lazy_func_stats().total, "{case}: every eager function compared");
    assert_eq!(compared, lh.lazy_func_stats().total, "{case}: every lazy function compared");
    Some(stubs)
}

#[test]
fn lazy_deferred_compile_matches_eager_bytecode_over_the_corpus() {
    let corpus = crate::conformance::builtin_corpus();
    let mut atoms = AtomTable::new();
    let (mut cases, mut stubs) = (0, 0);
    for case in &corpus.cases {
        if case.meta.has_flag(crate::conformance::Test262Flag::Module) {
            continue;
        }
        let n = diff(&case.id, &case.source, &mut atoms).unwrap_or_default();
        cases += usize::from(n > 0);
        stubs += n;
    }
    for (i, src) in EXTRA.iter().enumerate() {
        let n = diff(&format!("extra #{i}"), src, &mut atoms).unwrap_or_else(|| panic!("invalid extra #{i}"));
        assert!(n > 0, "extra #{i} makes at least one stub");
        stubs += n;
    }
    for (i, src) in DYNAMIC.iter().enumerate() {
        assert_eq!(diff(&format!("dynamic #{i}"), src, &mut atoms), Some(0), "{src}");
    }
    assert!(cases >= 100 && stubs >= 300, "{cases} corpus cases made {stubs} stubs");
}
