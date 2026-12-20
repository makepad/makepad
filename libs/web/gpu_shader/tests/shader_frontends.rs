#![forbid(unsafe_code)]

use std::time::Instant;

use makepad_web_gpu_shader::{
    compile_webgl_program, compile_wgsl_module,
    emit::{emit_module, unpack_spirv_stages, validate_spirv_module},
    glsl_pp::preprocess_glsl,
    CompiledShaderBlob, ShaderCompileLimits, ShaderTargetDialect, WEB_SHADER_MAX_LOOP_ITERS,
};
use makepad_web_types::{
    GpuError, GpuShaderStage, GpuShaderVarType, WebGlProgramCompileReq, WebGlShaderVersion,
};

#[test]
fn lexer_spans_and_longest_matches_keep_language_specific_tokens() {
    use makepad_web_gpu_shader::glsl_lex::{lex_glsl, GlslTokKind as G};
    use makepad_web_gpu_shader::wgsl_lex::{lex_wgsl, WgslTokKind as W};

    let gl = lex_glsl(".5e-2f >>= 0x2u ^^ ? 010", true).unwrap();
    let wg = lex_wgsl(".5e-2f >>= 0x2u -> @ 0x1.fp+2h").unwrap();
    assert_eq!(gl.iter().take(6).map(|t| t.span.col).collect::<Vec<_>>(), [1, 8, 12, 17, 20, 22]);
    assert_eq!(wg.iter().take(6).map(|t| t.span.col).collect::<Vec<_>>(), [1, 8, 12, 17, 20, 22]);
    assert_eq!(gl.into_iter().map(|t| t.kind).collect::<Vec<_>>(), [
        G::FloatLit(0.005), G::ShrAssign, G::UintLit(2), G::CaretCaret, G::Question, G::IntLit(8), G::Eof,
    ]);
    assert_eq!(wg.into_iter().map(|t| t.kind).collect::<Vec<_>>(), [
        W::F32Lit(0.005), W::ShrAssign, W::U32Lit(2), W::Arrow, W::At, W::F16Lit(7.75), W::Eof,
    ]);
    assert!(matches!(lex_glsl("1e+", true), Err(GpuError::ShaderCompile(msg)) if msg == "line 1:4: invalid float literal '1e+'"));
    assert!(matches!(lex_wgsl("1e+"), Err(GpuError::ShaderCompile(msg)) if msg == "WGSL line 1:4: bad float '1e+'"));
}

#[test]
fn operator_precedence_respects_glsl_xor_and_wgsl_template_closers() {
    use makepad_web_gpu_shader::{
        glsl_ast::{GlslBinOp as Op, GlslDecl, GlslExprKind::Binary, GlslStmt},
        glsl_lex::lex_glsl, glsl_parse::parse_glsl,
    };
    let limits = ShaderCompileLimits::DEFAULT;
    let tokens = lex_glsl("void main() { a || b ^^ c && d; }", true).unwrap();
    let gl = parse_glsl(&tokens, &limits).unwrap();
    let GlslDecl::Function(f) = &gl.decls[0] else { panic!() };
    let GlslStmt::Expr(expr) = &f.body.as_ref().unwrap()[0] else { panic!() };
    let Binary(Op::Or, _, xor) = &expr.kind else { panic!() };
    let Binary(Op::Xor, _, and) = &xor.kind else { panic!() };
    assert!(matches!(and.kind, Binary(Op::And, _, _)));

    let wg = "@group(0) @binding(0) var<storage, read_write> a: array<array<u32, 1 + 2 * 3>>;
        @compute @workgroup_size(1) fn main() { a[0][6] <<= 2u; }";
    compile_wgsl_module(wg, Some("main"), &[], ShaderTargetDialect::Msl, &limits).unwrap();
}

#[test]
fn rectangular_matrix_products_preserve_rows_and_columns_in_both_languages() {
    use makepad_shader::shader_ir::{BinOp, ExprKind, IrScalar, IrTy};

    let limits = ShaderCompileLimits::DEFAULT;
    let dialect = ShaderTargetDialect::Msl;
    let gl = WebGlProgramCompileReq {
        vertex_source: "#version 300 es
            in mat2x3 base;
            void main() {
                mat2x3 m = 2.0 * base;
                vec3 x = m * vec2(3.0);
                vec2 y = x * m;
                mat3 p = m * transpose(m);
                gl_Position = vec4((p * x).xy, y);
            }".into(),
        fragment_source: "#version 300 es
            precision highp float; out vec4 color; void main() { color = vec4(1.0); }".into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    };
    let wg = "@group(0) @binding(0) var<storage, read_write> a: array<mat2x3f, 2>;
        @compute @workgroup_size(1) fn main(@builtin(local_invocation_index) i: u32) {
            let m = 2 * a[0];
            let x = m * vec2f(3.0);
            let y = x * m;
            let p = m * transpose(m);
            a[1][i].x = (p * x).y + y.x;
        }";
    let gl = compile_webgl_program(&gl, dialect, &limits).unwrap();
    let wg = compile_wgsl_module(wg, Some("main"), &[], dialect, &limits).unwrap();
    for ir in [&gl.ir, &wg.ir] {
        let mut products = Vec::new();
        for f in &ir.functions {
            for expr in &f.exprs {
                let ExprKind::Binary(BinOp::Mul, a, b) = expr.kind else { continue };
                if [a, b].iter().any(|&op| matches!(ir.get(f.ty_of(op)), IrTy::Mat(..))) {
                    products.push(ir.get(expr.ty).clone());
                }
            }
        }
        let vec = |n| IrTy::Vec(n, IrScalar::F32);
        assert_eq!(products, [IrTy::Mat(2, 3), vec(3), vec(2), IrTy::Mat(3, 3), vec(3)]);
    }
}

fn expect_text(blob: CompiledShaderBlob) -> String {
    match blob {
        CompiledShaderBlob::Text(s) => s,
        CompiledShaderBlob::SpirV(_) => panic!("expected text shader blob, got SPIR-V"),
    }
}

fn expect_spirv(blob: CompiledShaderBlob) -> Vec<u32> {
    match blob {
        CompiledShaderBlob::SpirV(w) => w,
        CompiledShaderBlob::Text(_) => panic!("expected SPIR-V shader blob, got text"),
    }
}

#[path = "support/frontends.rs"]
mod frontends;
use frontends::assert_valid_msl;

// ============================================================================
// 1. glsl_pp_macro_expansion_and_bomb_rejection
// ============================================================================

#[test]
fn glsl_pp_macro_expansion_and_bomb_rejection() {
    let limits = ShaderCompileLimits::DEFAULT;
    let started = Instant::now();

    // Three.js-style preprocessor conditionals, function-like macros, token pasting (##), #undef
    let src = r#"#version 300 es
        #define USE_MAP
        #define NUM_DIR_LIGHTS 2
        #define SATURATE(a) clamp(a, 0.0, 1.0)
        #define MAKE_NAME(a, b) a ## _ ## b
        #extension GL_OES_standard_derivatives : enable
        #if defined(USE_MAP) && (NUM_DIR_LIGHTS > 0)
        float MAKE_NAME(brdf, scale)(float x) {
            return SATURATE(x * float(NUM_DIR_LIGHTS));
        }
        #elif defined(UNUSED_BRANCH)
        #error should_not_trigger
        #else
        float broken(float x) { return 0.0; }
        #endif
        #undef USE_MAP
        #ifndef USE_MAP
        const int AFTER_UNDEF = 1;
        #endif
    "#;
    let pp = preprocess_glsl(src, true, &limits, started).expect("valid Three.js GLSL preprocess");
    assert_eq!(pp.version, WebGlShaderVersion::Es300);
    assert!(pp.source.contains("float brdf_scale(float x)"), "token paste failed:\n{}", pp.source);
    assert!(pp.source.contains("clamp(x * float(2), 0.0, 1.0)"), "fn macro failed:\n{}", pp.source);
    assert!(pp.source.contains("const int AFTER_UNDEF = 1;"), "#undef/#ifndef failed:\n{}", pp.source);
    assert!(!pp.source.contains("broken"), "inactive #else leaked:\n{}", pp.source);

    // Unknown #extension : require must be rejected
    let bad_ext = "#extension GL_EXT_nonexistent_magic : require\nvoid main() {}";
    let err = preprocess_glsl(bad_ext, false, &limits, started).unwrap_err();
    assert!(matches!(err, GpuError::ShaderCompile(_)), "expected ShaderCompile, got {err:?}");

    // Exponential macro bomb exceeding 2 MiB post-PP limit must be rejected cleanly
    let mut bomb = String::from("#define M0 aaaaaaaaaaaaaaaa\n");
    for i in 1..=20 {
        bomb.push_str(&format!("#define M{i} M{} M{} M{} M{}\n", i - 1, i - 1, i - 1, i - 1));
    }
    bomb.push_str("void main() { M20; }\n");
    let bomb_err = preprocess_glsl(&bomb, false, &limits, Instant::now()).unwrap_err();
    assert!(
        matches!(bomb_err, GpuError::ShaderCompile(ref msg) if msg.contains("limit") || msg.contains("expansion")),
        "expected macro bomb rejection, got {bomb_err:?}"
    );

    // Self-recursive macro must not infinite-loop (C99 blue-paint rule terminates cleanly)
    let self_rec = "#define SELF SELF + 1\nint x = SELF;\n";
    let pp_rec = preprocess_glsl(self_rec, false, &limits, Instant::now())
        .expect("self-recursive macro must terminate safely");
    assert!(pp_rec.source.contains("SELF + 1"));
}

// ============================================================================
// 2. glsl_es100_threejs_mesh_standard_fragment
// ============================================================================

#[test]
fn glsl_es100_threejs_mesh_standard_fragment() {
    let req = frontends::mesh_standard();

    let compiled = compile_webgl_program(&req, ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)
        .expect("Three.js MeshStandardMaterial ES 1.00 must compile to MSL");
    assert_eq!(compiled.reflection.version, WebGlShaderVersion::Es100);

    // Verify nested struct array uniform reflection (`directionalLights[0].direction`, `[1].color`)
    assert!(compiled.reflection.uniforms.iter().any(|u| u.name == "directionalLights[0].direction"));
    assert!(compiled.reflection.uniforms.iter().any(|u| u.name == "directionalLights[1].color"));
    assert!(compiled.reflection.uniforms.iter().any(|u| u.name == "map" && u.sampler_slot == Some(0)));
    assert!(compiled.reflection.uniforms.iter().any(|u| u.name == "envMap" && u.var_type == GpuShaderVarType::SamplerCube));
    assert_eq!(compiled.reflection.attributes.len(), 3);

    let msl = expect_text(compiled.blob);
    assert_valid_msl("glsl_es100_threejs_mesh_standard", &msl);

    // Emit & validate SPIR-V (both vertex & fragment stages), HLSL, and GLSL ES 3.00
    let spv_blob = expect_spirv(emit_module(&compiled.ir, ShaderTargetDialect::SpirV).expect("SPIR-V emit"));
    let stages = unpack_spirv_stages(&spv_blob).expect("SPIR-V pair unpack & validate");
    assert!(stages.vertex.is_some() && stages.fragment.is_some());
    validate_spirv_module(stages.vertex.as_ref().unwrap()).expect("valid vertex SPIR-V");
    validate_spirv_module(stages.fragment.as_ref().unwrap()).expect("valid fragment SPIR-V");

    let hlsl = expect_text(emit_module(&compiled.ir, ShaderTargetDialect::Hlsl).expect("HLSL emit"));
    assert!(hlsl.contains("SV_POSITION") && hlsl.contains("PSIZE"));

    let glsl = expect_text(emit_module(&compiled.ir, ShaderTargetDialect::GlslEs300).expect("GLSL ES 3.00 emit"));
    assert!(glsl.contains("#version 300 es") && glsl.contains("gl_FrontFacing") && glsl.contains("gl_PointSize"));
}

// ============================================================================
// 3. glsl_es300_ubo_mrt_instancing_texelfetch
// ============================================================================

#[test]
fn glsl_es300_ubo_mrt_instancing_texelfetch() {
    let req = frontends::ubo_mrt();

    let compiled = compile_webgl_program(&req, ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)
        .expect("GLSL ES 3.00 UBO + MRT + instancing + texelFetch must compile");
    assert_eq!(compiled.reflection.version, WebGlShaderVersion::Es300);

    // Check UBO reflection: std140 mat4(0..64) + vec4(64..80) + float(80..84) => 96 bytes
    assert_eq!(compiled.reflection.uniform_blocks.len(), 1);
    let ubo = &compiled.reflection.uniform_blocks[0];
    assert_eq!(ubo.name, "CameraBlock");
    assert_eq!(ubo.byte_size, 96);
    assert!(ubo.referenced_by_vertex && ubo.referenced_by_fragment);
    let eye = compiled.reflection.uniforms.iter().find(|u| u.name == "CameraBlock.uEyePos").unwrap();
    assert_eq!(eye.byte_offset, 64);
    let time = compiled.reflection.uniforms.iter().find(|u| u.name == "CameraBlock.uTime").unwrap();
    assert_eq!(time.byte_offset, 80);

    // Verify MSL compiles cleanly on Apple Metal compiler and has `[[flat]]` + 4 color targets
    let msl = expect_text(compiled.blob);
    assert!(msl.contains("[[flat]]"), "missing [[flat]] qualifier in MSL:\n{msl}");
    assert!(msl.contains("[[color(3)]]"), "missing MRT color(3) in MSL:\n{msl}");
    assert_valid_msl("glsl_es300_ubo_mrt_instancing_texelfetch", &msl);

    // Verify SPIR-V, HLSL, and GLSL ES 3.00
    let spv = expect_spirv(emit_module(&compiled.ir, ShaderTargetDialect::SpirV).expect("ES300 SPIR-V"));
    let stages = unpack_spirv_stages(&spv).expect("valid ES300 SPIR-V pair");
    assert!(stages.vertex.is_some() && stages.fragment.is_some());

    let hlsl = expect_text(emit_module(&compiled.ir, ShaderTargetDialect::Hlsl).expect("ES300 HLSL"));
    assert!(hlsl.contains("nointerpolation") && hlsl.contains("SV_TARGET3"));

    let glsl = expect_text(emit_module(&compiled.ir, ShaderTargetDialect::GlslEs300).expect("ES300 GLSL"));
    assert!(glsl.contains("flat out") && glsl.contains("flat in"));
    let (vertex, fragment) = glsl.split_once("// === FRAGMENT ===").unwrap();
    assert!(vertex.contains("layout(location = 0) in ") && vertex.contains("flat out "));
    assert!(fragment.contains("flat in ") && fragment.contains("layout(location = 3) out "));
    assert!(!vertex.contains("layout(location = 3) out ") && !fragment.contains("layout(location = 0) in "));
}

// ============================================================================
// 4. wgsl_threejs_tsl_pbr_and_compute
// ============================================================================

#[test]
fn wgsl_threejs_tsl_pbr_and_compute() {
    // Part A: Three.js WebGPURenderer TSL-style PBR render WGSL (both vertex + fragment)
    let pbr_wgsl = frontends::PBR_WGSL;

    let render = compile_wgsl_module(
        pbr_wgsl,
        None,
        &[],
        ShaderTargetDialect::Msl,
        &ShaderCompileLimits::DEFAULT,
    )
    .expect("WGSL TSL PBR render module must compile");

    // Verify auto bind-group layout reflection
    assert_eq!(render.reflection.entry_points.len(), 2);
    let vs_ep = render.reflection.entry_points.iter().find(|e| e.name == "vs_main").unwrap();
    let fs_ep = render.reflection.entry_points.iter().find(|e| e.name == "fs_main").unwrap();
    assert_eq!(vs_ep.stage, GpuShaderStage::VERTEX);
    assert_eq!(fs_ep.stage, GpuShaderStage::FRAGMENT);
    assert_eq!(vs_ep.vertex_locations, vec![0, 1, 2]);
    assert_eq!(fs_ep.color_outputs, vec![0]);
    assert_eq!(fs_ep.bind_groups.len(), 2);
    assert_eq!(fs_ep.bind_groups[0].0, 0);
    assert_eq!(fs_ep.bind_groups[1].0, 1);
    assert_eq!(fs_ep.bind_groups[1].1.len(), 3);

    let pbr_msl = expect_text(render.blob);
    assert_valid_msl("wgsl_tsl_pbr_render", &pbr_msl);

    let pbr_spv = expect_spirv(emit_module(&render.ir, ShaderTargetDialect::SpirV).expect("WGSL render SPIR-V"));
    let stages = unpack_spirv_stages(&pbr_spv).expect("valid WGSL render SPIR-V pair");
    assert!(stages.vertex.is_some() && stages.fragment.is_some());

    let pbr_hlsl = expect_text(emit_module(&render.ir, ShaderTargetDialect::Hlsl).expect("WGSL render HLSL"));
    assert!(pbr_hlsl.contains("SV_POSITION"));

    // Part B: Three.js WebGPU particle compute WGSL with override, storage, arrayLength, atomics, workgroupBarrier
    let compute_wgsl = frontends::PARTICLE_COMPUTE;

    let comp = compile_wgsl_module(
        compute_wgsl,
        Some("cs_step"),
        &[("WG_SIZE".into(), 128.0), ("DT".into(), 0.032)],
        ShaderTargetDialect::Msl,
        &ShaderCompileLimits::DEFAULT,
    )
    .expect("WGSL compute shader with override + storage + atomics must compile");

    // Verify override specialization applied to workgroup_size
    assert_eq!(comp.reflection.entry_points[0].workgroup_size, [128, 1, 1]);
    assert_eq!(comp.reflection.overrides.len(), 2);
    assert!(
        comp.ir.globals.iter().any(|g| g.name.as_string(|s| s.is_some_and(|n| n.starts_with("wgpu_buf_words_")))),
        "missing wgpu_buf_words_* bounds uniform in compute IR"
    );
    let comp_msl = expect_text(comp.blob);
    assert!(comp_msl.contains("max(_mp.kp["), "missing storage bounds words clamp in compute MSL:\n{comp_msl}");
    assert!(comp_msl.contains("atomic_fetch_add_explicit"), "missing Metal atomic add:\n{comp_msl}");
    assert!(comp_msl.contains("threadgroup_barrier"), "missing workgroupBarrier:\n{comp_msl}");
    assert_valid_msl("wgsl_threejs_particle_compute", &comp_msl);

    let comp_spv = expect_spirv(emit_module(&comp.ir, ShaderTargetDialect::SpirV).expect("WGSL compute SPIR-V"));
    validate_spirv_module(&comp_spv).expect("valid WGSL compute SPIR-V");

    let comp_hlsl = expect_text(emit_module(&comp.ir, ShaderTargetDialect::Hlsl).expect("WGSL compute HLSL"));
    assert!(comp_hlsl.contains("[numthreads(128, 1, 1)]"), "override workgroup_size missing in HLSL:\n{comp_hlsl}");
}

// ============================================================================
// 5. safety_loop_fuel_and_bounds_clamp
// ============================================================================

#[test]
fn integer_vector_division_and_compound_remainder_guard_each_lane() {
    use makepad_shader::shader_ir::{BinOp, ExprKind, IrScalar, IrTy};
    let src = "@compute @workgroup_size(1) fn main(@builtin(global_invocation_id) id: vec3u) {
        var u = vec3u(30) / id;
        u %= id;
        var i = vec3i(30) / vec3i(id);
        i %= vec3i(id);
    }";
    let compiled = compile_wgsl_module(src, Some("main"), &[], ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT).unwrap();
    let mut guards = [0; 2];
    for f in &compiled.ir.functions {
        for expr in &f.exprs {
            let ExprKind::Select(condition, _, _) = expr.kind else { continue };
            let check = &f.exprs[condition as usize];
            match (compiled.ir.get(expr.ty), &check.kind) {
                (IrTy::Vec(3, IrScalar::U32), ExprKind::Binary(BinOp::Eq, ..)) => guards[0] += 1,
                (IrTy::Vec(3, IrScalar::I32), ExprKind::Binary(BinOp::LogicOr, ..)) => guards[1] += 1,
                _ => continue,
            }
            assert!(matches!(compiled.ir.get(check.ty), IrTy::Vec(3, IrScalar::Bool)));
        }
    }
    assert_eq!(guards, [2, 2]);
}

#[test]
fn safety_loop_fuel_and_bounds_clamp() {
    let limits = ShaderCompileLimits::DEFAULT;

    // 5a. GLSL infinite loop, dynamic array indexing, texelFetch, and integer div/mod
    let req = frontends::loop_fuel();
    let compiled = compile_webgl_program(&req, ShaderTargetDialect::Msl, &limits)
        .expect("safety-hardened GLSL must compile");
    let msl = expect_text(compiled.blob);
    let fuel_lit = format!("{WEB_SHADER_MAX_LOOP_ITERS}u");
    assert!(msl.contains("_mp_iter"), "missing _mp_iter loop fuel counter:\n{msl}");
    assert!(msl.contains(&fuel_lit), "missing WEB_SHADER_MAX_LOOP_ITERS ({fuel_lit}) check:\n{msl}");
    assert!(msl.contains("min("), "missing fixed-array / texelFetch bounds clamp:\n{msl}");
    assert!(msl.contains("-2147483647 - 1") || msl.contains("-2147483648"), "missing INT_MIN / -1 safe div guard:\n{msl}");
    assert_valid_msl("safety_glsl_hardened", &msl);

    // 5b. WGSL infinite loop + storage buffer bounds clamp + integer div guard
    let wgsl_loop = frontends::WGSL_LOOP;
    let wcomp = compile_wgsl_module(wgsl_loop, Some("main"), &[], ShaderTargetDialect::Msl, &limits)
        .expect("safety-hardened WGSL must compile");
    assert!(
        wcomp.ir.globals.iter().any(|g| g.name.as_string(|s| s.is_some_and(|n| n.starts_with("wgpu_buf_words_")))),
        "missing wgpu_buf_words_* bounds uniform in WGSL IR"
    );
    let wmsl = expect_text(wcomp.blob);
    assert!(wmsl.contains("_mp_iter") && wmsl.contains(&fuel_lit), "missing WGSL loop fuel:\n{wmsl}");
    assert!(wmsl.contains("max(_mp.kp["), "missing WGSL storage bounds clamp:\n{wmsl}");
    assert!(wmsl.contains("-2147483647 - 1") || wmsl.contains("-2147483648"), "missing WGSL safe int div guard:\n{wmsl}");
    assert_valid_msl("safety_wgsl_hardened", &wmsl);

    // 5c. Direct & mutual recursion MUST be rejected in both GLSL and WGSL
    let glsl_rec_fs = r#"
        precision highp float;
        float b(float x);
        float a(float x) { return b(x - 1.0); }
        float b(float x) { return x > 0.0 ? a(x) : 1.0; }
        void main() { gl_FragColor = vec4(a(3.0)); }
    "#;
    let glsl_rec_req = WebGlProgramCompileReq {
        vertex_source: "attribute vec3 p; void main() { gl_Position = vec4(p, 1.0); }".into(),
        fragment_source: glsl_rec_fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: false,
    };
    let rec_err = compile_webgl_program(&glsl_rec_req, ShaderTargetDialect::Msl, &limits).unwrap_err();
    assert!(
        matches!(rec_err, GpuError::ShaderCompile(ref m) if m.contains("recursion")),
        "expected GLSL mutual recursion error, got {rec_err:?}"
    );

    let wgsl_rec = r#"
        fn f(x: f32) -> f32 { return g(x); }
        fn g(x: f32) -> f32 { return f(x); }
        @compute @workgroup_size(1)
        fn main() { let _v = f(1.0); }
    "#;
    let wrec_err = compile_wgsl_module(wgsl_rec, Some("main"), &[], ShaderTargetDialect::Msl, &limits).unwrap_err();
    assert!(
        matches!(wrec_err, GpuError::ShaderCompile(ref m) if m.contains("recursion")),
        "expected WGSL mutual recursion error, got {wrec_err:?}"
    );

    // 5d. Oversized local array (> 16 KiB) and workgroup memory (> 32 KiB) MUST be rejected
    let big_local_fs = r#"
        precision highp float;
        void main() {
            vec4 huge[1025];
            gl_FragColor = huge[0];
        }
    "#;
    let big_local_req = WebGlProgramCompileReq {
        vertex_source: "attribute vec3 p; void main() { gl_Position = vec4(p, 1.0); }".into(),
        fragment_source: big_local_fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: false,
    };
    assert!(matches!(
        compile_webgl_program(&big_local_req, ShaderTargetDialect::Msl, &limits),
        Err(GpuError::ShaderCompile(_))
    ));

    let big_wg = r#"
        var<workgroup> huge: array<vec4<f32>, 2049>;
        @compute @workgroup_size(1)
        fn main() { huge[0] = vec4<f32>(1.0); }
    "#;
    assert!(matches!(
        compile_wgsl_module(big_wg, Some("main"), &[], ShaderTargetDialect::Msl, &limits),
        Err(GpuError::ShaderCompile(_))
    ));
}

// ============================================================================
// 6. webgl_clip_z_and_y_flip_injection
// ============================================================================

#[test]
fn webgl_clip_z_and_y_flip_injection() {
    let req = frontends::clip_z();
    let gl = compile_webgl_program(&req, ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)
        .expect("WebGL coord-remap shader must compile");

    // Reflection exposes byte offsets of synthetic `_wgl_rt` and `_wgl_frag_y` in MpWebGlUniforms
    assert!(gl.reflection.rt_uniform_offset.is_some());
    assert!(gl.reflection.frag_y_uniform_offset.is_some());

    let gl_msl = expect_text(gl.blob);
    assert!(gl_msl.contains("_wgl_rt"), "WebGL MSL missing _wgl_rt uniform:\n{gl_msl}");
    assert!(gl_msl.contains("_wgl_frag_y"), "WebGL MSL missing _wgl_frag_y uniform:\n{gl_msl}");
    assert!(gl_msl.contains("0.5f") || gl_msl.contains("0.5"), "WebGL MSL missing z = z*0.5 + w*0.5 remap:\n{gl_msl}");
    assert!(gl_msl.contains("dfdy("), "WebGL MSL missing dFdy derivative:\n{gl_msl}");
    assert_valid_msl("webgl_clip_z_and_y_flip", &gl_msl);

    // Contrast: WGSL preserves native [0, 1] clip Z and MUST NOT inject `_wgl_rt` or `_wgl_frag_y`
    let wgsl = frontends::WGSL_CLIP_Z;
    let w = compile_wgsl_module(wgsl, None, &[], ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)
        .expect("WGSL clip-Z contrast shader must compile");
    let w_msl = expect_text(w.blob);
    assert!(!w_msl.contains("_wgl_rt"), "WGSL must NOT inject _wgl_rt:\n{w_msl}");
    assert!(!w_msl.contains("_wgl_frag_y"), "WGSL must NOT inject _wgl_frag_y:\n{w_msl}");
    assert_valid_msl("wgsl_native_clip_z", &w_msl);
}

// ============================================================================
// 7. Extra stress tests: GLSL shadow/bias/inout/matrix + WGSL render-storage/rw-texture/CAS
// ============================================================================

#[test]
fn glsl_es300_shadow_bias_inout_matrix_ops() {
    let req = frontends::shadow_bias();
    let compiled = compile_webgl_program(&req, ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)
        .expect("GLSL ES 3.00 shadow + bias + inout + mat3 inverse/transpose must compile");
    let msl = expect_text(compiled.blob);
    assert!(msl.contains("bias("), "missing SampleKind::Bias in MSL:\n{msl}");
    assert!(msl.contains("discard_fragment"), "missing discard in MSL:\n{msl}");
    assert_valid_msl("glsl_es300_shadow_bias_inout_matrix", &msl);

    let spv = expect_spirv(emit_module(&compiled.ir, ShaderTargetDialect::SpirV).expect("SPIR-V"));
    let stages = unpack_spirv_stages(&spv).expect("valid SPIR-V pair");
    assert!(stages.vertex.is_some() && stages.fragment.is_some());
}

#[test]
fn wgsl_storage_in_render_and_storage_texture_rw_cas() {
    // Render shader reading a read-only storage buffer (tests render bounds_ubo!)
    let render_storage_wgsl = frontends::RENDER_STORAGE_WGSL;
    let r = compile_wgsl_module(render_storage_wgsl, None, &[], ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)
        .expect("WGSL render shader with read-only storage buffer + textureSampleBias must compile");
    let r_msl = expect_text(r.blob);
    assert!(r_msl.contains("MpWgpuBounds"), "missing render bounds UBO:\n{r_msl}");
    assert!(r_msl.contains("bias("), "missing textureSampleBias:\n{r_msl}");
    assert_valid_msl("wgsl_render_storage_and_bias", &r_msl);
    let r_spv = expect_spirv(emit_module(&r.ir, ShaderTargetDialect::SpirV).expect("WGSL render storage SPIR-V"));
    let r_stages = unpack_spirv_stages(&r_spv).expect("valid WGSL render storage SPIR-V pair");
    assert!(r_stages.vertex.is_some() && r_stages.fragment.is_some());

    // Compute shader with read_write storage texture, atomicCompareExchangeWeak, loop continuing + break if
    let rw_compute_wgsl = frontends::RW_COMPUTE_WGSL;
    let c = compile_wgsl_module(rw_compute_wgsl, Some("cs_rw"), &[], ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)
        .expect("WGSL compute with read_write storage texture + CAS + continuing must compile");
    let c_msl = expect_text(c.blob);
    assert!(c_msl.contains("access::read_write"), "missing access::read_write:\n{c_msl}");
    assert!(c_msl.contains("atomic_compare_exchange_weak_explicit"), "missing CAS:\n{c_msl}");
    assert_valid_msl("wgsl_compute_rw_texture_cas", &c_msl);
    let c_spv = expect_spirv(emit_module(&c.ir, ShaderTargetDialect::SpirV).expect("WGSL compute rw SPIR-V"));
    validate_spirv_module(&c_spv).expect("valid WGSL compute rw SPIR-V");

    // Writes are there to read: for the invocation itself, and for its workgroup past a barrier.
    let barrier_wgsl = rw_compute_wgsl.replace("prev * 0.5 + vec4<f32>(0.25));", "prev); textureBarrier(); textureStore(img, gid.yx, textureLoad(img, gid.xy));");
    let b = compile_wgsl_module(&barrier_wgsl, Some("cs_rw"), &[], ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT).expect("a texture barrier");
    let b_msl = expect_text(b.blob);
    assert_eq!((b_msl.matches(".write(").count(), b_msl.matches(".fence();").count(), b_msl.matches("mem_flags::mem_texture").count()), (2, 2, 1), "{b_msl}");
    assert_valid_msl("wgsl_compute_texture_barrier", &b_msl);
    let b_spv = expect_spirv(emit_module(&b.ir, ShaderTargetDialect::SpirV).expect("SPIR-V of a texture barrier"));
    validate_spirv_module(&b_spv).expect("valid SPIR-V of a texture barrier");
    let mut at = 5;
    let insts: Vec<&[u32]> = std::iter::from_fn(|| {
        let start = at;
        at += (*b_spv.get(start)? >> 16) as usize;
        Some(&b_spv[start..at])
    }).collect();
    assert!(insts.iter().any(|i| i[0] & 0xffff == 71 && i[2..] == [23]), "OpDecorate Coherent");
    let semantics = insts.iter().find(|i| i[0] & 0xffff == 224).expect("OpControlBarrier")[3];
    let constant = insts.iter().position(|i| i[0] & 0xffff == 43 && i[2] == semantics && i[3] == 0x948);
    assert!(constant.is_some(), "acquire and release of uniform, workgroup and image memory");
}

#[test]
fn glsl_es300_threejs_std140_uniform_packing_and_ubos() {
    let req = frontends::std140();
    let compiled = compile_webgl_program(&req, ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)
        .expect("Three.js std140 loose uniforms + UBO packing must compile");
    let find_u = |name: &str| {
        compiled
            .reflection
            .uniforms
            .iter()
            .find(|u| u.name == name)
            .unwrap_or_else(|| panic!("missing uniform {name}"))
    };
    assert_eq!(find_u("isOrthographic").byte_offset, find_u("cameraPosition").byte_offset + 12);
    assert_eq!(find_u("opacity").byte_offset, find_u("diffuse").byte_offset + 12);
    assert_eq!(find_u("morphWeights[0]").array_stride, 16);
    assert_eq!(find_u("uvRot").matrix_stride, 16);
    assert_eq!(find_u("SceneBlock.fogDensity").byte_offset, 12);
    assert_eq!(find_u("SceneBlock.useFog").byte_offset, 16);
    assert_eq!(find_u("SceneBlock.padFlag").byte_offset, 20);
    assert_eq!(find_u("SceneBlock.fogBasis").byte_offset, 32);

    let msl = expect_text(compiled.blob);
    assert!(msl.contains("array<uint4,"), "expected uvec4 std140 uniform backing in MSL:\n{msl}");
    assert_valid_msl("glsl_es300_threejs_std140_uniform_packing", &msl);

    let spv = expect_spirv(emit_module(&compiled.ir, ShaderTargetDialect::SpirV).expect("SPIR-V"));
    let stages = unpack_spirv_stages(&spv).expect("valid SPIR-V stages");
    assert!(stages.vertex.is_some() && stages.fragment.is_some());
    let _hlsl = expect_text(emit_module(&compiled.ir, ShaderTargetDialect::Hlsl).expect("HLSL"));
    let _glsl = expect_text(emit_module(&compiled.ir, ShaderTargetDialect::GlslEs300).expect("GLSL"));
}

/// Three.js light loops (unrolled by its own `#pragma unroll_loop_start`): function-scope light
/// and shadow structs declared bare, then assigned whole from loose uniform struct arrays that
/// the vertex stage declares too (with its own copy of the struct).
#[test]
fn glsl_es300_threejs_light_shadow_struct_assignments() {
    let req = frontends::light_structs();
    let compiled = compile_webgl_program(&req, ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)
        .expect("Three.js light and shadow struct assignments must compile");
    let msl = expect_text(compiled.blob);
    assert_valid_msl("glsl_es300_threejs_light_shadow_struct_assignments", &msl);
}

/// `gl_PointSize` rasterizes clamped to `ALIASED_POINT_SIZE_RANGE`: a sub-pixel point (three.js
/// size-attenuated stars far off) still draws one pixel, as Metal would drop it.
#[test]
fn glsl_point_size_clamps_to_the_advertised_range() {
    let req = frontends::point_size();
    let compiled = compile_webgl_program(&req, ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)
        .expect("points shader compiles");
    let msl = expect_text(compiled.blob);
    let line = msl.lines().find(|l| l.contains(".point_size =")).unwrap_or_else(|| panic!("no point size write:\n{msl}"));
    assert!(line.contains("clamp(") && line.contains("511"), "point size not clamped: {line}");
    assert_valid_msl("glsl_point_size_clamp", &msl);
}

/// Map tiles minify each stage on its own, so a vertex const and a fragment sampler may share
/// a name: the vertex stage reads its const, never the fragment texture.
#[test]
fn glsl_stage_globals_of_one_name_reach_metal() {
    let req = WebGlProgramCompileReq {
        vertex_source: "precision highp float; attribute vec2 a; uniform vec4 B; const float H = 256.0; varying vec2 t;
            vec2 ja(vec2 q) { q *= ceil(H / q); return q; }
            vec2 l4(vec2 v) { return (v * vec2(B.y)) * H; }
            void main() { t = l4(ja(a)); gl_Position = vec4(a, 0.0, 1.0); }".into(),
        fragment_source: "precision mediump float; uniform sampler2D H; uniform highp vec4 B; varying vec2 t;
            void main() { gl_FragColor = texture2D(H, t) * B; }".into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: false,
    };
    let compiled = compile_webgl_program(&req, ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)
        .expect("a vertex const and a fragment sampler of one name link");
    let msl = expect_text(compiled.blob);
    let ceil = msl.lines().find(|l| l.contains("ceil(")).unwrap_or_else(|| panic!("no vertex helper:\n{msl}"));
    assert!(!ceil.contains("tex_H"), "the vertex helper reads the fragment texture: {ceil}");
    assert!(msl.contains("var_vs_g_H") && msl.contains("tex_H"), "{msl}");
    assert_valid_msl("glsl_stage_globals_of_one_name", &msl);
}

#[test]
fn automatic_layout_tracks_sampler_use_per_entry_point() {
    use makepad_web_gpu_shader::{wgsl_check::check_wgsl_module, wgsl_lex::lex_wgsl, wgsl_parse::parse_wgsl};
    use makepad_web_types::{GpuBindingType, GpuTextureSampleType as Sample};
    let src = r#"
        @group(0) @binding(0) var a: texture_2d<f32>;
        @group(0) @binding(1) var b: texture_2d<f32>;
        @group(0) @binding(2) var ms: texture_multisampled_2d<f32>;
        @group(0) @binding(3) var s: sampler;
        fn filtered(t: texture_2d<f32>) -> vec4f { return textureSampleLevel(t, s, vec2f(0), 0); }
        @compute @workgroup_size(1) fn read() {
            _ = textureLoad(a, vec2u(0), 0) + filtered(b) + textureLoad(ms, vec2u(0), 3);
        }
        @fragment fn shade() -> @location(0) vec4f { return filtered(a); }
    "#;
    let limits = ShaderCompileLimits::DEFAULT;
    let ast = parse_wgsl(&lex_wgsl(src).unwrap(), &limits).unwrap();
    let module = check_wgsl_module(ast, &[], &limits).unwrap();
    let types = |i: usize| module.reflection.entry_points[i].bind_groups[0].1.iter().filter_map(|e| {
        let GpuBindingType::Texture { sample_type, multisampled, .. } = e.ty else { return None };
        Some((e.binding, sample_type, multisampled))
    }).collect::<Vec<_>>();
    assert_eq!(types(0), [(0, Sample::UnfilterableFloat, false), (1, Sample::Float, false), (2, Sample::UnfilterableFloat, true)]);
    assert_eq!(types(1), [(0, Sample::Float, false)]);
}
