//! Deterministic 3D-engine workloads for the native release jsbench runner.

use super::BenchCase;

const MATRICES: &str = r#"
function multiply(a, b, out) {
    for (let c = 0; c < 16; c += 4) {
        const x = b[c], y = b[c+1], z = b[c+2], w = b[c+3];
        for (let r = 0; r < 4; ++r)
            out[c+r] = a[r]*x + a[4+r]*y + a[8+r]*z + a[12+r]*w;
    }
}
function apply(m, v) {
    const x = v[0], y = v[1], z = v[2];
    const w = 1 / (m[3]*x + m[7]*y + m[11]*z + m[15]);
    for (let r = 0; r < 3; ++r)
        v[r] = (m[r]*x + m[4+r]*y + m[8+r]*z + m[12+r])*w;
}
function matrices(n) {
    const a = new Float32Array([1,0,0,0, 0,2,0,0, 0,0,1,0, 1,2,3,1]);
    const b = new Float32Array([0,1,0,0, -1,0,0,0, 0,0,1,0, 0,0,0,1]);
    const out = new Float32Array(16), v = new Float32Array(3);
    let sum = 0;
    for (let i = 0; i < n; ++i) {
        b[12] = (i & 7) * 0.25;
        multiply(a, b, out);
        v[0] = 1; v[1] = 2; v[2] = 3;
        apply(out, v);
        sum += 4 * (v[0] + v[1] + v[2]);
    }
    return sum;
}
"#;

const SCENE: &str = r#"
const nodes = [];
for (let i = 0; i < 2000; ++i) {
    const p = i ? nodes[(i - 1) >> 1] : null;
    const o = {visible: (i & 7) !== 0, matrixWorld: [0], matrixWorldNeedsUpdate: true,
               children: [], parent: p, layers: (i & 3) + 1};
    if (i & 1) o.mesh = true;
    if (i & 2) o.light = true;
    nodes.push(o);
    if (p) p.children.push(o);
}
function visit(o, force) {
    if (o.matrixWorldNeedsUpdate || force) {
        o.matrixWorld[0] = (o.parent ? o.parent.matrixWorld[0] : 0) + o.layers;
        o.matrixWorldNeedsUpdate = false;
        force = true;
    }
    let sum = o.visible ? o.matrixWorld[0] : 0;
    const children = o.children;
    for (let i = 0; i < children.length; ++i) sum += visit(children[i], force);
    return sum;
}
"#;

const SKIN: &str = include_str!("skinning.js");

const MATH: &str = r#"
function animate(n) {
    let sum = 0;
    for (let i = 0; i < n; ++i) {
        const x = (i & 255) * 0.015625;
        const wave = Math.sin(x) + Math.cos(x);
        const length = Math.sqrt(Math.abs(wave) + x);
        sum += Math.floor(100 * Math.fround(Math.min(2, Math.max(0.5, length))));
    }
    return sum;
}
"#;

pub(super) const FRAMES: &str = "three_vec3_frames";
const VEC3: &str = r#"
function Vec3(x, y, z) { this.x = x; this.y = y; this.z = z; }
function frame(f) {
    let sum = 0;
    for (let i = 0; i < 2048; ++i) {
        const p = new Vec3(i & 15, f & 7, (i + f) & 3);
        sum += p.x + p.y + p.z;
    }
    return sum;
}
"#;

pub(super) const CASES: &[BenchCase] = &[
    BenchCase { name: "three_matrices", category: "three", setup: MATRICES,
        body: "matrices(10000)", ops_per_run: 10_000, expected_checksum: 395_000 },
    BenchCase { name: "three_scene", category: "three", setup: SCENE,
        body: "visit(nodes[0], true)", ops_per_run: 2_000, expected_checksum: 40_863 },
    BenchCase { name: "three_skin", category: "three", setup: SKIN,
        body: "skin(16384)", ops_per_run: 16_384, expected_checksum: 7_995_392 },
    // The animation worker's shared buffer is live but the vertex attributes are ordinary views.
    BenchCase { name: "three_skin_worker", category: "three",
        setup: concat!(include_str!("skinning.js"), "const workerBuffer = new SharedArrayBuffer(4);"),
        body: "skin(16384)", ops_per_run: 16_384, expected_checksum: 7_995_392 },
    BenchCase { name: "three_math", category: "three", setup: MATH,
        body: "animate(65536)", ops_per_run: 65_536, expected_checksum: 10_792_704 },
    BenchCase { name: FRAMES, category: "three", setup: VEC3,
        body: "frame", ops_per_run: 120 * 2048, expected_checksum: 3_072_000 },
];
