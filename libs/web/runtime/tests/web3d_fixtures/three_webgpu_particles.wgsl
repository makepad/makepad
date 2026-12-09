struct Particle { position: vec4<f32>, velocity: vec4<f32> };
struct Sim { deltaTime: f32, gravity: f32, count: u32, pad: u32 };
@group(0) @binding(0) var<storage, read_write> particles: array<Particle>;
@group(0) @binding(1) var<uniform> sim: Sim;
@compute @workgroup_size(64) fn main(@builtin(global_invocation_id) id: vec3<u32>) {
  let i = id.x;
  if (i >= sim.count) { return; }
  var p = particles[i];
  p.velocity.y = p.velocity.y - sim.gravity * sim.deltaTime;
  p.position = p.position + p.velocity * sim.deltaTime;
  if (p.position.y < -1.0) { p.position.y = 1.0; p.velocity.y = 0.0; }
  particles[i] = p;
}
