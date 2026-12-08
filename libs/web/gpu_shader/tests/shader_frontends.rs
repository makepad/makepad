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

/// On macOS, invoke the live Apple Metal.framework compiler (`MTLDevice.makeLibrary(source:)`)
/// to prove generated MSL compiles cleanly on the real macOS GPU driver with zero errors.
fn assert_valid_msl(label: &str, msl: &str) {
    assert!(msl.contains("#include <metal_stdlib>"), "{label}: missing metal_stdlib header");
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        let path = std::env::temp_dir().join(format!("mp_web_gpu_{label}_{}.metal", std::process::id()));
        std::fs::write(&path, msl).expect("write temp metal source");
        let swift_src = r#"
import Foundation
import Metal
guard let dev = MTLCreateSystemDefaultDevice() else { exit(0) }
let src = try String(contentsOfFile: CommandLine.arguments[1], encoding: .utf8)
do {
    let _ = try dev.makeLibrary(source: src, options: nil)
} catch {
    fputs("\(error)\n", stderr)
    exit(1)
}
"#;
        let out = Command::new("swift")
            .args(["-e", swift_src, path.to_str().unwrap()])
            .output()
            .expect("invoke swift Metal compiler");
        let _ = std::fs::remove_file(&path);
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            panic!(
                "Apple Metal.framework rejected generated MSL for '{label}':\n{stderr}\n--- GENERATED MSL ---\n{msl}"
            );
        }
    }
}

// ============================================================================
// 1. glsl_pp_macro_expansion_and_bomb_rejection
// ============================================================================

#[test]
fn glsl_pp_macro_expansion_and_bomb_rejection() {
    let limits = ShaderCompileLimits::DEFAULT;
    let started = Instant::now();

    // Three.js-style preprocessor conditionals, function-like macros, token pasting (##), #undef
    let src = r#"
        #version 300 es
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
    let vs = r#"
        precision highp float;
        #define USE_MAP
        #define USE_SHADOWMAP

        attribute vec3 position;
        attribute vec3 normal;
        attribute vec2 uv;

        uniform mat4 modelMatrix;
        uniform mat4 modelViewMatrix;
        uniform mat4 projectionMatrix;
        uniform mat3 normalMatrix;
        uniform mat4 directionalShadowMatrix[2];
        uniform float uPointSize;

        varying vec3 vViewPosition;
        varying vec3 vNormal;
        varying vec2 vUv;
        varying vec4 vShadowCoord[2];

        void main() {
            vec4 mvPosition = modelViewMatrix * vec4(position, 1.0);
            vViewPosition = -mvPosition.xyz;
            vNormal = normalize(normalMatrix * normal);
            vUv = uv;
            vec4 worldPos = modelMatrix * vec4(position, 1.0);
            for (int i = 0; i < 2; i++) {
                vShadowCoord[i] = directionalShadowMatrix[i] * worldPos;
            }
            gl_PointSize = uPointSize;
            gl_Position = projectionMatrix * mvPosition;
        }
    "#;

    let fs = r#"
        #extension GL_OES_standard_derivatives : enable
        precision highp float;

        #define PI 3.14159265359
        #define NUM_DIR_LIGHTS 2
        #define saturate(a) clamp(a, 0.0, 1.0)

        struct DirectionalLight {
            vec3 direction;
            vec3 color;
        };

        uniform vec3 diffuse;
        uniform float roughness;
        uniform float metalness;
        uniform float opacity;
        uniform DirectionalLight directionalLights[NUM_DIR_LIGHTS];
        uniform sampler2D map;
        uniform sampler2D normalMap;
        uniform sampler2D shadowMap;
        uniform samplerCube envMap;

        varying vec3 vViewPosition;
        varying vec3 vNormal;
        varying vec2 vUv;
        varying vec4 vShadowCoord[2];

        float D_GGX(float alpha, float dotNH) {
            float a2 = alpha * alpha;
            float denom = dotNH * dotNH * (a2 - 1.0) + 1.0;
            return a2 / max(PI * denom * denom, 0.0001);
        }

        vec3 F_Schlick(vec3 f0, float dotVH) {
            float fresnel = pow(saturate(1.0 - dotVH), 5.0);
            return f0 + (vec3(1.0) - f0) * fresnel;
        }

        vec3 perturbNormal2Arb(vec3 eye_pos, vec3 surf_norm, vec3 mapN, float faceDirection) {
            vec3 q0 = dFdx(eye_pos);
            vec3 q1 = dFdy(eye_pos);
            vec2 st0 = dFdx(vUv);
            vec2 st1 = dFdy(vUv);
            vec3 N = surf_norm;
            vec3 q1perp = cross(q1, N);
            vec3 q0perp = cross(N, q0);
            vec3 T = q1perp * st0.x + q0perp * st1.x;
            vec3 B = q1perp * st0.y + q0perp * st1.y;
            float det = max(dot(T, T), dot(B, B));
            float scale = (det == 0.0) ? 0.0 : faceDirection * inversesqrt(det);
            return normalize(T * (mapN.x * scale) + B * (mapN.y * scale) + N * mapN.z);
        }

        void main() {
            vec4 texelColor = texture2D(map, vUv);
            vec3 baseColor = diffuse * texelColor.rgb;
            vec3 mapN = texture2D(normalMap, vUv).xyz * 2.0 - 1.0;
            float faceDir = gl_FrontFacing ? 1.0 : -1.0;
            vec3 normal = normalize(vNormal) * faceDir;
            normal = perturbNormal2Arb(-vViewPosition, normal, mapN, faceDir);

            vec3 V = normalize(vViewPosition);
            vec3 f0 = mix(vec3(0.04), baseColor, metalness);
            float alpha = max(roughness * roughness, 0.04);

            vec3 totalLight = vec3(0.0);
            for (int i = 0; i < NUM_DIR_LIGHTS; i++) {
                vec3 L = normalize(directionalLights[i].direction);
                vec3 H = normalize(L + V);
                float dotNL = saturate(dot(normal, L));
                float dotNH = saturate(dot(normal, H));
                float dotVH = saturate(dot(V, H));
                float D = D_GGX(alpha, dotNH);
                vec3 F = F_Schlick(f0, dotVH);
                vec3 spec = D * F * 0.25;
                vec3 diff = baseColor * (1.0 - metalness) / PI;
                vec2 shUv = vShadowCoord[i].xy / max(vShadowCoord[i].w, 0.0001);
                float sh = texture2D(shadowMap, shUv).r;
                totalLight += (diff + spec) * directionalLights[i].color * dotNL * sh;
            }

            vec3 R = reflect(-V, normal);
            vec3 envColor = textureCube(envMap, R).rgb;
            float edge = fwidth(vUv.x) + gl_PointCoord.x * 0.001 + gl_FragCoord.y * 0.0001;
            vec3 finalColor = totalLight + envColor * 0.2 + vec3(edge * 0.0);
            gl_FragColor = vec4(finalColor, opacity * texelColor.a);
        }
    "#;

    let req = WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: vec![("position".into(), 0), ("normal".into(), 1), ("uv".into(), 2)],
        is_webgl2: false,
    };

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
    let vs = r#"#version 300 es
        precision highp float;
        precision highp int;

        layout(location = 0) in vec3 aPosition;
        layout(location = 1) in vec3 aNormal;

        layout(std140) uniform CameraBlock {
            mat4 uViewProj;
            vec4 uEyePos;
            float uTime;
        } cam;

        uniform sampler2D uInstanceData;

        out vec3 vWorldNormal;
        flat out int vInstanceId;
        flat out int vVertexId;

        void main() {
            ivec2 sz = textureSize(uInstanceData, 0);
            int row = gl_InstanceID % max(sz.y, 1);
            vec4 offset = texelFetch(uInstanceData, ivec2(0, row), 0);
            vec3 worldPos = aPosition + offset.xyz;
            vWorldNormal = aNormal;
            vInstanceId = gl_InstanceID;
            vVertexId = gl_VertexID;
            gl_Position = cam.uViewProj * vec4(worldPos, 1.0);
        }
    "#;

    let fs = r#"#version 300 es
        precision highp float;
        precision highp int;

        layout(std140) uniform CameraBlock {
            mat4 uViewProj;
            vec4 uEyePos;
            float uTime;
        } cam;

        uniform sampler2D uAlbedo;

        in vec3 vWorldNormal;
        flat in int vInstanceId;
        flat in int vVertexId;

        layout(location = 0) out vec4 gAlbedo;
        layout(location = 1) out vec4 gNormal;
        layout(location = 2) out vec4 gMaterial;
        layout(location = 3) out vec4 gObjectId;

        void main() {
            vec4 tex = texelFetch(uAlbedo, ivec2(vVertexId & 15, vInstanceId & 15), 0);
            float mode = 0.0;
            switch (vInstanceId & 3) {
                case 0:
                    mode = 0.25;
                    break;
                case 1:
                    mode = 0.5;
                    break;
                default:
                    mode = 1.0;
                    break;
            }
            gAlbedo = tex;
            gNormal = vec4(normalize(vWorldNormal) * 0.5 + 0.5, 1.0);
            gMaterial = vec4(mode, cam.uTime, cam.uEyePos.x, 1.0);
            gObjectId = vec4(float(vInstanceId), float(vVertexId), 0.0, 1.0);
        }
    "#;

    let req = WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    };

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
}

// ============================================================================
// 4. wgsl_threejs_tsl_pbr_and_compute
// ============================================================================

#[test]
fn wgsl_threejs_tsl_pbr_and_compute() {
    // Part A: Three.js WebGPURenderer TSL-style PBR render WGSL (both vertex + fragment)
    let pbr_wgsl = r#"
        struct FrameUniforms {
            viewProj: mat4x4<f32>,
            cameraPos: vec4<f32>,
            lightDir: vec4<f32>,
        };

        struct MaterialUniforms {
            baseColor: vec4<f32>,
            roughnessMetalness: vec4<f32>,
        };

        @group(0) @binding(0) var<uniform> frame: FrameUniforms;
        @group(1) @binding(0) var<uniform> material: MaterialUniforms;
        @group(1) @binding(1) var albedoTex: texture_2d<f32>;
        @group(1) @binding(2) var linearSampler: sampler;

        struct VertexIn {
            @location(0) position: vec3<f32>,
            @location(1) normal: vec3<f32>,
            @location(2) uv: vec2<f32>,
        };

        struct VertexOut {
            @builtin(position) clipPos: vec4<f32>,
            @location(0) worldPos: vec3<f32>,
            @location(1) worldNormal: vec3<f32>,
            @location(2) uv: vec2<f32>,
            @location(3) @interpolate(flat) matId: u32,
        };

        @vertex
        fn vs_main(in: VertexIn, @builtin(instance_index) inst: u32) -> VertexOut {
            var out: VertexOut;
            out.worldPos = in.position;
            out.worldNormal = in.normal;
            out.uv = in.uv;
            out.matId = inst;
            out.clipPos = frame.viewProj * vec4<f32>(in.position, 1.0);
            return out;
        }

        @fragment
        fn fs_main(in: VertexOut, @builtin(front_facing) isFront: bool) -> @location(0) vec4<f32> {
            let tex = textureSample(albedoTex, linearSampler, in.uv);
            let nSign = select(-1.0, 1.0, isFront);
            let N = normalize(in.worldNormal) * nSign;
            let V = normalize(frame.cameraPos.xyz - in.worldPos);
            let L = normalize(frame.lightDir.xyz);
            let H = normalize(L + V);
            let ndl = saturate(dot(N, L));
            let ndh = saturate(dot(N, H));
            let rough = max(material.roughnessMetalness.x, 0.04);
            let spec = pow(ndh, 16.0 / (rough * rough + 0.01));
            let color = (material.baseColor.rgb * tex.rgb * ndl) + vec3<f32>(spec * 0.25);
            return vec4<f32>(color, material.baseColor.a * tex.a);
        }
    "#;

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
    let compute_wgsl = r#"
        override WG_SIZE: u32 = 64u;
        override DT: f32 = 0.016;

        struct Particle {
            pos: vec4<f32>,
            vel: vec4<f32>,
        };

        struct CounterBuf {
            count: atomic<u32>,
        };

        @group(0) @binding(0) var<storage, read_write> particles: array<Particle>;
        @group(0) @binding(1) var<storage, read_write> counter: CounterBuf;

        var<workgroup> shared_count: atomic<u32>;

        @compute @workgroup_size(WG_SIZE, 1, 1)
        fn cs_step(
            @builtin(global_invocation_id) gid: vec3<u32>,
            @builtin(local_invocation_index) lid: u32,
        ) {
            if (lid == 0u) {
                atomicStore(&shared_count, 0u);
            }
            workgroupBarrier();

            let n = arrayLength(&particles);
            let idx = gid.x;
            if (idx < n) {
                var p = particles[idx];
                p.pos = p.pos + p.vel * DT;
                particles[idx] = p;
                atomicAdd(&shared_count, 1u);
            }
            workgroupBarrier();

            if (lid == 0u) {
                let active = atomicLoad(&shared_count);
                atomicAdd(&counter.count, active);
            }
        }
    "#;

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
fn safety_loop_fuel_and_bounds_clamp() {
    let limits = ShaderCompileLimits::DEFAULT;

    // 5a. GLSL infinite loop, dynamic array indexing, texelFetch, and integer div/mod
    let vs = r#"#version 300 es
        precision highp float;
        layout(location = 0) in vec3 pos;
        void main() { gl_Position = vec4(pos, 1.0); }
    "#;
    let fs = r#"#version 300 es
        precision highp float;
        precision highp int;
        uniform int uIdx;
        uniform int uDenom;
        uniform sampler2D uTex;
        out vec4 fragColor;
        void main() {
            float arr[4];
            arr[0] = 0.25; arr[1] = 0.5; arr[2] = 0.75; arr[3] = 1.0;
            float acc = 0.0;
            while (true) {
                acc += arr[uIdx];
                if (acc > 10.0) { break; }
            }
            int q = uIdx / uDenom;
            int r = uIdx % uDenom;
            vec4 t = texelFetch(uTex, ivec2(q, r), uIdx);
            fragColor = vec4(acc, t.g, t.b, 1.0);
        }
    "#;
    let req = WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    };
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
    let wgsl_loop = r#"
        @group(0) @binding(0) var<storage, read_write> data: array<i32>;
        @compute @workgroup_size(1)
        fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
            var local_arr: array<f32, 4> = array<f32, 4>(1.0, 2.0, 3.0, 4.0);
            var sum: f32 = 0.0;
            loop {
                sum += local_arr[gid.x];
                if (sum > 100.0) { break; }
            }
            let denom = data[gid.x + 1u];
            data[gid.x] = i32(sum) / denom;
        }
    "#;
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
    let vs = r#"
        precision highp float;
        attribute vec3 position;
        varying vec2 vUv;
        void main() {
            vUv = position.xy;
            gl_Position = vec4(position, 1.0);
        }
    "#;
    let fs = r#"
        #extension GL_OES_standard_derivatives : enable
        precision highp float;
        varying vec2 vUv;
        void main() {
            float dy = dFdy(vUv.y);
            float f = gl_FrontFacing ? 1.0 : 0.0;
            gl_FragColor = vec4(gl_FragCoord.y, dy, f, 1.0);
        }
    "#;
    let req = WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: false,
    };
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
    let wgsl = r#"
        @vertex
        fn vs(@location(0) pos: vec3<f32>) -> @builtin(position) vec4<f32> {
            return vec4<f32>(pos, 1.0);
        }
        @fragment
        fn fs(@builtin(position) fc: vec4<f32>) -> @location(0) vec4<f32> {
            return vec4<f32>(fc.x, fc.y, fc.z, 1.0);
        }
    "#;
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
    let vs = r#"#version 300 es
        precision highp float;
        layout(location = 0) in vec3 pos;
        layout(location = 1) in vec3 nrm;
        uniform mat4 uModel;
        out vec3 vNormal;
        out vec3 vShadow;
        void transformNormal(mat3 m, inout vec3 n) {
            mat3 invT = transpose(inverse(m));
            n = normalize(invT * n);
        }
        void main() {
            vec3 n = nrm;
            transformNormal(mat3(uModel), n);
            vNormal = n;
            vShadow = pos * 0.5 + 0.5;
            gl_Position = uModel * vec4(pos, 1.0);
        }
    "#;
    let fs = r#"#version 300 es
        precision highp float;
        uniform sampler2D uAlbedo;
        uniform sampler2DShadow uShadowMap;
        in vec3 vNormal;
        in vec3 vShadow;
        layout(location = 0) out vec4 fragColor;
        void main() {
            vec4 c = texture(uAlbedo, vShadow.xy, -0.5);
            if (c.a < 0.1) { discard; }
            float vis = texture(uShadowMap, vShadow);
            uint packed = packHalf2x16(vNormal.xy);
            vec2 unp = unpackHalf2x16(packed);
            fragColor = vec4(c.rgb * vis + vec3(unp.x * 0.01), 1.0);
        }
    "#;
    let req = WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    };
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
    let render_storage_wgsl = r#"
        struct InstanceData {
            offset: vec4<f32>,
            color: vec4<f32>,
        };
        @group(0) @binding(0) var<storage, read> instances: array<InstanceData>;
        @group(0) @binding(1) var tex: texture_2d<f32>;
        @group(0) @binding(2) var smp: sampler;

        struct VOut {
            @builtin(position) pos: vec4<f32>,
            @location(0) col: vec4<f32>,
            @location(1) uv: vec2<f32>,
        };

        @vertex
        fn vs(@location(0) p: vec3<f32>, @location(1) uv: vec2<f32>, @builtin(instance_index) inst: u32) -> VOut {
            var o: VOut;
            let d = instances[inst];
            o.pos = vec4<f32>(p + d.offset.xyz, 1.0);
            o.col = d.color;
            o.uv = uv;
            return o;
        }

        @fragment
        fn fs(i: VOut) -> @location(0) vec4<f32> {
            let t = textureSampleBias(tex, smp, i.uv, 0.5);
            return t * i.col;
        }
    "#;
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
    let rw_compute_wgsl = r#"
        @group(0) @binding(0) var img: texture_storage_2d<rgba8unorm, read_write>;
        @group(0) @binding(1) var<storage, read_write> lock_buf: array<atomic<u32>>;

        @compute @workgroup_size(8, 8, 1)
        fn cs_rw(@builtin(global_invocation_id) gid: vec3<u32>) {
            let prev = textureLoad(img, gid.xy);
            var tries: u32 = 0u;
            loop {
                let res = atomicCompareExchangeWeak(&lock_buf[0u], 0u, 1u);
                if (res.exchanged) {
                    break;
                }
                continuing {
                    tries += 1u;
                    break if tries >= 4u;
                }
            }
            textureStore(img, gid.xy, prev * 0.5 + vec4<f32>(0.25));
        }
    "#;
    let c = compile_wgsl_module(rw_compute_wgsl, Some("cs_rw"), &[], ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)
        .expect("WGSL compute with read_write storage texture + CAS + continuing must compile");
    let c_msl = expect_text(c.blob);
    assert!(c_msl.contains("access::read_write"), "missing access::read_write:\n{c_msl}");
    assert!(c_msl.contains("atomic_compare_exchange_weak_explicit"), "missing CAS:\n{c_msl}");
    assert_valid_msl("wgsl_compute_rw_texture_cas", &c_msl);
    let c_spv = expect_spirv(emit_module(&c.ir, ShaderTargetDialect::SpirV).expect("WGSL compute rw SPIR-V"));
    validate_spirv_module(&c_spv).expect("valid WGSL compute rw SPIR-V");
}
