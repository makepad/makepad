#![forbid(unsafe_code)]

use makepad_js::{JsBudget, JsException, JsRuntime};

fn runtime() -> JsRuntime {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    rt
}

fn uncaught(rt: &mut JsRuntime, source: &str) -> String {
    let error = rt.eval(source, "s2.js").expect_err(source);
    rt.describe_exception(&error)
}

fn check_case(name: &str, source: &str, expected: &str) {
    let mut rt = runtime();
    let actual = match rt.eval(source, "s2.js") {
        Ok(value) => rt.to_rust_string(value).expect("print result"),
        Err(error) => format!("Uncaught {}", rt.describe_exception(&error)),
    };
    assert_eq!(actual, expected, "{name}: {source}");
}

fn check(cases: &[(&str, &str)]) {
    for (source, expected) in cases {
        check_case("script", source, expected);
    }
}

#[test]
fn nested_temp_roots_restore_the_caller_on_error() {
    let mut rt = runtime();
    rt.with_context(None, |cx| {
        let before = cx.root_mark();
        let outer = cx.with_temp_roots(|cx| {
            let value = cx.vm.new_string("outer temporary");
            cx.root(value);
            let inner = cx.with_temp_roots(|cx| {
                cx.root(value);
                Err::<(), _>(JsException::BudgetExceeded)
            });
            assert_eq!(inner, Err(JsException::BudgetExceeded));
            assert_eq!(cx.root_mark(), before + 1);
            cx.collect_garbage();
            cx.to_string(value)
        })?;
        assert_eq!(&*outer, "outer temporary");
        assert_eq!(cx.root_mark(), before);
        Ok(())
    }).unwrap();
}

#[test]
fn s1_p1_fixforwards_and_rooting_regressions() {
    check(&[
        ("var s = new String('😀x'); [s[0].charCodeAt(0), s[1] === '😀'[1], s[2], Object.keys(s)].join('|')", "55357|true|x|0,1,2"),
        ("var s = Object('abc'); var d = Object.getOwnPropertyDescriptor(s, '1'); [d.value,d.enumerable,d.writable,d.configurable,delete s[1]].join()", "b,true,false,false,false"),
        ("var s = Object('abc'); s[0] = 'z'; Object.defineProperty(s, '0', {value:'a'}); try { Object.defineProperty(s,'1',{configurable:true}); } catch(e) { e.name + ':' + Object.assign({}, s)[0] + Object.keys(s).length }", "TypeError:a3"),
        ("var o = { get x() { return 42 } }; Object.defineProperty(o, 'x', { enumerable: false }); o.x + ':' + Object.keys(o).length", "42:0"),
        ("var f = () => 1; var o = {}; Object.defineProperty(o, 'x', {get:f}); Object.defineProperty(o, 'x', {}); Object.defineProperty(o, 'x', {get:f}); try { Object.defineProperty(o, 'x', { get: undefined }); } catch(e) { e.name + ':' + o.x }", "TypeError:1"),
        ("var a = [1,,3]; Object.preventExtensions(a); a[1] = 9; 1 in a", "false"),
        ("var n = 0; var a = [1,,3]; Object.defineProperty(Array.prototype,'1',{set:function(v){n=v}}); a[1]=7; n", "7"),
        ("var a = [1,2]; Object.freeze(a); a.length = 0; [Object.isFrozen(a),Object.getOwnPropertyDescriptor(a,'length').writable,a.length].join()", "true,false,2"),
        ("var a = [0,1,2,3]; Object.defineProperty(a, '1', {configurable:false}); try {Object.defineProperty(a,'length',{value:0,writable:false})} catch(e){[e.name,a.join(),a.length,Object.getOwnPropertyDescriptor(a,'length').writable].join('|')}", "TypeError|0,1|2|false"),
        ("var a = new Array(1); Object.defineProperty(Array.prototype, '0', {value:7,writable:true}); a.pop()", "7"),
        ("[typeof Function.prototype, Function.prototype() === undefined, Function.prototype.name, Function.prototype.length].join('|')", "function|true||0"),
        ("'use strict'; try {NaN=1} catch(e){e.name}", "TypeError"),
        ("var o=Object.create(null,{get x(){return {get value(){return {n:7}},get writable(){return {}},get set(){return undefined}}}});", "Uncaught TypeError: Invalid property descriptor: both accessor and value or writable"),
        ("var o=Object.create(null,{get x(){return {get value(){return {n:7}},get writable(){return {}}}}}); o.x.n", "7"),
        ("class B {} class C extends B { constructor() { const f=()=>this; super(); return f(); } } new C() instanceof C", "true"),
        ("function F() { this.f = () => () => new.target; } new F().f()() === F", "true"),
        ("class B { m(){return this.n} } class C extends B { m(){this.n=42; return (()=>super.m())()} } new C().m()", "42"),
        ("'use asm'; 'use strict'; try {NaN=0} catch(e){e.name}", "TypeError"),
        ("var v=1; this.t=2; [delete v,delete t,delete absent].join()", "false,true,true"),
        ("var __proto__=1; var a={__proto__}; var b={__proto__(){return 2}}; a.__proto__+b.__proto__()", "3"),
        ("class A{} class B extends A{constructor(){super();return 5}} try {new B()} catch(e){e.name}", "TypeError"),
    ]);
}

#[test]
fn hostile_s2_budgets() {
    let mut rt = runtime();
    rt.collect_garbage(None);
    let mut budget = rt.budget();
    budget.ops_remaining = 800;
    budget.max_heap_bytes = rt.heap_stats().allocated_bytes + 64 * 1024;
    rt.set_budget(budget);
    for source in [
        "(()=>{function* g(){while(true)yield 1}return [...g()]})()",
        "(()=>{function* g(){while(true)yield 1}for(const x of g()){} })()",
        "(()=>{const m=new Map;while(true)m.set({},1)})()",
        "(()=>{const s=new Set;while(true)s.add({})})()",
    ] {
        assert_eq!(rt.eval(source, "limit.js"), Err(JsException::BudgetExceeded), "{source}");
        assert_eq!(rt.eval("6*7", "after.js").unwrap().as_number(), Some(42.0));
    }
    // A block that does not fit is an error of the allocation alone.
    for source in ["new ArrayBuffer(1 << 30)", "new Uint8Array(1 << 28)"] {
        assert_eq!(uncaught(&mut rt, source), "RangeError: Array buffer allocation failed", "{source}");
        assert_eq!(rt.last_budget_limit(), None, "{source}");
    }
    rt.eval("queueMicrotask(function spin(){queueMicrotask(spin)})", "jobs.js").unwrap();
    assert_eq!(rt.run_microtasks(None), Err(JsException::BudgetExceeded));
    assert!(!rt.has_pending_microtasks());
    assert_eq!(rt.eval("6*7", "after.js").unwrap().as_number(), Some(42.0));
    for stress_gc in [true, false] {
        let mut rt = JsRuntime::new();
        rt.set_stress_gc(stress_gc);
        rt.collect_garbage(None);
        let mut budget = rt.budget();
        budget.max_heap_bytes = rt.heap_stats().allocated_bytes + 32 * 1024;
        rt.set_budget(budget);
        let source =
            "var table={}; for(var i=0;i<2048;i++){var key='temporary-property-'+i; table[key]=1; delete table[key];}";
        if stress_gc {
            rt.eval(source, "keys.js").expect("temporary keys are reclaimed at safepoints");
            assert!(rt.heap_stats().allocated_bytes <= budget.max_heap_bytes);
        }
        let retained =
            "(function(){ var table={}; var pad='k'.repeat(512); for(var i=0;i<512;i++){ table[pad+i]=1; } })()";
        assert_eq!(
            rt.eval(retained, "keys.js"),
            Err(JsException::BudgetExceeded),
            "retained keys count against the heap"
        );
        let after = rt.heap_stats().allocated_bytes;
        assert_eq!(
            rt.eval("6 * 7", "after.js").map(|v| v.as_int()),
            Ok(Some(42)),
            "runtime recovers after retained property names exceed its heap budget (live {after}, limit {})",
            budget.max_heap_bytes
        );
    }
}

#[test]
fn for_of_and_iterator_protocol() {
    check(&[
        ("var out = []; for (const x of '😀x') out.push(x); out.join('|')", "😀|x"),
        ("var f=[]; for (let x of [1,2,3]) f.push(()=>x); f.map(g=>g()).join()", "1,2,3"),
        ("var a=[1,2]; var i=a.values(); var x=i.next(); a.push(3); [x.value,i.next().value,i.next().value,i.next().done].join()", "1,2,3,true"),
        ("var a=[2,3]; a.entries().next().value.join(':')+Array.from(a.keys())", "0:20,1"),
        ("function f(){ return Array.from(arguments).join(':') } f(3,4)", "3:4"),
        ("var closed=0; var it={next(){return {done:false,value:4}},return(){closed++;return {}}}; it[Symbol.iterator]=function(){return this}; for(var x of it) break; closed", "1"),
        ("var closed=0; var i=0; var it={next(){return {done:i++>2,value:i}},return(){closed++;return {}}}; it[Symbol.iterator]=function(){return this}; for(var x of it) continue; closed", "0"),
        ("var i={next(){return {value:1}},return(){throw 'close'}}; i[Symbol.iterator]=function(){return this}; try{for(var x of i){throw 'body'}}catch(e){e}", "body"),
        ("var a=[1,2,3]; Array.from(a,(x,i)=>{if(!i)a.length=1;return x}).join()", "1"),
        ("var a=[]; outer: for (var x of [1,2]) for(var y of [3,4]){a.push(x+y);continue outer} a.join()", "4,5"),
    ]);
}

#[test]
fn map_and_set_collections() {
    check(&[
        ("var m=new Map([[NaN,1],[-0,2],['ab',3]]); m.set(0,4); [m.size,m.get(0/0),m.get(+0),m.get('a'+'b')].join()", "3,1,4,3"),
        ("var a={},b={}; var m=new Map([[a,1],[b,2]]); [m.has({}),m.delete(a),m.has(b),m.size].join()", "false,true,true,1"),
        ("var m=new Map([[1,2],[3,4]]); var i=m.keys(); var a=i.next().value; m.delete(3); m.set(1,8); m.set(3,9); [a,i.next().value,i.next().done,m.get(1)].join()", "1,3,true,8"),
        ("var s=new Set([1,2,1,3]); var out=[]; for (const x of s){out.push(x);if(x===1){s.delete(2);s.add(4)}} out.join()", "1,3,4"),
        ("var m=new Map([[1,2],[3,4]]); var out=[]; m.forEach(function(v,k,coll){out.push(k+':'+v); if(k===1){coll.clear();coll.set(7,9)}});out.join()", "1:2,7:9"),
        ("var s=new Set('😀x'); [Array.from(s).join(':'),s.entries().next().value.join('='),s.keys===s.values].join('|')", "😀:x|😀=😀|true"),
        ("var i=new Set([1]).values();i.next();i.next();i.next().done", "true"),
    ]);
}

#[test]
fn weakmap_weakset_gc_ephemeron_fixpoint() {
    check(&[
        ("var key={};var w=new WeakMap([[key,42]]); [w.get(key),w.has(key),w.delete(key),w.has(key),w.has(1)].join()", "42,true,true,false,false"),
        ("var k={};var s=new WeakSet([k]);[s.has(k),s.delete(k),s.has(k)].join()", "true,true,false"),
        ("try{new WeakSet().add(7)}catch(e){e.name}", "TypeError"),
        ("try{new WeakMap().set(null,1)}catch(e){e.name}", "TypeError"),
    ]);
    let mut rt = runtime();
    rt.eval("var w=new WeakMap(),a=null; var v=null;", "weak.js").unwrap();
    rt.collect_garbage(None);
    let baseline = rt.heap_stats().objects;
    rt.eval(
        "(function(){ a={}; var b={},c={n:17}; w.set(b,c); w.set(a,b); var k={}; w.set(k,{back:k}); })()",
        "weak.js",
    )
    .unwrap();
    rt.collect_garbage(None);
    assert_eq!(
        rt.heap_stats().objects,
        baseline + 3,
        "weak value cycles are reclaimed and the three reachable chain members survive"
    );
    assert_eq!(rt.eval("w.get(w.get(a)).n", "weak.js").unwrap().as_int(), Some(17));
    rt.eval("a=null;", "weak.js").unwrap();
    rt.collect_garbage(None);
    assert_eq!(rt.heap_stats().objects, baseline, "dropping the root releases the whole ephemeron chain");
}

#[test]
fn computed_keys_super_elem_and_eval_function() {
    for (name, source, expected) in [
        ("super_in_arrow_and_return_this", "class B{constructor(){this.x=9}}class D extends B{constructor(){(()=>super())();return this}}new D().x", "9"),
        ("super_in_escaped_arrow_shared_this", "let later,read,n=0;class B{constructor(){++n}}class D extends B{constructor(){read=()=>this;later=()=>super();return {}}}new D();let e;try{read()}catch(x){e=x.name}let d=later();try{later()}catch(x){[e,d===read(),d instanceof D,n,x.name].join()}", "ReferenceError,true,true,2,ReferenceError"),
        ("super_in_escaped_arrow_after_throw", "let later;class B{}class D extends B{constructor(){later=()=>eval('super()');throw 1}}class S extends D{}try{new S()}catch(e){}later() instanceof S","true"),
        ("super_in_direct_eval_and_nested_arrows", "class B{constructor(){this.nt=new.target}}class D extends B{constructor(){eval(\"eval('(() => super())()')\");}}class S extends D{}new S().nt===S","true"),
        ("super_in_default_param", "class B{}class D extends B{constructor(a=super()){this.ok=a===this}}class E extends B{constructor(a=()=>super()){a()}}new D().ok&&new E() instanceof E","true"),
        ("super_reentrant_and_nested_arg", "let n=0;class B{constructor(f){++n;if(typeof f==='function')f()}}class D extends B{constructor(){super(()=>super())}}try{new D()}catch(e){[n,e.name].join()}","2,ReferenceError"),
        ("super_reentrant_and_nested_arg", "let n=0;class B{constructor(){++n}}class D extends B{constructor(){super(super())}}try{new D()}catch(e){[n,e.name].join()}","2,ReferenceError"),
        ("super_eval_order_and_set_prototype", "class A{constructor(){this.x=1}}class B{constructor(){this.x=2}}class D extends A{constructor(){super(Object.setPrototypeOf(D,B))}}new D().x","1"),
        ("super_eval_order_and_set_prototype", "let ran=false;class D extends Object{constructor(){super(ran=true)}}Object.setPrototypeOf(D,null);try{new D()}catch(e){[ran,e.name].join()}","true,TypeError"),
        ("super_syntax_errors", "['if(false)super()', 'class B{constructor(){if(false)super()}}','class B{m(){super()}}','class D extends Object{constructor(){function f(){super()}}}'].map(s=>{try{eval(s)}catch(e){return e.name}}).join()","SyntaxError,SyntaxError,SyntaxError,SyntaxError"),
        ("super_syntax_errors", "class D extends Object{constructor(){function f(){return eval('super()')}f()}}try{new D()}catch(e){e.name}", "SyntaxError"),
        ("super_syntax_errors", "[()=>Function('super()'),()=>(0,eval)('super()')].map(f=>{try{f()}catch(e){return e.name}}).join()","SyntaxError,SyntaxError"),
        ("super_in_direct_eval_and_nested_arrows","class B{constructor(){this.nt=new.target}}class D extends B{constructor(){(()=>eval('super()'))()}}class S extends D{}new S().nt===S","true"),
        ("super_in_escaped_arrow_and_double_call","let later,calls=0,fields=0;class B{constructor(){++calls}}class D extends B{x=(++fields,42);constructor(){later=()=>super();return {}}}new D;let d=later();try{later()}catch(e){[d.x,calls,fields,e.name].join()}","42,2,1,ReferenceError"),
    ] { check_case(name, source, expected); }
    check(&[
        ("function f(){var g; { let x=1; g=eval('()=>++x') } { let y=10; return [eval('typeof x'),g(),y] } } f().join()", "undefined,2,10"),
        ("function f(x){return ()=>eval('++x')} var g=f(5); g()+g()", "13"),
        ("function f(){var g=()=>q;eval('var q=3');return g} f()()+':'+typeof q", "3:undefined"),
        ("function f(){'use strict';var x=2;return eval('var q=3; x+q')+':'+typeof q} f()", "5:undefined"),
        ("function f(x){eval('x=3; function g(){return x}'); return g()+x} f(1)", "6"),
        ("function f(){let x=2; return function(){eval('var x=5'); var a=x; delete x;return a+x}} f()()", "7"),
        ("function f(){let a=1; try{eval('eval(\"var a=3\")')}catch(e){return e.name}} f()", "SyntaxError"),
        ("function f(){let x=5;return eval('()=>eval(\"++x\")')} f()()", "6"),
        ("function f(){try{return eval('typeof x')}catch(e){return e.name} let x} f()", "ReferenceError"),
        ("function f(){const x=1;try{eval('x=2')}catch(e){return e.name}} f()", "TypeError"),
        ("function f(eval){return eval(4)} f(x=>x+5)", "9"),
        ("function f(a){return eval('arguments[0]+this.x')} f.call({x:4},3)", "7"),
        ("function C(){this.ok=eval('new.target===C')} new C().ok", "true"),
        ("var x=8;function f(){let x=3; return (0,eval)('x')+eval('x')}f()", "11"),
        ("(0,eval)('let y=9; var z=2'); [typeof y,z,delete z].join()", "undefined,2,true"),
        ("new Function('a','b','return a+b')(2,3)", "5"),
        ("let n=0;let k={toString(){n=n*10+1;return 'x'}};let o={[k]:(n=n*10+2),get ['g'](){return this.x},['m'](){return this.g}};o.m()+':'+n","12:12"),
        ("let s=Symbol();class A {set [s](v){this.n=v} get x(){return this.n} ['m'](){return this.n+1}} class B extends A { f(){super[s]=7;return super.x+super['m']()} static ['s'](){return 1}} new B().f()+B.s()", "16"),
        ("let proto={set x(v){this.n=v}};let obj={__proto__:proto, f(){super.x=5;return this.n}};obj.f()", "5"),
        ("class A {m(){delete super.x}} try{new A().m()}catch(e){e.name}", "ReferenceError"),
        ("try{Function('a) { return 12 } //', 'return 1')}catch(e){e.name}", "SyntaxError"),
    ]);
}

#[test]
fn optional_chaining_nullish_and_logical_assign() {
    check(&[
        ("let n=0;let a=null;[a?.b.c(++n),a?.[++n],delete a?.b.c,n].join()", ",,true,0"),
        ("let x=null;try{(x?.b).c}catch(e){e.name}", "TypeError"),
        ("let o={x:3,m(){return this.x}};[o?.m(),o.m?.(),o?.m?.(),(o?.m)()].join()","3,3,3,3"),
        ("[null??'a',undefined??'b',0??'c',''??'d',(0||2)??4,false?.3:4].join()", "a,b,0,,2,4"),
        ("let n=0;const c=1;c??=++n;let x=0;x&&=++n;x||=7;x??=++n;[c,n,x].join()", "1,0,7"),
        ("let n=0;let x;let o={get k(){n+=10;return x},set k(v){n+=100;x=v}};let k={toString(){++n;return 'k'}};o[k]??=2;o[k]||=3;[n,x].join()", "122,2"),
        ("let n=0;function base(){++n;return o}let o={x:3};base().x&&=5;[n,o.x].join()", "1,5"),
        ("let o={a:{b:1}};[delete o?.a.b,'b' in o.a].join()", "true,false"),
        ("['a||b??c','a??b&&c','a?.b=1','new a?.b()'].map(s=>{try{eval(s)}catch(e){return e.name}}).join()", "SyntaxError,SyntaxError,SyntaxError,SyntaxError"),
    ]);
}

#[test]
fn template_literals_and_tagged_templates() {
    check(&[
        (r#"`a${`b${1+2}`}c`"#, "ab3c"),
        ("`a\r\nb\rc`", "a\nb\nc"),
        (r#"String.raw`a\n${2}\u0041`"#, r#"a\n2\u0041"#),
        (
            r#"let seen;function tag(s){let ok=(!seen||seen===s)&&Object.isFrozen(s)&&Object.isFrozen(s.raw);seen=s;return ok} let a=true;for(let i=0;i<3;i++){a=a&&tag`q${i}`} a"#,
            "true",
        ),
        (r#"function t(s){return [s[0]===undefined,s.raw[0]].join()} t`\uZZZZ`"#, r#"true,\uZZZZ"#),
        (r#"let o={x:2,f(s,v){return this.x+v+s[0]}};o.f`a${3}`"#, "5a"),
        (r#"try{eval('`\\xZZ`')}catch(e){e.name}"#, "SyntaxError"),
        (r#"let o={toString(){return 'yes'},valueOf(){return 2}};`${o}`"#, "yes"),
    ]);
}

#[test]
fn destructuring_arrays_objects_and_rest() {
    check(&[
        ("let [a,,{b:[c=3]},...rest]=[1,2,{b:[]},4,5];[a,c,...rest].join()", "1,3,4,5"),
        ("const [a,b]='😀x';a+b","😀x"),
        ("let [a=5,b=5,c=5,d=5]=[undefined,null,0,''];[a,b,c,d].join()", "5,,0,"),
        ("let n=0,s=Symbol(),o={a:1,b:2,[s]:3};let {[(++n,'a')]:v,...r}=o;[n,v,r.b,r[s],r.a].join()", "1,1,2,3,"),
        ("let a=1,b=2;([a,b]=[b,a]);let o={};({x:o.p}={x:5});a+':'+b+':'+o.p","2:1:5"),
        ("let s=0;for(const [a,{b}] of [[1,{b:2}],[3,{b:4}]])s+=a+b;s","10"),
        ("try{throw {message:'okay'}} catch({message}){message}","okay"),
        ("let log='';let src={[Symbol.iterator](){return {next(){log+='n';return {value:2}},return(){log+='c';return {}}}}};let [v]=src;v+log","2nc"),
        ("let n=0;let src={[Symbol.iterator](){return {next(){++n;return {done:true}},return(){n+=5;return {}}}}};let [v,w,...r]=src;[n,r.length].join()","1,0"),
        ("try {let {...r}=null}catch(e){e.name}", "TypeError"),
        ("try{eval('({a=1})')}catch(e){e.name}", "SyntaxError"),
    ]);
}

#[test]
fn default_params_rest_and_spread() {
    check(&[
        ("function f(a,b=a+1,...r){return [a,b,r.length,r[0]]} f(2,undefined,5).join()+':'+f.length","2,3,1,5:1"),
        ("let x=8;function f(a=()=>x){var x=2;return a()}f()","8"),
        (r#"var q='outer';
            function first(read=eval("var q='param';()=>q")) {
                eval("var q='body'"); return [read(),q].join();
            }
            function second(read=()=>q) {
                eval("var q='body'"); return [read(),q].join();
            }
            [first(),second()].join('|')"#, "param,body|outer,body"),
        ("function f(a=1,b=eval('var a=2')){} try{f()}catch(e){e.name}", "SyntaxError"),
        ("function f(a=eval('function a(){}')){} try{f()}catch(e){e.name}", "SyntaxError"),
        ("function f(a=1,b=eval('a=2')){return a} f()", "2"),
        ("function f(a=eval('a=2')){} try{f()}catch(e){e.name}", "ReferenceError"),
        ("function f(a=eval('var arguments=2')){} try{f()}catch(e){e.name}", "SyntaxError"),
        ("function f(a=1,read=()=>a){eval('var a=7');return [read(),a,delete a,a]} f().join()", "1,7,true,1"),
        ("function f(...xs){eval('var xs=7');return [xs,delete xs,xs.length]} f().join()", "7,true,0"),
        ("let f=(g=eval('var q=4;()=>q'))=>{eval('var q=8');return g()+q};f()", "12"),
        ("const g=function f(a=f){var f=1;return a===g&&f===1};g()", "true"),
        ("function f(a=()=>b,b=4){var b=9;return a()+b}f()","13"),
        ("function f(a=b,b=3){} try{f()}catch(e){e.name}","ReferenceError"),
        ("let f=({x=1},...r)=>x+r.length;let o={m(a,...r){return f(a,...r)}};o.m({},3,5)","3"),
        ("class A {constructor(x,y){this.n=x+y}} class B extends A{constructor(...a){super(...a)}} new B(...[2,5]).n","7"),
        ("function f(a,b,c){return a+b+c} f(1,...[2],3)+':'+[0,...'😀x',,3].join()","6:0,😀,x,,3"),
        ("let s=Symbol();let n=0;let o={get x(){++n;return 5},[s]:7};let r={...null,...o,x:8,...undefined};[n,r.x,r[s]].join()","1,8,7"),
        ("function f(x){return eval(...['++x'])}f(8)","9"),
        ("let f=Function('a=2','...r','return a+r.length');f(undefined,4,5)","4"),
        ("try{eval('function f(a=2){\"use strict\"}')}catch(e){e.name}", "SyntaxError"),
    ]);
}

#[test]
fn es2023_array_object_string_stdlib() {
    check(&[
        ("let a=[1,,[2,[3]],4];[a.flat(2).join(),a.flatMap(x=>[x]).length,a.at(-1)].join('|')","1,2,3,4|3|4"),
        ("let a=[4,,1],b=a.toReversed(),c=a.toSorted(),d=a.toSpliced(1,1,7),e=a.with(-2,9);[b,c,d,e,a,1 in b,1 in a].join('|')","1,,4|1,4,|4,7,1|4,9,1|4,,1|true|false"),
        ("let a=[1,,3,4];a.copyWithin(1,0,3);[a,2 in a,a.findLast(x=>x===1),a.findLastIndex(x=>x===undefined)].join('|')","1,1,,3|false|1|2"),
        ("try{[1].with(1,0)}catch(e){e.name}", "RangeError"),
        ("let s=Symbol();let o=Object.fromEntries([[s,3],['__proto__',8]]);[o[s],o.__proto__,Object.getOwnPropertySymbols(o)[0]===s].join()", "3,8,true"),
        ("let s=Symbol();let o=Object.create(null,{[s]:{value:7,enumerable:true}});let d=Object.getOwnPropertyDescriptors(o);[o[s],d[s].value,d[s].enumerable].join()", "7,7,true"),
        ("let o={};try{Object.defineProperties(o,{x:{value:1},y:{get:4}})}catch(e){}Object.hasOwn(o,'x')","false"),
        ("let s=Symbol();let g=Object.groupBy([1,2,3],x=>x%2?s:'__proto__');[Object.getPrototypeOf(g)===null,g[s],g.__proto__].join('|')","true|1,3|2"),
        ("String.fromCodePoint(65,0x1f600,0xD83D,0xDE00)","A😀😀"),
        ("try{String.fromCodePoint(1.5)}catch(e){e.name}", "RangeError"),
    ]);
}

#[test]
fn date_builtin_and_clock_hook() {
    check(&[
        ("new Date(Date.UTC(2000,1,29,23,59,58,7)).toISOString()", "2000-02-29T23:59:58.007Z"),
        ("new Date(Date.UTC(1900,1,29)).toUTCString()", "Thu, 01 Mar 1900 00:00:00 GMT"),
        ("new Date(-1).toISOString()", "1969-12-31T23:59:59.999Z"),
        ("let d=new Date('2024-02-29');d.setUTCMonth(2,1);[d.getUTCFullYear(),d.getUTCMonth(),d.getUTCDate(),d.getUTCDay()].join()","2024,2,1,5"),
        ("[Date.parse('1970-01-01T02:30:00+02:30'),Date.parse('Thu, 01 Jan 1970 00:00:01 GMT')].join()", "0,1000"),
        ("let d=new Date(NaN);let e;try{d.toISOString()}catch(x){e=x.name} [d.toString(),d.toJSON()===null,e].join()", "Invalid Date,true,RangeError"),
        ("let d=new Date(11);[+d,d+''===d.toString(),Object.prototype.toString.call(d)].join()", "11,true,[object Date]"),
    ]);
    let mut rt = runtime();
    rt.set_clock_hook(Some(Box::new(|| 42.0)));
    rt.set_timezone_offset(90);
    let v=rt.eval("[Date.now(),+new Date(),new Date(0).getTimezoneOffset(),Date.parse('1970-01-01'),Date.parse('1970-01-01T01:30'),new Date(0).getMinutes()].join()", "clock.js").unwrap();
    assert_eq!(rt.to_rust_string(v).unwrap(), "42,42,-90,0,0,30");
}

#[test]
fn arraybuffer_dataview_and_typedarrays() {
    check(&[
        (
            "let widths = { Int8: 1, Uint8: 1, Uint8Clamped: 1, Int16: 2, Uint16: 2,
                 Int32: 4, Uint32: 4, Float32: 4, Float64: 8, BigInt64: 8, BigUint64: 8, Float16: 2 };
             Object.keys(widths).every(kind => {
                 let C = globalThis[kind + 'Array'], a = new C(2), n = widths[kind];
                 let d = new DataView(a.buffer), get = d['get' + kind], set = d['set' + kind];
                 if (C.name !== kind + 'Array' || C.BYTES_PER_ELEMENT !== n || a.BYTES_PER_ELEMENT !== n ||
                     a.byteLength !== n * 2 || Object.prototype.toString.call(a) !== '[object ' + C.name + ']')
                     return false;
                 if (kind === 'Uint8Clamped') return get === undefined && set === undefined;
                 let value = kind.startsWith('Big') ? 42n : 42;
                 set.call(d, n, value);
                 return get.length === 1 && set.length === 2 && get.call(d, n) === value &&
                     get.call(d, 0) === (typeof value === 'bigint' ? 0n : 0);
             })",
            "true",
        ),
        ("var b=new ArrayBuffer(16), d=new DataView(b,2,12); d.setUint16(0,0x1234); d.setInt32(2,-300,true); d.setFloat32(6,0.25); var s=b.slice(2,4); [b.byteLength,d.byteLength,d.byteOffset,d.getUint16(0,true),d.getInt32(2,true),d.getFloat32(6),new Uint8Array(s).join(),ArrayBuffer.isView(d)].join('|')","16|12|2|13330|-300|0.25|18,52|true"),
        ("[Int8Array,Uint8Array,Uint8ClampedArray,Int16Array,Uint16Array,Int32Array,Uint32Array,Float32Array,Float64Array].map(C=>new C([1,-3,259])[1]).join()","-3,253,0,-3,65533,-3,4294967293,-3,-3"),
        ("new Uint8ClampedArray([0.5,1.5,2.5,-5,300]).join()","0,2,2,0,255"),
        ("var a=new Uint32Array([1,2,3,4]);a.set(a.subarray(0,3),1); var b=a.slice(1,3); b[0]=42; new Uint8Array(a.buffer).fill(0,0,4); [a.join(),b.join()].join('|')","0,1,2,3|42,2"),
        ("var a=new Float64Array([NaN,10,2,-0,0]);a.sort(); var s=0; for (const x of a.filter(x=>x>0).map(x=>x*2)){s+=x} [1/a[0],1/a[1],a[4],s,a.reduce((x,y)=>x+(y||0),0)].join()","-Infinity,Infinity,NaN,24,12"),
        ("var a=new Uint8Array(2); Object.getPrototypeOf(a)['-1']=7; a[4]=3; a['-0']=1; a['01']=9; [a[4],a[-1],'-1' in a,'-0' in a,a['01'],Object.keys(a),delete a[0],Object.getOwnPropertyDescriptor(a,'1').configurable].join('|')","||false|false|9|0,1,01|false|true"),
        ("var a=new Uint8Array(1); try{Object.freeze(a)}catch(e){[e.name,Object.isFrozen(a),Object.isExtensible(a)].join()}","TypeError,false,false"),
        ("try{new DataView(new ArrayBuffer(4)).getFloat64(0)}catch(e){e.name}","RangeError"),
    ]);
    for source in ["new ArrayBuffer(1 << 30)", "new Uint8Array(1 << 28)"] {
        let mut rt = runtime();
        rt.set_budget(JsBudget { max_heap_bytes: 256 << 20, ..rt.budget() });
        assert_eq!(uncaught(&mut rt, source), "RangeError: Array buffer allocation failed");
        assert_eq!(rt.last_budget_limit(), None);
        assert_eq!(rt.eval("6*7", "after.js").unwrap().as_number(), Some(42.0));
    }
}

#[test]
fn host_capability_keeps_both_resolvers_rooted_and_settles_once() {
    use makepad_js::JsValue;
    let mut rt = runtime();
    let host = rt.register_native_fn("host", 0, |cx, _, _| {
        let (promise, resolve, reject) = cx.promise_capability()?;
        cx.collect_garbage();
        cx.call(JsValue::from_obj(resolve), JsValue::UNDEFINED, &[JsValue::from_i32(42)])?;
        cx.collect_garbage();
        cx.call(JsValue::from_obj(reject), JsValue::UNDEFINED, &[JsValue::from_i32(7)])?;
        Ok(JsValue::from_obj(promise))
    });
    rt.set_global("host", JsValue::from_obj(host));
    rt.eval("var value; host().then(v => value = v, e => value = e)", "promise.js").unwrap();
    rt.collect_garbage(None);
    rt.run_microtasks(None).unwrap();
    assert_eq!(rt.eval("value", "read.js").unwrap().as_number(), Some(42.0));
}

#[test]
fn promises_and_microtask_ordering() {
    let mut rt = runtime();
    let (host_p, resolve, _) = rt.create_promise();
    rt.set_global("hostPromise", makepad_js::JsValue::from_obj(host_p));
    rt.set_global("hostResolve", makepad_js::JsValue::from_obj(resolve));
    let source = r#"
        var log=[], values={}; queueMicrotask(()=>log.push("first"));
        new Promise((ok,no)=>{log.push("sync");ok(1);no(2)})
          .then(x=>{log.push("a"+x);queueMicrotask(()=>log.push("nested"));return x+1})
          .then(x=>log.push("b"+x));
        Promise.resolve({get then(){log.push("getter");return f=>{log.push("thenable");f(5)}}})
          .then(x=>values.thenable=x);
        new Promise(()=>{throw 7}).finally(()=>Promise.resolve(2)).catch(e=>values.error=e);
        Promise.all([Promise.resolve(2),3]).then(x=>values.all=x.join());
        Promise.allSettled([1, Promise.reject(2)]).then(x=>values.settled=x[0].status+x[0].value+x[1].status+x[1].reason);
        Promise.any([Promise.reject(3),Promise.reject(4)]).catch(e=>values.any=e.name+e.errors.join());
        Promise.race([Promise.resolve(8),9]).then(x=>values.race=x);
        var pair=Promise.withResolvers();pair.promise.catch(e=>values.self=e.name);pair.resolve(pair.promise);
        hostPromise.then(v=>values.host=v);
        var agg=new AggregateError(new Set([1,2]),"msg",{cause:42});
        values.agg=[agg instanceof Error,agg.message,agg.cause,agg.errors.join(),Object.keys(agg)].join("|");
        log.join()
    "#;
    let sync = rt.eval(source, "promise.js").unwrap();
    assert_eq!(&*rt.to_rust_string(sync).unwrap(), "sync,getter");
    rt.call_function(resolve, makepad_js::JsValue::UNDEFINED, &[makepad_js::JsValue::from_i32(42)], None).unwrap();
    rt.collect_garbage(None);
    assert!(rt.has_pending_microtasks());
    assert!(rt.run_microtasks(None).unwrap() > 0);
    assert_eq!(rt.run_microtasks(None), Ok(0));
    let value=rt.eval("JSON.stringify([log,values.thenable,values.error,values.all,values.settled,values.any,values.race,values.self,values.host,values.agg])","read.js").unwrap();
    assert_eq!(
        &*rt.to_rust_string(value).unwrap(),
        r#"[["sync","getter","first","a1","thenable","nested","b2"],5,7,"2,3","fulfilled1rejected2","AggregateError3,4",8,"TypeError",42,"true|msg|42|1,2|"]"#
    );
    let mut budget = rt.budget();
    budget.ops_remaining = 200;
    rt.set_budget(budget);
    rt.eval("function again(){queueMicrotask(again)} again()", "loop.js").unwrap();
    assert_eq!(rt.run_microtasks(None), Err(JsException::BudgetExceeded));
    assert!(!rt.has_pending_microtasks());
    assert_eq!(rt.eval("6*7", "after.js").unwrap().as_number(), Some(42.0));
}

#[test]
fn decorator_order_and_auto_accessor_pairs() {
    check(&[
        (
            "let log = [];
             function mark(label) {
                 log.push(label);
                 return (_, ctx) => { log.push(label + ':' + ctx.kind) };
             }
             @mark('C') class C {
                 @mark('a') @mark('b') method() { return this.#x }
                 @mark('x') accessor #x = 4;
                 @mark('f') field = 1;
             }
             log.push(new C().method());
             log.join()",
            "C,a,b,b:method,a:method,x,x:accessor,f,f:field,C:class,4",
        ),
        (
            "let seen = [];
             function wrap({get, set}) {
                 return {
                     get get() { seen.push('get'); return function() { return get.call(this) + 1 } },
                     get set() { seen.push('set'); return set },
                     get init() { seen.push('init'); return v => v * 2 }
                 }
             }
             class C {
                 @wrap accessor ['value'] = 3;
                 accessor other = 4;
                 static accessor count = 5;
             }
             let item = new C();
             seen.push(item.value, item.other, C.count);
             item.value = 12;
             seen.push(item.value);
             seen.join()",
            "get,set,init,7,4,5,13",
        ),
        (
            "class C {
                 accessor
                 plain = 1;
                 get = 2;
                 set = 3;
                 static = 4;
                 static accessor #n = 5;
                 static next() { return ++this.#n }
             }
             let item = new C();
             [Object.keys(item).join(), item.plain, item.get, item.set, item.static, C.next()].join('|')",
            "accessor,plain,get,set,static|1|2|3|4|6",
        ),
        (
            "['accessor x() {}', 'accessor constructor', 'get x = 1', 'static prototype = 1',
              'accessor #x; #x', 'get #x() {} static set #x(v) {}'].map(field => {
                 try { eval('class Invalid {' + field + '}'); return 'accepted' }
                 catch (e) { return e.name }
             }).join()",
            "SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError",
        ),
        (
            "function invalid() { return { set: 17 } }
             class C { @invalid accessor field }",
            "Uncaught TypeError: Accessor decorator set must be a function",
        ),
    ]);
}

#[test]
fn classes_fields_static_blocks_and_private() {
    check(&[
        ("class C { #p=21; x=eval('this.#p*2'); static { this.y=eval('1+1'); } } [new C().x,C.y].join()", "42,2"),
        ("class C{x=()=>eval('typeof arguments')}try{new C().x()}catch(e){e.name}", "SyntaxError"),
        ("class C{x=function(){return arguments[0]};static{this.x=(()=>4)()}}new C().x(3)+C.x", "7"),
    ]);
    check(&[
        ("class B{constructor(o){return o}}class D extends B{#m(){return this}get(){return this.#m}}let o={};new D(o);Object.freeze(o);let another=new D({});try{new D(o)}catch(e){[e.name,D.prototype.get.call(o)===D.prototype.get.call(another)].join()}", "TypeError,true"),
        ("let make=()=>class{#x=1;read(o){return o.#x}};let A=make(),B=make();try{new A().read(new B())}catch(e){e.name}", "TypeError"),
        ("let log=[];class B{b=log.push('base');constructor(x=this.b){log.push(x)}}class D extends B{d=log.push('derived');constructor(){super();log.push(this.d)}}new D();log.join()","base,1,derived,3"),
        ("let log=[];class C{[log.push('k')]=2;static [log.push('s')]=log.push('f');[log.push('m')](){}static{var x=2;log.push(this===C,x)}static z=log.push('z');static{log.push(typeof x)}}[new C()[1],log].join('|')","2|k,s,m,f,true,2,z,undefined"),
        ("class C{first=this.#inc(); #inc(){return 3} #x=4; get #v(){return this.#x} set #v(v){this.#x=v} m(){this.#v+=this.first;return this.#x++} read(t){return t?.#x} has(o){return #x in o}}let c=Object.freeze(new C);[c.m(),c.read(c),c.read(null),c.has(c),c.has({}),Object.keys(c),Object.getOwnPropertyNames(c),Object.getOwnPropertySymbols(c).length,JSON.stringify(c)].join('|')","7|8||true|false|first|first|0|{\"first\":3}"),
        ("class C{static #s=4;static read(){return this.#s}}class D extends C{}try{D.read()}catch(e){[C.read(),e.name].join()}","4,TypeError"),
        ("class C{#x;test(o){return #x in o}read(o){return o.#x}}let c=new C;[()=>c.test(3),()=>c.read({})].map(f=>{try{f()}catch(e){return e.name}}).join()","TypeError,TypeError"),
        ("let later,n=0,fields=0;class B{constructor(){++n}}class D extends B{x=(++fields,42);constructor(){later=()=>eval('super()');return {}}}new D;let d=later();try{later()}catch(e){[d.x,n,fields,e.name].join()}","42,2,1,ReferenceError"),
        ("class B{}class D extends B{x=2;y=(()=>{throw 1})();constructor(){try{super()}catch(e){this.after=this.x+e}}}new D().after","3"),
        ("class B{get n(){return 3}static q(){return 4}}class D extends B{x=super.n;static{this.x=super.q()}}new D().x+D.x","7"),
        ("['class A{x=super()}','class A extends Object{x=()=>super()}','class A{#x;f(){delete this.#x}}','class A{f(){return this.#q}}','class A{#x;#x}'].map(s=>{try{eval(s)}catch(e){return e.name}}).join()","SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError"),
    ]);
}

#[test]
fn generators_yield_and_try_finally() {
    check(&[
        ("function* outer(){const fn=(x=yield 1)=>x}","Uncaught SyntaxError: yield outside a generator body (s2.js:1)"),
        ("async function outer(){const fn=(x=await 1)=>x}","Uncaught SyntaxError: await outside an async function body (s2.js:1)"),
        ("let closed=0;function* g(){yield* {[Symbol.iterator](){return {next(){return {value:1,done:false}},return(){++closed;return {done:true}}}}}}let i=g();i.next();try{i.throw(8)}catch(e){[e.name,closed,i.next().done].join()}","TypeError,1,true"),
        ("function* g(){return yield* {[Symbol.iterator](){return {next(){return {value:1,done:false}}}}}}let i=g();i.next();[i.return(8).value,i.next().done].join()","8,true"),
        ("let log=[];function* g(x=(log.push('param'),1)){log.push('body')}let i=g();try{i.throw(3)}catch(e){[log,e,i.next().done].join('|')}","param|3|true"),
        ("let n=0;function* g(x=++n){n+=2;let y=yield x;return y+1}let it=g();let before=n;[before,it.next(99).value,n,it.next(4).value,it.next().done].join()","1,1,3,5,true"),
        ("function* g(){try{yield 1}finally{yield 2}}let i=g();[i.next().value,i.return(7).value,JSON.stringify(i.next()),i.return(8).value].join('|')","1|2|{\"value\":7,\"done\":true}|8"),
        ("let inc;function* g(){let x=2,y=3;inc=()=>{x++;y+=2};try{yield x;yield y}catch(e){yield x+e}return y}let i=g();[i.next().value,(inc(),i.next().value),i.throw(4).value,i.next().value].join()","2,5,7,5"),
        ("function* leaf(){try{yield 1}catch(e){yield e}finally{yield 3}return 4}function* root(){yield* '😀';return yield* leaf()}let i=root();[i.next().value,i.next().value,i.throw(2).value,i.return(7).value,i.next().value].join()","😀,1,2,3,7"),
        ("let done=0;function* gen(){try{yield* [1,2]}finally{done++}}let [first]=gen();[first,done].join()","1,1"),
        ("let a;function* g(){try{a.next()}catch(e){yield e.name}}a=g();a.next().value","TypeError"),
        ("let count=0;function* g(a=(()=>{throw 1})()){count++}try{g()}catch(e){[e,count].join()}","1,0"),
        ("let it={get value(){throw 1},done:false};function* g(){yield* {[Symbol.iterator](){return {next(){return it}}}}}g().next()===it","true"),
        ("function* g(){yield 1}let i=g();[Object.getPrototypeOf(i)===g.prototype,Object.hasOwn(g.prototype,'constructor'),i.return(2).done,i.next().done].join()","true,false,true,true"),
    ]);
    let mut rt = runtime();
    let depth = 18;
    let source = format!(
        "function* g(){{let n=0;{}yield 1;{}return n}}let i=g();i.next();i.next().value",
        "try{".repeat(depth),
        "}finally{++n}".repeat(depth)
    );
    let mut atoms = makepad_js::atom::AtomTable::new();
    let mut heap = makepad_js::gc::GcHeap::new();
    heap.lazy_functions = false;
    let filename = heap.alloc_string("finally.js".into());
    let (ast, script) = makepad_js::parser::parse_script_with_lazy(&source, &mut atoms, false).unwrap();
    let script = makepad_js::compiler::compile_script(&ast, script, &atoms, &mut heap, filename).unwrap();
    let generator = heap.func(heap.func(script).children[0]);
    use makepad_js::reg_bytecode::{inc_dec, insns, Opcode};
    assert_eq!(
        insns(&generator.ops).filter(|(_, i)| i.op == Opcode::IncDec && i.c == inc_dec::INC as u32).count(),
        depth,
        "each nested finally body has exactly one copy in the bytecode"
    );
    assert_eq!(rt.eval(&source, "finally.js").unwrap().as_number(), Some(depth as f64));
}

#[test]
fn async_await_and_async_generators() {
    let mut rt = runtime();
    let source = r#"
        let log=[],out={};
        async function job(n){log.push('a'+n);await 0;log.push('b'+n);return n}
        job(1);job(2);
        let arrow=async (x=2)=>await x+1, ob={async f(x){return await arrow(x)}};
        ob.f(7).then(x=>out.arrow=x);
        async function bad(x=(()=>{throw 8})()){} bad().catch(e=>out.param=e);
        async function read(){try{await {get then(){throw 6}}}catch(e){out.bad=e}}
        read();
        async function* g(){try{yield Promise.resolve(1);yield Promise.reject(2)}catch(e){yield e}finally{yield 3}return Promise.resolve(4)}
        async function collect(){let a=[];for await(const x of g()){a.push(x)}for await(const x of [Promise.resolve(5),6])a.push(x);return a}
        collect().then(a=>out.items=a.join(),e=>out.items=e.name+e.message);
        let i=g();Promise.all([i.next(),i.next(),i.return(Promise.resolve(9)),i.next()]).then(a=>out.queue=a.map(x=>x.value+':'+x.done).join());
        let early=g();Promise.all([early.return(Promise.resolve(7)),early.next()]).then(a=>out.start=a[0].value+':'+a[1].done);
        async function* broken(x=(()=>{throw 3})()){}try{broken()}catch(e){out.sync=e}
        let saved=0;
        async function* catchReturn() {
            try {yield 1} catch(e) {yield e} finally {saved++}
        }
        let catcher=catchReturn();
        Promise.all([catcher.next(),catcher.return(Promise.reject(5)),catcher.next()]).then(a=>out.caught=[a[1].value,a[2].done,saved].join());
        async function* delegate(){return yield* [Promise.resolve(2),3]}
        (async()=>{let a=[];for await(const x of delegate())a.push(x);out.delegate=a.join()})();
        let seq=0;async function close(){try{for await(const x of {[Symbol.asyncIterator](){return {next(){return {value:1,done:false}},async return(){await 0;seq++;throw 7}}}}){throw 8}}catch(e){return [seq,e].join()}}close().then(x=>out.closed=x);
        log.join()
    "#;
    let v = rt.eval(source, "async.js").unwrap();
    assert_eq!(&*rt.to_rust_string(v).unwrap(), "a1,a2");
    rt.collect_garbage(None);
    rt.run_microtasks(None).unwrap();
    let v=rt.eval("JSON.stringify([log,out.arrow,out.param,out.bad,out.items,out.queue,out.start,out.sync,out.closed,out.caught,out.delegate])","read.js").unwrap();
    assert_eq!(
        &*rt.to_rust_string(v).unwrap(),
        r#"[["a1","a2","b1","b2"],8,8,6,"1,2,3,5,6","1:false,2:false,3:false,9:true","7:true",3,"1,8","5,true,1","2,3"]"#
    );
}

#[test]
fn real_world_preact_todomvc_workload() {
    let mut rt = runtime();
    rt.eval("var resultText = null", "setup.js").unwrap();
    rt.collect_garbage(None);
    let baseline = rt.heap_stats();
    let source = r#"
        (async () => {
            const h = (type, props, ...children) => ({
                type,
                key: props?.key ?? null,
                props: props ?? {},
                children: children.flat()
            });

            class TodoStore {
                #next = 1;
                #todos = new Map();
                #subscribers = new Set();
                #scheduled = false;

                subscribe(listener) {
                    this.#subscribers.add(listener);
                    return () => this.#subscribers.delete(listener);
                }

                #notify() {
                    if (this.#scheduled) return;
                    this.#scheduled = true;
                    queueMicrotask(() => {
                        this.#scheduled = false;
                        for (const listener of this.#subscribers) listener(this.snapshot());
                    });
                }

                add(title) {
                    const id = this.#next++;
                    this.#todos.set(id, { id, title, done: false });
                    this.#notify();
                    return id;
                }

                update(id, changes) {
                    const old = this.#todos.get(id);
                    if (old) this.#todos.set(id, { ...old, ...changes });
                    this.#notify();
                }

                clearCompleted() {
                    for (const [id, todo] of this.#todos) {
                        if (todo.done) this.#todos.delete(id);
                    }
                    this.#notify();
                }

                snapshot() {
                    return [...this.#todos.values()];
                }
            }

            function row({ id, title, done }) {
                return h('li', { key: id, class: done ? 'completed' : '' },
                    h('label', {}, title),
                    h('input', { checked: done }));
            }

            function view(todos) {
                const remaining = todos.filter(todo => !todo.done).length;
                return h('section', {},
                    h('ul', { key: 'list' }, todos.map(row)),
                    h('footer', { key: 'count' }, `${remaining} items left`));
            }

            function diff(before, after, path = 'root') {
                const changes = [];
                if (typeof after === 'string') {
                    if (before !== after) changes.push(`text ${path}=${after}`);
                    return changes;
                }
                if (!before || before.type !== after.type) return [`insert ${path}`];
                for (const [key, value] of Object.entries(after.props)) {
                    if (before.props[key] !== value) changes.push(`attr ${path}.${key}=${value}`);
                }
                const old = new Map();
                before.children.forEach((child, i) => old.set(child?.key ?? i, child));
                after.children.forEach((child, i) => {
                    const key = child?.key ?? i;
                    changes.push(...diff(old.get(key), child, `${path}/${key}`));
                    old.delete(key);
                });
                for (const key of old.keys()) changes.push(`remove ${path}/${key}`);
                return changes;
            }

            const store = new TodoStore();
            let tree = view([]);
            let renders = 0;
            const patches = [];
            const unsubscribe = store.subscribe(todos => {
                const next = view(todos);
                patches.push(...diff(tree, next));
                tree = next;
                renders++;
            });

            const a = store.add('draft');
            const b = store.add('review');
            await Promise.resolve();
            store.update(a, { done: true });
            store.update(b, { title: 'ship' });
            await Promise.resolve();
            store.clearCompleted();
            await Promise.resolve();
            unsubscribe();
            store.add('offline');
            await Promise.resolve();
            const [list, count] = tree.children;
            return [renders, list.children[0].children[0].children[0], count.children[0], patches];
        })().then(summary => { resultText = JSON.stringify(summary) })
    "#;
    rt.eval(source, "todos.js").unwrap();
    rt.run_microtasks(None).unwrap();
    let text = rt.get_global("resultText");
    assert_eq!(
        &*rt.to_rust_string(text).unwrap(),
        r#"[3,"ship","1 items left",["insert root/list/1","insert root/list/2","text root/count/0=2 items left","attr root/list/1.class=completed","attr root/list/1/1.checked=true","text root/list/2/0/0=ship","text root/count/0=1 items left","remove root/list/1"]]"#
    );
    rt.set_global("resultText", makepad_js::JsValue::NULL);
    rt.collect_garbage(None);
    assert!(!rt.has_pending_microtasks());
    let after = rt.heap_stats();
    assert_eq!(after.upvalues, baseline.upvalues, "subscriptions and async continuations release captured bindings");
    assert_eq!(after.strings, baseline.strings, "rendered labels and templates are reclaimed");
    // The shape and IC tables are engine caches that outlive the workload
    // (a lookup map built on a built-in prototype's shape, say); every other
    // byte returns, and so does every shape the workload made.
    assert_eq!(
        after.allocated_bytes - after.table_bytes,
        baseline.allocated_bytes - baseline.table_bytes,
        "the completed workload returns to its live heap budget"
    );
    assert!(
        after.table_bytes <= baseline.table_bytes + 4096,
        "table bytes grew unreasonably ({} -> {})",
        baseline.table_bytes,
        after.table_bytes
    );
    assert!(after.shapes <= baseline.shapes, "the workload's shapes are reclaimed ({} live, {} before)", after.shapes, baseline.shapes);
    assert_eq!(after.objects, baseline.objects, "store, listeners, promises and virtual nodes are reclaimed");
    assert_eq!(after.functions, baseline.functions, "workload bytecode is reclaimed");
}

#[test]
fn browser_host_checkpoint_and_buffer_views() {
    use makepad_js::{GcTracer, HostClassId, HostTraceHook, JsValue};
    #[derive(Default)]
    struct Host(Vec<String>);
    impl HostTraceHook for Host {
        fn mark_host_roots(&mut self, _: &mut GcTracer<'_>) {}
        fn trace_host_object(&mut self, _: HostClassId, _: u64, _: &mut GcTracer<'_>) {}
        fn finalize_host_object(&mut self, _: HostClassId, _: u64) {}
        fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> { Some(self) }
    }
    let mut rt = runtime();
    let mut host = Host::default();
    rt.eval_with_host("this.name = 1; var taken = 2", "first", &mut host).unwrap();
    assert!(rt.eval_with_host("let fresh; let taken", "conflict", &mut host).is_err());
    let v = rt.eval_with_host("let fresh = 4; const name = 3; fresh + name + this.name", "next", &mut host).unwrap();
    assert_eq!(v.as_number(), Some(8.0));
    assert!(rt.last_ops_used() > 0);
    assert!(rt.eval_with_host("let =", "syntax", &mut host).is_err());
    assert_eq!(rt.last_ops_used(), 0);

    let schedule = "queueMicrotask(() => { throw { message: 'caught' } }); Promise.resolve(7).then(v => this.r = v)";
    rt.eval_with_host(schedule, "schedule", &mut host).unwrap();
    let count = rt.run_microtasks_bounded(2, Some(&mut host), |cx, err| {
        cx.collect_garbage();
        let key = cx.vm.atoms.intern("message");
        let value = cx.get_prop(err.as_obj().unwrap(), key, err)?;
        let message = cx.to_string(value)?.to_string();
        cx.host.as_deref_mut().unwrap().as_any_mut().unwrap().downcast_mut::<Host>().unwrap().0.push(message);
        Ok(())
    }).unwrap();
    assert_eq!(count, 2);
    assert_eq!(host.0, ["caught"]);
    assert_eq!(rt.eval_with_host("r", "read", &mut host).unwrap().as_number(), Some(7.0));
    for cap in [0, 1] {
        rt.eval_with_host(schedule, "schedule", &mut host).unwrap();
        assert_eq!(rt.run_microtasks_bounded(cap, Some(&mut host), |_, _| Ok(())), Err(JsException::BudgetExceeded));
        assert!(!rt.has_pending_microtasks());
    }
    rt.eval_with_host(schedule, "schedule", &mut host).unwrap();
    assert!(matches!(rt.run_microtasks_bounded(2, Some(&mut host), |_, e| Err(JsException::Thrown(e))), Err(JsException::Thrown(_))));
    assert!(rt.has_pending_microtasks());
    rt.clear_microtasks();
    assert_eq!(rt.run_microtasks_bounded(0, Some(&mut host), |_, _| unreachable!()), Ok(0));

    let b = rt.with_context(Some(&mut host), |cx| {
        let view = cx.vm.new_uint8_array(vec![3, 5]);
        assert_eq!(cx.vm.as_bytes_view(JsValue::from_obj(view)), Some(&[3, 5][..]));
        Ok(cx.vm.new_array_buffer(vec![1, 2, 3, 4]))
    }).unwrap();
    rt.set_global("buf", JsValue::from_obj(b));
    let subview = rt.eval_with_host("new DataView(buf, 1, 2)", "view", &mut host).unwrap();
    rt.with_context(Some(&mut host), |cx| {
        assert_eq!(cx.vm.as_bytes_view(subview), Some(&[2, 3][..]));
        assert_eq!(cx.vm.as_bytes_view(JsValue::UNDEFINED), None);
        assert!(cx.vm.mark_array_buffer_detached(b));
        assert_eq!(cx.vm.as_bytes_view(subview), None);
        Ok(())
    }).unwrap();
}
