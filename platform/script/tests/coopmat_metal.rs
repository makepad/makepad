//! Programs and CPU references shared by the live cooperative-matrix targets.
use makepad_script::makepad_math::{f16_bits_to_f32, f32_to_f16_bits};

#[path = "support/coopmat_programs.rs"]
mod programs;
pub use programs::{byte_gemm_source, gemm_source, EPILOGUE, FA2};

pub type Dispatch = fn(&str, &str, &[u32], usize, u32) -> Vec<u32>;

pub fn gemm(component: &str, paths: &[(&str, Dispatch)]) {
    use makepad_script::shader_ir::bf16_bits;
    const N: usize = 128;
    let mut state = 0xbff0543u32;
    let mut failures = Vec::new();
    for exact in [true, false] {
        let data: Vec<_> = (0..2*N*N).map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let x = if exact { ((state % 3) as i32 - 1) as f32 }
                else { (state as i32 as f32) / 2147483648.0 };
            if component == "bf16" {
                let bits = bf16_bits(x);
                (bits, f32::from_bits(u32::from(bits) << 16), x)
            } else {
                let bits = f32_to_f16_bits(x);
                (bits, f16_bits_to_f32(bits), x)
            }
        }).collect();
        let mut reference = vec![0.0f64; N*N];
        let mut unrounded = (component == "bf16" && !exact).then(|| vec![0.0f64; N*N]);
        for r in 0..N {
            for k in 0..N {
                let (_, a, original_a) = data[r*N+k];
                for c in 0..N {
                    let (_, b, _) = data[N*N+k*N+c];
                    reference[r*N+c] += f64::from(a) * f64::from(b);
                }
                if let Some(raw) = &mut unrounded {
                    for c in 0..N {
                        raw[r*N+c] += f64::from(original_a) * f64::from(data[N*N+k*N+c].2);
                    }
                }
            }
        }
        for transpose in [false, true] {
            let mut input: Vec<_> = data.iter().map(|v| v.0).collect();
            if transpose {
                for k in 0..N { for c in 0..N { input[N*N+c*N+k] = data[N*N+k*N+c].0; } }
            }
            let packed: Vec<_> = input.chunks_exact(2).map(|v| u32::from(v[0]) | u32::from(v[1]) << 16).collect();
            let source = gemm_source(component, transpose);
            for &(path, dispatch) in paths {
                let output = dispatch("tile_gemm", &source, &packed, N*N, 16);
                assert_eq!(output.len(), reference.len());
                let mut mismatches = Vec::new();
                for (i, (&bits, &want)) in output.iter().zip(&reference).enumerate() {
                    let got = f64::from(f32::from_bits(bits));
                    if !(if exact { got == want } else { (got-want).abs() < 1e-3 }) && mismatches.len() < 8 {
                        mismatches.push((i/N, i%N, got, want));
                    }
                }
                assert!(mismatches.is_empty(), "{component} transpose={transpose} exact={exact}: {mismatches:?}");
                if let Some(raw) = &unrounded {
                    let mut worst = 0;
                    let mut max_error = 0.0;
                    let mut bad = Vec::new();
                    for (i, (&bits, &want)) in output.iter().zip(raw).enumerate() {
                        let got = f64::from(f32::from_bits(bits));
                        let error = (got - want).abs();
                        if error > max_error { max_error = error; worst = i; }
                        if !(error < 5e-2) && bad.len() < 8 { bad.push((i/N, i%N, got, want)); }
                    }
                    if !bad.is_empty() { failures.push(format!(
                        "{path} transpose={transpose} unrounded BF16 reference: peak {max_error} at ({}, {}), GPU {}, rounded reference {}, raw {}; first mismatches {bad:?}",
                        worst/N, worst%N, f32::from_bits(output[worst]), reference[worst], raw[worst])); }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn half_inputs(count: usize) -> Vec<f32> {
    let mut state = 0x4ab33f27u32;
    (0..count).map(|_| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        f16_bits_to_f32(f32_to_f16_bits(state as i32 as f32 / 2147483648.0))
    }).collect()
}

fn pack_halves(values: &[f32]) -> Vec<u32> {
    values.chunks_exact(2).map(|p| u32::from(f32_to_f16_bits(p[0])) | u32::from(f32_to_f16_bits(p[1])) << 16).collect()
}

fn compare(data: &[u32], cols: usize, reference: &[f64], tolerance: f64) {
    assert_eq!(data.len(), reference.len());
    let bad: Vec<_> = data.iter().zip(reference).enumerate().filter_map(|(i, (&x, &want))| {
        let got = f32::from_bits(x) as f64;
        (!((got-want).abs() < tolerance)).then_some((i/cols, i%cols, got, want))
    }).take(8).collect();
    assert!(bad.is_empty(), "first mismatched (row, column, got, expected): {bad:?}");
}

pub fn epilogue(dispatch: Dispatch) {
    let inputs = half_inputs(2*128*64+128);
    let mut data = pack_halves(&inputs[..16384]);
    data.extend(inputs[16384..].iter().map(|x| x.to_bits()));
    let mut expected = Vec::new();
    for r in 0..128 {
        for c in 0..128 {
            let x = f64::from(inputs[16384+c]) + (0..64).map(|k|
                f64::from(inputs[r*64+k]) * f64::from(inputs[8192+k*128+c])).sum::<f64>();
            expected.push(x / (1.0+(-x).exp()));
        }
    }
    compare(&dispatch("silu_bias", EPILOGUE, &data, 128*128, 64), 128, &expected, 2e-3);
}

pub fn attention(dispatch: Dispatch) {
    let inputs = half_inputs(2048);
    let mut expected = vec![0.0;256];
    for r in 0..16 {
        let mut weights = [0.0;32];
        for (c,w) in weights.iter_mut().enumerate() {
            let score: f64 = (0..32).map(|k| f64::from(inputs[r*32+k])*f64::from(inputs[512+c*32+k])).sum();
            *w = (score/32.0f64.sqrt()).exp();
        }
        let sum: f64 = weights.iter().sum();
        for c in 0..16 {
            expected[r*16+c] = (0..32).map(|k| weights[k]*f64::from(inputs[1536+k*16+c])).sum::<f64>() / sum;
        }
    }
    compare(&dispatch("online_attention", FA2, &pack_halves(&inputs), 256, 1), 16, &expected, 1e-3);
}

pub fn fp4_source(fmt: &str) -> String {
    format!(r#"{{
        workgroup_size: 32
        A: shader.coopmat(shader.f4e2m1, 16, 64, shader.matrix_a)
        B: shader.coopmat(shader.f4e2m1, 64, 16, shader.matrix_b)
        C: shader.coopmat(f32, 16, 16, shader.matrix_accumulator)
        src: shader.buffer(u32)
        dst: shader.buffer_rw(f32)
        main: fn() {{
            let a = coopmat_load(self.A, self.src[0], 8, shader.row_major)
            let b = coopmat_load(self.B, self.src[128], 8, shader.column_major)
            let sa = self.src[256 + subgroup_lane()]
            let sb = self.src[288 + subgroup_lane()]
            let c = coopmat_mul_add_scaled(a, b, coopmat_fill(self.C, 0), sa, sb, {fmt})
            coopmat_store(c, self.dst[0], 16, shader.row_major)
        }}
    }}"#)
}

pub fn byte_gemm(component: &str, dispatch: Dispatch) {
    let fp8 = matches!(component, "f8e4m3" | "f8e5m2");
    let accum = if fp8 {"f32"} else if component == "u8" {"u32"} else {"i32"};
    let mut bytes = Vec::new();
    let mut vals = Vec::new();
    let mut state = 0x53f83247u32;
    for _ in 0..8192 {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let byte = if fp8 { (state as u8 & 0x80) | ((state >> 8) % if component == "f8e4m3" {57} else {61}) as u8 }
            else {state as u8};
        let val = if component == "f8e4m3" {
            let frac = f64::from(byte & 7);
            let e = (byte >> 3) & 15;
            let x = if e == 0 {frac/512.0} else {(1.0+frac/8.0)*2.0f64.powi(i32::from(e)-7)};
            if byte & 128 != 0 {-x} else {x}
        } else if component == "f8e5m2" {f64::from(f16_bits_to_f32(u16::from(byte) << 8))}
        else if component == "i8" {f64::from(byte as i8)} else {f64::from(byte)};
        vals.push(val);
        bytes.push(byte);
    }
    let input: Vec<_> = bytes.chunks_exact(4).map(|p| u32::from_le_bytes(p.try_into().unwrap())).collect();
    let result = dispatch("byte_gemm", &byte_gemm_source(component,accum), &input,4096,16);
    let mut bad = Vec::new();
    for r in 0..64 { for c in 0..64 {
        let expected: f64 = (0..64).map(|k| vals[r*64+k]*vals[4096+c*64+k]).sum();
        let word = result[r*64+c];
        let got = if fp8 {f64::from(f32::from_bits(word))} else if component == "i8" {f64::from(word as i32)} else {f64::from(word)};
        if !(if fp8 {(got-expected).abs()<1e-3} else {got==expected}) && bad.len()<8 {bad.push((r,c,got,expected));}
    }}
    assert!(bad.is_empty(), "{component} (row, column, got, expected): {bad:?}");
}

#[cfg(target_os = "macos")]
mod metal {
    use super::*;
    use makepad_script::shader_ir_compute::*;
    use makepad_script::*;
    use std::ffi::{c_char, c_void, CStr};
    use std::ptr::null_mut;

    type Id = *mut c_void;
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Size(usize, usize, usize);

    #[link(name = "Metal", kind = "framework")]
    extern "C" { fn MTLCreateSystemDefaultDevice() -> Id; }
    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Id;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> Id;
        fn objc_autoreleasePoolPop(pool: Id);
    }

    macro_rules! msg {
        ($object:expr, $selector:literal $(, $type:ty => $arg:expr)* ; $result:ty) => {{
            let send: unsafe extern "C" fn(Id, Id, $($type,)*) -> $result =
                std::mem::transmute(objc_msgSend as *const ());
            send($object, sel_registerName(concat!($selector, "\0").as_ptr().cast()), $($arg,)*)
        }};
    }

    struct Pool(Id);
    impl Drop for Pool { fn drop(&mut self) { unsafe { objc_autoreleasePoolPop(self.0); } } }

    struct Owned(Id);
    impl Drop for Owned { fn drop(&mut self) { unsafe { msg!(self.0, "release"; ()); } } }

    unsafe fn ns_string(s: &str) -> Owned {
        let class = objc_getClass(b"NSString\0".as_ptr().cast());
        let allocated = msg!(class, "alloc"; Id);
        Owned(msg!(allocated, "initWithBytes:length:encoding:", *const u8 => s.as_ptr(), usize => s.len(), usize => 4; Id))
    }

    unsafe fn diagnostic(error: Id) -> String {
        if error.is_null() { return "Metal returned no diagnostic".into(); }
        let desc = msg!(error, "localizedDescription"; Id);
        let cstr = msg!(desc, "UTF8String"; *const c_char);
        CStr::from_ptr(cstr).to_string_lossy().into_owned()
    }

    fn dispatch(name: &str, body: &str, src: &[u32], words: usize, groups: u32) -> Vec<u32> {
        let mut host = ScriptVmHost::new(0i32, ());
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        vm.capture_errors();
        let text = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{body}");
        let obj = vm.eval(ScriptMod::new("", "", name, 0, 0, &text, &[])).as_object().unwrap();
        let compiled = compile_compute_kernel_result(&mut vm, obj, ComputeTarget::Msl).view().to_kernel()
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(vm.take_errors().is_empty());
        let layout = &compiled.layout;
        let msl = compiled.code.as_text().unwrap();
        unsafe {
            let _pool = Pool(objc_autoreleasePoolPush());
            let dev = Owned(MTLCreateSystemDefaultDevice());
            assert!(!dev.0.is_null(), "Metal device unavailable");
            let options = Owned(msg!(objc_getClass(b"MTLCompileOptions\0".as_ptr().cast()), "new"; Id));
            msg!(options.0, "setFastMathEnabled:", bool => !layout.precise_math; ());
            let mut err = null_mut();
            let library = Owned(msg!(dev.0, "newLibraryWithSource:options:error:", Id => ns_string(msl).0, Id => options.0, *mut Id => &mut err; Id));
            assert!(!library.0.is_null(), "{name}: {}\n{msl}", diagnostic(err));
            let func = Owned(msg!(library.0, "newFunctionWithName:", Id => ns_string("kernel_main").0; Id));
            let pipeline = Owned(msg!(dev.0, "newComputePipelineStateWithFunction:error:", Id => func.0, *mut Id => &mut err; Id));
            assert!(!pipeline.0.is_null(), "{name}: {}", diagnostic(err));
            let queue = Owned(msg!(dev.0, "newCommandQueue"; Id));
            let command = msg!(queue.0, "commandBuffer"; Id);
            let enc = msg!(command, "computeCommandEncoder"; Id);
            let new_buffer = |data: &[u32]| Owned(msg!(dev.0, "newBufferWithBytes:length:options:", *const u32 => data.as_ptr(), usize => std::mem::size_of_val(data), usize => 0; Id));
            let input = new_buffer(src);
            let output = new_buffer(&vec![0; words]);
            assert!(!input.0.is_null() && !output.0.is_null() && !enc.is_null());
            msg!(enc, "setComputePipelineState:", Id => pipeline.0; ());
            for b in &layout.buffers {
                let buffer = if b.name == LiveId::from_str("src") { &input } else { assert_eq!(b.name, LiveId::from_str("dst")); &output };
                msg!(enc, "setBuffer:offset:atIndex:", Id => buffer.0, usize => 0, usize => b.index as usize; ());
            }
            if let Some(binding) = layout.param_binding {
                let bytes = vec![0u8; layout.param_binding_size as usize];
                msg!(enc, "setBytes:length:atIndex:", *const u8 => bytes.as_ptr(), usize => bytes.len(), usize => binding as usize; ());
            }
            let [x,y,z] = layout.workgroup.map(|n| n as usize);
            msg!(enc, "dispatchThreadgroups:threadsPerThreadgroup:", Size => Size(groups as usize,1,1), Size => Size(x,y,z); ());
            msg!(enc, "endEncoding"; ());
            msg!(command, "commit"; ());
            msg!(command, "waitUntilCompleted"; ());
            assert_eq!(msg!(command, "status"; usize), 4, "{name}: {}", diagnostic(msg!(command, "error"; Id)));
            let data = msg!(output.0, "contents"; *const u32);
            std::slice::from_raw_parts(data, words).to_vec()
        }
    }

    #[test]
    fn coopmat_tile_accumulate_and_epilogue() { epilogue(dispatch); }
    #[test]
    fn coopmat_fa2_register_resident() { attention(dispatch); }

    #[test]
    fn coopmat_f16_f32_gemm_exact() { gemm("f16", &[("Metal", dispatch)]); }

    #[test]
    fn coopmat_bf16_f32_gemm_exact() { gemm("bf16", &[("Metal", dispatch)]); }
}
