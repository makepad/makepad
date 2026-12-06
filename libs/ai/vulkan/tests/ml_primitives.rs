//! Validate the emitted module and compare Linux Vulkan compute readbacks.
#![cfg(target_os = "linux")]
#[path = "../../../../platform/script/tests/ml_primitives.rs"]
pub mod suite;

use makepad_ai_vulkan::{BufferKind, Device, Library};
use std::io::Write;
use std::process::{Command, Stdio};

fn validate(name: &str, words: &[u32]) {
    let result = Command::new("spirv-val").args(["--target-env", "vulkan1.2", "-"])
        .stdin(Stdio::piped()).stderr(Stdio::piped()).spawn();
    match result {
        Ok(mut child) => {
            let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            child.stdin.take().unwrap().write_all(&bytes).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "spirv-val {name}: {}", String::from_utf8_lossy(&out.stderr));
            eprintln!("{name}: spirv-val --target-env vulkan1.2 passed");
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("{name}: spirv-val unavailable"),
        Err(e) => panic!("spirv-val: {e}"),
    }
}

fn dispatch(name: &str, body: &str, src: &[u32], words: usize, groups: u32, base: Option<u64>) -> Vec<Vec<u32>> {
    let source = format!("{{ {name}: {body} }}");
    let mut lib = Library::new(&[(name, &source)]).unwrap();
    let compiled = lib.compile(name).unwrap();
    validate(name, compiled.code.as_spirv().unwrap());
    let device = Device::shared().unwrap();
    let input = device.buffer((src.len()*4) as u64, BufferKind::Device).unwrap();
    let output = device.buffer((words*4) as u64, BufferKind::Device).unwrap();
    let bytes: Vec<_> = src.iter().flat_map(|w| w.to_le_bytes()).collect();
    device.upload(&input, 0, &bytes).unwrap();
    device.upload(&output, 0, &vec![0; words*4]).unwrap();
    let kernel = device.kernel(name, &compiled, None).unwrap();
    let mut args = kernel.args().buffer("src", input.address).buffer("dst", output.address);
    if let Some(v) = base { args = args.u64("base", v); }
    let mut stream = device.stream(2).unwrap();
    stream.begin().unwrap();
    stream.dispatch(&args, [groups,1,1]);
    stream.submit_wait().unwrap();
    let bytes = device.download(&output, 0, words*4).unwrap();
    vec![bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()]
}

ml_primitive_tests!(suite, dispatch);
