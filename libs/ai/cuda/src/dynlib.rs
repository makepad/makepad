//! Shared libraries loaded at run time: the NVIDIA driver (`ptx_driver`), cuBLAS
//! (`cublas_rt`) and cuDNN (`cudnn`). No build of this crate links any of them, so a
//! machine without them still builds and starts; each is looked for on its first use.
//! Nothing loaded here is ever unloaded.
//!
//! A name with a directory in it loads that file; a bare name goes through the system
//! loader's search. A null result is a failure, and [`last_error`] says why.

pub(crate) use os::*;

#[cfg(windows)]
mod os {
    use makepad_windows_sys::Win32::System::LibraryLoader::*;
    use std::cell::Cell;
    use std::ffi::{c_void, CString, OsStr};
    use std::os::windows::ffi::OsStrExt;

    const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;

    thread_local! {
        /// The system error code of this thread's last failed [`load`].
        static FAILED: Cell<i32> = const { Cell::new(0) };
    }

    /// Adds `dir` to where the loader looks for a library's dependencies, and for
    /// the libraries one loads by name later.
    pub(crate) unsafe fn set_dll_dir(dir: &std::path::Path) {
        let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
        wide.push(0);
        let _ = SetDllDirectoryW(Some(makepad_windows_sys::core::PCWSTR(wide.as_ptr())));
    }

    /// With a directory in `name`, the library's own dependencies are looked for in
    /// that directory first.
    pub(crate) unsafe fn load(name: &str) -> *mut c_void {
        let mut wide: Vec<u16> = OsStr::new(name).encode_wide().collect();
        wide.push(0);
        let flags = if name.contains('\\') || name.contains('/') {
            LOAD_WITH_ALTERED_SEARCH_PATH
        } else {
            0
        };
        match LoadLibraryExW(
            makepad_windows_sys::core::PCWSTR(wide.as_ptr()),
            None,
            LOAD_LIBRARY_FLAGS(flags),
        ) {
            Ok(module) => module.0,
            Err(_) => {
                // Read before anything else runs on this thread: the code is the
                // thread's last system error.
                FAILED.set(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
                std::ptr::null_mut()
            }
        }
    }

    pub(crate) unsafe fn sym(lib: *mut c_void, name: &str) -> *mut c_void {
        let c = CString::new(name).unwrap_or_default();
        GetProcAddress(
            makepad_windows_sys::Win32::Foundation::HMODULE(lib),
            makepad_windows_sys::core::PCSTR(c.as_ptr().cast()),
        )
        .map_or(std::ptr::null_mut(), |function| function as *mut c_void)
    }

    /// Why this thread's last [`load`] failed, in the system's words.
    pub(crate) fn last_error() -> String {
        std::io::Error::from_raw_os_error(FAILED.get()).to_string()
    }
}

#[cfg(not(windows))]
mod os {
    use std::ffi::{c_char, c_int, c_void, CStr, CString};

    const RTLD_NOW: c_int = 2;

    extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlerror() -> *const c_char;
    }

    pub(crate) unsafe fn load(name: &str) -> *mut c_void {
        let c = CString::new(name).unwrap_or_default();
        dlopen(c.as_ptr(), RTLD_NOW)
    }

    pub(crate) unsafe fn sym(lib: *mut c_void, name: &str) -> *mut c_void {
        let c = CString::new(name).unwrap_or_default();
        dlsym(lib, c.as_ptr())
    }

    /// Why this thread's last [`load`] or [`sym`] failed, in the loader's words: for a
    /// library that is there but does not load, the undefined symbol or the missing
    /// dependency it names.
    pub(crate) fn last_error() -> String {
        let text = unsafe { dlerror() };
        if text.is_null() {
            return "the loader gave no reason".into();
        }
        unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned()
    }
}
