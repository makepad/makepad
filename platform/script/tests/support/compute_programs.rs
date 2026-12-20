//! Kernel bodies for the resource and translation suites.

pub const SCALE: &str = "workgroup_size: 64\n\
         src: shader.buffer(f32)\n\
         dst: shader.buffer_rw(f32)\n\
         n: shader.uniform(u32)\n\
         scale: shader.uniform(f32)\n\
         main: fn() {\n\
             let i = global_id().x\n\
             if i < self.n { self.dst[i] = self.src[i] * self.scale }\n\
         }";

pub const ROW_SUM: &str = "workgroup_size: 128\n\
         x: shader.buffer(f32)\n\
         y: shader.buffer_rw(f32)\n\
         cols: shader.uniform(u32)\n\
         partial: shader.workgroup(f32, 32)\n\
         main: fn() {\n\
             let row = group_id().x\n\
             let t = local_id().x\n\
             var acc = 0.0\n\
             var c = t\n\
             while c < self.cols {\n\
                 acc += self.x[row * self.cols + c]\n\
                 c += self.workgroup_size\n\
             }\n\
             acc = subgroup_add(acc)\n\
             if subgroup_lane() == 0 { self.partial[subgroup_id()] = acc }\n\
             barrier()\n\
             if t == 0 {\n\
                 var s = 0.0\n\
                 for k in 0..self.workgroup_size / subgroup_size() { s += self.partial[k] }\n\
                 self.y[row] = s\n\
             }\n\
         }";

pub const PACKED: &str = "workgroup_size: 32\n\
         q: shader.buffer(u32)\n\
         h: shader.buffer(u32)\n\
         out: shader.buffer_rw(f32)\n\
         main: fn() {\n\
             let i = global_id().x\n\
             let w = self.q[i]\n\
             let lo = extract_bits(w, 0, 4)\n\
             let d = unpack_half2(self.h[i]).x\n\
             self.out[i] = d * float(lo) + float(dot4_u8(w, w))\n\
         }";

pub const SAMPLES: &str = "workgroup_size: 8\n workgroup_size_y: 8\n state: shader.texture_2d(float)\n image: shader.texture_2d(float)\n weights: shader.buffer(f32)\n out: shader.buffer_rw(vec4f)\n next: shader.texture_2d_rw(@rgba16f)\n size: shader.uniform(vec2u)\n main: fn() {\n let p = global_id().xy\n if p.x < self.size.x && p.y < self.size.y {\n let uv = (vec2(f32(p.x), f32(p.y)) + vec2(0.5, 0.5)) / vec2(f32(self.size.x), f32(self.size.y))\n let a = self.state.sample_lod(uv, 0.0)\n let b = self.image.sample_nearest(uv)\n let c = self.state.sample_repeat(uv + vec2(0.5, 0.0))\n let v = a * self.weights[0] + b + c\n self.out[p.y * self.size.x + p.x] = v\n self.next.write(p, v)\n }\n }";

pub const IMPLICIT: &str = "workgroup_size: 8\n t: shader.texture_2d(float)\n out: shader.buffer_rw(vec4f)\n main: fn() { self.out[global_id().x] = self.t.sample(vec2(0.5, 0.5)) }";

pub fn params(n: usize) -> String {
    let params = |n: usize| (0..n).map(|i| format!(" p{i}: shader.uniform(vec4f)\n")).collect::<String>();
    // (a param the kernel does not read is not in its block: it reads them all)
    let sum = |n: usize| (0..n).map(|i| format!("self.p{i} + ")).collect::<String>();
    format!("workgroup_size: 8\n t: shader.texture_2d(float)\n out: shader.buffer_rw(vec4f)\n{}\n main: fn() {{ self.out[global_id().x] = {}self.t.sample_lod(vec2(0.5, 0.5), 0.0) }}", params(n), sum(n))
}

pub const ATOMIC_BARRIER: &str = "workgroup_size: 32\n count: shader.buffer_rw(u32)\n temp: shader.workgroup(u32, 32)\n main: fn() { let i = local_index()\n self.temp[i] = atomic_add(self.count[0], u32(1))\n barrier()\n var sum = u32(0)\n for j in 0..32 { sum += self.temp[j] }\n self.count[global_id().x] = sum + group_count().x + group_id().x + local_id().x }";

pub const ATOMIC_MIN_MAX: &str = "u: shader.buffer_rw(u32)\n s: shader.buffer_rw(i32)\n main: fn() { let i = global_id().x\n let a = atomic_min(self.u[0], i)\n let b = atomic_max(self.u[1], a)\n let c = atomic_min(self.s[0], i32(b) - 7)\n self.s[1] = atomic_max(self.s[2], c) }";

pub const STORAGE_TEXTURES: &str = "precise_math: true\n a: shader.texture_2d_rw(@r16f)\n b: shader.texture_2d_rw(@r8unorm)\n c: shader.texture_2d_rw(@r32f)\n d: shader.texture_2d_rw(@r32uint)\n e: shader.texture_2d_rw(@rgba8unorm)\n f: shader.texture_2d_rw(@rgba16f)\n main: fn() { let p = global_id().xy\n self.a.write(p, f32(0.5))\n self.b.write(p, f32(0.25))\n self.c.write(p, f32(1.0) / sqrt(f32(2.0)))\n self.d.write(p, u32(9))\n self.e.write(p, vec4f(1.0))\n self.f.write(p, vec4f(0.5)) }";

pub const WORKGROUP_BARRIER: &str = "workgroup_size: 64\n\
        x: shader.buffer(f32)\n\
        y: shader.buffer_rw(f32)\n\
        tile: shader.workgroup(f32, 64)\n\
        main: fn() {\n\
            let t = local_id().x\n\
            self.tile[t] = self.x[global_id().x]\n\
            workgroup_barrier()\n\
            self.y[global_id().x] = self.tile[63 - t]\n\
        }";


pub fn resource_params(scalar: &str, vector: &str, lanes: u32) -> (String, String) {
    let ty = if lanes == 1 { scalar.into() } else { format!("vec{lanes}{vector}") };
    let body = format!("workgroup_size: 32\nprecise_math: true\nsrc: shader.buffer({ty})\ndst: shader.buffer_rw({ty})\np1: shader.uniform({scalar})\np2: shader.uniform(vec2{vector})\np3: shader.uniform(vec3{vector})\np4: shader.uniform(vec4{vector})\nmain: fn() {{ let i = global_id().x\n self.dst[i] = self.src[i] + {ty}(self.p1 + self.p2.y + self.p3.z + self.p4.w) }}");
    let body = if lanes >= 2 { format!("{}\n self.dst[i].xy += vec2{vector}(self.p1) }}", body.strip_suffix('}').unwrap()) } else { body };
    (ty, body)
}

pub fn draw_buffers(count: usize) -> String {
    let extra_fields: String = (2..count).map(|i| format!("c{i}: shader.buffer(f32)\n")).collect();
    let extra_reads: String = (2..count).map(|i| format!(" + vec4f(self.c{i}[0])")).collect();
    format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{{ geom: shader.vertex_buffer(vec2f, nil)\n vertex_pos: shader.vertex_position(vec4f)\n pixel: shader.fragment_output(0, vec4f)\n a: shader.buffer(vec4f)\n b: shader.buffer(u32)\n tex: shader.texture_2d(f32)\n {extra_fields}vertex: fn() {{ self.vertex_pos = vec4f(self.geom, 0.0, 1.0) + self.a[self.b[0]] {extra_reads} }}\n fragment: fn() {{ self.pixel = (self.a[self.b[1]] {extra_reads}) * self.tex.sample(vec2f(0.5)) }} }}")
}
