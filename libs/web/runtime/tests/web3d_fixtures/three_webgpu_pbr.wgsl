struct Camera { viewProjection: mat4x4<f32>, position: vec4<f32> };
struct Object { model: mat4x4<f32>, color: vec4<f32>, params: vec4<f32> };
@group(0) @binding(0) var<uniform> camera: Camera;
@group(1) @binding(0) var<uniform> object: Object;
struct VertexOut { @builtin(position) position: vec4<f32>, @location(0) normal: vec3<f32>, @location(1) world: vec3<f32> };
@vertex fn vs_main(@location(0) position: vec3<f32>, @location(1) normal: vec3<f32>) -> VertexOut {
  var out: VertexOut;
  let world = object.model * vec4<f32>(position, 1.0);
  out.position = camera.viewProjection * world;
  out.normal = normalize((object.model * vec4<f32>(normal, 0.0)).xyz);
  out.world = world.xyz;
  return out;
}
const PI: f32 = 3.141592653589793;
fn D_GGX(alpha: f32, dotNH: f32) -> f32 { let a2 = alpha * alpha; let d = dotNH * dotNH * (a2 - 1.0) + 1.0; return a2 / (PI * d * d); }
fn F_Schlick(f0: vec3<f32>, dotVH: f32) -> vec3<f32> { let f = exp2((-5.55473 * dotVH - 6.98316) * dotVH); return f0 * (1.0 - f) + vec3<f32>(f); }
fn V_GGX(alpha: f32, dotNL: f32, dotNV: f32) -> f32 {
  let a2 = alpha * alpha;
  let gv = dotNL * sqrt(a2 + (1.0 - a2) * dotNV * dotNV);
  let gl = dotNV * sqrt(a2 + (1.0 - a2) * dotNL * dotNL);
  return 0.5 / max(gv + gl, 1e-6);
}
@fragment fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
  let n = normalize(in.normal); let v = normalize(camera.position.xyz - in.world);
  let l = normalize(vec3<f32>(0.4, 0.8, 0.6)); let h = normalize(l + v);
  let roughness = clamp(object.params.x, 0.0525, 1.0); let metalness = object.params.y; let alpha = roughness * roughness;
  let dotNL = saturate(dot(n, l)); let dotNV = saturate(dot(n, v)); let dotNH = saturate(dot(n, h)); let dotVH = saturate(dot(v, h));
  let diffuseColor = object.color.rgb * (1.0 - metalness); let f0 = mix(vec3<f32>(0.04), object.color.rgb, metalness);
  let specular = F_Schlick(f0, dotVH) * V_GGX(alpha, dotNL, dotNV) * D_GGX(alpha, dotNH);
  let color = (diffuseColor / PI + specular) * dotNL * 3.0 + diffuseColor * 0.1;
  return vec4<f32>(color / (color + vec3<f32>(1.0)), 1.0);
}
