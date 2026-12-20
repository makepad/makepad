#![forbid(unsafe_code)]

//! GLSL ES 1.00 / 3.00 language rules a WebGL program must be held to, and the lowering of
//! the constructs those rules allow.

use makepad_shader::shader_ir::{ExprKind, IrGlobal, IrGlobalKind, IrIo, IrTy};
use makepad_web_gpu_shader::{
    compile_webgl_program, shader_ident_id, validate_webgl_shader, CompiledShaderBlob, CompiledWebGlProgram,
    ShaderCompileLimits, ShaderTargetDialect,
};
use makepad_web_types::{GpuShaderStage, WebGlProgramCompileReq};

const VS: &str = "attribute vec4 p; void main() { gl_Position = p; }";
const FS: &str = "precision mediump float; void main() { gl_FragColor = vec4(1.0); }";
const VS300: &str = "#version 300 es\nin vec4 p; void main() { gl_Position = p; }";

/// Compiles both shaders, then links them, as a WebGL context does.
fn link(vs: &str, fs: &str) -> Result<CompiledWebGlProgram, String> {
    let limits = ShaderCompileLimits::DEFAULT;
    let gl2 = vs.starts_with("#version 300");
    validate_webgl_shader(vs, GpuShaderStage::VERTEX, gl2, &limits).map_err(|e| format!("vertex: {e}"))?;
    validate_webgl_shader(fs, GpuShaderStage::FRAGMENT, gl2, &limits).map_err(|e| format!("fragment: {e}"))?;
    let req = WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: gl2,
    };
    compile_webgl_program(&req, ShaderTargetDialect::Msl, &limits).map_err(|e| format!("link: {e}"))
}

fn msl(program: &CompiledWebGlProgram) -> &str {
    match &program.blob {
        CompiledShaderBlob::Text(text) => text,
        _ => panic!("MSL is text"),
    }
}

/// Each case links or fails as marked.
fn check(cases: &[(&str, bool, &str, &str)]) {
    for (what, ok, vs, fs) in cases {
        let got = link(vs, fs);
        assert_eq!(got.is_ok(), *ok, "{what}: {:?}", got.err());
    }
}

/// A fragment shader with `precision mediump float` and the given globals and `main` body.
fn frag(globals: &str, body: &str) -> String {
    format!("precision mediump float;\n{globals}\nvoid main() {{ {body} }}")
}

/// Whether an expression of the user functions of `stage` (`vs` or `fs`) satisfies `pick`.
fn stage_uses(program: &CompiledWebGlProgram, stage: &str, pick: impl Fn(&ExprKind, u32) -> bool) -> bool {
    let prefix = format!("{stage}_");
    program.ir.functions.iter()
        .filter(|f| f.name.starts_with(&prefix))
        .flat_map(|f| &f.exprs)
        .any(|e| pick(&e.kind, e.ty))
}

/// Whether the user functions of `stage` use a global satisfying `pick`.
fn stage_reads(program: &CompiledWebGlProgram, stage: &str, pick: impl Fn(&IrGlobal) -> bool) -> bool {
    stage_uses(program, stage, |kind, _| matches!(kind, ExprKind::Global(g) if pick(&program.ir.globals[*g as usize])))
}

fn named(name: &str) -> impl Fn(&IrGlobal) -> bool {
    let id = shader_ident_id(name);
    move |g: &IrGlobal| g.name == id
}

fn io(pick: fn(IrIo) -> bool) -> impl Fn(&IrGlobal) -> bool {
    move |g: &IrGlobal| matches!(g.kind, IrGlobalKind::Io(kind) if pick(kind))
}

#[test]
fn const_intrinsics_and_first_contiguous_attribute_span() {
    let source = frag("uniform vec4 colors[int(sqrt(4.0) + 4.0 * fract(-1.25))];",
        "gl_FragColor = colors[4];");
    let program = link(VS, &source).expect("constant array bound");
    assert_eq!(program.reflection.uniforms[0].size, 5);

    let vertex = "#version 300 es
        layout(location = 1) in vec4 one;
        layout(location = 4) in vec4 four;
        in mat3 transform;
        in vec4 rest;
        void main() { gl_Position = one + four + rest + vec4(transform[1], 1.0); }";
    let fragment = "#version 300 es
precision mediump float; out vec4 c; void main() { c = vec4(1.0); }";
    let program = link(vertex, fragment).expect("fragmented attribute slots");
    let location = |name: &str| program.reflection.attributes.iter().find(|a| a.name == name).unwrap().location;
    assert_eq!((location("one"), location("four"), location("transform"), location("rest")), (1, 4, 5, 0));
}

#[test]
fn webgl_shader_extensions_require_each_stages_compiled_state() {
    use makepad_web_gpu_shader::{compile_webgl_program_with_exts, validate_webgl_shader_with_exts};
    use makepad_web_types::{GLSL_EXT_ANGLE_MULTI_DRAW, GLSL_EXT_EXT_CONSERVATIVE_DEPTH, GLSL_EXT_NV_NOPERSPECTIVE};
    let limits = ShaderCompileLimits::DEFAULT;
    let vs = r#"#version 300 es
        #extension GL_ANGLE_multi_draw : require
        #extension GL_NV_shader_noperspective_interpolation : enable
        noperspective out float index;
        void main() { index = float(gl_DrawID); gl_Position = vec4(0.0); }"#;
    let fs = r#"#version 300 es
        #if !GL_EXT_conservative_depth
        #error missing GL_EXT_conservative_depth
        #endif
        #extension GL_EXT_conservative_depth : warn
        #extension GL_NV_shader_noperspective_interpolation : require
        precision highp float;
        noperspective in float index;
        layout(depth_less) out float gl_FragDepth;
        out vec4 color;
        void main() { color = vec4(index); gl_FragDepth = index; }"#;
    let vbits = GLSL_EXT_ANGLE_MULTI_DRAW | GLSL_EXT_NV_NOPERSPECTIVE;
    let fbits = GLSL_EXT_EXT_CONSERVATIVE_DEPTH | GLSL_EXT_NV_NOPERSPECTIVE;
    let check_vs = |s: &str, mask| validate_webgl_shader_with_exts(s, GpuShaderStage::VERTEX, true, mask, &limits);
    let check_fs = |s: &str, mask| validate_webgl_shader_with_exts(s, GpuShaderStage::FRAGMENT, true, mask, &limits);
    assert!(check_vs(vs, 0).is_err());
    assert!(check_vs(&vs.replace("require", "disable"), vbits).is_err());
    assert!(check_vs(&vs.replace("enable", "disable"), vbits).is_err());
    assert!(check_fs(fs, GLSL_EXT_NV_NOPERSPECTIVE).is_err());
    assert!(check_fs(&fs.replace("warn", "disable"), fbits).is_err());
    assert!(check_fs(&fs.replace("depth_less", "depth_unchanged"), fbits).is_err());
    assert!(check_fs(&fs.replace("gl_FragDepth", "other"), fbits).is_err());
    check_vs(vs, vbits).unwrap();
    check_fs(fs, fbits).unwrap();
    let req = WebGlProgramCompileReq {
        vertex_source: vs.into(), fragment_source: fs.into(),
        explicit_attrib_locations: vec![], is_webgl2: true,
    };
    for target in [ShaderTargetDialect::Msl, ShaderTargetDialect::Hlsl, ShaderTargetDialect::SpirV] {
        let p = compile_webgl_program_with_exts(&req, vbits, fbits, target, &limits).unwrap();
        assert_eq!(p.reflection.frag_outputs, [("color".to_string(), 0)]);
        if target == ShaderTargetDialect::Msl {
            let text = msl(&p);
            assert!(text.contains("center_no_perspective") && text.contains("min("), "{text}");
            assert!(text.contains("._wgl_draw_id") && text.contains("._wgl_zero_to_one"), "{text}");
        }
    }
}

#[test]
fn sample_variables_interpolation_and_clip_distances_follow_their_extensions() {
    use makepad_web_gpu_shader::{compile_webgl_program_with_exts, validate_webgl_shader_with_exts};
    use makepad_web_types::{
        GLSL_EXT_ANGLE_CLIP_CULL_DISTANCE as CLIP, GLSL_EXT_OES_MULTISAMPLE_INTERPOLATION as INTERPOLATION,
        GLSL_EXT_OES_SAMPLE_VARIABLES as VARIABLES,
    };
    let limits = ShaderCompileLimits::DEFAULT;
    let exts = CLIP | INTERPOLATION | VARIABLES;
    let enable = "#version 300 es
        #extension GL_OES_sample_variables : enable
        #extension GL_OES_shader_multisample_interpolation : enable
        #extension GL_ANGLE_clip_cull_distance : enable
        precision highp float;\n";
    let vs = |globals: &str, body: &str| format!("{enable}{globals}\nvoid main() {{ gl_Position = vec4(0.0); {body} }}");
    let fs = |globals: &str, body: &str| format!("{enable}{globals}\nout vec4 color; void main() {{ color = vec4(1.0); {body} }}");
    let inputs = "sample in vec2 a; centroid in float b[3]; flat in vec3 c; in mat2 m;";
    for (what, ok, globals, body) in [
        ("sample variables", true, "", "gl_SampleMask[0] = gl_SampleMaskIn[0] & gl_SampleID; color.xy = gl_SamplePosition * float(gl_MaxSamples + gl_NumSamples);"),
        ("sample variables are inputs", false, "", "gl_SampleID = 1;"),
        ("the sample mask has one word", false, "", "gl_SampleMask[1] = 1;"),
        ("interpolation at points", true, inputs, "int i = 1; color.xy = interpolateAtCentroid(a) + interpolateAtSample(b[i], i) + interpolateAtOffset(c, vec2(0.25)).xy;"),
        ("a swizzle is no input", false, inputs, "color.x = interpolateAtCentroid(a.x);"),
        ("a component is no input", false, inputs, "color.x = interpolateAtCentroid(a[0]);"),
        ("a column is no input", false, inputs, "color.xy = interpolateAtCentroid(m[0]);"),
        ("a local is no input", false, inputs, "vec2 a = vec2(1.0); color.xy = interpolateAtCentroid(a);"),
        ("an offset has two components", false, inputs, "color.xy = interpolateAtOffset(a, 0.5);"),
        ("a sample is an integer", false, inputs, "color.xy = interpolateAtSample(a, 0.5);"),
        ("built-in functions stay", false, "vec2 interpolateAtCentroid(vec2 v) { return v; }", ""),
        ("sample needs a varying", false, "sample uniform float u;", ""),
        ("clip distances are read", true, "in highp float gl_ClipDistance[4];", "for (int i = 0; i < 4; i++) color.x += gl_ClipDistance[i];"),
        ("clip distances are inputs", false, "", "gl_ClipDistance[0] = 1.0;"),
        ("an unsized array takes constants", false, "", "color.x = gl_ClipDistance[gl_SampleID];"),
        ("there are eight", false, "in highp float gl_ClipDistance[9];", ""),
        ("sized once", false, "in highp float gl_ClipDistance[4]; in highp float gl_ClipDistance[4];", ""),
        ("no cull distances", false, "", "color.x = gl_CullDistance[0];"),
    ] {
        let source = fs(globals, body);
        let got = validate_webgl_shader_with_exts(&source, GpuShaderStage::FRAGMENT, true, exts, &limits);
        assert_eq!(got.is_ok(), ok, "{what}: {:?}", got.err());
        // Enabled in the context, but not by the shader.
        if ok {
            for needed in ["GL_OES_sample_variables", "GL_OES_shader_multisample_interpolation", "GL_ANGLE_clip_cull_distance"] {
                let name = match needed { "GL_OES_sample_variables" => "gl_Sample", "GL_ANGLE_clip_cull_distance" => "gl_Clip", _ => "interpolateAt" };
                let source = source.replace(&format!("{needed} : enable"), &format!("{needed} : disable"));
                let got = validate_webgl_shader_with_exts(&source, GpuShaderStage::FRAGMENT, true, exts, &limits);
                assert_eq!(got.is_err(), body.contains(name), "{what} without {needed}");
            }
        }
    }

    let link = |vs: String, fs: String, target| compile_webgl_program_with_exts(&WebGlProgramCompileReq {
        vertex_source: vs, fragment_source: fs, explicit_attrib_locations: vec![], is_webgl2: true,
    }, exts, exts, target, &limits).unwrap();
    let vs = vs(
        "out highp float gl_ClipDistance[5]; sample out vec2 a; out float b[3]; flat out vec3 c; centroid out vec2 d; sample out vec2 e;",
        "for (int i = 0; i < 5; i++) gl_ClipDistance[i] = 1.0; a = e = d = vec2(0.5); b = float[3](1.0, 2.0, 3.0); c = vec3(1.0);",
    );
    let all = fs(
        "sample in vec2 a; centroid in float b[3]; flat in vec3 c; centroid in vec2 d; sample in vec2 e;",
        "gl_SampleMask[0] = gl_SampleMaskIn[0] & gl_SampleID; color.xy = a + d + e + interpolateAtOffset(a, gl_SamplePosition)
            + interpolateAtSample(b[gl_NumSamples - 1], 1) + interpolateAtCentroid(c).xy; color.z = gl_ClipDistance[4];",
    );
    for target in [ShaderTargetDialect::Msl, ShaderTargetDialect::Hlsl, ShaderTargetDialect::SpirV] {
        let p = link(vs.clone(), all.clone(), target);
        let row = p.reflection.raster_uniform_offset.unwrap();
        assert_eq!((row % 16, row + 16), (0, p.reflection.default_uniform_block_bytes));
        assert_eq!(p.reflection.vs_outputs.len(), 5, "clip distances are no varyings of the program");
        if target != ShaderTargetDialect::Msl { continue; }
        let text = msl(&p);
        for part in ["float2 v_e [[sample_perspective]]", "float2 v_d [[centroid_perspective]]", "float2 v_a;", "float4 clip_distance_1;",
            "uint sample_mask [[sample_mask]]", "_mp_sample_index [[sample_id]]", "discard_fragment()"] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }
    // A program that uses none of it reads no more state than before.
    let plain = link("#version 300 es\nvoid main() { gl_Position = vec4(0.0); }".into(), "#version 300 es\nprecision highp float; out vec4 color; void main() { color = vec4(1.0); }".into(), ShaderTargetDialect::Msl);
    assert_eq!(plain.reflection.raster_uniform_offset, None);
    assert!(!msl(&plain).contains("sample"));
}

#[test]
fn es100_preprocessor_directives_and_macros() {
    let fs = |text: &str| format!("{text}\nprecision mediump float; void main() {{ gl_FragColor = vec4(VALUE); }}");
    let cases: &[(&str, bool, &str)] = &[
        ("object macro", true, "#define VALUE 1.0"),
        ("function macro with nested calls", true, "#define ADD(a, b) ((a) + (b))\n#define VALUE ADD(ADD(0.25, 0.25), 0.5)"),
        ("macro naming itself is left alone", true, "#define main main\n#define VALUE 1.0"),
        ("#if arithmetic and defined()", true, "#define N 3\n#if (N * 2 > 5) && defined(N) && !defined(M)\n#define VALUE 1.0\n#endif"),
        ("#elif chain takes the first true branch", true, "#if 0\n#elif 1\n#define VALUE 1.0\n#elif 1\n#error later branch\n#else\n#error else branch\n#endif"),
        ("skipped branches are not parsed", true, "#if 0\n#error skipped\nthis is ( not GLSL\n#endif\n#define VALUE 1.0"),
        ("line continuation", true, "#define VALUE \\\n 1.0"),
        ("#error fails the shader", false, "#error stop\n#define VALUE 1.0"),
        ("#endif without #if", false, "#endif\n#define VALUE 1.0"),
        ("unterminated #if", false, "#define VALUE 1.0\n#if 1"),
        ("unknown directive", false, "#frobnicate\n#define VALUE 1.0"),
        ("redefinition with another body", false, "#define VALUE 1.0\n#define VALUE 2.0"),
        ("macro names starting with GL_ are reserved", false, "#define GL_VALUE 1.0\n#define VALUE GL_VALUE"),
        ("wrong argument count", false, "#define ONE(a) 1.0\n#define VALUE ONE(1, 2)"),
        ("#version must come first", false, "#define VALUE 1.0\n#version 100"),
        ("division by zero in #if", false, "#if 1 / 0\n#endif\n#define VALUE 1.0"),
    ];
    for (what, ok, text) in cases {
        let got = link(VS, &fs(text));
        assert_eq!(got.is_ok(), *ok, "{what}: {:?}", got.err());
    }
}

#[test]
fn es100_words_are_reserved_by_language_version() {
    // Reserved or keywords in ES 1.00, as a variable and as a function name.
    for word in ["float", "switch", "default", "flat", "packed", "sampler3D", "sampler2DShadow", "attribute", "struct", "__foo", "foo__bar", "gl_foo", "webgl_foo", "_webgl_foo", "gl__foo"] {
        let var = link(&format!("attribute vec4 {word}; void main() {{ gl_Position = {word}; }}"), FS);
        assert!(var.is_err(), "'{word}' cannot name a variable in ES 1.00");
        let func = link(VS, &frag(&format!("vec4 {word}() {{ return vec4(1.0); }}"), &format!("gl_FragColor = {word}();")));
        assert!(func.is_err(), "'{word}' cannot name a function in ES 1.00");
    }
    // Words only ES 3.00 claims stay free identifiers in ES 1.00.
    for word in ["uint", "layout", "mat2x2", "isampler3D", "centroid", "smooth", "case", "half3", "float4"] {
        let vs = format!(
            "struct {word} {{ vec4 {word}; }}; struct Foo {{ {word} {word}; }};
             attribute vec4 position; void main() {{ Foo f; f.{word}.{word} = position; gl_Position = f.{word}.{word}; }}"
        );
        let fs = frag(&format!("vec4 {word}() {{ return vec4(0, 1, 0, 1); }}"), &format!("gl_FragColor = {word}();"));
        let got = link(&vs, &fs);
        assert!(got.is_ok(), "'{word}' is an identifier in ES 1.00: {:?}", got.err());
    }
}

#[test]
fn vector_and_matrix_constructor_names_have_exact_dimensions() {
    use makepad_web_gpu_shader::glsl_ast::GlslBaseType as Type;
    for n in 2..=4 {
        for (prefix, ty) in [("vec", Type::Vec(n)), ("ivec", Type::IVec(n)), ("bvec", Type::BVec(n)), ("uvec", Type::UVec(n))] {
            assert_eq!(Type::from_builtin_name(&format!("{prefix}{n}")), Some(ty));
        }
        assert_eq!(Type::from_builtin_name(&format!("mat{n}")), Some(Type::Mat(n, n)));
        for rows in 2..=4 {
            assert_eq!(Type::from_builtin_name(&format!("mat{n}x{rows}")), Some(Type::Mat(n, rows)));
        }
    }
    for other in ["vec", "vec1", "xvec2", "ivec5", "uvec33", "mat5", "mat3x1", "mat2xx3", "mat4x4f"] {
        assert_eq!(Type::from_builtin_name(other), None, "{other}");
    }
}

#[test]
fn es300_sampler_defaults_distinguish_legacy_types() {
    for name in [
        "sampler2D", "samplerCube", "sampler3D", "sampler2DArray", "sampler2DShadow",
        "samplerCubeShadow", "sampler2DArrayShadow", "isampler2D", "isamplerCube",
        "isampler2DArray", "isampler3D", "usampler2D", "usamplerCube", "usampler2DArray", "usampler3D",
    ] {
        let accepts = |precision: &str| {
            let code = format!("#version 300 es\n{precision} uniform {name} tex; void main() {{ gl_Position = vec4(0.0); }}");
            validate_webgl_shader(&code, GpuShaderStage::VERTEX, true, &ShaderCompileLimits::DEFAULT).is_ok()
        };
        assert_eq!(accepts(""), matches!(name, "sampler2D" | "samplerCube"), "{name}");
        assert!(accepts(&format!("precision highp {name};")), "{name}");
    }
}

#[test]
fn es100_scopes_structs_and_declarations() {
    check(&[
        ("struct names are scoped to their block", true,
         "void main() { gl_Position = vec4(0.0); { struct T { int v1; }; T x; gl_Position.x += float(x.v1); } { struct T { float v2; }; T x; gl_Position.x += x.v2; } }", FS),
        ("a struct name is declared once per scope", false,
         "void main() { struct T { int v1; }; T x; struct T { float v2; }; T y; gl_Position = vec4(y.v2); }", FS),
        ("a local struct hides the global one from its declaration on", true,
         "struct T { float f; }; void main() { T a; gl_Position = vec4(0.0); struct T { float q; }; gl_Position.x += a.f; T b; gl_Position.x += b.q; }", FS),
        ("a variable may take its struct's name", true, VS,
         &frag("struct S { vec2 u; };", "S S; { struct S { ivec3 a; }; S v; v.a = ivec3(0, 1, 0); gl_FragColor = vec4(v.a, 1.0); }")),
        ("struct declarators mix arrays and scalars", true, VS,
         &frag("", "struct S { bvec2 field; }; S s1[2], s2; s1[1].field = bvec2(false, true); gl_FragColor = vec4(s1[1].field, 0.0, 1.0);")),
        ("anonymous struct uniform", true, "uniform struct { float f; vec4 v; } u; void main() { gl_Position = u.f * u.v; }", FS),
        ("struct nesting four deep", true,
         "struct A { vec4 v; }; struct B { A a; }; struct C { B b; }; struct D { C c; }; uniform D u; void main() { gl_Position = u.c.b.a.v; }", FS),
        ("struct nesting five deep", false,
         "struct A { vec4 v; }; struct B { A a; }; struct C { B b; }; struct D { C c; }; struct E { D d; }; uniform E u; void main() { gl_Position = u.d.c.b.a.v; }", FS),
        ("attribute arrays", false, "attribute vec4 p[2]; void main() { gl_Position = p[0] + p[1]; }", FS),
        ("a loop body shares the scope of its header", false, VS, &frag("", "int k = 0; for (int i = 0; i < 10; i++) { int i = k + i; } gl_FragColor = vec4(float(k));")),
        ("a function body shares the scope of its parameters", false, VS, &frag("int f(int k) { int k = k + 3; return k; }", "gl_FragColor = vec4(f(100));")),
        ("unbraced branches open their own scope", true, VS,
         &frag("", "int k = 3; if (true) int g = k = 4; else int q = k = 5; if (true) int g = 4; else int k = 10; gl_FragColor = vec4(1.0);")),
        ("const locals need an initializer", false, VS, &frag("", "const int n; gl_FragColor = vec4(1.0);")),
        ("a local constant sizes an array", true, VS, &frag("", "const int x = 2; vec3 v[x + x]; v[3] = vec3(1.0); gl_FragColor = vec4(v[3], 1.0);")),
        ("the sequence operator yields a constant", true, VS, &frag("", "const int n = (1, 2); float a[n]; a[1] = 1.0; gl_FragColor = vec4(a[1]);")),
        ("fragment floats need a precision", false, VS, "uniform vec4 color; void main() { gl_FragColor = color; }"),
        ("fragment ints have a default precision", true, VS, "void main() { for (int i = 0; i < 5 + 5; i++) { } gl_FragColor = vec4(1.0); }"),
        ("a long subtraction chain", true, VS, &frag("uniform float u;", &format!("float c = u{} - 1.0; gl_FragColor = vec4(c);", " - u".repeat(400)))),
    ]);
}

#[test]
fn es100_loops_follow_appendix_a() {
    check(&[
        ("while", false, VS, &frag("", "int k = 0; while (k < 5) { k++; } gl_FragColor = vec4(float(k));")),
        ("do-while", false, VS, &frag("", "int k = 0; do { k++; } while (k < 5); gl_FragColor = vec4(float(k));")),
        ("constant bound", true, "attribute vec4 p; void main() { const int n = 5; for (int i = 0; i < 5 + n; i++) { } gl_Position = p; }", FS),
        ("variable bound", false, "attribute vec4 p; void main() { int n = 10; for (int i = 0; i < n; i++) { } gl_Position = p; }", FS),
        ("uniform bound", false, "uniform int n; attribute vec4 p; void main() { for (int i = 0; i < n; i++) { } gl_Position = p; }", FS),
        ("index written in the body", false, VS, &frag("", "for (int i = 0; i < 4; i++) { i += 1; } gl_FragColor = vec4(1.0);")),
        ("index passed by value", true, VS, &frag("void f(int x) {}",
            "for (int i = 0; i < 4; i++) { if (i == 2) f(i); } gl_FragColor = vec4(1.0);")),
        ("index passed by reference", false, VS, &frag("void f(inout int x) { x++; }",
            "for (int i = 0; i < 4; i++) { if (i == 2) f(i); } gl_FragColor = vec4(1.0);")),
    ]);
}

#[test]
fn es100_link_rules_for_precision_invariance_and_packing() {
    let varyings = |decl: &str, write: &str, read: &str| {
        (format!("attribute vec4 p; {decl} void main() {{ gl_Position = p; {write} }}"), frag(decl, read))
    };
    let (v30_vs, v30_fs) = varyings("varying vec3 v[30];", "v[0] = vec3(0);", "gl_FragColor = vec4(v[0], 0);");
    let (v31_vs, v31_fs) = varyings("varying float v[31];", "v[0] = 1.0;", "gl_FragColor = vec4(v[0]);");
    let (m11_vs, m11_fs) = varyings("varying mat3 v[11];", "v[0] = mat3(1.0);", "gl_FragColor = vec4(v[0][0], 0);");
    let uniforms = |decl: &str, read: &str| format!("attribute vec4 p; {decl} void main() {{ gl_Position = p + vec4({read}); }}");
    check(&[
        ("uniform precision differs between stages", false, "uniform vec4 foo; void main() { gl_Position = foo; }", &frag("uniform vec4 foo;", "gl_FragColor = foo;")),
        ("uniform precision matches", true, "uniform mediump vec4 foo; void main() { gl_Position = foo; }", &frag("uniform vec4 foo;", "gl_FragColor = foo;")),
        ("int uniform default precision differs", false, "uniform int foo; void main() { gl_Position = vec4(foo, 0, 0, 1); }", "uniform int foo; void main() { gl_FragColor = vec4(foo, 0, 0, 1); }"),
        ("struct member precision differs", false, "struct S { vec4 bar; }; uniform S baz; void main() { gl_Position = baz.bar; }",
         &frag("struct S { vec4 bar; }; uniform S baz;", "gl_FragColor = baz.bar;")),
        ("invariant gl_FragCoord needs invariant gl_Position", false, "void main() { gl_Position = vec4(0); }", "invariant gl_FragCoord; void main() { gl_FragColor = gl_FragCoord; }"),
        ("invariant gl_FragCoord with invariant gl_Position", true, "invariant gl_Position; void main() { gl_Position = vec4(0); }", "invariant gl_FragCoord; void main() { gl_FragColor = gl_FragCoord; }"),
        ("gl_FrontFacing is never invariant", false, "void main() { gl_Position = vec4(0); }", "invariant gl_FrontFacing; void main() { gl_FragColor = vec4(gl_FrontFacing); }"),
        ("1024 uniform vectors", true, &uniforms("uniform mat2 u[512];", "vec2(u[0][0]), 0, 0"), FS),
        ("1025 uniform vectors", false, &uniforms("uniform bool u[1025];", "float(u[1024])"), FS),
        ("513 mat2 uniforms", false, &uniforms("uniform mat2 u[513];", "vec2(u[0][0]), 0, 0"), FS),
        ("30 varying vectors", true, &v30_vs, &v30_fs),
        ("31 varying vectors", false, &v31_vs, &v31_fs),
        ("11 mat3 varyings", false, &m11_vs, &m11_fs),
        ("built-in limits are the context's", true,
         "attribute vec4 p; varying vec4 c; void main() { gl_Position = p; float a[gl_MaxVaryingVectors]; a[29] = float(gl_MaxVertexUniformVectors == 1024 && gl_MaxDrawBuffers == 1); c = vec4(a[29]); }",
         &frag("varying vec4 c;", "gl_FragColor = c;")),
    ]);
}

#[test]
fn samplers_in_structs_become_bindings_of_their_own() {
    let slot = |p: &CompiledWebGlProgram, name: &str| p.reflection.uniforms.iter().find(|u| u.name == name).map(|u| (u.size, u.sampler_slot));
    let single = link(VS, &frag(
        "struct S { sampler2D source; }; vec4 fun(S s) { return texture2D(s.source, vec2(0.5)); } uniform S green;",
        "gl_FragColor = fun(green);",
    )).expect("a struct holding only a sampler passes to a function");
    assert_eq!(slot(&single, "green.source"), Some((1, Some(0))));

    let nested = link(VS, &frag(
        "struct Inner { sampler2D tex; float k; }; struct Outer { Inner in2[2]; sampler2D sams[2]; vec4 tint; }; uniform Outer u;
         vec4 pick(Inner i, vec2 c) { return texture2D(i.tex, c) * i.k; }
         vec4 all(Outer o) { vec4 c = o.tint + texture2D(o.sams[1], vec2(0.5)); for (int i = 0; i < 2; i++) { c += texture2D(o.in2[i].tex, vec2(0.5)); } return c + pick(o.in2[1], vec2(0.25)); }",
        "gl_FragColor = all(u);",
    )).expect("samplers nested in struct arrays resolve through parameters and unrolled loops");
    assert_eq!(slot(&nested, "u.in2[0].tex"), Some((1, Some(0))));
    assert_eq!(slot(&nested, "u.in2[1].tex"), Some((1, Some(1))));
    assert_eq!(slot(&nested, "u.sams[0]"), Some((2, Some(2))));
    assert_eq!(slot(&nested, "u.in2[1].k").map(|s| s.1), Some(None), "value members stay in the struct");
    assert!(slot(&nested, "u.tint").is_some());

    // A loop that cannot unroll picks the element at run time, one branch per element.
    let dynamic = link(VS, &frag(
        "uniform sampler2D t[2];",
        "vec4 c = vec4(0.0); for (int i = 1; i < 3; ++i) { if (c.x > 2.0) { break; } c += texture2D(t[i - 1], vec2(0.5)); } gl_FragColor = c;",
    )).expect("a loop index picks a sampler in a loop that breaks");
    let text = msl(&dynamic);
    assert_eq!(text.matches(".sample(").count(), 2, "one sample per element: {text}");

    check(&[
        ("fragment array indexed by a uniform", false, VS, &frag("uniform int k; uniform vec4 a[2];", "gl_FragColor = a[k];")),
        ("fragment array indexed by a loop", true, VS, &frag("uniform vec4 a[2];", "for (int i = 0; i < 2; i++) { gl_FragColor += a[i]; }")),
        ("ES 1.00 sampler index from a uniform", false, VS, &frag("uniform sampler2D t[2]; uniform int k;", "gl_FragColor = texture2D(t[k], vec2(0.5));")),
        ("texture2DLod in a vertex shader", true,
         "attribute vec4 p; uniform sampler2D t; varying vec4 c; void main() { gl_Position = p; c = texture2DLod(t, p.xy, 1.0) + texture2DProjLod(t, p.xyz, 0.0); }",
         &frag("varying vec4 c;", "gl_FragColor = c;")),
        ("texture bias in a vertex shader", false, "attribute vec4 p; uniform sampler2D t; void main() { gl_Position = texture2D(t, p.xy, 1.0); }", FS),
    ]);
}

#[test]
fn es300_block_arrays_outputs_and_sampler_indices() {
    let fs = |globals: &str, body: &str| format!("#version 300 es\nprecision mediump float;\n{globals}\nvoid main() {{ {body} }}");
    let blocks = link(VS300, &fs(
        "layout(location = 0) out vec4 o; uniform Data { float r; float g; } data[2];",
        "o = vec4(data[0].r, data[1].g, 0.0, 1.0);",
    )).expect("a block instance array is one block per element");
    let names: Vec<&str> = blocks.reflection.uniform_blocks.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["Data[0]", "Data[1]"]);
    assert_ne!(blocks.reflection.uniform_blocks[0].ubo_slot, blocks.reflection.uniform_blocks[1].ubo_slot);
    assert!(blocks.reflection.uniforms.iter().any(|u| u.name == "Data.g" && u.byte_offset == 4), "members are named by the block");

    check(&[
        ("a block array instance needs an index", false, VS300, &fs("out vec4 o; uniform B { vec4 m; } inst[1];", "o = inst.m;")),
        ("a block array element is no value", false, VS300, &fs("out vec4 o; uniform B { vec4 m; } inst[1];", "inst[0]; o = vec4(1.0);")),
        ("several outputs need locations", false, VS300, &fs("out vec4 a; out vec4 b;", "a = vec4(1.0); b = vec4(0.0);")),
        ("several outputs with locations", true, VS300, &fs("layout(location = 0) out vec4 a; layout(location = 1) out vec4 b;", "a = vec4(1.0); b = vec4(0.0);")),
        ("sampler array at a constant index", true, VS300, &fs("out vec4 o; uniform sampler2D t[2];", "o = texture(t[0], vec2(0)) + texture(t[1], vec2(0));")),
        ("sampler array at a loop index", false, VS300, &fs("out vec4 o; uniform sampler2D t[2];", "for (int i = 0; i < 2; i++) { o += texture(t[i], vec2(0)); }")),
    ]);
}

#[test]
fn writable_inputs_are_local_to_each_function() {
    use makepad_shader::shader_ir::{ExprKind, Stmt};
    let program = link(VS300, "#version 300 es
        precision highp float; uniform sampler2D s; out vec4 color;
        int advance(int n) { while (n < 3) { n++; } return n; }
        float sampleAt(sampler2D t, float x) { x += 0.5; return texture(t, vec2(x)).r; }
        void main() { color = vec4(float(advance(0)), sampleAt(s, 0.0), 0.0, 1.0); }")
        .expect("writable function inputs");
    let mut copies = 0;
    for f in &program.ir.functions {
        if let Some(Stmt::Local(local, value)) = f.body.first() {
            if matches!(f.exprs[*value as usize].kind, ExprKind::Param(0)) {
                assert!(f.locals[*local as usize].mutable);
                copies += 1;
            }
        }
    }
    assert_eq!(copies, 2, "ordinary and sampler-specialized functions each make a writable copy");
}

#[test]
fn float_classification_uses_all_magnitude_bits_per_lane() {
    use makepad_shader::shader_ir::{BinOp, ExprKind, IrLit};
    let program = link(VS300, "#version 300 es
        precision highp float; uniform vec2 v; out vec4 color;
        void main() { color = vec4(isinf(v), isnan(v)); }").expect("vector float classification");
    let mut comparisons = Vec::new();
    for f in &program.ir.functions {
        let splat = |id: u32| match &f.exprs[id as usize].kind {
            ExprKind::Construct(args) if args.len() == 1 => match f.exprs[args[0] as usize].kind {
                ExprKind::Lit(IrLit::U32(v)) => Some(v),
                _ => None,
            },
            _ => None,
        };
        for expr in &f.exprs {
            let ExprKind::Binary(op, lhs, rhs) = expr.kind else { continue };
            if let ExprKind::Binary(BinOp::BitAnd, _, mask) = f.exprs[lhs as usize].kind {
                assert_eq!(splat(mask), Some(0x7fff_ffff));
                assert_eq!(splat(rhs), Some(f32::INFINITY.to_bits()));
                comparisons.push(op);
            }
        }
    }
    assert_eq!(comparisons, [BinOp::Eq, BinOp::Gt]);
}

#[test]
fn normalized_packing_masks_only_the_signed_low_word() {
    use makepad_shader::shader_ir::{BinOp, ExprKind, IrLit};
    let program = link(VS300, "#version 300 es
        precision highp float; uniform vec2 v; out vec4 color;
        void main() { color = vec4(float(packUnorm2x16(v)), float(packSnorm2x16(v)), 0.0, 1.0); }").unwrap();
    let mut masked = Vec::new();
    for f in &program.ir.functions {
        for expr in &f.exprs {
            let ExprKind::Binary(BinOp::BitOr, lo, hi) = expr.kind else { continue };
            let ExprKind::Binary(BinOp::Shl, _, shift) = f.exprs[hi as usize].kind else { panic!("missing high word") };
            assert!(matches!(f.exprs[shift as usize].kind, ExprKind::Lit(IrLit::U32(16))));
            if let ExprKind::Binary(BinOp::BitAnd, _, mask) = f.exprs[lo as usize].kind {
                assert!(matches!(f.exprs[mask as usize].kind, ExprKind::Lit(IrLit::U32(0xffff))));
                masked.push(true);
            } else {
                masked.push(false);
            }
        }
    }
    assert_eq!(masked, [false, true]);
}

#[test]
fn unsigned_shift_count_keeps_signed_result() {
    use makepad_shader::shader_ir::{BinOp, ExprKind, TY_I32};

    let program = link(VS300, "#version 300 es
        precision highp float; uniform uint count; out vec4 color;
        void main() { color = vec4(float((-8 >> count) >> 1)); }").expect("mixed shift operands");
    let shifts = program.ir.functions.iter().flat_map(|f| &f.exprs)
        .filter(|e| matches!(e.kind, ExprKind::Binary(BinOp::Shr, ..)))
        .map(|e| e.ty).collect::<Vec<_>>();
    assert_eq!(shifts, [TY_I32, TY_I32]);
}

#[test]
fn indexed_swizzle_writes_the_original_vector() {
    use makepad_shader::shader_ir::{ExprKind, IrLit};

    let program = link(VS300, "#version 300 es
        precision highp float; uniform int i; out vec4 color;
        void main() {
            vec4 value = vec4(1.0);
            value.wzyx.ywx[i] += 2.0;
            color = value;
        }").expect("indexed swizzle assignment");
    let mut mapped = false;
    for f in &program.ir.functions {
        for expr in &f.exprs {
            let ExprKind::Index(base, _) = expr.kind else { continue };
            match &f.exprs[base as usize].kind {
                ExprKind::Swizzle(..) => panic!("write would target a swizzle temporary"),
                ExprKind::Construct(lanes) if lanes.len() == 3 => {
                    mapped |= lanes.iter().zip([2, 0, 3]).all(|(&id, expected)| {
                        matches!(f.exprs[id as usize].kind, ExprKind::Lit(IrLit::U32(v)) if v == expected)
                    });
                }
                _ => {}
            }
        }
    }
    assert!(mapped, "the nested swizzle must select z, x and w");
}

#[test]
fn modf_evaluates_its_indexed_output_once() {
    use makepad_shader::shader_ir::{BinOp, Builtin, ExprKind, Stmt};

    let program = link(VS300, "#version 300 es
        precision highp float; uniform float x; out vec4 color;
        void main() {
            int i = 0;
            vec2 whole = vec2(0.0);
            float part = modf(x, whole[i++]);
            color = vec4(whole, part, float(i));
        }").expect("modf with indexed output");
    let exprs = program.ir.functions.iter().flat_map(|f| &f.exprs);
    let stmts = program.ir.functions.iter().flat_map(|f| &f.body);
    assert_eq!(exprs.filter(|e| matches!(e.kind, ExprKind::Builtin(Builtin::Trunc, _))).count(), 1);
    assert_eq!(stmts.filter(|s| matches!(s, Stmt::CompoundAssign(_, BinOp::Add, _))).count(), 1);
}

#[test]
fn component_wise_matrix_arithmetic_reaches_spirv() {
    let req = WebGlProgramCompileReq {
        vertex_source: "void main() { const mat4 q = mat4(2.0) / mat4(3.0); gl_Position = q[0]; }".into(),
        fragment_source: frag("uniform mat3 m;", "
            mat3 x = 1.0 / (m + 2.0);
            x /= 2.0;
            x /= m;
            gl_FragColor = vec4(matrixCompMult(x, 1.0 - m)[1], 1.0);
        "),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: false,
    };
    compile_webgl_program(&req, ShaderTargetDialect::SpirV, &ShaderCompileLimits::DEFAULT)
        .expect("component-wise arithmetic on both stages");
}

#[test]
fn matrix_attributes_products_and_infinities_reach_metal() {
    let program = link(
        "attribute vec4 p; attribute mat3 m; varying vec3 c; void main() { mat3 a = m; a *= m; c = a[2]; gl_Position = p; }",
        &frag("varying vec3 c;", "gl_FragColor = vec4(c, 1.0);"),
    ).expect("matrix attribute");
    let text = msl(&program);
    let m = program.reflection.attributes.iter().find(|a| a.name == "m").expect("m is active").location;
    for column in m..m + 3 {
        assert!(text.contains(&format!("_mp_p{column}[2]")), "column {column} of the matrix attribute is fetched: {text}");
    }
    assert!(!text.contains("*="), "a matrix product is assigned, not compounded: {text}");

    let filled = link(VS, &frag("uniform vec4 v;", "mat2 m = mat2(v); gl_FragColor = vec4(m[0], m[1]);")).expect("mat2 from a vec4");
    let init = msl(&filled).lines().find(|l| l.contains("float2x2 l0_m")).expect("the matrix local");
    assert!([".x", ".y", ".z", ".w"].iter().all(|lane| init.contains(lane)), "a vector fills a matrix column by column: {init}");

    // Arguments evaluate left to right, and a variable passed by reference twice is copied.
    let order = link(VS, &frag(
        "int g; int bump(int v) { g += v; return v; } int f(float a, int b, bool c, int d) { return c ? b + int(a) + d : -1; }
         void neg(inout float a[2], inout float b[2]) { a[0] = -a[0]; b[1] = a[0]; }",
        "float arr[2]; arr[0] = 1.0; arr[1] = 2.0; neg(arr, arr); gl_FragColor = vec4(f(float(g = 3), bump(2), --g > 0, g), arr[0], arr[1], 1.0);",
    )).expect("argument order");
    let text = msl(&order);
    let call = text.lines().find(|l| l.contains("fs_f(_mp")).expect("the call of f");
    assert!(!call.contains("var_fs_g_g = ") && call.matches("_t").count() >= 2, "earlier arguments are held before later effects: {call}");
    let call = text.lines().find(|l| l.contains("fs_neg(_mp")).expect("the call of neg");
    assert!(!call.contains("l0_arr"), "aliased inout arguments pass copies: {call}");

    // A value computed and dropped leaves no `type(name);` statement behind.
    let dropped = link(VS, &frag("int n; float f() { n++; return 1.0; }", "float c = 0.0; bool(c = 2.0); c; bool(f()); gl_FragColor = vec4(c);")).expect("dropped values");
    assert!(!msl(&dropped).lines().any(|l| l.trim_start().starts_with("bool(")), "{}", msl(&dropped));
    assert_eq!(msl(&dropped).matches("fs_f(_mp)").count(), 1, "a dropped value still runs its calls");

    let inf = link(VS300, "#version 300 es\nprecision highp float; out vec4 o; uniform float u;
        void main() { float f = -1.0e2048 + u; o = vec4(isinf(f) && f < 0.0, isinf(1.0e40), 1.0e-50 == 0.0, 1.0); }")
        .expect("out-of-range float literals");
    let text = msl(&inf);
    assert!(text.contains("0x7f800000") || text.contains("2139095040"), "infinity is spelled by its bits: {text}");
    assert!(!text.contains("/ 0.0"), "no division by zero stands in for infinity: {text}");
}

#[test]
fn texture_fetch_uses_view_bounds_and_shadow_cube_uses_depth() {
    let program = link(VS300, r#"#version 300 es
        precision highp float;
        uniform highp samplerCubeShadow shadows[1];
        uniform highp sampler2DArray colors;
        uniform int lod;
        out vec4 result;
        void main() {
            ivec3 size = textureSize(colors, lod);
            result = texelFetchOffset(colors, size - 1, lod, ivec2(1, 0));
            result += vec4(texture(shadows[0], vec4(1)));
        }"#).expect("query an array view and sample a depth cube");
    let uniforms = &program.reflection.uniforms;
    assert!(uniforms.iter().any(|u| u.name == "shadows[0]" && u.size == 1));
    let offset = program.reflection.frag_y_uniform_offset.unwrap() + 8;
    assert_eq!(program.reflection.default_uniform_block_bytes, offset.next_multiple_of(16) + 32);
    let text = msl(&program);
    assert!(text.contains("depthcube<float>"), "{text}");
    assert!(text.contains(".read(") && text.contains(".sample_compare("), "{text}");
}

#[test]
fn frag_data_loop_writes_the_indexed_output() {
    let program = link(VS, r#"#extension GL_EXT_draw_buffers : require
        precision mediump float;
        void main() {
            for (int i = 0; i < gl_MaxDrawBuffers; ++i) {
                gl_FragData[i] = vec4(float(i));
            }
        }"#).expect("write each enabled draw buffer");
    assert_eq!(program.reflection.frag_output_mask, 255);
    let text = msl(&program);
    assert!(text.contains("fs_frag_data["), "{text}");
}

#[test]
fn depth_slots_read_only_red() {
    use makepad_web_gpu_shader::emit::{depth_as_red, emit_program};
    let program = link(VS300, r#"#version 300 es
        precision highp float;
        uniform sampler2D color[2];
        uniform highp isampler2D ids;
        uniform highp sampler2DShadow shadow;
        out vec4 result;
        void main() {
            result = texture(color[0], vec2(0.5)) + texture(color[1], vec2(0.5)) + texelFetch(color[1], ivec2(0), 0)
                + vec4(texelFetch(ids, ivec2(0), 0)) + texture(shadow, vec3(0.5));
        }"#).expect("link");
    for (slots, reads) in [(0, 0), (1, 1), (2, 2), (3, 3), (12, 0)] {
        let ir = depth_as_red(&program.ir, slots);
        let CompiledShaderBlob::Text(text) = emit_program(&ir, ShaderTargetDialect::Msl, &program.interface, !0).expect("emit") else { panic!("MSL is text") };
        assert_eq!(text.matches(".x, 0.0, 0.0, 1.0)").count(), reads, "{slots:#b}: {text}");
    }
}

/// Each stage compiles on its own and shares only the uniforms and varyings both declare: a
/// global of one stage never resolves to a declaration of the other stage of the same name.
#[test]
fn stage_globals_resolve_within_their_stage() {
    let texture = io(|k| matches!(k, IrIo::Texture(_)));
    let uniforms = io(|k| k == IrIo::UniformBuffer);
    // Stages minified one by one: a vertex const and a fragment sampler named `H`.
    let p = link(
        "attribute vec2 a; const float H = 256.0; varying vec2 t;
         vec2 ja(vec2 q) { q *= ceil(H / q); return q; }
         void main() { t = ja(a); gl_Position = vec4(a * H, 0.0, 1.0); }",
        &frag("uniform sampler2D H; varying vec2 t;", "gl_FragColor = texture2D(H, t);"),
    ).expect("a vertex const and a fragment sampler of one name");
    assert!(stage_reads(&p, "vs", named("vs_g_H")) && !stage_reads(&p, "vs", &texture), "{}", msl(&p));
    assert!(stage_reads(&p, "fs", &texture), "{}", msl(&p));

    // A vertex attribute and a vertex private named as fragment uniforms.
    let p = link(
        "attribute vec4 a; float u = 2.0; void main() { gl_Position = a * u; }",
        &frag("uniform float a; uniform vec4 u;", "gl_FragColor = u * a;"),
    ).expect("vertex attribute `a` and private `u`, fragment uniforms `a` and `u`");
    assert!(stage_reads(&p, "vs", io(|k| k == IrIo::Geometry)) && stage_reads(&p, "vs", named("vs_g_u")), "{}", msl(&p));
    assert!(!stage_reads(&p, "vs", &uniforms) && stage_reads(&p, "fs", &uniforms), "{}", msl(&p));

    // A vertex private named as a fragment output; a fragment private named as a vertex varying.
    let p = link(
        "#version 300 es\nin vec4 p; out vec2 w; float c; void main() { c = p.x; w = p.xy * c; gl_Position = p; }",
        "#version 300 es\nprecision mediump float; out vec4 c; float w = 0.5; void main() { c = vec4(w); }",
    ).expect("vertex private `c` and varying `w`, fragment output `c` and private `w`");
    assert!(stage_reads(&p, "vs", named("vs_g_c")) && !stage_reads(&p, "vs", named("c")), "{}", msl(&p));
    assert!(stage_reads(&p, "fs", named("fs_g_w")) && !stage_reads(&p, "fs", named("w")), "{}", msl(&p));

    // Block members are a stage's own, and each stage names a shared block's instance itself.
    let p = link(
        "#version 300 es\nin vec4 p; uniform Shared { vec4 k; }; uniform Inst { vec4 x; } vi; float q = 2.0;
         void main() { gl_Position = p * k * vi.x * q; }",
        "#version 300 es\nprecision mediump float; uniform Inst { vec4 x; } fi; uniform Frag { vec4 q; };
         const float k = 0.5; out vec4 o; void main() { o = fi.x * q * k; }",
    ).expect("block members named as the other stage's globals, and instance names per stage");
    assert!(stage_reads(&p, "vs", named("vs_g_q")) && !stage_reads(&p, "vs", named("Frag")), "{}", msl(&p));
    assert!(stage_reads(&p, "fs", named("fs_g_k")) && !stage_reads(&p, "fs", named("Shared")), "{}", msl(&p));
    assert!(stage_reads(&p, "vs", named("Inst")) && stage_reads(&p, "fs", named("Inst")), "{}", msl(&p));

    // A struct uniform or block member both stages declare loads as each stage's own struct.
    let p = link(
        "#version 300 es\nin vec4 p; struct L { vec4 c; }; uniform B { L m; }; uniform L u;
         void main() { L v = m; L w = u; gl_Position = p * v.c * w.c; }",
        "#version 300 es\nprecision highp float; struct X { float y; }; struct L { vec4 c; }; uniform B { L m; };
         uniform L u; out vec4 o; void main() { L v = m; L w = u; X x = X(1.0); o = v.c * w.c * x.y; }",
    ).expect("struct uniforms of a struct each stage declares");
    let vs_struct = p.ir.structs.iter().position(|s| s.name == shader_ident_id("L")).expect("the vertex struct") as u32;
    let vs_ty = p.ir.types.iter().position(|t| *t == IrTy::Struct(vs_struct)).expect("its type") as u32;
    assert!(stage_uses(&p, "vs", |_, ty| ty == vs_ty) && !stage_uses(&p, "fs", |_, ty| ty == vs_ty), "{}", msl(&p));

    // A stage's uniform vectors count its own uniforms, not a name the other stage's uniform has.
    check(&[(
        "a vertex local named as a fragment uniform array", true,
        "attribute vec4 p; uniform vec4 own[500]; void main() { vec4 big = own[1]; gl_Position = p + big; }",
        &frag("uniform vec4 big[600];", "gl_FragColor = big[1];"),
    )]);
}
