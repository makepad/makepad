#![forbid(unsafe_code)]
use makepad_js::{JsBudget, JsRuntime, JsValue};
use makepad_js::jit::JIT_FN_TIER2;
use makepad_web_js_jit::RelaxJsJit;
use std::sync::Arc;

fn compare(source: &str, fuel: u64, deopts: bool) {
    let run = |native| {
        let mut rt = JsRuntime::new();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        rt.eval(source, "kernel.js").unwrap();
        let f = rt.get_global("test").as_obj().unwrap();
        rt.set_budget(JsBudget { ops_remaining: fuel, ..rt.budget() });
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let v = rt.call_function(f, JsValue::UNDEFINED, &[], None);
        let used = rt.last_ops_used();
        let result = match v {
            Ok(v) => rt.to_rust_string(v).unwrap(),
            Err(e) => rt.describe_exception(&e),
        };
        drop(rt);
        let stats = jit.stats();
        if native {
            assert!(stats.tier2_installs > 0 && stats.tier2_entries > 0, "{source} {stats:?}");
            assert_eq!(stats.tier2_deopts > 0, deopts, "{source} {stats:?}");
            assert_eq!((stats.live_code_mappings, stats.mapped_bytes), (0, 0));
        }
        (result, used)
    };
    assert_eq!(run(true), run(false), "{source}");
}

#[test]
fn promotion_preserves_numeric_edges_aliases_and_fuel() {
    for fuel in [16416, 8224] {
        compare(r#"
            function test() {
                let x = 2147478000, y = 0, t = 0;
                for (let i=0; i<10000; ++i) {
                    if (i & 1) { t=x; x=y; y=t; }
                    x+=2; y+=3;
                }
                return [x,y,t].join();
            }
        "#, fuel, true);
    }
    compare(r#"
        function test() {
            let a = new Float32Array(16), b = new Uint16Array(16), s = 0;
            for (let j=0; j<11000; ++j) {
                let i=j&15;
                a[i] = Math.sqrt(j+1)/7;
                b[i] = Math.imul(j, 311);
                s += a[i] + b[i];
            }
            return s;
        }
    "#, 16416, false);
}

#[test]
fn packed_stores_and_array_methods_recheck_guards() {
    compare(r#"
        function read() { return 42; }
        function write(x) { this.saved=x; }
        function test() {
            let a=[0,1,2], sum=0;
            for (let i=0; i<10000; ++i) {
                if (i === 6000) {
                    delete a[1];
                    Object.defineProperty(Array.prototype,1,{get:read,set:write,configurable:true});
                }
                a[1]=i;
                sum+=a[1];
                a.push(i);
                sum+=a.pop();
            }
            delete Array.prototype[1];
            return sum;
        }
    "#, 16416, true);
}

#[test]
fn packed_view_rechecks_replaced_receivers() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var hits=0, dense=[1,2,3], holey=[4,,6], proto=Object.create(Array.prototype);
            Object.defineProperty(proto,1,{get(){ ++hits; return 6; },set(v){ hits+=v; }});
            Object.setPrototypeOf(holey,proto);
            function update(a) {
                let sum=0;
                for(let i=0;i<80;i++) {
                    let j=(i&1)+1;
                    sum+=a[j];
                    a[j]=5;
                }
                return sum;
            }
            update(dense);
        "#, "dense.js").unwrap();
        let f = rt.get_global("update").as_obj().unwrap();
        let (dense,holey) = (rt.get_global("dense"), rt.get_global("holey"));
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK + 1, ..rt.budget() });
        assert_eq!(rt.call_function(f, JsValue::UNDEFINED, &[dense], None).unwrap().as_int(), Some(400));
        let before = jit.stats().tier2_deopts;
        let result = rt.call_function(f, JsValue::UNDEFINED, &[holey], None).unwrap();
        let used = rt.last_ops_used();
        if native { assert!(jit.stats().tier2_deopts > before, "{:?}", jit.stats()); }
        assert_eq!(rt.get_global("hits").as_int(), Some(240));
        (result.as_int(), used)
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn math_signed_zero_nan_and_overwritten_method() {
    compare(r#"
        function replacement(v) { return v-1; }
        function test() {
            let s = 0, x = -0;
            for (let i=0; i<9100; ++i) {
                if (i === 7111) Math.abs = replacement;
                x = Math.min(0, Math.trunc(-0.2));
                s += Math.max(Math.ceil(1.25),Math.floor(2.5)) + Math.clz32(i) + Math.abs(-3);
            }
            return [1/x,Math.fround(s),Math.sqrt(-1),Math.max(-Infinity, NaN)].join();
        }
    "#, 16416, true);
}

#[test]
fn shared_image_has_distinct_operands_and_retires_weak_shapes() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut rt = JsRuntime::new();
    rt.set_jit_backend(Some(jit.clone()));
    let mut entries = Vec::new();
    for i in 1..=4 {
        rt.with_context(None, |cx| {
            let (id, _) = cx.vm.create_realm_id();
            cx.vm.switch_realm(id);
            Ok(())
        }).unwrap();
        rt.eval(&format!("var bias={i}, p={{y:{i}}}, o=Object.create(p); o.x={i}; o.k{i}=1;"), "setup.js").unwrap();
        rt.eval("function read(o){let s=0; for(let i=0;i<12000;++i) s+=o.x+o.y+bias; return s;}", "read.js").unwrap();
        let f = rt.get_global("read").as_obj().unwrap();
        let o = rt.get_global("o");
        let v = rt.call_function(f, JsValue::UNDEFINED, &[o], None).unwrap();
        assert_eq!(v.as_int(), Some(36000*i));
        let entry = rt.with_context(None, |cx| {
            let id = cx.vm.closure_func(f).unwrap();
            Ok(cx.vm.jit_dispatch()[id.0 as usize])
        }).unwrap();
        assert_ne!(entry.flags & JIT_FN_TIER2, 0, "{:?}", jit.stats());
        assert!(!entry.tier2_data.is_null());
        entries.push(entry);
    }
    for pair in entries.windows(2) {
        assert_eq!(pair[0].fast_entry, pair[1].fast_entry);
        assert_ne!(pair[0].tier2_data, pair[1].tier2_data);
    }
    assert!(jit.stats().tier2_hits >= 3, "{:?}", jit.stats());
    rt.eval("o = null; p = null;", "detach.js").unwrap();
    let f = rt.get_global("read").as_obj().unwrap();
    rt.collect_garbage(None);
    rt.with_context(None, |cx| {
        let id = cx.vm.closure_func(f).unwrap();
        let entry = cx.vm.jit_dispatch()[id.0 as usize];
        assert!(!entry.fast_entry.is_null());
        assert_eq!(entry.flags & JIT_FN_TIER2, 0);
        assert!(entry.tier2_data.is_null());
        Ok(())
    }).unwrap();
    drop(rt);
    let s = jit.stats();
    assert_eq!((s.live_code_mappings, s.mapped_bytes), (0, 0));
}

#[test]
fn weak_expiry_repromotes_and_backs_off_without_consuming_profiles() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval("var o; function read(o){return o.x+o.x;}", "read.js").unwrap();
    let f = rt.get_global("read").as_obj().unwrap();
    rt.set_jit_backend(Some(jit.clone()));
    let promoted = |rt: &mut JsRuntime| rt.with_context(None, |cx| {
        let id = cx.vm.closure_func(f).unwrap();
        let entry = cx.vm.jit_dispatch()[id.0 as usize];
        assert!(!entry.fast_entry.is_null());
        let installed = entry.flags & JIT_FN_TIER2 != 0;
        assert_eq!(installed, !entry.tier2_data.is_null());
        Ok(installed)
    }).unwrap();
    for delay in [0, 1, 2, 4] {
        rt.set_budget(JsBudget { ops_remaining: 500, ..rt.budget() });
        rt.eval(&format!("o=Object.create({{x:{delay}}});"), "renew.js").unwrap();
        let o = rt.get_global("o");
        // Populate the inherited site before the first promotion poll.
        let v = rt.call_function(f, JsValue::UNDEFINED, &[o], None).unwrap();
        assert_eq!(v.as_int(), Some(2 * delay));
        assert!(!promoted(&mut rt));
        rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK + 1, ..rt.budget() });
        for i in 0..=delay + 1 {
            let v = rt.call_function(f, JsValue::UNDEFINED, &[o], None).unwrap();
            assert_eq!(v.as_int(), Some(2 * delay));
            assert_eq!(promoted(&mut rt), i >= delay, "{delay} {i} {:?}", jit.stats());
        }
        rt.set_budget(JsBudget { ops_remaining: 500, ..rt.budget() });
        rt.eval("o=null;", "detach.js").unwrap();
        rt.collect_garbage(None);
        assert!(!promoted(&mut rt));
    }
    drop(rt);
    let s = jit.stats();
    assert_eq!(s.tier2_deopts, 0, "{s:?}");
    assert!(s.tier2_entries >= 4, "{s:?}");
    assert_eq!((s.live_code_mappings, s.mapped_bytes), (0, 0));
}

#[test]
fn delegated_method_survives_receiver_shape_expiry_and_rechecks_getters() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function read(){return this.child.read()}
            var proto={read(){return this.x}}, child=Object.create(proto), hits=0;
            child.x=41;
            var wrapper={transient:1,child};
            read.call(wrapper);
        "#, "delegate.js").unwrap();
        let f = rt.get_global("read").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut results = Vec::new();
        for change in [
            "",
            "",
            "wrapper=null",
            "wrapper={get child(){++hits; return child}}",
            "proto.read=function(){return this.x+5}",
        ] {
            if !change.is_empty() { rt.eval(change, "change.js").unwrap(); }
            if change == "wrapper=null" {
                rt.collect_garbage(None);
                if native {
                    rt.with_context(None, |cx| {
                        let id = cx.vm.closure_func(f).unwrap();
                        let entry = cx.vm.jit_dispatch()[id.0 as usize];
                        assert_ne!(entry.flags & JIT_FN_TIER2, 0, "{:?}", jit.stats());
                        Ok(())
                    }).unwrap();
                }
                rt.eval("wrapper={child}", "renew.js").unwrap();
            }
            let wrapper = rt.get_global("wrapper");
            rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK + 1, ..rt.budget() });
            let v = rt.call_function(f, wrapper, &[], None).unwrap();
            results.push((v.as_int(),rt.last_ops_used()));
        }
        assert_eq!(rt.get_global("hits").as_int(), Some(2));
        if native { assert!(jit.stats().tier2_inlined > 0, "{:?}", jit.stats()); }
        results
    };
    assert_eq!(run(true),run(false));
}

#[test]
fn masked_products_require_exact_binary64_values_and_replayable_uses() {
    compare(r#"
        var a=[-1,65536,65534,2], b=[-1,0,65535,3], out=[0,0,0,0];
        function test() {
            for(let i=0;i<500;i++) {
                let k=i&3, v=(a[k]&65535)*(b[k]&65535);
                out[k]=v>>>1;
            }
            return out.join();
        }
    "#, 4120, false);
    for expr in ["(a[k]*b[k])|0", "(a[k]&65535)*(b[k]&65535)"] {
        compare(&format!(r#"
            var a=[2147483647,3], b=[2147483647,4], out=[0,0];
            function test() {{
                for(let i=0;i<500;i++) {{
                    let k=i&1, v={expr};
                    out[k]=v;
                }}
                return out.join();
            }}
        "#), 4120, true);
    }
}

#[test]
fn countdown_keeps_the_first_test_and_poll_state() {
    for fuel in [4120,16416] {
        compare(r#"
            var a=[-1,4,8,-2], b=[2,4,65535,-1];
            function test() {
                let i=0,n=9000,z=0;
                while(--n>=0) {
                    let k=i++&3, v=(a[k]&65535)*(b[k]&65535);
                    b[k]=v>>>1;
                }
                while(--z>=0) i++;
                return [n,z,i,b.join()].join();
            }
        "#, fuel, false);
    }
}

#[test]
fn countdown_range_exit_preserves_previous_stores_and_the_final_append() {
    compare(r#"
        var a=Array(512).fill(7);
        function test() {
            let src=a,i=0,n=513;
            while(--n>=0) {
                let v=src[i];
                src[i++]=(v|0)+1;
            }
            return [n,i,src.length,src[511],src[512]].join();
        }
    "#, 4120, true);
}

#[test]
fn read_modify_write_reuses_only_an_unchanged_ordinary_view() {
    for other in ["a","b"] {
        compare(&format!(r#"
            var first=Array(512).fill(3), second=Array(512).fill(5);
            function test() {{
                let a=first,b=second,other={other},i=0,n=512,s=0;
                while(--n>=0) {{
                    let before=a[i], again=a[i];
                    other[i]=n;
                    let current=a[i];
                    a[i++]=(before+again+current)&31;
                    s+=a[i-1];
                }}
                return [s,i,a[17],b[17]].join();
            }}
        "#), 4120, false);
    }
}

#[test]
fn float_stores_canonicalize_nan_for_aliasing_views() {
    compare(r#"
        function test() {
            let a = new Float64Array(4), b = new Float32Array(4);
            let u = new Uint16Array(a.buffer), v = new Uint16Array(b.buffer);
            u[0]=23; u[3]=0x7fff;
            for (let i=0; i<128; ++i) {
                let j = i & 1;
                a[j+2] = a[j];
                b[j+2] = 0/(i-i);
            }
            return [u[8],u[11],v[4],v[5]].join();
        }
    "#, 4114, false);
}

#[test]
fn active_frame_retires_when_its_prototype_dies() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut rt = JsRuntime::new();
    rt.set_jit_backend(Some(jit.clone()));
    let collect = rt.register_native_fn("collect", 0, |cx, _, _| {
        let f = cx.vm.frames.last().unwrap().func.0 as usize;
        assert_ne!(cx.vm.jit_dispatch()[f].flags & JIT_FN_TIER2, 0);
        assert!(cx.vm.jit_activation_depth() > 0);
        let fresh = cx.vm.new_object();
        let value = cx.vm.atoms.intern("value");
        cx.vm.define_value(fresh, value, JsValue::from_i32(3), makepad_js::PropFlags::DEFAULT);
        let key = cx.vm.atoms.intern("o");
        let global = cx.vm.global;
        assert!(cx.set_prop(global, key, JsValue::from_obj(fresh), JsValue::from_obj(global))?);
        cx.collect_garbage();
        assert_eq!(cx.vm.jit_dispatch()[f].flags & JIT_FN_TIER2, 0);
        assert!(cx.vm.frames.last().unwrap().native_retired);
        Ok(JsValue::UNDEFINED)
    });
    rt.set_global("collect", JsValue::from_obj(collect));
    rt.eval(r#"
        var o = Object.create({value: 2});
        function test() {
            let sum=0, action=collect;
            for (let i=0; i<100; ++i) {
                sum+=o.value;
                if (i===50) action();
            }
            return sum;
        }
    "#, "gc.js").unwrap();
    let f = rt.get_global("test").as_obj().unwrap();
    rt.set_budget(JsBudget { ops_remaining: 4114, ..rt.budget() });
    let result = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
    assert_eq!(result.as_int(), Some(249));
    drop(rt);
    assert_eq!((jit.stats().live_code_mappings, jit.stats().mapped_bytes), (0, 0));
}

#[test]
fn normal_policy_promotes_the_repeated_slot_loop_at_polls() {
    let jit = Arc::new(RelaxJsJit::new());
    let mut rt = JsRuntime::new();
    rt.set_jit_backend(Some(jit.clone()));
    let value = rt.eval(r#"
        function sum(o) {
            let s=0;
            for (let i=0; i<50000; ++i) {
                o.x=(o.x+1)&3;
                s+=o.x;
            }
            return s;
        }
        sum({x:0})
    "#, "slots.js").unwrap();
    assert_eq!(value.as_int(), Some(75000));
    drop(rt);
    let s = jit.stats();
    assert!(s.tier2_entries > 0, "{s:?}");
    assert_eq!((s.tier2_installs, s.tier2_deopts), (1, 0), "{s:?}");
    assert_eq!((s.live_code_mappings, s.mapped_bytes), (0, 0));
}

#[test]
fn branch_on_receiver_keeps_a_dynamic_tail_call() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        let jit = Arc::new(RelaxJsJit::with_threshold(2));
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function send(fn) {
                let x=this.a;
                if(this.flag) x=this.b;
                this.last=x;
                return fn(x);
            }
            var abs=Math.abs, lo={a:-7,b:9,flag:false,last:0}, hi={a:5,b:-3,flag:true,last:0};
            send.call(lo,abs); send.call(hi,abs);
        "#, "branch.js").unwrap();
        let f = rt.get_global("send").as_obj().unwrap();
        let (lo,hi,abs) = (rt.get_global("lo"),rt.get_global("hi"),rt.get_global("abs"));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut results = Vec::new();
        for i in 0..12 {
            rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK + 1, ..rt.budget() });
            let receiver = if i&1 == 0 { lo } else { hi };
            let v = rt.call_function(f, receiver, &[abs], None).unwrap();
            results.push((v.as_int(),rt.last_ops_used()));
        }
        if native {
            rt.with_context(None, |cx| {
                let id = cx.vm.closure_func(f).unwrap();
                assert_ne!(cx.vm.jit_dispatch()[id.0 as usize].flags & JIT_FN_TIER2, 0, "{:?}", jit.stats());
                Ok(())
            }).unwrap();
            assert!(jit.stats().tier2_entries > 0);
        }
        assert_eq!(rt.eval("lo.last + hi.last","last.js").unwrap().as_int(), Some(-10));
        results
    };
    assert_eq!(run(true),run(false));
}

#[test]
fn branch_field_copies_expire_on_an_alias_write() {
    inline_case(r#"
        function pick(alias) {
            if (this.dir) {
                let old=this.x;
                alias.x=old+1;
                return this.x;
            }
            return this.y;
        }
        var proto={pick};
        var a={__proto__:proto,dir:0,x:1,y:2};
        var b={__proto__:proto,p:1,q:2,r:3,s:4,y:3,dir:0,x:7};
        var objects=[a,b];
        function test() {
            let s=0;
            for(let i=0;i<200;++i) {
                let v=objects[i&1];
                v.dir=i&2;
                s+=v.pick(objects[(i>>1)&1]);
            }
            return s;
        }
    "#, 1, false, 4120);
}

#[test]
fn joined_receiver_values_require_agreement_on_every_path() {
    inline_case(r#"
        function read(i,other) {
            let n=this.before;
            if(i&1) other.after=i;
            return this.after+n;
        }
        var a={before:1,after:2,read}, b={before:3,after:4,read};
        function test() {
            let s=0;
            for(let i=0;i<100;i++) s+=a.read(i,i&2?a:b);
            return [s,a.after,b.after].join();
        }
    "#, 1, false, 4114);
}

#[test]
fn branching_methods_share_only_matching_live_polymorphic_fields() {
    inline_case(r#"
        function first(){return this.flag?this.x:this.y}
        function second(){return this.flag?this.y:this.x}
        var proto={first,second};
        var a={__proto__:proto,flag:true,x:1,y:2};
        var b={__proto__:proto,p:1,q:2,r:3,s:4,y:3,flag:false,x:4};
        a.first(); b.second(); b.first(); a.second();
        var rows=[a,b];
        function test() {
            let s=0;
            for(let i=0;i<100;i++) {
                let v=rows[i&1];
                v.flag=!!(i&2);
                s+=v.first()+v.second();
                rows[(i>>1)&1].x=i;
                s+=v.first();
            }
            return [s,a.x,b.x].join();
        }
    "#, 3, false, 4114);
}

#[test]
fn one_receiver_inline_and_overflow_stores_survive_polls() {
    let source = r#"
        function test() {
            let a={x:1,y:2,z:3,w:4,p:5,q:6}, s=0;
            for(let i=0;i<10000;i++) {
                a.x=(a.x+1)&127;
                a.q=(a.q+a.x)&1023;
                s=(s+a.x+a.q+a.y)|0;
            }
            return [a.x,a.q,s].join();
        }
    "#;
    for fuel in [16416, 4114] { compare(source, fuel, false); }
}

#[test]
fn grouped_reads_recheck_shape_and_preserve_aliases() {
    compare(r#"
        function increment() { return ++this.x; }
        function test() {
            let a={x:1,y:2,z:3,w:4,p:5,q:6}, b=a, s=0;
            for (let i=0; i<500; ++i) {
                s=(s+a.x+a.p+a.y)|0;
                b.q=i;
                s=(s+a.q+a.w)|0;
                if (i===301) Object.defineProperty(a,'p',{get:increment});
            }
            return [s,a.x,a.q].join();
        }
    "#, 16416, true);
    compare(r#"
        var objects = [{x:2,y:4}, {a:1,x:3,y:9}, {y:3,x:7}, {b:0,y:8,x:2}];
        function test() {
            let sum=0;
            for (let i=0; i<500; ++i) {
                let o=objects[i&3];
                sum=(sum+o.x+o.y)|0;
                if (i===301) objects[2]={x:2147483647,z:1,y:5};
            }
            return sum;
        }
    "#, 16416, true);
    compare(r#"
        function test() {
            let a={x:1,y:9}, b=a, s=0;
            for (let i=0; i<500; ++i) {
                a.x=(a.x+1)&255;
                b.x=(b.x+a.y)&511;
                s=(s+a.x)|0;
            }
            return [s,a.x].join();
        }
    "#, 16416, false);
}

#[test]
fn repeated_own_stores_recheck_after_aliases_and_coercion() {
    inline_case(r#"
        var o={a:1,b:2,c:3,d:4,e:5,f:6,g:7}, other={a:4,b:2,c:3,d:4,e:5,f:6,g:1};
        var calls=0, special={valueOf(){++calls; o.g+=9; return 3}};
        function update(a,b,d) {
            a.a+=1; a.g=a.a+2;
            b.g+=1;
            a.a=a.g+d;
            return a.a+a.g;
        }
        function test() {
            let s=0;
            for(let i=0;i<200;++i) s+=update(o,i&1?other:o,i===159?special:i);
            return [s,calls,o.a,o.g,other.g].join();
        }
    "#, 1, true, 4122);
}

#[test]
fn polymorphic_stores_select_inline_or_overflow_and_recheck_attributes() {
    compare(r#"
        var a={x:1}, b={a:1,b:2,c:3,d:4,e:5,f:6,g:7,h:8,x:2}, objects=[a,b];
        var writes=0, value=0;
        function put(v) { ++writes; value=v+1; }
        function get() { return value; }
        function test() {
            let s=0;
            for(let i=0;i<500;++i) {
                let p=objects[i&1];
                p.x=i;
                s=(s+a.x+b.x)|0;
                if(i===300) Object.defineProperty(b,'x',{get,set:put});
            }
            return [s,a.x,b.x,writes].join();
        }
    "#, 16416, true);
}

#[test]
fn inherited_data_rechecks_overflow_slot_and_prototype() {
    compare(r#"
        var p={a:1,b:2,c:3,d:4,e:5,f:6,g:7,h:8,n:9}, q={n:17};
        var a=Object.create(p), b=Object.create(q);
        var calls=0;
        function read(){ ++calls; return this===a ? 31 : 47; }
        function test() {
            let sum=0;
            for (let i=0; i<500; ++i) {
                if (i===100) p.n=13;
                if (i===225) Object.defineProperty(p,"n",{get:read});
                if (i===350) Object.setPrototypeOf(a,q);
                let x=(i&1)?a:b;
                sum=(sum+x.n+a.n)|0;
            }
            return [sum,calls].join();
        }
    "#, 4120, true);
}

#[test]
fn inherited_leaf_checks_callee_and_charges_fuel() {
    for fuel in [4115, 16417] {
        compare(r#"
            class Counter { step(n) { return (this.x+n)&63; } }
            function replacement(n) { return this.x-n; }
            var c=new Counter();
            c.x=11;
            function test() {
                let sum=0;
                for (let i=0; i<900; ++i) {
                    if (i===220) Counter.prototype.step=replacement;
                    sum+=c.step(i);
                }
                return sum;
            }
        "#, fuel, true);
    }
}

#[test]
fn nested_loops_reload_captures_after_the_last_call() {
    compare(r#"
        function make() {
            let step=1;
            function finish() { step+=3; }
            return function(out,src) {
                for(let j=0;j<90;++j) {
                    for(let i=1;i<8;++i) {
                        let k=i&1 ? i-1 : 0;
                        out[i]=(src[k]+step)*step;
                    }
                    out[0]=src[7];
                }
                finish();
            };
        }
        var update=make(), a=new Uint16Array(8);
        function test() {
            update(a,a);
            let v=a[0];
            update(a,a);
            return [v,a[0],a[1]].join();
        }
    "#, 16416, false);
}

#[test]
fn nested_typed_views_observe_aliases_and_trigonometric_edges() {
    compare(r#"
        var a=new Float64Array(8), b=new Float64Array(a.buffer);
        function update(out, input) {
            for (let j=0; j<80; ++j) {
                for (let k=0; k<7; ++k)
                    out[k+1]=Math.sin(input[k])+Math.cos(input[0]);
                out[0]=input[7];
            }
        }
        function test() {
            update(a,b);
            return [a[0],a[1],1/Math.sin(-0),Math.cos(Infinity)].join();
        }
    "#, 16416, false);
}

#[test]
fn packed_growth_invalidates_views_and_empty_pop_returns_undefined() {
    compare(r#"
        function test() {
            let a=[], length=0, sum=0;
            for (let i=0; i<200; ++i) {
                length=a.push(i);
                sum+=a[i];
            }
            for (let j=0; j<200; ++j) sum+=a.pop();
            return [length,sum,typeof a.pop(),a.length].join();
        }
    "#, 16416, false);
}

fn inline_case(source: &str, ways: u64, exit: bool, fuel: u64) {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(source, "inline.js").unwrap();
        let f = rt.get_global("test").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        rt.set_budget(JsBudget { ops_remaining: 4120, max_call_depth: 20, ..rt.budget() });
        let mut results = Vec::new();
        for budget in [4120, fuel] {
            rt.set_budget(JsBudget { ops_remaining: budget, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &[], None);
            let used = rt.last_ops_used();
            let text = match value {
                Ok(v) => rt.to_rust_string(v).unwrap(),
                Err(e) => rt.describe_exception(&e),
            };
            results.push((text, used));
        }
        drop(rt);
        let s = jit.stats();
        if native {
            assert!(s.tier2_inlined >= ways, "{source} {s:?}");
            assert_eq!(s.tier2_inline_deopts > 0, exit, "{source} {s:?}");
            assert_eq!((s.live_code_mappings, s.mapped_bytes), (0, 0));
        }
        results
    };
    assert_eq!(run(true), run(false), "{source}");
}

#[test]
fn loop_phis_preserve_cycles_across_a_numeric_widening() {
    for fuel in [16416, 8224] {
        compare(r#"
            function test() {
                let a=1, b=2, c=3, sum=2147390000;
                for(let i=0;i<10001;++i) {
                    let t=a;
                    a=b; b=c; c=t;
                    sum+=a+b*2+c*4;
                }
                return [sum,a,b,c].join();
            }
        "#, fuel, true);
    }
}

#[test]
fn numeric_joins_preserve_infinities_nan_and_signed_zero() {
    inline_case(r#"
        function choose(i) {
            if (i & 1) return -7;
            if (i & 2) return -0;
            if (i & 4) return (i&1)/(i&1);
            return -1/(i&1);
        }
        function test() {
            let s=0;
            for(let i=0;i<320;++i) {
                let x=choose(i);
                let y=(i&8) ? -3 : x;
                if (y) ++s;
                if (!x) s+=2;
                if (1/y<0) s+=4;
                if (x!==x) s+=8;
            }
            return s;
        }
    "#, 1, false, 167);
    compare(r#"
        function test() {
            let a=new Uint16Array(32), s=0;
            for(let i=0;i<800;++i) {
                let j=(i&31)*2/2;
                if(i===617) j=-0;
                a[j]=i;
                s+=a[j];
            }
            return s;
        }
    "#, 4120, true);
}

#[test]
fn single_own_field_rechecks_attributes_and_overflow() {
    compare(r#"
        var a={x:1,y:2,z:3,u:4,v:5,w:6,n:7}, b={x:8,y:9,z:10,u:11,v:12,w:13,n:14};
        var pair=[a,b], calls=0;
        function read(){ ++calls; return this===a ? 15 : 17; }
        function test() {
            let sum=0;
            for(let i=0;i<500;++i) {
                if(i===210) b.n=21;
                if(i===330) Object.defineProperty(a,"n",{get:read});
                let o=pair[i&1];
                sum=(sum+o.n)|0;
            }
            return [sum,calls].join();
        }
    "#, 4120, true);
}

#[test]
fn shared_guard_exit_replays_only_the_pure_suffix() {
    inline_case(r#"
        var hits=0;
        function cast() { hits++; return 5; }
        function read(o,i) {
            o.n=(o.n+1)|0;
            let x=(o.x+i)|0, y=(o.y+x)|0;
            return (x+y+o.z)|0;
        }
        function test() {
            let o={n:0,x:2,y:7,z:3},s=0;
            for(let i=0;i<120;i++) {
                if(i===71) o.z={valueOf:cast};
                s+=read(o,i);
            }
            return [s,o.n,hits].join();
        }
    "#, 1, true, 213);
}

#[test]
fn arithmetic_leaf_with_a_throw_exit_and_construction() {
    compare(r#"
        function Vec(x,y) { this.x=x; this.y=y; }
        function sub(a,b) {
            if (!a || !b) throw 17;
            return new Vec(a.x-b.x,a.y-b.y);
        }
        var a={x:7,y:8}, b={x:3,y:9};
        function test() {
            let s=0;
            for(let i=0;i<200;++i) s+=sub(a,b).x;
            try { sub(null,b); } catch(x) { return s+x; }
            return 0;
        }
    "#, 4120, false);
}

#[test]
fn namespace_calls_resume_before_error_message_coercion() {
    inline_case(r#"
        function Point(x,y) { this.x=x; this.y=y; }
        function create(x,y) {
            if (!x) throw "missing " + y + " value";
            return new api.Point(x,y);
        }
        var api={Point,create}, hits=0, special={toString(){++hits; return "x"}};
        function test() {
            let s=0;
            try {
                for(let i=100;i>=0;--i) {
                    let p=api.create(i,i ? i-1 : special);
                    s+=p.x-p.y;
                }
            } catch(e) { return [s,e,hits].join(); }
            return -1;
        }
    "#, 1, true, 4120);
}

#[test]
fn escaping_constructor_in_a_virtual_frame_rechecks_forwarders_and_limits() {
    let run = |native, replace| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function Wrap() { this.init.apply(this, arguments); }
            function init(x) { if (!x) x=0; this.x=x; }
            function write(o) { o.x=7; }
            Wrap.prototype={init};
            function build(x) { return new Wrap(x); }
            var saved;
            function test(x) {
                let p=build(x);
                saved=p;
                return 1/p.x;
            }
            test(1);
        "#, "init.js").unwrap();
        let f = rt.get_global("test").as_obj().unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(2));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let call = |rt: &mut JsRuntime, x, max_call_depth, ops_remaining| {
            rt.set_budget(JsBudget { max_call_depth, ops_remaining, ..rt.budget() });
            let result = rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_f64(x)], None);
            let used = rt.last_ops_used();
            rt.set_budget(JsBudget::default());
            (result.ok().map(|v| v.as_number().unwrap().to_bits()), used)
        };
        let poll = makepad_js::jit::POLL_MASK + 1;
        let mut results = Vec::new();
        for _ in 0..12 { results.push(call(&mut rt, 2.5, 20, poll)); }
        for x in [-0.0, f64::NAN] {
            let r = call(&mut rt, x, 20, 4114);
            assert_eq!(r.0, Some(f64::INFINITY.to_bits()));
            results.push(r);
        }
        if native {
            let stats = jit.stats();
            assert!(stats.tier2_inlined > 0 && stats.tier2_entries > 0, "{stats:?}");
        }
        for i in 1..=5 {
            results.push(call(&mut rt, 3.5, i, 4114));
            results.push(call(&mut rt, 3.5, 20, i as u64));
        }
        rt.eval(replace, "replace.js").unwrap();
        results.push(call(&mut rt, 2.5, 20, 4114));
        assert_eq!(rt.eval("saved.x", "check.js").unwrap().as_int(), Some(7));
        results
    };
    for replace in [
        "Wrap.prototype.init=function(){this.x=7};",
        "init.apply=write;",
        "Function.prototype.apply=write;",
        "Wrap.prototype={init:function(){this.x=7}};",
    ] {
        assert_eq!(run(true, replace), run(false, replace), "{replace}");
    }
}

#[test]
fn several_pure_leaves_share_a_loop() {
    inline_case(r#"
        function first(i) { return i+3; }
        function second(i) { return i-5; }
        function total(x,y) { return x+y; }
        function test() {
            let s=0;
            for(let i=0;i<120;++i) s+=total(first(i),second(i));
            return s;
        }
    "#, 3, false, 137);
}

#[test]
fn normal_policy_inlines_repeated_read_only_subtrees() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::new());
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function step(i) { return i+1; }
            function wrap(i) { return step(i); }
            function test() {
                let s=0;
                for(let i=0;i<50000;++i) s=(s+wrap(i)+wrap(i)+wrap(i))&2047;
                return s;
            }
        "#, "nested.js").unwrap();
        let f = rt.get_global("test").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut results = Vec::new();
        for ops_remaining in [400000, 61, 62, 63] {
            rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &[], None);
            let used = rt.last_ops_used();
            let text = match value {
                Ok(v) => rt.to_rust_string(v).unwrap(),
                Err(e) => rt.describe_exception(&e),
            };
            results.push((text, used));
        }
        if native {
            rt.with_context(None, |cx| {
                let id = cx.vm.closure_func(f).unwrap();
                assert_ne!(cx.vm.jit_dispatch()[id.0 as usize].flags & JIT_FN_TIER2, 0, "{:?}", jit.stats());
                Ok(())
            }).unwrap();
            assert!(jit.stats().tier2_inlined >= 6, "{:?}", jit.stats());
        }
        results
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn pure_inline_leaf_retries_unpaid_before_coercion() {
    let source = r#"
        var calls=0;
        function cast() { ++calls; return 17; }
        function read(o,i) { return i&1 ? o.v+i : o.v-i; }
        function test() {
            let o={v:2}, s=0;
            for(let i=0;i<120;++i) {
                if(i===71) o.v={valueOf:cast};
                s+=read(o,i);
            }
            return [s,calls].join();
        }
    "#;
    for fuel in [143, 257] { inline_case(source, 1, false, fuel); }
}

#[test]
fn nested_exit_preserves_prior_stores_arguments_and_throw_site() {
    inline_case(r#"
        function deep(o,x) { o.n=o.n+1; return o.child.x+x; }
        function middle(o,x) { return deep(o,x)+1; }
        function outer(o,x) { return middle(o,x)*2; }
        function test() {
            let o={child:{x:1},n:0}, s=0;
            try {
                for (let i=0;i<80;i++) {
                    if (i===41) o.child=null;
                    s+=outer(o,i);
                }
            } catch(e) { return [s,o.n,e.stack].join(); }
            return -1;
        }
    "#, 3, true, 134);
}

#[test]
fn polymorphic_prototype_arms_guard_each_override() {
    for ways in [2, 4] {
        inline_case(&format!(r#"
            function a(i) {{ return this.v+i; }}
            function b(i) {{ return this.v-i; }}
            function c(i) {{ return this.v*i; }}
            function d(i) {{ return this.v^i; }}
            function other(i) {{ return this.v+2*i; }}
            var p=[{{m:a}},{{m:b}},{{m:c}},{{m:d}}];
            function test() {{
                let t=[], s=0;
                for(let j=0;j<{ways};j++) {{ let o=Object.create(p[j]); o.v=j+1; t.push(o); }}
                for(let i=0;i<120;i++) {{
                    if(i===65) p[1].m=other;
                    s+=t[i&{}].m(i);
                }}
                return s;
            }}
        "#,ways-1), ways, false, 97);
    }
}

#[test]
fn closure_environment_is_taken_from_each_live_instance() {
    inline_case(r#"
        function make(x){return function(y){return x+y;};}
        var a=make(2), b=make(5);
        function test() {
            let s=0;
            for (let i=0; i<128; ++i) {
                let f=(i&1)?a:b;
                s+=f(i);
            }
            return s;
        }
    "#, 1, false, 91);
}

#[test]
fn inlined_arrow_enters_the_vm_for_a_dormant_sibling() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        var make, set;
        (function(e) {
            make = function(a,b,c,d){ return x=>a+e+b+c+d+x; };
            set = function(v){ e=v; };
        })(1);
        var hot=make(2,0,0,0), cold=make(5,0,0,0);
        function test(f) {
            let s=0;
            for(let i=0;i<128;++i) s+=f(i);
            return s;
        }
        test(hot);
    "#, "arrow.js").unwrap();
    let test = rt.get_global("test").as_obj().unwrap();
    let hot = rt.get_global("hot");
    let cold = rt.get_global("cold");
    let ready = |rt: &mut JsRuntime| rt.with_context(None, |cx| {
        Ok(cx.vm.jit_closure_ready(cold.as_obj().unwrap()))
    }).unwrap();
    rt.collect_garbage(None);
    rt.set_jit_backend(Some(jit.clone()));
    rt.set_budget(JsBudget { ops_remaining: 4120, ..rt.budget() });
    assert_eq!(rt.call_function(test, JsValue::UNDEFINED, &[hot], None).unwrap().as_int(), Some(8512));
    assert!(jit.stats().tier2_inlined > 0, "{:?}", jit.stats());
    rt.eval("set(4)", "mutate.js").unwrap();
    assert!(!ready(&mut rt));
    assert_eq!(rt.call_function(test, JsValue::UNDEFINED, &[cold], None).unwrap().as_int(), Some(9280));
    assert!(ready(&mut rt));
}

#[test]
fn immediate_factory_retries_before_observable_coercion() {
    inline_case(r#"
        function make(x){return function(y){return x+y;};}
        var count=0, o={valueOf(){count++;return 13;}};
        function test() {
            let s=0;
            for (let i=0; i<128; ++i) {
                let f=make(i===80?o:i&7);
                s+=f(i&15);
            }
            return [s,count].join();
        }
    "#, 2, false, 97);
}

#[test]
fn materialized_frames_return_through_a_native_caller() {
    inline_case(r#"
        function add(o,x) { o.n=o.n+1; return o.item.v+x; }
        function middle(o,x) { return add(o,x)*3; }
        function loop(o) {
            let s=0;
            for (let i=0;i<100;i++) {
                if (i===61) o.item={extra:2,v:7};
                s+=middle(o,i);
            }
            return s;
        }
        function invoke(o) { return 1+loop(o); }
        function test() {
            let o={n:0,item:{v:1}};
            return [invoke(o),o.n].join();
        }
    "#, 2, true, 213);
}

#[test]
fn recursive_entry_pays_once_and_preserves_depth_limit() {
    inline_case(r#"
        function count(n) { if (n<1) return n; return 1+count(n-1); }
        function test() {
            let s=0;
            try {
                for (let i=0; i<120; ++i) s+=count(i===75?48:i&7);
            } catch(e) { return [s,e.name,e.stack].join(); }
            return s;
        }
    "#, 1, false, 137);
}

#[test]
fn inlined_loop_polls_restore_mutated_fields_and_induction_state() {
    let source = r#"
        function accumulate(o,n) {
            for(let i=0;i<n;++i) o.x=(o.x+i)|0;
            return o.x;
        }
        function test() {
            let a={x:1}, b={extra:2,x:3}, s=0;
            for(let i=0;i<100;++i) s+=accumulate(i===60?b:a,4);
            return [s,a.x,b.x].join();
        }
    "#;
    for fuel in [143, 4122] { inline_case(source, 1, true, fuel); }
}

#[test]
fn nested_entries_check_the_poll_before_charging_actual_calls() {
    let source = r#"
        function scale(x) { return x * 0.5; }
        function choose(i,x) { if (i & 1) return x; return scale(x); }
        function test() {
            let s=0;
            for (let i=0;i<2000;++i) s+=choose(i,i+0.25);
            return s;
        }
    "#;
    for fuel in [137, 8194] { inline_case(source, 2, false, fuel); }
}

#[test]
fn scalar_fields_follow_aliases_and_guard_the_live_constructor_prototype() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function Point(x,y) { this.y=y; this.x=x; }
        function run() {
            let s=0;
            for (let i=0;i<64;i++) {
                let p=new Point(i+1,i+4), q={a:p.x,b:p.y}, alias=q;
                alias.a=q.a+2;
                s=(s+q.a+q.b)|0;
            }
            return s;
        }
    "#, "point.js").unwrap();
    let run = rt.get_global("run").as_obj().unwrap();
    let call = |rt: &mut JsRuntime, fuel| {
        rt.set_budget(JsBudget { ops_remaining: fuel, ..rt.budget() });
        let result = rt.call_function(run, JsValue::UNDEFINED, &[], None).unwrap();
        (result.as_int(), rt.last_ops_used())
    };
    let expected = call(&mut rt, 4114);
    assert_eq!(expected.0, Some(4480));
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(call(&mut rt, 4114), expected);
    let before = rt.heap_stats();
    let entries = jit.stats().tier2_entries;
    assert_eq!(call(&mut rt, 4500), expected);
    let after = rt.heap_stats();
    assert!(jit.stats().tier2_entries > entries, "{:?}", jit.stats());
    assert_eq!((after.objects, after.gc_runs), (before.objects, before.gc_runs));
    rt.collect_garbage(None);
    let promoted = jit.stats();
    let live = rt.heap_stats().objects;
    assert_eq!(call(&mut rt, 4500), expected);
    assert!(jit.stats().tier2_entries > promoted.tier2_entries);
    assert_eq!(jit.stats().tier2_installs, promoted.tier2_installs);
    assert_eq!(rt.heap_stats().objects, live);
    rt.eval(r#"
        var saved;
        Point.prototype = {set x(v) { this.other=v; saved=this; }};
    "#, "proto.js").unwrap();
    assert_eq!(call(&mut rt, 4500).0, Some(0));
    let checked = rt.eval(r#"
        Object.getPrototypeOf(saved)===Point.prototype &&
        Object.keys(saved).join()==='y,other' && saved.y===67 && saved.other===64
    "#, "check.js").unwrap();
    assert_eq!(checked.as_bool(), Some(true));
    drop(rt);
    let stats = jit.stats();
    assert!(stats.tier2_deopts > 0);
    assert_eq!((stats.live_code_mappings, stats.mapped_bytes), (0, 0));
}

#[test]
fn scalar_and_escaping_calls_sharing_a_constructor_keep_the_live_guard() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function Item(a, b) { this.left=a; this.right=b; }
        function combine() {
            let sum=0;
            for (let i=0;i<64;i++) {
                let t=new Item(i,1);
                sum=(sum+t.left+t.right)|0;
            }
            return new Item(sum,2);
        }
        combine();
    "#, "item.js").unwrap();
    let f = rt.get_global("combine").as_obj().unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let promoted = |rt: &mut JsRuntime| rt.with_context(None, |cx| {
        let id = cx.vm.closure_func(f).unwrap();
        Ok(cx.vm.jit_dispatch()[id.0 as usize].flags & JIT_FN_TIER2 != 0)
    }).unwrap();
    for _ in 0..2 {
        rt.set_budget(JsBudget { ops_remaining: 4114, ..rt.budget() });
        let result = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
        assert!(result.is_object());
    }
    assert!(promoted(&mut rt), "{:?}", jit.stats());
    rt.collect_garbage(None);
    assert!(!promoted(&mut rt));
    rt.eval("Item.prototype = {set right(v){this.extra=v+1;}};", "set.js").unwrap();
    let value = rt.eval("var t=combine(); t.extra===3 && t.right===undefined && t.left===0;", "observe.js").unwrap();
    assert_eq!(value.as_bool(), Some(true));
}

#[test]
fn changing_constructor_results_resume_at_the_first_accessor() {
    let source = r#"
        var a={}, b={}, c={}, d={}, hits=0, saved;
        var special=Object.create({
            set x(v){ ++hits; saved=this; this.z=v*3; },
            get x(){ return this.z; }
        });
        function Wrap(o) { return o; }
        function extend(o,v) {
            let item=new Wrap(o);
            item.x=v;
            item.y=item.x+1;
            return item.x+item.y;
        }
    "#;
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(source, "extend.js").unwrap();
        let f = rt.get_global("extend").as_obj().unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut values = Vec::new();
        for (i, name) in ["a","b","c","d","special"].into_iter().enumerate() {
            let obj = rt.get_global(name);
            let budget = if i < 2 { 4150 } else { makepad_js::jit::POLL_MASK+1 };
            rt.set_budget(JsBudget { ops_remaining: budget, ..rt.budget() });
            let args = [obj, JsValue::from_i32(i as i32+1)];
            let result = rt.call_function(f, JsValue::UNDEFINED, &args, None).unwrap();
            values.push((result.as_int(), rt.last_ops_used()));
        }
        let ok = rt.eval("hits===1 && saved===special && saved.y===16", "check.js").unwrap();
        assert_eq!(ok.as_bool(), Some(true));
        if native {
            assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats());
            assert_eq!(jit.stats().tier2_deopts, 0, "{:?}", jit.stats());
        }
        values
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn assignment_transition_stops_at_an_inherited_setter() {
    inline_case(r#"
        var saved, hits=0, items=[];
        for(let i=0;i<80;i++) items.push({x:i});
        var descriptor={
            configurable:true,
            set(v){++hits; saved=this; this.z=v+5},
            get(){return this.z}
        };
        function put(o,x) { o.y=x; return o; }
        function test() {
            let s=0;
            for(let i=0;i<80;i++) {
                if(i===50) Object.defineProperty(Object.prototype, "y", descriptor);
                let o=put(items[i],i+1);
                s+=o.x+o.y;
            }
            return [s,hits,saved.x,saved.y,Object.keys(saved)].join();
        }
    "#, 1, true, 4114);
}

#[test]
fn escaping_literal_keeps_earlier_fields_across_coercion() {
    inline_case(r#"
        var calls=0, setters=0;
        Object.defineProperty(Object.prototype, "text", {set(v){++setters}});
        var special={toString(){++calls;return "late"}};
        function make(value) { return {value, text:"["+value+"]"}; }
        function test() {
            let s=0, saved;
            for(let i=0;i<80;i++) {
                let part=make(i===54 ? special : "ok");
                if(part.value===special) saved=part;
                if(part.text==="[ok]") s++;
            }
            return [s,calls,setters,saved.value===special,saved.text,Object.keys(saved)].join();
        }
    "#, 1, true, 4114);
}

#[test]
fn shared_constructor_checks_revalidate_each_target_and_mutation() {
    compare(r#"
        function A(x){this.x=x}
        function B(x){this.x=x+10}
        var target=A;
        function test(warm) {
            let s=0;
            for(let i=0;i<100;i++) {
                if(i===50 && !warm) target=B;
                let p=new A(i), q=new target(i+1);
                s+=p.x+q.x;
            }
            return s;
        }
        test(true);
    "#, 4114, true);
    compare(r#"
        function A(x){this.x=x}
        var other={set x(v){this.x2=v+5},get x(){return this.x2}};
        function test(warm) {
            let s=0;
            for(let i=0;i<100;i++) {
                let proto=i===50 && !warm ? other : A.prototype;
                let p=new A(i);
                A.prototype=proto;
                let q=new A(i+1);
                s+=p.x+q.x;
            }
            return s;
        }
        test(true);
    "#, 4114, true);
}

#[test]
fn returned_field_proofs_observe_writes_through_inline_arguments() {
    inline_case(r#"
        function Pair(x,y) { this.x=x; this.y=y; }
        function build(i) { return new Pair(i,i+1); }
        function dot(v) { return this.x*v.x+this.y*v.y; }
        function change(v) { v.x=v.x+3; }
        Pair.prototype.dot=dot;
        var other={y:5,x:3};
        function test() {
            let s=0;
            for(let i=0;i<100;i++) {
                let p=build(i);
                s+=p.dot(other);
                change(p);
                s+=p.dot(other)+p.x;
            }
            return s;
        }
    "#, 4, false, 4900);
}

#[test]
fn returned_constructor_folds_through_read_only_methods_and_self_aliases() {
    let source = r#"
        function Pair(x,y) { this.x=x; this.y=y; }
        function make(i) { return new Pair(i,i+1); }
        function dot(v) { return this.x*v.x+this.y*v.y; }
        Pair.prototype.dot=dot;
        var other=new Pair(2,3);
        function test() {
            let sum=0;
            for(let i=0;i<64;i++) {
                let p=make(i), a=p.dot(other), b=p.dot(p);
                sum+=a+b;
            }
            return sum;
        }
    "#;
    inline_case(source, 3, false, 137);
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(source, "methods.js").unwrap();
    let f = rt.get_global("test").as_obj().unwrap();
    let call = |rt: &mut JsRuntime, ops_remaining| {
        rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
        let value = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
        (value.as_int(), rt.last_ops_used())
    };
    let shallow = |rt: &mut JsRuntime| {
        let normal = rt.budget();
        rt.set_budget(JsBudget { ops_remaining: 4600, max_call_depth: 2, ..normal });
        let error = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap_err();
        let used = rt.last_ops_used();
        rt.set_budget(normal);
        (rt.describe_exception(&error), used)
    };
    let expected = call(&mut rt, 4114);
    let limited = shallow(&mut rt);
    assert_eq!(expected.0, Some(185056));
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(call(&mut rt, 4114), expected);
    let before = rt.heap_stats();
    assert_eq!(call(&mut rt, 4600), expected);
    let after = rt.heap_stats();
    assert!(jit.stats().tier2_inlined >= 3, "{:?}", jit.stats());
    assert_eq!((after.objects, after.gc_runs), (before.objects, before.gc_runs));
    assert_eq!(shallow(&mut rt), limited);
    rt.eval(r#"
        var saved, calls=0;
        Object.defineProperty(Pair.prototype, "dot", {get(){ ++calls; saved=this; return dot; }});
    "#, "replace.js").unwrap();
    assert_eq!(call(&mut rt, 4600), (expected.0, expected.1+128));
    let ok = rt.eval("calls===128 && saved.x===63 && saved.y===64 && saved instanceof Pair", "saved.js").unwrap();
    assert_eq!(ok.as_bool(), Some(true));
    assert!(jit.stats().tier2_deopts > 0);
}

#[test]
fn a_late_coercion_replays_the_unpaid_creator_and_methods_once() {
    let source = r#"
        function Pair(x,y) { this.x=x; this.y=y; }
        function make(i,y) { return new Pair(i,y); }
        function first() { return this.x; }
        function second(v) { return this.y+v.x; }
        Pair.prototype.first=first;
        Pair.prototype.second=second;
        var calls=0, saved;
        var trap={valueOf(){ ++calls; saved=second.arguments[0]; return 7; }};
        function test() {
            let sum=0;
            for(let i=0;i<80;i++) {
                let p=make(i,i===56?trap:i+1), a=p.first(), b=p.second(p);
                sum+=a+b;
            }
            return [sum,calls,saved.x,saved.y===trap,saved instanceof Pair].join();
        }
    "#;
    let mut rt = JsRuntime::new();
    rt.eval(source, "coercion.js").unwrap();
    let result = rt.eval("test()", "check.js").unwrap();
    assert_eq!(rt.to_rust_string(result).unwrap(), "9510,1,56,true,true");
    inline_case(source, 3, false, 4700);
}

#[test]
fn returning_an_explicit_alias_requires_a_real_receiver() {
    inline_case(r#"
        function Box(x) { this.x=x; }
        function make(i) { return new Box(i); }
        Box.prototype.select=function(v) { return v; };
        function test() {
            let s=0;
            for(let i=0;i<100;i++) {
                let b=make(i), saved=b.select(b);
                s+=saved.x;
            }
            return s;
        }
    "#, 2, false, 4122);
}

#[test]
fn returned_constructor_field_is_scalar_until_its_prototype_changes() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function Point(x,y) { this.x=x; this.y=y; }
        function make(i) { return new Point(i,i+1); }
        function run() {
            let s=0;
            for(let i=0;i<64;i++) s+=make(i).y;
            return s;
        }
    "#, "returned.js").unwrap();
    let f = rt.get_global("run").as_obj().unwrap();
    let call = |rt: &mut JsRuntime, ops_remaining| {
        rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
        let value = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
        (value.as_int(), rt.last_ops_used())
    };
    let expected = call(&mut rt, 4114);
    assert_eq!(expected.0, Some(2080));
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(call(&mut rt, 4114), expected);
    let before = rt.heap_stats();
    assert_eq!(call(&mut rt, 4600), expected);
    let after = rt.heap_stats();
    assert!(jit.stats().tier2_inlined > 0, "{:?}", jit.stats());
    assert_eq!((after.objects, after.gc_runs), (before.objects, before.gc_runs));
    rt.eval(r#"
        var saved, hits=0;
        Point.prototype={
            set y(v){++hits; saved=this; this.changed=v+1;},
            get y(){return this.changed;}
        };
    "#, "override.js").unwrap();
    assert_eq!(call(&mut rt, 4600).0, Some(2144));
    assert_eq!(rt.get_global("hits").as_int(), Some(64));
    assert_eq!(rt.eval("saved.x+saved.y","saved.js").unwrap().as_int(), Some(128));
    assert!(jit.stats().tier2_inline_deopts > 0, "{:?}", jit.stats());
}

#[test]
fn nested_scalar_aliases_in_virtual_frames_share_unpaid_entries() {
    let source = r#"
        function Point(x,y) { this.y=y; this.x=x; }
        function Box(v) { this.value=v; }
        function NumberBox() { this.init.apply(this, arguments); }
        function init(v) { if (!v) v=0; this.value=v; }
        NumberBox.prototype={init};
        function project(i) {
            let p=new Point(i,i+1), box=new Box({p});
            box.value.p.x=i+2;
            return p.x+box.value.p.y;
        }
        function test() {
            let s=0;
            for(let i=0;i<64;i++) {
                let n=new NumberBox(project(i));
                s=(s+n.value)|0;
            }
            return s;
        }
    "#;
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(source, "nested.js").unwrap();
    let f = rt.get_global("test").as_obj().unwrap();
    let call = |rt: &mut JsRuntime, ops_remaining| {
        rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
        let value = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
        (value.as_int(), rt.last_ops_used())
    };
    let expected = call(&mut rt, 4114);
    assert_eq!(expected.0, Some(4224));
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(call(&mut rt, 4114), expected);
    let before = rt.heap_stats();
    assert_eq!(call(&mut rt, 4600), expected);
    let after = rt.heap_stats();
    assert!(jit.stats().tier2_inlined > 0, "{:?}", jit.stats());
    assert_eq!((after.objects, after.gc_runs), (before.objects, before.gc_runs));
    rt.eval("var hits=0; NumberBox.prototype.init=function(v){++hits; this.value=v+1}", "write.js").unwrap();
    assert_eq!(call(&mut rt, 4600), (Some(4288), expected.1));
    assert_eq!(rt.get_global("hits").as_int(), Some(64));
    assert!(jit.stats().tier2_deopts > 0, "{:?}", jit.stats());
    for fuel in [39, 40, 41] { inline_case(source, 1, false, fuel); }
}

#[test]
fn scalar_side_exit_replays_only_unpaid_construction() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        rt.eval(r#"
            var calls=0, special={valueOf(){ calls++; return 11; }};
            function Pair(x,y){ this.x=x; this.y=y; }
            function run() {
                let s=0;
                for(let i=0;i<100;i++) {
                    let x=i===40?special:i;
                    let p=new Pair(x,i+1), q={a:p.x+1,b:p.y};
                    s+=q.a+q.b;
                }
                return [s,calls].join();
            }
        "#, "coercion.js").unwrap();
        let f = rt.get_global("run").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let results = [4114, 4500, 137].map(|ops_remaining| {
            rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &[], None);
            let used = rt.last_ops_used();
            let text = match value {
                Ok(v) => rt.to_rust_string(v).unwrap(),
                Err(e) => rt.describe_exception(&e),
            };
            (text, used)
        });
        if native {
            let stats = jit.stats();
            assert!(stats.tier2_entries > 0 && stats.tier2_deopts > 0, "{stats:?}");
        }
        results
    };
    let expected = run(false);
    assert_eq!(expected[0].0, "10071,1");
    assert_eq!(run(true), expected);
}

#[test]
fn guarded_method_chain_rechecks_html_dda_and_the_live_callee() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    makepad_js::conformance::install_test262_host(&mut rt);
    let proxy = rt.with_context(None, |cx| Ok(cx.vm.alloc_html_dda_proxy(None, None))).unwrap();
    rt.set_global("proxy", JsValue::from_obj(proxy));
    rt.eval(r#"
        function step() { return this.n+1; }
        var proto={step}, child=Object.create(proto), root={child}, calls=0;
        var dda=$262.IsHTMLDDA;
        Object.setPrototypeOf(dda, proto);
        child.n=7;
        dda.n=9;
        function read(o) {
            let v;
            for(let i=0;i<80;i++) {
                if (o.child != null) v=o.child.step();
                else v=77;
            }
            return v;
        }
        read(root);
    "#, "truth.js").unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let root = rt.get_global("root");
    let f = rt.get_global("read").as_obj().unwrap();
    let read = |rt: &mut JsRuntime| {
        rt.set_budget(JsBudget { ops_remaining: 4114, ..rt.budget() });
        rt.call_function(f, JsValue::UNDEFINED, &[root], None).unwrap().as_int()
    };
    for _ in 0..8 { assert_eq!(read(&mut rt), Some(8)); }
    assert!(jit.stats().tier2_inlined > 0, "{:?}", jit.stats());
    for name in ["dda", "proxy", "null", "undefined"] {
        rt.eval(&format!("root.child={name}"), "receiver.js").unwrap();
        assert_eq!(read(&mut rt), Some(77));
    }
    rt.eval("root.child=child; child.n=41; proto.step=function(){++calls;return this.n-2}", "callee.js").unwrap();
    assert_eq!(read(&mut rt), Some(39));
    assert_eq!(rt.get_global("calls").as_int(), Some(80));
}

#[test]
fn nested_initialization_checks_the_live_path_depth_and_fuel() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function Leaf() { this.init.apply(this, arguments); }
            function leaf(x,y) { this.x=x;this.y=y; }
            Leaf.prototype={init:leaf};
            var ns={Leaf}, calls=0;
            function Branch() { this.init.apply(this, arguments); }
            function branch() { this.data=new ns.Leaf(2,3); }
            Branch.prototype={init:branch};
            function test() {
                let s=0;
                for(let i=0;i<80;i++) {
                    let p=new Branch();
                    s+=p.data.x;
                }
                return s;
            }
            test();
        "#, "nested-init.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let f = rt.get_global("test").as_obj().unwrap();
        let mut values = Vec::new();
        for (i,(ops_remaining,max_call_depth)) in [(4114,20),(4300,20),(9,20),(4980,3),(4980,20),(4980,20)].into_iter().enumerate() {
            if i == 5 {
                rt.eval("ns.Leaf=function(x){ ++calls; this.x=x+7 }", "change.js").unwrap();
            }
            rt.set_budget(JsBudget { ops_remaining, max_call_depth, ..rt.budget() });
            let result = rt.call_function(f, JsValue::UNDEFINED, &[], None);
            let used = rt.last_ops_used();
            let text = match result {
                Ok(v) => rt.to_rust_string(v).unwrap(),
                Err(e) => rt.describe_exception(&e),
            };
            values.push((text, used));
        }
        assert_eq!(rt.get_global("calls").as_int(), Some(80));
        if native { assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats()); }
        values
    };
    let expected = run(false);
    assert_eq!(expected[0].0, "160");
    assert_eq!(expected[5].0, "720");
    assert_eq!(run(true), expected);
}

#[test]
fn product_and_integer_sum_guard_the_full_result_before_boxing() {
    for (x,y,z,expr) in [
        (1_073_741_824, 2, -1, "z+x*y"),
        (i32::MIN, -1, -1, "x*y+z"),
        (-9, 0, 0, "x*y+z"),
        (i32::MAX, i32::MAX, 1, "(z+x*y)|0"),
        (i32::MAX, 1, 23, "x*y+z"),
    ] {
        let run = |native| {
            let mut rt = JsRuntime::new();
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            rt.eval(&format!(r#"
                var a=Array(80).fill(3), b=Array(80).fill(4), c=Array(80).fill(5), out=Array(80).fill(0);
                function test() {{
                    let n=80,i=0;
                    while(--n>=0) {{
                        let x=a[i]|0, y=b[i]|0, z=c[i]|0;
                        out[i++]={expr};
                    }}
                    let v=out[79];
                    return [i,n,out[78],v,1/v].join();
                }}
                a[79]={x}; b[79]={y}; c[79]={z};
            "#), "wide.js").unwrap();
            let f = rt.get_global("test").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let values = [4110,4118,4650].map(|ops_remaining| {
                rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
                let value = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
                let used = rt.last_ops_used();
                (rt.to_rust_string(value).unwrap(),used)
            });
            if native { assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats()); }
            values
        };
        assert_eq!(run(true),run(false),"{x} {y} {z} {expr}");
    }
}

#[test]
fn tail_replacement_restores_inline_frames_to_the_direct_caller() {
    let run = |native, name: &str| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var obj={n:1,seen:0}, calls=0;
            function read(o) { o.seen++; return o.n; }
            function sum(o) {
                let n=0;
                for(let i=0;i<80;i++) n+=read(o);
                return n;
            }
            function forward(o) { "use strict"; return sum(o); }
            function short(o) {
                let a=o.seen, b=o.n, c=a+b;
                return c+forward(o);
            }
            function long(o) {
                let a=o.seen, b=o.n, c=a+b;
                c+=a+b; c+=a-b; c+=a*b; c+=a-b;
                return c+forward(o);
            }
        "#, "tail.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let f = rt.get_global(name).as_obj().unwrap();
        let arg = rt.get_global("obj");
        let call = |rt: &mut JsRuntime| {
            rt.set_budget(JsBudget { ops_remaining: 4114, ..rt.budget() });
            let v = rt.call_function(f, JsValue::UNDEFINED, &[arg], None).unwrap();
            (v.as_int(), rt.last_ops_used())
        };
        let before = call(&mut rt);
        let warm = call(&mut rt);
        rt.eval("Object.defineProperty(obj,'n',{get(){return ++calls}})", "mutate.js").unwrap();
        let after = call(&mut rt);
        assert_eq!(rt.get_global("calls").as_int(), Some(81));
        assert_eq!(rt.eval("obj.seen", "seen.js").unwrap().as_int(), Some(240));
        if native { assert!(jit.stats().tier2_inline_deopts > 0, "{:?}", jit.stats()); }
        [before, warm, after]
    };
    // The caller's PC can be either inside or beyond the replacement's bytecode.
    for name in ["short", "long"] {
        assert_eq!(run(true, name), run(false, name));
    }
}

#[test]
fn unchanged_root_parameters_survive_cold_nested_frame_exits() {
    let source = r#"
        var obj={n:1,seen:0}, calls=0;
        function read(o,unused,x,missing) {
            o.seen++;
            return x+o.n+(missing===undefined?0:1);
        }
        function test(o,x,y) {
            let n=0;
            for(let i=0;i<80;i++) {
                n+=read(o,y,x);
            }
            return [n,o===obj,1/x,y].join();
        }
    "#;
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(source, "unchanged.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let f = rt.get_global("test").as_obj().unwrap();
        let params = [rt.get_global("obj"),rt.eval("-0","zero.js").unwrap(), JsValue::from_i32(42)];
        let call = |rt: &mut JsRuntime| {
            rt.set_budget(JsBudget { ops_remaining: 4114, ..rt.budget() });
            let result = rt.call_function(f, JsValue::UNDEFINED, &params, None).unwrap();
            let used = rt.last_ops_used();
            (rt.to_rust_string(result).unwrap(),used)
        };
        let before = call(&mut rt);
        assert_eq!(before.0, "80,true,-Infinity,42");
        rt.eval("Object.defineProperty(obj,'n',{get(){return ++calls}})", "mutate.js").unwrap();
        let after = call(&mut rt);
        assert_eq!(after.0, "3240,true,-Infinity,42");
        assert_eq!(rt.get_global("calls").as_int(), Some(80));
        assert_eq!(rt.eval("obj.seen", "seen.js").unwrap().as_int(), Some(160));
        if native { assert!(jit.stats().tier2_inline_deopts > 0, "{:?}", jit.stats()); }
        [before,after]
    };
    assert_eq!(run(true),run(false));
}

#[test]
fn live_global_slot_keeps_values_lexical_shadowing_and_rebinding() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var other=12;
            globalThis.g=2;
            function read(){return g+other;}
            function test() {
                let s=0;
                for(let i=0;i<80;i++) {
                    s+=g+read();
                }
                return s;
            }
            test();
        "#, "global.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let f = rt.get_global("test").as_obj().unwrap();
        let mut values = Vec::new();
        for update in ["", "g=7", "delete globalThis.g; globalThis.h=1; globalThis.g=6", "let g=4"] {
            if !update.is_empty() { rt.eval(update,"update.js").unwrap(); }
            rt.set_budget(JsBudget { ops_remaining: 4114, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
            values.push((value.as_int(),rt.last_ops_used()));
        }
        if native { assert!(jit.stats().tier2_inlined > 0, "{:?}", jit.stats()); }
        values
    };
    let expected = run(false);
    assert_eq!(expected.iter().map(|v| v.0).collect::<Vec<_>>(), [Some(1280),Some(2080),Some(1920),Some(1600)]);
    assert_eq!(run(true),expected);
}

#[test]
fn guarded_method_arms_keep_the_normal_call_for_other_targets() {
    inline_case(r#"
        function light(i) { return this.bias+i; }
        function heavy(i) {
            ++this.calls;
            return this.bias+i+arguments.length;
        }
        let a=Object.create({m:light}), b=Object.create({m:heavy});
        a.bias=2;
        b.bias=7;
        b.calls=0;
        var rows=[a,b];
        function test() {
            let sum=0;
            for(let i=0;i<80;i++) {
                let v=rows[i&1];
                sum+=v.m(i);
            }
            return [sum,rows[1].calls].join();
        }
    "#, 1, false, 4114);
}

#[test]
fn guarded_methods_keep_sloppy_boxing_and_foreign_realms() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var bias=1;
            function read(){ return typeof this==="object" ? bias : 99; }
            var p={read}, q={read}, a=Object.create(p), b=Object.create(q);
            String.prototype.read=read;
            var rows=[a,b];
            function test() {
                let v=0;
                for(let i=0;i<80;i++) {
                    let r=rows[i&1];
                    v+=r.read()+r.read();
                }
                return v;
            }
            test();
        "#, "receiver.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let f = rt.get_global("test").as_obj().unwrap();
        let call = |rt: &mut JsRuntime| {
            rt.set_budget(JsBudget { ops_remaining: 4114, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
            (value.as_int(), rt.last_ops_used())
        };
        let mut values = vec![call(&mut rt)];
        if native { assert!(jit.stats().tier2_inlined >= 2, "{:?}", jit.stats()); }
        let realm = rt.with_context(None, |cx| {
            let realm = cx.vm.current_realm();
            let (id, _) = cx.vm.create_realm_id();
            cx.vm.switch_realm(id);
            Ok(realm)
        }).unwrap();
        rt.eval("var bias=3; function read(){return bias}", "other.js").unwrap();
        let method = rt.get_global("read");
        rt.with_context(None, |cx| { cx.vm.switch_realm(realm); Ok(()) }).unwrap();
        rt.set_global("foreign", method);
        rt.eval("q.read=foreign", "replace.js").unwrap();
        values.push(call(&mut rt));
        rt.eval("rows[1]='x'", "primitive.js").unwrap();
        for _ in 0..2 { values.push(call(&mut rt)); }
        values
    };
    let expected = run(false);
    assert_eq!(expected.iter().map(|v| v.0).collect::<Vec<_>>(), [Some(160), Some(320), Some(160), Some(160)]);
    assert_eq!(run(true), expected);
}

#[test]
fn global_updates_retry_once_at_a_changed_setter_or_strict_assignment() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            globalThis.counter=1;
            var reads=0, writes=0, other=0, box={n:0};
            function test() {
                "use strict";
                let sum=0;
                for(let i=0;i<80;i++) {
                    sum+=counter++;
                    box.n++;
                }
                return [sum,counter,box.n,reads,writes].join();
            }
            test();
        "#, "global.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let f = rt.get_global("test").as_obj().unwrap();
        let mut values = Vec::new();
        for update in [
            "",
            "counter=2147483640; box.n=-0.5",
            "Object.defineProperty(globalThis,'counter',{get(){++reads;return other},set(v){++writes;other=v},configurable:true})",
            "Object.defineProperty(globalThis,'counter',{value:4,writable:false})",
        ] {
            if !update.is_empty() { rt.eval(update,"update.js").unwrap(); }
            rt.set_budget(JsBudget { ops_remaining: 4114, ..rt.budget() });
            let result = rt.call_function(f, JsValue::UNDEFINED, &[], None);
            let used = rt.last_ops_used();
            let text = match result {
                Ok(v) => rt.to_rust_string(v).unwrap(),
                Err(e) => rt.describe_exception(&e),
            };
            values.push((text,used));
        }
        assert_eq!(rt.get_global("writes").as_int(),Some(80));
        assert_eq!(rt.get_global("reads").as_int(),Some(81));
        if native { assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats()); }
        values
    };
    let expected = run(false);
    assert_eq!(expected[2].0, "3160,80,159.5,81,80");
    assert!(expected[3].0.contains("TypeError"), "{expected:?}");
    assert_eq!(run(true),expected);
}

#[test]
fn method_field_reload_after_write_and_prototype_override() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function plus(k){return this.n+k}
            var proto={plus}, row=Object.create(proto), calls=0;
            row.n=1;
            function sum(o) {
                let v=0;
                for(let i=0;i<80;i++) {
                    v+=o.plus(i);
                    o.n=i;
                }
                return v;
            }
            sum(row);
        "#, "method.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let row = rt.get_global("row");
        let f = rt.get_global("sum").as_obj().unwrap();
        let mut values = Vec::new();
        for change in [
            "row.n=5", "row.n=21", "row.n=4;proto.plus=function(k){++calls;return this.n-k}",
            "Object.defineProperty(row,'n',{get(){++calls;return 3}, set(v){++calls}})"
        ] {
            rt.eval(change, "change.js").unwrap();
            rt.set_budget(JsBudget { ops_remaining: 4114, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &[row], None).unwrap();
            values.push((value.as_int(),rt.last_ops_used(),rt.get_global("calls").as_int()));
        }
        if native { assert!(jit.stats().tier2_inlined > 0, "{:?}", jit.stats()); }
        values
    };
    let expected = run(false);
    assert_eq!(expected[2].2, Some(80));
    assert_eq!(expected[3].2, Some(320));
    assert_eq!(run(true),expected);
}

#[test]
fn effectful_inline_call_preserves_only_the_last_alias_write() {
    inline_case(r#"
        function step(a,b,k) {
            let v=a.n+this.n;
            b.n=k;
            this.n=v+b.n;
            return a.n;
        }
        let proto={step}, first=Object.create(proto), second=Object.create(proto);
        first.n=3;second.n=7;
        function test() {
            let s=0;
            for(let i=0;i<80;i++) {
                let a=i&1?first:second,b=i&2?first:second;
                let x=first.n+a.n+b.n;
                let y=first.step(a,b,i);
                s+=x+y+first.n+a.n+b.n;
                first.n=i;
            }
            return s;
        }
        test();
    "#, 1, false, 4114);
}

#[test]
fn retrying_delegates_keep_their_own_live_receiver_ics() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function size(){return this.data.size()}
            function get(i){return this.data.get(i)}
            var table={size(){return this.a.length},get(i){return this.a[i&1]}};
            var p={size,get}, d=Object.create(table), w=Object.create(p), hits=0;
            d.a=[1,3];w.one=1;w.data=d;
            function sum(){
                let n=0;
                for(let i=0;i<80;i++) n+=this.size()+this.get(i)+this.size();
                return n;
            }
            sum.call(w);
        "#, "retry.js").unwrap();
        let f = rt.get_global("sum").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let installed = |rt: &mut JsRuntime| rt.with_context(None, |cx| {
            let id = cx.vm.closure_func(f).unwrap();
            Ok(cx.vm.jit_dispatch()[id.0 as usize].flags & JIT_FN_TIER2 != 0)
        }).unwrap();
        let mut values = Vec::new();
        for change in ["", "w=Object.create(p);w.two=2;w.data=d",
            "w=Object.create(p);Object.defineProperty(w,'data',{get(){++hits;return d}})"]
        {
            if !change.is_empty() { rt.eval(change, "renew.js").unwrap(); }
            let poll = makepad_js::jit::POLL_MASK + 1;
            for ops_remaining in [2000, poll, poll, poll] {
                let w = rt.get_global("w");
                rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
                let value = rt.call_function(f,w,&[],None).unwrap();
                values.push((value.as_int(),rt.last_ops_used(),rt.get_global("hits").as_int()));
            }
            if values.len()==12 { break; }
            if native { assert!(installed(&mut rt), "{values:?} {:?}", jit.stats()); }
            rt.eval("w=null","drop.js").unwrap();
            rt.collect_garbage(None);
            if native { assert_eq!(installed(&mut rt),values.len()==8, "{:?}", jit.stats()); }
        }
        values
    };
    let expected = run(false);
    assert_eq!(expected[0].0, Some(480));
    assert_eq!(expected[11].2, Some(960));
    assert_eq!(run(true),expected);
}

#[test]
fn retrying_polymorphic_dispatch_preserves_new_implementations() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var first={step(){this.n+=1}}, second={step(){this.n+=2}};
            var a=Object.create(first), b=Object.create(second), d=[a,b], hits=0;
            a.n=0; b.n=0;
            var p={get(i){return this.data[i&1]}}, w=Object.create(p);
            w.one=1;w.data=d;
            function sum(){
                let n=0;
                for(let i=0;i<80;i++) {
                    let x=this.get(i);
                    x.step();
                    n+=x.n;
                }
                return n;
            }
            sum.call(w);
        "#, "poly.js").unwrap();
        let f = rt.get_global("sum").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let installed = |rt: &mut JsRuntime| rt.with_context(None, |cx| {
            let id = cx.vm.closure_func(f).unwrap();
            Ok(cx.vm.jit_dispatch()[id.0 as usize].flags & JIT_FN_TIER2 != 0)
        }).unwrap();
        let mut values = Vec::new();
        for change in ["", "w=Object.create(p);w.two=2;w.data=d",
            "second.step=function(){++hits;this.n+=arguments.length+7}"]
        {
            if !change.is_empty() { rt.eval(change, "renew.js").unwrap(); }
            let poll = makepad_js::jit::POLL_MASK + 1;
            for ops_remaining in [2000,poll,poll,poll] {
                let w = rt.get_global("w");
                rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
                let value = rt.call_function(f,w,&[],None).unwrap();
                values.push((value.as_int(),rt.last_ops_used(),rt.get_global("hits").as_int()));
            }
            if native { assert!(installed(&mut rt), "{values:?} {:?}", jit.stats()); }
            if values.len()==4 {
                rt.eval("w=null","drop.js").unwrap();
                rt.collect_garbage(None);
                if native { assert!(!installed(&mut rt)); }
            }
        }
        values
    };
    let expected = run(false);
    assert_eq!(expected[11].2, Some(160));
    assert_eq!(run(true),expected);
}

#[test]
fn live_receiver_name_groups_distinguish_siblings_and_alias_writes() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut values = Vec::new();
        for (name, change) in [("a", ""), ("b", ""), ("a", "o.a+=5;")] {
            rt.with_context(None, |cx| {
                let (id, _) = cx.vm.create_realm_id();
                cx.vm.switch_realm(id);
                Ok(())
            }).unwrap();
            rt.eval(&format!(r#"
                function left(){{return this.a}}
                function right(){{return this.{name}}}
                var p={{left,right}}, w=Object.create(p);
                w.first=1;w.a=3;w.b=7;
                function pair(o){{let x=this.left();{change}return x*100+this.right()}}
                pair.call(w,w);
            "#), "live-names.js").unwrap();
            let f = rt.get_global("pair").as_obj().unwrap();
            let installed = |rt: &mut JsRuntime| rt.with_context(None, |cx| {
                let id = cx.vm.closure_func(f).unwrap();
                Ok(cx.vm.jit_dispatch()[id.0 as usize].flags & JIT_FN_TIER2 != 0)
            }).unwrap();
            for generation in 0..2 {
                let w = rt.get_global("w");
                let poll = makepad_js::jit::POLL_MASK + 1;
                for ops_remaining in [500,poll,poll,poll] {
                    rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
                    let v = rt.call_function(f,w,&[w],None).unwrap();
                    values.push((v.as_int().unwrap(),rt.last_ops_used()));
                }
                if native { assert!(installed(&mut rt), "{name} {change} {:?}",jit.stats()); }
                if generation==0 {
                    rt.eval("w=null","drop.js").unwrap();
                    rt.collect_garbage(None);
                    if native { assert!(!installed(&mut rt), "{name} {change} {:?}",jit.stats()); }
                    rt.eval("w=Object.create(p);w.second=1;w.a=5;w.b=11;", "new.js").unwrap();
                }
            }
        }
        values
    };
    let expected = run(false);
    assert_eq!(expected[7].0,505);
    assert_eq!(expected[15].0,511);
    assert_eq!(expected[23].0,2025);
    assert_eq!(run(true),expected);
}

#[test]
fn copied_headers_still_read_live_holder_slots() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function first(){return 2}
            function second(){return 9}
            var p={read:first},q={read:second}, obj=Object.create(p);
            obj.x=3; obj.y=4;
            function replace(holder,f){holder.read=f}
            function probe(o,holder,f) {
                let v=o.x*100+o.y+o.read();
                replace(holder,f);
                return v*10+o.read();
            }
            probe(obj,p,first);
        "#,"headers.js").unwrap();
        let probe = rt.get_global("probe").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut out = Vec::new();
        for (f,setup) in [
            ("first",""),("first",""),("second",""),("first",""),
            ("first","Object.setPrototypeOf(obj,q);"),
            ("second","obj.read=first;"),
            ("first","Object.defineProperty(obj,'read',{get(){++this.x;return second}});"),
        ] {
            if !setup.is_empty() { rt.eval(setup,"change.js").unwrap(); }
            let args = [rt.get_global("obj"),rt.get_global("p"),rt.get_global(f)];
            let ops_remaining = makepad_js::jit::POLL_MASK + 1;
            rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
            let value = rt.call_function(probe, JsValue::UNDEFINED, &args, None).unwrap();
            out.push((value.as_int(),rt.last_ops_used()));
        }
        if native { assert!(jit.stats().tier2_inlined > 0, "{:?}", jit.stats()); }
        out
    };
    let expected = run(false);
    assert_eq!(expected[2].0,Some(3069));
    assert_eq!(expected[3].0,Some(3132));
    assert_eq!(expected[4].0,Some(3139));
    assert_eq!(expected[5].0,Some(3062));
    assert_eq!(run(true),expected);
}

#[test]
fn counted_indices_keep_holes_preincrements_and_nontrip_edges() {
    for relation in ["<", "<="] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = JsRuntime::new();
            rt.set_lazy_functions(false);
            rt.eval(&format!(r#"
                var a=Array(100), b=Array(100), hits=0;
                for(let i=0;i<100;i++) a[i]=b[i]=i+0.5;
                function go(a,b,m,n,j,k,l) {{
                    let s=0;
                    do {{
                        let x=a[j++]+b[++k]*0.5;
                        s+=x;
                        a[l++]=x;
                    }} while(++m{relation}n);
                    return [s,m,j,k,l].join();
                }}
                go(a,b,0,70,2,0,1);
            "#), "counted.js").unwrap();
            let f = rt.get_global("go").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let mut values = Vec::new();
            for (m,n,alias,hole) in [
                (0,70,false,false), (0,70,true,false), (100,2,true,false),
                (0,70,false,true), (i32::MAX,i32::MAX,true,false)
            ] {
                if hole {
                    rt.eval(r#"
                        delete b[41];
                        Object.defineProperty(Array.prototype,41,{get(){++hits;return 7.5},configurable:true});
                    "#, "hole.js").unwrap();
                }
                let a = rt.get_global("a");
                let b = if alias { a } else { rt.get_global("b") };
                let ops_remaining = makepad_js::jit::POLL_MASK + 1;
                rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
                let args = [a,b,JsValue::from_i32(m),JsValue::from_i32(n),
                    JsValue::from_i32(2),JsValue::from_i32(0),JsValue::from_i32(1)];
                let v = rt.call_function(f, JsValue::UNDEFINED, &args, None).unwrap();
                let used = rt.last_ops_used();
                values.push((rt.to_rust_string(v).unwrap(),used,rt.get_global("hits").as_int()));
                if hole { rt.eval("delete Array.prototype[41]", "reset.js").unwrap(); }
            }
            if native {
                let s = jit.stats();
                assert!(s.tier2_entries > 0 && s.tier2_deopts > 0, "{s:?}");
            }
            values
        };
        let expected = run(false);
        assert!(expected[2].0.ends_with(",101,3,1,2"));
        assert!(expected[4].0.ends_with(",2147483648,3,1,2"));
        assert_eq!(expected[3].2, Some(1));
        assert_eq!(run(true),expected);
    }
}

#[test]
fn self_edges_publish_fuel_before_polls_replay_and_gc() {
    for step in ["--count>=0", "++i<count", "++i<=count"] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = JsRuntime::new();
            rt.set_lazy_functions(false);
            rt.eval(&format!(r#"
                var cells=Array(8).fill(0);
                function pay(count) {{
                    let i=0, sum=0;
                    do {{
                        let index=(sum+1)&7;
                        cells[index]=++sum;
                    }} while({step});
                    return sum+cells[sum&7];
                }}
                pay(50);
            "#), "debit.js").unwrap();
            let f = rt.get_global("pay").as_obj().unwrap();
            let cells = rt.get_global("cells");
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let mut records = Vec::new();
            let poll = makepad_js::jit::POLL_MASK + 1;
            for (ops_remaining, count, stress) in [
                (poll, 50, false), (poll+9, 30, false), (poll*3+9, 8400, false),
                (15, 50, false), (u64::MAX, 45, false), (poll+8, 3, true)
            ] {
                rt.set_stress_gc(stress);
                rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
                let v = rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(count)], None);
                let used = rt.last_ops_used();
                let result = match v {
                    Ok(v) => v.as_int().unwrap().to_string(),
                    Err(e) => rt.describe_exception(&e),
                };
                rt.set_budget(JsBudget::default());
                let image = rt.to_rust_string(cells).unwrap();
                records.push((result, used, image));
            }
            if native { assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats()); }
            records
        };
        assert_eq!(run(true),run(false),"{step}");
    }
}

#[test]
fn arithmetic_shifts_preserve_signed_cells_and_ordinary_view_misses() {
    for shift in [0,1,16,31] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = JsRuntime::new();
            rt.set_lazy_functions(false);
            rt.eval(&format!(r#"
                var cells=Array(100).fill(0), target=Array(100).fill(7), hits=0;
                for(let i=0;i<100;i++) cells[i]=i%2 ? -2147483648+i : 2147483647-i;
                var source={{cells}}, alternate={{cells:new Float64Array(cells)}};
                function mix(o,j,n) {{
                    let a=o.cells,i=0,total=0;
                    while(--n>=0) {{
                        let x=a[j]>>{shift};
                        let y=a[j++]&7;
                        total=(total+(x*y))|0;
                        target[i++]=total;
                    }}
                    return [i,j,total,target[21]].join();
                }}
                mix(source,0,75);
            "#),"shift.js").unwrap();
            let f = rt.get_global("mix").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let mut records=Vec::new();
            for (name,change) in [
                ("source",""), ("source",""), ("source","cells[21]=-0;cells[22]=4294967294.5"),
                ("alternate",""), ("source","Object.defineProperty(cells,1,{get(){++hits;return -1.5}})")
            ] {
                if !change.is_empty() { rt.eval(change,"change.js").unwrap(); }
                let object=rt.get_global(name);
                rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK + 1, ..rt.budget() });
                let args=[object,JsValue::from_i32(0),JsValue::from_i32(75)];
                let v=rt.call_function(f,JsValue::UNDEFINED,&args,None).unwrap();
                let used=rt.last_ops_used();
                records.push((rt.to_rust_string(v).unwrap(),used,rt.get_global("hits").as_int()));
            }
            if native { assert!(jit.stats().tier2_entries>0,"{shift} {:?}",jit.stats()); }
            records
        };
        let expected=run(false);
        assert_eq!(expected[4].2,Some(2));
        assert_eq!(run(true),expected,"{shift}");
    }
}

#[test]
fn initialized_views_survive_nested_edges_but_not_detachment() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function test() {
                let storage=new ArrayBuffer(72);
                let bytes=new Uint8Array(storage, 4, 64), words=new Uint16Array(storage, 8, 24);
                let sum=0;
                for(let i=0;i<64;i++) bytes[i]=255-i;
                for(let j=0;j<1320;j++) {
                    let k=j&15;
                    for(let i=0;i<8;i++) {
                        words[k+i]=words[k+i]+bytes[4+2*i]+j;
                        sum=(sum+bytes[5+2*(k+i)])|0;
                    }
                    bytes[k+5]=sum;
                }
                return [sum,bytes[20],words[11]].join();
            }
        "#, "typed.js").unwrap();
        let f = rt.get_global("test").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut results = Vec::new();
        for ops_remaining in [32800, 16416, 4223, 4128, 8208] {
            rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &[], None);
            let used = rt.last_ops_used();
            let text = match value {
                Ok(v) => rt.to_rust_string(v).unwrap(),
                Err(e) => rt.describe_exception(&e),
            };
            results.push((text, used));
        }
        if native { assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats()); }
        results
    };
    assert_eq!(run(true),run(false));
    let detach = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = runtime_with_gc();
        rt.eval(r#"
            var buffer, target=new Uint8Array(64), input=Array(500).fill(3);
            Object.defineProperty(input,306,{get(){
                buffer=target.buffer.transfer(); gc(); return 17;
            }});
            function test() {
                let bytes=target, words=new Uint16Array(bytes.buffer);
                for(let i=0;i<64;i++) bytes[i]=i;
                let sum=0;
                for(let i=0;i<500;i++) {
                    words[i&31]=sum+bytes[i&63];
                    sum=(sum+input[i])|0;
                    bytes[(i+7)&63]=sum;
                }
                return [bytes.length,words.length,sum,new Uint8Array(buffer).join()].join();
            }
        "#, "detach.js").unwrap();
        let f = rt.get_global("test").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        rt.set_budget(JsBudget { ops_remaining: 16416, ..rt.budget() });
        let result = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
        let used = rt.last_ops_used();
        let text = rt.to_rust_string(result).unwrap();
        assert!(text.starts_with("0,0,1514,"), "{text}");
        if native {
            let stats = jit.stats();
            assert!(stats.tier2_entries > 0 && stats.tier2_deopts > 0, "{stats:?}");
        }
        (text, used)
    };
    assert_eq!(detach(true), detach(false));
}

fn runtime_with_gc() -> JsRuntime {
    let mut rt = JsRuntime::new();
    let gc = rt.register_native_fn("gc", 0, |cx, _, _| {
        cx.collect_garbage();
        Ok(JsValue::UNDEFINED)
    });
    rt.set_global("gc", JsValue::from_obj(gc));
    rt
}

#[test]
fn low_word_branches_keep_exact_values_for_other_successors() {
    compare(r#"
        function test() {
            let result=new Int32Array(16), x=2147483640, sum=0, wide=0;
            for(let i=0;i<1200;i++) {
                let y=(x<<3)-x+i;
                let b=y|0;
                result[i&15]=b;
                if(i===691) wide=y;
                if((b&3)===0) sum=(sum+b)|0;
                x=(x+17)|0;
            }
            return [sum,x,wide,result.join()].join();
        }
    "#, 16416, true);
}

#[test]
fn prototype_test_pays_once_before_a_failing_field_guard() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function Record(x){ this.x=x; }
            var value=new Record(4), hits=0;
            function read(obj) {
                if(obj instanceof Record) return obj.x;
                return null;
            }
            read(value);
        "#, "instance.js").unwrap();
        let f = rt.get_global("read").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut records = Vec::new();
        for change in ["", "", "value.x=16",
            "Object.defineProperty(value,'x',{get(){++hits;return 5;}})", "value=0"] {
            if !change.is_empty() { rt.eval(change, "change.js").unwrap(); }
            let arg = rt.get_global("value");
            rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK+1, ..rt.budget() });
            let v = rt.call_function(f, JsValue::UNDEFINED, &[arg], None).unwrap();
            let used = rt.last_ops_used();
            records.push((rt.to_rust_string(v).unwrap(),used,rt.get_global("hits").as_int()));
        }
        if native {
            let stats=jit.stats();
            assert!(stats.tier2_entries>0 && stats.tier2_deopts>0, "{stats:?}");
        }
        records
    };
    assert_eq!(run(true),run(false));
}

#[test]
fn inlined_resizes_invalidate_views_before_the_next_callee() {
    for ops in [16416, makepad_js::jit::POLL_MASK+1] {
        let run = |native| {
            let jit=Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt=JsRuntime::new();
            rt.set_lazy_functions(false);
            rt.eval(r#"
                function Bag(a){this.a=a;}
                Bag.prototype.len=function(){return this.a.length;};
                Bag.prototype.get=function(i){return this.a[i];};
                Bag.prototype.add=function(v){this.a.push(v);};
                var data=[1,2], bag=new Bag(data);
                function grow(){
                    let sum=0;
                    for(let i=0;i<3200;i++){
                        let n=bag.len(), item=bag.get(n-1);
                        bag.add(item+1);
                        sum+=bag.get(n);
                    }
                    return sum;
                }
                grow();
                data=[1,2]; bag=new Bag(data);
            "#,"grow.js").unwrap();
            let f=rt.get_global("grow").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            rt.set_budget(JsBudget { ops_remaining: ops, ..rt.budget() });
            let v=rt.call_function(f,JsValue::UNDEFINED,&[],None);
            let used=rt.last_ops_used();
            let text=match v { Ok(v)=>rt.to_rust_string(v).unwrap(),Err(e)=>rt.describe_exception(&e) };
            rt.set_budget(JsBudget::default());
            let state=rt.eval("data.length+data[41]","state.js").unwrap().as_int();
            if native { assert!(jit.stats().tier2_entries>0,"{ops} {:?}",jit.stats()); }
            (text,used,state)
        };
        assert_eq!(run(true),run(false));
    }
}

#[test]
fn string_method_reads_recheck_the_slot_and_the_argument() {
    for change in [
        "thisText='λx';",
        "thisText='abc'; index=-1;",
        "index={valueOf(){++hits; return 2;}};",
        "String.prototype.charCodeAt=function(i){++hits;return this.length+i;};",
        "Object.defineProperty(String.prototype,'charCodeAt',{get(){++hits;return original;}});",
    ] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = JsRuntime::new();
            rt.set_lazy_functions(false);
            rt.eval(r#"
                var thisText='abc', index=1, hits=0, original=String.prototype.charCodeAt;
                function read(){ return thisText.charCodeAt(index); }
                read();
            "#,"strings.js").unwrap();
            let f=rt.get_global("read").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let mut records=Vec::new();
            for body in ["","",change,""] {
                if !body.is_empty() { rt.eval(body,"mutation.js").unwrap(); }
                rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK+1, ..rt.budget() });
                let v=rt.call_function(f,JsValue::UNDEFINED,&[],None).unwrap();
                let used=rt.last_ops_used();
                records.push((rt.to_rust_string(v).unwrap(),used,rt.get_global("hits").as_int()));
            }
            if native { assert!(jit.stats().tier2_entries>0, "{change} {:?}",jit.stats()); }
            records
        };
        assert_eq!(run(true),run(false),"{change}");
    }
}

#[test]
fn field_array_fills_preserve_gaps_setters_and_aliases() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = runtime_with_gc();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var sink=0, arr=[], obj={value:arr}, proto=Object.create(Array.prototype);
            Object.defineProperty(proto,'9',{set(v){ sink+=v; gc(); }});
            function fill(o) {
                for(let i=0;i<80;i+=3) o.value[i]=i+256;
                return [o.value.length, o.value[9], o.value[18],sink].join();
            }
            fill(obj);
        "#,"field-array.js").unwrap();
        let f=rt.get_global("fill").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut records=Vec::new();
        for change in ["", "obj.value=[]", "obj.value=Object.setPrototypeOf([],proto)",
            "obj.value=new Uint8Array(30)", "obj.value=[]; Object.preventExtensions(obj.value)"] {
            if !change.is_empty() { rt.eval(change,"change.js").unwrap(); }
            let arg=rt.get_global("obj");
            rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK+1, ..rt.budget() });
            let v=rt.call_function(f,JsValue::UNDEFINED,&[arg],None).unwrap();
            let used=rt.last_ops_used();
            records.push((rt.to_rust_string(v).unwrap(),used,rt.get_global("sink").as_int()));
        }
        if native { assert!(jit.stats().tier2_entries>0, "{:?}",jit.stats()); }
        records
    };
    let expected=run(false);
    assert_eq!(expected[2].2,Some(265));
    assert_eq!(run(true),expected);
}

#[test]
fn element_reuse_ends_on_overlapping_stores_and_inlined_writes() {
    inline_case(r#"
        function change(a,i,x){a[i]=x;}
        function test(){
            let a=[1,2,3,4], b=a, sum=0;
            for(let i=0;i<80;i++){
                let j=i&3;
                let x=a[j];
                change(b,j,x+1);
                sum=(sum+a[j]-x)|0;
            }
            return sum;
        }
        test();
    "#, 1, false, 4114);
    compare(r#"
        function test(){
            let buf=new ArrayBuffer(72), a=new Uint16Array(buf,8,32);
            let b=new Uint8Array(buf,4,64), d=new Float64Array(8), sum=0;
            d[0]=-0;d[1]=NaN;d[2]=Infinity;
            for(let i=0;i<600;i++){
                let j=i&15;
                let x=a[j]+a[j];
                b[4+j*2]=i;
                sum=(sum+x+a[j])|0;
                let k=i&7;
                d[k]=d[k]+d[k];
            }
            return [sum,1/d[0],d[1],d[2]].join();
        }
    "#, 32799, false);
}

#[test]
fn shared_images_recheck_child_captures_before_cache_hits() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut ops = None;
    for lazy in [true, false] {
        for captured in [false, true, false] {
            let mut rt = JsRuntime::new();
            rt.set_lazy_functions(lazy);
            let expression = if captured { "n" } else { "19" };
            let source = format!(r#"
                var saved;
                function test() {{
                    let n=7;
                    saved = () => {expression};
                    for (let i=0;i<200;i++) n=(n+3)|0;
                    return n;
                }}
            "#);
            rt.eval(&source, "parent.js").unwrap();
            let f = rt.get_global("test").as_obj().unwrap();
            let warm = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
            assert_eq!(warm.as_int(), Some(607));
            let id = rt.with_context(None, |cx| {
                let id = cx.vm.closure_func(f).unwrap();
                let code = cx.vm.heap.func(id);
                assert_eq!(ops.get_or_insert_with(|| code.ops.clone()), &code.ops);
                let child = cx.vm.heap.func(code.children[0]);
                assert_eq!(child.upvalue_descs.iter().any(|d| d.is_local), captured);
                Ok(id)
            }).unwrap();
            rt.set_jit_backend(Some(jit.clone()));
            rt.set_budget(JsBudget { ops_remaining: 4128, ..rt.budget() });
            let before = jit.stats();
            let value = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
            assert_eq!(value.as_int(), Some(607));
            let tier2 = rt.with_context(None, |cx| Ok(cx.vm.jit_dispatch()[id.0 as usize].flags & JIT_FN_TIER2)).unwrap();
            assert_eq!(tier2 != 0, !captured, "{:?}", jit.stats());
            if captured {
                assert_eq!(jit.stats().tier2_hits, before.tier2_hits);
                assert!(jit.stats().tier2_declines > before.tier2_declines);
            }
            rt.collect_garbage(None);
            let value = rt.eval("saved()", "saved.js").unwrap();
            assert_eq!(value.as_int(), Some(if captured { 607 } else { 19 }));
        }
    }
    assert!(jit.stats().tier2_hits > 0, "{:?}", jit.stats());
}

#[test]
fn shared_index_limits_preserve_short_views_and_nonzero_offsets() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var a=new Uint16Array(96), b=new Int32Array(95), c=new Float64Array(96);
            function scan(a,b,c,lo,hi) {
                let sum=0;
                for(let i=lo;i<hi;i++) {
                    let x=a[i]+a[i];
                    a[i]=x+i+1;
                    let y=b[i];
                    b[i]=x+y+2;
                    c[i+1]=c[i+1]+a[i]+b[i];
                    sum=(sum+c[i+1])|0;
                }
                return [sum,a[0],a[40],b[40],c[41],a[95]].join();
            }
            scan(a,b,c,0,95);
        "#, "bounds.js").unwrap();
        let f = rt.get_global("scan").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut records = Vec::new();
        for change in ["", "b=new Int32Array(40)", "a=new Uint16Array(34);c=new Float64Array(32)"] {
            if !change.is_empty() { rt.eval(change, "short.js").unwrap(); }
            let mut args = [rt.get_global("a"),rt.get_global("b"),rt.get_global("c"),
                JsValue::from_i32(0),JsValue::from_i32(95)];
            for (lo, hi) in [(0,95),(7,96),(-1,46)] {
                args[3] = JsValue::from_i32(lo);
                args[4] = JsValue::from_i32(hi);
                rt.set_budget(JsBudget { ops_remaining: 4128, ..rt.budget() });
                let value = rt.call_function(f, JsValue::UNDEFINED, &args, None).unwrap();
                let used = rt.last_ops_used();
                records.push((rt.to_rust_string(value).unwrap(),used));
            }
        }
        if native {
            let stats = jit.stats();
            assert!(stats.tier2_entries > 0 && stats.tier2_deopts > 0, "{stats:?}");
        }
        records
    };
    assert_eq!(run(true),run(false));
}

#[test]
fn first_method_use_after_promotion_preserves_push_results_and_side_effects() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = runtime_with_gc();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var a=[], effects=0;
            function test(a) {
                let sum=0;
                for (let i=0;i<180;i++) sum+=i;
                for (let i=0;i<80;i++) {
                    let n=a.push(i);
                    let x=a.pop();
                    sum=(sum+n+x)|0;
                }
                return [sum,a.length,effects].join();
            }
        "#, "resize.js").unwrap();
        let f = rt.get_global("test").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut records = Vec::new();
        for change in ["", "a=[4,5]", "a.push=function(i){++effects;this[this.length]=i;return 2147483648;}",
            "Object.defineProperty(a,'pop',{get(){++effects;gc();return Array.prototype.pop;}})"] {
            if !change.is_empty() { rt.eval(change, "replace.js").unwrap(); }
            let a = rt.get_global("a");
            rt.set_budget(JsBudget { ops_remaining: 4128, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &[a], None).unwrap();
            let used = rt.last_ops_used();
            records.push((rt.to_rust_string(value).unwrap(),used));
        }
        if native { assert!(jit.stats().tier2_entries > 0, "{:?}",jit.stats()); }
        records
    };
    let expected = run(false);
    assert!(expected[3].0.ends_with(",2,240"), "{expected:?}");
    assert_eq!(run(true),expected);
}

#[test]
fn deferred_argument_reads_materialize_every_alias_on_a_guard_exit() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = runtime_with_gc();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var miss=false, count=0;
            Object.defineProperty(Object.prototype,8,{get(){
                count++;
                this.length=9;
                this[0]=23;
                this[1]=5;
                gc();
                return 17;
            }});
            function test() {
                var a=arguments, b=a, sum=0;
                for(let i=0;i<450;i++) {
                    if(miss && i===103) sum+=b[8];
                    sum=(sum+a.length+arguments[0]+b[i&1])|0;
                }
                return [sum,arguments.length,b[0],a[1],count].join();
            }
        "#, "aliases.js").unwrap();
        let f = rt.get_global("test").as_obj().unwrap();
        rt.with_context(None, |cx| {
            let code = cx.vm.heap.func(cx.vm.closure_func(f).unwrap());
            assert!(code.argument_aliases().unwrap().count_ones() >= 2);
            Ok(())
        }).unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut records = Vec::new();
        for (miss,ops_remaining) in [(false,4128),(true,4128),(true,4096),(true,124)] {
            if miss { rt.eval("miss=true", "load.js").unwrap(); }
            rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(7),JsValue::from_i32(3)],None);
            let used = rt.last_ops_used();
            let text = match value {
                Ok(v) => rt.to_rust_string(v).unwrap(),
                Err(e) => rt.describe_exception(&e),
            };
            records.push((text,used));
            if native && !miss { assert!(jit.stats().tier2_entries > 0, "{:?}",jit.stats()); }
        }
        records
    };
    let expected = run(false);
    assert!(expected[1].0.ends_with(",9,23,5,1"), "{expected:?}");
    assert_eq!(run(true),expected);
}

#[test]
fn arguments_survive_nested_constructor_polls_and_missing_indices() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function Pair(x,y){this.x=x;this.y=y;}
            function list() {
                let p=null;
                for(let i=arguments.length-1;i>=0;i--) p=new Pair(arguments[i],p);
                return p ? p.x+arguments[arguments.length-1] : 0;
            }
            list(1,2);
        "#, "list.js").unwrap();
        let f = rt.get_global("list").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut records = Vec::new();
        let args: Vec<_> = (0..96).map(JsValue::from_i32).collect();
        for (count,ops_remaining) in [(96,4128),(0,4096),(96,4096),(5,4104),(96,34)] {
            rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &args[..count],None);
            let used = rt.last_ops_used();
            let text = match value {
                Ok(v) => rt.to_rust_string(v).unwrap(),
                Err(e) => rt.describe_exception(&e),
            };
            records.push((text,used));
        }
        if native { assert!(jit.stats().tier2_entries > 0, "{:?}",jit.stats()); }
        records
    };
    let expected = run(false);
    assert_eq!(expected[0].0,"95");
    assert_eq!(run(true),expected);
}

#[test]
fn allocation_loop_rechecks_method_apply_and_prototype_after_collection() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function Wrap() { this.init.apply(this, arguments); }
            function init(x,next) { this.x=x;this.next=next; }
            function replace(x,next) { this.x=x+10;this.next=next; }
            Wrap.prototype={init};
            function list(n) {
                let item=null;
                for(let i=0;i<n;i++) item=new Wrap(i,item);
                return item.x+item.next.x;
            }
            list(10);
        "#, "ctor-loop.js").unwrap();
        let f = rt.get_global("list").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut records = Vec::new();
        for (change, count, ops_remaining, stress) in [
            ("", 100, 4128, false),
            ("", 32, 4096, true),
            ("", 96, 65, false),
            ("init.apply=function(o,a){o.x=a[0]+22;o.next=a[1]}", 70, 4104, false),
            ("delete init.apply;Wrap.prototype.init=replace", 70, 4114, false),
            ("Wrap.prototype={init}", 70, 4114, false),
        ] {
            if !change.is_empty() { rt.eval(change, "update.js").unwrap(); }
            rt.set_stress_gc(stress);
            rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(count)], None);
            let used = rt.last_ops_used();
            rt.set_budget(JsBudget::default());
            rt.set_stress_gc(false);
            records.push((value.map(|v| v.as_int().unwrap()).map_err(|e| rt.describe_exception(&e)),used));
        }
        if native { assert!(jit.stats().tier2_entries > 0, "{:?}",jit.stats()); }
        records
    };
    let expected = run(false);
    assert_eq!(expected.iter().map(|r| r.0.as_ref().ok().copied()).collect::<Vec<_>>(),
        [Some(197), Some(61), None, Some(181), Some(157), Some(137)]);
    assert_eq!(run(true),expected);
}

#[test]
fn live_method_and_field_misses_resume_in_their_respective_frames() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = runtime_with_gc();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function first(){return this.value}
            function second(){return this.other}
            var p={read:first}, w=Object.create(p), hits=0;
            w.one=1;w.value=5;w.other=17;
            function invoke(){return this.read()+1}
            var other=Object.create(p);
            other.tag=1;
            invoke.call(other);
            invoke.call(w);
        "#, "method.js").unwrap();
        let f = rt.get_global("invoke").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let installed = |rt: &mut JsRuntime| rt.with_context(None, |cx| {
            let id = cx.vm.closure_func(f).unwrap();
            Ok(cx.vm.jit_dispatch()[id.0 as usize].flags & JIT_FN_TIER2 != 0)
        }).unwrap();
        let mut records = Vec::new();
        for change in [
            "",
            "w=Object.create(p);w.two=2;w.value=9;w.other=17;",
            "w.value=11;",
            "var saved=w;w=other;",
            "w=saved;Object.defineProperty(w,'value',{get(){++hits;gc();return 13},configurable:true});",
            "p.read=second;",
            "Object.defineProperty(p,'read',{get(){++hits;gc();return first},configurable:true});",
            "Object.defineProperty(w,'value',{get(){++hits;gc();throw 27}});",
        ] {
            if !change.is_empty() { rt.eval(change,"change.js").unwrap(); }
            let poll = makepad_js::jit::POLL_MASK + 1;
            for ops_remaining in [500,poll,poll,poll] {
                let w = rt.get_global("w");
                rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
                let result = rt.call_function(f,w,&[],None);
                let used = rt.last_ops_used();
                let text = match result {
                    Ok(v) => rt.to_rust_string(v).unwrap(),
                    Err(e) => rt.describe_exception(&e),
                };
                rt.set_budget(JsBudget::default());
                records.push((text,used,rt.get_global("hits").as_int()));
            }
            if records.len()<=12 && native { assert!(installed(&mut rt), "{:?}",jit.stats()); }
            if records.len()==4 {
                rt.eval("w=null","drop.js").unwrap();
                rt.collect_garbage(None);
                if native { assert!(!installed(&mut rt), "{:?}",jit.stats()); }
            }
        }
        records
    };
    let expected = run(false);
    assert_eq!(expected[11].0,"12");
    assert_eq!(expected[15].0,"NaN");
    assert_eq!(expected[19].0,"14");
    assert_eq!(expected[23].0,"18");
    assert_eq!(expected[31].2,Some(20));
    assert_eq!(run(true),expected);
}

#[test]
fn numeric_cells_keep_signed_payloads_special_numbers_and_hole_exits() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = runtime_with_gc();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var a=Array(80).fill(-0), b=Array(80).fill(0), hits=0;
            b[1]=-2147483648;b[2]=2147483647;
            function scan(x,y) {
                let z=-0,s=0;
                for(let i=0;i<80;i++) {
                    z=(z+x[i])*0.5;
                    s=(s+(y[i]|0))|0;
                }
                return [z,1/z,s,hits].join();
            }
            scan(a,b);
        "#, "numbers.js").unwrap();
        let f = rt.get_global("scan").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut records = Vec::new();
        for change in [
            "",
            "",
            "a[79]=-2147483648;b[79]=-7;",
            "a[79]=Infinity;",
            "a[79]=NaN;",
            "a[79]={valueOf(){++hits;gc();return 5}};",
            "delete a[79]; Object.defineProperty(Array.prototype,79,{get(){++hits;gc();return 7},configurable:true});",
            "delete Array.prototype[79];a[79]=3.5;b[79]=undefined;",
        ] {
            if !change.is_empty() { rt.eval(change,"change.js").unwrap(); }
            let args = [rt.get_global("a"),rt.get_global("b")];
            rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK + 1, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &args, None).unwrap();
            let used = rt.last_ops_used();
            records.push((rt.to_rust_string(value).unwrap(),used));
        }
        if native {
            let stats = jit.stats();
            assert!(stats.tier2_entries>0 && stats.tier2_deopts>0,"{stats:?}");
        }
        records
    };
    let expected = run(false);
    assert_eq!(expected[1].0,"0,-Infinity,-1,0");
    assert_eq!(expected[4].0,"NaN,NaN,-8,0");
    assert!(expected[6].0.starts_with("3.5,"));
    assert!(expected[6].0.ends_with(",-8,2"));
    assert_eq!(run(true),expected);
}

#[test]
fn counted_backedges_preserve_poll_and_termination_order() {
    for control in ["for(;k<end;k++)","for(;k<=end;k++)","while(--k>=0)"] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = JsRuntime::new();
            rt.set_lazy_functions(false);
            rt.eval(&format!(r#"
                var cells=new Int32Array(9000);
                function pay(a,k,end) {{
                    let j=0;
                    {control} {{ a[j++]=k; }}
                    return [k,end,j].join();
                }}
                pay(cells,3,33);
            "#), "count-polls.js").unwrap();
            let f = rt.get_global("pay").as_obj().unwrap();
            let cells = rt.get_global("cells");
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let mut records = Vec::new();
            let poll = makepad_js::jit::POLL_MASK + 1;
            for (ops_remaining, lo, hi, stress) in [
                (poll,0,100,false),(poll+9,-15,11,false),(poll+1,3,2,false),
                (poll*3+9,0,8400,false),(15,0,50,false),(u64::MAX,-45,15,false),
                (poll+3,-2,7,true),(poll,0,0,false),(poll+2,1,1,false),
            ] {
                rt.set_stress_gc(stress);
                let k = if control.starts_with("while") { hi - lo } else { lo };
                rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
                let args = [cells, JsValue::from_i32(k), JsValue::from_i32(hi)];
                let v = rt.call_function(f, JsValue::UNDEFINED, &args, None);
                let used = rt.last_ops_used();
                let result = match v {
                    Ok(v) => rt.to_rust_string(v).unwrap(),
                    Err(e) => rt.describe_exception(&e),
                };
                rt.set_budget(JsBudget::default());
                rt.set_stress_gc(false);
                let image = rt.eval("[cells[0],cells[14],cells[43],cells[8399]].join()", "read.js").unwrap();
                records.push((result, used, rt.to_rust_string(image).unwrap()));
            }
            if native { assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats()); }
            records
        };
        assert_eq!(run(true),run(false),"{control}");
    }
}

#[test]
fn stepped_indices_share_only_the_remaining_extent_of_distinct_views() {
    for control in ["for(;k<=320;k++)", "while(--count>=0)"] {
        for (len,deopt) in [(640,false),(193,true)] {
            compare(&format!(r#"
                var a=new Uint16Array(640), b=new Int32Array(a.buffer), c=new Uint8Array({len});
                a.fill(5);c.fill(7);
                function test() {{
                    let x=11,y=2,z=19,k=21,count=300,s=0;
                    {control} {{
                        let u=a[x++], v=b[++y], w=c[z];
                        c[z++]=(w+u+v)&255;
                        a[x]=(u+7)&255;
                        s=(s+u+w+v)|0;
                    }}
                    return [k,count,x,y,z,s,a[19],a[300],c[177]].join();
                }}
            "#), 4128, deopt);
        }
    }
    for fuel in [4128,12320] {
        compare(r#"
            var a=Array(9000).fill(5),b=Array(9000).fill(2);
            function test() {
                let x=3,y=10,z=2,i=0;
                for(;i<8500;i++) {
                    let v=a[x]+a[++y]+b[++z];
                    a[x++]=v&255;
                }
                return [i,x,y,z,a[15],a[8499]].join();
            }
        "#, fuel, false);
    }
}

#[test]
fn arithmetic_calls_keep_overflow_and_partial_stores_at_their_original_pc() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = runtime_with_gc();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var a=Array(8).fill(2),b=Array(8).fill(3),calls=0;
            var worker={mix(a,b,k,n,x,y) {
                let j=0,s=0;
                while(--n>=0) {
                    let t=(a[j]*x+b[j]*y+k)&255;
                    b[j++]=t;
                    s=(s+t)|0;
                }
                return s;
            }};
            function scan(w,a,b) {
                let total=0;
                for(let i=0;i<30;i++) {
                    let k=i&7;
                    let p=a[k]*3,q=b[k]*5,z=w.mix(a,b,k,8,p,q);
                    if(p<q) total=(total+(z^a[k])+p+b[k])|0;
                    else total=(total-z+(q^b[k])-a[k])|0;
                    if(k===5) total=(total+(a[2]^b[6])-(a[7]^b[1]))|0;
                    if(k===3) {
                        total=(total+b[4]*a[6]-b[6]*a[4])|0;
                        b[3]=(total+b[0]+a[3])&255;
                    }
                }
                return total;
            }
            scan(worker,a,b);
        "#,"products.js").unwrap();
        let f = rt.get_global("scan").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut records = Vec::new();
        let poll = makepad_js::jit::POLL_MASK + 1;
        for (setup,ops_remaining) in [
            ("",poll+1),("",poll+1),("",poll+1),
            ("",poll*2+5),("",12),("",17),("",4),
            ("a[5]=2147483647",poll+1),("a[5]=-0",poll+1),("a[5]=2.5",poll+1),
            ("a[5]={valueOf(){++calls;gc();return 5}}",poll+1),
            ("Object.defineProperty(a,5,{get(){++calls;gc();throw 91}})",poll+1),
        ] {
            if !setup.is_empty() { rt.eval(setup,"change.js").unwrap(); }
            let args = ["worker","a","b"].map(|key| rt.get_global(key));
            rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &args, None);
            let used = rt.last_ops_used();
            let result = match value {
                Ok(x) => rt.to_rust_string(x).unwrap(),
                Err(e) => rt.describe_exception(&e),
            };
            rt.set_budget(JsBudget::default());
            let image = rt.eval("[b.join(),calls].join('|')","read.js").unwrap();
            records.push((result,used,rt.to_rust_string(image).unwrap()));
            if native && records.len() == 3 {
                rt.with_context(None, |cx| {
                    let id = cx.vm.closure_func(f).unwrap();
                    assert_ne!(cx.vm.jit_dispatch()[id.0 as usize].flags & JIT_FN_TIER2, 0, "{:?}", jit.stats());
                    Ok(())
                }).unwrap();
            }
        }
        if native {
            let stats = jit.stats();
            assert!(stats.tier2_entries>0, "{stats:?}");
        }
        records
    };
    let expected = run(false);
    assert!(expected.last().unwrap().0.contains("91"));
    assert_eq!(run(true),expected);
}

#[test]
fn affine_indices_share_the_trip_count_across_distinct_and_aliased_views() {
    for control in ["for(;i<=end;i++)", "while(--i>=0)", "for(;i<end;i++)"] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = JsRuntime::new();
            rt.set_lazy_functions(false);
            rt.eval(&format!(r#"
                var a=new Uint16Array(200),b=new Uint8Array(a.buffer,4,162);
                function mix(a,b,i,end,x,y) {{
                    let s=0;
                    {control} {{
                        let u=a[i+2]+b[x+1],v=a[++y+2];
                        b[x-1]=(u+v)&255;
                        a[i+1]=(v+u+7)&65535;
                        x=x+1;
                        s=(s+u-v)|0;
                    }}
                    return [i,x,y,s].join();
                }}
                a.fill(5);b.fill(7);
                mix(a,b,24,80,3,7);
            "#), "ranges.js").unwrap();
            let f = rt.get_global("mix").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let a = rt.get_global("a");
            let b = rt.get_global("b");
            let mut records = Vec::new();
            let poll = makepad_js::jit::POLL_MASK + 1;
            for (i,end,x,y,ops_remaining) in [
                (62,135,2,5,poll+2), (70,155,8,2,poll+7), (80,161,13,12,poll+3),
                (78,121,4,15,12), (91,93,0,9,poll), (81,105,-2,7,poll+2),
                (48,100,17,-2,poll+3), (135,158,90,-20,poll+5),
                (77,134,i32::MAX-5,0,poll), (52,107,0,i32::MAX-11,poll+1),
                (i32::MAX-8,i32::MAX,0,1,18), (i32::MIN,i32::MIN+4,0,0,24),
            ] {
                rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
                let [i,end,x,y] = [i,end,x,y].map(JsValue::from_i32);
                let value = rt.call_function(f, JsValue::UNDEFINED, &[a,b,i,end,x,y], None);
                let used = rt.last_ops_used();
                let result = match value {
                    Ok(v) => rt.to_rust_string(v).unwrap(),
                    Err(e) => rt.describe_exception(&e),
                };
                rt.set_budget(JsBudget::default());
                let image = rt.eval("a.join()", "read.js").unwrap();
                records.push((result, used, rt.to_rust_string(image).unwrap()));
            }
            if native { assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats()); }
            records
        };
        assert_eq!(run(true),run(false),"{control}");
    }
}

#[test]
fn post_incremented_indices_keep_append_coercion_and_store_order() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = runtime_with_gc();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var first=0,base=3,events="",bytes=Array(80).fill(7),state={n:0},out=[];
            function merge(lengthSource,state,out,start,base) {
                state.n=start;
                for(let i=0;i<lengthSource.length;i++) {
                    if((i&3)===0) out[state.n++]=+base;
                    else {
                        let j=state.n-1;
                        out[j] |= (i << (i&7));
                    }
                }
                return [state.n,1/state.n,out.length,out[1]].join();
            }
            merge(bytes,state,out,0,3);
        "#,"append.js").unwrap();
        let f = rt.get_global("merge").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut records = Vec::new();
        let poll = makepad_js::jit::POLL_MASK + 1;
        for (setup,ops_remaining) in [
            ("",poll+1),("",poll+5),("",poll+1),("",poll+3),("",11),
            ("bytes='abcdefghij'",poll+3),
            ("first=-0",poll+3),
            ("first=0.5",poll),
            ("first=2147483647",poll+2),
            ("first=0n",poll+1),
            ("first={valueOf(){events+='i';gc();return 0}}",poll+2),
            ("first=0;base={valueOf(){events+='v';gc();return 2}}",poll+1),
            ("Object.defineProperty(out,0,{set(x){events+='s';throw 72}})",poll),
            ("base=4n",poll+3),
        ] {
            rt.eval(&format!("out=[];events='';{setup}"),"setup.js").unwrap();
            let args = ["bytes","state","out","first","base"].map(|k|rt.get_global(k));
            rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &args, None);
            let used = rt.last_ops_used();
            let result = match value {
                Ok(v) => rt.to_rust_string(v).unwrap(),
                Err(e) => rt.describe_exception(&e),
            };
            rt.set_budget(JsBudget::default());
            let image = rt.eval("[events,state.n,out.length,out[0],out[1],out[19]].join()", "read.js").unwrap();
            records.push((result, used, rt.to_rust_string(image).unwrap()));
            if native && records.len() == 4 { assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats()); }
        }
        records
    };
    assert_eq!(run(true),run(false));
}

#[test]
fn own_field_copies_preserve_source_order_and_invalidate_aliases() {
    for padding in ["", "p:1,q:2,r:3,s:4,t:5,u:6,v:7,w:8,"] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = runtime_with_gc();
            rt.set_lazy_functions(false);
            rt.eval(&format!(r#"
                var a={{{padding}src:3,dest:10}}, b={{{padding}src:17,dest:29}};
                var reads=0,writes=0,held=0;
                function copy(x,y,z) {{
                    'use strict';
                    let old=z.dest;
                    x.dest=y.src;
                    return old+z.dest;
                }}
                copy(a,b,a);a.dest=10;
            "#),"copy.js").unwrap();
            let f = rt.get_global("copy").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let mut records = Vec::new();
            for (setup,from,observe) in [
                ("","b","a"),("","b","a"),("","b","a"),("","a","a"),("","b","b"),
                ("b.src=37","b","a"),
                ("Object.defineProperty(a,'dest',{get(){return held},set(v){++writes;gc();held=v}})","b","a"),
                ("Object.defineProperty(b,'src',{get(){++reads;gc();return 5}})","b","a"),
                ("Object.defineProperty(a,'dest',{set(){++writes;gc();throw 71}})","b","a"),
                ("Object.defineProperty(b,'src',{get(){++reads;gc();throw 42}})","b","a"),
            ] {
                if !setup.is_empty() { rt.eval(setup,"change.js").unwrap(); }
                let args = ["a",from,observe].map(|key| rt.get_global(key));
                rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK + 1, ..rt.budget() });
                let result = rt.call_function(f, JsValue::UNDEFINED, &args, None);
                let used = rt.last_ops_used();
                let text = match result {
                    Ok(v) => rt.to_rust_string(v).unwrap(),
                    Err(e) => rt.describe_exception(&e),
                };
                let counts = ["reads","writes","held"].map(|key| rt.get_global(key).as_int().unwrap());
                records.push((text,used,counts));
            }
            if native { assert!(jit.stats().tier2_entries > 0, "{:?}",jit.stats()); }
            records
        };
        let expected = run(false);
        assert_eq!(expected[3].0,"20");
        assert_eq!(expected[4].0,"58");
        assert_eq!(expected[5].0,"54");
        assert_eq!(expected[7].2,[1,2,5]);
        assert_eq!(expected[9].2,[3,3,5]);
        assert_eq!(run(true),expected);
    }
}

#[test]
fn own_copy_miss_rechecks_each_receiver_before_getters_or_setters() {
    for (mutate, throws) in [
        ("Object.defineProperty(a,'dest',{set(v){++hits;c.dest=v+19;gc()}})", false),
        ("Object.defineProperty(b,'src',{get(){++hits;gc();Object.defineProperty(a,'dest',{writable:false});return 77}})", true),
    ] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = runtime_with_gc();
            rt.set_lazy_functions(false);
            rt.eval(r#"
                var a={src:3,dest:10}, b={src:17,dest:29}, c={src:4,dest:6}, hits=0;
                function copy(y,z) {
                    'use strict';
                    let old=z.dest;
                    this.dest=y.src;
                    return old+z.dest;
                }
                copy.call(a,b,c);
            "#,"copy.js").unwrap();
            let f = rt.get_global("copy").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let mut records = Vec::new();
            for setup in ["","","",mutate] {
                if !setup.is_empty() { rt.eval(setup,"change.js").unwrap(); }
                let [this,y,z] = ["a","b","c"].map(|key|rt.get_global(key));
                rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK + 1, ..rt.budget() });
                let result = rt.call_function(f,this,&[y,z],None);
                let used = rt.last_ops_used();
                let text = match result {
                    Ok(v) => rt.to_rust_string(v).unwrap(),
                    Err(e) => rt.describe_exception(&e),
                };
                records.push((text,used,rt.get_global("hits").as_int()));
            }
            if native { assert!(jit.stats().tier2_deopts > 0, "{:?}",jit.stats()); }
            records
        };
        let expected = run(false);
        assert_eq!(expected[3].2,Some(1));
        if throws {
            assert!(expected[3].0.contains("TypeError"), "{expected:?}");
        } else {
            assert_eq!(expected[3].0,"42");
        }
        assert_eq!(run(true),expected);
    }
}

#[test]
fn guarded_method_branches_keep_truthiness_and_nullish_checks_distinct() {
    for (condition, arms, dda) in [
        ("o.child", "o.child.step() : 77", "77"),
        ("null == o.child", "77 : o.child.step()", "77"),
        ("o.child !== null", "o.child.step() : 77", "10"),
        ("null === o.child", "77 : o.child.step()", "10"),
    ] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = JsRuntime::new();
            rt.set_lazy_functions(false);
            makepad_js::conformance::install_test262_host(&mut rt);
            let proxy = rt.with_context(None, |cx| Ok(cx.vm.alloc_html_dda_proxy(None, None))).unwrap();
            rt.set_global("proxy", JsValue::from_obj(proxy));
            rt.eval(&format!(r#"
                function step() {{return this.n+1}}
                var p={{step}}, child=Object.create(p), root={{child}}, dda=$262.IsHTMLDDA;
                Object.setPrototypeOf(dda,p);
                child.n=7;dda.n=9;
                function test(o) {{
                    let v;
                    for(let i=0;i<16;++i) v={condition} ? {arms};
                    return v;
                }}
                test(root);
            "#),"branch.js").unwrap();
            let f = rt.get_global("test").as_obj().unwrap();
            let root = rt.get_global("root");
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let mut records = Vec::new();
            for name in ["child","child","child","null","dda","proxy","undefined","0","child"] {
                rt.eval(&format!("root.child={name}"),"change.js").unwrap();
                rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK+1, ..rt.budget() });
                let result = rt.call_function(f, JsValue::UNDEFINED, &[root], None);
                let used = rt.last_ops_used();
                let text = match result {
                    Ok(v) => rt.to_rust_string(v).unwrap(),
                    Err(e) => rt.describe_exception(&e),
                };
                records.push((text,used));
            }
            if native { assert!(jit.stats().tier2_inlined > 0, "{:?}",jit.stats()); }
            records
        };
        let expected = run(false);
        assert_eq!(expected[3].0,"77");
        assert_eq!(expected[4].0,dda);
        assert_eq!(run(true),expected,"{condition}");
    }
}

#[test]
fn typed_global_and_capture_checks_leave_missing_values_at_the_original_read() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = runtime_with_gc();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            globalThis.seed=4;
            var hits=0, change;
            function build(positive,scale) {
                change=(p,s)=>{positive=p;scale=s};
                return function sum() {
                    let result=0;
                    for(let i=0;i<80;i++) {
                        let j=(seed+i)&7;
                        result+=positive ? j*scale : -j*scale;
                    }
                    return result;
                }
            }
            var sum=build(1,2);
            sum();
        "#,"bindings.js").unwrap();
        let f = rt.get_global("sum").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut records = Vec::new();
        for setup in [
            "", "", "", "change(0,2)", "delete globalThis.seed",
            "globalThis.seed=8;change(true,1.5)",
            "Object.defineProperty(globalThis,'seed',{get(){++hits;if(hits===4){gc();throw 92}return 10}})",
        ] {
            if !setup.is_empty() { rt.eval(setup,"change.js").unwrap(); }
            rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK + 1, ..rt.budget() });
            let result = rt.call_function(f, JsValue::UNDEFINED, &[], None);
            let used = rt.last_ops_used();
            let text = match result {
                Ok(v) => rt.to_rust_string(v).unwrap(),
                Err(e) => rt.describe_exception(&e),
            };
            records.push((text,used,rt.get_global("hits").as_int()));
        }
        if native { assert!(jit.stats().tier2_entries > 0, "{:?}",jit.stats()); }
        records
    };
    let expected = run(false);
    assert_eq!(expected[2].0,"560");
    assert_eq!(expected[3].0,"-560");
    assert!(expected[4].0.contains("ReferenceError"));
    assert_eq!(expected[6].2,Some(4));
    assert_eq!(run(true),expected);
}

#[test]
fn guarded_indices_recover_exact_post_updates_at_partial_stores() {
    for inc in ["x++", "++x"] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = runtime_with_gc();
            rt.set_lazy_functions(false);
            rt.eval(&format!(r#"
                var a=Array(180).fill(3),b=Array(180).fill(5),c=Array(180).fill(7),events="";
                function scan(a,b,c,k,x,y,z) {{
                    let s=0,last=-1,tag="normal";
                    try {{
                        while(--k>=0) {{
                            let v=a[{inc}];
                            b[y++]=(v*3+s)&255;
                            last=z;
                            s=(s+(c[z++]|0))|0;
                        }}
                    }} catch(e) {{ tag=e; }}
                    return [tag,s,last,k,x,y,z].join();
                }}
                scan(a,b,c,130,3,7,9);
            "#),"recover-indices.js").unwrap();
            let f = rt.get_global("scan").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let poll = makepad_js::jit::POLL_MASK + 1;
            let mut records = Vec::new();
            for (setup,alias,ops_remaining) in [
                ("",false,poll+3), ("",true,poll+1), ("",false,poll+6),
                ("",true,40), ("",false,104), ("",false,poll+3),
                ("c[69]={valueOf(){events+=b[67];gc();return 5}}",false,poll+2),
                ("c[69]={valueOf(){events+=b[67];gc();throw 83}}",false,poll+5),
                ("a[73]=2147483647",true,poll+3),
            ] {
                rt.eval(&format!("events='';{setup}"),"change.js").unwrap();
                let [a,b,c] = ["a","b","c"].map(|k|rt.get_global(k));
                let [k,x,y,z] = [130,3,7,9].map(JsValue::from_i32);
                rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
                let value = rt.call_function(f,JsValue::UNDEFINED,&[a,if alias { a } else { b },c,k,x,y,z],None);
                let used = rt.last_ops_used();
                let result = match value {
                    Ok(v) => rt.to_rust_string(v).unwrap(),
                    Err(e) => rt.describe_exception(&e),
                };
                rt.set_budget(JsBudget::default());
                let image = rt.eval("[events,a[27],a[78],b[67],b[68],b[120]].join()", "read.js").unwrap();
                records.push((result,used,rt.to_rust_string(image).unwrap()));
            }
            if native { assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats()); }
            records
        };
        let expected = run(false);
        assert!(expected[7].0.starts_with("83,"), "{expected:?}");
        assert_eq!(run(true),expected,"{inc}");
    }
}

#[test]
fn self_edge_conversions_keep_the_paid_latch_and_exact_fraction() {
    for (control,start) in [("for(;k<80;k++)",0), ("for(;k<=79;k++)",0), ("while(--k>=0)",80)] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = runtime_with_gc();
            rt.set_lazy_functions(false);
            rt.eval(&format!(r#"
                var a=Array(120).fill(2), b=Array(120).fill(5), c=Array(120).fill(4);
                function scan(a,b,c,k,x,y,z,f) {{
                    let last=0,sum=0;
                    {control} {{
                        sum=(a[x++]+(f|0))|0;
                        b[++y]=sum;
                        last=z;
                        f=c[z++]/2;
                    }}
                    return [k,x,y,z,f,last,b[80],b[81],b[82]].join();
                }}
                scan(a,b,c,{start},1,2,3,2);
            "#),"latch-conversion.js").unwrap();
            let f = rt.get_global("scan").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let poll = makepad_js::jit::POLL_MASK + 1;
            let mut records = Vec::new();
            for (odd,ops_remaining) in [
                (0,poll+3),(0,poll+5),(0,poll+1),(38,poll+1),
                (82,poll+2),(3,2),(4,5),(21,19),(21,20),(81,80),(82,81),
            ] {
                rt.eval(&format!("b.fill(5);c.fill(4);c[{odd}]=3"),"write.js").unwrap();
                let [a,b,c] = ["a","b","c"].map(|v| rt.get_global(v));
                let [k,x,y,z,f0] = [start,1,2,3,2].map(JsValue::from_i32);
                rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
                let r = rt.call_function(f,JsValue::UNDEFINED,&[a,b,c,k,x,y,z,f0],None);
                let used = rt.last_ops_used();
                let result = match r {
                    Ok(v) => rt.to_rust_string(v).unwrap(),
                    Err(e) => rt.describe_exception(&e),
                };
                rt.set_budget(JsBudget::default());
                let image = rt.eval("[b[3],b[4],b[20],b[21],b[22],b[38],b[39],b[82]].join()","read.js").unwrap();
                records.push((result,used,rt.to_rust_string(image).unwrap()));
                if native && records.len() == 3 { assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats()); }
            }
            records
        };
        let expected = run(false);
        assert!(expected[4].0.contains(",1.5,82,"), "{expected:?}");
        assert_eq!(run(true),expected,"{control}");
    }
}

#[test]
fn returned_fields_in_expressions_remain_virtual_until_an_observable_use() {
    for (create, expr) in [
        ("make", "p.x*2+p.y"),
        ("make", "p.x*2+p.first()+p.y"),
        ("new Point", "p.x*2+p.first()+p.y"),
    ] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = runtime_with_gc();
            rt.set_lazy_functions(false);
            rt.eval(&r#"
                var input=2, calls=0, saved;
                function Point(x,y) { this.x=x; this.y=y; }
                function make(x,y) { return new Point(x,y); }
                function first() { return this.x; }
                Point.prototype.first=first;
                function calculate() {
                    let sum=0;
                    for(let i=0;i<32;i++) {
                        let p=CREATE(input,i+1);
                        sum+=EXPR;
                    }
                    return sum;
                }
                calculate();
            "#.replace("CREATE",create).replace("EXPR",expr), "fields.js").unwrap();
            let f = rt.get_global("calculate").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let poll = makepad_js::jit::POLL_MASK + 1;
            for offset in 1..=4 {
                rt.set_budget(JsBudget { ops_remaining: poll+offset, ..rt.budget() });
                let value = rt.call_function(f,JsValue::UNDEFINED,&[],None).unwrap();
                assert_eq!(value.as_int(),Some(if expr.contains("first") { 720 } else { 656 }));
            }
            let mut records = Vec::new();
            for (step,ops_remaining) in [poll+5,poll+500,poll+500,70,poll+3,poll+500,poll+1].into_iter().enumerate() {
                if step == 4 {
                    rt.eval(r#"
                        input={valueOf(){ ++calls; if(calls===3){ gc(); throw 7; } return 3; }};
                    "#,"coerce.js").unwrap();
                } else if step == 5 {
                    rt.eval(r#"
                        input=4;
                        Point.prototype={first, set y(v){ ++calls; saved=this; this.backing=v+7; },
                            get y(){ return this.backing; }};
                    "#,"replace.js").unwrap();
                }
                let before = rt.heap_stats();
                rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
                let result = rt.call_function(f,JsValue::UNDEFINED,&[],None);
                let used = rt.last_ops_used();
                let after = rt.heap_stats();
                if native && step == 2 {
                    assert!(jit.stats().tier2_inlined > 0, "{expr} {:?}", jit.stats());
                    assert_eq!((after.objects,after.gc_runs),(before.objects,before.gc_runs),"{expr} {:?}",jit.stats());
                }
                rt.set_budget(JsBudget::default());
                let text = match result {
                    Ok(v) => v.as_int().unwrap().to_string(),
                    Err(e) => rt.describe_exception(&e),
                };
                records.push((text,used,rt.get_global("calls").as_int()));
            }
            assert_eq!(rt.eval("saved instanceof Point && saved.y===39","saved.js").unwrap().as_bool(),Some(true));
            records
        };
        let expected = run(false);
        assert_eq!(expected[4].2, Some(3));
        assert_eq!(expected[6].2, Some(67));
        assert_eq!(run(true),expected,"{expr}");
    }
}

#[test]
fn fresh_field_overwrites_retry_before_construction_and_publish_final_references() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = runtime_with_gc();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function Packet(x,y,z) { this.x=x; this.y=y; this.z=z; }
            var owner={x:1}, src={x:owner,y:7,z:3}, events='', saved;
            function build(t) {
                'use strict';
                let p=new Packet(0,0,0);
                p.y=t.y*3;
                p.x=t.x;
                p.z=t.z-1;
                return p;
            }
            function run() {
                let p;
                for(let i=0;i<16;i++) p=build(src);
                return p.x===owner && p.y===21 && p.z===2;
            }
            run();
        "#,"fields.js").unwrap();
        let f = rt.get_global("run").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let poll = makepad_js::jit::POLL_MASK + 1;
        let mut records = Vec::new();
        for (setup,ops_remaining) in [
            ("",poll+1),("",poll+2),("",poll+3),("",poll+4),("",poll+100),("",24),
            ("src.y={valueOf(){ events+='c'; gc(); throw 71; }}",poll+101),
            ("src.y=7; Object.defineProperty(src,'x',{get(){ events+='g'; gc(); return owner; }})",poll+53),
            ("Packet.prototype={set y(v){ events+='s'; this.other=v; saved=this; },get y(){return this.other;}}",poll+501),
            ("Packet=function(){ return Object.freeze({x:1,y:2,z:3}); }",poll+240)
        ] {
            if !setup.is_empty() { rt.eval(setup,"change.js").unwrap(); }
            rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
            let result = rt.call_function(f,JsValue::UNDEFINED,&[],None);
            let used = rt.last_ops_used();
            rt.set_budget(JsBudget::default());
            let text = match result {
                Ok(v) => v.as_bool().unwrap().to_string(),
                Err(e) => rt.describe_exception(&e),
            };
            let events = rt.get_global("events");
            records.push((text,used,rt.to_rust_string(events).unwrap()));
            if native && records.len() == 5 {
                assert!(jit.stats().tier2_inlined > 0, "{:?}", jit.stats());
            }
        }
        let saved = rt.eval("gc(); saved.x===owner && saved.y===21 && saved.z===2","saved.js").unwrap();
        assert_eq!(saved.as_bool(),Some(true));
        records
    };
    let expected = run(false);
    assert_eq!(expected[4].0,"true");
    assert_eq!(expected[6].2,"c");
    assert_eq!(expected[8].2.matches('s').count(),32);
    assert_eq!(run(true),expected);
}

#[test]
fn discarded_constructor_results_still_guard_effects_and_charge_entries() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function Pair(x,y){ this.x=x; this.y=y; }
        var seen=0;
        function discard() {
            for(let i=0;i<48;i++) new Pair(i,i+1);
            return seen;
        }
        discard();
    "#,"discard.js").unwrap();
    let f = rt.get_global("discard").as_obj().unwrap();
    let poll = makepad_js::jit::POLL_MASK + 1;
    let call = |rt:&mut JsRuntime,ops_remaining| {
        rt.set_budget(JsBudget { ops_remaining, ..rt.budget() });
        let result=rt.call_function(f,JsValue::UNDEFINED,&[],None).unwrap();
        (result.as_int(),rt.last_ops_used())
    };
    let expected = call(&mut rt,poll+300);
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    for i in 1..=4 { assert_eq!(call(&mut rt,poll+i),expected); }
    let before = rt.heap_stats();
    assert_eq!(call(&mut rt,poll+300),expected);
    let after = rt.heap_stats();
    assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats());
    assert_eq!((after.objects,after.gc_runs),(before.objects,before.gc_runs));
    rt.eval("Pair.prototype={set x(v){ seen+=v; }}","mutate.js").unwrap();
    assert_eq!(call(&mut rt,poll+300),(Some(1128),expected.1+48));
}

#[test]
fn virtual_arguments_do_not_replace_the_callees_own_receiver() {
    for expression in ["score(new Point(i,i+1))", "score(make(i))", "owner.score(make(i))"] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = runtime_with_gc();
            rt.set_lazy_functions(false);
            rt.eval(&r#"
                function Point(x,y) { this.x=x; this.y=y; }
                function make(i) { return new Point(i,i+1); }
                function score(p) { let t=p; return t.x*3+t.y; }
                function weighted(p) { return this.factor*p.x+p.y; }
                var owner={factor:3,score:weighted}, saved;
                function test() {
                    let sum=0;
                    for(let i=0;i<32;i++) sum+=EXPR;
                    return sum;
                }
                test();
            "#.replace("EXPR",expression),"arg.js").unwrap();
            let f = rt.get_global("test").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let poll = makepad_js::jit::POLL_MASK + 1;
            let mut records = Vec::new();
            for offset in [1,2,3,4,500,0,500,3] {
                if records.len() == 5 {
                    rt.eval(r#"
                        score=owner.score=function(p) {
                            if (p.x===20) gc();
                            saved=p;
                            return p.x*3+p.y;
                        };
                    "#,"escape.js").unwrap();
                }
                let before = rt.heap_stats();
                rt.set_budget(JsBudget { ops_remaining: poll+offset, ..rt.budget() });
                let result = rt.call_function(f,JsValue::UNDEFINED,&[],None).unwrap();
                let after = rt.heap_stats();
                assert_eq!(result.as_int(),Some(2016));
                if native && records.len() == 4 {
                    assert!(jit.stats().tier2_inlined > 0, "{:?}", jit.stats());
                    assert_eq!((after.objects,after.gc_runs),(before.objects,before.gc_runs),"{expression} {:?}",jit.stats());
                }
                records.push(rt.last_ops_used());
            }
            assert_eq!(rt.eval("saved instanceof Point && saved.x===31 && saved.y===32","saved.js").unwrap().as_bool(),Some(true));
            records
        };
        assert_eq!(run(true),run(false),"{expression}");
    }
}

#[test]
fn the_last_constructor_commits_a_virtual_argument_once() {
    for projected in [true,false] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = runtime_with_gc();
            rt.set_lazy_functions(false);
            let statement = if projected { "sum+=wrap(make(i)).x;" }
                else { "let p=wrap(make(i)); sum+=p.x+p.y; last=p;" };
            rt.eval(&r#"
                var last, input=2, calls=0;
                function Pair(x,y){ this.x=x; this.y=y; }
                function make(i){ return new Pair(input,i); }
                function wrap(p){ return new Pair(p.x*3,p.y+1); }
                function test(){
                    let sum=0;
                    for(let i=0;i<32;i++) { STMT }
                    return sum;
                }
                test();
            "#.replace("STMT",statement),"publish.js").unwrap();
            let f = rt.get_global("test").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let poll = makepad_js::jit::POLL_MASK + 1;
            let mut records = Vec::new();
            for pure in [true,false] {
                if !pure {
                    rt.eval("input={valueOf(){ ++calls; if(calls===3){gc();throw 17} return 4 }}","throw.js").unwrap();
                }
                for (ops_remaining,max_call_depth) in [(poll+1,20),(poll+2,20),(poll+3,20),(poll+4,20),
                    (poll+5,20),(poll+500,20),(poll+500,2),(64,20)]
                {
                    let before = rt.heap_stats();
                    rt.set_budget(JsBudget { ops_remaining,max_call_depth,..rt.budget() });
                    let value = rt.call_function(f,JsValue::UNDEFINED,&[],None);
                    let used = rt.last_ops_used();
                    let after = rt.heap_stats();
                    rt.set_budget(JsBudget::default());
                    let value = match value {
                        Ok(v) => v.as_int().unwrap().to_string(),
                        Err(e) => rt.describe_exception(&e),
                    };
                    if pure && records.len() == 5 {
                        assert_eq!(value,if projected {"192"} else {"720"});
                        if native {
                            assert!(jit.stats().tier2_inlined >= 2, "{:?}", jit.stats());
                            let made = if projected {0} else {32};
                            assert_eq!((after.objects,after.gc_runs),(before.objects+made,before.gc_runs),
                                "projected={projected} {:?}",jit.stats());
                        }
                    }
                    records.push((value, used, rt.get_global("calls").as_int()));
                }
            }
            if !projected {
                let valid=rt.eval("gc(); last instanceof Pair && last.x===12 && last.y>0","last.js").unwrap();
                assert_eq!(valid.as_bool(),Some(true));
            }
            records
        };
        assert_eq!(run(true),run(false),"projected={projected}");
    }
}

#[test]
fn independent_initializers_share_only_their_guards_and_fuel() {
    for materialize in [false,true] {
        let run = |native| {
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            let mut rt = runtime_with_gc();
            rt.set_lazy_functions(false);
            let expression = if materialize { "let p=combine(make(i,3),make(input,7)); last=p; sum+=p.x+p.y;" }
                else { "sum+=score(make(i,3),make(input,7));" };
            rt.eval(&r#"
                var input=5, last, seen=0, left, right;
                function Pair(x,y){ this.x=x; this.y=y; }
                function make(i,k){
                    let p=new Pair(0,0);
                    p.x=i*k;
                    p.y=i+1;
                    return p;
                }
                function score(a,b){ return a.x+b.y+a.y-b.x; }
                function combine(a,b){
                    let p=new Pair(0,0);
                    p.x=a.x+b.y;
                    p.y=a.y-b.x;
                    return p;
                }
                function test(){
                    let sum=0;
                    for(let i=0;i<32;i++) { EXPR }
                    return sum;
                }
                test();
            "#.replace("EXPR",expression),"twice.js").unwrap();
            let f = rt.get_global("test").as_obj().unwrap();
            if native { rt.set_jit_backend(Some(jit.clone())); }
            let poll = makepad_js::jit::POLL_MASK + 1;
            let mut records = Vec::new();
            for offset in [1,2,3,4,5,6,7,500,500,500,5] {
                if records.len() == 8 {
                    rt.eval("input={valueOf(){++seen;gc();if(seen===3)throw 7;return 5;}}","effect.js").unwrap();
                } else if records.len() == 9 {
                    rt.eval(r#"
                        input=5;
                        const original=combine;
                        combine=function(a,b){left=a;right=b;return original(a,b)};
                        score=function(a,b){left=a;right=b;return a.x+b.y+a.y-b.x};
                    "#,"keep.js").unwrap();
                }
                let before=rt.heap_stats();
                rt.set_budget(JsBudget { ops_remaining:poll+offset,..rt.budget() });
                let result = rt.call_function(f,JsValue::UNDEFINED,&[],None);
                let used = rt.last_ops_used();
                let after=rt.heap_stats();
                rt.set_budget(JsBudget::default());
                if records.len() == 7 {
                    assert_eq!(result.as_ref().unwrap().as_int(),Some(1088));
                    if native {
                        assert!(jit.stats().tier2_inlined >= 3, "{:?}",jit.stats());
                        let made=if materialize {32} else {0};
                        assert_eq!((after.objects,after.gc_runs),(before.objects+made,before.gc_runs),
                            "materialize={materialize} {:?}",jit.stats());
                    }
                }
                let text=match result {
                    Ok(v) => v.as_int().unwrap().to_string(),
                    Err(e) => rt.describe_exception(&e),
                };
                records.push((text,used,rt.get_global("seen").as_int()));
            }
            let valid=rt.eval("gc(); left!==right && left.x===93 && left.y===32 && right.x===35 && right.y===6","ids.js").unwrap();
            assert_eq!(valid.as_bool(),Some(true));
            records
        };
        let expected=run(false);
        assert_eq!(expected[8].2,Some(3));
        assert_eq!(run(true),expected,"materialize={materialize}");
    }
}
