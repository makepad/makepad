#![forbid(unsafe_code)]

use std::collections::BTreeSet;

use makepad_shader::shader_ir::{ExprKind, IrModule};
use makepad_web_gpu_shader::{
    compile_webgl_program, CompiledShaderBlob, ShaderCompileLimits, ShaderTargetDialect,
};
use makepad_web_types::WebGlProgramCompileReq;

const VS: &str = r#"#version 300 es
    in vec3 position;
    in vec2 uv;
    out vec2 vUv;
    void main() { vUv = uv; gl_Position = vec4(position, 1.0); }
"#;

const VS100: &str = r#"
    attribute vec3 position;
    attribute vec2 uv;
    varying vec2 vUv;
    void main() { vUv = uv; gl_Position = vec4(position, 1.0); }
"#;

/// An ES 1.00 program: there a sampler array may be indexed by a loop index.
fn program(fs_body: &str) -> WebGlProgramCompileReq {
    let fs = format!(
        r#"precision highp float;
        uniform sampler2D shadowMaps[3];
        uniform sampler2D baseMap;
        uniform int dynIndex;
        varying vec2 vUv;
        float sampleShadow(sampler2D map, vec2 coord, float bias) {{ return texture2D(map, coord).r - bias; }}
        vec4 tint(sampler2D a, sampler2D b, vec2 c) {{ return texture2D(a, c) * texture2D(b, c); }}
        void main() {{ {fs_body} }}
    "#
    );
    WebGlProgramCompileReq {
        vertex_source: VS100.into(),
        fragment_source: fs,
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    }
}

/// Sampler slots each function named `{prefix}*` samples, one set per function.
fn sampled_slots(ir: &IrModule, prefix: &str) -> Vec<BTreeSet<u32>> {
    ir.functions
        .iter()
        .filter(|f| f.name.starts_with(prefix))
        .map(|f| {
            f.exprs
                .iter()
                .filter_map(|e| match &e.kind {
                    ExprKind::Sample(s) => Some(s.sampler),
                    _ => None,
                })
                .collect()
        })
        .collect()
}

#[test]
fn glsl_sampler_parameter_and_array_index_lower_cleanly() {
    let limits = ShaderCompileLimits::DEFAULT;
    let ok = program(
        "float s = 0.0;
         for (int i = 0; i < 3; i++) { s += sampleShadow(shadowMaps[i], vUv, 0.01); }
         s += sampleShadow(shadowMaps[1], vUv, 0.0);
         s += texture2D(shadowMaps[2], vUv).g + texture2D(shadowMaps[1 + 0], vUv).b;
         gl_FragColor = tint(baseMap, shadowMaps[0], vUv) * s;",
    );
    let compiled = compile_webgl_program(&ok, ShaderTargetDialect::Msl, &limits)
        .expect("sampler parameters, sampler array elements and a loop over them must lower");

    // Reflection: the array spans slots 0..3, baseMap takes slot 3.
    let slot = |name: &str| compiled.reflection.uniforms.iter().find(|u| u.name == name).and_then(|u| u.sampler_slot);
    assert_eq!(slot("shadowMaps[0]"), Some(0), "array base slot");
    assert_eq!(slot("baseMap"), Some(3), "slot after the 3-element array");

    // One sampleShadow specialization per array element: the unrolled loop's three, and the
    // later shadowMaps[1] call reusing its specialization.
    let shadow = sampled_slots(&compiled.ir, "fs_sampleShadow_sp");
    let shadow_slots: BTreeSet<u32> = shadow.iter().flatten().copied().collect();
    assert_eq!(shadow.len(), 3, "one specialization per distinct sampler: {shadow:?}");
    assert!(shadow.iter().all(|s| s.len() == 1), "each specialization samples its own element: {shadow:?}");
    assert_eq!(shadow_slots, BTreeSet::from([0, 1, 2]), "specializations cover every element");
    assert_eq!(sampled_slots(&compiled.ir, "fs_tint_sp"), vec![BTreeSet::from([0, 3])], "two sampler params bound");
    // main samples constant-indexed elements 2 and 1 directly.
    assert_eq!(sampled_slots(&compiled.ir, "fs_main"), vec![BTreeSet::from([1, 2])], "constant indices resolve");
    assert!(
        !compiled.ir.functions.iter().any(|f| f.name == "fs_sampleShadow" || f.name == "fs_tint"),
        "sampler-taking helpers are only lowered as specializations"
    );
    let CompiledShaderBlob::Text(msl) = &compiled.blob else { panic!("MSL is text") };
    for f in compiled.ir.functions.iter().filter(|f| f.name.contains("_sp")) {
        assert!(msl.contains(f.name.as_str()), "specialization {} reaches the MSL", f.name);
    }

    // Errors: out-of-bounds constant index, and a non-constant index.
    let oob = compile_webgl_program(&program("gl_FragColor = texture2D(shadowMaps[3], vUv);"), ShaderTargetDialect::Msl, &limits);
    let msg = oob.expect_err("index 3 of a 3-element sampler array").to_string();
    assert!(msg.contains("out of bounds") && msg.contains("shadowMaps"), "bounds error names the array: {msg}");
    let dynamic = compile_webgl_program(&program("gl_FragColor = texture2D(shadowMaps[dynIndex], vUv);"), ShaderTargetDialect::Msl, &limits);
    let msg = dynamic.expect_err("uniform-indexed sampler array").to_string();
    assert!(msg.contains("shadowMaps") && msg.contains("constant"), "dynamic index error is explicit: {msg}");
    // ES 3.00 takes constant expressions only: a loop index is not one.
    let looped = fragment300("", "float s = 0.0; for (int i = 0; i < 3; i++) { s += texture(maps[i], vUv).r; } fragColor = vec4(s);");
    let msg = compile_err(&looped, &limits, "loop-indexed sampler array in ES 3.00");
    assert!(msg.contains("maps") && msg.contains("constant"), "ES 3.00 loop index error is explicit: {msg}");
}

/// An ES 1.00 fragment shader over `tex2d`, `texCube` and `maps[3]`.
fn fragment(decls: &str, main_body: &str) -> WebGlProgramCompileReq {
    let fs = format!(
        r#"precision highp float;
        uniform sampler2D tex2d;
        uniform samplerCube texCube;
        uniform sampler2D maps[3];
        varying vec2 vUv;
        {decls}
        void main() {{ {main_body} }}
    "#
    );
    WebGlProgramCompileReq { vertex_source: VS100.into(), fragment_source: fs, explicit_attrib_locations: Vec::new(), is_webgl2: true }
}

fn fragment300(decls: &str, main_body: &str) -> WebGlProgramCompileReq {
    let fs = format!(
        r#"#version 300 es
        precision highp float;
        uniform sampler2D tex2d;
        uniform samplerCube texCube;
        uniform sampler2D maps[3];
        in vec2 vUv;
        out vec4 fragColor;
        {decls}
        void main() {{ {main_body} }}
    "#
    );
    WebGlProgramCompileReq { vertex_source: VS.into(), fragment_source: fs, explicit_attrib_locations: Vec::new(), is_webgl2: true }
}

fn compile_err(req: &WebGlProgramCompileReq, limits: &ShaderCompileLimits, what: &str) -> String {
    compile_webgl_program(req, ShaderTargetDialect::Msl, limits).map(|_| ()).expect_err(what).to_string()
}

#[test]
fn sampler_specialization_keeps_interleaved_values_and_reuses_all_bindings() {
    let req = fragment(
        "vec4 combine(float scale, sampler2D a[3], vec2 uv, samplerCube sky, sampler2D base) {
            return scale * texture2D(a[2], uv) + textureCube(sky, vec3(uv, 1.0)) + texture2D(base, uv);
         }",
        "gl_FragColor = combine(0.5, maps, vUv, texCube, tex2d) + combine(1.0, maps, vUv.yx, texCube, tex2d);",
    );
    let program = compile_webgl_program(&req, ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT).unwrap();
    let slot = |name| program.reflection.uniforms.iter().find(|u| u.name == name).unwrap().sampler_slot.unwrap();
    let expected = BTreeSet::from([slot("maps[0]") + 2, slot("texCube"), slot("tex2d")]);
    assert_eq!(sampled_slots(&program.ir, "fs_combine_sp"), [expected]);
    let helper = program.ir.functions.iter().find(|f| f.name.starts_with("fs_combine_sp")).unwrap();
    assert_eq!(helper.params.iter().map(|p| program.ir.lanes(p.ty)).collect::<Vec<_>>(), [1, 2]);
}

#[test]
fn glsl_sampler_helpers_pick_typed_overloads_and_pass_scoped_arrays() {
    let limits = ShaderCompileLimits::DEFAULT;
    let req = fragment(
        "vec4 f(sampler2D s, vec2 uv) { return texture2D(s, uv); }
         vec4 f(samplerCube s, vec3 d) { return textureCube(s, d) * 2.0; }
         vec4 sumAll(sampler2D arr[3], vec2 uv) {
             vec4 acc = vec4(0.0);
             for (int k = 0; k < 3; k++) { acc += f(arr[k], uv); }
             return acc + f(arr[2], uv);
         }",
        "gl_FragColor = f(texCube, vec3(vUv, 1.0)) + f(tex2d, vUv) + sumAll(maps, vUv);",
    );
    let compiled = compile_webgl_program(&req, ShaderTargetDialect::Msl, &limits)
        .expect("same-arity sampler overloads and a sampler array parameter must lower");
    let slot = |name: &str| compiled.reflection.uniforms.iter().find(|u| u.name == name).and_then(|u| u.sampler_slot).unwrap();
    let (s2d, scube, maps0) = (slot("tex2d"), slot("texCube"), slot("maps[0]"));
    let ir = &compiled.ir;
    let vec_lanes = |ty| ir.lanes(ty);

    // Each `f` specialization: the slot it samples and its value parameter's lane count.
    let f_specs: Vec<(BTreeSet<u32>, u32)> = ir
        .functions
        .iter()
        .filter(|f| f.name.starts_with("fs_f_sp"))
        .map(|f| {
            let slots = f.exprs.iter().filter_map(|e| match &e.kind { ExprKind::Sample(s) => Some(s.sampler), _ => None }).collect();
            (slots, vec_lanes(f.params[0].ty))
        })
        .collect();
    assert!(f_specs.contains(&(BTreeSet::from([scube]), 3)), "the cube sampler takes the samplerCube/vec3 overload: {f_specs:?}");
    assert!(f_specs.contains(&(BTreeSet::from([s2d]), 2)), "the 2D sampler takes the sampler2D/vec2 overload: {f_specs:?}");
    assert!(f_specs.iter().all(|(s, lanes)| (*lanes == 3) == s.contains(&scube)), "only the cube call uses the vec3 body: {f_specs:?}");
    // The scoped array reaches the nested specializations: one per element, each its own slot.
    let map_slots: BTreeSet<u32> = f_specs.iter().filter(|(s, _)| !s.contains(&scube) && !s.contains(&s2d)).flat_map(|(s, _)| s.clone()).collect();
    assert_eq!(map_slots, BTreeSet::from([maps0, maps0 + 1, maps0 + 2]), "arr[k] and arr[2] resolve through the parameter: {f_specs:?}");
    assert_eq!(f_specs.len(), 5, "one specialization per distinct sampler (arr[2] reused): {f_specs:?}");
    assert_eq!(sampled_slots(ir, "fs_sumAll_sp").len(), 1, "the array helper specializes once");

    // A sampler kind no overload takes is an error, not the first overload's body.
    let shadow = fragment300(
        "precision highp sampler2DShadow;
         uniform sampler2DShadow sh;
         vec4 f(sampler2D s, vec2 uv) { return texture(s, uv); }",
        "fragColor = f(sh, vUv);",
    );
    let msg = compile_err(&shadow, &limits, "sampler2DShadow passed to a sampler2D-only helper");
    assert!(msg.contains("no overload") && msg.contains("'f'"), "kind mismatch names the helper: {msg}");
}

#[test]
fn glsl_sampler_lowering_rejects_recursion_out_induction_and_runaway_expansion() {
    let limits = ShaderCompileLimits::DEFAULT;
    // A helper reaching itself, directly or through another helper.
    for decls in [
        "vec4 r(sampler2D s, vec2 uv) { return uv.x > 0.5 ? texture(s, uv) : r(s, uv * 2.0); }",
        "vec4 b(sampler2D s, vec2 uv);
         vec4 a(sampler2D s, vec2 uv) { return b(s, uv); }
         vec4 b(sampler2D s, vec2 uv) { return uv.x > 0.5 ? texture(s, uv) : a(s, uv * 2.0); }",
    ] {
        let fname = if decls.starts_with("vec4 r") { "r" } else { "a" };
        let req = fragment300(decls, &format!("fragColor = {fname}(tex2d, vUv);"));
        let msg = compile_err(&req, &limits, "recursive sampler helper");
        assert!(msg.contains("calls itself"), "recursion is rejected while specializing, before expansion: {msg}");
    }

    // The induction variable passed to an `inout` parameter is no loop index of ES 1.00,
    // and in ES 3.00 the index into the sampler array is not a constant.
    let bump = fragment300(
        "void bump(inout int k) { k += 1; }",
        "float s = 0.0; for (int i = 0; i < 3; i++) { s += texture(maps[i], vUv).r; bump(i); } fragColor = vec4(s);",
    );
    let msg = compile_err(&bump, &limits, "induction variable written through inout");
    assert!(msg.contains("maps") && msg.contains("constant"), "an inout-mutated index is not unrolled: {msg}");
    let bump100 = fragment(
        "void bump(inout int k) { k += 1; }",
        "float s = 0.0; for (int i = 0; i < 3; i++) { s += texture2D(maps[i], vUv).r; bump(i); } gl_FragColor = vec4(s);",
    );
    let msg = compile_err(&bump100, &limits, "ES 1.00 loop index written through inout");
    assert!(msg.contains("loop index 'i'"), "an ES 1.00 loop body leaves its index alone: {msg}");
    let read_only = fragment(
        "float twice(int k) { return float(k) * 2.0; }",
        "float s = 0.0; for (int i = 0; i < 3; i++) { s += texture2D(maps[i], vUv).r * twice(i); } gl_FragColor = vec4(s);",
    );
    compile_webgl_program(&read_only, ShaderTargetDialect::Msl, &limits).expect("an `in` argument still unrolls");

    // Expansion past the budget fails while lowering: nested sampler loops of 60000 x 60000
    // copies (no hang), and more specializations than the function limit.
    let nested = fragment(
        "",
        "float s = 0.0;
         for (int i = 0; i < 60000; i++) { for (int j = 0; j < 60000; j++) { s += texture2D(maps[(i + j) - (i + j) / 3 * 3], vUv).r; } }
         gl_FragColor = vec4(s);",
    );
    let msg = compile_err(&nested, &limits, "nested unrolled sampler loops past the expression limit");
    assert!(msg.contains("expression") && msg.contains("limit"), "expression budget error: {msg}");
    let small = ShaderCompileLimits { max_ir_exprs: 2_000, ..limits };
    let inner = fragment(
        "",
        "float s = 0.0;
         for (int i = 0; i < 40; i++) { for (int j = 0; j < 40; j++) { s += texture2D(maps[(i + j) - (i + j) / 3 * 3], vUv).r; } }
         gl_FragColor = vec4(s);",
    );
    let msg = compile_err(&inner, &small, "cumulative unrolled copies past a small expression limit");
    assert!(msg.contains("while lowering GLSL") || msg.contains("unrolling"), "charged during the unroll: {msg}");
    let few_fns = ShaderCompileLimits { max_ir_functions: 4, ..limits };
    let many_specs = fragment300(
        "vec4 g(sampler2D s) { return texture(s, vUv); }",
        "fragColor = g(maps[0]) + g(maps[1]) + g(maps[2]) + g(tex2d);",
    );
    let msg = compile_err(&many_specs, &few_fns, "more specializations than the function limit");
    assert!(msg.contains("function count") && msg.contains("while lowering GLSL"), "function budget during specialization: {msg}");
}

#[test]
fn glsl_integer_cube_samplers_precision_reflection_and_builtins() {
    let limits = ShaderCompileLimits::DEFAULT;
    let fs = r#"#version 300 es
        precision highp float;
        precision highp int;
        precision highp isamplerCube;
        precision highp usamplerCube;
        uniform isamplerCube uICube;
        uniform usamplerCube uUCube;
        in vec3 vDir;
        out vec4 fragColor;
        ivec4 sampleI(isamplerCube s, vec3 d) { return texture(s, d); }
        uvec4 sampleU(usamplerCube s, vec3 d) { return textureLod(s, d, 0.0); }
        void main() {
            ivec2 szI = textureSize(uICube, 0);
            ivec2 szU = textureSize(uUCube, 0);
            ivec4 iv = sampleI(uICube, vDir) + textureGrad(uICube, vDir, dFdx(vDir), dFdy(vDir));
            uvec4 uv = sampleU(uUCube, vDir);
            fragColor = vec4(float(iv.r + szI.x) + float(uv.g & 255u) + float(szU.y), 0.0, 0.0, 1.0);
        }
    "#;
    let vs = r#"#version 300 es
        in vec3 position;
        out vec3 vDir;
        void main() { vDir = position; gl_Position = vec4(position, 1.0); }
    "#;
    let req = WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    };
    let compiled = compile_webgl_program(&req, ShaderTargetDialect::Msl, &limits)
        .expect("isamplerCube and usamplerCube precision + uniforms + builtins must compile");
    let find_ty = |name: &str| {
        compiled
            .reflection
            .uniforms
            .iter()
            .find(|u| u.name == name)
            .map(|u| (u.var_type, u.sampler_slot))
    };
    assert_eq!(find_ty("uICube"), Some((makepad_web_types::GpuShaderVarType::ISamplerCube, Some(0))));
    assert_eq!(find_ty("uUCube"), Some((makepad_web_types::GpuShaderVarType::USamplerCube, Some(1))));
    for dialect in [
        ShaderTargetDialect::SpirV,
        ShaderTargetDialect::Hlsl,
        ShaderTargetDialect::GlslEs300,
    ] {
        makepad_web_gpu_shader::emit::emit_module(&compiled.ir, dialect)
            .unwrap_or_else(|e| panic!("emit {dialect:?} failed: {e}"));
    }
}

#[test]
fn size_queries_keep_reflection_without_requiring_sampled_images() {
    let req = fragment300("uniform highp sampler3D volume; uniform sampler2D tint;",
        "fragColor = texture(tint, vUv) * float(textureSize(volume, 1).z);");
    for target in [ShaderTargetDialect::Msl, ShaderTargetDialect::SpirV] {
        let p = compile_webgl_program(&req, target, &ShaderCompileLimits::DEFAULT).unwrap();
        let slot = |name| p.reflection.uniforms.iter().find(|u| u.name == name).unwrap().sampler_slot.unwrap();
        assert_ne!(slot("volume"), slot("tint"));
        let slots = makepad_web_gpu_shader::render_slots(&p.ir, target);
        assert_eq!(slots.textures.len(), 1);
        assert_eq!(slots.samplers.len(), 1);
        assert_eq!(slots.samplers[0].1, slot("tint"));
        assert_eq!(sampled_slots(&p.ir, "fs_main"), vec![BTreeSet::from([slot("tint")])]);
    }
}
