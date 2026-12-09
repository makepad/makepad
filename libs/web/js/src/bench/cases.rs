//! 14 deterministic, checksum-verified JavaScript microbenchmarks & macro-kernels.

use super::BenchCase;

pub const BENCH_CASES: &[BenchCase] = &[
    // 1. Monomorphic own property read/write
    BenchCase {
        name: "prop_ic_mono",
        category: "property",
        setup: r#"
function bench_run() {
    const o = { x: 1, y: 2, z: 3 };
    let sum = 0;
    for (let i = 0; i < 500000; i++) {
        o.x = (o.x + 1) & 1023;
        o.y = (o.y + o.x) & 4095;
        o.z = (o.z ^ o.y) & 8191;
        sum = (sum + o.x + o.y + o.z) | 0;
    }
    return sum;
}
"#,
        body: "bench_run()",
        ops_per_run: 500_000,
        expected_checksum: -2016791000,
    },
    // 2. 4-way polymorphic VDOM-like node property reads
    BenchCase {
        name: "prop_ic_poly4",
        category: "property",
        setup: r#"
const nodes = [
    { tag: 1, x: 10, y: 20, w: 30 },
    { a: 9, tag: 2, x: 11, y: 21 },
    { b: 8, c: 7, tag: 3, x: 12, y: 22 },
    { tag: 4, extra: 5, x: 13, y: 23, z: 99 },
];
function bench_run() {
    let sum = 0;
    for (let i = 0; i < 400000; i++) {
        const n = nodes[i & 3];
        sum = (sum + n.tag * 3 + n.x + n.y) | 0;
    }
    return sum;
}
"#,
        body: "bench_run()",
        ops_per_run: 400_000,
        expected_checksum: 16200000,
    },
    // 3. 3-level prototype chain method dispatch
    BenchCase {
        name: "prop_ic_proto",
        category: "property",
        setup: r#"
class Base {
    constructor(v) { this.v = v; }
    step(i) { return (this.v + i) & 255; }
}
class Mid extends Base {
    constructor(v) { super(v); this.m = 3; }
}
class Leaf extends Mid {
    constructor(v) { super(v); this.l = 7; }
}
const leaf = new Leaf(42);
function bench_run() {
    let sum = 0;
    for (let i = 0; i < 400000; i++) {
        sum = (sum + leaf.step(i)) | 0;
    }
    return sum;
}
"#,
        body: "bench_run()",
        ops_per_run: 400_000,
        expected_checksum: 50997184,
    },
    // 4. Constructor + object literal allocation
    BenchCase {
        name: "obj_construct",
        category: "alloc",
        setup: r#"
function Point(x, y, z) {
    this.x = x;
    this.y = y;
    this.z = z;
}
function bench_run() {
    let sum = 0;
    for (let i = 0; i < 200000; i++) {
        const p = new Point(i & 63, (i + 1) & 63, (i + 2) & 63);
        const lit = { a: p.x, b: p.y, c: p.z };
        sum = (sum + lit.a + lit.b + lit.c) | 0;
    }
    return sum;
}
"#,
        body: "bench_run()",
        ops_per_run: 200_000,
        expected_checksum: 18900000,
    },
    // 5. Integer loop + Sieve of Eratosthenes + bitwise mix
    BenchCase {
        name: "arith_int_sieve",
        category: "numeric",
        setup: r#"
function bench_run() {
    const N = 100000;
    const flags = new Uint8Array(N + 1);
    let count = 0;
    let mix = 0;
    for (let i = 2; i <= N; i++) {
        if (flags[i] === 0) {
            count++;
            mix = ((mix << 5) - mix + i) | 0;
            if (i <= 316) {
                for (let j = i * i; j <= N; j += i) {
                    flags[j] = 1;
                }
            }
        }
    }
    return (count ^ mix) | 0;
}
"#,
        body: "bench_run()",
        ops_per_run: 100_000,
        expected_checksum: 1329930851,
    },
    // 6. 5-body orbital integration (heavy f64 + Math.sqrt)
    BenchCase {
        name: "arith_f64_nbody",
        category: "numeric",
        setup: r#"
const PI = 3.141592653589793;
const SOLAR_MASS = 4 * PI * PI;
const DAYS_PER_YEAR = 365.24;
function makeBodies() {
    const b = [
        { x: 0, y: 0, z: 0, vx: 0, vy: 0, vz: 0, mass: SOLAR_MASS },
        { x: 4.84143144246472090e+00, y: -1.16032004402742839e+00, z: -1.03622044471123109e-01,
          vx: 1.66007664274403694e-03 * DAYS_PER_YEAR, vy: 7.69901118419740425e-03 * DAYS_PER_YEAR,
          vz: -6.90460016972063023e-05 * DAYS_PER_YEAR, mass: 9.54791938424326609e-04 * SOLAR_MASS },
        { x: 8.34336671824457987e+00, y: 4.12479856412430479e+00, z: -4.03523417114321381e-01,
          vx: -2.76742510726862411e-03 * DAYS_PER_YEAR, vy: 4.99852801234917238e-03 * DAYS_PER_YEAR,
          vz: 2.30417297573763929e-05 * DAYS_PER_YEAR, mass: 2.85885980666130812e-04 * SOLAR_MASS },
        { x: 1.28943695621391310e+01, y: -1.51111514016986312e+01, z: -2.23307578892655734e-01,
          vx: 2.96460137564761618e-03 * DAYS_PER_YEAR, vy: 2.37847173959480950e-03 * DAYS_PER_YEAR,
          vz: -2.96589568540237556e-05 * DAYS_PER_YEAR, mass: 4.36624404335156298e-05 * SOLAR_MASS },
        { x: 1.53796971148509165e+01, y: -2.59193146099879641e+01, z: 1.79258772950371181e-01,
          vx: 2.68067772490389322e-03 * DAYS_PER_YEAR, vy: 1.62824170038242295e-03 * DAYS_PER_YEAR,
          vz: -9.51592254519715870e-05 * DAYS_PER_YEAR, mass: 5.15138902046611451e-05 * SOLAR_MASS },
    ];
    let px = 0, py = 0, pz = 0;
    for (let i = 0; i < b.length; i++) {
        px += b[i].vx * b[i].mass;
        py += b[i].vy * b[i].mass;
        pz += b[i].vz * b[i].mass;
    }
    b[0].vx = -px / SOLAR_MASS;
    b[0].vy = -py / SOLAR_MASS;
    b[0].vz = -pz / SOLAR_MASS;
    return b;
}
function bench_run() {
    const bodies = makeBodies();
    const dt = 0.01;
    const n = bodies.length;
    for (let step = 0; step < 50000; step++) {
        for (let i = 0; i < n; i++) {
            const bi = bodies[i];
            for (let j = i + 1; j < n; j++) {
                const bj = bodies[j];
                const dx = bi.x - bj.x;
                const dy = bi.y - bj.y;
                const dz = bi.z - bj.z;
                const d2 = dx * dx + dy * dy + dz * dz;
                const mag = dt / (d2 * Math.sqrt(d2));
                bi.vx -= dx * bj.mass * mag;
                bi.vy -= dy * bj.mass * mag;
                bi.vz -= dz * bj.mass * mag;
                bj.vx += dx * bi.mass * mag;
                bj.vy += dy * bi.mass * mag;
                bj.vz += dz * bi.mass * mag;
            }
        }
        for (let i = 0; i < n; i++) {
            const bi = bodies[i];
            bi.x += dt * bi.vx;
            bi.y += dt * bi.vy;
            bi.z += dt * bi.vz;
        }
    }
    let e = 0.0;
    for (let i = 0; i < n; i++) {
        const bi = bodies[i];
        e += 0.5 * bi.mass * (bi.vx * bi.vx + bi.vy * bi.vy + bi.vz * bi.vz);
        for (let j = i + 1; j < n; j++) {
            const bj = bodies[j];
            const dx = bi.x - bj.x, dy = bi.y - bj.y, dz = bi.z - bj.z;
            e -= (bi.mass * bj.mass) / Math.sqrt(dx * dx + dy * dy + dz * dz);
        }
    }
    return Math.round(e * 1000000);
}
"#,
        body: "bench_run()",
        ops_per_run: 50_000,
        expected_checksum: -169078,
    },
    // 7. Recursive fib(28) (sloppy & strict) + 200k closure factory invocations
    BenchCase {
        name: "call_fib_closures",
        category: "call",
        setup: r#"
function fibSloppy(n) {
    if (n < 2) return n;
    return fibSloppy(n - 1) + fibSloppy(n - 2);
}
function fibStrict(n) {
    "use strict";
    if (n < 2) return n;
    return fibStrict(n - 1) + fibStrict(n - 2);
}
function makeAdder(a) {
    return function (b) { return a + b; };
}
function bench_run() {
    let sum = fibSloppy(28) + fibStrict(28);
    for (let i = 0; i < 200000; i++) {
        const add = makeAdder(i & 31);
        sum = (sum + add(i & 15)) | 0;
    }
    return sum;
}
"#,
        body: "bench_run()",
        ops_per_run: 200_000,
        expected_checksum: 5235622,
    },
    // 8. Dense Array methods: push/pop, indexOf/includes, map/filter/reduce, sort, join
    BenchCase {
        name: "array_dense_ops",
        category: "array",
        setup: r#"
function bench_run() {
    const a = [];
    for (let i = 0; i < 100000; i++) a.push(i & 1023);
    let sum = 0;
    for (let i = 0; i < 50000; i++) sum = (sum + a.pop()) | 0;
    for (let i = 0; i < 20000; i++) {
        const k = i & 255;
        sum = (sum + a.indexOf(k, i & 1023) + (a.includes(k, i & 511) ? 1 : 0)) | 0;
    }
    const mapped = a.map(x => (x * 3 + 1) & 1023);
    const filtered = mapped.filter(x => (x & 1) === 0);
    sum = (sum + filtered.reduce((acc, x) => (acc + x) | 0, 0)) | 0;
    const toSort = [];
    let s = 123456789;
    for (let i = 0; i < 10000; i++) {
        s = (s * 1664525 + 1013904223) | 0;
        toSort.push(s & 65535);
    }
    toSort.sort((x, y) => x - y);
    sum = (sum + toSort[0] + toSort[5000] + toSort[9999]) | 0;
    const toJoin = [];
    for (let i = 0; i < 20000; i++) toJoin.push(i & 99);
    const joined = toJoin.join(",");
    sum = (sum + joined.length) | 0;
    return sum;
}
"#,
        body: "bench_run()",
        ops_per_run: 200_000,
        expected_checksum: 56241096,
    },
    // 9. TypedArray DSP: Float64Array(4096) & Int32Array(4096) x 50 passes
    BenchCase {
        name: "typed_array_dsp",
        category: "typed_array",
        setup: r#"
function bench_run() {
    const N = 4096;
    const fa = new Float64Array(N);
    const fb = new Float64Array(N);
    const ia = new Int32Array(N);
    for (let i = 0; i < N; i++) {
        fa[i] = (i % 97) * 0.01;
        fb[i] = ((i * 7) % 89) * 0.01;
        ia[i] = (i * 13) & 1023;
    }
    let dot = 0.0;
    let isum = 0;
    for (let pass = 0; pass < 50; pass++) {
        let acc = 0.0;
        for (let i = 0; i < N; i++) {
            const v = fa[i] * fb[i];
            acc += v;
            fa[i] = fa[i] * 0.999 + 0.001;
            const iv = (ia[i] + pass) & 2047;
            ia[i] = iv;
            isum = (isum + iv) | 0;
        }
        dot += acc;
    }
    return (Math.round(dot * 100) ^ isum) | 0;
}
"#,
        body: "bench_run()",
        ops_per_run: 409_600,
        expected_checksum: 189858254,
    },
    // 10. String concat rope build + ASCII & UTF-8 search/slice/charCodeAt/split
    BenchCase {
        name: "string_concat_search",
        category: "string",
        setup: r#"
const hayAscii = "alpha_beta_gamma_delta_epsilon_zeta_eta_theta_iota_kappa_".repeat(16);
const hayUtf8 = "héllo_wörld_日本語_alpha_βeta_gamma_🚀_delta_".repeat(8);
function bench_run() {
    let s = "";
    for (let i = 0; i < 20000; i++) {
        s += (i & 3) === 0 ? "ab" : "cd";
    }
    let sum = s.length;
    for (let i = 0; i < 10000; i++) {
        const off = i & 63;
        sum = (sum + hayAscii.indexOf("theta", off)) | 0;
        sum = (sum + (hayAscii.includes("kappa", off) ? 1 : 0)) | 0;
        sum = (sum + (hayAscii.startsWith("alpha") ? 1 : 0)) | 0;
        sum = (sum + hayAscii.slice(off, off + 12).charCodeAt(3)) | 0;
        if ((i & 15) === 0) {
            sum = (sum + hayUtf8.indexOf("日本語", off & 15)) | 0;
            sum = (sum + hayUtf8.split("_").length) | 0;
        }
    }
    return sum;
}
"#,
        body: "bench_run()",
        ops_per_run: 30_000,
        expected_checksum: 1747755,
    },
    // 11. JSON.parse + JSON.stringify x 200 on a 200-object nested DOM/API tree
    BenchCase {
        name: "json_roundtrip",
        category: "json",
        setup: r#"
function buildTree() {
    const items = [];
    for (let i = 0; i < 200; i++) {
        items.push({
            id: i,
            tag: (i & 1) === 0 ? "div" : "span",
            active: (i % 3) === 0,
            score: i * 1.25,
            attrs: { className: "node-" + (i & 15), role: "item" },
            children: [i & 7, (i + 1) & 7, (i + 2) & 7],
        });
    }
    return { root: "document", version: 2, count: items.length, items };
}
const sampleJson = JSON.stringify(buildTree());
function bench_run() {
    let sum = 0;
    for (let i = 0; i < 200; i++) {
        const obj = JSON.parse(sampleJson);
        const out = JSON.stringify(obj);
        sum = (sum + out.length + obj.items[i].id) | 0;
    }
    return sum;
}
"#,
        body: "bench_run()",
        ops_per_run: 40_000,
        expected_checksum: 4651900,
    },
    // 12. RegExp global scan + replace over a 32KB JS source buffer x 20
    BenchCase {
        name: "regexp_scan",
        category: "regexp",
        setup: r#"
const chunk = "function compute_value(node_id, offset_x, offset_y) { const total_1 = node_id + offset_x * 2; if (total_1 > offset_y) return total_1 - 7; return offset_y + 42; }\n";
const buf = chunk.repeat(200);
function bench_run() {
    const reScan = /\b[a-z_][a-z0-9_]*\b/gi;
    const reRep = /\boffset_[xy]\b/g;
    let sum = 0;
    for (let i = 0; i < 20; i++) {
        reScan.lastIndex = 0;
        let m;
        let matches = 0;
        while ((m = reScan.exec(buf)) !== null) {
            matches++;
            sum = (sum + m[0].length) | 0;
        }
        const replaced = buf.replace(reRep, "pos");
        sum = (sum + matches + replaced.length) | 0;
    }
    return sum;
}
"#,
        body: "bench_run()",
        ops_per_run: 20,
        expected_checksum: 1072000,
    },
    // 13. GC churn with 20k retained object graph + 200k short-lived objects in batches
    BenchCase {
        name: "gc_churn_survivors",
        category: "gc",
        setup: r#"
const survivors = [];
for (let i = 0; i < 20000; i++) {
    survivors.push({ id: i, left: i > 0 ? survivors[i - 1] : null, tag: i & 15, val: i * 3 });
}
function bench_run() {
    let sum = 0;
    for (let batch = 0; batch < 20; batch++) {
        let local = 0;
        for (let i = 0; i < 10000; i++) {
            const tmp = { a: i, b: batch, c: i + batch, d: i & 31 };
            local = (local + tmp.c + tmp.d) | 0;
        }
        const s = survivors[batch * 997];
        sum = (sum + local + s.id + s.val) | 0;
    }
    return sum;
}
"#,
        body: "bench_run()",
        ops_per_run: 200_000,
        expected_checksum: 1005655160,
    },
    // 14. Cold realm boot: 50 fresh JsRuntime::new() + eval("1 + 1")
    BenchCase {
        name: "realm_boot",
        category: "boot",
        setup: "",
        body: "1 + 1",
        ops_per_run: 50,
        expected_checksum: 100,
    },
];
