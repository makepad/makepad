//! DOD-10: a stub compiled on its first call gets exactly the code its
//! eager compile had, for every function of the built-in conformance corpus
//! and a set of scoping edge cases.

use crate::atom::AtomTable;
use crate::bytecode::{ConstEntry, FunctionBytecode};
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
    // A child's regular expression is only scanned when its parent is parsed again.
    "function rx(s) { function kid(t) { return /a+b/g.test(t) && [t, s, t + s].join(); } return [kid(s), /c[d-f]/.source, s, s + 1].join(); }",
    // `in` in a parameter default inside a `for (` head.
    "for (var pd = function (a = 'q' in { q: 1 }) { return [a, a, a, a, a, a, a].join(); }; false;) {}",
    // Text after an arrow's last token is not read again.
    "var tail = () => { return [1, 2, 3, 4, 5, 6, 7, 8].join(); } /* trailing */, after = tail;",
];

fn compile(src: &str, atoms: &mut AtomTable, lazy: bool) -> Option<(GcHeap, FuncId)> {
    let mut heap = GcHeap::new();
    heap.lazy_functions = lazy;
    let name = heap.alloc_string("diff.js".into());
    let (ast, root) = crate::parser::parse_script(src, atoms).ok()?;
    let script = crate::compiler::compile_script(&ast, root, atoms, &mut heap, name).ok()?;
    Some((heap, script))
}

fn same_const(eh: &GcHeap, e: &ConstEntry, lh: &GcHeap, l: &ConstEntry) -> bool {
    match (e, l) {
        (ConstEntry::Num(a), ConstEntry::Num(b)) => a.to_bits() == b.to_bits(),
        (ConstEntry::Str(a), ConstEntry::Str(b)) => eh.str(*a) == lh.str(*b),
        (ConstEntry::BigInt(a), ConstEntry::BigInt(b)) => eh.bigint(*a) == lh.bigint(*b),
        (ConstEntry::RegExp(a), ConstEntry::RegExp(b)) => {
            a.pattern == b.pattern && a.flags_str == b.flags_str && a.ops.len() == b.ops.len()
        }
        _ => false,
    }
}

/// Compares the eager `e` with `l`, the same function compiled lazily.
fn assert_same(case: &str, eh: &GcHeap, e: &FunctionBytecode, lh: &GcHeap, l: &FunctionBytecode) {
    let what = |field: &str| format!("{case}: function {:?} differs in {field}", eh.str(e.name_str));
    assert_eq!(e.ops, l.ops, "{}", what("ops"));
    assert_eq!(e.ic_atoms, l.ic_atoms, "{}", what("ic_atoms"));
    assert_eq!(e.gc_atoms, l.gc_atoms, "{}", what("gc_atoms"));
    assert_eq!(e.consts.len(), l.consts.len(), "{}", what("consts"));
    assert!(e.consts.iter().zip(l.consts.iter()).all(|(a, b)| same_const(eh, a, lh, b)), "{}", what("const values"));
    assert_eq!(e.upvalue_descs, l.upvalue_descs, "{}", what("upvalue_descs"));
    assert_eq!(e.children, l.children, "{}", what("children"));
    assert_eq!((e.name, e.name_str, e.source_name), (l.name, l.name_str, l.source_name), "{}", what("names"));
    let shape = |f: &FunctionBytecode| (f.formal_length, f.param_count, f.local_count, f.kind, f.flags);
    assert_eq!(shape(e), shape(l), "{}", what("lengths, kind or flags"));
    let span = |f: &FunctionBytecode| f.source().map(|s| (s.text, s.start, s.end));
    assert_eq!(span(e), span(l), "{}", what("source"));
    let cold = |f: &FunctionBytecode| f.cold.as_deref().map(|c| (c.line_table.clone(), c.callee_spans.clone(), c.callee_src, c.callee_pool.clone()));
    assert_eq!(cold(e), cold(l), "{}", what("line table or callee names"));
    assert_eq!(e.module_id(), l.module_id(), "{}", what("module"));
    assert_eq!((e.this_slot(), e.mapped_params(), e.strict_ranges()), (l.this_slot(), l.mapped_params(), l.strict_ranges()), "{}", what("rare metadata"));
    assert_eq!(e.dynamic_vars(), l.dynamic_vars(), "{}", what("dynamic vars"));
    let sites = |h: &GcHeap, f: &FunctionBytecode| -> Vec<(Vec<Option<Rc<str>>>, Vec<Rc<str>>)> {
        let s = |id| h.str_rc(id);
        f.template_sites().iter().map(|(c, r)| (c.iter().map(|c| c.map(s)).collect(), r.iter().map(|&r| s(r)).collect())).collect()
    };
    assert_eq!(sites(eh, e), sites(lh, l), "{}", what("template sites"));
    assert_eq!(e.eval_sites().len(), l.eval_sites().len(), "{}", what("eval sites"));
    assert!(l.lazy().is_none(), "{}", what("lazy body (compiled code has none)"));
}

/// Compiles `src` both ways, then every stub of the lazy compile on its
/// own, and compares each function with its eager twin. Returns the stubs.
fn diff(case: &str, src: &str, atoms: &mut AtomTable) -> usize {
    let Some((eh, e_root)) = compile(src, atoms, false) else { return 0 };
    let (mut lh, l_root) = compile(src, atoms, true).unwrap_or_else(|| panic!("{case}: lazy compile failed"));
    assert_eq!(e_root, l_root, "{case}: same root id");
    assert_eq!(eh.funcs.len(), lh.funcs.len(), "{case}: stubs keep every function id");
    assert_eq!(eh.lazy_func_stats().uncompiled, 0, "{case}: eager makes no stubs");
    let mut stubs = 0;
    for i in 0..eh.funcs.len() {
        let (Some(e), Some(stub)) = (eh.funcs[i].clone(), lh.funcs[i].clone()) else {
            assert_eq!(eh.funcs[i].is_some(), lh.funcs[i].is_some(), "{case}: slot {i}");
            continue;
        };
        let Some(body) = stub.lazy() else {
            assert_same(case, &eh, &e, &lh, &stub);
            continue;
        };
        assert!(i as u32 != l_root.0, "{case}: the root is never a stub");
        let source = stub.source().expect("a stub keeps its source");
        let text = lh.str_rc(source.text);
        let (ast, root) = crate::parser::parse_lazy(&text, source.start, &stub, body, atoms, None)
            .unwrap_or_else(|err| panic!("{case}: reparse of slot {i} failed: {}", err.message));
        let code = crate::compiler::compile_lazy(&ast, root, atoms, &mut lh, &stub, body)
            .unwrap_or_else(|err| panic!("{case}: deferred compile of slot {i} failed: {}", err.message));
        assert_eq!(lh.funcs.len(), eh.funcs.len(), "{case}: a deferred compile allocates no function");
        assert_same(case, &eh, &e, &lh, &code);
        stubs += 1;
    }
    stubs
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
        let n = diff(&case.id, &case.source, &mut atoms);
        cases += usize::from(n > 0);
        stubs += n;
    }
    for (i, src) in EXTRA.iter().enumerate() {
        let n = diff(&format!("extra #{i}"), src, &mut atoms);
        assert!(n > 0, "extra #{i} makes at least one stub");
        stubs += n;
    }
    assert!(cases >= 100 && stubs >= 300, "{cases} corpus cases made {stubs} stubs");
}
