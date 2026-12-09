struct Camera { viewProjection: mat4x4<f32>, position: vec4<f32> };
struct Particle { position: vec4<f32>, velocity: vec4<f32> };
@group(0) @binding(0) var<uniform> camera: Camera;
@group(0) @binding(1) var<storage, read> particles: array<Particle>;
struct Out { @builtin(position) position: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex fn vs(@builtin(vertex_index) v: u32, @builtin(instance_index) i: u32) -> Out {
  var corners = array<vec2<f32>, 6>(vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(1.0, 1.0), vec2(-1.0, -1.0), vec2(1.0, 1.0), vec2(-1.0, 1.0));
  let c = corners[v];
  var out: Out;
  out.position = camera.viewProjection * vec4<f32>(particles[i].position.xyz, 1.0) + vec4<f32>(c * 0.02, 0.0, 0.0);
  out.uv = c;
  return out;
}
@fragment fn fs(in: Out) -> @location(0) vec4<f32> { let a = saturate(1.0 - length(in.uv)); return vec4<f32>(vec3<f32>(1.0, 0.6, 0.2) * a, a); }
