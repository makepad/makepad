//! Number literals in Rust's tokenizer space: `0x`, `0b` and `0o` radix
//! integers, `_` digit separators, every Rust numeric type suffix beside
//! Splash's `u`/`i`/`f`/`h` and registered units, method calls on integers
//! (`0.abs()`), and the errors a malformed literal reports.

use makepad_script::parser::{ConstScalar, ScriptParser};
use makepad_script::tokenizer::{lex, InvalidNumberKind, MinIntKind, ScriptToken, ScriptTokenPos, ScriptTokenizer};
use makepad_script::*;

/// Each token as `Variant(value)@source text`, so one string pins the
/// token kind, its exact value and its span.
fn toks(source: &str) -> Vec<String> {
    lex(source)
        .iter()
        .map(|t| {
            let token = match t.token() {
                ScriptToken::Identifier(id) => format!("Ident({id})"),
                ScriptToken::Operator(id) => format!("Op({id})"),
                ScriptToken::Separator(id) => format!("Sep({id})"),
                token => format!("{token:?}"),
            };
            format!("{token}@{}", &source[t.span()])
        })
        .collect()
}

fn tokens(source: &str, heap: &mut ScriptHeap) -> Vec<ScriptTokenPos> {
    let mut tokenizer = ScriptTokenizer::default();
    tokenizer.tokenize(source, heap);
    tokenizer.finish(heap);
    tokenizer.tokens
}

fn vm() -> ScriptVm<'static> {
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) }
}

#[test]
fn radix_prefixes_and_separators() {
    for (source, expected) in [
        ("0x0", "U40(0)@0x0"),
        ("0x1f", "U40(31)@0x1f"),
        ("0XDEAD_BEEF", "U40(3735928559)@0XDEAD_BEEF"),
        ("0x_ff", "U40(255)@0x_ff"),
        ("0b1010_0101", "U40(165)@0b1010_0101"),
        ("0B_11", "U40(3)@0B_11"),
        ("0o755", "U40(493)@0o755"),
        ("0O_7_7", "U40(63)@0O_7_7"),
        ("1_000_000", "U40(1000000)@1_000_000"),
        ("1_000.5_f32", "F32(1000.5)@1_000.5_f32"),
        ("1e-5", "F64(1e-5)@1e-5"),
        ("1e_5", "F64(100000.0)@1e_5"),
        ("1e+_5", "F64(100000.0)@1e+_5"),
        ("0x10_f32", "U40(69426)@0x10_f32"),
        ("0xffff_ffff_ff", "U40(1099511627775)@0xffff_ffff_ff"),
        ("0x100_0000_0000", "AbstractU64(1099511627776)@0x100_0000_0000"),
        ("0xffff_ffff_ffff_ffff", "AbstractU64(18446744073709551615)@0xffff_ffff_ffff_ffff"),
        ("100000000000000000000", "F64(1e20)@100000000000000000000"),
    ] {
        assert_eq!(toks(source), [expected], "{source}");
    }
    assert_eq!(toks("0_;"), ["U40(0)@0_", "Sep(;)@;"], "a trailing separator stays in the number");
    assert_eq!(toks("[0x0f 0b1]"), ["OpenSquare@[", "U40(15)@0x0f", "U40(1)@0b1", "CloseSquare@]"], "radix literals in an array");
    assert_eq!(toks("#ff00aa"), ["Color(4278233855)@#ff00aa"], "a colour is no number");
    assert_eq!(toks("#x1e1e2e"), ["Color(505294591)@#x1e1e2e"], "an x colour is no number");
    // Unicode numerals never start a number.
    assert!(lex("²").iter().all(|t| !t.token().is_number()), "a superscript digit is no number");
}

#[test]
fn rust_and_splash_type_suffixes() {
    // The wide literal variants must not grow the token: streams hold millions.
    assert!(std::mem::size_of::<ScriptToken>() <= 16, "ScriptToken grew past 16 bytes");
    for (source, expected) in [
        ("123u32", "U32(123)@123u32"),
        ("123u", "U32(123)@123u"),
        ("7i", "I32(7)@7i"),
        ("7i32", "I32(7)@7i32"),
        ("255u8", "U8(255)@255u8"),
        ("127i8", "I8(127)@127i8"),
        ("65535u16", "U16(65535)@65535u16"),
        ("32767i16", "I16(32767)@32767i16"),
        ("5u64", "U64(5)@5u64"),
        ("5i64", "I64(5)@5i64"),
        ("1.5f16", "F16(1.5)@1.5f16"),
        ("1.5h", "F16(1.5)@1.5h"),
        ("2f32", "F32(2.0)@2f32"),
        ("2f", "F32(2.0)@2f"),
        ("1.5f64", "F64(1.5)@1.5f64"),
        ("1e3f64", "F64(1000.0)@1e3f64"),
        ("0x0f0f_0f0fu32", "U32(252645135)@0x0f0f_0f0fu32"),
        ("0x0f0f0f0fu", "U32(252645135)@0x0f0f0f0fu"),
        ("0xffff_ffff_ffff_ffffu64", "U64(18446744073709551615)@0xffff_ffff_ffff_ffffu64"),
        ("0x7fi8", "I8(127)@0x7fi8"),
        ("0x8000_0000i64", "I64(2147483648)@0x8000_0000i64"),
        ("0b1010_0101u8", "U8(165)@0b1010_0101u8"),
        ("0o755i16", "I16(493)@0o755i16"),
        ("0x10_u32", "U32(16)@0x10_u32"),
        ("1_000.5_f32", "F32(1000.5)@1_000.5_f32"),
        ("128i8", "NegMinInt(I8)@128i8"),
        ("32768i16", "NegMinInt(I16)@32768i16"),
        ("2147483648i32", "NegMinInt(I32)@2147483648i32"),
        ("9223372036854775808i64", "NegMinInt(I64)@9223372036854775808i64"),
    ] {
        assert_eq!(toks(source), [expected], "{source}: one token with the whole suffix");
    }
    assert_eq!(MinIntKind::I64.magnitude(), 1 << 63, "the i64 minimum's magnitude");
}

#[test]
fn unit_priority_over_type_suffixes() {
    let t = UnitTable::standard().with("inch", 254.0, 10000.0).with("ft", 3048.0, 10000.0)
        .with("uF", 1.0, 1e6).with("hr", 3600.0, 1.0).with("%", 1.0, 100.0).with("u8x", 2.0, 1.0);
    let mut heap = ScriptHeap::default();
    let lexed = |source: &str, heap: &mut ScriptHeap| {
        let mut tokenizer = ScriptTokenizer::with_units(t.clone());
        tokenizer.tokenize(source, heap);
        tokenizer.finish(heap);
        tokenizer.tokens
    };
    for (source, value) in [
        ("10px", 10.0), ("45deg", std::f64::consts::FRAC_PI_4), ("90°", std::f64::consts::FRAC_PI_2),
        ("2.5ms", 0.0025), ("2inch", 0.0508), ("1ft", 0.3048), ("10uF", 1e-5), ("2hr", 7200.0), ("1%", 0.01),
        ("3u8x", 6.0),
    ] {
        let tokens = lexed(source, &mut heap);
        assert_eq!(tokens.len(), 1, "{source}: one unit token");
        assert!(tokens[0].unit.is_some(), "{source}: carries its unit");
        let v = tokens[0].token.as_f64().unwrap_or_else(|| panic!("{source}: unit literal is F64"));
        assert!((v - value).abs() < 1e-12, "{source}: {v} != {value}");
    }
    for (source, expected) in [
        ("10u32", &["U32(10)@10u32"][..]),
        ("0x10u32", &["U32(16)@0x10u32"][..]),
        ("1ux", &["U32(1)@1u", "Ident(x)@x"][..]),
        ("2.5V", &["F64(2.5)@2.5", "Ident(V)@V"][..]),
        ("4.7uH", &["F64(4.7)@4.7", "Ident(uH)@uH"][..]),
        ("0x10%", &["U40(16)@0x10", "Op(%)@%"][..]),
        ("0x1f", &["U40(31)@0x1f"][..]),
    ] {
        let mut tokenizer = ScriptTokenizer::with_units(t.clone());
        tokenizer.tokenize(source, &mut heap);
        tokenizer.finish(&mut heap);
        let chars: Vec<char> = source.chars().collect();
        let got: Vec<String> = tokenizer.tokens.iter().map(|p| {
            let text: String = chars[p.span()].iter().collect();
            let token = match p.token {
                ScriptToken::Identifier(id) => format!("Ident({id})"),
                ScriptToken::Operator(id) => format!("Op({id})"),
                token => format!("{token:?}"),
            };
            format!("{token}@{text}")
        }).collect();
        assert_eq!(got, expected, "{source} with registered units");
        assert_eq!(toks(source), expected, "{source} with the standard table");
    }
}

#[test]
fn dot_method_calls_and_ranges() {
    for (source, expected) in [
        ("0.abs()", &["U40(0)@0", "Op(.)@.", "Ident(abs)@abs", "OpenRound@(", "CloseRound@)"][..]),
        ("1.to_f32()", &["U40(1)@1", "Op(.)@.", "Ident(to_f32)@to_f32", "OpenRound@(", "CloseRound@)"][..]),
        ("0x10.to_f32()", &["U40(16)@0x10", "Op(.)@.", "Ident(to_f32)@to_f32", "OpenRound@(", "CloseRound@)"][..]),
        ("1.0.abs()", &["F64(1.0)@1.0", "Op(.)@.", "Ident(abs)@abs", "OpenRound@(", "CloseRound@)"][..]),
        ("1e5.abs()", &["F64(100000.0)@1e5", "Op(.)@.", "Ident(abs)@abs", "OpenRound@(", "CloseRound@)"][..]),
        ("6.", &["F64(6.0)@6."][..]),
        ("(6.)", &["OpenRound@(", "F64(6.0)@6.", "CloseRound@)"][..]),
        ("1. + 2.", &["F64(1.0)@1.", "Op(+)@+", "F64(2.0)@2."][..]),
        ("0.5", &["F64(0.5)@0.5"][..]),
        (".5", &["F64(0.5)@.5"][..]),
        ("1..2", &["U40(1)@1", "Op(..)@..", "U40(2)@2"][..]),
        ("0x0..0x10", &["U40(0)@0x0", "Op(..)@..", "U40(16)@0x10"][..]),
        ("0x0..=0xff", &["U40(0)@0x0", "Op(..)@..", "Op(=)@=", "U40(255)@0xff"][..]),
        ("x = #ff00aa", &["Ident(x)@x", "Op(=)@=", "Color(4278233855)@#ff00aa"][..]),
    ] {
        assert_eq!(toks(source), expected, "{source}");
    }
}

#[test]
fn streaming_splits_all_boundaries() {
    let mut heap = ScriptHeap::default();
    let same = |a: &[ScriptTokenPos], b: &[ScriptTokenPos], what: &str| {
        assert_eq!(a.len(), b.len(), "{what}: token count");
        for (x, y) in a.iter().zip(b) {
            assert_eq!(format!("{:?}", x.token), format!("{:?}", y.token), "{what}: token");
            assert_eq!((x.span(), x.unit, x.preceded_by_space), (y.span(), y.unit, y.preceded_by_space), "{what}: position");
        }
    };
    for source in [
        "0x0f0f_0f0fu32", "0x_ff", "0b1010u8", "0o755i16", "1_000.5_f32", "0.abs()", "0x10.to_f32()",
        "0x0..0x10", "0x10.5", "-9223372036854775808i64", "1e-5 + 6.", "2.5e-3mm", "1..=2", "0b102 1",
    ] {
        let whole = tokens(source, &mut heap);
        for split in source.char_indices().map(|(at, _)| at).chain(std::iter::once(source.len())) {
            let mut streamed = ScriptTokenizer::default();
            streamed.tokenize(&source[..split], &mut heap);
            streamed.push_pending_token(&mut heap);
            streamed.tokenize(&source[split..], &mut heap);
            streamed.finish(&mut heap);
            same(&streamed.tokens, &whole, &format!("{source}: split at {split}"));
        }
    }
    // The parser streams the same pieces: a provisional `0x` (no digit yet)
    // reports nothing once `1f` completes it, and a provisional wide literal's
    // `PUSH_CONST` entry goes with the checkpoint it was parsed after.
    for (first, rest, consts) in [
        ("0x", "1f", &[][..]),
        ("let m = 0xffff_ffff_ffff_ff", "ffu64", &[ConstScalar::U64(u64::MAX)][..]),
        ("let b = 0xf", "fu8", &[ConstScalar::U8(0xff)][..]),
    ] {
        let mut tokenizer = ScriptTokenizer::default();
        let mut parser = ScriptParser::default();
        parser.set_emit_errors(false);
        tokenizer.tokenize(first, &mut heap);
        let provisional = tokenizer.push_pending_token(&mut heap);
        let cp = parser.parse_streaming(&tokenizer, "stream.splash", (0, 0), &[], None, provisional);
        parser.restore_checkpoint(cp);
        tokenizer.tokenize(rest, &mut heap);
        let provisional = tokenizer.push_pending_token(&mut heap);
        parser.parse_streaming(&tokenizer, "stream.splash", (0, 0), &[], None, provisional);
        let source = format!("{first}{rest}");
        assert!(!parser.had_error && parser.parse_errors.is_empty(), "{source}: streamed without errors: {:?}", parser.parse_errors);
        let streamed: Vec<ConstScalar> = (0..).map_while(|i| parser.const_scalar(i)).collect();
        assert_eq!(streamed, consts, "{source}: exactly the finished literal's PUSH_CONST entries");
    }
    let mut vm = vm();
    vm.capture_errors();
    let value = vm.eval(ScriptMod::new("", "", "stream_radix", 0, 0, "0x1f", &[]));
    assert_eq!(value.as_number(), Some(31.0), "0x1f evaluates");
    assert!(vm.take_errors().is_empty(), "0x1f evaluates without errors");
}

#[test]
fn invalid_literals_report_parse_errors() {
    for (source, kind) in [
        ("0x", InvalidNumberKind::EmptyDigits),
        ("0x_", InvalidNumberKind::EmptyDigits),
        ("0b", InvalidNumberKind::EmptyDigits),
        ("0o", InvalidNumberKind::EmptyDigits),
        ("0b2", InvalidNumberKind::InvalidDigit),
        ("0b102", InvalidNumberKind::InvalidDigit),
        ("0o9", InvalidNumberKind::InvalidDigit),
        ("0x10.5", InvalidNumberKind::RadixFloat),
        ("0b10.1", InvalidNumberKind::RadixFloat),
        ("0x10h", InvalidNumberKind::FloatSuffixOnRadix),
        ("0b10f32", InvalidNumberKind::FloatSuffixOnRadix),
        ("0o7f64", InvalidNumberKind::FloatSuffixOnRadix),
        ("0x10z", InvalidNumberKind::InvalidSuffix),
        ("0x10px", InvalidNumberKind::InvalidSuffix),
        ("0b10u128", InvalidNumberKind::InvalidSuffix),
        ("1u128", InvalidNumberKind::InvalidSuffix),
        ("1_u128", InvalidNumberKind::InvalidSuffix),
        ("1.5u128", InvalidNumberKind::InvalidSuffix),
        ("1.5f128", InvalidNumberKind::InvalidSuffix),
        ("1.5_f128", InvalidNumberKind::InvalidSuffix),
        ("1.5u32", InvalidNumberKind::IntSuffixOnFloat),
        ("1e3i64", InvalidNumberKind::IntSuffixOnFloat),
        (".5u", InvalidNumberKind::IntSuffixOnFloat),
        ("1e", InvalidNumberKind::IncompleteExponent),
        ("1e+", InvalidNumberKind::IncompleteExponent),
        ("1e-", InvalidNumberKind::IncompleteExponent),
        ("256u8", InvalidNumberKind::Overflow),
        ("65536u16", InvalidNumberKind::Overflow),
        ("0x1_0000_0000u32", InvalidNumberKind::Overflow),
        ("0x1_0000_0000_0000_0000u64", InvalidNumberKind::Overflow),
        ("0x1_0000_0000_0000_0000", InvalidNumberKind::Overflow),
        ("129i8", InvalidNumberKind::Overflow),
    ] {
        let lexed = lex(source);
        assert_eq!(lexed.len(), 1, "{source}: one token");
        assert_eq!(lexed[0].token().as_invalid_number(), Some(kind), "{source}: error kind");
        assert!(!lexed[0].token().is_number(), "{source}: an invalid literal is no number");
        assert_eq!(lexed[0].span(), 0..source.len(), "{source}: the error spans the whole literal");
    }
    let mut vm = vm();
    vm.capture_errors();
    for source in [
        "0x", "0x_", "0b", "0o", "0b2", "0b102", "0o9", "0x10.5", "0b10.1", "0x10h", "0b10f32", "0x10z",
        "0x10px", "1.5u32", "1e3i64", "1e", "1e+", "256u8", "128i8", "-(128i8)", "65536u16", "32768i16",
        "0x1_0000_0000u32", "2147483648i32", "0x1_0000_0000_0000_0000u64", "0x1_0000_0000_0000_0000",
        "9223372036854775808i64",
    ] {
        let mut parser = ScriptParser::default();
        parser.set_emit_errors(false);
        let mut tokenizer = ScriptTokenizer::default();
        tokenizer.tokenize(source, &mut vm.bx.heap);
        tokenizer.finish(&mut vm.bx.heap);
        parser.parse(&tokenizer, "", (0, 0), &[]);
        assert!(parser.had_error, "{source}: the parser reports an error");
        // A name of its own: the sink keeps one of identical errors at one place.
        vm.capture_errors();
        vm.eval(ScriptMod::new("", "", &format!("invalid_literal_{source}"), 0, 0, source, &[]));
        assert!(!vm.take_errors().is_empty(), "{source}: the error reaches the VM's sink");
    }
}

#[test]
fn vm_eval_exact_64bit_and_sub32() {
    let mut vm = vm();
    vm.capture_errors();
    fn eval_in(vm: &mut ScriptVm, source: &str) -> ScriptValue {
        vm.capture_errors();
        let value = vm.eval(ScriptMod::new("", "", "exact_ints", 0, 0, source, &[]));
        let errors = vm.take_errors();
        assert!(errors.is_empty(), "{source}: evaluates without errors: {errors:?}");
        value
    }
    let vm = &mut vm;
    for source in [
        "0x0f0f_0f0fu32 == 252645135u32",
        "0xffff_ffff_ffff_ffffu64 == 0xffff_ffff_ffff_ffffu64",
        "0xffff_ffff_ffff_ffffu64 != 0xffff_ffff_ffff_fffeu64",
        "(0x0123_4567_89ab_cdefu64 & 0xffff_0000_0000_0000u64) == 0x0123_0000_0000_0000u64",
        "(0xffff_ffff_ffff_fffeu64 + 1u64) == 0xffff_ffff_ffff_ffffu64",
        "(0xffff_ffff_ffff_ffffu64 >> 32u64) == 0xffff_ffffu64",
        "(0xffff_ffff_ffff_ffffu64 >> 32) == 0xffff_ffff",
        "(0u64 - 1u64) == 0xffff_ffff_ffff_ffffu64",
        "(0xffff_ffff_ffff_ffffu64 / 0x1_0000_0000u64) == 0xffff_ffffu64",
        "(0xffff_ffff_ffff_ffffu64 % 0x1_0000_0000u64) == 0xffff_ffffu64",
        "(-8i64 >> 1i64) == -4i64",
        "((-8i64) >> 1u64) == -4i64",
        "if 1u64 { true } else { false }",
        "if 0xffu8 { true } else { false }",
        "if -1i64 { true } else { false }",
        "if 0xffff_ffff_ffff_ffff { true } else { false }",
        "if 0u64 { false } else { true }",
        "!0u8",
        "\"\" + 0xffu8 == \"255\"",
        "\"\" + 0xffff_ffff_ffff_ffffu64 == \"18446744073709551615\"",
        "\"\" + 0xffff_ffff_ffff_ffff == \"18446744073709551615\"",
        "\"\" + -9223372036854775808i64 == \"-9223372036854775808\"",
        "\"\" + -32768i16 == \"-32768\"",
        "(-9223372036854775808i64 / -1i64) == -9223372036854775808i64",
        "0xffff_ffff_ffff_fffeu64 < 0xffff_ffff_ffff_ffffu64",
        "0xffff_ffff_ffff_ffffu64 > 0xffff_ffff_ffff_fffe",
        "-9223372036854775808i64 < 0",
        "0xffu8 == 255",
        "0b1010_0101u8 == 165",
        "0x7fffi16 == 32767",
        "-128i8 == -128",
        "-32768i16 == -32768",
        "-2147483648i32 == -2147483648",
        "0x1_0000_0000_0000 == 281474976710656",
    ] {
        assert_eq!(eval_in(vm, source).as_bool(), Some(true), "{source}");
    }
    assert_eq!(eval_in(vm, "0xffff_ffff_ffff_ffffu64 == 18446744073709551616.0").as_bool(), Some(false), "u64::MAX is not 2^64");
    let shifted = eval_in(vm, "(-8i64) >> 1u64");
    assert_eq!(vm.bx.heap.pod_scalar_i64(shifted), Some(-4), "`>>` keeps the i64 left operand's type and sign");
    let min = eval_in(vm, "-9223372036854775808i64");
    assert_eq!(vm.bx.heap.pod_scalar_i64(min), Some(i64::MIN), "-9223372036854775808i64 is i64::MIN exactly");
    let max = eval_in(vm, "0xffff_ffff_ffff_ffff");
    assert_eq!(vm.bx.heap.pod_scalar_u64(max), Some(u64::MAX), "an unsuffixed literal above 2^53 keeps all 64 bits");
    assert_eq!(eval_in(vm, "0x1_0000_0000_0000").as_number(), Some(281474976710656.0), "an unsuffixed literal up to 2^53 is a plain number");
    assert_eq!(eval_in(vm, "-2147483648i32").as_i32(), Some(i32::MIN), "-2147483648i32 is an inline i32");
    for (source, bits) in [("-128i8", -128.0), ("-32768i16", -32768.0), ("0xffu8", 255.0), ("0xffffu16", 65535.0)] {
        let value = eval_in(vm, source);
        assert_eq!(vm.bx.heap.pod_scalar_number(value), Some(bits), "{source}: an exact scalar pod");
    }
}

#[test]
fn shader_ir_lowering_ptx_metal_spirv_wgsl() {
    use makepad_script::shader_ir_compute::*;
    const KERNEL: &str = "mask: 0xffff_ffff_ffff_ffffu64
out64: shader.buffer_rw(u64)
outs64: shader.buffer_rw(i64)
out32: shader.buffer_rw(u32)
main: fn() {
    let i = global_id().x
    self.out32[i] = 0x0f0f_0f0fu32
    self.out64[i] = self.mask
    self.out64[i + 1] = 0xffff_ffff_ffff_fffeu64
    self.outs64[i] = -9223372036854775808i64
    let b = 0b1010_0101u8
    let h = 0x7fffi16
    self.out32[i + 1] = u32(b) + u32(h)
    self.out64[i + 2] = !0x0f0f_0f0fu64
    self.out32[i + 2] = 0xff
}";
    let compile = |target: ComputeTarget| {
        let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        vm.capture_errors();
        let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\nlet k = {{\n{KERNEL}\n}}\nk");
        let value = vm.with_instruction_limit(5_000_000, |vm| vm.eval(ScriptMod::new("", "", "wide_kernel", 0, 0, &code, &[])));
        let errors = vm.take_errors();
        assert!(errors.is_empty(), "{target:?}: kernel evaluates: {errors:?}");
        vm.capture_errors();
        let kernel = compile_compute_kernel_result(&mut vm, value.as_object().expect("kernel object"), target)
            .view()
            .to_kernel()
            .unwrap_or_else(|e| panic!("{target:?}: {e}"));
        let errors = vm.take_errors();
        assert!(errors.is_empty(), "{target:?}: kernel compiles: {errors:?}");
        kernel.code
    };
    let KernelCode::Ptx(ptx) = compile(ComputeTarget::Ptx) else { panic!("expected PTX") };
    for text in ["mov.u32", "252645135", "mov.u64", "18446744073709551615", "18446744073709551614", "0x8000000000000000", "165", "32767"] {
        assert!(ptx.contains(text), "PTX carries {text}:\n{ptx}");
    }
    let KernelCode::Msl(msl) = compile(ComputeTarget::Msl) else { panic!("expected MSL") };
    for text in ["252645135u", "18446744073709551615UL", "18446744073709551614UL", "uchar(165)", "short(32767)", "(-9223372036854775807L - 1L)", "252645135UL"] {
        assert!(msl.contains(text), "Metal carries {text}:\n{msl}");
    }
    let KernelCode::Spirv(words) = compile(ComputeTarget::Spirv) else { panic!("expected SPIR-V") };
    assert!(words.windows(2).any(|w| w == [0xffff_ffff, 0xffff_ffff]), "SPIR-V carries u64::MAX as one 64-bit constant");
    assert!(words.windows(2).any(|w| w == [0, 0x8000_0000]), "SPIR-V carries i64::MIN as one 64-bit constant");

    // A draw shader on WGSL: typed literals keep their types and values.
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let code = "use mod.pod.*\nuse mod.math.*\nuse mod.shader\nlet sh = {\nvertex_pos: shader.vertex_position(vec4f)\npixel: shader.fragment_output(0, vec4f)\n\
        vertex: fn() { self.vertex_pos = vec4(0.25, 0.5, 0.75, 1.0) }\n\
        fragment: fn() { let a = 0x0f0f_0f0fu32\n let b = 0b1010u32\n let f = 1_000.5_f32\n self.pixel = vec4(f32(a ^ b) * f) }\n}\n\
        shader.test_compile_draw_source(sh, \"wgsl\", false)";
    let value = vm.with_instruction_limit(5_000_000, |vm| vm.eval(ScriptMod::new("", "", "wide_wgsl", 0, 0, code, &[])));
    let errors = vm.take_errors();
    let wgsl = vm.bx.heap.string_with(value, |_, s| s.to_string()).unwrap_or_default();
    assert!(errors.is_empty() && !wgsl.starts_with("ERRORS"), "WGSL compiles: {errors:?} {wgsl}");
    for text in ["252645135u", "10u", "1000.5f"] {
        assert!(wgsl.contains(text), "WGSL carries {text}:\n{wgsl}");
    }
}

/// `script_mod!` hands each Rust literal token over as written: every form
/// above is one Rust token, so a Rust source's Splash reads it exactly.
mod rust_literals {
    use makepad_script::*;
    script_mod! {
        let t = {
            mask: 0xffff_ffff_ffff_ffffu64
            a: 0x0f0f_0f0fu32
            b: 0b1010_0101u8
            c: 0o755i16
            d: 1_000.5_f32
            e: 1.25f64
            f: -9223372036854775808i64
            g: 10px
            h: #ff8040
            k: 0x1f
        }
        t
    }
}

#[derive(Script, ScriptHook)]
struct MaskHolder {
    #[live]
    mask: u64,
    #[live]
    a: u32,
    #[live]
    k: f64,
}

#[test]
fn script_mod_proc_macro_roundtrip() {
    let mut vm = vm();
    let vm = &mut vm;
    vm.capture_errors();
    let t = rust_literals::script_mod(vm);
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "the script_mod! block evaluates: {errors:?}");
    let obj = t.as_object().expect("the block's object");
    let field = |vm: &ScriptVm, name: LiveId| vm.bx.heap.value(obj, name.into(), NoTrap);
    assert_eq!(vm.bx.heap.pod_scalar_u64(field(vm, id!(mask))), Some(u64::MAX), "mask keeps all 64 bits");
    assert_eq!(field(vm, id!(a)).as_u32(), Some(0x0f0f_0f0f), "a is a u32");
    assert_eq!(vm.bx.heap.pod_scalar_number(field(vm, id!(b))), Some(165.0), "b is a u8");
    assert_eq!(vm.bx.heap.pod_scalar_number(field(vm, id!(c))), Some(493.0), "c is an i16");
    assert_eq!(field(vm, id!(d)).as_f32(), Some(1000.5), "d is an f32");
    assert_eq!(field(vm, id!(e)).as_number(), Some(1.25), "e is an f64");
    assert_eq!(vm.bx.heap.pod_scalar_i64(field(vm, id!(f))), Some(i64::MIN), "f is i64::MIN");
    assert_eq!(field(vm, id!(g)).as_number(), Some(10.0), "g is 10px");
    assert!(field(vm, id!(h)).as_color().is_some(), "h is a colour");
    assert_eq!(field(vm, id!(k)).as_number(), Some(31.0), "k is 0x1f");

    let mut holder = MaskHolder { mask: 0, a: 0, k: 0.0 };
    holder.script_apply(vm, &Apply::New, &mut Scope::empty(), t);
    assert_eq!(holder.mask, u64::MAX, "a #[live] u64 receives all 64 bits");
    assert_eq!((holder.a, holder.k), (0x0f0f_0f0f, 31.0), "the other fields apply");
}

#[test]
fn zero_with_registered_unit_starting_with_radix_letter() {
    let units = UnitTable::standard().with("ohm", 1.0, 1.0).with("bar", 100_000.0, 1.0);
    let ohm = units.lookup("ohm").unwrap();
    let bar = units.lookup("bar").unwrap();
    let mut tok = ScriptTokenizer::with_units(units);
    let mut vm = vm();
    tok.tokenize("0ohm 0bar 0o 0o_ 0o755 0o9", &mut vm.bx.heap);
    tok.finish(&mut vm.bx.heap);
    assert_eq!(tok.tokens.len(), 6);
    assert!(matches!(tok.tokens[0].token, ScriptToken::F64(v) if v == 0.0));
    assert_eq!(tok.tokens[0].unit, Some(ohm));
    assert!(matches!(tok.tokens[1].token, ScriptToken::F64(v) if v == 0.0));
    assert_eq!(tok.tokens[1].unit, Some(bar));
    assert!(matches!(tok.tokens[2].token, ScriptToken::InvalidNumber(InvalidNumberKind::EmptyDigits)));
    assert!(matches!(tok.tokens[3].token, ScriptToken::InvalidNumber(InvalidNumberKind::EmptyDigits)));
    assert!(matches!(tok.tokens[4].token, ScriptToken::U40(0o755)));
    assert!(matches!(tok.tokens[5].token, ScriptToken::InvalidNumber(InvalidNumberKind::InvalidDigit)));
}
