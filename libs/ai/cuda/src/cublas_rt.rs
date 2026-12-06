//! cuBLAS and cuBLASLt, loaded at run time as the driver and cuDNN are. A build with
//! CUDA links no CUDA library and needs none on the machine that builds it; the two
//! libraries are looked for when the first entry point here is called.
//!
//! The 19 entry points keep cuBLAS's names and signatures, so no call site knows the
//! difference. Each is a wrapper over one table of addresses ([`CublasApi`]), and
//! `cublas_api!` below states every name and signature once for the table and the
//! wrapper both.
//!
//! **Where the libraries come from** ([`candidates`]), in this order, each place with
//! major 13 and then 12:
//! 1. the executable's directory;
//! 2. `MAKEPAD_CUDA_ROOT`, `CUDA_PATH`, `CUDA_HOME`, each with `lib64`,
//!    `targets/x86_64-linux/lib`, `lib` on Linux, or `bin\x64`, `bin` on Windows;
//! 3. the bare name, through the system loader;
//! 4. on Linux, `/usr/local/cuda/lib64` and `/opt/cuda/lib64`.
//!
//! **Invariants.**
//! - I1: both libraries come from the same directory and major. cuBLASLt loads first,
//!   so cuBLAS's own dependency on it resolves to that file. A place that loads
//!   cuBLASLt but not its cuBLAS leaves that cuBLASLt loaded, and no later place of the
//!   same major is tried, since its cuBLAS would bind to the stray one.
//! - I2: one attempt per process; the result is kept and nothing is unloaded.
//! - I3: 19 of 19 symbols, or the place is rejected.
//! - I4: a call costs one atomic load and one indirect call: no lock, no allocation,
//!   no environment read.
//! - I5: the build reads no file and emits no link line (`build.rs`).
//! - I6: when nothing loads, every entry point returns status 1, the reason is
//!   [`cublas_runtime`]'s and is in `CublasError`'s text; nothing panics.
//! - I7: a build without CUDA returns 100 from every entry point and loads nothing.
//!
//! The two create entry points make a context current first (`driver_rt::enter`), as
//! the CUDA runtime did for cuBLAS on a thread's first call.

use crate::driver::{
    cublasComputeType_t, cublasGemmAlgo_t, cublasHandle_t, cublasLtHandle_t, cublasLtMatmulAlgo_t,
    cublasLtMatmulDescAttributes_t, cublasLtMatmulDesc_t, cublasLtMatmulHeuristicResult_t,
    cublasLtMatmulPreferenceAttributes_t, cublasLtMatmulPreference_t, cublasLtMatrixLayout_t, cublasOperation_t,
    cublasStatus_t, cudaDataType, cudaStream_t,
};
#[cfg(makepad_ai_cuda_kernels)]
use crate::driver_rt::enter;
use crate::dynlib;
use std::ffi::{c_int, c_void};
use std::path::{Path, PathBuf};

/// The cuBLAS majors looked for: the one the toolchain installs, then the one before.
const MAJORS: [u32; 2] = [13, 12];

/// `CUBLAS_STATUS_NOT_INITIALIZED`: every entry point's answer when the libraries did
/// not load, and a create's when no context could be made current.
#[cfg(makepad_ai_cuda_kernels)]
const NOT_INITIALIZED: cublasStatus_t = 1;

/// The entry points as written in a build with CUDA, and the fail-closed stubs of
/// `cuda_rt!` in a build without. `after enter` makes a context current first.
macro_rules! cublas_wrappers {
    ($(
        $(#[$attr:meta])*
        pub fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(after $enter:ident)?;
    )*) => {
        cuda_rt! {
            $(
                $(#[$attr])*
                #[allow(clippy::too_many_arguments)]
                pub unsafe fn $name($($arg: $ty),*) -> cublasStatus_t {
                    $(
                        if $enter().is_err() {
                            return NOT_INITIALIZED;
                        }
                    )?
                    match api() {
                        Some(table) => (table.$name)($($arg),*),
                        None => NOT_INITIALIZED,
                    }
                }
            )*
        }
    };
}

/// Declares the entry points, by the library that exports each: the table
/// [`CublasApi`], how it is resolved, and the public wrappers.
macro_rules! cublas_api {
    (
        blas {$(
            $(#[$battr:meta])*
            pub fn $bname:ident($($barg:ident: $bty:ty),* $(,)?) $(after $benter:ident)?;
        )*}
        lt {$(
            $(#[$lattr:meta])*
            pub fn $lname:ident($($larg:ident: $lty:ty),* $(,)?) $(after $lenter:ident)?;
        )*}
    ) => {
        /// The cuBLAS and cuBLASLt entry points of the libraries that loaded.
        // Read only by the wrappers, which are stubs in a build without CUDA.
        #[allow(non_snake_case)]
        #[cfg_attr(not(makepad_ai_cuda_kernels), allow(dead_code))]
        pub(crate) struct CublasApi {
            /// The two files the table was resolved from.
            from: String,
            $($bname: unsafe extern "system" fn($($bty),*) -> cublasStatus_t,)*
            $($lname: unsafe extern "system" fn($($lty),*) -> cublasStatus_t,)*
        }

        impl CublasApi {
            /// Every entry point, or the first one a library lacks.
            unsafe fn resolve(blas: *mut c_void, lt: *mut c_void, from: String) -> Result<Self, String> {
                Ok(Self {
                    from,
                    $($bname: std::mem::transmute::<*mut c_void, unsafe extern "system" fn($($bty),*) -> cublasStatus_t>(
                        symbol(blas, stringify!($bname))?,
                    ),)*
                    $($lname: std::mem::transmute::<*mut c_void, unsafe extern "system" fn($($lty),*) -> cublasStatus_t>(
                        symbol(lt, stringify!($lname))?,
                    ),)*
                })
            }
        }

        cublas_wrappers! {
            $($(#[$battr])* pub fn $bname($($barg: $bty),*) $(after $benter)?;)*
            $($(#[$lattr])* pub fn $lname($($larg: $lty),*) $(after $lenter)?;)*
        }
    };
}

cublas_api! {
    blas {
        pub fn cublasCreate_v2(handle: *mut cublasHandle_t) after enter;
        pub fn cublasDestroy_v2(handle: cublasHandle_t);
        pub fn cublasSetStream_v2(handle: cublasHandle_t, stream: cudaStream_t);
        pub fn cublasSetWorkspace_v2(
            handle: cublasHandle_t,
            workspace: *mut c_void,
            workspace_size_in_bytes: usize,
        );
        pub fn cublasSgemm_v2(
            handle: cublasHandle_t,
            transa: cublasOperation_t,
            transb: cublasOperation_t,
            m: c_int,
            n: c_int,
            k: c_int,
            alpha: *const f32,
            a: *const f32,
            lda: c_int,
            b: *const f32,
            ldb: c_int,
            beta: *const f32,
            c: *mut f32,
            ldc: c_int,
        );
        pub fn cublasGemmStridedBatchedEx(
            handle: cublasHandle_t,
            transa: cublasOperation_t,
            transb: cublasOperation_t,
            m: c_int,
            n: c_int,
            k: c_int,
            alpha: *const c_void,
            a: *const c_void,
            atype: cudaDataType,
            lda: c_int,
            stride_a: i64,
            b: *const c_void,
            btype: cudaDataType,
            ldb: c_int,
            stride_b: i64,
            beta: *const c_void,
            c: *mut c_void,
            ctype: cudaDataType,
            ldc: c_int,
            stride_c: i64,
            batch_count: c_int,
            compute_type: cublasComputeType_t,
            algo: cublasGemmAlgo_t,
        );
        pub fn cublasGemmEx(
            handle: cublasHandle_t,
            transa: cublasOperation_t,
            transb: cublasOperation_t,
            m: c_int,
            n: c_int,
            k: c_int,
            alpha: *const c_void,
            a: *const c_void,
            atype: cudaDataType,
            lda: c_int,
            b: *const c_void,
            btype: cudaDataType,
            ldb: c_int,
            beta: *const c_void,
            c: *mut c_void,
            ctype: cudaDataType,
            ldc: c_int,
            compute_type: cublasComputeType_t,
            algo: cublasGemmAlgo_t,
        );
    }
    lt {
        pub fn cublasLtCreate(handle: *mut cublasLtHandle_t) after enter;
        pub fn cublasLtDestroy(handle: cublasLtHandle_t);
        pub fn cublasLtMatmulDescCreate(
            desc: *mut cublasLtMatmulDesc_t,
            compute_type: cublasComputeType_t,
            scale_type: cudaDataType,
        );
        pub fn cublasLtMatmulDescDestroy(desc: cublasLtMatmulDesc_t);
        pub fn cublasLtMatmulDescSetAttribute(
            desc: cublasLtMatmulDesc_t,
            attr: cublasLtMatmulDescAttributes_t,
            value: *const c_void,
            size_in_bytes: usize,
        );
        pub fn cublasLtMatrixLayoutCreate(
            layout: *mut cublasLtMatrixLayout_t,
            data_type: cudaDataType,
            rows: u64,
            cols: u64,
            ld: i64,
        );
        pub fn cublasLtMatrixLayoutDestroy(layout: cublasLtMatrixLayout_t);
        pub fn cublasLtMatmulPreferenceCreate(preference: *mut cublasLtMatmulPreference_t);
        pub fn cublasLtMatmulPreferenceDestroy(preference: cublasLtMatmulPreference_t);
        pub fn cublasLtMatmulPreferenceSetAttribute(
            preference: cublasLtMatmulPreference_t,
            attr: cublasLtMatmulPreferenceAttributes_t,
            value: *const c_void,
            size_in_bytes: usize,
        );
        pub fn cublasLtMatmulAlgoGetHeuristic(
            handle: cublasLtHandle_t,
            operation_desc: cublasLtMatmulDesc_t,
            a_desc: cublasLtMatrixLayout_t,
            b_desc: cublasLtMatrixLayout_t,
            c_desc: cublasLtMatrixLayout_t,
            d_desc: cublasLtMatrixLayout_t,
            preference: cublasLtMatmulPreference_t,
            requested_algo_count: c_int,
            heuristic_results: *mut cublasLtMatmulHeuristicResult_t,
            returned_algo_count: *mut c_int,
        );
        pub fn cublasLtMatmul(
            handle: cublasLtHandle_t,
            operation_desc: cublasLtMatmulDesc_t,
            alpha: *const c_void,
            a: *const c_void,
            a_desc: cublasLtMatrixLayout_t,
            b: *const c_void,
            b_desc: cublasLtMatrixLayout_t,
            beta: *const c_void,
            c: *const c_void,
            c_desc: cublasLtMatrixLayout_t,
            d: *mut c_void,
            d_desc: cublasLtMatrixLayout_t,
            algo: *const cublasLtMatmulAlgo_t,
            workspace: *mut c_void,
            workspace_size_in_bytes: usize,
            stream: cudaStream_t,
        );
    }
}

#[cfg_attr(not(makepad_ai_cuda_kernels), allow(dead_code))]
unsafe fn symbol(lib: *mut c_void, name: &str) -> Result<*mut c_void, String> {
    let address = dynlib::sym(lib, name);
    if address.is_null() {
        Err(format!("lacks {name}"))
    } else {
        Ok(address)
    }
}

/// One place to load the pair from: cuBLASLt and cuBLAS of one major, in one directory
/// or both left to the system loader (I1).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(makepad_ai_cuda_kernels), allow(dead_code))]
struct Candidate {
    major: u32,
    lt: PathBuf,
    blas: PathBuf,
}

/// The places to look for cuBLAS on `os`, in the order they are tried (see the module's
/// list). `roots` are the toolkit roots the environment names. None on an OS without
/// CUDA.
#[cfg_attr(not(makepad_ai_cuda_kernels), allow(dead_code))]
fn candidates(os: &str, exe_dir: Option<&Path>, roots: &[PathBuf]) -> Vec<Candidate> {
    type Files = fn(u32) -> (String, String);
    let (files, in_root, fixed): (Files, &[&[&str]], &[&str]) = match os {
        "linux" => (
            |major| (format!("libcublasLt.so.{major}"), format!("libcublas.so.{major}")),
            &[&["lib64"], &["targets", "x86_64-linux", "lib"], &["lib"]],
            &["/usr/local/cuda/lib64", "/opt/cuda/lib64"],
        ),
        "windows" => (
            |major| (format!("cublasLt64_{major}.dll"), format!("cublas64_{major}.dll")),
            &[&["bin", "x64"], &["bin"]],
            &[],
        ),
        _ => return Vec::new(),
    };
    // `None` is the bare name, which the system loader finds by its own search.
    let mut dirs: Vec<Option<PathBuf>> = Vec::new();
    dirs.extend(exe_dir.map(|dir| Some(dir.to_path_buf())));
    for root in roots {
        for parts in in_root {
            dirs.push(Some(parts.iter().fold(root.clone(), |dir, part| dir.join(part))));
        }
    }
    dirs.push(None);
    dirs.extend(fixed.iter().map(|dir| Some(PathBuf::from(dir))));
    let mut out = Vec::with_capacity(dirs.len() * MAJORS.len());
    for dir in &dirs {
        for major in MAJORS {
            let (lt, blas) = files(major);
            out.push(match dir {
                Some(dir) => Candidate { major, lt: dir.join(lt), blas: dir.join(blas) },
                None => Candidate { major, lt: lt.into(), blas: blas.into() },
            });
        }
    }
    out
}

/// The first of `candidates` that loads both libraries with every entry point, or what
/// went wrong at each.
#[cfg_attr(not(makepad_ai_cuda_kernels), allow(dead_code))]
fn load_from(candidates: &[Candidate]) -> Result<CublasApi, String> {
    let mut failures: Vec<String> = Vec::new();
    // cuBLASLt files that stayed loaded without their cuBLAS, by major (I1).
    let mut stray: Vec<(u32, &Path)> = Vec::new();
    for candidate in candidates {
        if let Some((_, lt)) = stray.iter().find(|(major, _)| *major == candidate.major) {
            failures.push(format!("{}: not tried, {} is loaded without its cuBLAS", candidate.blas.display(), lt.display()));
            continue;
        }
        match unsafe { load(candidate) } {
            Ok(api) => return Ok(api),
            Err((why, lt_loaded)) => {
                failures.push(why);
                if lt_loaded {
                    stray.push((candidate.major, &candidate.lt));
                }
            }
        }
    }
    if failures.is_empty() {
        return Err("cuBLAS did not load: this OS has none".into());
    }
    Err(format!("cuBLAS did not load: {}", failures.join("; ")))
}

/// Loads cuBLASLt, then cuBLAS, then every entry point. On failure, why, and whether
/// cuBLASLt stayed loaded.
#[cfg_attr(not(makepad_ai_cuda_kernels), allow(dead_code))]
unsafe fn load(candidate: &Candidate) -> Result<CublasApi, (String, bool)> {
    let open = |file: &Path| {
        let name = file.to_string_lossy();
        let lib = dynlib::load(&name);
        if !lib.is_null() {
            return Ok(lib);
        }
        // The loader's text names the file on Linux; elsewhere the file is put before it.
        let why = dynlib::last_error();
        Err(if why.contains(&*name) { why } else { format!("{name}: {why}") })
    };
    let lt = open(&candidate.lt).map_err(|why| (why, false))?;
    let blas = open(&candidate.blas).map_err(|why| (why, true))?;
    let from = format!("{} and {}", candidate.blas.display(), candidate.lt.display());
    CublasApi::resolve(blas, lt, from).map_err(|why| (format!("cuBLAS {} of {}: {why}", candidate.major, candidate.blas.display()), true))
}

#[cfg(makepad_ai_cuda_kernels)]
mod runtime {
    use super::{candidates, load_from, CublasApi};
    use std::path::{Path, PathBuf};
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicPtr, Ordering};
    use std::sync::OnceLock;
    use std::time::Instant;

    /// The one attempt of this process (I2).
    static RUNTIME: OnceLock<Result<CublasApi, String>> = OnceLock::new();
    /// The loaded table, for the entry points (I4); null until it loads.
    static API: AtomicPtr<CublasApi> = AtomicPtr::new(null_mut());

    #[inline]
    pub(super) fn api() -> Option<&'static CublasApi> {
        let api = API.load(Ordering::Acquire);
        if api.is_null() {
            return load().ok();
        }
        Some(unsafe { &*api })
    }

    /// The table, loaded on the first call. That call maps both libraries, which takes
    /// from tens of milliseconds to seconds on a cold disk: its time is logged once.
    #[cold]
    pub(super) fn load() -> Result<&'static CublasApi, &'static str> {
        let loaded = RUNTIME.get_or_init(|| {
            let started = Instant::now();
            let exe = std::env::current_exe().ok();
            let mut roots: Vec<PathBuf> = Vec::new();
            for name in ["MAKEPAD_CUDA_ROOT", "CUDA_PATH", "CUDA_HOME"] {
                // Unset and empty name no root, and a root named twice is one place.
                if let Some(root) = std::env::var_os(name).filter(|root| !root.is_empty()).map(PathBuf::from) {
                    if !roots.contains(&root) {
                        roots.push(root);
                    }
                }
            }
            let loaded = load_from(&candidates(std::env::consts::OS, exe.as_deref().and_then(Path::parent), &roots));
            match &loaded {
                Ok(api) => {
                    eprintln!("makepad-ai-cuda: loaded {} in {:.1} ms", api.from, started.elapsed().as_secs_f64() * 1e3)
                }
                Err(why) => eprintln!("makepad-ai-cuda: {why}"),
            }
            loaded
        });
        match loaded {
            Ok(api) => {
                API.store(api as *const CublasApi as *mut CublasApi, Ordering::Release);
                Ok(api)
            }
            Err(why) => Err(why.as_str()),
        }
    }

    /// Why the libraries did not load, once that is known. Never loads them.
    pub(super) fn failure() -> Option<&'static str> {
        RUNTIME.get()?.as_ref().err().map(String::as_str)
    }

    pub(super) fn from(api: &'static CublasApi) -> &'static str {
        &api.from
    }
}
#[cfg(makepad_ai_cuda_kernels)]
use runtime::api;

/// The cuBLAS this process runs on (its two files), or why it has none. The first call
/// of this or of any entry point loads the libraries, so it is not for a UI thread.
pub fn cublas_runtime() -> Result<&'static str, &'static str> {
    #[cfg(makepad_ai_cuda_kernels)]
    return runtime::load().map(runtime::from);
    #[cfg(not(makepad_ai_cuda_kernels))]
    Err("CUDA unavailable: makepad-ai-cuda was built without kernels")
}

/// Why cuBLAS did not load, for an error's text: `None` while it has not been tried, when
/// it loaded, and in a build without CUDA. Never loads it.
pub(crate) fn load_failure() -> Option<&'static str> {
    #[cfg(makepad_ai_cuda_kernels)]
    return runtime::failure();
    #[cfg(not(makepad_ai_cuda_kernels))]
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cublas_candidates_pair_by_directory_and_major() {
        let exe = Path::new("app");
        let roots = [PathBuf::from("root_a"), PathBuf::from("root_b")];
        // The expected places, each with major 13 before 12 and both files in it.
        let expect = |dirs: &[Option<PathBuf>], lt: fn(u32) -> String, blas: fn(u32) -> String| -> Vec<Candidate> {
            let mut out = Vec::new();
            for dir in dirs {
                for major in [13, 12] {
                    let at = |file: String| dir.as_ref().map_or(PathBuf::from(&file), |dir| dir.join(&file));
                    out.push(Candidate { major, lt: at(lt(major)), blas: at(blas(major)) });
                }
            }
            out
        };
        let linux = [
            Some(PathBuf::from("app")),
            Some(Path::new("root_a").join("lib64")),
            Some(Path::new("root_a").join("targets").join("x86_64-linux").join("lib")),
            Some(Path::new("root_a").join("lib")),
            Some(Path::new("root_b").join("lib64")),
            Some(Path::new("root_b").join("targets").join("x86_64-linux").join("lib")),
            Some(Path::new("root_b").join("lib")),
            None,
            Some(PathBuf::from("/usr/local/cuda/lib64")),
            Some(PathBuf::from("/opt/cuda/lib64")),
        ];
        assert_eq!(
            candidates("linux", Some(exe), &roots),
            expect(&linux, |major| format!("libcublasLt.so.{major}"), |major| format!("libcublas.so.{major}")),
            "linux: the order of places, and 13 before 12 in each"
        );
        let windows = [
            Some(PathBuf::from("app")),
            Some(Path::new("root_a").join("bin").join("x64")),
            Some(Path::new("root_a").join("bin")),
            Some(Path::new("root_b").join("bin").join("x64")),
            Some(Path::new("root_b").join("bin")),
            None,
        ];
        assert_eq!(
            candidates("windows", Some(exe), &roots),
            expect(&windows, |major| format!("cublasLt64_{major}.dll"), |major| format!("cublas64_{major}.dll")),
            "windows: the order of places, and 13 before 12 in each"
        );
        // Spelled out once, so the helper above cannot hide a wrong pairing: the bare
        // names with no executable and no root, and a root's first place.
        assert_eq!(
            candidates("windows", None, &[]),
            [
                Candidate { major: 13, lt: "cublasLt64_13.dll".into(), blas: "cublas64_13.dll".into() },
                Candidate { major: 12, lt: "cublasLt64_12.dll".into(), blas: "cublas64_12.dll".into() },
            ],
            "the bare names"
        );
        let first = &candidates("linux", None, &roots[..1])[0];
        assert_eq!(first.major, 13, "the toolchain's major first");
        assert_eq!(first.lt, Path::new("root_a").join("lib64").join("libcublasLt.so.13"), "a root's first place");
        assert_eq!(first.blas, Path::new("root_a").join("lib64").join("libcublas.so.13"), "a root's first place");
        assert!(candidates("macos", Some(exe), &roots).is_empty(), "an OS without CUDA has no place");
    }

    #[test]
    fn cublas_load_failure_is_an_error_value() {
        let dir = std::env::temp_dir().join(format!("makepad-ai-cuda-no-cublas-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Only the empty directory's places: the others could find a real cuBLAS.
        let os = if cfg!(windows) { "windows" } else { "linux" };
        let places: Vec<Candidate> =
            candidates(os, Some(&dir), &[]).into_iter().filter(|candidate| candidate.lt.starts_with(&dir)).collect();
        assert_eq!(places.len(), 2, "one place per major");
        let result = load_from(&places);
        std::fs::remove_dir(&dir).unwrap();
        let why = result.err().expect("an empty directory holds no cuBLAS");
        assert!(why.starts_with("cuBLAS did not load: "), "{why}");
        assert!(why.contains(&*dir.to_string_lossy()), "the error names the directory: {why}");
        assert!(load_from(&[]).is_err(), "no place at all is an error too");
    }

    /// I6 on whatever this machine has. With cuBLAS, the runtime names its two files.
    /// Without, every entry point answers 1, the error's text says why, and nothing
    /// panics: what a build with CUDA does on a machine that has no cuBLAS.
    #[cfg(makepad_ai_cuda_kernels)]
    #[test]
    fn cublas_entry_points_agree_with_the_runtime() {
        match cublas_runtime() {
            Ok(from) => assert!(from.contains("cublas") && from.contains("cublasLt"), "{from}"),
            Err(why) => {
                let mut handle = std::ptr::null_mut();
                assert_eq!(unsafe { cublasCreate_v2(&mut handle) }, 1, "a create without cuBLAS");
                assert_eq!(unsafe { cublasDestroy_v2(handle) }, 1, "any entry point without cuBLAS");
                let error = crate::driver::cublas_create().unwrap_err();
                assert_eq!(error.code(), 1);
                assert!(error.to_string().contains(why), "the error says why: {error}");
            }
        }
    }
}
