//! Run a release build with --features cuda, once with MAKEPAD_CUDA_NATIVE_MMA=0
//! and once with =1. Device events span activation packing through final output.
#[cfg(makepad_ai_cuda_kernels)]
fn main() -> Result<(), String> {
    use makepad_ai_cuda::*;
    use makepad_ai_loader::{quant::*, WeightOwner};

    for (ty, m, n, k) in [(GGML_TYPE_F8_E4M3,256,4096,4096), (GGML_TYPE_H3_NVFP4_PAIRS,128,28672,5376)] {
        let owner = WeightOwner::new("quant-linear-bench");
        let input = gpu_upload(&vec![1.0; m*k], m, k)?;
        let bytes = if ty == GGML_TYPE_F8_E4M3 {
            vec![0x38;n*k]
        } else {
            h3_nvfp4_pairs_pack(n,k,1.0,&vec![0x38;n*k/16],&vec![0x22;n*k/2],None).unwrap()
        };
        let parts = [GpuLinearPart { n, bt_ggml_type: ty, cache_key: "projection", bytes: &bytes }];
        let run = || gpu_linear_nt_cached(&input,&owner,&parts,&[]);
        let warm = run()?;
        gpu_synchronize()?;
        let native = splash_quant::NativeLinear::select(ty,m,k,n)?.is_some();
        if native_mma_enabled() && !native {
            eprintln!("type {ty} unsupported on this target");
            continue;
        }
        let value = gpu_download(&warm)?[0];
        assert!((value / k as f32 - 1.0).abs() < 0.1);
        drop(warm);
        // From an empty pool exactly the output and one temporary are
        // allocated together. BF16 staging lives separately on the backend.
        gpu_pool_clear();
        gpu_perf_stats(true);
        let y = run()?;
        gpu_synchronize()?;
        let stats = gpu_perf_stats(false);
        assert_eq!(stats.pool_fresh_alloc_count, 2);
        assert_eq!(stats.weight_stream_count, 0);
        let scratch = stats.pool_fresh_alloc_bytes as usize - gpu_pool_alloc_bytes(4*m*n);
        let staging = if native { 0 } else { 2*m*k };
        drop(y);
        let mut spans = Vec::new();
        for _ in 0..9 {
            let (_, profile) = gpu_profile_kernels(1, run)?;
            spans.push(profile.span_microseconds);
        }
        spans.sort_by(f64::total_cmp);
        let us = spans[spans.len()/2];
        let tflops = 2.0*(m*n*k) as f64 / (us*1e6);
        println!("type={ty} native={native} M={m} N={n} K={k} median={us:.2}us {tflops:.2} TFLOP/s pool_scratch={scratch} staging={staging} first_result={value}");
        gpu_weight_cache_evict_owner(&owner)?;
        gpu_runtime_trim()?;
    }
    Ok(())
}

#[cfg(not(makepad_ai_cuda_kernels))]
fn main() {
    eprintln!("quant_linear requires --features cuda on a CUDA host");
}
