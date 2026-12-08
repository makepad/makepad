use std::env;

// Whether `cuda_exec/real.rs` compiles at all.
//
// The dispatcher calls the CUDA entry points and kernels of makepad-ai-cuda and
// cuBLAS, and whether a build has them is makepad-ai-cuda's answer alone: its
// build script decides it (its `cuda` feature, the target OS,
// MAKEPAD_GGML_NO_CUDA) and emits no link line, since the driver and cuBLAS
// load at run time. Cargo hands that answer to us, a direct dependent, through the
// `links = "makepad_ai_cuda"` handshake as DEP_MAKEPAD_AI_CUDA_KERNELS.
// libs/ai/metal, libs/ai/models/common and libs/ai/models/speech gate on
// exactly this.
//
// This script must not answer the question itself. Two build scripts that
// answer the same question separately agree only by luck: when this one said
// yes and makepad-ai-cuda had built without CUDA, real.rs compiled and the
// link failed on `cudaFree`.
fn main() {
    println!("cargo:rustc-check-cfg=cfg(makepad_llama_cuda_kernels)");
    // makepad-ai-cuda is a Linux/Windows-only dependency, so the handshake
    // below cannot arrive elsewhere; the explicit check keeps the cfg's
    // meaning ("this build has CUDA") readable without that knowledge.
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "linux" && target_os != "windows" {
        return;
    }
    if env::var("DEP_MAKEPAD_AI_CUDA_KERNELS").as_deref() != Ok("1") {
        return;
    }
    println!("cargo:rustc-cfg=makepad_llama_cuda_kernels");
}
