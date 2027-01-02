//! CUDA parity for the spatial ops: the graphs `metal_op_parity` runs through
//! the Metal executor, against the same CPU reference. Built with
//! `--features makepad-ai-cuda/cuda`, as every test of the CUDA executor.
#![cfg(makepad_llama_cuda_kernels)]

mod spatial_cases;

#[test]
fn cuda_im2col_2d_and_upscale_nearest_match_reference() {
    let runtime = makepad_ai_llm::CudaExecRuntime::new().expect("CUDA runtime for op parity");
    spatial_cases::check(|ctx, graph, wanted| {
        let mut outputs = runtime.execute_raw_graph(ctx, graph, wanted, &[], wanted).expect("execute");
        wanted.iter().map(|id| outputs.remove(id).unwrap()).collect()
    });
}
