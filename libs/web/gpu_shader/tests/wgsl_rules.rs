#![forbid(unsafe_code)]

//! WGSL declaration, type, statement and behaviour rules, and the lowering of pointers,
//! handles, private variables and evaluation order into what every backend can express.

use makepad_web_gpu_shader::{compile_wgsl_module, validate_wgsl_module, CompiledShaderBlob, ShaderCompileLimits, ShaderTargetDialect};

const LIMITS: ShaderCompileLimits = ShaderCompileLimits::DEFAULT;

/// Whether each module creates a shader.
fn check<S: AsRef<str>>(cases: &[(&str, bool, S)]) {
    check_for("", cases);
}

/// `check`, where the errors say `why`.
fn check_for<S: AsRef<str>>(why: &str, cases: &[(&str, bool, S)]) {
    let mut wrong = String::new();
    for (what, valid, src) in cases {
        let src = src.as_ref();
        match (validate_wgsl_module(src, ShaderTargetDialect::Msl, &LIMITS), valid) {
            (Err(e), true) => wrong += &format!("\n{what}: {e:?}\n    {src}"),
            (Ok(_), false) => wrong += &format!("\n{what}: expected a shader-creation error\n    {src}"),
            (Err(e), false) if !format!("{e:?}").contains(why) => wrong += &format!("\n{what}: {e:?}, not '{why}'\n    {src}"),
            _ => {}
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// `check`, for the statements of a helper.
fn check_body(cases: &[(&str, bool, &str)]) {
    check(&cases.iter().map(|(what, valid, body)| (*what, *valid, format!("fn f(p: i32) {{ {body} }}"))).collect::<Vec<_>>());
}

/// The Metal text of `main`, once every backend has accepted it.
fn msl(src: &str) -> String {
    let compile = |dialect| match compile_wgsl_module(src, Some("main"), &[], dialect, &LIMITS) {
        Ok(module) => module.blob,
        Err(e) => panic!("{dialect:?}: {e:?}\n{src}"),
    };
    compile(ShaderTargetDialect::SpirV);
    compile(ShaderTargetDialect::Hlsl);
    match compile(ShaderTargetDialect::Msl) {
        CompiledShaderBlob::Text(text) => text,
        _ => panic!("expected Metal text"),
    }
}

/// `what` appears in `text` in this order.
fn in_order(text: &str, what: &[&str]) {
    let mut rest = text;
    for part in what {
        let Some(at) = rest.find(part) else { panic!("missing `{part}` (in order {what:?}) in:\n{text}") };
        rest = &rest[at + part.len()..];
    }
}

#[test]
fn declarations_resolve_in_dependency_order() {
    check(&[
        ("uses before declarations", true, "var<private> v: array<S, N>; const N = M + 1; const M = 2; struct S { a: A } alias A = vec4f; fn f() { v[0].a.x = 1; }"),
        ("alias cycle", false, "alias A = B; alias B = A;"),
        ("struct cycle", false, "struct S { a: T } struct T { a: array<S, 2> }"),
        ("const cycle", false, "const A = B; const B = A;"),
        ("const cycle through a type", false, "const A = array<i32, A>()[0];"),
        ("const of an override", false, "override O: i32 = 1; const A = O;"),
        ("recursion", false, "fn a() { b(); } fn b() { a(); }"),
        ("global shadowed by a local", true, "const A = 1; fn f() { let A = A + 1; _ = A; }"),
        ("const_assert", true, "const A = 2; const_assert A * 2 == 4; fn f() { const B = A; const_assert B == 2; }"),
        ("failing const_assert", false, "const_assert 1 > 2;"),
        ("failing local const_assert", false, "fn f() { const B = 1; const_assert B == 2; }"),
        ("reserved word", false, "fn f() { let target = 1; }"),
        ("keyword as a name", false, "var<private> const_assert: i32;"),
        ("const_assert of a run-time value", false, "fn f(p: i32) { const_assert p == 2; }"),
    ]);
}

#[test]
fn struct_and_variable_types_fit_their_address_space() {
    check(&[
        (true, "@group(0) @binding(0) var<storage> s: R;"),
        (true, "@group(0) @binding(1 + 2) var<uniform> s: array<vec4f, 4>;"),
        (true, "var<workgroup> s: array<atomic<u32>, 4>;"),
        (true, "var<private> s: bool = true;"),
        (false, "var<private> s: R;"),
        (false, "var<private> s: atomic<u32>;"),
        (false, "@group(0) @binding(0) var<storage> s: B;"),
        (false, "@group(0) @binding(0) var<uniform> s: R;"),
        (false, "@group(0) @binding(0) var<storage> s: atomic<u32>;"),
        (false, "@group(0) var<storage> s: u32;"),
        (false, "var<storage> s: u32;"),
        (false, "@group(0) @binding(0) var<private> s: u32;"),
        (false, "var<workgroup> s: u32 = 1;"),
        (false, "@group(0) @binding(-1) var<uniform> s: vec4f;"),
    ].map(|(valid, decl)| (decl, valid, format!("struct R {{ n: u32, a: array<vec4f> }} struct B {{ b: bool }} {decl}"))));
    check(&[
        ("const layout attributes", true, "const N = 8; struct S { @align(N * 2) a: f32, @size(N + N) b: f32, c: f32 } @group(0) @binding(0) var<storage> s: S;"),
        ("align that is no power of two", false, "struct S { @align(12) a: f32 }"),
        ("align below the natural one", false, "struct S { @align(4) a: vec4f } @group(0) @binding(0) var<storage> s: S;"),
        ("size below the natural one", false, "struct S { @size(8) a: vec4f }"),
        ("runtime array before the end", false, "struct S { a: array<u32>, b: u32 }"),
        ("empty struct", false, "struct S {}"),
        ("duplicate member", false, "struct S { a: u32, a: f32 }"),
        ("repeated attribute", false, "struct S { @size(8) @size(8) a: u32 }"),
        ("negative array size", false, "var<private> a: array<u32, -1>;"),
        ("vector of vectors", false, "var<private> a: vec2<vec2f>;"),
        ("struct type of an initializer", true, "struct S { a: i32 } var<private> s = S(1); fn f() -> i32 { return s.a; }"),
        ("array type of an initializer", true, "struct S { a: i32 } var<private> s = array(S(1), S(2)); fn f() -> i32 { return s[1].a; }"),
        ("matrix type of an initializer", true, "var<private> m = mat2x3f(); fn f() -> vec3f { return m[1]; }"),
    ]);
    check(&[
        ("sampled texture of an alias", true, "alias T = u32; @group(0) @binding(0) var t: texture_2d<T>; fn f() -> vec4u { return textureLoad(t, vec2i(), 0); }"),
        ("sampled texture of bools", false, "@group(0) @binding(0) var t: texture_2d<bool>;"),
        ("write to an override", false, "override n: i32; fn f() { n++; }"),
        ("texel outside of a texture", true, "@group(0) @binding(0) var t: texture_storage_1d<r32uint, write>; fn f() { textureStore(t, -1, vec4u()); }"),
        ("texels outside of other textures", true, "@group(0) @binding(0) var t: texture_storage_2d<r32uint, write>; @group(0) @binding(1) var a: texture_storage_2d_array<r32uint, write>;
            @group(0) @binding(2) var v: texture_storage_3d<r32uint, write>; @group(0) @binding(3) var s: texture_2d<f32>;
            fn f() { textureStore(t, vec2(-1, -1), vec4u()); textureStore(a, vec2(-1), -1, vec4u()); textureStore(v, vec3(-1), vec4u()); _ = textureLoad(s, vec2(-1), -1); }"),
        ("load through a pointer parameter", true, "var<workgroup> w: i32; fn g(a: ptr<workgroup, i32>) -> i32 { return *a + workgroupUniformLoad(a); } fn f() { _ = g(&w); }"),
    ]);
    // An override sizes a workgroup variable's own array, under any name.
    check(&[
        ("by its type", true, "var<workgroup> w: array<u32, N>;"),
        ("by an alias of an alias", true, "alias B = A; alias A = array<u32, N>; var<workgroup> w: B; fn f(p: ptr<workgroup, A>) -> u32 { return p[0]; } fn g() { _ = f(&w); }"),
        ("unused alias", true, "alias A = array<u32, N * 2>;"),
        ("private variable", false, "alias A = array<u32, N>; var<private> w: A;"),
        ("local variable", false, "fn f() { var a: A; } alias A = array<u32, N>;"),
        ("constructor", false, "alias A = array<u32, N>; fn f() -> u32 { return A()[0]; }"),
        ("element", false, "alias A = array<u32, N>; var<workgroup> w: array<A, 2>;"),
        ("member", false, "alias A = array<u32, N>; struct S { a: A }"),
    ].map(|(name, valid, decls)| (name, valid, format!("override N = 4; {decls}"))));
    check(&[
        ("length from a member", true, "struct A { n: i32 } struct B { a: array<i32, A().n + 1> } alias C = array<i32, T(2)>; alias T = i32;"),
        ("length that is a float", false, "alias A = array<u32, max(1f, 2f)>;"),
        ("length a pipeline still gives", true, "override N = 0; alias A = array<u32, N>; alias B = array<u32, vec2(N).x - 1>; var<workgroup> w: A; fn f() -> u32 { return w[5]; }"),
        ("length past any limit until a pipeline gives it", true, "override N = 99999999; var<workgroup> w: array<u32, N>; fn f() -> u32 { return w[5]; }"),
        ("constant length past the limit", false, "var<workgroup> w: array<u32, 99999999>;"),
    ]);
}

#[test]
fn nesting_and_members_reach_the_guaranteed_limits() {
    // The function's own braces count.
    let nested = |n: usize| format!("@compute @workgroup_size(1) fn main() {{ {} {} }}", "if true {".repeat(n - 1), "}".repeat(n - 1));
    let chained = format!("fn f(a: i32) -> i32 {{ if a == 0 {{ return 1; }} {} return 0; }}", "else if a == 1 { return 2; }".repeat(100));
    let members = |n: usize| format!("struct S {{ {} }} var<private> s: S; fn f() -> i32 {{ return s.m1; }}", (0..n).map(|i| format!("m{i}: i32,")).collect::<String>());
    check(&[
        ("deepest statements", true, nested(127)),
        ("deeper statements", false, nested(128)),
        ("long chain", true, chained),
        ("most members", true, members(1023)),
    ]);
}

#[test]
fn declarations_hide_predeclared_names() {
    check(&[
        ("array in the module", false, "var<private> array: i32; fn f() { _ = array<i32, 2>(1, 2); }"),
        ("bitcast in the module", false, "fn bitcast() {} fn f() { _ = bitcast<i32>(1u); }"),
        ("texture type", false, "var<private> texture_2d: f32; @group(0) @binding(0) var t: texture_2d<f32>;"),
        ("sampler type", false, "var<private> sampler: f32; @group(0) @binding(0) var s: sampler;"),
        ("depth texture type", false, "fn texture_depth_2d() {} @group(0) @binding(0) var t: texture_depth_2d;"),
        ("handle type in a function", true, "@group(0) @binding(0) var t: texture_depth_2d; fn f() { let texture_depth_2d = 4; }"),
        ("atomic", false, "const atomic = 1; var<workgroup> w: atomic<i32>;"),
        ("access mode", false, "var<private> read: i32; @group(0) @binding(0) var<storage, read> s: i32;"),
        ("names that hide nothing used", true, "var<private> read: i32; const atomic = 1; fn f() -> bool { let array = read; return read > array; }"),
    ]);
    check_body(&[
        ("array in the function", false, "let array = 4; _ = array<i32, 2>(1, 2);"),
        ("bitcast in the function", false, "let bitcast = 4; _ = bitcast<i32>(1u);"),
        ("array of another block", true, "{ let array = 4; _ = array; } _ = array<i32, 2>(1, 2);"),
    ]);
}

#[test]
fn entry_points_declare_their_interface() {
    check(&[
        ("invariant member that is no position", false, "struct S { @invariant a: vec4f } @group(0) @binding(0) var<storage> s: S;"),
        ("compute", true, "const N = 4; @compute @workgroup_size(N, N / 2) fn main(@builtin(local_invocation_index) i: u32) {}"),
        ("compute without a size", false, "@compute fn main() {}"),
        ("size without compute", false, "@workgroup_size(1) fn main() {}"),
        ("mixed size types", false, "@compute @workgroup_size(1u, 1i) fn main() {}"),
        ("zero size", false, "@compute @workgroup_size(0) fn main() {}"),
        ("two stages", false, "@compute @fragment @workgroup_size(1) fn main() {}"),
        ("vertex without a position", false, "@vertex fn main() -> @location(0) vec4f { return vec4f(); }"),
        ("built-in of another stage", false, "@compute @workgroup_size(1) fn main(@builtin(position) p: vec4f) {}"),
        ("built-in of another type", false, "@fragment fn main(@builtin(position) p: vec3f) {}"),
        ("input without attributes", false, "@fragment fn main(p: vec4f) {}"),
        ("attributes on a helper", false, "fn f(@location(0) p: vec4f) {}"),
        ("repeated location", false, "@fragment fn main(@location(0) a: f32, @location(0) b: f32) {}"),
        ("smooth integer varying", false, "@fragment fn main(@location(0) a: u32) {}"),
        ("flat integer varying", true, "@fragment fn main(@location(0) @interpolate(flat) a: u32) {}"),
        ("invariant without position", false, "@fragment fn main(@location(0) @invariant a: f32) {}"),
        ("called entry point", false, "@fragment fn main() {} fn f() { main(); }"),
        ("workgroup memory in a fragment", false, "var<workgroup> w: u32; fn f() -> u32 { return w; } @fragment fn main() { _ = f(); }"),
        ("atomics in a vertex shader", false, "@group(0) @binding(0) var<storage, read_write> a: atomic<u32>;
            @vertex fn main() -> @builtin(position) vec4f { atomicStore(&a, 1); return vec4f(); }"),
        ("storage texture in a vertex shader", false, "@group(0) @binding(0) var t: texture_storage_2d<r32uint, write>; @vertex fn main() -> @builtin(position) vec4f { _ = t; return vec4f(); }"),
        ("discard in a helper of a fragment", true, "fn f() { discard; } @fragment fn main() { f(); }"),
        ("discard outside a fragment", false, "fn f() { discard; } @compute @workgroup_size(1) fn main() { f(); }"),
        ("binding of two entry points", true, "@group(0) @binding(0) var<uniform> a: f32; @group(0) @binding(0) var<uniform> b: f32; @fragment fn main() { _ = a; } @fragment fn other() { _ = b; }"),
        ("binding used twice", false, "@group(0) @binding(0) var<uniform> a: f32; @group(0) @binding(0) var<uniform> b: f32; fn f() { _ = a; } @fragment fn main() { f(); _ = b; }"),
        ("derivatives outside a fragment", false, "fn f() -> f32 { return dpdx(1.0); } @compute @workgroup_size(1) fn main() { _ = f(); }"),
    ]);
}

#[test]
fn statements_type_check() {
    check_body(&[
        ("let of a let", true, "let a = p; let b = a + 1; _ = b;"),
        ("assignment to a let", false, "let a = p; a = 2;"),
        ("assignment to a parameter", false, "p = 2;"),
        ("assignment of another type", false, "var a = p; a = 1.5;"),
        ("redeclaration", false, "let a = 1; let a = 2;"),
        ("redeclared parameter", false, "let p = 1;"),
        ("inner scope", true, "let a = 1; { let a = 2.0; _ = a; }"),
        ("undeclared name", false, "_ = q;"),
        ("name used in its own initializer", false, "let a = a;"),
        ("mixed operands", false, "_ = p + 1.5;"),
        ("abstract operand", true, "_ = p + 1;"),
        ("unsigned shift count", true, "_ = p << 2;"),
        ("signed shift count", false, "_ = p << p;"),
        ("condition", false, "if p { }"),
        ("compound assignment", true, "var a = vec3f(); a *= 2.0; a += a;"),
        ("increment of a float", false, "var a = 1.0; a++;"),
        ("component beyond the vector", false, "_ = vec2f().z;"),
        ("mixed swizzle names", false, "_ = vec4f().xg;"),
        ("bare function name", false, "_ = dot;"),
        ("bare type name", false, "_ = vec4f;"),
        ("value where a type belongs", false, "var a: p;"),
        ("float argument", false, "_ = sin(true);"),
        ("integer argument", false, "_ = sin(p);"),
        ("abstract arguments", true, "let a: f32 = sin(1); let b = max(2, p); let c: vec2f = mix(vec2f(), vec2f(1), 0.5); _ = a + c.x + f32(b);"),
        ("operands of different types", false, "_ = max(1.5, p);"),
        ("lanes that differ", false, "_ = pow(vec2f(), 2.0);"),
        ("fraction among words", false, "_ = clamp(1.5, 1u, 2u);"),
        ("cross of two lanes", false, "_ = cross(vec2f(), vec2f());"),
        ("sign of an unsigned", false, "_ = sign(u32(p));"),
        ("bit count of a float", false, "_ = countOneBits(1.5);"),
        ("bit range", true, "_ = extractBits(p, 1, 2) + extractBits(p, 3u, 1u);"),
        ("signed bit offset", false, "_ = extractBits(p, p, 2u);"),
        ("select by a matching mask", true, "_ = select(vec2i(p), vec2i(), vec2<bool>());"),
        ("select by a wider mask", false, "_ = select(vec2i(p), vec2i(), vec3<bool>());"),
        ("determinant of an oblong matrix", false, "_ = determinant(mat2x3f());"),
        ("ldexp by an unsigned", false, "_ = ldexp(1.5, u32(p));"),
        ("packed floats", false, "_ = pack4xU8(vec4f());"),
        ("argument count", false, "_ = max(1);"),
        ("local named like a built-in function", true, "let dot = 1; _ = dot;"),
        ("calling a local", false, "let dot = 1; _ = dot(vec2f(), vec2f());"),
        ("short circuit operands", false, "_ = p && true;"),
        ("ignored value", false, "max(p, 1);"),
        ("one type of cases", true, "switch p { case 1, 2i: {} default: {} } switch 1 { case 1u, 2: {} default: {} }"),
        ("cases of two types", false, "switch 1 { case i32(1): {} case 2u: {} default: {} }"),
        ("fractional case", false, "switch 1 { case 1.5: {} default: {} }"),
        ("ignored constructor", false, "vec2f();"),
    ]);
    check(&[
        ("ignored must_use call", false, "@must_use fn g() -> i32 { return 1; } fn f() { g(); }"),
        ("ignored call", true, "fn g() -> i32 { return 1; } fn f() { g(); }"),
        ("must_use without a value", false, "@must_use fn g() {}"),
        ("value of a void call", false, "fn g() {} fn f() { _ = g(); }"),
        ("argument of another type", false, "fn g(a: f32) {} fn f() { g(1u); }"),
        ("write to read-only storage", false, "@group(0) @binding(0) var<storage> s: u32; fn f() { s = 1; }"),
        ("write to a uniform", false, "@group(0) @binding(0) var<uniform> s: u32; fn f() { s = 1; }"),
    ]);
}

#[test]
fn control_flow_must_behave() {
    check_body(&[
        ("loop that exits", true, "var i = 0; loop { if i > p { break; } continuing { i++; } }"),
        ("loop without an exit", false, "loop { }"),
        ("loop that returns", true, "loop { return; }"),
        ("while true", true, "while true { break; }"),
        ("unreachable statement", true, "return; _ = p;"),
        ("break outside a loop", false, "break;"),
        ("continue in a switch", false, "switch p { default: { continue; } }"),
        ("return in continuing", false, "loop { break; continuing { return; } }"),
        ("break-if", true, "loop { continuing { break if p > 2; } }"),
        ("break-if before the end", false, "loop { continuing { break if p > 2; _ = p; } }"),
        ("continue past a declaration continuing reads", false, "loop { if p > 1 { continue; } let a = p; continuing { _ = a; break if true; } }"),
        ("continue past a declaration continuing ignores", true, "loop { if p > 1 { continue; } let a = p; _ = a; continuing { break if true; } }"),
        ("switch", true, "switch p { case 1, 2: { } case 3, default { } }"),
        ("switch without a default", false, "switch p { case 1: { } }"),
        ("switch with two defaults", false, "switch p { default: { } case 1, default: { } }"),
        ("switch with a repeated case", false, "switch p { case 1: { } case 0 + 1: { } default: { } }"),
        ("switch on another type", false, "switch p { case 1u: { } default: { } }"),
        ("switch on a run-time case", false, "let q = p; switch p { case q: { } default: { } }"),
    ]);
    check(&[
        ("missing return", false, "fn f(p: i32) -> i32 { if p > 1 { return 1; } }"),
        ("return on each path", true, "fn f(p: i32) -> i32 { if p > 1 { return 1; } else { return 2; } }"),
        ("switch that returns", true, "fn f(p: i32) -> i32 { switch p { case 1: { return 1; } default: { return 2; } } }"),
        ("switch that breaks", false, "fn f(p: i32) -> i32 { switch p { case 1: { break; } default: { return 2; } } }"),
        ("return of another type", false, "fn f() -> i32 { return 1.5; }"),
        ("return without a value", false, "fn f() -> i32 { return; }"),
    ]);
}

#[test]
fn texture_calls_follow_their_signatures() {
    let decls = "@group(0) @binding(0) var t: texture_2d<f32>; @group(0) @binding(1) var a: texture_2d_array<f32>;
        @group(0) @binding(2) var i: texture_2d<u32>; @group(0) @binding(3) var d: texture_depth_2d;
        @group(0) @binding(4) var m: texture_multisampled_2d<f32>; @group(0) @binding(5) var w: texture_storage_2d<rgba8unorm, write>;
        @group(0) @binding(6) var s: sampler; @group(0) @binding(7) var c: sampler_comparison;";
    check(&[
        (true, "_ = textureSample(t, s, vec2f());"),
        (true, "_ = textureSample(t, s, vec2f(), vec2i(1, -8));"),
        (false, "_ = textureSample(t, s, vec2f(), vec2i(1, 8));"),
        (false, "let o = vec2i(); _ = textureSample(t, s, vec2f(), o);"),
        (false, "_ = textureSample(t, s, vec3f());"),
        (false, "_ = textureSample(t, c, vec2f());"),
        (false, "_ = textureSample(i, s, vec2f());"),
        (true, "_ = textureSample(a, s, vec2f(), 1);"),
        (false, "_ = textureSample(a, s, vec2f());"),
        (true, "let v: f32 = textureSampleCompare(d, c, vec2f(), 0.5); _ = v;"),
        (false, "_ = textureSampleCompare(t, c, vec2f(), 0.5);"),
        (true, "let v: vec4u = textureLoad(i, vec2u(), 0); _ = v;"),
        (false, "_ = textureLoad(t, vec2u());"),
        (true, "_ = textureLoad(m, vec2u(), 0);"),
        (true, "textureStore(w, vec2u(), vec4f());"),
        (false, "textureStore(w, vec2u(), vec4u());"),
        (false, "textureStore(t, vec2u(), vec4f());"),
        (false, "_ = textureLoad(w, vec2u());"),
        (true, "let v: vec2u = textureDimensions(t, 0); _ = v;"),
        (false, "_ = textureDimensions(m, 0);"),
        (true, "_ = textureNumLayers(a) + textureNumSamples(m) + textureNumLevels(t);"),
        (false, "_ = textureNumLayers(t);"),
        (false, "textureDimensions(t);"),
        (false, "var copy = t;"),
    ].map(|(valid, call)| (call, valid, format!("{decls} @fragment fn main() {{ {call} }}"))));
}

#[test]
fn pointers_name_addressable_memory() {
    check_body(&[
        ("pointer to a local", true, "var a = 1; let q = &a; *q = 2; _ = *q;"),
        ("pointer to a value", false, "let a = 1; let q = &a;"),
        ("pointer to a vector component", false, "var a = vec2f(); let q = &a.x;"),
        ("pointer to an element", true, "var a: array<i32, 4>; let q = &a[p]; *q = 2;"),
        ("pointer in a variable", false, "var a = 1; var q = &a;"),
        ("dereferenced value", false, "_ = *p;"),
        ("access through a pointer", true, "var a = vec2f(); let q = &a; q.x = 1.0; (*q).y = q[0];"),
    ]);
    check(&[
        ("aliased global", true, "var<private> v: i32; fn g(a: ptr<private, i32>) { *a = v; } fn f() { g(&v); }"),
        ("address space mismatch", false, "var<private> v: i32; fn g(a: ptr<function, i32>) { *a = 1; } fn f() { g(&v); }"),
        ("pointer return type", false, "fn g(a: ptr<function, i32>) -> ptr<function, i32> { return a; }"),
        ("pointer member", false, "struct S { a: ptr<function, i32> }"),
        ("write through a read-only pointer", false, "fn g(a: ptr<storage, i32>) { *a = 1; }"),
    ]);
}

#[test]
fn nested_storage_copies_preserve_vector_types_and_matrix_column_strides() {
    let text = msl("struct Row { a: array<vec2i, 2>, b: mat2x3f, c: u32 }
        @group(0) @binding(0) var<storage, read> source: array<Row, 2>;
        @group(0) @binding(1) var<storage, read_write> dest: array<Row, 2>;
        @compute @workgroup_size(1) fn main() {
            let copy = source;
            dest = copy;
        }");
    for token in ["int2", "float2x3", "16u", "48u", "64u"] {
        assert!(text.contains(token), "missing {token} in {text}");
    }
}

#[test]
fn pointers_and_handles_reach_the_memory_they_name() {
    let text = msl("struct S { n: array<u32, 4>, v: vec4f }
        @group(0) @binding(0) var<storage, read_write> out: array<S>;
        @group(0) @binding(1) var<uniform> u: array<vec4u, 4>;
        @group(0) @binding(2) var t: texture_2d<f32>; @group(0) @binding(3) var s: sampler;
        var<workgroup> w: array<atomic<u32>, 8>; var<private> count: u32;
        fn bump(p: ptr<workgroup, atomic<u32>>) -> u32 { return atomicAdd(p, 3u); }
        fn fill(p: ptr<storage, S, read_write>, by: u32) { p.n[by] = by + 5u; let q = &p.v; q.y = 7.0; }
        fn read(p: ptr<uniform, vec4u>) -> u32 { return p.z; }
        fn tick(p: ptr<private, u32>) -> u32 { *p += 11u; return *p; }
        fn color(tex: texture_2d<f32>, smp: sampler) -> vec4f { return textureSampleLevel(tex, smp, vec2f(0.25), 0.0); }
        @compute @workgroup_size(1) fn main(@builtin(global_invocation_id) id: vec3u) {
            let row = &out[id.x];
            fill(row, bump(&w[id.y]));
            let tex = t;
            out[0].v = color(tex, s);
            out[1].n[0] = read(&u[id.z]) + tick(&count);
        }");
    for part in ["atomic_fetch_add", "7.0", ".sample(", "11u"] { assert!(text.contains(part), "missing `{part}` in:\n{text}"); }
    // A shadowed, reassigned or side-effecting index names the element it did at `&`.
    let text = msl("@group(0) @binding(0) var<storage, read_write> out: array<u32, 8>;
        fn next(p: ptr<function, u32>) -> u32 { *p += 1u; return *p; }
        @compute @workgroup_size(1) fn main() {
            var i = 2u; var a: array<u32, 8>;
            let p = &a[next(&i)];
            i = 6u; *p = 9u; *p += 1u;
            out[0] = a[3] + i;
        }");
    assert_eq!(text.matches("next").count(), 2, "one definition and one call:\n{text}");
}

#[test]
fn private_variables_and_swizzle_assignment_lower_in_helpers() {
    let text = msl("struct Hit { at: vec4f, n: u32 } const FIRST = 3u;
        @group(0) @binding(0) var<storage, read_write> out: array<vec4f>;
        var<private> hits: array<Hit, 2> = array(Hit(vec4f(1, 2, 3, 4), FIRST), Hit());
        fn inner() -> u32 { hits[1].n += hits[0].n; return hits[1].n; }
        fn outer() -> u32 { return inner() + inner(); }
        @compute @workgroup_size(1) fn main() {
            hits[0].at.zx = vec2f(8.0, 9.0);
            var v = vec4f(); v.wy += hits[0].at.xy;
            out[outer()] = v;
        }");
    in_order(&text, &["inner", "outer", "main"]);
    check_body(&[
        ("swizzle assignment", true, "var v = vec4f(); v.xw = vec2f(1, 2);"),
        ("repeated component", false, "var v = vec4f(); v.xx = vec2f(1, 2);"),
        ("component count", false, "var v = vec4f(); v.xyz = vec2f(1, 2);"),
        ("swizzle of a value", false, "let v = vec4f(); v.xy = vec2f(1, 2);"),
    ]);
}

#[test]
fn operands_evaluate_left_to_right_and_only_when_needed() {
    let decls = "@group(0) @binding(0) var<storage, read_write> out: array<i32, 8>;
        fn first(p: ptr<function, i32>) -> i32 { *p += 1; return *p; }
        fn second(p: ptr<function, i32>) -> i32 { *p *= 3; return *p; }
        fn third(p: ptr<function, i32>) -> bool { *p -= 7; return *p > 0; }";
    let main = |body: &str| {
        let text = msl(&format!("{decls} @compute @workgroup_size(1) fn main() {{ var a = out[7]; {body} }}"));
        text[text.rfind("main").unwrap()..].to_string()
    };
    in_order(&main("out[0] = a + first(&a) * second(&a);"), &["first", "second"]);
    in_order(&main("out[first(&a)] = second(&a);"), &["first", "second"]);
    in_order(&main("out[first(&a)] += second(&a);"), &["first", "second"]);
    // The right side runs only inside the branch the left one opens.
    in_order(&main("if a > 1 && third(&a) { out[0] = 1; }"), &["if", "third"]);
    in_order(&main("while a < 9 || third(&a) { a += 2; }"), &["if", "third"]);
    // Each runs, in a statement of its own.
    in_order(&main("out[0] = select(first(&a), second(&a), a > 1);"), &["first", ";", "second", ";"]);
    in_order(&main("if third(&a) & (first(&a) > 1) { out[0] = 1; }"), &["third", ";", "first", ";", "if"]);
    in_order(&main("let v = vec2(first(&a), second(&a)); out[v.x] = v.y;"), &["first", ";", "second", ";"]);
}

#[test]
fn switch_continue_and_default_keep_their_loops() {
    let text = msl("@group(0) @binding(0) var<storage, read_write> out: array<i32, 4>;
        @compute @workgroup_size(1) fn main() {
            for (var i = 0; i < 4; i++) {
                switch out[i] {
                    case 1: { if i > 2 { continue; } out[0] = 21; }
                    case 5, default: { out[1] = 22; break; }
                    case 6: { continue; }
                }
                out[2] = 23;
            }
        }");
    in_order(&text, &["21", "22", "23"]);

    let selectors = (0..1023).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
    let text = msl(&format!("@group(0) @binding(0) var<storage, read_write> out: i32;
        @compute @workgroup_size(1) fn main() {{ switch out {{ case {selectors}: {{ out = 1; }} default: {{}} }} }}"));
    let depth = text.chars().scan(0, |depth, c| {
        *depth += i32::from(c == '(') - i32::from(c == ')');
        Some(*depth)
    }).max();
    assert!(text.contains("== 1022") && depth.is_some_and(|d| d < 32), "brackets nest {depth:?} deep");
}

#[test]
fn multi_result_builtins_have_named_members() {
    msl("enable f16; @group(0) @binding(0) var<storage, read_write> out: array<vec4f, 4>;
        @compute @workgroup_size(1) fn main() {
            let m = modf(out[3]); let f = frexp(out[3].xy); let h = frexp(f16(out[3].x));
            out[0] = m.fract + m.whole; out[1] = vec4f(f.fract, vec2f(f.exp)); out[2].x = f32(h.fract) + f32(h.exp);
        }");
    check(&[("compare and exchange", true, "var<workgroup> w: atomic<u32>; @compute @workgroup_size(1) fn main() {
        let c = atomicCompareExchangeWeak(&w, 1u, 2u); if !c.exchanged { atomicStore(&w, c.old_value); } }")]);
    check_body(&[
        ("result member", false, "_ = modf(1.5).exp;"),
        ("result held in a variable", true, "var m = modf(f32(p)); m.whole = 1.0; _ = m.fract;"),
    ]);
    let module = "enable f16; override o: f16; var<private> a = frexp(vec3(o)); var<private> b = modf(1.5);
        @compute @workgroup_size(1) fn main() { a = frexp(vec3h(b.fract)); b.whole = f32(a.exp.x); }";
    for result in ["MpFrexpH3 ", "MpModfF1 "] {
        assert!(msl(module).contains(result), "missing `{result}` in:\n{}", msl(module));
    }
}

#[test]
fn abstract_arguments_take_the_type_beside_them() {
    let text = msl("enable f16; @group(0) @binding(0) var<storage, read_write> out: array<vec4f, 4>;
        @compute @workgroup_size(1) fn main() {
            let x = out[1].x; let v = out[1].xy; let h = vec2h(v); let i = vec2i(v);
            out[0] = vec4f(max(0, x), mix(0, 1, x), max(vec2(0), v));
            out[2] = vec4f(vec2(2) * v, vec2f(max(vec2(3), h)));
            out[3] = vec4f(f32(length(h)), f32(max(0, i.x)), vec2f(refract(h, h, 1)));
        }");
    assert!(!text.contains("int(l0_x)"), "a float was cut to an integer:\n{text}");
    for part in ["max(0.0, l0_x)", "mix(0.0, 1.0, l0_x)", "max(float2(0.0, 0.0), ", "float2(2.0, 2.0) * ", "max(half2(3.0h, 3.0h), "] {
        assert!(text.contains(part), "missing `{part}` in:\n{text}");
    }
}

#[test]
fn half_precision_constants_stay_finite() {
    check(&[
        ("largest half", true, "enable f16; const A: f16 = 65504.0h;"),
        ("conversion overflow", false, "enable f16; const A = f16(65536.0);"),
        ("sum overflow", false, "enable f16; const A = 65504.0h + 65504.0h;"),
        ("product overflow", false, "enable f16; const A = vec2h(300.0h) * 300.0h;"),
        ("built-in overflow", false, "enable f16; const A = dot(vec2h(200.0h), vec2h(200.0h));"),
        ("square overflow under a root", false, "enable f16; const A = length(vec2h(-65504.0h, -64.0h));"),
        ("without the extension", false, "const A = 1.0h;"),
    ]);
}

#[test]
fn vector_constants_evaluate_step_by_step() {
    check(&[
        ("mix", true, "const_assert all(mix(vec2(1, 2), vec2(3, 6), 0.5) == vec2(2, 4)); const_assert mix(1f, 5f, 0.25f) == 2f;"),
        ("mix past f32 on the way", false, "const A = mix(-3e38f, -3e38f, -3e38f);"),
        ("reflect", true, "const_assert all(reflect(vec2f(1, -1), vec2f(0, 1)) == vec2f(1));"),
        ("reflect past f32", false, "const A = reflect(vec2f(1e20), vec2f(1e20));"),
        ("faceForward", true, "const N = vec3(0, 0, 1); const_assert all(faceForward(N, N, -N) == N) && all(faceForward(N, N, N) == -N);"),
        ("faceForward past f32 on the way", false, "const A = faceForward(vec2f(1), vec2f(3e38f), vec2f(3e38f));"),
        ("refract", true, "const_assert all(refract(vec2f(0, -1), vec2f(0, 1), 0.5) == vec2f(0, -1));"),
        ("refract nothing", true, "const_assert all(refract(vec2f(1, 0), vec2f(0, 1), 2) == vec2f());"),
        ("refract past f32 on the way", false, "const A = refract(vec2f(1), vec2f(1), 3e38f);"),
        ("length past f32 on the way", false, "const A = normalize(vec2f(1e30f));"),
    ]);
}

/// Padding for a member with a large alignment is bounded by what a backend can use.
#[test]
fn packed_and_matrix_constants_evaluate() {
    let valid = "enable f16;
        const_assert pack2x16float(vec2f(1, -0.5)) == 0xb8003c00;
        const_assert pack2x16unorm(vec2f(1, 0.5)) == 0x8000ffff;
        const_assert pack2x16snorm(vec2f(-1, 0.5)) == 0x40008001;
        const_assert pack4x8unorm(vec4f(0, 2, 0.5, 1)) == 0xff80ff00;
        const_assert pack4x8snorm(vec4f(0, 1, -1, -2)) == 0x81817f00;
        const_assert all(unpack2x16float(0xb8003c00) == vec2f(1, -0.5));
        const_assert all(unpack4x8snorm(0x80817f00) == vec4f(0, 1, -1, -1));
        const_assert all(unpack2x16unorm(0xffff0000) == vec2f(0, 1));
        const_assert all(quantizeToF16(vec2f(1.0001, 5.9604644775390625e-8)) == vec2f(1, 5.9604644775390625e-8));
        const_assert all(bitcast<vec2h>(0x3c00c000u) == vec2h(-2, 1));
        const_assert all(bitcast<vec2u>(vec4h(1, 2, 0, -1)) == vec2u(0x40003c00, 0xbc000000));
        const_assert all(transpose(mat3x2(1, 2, 3, 4, 5, 6))[1] == vec3(2, 4, 6));
        const_assert determinant(mat3x3(2, 0, 1, 0, 3, 0, 4, 0, 5)) == 18;
        const_assert determinant(mat4x4f(0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 3)) == -6;
        const_assert all(cross(vec3(1, 0, 0), vec3(0, 1, 0)) == vec3(0, 0, 1));
        fn f(i: i32) -> f32 { return transpose(mat2x2f(1, 2, 3, 4))[i].x; }";
    check(&[("values", true, valid)]);
    check(&[
        ("half infinity", false, "const A = unpack2x16float(0x7c00);"),
        ("half infinity in a bit pattern", false, "enable f16; const A = bitcast<vec2h>(0x7c000000u);"),
        ("quantized past the range", false, "const A = quantizeToF16(65520);"),
        ("packed word past the range", false, "const A = unpack4x8unorm(-1);"),
    ]);
}

#[test]
fn abstract_arrays_take_the_type_of_their_destination() {
    let text = msl("@group(0) @binding(0) var<storage, read_write> out: array<u32, 8>;
        struct S { a: array<u32, 2>, v: vec2u }
        fn pick(a: array<f32, 2>, i: u32) -> f32 { return a[i]; }
        @compute @workgroup_size(1) fn main() {
            let i = out[7];
            let words: array<u32, 2> = array(1, 4294967294); out[0] = words[i];
            let s = S(array(3, 4294967293), vec2(4294967292, 5)); out[1] = s.a[i] + s.v[i];
            out[2] = u32(pick(array(1, 2.5), i));
            let pairs = array(vec2(6, 7), vec2(f32(i)));
            out[3] = u32(pairs[i].x);
        }");
    for value in ["4294967294u", "4294967293u", "4294967292u", "2.5"] {
        assert!(text.contains(value), "{value} in:\n{text}");
    }
    assert!(!text.contains("6, 7") && text.contains("6.0"), "{text}");
    check_body(&[
        ("inferred array past i32", false, "let a = array(1, 4294967295); _ = a[p];"),
        ("indexed array past i32", false, "_ = array(1, 4294967295)[p];"),
        ("inferred vector past i32", false, "let a = vec2(1, 4294967295);"),
    ]);
}

#[test]
fn large_alignments_cost_no_padding_members() {
    let text = msl("struct S { a: u32, @align(1073741824) b: u32 }
        @group(0) @binding(0) var<storage, read_write> s: S;
        @compute @workgroup_size(1) fn main() { s.b = s.a; }");
    assert!(text.len() < 64 * 1024, "{} bytes", text.len());
}

#[test]
fn literals_and_blanks_follow_the_grammar() {
    check(&[
        ("hexadecimal floats", true, "const_assert 0x1.8p+1 == 3.0; const_assert 0X.8 == 0.5; const_assert 0x1P-1f == 0.5f; const_assert 0x10.p0 == 16.0; const_assert 0x0p-2000 == 0.0;"),
        ("smallest and largest f32", true, "const_assert 0x1p-149f > 0; const_assert 0x1.fffffep127f == 3.4028234663852886e38f;"),
        ("long tail of zeros", true, "const_assert 0x1.00000000000000000000p1 == 2.0; const_assert 0x100000000000000000000p-80 == 1.0;"),
        ("hexadecimal float past f32", false, "const a = 0x1p128f;"),
        ("hexadecimal float between two f32", false, "const a = 0x1.000001p0f;"),
        ("hexadecimal float without digits", false, "const a = 0x.p1;"),
        ("hexadecimal float without a power", false, "const a = 0x1p;"),
        ("hexadecimal u32 past its range", false, "const a = 0x100000000u;"),
        ("hexadecimal i32 past its range", false, "const a = 0x80000000i;"),
        ("leading zero", false, "const a = 0123;"),
        ("infinite literal", false, "const a = 1.0e+999f;"),
        ("leading zero of a float", true, "const_assert 01.5 == 1.5; const a = 0;"),
        ("blanks", true, "const\u{b}a\u{c}=\u{85}1\u{200e};\u{200f}\u{2028}const\u{2029}b = a;"),
        ("function's constant over the module's", true, "const N = 1; fn f() -> i32 { const N = 3; var a = array<i32, N>(1, 2, 3); return a[2]; }"),
        ("module's constant over the function's", false, "const N = 3; fn f() -> i32 { const N = 1; var a = array<i32, N>(1, 2, 3); return a[0]; }"),
        ("ends of a comment", false, "const a = 1; // not here\u{2028}nor here"),
        ("null character", false, "const a = 1; // \0"),
    ]);
}

#[test]
fn constructors_take_what_fills_them() {
    check_body(&[
        ("vector of parts", true, "_ = vec4f(vec2(1, 2), 3, 4); _ = vec3(vec2u(), 1); _ = vec2<bool>(true); _ = vec3i(vec3f());"),
        ("too many lanes", false, "_ = vec2<bool>(true, true, true);"),
        ("too few lanes", false, "_ = vec4f(1, 2);"),
        ("shorter vector", false, "_ = vec2f(vec3f());"),
        ("lanes of another type", false, "_ = vec2f(1i, 2i);"),
        ("splat of another type", false, "_ = vec2<bool>(1i);"),
        ("lanes without a shared type", false, "_ = vec2(1i, 2u);"),
        ("matrix of columns or scalars", true, "_ = mat2x3f(vec3f(), vec3(1)); _ = mat2x2(1, 2, 3, 4); _ = mat2x2f(mat2x2(1, 2, 3, 4));"),
        ("matrix of longer columns", false, "_ = mat2x2f(vec3f(), vec3f());"),
        ("matrix of too many scalars", false, "_ = mat2x2(1, 2, 3, 4, 5, 6);"),
        ("matrix of another size", false, "_ = mat2x2f(mat3x3f());"),
        ("scalar of a matrix", false, "_ = f32(mat2x2f());"),
        ("array length out of a constant", true, "const N = 2; var a: array<i32, N>; _ = array<i32, N + 1>(1, 2, 3); a[p] = 1;"),
        ("array length out of a typed constant", true, "const N: u32 = 2; let a = array<array<i32, N>, N * 2>(); const_assert N == 2; _ = a[3][1];"),
        ("array length out of a variable", false, "let N = 2; var a: array<i32, N>; a[p] = 1;"),
        ("inner array of no elements", false, "const N = 2; var a: array<array<i32, N - 2>, 3>; a[p][p] = 1;"),
        ("array length in a loop", true, "for (const N = 3; array<i32, N>()[2] == 1;) {} loop { const M = 2; continuing { break if array<bool, M>()[1]; } }"),
        ("negative length that never counts", false, "const N = 1; _ = false && array<bool, N - 2>()[0];"),
        ("failing length that never counts", false, "const N = 1; _ = true || array<bool, 10 + array<i32, N - 2>()[0]>()[0];"),
        ("zero vector of abstract numbers", true, "_ = dot(vec2u(), vec2()); _ = vec3() + vec3f();"),
        ("array of too few elements", false, "_ = array<i32, 3>(1, 2);"),
        ("value of too many elements", false, "_ = array<i32, 1000000000>();"),
        ("array as long as a built-in says", true, "_ = array<i32, max(1, 2) + abs(-1)>(1, 2, 3);"),
        ("abstract matrices", true, "const m: mat3x2f = transpose(mat2x3(1, 2, 3, 4, 5, 6)); const d = determinant(mat2x2(1, 2, 3, 4)); const_assert d == -2;"),
        ("transpose to the wrong size", false, "const m: mat2x2f = transpose(mat2x3(1, 2, 3, 4, 5, 6));"),
        ("determinant of no square", false, "_ = determinant(mat2x3(1, 2, 3, 4, 5, 6));"),
        ("bits of a matrix", false, "_ = countTrailingZeros(mat2x2(1, 1, 1, 1));"),
    ]);
    check(&[
        ("unknown constructor", false, "const a = f32(S());"),
        ("f16 as a name", true, "fn f(f16: i32) { let vec2h = f16; _ = vec2h; }"),
        ("zero value of an unsized struct", false, "struct S { a: array<u32> } fn f() { _ = S(); }"),
        ("zero value of an unsized element", false, "struct S { a: array<u32> } fn f() { _ = array<S, 1>(); }"),
        ("long storage array", true, "@group(0) @binding(0) var<storage, read_write> a: array<vec4f, 1000000>; fn f(p: i32) { a[p] = a[999999]; }"),
        ("array of handles", false, "alias A = array<sampler, 2>;"),
        ("negated matrix", false, "fn f(m: mat2x2f) { _ = -m; }"),
        ("zero value of an atomic", false, "fn f() { _ = array<atomic<u32>, 2>(); }"),
    ]);
}

#[test]
fn diagnostics_control_one_rule_each() {
    const OFF: &str = "@diagnostic(off, derivative_uniformity)";
    check(&[
        ("same directive twice", true, "diagnostic(off, derivative_uniformity); diagnostic(off, derivative_uniformity,); fn f() {}".into()),
        ("conflicting directives", false, "diagnostic(off, derivative_uniformity); diagnostic(info, derivative_uniformity);".into()),
        ("unknown severity", false, "diagnostic(none, derivative_uniformity);".into()),
        ("two rules", true, format!("{OFF} @diagnostic(off, tool.rule) fn f() {{}}")),
        ("one rule twice", false, format!("{OFF} {OFF} fn f() {{}}")),
        ("one rule twice on a statement", false, format!("fn f() {{ {OFF} {OFF} {{}} }}")),
        ("everywhere", true, format!("fn f(p: i32) {{ {OFF} switch p {OFF} {{ default {OFF} {{}} }} {OFF} loop {OFF} {{ break; continuing {OFF} {{}} }} {OFF} if p > 0 {OFF} {{}} else {OFF} {{}} }}")),
    ]);
}

#[test]
fn uniformity_merges_shared_writes_across_loop_exits() {
    let mut src = String::from("fn f(c: bool) {");
    let mut writes = String::new();
    for i in 0..256 {
        src += &format!("var x{i} = 0;");
        writes += &format!("x{i} = 1;");
    }
    // The early exits share one set of values. Only the last exit changes them.
    src += &format!("loop {{ {writes} {} {writes} break; }} }}", "if c { break; }".repeat(1024));
    validate_wgsl_module(&src, ShaderTargetDialect::Msl, &LIMITS).unwrap();
    let small = ShaderCompileLimits { max_ir_exprs: 1024, ..LIMITS };
    let error = validate_wgsl_module(&src, ShaderTargetDialect::Msl, &small).unwrap_err();
    assert!(matches!(error, makepad_web_types::GpuError::ShaderCompile(ref msg) if msg.contains("uniformity graph")), "{error:?}");
}

#[test]
fn barriers_and_derivatives_need_uniform_control_flow() {
    const WHY: &str = "can differ between invocations";
    const HEAD: &str = "
        @group(0) @binding(0) var t: texture_2d<f32>; @group(0) @binding(1) var s: sampler;
        @group(0) @binding(2) var<uniform> u: i32; @group(0) @binding(3) var<storage, read_write> b: array<i32, 4>;
        var<private> p: i32; var<workgroup> w: array<atomic<i32>, 4>;
        fn put(to: ptr<function, i32>, v: i32) { *to = v; }
        fn put_one(to: ptr<function, i32>) { if p > 0 { *to = 1; } else { *to = 1; } }
        fn add(x: i32, y: i32) -> i32 { return x + y; }
        fn edge(x: f32) -> f32 { return dpdx(x); }
        fn when(c: bool) -> f32 { if c { return dpdx(1.0); } return 0; }
        fn through(c: ptr<function, i32>) -> f32 { if *c > 0 { return dpdx(1.0); } return 0; }";
    let fragment = |(what, valid, body): &(&'static str, bool, &str)| (*what, *valid, format!("{HEAD} @fragment fn main(@builtin(position) at: vec4f) {{ {body} }}"));
    check_for(WHY, &[
        ("uniform condition", true, "if u > 0 { _ = textureSample(t, s, at.xy); }"),
        ("input as a condition", false, "if at.x > 0 { _ = textureSample(t, s, at.xy); }"),
        ("explicit level", true, "if at.x > 0 { _ = textureSampleLevel(t, s, at.xy, 0); }"),
        ("after the branches meet", true, "if at.x > 0 { p = 1; } _ = dpdx(at.x);"),
        ("after some returned", false, "if at.x > 0 { return; } _ = dpdx(at.x);"),
        ("derivative as a condition", false, "if dpdx(at.x) > 0 { _ = dpdy(at.y); }"),
        ("short circuit", false, "_ = at.x > 0 && dpdx(at.x) > 0;"),
        ("uniform short circuit", true, "_ = u > 0 && dpdx(at.x) > 0;"),
        ("private memory", false, "if p > 0 { _ = dpdx(at.x); }"),
        ("shared memory", false, "if b[0] > 0 { _ = dpdx(at.x); }"),
        ("variable set by a branch", false, "var x = 0; if at.x > 0 { x = 1; } if x > 0 { _ = dpdx(at.x); }"),
        ("variable set again", true, "var x = i32(at.x); x = u; if x > 0 { _ = dpdx(at.x); }"),
        ("part of a variable set again", false, "var x = vec2i(at.xy); x.x = u; if x.x > 0 { _ = dpdx(at.x); }"),
        ("variable set through a pointer", false, "var x = 0; let y = &x; *y = p; if x > 0 { _ = dpdx(at.x); }"),
        ("variable set by a later iteration", false, "var x = 0; for (var i = 0; i < 4; i++) { if x > 0 { _ = dpdx(at.x); } x = p; }"),
        ("variable set by the iterations", false, "var x = 0; for (var i = 0; i < 4; i++) { x = p; } if x > 0 { _ = dpdx(at.x); }"),
        ("variable set between iterations", false, "var x = 0; for (; u > 0; x += p) {} if x > 0 { _ = dpdx(at.x); }"),
        ("variable set to the same by the iterations", true, "var x = 0; while u > 0 { x = p; x = u; } if x > 0 { _ = dpdx(at.x); }"),
        ("end that the body never reaches", true, "loop { if u > 0 { break; } else { return; } continuing { break if at.x > 0; } } _ = dpdx(at.x);"),
        ("every lane set again", true, "var x = at.xyz; x.zxy = vec3(1); if x.x > 0 { _ = dpdx(at.x); }"),
        ("variable set before a break", false, "var x = 0; loop { if u > 1 { x = p; break; } x = 1; if u > 0 { break; } } if x > 0 { _ = dpdx(at.x); }"),
        ("one exit keeps the initial value", false, "var x = p; loop { if u > 1 { x = 1; break; } break; } if x > 0 { _ = dpdx(at.x); }"),
        ("one exit keeps a shared assignment", false, "var x = 0; loop { x = p; if u > 1 { x = 1; break; } break; } if x > 0 { _ = dpdx(at.x); }"),
        ("variable set again before every break", true, "var x = 0; loop { x = p; if u > 1 { x = 1; break; } x = 2; if u > 0 { break; } } if x > 0 { _ = dpdx(at.x); }"),
        ("loop that some leave early", false, "loop { if at.x > 0 { break; } _ = dpdx(at.x); if u > 0 { break; } }"),
        ("after a loop that some leave early", true, "loop { if at.x > 0 { break; } } _ = dpdx(at.x);"),
        ("iteration that some skip", false, "for (var i = 0; i < 4; i++) { if at.x > 0 { continue; } _ = dpdx(at.x); }"),
        ("case that some choose", false, "switch i32(at.x) { case 1 { _ = dpdx(at.x); } default {} }"),
        ("after a switch", true, "var x = 0; switch u { case 1 { x = 1; break; } default {} } if x > 0 { _ = dpdx(at.x); }"),
        ("after a switch that sets a variable", false, "var x = 0; switch p { case 1 { x = 1; break; } default {} } if x > 0 { _ = dpdx(at.x); }"),
        ("call in a branch", false, "if at.x > 0 { _ = edge(at.x); }"),
        ("call with any value", true, "_ = edge(at.x); _ = when(u > 0);"),
        ("condition passed to a call", false, "_ = when(at.x > 0);"),
        ("condition passed by pointer", false, "var x = p; _ = through(&x);"),
        ("uniform condition passed by pointer", true, "var x = u; _ = through(&x);"),
        ("result of a call", false, "if add(u, p) > 0 { _ = dpdx(at.x); }"),
        ("uniform result of a call", true, "if add(u, 1) > 0 { _ = dpdx(at.x); }"),
        ("variable set by a call", false, "var x = 0; put(&x, p); if x > 0 { _ = dpdx(at.x); }"),
        ("variable set again by a call", true, "var x = p; put(&x, u); if x > 0 { _ = dpdx(at.x); }"),
        ("variable set by a call's branches", false, "var x = 0; put_one(&x); if x > 0 { _ = dpdx(at.x); }"),
        ("diagnostic off", true, "@diagnostic(off, derivative_uniformity) if at.x > 0 { _ = dpdx(at.x); }"),
        ("diagnostic on again", false, "@diagnostic(off, derivative_uniformity) if at.x > 0 { @diagnostic(error, derivative_uniformity) { _ = dpdx(at.x); } }"),
        ("diagnostic ended", false, "@diagnostic(warning, derivative_uniformity) {} if at.x > 0 { _ = dpdx(at.x); }"),
    ].map(|case| fragment(&case)));
    let compute = |(what, valid, body): &(&'static str, bool, &str)| {
        (*what, *valid, format!("{HEAD} struct In {{ @builtin(workgroup_id) group: vec3u, @builtin(local_invocation_index) i: u32 }}
            @compute @workgroup_size(4) fn main(in: In, @builtin(num_workgroups) n: vec3u) {{ {body} }}"))
    };
    check_for(WHY, &[
        ("per workgroup", true, "if in.group.x < n.x { workgroupBarrier(); }"),
        ("per invocation", false, "if in.i == 0 { workgroupBarrier(); }"),
        ("not a derivative", false, "@diagnostic(off, derivative_uniformity) if in.i == 0 { storageBarrier(); }"),
        ("uniform load", true, "if workgroupUniformLoad(&w[1]) > 0 { workgroupBarrier(); }"),
        ("uniform load from anywhere", false, "_ = workgroupUniformLoad(&w[in.i]);"),
        ("atomic load", false, "if atomicLoad(&w[0]) > 0 { workgroupBarrier(); }"),
    ].map(|case| compute(&case)));
}

#[test]
fn uniform_loads_of_atomics_are_atomic() {
    let text = msl("struct S { a: array<atomic<u32>, 2> } var<workgroup> w: S; @group(0) @binding(0) var<storage, read_write> o: u32;
        @compute @workgroup_size(4) fn main() { atomicAdd(&w.a[1], 1); o = workgroupUniformLoad(&w.a[1]); }");
    in_order(&text, &["atomic_fetch_add_explicit", "threadgroup_barrier", "atomic_load_explicit", "threadgroup_barrier"]);
}

#[test]
fn constant_operands_fail_beside_run_time_ones() {
    check_body(&[
        ("division by a run-time zero", true, "_ = 1 / p; _ = 1.0 / f32(p); _ = f32(p) / 0.0;"),
        ("division by zero", false, "_ = p / 0;"),
        ("remainder by zero", false, "_ = vec2(p) % vec2(1, 0);"),
        ("compound division by zero", false, "var v = p; v /= 0;"),
        ("widest shift", true, "_ = p << 31; _ = p >> 31u;"),
        ("shift by every bit", false, "_ = vec2(p) << vec2(0u, 32u);"),
        ("compound shift by every bit", false, "var v = p; v >>= 32;"),
        ("clamp within limits", true, "_ = clamp(p, 1, 1); _ = clamp(0, p, -1);"),
        ("clamp with swapped limits", false, "_ = clamp(p, 1, 0);"),
        ("constant clamp with swapped limits", false, "_ = clamp(0.5, 1, 0);"),
        ("smoothstep down", true, "_ = smoothstep(1, 0, f32(p));"),
        ("smoothstep over nothing", false, "_ = smoothstep(1, 1, f32(p));"),
        ("bits up to the last one", true, "_ = extractBits(p, 2, 30); _ = insertBits(p, p, 32, u32(p));"),
        ("bits past the last one", false, "_ = extractBits(p, 2, 31);"),
        ("offset past the last bit", false, "_ = insertBits(p, p, 33, 0);"),
        ("offset past the last bit with a run-time count", true, "_ = insertBits(p, p, 33, u32(p));"),
        ("largest exponent", true, "_ = ldexp(f32(p), 128);"),
        ("exponent past the largest", false, "_ = ldexp(f32(p), 129);"),
        ("power of a negative number", false, "_ = pow(-1.0, 2.0);"),
        ("no half precision value", false, "_ = pack2x16float(vec2f(65505, 0));"),
        ("operand that never counts", true, "const zero = 0; _ = false && 1 / zero == 0; _ = true || 1 / zero == 0;"),
        ("operand that counts", false, "const zero = 0; _ = true && 1 / zero == 0;"),
        ("bitcast between sizes", false, "_ = bitcast<vec2i>(p);"),
        ("bitcast of a matrix", false, "_ = bitcast<i32>(mat2x2f());"),
        ("bitcast to bool", false, "_ = bitcast<bool>(p);"),
        ("members of abstract results", true, "const a: f32 = frexp(1.5).fract; const b: vec2f = modf(vec2(1.5)).whole;"),
        ("results as arguments", false, "_ = pack2x16float(modf(1.1));"),
    ]);
}

#[test]
fn shared_struct_members_are_checked_without_expanding_the_diamond() {
    // S29 describes 2^29 leaves, but there are only 30 structs to check and lower.
    let mut src = String::from("struct S0 { value: u32 }\n");
    for i in 1..30 {
        let prev = i - 1;
        src += &format!("struct S{i} {{ a: S{prev}, b: S{prev} }}\n");
    }
    src += "alias P = ptr<storage, S29>;";
    let limits = ShaderCompileLimits { max_compile_ms: 100, ..LIMITS };
    validate_wgsl_module(&src, ShaderTargetDialect::Msl, &limits).unwrap();
    check_for("cannot point at", &[
        ("boolean leaf", false, src.replace("u32", "bool")),
        ("atomic leaf", false, src.replace("u32", "atomic<u32>")),
    ]);
    src += "fn f(v: S29) { let copy = v; }";
    check_for("function memory", &[("inferred local", false, src)]);
}
