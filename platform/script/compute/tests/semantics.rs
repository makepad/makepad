//! One reading of Splash operators in the VM, kernels (AIR) and shaders
//! (shader IR); the rules are `makepad_script::syntax`'s "What operators mean".

use makepad_script::*;
use makepad_script_compute::kernel::compile_with;
use makepad_script_compute::Backend;
use makepad_script_compute_sched::kernel::KernelExt;

/// `code`'s value in the VM, or the errors it raised.
fn vm(code: &str) -> Result<ScriptValue, String> {
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let value = vm.eval(ScriptMod::new("", "", "semantics", 0, 0, &code, &[]));
    let errors = vm.take_errors();
    if errors.is_empty() { Ok(value) } else { Err(format!("{errors:?}")) }
}

/// `expr` for elements 0..4 of a kernel, on every backend the same.
fn kernel(expr: &str) -> Vec<f32> {
    let src = format!("let v = input(f32)\nlet o = output(f32)\nlet T = [10.0, 20.0, 30.0]\nfn element(i) {{\n let a = 5.0\n let b = 2.0\n let z = float(i) * 0.0\n let n = i * 0\n o[i] = {expr}\n}}");
    let mut results = [Backend::Interp, Backend::Native].map(|backend| {
        let k = compile_with(&src, &[], backend).unwrap_or_else(|e| panic!("{expr}: {e:?}"));
        let mut out = vec![0.0f32; 4];
        let mut call = k.call();
        call.input("v", &[1.0f32, 2.0, 3.0]).unwrap();
        call.output("o", &mut out).unwrap();
        call.run(4).unwrap();
        drop(call);
        out
    }).into_iter();
    let (interp, native) = (results.next().unwrap(), results.next().unwrap());
    let bits = |v: &[f32]| v.iter().map(|x| if x.is_nan() { u32::MAX } else { x.to_bits() }).collect::<Vec<_>>();
    assert_eq!(bits(&interp), bits(&native), "{expr}");
    interp
}

/// The Metal source of a shader whose fragment gives `expr`, or its errors.
fn shader(expr: &str) -> String {
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\nlet sh = {{\nvertex_pos: shader.vertex_position(vec4f)\npixel: shader.fragment_output(0, vec4f)\na: shader.uniform(5.0)\nb: shader.uniform(2.0)\nvertex: fn() {{ self.vertex_pos = vec4(0.0, 0.0, 0.0, 1.0) }}\nfragment: fn() {{\nlet a = self.a\nlet b = self.b\nlet t = vec3(10.0, 20.0, 30.0)\nself.pixel = vec4({expr})\n}}\n}}\nshader.test_compile_draw_source(sh, \"metal\", false)");
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let value = vm.eval(ScriptMod::new("", "", "semantics", 0, 0, &code, &[]));
    let text = vm.bx.heap.string_with(value, |_, s| s.to_string()).unwrap_or_default();
    let errors = vm.take_errors();
    if errors.is_empty() { text } else { format!("ERRORS {errors:?}") }
}

#[test]
fn unary_minus_binds_tighter_than_every_binary_operator() {
    for (plain, grouped, other) in [
        ("-a - b", "(-a) - b", "-(a - b)"),
        ("-a + b", "(-a) + b", "-(a + b)"),
        ("-a * b + 1.0", "((-a) * b) + 1.0", "-(a * b + 1.0)"),
        ("-a / b - 1.0", "((-a) / b) - 1.0", "-(a / b - 1.0)"),
        ("b * -a - b", "(b * (-a)) - b", "b * (-(a - b))"),
    ] {
        let value = |e: &str| vm(&format!("let a = 5.0\nlet b = 2.0\n{e}")).unwrap().as_number().unwrap() as f32;
        assert_eq!(value(plain), value(grouped), "{plain}");
        assert_ne!(value(plain), value(other), "{plain}");
        assert_eq!(kernel(plain)[0], value(plain), "{plain}");
        let text = shader(plain);
        assert!(!text.starts_with("ERRORS") && !text.is_empty(), "{plain}: {text}");
        assert_eq!(text, shader(grouped), "{plain}");
        assert_ne!(text, shader(other), "{plain}");
    }
}

#[test]
fn division_by_zero_is_ieee_for_floats_and_zero_for_kernel_ints() {
    for expr in ["a / z", "-a / z", "z / z", "a % z"] {
        let v = vm(&format!("let a = 5.0\nlet z = 0.0\n{expr}")).unwrap().as_number().unwrap() as f32;
        let k = kernel(expr)[0];
        assert!(v == k || v.is_nan() && k.is_nan(), "{expr}: VM {v}, kernel {k}");
    }
    assert_eq!(kernel("float((i + 7) / n)"), [0.0; 4]);
    assert_eq!(kernel("float((i + 7) % n)"), [7.0, 8.0, 9.0, 10.0]);
    // A script number is an f64, whole or not.
    assert_eq!(vm("7 / 0").unwrap().as_number(), Some(f64::INFINITY));
    assert!(vm("7 % 0").unwrap().as_number().unwrap().is_nan());
    let refused = shader("float(7 / 0)");
    assert!(refused.contains("integer division by zero"), "{refused}");
}

#[test]
fn an_index_out_of_range_never_leaves_its_array() {
    for index in ["-1", "3", "1.5"] {
        let e = vm(&format!("let t = [10.0, 20.0, 30.0]\nt[{index}]")).expect_err(index);
        assert!(e.contains("array index"), "{e}");
    }
    // A kernel's own array wraps; a host buffer (3 values here) gives
    // its last value past either end (the index clamps as unsigned).
    assert_eq!(kernel("T[i - 1]"), [30.0, 10.0, 20.0, 30.0]);
    assert_eq!(kernel("T[4]"), [20.0; 4]);
    assert_eq!(kernel("v[i * 2 - 1]"), [3.0, 2.0, 3.0, 3.0]);
    // A shader's constant index is refused, a computed one clamps.
    let refused = shader("t[3]");
    assert!(refused.contains("out of bounds for length 3"), "{refused}");
    let clamped = shader("t[int(a)]");
    assert!(clamped.contains("clamp("), "{clamped}");
}
