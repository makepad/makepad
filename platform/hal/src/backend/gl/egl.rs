//! The EGL display, the HAL's GLES 3 context and the window surfaces. Everything here runs on
//! the render thread: the context is made current there once (surfaceless, or on a 1x1 pbuffer
//! where EGL has no surfaceless contexts) and stays current; a window's surface is bound only
//! to present its finished image.
use super::surface::{EglSurfaceSource, NativeSurface, SurfaceState, PLATFORM_ANDROID, PLATFORM_SURFACELESS};
#[cfg(target_os = "linux")]
use super::surface::PLATFORM_WAYLAND;
use super::sys::{self, Gl};
#[cfg(target_os = "linux")]
use crate::backend::linux::media::module_loader::ModuleLoader;
use crate::Id;
use std::{collections::{HashMap, VecDeque}, ffi::{c_void, CStr}, ptr};

pub type Handle = *mut c_void;

const NONE: i32 = 0x3038;
const EXTENSIONS: i32 = 0x3055;
const SURFACE_TYPE: i32 = 0x3033;
const WINDOW_BIT: i32 = 0x0004;
const PBUFFER_BIT: i32 = 0x0001;
const DEPTH_SIZE: i32 = 0x3025;
const STENCIL_SIZE: i32 = 0x3026;
const SAMPLES: i32 = 0x3031;
const BUFFER_AGE: i32 = 0x313D;

/// Some phones hand out back buffers 6 frames old, so we remember as many frames as Android's BufferQueue has slots.
/// Each repaint only reads as far back as its buffer's age.
const DAMAGE_HISTORY_LEN: usize = 64;

#[cfg(target_os = "linux")]
const LIBRARY: &str = "libEGL.so.1";
#[cfg(target_os = "android")]
const LIBRARY: &str = "libEGL.so";

/// Android's libEGL and libGLESv3, opened once like Linux's and never closed.
#[cfg(target_os = "android")]
pub struct ModuleLoader(Handle);

#[cfg(target_os = "android")]
relax_api::option_layouts! {
    ModuleLoader,
}

#[cfg(target_os = "android")]
#[link(name = "dl")]
extern "C" {
    fn dlopen(name: *const std::ffi::c_char, flags: i32) -> Handle;
    fn dlsym(handle: Handle, name: *const std::ffi::c_char) -> Handle;
}

#[cfg(target_os = "android")]
impl ModuleLoader {
    pub fn load(path: &str) -> Result<Self, ()> {
        let path = std::ffi::CString::new(path).map_err(|_| ())?;
        // RTLD_LAZY, the one flag with the same value on 32- and 64-bit bionic
        let handle = unsafe { dlopen(path.as_ptr(), 1) };
        if handle.is_null() { Err(()) } else { Ok(Self(handle)) }
    }

    pub fn get_symbol<F: Sized>(&self, name: &str) -> Result<F, ()> {
        let name = std::ffi::CString::new(name).map_err(|_| ())?;
        let symbol = unsafe { dlsym(self.0, name.as_ptr()) };
        if symbol.is_null() { return Err(()); }
        Ok(unsafe { std::mem::transmute_copy::<_, F>(&symbol) })
    }
}

/// NVIDIA crashes or deadlocks when contexts are created and first used on several
/// threads at once (tests/gl.rs); serialize bring-up and teardown.
static CONTEXT_LIFECYCLE: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) fn lock_context_lifecycle() -> std::sync::MutexGuard<'static, ()> {
    CONTEXT_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner())
}

macro_rules! egl_functions {
    ($($field:ident: $symbol:literal ($($arg:ty),*) -> $ret:ty;)*) => {
        pub struct Egl {
            $(pub $field: unsafe extern "C" fn($($arg),*) -> $ret,)*
            /// EGL 1.5, which Linux's platform displays need; Android's libEGL only has it from API 29 on
            pub platform_display: Option<unsafe extern "C" fn(u32, Handle, *const isize) -> Handle>,
            _library: ModuleLoader,
            /// where Android's libEGL hands out no core GLES entry points
            #[cfg(target_os = "android")]
            gles: Option<ModuleLoader>,
        }
        impl Egl {
            /// The process's libEGL, loaded once and never unloaded: the driver it brings in keeps
            /// process-wide state (the display, TLS destructors of every thread that made a
            /// context current), so unloading it when one backend ends crashed the threads of
            /// the others and its own render thread's exit.
            pub fn load() -> Result<&'static Self, String> {
                static EGL: std::sync::OnceLock<Result<Egl, String>> = std::sync::OnceLock::new();
                EGL.get_or_init(|| {
                    let library = ModuleLoader::load(LIBRARY).map_err(|_| format!("cannot load {LIBRARY}"))?;
                    Ok(Self { $($field: library.get_symbol($symbol).map_err(|_| concat!("libEGL lacks ", $symbol))?,)*
                        platform_display: library.get_symbol("eglGetPlatformDisplay").ok(),
                        #[cfg(target_os = "android")]
                        gles: ModuleLoader::load("libGLESv3.so").ok(),
                        _library: library })
                }).as_ref().map_err(String::clone)
            }
        }
    }
}

egl_functions! {
    get_proc: "eglGetProcAddress" (*const std::ffi::c_char) -> Handle;
    get_display: "eglGetDisplay" (Handle) -> Handle;
    initialize: "eglInitialize" (Handle, *mut i32, *mut i32) -> u32;
    query_string: "eglQueryString" (Handle, i32) -> *const std::ffi::c_char;
    bind_api: "eglBindAPI" (u32) -> u32;
    choose_config: "eglChooseConfig" (Handle, *const i32, *mut Handle, i32, *mut i32) -> u32;
    config_attrib: "eglGetConfigAttrib" (Handle, Handle, i32, *mut i32) -> u32;
    create_context: "eglCreateContext" (Handle, Handle, Handle, *const i32) -> Handle;
    create_window: "eglCreateWindowSurface" (Handle, Handle, usize, *const i32) -> Handle;
    create_pbuffer: "eglCreatePbufferSurface" (Handle, Handle, *const i32) -> Handle;
    query_surface: "eglQuerySurface" (Handle, Handle, i32, *mut i32) -> u32;
    make_current: "eglMakeCurrent" (Handle, Handle, Handle, Handle) -> u32;
    swap: "eglSwapBuffers" (Handle, Handle) -> u32;
    interval: "eglSwapInterval" (Handle, i32) -> u32;
    error: "eglGetError" () -> i32;
    destroy_surface: "eglDestroySurface" (Handle, Handle) -> u32;
    destroy_context: "eglDestroyContext" (Handle, Handle) -> u32;
}

// SAFETY: entry points and a library handle that is never closed; EGL is thread-safe per its spec.
unsafe impl Send for Egl {}
unsafe impl Sync for Egl {}

impl Egl {
    pub fn gl(&self) -> Result<Gl, String> {
        Gl::load(|name: &CStr| {
            let f = unsafe { (self.get_proc)(name.as_ptr()) };
            #[cfg(target_os = "android")]
            if f.is_null() {
                return self.gles.as_ref().and_then(|lib| lib.get_symbol(&name.to_string_lossy()).ok()).unwrap_or(ptr::null_mut());
            }
            f
        })
    }
}

#[cfg(target_os = "linux")]
struct Wayland {
    create: unsafe extern "C" fn(Handle, i32, i32) -> Handle,
    resize: unsafe extern "C" fn(Handle, i32, i32, i32, i32),
    destroy: unsafe extern "C" fn(Handle),
    _library: ModuleLoader,
}

// SAFETY: entry points and a library handle that is never closed.
#[cfg(target_os = "linux")]
unsafe impl Send for Wayland {}
#[cfg(target_os = "linux")]
unsafe impl Sync for Wayland {}

#[cfg(target_os = "linux")]
impl Wayland {
    /// Loaded once for the process, like libEGL (never unloaded under the driver).
    fn load() -> Result<&'static Self, String> {
        static WAYLAND: std::sync::OnceLock<Result<Wayland, String>> = std::sync::OnceLock::new();
        WAYLAND.get_or_init(|| {
            let lib = ModuleLoader::load("libwayland-egl.so.1").map_err(|_| "cannot load libwayland-egl.so.1")?;
            Ok(Self {
                create: lib.get_symbol("wl_egl_window_create").map_err(|_| "libwayland-egl lacks wl_egl_window_create")?,
                resize: lib.get_symbol("wl_egl_window_resize").map_err(|_| "libwayland-egl lacks wl_egl_window_resize")?,
                destroy: lib.get_symbol("wl_egl_window_destroy").map_err(|_| "libwayland-egl lacks wl_egl_window_destroy")?,
                _library: lib,
            })
        }).as_ref().map_err(String::clone)
    }
}

struct Window {
    surface: Handle,
    #[cfg(target_os = "linux")]
    wl_window: Handle,
    size: [u32; 2],
    native: NativeSurface,
    /// what changed in the frames this surface showed, newest first, `None` where we don't know
    history: VecDeque<Option<Vec<[i32; 4]>>>,
    /// a frame reached the window's image but not this surface, so the next present blits it all
    missed: bool,
}

/// What lets a present blit only the parts of a back buffer that are out of date.
#[derive(Clone, Copy, Default)]
struct PartialUpdate {
    /// a back buffer's age: EGL_EXT_buffer_age, or EGL_KHR_partial_update's own
    buffer_age: bool,
    /// EGL_KHR_partial_update: a buffer only keeps what's outside the region we set
    set_damage_region: Option<unsafe extern "C" fn(Handle, Handle, *mut i32, i32) -> u32>,
    swap_with_damage: Option<unsafe extern "C" fn(Handle, Handle, *const i32, i32) -> u32>,
}

/// The display, config and share group every GL context of the process belongs to.
pub struct Share {
    pub egl: &'static Egl,
    pub display: Handle,
    pub config: Handle,
    pub context: Handle,
    /// EGL_KHR_surfaceless_context; without it a context is made current on a 1x1 pbuffer
    #[cfg(target_os = "android")]
    pub surfaceless: bool,
}

// SAFETY: EGL handles are process-wide values; the functions are thread-safe per the EGL spec.
unsafe impl Send for Share {}
unsafe impl Sync for Share {}

/// A context of its own on the display (outside the share group), current on the thread that
/// made it until it's dropped there.
#[cfg(target_os = "android")]
pub struct Private {
    share: std::sync::Arc<Share>,
    context: Handle,
    surface: Handle,
    pub gl: Gl,
}

#[cfg(target_os = "android")]
impl Private {
    pub fn new(share: &std::sync::Arc<Share>) -> Result<Self, String> {
        let (egl, display) = (share.egl, share.display);
        unsafe {
            (egl.bind_api)(0x30A0);
            let context = (egl.create_context)(display, share.config, ptr::null_mut(), [0x3098, 3, NONE].as_ptr());
            if context.is_null() { return Err(format!("eglCreateContext: {:#x}", (egl.error)())); }
            let surface = if share.surfaceless { ptr::null_mut() } else { (egl.create_pbuffer)(display, share.config, [0x3057, 1, 0x3056, 1, NONE].as_ptr()) };
            let release = |error: String| {
                (egl.make_current)(display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
                if !surface.is_null() { (egl.destroy_surface)(display, surface); }
                (egl.destroy_context)(display, context);
                error
            };
            if !share.surfaceless && surface.is_null() { return Err(release(format!("eglCreatePbufferSurface: {:#x}", (egl.error)()))); }
            if (egl.make_current)(display, surface, surface, context) == 0 { return Err(release(format!("eglMakeCurrent: {:#x}", (egl.error)()))); }
            match egl.gl() {
                Ok(gl) => Ok(Self { share: share.clone(), context, surface, gl }),
                Err(e) => Err(release(e)),
            }
        }
    }
}

#[cfg(target_os = "android")]
impl Drop for Private {
    fn drop(&mut self) {
        let s = &self.share;
        unsafe {
            (s.egl.make_current)(s.display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            if !self.surface.is_null() { (s.egl.destroy_surface)(s.display, self.surface); }
            (s.egl.destroy_context)(s.display, self.context);
        }
    }
}

pub struct Context {
    pub gl: Gl,
    pub share: std::sync::Arc<Share>,
    #[cfg(target_os = "linux")]
    wayland: Option<&'static Wayland>,
    source: Box<dyn EglSurfaceSource>,
    windows: HashMap<(u32, Id), Window>,
    /// how many window surfaces there are, so Android's `surfaceDestroyed` only waits while there's one
    #[cfg(target_os = "android")]
    surfaces: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    current: Handle,
    /// what is bound while no window presents: nothing, or a 1x1 pbuffer without surfaceless contexts
    idle: Handle,
    partial: PartialUpdate,
}

impl Context {
    pub fn new(source: Box<dyn EglSurfaceSource>, #[cfg(target_os = "android")] surfaces: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> Result<Self, String> {
        let native = source.display()?;
        let egl = Egl::load()?;
        #[cfg(target_os = "linux")]
        let wayland = if native.platform == PLATFORM_WAYLAND { Some(Wayland::load()?) } else { None };
        unsafe {
            // Android's one display is the default one, which an EGL 1.4 driver opens too
            let mut display = if native.platform == PLATFORM_ANDROID {
                (egl.get_display)(ptr::null_mut())
            } else if let Some(platform_display) = egl.platform_display {
                platform_display(native.platform, native.native as Handle, ptr::null())
            } else if native.platform == PLATFORM_SURFACELESS {
                ptr::null_mut()
            } else {
                return Err("libEGL lacks eglGetPlatformDisplay".into());
            };
            let (mut major, mut minor) = (0, 0);
            let mut ok = !display.is_null() && (egl.initialize)(display, &mut major, &mut minor) != 0;
            // Hidden runs on an EGL without the surfaceless platform (libhybris on a PowerVR phone
            // answers EGL_BAD_PARAMETER for it): the default display, whose contexts can still be
            // current without a surface (EGL_KHR_surfaceless_context) or on a 1x1 pbuffer.
            // Windows stay offscreen render targets either way.
            if !ok && native.platform == PLATFORM_SURFACELESS {
                let why = (egl.error)();
                display = (egl.get_display)(ptr::null_mut());
                ok = !display.is_null() && (egl.initialize)(display, &mut major, &mut minor) != 0;
                if ok {
                    eprintln!("[hal-gl] no surfaceless EGL platform ({why:#x}): hidden windows use the default display");
                }
            }
            if !ok {
                return Err(format!("eglInitialize (platform {:#x}): {:#x}", native.platform, (egl.error)()));
            }
            let extensions = (egl.query_string)(display, EXTENSIONS);
            let extensions = if extensions.is_null() { String::new() } else { CStr::from_ptr(extensions).to_string_lossy().into_owned() };
            let surfaceless = extensions.split(' ').any(|e| e == "EGL_KHR_surfaceless_context");
            if !surfaceless && native.platform == PLATFORM_SURFACELESS {
                return Err("EGL lacks EGL_KHR_surfaceless_context".into());
            }
            if (egl.bind_api)(0x30A0) == 0 {
                return Err("eglBindAPI(OpenGL ES) failed".into());
            }
            // windows need WINDOW_BIT; the surfaceless platform makes none
            let surface_type = if native.platform == PLATFORM_SURFACELESS { 0 } else { WINDOW_BIT }
                | if surfaceless { 0 } else { PBUFFER_BIT };
            let attrs = [0x3024, 8, 0x3023, 8, 0x3022, 8, 0x3021, 8, SURFACE_TYPE, surface_type, 0x3040, 0x0040, NONE];
            let mut count = 0;
            if (egl.choose_config)(display, attrs.as_ptr(), ptr::null_mut(), 0, &mut count) == 0 || count <= 0 {
                return Err("no EGL RGBA8 GLES3 config".into());
            }
            let mut configs = vec![ptr::null_mut(); count as usize];
            if (egl.choose_config)(display, attrs.as_ptr(), configs.as_mut_ptr(), count, &mut count) == 0 {
                return Err(format!("eglChooseConfig: {:#x}", (egl.error)()));
            }
            configs.truncate(count.max(0) as usize);
            // every pass renders into textures, so a window's own depth, stencil or samples
            // would only cost memory (EGL's own order puts them last, but not every driver's)
            let attrib = |config: Handle, name: i32| { let mut v = 0; (egl.config_attrib)(display, config, name, &mut v); v };
            configs.sort_by_key(|config| (attrib(*config, DEPTH_SIZE) + attrib(*config, STENCIL_SIZE) > 0, attrib(*config, SAMPLES) > 0));
            // X11 windows are made with the shell's 32-bit visual: the config must render to it
            let config = configs.into_iter().find(|config| {
                let mut visual = 0;
                native.visual == 0 || ((egl.config_attrib)(display, *config, 0x302E, &mut visual) != 0 && visual as u32 == native.visual)
            }).ok_or("no EGL config renders to the X11 windows' visual")?;
            let context = (egl.create_context)(display, config, ptr::null_mut(), [0x3098, 3, NONE].as_ptr());
            if context.is_null() {
                return Err(format!("eglCreateContext(GLES 3): {:#x}", (egl.error)()));
            }
            let idle = if surfaceless { ptr::null_mut() } else { (egl.create_pbuffer)(display, config, [0x3057, 1, 0x3056, 1, NONE].as_ptr()) };
            if !surfaceless && idle.is_null() {
                (egl.destroy_context)(display, context);
                return Err(format!("eglCreatePbufferSurface (no surfaceless contexts): {:#x}", (egl.error)()));
            }
            let release = || {
                (egl.make_current)(display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
                if !idle.is_null() { (egl.destroy_surface)(display, idle); }
                (egl.destroy_context)(display, context);
            };
            if (egl.make_current)(display, idle, idle, context) == 0 {
                let error = (egl.error)();
                release();
                return Err(format!("eglMakeCurrent ({}): {error:#x}", if surfaceless { "surfaceless" } else { "pbuffer" }));
            }
            let gl = match egl.gl() {
                Ok(gl) => gl,
                Err(e) => {
                    release();
                    return Err(e);
                }
            };
            let has = |name: &str| extensions.split(' ').any(|e| e == name);
            let proc = |name: &CStr| Some((egl.get_proc)(name.as_ptr())).filter(|p| !p.is_null());
            let set_damage_region = proc(c"eglSetDamageRegionKHR").filter(|_| has("EGL_KHR_partial_update"))
                .map(|p| std::mem::transmute::<Handle, unsafe extern "C" fn(Handle, Handle, *mut i32, i32) -> u32>(p));
            let swap_with_damage = if has("EGL_KHR_swap_buffers_with_damage") { proc(c"eglSwapBuffersWithDamageKHR") }
                else if has("EGL_EXT_swap_buffers_with_damage") { proc(c"eglSwapBuffersWithDamageEXT") } else { None };
            let partial = PartialUpdate {
                // with partial updates a buffer only keeps what's outside the damage region we set
                buffer_age: if has("EGL_KHR_partial_update") { set_damage_region.is_some() } else { has("EGL_EXT_buffer_age") },
                set_damage_region,
                swap_with_damage: swap_with_damage.map(|p| std::mem::transmute::<Handle, unsafe extern "C" fn(Handle, Handle, *const i32, i32) -> u32>(p)),
            };
            if super::super::log_enabled() {
                eprintln!("[hal-gl] partial repaint: buffer_age={} set_damage_region={} swap_with_damage={}", partial.buffer_age, partial.set_damage_region.is_some(), partial.swap_with_damage.is_some());
            }
            Ok(Self { gl, share: std::sync::Arc::new(Share { egl, display, config, context, #[cfg(target_os = "android")] surfaceless }), #[cfg(target_os = "linux")] wayland, source,
                windows: HashMap::new(), #[cfg(target_os = "android")] surfaces, current: idle, idle, partial })
        }
    }

    /// A software rasterizer (Mesa's llvmpipe / softpipe): its EGL device says so
    /// (EGL_EXT_device_query + EGL_MESA_device_software).
    pub fn software(&self) -> bool {
        let s = &self.share;
        unsafe {
            let attrib = (s.egl.get_proc)(c"eglQueryDisplayAttribEXT".as_ptr());
            let string = (s.egl.get_proc)(c"eglQueryDeviceStringEXT".as_ptr());
            if attrib.is_null() || string.is_null() { return false; }
            let attrib: unsafe extern "C" fn(Handle, i32, *mut isize) -> u32 = std::mem::transmute(attrib);
            let string: unsafe extern "C" fn(Handle, i32) -> *const std::ffi::c_char = std::mem::transmute(string);
            let mut device = 0isize;
            if attrib(s.display, 0x322C, &mut device) == 0 || device == 0 { return false; }
            let extensions = string(device as Handle, EXTENSIONS);
            !extensions.is_null() && CStr::from_ptr(extensions).to_string_lossy().split(' ').any(|e| e == "EGL_MESA_device_software")
        }
    }

    fn bind(&mut self, surface: Handle) -> Result<(), String> {
        if self.current == surface { return Ok(()); }
        let s = &self.share;
        if unsafe { (s.egl.make_current)(s.display, surface, surface, s.context) } == 0 {
            return Err(format!("eglMakeCurrent: {:#x}", unsafe { (s.egl.error)() }));
        }
        self.current = surface;
        Ok(())
    }

    pub fn close(&mut self, key: (u32, Id)) {
        let Some(window) = self.windows.remove(&key) else { return };
        #[cfg(target_os = "android")]
        self.surfaces.store(self.windows.len(), std::sync::atomic::Ordering::SeqCst);
        if self.current == window.surface {
            let _ = self.bind(self.idle);
        }
        unsafe {
            (self.share.egl.destroy_surface)(self.share.display, window.surface);
            #[cfg(target_os = "linux")]
            if let Some(wl) = &self.wayland { (wl.destroy)(window.wl_window); }
        }
        // the native lease drops after EGL and wl_egl_window let go of the window
    }

    pub fn close_session(&mut self, sid: u32) {
        let keys: Vec<_> = self.windows.keys().filter(|k| k.0 == sid).copied().collect();
        for key in keys { self.close(key); }
    }

    /// Lets go of every native window, before Android's `surfaceDestroyed` returns.
    #[cfg(target_os = "android")]
    pub fn close_all(&mut self) {
        let keys: Vec<_> = self.windows.keys().copied().collect();
        for key in keys { self.close(key); }
    }

    /// Blits the finished image (`framebuffer`, rows top first) into the window's surface and swaps; with a
    /// buffer age, only what that buffer misses of `damage` (`None`: all changed) and the frames since.
    /// Ok(false): the window has no drawable surface now (closed, zero sized).
    pub fn present(&mut self, key: (u32, Id), framebuffer: u32, size: [u32; 2], damage: Option<&[[i32; 4]]>) -> Result<bool, String> {
        let native = match self.source.state(key.0, key.1) {
            SurfaceState::Offscreen => return Ok(true),
            SurfaceState::Lost => { self.close(key); return Ok(false); }
            SurfaceState::Native(n) => n,
        };
        if native.size.contains(&0) {
            if let Some(w) = self.windows.get_mut(&key) { w.missed = true; }
            return Ok(false);
        }
        if self.windows.get(&key).is_some_and(|w| w.native.generation != native.generation) { self.close(key); }
        if !self.windows.contains_key(&key) {
            let share = &self.share;
            #[cfg(target_os = "linux")]
            let wl_window = match &self.wayland {
                Some(wl) => {
                    let w = unsafe { (wl.create)(native.window as Handle, native.size[0] as i32, native.size[1] as i32) };
                    if w.is_null() { return Err("wl_egl_window_create failed".into()); }
                    w
                }
                None => ptr::null_mut(),
            };
            #[cfg(target_os = "linux")]
            let window = if wl_window.is_null() { native.window } else { wl_window as usize };
            #[cfg(target_os = "android")]
            let window = native.window;
            let surface = unsafe { (share.egl.create_window)(share.display, share.config, window, ptr::null()) };
            if surface.is_null() {
                let error = unsafe { (share.egl.error)() };
                #[cfg(target_os = "linux")]
                if let Some(wl) = &self.wayland { unsafe { (wl.destroy)(wl_window) } }
                return Err(format!("eglCreateWindowSurface: {error:#x}"));
            }
            let size = native.size;
            self.windows.insert(key, Window { surface, #[cfg(target_os = "linux")] wl_window, size, native, history: VecDeque::new(), missed: false });
            #[cfg(target_os = "android")]
            self.surfaces.store(self.windows.len(), std::sync::atomic::Ordering::SeqCst);
            self.bind(surface)?;
            // the shell paces frames (FrameReady); a swap never waits for the compositor. On
            // Android a swap waits for a free buffer, like Vulkan's FIFO swapchain there.
            unsafe { (self.share.egl.interval)(self.share.display, if cfg!(target_os = "android") { 1 } else { 0 }) };
        } else {
            let w = self.windows.get_mut(&key).unwrap();
            if w.size != native.size {
                #[cfg(target_os = "linux")]
                if let Some(wl) = &self.wayland { unsafe { (wl.resize)(w.wl_window, native.size[0] as i32, native.size[1] as i32, 0, 0) } }
                w.size = native.size;
            }
            w.native = native;
        }
        let (surface, out) = { let w = &self.windows[&key]; (w.surface, w.size) };
        if let Err(e) = self.bind(surface) {
            self.windows.get_mut(&key).unwrap().missed = true;
            return Err(e);
        }
        // the surface's own size, which can be newer than the shell's (Android hands out buffers
        // of a rotated size before `surfaceChanged` tells us)
        let out = unsafe {
            let (s, mut w, mut h) = (&self.share, 0, 0);
            if (s.egl.query_surface)(s.display, surface, 0x3057, &mut w) != 0 && (s.egl.query_surface)(s.display, surface, 0x3056, &mut h) != 0 && w > 0 && h > 0 {
                [w as u32, h as u32]
            } else { out }
        };
        let s = &self.share;
        let w = self.windows.get_mut(&key).unwrap();
        // a stretched blit leaves us unsure what any buffer of the surface holds, a missed frame what they lack
        let missed = std::mem::take(&mut w.missed);
        let damage = damage.filter(|_| size == out && !missed);
        let history = &mut w.history;
        if damage.is_none() { history.clear(); }
        // what the back buffer is missing: this frame's damage and that of the frames since it last showed
        let region = damage.filter(|_| self.partial.buffer_age).and_then(|damage| {
            let mut age = 0;
            unsafe { (s.egl.query_surface)(s.display, surface, BUFFER_AGE, &mut age) };
            let older = (age as usize).checked_sub(1).filter(|n| *n <= history.len())?;
            let mut rects = damage.to_vec();
            for frame in history.iter().take(older) { rects.extend_from_slice(frame.as_ref()?); }
            // A buffer has to be drawn to be shown again, so an up-to-date one gets repainted in full.
            (!rects.is_empty()).then_some(rects)
        });
        // EGL's rects count rows from the bottom
        let egl_rects = |rects: &[[i32; 4]]| rects.iter().flat_map(|[x, y, w, h]| [*x, out[1] as i32 - y - h, *w, *h]).collect::<Vec<i32>>();
        let region = match (region, self.partial.set_damage_region) {
            (Some(rects), Some(set)) => {
                let mut egl = egl_rects(&rects);
                if unsafe { set(s.display, surface, egl.as_mut_ptr(), rects.len() as i32) } != 0 { Some(rects) } else {
                    eprintln!("[hal-gl] eglSetDamageRegionKHR: {:#x}, so whole frames are presented from now on", unsafe { (s.egl.error)() });
                    self.partial = PartialUpdate::default();
                    None
                }
            }
            (region, _) => region,
        };
        let gl = &self.gl;
        unsafe {
            (gl.glDisable)(sys::SCISSOR_TEST);
            (gl.glBindFramebuffer)(sys::READ_FRAMEBUFFER, framebuffer);
            (gl.glBindFramebuffer)(sys::DRAW_FRAMEBUFFER, 0);
            // image row 0 is the top; the window's framebuffer counts rows from the bottom
            match &region {
                Some(rects) => for [x, y, w, h] in rects {
                    let top = out[1] as i32 - y;
                    (gl.glBlitFramebuffer)(*x, *y, x + w, y + h, *x, top, x + w, top - h, sys::COLOR_BUFFER_BIT, sys::NEAREST);
                },
                None => (gl.glBlitFramebuffer)(0, 0, size[0] as i32, size[1] as i32, 0, out[1] as i32, out[0] as i32, 0, sys::COLOR_BUFFER_BIT, sys::NEAREST),
            }
            (gl.glBindFramebuffer)(sys::READ_FRAMEBUFFER, 0);
            // the compositor only redraws what changed, once the surface shows a frame of ours
            let swapped = match (damage, self.partial.swap_with_damage) {
                (Some(rects), Some(swap)) if !history.is_empty() && !rects.is_empty() => swap(s.display, surface, egl_rects(rects).as_ptr(), rects.len() as i32),
                _ => (s.egl.swap)(s.display, surface),
            };
            history.push_front(damage.map(<[_]>::to_vec));
            history.truncate(DAMAGE_HISTORY_LEN);
            if swapped == 0 {
                let error = (self.share.egl.error)();
                self.close(key);
                // a surface Android abandoned (surfaceDestroyed) is not an error worth reporting
                if matches!(error, 0x300B | 0x300D) && matches!(self.source.state(key.0, key.1), SurfaceState::Lost) { return Ok(false); }
                return Err(format!("eglSwapBuffers: {error:#x}"));
            }
        }
        Ok(true)
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        let _context_lifecycle = lock_context_lifecycle();
        let keys: Vec<_> = self.windows.keys().copied().collect();
        for key in keys { self.close(key); }
        let s = &self.share;
        unsafe {
            (s.egl.make_current)(s.display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            if !self.idle.is_null() { (s.egl.destroy_surface)(s.display, self.idle); }
            (s.egl.destroy_context)(s.display, s.context);
        }
        // the display stays initialized: it is the process's, other contexts may use it
    }
}
