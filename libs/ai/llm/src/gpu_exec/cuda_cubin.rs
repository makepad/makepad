//! Loading an nv_sass image on the primary context already held by the PTX driver.
use super::{GpuResult, KernelArg, Launch};
use super::sass_cubin::{Cubin, KernelLayout};
use makepad_ai_cuda::{cudaStream_t, ptx_driver::{self, PtxDevice}};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr::{null_mut, NonNull};
use std::sync::{Arc, OnceLock};

type Handle = *mut c_void;
type Load = unsafe extern "C" fn(*mut Handle, *const c_char) -> i32;
type Unload = unsafe extern "C" fn(Handle) -> i32;
type Function = unsafe extern "C" fn(*mut Handle, Handle, *const c_char) -> i32;
type SetAttribute = unsafe extern "C" fn(Handle, i32, i32) -> i32;
type Run = unsafe extern "C" fn(Handle, u32, u32, u32, u32, u32, u32, u32, Handle, *mut Handle, *mut Handle) -> i32;

#[link(name = "dl")]
extern "C" {
    fn memfd_create(name: *const c_char, flags: u32) -> c_int;
    fn dlopen(name: *const c_char, flags: c_int) -> Handle;
    fn dlsym(lib: Handle, name: *const c_char) -> Handle;
    fn dlclose(lib: Handle) -> c_int;
}

struct Api {
    load: Load,
    unload: Unload,
    function: Function,
    set_attribute: SetAttribute,
    run: Run,
}

impl Api {
    fn get() -> GpuResult<&'static Api> {
        static API: OnceLock<GpuResult<Api>> = OnceLock::new();
        API.get_or_init(|| {
            // SAFETY: all names are terminated static C strings. A successful
            // lookup keeps this library open for the life of its function table.
            let lib = unsafe { dlopen(c"libcuda.so.1".as_ptr(), 2) };
            if lib.is_null() { return Err("could not load libcuda.so.1".into()) }
            let lookup = |name: &CStr| {
                // SAFETY: lib is the open CUDA driver and name is NUL-terminated.
                NonNull::new(unsafe { dlsym(lib, name.as_ptr()) })
                    .ok_or_else(|| format!("CUDA driver lacks {}", name.to_string_lossy()))
            };
            macro_rules! symbol {
                ($name:expr, $ty:ty) => {{
                    let address = lookup($name)?.as_ptr();
                    // SAFETY: each CUDA symbol below has the named Linux driver ABI.
                    unsafe { std::mem::transmute::<Handle, $ty>(address) }
                }};
            }
            let result = (|| Ok(Api {
                load: symbol!(c"cuModuleLoad", Load),
                unload: symbol!(c"cuModuleUnload", Unload),
                function: symbol!(c"cuModuleGetFunction", Function),
                set_attribute: symbol!(c"cuFuncSetAttribute", SetAttribute),
                run: symbol!(c"cuLaunchKernel", Run),
            }))();
            if result.is_err() {
                // SAFETY: no symbol has escaped this unsuccessful load.
                unsafe { dlclose(lib); }
            }
            result
        }).as_ref().map_err(Clone::clone)
    }
}

fn check(code: i32, op: &str) -> GpuResult<()> {
    if code == 0 { Ok(()) } else { Err(format!("{op}: CUDA driver error {code}")) }
}

pub(super) struct CubinModule {
    api: &'static Api,
    device: Arc<PtxDevice>,
    module: Handle,
    function: Handle,
    layout: KernelLayout,
}

impl CubinModule {
    pub(super) fn load(image: Cubin, device: Arc<PtxDevice>) -> GpuResult<Self> {
        if image.layout.shared_mem > device.max_shared_optin { return Err("CUBIN shared memory exceeds the device limit".into()) }
        let symbol = CString::new(image.symbol).map_err(|why| why.to_string())?;
        let api = Api::get()?;
        device.make_current()?;
        let mut module = null_mut();
        // cuModuleLoadData has no byte-count argument. Let the driver read a
        // bounded file so even a truncated image cannot overrun a Rust slice.
        // SAFETY: constant, terminated name, MFD_CLOEXEC, and no borrowed fd.
        let fd = unsafe { memfd_create(c"splash-cubin".as_ptr(), 1) };
        if fd < 0 { return Err(std::io::Error::last_os_error().to_string()) }
        // SAFETY: memfd_create returned a new descriptor owned by this scope.
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.write_all(&image.elf).map_err(|why| why.to_string())?;
        let path = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(|why| why.to_string())?;
        // SAFETY: the file and path live through the synchronous load operation.
        unsafe { check((api.load)(&mut module, path.as_ptr()), "cuModuleLoad")?; }
        let mut loaded = Self { api, device, module, function: null_mut(), layout: image.layout };
        // SAFETY: module is live and current; the function belongs to the module.
        unsafe {
            check((api.function)(&mut loaded.function, module, symbol.as_ptr()), "cuModuleGetFunction")?;
            if loaded.layout.shared_mem > 0 {
                check((api.set_attribute)(loaded.function, ptx_driver::CU_FUNC_ATTRIBUTE_MAX_DYNAMIC_SHARED_SIZE_BYTES,
                    loaded.layout.shared_mem as i32), "cuFuncSetAttribute")?;
            }
        }
        Ok(loaded)
    }

    /// # Safety
    /// The caller owns the stream and all referenced allocations in this
    /// context and keeps them live through completion, including graph replay.
    pub(super) unsafe fn launch(&self, stream: cudaStream_t, launch: Launch,
        args: &[(&str, KernelArg<'_, u64>)]) -> GpuResult<()> {
        let bytes = self.layout.pack(launch, args, |base, offset| {
            base.checked_add(offset as u64).ok_or_else(|| "CUDA address overflow".into())
        })?;
        let mut size = bytes.len();
        let mut extra = [ptx_driver::CU_LAUNCH_PARAM_BUFFER_POINTER, bytes.as_ptr() as Handle,
            ptx_driver::CU_LAUNCH_PARAM_BUFFER_SIZE, (&mut size as *mut usize).cast(), ptx_driver::CU_LAUNCH_PARAM_END];
        let [gx, gy, gz] = launch.grid;
        let [bx, by, bz] = launch.block;
        self.device.make_current()?;
        // SAFETY: the driver copies this packed ABI block during submission.
        unsafe { check((self.api.run)(self.function, gx, gy, gz, bx, by, bz, launch.shared_mem, stream, null_mut(),
            if size == 0 { null_mut() } else { extra.as_mut_ptr() }), "cuLaunchKernel") }
    }
}

impl Drop for CubinModule {
    fn drop(&mut self) {
        if self.device.make_current().is_ok() {
            // SAFETY: this module owns the unique live driver handle.
            unsafe { (self.api.unload)(self.module); }
        }
    }
}
