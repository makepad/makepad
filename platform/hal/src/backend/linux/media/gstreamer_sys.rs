//! GStreamer FFI bindings loaded dynamically via dlopen.
//!
//! If GStreamer is not installed, `LibGStreamer::try_load()` returns `None`
//! and video playback is gracefully unavailable.

use super::module_loader::ModuleLoader;
use std::ffi::{c_void, CString};
use std::os::raw::{c_char, c_int, c_uint, c_ulong};
use std::sync::{Arc, OnceLock};

// Opaque GStreamer types
pub type GstElement = c_void;
pub type GstBus = c_void;
pub type GstSample = c_void;
pub type GstBuffer = c_void;
pub type GstCaps = c_void;
pub type GstStructure = c_void;
pub type GstMessage = c_void;
pub type GObject = c_void;
pub type GstMiniObject = c_void;
pub type GstMemory = c_void;
pub type GstEvent = c_void;
pub type GstStreamCollection = c_void;
pub type GstStream = c_void;
pub type GstTagList = c_void;
pub type GstRegistry = c_void;
pub type GstPluginFeature = c_void;
pub type GList = c_void;
pub type GstPad = c_void;
pub type GType = c_ulong;

// Public GStreamer 1.x ABI prefix. GST_MESSAGE_TYPE is a C macro, not a symbol.
// Its offset is sizeof(GstMiniObject); repr(C) supplies the pointer alignment.
#[repr(C)]
struct MiniObjectHeader {
    type_: GType,
    refcount: c_int,
    lockstate: c_int,
    flags: c_uint,
    copy: *const c_void,
    dispose: *const c_void,
    free: *const c_void,
    priv_uint: c_uint,
    priv_pointer: *mut c_void,
}
#[repr(C)]
struct MessageHeader {
    mini_object: MiniObjectHeader,
    kind: c_uint,
}
pub unsafe fn message_type(message: *mut GstMessage) -> c_uint {
    (*(message as *const MessageHeader)).kind
}

// GLib GError — domain (GQuark/u32) + code (gint/i32) + message (*gchar)
#[repr(C)]
pub struct GError {
    pub domain: u32,
    pub code: c_int,
    pub message: *const c_char,
}

// GStreamer state enum values
pub const GST_STATE_NULL: c_uint = 1;
pub const GST_STATE_PAUSED: c_uint = 3;
pub const GST_STATE_PLAYING: c_uint = 4;

pub const GST_STATE_CHANGE_FAILURE: c_int = 0;
pub const GST_STATE_CHANGE_ASYNC: c_int = 2;
pub const GST_STATE_CHANGE_NO_PREROLL: c_int = 3;

pub const GST_FLOW_OK: c_int = 0;

// GstFormat
pub const GST_FORMAT_TIME: c_int = 3;

// GstSeekFlags
pub const GST_SEEK_FLAG_FLUSH: c_uint = 1 << 0;
pub const GST_SEEK_FLAG_ACCURATE: c_uint = 1 << 1;
pub const GST_SEEK_FLAG_KEY_UNIT: c_uint = 1 << 2;
pub const GST_SEEK_FLAG_SEGMENT: c_uint = 1 << 3;

// GstSeekType
pub const GST_SEEK_TYPE_NONE: c_int = 0;
pub const GST_SEEK_TYPE_SET: c_int = 1;

// GstMessageType (bitmask)
pub const GST_MESSAGE_EOS: c_uint = 1 << 0;
pub const GST_MESSAGE_ERROR: c_uint = 1 << 1;
pub const GST_MESSAGE_WARNING: c_uint = 1 << 2;
pub const GST_MESSAGE_BUFFERING: c_uint = 1 << 5;
pub const GST_MESSAGE_SEGMENT_DONE: c_uint = 1 << 17;
/// GST_MESSAGE_EXTENDED | 4
pub const GST_MESSAGE_STREAM_COLLECTION: c_uint = 0x8000_0004;

// GstStreamType
pub const GST_STREAM_TYPE_AUDIO: c_uint = 1 << 1;
pub const GST_STREAM_TYPE_VIDEO: c_uint = 1 << 2;

// GstMapFlags
pub const GST_MAP_READ: c_uint = 1 << 0;
// GstMapInfo — sized struct we need to pass by pointer
#[repr(C)]
pub struct GstMapInfo {
    pub memory: *mut c_void,
    pub flags: c_uint,
    pub data: *mut u8,
    pub size: usize,
    pub maxsize: usize,
    // user_data[4] + _gst_reserved[4] from the real GstMapInfo
    _padding: [*mut c_void; 8],
}

impl Default for GstMapInfo {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

// GstClockTime
pub type GstClockTime = u64;

pub struct LibGStreamer {
    // Keep module loaders alive so the .so files stay loaded
    _gst: ModuleLoader,
    _gstapp: ModuleLoader,
    _gobject: ModuleLoader,
    _glib: ModuleLoader,
    _gstallocators: Option<ModuleLoader>,
    _gstvideo: Option<ModuleLoader>,

    // libgstreamer-1.0.so.0
    pub gst_init: unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char),
    pub gst_element_factory_make:
        unsafe extern "C" fn(*const c_char, *const c_char) -> *mut GstElement,
    pub gst_element_set_state: unsafe extern "C" fn(*mut GstElement, c_uint) -> c_int,
    pub gst_element_get_state:
        unsafe extern "C" fn(*mut GstElement, *mut c_uint, *mut c_uint, GstClockTime) -> c_int,
    pub gst_element_query_position: unsafe extern "C" fn(*mut GstElement, c_int, *mut i64) -> c_int,
    pub gst_element_query_duration: unsafe extern "C" fn(*mut GstElement, c_int, *mut i64) -> c_int,
    pub gst_element_seek_simple: unsafe extern "C" fn(*mut GstElement, c_int, c_uint, i64) -> c_int,
    pub gst_element_seek:
        unsafe extern "C" fn(*mut GstElement, f64, c_int, c_uint, c_int, i64, c_int, i64) -> c_int,
    pub gst_element_query: unsafe extern "C" fn(*mut GstElement, *mut c_void) -> c_int,
    pub gst_element_send_event: unsafe extern "C" fn(*mut GstElement, *mut GstEvent) -> c_int,
    pub gst_pipeline_use_clock: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    pub gst_system_clock_obtain: Option<unsafe extern "C" fn() -> *mut c_void>,
    // Building a custom audio-sink bin (`volume ! pulsesink`).
    pub gst_bin_new: Option<unsafe extern "C" fn(*const c_char) -> *mut GstElement>,
    pub gst_bin_add: Option<unsafe extern "C" fn(*mut GstElement, *mut GstElement) -> c_int>,
    pub gst_element_link: Option<unsafe extern "C" fn(*mut GstElement, *mut GstElement) -> c_int>,
    pub gst_element_get_static_pad:
        Option<unsafe extern "C" fn(*mut GstElement, *const c_char) -> *mut GstPad>,
    pub gst_ghost_pad_new: Option<unsafe extern "C" fn(*const c_char, *mut GstPad) -> *mut GstPad>,
    pub gst_element_add_pad: Option<unsafe extern "C" fn(*mut GstElement, *mut GstPad) -> c_int>,
    pub gst_query_new_seeking: unsafe extern "C" fn(c_int) -> *mut c_void,
    pub gst_query_parse_seeking:
        unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int, *mut i64, *mut i64),
    pub gst_query_new_buffering: unsafe extern "C" fn(c_int) -> *mut c_void,
    pub gst_query_get_n_buffering_ranges: unsafe extern "C" fn(*mut c_void) -> c_uint,
    pub gst_query_parse_nth_buffering_range:
        unsafe extern "C" fn(*mut c_void, c_uint, *mut i64, *mut i64) -> c_int,
    pub gst_element_get_bus: unsafe extern "C" fn(*mut GstElement) -> *mut GstBus,
    pub gst_bus_pop_filtered: unsafe extern "C" fn(*mut GstBus, c_uint) -> *mut GstMessage,
    pub gst_message_parse_error:
        unsafe extern "C" fn(*mut GstMessage, *mut *mut GError, *mut *mut c_char),
    pub gst_message_parse_warning:
        unsafe extern "C" fn(*mut GstMessage, *mut *mut GError, *mut *mut c_char),
    pub gst_message_parse_buffering: Option<unsafe extern "C" fn(*mut GstMessage, *mut c_int)>,
    pub gst_message_parse_stream_collection:
        Option<unsafe extern "C" fn(*mut GstMessage, *mut *mut GstStreamCollection)>,
    pub gst_object_unref: unsafe extern "C" fn(*mut c_void),
    pub gst_object_ref: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    pub gst_sample_get_buffer: unsafe extern "C" fn(*mut GstSample) -> *mut GstBuffer,
    pub gst_sample_get_caps: unsafe extern "C" fn(*mut GstSample) -> *mut GstCaps,
    pub gst_memory_get_sizes: unsafe extern "C" fn(*mut GstMemory, *mut usize, *mut usize) -> usize,
    pub gst_buffer_peek_memory: unsafe extern "C" fn(*mut GstBuffer, c_uint) -> *mut GstMemory,
    pub gst_buffer_n_memory: Option<unsafe extern "C" fn(*mut GstBuffer) -> c_uint>,
    pub gst_buffer_map: unsafe extern "C" fn(*mut GstBuffer, *mut GstMapInfo, c_uint) -> c_int,
    pub gst_buffer_unmap: unsafe extern "C" fn(*mut GstBuffer, *mut GstMapInfo),
    pub gst_caps_from_string: unsafe extern "C" fn(*const c_char) -> *mut GstCaps,
    pub gst_caps_unref: unsafe extern "C" fn(*mut GstCaps),
    pub gst_caps_get_structure: unsafe extern "C" fn(*mut GstCaps, c_uint) -> *mut GstStructure,
    pub gst_structure_get_int:
        unsafe extern "C" fn(*mut GstStructure, *const c_char, *mut c_int) -> c_int,
    pub gst_structure_get_fraction:
        Option<unsafe extern "C" fn(*const GstStructure, *const c_char, *mut c_int, *mut c_int) -> c_int>,
    pub gst_structure_get_string:
        unsafe extern "C" fn(*mut GstStructure, *const c_char) -> *const c_char,
    pub gst_mini_object_unref: unsafe extern "C" fn(*mut GstMiniObject),
    pub gst_event_new_select_streams: Option<unsafe extern "C" fn(*mut GList) -> *mut GstEvent>,
    pub gst_stream_collection_get_size:
        Option<unsafe extern "C" fn(*mut GstStreamCollection) -> c_uint>,
    pub gst_stream_collection_get_stream:
        Option<unsafe extern "C" fn(*mut GstStreamCollection, c_uint) -> *mut GstStream>,
    pub gst_stream_get_stream_type: Option<unsafe extern "C" fn(*mut GstStream) -> c_uint>,
    pub gst_stream_get_stream_id: Option<unsafe extern "C" fn(*mut GstStream) -> *const c_char>,
    pub gst_stream_get_tags: Option<unsafe extern "C" fn(*mut GstStream) -> *mut GstTagList>,
    pub gst_tag_list_get_string:
        Option<unsafe extern "C" fn(*const GstTagList, *const c_char, *mut *mut c_char) -> c_int>,
    pub gst_registry_get: Option<unsafe extern "C" fn() -> *mut GstRegistry>,
    pub gst_registry_lookup_feature:
        Option<unsafe extern "C" fn(*mut GstRegistry, *const c_char) -> *mut GstPluginFeature>,
    pub gst_element_factory_can_src_any_caps:
        Option<unsafe extern "C" fn(*mut GstPluginFeature, *const GstCaps) -> c_int>,
    pub gst_plugin_feature_set_rank: Option<unsafe extern "C" fn(*mut GstPluginFeature, c_uint)>,

    // libgstapp-1.0.so.0
    pub gst_app_sink_try_pull_preroll:
        unsafe extern "C" fn(*mut GstElement, GstClockTime) -> *mut GstSample,
    pub gst_app_sink_try_pull_sample:
        unsafe extern "C" fn(*mut GstElement, GstClockTime) -> *mut GstSample,
    pub gst_app_sink_set_caps: unsafe extern "C" fn(*mut GstElement, *const GstCaps),

    // libgstallocators-1.0.so.0 (optional, DMA-Buf)
    pub gst_is_dmabuf_memory: Option<unsafe extern "C" fn(*mut GstMemory) -> c_int>,
    pub gst_dmabuf_memory_get_fd: Option<unsafe extern "C" fn(*mut GstMemory) -> c_int>,

    // libgstvideo-1.0.so.0 (optional, DMA-DRM fourcc helpers)
    pub gst_video_dma_drm_fourcc_from_string:
        Option<unsafe extern "C" fn(*const c_char, *mut u64) -> u32>,
    pub gst_buffer_get_video_meta: Option<unsafe extern "C" fn(*mut GstBuffer) -> *mut c_void>,
    /// Fills `plane_height[GST_VIDEO_MAX_PLANES]` (4). GStreamer 1.18+ ABI —
    /// not `(meta, plane_index, &height)`.
    pub gst_video_meta_get_plane_height:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int>,

    // libgobject-2.0.so.0  — variadic, we load it once and cast to different signatures
    pub g_object_set_string:
        unsafe extern "C" fn(*mut GObject, *const c_char, *const c_char, *const c_void),
    pub g_object_set_int: unsafe extern "C" fn(*mut GObject, *const c_char, c_int, *const c_void),
    pub g_object_set_ptr:
        unsafe extern "C" fn(*mut GObject, *const c_char, *mut c_void, *const c_void),
    pub g_object_set_double: unsafe extern "C" fn(*mut GObject, *const c_char, f64, *const c_void),
    pub g_object_set_int64: unsafe extern "C" fn(*mut GObject, *const c_char, i64, *const c_void),
    pub g_object_get_int:
        unsafe extern "C" fn(*mut GObject, *const c_char, *mut c_int, *const c_void),
    // The appsink's new-preroll and new-sample signals have the same callback signature.
    pub g_signal_connect_data: unsafe extern "C" fn(
        *mut GObject,
        *const c_char,
        unsafe extern "C" fn(*mut GstElement, *mut c_void) -> c_int,
        *mut c_void,
        unsafe extern "C" fn(*mut c_void, *mut c_void),
        c_uint,
    ) -> c_ulong,
    // libglib-2.0.so.0
    pub g_free: unsafe extern "C" fn(*mut c_void),
    pub g_error_free: unsafe extern "C" fn(*mut GError),
    pub g_list_append: Option<unsafe extern "C" fn(*mut GList, *mut c_void) -> *mut GList>,
    pub g_list_free: Option<unsafe extern "C" fn(*mut GList)>,
    pub g_main_context_default: Option<unsafe extern "C" fn() -> *mut c_void>,
    pub g_main_context_iteration: Option<unsafe extern "C" fn(*mut c_void, c_int) -> c_int>,
}

impl LibGStreamer {
    pub fn load() -> Option<Arc<Self>> {
        static LIBRARY: OnceLock<Option<Arc<LibGStreamer>>> = OnceLock::new();
        LIBRARY
            .get_or_init(|| {
                let library = Self::try_load()?;
                library.init();
                Some(Arc::new(library))
            })
            .clone()
    }

    fn try_load() -> Option<Self> {
        let gst = ModuleLoader::load("libgstreamer-1.0.so.0").ok()?;
        let gstapp = ModuleLoader::load("libgstapp-1.0.so.0").ok()?;
        let gobject = ModuleLoader::load("libgobject-2.0.so.0").ok()?;
        let glib = ModuleLoader::load("libglib-2.0.so.0").ok()?;
        let gstallocators = ModuleLoader::load("libgstallocators-1.0.so.0").ok();
        let gstvideo = ModuleLoader::load("libgstvideo-1.0.so.0").ok();

        Some(LibGStreamer {
            gst_init: gst.get_symbol("gst_init").ok()?,
            gst_element_factory_make: gst.get_symbol("gst_element_factory_make").ok()?,
            gst_element_set_state: gst.get_symbol("gst_element_set_state").ok()?,
            gst_element_get_state: gst.get_symbol("gst_element_get_state").ok()?,
            gst_element_query_position: gst.get_symbol("gst_element_query_position").ok()?,
            gst_element_query_duration: gst.get_symbol("gst_element_query_duration").ok()?,
            gst_element_seek_simple: gst.get_symbol("gst_element_seek_simple").ok()?,
            gst_element_seek: gst.get_symbol("gst_element_seek").ok()?,
            gst_element_query: gst.get_symbol("gst_element_query").ok()?,
            gst_element_send_event: gst.get_symbol("gst_element_send_event").ok()?,
            gst_pipeline_use_clock: gst.get_symbol("gst_pipeline_use_clock").ok(),
            gst_system_clock_obtain: gst.get_symbol("gst_system_clock_obtain").ok(),
            gst_bin_new: gst.get_symbol("gst_bin_new").ok(),
            gst_bin_add: gst.get_symbol("gst_bin_add").ok(),
            gst_element_link: gst.get_symbol("gst_element_link").ok(),
            gst_element_get_static_pad: gst.get_symbol("gst_element_get_static_pad").ok(),
            gst_ghost_pad_new: gst.get_symbol("gst_ghost_pad_new").ok(),
            gst_element_add_pad: gst.get_symbol("gst_element_add_pad").ok(),
            gst_query_new_seeking: gst.get_symbol("gst_query_new_seeking").ok()?,
            gst_query_parse_seeking: gst.get_symbol("gst_query_parse_seeking").ok()?,
            gst_query_new_buffering: gst.get_symbol("gst_query_new_buffering").ok()?,
            gst_query_get_n_buffering_ranges: gst
                .get_symbol("gst_query_get_n_buffering_ranges")
                .ok()?,
            gst_query_parse_nth_buffering_range: gst
                .get_symbol("gst_query_parse_nth_buffering_range")
                .ok()?,
            gst_element_get_bus: gst.get_symbol("gst_element_get_bus").ok()?,
            gst_bus_pop_filtered: gst.get_symbol("gst_bus_pop_filtered").ok()?,
            gst_message_parse_error: gst.get_symbol("gst_message_parse_error").ok()?,
            gst_message_parse_warning: gst.get_symbol("gst_message_parse_warning").ok()?,
            gst_message_parse_buffering: gst.get_symbol("gst_message_parse_buffering").ok(),
            gst_message_parse_stream_collection: gst
                .get_symbol("gst_message_parse_stream_collection")
                .ok(),
            gst_object_unref: gst.get_symbol("gst_object_unref").ok()?,
            gst_object_ref: gst.get_symbol("gst_object_ref").ok()?,
            gst_sample_get_buffer: gst.get_symbol("gst_sample_get_buffer").ok()?,
            gst_sample_get_caps: gst.get_symbol("gst_sample_get_caps").ok()?,
            gst_memory_get_sizes: gst.get_symbol("gst_memory_get_sizes").ok()?,
            gst_buffer_peek_memory: gst.get_symbol("gst_buffer_peek_memory").ok()?,
            gst_buffer_n_memory: gst.get_symbol("gst_buffer_n_memory").ok(),
            gst_buffer_map: gst.get_symbol("gst_buffer_map").ok()?,
            gst_buffer_unmap: gst.get_symbol("gst_buffer_unmap").ok()?,
            gst_caps_from_string: gst.get_symbol("gst_caps_from_string").ok()?,
            gst_caps_unref: gst.get_symbol("gst_caps_unref").ok()?,
            gst_caps_get_structure: gst.get_symbol("gst_caps_get_structure").ok()?,
            gst_structure_get_int: gst.get_symbol("gst_structure_get_int").ok()?,
            gst_structure_get_fraction: gst.get_symbol("gst_structure_get_fraction").ok(),
            gst_structure_get_string: gst.get_symbol("gst_structure_get_string").ok()?,
            gst_mini_object_unref: gst.get_symbol("gst_mini_object_unref").ok()?,
            gst_event_new_select_streams: gst.get_symbol("gst_event_new_select_streams").ok(),
            gst_stream_collection_get_size: gst.get_symbol("gst_stream_collection_get_size").ok(),
            gst_stream_collection_get_stream: gst
                .get_symbol("gst_stream_collection_get_stream")
                .ok(),
            gst_stream_get_stream_type: gst.get_symbol("gst_stream_get_stream_type").ok(),
            gst_stream_get_stream_id: gst.get_symbol("gst_stream_get_stream_id").ok(),
            gst_stream_get_tags: gst.get_symbol("gst_stream_get_tags").ok(),
            gst_tag_list_get_string: gst.get_symbol("gst_tag_list_get_string").ok(),
            gst_registry_get: gst.get_symbol("gst_registry_get").ok(),
            gst_registry_lookup_feature: gst.get_symbol("gst_registry_lookup_feature").ok(),
            gst_element_factory_can_src_any_caps: gst
                .get_symbol("gst_element_factory_can_src_any_caps")
                .ok(),
            gst_plugin_feature_set_rank: gst.get_symbol("gst_plugin_feature_set_rank").ok(),

            gst_app_sink_try_pull_preroll: gstapp
                .get_symbol("gst_app_sink_try_pull_preroll")
                .ok()?,
            gst_app_sink_try_pull_sample: gstapp.get_symbol("gst_app_sink_try_pull_sample").ok()?,
            gst_app_sink_set_caps: gstapp.get_symbol("gst_app_sink_set_caps").ok()?,

            gst_is_dmabuf_memory: gstallocators
                .as_ref()
                .and_then(|m| m.get_symbol("gst_is_dmabuf_memory").ok()),
            gst_dmabuf_memory_get_fd: gstallocators
                .as_ref()
                .and_then(|m| m.get_symbol("gst_dmabuf_memory_get_fd").ok()),

            gst_video_dma_drm_fourcc_from_string: gstvideo
                .as_ref()
                .and_then(|m| m.get_symbol("gst_video_dma_drm_fourcc_from_string").ok()),
            gst_buffer_get_video_meta: gstvideo
                .as_ref()
                .and_then(|m| m.get_symbol("gst_buffer_get_video_meta").ok()),
            gst_video_meta_get_plane_height: gstvideo
                .as_ref()
                .and_then(|m| m.get_symbol("gst_video_meta_get_plane_height").ok()),

            g_object_set_string: gobject.get_symbol("g_object_set").ok()?,
            g_object_set_int: gobject.get_symbol("g_object_set").ok()?,
            g_object_set_ptr: gobject.get_symbol("g_object_set").ok()?,
            g_object_set_double: gobject.get_symbol("g_object_set").ok()?,
            g_object_set_int64: gobject.get_symbol("g_object_set").ok()?,
            g_object_get_int: gobject.get_symbol("g_object_get").ok()?,
            g_signal_connect_data: gobject.get_symbol("g_signal_connect_data").ok()?,
            g_free: glib.get_symbol("g_free").ok()?,
            g_error_free: glib.get_symbol("g_error_free").ok()?,
            g_list_append: glib.get_symbol("g_list_append").ok(),
            g_list_free: glib.get_symbol("g_list_free").ok(),
            g_main_context_default: glib.get_symbol("g_main_context_default").ok(),
            g_main_context_iteration: glib.get_symbol("g_main_context_iteration").ok(),

            _gst: gst,
            _gstapp: gstapp,
            _gobject: gobject,
            _glib: glib,
            _gstallocators: gstallocators,
            _gstvideo: gstvideo,
        })
    }

    fn init(&self) {
        // nvidia-vaapi-driver is not in gstreamer-vaapi's default allow-list; without
        // this the `vaapi` plugin loads with 0 features (no vaapih264dec / vaapipostproc).
        // Users can still override by exporting GST_VAAPI_ALL_DRIVERS=0 before launch.
        if std::env::var_os("GST_VAAPI_ALL_DRIVERS").is_none() {
            std::env::set_var("GST_VAAPI_ALL_DRIVERS", "1");
        }
        if std::env::var_os("LIBVA_DRIVER_NAME").is_none() {
            // Prefer NVIDIA VA when the proprietary driver + nvidia-vaapi are installed.
            // Harmless on Intel-only machines if nvidia_drv_video.so is absent (libva falls back).
            if std::path::Path::new("/usr/lib/x86_64-linux-gnu/dri/nvidia_drv_video.so").exists()
                || std::path::Path::new("/usr/local/lib/dri/nvidia_drv_video.so").exists()
            {
                std::env::set_var("LIBVA_DRIVER_NAME", "nvidia");
                if std::env::var_os("NVD_BACKEND").is_none() {
                    std::env::set_var("NVD_BACKEND", "direct");
                }
            }
        }
        // Prefer modern `va` decoders over software/legacy (see bump_va_decoder_ranks).
        // Numeric ranks beat `avdec_*` PRIMARY so decodebin actually picks NVDEC/VA.
        std::env::set_var(
            "GST_PLUGIN_FEATURE_RANK",
            "vah264dec:320,vah265dec:320,vavp9dec:320,vavp8dec:320,vaav1dec:320,\
             vapostproc:320,vaapipostproc:256,\
             vaapih264dec:0,vaapih265dec:0,vaapidecodebin:0,\
             avdec_h264:0,avdec_h265:0,avdec_hev1:0",
        );
        unsafe {
            (self.gst_init)(std::ptr::null_mut(), std::ptr::null_mut());
        }
        super::gst::bump_va_decoder_ranks(self);
    }

    /// Drive the default GLib main context so GStreamer can finish async work
    /// when the app does not run a global `g_main_loop`.
    pub fn pump_default_main_context(&self) {
        let (Some(default_ctx), Some(iterate)) =
            (self.g_main_context_default, self.g_main_context_iteration)
        else {
            return;
        };
        unsafe {
            let ctx = default_ctx();
            if ctx.is_null() {
                return;
            }
            while iterate(ctx, 0) != 0 {}
        }
    }

    pub fn has_dmabuf_support(&self) -> bool {
        // DMA-Buf can come from `vapostproc` (Intel) *or* directly from modern
        // `vah*dec` (NVIDIA nvidia-vaapi). Do not require `vaapipostproc` — on
        // NVIDIA it cannot export `memory:DMABuf`.
        self.gst_is_dmabuf_memory.is_some()
            && self.gst_dmabuf_memory_get_fd.is_some()
            && self.has_hardware_dmabuf_decoder()
    }

    /// `vapostproc` (gst `va` plugin) can usually export DMA-Buf RGBA on Intel/AMD.
    /// Legacy `vaapipostproc` on nvidia-vaapi typically cannot — do not treat it as enough.
    pub fn has_modern_va_postproc(&self) -> bool {
        self.has_element("vapostproc")
    }

    pub fn has_element(&self, name: &str) -> bool {
        let Ok(cname) = CString::new(name) else {
            return false;
        };
        unsafe {
            let el = (self.gst_element_factory_make)(cname.as_ptr(), std::ptr::null());
            if el.is_null() {
                false
            } else {
                (self.gst_object_unref)(el as *mut c_void);
                true
            }
        }
    }

    /// A decoder counts only when its source pad template offers `memory:DMABuf`.
    /// Otherwise caps negotiation would fail and force a pipeline rebuild on every open.
    pub fn has_hardware_dmabuf_decoder(&self) -> bool {
        let (Some(get_registry), Some(lookup), Some(can_src_any_caps)) = (
            self.gst_registry_get,
            self.gst_registry_lookup_feature,
            self.gst_element_factory_can_src_any_caps,
        ) else {
            return false;
        };
        unsafe {
            let registry = get_registry();
            if registry.is_null() {
                return false;
            }
            let caps = (self.gst_caps_from_string)(c"video/x-raw(memory:DMABuf)".as_ptr());
            if caps.is_null() {
                return false;
            }
            let has_decoder = [
                "vah264dec",
                "vah265dec",
                "vavp9dec",
                "vavp8dec",
                "vaav1dec",
                "vaapih264dec",
                "vaapih265dec",
                "vaapivp8dec",
                "vaapivp9dec",
                "nvh264dec",
                "nvh265dec",
                "nvdec",
                "nvv4l2decoder",
            ]
            .into_iter()
            .any(|name| {
                let cname = CString::new(name).unwrap();
                let feature = lookup(registry, cname.as_ptr());
                if feature.is_null() {
                    return false;
                }
                let supports_dmabuf = can_src_any_caps(feature, caps) != 0;
                (self.gst_object_unref)(feature as *mut c_void);
                supports_dmabuf
            });
            (self.gst_caps_unref)(caps);
            has_decoder
        }
    }
}

// Immutable function table and process-wide GStreamer registration. Pipelines and sample
// references are session-owned; the libraries must outlive GStreamer's background pools.
unsafe impl Send for LibGStreamer {}
unsafe impl Sync for LibGStreamer {}
