//! Cooperative matrix programs shared by the GPU and translation tests.

/// Four subgroups each own an output tile. Both operands pass through
/// disjoint workgroup tiles so one subgroup cannot overwrite another.
pub fn gemm_source(component: &str, transpose_b: bool) -> String {
    let b_at = if transpose_b { "col * 128 + k + r" } else { "(k + r) * 128 + col" };
    let sm_at = if transpose_b { "c * 16 + r" } else { "j" };
    let layout = if transpose_b { "shader.column_major" } else { "shader.row_major" };
    format!(r#"{{
        workgroup_size: 128
        A: shader.coopmat({component}, 16, 16, shader.matrix_a)
        B: shader.coopmat({component}, 16, 16, shader.matrix_b)
        C: shader.coopmat(f32, 16, 16, shader.matrix_accumulator)
        src: shader.buffer({component})
        dst: shader.buffer_rw(f32)
        sa: shader.workgroup({component}, 1024)
        sb: shader.workgroup({component}, 1024)
        main: fn() {{
            let sg = subgroup_id()
            let slot = sg * 256
            let tile = group_id().x * 4 + sg
            let row0 = (tile / 8) * 16
            let col0 = (tile % 8) * 16
            var acc = coopmat_fill(self.C, 0)
            var k = u32(0)
            while k < 128 {{
                var j = subgroup_lane()
                while j < 256 {{
                    let r = j / 16
                    let c = j % 16
                    let col = col0 + c
                    self.sa[slot + j] = self.src[(row0 + r) * 128 + k + c]
                    self.sb[slot + {sm_at}] = self.src[16384 + {b_at}]
                    j += 32
                }}
                subgroup_barrier()
                let a = coopmat_load(self.A, self.sa[slot], 16, shader.row_major)
                let b = coopmat_load(self.B, self.sb[slot], 16, {layout})
                acc = coopmat_mul_add(a, b, acc)
                subgroup_barrier()
                k += 16
            }}
            coopmat_store(acc, self.dst[row0 * 128 + col0], 128, shader.row_major)
        }}
    }}"#)
}

pub const EPILOGUE: &str = r#"{
    workgroup_size: 32
    A: shader.coopmat(f16, 16, 16, shader.matrix_a)
    B: shader.coopmat(f16, 16, 16, shader.matrix_b)
    C: shader.coopmat(f32, 16, 16, shader.matrix_accumulator)
    src: shader.buffer(u32)
    dst: shader.buffer_rw(f32)
    main: fn() {
        let tile = group_id().x
        let r = tile / 8 * 16
        let c = tile % 8 * 16
        var acc = coopmat_fill(self.C, 0)
        var k = u32(0)
        while k < 64 {
            let a = coopmat_load(self.A, self.src[r * 32 + k/2], 32, shader.row_major)
            let b = coopmat_load(self.B, self.src[4096 + k * 64 + c/2], 64, shader.row_major)
            acc = coopmat_mul_add(a, b, acc)
            k += 16
        }
        var i = u32(0)
        while i < coopmat_len(self.C) {
            let col = c + coopmat_col_of(self.C, i)
            let x = coopmat_get(acc, i) + asfloat(self.src[8192 + col])
            acc = coopmat_set(acc, i, x / (1.0 + exp(-x)))
            i += 1
        }
        coopmat_store(acc, self.dst[r*128+c], 128, shader.row_major)
    }
}"#;

pub const FA2: &str = r#"{
    workgroup_size: 32
    A: shader.coopmat(f16, 16, 16, shader.matrix_a)
    B: shader.coopmat(f16, 16, 16, shader.matrix_b)
    C: shader.coopmat(f32, 16, 16, shader.matrix_accumulator)
    src: shader.buffer(f16)
    dst: shader.buffer_rw(f32)
    main: fn() {
        var o = coopmat_fill(self.C, 0)
        var m = vec2f(-1000000.0, -1000000.0)
        var l = vec2f(0.0, 0.0)
        var block = u32(0)
        while block < 2 {
            var s = coopmat_fill(self.C, 0)
            var k = u32(0)
            while k < 32 {
                let q = coopmat_load(self.A, self.src[k], 32, shader.row_major)
                let kt = coopmat_load(self.B, self.src[512+block*512+k], 32, shader.column_major)
                s = coopmat_mul_add(q, kt, s)
                k += 16
            }
            s = coopmat_scale(s, 0.1767766952966369)
            let next_m = coopmat_row_max(s, m)
            var i = u32(0)
            while i < coopmat_len(self.C) {
                let row = coopmat_row_of(self.C, i)
                let x = coopmat_get(s, i)
                var shift = next_m.x
                if row >= 8 { shift = next_m.y }
                s = coopmat_set(s, i, exp(x-shift))
                i += 1
            }
            let correction = exp(m - next_m)
            l = l * correction + coopmat_row_sum(s)
            m = next_m
            o = coopmat_row_scale(o, correction)
            let p = coopmat_repack_c_to_a(self.A, s)
            let v = coopmat_load(self.B, self.src[1536+block*256], 16, shader.row_major)
            o = coopmat_mul_add(p, v, o)
            block += 1
        }
        o = coopmat_row_scale(o, vec2f(1.0, 1.0) / l)
        coopmat_store(o, self.dst[0], 16, shader.row_major)
    }
}"#;

pub fn byte_gemm_source(component: &str, accum: &str) -> String {
    format!(r#"{{
        workgroup_size: 32
        A: shader.coopmat(shader.{component}, 16, 32, shader.matrix_a)
        B: shader.coopmat(shader.{component}, 32, 16, shader.matrix_b)
        C: shader.coopmat({accum}, 16, 16, shader.matrix_accumulator)
        src: shader.buffer(u32)
        dst: shader.buffer_rw({accum})
        main: fn() {{
            let row = group_id().x / 4 * 16
            let col = group_id().x % 4 * 16
            var c = coopmat_fill(self.C, 0)
            var k = u32(0)
            while k < 64 {{
                let a = coopmat_load(self.A, self.src[row*16+k/4], 16, shader.row_major)
                let b = coopmat_load(self.B, self.src[1024+col*16+k/4], 16, shader.column_major)
                c = coopmat_mul_add(a,b,c)
                k += 32
            }}
            coopmat_store(c, self.dst[row*64+col], 64, shader.row_major)
        }}
    }}"#)
}
