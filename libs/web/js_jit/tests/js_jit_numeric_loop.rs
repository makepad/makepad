#![forbid(unsafe_code)]
use makepad_js::{JsBudget, JsException, JsRuntime, JsValue};
use makepad_web_js_jit::RelaxJsJit;
use std::sync::Arc;

fn compare(source: &str, threshold: u32, budget: u64) {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let gc = rt.register_native_fn("gc", 0, |cx, _, _| {
            cx.collect_garbage();
            Ok(JsValue::UNDEFINED)
        });
        rt.set_global("gc", JsValue::from_obj(gc));
        rt.eval(source, "numeric.js").unwrap();
        let f = rt.get_global("test").as_obj().unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(threshold));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        rt.set_budget(JsBudget { ops_remaining: budget, ..rt.budget() });
        let result = rt.call_function(f, JsValue::UNDEFINED, &[], None);
        let fuel = rt.last_ops_used();
        let value = match result {
            Ok(v) => rt.to_rust_string(v).unwrap(),
            Err(JsException::BudgetExceeded) => String::from("exhausted"),
            Err(e) => panic!("{}", rt.describe_exception(&e)),
        };
        if native { assert!(jit.stats().jit_calls > 0, "{:?}", jit.stats()); }
        rt.set_jit_backend(None);
        rt.set_budget(JsBudget::default());
        let state = rt.eval("typeof result === 'undefined' ? '' : result.join(',')", "state.js").unwrap();
        (value, fuel, rt.to_rust_string(state).unwrap())
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn dense_view_writes_keep_new_references_alive_after_return() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        var a = [0, 0], first = { n: 19 }, second = { n: 23 };
        function put(a, i, first, second) {
            let old = a[i];
            a[i] = first;
            a[i + 1] = second;
            return old;
        }
    "#, "dense.js").unwrap();
    let put = rt.get_global("put").as_obj().unwrap();
    let [a, first, second] = ["a", "first", "second"].map(|name| rt.get_global(name));
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(rt.call_function(put, JsValue::UNDEFINED, &[a, JsValue::ZERO, first, second], None).unwrap(), JsValue::ZERO);
    assert!(jit.stats().jit_calls > 0);
    rt.set_global("first", JsValue::UNDEFINED);
    rt.set_global("second", JsValue::UNDEFINED);
    rt.collect_garbage(None);
    assert_eq!(rt.eval("a[0].n + a[1].n", "read.js").unwrap().as_int(), Some(42));
}

#[test]
fn mixed_addition_keeps_signed_zero_and_coercion_order() {
    let source = r#"
        var result = [], reads=0;
        function accumulate(sum, inputs) {
            for (let i=0; i<inputs.length; i++) {
                sum += inputs[i];
                result.push(sum, 1/sum);
            }
        }
        function test() {
            accumulate(-0, [-0, 0, 2147483647, 1, 1, -3, 0.25, 1.75, Infinity, -Infinity]);
            accumulate(2147483648, [-4294967296, -1, 2, NaN]);
            let o = {valueOf() { ++reads; gc(); return 2; }};
            accumulate(1.25, [o, "x", o]);
            try { accumulate(1.25, [3n]); }
            catch (e) { result.push(e instanceof TypeError); }
            return reads + ":" + result.join("/");
        }
    "#;
    for budget in [16, 2000] { compare(source, 1, budget); }
}

#[test]
fn arithmetic_overflow_negative_zero_and_parallel_loop_copies() {
    compare(r#"
        function test() {
            let a = 1, b = 2, n = 2147483620, t = 0, x = 1;
            for (let i=0; i<80; ++i) {
                let old = a; a = b; b = old;
                x = (79-i) * -1;
                t = (t + n + (x | 0)) | 0;
                n++;
            }
            return [a, b, t, n, Object.is(x,-0), -n/-1].join();
        }
    "#, 1, 2000);
}

#[test]
fn osr_and_safepoints_do_not_repeat_committed_stores() {
    let source = r#"
        var result = [0,0,0,0];
        function test() {
            let a = result, sum = 0.125;
            for (let i = 0; i < 8400; ++i) {
                a[i & 3] = a[i & 3] + 1;
                sum += a[i & 3] * 0.5;
            }
            return sum;
        }
    "#;
    for budget in [4095, 4096, 4097, 10000] { compare(source, 64, budget); }
}

#[test]
fn typed_nan_payload_and_overlapping_views() {
    compare(r#"
        function test() {
            let a = new Float64Array(64), raw = new Uint32Array(a.buffer);
            raw[30] = 123; raw[31] = 0xfffe0000;
            let s = 0;
            for (let i=0; i<64; ++i) {
                s += a[i];
                a[i] = a[i] * 1.5;
            }
            let lo = raw[30], hi = raw[31];
            let b = new Float64Array(a.buffer, 8);
            for (let i=0; i<63; ++i) b[i] = a[i] + 1;
            return [Number.isNaN(s), lo, hi, a[63]].join();
        }
    "#, 1, 1000);
}

#[test]
fn hole_getter_grows_array_and_changes_loop_bound() {
    compare(r#"
        var result = [1,2,3,4,5,6];
        function test() {
            let a = result, n = 6, sum = 0;
            delete a[3];
            Object.setPrototypeOf(a, {__proto__:Array.prototype, get 3() {
                a.length = 5; a.push(9,10,11); n = 8; gc(); return 7;
            }});
            for (let i=0; i<n; ++i) sum += a[i];
            return sum;
        }
    "#, 1, 1000);
}

#[test]
fn descending_int32_loop_detaches_after_a_committed_store() {
    compare(r#"
        function test() {
            let buffer, v = new Int32Array(20);
            let a = new Array(20).fill(1);
            Object.defineProperty(a, 9, {get() {
                buffer = v.buffer.transfer(); gc(); return 2;
            }});
            let n = 20, sum = 0;
            while (--n >= 0) {
                v[n] = (v[n] + n) | 0;
                sum += a[n];
            }
            return [sum, v.length, new Int32Array(buffer).join()].join();
        }
    "#, 1, 2000);
}

#[test]
fn dense_loop_with_more_receivers_than_view_slots() {
    compare(r#"
        var result = [0,0,0,0];
        function test() {
            let a = [1,2], b = [2,3], c = [3,4], d = [4,5], e = [5,6];
            let f = [6,7], g = [7,8], h = [8,9], k = [9,10], out = result;
            let sum = 0;
            for (let i=0; i<500; ++i) {
                let j = i & 1;
                sum += a[j] + b[j] + c[j] + d[j] + e[j] + f[j] + g[j] + h[j] + k[j];
                out[i & 3] = sum;
            }
            return sum;
        }
    "#, 1, 2000);
}

#[test]
fn branching_loop_joins_keep_committed_stores_and_fuel() {
    let source = r#"
        var result = [0,0,0,0];
        function test() {
            var a = result, sum = 0, x = 1, y = 2;
            for (var i = 0; i < 8200; ++i) {
                var k = i & 3;
                if (i & 1) {
                    a[k] = a[k] + 1;
                    var tmp = x; x = y; y = tmp;
                    sum += x;
                } else {
                    sum -= 0.25;
                }
                if (k === 2) continue;
                a[k] = a[k] + y;
                if (i > 8100) break;
            }
            return sum;
        }
    "#;
    for budget in [129, 4095, 4096, 4097, 10000] { compare(source, 64, budget); }
}

#[test]
fn conditional_guards_handle_nan_aliasing_and_holes() {
    compare(r#"
        var result = [1,2,3,4,5,6];
        function test() {
            var a = result, alias = a, b = [0,-0,NaN,1,2,3], sum = 0;
            delete b[4];
            Object.setPrototypeOf(b, {get 4() { gc(); return 7; }});
            for (var i = 0; i < 6; ++i) {
                var x = a[i];
                if (i !== 1) alias[i] = x + a[i];
                if (b[i]) sum += a[i];
                else sum -= a[i];
                if (b[i] !== b[i]) sum += 0.5;
            }
            return sum;
        }
    "#, 1, 1000);
}

#[test]
fn numeric_bindings_revalidate_after_mutation_alias_stores_and_reentry() {
    let source = r#"
        var limit = 7, mask = 15, offset = 0.5, result = [];
        function sum(a) {
            let total = 0;
            for (let i=0; i<limit; i++) {
                total += (a[i] & mask) + offset;
            }
            return total;
        }
        function alias(g) {
            let total = 0;
            for (let i=0; i<4; i++) {
                total += limit;
                g.limit = i;
            }
            return total;
        }
        function test() {
            let a = [17,21,30,19,32,55,7];
            for (let j=0; j<4; j++) result.push(sum(a));
            limit = 3;
            mask = 3;
            offset = -0;
            result.push(sum(a), alias(globalThis));
            offset = {valueOf() { gc(); limit--; return 5; }};
            result.push(sum(a));
            return result.join(",");
        }
    "#;
    for budget in [200, 20000] { compare(source, 1, budget); }
}

#[test]
fn cold_numeric_binding_after_a_store_resumes_once() {
    compare(r#"
        var result = [0,0,0], reads = 0;
        function visit(a, n) {
            let total = 0;
            for (let i=0; i<3; i++) {
                a[i] = a[i] + 1;
                if (i > n) total += late;
            }
            return total;
        }
        function test() {
            for (let i=0; i<8; i++) visit(result, 9);
            Object.defineProperty(globalThis, "late", {
                get() { gc(); return ++reads; }
            });
            return visit(result, 0) + ":" + reads;
        }
    "#, 3, 20000);
}

#[test]
fn counted_view_bounds_follow_changed_and_negative_indices() {
    compare(r#"
        function test() {
            var a = new Float64Array(9), n = 9, sum = 0;
            for (var i = -1; i < n; ++i) {
                if (i < 0) continue;
                a[i] = i + 0.5;
                if (i === 3) ++i;
                sum += a[i];
            }
            for (var j = 0; j < n; ++j) {
                if (j === 5) n = 11;
                sum += a[j] || 1;
            }
            return [sum, a.join()].join();
        }
    "#, 1, 1000);
}

#[test]
fn handler_reads_branch_locals_after_a_numeric_guard_fails() {
    compare(r#"
        var data = [1,2,3,{valueOf() { gc(); throw 17; }}];
        function test() {
            var a = data, x = 0, y = 0, s = 0;
            try {
                for (var i = 0; i < 4; ++i) {
                    if (i & 1) { x = i + 1; y = i * 0.25; }
                    else { x = -i; y = 1; }
                    s += a[i];
                }
            } catch (e) {
                return [e, x, y, s, i].join();
            }
        }
    "#, 1, 1000);
}

#[test]
fn field_stores_survive_deopt_and_recheck_replaced_accessors() {
    compare(r#"
        var obj = {x: 1}, result = [];
        var data = [1, 2, {valueOf() {
            var old = obj.x;
            Object.defineProperty(obj, 'x', {
                get() { result.push(old); return old; },
                set(n) { old = n * 2; }
            });
            gc();
            return 3;
        }}, 4, 5];
        function test() {
            var p = obj, q = obj, a = data, sum = 0;
            for (var i = 0; i < 5; ++i) {
                p.x = q.x + 1;
                sum += a[i];
                sum += q.x;
            }
            return sum;
        }
    "#, 1, 1000);
}

#[test]
fn single_receiver_loop_drops_the_write_view_before_reentry() {
    let source = r#"
        var result=[], p={x:1,y:2};
        function sum(a, input) {
            let s=0;
            for(let i=0;i<80;i++) {
                a.x=(a.x+1)|0;
                a.y=(a.y+input[i&3])|0;
                s=(s+a.x+a.y)|0;
            }
            return s;
        }
        function test() {
            let input=[3,4,5,6];
            result.push(sum(p,input),sum(p,input));
            input[2]={valueOf() {
                input[2]=9;
                result.push(p.x,p.y);
                p.x=100;
                gc();
                return 9;
            }};
            return sum(p,input);
        }
    "#;
    for budget in [200, 4095] { compare(source, 1, budget); }
}

#[test]
fn polymorphic_array_fields_recover_on_getter_and_global_replacement() {
    compare(r#"
        var result = [], nodes = [{x:1,y:2},{a:1,x:2,y:3},{b:1,x:3,y:4},{c:1,x:4,y:5}];
        function sum() {
            var n, total = 0;
            for (var i = 0; i < 250; i++) {
                n = nodes[i & 3];
                total = (total + n.x * 2 + n.y) | 0;
            }
            return total;
        }
        function test() {
            result.push(sum(), sum());
            Object.defineProperty(nodes[2], 'x', {get() {
                result.push(1);
                nodes = [{x:2,y:3},{x:4,y:5},{x:6,y:7},{x:8,y:9}];
                gc();
                return 10;
            }});
            return sum();
        }
    "#, 1, 2000);
}

#[test]
fn array_callbacks_keep_fuel_coercion_and_prototype_effects() {
    let source = r#"
        var result = [];
        function test() {
            let input = [3,-4,-0,NaN,2147483647,,2,1];
            input[2] = {valueOf(){ result.push(47); gc(); return -2; }};
            let proto = Object.create(Array.prototype);
            Object.defineProperty(proto, 5, {get(){ result.push(13); return 7; }});
            Object.setPrototypeOf(input, proto);
            let scaled = input.map(x => (x*7 + 4) & 255);
            let even = scaled.filter(x => (x & 1) === 0);
            even.sort((a,b) => a-b);
            result.push(even.reduce((a,b) => (a+b)|0, 0), even.join());
            return result.join();
        }
    "#;
    for fuel in [8, 24, 53, 4096, 8000] { compare(source, 1, fuel); }
}

#[test]
fn typed_and_ordinary_storage_can_alternate_at_one_loop() {
    let source = r#"
        var result = [];
        function run(a, b, out) {
            for (let i=0; i<128; ++i) {
                a[i] = a[i] + b[i];
                out[i] = (out[i] + i) | 0;
            }
            result.push(a[0], a[50], a[127], out[127]);
        }
        function test() {
            let a = new Float64Array(128).fill(1.5);
            let b = new Float64Array(128).fill(2);
            let ints = new Int32Array(128);
            let dense = Array(128).fill(1);
            run(a,b,ints);
            run(dense,dense,dense);
            run(a,dense,ints);
            delete dense[50];
            Object.setPrototypeOf(dense,{get 50(){gc();return 9;}});
            run(b,dense,ints);
            run(a,a,ints);
            return result.join();
        }
    "#;
    for fuel in [100, 4300, 10000] { compare(source, 1, fuel); }
}

#[test]
fn byte_views_keep_conversion_and_aliasing_rules() {
    let source = r#"
        var result = [];
        function fill(a, x) {
            for (let i=0; i<a.length; ++i) {
                a[i] = i === 9 ? x : (i * 73 - 42);
                result.push(a[i]);
            }
        }
        function test() {
            let bytes = new Uint8Array(24);
            let clipped = new Uint8ClampedArray(bytes.buffer);
            fill(bytes, -513);
            fill(clipped, 257);
            fill(bytes, {valueOf(){gc(); return 257.75;}});
            fill(new Int8Array(bytes.buffer), -129);
            return clipped.join();
        }
    "#;
    for fuel in [36, 500] { compare(source, 1, fuel); }
}

#[test]
fn literal_windows_preserve_holes_constants_and_references() {
    compare(r#"
        var result = [];
        function pair(x) {
            return [x, 17, , 'middle', [], {n:x.n+1}, null, 2n];
        }
        function test() {
            for (let i=0; i<12; ++i) {
                let v = pair({n:i});
                gc();
                result.push(v[0].n, 2 in v, v[3], v[4].length, v[5].n, String(v[7]));
            }
            return result.join();
        }
    "#, 1, 2000);
}

#[test]
fn dense_literal_views_detach_before_alias_writes_and_collection() {
    compare(r#"
        function test() {
            let warm = [1,2,3,4], a = [1,2,3,4], b = [1,2,3,4], c = [1,2,3,4];
            let alias = a, total = 0;
            c[2] = {n: 37};
            for (let i=0; i<128; ++i) {
                let j = i & 3;
                let old = a[j];
                alias[j] = old + 1;
                total += b[j] + a[j] - old;
            }
            gc();
            if (total !== 448 || c[2].n !== 37 || a[0] !== 33 || b[0] !== 1 || warm[0] !== 1) {
                throw new Error("literal backing escaped its owner");
            }
            return total;
        }
    "#, 1, 20000);
}

#[test]
fn framed_receivers_follow_changed_and_nonobject_prototypes() {
    let source = r#"
        var result = [];
        function C(n) {
            if (n === 20) gc();
            this.a = n;
            if (n & 1) this.b = n+1;
        }
        function test() {
            C.prototype = {id: 1};
            for (let i=0; i<80; ++i) {
                if (i===15) C.prototype = {id: 2, set a(v){this.b = -v;}};
                if (i===42) C.prototype = null;
                if (i===55) C.prototype = {id: 3};
                let item = new C(i);
                result.push(item.id, item.a, item.b);
            }
            return result.join();
        }
    "#;
    for fuel in [39, 93, 500] { compare(source, 1, fuel); }
}

#[test]
fn literal_tail_is_reloaded_after_a_getter() {
    for count in [63, 64] {
        let prefix = "null,".repeat(count - 1);
        let source = format!(r#"
            var pending = true, holder = {{get x(){{gc();return 71;}}}};
            function test() {{
                while (pending) pending = false;
                return [{prefix}holder.x].join();
            }}
        "#);
        compare(&source, 1, 2000);
    }
}

#[test]
fn field_values_are_invalidated_by_aliases_and_joins() {
    let source = r#"
        var result = [];
        function sum(a,b) {
            let s=0;
            for (let i=0;i<80;i++) {
                a.x=(a.x-3)|0;
                a.y=(a.y+a.x)|0;
                b.x=i;
                if (i & 1) b.y=i+1;
                s=(s+a.x+a.y)|0;
            }
            return s;
        }
        function test() {
            let a={x:1,y:2}, b={x:3,y:4};
            result.push(sum(a,b),sum(a,a),sum(b,b),sum(b,a));
            return result.join();
        }
    "#;
    for budget in [64, 4095] { compare(source, 3, budget); }
}

#[test]
fn overflow_adds_and_dense_appends_recheck_their_guards() {
    let source = r#"
        var result = [];
        function add(o,v) { 'use strict'; o.f=v; }
        function push(a,v) { return a.push(v); }
        function test() {
            const a=[];
            for (let i=0;i<60;i++) {
                let o={a:1,b:2,c:3,d:4,e:5};
                if (i===45) Object.preventExtensions(o);
                if (i===47) Object.freeze(o);
                try { add(o,i); } catch (e) { result.push(e.name); }
                if (i===48) gc();
                if (i===50) a.push=function(v) { return v.f*2; };
                result.push(push(a,o));
            }
            return a.map(x=>x.f).join();
        }
    "#;
    for budget in [71, 4095] { compare(source, 4, budget); }
}

#[test]
fn countdown_and_shared_literals_guard_the_initial_decrement() {
    let source = r#"
        var result=[];
        function mix(n) {
            let a=1,b=1;
            do {
                a=(a+123456789)&65535;
                b=(b-123456789)&65535;
            } while(--n>=0);
            result.push(n,a,b);
        }
        function test() {
            mix(200);
            mix(-2147483648);
            mix(0);
            return result.join();
        }
    "#;
    for fuel in [39, 4095] { compare(source, 1, fuel); }
}

#[test]
fn read_modify_write_preserves_width_holes_and_aliases() {
    let source = r#"
        var result=[];
        function mix(a,b,n) {
            let j=0;
            while(--n>=0) {
                let prev=b[j], x=a[j]&31;
                b[j++]=(prev+x*23)&127;
            }
        }
        function test() {
            let a=Array(80).fill(3), b=new Int32Array(80);
            b.fill(7);
            mix(a,a,80);
            mix(b,b,80);
            mix(a,b,80);
            result.push(a[71],b[71]);
            delete a[58];
            Object.setPrototypeOf(a,{get 58(){gc();return 5;},set 58(x){result.push(x);}});
            mix(a,a,80);
            result.push(a[57],a[59]);
            return result.join();
        }
    "#;
    for fuel in [39, 193, 4095] { compare(source, 1, fuel); }
}

#[test]
fn masked_products_preserve_rounding_and_observable_intermediates() {
    let source = r#"
        var result = [0,0,0,0];
        function test() {
            let out = result, a = 2147483647, b = -2147483647, mix = 0;
            for (let i=0; i<128; ++i) {
                let x = a * (b & 16383) + (a >> 14) * b;
                mix = (mix + (x >> 7) + (x & 63)) | 0;
                out[i & 3] = mix;
            }
            for (let i=0; i<128; ++i) {
                let wide = a * b;
                out[0] = wide | 0;
                let both = a * (i & 31);
                out[1] = both + (both & 15);
            }
            return out.join();
        }
    "#;
    for fuel in [39, 193, 4095] { compare(source, 3, fuel); }
}
