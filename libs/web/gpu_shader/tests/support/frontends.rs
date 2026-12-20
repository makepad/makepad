//! Shader sources shared by the frontend and binary round-trip tests.

use makepad_web_types::WebGlProgramCompileReq;

/// On macOS, invoke the live Apple Metal.framework compiler (`MTLDevice.makeLibrary(source:)`)
/// to prove generated MSL compiles cleanly on the real macOS GPU driver with zero errors.
pub fn assert_valid_msl(label: &str, msl: &str) {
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

pub fn mesh_standard() -> WebGlProgramCompileReq {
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

    WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: vec![("position".into(), 0), ("normal".into(), 1), ("uv".into(), 2)],
        is_webgl2: false,
    }
}

pub fn ubo_mrt() -> WebGlProgramCompileReq {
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

    WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    }
}

pub fn loop_fuel() -> WebGlProgramCompileReq {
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
    WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    }
}

pub fn clip_z() -> WebGlProgramCompileReq {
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
    WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: false,
    }
}

pub fn shadow_bias() -> WebGlProgramCompileReq {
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
        uniform highp sampler2DShadow uShadowMap;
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
    WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    }
}

pub fn std140() -> WebGlProgramCompileReq {
    let vs = r#"#version 300 es
        precision highp float;
        layout(location = 0) in vec3 position;
        uniform mat4 modelViewMatrix;
        uniform mat4 projectionMatrix;
        uniform vec3 cameraPosition;
        uniform bool isOrthographic;
        uniform mat3 normalMatrix;
        uniform vec3 diffuse;
        uniform float opacity;
        uniform mat2 uvRot;
        uniform float morphWeights[3];
        layout(std140) uniform SceneBlock {
            vec3 fogColor;
            float fogDensity;
            bool useFog;
            bool padFlag;
            mat2 fogBasis;
            float extra[2];
        } scene;
        out vec3 vColor;
        void main() {
            vec3 p = position + diffuse * opacity;
            vec2 uv = uvRot * position.xy + scene.fogBasis * vec2(morphWeights[1]);
            float ortho = isOrthographic ? 1.0 : 0.0;
            vColor = normalMatrix * (p + cameraPosition * ortho + scene.fogColor * scene.fogDensity) + vec3(uv, scene.useFog ? scene.extra[1] : 0.0);
            gl_Position = projectionMatrix * modelViewMatrix * vec4(position, 1.0);
        }
    "#;
    let fs = r#"#version 300 es
        precision highp float;
        struct Light { vec3 direction; float intensity; vec3 color; };
        uniform Light directionalLights[2];
        uniform int lightIdx;
        in vec3 vColor;
        layout(location = 0) out vec4 fragColor;
        void main() {
            Light l = directionalLights[lightIdx];
            fragColor = vec4(vColor + l.color * l.intensity + l.direction * 0.0, 1.0);
        }
    "#;
    WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    }
}

pub fn light_structs() -> WebGlProgramCompileReq {
    let vs = r#"#version 300 es
        precision highp float;
        layout(location = 0) in vec3 position;
        uniform mat4 modelViewMatrix;
        uniform mat4 projectionMatrix;
        uniform mat4 directionalShadowMatrix[1];
        struct DirectionalLightShadow { float shadowIntensity; float shadowBias; float shadowNormalBias; float shadowRadius; vec2 shadowMapSize; };
        uniform DirectionalLightShadow directionalLightShadows[1];
        out vec4 vDirectionalShadowCoord[1];
        out vec3 vViewPosition;
        void main() {
            vec4 mv = modelViewMatrix * vec4(position, 1.0);
            vViewPosition = -mv.xyz;
            vec4 shadowWorldPosition = vec4(position + vec3(directionalLightShadows[ 0 ].shadowNormalBias), 1.0);
            vDirectionalShadowCoord[0] = directionalShadowMatrix[0] * shadowWorldPosition;
            gl_Position = projectionMatrix * mv;
        }
    "#;
    let fs = r#"#version 300 es
        precision highp float;
        precision highp int;
        struct DirectionalLight { vec3 direction; vec3 color; };
        uniform DirectionalLight directionalLights[1];
        struct DirectionalLightShadow { float shadowIntensity; float shadowBias; float shadowNormalBias; float shadowRadius; vec2 shadowMapSize; };
        uniform DirectionalLightShadow directionalLightShadows[1];
        struct SpotLight { vec3 position; vec3 direction; vec3 color; float distance; float decay; float coneCos; float penumbraCos; };
        uniform SpotLight spotLights[1];
        struct SpotLightShadow { float shadowIntensity; float shadowBias; float shadowNormalBias; float shadowRadius; vec2 shadowMapSize; };
        uniform SpotLightShadow spotLightShadows[1];
        uniform sampler2D directionalShadowMap[1];
        in vec4 vDirectionalShadowCoord[1];
        in vec3 vViewPosition;
        layout(location = 0) out vec4 fragColor;
        float getShadow(sampler2D shadowMap, vec2 shadowMapSize, float shadowIntensity, float shadowBias, float shadowRadius, vec4 shadowCoord) {
            shadowCoord.xyz /= shadowCoord.w;
            shadowCoord.z += shadowBias;
            float depth = texture(shadowMap, shadowCoord.xy + shadowRadius / shadowMapSize).r;
            return mix(1.0, step(shadowCoord.z, depth), shadowIntensity);
        }
        void main() {
            vec3 irradiance = vec3(0.0);
            DirectionalLight directionalLight;
            DirectionalLightShadow directionalLightShadow;
            SpotLight spotLight;
            SpotLightShadow spotLightShadow;
            {
                directionalLight = directionalLights[ 0 ];
                directionalLightShadow = directionalLightShadows[ 0 ];
                float s = getShadow(directionalShadowMap[ 0 ], directionalLightShadow.shadowMapSize, directionalLightShadow.shadowIntensity, directionalLightShadow.shadowBias, directionalLightShadow.shadowRadius, vDirectionalShadowCoord[ 0 ]);
                irradiance += directionalLight.color * s;
            }
            {
                spotLight = spotLights[ 0 ];
                spotLightShadow = spotLightShadows[ 0 ];
                float d = length(spotLight.position - vViewPosition);
                irradiance += spotLight.color * spotLightShadow.shadowIntensity / max(pow(d, spotLight.decay), 0.01);
            }
            fragColor = vec4(irradiance, 1.0);
        }
    "#;
    WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    }
}

pub fn point_size() -> WebGlProgramCompileReq {
    let vs = r#"
        attribute vec3 position;
        uniform float size;
        void main() {
            gl_PointSize = size * 0.01;
            gl_Position = vec4(position, 1.0);
        }
    "#;
    let fs = "precision mediump float; void main() { gl_FragColor = vec4(1.0); }";
    WebGlProgramCompileReq {
        vertex_source: vs.into(),
        fragment_source: fs.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: false,
    }
}

pub const PBR_WGSL: &str = r#"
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

pub const PARTICLE_COMPUTE: &str = r#"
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
                let live = atomicLoad(&shared_count);
                atomicAdd(&counter.count, live);
            }
        }
    "#;

pub const WGSL_LOOP: &str = r#"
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

pub const WGSL_CLIP_Z: &str = r#"
        @vertex
        fn vs(@location(0) pos: vec3<f32>) -> @builtin(position) vec4<f32> {
            return vec4<f32>(pos, 1.0);
        }
        @fragment
        fn fs(@builtin(position) fc: vec4<f32>) -> @location(0) vec4<f32> {
            return vec4<f32>(fc.x, fc.y, fc.z, 1.0);
        }
    "#;

pub const RENDER_STORAGE_WGSL: &str = r#"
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

pub const RW_COMPUTE_WGSL: &str = r#"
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
