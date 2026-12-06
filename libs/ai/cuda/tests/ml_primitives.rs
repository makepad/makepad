//! Exercise the driver JIT and copy each kernel's result back to the host.
#![cfg(target_os = "linux")]
#[path = "../../../../platform/script/tests/ml_primitives.rs"]
pub mod suite;

use makepad_ai_cuda::{ptx_driver::*, ptx_library::Library};
use makepad_script::shader_ir_compute::PtxArch;
use std::ptr::null_mut;

struct Allocation<'a>(&'a PtxDevice, CUdeviceptr);

impl Drop for Allocation<'_> {
    fn drop(&mut self) { self.0.free(self.1).unwrap(); }
}

fn dispatch(name: &str, body: &str, src: &[u32], words: usize, groups: u32, base: Option<u64>) -> Vec<Vec<u32>> {
    let device = PtxDevice::primary(0).unwrap();
    let source = format!("{{ {name}: {body} }}");
    let mut lib = Library::new(&[(name, &source)]).unwrap();
    let bytes: Vec<_> = src.iter().flat_map(|w| w.to_le_bytes()).collect();
    let input = Allocation(&device, device.alloc(bytes.len()).unwrap());
    let output = Allocation(&device, device.alloc(words * 4).unwrap());
    device.upload(input.1, &bytes, null_mut()).unwrap();
    let mut arches = vec![device.arch];
    if name == "quant_pairs" {
        for code in 0..=u8::MAX {
            if code & 127 != 127 {
                assert_eq!(suite::fp8_value(code).to_bits(), makepad_ai_loader::quant::f8_e4m3_to_f32(code).to_bits());
            }
        }
        if device.arch != PtxArch::Sm80 { arches.push(PtxArch::Sm80); }
    }
    let mut results = Vec::new();
    for arch in arches {
        let kernel = lib.compile(name, arch).unwrap();
        let ptx = kernel.code.as_text().unwrap();
        if name == "signed_dot" {
            for op in ["dp4a.s32.s32", "dp4a.u32.s32"] {
                assert!(ptx.lines().any(|l| l.contains(op) && !l.ends_with(", 0;")), "unfused {op}");
            }
        } else if name == "copy_tiles" {
            for op in ["cp.async.cg.shared.global", "cp.async.ca.shared.global", "cp.async.wait_group 1"] {
                assert!(ptx.contains(op), "missing {op}");
            }
        }
        let module = device.load_ptx(name, &kernel).unwrap_or_else(|e| panic!("{name} {arch:?}: {e}\n{ptx}"));
        let mut args = module.args().buffer("src", input.1).buffer("dst", output.1);
        if let Some(v) = base { args = args.u64("base", v); }
        device.memset_u8(output.1, 0, words*4, null_mut()).unwrap();
        unsafe { module.launch(&args, [groups, 1, 1], null_mut()).unwrap(); }
        let mut bytes = vec![0; words * 4];
        device.download(&mut bytes, output.1, null_mut()).unwrap();
        eprintln!("{name} dispatched on {:?} using {arch:?}", device.arch);
        results.push(bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect());
    }
    results
}

ml_primitive_tests!(suite, dispatch);
