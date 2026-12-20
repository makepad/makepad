#![forbid(unsafe_code)]

use makepad_js::{Atom, JsContext, JsException, JsRuntime, JsValue, ModuleHooks, ModuleId, ModuleType, ObjId, PropFlags};

fn script(rt: &mut JsRuntime, source: &str) -> JsValue {
    rt.eval(source, "test.js").unwrap_or_else(|e| panic!("{}", rt.describe_exception(&e)))
}

fn runtime() -> JsRuntime {
    let mut rt = JsRuntime::new();
    script(&mut rt, r#"
        function eq(a,b) { if (!Object.is(a,b)) throw Error('expected ' + String(b) + ', got ' + String(a)); }
        function throws(f, name) {
            try { f(); } catch(e) { eq(e.name, name); return; }
            throw Error('expected ' + name);
        }
        var state, reason, log = [];
        function yes() { state = 'ok'; }
        function no(e) { state = 'error'; reason = e; }
    "#);
    rt
}

fn compile(rt: &mut JsRuntime, url: &str, source: &str) -> ModuleId {
    rt.compile_module(source, url).unwrap_or_else(|e| panic!("{}", rt.describe_exception(&e))).0
}

fn graph(rt: &mut JsRuntime, sources: &[(&str, &str)]) -> Vec<ModuleId> {
    let ids: Vec<_> = sources.iter().map(|&(url, source)| compile(rt, url, source)).collect();
    for &m in &ids {
        let edges: Vec<_> = rt.module_requests(m).iter().map(|s| {
            ids[sources.iter().position(|&(url, _)| url == &**s).expect("fixture dependency")]
        }).collect();
        for (i, dep) in edges.into_iter().enumerate() { rt.set_module_dependency(m, i, dep); }
    }
    ids
}

fn link(rt: &mut JsRuntime, m: ModuleId) {
    rt.link_module(m, None).unwrap_or_else(|e| panic!("{}", rt.describe_exception(&e)));
}

fn watch(rt: &mut JsRuntime, m: ModuleId) -> ObjId {
    let yes = rt.get_global("yes").as_obj().unwrap();
    let no = rt.get_global("no").as_obj().unwrap();
    rt.set_global("state", JsValue::UNDEFINED);
    let p = rt.evaluate_module(m, None).unwrap_or_else(|e| panic!("{}", rt.describe_exception(&e)));
    rt.observe_promise(p, yes, no);
    p
}

fn drain(rt: &mut JsRuntime) {
    rt.run_microtasks(None).unwrap_or_else(|e| panic!("{}", rt.describe_exception(&e)));
}

fn run(rt: &mut JsRuntime, m: ModuleId) {
    link(rt, m);
    watch(rt, m);
    drain(rt);
    script(rt, "if (state === 'error') throw reason; eq(state, 'ok')");
}

fn expose(rt: &mut JsRuntime, m: ModuleId, name: &str) {
    let ns = rt.module_namespace(m).unwrap();
    rt.set_global(name, JsValue::from_obj(ns));
}

#[test]
fn basic_named_default_and_aliased_exports() {
    let mut rt = runtime();
    let ids = graph(&mut rt, &[
        ("m", "export const a=3; export let c=4; export var v=5; export function f(){return 6} export class K {} export default 1; export {a as b,c as 'k-1'};"),
        ("main", r#"import def, {a, b as bb, "k-1" as k1, f, K, v} from "m" with {type:"javascript"};
            import "m" assert {type:"javascript"}; eq(def+a+bb+k1+f()+v,22); eq(new K() instanceof K,true);"#),
    ]);
    assert_eq!(rt.module_requests(ids[1]).len(), 1);
    run(&mut rt, ids[1]);
}

#[test]
fn live_bindings_and_const_import_rejection() {
    let mut rt = runtime();
    let ids = graph(&mut rt, &[
        ("counter", "export let count=0; export function inc(){ count++; }"),
        ("main", "import {count,inc} from 'counter'; eq(count,0); inc(); eq(count,1); throws(()=>{count=5},'TypeError'); eq(count,1);"),
    ]);
    run(&mut rt, ids[1]);
}

#[test]
fn export_default_expression_snapshot_vs_named_default_live() {
    let mut rt = runtime();
    for (i, (source, check)) in [
        ("let x=1; export default x; x=2", "eq(ns.default,1)"),
        ("let y=1; export {y as default}; y=2", "eq(ns.default,2)"),
        ("export default function(){} export const a=4", "eq(ns.default.name,'default'); eq(ns.a,4)"),
        ("export default class {} export const a=4", "eq(ns.default.name,'default'); eq(ns.a,4)"),
        ("export default ()=>42", "eq(ns.default.name,'default'); eq(ns.default(),42)"),
        ("export default async function* () { yield 1 }", "eq(ns.default.name,'default')"),
        ("export default class Named {} export {Named}", "eq(ns.default,ns.Named)"),
    ].into_iter().enumerate() {
        let m = compile(&mut rt, &i.to_string(), source);
        run(&mut rt, m);
        expose(&mut rt, m, "ns");
        script(&mut rt, check);
    }
}

#[test]
fn circular_dependency_hoisted_functions_and_tdz() {
    let mut rt = runtime();
    let ids = graph(&mut rt, &[
        ("a", "import odd from 'b'; export function even(n){return n===0 || odd(n-1)} export const value=3; export let flag=true; eq(odd(5),true);"),
        ("b", "import {even,value,flag} from 'a'; export default function(n){return n!==0 && even(n-1)} eq(even(4),true); throws(()=>typeof value,'ReferenceError'); throws(()=>flag,'ReferenceError');"),
    ]);
    run(&mut rt, ids[0]);
}

#[test]
fn reexports_star_diamond_namespace_and_ambiguity() {
    let mut rt = runtime();
    let ids = graph(&mut rt, &[
        ("base", "export let x=1; export default 9; export {x as 'k-1'}"),
        ("left", "import {x} from 'base'; export {x}; export {'k-1' as alias} from 'base'"),
        ("right", "export * from 'base'"),
        ("diamond", "export * from 'left'; export * from 'right'; export * as ns from 'base'"),
        ("other", "export const x=2"),
        ("clash", "export * from 'diamond'; export * from 'other'"),
        ("bad", "import {x} from 'clash'"),
        ("loop1", "export {x} from 'loop2'"),
        ("loop2", "export {x} from 'loop1'"),
        ("ns1", "export * as next from 'ns2'"),
        ("ns2", "export * as next from 'ns1'"),
    ]);
    run(&mut rt, ids[5]);
    expose(&mut rt, ids[5], "clash");
    expose(&mut rt, ids[3], "diamond");
    script(&mut rt, "eq(diamond.x,diamond.ns.x); eq(diamond.alias,1); eq('default' in diamond,false); eq('x' in clash,false)");
    for &m in &[ids[6], ids[7]] {
        let e = rt.link_module(m, None).unwrap_err();
        assert!(rt.describe_exception(&e).starts_with("SyntaxError"));
    }
    run(&mut rt, ids[9]);
    expose(&mut rt, ids[9], "cycle");
    script(&mut rt, "eq(cycle.next.next,cycle)");
}

#[test]
fn destructured_and_block_scoped_exports() {
    let mut rt = runtime();
    let m = compile(&mut rt, "m", r#"
        export const {a, b:[c,d=9]} = {a:1,b:[2]};
        export let [x,...rest] = [3,4,5]; { let x=8; eq(x,8); var privateVar = 7; }
        export { privateVar }; eq(this,undefined); throws(()=>{undeclared=1},'ReferenceError');
        eq(globalThis.privateVar,undefined);
    "#);
    run(&mut rt, m);
    expose(&mut rt, m, "ns");
    script(&mut rt, "eq([ns.a,ns.c,ns.d,ns.x,ns.rest,ns.privateVar].join(),'1,2,9,3,4,5,7')");
}

#[test]
fn module_namespace_exotic_invariants() {
    let mut rt = runtime();
    let m = compile(&mut rt, "m", "export let x=1; export {x as '2',x as '10',x as '𐀀',x as ''}");
    link(&mut rt, m);
    expose(&mut rt, m, "ns");
    script(&mut rt, r#"
        eq('x' in ns,true); eq(Reflect.has(ns,'absent'),false);
        for (const f of [()=>ns.x, ()=>Object.keys(ns), ()=>Object.entries(ns), ()=>({...ns}),
            ()=>Object.getOwnPropertyDescriptor(ns,'x'), ()=>Object.freeze(ns)]) throws(f,'ReferenceError');
        eq(Reflect.ownKeys(ns).slice(0,-1).join(),'10,2,x,𐀀,');
        eq(Reflect.ownKeys(ns).pop(),Symbol.toStringTag);
    "#);
    run(&mut rt, m);
    script(&mut rt, r#"
        eq(Object.getPrototypeOf(ns),null); eq(Object.isExtensible(ns),false);
        eq(Object.prototype.toString.call(ns),'[object Module]');
        const d=Object.getOwnPropertyDescriptor(ns,'x'); eq(d.value,1);
        eq(d.writable,true); eq(d.enumerable,true); eq(d.configurable,false);
        eq(Reflect.set(ns,'x',9),false); eq(Reflect.setPrototypeOf(ns,{}),false);
        eq(Reflect.deleteProperty(ns,'x'),false); eq(Reflect.deleteProperty(ns,'absent'),true);
        eq(Reflect.defineProperty(ns,'x',{value:1}),true); eq(Reflect.defineProperty(ns,'x',{value:2}),false);
        eq(Object.seal(ns),ns); eq(Object.isSealed(ns),true); eq(Object.isFrozen(ns),false);
        eq(Object.create(ns).x,1); eq(Reflect.set({},'x',2,ns),false);
    "#);
    let empty = compile(&mut rt, "empty", "");
    link(&mut rt, empty);
    expose(&mut rt, empty, "empty");
    script(&mut rt, "eq(Object.freeze(empty),empty); eq(Object.isFrozen(empty),true)");
}

#[test]
fn dfs_post_order_evaluation_and_singleton_cache() {
    let mut rt = runtime();
    let ids = graph(&mut rt, &[
        ("shared", "log.push('shared')"), ("a", "import 'shared'; log.push('a')"),
        ("b", "import 'shared'; log.push('b')"), ("entry", "import 'a'; import 'b'; log.push('entry')"),
        ("fail", "log.push('fail'); throw {}"),
    ]);
    run(&mut rt, ids[3]);
    run(&mut rt, ids[3]);
    script(&mut rt, "eq(log.join(),'shared,a,b,entry')");
    link(&mut rt, ids[4]);
    let first = watch(&mut rt, ids[4]);
    drain(&mut rt);
    script(&mut rt, "eq(state,'error'); var original=reason");
    assert_eq!(watch(&mut rt, ids[4]), first);
    drain(&mut rt);
    script(&mut rt, "eq(state,'error'); eq(reason,original); eq(log.join(),'shared,a,b,entry,fail')");
}

#[test]
fn top_level_await_ordering_and_sync_dependents() {
    for fail in [false,true] {
        let mut rt = runtime();
        script(&mut rt, "var go,stop,gate=new Promise((y,n)=>{go=y;stop=n});");
        let ids = graph(&mut rt, &[
            ("a","log.push('a'); export const data=await gate"),
            ("b","import {data} from 'a'; log.push(data)"),
            ("c","log.push('c')"), ("main","import 'b'; import 'c'; log.push('main')"),
            ("throws","import 'a'; throw 'awakened'"), ("after","import 'throws'; log.push('unexpected')"),
        ]);
        link(&mut rt, ids[3]);
        watch(&mut rt, ids[3]);
        link(&mut rt, ids[5]);
        let after = rt.evaluate_module(ids[5], None).unwrap();
        rt.set_global("afterPromise", JsValue::from_obj(after));
        script(&mut rt, "var afterReason; afterPromise.catch(e=>{afterReason=e}); eq(log.join(),'a,c')");
        if fail {
            script(&mut rt, "stop('failed')");
            drain(&mut rt);
            script(&mut rt, "eq(state,'error'); eq(reason,'failed'); eq(afterReason,reason); eq(log.join(),'a,c')");
        } else {
            script(&mut rt, "go(42)");
            drain(&mut rt);
            script(&mut rt, "eq(state,'ok'); eq(log.join(),'a,c,42,main'); eq(afterReason,'awakened')");
        }
    }
}

#[test]
fn top_level_await_cyclic_graph() {
    for fail in [false,true] {
        let mut rt = runtime();
        script(&mut rt, "var go,stop,gate=new Promise((y,n)=>{go=y;stop=n});");
        let ids = graph(&mut rt, &[
            ("A", "import 'B'; log.push('A'); await gate; log.push('ready')"),
            ("B", "import 'A'; log.push('B')"), ("C", "import 'B'; log.push('C')"),
            ("later", "import 'C'; log.push('later')"),
        ]);
        link(&mut rt, ids[0]);
        let a = rt.evaluate_module(ids[0], None).unwrap();
        assert_eq!(rt.evaluate_module(ids[1], None).unwrap(), a);
        link(&mut rt, ids[2]);
        watch(&mut rt, ids[2]);
        drain(&mut rt);
        script(&mut rt, "eq(log.join(),'B,A'); eq(state,undefined)");
        if fail {
            script(&mut rt, "stop('cycle failure')");
            drain(&mut rt);
            script(&mut rt, "eq(state,'error'); eq(reason,'cycle failure'); eq(log.join(),'B,A')");
        } else {
            script(&mut rt, "go()");
            drain(&mut rt);
            script(&mut rt, "eq(state,'ok'); eq(log.join(),'B,A,ready,C')");
            run(&mut rt, ids[3]);
            script(&mut rt, "eq(log.join(),'B,A,ready,C,later')");
        }
    }
}

fn init_meta(cx: &mut JsContext, m: ModuleId, obj: ObjId) -> Result<(), JsException> {
    cx.collect_garbage();
    let url = cx.vm.new_string_rc(cx.vm.modules[m.0 as usize].url.clone());
    let key = cx.vm.atoms.intern("url");
    cx.vm.define_value(obj, key, url, PropFlags::DEFAULT);
    Ok(())
}

fn dynamic(cx: &mut JsContext, m: Option<ModuleId>, spec: &str) -> Result<ObjId, JsException> {
    cx.collect_garbage();
    if spec == "bad" { return Err(cx.vm.type_error("loader failed")); }
    let from = m.map_or("script", |id| &*cx.vm.modules[id.0 as usize].url);
    let result = cx.vm.new_string(&format!("{from}:{spec}"));
    let ctor = JsValue::from_obj(cx.vm.realm.promise_ctor);
    let resolve = cx.get_v(ctor, Atom::RESOLVE)?;
    Ok(cx.call(resolve, ctor, &[result])?.as_obj().unwrap())
}

const HOOKS: ModuleHooks = ModuleHooks { init_import_meta: init_meta, dynamic_import: dynamic };

#[test]
fn import_meta_identity_and_outside_module_error() {
    let mut rt = runtime();
    rt.set_module_hooks(Some(HOOKS));
    let m = compile(&mut rt,"entry","eq(import.meta,import.meta); eq(import.meta.url,'entry'); eq(Object.getPrototypeOf(import.meta),null);");
    run(&mut rt, m);
    let e = rt.eval("import.meta","classic").unwrap_err();
    assert!(rt.describe_exception(&e).starts_with("SyntaxError"));
}

#[test]
fn dynamic_import_from_script_and_module_and_tostring_rejection() {
    let mut rt = runtime();
    rt.set_module_hooks(Some(HOOKS));
    rt.set_stress_gc(true);
    script(&mut rt, r#"
        import('x').then(v=>log.push(v));
        import(Symbol()).catch(e=>log.push(e.name));
        import({toString(){throw 'string error'}}).catch(e=>log.push(e));
        import('bad').catch(e=>log.push(e.message));
    "#);
    drain(&mut rt);
    script(&mut rt, "eq(log.join(),'script:x,TypeError,string error,loader failed')");
    let m = compile(&mut rt, "entry", "eq(await import('x'),'entry:x'); eq(await (async()=>await import('y'))(),'entry:y')");
    run(&mut rt, m);
    let e = rt.eval("new import('x')","classic").unwrap_err();
    assert!(rt.describe_exception(&e).starts_with("SyntaxError"));
}

#[test]
fn direct_eval_inside_module_captures_bindings_and_referrer() {
    let mut rt = runtime();
    rt.set_module_hooks(Some(HOOKS));
    let ids = graph(&mut rt, &[
        ("dep","export const importedVal=3"),
        ("entry","import {importedVal} from 'dep'; let x=2; eq(eval('x+importedVal'),5); eq(eval('typeof arguments'),'undefined'); eq(await eval(\"import('./rel.js')\"),'entry:./rel.js');"),
    ]);
    run(&mut rt, ids[1]);
}

#[test]
fn early_syntax_and_link_errors() {
    let mut rt = runtime();
    for source in ["export let x; export {x}", "import {x} from 'd'; var x", "var x; let x",
        "import x from 'd'; function x(){}", "export {missing}", "export {'s'}", "export {default}",
        "{import 'd'}", "if(false) export let x", "return 1", "new.target", "let await",
        "export default 1 export let y", "import {a} from 'm' with {type:42}"] {
        let e = rt.compile_module(source, "invalid").unwrap_err();
        assert!(rt.describe_exception(&e).starts_with("SyntaxError"), "{source}");
    }
    for source in ["import 'd'", "export const x=1", "{export {}}"] {
        let e = rt.eval(source, "classic").unwrap_err();
        assert!(rt.describe_exception(&e).starts_with("SyntaxError"), "{source}");
    }
    let ids = graph(&mut rt, &[("m","import {x} from 'd'; eq(x,9)"),("d","export const y=1")]);
    let e = rt.link_module(ids[0],None).unwrap_err();
    assert!(rt.describe_exception(&e).starts_with("SyntaxError"));
    let fixed = compile(&mut rt,"fixed","export const x=9");
    rt.set_module_dependency(ids[0],0,fixed);
    run(&mut rt,ids[0]);
}

#[test]
fn deferred_evaluation_keeps_thrown_identity_and_retries_budget_aborts() {
    let mut rt = runtime();
    rt.set_stress_gc(true);
    let ids = graph(&mut rt, &[
        ("main", "import defer * as bad from 'bad'; import defer * as slow from 'slow';
                  globalThis.fail = () => bad.x; globalThis.load = () => slow.x;"),
        ("bad", "log.push('bad'); export const x = 1; throw new Error('module');"),
        ("slow", "if (++attempts === 1) { while (true) {} } export const x = 42;"),
    ]);
    run(&mut rt, ids[0]);
    script(&mut rt, "eq(log.length, 0); var saved, attempts = 0;
        try { fail() } catch (e) { saved = e }
        try { fail(); throw Error('missing throw') } catch (e) { eq(saved, e) }
        eq(saved.message, 'module'); eq(log.join(), 'bad');");
    watch(&mut rt, ids[1]);
    drain(&mut rt);
    script(&mut rt, "eq(state, 'error'); eq(reason, saved)");

    let budget = rt.budget();
    let mut limited = budget;
    limited.ops_remaining = 100;
    rt.set_budget(limited);
    assert_eq!(rt.eval("load()", "retry.js"), Err(JsException::BudgetExceeded));
    rt.set_budget(budget);
    script(&mut rt, "eq(load(), 42); eq(load(), 42); eq(attempts, 2)");
}

#[test]
fn module_fuel_budget_abort_and_recovery() {
    let mut rt = runtime();
    let mut budget = rt.budget();
    budget.ops_remaining = 100;
    rt.set_budget(budget);
    let m = compile(&mut rt,"busy","while(true){}");
    link(&mut rt,m);
    assert_eq!(rt.evaluate_module(m,None),Err(JsException::BudgetExceeded));
    script(&mut rt,"eq(6*7,42)");
}

#[test]
fn stress_gc_modules_namespaces_tla_and_closures() {
    let mut rt = runtime();
    rt.set_stress_gc(true);
    rt.set_module_hooks(Some(HOOKS));
    let ids = graph(&mut rt, &[
        ("a","import * as ns from 'b'; export let x=2; export function inc(){return ++x} export const saved=await ns.make(); eq(import.meta.url,'a');"),
        ("b","import {inc} from 'a'; export async function make(){await 0; return ()=>inc()}"),
    ]);
    link(&mut rt,ids[0]);
    rt.collect_garbage(None);
    watch(&mut rt,ids[0]);
    rt.collect_garbage(None);
    drain(&mut rt);
    expose(&mut rt,ids[0],"ns");
    rt.collect_garbage(None);
    script(&mut rt,"eq(state,'ok'); eq(ns.saved(),3); eq(ns.x,3); eq(ns.saved(),4)");
}

#[test]
fn m6a_p1_cyclic_tla_sibling_abort_guard() {
    // SCC {R, s1, s2} waits on `leaf`; once s1 throws, the cycle root R has
    // failed, so the awakened sibling s2 must not run.
    let mut rt = runtime();
    script(&mut rt, "var go,gate=new Promise(y=>{go=y});");
    let ids = graph(&mut rt, &[
        ("R", "import 's1'; import 's2'; log.push('R')"),
        ("s1", "import 'R'; import 'leaf'; throw 's1 failed'"),
        ("s2", "import 'R'; import 'leaf'; log.push('s2')"),
        ("leaf", "await gate; log.push('leaf')"),
    ]);
    link(&mut rt, ids[0]);
    watch(&mut rt, ids[0]);
    drain(&mut rt);
    script(&mut rt, "eq(log.join(),''); go()");
    drain(&mut rt);
    script(&mut rt, "eq(state,'error'); eq(reason,'s1 failed'); eq(log.join(),'leaf')");
}

#[test]
fn m6a_p2_budget_abort_tla_stale_reaction_ignored() {
    // B suspends in its first run, then a budget overrun resets the graph.
    // The first run's reaction must not settle B's second run.
    let mut rt = runtime();
    script(&mut rt, "var burn=true, runs=0, go, go2, gate=new Promise(y=>{go=y}), gate2=new Promise(y=>{go2=y});");
    let ids = graph(&mut rt, &[
        ("main", "import 'B'; import 'C'; log.push('main')"),
        ("B", "import 'main'; await (runs++ === 0 ? gate : gate2); log.push('B')"),
        ("C", "while (burn) {}"),
    ]);
    link(&mut rt, ids[0]);
    let full = rt.budget();
    let mut small = full;
    small.ops_remaining = 10_000;
    rt.set_budget(small);
    assert_eq!(rt.evaluate_module(ids[0], None), Err(JsException::BudgetExceeded));
    rt.set_budget(full);
    script(&mut rt, "burn=false; eq(runs,1)");
    watch(&mut rt, ids[0]);
    drain(&mut rt);
    script(&mut rt, "eq(runs,2); go()");
    drain(&mut rt);
    script(&mut rt, "eq(log.join(),'B'); eq(state,undefined); go2()");
    drain(&mut rt);
    script(&mut rt, "if (state === 'error') throw reason; eq(state,'ok'); eq(log.join(),'B,B,main')");
}

fn rooting_meta(cx: &mut JsContext, _: ModuleId, obj: ObjId) -> Result<(), JsException> {
    cx.root(JsValue::from_obj(obj));
    Ok(())
}

fn rooting_import(cx: &mut JsContext, _: Option<ModuleId>, spec: &str) -> Result<ObjId, JsException> {
    // Like a host capability: the new promise is rooted while it is built.
    let ctor = JsValue::from_obj(cx.vm.realm.promise_ctor);
    let resolve = cx.get_v(ctor, Atom::RESOLVE)?;
    cx.root(resolve);
    let value = cx.vm.new_string(spec);
    cx.root(value);
    let p = cx.call(resolve, ctor, &[value])?;
    cx.root(p);
    if spec == "bad" { return Err(cx.vm.type_error("loader failed")); }
    Ok(p.as_obj().unwrap())
}

#[test]
fn m6b_p1_dynamic_import_no_temp_roots_leak() {
    let mut rt = runtime();
    rt.set_module_hooks(Some(ModuleHooks { init_import_meta: rooting_meta, dynamic_import: rooting_import }));
    let roots = |rt: &mut JsRuntime| rt.with_context(None, |cx| Ok(cx.vm.temp_roots.len())).unwrap();
    let before = roots(&mut rt);
    script(&mut rt, "for (let i=0;i<20;i++) { import('x').then(v=>log.push(v)); import('bad').catch(e=>log.push(e.name)); }");
    drain(&mut rt);
    assert_eq!(roots(&mut rt), before, "import() leaked temp roots");
    script(&mut rt, "eq(log.length,40); eq(log[0],'x'); eq(log[39],'TypeError')");
    let m = compile(&mut rt, "entry", "import.meta; eq(await import('y'),'y')");
    run(&mut rt, m);
    assert_eq!(roots(&mut rt), before, "import.meta or import() in a module leaked temp roots");
}

#[test]
fn promise_unhandled_and_late_handled_rejection_tracking() {
    let mut rt = runtime();
    rt.set_stress_gc(true);
    script(&mut rt, r#"
        var p1 = Promise.reject(1);
        Promise.reject(2).catch(()=>{});
        var p3 = new Promise((y,n)=>n(3)).then(()=>{});
        (async()=>{ throw 4 })().catch(()=>{});
        (async()=>{ try { await Promise.reject(5) } catch {} })();
        var p6 = Promise.reject(6); var w6 = p6.then(null, ()=>{});
        Promise.reject(7);
    "#);
    assert!(rt.has_pending_rejections());
    drain(&mut rt);
    rt.collect_garbage(None);
    let p1 = rt.get_global("p1").as_obj();
    let p3 = rt.get_global("p3").as_obj();
    let (unhandled, handled) = rt.take_promise_rejections();
    let reasons: Vec<_> = unhandled.iter().map(|&(_, v)| v.as_number().unwrap()).collect();
    assert_eq!(reasons, [1.0, 7.0, 3.0], "unhandled rejections in rejection order");
    assert_eq!(unhandled[0].0, p1.unwrap());
    assert_eq!(unhandled[2].0, p3.unwrap());
    assert!(handled.is_empty());
    assert!(!rt.has_pending_rejections());
    assert_eq!(rt.take_promise_rejections(), (vec![], vec![]), "each rejection is reported once");
    script(&mut rt, "p1.catch(()=>{}); p1.catch(()=>{}); p3.then(null, ()=>{});");
    rt.collect_garbage(None);
    let (unhandled, handled) = rt.take_promise_rejections();
    assert!(unhandled.is_empty());
    let late: Vec<_> = handled.iter().map(|&(p, v)| (Some(p), v.as_number().unwrap())).collect();
    assert_eq!(late, [(p1, 1.0), (p3, 3.0)], "late handlers report rejectionhandled once each");
    script(&mut rt, "Promise.reject(8).catch(()=>{})");
    drain(&mut rt);
    assert_eq!(rt.take_promise_rejections(), (vec![], vec![]));
}

#[test]
fn text_and_bytes_imports_take_a_default_export_module() {
    let mut rt = runtime();
    // One request per specifier and type; `with` may start a line.
    let main = compile(&mut rt, "main", "import text from 'a.txt' with { type: 'text' };
        import bytes from 'a.txt' with { type: 'bytes' };
        import again from 'a.txt' with { type: 'text' };
        import * as ns from 'a.txt'
        with { type: 'text' };
        eq(typeof text, 'string'); eq(text, 'h\\u00E9'); eq(again, text); eq(Object.keys(ns).join(), 'default');
        eq(bytes instanceof Uint8Array, true); eq(bytes.join(), '104,195,169'); eq(bytes.buffer.immutable, true);
        throws(() => { bytes[0] = 1; }, 'TypeError'); eq(bytes[0], 104); throws(() => bytes.buffer.transfer(), 'TypeError');");
    assert_eq!(rt.module_requests(main).iter().map(|s| &**s).collect::<Vec<_>>(), ["a.txt", "a.txt"]);
    assert_eq!(rt.module_request_types(main), [ModuleType::Text, ModuleType::Bytes]);
    let text = rt.text_module("a.txt", "h\u{E9}").unwrap();
    let bytes = rt.bytes_module("a.txt", "h\u{E9}".as_bytes().to_vec()).unwrap();
    rt.set_module_dependency(main, 0, text);
    rt.set_module_dependency(main, 1, bytes);
    run(&mut rt, main);
    // Without a typed import hook, `import()` rejects unsupported attributes with TypeError (ECMA-262 §13.3.10.1).
    script(&mut rt, "import('a.txt', { with: { type: 'text' } }).then(yes, no)");
    drain(&mut rt);
    script(&mut rt, "eq(state, 'error'); eq(reason.name, 'TypeError')");
}

#[test]
fn json_modules_and_request_attributes() {
    let mut rt = runtime();
    rt.set_stress_gc(true);
    let main = compile(
        &mut rt,
        "main",
        "import obj from './data.json' with { type: 'json' };
         import prim from './null.json' with { type: 'json' };
         import arr from './arr.json' with { type: 'json' };
         import dup from './data.json' with { type: 'json' };
         import custom from './extra.js' with { z: '2', a: '1' };
         import custom2 from './extra.js' with { a: '1', z: '2' };
         import * as ns from './data.json' with { type: 'json' };
         eq(obj.ok, true); eq(obj.n, 42); eq(dup, obj); eq(prim, null);
         eq(Array.isArray(arr), true); eq(arr.join(','), 'a,b');
         eq(Object.keys(ns).join(), 'default');
         eq(custom, 7); eq(custom2, 7);",
    );
    assert_eq!(
        rt.module_requests(main).iter().map(|s| &**s).collect::<Vec<_>>(),
        ["./data.json", "./null.json", "./arr.json", "./extra.js"]
    );
    assert_eq!(
        rt.module_request_types(main),
        [ModuleType::Json, ModuleType::Json, ModuleType::Json, ModuleType::JavaScript]
    );
    let attrs: Vec<Vec<(&str, &str)>> = rt
        .module_request_attributes(main)
        .iter()
        .map(|a| a.iter().map(|(k, v)| (&**k, &**v)).collect())
        .collect();
    assert_eq!(
        attrs,
        vec![
            vec![("type", "json")],
            vec![("type", "json")],
            vec![("type", "json")],
            vec![("a", "1"), ("z", "2")],
        ]
    );
    let data_mod = rt.json_module("./data.json", r#"{"ok": true, "n": 42}"#).unwrap();
    let null_mod = rt.json_module("./null.json", "null").unwrap();
    let arr_mod = rt.json_module("./arr.json", r#"["a", "b"]"#).unwrap();
    let extra_mod = compile(&mut rt, "./extra.js", "export default 7;");
    rt.set_module_dependency(main, 0, data_mod);
    rt.set_module_dependency(main, 1, null_mod);
    rt.set_module_dependency(main, 2, arr_mod);
    rt.set_module_dependency(main, 3, extra_mod);
    run(&mut rt, main);
    // Invalid JSON throws SyntaxError per ECMA-262 ParseJSONModule.
    let err = rt.json_module("./bad.json", "{bad}").unwrap_err();
    assert_eq!(rt.exception_error_name(&err).as_deref(), Some("SyntaxError"));
}

#[test]
fn dynamic_import_referrer_through_function_and_indirect_eval_and_attributed_hook() {
    use makepad_js::ImportPhase;
    use std::cell::RefCell;

    thread_local! {
        static LOG: RefCell<Vec<(Option<ModuleId>, String, ImportPhase, Vec<(String, String)>)>> =
            const { RefCell::new(Vec::new()) };
    }
    LOG.with(|l| l.borrow_mut().clear());

    fn attr_hook(
        cx: &mut JsContext<'_>,
        referrer: Option<ModuleId>,
        spec: &str,
        phase: ImportPhase,
        attrs: &[(std::rc::Rc<str>, std::rc::Rc<str>)],
    ) -> Result<ObjId, JsException> {
        let pairs = attrs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        LOG.with(|l| l.borrow_mut().push((referrer, spec.to_string(), phase, pairs)));
        let ns = cx.vm.new_object();
        cx.root(JsValue::from_obj(ns));
        let v = cx.vm.new_string(spec);
        let k = cx.vm.atoms.intern("spec");
        cx.vm.define_value(ns, k, v, PropFlags::DEFAULT);
        let ctor = JsValue::from_obj(cx.vm.realm.promise_ctor);
        let resolve = cx.get_v(ctor, Atom::RESOLVE)?;
        Ok(cx.call(resolve, ctor, &[JsValue::from_obj(ns)])?.as_obj().unwrap())
    }

    let mut rt = runtime();
    rt.set_attributed_import_hook(Some(attr_hook));
    // Classic script helper should NOT inherit a calling module's referrer.
    script(&mut rt, "globalThis.classicImport = () => import('./from-classic.js');");

    let main = compile(
        &mut rt,
        "dir/main.js",
        r#"
        const AsyncFunction = Object.getPrototypeOf(async function(){}).constructor;
        // 1. Direct Function() & AsyncFunction() inherit active module referrer.
        const p1 = Function("return import('./via-fn.js')")();
        const p2 = AsyncFunction("return await import('./via-async-fn.js')")();
        // 2. Nested closure inside Function() inherits active module referrer.
        const p3 = Function("return () => import('./via-nested-fn.js')")()();
        // 3. Indirect eval inherits active module referrer.
        const p4 = (0, eval)("import('./via-indirect-eval.js')");
        // 4. Attributed dynamic import (e.g. CSS module) passes sorted attributes & phase.
        const p5 = import('./style.css', { with: { z: '2', type: 'css', a: '1' } });
        const p6 = import.defer('./lazy.js');
        // 5. Classic script function keeps classic referrer (None).
        const p7 = globalThis.classicImport();
        // 6. Invalid options/attributes still reject with TypeError.
        const p8 = import('./bad.css', { with: { type: 123 } }).then(() => 'ok', e => e.name);
        const p9 = import('./bad2.css', 'not-obj').then(() => 'ok', e => e.name);
        globalThis.res = Promise.all([p1, p2, p3, p4, p5, p6, p7, p8, p9]);
        "#,
    );
    run(&mut rt, main);
    script(
        &mut rt,
        "res.then(xs => { globalThis.summary = xs.map(x => typeof x === 'string' ? x : x.spec).join(','); });",
    );
    drain(&mut rt);
    script(
        &mut rt,
        "eq(summary, './via-fn.js,./via-async-fn.js,./via-nested-fn.js,./via-indirect-eval.js,./style.css,./lazy.js,./from-classic.js,TypeError,TypeError');",
    );

    LOG.with(|l| {
        let log = l.borrow();
        assert_eq!(log.len(), 7);
        assert_eq!(log[0], (Some(main), "./via-fn.js".into(), ImportPhase::Evaluation, vec![]));
        assert_eq!(log[1], (Some(main), "./via-async-fn.js".into(), ImportPhase::Evaluation, vec![]));
        assert_eq!(log[2], (Some(main), "./via-nested-fn.js".into(), ImportPhase::Evaluation, vec![]));
        assert_eq!(log[3], (Some(main), "./via-indirect-eval.js".into(), ImportPhase::Evaluation, vec![]));
        assert_eq!(
            log[4],
            (
                Some(main),
                "./style.css".into(),
                ImportPhase::Evaluation,
                vec![("a".into(), "1".into()), ("type".into(), "css".into()), ("z".into(), "2".into())],
            )
        );
        assert_eq!(log[5], (Some(main), "./lazy.js".into(), ImportPhase::Defer, vec![]));
        assert_eq!(log[6], (None, "./from-classic.js".into(), ImportPhase::Evaluation, vec![]));
    });
}
