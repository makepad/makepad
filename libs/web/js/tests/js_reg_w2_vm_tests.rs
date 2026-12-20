//! Register bytecode wave 2: the in-place register compiler and the register
//! VM. Aliased operands keep JavaScript evaluation order, every operand that
//! outgrows a byte takes the wide form, rotated counted loops keep every slow
//! path, the static exception table unwinds for-of, `using` and generator
//! `return()`/`throw()` through nested `try`/`finally`, leaf bodies agree
//! with framed calls, and frames root exactly their own registers.

#![forbid(unsafe_code)]

use makepad_js::atom::AtomTable;
use makepad_js::bytecode::{FunctionBytecode, FN_LEAF};
use makepad_js::compiler::compile_script;
use makepad_js::gc::GcHeap;
use makepad_js::parser::parse_script_with_lazy;
use makepad_js::reg_bytecode::{insns, verify_reg_bytecode, Insn, Opcode, OP_WIDE};
use makepad_js::JsRuntime;
use std::fmt::Write;
use std::rc::Rc;

/// The printed result of `src`, or the uncaught exception.
fn show(rt: &mut JsRuntime, src: &str) -> String {
    match rt.eval(src, "w2.js") {
        Ok(v) => rt.to_rust_string(v).unwrap_or_else(|_| "<unprintable>".into()),
        Err(e) => format!("Uncaught {}", rt.describe_exception(&e)),
    }
}

fn check(cases: &[(&str, &str)]) {
    for (src, expected) in cases {
        let mut rt = JsRuntime::new();
        assert_eq!(show(&mut rt, src), *expected, "{src}");
    }
}

/// The eager code of the first function in `src`, verified.
fn compile_first_fn(src: &str) -> Rc<FunctionBytecode> {
    let mut atoms = AtomTable::new();
    let mut heap = GcHeap::new();
    heap.lazy_functions = false;
    let name = heap.alloc_string("w2.js".into());
    let (ast, root) = parse_script_with_lazy(src, &mut atoms, false).unwrap();
    let script = compile_script(&ast, root, &atoms, &mut heap, name).unwrap();
    let code = heap.func(heap.func(script).children[0]).clone();
    if let Err(e) = verify_reg_bytecode(&code.reg_code()) {
        panic!("{e:?} in {src}");
    }
    code
}

fn ops(code: &FunctionBytecode) -> Vec<Insn> {
    insns(&code.ops).map(|(_, insn)| insn).collect()
}

fn count(code: &FunctionBytecode, op: Opcode) -> usize {
    ops(code).iter().filter(|insn| insn.op == op).count()
}

/// Instructions encoded in the three-word wide form.
fn wide_count(code: &FunctionBytecode) -> usize {
    insns(&code.ops).filter(|&(pc, _)| code.ops[pc].op_u8() == OP_WIDE).count()
}

#[test]
fn reg_w2_aliased_operands_keep_evaluation_order() {
    check(&[
        ("function f() { var x = 1; x = x + (x = 2); return x; } f()", "3"),
        ("function f() { var x = 1; x = x++ + x; return x; } f()", "3"),
        ("function f() { var x = 1; x += x++ * 10 + x; return x; } f()", "13"),
        ("function f() { var x = [1, 2, 3, 4], x0 = [10, 20, 30, 40], row = 0; x[row] = x0[row] + x[++row]; return x.join() + ':' + row; } f()",
            "12,2,3,4:1"),
        ("function f() { var o = {}, k = 'a'; o[k] = (k = 'b'); return Object.keys(o) + ':' + o.a + ':' + k; } f()", "a:b:b"),
        ("function f() { var a = 1; function bump() { a = 10; return 1; } a = a + bump(); return a; } f()", "2"),
        ("function f() { var a = 1; function bump() { a = 10; return 1; } return a + bump() + a; } f()", "12"),
        ("function f() { var y = 2; var o = { get v() { y = 5; return 1; } }; y = y + o.v; return y + ':' + (o.v + y); } f()", "3:6"),
        ("function f() { var z = 1; z = z + eval('z = 7, 1'); return z; } f()", "2"),
        ("function f() { var z = 1; return z + eval('z = 7, 1') + z; } f()", "9"),
        ("function f(a) { var r = a + (arguments[0] = 5, 0) + a; return r; } f(1)", "6"),
        ("function f() { var i = 0; function g(a, b) { return a * 10 + b; } return g(i, i = 5) + i; } f()", "10"),
        ("function f() { var i = 1; return (i < (i = 0)) + ',' + i; } f()", "false,0"),
        ("function f() { var a = 1, b = 2; [a, b] = [b, a]; return a + ',' + b; } f()", "2,1"),
        ("function f(a, b) { var t = a; a = b; b = t; return a + ',' + b; } f(1, 2)", "2,1"),
        ("function f() { var x = 1; var o = { a: x, b: (x = 2), c: x }; return o.a + o.b + o.c; } f()", "5"),
        ("function f() { var x = 1; return [x, x = 3, x].join(); } f()", "1,3,3"),
        ("function f() { var x = 1; return `${x}${x = 2}${x}`; } f()", "122"),
        ("function f() { var a = 0; var r = a || (a = 4); return r + a; } f()", "8"),
        ("function f() { var a = 1, b = 2; a = b + (b = a, 0); return a + ',' + b; } f()", "2,1"),
        ("function f(o) { var n = o.n; o.n = n + (n = 7); return o.n + n; } f({ n: 1 })", "15"),
        ("var x = 1; x = x + (x = 2); x", "3"),
        // A store's value is what was stored, whatever a setter or trap does to the local.
        ("function f() { var l = 1; var o = { set p(v) { l = 5; } }; var r = (o.p = l); return r + ':' + l; } f()", "1:5"),
        ("function f() { var l = 1; var o = { set p(v) { l = 5; } }; var r = (o['p'] = l); return r + ':' + l; } f()", "1:5"),
        ("function F() { var l = 1; Object.defineProperty(this, 'p', { set() { l = 5; } }); var r = (this.p = l); this.r = r + ':' + l; } new F().r", "1:5"),
        ("function f() { var l = 1, m; var o = { set p(v) { m = l; } }; l = o.p = 7; return m + ':' + l; } f()", "1:7"),
        ("function f() { var l = 1; var o = { set p(v) { throw 0; } }; try { l = o.p = 7 + arguments.length; } catch (e) {} return l; } f()", "1"),
        ("function f(x) { var i = 1; i = x[i] = i + 1; return x.join() + ':' + i; } f([0, 0, 0])", "0,2,0:2"),
        ("function f(x) { var a, i = 0; a = x[i++] = x[i++] = i + 1; return x.join() + ':' + a + i; } f([0, 0])", "3,3:32"),
        // A direct eval writes locals in strict code and in script blocks too.
        ("function f() { 'use strict'; var x = 1; return x + eval('x = 5; 1') + x; } f()", "7"),
        ("{ let x = 1; let y = x + eval('x = 5; 1') + x; y }", "7"),
        ("function f() { 'use strict'; var g = () => 0, r = 0, x = 1; for (var k = 0; k < 2; k++) { r = x + g(); eval('g = function () { x = 9; return 0; }'); } return r + ':' + x; } f()", "1:9"),
        // Postfix updates: the old value is a number even when the local held none.
        ("function f() { var i = 4; i = i++; return i; } f()", "4"),
        ("function f() { var i = '4', j = i--; return typeof j + j + i; } f()", "number43"),
        ("function f() { var i = 4n, j = i++; return typeof j + j + i; } f()", "bigint45"),
        ("function f() { var n = 0, i = { valueOf() { n++; return 7; } }; var j = i++; return [i, j, n].join(); } f()", "8,7,1"),
        ("function f() { var y = 1, i = { valueOf() { return 10 * y; } }; y = i++; return y + ':' + i; } f()", "10:11"),
        ("function f() { var i = 2147483647, j = i++, k = -2147483648, l = k--; return [i, j, k, l].join(); } f()", "2147483648,2147483647,-2147483649,-2147483648"),
        ("function f(a) { var i = 0; a[i++] += a[i++] * 10; return a.join() + ':' + i; } f([1, 2])", "21,2:2"),
        ("function f() { try { var i = Symbol(); i++; } catch (e) { return e.name + typeof i; } } f()", "TypeErrorsymbol"),
        ("function f(a) { var i = 0; return [a[i] + a[++i], i, a[i] + (i--, a[i]), i].join(); } f([1, 2])", "3,1,3,0"),
        ("function f() { var i = '07'; var r = [i, ++i, i, i++, i, --i]; return r.map(x => typeof x + x).join(); } f()",
            "string07,number8,number8,number8,number9,number8"),
        ("function f() { var log = '', i = { valueOf() { log += 'v'; return 3; } }, j = i; var r = [i === j, i++ + (log += 'x', 1), i]; return r.join() + log; } f()", "true,4,4vx"),
        ("function f() { var x = 1, y; y = (x, x++, x) + (x++, x); return y + ':' + x; } f()", "5:3"),
        ("function f() { const c = 1; try { c++; } catch (e) { return e.name + c; } } f()", "TypeError1"),
        // Compound stores with a key that converts once.
        ("function f() { var n = 0, k = { toString() { n++; return 'a'; } }, o = { a: 1 }; o[k] += 1; o[k]++; return n + ':' + o.a; } f()", "2:3"),
        ("function f() { var o = { a: 1, 7: 1 }, k = 'a', i = 7; o[k] += 1; o[i] += 2; o[i]++; return o.a + ':' + o[7]; } f()", "2:4"),
        ("function f(o) { this.n = 1; this.n += (this.n = 5, o ? 2 : 3); this.m = o ? 1 : 2; return this.n + ':' + this.m; } f.call({}, true)", "3:1"),
    ]);
    // Pure expressions over locals compute in place without copies.
    for src in [
        "function f(a, b, c) { return a * b + c * (a - b) / (c + 1); }",
        "function f(a, b) { var t = a * b + 1; return t * t - a; }",
        "function f(a, i) { var s = a[i] + a[i + 1]; s = s * 2; return s; }",
    ] {
        assert_eq!(count(&compile_first_fn(src), Opcode::Mov), 0, "{src}");
    }
}

#[test]
fn subscript_after_update_observes_committed_registers() {
    let code = compile_first_fn("function f(a, i) { return a[i++] + a[++i] + i; }");
    assert!(ops(&code).windows(2).any(|p| p[0].op == Opcode::IncDec && p[1].op == Opcode::GetElem));
    check(&[
        ("function f(a, i) { return a[i++] + a[++i] + i; } f([2,4,8], 0)", "12"),
        ("function f(a, i) { return a[--i] + a[i--] + i; } f([2,4,8], 2)", "8"),
        ("function f(a, i) { return a[i++] + ':' + i; } f({2147483647: 7}, 2147483647)", "7:2147483648"),
        ("function f(a, i) { return a[i++] + ':' + i; } f([8], 0n)", "8:1"),
        ("function f(a, i) { try { return a[i++]; } catch(e) { return e + ':' + i; } } \
            var a = [, 1]; Object.setPrototypeOf(a, { get 0() { throw 'hole' } }); f(a, 0)", "hole:1"),
        ("function f(a, i) { return a[i++] + ':' + i; } f([3], {valueOf() {return 0}})", "3:1"),
        ("function f(x, s) { return [x >>> s, x >>> 0, x >>> 1, x >>> 31].join(); } f(-1, 32)",
            "4294967295,4294967295,2147483647,1"),
    ]);
}

#[test]
fn reg_w2_conditions_branch_without_values() {
    let table = |body: &str| {
        format!(
            "var log = ''; function t(k, v) {{ log += k; return v; }} \
             function f(a, b, c) {{ {body} }} \
             var out = []; for (var i = 0; i < 8; i++) {{ log = ''; out.push(f(i & 1, i & 2, i & 4) + log); }} out.join(' ')"
        )
    };
    check(&[
        (&table("if (t('a', a) && t('b', b) || t('c', c)) return 1; return 0;"), "0ac 0abc 0ac 1ab 1ac 1abc 1ac 1ab"),
        (&table("if (t('a', a) && (t('b', b) || t('c', c))) return 1; return 0;"), "0a 0abc 0a 1ab 0a 1abc 0a 1ab"),
        (&table("if (!(t('a', a) || !t('b', b)) && !t('c', c)) return 1; else return 0;"), "0ab 0a 1abc 0a 0ab 0a 0abc 0a"),
        (&table("return !(t('a', a) && t('b', b)) ? 'x' : t('c', c) ? 'y' : 'z';"), "xa xab xa zabc xa xab xa yabc"),
        (&table("var n = 0; while (t('a', a) && n < 2 || t('b', b) && n < 1) n++; return n;"), "0ab 2aaab 1abab 2aaab 0ab 2aaab 1abab 2aaab"),
        (&table("var n = 0; do n++; while (!(n > 1 || t('a', a))); return n;"), "2a 1a 2a 1a 2a 1a 2a 1a"),
        (&table("return a == 1 || b != 0 && c;"), "false true 0 true false true 4 true"),
        (&table("return !a && b == 2 && c;"), "false false 0 false false false 4 false"),
        (&table("'use strict'; return a > 0 || !b || t('c', c);"), "true true 0c true true true 4c true"),
        (&table("var x = a ? a : 'n'; return x + (b ? b : c ? c : '-');"), "n- 1- n2 3 n4 5 n2 3"),
    ]);
    check(&[
        ("function f() { if (null ?? 0) return 1; if (!0 && 1) return 2; return 3; } f()", "2"),
        ("function f() { var n = 0; do { n++; if (n < 3) continue; break; } while (true); for (;;) { if (n++ > 5) break; else continue; } return n; } f()", "7"),
        ("class A {} class B extends A { constructor(x) { super(); return x == 1 || undefined; } } var r; try { new B(1); } catch (e) { r = e.name; } r + (new B(2) instanceof B)",
            "TypeErrortrue"),
        ("eval('5; if (0 || 0) 6;')", "undefined"),
        ("eval('5; do { 7; } while (false && 1)')", "7"),
    ]);
    // A condition makes no boolean, and a jump to a jump goes straight there.
    let code = compile_first_fn("function f(a, b, n) { var s = 0; while (n > 0) { n--; if (a == n && !b || s < n) s++; else s--; } return s; }");
    assert_eq!((count(&code, Opcode::UnaryMisc), count(&code, Opcode::Jmp), count(&code, Opcode::Eq)), (0, 0, 0));
}

#[test]
fn reg_w2_constant_registers_hold_in_every_frame() {
    let code = compile_first_fn("function f(o) { if (o.a == null || o.b === 'x') return true; while (o.n > 2.5) o.n = o.n - 1; o.c = null; return 100000 - o.n; }");
    assert_eq!((count(&code, Opcode::LoadI16), count(&code, Opcode::LoadSpecial), count(&code, Opcode::LoadConst)), (0, 0, 0));
    assert_eq!((code.const_base, code.const_regs), (1, 6));
    // At most 16, and every one of 40 constants still has its value.
    let sum: Vec<String> = (0..40).map(|i| format!("(x * {i}.5)")).collect();
    let code = compile_first_fn(&format!("function f(x) {{ return {}; }}", sum.join(" + ")));
    assert_eq!(code.const_regs, 16);
    check(&[(&format!("function f(x) {{ return {}; }} f(2)", sum.join(" + ")), "1600")]);
    let cases = [
        ("function f(n) { if (n == 0) return 1; var r = f(n - 1); return r * 3 - n; } f(5)", "64"),
        ("function f(a, b) { var r = a === undefined; g(1, 2, 3, 4, 5, 6); return r + ':' + (a === undefined) + ':' + (b - 1); } function g() { return arguments.length - 1; } f(void 0, 8)",
            "true:true:7"),
        ("function* f(n) { while (n > 0.5) { var got = yield n - 1; if (got === 'stop') return null; n = n - 1; } return 'end'; } \
           var i = f(3), out = []; out.push(i.next().value, i.next().value, i.next('stop').value); for (var x of f(2)) out.push(x); out.join()", "2,1,,1,0"),
        ("'use strict'; function even(n) { return n === 0 ? 'even' : odd(n - 1); } function odd(n) { return n === 0 ? 'odd' : even(n - 1); } even(9) + even(1000)", "oddeven"),
        ("function f(a) { try { if (a === null) throw 'n'; return g(a - 1); } catch (e) { return e === 'n' ? -1 : e - 0.5; } } function g(x) { throw x * 2; } [f(null), f(4)].join()", "-1,5.5"),
        ("function f(x) { return eval('x * 3 - 1.5') - 1.5; } f(4)", "9"),
        ("class A { constructor(v) { this.v = v === undefined ? null : v - 1; } } class B extends A { constructor(v) { super(v); if (this.v == null) return; this.v -= 2; } } [new B().v, new B(9).v].join()",
            ",6"),
        ("function F(x) { if (x == null) return; this.x = x - 1; } [new F().x, new F(4).x].join()", ",3"),
        ("function* g() { var a, b, r = 1; try { r = 2 + ([a, b = yield 'y'] = [1]).length; } finally { r = [r, a, b].join(); yield r; } return 'end'; } \
           var i = g(), j = g(); i.next(); j.next(); [i.return(7).value, i.next().value, j.next(8).value, j.next().value].join('|')", "1,1,|7|3,1,8|end"),
        ("function t() { return true; } function u() { return false; } function s(x) { return x - 3; } function q() { return 'q'; } [t(), u(), s(5), s('9'), s(0.5), q()].join()",
            "true,false,2,6,-2.5,q"),
    ];
    check(&cases);
    for (src, expected) in cases {
        let mut rt = JsRuntime::new();
        rt.set_stress_gc(true);
        assert_eq!(show(&mut rt, src), expected, "under GC stress: {src}");
    }
}

#[test]
fn array_literals_copy_constant_windows_without_aliasing() {
    let code = compile_first_fn("function f() { return [[7,,3,7], [7,,3,7]]; }");
    let runs: Vec<_> = ops(&code).into_iter().filter(|i| i.op == Opcode::NewArray && i.c == 4).collect();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].b, code.const_base as u32);
    assert_eq!(runs[0].b, runs[1].b);
    assert_eq!(count(&code, Opcode::LoadI16), 0);
    check(&[
        ("function f() { return [[7,,3,7], [7,,3,7]]; } var a = f(); a[0][0] = 9; \
            [a[1][0], f()[0][0], a[0].length, 1 in a[1]].join()", "7,7,4,false"),
        ("function f(x) { return [[3,4], [x, x++, x], [true,false,'abc',null], [-0,0]]; } \
            var a=f(2); [a[0], a[1], a[2], 1/a[3][0]].join('|')", "3,4|2,2,3|true,false,abc,|-Infinity"),
    ]);
}

#[test]
fn reg_w2_wide_operands_run_and_verify() {
    // Registers above 255: 350 locals, a counted loop and a closure over them.
    let mut src = String::from("function f(k) { var s = 0;");
    for i in 0..350 {
        write!(src, "var v{i} = {i};").unwrap();
    }
    for i in 0..350 {
        write!(src, "s += v{i};").unwrap();
    }
    src.push_str("for (v300 = 0; v300 < 10; v300++) s += v349; var get = function () { return v340 + v0; }; return s + get() + k; }");
    let code = compile_first_fn(&src);
    assert!(code.frame_size > 300 && wide_count(&code) > 0, "frame {}", code.frame_size);
    let expected = (0..350).sum::<i32>() + 10 * 349 + 340 + 1;
    check(&[(&format!("{src} f(1)"), &expected.to_string())]);

    // A body that starts with a wide instruction: its second word is no opcode.
    let params: Vec<String> = (0..400).map(|i| format!("p{i}")).collect();
    let src = format!("function f({}) {{ return p399 + p300; }}", params.join(","));
    let code = compile_first_fn(&src);
    assert_eq!((wide_count(&code), code.flags & FN_LEAF), (2, 0));
    check(&[(&format!("{src} f.apply(null, Array.from({{ length: 400 }}, (_, i) => i))"), "699")]);

    // Inline caches above 255.
    let mut src = String::from("function f(o) { var s = 0;");
    for i in 0..320 {
        write!(src, "o.q{i} = o.p{i} + 1; s += o.q{i};").unwrap();
    }
    src.push_str("return s; }");
    let code = compile_first_fn(&src);
    assert!(wide_count(&code) > 0);
    let mut obj = String::from("var o = {");
    for i in 0..320 {
        write!(obj, "p{i}: {i},").unwrap();
    }
    obj.push_str("};");
    check(&[(&format!("{src} {obj} f(o) + ':' + Object.keys(o).length"), &format!("{}:640", (1..=320).sum::<i32>()))]);

    // Fused compare jumps and counted back-edges across more than 300 ops.
    let mut body = String::new();
    for k in 1..=320 {
        write!(body, "s += {k};").unwrap();
    }
    let src = format!(
        "function f(a, b) {{ var s = 0; if (a < b) {{ {body} }} else {{ s -= 1; }} \
         for (var i = 0; i < 3; i++) {{ {body} }} var n = 2; while (--n >= 0) {{ {body} }} \
         var j = 0; while (j < b) {{ {body} j++; }} return s; }}"
    );
    let code = compile_first_fn(&src);
    assert!(wide_count(&code) >= 3);
    let sum = (1..=320).sum::<i64>();
    check(&[(&format!("{src} f(1, 2) + ':' + f(2, 1)"), &format!("{}:{}", sum * 8, sum * 6 - 1))]);

    // 2,000 elements and more than 256 constants.
    let elements: Vec<String> = (0..2000).map(|i| i.to_string()).collect();
    let strings: Vec<String> = (0..300).map(|i| format!("'s{i}'")).collect();
    let src = format!(
        "function f() {{ var a = [{}]; var b = [...a, 'x', , 'y']; var c = [{}]; \
         return a.length + ':' + a.reduce((x, y) => x + y, 0) + ':' + a[1999] + ':' + b.length + ':' + (1001 in b) + ':' + (2001 in b) + ':' + c.join('').length; }}",
        elements.join(","),
        strings.join(",")
    );
    let code = compile_first_fn(&src);
    assert!(wide_count(&code) > 0);
    let text_len: usize = (0..300).map(|i| format!("s{i}").len()).sum();
    check(&[(&format!("{src} f()"), &format!("2000:1999000:1999:2003:true:false:{text_len}"))]);
}

#[test]
fn reg_w2_counted_loops_keep_slow_paths() {
    let code = compile_first_fn("function f(n) { var s = 0; for (var i = 0; i < n; i++) s += i; for (var j = 1; j <= 4; j++) s += j; while (--n >= 0) s++; return s; }");
    assert_eq!(
        (count(&code, Opcode::IncJmpBackLt), count(&code, Opcode::IncJmpBackLe), count(&code, Opcode::DecJmpBackGe0)),
        (1, 1, 1)
    );
    check(&[
        ("function f() { var out = []; for (var i = 0; i < 5; i++) { if (i == 2) i = '3'; out.push(typeof i + i); } return out.join(); } f()",
            "number0,number1,string3,number4"),
        ("function f() { var out = []; for (var i = '1'; i < 3; i++) out.push(typeof i + i); return out.join(); } f()", "string1,number2"),
        ("function f(b) { var n = 0; for (var i = 0; i < b; i++) n++; return n; } \
          [f('3'), f(2.5), f(-1), f(NaN), f(undefined), f({ valueOf() { return 2; } }), f(3n)].join()", "3,3,0,0,0,2,3"),
        ("function g(b) { var n = 0; for (var i = 0; i <= b; i++) n++; return n; } [g(2), g(2.5), g(NaN), g('1'), g(-0.5)].join()", "3,3,0,2,0"),
        ("function f() { var c = 0, b = 3n; for (var i = 0n; i < b; i++) c++; for (var j = 0n; j < 3; j++) c++; return c + typeof j; } f()", "6bigint"),
        ("function f() { var n = 5, c = 0; for (var i = 0; i < n; i++) { c++; if (i == 1) n = 3; } return c; } f()", "3"),
        ("function f() { var n = 5, c = 0; for (var i = 0; i < n; i++) { c++; if (i == 1) n = NaN; } return c + ':' + i; } f()", "2:2"),
        ("function f() { var out = []; for (var i = 0.5; i < 3; i++) out.push(i); return out.join(); } f()", "0.5,1.5,2.5"),
        ("function f() { var c = 0, last; for (var i = 2147483645; i < 2147483650; i++) { c++; last = i; } return c + ':' + last; } f()", "5:2147483649"),
        ("function f() { var c = 0; for (var i = -3; i < 0; i++) c++; for (var i = 2147483646; i <= 2147483647; i++) c++; return c + ':' + i; } f()",
            "5:2147483648"),
        ("function f() { var s = 0; for (var i = 0; i < 10; i++) { if (i % 2) continue; s += i; } return s; } f()", "20"),
        ("function f() { var s = 0; outer: for (var i = 0; i < 4; i++) { for (var j = 0; j < 4; j++) { if (j == i) continue outer; if (i == 3) break outer; s += j; } } return s + ':' + i; } f()",
            "1:3"),
        ("function f() { var fs = []; for (let i = 0; i < 3; i++) fs.push(() => i); return fs.map(g => g()).join(); } f()", "0,1,2"),
        ("function f() { var fs = []; for (let i = 0; i < 5; i++) { fs.push(() => i); i++; } return fs.map(g => g()).join(); } f()", "1,3,5"),
        ("function f() { var fs = []; for (let i = 0; i < 4; i++) { if (i == 1) continue; fs.push(() => i); } return fs.map(g => g()).join(); } f()", "0,2,3"),
        ("function f() { var c = 0; for (var i = 0; i < 10; i++) { c++; (function () { i += 3; })(); } return c + ':' + i; } f()", "3:12"),
        ("function f() { var c = 0; for (var i = 0; i < 5; i++) { c++; eval('i++'); } return c + ':' + i; } f()", "3:6"),
        ("function f(n) { var c = 0; while (--n >= 0) c++; return c + ':' + n; } \
          [f(5), f(0), f(2.5), f('3'), f(NaN), f(3n), f({ valueOf() { return 2; } }), f(-Infinity)].join(' ')",
            "5:-1 0:-1 2:-0.5 3:-1 0:NaN 3:-1 2:-1 0:-Infinity"),
        ("function g(n) { var s = 0; while (--n >= 0) { if (n == 2) continue; if (n == 0) break; s += n; } return s + ':' + n; } g(5)", "8:0"),
        ("function h(n) { var fs = []; while (--n >= 0) fs.push(() => n); return fs.map(g => g()).join(); } h(2)", "-1,-1"),
        ("var c = 0; for (var i = 0; i < 4; i++) c++; var n = 3; while (--n >= 0) c++; c + ':' + i + ':' + n", "7:4:-1"),
    ]);
    // A bound read again on every iteration, after the step.
    let code = compile_first_fn("function f(a) { for (var i = 0; i < a.length; i++); for (var j = a.length - 1; j >= 0; j--); for (var k = 0; k <= a.at(1) - 1; ++k); return i + j + k; }");
    assert_eq!(
        (count(&code, Opcode::IncJmpBackLt), count(&code, Opcode::IncJmpBackLe), count(&code, Opcode::DecJmpBackGe0)),
        (1, 1, 1)
    );
    check(&[
        ("function f(a) { var s = 0; for (var i = 0; i < a.length; i++) { s += a[i]; if (a.length < 6) a.push(i); } return s + ':' + i; } f([1, 2])", "9:6"),
        ("function f() { var log = []; var o = { get n() { log.push('n'); return 2; } }; for (var i = 0; i < o.n; i++) log.push(i); return log.join(''); } f()", "n0n1n"),
        ("function f() { var n = 3, c = 0; function g() { return n; } for (var i = 0; i < g(); i++) { c++; if (i == 1) n = 0; } return c + ':' + i; } f()", "2:2"),
        ("var n = 3; function f() { var c = 0; for (var i = 0; i < n; i++) { c++; if (i == 1) n = 2; } return c + ':' + i; } f()", "2:2"),
        // The index is stepped first when that can run code, throw or be seen.
        ("function f() { var log = []; var o = { get n() { log.push('n'); return 2; } }; \
           for (var i = 0; i < o.n; i++) { if (i == 0) i = { valueOf() { log.push('v'); return 0; } }; } return log.join(''); } f()", "nvnn"),
        ("function f() { var o = { get n() { if (i == 2) throw 0; return 9; } }, i; for (i = 0; i < o.n; i++); } try { f(); } catch (e) { 'thrown ' + e }", "thrown 0"),
        ("function f(o) { try { for (var i = 0; i < o.n(); i++); } catch (e) { return e + ':' + i; } } var k = 0; f({ n() { if (k++ == 2) throw 'x'; return 9; } })", "x:2"),
        ("function f(o) { try { for (var i = 0; i < o.n(); i++); } finally { return i; } } var k = 0; f({ n() { if (k++ == 2) throw 'x'; return 9; } })", "2"),
        ("function f() { var c = 0; for (var i = 0; i < n; i++) { c++; eval('if (i == 1) i = 5'); } return c + ':' + i; } var n = 4; f()", "2:6"),
        ("function f() { for (var i = 3; i >= 0; i--) if (i == 1) i = '0'; return typeof i + i; } f()", "number-1"),
        ("function f() { var c = 0; for (var i = 2.5; i >= 0; --i) c++; for (var i = 2n; i >= 0; i--) c++; for (var i = NaN; i >= 0; i--) c++; return c + ':' + i; } f()", "6:NaN"),
    ]);
}

#[test]
fn reg_w2_static_handlers_unwind_iterators_using_and_generators() {
    let prelude = r#"
        var log = [];
        function iter(n) {
            var i = 0;
            return {
                [Symbol.iterator]() { return this; },
                next() { return i < n ? { value: i++, done: false } : { value: undefined, done: true }; },
                return() { log.push('close'); return {}; },
            };
        }
        function res(name, fail) { return { [Symbol.dispose]() { log.push(name); if (fail) throw new Error(fail); } }; }
        function step(r) { return r.value + (r.done ? '!' : ''); }
    "#;
    let cases: &[(&str, &str)] = &[
        ("function a() { for (const x of iter(5)) { if (x == 2) break; } return 'a'; } a() + ':' + log", "a:close"),
        ("function b() { for (const x of iter(5)) { try { try { if (x == 1) return x; } finally { log.push('in'); } } finally { log.push('out'); } } } b() + ':' + log",
            "1:in,out,in,out,close"),
        ("function c() { for (const x of iter(5)) throw new Error('t' + x); } try { c(); } catch (e) { log.push(e.message); } log.join()", "close,t0"),
        ("function d() { for (const x of iter(3)) { try { return x; } finally { continue; } } return 'done'; } d() + ':' + log", "done:"),
        ("function e() { try { try { throw 1; } finally { log.push('f1'); } } catch (e) { log.push('c' + e); } finally { log.push('f2'); } return 'e'; } e() + ':' + log",
            "e:f1,c1,f2"),
        ("function f() { try { return 1; } finally { return 2; } } function g() { try { throw 1; } finally { return 3; } } f() + g()", "5"),
        ("function h() { outer: for (const x of iter(3)) { for (const y of iter(3)) { try { if (y == 1) continue outer; } finally { log.push(x + '' + y); } } } } h(); log.join()",
            "00,01,close,10,11,close,20,21,close"),
        ("function k() { for (const x of iter(3)) { using r = res('r' + x); if (x == 1) return x; } } k() + ':' + log", "1:r0,r1,close"),
        ("try { using a = res('a', 'da'); throw new Error('body'); } catch (e) { log.push(e.constructor.name + ':' + e.error.message + ':' + e.suppressed.message); } log.join()",
            "a,SuppressedError:da:body"),
        ("function* g1() { try { try { yield 1; yield 2; } finally { log.push('i'); } } finally { log.push('o'); } } \
          var it = g1(); it.next(); step(it.return(9)) + ':' + step(it.next()) + ':' + log", "9!:undefined!:i,o"),
        ("function* g2() { try { yield 1; } finally { yield 2; log.push('f'); } } \
          var it = g2(); it.next(); step(it.return(5)) + ':' + step(it.next()) + ':' + log", "2:5!:f"),
        ("function* g3() { try { yield 1; } catch (e) { log.push('c' + e); yield 3; } finally { log.push('f3'); } } \
          var it = g3(); it.next(); step(it.throw('x')) + ':' + step(it.next()) + ':' + log", "3:undefined!:cx,f3"),
        ("function* g4() { try { yield 1; } finally { return 7; } } var it = g4(); it.next(); step(it.return(5))", "7!"),
        ("function* g5() { try { yield 1; } finally { throw new Error('g5'); } } var it = g5(); it.next(); \
          try { it.return(5); } catch (e) { log.push(e.message); } step(it.next()) + ':' + log", "undefined!:g5"),
        ("function* g6() { for (const x of iter(3)) { try { yield x; } finally { log.push('g6f' + x); } } } \
          var it = g6(); it.next(); it.next(); step(it.return(0)) + ':' + log", "0!:g6f0,g6f1,close"),
        ("function* g6() { for (const x of iter(3)) { try { yield x; } finally { log.push('g6f' + x); } } } \
          var it = g6(); it.next(); try { it.throw(new Error('z')); } catch (e) { log.push(e.message); } log.join()", "g6f0,close,z"),
        ("function* g1() { try { try { yield 1; yield 2; } finally { log.push('i'); } } finally { log.push('o'); } } \
          function* g7() { try { yield* g1(); } finally { log.push('g7'); } } var it = g7(); it.next(); step(it.return(4)) + ':' + log", "4!:i,o,g7"),
        ("function* g8() { using r = res('gr'); try { yield 1; yield 2; } finally { log.push('gf'); } } \
          var it = g8(); it.next(); step(it.return(5)) + ':' + log", "5!:gf,gr"),
        ("function* g9() { try { yield 1; } finally { log.push('never'); } } var it = g9(); step(it.return(3)) + ':' + step(it.next()) + ':' + log",
            "3!:undefined!:"),
        ("function* g10() { var x = yield 1; try { x = yield x + 1; } finally { log.push('x' + x); } return x * 2; } \
          var it = g10(); [step(it.next()), step(it.next(4)), step(it.next(6))].join() + ':' + log", "1,5,12!:x6"),
    ];
    for (src, expected) in cases {
        let mut rt = JsRuntime::new();
        assert_eq!(show(&mut rt, &format!("{prelude}{src}")), *expected, "{src}");
    }
}

#[test]
fn reg_w2_leaf_bodies_match_framed_calls() {
    let leaves = [
        "function f() {}",
        "function f() { return true; }",
        "function f() { return false; }",
        "function f(a, b) { return b; }",
        "function f(a, b) { if (a < b) return a; return side(); }",
        "function f(o) { return o.length; }",
        "function f(o) { return o.n; }",
        "function f(a) { return typeof a === 'number'; }",
        "var o = { f() { return this.n; } };",
        "var o = { f() { return this.child.value; } };",
        "var o = { f(i) { return this.v[i]; } };",
        "var o = { f() { return this.child.get(); } };",
        "var o = { f(x) { return this.child.at(x); } };",
        "function f(a) { return a + 1; }",
        "function f(a) { return a - 300; }",
        "function f(a, b) { return a * b; }",
        "function f(p) { return this.x * p.x + this.y * p.y; }",
        "function f(a, b) { return (a + b) | 0; }",
    ];
    for src in leaves {
        let code = compile_first_fn(src);
        assert_ne!(code.flags & FN_LEAF, 0, "{src}");
        let framed = compile_first_fn(&src.replacen("{}", "{ }", 1).replacen(") {", ") { void [];", 1));
        assert_eq!(framed.flags & FN_LEAF, 0, "{src}");
    }
    let src = r#"
        function nop() { /*P*/ }
        function yes() { /*P*/ return true; }
        function second(a, b) { /*P*/ return b; }
        function size(o) { /*P*/ return o.length; }
        function field(o) { /*P*/ return o.n; }
        function inc(a) { /*P*/ return a + 1; }
        function far(a) { /*P*/ return a - 300; }
        function mul(a, b) { /*P*/ return a * b; }
        function div(a, b) { /*P*/ return a / b; }
        function int(a, b) { /*P*/ return (a + b) | 0; }
        var calls = 0;
        var child = { value: 5, v: [7, 8], get() { /*P*/ return this.value; }, at(i) { /*P*/ return this.v[i]; } };
        var o = {
            n: 1, v: [2, 3], child: child,
            self() { /*P*/ return this.n; },
            nested() { /*P*/ return this.child.value; },
            at(i) { /*P*/ return this.v[i]; },
            fwd() { /*P*/ return this.child.get(); },
            fwdArg(x) { /*P*/ return this.child.at(x); },
        };
        var counted = { valueOf() { calls++; return 4; } };
        var out = [];
        for (var i = 0; i < 30; i++) {
            out[0] = [nop(), yes(), second(1), second(1, 2, 3), field(o), field('ab'), inc(i), far(i), mul(i, 2), div(i, 4),
                int(i, 0.5), o.self(), o.nested(), o.at(i & 1), o.fwd(), o.fwdArg(i & 1)].join();
        }
        out.push(inc('a'), inc(true), far(undefined), mul('3', '4'), div(1, 0), int(2147483647, 1), inc(counted), mul(counted, counted), calls);
        try { inc(Symbol()); } catch (e) { out.push(e.constructor.name); }
        try { mul(1n, 1); } catch (e) { out.push(e.constructor.name); }
        out.push(typeof new inc(1), o.self.call({ n: 'c' }), o.fwd.call({ child: { get() { return 'g'; } } }));
        child.get = function () { return 'swapped'; };
        out.push(o.fwd(), o.fwdArg(0));
        Object.defineProperty(o, 'n', { get() { calls++; return 9; } });
        out.push(o.self(), field(o), calls);
        o.v = new Proxy([4], { get(t, k) { calls++; return k === '0' ? 'p' : t[k]; } });
        out.push(o.at(0), calls);
        var items = [1, 2];
        out.push(size(items), size(items));
        items.length = 4294967295;
        out.push(size(items), size('abc'), size({ length: 4 }), size({ get length() { return ++calls; } }));
        out.join()
    "#;
    let mut results = Vec::new();
    for prefix in ["", "void [];"] {
        let mut rt = JsRuntime::new();
        results.push(show(&mut rt, &src.replace("/*P*/", prefix)));
    }
    assert_eq!(results[0], results[1]);
    assert_eq!(
        results[0],
        ",true,,2,1,,30,-271,58,7.25,29,1,5,3,5,8,a1,2,NaN,12,Infinity,-2147483648,5,16,3,TypeError,TypeError,object,c,g,swapped,7,9,9,5,p,6,2,2,4294967295,3,4,7"
    );
}

#[test]
fn reg_w2_leaf_reads_overwritten_parameters() {
    check(&[(r#"
        var a = [11, 22];
        a["11,22"] = 33;
        a.id = function (x) { return x; };
        var o = {
            v: a,
            at(k) { k = this.v; return k[k]; },
            pass(k) { k = this.v; return k.id(k); }
        };
        var out = [];
        for (var i = 0; i < 10; i++) out[i] = o.at(0) === 33 && o.pass(0) === a;
        out.every(Boolean)
    "#, "true")]);
}

#[test]
fn reg_w2_frames_root_only_live_registers() {
    // Every safepoint collects: call windows, returns into registers, tail
    // calls, generators and unwinding keep their values rooted.
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    let out = show(&mut rt, r#"
        function mk(n) { var a = []; for (var i = 0; i < n; i++) a.push({ i: i, s: 'x' + i }); return a; }
        function deep(n) { if (n == 0) return mk(2); var r = deep(n - 1); return [r, mk(1)]; }
        function tail(n, acc) { 'use strict'; if (n == 0) return acc; return tail(n - 1, { prev: acc, n: n }); }
        function* gen() { var held = mk(2); try { yield held[0]; yield held[1]; } finally { held.push({ i: 9, s: 'z' }); } }
        function thrower(o) { throw { o: o, m: mk(1) }; }
        function Box(v) { this.v = mk(v); }
        var t = tail(20, null), depth = 0;
        while (t) { depth += t.n; t = t.prev; }
        var d = deep(5), it = gen(), g = it.next().value.s + it.next().value.s;
        it.return();
        var caught;
        try { thrower({ k: 'kept' }); } catch (e) { caught = e.o.k + e.m[0].s; }
        var b = new Box(3), spread = Math.max(...mk(4).map(x => x.i));
        [depth, d[1][0].s, d[0][0][0][0][0][1].s, g, caught, b.v[2].s, spread].join()
    "#);
    assert_eq!(out, "210,x0,x1,x0x1,keptx0,x2,3");
    rt.set_stress_gc(false);

    // A callee's registers and call windows die when it returns.
    show(&mut rt, "function fill(n) { var a = [], b, c; for (var i = 0; i < n; i++) a.push({ i: i }); b = a; c = [a]; return a.length; } fill(1)");
    rt.collect_garbage(None);
    let base = rt.heap_stats().objects;
    assert_eq!(show(&mut rt, "function outer() { var t = fill(3000); var u = [t]; return u[0] + fill(1); } outer()"), "3001");
    rt.collect_garbage(None);
    let after = rt.heap_stats().objects;
    assert!(after < base + 100, "{base} objects before, {after} after");
}

#[test]
fn method_lookup_keeps_receiver_and_exception_order() {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    let src = r#"
        const log = [];
        const obj = {
            get f() {
                log.push("lookup");
                if (log.length == 7) throw "before";
                return function (x) {
                    log.push(this === obj);
                    if (x == 1) throw "after";
                };
            },
            run() { this.f(); }
        };
        function arg() { log.push("arg"); return 1; }
        obj.run();
        try { obj.f(arg()); } catch (e) { log.push(e); }
        try { obj.f(); } catch (e) { log.push(e); }
        log.join()
    "#;
    assert_eq!(show(&mut rt, src), "lookup,true,lookup,arg,true,after,lookup,before");
}

#[test]
fn bitwise_immediates_keep_coercions_and_signedness() {
    check(&[
        ("function f(x) { return [x << 3, x >> 3, x >>> 3, x & 3, x | 3, x ^ 3].join(); } f(-5.5)",
            "-40,-1,536870911,3,-5,-8"),
        ("function f(x) { return (x << 1) + (x >>> 0); } var n=0; f({ valueOf() {return ++n} }) + ':' + n", "4:2"),
        ("function f(x) { try { return x ^ 7 } catch (e) { return e.name; } } f(2n)", "TypeError"),
        ("function f(x, y) { return [x >> y, x << y, x >>> y, x | y, x & y, x ^ y].join(); } f(-5, 35)",
            "-1,-40,536870911,-5,35,-40"),
    ]);
}

#[test]
fn accumulation_preserves_rounding_coercion_and_exception_order() {
    check(&[
        ("function f(a,b,c) { return a*b+c; } f(1+2**-27,1-2**-27,-1)", "0"),
        ("function f(a,b,c) { return 1/(a*b+c); } f(-1,0,-0)", "-Infinity"),
        ("function f(a,b,c) { return a*b+c; } f(2147483647,2,1)", "4294967295"),
        ("function f(a,b,c) { return a*b+c; } f(2n,3n,4n)", "10"),
        ("function f(x) { return (x << 1) + 'x'; } f(3)", "6x"),
        ("function f(a,i) { try { return a[i++] + 1; } catch(e) { return i+':'+e; } } \
            f([{ valueOf() { throw 'value' } }], 0)", "1:value"),
    ]);
}

#[test]
fn dense_loop_handles_aliases_holes_and_mid_iteration_coercion() {
    check(&[
        ("function f(a,b) {for(let i=1;i<5;++i) b[i]=a[i-1]+1; return b.join();} \
            let a=[1,0,0,0,0]; f(a,a)", "1,2,3,4,5"),
        ("function f(a,b) {let j=0; for(let i=4;--i>=0;) b[j++]=a[i]*2; return b.join();} \
            f([2,4,6,8],[0,0,0,0])", "16,12,8,4"),
        ("let n=0,a=[0,1,,3],b=[1,2,3,4]; Object.setPrototypeOf(a,{get 2(){++n;return 30}}); \
            function f(){for(let i=0;i<4;i++) b[i]=a[i]+1;} f(); b.join()+':'+n", "1,2,31,4:1"),
        ("let n=0; function f(a,b){for(let i=0;i<4;i++) b[i]=a[i]+b[i]; return b.join();} \
            f([1,2,{valueOf(){++n;return 8}},4],[1,2,3,4])+':'+n", "2,4,11,8:1"),
        ("function f(a,b){for(let i=0;i<3;i++) b[i]=a[i]*-1; return 1/b[1];} f([1,0,4],[1,2,3])", "-Infinity"),
    ]);
}

#[test]
fn dense_words_recover_postincrements_and_committed_stores() {
    check(&[
        (r#"
            function scale(src, dst, n) {
                let j=0, sum=0, last, v;
                for (let i=0; i<n; i++) {
                    v=src[i];
                    last=dst[j++];
                    dst[i]=v*last;
                    sum=sum+(last&7);
                }
                return [j,sum,last,1/dst[1],dst.join()].join('|');
            }
            let calls=0, x={valueOf(){calls++; return 6}}, a=[1,2,3];
            scale([3,-1,2147483647,x,5], [2,0,3,4,5], 5)+':'+calls+':'+scale(a,a,3)
        "#, "5|14|5|-Infinity|6,0,6442450941,24,25:1:3|6|3|0.25|1,4,9"),
        (r#"
            function visit(a,b) {
                let s=0, j=0, x;
                try {
                    for (let i=0; i<5; i++) {
                        x=a[i];
                        b[j++]=x;
                        s=s+(x>>1);
                    }
                } catch (e) { return [j,s,b[1],b[2]===a[2],e].join(); }
            }
            visit([5,7,{valueOf(){throw 'stop'}},9,10],[0,0,0,0,0])
        "#, "3,5,7,true,stop"),
    ]);
}

#[test]
fn dense_scans_observe_prior_stores_and_the_final_index() {
    check(&[(r#"
        function scan(src,dst,n) {
            let j=1, sum=1, x;
            try {
                for (let i=0; i<n; i++) {
                    x=src[i];
                    dst[j++]=sum=(x+sum)*2;
                }
            } catch (e) { return [e,j,sum,dst.join()].join('|'); }
            return [j,sum,dst.join()].join('|');
        }
        let a=[3,0,0,0,0,0];
        scan(a,a,5)+':'+scan([1,2,3,4,{valueOf(){throw 'stop'}}],[0,0,0,0,0,0],5)
    "#, "6|2048|3,8,32,128,512,2048:stop|6|68|0,4,12,30,68,0")]);
}

#[test]
fn dense_branches_keep_skipped_values_and_published_writes() {
    check(&[
        (r#"
            function make(scale, offset) {
                return function(a,b,c,d,n) {
                    let x, last=9;
                    try {
                        for (let i=0; i<n; i++) {
                            x=a[i];
                            if (x>0) last=b[i];
                            c[i]=x*scale+last;
                            d[i]=c[i]+offset;
                        }
                    } catch (e) { return [e,x,last,c.join(),d.join()].join('|'); }
                    return [last,c.join(),d.join()].join('|');
                };
            }
            let run=make(2,3), a=[1,-1,2,-2,3], b=[2,4,8,16,32];
            let first=run(a,b,a,b,5);
            let c=[0,0,0,0], d=[1,1,1,1];
            Object.defineProperty(d,2,{get(){return 7},set(x){throw x}});
            first+':'+run([2,0,4,1],[4,2,9,3],c,d,4)
        "#, "32|4,0,12,4,38|7,3,15,7,41:20|4|9|8,4,17,0|11,7,7,1"),
        (r#"
            function copy(a,b,c) {
                let x, last=2;
                for (let i=0; i<6; i++) {
                    x=a[i];
                    if (x<1) last=b[i];
                    c[i]=last+(x|0);
                }
                return c.join();
            }
            let calls=0, b=[8,9,10,11,12,13];
            Object.defineProperty(b,3,{get(){calls++;return 50}});
            copy([-0,2.25,NaN,-1.5,4294967297,Infinity],b,[0,0,0,0,0,0])+':'+calls
        "#, "8,10,8,49,51,50:1"),
    ]);
}

#[test]
fn dense_countdown_restores_first_body_exits_and_counter_overflow() {
    check(&[
        (r#"
            function down(a,b,n) {
                let j=0, last=9, x=0;
                try {
                    while (--n>=0) {
                        x=a[n];
                        if (x>0) last=b[n];
                        b[j++]=x+last;
                    }
                } catch(e) { return [n,j,last,x,e].join(); }
                return [n,j,last,x,b.join()].join('|');
            }
            let a=[2,-5], b=[3,3], c=[-1,2,-3,4,-5];
            Object.defineProperty(b,0,{set(v){ throw v }});
            let write=down(a,b,2);
            Object.defineProperty(a,1,{get(){ throw 7 }});
            write+':'+down(a,b,2)+':'+down(c,c,5)
        "#, "1,1,9,-5,4:1,0,9,0,7:-1|5|4|4|4,8,1,16,8"),
        (r#"
            function down(a,b,n) {
                let j=0;
                while (--n>=0) {
                    n=a[n];
                    b[j++]=n>>1;
                }
                return [n,j,b.join()].join('|');
            }
            down([-2147483648,1,2,3,4],[0,0,0,0,0],5)
        "#, "-2147483649|5|2,1,1,0,-1073741824"),
    ]);
}

#[test]
fn dense_countdown_charges_only_taken_edges() {
    use makepad_js::{JsBudget, JsException, JsValue};
    // Both loops run 4097 bodies. Only the while loop enters via a taken
    // decrement edge. The final decrement to -1 never spends fuel.
    for (head, fuel) in [("while (--n>=0)", 4098), ("for (--n; n>=0; --n)", 4097)] {
        let src = format!("function down(a,b,n) {{ {head} b[n]=a[n]+1; return n; }} \
            var a=Array(4097).fill(2), b=Array(4097).fill(0);");
        assert_eq!(count(&compile_first_fn(&src), Opcode::DecJmpBackGe0), 1);
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(&src, "down.js").unwrap();
        let f = rt.get_global("down").as_obj().unwrap();
        let args = [rt.get_global("a"), rt.get_global("b"), JsValue::from_i32(4097)];
        for available in [fuel-1, fuel] {
            rt.set_budget(JsBudget { ops_remaining: available, ..Default::default() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &args, None);
            assert_eq!(rt.last_ops_used(), available);
            rt.set_budget(JsBudget::default());
            if available < fuel {
                assert_eq!(value, Err(JsException::BudgetExceeded));
                assert_eq!(show(&mut rt, "b[0]+','+b[1]"), "0,3");
            } else {
                assert_eq!(value.unwrap().as_int(), Some(-1));
                assert_eq!(show(&mut rt, "b[0]"), "3");
            }
        }
    }
}

#[test]
fn dense_loop_stops_at_the_same_fuel_boundary_as_scalar_dispatch() {
    use makepad_js::{JsBudget, JsException};
    let src = r#"
        function run(a, b, k) {
            let sum=0;
            for (let i=0; i<20000; i++) {
                /*step*/
                /*extra*/
            }
        }
        run(a,b,0);
    "#;
    let run = |step: &str, extra: &str| {
        let mut rt = JsRuntime::new();
        // Lazy compilation also charges fuel by source length.
        rt.set_lazy_functions(false);
        rt.eval("var a=Array(20000).fill(1), b=Array(20000).fill(0)", "arrays.js").unwrap();
        rt.set_budget(JsBudget { ops_remaining: 8203, ..Default::default() });
        let program = src.replace("/*step*/", step).replace("/*extra*/", extra);
        assert_eq!(rt.eval(&program, "budget.js"), Err(JsException::BudgetExceeded));
        let used = rt.last_ops_used();
        rt.set_budget(JsBudget::default());
        let done = rt.eval("b[b.indexOf(0)-1]", "progress.js").unwrap().as_int().unwrap();
        assert!(done > 8000);
        (used, done)
    };
    for step in ["b[k] = a[k] + b[k];", "b[i] = sum = a[i] + sum;"] {
        assert_eq!(run(step, ""), run(step, "void [];"));
    }
}

#[test]
fn receiver_reads_follow_reentry_replacement_and_throw() {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    let src = r#"
        const proto = {
            read(n) {
                const before = this.a + this.b;
                this.a = n;
                try {
                    const value = this.next;
                    return [before, value, this.a, this.b, this.done()].join();
                } catch (e) {
                    return [e, this.a, this.b, this.done()].join();
                }
            },
            done() { return this.a - this.b; },
            get next() {
                this.b = this.a * 2;
                if (this.b === 8) throw 'stop';
                Object.defineProperty(this, 'next', {value: 20});
                this.done = function() { return this.b - this.a; };
                return this.a + 1;
            }
        };
        let x = Object.create(proto), y = Object.create(proto);
        x.a = y.a = 1;
        x.b = y.b = 2;
        [x.read(3), y.read(4), x.read(5), y.read(6)].join('|')
    "#;
    assert_eq!(show(&mut rt, src), "3,4,3,6,3|stop,4,8,-4|9,20,5,6,1|12,7,6,12,6");
}

#[test]
fn dense_arithmetic_restarts_at_the_first_unsupported_operand() {
    check(&[
        (r#"
            function transform(a, b) {
                for (let i=0; i<5; i++) {
                    let x = a[i] * -1;
                    b[i] = x + (i & 0);
                }
                return b.join();
            }
            let calls = 0;
            let convert = { valueOf() { calls++; return 11; } };
            transform([1,0,-2147483648,convert,-9], [0,0,0,0,0]) + ':' + calls
        "#, "-1,0,2147483648,-11,9:1"),
        (r#"
            function transform(a, b) {
                for (let i=0; i<6; i++) b[i] = a[i] * -1;
                return [b[1], 1/b[2], b[3], b[4], 1/b[5]].join();
            }
            transform([2,-2147483648,0,NaN,Infinity,-0], [1,1,1,1,1,1])
        "#, "2147483648,-Infinity,NaN,-Infinity,Infinity"),
    ]);
}

#[test]
fn chained_method_miss_keeps_the_loaded_base() {
    check(&[
        (r#"
            let old = { value:3, read(){ return this.value; } };
            let root = { child:old }, calls = 0;
            function run(o) { return o.child.read(); }
            run(root);
            Object.defineProperty(old, 'read', {get() {
                calls++;
                root.child = { value:7, read(){ return this.value; } };
                return function(){ return this.value + 1; };
            }});
            [run(root), run(root), calls].join()
        "#, "4,7,1"),
        (r#"
            let calls = 0, root = { child: { read() { return 1; } } };
            function run(o) { try { return o.child.read(); } catch(e) { return e; } }
            run(root);
            root.child.read = function() { calls++; throw 42; };
            [run(root), calls].join()
        "#, "42,1"),
    ]);
}

#[test]
fn guarded_returns_preserve_coercion_and_the_untaken_body() {
    let source = r#"
        function less(a, b) { /*P*/ if (a < b) return a; calls++; return b; }
        function maybe(a, b) { /*P*/ if (a == b) return a; calls++; return b; }
        function guard(a, b) { /*P*/ if (!a) return b; calls++; return a; }
        var calls = 0, counted = { valueOf() { calls++; return 4; } };
        var out = [less(0, 4), less(4, 3), less(NaN, -7), 1 / less(-0, 1), less("2", "11"),
            less(counted, 3), less(42n, 43n), guard(), guard("", 12), guard(1), maybe(null) === null,
            1 / maybe(-0, 0), typeof maybe("0", 0), maybe(counted, 4) === counted, calls];
        try { less(Symbol(), 1); } catch (e) { out.push(e.constructor.name); }
        out.join()
    "#;
    for prefix in ["", "void [];"] {
        let mut rt = JsRuntime::new();
        assert_eq!(
            show(&mut rt, &source.replace("/*P*/", prefix)),
            "0,3,-7,-Infinity,11,3,42,,12,1,true,-Infinity,string,true,7,TypeError"
        );
    }
}

#[test]
fn typeof_leaves_use_the_current_realm_and_exact_string_comparison() {
    check(&[(r#"
        function numeric(v) { return typeof v === "number" }
        function callable(v) { return "function" == typeof v }
        function present(v) { return typeof v != "undefined" }
        var fake = { valueOf() { throw 1 } };
        [numeric(NaN), numeric(0n), callable(class {}), callable(fake),
         present(null), present(), numeric(Symbol()), new numeric(2) instanceof numeric].join()
    "#, "true,false,true,false,true,false,false,true")]);
}

#[test]
fn arithmetic_fields_keep_their_evaluation_order() {
    check(&[(r#"
        function distance(p) { return (this.x - p.x) / (this.y + p.y) }
        var a = {x: 19, y: 1, distance}, b = {x: 7, y: 2};
        var out = [a.distance(b), a.distance(b), a.distance(a)];
        b.x = "4";
        out.push(a.distance(b));
        b.x = {valueOf() { a.y = -2; return 10 }};
        out.push(a.distance(b));
        var log = "";
        Object.defineProperty(b, "x", {get() { log += "x"; return 25 }});
        Object.defineProperty(a, "y", {get() { log += "y"; return -2 }});
        out.push(a.distance(b), log);
        out.join()
    "#, "4,4,0,5,Infinity,-Infinity,xy")]);
}

#[test]
fn leaf_stores_check_the_final_descriptor_and_keep_the_barrier() {
    check(&[(r#"
        var bits = 1, hits = 0;
        function update() { this.x |= bits }
        function put(v) { "use strict"; this.x = v }
        var a = {x: 2, put, update};
        a.update(); a.update(); a.update();
        var out = [a.x];
        a.put([4]); a.put([5]); a.put([6]);
        out.push(a.x[0]);
        Object.defineProperty(a, "x", {get() { hits++; return 16 }, set(v) { hits++; out.push(v) }});
        a.update(); a.put(9);
        bits = {valueOf() { hits++; return 4 }};
        a.update();
        out.push(hits);
        var b = Object.freeze({x: 0, put});
        try { b.put(8) } catch (e) { out.push(e.constructor.name) }
        out.push(b.x);
        out.join()
    "#, "3,6,17,9,20,6,TypeError,0")]);
}

#[test]
fn short_method_chains_resolve_each_call_and_commit_once() {
    check(&[(r#"
        const log = [];
        const record = {
            dest: {key: 1}, src: {key: 2},
            target() { return this.dest },
            source() { return this.src },
            move() { this.target().key = this.source().key },
            read() { return this.source().key }
        };
        for (let i=0; i<10; i++) { record.src.key++; record.move() }
        log.push(record.dest.key, record.read());
        record.source = function() { log.push("call"); return {key: 8} };
        record.move(); log.push(record.dest.key);
        Object.defineProperty(record.dest, "key", {set(x) { log.push("set", x) }});
        record.move();
        record.source = function() { log.push("throw"); throw 42 };
        try { record.move() } catch (e) { log.push(e) }
        record.source = function() { return this.read() };
        try { record.read() } catch (e) { log.push(e.name) }
        log.join()
    "#, "12,12,call,8,call,set,8,throw,42,RangeError")]);
}

#[test]
fn argument_reads_materialize_every_alias_before_an_inherited_getter() {
    let read = r#"
        function read(x, k) {
            var a = arguments, b = a;
            var n = a.length, before = b[0], hit = arguments[k];
            return n + ":" + before + ":" + hit + ":" + b.length + ":" + a[0] + ":" + x;
        }
    "#;
    assert_eq!(compile_first_fn(read).argument_aliases().unwrap().count_ones(), 3);
    let source = r#"
        var saved, log = "";
        Object.defineProperty(Object.prototype, 8, {configurable: true, get() {
            log += "g";
            saved = this;
            this[0] = 9;
            this.length = 5;
            return read(2, 0);
        }});
        var key = { toString() { log += "k"; return "8"; } };
        var value = read(3, key);
        delete Object.prototype[8];
        value + "/" + log + "/" + saved[0];
    "#;
    for (directive, param) in [("", 9), ("'use strict';", 3)] {
        let mut rt = JsRuntime::new();
        rt.set_stress_gc(true);
        let src = format!("{directive}{read}{source}");
        assert_eq!(show(&mut rt, &src), format!("2:3:2:2:2:2:2:2:5:9:{param}/kg/9"));
    }
}

#[test]
fn guarded_stores_observe_open_and_closed_mapped_arguments() {
    let source = r#"
        var log = [];
        function put(v) { /*body*/ this[0] = v; }
        var warm = {0: null, put};
        warm.put({n:1}); warm.put({n:2});
        function capture(x) {
            var a = arguments;
            a.put = put;
            a.put({n:3});
            log.push(x.n);
            return {a, read: () => x.n};
        }
        var cell = capture({n:0});
        cell.a.put({n:4});
        log.push(cell.read());
        Object.defineProperty(cell.a, 0, {
            configurable: true,
            set(v) {
                log.push("set", v.n, this === cell.a);
                Object.defineProperty(this, 0, {value: {n:6}, writable:true});
            }
        });
        cell.a.put({n:5});
        log.push(cell.a[0].n, cell.read());
        cell.a.put({n:7});
        log.push(cell.a[0].n, cell.read());
        function fallback() {
            var a = early.arguments;
            return a.length * 100 + a[1] * 10 + a[2];
        }
        function early(x, y) { /*body*/ if (x < y) return x; return fallback(); }
        log.push(early(-1, 4, 8), early(5, 4, 8));
        log.join()
    "#;
    for prefix in ["", "void [];"] {
        for stress in [false, true] {
            let mut rt = JsRuntime::new();
            rt.set_stress_gc(stress);
            assert_eq!(show(&mut rt, &source.replace("/*body*/", prefix)), "3,4,set,5,true,6,4,7,4,-1,348");
        }
    }
}

#[test]
fn projected_writes_and_guard_misses_spend_exactly_the_framed_fuel() {
    use makepad_js::{JsBudget, JsException};
    let setup = r#"
        var hits = 0, record = {
            dest: {x: 0}, src: {x: 2},
            left() { /*body*/ return this.dest },
            right() { /*body*/ return this.src },
            move() { /*body*/ this.left().x = this.right().x }
        };
        function run() { record.move(); return record.dest.x; }
        run(); run(); run();
        record.src.x = 9;
    "#;
    let setter = r#"
        Object.defineProperty(record.dest, "x", {
            configurable:true,
            set(v) {
                ++hits;
                Object.defineProperty(this, "x", {value:v + 1, writable:true});
            }
        });
    "#;
    let run = |prefix: &str, change: bool, fuel: u64| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(&setup.replace("/*body*/", prefix), "warm.js").unwrap();
        if change { rt.eval(setter, "setter.js").unwrap(); }
        rt.set_budget(JsBudget { ops_remaining: fuel, ..Default::default() });
        let result = match rt.eval("run()", "limit.js") {
            Err(JsException::BudgetExceeded) => None,
            Ok(v) => Some(v.as_int().unwrap()),
            Err(e) => panic!("unexpected failure {e:?}"),
        };
        let used = rt.last_ops_used();
        rt.set_budget(JsBudget::default());
        let state = show(&mut rt, "[hits, record.dest.x].join()");
        (result, used, state)
    };
    for changed in [false, true] {
        let (expected, used, state) = run("void [];", changed, 100);
        assert_eq!(expected, Some(if changed { 10 } else { 9 }));
        assert_eq!(state, if changed { "1,10" } else { "0,9" });
        for fuel in [used - 1, used, used + 1, 4096, 4097, 4101] {
            assert_eq!(run("", changed, fuel), run("void [];", changed, fuel), "changed {changed}, fuel {fuel}");
        }
    }
}

#[test]
fn nested_window_returns_preserve_the_callers_locals_and_captured_arguments() {
    use makepad_js::{JsBudget, JsException};
    let run = |stress, fuel| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var held = [];
            function Pair(x, y) {
                let args = arguments;
                held.push(() => [x, args[0], args.length].join(":"));
                this.total = x + y;
                ++x;
                if (x < 0) throw args[2];
                return x;
            }
            function pair(x) { return new Pair(x, x + 1, x).total }
            function hop(x) { let saved = x * 10; return saved + pair(x) }
            function sum() {
                let total = 0;
                for (let n = 1; n <= 4; ++n) {
                    try { total += hop(n === 3 ? -n : n) }
                    catch (e) { total += e }
                }
                return total;
            }
        "#, "calls.js").unwrap();
        rt.set_stress_gc(stress);
        rt.set_budget(JsBudget { ops_remaining: fuel, ..Default::default() });
        let result = match rt.eval("sum()", "sum.js") {
            Ok(v) => Some(v.as_number().unwrap()),
            Err(JsException::BudgetExceeded) => None,
            Err(e) => panic!("unexpected failure {e:?}"),
        };
        let used = rt.last_ops_used();
        rt.set_budget(JsBudget::default());
        let captures = show(&mut rt, "held.map(f => f()).join('|')");
        (result, used, captures)
    };
    // A collection on every entry forces the dispatcher to visit each frame.
    let (result, used, captures) = run(true, 1000);
    assert_eq!(result, Some(84.0));
    assert_eq!(captures, "2:2:3|3:3:3|-2:-2:3|5:5:3");
    for fuel in [4, 8, used - 1, used, used + 1, 4096, 4097, 4101] {
        assert_eq!(run(false, fuel), run(true, fuel), "fuel {fuel}");
    }
}
