//! Linked WGSL programs shared by the link and binary round-trip tests.

/// One module, two fragment entries: each reads its own binding and only `fb` needs the
/// override `k`, which has no initializer.
pub const MULTI_ENTRY: &str = r#"
struct U { a: vec4<f32>, b: f32 };
@group(0) @binding(0) var<uniform> u: U;
@group(0) @binding(1) var<storage, read> s: array<vec4<f32>>;
override k: f32;
@vertex fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    return vec4<f32>(f32(vi), 0.0, 0.0, 1.0);
}
@fragment fn fa() -> @location(0) vec4<f32> { return u.a; }
fn helper_b() -> vec4<f32> { return s[0] * k; }
@fragment fn fb() -> @location(0) vec4<f32> { return helper_b(); }
"#;

pub const PADDED: &str = "struct P { @size(8) a: f32, b: f32, @align(16) c: f32 };
        @group(0) @binding(0) var<uniform> p: P;
        @vertex fn vs() -> @builtin(position) vec4<f32> { return vec4<f32>(p.a, p.b, p.c, 1.0); }
        @fragment fn fs() -> @location(0) vec4<f32> { return vec4<f32>(P(1.0, 2.0, 3.0).b); }";

pub const RESERVED: &str = "struct MpWgpuBounds { x: f32 };
        var<private> mp_wgpu_bounds: MpWgpuBounds;
        @group(0) @binding(0) var<storage, read> s: array<f32>;
        @vertex fn vs() -> @builtin(position) vec4<f32> { mp_wgpu_bounds.x = s[0]; return vec4<f32>(mp_wgpu_bounds.x); }";

pub const SAMPLED: &str = "@group(0) @binding(0) var t: texture_2d<f32>;
        @group(0) @binding(1) var smp: sampler;
        @group(0) @binding(2) var<storage, read_write> out: array<vec4<f32>>;
        @compute @workgroup_size(1) fn main() { out[0] = textureSampleLevel(t, smp, vec2<f32>(0.5), 0.0); }";

pub const HALVES: &str = "enable f16;
        @group(0) @binding(0) var<storage, read> h: array<f16>;
        @group(0) @binding(1) var<storage, read_write> out: array<f32>;
        @compute @workgroup_size(1) fn main() {
            out[0] = f32(h[1]) + f32(h[2]);
            out[1] = f32(arrayLength(&h));
        }";

pub const WORKGROUP: &str = "struct S { a: f32, b: vec4f, m: mat3x3f, f: bool, n: atomic<u32> };
        var<workgroup> mats: array<mat4x4f, 4>;
        var<workgroup> s: array<S, 2>;
        var<workgroup> flags: array<bool, 3>;
        var<workgroup> m: mat2x2f;
        @group(0) @binding(0) var<storage, read_write> out: array<f32>;
        @compute @workgroup_size(1) fn main() {
            mats[0] = mats[3];
            mats[1][2].y = 1.0;
            s[1].m[2] = s[0].b.xyz;
            s[0].a = s[1].a;
            flags[2] = !flags[0];
            m = mat2x2f(1.0, 2.0, 3.0, 4.0);
            atomicAdd(&s[1].n, 1u);
            let u = workgroupUniformLoad(&m);
            out[0] = mats[1][2].y + s[0].m[2].x + select(0.0, 1.0, flags[2]) + u[1].x + f32(atomicLoad(&s[1].n));
        }";

pub const DENSE: &str = "
        struct Out { @location(0) a: vec4<f32>, @location(1) b: vec4<f32>, @location(3) c: vec4<f32> }
        @vertex fn vs() -> @builtin(position) vec4<f32> { return vec4<f32>(0.0, 0.0, 0.0, 1.0); }
        @fragment fn fs() -> Out { return Out(vec4<f32>(0.0), vec4<f32>(1.0), vec4<f32>(3.0)); }";

pub const COMPOSITE: &str = "struct S { m: mat3x3<f32>, a: array<u32, 3> }
        @group(0) @binding(0) var<storage, read> src: array<u32, 3>;
        @group(0) @binding(1) var<storage, read_write> dst: S;
        @compute @workgroup_size(1) fn main() {
            let a = src;
            dst.m = mat3x3<f32>(vec3<f32>(1.0), vec3<f32>(2.0), vec3<f32>(f32(a[0])));
            dst.a = a;
        }";

pub const CONVERT: &str = "@group(0) @binding(0) var<storage, read_write> dst: vec2f;
        @compute @workgroup_size(1) fn main() {
            var m = mat2x2f(dst, dst);
            m += mat2x2f(m);
            dst = mat2x2f(m)[1];
        }";

pub const ZEROED: &str = "var<workgroup> w: array<mat2x2f, 8>;
        @group(0) @binding(0) var<storage, read_write> out: array<f32>;
        @compute @workgroup_size(4) fn main() { out[0] = w[7][1].y; }";
