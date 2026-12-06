// Whether this build has CUDA: the single authority for this crate and its dependents.
//
// Nothing is compiled, looked for or linked here. The kernels are Splash sources compiled
// to PTX when a device loads them, and the driver, cuBLAS and cuDNN are loaded at run
// time (`src/dynlib.rs`), so a CUDA build needs no CUDA file on the machine that builds
// it. The answer is yes with this crate's `cuda` feature (which only the AI Hub enables),
// on Linux or Windows, unless MAKEPAD_GGML_NO_CUDA says no: a standalone app build then
// gets the stubs of `src/link_gate.rs` and reads no CUDA at run time either.
//
// Because this crate sets `links = "makepad_ai_cuda"`, the answer travels to its immediate
// dependents as `DEP_MAKEPAD_AI_CUDA_KERNELS` (=1). They gate their CUDA code on exactly
// that and MUST NOT answer the question themselves.
fn main() {
    println!("cargo:rustc-check-cfg=cfg(makepad_ai_cuda_kernels)");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var_os("CARGO_FEATURE_CUDA").is_none() {
        return;
    }
    println!("cargo:rerun-if-env-changed=MAKEPAD_GGML_NO_CUDA");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let no_cuda = std::env::var("MAKEPAD_GGML_NO_CUDA")
        .is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    if (target_os == "linux" || target_os == "windows") && !no_cuda {
        println!("cargo:rustc-cfg=makepad_ai_cuda_kernels");
        println!("cargo:kernels=1");
    }
}
