#![cfg(target_os = "linux")]
#[path = "../../../../platform/script/tests/coopmat_metal.rs"]
pub mod suite;

use makepad_ai_vulkan::{Device, BufferKind};
use makepad_script::shader_ir_compute::*;
use makepad_script::makepad_shader::{shader_ir_spirv::spirv_val_env, spirv::*};
use makepad_script::*;

fn run(name: &str, body: &str, src: &[u32], words: usize, groups: u32, flags: u32) -> Vec<u32> {
    let device = Device::shared().unwrap();
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let source = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{body}");
    let obj = vm.eval(ScriptMod::new("", "", name,0,0,&source,&[])).as_object().unwrap();
    let opts = ComputeCompileOptions { target: ComputeTarget::Spirv, spirv_flags: flags, ..Default::default() };
    let compiled = compile_compute_kernel_with_result(&mut vm,obj,opts).view().to_kernel()
        .unwrap_or_else(|e| panic!("{name} flags={flags}: {e}"));
    assert!(vm.take_errors().is_empty());
    let code = compiled.code.as_spirv().unwrap();
    let env = if flags == 0 {"vulkan1.3"} else {"vulkan1.2"};
    spirv_val_env(code,env).unwrap_or_else(|e| panic!("{name} flags={flags}: {e}"));
    let mut insts = &code[5..];
    let mut native = false;
    while !insts.is_empty() {
        let n = (insts[0] >> 16) as usize;
        assert!(n > 0 && n <= insts.len());
        if insts[0] & 65535 == OP_CAPABILITY {
            if insts[1] == CAP_COOPERATIVE_MATRIX_KHR {native = true;}
            if flags != 0 {assert!(!matches!(insts[1], CAP_COOPERATIVE_MATRIX_KHR | CAP_VULKAN_MEMORY_MODEL | CAP_ATOMIC_FLOAT32_ADD_EXT));}
        }
        insts = &insts[n..];
    }
    assert_eq!(native, flags == 0);
    let input = device.buffer((4*src.len()) as u64,BufferKind::Device).unwrap();
    let output = device.buffer((4*words) as u64,BufferKind::Device).unwrap();
    let packed: Vec<_> = src.iter().flat_map(|w| w.to_le_bytes()).collect();
    device.upload(&input,0,&packed).unwrap();
    device.upload(&output,0,&vec![0;4*words]).unwrap();
    let kernel = device.kernel(name,&compiled,Some(32)).unwrap();
    let args = kernel.args().buffer("src",input.address).buffer("dst",output.address);
    let mut stream = device.stream(2).unwrap();
    stream.begin().unwrap();
    stream.dispatch(&args,[groups,1,1]);
    stream.submit_wait().unwrap();
    device.download(&output,0,4*words).unwrap().chunks_exact(4).map(|p| u32::from_le_bytes(p.try_into().unwrap())).collect()
}

fn native(n: &str,b: &str,s: &[u32],w: usize,g: u32) -> Vec<u32> {run(n,b,s,w,g,0)}
fn fallback(n: &str,b: &str,s: &[u32],w: usize,g: u32) -> Vec<u32> {run(n,b,s,w,g,SPIRV_EMULATE_COOPMAT)}

fn paths(require_bf16: bool) -> Vec<(&'static str, suite::Dispatch)> {
    let device = Device::shared().unwrap();
    let mut paths = vec![("Vulkan fallback", fallback as suite::Dispatch)];
    if device.features.cooperative_matrix && (!require_bf16 || device.features.shader_bfloat16_coopmat) {
        paths.push(("Vulkan native", native));
    } else {
        eprintln!("Skipping native Vulkan cooperative matrix test (cooperative_matrix={}, bf16={}, requires_bf16={require_bf16})",
            device.features.cooperative_matrix, device.features.shader_bfloat16_coopmat);
    }
    paths
}

#[test]
fn coopmat_f16_f32_gemm_exact() { suite::gemm("f16", &paths(false)); }
#[test]
fn coopmat_bf16_f32_gemm_exact() { suite::gemm("bf16", &paths(true)); }
#[test]
fn coopmat_tile_accumulate_and_epilogue() { for (_, f) in paths(false) { suite::epilogue(f); } }
#[test]
fn coopmat_fa2_register_resident() { for (_, f) in paths(false) { suite::attention(f); } }
#[test]
fn coopmat_i8_and_u8() { for (_, f) in paths(false) { for s in ["i8","u8"] { suite::byte_gemm(s,f); } } }
#[test]
fn slice2_f32_atomic_fallback_live() {
    let body = r#"{
        workgroup_size: 128
        src: shader.buffer(f32)
        dst: shader.buffer_rw(f32)
        sum: shader.workgroup(f32, 1)
        main: fn() {
            if local_index() == 0 { self.sum[0] = 0.0 }
            barrier()
            atomic_add(self.sum[0], self.src[0])
            barrier()
            if local_index() == 0 { atomic_add(self.dst[0], self.sum[0]) }
        }
    }"#;
    let flags = SPIRV_EMULATE_F32_ATOMIC_BUFFER | SPIRV_EMULATE_F32_ATOMIC_SHARED;
    assert_eq!(run("atomic_reduction",body,&[0.5f32.to_bits()],1,64,flags),[4096.0f32.to_bits()]);
}
