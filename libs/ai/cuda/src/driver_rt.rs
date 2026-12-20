//! The CUDA runtime entry points this crate and its dependents call, written over the
//! CUDA Driver API (`libcuda`, which `ptx_driver` loads at run time). They keep the
//! runtime's names, signatures and status numbers (`cudaError_t` and `CUresult` share
//! their numbering), so no call site knows the difference, and no build links
//! the CUDA runtime library.
//!
//! **Context rule.** The runtime made a device's primary context current on a thread's
//! first call. [`enter`] does that here: it keeps the context the thread has current,
//! and otherwise makes current the primary context of the device the thread chose with
//! `cudaSetDevice` (device 0 when it chose none). The context has one owner, the
//! device's state in `ptx_driver`, which retains it once for the life of the process and
//! once more after each `cudaDeviceReset`. A reset on any thread leaves every other
//! thread with a destroyed context current, so each thread remembers the reset
//! generation it entered at, and the first entry after a reset gets the context from its
//! owner again. Every entry point that needs a context starts with [`enter`], at the
//! cost of one `cuCtxGetCurrent`, one atomic load and one thread-local read; the device
//! queries, `cudaSetDeviceFlags` (which must run before the context exists) and
//! `cudaGetErrorString` need none.
//!
//! Where the runtime was more lenient than the driver, the shim keeps the runtime's
//! answer: a zero-byte allocation is a null pointer and success, freeing null succeeds,
//! and a copy or fill of zero bytes succeeds without a driver call.

use crate::driver::{cudaError_t, CudaStreamPriority};
use crate::ptx_driver::{primary_context, reset_generation, CUdevice, CUresult, DriverApi, CUDA_SUCCESS_DRV};
use std::cell::Cell;
use std::ptr::null_mut;

/// `cudaErrorNoDevice`: no driver to load.
const NO_DEVICE: cudaError_t = 100;

thread_local! {
    /// The device this thread chose with `cudaSetDevice`; -1 before it chose one.
    static DEVICE: Cell<i32> = const { Cell::new(-1) };
    /// The reset generation (`ptx_driver::reset_generation`) at which this thread last
    /// made a context current here. Both start at 0, so nothing changes before the
    /// first reset.
    static SEEN: Cell<u64> = const { Cell::new(0) };
}

fn ok(status: CUresult) -> Result<(), cudaError_t> {
    if status == CUDA_SUCCESS_DRV {
        Ok(())
    } else {
        Err(status)
    }
}

/// Makes device `ordinal`'s primary context current on this thread, as its owner has it
/// now, and notes the reset generation that context is good for.
fn make_current(api: &'static DriverApi, ordinal: i32) -> Result<(), cudaError_t> {
    // Read first: a reset that comes after this read sends the thread here again.
    let generation = reset_generation();
    let ctx = primary_context(api, ordinal)?;
    ok(unsafe { (api.current)(ctx) })?;
    SEEN.set(generation);
    Ok(())
}

/// The driver, with a context current on this thread (see the module's context rule).
/// 100 when no driver loads.
pub(crate) fn enter() -> Result<&'static DriverApi, cudaError_t> {
    let api = DriverApi::load().map_err(|_| NO_DEVICE)?;
    let mut current = null_mut();
    ok(unsafe { (api.ctx_get_current)(&mut current) })?;
    if current.is_null() {
        make_current(api, DEVICE.get().max(0))?;
    } else if SEEN.get() != reset_generation() {
        // A reset came since this thread entered: the context it has current may be the
        // destroyed one. Its device is still the thread's device; the driver may not say
        // which for a destroyed context, and then it is the one the thread chose.
        let mut device: CUdevice = 0;
        let ordinal = match unsafe { (api.ctx_get_device)(&mut device) } {
            CUDA_SUCCESS_DRV => device,
            _ => DEVICE.get().max(0),
        };
        make_current(api, ordinal)?;
    }
    Ok(api)
}

/// The ordinal of the device this thread works on: its current context's, else the one
/// it chose, else 0.
#[cfg(makepad_ai_cuda_kernels)]
fn current_ordinal(api: &DriverApi) -> Result<i32, cudaError_t> {
    let mut current = null_mut();
    ok(unsafe { (api.ctx_get_current)(&mut current) })?;
    if current.is_null() {
        return Ok(DEVICE.get().max(0));
    }
    let mut device: CUdevice = 0;
    ok(unsafe { (api.ctx_get_device)(&mut device) })?;
    Ok(device)
}

#[cfg(makepad_ai_cuda_kernels)]
mod imports {
    pub use crate::driver::{cudaEvent_t, cudaGraphExec_t, cudaGraph_t, cudaStreamCaptureMode, cudaStream_t};
    pub use crate::ptx_driver::CUdeviceptr;
    pub use std::ffi::{c_char, c_int, c_uint, c_void};
    /// `cudaErrorInvalidValue`.
    pub const INVALID_VALUE: super::cudaError_t = 1;
    /// A device address as the driver takes it.
    pub fn address<T>(pointer: *const T) -> CUdeviceptr {
        pointer as usize as CUdeviceptr
    }
}
#[cfg(not(makepad_ai_cuda_kernels))]
mod imports {
    pub use crate::driver::{cudaEvent_t, cudaGraphExec_t, cudaGraph_t, cudaStreamCaptureMode, cudaStream_t};
    pub use std::ffi::{c_char, c_int, c_uint, c_void};
}
use imports::*;

/// The value of `$result`, or its status returned from the entry point.
#[cfg(makepad_ai_cuda_kernels)]
macro_rules! rt {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(status) => return status,
        }
    };
}

#[cfg(makepad_ai_cuda_kernels)]
type PriorityRange = unsafe extern "system" fn(*mut c_int, *mut c_int) -> CUresult;
#[cfg(makepad_ai_cuda_kernels)]
type PriorityStream = unsafe extern "system" fn(*mut cudaStream_t, c_uint, c_int) -> CUresult;
#[cfg(makepad_ai_cuda_kernels)]
type EventQuery = unsafe extern "system" fn(cudaEvent_t) -> CUresult;

// Optional symbols must never make the required DriverApi fail to load.
#[cfg(makepad_ai_cuda_kernels)]
#[derive(Default)]
struct Scheduling {
    range: Option<PriorityRange>,
    create: Option<PriorityStream>,
    query: Option<EventQuery>,
}

#[cfg(makepad_ai_cuda_kernels)]
fn scheduling() -> &'static Scheduling {
    static API: std::sync::OnceLock<Scheduling> = std::sync::OnceLock::new();
    API.get_or_init(|| {
        use crate::dynlib::{load, sym};
        // SAFETY: the same driver as DriverApi, retained for process lifetime.
        // Each signature is the Driver API ABI. A null function means None.
        unsafe {
            let lib = load(if cfg!(windows) { "nvcuda.dll" } else { "libcuda.so.1" });
            if lib.is_null() { return Scheduling::default(); }
            Scheduling {
                range: std::mem::transmute::<*mut c_void, Option<PriorityRange>>(sym(lib, "cuCtxGetStreamPriorityRange")),
                create: std::mem::transmute::<*mut c_void, Option<PriorityStream>>(sym(lib, "cuStreamCreateWithPriority")),
                query: std::mem::transmute::<*mut c_void, Option<EventQuery>>(sym(lib, "cuEventQuery")),
            }
        }
    })
}

/// A worker-side yield at a group boundary, never during graph capture. Give
/// back half the observed busy time, including the wait in the 4 ms budget.
#[cfg(makepad_ai_cuda_kernels)]
pub(crate) fn yield_background(stream: cudaStream_t) {
    use std::time::{Duration, Instant};
    const NOT_READY: CUresult = 600;
    const DISABLE_TIMING: u32 = 2;
    const BUDGET: Duration = Duration::from_millis(4);
    let Some(query) = scheduling().query else { return };
    let Ok(api) = enter() else { return };
    let mut capturing = 0;
    let mut event = null_mut();
    // SAFETY: the caller just submitted on this stream. The event belongs
    // to its current context and is destroyed even on timeout or query error.
    unsafe {
        if stream.is_null() || (api.stream_is_capturing)(stream, &mut capturing) != 0 || capturing != 0
            || (api.event_create)(&mut event, DISABLE_TIMING) != 0 {
            return;
        }
        if (api.event_record)(event, stream) == CUDA_SUCCESS_DRV {
            let start = Instant::now();
            let mut status = query(event);
            while status == NOT_READY {
                let busy = start.elapsed();
                let remaining = BUDGET.saturating_sub(busy);
                if remaining.is_zero() { break; }
                std::thread::sleep(Duration::from_micros(100).min(remaining));
                status = query(event);
                if status == CUDA_SUCCESS_DRV {
                    let elapsed = start.elapsed();
                    std::thread::sleep((elapsed / 2).min(BUDGET.saturating_sub(elapsed)));
                }
            }
        }
        (api.event_destroy)(event);
    }
}

cuda_rt! {
    pub unsafe fn cudaGetDeviceCount(count: *mut c_int) -> cudaError_t {
        let Ok(api) = DriverApi::load() else { return NO_DEVICE };
        (api.device_count)(count)
    }

    pub unsafe fn cudaGetDevice(device: *mut c_int) -> cudaError_t {
        let Ok(api) = DriverApi::load() else { return NO_DEVICE };
        *device = rt!(current_ordinal(api));
        0
    }

    pub unsafe fn cudaSetDevice(device: c_int) -> cudaError_t {
        let Ok(api) = DriverApi::load() else { return NO_DEVICE };
        rt!(make_current(api, device));
        DEVICE.set(device);
        0
    }

    /// Before the device's context exists, as with the runtime: on an active context
    /// the driver's 708 becomes the runtime's 36 (`cudaErrorSetOnActiveProcess`).
    pub unsafe fn cudaSetDeviceFlags(flags: c_uint) -> cudaError_t {
        let Ok(api) = DriverApi::load() else { return NO_DEVICE };
        let mut device: CUdevice = 0;
        rt!(ok((api.device)(&mut device, rt!(current_ordinal(api)))));
        match (api.primary_set_flags)(device, flags) {
            708 => 36,
            status => status,
        }
    }

    /// Resets the primary context of the device the thread has current; with no
    /// context current there is nothing to reset, and that is success.
    ///
    /// The context is then destroyed under every handle to it, and the driver makes it
    /// again when it is next retained. So this thread lets go of it and the context's
    /// owner hears of the reset (`ptx_driver`): the next entry point, on this thread or
    /// any other, has the owner retain it again and load the kernel modules again. That
    /// is the runtime's "the next call makes a fresh context".
    pub unsafe fn cudaDeviceReset() -> cudaError_t {
        let Ok(api) = DriverApi::load() else { return NO_DEVICE };
        let mut current = null_mut();
        rt!(ok((api.ctx_get_current)(&mut current)));
        if current.is_null() {
            return 0;
        }
        let mut device: CUdevice = 0;
        rt!(ok((api.ctx_get_device)(&mut device)));
        rt!(ok((api.primary_reset)(device)));
        crate::ptx_driver::device_was_reset(device);
        (api.current)(null_mut())
    }

    pub unsafe fn cudaDeviceSynchronize() -> cudaError_t {
        let api = rt!(enter());
        (api.ctx_sync)()
    }

    pub unsafe fn cudaMemGetInfo(free: *mut usize, total: *mut usize) -> cudaError_t {
        let api = rt!(enter());
        (api.mem_info)(free, total)
    }

    pub unsafe fn cudaMalloc(dev_ptr: *mut *mut c_void, size: usize) -> cudaError_t {
        if dev_ptr.is_null() {
            return INVALID_VALUE;
        }
        *dev_ptr = null_mut();
        if size == 0 {
            return 0;
        }
        let api = rt!(enter());
        let mut at: CUdeviceptr = 0;
        rt!(ok((api.alloc)(&mut at, size)));
        *dev_ptr = at as usize as *mut c_void;
        0
    }

    pub unsafe fn cudaFree(dev_ptr: *mut c_void) -> cudaError_t {
        if dev_ptr.is_null() {
            return 0;
        }
        let api = rt!(enter());
        (api.free)(address(dev_ptr))
    }

    /// `flags` are the runtime's, whose values are the driver's (portable 1, mapped 2,
    /// write-combined 4).
    pub unsafe fn cudaHostAlloc(host_ptr: *mut *mut c_void, size: usize, flags: c_uint) -> cudaError_t {
        if host_ptr.is_null() {
            return INVALID_VALUE;
        }
        *host_ptr = null_mut();
        if size == 0 {
            return 0;
        }
        let api = rt!(enter());
        (api.host_alloc)(host_ptr, size, flags)
    }

    pub unsafe fn cudaFreeHost(ptr: *mut c_void) -> cudaError_t {
        if ptr.is_null() {
            return 0;
        }
        let api = rt!(enter());
        (api.free_host)(ptr)
    }

    pub unsafe fn cudaHostGetDevicePointer(
        device_ptr: *mut *mut c_void,
        host_ptr: *mut c_void,
        flags: c_uint,
    ) -> cudaError_t {
        if device_ptr.is_null() {
            return INVALID_VALUE;
        }
        let api = rt!(enter());
        let mut at: CUdeviceptr = 0;
        rt!(ok((api.host_device_pointer)(&mut at, host_ptr, flags)));
        *device_ptr = at as usize as *mut c_void;
        0
    }

    /// `kind`: 0 host to host (copied at once), 1 host to device, 2 device to host,
    /// 3 device to device.
    pub unsafe fn cudaMemcpyAsync(
        dst: *mut c_void,
        src: *const c_void,
        count: usize,
        kind: c_int,
        stream: cudaStream_t,
    ) -> cudaError_t {
        if count == 0 {
            return 0;
        }
        if kind == 0 {
            std::ptr::copy(src.cast::<u8>(), dst.cast::<u8>(), count);
            return 0;
        }
        let api = rt!(enter());
        match kind {
            1 => (api.upload)(address(dst), src, count, stream),
            2 => (api.download)(dst, address(src), count, stream),
            3 => (api.memcpy_dtod_async)(address(dst), address(src), count, stream),
            _ => INVALID_VALUE,
        }
    }

    /// As [`cudaMemcpyAsync`], complete on return.
    pub unsafe fn cudaMemcpy(
        dst: *mut c_void,
        src: *const c_void,
        count: usize,
        kind: c_int,
    ) -> cudaError_t {
        if count == 0 {
            return 0;
        }
        if kind == 0 {
            std::ptr::copy(src.cast::<u8>(), dst.cast::<u8>(), count);
            return 0;
        }
        let api = rt!(enter());
        match kind {
            1 => (api.memcpy_htod)(address(dst), src, count),
            2 => (api.memcpy_dtoh)(dst, address(src), count),
            3 => (api.memcpy_dtod)(address(dst), address(src), count),
            _ => INVALID_VALUE,
        }
    }

    pub unsafe fn cudaMemsetAsync(
        dst: *mut c_void,
        value: c_int,
        count: usize,
        stream: cudaStream_t,
    ) -> cudaError_t {
        if count == 0 {
            return 0;
        }
        let api = rt!(enter());
        (api.memset)(address(dst), value as u8, count, stream)
    }

    pub unsafe fn cudaStreamCreateWithFlags(stream: *mut cudaStream_t, flags: c_uint) -> cudaError_t {
        // The graph executor (chat) creates its stream through the raw
        // runtime API. Dense model workers use create_non_blocking_stream.
        if let Some(tier) = crate::driver::worker_priority(CudaStreamPriority::Interactive) {
            return cudaStreamCreateForPriority(stream, flags, tier);
        }
        let api = rt!(enter());
        (api.stream_create)(stream, flags)
    }

    pub unsafe fn cudaStreamCreateForPriority(
        stream: *mut cudaStream_t, flags: c_uint, tier: CudaStreamPriority,
    ) -> cudaError_t {
        let api = rt!(enter());
        let optional = scheduling();
        if let (Some(range), Some(create)) = (optional.range, optional.create) {
            // Ranges belong to the current context, not the driver as a whole.
            let (mut least, mut greatest) = (0, 0);
            if range(&mut least, &mut greatest) == CUDA_SUCCESS_DRV && least != greatest {
                let status = create(stream, flags, tier.in_range(least, greatest));
                if status != 801 { return status; } // CUDA_ERROR_NOT_SUPPORTED
            }
        }
        (api.stream_create)(stream, flags)
    }

    pub unsafe fn cudaStreamDestroy(stream: cudaStream_t) -> cudaError_t {
        let api = rt!(enter());
        (api.stream_destroy)(stream)
    }

    pub unsafe fn cudaStreamSynchronize(stream: cudaStream_t) -> cudaError_t {
        let api = rt!(enter());
        (api.sync)(stream)
    }

    pub unsafe fn cudaStreamWaitEvent(
        stream: cudaStream_t,
        event: cudaEvent_t,
        flags: c_uint,
    ) -> cudaError_t {
        let api = rt!(enter());
        (api.stream_wait_event)(stream, event, flags)
    }

    pub unsafe fn cudaEventCreate(event: *mut cudaEvent_t) -> cudaError_t {
        let api = rt!(enter());
        (api.event_create)(event, 0)
    }

    pub unsafe fn cudaEventDestroy(event: cudaEvent_t) -> cudaError_t {
        let api = rt!(enter());
        (api.event_destroy)(event)
    }

    pub unsafe fn cudaEventRecord(event: cudaEvent_t, stream: cudaStream_t) -> cudaError_t {
        let api = rt!(enter());
        (api.event_record)(event, stream)
    }

    pub unsafe fn cudaEventSynchronize(event: cudaEvent_t) -> cudaError_t {
        let api = rt!(enter());
        (api.event_sync)(event)
    }

    pub unsafe fn cudaEventElapsedTime(ms: *mut f32, start: cudaEvent_t, end: cudaEvent_t) -> cudaError_t {
        let api = rt!(enter());
        (api.event_elapsed)(ms, start, end)
    }

    /// Kernel modules a device reset left stale are loaded again first: a capture
    /// cannot take a module load once it runs.
    pub unsafe fn cudaStreamBeginCapture(stream: cudaStream_t, mode: cudaStreamCaptureMode) -> cudaError_t {
        let api = rt!(enter());
        rt!(crate::ptx_driver::reload_after_reset(api));
        (api.begin_capture)(stream, mode)
    }

    pub unsafe fn cudaStreamEndCapture(stream: cudaStream_t, graph: *mut cudaGraph_t) -> cudaError_t {
        let api = rt!(enter());
        (api.end_capture)(stream, graph)
    }

    pub unsafe fn cudaGraphInstantiate(
        graph_exec: *mut cudaGraphExec_t,
        graph: cudaGraph_t,
        flags: u64,
    ) -> cudaError_t {
        let api = rt!(enter());
        (api.graph_instantiate)(graph_exec, graph, flags)
    }

    pub unsafe fn cudaGraphLaunch(graph_exec: cudaGraphExec_t, stream: cudaStream_t) -> cudaError_t {
        let api = rt!(enter());
        (api.graph_launch)(graph_exec, stream)
    }

    pub unsafe fn cudaGraphDestroy(graph: cudaGraph_t) -> cudaError_t {
        let api = rt!(enter());
        (api.graph_destroy)(graph)
    }

    pub unsafe fn cudaGraphExecDestroy(graph_exec: cudaGraphExec_t) -> cudaError_t {
        let api = rt!(enter());
        (api.graph_exec_destroy)(graph_exec)
    }

    /// The driver's text for `error`; a fixed string where it has none or no driver
    /// loads. Never null.
    pub unsafe fn cudaGetErrorString(error: cudaError_t) -> *const c_char {
        if let Ok(api) = DriverApi::load() {
            let mut text = std::ptr::null();
            (api.error_string)(error, &mut text);
            if !text.is_null() {
                return text;
            }
        }
        c"unrecognized CUDA error code".as_ptr()
    }
}
