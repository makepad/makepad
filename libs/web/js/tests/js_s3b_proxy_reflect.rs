#![forbid(unsafe_code)]

use makepad_js::{regexp, JsRuntime, ObjectKind};

const ASSERTIONS: &str = r#"
    function eq(actual, expected) {
        if (!Object.is(actual, expected)) throw new Error("expected " + String(expected) + ", got " + String(actual));
    }
    function throws(f, name = "TypeError") {
        try { f(); } catch (e) { eq(e.name, name); return e; }
        throw new Error("expected " + name);
    }
"#;

fn eval(rt: &mut JsRuntime, source: &str) {
    rt.eval(source, "s3b.js").unwrap_or_else(|e| panic!("{}", rt.describe_exception(&e)));
}

fn run(source: &str) {
    let mut rt = JsRuntime::new();
    eval(&mut rt, ASSERTIONS);
    eval(&mut rt, source);
}

#[test]
fn proxy_constructor_errors_and_revocable_semantics() {
    run(r#"
        eq("prototype" in Proxy, false); eq(Proxy.length, 2); eq(Proxy.revocable.length, 2);
        throws(() => Proxy({}, {})); throws(() => new Proxy(null, {})); throws(() => Proxy.revocable({}, 1));
        const obj = Proxy.revocable({}, {}), fn = Proxy.revocable(function(){}, {});
        eq(Object.keys(obj).join(), "proxy,revoke"); eq(obj.revoke.name, ""); eq(obj.revoke.length, 0);
        throws(() => new obj.revoke());
        obj.revoke(); eq(obj.revoke(), undefined); fn.revoke();
        eq(typeof obj.proxy, "object"); eq(typeof fn.proxy, "function");
        const p = obj.proxy;
        for (const f of [() => p.x, () => p.x = 1, () => "x" in p, () => delete p.x,
            () => Object.keys(p), () => Object.defineProperty(p, "x", {}), () => Object.getOwnPropertyDescriptor(p, "x"),
            () => Object.getPrototypeOf(p), () => Object.setPrototypeOf(p, null), () => Object.isExtensible(p),
            () => Object.preventExtensions(p), () => fn.proxy(), () => new fn.proxy()]) throws(f);
    "#);
}

#[test]
fn proxy_get_set_has_delete_and_dynamic_uninterned_keys() {
    run(r#"
        const log = [], handler = {
            get(t,k,r) { eq(this, handler); log.push(k); return r; },
            set(t,k,v,r) { log.push(k,v); return r === child; },
            has(t,k) { log.push(k); return true; }, deleteProperty(t,k) { log.push(k); return false; }
        };
        const p = new Proxy({}, handler), child = Object.create(p);
        eq(p["dyn_" + 99], p); eq(child.inherited, child); child.write = 8; p.write = 9;
        eq("dyn_has_" + 99 in p, true); eq(delete p["dyn_del_" + 99], false);
        throws(function(){ "use strict"; p.no = 1; });
        throws(function(){ "use strict"; delete p.no; });
        eq(log.join(), "dyn_99,inherited,write,8,write,9,dyn_has_99,dyn_del_99,no,1,no");
        throws(() => new Proxy({}, {get:7}).x);
    "#);
}

#[test]
fn proxy_define_get_own_prop_and_own_keys() {
    run(r#"
        const sym = Symbol("s"), h = {
            ownKeys() { return ["v", "ghost", sym]; }, has() { throw new Error("unexpected has"); },
            getOwnPropertyDescriptor(t,k) { if (k !== "ghost") return {value:7, enumerable:true, configurable:true}; },
            get(t,k) { return k === sym ? 8 : 7; },
            defineProperty(t,k,d) { eq(Object.keys(d).join(), "value"); return d.value === 4; }
        }, p = new Proxy({}, h);
        eq(Reflect.defineProperty(p,"v",{value:4}),true);
        eq(Object.keys(p).join(),"v"); eq(Object.values(p).join(),"7"); eq(Object.entries(p).join(),"v,7");
        eq(Object.getOwnPropertyNames(p).join(),"v,ghost"); eq(Object.getOwnPropertySymbols(p)[0],sym);
        const ds = Object.getOwnPropertyDescriptors(p);
        eq(Object.hasOwn(ds,"ghost"),false); eq(ds[sym].value,7); eq(ds.v.writable,false);
        eq(Object.assign({},p)[sym],8); eq(({...p}).v,7);
        let keys = ""; for (let k in p) keys += k; eq(keys,"v");
        eq(Object.hasOwn(p,"v"),true); eq(Object.prototype.propertyIsEnumerable.call(p,"v"),true);
    "#);
}

#[test]
fn proxy_prototype_and_extensibility_traps() {
    run(r#"
        function C() {}
        const t = {}, calls = [];
        const p = new Proxy(t, {
            getPrototypeOf(o) { calls.push("get"); return Reflect.getPrototypeOf(o); },
            setPrototypeOf(o,v) { calls.push("set"); return Reflect.setPrototypeOf(o,v); },
            isExtensible(o) { calls.push("ext"); return Reflect.isExtensible(o); },
            preventExtensions(o) { calls.push("prevent"); return Reflect.preventExtensions(o); }
        });
        p.__proto__ = C.prototype;
        eq(p.__proto__, C.prototype); eq(p instanceof C,true); eq(C.prototype.isPrototypeOf(p),true);
        eq(Object.setPrototypeOf(p,null),p); eq(Reflect.getPrototypeOf(p),null); eq(Object.isExtensible(p),true);
        eq(Object.preventExtensions(p),p); eq(Reflect.isExtensible(p),false); eq(Reflect.setPrototypeOf(p,{}),false);
        eq(calls.includes("prevent"),true);
        for (let mode of ["seal","freeze"]) {
            let raw = {x:1}, q = new Proxy(raw,{});
            eq(Object[mode](q),q); eq(Object.isSealed(q),true); eq(Object.isFrozen(q),mode === "freeze");
            eq(Object.getOwnPropertyDescriptor(raw,"x").writable,mode === "seal");
        }
        let ordinary = {}, exotic = new Proxy({}, {getPrototypeOf(){ throw new Error("cycle check invoked trap"); }});
        eq(Reflect.setPrototypeOf(ordinary,exotic),true);
    "#);
}

#[test]
fn proxy_apply_construct_bind_and_class_extends() {
    run(r#"
        function C(a,b) { this.n = a + (b || 0); }
        const custom = Object.create(Function.prototype), observed = [];
        const p = new Proxy(C, {
            apply(t,r,a) { return r.n + a[0] + a[1]; },
            construct(t,a,nt) { observed.push(nt); return Reflect.construct(t,a,nt); },
            getPrototypeOf() { return custom; }
        });
        globalThis.n=1;
        const f = new Proxy(function(){}, {apply(t,r,a){ return a.join(); }});
        eq(f(1,2),"1,2"); eq(p.call({n:3},1,2),6); eq(p.apply({n:2},[4,5]),11);
        const bound = p.bind({n:5},6); eq(bound(7),18); eq(Object.getPrototypeOf(bound),custom);
        const accepts = new Proxy(C,{get(t,k,r){
            if(k===Symbol.hasInstance)return x=>x===7;
            return Reflect.get(t,k,r);
        }}).bind(null);
        eq(7 instanceof accepts,true); eq(8 instanceof accepts,false);
        eq(new p(1,2).n,3); eq(observed[0],p);
        class Sub extends p { constructor() { super(1); } }
        const sub = new Sub(); eq(sub.n,1); eq(sub instanceof Sub,true); eq(observed[1],Sub);
        let field;
        const parent = new Proxy(C,{construct(){ return new Proxy({}, {defineProperty(t,k,d){ field=k+d.value; return true; }}); }});
        class Fields extends parent { x = 7; } new Fields(); eq(field,"x7");
        throws(() => new (new Proxy(C,{construct(){return 1;}}))());
        const obj = new Proxy({},{}), arrow = new Proxy(() => 1,{});
        throws(() => obj()); throws(() => new arrow());
    "#);
}

#[test]
fn proxy_forwarding_without_traps_and_receiver_define_property() {
    run(r#"
        let receiver, t={get x(){return this;},set x(v){receiver=this;}}, p = new Proxy(t,{});
        eq(p.x,p); p.x=5; eq(receiver,p); eq("x" in p,true);
        eq(Reflect.defineProperty(p,"y",{value:1,configurable:true}),true);
        eq(Reflect.getOwnPropertyDescriptor(p,"y").value,1); eq(Reflect.ownKeys(p).join(),"x,y"); eq(delete p.y,true);
        eq(Reflect.setPrototypeOf(p,null),true); eq(Reflect.getPrototypeOf(p),null);
        eq(Reflect.preventExtensions(p),true); eq(Reflect.isExtensible(p),false);
        function F(x){if(new.target) this.x=x; else return x;}
        const fn = new Proxy(F,{}); eq(fn(4),4); eq(new fn(7).x,7);
        let hlog = [], q = new Proxy({},{
            getOwnPropertyDescriptor(t,k){hlog.push("own"); return Reflect.getOwnPropertyDescriptor(t,k);},
            defineProperty(t,k,d){hlog.push(Object.keys(d).join("+")); return Reflect.defineProperty(t,k,d);}
        });
        q.newKey=4; q.newKey=5;
        eq(q.newKey,5); eq(hlog.join(),"own,value+writable+enumerable+configurable,own,value");
    "#);
}

#[test]
fn proxy_invariants_get_set_has_delete() {
    run(r#"
        let t = Object.defineProperties({}, {data:{value:-0}, acc:{get:undefined,set:undefined}});
        let p = new Proxy(t,{get(){return 0;}, set(){return true;}, has(){return false;}, deleteProperty(){return true;}});
        throws(() => p.data); throws(() => p.acc); throws(() => p.data=0); throws(() => p.acc=undefined);
        eq(Reflect.set(p,"data",-0),true); throws(() => "data" in p); throws(() => delete p.acc);
        let u = {x:1}, q = new Proxy(u,{has(){return false;},deleteProperty(){return true;}});
        eq("x" in q,false); eq(delete q.x,true); Object.preventExtensions(u);
        throws(() => "x" in q); throws(() => delete q.x);
        eq(delete q.missing,true); eq("missing" in q,false);
        let nan = Object.freeze({n:NaN});
        eq(Number.isNaN(new Proxy(nan,{get(){return NaN;}}).n),true);
    "#);
}

#[test]
fn proxy_invariants_define_descriptor_proto_extensible_own_keys() {
    run(r#"
        const t = {open:1}; Object.defineProperty(t,"fixed",{value:1,writable:true});
        const wrap = h => new Proxy(t,h), desc = (key,r) => Reflect.getOwnPropertyDescriptor(wrap({getOwnPropertyDescriptor(){return r;}}),key);
        throws(() => Reflect.isExtensible(wrap({isExtensible(){return false;}})));
        throws(() => Reflect.preventExtensions(wrap({preventExtensions(){return true;}})));
        throws(() => Reflect.getPrototypeOf(wrap({getPrototypeOf(){return 1;}})));
        throws(() => desc("fixed",null)); throws(() => desc("fixed",undefined)); throws(() => desc("fixed",{value:1}));
        throws(() => desc("open",{})); throws(() => desc("new",{})); throws(() => desc("fixed",{get(){},configurable:true}));
        let q = wrap({defineProperty(){return true;}});
        for (let k of ["new","open"]) throws(() => Reflect.defineProperty(q,k,{configurable:false}));
        throws(() => Reflect.defineProperty(q,"fixed",{writable:false}));
        const keys = r => Reflect.ownKeys(wrap({ownKeys(){return r;}}));
        for (let r of [0,[1],["fixed","fixed"],["open"]]) throws(() => keys(r));
        eq(keys(["fixed","extra"]).join(),"fixed,extra");
        Object.preventExtensions(t);
        throws(() => desc("open",undefined)); throws(() => desc("new",{configurable:true}));
        throws(() => Reflect.defineProperty(q,"new",{}));
        throws(() => keys(["fixed"])); throws(() => keys(["fixed","open","extra"]));
        throws(() => Reflect.getPrototypeOf(wrap({getPrototypeOf(){return null;}})));
        throws(() => Reflect.setPrototypeOf(wrap({setPrototypeOf(){return true;}}),null));
        eq(keys(["fixed","open"]).join(),"fixed,open");
    "#);
}

#[test]
fn reflect_all_thirteen_methods_and_error_cases() {
    run(r#"
        const arities={apply:3,construct:2,defineProperty:3,deleteProperty:2,get:2,getOwnPropertyDescriptor:2,
            getPrototypeOf:1,has:2,isExtensible:1,ownKeys:1,preventExtensions:1,set:3,setPrototypeOf:2};
        eq(Object.getOwnPropertyNames(Reflect).sort().join(),Object.keys(arities).sort().join());
        for(let k of Object.keys(arities)) { eq(Reflect[k].length,arities[k]); throws(() => Reflect[k](null)); }
        eq(Object.prototype.toString.call(Reflect),"[object Reflect]"); throws(() => Reflect()); throws(() => new Reflect());
        let target={get x(){ "use strict"; return this; }}, receiver={};
        eq(Reflect.get(target,"x",receiver),receiver); eq(Reflect.get(target,"x",undefined),undefined);
        eq(Reflect.set(target,"k",8,receiver),true); eq(receiver.k,8); eq(Reflect.has(target,"k"),false);
        eq(Reflect.set(target,"k",8,undefined),false);
        eq(Reflect.defineProperty(target,"v",{value:3}),true); eq(Reflect.getOwnPropertyDescriptor(target,"v").value,3);
        eq(Reflect.deleteProperty(target,"v"),false); eq(Reflect.ownKeys(target).join(),"x,v");
        eq(Reflect.setPrototypeOf(target,null),true); eq(Reflect.getPrototypeOf(target),null);
        eq(Reflect.isExtensible(target),true); eq(Reflect.preventExtensions(target),true);
        eq(Reflect.setPrototypeOf(Object.prototype,{}),false);
        eq(Reflect.ownKeys({label:1,4294967294:1,2147483648:1,3:1}).join(),"3,2147483648,4294967294,label");
        let typed=new Uint8Array(1); eq(Reflect.set({},0,"17",typed),true); eq(typed[0],17);
        function F(x){this.x=x;} function G(){}
        const inst=Reflect.construct(F,{0:2,length:1},G); eq(inst.x,2); eq(inst instanceof G,true);
        eq(Reflect.apply(function(x){return this.y+x;},{y:4},{0:3,length:1}),7);
        throws(() => Reflect.apply(F,null,"a")); throws(() => Reflect.construct(F,[],undefined)); throws(() => Reflect.construct(F,2));
    "#);
}

#[test]
fn proxy_array_json_and_builtins_integration() {
    run(r#"
        const t=[1,2], p=new Proxy(t,{}); eq(Array.isArray(p),true);
        eq(Object.prototype.toString.call(p),"[object Array]");
        eq(Object.prototype.toString.call(new Proxy(new Date(),{})),"[object Object]");
        const revoked=Proxy.revocable([],{}); revoked.revoke(); throws(() => Array.isArray(revoked.proxy));
        eq(p.push(3),3); eq(p.pop(),3); eq(p.splice(1,1,4).join(),"2"); eq(p.map(x=>x+1).join(),"2,5");
        eq([0].concat(p).join(),"0,1,4"); eq([p].flat().join(),"1,4");
        eq(JSON.stringify(p),"[1,4]"); eq(JSON.stringify(new Proxy({n:3},{})),'{"n":3}');
        const log=[], child=new Proxy({x:1,y:2},{
            deleteProperty(t,k){log.push("del"+k);return Reflect.deleteProperty(t,k);},
            defineProperty(t,k,d){log.push("def"+k);return Reflect.defineProperty(t,k,d);}
        });
        const parsed=JSON.parse('{"a":0,"b":0}',function(k,v){
            if(k==="a") this.b=child;
            if(k==="x") return undefined;
            return v;
        });
        eq(log.join(),"delx,defy"); eq(parsed.b,child);
        eq(new Error("e",new Proxy({}, {has(t,k){return k==="cause";},get(){return 7;}})).cause,7);
    "#);
}

#[test]
fn nested_proxy_chains_and_dos_depth_cap() {
    let mut rt = JsRuntime::new();
    eval(&mut rt, ASSERTIONS);
    eval(&mut rt, r#"
        let p={x:1}, log=[];
        for (let i=0;i<3;i++) p=new Proxy(p,{get(t,k,r){log.push(i);return Reflect.get(t,k,r);}});
        eq(p.x,1); eq(log.join(),"2,1,0");
        const r=Proxy.revocable(function(){},{}); r.revoke();
        const outer=new Proxy(r.proxy,{}); eq(typeof outer,"function"); throws(()=>outer());
        let deep={x:1}; for(let i=0;i<300;i++) deep=new Proxy(deep,{});
        eq(throws(()=>deep.x,"RangeError").message,"Maximum call stack size exceeded");
        let recursive=new Proxy({}, {get(){return recursive.x;}});
        eq(throws(()=>recursive.x,"RangeError").message,"Maximum call stack size exceeded");
    "#);
    eval(&mut rt, "eq(new Proxy({ok:7},{}).ok,7)");
}

#[test]
fn vue3_style_reactive_effect_and_computed() {
    run(r#"
        const deps=new WeakMap(), cache=new WeakMap(), iterate=Symbol(), history=[];
        let active;
        function effect(f) {
            function run(){let prev=active; active=run; try{f();}finally{active=prev;}}
            run(); return run;
        }
        function track(t,k) {
            if(!active)return;
            let keys=deps.get(t); if(!keys){keys=new Map();deps.set(t,keys);}
            let effects=keys.get(k); if(!effects){effects=new Set();keys.set(k,effects);}
            effects.add(active);
        }
        function trigger(t,k) { let keys=deps.get(t); if(keys && keys.has(k))keys.get(k).forEach(f=>f()); }
        function reactive(o) {
            if(!o || typeof o!=="object")return o;
            if(cache.has(o))return cache.get(o);
            const p=new Proxy(o,{
                get(t,k,r){track(t,k);return reactive(Reflect.get(t,k,r));},
                set(t,k,v,r){let fresh=!Object.hasOwn(t,k);let ok=Reflect.set(t,k,v,r);
                    if(ok){trigger(t,k);if(fresh)trigger(t,iterate);}return ok;},
                ownKeys(t){track(t,iterate);return Reflect.ownKeys(t);},
                deleteProperty(t,k){let ok=Reflect.deleteProperty(t,k);if(ok){trigger(t,k);trigger(t,iterate);}return ok;}
            });
            cache.set(o,p);return p;
        }
        function computed(f){let value; effect(()=>value=f());return ()=>value;}
        const state=reactive({nested:{n:2},items:[1]});
        let doubled=computed(()=>state.nested.n*2), lengths=[], keys=[];
        effect(()=>history.push(state.nested.n)); effect(()=>lengths.push(state.items.length));
        effect(()=>keys.push(Object.keys(state.nested).join()));
        state.nested.n=3; eq(doubled(),6); state.items.push(2); delete state.nested.n;
        eq(history.join(),"2,3,"); eq(lengths.join(),"1,2"); eq(keys.join(),"n,");
    "#);
}

#[test]
fn domstringmap_style_exotic_proxy_validation() {
    run(r#"
        const attrs=Object.create(null), attr=k=>"data-"+k.replace(/[A-Z]/g,c=>"-"+c.toLowerCase());
        const prop=k=>k.slice(5).replace(/-([a-z])/g,(m,c)=>c.toUpperCase());
        const ds=new Proxy(Object.create(null),{
            get(t,k){return attrs[attr(k)];},
            set(t,k,v){if(/-[a-z]/.test(k))throw new SyntaxError("invalid dataset name");attrs[attr(k)]=String(v);return true;},
            has(t,k){return attr(k) in attrs;}, deleteProperty(t,k){return delete attrs[attr(k)];},
            ownKeys(){return Object.keys(attrs).map(prop);},
            getOwnPropertyDescriptor(t,k){if(attr(k) in attrs)return {value:attrs[attr(k)],writable:true,enumerable:true,configurable:true};}
        });
        ds.userId=7; eq(attrs["data-user-id"],"7"); eq(ds.userId,"7"); throws(()=>ds["a-b"]="1","SyntaxError");
        attrs["data-row-count"]="2"; eq("rowCount" in ds,true); eq(ds.rowCount,"2");
        eq(Object.keys(ds).join(),"userId,rowCount");
        const keys=[]; for(let k in ds) keys.push(k); eq(keys.join(),"userId,rowCount");
        eq(({...ds}).rowCount,"2"); eq(delete ds.userId,true); eq("data-user-id" in attrs,false);
    "#);
}

#[test]
fn gc_stress_proxy_and_revocation_reclaims_target() {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    eval(&mut rt, ASSERTIONS);
    eval(&mut rt, r#"
        const wm=new WeakMap();
        const pair=(()=>{
            const t={},h={
                ownKeys(){return ["virtual_"+47];},
                getOwnPropertyDescriptor(){for(let i=0;i<2;i++){} return {configurable:true,enumerable:true,value:{n:1}};},
                get(t,k){return {name:k};}
            };
            wm.set(t,1);wm.set(h,2);return Proxy.revocable(t,h);
        })();
        const p=new Proxy(pair.proxy,{}); const copy=Object.assign({},p);
        eq(copy.virtual_47.name,"virtual_47");
        let found=""; for(let k in p){found+=k;} eq(found,"virtual_47");
        eq(Reflect.getOwnPropertyDescriptor(p,"another_"+3).value.n,1);
        const q=Proxy.revocable({x:5},{
            get get(){q.revoke();for(let i=0;i<2;i++){} return function(t,k){return t[k];};}
        });
        eq(q.proxy.x,5);throws(()=>q.proxy.x);
    "#);
    let wm = rt.get_global("wm").as_obj().unwrap();
    for expected in [2, 0] {
        if expected == 0 { eval(&mut rt, "pair.revoke()"); }
        rt.collect_garbage(None);
        rt.with_context(None, |cx| {
            let ObjectKind::WeakMap(entries) = &cx.vm.heap.obj(wm).kind else { unreachable!() };
            assert_eq!(entries.len(), expected, "target and handler reachability");
            Ok(())
        }).unwrap();
    }
}

#[test]
fn webjs3_p1_single_body_repeat_nested_plus() {
    let pattern = format!("{}a+{}", "(".repeat(20), ")+".repeat(20));
    let re = regexp::compile(&pattern, "").unwrap();
    assert!(re.ops.len() < 300, "{} ops for 20 nested repeats", re.ops.len());
    let m = regexp::exec::exec(&re, "aaa", 0, &mut 100_000).unwrap().unwrap();
    assert_eq!(m.captures[0], Some((0,3)));
    run(r#"
        let m=/(a?){1,2}/.exec(""); eq(m[0],"");eq(m[1],"");
        m=/(a?){2,3}/.exec("a");eq(m[0],"a");eq(m[1],"");
        m=/(?:(a)|(b)){1,3}/.exec("ab");eq(m[0],"ab");eq(m[1],undefined);eq(m[2],"b");
        eq(/(a){2,4}?/.exec("aaaa")[0],"aa");
    "#);
}

#[test]
fn webjs3_p2_regexp_flags_and_annex_b_escapes() {
    run(r#"
        const o={flags:"g",get global(){throw new Error("read global");},exec(s){
            let i=s.indexOf("a",this.lastIndex);if(i<0)return null;
            this.lastIndex=i+1;return {0:"a",length:1,index:i};
        }};
        eq(RegExp.prototype[Symbol.match].call(o,"aba").join(),"a,a");
        eq(RegExp.prototype[Symbol.replace].call(o,"aba","X"),"XbX");
        eq(/[\k](?<x>a)/.exec("ka").join(),"ka,a");eq(/\p{2}/.test("pp"),true);eq(/\P{1,3}/.exec("PPP")[0],"PPP");
        throws(()=>new RegExp("[\\k]","u"),"SyntaxError"); throws(()=>new RegExp("\\p{Letter}"),"SyntaxError");
    "#);
}
