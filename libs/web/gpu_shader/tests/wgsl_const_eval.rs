#![forbid(unsafe_code)]

//! WGSL const-expression evaluation and folding: AbstractInt / AbstractFloat arithmetic at full
//! 64-bit range and precision, `frexp` / `ldexp`, matrices and swizzles, the evaluation errors
//! that fail shader creation (and the operand shapes that do not fold), and the abstract-number
//! snippets the WebGPU CTS compiles (folded before any backend sees a 64-bit number), plus
//! module `const` arrays indexed at run time.

use std::collections::HashMap;

use makepad_web_gpu_shader::wgsl_check::{resolve_wgsl_type, WgslType};
use makepad_web_gpu_shader::wgsl_const::{frexp_f64, ldexp_f64, CVal, ConstEval, ConstScope, Eval, Fault};
use makepad_web_gpu_shader::wgsl_lex::lex_wgsl;
use makepad_web_gpu_shader::wgsl_parse::parse_wgsl;
use makepad_web_gpu_shader::{compile_wgsl_module, CompiledShaderBlob, ShaderCompileLimits, ShaderTargetDialect};

const LIMITS: ShaderCompileLimits = ShaderCompileLimits::DEFAULT;

struct Scope(HashMap<String, CVal>);

impl ConstScope for Scope {
    fn ident(&self, name: &str) -> Option<&CVal> {
        self.0.get(name)
    }
    fn resolve(&self, ty: &makepad_web_gpu_shader::wgsl_ast::WgslTypeExpr) -> Option<WgslType> {
        resolve_wgsl_type(ty, &HashMap::new(), &HashMap::new(), &HashMap::new()).ok()
    }
}

/// Evaluates each module `const` of `src` in order (each may use the ones before it).
fn eval_consts(src: &str) -> HashMap<String, Eval<CVal>> {
    let ast = parse_wgsl(&lex_wgsl(src).expect("lex"), &LIMITS).expect("parse");
    let mut scope = Scope(HashMap::new());
    let mut out = HashMap::new();
    for c in &ast.consts {
        let v = ConstEval::new(&scope).eval(&c.init);
        if let Ok(v) = &v {
            scope.0.insert(c.name.clone(), v.clone());
        }
        out.insert(c.name.clone(), v);
    }
    out
}

fn is_error(v: &Eval<CVal>) -> bool {
    matches!(v, Err(Fault::Error(_)))
}

/// The shader-creation error `compile_wgsl_module` reports for `src`.
fn module_error(src: &str) -> String {
    match compile_wgsl_module(src, None, &[], ShaderTargetDialect::Msl, &LIMITS) {
        Err(e) => format!("{e:?}"),
        Ok(_) => panic!("expected a shader-creation error:\n{src}"),
    }
}

fn msl(src: &str) -> String {
    match compile_wgsl_module(src, Some("main"), &[], ShaderTargetDialect::Msl, &LIMITS) {
        Ok(m) => match m.blob {
            CompiledShaderBlob::Text(t) => t,
            CompiledShaderBlob::SpirV(_) => panic!("expected MSL text"),
        },
        Err(e) => panic!("compile failed: {e:?}\n{src}"),
    }
}

#[test]
fn wgsl_const_eval_abstract_numbers() {
    let v = eval_consts(
        r#"
        const frx = frexp(1.5);
        const sub = frexp(abs(-3.0e-310));
        const ld = ldexp(0.5, 53);
        const cmp = (-1) == 4611686018427387903;
        const lt = 4611686018427387903 < 9223372036854775807;
        const amin = abs(-9223372036854775807 - 1);
        const high = bitcast<u32>(i32(amin >> 32)) & 0xFFFFFFFF;
        const low = bitcast<u32>((amin & 0x7FFFFFFF)) | (amin & (1 << 31));
        const sh = 1 << 31;
        const mv = mat2x2(1.0, 2.0, 3.0, 4.0) * vec2(1.0, 1.0);
        const sw = vec3(1, 2, 3).zy;
        const mixed = 1 + 2.5;
        const neg_u = u32(-1);
        const i32_overflow = 2147483647i + 1i;
        const ac = acos(0.5);
        const arr = array(1, 2.5, 3)[2];
        const sel = select(1u, 2u, 0.5 < 1.0);
        const rem = 7.5 % 2.0;
        const f32_typed = 0.5f * 3;
        "#,
    );
    let get = |n: &str| v.get(n).cloned().unwrap_or_else(|| panic!("no const {n}")).ok();
    assert_eq!(
        get("frx"),
        Some(CVal::Struct(vec![("fract", CVal::AFloat(0.75)), ("exp", CVal::AInt(1))])),
        "frexp(1.5) = 0.75 * 2^1"
    );
    match get("sub") {
        Some(CVal::Struct(f)) => match (&f[0].1, &f[1].1) {
            (CVal::AFloat(fr), CVal::AInt(e)) => {
                assert!((0.5..1.0).contains(fr), "subnormal frexp fract {fr} in [0.5, 1)");
                assert_eq!(ldexp_f64(*fr, *e), 3.0e-310, "subnormal frexp round-trips");
            }
            other => panic!("subnormal frexp fields: {other:?}"),
        },
        other => panic!("subnormal frexp: {other:?}"),
    }
    assert_eq!(get("ld"), Some(CVal::AFloat(4503599627370496.0)), "ldexp(0.5, 53) = 2^52");
    assert_eq!(get("cmp"), Some(CVal::Bool(false)), "AbstractInt == keeps all 64 bits");
    assert_eq!(get("lt"), Some(CVal::Bool(true)), "AbstractInt < keeps all 64 bits");
    assert_eq!(get("amin"), Some(CVal::AInt(i64::MIN)), "abs(i64::MIN) wraps to itself");
    assert_eq!(get("high"), Some(CVal::U32(0x8000_0000)), "high word of i64::MIN");
    assert_eq!(get("low"), Some(CVal::U32(0)), "low word of i64::MIN: u32 | AbstractInt is u32");
    assert_eq!(get("sh"), Some(CVal::AInt(1 << 31)), "1 << 31 as AbstractInt does not overflow");
    assert_eq!(get("mv"), Some(CVal::Vec(vec![CVal::AFloat(4.0), CVal::AFloat(6.0)])), "mat * vec sums columns");
    assert_eq!(get("sw"), Some(CVal::Vec(vec![CVal::AInt(3), CVal::AInt(2)])), "swizzle .zy");
    assert_eq!(get("mixed"), Some(CVal::AFloat(3.5)), "AbstractInt + AbstractFloat is AbstractFloat");
    assert!(is_error(&v["neg_u"]), "u32(-1) is out of range: a shader-creation error");
    assert_eq!(get("i32_overflow"), Some(CVal::I32(i32::MIN)), "concrete i32 arithmetic wraps");
    match get("ac") {
        Some(CVal::AFloat(x)) => assert!((x - std::f64::consts::FRAC_PI_3).abs() < 1e-15, "acos(0.5) = {x}"),
        other => panic!("acos(0.5): {other:?}"),
    }
    assert_eq!(get("arr"), Some(CVal::AFloat(3.0)), "array(1, 2.5, 3) is array<AbstractFloat>");
    assert_eq!(get("sel"), Some(CVal::U32(2)), "select(f, t, true) = t");
    assert_eq!(get("rem"), Some(CVal::AFloat(1.5)), "7.5 % 2.0");
    assert_eq!(get("f32_typed"), Some(CVal::F32(1.5)), "f32 * AbstractInt is f32");
    assert_eq!(frexp_f64(-0.0), (-0.0, 0), "frexp(0) keeps the zero");
}

/// The CTS's `abstractFloatSnippet` for `1.5 + 2.25` (3.75 = 0x400E0000_00000000).
const AF_SNIPPET: &str = r#"
struct AF { low: u32, high: u32 };
struct Output { @size(8) value: AF };
@group(0) @binding(0) var<storage, read_write> outputs: array<Output, 1>;
@compute @workgroup_size(1)
fn main() {
  {
    const kExponentBias = 1022;
    const subnormal_or_zero : bool = ((1.5) + (2.25) <= 2.2250738585072009e-308) && ((1.5) + (2.25) >= -2.2250738585072009e-308);
    const sign_bit : u32 = select(0, 0x80000000, (1.5) + (2.25) < 0);
    const f = frexp(abs((1.5) + (2.25)));
    const f_fract = select(f.fract, 0, subnormal_or_zero);
    const f_exp = select(f.exp, -kExponentBias, subnormal_or_zero);
    const exponent_bits : u32 = (f_exp + kExponentBias) << 20;
    const high_mantissa = ldexp(f_fract, 21);
    const high_mantissa_bits : u32 = u32(ldexp(f_fract, 21)) & 0x000fffff;
    const low_mantissa = f_fract - ldexp(floor(high_mantissa), -21);
    const low_mantissa_bits = u32(ldexp(low_mantissa, 53));
    outputs[0].value.high = sign_bit | exponent_bits | high_mantissa_bits;
    outputs[0].value.low = low_mantissa_bits;
  }
}
"#;

/// The CTS's `abstractIntSnippet` for `abs(i64::MIN)`, and a comparison of two AbstractInts
/// that agree in their low 32 bits.
const AI_SNIPPET: &str = r#"
struct AI { low: u32, high: u32 };
struct Output { @size(8) value: AI };
@group(0) @binding(0) var<storage, read_write> outputs: array<Output, 2>;
@compute @workgroup_size(1)
fn main() {
  {
    outputs[0].value.high = bitcast<u32>(i32(abs(-9223372036854775807 - 1) >> 32)) & 0xFFFFFFFF;
    const low_sign = (abs(-9223372036854775807 - 1) & (1 << 31));
    outputs[0].value.low = bitcast<u32>((abs(-9223372036854775807 - 1) & 0x7FFFFFFF)) | low_sign;
  }
  outputs[1].value.low = select(0u, 1u, (-1) == 4611686018427387903);
}
"#;

/// The CTS's "loop" const-input shader: a module `const` array indexed by a loop counter.
const CONST_ARRAY: &str = r#"
struct Output { @size(4) value: u32 };
@group(0) @binding(0) var<storage, read_write> outputs: array<Output, 3>;
const values = array(abs(5u), max(3u, 2u), 7u);
@compute @workgroup_size(1)
fn main() {
  for (var i = 0u; i < 3; i++) {
    outputs[i].value = values[i];
  }
}
"#;

#[test]
fn wgsl_const_fold_cts_abstract_snippets() {
    let af = msl(AF_SNIPPET);
    assert!(af.contains("1074659328u"), "3.75's high word 0x400E0000 is folded into the store:\n{af}");
    assert!(!af.contains("frexp") && !af.contains("ldexp"), "no abstract builtin reaches MSL:\n{af}");

    let ai = msl(AI_SNIPPET);
    assert!(ai.contains("2147483648u"), "abs(i64::MIN)'s high word 0x80000000 is folded:\n{ai}");
    assert!(!ai.contains("9223372036854775807") && !ai.contains("4611686018427387903"), "no 64-bit literal reaches MSL:\n{ai}");

    let arr = msl(CONST_ARRAY);
    for v in ["5u", "3u", "7u"] {
        assert!(arr.contains(v), "the folded const array holds {v}:\n{arr}");
    }
}

#[test]
fn wgsl_const_eval_errors_bounds_and_shapes() {
    let v = eval_consts(
        r#"
        const ai_overflow = 9223372036854775807 + 1;
        const ai_neg_overflow = -(-9223372036854775807 - 1);
        const div0 = 1 / 0;
        const imin = -2147483647i - 1i;
        const idiv = imin / -1i;
        const shift_far = 1u << 32u;
        const shift_lose = 0x80000000u << 1u;
        const shift_sign = 1i << 31u;
        const ld_big = ldexp(1.0, 1025);
        const ld_zero = ldexp(0.0, 1025);
        const ld_f32 = ldexp(0.0f, 129);
        const ld_tiny = ldexp(1.0, -9223372036854775807);
        const f32_inf = 3.0e38f * 10.0f;
        const sqrt_neg = sqrt(-1.0);
        const oob = array(1, 2, 3)[3];
        const wrap_u = 0u - 1u;
        const f32_sat = u32(1e20f);
        const i32_sat = i32(3e9f);
        const af_exact = u32(4294967295.0);
        const bc_neg = bitcast<u32>(-1);
        const bc_i32 = bitcast<u32>(-1i);
        const sel_bad = select(1, 2, vec2(true, false));
        const mat_bad = mat2x2(1.0, 2.0, 3.0, 4.0) * vec3(1.0, 1.0, 1.0);
        const swz_mixed = vec3(1, 2, 3).xg;
        const a0 = array(1, 1, 1, 1, 1, 1, 1, 1);
        const a1 = array(a0, a0, a0, a0, a0, a0, a0, a0);
        const a2 = array(a1, a1, a1, a1, a1, a1, a1, a1);
        const a3 = array(a2, a2, a2, a2, a2, a2, a2, a2);
        const a4 = array(a3, a3, a3, a3, a3, a3, a3, a3);
        const a5 = array(a4, a4, a4, a4, a4, a4, a4, a4);
        const a4_elem = a4[7][7][7][7][7];
        "#,
    );
    for name in [
        "ai_overflow", "ai_neg_overflow", "div0", "idiv", "shift_far", "shift_lose", "shift_sign", "ld_big", "ld_zero",
        "ld_f32", "f32_inf", "sqrt_neg", "oob", "bc_neg", "a5",
    ] {
        assert!(is_error(&v[name]), "{name} is a shader-creation error, got {:?}", v[name]);
    }
    for name in ["sel_bad", "mat_bad", "swz_mixed"] {
        assert_eq!(v[name], Err(Fault::NotConst), "{name}: no such overload or swizzle, not folded");
    }
    let get = |n: &str| v[n].clone().ok();
    assert_eq!(get("ld_tiny"), Some(CVal::AFloat(0.0)), "a huge negative ldexp exponent is zero, at once");
    assert_eq!(get("wrap_u"), Some(CVal::U32(u32::MAX)), "concrete u32 arithmetic wraps");
    assert_eq!(get("f32_sat"), Some(CVal::U32(4_294_967_040)), "f32 to u32 saturates to the largest f32 below 2^32");
    assert_eq!(get("i32_sat"), Some(CVal::I32(2_147_483_520)), "f32 to i32 saturates to the largest f32 below 2^31");
    assert_eq!(get("af_exact"), Some(CVal::U32(u32::MAX)), "AbstractFloat to u32 converts exactly");
    assert_eq!(get("bc_i32"), Some(CVal::U32(u32::MAX)), "bitcast<u32>(-1i) reinterprets");
    assert_eq!(get("a4_elem"), Some(CVal::AInt(1)), "an element of a 32768-scalar constant");

    // ldexp rounds once into the subnormals (ties to even) and overflows to infinity.
    let tiny = f64::from_bits(1);
    assert_eq!(ldexp_f64(1.5, -1074), 2.0 * tiny, "1.5 units of 2^-1074 round to 2");
    assert_eq!(ldexp_f64(1.0, -1075), 0.0, "half a unit ties to even zero");
    assert_eq!(ldexp_f64(0.75, -1073), 2.0 * tiny, "1.5 units again, from another exponent");
    assert_eq!(ldexp_f64(1.0, -1022), f64::MIN_POSITIVE, "the smallest normal is exact");
    assert_eq!(ldexp_f64(-1.0, 1024), f64::NEG_INFINITY, "past the f64 range is an infinity");
    assert_eq!(ldexp_f64(1.0, i64::MAX), f64::INFINITY, "a huge exponent is an infinity, at once");
}

#[test]
fn wgsl_const_errors_fail_shader_creation() {
    let main = "@compute @workgroup_size(1) fn main() {}";
    for (src, what) in [
        (format!("const x: u32 = -1;\n{main}"), "a typed const out of its range"),
        (format!("const x = 9223372036854775807 + 1;\n{main}"), "AbstractInt overflow"),
        (format!("const x = ldexp(0.0, 1025);\n{main}"), "an ldexp exponent past the bias"),
        ("@compute @workgroup_size(1) fn main() { let y: u32 = -1; }".to_string(), "an abstract literal out of u32"),
        ("@compute @workgroup_size(1) fn main() { const z = 1 / 0; }".to_string(), "a function const dividing by zero"),
        ("@compute @workgroup_size(0) fn main() {}".to_string(), "a zero workgroup size"),
        (format!("const a = b;\nconst b = a;\n@compute @workgroup_size(1) fn main() {{ let x = a; }}"), "a self-referential const"),
    ] {
        let err = module_error(&src);
        assert!(err.contains("ShaderCompile"), "{what}: {err}");
    }
    // A long operator chain is bounded in the parser, before any recursive pass sees it.
    let chain = format!("const d = 1{};\n{main}", " + 1".repeat(600));
    assert!(module_error(&chain).contains("deeper than"), "a 600-link chain is too deep");
    // max(257, 1) folds: the module keeps the declared size for the pipeline's limit check.
    let wg = compile_wgsl_module("@compute @workgroup_size(max(257, 1), 2) fn main() {}", None, &[], ShaderTargetDialect::Msl, &LIMITS)
        .expect("an over-limit workgroup size is a pipeline error, not a module error");
    assert_eq!(wg.reflection.entry_points[0].workgroup_size, [257, 2, 1], "workgroup_size(max(257, 1), 2)");
}
