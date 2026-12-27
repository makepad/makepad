//! Vulkan HAL core. Commands, generations, font jobs and lending use the shared executor;
//! native surfaces are supplied by a shell through VkSurfaceSource. Linux desktop's CxVulkan
//! backend remains independent until its HAL switch.

#[cfg(target_os = "linux")]
#[path = "../linux/media/linux_video_gpu.rs"]
mod media_gpu;
#[cfg(target_os = "linux")]
#[path = "../linux/media/capture_gpu.rs"]
mod capture_gpu;
#[cfg(target_os = "linux")]
mod native_app;
mod blocks;
mod device;
mod direct;
mod frame;
#[cfg(target_os = "android")]
mod native_layer;
mod pipeline;
mod compute;
mod occlusion;
mod prof;
mod readback;
pub(crate) mod resources;
pub(crate) mod share;
mod sets;
mod submit;
pub mod surface;
pub(crate) mod tap;
#[cfg(target_os = "linux")]
pub(crate) mod video_encode;

pub use device::Device;
#[cfg(target_os = "android")]
pub use frame::XrImages;
#[cfg(target_os = "android")]
pub use device::first_gpu_driver;
#[cfg(target_os = "android")]
pub use pipeline::refused_pipeline;
pub use resources::Image;
pub use share::{NativeHandle, VkExternalImages};
#[cfg(target_os = "linux")]
pub use share::NativeImages;
#[cfg(target_os = "android")]
pub use share::{picture_ticket, release_picture_ticket, shared_images};
pub use surface::{Offscreen, VkSurfaceSource};

use super::exec::{self, Gpu, PipeStatus};
#[cfg(target_os = "android")]
use super::Shell;
use super::{Backend, Pixels};
use crate::buffers::{CmdView, PipelineBlob};
use crate::cmds::PipelineLayout;
use crate::ledger::{Kind, LedgerEntry};
use crate::session::*;
use crate::table::SessionTable;
use crate::types::*;
pub(crate) use device::Worker;
use device::{compile_rank, Compilers};
use pipeline::{PassKey, RenderPass, State};
pub(crate) use resources::Buffer;
// the Linux direct renderer's staging buffers (linux/direct/render.rs)
#[cfg(target_os = "linux")]
pub(crate) use resources::buffer_usage;
use submit::{Batch, Event, Mailbox, Token};
use crate::FastMap;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

struct Texture {
    gen: u32,
    image: Arc<Image>,
    /// Whole paints of this storage since it was made or since a paint of it left a draw out.
    painted: u32,
}
/// `written`: made unzeroed, and the bytes its updates wrote from offset 0 on, in order; the
/// rest is zeroed before the next submission ([`Vulkan::pay_zeroes`]) or before an update that
/// does not continue them. None: no zeroing owed.
struct Retained { gen: u32, buffer: Arc<Buffer>, evictable: bool, written: Option<u64> }
impl Retained {
    fn staged_slab(&self, s: &Session, id: Id) -> bool {
        self.buffer.across_link && s.buffers.get(s.id, id).is_ok_and(|b| b.val.kind & buffer_kind::APPEND != 0)
    }
}
/// A session's pipeline. `desc` is its own create's: the program may be shared with an identical
/// shader of another session, whose names (string ids) are that session's; the GPU profiler names
/// the pipeline by this one.
struct Pipe { gen: u32, state: Arc<State>, epoch: u64, announced: bool, desc: PipelineDesc,
    layouts: Vec<(u32, PipelineLayout)>, failures_seen: usize,
}

pub struct Vulkan {
    #[cfg(target_os = "linux")]
    native_apps: native_app::NativeApps,
    #[cfg(target_os = "linux")]
    media: super::linux::media::Media,
    #[cfg(target_os = "android")]
    media: super::android::media::AndroidMedia,
    #[cfg(target_os = "android")]
    native_layers: native_layer::Layers,
    #[cfg(target_os = "android")]
    xr_layers: FastMap<(u32, Id), frame::XrCopies>,
    #[cfg(target_os = "linux")]
    capture_pool: FastMap<(u32, Id), Vec<Arc<Buffer>>>,
    #[cfg(target_os = "linux")]
    shell: Option<&'static super::linux::Shared>,
    /// the Android shell (Activity surface, lifecycle, input)
    #[cfg(target_os = "android")]
    shell: Option<Box<dyn Shell>>,
    leases: crate::lease::Pool<Buffer>,
    dev: Arc<Device>,
    info: HalInfo,
    tex: SessionTable<Texture>,
    buf: SessionTable<Retained>,
    /// the retained buffers made since the last submission that may still owe zeroing
    zero_owed: Vec<(u32, u32)>,
    pipe: SessionTable<Pipe>,
    compute: SessionTable<compute::Pipe>,
    programs: FastMap<Vec<u8>, Weak<State>>,
    /// Scratch of `prepare`: one draw's buffer and image descriptors, cleared per draw.
    draw_bins: Vec<sets::BufferBinding>,
    draw_images: Vec<sets::ImageBinding>,
    /// What the pass's earlier draws resolved (`frame::DrawMemo`).
    draw_memo: frame::DrawMemo,
    /// The draws' descriptor sets, kept across frames (`sets::KeptSets`).
    kept: sets::KeptSets,
    passes: FastMap<PassKey, Arc<RenderPass>>,
    /// Framebuffers kept across frames by (render pass, attachment views, size): on the Adreno
    /// driver vkCreateFramebuffer is a kernel round trip (GPU memory), and one made and
    /// destroyed per pass per frame took 14 % of a swipe frame's CPU (`frame::encode_pass`).
    fbs: FastMap<frame::FbKey, frame::Fb>,
    /// Framebuffers the cache let go while batches were in flight (`sweep`): destroyed once
    /// none is.
    dead_fbs: Vec<makepad_vulkan::vk::Framebuffer>,
    /// when `sweep` runs next (HAL clock ns)
    sweep_at: u64,
    /// The multisampled images of MSAA passes, by the attachment they resolve into (its raw
    /// image), sample count and whether they are transient; dropped with that attachment
    /// (`frame::msaa_image`).
    msaa: FastMap<(u64, u32, u8, bool), (std::sync::Weak<resources::Image>, Arc<resources::Image>)>,
    win: SessionTable<Texture>,
    /// The session and frame a window's kept image holds all of, so that session's next pass can repaint just what changed since.
    damage_base: FastMap<(u32, u32), (u32, Weak<Image>, u64)>,
    /// The images and staging buffers of `MAKEPAD_DAMAGE_CHECK` (`frame::check_partial_repaint`).
    damage_checks: Vec<(Arc<Image>, Arc<Buffer>)>,
    /// A hosted window's newest frame size: its host's shared image is allocated larger than
    /// the window (resizes reuse it), and a snapshot or copy reads only what the frame drew.
    hosted_sizes: FastMap<(u32, u32), [u32; 2]>,
    scanout_images: FastMap<(u32, Id), Vec<Arc<Image>>>,
    /// MAKEPAD_FRAME_STAMP: the red and blue 8x8 blocks stamped into each frame handed to a host
    /// (`frame::stamp_frame`), and the size the last window pass drew.
    #[cfg(target_os = "linux")]
    stamp: Option<[Arc<Image>; 2]>,
    #[cfg(target_os = "linux")]
    window_px: [u32; 2],
    /// session 0's windows with a badge layer (by index): the images their layer was composed
    /// into (`frame::Badged`)
    badged: FastMap<u32, frame::Badged>,
    direct: direct::DirectFrames<Arc<Image>>,
    /// the composed image the badge frame being encoded draws into
    compose: Option<Arc<Image>>,
    aliases: FastMap<(u32, Id), Id>,
    /// The arena affinity of each session's last frame (`Batch::affinity_of`): the uploads it
    /// sends next take the arenas that frame's target gave back, as the frame that takes them
    /// over will, so its uniforms keep their arena and the descriptor sets naming it.
    frame_affinity: FastMap<u32, u64>,
    pick_pending: HashSet<(u32, Id)>,
    /// Texture generations named as attachments by ordinary draw passes.
    pass_targets: HashSet<(u32, Id)>,
    fallback: FastMap<u32, Arc<Image>>,
    zero_uniforms: Option<Arc<Buffer>>,
    windows: surface::Windows,
    sharing: Box<dyn VkExternalImages>,
    #[cfg(target_os = "linux")]
    foreign_support: Option<share::DmaBufSupport>,
    batch: Option<Batch>,
    /// Owner for command batches without a frame or an upload (for example a readback).
    submitter: Option<Token>,
    spares: submit::Spares,
    mailbox: Mailbox,
    queue: Option<Worker>,
    complete: Arc<Worker>,
    /// Android: shows window frames (`Batch::hand_to_presenter`), so the submit worker never
    /// waits there for a frame's copy into its swapchain image.
    #[cfg(target_os = "android")]
    present: Arc<Worker>,
    compiler: Compilers,
    /// The newest pipeline (`Device::pipeline_made_ns`) a save of the pipeline cache was queued
    /// after, so the next save waits for another pipeline.
    pipeline_cache_queued_ns: u64,
    /// The UI's memory reserve and the creates waiting for room (`crate::gpu_pressure`).
    pressure: crate::gpu_pressure::Pressure,
    /// The instance extensions the device was made with (a replacement device gets the same).
    instance_extensions: Vec<&'static std::ffi::CStr>,
    /// the sessions heard `DeviceLost` and the replacement device is not made yet
    lost_posted: bool,
    /// when the next attempt to make a replacement device may run (HAL clock ns), and how
    /// many attempts failed (the wait doubles, up to `RESET_RETRY_MAX_NS`)
    retry_ns: u64,
    reset_failures: u32,
    /// `simulate_device_loss` asked for a loss: the next step treats the device as lost
    simulate: bool,
    /// `MAKEPAD_HAL_SIMULATE_DEVICE_LOSS_MS` (`super::simulated_loss_at`): a loss is simulated
    /// this long after the backend was made (app-level checks of the reset path, e.g. a grab
    /// before and after)
    simulate_at_ns: Option<u64>,
}

/// How often `Vulkan::sweep` looks for what the backend keeps and nothing uses.
const SWEEP_NS: u64 = 250_000_000;

/// The first wait before another attempt at a replacement device, and the longest.
const RESET_RETRY_NS: u64 = 250_000_000;
const RESET_RETRY_MAX_NS: u64 = 8_000_000_000;
/// How long after the newest pipeline the pipeline cache goes to its file.
const PIPELINE_CACHE_SAVE_NS: u64 = 2_000_000_000;

fn publish_ui_reserve(heap_size: Option<u64>) -> u64 {
    let reserve = heap_size.map_or(0, crate::gpu_pressure::ui_reserve);
    crate::gpu_limits::set_gpu_ui_reserve_bytes(reserve);
    reserve
}

impl Vulkan {
    /// `sessions` makes a completion's session look; `notify` (the shell's events) every pump.
    #[cfg(target_os = "linux")]
    pub fn new(flags: u32, sessions: super::SessionNotify, notify: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        if flags & open_flags::OFFSCREEN_WINDOWS == 0 {
            let shell = super::linux::Shared::global();
            shell.start(flags, notify)?;
            return Self::on_shell(flags, sessions, shell).inspect_err(|_| super::linux::stop_main_loop());
        }
        Self::with_sources(flags, sessions, Box::new(Offscreen), Box::new(NativeImages::default()))
    }

    /// On a started Linux shell (X11, Wayland or the DRM/KMS direct shell).
    #[cfg(target_os = "linux")]
    pub fn on_shell(flags: u32, sessions: super::SessionNotify, shell: &'static super::linux::Shared) -> Result<Self, String> {
        let mut backend = Self::with_sources(flags, sessions, super::linux::surface_source(shell), Box::new(NativeImages::default()))?;
        backend.info.flags |= info_flags::DISPLAY_CLOCK | info_flags::WINDOW_BADGES | info_flags::WINDOW_LAYERS;
        if shell.client_chrome() { backend.info.flags |= info_flags::CLIENT_CHROME; }
        if shell.window_manager() { backend.info.flags |= info_flags::WM_HOSTED; }
        if shell.direct_display() { backend.info.flags |= info_flags::DIRECT_DISPLAY; }
        backend.info.dpi = shell.dpi();
        backend.shell = Some(shell);
        Ok(backend)
    }

    /// Shell construction seam. Native surface loss only retires Windows' swapchain objects.
    pub fn with_sources(flags: u32, sessions: super::SessionNotify, mut source: Box<dyn VkSurfaceSource>, sharing: Box<dyn VkExternalImages>) -> Result<Self, String> {
        if flags & open_flags::OFFSCREEN_WINDOWS != 0 { source = Box::new(Offscreen); }
        let mut extensions = source.instance_extensions();
        if !extensions.is_empty() && !extensions.contains(&makepad_vulkan::vk::KHR_SURFACE_NAME) { extensions.push(makepad_vulkan::vk::KHR_SURFACE_NAME); }
        let instance_extensions = extensions.clone();
        let dev = Device::shared(&extensions, &sharing.device_extensions(), &mut *source)?;
        source.device_ready(dev.clone())?;
        #[cfg(target_os = "linux")]
        let foreign_support = share::foreign_support(&dev);
        let formats = format::all().fold(0, |bits, f| {
            if resources::format_features(&dev, f).contains(makepad_vulkan::vk::FormatFeatureFlags::SAMPLED_IMAGE) { bits | (1u64 << f) } else { bits }
        });
        let heap_bytes: u64 = dev.memory.memory_heaps[..dev.memory.memory_heap_count as usize].iter().enumerate()
            .filter(|(heap, _)| dev.memory.memory_types[..dev.memory.memory_type_count as usize].iter().any(|ty|
                ty.heap_index as usize == *heap && ty.property_flags.contains(makepad_vulkan::vk::MemoryPropertyFlags::DEVICE_LOCAL)))
            .map(|(_, h)| h.size).sum();
        // the device's size, not its momentary budget: memory another process (the AI hub) holds
        // at startup must not shrink the UI's envelopes for the whole run (UI wins over AI; the
        // live budget reaches admission through GpuBudget). Unified memory: half, shared with the CPU.
        let unified = dev.properties.device_type == makepad_vulkan::vk::PhysicalDeviceType::INTEGRATED_GPU;
        let working_set = if unified { heap_bytes / 2 } else { heap_bytes };
        let info = HalInfo { backend: backend_id::VULKAN, dialect: dialect::SPIRV, formats, msaa: dev.msaa, dpi: 1.0,
            flags: info_flags::DEVICE_RESET | info_flags::SHADER_CONST_TABLE | if dev.timestamp_bits > 0 { info_flags::GPU_TIMESTAMPS } else { 0 } | if dev.multiview { info_flags::MULTIVIEW } else { 0 }
                | if dev.pipeline_cache_cold { info_flags::PIPELINE_CACHE_COLD } else { 0 }
                | if dev.features.independent_blend != makepad_vulkan::vk::FALSE { info_flags::MIXED_OUTPUT_PASSES } else { 0 }
                | if dev.features.depth_clamp != makepad_vulkan::vk::FALSE { info_flags::DEPTH_CLAMP } else { 0 }
                | info_flags::PARTIAL_REPAINT,
            uniform_align: (dev.properties.limits.min_uniform_buffer_offset_alignment as u32).max(16).next_power_of_two(),
            max_uniform_block: dev.properties.limits.max_uniform_buffer_range.max(16_384),
            max_texture: dev.properties.limits.max_image_dimension2_d,
            max_window: [dev.properties.limits.max_framebuffer_width, dev.properties.limits.max_framebuffer_height],
            max_buffer: dev.properties.limits.max_storage_buffer_range as u64, working_set,
            vendor_id: dev.properties.vendor_id,
            device_kind: match dev.properties.device_type {
                makepad_vulkan::vk::PhysicalDeviceType::INTEGRATED_GPU => device_kind::INTEGRATED,
                makepad_vulkan::vk::PhysicalDeviceType::DISCRETE_GPU => device_kind::DISCRETE,
                makepad_vulkan::vk::PhysicalDeviceType::CPU => device_kind::SOFTWARE,
                _ => device_kind::UNKNOWN,
            },
            ..Default::default() };
        let mut info = info;
        if dev.compute {
            info.flags |= info_flags::COMPUTE | info_flags::DRAW_STORAGE_BUFFERS;
            if dev.features.fragment_stores_and_atomics != 0 { info.flags |= info_flags::FRAGMENT_STORAGE_WRITES; }
            info.max_workgroup_size = dev.properties.limits.max_compute_work_group_size;
            info.max_workgroup_invocations = dev.properties.limits.max_compute_work_group_invocations;
            info.storage_formats = format::all().filter(|f| resources::format_features(&dev, *f).contains(makepad_vulkan::vk::FormatFeatureFlags::STORAGE_IMAGE)
                && (!matches!(*f, format::R8 | format::R16F) || dev.features.shader_storage_image_extended_formats != 0)).fold(0, |bits, f| bits | (1u64 << f));
        }
        info.set_device_name(&unsafe { std::ffi::CStr::from_ptr(dev.properties.device_name.as_ptr()) }.to_string_lossy());
        crate::gpu_limits::set_max_gpu_buffer_bytes(info.max_buffer);
        crate::gpu_limits::set_gpu_working_set_bytes(info.working_set);
        publish_ui_reserve(dev.memory_budget(true).map(|b| b.size));
        Ok(Self { #[cfg(target_os = "linux")] native_apps: Default::default(), #[cfg(any(target_os = "linux", target_os = "android"))] media: Default::default(), #[cfg(target_os = "linux")] capture_pool: FastMap::default(), #[cfg(any(target_os = "linux", target_os = "android"))] shell: None, leases: Default::default(), dev, info, tex: SessionTable::default(), buf: SessionTable::default(), zero_owed: Vec::new(), pipe: SessionTable::default(), compute: SessionTable::default(), programs: FastMap::default(), draw_bins: Vec::new(), draw_images: Vec::new(), draw_memo: Default::default(), kept: Default::default(),
            #[cfg(target_os = "android")] native_layers: Default::default(),
            #[cfg(target_os = "android")] xr_layers: Default::default(),
            passes: FastMap::default(), fbs: FastMap::default(), dead_fbs: Vec::new(), sweep_at: 0, msaa: FastMap::default(), win: SessionTable::default(), damage_base: FastMap::default(), damage_checks: Vec::new(), hosted_sizes: FastMap::default(), scanout_images: FastMap::default(), #[cfg(target_os = "linux")] stamp: None, #[cfg(target_os = "linux")] window_px: [0, 0], badged: FastMap::default(), direct: direct::DirectFrames::new(), compose: None, aliases: FastMap::default(), frame_affinity: FastMap::default(), pick_pending: HashSet::new(),
            pass_targets: HashSet::new(), fallback: FastMap::default(), zero_uniforms: None, windows: surface::Windows::new(source), sharing,
            #[cfg(target_os = "linux")] foreign_support,
            batch: None, submitter: None, spares: Default::default(), mailbox: Mailbox::new(sessions),
            queue: Some(Worker::new("makepad-vulkan-submit")?), complete: Arc::new(Worker::new("makepad-vulkan-complete")?),
            #[cfg(target_os = "android")] present: Arc::new(Worker::new("makepad-vulkan-present")?),
            compiler: Compilers::new(), pipeline_cache_queued_ns: 0, pressure: Default::default(),
            instance_extensions, lost_posted: false, retry_ns: 0, reset_failures: 0, simulate: false,
            simulate_at_ns: super::simulated_loss_at() })
    }

    #[cfg(target_os = "android")]
    pub fn set_shell(&mut self, shell: Box<dyn Shell>) { self.shell = Some(shell); }

    fn token(s: &Session) -> Token { Token { sid: s.id, incarnation: s.font_frames.clone() } }
    fn window_key(&self, sid: u32, id: Id) -> (u32, Id) { self.aliases.get(&(sid, id)).map_or((sid, id), |host| (HOST, *host)) }

    fn ensure_batch(&mut self) -> Result<&mut Batch, String> {
        if self.dev.lost.load(Ordering::Acquire) { return Err("Vulkan device lost".into()); }
        if self.batch.is_none() {
            let mut batch = Batch::new(self.dev.clone(), &self.spares, 0, 0)?;
            if let Some(token) = &self.submitter { batch.set_upload_owner(token.clone(), self.mailbox.clone()); }
            self.batch = Some(batch);
        }
        Ok(self.batch.as_mut().unwrap())
    }

    /// A resource batch may serve multiple sessions. Attribute an allocation to the update
    /// that needed it, including when the arena worker finishes it later.
    fn upload_batch(&mut self, s: &Session) -> Result<&mut Batch, String> {
        let previous = self.batch.as_ref().and_then(|b| b.arena_owner.as_ref());
        let changed = previous.is_none_or(|(t, _)| !Arc::ptr_eq(&t.incarnation, &s.font_frames));
        let owner = changed.then(|| (Self::token(s), self.mailbox.clone()));
        let affinity = self.frame_affinity.get(&s.id).copied();
        let batch = self.ensure_batch()?;
        if let Some((token, mailbox)) = owner { batch.set_upload_owner(token, mailbox); }
        if batch.affinity == 0 { if let Some(a) = affinity { batch.affinity = a; } }
        Ok(batch)
    }

    /// The frame's batch. The pending batch of uploads (texture regions, staged slab copies)
    /// becomes it, their copies recorded before any pass, including compute: a frame with dirty
    /// rows is one batch and one submission. A frame batch kept for its reads (a snapshot) is
    /// submitted first. All passes in this packet are recorded together on the same queue.
    fn frame_batch(&mut self, s: &Session, queries: u32, reserve: u64) -> Result<Batch, String> {
        if self.batch.as_ref().is_some_and(|b| b.frame) { self.flush(); }
        let mut batch = match self.batch.take() {
            Some(mut uploads) => match uploads.begin_frame(queries, reserve) {
                Ok(()) => uploads,
                // the uploads still go, on their own
                Err(e) => { self.batch = Some(uploads); self.flush(); return Err(e); }
            },
            None => {
                let mut batch = Batch::new(self.dev.clone(), &self.spares, queries, reserve)?;
                batch.frame = true;
                batch
            }
        };
        batch.set_frame_owner(Self::token(s), self.mailbox.clone());
        Ok(batch)
    }

    fn log_append_route(&self, slab: &Buffer) {
        // once per device (a replaced device logs again)
        if self.dev.append_route_logged.swap(true, std::sync::atomic::Ordering::AcqRel) { return; }
        let ty = self.dev.properties.device_type;
        let route = if slab.across_link { "staged (device-local slab)" }
            else if ty == makepad_vulkan::vk::PhysicalDeviceType::DISCRETE_GPU { "mapped (host-memory slab)" }
            else { "mapped (non-discrete device)" };
        eprintln!("[hal-vulkan] {} ({ty:?}) first APPEND buffer: {route}", self.info.device_name());
    }

    /// Zeroes what the updates of the retained buffers made since the last submission left
    /// unwritten: the GPU reads them only once a batch is submitted, so every submission pays
    /// first. A buffer its updates filled in order owes nothing.
    fn pay_zeroes(&mut self) {
        for (sid, index) in std::mem::take(&mut self.zero_owed) {
            let Some(r) = self.buf.get_mut(sid, index) else { continue };
            if let Some(from) = r.written.take() {
                if let Err(e) = r.buffer.zero(from) { eprintln!("[hal-vulkan] buffer zero: {e}"); }
            }
        }
    }

    fn flush(&mut self) {
        self.pay_zeroes();
        if let Some(batch) = self.batch.take() { batch.finish(self.queue.as_ref().unwrap(), self.complete.clone(), self.mailbox.clone()); }
    }

    #[cfg(target_os = "linux")]
    fn native_drain(&mut self, world: &mut World) {
        let mut native = std::mem::take(&mut self.native_apps);
        native.drain(self, world);
        self.native_apps = native;
    }

    fn resolve(&mut self, s: &mut Session, id: Id) -> Option<Arc<Image>> {
        let object = s.textures.get(s.id, id).ok()?.val.clone();
        let (sid, real) = object.lent.map_or((s.id, id), |l| (l.child, l.tex));
        if let Some(t) = self.tex.get(sid, real.index).filter(|t| t.gen == real.gen && t.image.desc.w == object.w && t.image.desc.h == object.h) {
            return Some(t.image.clone());
        }
        if object.lent.is_some() || object.imported { return None; }
        // Embedded windows are host table entries whose storage is made at first render.
        let image = Image::new(self.dev.clone(), object).map_err(|e| eprintln!("[hal-vulkan] target allocation: {e}")).ok()?;
        // a create that starved has its storage now: it is no longer handed back to its app
        // (that released a texture already drawn into -- a host's copy of a hosted frame)
        if self.pressure.is_starved(s.id, id) { self.pressure.forget(s.id, id); }
        if let Ok(entry) = s.textures.get_mut(s.id, id) { entry.val.bytes = image.bytes; }
        if let Some(row) = s.ledger.get_mut(Kind::Texture, id.index) { row.bytes = image.bytes; }
        self.tex.insert(sid, id.index, Texture { gen: id.gen, image: image.clone(), painted: 0 });
        Some(image)
    }

    fn drain(&mut self, world: &mut World) {
        for done in self.mailbox.take() {
            let sid = done.token.sid;
            let current = world.session(sid).is_some_and(|s| Arc::ptr_eq(&s.font_frames, &done.token.incarnation));
            match done.event {
                Event::BatchCounts(counts) => {
                    if current { counts.current.credit(&mut world.session_mut(sid).unwrap().stats); }
                    for (token, counts) in counts.earlier {
                        if let Some(s) = world.session_mut(token.sid).filter(|s| Arc::ptr_eq(&s.font_frames, &token.incarnation)) {
                            counts.credit(&mut s.stats);
                        }
                    }
                }
                _ if !current => continue,
                Event::ArenaCreated => world.session_mut(sid).unwrap().stats.arena_creates += 1,
                #[cfg(target_os = "linux")]
                Event::Capture { window, surface } => {
                    let size = [surface.width as u16, surface.height as u16];
                    let handle = super::linux::media::capture_surface::publish(sid, surface);
                    world.to_session(sid, |q| q.screen_surface(window, size, handle));
                }
                Event::Presented { target, frame } => {
                    world.window_presented(sid, target, frame, 0, done.time);
                    #[cfg(target_os = "android")] super::android::jni::surface_presented();
                    #[cfg(target_os = "linux")] self.native_apps.presented(sid, target, frame);
                    #[cfg(target_os = "linux")]
                    if let Some(shell) = self.shell { shell.presented(self.window_key(sid, target)); }
                }
                Event::DispatchTime { name, gpu_ns } => world.to_session(sid, |q| q.dispatch_time(name.as_bytes(), gpu_ns)),
                Event::Frame { target, kind, frame, window, gpu_ns, gpu_span, ran } => {
                    // a frame the GPU never ran isn't in the window's image, nor is any frame built on it
                    if !ran && super::window_frame(kind) {
                        let (key_sid, key) = self.window_key(sid, target);
                        if self.damage_base.get(&(key_sid, key.index)).is_some_and(|(base_sid, _, base)| *base_sid == sid && *base >= frame) {
                            self.damage_base.remove(&(key_sid, key.index));
                        }
                    }
                    if let Some(s) = world.session_mut(sid) {
                        s.stats.frames += 1;
                        if gpu_ns > 0 { s.stats.gpu_frames += 1; s.stats.gpu_ns_total += gpu_ns; s.stats.gpu_ns_max = s.stats.gpu_ns_max.max(gpu_ns); }
                    }
                    if window {
                        #[cfg(target_os = "linux")] self.native_apps.presented(sid, target, frame);
                        world.window_presented(sid, target, frame, gpu_ns, done.time);
                        #[cfg(target_os = "android")] super::android::jni::surface_presented();
                        #[cfg(target_os = "linux")]
                        if let Some(shell) = self.shell { shell.presented(self.window_key(sid, target)); }
                    } else if ran && self.windows.chains.get(&self.window_key(sid, target)).is_some_and(|c| c.latest.load(Ordering::Acquire) == frame
                        && (c.dirty.load(Ordering::Acquire) || c.out_of_tries.load(Ordering::Acquire) == frame)) {
                        // its swapchain went out of date or had no free image for it, and no newer frame is on its way
                        world.to_session(sid, |q| q.redraw(target, false));
                    }
                    world.frame_done(sid, target, kind, frame, gpu_ns, done.time, gpu_span);
                }
                Event::BufferLeases { req, status, leases } => world.to_session(sid, |q| q.buffer_leases(req, status, leases)),
                Event::Readback { req, status, rect, lease } => world.to_session(sid, |q| q.readback(req, status, rect, lease)),
                Event::Shared { id, handle } => world.to_session(sid, |q| q.texture_shared(id, handle)),
            }
        }
        for ((sid, index), pipe) in self.pipe.iter_mut() {
            let epoch = pipe.state.epoch.load(Ordering::Acquire);
            if epoch == pipe.epoch { continue; }
            pipe.epoch = epoch;
            let id = Id::new(index, pipe.gen);
            let Some(s) = world.session_mut(sid) else { continue };
            if pipe.state.program.get().is_none() { continue; }
            let first = !std::mem::replace(&mut pipe.announced, true);
            if first { s.pipelines_pending = s.pipelines_pending.saturating_sub(1); }
            if let Some(e) = pipe.state.failure() {
                world.to_session(sid, |q| q.pipeline_failed(id, e.as_bytes()));
            } else {
                if first { world.to_session(sid, |q| q.pipeline_ready(id)); }
                let failures = device::lock(&pipe.state.layout_failures);
                for (failed, log) in &failures[pipe.failures_seen..] {
                    let mut matched = false;
                    for (layout, physical) in &pipe.layouts {
                        if physical == failed {
                            matched = true;
                            world.to_session(sid, |q| q.pipeline_layout_failed(id, *layout, log.as_bytes()));
                        }
                    }
                    if !matched {
                        world.to_session(sid, |q| q.pipeline_layout_failed(id, PipelineLayout::UNPROBED, log.as_bytes()));
                    }
                }
                pipe.failures_seen = failures.len();
            }
        }
        // Idle surplus goes even when the app has stopped drawing.
        self.spares.trim(world.now());
        self.announce_compute(world);
        for ((sid, index), texture) in self.win.iter() {
            let id = Id::new(index, texture.gen);
            if sid != HOST && !self.scanout_images.contains_key(&(sid,id)) { continue; }
            let Some(owner) = world.session_mut(sid) else { continue };
            let spares = self.scanout_images.get(&(sid,id)).map_or(&[][..], |v| v.as_slice());
            let bytes = texture.image.bytes + spares.iter().map(|image| image.bytes).sum::<u64>();
            let objects = 1 + spares.len() as u64;
            if owner.ledger.get(Kind::Window, index).is_none_or(|r| r.gen != texture.gen || r.bytes != bytes || r.objects != objects
                || r.width != texture.image.desc.w || r.height != texture.image.desc.h) {
                let mut row = window_row(id, &texture.image, crate::clock_ns(), owner.frame);
                row.bytes = bytes;
                row.objects = objects;
                owner.ledger.add(row);
            }
        }
        // reset batch slots idle on the HAL clock, at every drain: a lock and a look at the ends
        // of a short queue
        self.spares.sweep_slots(world.now());
        let now = crate::clock_ns();
        if now >= self.sweep_at {
            self.sweep_at = now + SWEEP_NS;
            self.sweep(now);
        }
        // what the driver says this process holds (VK_EXT_memory_budget), `None` without it
        let device = self.dev.memory_budget(false).map(|b| b.process);
        self.dev.pools.set_count(crate::ledger::Pool::CommandBuffers, self.spares.slots());
        self.dev.pools.set_count(crate::ledger::Pool::DescriptorPools, self.kept.pools());
        if let Some(host) = world.session_mut(HOST) {
            let frame = host.frame;
            host.ledger.set_pools(&self.dev.pools, frame, now);
        }
        for sid in world.session_ids() {
            if let Some(s) = world.session_mut(sid) {
                s.ledger.device_allocated = device;
            }
        }
    }

    /// What the backend keeps for reuse goes once nothing uses it: cached framebuffers that name
    /// a dropped image (a destroyed or resized texture, a closed session's targets) or went
    /// unused, the multisampled images of gone targets, idle lease blocks, and
    /// programs no pipeline holds.
    fn sweep(&mut self, now: u64) {
        let gone: Vec<frame::FbKey> = self.fbs.iter().filter(|(_, fb)| fb.idle(now) || fb.stale()).map(|(key, _)| key.clone()).collect();
        for key in gone {
            if let Some(fb) = self.fbs.remove(&key) { self.dead_fbs.push(fb.raw); }
        }
        // a framebuffer may be in a batch still on the GPU: destroyed once no batch is
        if !self.dead_fbs.is_empty() && self.batch.is_none() && self.spares.in_flight() == 0 {
            for fb in self.dead_fbs.drain(..) { unsafe { self.dev.raw.destroy_framebuffer(fb, None) }; }
        }
        self.msaa.retain(|_, (target, _)| target.strong_count() > 0);
        self.leases.trim(now);
        self.programs.retain(|_, state| state.strong_count() > 0);
    }

    /// A CPU implementation (lavapipe, SwiftShader): the default selection prefers hardware GL.
    #[cfg(target_os = "linux")]
    pub fn software(&self) -> bool {
        self.dev.properties.device_type == makepad_vulkan::vk::PhysicalDeviceType::CPU
    }

    /// The GPU's vendor and device ids and its driver's version.
    #[cfg(target_os = "android")]
    pub fn driver(&self) -> [u32; 3] {
        let p = &self.dev.properties;
        [p.vendor_id, p.device_id, p.driver_version]
    }

    /// One look at the device's memory (`crate::gpu_pressure`): creates that waited for room
    /// go back to their apps once it is there; while free memory is under the UI's reserve the
    /// HAL first gives back what it holds for nothing (idle transient targets, evictable
    /// buffers), then tells every session how much is still missing.
    fn watch_memory(&mut self, world: &mut World) {
        // a submission or fence wait out of memory waits on its worker: ask for room now
        if self.dev.starved.swap(false, Ordering::AcqRel) { self.pressure.submit_starved(); }
        let now = crate::clock_ns();
        if !self.pressure.due(now) { return; }
        let Some(b) = self.dev.memory_budget(true) else {
            publish_ui_reserve(None);
            // No budget from the driver: a failed create goes back to its app at once.
            let (back, _) = self.pressure.check(now, u64::MAX / 4, 0, 0, 0);
            for (sid, id) in back { world.to_session(sid, |q| q.texture_evicted(id)); }
            return;
        };
        let reserve = publish_ui_reserve(Some(b.size));
        let short = self.pressure.shortfall(b.free(), reserve);
        let freed = if self.pressure.sustained(now, short) {
            let world_now = world.now();
            let targets = self.trim_idle_targets(world, world_now);
            targets + if targets < short { self.evict_buffers(world, short - targets) } else { 0 }
        } else { 0 };
        let (back, signal) = self.pressure.check(now, b.free(), b.budget, reserve, freed);
        for (sid, id) in back { world.to_session(sid, |q| q.texture_evicted(id)); }
        if let Some(e) = signal {
            eprintln!("[hal-vulkan] GPU memory: {} MB free of {} MB, UI reserve {} MB: {}", e.free_mb, e.budget_mb, e.reserve_mb,
                if e.wanted_mb == 0 { "enough again".to_string() } else { format!("{} MB short{}, asking for room", e.wanted_mb, if e.failed { " (a create failed)" } else { "" }) });
            for sid in world.session_ids() {
                world.to_session(sid, |q| q.gpu_pressure(e.wanted_mb, e.free_mb, e.budget_mb, e.reserve_mb, e.failed));
            }
        }
    }

    /// Transient render targets nothing drew with for `IDLE_TARGET_NS` give their storage back
    /// (their apps make them again when next needed, as on Metal). Bytes given back.
    fn trim_idle_targets(&mut self, world: &mut World, now: u64) -> u64 {
        const IDLE_TARGET_NS: u64 = 3_000_000_000;
        let mut freed = 0;
        for sid in world.session_ids() {
            let Some(s) = world.session_mut(sid) else { continue };
            let idle: Vec<Id> = s.textures.keys_of(sid).into_iter().filter(|id| {
                s.textures.get(sid, *id).is_ok_and(|e| e.val.usage & usage::TRANSIENT != 0)
                    && s.ledger.get(Kind::Texture, id.index).is_some_and(|l| now.saturating_sub(l.last_used_ns.max(l.created_ns)) >= IDLE_TARGET_NS)
                    && self.tex.get(sid, id.index).is_some_and(|t| t.gen == id.gen)
            }).collect();
            for id in idle {
                if let Some(t) = self.tex.remove(sid, id.index) {
                    // frames still in flight hold the image; its memory goes when they finish
                    freed += t.image.bytes;
                    if let Some(l) = s.ledger.get_mut(Kind::Texture, id.index) { l.bytes = 0; }
                    s.events.texture_evicted(id);
                }
            }
        }
        freed
    }

    /// Explicit host memory-pressure input; only completed, evictable buffers are removed.
    /// The caller supplies the measured pressure target, rather than an arbitrary byte cap.
    pub fn evict_buffers(&mut self, world: &mut World, bytes_needed: u64) -> u64 {
        let mut victims: Vec<_> = self.buf.iter().filter(|(_, b)| b.evictable && Arc::strong_count(&b.buffer) == 1)
            .map(|(key, b)| (world.session(key.0).and_then(|s| s.ledger.get(Kind::Buffer, key.1)).map_or(0, |l| l.last_used_ns), key, b.gen, b.buffer.bytes)).collect();
        victims.sort_by_key(|v| v.0);
        let mut freed = 0;
        for (_, key, gen, bytes) in victims {
            if freed >= bytes_needed { break; }
            self.buf.remove(key.0, key.1);
            let id = Id::new(key.1, gen);
            if let Some(s) = world.session_mut(key.0) { let _ = s.buffers.remove(key.0, id); s.ledger.remove(Kind::Buffer, key.1); }
            world.to_session(key.0, |q| q.buffer_evicted(id));
            freed += bytes;
        }
        freed
    }
}

impl Backend for Vulkan {
    #[cfg(target_os = "linux")]
    fn dmabuf(&mut self) -> Option<&mut dyn crate::dmabuf::Api> { Some(self) }
    /// A sync_file semaphore signalled by the batch that takes the session's submitted work:
    /// answered once the batch is on the queue (the reader's GPU waits on it).
    #[cfg(target_os = "linux")]
    fn frame_completion(&mut self, session: u32, notify: Arc<dyn Fn() + Send + Sync>) -> Result<crate::completion::Completion, String> {
        let semaphore = share::sync::Semaphore::sync_file(self.dev.clone())?;
        self.flush();
        let look = self.mailbox.notify.clone();
        let (completion, reply) = crate::completion::CompletionReply::new(Arc::new(move || { notify(); look(session, false); }));
        self.ensure_batch()?.release_fence = Some((semaphore, reply));
        self.flush();
        Ok(completion)
    }
    fn info(&self) -> HalInfo { self.info }
    fn submit(&mut self, world: &mut World, sid: u32, view: &CmdView) {
        self.recover(world);
        self.drain(world);
        #[cfg(target_os = "linux")] self.native_drain(world);
        self.submitter = world.session(sid).map(Self::token);
        exec::submit(self, world, sid, view);
        self.flush();
        self.submitter = None;
    }

    /// The pipeline variants this batch's frames draw with first (a target layout and blend /
    /// depth-write / cull state the program was not built with), compiled before the batch runs:
    /// a driver compile is milliseconds to tens of milliseconds, an app's first frame needs
    /// dozens, and under the HAL's lock every other session (the run's boot window among them)
    /// would wait for them. A pass whose layout is not known yet (a target this batch does not
    /// create) compiles in the frame as before.
    fn work_ahead(&mut self, world: &World, sid: u32, view: &CmdView) -> Option<Box<dyn FnOnce() + Send>> {
        use crate::cmds::HalCmd;
        let s = world.session(sid)?;
        let mut created = FastMap::default();
        for cmd in view.cmds {
            if let Some(HalCmd::TextureCreate { id, format, .. }) = cmd.decode(view.arena) { created.insert(id, format); }
        }
        let format_of = |id: Id| s.textures.get(sid, id).ok().map(|t| t.val.format).or_else(|| created.get(&id).copied());
        let pipe_map = self.pipe.session(sid);
        let mut needed: Vec<(Arc<State>, PassKey, u32)> = Vec::new();
        for cmd in view.cmds {
            let Some(HalCmd::Frame { target, kind, packet }) = cmd.decode(view.arena) else { continue };
            let Some(packet) = view.frames.get(packet as usize) else { continue };
            let Some(passes) = frame::slice(packet.passes, view.passes.len()) else { continue };
            let is_window = kind & !target::FLAGS == target::WINDOW;
            'pass: for pass in &view.passes[passes] {
                let samples = frame::pass_samples(pass, self.dev.msaa);
                let slots = crate::buffers::pass_colors(view.arena, pass);
                let mut key = PassKey { colors: [pipeline::ABSENT; MAX_COLOR_ATTACHMENTS], depth: pipeline::ABSENT, color_load: slots.map(|c| c.load), depth_load: pass.load[4],
                    stencil_load: pass.effective_stencil_load(), views: frame::pass_views(pass), fdm: false,
                    samples, depth_kept: true, ms_kept: samples > 1 && exec::twins_kept(pass, view) };
                for (i, id) in slots.iter().map(|c| c.id).enumerate().filter(|(_, id)| !id.is_none()) {
                    let Some(format) = format_of(id) else { continue 'pass };
                    key.colors[i] = format;
                }
                if key.colors.iter().all(|c| *c == pipeline::ABSENT) && is_window {
                    // the window's own target: its embedded texture, else a BGRA8 image
                    key.colors[0] = match s.windows.get(sid, target).ok().and_then(|w| w.val.embedded) {
                        Some(em) => match format_of(em.tex) { Some(format) => format, None => continue 'pass },
                        None => { let (wsid, wid) = self.window_key(sid, target); self.windows.source.window_format(wsid, wid) }
                    };
                }
                if !pass.depth.is_none() {
                    let Some(format) = format_of(pass.depth) else { continue 'pass };
                    key.depth = format;
                }
                let Some(draws) = frame::slice(pass.draws, view.draws.len()) else { continue };
                for d in &view.draws[draws] {
                    if Draw::cull_mode(d.flags).is_none() { continue; }
                    let Some(p) = pipe_map.and_then(|m| m.get(d.pipeline.index)).filter(|p| p.gen == d.pipeline.gen) else { continue };
                    if p.state.lacks(key, d.flags) && !needed.iter().any(|(state, k, f)| Arc::ptr_eq(state, &p.state) && k.colors == key.colors && k.depth == key.depth && k.views == key.views && k.samples == key.samples && *f == d.flags) {
                        needed.push((p.state.clone(), key, d.flags));
                    }
                }
            }
        }
        if needed.is_empty() { return None; }
        let dev = self.dev.clone();
        Some(Box::new(move || {
            for (state, key, flags) in needed {
                state.warm_variant(&dev, key, flags);
            }
        }))
    }
    fn host_gpu(&mut self) -> Option<&mut dyn Gpu> { Some(self) }
    fn step(&mut self, world: &mut World, sid: u32) {
        // gone to the background: the free upload arenas go now, not once idle
        #[cfg(target_os = "android")]
        if super::android::jni::take_backgrounded() { self.spares.release_all(); }
        self.flush();
        // Report a detected loss before retiring its completion records. Failed
        // batches also return FrameDone; draining them first erases the kernel
        // attribution that every session needs in its DeviceLost event.
        self.recover(world);
        self.drain(world);
        #[cfg(target_os = "linux")] self.native_drain(world);
        #[cfg(target_os = "linux")]
        if let Some(shell) = self.shell {
            for (owner, id) in shell.drain_events(sid, world) {
                // A parent close also closes native popups, and an X server can destroy a
                // window independently. Retire their WSI even without a WindowClose command.
                // Command acknowledgements have already freed their table/chain and are harmless.
                let host = self.aliases.get(&(owner, id)).copied();
                let key = self.window_key(owner, id);
                self.window_closed(key.0, key.1);
                let _ = world.release_window(owner, id);
                if let Some(host) = host {
                    self.spares.forget(Batch::affinity_of(owner, id));
                    self.aliases.retain(|_, parent| *parent != host);
                    let _ = world.release_window(HOST, host);
                    world.to_session(HOST, |q| q.closed(host));
                }
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(s) = world.session_mut(sid) {
            let mut media = std::mem::take(&mut self.media);
            media.step(self, s);
            self.media = media;
            self.flush();
        }
        #[cfg(target_os = "android")]
        if let Some(s) = world.session_mut(sid) {
            let waiting: Vec<_> = self.native_layers.pending.keys().filter(|(owner, _)| *owner == sid).copied().collect();
            for key in waiting {
                if let Some((kind, frame)) = self.native_layers.pending.remove(&key) {
                    match self.native_layers.prepare(&self.dev, s, key.1, 0, &frame.view()) {
                        Ok(native_layer::Plan::Busy) => { self.native_layers.pending.insert(key, (kind, frame)); }
                        Ok(plan) => {
                            if let native_layer::Plan::Ready(plan) = plan { self.native_layers.frame = Some(plan); }
                            self.encode_frame(s, sid, key.1, kind, 0, &frame.view(), crate::clock_ns());
                        }
                        Err(e) => {
                            eprintln!("[hal-android-layer] retry: {e}");
                            s.bad();
                            s.events.frame_done(key.1, frame.view().frames[0].frame, 0, 0, 0.0, 0.0);
                        }
                    }
                }
            }
            let mut media = std::mem::take(&mut self.media);
            media.drain(self, s);
            self.media = media;
            self.flush();
        }
        self.watch_memory(world);
        // pipelines were made and none for two seconds: the compile worker saves the cache if it
        // grew, even when nothing draws after them
        if let Some(made) = self.unsaved_pipeline_ns().filter(|made| crate::clock_ns() >= made + PIPELINE_CACHE_SAVE_NS) {
            self.pipeline_cache_queued_ns = made;
            let dev = self.dev.clone();
            self.compiler.push(Compilers::rank(compile_rank::SAVE), move || dev.save_pipeline_cache());
        }
        exec::step_timers(world, sid);
    }
    fn next_due(&self, world: &World, sid: u32) -> Option<u64> {
        let watch = self.pressure.waiting().then(|| world.now() + crate::gpu_pressure::CHECK_NS);
        // a lost device is tried again (`recover`) without anything else to wake the HAL
        let reset = self.lost_posted.then(|| world.now() + RESET_RETRY_NS);
        let save = self.unsaved_pipeline_ns().map(|made| made + PIPELINE_CACHE_SAVE_NS);
        let timer = exec::next_timer(world, sid).into_iter().chain(watch).chain(reset).chain(save).min();
        #[cfg(target_os = "android")]
        let timer = timer.into_iter().chain(self.native_layers.pending.keys().any(|(s, _)| *s == sid).then(|| world.now() + 8_000_000)).min();
        let arena = self.spares.trim_due();
        let timer = timer.into_iter().chain(arena).min();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        { return timer.into_iter().chain(self.media.next_due(sid, world.now())).min(); }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        timer
    }
    fn session_closed(&mut self, world: &mut World, sid: u32) {
        #[cfg(target_os = "android")]
        self.native_layers.close(sid);
        self.flush();
        #[cfg(target_os = "linux")]
        { let mut native = std::mem::take(&mut self.native_apps); native.close(self, world, sid); self.native_apps = native; }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.media.session_closed(sid);
        #[cfg(target_os = "linux")]
        self.capture_pool.retain(|key, _| key.0 != sid);
        self.windows.close_session(sid, self.queue.as_ref().unwrap());
        self.tex.take_session(sid);
        self.buf.take_session(sid);
        self.pipe.take_session(sid);
        self.compute.take_session(sid);
        self.direct.close_session(sid);
        if sid == HOST { self.badged.clear(); }
        self.win.take_session(sid);
        self.damage_base.retain(|k, _| k.0 != sid); self.hosted_sizes.retain(|k, _| k.0 != sid); self.aliases.retain(|k, _| k.0 != sid);
        self.frame_affinity.remove(&sid);
        self.spares.forget_session(sid);
        self.spares.trim(world.now());
        #[cfg(target_os = "android")]
        self.xr_layers.retain(|k, _| k.0 != sid);
        self.scanout_images.retain(|k, _| k.0 != sid);
        self.pick_pending.retain(|k| k.0 != sid);
        self.pass_targets.retain(|k| k.0 != sid);
        self.sweep(crate::clock_ns());
        self.sharing.session_closed(sid);
        self.pressure.forget_session(sid);
        exec::free_session(world, sid);
        #[cfg(target_os = "linux")]
        if let Some(shell) = self.shell { shell.session_closed(sid); }
    }
    fn window_pixels(&mut self, world: &mut World, sid: u32, window: Option<Id>) -> Option<Pixels> { self.host_window_pixels(world, sid, window) }
    fn simulate_device_loss(&mut self) { self.simulate = true; }
    /// The process ends next: exit() runs the driver's exit handlers (NVIDIA's EGL teardown
    /// unloads its core), and a worker still in a driver call faulted inside it (a SIGSEGV in
    /// `submit_until_room` at a SIGTERM mid-frame; on makepad-vulkan-compile at a quit during
    /// boot). What was recorded is submitted, every swapchain retires, and the workers stop in
    /// dependency order -- compiles; the queue (its submits, presents and retirements, which
    /// hand completions on); on Android the presents (which hand completions on); the
    /// completions (fence waits, frees) -- each joined.
    fn before_exit(&mut self) {
        self.dev.save_pipeline_cache();
        self.flush();
        if let Some(queue) = self.queue.as_ref() { self.windows.clear(queue); }
        self.compiler.stop();
        if let Some(queue) = self.queue.as_ref() { queue.stop(); }
        #[cfg(target_os = "android")]
        self.present.stop();
        self.complete.stop();
    }
    #[cfg(target_os = "android")]
    fn retire(&mut self, world: &mut World) {
        // the compiles still queued find their pipelines gone and skip
        self.pipe.clear();
        self.programs.clear();
        self.before_exit();
        self.drain(world);
        // the device goes with this core instead of staying the process's
        Device::release_shared();
    }
}

impl Vulkan {
    /// Compiles `state`'s program on a compile thread; its answer wakes the pumps of every
    /// session waiting on it (`State::wait`).
    fn compile(&self, state: &Arc<State>) {
        let job = Arc::downgrade(state); let dev = self.dev.clone(); let notify = self.mailbox.notify.clone();
        self.compiler.push(state.rank.clone(), move || {
            // the pipelines that wanted it are gone (their session closed, they were
            // destroyed): no compile. A quit while an app's first pipelines were queued
            // compiled them all before the last session's close could settle the worker.
            let Some(job) = job.upgrade() else { return };
            let src = &job.src;
            // out of memory waits for room (asked for through `Device::starved`) and compiles
            // again: a program never fails for want of memory
            let mut tries = 0u64;
            let program = loop {
                match pipeline::Program::new(dev.clone(), src.desc, src.render_state, src.code.clone(), src.bindings.clone(), src.stride, src.storage.clone(), None, &src.name) {
                    Err(e) if pipeline::out_of_memory(&e) && !dev.lost.load(Ordering::Acquire) => {
                        if tries == 0 { eprintln!("[hal-vulkan] pipeline: {e}; waiting for GPU memory"); }
                        tries += 1;
                        dev.refused("pipeline compile");
                        // the host's pump raises the pressure (`watch_memory`)
                        notify(HOST, false);
                        std::thread::sleep(std::time::Duration::from_millis(16));
                    }
                    made => break made,
                }
            };
            if let Ok(program) = &program { job.predict(program); }
            let _ = job.program.set(program); job.epoch.fetch_add(1, Ordering::Release);
            for sid in job.answered() { notify(sid, false); }
        });
    }

    /// When the newest pipeline was made (`Device::pipeline_made_ns`), while no save of the
    /// pipeline cache has been queued since.
    fn unsaved_pipeline_ns(&self) -> Option<u64> {
        let made = self.dev.pipeline_made_ns.load(Ordering::Relaxed);
        (self.dev.pipelines_made.load(Ordering::Relaxed) > 0 && made != self.pipeline_cache_queued_ns).then_some(made)
    }

    /// A lost device (the driver's VK_ERROR_DEVICE_LOST, or a simulated loss) is replaced
    /// here: every session hears `DeviceLost` once, then `exec::device_reset` runs until a
    /// device can be made (tried again after a doubling wait, logged once per loss).
    fn recover(&mut self, world: &mut World) {
        if self.simulate_at_ns.is_some_and(|t| crate::clock_ns() >= t) {
            self.simulate_at_ns = None;
            self.simulate = true;
        }
        // a simulated loss is this backend's alone: the process's device (other Hals share it)
        // keeps working, so its work in flight completes
        let simulated = std::mem::take(&mut self.simulate);
        if !(simulated || self.lost_posted || self.dev.lost.load(Ordering::Acquire)) { return; }
        if !self.lost_posted {
            let generation = exec::device_lost(world);
            eprintln!("[hal-vulkan] device generation {generation} lost; making a new one");
            self.lost_posted = true;
            self.retry_ns = 0;
            self.reset_failures = 0;
        }
        let now = crate::clock_ns();
        if now < self.retry_ns { return; }
        if exec::device_reset(self, world) {
            self.lost_posted = false;
            let name = unsafe { std::ffi::CStr::from_ptr(self.dev.properties.device_name.as_ptr()) };
            eprintln!("[hal-vulkan] device generation {} on {name:?}{}", world.device_generation,
                if self.reset_failures > 0 { format!(" after {} attempts", self.reset_failures + 1) } else { String::new() });
        } else {
            self.retry_ns = now + (RESET_RETRY_NS << self.reset_failures.min(5)).min(RESET_RETRY_MAX_NS);
            self.reset_failures += 1;
        }
    }
}

impl exec::DeviceReset for Vulkan {
    fn replace_device(&mut self, world: &mut World) -> Result<(), String> {
        let optional = self.sharing.device_extensions();
        let dev = Device::replace(&self.dev, &self.instance_extensions, &optional)?;
        // The old device's work: what was recorded is submitted (on a lost device it fails at
        // once), its workers answer every batch (readbacks and picks as failed, frames as
        // finished) and run out; those answers are delivered before the tables are emptied.
        self.flush();
        // every new worker is made before any old one is replaced, so a failure leaves them all
        let queue = Worker::new("makepad-vulkan-submit")?;
        let complete = Arc::new(Worker::new("makepad-vulkan-complete")?);
        #[cfg(target_os = "android")]
        let present = Arc::new(Worker::new("makepad-vulkan-present")?);
        let compiler = Compilers::new();
        let old_queue = self.queue.replace(queue).expect("live submit worker");
        let old_complete = std::mem::replace(&mut self.complete, complete);
        #[cfg(target_os = "android")]
        let old_present = std::mem::replace(&mut self.present, present);
        let old_compiler = std::mem::replace(&mut self.compiler, compiler);
        self.windows.clear(&old_queue);
        let limit = std::time::Duration::from_secs(2);
        // in the order work flows: the queue hands presents on, presents hand completions on
        let settled = old_compiler.settle(limit) && old_queue.settle(limit);
        #[cfg(target_os = "android")]
        let settled = settled && old_present.settle(limit);
        if !(settled && old_complete.settle(limit)) {
            eprintln!("[hal-vulkan] device reset: the old device's work still runs after {limit:?}; its answers come later");
        }
        #[cfg(target_os = "android")]
        drop(old_present);
        drop((old_queue, old_complete, old_compiler));
        self.drain(world);
        #[cfg(target_os = "linux")]
        self.capture_pool.clear();
        self.tex.clear();
        #[cfg(target_os = "android")]
        self.native_layers.reset();
        self.buf.clear();
        self.win.clear();
        self.direct.reset();
        self.damage_base.clear();
        self.damage_checks.clear();
        self.hosted_sizes.clear();
        for b in self.badged.values_mut() { *b = Default::default(); }
        #[cfg(target_os = "android")]
        self.xr_layers.clear();
        self.scanout_images.clear();
        self.fallback.clear();
        self.zero_uniforms = None;
        for (_, f) in self.fbs.drain() { unsafe { self.dev.raw.destroy_framebuffer(f.raw, None) }; }
        for fb in self.dead_fbs.drain(..) { unsafe { self.dev.raw.destroy_framebuffer(fb, None) }; }
        self.passes.clear();
        self.pick_pending.clear();
        self.pass_targets.clear();
        self.spares = Default::default();
        self.kept = Default::default();
        self.windows.source.device_ready(dev.clone())?;
        #[cfg(target_os = "linux")]
        {
            self.foreign_support = share::foreign_support(&dev);
            share::copy::device_replaced();
        }
        self.leases = Default::default();
        self.dev = dev;
        publish_ui_reserve(self.dev.memory_budget(true).map(|b| b.size));
        Ok(())
    }

    fn rebuild_pipelines(&mut self, world: &mut World) {
        let kernels: Vec<_> = self.compute.iter().map(|(key, pipe)| (key, pipe.gen, pipe.announced)).collect();
        self.compute.clear();
        for ((sid, index), gen, announced) in kernels {
            let Some(s) = world.session_mut(sid) else { continue; };
            let id = Id::new(index, gen);
            let Ok(entry) = s.pipelines.get(sid, id) else { continue; };
            let bytes = entry.val.blob.clone();
            let Some(blob) = PipelineBlob::parse(&bytes) else { continue; };
            if announced { s.pipelines_pending += 1; }
            if let PipeStatus::Failed(error) = self.create_compute(s, id, &blob) {
                s.pipelines_pending = s.pipelines_pending.saturating_sub(1);
                s.events.pipeline_failed(id, error.as_bytes());
            }
        }
        self.programs.clear();
        let mut rebuilt: FastMap<*const State, Arc<State>> = FastMap::default();
        let keys: Vec<(u32, u32)> = self.pipe.iter().map(|(key, _)| key).collect();
        for key in keys {
            let old = self.pipe.get(key.0, key.1).expect("listed above").state.clone();
            let state = match rebuilt.get(&Arc::as_ptr(&old)) {
                Some(state) => state.clone(),
                None => {
                    let state = State::new(old.src.clone());
                    state.wait(key.0);
                    self.compile(&state);
                    self.programs.insert(state.src.key.clone(), Arc::downgrade(&state));
                    rebuilt.insert(Arc::as_ptr(&old), state.clone());
                    state
                }
            };
            state.wait(key.0);
            let pipe = self.pipe.get_mut(key.0, key.1).expect("listed above");
            pipe.state = state;
            pipe.epoch = 0;
            pipe.failures_seen = 0;
            pipe.layouts.clear();
            // pending again until the new program answers
            if std::mem::replace(&mut pipe.announced, false) {
                if let Some(s) = world.session_mut(key.0) { s.pipelines_pending += 1; }
            }
        }
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        self.flush();
        for (_, f) in self.fbs.drain() { unsafe { self.dev.raw.destroy_framebuffer(f.raw, None) }; }
        for fb in self.dead_fbs.drain(..) { unsafe { self.dev.raw.destroy_framebuffer(fb, None) }; }
        self.windows.clear(self.queue.as_ref().unwrap());
        // Queue jobs retain the completion worker; both drain after the HAL lets them go.
        self.queue.take();
    }
}

impl Gpu for Vulkan {
    #[cfg(target_os = "android")]
    fn a11y_notify(&mut self, window: u64, notifications: &[makepad_a11y::Notification]) {
        super::android::a11y::notify(window, notifications);
    }
    #[cfg(target_os = "linux")]
    fn native_layer(&mut self, world: &mut World, sid: u32, command: &crate::cmds::HalCmd) -> bool {
        let mut native = std::mem::take(&mut self.native_apps);
        let handled = native.command(self, world, sid, command);
        self.native_apps = native;
        handled
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn media(&mut self, s: &mut Session, c: &crate::cmds::HalCmd) -> bool {
        #[cfg(target_os = "android")]
        if self.native_layers.views.command(s, c) { return true; }
        let mut media = std::mem::take(&mut self.media);
        let handled = media.command(self, s, c);
        self.media = media;
        handled
    }
    #[cfg(target_os = "linux")]
    fn badges(&self) -> bool { self.shell.is_some() }
    fn layer_copy(&mut self, s: &mut Session, window: Id, layer: Id, now: u64) -> bool { self.copy_into_layer(s, window, layer, now) }
    fn badge_layer(&mut self, window: Id, on: bool) {
        if on { self.badged.entry(window.index).or_default(); } else { self.badged.remove(&window.index); }
    }

    #[cfg(target_os = "android")]
    fn auto_adopt(&self) -> bool { self.shell.as_ref().is_some_and(|s| s.auto_adopt()) }
    #[cfg(target_os = "android")]
    fn os(&mut self, sid: u32, cmd: exec::OsCmd) -> bool {
        if matches!(&cmd, exec::OsCmd::FileDialog { .. }) { return self.media.dialog(sid, cmd); }
        self.shell.as_mut().is_some_and(|s| s.command(sid, cmd))
    }
    #[cfg(target_os = "linux")]
    fn os(&mut self, sid: u32, command: exec::OsCmd) -> bool {
        // under a makepad WM its shell relays the dialog for the WM to draw (linux/wm.rs)
        let wm = self.shell.is_some_and(|s| s.window_manager());
        if !wm && matches!(&command, exec::OsCmd::FileDialog { .. }) { return self.media.dialog(sid, command); }
        if let Some(shell) = self.shell { shell.command(sid, command); true } else { false }
    }
    #[cfg(target_os = "linux")]
    fn host_message(&mut self, sid: u32, message: &[u8]) -> bool {
        let Some(shell) = self.shell.filter(|s| s.window_manager()) else { return false };
        shell.command(sid, exec::OsCmd::HostMessage { message: message.to_vec() });
        true
    }
    fn gpu_budget(&self) -> Option<(u64, u64)> {
        self.dev.memory_budget(false).map(|b| (b.budget, b.usage))
    }
    fn texture_starved(&mut self, sid: u32, id: Id, t: &TextureObj, error: &str) -> bool {
        // only a device out of memory waits; any other failure is final for this create
        if !error.contains("OUT_OF_DEVICE_MEMORY") { return false; }
        let bytes = t.bytes.max(t.w as u64 * t.h as u64 * t.depth.max(1) as u64 * 4);
        let budget = self.dev.memory_budget(true);
        let free = budget.map_or(0, |b| b.free());
        // Refused with the UI's whole reserve (and the texture) free: not a full GPU but a device
        // the driver crippled -- one made while the GPU was full refused every later image of
        // its process even with tens of GB free again. It is replaced like a lost device.
        // (At the open-file limit every create is refused whatever the memory: that is not a
        // crippled device, and a new device would need more descriptors, not fewer.)
        let out_of_files = self.dev.out_of_files("texture create");
        let crippled = !out_of_files && budget.is_some_and(|b| b.free() >= crate::gpu_pressure::ui_reserve(b.size).saturating_add(bytes));
        if crippled && !self.dev.lost.swap(true, Ordering::AcqRel) {
            eprintln!("[hal-vulkan] a {bytes}-byte texture was refused with {} MB free: the device is replaced", free >> 20);
        }
        // (on a replaced device the room is there: it goes back to its app at the next look)
        self.pressure.starve(sid, id, bytes, crate::clock_ns(), if crippled { 0 } else { free });
        true
    }
    fn texture_create(&mut self, s: &mut Session, id: Id, t: &mut TextureObj) -> Result<(), String> {
        let image = if t.usage & usage::SHARED != 0 { self.sharing.create(self.dev.clone(), t.clone()) } else { Image::new(self.dev.clone(), t.clone()) }
            .map_err(|e| { eprintln!("[hal-vulkan] texture create {}x{}x{} format {} usage {:#x}: {e}", t.w, t.h, t.depth, t.format, t.usage); e })?;
        t.bytes = image.bytes;
        if let Some(old) = self.tex.insert(s.id, id.index, Texture { gen: id.gen, image, painted: 0 }) {
            if let Some(registry) = self.sharing.registry() { registry.retire(s.id, &old.image); }
        }
        Ok(())
    }
    fn texture_update(&mut self, s: &mut Session, id: Id, t: &TextureObj, mip: u16, rect: [u32; 4], layer: u32, data: &[u8]) {
        let result = (|| {
            self.upload_batch(s)?;
            self.upload(s, id, t, mip, rect, layer, data)
        })();
        if let Err(e) = result {
            if pipeline::out_of_memory(&e) && self.dev.out_of_files("texture upload") { s.bad(); return; }
            eprintln!("[hal-vulkan] texture upload: {e}"); s.bad();
        }
    }
    fn texture_destroy(&mut self, sid: u32, id: Id) {
        #[cfg(target_os = "linux")] self.native_apps.forget_texture(sid, id);
        if self.tex.get(sid, id.index).is_some_and(|t| t.gen <= id.gen) {
            if let Some(texture) = self.tex.remove(sid, id.index) {
                if let Some(registry) = self.sharing.registry() { registry.retire(sid, &texture.image); }
            }
        }
        self.pick_pending.remove(&(sid, id));
        self.pass_targets.remove(&(sid, id));
        if self.pressure.is_starved(sid, id) { self.pressure.forget(sid, id); }
    }
    fn capture_texture(&mut self, s: &mut Session, id: Id, done: Box<dyn FnOnce(Option<Vec<u8>>) + Send>) {
        self.capture_storage(s, id, done);
    }
    fn capture_buffer_async(&mut self, s: &mut Session, id: Id, done: Box<dyn FnOnce(Option<Vec<u8>>) + Send>) {
        use makepad_vulkan::vk;
        let Some(r) = self.buf.get(s.id, id.index).filter(|r| r.gen == id.gen) else { return done(None) };
        if !r.staged_slab(s, id) {
            return done(r.buffer.read(r.buffer.size as usize).ok());
        }
        let slab = r.buffer.clone();
        let Ok(len) = usize::try_from(slab.size) else { return done(None) };
        if len == 0 { return done(Some(Vec::new())); }
        let Ok(batch) = self.ensure_batch() else { return done(None) };
        batch.flush_appends();
        let Ok(staging) = Buffer::scratch(batch.dev.clone(), crate::ledger::Pool::Staging, slab.size, readback::STAGING) else { return done(None) };
        unsafe {
            batch.dev.raw.cmd_copy_buffer(batch.cb, slab.buffer, staging.buffer, &[vk::BufferCopy { src_offset: 0, dst_offset: 0, size: slab.size }]);
            // Make staging visible to the CPU. Later appends may write even the unused tail
            // this whole-slab snapshot reads, so they must also execute after this copy.
            batch.dev.raw.cmd_pipeline_barrier(batch.cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST | vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(), &[vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::HOST_READ)], &[], &[]);
        }
        batch.buffers.push(slab);
        batch.tickets.push(submit::Ticket::FrameCap { staging, len, done });
    }
    fn texture_readback(&mut self, s: &mut Session, id: Id, req: u32, rect: [u32; 4]) {
        if self.pick_pending.contains(&(s.id, id)) { s.events.readback(req, crate::types::readback::INCOMPLETE, rect, None); return; }
        let image = self.resolve(s, id); self.read(s, image, req, rect);
    }
    fn texture_share(&mut self, s: &mut Session, id: Id) {
        let result = (|| {
            let image = self.tex.get(s.id, id.index).filter(|t| t.gen == id.gen).ok_or("missing shared image")?.image.clone();
            let handle = self.sharing.export(s.id, image.clone())?;
            let batch = self.ensure_batch()?;
            batch.images.push(image);
            batch.tickets.push(submit::Ticket::Shared { token: Self::token(s), id, handle }); Ok::<_, String>(())
        })();
        if let Err(e) = result { eprintln!("[hal-vulkan] share: {e}"); s.events.texture_shared(id, 0); }
    }
    fn texture_import(&mut self, s: &mut Session, id: Id, handle: u64, kind: u32) -> Option<TextureObj> {
        let image = self.sharing.import(self.dev.clone(), handle, kind).map_err(|e| eprintln!("[hal-vulkan] import: {e}")).ok()?;
        let mut desc = image.desc.clone(); desc.imported = true; desc.bytes = 0;
        if let Some(old) = self.tex.insert(s.id, id.index, Texture { gen: id.gen, image, painted: 0 }) {
            if let Some(registry) = self.sharing.registry() { registry.retire(s.id, &old.image); }
        }
        Some(desc)
    }
    fn buffer_create(&mut self, s: &mut Session, id: Id, b: &mut BufferObj) -> Result<(), String> {
        let buffer = Arc::new(Buffer::unzeroed(self.dev.clone(), b.size, compute::usage(b.kind, self.dev.compute))?); b.bytes = buffer.bytes;
        let written = if b.kind & buffer_kind::APPEND != 0 {
            self.log_append_route(&buffer);
            None
        } else {
            self.zero_owed.push((s.id, id.index));
            Some(0)
        };
        self.buf.insert(s.id, id.index, Retained { gen: id.gen, buffer, evictable: b.evictable, written });
        Ok(())
    }
    fn buffer_update_parts(&mut self, s: &mut Session, id: Id, b: &mut BufferObj, parts: BufferParts<'_>) {
        let result: Result<(), String> = (|| {
            // SAFETY (both iterators): called inside the hal_submit call that lent the parts
            if b.kind & buffer_kind::APPEND != 0 {
                let retained = self.buf.get_mut(s.id, id.index).filter(|r| r.gen == id.gen).ok_or("missing retained buffer")?;
                if !retained.buffer.across_link {
                    for (off, data) in unsafe { parts.iter() } {
                        retained.buffer.write_unflushed(off, data)?;
                    }
                    s.stats.driver_uploads += u64::from(retained.buffer.flush()?);
                    return Ok(());
                }
                let bytes = parts.total();
                if bytes == 0 { return Ok(()); }
                let slab = retained.buffer.clone();
                let batch = self.upload_batch(s)?;
                s.stats.batch_slots_made += batch.take_slot_made();
                batch.append_parts(slab, b.kind, parts)?;
                s.stats.staged_bytes += bytes;
                return Ok(());
            }
            // other kinds take one write at a time: each may replace the buffer
            for (off, data) in unsafe { parts.iter() } {
                let end = off.checked_add(data.len() as u64).filter(|&end| end <= b.size).ok_or("buffer write exceeds storage")?;
                let copy = {
                    let retained = self.buf.get_mut(s.id, id.index).filter(|r| r.gen == id.gen).ok_or("missing retained buffer")?;
                    if let Some(from) = retained.written {
                        // updates that continue from offset 0 leave nothing behind them to zero; any
                        // other, or a recorded command that reads the buffer first (it is replaced
                        // below), has the rest zeroed now
                        if off == from && Arc::strong_count(&retained.buffer) == 1 {
                            retained.written = (end < b.size).then_some(end);
                        } else {
                            retained.written = None;
                            retained.buffer.zero(from)?;
                        }
                    }
                    if Arc::strong_count(&retained.buffer) > 1 {
                        let old = retained.buffer.clone();
                        let fresh = Buffer::new(self.dev.clone(), b.size, compute::usage(b.kind, self.dev.compute))?;
                        s.stats.driver_uploads += u64::from(fresh.write(off, data)?);
                        b.bytes = fresh.bytes;
                        retained.buffer = fresh.clone();
                        (off != 0 || end != b.size).then_some((old, fresh))
                    } else {
                        s.stats.driver_uploads += u64::from(retained.buffer.write(off, data)?);
                        b.bytes = retained.buffer.bytes;
                        None
                    }
                };
                if let Some((old, fresh)) = copy {
                    let batch = self.ensure_batch()?;
                    let mut regions = Vec::with_capacity(2);
                    if off > 0 {
                        regions.push(makepad_vulkan::vk::BufferCopy { src_offset: 0, dst_offset: 0, size: off });
                    }
                    if end < b.size {
                        regions.push(makepad_vulkan::vk::BufferCopy { src_offset: end, dst_offset: end, size: b.size - end });
                    }
                    unsafe {
                        batch.dev.raw.cmd_copy_buffer(batch.cb, old.buffer, fresh.buffer, &regions);
                        batch.dev.raw.cmd_pipeline_barrier(
                            batch.cb,
                            makepad_vulkan::vk::PipelineStageFlags::TRANSFER,
                            makepad_vulkan::vk::PipelineStageFlags::ALL_COMMANDS,
                            makepad_vulkan::vk::DependencyFlags::empty(),
                            &[makepad_vulkan::vk::MemoryBarrier::default()
                                .src_access_mask(makepad_vulkan::vk::AccessFlags::TRANSFER_WRITE)
                                .dst_access_mask(
                                    makepad_vulkan::vk::AccessFlags::MEMORY_READ
                                        | makepad_vulkan::vk::AccessFlags::MEMORY_WRITE,
                                )],
                            &[],
                            &[],
                        );
                    }
                    batch.buffers.push(old);
                    batch.buffers.push(fresh);
                }
            }
            Ok(())
        })();
        if let Err(e) = result { eprintln!("[hal-vulkan] buffer update: {e}"); s.bad(); }
    }
    fn buffer_readbacks(&mut self, s: &mut Session, req: u32, ranges: &[BufferReadRange]) {
        use makepad_vulkan::vk;
        let reads_slab = ranges.iter().any(|r| self.buf.get(s.id, r.id.index).is_some_and(|b| b.gen == r.id.gen && b.staged_slab(s, r.id)));
        if !reads_slab { return self.read_compute_buffers(s, req, ranges); }
        if let Some(batch) = &mut self.batch { batch.flush_appends(); }
        self.read_compute_buffers(s, req, ranges);
        // The readback copies on the queue. A subsequent append may reuse the range before
        // its lease arrives, so order the copy's read before any later transfer write.
        if let Some(batch) = &self.batch { unsafe {
            batch.dev.raw.cmd_pipeline_barrier(batch.cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(), &[], &[], &[]);
        } }
    }
    fn buffer_destroy(&mut self, sid: u32, id: Id) { if self.buf.get(sid, id.index).is_some_and(|b| b.gen <= id.gen) { self.buf.remove(sid, id.index); } }
    fn buffer_evictable(&mut self, sid: u32, id: Id) { if let Some(b) = self.buf.get_mut(sid, id.index).filter(|b| b.gen == id.gen) { b.evictable = true; } }
    fn buffer_copy(&mut self, s: &mut Session, src: Id, dst: Id, src_off: u64, dst_off: u64, len: u64) {
        use makepad_vulkan::vk;
        if len == 0 { return; }
        self.pay_zeroes();
        let Some(sb) = self.buf.get(s.id, src.index).filter(|b| b.gen == src.gen).map(|b| b.buffer.clone()) else { s.bad(); return };
        let Some(db) = self.buf.get(s.id, dst.index).filter(|b| b.gen == dst.gen).map(|b| b.buffer.clone()) else { s.bad(); return };
        if src_off.checked_add(len).is_none_or(|e| e > sb.size) || dst_off.checked_add(len).is_none_or(|e| e > db.size) { s.bad(); return; }
        let Ok(batch) = self.upload_batch(s) else { s.bad(); return };
        let region = vk::BufferCopy { src_offset: src_off, dst_offset: dst_off, size: len };
        unsafe {
            batch.dev.raw.cmd_copy_buffer(batch.cb, sb.buffer, db.buffer, &[region]);
            batch.dev.raw.cmd_pipeline_barrier(batch.cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(), &[vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)], &[], &[]);
        }
        batch.buffers.push(sb);
        batch.buffers.push(db);
    }
    fn buffer_clear(&mut self, s: &mut Session, id: Id, offset: u64, len: u64) {
        use makepad_vulkan::vk;
        if len == 0 { return; }
        self.pay_zeroes();
        let Some(db) = self.buf.get(s.id, id.index).filter(|b| b.gen == id.gen).map(|b| b.buffer.clone()) else { s.bad(); return };
        if offset.checked_add(len).is_none_or(|e| e > db.size) { s.bad(); return; }
        if offset % 4 == 0 && len % 4 == 0 {
            let Ok(batch) = self.upload_batch(s) else { s.bad(); return };
            unsafe {
                batch.dev.raw.cmd_fill_buffer(batch.cb, db.buffer, offset, len, 0);
                batch.dev.raw.cmd_pipeline_barrier(batch.cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::DependencyFlags::empty(), &[vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)], &[], &[]);
            }
            batch.buffers.push(db);
        } else {
            let zeros = vec![0u8; len.min(65536) as usize];
            let mut at = 0u64;
            while at < len {
                let n = (len - at).min(zeros.len() as u64) as usize;
                if db.write(offset + at, &zeros[..n]).is_err() { s.bad(); return; }
                at += n as u64;
            }
        }
    }
    fn texture_copy(&mut self, s: &mut Session, src: Id, dst: Id, p: &TextureCopyParams) {
        use makepad_vulkan::vk;
        if p.extent[0] == 0 || p.extent[1] == 0 { return; }
        let (Some(si), Some(di)) = (self.resolve(s, src), self.resolve(s, dst)) else { s.bad(); return };
        if format::linear(si.desc.format) != format::linear(di.desc.format) || p.src_mip >= si.desc.mips || p.dst_mip >= di.desc.mips
            || p.src_layer >= si.desc.depth || p.dst_layer >= di.desc.depth { s.bad(); return; }
        let Ok(batch) = self.upload_batch(s) else { s.bad(); return };
        si.transition(batch.cb, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        di.transition(batch.cb, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let region = vk::ImageCopy {
            src_subresource: vk::ImageSubresourceLayers { aspect_mask: si.aspect, mip_level: p.src_mip, base_array_layer: p.src_layer, layer_count: 1 },
            src_offset: vk::Offset3D { x: p.src_origin[0] as i32, y: p.src_origin[1] as i32, z: 0 },
            dst_subresource: vk::ImageSubresourceLayers { aspect_mask: di.aspect, mip_level: p.dst_mip, base_array_layer: p.dst_layer, layer_count: 1 },
            dst_offset: vk::Offset3D { x: p.dst_origin[0] as i32, y: p.dst_origin[1] as i32, z: 0 },
            extent: vk::Extent3D { width: p.extent[0], height: p.extent[1], depth: 1 },
        };
        unsafe {
            batch.dev.raw.cmd_copy_image(batch.cb, si.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, di.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);
        }
        si.transition(batch.cb, si.sampled_layout());
        di.transition(batch.cb, di.sampled_layout());
        batch.images.push(si);
        batch.images.push(di);
    }
    fn texture_generate_mips(&mut self, s: &mut Session, id: Id) {
        let Some(img) = self.resolve(s, id) else { s.bad(); return };
        if !img.desc.can_generate_mips() { return; }
        if self.upload_batch(s).is_err() { s.bad(); return; }
        let mut batch = self.batch.take().unwrap();
        for layer in 0..img.desc.depth {
            self.generate_mips(&img, layer, &mut batch);
        }
        img.transition(batch.cb, img.sampled_layout());
        batch.images.push(img);
        self.batch = Some(batch);
    }
    fn pipeline_create(&mut self, s: &mut Session, id: Id, dialect: u32, blob: &PipelineBlob, _: Attr) -> PipeStatus {
        if dialect != self::dialect::SPIRV { return PipeStatus::Failed("Vulkan takes binary SPIR-V".into()); }
        if blob.desc.compute.len != 0 { return self.create_compute(s, id, blob); }
        let code = match crate::spirv::SpirvPipeline::decode(blob.code) { Ok(c) => c, Err(e) => return PipeStatus::Failed(e) };
        if let Err(failure) = exec::check_sampled_shapes(&self.info, code.textures.iter().copied()) {
            return failure;
        }
        let mut key = blob.code.to_vec();
        key.extend_from_slice(crate::compute::bytes(blob.raw, blob.desc.storage_buffers).unwrap_or_default());
        key.extend_from_slice(crate::compute::bytes(blob.raw, blob.desc.render_state).unwrap_or_default());
        key.extend_from_slice(&(blob.bindings.len() as u64).to_le_bytes());
        key.extend_from_slice(&(blob.vertex_layout.len() as u64).to_le_bytes());
        for v in blob.bindings.iter().chain(blob.vertex_layout.iter()).copied().chain([blob.desc.blend, blob.desc.instance_stride, blob.desc.outputs]) { key.extend_from_slice(&v.to_le_bytes()); }
        for f in blob.desc.color_formats { key.extend_from_slice(&f.to_le_bytes()); }
        let state = match self.programs.get(&key).and_then(Weak::upgrade) {
            Some(state) => state,
            None => {
                let stride = blob.vertex_layout.first().copied().unwrap_or(0);
                let state = State::new(Arc::new(pipeline::Source { desc: blob.desc, render_state: blob.render_state, name: s.string(blob.desc.name).unwrap_or("unnamed").to_owned(), code, bindings: blob.bindings.clone(), storage: crate::compute::records(blob.raw, blob.desc.storage_buffers).unwrap_or_default(), stride, key: key.clone() }));
                // registered before the compile is queued, so its answer cannot be missed
                state.wait(s.id);
                self.compile(&state);
                self.programs.insert(key, Arc::downgrade(&state)); state
            }
        };
        state.wait(s.id);
        self.pipe.insert(s.id, id.index, Pipe { gen: id.gen, state, epoch: 0, announced: false, desc: blob.desc, layouts: Vec::new(), failures_seen: 0 }); PipeStatus::Pending
    }
    fn pipeline_wanted_in(&mut self, s: &mut Session, id: Id, layout: u32, desc: &PipelineLayout) -> bool {
        let mut physical = *desc;
        if physical.colors[0] == format::WINDOW_TARGET {
            physical.colors[0] = match s.windows.get(s.id, desc.window).ok().and_then(|w| w.val.embedded) {
                Some(em) => s.textures.get(s.id, em.tex).map_or(format::BGRA8, |t| t.val.format),
                None => { let (sid, window) = self.window_key(s.id, desc.window); self.windows.source.window_format(sid, window) }
            };
        }
        physical.window = Id::NONE;
        physical.samples = match desc.samples {
            n @ (2 | 4 | 8) if self.dev.msaa & u32::from(n) != 0 => n,
            _ => 1,
        };
        physical.views = if desc.views >= 2 { 2 } else { 1 };
        let Some(pipe) = self.pipe.get_mut(s.id, id.index).filter(|p| p.gen == id.gen) else { return false };
        if !pipe.layouts.iter().any(|(i, _)| *i == layout) { pipe.layouts.push((layout, physical)); }
        let failures = device::lock(&pipe.state.layout_failures);
        if let Some((_, log)) = failures.iter().find(|(l, _)| *l == physical) {
            s.events.pipeline_layout_failed(id, layout, log.as_bytes());
            true
        } else {
            // Vulkan builds a new draw state synchronously at its first use. A later
            // refusal revokes this layout acknowledgement through the same logical id.
            false
        }
    }
    fn pipeline_destroy(&mut self, sid: u32, id: Id) -> bool {
        if self.compute.get(sid, id.index).is_some_and(|p| p.gen <= id.gen) { return self.compute.remove(sid, id.index).is_some_and(|p| !p.announced); }
        if self.pipe.get(sid, id.index).is_some_and(|p| p.gen <= id.gen) { return self.pipe.remove(sid, id.index).is_some_and(|p| !p.announced); } false
    }
    fn frame(&mut self, s: &mut Session, sid: u32, target: Id, kind: u32, packet: u32, view: &CmdView, now: u64) -> Option<exec::SubmittedFrame> {
        #[cfg(target_os = "android")]
        if kind & !target::FLAGS == target::WINDOW && kind & (target::PICK | target::BADGES | target::REPLAY) == 0 {
            self.media.native_frame(s, target, packet, view);
            match self.native_layers.prepare(&self.dev, s, target, packet, view) {
                Ok(native_layer::Plan::Ready(frame)) => self.native_layers.frame = Some(frame),
                Ok(native_layer::Plan::Plain) => {},
                Ok(native_layer::Plan::Busy) => {
                    if let Some(frame) = KeptFrame::keep(view, packet) {
                        if let Some(packet) = view.frames.get(packet as usize) {
                            s.frame = s.frame.max(packet.frame);
                        }
                        if let Some((_, previous)) = self.native_layers.pending.insert((sid, target), (kind, frame)) {
                            let frame = previous.view().frames[0].frame;
                            s.events.frame_done(target, frame, 0, 0, 0.0, 0.0);
                        }
                        return Some(exec::SubmittedFrame { deps: Vec::new(), window: false });
                    }
                    return None;
                }
                Err(e) => { eprintln!("[hal-android-layer] {e}"); s.bad(); return None; }
            }
            if let Some((_, previous)) = self.native_layers.pending.remove(&(sid, target)) {
                s.events.frame_done(target, previous.view().frames[0].frame, 0, 0, 0.0, 0.0);
            }
        }
        #[cfg(target_os = "linux")]
        {
            let mut native = std::mem::take(&mut self.native_apps);
            native.begin(self, s);
            self.native_apps = native;
        }
        let result = self.encode_frame(s, sid, target, kind, packet, view, now);
        #[cfg(target_os = "linux")]
        if let Some(packet) = view.frames.get(packet as usize) {
            self.native_apps.end(sid, target, packet.frame, result.as_ref().is_some_and(|r| r.window ||
                crate::hosted_native::bridge_enabled() && kind & !crate::target::FLAGS == crate::target::WINDOW));
        }
        result
    }
    fn snapshot(&mut self, s: &mut Session, window: Id, req: u32) {
        let image = self.window_image_for(s.id, s, window);
        let rect = self.window_rect(s.id, window, image.as_ref());
        self.read(s, image, req, rect);
    }
    fn window_copy(&mut self, s: &mut Session, window: Id, texture: Id, req: u32) { self.copy_window(s, window, texture, req); }
    #[cfg(target_os = "android")]
    fn xr_layers(&mut self, sid: u32, id: Id, layers: crate::xr_layers::Layers) {
        self.xr_layers.entry((sid, id)).or_default().pending = Some(layers);
    }

    fn window_closed(&mut self, sid: u32, id: Id) {
        #[cfg(target_os = "android")]
        self.xr_layers.remove(&(sid, id));
        self.spares.forget(Batch::affinity_of(sid, id));
        #[cfg(target_os = "android")]
        self.native_layers.close_window(sid, id);
        #[cfg(target_os = "linux")]
        self.capture_pool.remove(&(sid, id));
        self.win.remove(sid, id.index); self.damage_base.remove(&(sid, id.index)); self.hosted_sizes.remove(&(sid, id.index));
        self.scanout_images.remove(&(sid, id));
        self.direct.close_window((sid, id.index));
        if sid == HOST { self.badged.remove(&id.index); }
        self.windows.remove((sid, id), self.queue.as_ref().unwrap());
    }
    fn window_lent(&mut self, sid: u32, id: Id, host: Id, attach: bool) {
        #[cfg(target_os = "linux")]
        if let Some(shell) = self.shell { shell.lend(host, if attach { sid } else { HOST }, if attach { id } else { host }); }
        #[cfg(target_os = "android")]
        if let Some(shell) = &mut self.shell { shell.lent(sid, id, host, attach); }
        if attach { self.aliases.insert((sid, id), host); } else {
            self.aliases.remove(&(sid, id));
            self.spares.forget(Batch::affinity_of(sid, id));
        }
    }
}

fn window_row(id: Id, image: &Image, now: u64, frame: u64) -> LedgerEntry {
    LedgerEntry { kind: Kind::Window, detail: "window surface", index: id.index, gen: id.gen, bytes: image.bytes,
        format: image.desc.format, width: image.desc.w, height: image.desc.h, mips: 1, attr: Attr::default(),
        created_ns: now, created_frame: frame, last_used_frame: frame, last_used_ns: now, objects: 1, note: "" }
}
