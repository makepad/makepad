//! Dense prefill GEMM on packed GGUF rows and already-cast activation rows.
use super::{GpuResult, GpuStream, KernelArg, Launch, SplashGpuDevice, SplashKernel};

const SOURCE: &str = include_str!("../../../cuda/kernels/splash/llm_gemm.splash");
const TILED_SOURCE: &str = include_str!("../../../../../os/platforms/x86_64/nv_sass/llm/src/llm_gemm_64.splash");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GemmInput {
    F16,
    Bf16,
    F32,
}

/// One entry and its storage and dispatch contract. Both the native driver
/// and the CUBIN path use the same specification to preload and launch it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GemmLaunchSpec {
    Tile16(GemmInput),
    F16Tile64,
    Bf16Tile64,
}

impl GemmLaunchSpec {
    pub fn kernel(self) -> SplashKernel<'static> {
        let (file, source, entry) = match self {
            Self::Tile16(input) => ("llm_gemm.splash", SOURCE, match input {
                GemmInput::F16 => "llm_gemm_f16",
                GemmInput::Bf16 => "llm_gemm_bf16",
                GemmInput::F32 => "llm_gemm_f32",
            }),
            Self::F16Tile64 => ("llm_gemm_64.splash", TILED_SOURCE, "llm_gemm_f16_64"),
            Self::Bf16Tile64 => ("llm_gemm_64.splash", TILED_SOURCE, "llm_gemm_bf16_64"),
        };
        SplashKernel { file, source, entry, constants: &[] }
    }

    fn element_bytes(self) -> usize {
        if self == Self::Tile16(GemmInput::F32) { 4 } else { 2 }
    }

    /// Full stages only. A partial M, N or K uses the padded 16x16 kernel,
    /// which also supports odd input strides without a vector overread.
    pub fn launch(self, shape: GemmShape) -> Option<Launch> {
        let (tile, threads) = match self {
            Self::Tile16(input) => (16, if input == GemmInput::F32 { 256 } else { 32 }),
            Self::F16Tile64 | Self::Bf16Tile64 => {
                let edge = 64;
                if shape.rows % edge != 0 || shape.tokens % edge != 0 || shape.k % 16 != 0 {
                    return None;
                }
                (edge, 128)
            }
        };
        // CUDA grid Y has 16 bits. Blocks stride over any remaining token tiles.
        let grid = [shape.rows.div_ceil(tile), shape.tokens.div_ceil(tile).min(65535), 1];
        Some(Launch { grid, block: [threads, 1, 1], shared_mem: 0 })
    }
}

/// A device may prefer Splash even when its host has a vendor BLAS installed.
pub fn use_splash_gemm(prefers_splash_gemm: bool, forced: bool, blas_available: impl FnOnce() -> bool) -> bool {
    prefers_splash_gemm || forced || !blas_available()
}

#[derive(Clone, Copy, Debug)]
pub struct GemmShape {
    rows: u32,
    tokens: u32,
    k: u32,
    dst_stride: u32,
}

impl GemmShape {
    /// Each weight row and token row has K packed elements. The output pointer
    /// starts at the active row slab within the first token's output.
    pub fn new(rows: usize, tokens: usize, k: usize, dst_stride: usize) -> GpuResult<Self> {
        if rows == 0 || tokens == 0 || k == 0 || dst_stride < rows {
            return Err(format!("invalid prefill GEMM {rows} rows x {tokens} tokens x {k}, output stride {dst_stride}"));
        }
        let dim = |v| u32::try_from(v).map_err(|_| format!("prefill GEMM dimension {v} exceeds the u32 shader ABI"));
        Ok(Self { rows: dim(rows)?, tokens: dim(tokens)?, k: dim(k)?, dst_stride: dim(dst_stride)? })
    }

    fn launch(self, input: GemmInput) -> Launch {
        GemmLaunchSpec::Tile16(input).launch(self).expect("padded GEMM accepts all shapes")
    }

    fn args<'a, B>(self, w: &'a B, x: &'a B, dst: &'a B, dst_offset: usize, accumulate: bool)
        -> [(&'static str, KernelArg<'a, B>); 8] {
        [
            ("w", KernelArg::Buffer(w, 0)),
            ("x", KernelArg::Buffer(x, 0)),
            ("dst", KernelArg::Buffer(dst, dst_offset)),
            ("rows", KernelArg::U32(self.rows)),
            ("tokens", KernelArg::U32(self.tokens)),
            ("k", KernelArg::U32(self.k)),
            ("dst_stride", KernelArg::U32(self.dst_stride)),
            ("accumulate", KernelArg::U32(u32::from(accumulate))),
        ]
    }
}

/// All kernels are prepared before graph capture. The f16 residual pass
/// adds its f32 accumulator to the result of the high-part GEMM.
pub struct GemmKernels<K> {
    f16: K,
    bf16: K,
    f32: K,
    tiled: Option<[K; 2]>,
}

impl<K> GemmKernels<K> {
    fn build(tiled: bool, mut compile: impl FnMut(SplashKernel<'static>) -> GpuResult<K>) -> GpuResult<Self> {
        Ok(Self {
            f16: compile(GemmLaunchSpec::Tile16(GemmInput::F16).kernel())?,
            bf16: compile(GemmLaunchSpec::Tile16(GemmInput::Bf16).kernel())?,
            f32: compile(GemmLaunchSpec::Tile16(GemmInput::F32).kernel())?,
            tiled: if tiled {
                Some([compile(GemmLaunchSpec::F16Tile64.kernel())?, compile(GemmLaunchSpec::Bf16Tile64.kernel())?])
            } else { None },
        })
    }

    pub fn compile<D: SplashGpuDevice<Kernel = K>>(device: &mut D) -> GpuResult<Self> {
        let caps = device.caps();
        let tiled = caps.prefers_splash_gemm && (caps.sm_major, caps.sm_minor) == (12, 0);
        Self::build(tiled, |kernel| device.compile_splash_ir(kernel))
    }

    /// Select and preload the device's prefill route at initialization.
    pub fn select<D: SplashGpuDevice<Kernel = K>>(device: &mut D, forced: bool,
        blas_available: impl FnOnce() -> bool) -> GpuResult<Option<Self>> {
        if use_splash_gemm(device.caps().prefers_splash_gemm, forced, blas_available) {
            Self::compile(device).map(Some)
        } else {
            Ok(None)
        }
    }

    fn get(&self, input: GemmInput) -> &K {
        match input {
            GemmInput::F16 => &self.f16,
            GemmInput::Bf16 => &self.bf16,
            GemmInput::F32 => &self.f32,
        }
    }

    fn dispatch(&self, input: GemmInput, shape: GemmShape) -> (&K, GemmLaunchSpec, Launch) {
        let candidate = match (&self.tiled, input) {
            (Some([f16, _]), GemmInput::F16) => Some((f16, GemmLaunchSpec::F16Tile64)),
            (Some([_, bf16]), GemmInput::Bf16) => Some((bf16, GemmLaunchSpec::Bf16Tile64)),
            _ => None,
        };
        if let Some((kernel, spec)) = candidate {
            if let Some(launch) = spec.launch(shape) { return (kernel, spec, launch) }
        }
        (self.get(input), GemmLaunchSpec::Tile16(input), shape.launch(input))
    }

    /// The output offset counts bytes, and the leading dimension in `shape` counts f32s.
    pub fn launch<D: GpuStream<Kernel = K>>(&self, device: &mut D, input: GemmInput,
        shape: GemmShape, w: &D::Buffer, x: &D::Buffer, dst: &D::Buffer, dst_offset: usize,
        accumulate: bool) -> GpuResult<()> {
        if dst_offset % 4 != 0 { return Err("misaligned prefill GEMM output".into()) }
        // Compare in elements to avoid overflow even at the largest u32 dimensions.
        let (rows, tokens, k) = (u64::from(shape.rows), u64::from(shape.tokens), u64::from(shape.k));
        let (kernel, spec, launch) = self.dispatch(input, shape);
        let element_bytes = spec.element_bytes();
        if rows * k > (device.buffer_len(w)? / element_bytes) as u64 {
            return Err("prefill GEMM weights exceed buffer".into());
        }
        if tokens * k > (device.buffer_len(x)? / element_bytes) as u64 {
            return Err("prefill GEMM activations exceed buffer".into());
        }
        let output_end = (tokens - 1) * u64::from(shape.dst_stride) + rows;
        let available = device.buffer_len(dst)?.checked_sub(dst_offset);
        if available.is_none_or(|bytes| output_end > (bytes / 4) as u64) {
            return Err("prefill GEMM output exceeds buffer".into());
        }
        device.launch_kernel(kernel, launch, &shape.args(w, x, dst, dst_offset, accumulate))
    }
}

#[cfg(makepad_llama_cuda_kernels)]
pub(crate) mod ptx {
    use super::*;
    use makepad_ai_cuda::{cudaStream_t, ptx_driver::{PtxDevice, PtxModule}, ptx_library::Library};
    use std::{ffi::c_void, sync::Arc};

    use makepad_ai_cuda::{
        cublas_runtime, cublasCreate_v2, cublasDestroy_v2, cublasGemmEx, cublasHandle_t,
        cublasSetStream_v2, cublasSgemm_v2, CUBLAS_COMPUTE_32F, CUBLAS_GEMM_DEFAULT_TENSOR_OP,
        CUBLAS_OP_N, CUBLAS_OP_T, CUBLAS_STATUS_SUCCESS, CUDA_R_16BF, CUDA_R_16F, CUDA_R_32F,
    };

    pub(crate) enum CudaGemm {
        Blas(cublasHandle_t),
        Splash(GemmKernels<Arc<PtxModule>>),
    }

    impl CudaGemm {
        /// # Safety
        /// The given stream must belong to `device` and outlive the BLAS handle.
        pub(crate) unsafe fn new(device: &PtxDevice, stream: cudaStream_t) -> GpuResult<Self> {
            let forced = std::env::var_os("MAKEPAD_LLM_SPLASH_GEMM").as_deref() == Some("1".as_ref());
            let splash = use_splash_gemm(false, forced, || {
                // Select deterministic reductions before the first cuBLAS library load.
                if std::env::var_os("CUBLAS_WORKSPACE_CONFIG").is_none() {
                    std::env::set_var("CUBLAS_WORKSPACE_CONFIG", ":4096:8");
                }
                cublas_runtime().is_ok()
            });
            if splash {
                let mut lib = Library::new(&[("llm_gemm.splash", SOURCE)])?;
                return Ok(Self::Splash(GemmKernels::build(false, |kernel| lib.get(device, kernel.entry))?));
            }
            let mut blas = std::ptr::null_mut();
            // SAFETY: cuBLAS writes the handle. The stream and handle share a context.
            unsafe {
                if cublasCreate_v2(&mut blas) != CUBLAS_STATUS_SUCCESS {
                    return Err("cublas handle creation failed".into());
                }
                if cublasSetStream_v2(blas, stream) != CUBLAS_STATUS_SUCCESS {
                    cublasDestroy_v2(blas);
                    return Err("cublas stream binding failed".into());
                }
            }
            Ok(Self::Blas(blas))
        }

        /// # Safety
        /// Destroy exactly once while the bound stream is still live.
        pub(crate) unsafe fn destroy_blas(&self) {
            if let Self::Blas(blas) = self {
                // SAFETY: `new` created the handle and the executor still owns the stream.
                unsafe { cublasDestroy_v2(*blas); }
            }
        }

        /// # Safety
        /// The matrices and stream must belong to this context. Each matrix must
        /// cover its dimensions and remain live until the stream completes.
        pub(crate) unsafe fn run(&self, stream: cudaStream_t, input: GemmInput, rows: usize,
            tokens: usize, k: usize, dst_stride: usize, w: *const c_void, x: *const c_void,
            dst: *mut c_void, accumulate: bool) -> GpuResult<()> {
            let blas = match self {
                Self::Blas(blas) => *blas,
                Self::Splash(kernels) => {
                    let shape = GemmShape::new(rows, tokens, k, dst_stride)?;
                    // SAFETY: both GEMM routes use the same matrix extents and stream.
                    return unsafe { kernels.launch_ptx(stream, input, shape, w, x, dst, accumulate) };
                }
            };
            let dim = |v| i32::try_from(v).map_err(|_| format!("cuBLAS GEMM dimension {v} exceeds i32"));
            let (m, n, k, ldc) = (dim(rows)?, dim(tokens)?, dim(k)?, dim(dst_stride)?);
            let beta = if accumulate { 1.0f32 } else { 0.0 };
            let alpha = 1.0f32;
            // SAFETY: the GGUF rows map to AᵀB in the column-major BLAS interface.
            let status = unsafe {
                if input == GemmInput::F32 {
                    cublasSgemm_v2(blas, CUBLAS_OP_T, CUBLAS_OP_N, m, n, k,
                        &alpha, w.cast(), k, x.cast(), k, &beta, dst.cast(), ldc)
                } else {
                    let ty = if input == GemmInput::Bf16 { CUDA_R_16BF } else { CUDA_R_16F };
                    cublasGemmEx(blas, CUBLAS_OP_T, CUBLAS_OP_N, m, n, k,
                        (&alpha as *const f32).cast(), w, ty, k, x, ty, k,
                        (&beta as *const f32).cast(), dst, CUDA_R_32F, ldc, CUBLAS_COMPUTE_32F,
                        CUBLAS_GEMM_DEFAULT_TENSOR_OP)
                }
            };
            if status != CUBLAS_STATUS_SUCCESS { return Err(format!("cublas {input:?} GEMM failed: {status}")) }
            Ok(())
        }
    }

    impl GemmKernels<Arc<PtxModule>> {
        /// # Safety
        /// The matrices and stream must belong to this context. Each matrix must
        /// cover its dimensions and remain live until the stream completes.
        pub(crate) unsafe fn launch_ptx(&self, stream: cudaStream_t, input: GemmInput, shape: GemmShape,
            w: *const c_void, x: *const c_void, dst: *mut c_void, accumulate: bool) -> GpuResult<()> {
            let (w, x, dst) = (w as u64, x as u64, dst as u64);
            // SAFETY: the caller supplies the device addresses and the matching stream.
            unsafe { super::super::cuda_ptx::launch_ptx(self.get(input), stream, shape.launch(input),
                &shape.args(&w, &x, &dst, 0, accumulate)) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefill_route_probes_blas_only_when_needed() {
        assert!(!use_splash_gemm(false, false, || true));
        assert!(use_splash_gemm(false, false, || false));
        assert!(use_splash_gemm(true, false, || panic!("bare-metal cuBLAS probe")));
        assert!(use_splash_gemm(false, true, || panic!("forced Splash cuBLAS probe")));
    }

    #[test]
    fn prefill_dispatch_keeps_full_stages_and_padded_entries_paired_with_their_grids() {
        let full = GemmShape::new(192, 128, 80, 197).unwrap();
        let small = GemmKernels::build(false, |kernel| Ok(kernel.entry)).unwrap();
        let native = GemmKernels::build(true, |kernel| Ok(kernel.entry)).unwrap();
        for (input, entry) in [(GemmInput::F16, "llm_gemm_f16_64"), (GemmInput::Bf16, "llm_gemm_bf16_64")] {
            let (kernel, spec, launch) = native.dispatch(input, full);
            assert_eq!(*kernel, entry);
            assert_eq!(spec.kernel().entry, entry);
            assert_eq!(launch, Launch { block: [128, 1, 1], grid: [3, 2, 1], shared_mem: 0 });
            let tall = GemmShape::new(64, 65536 * 64, 16, 64).unwrap();
            assert_eq!(native.dispatch(input, tall).2.grid, [1, 65535, 1]);
            assert_eq!(small.dispatch(input, full).2, full.launch(input));
            for (m, n, k) in [(1, 1, 1), (65, 64, 16), (64, 63, 16), (64, 64, 31), (99, 73, 117)] {
                let shape = GemmShape::new(m, n, k, m + 3).unwrap();
                let (kernel, fallback, launch) = native.dispatch(input, shape);
                assert_eq!(fallback, GemmLaunchSpec::Tile16(input));
                assert_eq!(*kernel, fallback.kernel().entry);
                assert_eq!(launch, shape.launch(input));
                assert_eq!(spec.launch(shape), None);
            }
        }
        assert_eq!(native.dispatch(GemmInput::F32, full).2, full.launch(GemmInput::F32));
    }

    #[test]
    fn prefill_grid_and_strides_cover_partial_tiles() {
        let shape = GemmShape::new(19, 35, 29, 23).unwrap();
        for input in [GemmInput::F32, GemmInput::F16, GemmInput::Bf16] {
            let launch = shape.launch(input);
            assert_eq!(launch.grid, [2, 3, 1]);
            assert_eq!(launch.block[0], if input == GemmInput::F32 { 256 } else { 32 });
            let args = shape.args(&1, &2, &3, 8, true);
            assert!(matches!(args[2], ("dst", KernelArg::Buffer(&3, 8))));
            assert!(matches!(args[3], ("rows", KernelArg::U32(19))));
            assert!(matches!(args[4], ("tokens", KernelArg::U32(35))));
            assert!(matches!(args[5], ("k", KernelArg::U32(29))));
            assert!(matches!(args[6], ("dst_stride", KernelArg::U32(23))));
            assert!(matches!(args[7], ("accumulate", KernelArg::U32(1))));
        }
        let tall = GemmShape::new(1, 65535 * 16 + 17, 1, 1).unwrap();
        assert_eq!(tall.launch(GemmInput::F16).grid, [1, 65535, 1]);
        assert!(GemmShape::new(19, 1, 1, 18).is_err());
    }

    #[test]
    fn prefill_padded_tile_product_matches_packed_dot_products() {
        // Small integer entries are exactly representable in all three input formats.
        for (rows, tokens, k, stride) in [(1, 1, 1, 4), (19, 35, 29, 23), (32, 16, 16, 36)] {
            let shape = GemmShape::new(rows, tokens, k, stride).unwrap();
            let [gx, gy, _] = shape.launch(GemmInput::Bf16).grid;
            let w: Vec<f32> = (0..rows * k).map(|i| (i % 7) as f32 - 3.0).collect();
            let x: Vec<f32> = (0..tokens * k).map(|i| (i % 5) as f32 - 2.0).collect();
            let row_offset = 2;
            let mut out = vec![99.0; tokens * stride];
            let mut reference = out.clone();
            for token in 0..tokens {
                for row in 0..rows {
                    reference[token * stride + row_offset + row] =
                        (0..k).map(|d| x[token * k + d] * w[row * k + d]).sum();
                }
            }
            for by in 0..gy as usize {
                for bx in 0..gx as usize {
                    let mut tile = [[0.0; 16]; 16];
                    for k0 in (0..k).step_by(16) {
                        let mut wt = [[0.0; 16]; 16];
                        let mut xt = [[0.0; 16]; 16];
                        for r in 0..16 {
                            for d in 0..16 {
                                if bx * 16 + r < rows && k0 + d < k {
                                    wt[r][d] = w[(bx * 16 + r) * k + k0 + d];
                                }
                                if by * 16 + r < tokens && k0 + d < k {
                                    xt[r][d] = x[(by * 16 + r) * k + k0 + d];
                                }
                            }
                        }
                        for t in 0..16 {
                            for r in 0..16 {
                                tile[t][r] += (0..16).map(|d| xt[t][d] * wt[r][d]).sum::<f32>();
                            }
                        }
                    }
                    for t in 0..16 {
                        for r in 0..16 {
                            let (token, row) = (by * 16 + t, bx * 16 + r);
                            if token < tokens && row < rows { out[token * stride + row_offset + row] = tile[t][r]; }
                        }
                    }
                }
            }
            assert_eq!(out, reference);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn prefill_splash_lowering_preserves_input_precision_and_abi() {
        let mut lib = makepad_ai_cuda::ptx_library::Library::new(&[("llm_gemm.splash", SOURCE)]).unwrap();
        for (input, op) in [
            (GemmInput::F16, "mma.sync.aligned.m16n8k16.row.col.f32.f16.f16.f32"),
            (GemmInput::Bf16, "mma.sync.aligned.m16n8k16.row.col.f32.bf16.bf16.f32"),
            (GemmInput::F32, "fma.rn.f32"),
        ] {
            let kernel = lib.compile(GemmLaunchSpec::Tile16(input).kernel().entry, Default::default()).unwrap();
            let shape = GemmShape::new(19, 35, 29, 23).unwrap();
            assert_eq!(kernel.layout.workgroup, shape.launch(input).block);
            assert_eq!(kernel.layout.slots.len(), shape.args(&0, &0, &0, 0, false).len());
            assert!(kernel.code.as_text().unwrap().contains(op), "{input:?} requires {op}");
        }
    }
}
