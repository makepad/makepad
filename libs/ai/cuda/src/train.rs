//! The training surface (kernels/splash/train.splash): device buffers from a size-class
//! pool, a row-major TF32 GEMM, and the `mkt_*` kernels (forward, backward,
//! optimiser, STFT family, monotonic alignment) the singing model's `nn`
//! GPU backend drives. Everything runs on the default stream, so a host copy
//! is the only synchronisation point.

use crate::driver::*;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;

/// cublas_api.h `CUBLAS_COMPUTE_32F_FAST_TF32`: f32 storage, tensor-core math.
pub const CUBLAS_COMPUTE_32F_FAST_TF32: cublasComputeType_t = 77;

type St = cudaStream_t;

// The kernels are Splash (kernels/splash/train.splash), compiled to PTX at first use:
// see `crate::splash_train` for the launch rules and error codes.
pub use crate::splash_train::{
    mkt_act_fwd, mkt_act_bwd, mkt_add, mkt_mul, mkt_scale, mkt_axpy, mkt_mul_acc, mkt_fill,
    mkt_axpy_scalar, mkt_log_eps, mkt_log_eps_bwd, mkt_add_row, mkt_mul_row, mkt_mul_row_bwd_x,
    mkt_mul_col, mkt_mul_col_bwd_x, mkt_col_dot_acc, mkt_row_dot_acc, mkt_copy_cols,
    mkt_gather_rows, mkt_scatter_rows_acc, mkt_im2col, mkt_col2im_acc, mkt_dwconv, mkt_dwconv_bwd_x,
    mkt_dwconv_bwd_w, mkt_layer_norm, mkt_layer_norm_bwd, mkt_rope, mkt_split_heads,
    mkt_merge_heads, mkt_softmax_rows, mkt_softmax_bwd_rows, mkt_loss, mkt_scaled_acc, mkt_bce,
    mkt_hn_filter, mkt_hn_filter_bwd, mkt_fft, mkt_frame, mkt_half, mkt_half_c, mkt_hermitian,
    mkt_overlap_add, mkt_mag, mkt_mag_bwd, mkt_split_ri, mkt_join_ri_acc, mkt_sumsq, mkt_adamw,
    mkt_clip_scale, mkt_ema, mkt_randn, mkt_mas_logp, mkt_dur_to_idx, mkt_harmonic, mkt_mas,
};

/// The default stream.
pub fn stream() -> St {
    std::ptr::null_mut()
}

/// Panic with the kernel's name on a CUDA error: training cannot continue.
#[track_caller]
pub fn ck(what: &str, e: cudaError_t) {
    if let Err(err) = check(e) {
        panic!("CUDA {what}: {}", err.message());
    }
}

// ---------------------------------------------------------------------------
// Buffers
// ---------------------------------------------------------------------------

/// Freed allocations by byte capacity (powers of two), reused before cudaMalloc.
static POOL: Mutex<Option<HashMap<usize, Vec<usize>>>> = Mutex::new(None);

fn class(bytes: usize) -> usize {
    bytes.max(256).next_power_of_two()
}

fn raw_alloc(bytes: usize) -> *mut c_void {
    let cap = class(bytes);
    if let Some(p) = POOL.lock().unwrap().get_or_insert_with(HashMap::new).get_mut(&cap).and_then(|v| v.pop()) {
        return p as *mut c_void;
    }
    let mut p: *mut c_void = std::ptr::null_mut();
    let e = unsafe { cudaMalloc(&mut p, cap) };
    if e != CUDA_SUCCESS {
        // Out of memory: return the pooled blocks to the driver and retry once.
        release_pool();
        ck("cudaMalloc", unsafe { cudaMalloc(&mut p, cap) });
    }
    p
}

fn raw_free(p: *mut c_void, bytes: usize) {
    POOL.lock().unwrap().get_or_insert_with(HashMap::new).entry(class(bytes)).or_default().push(p as usize);
}

/// Give every pooled block back to the driver.
pub fn release_pool() {
    let mut g = POOL.lock().unwrap();
    if let Some(map) = g.as_mut() {
        for (_, v) in map.drain() {
            for p in v {
                unsafe { cudaFree(p as *mut c_void) };
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Asynchronous uploads through pinned staging
// ---------------------------------------------------------------------------

/// Two pinned arenas used in turn, one per training step: an upload copies
/// into the current arena and queues an async copy on the default stream, so
/// the host never waits for the device except when an arena comes round
/// again (the step before last must have finished its copies).
struct Arena {
    ptr: *mut u8,
    cap: usize,
    used: usize,
    event: cudaEvent_t,
    armed: bool,
}

struct Staging {
    arenas: [Arena; 2],
    cur: usize,
}

unsafe impl Send for Staging {}

static STAGING: Mutex<Option<Staging>> = Mutex::new(None);

/// Enable staged uploads with two arenas of `bytes` each.
pub fn staging_init(bytes: usize) {
    let mk = || {
        let mut p: *mut c_void = std::ptr::null_mut();
        ck("cudaHostAlloc", unsafe { cudaHostAlloc(&mut p, bytes, 0) });
        Arena { ptr: p as *mut u8, cap: bytes, used: 0, event: event_create().unwrap_or_else(|e| panic!("event: {}", e.message())), armed: false }
    };
    *STAGING.lock().unwrap() = Some(Staging { arenas: [mk(), mk()], cur: 0 });
}

/// Start a step: switch arenas, waiting for the step that last used the new
/// one to finish its copies.
pub fn staging_begin_step() {
    let mut g = STAGING.lock().unwrap();
    let Some(s) = g.as_mut() else { return };
    s.cur ^= 1;
    let a = &mut s.arenas[s.cur];
    if a.armed {
        ck("event sync", unsafe { cudaEventSynchronize(a.event) });
    }
    a.used = 0;
    a.armed = false;
}

/// End a step: mark the current arena's copies.
pub fn staging_end_step() {
    let mut g = STAGING.lock().unwrap();
    let Some(s) = g.as_mut() else { return };
    let a = &mut s.arenas[s.cur];
    if let Err(e) = event_record(a.event, stream()) {
        panic!("event record: {}", e.message());
    }
    a.armed = true;
}

/// Copy `bytes` to `dst` asynchronously if staging is on and has room.
fn staged_copy(dst: *mut c_void, src: *const u8, bytes: usize) -> bool {
    let mut g = STAGING.lock().unwrap();
    let Some(s) = g.as_mut() else { return false };
    let a = &mut s.arenas[s.cur];
    let at = (a.used + 255) & !255;
    if at + bytes > a.cap {
        return false;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(src, a.ptr.add(at), bytes);
        ck("memcpy async", cudaMemcpyAsync(dst, a.ptr.add(at) as *const c_void, bytes, CUDA_MEMCPY_HOST_TO_DEVICE, stream()));
    }
    a.used = at + bytes;
    true
}

fn upload_bytes(dst: *mut c_void, src: *const u8, bytes: usize) {
    if bytes == 0 || staged_copy(dst, src, bytes) {
        return;
    }
    ck("upload", unsafe { cudaMemcpy(dst, src as *const c_void, bytes, CUDA_MEMCPY_HOST_TO_DEVICE) });
}

/// An f32 device buffer. GPU memory is used through raw pointers, so a shared
/// reference can be written by a kernel (the graph orders all writes).
pub struct DevBuf {
    ptr: *mut f32,
    len: usize,
}

unsafe impl Send for DevBuf {}
unsafe impl Sync for DevBuf {}

impl DevBuf {
    /// Uninitialised.
    pub fn new(len: usize) -> DevBuf {
        DevBuf { ptr: raw_alloc(len * 4) as *mut f32, len }
    }
    pub fn zeros(len: usize) -> DevBuf {
        let b = DevBuf::new(len);
        b.fill(0.0);
        b
    }
    pub fn from_host(v: &[f32]) -> DevBuf {
        let b = DevBuf::new(v.len());
        b.upload(v);
        b
    }
    pub fn upload(&self, v: &[f32]) {
        assert!(v.len() <= self.len);
        upload_bytes(self.ptr as *mut c_void, v.as_ptr() as *const u8, v.len() * 4);
    }
    pub fn to_host(&self) -> Vec<f32> {
        let mut v = vec![0.0f32; self.len];
        if self.len > 0 {
            ck("download", unsafe { cudaMemcpy(v.as_mut_ptr() as *mut c_void, self.ptr as *const c_void, self.len * 4, CUDA_MEMCPY_DEVICE_TO_HOST) });
        }
        v
    }
    pub fn fill(&self, v: f32) {
        if self.len > 0 {
            ck("fill", unsafe { mkt_fill(self.ptr, v, self.len, stream()) });
        }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn ptr(&self) -> *const f32 {
        self.ptr
    }
    pub fn mptr(&self) -> *mut f32 {
        self.ptr
    }
}

impl Drop for DevBuf {
    fn drop(&mut self) {
        raw_free(self.ptr as *mut c_void, self.len * 4);
    }
}

/// A u32 device buffer (indices, lengths).
pub struct DevU32 {
    ptr: *mut u32,
    len: usize,
}

unsafe impl Send for DevU32 {}
unsafe impl Sync for DevU32 {}

impl DevU32 {
    pub fn from_host(v: &[u32]) -> DevU32 {
        let ptr = raw_alloc(v.len().max(1) * 4) as *mut u32;
        upload_bytes(ptr as *mut c_void, v.as_ptr() as *const u8, v.len() * 4);
        DevU32 { ptr, len: v.len() }
    }
    pub fn zeros(len: usize) -> DevU32 {
        DevU32::from_host(&vec![0; len])
    }
    pub fn to_host(&self) -> Vec<u32> {
        let mut v = vec![0u32; self.len];
        if self.len > 0 {
            ck("download u32", unsafe { cudaMemcpy(v.as_mut_ptr() as *mut c_void, self.ptr as *const c_void, self.len * 4, CUDA_MEMCPY_DEVICE_TO_HOST) });
        }
        v
    }
    pub fn ptr(&self) -> *const u32 {
        self.ptr
    }
    pub fn mptr(&self) -> *mut u32 {
        self.ptr
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for DevU32 {
    fn drop(&mut self) {
        raw_free(self.ptr as *mut c_void, self.len.max(1) * 4);
    }
}

// ---------------------------------------------------------------------------
// GEMM
// ---------------------------------------------------------------------------

thread_local! {
    static HANDLE: std::cell::Cell<cublasHandle_t> = const { std::cell::Cell::new(std::ptr::null_mut()) };
}

fn handle() -> cublasHandle_t {
    HANDLE.with(|h| {
        if h.get().is_null() {
            h.set(cublas_create().unwrap_or_else(|e| panic!("cublasCreate: {e:?}")));
        }
        h.get()
    })
}

/// Whether GEMMs use TF32 tensor cores (f32 storage and accumulation).
static TF32: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_tf32(on: bool) {
    TF32.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn tf32() -> bool {
    TF32.load(std::sync::atomic::Ordering::Relaxed)
}

/// Row-major, strided-batched: C[m,n] = alpha op(A) op(B) + beta C, where
/// op(A) is [m,k] (A stored [k,m] when `ta`) and op(B) is [k,n] (B stored
/// [n,k] when `tb`); lda/ldb/ldc are the stored row lengths.
#[allow(clippy::too_many_arguments)]
pub fn gemm(ta: bool, tb: bool, m: usize, n: usize, k: usize, alpha: f32, a: *const f32, lda: usize, sa: i64, b: *const f32, ldb: usize, sb: i64, beta: f32, c: *mut f32, ldc: usize, sc: i64, batch: usize) {
    if m == 0 || n == 0 || batch == 0 {
        return;
    }
    // Row-major C = op(A) op(B)  <=>  column-major C^T = op(B)^T op(A)^T,
    // and a row-major matrix read column-major is its transpose.
    let opb = if tb { CUBLAS_OP_T } else { CUBLAS_OP_N };
    let opa = if ta { CUBLAS_OP_T } else { CUBLAS_OP_N };
    let compute = if TF32.load(std::sync::atomic::Ordering::Relaxed) { CUBLAS_COMPUTE_32F_FAST_TF32 } else { CUBLAS_COMPUTE_32F };
    let r = unsafe {
        cublas_gemm_strided_batched_ex(
            handle(), opb, opa, n as i32, m as i32, k as i32, &alpha,
            b as *const c_void, CUDA_R_32F, ldb as i32, sb,
            a as *const c_void, CUDA_R_32F, lda as i32, sa,
            &beta, c as *mut c_void, CUDA_R_32F, ldc as i32, sc,
            batch as i32, compute, CUBLAS_GEMM_DEFAULT,
        )
    };
    if let Err(e) = r {
        panic!("cuBLAS gemm {m}x{n}x{k} (batch {batch}): {e:?}");
    }
}

/// Wait for the device (only for timing and tests).
pub fn sync() {
    ck("sync", unsafe { cudaDeviceSynchronize() });
}

/// (free, total) device memory in bytes.
pub fn mem() -> (usize, usize) {
    mem_get_info().unwrap_or((0, 0))
}
