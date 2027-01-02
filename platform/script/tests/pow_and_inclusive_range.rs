//! `a ** b` (tighter than `*` and than a unary on its left, right
//! associative) and `a..=b`, in script and in shaders.

use makepad_script::*;

fn eval(code: &str, values: &[ScriptValue]) -> (ScriptValue, Vec<String>, ScriptVm<'static>) {
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.bx.captured_errors = Some(Vec::new());
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{code}\n;");
    let value = vm.with_instruction_limit(5_000_000, |vm| vm.eval(ScriptMod::new("", "", "pow_and_range", 0, 0, &code, values)));
    let mut errors: Vec<String> = vm.bx.captured_errors.take().unwrap().iter().map(|e| format!("{e:?}")).collect();
    errors.extend(vm.take_errors().iter().map(|e| format!("{e:?}")));
    (value, errors, vm)
}

fn number(code: &str) -> f64 {
    let (value, errors, _) = eval(code, &[]);
    assert!(errors.is_empty(), "{code}: {errors:?}");
    value.as_number().unwrap_or_else(|| panic!("{code}: no number: {value:?}"))
}

#[test]
fn power_binds_tighter_than_unary_and_groups_from_the_right() {
    for (code, want) in [
        ("2 ** 3", 8.0),
        ("2**3", 8.0),
        ("2 ** 3 ** 2", 512.0),
        ("(2 ** 3) ** 2", 64.0),
        ("-2 ** 2", -4.0),
        ("(-2) ** 2", 4.0),
        ("2 ** -3", 0.125),
        ("2 ** -1 ** 2", 0.5),
        ("2 ** -2 * 4 + 1", 2.0),
        ("-2 ** -2 * 4", -1.0),
        ("2 ** 3 ** 2 / 2 - 6", 250.0),
        ("let a = 3 let b = 4\na * b ** 2", 48.0),
        ("let a = 3 let b = 4\na ** 2 * b + 1", 37.0),
        ("let a = 3\n-a ** 2 + 1", -8.0),
        ("let a = 3\n10 - a ** 2", 1.0),
        ("let a = 3\n1 << a ** 2 - 8", 2.0),
        ("let o = {k: 3 v: [2, 4]}\no.v[1] ** o.k ** 2 / 2 ** 17", 2.0),
        ("let o = {k: 3}\n-o.k ** 2", -9.0),
        ("let f = |x| x ** 2\nf(3) ** f(1)", 9.0),
        ("let a = 2\na\n** 3", 8.0),
        ("let f = fn(a, b) { let c = a ** b ** 2 return -c ** 2 }\nf(2, 1)", -4.0),
        ("if 2 ** 2 == 4 && 3 ** 2 > 8 { 1 } else { 0 }", 1.0),
        ("9 ** 0.5", 3.0),
        ("0 ** 0", 1.0),
        ("2 ** (if true { 3 } else { 4 })", 8.0),
        ("let v = vec3(1, 2, -3) ** 2\nv.x + v.y * 10 + v.z * 100", 941.0),
        ("let v = 2 ** vec2(1, 3)\nv.x + v.y * 10", 82.0),
        ("if 3u64 ** 40u64 == 12157665459056928801u64 { 1 } else { 0 }", 1.0),
        ("if (-3i64) ** 3i64 == -27i64 && (-1i64) ** (-3i64) == -1i64 && 2i64 ** (-1i64) == 0i64 { 1 } else { 0 }", 1.0),
        // Neither a doc nor a block comment, nor a product, is a power.
        ("/** doc **x */ 2 * /* a ** b */ 3 /**/ * 1", 6.0),
        ("var a = 2\na *= 3\na", 6.0),
    ] {
        assert_eq!(number(code), want, "{code}");
    }
    assert_eq!(number("1.7 ** 2.3"), number("pow(1.7, 2.3)"));
}

/// A constant Rust value folds into the operator only where the immediate
/// holds it: a negative one stays an operand.
#[test]
fn a_negative_rust_value_stays_the_right_operand() {
    for (code, want) in [("2 ** @(0)", 0.25), ("3 * @(0)", -6.0), ("3 + @(0)", 1.0)] {
        let (value, errors, _) = eval(code, &[(-2.0f64).into()]);
        assert!(errors.is_empty(), "{code}: {errors:?}");
        assert_eq!(value.as_number(), Some(want), "{code}");
    }
}

#[test]
fn an_inclusive_range_visits_its_end() {
    for (code, want) in [
        ("var s = 0\nfor i in 1..=5 { s = s * 10 + i }\ns", 12345.0),
        ("var s = 0\nfor i in 1..5 { s = s * 10 + i }\ns", 1234.0),
        ("var s = 0\nfor i in (1..=5) { s = s * 10 + i }\ns", 12345.0),
        ("let r = 1..=5\nvar s = 0\nfor i in r { s = s * 10 + i }\ns", 12345.0),
        ("var s = 0\nfor i in (1..=5).step(2.0) { s = s * 10 + i }\ns", 135.0),
        ("var s = 0\nfor i in (0..=1).step(0.25) { s += i }\ns", 2.5),
        ("var s = 0\nfor i in 0..=2.5 { s = s * 10 + i + 1 }\ns", 123.0),
        ("var s = 0\nfor i in 3..=3 { s += i }\ns", 3.0),
        ("var s = 0\nfor i in -1..=1 { s += i + 2 }\ns", 6.0),
        ("var s = 0\nfor i in 4..=3 { s += 1 }\ns", 0.0),
        ("let n = 2\nvar s = 0\nfor i in 0..=n + 1 { s += i }\ns", 6.0),
        ("let r = 1..=5\nif r.inclusive { r.start * 10 + r.end } else { 0 }", 15.0),
    ] {
        assert_eq!(number(code), want, "{code}");
    }
}

const BACKENDS: [&str; 5] = ["metal", "hlsl", "glsl", "wgsl", "spirv"];

fn shader(backend: &str, body: &str) -> Result<String, String> {
    let code = format!(
        "let sh = {{\nvertex_pos: shader.vertex_position(vec4f)\npixel: shader.fragment_output(0, vec4f)\nu_n: shader.uniform(0.0)\n\
         vertex: fn() {{ self.vertex_pos = vec4(0.0, 0.0, 0.0, 1.0) }}\nfragment: fn() {{\n{body}\n}}\n}}\n\
         shader.test_compile_draw_source(sh, \"{backend}\", false)"
    );
    let (value, errors, vm) = eval(&code, &[]);
    let source = vm.bx.heap.string_with(value, |_, s| s.to_string()).unwrap_or_default();
    if errors.is_empty() && !source.is_empty() && !source.starts_with("ERRORS") { Ok(source) } else { Err(format!("{errors:?} {source}")) }
}

#[test]
fn a_shader_power_is_pow_or_a_product() {
    let general = "let v = vec2(self.u_n, 2.0) ** 2.5\nlet w = 2.0 ** vec2(self.u_n, 1.0)\nself.pixel = vec4(self.u_n ** self.u_n, v.x, w.y, 1.0)";
    // `x ** 2` of a negative x is x * x, where the backends' pow is undefined.
    let whole = "let v = (vec2(self.u_n, 2.0) - 0.5) ** 2\nlet i = i32(self.u_n) ** 3\nself.pixel = vec4(-self.u_n ** 5, v.x + self.u_n ** -2, float(i), 1.0)";
    for backend in BACKENDS {
        let source = shader(backend, general).unwrap_or_else(|e| panic!("{backend}: {e}"));
        let product = shader(backend, whole).unwrap_or_else(|e| panic!("{backend}: {e}"));
        if backend != "spirv" {
            assert_eq!(source.matches("pow(").count(), 3, "{backend}: {source}");
            assert!(!product.contains("pow("), "{backend}: {product}");
        }
    }
    let folded = shader("metal", "self.pixel = vec4(2.0 ** 3 ** 2, -2.0 ** 2, 2 ** -3, 1.0)").unwrap();
    assert!(folded.replace('f', "").contains("512.0, -4.0, 0.125, 1.0"), "{folded}");
    let refused = shader("metal", "let i = i32(self.u_n)\nlet k = i ** i\nself.pixel = vec4(0.0, 0.0, 0.0, 1.0)").unwrap_err();
    assert!(refused.contains("** takes floats"), "{refused}");
}

#[test]
fn a_shader_loop_counts_an_inclusive_range() {
    let body = |range: &str| format!("var s = 0.0\nfor i in {range} {{ s += self.u_n }}\nself.pixel = vec4(s, 0.0, 0.0, 1.0)");
    for backend in BACKENDS {
        let inclusive = shader(backend, &body("0..=4")).unwrap_or_else(|e| panic!("{backend}: {e}"));
        assert_eq!(inclusive, shader(backend, &body("0..5")).unwrap(), "{backend}");
        shader(backend, &body("0u..=u32(self.u_n)")).unwrap_or_else(|e| panic!("{backend}: {e}"));
    }
}
