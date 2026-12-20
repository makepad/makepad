//! Unit tests for the spec runner, using synthetic inline fixtures only.

use super::lexer::{self, Atom, Sexpr};
use super::num;
use super::script::{run_script, Status};
use super::values::{self, Expect, FPat};
use super::{wat_to_wasm, WatError};
use crate::{compile, compile_fault, CompileFault, Val, WasmLimits};

/// Runs a script and returns (line, kind, status, reason + detail) per check.
fn run(src: &str) -> Vec<(u32, &'static str, Status, String)> {
    let out = run_script(src.as_bytes());
    assert!(out.fatal.is_none(), "script must lex: {:?}", out.fatal);
    out.checks.into_iter().map(|c| (c.line, c.kind, c.status, format!("{} {}", c.reason, c.detail))).collect()
}

fn assert_all(src: &str, want: Status, expected_count: usize) {
    let checks = run(src);
    assert_eq!(checks.len(), expected_count, "check count: {checks:#?}");
    for (line, kind, status, why) in &checks {
        assert_eq!(*status, want, "line {line} {kind}: {why}");
    }
}

#[test]
fn lexer_and_literals() {
    let items = lexer::read(b"(a (; nested (; c ;) ;) $x $\"x y\" \"s\\41\\u{263a}\\n\\t\\\"\\\\\" ;; c\r 0x1_0 (@ann x (y)) (b))").unwrap();
    let Sexpr::List(list, _) = &items[0] else { panic!("list") };
    let atoms: Vec<&Atom> = list.iter().filter_map(|s| match s { Sexpr::Atom(a, _) => Some(a), _ => None }).collect();
    assert_eq!(atoms, [&Atom::Word("a".into()), &Atom::Id("x".into()), &Atom::Id("x y".into()),
        &Atom::Str("sA\u{263a}\n\t\"\\".as_bytes().to_vec()), &Atom::Word("0x1_0".into())], "tokens and escapes");
    assert_eq!(list.last().and_then(Sexpr::head), Some("b"), "annotation skipped, comment ended at CR");
    assert_eq!(lexer::read(b"(a\n(b))").unwrap()[0].list().unwrap()[1].line(), 2, "line numbers");
    for bad in [&b"(\"open"[..], b"(; open", b"(a \x01)", b"(\"\\q\")", b"(@)", b"(@\"\")", b"(a))", b"((a)", b"(\xff)"] {
        assert!(matches!(lexer::read(bad), Err(WatError::Malformed(_))), "malformed: {:?}", String::from_utf8_lossy(bad));
    }
    assert!(lexer::read(b"(@a (@) (@ x) \"(\")").unwrap().is_empty(), "annotation contents only need to lex");

    assert_eq!(num::parse_int("0xffff_ffff", 32), Some(0xffff_ffff), "unsigned hex");
    assert_eq!(num::parse_int("-0x8000_0000", 32), Some(0x8000_0000), "signed minimum");
    assert_eq!(num::parse_int("-1", 64), Some(u64::MAX), "negative i64");
    for bad in ["4294967296", "-2147483649", "1__0", "_1", "1_", "0x", "", "1a"] {
        assert_eq!(num::parse_int(bad, 32), None, "rejects {bad:?}");
    }
    assert_eq!(num::parse_f32("0x1p-149"), Some(1), "smallest subnormal");
    assert_eq!(num::parse_f32("0x1.fffffep127"), Some(0x7f7f_ffff), "largest finite");
    assert_eq!(num::parse_f32("0x1.ffffffp127"), None, "rounds to infinity");
    assert_eq!(num::parse_f32("0x1.000001p0"), Some(0x3f80_0000), "tie rounds to even");
    assert_eq!(num::parse_f32("0x1.000001000000000001p0"), Some(0x3f80_0001), "sticky digits break the tie");
    assert_eq!(num::parse_f32("0x1.8p1"), Some(3.0f32.to_bits()), "hex fraction and exponent");
    assert_eq!(num::parse_f32("0x0pA"), None, "hex float exponent is decimal");
    assert_eq!(num::parse_f32("3.4028235e38"), Some(0x7f7f_ffff), "decimal max");
    assert_eq!(num::parse_f32("1e39"), None, "decimal overflow");
    assert_eq!(num::parse_f32("1.e1"), Some(10.0f32.to_bits()), "empty fraction");
    assert_eq!(num::parse_f64("0.1"), Some(0.1f64.to_bits()), "decimal f64");
    assert_eq!(num::parse_f64("1_000.000_1"), Some(1000.0001f64.to_bits()), "separators");
    assert_eq!(num::parse_f64("-0x0p0"), Some(1 << 63), "negative zero");
    assert_eq!(num::parse_f32("nan:0x200000"), Some(0x7fa0_0000), "NaN payload");
    assert_eq!(num::parse_f32("-nan"), Some(0xffc0_0000), "negative canonical NaN");
    assert_eq!(num::parse_f32("-inf"), Some(0xff80_0000), "negative infinity");
    assert_eq!(num::parse_f32("nan:0x0"), None, "zero payload");
    assert_eq!(num::parse_f32("nan:0x800000"), None, "payload too wide");
}

#[test]
fn inline_exports_preserve_names_order_and_index_spaces() {
    let inline = wat_to_wasm(r#"
        (func $f (export "a") (export "b") (import "env" "f"))
        (table $t (export "t") 0 funcref) (memory $m (export "m") 1)
        (global $g (export "g") i32 (i32.const 0)) (tag $e (export "e"))
        (func (export "last") call $f)"#).unwrap();
    let explicit = wat_to_wasm(r#"
        (import "env" "f" (func $f)) (table 0 funcref) (memory 1)
        (global i32 (i32.const 0)) (tag) (func call $f)
        (export "a" (func 0)) (export "b" (func $f)) (export "t" (table 0))
        (export "m" (memory 0)) (export "g" (global 0)) (export "e" (tag 0))
        (export "last" (func 1))"#).unwrap();
    assert_eq!(inline, explicit);
}

#[test]
fn memory_immediates_default_to_access_width() {
    for (op, width, lane) in [
        ("i64.load8_s", 1, ""), ("i32.store16", 2, ""), ("f64.load", 8, ""),
        ("v128.load", 16, ""), ("v128.load16x4_s", 8, ""), ("v128.load32_zero", 4, ""),
        ("v128.load8_lane", 1, " 15"), ("v128.store64_lane", 8, " 1"),
    ] {
        let encode = |align: &str| wat_to_wasm(&format!("(memory 1) (func unreachable {op}{align}{lane})")).unwrap();
        assert_eq!(encode(""), encode(&format!(" align={width}")), "{op}");
    }
}

#[test]
fn wide_addresses_preserve_high_bits_and_check_limits() {
    assert_all(r#"
(module
  (memory $wide i64 1 0x1_0000_0000_0000) (memory $narrow 1)
  (table i64 1 0xffff_ffff_ffff_ffff funcref)
  (data (i64.const 2) "A")
  (func (export "copy") (result i32)
    (memory.copy $narrow $wide (i32.const 0) (i64.const 2) (i32.const 1))
    (i32.load8_u $narrow (i32.const 0)))
  (func (export "grow") (param i64) (result i64 i64 i64)
    (memory.grow (local.get 0)) (memory.size)
    (table.grow (ref.null func) (local.get 0)))
  (func (export "load") (param i64) (result i32) (i32.load offset=1 (local.get 0)))
  (func (export "vector") (result v128) (v128.load offset=0x1_0000_0000 (i64.const 0)))
  (func (export "get") (result funcref) (table.get (i64.const 0x1_0000_0000))))
(assert_return (invoke "copy") (i32.const 65))
(assert_return (invoke "grow" (i64.const 1)) (i64.const 1) (i64.const 2) (i64.const 1))
(assert_return (invoke "grow" (i64.const 0x1_0000_0000)) (i64.const -1) (i64.const 2) (i64.const -1))
(assert_trap (invoke "load" (i64.const -1)) "out of bounds memory access")
(assert_trap (invoke "vector") "out of bounds memory access")
(assert_trap (invoke "get") "out of bounds table access")
(assert_invalid (module (memory i64 0 0x1_0000_0000_0001)) "memory size")
(assert_invalid (module (memory i64 1) (data (i32.const 0) "x")) "type mismatch")
(assert_unlinkable (module (import "spectest" "table64" (table 1 funcref))) "incompatible import type")
"#, Status::Pass, 10);
}

#[test]
fn wat_encoder_bytes_and_errors() {
    let header = b"\0asm\x01\0\0\0".to_vec();
    assert_eq!(wat_to_wasm("(module)").unwrap(), header, "empty module");
    let mut f = header.clone();
    f.extend([1, 6, 1, 0x60, 1, 0x7f, 1, 0x7f, 3, 2, 1, 0, 7, 5, 1, 1, b'f', 0, 0, 10, 6, 1, 4, 0, 0x20, 0, 0x0b]);
    assert_eq!(wat_to_wasm("(module (func (export \"f\") (param i32) (result i32) local.get 0))").unwrap(), f, "function");

    let same = |a: &str, b: &str, what: &str| assert_eq!(wat_to_wasm(a).unwrap(), wat_to_wasm(b).unwrap(), "{what}");
    same("(func (result i32) (i32.add (i32.const 1) (i32.const 2)))", "(func (result i32) i32.const 1 i32.const 2 i32.add)", "folded = linear");
    same("(func (param i32) (result i32) (if (result i32) (local.get 0) (then (i32.const 1)) (else (i32.const 2))))",
        "(func (param i32) (result i32) local.get 0 if (result i32) i32.const 1 else i32.const 2 end)", "folded if");
    same("(func $f) (func (call $f))", "(func) (func (call 0))", "function names");
    same("(func (block $a (block $b (br $a))))", "(func (block (block (br 1))))", "label depth");

    // Implicit types reuse an equal explicit type and are appended in order otherwise.
    let bytes = wat_to_wasm("(type $t (func (param i32))) (func (param i32)) (func (type $t)) (func (result f64) (f64.const 0))").unwrap();
    assert_eq!(&bytes[8..19], &[1, 9, 2, 0x60, 1, 0x7f, 0, 0x60, 0, 1, 0x7c][..], "type section");
    assert_eq!(&bytes[19..25], &[3, 4, 3, 0, 0, 1][..], "function types");
    // A multi-value block reuses the function's own type index 0.
    let bytes = wat_to_wasm("(func (result i32 i32) (block (result i32 i32) (i32.const 1) (i32.const 2)))").unwrap();
    assert!(bytes.windows(2).any(|w| w == [0x02, 0x00]), "block type index");
    let bytes = wat_to_wasm("(memory 1) (func (drop (i32.load offset=8 align=2 (i32.const 0))))").unwrap();
    assert!(bytes.windows(3).any(|w| w == [0x28, 1, 8]), "memarg align log2 and offset");
    let bytes = wat_to_wasm("(table 2 funcref) (func $f) (elem (i32.const 0) $f)").unwrap();
    assert!(bytes.windows(9).any(|w| w == [9, 7, 1, 0, 0x41, 0, 0x0b, 1, 0]), "active element segment");
    let bytes = wat_to_wasm("(func (result v128) (i8x16.shuffle 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 (v128.const i32x4 1 2 3 4) (v128.const i64x2 -1 0)))").unwrap();
    assert!(bytes.windows(3).any(|w| w == [0xfd, 13, 0]), "shuffle encoding");
    for text in ["(memory (data \"hi\")) (func (export \"m\") (result i32) (memory.size))",
        "(table funcref (elem $f $f)) (func $f) (func (export \"t\") (result i32) (table.size))",
        "(import \"m\" \"g\" (global (mut i32))) (func (export \"g\") (result i32) (global.get 0))",
        "(func $f (export \"a\") (export \"b\") (result i32) (local $x i32) (local.tee $x (i32.const 3)))",
        "(memory 1) (data $d \"abc\") (func (memory.init $d (i32.const 0) (i32.const 0) (i32.const 3)) (data.drop $d))",
        "(func (result i32) (select (result i32) (i32.const 1) (i32.const 2) (i32.const 0)))"] {
        let bytes = wat_to_wasm(text).unwrap();
        assert!(compile(&bytes, WasmLimits::default()).is_ok(), "engine accepts encoding of {text}");
    }

    for bad in ["(func (br $missing))", "(func) (import \"m\" \"f\" (func))", "(type (func (param i32))) (func (type 0) (param i64))",
        "(func block $a end $b)", "(memory 1) (func (drop (i32.load align=3 (i32.const 0))))", "(func (i32.const 0x1_0000_0000) drop)",
        "(func (f32.const 0x0pA) drop)", "(elem)", "(func $f) (func $f)", "(func (export \"\\ff\"))", "(func (i32.const0))",
        "(func (local.get $nope))", "(func (type 2) (param i32))", "(func) (start 0) (start 0)"] {
        assert!(matches!(wat_to_wasm(bad), Err(WatError::Malformed(_))), "malformed: {bad} gave {:?}", wat_to_wasm(bad));
    }
    let groups = wat_to_wasm("(rec) (rec (type (func)))").unwrap();
    assert_eq!(&groups[8..], &[1, 8, 2, 0x4e, 0, 0x4e, 1, 0x60, 0, 0]);
    let packed = wat_to_wasm("(rec (type (struct (field (mut i8)))) (type (array i16)))").unwrap();
    assert_eq!(&packed[8..], &[1, 10, 1, 0x4e, 2, 0x5f, 1, 0x78, 1, 0x5e, 0x77, 0]);
    for (text, opcode) in [("(func (throw_ref))", &[0x0a][..]),
        ("(func (try_table (catch_all_ref 0)))", &[0x1f, 0x40, 1, 3, 0]),
        ("(func (drop (ref.i31 (i32.const 0))))", &[0xfb, 28])] {
        let bytes = wat_to_wasm(text).unwrap();
        assert!(bytes.windows(opcode.len()).any(|w| w == opcode), "encoding of {text}");
    }
}

#[test]
fn script_assertions_pass_when_the_engine_agrees() {
    let src = r#"
(module $M
  (import "spectest" "print_i32" (func $print (param i32)))
  (import "spectest" "global_i32" (global $g i32))
  (import "spectest" "memory" (memory 1))
  (import "spectest" "table" (table 10 funcref))
  (func (export "add") (param i32 i32) (result i32) (local.get 0) (local.get 1) (i32.add))
  (func (export "log") (param i32) (result i32) (call $print (local.get 0)) (local.get 0))
  (func (export "g") (result i32) (global.get $g))
  (func (export "div") (param i32 i32) (result i32) (i32.div_s (local.get 0) (local.get 1)))
  (func $rec (export "rec") (call $rec))
  (func (export "store") (param i32 i32) (i32.store (local.get 0) (local.get 1)))
  (func (export "load") (param i32) (result i32) (i32.load (local.get 0)))
  (global (export "answer") i32 (i32.const 42))
)
(register "M" $M)
(assert_return (invoke "add" (i32.const 2) (i32.const 3)) (i32.const 5))
(assert_return (invoke $M "log" (i32.const 7)) (i32.const 7))
(assert_return (invoke "g") (i32.const 666))
(assert_return (get "answer") (i32.const 42))
(invoke "store" (i32.const 0) (i32.const 0x12345678))
(assert_return (invoke "load" (i32.const 0)) (i32.const 0x12345678))
(assert_trap (invoke "div" (i32.const 1) (i32.const 0)) "integer divide by zero")
(assert_trap (invoke "load" (i32.const 65535)) "out of bounds memory access")
(assert_exhaustion (invoke "rec") "call stack exhausted")
(assert_invalid (module (func (result i32) (i64.const 0))) "type mismatch")
(assert_malformed (module quote "(func (i32.const 0x1_0000_0000))") "constant out of range")
(assert_malformed (module binary "\00asm\02\00\00\00") "unknown binary version")
(assert_unlinkable (module (import "M" "missing" (func))) "unknown import")
(assert_unlinkable (module (import "spectest" "print_i32" (func (param i64)))) "incompatible import type")
(assert_uninstantiable (module (func $start unreachable) (start $start)) "unreachable")
(assert_trap (module (memory 1) (data (i32.const 65536) "x")) "out of bounds memory access")
(module definition $D (func (export "five") (result i32) (i32.const 5)))
(module instance $I $D)
(assert_return (invoke $I "five") (i32.const 5))
(module (import "M" "add" (func $add (param i32 i32) (result i32)))
  (func (export "twice") (param i32) (result i32) (call $add (local.get 0) (local.get 0))))
(assert_return (invoke "twice" (i32.const 21)) (i32.const 42))
(assert_return (invoke $M "add" (i32.const 1) (i32.const 1)) (either (i32.const 3) (i32.const 2)))
"#;
    assert_all(src, Status::Pass, 23);
    let kinds: Vec<&str> = run(src).into_iter().map(|c| c.1).collect();
    for kind in ["module", "action", "assert_return", "assert_trap", "assert_exhaustion", "assert_invalid", "assert_malformed",
        "assert_malformed_text", "assert_unlinkable", "assert_uninstantiable"] {
        assert!(kinds.contains(&kind), "fixture covers {kind}");
    }
    assert_all("(func (export \"f\")) (memory 0)", Status::Pass, 1);
}

#[test]
fn script_assertions_fail_or_stay_unsupported_when_they_should() {
    let src = r#"
(module (func (export "one") (result i32) (i32.const 1)) (func (export "trap") unreachable) (func (export "nop")))
(assert_return (invoke "one") (i32.const 2))
(assert_return (invoke "one"))
(assert_trap (invoke "one") "unreachable")
(assert_trap (invoke "trap") "integer overflow")
(assert_exhaustion (invoke "nop") "call stack exhausted")
(assert_invalid (module (func)) "type mismatch")
(assert_malformed (module quote "(func)") "unexpected token")
(assert_malformed (module binary "\00asm\01\00\00\00") "bad")
(assert_unlinkable (module (import "spectest" "print" (func))) "unknown import")
(assert_uninstantiable (module (func)) "unreachable")
(assert_return (invoke "missing") (i32.const 0))
(assert_return (invoke "one") (i32.const 1) (i32.const 1))
"#;
    let checks = run(src);
    assert_eq!(checks.len(), 13, "{checks:#?}");
    assert_eq!(checks[0].2, Status::Pass, "the module itself instantiates");
    for (line, kind, status, why) in &checks[1..] {
        assert_eq!(*status, Status::Fail, "line {line} {kind} must fail: {why}");
    }
    let src = r#"
(module (type (struct)) (func (export "f")))
(assert_return (invoke "f"))
(assert_malformed (module quote "(type (array i8))") "unknown operator")
(assert_invalid (module (func (throw_ref))) "type mismatch")
(assert_exception (invoke "f"))
(thread $T (module))
"#;
    let checks = run(src);
    assert_eq!(checks.iter().map(|c| c.2).collect::<Vec<_>>(),
        [Status::Pass, Status::Pass, Status::Fail, Status::Pass, Status::Fail, Status::Unsupported], "{checks:#?}");
    let failed = run("(module (func (export \"f\") (result i32) (i64.const 0)))\n(assert_return (invoke \"f\") (i32.const 0))");
    assert!(failed.iter().all(|c| c.2 == Status::Fail), "an invalid module and its dependents fail: {failed:?}");
}

#[test]
fn nan_patterns_and_v128_lanes() {
    let module = r#"
(module
  (func (export "f32.div") (param f32 f32) (result f32) (f32.div (local.get 0) (local.get 1)))
  (func (export "f64.add") (param f64 f64) (result f64) (f64.add (local.get 0) (local.get 1)))
  (func (export "f32.id") (param f32) (result f32) (local.get 0))
  (func (export "v") (result v128) (v128.const i32x4 1 -1 0x7fffffff 0x8000_0000))
  (func (export "vf") (result v128) (f32x4.div (v128.const f32x4 0 1 -2 inf) (v128.const f32x4 0 2 0 inf)))
  (func (export "vd") (param v128) (result v128) (local.get 0))
)
"#;
    let pass = format!("{module}{}", r#"
(assert_return (invoke "f32.div" (f32.const 0) (f32.const 0)) (f32.const nan:canonical))
(assert_return (invoke "f32.div" (f32.const 0) (f32.const 0)) (f32.const nan:arithmetic))
(assert_return (invoke "f64.add" (f64.const nan) (f64.const 1)) (f64.const nan:arithmetic))
(assert_return (invoke "f32.id" (f32.const nan:0x200000)) (f32.const nan:0x200000))
(assert_return (invoke "f32.id" (f32.const -nan)) (f32.const -nan))
(assert_return (invoke "v") (v128.const i32x4 1 -1 0x7fffffff 0x80000000))
(assert_return (invoke "v") (v128.const i8x16 1 0 0 0 0xff 0xff 0xff 0xff 0xff 0xff 0xff 0x7f 0 0 0 0x80))
(assert_return (invoke "v") (v128.const i16x8 1 0 -1 -1 -1 0x7fff 0 0x8000))
(assert_return (invoke "v") (v128.const i64x2 0xffffffff00000001 0x800000007fffffff))
(assert_return (invoke "vf") (v128.const f32x4 nan:canonical 0.5 -inf nan:arithmetic))
(assert_return (invoke "vd" (v128.const f64x2 nan:0x1 -0)) (v128.const f64x2 nan:0x1 -0))
"#);
    assert_all(&pass, Status::Pass, 12);
    let fail = format!("{module}{}", r#"
(assert_return (invoke "f32.id" (f32.const nan:0x200000)) (f32.const nan:canonical))
(assert_return (invoke "f32.id" (f32.const nan:0x200000)) (f32.const nan:arithmetic))
(assert_return (invoke "f32.id" (f32.const 1)) (f32.const nan:arithmetic))
(assert_return (invoke "f32.id" (f32.const nan)) (f32.const -nan))
(assert_return (invoke "vf") (v128.const f32x4 nan:canonical 0.5 -inf 0))
(assert_return (invoke "v") (v128.const i32x4 1 -1 0x7fffffff 0))
(assert_return (invoke "vd" (v128.const f64x2 1 2)) (v128.const f64x2 nan:arithmetic 2))
"#);
    let checks = run(&fail);
    assert_eq!(checks.len(), 8);
    for (line, kind, status, why) in &checks[1..] {
        assert_eq!(*status, Status::Fail, "line {line} {kind} must fail: {why}");
    }

    let f32 = |bits: u32| Val::F32(f32::from_bits(bits));
    let f64 = |bits: u64| Val::F64(f64::from_bits(bits));
    for (pat, bits, want) in [(FPat::CanonicalNan, 0xffc0_0000, true), (FPat::CanonicalNan, 0x7fc0_0001, false),
        (FPat::ArithmeticNan, 0x7fc0_0001, true), (FPat::ArithmeticNan, 0x7f80_0001, false), (FPat::Bits(0x7f80_0001), 0x7f80_0001, true)] {
        assert_eq!(values::matches(&Expect::F32(pat), &f32(bits)), want, "f32 {pat:?} vs {bits:#x}");
    }
    for (pat, bits, want) in [(FPat::CanonicalNan, 0xfff8_0000_0000_0000, true), (FPat::CanonicalNan, 0x7ff8_0000_0000_0001, false),
        (FPat::ArithmeticNan, 0x7ffc_0000_0000_0000, true), (FPat::ArithmeticNan, 0x7ff4_0000_0000_0000, false)] {
        assert_eq!(values::matches(&Expect::F64(pat), &f64(bits)), want, "f64 {pat:?} vs {bits:#x}");
    }
    assert!(!values::matches(&Expect::I32(1), &Val::I64(1)), "types must agree");
    assert!(values::matches(&Expect::RefExtern(None), &Val::ExternRef(Some(3))), "any non-null externref");
    assert!(!values::matches(&Expect::RefFunc, &Val::FuncRef(None)), "ref.func is non-null");
}

/// Wasm 2.0/3.0 features added after the Stage 1 census: strict call_indirect traps, extended
/// constant expressions, multi-memory, relaxed SIMD (its fixed deterministic results) and tail calls.
#[test]
fn multi_memory_extended_const_relaxed_simd_and_tail_calls() {
    let src = r#"
(module
  (import "spectest" "print_i32" (func $print (param i32)))
  (type $ii (func (param i32) (result i32)))
  (type $ri (func (param i64) (result i32)))
  (memory $m0 1)
  (memory $m1 1 2)
  (data (memory $m1) (i32.const 8) "\2a")
  (data $d "hello")
  (global $base i32 (i32.const 16))
  (global $off i32 (i32.add (global.get $base) (i32.const 4)))
  (global $big i64 (i64.mul (i64.sub (i64.const 10) (i64.const 3)) (i64.const 6)))
  (data (memory $m0) (i32.add (global.get $off) (i32.const 1)) "\07")
  (table $t 3 funcref)
  (elem (table $t) (i32.sub (global.get $off) (i32.const 19)) func $even $odd)
  (func (export "off") (result i32) (global.get $off))
  (func (export "big") (result i64) (global.get $big))
  (func (export "m0") (param i32) (result i32) (i32.load8_u $m0 (local.get 0)))
  (func (export "m1") (param i32) (result i32) (i32.load8_u $m1 (local.get 0)))
  (func (export "store1") (param i32 i32) (i32.store $m1 (local.get 0) (local.get 1)))
  (func (export "size1") (result i32) (memory.size $m1))
  (func (export "grow1") (param i32) (result i32) (memory.grow $m1 (local.get 0)))
  (func (export "copy10") (param i32 i32 i32) (memory.copy $m0 $m1 (local.get 0) (local.get 1) (local.get 2)))
  (func (export "fill1") (param i32 i32 i32) (memory.fill $m1 (local.get 0) (local.get 1) (local.get 2)))
  (func (export "init1") (param i32 i32 i32) (memory.init $m1 $d (local.get 0) (local.get 1) (local.get 2)))
  (func (export "v128_1") (result i32)
    (v128.store $m1 offset=32 (i32.const 0) (v128.const i32x4 1 2 3 4))
    (i32x4.extract_lane 3 (v128.load $m1 offset=32 (i32.const 0))))
  (func (export "lane1") (result i32)
    (i8x16.extract_lane_u 5 (v128.load8_lane $m1 offset=8 5 (i32.const 0) (v128.const i64x2 0 0))))
  (func (export "call") (param i32) (result i32) (call_indirect $t (type $ii) (i32.const 0) (local.get 0)))
  (func $count (export "count") (param i64) (result i64)
    (if (result i64) (i64.eqz (local.get 0)) (then (local.get 0))
      (else (return_call $count (i64.sub (local.get 0) (i64.const 1))))))
  (func $even (export "even") (param i64) (result i32)
    (if (result i32) (i64.eqz (local.get 0)) (then (i32.const 44))
      (else (return_call_indirect $t (type $ri) (i64.sub (local.get 0) (i64.const 1)) (i32.const 2)))))
  (func $odd (param i64) (result i32)
    (if (result i32) (i64.eqz (local.get 0)) (then (i32.const 99))
      (else (return_call_indirect $t (type $ri) (i64.sub (local.get 0) (i64.const 1)) (i32.const 1)))))
  (func (export "tail_host") (param i32) (return_call $print (local.get 0)))
  (func $spin (export "spin") (param i32 v128 externref) (result v128 externref) (local v128)
    (local.set 3 (local.get 1))
    (if (result v128 externref) (i32.eqz (local.get 0)) (then (local.get 3) (local.get 2))
      (else (return_call $spin (i32.sub (local.get 0) (i32.const 1))
        (i32x4.add (local.get 3) (v128.const i32x4 1 1 1 1)) (local.get 2)))))
  (func (export "swizzle") (param v128 v128) (result v128) (i8x16.relaxed_swizzle (local.get 0) (local.get 1)))
  (func (export "trunc") (param v128) (result v128) (i32x4.relaxed_trunc_f32x4_s (local.get 0)))
  (func (export "madd") (param v128 v128 v128) (result v128) (f32x4.relaxed_madd (local.get 0) (local.get 1) (local.get 2)))
  (func (export "nmadd") (param v128 v128 v128) (result v128) (f64x2.relaxed_nmadd (local.get 0) (local.get 1) (local.get 2)))
  (func (export "select") (param v128 v128 v128) (result v128) (i16x8.relaxed_laneselect (local.get 0) (local.get 1) (local.get 2)))
  (func (export "min") (param v128 v128) (result v128) (f32x4.relaxed_min (local.get 0) (local.get 1)))
  (func (export "q15") (param v128 v128) (result v128) (i16x8.relaxed_q15mulr_s (local.get 0) (local.get 1)))
  (func (export "dot") (param v128 v128) (result v128) (i16x8.relaxed_dot_i8x16_i7x16_s (local.get 0) (local.get 1)))
  (func (export "dot_add") (param v128 v128 v128) (result v128)
    (i32x4.relaxed_dot_i8x16_i7x16_add_s (local.get 0) (local.get 1) (local.get 2)))
)
(assert_return (invoke "off") (i32.const 20))
(assert_return (invoke "big") (i64.const 42))
(assert_return (invoke "m0" (i32.const 21)) (i32.const 7))
(assert_return (invoke "m1" (i32.const 8)) (i32.const 42))
(assert_return (invoke "m0" (i32.const 8)) (i32.const 0))
(invoke "store1" (i32.const 100) (i32.const 0x01020304))
(assert_return (invoke "m1" (i32.const 101)) (i32.const 3))
(assert_return (invoke "m0" (i32.const 101)) (i32.const 0))
(invoke "copy10" (i32.const 200) (i32.const 100) (i32.const 4))
(assert_return (invoke "m0" (i32.const 203)) (i32.const 1))
(invoke "fill1" (i32.const 300) (i32.const 9) (i32.const 2))
(assert_return (invoke "m1" (i32.const 301)) (i32.const 9))
(assert_return (invoke "m0" (i32.const 301)) (i32.const 0))
(invoke "init1" (i32.const 400) (i32.const 1) (i32.const 2))
(assert_return (invoke "m1" (i32.const 400)) (i32.const 101))
(assert_return (invoke "v128_1") (i32.const 4))
(assert_return (invoke "lane1") (i32.const 42))
(assert_return (invoke "size1") (i32.const 1))
(assert_return (invoke "grow1" (i32.const 1)) (i32.const 1))
(assert_return (invoke "size1") (i32.const 2))
(assert_return (invoke "grow1" (i32.const 1)) (i32.const -1))
(assert_trap (invoke "m1" (i32.const 131072)) "out of bounds memory access")
(assert_trap (invoke "copy10" (i32.const 65535) (i32.const 0) (i32.const 2)) "out of bounds memory access")
(assert_trap (invoke "call" (i32.const 0)) "uninitialized element")
(assert_trap (invoke "call" (i32.const 3)) "undefined element")
(assert_trap (invoke "call" (i32.const 1)) "indirect call type mismatch")
(assert_return (invoke "count" (i64.const 10000)) (i64.const 0))
(assert_return (invoke "even" (i64.const 10001)) (i32.const 99))
(assert_return (invoke "tail_host" (i32.const 5)))
(assert_return (invoke "spin" (i32.const 2000) (v128.const i32x4 0 1 2 3) (ref.extern 7))
  (v128.const i32x4 2000 2001 2002 2003) (ref.extern 7))
(assert_return (invoke "swizzle" (v128.const i8x16 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31)
  (v128.const i8x16 0 1 15 16 17 128 255 3 3 3 3 3 3 3 3 3))
  (v128.const i8x16 16 17 31 0 0 0 0 19 19 19 19 19 19 19 19 19))
(assert_return (invoke "trunc" (v128.const f32x4 -1.5 nan 3e9 2.5)) (v128.const i32x4 -1 0 0x7fffffff 2))
(assert_return (invoke "madd" (v128.const f32x4 2 2 0x1.fffffep+127 1) (v128.const f32x4 3 3 2 1)
  (v128.const f32x4 1 -7 -0x1.fffffep+127 0)) (v128.const f32x4 7 -1 0x1.fffffep+127 1))
(assert_return (invoke "nmadd" (v128.const f64x2 2 0.5) (v128.const f64x2 3 4) (v128.const f64x2 1 2))
  (v128.const f64x2 -5 0))
(assert_return (invoke "select" (v128.const i16x8 -1 -1 -1 -1 -1 -1 -1 -1) (v128.const i16x8 0 0 0 0 0 0 0 0)
  (v128.const i16x8 0x00ff 0 -1 0 0 0 0 0x0f0f)) (v128.const i16x8 0x00ff 0 -1 0 0 0 0 0x0f0f))
(assert_return (invoke "min" (v128.const f32x4 1 -0 nan 3) (v128.const f32x4 2 0 1 -inf))
  (v128.const f32x4 1 -0 nan:canonical -inf))
(assert_return (invoke "q15" (v128.const i16x8 -32768 16384 0 0 0 0 0 0) (v128.const i16x8 -32768 16384 0 0 0 0 0 0))
  (v128.const i16x8 32767 8192 0 0 0 0 0 0))
(assert_return (invoke "dot" (v128.const i8x16 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15)
  (v128.const i8x16 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15)) (v128.const i16x8 1 13 41 85 145 221 313 421))
(assert_return (invoke "dot" (v128.const i8x16 -128 -128 127 127 0 0 0 0 0 0 0 0 0 0 0 0)
  (v128.const i8x16 -128 -128 -1 -1 0 0 0 0 0 0 0 0 0 0 0 0)) (v128.const i16x8 -32768 -254 0 0 0 0 0 0))
(assert_return (invoke "dot_add" (v128.const i8x16 -128 -128 -128 -128 -128 -128 -128 -128 127 127 127 127 127 127 127 127)
  (v128.const i8x16 -128 -128 -128 -128 -127 -127 -127 -127 -128 -128 -128 -128 -1 -1 -1 -1)
  (v128.const i32x4 1 2 3 4)) (v128.const i32x4 -65535 65026 -65021 -504))
(assert_invalid (module (func $f (result i64) (i64.const 0)) (func (result i32) (return_call $f))) "type mismatch")
(assert_invalid (module (func $f (param i32)) (func (return_call $f (i64.const 0)))) "type mismatch")
(assert_invalid (module (memory 1) (func (result i32) (i32.load 1 (i32.const 0)))) "unknown memory")
(assert_invalid (module (memory 1) (func (drop (memory.size 1)))) "unknown memory")
(assert_invalid (module (global $g (mut i32) (i32.const 1)) (global i32 (i32.add (global.get $g) (i32.const 1))))
  "constant expression required")
(assert_invalid (module (global i32 (global.get 1)) (global i32 (i32.const 0))) "unknown global")
(assert_invalid (module (global i32 (i32.add (i64.const 1) (i32.const 1)))) "type mismatch")
(assert_invalid (module (global i32 (i32.const 1) (i32.const 2))) "type mismatch")
(assert_malformed (module binary "\00asm" "\01\00\00\00" "\01\04\01\60\00\00" "\03\02\01\00" "\05\03\01\00\01"
  "\0a\0b\01" "\09\00" "\41\00" "\28\80\01\00" "\1a" "\0b") "malformed memop flags")
"#;
    assert_all(src, Status::Pass, 50);
    assert!(!super::trap_matches(&crate::TrapKind::TableOutOfBounds, "undefined element"), "no alias for call_indirect");
}

/// Each assertion passes only on its own outcome class (the adversarial audit of the Stage 2 runner):
/// binary-format vs validation errors, the two call_indirect traps, exhaustion vs other traps,
/// import errors vs store limits, register targets and `ref.host`. Also table initializers.
#[test]
fn assertions_accept_only_their_own_outcome_class() {
    // A truncated module (malformed) and a well-formed one whose body returns i64 for i32 (invalid).
    let truncated = r#""\00asm\01\00\00\00\01""#;
    let ill_typed = r#""\00asm\01\00\00\00\01\05\01\60\00\01\7f\03\02\01\00\0a\06\01\04\00\42\00\0b""#;
    let module = r#"
(module $M
  (func (export "trap") unreachable)
  (func $rec (export "rec") (call $rec))
  (table $t 2 funcref)
  (elem (table $t) (i32.const 0) func $f)
  (func $f)
  (func (export "call") (param i32) (call_indirect $t (local.get 0)))
  (func (export "ext") (param externref) (result externref) (local.get 0)))
"#;
    let pass = format!(r#"{module}
(assert_malformed (module binary {truncated}) "unexpected end")
(assert_invalid (module binary {ill_typed}) "type mismatch")
(assert_trap (invoke "call" (i32.const 1)) "uninitialized element")
(assert_trap (invoke "call" (i32.const 2)) "undefined element")
(assert_exhaustion (invoke "rec") "call stack exhausted")
(module (table $i 3 funcref (ref.func $seven)) (func $seven (result i32) (i32.const 7))
  (func (export "call") (param i32) (result i32) (call_indirect $i (result i32) (local.get 0)))
  (func (export "grow") (result i32) (table.grow $i (ref.null func) (i32.const 1))))
(assert_return (invoke "call" (i32.const 2)) (i32.const 7))
(assert_return (invoke "grow") (i32.const 3))
(assert_trap (invoke "call" (i32.const 3)) "uninitialized element")
(assert_invalid (module (table 1 (ref null func) (i32.const 0))) "type mismatch")
(assert_invalid (module (memory 0x1_0000_0000)) "memory size")
(assert_invalid (module (func (data.drop 0))) "unknown data segment")
(assert_malformed (module binary "\00asm\01\00\00\00\06\06\01\7f\00\f3\00\0b") "illegal opcode")
(assert_invalid (module binary "\00asm\01\00\00\00\06\05\01\7f\00\01\0b") "constant expression required")
"#);
    // u64 limits and an unused data count are well-formed; an unknown opcode in a constant is not.
    assert_all(&pass, Status::Pass, 15);
    let fail = format!(r#"{module}
(assert_malformed (module binary {ill_typed}) "type mismatch")
(assert_invalid (module binary {truncated}) "unexpected end")
(assert_trap (invoke "call" (i32.const 1)) "undefined element")
(assert_trap (invoke "call" (i32.const 2)) "uninitialized element")
(assert_exhaustion (invoke "trap") "unreachable")
(assert_unlinkable (module (memory i64 65537)) "memory limit")
(register "X" $missing)
(register "Y" $M)
"#);
    let checks = run(&fail);
    assert_eq!(checks.len(), 8, "a good register records no check: {checks:#?}");
    for (line, kind, status, why) in &checks[1..] {
        assert_eq!(*status, Status::Fail, "line {line} {kind} must fail: {why}");
    }
    let host = run(&format!("{module}(assert_return (invoke \"ext\" (ref.host 1)) (ref.host 1))\n(invoke \"ext\" (ref.host 1))"));
    assert_eq!(host.len(), 3, "{host:#?}");
    assert!(host[1..].iter().all(|c| c.2 == Status::Fail), "ref.host is not an alias of ref.extern: {host:#?}");

    // The class of each compile error, for a module whose only body is `i32.load` with this offset encoding.
    let load = |offset: &[u8]| {
        let mut body = vec![0, 0x41, 0, 0x28, 2];
        body.extend(offset);
        body.extend([0x1a, 0x0b]);
        let mut m = b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0\x03\x02\x01\0\x05\x03\x01\0\x01\x0a".to_vec();
        m.extend([body.len() as u8 + 2, 1, body.len() as u8]);
        m.extend(body);
        compile(&m, WasmLimits::default()).map(drop).map_err(|e| compile_fault(&e))
    };
    assert_eq!(load(&[0x80, 0x80, 0x80, 0x80, 0x80, 0]), Ok(()), "6-byte padded LEB64 offset");
    assert_eq!(load(&[0xff, 0xff, 0xff, 0xff, 0x8f, 0x80, 0x80, 0x80, 0x80, 0]), Ok(()), "10-byte offset u32::MAX");
    assert_eq!(load(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0]), Err(Some(CompileFault::Malformed)),
        "11-byte LEB128 offset");
    assert_eq!(load(&[0x80, 0x80, 0x80, 0x80, 0x10]), Err(Some(CompileFault::Invalid)), "offset 2^32 on a memory32");

    // Engine limits are their own class: neither malformed nor invalid.
    let fault = |text: &str, limits: WasmLimits| compile(&wat_to_wasm(text).unwrap(), limits).map(drop).map_err(|e| compile_fault(&e));
    let extended = "(global i32 (i32.add (i32.const 1) (i32.const 2)))";
    assert_eq!(fault(extended, WasmLimits::default()), Ok(()), "extended constant within limits");
    assert_eq!(fault(extended, WasmLimits { max_value_stack: 2, ..WasmLimits::default() }), Err(Some(CompileFault::Limit)),
        "constant expression bounded by the value stack");
    let one_func = WasmLimits { max_funcs_per_module: 1, ..WasmLimits::default() };
    assert_eq!(fault("(func)", one_func), Ok(()), "function count within limits");
    assert_eq!(fault("(func) (func)", one_func), Err(Some(CompileFault::Limit)), "defined functions counted");
    assert_eq!(fault("(import \"m\" \"f\" (func)) (func)", one_func), Err(Some(CompileFault::Limit)), "imported functions counted");
}

#[test]
fn typed_reference_calls_and_locals() {
    assert_all(r#"
(module
  (type $t (func (result i32)))
  (func $f (type $t) i32.const 42)
  (elem declare func $f)
  (func (export "pick") (param i32) (result i32) (local $saved (ref $t))
    ref.func $f local.set $saved
    block (result (ref $t))
      local.get $saved ref.null $t local.get 0 select (result (ref null $t))
      br_on_non_null 0
      i32.const -1 return
    end
    call_ref $t)
  (func (export "tail") (result i32) ref.func $f return_call_ref $t)
  (func (export "bad") (result i32) ref.null $t call_ref $t))
(assert_return (invoke "pick" (i32.const 0)) (i32.const -1))
(assert_return (invoke "pick" (i32.const 1)) (i32.const 42))
(assert_return (invoke "tail") (i32.const 42))
(assert_trap (invoke "bad") "null function reference")
(assert_invalid (module (func (local (ref func)) local.get 0 drop)) "uninitialized local")
(assert_invalid (module (func (param (ref extern)) (local (ref extern))
  block local.get 0 local.tee 1 drop end local.get 1 drop)) "uninitialized local")
(assert_invalid (module (type $t (func)) (func (param funcref) local.get 0 call_ref $t)) "type mismatch")
"#, Status::Pass, 8);
}

#[test]
fn bulk_operands_keep_declared_reference_and_address_types() {
    assert_all(r#"
(module
  (type $f (func)) (table 1 (ref null $f)) (table $eq i64 1 eqref)
  (func (param (ref null $f)) (result i32) local.get 0 i32.const 0 table.grow)
  (func (param eqref) i64.const 0 local.get 0 i64.const 1 table.fill $eq))
(assert_invalid (module (type $f (func)) (table 1 (ref null $f))
  (func (param funcref) local.get 0 i32.const 1 table.grow drop)) "type mismatch")
(assert_invalid (module (table 1 (ref func) (ref.func $f)) (func $f)
  (func i32.const 0 ref.null func i32.const 1 table.fill)) "type mismatch")
(assert_invalid (module (table 1 eqref)
  (func (param externref) i32.const 0 local.get 0 i32.const 1 table.fill)) "type mismatch")
(assert_invalid (module (memory $wide i64 1) (memory $narrow 1)
  (func i64.const 0 i32.const 0 i64.const 0 memory.copy $wide $narrow)) "type mismatch")
"#, Status::Pass, 5);
}

#[test]
fn typed_imports_compare_definitions_across_modules() {
    assert_all(r#"
(module (type $t (func (param i32))) (func (export "take") (param (ref null $t))))
(register "refs")
(module (type (func)) (type $t (func (param i32))) (import "refs" "take" (func (param (ref null $t)))))
(assert_unlinkable (module (type $t (func (param f32)))
  (import "refs" "take" (func (param (ref null $t))))) "incompatible import type")
(assert_unlinkable (module (type $t (func (param i32)))
  (import "refs" "take" (func (param (ref $t))))) "incompatible import type")
"#, Status::Pass, 4);
}

#[test]
fn exception_payloads_and_tag_identity() {
    assert_all(r#"
(module
  (tag $e (export "event") (param i32))
  (func (export "raise") i32.const 123 throw $e))
(register "source")
(assert_exception (invoke "raise"))
(module
  (import "source" "event" (tag $imported (param i32)))
  (import "source" "raise" (func $raise))
  (tag $local (param i32))
  (func (export "catch") (result i32)
    (block $wrong (result i32)
      (block $right (result i32)
        (try_table (catch $local $wrong) (catch $imported $right) (call $raise))
        unreachable)
      return)
    unreachable)
  (func (export "trap") (try_table (catch_all 0) unreachable)))
(assert_return (invoke "catch") (i32.const 123))
(assert_trap (invoke "trap") "unreachable")
(assert_invalid (module (tag (param i32)) (func (try_table (catch 0 0)))) "type mismatch")
"#, Status::Pass, 6);
}

#[test]
fn reference_refinement_preserves_kind_in_unreachable_code() {
    assert_all(r#"
(assert_invalid (module (func unreachable ref.as_non_null i32.eqz drop)) "type mismatch")
(assert_invalid (module (func unreachable br_on_null 0 i32.eqz drop)) "type mismatch")
(module (func (result funcref) unreachable ref.as_non_null))
"#, Status::Pass, 3);
}

#[test]
fn aggregate_identity_and_reference_patterns() {
    assert_all(r#"
(module
  (type $base (sub (struct (field (mut i8)))))
  (type $child (sub final $base (struct (field $byte (mut i8)) (field i31ref))))
  (global $v (export "value") (ref $child) (struct.new $child (i32.const 255) (ref.i31 (i32.const -1))))
  (func (export "first") (result i32) (struct.get_s $child $byte (global.get $v))))
(register "source")
(assert_return (invoke "first") (i32.const -1))
(module
  (type (array i32))
  (type $base (sub (struct (field (mut i8)))))
  (type $child (sub final $base (struct (field (mut i8) i31ref))))
  (import "source" "value" (global $v (ref $base)))
  (func (export "downcast") (result (ref $child) i32)
    global.get $v ref.cast (ref $child)
    global.get $v ref.cast (ref $child) struct.get $child 1 i31.get_u)
  (func (export "host") (param anyref) (result externref) local.get 0 extern.convert_any)
  (func (export "bad") (result arrayref) global.get $v ref.cast (ref array)))
(assert_return (invoke "downcast") (ref.struct) (i32.const 2147483647))
(assert_return (invoke "host" (ref.host 7)) (ref.extern 7))
(assert_trap (invoke "bad") "cast failure")
(assert_invalid (module (type $s (struct)) (func (type $s))) "function type expected")
(assert_invalid (module (type $a (sub (array (mut anyref)))) (type (sub $a (array (mut eqref))))) "sub type")
(module (type $a (array i32)) (func unreachable array.new_fixed $a 4294967295 drop))
(assert_invalid (module (type $a (array i32)) (func array.new_fixed $a 4294967295 drop)) "type mismatch")
"#, Status::Pass, 10);
}

#[test]
fn exception_reference_preserves_identity_and_payload() {
    assert_all(r#"
(module
  (tag $e (export "event") (param i32 i64))
  (func (export "make") (result exnref)
    (try_table (catch_all_ref 0) (throw $e (i32.const 42) (i64.const -1))) unreachable))
(register "source")
(assert_return (invoke "make") (ref.exn))
(module
  (import "source" "event" (tag $e (param i32 i64)))
  (import "source" "make" (func $make (result exnref)))
  (func (export "twice") (result i32 i64)
    (block $caught (result i32 i64 exnref)
      (try_table (catch_ref $e $caught) (throw_ref (call $make))) unreachable)
    (try_table (param exnref) (catch $e 0) throw_ref) unreachable)
  (func (export "null") ref.null noexn throw_ref))
(assert_return (invoke "twice") (i32.const 42) (i64.const -1))
(assert_trap (invoke "null") "null reference")
"#, Status::Pass, 5);
}

#[test]
fn gc_roots_keep_cycles_and_drop_unreachable_objects() {
    use crate::{Invocation, Step, WasmStore};
    let bytes = wat_to_wasm(r#"(module
        (rec (type $f (func (param (ref $a)) (result i32)))
             (type $a (array (mut (ref null $a)))))
        (func (result (ref $a)) (local $v (ref $a))
          i32.const 1 array.new_default $a local.tee $v
          i32.const 0 local.get $v array.set $a local.get $v)
        (func (type $f) local.get 0 i32.const 0 array.get $a local.get 0 ref.eq))"#).unwrap();
    let mut store = WasmStore::default();
    let id = store.instantiate(compile(&bytes, store.limits).unwrap().into(), &[]).unwrap();
    let funcs = store.instances[id].funcs.clone();
    let mut call = Invocation::new(&store, funcs[0], &[]).unwrap();
    let Step::Done(roots) = call.run(&mut store, &mut 100, |_| true).unwrap() else { panic!("host call") };
    store.collect_garbage(&roots);
    let mut call = Invocation::new(&store, funcs[1], &roots).unwrap();
    assert!(matches!(call.run(&mut store, &mut 100, |_| true), Ok(Step::Done(v)) if v == [Val::I32(1)]));
    store.collect_garbage(&[]);
    assert!(Invocation::new(&store, funcs[1], &roots).is_err());
}

#[test]
fn managed_references_stay_out_of_raw_host_slots() {
    use crate::{WasmError, WasmStore};
    let mut store = WasmStore::default();
    let module = |text| compile(&wat_to_wasm(text).unwrap(), store.limits).unwrap().into();
    let exposed = module("(func (export \"new\") (result i31ref) i32.const 5 ref.i31)");
    let internal = module("(func (export \"int\") (result i32) i32.const 5 ref.i31 i31.get_u)");
    assert!(matches!(store.link(exposed, &[]), Err(WasmError::LinkError(_))));
    assert!(store.link(internal, &[]).is_ok());
}
