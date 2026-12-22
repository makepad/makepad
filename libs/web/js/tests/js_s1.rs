//! JS-S1: the core language and built-ins, run with a collection at every
//! safepoint so a missing GC root fails here instead of in a page.

#![forbid(unsafe_code)]

use makepad_js::{
    GcTracer, HostClassDef, HostClassId, HostTraceHook, JsBudget, JsContext, JsException, JsRuntime, JsValue, ObjId,
};

fn runtime() -> JsRuntime {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    rt
}

/// The result of `src` as script would print it, or `Uncaught <error>`.
fn show(rt: &mut JsRuntime, src: &str) -> String {
    match rt.eval(src, "test.js") {
        Ok(v) => rt.to_rust_string(v).unwrap_or_else(|_| "<unprintable>".into()),
        Err(e) => format!("Uncaught {}", rt.describe_exception(&e)),
    }
}

/// Runs each case in a fresh runtime and compares its printed result.
fn check(cases: &[(&str, &str)]) {
    for (src, expected) in cases {
        let mut rt = runtime();
        let got = show(&mut rt, src);
        assert_eq!(&got, expected, "script: {src}");
    }
}

#[test]
fn nan_boxing_roundtrip_and_negative_nan() {
    let negative_nan = f64::from_bits(0xFFF8_0000_0000_0000);
    let all_ones = f64::from_bits(0xFFFF_FFFF_FFFF_FFFF);
    for (name, n) in [
        ("-0", -0.0),
        ("NaN", f64::NAN),
        ("-NaN", negative_nan),
        ("all-ones NaN", all_ones),
        ("a signalling NaN in the tag range", f64::from_bits(0xFFF9_0000_0000_0001)),
        ("Infinity", f64::INFINITY),
        ("-Infinity", f64::NEG_INFINITY),
        ("MAX", f64::MAX),
        ("MIN_POSITIVE", f64::MIN_POSITIVE),
        ("5e-324", 5e-324),
        ("i32::MIN", i32::MIN as f64),
        ("i32::MAX", i32::MAX as f64),
    ] {
        let v = JsValue::from_f64(n);
        assert!(v.is_f64() && v.is_number(), "{name} stays a double");
        assert!(
            !(v.is_int() || v.is_object() || v.is_string() || v.is_symbol() || v.is_bigint() || v.is_undefined() || v.is_null() || v.is_bool() || v.is_hole() || v.is_catch_marker()),
            "{name} aliases no tagged value"
        );
        let back = v.as_number().expect("a number");
        if n.is_nan() {
            assert!(back.is_nan(), "{name} reads back as NaN");
            assert_eq!(v.bits(), JsValue::NAN.bits(), "{name} is the canonical NaN");
        } else {
            assert_eq!(back.to_bits(), n.to_bits(), "{name} round-trips bit for bit");
        }
    }
    for i in [i32::MIN, -1, 0, 1, i32::MAX] {
        let v = JsValue::from_i32(i);
        assert!(v.is_int() && v.is_number() && !v.is_f64(), "{i} is a tagged int32");
        assert_eq!(v.as_int(), Some(i), "{i} round-trips");
        assert_eq!(JsValue::number(i as f64), v, "number({i}) picks the int32 form");
    }
    assert!(JsValue::number(-0.0).is_f64(), "-0 is not stored as int32 0");
    assert!(JsValue::number(2147483648.0).is_f64(), "2^31 does not fit int32");
    assert_eq!(JsValue::from_obj(ObjId(u32::MAX)).as_obj(), Some(ObjId(u32::MAX)), "a full 32-bit object id");
    assert_eq!(std::mem::size_of::<JsValue>(), 8, "a value is 8 bytes");
    assert_eq!(std::mem::size_of::<makepad_js::reg_bytecode::RegOp>(), 4, "an instruction word is 4 bytes");
    check(&[
        ("1 / -0", "-Infinity"),
        ("Object.is(-(0 / 0), NaN)", "true"),
        ("var n = -(0/0); n !== n", "true"),
        ("2147483647 + 1", "2147483648"),
        ("-2147483648 - 1", "-2147483649"),
        ("var x = 2147483647; x++; x", "2147483648"),
        ("65536 * 65536", "4294967296"),
        ("0 * -5", "0"),
        ("Object.is(0 * -5, -0)", "true"),
        ("-2147483648 | 0", "-2147483648"),
        ("typeof (0/0)", "number"),
    ]);
}

#[test]
fn operators_and_coercion() {
    check(&[
        ("1 + 2 * 3 - 4 / 2", "5"),
        ("7 % 3 + -7 % 3", "0"),
        ("2 ** 10", "1024"),
        ("2 ** 3 ** 2", "512"),
        ("(-8) ** (1 / 3) !== (-8) ** (1 / 3)", "true"),
        ("5 | 3", "7"),
        ("5 & 3", "1"),
        ("5 ^ 3", "6"),
        ("~5", "-6"),
        ("1 << 31", "-2147483648"),
        ("-16 >> 2", "-4"),
        ("-16 >>> 28", "15"),
        ("-1 >>> 0", "4294967295"),
        ("null == undefined", "true"),
        ("null === undefined", "false"),
        ("'' == 0", "true"),
        ("'0' == false", "true"),
        ("'0' === false", "false"),
        ("null == 0", "false"),
        ("NaN !== NaN", "true"),
        ("NaN == NaN", "false"),
        ("Object.is(-0, +0) === false", "true"),
        ("Object.is(NaN, NaN) === true", "true"),
        ("-0 === +0", "true"),
        ("'1' + 2", "12"),
        ("'3' * '4'", "12"),
        ("1 + null", "1"),
        ("1 + undefined", "NaN"),
        ("true + true", "2"),
        ("[] + []", ""),
        ("[] + {}", "[object Object]"),
        ("[1, 2] + ''", "1,2"),
        ("({ valueOf: function () { return 42; } }) + 1", "43"),
        ("({ toString: function () { return 'x'; } }) + 1", "x1"),
        ("'b' > 'a' && 'a' < 'ab' && 2 < 10 && '2' > '10'", "true"),
        ("1 < 2 < 3", "true"),
        ("3 > 2 > 1", "false"),
        ("null >= 0 && !(null > 0) && !(undefined >= 0)", "true"),
        ("typeof 1 + typeof 'a' + typeof true + typeof undefined", "numberstringbooleanundefined"),
        ("typeof null + ' ' + typeof {} + ' ' + typeof function () {} + ' ' + typeof Symbol()", "object object function symbol"),
        ("typeof notDeclaredAnywhere", "undefined"),
        ("!'' && !0 && !null && !undefined && !NaN && !![] && !!{} && !!'0'", "true"),
        ("0 || 'a'", "a"),
        ("1 && 'b'", "b"),
        ("0 && explode()", "0"),
        ("var a = 5; a += 2; a *= 3; a -= 1; a /= 4; a %= 3; a **= 2; a", "4"),
        ("var b = 6; b <<= 2; b >>= 1; b >>>= 1; b |= 8; b &= 12; b ^= 5; b", "9"),
        ("var c = 1; c++ + ++c", "4"),
        ("var d = '5'; d++; d", "6"),
        ("var o = { n: 1 }; o.n++; ++o.n; o['n'] += 10; o.n--", "13"),
        ("void 0", "undefined"),
        ("(1, 2, 3)", "3"),
        ("true ? 'y' : 'n'", "y"),
        ("0.1 + 0.2", "0.30000000000000004"),
        ("1e21 + ' ' + 1e-7 + ' ' + 123456789012345680000 + ' ' + 0.000001", "1e+21 1e-7 123456789012345680000 0.000001"),
        ("'x' in { x: 1 } && !('y' in { x: 1 }) && 0 in [7]", "true"),
        ("var o = { x: 1 }; delete o.x && !('x' in o)", "true"),
        ("0x10 + 0b11 + 0o17 + 1_000", "1034"),
        ("+'  12  ' + +'' + +'0x1f' + +true", "44"),
        ("+'1 2'", "NaN"),
        ("Symbol() + ''", "Uncaught TypeError: Cannot convert a Symbol value to a string"),
    ]);
}

#[test]
fn comparison_values_and_fused_branches() {
    let mut rt = runtime();
    for (op, above, same, unordered) in [
        ("<", false, false, false), ("<=", false, true, false),
        (">", true, false, false), (">=", true, true, false),
        ("==", false, true, false), ("!=", true, false, true),
        ("===", false, false, false), ("!==", true, true, true),
    ] {
        let src = format!("(function () {{
            let calls = 0, left = {{ valueOf() {{ calls++; return 2 }} }};
            function pair(a, b) {{
                let value = a {op} b;
                let branch = a {op} b ? true : false;
                return value === branch ? value : 'mismatch';
            }}
            return [pair(left, 1), pair(left, 2), pair(left, NaN), calls].join();
        }})()");
        let calls = if op.len() == 3 { 0 } else { 6 };
        assert_eq!(show(&mut rt, &src), format!("{above},{same},{unordered},{calls}"), "{op}");
    }
}

#[test]
fn assignment_references_and_binary_operands() {
    check(&[
        (
            "let target = {}, original = target, log = '';
             let src = { get x() { log += 'g'; target = {}; } };
             ({ x: target[(log += 'k', 'v')] = (log += 'd', 8) } = src);
             let env = { f: 0 };
             with (env) {
                 [f = function() {}] = [];
                 for (f of [f.name + '!']) {}
             }
             [log, original.v, target.v, env.f].join()",
            "kgd,8,,f!",
        ),
        (
            "let log = '';
             class Base { set x(v) { log += 's'; this.saved = v; } }
             class Derived extends Base {
                 #n;
                 run() {
                     let src = { get x() {
                         log += 'g';
                         Object.setPrototypeOf(Derived.prototype, { set x(v) { log += '!'; } });
                         return 8;
                     } };
                     ({ x: super[(log += 'k', 'x')] } = src);
                     [this.#n] = [this.saved + 1];
                     for (this.#n of [this.#n + 1]) {}
                     return [log, this.saved, this.#n].join();
                 }
             }
             new Derived().run()",
            "kgs,8,10",
        ),
        (
            "let log = '', value = 1;
             let key = { toString() { log += 'k'; return 'x' } };
             let o = { get x() { log += 'g'; return value }, set x(v) { log += 's'; value = v } };
             let old = o[key]++, next = ++o[key];
             o[key] *= (log += 'r', 2);
             o[key] ||= (log += '!', 0);
             o[key] &&= (log += 'r', 7);
             [old, next, value, log].join()",
            "1,3,7,kgskgskgrskgkgrs",
        ),
        (
            "class B { get x() { return this.v } set x(n) { this.v = n } }
             class C extends B {
                 #n = 2;
                 run(k) {
                     this.v = 3;
                     let old = super[k]++;
                     this.#n += super.x;
                     super.x &&= this.#n;
                     super[k] ??= 99;
                     this.v += ++this.#n;
                     return [old, this.v, this.#n].join();
                 }
             }
             new C().run('x')",
            "3,13,7",
        ),
        (
            "let obj = {n: 1}, old, f;
             with (obj) { old = n++; n += 3; n &&= n *= 2; f ||= function(){} }
             [old, obj.n, f.name].join()",
            "1,10,f",
        ),
        (
            "function ops(n) { return [n + -128, n + 127, n + 128, n & 31, n & 32, n & 65536,
                 n | 3, n ^ 7, n << 32, n >> 31, n >>> 31, n ** 2].join() }
             ops(-1)",
            "-129,126,127,31,32,65536,-1,-8,-1,-1,1,1",
        ),
    ]);
}

#[test]
fn shadow_realm_wrappers_translate_errors_and_keep_the_caller() {
    let mut rt = runtime();
    let script = "
        let realm = new ShadowRealm();
        let call = realm.evaluate('(fn, n) => fn(n) + 1');
        let object = realm.evaluate('() => ({})');
        function throwsHere(action, C) {
            try { action(); } catch (e) { return Object.getPrototypeOf(e) === C.prototype; }
            return false;
        }
        [call.length, call(x => 2 * x, 20),
         throwsHere(() => realm.evaluate('('), SyntaxError),
         throwsHere(() => realm.evaluate('throw 1'), TypeError),
         throwsHere(() => call({}, 1), TypeError),
         throwsHere(() => call(() => { throw 1 }, 1), TypeError),
         throwsHere(() => object(), TypeError), realm.evaluate('40 + 2')].join()";
    assert_eq!(show(&mut rt, script), "2,41,true,true,true,true,true,42");
    let metadata = r#"
        let target = realm.evaluate(`
            globalThis.reads = "";
            Object.defineProperties(() => {}, {
                length: {get() { reads += "L"; return 3.75; }},
                name: {get() { reads += "N"; return "imported"; }}
            })
        `);
        [target.name, target.length, realm.evaluate('reads'),
         throwsHere(() => realm.evaluate('Object.defineProperty(() => {}, "name", {get() {throw 1}})'), TypeError)].join()
    "#;
    assert_eq!(show(&mut rt, metadata), "imported,3,LN,true");
    rt.set_budget(JsBudget { ops_remaining: 256, ..rt.budget() });
    assert!(matches!(rt.eval("realm.evaluate('while (true) {}')", "budget.js"), Err(JsException::BudgetExceeded)));
    assert_eq!(show(&mut rt, "call(x => x, 41)"), "42");
}

#[test]
fn closures_and_let_loop_capture() {
    check(&[
        ("let fns = []; for (let i = 0; i < 5; i++) fns.push(() => i); fns.map(f => f()).join()", "0,1,2,3,4"),
        ("var fns = []; for (var i = 0; i < 5; i++) fns.push(() => i); fns.map(f => f()).join()", "5,5,5,5,5"),
        ("function outer() { var fns = []; for (var i = 0; i < 5; i++) fns.push(function () { return i; }); return fns.map(function (f) { return f(); }).join(); } outer()", "5,5,5,5,5"),
        ("function outer() { let fns = []; for (let i = 0; i < 3; i++) { let j = i * 2; fns.push(() => i + j); } return fns.map(f => f()).join(); } outer()", "0,3,6"),
        ("function counter() { let n = 0; return { inc: () => ++n, get: () => n }; } var a = counter(), b = counter(); a.inc(); a.inc(); b.inc(); a.get() * 10 + b.get()", "21"),
        ("function adder(x) { return function (y) { return function (z) { return x + y + z; }; }; } adder(1)(2)(3)", "6"),
        ("var fns = []; for (let i = 0; i < 3; i++) { fns.push(() => i); i++; } fns.map(f => f()).join()", "1,3"),
        ("var out = []; for (let i = 0; i < 4; i++) { if (i === 1) continue; if (i === 3) break; out.push(() => i); } out.map(f => f()).join()", "0,2"),
        ("var fns = []; var o = { a: 1, b: 2 }; for (let k in o) fns.push(() => k); fns.map(f => f()).join()", "a,b"),
        ("var fns = []; var n = 0; while (n < 3) { let m = n; fns.push(() => m); n++; } fns.map(f => f()).join()", "0,1,2"),
        ("function f() { var x = 1; function g() { x++; return x; } g(); return g() + x; } f()", "6"),
        ("var add = (a, b) => a + b; var sq = x => x * x; var k = () => ({ v: 1 }); add(sq(3), k().v)", "10"),
        ("var f = (a, b) => { var c = a * b; return c + 1; }; f(3, 4)", "13"),
        ("function Timer() { this.n = 7; this.read = () => this.n; } var t = new Timer(); var r = t.read; r()", "7"),
        ("function f() { return (() => arguments.length + arguments[0])(); } f(10, 20, 30)", "13"),
        ("var fact = function self(n) { return n <= 1 ? 1 : n * self(n - 1); }; fact(5)", "120"),
        ("var x = 'global'; function f() { return x; } function g() { var x = 'local'; return f(); } g()", "global"),
        ("function f() { try { throw 1; } catch (e) { var g = () => e + 1; } return g(); } f()", "2"),
        ("function mk() { var fs = []; for (var i = 0; i < 3; i++) { (function (j) { fs.push(function () { return j; }); })(i); } return fs; } mk().map(function (f) { return f(); }).join()", "0,1,2"),
    ]);
}

#[test]
fn tdz_and_const_assignment() {
    check(&[
        ("{ x; let x = 1; }", "Uncaught ReferenceError: Cannot access a lexical variable before initialization"),
        ("function f() { return y; let y = 2; } f()", "Uncaught ReferenceError: Cannot access a lexical variable before initialization"),
        ("function f() { var g = () => z; var r; try { r = g(); } catch (e) { r = e.name; } let z = 3; return r + ':' + g(); } f()", "ReferenceError:3"),
        ("x; let x = 1;", "Uncaught ReferenceError: Cannot access a lexical variable before initialization"),
        ("typeof tdzVar; let tdzVar = 1;", "Uncaught ReferenceError: Cannot access a lexical variable before initialization"),
        ("{ x = 5; let x; }", "Uncaught ReferenceError: Cannot access a lexical variable before initialization"),
        ("const c = 1; c = 2;", "Uncaught TypeError: Assignment to constant variable."),
        ("function f() { const c = 1; c = 2; } f()", "Uncaught TypeError: Assignment to constant variable 'c'."),
        ("function f() { const c = 1; var g = () => { c++; }; g(); } f()", "Uncaught TypeError: Assignment to constant variable 'c'."),
        ("function f() { const c = 1; try { c = 2; } catch (e) { return e instanceof TypeError && c === 1; } } f()", "true"),
        ("const o = { n: 1 }; o.n = 2; o.n", "2"),
        ("let a = 1; { let a = 2; { let a = 3; } } a", "1"),
        ("var v = typeof hoisted; var hoisted = 1; v", "undefined"),
        ("var r = hoistedFn(); function hoistedFn() { return 'ok'; } r", "ok"),
        ("function f() { { function inner() { return 1; } } return typeof inner; } function g() { 'use strict'; { function inner() { return 1; } } return typeof inner; } f() + ',' + g()", "function,undefined"),
        ("let a = 1; let a = 2;", "Uncaught SyntaxError: Identifier 'a' has already been declared (test.js:1)"),
        ("{ let a = 1; let a = 2; }", "Uncaught SyntaxError: Identifier 'a' has already been declared (test.js:1)"),
        ("const k;", "Uncaught SyntaxError: Missing initializer in const declaration (test.js:1)"),
        ("switch (1) { case 0: let q = 1; break; case 1: q; }", "Uncaught ReferenceError: Cannot access a lexical variable before initialization"),
        ("'use strict'; undeclared = 1;", "Uncaught ReferenceError: undeclared is not defined"),
        ("sloppy = 1; sloppy + 1", "2"),
        ("for (const i = 0; i < 2; i++) {}", "Uncaught TypeError: Assignment to constant variable 'i'."),
        ("var s = 0; for (const k in { a: 1, b: 2 }) s++; s", "2"),
    ]);
    // Script-level `let` and `const` persist across scripts of one realm.
    let mut rt = runtime();
    assert_eq!(show(&mut rt, "let counter = 1; const LIMIT = 10;"), "undefined");
    assert_eq!(show(&mut rt, "counter += LIMIT; counter"), "11", "a later script sees the bindings");
    assert_eq!(show(&mut rt, "LIMIT = 1"), "Uncaught TypeError: Assignment to constant variable.");
    let counter = rt.get_global("counter");
    assert_eq!(counter.as_int(), Some(11), "get_global reads a lexical binding");
}

#[test]
fn prototypes_and_es6_classes() {
    let classes = "
        class Animal {
            constructor(name) { this.name = name; }
            speak() { return this.name + ' makes a sound'; }
            get tag() { return '<' + this.name + '>'; }
            set tag(v) { this.name = v; }
            static create(name) { return new this(name); }
            static get kind() { return 'animal'; }
        }
        class Dog extends Animal {
            constructor(name, tricks) { super(name); this.tricks = tricks; }
            speak() { return super.speak() + ', woof'; }
            static create(name) { var d = super.create(name); d.made = true; return d; }
        }
        class Puppy extends Dog {}
    ";
    let cases: &[(&str, &str)] = &[
        ("new Dog('Rex', 2).speak()", "Rex makes a sound, woof"),
        ("var d = new Dog('Rex', 2); (d instanceof Dog) + ',' + (d instanceof Animal) + ',' + (d instanceof Object) + ',' + (d instanceof Array)", "true,true,true,false"),
        ("new Dog('Rex', 2).tricks", "2"),
        ("Animal.create('Tom').speak()", "Tom makes a sound"),
        ("var d = Dog.create('Bo'); (d instanceof Dog) + ':' + d.made + ':' + d.name", "true:true:Bo"),
        ("Dog.kind", "animal"),
        ("var a = new Animal('x'); a.tag = 'y'; a.tag", "<y>"),
        ("var p = new Puppy('Pip', 1); p.speak() + '|' + p.tricks + '|' + (p instanceof Dog)", "Pip makes a sound, woof|1|true"),
        ("Object.getPrototypeOf(Dog) === Animal && Object.getPrototypeOf(Dog.prototype) === Animal.prototype", "true"),
        ("Dog.prototype.constructor === Dog && Dog.name === 'Dog' && Dog.length === 2", "true"),
        ("typeof Animal + ',' + Object.keys(new Animal('n')).join() + ',' + Object.keys(Animal.prototype).length", "function,name,0"),
        ("Animal('x')", "Uncaught TypeError: Class constructor cannot be invoked without 'new'"),
        ("class Bad extends Animal { constructor() { this.x = 1; } } new Bad()", "Uncaught ReferenceError: Must call super constructor in derived class before accessing 'this' or returning from derived constructor"),
        ("class Twice extends Animal { constructor() { super('a'); super('b'); } } new Twice()", "Uncaught ReferenceError: Super constructor may only be called once"),
        ("class NoSuper extends Animal { constructor() {} } new NoSuper()", "Uncaught ReferenceError: Must call super constructor in derived class before accessing 'this' or returning from derived constructor"),
        ("class X extends 5 {}", "Uncaught TypeError: Class extends value is not a constructor or null"),
        ("var C = class Named { who() { return Named.name; } }; new C().who() + typeof Named", "Namedundefined"),
        ("var Anon = class {}; Anon.name", "Anon"),
        ("class E2 extends Error { constructor(m) { super(m); this.code = 7; } } var e = new E2('boom'); (e instanceof E2) + ',' + (e instanceof Error) + ',' + e.message + ',' + e.code + ',' + e.name", "true,true,boom,7,Error"),
        ("class Stack extends Array { top() { return this[this.length - 1]; } } var s = new Stack(); s.push(1, 2, 3); s.top() + ':' + s.length + ':' + Array.isArray(s) + ':' + (s instanceof Stack)", "3:3:true:true"),
        ("class A { m() { return new.target === undefined; } } function F() { return new.target === F; } new A().m() + ',' + new F() + ',' + F()", "true,[object Object],false"),
    ];
    for (src, expected) in cases {
        let mut rt = runtime();
        assert_eq!(show(&mut rt, classes), "undefined", "the class declarations load");
        assert_eq!(&show(&mut rt, src), expected, "script: {src}");
    }
    check(&[
        ("function P(x) { this.x = x; } P.prototype.get = function () { return this.x; }; var p = new P(4); p.get() + ':' + (p.constructor === P) + ':' + p.hasOwnProperty('x') + ':' + p.hasOwnProperty('get')", "4:true:true:false"),
        ("function A() {} function B() {} B.prototype = Object.create(A.prototype); var b = new B(); (b instanceof A) + ',' + A.prototype.isPrototypeOf(b) + ',' + (Object.getPrototypeOf(b) === B.prototype)", "true,true,true"),
        ("var o = Object.create(null); o.k = 1; (Object.getPrototypeOf(o) === null) + ',' + ('toString' in o) + ',' + Object.keys(o).join()", "true,false,k"),
        ("var base = { hi: function () { return 'hi ' + this.n; } }; var o = Object.create(base); o.n = 1; o.hi()", "hi 1"),
        ("var o = { __proto__: { inherited: 1 }, own: 2 }; o.inherited + o.own + Object.keys(o).length", "4"),
        ("var o = {}; o.__proto__ = Array.prototype; o instanceof Array", "true"),
        ("function F() { return { custom: true }; } new F().custom", "true"),
        ("function F() { this.a = 1; return 5; } new F().a", "1"),
        ("var proto = { x: 1 }; var o = Object.create(proto); o.x = 2; proto.x + ',' + o.x", "1,2"),
        ("var a = {}; var b = Object.create(a); Object.setPrototypeOf(a, b)", "Uncaught TypeError: Cyclic __proto__ value"),
    ]);
}

fn check_type_error(rt: &mut JsRuntime, error: JsException, message: &str, location: &str) {
    let JsException::Thrown(value) = error else { panic!("expected a thrown TypeError") };
    rt.set_global("caught", value);
    let header = format!("TypeError: {message}");
    assert_eq!(rt.describe_exception(&error), header);
    assert_eq!(show(rt, "caught instanceof TypeError && caught.message"), message);
    let stack = show(rt, "caught.stack");
    let mut lines = stack.lines();
    assert_eq!(lines.next(), Some(header.as_str()));
    assert!(lines.next().unwrap().ends_with(&format!(" ({location})")), "{stack}");
}

#[test]
fn type_errors_keep_source_locations_in_the_stack() {
    for (src, message, location) in [
        ("null.x", "Cannot read properties of null (reading 'x')", "test.js:1"),
        ("undefined.x = 1", "Cannot set properties of undefined (setting 'x')", "test.js:1"),
        ("var o = {}; o.f()", "o.f is not a function (it is undefined)", "test.js:1"),
        ("var o = { a: { list: [] } };\no.a.list[0]?.run();\nnew o.a.Missing(1)", "o.a.Missing is not a constructor (it is undefined)", "test.js:3"),
        ("var o = { a: { n: 5 } };\n\no.a?.n(...[1])", "o.a?.n is not a function (it is 5)", "test.js:3"),
        ("function tag() {} var t = { s: 'x' }; t.s`a`", "t.s is not a function (it is the string \"x\")", "test.js:1"),
        ("var call = Function.prototype.call;\ncall.call(null)", "null is not a function", "test.js:2"),
        ("new (function () { 'use strict'; return () => 1; }())()", "object is not a constructor", "test.js:1"),
        ("a = 1; b = a\n(function () {})\n", "a is not a function (it is 1)", "test.js:2"),
        ("'abc'.nope()", "\"abc\".nope is not a function (it is undefined)", "test.js:1"),
        ("new (() => 1)()", "object is not a constructor", "test.js:1"),
        ("new Math.max()", "Math.max is not a constructor (it is a function)", "test.js:1"),
        ("null()", "null is not a function", "test.js:1"),
        ("var x = 5; x()", "x is not a function (it is 5)", "test.js:1"),
        ("({}).a.b", "Cannot read properties of undefined (reading 'b')", "test.js:1"),
        ("eval('null.x')", "Cannot read properties of null (reading 'x')", "<eval>:1"),
    ] {
        let mut rt = runtime();
        let error = rt.eval(src, "test.js").expect_err(src);
        check_type_error(&mut rt, error, message, location);
    }
}

#[test]
fn try_catch_finally_control_flow() {
    check(&[
        ("var log = []; try { log.push('t'); throw new Error('x'); } catch (e) { log.push('c:' + e.message); } finally { log.push('f'); } log.join()", "t,c:x,f"),
        ("function f() { try { return 'try'; } finally { return 'finally'; } } f()", "finally"),
        ("var log = []; function f() { try { return 'try'; } finally { log.push('ran'); } } f() + ':' + log.join()", "try:ran"),
        ("function f() { try { throw 1; } catch (e) { return 'catch'; } finally { return 'finally'; } } f()", "finally"),
        ("var log = []; function f() { try { try { throw 'inner'; } finally { log.push('f1'); } } catch (e) { log.push('c:' + e); } finally { log.push('f2'); } return log.join(); } f()", "f1,c:inner,f2"),
        ("function c() { throw new RangeError('deep'); } function b() { c(); } function a() { b(); } var r; try { a(); } catch (e) { r = e.name + ':' + e.message; } r", "RangeError:deep"),
        ("function c() { throw new Error('deep'); } function b() { c(); } function a() { b(); } try { a(); } catch (e) { var s = e.stack; } typeof s === 'string' && s.length > 0 && s.indexOf('Error: deep') === 0 && s.indexOf('at c (test.js:1)') > 0 && s.indexOf('at b') > s.indexOf('at c') && s.indexOf('at a') > s.indexOf('at b')", "true"),
        ("var log = []; for (var i = 0; i < 3; i++) { try { if (i === 1) continue; if (i === 2) break; log.push('b' + i); } finally { log.push('f' + i); } } log.join()", "b0,f0,f1,f2"),
        ("var log = []; outer: for (var i = 0; i < 2; i++) { for (var j = 0; j < 2; j++) { try { if (j === 1) continue outer; log.push(i + '' + j); } finally { log.push('f'); } } } log.join()", "00,f,f,10,f,f"),
        ("function f() { for (var i = 0; i < 3; i++) { try { return i; } finally { if (i < 2) continue; } } return 'end'; } f()", "2"),
        ("function f() { try { throw 1; } finally { return 'swallowed'; } } f()", "swallowed"),
        ("var r = ''; try { try { throw 'a'; } catch (e) { throw e + 'b'; } finally { r += 'F'; } } catch (e) { r += e; } r", "Fab"),
        ("try { throw 1; } catch { 'no binding' }", "no binding"),
        ("var x = 'outer'; function f() { try { let x = 'inner'; return x; } finally { g(x); } } var seen; function g(v) { seen = v; } f() + ':' + seen", "inner:outer"),
        ("try { null.f(); } catch (e) { e instanceof TypeError }", "true"),
        ("try { undefinedFunction(); } catch (e) { e instanceof ReferenceError && e.message }", "undefinedFunction is not defined"),
        ("throw { code: 42 }", "Uncaught [object Object]"),
        ("throw 'plain'", "Uncaught plain"),
        ("function f() { var fns = []; for (var i = 0; i < 2; i++) { try { let v = i * 10; fns.push(() => v); throw 0; } catch (e) { let w = i + 1; fns.push(() => w); } } return fns.map(g => g()).join(); } f()", "0,1,10,2"),
        ("var e = new Error('m', { cause: 'c' }); e.cause + ':' + String(e) + ':' + Object.keys(e).length", "c:Error: m:0"),
    ]);
}

#[test]
fn sparse_array_copy_order_is_visible_to_proxy_traps() {
    check(&[(r#"
        function trace(method, ...args) {
            let log = "";
            let array = new Proxy({0: "a", 2: "c", length: 3}, {
                has(t, k) { log += "h" + k; return k in t; },
                get(t, k) { if (k !== "length") log += "g" + k; return t[k]; },
                set(t, k, v) { if (k !== "length") log += "s" + k; t[k] = v; return true; },
                deleteProperty(t, k) { log += "d" + k; return delete t[k]; }
            });
            Array.prototype[method].call(array, ...args);
            return log;
        }
        [trace("shift"), trace("unshift", "x"), trace("splice", 0, 1, "x", "y"),
         trace("splice", 0, 2, "x"), trace("copyWithin", 1, 0), trace("slice")].join("|")
    "#, "g0h1d0h2g2s1d2|h2g2s3h1d2h0g0s1s0|h0g0h2g2s3h1d2s0s1|h0g0h1h2g2s1d2s0|h1d2h0g0s1|h0g0h1h2g2")]);
}

#[test]
fn arrays_and_shapes_sparse_dense() {
    check(&[
        ("var a = [1, 2, 3]; a.push(4, 5) + ':' + a.pop() + ':' + a.shift() + ':' + a.unshift(9, 8) + ':' + a.join('-')", "5:5:1:5:9-8-2-3-4"),
        ("[1, 2, 3, 4, 5].slice(1, -1).join() + '|' + [1, 2, 3].slice(-2).join() + '|' + [1, 2, 3].slice().length", "2,3,4|2,3|3"),
        ("var a = [1, 2, 3, 4, 5]; var r = a.splice(1, 2, 'a', 'b', 'c'); r.join() + '|' + a.join()", "2,3|1,a,b,c,4,5"),
        ("var a = [1, 2, 3, 4, 5]; a.splice(-2); a.splice(1, 0, 'x'); a.join()", "1,x,2,3"),
        ("[1, 2, 3].map(function (x) { return x * 2; }).filter(function (x) { return x > 2; }).reduce(function (s, x) { return s + x; }, 100)", "110"),
        ("[1, 2, 3].reduce((s, x) => s + x) + ':' + [[1], [2]].reduceRight((s, x) => s.concat(x)).join('')", "6:21"),
        ("[].reduce((s, x) => s + x)", "Uncaught TypeError: Reduce of empty array with no initial value"),
        ("[1, 2, 3, 2].indexOf(2) + ',' + [1, 2, 3, 2].lastIndexOf(2) + ',' + [1, 2].indexOf(9) + ',' + [NaN].indexOf(NaN) + ',' + [NaN].includes(NaN) + ',' + [1, 2].includes(2)", "1,3,-1,-1,true,true"),
        ("[3, 1, 10, 2].sort().join() + '|' + [3, 1, 10, 2].sort(function (a, b) { return a - b; }).join() + '|' + [3, 1, 2].sort((a, b) => b - a).join()", "1,10,2,3|1,2,3,10|3,2,1"),
        ("var people = [{ n: 'b', a: 1 }, { n: 'a', a: 1 }, { n: 'c', a: 0 }]; people.sort((x, y) => x.a - y.a).map(p => p.n).join('')", "cba"),
        ("[3, undefined, 1].sort().join()", "1,3,"),
        ("[1, 2, 3].reverse().join() + '|' + [1, 2].concat([3, [4]], 5).length + '|' + [1, [2, 3]].join(';')", "3,2,1|5|1;2,3"),
        ("[1, 2, 3].some(x => x > 2) + ',' + [1, 2, 3].every(x => x > 2) + ',' + [1, 2, 3].find(x => x > 1) + ',' + [1, 2, 3].findIndex(x => x > 5)", "true,false,2,-1"),
        ("var s = 0; [1, 2, 3].forEach(function (x, i, arr) { s += x * i + arr.length; }); s", "17"),
        ("new Array(3).fill(7).join() + '|' + Array.of(1, 2).length + '|' + Array.from({ length: 2, 0: 'a', 1: 'b' }).join('') + '|' + Array.isArray([]) + Array.isArray({})", "7,7,7|2|ab|truefalse"),
        // Holes are preserved, skipped by callbacks, and read as undefined.
        ("var a = [1, , 3]; a.length + ':' + (1 in a) + ':' + a[1] + ':' + a.join('-')", "3:false:undefined:1--3"),
        ("var n = 0; [1, , 3].forEach(function () { n++; }); var m = [1, , 3].map(x => x * 2); n + ':' + m.length + ':' + (1 in m) + ':' + Object.keys(m).join()", "2:3:false:0,2"),
        ("var a = [1, 2, 3]; delete a[1]; a.length + ':' + (1 in a) + ':' + Object.keys(a).join()", "3:false:0,2"),
        ("var a = []; a[5] = 'x'; a.length + ':' + a.indexOf('x') + ':' + Object.keys(a).join() + ':' + a.join('.')", "6:5:5:.....x"),
        ("var a = [1, 2]; a[100000] = 3; a.length + ':' + a[100000] + ':' + Object.keys(a).join() + ':' + a.pop() + ':' + a.length", "100001:3:0,1,100000:3:100000"),
        ("var a = [1, 2, 3, 4]; a.length = 2; a.join() + ':' + a[3] + ':' + (a.length = 0) + ':' + a.join()", "1,2:undefined:0:"),
        ("var a = [1, 2, 3]; a.extra = 'e'; var keys = []; for (var k in a) keys.push(k); keys.join() + ':' + a.length", "0,1,2,extra:3"),
        ("var a = [1, 2, 3]; a[1.5] = 'frac'; a['2'] = 'two'; a.length + ':' + a[2] + ':' + a['1.5']", "3:two:frac"),
        ("new Array(-1)", "Uncaught RangeError: Invalid array length"),
        ("var a = new Array(2, 3); a.length + ':' + new Array('3').length + ':' + new Array(3).length", "2:1:3"),
        ("[1, [2, [3]]].toString() + '|' + String([null, undefined, 1])", "1,2,3|,,1"),
        ("var a = [1, 2]; a.push(a); a.join()", "1,2,"),
        // Shapes: objects built the same way share a layout; delete and
        // large objects fall back to a dictionary and keep working.
        ("var o = { x: 1, y: 2, z: 3 }; delete o.x; o.w = 4; Object.keys(o).join() + ':' + o.x + ':' + o.y + ':' + ('x' in o)", "y,z,w:undefined:2:false"),
        ("var o = { a: 1, b: 2 }; delete o.a; o.a = 3; Object.keys(o).join() + ':' + JSON.stringify(o)", "b,a:{\"b\":2,\"a\":3}"),
        ("var o = {}; for (var i = 0; i < 300; i++) o['k' + i] = i; var n = 0; for (var k in o) n += o[k]; delete o.k7; Object.keys(o).length + ':' + n + ':' + o.k299 + ':' + o.k7", "299:44850:299:undefined"),
        ("var o = { b: 1, 2: 'two', a: 2, 1: 'one' }; Object.keys(o).join()", "1,2,b,a"),
        ("function P(x, y) { this.x = x; this.y = y; } var ps = []; for (var i = 0; i < 50; i++) ps.push(new P(i, -i)); ps.reduce((s, p) => s + p.x + p.y, 0) + ':' + Object.keys(ps[49]).join()", "0:x,y"),
        ("var a = [3, 1, 2]; Object.freeze(a); var r; try { 'use strict'; a.push(4); r = 'pushed'; } catch (e) { r = e.name; } r + ':' + a.join() + ':' + Object.isFrozen(a)", "TypeError:3,1,2:true"),
    ]);
}

#[test]
fn lone_surrogates_survive_string_conversions() {
    check(&[
        (
            r#"JSON.stringify({ '\ud800é\udfff': '\udc00a\ud800😀\n\r\b\f\t"\\\0\u001f' })"#,
            r#"{"\ud800é\udfff":"\udc00a\ud800😀\n\r\b\f\t\"\\\u0000\u001f"}"#,
        ),
        (
            r#"var lone = '\ud800😀\udc00';
               var decoded = decodeURI('%2f%3F%C3%A9' + lone + '%E2%9C%93');
               var parsed = eval("'" + lone + "'");
               JSON.stringify([decoded, parsed, new RegExp(lone + '[/]/\n').source, RegExp.escape(lone)])"#,
            r#"["%2f%3Fé\ud800😀\udc00✓","\ud800😀\udc00","\ud800😀\udc00[/]\\/\\n","\\ud800😀\\udc00"]"#,
        ),
        (
            r#"['%+1', '%1-', '%C0%80', '%E2\ud800%9C%93', '\udfff%F0%90', '%\ud8000'].every(s => {
                 try { decodeURIComponent(s) } catch (e) { return e instanceof URIError }
               })"#,
            "true",
        ),
    ]);
    runtime().with_context(None, |cx| {
        let v = cx.vm.new_string_utf16(&[0xd800, b'k' as u16]);
        assert_eq!(cx.lookup_property_key(v)?, None);
        let key = cx.to_property_key(v)?;
        assert_eq!(cx.lookup_property_key(v)?, Some(key));
        Ok(())
    }).unwrap();
}

#[test]
fn json_parse_stringify_roundtrip() {
    check(&[
        (r#"var gap = '123456789😀';
            JSON.stringify({skip: undefined, x:[0], y: undefined}, null, gap) ===
                '{\n123456789\ud83d"x": [\n123456789\ud83d123456789\ud83d0\n123456789\ud83d]\n}' &&
            JSON.stringify([1], null, '\udc00') === '[\n\udc001\n]'"#, "true"),
        (r#"var high = '\ud800', low = '\udc00', text = '{"' + high + '":"' + low + '\\n' + high + '","�":"' + high + '"}';
            var sources = [];
            var parsed = JSON.parse({ toString() { return text; } }, (key, value, context) => {
                if (key) sources.push(context.source);
                return value;
            });
            [parsed[high] === low + '\n' + high, parsed['�'] === high,
             sources[0] === '"' + low + '\\n' + high + '"', sources[1] === '"' + high + '"',
             JSON.parse(JSON.stringify(parsed))[high] === parsed[high]].join()"#, "true,true,true,true,true"),
        (r#"var low = '\udc00';
            JSON.parse('"\\uD800' + low + '"') === '\ud800\udc00' && JSON.parse('"' + low + '"') === low"#, "true"),
        (r#"var seen = [];
            var data = JSON.parse('[-0,1.0]', function (k, v, c) {
                if (k === '0') { this[1] = -0; seen.push(Object.is(v, -0), c.source); }
                if (k === '1') seen.push(!('source' in c));
                return v;
            });
            var encoded = JSON.stringify({ toJSON(k) { seen.push(k === ''); return data; } },
                (k, v) => k === '1' ? undefined : v);
            try { JSON.stringify([1n]); } catch (e) { seen.push(e instanceof TypeError); }
            seen.join() + ':' + encoded"#, "true,-0,true,true,true:[0,null]"),
        ("var src = '{\"a\":[1,2,{\"b\":null}],\"c\":\"x\\\\ny\",\"d\":true,\"e\":-150.5,\"f\":{}}'; JSON.stringify(JSON.parse(src)) === src", "true"),
        ("var o = JSON.parse('{\"n\": {\"list\": [10, 20, [30]], \"s\": \"\\\\u0041\\\\u00e9\\\\n\"}}'); o.n.list[2][0] + ':' + o.n.s.length + ':' + o.n.s.charCodeAt(0) + ':' + o.n.s.charCodeAt(1) + ':' + o.n.s.charCodeAt(2)", "30:3:65:233:10"),
        ("JSON.parse('\"\\ud83d\\ude00\"').length + ':' + JSON.parse('\"\\ud83d\\ude00\"').codePointAt(0)", "2:128512"),
        ("JSON.stringify('q\"\\\\\\n\\t\\u0001é')", "\"q\\\"\\\\\\n\\t\\u0001é\""),
        ("JSON.stringify({ a: 1, b: [1, 'two', null, true], u: undefined, f: function () {}, s: Symbol('x'), n: NaN, i: -Infinity })", "{\"a\":1,\"b\":[1,\"two\",null,true],\"n\":null,\"i\":null}"),
        ("JSON.stringify([undefined, function () {}, 1])", "[null,null,1]"),
        ("JSON.stringify(undefined) + ':' + JSON.stringify(function () {}) + ':' + JSON.stringify(null) + ':' + JSON.stringify('s') + ':' + JSON.stringify(1.5)", "undefined:undefined:null:\"s\":1.5"),
        ("JSON.stringify({ a: 1, b: { c: [1, 2], d: {} }, e: [] }, null, 2)", "{\n  \"a\": 1,\n  \"b\": {\n    \"c\": [\n      1,\n      2\n    ],\n    \"d\": {}\n  },\n  \"e\": []\n}"),
        ("JSON.stringify({ a: [1] }, null, '--')", "{\n--\"a\": [\n----1\n--]\n}"),
        ("JSON.stringify({ a: 1, b: 'x', c: { a: 2, z: 3 } }, function (k, v) { return typeof v === 'number' ? v * 10 : v; })", "{\"a\":10,\"b\":\"x\",\"c\":{\"a\":20,\"z\":30}}"),
        ("JSON.stringify({ a: 1, b: 2, c: { a: 3, b: 4 } }, ['a', 'c'])", "{\"a\":1,\"c\":{\"a\":3}}"),
        ("JSON.stringify({ secret: 1, shown: 2 }, function (k, v) { return k === 'secret' ? undefined : v; })", "{\"shown\":2}"),
        ("JSON.stringify({ d: { toJSON: function (k) { return 'json:' + k; } } })", "{\"d\":\"json:d\"}"),
        ("JSON.stringify([new Number(1), new String('s'), new Boolean(false)])", "[1,\"s\",false]"),
        ("var a = {}; var b = { a: a }; a.b = b; JSON.stringify(a)", "Uncaught TypeError: Converting circular structure to JSON"),
        ("var a = []; a.push(a); try { JSON.stringify(a); } catch (e) { e instanceof TypeError }", "true"),
        ("var shared = { v: 1 }; JSON.stringify({ x: shared, y: shared })", "{\"x\":{\"v\":1},\"y\":{\"v\":1}}"),
        ("JSON.stringify(JSON.parse('[1, 2, {\"k\": [true, false, null]}]', function (k, v) { return typeof v === 'number' ? v + 1 : v; }))", "[2,3,{\"k\":[true,false,null]}]"),
        ("JSON.stringify(JSON.parse('{\"a\":1,\"b\":2}', function (k, v) { return k === 'a' ? undefined : v; }))", "{\"b\":2}"),
        ("[JSON.parse(' [1 , 2 ] ').length, JSON.parse('0'), JSON.parse('-0.5e1'), JSON.parse('null') === null].join()", "2,0,-5,true"),
        ("JSON.parse('{\"a\":1,}')", "Uncaught SyntaxError: Expected a property name in JSON at position 7"),
        ("JSON.parse('[1 2]')", "Uncaught SyntaxError: Expected ',' or ']' in JSON at position 3"),
        ("JSON.parse(\"{'a':1}\")", "Uncaught SyntaxError: Expected a property name in JSON at position 1"),
        ("JSON.parse('01')", "Uncaught SyntaxError: Invalid number in JSON at position 2"),
        ("JSON.parse('')", "Uncaught SyntaxError: Unexpected end of input in JSON at position 0"),
        ("JSON.parse('\"a\\nb\"'.replace('\\\\n', '\\n'))", "Uncaught SyntaxError: Bad control character in string literal in JSON at position 2"),
        ("var deep = ''; for (var i = 0; i < 1000; i++) deep += '['; try { JSON.parse(deep); } catch (e) { e.name }", "SyntaxError"),
        ("Object.prototype.toString.call(JSON)", "[object JSON]"),
    ]);
}

#[derive(Default)]
struct MockHost {
    roots: Vec<ObjId>,
    /// (host object, script callback it holds)
    listeners: Vec<(u64, ObjId)>,
    finalized: Vec<u64>,
    traced: usize,
}

impl HostTraceHook for MockHost {
    fn mark_host_roots(&mut self, tracer: &mut GcTracer<'_>) {
        for r in &self.roots {
            tracer.mark_obj(*r);
        }
    }

    fn trace_host_object(&mut self, _class_id: HostClassId, data_id: u64, tracer: &mut GcTracer<'_>) {
        self.traced += 1;
        for (owner, callback) in &self.listeners {
            if *owner == data_id {
                tracer.mark_obj(*callback);
            }
        }
    }

    fn finalize_host_object(&mut self, _class_id: HostClassId, data_id: u64) {
        self.finalized.push(data_id);
    }
}

#[test]
fn host_trace_hook_cycle_safety() {
    let mut rt = runtime();
    let mut host = MockHost::default();
    let class = rt.register_host_class(HostClassDef { name: "Node".into() });
    // A host node whose listener is a closure that captures the node's own
    // wrapper: a cycle through the host that only the hook can see.
    let node = rt.create_host_object(class, 7, None);
    rt.set_global("node", JsValue::from_obj(node));
    let listener = rt
        .eval_with_host("(function (n) { n.label = 'wrapped'; return function () { return n; }; })(node)", "host.js", &mut host)
        .expect("builds the listener")
        .as_obj()
        .expect("a function");
    host.roots.push(node);
    host.listeners.push((7, listener));
    // A second node nobody roots: only script holds it, through a global.
    let orphan = rt.create_host_object(class, 8, None);
    rt.set_global("orphan", JsValue::from_obj(orphan));

    rt.eval_with_host("node = undefined; var pad = []; for (var i = 0; i < 50; i++) pad.push({ i: i });", "host.js", &mut host)
        .expect("drops the script's reference to the node");
    rt.collect_garbage(Some(&mut host));
    assert!(host.finalized.is_empty(), "nothing is finalized while the host roots the node");
    assert!(host.traced > 0, "the collector asked the host to trace the node");
    let got = rt.call_function(listener, JsValue::UNDEFINED, &[], Some(&mut host)).expect("the listener still runs");
    assert_eq!(got.as_obj(), Some(node), "the listener still holds the same wrapper");
    let label = rt.eval_with_host("orphan.label = 'o'; typeof orphan", "host.js", &mut host).expect("orphan is alive");
    assert_eq!(rt.to_rust_string(label).as_deref(), Ok("object"), "a host object held by script lives without a host root");

    let before = rt.heap_stats();
    host.roots.clear();
    rt.collect_garbage(Some(&mut host));
    assert_eq!(host.finalized, vec![7], "the unrooted node is finalized exactly once, the orphan is not");
    let after = rt.heap_stats();
    assert!(after.objects + 2 <= before.objects, "the wrapper and its listener were both collected");
    assert!(after.upvalues < before.upvalues, "the captured variable was collected");

    rt.eval_with_host("orphan = undefined;", "host.js", &mut host).expect("drops the orphan");
    rt.collect_garbage(Some(&mut host));
    assert_eq!(host.finalized, vec![7, 8], "the orphan is finalized once script lets go");
    rt.collect_garbage(Some(&mut host));
    assert_eq!(host.finalized.len(), 2, "a finalized object is never reported twice");
}

#[test]
fn infinite_loop_fuel_abort() {
    let budget = JsBudget { ops_remaining: 10_000, ..JsBudget::default() };
    let mut rt = JsRuntime::with_budget(budget);
    for src in [
        "while (true) {}",
        "for (;;) {}",
        "do {} while (1)",
        "function spin() { for (;;) {} } spin()",
        "try { while (true) {} } catch (e) { 'caught' } finally { 'finally' }",
        "function f() { try { for (;;) {} } finally { return 'escaped'; } } f()",
        "[1, 2, 3].forEach(function () { while (true) {} })",
        "var o = { toString: function () { for (;;) {} } }; '' + o",
        "function ping() { return pong(); } function pong() { try { return ping(); } catch (e) { return ping(); } } ping()",
    ] {
        assert_eq!(rt.eval(src, "spin.js"), Err(JsException::BudgetExceeded), "aborted: {src}");
        // Every entry gets a fresh slice of fuel and a clean VM.
        let v = rt.eval("var t = 0; for (var i = 0; i < 100; i++) t += i; t", "after.js").expect("usable afterwards");
        assert_eq!(v.as_int(), Some(4950), "the runtime works after aborting: {src}");
    }
    assert_eq!(rt.describe_exception(&JsException::BudgetExceeded), "BudgetExceeded");
    // The budget counts safepoints: 9000 iterations fit in 10000, 11000 do not.
    assert!(rt.eval("for (var i = 0; i < 9000; i++) {}", "fit.js").is_ok(), "a loop inside the budget completes");
    assert_eq!(rt.eval("for (var i = 0; i < 11000; i++) {}", "over.js"), Err(JsException::BudgetExceeded));

    // The heap budget stops runaway allocation the same way.
    let mut rt = JsRuntime::with_budget(JsBudget { max_heap_bytes: 4 * 1024 * 1024, ..JsBudget::default() });
    assert_eq!(
        rt.eval("var hog = []; for (;;) hog.push('x' + hog.length);", "hog.js"),
        Err(JsException::BudgetExceeded),
        "allocation past the heap budget aborts"
    );
    rt.eval("hog = null;", "hog.js").expect("usable after a heap abort");
}

#[test]
fn recursive_fib_and_quicksort() {
    let mut rt = runtime();
    let fib = "function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }";
    assert_eq!(show(&mut rt, &format!("{fib} fib(12)")), "144", "fib under a collection at every call");
    rt.set_stress_gc(false);
    assert_eq!(show(&mut rt, "fib(20) === 6765"), "true");
    rt.set_stress_gc(true);
    let sort = "
        function quicksort(a, lo, hi) {
            if (lo >= hi) return a;
            var pivot = a[(lo + hi) >> 1], i = lo, j = hi;
            while (i <= j) {
                while (a[i] < pivot) i++;
                while (a[j] > pivot) j--;
                if (i <= j) { var t = a[i]; a[i] = a[j]; a[j] = t; i++; j--; }
            }
            quicksort(a, lo, j);
            quicksort(a, i, hi);
            return a;
        }
        var data = [], seed = 12345;
        for (var k = 0; k < 200; k++) { seed = (seed * 1103515245 + 12345) % 2147483648; data.push(seed % 1000); }
        var expected = data.slice().sort(function (x, y) { return x - y; });
        var sorted = quicksort(data.slice(), 0, 199);
        var ok = sorted.length === 200;
        for (var k = 0; k < 200; k++) ok = ok && sorted[k] === expected[k] && (k === 0 || sorted[k - 1] <= sorted[k]);
        ok
    ";
    assert_eq!(show(&mut rt, sort), "true", "quicksort of 200 elements matches the built-in sort");
    rt.set_stress_gc(false);
    assert_eq!(
        show(&mut rt, "function down(n) { return down(n + 1) + 1; } down(0)"),
        "Uncaught RangeError: Maximum call stack size exceeded"
    );
    assert_eq!(
        show(&mut rt, "var depth = 0; function dive() { depth++; dive(); } var r; try { dive(); } catch (e) { r = (e instanceof RangeError) + ':' + e.message; } r + ':' + (depth > 100)"),
        "true:Maximum call stack size exceeded:true",
        "the overflow is a catchable RangeError"
    );
    assert_eq!(show(&mut rt, "fib(10)"), "55", "the runtime works after a stack overflow");
    assert_eq!(
        show(&mut rt, "function viaNative(n) { return [n].map(viaNative)[0]; } try { viaNative(0); } catch (e) { e.name }"),
        "RangeError",
        "recursion through a built-in overflows cleanly too"
    );
    assert_eq!(
        show(&mut rt, "function even(n) { return n === 0 ? true : odd(n - 1); } function odd(n) { return n === 0 ? false : even(n - 1); } even(300) + ':' + odd(7)"),
        "true:true"
    );
}

#[test]
fn control_flow_switch_labels_and_for_in() {
    check(&[
        ("function f(x) { switch (x) { case 1: return 'one'; case 2: case 3: return 'two-three'; default: return 'other'; } } f(1) + f(2) + f(3) + f(9)", "onetwo-threetwo-threeother"),
        ("var out = ''; switch (2) { case 1: out += 'a'; case 2: out += 'b'; case 3: out += 'c'; break; case 4: out += 'd'; } out", "bc"),
        ("var out = ''; switch (9) { case 1: out += 'a'; default: out += 'd'; case 2: out += 'b'; } out", "db"),
        ("switch ('1') { case 1: 'num'; break; case '1': 'str'; break; }", "str"),
        ("var n = 0; for (var i = 0; i < 4; i++) { switch (i) { case 1: continue; case 3: break; default: n += 10; } n++; } n", "23"),
        ("var out = []; outer: for (var i = 0; i < 3; i++) { for (var j = 0; j < 3; j++) { if (j === 1) continue outer; if (i === 2) break outer; out.push(i + '' + j); } } out.join()", "00,10"),
        ("var r = 'a'; blk: { r += 'b'; if (r.length === 2) break blk; r += 'never'; } r", "ab"),
        ("var n = 0; do { n++; } while (n < 5); var m = 10; do { m++; } while (false); n + ':' + m", "5:11"),
        ("var s = 0, i = 0; while (true) { i++; if (i > 10) break; if (i % 2) continue; s += i; } s", "30"),
        ("var out = ''; for (var i = 0, j = 10; i < j; i += 3, j -= 3) out += i + ':' + j + ' '; out", "0:10 3:7 "),
        ("var n = 0; for (;;) { if (++n === 4) break; } n", "4"),
        ("var o = { a: 1, b: 2, c: 3 }; var ks = ''; for (var k in o) { if (k === 'b') continue; ks += k; } ks", "ac"),
        ("var k; var o = { x: 1 }; var holder = {}; for (holder.key in o) {} for (k in o) {} holder.key + k", "xx"),
        ("var n = 0; for (var k in null) n++; for (var k in undefined) n++; n", "0"),
        ("var p = { a: 1, b: 2 }; var c = Object.create(p); c.b = 3; c.z = 4; var out = []; for (var k in c) out.push(k + '=' + c[k]); out.join()", "b=3,z=4,a=1"),
        ("var o = { a: 1 }; Object.defineProperty(o, 'hidden', { value: 2, enumerable: false }); var n = 0; for (var k in o) n++; n + JSON.stringify(o)", "1{\"a\":1}"),
        ("function g(n) { if (n < 0) return 'neg'; else if (n === 0) return 'zero'; else return 'pos'; } g(-1) + g(0) + g(1)", "negzeropos"),
        ("var a = 5; a > 3 ? a > 4 ? 'big' : 'mid' : 'small'", "big"),
        ("if (true) 'yes'; else 'no'", "yes"),
        ("var t = 0; for (var i = 0; i < 3; i++) for (var j = 0; j < 3; j++) { if (j > i) break; t += 1; } t", "6"),
    ]);
}

#[test]
fn syntax_asi_and_errors() {
    check(&[
        ("var a = 1\nvar b = 2\na + b", "3"),
        ("var f = function () { return\n42; }; f()", "undefined"),
        ("var x = 1; var y = x\n++x; y + ':' + x", "1:2"),
        ("// line comment\n/* block\ncomment */ 1 + /* inline */ 2", "3"),
        ("var s = 0; for (var i = 0; i < 3; i++) s += i\ns", "3"),
        ("var o = { a: 1, b: 2, }; var arr = [1, 2, ]; Object.keys(o).length + arr.length", "4"),
        ("var café = 1, $_ = 2, ünï = 3; café + $_ + ünï", "6"),
        ("var \\u0061bc = 5; abc + 1", "6"),
        ("'line1\\nline2'.split('\\n').length + 'tab\\there'.length + 'q\\'q'.length + \"d\\\"d\".length + '\\x41\\u0042\\u{43}'", "16ABC"),
        ("'a\\\nb'", "ab"),
        (".5 + 5. + 0.5e1 + 1E1", "20.5"),
        ("1..toString() + 1.5.toFixed(0) + 2 .toString()", "122"),
        ("var o = { if: 1, class: 2, new: 3 }; o.if + o.class + o.new", "6"),
        ("let x = 1; { let x = 2; var y = x; } x + y", "3"),
        ("var v = (function () { 'use strict'; return this; })(); v === undefined", "true"),
        ("-2 ** 2", "Uncaught SyntaxError: Unary expression on the left of exponentiation (test.js:1)"),
        ("typeof typeof 1", "string"),
        ("!function () { return false; }()", "true"),
        ("var a = [1, 2, 3]; a[a.length - 1] + a[0, 1]", "5"),
    ]);
    for (src, fragment) in [
        ("var = 1", "Unexpected token"),
        ("1 +", "Unexpected end of input"),
        ("function (", "Unexpected token"),
        ("{ var a = 1;", "Unexpected end of input"),
        ("'abc", "Invalid or unexpected token: unterminated string literal"),
        ("'line\nbreak'", "Invalid or unexpected token: unterminated string literal"),
        ("/* open", "Unterminated comment"),
        ("var a = 1;\nvar b = ;\n", "(test.js:2)"),
        ("var r = /re/gg", "Duplicate regular expression flag"),
        ("1.5n", "Invalid BigInt syntax"),
        ("break;", "Illegal break statement"),
        ("continue;", "Illegal continue statement"),
        ("return 1", "Illegal return statement"),
        ("foo: while (1) { break bar; }", "Undefined label 'bar'"),
        ("1 = 2", "Invalid left-hand side in assignment"),
        ("5++", "Invalid left-hand side expression"),
        ("try {}", "Missing catch or finally after try"),
        ("3in [1]", "Invalid or unexpected token after a number"),
        ("a ? b", "Unexpected end of input"),
        ("switch (1) { default: 1; default: 2; }", "More than one default clause"),
        ("var x = @", "Invalid or unexpected token '@'"),
    ] {
        let mut rt = runtime();
        let got = show(&mut rt, src);
        assert!(got.starts_with("Uncaught SyntaxError: ") && got.contains(fragment), "script `{src}` gave `{got}`, expected a SyntaxError with `{fragment}`");
        assert_eq!(show(&mut rt, "1 + 1"), "2", "the runtime works after the syntax error in `{src}`");
    }
    let mut rt = runtime();
    let nested = format!("{}1{}", "(".repeat(2000), ")".repeat(2000));
    assert!(show(&mut rt, &nested).contains("nested too deeply"), "deep nesting is a SyntaxError, not a stack overflow");
    let chain = format!("0{}", " + 1".repeat(20000));
    assert_eq!(show(&mut rt, &chain), "20000", "a long operator chain compiles without deep recursion");
    let err = rt.eval("syntax error here", "page.js").expect_err("a SyntaxError");
    let JsException::Thrown(v) = err else { panic!("a thrown SyntaxError") };
    rt.set_global("lastError", v);
    assert_eq!(show(&mut rt, "lastError instanceof SyntaxError && lastError.name"), "SyntaxError", "a parse failure is a catchable SyntaxError object");
}

#[test]
fn object_builtins_and_accessors() {
    check(&[
        (
            "[JSON, Math, BigInt.prototype, Object.getPrototypeOf(new Map().keys()),
              Intl.Locale.prototype, Temporal.Now, Temporal.Instant.prototype].map(obj => {
                 let d = Object.getOwnPropertyDescriptor(obj, Symbol.toStringTag);
                 return !d.writable && !d.enumerable && d.configurable && d.value;
             }).join()",
            "JSON,Math,BigInt,Map Iterator,Intl.Locale,Temporal.Now,Temporal.Instant",
        ),
        ("Object.keys({ a: 1, b: 2 }).join() + '|' + Object.values({ a: 1, b: 2 }).join() + '|' + Object.entries({ a: 1, b: 2 }).join(';')", "a,b|1,2|a,1;b,2"),
        ("var t = Object.assign({ a: 1 }, { b: 2 }, null, { a: 3 }); JSON.stringify(t)", "{\"a\":3,\"b\":2}"),
        ("var o = {}; Object.defineProperty(o, 'x', { value: 1 }); o.x = 2; delete o.x; Object.keys(o).length + ':' + o.x + ':' + JSON.stringify(Object.getOwnPropertyDescriptor(o, 'x'))", "0:1:{\"value\":1,\"writable\":false,\"enumerable\":false,\"configurable\":false}"),
        ("'use strict'; var o = {}; Object.defineProperty(o, 'x', { value: 1 }); o.x = 2;", "Uncaught TypeError: Cannot assign to read only property 'x'"),
        ("'use strict'; var o = {}; Object.defineProperty(o, 'x', { value: 1 }); delete o.x;", "Uncaught TypeError: Cannot delete property 'x'"),
        ("var o = {}; Object.defineProperty(o, 'x', { value: 1 }); Object.defineProperty(o, 'x', { value: 2 })", "Uncaught TypeError: Cannot redefine property: x"),
        ("var o = {}; Object.defineProperty(o, 'x', { value: 1, configurable: true }); Object.defineProperty(o, 'x', { value: 2 }); o.x", "2"),
        ("var o = {}; var store = 0; Object.defineProperty(o, 'v', { get: function () { return store * 2; }, set: function (n) { store = n; }, enumerable: true, configurable: true }); o.v = 21; o.v + ':' + Object.keys(o).join()", "42:v"),
        ("Object.defineProperty({}, 'x', { get: function () {}, value: 1 })", "Uncaught TypeError: Invalid property descriptor: both accessor and value or writable"),
        ("var o = { get full() { return this.a + this.b; }, set full(v) { this.a = v; }, a: 1, b: 2 }; o.full = 10; o.full", "12"),
        ("var o = { get ro() { return 1; } }; o.ro = 5; o.ro + ':' + typeof Object.getOwnPropertyDescriptor(o, 'ro').get + ':' + Object.getOwnPropertyDescriptor(o, 'ro').set", "1:function:undefined"),
        ("var base = { set v(x) { this._v = x * 2; } }; var o = Object.create(base); o.v = 4; o._v + ':' + o.hasOwnProperty('v')", "8:false"),
        ("var o = { m() { return 'method'; }, 'quoted key': 1, 42: 'num', if: 'kw' }; o.m() + o['quoted key'] + o[42] + o.if", "method1numkw"),
        ("var a = 1, b = 2; var o = { a, b }; o.a + o.b", "3"),
        ("var o = { get: 1, set: 2, static: 3 }; o.get + o.set + o.static", "6"),
        ("var o = Object.freeze({ a: 1, n: { deep: 1 } }); o.a = 2; o.b = 3; delete o.a; o.n.deep = 2; o.a + ':' + o.b + ':' + o.n.deep + ':' + Object.isFrozen(o) + Object.isSealed(o) + Object.isExtensible(o)", "1:undefined:2:truetruefalse"),
        ("var o = Object.seal({ a: 1 }); o.a = 2; o.b = 3; delete o.a; o.a + ':' + o.b + ':' + Object.isSealed(o) + Object.isFrozen(o)", "2:undefined:truefalse"),
        ("var o = Object.preventExtensions({ a: 1 }); o.b = 1; o.a = 5; o.b + ':' + o.a + ':' + Object.isFrozen({}) + Object.isFrozen(1)", "undefined:5:falsetrue"),
        ("Object.getOwnPropertyNames([1, 2]).join()", "0,1,length"),
        ("({}).toString() + Object.prototype.toString.call([]) + Object.prototype.toString.call(null) + Object.prototype.toString.call(undefined) + Object.prototype.toString.call(function () {}) + Object.prototype.toString.call(new Error('x')) + Object.prototype.toString.call(1) + Object.prototype.toString.call('s')", "[object Object][object Array][object Null][object Undefined][object Function][object Error][object Number][object String]"),
        ("var o = { a: 1 }; o.hasOwnProperty('a') + ',' + o.hasOwnProperty('toString') + ',' + Object.hasOwn(o, 'a') + ',' + o.propertyIsEnumerable('a') + ',' + [].propertyIsEnumerable('length') + ',' + 'ab'.hasOwnProperty(1)", "true,false,true,true,false,true"),
        ("Object.is(1, 1) && !Object.is(1, '1') && Object.is('a', 'a') && !Object.is({}, {})", "true"),
        ("var o = Object.create({ inherited: 1 }, { own: { value: 2, enumerable: true } }); var ks = []; for (var k in o) ks.push(k); ks.join() + ':' + Object.keys(o).join()", "own,inherited:own"),
        ("typeof Object(1) + typeof Object('s') + (Object(null) instanceof Object) + (new Object({ a: 1 }).a)", "objectobjecttrue1"),
        ("Object.keys(null)", "Uncaught TypeError: Cannot convert undefined or null to object"),
        ("Object.create(1)", "Uncaught TypeError: Object prototype may only be an Object or null"),
        ("var o = {}; o[1] = 'a'; o['1'] === o[1] && o[1.0] === 'a' && Object.keys(o)[0] === '1'", "true"),
        ("var o = {}; var k1 = { toString: function () { return 'key'; } }; o[k1] = 1; o.key + ':' + o[['key']]", "1:1"),
        ("var s = 'abc'; s.x = 1; s.x + ':' + (5).nope", "undefined:undefined"),
        ("var o = { valueOf: function () { return {}; }, toString: function () { return {}; } }; o + 1", "Uncaught TypeError: Cannot convert object to primitive value"),
    ]);
}

#[test]
fn string_builtins() {
    check(&[
        (
            "let log = '';
             let text = n => ({toString() { log += n; return n }});
             let raw = {
                 length: 3,
                 get 0() { log += 'a'; return text('x') },
                 get 1() { log += 'b'; return text('y') },
                 get 2() { log += 'c'; return text('z') }
             };
             String.raw({raw}, text('1'), text('2'), text('3')) + '|' + log",
            "x1y2z|ax1by2cz",
        ),
        ("'abc'.length + 'héllo'.length + '😀'.length", "10"),
        ("'abc'.charAt(1) + 'abc'.charCodeAt(1) + 'abc'[2] + 'abc'.at(-1) + 'abc'.charAt(9) + 'abc'[9] + isNaN('abc'.charCodeAt(9))", "b98ccundefinedtrue"),
        ("'a-b-c'.split('-').join('+') + '|' + 'abc'.split('').length + '|' + 'a,b,c'.split(',', 2).join() + '|' + 'abc'.split().length + '|' + ''.split(',').length", "a+b+c|3|a,b|1|1"),
        ("'Hello'.toUpperCase() + 'Hello'.toLowerCase()", "HELLOhello"),
        ("'  x '.trim() + '|' + '  x '.trimStart() + '|' + '  x '.trimEnd() + '|'", "x|x |  x|"),
        ("'hello world'.indexOf('o') + ',' + 'hello world'.lastIndexOf('o') + ',' + 'hello'.indexOf('z') + ',' + 'hello'.includes('ell') + ',' + 'hello'.startsWith('he') + ',' + 'hello'.endsWith('lo') + ',' + 'hello'.indexOf('l', 3) + ',' + 'hello'.startsWith('l', 2)", "4,7,-1,true,true,true,3,true"),
        ("'abcdef'.slice(1, 3) + '|' + 'abcdef'.slice(-2) + '|' + 'abcdef'.substring(4, 1) + '|' + 'abcdef'.substr(2, 3) + '|' + 'abcdef'.slice(4, 2) + '|'", "bc|ef|bcd|cde||"),
        ("'ab'.repeat(3) + '|' + '5'.padStart(3, '0') + '|' + 'x'.padEnd(4, 'ab') + '|' + 'long'.padStart(2) + '|' + ''.repeat(5).length", "ababab|005|xaba|long|0"),
        ("'a-b-a'.replace('a', 'X') + '|' + 'a-b-a'.replaceAll('a', 'X') + '|' + 'abc'.replace('b', function (m, i) { return '[' + m + i + ']'; }) + '|' + 'x'.replace('x', '$&$&$$') + '|' + 'abc'.replace('', '_')", "X-b-a|X-b-X|a[b1]c|xx$|_abc"),
        ("'a'.concat('b', 1, null)", "ab1null"),
        ("String(123) + String(true) + String(null) + String(undefined) + String([1, 2]) + String({}) + String(Symbol('d'))", "123truenullundefined1,2[object Object]Symbol(d)"),
        ("String.fromCharCode(72, 105) + 'é'.charCodeAt(0) + '😀'.codePointAt(0)", "Hi233128512"),
        ("var s = new String('abc'); typeof s + ':' + s.length + ':' + (s == 'abc') + ':' + (s === 'abc') + ':' + s.toUpperCase() + ':' + Object.prototype.toString.call(s)", "object:3:true:false:ABC:[object String]"),
        ("'a' < 'b' && 'a'.localeCompare('b') < 0 && 'b'.localeCompare('a') > 0 && 'a'.localeCompare('a') === 0", "true"),
        ("'héllo'.toUpperCase() + 'héllo'.slice(1, 3) + 'héllo'.indexOf('l') + 'a😀b'.slice(3) + 'a😀b'.length", "HÉLLOél2b4"),
        ("String.prototype.trim.call(null)", "Uncaught TypeError: String.prototype method called on null or undefined"),
        ("'x'.repeat(-1)", "Uncaught RangeError: Invalid count value"),
        ("String.prototype.shout = function () { return this.toUpperCase() + '!'; }; 'hi'.shout()", "HI!"),
        ("var s = ''; for (var i = 0; i < 5; i++) s += i; s + s.length + (s === '01234') + ('a' + 'b' === 'ab')", "012345truetrue"),
    ]);
}

#[test]
fn number_and_math_builtins() {
    check(&[
        ("(255).toString(16) + (255).toString(2) + (0.5).toString(2) + (-255).toString(36)", "ff111111110.1-73"),
        ("(1.005).toFixed(2) + ' ' + (2.5).toFixed(0) + ' ' + (1.45).toFixed(1) + ' ' + (0).toFixed(2) + ' ' + (-1.5).toFixed(0) + ' ' + (1234.5678).toFixed(1) + ' ' + (0.125).toFixed(2) + ' ' + (-0.0001).toFixed(2)", "1.00 3 1.4 0.00 -2 1234.6 0.13 -0.00"),
        ("(25).toString() + (1e21).toString() + (123.456).toPrecision(4) + (0.00001).toPrecision(1) + (1234.5).toPrecision(2)", "251e+21123.50.000011.2e+3"),
        ("(1).toFixed(101)", "Uncaught RangeError: toFixed() digits argument must be between 0 and 100"),
        ("(1).toString(1)", "Uncaught RangeError: toString() radix must be between 2 and 36"),
        ("Math.max(1, 5, 3) + Math.min(1, 5, 3) + Math.abs(-2) + Math.floor(-1.5) + Math.ceil(1.2) + Math.round(2.5) + Math.round(-2.5) + Math.trunc(-1.7) + Math.sign(-3) + Math.sqrt(16) + Math.pow(2, 3) + Math.hypot(3, 4)", "24"),
        ("Math.max() + ',' + Math.min() + ',' + Math.max(1, NaN) + ',' + Math.round(0.4) + ',' + Object.is(Math.round(-0.4), -0) + ',' + Math.round(1e20) + ',' + Object.is(Math.max(-0, 0), 0)", "-Infinity,Infinity,NaN,0,true,100000000000000000000,true"),
        ("var r = Math.random(); r >= 0 && r < 1 && Math.random() !== r", "true"),
        ("Math.PI > 3.14 && Math.PI < 3.15 && Math.E > 2.71 && Math.cos(0) === 1 && Math.atan2(1, 1) * 4 === Math.PI && Math.imul(65536, 65536) === 0 && Math.clz32(1) === 31 && Math.cbrt(27) === 3 && Math.log2(8) === 3 && Math.fround(5.5) === 5.5", "true"),
        ("var x = parseInt('42px') + parseInt('ff', 16) + parseInt('0x1f') + parseInt('  -7') + parseFloat('3.14abc') + parseFloat('.5') + parseFloat('1e2x'); Math.abs(x - 424.64) < 1e-9", "true"),
        ("parseInt('101', 2) + ':' + parseInt('z', 36) + ':' + parseInt('1e3') + ':' + parseFloat('-Infinity') + ':' + parseFloat('1.2.3') + ':' + parseInt(null) + ':' + parseInt('12', 1)", "5:35:1:-Infinity:1.2:NaN:NaN"),
        ("isNaN(parseInt('x')) && isNaN(parseFloat('abc')) && isNaN('abc') && !isNaN('12') && isFinite('12') && !isFinite(Infinity) && Number.isNaN(NaN) && !Number.isNaN('abc') && Number.isInteger(5) && !Number.isInteger(5.5) && Number.isSafeInteger(2 ** 53 - 1) && !Number.isSafeInteger(2 ** 53) && !Number.isFinite('1')", "true"),
        ("Number('12') + Number('') + Number(' 3 ') + Number(true) + Number(null) + Number([5]) + Number('0b11') + Number('1e1')", "34"),
        ("isNaN(Number(undefined)) && isNaN(Number('1x')) && isNaN(Number({})) && isNaN(Number('inf')) && isNaN(Number('nan')) && Number('Infinity') === Infinity && Number() === 0", "true"),
        ("Number.MAX_SAFE_INTEGER + ':' + Number.EPSILON + ':' + Number.MAX_VALUE + ':' + Number.MIN_VALUE", "9007199254740991:2.220446049250313e-16:1.7976931348623157e+308:5e-324"),
        ("var n = new Number(5); typeof n + (n + 1) + (n instanceof Number) + Object.prototype.toString.call(n) + n.toFixed(1)", "object6true[object Number]5.0"),
        ("(new Boolean(false) ? 'truthy' : 'falsy') + ',' + Boolean('') + ',' + Boolean('a') + ',' + true.toString() + ',' + (false).valueOf() + ',' + typeof new Boolean(true)", "truthy,false,true,true,false,object"),
        ("123456789 * 987654321 + ':' + 9007199254740993 + ':' + 1 / 3 + ':' + 100 / 3 + ':' + 1e300 * 1e10 + ':' + -1e-7 + ':' + 2 ** -1074 + ':' + 123e-20 + ':' + 0.1 * 3", "121932631112635260:9007199254740992:0.3333333333333333:33.333333333333336:Infinity:-1e-7:5e-324:1.23e-18:0.30000000000000004"),
        ("5 / 2 + ':' + (5 / 2 | 0) + ':' + 7 % -3 + ':' + -7 % 3 + ':' + 5.5 % 2 + ':' + 2 ** 0.5 * 2 ** 0.5 + ':' + 10 % 0 + ':' + 1 / 0", "2.5:2:1:-1:1.5:2.0000000000000004:NaN:Infinity"),
        ("var big = 1; for (var i = 0; i < 40; i++) big *= 2; big + ':' + (big | 0) + ':' + (big + 5 >>> 0) + ':' + ~~3.7 + ':' + (4294967296 + 5 | 0)", "1099511627776:0:5:3:5"),
    ]);
}

#[test]
fn tail_calls_and_reentrant_argument_windows() {
    check(&[
        (
            "var captured;
             function receiver(x) {
               return [this.tag, x, arguments.length, arguments[9], captured()].join('|');
             }
             var bound = receiver.bind({ tag: 'bound' }, 'first');
             function tail(a) {
               'use strict';
               captured = () => a + arguments[1];
               return bound(1, 2, 3, 4, 5, 6, 7, 8, 9);
             }
             tail(30, 12)",
            "bound|first|10|9|42",
        ),
        (
            "var f = new Proxy(function() {}, {
               apply(target, receiver, args) {
                 var max = Math.max(...args);
                 return [args.length, args[0], args[args.length - 1], max].join(',');
               }
             });
             f(1, 8, 3, 4, 5, 6, 7, 2) + '|' + f(4, 9, 8, 7, 6, 5, 4, 3, 2)",
            "8,1,2,8|9,4,2,9",
        ),
        (
            "class Base { constructor(x) { this.x = x; this.target = new.target } }
             class Derived extends Base {}
             var bad = new Proxy(Base, { get(t, k) { if (k === 'prototype') throw 7; return t[k] } });
             var result;
             try { Reflect.construct(Base, [1], bad) } catch (e) { result = e }
             var d = new Derived(3);
             [result, d.x, d.target === Derived, d instanceof Base].join(',')",
            "7,3,true,true",
        ),
        (
            "const outer = 1;
             function direct(x, spread) {
               'use strict';
               let local = x + outer;
               let saved = eval(...['local += 2']);
               let sum = saved + eval('local');
               return spread && eval(...['sum + 1']) || eval('sum - 1');
             }
             function tail(x) { 'use strict'; return eval(...['x * 3']); }
             [direct(2, false), direct(2, true), tail(3)].join(',')",
            "9,11,9",
        ),
        (
            "class Base { constructor(a, b) { this.sum = a + b; } }
             class Child extends Base {
               #n;
               constructor(...args) { super(...args); this.#n = args.length; }
               result(other) { return #n in other && other.#n + this.sum; }
             }
             const c = new Child(...[2, 5]);
             const f = function() { return c.result.apply(c, arguments); };
             [f(c), c.result?.(...[{}])].join(',')",
            "9,false",
        ),
    ]);
}

#[test]
fn function_builtins_this_and_arguments() {
    check(&[
        ("function f(a, b) { return this.x + a + b; } f.call({ x: 1 }, 2, 3) + ':' + f.apply({ x: 10 }, [20, 30]) + ':' + f.bind({ x: 100 }, 200)(300)", "6:60:600"),
        ("function f(a, b, c) {} f.length + ':' + f.name + ':' + f.bind(null, 1).length + ':' + f.bind().name + ':' + (function () {}).name + ':' + (() => 1).length", "3:f:2:bound f::0"),
        ("function P(x) { this.x = x; } var B = P.bind(null, 5); var b = new B(); b.x + ':' + (b instanceof P) + ':' + (b instanceof B)", "5:true:true"),
        ("function f() { return arguments.length + ':' + arguments[1] + ':' + typeof arguments + ':' + Array.prototype.slice.call(arguments, 1).join('-'); } f(1, 2, 3)", "3:2:object:2-3"),
        ("function f(a) { return a === undefined ? 'missing' : a; } f() + f(1, 2, 3)", "missing1"),
        ("function f() { return this; } function g() { 'use strict'; return this; } (f() === globalThis) + ':' + (g() === undefined) + ':' + (f.call(5) instanceof Number && f.call(5).valueOf() === 5 && g.call(5) === 5)", "true:true:true"),
        ("var o = { f: function () { return this === o; } }; o.f() + ':' + (0, o.f)() + ':' + o['f']()", "true:false:true"),
        ("var o = { n: 1, get: function () { return this.n; } }; var g = o.get; var bound = o.get.bind({ n: 2 }); o.get() + ':' + bound() + ':' + g.call({ n: 3 }) + ':' + bound.call({ n: 4 })", "1:2:3:2"),
        ("typeof Function.prototype.call + ':' + (function () {} instanceof Function) + ':' + (Math.max instanceof Function) + ':' + Math.max.name + ':' + Math.max.length", "function:true:true:max:2"),
        ("(function () {}).toString().indexOf('function') === 0", "true"),
        ("var f = function () {}; f.prop = 1; f.prop + typeof f.prototype + (f.prototype.constructor === f) + ((() => 1).prototype === undefined)", "1objecttruetrue"),
        ("Math.max.apply(null, [1, 9, 3]) + Math.min.call(null, 4, 2)", "11"),
        ("Function('return 1')()", "1"),
        ("(function () { return typeof arguments; })() + (function (arguments) { return arguments; })(5)", "object5"),
        ("(function (a) { return a * 2; })(21) + (function () { return 1; }())", "43"),
        ("function outer() { var self = this; return [1, 2].map(function (x) { return this === undefined ? x : x * 10; }).join() + [1].map(function () { return this.tag; }, { tag: 'T' }); } outer.call({})", "10,20T"),
        ("function make() { return function inner() { return inner.name + typeof inner; }; } make()() + typeof inner", "innerfunctionundefined"),
        ("var named = function original() {}; var anon = function () {}; var arrow = () => {}; var o = { method() {}, prop: function () {} }; [named.name, anon.name, arrow.name, o.method.name, o.prop.name].join()", "original,anon,arrow,method,prop"),
        ("function f(a, a2) { arguments[0] = 'changed'; arguments[1] = 'x'; return a + arguments.length + a2; } function g(a) { 'use strict'; arguments[0] = 'changed'; return a; } f('orig') + ',' + g('orig')", "changed1undefined,orig"),
        ("function sum() { var t = 0; for (var i = 0; i < arguments.length; i++) t += arguments[i]; return t; } sum(1, 2, 3, 4) + sum()", "10"),
    ]);
}

#[test]
fn symbols_errors_and_globals() {
    check(&[
        ("var s = Symbol('desc'); var o = {}; o[s] = 1; o.k = 2; typeof s + ':' + s.toString() + ':' + s.description + ':' + o[s] + ':' + Object.keys(o).join() + ':' + JSON.stringify(o)", "symbol:Symbol(desc):desc:1:k:{\"k\":2}"),
        ("Symbol('a') !== Symbol('a') && Symbol.for('k') === Symbol.for('k') && Symbol.keyFor(Symbol.for('k')) === 'k' && Symbol.keyFor(Symbol('x')) === undefined && Symbol().description === undefined", "true"),
        ("typeof Symbol.iterator + (Symbol.iterator === Symbol.iterator) + Symbol.iterator.toString()", "symboltrueSymbol(Symbol.iterator)"),
        ("var o = {}; o[Symbol.toPrimitive] = function (hint) { return hint === 'number' ? 42 : 'str:' + hint; }; +o + ':' + (o + '') + ':' + String(o)", "42:str:default:str:string"),
        ("var o = {}; o[Symbol.toStringTag] = 'Custom'; String(o)", "[object Custom]"),
        ("function Even() {} Object.defineProperty(Even, Symbol.hasInstance, { value: function (n) { return n % 2 === 0; } }); (2 instanceof Even) + ':' + (3 instanceof Even)", "true:false"),
        ("new Symbol()", "Uncaught TypeError: Symbol is not a constructor"),
        ("var s = Symbol(); var n = 0; var o = {}; o[s] = 1; for (var k in o) n++; n + ':' + (s in o) + ':' + o.hasOwnProperty(s) + ':' + (Object(s) instanceof Symbol)", "0:true:true:true"),
        ("var e = new TypeError('bad'); e.name + ':' + e.message + ':' + (e instanceof TypeError) + ':' + (e instanceof Error) + ':' + String(e) + ':' + Object.prototype.toString.call(e)", "TypeError:bad:true:true:TypeError: bad:[object Error]"),
        ("[new Error('a'), new RangeError('b'), new ReferenceError('c'), new SyntaxError('d'), new EvalError('e'), new URIError('f')].map(function (e) { return e.name; }).join()", "Error,RangeError,ReferenceError,SyntaxError,EvalError,URIError"),
        ("Error('no new').message + (Error('x') instanceof Error) + new Error().message.length + ('message' in new Error()) + new Error().hasOwnProperty('message')", "no newtrue0truefalse"),
        ("Object.getPrototypeOf(TypeError) === Error && TypeError.prototype.name === 'TypeError' && TypeError.prototype.constructor === TypeError && Error.prototype.toString.call({ name: 'N', message: 'M' }) === 'N: M'", "true"),
        ("var e = new Error('m'); e.name = 'Custom'; e.message = 'changed'; String(e)", "Custom: changed"),
        ("function thrower() { throw new Error('where'); }\ntry {\n  thrower();\n} catch (e) { e.stack.split('\\n').length >= 3 && e.stack.indexOf('at thrower (test.js:1)') > 0 && e.stack.indexOf('at <anonymous> (test.js:3)') > 0 }", "true"),
        ("decodeURIComponent('%')", "Uncaught URIError: URI malformed"),
        ("1 in 2", "Uncaught TypeError: Cannot use 'in' operator to search for a key in a non-object"),
        ("1 instanceof 2", "Uncaught TypeError: Right-hand side of 'instanceof' is not callable"),
        ("encodeURIComponent('a b&c/d?é') + '|' + encodeURI('http://x.y/a b?q=1&r=é#h') + '|' + decodeURIComponent('a%20b%26%C3%A9') + '|' + decodeURI('%41%2F%20')", "a%20b%26c%2Fd%3F%C3%A9|http://x.y/a%20b?q=1&r=%C3%A9#h|a b&é|A%2F "),
        ("globalThis.fromGlobal = 5; fromGlobal + typeof globalThis + (globalThis === this) + (globalThis.globalThis === globalThis)", "5objecttruetrue"),
        ("var declared = 1; function declaredFn() {} globalThis.declared + ':' + typeof globalThis.declaredFn + ':' + ('declared' in globalThis)", "1:function:true"),
        ("NaN = 1; Infinity = 2; undefined = 3; isNaN(NaN) + ':' + Infinity + ':' + undefined", "true:Infinity:undefined"),
    ]);
}

fn native_add(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    let mut total = 0.0;
    for &a in args {
        total += cx.to_number(a)?;
    }
    Ok(JsValue::number(total))
}

/// Calls its argument twice and joins the results as strings: a native that
/// holds script values across calls back into script.
fn native_twice(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    let f = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let a = cx.call(f, JsValue::UNDEFINED, &[])?;
    cx.root(a);
    let b = cx.call(f, JsValue::UNDEFINED, &[])?;
    cx.root(b);
    let text = format!("{}{}", cx.to_string(a)?, cx.to_string(b)?);
    Ok(cx.vm.new_string(&text))
}

fn native_fail(cx: &mut JsContext<'_>, _this: JsValue, _args: &[JsValue]) -> Result<JsValue, JsException> {
    Err(cx.vm.type_error("from native"))
}

#[test]
fn host_api_natives_and_console() {
    let mut rt = runtime();
    for (name, length, f) in [("nativeAdd", 2, native_add as makepad_js::NativeCallback), ("twice", 1, native_twice), ("fail", 0, native_fail)] {
        let func = rt.register_native_fn(name, length, f);
        rt.set_global(name, JsValue::from_obj(func));
    }
    assert_eq!(show(&mut rt, "nativeAdd(2, 3) + nativeAdd.length + nativeAdd.name + typeof nativeAdd"), "7nativeAddfunction", "5 + 2, then the name and the type");
    assert_eq!(
        show(&mut rt, "var n = 0; twice(function () { n++; var made = { toString: function () { return 'r' + n; } }; return made; })"),
        "r2r2",
        "values a native roots survive the collections its callbacks trigger"
    );
    assert_eq!(show(&mut rt, "try { fail(); } catch (e) { (e instanceof TypeError) + ':' + e.message }"), "true:from native");
    assert_eq!(show(&mut rt, "fail()"), "Uncaught TypeError: from native");
    assert_eq!(show(&mut rt, "twice(function () { throw new RangeError('inner'); })"), "Uncaught RangeError: inner", "a script error crosses a native frame");
    assert_eq!(show(&mut rt, "[1, 2, 3].map(nativeAdd).join()"), "NaN,NaN,NaN", "a native is an ordinary callback");
    assert_eq!(show(&mut rt, "nativeAdd.call(null, 1, 2) + nativeAdd.apply(null, [3, 4]) + nativeAdd.bind(null, 5)(6)"), "21");

    // Calling script from the host, and reading results back.
    rt.eval("function greet(name) { 'use strict'; return this.greeting + ', ' + name + '!'; } var config = { greeting: 'Hello' };", "host.js")
        .expect("defines greet");
    let greet = rt.get_global("greet").as_obj().expect("greet is a function");
    let config = rt.get_global("config");
    let world = rt.new_string("world");
    let greeting = rt.call_function(greet, config, &[world], None).expect("greet runs");
    assert_eq!(rt.to_rust_string(greeting).as_deref(), Ok("Hello, world!"));
    assert!(rt.get_global("missing").is_undefined(), "an absent global reads as undefined");
    let thrown = rt.call_function(greet, JsValue::NULL, &[], None).expect_err("`this` is null");
    check_type_error(&mut rt, thrown, "Cannot read properties of null (reading 'greeting')", "host.js:1");
    let symbol = rt.eval("Symbol('s')", "host.js").expect("a symbol");
    assert_eq!(rt.to_rust_string(symbol).as_deref(), Ok("Symbol(s)"));
    let made = rt
        .with_context(None, |cx| {
            let obj = cx.vm.new_object();
            cx.root(JsValue::from_obj(obj));
            let key = cx.vm.atoms.intern("answer");
            cx.set_or_throw(JsValue::from_obj(obj), key, JsValue::from_i32(42))?;
            cx.get_named(JsValue::from_obj(obj), "answer")
        })
        .expect("builds an object from Rust");
    assert_eq!(made.as_int(), Some(42));

    // `console` lines are kept until taken, or go to the embedder's hook.
    rt.eval("console.log('a', 1, { x: [1, 'two'] }, null, undefined); console.error(new Error('bad').message); console.warn(-0, [1, [2]], function named() {}, Symbol('s'), { get g() { return 1; } });", "console.js")
        .expect("logs");
    assert_eq!(
        rt.take_console_output(),
        vec!["a 1 { x: [1, 'two'] } null undefined", "bad", "-0 [1, [2]] [Function: named] Symbol(s) { g: [Getter/Setter] }"]
    );
    assert!(rt.take_console_output().is_empty(), "taking the output clears it");
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = seen.clone();
    rt.set_console_hook(Some(Box::new(move |level, line| sink.borrow_mut().push(format!("{level}|{line}")))));
    rt.eval("console.info('i'); console.debug('d'); console.warn('w', 2);", "console.js").expect("logs to the hook");
    assert_eq!(*seen.borrow(), vec!["info|i", "debug|d", "warn|w 2"]);
    assert!(rt.take_console_output().is_empty(), "with a hook nothing is buffered");

    // The call depth budget is the embedder's to set.
    let mut rt = JsRuntime::with_budget(JsBudget { max_call_depth: 20, ..JsBudget::default() });
    assert_eq!(rt.budget().max_call_depth, 20);
    assert_eq!(show(&mut rt, "var d = 0; function r() { d++; r(); } try { r(); } catch (e) {} d"), "19", "the script frame plus 19 calls fit in 20");
    rt.set_budget(JsBudget { max_call_depth: 40, ..JsBudget::default() });
    assert_eq!(show(&mut rt, "d = 0; try { r(); } catch (e) {} d"), "39");
}

#[test]
fn hostile_scripts_stay_within_the_budget() {
    // Runaway recursion, through script frames and through built-ins, is a
    // RangeError the script can catch; a prototype cycle is refused.
    check(&[
        ("function r() { r(); } try { r(); } catch (e) { (e instanceof RangeError) + ': ' + e.message }", "true: Maximum call stack size exceeded"),
        ("function f() { return [1].map(f); } try { f(); } catch (e) { e.name }", "RangeError"),
        ("var o = { get x() { return this.x; } }; try { o.x; } catch (e) { e.name }", "RangeError"),
        ("var o = { toString: function () { return o + ''; } }; try { o + ''; } catch (e) { e.name }", "RangeError"),
        ("var o = { toJSON: function () { return JSON.stringify(o); } }; try { JSON.stringify(o); } catch (e) { e.name }", "RangeError"),
        ("var a = {}, b = Object.create(a); try { Object.setPrototypeOf(a, b); } catch (e) { e.name + ': ' + e.message }", "TypeError: Cyclic __proto__ value"),
        ("var a = {}, b = Object.create(a); try { a.__proto__ = b; } catch (e) { e.name }", "TypeError"),
        ("var a = []; a[0] = a; a.push([a]); '[' + a.join() + '][' + String([a, a]) + ']'", "[,][,,,]"),
        ("var deep = []; for (var i = 0; i < 2000; i++) deep = [deep]; JSON.stringify(deep).length", "4002"),
        ("var text = ''; for (var i = 0; i < 2000; i++) text += '['; try { JSON.parse(text); } catch (e) { e.name }", "SyntaxError"),
        ("try { new Array(-1); } catch (e) { e.name + ': ' + e.message }", "RangeError: Invalid array length"),
        ("var a = [1, 2, 3]; var r = []; [1.5, -1, 4294967296, 'x', NaN].forEach(function (n) { try { a.length = n; } catch (e) { r.push(e.name); } }); try { Object.defineProperty(a, 'length', { value: -1 }); } catch (e) { r.push(e.name); } a.length = '2'; r.join() + ':' + a.join()", "RangeError,RangeError,RangeError,RangeError,RangeError,RangeError:1,2"),
        ("var a = new Array(4294967295); a[4294967294] = 'last'; a.length + ':' + a[4294967294] + ':' + Object.keys(a).length", "4294967295:last:1"),
        ("try { 'abc'.repeat(Infinity); } catch (e) { e.name }", "RangeError"),
        ("try { 'abcdefgh'.repeat(1 << 28); } catch (e) { e.name + ': ' + e.message }", "RangeError: Invalid string length"),
    ]);
    // Work a built-in does for the script counts against the same fuel and
    // heap budget as the script's own loops, in straight-line code too.
    let small = || JsBudget { ops_remaining: 200_000, max_heap_bytes: 4 << 20, ..JsBudget::default() };
    for src in [
        "new Array(4294967295).indexOf(1)",
        "new Array(4294967295).join()",
        "new Array(4294967295).forEach(function () {})",
        "new Array(4294967295).reverse()",
        "new Array(4294967295).sort()",
        "new Array(4294967295).fill(0)",
        "new Array(4294967295).concat([1])",
        "Array.prototype.map.call({ length: 4294967295 }, function (x) { return x; })",
        "Array.from({ length: 4294967295 })",
        "Math.max.apply(null, { length: 1e15 })",
        "JSON.stringify(new Array(4294967295))",
        "JSON.stringify({ length: 1e15 }, function (k, v) { return v; }) + JSON.parse('[[1], [2]]', function (k, v) { if (k === '0' && Array.isArray(this[1])) this[1].length = 4294967295; return v; })",
        "var s = 'x'; while (true) s += s;",
        "var s = 'xxxxxxxx'; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s; s += s;",
        "'x'.repeat(1 << 16).replaceAll('x', 'y'.repeat(1 << 16))",
        "new Array(1 << 16).join('x'.repeat(1 << 16))",
        "var keep = []; while (true) keep.push({ a: keep.length });",
        // One block too long for the heap is an error to catch, not the end.
        "'x'.repeat(1 << 24)",
        "'x'.padEnd(1 << 24)",
        "var a = [1, 2, 3, 4, 5, 6, 7, 8]; a = a.concat(a, a, a, a, a, a, a); a = a.concat(a, a, a, a, a, a, a); a = a.concat(a, a, a, a, a, a, a); a = a.concat(a, a, a, a, a, a, a); a = a.concat(a, a, a, a, a, a, a); a = a.concat(a, a, a, a, a, a, a); a = a.concat(a, a, a, a, a, a, a); a = a.concat(a, a, a, a, a, a, a);",
    ] {
        let mut rt = JsRuntime::with_budget(small());
        let error = rt.eval(src, "hostile.js").expect_err(src);
        let caught = if src.starts_with("'x'.") && src.ends_with("(1 << 24)") { Some("RangeError: Invalid string length") }
            else if src.contains("a.concat(a") { Some("RangeError: Invalid array length") } else { None };
        match caught {
            Some(text) => assert_eq!(rt.describe_exception(&error), text, "`{src}`"),
            None => assert_eq!(error, JsException::BudgetExceeded, "`{src}` ends with BudgetExceeded"),
        }
        assert_eq!(show(&mut rt, "[1, 2, 3].map(function (x) { return x * 2; }).join('') + 'x'.repeat(3)"), "246xxx", "the runtime works after `{src}` was stopped");
        rt.eval("var s, a, keep; s = a = keep = undefined;", "hostile.js").expect("drops what the script's globals still hold");
        rt.collect_garbage(None);
        assert!(rt.heap_stats().allocated_bytes < 1 << 20, "what `{src}` allocated was reclaimed");
    }
}
