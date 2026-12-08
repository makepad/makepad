//! Wave 3: the Wave 2 review's fix-forwards, BigInt, and the built-ins the
//! standard library gained (typed arrays, species, set methods, RegExp `v`).

#![forbid(unsafe_code)]
use makepad_js::JsRuntime;

fn runtime() -> JsRuntime {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    rt
}

/// The completion value of `source` as a string, or `Uncaught <error>`.
fn run(rt: &mut JsRuntime, source: &str) -> String {
    match rt.eval(source, "w3.js") {
        Ok(value) => rt.to_rust_string(value).expect("print result"),
        Err(error) => format!("Uncaught {}", rt.describe_exception(&error)),
    }
}

/// Each case in a runtime of its own.
fn check(cases: &[(&str, &str)]) {
    for (source, expected) in cases {
        assert_eq!(run(&mut runtime(), source), *expected, "{source}");
    }
}

#[test]
fn w3_annexb_global_lexical_is_skipped() {
    let mut rt = runtime();
    assert_eq!(run(&mut rt, "let t = 1; t"), "1");
    // Annex B.3.3.2: the name is a global lexical, so the block function is
    // not hoisted, and that is not an error.
    assert_eq!(run(&mut rt, "{ function t() { return 2; } } t"), "1", "global let keeps its value");
    assert_eq!(run(&mut rt, "Object.prototype.hasOwnProperty.call(this, 't')"), "false", "no var was made");
    assert_eq!(
        run(&mut rt, "var before = typeof u; { function u() { return 3; } } [before, u(), Object.keys(this).includes('u')].join()"),
        "undefined,3,true",
        "without the let the function hoists to an enumerable global var"
    );
    check(&[
        // B.3.3.3: an enclosing lexical of a direct eval also blocks the hoist.
        ("(function () { let q = 1; eval('{ function q() { return 2; } }'); return q; })()", "1"),
        ("(function () { eval('{ function q() { return 2; } }'); return q(); })()", "2"),
        // B.3.2.1: when `argumentsObjectNeeded` is true, "arguments" is in
        // `parameterNames`, so a block-scoped `function arguments()` is NOT hoisted
        // (matching official Test262 annexB/language/function-code/block-decl-func-skip-arguments.js).
        ("(function () { { function arguments() {} } return typeof arguments; })()", "object"),
        ("(function () { var before = typeof arguments; var inside; { inside = typeof arguments; function arguments() {} } return before + ':' + inside + ':' + typeof arguments; })()", "object:function:object"),
        ("(function (a = 0) { { function arguments() {} } return typeof arguments; })()", "object"),
    ]);
}

#[test]
fn w3_with_reference_resolved_once() {
    const PROXY: &str = "var log = []; var t = { x: 1 };
        var p = new Proxy(t, {
            has(t, k) { log.push('has:' + String(k)); return k in t; },
            get(t, k) { log.push('get:' + String(k)); return t[k]; },
            set(t, k, v) { log.push('set:' + String(k)); t[k] = v; return true; },
        });";
    // One resolution (`has`, then `@@unscopables`), then the read and the
    // store, each after its own `stillExists` check (GetBindingValue and
    // SetMutableBinding of an object environment record).
    const ONCE: &str = "has:x,get:Symbol(Symbol.unscopables),has:x,get:x,has:x,set:x|2";
    let proxy = |body: &str| format!("{PROXY} with (p) {{ {body} }} log.join() + '|' + t.x");
    assert_eq!(run(&mut runtime(), &proxy("x += 1;")), ONCE, "compound assignment resolves once");
    assert_eq!(run(&mut runtime(), &proxy("x++;")), ONCE, "update resolves once");
    assert_eq!(run(&mut runtime(), &proxy("x ??= 9;")), "has:x,get:Symbol(Symbol.unscopables),has:x,get:x|1", "short-circuit: no store");
    assert_eq!(run(&mut runtime(), &proxy("x = 5;")), "has:x,get:Symbol(Symbol.unscopables),has:x,set:x|5", "plain assignment");
    check(&[
        // The reference is resolved before the right-hand side runs.
        ("var o = { x: 0 }; var x = 'outer'; with (o) { x = (delete o.x, 1); } [o.x, x].join()", "1,outer"),
        ("var o = { x: 1 }; var x = 'outer'; with (o) { x += (delete o.x, 1); } [o.x, x].join()", "2,outer"),
        // A name no `with` object binds falls through to its static binding.
        ("var z = 1; with ({}) { z += 2; z++; z ||= 0; } z", "4"),
        ("(function () { var a = 1; with ({}) { a += 1; a++; a &&= a + 1; } return a; })()", "4"),
        ("(function () { const c = 1; with ({}) { try { c = 2; } catch (e) { return e.name + ':' + c; } } })()", "TypeError:1"),
        ("var o = {}; with (o) { fresh = 1; } [typeof fresh, 'fresh' in o].join()", "number,false"),
        // A strict function nested in the `with` body (P1-5).
        ("var r = []; with (Object.freeze({ x: 1 })) { (function () { 'use strict'; try { x = 2; } catch (e) { r.push(e.name); } })(); x = 3; r.push(x); } r.join()", "TypeError,1"),
        ("var r = [], o = { y: 1 }; with (o) { (function () { 'use strict'; try { y = (delete o.y, 2); } catch (e) { r.push(e.name); } })(); } r.join() + ':' + ('y' in o)", "ReferenceError:false"),
        ("var o = { v: 1, [Symbol.unscopables]: { v: true } }; var v = 'outer'; with (o) { v += '!'; } [o.v, v].join()", "1,outer!"),
    ]);
}

#[test]
fn w3_function_expr_name_yield_await() {
    check(&[
        // The name is checked against the expression's own [Yield, Await].
        ("function* g() { return (function yield() { return 1; })(); } g().next().value", "1"),
        ("async function f() { return (function await() { return 2; })(); } typeof f", "function"),
        ("(function yield() { return typeof yield; })() + (function await() { return typeof await; })()", "functionfunction"),
        ("function* g() { return (async function yield() {}).name; } g().next().value", "yield"),
        ("async function f() { return (function* await() {}).name; } typeof f", "function"),
    ]);
    for source in [
        "(function* yield() {})",
        "(async function await() {})",
        "(async function* yield() {})",
        "(async function* await() {})",
        "'use strict'; (function yield() {})",
        "function* g() { 'use strict'; (function yield() {}); }",
        "(function yi\\u0065ld() { 'use strict'; })",
        "(function v\\u0061r() {})",
    ] {
        let result = run(&mut runtime(), source);
        assert!(result.starts_with("Uncaught SyntaxError"), "{source}: {result}");
    }
}

#[test]
fn w3_function_source_is_shared_span() {
    check(&[
        (
            "function outer(a) { function inner(b) { return () => a + b; } return inner; }
             [outer.toString(), outer(1).toString(), outer(1)(2).toString()].join('|')",
            "function outer(a) { function inner(b) { return () => a + b; } return inner; }|function inner(b) { return () => a + b; }|() => a + b",
        ),
        (
            "var o = { m(x) { return x; }, get g() { return 1; }, async *ag() {}, ['c' + 1]() {} };
             [o.m, Object.getOwnPropertyDescriptor(o, 'g').get, o.ag, o.c1].map(String).join('|')",
            "m(x) { return x; }|get g() { return 1; }|async *ag() {}|['c' + 1]() {}",
        ),
        (
            "class A { static s() {} m() {} } class B extends A { constructor() { super(); } }
             [String(A), String(A.prototype.m), String(B)].join('|')",
            "class A { static s() {} m() {} }|m() {}|class B extends A { constructor() { super(); } }",
        ),
        ("new Function('a', 'b', 'return a + b').toString()", "function anonymous(a,b\n) {\nreturn a + b\n}"),
        ("new Function('return function inner(é) { return \"😀\"; }')().toString()", "function inner(é) { return \"😀\"; }"),
        ("eval('(function e() { return 3; })').toString() + (0, eval)('(x) => x').toString()", "function e() { return 3; }(x) => x"),
        ("var f = async (a, b) => { await a; }; f.toString() === f.toString() ? f.toString() : 'unstable'", "async (a, b) => { await a; }"),
        ("function* g() { yield 1; } g.toString() + Math.max.toString()", "function* g() { yield 1; }function max() { [native code] }"),
    ]);
    // Three nested functions share one copy of the source: before the span,
    // each held its own text.
    let mut rt = JsRuntime::new();
    let filler = "/*".to_string() + &"x".repeat(100_000) + "*/";
    let source = format!("function a() {{ function b() {{ function c() {{ {filler} return 1; }} return c; }} return b; }}");
    rt.collect_garbage(None);
    let before = rt.heap_stats().allocated_bytes;
    rt.eval(&source, "span.js").expect("define");
    let grown = rt.heap_stats().allocated_bytes - before;
    assert!(grown < 2 * source.len(), "source text is held once: grew {grown} for {} bytes", source.len());
    rt.set_stress_gc(true);
    assert_eq!(run(&mut rt, "a()()() + ':' + (a.toString().length - a()().toString().length)"), "1:54");
}

/// Each expression's value as a string, or the name of the error it throws.
fn kinds(cases: &[(&str, &str)]) {
    let mut rt = runtime();
    run(&mut rt, "function k(f) { try { return String(f()); } catch (e) { return e.name; } }");
    for (source, expected) in cases {
        assert_eq!(run(&mut rt, &format!("k(() => {source})")), *expected, "{source}");
    }
}

#[test]
fn w3_bigint_operator_matrix() {
    kinds(&[
        // BigInt with BigInt.
        ("[1n + 2n, 5n - 7n, 6n * 7n, 7n / 2n, -7n / 2n, 7n % 3n, -7n % 3n, 2n ** 64n].join()", "3,-2,42,3,-3,1,-1,18446744073709551616"),
        ("[5n & 3n, 5n | 3n, 5n ^ 3n, ~5n, -5n & 3n, 1n << 70n, -9n >> 1n, 8n >> -1n, 1n << -1n].join()", "1,7,6,-6,3,1180591620717411303424,-5,16,0"),
        ("[-(-1n), -0n, ~0n, 0n * -1n, 1_000n, 0x10n, 0o17n, 0b101n].join()", "1,0,-1,0,1000,16,15,5"),
        ("(() => { var x = 1n; var y = x++; var z = ++x; var w = x--; return [x, y, z, w, typeof y].join(); })()", "2,1,3,3,bigint"),
        ("(() => { var a = 5n; a += 2n; a *= a; a **= 2n; a %= 1000n; a <<= 2n; return a; })()", "1604"),
        ("(() => { var o = { v: 1n }; o.v++; var s = '5'; var old = s++; return [o.v, typeof old, old, s].join(); })()", "2,number,5,6"),
        // Arithmetic never mixes.
        ("1n + 1", "TypeError"),
        ("1 + 1n", "TypeError"),
        ("1n + true", "TypeError"),
        ("2n * '3'", "TypeError"),
        ("2n - true", "TypeError"),
        ("1n * { valueOf() { return 2; } }", "TypeError"),
        ("1n + { valueOf() { return 2n; } }", "3"),
        ("1n + '2'", "12"),
        ("'a' + 1n", "a1"),
        ("1n + {}", "1[object Object]"),
        ("1n / 0n", "RangeError"),
        ("1n % 0n", "RangeError"),
        ("2n ** -1n", "RangeError"),
        ("2n ** 2n ** 40n", "RangeError"),
        ("1n >>> 0n", "TypeError"),
        ("1n >>> 0", "TypeError"),
        ("+1n", "TypeError"),
        ("Math.max(1n)", "TypeError"),
        ("isNaN(1n)", "TypeError"),
        // Comparison mixes exactly.
        ("[1n < 2, 2 < 1n, 1n < 1.5, 2n > 1.5, 1n <= 1, 1n < Infinity, 1n > -Infinity].join()", "true,false,true,true,true,true,true"),
        ("[1n < '2', '1' < 2n, 1n < 'x', 1n >= 'x', 1n < NaN, 1n >= NaN].join()", "true,true,false,false,false,false"),
        ("[9007199254740993n > 9007199254740992, 2n ** 64n > 1e19, 2n ** 64n == 18446744073709551616].join()", "true,true,true"),
        ("1n < { valueOf() { return 2n; } }", "true"),
        ("1n < Symbol()", "TypeError"),
        // Equality.
        ("[1n == 1, 1 == 1n, 1n == 1.5, 1n == '1', '0x10' == 16n, 1n == 'x', 1n == true, 0n == false, 2n == true].join()", "true,true,false,true,true,false,true,true,false"),
        ("[1n == { valueOf() { return 1n; } }, 1n == Object(1n), 1n == null, 1n == undefined, 1n == Symbol()].join()", "true,true,false,false,false"),
        ("[1n === 1, 1n === 1n, 2n ** 70n === 2n ** 70n, Object.is(0n, -0n), [1n].includes(1n), [1n].indexOf(1n)].join()", "false,true,true,true,true,0"),
        // The other conversions.
        ("[0n ? 1 : 2, !!1n, !0n, typeof 1n, typeof Object(1n)].join()", "2,true,true,bigint,object"),
        ("[String(10n), `${2n ** 64n}`, (255n).toString(16), (-255n).toString(2), 10n.toLocaleString()].join()", "10,18446744073709551616,ff,-11111111,10"),
        ("(1n).toString(1)", "RangeError"),
        ("[Number(2n ** 53n), Number(2n ** 1024n), Number(-3n)].join()", "9007199254740992,Infinity,-3"),
        ("[({ 1n: 'a' })[1], ({ 0x10n: 'b' })['16'], [10, 20][1n]].join()", "a,b,20"),
        ("[Object(3n).valueOf() === 3n, Object.prototype.toString.call(1n)].join()", "true,[object BigInt]"),
        ("BigInt.prototype.valueOf.call(1)", "TypeError"),
        // BigInt().
        ("[BigInt('  12  '), BigInt(''), BigInt('0b101'), BigInt(true), BigInt(1e21), BigInt(Number.MAX_SAFE_INTEGER)].join()", "12,0,5,1,1000000000000000000000,9007199254740991"),
        ("BigInt('-0x1')", "SyntaxError"),
        ("BigInt('1n')", "SyntaxError"),
        ("BigInt('1.5')", "SyntaxError"),
        ("BigInt(1.5)", "RangeError"),
        ("BigInt(NaN)", "RangeError"),
        ("BigInt(undefined)", "TypeError"),
        ("BigInt(null)", "TypeError"),
        ("BigInt(Symbol())", "TypeError"),
        ("new BigInt(1)", "TypeError"),
        ("[BigInt.asUintN(64, -1n), BigInt.asIntN(64, 2n ** 63n), BigInt.asIntN(8, 255n), BigInt.asUintN(0, 5n), BigInt.asIntN(1, 1n)].join()", "18446744073709551615,-9223372036854775808,-1,0,-1"),
        ("BigInt.asUintN(2 ** 53 - 1, 5n)", "5"),
        ("BigInt.asUintN(-1, 1n)", "RangeError"),
        ("BigInt.asUintN(8, 1)", "TypeError"),
        // Literal syntax.
        ("[eval('0n'), eval('1_0n')].join()", "0,10"),
        ("eval('1.5n')", "SyntaxError"),
        ("eval('1e3n')", "SyntaxError"),
        ("eval('01n')", "SyntaxError"),
        ("eval('1n2')", "SyntaxError"),
        ("eval('0b12n')", "SyntaxError"),
    ]);
}

#[test]
fn w3_bigint_rooting_under_stress_gc() {
    let mut rt = runtime();
    // `fresh(v)` converts to a new BigInt nothing else holds, after
    // allocating enough to collect whatever the operator left unrooted.
    run(
        &mut rt,
        "function junk() { var a = []; for (var i = 0; i < 40; i++) a.push({ i: i, s: 'x' + i, b: BigInt(i) }); return a.length; }
         function fresh(v) { return { valueOf() { junk(); var r = v + 0n; junk(); return r; } }; }
         var A = 2n ** 80n, B = 3n ** 40n;",
    );
    for (source, expected) in [
        ("fresh(A) + fresh(B) === A + B", "true"),
        ("fresh(A) * fresh(B) === A * B", "true"),
        ("fresh(A * B + 7n) / fresh(B) === A", "true"),
        ("fresh(3n) ** fresh(40n) === B", "true"),
        ("[fresh(A) < fresh(A + 1n), fresh(A + 1n) < fresh(A), fresh(A) <= fresh(A), fresh(B) > fresh(A)].join()", "true,false,true,false"),
        ("[fresh(A) == A, A == fresh(A), fresh(A) == '1208925819614629174706176', fresh(A) != B].join()", "true,true,true,true"),
        ("(fresh(A) + '') + (1n * fresh(A)).toString()", "12089258196146291747061761208925819614629174706176"),
        // A literal is a constant of its function, alive as long as a closure is.
        ("function mk() { return function () { return 123456789012345678901234567890n; }; } var f = mk(); mk = null; junk(); f() === 123456789012345678901234567890n && String(f())", "123456789012345678901234567890"),
        ("var m = new Map(); m.set(2n ** 70n, 'a'); junk(); m.get(2n ** 70n) + m.has(1180591620717411303424n) + new Set([1n, 1n, 2n, 2]).size", "atrue3"),
        ("var keep = 5n, n = 5; for (var i = 0n; i < 2000n; i++) { keep = keep * 3n % 1000003n; n = n * 3 % 1000003; } Number(keep) === n", "true"),
    ] {
        assert_eq!(run(&mut rt, source), expected, "{source}");
    }
    rt.collect_garbage(None);
    let live = rt.heap_stats().bigints;
    assert!(live < 64, "dead BigInts are swept: {live} live");
    // An operation whose cost is known up front is charged before it runs,
    // and script cannot catch the budget.
    let r = run(&mut rt, "try { 2n ** 3000000n; 'done' } catch (e) { 'caught' }");
    assert!(r.starts_with("Uncaught"), "a huge power ends through the budget: {r}");
}

#[test]
fn w3_bigint_typed_arrays_and_dataview() {
    kinds(&[
        // Elements wrap to 64 bits.
        ("(() => { var a = new BigInt64Array(2); a[0] = -1n; a[1] = 2n ** 63n; return [a[0], a[1], typeof a[0], a.length, a.byteLength, BigInt64Array.BYTES_PER_ELEMENT].join(); })()", "-1,-9223372036854775808,bigint,2,16,8"),
        ("(() => { var a = new BigUint64Array(1); a[0] = -1n; return a[0]; })()", "18446744073709551615"),
        ("new BigInt64Array([1n, '2', true]).join()", "1,2,1"),
        ("new BigUint64Array(new BigInt64Array([-1n])).join()", "18446744073709551615"),
        ("BigInt64Array.of(1n, 2n).join() + BigUint64Array.from([3n], v => v * 2n).join()", "1,26"),
        ("Object.prototype.toString.call(new BigUint64Array(1))", "[object BigUint64Array]"),
        // BigInt and Number elements never mix.
        ("(() => { var a = new BigInt64Array(1); a[0] = 1; })()", "TypeError"),
        ("new BigInt64Array([1, 2])", "TypeError"),
        ("new BigInt64Array(new Int8Array(1))", "TypeError"),
        ("new Int8Array(new BigInt64Array(1))", "TypeError"),
        ("new BigInt64Array(2).set(new Int8Array(1))", "TypeError"),
        ("new Float64Array(1).set([1n])", "TypeError"),
        ("new BigInt64Array(1).fill(7)", "TypeError"),
        ("new BigInt64Array([1n]).map(v => 1)", "TypeError"),
        ("new Int8Array(1).with(0, 1n)", "TypeError"),
        // The methods.
        ("(() => { var a = new BigInt64Array(3); a.set([5n, 6n], 1); a.set(new BigUint64Array([9n])); return a.join(); })()", "9,5,6"),
        ("new BigInt64Array([3n, -1n, 2n]).sort().join()", "-1,2,3"),
        ("new BigUint64Array([3n, 1n, 2n]).sort((a, b) => (a < b ? 1 : -1)).join()", "3,2,1"),
        ("new BigInt64Array(3).fill(7n).join()", "7,7,7"),
        ("[new BigInt64Array([1n, 2n]).includes(2n), new BigInt64Array([1n, 2n]).indexOf(2n), new BigInt64Array([1n]).includes(1)].join()", "true,1,false"),
        ("new BigInt64Array([1n, 2n, 3n]).map(v => v * 2n).filter(v => v > 2n).join()", "4,6"),
        ("new BigInt64Array([1n, 2n, 3n]).slice(1).toReversed().with(0, 9n).join()", "9,2"),
        ("new BigInt64Array([2n, 1n]).toSorted().join() + new BigInt64Array(1).subarray(0).constructor.name", "1,2BigInt64Array"),
        ("new BigInt64Array(1).with(1, 1n)", "RangeError"),
        // DataView.
        ("(() => { var v = new DataView(new ArrayBuffer(16)); v.setBigInt64(0, -2n); v.setBigUint64(8, 2n ** 64n - 1n, true); return [v.getBigInt64(0), v.getBigUint64(0), v.getBigInt64(8, true), v.getUint8(0), v.getUint8(7), v.getInt32(4)].join(); })()", "-2,18446744073709551614,-1,255,254,-2"),
        ("(() => { var b = new ArrayBuffer(8); new DataView(b).setBigUint64(0, 0x0102030405060708n, true); return new Uint8Array(b).join(''); })()", "87654321"),
        ("new DataView(new ArrayBuffer(8)).setBigInt64(0, 1)", "TypeError"),
        ("new DataView(new ArrayBuffer(8)).getBigInt64(1)", "RangeError"),
        ("new DataView(new ArrayBuffer(4)).setBigInt64(0, 1n)", "RangeError"),
    ]);
}

#[test]
fn w3_typed_array_intrinsic_from_of_transfer() {
    kinds(&[
        // %TypedArray%
        ("(() => { var TA = Object.getPrototypeOf(Int8Array); return [TA !== Function.prototype, Object.getPrototypeOf(Uint8Array) === TA, Object.getPrototypeOf(BigInt64Array) === TA, TA.name, TA.length, TA.prototype === Object.getPrototypeOf(Int8Array.prototype), TA.prototype.constructor === TA, typeof TypedArray, TA[Symbol.species] === TA, Uint8Array[Symbol.species] === Uint8Array].join(); })()", "true,true,true,TypedArray,0,true,true,undefined,true,true"),
        ("new (Object.getPrototypeOf(Int8Array))()", "TypeError"),
        ("Object.getPrototypeOf(Int8Array)()", "TypeError"),
        // from and of
        ("[Uint8Array.from([1, 2]).join(), Int8Array.of(3, 4).join(), Uint8Array.from('123').join(), Uint8Array.from({ length: 2, 0: 7, 1: 8 }).join(), Float32Array.from([1, 2], function (v, i) { return v * this.k + i; }, { k: 10 }).join(), Uint8Array.from(new Set([5, 6])).join()].join('|')", "1,2|3,4|1,2,3|7,8|10,21|5,6"),
        ("Uint8Array.from.call(function (n) { return new Uint16Array(n + 1); }, [1, 2]).join()", "1,2,0"),
        ("(() => { class X extends Uint8Array {} var x = X.from([1, 2]); return [x instanceof X, x.length].join(); })()", "true,2"),
        ("Uint8Array.from.call({}, [])", "TypeError"),
        ("Uint8Array.from([], 1)", "TypeError"),
        ("Uint8Array.of.call(function () { return new Uint8Array(1); }, 1, 2)", "TypeError"),
        ("Uint8Array.of.call(Array, 1)", "TypeError"),
        // The tag is a getter.
        ("(() => { var proto = Object.getPrototypeOf(Int8Array.prototype); var d = Object.getOwnPropertyDescriptor(proto, Symbol.toStringTag); return [typeof d.get, d.set, d.enumerable, d.configurable, d.get.call(new Int8Array(1)), d.get.call({}), d.get.call(3), Object.prototype.toString.call(new Float64Array(1)), Object.prototype.toString.call(new ArrayBuffer(1)), Object.prototype.toString.call(new DataView(new ArrayBuffer(1)))].join(); })()", "function,,false,true,Int8Array,,,[object Float64Array],[object ArrayBuffer],[object DataView]"),
        // transfer
        ("(() => { var ab = new ArrayBuffer(4); var u = new Uint8Array(ab); u[0] = 7; var moved = ab.transfer(); return [ab.detached, ab.byteLength, u.length, moved.detached, moved.byteLength, new Uint8Array(moved)[0]].join(); })()", "true,0,0,false,4,7"),
        ("(() => { var ab = new ArrayBuffer(4); new Uint8Array(ab).set([1, 2, 3, 4]); var big = ab.transfer(6); var all = new Uint8Array(big).join(); var small = big.transferToFixedLength(2); return [all, new Uint8Array(small).join(), small.byteLength, big.detached].join('|'); })()", "1,2,3,4,0,0|1,2|2|true"),
        ("(() => { var ab = new ArrayBuffer(1); ab.transfer(); return ab.transfer(); })()", "TypeError"),
        ("ArrayBuffer.prototype.transfer.call({})", "TypeError"),
        ("new ArrayBuffer(1).transfer(-1)", "RangeError"),
        ("Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'detached').get.call({})", "TypeError"),
        ("ArrayBuffer[Symbol.species] === ArrayBuffer", "true"),
        // The copying methods keep the kind and leave the source alone.
        ("(() => { var a = new Int8Array([3, 1, 2]); return [a.toReversed().join(), a.toSorted().join(), a.toSorted((x, y) => y - x).join(), a.with(1, 9).join(), a.with(-1, 5).join(), a.join(), a.toSorted().constructor.name].join('|'); })()", "2,1,3|1,2,3|3,2,1|3,9,2|3,1,5|3,1,2|Int8Array"),
        ("new Int8Array(1).toSorted(1)", "TypeError"),
        ("new Int8Array(1).with(5, 1)", "RangeError"),
    ]);
    // A transfer moves the bytes: the heap does not count them twice.
    let mut rt = JsRuntime::new();
    rt.eval("var ab = new ArrayBuffer(1 << 20);", "transfer.js").expect("allocate");
    rt.collect_garbage(None);
    let before = rt.heap_stats().allocated_bytes;
    rt.eval("var moved = ab.transfer();", "transfer.js").expect("transfer");
    let grown = rt.heap_stats().allocated_bytes.saturating_sub(before);
    assert!(grown < 1 << 16, "transfer does not copy: grew {grown}");
    assert_eq!(run(&mut rt, "[ab.detached, moved.byteLength].join()"), "true,1048576");
}

#[test]
fn w3_array_species_tolocalestring_unscopables_join() {
    kinds(&[
        // ArraySpeciesCreate.
        ("(() => { class MyArray extends Array {} var m = new MyArray(1, 2, 3); return [Array[Symbol.species] === Array, m.map(x => x * 2) instanceof MyArray, m.map(x => x * 2).join(''), m.filter(x => x > 1) instanceof MyArray, m.filter(x => x > 1).length, m.slice(1) instanceof MyArray, m.slice(1).join(''), m.concat([4]) instanceof MyArray, m.concat([4]).length, m.flat() instanceof MyArray, m.flatMap(x => [x, x]).length, m.splice(0, 1) instanceof MyArray, m.length].join(); })()", "true,true,246,true,2,true,23,true,4,true,6,true,2"),
        ("(() => { var a = [1, 2, 3]; a.constructor = { [Symbol.species]: function (n) { this.args = n; this.length = 0; } }; var r = a.map(x => x + 1); return [Array.isArray(r), r.args, r[0], r[2], r.length].join(); })()", "false,3,2,4,0"),
        ("(() => { var a = [1, 2]; a.constructor = { [Symbol.species]: null }; var r = a.map(x => x); return [Array.isArray(r), Object.getPrototypeOf(r) === Array.prototype, r.length].join(); })()", "true,true,2"),
        ("(() => { var a = [1, 2]; a.constructor = undefined; return a.filter(x => x > 1).length; })()", "1"),
        ("(() => { var a = [1]; a.constructor = { [Symbol.species]: 1 }; return a.map(x => x); })()", "TypeError"),
        ("(() => { var a = [1]; a.constructor = 1; return a.slice(); })()", "TypeError"),
        ("(() => { var a = [1]; a.constructor = { [Symbol.species]: function () { return Object.freeze({}); } }; return a.map(x => x); })()", "TypeError"),
        ("Array.prototype.map.call({ length: 1, 0: 5, constructor: function () { throw 1; } }, x => x).join()", "5"),
        // A plain array keeps its dense results, holes included.
        ("(() => { var a = [1, , 3]; var m = a.map(x => x); var s = a.slice(0); return [1 in m, m.length, 1 in s, a.concat([4]).length, Object.getPrototypeOf(m) === Array.prototype, a.filter(() => true).length, a.splice(0, 1).length, a.length].join(); })()", "false,3,false,4,true,2,1,2"),
        // toLocaleString.
        ("(() => { var o = { toLocaleString() { return 'L'; } }; return [[o, o].toLocaleString(), [1, null, undefined, 'a'].toLocaleString(), [].toLocaleString(), Array.prototype.toLocaleString.length].join('|'); })()", "L,L|1,,,a||0"),
        ("(() => { var a = [1]; a.push(a); return a.toLocaleString(); })()", "1,"),
        ("[{ toLocaleString: 1 }].toLocaleString()", "TypeError"),
        // @@unscopables.
        ("(() => { var u = Array.prototype[Symbol.unscopables]; var d = Object.getOwnPropertyDescriptor(Array.prototype, Symbol.unscopables); return [Object.getPrototypeOf(u), u.flat, u.includes, u.toSorted, u.map, Object.keys(u).length, d.writable, d.enumerable, d.configurable].join(); })()", ",true,true,true,,16,false,false,true"),
        ("(() => { var values = 'outer', push = 'outer'; var r; with ([]) { r = [values, typeof push]; } return r.join(); })()", "outer,function"),
        // join reads the length before it converts the separator.
        ("(() => { var log = []; var o = { get length() { log.push('length'); return 0; } }; var sep = { toString() { log.push('sep'); return ','; } }; Array.prototype.join.call(o, sep); return log.join(); })()", "length,sep"),
    ]);
    // A replaced `Array[@@species]` getter is honoured for plain arrays too.
    check(&[(
        "Object.defineProperty(Array, Symbol.species, { get() { return function () { return { tag: 'own' }; }; }, configurable: true }); [1].map(x => x).tag",
        "own",
    )]);
}

#[test]
fn w3_collections_groupby_setmethods_weak_symbols() {
    kinds(&[
        ("(() => { var g = Map.groupBy([1, 2, 3, -0, 0], n => (n === 0 ? n : n % 2)); return [g instanceof Map, g.get(1).join(''), g.get(0).length, [...g.keys()].join(), Object.is([...g.keys()][1], 0), g.size].join(); })()", "true,13,3,1,0,true,2"),
        ("Map.groupBy('abca', c => c).get('a').length", "2"),
        ("Map.groupBy([1], 1)", "TypeError"),
        ("Map.groupBy(null, x => x)", "TypeError"),
        ("Map.groupBy(1, x => x)", "TypeError"),
        ("[Map[Symbol.species] === Map, Set[Symbol.species] === Set].join()", "true,true"),
        // The seven set methods.
        ("(() => { var a = new Set([1, 2, 3]), b = new Set([2, 3, 4]); return [[...a.union(b)].join(''), [...a.intersection(b)].join(''), [...a.difference(b)].join(''), [...a.symmetricDifference(b)].join(''), a.isSubsetOf(b), new Set([2]).isSubsetOf(a), a.isSupersetOf(new Set([1, 3])), a.isSupersetOf(b), a.isDisjointFrom(b), a.isDisjointFrom(new Set([9])), a.union(b) instanceof Set, a.size].join(); })()", "1234,23,1,14,false,true,true,false,false,true,true,3"),
        // The larger side decides which one is walked, and so the order.
        ("[[...new Set([1, 2, 3, 4]).intersection(new Set([3, 2]))].join(''), [...new Set([2, 3]).intersection(new Set([4, 3, 2, 1]))].join('')].join()", "32,23"),
        ("(() => { var like = { size: 2, has: v => v === 1 || v === 5, keys() { return [1, 5][Symbol.iterator](); } }; var s = new Set([1, 2, 3]); return [[...s.union(like)].join(''), [...s.intersection(like)].join(''), [...s.difference(like)].join(''), s.isSupersetOf(like), [...s.symmetricDifference(like)].join('')].join(); })()", "1235,1,23,false,235"),
        ("Object.is([...new Set([1]).union({ size: 1, has: () => false, keys() { return [-0][Symbol.iterator](); } })][1], 0)", "true"),
        // `this` is walked live while `has` runs, pinned against compaction.
        ("(() => { var s = new Set([1, 2, 3]); var seen = []; var like = { size: 10, has(v) { seen.push(v); if (v === 1) { s.delete(2); s.add(9); } return true; }, keys() { throw 1; } }; var r = s.intersection(like); return [seen.join(''), [...r].join('')].join(); })()", "139,139"),
        ("(() => { var s = new Set(); for (var i = 0; i < 40; i++) s.add(i); for (var i = 0; i < 30; i++) s.delete(i); var like = { size: 100, has(v) { var junk = []; for (var j = 0; j < 20; j++) junk.push({ j }); return v % 2 === 0; }, keys() { throw 1; } }; return [[...s.intersection(like)].join(''), [...s.difference(like)].join('')].join(); })()", "3032343638,3133353739"),
        ("(() => { var closed = 0; var like = { size: 1, has() { return true; }, keys() { return { next() { return { done: false, value: 7 }; }, return() { closed++; return {}; } }; } }; return [new Set([1, 2]).isSupersetOf(like), closed, new Set([7, 8]).isDisjointFrom(like), closed].join(); })()", "false,1,false,2"),
        // GetSetRecord.
        ("new Set().union(1)", "TypeError"),
        ("new Set().union({ size: NaN, has() {}, keys() {} })", "TypeError"),
        ("new Set().union({ size: undefined, has() {}, keys() {} })", "TypeError"),
        ("new Set().union({ size: -1, has() {}, keys() {} })", "RangeError"),
        ("new Set().union({ size: 1, has: 1, keys() {} })", "TypeError"),
        ("new Set().union({ size: 1, has() {}, keys: 1 })", "TypeError"),
        ("Set.prototype.union.call(new Map(), new Set())", "TypeError"),
        // Symbols as weak keys.
        ("(() => { var wm = new WeakMap(), ws = new WeakSet(), s = Symbol('k'); wm.set(s, 1); ws.add(s); return [wm.get(s), wm.has(s), ws.has(s), wm.has(Symbol('k')), wm.delete(s), wm.has(s), wm.has(Symbol.for('r')), ws.has(1)].join(); })()", "1,true,true,false,true,false,false,false"),
        ("new WeakMap().set(Symbol.iterator, 1).has(Symbol.iterator)", "true"),
        ("new WeakMap().set(Symbol.for('r'), 1)", "TypeError"),
        ("new WeakSet().add(Symbol.for('r'))", "TypeError"),
        ("new WeakMap().set(1, 1)", "TypeError"),
    ]);
    // A symbol key and its value live as long as the collection; an object
    // key nothing else holds does not keep its entry.
    let mut rt = runtime();
    run(
        &mut rt,
        "var wm = new WeakMap(), ws = new WeakSet(), s = Symbol('held'); wm.set(s, { tag: 'v' }); ws.add(s);
         (function () { wm.set({}, 'dead'); wm.set(Symbol('anon'), { tag: 'anon' }); })(); 0",
    );
    rt.collect_garbage(None);
    assert_eq!(run(&mut rt, "[wm.get(s).tag, ws.has(s), wm.has({})].join()"), "v,true,false");
}

#[test]
fn w3_json_hex4_boxed_space_bigint() {
    kinds(&[
        // `\u` takes exactly four hex digits.
        (r#"JSON.parse('"\\u0041\\u00e9"')"#, "Aé"),
        (r#"JSON.parse('"\\u+041"')"#, "SyntaxError"),
        (r#"JSON.parse('"\\u-041"')"#, "SyntaxError"),
        (r#"JSON.parse('"\\u 041"')"#, "SyntaxError"),
        (r#"JSON.parse('"\\u00G1"')"#, "SyntaxError"),
        // A Number or String object as `space` is unwrapped.
        ("JSON.stringify([1], null, new Number(2))", "[\n  1\n]"),
        ("JSON.stringify([1], null, new String('\\t'))", "[\n\t1\n]"),
        ("(() => { var n = new Number(1); n.valueOf = () => 3; return JSON.stringify([1], null, n); })()", "[\n   1\n]"),
        ("JSON.stringify([1], null, new Boolean(true))", "[1]"),
        ("JSON.stringify({ a: 1 }, null, { valueOf() { return 2; } })", "{\"a\":1}"),
        // A BigInt does not serialize, unless `toJSON` or a replacer turns it into something that does.
        ("JSON.stringify(1n)", "TypeError"),
        ("JSON.stringify({ a: 1n })", "TypeError"),
        ("JSON.stringify([Object(1n)])", "TypeError"),
        ("JSON.stringify({ a: 1n }, (k, v) => (typeof v === 'bigint' ? Number(v) : v))", "{\"a\":1}"),
        ("(() => { BigInt.prototype.toJSON = function () { return this.toString() + 'n'; }; try { return JSON.stringify({ a: 5n, b: [6n] }); } finally { delete BigInt.prototype.toJSON; } })()", "{\"a\":\"5n\",\"b\":[\"6n\"]}"),
    ]);
}

#[test]
fn w3_string_trim_aliases_wellformed() {
    kinds(&[
        ("[String.prototype.trimLeft === String.prototype.trimStart, String.prototype.trimRight === String.prototype.trimEnd, '  x '.trimLeft() + '|', '  x '.trimRight() + '|', String.prototype.trimLeft.name, String.prototype.trimRight.name, Object.getOwnPropertyDescriptor(String.prototype, 'trimLeft').enumerable].join()", "true,true,x |,  x|,trimStart,trimEnd,false"),
        ("['abc'.isWellFormed(), 'abc'.toWellFormed(), 'a\\u{1F600}'.isWellFormed(), 'a\\u{1F600}'.toWellFormed() === 'a\\u{1F600}', String.prototype.isWellFormed.length, String.prototype.toWellFormed.call(12)].join()", "true,abc,true,true,0,12"),
        ("String.prototype.isWellFormed.call(null)", "TypeError"),
        ("String.prototype.toWellFormed.call(undefined)", "TypeError"),
    ]);
}

#[test]
fn w3_regexp_v_flag_and_modifiers() {
    kinds(&[
        // The `v` flag.
        (r"(() => { var r = new RegExp('[\\p{L}--[a-z]]', 'v'); return [r.unicodeSets, r.unicode, r.flags, r.test('A'), r.test('a'), r.test('1')].join(); })()", "true,false,v,true,false,false"),
        ("[/a/dgimsuy.flags, /a/vy.flags, new RegExp('a', 'yvsmigd').flags, Object.getOwnPropertyDescriptor(RegExp.prototype, 'unicodeSets').get.call(RegExp.prototype)].join()", "dgimsuy,vy,dgimsvy,"),
        ("(() => { var log = []; var p = new Proxy({}, { get(t, k) { log.push(k); return true; } }); return Object.getOwnPropertyDescriptor(RegExp.prototype, 'flags').get.call(p) + ':' + log.join(); })()", "dgimsuvy:hasIndices,global,ignoreCase,multiline,dotAll,unicode,unicodeSets,sticky"),
        ("new RegExp('a', 'uv')", "SyntaxError"),
        ("new RegExp('a', 'vv')", "SyntaxError"),
        (r"[/^.$/v.test('\u{1F600}'), /\p{L}/v.test('é'), 'a\u{1F600}'.match(/[^a]/v)[0].length].join()", "true,true,2"),
        // Set operations and nested classes.
        (r"[/[\p{L}&&[a-f]]/v.test('c'), /[\p{L}&&[a-f]]/v.test('z'), /[[a-z]&&[^aeiou]]/v.test('b'), /[[a-z]&&[^aeiou]]/v.test('e')].join()", "true,false,true,false"),
        (r"[/^[\w--\d--_]+$/v.test('abc'), /^[\w--\d--_]+$/v.test('a1'), /^[\w--\d--_]+$/v.test('a_')].join()", "true,false,false"),
        (r"[/^[[a-c][x-z]\d]+$/v.test('ay5'), /^[[a-c][x-z]\d]+$/v.test('m'), /^[^[a-c]\d]$/v.test('z'), /^[^[a-c]\d]$/v.test('b')].join()", "true,false,true,false"),
        (r"/^[\-\&\[\]\|]+$/v.test('-&[]|')", "true"),
        (r"[/[\q{ab}c]/vi.test('AB'), /[[a-z]--[aeiou]]/vi.test('B'), /[[a-z]--[aeiou]]/vi.test('E')].join()", "true,true,false"),
        // Strings in classes.
        (r"[/^[\q{abc|d|ef}x]$/v.test('abc'), /^[\q{abc|d|ef}x]$/v.test('d'), /^[\q{abc|d|ef}x]$/v.test('x'), /^[\q{abc|d|ef}x]$/v.test('ab'), 'zabcz'.match(/[\q{ab|abc}]/v)[0]].join()", "true,true,true,false,abc"),
        (r"[/^[\q{ab|cd|e}--\q{cd}]$/v.test('ab'), /^[\q{ab|cd|e}--\q{cd}]$/v.test('cd'), /^[\q{ab|cd}&&\q{cd|x}]$/v.test('cd'), /^[\q{ab|cd}&&\q{cd|x}]$/v.test('ab'), /(?<=[\q{ab}])c/v.test('abc')].join()", "true,false,true,false,true"),
        ("new RegExp('[a--b&&c]', 'v')", "SyntaxError"),
        ("new RegExp('[a-z--b]', 'v')", "SyntaxError"),
        ("new RegExp('[(]', 'v')", "SyntaxError"),
        ("new RegExp('[a|b]', 'v')", "SyntaxError"),
        ("new RegExp('[a&&&b]', 'v')", "SyntaxError"),
        ("new RegExp('[!!]', 'v')", "SyntaxError"),
        ("new RegExp('[a-]', 'v')", "SyntaxError"),
        ("new RegExp('[-a]', 'v')", "SyntaxError"),
        (r"new RegExp('[^\\q{ab}]', 'v')", "SyntaxError"),
        (r"new RegExp('[\\q{ab}]', 'u')", "SyntaxError"),
        // Modifiers.
        ("[new RegExp('(?i:a)b').test('Ab'), new RegExp('(?i:a)b').test('AB'), /(?i:a)b/.test('ab'), /(?-i:a)b/i.test('aB'), /(?-i:a)b/i.test('AB')].join()", "true,false,true,true,false"),
        (r"[/(?s:.)./.test('\n\n'), /(?s:.)x/.test('\nx'), /(?m:^a)/.test('b\na'), /(?m:^a)|^c/.test('b\nc'), /(?-s:.)/s.test('\n'), /(?im-s:^a.)/s.test('x\nA\n'), /(?im-s:^a.)/s.test('x\nAb')].join()", "false,true,true,false,false,false,true"),
        // Case folding is a property of each op: it does not leak past the group.
        ("[/(?i:a(?-i:b)c)d/.test('AbCd'), /(?i:a(?-i:b)c)d/.test('ABCd'), /(?i:a(?-i:b)c)d/.test('AbCD')].join()", "true,false,false"),
        (r"[/(?i:(a))\1/.test('aA'), /(a)(?i:\1)/.test('aA'), /(?i:[a-c])[a-c]/.test('Bb'), /(?i:[a-c])[a-c]/.test('BB')].join()", "false,true,true,false"),
        ("[/(?i:a)(b)/.exec('Ab')[1], /(?i:a)(b)/.exec('Ab').length, /(?i:a)/.source, new RegExp('(?:a)').test('a'), new RegExp('(?i:)').test(''), /(?i-:a)/.test('A')].join()", "b,2,(?i:a),true,true,true"),
        ("new RegExp('(?ii:a)')", "SyntaxError"),
        ("new RegExp('(?i-i:a)')", "SyntaxError"),
        ("new RegExp('(?-:a)')", "SyntaxError"),
        ("new RegExp('(?x:a)')", "SyntaxError"),
        ("new RegExp('(?i-m-s:a)')", "SyntaxError"),
        ("new RegExp('(?i')", "SyntaxError"),
    ]);
}
