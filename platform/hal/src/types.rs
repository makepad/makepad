//! The plain data that crosses the HAL boundary. Every type is `#[repr(C)]` and
//! `#[relax_api(plain)]`: Relax-compiled code reads, builds and drops them itself (Relax checks
//! rustc's size, align and field offsets against its own).

use relax_api::relax_api;

/// A resource id chosen by Cx: its pool slot and the slot's generation. The id space is per kind
/// (texture, buffer, pipeline, window).
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Id {
    pub index: u32,
    pub gen: u32,
}

impl Id {
    /// "No id": never a live slot.
    pub const NONE: Id = Id { index: u32::MAX, gen: u32::MAX };
    pub const fn new(index: u32, gen: u32) -> Id {
        Id { index, gen }
    }
    pub const fn is_none(&self) -> bool {
        self.index == u32::MAX && self.gen == u32::MAX
    }
}

impl Default for Id {
    fn default() -> Id {
        Id::NONE
    }
}

/// A byte range into the CmdBuf / EventBuf arena. (Inside a FramePacket, `Pass::draws` and
/// `Draw::inst_ranges` are element ranges instead; the field says so.)
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Range {
    pub off: u32,
    pub len: u32,
}

impl Range {
    pub fn is_empty(self) -> bool { self.len == 0 }
}

/// A borrowed run of memory: `len` is in BYTES. The pointer is valid for the duration of the
/// call that receives it (`hal_submit`), never longer: the HAL copies whatever it keeps before
/// that call returns. Nothing may be stored from it.
///
/// Safe code gets one only from the writer, whose own memory it points into
/// ([`CmdWriter::keep`](crate::buffers::CmdWriter::keep), the upload commands, `CmdWriter::buf`);
/// a Slice over the caller's memory is [`Slice::of`] / [`Slice::from_bytes`], which are unsafe:
/// that memory must outlive the submit.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Slice {
    pub(crate) ptr: *const u8,
    pub(crate) len: usize,
}

impl Default for Slice {
    fn default() -> Slice {
        Slice::EMPTY
    }
}

/// The length only: the address says nothing and differs between a copy and its source.
impl std::fmt::Debug for Slice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slice").field("len", &self.len).finish()
    }
}

/// Plain data a [`Slice`] may be read as: no padding-dependent invariants, every bit pattern
/// valid. Implemented for the repr(C) structs of this module only.
///
/// # Safety
/// `Self` must be `#[repr(C)]` plain data for which any bit pattern is a valid value.
pub unsafe trait Plain: Copy {}

unsafe impl Plain for u8 {}
unsafe impl Plain for u64 {}
unsafe impl Plain for u32 {}
unsafe impl Plain for f32 {}

/// A number: [`Plain`] without padding, so every byte of it is initialized and it may be copied
/// as its bytes ([`CmdWriter::keep`](crate::buffers::CmdWriter::keep)).
///
/// # Safety
/// `Self` must be `Plain` and have no padding bytes.
pub unsafe trait Scalar: Plain {}

unsafe impl Scalar for u8 {}
unsafe impl Scalar for u64 {}
unsafe impl Scalar for u32 {}
unsafe impl Scalar for f32 {}

impl Slice {
    pub const EMPTY: Slice = Slice { ptr: std::ptr::null(), len: 0 };

    /// Borrows `b` without copying it.
    ///
    /// # Safety
    /// `b` must stay alive and unchanged until the batch carrying the Slice has been submitted
    /// (`hal_submit` returned). [`CmdWriter::keep`](crate::buffers::CmdWriter::keep) is the safe
    /// form: it copies.
    pub unsafe fn from_bytes(b: &[u8]) -> Slice {
        Slice { ptr: b.as_ptr(), len: b.len() }
    }

    /// Borrows the elements of `v` (len in bytes) without copying them.
    ///
    /// # Safety
    /// As [`Slice::from_bytes`].
    pub unsafe fn of<T: Plain>(v: &[T]) -> Slice {
        Slice { ptr: v.as_ptr() as *const u8, len: std::mem::size_of_val(v) }
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The borrowed bytes.
    ///
    /// # Safety
    /// The memory behind `ptr` must still be alive: call only inside the call that received the
    /// Slice.
    pub unsafe fn as_bytes<'a>(&self) -> &'a [u8] {
        if self.ptr.is_null() || self.len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(self.ptr, self.len)
        }
    }

    /// The borrowed elements; `None` when the pointer is misaligned or the length is not a
    /// multiple of `size_of::<T>()`.
    ///
    /// # Safety
    /// As [`Slice::as_bytes`].
    pub unsafe fn as_slice<'a, T: Plain>(&self) -> Option<&'a [T]> {
        if self.ptr.is_null() || self.len == 0 {
            return Some(&[]);
        }
        let size = std::mem::size_of::<T>();
        if self.len % size != 0 || (self.ptr as usize) % std::mem::align_of::<T>() != 0 {
            return None;
        }
        Some(std::slice::from_raw_parts(self.ptr as *const T, self.len / size))
    }
}

/// An entry of the session string table (`StrDef`); 0 = none.
pub type StrId = u32;

/// Attribution of a resource, supplied by Cx on every create: who owns it (innermost gpu_owner
/// scope), where it was created (`#[track_caller]` location), an explicit label, and what it is.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attr {
    pub owner: StrId,
    pub site: StrId,
    pub label: StrId,
    pub kind: u32,
}

/// One batch of commands per loop turn. All slices are borrowed for the `hal_submit` call
/// only. `cmds` is `[Cmd]`, `frames` is `[FramePacket]`, `arena` holds every `Range` the commands
/// and packets name (8-aligned, so typed arrays in it can be read in place).
/// Construct a batch with [`crate::buffers::CmdWriter::buf`].
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CmdBuf {
    pub(crate) session: u32,
    pub(crate) cmds: Slice,
    pub(crate) arena: Slice,
    /// Packed uniform bytes addressed by each packet.
    pub(crate) uniforms: Slice,
    pub(crate) frames: Slice,
    /// `[Pass]` and `[Draw]` of every frame in `frames` (element ranges, see [`FramePacket`])
    pub(crate) passes: Slice,
    pub(crate) draws: Slice,
    /// `[Layer]` of every frame, addressed by `FramePacket::layers`.
    pub(crate) layers: Slice,
}

impl CmdBuf {
    /// Whether this batch submits any frames.
    pub fn has_frames(&self) -> bool {
        !self.frames.is_empty()
    }
}

/// One fire-and-forget command. `a` is decoded per `tag` by the generated constructors and
/// decoders in `cmds.rs`; `id` is the object the command is about, `data` its arena payload.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cmd {
    pub(crate) tag: u16,
    pub(crate) flags: u16,
    pub(crate) id: Id,
    pub(crate) a: [u64; 4],
    pub(crate) data: Range,
}

unsafe impl Plain for Cmd {}

/// The caller's buffer the HAL writes events into during `hal_pump`. `arena` receives the
/// payloads the events' `data` ranges name.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct EventBuf {
    pub session: u32,
    pub events: *mut RawEvent,
    pub cap: u32,
    pub arena: *mut u8,
    pub arena_cap: u32,
    /// written by `hal_pump`: bytes of `arena` the delivered events' `data` ranges use
    pub arena_len: u32,
}

/// One event, decoded per `tag` by the generated helpers in `events.rs`.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RawEvent {
    pub tag: u16,
    pub window: Id,
    pub time_ns: u64,
    pub a: [f64; 4],
    pub b: [u64; 3],
    pub data: Range,
}

unsafe impl Plain for RawEvent {}

/// `OpenReq::flags` bits.
pub mod open_flags {
    /// Windows are realised as offscreen render targets of the window's size and a presented
    /// frame is a finished frame (`FrameDone`). A permanent mode: GPU-real headless runs and
    /// tests on a machine with a display need no window system.
    pub const OFFSCREEN_WINDOWS: u32 = 1;
    /// Real windows keep a copy of their newest frame, so a `Snapshot` of an idle window can
    /// answer (automation, remote grabs). Costs one GPU copy per presented frame.
    pub const RETAIN_WINDOWS: u32 = 2;
    /// The process is an agent- or test-driven instance: its windows show but never take the
    /// user's focus or activate the app (`MAKEPAD_FOCUS` overrides).
    pub const NO_FOCUS: u32 = 4;
    /// Windows start transparent and click-through and show with the first presented frame
    /// (a launcher's child, so the launcher's spinner is all that is seen until then).
    pub const HIDDEN_UNTIL_PRESENT: u32 = 8;
    /// The process is a window manager: it hosts other apps' windows and never looks for
    /// another makepad WM to host its own (Linux backend discovery, `wm_socket`).
    pub const WINDOW_MANAGER: u32 = 16;
    /// Secondary offscreen GPU session (WebGL/WebGPU/compute worker) owned by an existing app:
    /// implies `OFFSCREEN_WINDOWS`, never adopts `LAUNCH` or `CAPS`, never attaches an automation
    /// runner or held AppKit termination, and cannot create/adopt windows or cancel app quit.
    pub const AUXILIARY: u32 = 32;
    /// The app may run without UI when the OS launched it for background work alone (a
    /// notification's action button on macOS, COM activation on Windows): [`crate::hal_launch`]
    /// tells such a launch, and macOS keeps the Dock icon away until the app's first window.
    pub const BACKGROUND_LAUNCH: u32 = 64;
}

/// `HalInfo::flags` bits.
pub mod info_flags {
    /// The host granted domain control to this session.
    pub const PRIVILEGED: u32 = 8;
    /// This session renders embedded windows for a parent.
    pub const EMBEDDED: u32 = 16;
    /// Windows are on a display: a window announces a frame (`FrameReady`) on the display
    /// clock (or the shell's timer fallback) after a `FrameRequest`. Without it (headless, offscreen
    /// windows) the app paces its own beat.
    pub const DISPLAY_CLOCK: u32 = 1;
    /// The selected graphics queue can report GPU timestamp durations in `FrameDone`.
    pub const GPU_TIMESTAMPS: u32 = 2;
    /// The desktop shell may ask the app to draw window controls (per-window Chrome events).
    pub const CLIENT_CHROME: u32 = 4;
    /// One full desktop target owns scanout; widgets compose the direct-display cursor.
    pub const DIRECT_DISPLAY: u32 = 32;
    /// The backend composes session 0's window layer over a lent window (`window_overlay`
    /// with a layer texture).
    pub const WINDOW_LAYERS: u32 = 64;
    /// Session 0 may put badges on its windows (`window_kind::BADGE`, `target::BADGES`): the
    /// backend composes a window's badge layer into every frame it presents.
    pub const WINDOW_BADGES: u32 = 128;
    /// A window manager hosts the windows (a domain or the Linux WM shell). They are its tiles,
    /// which draw their own caption in the WM's style; the WM's messages arrive as `AppMessage`.
    pub const WM_HOSTED: u32 = 256;
    /// A head-mounted display runs the session: `window_kind::XR` windows show in it, and the
    /// host window is a panel the person points at.
    pub const XR: u32 = 512;
    /// The backend renders multiview passes (`Pass::views` 2): an app draws a stereo view in one
    /// pass instead of one per eye.
    pub const MULTIVIEW: u32 = 1024;
    /// With `XR`: the XR window has no display of its own (a remote headset: its frames go to an
    /// encoder the app drives). XR passes render into the pass's own colour and depth textures,
    /// both eyes side by side, and the app hands the result on; the XR window only paces them
    /// (its `XrFrame`s and `FrameReady`s), it is never presented.
    pub const XR_OFFSCREEN: u32 = 2048;
    pub const COMPUTE: u32 = 4096;
    pub const DRAW_STORAGE_BUFFERS: u32 = 8192;
    /// The backend replaces a lost device: `DeviceReset` follows `DeviceLost`. Without it a lost
    /// device stays lost for the rest of the session.
    pub const DEVICE_RESET: u32 = 16384;
    /// The backend keeps compiled pipelines across launches, and this one started with none it can
    /// use (a fresh install, and on Vulkan an update too), so its first frame compiles them all.
    pub const PIPELINE_CACHE_COLD: u32 = 32768;
    /// The backend can repaint just a window pass's `Pass::damage` rects, so it's worth working them out.
    pub const PARTIAL_REPAINT: u32 = 65536;
    /// Draws in one pass may write different subsets of its colour attachments.
    /// Vulkan reports this when independent blend is enabled on the device.
    pub const MIXED_OUTPUT_PASSES: u32 = 131072;
    /// The backend can upload the stencil plane while preserving native depth precision.
    pub const STENCIL_PLANE_UPLOAD: u32 = 262144;
    /// The backend prefers SDF atlas text over per-pixel Slug Bezier evaluation (for
    /// constrained GPUs where SDF atlas sampling is faster or simpler to compile).
    pub const PREFER_SDF_TEXT: u32 = 524288;
    /// The backend's shader dialect consumes a packed shader constant table uniform buffer.
    pub const SHADER_CONST_TABLE: u32 = 1048576;
    /// A draw's fragment stage may write its storage buffers (`StorageBinding::writable`) and
    /// storage images (`TEXTURE_SHAPE_STORAGE`).
    pub const FRAGMENT_STORAGE_WRITES: u32 = 2097152;
    /// A pipeline may clamp depth instead of clipping it (`render_state_flags::UNCLIPPED_DEPTH`).
    pub const DEPTH_CLAMP: u32 = 4194304;
    /// The display shows the pointer on a cursor plane of its own: `CursorImage` sets its picture,
    /// the backend moves it with the pointer input it delivers (`CursorMove` warps or hides it).
    /// An app draws no cursor into its window, and a pointer move repaints nothing.
    pub const HW_CURSOR: u32 = 8388608;

    #[test]
    fn the_flags_are_distinct_bits() {
        let all = [PRIVILEGED, EMBEDDED, DISPLAY_CLOCK, GPU_TIMESTAMPS, CLIENT_CHROME, DIRECT_DISPLAY, WINDOW_LAYERS, WINDOW_BADGES, WM_HOSTED, XR, MULTIVIEW, XR_OFFSCREEN, COMPUTE, DRAW_STORAGE_BUFFERS, DEVICE_RESET, PIPELINE_CACHE_COLD, PARTIAL_REPAINT, MIXED_OUTPUT_PASSES, STENCIL_PLANE_UPLOAD, PREFER_SDF_TEXT, SHADER_CONST_TABLE, FRAGMENT_STORAGE_WRITES, DEPTH_CLAMP, HW_CURSOR];
        for (i, a) in all.iter().enumerate() {
            assert!(a.is_power_of_two());
            assert!(all[i + 1..].iter().all(|b| a & b == 0), "flag {a} shares a bit");
        }
    }
}

/// `Cursor::cursor` values, in the order of Cx's `MouseCursor`.
pub mod cursor {
    pub const HIDDEN: u32 = 0;
    pub const DEFAULT: u32 = 1;
    pub const CROSSHAIR: u32 = 2;
    pub const HAND: u32 = 3;
    pub const ARROW: u32 = 4;
    pub const MOVE: u32 = 5;
    pub const TEXT: u32 = 6;
    pub const WAIT: u32 = 7;
    pub const HELP: u32 = 8;
    pub const NOT_ALLOWED: u32 = 9;
    pub const GRAB: u32 = 10;
    pub const GRABBING: u32 = 11;
    pub const N_RESIZE: u32 = 12;
    pub const NE_RESIZE: u32 = 13;
    pub const E_RESIZE: u32 = 14;
    pub const SE_RESIZE: u32 = 15;
    pub const S_RESIZE: u32 = 16;
    pub const SW_RESIZE: u32 = 17;
    pub const W_RESIZE: u32 = 18;
    pub const NW_RESIZE: u32 = 19;
    pub const NS_RESIZE: u32 = 20;
    pub const NESW_RESIZE: u32 = 21;
    pub const EW_RESIZE: u32 = 22;
    pub const NWSE_RESIZE: u32 = 23;
    pub const COL_RESIZE: u32 = 24;
    pub const ROW_RESIZE: u32 = 25;
}

/// `PointerLock::mode` values.
pub mod pointer_lock {
    pub const UNLOCK: u32 = 0;
    pub const LOCK: u32 = 1;
    pub const PIN: u32 = 2;
    pub const UNPIN: u32 = 3;
    pub const REPIN: u32 = 4;
}

/// `MenuItem::kind` bits: the node kind in the low byte, then flags.
pub mod menu_kind {
    pub const SUB: u32 = 0;
    pub const ITEM: u32 = 1;
    pub const LINE: u32 = 2;
    pub const SHIFT: u32 = 1 << 8;
    pub const DISABLED: u32 = 1 << 9;
    /// the application's Quit item: `terminate:`, not a command
    pub const QUIT: u32 = 1 << 10;
    /// the item shows a check mark state (`CHECKED` says which)
    pub const CHECKABLE: u32 = 1 << 11;
    pub const CHECKED: u32 = 1 << 12;
    /// the application's About item: the system's About panel (name, version, icon from the
    /// bundle), not a command
    pub const ABOUT: u32 = 1 << 13;
    /// the item is in the Dock icon's menu too (macOS; the system lists the app's windows there)
    pub const DOCK: u32 = 1 << 14;
}

/// `FileDialog::kind`: the dialog in the low byte, bit 8: choose several.
pub mod dialog_kind {
    pub const SELECT_FILE: u32 = 0;
    pub const SAVE_FILE: u32 = 1;
    pub const SELECT_FOLDER: u32 = 2;
    pub const SAVE_FOLDER: u32 = 3;
    pub const MULTIPLE: u32 = 1 << 8;
}

/// What `hal_open` is asked for.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenReq {
    /// [`backend`] id
    pub backend: u32,
    /// Identity of the app: opening a new session with the same non-zero key closes the old one.
    pub app_key: u64,
    pub flags: u32,
    pub dpi_hint: f32,
    /// The domain that started this one (0 = none): the session's windows are then embedded
    /// windows lent to the parent. Only valid for a session a privileged parent asked for with
    /// `DomainStart` (the HAL hands the host the `app_key` to open it with); any other claim is
    /// refused. `Hal::open_domain` (host code) may name a parent directly.
    pub parent: u32,
}

impl OpenReq {
    /// Native apps and their host choose the same device and window mode.
    pub fn from_env(app_key: u64, window_flags: u32, dpi_hint: f32) -> Self {
        let hidden = std::env::var_os("MAKEPAD_HIDE_WINDOWS").is_some();
        let name = std::env::var("MAKEPAD_HAL_BACKEND").or_else(|unset| match std::env::var("MAKEPAD_GPU") {
            // makepad's older name for it, which released apps told Linux users to set
            Ok(old) if cfg!(all(target_os = "linux", not(makepad_os))) => {
                let backend = match old.trim().to_ascii_lowercase().as_str() {
                    "gl" | "opengl" | "gles" | "opengles" => "gl",
                    "vulkan" | "vk" => "vulkan",
                    _ => "auto",
                };
                eprintln!("[hal] MAKEPAD_GPU is now called MAKEPAD_HAL_BACKEND; using MAKEPAD_HAL_BACKEND={backend}");
                Ok(backend.into())
            }
            _ => Err(unset),
        });
        let (backend, flags) = Self::select_backend(name.as_deref(), window_flags, hidden);
        Self { backend, flags, app_key, dpi_hint, parent: 0 }
    }

    fn select_backend(name: Result<&str, &std::env::VarError>, window_flags: u32, hidden: bool) -> (u32, u32) {
        match name {
            Ok("headless") => (backend_id::HEADLESS, 0),
            Ok("offscreen") if cfg!(target_vendor = "apple") => (backend_id::METAL, open_flags::OFFSCREEN_WINDOWS),
            Ok("offscreen") if cfg!(all(target_os = "linux", not(makepad_os))) => (backend_id::AUTO, open_flags::OFFSCREEN_WINDOWS),
            Ok("offscreen") if cfg!(windows) => (backend_id::D3D11, open_flags::OFFSCREEN_WINDOWS),
            // An explicit native backend keeps OS windows for accessibility/automation.
            // MAKEPAD_HIDE_WINDOWS hides the Win32 HWNDs; "offscreen" creates none.
            Ok("d3d11") if cfg!(windows) => (backend_id::D3D11, window_flags),
            Ok("offscreen") => (backend_id::HEADLESS, 0),
            Ok("metal") => (backend_id::METAL, window_flags),
            Ok("nvchannel") => (backend_id::NVCHANNEL, window_flags),
            Ok("mali") => (backend_id::MALI, window_flags),
            Ok("amd") => (backend_id::AMD, window_flags),
            Ok("intel") => (backend_id::INTEL, window_flags),
            Ok("agx") => (backend_id::AGX, window_flags),
            Ok("gl") if cfg!(all(target_os = "linux", not(makepad_os))) => (backend_id::GL, window_flags | if hidden { open_flags::OFFSCREEN_WINDOWS } else { 0 }),
            Ok("gl") if cfg!(target_os = "android") => (backend_id::GL, window_flags),
            Ok("vulkan") if cfg!(all(target_os = "linux", not(makepad_os))) && !hidden => (backend_id::VULKAN, window_flags),
            Ok("vulkan") if cfg!(target_os = "android") => (backend_id::VULKAN, window_flags),
            Ok("vulkan") => (backend_id::VULKAN, window_flags | open_flags::OFFSCREEN_WINDOWS),
            Ok(other) if !matches!(other, "" | "auto") => {
                eprintln!("[hal] MAKEPAD_HAL_BACKEND={other:?} isn't known on this platform (Linux and Android take auto, gl or vulkan); using the default");
                Self::select_backend(Ok("auto"), window_flags, hidden)
            }
            _ if cfg!(target_vendor = "apple") && hidden => (backend_id::METAL, open_flags::OFFSCREEN_WINDOWS),
            _ if cfg!(target_vendor = "apple") => (backend_id::METAL, window_flags),
            _ if cfg!(all(target_os = "linux", not(makepad_os))) => (backend_id::AUTO, if hidden { window_flags | open_flags::OFFSCREEN_WINDOWS } else { window_flags }),
            // Vulkan where the device has 1.1, else GLES (`backend::android::open`)
            _ if cfg!(target_os = "android") => (backend_id::AUTO, window_flags),
            _ if cfg!(windows) => (backend_id::D3D11, if hidden { window_flags | open_flags::OFFSCREEN_WINDOWS } else { window_flags }),
            _ if cfg!(makepad_os) => (backend_id::AUTO, window_flags),
            _ => (backend_id::HEADLESS, 0),
        }
    }
}

#[test]
fn explicit_nvchannel_keeps_window_flags() {
    let flags = open_flags::OFFSCREEN_WINDOWS;
    assert_eq!(OpenReq::select_backend(Ok("nvchannel"), flags, false), (backend_id::NVCHANNEL, flags));
}

/// What `hal_open` answers: the session id (0 = refused) and the capabilities that select the
/// shader codegen.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HalInfo {
    pub session: u32,
    pub backend: u32,
    pub dialect: u32,
    pub flags: u32,
    /// bit per [`format`]
    pub formats: u64,
    /// Writable storage-image formats, one bit per `format`.
    pub storage_formats: u64,
    pub max_workgroup_size: [u32; 3],
    pub max_workgroup_invocations: u32,
    /// The sample counts a pass may ask for ([`Pass::samples`]): bit n set = 2^n samples per
    /// pixel (1: single sampling only, no MSAA).
    pub msaa: u32,
    pub dpi: f32,
    pub max_texture: u32,
    pub max_window: [u32; 2],
    /// the largest single GPU buffer the device allocates, in bytes; 0 = unknown
    pub max_buffer: u64,
    /// the memory the device works in, in bytes; 0 = unknown
    pub working_set: u64,
    /// The GPU's PCI vendor id (0 = unknown; Apple GPUs report 0x106b).
    pub vendor_id: u32,
    /// [`device_kind`]: integrated, discrete, virtual or a software rasterizer.
    pub device_kind: u32,
    /// The device's name as the driver reports it, UTF-8, zero-padded (a fixed
    /// array: this struct crosses the HAL pipe as plain data). An app picks its
    /// graphics quality from it ([`HalInfo::device_name`]).
    pub device_name: [u64; 8],
    /// Single-level sampled 3D formats, one bit per format. Empty on unsupported devices.
    pub volume_formats: u64,
    /// Maximum width, height and depth for every advertised volume format.
    pub max_volume_dimension: u32,
    /// Required alignment for uniform buffer offsets. Zero selects 256 bytes.
    pub uniform_align: u32,
    /// Maximum single uniform block in bytes. Zero selects 65536 bytes.
    pub max_uniform_block: u32,
    /// Frames of a window the backend queues before a present waits (its swapchain's images
    /// less the one on screen): how many a session keeps on the GPU at once
    /// ([`HalInfo::frames_in_flight`]). Zero selects two.
    pub max_frames_in_flight: u32,
}

/// What kind of GPU a backend runs on (`HalInfo::device_kind`).
pub mod device_kind {
    pub const UNKNOWN: u32 = 0;
    pub const INTEGRATED: u32 = 1;
    pub const DISCRETE: u32 = 2;
    pub const VIRTUAL: u32 = 3;
    pub const SOFTWARE: u32 = 4;
}

impl HalInfo {
    pub fn effective_uniform_align(&self) -> u32 {
        if self.uniform_align == 0 { 256 } else { self.uniform_align.clamp(16, 256).next_power_of_two() }
    }

    pub fn effective_max_uniform_block(&self) -> u32 {
        if self.max_uniform_block == 0 { 65_536 } else { self.max_uniform_block.max(16_384) }
    }

    /// The frames a session keeps in flight before its next beat waits for the oldest
    /// (`max_frames_in_flight`, two when the backend does not say; one to eight).
    pub fn frames_in_flight(&self) -> usize {
        if self.max_frames_in_flight == 0 { 2 } else { self.max_frames_in_flight.clamp(1, 8) as usize }
    }

    /// Whether this device accepts a pipeline that samples a 3D texture.
    pub fn sampled_volume_support(&self) -> Result<(), &'static str> {
        if self.volume_formats != 0 && self.max_volume_dimension != 0 { return Ok(()); }
        Err(match self.backend {
            backend_id::VULKAN => "volume textures aren't available on Vulkan yet",
            backend_id::D3D11 => "volume textures aren't available on D3D11 yet",
            backend_id::GL => "volume textures aren't available on GLES yet",
            _ => "volume textures aren't available on this backend yet",
        })
    }

    /// The device name (empty when the backend does not know it).
    pub fn device_name(&self) -> String {
        let bytes: Vec<u8> = self.device_name.iter().flat_map(|w| w.to_le_bytes()).take_while(|b| *b != 0).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Store `name`, cut at a character boundary to fit.
    pub fn set_device_name(&mut self, name: &str) {
        let mut end = name.len().min(63);
        while !name.is_char_boundary(end) { end -= 1; }
        let mut bytes = [0u8; 64];
        bytes[..end].copy_from_slice(&name.as_bytes()[..end]);
        for (i, w) in self.device_name.iter_mut().enumerate() {
            *w = u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap());
        }
    }

    /// Field by field, little-endian, for an event payload (`BackendChanged`).
    /// Every field is named, so a new one can't be left out of the payload.
    pub fn to_bytes(&self) -> Vec<u8> {
        let Self { session, backend, dialect, flags, formats, storage_formats, volume_formats, max_volume_dimension, uniform_align, max_uniform_block, max_workgroup_size, max_workgroup_invocations,
            msaa, dpi, max_texture, max_window, max_buffer, working_set, vendor_id, device_kind, device_name, max_frames_in_flight } = *self;
        let words = [session, backend, dialect, flags, max_workgroup_size[0], max_workgroup_size[1], max_workgroup_size[2],
            max_workgroup_invocations, msaa, dpi.to_bits(), max_texture, max_window[0], max_window[1], vendor_id, device_kind];
        let longs = [formats, storage_formats, max_buffer, working_set].into_iter().chain(device_name);
        words.iter().flat_map(|w| w.to_le_bytes()).chain(longs.flat_map(u64::to_le_bytes))
            .chain(volume_formats.to_le_bytes()).chain(max_volume_dimension.to_le_bytes()).chain(uniform_align.to_le_bytes()).chain(max_uniform_block.to_le_bytes())
            .chain(max_frames_in_flight.to_le_bytes()).collect()
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        // 15 u32 words, then 12 u64s (4 fields and the 8 of `device_name`), as `to_bytes` writes them
        const WORDS: usize = 15;
        const VOLUME: usize = WORDS * 4 + 12 * 8;
        let (volume_formats, max_volume_dimension, uniform_align, max_uniform_block, max_frames_in_flight) = match bytes.get(VOLUME..)? {
            [] => (0, 0, 256, 65_536, 0),
            tail if matches!(tail.len(), 12 | 20 | 24) => {
                let word = |i| u32::from_le_bytes(tail[i..i + 4].try_into().unwrap());
                let (align, max) = if tail.len() >= 20 { (word(12), word(16)) } else { (256, 65_536) };
                let frames = if tail.len() == 24 { word(20) } else { 0 };
                (u64::from_le_bytes(tail[..8].try_into().ok()?), word(8), align, max, frames)
            }
            _ => return None,
        };
        let w = |i: usize| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
        let l = |i: usize| u64::from_le_bytes(bytes[WORDS * 4 + i * 8..WORDS * 4 + i * 8 + 8].try_into().unwrap());
        Some(Self { session: w(0), backend: w(1), dialect: w(2), flags: w(3), max_workgroup_size: [w(4), w(5), w(6)],
            max_workgroup_invocations: w(7), msaa: w(8), dpi: f32::from_bits(w(9)), max_texture: w(10), max_window: [w(11), w(12)],
            volume_formats, max_volume_dimension, uniform_align, max_uniform_block, max_frames_in_flight, vendor_id: w(13), device_kind: w(14), formats: l(0), storage_formats: l(1), max_buffer: l(2), working_set: l(3),
            device_name: std::array::from_fn(|i| l(4 + i)) })
    }
}

#[cfg(test)]
mod hal_info_tests {
    use super::*;

    #[test]
    fn frames_in_flight_travel_with_the_info_and_default_to_two() {
        assert_eq!(HalInfo::default().frames_in_flight(), 2, "a backend that does not say");
        let info = HalInfo { max_frames_in_flight: 3, flags: info_flags::HW_CURSOR, ..Default::default() };
        assert_eq!(info.frames_in_flight(), 3);
        assert_eq!(HalInfo { max_frames_in_flight: 99, ..Default::default() }.frames_in_flight(), 8);
        let back = HalInfo::from_bytes(&info.to_bytes()).unwrap();
        assert_eq!((back.max_frames_in_flight, back.flags), (3, info_flags::HW_CURSOR));
        let older = &info.to_bytes()[..info.to_bytes().len() - 4];
        assert_eq!(HalInfo::from_bytes(older).unwrap().frames_in_flight(), 2, "a payload without the field");
    }
}

/// A PDF print operation's outcome (`PrintResult::status`).
pub mod print_status {
    pub const PRINTED: u32 = 0;
    pub const CANCELLED: u32 = 1;
    pub const UNSUPPORTED: u32 = 2;
    pub const FAILED: u32 = 3;
}

/// Backend ids (`OpenReq::backend`, `HalInfo::backend`).
pub mod backend_id {
    pub const HEADLESS: u32 = 0;
    /// Metal (macOS)
    pub const METAL: u32 = 1;
    /// Vulkan (Linux desktop, or explicit offscreen/externally supplied surfaces).
    pub const VULKAN: u32 = 2;
    /// Direct3D 11 (Windows)
    pub const D3D11: u32 = 3;
    /// OpenGL ES 3 through EGL (Linux X11, Wayland and offscreen).
    pub const GL: u32 = 4;
    /// A GPU driven through its own command channels, with no graphics API between: a backend a
    /// host registers (`Hal::register_backend`).
    pub const NVCHANNEL: u32 = 5;
    /// ARM Mali-T860 (Midgard v5) hardware GPU backend registered by MakepadOS (`Hal::register_backend`).
    pub const MALI: u32 = 6;
    /// AMD GCN5 / RDNA2 / RDNA3 / RDNA3.5 / RDNA4 hardware GPU backend registered by MakepadOS (`Hal::register_backend`).
    pub const AMD: u32 = 7;
    /// Intel Gen12 / Xe-LP / Xe-HPG / Xe-LPG / Xe2 hardware GPU backend registered by MakepadOS (`Hal::register_backend`).
    pub const INTEL: u32 = 8;
    /// Apple Silicon AGX (`G13`/`G14`/`G16G`) hardware GPU backend registered by MakepadOS (`Hal::register_backend`).
    pub const AGX: u32 = 9;
    /// Request Vulkan first, then GLES. HalInfo always returns the selected backend.
    pub const AUTO: u32 = u32::MAX - 1;
    pub const NONE: u32 = u32::MAX;
}

/// Shader dialects (`HalInfo::dialect`, `PipelineCreate`).
pub mod dialect {
    pub const NONE: u32 = 0;
    pub const MSL: u32 = 1;
    pub const SPIRV: u32 = 2;
    pub const HLSL: u32 = 3;
    pub const GLSL: u32 = 4;
    /// A container of the GPU's own machine code (the channel backend's).
    pub const SASS: u32 = 5;
    /// ARM Mali Midgard (Mali-T860) compiled VLIW shader container (`MKPMAL1`).
    pub const MIDGARD: u32 = 6;
    /// AMD GCN5 / RDNA2 / RDNA3 compiled GPU shader container (`MKPAMD1`).
    pub const AMDGPU: u32 = 7;
    /// Intel Gen12 / Xe-HPG / Xe2 compiled EU/XVE shader container (`MKPINT1`).
    pub const INTEL_XE: u32 = 8;
    /// Apple Silicon AGX (`AGX2` / `Apple9`) compiled shader container (`MKPAGX1`).
    pub const AGX: u32 = 9;
}

/// Texture formats and their size.
pub mod format {
    pub const RGBA8: u32 = 0;
    pub const BGRA8: u32 = 1;
    pub const R8: u32 = 2;
    pub const RG8: u32 = 3;
    pub const RGBA16F: u32 = 4;
    pub const RGBA32F: u32 = 5;
    pub const DEPTH32F: u32 = 6;
    pub const DEPTH24_STENCIL8: u32 = 7;
    /// one-channel float render target / data texture
    pub const R32F: u32 = 8;
    /// two-channel half-float render target
    pub const RG16F: u32 = 9;
    /// one-channel unsigned-integer id buffer
    pub const R32UINT: u32 = 10;
    /// 4x4-texel blocks of 16 bytes (BC7 / BC5 UNORM, ASTC 4x4 LDR)
    pub const BC7: u32 = 11;
    pub const BC5: u32 = 12;
    pub const ASTC4X4: u32 = 13;
    /// one-channel half-float render target / data texture (filterable)
    pub const R16F: u32 = 14;
    /// two-channel 32-bit float render target / data texture
    pub const RG32F: u32 = 15;
    /// four-channel signed normalized 8-bit texture
    pub const RGBA8_SNORM: u32 = 16;
    /// packed 10-10-10-2 unsigned normalized color texture / render target
    pub const RGB10A2UNORM: u32 = 17;
    /// packed 11-11-10 unsigned float HDR color texture / render target
    pub const RG11B10F: u32 = 18;
    /// one-channel signed 32-bit integer texture / render target
    pub const R32SINT: u32 = 19;
    /// four-channel unsigned 32-bit integer texture / render target
    pub const RGBA32UINT: u32 = 20;
    /// four-channel signed 32-bit integer texture / render target
    pub const RGBA32SINT: u32 = 21;
    /// 16-bit unsigned normalized depth target
    pub const DEPTH16: u32 = 22;
    pub const COUNT: u32 = 23;
    /// RGBA8 with sRGB encoding on write (the shader outputs linear colour); supported on
    /// Vulkan, Metal, D3D11 and GLES 3.
    pub const RGBA8_SRGB: u32 = 32;
    /// A two-plane 4:2:0 picture for a video encoder: luma (one byte per pixel) then chroma (U V
    /// at half resolution both ways). A render pass draws into one plane, its layer: 0 luma (an
    /// R8 target of the texture's size), 1 chroma (RG8, half the size). Outside `COUNT`: D3D11
    /// alone maps it (a shared texture an encoder reads where it lies).
    pub const NV12: u32 = 33;
    /// The formats from here to `EXT_END` complete the WebGPU core set: integer, signed
    /// normalized, packed and sRGB variants of the formats above.
    pub const EXT_FIRST: u32 = 34;
    pub const R8_SNORM: u32 = 34;
    pub const R8_UINT: u32 = 35;
    pub const R8_SINT: u32 = 36;
    pub const RG8_SNORM: u32 = 37;
    pub const RG8_UINT: u32 = 38;
    pub const RG8_SINT: u32 = 39;
    pub const R16_UINT: u32 = 40;
    pub const R16_SINT: u32 = 41;
    pub const RG16_UINT: u32 = 42;
    pub const RG16_SINT: u32 = 43;
    pub const RGBA8_UINT: u32 = 44;
    pub const RGBA8_SINT: u32 = 45;
    pub const RGBA16_UINT: u32 = 46;
    pub const RGBA16_SINT: u32 = 47;
    pub const RG32_UINT: u32 = 48;
    pub const RG32_SINT: u32 = 49;
    /// packed 10-10-10-2 unsigned integer colour
    pub const RGB10A2_UINT: u32 = 50;
    /// shared-exponent 9-9-9-5 unsigned float, sampled only
    pub const RGB9E5_FLOAT: u32 = 51;
    /// BGRA8 with sRGB encoding on write
    pub const BGRA8_SRGB: u32 = 52;
    /// f32 depth with an 8-bit stencil. Uploads and readbacks take 8 bytes a texel: the f32
    /// depth, the stencil byte, 3 zero bytes (GL's `FLOAT_32_UNSIGNED_INT_24_8_REV`).
    pub const DEPTH32F_STENCIL8: u32 = 53;
    pub const EXT_END: u32 = 54;
    /// Symbolic colour attachment zero in a pipeline layout. The HAL resolves it to the
    /// render-target format it selected for that layout's window when building the state.
    pub const WINDOW_TARGET: u32 = u32::MAX - 1;

    /// Every format: the Makepad set, `RGBA8_SRGB` and the WebGPU completions (not `NV12`).
    pub fn all() -> impl Iterator<Item = u32> {
        (0..COUNT).chain([RGBA8_SRGB]).chain(EXT_FIRST..EXT_END)
    }

    /// Bytes per texel; 0 for an unknown format.
    pub const fn texel_bytes(f: u32) -> u64 {
        match f {
            RGBA8 | BGRA8 | DEPTH32F | DEPTH24_STENCIL8 | R32F | RG16F | R32UINT | RGBA8_SRGB
            | RGBA8_SNORM | RGB10A2UNORM | RG11B10F | R32SINT | RG16_UINT | RG16_SINT | RGBA8_UINT
            | RGBA8_SINT | RGB10A2_UINT | RGB9E5_FLOAT | BGRA8_SRGB => 4,
            // 16 bytes per 4x4 texels; NV12: its luma plane's (the chroma adds half: `level_bytes`)
            R8 | BC7 | BC5 | ASTC4X4 | NV12 | R8_SNORM | R8_UINT | R8_SINT => 1,
            RG8 | R16F | DEPTH16 | RG8_SNORM | RG8_UINT | RG8_SINT | R16_UINT | R16_SINT => 2,
            RGBA16F | RG32F | RGBA16_UINT | RGBA16_SINT | RG32_UINT | RG32_SINT | DEPTH32F_STENCIL8 => 8,
            RGBA32F | RGBA32UINT | RGBA32SINT => 16,
            _ => 0,
        }
    }

    /// Signed integer texels (a subset of [`is_integer`]).
    pub const fn is_sint(f: u32) -> bool {
        matches!(f, R32SINT | RGBA32SINT | R8_SINT | RG8_SINT | R16_SINT | RG16_SINT | RGBA8_SINT | RGBA16_SINT | RG32_SINT)
    }

    /// Unsigned or signed integer texels: never filtered, blended or averaged into mips.
    pub const fn is_integer(f: u32) -> bool {
        matches!(
            f,
            R32UINT | R32SINT | RGBA32UINT | RGBA32SINT | R8_UINT | R8_SINT | RG8_UINT | RG8_SINT | R16_UINT
                | R16_SINT | RG16_UINT | RG16_SINT | RGBA8_UINT | RGBA8_SINT | RGBA16_UINT | RGBA16_SINT
                | RG32_UINT | RG32_SINT | RGB10A2_UINT
        )
    }

    pub const fn name(f: u32) -> &'static str {
        match f {
            RGBA8 => "Rgba8",
            RGBA8_SRGB => "Rgba8Srgb",
            NV12 => "Nv12",
            BGRA8 => "Bgra8",
            R8 => "R8",
            RG8 => "Rg8",
            RGBA16F => "Rgba16F",
            RGBA32F => "Rgba32F",
            DEPTH32F => "Depth32F",
            DEPTH24_STENCIL8 => "Depth24Stencil8",
            DEPTH32F_STENCIL8 => "Depth32FStencil8",
            DEPTH16 => "Depth16",
            R32F => "R32F",
            RG16F => "Rg16F",
            R16F => "R16F",
            RG32F => "Rg32F",
            RGBA8_SNORM => "Rgba8Snorm",
            RGB10A2UNORM => "Rgb10A2Unorm",
            RG11B10F => "Rg11B10F",
            R32UINT => "R32Uint",
            R32SINT => "R32Sint",
            RGBA32UINT => "Rgba32Uint",
            RGBA32SINT => "Rgba32Sint",
            BC7 => "Bc7",
            BC5 => "Bc5",
            ASTC4X4 => "Astc4x4",
            R8_SNORM => "R8Snorm",
            R8_UINT => "R8Uint",
            R8_SINT => "R8Sint",
            RG8_SNORM => "Rg8Snorm",
            RG8_UINT => "Rg8Uint",
            RG8_SINT => "Rg8Sint",
            R16_UINT => "R16Uint",
            R16_SINT => "R16Sint",
            RG16_UINT => "Rg16Uint",
            RG16_SINT => "Rg16Sint",
            RGBA8_UINT => "Rgba8Uint",
            RGBA8_SINT => "Rgba8Sint",
            RGBA16_UINT => "Rgba16Uint",
            RGBA16_SINT => "Rgba16Sint",
            RG32_UINT => "Rg32Uint",
            RG32_SINT => "Rg32Sint",
            RGB10A2_UINT => "Rgb10A2Uint",
            RGB9E5_FLOAT => "Rgb9E5Float",
            BGRA8_SRGB => "Bgra8Srgb",
            _ => "unknown",
        }
    }

    pub const fn is_depth(f: u32) -> bool {
        f == DEPTH32F || f == DEPTH24_STENCIL8 || f == DEPTH16 || f == DEPTH32F_STENCIL8
    }

    /// A depth format with a stencil aspect.
    pub const fn has_stencil(f: u32) -> bool {
        f == DEPTH24_STENCIL8 || f == DEPTH32F_STENCIL8
    }

    /// A depth-stencil texel's bytes and the offset of its stencil byte in them.
    pub const fn stencil_byte(f: u32) -> Option<(usize, usize)> {
        match f {
            DEPTH24_STENCIL8 => Some((4, 3)),
            DEPTH32F_STENCIL8 => Some((8, 4)),
            _ => None,
        }
    }

    /// The planes a depth-stencil format's texels copy as: depth, 4 bytes a texel
    /// (DEPTH24_STENCIL8's 24-bit unorm in the low bits, DEPTH32F_STENCIL8's f32), and stencil,
    /// a byte a texel.
    pub fn split_depth_stencil(f: u32, texels: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
        let (stride, at) = stencil_byte(f)?;
        let low24 = f == DEPTH24_STENCIL8;
        let depth = texels.chunks_exact(stride).flat_map(|p| [p[0], p[1], p[2], if low24 { 0 } else { p[3] }]).collect();
        let stencil = texels.chunks_exact(stride).map(|p| p[at]).collect();
        Some((depth, stencil))
    }

    /// A depth-stencil format's texels from its planes ([`split_depth_stencil`]).
    pub fn join_depth_stencil(f: u32, depth: &[u8], stencil: &[u8]) -> Option<Vec<u8>> {
        let (stride, at) = stencil_byte(f)?;
        let mut texels = vec![0u8; stencil.len() * stride];
        for ((p, d), s) in texels.chunks_exact_mut(stride).zip(depth.chunks_exact(4)).zip(stencil) {
            p[..4].copy_from_slice(d);
            p[at] = *s;
        }
        Some(texels)
    }

    /// `f` without sRGB encoding: a copy between the two moves the bytes as they are.
    pub const fn linear(f: u32) -> u32 {
        match f {
            RGBA8_SRGB => RGBA8,
            BGRA8_SRGB => BGRA8,
            f => f,
        }
    }

    /// The render-target planes of `f` (a pass's layer picks one): 2 for NV12, else 1.
    pub const fn planes(f: u32) -> u32 {
        if f == NV12 { 2 } else { 1 }
    }

    pub const fn is_block(f: u32) -> bool {
        matches!(f, BC7 | BC5 | ASTC4X4)
    }

    /// Bytes of one mip level (one layer) of `w` x `h` texels; whole 4x4 blocks for the block
    /// formats. 0 for an unknown format.
    pub fn level_bytes(f: u32, w: u32, h: u32) -> u64 {
        if is_block(f) {
            (w.max(1) as u64).div_ceil(4) * (h.max(1) as u64).div_ceil(4) * 16
        } else if f == NV12 {
            w.max(1) as u64 * h.max(1) as u64 * 3 / 2
        } else {
            w.max(1) as u64 * h.max(1) as u64 * texel_bytes(f)
        }
    }
}

/// Texture usage bits (`TextureCreate` flags).
pub mod usage {
    pub const RENDER_TARGET: u16 = 1;
    pub const SAMPLED: u16 = 2;
    pub const SHARED: u16 = 4;
    pub const TRANSIENT: u16 = 8;
    /// a layered texture that is a 2D array even with six square colour layers (otherwise those
    /// are a cube: [`crate::session::TextureObj::is_cube`])
    pub const ARRAY: u16 = 16;
    pub const STORAGE: u16 = 32;
    /// Spatial z slices of a sampled 3D image. Mutually exclusive with ARRAY.
    pub const VOLUME: u16 = 64;
    /// A pass into level 0 keeps the other levels (a Web3D texture's levels are its own);
    /// without it a pass rebuilds them from level 0 ([`crate::session::TextureObj::auto_mips`]).
    pub const NO_AUTO_MIPS: u16 = 128;
    /// A display controller scans it out (a swapchain image, a cursor plane's picture): the
    /// backend lays it out the way its display reads, which may be tiled or compressed.
    pub const SCANOUT: u16 = 256;
    /// The CPU reads it back (`TextureReadback`, a capture): the backend may keep it where a
    /// copy out is cheap. Without it a readback still works, through a detiling copy.
    pub const READBACK: u16 = 512;
    /// Row-major linear texels, never tiled or compressed (a texture another device or the CPU
    /// maps as rows). Without it the backend picks the GPU's native layout.
    pub const LINEAR: u16 = 1024;
}

/// What each entry of [`Draw::uniforms`] holds.
pub mod uniform_slot {
    pub const DRAW_CALL: usize = 0;
    pub const DRAW_LIST: usize = 1;
    pub const DYN: usize = 2;
    pub const SCOPE: usize = 3;
}

/// Buffer kinds (`BufferCreate` flags).
pub mod buffer_kind {
    pub const INSTANCE: u16 = 0;
    pub const VERTEX: u16 = 1;
    pub const INDEX: u16 = 2;
    pub const UNIFORM: u16 = 3;
    pub const STORAGE: u16 = 4;
    pub const KIND_MASK: u16 = 255;
    pub const INDIRECT: u16 = 1 << 8;
    pub const READBACK: u16 = 1 << 9;
    /// For instance slabs: every `buffer_update` writes bytes that no submitted,
    /// uncompleted frame reads. A write at offset zero starts a fresh slab after its
    /// last reader completes. A draw reads only bytes written in the current slab.
    /// The backend writes in place without copying, renaming or zeroing storage to
    /// preserve bytes on the caller's behalf.
    pub const APPEND: u16 = 1 << 10;
}

/// `Pass::load` values.
pub mod pass_load {
    pub const LOAD: u8 = 0;
    pub const CLEAR: u8 = 1;
    pub const DONT_CARE: u8 = 2;
}

/// `Pass::store` values.
pub mod pass_store {
    /// The backend's rule: a colour attachment is stored, a depth attachment when something
    /// may read it later (`exec::depth_kept`).
    pub const AUTO: u8 = 0;
    pub const STORE: u8 = 1;
    /// Nothing reads it after the pass: a tile GPU never writes it out.
    pub const DONT_CARE: u8 = 2;
}

/// `Pass::stencil_load` values. Default `0` inherits `Pass::load[4]` for backwards compatibility.
pub mod pass_stencil_load {
    pub const INHERIT_DEPTH: u8 = 0;
    pub const LOAD: u8 = 1;
    pub const CLEAR: u8 = 2;
    pub const DONT_CARE: u8 = 3;
}

/// How input events encode their small enums. Shared by the backends that produce the events
/// and the Cx intake that reads them.
pub mod input {
    /// `mods` bits of the input events.
    pub const MOD_SHIFT: u32 = 1;
    pub const MOD_CONTROL: u32 = 2;
    pub const MOD_ALT: u32 = 4;
    pub const MOD_LOGO: u32 = 8;
    /// The input was injected. This bit travels in the event's modifiers or flags.
    pub const MOD_INJECTED: u32 = 1 << 31;
    /// On a pointer event: `x`/`y` are the app's layout points (a semantic node's bounds), not
    /// native points, so the intake takes them as they are instead of remapping a window's DPI
    /// override (a saved UI scale lays out in points of its own).
    pub const MOD_LAYOUT_POINTS: u32 = 1 << 30;

    // `MouseDown` / `MouseUp` `button` is the bit mask Cx's `MouseButton` uses (primary 1,
    // secondary 2, middle 4, back 8, forward 16). A key event's `key` is the index of the key in
    // the key-code table both sides share (`makepad_key_code::KEYCODE_VARIANTS`).

    /// `Scroll::phase`: the gesture phase of a trackpad scroll (`NONE` for a wheel).
    pub mod scroll {
        pub const NONE: u32 = 0;
        pub const BEGAN: u32 = 1;
        /// a raw finger contact with a zero delta
        pub const TOUCHED: u32 = 2;
        pub const CHANGED: u32 = 3;
        pub const ENDED: u32 = 4;
        pub const MOMENTUM: u32 = 5;
        pub const MOMENTUM_ENDED: u32 = 6;
    }

    /// `DragReply::to`
    pub mod reply {
        /// answers a `DragQuery`: `answer` is a [`drag_query`] value
        pub const QUERY: u32 = 0;
        /// answers a `DragOver`: `answer` is a [`drag_response`] value
        pub const OVER: u32 = 1;
    }

    /// What a window drag query found at the point.
    pub mod drag_query {
        pub const NO_ANSWER: u32 = 0;
        pub const CLIENT: u32 = 1;
        pub const CAPTION: u32 = 2;
        pub const SYS_MENU: u32 = 3;
    }

    /// What the app would do with the dragged items.
    pub mod drag_response {
        pub const NONE: u32 = 0;
        pub const COPY: u32 = 1;
        pub const LINK: u32 = 2;
        pub const MOVE: u32 = 3;
    }

    /// `Text::kind`
    pub mod text {
        pub const TYPED: u32 = 0;
        /// the text of the pasteboard, made by the HAL on the paste chord
        pub const PASTE: u32 = 1;
        /// the primary selection, made by the HAL on a middle press (X11, Wayland): the
        /// client takes it only where that press landed on the input with key focus
        pub const PRIMARY_PASTE: u32 = 2;
    }

    /// `Pinch::phase`
    pub mod pinch {
        pub const BEGIN: u32 = 0;
        pub const UPDATE: u32 = 1;
        pub const END: u32 = 2;
    }

    /// `TouchPoint::phase`
    pub mod touch {
        pub const START: u32 = 0;
        pub const MOVE: u32 = 1;
        pub const STOP: u32 = 2;
        pub const STABLE: u32 = 3;
    }

    /// `Ime::kind`: `start` / `end` of the event are the replaced range of the committed text.
    pub mod ime {
        pub const START: u32 = 0;
        pub const UPDATE: u32 = 1;
        pub const COMMIT: u32 = 2;
        pub const CANCEL: u32 = 3;
    }

    /// `BackGesture::state`: the step of the system back gesture.
    pub mod back_state {
        pub const START: u32 = 0;
        pub const MOVE: u32 = 1;
        pub const CANCEL: u32 = 2;
    }

    /// `BackGesture::edge`: the screen edge the back gesture started from.
    pub mod back_edge {
        pub const LEFT: u32 = 0;
        pub const RIGHT: u32 = 1;
        pub const NONE: u32 = 2;
    }

    /// `ImeAnimate::curve`: the soft keyboard's timing curve.
    pub mod ime_curve {
        pub const EASE_IN_OUT: u32 = 0;
        pub const EASE_IN: u32 = 1;
        pub const EASE_OUT: u32 = 2;
        pub const LINEAR: u32 = 3;
    }

    /// `ImeShow::config`: the text field's flags (bits 0..3) and its soft keyboard (the fields
    /// below, each the index of the Cx enum's variant in declaration order).
    pub mod ime_config {
        pub const MULTILINE: u32 = 1;
        pub const SECURE: u32 = 1 << 1;
        pub const SUBMIT_ON_ENTER: u32 = 1 << 2;
        pub const READ_ONLY: u32 = 1 << 3;
        /// `InputMode` (4 bits)
        pub const INPUT_MODE_SHIFT: u32 = 8;
        /// `AutoCapitalize` (2 bits)
        pub const AUTOCAPITALIZE_SHIFT: u32 = 12;
        /// `AutoCorrect` (2 bits)
        pub const AUTOCORRECT_SHIFT: u32 = 14;
        /// `ReturnKeyType` (4 bits)
        pub const RETURN_KEY_SHIFT: u32 = 16;
        /// `TextInputContentType` (4 bits)
        pub const CONTENT_TYPE_SHIFT: u32 = 20;
        /// The field of `config` at `shift`, `bits` wide.
        pub fn field(config: u32, shift: u32, bits: u32) -> u32 {
            (config >> shift) & ((1 << bits) - 1)
        }
    }

    /// `DragItem::kind`
    pub mod drag_item {
        pub const FILE: u32 = 0;
        pub const STRING: u32 = 1;
        /// A file the app is still making for a drag out (`crate::drag_promise`): the string is
        /// `<final path>\n<mime type>`. Only in `DragStart`.
        pub const PROMISE: u32 = 2;
    }
}

/// Window kinds (`WindowCreate`).
pub mod window_kind {
    pub const NORMAL: u32 = 0;
    pub const POPUP: u32 = 1;
    pub const CHROMELESS: u32 = 2;
    /// A window in another process's compositor. No OS window or drawable is created.
    /// The host supplies geometry and ticks; each frame names its imported image in
    /// `Pass::color[0]`. Completion is reported against the window as usual.
    pub const HOSTED: u32 = 3;
    /// Session 0 only (`info_flags::WINDOW_BADGES`): a badge's place over a window of session 0
    /// (`parent`) at `geom`, in the parent's points (top left). It has no surface and no frames
    /// (session 0 draws badges in the window's badge layer, `target::BADGES`); it is never
    /// adopted and is the HAL's own object, not the window system's. Made with
    /// `window_style::BADGE_HOVER`, session 0 sees the pointer move over it (copies of the moves as
    /// events of the badge, and a `MouseLeave` of it); input itself always stays the window's.
    pub const BADGE: u32 = 4;
    /// A tray app's dropdown: borderless, not resizable, above other windows, no Dock / taskbar
    /// entry of its own, made hidden. `WindowAtTray` places and shows it under its tray icon; its
    /// focus loss answers `PopupDismissed` (the app hides it). No parent.
    pub const DROPDOWN: u32 = 5;
    /// A head-mounted display's stereo view (`info_flags::XR`): the shell sizes it (its geom is
    /// both eyes side by side, the left eye in the left half) and paces it with `XrFrame` events,
    /// each followed by the window's FrameReady. A frame must be drawn with the eyes of the
    /// newest `XrFrame`; the shell shows it as the runtime's projection layer with those eyes.
    pub const XR: u32 = 6;
    /// A parentless, borderless notice, initially hidden. `WindowAtCorner` shows it above
    /// other windows on every Space. It never becomes key or sends `PopupDismissed`.
    pub const NOTICE: u32 = 7;
}

/// A corner of the primary screen's work area for `WindowAtCorner`.
pub mod screen_corner {
    pub const TOP_LEFT: u32 = 0;
    pub const TOP_RIGHT: u32 = 1;
    pub const BOTTOM_LEFT: u32 = 2;
    pub const BOTTOM_RIGHT: u32 = 3;
}

/// An XR display's kind (`XrDisplay` events): how it is used, which an app may ask to choose
/// its placement and UI.
pub mod xr_display_kind {
    /// Worn on the head: a headset (two eyes, lenses, hands or controllers).
    pub const WORN: u32 = 0;
    /// Held in the hand: a window onto the room (a phone or tablet: one view, a touch screen,
    /// no lens).
    pub const HANDHELD: u32 = 1;
}

/// `TraySet::flags`.
pub mod tray_flags {
    /// a primary click answers `TrayClick`, the menu opens on a secondary click
    pub const DROPDOWN: u32 = 1;
}

/// `TextureImport::kind`.
pub mod texture_handle {
    /// The backend's native shared image handle (Metal: a global IOSurface ID).
    pub const NATIVE: u32 = 0;
    /// The luma plane of a native biplanar 4:2:0 picture (Metal: plane 0 of a `420v`/`420f`
    /// IOSurface, by global id), as an R8 texture.
    pub const LUMA: u32 = 1;
    /// Its interleaved chroma plane (Metal: plane 1), as an RG8 texture of half the size.
    pub const CHROMA: u32 = 2;
    /// A decoder's whole picture (Vulkan on Android: a stream decoder's picture ticket, a Y'CbCr
    /// hardware buffer) as one video texture: sampled from a `texture_video` slot it gives the
    /// picture's raw codes (.g = Y', .b = Cb, .r = Cr, 0..1 of the 8-bit range).
    pub const VIDEO: u32 = 3;
    /// An XR runtime's environment depth image (Vulkan on Android: a ticket of the XR shell's,
    /// `XrDepth::image`): both eyes' layers as a 2D array texture, sampled from a
    /// `texture_2d_array` slot it gives the depth (0..1, the image's projection) in .r.
    pub const XR_DEPTH: u32 = 4;
    /// A single-channel Float32 IOSurface, sampled as R32F (linear metres in .r).
    pub const DEPTH_METRES: u32 = 5;
    /// A single-channel UInt8 confidence IOSurface, sampled as R8Unorm.
    pub const CONFIDENCE: u32 = 6;
}

/// The bits above the kind byte of `WindowCreate::kind`: how a macOS window is made (Cx's
/// `MacosWindowConfig`). Without any a normal window is titled, closable, miniaturizable and
/// resizable.
pub mod window_style {
    /// an `NSPanel` (a floating panel)
    pub const PANEL: u32 = 1 << 8;
    /// no title bar
    pub const BORDERLESS: u32 = 1 << 9;
    pub const NOT_CLOSABLE: u32 = 1 << 10;
    pub const NOT_MINIATURIZABLE: u32 = 1 << 11;
    pub const NOT_RESIZABLE: u32 = 1 << 12;
    /// window level above normal windows / at the status bar
    pub const LEVEL_FLOATING: u32 = 1 << 13;
    pub const LEVEL_STATUS: u32 = 1 << 14;
    /// a panel that does not activate the app
    pub const NON_ACTIVATING: u32 = 1 << 15;
    pub const KEY_ONLY_IF_NEEDED: u32 = 1 << 16;
    pub const JOIN_ALL_SPACES: u32 = 1 << 17;
    pub const FULLSCREEN_AUXILIARY: u32 = 1 << 18;
    /// the size is exact: not fitted to the attached displays (a capture size may exceed any)
    pub const EXACT_SIZE: u32 = 1 << 19;
    /// a badge (`window_kind::BADGE`) that sees the pointer hover over its rect (never input)
    pub const BADGE_HOVER: u32 = 1 << 20;
    /// With `BADGE_HOVER`: a press on the badge is session 0's (an event of the badge), not the window's.
    pub const BADGE_PRESS: u32 = 1 << 21;
}

/// Window states (`WindowState`).
pub mod window_state {
    pub const RESTORE: u32 = 0;
    pub const MINIMIZE: u32 = 1;
    pub const MAXIMIZE: u32 = 2;
    pub const FULLSCREEN: u32 = 3;
    pub const HIDE: u32 = 4;
    pub const SHOW: u32 = 5;
    /// The window's own close button (an app-drawn caption's): the window system answers
    /// `CloseRequested`, as for its native close, and the app decides; an embedded window asks
    /// its parent to close it.
    pub const CLOSE: u32 = 6;
}

/// `MobileUi::op`.
pub mod mobile_ui {
    /// `value` 1: dark status-bar icons (a light background), 0: light icons.
    pub const STATUS_BAR_DARK_ICONS: u32 = 0;
    /// `value`: `orientation::*`.
    pub const ORIENTATION: u32 = 1;
    /// `value` 1: the screen stays on (no idle dimming / lock).
    pub const KEEP_SCREEN_ON: u32 = 2;
    /// `value`: the screen edges (`edge::*` bits) whose system gestures wait for the app.
    pub const DEFER_SYSTEM_GESTURES: u32 = 3;
    /// `value`: the window's background, 0xAARRGGBB, which the OS shows until the app draws
    /// (a start or a resume).
    pub const APP_BACKGROUND: u32 = 4;
    /// The first frame waits on pipelines the cache didn't have, so the OS explains the wait until
    /// the app draws (Android's "compiling shaders" screen; `value` is unused).
    pub const SHADER_COMPILE_SCREEN: u32 = 5;

    pub mod orientation {
        pub const AUTO: u32 = 0;
        pub const PORTRAIT: u32 = 1;
        pub const LANDSCAPE: u32 = 2;
    }

    pub mod edge {
        pub const TOP: u32 = 1;
        pub const LEFT: u32 = 2;
        pub const BOTTOM: u32 = 4;
        pub const RIGHT: u32 = 8;
    }
}

/// `NativeAppearance::value`.
pub mod native_appearance {
    /// Follow the OS's own light/dark setting.
    pub const SYSTEM: u32 = 0;
    pub const LIGHT: u32 = 1;
    pub const DARK: u32 = 2;
}

/// `SelectionHandles::op`.
pub mod selection_handles {
    pub const SHOW: u32 = 0;
    pub const MOVE: u32 = 1;
    pub const HIDE: u32 = 2;
}

/// `Frame` target kinds.
pub mod target {
    /// A packet containing only compute passes, without a presentation target.
    pub const COMPUTE: u32 = 2;
    pub const WINDOW: u32 = 0;
    pub const TEXTURE: u32 = 1;
    /// Or-ed into `kind`: the frame is a pick frame. Its draws name pick-variant pipelines
    /// (ordinary `PipelineCreate`s of the shaders' pick code), its passes draw into id textures
    /// (8-bit), each draw writes `Draw::pick` and binds, after its `ntex` sampled textures
    /// (`pipeline_binding::TEXTURES`), the id twin of each sampled texture (element `i` of `pick_tex`).
    pub const PICK: u32 = 0x100;
    /// Or-ed into `kind` of a window frame: a recorder is due this frame. The HAL copies the
    /// presented window on the GPU into a capture buffer and answers with `ScreenSurface`.
    pub const CAPTURE: u32 = 0x200;
    /// Keep this window frame for a following `Snapshot`, without retaining every frame.
    pub const SNAPSHOT: u32 = 0x400;
    /// Executor-set flag: a session-0 overlay frame, never a transfer of ownership.
    pub const OVERLAY: u32 = 0x800;
    /// Or-ed into `kind` of a window frame of session 0 (`info_flags::WINDOW_BADGES`): the
    /// window's badge layer (the JIT ring, its tooltip), in window pixels, its passes loading
    /// what is under them. The HAL keeps it and draws it over every frame the window presents,
    /// whoever drew that frame (a borrower's too), until the next one; it presents the window
    /// again at once (the app may be idle). One with no draws ends the layer.
    pub const BADGES: u32 = 0x1000;
    /// Executor-set flag: the kept badge layer drawn again over a new frame of its window (no
    /// `FrameDone`: session 0 heard of that frame when it sent it).
    pub const REPLAY: u32 = 0x2000;
    /// The bits of `kind` that are flags; the rest is the target.
    pub const FLAGS: u32 = PICK | CAPTURE | SNAPSHOT | OVERLAY | BADGES | REPLAY;
}

/// Sampled volume shape in GL, HLSL and SPIR-V reflection and the Metal binding table.
pub const TEXTURE_SHAPE_3D: u32 = 7;
/// Storage image shape in SPIR-V reflection: a draw's fragment stage writes the first level its
/// `Pass::texture_mip_ranges` pair names (`info_flags::FRAGMENT_STORAGE_WRITES`). A pass neither
/// samples nor renders into an image its draws store to.
pub const TEXTURE_SHAPE_STORAGE: u32 = 8;

/// Layout of `PipelineDesc::bindings` (the blob's `[u32]` binding table): the buffer slot of each
/// uniform block (`NONE`: the shader has none), then the texture count and the custom uniform
/// buffer slots. A Metal pipeline with `METAL_TEXTURE_SHAPES` appends one shape per texture.
pub mod pipeline_binding {
    pub const DRAW_CALL: usize = 0;
    pub const PASS: usize = 1;
    pub const DRAW_LIST: usize = 2;
    pub const DYN: usize = 3;
    pub const SCOPE: usize = 4;
    pub const TEXTURES: usize = 5;
    /// the custom uniform buffer slots follow
    pub const BUFFERS: usize = 6;
    /// The most custom uniform buffers a pipeline binds: four in `Draw::ubufs`, the rest in its
    /// `DrawExt::ubufs_extra`.
    pub const MAX_CUSTOM_BUFFERS: usize = 32;
    pub const NONE: u32 = u32::MAX;
}

/// How the OS launched this process ([`crate::hal_launch`]).
pub mod launch {
    /// The window system has not said yet (macOS until `applicationDidFinishLaunching:`).
    pub const PENDING: u32 = 0;
    /// A launch the person sees: the app starts with its UI.
    pub const NORMAL: u32 = 1;
    /// A launch for background work alone (`open_flags::BACKGROUND_LAUNCH`).
    pub const BACKGROUND: u32 = 2;
}

/// `Lifecycle` event kinds.
pub mod lifecycle {
    pub const FOREGROUND: u32 = 0;
    pub const BACKGROUND: u32 = 1;
    pub const PAUSE: u32 = 2;
    pub const RESUME: u32 = 3;
    pub const QUIT_REQUESTED: u32 = 4;
    pub const DESTROYED: u32 = 5;
    pub const FOCUS_GAINED: u32 = 6;
    pub const FOCUS_LOST: u32 = 7;
    pub const SURFACE_LOST: u32 = 8;
    pub const SURFACE_AVAILABLE: u32 = 9;
    /// The system ends the session (Windows logoff or shutdown): the app stops now, with no
    /// quit request to answer or veto.
    pub const SHUTDOWN: u32 = 10;
}

/// One range of a grouped buffer read, in request order.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BufferReadRange { pub id: Id, pub offset: u64, pub len: u64 }

/// Where the parts table of a `BufferUpdateParts` command is in the writer's arena. Only the
/// writer makes one, over records it wrote itself: their bytes are memory the batch keeps
/// (`CmdWriter::buffer_update_parts`) or that its caller vouched for
/// ([`CmdWriter::buffer_update_parts_borrowed`](crate::buffers::CmdWriter::buffer_update_parts_borrowed)),
/// so no command can name arena bytes that merely look like records.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PartsTable(pub(crate) Range);

/// The writes of one buffer update, each a destination offset and the bytes to put there, in
/// order: what the same list of `buffer_update` commands would write. A decoded
/// `BufferUpdateParts` reads its records in the arena (offset, address, length); the HAL's own
/// one-part updates are a list.
#[derive(Clone, Copy)]
pub struct BufferParts<'a>(PartsSrc<'a>);

#[derive(Clone, Copy)]
enum PartsSrc<'a> {
    Records(&'a [u8]),
    List(&'a [(u64, &'a [u8])]),
}

impl<'a> BufferParts<'a> {
    /// Bytes of one record: offset, address and length, little-endian u64 each.
    pub const RECORD: usize = 24;

    pub(crate) fn records(table: &'a [u8]) -> Self {
        BufferParts(PartsSrc::Records(table))
    }

    /// Parts the caller holds as references.
    pub fn list(parts: &'a [(u64, &'a [u8])]) -> Self {
        BufferParts(PartsSrc::List(parts))
    }

    pub(crate) fn put_record(out: &mut Vec<u8>, off: u64, ptr: *const u8, len: usize) {
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&(ptr as usize as u64).to_le_bytes());
        out.extend_from_slice(&(len as u64).to_le_bytes());
    }

    /// Whether the table is whole records; a decoded command whose table is not is malformed.
    pub fn is_whole(&self) -> bool {
        match self.0 {
            PartsSrc::Records(b) => b.len() % Self::RECORD == 0,
            PartsSrc::List(_) => true,
        }
    }

    pub fn len(&self) -> usize {
        match self.0 {
            PartsSrc::Records(b) => b.len() / Self::RECORD,
            PartsSrc::List(l) => l.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// (offset, address, length) of each part, without reading its bytes.
    fn spans(&self) -> impl Iterator<Item = (u64, *const u8, usize)> + 'a {
        let (records, list) = match self.0 {
            PartsSrc::Records(b) => (b, &[][..]),
            PartsSrc::List(l) => (&[][..], l),
        };
        let word = |r: &[u8], at: usize| u64::from_le_bytes(r[at..at + 8].try_into().unwrap());
        records.chunks_exact(Self::RECORD).map(move |r| (word(r, 0), word(r, 8) as usize as *const u8, word(r, 16) as usize))
            .chain(list.iter().map(|(off, bytes)| (*off, bytes.as_ptr(), bytes.len())))
    }

    /// The bytes of all parts.
    pub fn total(&self) -> u64 {
        self.spans().map(|(_, _, len)| len as u64).sum()
    }

    /// Each part's offset and bytes, in order.
    ///
    /// # Safety
    /// A decoded command's parts point into memory lent for the `hal_submit` call that received
    /// it: read them inside that call only, as [`Slice::as_bytes`].
    pub unsafe fn iter(&self) -> impl Iterator<Item = (u64, &'a [u8])> + 'a {
        self.spans().map(|(off, ptr, len)| (off, unsafe { Slice { ptr, len }.as_bytes() }))
    }
}

/// Offsets and lengths: the addresses differ between the writer's copy and its source.
impl std::fmt::Debug for BufferParts<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.spans().map(|(off, _, len)| (off, len))).finish()
    }
}

/// The same writes from the same memory, as [`Slice`] compares.
impl PartialEq for BufferParts<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.spans().eq(other.spans())
    }
}

/// `Readback` event status.
pub mod readback {
    pub const OK: u32 = 0;
    /// The id was not a live texture / window.
    pub const STALE: u32 = 1;
    /// headless: this backend has no raster, `pixels` is empty
    pub const NO_RASTER: u32 = 2;
    /// A format that is not 8-bit colour: `pixels` are the texels in the texture's own layout
    /// (rows of the rect, tightly packed), depth as uploads take it: DEPTH16 a u16 unorm,
    /// DEPTH32F an f32, DEPTH24_STENCIL8 a u32 of 24-bit unorm depth under the stencil byte,
    /// DEPTH32F_STENCIL8 its 8-byte texel.
    /// 8-bit colour comes back as RGBA8 with `OK`.
    pub const NATIVE: u32 = 3;
    /// The GPU could not deliver the pixels (device lost, allocation refused).
    pub const FAILED: u32 = 4;
    /// A pick replay skipped a pending pipeline or sampled an incomplete pick target. Retry it.
    pub const INCOMPLETE: u32 = 5;
    pub const DEVICE_LOST: u32 = 6;
}

/// One element of `DragStart` / `DragMove` item arrays.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DragItem {
    pub kind: u32,
    /// In a command: a [`StrId`] of the session string table. In an event the table only runs
    /// Cx -> HAL, so the strings ride in the payload: `str` is the byte offset, from the start of
    /// the payload, of a (u32 length + utf8 bytes) record that follows the `count` items (see
    /// `buffers::pack_drag_items` / `read_drag_items`).
    pub str: StrId,
}

/// One element of the `MenuSet` array.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MenuItem {
    pub parent: u32,
    pub kind: u32,
    pub cmd: u64,
    pub key: u32,
    pub str: StrId,
}

/// One element of the `Touch` event array.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TouchPoint {
    pub id: u32,
    pub phase: u32,
    pub x: f32,
    pub y: f32,
    pub force: f32,
}

/// A tracked pose in the XR session's reference space: metres, a unit quaternion (x, y, z, w);
/// y up, -z forward at the start of the session, the floor at y = 0 when the runtime knows it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct XrPose {
    pub orientation: [f32; 4],
    pub position: [f32; 3],
}

/// The head at a moment (`hal_xr_locate_head`): its pose in the session's reference space (as
/// [`XrPose`]) and its motion then (m/s, rad/s in that space; zero when the runtime gave none).
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct XrHeadAt {
    pub orientation: [f32; 4],
    pub position: [f32; 3],
    pub linear_velocity: [f32; 3],
    pub angular_velocity: [f32; 3],
}

/// One eye of an `XrFrame`: where it is and its field of view (radians: left, right, up, down;
/// left and down negative).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct XrEye {
    pub pose: XrPose,
    pub fov: [f32; 4],
}

/// A world-tracked camera sample in native landscape sensor orientation.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ArFrameInfo {
    pub seq: u64,
    /// `ARFrame.timestamp` in nanoseconds on Apple's host clock. The device check confirms
    /// the common time base by comparing it with `clock_ns()` at delivery.
    pub time_ns: u64,
    /// Low byte from `ar_tracking`, next byte the ARKit reason for limited tracking.
    pub tracking: u32,
    /// Camera in session space (metres, y up, -z forward, long sensor side along x).
    /// Signed field of view in radians, ordered left, right, up, down.
    pub camera: XrEye,
    /// Focal lengths fx, fy and principal point cx, cy in sensor pixels.
    pub intrinsics: [f32; 4],
    /// Sensor width and height in pixels.
    pub image: [u32; 2],
    /// IOSurface ID of the full-range biplanar 4:2:0 image, or zero without a surface.
    /// The session holds the pixel buffers for the four newest sequences.
    pub picture: u64,
    /// One layer when present, zero otherwise. Both views match `camera`, with the same
    /// field of view as `picture`. The image is a `DEPTH_METRES` IOSurface of `width` by
    /// `height` pixels. Zero near and far mean linear metres in .r, no projection.
    /// Depth is measured along the camera's -z axis and shares the picture's lifetime.
    pub depth: XrDepth,
    /// IOSurface ID of the matching confidence map, or zero when unavailable. Its UInt8
    /// codes are 0 (low), 1 (medium), 2 (high). It shares the picture's lifetime.
    pub depth_confidence: u64,
}

pub mod ar_caps {
    pub const WORLD_TRACKING: u32 = 1;
    pub const SCENE_DEPTH: u32 = 2;
    /// The camera can provide temporally smoothed scene depth.
    pub const SMOOTHED_DEPTH: u32 = 4;
    /// The session can reconstruct a mesh of its surroundings.
    pub const SCENE_MESH: u32 = 8;
}

pub mod ar_tracking {
    pub const NOT_AVAILABLE: u32 = 0;
    pub const LIMITED: u32 = 1;
    pub const NORMAL: u32 = 2;
}

/// `ArState` values. RUNNING carries packed camera tracking in `code`, FAILED an error code.
pub mod ar_state {
    pub const STOPPED: u32 = 0;
    pub const RUNNING: u32 = 1;
    pub const INTERRUPTED: u32 = 2;
    pub const FAILED: u32 = 3;
    /// FAILED's code when the device or backend has no world tracking (ARKit's
    /// unsupported-configuration code).
    pub const NO_WORLD_TRACKING: i32 = 100;
}

/// One controller (the old Android backend's `XrController`, field for field): its grip and
/// aim poses, the analog trigger and grip (0..1), [`xr_controller`] bits and the thumbstick
/// (-1..1, up positive, as the runtime reports it).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct XrController {
    pub grip_pose: XrPose,
    pub aim_pose: XrPose,
    pub trigger: f32,
    pub grip: f32,
    pub buttons: u32,
    pub stick: [f32; 2],
}

/// `XrController::buttons` (the bits of Cx `XrController`).
pub mod xr_controller {
    pub const CLICK_X: u32 = 1 << 0;
    pub const CLICK_Y: u32 = 1 << 1;
    pub const CLICK_A: u32 = 1 << 2;
    pub const CLICK_B: u32 = 1 << 3;
    pub const CLICK_MENU: u32 = 1 << 4;
    /// the controller is tracked (its poses are valid)
    pub const ACTIVE: u32 = 1 << 5;
    pub const CLICK_THUMBSTICK: u32 = 1 << 6;
    pub const TOUCH_X: u32 = 1 << 7;
    pub const TOUCH_Y: u32 = 1 << 8;
    pub const TOUCH_A: u32 = 1 << 9;
    pub const TOUCH_B: u32 = 1 << 10;
    pub const TOUCH_THUMBSTICK: u32 = 1 << 11;
    pub const TOUCH_TRIGGER: u32 = 1 << 12;
    pub const TOUCH_THUMBREST: u32 = 1 << 13;
    /// The menu held (a long press), from the moment the left controller's menu button, or a
    /// tracked left hand's menu gesture, has been down a while until its release. The headset
    /// stream's server sets it on the left controller (its short press pauses the stream), also
    /// when only a hand holds the gesture.
    pub const HOLD_MENU: u32 = 1 << 14;
}

/// One tracked hand (XR_EXT_hand_tracking + XR_FB_hand_tracking_aim; the old backend's
/// `XrHand`, field for field): the 21 joints that are not finger tips (the 26 of the
/// extension without the tips), each tip as its distance from the joint before it, the aim
/// pose, [`xr_hand`] flags and the pinch strengths (index, middle, ring, little; 0..255).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct XrHand {
    pub flags: u32,
    pub joints: [XrPose; xr_hand::JOINT_COUNT],
    pub tips: [f32; 5],
    /// a bit per tip (1 << tip) whose distance is valid, and [`xr_hand::GRAB_ACTIVE`]
    pub tips_active: u32,
    pub aim_pose: XrPose,
    pub pinch: [u8; 4],
}

impl Default for XrHand {
    fn default() -> Self { XrHand { flags: 0, joints: [XrPose::default(); xr_hand::JOINT_COUNT], tips: [0.; 5], tips_active: 0, aim_pose: XrPose::default(), pinch: [0; 4] } }
}

/// `XrHand` flags, joint slots and pinch slots (the values of Cx `XrHand`).
pub mod xr_hand {
    pub const IN_VIEW: u32 = 1 << 0;
    pub const AIM_VALID: u32 = 1 << 1;
    pub const PINCH_INDEX: u32 = 1 << 2;
    pub const PINCH_MIDDLE: u32 = 1 << 3;
    pub const PINCH_RING: u32 = 1 << 4;
    pub const PINCH_LITTLE: u32 = 1 << 5;
    pub const DOMINANT_HAND: u32 = 1 << 6;
    pub const MENU_PRESSED: u32 = 1 << 7;
    /// in `tips_active`: the grasp (hand_interaction_ext) is held, with hysteresis
    pub const GRAB_ACTIVE: u32 = 1 << 5;
    pub const PINCH_STRENGTH_INDEX: usize = 0;
    pub const PINCH_STRENGTH_MIDDLE: usize = 1;
    pub const PINCH_STRENGTH_RING: usize = 2;
    pub const PINCH_STRENGTH_LITTLE: usize = 3;
    pub const JOINT_COUNT: usize = 21;
    pub const CENTER: usize = 0;
    pub const WRIST: usize = 1;
}

/// The payload of `XrFrame`: the head, both eyes (left, right), both controllers and both hands
/// (left, right) at the frame's predicted display time.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct XrFrame {
    pub head: XrPose,
    pub eyes: [XrEye; 2],
    pub controllers: [XrController; 2],
    pub hands: [XrHand; 2],
}

/// The header of an `XrDepth` event (`buffers::Wire`): the environment depth images of the
/// first `layers` eyes (XR_META_environment_depth), each `width` x `height` D16 texels
/// (row-major, little-endian u16, nonlinear: the depth of that eye's projection with
/// `near`/`far`, `far` 0 = infinite), eye 0's first, follow it in the payload. `views` are the depth camera of each eye in the local space (y
/// up, the floor at y = 0), at the time the depth was captured. `image`: the image itself for
/// the GPU (`texture_handle::XR_DEPTH` ticket; 0 none). A payload without texels announces a
/// newly acquired image (the GPU reads it from now on); the texels follow in a later event.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct XrDepth {
    pub width: u32,
    pub height: u32,
    pub layers: u32,
    pub near: f32,
    pub far: f32,
    pub views: [XrEye; 2],
    pub image: u64,
}

// ------------------------------------------------------------------ frames

/// One render pass of a frame. `draws` is an element range into the packet's draw array.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Pass {
    /// `pass_kind`; dispatches are byte ranges in the command arena.
    pub kind: u32,
    pub dispatches: Range,
    pub color: [Id; 4],
    pub depth: Id,
    /// per colour attachment, then depth: [`pass_load`]
    pub load: [u8; 5],
    /// per colour attachment: the clear colour (used when its `load` is CLEAR). An integer
    /// format's channels hold the bits of their exact `u32`/`i32` values (`f32::from_bits`).
    pub clear: [[f32; 4]; 4],
    pub clear_depth: f32,
    /// per colour attachment: the cube face / array slice it renders into
    pub layer: [u32; 4],
    /// x, y, w, h in target pixels. Draw scissors are relative to its origin; with an origin
    /// the pass clears and stores from the origin on. With `view_rects`: the area every view
    /// lies in, which the pass clears and stores.
    pub viewport: [f32; 4],
    pub dpi: f32,
    /// 0 or 1: one view. 2 (`info_flags::MULTIVIEW` only): multiview, both views in one pass --
    /// a window target is a two-layer image (one layer per view, each the viewport's size), the
    /// draws run their pipelines' multiview stages once and the GPU renders every layer, the
    /// pass uniforms' `_r` matrices being the second view's.
    pub views: u32,
    /// Samples per pixel: 0 or 1 single sampling; 2, 4 or 8 (a count in [`HalInfo::msaa`],
    /// else single sampled) an MSAA pass: it renders into multisampled colour and depth images
    /// of its attachments' formats and size the backend keeps per attachment, resolved into the
    /// attachments at its end (colour: the samples' average; depth: sample 0). A pass that loads
    /// continues the multisampled images (the second eye of a side-by-side target), not what
    /// another pass wrote into the attachments. The multisampled images last for the pass alone,
    /// never stored (on a tile GPU they stay in tile memory unless the pass spills them), unless a
    /// pass loads them: this one, or a later MSAA pass of the submit loading one of its
    /// attachments (`exec::twins_kept`).
    pub samples: u32,
    /// View zero's uniform block in the packet's stream.
    pub uniforms: Range,
    /// Distance between successive view blocks in bytes. Zero for a single view.
    pub uniform_stride: u32,
    pub draws: Range,
    pub name: StrId,
    pub owner: StrId,
    /// The rects that changed since frame `damage_since` (x, y, w, h in target pixels, `buffers::read_rects`).
    /// A target that still holds that frame can repaint just these; any other target repaints everything.
    pub damage: Range,
    /// The frame `damage` is measured from, or 0 when we don't know what changed.
    pub damage_since: u64,
    /// Empty: one view, `viewport`. Else n rects (x, y, w, h in target pixels inside
    /// `viewport`, `CmdWriter::put_rects`), the views side by side in one target (the eyes of a
    /// side-by-side stereo target): each draw runs once per rect in the same pass, with that
    /// rect as viewport and scissor bound and that view's block of `uniforms`. Draw scissors
    /// are relative to each rect's origin. Not with `views` 2, nor with `damage`.
    pub view_rects: Range,
    /// Stencil clear value when depth/stencil attachment is cleared.
    pub clear_stencil: u32,
    /// Independent stencil load action (`pass_stencil_load::*`); 0 inherits `load[4]`.
    pub stencil_load: u8,
    /// Mip level rendered for each colour attachment (default 0).
    pub color_mip: [u16; 4],
    /// Optional byte range in the arena holding [`DrawExt`] wire records for draws in this pass.
    pub draw_exts: Range,
    /// Optional byte range in the arena holding one [`PassColorExtra`] wire record: colour
    /// attachments 4.. of a pass with more than four (`buffers::pass_colors` reads them all).
    pub color_extra: Range,
    /// The array slice (cube face) and mip level `depth` renders into (default 0), as a colour
    /// attachment's `layer` and `color_mip`.
    pub depth_layer: u32,
    pub depth_mip: u16,
    /// Keep multisample attachment contents for a load in a subsequent submit.
    pub store_samples: u8,
    /// One pair (offset, length) per draw, pointing to its sampled textures' (base mip,
    /// mip count) pairs in binding order. Empty ranges and zero counts bind the full image.
    pub texture_mip_ranges: Range,
    /// per colour attachment, then depth: [`pass_store`], what is written out at the pass's end
    pub store: [u8; 5],
}

impl Pass {
    /// Resolves `stencil_load` into a `pass_load::*` constant.
    pub const fn effective_stencil_load(&self) -> u8 {
        match self.stencil_load {
            pass_stencil_load::LOAD => pass_load::LOAD,
            pass_stencil_load::CLEAR => pass_load::CLEAR,
            pass_stencil_load::DONT_CARE => pass_load::DONT_CARE,
            _ => self.load[4],
        }
    }
}

unsafe impl Plain for Pass {}

/// The most colour attachments a pass renders into: four in [`Pass::color`], the rest in its
/// [`Pass::color_extra`] record.
pub const MAX_COLOR_ATTACHMENTS: usize = 8;

/// Colour attachments 4..[`MAX_COLOR_ATTACHMENTS`] of a pass ([`Pass::color_extra`], a 124-byte
/// `Wire` record), each field as its [`Pass`] namesake.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PassColorExtra {
    pub color: [Id; 4],
    pub load: [u8; 4],
    pub clear: [[f32; 4]; 4],
    pub layer: [u32; 4],
    pub color_mip: [u16; 4],
}

/// One colour attachment of a pass with its [`Pass`] per-attachment state (`buffers::pass_colors`).
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ColorSlot {
    pub id: Id,
    /// [`pass_load`]
    pub load: u8,
    /// As [`Pass::clear`]: integer formats carry their values' bits.
    pub clear: [f32; 4],
    pub layer: u32,
    pub mip: u16,
}

/// A draw reads `count` rows from an instance buffer starting at row `off`.
/// [`Inst::none`] draws `count` instances without a buffer when the pipeline reads no instance inputs;
/// every backend refuses it for a pipeline that does.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Inst {
    pub id: Id,
    pub off: u32,
    pub count: u32,
}

impl Inst {
    pub fn buffer(id: Id, off: u32, count: u32) -> Inst {
        Inst { id, off, count }
    }

    pub fn none(count: u32) -> Inst {
        Inst { id: Id::NONE, off: 0, count }
    }
}

/// Face-culling mode. Front faces are counter-clockwise in clip space.
#[relax_api(plain)]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CullMode {
    #[default]
    None = 0,
    Back = 1,
    Front = 2,
}

/// One draw call. `inst_ranges` is an element range into the arena's `[u32; 2]` (first, count)
/// array for recorded instances.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Draw {
    /// Storage ids in reflection order, encoded like `tex`.
    pub storage_buffers: Range,
    pub pipeline: Id,
    pub vb: Id,
    pub ib: Id,
    /// first, count
    pub index: [u32; 2],
    pub inst: Inst,
    pub inst_ranges: Range,
    /// Packet-relative byte ranges for the draw call, list, dynamic and scope uniforms.
    pub uniforms: [Range; 4],
    pub ubufs: [Id; 4],
    /// The sampled textures, one per texture the pipeline samples (`pipeline_binding::TEXTURES`),
    /// in binding order: an ELEMENT range into the arena's `[u32; 2]` (index, gen) array, as
    /// [`CmdWriter::put_ids`](crate::buffers::CmdWriter::put_ids) writes it and
    /// [`id_at`](crate::buffers::id_at) reads it. No fixed slot count: a slot past the range is
    /// [`Id::NONE`].
    pub tex: Range,
    /// Id targets sampled by a PICK replay, parallel to `tex` (the same encoding).
    pub pick_tex: Range,
    pub scissor: [f32; 4],
    pub zbias: f32,
    pub pick: u32,
    /// [`Draw::DEPTH_WRITE`] | [`Draw::CULL`] | [`Draw::BLEND`] and the other `Draw` flag bits.
    pub flags: u32,
    pub owner: StrId,
    /// Cx draw-list id, draw-item id and the list's debug name
    pub list: u32,
    pub item: u32,
    pub list_name: StrId,
    /// instance AABB in target px; NaN = unknown
    pub bounds: [f32; 4],
    /// One bit for each of its pass's `damage` rects that this draw touches.
    pub damage: u32,
}

impl Draw {
    pub const DEPTH_WRITE: u32 = 1;
    /// Cull back faces (front = counter-clockwise in clip space).
    pub const CULL: u32 = 2;
    pub const BLEND: u32 = 4;
    /// the index buffer holds u32 indices (otherwise u16)
    pub const INDEX_U32: u32 = 8;
    /// triangles drawn as their edges (frame capture's wireframe view; backends without a line
    /// fill mode draw them filled)
    pub const WIREFRAME: u32 = 16;
    /// This draw never occludes input to native content below it.
    pub const INPUT_TRANSPARENT: u32 = 32;
    /// Strict greater-than depth comparison (otherwise less-equal).
    pub const DEPTH_GREATER: u32 = 64;
    /// Cull front faces. Setting both this bit and [`Draw::CULL`] is invalid.
    pub const CULL_FRONT: u32 = 128;
    pub const CULL_MASK: u32 = Self::CULL | Self::CULL_FRONT;
    /// Non-indexed draw: `Draw::index` holds `[first_vertex, vertex_count]` and `Draw::ib` is ignored.
    pub const NON_INDEXED: u32 = 256;

    pub const fn cull_mode(flags: u32) -> Option<CullMode> {
        match flags & Self::CULL_MASK {
            0 => Some(CullMode::None),
            Self::CULL => Some(CullMode::Back),
            Self::CULL_FRONT => Some(CullMode::Front),
            _ => None,
        }
    }

    pub const fn cull_flags(mode: CullMode) -> u32 {
        match mode {
            CullMode::None => 0,
            CullMode::Back => Self::CULL,
            CullMode::Front => Self::CULL_FRONT,
        }
    }
}

unsafe impl Plain for Draw {}

/// Geometry resolved by the frame builder in window pixels. Rectangles are x, y, width,
/// height; the transform is column-major. Radius order is top-left, top-right, bottom-right,
/// bottom-left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NativeLayerGeom {
    pub rect: [f32; 4],
    pub clip: [f32; 4],
    pub radius: [f32; 4],
    pub transform: [f32; 16],
    pub opacity: f32,
    pub flags: u32,
}

impl Default for NativeLayerGeom {
    fn default() -> Self {
        Self {
            rect: [0.0; 4], clip: [0.0; 4], radius: [0.0; 4],
            transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0,
                        0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0],
            opacity: 1.0, flags: crate::native_layer::layer_flags::VISIBLE,
        }
    }
}

/// One segment of a window pass. DRAWS names elements of the batch's draw array, all from the
/// same pass. NATIVE carries a layer's unclipped rect and clip in window pixels (x, y, width,
/// height), corner radii, and a column-major transform. `occluders` is an ELEMENT range of
/// `[f32; 4]` x, y, width, height rectangles in the byte arena (`buffers::read_rects`).
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layer {
    pub kind: u32,
    pub draws: Range,
    pub native: Id,
    pub rect: [f32; 4],
    pub clip: [f32; 4],
    pub radius: [f32; 4],
    pub transform: [f32; 16],
    pub opacity: f32,
    pub flags: u32,
    pub occluders: Range,
}

impl Layer {
    pub const DRAWS: u32 = 0;
    pub const NATIVE: u32 = 1;
}

impl Default for Layer {
    fn default() -> Self {
        let g = NativeLayerGeom::default();
        Self { kind: Self::DRAWS, draws: Range::default(), native: Id::NONE,
            rect: g.rect, clip: g.clip, radius: g.radius, transform: g.transform,
            opacity: g.opacity, flags: g.flags, occluders: Range::default() }
    }
}

unsafe impl Plain for Layer {}

/// Timing Cx measured for the frame, in absolute raw monotonic ns (see [`clock_ns`]).
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameMeta {
    pub build_start_ns: u64,
    pub build_end_ns: u64,
    /// the causing (oldest consumed) input event
    pub input_ns: u64,
    /// start, end per CPU phase of the app's beat (0, 0: none): dispatch (services, timers),
    /// next-frame callbacks, draw (the draw event walk, shader compiles), then build / submit
    /// (unused; the pass's build is `build_start_ns..build_end_ns`) and the event loop's wait for
    /// the GPU before the beat (its frames in flight: `gpu-wait`, not CPU work)
    pub phases: [[u64; 2]; 6],
}

/// The one clock of the HAL (events, `FrameMeta`, `FrameDone`, ledger, traces): raw monotonic
/// nanoseconds, absolute (macOS CLOCK_UPTIME_RAW, Linux CLOCK_MONOTONIC; elsewhere the
/// process-start-relative monotonic clock). The headless backend's automation clock replaces it.
pub fn clock_ns() -> u64 {
    crate::clock::raw_ns()
}

/// One window's / target's frame. `passes` and `draws` are ELEMENT ranges into the CmdBuf's
/// `[Pass]` / `[Draw]` arrays (typed arrays of their own, not the byte arena: they hold padding
/// and need alignment); `Pass::draws` is an element range into the same draw array.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FramePacket {
    pub frame: u64,
    pub passes: Range,
    pub draws: Range,
    /// Element range into `CmdBuf::layers`. Empty preserves the unsplit rendering path.
    pub layers: Range,
    /// Byte range in the batch holding this packet's uniform stream.
    pub uniforms: Range,
    pub meta: FrameMeta,
}

unsafe impl Plain for FramePacket {}

/// What a pipeline blob (`PipelineCreate::desc`) starts with; the ranges are relative to the
/// start of the blob.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineDesc {
    /// Reflected read-only draw buffers (wire `StorageBinding` records).
    pub storage_buffers: Range,
    /// Reflected Vulkan draw push-constant size (zero on text targets).
    pub storage_push_size: u32,
    /// Empty for draws; otherwise one wire `ComputeDesc`.
    pub compute: Range,
    pub code: Range,
    /// `[u32]` binding table
    pub bindings: Range,
    /// `[u32]` vertex layout
    pub vertex_layout: Range,
    pub color_formats: [u32; 4],
    pub blend: u32,
    /// `pipeline_flags` bits
    pub flags: u32,
    /// Cx draw_shader index (stable per session; names collide), its debug name and its script
    /// source location (file:line:col)
    pub shader: u32,
    pub name: StrId,
    pub source: StrId,
    /// instance stride in floats and the varying count
    pub instance_stride: u32,
    pub varyings: u32,
    /// bit `i` set when the fragment stage writes colour output `i`
    pub outputs: u32,
    /// Optional byte range inside the pipeline blob holding one wire [`RenderStateDesc`]
    /// (active when `flags & pipeline_flags::EXTENDED_STATE != 0`).
    pub render_state: Range,
}

impl PipelineDesc {
    /// Every colour attachment's [`format`]: `color_formats`, then `render_state`'s
    /// `color_formats_extra` (zero without one).
    pub fn all_color_formats(&self, render_state: Option<&RenderStateDesc>) -> [u32; MAX_COLOR_ATTACHMENTS] {
        let extra = render_state.map_or([0; MAX_COLOR_ATTACHMENTS - 4], |rs| rs.color_formats_extra);
        std::array::from_fn(|i| if i < 4 { self.color_formats[i] } else { extra[i - 4] })
    }
}

/// `PipelineDesc::flags` bits.
pub mod pipeline_flags {
    /// precise math (`precise_math: true`): the backend compiles the program without fast
    /// math (no fma contraction or reassociation, IEEE division and sqrt where it can), so a
    /// data pass can match a CPU reference bit for bit
    pub const PRECISE: u32 = 1;
    /// MSL binding table ends with one shape per sampled slot, after the custom uniform
    /// buffers. TEXTURE_SHAPE_3D selects a volume; NONE preserves the ordinary binding.
    pub const METAL_TEXTURE_SHAPES: u32 = 2;
    /// Pipeline blob carries an extended [`RenderStateDesc`] record at `PipelineDesc::render_state`.
    pub const EXTENDED_STATE: u32 = 4;
}

/// `RenderStateDesc::state_flags` bits.
pub mod render_state_flags {
    pub const DEPTH_TEST: u8 = 1 << 0;
    pub const DEPTH_WRITE: u8 = 1 << 1;
    pub const STENCIL_TEST: u8 = 1 << 2;
    pub const UNCLIPPED_DEPTH: u8 = 1 << 3;
    pub const ALPHA_TO_COVERAGE: u8 = 1 << 4;
}

/// Extended per-pipeline 3D fixed-function state (`pipeline_flags::EXTENDED_STATE`, 112-byte `Wire`).
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RenderStateDesc {
    /// 0=PointList, 1=LineList, 2=LineStrip, 3=TriangleList, 4=TriangleStrip
    pub topology: u8,
    /// 0=CCW, 1=CW
    pub front_face: u8,
    /// 0=None, 1=Front, 2=Back
    pub cull: u8,
    /// [`render_state_flags`] bitmask
    pub state_flags: u8,
    /// 0=Never, 1=Less, 2=Equal, 3=LessEqual, 4=Greater, 5=NotEqual, 6=GreaterEqual, 7=Always
    pub depth_compare: u8,
    pub stencil_read_mask: u8,
    pub stencil_write_mask: u8,
    pub _pad0: u8,
    /// `[compare, fail_op, depth_fail_op, pass_op]`
    /// Stencil ops: 0=Keep, 1=Zero, 2=Replace, 3=Invert, 4=IncClamp, 5=DecClamp, 6=IncWrap, 7=DecWrap
    pub stencil_front: [u8; 4],
    pub stencil_back: [u8; 4],
    pub depth_bias: i32,
    pub depth_bias_slope_bits: u32,
    pub depth_bias_clamp_bits: u32,
    /// Per-attachment RGBA write mask (bits 0..3 = R, G, B, A).
    pub color_write_mask: [u8; MAX_COLOR_ATTACHMENTS],
    /// Per-attachment blend enable (0 = off, non-zero = on).
    pub blend_enable: [u8; MAX_COLOR_ATTACHMENTS],
    /// Per-attachment `[src_color, dst_color, op_color, src_alpha, dst_alpha, op_alpha]`.
    /// Factors 0..12: Zero, One, Src, OneMinusSrc, SrcAlpha, OneMinusSrcAlpha, Dst, OneMinusDst,
    ///   DstAlpha, OneMinusDstAlpha, SrcAlphaSaturated, Constant, OneMinusConstant.
    /// Ops 0..4: Add, Subtract, ReverseSubtract, Min, Max.
    pub blend_params: [[u8; 6]; MAX_COLOR_ATTACHMENTS],
    /// The samples a draw may write (bit i: sample i). Metal has no such pipeline state: there the
    /// fragment stage writes the mask itself.
    pub sample_mask: u32,
    /// The [`format`]s of colour attachments 4.., past `PipelineDesc::color_formats`.
    pub color_formats_extra: [u32; MAX_COLOR_ATTACHMENTS - 4],
}

impl Default for RenderStateDesc {
    fn default() -> Self {
        Self {
            topology: 3, // TriangleList
            front_face: 0, // CCW
            cull: 0, // None
            state_flags: 0,
            depth_compare: 7, // Always
            stencil_read_mask: 0xFF,
            stencil_write_mask: 0xFF,
            _pad0: 0,
            stencil_front: [7, 0, 0, 0],
            stencil_back: [7, 0, 0, 0],
            depth_bias: 0,
            depth_bias_slope_bits: 0,
            depth_bias_clamp_bits: 0,
            color_write_mask: [0x0F; MAX_COLOR_ATTACHMENTS],
            blend_enable: [0; MAX_COLOR_ATTACHMENTS],
            blend_params: [[1, 0, 0, 1, 0, 0]; MAX_COLOR_ATTACHMENTS],
            sample_mask: u32::MAX,
            color_formats_extra: [0; MAX_COLOR_ATTACHMENTS - 4],
        }
    }
}

/// Dynamic per-draw sampler descriptor (8-byte `Wire`).
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HalSamplerDesc {
    /// 0=ClampToEdge, 1=Repeat, 2=MirrorRepeat
    pub address_u: u8,
    pub address_v: u8,
    pub address_w: u8,
    /// bit 0: mag_linear, bit 1: min_linear, bit 2: mip_linear, bit 3: has_compare
    pub filter_flags: u8,
    /// Compare op 0..7 (same as `RenderStateDesc::depth_compare`)
    pub compare: u8,
    pub max_anisotropy: u8,
    /// `lod_min` quantized in 1/16ths (0..255 -> 0.0..15.9375)
    pub lod_min_q4: u8,
    /// `lod_max` quantized in 1/4ths (0..254 -> 0.0..63.5; 255 -> unbounded)
    pub lod_max_q2: u8,
}

impl Default for HalSamplerDesc {
    fn default() -> Self {
        Self {
            address_u: 0,
            address_v: 0,
            address_w: 0,
            filter_flags: 0,
            compare: 7,
            max_anisotropy: 1,
            lod_min_q4: 0,
            lod_max_q2: 255,
        }
    }
}

/// `DrawExt::flags` bits.
pub mod draw_ext_flags {
    pub const HAS_BLEND_COLOR: u32 = 1 << 0;
    pub const HAS_STENCIL_REF: u32 = 1 << 1;
    pub const HAS_VIEWPORT: u32 = 1 << 2;
    pub const HAS_DEPTH_RANGE: u32 = 1 << 3;
    pub const HAS_BASE_VERTEX: u32 = 1 << 4;
    /// The draw's passing samples count into `DrawExt::occlusion_query` of `occlusion_set`.
    pub const HAS_OCCLUSION_QUERY: u32 = 1 << 5;
}

/// Extended per-draw 3D state stored in the command arena via `Pass::draw_exts` (84-byte `Wire`).
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DrawExt {
    /// 0-based index of the draw inside its pass's `draws` slice.
    pub draw_index: u32,
    /// [`draw_ext_flags`] bits.
    pub flags: u32,
    /// Extra uniform buffer ids for custom slots 4.. (`CmdWriter::put_ids` element range).
    pub ubufs_extra: Range,
    /// Dynamic [`HalSamplerDesc`] records in binding order (byte range in arena).
    pub samplers: Range,
    pub blend_color: [f32; 4],
    pub stencil_ref: u32,
    pub viewport_override: [f32; 4],
    pub depth_range: [f32; 2],
    pub base_vertex: i32,
    /// With `HAS_OCCLUSION_QUERY`: the buffer of the pass's occlusion queries (a u64 each; every
    /// such draw of a pass names the same one) and the query this draw counts into. The draws of
    /// one query follow one another. A backend without occlusion queries, or a multiview pass,
    /// leaves the buffer as it is.
    pub occlusion_set: Id,
    pub occlusion_query: u32,
}

impl Default for DrawExt {
    fn default() -> Self {
        Self {
            draw_index: 0,
            flags: 0,
            ubufs_extra: Range::default(),
            samplers: Range::default(),
            blend_color: [0.0; 4],
            stencil_ref: 0,
            viewport_override: [0.0; 4],
            depth_range: [0.0, 1.0],
            base_vertex: 0,
            occlusion_set: Id::NONE,
            occlusion_query: 0,
        }
    }
}

/// Parameters for `HalCmd::TextureCopy` (52-byte `Wire` record).
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextureCopyParams {
    pub src_mip: u32,
    pub src_layer: u32,
    pub src_origin: [u32; 3],
    pub dst_mip: u32,
    pub dst_layer: u32,
    pub dst_origin: [u32; 3],
    pub extent: [u32; 3],
}

/// `PipelineDesc::blend` bits.
pub mod pipeline_blend {
    /// per-channel max instead of the premultiplied-over blend
    pub const MAX: u32 = 1;
    /// a raw-write data pass: never blends, alpha is payload
    pub const RAW: u32 = 2;
    /// per-channel src + dst, alpha included (ONE/ONE/ADD), on any blendable
    /// target, including floats; still requires Draw::BLEND and no RAW bit.
    /// An unsupported target fails the pipeline instead of drawing raw.
    pub const ADD: u32 = 4;
}

/// Texture and buffer indices from here up are the HAL's: the render target of an embedded window
/// (in the child's table) and the alias a parent samples it by (in the parent's table). Cx's pool
/// ids stay below.
pub const LENT_BASE: u32 = 0x8000_0000;

/// `DomainState::state`.
pub mod domain_state {
    /// the host is compiling / loading the app (`phase`, `pct` say how far)
    pub const COMPILING: u32 = 0;
    pub const RUNNING: u32 = 1;
    pub const CRASHED: u32 = 2;
    pub const EXITED: u32 = 3;
}

/// `DomainStop::mode`.
pub mod domain_stop {
    /// ask the app to quit (a `Lifecycle` quit request), the session closes when it does
    pub const QUIT: u32 = 0;
    /// free the session now
    pub const KILL: u32 = 1;
}

/// Pass kind: one ordered stream of drawing and compute work.
pub mod pass_kind {
    pub const DRAW: u32 = 0;
    pub const COMPUTE: u32 = 1;
}

/// Native binding of one storage buffer, in reflection order.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageBinding {
    pub index: u32,
    pub offset: u32,
    /// Zero: read-only (HLSL t register); one: writable (HLSL u register).
    pub writable: u32,
}

#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageImageBinding {
    pub index: u32,
    pub format: u32,
}

/// Native binding of one sampled 2D texture a kernel reads, in reflection order: a Metal
/// texture index, an HLSL t register or a Vulkan binding.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SampledImageBinding {
    pub index: u32,
}

/// One sampler a kernel's samples use, i its place: HLSL register s<i>, Vulkan binding
/// (storage images + sampled textures + i); Metal declares its own in the kernel, so the
/// backend ignores these.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ComputeSamplerDesc {
    /// 0 nearest, 1 linear
    pub filter: u32,
    /// 0 repeat, 1 clamp to edge, 2 clamp to zero, 3 mirrored repeat
    pub address: u32,
}

/// Kernel ABI; ranges point into the pipeline blob, never into host pointers.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ComputeDesc {
    pub buffers: Range,
    pub textures: Range,
    pub push_size: u32,
    /// The parameter block's Metal buffer index, HLSL b register or Vulkan storage-buffer
    /// binding (params up to 4096 bytes); `u32::MAX`: Vulkan push constants (up to 128).
    pub param_binding: u32,
    pub param_binding_size: u32,
    /// `u32::MAX` when absent.
    pub group_count_offset: u32,
    pub workgroup: [u32; 3],
    pub precise_math: u32,
    /// `[SampledImageBinding]` and `[ComputeSamplerDesc]` records (empty when the kernel
    /// samples nothing).
    pub sampled: Range,
    pub samplers: Range,
}

/// One dispatch. All ranges are byte ranges in the command arena; buffer and
/// texture ids inside those ranges are wire Id records, in reflection order.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dispatch {
    pub pipeline: Id,
    /// Optional timestamp label (zero disables the per-dispatch sample).
    pub timer: StrId,
    pub groups: [u32; 3],
    pub indirect_buffer: Id,
    pub indirect_offset: u64,
    pub params: Range,
    pub buffers: Range,
    pub textures: Range,
    /// the sampled textures (any 2D texture, never one of `textures`), in reflection order
    pub sampled: Range,
}
