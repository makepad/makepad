//! Splash ML kernels shared with the readback tests.

pub const BF_ROUND: &str = r#"{
        workgroup_size: 1
        precise_math: true
        src: shader.buffer(u32)
        dst: shader.buffer_rw(u32)
        main: fn() {
            let i = global_id().x
            let x = asfloat(self.src[i])
            let r = f32_to_bf16_rn(x)
            let h = f16(x)
            let packed = pack_bf16x2(vec2f(x, -2.0))
            let pair = unpack_bf16x2(packed)
            let j = i * 9
            self.dst[j] = asuint(r)
            self.dst[j+1] = asuint(f32_to_bf16_trunc(x))
            self.dst[j+2] = packed
            self.dst[j+3] = asuint(pair.x)
            self.dst[j+4] = asuint(pair.y)
            if r < bf16(0.0) { self.dst[j+5]=1 } else { self.dst[j+5]=0 }
            if h < f16(0.0) { self.dst[j+6]=1 } else { self.dst[j+6]=0 }
            if isnan(x) { self.dst[j+7]=1 } else { self.dst[j+7]=0 }
            if isinf(x) { self.dst[j+8]=1 } else { self.dst[j+8]=0 }
        }
    }"#;

pub const QUANT_PAIRS: &str = r#"{
        workgroup_size: 1
        src: shader.buffer(u32)
        dst: shader.buffer_rw(u32)
        main: fn() {
            let i = global_id().x
            let f = unpack_f4e2m1x2(self.src[i*4])
            let e = unpack_f8e4m3x2(self.src[i*4+1])
            let v = vec2f(asfloat(self.src[i*4+2]), asfloat(self.src[i*4+3]))
            self.dst[i*8] = asuint(f.x)
            self.dst[i*8+1] = asuint(f.y)
            self.dst[i*8+2] = pack_f4e2m1x2(f)
            self.dst[i*8+3] = pack_f4e2m1x2(v)
            self.dst[i*8+4] = asuint(e.x)
            self.dst[i*8+5] = asuint(e.y)
            self.dst[i*8+6] = pack_f8e4m3x2(e)
            self.dst[i*8+7] = pack_f8e4m3x2(v)
        }
    }"#;

pub const SIGNED_DOT: &str = r#"{
        workgroup_size: 1
        src: shader.buffer(u32)
        dst: shader.buffer_rw(i32)
        main: fn() {
            let i=global_id().x
            let a=self.src[i*2]
            let b=self.src[i*2+1]
            self.dst[i*3]=i32(17)+dot4_i8(a,b)
            self.dst[i*3+1]=dot4_u8_i8(a,b)+i32(29)
            self.dst[i*3+2]=i32(-5)
            self.dst[i*3+2]+=dot4_i8(a,b)
        }
    }"#;

pub const ATOMIC_SUM: &str = r#"{
        workgroup_size: 128
        src: shader.buffer(f32)
        dst: shader.buffer_rw(f32)
        tile: shader.workgroup(f32, 1)
        main: fn() {
            let t=local_index()
            if t==0 { self.tile[0]=0.0 }
            barrier()
            let old = atomic_add(self.tile[0], self.src[0])
            self.dst[257+global_id().x]=old
            barrier()
            if t==0 {
                self.dst[group_id().x+1]=self.tile[0]
                atomic_add(self.dst[0], self.tile[0])
            }
        }
    }"#;

pub const SWAP_WORDS: &str = r#"{
        workgroup_size: 1
        src: shader.buffer(u32)
        dst: shader.buffer_rw(u32)
        sm: shader.workgroup(u32, 1)
        main: fn(){
            let v=self.src[0]
            self.sm[0]=v
            self.dst[1]=atomic_cas(self.sm[0], v, v+1)
            self.dst[2]=atomic_cas(self.sm[0], v, v+2)
            self.dst[3]=atomic_exch(self.sm[0], v+3)
            self.dst[4]=atomic_exch(self.dst[0], self.sm[0])
            self.dst[5]=atomic_cas(self.dst[0], v+3, v)
        }
    }"#;

pub const COPY_TILES: &str = r#"{
        workgroup_size: 8
        src: shader.buffer(vec4u)
        dst: shader.buffer_rw(vec4u)
        sm: shader.workgroup(vec4u, 16)
        main: fn() {
            let t=local_index()
            async_copy_16(self.sm[t],self.src[t],2*t)
            async_commit()
            async_copy_16(self.sm[8+t],self.src[8+t],16)
            async_commit()
            async_wait(1)
            barrier()
            self.dst[t]=self.sm[t]
            async_wait_all()
            barrier()
            self.dst[8+t]=self.sm[8+t]
            barrier()
            async_copy_8(self.sm[t],self.src[8+t],t+1)
            async_commit()
            async_wait_all()
            barrier()
            self.dst[16+t]=self.sm[t]
        }
    }"#;

pub const WIDE_BITS: &str = r#"{
        workgroup_size: 16
        src: shader.buffer(u32)
        dst: shader.buffer_rw(u32)
        base: shader.uniform(u64)
        main: fn() {
            let t=local_index()
            let offset=(self.base >> 32) - u64(305419896) + u64(t)
            let w=self.src[offset]
            let j=t*12
            self.dst[j]=popcount(w)
            self.dst[j+1]=clz(w)
            self.dst[j+2]=bitreverse(w)
            self.dst[j+3]=byte_perm(w,u32(2857411123),u32(64400))
            self.dst[j+4]=mul_hi(w,u32(3735928559))
            self.dst[j+5]=subgroup_ballot(t < 5)
            if subgroup_any(t < 5) { self.dst[j+6]=1 } else { self.dst[j+6]=0 }
            if subgroup_all(t < 5) { self.dst[j+7]=1 } else { self.dst[j+7]=0 }
            let x=(self.base << 1)+u64(t)
            let down=subgroup_shuffle_down(x,1)
            let up=subgroup_shuffle_up(x,1)
            subgroup_barrier()
            if t < 15 { self.dst[j+8]=u32(down) }
            if t > 0 { self.dst[j+9]=u32(up >> 32) }
            self.dst[j+10]=u32(subgroup_add(u64(t)))
            self.dst[j+11]=u32(mul_hi(i32(w),i32(-31)))
        }
    }"#;
