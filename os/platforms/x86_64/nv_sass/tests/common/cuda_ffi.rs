//! Test-only loader of the NVIDIA driver library (`libcuda.so.1`), opened at run time with
//! `dlopen`. It is the oracle of the live tests and the calibration probe: it loads a CUBIN
//! this crate emits (`cuModuleLoadData`), a PTX kernel of the existing PTX backend
//! (`cuModuleLoadDataEx`), or links a PTX micro-kernel to the driver's own CUBIN (`cuLink*`, the
//! probe only), and launches kernels. The compiler (`src/`) never loads it.
#![allow(dead_code)]

use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::sync::{Mutex, MutexGuard, OnceLock};

type CuResult = c_int;
type Ctx = *mut c_void;
type Module = *mut c_void;
type Function = *mut c_void;
type Event = *mut c_void;
type LinkState = *mut c_void;

#[cfg_attr(target_os = "linux", link(name = "dl"))]
extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}
const RTLD_NOW: c_int = 2;

pub const CUDA_ERROR_INVALID_IMAGE: i32 = 200;
pub const CUDA_ERROR_NO_BINARY_FOR_GPU: i32 = 209;
pub const CUDA_ERROR_ILLEGAL_INSTRUCTION: i32 = 715;

const CU_JIT_INFO_LOG_BUFFER: c_int = 3;
const CU_JIT_INFO_LOG_BUFFER_SIZE_BYTES: c_int = 4;
const CU_JIT_ERROR_LOG_BUFFER: c_int = 5;
const CU_JIT_ERROR_LOG_BUFFER_SIZE_BYTES: c_int = 6;
const CU_JIT_INPUT_PTX: c_int = 1;
const CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR: c_int = 75;
const CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR: c_int = 76;
const CU_FUNC_ATTRIBUTE_NUM_REGS: c_int = 4;
const CU_FUNC_ATTRIBUTE_MAX_DYNAMIC_SHARED_SIZE_BYTES: c_int = 8;

struct Api {
    event_create: unsafe extern "C" fn(*mut Event, c_uint) -> CuResult,
    event_record: unsafe extern "C" fn(Event, *mut c_void) -> CuResult,
    event_sync: unsafe extern "C" fn(Event) -> CuResult,
    event_elapsed: unsafe extern "C" fn(*mut f32, Event, Event) -> CuResult,
    event_destroy: unsafe extern "C" fn(Event) -> CuResult,
    init: unsafe extern "C" fn(c_uint) -> CuResult,
    device_get: unsafe extern "C" fn(*mut c_int, c_int) -> CuResult,
    device_attribute: unsafe extern "C" fn(*mut c_int, c_int, c_int) -> CuResult,
    device_name: unsafe extern "C" fn(*mut c_char, c_int, c_int) -> CuResult,
    primary_retain: unsafe extern "C" fn(*mut Ctx, c_int) -> CuResult,
    ctx_set_current: unsafe extern "C" fn(Ctx) -> CuResult,
    ctx_synchronize: unsafe extern "C" fn() -> CuResult,
    error_name: unsafe extern "C" fn(CuResult, *mut *const c_char) -> CuResult,
    mem_alloc: unsafe extern "C" fn(*mut u64, usize) -> CuResult,
    mem_free: unsafe extern "C" fn(u64) -> CuResult,
    htod: unsafe extern "C" fn(u64, *const c_void, usize) -> CuResult,
    dtoh: unsafe extern "C" fn(*mut c_void, u64, usize) -> CuResult,
    module_load_data: unsafe extern "C" fn(*mut Module, *const c_void) -> CuResult,
    module_load_data_ex:
        unsafe extern "C" fn(*mut Module, *const c_void, c_uint, *mut c_int, *mut *mut c_void) -> CuResult,
    module_unload: unsafe extern "C" fn(Module) -> CuResult,
    module_get_function: unsafe extern "C" fn(*mut Function, Module, *const c_char) -> CuResult,
    func_get_attribute: unsafe extern "C" fn(*mut c_int, c_int, Function) -> CuResult,
    func_set_attribute: unsafe extern "C" fn(Function, c_int, c_int) -> CuResult,
    max_active_blocks: unsafe extern "C" fn(*mut c_int, Function, c_int, usize) -> CuResult,
    launch: unsafe extern "C" fn(
        Function, c_uint, c_uint, c_uint, c_uint, c_uint, c_uint, c_uint, *mut c_void,
        *mut *mut c_void, *mut *mut c_void,
    ) -> CuResult,
    link_create: unsafe extern "C" fn(c_uint, *mut c_int, *mut *mut c_void, *mut LinkState) -> CuResult,
    link_add_data: unsafe extern "C" fn(
        LinkState, c_int, *mut c_void, usize, *const c_char, c_uint, *mut c_int, *mut *mut c_void,
    ) -> CuResult,
    link_complete: unsafe extern "C" fn(LinkState, *mut *mut c_void, *mut usize) -> CuResult,
    link_destroy: unsafe extern "C" fn(LinkState) -> CuResult,
}

/// The driver, its first device and that device's primary context. Calls are serialised: a
/// fault poisons the whole context, so tests share one and report the first error.
pub struct Cuda {
    api: Api,
    ctx: Ctx,
    pub cc: (i32, i32),
    pub name: String,
}
unsafe impl Send for Cuda {}

/// A CUDA error: the call, its numeric code and the driver's name for it.
#[derive(Debug, Clone)]
pub struct CuError {
    pub call: &'static str,
    pub code: i32,
    pub name: String,
}
impl std::fmt::Display for CuError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed: {} ({})", self.call, self.name, self.code)
    }
}

pub struct Kernel {
    module: Module,
    func: Function,
}

/// The process's driver (None when no libcuda or no device: the live tests then skip).
pub fn cuda() -> Option<MutexGuard<'static, Cuda>> {
    static CUDA: OnceLock<Option<Mutex<Cuda>>> = OnceLock::new();
    let cell = CUDA.get_or_init(|| match Cuda::open() {
        Ok(c) => Some(Mutex::new(c)),
        Err(e) => {
            eprintln!("cuda_ffi: no CUDA device: {e}");
            None
        }
    });
    cell.as_ref().map(|m| m.lock().unwrap_or_else(|p| p.into_inner()))
}

unsafe fn sym<T>(lib: *mut c_void, name: &str) -> Result<T, String> {
    let c = CString::new(name).unwrap();
    let p = dlsym(lib, c.as_ptr());
    if p.is_null() {
        return Err(format!("libcuda.so.1 has no {name}"));
    }
    Ok(std::mem::transmute_copy::<*mut c_void, T>(&p))
}

impl Cuda {
    fn open() -> Result<Cuda, String> {
        unsafe {
            let lib = dlopen(c"libcuda.so.1".as_ptr(), RTLD_NOW);
            if lib.is_null() {
                return Err("dlopen(libcuda.so.1) failed".into());
            }
            let api = Api {
                event_create: sym(lib, "cuEventCreate")?,
                event_record: sym(lib, "cuEventRecord")?,
                event_sync: sym(lib, "cuEventSynchronize")?,
                event_elapsed: sym(lib, "cuEventElapsedTime")?,
                event_destroy: sym(lib, "cuEventDestroy_v2")?,
                init: sym(lib, "cuInit")?,
                device_get: sym(lib, "cuDeviceGet")?,
                device_attribute: sym(lib, "cuDeviceGetAttribute")?,
                device_name: sym(lib, "cuDeviceGetName")?,
                primary_retain: sym(lib, "cuDevicePrimaryCtxRetain")?,
                ctx_set_current: sym(lib, "cuCtxSetCurrent")?,
                ctx_synchronize: sym(lib, "cuCtxSynchronize")?,
                error_name: sym(lib, "cuGetErrorName")?,
                mem_alloc: sym(lib, "cuMemAlloc_v2")?,
                mem_free: sym(lib, "cuMemFree_v2")?,
                htod: sym(lib, "cuMemcpyHtoD_v2")?,
                dtoh: sym(lib, "cuMemcpyDtoH_v2")?,
                module_load_data: sym(lib, "cuModuleLoadData")?,
                module_load_data_ex: sym(lib, "cuModuleLoadDataEx")?,
                module_unload: sym(lib, "cuModuleUnload")?,
                module_get_function: sym(lib, "cuModuleGetFunction")?,
                func_get_attribute: sym(lib, "cuFuncGetAttribute")?,
                func_set_attribute: sym(lib, "cuFuncSetAttribute")?,
                max_active_blocks: sym(lib, "cuOccupancyMaxActiveBlocksPerMultiprocessor")?,
                launch: sym(lib, "cuLaunchKernel")?,
                link_create: sym(lib, "cuLinkCreate_v2")?,
                link_add_data: sym(lib, "cuLinkAddData_v2")?,
                link_complete: sym(lib, "cuLinkComplete")?,
                link_destroy: sym(lib, "cuLinkDestroy")?,
            };
            let mut cuda = Cuda { api, ctx: std::ptr::null_mut(), cc: (0, 0), name: String::new() };
            cuda.check((cuda.api.init)(0), "cuInit").map_err(|e| e.to_string())?;
            let mut dev = 0;
            cuda.check((cuda.api.device_get)(&mut dev, 0), "cuDeviceGet").map_err(|e| e.to_string())?;
            let (mut major, mut minor) = (0, 0);
            cuda.check((cuda.api.device_attribute)(&mut major, CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR, dev), "cuDeviceGetAttribute")
                .map_err(|e| e.to_string())?;
            cuda.check((cuda.api.device_attribute)(&mut minor, CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR, dev), "cuDeviceGetAttribute")
                .map_err(|e| e.to_string())?;
            cuda.cc = (major, minor);
            let mut name = [0 as c_char; 256];
            cuda.check((cuda.api.device_name)(name.as_mut_ptr(), 256, dev), "cuDeviceGetName").map_err(|e| e.to_string())?;
            cuda.name = CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned();
            let mut ctx = std::ptr::null_mut();
            cuda.check((cuda.api.primary_retain)(&mut ctx, dev), "cuDevicePrimaryCtxRetain").map_err(|e| e.to_string())?;
            cuda.ctx = ctx;
            Ok(cuda)
        }
    }

    fn check(&self, r: CuResult, call: &'static str) -> Result<(), CuError> {
        if r == 0 {
            return Ok(());
        }
        let mut s: *const c_char = std::ptr::null();
        let name = unsafe {
            if (self.api.error_name)(r, &mut s) == 0 && !s.is_null() {
                CStr::from_ptr(s).to_string_lossy().into_owned()
            } else {
                "CUDA_ERROR_UNKNOWN".into()
            }
        };
        Err(CuError { call, code: r, name })
    }

    fn current(&self) -> Result<(), CuError> {
        self.check(unsafe { (self.api.ctx_set_current)(self.ctx) }, "cuCtxSetCurrent")
    }

    /// Links one PTX module with the driver's JIT and returns the driver's CUBIN (the probe's
    /// bit oracle; never used by the compiler).
    pub fn link_ptx(&self, ptx: &str) -> Result<Vec<u8>, String> {
        self.link_ptx_with_level(ptx, None)
    }

    /// The calibration probe can vary the driver's optimization level for the same PTX.
    pub fn link_ptx_with_level(&self, ptx: &str, level: Option<u32>) -> Result<Vec<u8>, String> {
        const CU_JIT_OPTIMIZATION_LEVEL: c_int = 7;
        if level.is_some_and(|n| n > 4) {
            return Err("driver optimization level must be in 0..=4".into());
        }
        self.current().map_err(|e| e.to_string())?;
        let mut err_log = vec![0u8; 16384];
        let mut info_log = vec![0u8; 16384];
        let mut opts =
            vec![CU_JIT_ERROR_LOG_BUFFER, CU_JIT_ERROR_LOG_BUFFER_SIZE_BYTES, CU_JIT_INFO_LOG_BUFFER, CU_JIT_INFO_LOG_BUFFER_SIZE_BYTES];
        let mut vals = vec![
            err_log.as_mut_ptr() as *mut c_void,
            err_log.len() as *mut c_void,
            info_log.as_mut_ptr() as *mut c_void,
            info_log.len() as *mut c_void,
        ];
        if let Some(level) = level {
            opts.push(CU_JIT_OPTIMIZATION_LEVEL);
            vals.push(level as usize as *mut c_void);
        }
        unsafe {
            let mut state = std::ptr::null_mut();
            self.check((self.api.link_create)(opts.len() as c_uint, opts.as_mut_ptr(), vals.as_mut_ptr(), &mut state), "cuLinkCreate_v2")
                .map_err(|e| e.to_string())?;
            let src = CString::new(ptx).unwrap();
            let r = (self.api.link_add_data)(state, CU_JIT_INPUT_PTX, src.as_ptr() as *mut c_void, ptx.len() + 1,
                c"probe.ptx".as_ptr(), 0, std::ptr::null_mut(), std::ptr::null_mut());
            let log = |buf: &[u8]| String::from_utf8_lossy(&buf[..buf.iter().position(|&b| b == 0).unwrap_or(0)]).into_owned();
            if let Err(e) = self.check(r, "cuLinkAddData_v2") {
                (self.api.link_destroy)(state);
                return Err(format!("{e}: {}", log(&err_log)));
            }
            let mut cubin = std::ptr::null_mut();
            let mut size = 0usize;
            let r = (self.api.link_complete)(state, &mut cubin, &mut size);
            if let Err(e) = self.check(r, "cuLinkComplete") {
                (self.api.link_destroy)(state);
                return Err(format!("{e}: {}", log(&err_log)));
            }
            let out = std::slice::from_raw_parts(cubin as *const u8, size).to_vec();
            (self.api.link_destroy)(state);
            Ok(out)
        }
    }

    /// Loads a raw CUBIN image (no PTX, no JIT) and finds `entry`.
    pub fn load_cubin(&self, image: &[u8], entry: &str) -> Result<Kernel, CuError> {
        self.current()?;
        // the driver reads the image through an aligned pointer
        let words: Vec<u64> = image.chunks(8).map(|c| {
            let mut b = [0u8; 8];
            b[..c.len()].copy_from_slice(c);
            u64::from_le_bytes(b)
        }).collect();
        let mut module = std::ptr::null_mut();
        self.check(unsafe { (self.api.module_load_data)(&mut module, words.as_ptr() as *const c_void) }, "cuModuleLoadData")?;
        self.function(module, entry)
    }

    /// Loads PTX text through the driver's JIT (the oracle side of a differential test).
    pub fn load_ptx(&self, ptx: &str, entry: &str) -> Result<Kernel, String> {
        self.current().map_err(|e| e.to_string())?;
        let src = CString::new(ptx).unwrap();
        let mut err_log = vec![0u8; 16384];
        let mut opts = [CU_JIT_ERROR_LOG_BUFFER, CU_JIT_ERROR_LOG_BUFFER_SIZE_BYTES];
        let mut vals = [err_log.as_mut_ptr() as *mut c_void, err_log.len() as *mut c_void];
        let mut module = std::ptr::null_mut();
        let r = unsafe {
            (self.api.module_load_data_ex)(&mut module, src.as_ptr() as *const c_void, 2, opts.as_mut_ptr(), vals.as_mut_ptr())
        };
        if let Err(e) = self.check(r, "cuModuleLoadDataEx") {
            let n = err_log.iter().position(|&b| b == 0).unwrap_or(0);
            return Err(format!("{e}: {}", String::from_utf8_lossy(&err_log[..n])));
        }
        self.function(module, entry).map_err(|e| e.to_string())
    }

    fn function(&self, module: Module, entry: &str) -> Result<Kernel, CuError> {
        let name = CString::new(entry).unwrap();
        let mut func = std::ptr::null_mut();
        if let Err(e) = self.check(unsafe { (self.api.module_get_function)(&mut func, module, name.as_ptr()) }, "cuModuleGetFunction") {
            unsafe { (self.api.module_unload)(module) };
            return Err(e);
        }
        Ok(Kernel { module, func })
    }

    pub fn unload(&self, k: Kernel) {
        let _ = self.current();
        unsafe { (self.api.module_unload)(k.module) };
    }

    pub fn num_regs(&self, k: &Kernel) -> Result<i32, CuError> {
        let mut v = 0;
        self.check(unsafe { (self.api.func_get_attribute)(&mut v, CU_FUNC_ATTRIBUTE_NUM_REGS, k.func) }, "cuFuncGetAttribute")?;
        Ok(v)
    }

    /// Driver occupancy limit for this function, block size and dynamic shared allocation.
    pub fn max_active_blocks_per_sm(&self, k: &Kernel, threads: i32, shared: u32) -> Result<i32, CuError> {
        self.current()?;
        let mut blocks = 0;
        // SAFETY: the module owning k is loaded and the output lives through this synchronous query.
        self.check(unsafe { (self.api.max_active_blocks)(&mut blocks, k.func, threads, shared as usize) },
            "cuOccupancyMaxActiveBlocksPerMultiprocessor")?;
        Ok(blocks)
    }

    pub fn alloc(&self, bytes: usize) -> Result<u64, CuError> {
        self.current()?;
        let mut p = 0u64;
        self.check(unsafe { (self.api.mem_alloc)(&mut p, bytes.max(4)) }, "cuMemAlloc_v2")?;
        Ok(p)
    }
    pub fn free(&self, p: u64) {
        let _ = self.current();
        unsafe { (self.api.mem_free)(p) };
    }
    pub fn upload(&self, dst: u64, src: &[u8]) -> Result<(), CuError> {
        self.current()?;
        self.check(unsafe { (self.api.htod)(dst, src.as_ptr() as *const c_void, src.len()) }, "cuMemcpyHtoD_v2")
    }
    pub fn download(&self, src: u64, dst: &mut [u8]) -> Result<(), CuError> {
        self.current()?;
        self.check(unsafe { (self.api.dtoh)(dst.as_mut_ptr() as *mut c_void, src, dst.len()) }, "cuMemcpyDtoH_v2")
    }

    /// Launches with the packed parameter block (`CU_LAUNCH_PARAM_BUFFER_POINTER`: the bytes
    /// land verbatim in the kernel's parameter constant bank) and waits for it.
    pub fn launch(&self, k: &Kernel, grid: [u32; 3], block: [u32; 3], dyn_shared: u32, params: &[u8]) -> Result<(), CuError> {
        self.enqueue(k, grid, block, dyn_shared, params)?;
        self.check(unsafe { (self.api.ctx_synchronize)() }, "cuCtxSynchronize")
    }

    fn enqueue(&self, k: &Kernel, grid: [u32; 3], block: [u32; 3], dyn_shared: u32, params: &[u8]) -> Result<(), CuError> {
        self.current()?;
        if dyn_shared > 48 * 1024 {
            self.check(unsafe { (self.api.func_set_attribute)(k.func, CU_FUNC_ATTRIBUTE_MAX_DYNAMIC_SHARED_SIZE_BYTES, dyn_shared as c_int) }, "cuFuncSetAttribute")?;
        }
        let mut buf = params.to_vec();
        let mut size = buf.len();
        let mut extra: [*mut c_void; 5] = [
            1 as *mut c_void,
            buf.as_mut_ptr() as *mut c_void,
            2 as *mut c_void,
            &mut size as *mut usize as *mut c_void,
            std::ptr::null_mut(),
        ];
        let extra_ptr = if params.is_empty() { std::ptr::null_mut() } else { extra.as_mut_ptr() };
        self.check(unsafe {
            (self.api.launch)(k.func, grid[0], grid[1], grid[2], block[0], block[1], block[2], dyn_shared,
                std::ptr::null_mut(), std::ptr::null_mut(), extra_ptr)
        }, "cuLaunchKernel")
    }

    pub fn launch_timed_ms(&self, k: &Kernel, grid: [u32; 3], block: [u32; 3], shared: u32, params: &[u8]) -> Result<f32, CuError> {
        self.current()?;
        let mut start = std::ptr::null_mut();
        let mut stop = std::ptr::null_mut();
        unsafe {
            self.check((self.api.event_create)(&mut start, 0), "cuEventCreate")?;
            let result = (|| {
                self.check((self.api.event_create)(&mut stop, 0), "cuEventCreate")?;
                for _ in 0..5 {
                    self.enqueue(k, grid, block, shared, params)?;
                }
                let mut times = [0f32; 20];
                for t in &mut times {
                    self.check((self.api.event_record)(start, std::ptr::null_mut()), "cuEventRecord")?;
                    self.enqueue(k, grid, block, shared, params)?;
                    self.check((self.api.event_record)(stop, std::ptr::null_mut()), "cuEventRecord")?;
                    self.check((self.api.event_sync)(stop), "cuEventSynchronize")?;
                    self.check((self.api.event_elapsed)(t, start, stop), "cuEventElapsedTime")?;
                }
                times.sort_by(f32::total_cmp);
                Ok((times[9] + times[10]) * 0.5)
            })();
            if !stop.is_null() {
                (self.api.event_destroy)(stop);
            }
            (self.api.event_destroy)(start);
            result
        }
    }
}
