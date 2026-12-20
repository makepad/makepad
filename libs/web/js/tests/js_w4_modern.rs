//! Wave 4: the wave 3 review's fix-forwards, the RegExp and typed-array
//! leftovers, iterator helpers and the binary-to-text encodings.

#![forbid(unsafe_code)]
use makepad_js::{JsBudget, JsException, JsRuntime};

fn runtime() -> JsRuntime {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    rt
}

/// The completion value of `source` as a string, or `Uncaught <error>`.
fn run(rt: &mut JsRuntime, source: &str) -> String {
    match rt.eval(source, "w4.js") {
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
fn w4_bigint_shift_extremes_and_long_literals() {
    check(&[
        // A count past 64 bits keeps its sign: it never wraps to a small shift.
        ("8n << -(2n ** 64n) === 0n", "true"),
        ("-8n << -(2n ** 64n) === -1n", "true"),
        ("8n >> 2n ** 64n === 0n", "true"),
        ("-8n >> 2n ** 64n === -1n", "true"),
        ("try { 8n >> -(2n ** 64n); } catch (e) { e.name }", "RangeError"),
        ("try { 8n << 2n ** 64n; } catch (e) { e.name }", "RangeError"),
        ("0n << 2n ** 64n === 0n && 0n >> -(2n ** 64n) === 0n", "true"),
        ("[8n << -(2n ** 64n - 1n), 8n >> (2n ** 64n - 1n), 1n << 64n >> 64n, -1n >> 1n].join()", "0,0,1,-1"),
        // FF-5: a BigInt element takes a BigInt through defineProperty.
        ("var a = new BigInt64Array(1); Object.defineProperty(a, 0, { value: 7n }); a[0]", "7"),
        ("var a = new BigInt64Array(1); try { Object.defineProperty(a, 0, { value: 7 }); } catch (e) { e.name }", "TypeError"),
    ]);
    // A power-of-two radix packs its digits in one pass, at compile time.
    let mut rt = JsRuntime::new();
    let hex = format!("0x{}n === (1n << 1600000n) - 1n", "f".repeat(400_000));
    assert_eq!(run(&mut rt, &hex), "true", "a 400,000-digit hex literal");
    let key = "7".repeat(1100);
    assert_eq!(
        run(&mut rt, &format!("var o = {{ {key}n: 1, 0x{}n: 2 }}; Object.keys(o).join() === '{key},' + (16n ** 1100n - 1n)", "f".repeat(1100))),
        "true",
        "long BigInt literal keys are computed at run time"
    );
    // A long decimal literal converts at run time, where the fuel counts it.
    let digits = "123456789".repeat(200_000 / 9 + 1);
    let digits = &digits[..200_000];
    let residue = |modulus: u64| digits.bytes().fold(0u64, |acc, d| (acc * 10 + (d - b'0') as u64) % modulus);
    let source = format!("var big = {digits}n; [big % 1000000007n, big % 998244353n, typeof big].join()");
    let mut small = JsRuntime::with_budget(JsBudget { ops_remaining: 100_000, ..JsBudget::default() });
    assert_eq!(small.eval(&source, "w4.js"), Err(JsException::BudgetExceeded), "the conversion is charged");
    assert_eq!(run(&mut small, "1n + 1n"), "2", "the runtime survives the overrun");
    let expected = format!("{},{},bigint", residue(1_000_000_007), residue(998_244_353));
    assert_eq!(run(&mut JsRuntime::new(), &source), expected, "a 200,000-digit decimal literal");
    // The threshold routes work and changes no result.
    for len in [1023usize, 1024, 1025, 1026] {
        let digits = "9".repeat(len);
        assert_eq!(run(&mut rt, &format!("{digits}n === 10n ** {len}n - 1n && -{digits}n < 0n")), "true", "{len} digits");
    }
}

#[test]
fn w4_function_source_class_and_module_spans() {
    check(&[
        ("class A { m() { return 1; } }; A.toString()", "class A { m() { return 1; } }"),
        ("class A { constructor(x) { this.x = x; } static s() {} }; A.toString()", "class A { constructor(x) { this.x = x; } static s() {} }"),
        ("class A { m(a, b) { return a + b; } get g() { return 1; } static async *s() {} };
          [A.prototype.m.toString(), Object.getOwnPropertyDescriptor(A.prototype, 'g').get.toString(), A.s.toString()].join('|')",
         "m(a, b) { return a + b; }|get g() { return 1; }|async *s() {}"),
        ("var O = class Outer { inner() { return class Inner extends Outer { /* é */ }; } };
          [O.toString(), new O().inner().toString()].join('|')",
         "class Outer { inner() { return class Inner extends Outer { /* é */ }; } }|class Inner extends Outer { /* é */ }"),
        ("(class extends Object {}).toString()", "class extends Object {}"),
        ("var f = new Function('a', 'b', 'return class K { v() { return a + b; } }'); [f.toString().length, f(1, 2).toString()].join('|')",
         "69|class K { v() { return a + b; } }"),
        ("eval('(class E { static x = 1; })').toString()", "class E { static x = 1; }"),
        ("new Function('return 1').toString()", "function anonymous(\n) {\nreturn 1\n}"),
    ]);
    // A module's functions and classes are spans of the module text.
    let mut rt = runtime();
    let source = "export class M { m() { return 'ü'; } }\nexport function f(a) { return a; }\nexport default [M.toString(), M.prototype.m.toString(), f.toString()].join('|');";
    let (module, _) = rt.compile_module(source, "w4.mjs").expect("module compiles");
    rt.link_module(module, None).expect("links");
    rt.evaluate_module(module, None).expect("evaluates");
    rt.run_microtasks(None).expect("jobs");
    let ns = rt.module_namespace(module).expect("namespace");
    rt.set_global("ns", makepad_js::JsValue::from_obj(ns));
    assert_eq!(run(&mut rt, "ns.default"), "class M { m() { return 'ü'; } }|m() { return 'ü'; }|function f(a) { return a; }");
    // Function text is held once per parse: a class no longer copies its own.
    let mut rt = JsRuntime::new();
    rt.collect_garbage(None);
    let before = rt.heap_stats().allocated_bytes;
    let n = 200_000;
    let body = format!("/*{}*/", "x".repeat(n - 4));
    let source = format!("function f1() {{}} class C {{ m() {{ {body} }} }} function f2() {{}} function f3() {{}} var keep = [f1, f2, f3, C]; keep.length");
    assert_eq!(run(&mut rt, &source), "4");
    rt.collect_garbage(None);
    let grown = rt.heap_stats().allocated_bytes - before;
    assert!(grown >= n && grown < 2 * n, "three functions and a class hold one copy of {n} bytes: grew {grown}");
    assert_eq!(run(&mut rt, "C.toString().length + f3.toString().length"), (n + 20 + 16).to_string());
}

#[test]
fn w4_regexp_duplicate_named_groups() {
    check(&[
        ("var m = /(?<y>\\d{4})-\\d\\d|\\d\\d-(?<y>\\d{4})/.exec('12-2026'); [m.groups.y, Object.keys(m.groups).join(), m[1], m[2]].join()", "2026,y,,2026"),
        ("/(?<y>\\d{4})-\\d\\d|\\d\\d-(?<y>\\d{4})/.exec('2026-12').groups.y", "2026"),
        ("var re = /(?:(?<n>a)|(?<n>b))\\k<n>/; [re.test('bb'), re.test('aa'), re.test('ab'), re.test('ba')].join()", "true,true,false,false"),
        ("/(?:(?<n>a)|(?<n>b))+\\k<n>/.exec('abb')[0]", "abb"),
        ("String(/(?:(?<n>a)|(?<n>b))+\\k<n>/.exec('aba'))", "null"),
        ("/(?<=\\k<n>(?:(?<n>a)|(?<n>b)))c/.exec('bbc').index", "2"),
        ("try { new RegExp('(?<n>a)(?<n>b)'); } catch (e) { e.name + ': ' + e.message }", "SyntaxError: Duplicate capture group name"),
        ("try { new RegExp('(?<n>a)|(?:x(?<n>b))(?<n>c)'); } catch (e) { e.name }", "SyntaxError"),
        ("try { new RegExp('(?<n>a(?<n>b))|c'); } catch (e) { e.name }", "SyntaxError"),
        ("try { new RegExp('(?:(?<n>a)|b)(?<n>c)'); } catch (e) { e.name }", "SyntaxError"),
        ("new RegExp('(?:(?<n>a)|(?<n>b)|(?:(?<n>c)|(?<n>d)))').exec('d').groups.n", "d"),
        ("'2026-12'.replace(/(?<y>\\d{4})-(?<m>\\d\\d)|(?<m>\\d\\d)\\/(?<y>\\d{4})/, '$<m>.$<y>')", "12.2026"),
        ("'12/2026'.replace(/(?<y>\\d{4})-(?<m>\\d\\d)|(?<m>\\d\\d)\\/(?<y>\\d{4})/, '$<m>.$<y>')", "12.2026"),
        ("var m = /(?<y>\\d{4})-\\d\\d|\\d\\d-(?<y>\\d{4})/d.exec('ab 12-2026'); [m.indices.groups.y.join(), m.indices[1], m.indices[2].join(), Object.keys(m.indices.groups).join()].join('|')", "6,10||6,10|y"),
        ("var m = /(?<a>x)|(?<b>y)|(?<a>z)/.exec('z'); [Object.keys(m.groups).join(), m.groups.a, m.groups.b].join()", "a,b,z,"),
        ("'xz'.replace(/(?<a>x)|(?<a>z)/g, function () { var g = arguments[arguments.length - 1]; return '[' + g.a + ']'; })", "[x][z]"),
        ("Array.from('1a2b'.matchAll(/(?<d>\\d)a|(?<d>\\d)b/g), function (m) { return m.groups.d; }).join()", "1,2"),
        ("try { new RegExp('(?:'.repeat(270) + ')'.repeat(270)); } catch (e) { e.message }", "Regular expression nested too deeply"),
    ]);
}

#[test]
fn w4_regexp_escape_legacy_statics_compile() {
    check(&[
        ("[RegExp.escape('a.b'), RegExp.escape('1+1'), RegExp.escape('-'), RegExp.escape(' '), RegExp.escape('\\n'), RegExp.escape('\\u2028'), RegExp.escape('_')].join('|')",
         "\\x61\\.b|\\x31\\+1|\\x2d|\\x20|\\n|\\u2028|_"),
        ("try { RegExp.escape(1); } catch (e) { e.name }", "TypeError"),
        ("try { RegExp.escape(new String('a')); } catch (e) { e.name }", "TypeError"),
        ("RegExp.escape('^$\\\\.*+?()[]{}|/')", "\\^\\$\\\\\\.\\*\\+\\?\\(\\)\\[\\]\\{\\}\\|\\/"),
        ("RegExp.escape('\\t\\v\\f\\r,=<>#&!%:;@~\\'`\"')", "\\t\\v\\f\\r\\x2c\\x3d\\x3c\\x3e\\x23\\x26\\x21\\x25\\x3a\\x3b\\x40\\x7e\\x27\\x60\\x22"),
        ("[RegExp.escape('\\u00a0'), RegExp.escape('\\ufeff'), RegExp.escape('\\u3000'), RegExp.escape('é\\u{1F600}Z9')].join('|')", "\\xa0|\\ufeff|\\u3000|é\u{1F600}Z9"),
        ("var s = 'a.b*c (1+1)=2 [x]{y}|z^$ -\\n'; new RegExp('^' + RegExp.escape(s) + '$', 'u').test(s) && RegExp.escape.length === 1", "true"),
        ("[RegExp.input, RegExp.lastMatch, RegExp.lastParen, RegExp.leftContext, RegExp.rightContext, RegExp.$1, RegExp.$9].join('|')", "||||||"),
        ("/(b)(c)?(d)/.exec('abdX'); [RegExp.input, RegExp.$_, RegExp.lastMatch, RegExp['$&'], RegExp.lastParen, RegExp['$+'], RegExp.leftContext, RegExp['$`'], RegExp.rightContext, RegExp[\"$'\"], RegExp.$1, RegExp.$2, RegExp.$3, RegExp.$4].join('|')",
         "abdX|abdX|bd|bd|d|d|a|a|X|X|b||d|"),
        ("/(é)(.)/u.test('xé\\u{1F600}y'); [RegExp.lastMatch.length, RegExp.$2 === '\\u{1F600}', RegExp.leftContext, RegExp.rightContext].join()", "3,true,x,y"),
        ("'a1b2'.replace(/(\\d)/g, '-'); [RegExp.lastMatch, RegExp.$1, RegExp.leftContext, RegExp.rightContext].join('|')", "2|2|a1b|"),
        ("/(a)/.exec('a'); /x/.exec('a'); RegExp.$1 + RegExp.lastMatch", "aa"),
        ("/(1)(2)(3)(4)(5)(6)(7)(8)(9)(0)(z)/.exec('1234567890z'); [RegExp.$1, RegExp.$9, RegExp.lastParen].join()", "1,9,z"),
        ("/a/.exec('a'); RegExp.input = 42; [RegExp.input, typeof RegExp.$_, RegExp.lastMatch].join()", "42,string,a"),
        ("RegExp.$_ = 'early'; [RegExp.input, RegExp.lastMatch, RegExp.rightContext].join('|')", "early||"),
        ("var d = Object.getOwnPropertyDescriptor(RegExp, '$1'); [typeof d.get, d.set, d.enumerable, d.configurable, typeof Object.getOwnPropertyDescriptor(RegExp, 'input').set].join()", "function,,false,true,function"),
        ("class R extends RegExp {} try { Object.getOwnPropertyDescriptor(RegExp, '$1').get.call(R); } catch (e) { e.name }", "TypeError"),
        ("try { RegExp.lastMatch = 'x'; RegExp.lastMatch } catch (e) { e.name }", ""),
        // A match by a subclass instance invalidates the statics until the
        // next match by a plain RegExp.
        ("class R extends RegExp {} /a/.exec('a'); new R('b').exec('b'); var out = []; try { RegExp.lastMatch; } catch (e) { out.push(e.name); } try { RegExp.input; } catch (e) { out.push(e.name); } /c/.test('c'); out.push(RegExp.lastMatch); out.join()", "TypeError,TypeError,c"),
        ("class R extends RegExp {} /a/.exec('a'); new R('b').exec('zzz'); RegExp.lastMatch", "a"),
        // compile
        ("var re = /a/g; re.lastIndex = 3; var same = re.compile('b(c)', 'i'); [same === re, re.source, re.flags, re.lastIndex, re.exec('xBC')[1]].join()", "true,b(c),i,0,C"),
        ("var re = /a/g; re.compile(/x(y)/m); [re.source, re.flags, re.test('xy')].join()", "x(y),m,true"),
        ("var re = /a/g; re.compile(); [re.source, re.flags, re.test('')].join()", "(?:),,true"),
        ("try { /a/.compile(/b/, 'g'); } catch (e) { e.name }", "TypeError"),
        ("var re = /a/; try { re.compile('('); } catch (e) { e.name + ':' + re.source }", "SyntaxError:a"),
        ("class R extends RegExp {} try { new R('a').compile('b'); } catch (e) { e.name }", "TypeError"),
        ("try { RegExp.prototype.compile.call({}, 'a'); } catch (e) { e.name }", "TypeError"),
        ("var re = /a/; Object.defineProperty(re, 'lastIndex', { writable: false }); try { re.compile('b'); } catch (e) { e.name + ':' + re.source }", "TypeError:b"),
        ("[RegExp.prototype.compile.length, RegExp.prototype.compile.name, Object.keys(RegExp).length].join()", "2,compile,0"),
    ]);
}

#[test]
fn species_lookup_order_and_diagnostics() {
    check(&[
        (
            "let log = '';
             function probe(C) {
                 let b = new C(4);
                 Object.defineProperty(b, 'constructor', { get() {
                     log += 'c';
                     return { get [Symbol.species]() { log += 's'; return class extends C {
                         constructor(n) { log += n; super(n) }
                     } } };
                 } });
                 return b.slice({ valueOf() { log += 'a'; return -3 } },
                                { valueOf() { log += 'b'; return 3 } }).byteLength;
             }
             [probe(ArrayBuffer), probe(SharedArrayBuffer), probe(Uint8Array), log].join()",
            "2,2,2,abcs2abcs2abcs2",
        ),
        (
            "function messages(o, use) {
                 return [1, { [Symbol.species]: 1 }].map(c => {
                     o.constructor = c;
                     try { use(o) } catch (e) { return e.message }
                 }).join('|');
             }
             [messages(Promise.resolve(), p => p.then()), messages(/a/g, r => r[Symbol.matchAll]('a')),
              messages(new ArrayBuffer(4), b => b.slice())].join('/')",
            "Invalid promise constructor|Invalid promise species/RegExp method requires an object|Invalid RegExp species/object.constructor is not an object|object.constructor[Symbol.species] is not a constructor",
        ),
    ]);
}

#[test]
fn w4_typed_species_and_buffer_slice_species() {
    const SUB: &str = "var log = []; class Sub extends Int16Array { constructor(...args) { super(...args); log.push(args.length + ':' + typeof args[0]); } }
        var s = new Sub([1, 2, 3, 4]); log = [];";
    check(&[
        // A shrinking view keeps its original callback count for typed methods.
        ("function visit(typed) {
             let buffer = new ArrayBuffer(4, {maxByteLength: 4});
             let view = new Uint8Array(buffer);
             view.set([1, 2, 3, 4]);
             let reduce = typed ? view.reduceRight : Array.prototype.reduceRight;
             return reduce.call(view, (log, value, i) => {
                 if (i === 3) buffer.resize(1);
                 return log + value;
             }, '');
          }
          [visit(true), visit(false)].join('|')", "4undefinedundefined1|41"),
        (&format!("{SUB} var r = [s.map(function (x) {{ return x * 2; }}), s.filter(function (x) {{ return x > 2; }}), s.slice(1, 3), s.subarray(1, 3)];
            [r.every(function (v) {{ return v instanceof Sub; }}), r.map(function (v) {{ return v.join('/'); }}).join(), log.join(), r[3].buffer === s.buffer, r[3].byteOffset].join('|')"),
         "true|2/4/6/8,3/4,2/3,2/3|1:number,1:number,1:number,3:object|true|2"),
        // The intrinsic path: no constructor call, and a plain result.
        ("var a = new Int8Array([1, 2, 3]); var calls = 0; var real = Int8Array;
          [a.map(function (x) { return x + 1; }).join(), a.slice(1).constructor === Int8Array, a.subarray(1).length, a.filter(function (x) { return x & 1; }).join()].join('|')", "2,3,4|true|2|1,3"),
        // `constructor` and `@@species` decide: undefined and null fall back.
        ("var a = new Uint8Array([5, 6]); a.constructor = undefined; var b = new Uint8Array([7]); b.constructor = { [Symbol.species]: null };
          [Object.getPrototypeOf(a.slice()) === Uint8Array.prototype, Object.getPrototypeOf(b.map(function (x) { return x; })) === Uint8Array.prototype].join()", "true,true"),
        ("var a = new Uint8Array(2); a.constructor = 1; try { a.slice(); } catch (e) { e.name }", "TypeError"),
        ("var a = new Uint8Array(2); a.constructor = { [Symbol.species]: 1 }; try { a.map(function (x) { return x; }); } catch (e) { e.name }", "TypeError"),
        // Another kind of the same content type converts element by element.
        ("var a = new Float64Array([1.5, 300, -1]); a.constructor = { [Symbol.species]: Uint8Array };
          [a.slice().join(), a.map(function (x) { return x; }).join(), a.filter(function () { return true; }) instanceof Uint8Array, a.filter(function (x) { return x > 0; }).join()].join('|')", "1,44,255|1,44,255|true|1,44"),
        ("var a = new Float64Array(2); a.constructor = { [Symbol.species]: BigInt64Array }; var out = [];
          for (var m of ['slice', 'subarray']) { try { a[m](0); } catch (e) { out.push(e.name); } }
          for (var m of ['map', 'filter']) { try { a[m](function () { return true; }); } catch (e) { out.push(e.name); } } out.join()", "TypeError,TypeError,TypeError,TypeError"),
        // A result that is no typed array, or too short for the length asked.
        ("var a = new Uint8Array(4); var out = [];
          a.constructor = { [Symbol.species]: function () { return {}; } }; try { a.slice(); } catch (e) { out.push(e.name); }
          a.constructor = { [Symbol.species]: function (n) { return new Uint8Array(n - 1); } }; try { a.map(function (x) { return x; }); } catch (e) { out.push(e.name); }
          a.constructor = { [Symbol.species]: function (n) { return new Uint8Array(n + 2); } }; out.push(a.slice(1).length); out.join()", "TypeError,TypeError,5"),
        // A species constructor that detaches the source: a TypeError where
        // the method reads it again, and never a panic.
        ("var a = new Uint8Array([1, 2, 3]); a.constructor = { [Symbol.species]: function (n) { a.buffer.transfer(); return new Uint8Array(n); } };
          try { a.slice(); } catch (e) { e.name }", "TypeError"),
        ("var a = new Uint8Array([1, 2, 3]); a.constructor = { [Symbol.species]: function (n) { a.buffer.transfer(); return new Uint8Array(n); } };
          var seen = []; var r = a.map(function (x) { seen.push(x); return 7; }); [seen.join(), r.join()].join('|')", ",,|7,7,7"),
        ("var a = new Uint8Array([1, 2, 3]); var made; a.constructor = { [Symbol.species]: function (n) { made = new Uint8Array(n); return made; } };
          var r = a.map(function (x, i) { if (i === 0) made.buffer.transfer(); return x; }); [r === made, r.length].join()", "true,0"),
        ("var a = new Uint8Array([1, 2, 3]); a.constructor = { [Symbol.species]: function (n) { return new Uint8Array(n); } };
          a.slice(1, { valueOf: function () { a.buffer.transfer(); return 1; } }).length", "0"),
        ("var a = new Uint8Array(4); try { a.subarray({ valueOf: function () { a.buffer.transfer(); return 1; } }); } catch (e) { e.name }", "TypeError"),
        // ArrayBuffer.prototype.slice
        ("class B extends ArrayBuffer {} var b = new B(8); new Uint8Array(b).set([1, 2, 3, 4, 5, 6, 7, 8]); var s = b.slice(2, 5);
          [s instanceof B, s.byteLength, new Uint8Array(s).join(), new ArrayBuffer(4).slice(1).constructor === ArrayBuffer].join('|')", "true|3|3,4,5|true"),
        ("var b = new ArrayBuffer(8); new Uint8Array(b).fill(9); var big; b.constructor = { [Symbol.species]: function (n) { big = new ArrayBuffer(n + 4); return big; } };
          var s = b.slice(0, 2); [s === big, s.byteLength, new Uint8Array(s).join()].join('|')", "true|6|9,9,0,0,0,0"),
        ("var b = new ArrayBuffer(8); var out = [];
          var bad = [function () { return {}; }, function () { return b; }, function (n) { return new ArrayBuffer(n - 1); },
                     function (n) { var d = new ArrayBuffer(n); d.transfer(); return d; }, function (n) { b.transfer(); return new ArrayBuffer(n); }];
          bad.forEach(function (f) { b.constructor = { [Symbol.species]: f }; try { b.slice(0, 4); out.push('ok'); } catch (e) { out.push(e.name); } }); out.join()",
         "TypeError,TypeError,TypeError,TypeError,TypeError"),
        ("var b = new ArrayBuffer(2); b.constructor = 1; try { b.slice(); } catch (e) { e.name }", "TypeError"),
        ("var b = new ArrayBuffer(1 << 20); new Uint8Array(b)[(1 << 20) - 1] = 7; var s = b.slice(1); [s.byteLength, new Uint8Array(s)[(1 << 20) - 2]].join()", "1048575,7"),
    ]);
}

#[test]
fn w4_float16_and_base64_roundtrip() {
    // Without a collection at every safepoint: the loops below are long.
    let mut rt = JsRuntime::new();
    assert_eq!(
        run(&mut rt, "var bits = new Uint16Array(65536); for (var i = 0; i < 65536; i++) bits[i] = i;
            var halves = new Float16Array(bits.buffer);
            var back = new Uint16Array(halves.map(function (x) { return x; }).buffer);
            var view = new DataView(new ArrayBuffer(2)); var bad = [];
            for (var i = 0; i < 65536 && bad.length < 5; i++) {
                var x = halves[i]; var want = x !== x ? 0x7e00 : i;
                view.setFloat16(0, x); var be = view.getUint16(0);
                if (back[i] !== want || be !== want || !Object.is(Math.f16round(x), x) || !Object.is(view.getFloat16(0), x)) bad.push(i);
            }
            bad.join()"),
        "",
        "every half-precision pattern survives a round trip"
    );
    assert_eq!(
        run(&mut rt, "var bad = [];
            var settings = [{}, { alphabet: 'base64url' }, { alphabet: 'base64', omitPadding: true }];
            for (var len = 0; len <= 6; len++) for (var seed = 0; seed < 40; seed++) {
                var bytes = new Uint8Array(len); for (var i = 0; i < len; i++) bytes[i] = (seed * 37 + i * 101 + (seed === 0 ? 255 : 0)) & 255;
                var hex = bytes.toHex();
                if (hex.length !== 2 * len || Uint8Array.fromHex(hex).join() !== bytes.join() || Uint8Array.fromHex(hex.toUpperCase()).join() !== bytes.join()) bad.push('hex' + len);
                settings.forEach(function (o, k) {
                    var text = bytes.toBase64(o);
                    var size = o.omitPadding ? Math.ceil(len * 4 / 3) : 4 * Math.ceil(len / 3);
                    var round = Uint8Array.fromBase64(text, { alphabet: o.alphabet || 'base64' });
                    var into = new Uint8Array(len + 1); var r = into.setFromBase64(text, o);
                    if (text.length !== size || round.join() !== bytes.join() || r.read !== text.length || r.written !== len || into.subarray(0, len).join() !== bytes.join()) bad.push(k + ':' + len + ':' + text);
                    if (!o.omitPadding && Uint8Array.fromBase64(text, { alphabet: o.alphabet || 'base64', lastChunkHandling: 'strict' }).join() !== bytes.join()) bad.push('strict' + text);
                });
            }
            bad.join()"),
        "",
        "base64 and hex round trips"
    );
    check(&[
        ("[Math.f16round(1.337), Math.f16round(65519.99), Math.f16round(65520), Math.f16round(2 ** -24) === 2 ** -24, Math.f16round(2 ** -25), Math.f16round(1.5 * 2 ** -25) === 2 ** -24, Float16Array.BYTES_PER_ELEMENT, Math.f16round.length].join()",
         "1.3369140625,65504,Infinity,true,0,true,2,1"),
        ("var f = new Float16Array([1.5, -0, NaN, 1e10, 'x']); [f.length, f[0], Object.is(f[1], -0), f[2], f[3], f[4], Object.prototype.toString.call(f), f.byteLength].join()",
         "5,1.5,true,NaN,Infinity,NaN,[object Float16Array],10"),
        ("var v = new DataView(new ArrayBuffer(4)); v.setFloat16(1, 1.5, true); [v.getUint8(1), v.getUint8(2), v.getFloat16(1, true), v.getFloat16(1), DataView.prototype.getFloat16.length, DataView.prototype.setFloat16.length].join()",
         "0,62,1.5,0.0000036954879760742188,1,2"),
        ("try { new DataView(new ArrayBuffer(1)).getFloat16(0); } catch (e) { e.name }", "RangeError"),
        ("[new Uint8Array([72, 101, 108, 108, 111]).toBase64(), new Uint8Array([72, 101, 108, 108, 111]).toBase64({ omitPadding: true }), new Uint8Array([251, 255]).toBase64({ alphabet: 'base64url' }), new Uint8Array([251, 255]).toBase64()].join()",
         "SGVsbG8=,SGVsbG8,-_8=,+/8="),
        ("var out = [Uint8Array.fromBase64('SGVsbG8').length, Uint8Array.fromBase64('SGVsbG8', { lastChunkHandling: 'stop-before-partial' }).length, Uint8Array.fromBase64(' S G V s\\nbG8= ').length];
          for (var bad of [['SGVsbG8', 'strict'], ['SGVsbG8=x', 'loose'], ['SGVsbG9=', 'strict'], ['S', 'loose'], ['SG=', 'loose'], ['=', 'loose'], ['SGVs*', 'loose'], ['SG==SGVs', 'loose']]) {
              try { Uint8Array.fromBase64(bad[0], { lastChunkHandling: bad[1] }); out.push('ok'); } catch (e) { out.push(e.name); }
          } out.join()", "5,3,5,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError"),
        ("[Uint8Array.fromBase64('SGVsbG9=').join(), Uint8Array.fromBase64('-_8', { alphabet: 'base64url' }).join(), Uint8Array.fromBase64('SG==').join(), Uint8Array.fromBase64('SG=', { lastChunkHandling: 'stop-before-partial' }).length, Uint8Array.fromBase64('').length].join('|')",
         "72,101,108,108,111|251,255|72|0|0"),
        ("var out = []; for (var args of [[1], ['AA==', 1], ['AA==', { alphabet: 'other' }], ['AA==', { lastChunkHandling: 'x' }], ['AA==', { alphabet: 1 }], ['-_8=', {}], ['+/8=', { alphabet: 'base64url' }]]) {
              try { Uint8Array.fromBase64.apply(null, args); out.push('ok'); } catch (e) { out.push(e.name); }
          } out.join()", "TypeError,TypeError,TypeError,TypeError,TypeError,SyntaxError,SyntaxError"),
        ("[new Uint8Array([72, 101, 108, 108, 111]).toHex(), Uint8Array.fromHex('48656C6c6f').join(), Uint8Array.fromHex('').length].join('|')", "48656c6c6f|72,101,108,108,111|0"),
        ("var out = []; for (var text of ['abc', 'zz', 'a ', 1]) { try { Uint8Array.fromHex(text); } catch (e) { out.push(e.name); } } out.join()", "SyntaxError,SyntaxError,SyntaxError,TypeError"),
        ("var t = new Uint8Array(4); var r = t.setFromBase64('SGVsbG8='); [r.read, r.written, t.join(), Object.keys(r).join()].join('|')", "4|3|72,101,108,0|read,written"),
        ("var t = new Uint8Array(8).fill(1); try { t.setFromBase64('SGVs*G8='); } catch (e) { e.name + '|' + t.join() }", "SyntaxError|72,101,108,1,1,1,1,1"),
        ("var t = new Uint8Array(3).fill(1); var r = t.setFromHex('48656c6c6f'); var u = new Uint8Array(4).fill(1); var e1; try { u.setFromHex('4865zz6c'); } catch (e) { e1 = e.name; }
          [r.read, r.written, t.join(), e1, u.join()].join('|')", "6|3|72,101,108|SyntaxError|72,101,1,1"),
        ("var out = []; for (var f of ['toBase64', 'toHex', 'setFromBase64', 'setFromHex']) { for (var recv of [new Uint8ClampedArray(2), new Int8Array(2), [], {}]) {
              try { Uint8Array.prototype[f].call(recv, 'AA'); out.push('ok'); } catch (e) { if (e.name !== 'TypeError') out.push(e.name); } } } out.join()", ""),
        ("var d = new Uint8Array(4); d.buffer.transfer(); var out = []; for (var f of ['toBase64', 'toHex', 'setFromBase64', 'setFromHex']) { try { d[f]('AA'); } catch (e) { out.push(e.name); } } out.join()",
         "TypeError,TypeError,TypeError,TypeError"),
        ("var sub = new Uint8Array(new ArrayBuffer(8), 2, 3); sub.setFromHex('010203ff'); [new Uint8Array(sub.buffer).join(), sub.toHex(), sub.toBase64()].join('|')", "0,0,1,2,3,0,0,0|010203|AQID"),
        ("[Uint8Array.fromBase64.length, Uint8Array.prototype.toBase64.length, Uint8Array.prototype.setFromBase64.length, Uint8Array.fromHex.length, 'toBase64' in Int8Array.prototype, 'fromHex' in Int8Array].join()", "1,0,1,1,false,false"),
    ]);
}

#[test]
fn w4_iterator_helpers_protocol() {
    // `source(log, n)` yields 1..=n and records every protocol call.
    const SOURCE: &str = "function source(log, n) { var i = 0; return { __proto__: Iterator.prototype,
            next: function () { log.push('next'); i++; return i > n ? { done: true, value: undefined } : { done: false, value: i }; },
            return: function () { log.push('return'); return {}; } }; }
        var log = [];";
    let cases: &[(&str, &str)] = &[
        // A lazy chain pulls one value at a time through every stage.
        ("var it = source(log, 5).map(function (x, i) { log.push('map ' + x + ' ' + i); return x * 10; })
              .filter(function (x, i) { log.push('filter ' + x + ' ' + i); return x !== 20; }).take(2);
          log.push('made'); var out = []; for (var k = 0; k < 4; k++) out.push(JSON.stringify(it.next()));
          out.join(' ') + ' | ' + log.join()",
         "{\"value\":10,\"done\":false} {\"value\":30,\"done\":false} {\"done\":true} {\"done\":true} | made,next,map 1 0,filter 10 0,next,map 2 1,filter 20 1,next,map 3 2,filter 30 2,return"),
        ("var it = source(log, 5).drop(3); var a = it.next().value; var b = it.next().value; var c = it.next().done; [a, b, c, log.length, it.next().done, log.length].join()", "4,5,true,6,true,6"),
        ("[source(log, 3).take(0).next().done, log.join(), source([], 3).take(Infinity).toArray().join(), source([], 3).drop(Infinity).toArray().length, source([], 3).drop(0.9).toArray().join()].join('|')", "true|return|1,2,3|0|1,2,3"),
        // `return()` closes the underlying iterator once, also before a first `next()`.
        ("var h = source(log, 3).map(function (x) { return x; }); h.next(); var r = [JSON.stringify(h.return()), h.return().done, h.next().done];
          var cold = source(log, 3).filter(function () { return true; }); r.push(cold.return().done, cold.next().done); r.join() + '|' + log.join()",
         "{\"done\":true},true,true,true,true|next,return,return"),
        // A helper that is running refuses `next()` and `return()`.
        ("var h, seen = []; var inner = { __proto__: Iterator.prototype, next: function () {
              for (var m of ['next', 'return']) { try { h[m](); seen.push('ok'); } catch (e) { seen.push(e.name); } } return { done: false, value: 1 }; } };
          h = inner.map(function (x) { return x + 1; }); [h.next().value, seen.join(), h.next().value].join('|')", "2|TypeError,TypeError|2"),
        // flatMap drains each inner iterator and closes the open one first.
        ("function inner(tag) { var k = 0; return { [Symbol.iterator]: function () { return this; },
              next: function () { log.push(tag + ' next'); return { done: ++k > 2, value: tag + k }; }, return: function () { log.push(tag + ' return'); return {}; } }; }
          var f = source(log, 2).flatMap(function (x, i) { return inner('i' + x + i); }); var out = [f.next().value, f.next().value, f.next().value, f.return().done, f.next().done];
          out.join() + '|' + log.join()", "i101,i102,i211,true,true|next,i10 next,i10 next,i10 next,next,i21 next,i21 return,return"),
        ("var out = []; for (var bad of ['ab', 1, null, undefined]) { try { source(log, 2).flatMap(function () { return bad; }).next(); } catch (e) { out.push(e.name); } }
          out.join() + '|' + log.join() + '|' + source([], 2).flatMap(function (x) { return [x, [x]]; }).toArray().length + '|' + source([], 2).flatMap(function (x) { return new String('ab'); }).toArray().join('')",
         "TypeError,TypeError,TypeError,TypeError|next,return,next,return,next,return,next,return|4|abab"),
        // A throwing callback closes the underlying iterator and finishes the helper.
        ("var h = source(log, 3).map(function () { throw new RangeError('stop'); }); var name; try { h.next(); } catch (e) { name = e.name; }
          [name, h.next().done, log.join()].join('|')", "RangeError|true|next,return"),
        // Argument checks close the receiver; no `next` is read before them.
        ("var out = []; for (var call of [function (it) { it.map(1); }, function (it) { it.take(-1); }, function (it) { it.drop(NaN); }, function (it) { it.take('x'); },
              function (it) { it.reduce(); }, function (it) { it.some({}); }, function (it) { it.take({ valueOf: function () { throw new EvalError('v'); } }); }]) {
              try { call(source(log, 1)); out.push('ok'); } catch (e) { out.push(e.name); } }
          out.join() + '|' + log.join()", "TypeError,RangeError,RangeError,RangeError,TypeError,TypeError,EvalError|return,return,return,return,return,return,return"),
        // The eager methods: counters, early exits and the empty reduce.
        ("var args = []; var r = [source(log, 4).reduce(function (a, x, i) { args.push(i); return a + x; }), source([], 4).reduce(function (a, x, i) { return a + x * i; }, 100),
              source([], 3).toArray().join(''), source(log, 5).some(function (x) { return x === 2; }), source(log, 5).every(function (x) { return x < 2; }),
              source(log, 5).find(function (x, i) { return i === 2; }), source([], 2).find(function () { return false; }), source([], 0).some(function () { return true; }), source([], 0).every(function () { return false; })];
          var seen = []; source([], 2).forEach(function (x, i) { seen.push(x + ':' + i); }); var empty; try { source([], 0).reduce(function () {}); } catch (e) { empty = e.name; }
          [r.join(), args.join(''), seen.join(), empty, log.join('').replace(/next/g, 'n').replace(/return/g, 'R')].join('|')",
         "10,120,123,true,false,3,,false,true|123|1:0,2:1|TypeError|nnnnnnnRnnRnnnR"),
        // Iterator, its prototype's accessors and Iterator.from.
        ("var out = []; try { Iterator(); } catch (e) { out.push(e.name); } try { new Iterator(); } catch (e) { out.push(e.name); }
          class Mine extends Iterator { next() { return { done: true }; } } var mine = new Mine();
          out.push(mine instanceof Iterator, Iterator.prototype.constructor === Iterator, Iterator.prototype[Symbol.toStringTag], Object.prototype.toString.call(mine.map(function (x) { return x; })));
          try { Iterator.prototype.constructor = 1; } catch (e) { out.push(e.name); } var o = Object.create(Iterator.prototype); o.constructor = 5; o[Symbol.toStringTag] = 'T';
          out.push(Object.keys(o).join(), o.constructor, String(o), typeof Object.getOwnPropertyDescriptor(Iterator.prototype, 'constructor').get); out.join()",
         "TypeError,TypeError,true,true,Iterator,[object Iterator Helper],TypeError,constructor,5,[object T],function"),
        ("var plain = { next: function () { log.push('next'); return { done: false, value: 7 }; }, return: function () { log.push('return'); return { done: true, value: 'r' }; } };
          var w = Iterator.from(plain); var arr = [1, 2].values(); function* gen() { yield 1; yield 2; yield 3; }
          [w === plain, w instanceof Iterator, w.next().value, w.return().value, Iterator.from(arr) === arr, Iterator.from('héy').toArray().length, Iterator.from({ [Symbol.iterator]: function () { return plain; } }).take(1).toArray().join(),
           Iterator.from({ next: function () { return { done: true }; } }).return().done, gen().drop(1).map(function (x) { return x * 2; }).toArray().join(), Object.getPrototypeOf(Object.getPrototypeOf(gen().map(String))) === Iterator.prototype, log.join()].join('|')",
         "false|true|7|r|true|3|7|true|4,6|true|next,return,next,return"),
        ("var out = []; for (var v of [1, null, undefined, true, Symbol(), {}.x]) { try { Iterator.from(v); } catch (e) { out.push(e.name); } }
          for (var m of ['map', 'filter', 'take', 'drop', 'flatMap', 'reduce', 'toArray', 'forEach', 'some', 'every', 'find']) { try { Iterator.prototype[m].call(1, function () {}); } catch (e) { out.push(e.name); } }
          out.length + out.filter(function (n) { return n !== 'TypeError'; }).join()", "17"),
        // `Symbol.dispose` on an iterator calls its `return`.
        ("var it = source(log, 2); var plain = Object.create(Iterator.prototype); [it[Symbol.dispose](), plain[Symbol.dispose](), log.join(), Symbol.dispose.toString(), Symbol.asyncDispose.description, Symbol.keyFor(Symbol.dispose), typeof Symbol.dispose].join('|')",
         "||return|Symbol(Symbol.dispose)|Symbol.asyncDispose||symbol"),
        // A chain of helpers: each value through 20 stages.
        ("var it = source(log, 3); for (var k = 0; k < 20; k++) it = k % 2 ? it.map(function (x) { return x + 1; }) : it.filter(function () { return true; }); it.toArray().join()", "11,12,13"),
    ];
    // Once as it is, once with a collection at every safepoint.
    for stress in [false, true] {
        for (source, expected) in cases {
            let mut rt = JsRuntime::new();
            rt.set_stress_gc(stress);
            assert_eq!(run(&mut rt, &format!("{SOURCE} {source}")), *expected, "stress_gc={stress}: {source}");
        }
    }
}
