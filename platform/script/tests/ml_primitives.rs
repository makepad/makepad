//! Shared Splash programs and host reference results for all three GPU targets.
//! A runner returns one readback per target architecture it dispatches.
#[path = "support/ml_programs.rs"]
mod programs;

pub type Run = fn(&str, &str, &[u32], usize, u32, Option<u64>) -> Vec<Vec<u32>>;

#[macro_export]
macro_rules! ml_primitive_tests {
    ($suite:ident, $run:ident) => {
        #[test]
        fn ml_primitives_bf16_roundtrip_all_targets() { $suite::bf16($run); }
        #[test]
        fn ml_primitives_fp8_fp4_exact_table() { $suite::fp8_fp4($run); }
        #[test]
        fn ml_primitives_dot4_i8_and_mixed() { $suite::dot4($run); }
        #[test]
        fn ml_primitives_atomic_add_f32_global_and_shared() { $suite::atomics($run); }
        #[test]
        fn ml_primitives_async_copy_double_buffer() { $suite::copy_tiles($run); }
        #[test]
        fn ml_primitives_u64_indexing_and_bitops() { $suite::bitops($run); }
    };
}

pub fn bf16(run: Run) {
    let source = programs::BF_ROUND;
    let input = [0, 0x80000000, 1, 0x80000001, 0x00010000, 0x007fffff, 0x3f808000,
        0x3f818000, 0xc0200000, 0x7f800000, 0xff800000, 0x7f800001, 0xffc31234];
    for out in run("bf_round", source, &input, 9 * input.len(), input.len() as u32, None) {
        for (&bits, row) in input.iter().zip(out.chunks_exact(9)) {
            let x = f32::from_bits(bits);
            let hi = bits >> 16;
            let trunc = if x.is_nan() { hi | 64 } else { hi };
            let rn = if x.is_nan() { trunc } else { (bits + 0x7fff + (hi & 1)) >> 16 };
            assert_eq!(row, [rn, trunc, rn | 0xc0000000, rn << 16, 0xc0000000,
                (f32::from_bits(rn << 16) < 0.0) as u32, (x <= -0.5) as u32,
                x.is_nan() as u32, x.is_infinite() as u32], "bf16 input {bits:08x}");
        }
    }
}

const FP4: [f32; 8] = [0.0, 0.5, 1.0, 1.5, 2.0, 3.0, 4.0, 6.0];
pub fn fp8_value(code: u8) -> f32 {
    let exp = (code >> 3) & 15;
    let frac = (code & 7) as f32;
    let x = if code & 127 == 127 { f32::NAN }
        else if exp == 0 { frac / 512.0 }
        else { (1.0 + frac / 8.0) * 2.0_f32.powi(i32::from(exp) - 7) };
    if code & 128 != 0 { -x } else { x }
}

fn nearest_magnitude(x: f32, values: impl Iterator<Item = f32>) -> u32 {
    let values: Vec<_> = values.collect();
    for (i, pair) in values.windows(2).enumerate() {
        let middle = (pair[0] + pair[1]) * 0.5;
        if x.abs() < middle || (x.abs() == middle && i % 2 == 0) { return i as u32; }
    }
    values.len() as u32 - 1
}

pub fn fp8_fp4(run: Run) {
    let source = programs::QUANT_PAIRS;
    let mut values = vec![0.0, 0.1, f32::MIN_POSITIVE, 6.0, 7.0, 448.0, 500.0, 1000.0, f32::INFINITY, f32::NAN];
    for pair in FP4.windows(2) {
        let tie = ((pair[0] + pair[1]) * 0.5).to_bits();
        values.extend([tie - 1, tie, tie + 1].map(f32::from_bits));
    }
    let input: Vec<_> = (0..256u32).flat_map(|i| {
        let x = values[i as usize % values.len()];
        [0xdead0000 | i, i | ((255 - i) << 8), x.to_bits(), (-x).to_bits()]
    }).collect();
    for out in run("quant_pairs", source, &input, 256 * 8, 256, None) {
        for (i, row) in out.chunks_exact(8).enumerate() {
            let fp4_value = |c: usize| if c & 8 == 0 { FP4[c & 7] } else { -FP4[c & 7] };
            assert_eq!(&row[..3], &[fp4_value(i).to_bits(), fp4_value(i >> 4).to_bits(), i as u32], "FP4 pair {i:02x}");
            assert_eq!(row[3] >> 8, 0);
            assert_eq!(row[6] >> 16, 0);
            assert_eq!(row[7] >> 16, 0);
            for (lane, code) in [i as u8, 255 - i as u8].into_iter().enumerate() {
                let v = f32::from_bits(input[i*4 + 2 + lane]);
                let nib = ((row[3] >> (4*lane)) & 15) as u8;
                if !v.is_nan() {
                    let expected = nearest_magnitude(v, FP4.into_iter()) as u8 | ((v.is_sign_negative() as u8) << 3);
                    assert_eq!(nib, expected, "FP4 pack lane {lane} input {v:?}");
                }
                let loaded = f32::from_bits(row[4 + lane]);
                let roundtrip = (row[6] >> (8*lane)) as u8;
                if code & 127 == 127 {
                    assert!(loaded.is_nan());
                    assert_eq!(roundtrip & 127, 127);
                } else {
                    assert_eq!(loaded.to_bits(), fp8_value(code).to_bits(), "FP8 decode {code:02x}");
                    assert_eq!(roundtrip, code, "FP8 roundtrip {code:02x}");
                }
                let packed = (row[7] >> (8*lane)) as u8;
                if v.is_nan() { assert_eq!(packed & 127, 127); } else {
                    let expected = nearest_magnitude(v, (0..127).map(fp8_value)) as u8 | ((v.is_sign_negative() as u8) << 7);
                    assert_eq!(packed, expected, "FP8 pack lane {lane} input {v:?}");
                }
            }
        }
    }
}

pub fn dot4(run: Run) {
    let source = programs::SIGNED_DOT;
    let input = [0x807fff00, 0x0180ff7f, 0x80808080, 0x80808080, 0xffffffff, 0x7f007f00];
    for out in run("signed_dot", source, &input, 9, 3, None) {
        for (pair, row) in input.chunks_exact(2).zip(out.chunks_exact(3)) {
            let (mut signed, mut mixed) = (0i32, 0i32);
            for (a,b) in pair[0].to_le_bytes().into_iter().zip(pair[1].to_le_bytes()) {
                signed += i32::from(a as i8) * i32::from(b as i8);
                mixed += i32::from(a) * i32::from(b as i8);
            }
            assert_eq!(row, [signed + 17, mixed + 29, signed - 5].map(|x| x as u32));
        }
    }
}

pub fn atomics(run: Run) {
    let source = programs::ATOMIC_SUM;
    for out in run("atomic_sum", source, &[1f32.to_bits()], 257 + 256*128, 256, None) {
        assert_eq!(f32::from_bits(out[0]), 32768.0);
        assert!(out[1..257].iter().all(|&x| f32::from_bits(x) == 128.0));
        let expected: Vec<_> = (0..128).map(|i| (i as f32).to_bits()).collect();
        for (group, old) in out[257..].chunks_exact(128).enumerate() {
            let mut observed = old.to_vec();
            observed.sort_unstable();
            assert_eq!(observed, expected, "old values returned by workgroup {group}");
        }
    }
    let swaps = programs::SWAP_WORDS;
    for out in run("swap_words", swaps, &[17], 6, 1, None) { assert_eq!(out, [17,17,18,18,0,20]); }
}

pub fn copy_tiles(run: Run) {
    let source = programs::COPY_TILES;
    let input: Vec<_> = (0..64u32).map(|i| 0x91abedff ^ (i * 257)).collect();
    for out in run("copy_tiles", source, &input, 96, 1, None) {
        let actual: Vec<u8> = out.iter().flat_map(|w| w.to_le_bytes()).collect();
        let data: Vec<u8> = input.iter().flat_map(|w| w.to_le_bytes()).collect();
        for t in 0..8 {
            for j in 0..16 {
                let first = if j < 2*t { data[t*16+j] } else { 0 };
                assert_eq!(actual[t*16+j], first, "first stage lane {t} byte {j}");
                assert_eq!(actual[(8+t)*16+j], data[(8+t)*16+j], "second stage lane {t} byte {j}");
                let tail = if j > 7 { first } else if j <= t { data[(8+t)*16+j] } else { 0 };
                assert_eq!(actual[(16+t)*16+j], tail, "8-byte copy lane {t} byte {j}");
            }
        }
    }
}

pub fn bitops(run: Run) {
    let source = programs::WIDE_BITS;
    let base = 0x1234567887654321_u64;
    let input: Vec<_> = (0..16u32).map(|i| i.wrapping_mul(0x98651234)).collect();
    for out in run("wide_bits", source, &input, 16*12, 1, Some(base)) {
        for (t,row) in out.chunks_exact(12).enumerate() {
            let w = input[t];
            let bytes = u64::from(w) | (2857411123u64 << 32);
            let mut perm = 0;
            for k in 0..4 {
                let selector = (64400 >> (4*k)) & 15;
                let b = (bytes >> ((selector & 7)*8)) as u8;
                let b = if selector < 8 { b } else if b & 128 == 0 { 0 } else { 255 };
                perm |= u32::from(b) << (8*k);
            }
            let down = if t < 15 { (2*base+t as u64+1) as u32 } else { 0 };
            let up = if t > 0 { ((2*base+t as u64-1)>>32) as u32 } else { 0 };
            assert_eq!(row, [w.count_ones(), w.leading_zeros(), w.reverse_bits(), perm,
                ((u64::from(w)*3735928559)>>32) as u32, 31, 1, 0, down, up, 120,
                ((i64::from(w as i32)*-31)>>32) as u32], "lane {t}");
        }
    }
}

#[cfg(target_os = "macos")]
mod metal {
    use crate as suite;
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

    fn dispatch(name: &str, body: &str, src: &[u32], words: usize, groups: u32, base: Option<u64>) -> Vec<Vec<u32>> {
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
                let mut bytes = vec![0u8; layout.param_binding_size as usize];
                if let Some(value) = base {
                    let off = layout.slots.iter().find(|s| s.name == LiveId::from_str("base")).unwrap().offset as usize;
                    bytes[off..off+8].copy_from_slice(&value.to_le_bytes());
                }
                msg!(enc, "setBytes:length:atIndex:", *const u8 => bytes.as_ptr(), usize => bytes.len(), usize => binding as usize; ());
            }
            let [x,y,z] = layout.workgroup.map(|n| n as usize);
            msg!(enc, "dispatchThreadgroups:threadsPerThreadgroup:", Size => Size(groups as usize,1,1), Size => Size(x,y,z); ());
            msg!(enc, "endEncoding"; ());
            msg!(command, "commit"; ());
            msg!(command, "waitUntilCompleted"; ());
            assert_eq!(msg!(command, "status"; usize), 4, "{name}: {}", diagnostic(msg!(command, "error"; Id)));
            let data = msg!(output.0, "contents"; *const u32);
            vec![std::slice::from_raw_parts(data, words).to_vec()]
        }
    }

    ml_primitive_tests!(suite, dispatch);
}
