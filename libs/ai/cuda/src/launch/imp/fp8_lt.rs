//! Thread-local cuBLASLt plans for the dense backend's single ordered stream.
//! Shapes warm on the ordinary eager step before graph capture. During capture a
//! cold shape uses the reference path, never a heuristic that might load code.
use super::*;
use std::collections::hash_map::Entry;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    device: i32,
    context: crate::ptx_driver::CUcontext,
    generation: u64,
    handle: crate::cublasLtHandle_t,
    stream: cudaStream_t,
}

impl Scope {
    fn current(backend: &CudaDenseLinearBackend) -> Result<Self, String> {
        let api = crate::ptx_driver::DriverApi::load()?;
        let mut context = std::ptr::null_mut();
        // SAFETY: prepare_device selected the dense stream's primary context.
        gpu_check(unsafe { (api.ctx_get_current)(&mut context) })?;
        Ok(Self {
            device: backend.device, context, generation: crate::ptx_driver::reset_generation(),
            handle: backend.blas_lt, stream: backend.stream,
        })
    }
}

/// Specialization fixes all layouts to column-major, A^T B with E4M3 inputs
/// (lda = ldb = k), C and D aliased, FP32 accumulation and scalar FP32 device
/// scales on A and B. Default epilogue, no bias. Bias runs once after all parts.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(super) struct Shape {
    pub m: usize,
    pub k: usize,
    pub n: usize,
    pub ldc: usize,
    pub out_type: crate::cudaDataType,
}

#[derive(Clone, Copy)]
pub(super) struct Operands {
    pub weight: *const c_void,
    pub input: *const c_void,
    pub scales: [*const c_void; 2],
    pub out: *mut c_void,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct Key {
    shape: Shape,
    // A, B, C/D (already offset to this projection), scale A, scale B.
    alignment: [u32; 5],
    workspace_bytes: usize,
}

impl Key {
    fn new(shape: Shape, op: Operands, workspace_bytes: usize) -> Self {
        let [a, b] = op.scales;
        let alignment = [op.weight, op.input, op.out.cast_const(), a, b]
            .map(crate::cublas_lt_pointer_alignment);
        Self { shape, alignment, workspace_bytes }
    }
}

struct Layout(crate::cublasLtMatrixLayout_t);
impl Drop for Layout {
    fn drop(&mut self) {
        let _ = crate::cublas_lt_matrix_layout_destroy(self.0);
    }
}

struct Operation(crate::cublasLtMatmulDesc_t);
impl Drop for Operation {
    fn drop(&mut self) {
        let _ = crate::cublas_lt_matmul_desc_destroy(self.0);
    }
}

impl Operation {
    fn bind(&mut self, scales: [*const c_void; 2]) -> Result<(), crate::CublasError> {
        crate::cublas_lt_matmul_desc_set_attribute(self.0, crate::CUBLASLT_MATMUL_DESC_A_SCALE_POINTER, &scales[0])?;
        crate::cublas_lt_matmul_desc_set_attribute(self.0, crate::CUBLASLT_MATMUL_DESC_B_SCALE_POINTER, &scales[1])
    }
}

struct Preference(crate::cublasLtMatmulPreference_t);
impl Drop for Preference {
    fn drop(&mut self) {
        let _ = crate::cublas_lt_matmul_preference_destroy(self.0);
    }
}

struct Descriptors {
    operation: Operation,
    a: Layout,
    b: Layout,
    d: Layout,
}

impl Descriptors {
    fn create(key: &Key, scales: [*const c_void; 2]) -> Result<(Self, Preference), crate::CublasError> {
        let Shape { m, k, n, ldc, out_type } = key.shape;
        let mut operation = Operation(crate::cublas_lt_matmul_desc_create(crate::CUBLAS_COMPUTE_32F, crate::CUDA_R_32F)?);
        crate::cublas_lt_matmul_desc_set_attribute(operation.0, crate::CUBLASLT_MATMUL_DESC_TRANSA, &crate::CUBLAS_OP_T)?;
        crate::cublas_lt_matmul_desc_set_attribute(operation.0, crate::CUBLASLT_MATMUL_DESC_TRANSB, &crate::CUBLAS_OP_N)?;
        operation.bind(scales)?;
        let a = Layout(crate::cublas_lt_matrix_layout_create(crate::CUDA_R_8F_E4M3, k as u64, n as u64, k as i64)?);
        let b = Layout(crate::cublas_lt_matrix_layout_create(crate::CUDA_R_8F_E4M3, k as u64, m as u64, k as i64)?);
        let d = Layout(crate::cublas_lt_matrix_layout_create(out_type, n as u64, m as u64, ldc as i64)?);
        let pref = Preference(crate::cublas_lt_matmul_preference_create()?);
        crate::cublas_lt_matmul_preference_set_attribute(pref.0, crate::CUBLASLT_MATMUL_PREF_MAX_WORKSPACE_BYTES, &key.workspace_bytes)?;
        for (attr, alignment) in [
            (crate::CUBLASLT_MATMUL_PREF_MIN_ALIGNMENT_A_BYTES, key.alignment[0]),
            (crate::CUBLASLT_MATMUL_PREF_MIN_ALIGNMENT_B_BYTES, key.alignment[1]),
            (crate::CUBLASLT_MATMUL_PREF_MIN_ALIGNMENT_C_BYTES, key.alignment[2]),
            (crate::CUBLASLT_MATMUL_PREF_MIN_ALIGNMENT_D_BYTES, key.alignment[2]),
        ] {
            crate::cublas_lt_matmul_preference_set_attribute(pref.0, attr, &alignment)?;
        }
        Ok((Self { operation, a, b, d }, pref))
    }

    fn select(&self, handle: crate::cublasLtHandle_t, pref: &Preference, budget: usize)
        -> Result<Option<crate::cublasLtMatmulAlgo_t>, crate::CublasError>
    {
        let result = crate::cublas_lt_matmul_algo_get_heuristic(
            handle, self.operation.0, self.a.0, self.b.0, self.d.0, self.d.0, pref.0,
        )?;
        Ok(eligible(result, budget))
    }
}

fn eligible(result: Option<crate::cublasLtMatmulHeuristicResult_t>, budget: usize) -> Option<crate::cublasLtMatmulAlgo_t> {
    result.filter(|h| h.state == crate::CUBLAS_STATUS_SUCCESS && h.workspace_size <= budget).map(|h| h.algo)
}

struct Plan {
    descriptors: Descriptors,
    algorithm: crate::cublasLtMatmulAlgo_t,
}

#[derive(Default)]
pub(super) struct Cache {
    scope: Option<Scope>,
    plans: HashMap<Key, Option<Plan>>,
}

impl Cache {
    pub(super) fn clear(&mut self) {
        self.plans.clear();
        self.scope = None;
    }

    fn prepare(&mut self, scope: Scope, key: Key, scales: [*const c_void; 2], capturing: bool)
        -> Result<Option<&Plan>, crate::CublasError>
    {
        if self.scope != Some(scope) {
            self.plans.clear();
            self.scope = Some(scope);
        }
        match self.plans.entry(key) {
            Entry::Occupied(entry) => {
                let Some(plan) = entry.into_mut() else { return Ok(None) };
                // The backend owns both the operation and stream. cuBLASLt
                // consumes descriptor attributes at submission, including capture.
                plan.descriptors.operation.bind(scales)?;
                Ok(Some(plan))
            }
            Entry::Vacant(_) if capturing => Ok(None),
            Entry::Vacant(entry) => {
                let (descriptors, pref) = Descriptors::create(&key, scales)?;
                let algorithm = descriptors.select(scope.handle, &pref, key.workspace_bytes)?;
                Ok(entry.insert(algorithm.map(|algorithm| Plan { descriptors, algorithm })).as_ref())
            }
        }
    }
}

/// Returns false when no eligible plan exists. A refused launch is retried
/// only for an unsupported operation, never after an execution failure.
pub(super) fn try_matmul(backend: &mut CudaDenseLinearBackend, shape: Shape, op: Operands,
    workspace: &DeviceBuffer) -> Result<bool, String>
{
    let scope = Scope::current(backend)?;
    // Pool best-fit can return a larger allocation. Keep the requested budget
    // stable so capture selects the same key even when the pool has changed.
    let key = Key::new(shape, op, workspace.size_bytes.min(FP8_LINEAR_WORKSPACE));
    let run = (|| -> Result<bool, crate::CublasError> {
        let Some(plan) = backend.fp8_lt.prepare(scope, key, op.scales, GPU_GRAPH_CAPTURING.get())? else {
            return Ok(false);
        };
        let d = &plan.descriptors;
        let (alpha, beta) = (1.0f32, 0.0f32);
        // SAFETY: layouts describe the validated matrix spans. C and D
        // alias, beta is zero, and this stream owns the workspace.
        unsafe { crate::cublas_lt_matmul(
            scope.handle, d.operation.0, (&alpha as *const f32).cast(), op.weight, d.a.0,
            op.input, d.b.0, (&beta as *const f32).cast(), op.out, d.d.0, op.out, d.d.0,
            &plan.algorithm, workspace.ptr.as_ptr(), key.workspace_bytes, scope.stream,
        ) }?;
        Ok(true)
    })();
    match run {
        // CUBLAS_STATUS_ARCH_MISMATCH, CUBLAS_STATUS_NOT_SUPPORTED.
        Err(err) if matches!(err.code(), 8 | 15) => {
            backend.fp8_lt.plans.insert(key, None);
            Ok(false)
        }
        Err(err) => Err(format!("FP8 Lt {shape:?}: {err}")),
        Ok(ran) => Ok(ran),
    }
}

// Reuse the same quantized operands when Lt declines a dynamic shape. E4M3
// expands exactly to BF16. Apply both dequant scales after the F32 sum, before
// any output narrowing, and touch only this part's columns.
pub(super) fn reference(backend: &CudaDenseLinearBackend, shape: Shape, op: Operands) -> Result<(), String> {
    let Shape { m, k, n, ldc, out_type } = shape;
    let count = |r: usize, c: usize| r.checked_mul(c).and_then(|v| u32::try_from(v).ok())
        .ok_or("FP8 reference operand exceeds u32");
    let (a_len, b_len, d_len) = (count(n, k)?, count(m, k)?, count(m, n)?);
    let a = GpuBf16Buf::from_pool(n, k)?;
    let b = GpuBf16Buf::from_pool(m, k)?;
    let d = GpuTensor::from_pool(m, n)?;
    let stream = backend.stream;
    // SAFETY: each operand and the compact output has its full checked
    // extent. Every conversion, GEMM and final copy is on the same stream.
    unsafe {
        let (a_ptr, b_ptr, d_ptr) = (a.device_ptr_u16()?.cast(), b.device_ptr_u16()?.cast(), d.device_ptr()?);
        gpu_check(crate::splash_quant::dequant_f8_e4m3_bf16(op.weight, a_ptr, a_len, stream))?;
        gpu_check(crate::splash_quant::dequant_f8_e4m3_bf16(op.input, b_ptr, b_len, stream))?;
        crate::cublas_gemm_ex(backend.blas, crate::CUBLAS_OP_T, crate::CUBLAS_OP_N,
            n as i32, m as i32, k as i32, &1.0, a_ptr, crate::CUDA_R_16BF, k as i32,
            b_ptr, crate::CUDA_R_16BF, k as i32, &0.0, d_ptr.cast(), crate::CUDA_R_32F,
            n as i32, crate::CUBLAS_COMPUTE_32F, crate::CUBLAS_GEMM_DEFAULT_TENSOR_OP,
        ).map_err(|e| format!("FP8 reference GEMM: {e}"))?;
        for scale in op.scales {
            gpu_check(crate::splash_ops::scale_f32_inplace_device_f32_index(d_ptr, scale.cast(), 0, d_len, stream))?;
        }
        match out_type {
            crate::CUDA_R_16BF if ldc == n =>
                gpu_check(crate::splash_diff_core::f32_to_bf16_rn(d_ptr, op.out.cast(), d_len, stream)),
            crate::CUDA_R_32F => gpu_check(crate::splash_diff_core::copy_submatrix_f32(
                d_ptr, op.out.cast(), n as u32, ldc as u32, m as u32, n as u32, stream,
            )),
            _ => Err("invalid FP8 reference output".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eligibility_and_capture_misses() {
        let shape = Shape { m: 32, k: 64, n: 64, ldc: 128, out_type: crate::CUDA_R_32F };
        let op = Operands {
            weight: 0x1000usize as _, input: 0x2000usize as _, out: 0x3000usize as _,
            scales: [0x4000usize as _, 0x5000usize as _],
        };
        let key = Key::new(shape, op, 1024);
        for changed in [
            Shape { m: 31, ..shape }, Shape { k: 32, ..shape }, Shape { n: 32, ..shape },
            Shape { ldc: 64, ..shape }, Shape { out_type: crate::CUDA_R_16BF, ..shape },
        ] {
            assert_ne!(key, Key::new(changed, op, 1024));
        }
        assert_ne!(key, Key::new(shape, op, 512));
        let sliced = Operands { out: 0x3040usize as _, ..op };
        assert_eq!(Key::new(shape, sliced, 1024).alignment, [256, 256, 64, 256, 256]);
        assert_eq!(key, Key::new(shape, Operands { out: 0x3100usize as _, ..op }, 1024));
        for position in 0..5 {
            let mut other = op;
            match position {
                0 => other.weight = 0x1010usize as _,
                1 => other.input = 0x2010usize as _,
                2 => other.out = sliced.out,
                i => other.scales[i-3] = 0x4004usize as _,
            }
            assert_ne!(key, Key::new(shape, other, 1024));
        }
        let mut h = crate::cublasLtMatmulHeuristicResult_t { workspace_size: 1024, ..Default::default() };
        assert!(eligible(None, 1024).is_none());
        assert!(eligible(Some(h), 1024).is_some());
        assert!(eligible(Some(h), 1023).is_none());
        h.state = 15;
        assert!(eligible(Some(h), 1024).is_none());

        // No driver calls, even when scope changes during a capture.
        let scope = Scope { device: 0, context: 1usize as _, generation: 1, handle: 2usize as _, stream: 3usize as _ };
        for changed in [
            Scope { device: 1, ..scope }, Scope { context: 4usize as _, ..scope },
            Scope { generation: 2, ..scope }, Scope { handle: 5usize as _, ..scope },
            Scope { stream: 6usize as _, ..scope },
        ] {
            let mut cache = Cache { scope: Some(scope), plans: HashMap::from([(key, None)]) };
            assert!(cache.prepare(changed, key, op.scales, true).unwrap().is_none());
            assert!(cache.plans.is_empty());
        }
    }

    #[test]
    fn dynamic_parts_rebind_scales_and_replay_after_eviction() -> Result<(), String> {
        let (m, k, n) = (32, 64, 64);
        let owner = WeightOwner::new("fp8-graph");
        let (a, b) = (owner.key("a"), owner.key("b"));
        let precision = GpuLinearPrecision::Fp8F32;
        for (key, value) in [(&a, 1.0f32), (&b, -2.0f32)] {
            gpu_weight_cache_ensure_bf16_precision_keyed(key, n, k, precision, || {
                Ok(((value.to_bits() >> 16) as u16).to_le_bytes().repeat(n*k))
            })?;
        }
        let input = gpu_upload(&vec![0.5; m*k], m, k)?;
        let out = gpu_alloc_f32(m, n*2)?;
        let bias = gpu_upload(&vec![0.25; n*2], 1, n*2)?;
        let scratch = gpu_linear_scratch(m, k, n*2, precision)?;
        let run = |s: &GpuLinearScratch| gpu_linear_nt_cached_precision_into(
            &input, s, &[(&a, n), (&b, n)], Some(&bias), &out,
        );
        let check = |x: f32| -> Result<(), String> {
            for (i, y) in gpu_download(&out)?.into_iter().enumerate() {
                let w = if i % (n*2) < n { 1.0 } else { -2.0 };
                let expected = 0.25 + k as f32 * x * w;
                assert!((y - expected).abs() < 2e-4, "{i}: {y} vs {expected}");
            }
            Ok(())
        };
        run(&scratch)?;
        check(0.5)?;
        with_dense_linear_backend(|backend| {
            assert_eq!(backend.fp8_lt.plans.len(), 1);
            Ok(())
        })?;
        let (graph, ()) = gpu_graph_capture(|| run(&scratch))?;
        drop(scratch);
        // Force a negative heuristic result on the same pair of slices.
        with_dense_linear_backend(|backend| {
            for plan in backend.fp8_lt.plans.values_mut() { *plan = None; }
            Ok(())
        })?;
        gpu_upload_into(&input, &vec![0.25; m*k])?;
        run(&gpu_linear_scratch(m, k, n*2, precision)?)?;
        check(0.25)?;
        assert_eq!(gpu_weight_cache_evict_owner(&owner)?, 2);
        gpu_upload_into(&input, &vec![-0.125; m*k])?;
        gpu_graph_launch(&graph)?;
        check(-0.125)
    }

    #[test]
    fn appended_scale_requires_upload_contract_and_exact_shape() -> Result<(), String> {
        let (m, k, n) = (32, 64, 32);
        let owner = WeightOwner::new("fp8-contract");
        let key = owner.key("weight");
        let input = gpu_alloc_bf16(m, k)?;
        gpu_copy_f32_to_bf16_into(&gpu_upload(&vec![0.5; m*k], m, k)?, &input, 0)?;
        with_dense_linear_backend(|backend| {
            backend.cached_weight_buffer(key.as_str(), n*k+4, || Ok(vec![0; n*k+4]))
        })?;
        assert!(gpu_linear_nt_cached_fp8_dynamic_from_buf(&input, &key, n).is_err());
        for (rows, cols) in [(k, n), (n, k)] {
            gpu_weight_cache_ensure_bf16_precision_keyed(&key, rows, cols, GpuLinearPrecision::Fp8F32,
                || Ok(0x3f80u16.to_le_bytes().repeat(n*k)))?;
            let result = gpu_linear_nt_cached_fp8_dynamic_from_buf(&input, &key, n);
            if rows != n {
                assert!(result.is_err());
            } else {
                assert!(gpu_download(&result?)?.iter().all(|&x| x == 32.0));
            }
        }
        // Static raw weights have separate scales and no appended word.
        let raw = vec![0x38; n*k];
        let part = GpuLinearPart { bt_ggml_type: GGML_TYPE_F8_E4M3, n, cache_key: "raw", bytes: &raw };
        for (ws, xs) in [(2.0, 0.25), (0.25, 2.0)] {
            let y = gpu_linear_nt_cached_f8_mm_from_buf_to_buf(&input, &owner, std::slice::from_ref(&part), ws, Some(xs))?;
            let values = gpu_download(&gpu_bf16buf_slab_to_f32(&y, 0, n)?)?;
            assert!(values.iter().all(|&x| x == 32.0 * ws));
        }
        Ok(())
    }

    #[test]
    fn descriptor_setup_cost() -> Result<(), String> {
        use std::{hint::black_box, time::Instant};
        with_dense_linear_backend(|backend| {
            backend.prepare_device()?;
            if !crate::ptx_driver::PtxDevice::primary(backend.device)?.arch.supports_fp8_mma() {
                return Ok(());
            }
            let scope = Scope::current(backend)?;
            let a = DeviceBuffer::new(4)?;
            let b = DeviceBuffer::new(4)?;
            let scales = [a.ptr.as_ptr().cast_const(), b.ptr.as_ptr().cast_const()];
            let shape = Shape { m: 128, k: 1024, n: 1024, ldc: 1024, out_type: crate::CUDA_R_16BF };
            let key = Key { shape, alignment: [256; 5], workspace_bytes: FP8_LINEAR_WORKSPACE };
            let mut cache = Cache::default();
            let start = Instant::now();
            let plan = cache.prepare(scope, key, scales, false).map_err(|e| e.to_string())?;
            let cold = start.elapsed();
            let desc = &plan.ok_or("no eligible FP8 BF16 plan")?.descriptors;
            let (_, pref) = Descriptors::create(&key, scales).map_err(|e| e.to_string())?;
            const REPS: u32 = 128;
            let start = Instant::now();
            for _ in 0..REPS {
                drop(black_box(Descriptors::create(&key, scales).map_err(|e| e.to_string())?));
            }
            let setup = start.elapsed() / REPS;
            let start = Instant::now();
            for _ in 0..REPS {
                assert!(black_box(desc.select(scope.handle, &pref, key.workspace_bytes))
                    .map_err(|e| e.to_string())?.is_some());
            }
            let heuristic = start.elapsed() / REPS;
            let start = Instant::now();
            for _ in 0..REPS {
                let (d, pref) = Descriptors::create(&key, scales).map_err(|e| e.to_string())?;
                assert!(black_box(d.select(scope.handle, &pref, key.workspace_bytes))
                    .map_err(|e| e.to_string())?.is_some());
            }
            let uncached = start.elapsed() / REPS;
            let start = Instant::now();
            for _ in 0..REPS {
                let current = Scope::current(backend)?;
                assert!(black_box(cache.prepare(current, key, scales, false)).map_err(|e| e.to_string())?.is_some());
            }
            let warm = start.elapsed() / REPS;
            eprintln!("FP8 Lt {shape:?} ({REPS} host calls, no GEMM): first plan {cold:?}, descriptor create/configure/drop {setup:?}, heuristic {heuristic:?}, uncached combined {uncached:?}, cached lookup + rebind {warm:?}");
            Ok(())
        })
    }
}
