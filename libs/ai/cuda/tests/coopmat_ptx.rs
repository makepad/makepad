#![cfg(target_os = "linux")]
#[path = "../../../../platform/script/tests/coopmat_metal.rs"]
mod suite;

use makepad_ai_cuda::{ptx_driver::*, ptx_library::Library};
use makepad_script::makepad_math::f32_to_f16_bits;
use std::ptr::null_mut;

struct Allocation<'a>(&'a PtxDevice, CUdeviceptr);
impl Drop for Allocation<'_> {
    fn drop(&mut self) { self.0.free(self.1).unwrap(); }
}

fn load(device: &PtxDevice, name: &str, body: &str) -> PtxModule {
    let source = format!("{{ {name}: {body} }}");
    let mut lib = Library::new(&[(name, &source)]).unwrap();
    let kernel = lib.compile(name, device.arch).unwrap();
    let text = kernel.code.as_text().unwrap();
    device.load_ptx(name, &kernel).unwrap_or_else(|e| panic!("{name}: {e}\n{text}"))
}

fn dispatch(name: &str, body: &str, input: &[u32], words: usize, groups: u32) -> Vec<u32> {
    let device = PtxDevice::primary(0).unwrap();
    let module = load(&device, name, body);
    dispatch_module(&device, &module, input, words, groups)
}

fn dispatch_module(device: &PtxDevice, module: &PtxModule, input: &[u32], words: usize, groups: u32) -> Vec<u32> {
    let src = Allocation(device, device.alloc(input.len()*4).unwrap());
    let dst = Allocation(device, device.alloc(words*4).unwrap());
    let bytes: Vec<_> = input.iter().flat_map(|w| w.to_le_bytes()).collect();
    device.upload(src.1, &bytes, null_mut()).unwrap();
    device.memset_u8(dst.1, 0, words*4, null_mut()).unwrap();
    let args = module.args().buffer("src", src.1).buffer("dst", dst.1);
    unsafe { module.launch(&args, [groups,1,1], null_mut()).unwrap(); }
    let mut out = vec![0; words*4];
    device.download(&mut out, dst.1, null_mut()).unwrap();
    out.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()
}

#[test]
fn coopmat_f16_f32_gemm_exact() { suite::gemm("f16", &[("PTX", dispatch)]); }

#[test]
fn coopmat_bf16_f32_gemm_exact() { suite::gemm("bf16", &[("PTX", dispatch)]); }

#[test]
fn coopmat_tile_accumulate_and_epilogue() { suite::epilogue(dispatch); }
#[test]
fn coopmat_fa2_register_resident() { suite::attention(dispatch); }

#[test]
fn coopmat_i8_and_u8() {
    for s in ["i8","u8"] { suite::byte_gemm(s,dispatch); }
}
#[test]
fn coopmat_fp8() {
    if !PtxDevice::primary(0).unwrap().arch.supports_fp8_mma() { return }
    for s in ["f8e4m3","f8e5m2"] { suite::byte_gemm(s,dispatch); }
    tail_gemm(false);
}

fn fp4(small_blocks: bool) {
    if !PtxDevice::primary(0).unwrap().arch.supports_fp4_mma() {
        eprintln!("warp-level block-scaled FP4 requires sm_120a");
        return
    }
    let fmt = if small_blocks { "shader.scale_ue4m3" } else { "shader.scale_ue8m0" };
    let src = suite::fp4_source(fmt);
    let mut data = vec![0u32; 320];
    let blocks = if small_blocks { 4 } else { 2 };
    let mut scales = [[[0.0f64;4];16];2];
    let mut values = [[[0.0f64;64];16];2];
    let mut seed = 0x72107b6u32;
    for side in 0..2 {
        for r in 0..16 {
            for k in 0..64 {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let code = seed & 15;
                data[128*side + 8*r + k/8] |= code << (4*(k%8));
                values[side][r][k] = [0.0,0.5,1.0,1.5,2.0,3.0,4.0,6.0][(code & 7) as usize] * if code & 8 == 0 { 1.0 } else { -1.0 };
            }
            for b in 0..blocks {
                let exponent = ((r + r/8 + b + side*r/2) % 4) as i32 - 2;
                let scale = if small_blocks { ((exponent+7)<<3) as u32 } else { (127+exponent) as u32 };
                data[256+side*32+(r%8)*4+r/8] |= scale << (8*b);
                scales[side][r][b] = 2.0f64.powi(exponent);
            }
        }
    }
    let out = dispatch("scaled_fp4", &src, &data, 256, 1);
    let mut bad = Vec::new();
    for r in 0..16 { for c in 0..16 {
        let expected: f64 = (0..64).map(|k| {
            let b = k*blocks/64;
            values[0][r][k]*scales[0][r][b]*values[1][c][k]*scales[1][c][b]
        }).sum();
        let got = f64::from(f32::from_bits(out[16*r+c]));
        if got != expected && bad.len() < 8 { bad.push((r,c,got,expected)); }
    } }
    assert!(bad.is_empty(), "{fmt}: {bad:?}");
    if small_blocks { tail_gemm(true); }
}

// Two full K atoms plus one word and one element. Poison inactive lanes,
// partial words and the final rows/columns to expose missing zero fill.
fn tail_gemm(fp4: bool) {
    let (elem, atom, mask, pack, mma) = if fp4 {
        ("f4e2m1", 64, 15, "pack_f4e2m1x2",
         "coopmat_mul_add_scaled(a, b, acc, sa, sb, shader.scale_ue4m3)")
    } else {
        ("f8e4m3", 32, 255, "pack_f8e4m3x2", "coopmat_mul_add(a, b, acc)")
    };
    let keep = if fp4 { !0xffu32 } else { !0xffffu32 };
    let body = format!(r#"{{
        workgroup_size: 32
        A: shader.coopmat(shader.{elem}, 16, {atom}, shader.matrix_a)
        B: shader.coopmat(shader.{elem}, {atom}, 8, shader.matrix_b)
        C: shader.coopmat(f32, 16, 8, shader.matrix_accumulator)
        src: shader.buffer(u32)
        dst: shader.buffer_rw(f32)
        tile: shader.workgroup(u32, 216)
        main: fn() {{
            let lane = subgroup_lane()
            var acc = coopmat_fill(self.C, 0)
            var t = 0u
            while t < 3u {{
                var i = lane
                while i < 192u {{
                    let r = i >> 3u
                    let j = i & 7u
                    let w = t * 8u + j
                    var x = 0u
                    if (r < 13u || (r >= 16u && r < 23u)) && w < 18u {{
                        x = self.src[r * 19u + w]
                        if w == 17u {{ x = x & {mask}u }}
                        if w == 0u && r < 13u {{
                            x = (x & {keep}u) | {pack}(vec2f(999.0, -999.0))
                        }}
                    }}
                    self.tile[r * 9u + j] = x
                    i += 32u
                }}
                workgroup_barrier()
                let a = coopmat_load(self.A, self.tile[0], 9, shader.row_major)
                let b = coopmat_load(self.B, self.tile[144], 9, shader.column_major)
                let q = lane >> 2u
                let sa = self.src[456u + (q + (lane & 1u) * 8u) * 3u + t]
                let sb = self.src[504u + q * 3u + t]
                acc = {mma}
                workgroup_barrier()
                t += 1u
            }}
            coopmat_store(acc, self.dst[1], 11, shader.row_major)
        }}
    }}"#);
    let k = 2*atom + atom/8 + 1;
    let bits = 256/atom;
    let mut input = vec![u32::MAX; 24*19 + 24*3];
    input[24*19..].fill(0x38383838);
    let mut values = vec![vec![0.0f32; k]; 24];
    for r in (0..13).chain(16..23) {
        for i in 0..k {
            let d = (r*5 + i*3 + i/7 + r*i) % 8;
            let neg = (r + i/3) % 2 == 1;
            let (mut code, mut x) = if fp4 {
                (d as u32, [0.0,0.5,1.0,1.5,2.0,3.0,4.0,6.0][d])
            } else {
                ([0,56,64,68,72,74,76,78][d], d as f32)
            };
            if neg { code |= 1 << (bits-1); x = -x; }
            if i < 2 && r < 13 {
                x = (if fp4 { 6.0 } else { 448.0 }) * if i == 0 { 1.0 } else { -1.0 };
            }
            let word = &mut input[r*19+i*bits/32];
            let shift = i*bits%32;
            *word = (*word & !(mask << shift)) | (code << shift);
            if fp4 {
                let b = i/16;
                let s = (5*r + 3*b + r/16) % 16;
                let zero = b == 3 && r % 3 == 1;
                let e = if zero { 0 } else { 56 + s as u32 };
                let scales = &mut input[24*19+r*3+b/4];
                let offset = 8*(b%4);
                *scales = (*scales & !(255 << offset)) | (e << offset);
                x *= if zero { 0.0 } else { (1.0 + (s%8) as f32/8.0) * (1+s/8) as f32 };
            }
            values[r][i] = x;
        }
    }
    let out = dispatch("tail_gemm", &body, &input, 16*11, 1);
    for r in 0..16 { for c in 0..11 {
        let expected = if (1..=8).contains(&c) {
            (0..k).map(|i| values[r][i] * values[15+c][i]).sum::<f32>()
        } else { 0.0 };
        assert_eq!(f32::from_bits(out[11*r+c]), expected, "{elem} row {r} col {c}");
    } }
}

#[test]
fn coopmat_blackwell_mxf4() { fp4(false); }

#[test]
fn coopmat_blackwell_nvfp4() { fp4(true); }

// Small integer products and their sums are exactly representable in half precision.
fn tile_inputs(column_major_b: bool) -> (Vec<u32>, Vec<f32>) {
    let mut state = 0x6ab23801u32;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (state % 7) as f32 - 3.0
    };
    let a: Vec<_> = (0..256).map(|_| next()).collect();
    let b: Vec<_> = (0..256).map(|_| next()).collect();
    let mut values = a.clone();
    let mut expected = Vec::new();
    for r in 0..16 { for c in 0..16 {
        values.push(b[if column_major_b { 16*c+r } else { 16*r+c }]);
        expected.push((0..16).map(|k| a[16*r+k] * b[16*k+c]).sum());
    } }
    let packed = values.chunks_exact(2).map(|p|
        u32::from(f32_to_f16_bits(p[0])) | (u32::from(f32_to_f16_bits(p[1])) << 16)).collect();
    (packed, expected)
}

#[test]
fn coopmat_f16_row_scale_and_occupancy() {
    let body = r#"{
        workgroup_size: 32
        A: shader.coopmat(f16, 16, 16, shader.matrix_a)
        B: shader.coopmat(f16, 16, 16, shader.matrix_b)
        C: shader.coopmat(f16, 16, 16, shader.matrix_accumulator)
        src: shader.buffer(f16)
        dst: shader.buffer_rw(f16)
        main: fn() {
            let a = coopmat_load(self.A, self.src[0], 16, shader.row_major)
            let b = coopmat_load(self.B, self.src[256], 16, shader.row_major)
            let acc = coopmat_mul_add(a, b, coopmat_fill(self.C, 0))
            let r = subgroup_lane() >> 2u
            let pair = vec2f(f32(r + 1u) * 0.125, f32(r + 9u) * 0.125)
            coopmat_store(coopmat_row_scale(acc, pair), self.dst[0], 16, shader.row_major)
        }
    }"#;
    let device = PtxDevice::primary(0).unwrap();
    let module = load(&device, "row_scale", body);
    assert!(module.max_active_blocks_per_sm(0).unwrap() >= 1);
    let (input, expected) = tile_inputs(false);
    let out = dispatch_module(&device, &module, &input, 128, 1);
    for (i, &value) in expected.iter().enumerate() {
        let bits = (out[i/2] >> (16*(i%2))) as u16;
        let scale = (i/16 + 1) as f32 * 0.125;
        assert_eq!(bits, f32_to_f16_bits(value * scale), "row {}, col {}", i/16, i%16);
    }
}

#[test]
fn coopmat_swizzle32_shared_ldmatrix_exact() {
    for (column_major, layout) in [(true, "column_major_swizzle32"), (false, "row_major_swizzle32")] {
        let body = format!(r#"{{
            workgroup_size: 32
            A: shader.coopmat(f16, 16, 16, shader.matrix_a)
            B: shader.coopmat(f16, 16, 16, shader.matrix_b)
            C: shader.coopmat(f32, 16, 16, shader.matrix_accumulator)
            src: shader.buffer(vec4u)
            dst: shader.buffer_rw(f32)
            sa: shader.workgroup(vec4u, 3073)
            sb: shader.workgroup(vec4u, 42)
            main: fn() {{
                let lane = subgroup_lane()
                let row = 5u + lane / 2u
                let chunk = (lane & 1u) ^ ((row >> 2u) & 1u)
                self.sa[row * 2u + chunk] = self.src[lane]
                self.sb[row * 2u + chunk] = self.src[32u + lane]
                workgroup_barrier()
                let a = coopmat_load(self.A, self.sa[10], 2, shader.row_major_swizzle32)
                let b = coopmat_load(self.B, self.sb[10], 2, shader.{layout})
                let acc = coopmat_mul_add(a, b, coopmat_fill(self.C, 0))
                coopmat_store(acc, self.dst[0], 16, shader.row_major)
            }}
        }}"#);
        let (input, expected) = tile_inputs(column_major);
        let out = dispatch("swizzled_gemm", &body, &input, 256, 1);
        for (i, (&bits, &want)) in out.iter().zip(&expected).enumerate() {
            assert_eq!(f32::from_bits(bits), want, "{layout}: row {}, col {}", i/16, i%16);
        }
    }
}

#[test]
fn driver_raw_event_external_and_occupancy() {
    use std::ffi::{c_char, c_void};
    unsafe extern "C" {
        fn dlopen(name: *const c_char, flags: i32) -> *mut c_void;
        fn dlsym(lib: *mut c_void, name: *const c_char) -> *mut c_void;
        fn dlclose(lib: *mut c_void) -> i32;
    }
    let api = DriverApi::load().unwrap();
    unsafe { api.ensure_current_context().unwrap(); }
    let device = PtxDevice::primary(0).unwrap();
    let module = load(&device, "event_marker", "{ workgroup_size: 32 main: fn() {} }");
    assert!(module.max_active_blocks_per_sm(0).unwrap() >= 1);
    unsafe {
        // The driver-only build has no CUDA runtime graph wrappers. Resolve the
        // graph lifecycle here so the test exercises actual external event nodes.
        let lib = dlopen(c"libcuda.so.1".as_ptr(), 2);
        assert!(!lib.is_null());
        macro_rules! function {
            ($name:literal, ($($arg:ty),*)) => {{
                let sym = dlsym(lib, $name.as_ptr());
                assert!(!sym.is_null(), "missing {:?}", $name);
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) -> CUresult>(sym)
            }};
        }
        type Graph = *mut c_void;
        let begin = function!(c"cuStreamBeginCapture_v2", (CUstream, i32));
        let finish = function!(c"cuStreamEndCapture", (CUstream, *mut Graph));
        let instantiate = function!(c"cuGraphInstantiateWithFlags", (*mut Graph, Graph, u64));
        let launch = function!(c"cuGraphLaunch", (Graph, CUstream));
        let destroy_exec = function!(c"cuGraphExecDestroy", (Graph));
        let destroy_graph = function!(c"cuGraphDestroy", (Graph));
        // The per-thread stream still synchronizes with the legacy stream
        // used by other tests. Capture on an independent stream instead.
        let create_stream = function!(c"cuStreamCreate", (*mut CUstream, u32));
        let destroy_stream = function!(c"cuStreamDestroy_v2", (CUstream));
        let mut stream = null_mut();
        assert_eq!(create_stream(&mut stream, makepad_ai_cuda::CUDA_STREAM_NON_BLOCKING), CUDA_SUCCESS_DRV);
        let start = api.event_create_raw(0).unwrap();
        let end = api.event_create_raw(0).unwrap();
        assert_eq!(begin(stream, 1), CUDA_SUCCESS_DRV); // thread-local capture
        assert_eq!(api.event_record_flags_raw(start, stream, CU_EVENT_RECORD_EXTERNAL), CUDA_SUCCESS_DRV);
        module.launch(&module.args(), [1, 1, 1], stream).unwrap();
        assert_eq!(api.event_record_flags_raw(end, stream, CU_EVENT_RECORD_EXTERNAL), CUDA_SUCCESS_DRV);
        let mut graph = null_mut();
        let mut exec = null_mut();
        assert_eq!(finish(stream, &mut graph), CUDA_SUCCESS_DRV);
        assert_eq!(instantiate(&mut exec, graph, 0), CUDA_SUCCESS_DRV);
        assert_eq!(launch(exec, stream), CUDA_SUCCESS_DRV);
        assert_eq!(api.event_synchronize_raw(end), CUDA_SUCCESS_DRV);
        let elapsed = api.event_elapsed_ms_raw(start, end).unwrap();
        assert!(elapsed.is_finite() && elapsed >= 0.0, "{elapsed}");
        assert_eq!(api.stream_synchronize_raw(stream), CUDA_SUCCESS_DRV);
        assert_eq!(destroy_exec(exec), CUDA_SUCCESS_DRV);
        assert_eq!(destroy_graph(graph), CUDA_SUCCESS_DRV);
        assert_eq!(destroy_stream(stream), CUDA_SUCCESS_DRV);
        assert_eq!(api.event_destroy_raw(end), CUDA_SUCCESS_DRV);
        assert_eq!(api.event_destroy_raw(start), CUDA_SUCCESS_DRV);
        assert_eq!(dlclose(lib), 0);
    }
}
