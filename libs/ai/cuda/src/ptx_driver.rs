//! CUDA Driver API for Splash PTX. The driver owns the JIT, and each device's primary
//! context has one owner here ([`DeviceState`]), which the CUDA runtime entry points
//! (`driver_rt`) share.
use crate::dynlib;
use makepad_script::shader_ir_compute::*;
use makepad_script::LiveId;
use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub type CUresult = i32;
/// A failed driver call: its status and the message naming it.
type Failure = (CUresult, String);
pub type CUdevice = i32;
pub type CUcontext = *mut c_void;
pub type CUmodule = *mut c_void;
pub type CUfunction = *mut c_void;
pub type CUstream = *mut c_void;
pub type CUevent = *mut c_void;
pub type CUgraph = *mut c_void;
pub type CUgraphExec = *mut c_void;
pub type CUdeviceptr = u64;
pub const CUDA_SUCCESS_DRV: CUresult = 0;
pub const CU_EVENT_RECORD_EXTERNAL: u32 = 1;
pub const CU_FUNC_ATTRIBUTE_MAX_DYNAMIC_SHARED_SIZE_BYTES: i32 = 8;
pub const CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR: i32 = 75;
pub const CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR: i32 = 76;
pub const CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT: i32 = 16;
pub const CU_DEVICE_ATTRIBUTE_MAX_SHARED_MEMORY_PER_BLOCK_OPTIN: i32 = 97;
pub const CU_DEVICE_ATTRIBUTE_WARP_SIZE: i32 = 10;
pub const CU_JIT_INFO_LOG_BUFFER: i32 = 3;
pub const CU_JIT_INFO_LOG_BUFFER_SIZE_BYTES: i32 = 4;
pub const CU_JIT_ERROR_LOG_BUFFER: i32 = 5;
pub const CU_JIT_ERROR_LOG_BUFFER_SIZE_BYTES: i32 = 6;
pub const CU_JIT_TARGET: i32 = 9;
pub const CU_LAUNCH_PARAM_BUFFER_POINTER: *mut c_void = 1usize as _;
pub const CU_LAUNCH_PARAM_BUFFER_SIZE: *mut c_void = 2usize as _;
pub const CU_LAUNCH_PARAM_END: *mut c_void = null_mut();

macro_rules! driver_api {
    ($($field:ident : $symbol:ident ($($arg:ty),*)),* $(,)?) => {
        // The runtime entry points (`driver_rt`) that read some of these are stubs in a
        // build without CUDA.
        #[cfg_attr(not(makepad_ai_cuda_kernels), allow(dead_code))]
        pub struct DriverApi {
            $(pub(crate) $field: unsafe extern "system" fn($($arg),*) -> CUresult,)*
        }
        impl DriverApi {
            unsafe fn resolve(lib: *mut c_void) -> Result<Self, String> {
                Ok(Self { $($field: {
                    let p = dynlib::sym(lib, stringify!($symbol));
                    if p.is_null() { return Err(format!("CUDA driver lacks {}", stringify!($symbol))); }
                    std::mem::transmute::<*mut c_void, unsafe extern "system" fn($($arg),*) -> CUresult>(p)
                },)* })
            }
        }
    };
}

driver_api! {
    init: cuInit(u32),
    device: cuDeviceGet(*mut CUdevice, i32),
    attribute: cuDeviceGetAttribute(*mut i32, i32, CUdevice),
    device_name: cuDeviceGetName(*mut c_char, i32, CUdevice),
    device_total_mem: cuDeviceTotalMem_v2(*mut usize, CUdevice),
    retain: cuDevicePrimaryCtxRetain(*mut CUcontext, CUdevice),
    current: cuCtxSetCurrent(CUcontext),
    ctx_get_current: cuCtxGetCurrent(*mut CUcontext),
    ctx_get_device: cuCtxGetDevice(*mut CUdevice),
    stream_is_capturing: cuStreamIsCapturing(CUstream, *mut i32),
    event_create: cuEventCreate(*mut CUevent, u32),
    event_destroy: cuEventDestroy_v2(CUevent),
    event_record: cuEventRecord(CUevent, CUstream),
    event_record_flags: cuEventRecordWithFlags(CUevent, CUstream, u32),
    event_sync: cuEventSynchronize(CUevent),
    event_elapsed: cuEventElapsedTime(*mut f32, CUevent, CUevent),
    push: cuCtxPushCurrent_v2(CUcontext),
    pop: cuCtxPopCurrent_v2(*mut CUcontext),
    module: cuModuleLoadDataEx(*mut CUmodule, *const c_void, u32, *mut i32, *mut *mut c_void),
    unload: cuModuleUnload(CUmodule),
    function: cuModuleGetFunction(*mut CUfunction, CUmodule, *const c_char),
    set_attribute: cuFuncSetAttribute(CUfunction, i32, i32),
    occupancy_max_active_blocks: cuOccupancyMaxActiveBlocksPerMultiprocessor(*mut i32, CUfunction, i32, usize),
    launch: cuLaunchKernel(CUfunction, u32, u32, u32, u32, u32, u32, u32, CUstream, *mut *mut c_void, *mut *mut c_void),
    alloc: cuMemAlloc_v2(*mut CUdeviceptr, usize),
    free: cuMemFree_v2(CUdeviceptr),
    upload: cuMemcpyHtoDAsync_v2(CUdeviceptr, *const c_void, usize, CUstream),
    download: cuMemcpyDtoHAsync_v2(*mut c_void, CUdeviceptr, usize, CUstream),
    alloc_host: cuMemAllocHost_v2(*mut *mut c_void, usize),
    free_host: cuMemFreeHost(*mut c_void),
    memset: cuMemsetD8Async(CUdeviceptr, u8, usize, CUstream),
    sync: cuStreamSynchronize(CUstream),
    error_string: cuGetErrorString(CUresult, *mut *const c_char),
    // The CUDA runtime's entry points (`driver_rt`). `cuGraphInstantiateWithFlags` makes
    // the oldest driver this loads the one of CUDA 11.4.
    device_count: cuDeviceGetCount(*mut i32),
    primary_set_flags: cuDevicePrimaryCtxSetFlags_v2(CUdevice, u32),
    primary_reset: cuDevicePrimaryCtxReset_v2(CUdevice),
    ctx_sync: cuCtxSynchronize(),
    mem_info: cuMemGetInfo_v2(*mut usize, *mut usize),
    host_alloc: cuMemHostAlloc(*mut *mut c_void, usize, u32),
    host_device_pointer: cuMemHostGetDevicePointer_v2(*mut CUdeviceptr, *mut c_void, u32),
    memcpy_htod: cuMemcpyHtoD_v2(CUdeviceptr, *const c_void, usize),
    memcpy_dtoh: cuMemcpyDtoH_v2(*mut c_void, CUdeviceptr, usize),
    memcpy_dtod: cuMemcpyDtoD_v2(CUdeviceptr, CUdeviceptr, usize),
    memcpy_dtod_async: cuMemcpyDtoDAsync_v2(CUdeviceptr, CUdeviceptr, usize, CUstream),
    stream_create: cuStreamCreate(*mut CUstream, u32),
    stream_destroy: cuStreamDestroy_v2(CUstream),
    stream_wait_event: cuStreamWaitEvent(CUstream, CUevent, u32),
    begin_capture: cuStreamBeginCapture_v2(CUstream, i32),
    end_capture: cuStreamEndCapture(CUstream, *mut CUgraph),
    graph_instantiate: cuGraphInstantiateWithFlags(*mut CUgraphExec, CUgraph, u64),
    graph_launch: cuGraphLaunch(CUgraphExec, CUstream),
    graph_destroy: cuGraphDestroy(CUgraph),
    graph_exec_destroy: cuGraphExecDestroy(CUgraphExec),
}

impl DriverApi {
    pub fn load() -> Result<&'static Self, String> {
        static DRIVER: OnceLock<Result<DriverApi, String>> = OnceLock::new();
        DRIVER
            .get_or_init(|| unsafe {
                let name = match std::env::consts::OS {
                    "linux" => "libcuda.so.1",
                    "windows" => "nvcuda.dll",
                    _ => return Err("PTX execution requires the Linux or Windows NVIDIA driver".into()),
                };
                let lib = dynlib::load(name);
                if lib.is_null() {
                    return Err(format!("could not load {name}: {}", dynlib::last_error()));
                }
                let api = Self::resolve(lib)?;
                api.check((api.init)(0), "cuInit")?;
                Ok(api)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// # Safety
    /// The caller must own the returned event and destroy it in its CUDA context.
    pub unsafe fn event_create_raw(&self, flags: u32) -> Result<CUevent, CUresult> {
        let mut event = null_mut();
        let rc = (self.event_create)(&mut event, flags);
        if rc == CUDA_SUCCESS_DRV { Ok(event) } else { Err(rc) }
    }

    /// # Safety
    /// `ev` must be a live event owned by the caller in the current context.
    pub unsafe fn event_destroy_raw(&self, ev: CUevent) -> CUresult {
        (self.event_destroy)(ev)
    }

    /// # Safety
    /// The event and stream must belong to the current context.
    pub unsafe fn event_record_flags_raw(&self, ev: CUevent, stream: CUstream, flags: u32) -> CUresult {
        (self.event_record_flags)(ev, stream, flags)
    }

    /// # Safety
    /// `ev` must remain a live event for the duration of the call.
    pub unsafe fn event_synchronize_raw(&self, ev: CUevent) -> CUresult {
        (self.event_sync)(ev)
    }

    /// # Safety
    /// Both events must be live, timing-enabled events from the same context.
    pub unsafe fn event_elapsed_ms_raw(&self, start: CUevent, stop: CUevent) -> Result<f32, CUresult> {
        let mut ms = 0.0;
        let rc = (self.event_elapsed)(&mut ms, start, stop);
        if rc == CUDA_SUCCESS_DRV { Ok(ms) } else { Err(rc) }
    }

    /// # Safety
    /// The stream must be valid in the current context.
    pub unsafe fn stream_synchronize_raw(&self, stream: CUstream) -> CUresult {
        (self.sync)(stream)
    }

    /// Keep the calling thread's current context, or make device zero's primary context
    /// current. The context stays owned by its device's state, as every other use of it.
    /// # Safety
    /// The calling thread must be free to have a CUDA context made current on it.
    pub unsafe fn ensure_current_context(&'static self) -> Result<(), CUresult> {
        let mut ctx = null_mut();
        let rc = (self.ctx_get_current)(&mut ctx);
        if rc != CUDA_SUCCESS_DRV { return Err(rc) }
        if !ctx.is_null() { return Ok(()) }
        let ctx = primary_context(self, 0)?;
        let rc = (self.current)(ctx);
        if rc != CUDA_SUCCESS_DRV { return Err(rc) }
        Ok(())
    }

    fn check(&self, status: CUresult, operation: &str) -> Result<(), String> {
        if status == CUDA_SUCCESS_DRV {
            return Ok(());
        }
        let mut msg = null();
        unsafe {
            (self.error_string)(status, &mut msg);
            let why =
                if msg.is_null() { "unknown error".into() } else { CStr::from_ptr(msg).to_string_lossy() };
            Err(format!("{operation}: CUDA {status} ({why})"))
        }
    }

    fn status(&self, status: CUresult, operation: &str) -> Result<(), Failure> {
        self.check(status, operation).map_err(|why| (status, why))
    }
}

/// One device's primary context, and what a reset of it leaves stale. The one owner of
/// that context in this process: it holds one retained reference per reset generation,
/// for the life of the process, and every user ([`PtxDevice`], the runtime entry points
/// of `driver_rt`) gets the context from [`DeviceState::context`].
///
/// A device reset destroys the context and every module in it, while the kernel caches,
/// which live as long as the process, still hold those modules. So each device counts
/// its resets, and the first use after one retains the context again and loads every
/// live module again from its PTX text ([`DeviceState::context`]). A capture cannot take
/// a module load, so the start of a capture does the same first
/// ([`reload_after_reset`]). Streams, events, graphs and memory from before a reset are
/// gone with it: their owners have ended, as the reset's contract says.
struct DeviceState {
    device: CUdevice,
    ctx: AtomicPtr<c_void>,
    /// Resets of this device so far.
    resets: AtomicU64,
    /// The reset count `ctx` was retained at; `u64::MAX` before the first retain. Kept
    /// apart from `valid`, so a module that fails to load again does not cost a second
    /// reference on the next try.
    retained: AtomicU64,
    /// The reset count the context and the modules are good for; `u64::MAX` before the
    /// first use, which does the first retain.
    valid: AtomicU64,
    modules: Mutex<Vec<Weak<Loaded>>>,
}

/// Resets of any device so far. A thread compares it with the value it last entered a
/// context at (`driver_rt::enter`), which is how it learns that the context it has
/// current may be one a reset destroyed.
static RESET_GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn reset_generation() -> u64 {
    RESET_GENERATION.load(Ordering::Acquire)
}

/// Device `ordinal`'s primary context, retained by its [`DeviceState`] and valid for
/// the device's resets so far. The status of the driver call that failed otherwise.
pub(crate) fn primary_context(api: &'static DriverApi, ordinal: i32) -> Result<CUcontext, CUresult> {
    let mut device: CUdevice = 0;
    let status = unsafe { (api.device)(&mut device, ordinal) };
    if status != CUDA_SUCCESS_DRV {
        return Err(status);
    }
    device_state(device).context(api).map_err(|(status, _)| status)
}

/// The state of `device`, made on first use and kept for the process.
fn device_state(device: CUdevice) -> &'static DeviceState {
    static DEVICES: Mutex<Vec<&'static DeviceState>> = Mutex::new(Vec::new());
    let mut devices = DEVICES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(state) = devices.iter().find(|state| state.device == device) {
        return state;
    }
    let state: &'static DeviceState = Box::leak(Box::new(DeviceState {
        device,
        ctx: AtomicPtr::default(),
        resets: AtomicU64::new(0),
        retained: AtomicU64::new(u64::MAX),
        valid: AtomicU64::new(u64::MAX),
        modules: Mutex::default(),
    }));
    devices.push(state);
    state
}

impl DeviceState {
    /// The device's context, made again with its modules when a reset came since. Two
    /// atomic reads when none did.
    fn context(&self, api: &'static DriverApi) -> Result<CUcontext, Failure> {
        if self.valid.load(Ordering::Acquire) != self.resets.load(Ordering::Acquire) {
            self.revalidate(api)?;
        }
        Ok(self.ctx.load(Ordering::Acquire))
    }

    fn revalidate(&self, api: &'static DriverApi) -> Result<(), Failure> {
        let modules = self.modules.lock().unwrap_or_else(|e| e.into_inner());
        let resets = self.resets.load(Ordering::Acquire);
        if self.valid.load(Ordering::Acquire) == resets {
            return Ok(());
        }
        // Retaining makes the context: the first time, and again after a reset. One
        // reference per reset generation, kept: the caches that need the context live as
        // long as the process.
        if self.retained.load(Ordering::Acquire) != resets {
            let mut ctx = null_mut();
            api.status(unsafe { (api.retain)(&mut ctx, self.device) }, "cuDevicePrimaryCtxRetain")?;
            self.ctx.store(ctx, Ordering::Release);
            self.retained.store(resets, Ordering::Release);
        }
        let ctx = self.ctx.load(Ordering::Acquire);
        api.status(unsafe { (api.push)(ctx) }, "cuCtxPushCurrent")?;
        let _current = Current(api);
        for module in modules.iter().filter_map(Weak::upgrade) {
            if module.valid.load(Ordering::Acquire) != resets {
                module.load(api, resets)?;
            }
        }
        self.valid.store(resets, Ordering::Release);
        Ok(())
    }
}

/// Tells the context's owner and the kernel caches that `device`'s primary context was
/// reset, and every thread that its current context may be gone.
#[cfg(makepad_ai_cuda_kernels)]
pub(crate) fn device_was_reset(device: CUdevice) {
    device_state(device).resets.fetch_add(1, Ordering::AcqRel);
    RESET_GENERATION.fetch_add(1, Ordering::AcqRel);
}

/// Loads again what a reset of the current context's device left stale. For the start
/// of a capture, which cannot take a module load once it runs.
#[cfg(makepad_ai_cuda_kernels)]
pub(crate) fn reload_after_reset(api: &'static DriverApi) -> Result<(), CUresult> {
    let mut device = 0;
    let status = unsafe { (api.ctx_get_device)(&mut device) };
    if status != CUDA_SUCCESS_DRV {
        return Err(status);
    }
    device_state(device).context(api).map(drop).map_err(|(status, _)| status)
}

/// A device's primary context, as its [`DeviceState`] owns it.
struct Primary {
    api: &'static DriverApi,
    state: &'static DeviceState,
}

struct Current(&'static DriverApi);
impl Drop for Current {
    fn drop(&mut self) {
        unsafe {
            (self.0.pop)(&mut null_mut());
        }
    }
}
impl Primary {
    /// The context, valid again after a reset (see [`DeviceState`]).
    fn ctx(&self) -> Result<CUcontext, String> {
        self.state.context(self.api).map_err(|(_, why)| why)
    }
    fn enter_fast(&self) -> Result<Option<Current>, String> {
        let ctx = self.ctx()?;
        let mut current = null_mut();
        self.api.check(unsafe { (self.api.ctx_get_current)(&mut current) }, "cuCtxGetCurrent")?;
        if current == ctx { Ok(None) } else { self.push(ctx).map(Some) }
    }
    fn enter(&self) -> Result<Current, String> {
        self.push(self.ctx()?)
    }
    fn push(&self, ctx: CUcontext) -> Result<Current, String> {
        self.api.check(unsafe { (self.api.push)(ctx) }, "cuCtxPushCurrent")?;
        Ok(Current(self.api))
    }
    fn resets(&self) -> u64 {
        self.state.resets.load(Ordering::Acquire)
    }
}
/// The device's name (bounded to `name_cap` bytes and NUL-terminated), compute
/// capability, memory and SM count. Every out-pointer may be null. 0 on success,
/// else the CUDA status (100 with no driver).
///
/// # Safety
/// Each non-null pointer must be writable: `name` for `name_cap` bytes, the others
/// for one value.
#[allow(clippy::too_many_arguments)]
pub unsafe fn device_info(
    device: i32,
    name: *mut u8,
    name_cap: i32,
    cc_major: *mut i32,
    cc_minor: *mut i32,
    total_mem: *mut usize,
    sm_count: *mut i32,
) -> i32 {
    let Ok(api) = DriverApi::load() else { return 100 };
    let mut dev: CUdevice = 0;
    let status = (api.device)(&mut dev, device);
    if status != CUDA_SUCCESS_DRV {
        return status;
    }
    if !name.is_null() && name_cap > 0 {
        let status = (api.device_name)(name as *mut c_char, name_cap, dev);
        if status != CUDA_SUCCESS_DRV {
            return status;
        }
        *name.add(name_cap as usize - 1) = 0;
    }
    for (out, attribute) in [
        (cc_major, CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR),
        (cc_minor, CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR),
        (sm_count, CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT),
    ] {
        if !out.is_null() {
            let status = (api.attribute)(out, attribute, dev);
            if status != CUDA_SUCCESS_DRV {
                return status;
            }
        }
    }
    if !total_mem.is_null() {
        let status = (api.device_total_mem)(total_mem, dev);
        if status != CUDA_SUCCESS_DRV {
            return status;
        }
    }
    0
}

pub fn current_device_ordinal() -> Result<i32, String> {
    let api = DriverApi::load()?;
    let mut current = null_mut();
    api.check(unsafe { (api.ctx_get_current)(&mut current) }, "cuCtxGetCurrent")?;
    let mut ordinal = 0;
    if !current.is_null() {
        api.check(unsafe { (api.ctx_get_device)(&mut ordinal) }, "cuCtxGetDevice")?;
    }
    Ok(ordinal)
}

/// Whether `stream` is capturing a graph. A thread with no current context (no
/// `make_current` yet) captures nothing. An invalidated capture (status 2) counts as
/// capturing too: a module load must not join it either.
pub fn stream_is_capturing(stream: CUstream) -> Result<bool, String> {
    let api = DriverApi::load()?;
    let mut current = std::ptr::null_mut();
    api.check(unsafe { (api.ctx_get_current)(&mut current) }, "cuCtxGetCurrent")?;
    if current.is_null() {
        return Ok(false);
    }
    let mut status = 0;
    api.check(unsafe { (api.stream_is_capturing)(stream, &mut status) }, "cuStreamIsCapturing")?;
    Ok(status != 0)
}

pub struct PtxEvent {
    event: CUevent,
    /// The device's reset count the event was made at.
    valid: u64,
    ctx: Arc<Primary>,
}

impl Drop for PtxEvent {
    fn drop(&mut self) {
        // An event from before a reset went with its context.
        if self.valid != self.ctx.resets() {
            return;
        }
        if let Ok(_current) = self.ctx.enter_fast() {
            unsafe { (self.ctx.api.event_destroy)(self.event); }
        }
    }
}

pub struct PtxDevice {
    pub ordinal: i32,
    pub arch: PtxArch,
    pub sm_count: u32,
    pub max_shared_optin: u32,
    ctx: Arc<Primary>,
}

impl PtxDevice {
    pub fn primary(ordinal: i32) -> Result<Arc<Self>, String> {
        let api = DriverApi::load()?;
        unsafe {
            let mut device = 0;
            api.check((api.device)(&mut device, ordinal), "cuDeviceGet")?;
            let attr = |key| -> Result<u32, String> {
                let mut value = 0;
                api.check((api.attribute)(&mut value, key, device), "cuDeviceGetAttribute")?;
                Ok(value as u32)
            };
            let major = attr(CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR)?;
            let minor = attr(CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR)?;
            let arch = PtxArch::from_sm(major, minor);
            if major < 8 || (major >= 9 && major * 10 + minor != arch as u32) {
                return Err(format!("unsupported PTX device architecture sm_{major}{minor}"));
            }
            let sm_count = attr(CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT)?;
            let max_shared_optin = attr(CU_DEVICE_ATTRIBUTE_MAX_SHARED_MEMORY_PER_BLOCK_OPTIN)?;
            // The device's state retains the context, here if no one used the device yet.
            let state = device_state(device);
            state.context(api).map_err(|(_, why)| why)?;
            Ok(Arc::new(Self { ordinal, arch, sm_count, max_shared_optin, ctx: Arc::new(Primary { api, state }) }))
        }
    }

    pub fn create_event(&self) -> Result<PtxEvent, String> {
        let _current = self.ctx.enter_fast()?;
        let mut event = null_mut();
        self.ctx.api.check(unsafe { (self.ctx.api.event_create)(&mut event, 0) }, "cuEventCreate")?;
        Ok(PtxEvent { event, valid: self.ctx.resets(), ctx: self.ctx.clone() })
    }

    pub fn record_event(&self, ev: &PtxEvent, stream: CUstream) -> Result<(), String> {
        if !std::ptr::eq(ev.ctx.state, self.ctx.state) { return Err("CUDA event belongs to another device".into()) }
        // An event from before a reset went with its context.
        if ev.valid != self.ctx.resets() { return Err("CUDA event predates a device reset".into()) }
        let _current = self.ctx.enter_fast()?;
        self.ctx.api.check(unsafe { (self.ctx.api.event_record)(ev.event, stream) }, "cuEventRecord")
    }

    pub fn elapsed_ms(&self, start: &PtxEvent, end: &PtxEvent) -> Result<f32, String> {
        if !std::ptr::eq(start.ctx.state, self.ctx.state) || !std::ptr::eq(end.ctx.state, self.ctx.state) {
            return Err("CUDA timing events belong to another device".into())
        }
        if start.valid != self.ctx.resets() || end.valid != self.ctx.resets() {
            return Err("CUDA timing events predate a device reset".into())
        }
        let _current = self.ctx.enter_fast()?;
        let mut ms = 0.0;
        self.ctx.api.check(unsafe { (self.ctx.api.event_sync)(end.event) }, "cuEventSynchronize")?;
        self.ctx.api.check(unsafe { (self.ctx.api.event_elapsed)(&mut ms, start.event, end.event) }, "cuEventElapsedTime")?;
        Ok(ms)
    }

    pub fn make_current(&self) -> Result<(), String> {
        let c = &self.ctx;
        c.api.check(unsafe { (c.api.current)(c.ctx()?) }, "cuCtxSetCurrent")
    }

    pub fn load_ptx(&self, name: &str, compiled: &CompiledKernel) -> Result<PtxModule, String> {
        let KernelCode::Ptx(text) = &compiled.code else {
            return Err(format!("{name}: expected PTX code"));
        };
        let dynamic = compiled.layout.dynamic_shared_bytes;
        if dynamic > self.max_shared_optin {
            return Err(format!(
                "{name} needs {dynamic} shared bytes, device supports {}",
                self.max_shared_optin
            ));
        }
        let text = CString::new(text.as_bytes()).map_err(|e| e.to_string())?;
        let _current = self.ctx.enter()?;
        let loaded = Arc::new(Loaded {
            name: name.into(),
            text,
            dynamic_shared_bytes: dynamic,
            module: AtomicPtr::default(),
            func: AtomicPtr::default(),
            valid: AtomicU64::new(0),
        });
        loaded.load(self.ctx.api, self.ctx.resets()).map_err(|(_, why)| why)?;
        self.ctx.state.modules.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(&loaded));
        Ok(PtxModule { loaded, layout: compiled.layout.clone(), ctx: self.ctx.clone() })
    }

    pub fn alloc(&self, bytes: usize) -> Result<CUdeviceptr, String> {
        let _current = self.ctx.enter()?;
        let mut ptr = 0;
        self.ctx.api.check(unsafe { (self.ctx.api.alloc)(&mut ptr, bytes) }, "cuMemAlloc")?;
        Ok(ptr)
    }

    pub fn free(&self, ptr: CUdeviceptr) -> Result<(), String> {
        let _current = self.ctx.enter()?;
        self.ctx.api.check(unsafe { (self.ctx.api.free)(ptr) }, "cuMemFree")
    }

    // The async driver ABI requires pinned host memory. Complete the copy
    // before returning to safe Rust, whose slice borrow ends at that point.
    fn pinned(
        &self,
        bytes: usize,
        copy: impl FnOnce(*mut c_void, &DriverApi) -> Result<(), String>,
    ) -> Result<(), String> {
        if bytes == 0 {
            return Ok(());
        }
        let _current = self.ctx.enter()?;
        let api = self.ctx.api;
        let mut host = null_mut();
        api.check(unsafe { (api.alloc_host)(&mut host, bytes) }, "cuMemAllocHost")?;
        let result = copy(host, api);
        let release = api.check(unsafe { (api.free_host)(host) }, "cuMemFreeHost");
        result.and(release)
    }

    pub fn upload(&self, dst: CUdeviceptr, src: &[u8], stream: CUstream) -> Result<(), String> {
        self.pinned(src.len(), |host, api| unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), host.cast(), src.len());
            api.check((api.upload)(dst, host, src.len(), stream), "cuMemcpyHtoDAsync")?;
            api.check((api.sync)(stream), "cuStreamSynchronize")
        })
    }

    pub fn download(&self, dst: &mut [u8], src: CUdeviceptr, stream: CUstream) -> Result<(), String> {
        self.pinned(dst.len(), |host, api| unsafe {
            api.check((api.download)(host, src, dst.len(), stream), "cuMemcpyDtoHAsync")?;
            api.check((api.sync)(stream), "cuStreamSynchronize")?;
            std::ptr::copy_nonoverlapping(host.cast(), dst.as_mut_ptr(), dst.len());
            Ok(())
        })
    }

    pub fn memset_u8(&self, dst: CUdeviceptr, val: u8, bytes: usize, stream: CUstream) -> Result<(), String> {
        let _current = self.ctx.enter()?;
        self.ctx.api.check(unsafe { (self.ctx.api.memset)(dst, val, bytes, stream) }, "cuMemsetD8Async")
    }

    pub fn sync_stream(&self, stream: CUstream) -> Result<(), String> {
        let _current = self.ctx.enter()?;
        self.ctx.api.check(unsafe { (self.ctx.api.sync)(stream) }, "cuStreamSynchronize")
    }
}

/// A module as the driver holds it, with the text that loads it again after a reset.
struct Loaded {
    name: String,
    text: CString,
    dynamic_shared_bytes: u32,
    module: AtomicPtr<c_void>,
    func: AtomicPtr<c_void>,
    /// The device's reset count the two handles are good for.
    valid: AtomicU64,
}

impl Loaded {
    /// Loads the module into the current context, for a device at `resets` resets.
    fn load(&self, api: &DriverApi, resets: u64) -> Result<(), Failure> {
        let mut log = [0u8; 8192];
        let mut keys = [CU_JIT_ERROR_LOG_BUFFER, CU_JIT_ERROR_LOG_BUFFER_SIZE_BYTES];
        let mut values = [log.as_mut_ptr().cast(), log.len() as *mut c_void];
        unsafe {
            let mut module: CUmodule = null_mut();
            let status = (api.module)(
                &mut module,
                self.text.as_ptr().cast(),
                keys.len() as u32,
                keys.as_mut_ptr(),
                values.as_mut_ptr(),
            );
            if let Err((status, why)) = api.status(status, "cuModuleLoadDataEx") {
                let end = log.iter().position(|b| *b == 0).unwrap_or(log.len());
                return Err((status, format!("{}: {why}: {}", self.name, String::from_utf8_lossy(&log[..end]))));
            }
            let mut func: CUfunction = null_mut();
            let mut made = api.status((api.function)(&mut func, module, c"kernel_main".as_ptr()), "cuModuleGetFunction");
            if made.is_ok() && self.dynamic_shared_bytes > 0 {
                made = api.status(
                    (api.set_attribute)(
                        func,
                        CU_FUNC_ATTRIBUTE_MAX_DYNAMIC_SHARED_SIZE_BYTES,
                        self.dynamic_shared_bytes as i32,
                    ),
                    "cuFuncSetAttribute",
                );
            }
            if let Err(failure) = made {
                (api.unload)(module);
                return Err(failure);
            }
            self.module.store(module, Ordering::Release);
            self.func.store(func, Ordering::Release);
            self.valid.store(resets, Ordering::Release);
            Ok(())
        }
    }
}

pub struct PtxModule {
    loaded: Arc<Loaded>,
    pub layout: ComputeLayout,
    ctx: Arc<Primary>,
}

// The module is immutable after loading; launch arguments are per dispatch.
unsafe impl Send for PtxModule {}
unsafe impl Sync for PtxModule {}
impl Drop for PtxModule {
    fn drop(&mut self) {
        let mine = Arc::as_ptr(&self.loaded);
        self.ctx.state.modules.lock().unwrap_or_else(|e| e.into_inner()).retain(|module| !std::ptr::eq(module.as_ptr(), mine));
        // A module from before a reset went with its context.
        if self.loaded.valid.load(Ordering::Acquire) != self.ctx.resets() {
            return;
        }
        if let Ok(_current) = self.ctx.enter() {
            unsafe {
                (self.ctx.api.unload)(self.loaded.module.load(Ordering::Acquire));
            }
        }
    }
}
impl PtxModule {
    /// Resident blocks per SM for this kernel's workgroup and dynamic shared allocation.
    pub fn max_active_blocks_per_sm(&self, dynamic_smem_bytes: usize) -> Result<u32, String> {
        let _current = self.ctx.enter_fast()?;
        let [x, y, z] = self.layout.workgroup;
        let block_size = (x * y * z) as i32;
        let mut blocks = 0;
        self.ctx.api.check(unsafe {
            (self.ctx.api.occupancy_max_active_blocks)(&mut blocks, self.func(), block_size, dynamic_smem_bytes)
        }, "cuOccupancyMaxActiveBlocksPerMultiprocessor")?;
        Ok(blocks.max(0) as u32)
    }

    /// The kernel's entry. Read it with the context entered: entering is what loads the
    /// module again after a reset.
    fn func(&self) -> CUfunction {
        self.loaded.func.load(Ordering::Acquire)
    }

    pub fn args(&self) -> PtxArgs<'_> {
        PtxArgs { kernel: self, bytes: vec![0; self.layout.push_size as usize] }
    }

    /// # Safety
    /// The stream must belong to this context. Every address in the argument
    /// block must stay valid for all kernel accesses until execution finishes.
    pub unsafe fn launch(&self, args: &PtxArgs<'_>, grid: [u32; 3], stream: CUstream) -> Result<(), String> {
        if !std::ptr::eq(args.kernel, self) {
            return Err("PTX arguments belong to another module".into());
        }
        let _current = self.ctx.enter_fast()?;
        let [x, y, z] = self.layout.workgroup;
        let mut size = args.bytes.len();
        let mut extra = [
            CU_LAUNCH_PARAM_BUFFER_POINTER,
            args.bytes.as_ptr() as *mut _,
            CU_LAUNCH_PARAM_BUFFER_SIZE,
            (&mut size as *mut usize).cast(),
            CU_LAUNCH_PARAM_END,
        ];
        let extra = if size == 0 { null_mut() } else { extra.as_mut_ptr() };
        self.ctx.api.check(
            (self.ctx.api.launch)(
                self.func(),
                grid[0],
                grid[1],
                grid[2],
                x,
                y,
                z,
                self.layout.dynamic_shared_bytes,
                stream,
                null_mut(),
                extra,
            ),
            "cuLaunchKernel",
        )
    }
}

pub struct PtxArgs<'a> {
    kernel: &'a PtxModule,
    bytes: Vec<u8>,
}
impl PtxArgs<'_> {
    fn set(mut self, name: &str, bytes: &[u8], matches: impl FnOnce(ComputeSlotKind) -> bool) -> Self {
        if let Some(slot) = self.kernel.layout.slot(LiveId::from_str(name)) {
            assert!(
                matches(slot.kind) && slot.size as usize == bytes.len(),
                "wrong PTX argument type for {name}"
            );
            let at = slot.offset as usize;
            self.bytes[at..at + bytes.len()].copy_from_slice(bytes);
        }
        self
    }
    pub fn buffer(self, name: &str, ptr: CUdeviceptr) -> Self {
        self.set(name, &ptr.to_le_bytes(), |k| matches!(k, ComputeSlotKind::Buffer { .. }))
    }
    pub fn u32(self, name: &str, v: u32) -> Self {
        use makepad_script::shader_ir::IrScalar;
        self.set(name, &v.to_le_bytes(), |k| {
            matches!(k, ComputeSlotKind::Param { scalar: IrScalar::U32 | IrScalar::I32, lanes: 1 })
        })
    }
    pub fn i32(self, name: &str, v: i32) -> Self {
        self.u32(name, v as u32)
    }
    pub fn u64(self, name: &str, v: u64) -> Self {
        use makepad_script::shader_ir::IrScalar;
        self.set(name, &v.to_le_bytes(), |k| {
            matches!(k, ComputeSlotKind::Param { scalar: IrScalar::U64 | IrScalar::I64, lanes: 1 })
        })
    }
    pub fn i64(self, name: &str, v: i64) -> Self {
        self.u64(name, v as u64)
    }
    pub fn f32(self, name: &str, v: f32) -> Self {
        self.set(name, &v.to_le_bytes(), |k| {
            matches!(k, ComputeSlotKind::Param { scalar: makepad_script::shader_ir::IrScalar::F32, lanes: 1 })
        })
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}
