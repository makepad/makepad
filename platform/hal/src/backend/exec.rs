//! The command executor every backend shares: it validates a command against the session
//! tables, keeps the tables and the ledger, answers the commands that need no GPU, and hands
//! what needs a device to the backend's [`Gpu`] hooks. The headless backend implements the hooks
//! without a device; the Metal backend implements them with one.

use crate::buffers::{pack_domains, read_items, read_rects, read_strs, CmdView, PipelineBlob};
use crate::cmds::{HalCmd, PipelineLayout};
use crate::ledger::{Kind, LedgerEntry};
use crate::session::*;
use crate::types::*;

/// How a pipeline create ended, or that it will end later (the backend then pushes
/// `PipelineReady` / `PipelineFailed` itself).
pub enum PipeStatus {
    Ready,
    Failed(String),
    /// A reflected resource requirement rules out every pass layout on this device.
    Unsupported(&'static str),
    Pending,
}

#[cfg(any(windows, all(target_os = "linux", not(makepad_os)), target_os = "android", test))]
pub(crate) fn check_sampled_shapes(info: &HalInfo, mut shapes: impl Iterator<Item = u32>) -> Result<(), PipeStatus> {
    if let Err(reason) = info.sampled_volume_support() {
        if shapes.any(|shape| shape == TEXTURE_SHAPE_3D) { return Err(PipeStatus::Unsupported(reason)); }
    }
    Ok(())
}

pub struct SubmittedFrame {
    pub deps: Vec<LentRef>,
    /// A window pass was encoded, rather than skipped for a missing drawable.
    pub window: bool,
}

/// The picture under the pointer of a drag out of the app (`DragStart`).
#[derive(Clone, Debug, PartialEq)]
pub struct DragImage {
    pub w: u32,
    pub h: u32,
    /// `w` x `h` RGBA8 rows, top row first.
    pub rgba: Vec<u8>,
}

/// The largest cursor plane picture a side, in pixels (`HalCmd::CursorImage`).
pub const CURSOR_IMAGE_MAX: u32 = 256;

/// What the executor hands to the backend's window system. A backend without one (headless,
/// offscreen windows) takes none of these ([`Gpu::os`] answers false) and the executor answers
/// what it can itself: geometry events, an immediate `Closed`, empty dialog results.
#[derive(Clone, Debug)]
pub enum OsCmd {
    WindowCreate { id: Id, kind: u32, parent: Id, geom: [f32; 4] },
    WindowClose { id: Id },
    WindowGeom { id: Id, geom: [f32; 4] },
    WindowState { id: Id, state: u32 },
    WindowTitle { id: Id, title: String },
    WindowVisuals { id: Id, visuals: u32, params: [f32; 4] },
    WindowTopmost { id: Id, on: bool },
    WindowButtons { id: Id, show: bool },
    WindowButtonsCenter { id: Id, y_center: f32 },
    WindowDpiOverride { id: Id, dpi_override: Option<f64> },
    ChromelessWhenMax { id: Id, on: bool },
    /// The caption app window `id` draws itself (`HalCmd::WindowCaption`): its buttons are the
    /// app's, not the window system's resize band.
    #[cfg(windows)]
    WindowCaption { id: Id, caption: crate::AppCaption },
    Cursor { id: Id, cursor: u32 },
    /// `HalCmd::CursorImage`: the cursor plane's picture, a live colour texture of the session
    /// of at most [`CURSOR_IMAGE_MAX`] pixels a side (NONE: no picture).
    CursorImage { id: Id, texture: Id, hotspot: [f32; 2] },
    /// `HalCmd::CursorMove`.
    CursorMove { id: Id, pos: [f32; 2], visible: bool },
    PointerLock { id: Id, mode: u32 },
    ShowInDock { on: bool },
    #[cfg(target_os = "macos")]
    AppBadge { label: Option<String> },
    #[cfg(target_os = "macos")]
    RequestAttention,
    ActivateApp,
    /// `HalCmd::ActivateWindow`; `token` passed [`activation_token`].
    ActivateWindow { id: Id, token: Option<String> },
    ImeShow { id: Id, area: [f32; 4], config: u32 },
    ImeHide { id: Id },
    ImeSync { id: Id, selection: [u32; 2], composition: [u32; 2], text: String },
    /// The flavours a copy writes (`clipboard::ClipboardData`: text, HTML, Markdown).
    ClipSet { data: crate::clipboard::ClipboardData },
    ClipRead { req: u64, primary: bool },
    SelectionSet { text: String },
    /// `items`: (`input::drag_item` kind, string); `image`: an RGBA8 drag image.
    DragStart { id: Id, items: Vec<(u32, String)>, image: Option<DragImage> },
    MenuSet { items: Vec<(MenuItem, String)> },
    /// Create or update tray `tray`: `alpha` is `w * h` bytes, `items` its menu.
    /// `flags`: `tray_flags`.
    TraySet { tray: u64, w: u32, h: u32, flags: u32, alpha: Vec<u8>, tooltip: String, items: Vec<(MenuItem, String)> },
    TrayRemove { tray: u64 },
    NotifyPost { id: u64, title: String, body: String },
    NotifyRemove { id: u64 },
    /// Size dropdown `id` to `w` x `h` points and show it at tray `tray`'s icon.
    WindowAtTray { id: Id, tray: u64, w: f32, h: f32 },
    WindowAtCorner { id: Id, corner: u32, w: f32, h: f32, margin: f32 },
    /// The eyes the XR window's next frame shows with (`HalCmd::XrFrameEyes`).
    XrFrameEyes { id: Id, eyes: [crate::XrEye; 2], focus_m: f32 },
    /// `HalCmd::XrPoseLead`.
    XrPoseLead { id: Id, lead_ns: u64 },
    /// `HalCmd::XrRefreshRate`.
    XrRefreshRate { id: Id, millihertz: u32 },
    /// `HalCmd::XrHaptic`.
    XrHaptic { id: Id, hand: u32, amplitude: f32, duration_us: u32 },
    FileDialog { req: u32, kind: u32, title: String, location: String, filename: String, filters: Vec<String> },
    /// A parentless session's application message for the WM hosting its windows.
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    HostMessage { message: Vec<u8> },
    PrintPdf { req: u32, title: String, pdf: std::sync::Arc<[u8]> },
    ShareText { text: String },
    ClipboardActions { id: Id, show: bool, area: [f32; 4], selection: bool },
    AppIcon { w: u32, h: u32, rgba: Vec<u8> },
    /// `HalCmd::DragReply`.
    DragReply { id: Id, to: u32, answer: u32, fullscreen: bool },
    FrameRequest { id: Id },
    MobileUi { op: u32, value: u32 },
    NativeAppearance { value: u32 },
    BackUnhandled { hint: String },
    SelectionHandles { id: Id, op: u32, start: [f32; 2], end: [f32; 2] },
    #[cfg(target_os = "linux")]
    DirectDisplay { req: u64, command: crate::direct::DisplayCommand },
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    DirectPointerSpeed { touchpad: bool, hundredths: u32 },
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    DirectNaturalScroll { touchpad: bool, on: bool },
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    DirectTapToClick { on: bool },
}

/// A window position the window system was to choose (NaN) is the origin where nothing places windows
/// (offscreen backends, embedded child windows): the app hears real coordinates.
fn unplaced_at_origin(mut geom: [f32; 4]) -> [f32; 4] {
    for v in &mut geom[..2] {
        if v.is_nan() {
            *v = 0.0;
        }
    }
    geom
}

/// What the executor needs a device for. Every hook runs inside `hal_submit` with the state lock
/// held, so it must not wait for the GPU. Borrowed slices are valid for the call only.
pub trait Gpu {
    fn xr_layers(&mut self, _sid: u32, _id: Id, _layers: crate::xr_layers::Layers) {}

    /// Capture previous semantic values before applying an update. No OS calls under this lock.
    fn a11y_prepare(&mut self, _window: u64, _update: &makepad_a11y::TreeUpdate) {}
    /// Semantic changes for this backend's accessibility adapter.
    fn a11y_notify(&mut self, _window: u64, _notifications: &[makepad_a11y::Notification]) {
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        super::linux::atspi::notify(_window, _notifications);
    }
    /// Host-owned native layers may allocate texture aliases through the world.
    fn native_layer(&mut self, _world: &mut World, _sid: u32, _c: &HalCmd) -> bool { false }
    /// Native device totals when available; otherwise admission uses the session ledgers.
    fn gpu_budget(&self) -> Option<(u64, u64)> { None }
    /// A texture's create failed with `error`. True when the backend keeps it waiting for room
    /// (the device was out of memory: `gpu_pressure`) and tells its app later; false sends
    /// `TextureEvicted` now.
    fn texture_starved(&mut self, _sid: u32, _id: Id, _t: &TextureObj, _error: &str) -> bool { false }
    /// A texture was validated; the hook creates its storage and may refine `t.bytes` to what the
    /// device really holds. `Err` refuses the create (counted as a bad argument).
    fn texture_create(&mut self, s: &mut Session, id: Id, t: &mut TextureObj) -> Result<(), String>;
    /// `data` is tightly packed rows of `rect` at `mip` / `layer`; already bounds-checked.
    #[allow(clippy::too_many_arguments)]
    fn texture_update(&mut self, s: &mut Session, id: Id, t: &TextureObj, mip: u16, rect: [u32; 4], layer: u32, data: &[u8]);
    fn texture_update_stencil(&mut self, s: &mut Session, _id: Id, _mip: u16, _rect: [u32; 4], _layer: u32, _data: &[u8]) { s.bad(); }

    /// Maximum spatial dimension for this sampled volume format on the current device.
    fn volume_limit(&self, _format: u32) -> u32 { 0 }
    /// Stages one validated, tightly packed volume region during submit.
    fn texture_update_3d(&mut self, _s: &mut Session, _id: Id, _t: &TextureObj,
        _origin: [u32; 3], _extent: [u32; 3], _data: &[u8]) -> Result<(), String> {
        Err("this backend cannot upload a sampled 3D texture".into())
    }
    fn texture_destroy(&mut self, sid: u32, id: Id);
    /// Answers with a `Readback` event (now or when the GPU is done).
    fn texture_readback(&mut self, s: &mut Session, id: Id, req: u32, rect: [u32; 4]);
    fn texture_share(&mut self, s: &mut Session, id: Id);
    /// The object an imported handle stands for, `None` when it cannot be imported.
    fn texture_import(&mut self, s: &mut Session, id: Id, handle: u64, kind: u32) -> Option<TextureObj>;
    /// The object a GL texture name of the GLES backend's share group stands for (`TextureAdoptGl`,
    /// validated); `None` on every other backend: GL interop is not available there.
    #[allow(clippy::too_many_arguments)]
    fn texture_adopt_gl(&mut self, _s: &mut Session, _id: Id, _name: u32, _format: u32, _w: u32, _h: u32, _owned: bool) -> Option<TextureObj> {
        None
    }
    /// A fence of the app's GL context the following frames wait for (the GLES backend only).
    fn gl_fence(&mut self, s: &mut Session, _sync: u64) {
        s.bad();
    }
    /// A new buffer. A storage buffer reads as zero wherever nothing has written it, on every
    /// backend with compute (`info_flags::COMPUTE`): Metal's new buffers are cleared, Vulkan's
    /// are zeroed before the next submission, D3D11's are cleared on the GPU.
    fn buffer_create(&mut self, s: &mut Session, id: Id, b: &mut BufferObj) -> Result<(), String>;
    /// Writes `parts` into the buffer in order, as one `buffer_update` each would. The decoder
    /// gives only parts inside the buffer, at least one (`BufferUpdate` is a one-part call).
    fn buffer_update_parts(&mut self, s: &mut Session, id: Id, b: &mut BufferObj, parts: BufferParts<'_>);
    fn buffer_destroy(&mut self, sid: u32, id: Id);
    fn buffer_readbacks(&mut self, s: &mut Session, req: u32, _ranges: &[BufferReadRange]) {
        s.events.buffer_leases(req, readback::NO_RASTER, Vec::new());
    }
    fn buffer_evictable(&mut self, sid: u32, id: Id);
    /// GPU-to-GPU buffer copy (validated bounds).
    fn buffer_copy(&mut self, _s: &mut Session, _src: Id, _dst: Id, _src_off: u64, _dst_off: u64, _len: u64) {}
    /// GPU buffer zero-fill (validated bounds).
    fn buffer_clear(&mut self, _s: &mut Session, _id: Id, _off: u64, _len: u64) {}
    /// GPU texture-to-texture subregion copy (validated dimensions/mips/layers).
    fn texture_copy(&mut self, _s: &mut Session, _src: Id, _dst: Id, _params: &TextureCopyParams) {}
    /// GPU mipmap chain generation from level 0.
    fn texture_generate_mips(&mut self, _s: &mut Session, _id: Id) {}
    fn pipeline_create(&mut self, s: &mut Session, id: Id, dialect: u32, blob: &PipelineBlob, attr: Attr) -> PipeStatus;
    /// Whether the pipeline was still compiling (it no longer counts as pending).
    fn pipeline_destroy(&mut self, sid: u32, id: Id) -> bool;
    /// A frame draws the pipeline while it compiles: a backend with a compile queue starts it
    /// ahead of the pipelines no frame draws.
    fn pipeline_wanted(&mut self, _sid: u32, _id: Id) {}
    /// True when the backend handles the layout acknowledgement. With no separate state to
    /// build, the executor acknowledges the layout as soon as the pipeline has been wanted.
    fn pipeline_wanted_in(&mut self, _s: &mut Session, _id: Id, _layout: u32, _desc: &PipelineLayout) -> bool { false }
    /// Executes one frame packet for a live target and answers `FrameDone`. `None` = the packet
    /// was malformed (no `FrameDone`); otherwise the surfaces lent by other sessions that the
    /// frame sampled and whether it encoded a window pass (see [`lent_state`]).
    #[allow(clippy::too_many_arguments)]
    fn frame(&mut self, s: &mut Session, sid: u32, target: Id, kind: u32, packet: u32, view: &CmdView, now: u64) -> Option<SubmittedFrame>;
    /// True when a frame is finished as `frame` returns (no GPU to wait for): the executor then
    /// reports it through `World::frame_done`. Backends with a GPU report from their completion
    /// handler through the same call.
    fn completes_inline(&self) -> bool {
        false
    }
    /// Frame capture ([`crate::framecap`]): a copy of the texture's storage as everything submitted
    /// so far leaves it, before the frame that follows. Every mip level of every layer, tightly
    /// packed rows (whole 4x4 blocks for block formats), level-major then layer. `done` runs once
    /// the GPU has it (on any thread); `None`: no storage yet, or this backend cannot read it.
    /// Never waits for the GPU.
    fn capture_texture(&mut self, _s: &mut Session, _id: Id, done: Box<dyn FnOnce(Option<Vec<u8>>) + Send>) {
        done(None)
    }
    /// Frame capture: the buffer's bytes as the next frame reads them (`None`: no storage, or this
    /// backend cannot read it).
    fn capture_buffer(&mut self, _sid: u32, _id: Id) -> Option<Vec<u8>> {
        None
    }
    /// Snapshots the buffer at the packet boundary. A backend with queued GPU uploads
    /// delivers its snapshot after the copy completes.
    fn capture_buffer_async(&mut self, s: &mut Session, id: Id, done: Box<dyn FnOnce(Option<Vec<u8>>) + Send>) {
        done(self.capture_buffer(s.id, id))
    }
    fn window_copy(&mut self, s: &mut Session, _window: Id, _texture: Id, req: u32) {
        s.events.readback(req, readback::NO_RASTER, [0; 4], None);
    }
    fn snapshot(&mut self, s: &mut Session, window: Id, req: u32);
    fn window_closed(&mut self, sid: u32, id: Id);
    /// Attach/detach the session's alias of a permanent host window. The physical window,
    /// swapchain and last presented image stay with the host.
    fn window_lent(&mut self, _sid: u32, _id: Id, _host: Id, _attach: bool) {}
    /// Configure the separate host surface; `None` restores the last base image
    /// immediately, including when the borrower has stopped producing frames.
    /// `layer`: the window layer's texture of session 0 (NONE: an opaque panel at `rect`).
    fn window_overlay(&mut self, _s: &mut Session, _id: Id, _rect: Option<[f32; 4]>, _layer: Id, _now: u64) {}
    /// The backend composes session 0's opaque panels (`window_overlay` without a layer texture)
    /// over a lent window itself. Otherwise the executor composes them through the window's
    /// layer (`badge_layer`, see [`sync_layer`]): the panel's frames are layer frames
    /// (`target::BADGES | target::OVERLAY`) and the borrower's frames stay in the retained image.
    /// A backend with neither has no panels: the borrower keeps the window and its input.
    fn overlays(&self) -> bool { false }
    /// The backend composes session 0's window layers (`window_overlay` with a layer texture)
    /// itself. Otherwise the executor composes them as it does panels, through the window's
    /// badge layer, and before each of session 0's frames of the window after a new borrower
    /// frame has the backend copy that frame into the layer's texture (`layer_copy`).
    fn layers(&self) -> bool { false }
    /// A composed window layer's texture `layer` (session 0's) takes the newest frame the
    /// borrower of session 0's window `window` drew (its retained image under the badge layer,
    /// or the frame that went to the window system before the layer came on), over the area both
    /// have; the rest keeps what it had. Recorded ahead of session 0's next frame, which samples it.
    /// False: that frame is still with the window system, which gives it back within a frame of
    /// its own; the executor asks again before session 0's next frame.
    fn layer_copy(&mut self, _s: &mut Session, _window: Id, _layer: Id, _now: u64) -> bool { true }
    /// Mobile shells lend their permanent host window even without an explicit adopt flag.
    fn auto_adopt(&self) -> bool { false }
    /// The backend composes session 0's badge layers (`target::BADGES`) into the frames its
    /// windows present.
    fn badges(&self) -> bool { false }
    /// Session 0's window `window` has a badge layer (`on`) or no longer has one. While it has,
    /// every frame of the window (session 0's, or a borrower's through its alias) renders into
    /// the window's retained image and is not presented by `frame`: the executor follows it with
    /// the layer's frame (`target::BADGES | target::REPLAY`), which copies that image into the
    /// window's output, draws the layer over it there and presents the output. A BADGES frame
    /// without REPLAY is the layer's new frame (answered with `FrameDone`); with REPLAY it is
    /// not answered. The retained image never holds the layer, so it is never drawn twice.
    /// A layer is only ever composed over the window's newest frame: while the retained image
    /// holds an older one (the newest went straight to the window system), a layer frame shows
    /// nothing new and waits for the app's next frame (`sync_layer` asks for one).
    fn badge_layer(&mut self, _window: Id, _on: bool) {}
    /// A command for the window system, validated against the tables. True when the backend's
    /// window system took it and reports the outcome itself (events from the OS).
    fn os(&mut self, _sid: u32, _cmd: OsCmd) -> bool {
        false
    }
    /// A session without a parent sends its window host a message; false when this backend's window system is no host.
    fn host_message(&mut self, _sid: u32, _message: &[u8]) -> bool { false }
    /// A media command (video playback, native views, audio, MIDI, camera, game input, location,
    /// permissions). False when the backend has no media: the executor then answers with the
    /// failure the command's event table gives ([`media_unavailable`]).
    fn media(&mut self, _s: &mut Session, _c: &HalCmd) -> bool {
        false
    }
}

/// What a texture id a draw samples stands for.
pub enum LentState {
    /// the session's own texture (or none)
    Own,
    /// a surface lent by another session (an embedded window of a child)
    Lent(LentRef),
    /// a lent id whose surface is gone (its session ended or was relaunched): never sampled
    Dead,
}

/// Resolves a texture id of a draw: ids from [`LENT_BASE`] on are the HAL's own aliases of other
/// sessions' surfaces.
/// A pass larger than one of its attachments (`size` vs the attachments' common `fits`): it is
/// drawn into the attachments' common area (render area and scissors clamp to it; the viewport
/// keeps the pass's mapping), as Metal does, never dropped -- a dropped pass drew nothing every
/// frame (a target sized a pixel under its pass at a fractional scale). Counted, and logged once
/// per target: a pass is sized as its target (`Cx::pass_pixel_size`), so this is a caller's bug.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn clamped_pass(s: &mut Session, target: Id, size: [u32; 2], fits: [u32; 2], dpi: f32) {
    s.stats.clamped_passes += 1;
    if s.clamped_pass_targets.contains(&target) { return; }
    s.clamped_pass_targets.push(target);
    eprintln!("[hal] pass {size:?} at dpi {dpi} is larger than its attachments {fits:?} (target {target:?}); drawn clipped to them");
}

/// Whether a pass's depth must be stored: what the pass says (`Pass::store`), or by the rule
/// something can read it later. A depth texture that is not sampled (no `usage::SAMPLED`), that
/// this pass clears (or does not care about) rather than loads, and that no later pass of the
/// submit loads, is read by nobody: it stays in tile memory (store DontCare), the w x h x 4 bytes
/// are never written out.
#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
pub fn depth_kept(s: &Session, sid: u32, pass: &Pass, view: &CmdView, depth: Id) -> bool {
    match pass.store[4] {
        pass_store::STORE => return true,
        pass_store::DONT_CARE => return false,
        _ => {}
    }
    let sampled = s.textures.get(sid, depth).map_or(true, |e| e.val.usage & usage::SAMPLED != 0);
    if sampled || pass.load[4] == pass_load::LOAD {
        return true;
    }
    let at = view.passes.iter().position(|p| std::ptr::eq(p, pass)).unwrap_or(0);
    view.passes[at + 1..].iter().any(|p| p.depth == depth && p.load[4] == pass_load::LOAD)
}

/// Whether colour attachment `slot` of a pass (loaded with `load`) is stored at its end: what the
/// pass says (`Pass::store`), else unless it was not loaded (`pass_load::DONT_CARE`, a scratch
/// target the pass draws whole). Attachments past the fourth follow the rule. (Metal and the
/// MakepadOS backends use it; Vulkan and GL store every colour attachment.)
#[cfg(any(target_vendor = "apple", makepad_os, all(test, any(target_os = "linux", target_os = "android"))))]
pub fn color_kept(pass: &Pass, slot: usize, load: u8) -> bool {
    match pass.store.get(slot).copied().filter(|_| slot < 4) {
        Some(pass_store::STORE) => true,
        Some(pass_store::DONT_CARE) => false,
        _ => load != pass_load::DONT_CARE,
    }
}

/// Whether an MSAA pass's multisampled images ([`Pass::samples`]) must hold its samples past its
/// end: the pass loads an attachment (it continues what they hold), or a later MSAA pass of the
/// submit loads one of its attachments (it continues them). Otherwise they live for the pass
/// alone: transient, never stored (on a tile GPU they stay in tile memory unless the pass's
/// geometry makes it spill them, so their storage is one a mid-pass flush can write), and
/// its end resolves them. A backend that cuts the pass into several render passes (a split
/// frame of the GPU profiler) keeps them too.
#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
pub fn twins_kept(pass: &Pass, view: &CmdView) -> bool {
    /// A pass's colour attachments: its colour targets, or (none named) the window's own in slot 0.
    fn colours(slots: &[ColorSlot; MAX_COLOR_ATTACHMENTS]) -> impl Iterator<Item = &ColorSlot> + '_ {
        let window = slots.iter().all(|c| c.id.is_none());
        slots.iter().enumerate().filter(move |(i, c)| !c.id.is_none() || (window && *i == 0)).map(|(_, c)| c)
    }
    let loads = |p: &Pass, of: &Pass| {
        let (slots, of_slots) = (crate::buffers::pass_colors(view.arena, p), crate::buffers::pass_colors(view.arena, of));
        colours(&slots).any(|c| c.load == pass_load::LOAD && colours(&of_slots).any(|o| o.id == c.id))
            || (p.load[4] == pass_load::LOAD && !p.depth.is_none() && p.depth == of.depth)
    };
    if pass.store_samples == 1 || loads(pass, pass) {
        return true;
    }
    let at = view.passes.iter().position(|p| std::ptr::eq(p, pass)).unwrap_or(0);
    view.passes[at + 1..].iter().any(|p| p.samples > 1 && loads(p, pass))
}

/// The part of the batch's uniform stream owned by this packet.
pub fn packet_uniforms<'a>(view: &CmdView<'a>, packet: &FramePacket) -> Option<&'a [u8]> {
    let start = packet.uniforms.off as usize;
    view.uniforms.get(start..start.checked_add(packet.uniforms.len as usize)?)
}

pub fn uniform_slice(stream: &[u8], r: Range, align: u32) -> Option<&[u8]> {
    if r.is_empty() { return Some(&[]); }
    if r.off.checked_rem(align)? != 0 { return None; }
    let start = r.off as usize;
    stream.get(start..start.checked_add(r.len as usize)?)
}

/// One view of a pass ([`Pass::view_rects`]): where it draws (x, y, w, h in target pixels) and
/// its block of the pass's uniforms (a byte range of [`Pass::uniforms`]).
#[derive(Clone, Debug, PartialEq)]
pub struct PassView {
    pub rect: [f32; 4],
    pub uniforms: Range,
}

/// A pass's views: its `view_rects`, each with its block of the uniforms, or without rects the
/// one view of its viewport with all of them. A pass whose rects break the rules of
/// [`Pass::view_rects`] is refused, saying why: the backends draw nothing of it.
pub fn pass_views_into(pass: &Pass, arena: &[u8], stream: &[u8], align: u32, views: &mut Vec<PassView>) -> Result<(), &'static str> {
    views.clear();
    let n = pass.view_rects.len as usize;
    uniform_slice(stream, pass.uniforms, align).ok_or("invalid pass uniform range")?;
    if n == 0 {
        views.push(PassView { rect: pass.viewport, uniforms: pass.uniforms });
        return Ok(());
    }
    if pass.views >= 2 {
        return Err("view rects in a multiview pass");
    }
    if pass.damage.len != 0 {
        return Err("view rects in a pass with damage");
    }
    if n > 1 && (pass.uniform_stride < pass.uniforms.len || pass.uniform_stride % align != 0) {
        return Err("invalid pass uniform stride");
    }
    let v = pass.viewport;

    for (i, r) in read_rects(arena, pass.view_rects).enumerate() {
        let inside = r.iter().all(|x| x.is_finite()) && r[2] > 0.0 && r[3] > 0.0
            && r[0] >= v[0] && r[1] >= v[1] && r[0] + r[2] <= v[0] + v[2] && r[1] + r[3] <= v[1] + v[3];
        if !inside {
            return Err("a view rect outside the pass viewport");
        }
        let off = (i as u32).checked_mul(pass.uniform_stride).and_then(|at| pass.uniforms.off.checked_add(at)).ok_or("pass uniform offset overflow")?;
        let uniforms = Range { off, len: pass.uniforms.len };
        uniform_slice(stream, uniforms, align).ok_or("invalid view uniform range")?;
        views.push(PassView { rect: r, uniforms });
    }
    if views.len() != n {
        return Err("view rects past the end of the arena");
    }
    Ok(())
}

/// Returns the pass's views in a new vector.
#[cfg(any(windows, all(target_os = "linux", not(makepad_os)), target_os = "android"))]
pub fn pass_views(pass: &Pass, arena: &[u8], stream: &[u8], align: u32) -> Result<Vec<PassView>, &'static str> {
    let mut views = Vec::new();
    pass_views_into(pass, arena, stream, align, &mut views)?;
    Ok(views)
}

/// Session 0's badge `id` moved to `geom` (`None`: it closes): where its window routes the
/// pointer to it, when it takes input.
fn badge_moved(world: &mut World, id: Id, geom: Option<[f32; 4]>) {
    let Some(s) = world.session_mut(HOST) else { return };
    let Some(parent) = s.windows.get(HOST, id).ok().filter(|w| w.val.kind & 0xff == window_kind::BADGE).map(|w| w.val.parent) else { return };
    if let Some(geom) = geom {
        if let Ok(w) = s.windows.get_mut(HOST, id) { w.val.geom = geom; }
    }
    if let Ok(p) = s.windows.get_mut(HOST, parent) {
        if p.val.badge_hover.is_some_and(|(b, _)| b == id) {
            p.val.badge_hover = geom.map(|g| (id, g));
            if geom.is_none() { p.val.badge_hovered = false; }
        }
    }
}

/// A frame's compute passes used the buffers and the storage and sampled textures they bind: the ledger's last use
/// (the backends mark what draws bind), so a resource only kernels read or write is not reported
/// as never used.
fn touch_compute(s: &mut Session, packet: u32, view: &CmdView, frame: u64, now: u64) {
    let Some(passes) = view.frames.get(packet as usize).and_then(|p| {
        let start = p.passes.off as usize;
        view.passes.get(start..start.checked_add(p.passes.len as usize)?)
    }) else { return };
    for pass in passes.iter().filter(|p| p.kind == pass_kind::COMPUTE) {
        for d in crate::compute::records::<Dispatch>(view.arena, pass.dispatches).unwrap_or_default() {
            let kernel = s.pipelines.get(s.id, d.pipeline).map_or(pass.name, |p| p.val.desc.name);
            s.compute_in_flight.push_back(InFlightDispatch { frame, kernel, groups: d.groups,
                indirect_buffer: d.indirect_buffer, indirect_offset: d.indirect_offset });
            let buffers = crate::compute::ids(view.arena, d.buffers).unwrap_or_default();
            for id in buffers.into_iter().chain(Some(d.indirect_buffer).filter(|i| !i.is_none())) {
                s.ledger.touch(Kind::Buffer, id.index, id.gen, frame, now);
            }
            let sampled = crate::compute::ids(view.arena, d.sampled).unwrap_or_default();
            for id in crate::compute::ids(view.arena, d.textures).unwrap_or_default().into_iter().chain(sampled) {
                s.ledger.touch(Kind::Texture, id.index, id.gen, frame, now);
            }
        }
    }
}

/// Retires a frame command that the executor or backend drops before GPU submission so the
/// session's completion serial (`last_frame_done` and `HalEvent::FrameDone`) always advances
/// without recording a presentation or notifying a parent of a `ChildFrame`. If an earlier
/// submitted frame on the session is still in flight on the GPU (`s.last_frame_done < s.frame`),
/// the `FrameDone` is held until that frame completes so completion serials never advance
/// out of order ahead of in-flight GPU work.
fn drop_frame(world: &mut World, sid: u32, target: Id, packet: u32, view: &CmdView, now: u64) {
    let Some(frame) = view.frames.get(packet as usize).map(|p| p.frame) else { return };
    world.retire_frame(sid, target, frame, now);
}

#[allow(clippy::too_many_arguments)]
/// `BufferUpdate` and `BufferUpdateParts`: one lookup, one clock span and one backend call for
/// all the parts. A part outside the buffer is rejected alone, as its own update would be.
fn update_buffer(gpu: &mut dyn Gpu, s: &mut Session, sid: u32, id: Id, parts: BufferParts<'_>) {
    let Ok(e) = s.buffers.get_mut(sid, id) else { s.stale(); return };
    let size = e.val.size;
    let fits = |(off, data): &(u64, &[u8])| off.checked_add(data.len() as u64).is_some_and(|end| end <= size);
    // SAFETY (each `iter`): the parts are the caller's memory, borrowed for this hal_submit call
    let rejected = unsafe { parts.iter() }.filter(|p| !fits(p)).count();
    let kept: Vec<(u64, &[u8])>;
    let parts = if rejected == 0 {
        parts
    } else {
        for (off, data) in unsafe { parts.iter() }.filter(|p| !fits(p)) {
            eprintln!("[hal] buffer upload rejected: session={sid} buffer={id:?} offset={off} bytes={} size={size}", data.len());
        }
        s.stats.bad_args += rejected as u64;
        kept = unsafe { parts.iter() }.filter(fits).collect();
        BufferParts::list(&kept)
    };
    if parts.is_empty() { return; }
    let bytes = parts.total();
    e.val.uploaded += bytes;
    let mut b = e.val.clone();
    s.stats.upload_bytes += bytes;
    s.stats.buffer_updates += 1;
    s.stats.buffer_parts += parts.len() as u64;
    let started = clock_ns();
    gpu.buffer_update_parts(s, id, &mut b, parts);
    s.stats.upload_ns += clock_ns().saturating_sub(started);
    // the device may have replaced the storage: its size is the ledger's
    if let Ok(e) = s.buffers.get_mut(sid, id) {
        e.val = b.clone();
    }
    if let Some(l) = s.ledger.get_mut(Kind::Buffer, id.index) {
        if l.gen == id.gen {
            l.bytes = b.bytes;
        }
    }
}

pub(crate) fn upload_texture(gpu: &mut dyn Gpu, s: &mut Session, id: Id, t: &TextureObj, mip: u16, rect: [u32; 4], layer: u32, data: &[u8]) {
    let started = clock_ns();
    gpu.texture_update(s, id, t, mip, rect, layer, data);
    s.stats.upload_ns += clock_ns().saturating_sub(started);
    s.stats.upload_bytes += data.len() as u64;
}

/// Counts the packet's bytes and timings each time the backend executes it.
fn execute_frame(gpu: &mut dyn Gpu, s: &mut Session, target: Id, kind: u32, packet: u32, view: &CmdView, now: u64) -> Option<SubmittedFrame> {
    if let Some(p) = view.frames.get(packet as usize) {
        let elements = |r: Range| (r.off as usize)..(r.off as usize).saturating_add(r.len as usize);
        if let Some(draws) = view.draws.get(elements(p.draws)) {
            for d in draws {
                s.stats.instance_rows += if d.inst_ranges.len == 0 {
                    u64::from(d.inst.count)
                } else {
                    crate::buffers::read_pairs(view.arena, d.inst_ranges).map(|[_, rows]| u64::from(rows)).sum::<u64>()
                };
            }
        }
        s.stats.uniform_bytes += u64::from(p.uniforms.len);
        s.stats.build_ns += p.meta.build_end_ns.saturating_sub(p.meta.build_start_ns);
        let [start, end] = p.meta.phases[2];
        if start != 0 && start != s.last_walk_start_ns {
            s.stats.walk_ns += end.saturating_sub(start);
            s.last_walk_start_ns = start;
        }
    }
    let sid = s.id;
    let started = clock_ns();
    let submitted = gpu.frame(s, sid, target, kind, packet, view, now);
    s.stats.exec_ns += clock_ns().saturating_sub(started);
    submitted
}

/// Session 0's badge layer frame for its window `window`: kept on the window (one without draws
/// ends the layer), then composed over the window's retained image and presented; or, while
/// the borrower's frame of the beat it is for is coming (`World::badge_rides`), shown with that
/// frame (it rides). A riding frame is done (`FrameDone`) once it showed or a newer one
/// replaced it.
#[allow(clippy::too_many_arguments)]
fn badge_frame(gpu: &mut dyn Gpu, world: &mut World, sid: u32, window: Id, kind: u32, packet: u32, view: &CmdView, now: u64) {
    let beat_rides = world.badge_rides(window);
    let Some(s) = world.session_mut(sid) else { return };
    let own = s.windows.get(sid, window).is_ok_and(|w| w.val.kind & 0xff != window_kind::BADGE && !w.val.is_hosted() && w.val.embedded.is_none());
    if sid != HOST || !gpu.badges() || kind & !target::FLAGS != target::WINDOW || kind & (target::PICK | target::CAPTURE) != 0 || !own {
        s.bad();
        drop_frame(world, sid, window, packet, view, now);
        return;
    }
    let Some(kept) = KeptFrame::keep(view, packet) else {
        s.bad();
        drop_frame(world, sid, window, packet, view, now);
        return;
    };
    let kept = std::sync::Arc::new(kept);
    let Ok(w) = s.windows.get_mut(HOST, window) else {
        drop_frame(world, sid, window, packet, view, now);
        return;
    };
    let ends = !kept.draws();
    // under a composed panel the badges are kept for later but not drawn: the panel covers the
    // window, and a badge frame presenting would show the app's retained frame between its frames
    let covered = w.val.overlay.as_ref().is_some_and(|o| o.composed);
    let serial = kept.view().frames[0].frame;
    // the borrower's frame of the beat this one is for is coming (`World::badge_rides`): the
    // layer shows with that frame instead of presenting the window a second time in the refresh
    // (a frame a snapshot reads back presents itself)
    let rides = !ends && !covered && kind & target::SNAPSHOT == 0 && beat_rides;
    let replaced = if rides {
        let since = w.val.ride.map_or(w.val.beats, |(_, since)| since);
        w.val.ride.replace((serial, since))
    } else {
        if !covered { w.val.shown_beat = Some(w.val.beats); }
        w.val.ride.take()
    };
    w.val.badges = Some(kept.clone());
    sync_layer(gpu, world, window);
    // a riding frame this one replaces never showed: it is done
    if let Some((frame, _)) = replaced {
        world.retire_frame(HOST, window, frame, now);
    }
    if rides {
        return;
    }
    let Some(s) = world.session_mut(HOST) else { return };
    let prev_frame = s.frame;
    // a last frame without draws shows the window without its layer, then the layer goes
    let submitted = !covered && execute_frame(gpu, s, window, kind, 0, &kept.view(), now).is_some();
    if !submitted {
        s.frame = prev_frame;
    }
    if ends {
        if let Ok(w) = s.windows.get_mut(HOST, window) { w.val.badges = None; }
        sync_layer(gpu, world, window);
    }
    if covered || !submitted {
        drop_frame(world, HOST, window, 0, &kept.view(), now);
    } else if gpu.completes_inline() {
        world.frame_done(HOST, window, kind, serial, 0, now, [0.0; 2]);
    }
}

/// Puts the backend's layer of session 0's window `window` on or off as the window needs it:
/// for its badges, or for a panel the executor composes (`WindowOverlay::composed`). Called
/// wherever either changes, and before every frame of the window (a borrower that ends takes
/// its panel with it, `World::unlend`).
pub(crate) fn sync_layer(gpu: &mut dyn Gpu, world: &mut World, window: Id) {
    let Some(w) = world.session_mut(HOST).and_then(|s| s.windows.get_mut(HOST, window).ok()) else { return };
    let want = w.val.badges.is_some() || w.val.overlay.as_ref().is_some_and(|o| o.composed);
    if want != w.val.layer_on {
        w.val.layer_on = want;
        gpu.badge_layer(window, want);
        if want {
            // The layer is composed over the window's retained image, which holds the newest frame
            // only once the app drew one under the layer (its frames went straight to the window
            // system before): the app draws a complete frame now, and the layer shows over it.
            redraw_borrower(world, window);
        }
    }
}

/// The borrower of session 0's window `window` draws a complete frame (`Redraw`): a composed
/// panel went away and the window shows the panel's last frame until the app's next one.
fn redraw_borrower(world: &mut World, window: Id) {
    let Some(lent) = world.lent_to(window) else { return };
    if let Some(alias) = alias_of(world, lent, window) {
        world.to_session(lent, |q| q.redraw(alias, false));
    }
}

/// Borrower `lent`'s id of session 0's window `window`.
fn alias_of(world: &World, lent: u32, window: Id) -> Option<Id> {
    let s = world.session(lent)?;
    s.windows.keys_of(lent).into_iter().find(|id| s.windows.get(lent, *id).is_ok_and(|e| e.val.alias_of == Some(window)))
}

/// A `FrameRequest` of session 0 for its lent window `hid`, or of the borrower for its alias:
/// noted, so the beat reaches each side that asked (`World::lent_beat`). A riding badge frame
/// whose borrower frame will not come presents now: the borrower asks again without having drawn
/// with its beat (it went unused), or session 0 asks two beats after the ride began while the
/// borrower draws with none. The borrower's ask wakes session 0 when it asks beats too: its next
/// badge frame may ride the borrower's next frame (`World::badge_rides`). Returns the borrower
/// and its alias, by which the backend is asked for the window's beat.
fn lent_beat_request(gpu: &mut dyn Gpu, world: &mut World, sid: u32, hid: Id, now: u64) -> Option<(u32, Id)> {
    let lent = world.lent_to(hid).filter(|&lent| sid == HOST || sid == lent)?;
    let alias = alias_of(world, lent, hid)?;
    let w = world.session_mut(HOST)?.windows.get_mut(HOST, hid).ok()?;
    let drawing = w.val.borrower_beat.is_some_and(|b| b + 1 >= w.val.beats);
    let (missed, wake) = if sid == HOST {
        w.val.beat_asked |= BEAT_HOST;
        (w.val.ride.is_some_and(|(_, since)| w.val.beats >= since + 2) && !drawing, false)
    } else {
        let first = w.val.beat_asked & BEAT_BORROWER == 0;
        w.val.beat_asked |= BEAT_BORROWER;
        (w.val.borrower_beat.take().is_some() && w.val.ride.is_some(), first && w.val.beat_asked & BEAT_HOST != 0)
    };
    if missed {
        present_ride(gpu, world, hid, now);
    }
    if wake {
        // session 0 draws its next badge frame now, to ride the borrower's frame of the beat
        world.to_session(HOST, |q| q.wake());
    }
    Some((lent, alias))
}

/// Session 0's riding badge frame of `window` presents on its own: the borrower frame it waited
/// for did not come.
fn present_ride(gpu: &mut dyn Gpu, world: &mut World, window: Id, now: u64) {
    let Some(w) = world.session_mut(HOST).and_then(|s| s.windows.get_mut(HOST, window).ok()) else { return };
    let Some((frame, _)) = w.val.ride.take() else { return };
    w.val.shown_beat = Some(w.val.beats);
    replay_badges(gpu, world, window, now);
    world.retire_frame(HOST, window, frame, now);
}

/// Session 0's host window `window` shows a new frame: its badge layer is drawn over it.
fn replay_badges(gpu: &mut dyn Gpu, world: &mut World, window: Id, now: u64) {
    let Some(s) = world.session_mut(HOST) else { return };
    // a composed panel covers the window: nothing is drawn over the borrower's frame (it stays in
    // the retained image)
    let Some(kept) = s.windows.get(HOST, window).ok()
        .filter(|w| !w.val.overlay.as_ref().is_some_and(|o| o.composed))
        .and_then(|w| w.val.badges.clone()) else { return };
    let frame = s.frame;
    let _ = execute_frame(gpu, s, window, target::WINDOW | target::BADGES | target::REPLAY, 0, &kept.view(), now);
    // a replay is not a frame of session 0's: its frame counter stays
    s.frame = frame;
}

pub fn lent_state(s: &Session, sid: u32, id: Id) -> LentState {
    if id.is_none() || id.index < LENT_BASE {
        return LentState::Own;
    }
    match s.textures.get(sid, id) {
        Ok(e) => e.val.lent.map_or(LentState::Own, LentState::Lent),
        Err(_) => LentState::Dead,
    }
}

/// Bytes of a mip chain (`depth` layers, a cube has 6).
pub fn texture_bytes(format: u32, w: u32, h: u32, depth: u32, mips: u32) -> u64 {
    let (mut w, mut h) = (w.max(1), h.max(1));
    let mut total = 0;
    for _ in 0..mips.max(1) {
        total += format::level_bytes(format, w, h) * depth.max(1) as u64;
        w = (w / 2).max(1);
        h = (h / 2).max(1);
    }
    total
}

pub fn texture_detail(format: u32, usage: u16) -> &'static str {
    if usage & usage::VOLUME != 0 {
        "volume"
    } else if format::is_depth(format) {
        "depth"
    } else if usage & usage::SHARED != 0 {
        "shared surface"
    } else if usage & usage::RENDER_TARGET != 0 {
        "render target"
    } else {
        "texture"
    }
}

pub fn buffer_detail(kind: u16) -> &'static str {
    match kind & buffer_kind::KIND_MASK {
        buffer_kind::STORAGE => "storage",
        buffer_kind::INSTANCE => "instance buffers",
        buffer_kind::VERTEX | buffer_kind::INDEX => "geometry",
        _ => "uniform buffers",
    }
}

/// Executes one batch.
pub fn submit(gpu: &mut dyn Gpu, world: &mut World, sid: u32, view: &CmdView) {
    // glyphs the workers finished since the last look go to the atlas before this batch draws
    crate::font::service(gpu, world);
    free_retired_surfaces(gpu, world);
    let now = world.now();
    if let Some(s) = world.session_mut(sid) {
        s.events.set_time(now);
        s.stats.commands += view.cmds.len() as u64;
    }
    #[cfg(not(target_arch = "wasm32"))]
    let prof = crate::gpu_prof::submit_begin(sid);
    for cmd in view.cmds {
        match cmd.decode(view.arena) {
            Some(c) => exec(gpu, world, sid, c, view, now),
            None => {
                if let Some(s) = world.session_mut(sid) {
                    s.stats.unknown_cmds += 1;
                }
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    crate::gpu_prof::submit_end(prof);
    free_retired_surfaces(gpu, world);
}

/// The embedded windows' render targets nothing samples or draws into any more
/// (`World::take_retired_surfaces`) are freed on the device.
pub fn free_retired_surfaces(gpu: &mut dyn Gpu, world: &mut World) {
    for (sid, tex) in world.take_retired_surfaces() {
        gpu.texture_destroy(sid, tex);
    }
}

/// Fires the due timers of a session (a late pump fires once and re-arms from now).
pub fn step_timers(world: &mut World, sid: u32) {
    #[cfg(any(makepad_os, test))]
    if let Some(host) = crate::audio_host::registered() {
        crate::audio_host::poll_devices(host, world);
    }
    let now = world.now();
    let Some(s) = world.session_mut(sid) else { return };
    s.events.set_time(now);
    let mut due: Vec<u32> = s.timers.iter().filter(|(_, t)| t.due_ns <= now).map(|(id, _)| *id).collect();
    due.sort();
    for id in due {
        s.events.timer(id);
        let t = s.timers.get_mut(&id).expect("due timer");
        if t.repeat {
            t.due_ns = now + t.interval_ns.max(1);
        } else {
            s.timers.remove(&id);
        }
    }
}

/// The nearest timer of a session.
pub fn next_timer(world: &World, sid: u32) -> Option<u64> {
    world.session(sid)?.timers.values().map(|t| t.due_ns).min()
}

/// The two device hooks a backend gives [`device_reset`]; the rest of a reset is shared.
pub trait DeviceReset: Gpu {
    /// Replaces the lost device: every event the old device still owed is queued (answered as
    /// failed where it has no result), the device objects are dropped (the tables keep their
    /// entries), windows lose their swapchains and retained images (made again by the next
    /// frame) and the new device is made. `Err`: no device yet, the caller tries again later.
    fn replace_device(&mut self, world: &mut World) -> Result<(), String>;
    /// Compiles every live pipeline again on the new device (from what the backend kept of its
    /// create); each answers with `PipelineReady` / `PipelineFailed` as on its first create.
    fn rebuild_pipelines(&mut self, world: &mut World);
}

/// A backend noticed its device is gone: every session hears `DeviceLost` once, with the
/// generation of the device that was lost. Returns that generation.
#[relax_api::relax_api(loader = "the HAL's backends report a lost device: JIT code hears of it as the `DeviceLost` event")]
pub fn device_lost(world: &mut World) -> u32 {
    let generation = world.device_generation;
    for sid in world.session_ids() {
        let dispatches = world.session(sid).map_or_else(String::new, |s| {
            let mut text = String::new();
            for d in &s.compute_in_flight {
                if !text.is_empty() { text.push_str("; "); }
                let kernel = s.strings.get(&d.kernel).map_or("unknown", String::as_str);
                if d.indirect_buffer.is_none() {
                    text.push_str(&format!("frame={} kernel={kernel:?} groups={:?}", d.frame, d.groups));
                } else {
                    text.push_str(&format!("frame={} kernel={kernel:?} groups=indirect buffer={:?} offset={}", d.frame, d.indirect_buffer, d.indirect_offset));
                }
            }
            text
        });
        world.to_session(sid, |q| q.device_lost(generation, dispatches.as_bytes()));
    }
    generation
}

/// Brings every session back after a device loss ([`device_lost`] was posted): the backend
/// replaces the device, every texture and buffer gets new storage under its id (contents are the
/// app's to upload again), shared textures answer with their new handle, imported ones as not
/// imported (the app imports again), pipelines are rebuilt, the font atlases are restored from
/// the font service's own copy, then every session hears `DeviceReset`. False when the device
/// could not be made yet (nothing changed; call again later).
pub fn device_reset(b: &mut dyn DeviceReset, world: &mut World) -> bool {
    if let Err(e) = b.replace_device(world) {
        eprintln!("[hal] device reset: {e}; trying again");
        return false;
    }
    make_objects_again(b, world);
    b.rebuild_pipelines(world);
    restored(b, world, None);
    true
}

/// Android's GLES fallback: `gpu` makes every texture and buffer again and takes the lent windows.
/// Sessions hear `BackendChanged`, so they make their pipelines in its dialect, then `DeviceReset`.
#[cfg(target_os = "android")]
pub fn backend_changed(gpu: &mut dyn Gpu, world: &mut World, info: HalInfo) {
    make_objects_again(gpu, world);
    for sid in world.session_ids() {
        let Some(s) = world.session_mut(sid) else { continue };
        s.pipelines_pending = 0;
        let lent: Vec<(Id, Id)> = s.windows.keys_of(sid).into_iter()
            .filter_map(|id| Some((id, s.windows.get(sid, id).ok()?.val.alias_of?))).collect();
        for (id, host) in lent { gpu.window_lent(sid, id, host, true); }
    }
    restored(gpu, world, Some(info));
}

/// Every texture and buffer gets new storage under its id (contents are the app's to upload
/// again), shared textures answer with their new handle and imported ones as not imported.
fn make_objects_again(b: &mut dyn Gpu, world: &mut World) {
    for sid in world.session_ids() {
        let Some(s) = world.session_mut(sid) else { continue };
        for id in s.textures.keys_of(sid) {
            let Ok(e) = s.textures.get(sid, id) else { continue };
            // aliases of other sessions' objects are restored with their owner
            if e.owner_session != sid || e.val.lent.is_some() {
                continue;
            }
            if e.val.imported {
                s.events.texture_imported(id, false);
                continue;
            }
            let mut obj = e.val.clone();
            if obj.is_volume() && obj.w.max(obj.h).max(obj.depth) > b.volume_limit(obj.format) {
                s.events.texture_evicted(id);
                continue;
            }
            match b.texture_create(s, id, &mut obj) {
                Ok(()) if obj.usage & usage::SHARED != 0 => b.texture_share(s, id),
                Ok(()) => {}
                Err(e) => eprintln!("[hal] device reset: texture {id:?} of session {sid}: {e}"),
            }
        }
        for id in s.buffers.keys_of(sid) {
            let Ok(e) = s.buffers.get(sid, id) else { continue };
            if e.owner_session != sid {
                continue;
            }
            let mut obj = e.val.clone();
            match b.buffer_create(s, id, &mut obj) {
                Ok(()) if obj.evictable => b.buffer_evictable(sid, id),
                Ok(()) => {}
                Err(e) => eprintln!("[hal] device reset: buffer {id:?} of session {sid}: {e}"),
            }
        }
    }
}

/// The font atlases come back from the font service's own copy and every session hears
/// `DeviceReset`, after `BackendChanged` when the device is another backend's (`info`).
fn restored(b: &mut dyn Gpu, world: &mut World, info: Option<HalInfo>) {
    if let Some(mut fonts) = world.fonts.take() {
        fonts.device_reset(b, world);
        world.fonts = Some(fonts);
    }
    world.device_generation += 1;
    let generation = world.device_generation;
    for sid in world.session_ids() {
        let mut pending = Vec::new();
        if let Some(s) = world.session_mut(sid) {
            s.device_generation = generation;
            s.last_frame_done = s.last_frame_done.max(s.frame);
            s.compute_in_flight.clear();
            for (_, d_target, d_frame, d_now) in s.dropped_frames.drain(..) {
                s.last_frame_done = s.last_frame_done.max(d_frame);
                pending.push((d_target, d_frame, d_now));
            }
        }
        world.to_session(sid, |q| {
            for (d_target, d_frame, d_now) in pending {
                q.frame_done(d_target, d_frame, 0, d_now, 0.0, 0.0);
            }
            if let Some(info) = info {
                q.backend_changed(&HalInfo { session: sid, ..info }.to_bytes());
            }
            q.device_reset(generation);
        });
    }
}

/// Frees a session's table entries and ledger rows (device objects are the backend's).
pub fn free_session(world: &mut World, sid: u32) {
    if let Some(s) = world.session_mut(sid) {
        for id in s.textures.keys_of(sid) {
            let _ = s.textures.remove(sid, id);
            s.ledger.remove(Kind::Texture, id.index);
        }
        for id in s.buffers.keys_of(sid) {
            let _ = s.buffers.remove(sid, id);
            s.ledger.remove(Kind::Buffer, id.index);
        }
        for id in s.pipelines.keys_of(sid) {
            let _ = s.pipelines.remove(sid, id);
            s.ledger.remove(Kind::Pipeline, id.index);
        }
        s.timers.clear();
    }
}

fn exec(gpu: &mut dyn Gpu, world: &mut World, sid: u32, c: HalCmd, view: &CmdView, now: u64) {
    if matches!(c, HalCmd::NativeLayerCreate { .. } | HalCmd::NativeLayerOp { .. } | HalCmd::NativeLayerDestroy { .. }) && gpu.native_layer(world, sid, &c) { return; }
    // window commands that move objects between sessions work on the world
    match c {
        HalCmd::GpuReclaim { bytes } => {
            let (budget, used) = gpu.gpu_budget().unwrap_or((0, 0));
            let mb = |n: u64| n.div_ceil(1 << 20).min(u32::MAX as u64) as u32;
            for id in world.session_ids() {
                world.to_session(id, |q| q.gpu_pressure(mb(bytes), mb(budget.saturating_sub(used)), mb(budget), 0, false));
            }
            return;
        }
        HalCmd::GpuBudget { epoch } => {
            let (device_bytes, used_bytes) = gpu.gpu_budget().unwrap_or_else(|| {
                let used = world.session_ids().into_iter().filter_map(|id| world.session(id))
                    .fold(0u64, |bytes, s| bytes.saturating_add(s.ledger.total_bytes()));
                (0, used)
            });
            world.to_session(sid, |q| q.gpu_budget(epoch, device_bytes, used_bytes));
            return;
        }
        HalCmd::WindowCreate { id, kind, parent, geom, adopt } => {
            if let Some(s) = world.session_mut(sid) {
                if s.auxiliary {
                    s.stats.denied += 1;
                    return;
                }
            }
            if kind & 0xff == window_kind::HOSTED {
                let Some(s) = world.session_mut(sid) else { return };
                if s.windows.insert(sid, id, sid, WindowObj { kind, parent, geom, ..Default::default() }).is_err() {
                    s.stale();
                }
                // The external compositor supplies the first geometry and every frame beat.
                return;
            }
            if kind & 0xff == window_kind::BADGE {
                // session 0's, on one of its windows, where the window system composites badges
                let Some(s) = world.session_mut(sid) else { return };
                if sid != HOST || !gpu.badges() || s.windows.get(HOST, parent).is_err() {
                    s.bad();
                    return;
                }
                let dpi = s.window_dpi(parent);
                if s.windows.insert(sid, id, sid, WindowObj { kind, parent, geom, dpi: Some(dpi), ..Default::default() }).is_err() {
                    s.stale();
                    return;
                }
                if kind & window_style::BADGE_HOVER != 0 {
                    if let Ok(p) = s.windows.get_mut(HOST, parent) {
                        p.val.badge_hover = Some((id, geom));
                        p.val.badge_hovered = false;
                        p.val.badge_press = kind & window_style::BADGE_PRESS != 0;
                    }
                }
                // the HAL's own object: no window system surface
                return;
            }
            // a child domain's window is a render target lent to its parent, never an OS window
            if world.session(sid).is_some_and(|s| s.parent != 0) {
                let geom = unplaced_at_origin(geom);
                let made = world.create_embedded(sid, id, kind, parent, geom, now);
                let refresh = (1e9 / world.embedded_frame_ns(sid) as f64) as f32;
                let Some(s) = world.session_mut(sid) else { return };
                match made {
                    Some(_) => {
                        let dpi = s.window_dpi(id);
                        s.events.display(id, dpi, refresh);
                        s.events.geom(id, geom[0] as f64, geom[1] as f64, geom[2] as f64, geom[3] as f64, dpi, window_state::RESTORE);
                        s.events.frame_ready(id, 0);
                    }
                    None => s.stale(),
                }
                return;
            }
            // Dropdowns, notices and XR views always have windows of their own.
            let adopted = (!matches!(kind & 0xff, window_kind::DROPDOWN | window_kind::NOTICE | window_kind::XR) && (adopt || gpu.auto_adopt())).then(|| world.adopt_window(sid, id)).flatten();
            let lent_state = adopted.and_then(|_| world.session(sid)?.windows.get(sid, id).ok().map(|w| w.val.state));
            // the app's create rect: the place it names, or the size it asks for, applied to the
            // adopted window as it would be natively (adopted_geom)
            let requested = geom;
            let resize = adopted.and_then(|(g, hold)| adopted_geom(g, hold, requested));
            // The window system holds the frame a fullscreen or maximized window returns to.
            let resize = resize.filter(|_| !matches!(lent_state, Some(window_state::FULLSCREEN | window_state::MAXIMIZE)));
            let Some(s) = world.session_mut(sid) else { return };
            let geom = match adopted {
                Some((g, _)) => g,
                None => {
                    // the host's own create of a window `host_window` registered: an insert would
                    // replace the entry and lose its `host_geom` and loan, so it is updated in place
                    let host = if sid == HOST { s.windows.get_mut(sid, id).ok() } else { None };
                    if let Some(w) = host.filter(|w| w.val.adoptable) {
                        w.val.kind = kind;
                        w.val.parent = parent;
                        w.val.geom = geom;
                    } else if s.windows.insert(sid, id, sid, WindowObj { kind, parent, geom, adoptable: sid == HOST, ..Default::default() }).is_err() {
                        s.stale();
                        return;
                    }
                    geom
                }
            };
            // an adopted window exists already; a new one is the window system's to make
            let handled = if let Some(host) = s.windows.get(sid, id).ok().and_then(|w| w.val.alias_of) {
                gpu.window_lent(sid, id, host, true);
                false
            } else {
                os_cmd(gpu, sid, OsCmd::WindowCreate { id, kind, parent, geom })
            };
            if !handled {
                // no window system to place it: a NaN position (the app asked the window system to
                // choose) is the origin
                let geom = unplaced_at_origin(geom);
                let dpi = s.dpi;
                if let Ok(w) = s.windows.get_mut(sid, id) { w.val.geom = geom; w.val.dpi = Some(dpi); }
                s.events.geom(id, geom[0] as f64, geom[1] as f64, geom[2] as f64, geom[3] as f64, dpi, lent_state.unwrap_or(window_state::RESTORE));
                s.events.frame_ready(id, 0);
            }
            if let Some(geom) = resize {
                // the app's resize of its (adopted) window, as if it had asked for it
                exec(gpu, world, sid, HalCmd::WindowGeom { id, geom }, view, now);
            }
            return;
        }
        HalCmd::WindowClose { id } => {
            if sid == HOST {
                badge_moved(world, id, None);
            }
            let badge = world.session(sid).and_then(|s| s.windows.get(sid, id).ok()).is_some_and(|w| w.val.kind & 0xff == window_kind::BADGE);
            if sid == HOST && !badge && world.session(HOST).and_then(|s| s.windows.get(HOST, id).ok()).is_some_and(|w| w.val.layer_on) {
                gpu.badge_layer(id, false);
            }
            let hosted = world.session(sid).and_then(|s| s.windows.get(sid, id).ok()).is_some_and(|w| w.val.is_hosted());
            let host = world.session(sid).and_then(|s| s.windows.get(sid, id).ok()).and_then(|w| w.val.alias_of);
            if let Some(host) = host {
                if let Some(s) = world.session_mut(HOST) { gpu.window_overlay(s, host, None, Id::NONE, now); }
            }
            let closed = world.release_window(sid, id).is_ok();
            let mut handled = false;
            if closed {
                if let Some(host) = host {
                    // the panel went with the loan (`World::unlend`)
                    sync_layer(gpu, world, host);
                    gpu.window_lent(sid, id, host, false);
                } else {
                    gpu.window_closed(sid, id);
                    handled = !hosted && !badge && os_cmd(gpu, sid, OsCmd::WindowClose { id });
                }
            }
            if let Some(s) = world.session_mut(sid) {
                if !closed {
                    s.stale();
                } else if !handled {
                    s.events.closed(id);
                }
            }
            return;
        }
        HalCmd::WindowGeom { id, geom } => {
            let Some(s) = world.session(sid) else { return };
            let Ok(w) = s.windows.get(sid, id) else {
                if let Some(s) = world.session_mut(sid) { s.stale(); }
                return;
            };
            if w.val.is_hosted() { return; }
            let (dpi, state) = (w.val.dpi.unwrap_or(s.dpi), w.val.state);
            if w.val.embedded.is_some() {
                let geom = unplaced_at_origin(geom);
                world.window_geom(sid, id, geom, dpi, state);
                world.resize_embedded(sid, id, [geom[2], geom[3]], dpi, now);
                return;
            }
            let badge = sid == HOST && w.val.kind & 0xff == window_kind::BADGE;
            if badge {
                badge_moved(world, id, Some(geom));
            }
            if badge || !os_cmd(gpu, sid, OsCmd::WindowGeom { id, geom }) {
                let geom = unplaced_at_origin(geom);
                world.window_geom(sid, id, geom, dpi, state);
                world.to_session(sid, |q| q.geom(id, geom[0] as f64, geom[1] as f64, geom[2] as f64, geom[3] as f64, dpi, state));
            }
            return;
        }
        HalCmd::WindowChrome { id, own } => {
            let Some(s) = world.session_mut(sid) else { return };
            let Ok(w) = s.windows.get_mut(sid, id) else { s.stale(); return };
            w.val.own_chrome = own;
            if w.val.embedded.is_some() {
                let parent = s.parent;
                world.to_session(parent, |q| q.child_chrome(id, sid, own));
            }
            return;
        }
        HalCmd::WindowCaption { id, top, height, buttons, dark } => {
            let Some(s) = world.session_mut(sid) else { return };
            let Ok(w) = s.windows.get_mut(sid, id) else { s.stale(); return };
            if ![top, height].iter().chain(buttons.iter()).all(|v| v.is_finite()) {
                s.bad();
                return;
            }
            let caption = crate::AppCaption { top, height, buttons, dark };
            // a lent window's caption is the host window's: session 0 draws by it
            match w.val.alias_of {
                Some(host) => {
                    if let Some(h) = world.session_mut(HOST).and_then(|s| s.windows.get_mut(HOST, host).ok()) {
                        h.val.app_caption = Some(caption);
                    }
                }
                None => {
                    w.val.app_caption = Some(caption);
                    #[cfg(windows)]
                    if !w.val.is_hosted() {
                        os_cmd(gpu, sid, OsCmd::WindowCaption { id, caption });
                    }
                }
            }
            return;
        }
        HalCmd::ParentMessage { message } => {
            let Some(s) = world.session(sid) else { return };
            if s.parent == 0 {
                if !gpu.host_message(sid, message) { deny(world, sid); }
                return;
            }
            let parent = s.parent;
            world.to_session(parent, |q| q.child_message(sid, message));
            return;
        }
        HalCmd::ChildDragReply { window, request, answer } => {
            let Some(s) = world.session(sid) else { return };
            if s.windows.get(sid, window).is_ok_and(|w| w.val.embedded.is_some()) {
                let parent = s.parent;
                world.to_session(parent, |q| q.child_drag_answer(window, sid, request, answer));
            } else { deny(world, sid); }
            return;
        }
        HalCmd::WindowState { id, state } if world.session(sid)
            .is_some_and(|s| s.windows.get(sid, id).is_ok_and(|w| w.val.embedded.is_some())) => {
            let parent = world.session(sid).unwrap().parent;
            world.to_session(parent, |q| q.child_window_state(id, sid, state));
            return;
        }
        // an embedded window has no window system to keep it on top: its parent stacks it
        HalCmd::WindowTopmost { id, on } if world.session(sid)
            .is_some_and(|s| s.windows.get(sid, id).is_ok_and(|w| w.val.embedded.is_some())) => {
            let Some(s) = world.session_mut(sid) else { return };
            let parent = s.parent;
            let Ok(w) = s.windows.get_mut(sid, id) else { return };
            if w.val.topmost == on { return; }
            w.val.topmost = on;
            world.to_session(parent, |q| q.child_topmost(id, sid, on));
            return;
        }
        HalCmd::WindowTitle { id, title } => {
            // a lent window's title is the host window's too: session 0 titles its caption by it
            let lent = world.session(sid).and_then(|s| {
                let host = s.windows.get(sid, id).ok()?.val.alias_of?;
                Some((host, s.string(title).unwrap_or("").to_string()))
            });
            if let Some((host, text)) = lent {
                if let Some(h) = world.session_mut(HOST).and_then(|s| s.windows.get_mut(HOST, host).ok()) {
                    h.val.app_title = Some(text);
                }
            }
            let Some(s) = world.session_mut(sid) else { return };
            let embedded = match s.windows.get_mut(sid, id) {
                Ok(e) => {
                    e.val.title = title;
                    Some(e.val.embedded.is_some())
                }
                Err(_) => {
                    s.stale();
                    None
                }
            };
            if embedded == Some(true) {
                world.announce_embedded(sid, id);
            } else if embedded == Some(false) {
                let Some(s) = world.session(sid) else { return };
                if s.windows.get(sid, id).is_ok_and(|w| w.val.is_hosted()) {
                    return;
                }
                let text = s.string(title).unwrap_or("").to_string();
                os_cmd(gpu, sid, OsCmd::WindowTitle { id, title: text });
            }
            return;
        }
        HalCmd::WindowOverlay { id, on, rect, layer, input } => {
            if sid != HOST { deny(world, sid); return; }
            let Some(s) = world.session_mut(HOST) else { return };
            let layer_ok = layer.is_none() || s.textures.get(HOST, layer).is_ok();
            let Ok(w) = s.windows.get_mut(HOST, id) else { s.stale(); return };
            // a panel covers a borrower's frame; a layer may begin before the window is lent (the
            // borrower's first frame then goes to the app image, never straight to the window)
            let bad = if layer.is_none() {
                w.lent_to == 0 || !w.val.borrower_frame || !rect.iter().all(|v| v.is_finite()) || rect[2] <= 0.0 || rect[3] <= 0.0
            } else {
                !layer_ok || !w.val.adoptable
            };
            if on && bad {
                s.bad();
                return;
            }
            // a panel or window layer the backend does not compose itself: the executor composes
            // it through the window's badge layer, or, without one, there is none (the app keeps
            // the window and its input; nothing would show what the input went to)
            let composed = if layer.is_none() { !gpu.overlays() } else { !gpu.layers() };
            if on && composed && !gpu.badges() {
                s.stats.overlay_unsupported += 1;
                return;
            }
            let next = on.then_some((rect, layer));
            if w.val.overlay.as_ref().map(|o| (o.rect, o.layer)) == next {
                if let Some(o) = w.val.overlay.as_mut() { o.input = input; }
                return;
            }
            let was_composed = w.val.overlay.as_ref().is_some_and(|o| o.composed);
            // (a new layer takes the app's newest frame before its first frame)
            w.val.overlay = next.map(|(rect, layer)| WindowOverlay { rect, frame: None, layer, input, composed: on && composed, fresh: true });
            gpu.window_overlay(s, id, on.then_some(rect), layer, now);
            if was_composed || composed {
                sync_layer(gpu, world, id);
            }
            if was_composed && !on {
                // the badges over the app's last frame at once (an idle or parked app), and a
                // new frame of the app
                replay_badges(gpu, world, id, now);
                redraw_borrower(world, id);
            }
            return;
        }
        HalCmd::Frame { target, mut kind, packet } => {
            // the physical window a window frame goes to (session 0's, which a borrower draws
            // through its alias), and its layer as it needs it now: a borrower that ended took
            // its panel with it (`World::unlend`)
            let physical = (kind & !target::FLAGS == target::WINDOW).then(|| if sid == HOST {
                Some(target)
            } else {
                world.session(sid).and_then(|s| s.windows.get(sid, target).ok()).and_then(|w| w.val.alias_of)
            }).flatten();
            if let Some(physical) = physical {
                sync_layer(gpu, world, physical);
            }
            // a panel the executor composes covers the window (`Gpu::overlays`)
            let covered = kind & target::PICK == 0 && physical.is_some_and(|p| world.session(HOST)
                .and_then(|s| s.windows.get(HOST, p).ok())
                .is_some_and(|w| w.val.overlay.as_ref().is_some_and(|o| o.composed)));
            let Some(s) = world.session_mut(sid) else { return };
            let nonempty_compute = s.drop_next_compute && view.frames.get(packet as usize).and_then(|p| {
                let start = p.passes.off as usize;
                view.passes.get(start..start.checked_add(p.passes.len as usize)?)
            }).is_some_and(|passes| passes.iter().filter(|p| p.kind == pass_kind::COMPUTE).any(|p|
                crate::compute::records::<Dispatch>(view.arena, p.dispatches).unwrap_or_default().iter()
                    .any(|d| !d.indirect_buffer.is_none() || d.groups.iter().all(|&n| n != 0))));
            if kind & !target::FLAGS == target::COMPUTE && nonempty_compute {
                s.drop_next_compute = false;
                drop_frame(world, sid, target, packet, view, now);
                return;
            }
            // Only the executor selects this target: clients cannot bypass lending.
            if kind & (target::OVERLAY | target::REPLAY) != 0 {
                s.bad();
                drop_frame(world, sid, target, packet, view, now);
                return;
            }
            if kind & target::BADGES != 0 {
                badge_frame(gpu, world, sid, target, kind, packet, view, now);
                return;
            }
            // a badge has no frames (its pixels are its window's badge layer)
            if kind & !target::FLAGS == target::WINDOW && s.windows.get(sid, target).is_ok_and(|w| w.val.kind & 0xff == window_kind::BADGE) {
                s.bad();
                drop_frame(world, sid, target, packet, view, now);
                return;
            }
            let overlay = sid == HOST && kind & !target::FLAGS == target::WINDOW
                && kind & target::PICK == 0
                && s.windows.get(sid, target).is_ok_and(|w| w.val.overlay.is_some());
            if overlay { kind |= target::OVERLAY; }
            // the composed panel's frame is the window's layer frame: drawn over the retained
            // image (it is opaque: nothing of the app shows) and presented; the borrower's frames
            // under it only render into the retained image
            if overlay && covered { kind |= target::BADGES; }
            // a composed window layer samples the borrower's newest frame: copied into its
            // texture first, once per borrower frame (a frame the window system still has: at
            // the next frame)
            let fresh_layer = if overlay && covered {
                s.windows.get(sid, target).ok().and_then(|w| w.val.overlay.as_ref())
                    .filter(|o| o.fresh && !o.layer.is_none()).map(|o| o.layer)
            } else {
                None
            };
            if let Some(layer) = fresh_layer {
                let taken = gpu.layer_copy(s, target, layer, now);
                if let Some(o) = s.windows.get_mut(sid, target).ok().and_then(|w| w.val.overlay.as_mut()) { o.fresh = !taken; }
            }
            // Adoption may race the owner's last draw. Once the borrower encodes
            // a window frame, only it may replace that image. Uploads remain valid.
            if sid == HOST && kind & !target::FLAGS == target::WINDOW
                && s.windows.get(sid, target).is_ok_and(|w| w.lent_to != 0 && w.val.borrower_frame && w.val.overlay.is_none()) {
                drop_frame(world, sid, target, packet, view, now);
                return;
            }
            let live = match kind & !target::FLAGS {
                target::WINDOW => s.windows.get(sid, target).is_ok(),
                target::TEXTURE => s.textures.get(sid, target).is_ok(),
                target::COMPUTE => true,
                _ => false,
            };
            if !live {
                s.stale();
                drop_frame(world, sid, target, packet, view, now);
                return;
            }
            // a pass's colour attachments past the fourth are one whole record inside the arena
            let colors_ok = view.frames.get(packet as usize).is_some_and(|p| {
                let start = p.passes.off as usize;
                start.checked_add(p.passes.len as usize).and_then(|end| view.passes.get(start..end))
                    .is_some_and(|passes| passes.iter().all(|pass| crate::buffers::pass_colors_valid(view.arena, pass)))
            });
            if !colors_ok {
                s.bad();
                drop_frame(world, sid, target, packet, view, now);
                return;
            }
            if kind & !target::FLAGS == target::WINDOW && s.windows.get(sid, target).is_ok_and(|w| w.val.is_hosted()) {
                // A HOSTED packet must name an imported, renderable image. Never fall back to
                // an OS drawable or acknowledge a frame whose shared target does not exist.
                let configured = s.windows.get(sid, target).is_ok_and(|w| w.val.hosted_dpi > 0.0);
                let passes = view.frames.get(packet as usize).and_then(|p| {
                    let start = p.passes.off as usize;
                    start.checked_add(p.passes.len as usize).and_then(|end| view.passes.get(start..end))
                });
                let valid = configured && passes.is_some_and(|passes| !passes.is_empty() && passes.iter().all(|pass| {
                    s.textures.get(sid, pass.color[0]).is_ok_and(|t| {
                        t.val.imported && t.val.usage & usage::RENDER_TARGET != 0
                            && pass.viewport.iter().all(|v| v.is_finite() && *v >= 0.0)
                            && pass.viewport[0] + pass.viewport[2] <= t.val.w as f32
                            && pass.viewport[1] + pass.viewport[3] <= t.val.h as f32
                    })
                }));
                if !valid {
                    s.bad();
                    drop_frame(world, sid, target, packet, view, now);
                    return;
                }
            }
            // an embedded window's frame draws into a render target of its ring the parent does not sample
            if kind & !target::FLAGS == target::WINDOW {
                let frame = view.frames.get(packet as usize).map_or(0, |p| p.frame);
                world.embedded_target(sid, target, frame, now);
            }
            let Some(s) = world.session_mut(sid) else { return };
            #[cfg(not(target_arch = "wasm32"))]
            if crate::framecap::armed() {
                crate::framecap::on_frame(gpu, s, sid, target, kind, packet, view, now);
            }
            let prev_frame = s.frame;
            let Some(submitted) = execute_frame(gpu, s, target, kind, packet, view, now) else {
                s.frame = prev_frame;
                drop_frame(world, sid, target, packet, view, now);
                return;
            };
            let host = submitted.window.then(||
                s.windows.get(sid, target).ok().and_then(|w| w.val.alias_of)).flatten();
            let frame = s.frame;
            touch_compute(s, packet, view, frame, now);
            let trace = world.trace_exec;
            let mut layers = Vec::new();
            let mut shown = Vec::new();
            if submitted.window {
                let physical = host.unwrap_or(target);
                let owner = if host.is_some() { HOST } else { sid };
                if let Some(w) = world.session_mut(owner).and_then(|s| s.windows.get_mut(owner, physical).ok()) {
                    if overlay {
                        if let Some(o) = w.val.overlay.as_mut() { o.frame = Some(frame); }
                    } else {
                        w.val.base_frame = Some((sid, target, frame));
                    }
                    if trace {
                        if let Some(base) = w.val.base_frame { layers.push(base); }
                        if let Some(frame) = w.val.overlay.as_ref().and_then(|o| o.frame) {
                            layers.push((HOST, physical, frame));
                        }
                        shown = if covered {
                            if overlay { vec![(HOST, physical, frame)] } else { Vec::new() }
                        } else {
                            let mut shown = layers.clone();
                            if let Some(badges) = w.val.badges.as_ref().filter(|_| kind & target::PICK == 0) {
                                shown.push((HOST, physical, badges.view().frames[0].frame));
                            }
                            shown
                        };
                    }
                }
            }
            if let Some(id) = host {
                if let Some(w) = world.session_mut(HOST).and_then(|s| s.windows.get_mut(HOST, id).ok()) {
                    w.val.borrower_frame = true;
                    w.val.borrower_beat = None;
                    if let Some(o) = w.val.overlay.as_mut() { o.fresh = true; }
                }
            }
            // the window's badge layer over the frame it now shows (a riding badge frame showed
            // with it)
            if submitted.window && kind & target::PICK == 0 && (host.is_some() || sid == HOST) {
                let window = host.unwrap_or(target);
                replay_badges(gpu, world, window, now);
                let ride = world.session_mut(HOST).and_then(|s| s.windows.get_mut(HOST, window).ok()).and_then(|w| {
                    let ride = w.val.ride.take();
                    if ride.is_some() { w.val.shown_beat = Some(w.val.beats); }
                    ride
                });
                if let Some((frame, _)) = ride {
                    world.retire_frame(HOST, window, frame, now);
                }
            }
            if gpu.completes_inline() {
                if submitted.window && !overlay {
                    world.window_presented(sid, target, frame, 0, now);
                }
                world.frame_done(sid, target, kind, frame, 0, now, [0.0; 2]);
            }
            let mut seen = Vec::new();
            for l in submitted.deps {
                let Some(cs) = world.session_mut(l.child) else { continue };
                let last = cs.windows.get(l.child, l.window).ok().and_then(|w| w.val.embedded).map_or(0, |e| e.last_frame);
                cs.ledger.touch(Kind::Texture, l.tex.index, l.tex.gen, last, now);
                seen.push((l.child, l.window, last));
            }
            if world.trace_exec {
                let seq = world.exec_log.len() as u64;
                world.exec_log.push(ExecRecord { seq, session: sid, frame, target, deps: seen, layers, shown });
            }
            return;
        }
        // ---- parent -> child
        HalCmd::ChildGeom { window, child, size, dpi } => {
            if !world.is_child(sid, child) {
                deny(world, sid);
            } else if !world.resize_embedded(child, window, size, dpi, now) {
                if let Some(s) = world.session_mut(sid) {
                    s.stale();
                }
            }
            return;
        }
        HalCmd::Forward { window, child, event } => {
            if !world.forward(sid, child, window, event) {
                deny(world, sid);
            }
            return;
        }
        HalCmd::ChildFocus { child } => {
            if child == 0 || world.is_child(sid, child) {
                world.focus_child(sid, child);
            } else {
                deny(world, sid);
            }
            return;
        }
        HalCmd::ChildClose { window, child } => {
            if !world.is_child(sid, child) {
                deny(world, sid);
            } else if world.session(child).is_some_and(|c| c.windows.get(child, window).is_ok_and(|w| w.val.embedded.is_some())) {
                world.to_session(child, |q| q.close_requested(window));
            } else if let Some(s) = world.session_mut(sid) {
                s.stale();
            }
            return;
        }
        #[cfg(any(makepad_os, test))]
        HalCmd::GameOut { .. } => {
            if let Some((game, session)) = world.game_session(sid) {
                game.dispatch(session, &c);
                return;
            }
        }
        // ---- the font service (the host's glyph atlases)
        HalCmd::FontOpen { .. } | HalCmd::GlyphRequest { .. } | HalCmd::GlyphRelease { .. } | HalCmd::GlyphTouch { .. } => {
            crate::font::command(gpu, world, sid, c);
            return;
        }
        // ---- domain control: a privileged session only
        HalCmd::DomainStart { .. } | HalCmd::DomainStop { .. } | HalCmd::DomainRelaunch { .. } | HalCmd::DomainList { .. } => {
            if !world.session(sid).is_some_and(|s| s.privileged) {
                deny(world, sid);
                return;
            }
            domain_control(world, sid, c);
            return;
        }
        _ => {}
    }
    let Some(s) = world.session_mut(sid) else { return };
    // an embedded session's keyboard, IME, cursor and clipboard requests act only while its parent
    // has granted it the focus
    if s.parent != 0
        && matches!(
            c,
            HalCmd::ImeShow { .. } | HalCmd::ImeHide { .. } | HalCmd::ImeSync { .. } | HalCmd::Cursor { .. } | HalCmd::CursorImage { .. } | HalCmd::CursorMove { .. } | HalCmd::PointerLock { .. } | HalCmd::ClipSet { .. } | HalCmd::ClipRead { .. } | HalCmd::SelectionSet { .. } | HalCmd::ClipboardActions { .. } | HalCmd::SelectionHandles { .. }
        )
    {
        if !s.focused {
            s.stats.input_dropped += 1;
            if let HalCmd::ClipRead { req, .. } = c {
                s.events.clipboard(req, false, &[]);
            }
            return;
        }
        s.stats.input_applied += 1;
    }
    match c {
        HalCmd::StrDef { sid: id, bytes } => {
            s.strings.insert(id, String::from_utf8_lossy(bytes).into_owned());
        }
        HalCmd::Quit {} => s.quit = true,
        HalCmd::QuitCancel {} => {
            if !s.auxiliary {
                #[cfg(target_os = "macos")]
                crate::backend::apple::appkit::cancel_terminate();
            }
        }
        HalCmd::TimerStart { timer, interval_ns, repeat } => {
            s.timers.insert(timer, TimerObj { interval_ns, repeat, due_ns: now + interval_ns });
        }
        HalCmd::TimerStop { timer } => {
            s.timers.remove(&timer);
        }
        HalCmd::WindowCreate { .. }
        | HalCmd::WindowClose { .. }
        | HalCmd::WindowGeom { .. }
        | HalCmd::WindowTitle { .. }
        | HalCmd::WindowChrome { .. }
        | HalCmd::WindowCaption { .. }
        | HalCmd::ChildDragReply { .. }
        | HalCmd::ParentMessage { .. }
        | HalCmd::WindowOverlay { .. }
        | HalCmd::Frame { .. }
        | HalCmd::ChildGeom { .. }
        | HalCmd::Forward { .. }
        | HalCmd::ChildFocus { .. }
        | HalCmd::ChildClose { .. }
        | HalCmd::DomainStart { .. }
        | HalCmd::DomainStop { .. }
        | HalCmd::DomainRelaunch { .. }
        | HalCmd::DomainList { .. }
        | HalCmd::GpuReclaim { .. }
        | HalCmd::GpuBudget { .. }
        | HalCmd::FontOpen { .. }
        | HalCmd::GlyphRequest { .. }
        | HalCmd::GlyphRelease { .. }
        | HalCmd::GlyphTouch { .. } => unreachable!("handled above"),
        HalCmd::GpuProfQuery { keep_s } => {
            if let Some(rec) = crate::gpu_prof::app_query(sid, keep_s) {
                s.events.gpu_prof_recording(&rec.encode());
            }
        }
        HalCmd::GpuProfStop {} => crate::gpu_prof::app_stop(sid),
        HalCmd::WindowScreenOrigin { id, origin, has } => {
            crate::a11y::set_screen_origin(crate::a11y::window_key(sid, id.index), has.then_some((origin[0], origin[1])));
        }
        HalCmd::WindowA11yActive { id, active } => {
            crate::a11y::set_window_active(crate::a11y::window_key(sid, id.index), active);
        }
        HalCmd::HostedPresented { id, frame } => {
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            crate::hosted_native::presented(sid, id, frame);
            #[cfg(not(all(target_os = "linux", not(makepad_os))))]
            let _ = (id, frame);
        }
        HalCmd::HostedNativeBridge {} => {
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            crate::hosted_native::enable_bridge(sid);
        }
        HalCmd::HostedNativeIn { bytes } => {
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            crate::hosted_native::receive_bytes(bytes);
            #[cfg(not(all(target_os = "linux", not(makepad_os))))]
            let _ = bytes;
        }
        HalCmd::WindowHostedGeom { id, geom, dpi } => match s.windows.get_mut(sid, id) {
            Ok(e) if e.val.is_hosted() && dpi.is_finite() && dpi > 0.0
                && geom.iter().all(|v| v.is_finite()) && geom[2] >= 0.0 && geom[3] >= 0.0 => {
                e.val.geom = geom;
                e.val.hosted_dpi = dpi;
            }
            Ok(_) => s.bad(),
            Err(_) => s.stale(),
        },
        HalCmd::WindowState { id, state } => match s.windows.get_mut(sid, id) {
            Ok(e) => {
                if e.val.is_hosted() { return; }
                e.val.state = state;
                let g = e.val.geom;
                if !os_cmd(gpu, sid, OsCmd::WindowState { id, state }) {
                    // no window system: a close button's close is asked all the same
                    if state == window_state::CLOSE {
                        s.events.close_requested(id);
                        return;
                    }
                    let dpi = s.window_dpi(id);
                    s.events.geom(id, g[0] as f64, g[1] as f64, g[2] as f64, g[3] as f64, dpi, state);
                }
            }
            Err(_) => s.stale(),
        },
        // window chrome and OS interaction: the id must be live, then the window system acts
        HalCmd::WindowVisuals { id, visuals, params } => os_window(gpu, s, id, OsCmd::WindowVisuals { id, visuals, params }),
        HalCmd::XrPoseLead { id, lead_ns } => os_window(gpu, s, id, OsCmd::XrPoseLead { id, lead_ns }),
        HalCmd::XrRefreshRate { id, millihertz } => os_window(gpu, s, id, OsCmd::XrRefreshRate { id, millihertz }),
        HalCmd::XrHaptic { id, hand, amplitude, duration_us } => os_window(gpu, s, id, OsCmd::XrHaptic { id, hand, amplitude, duration_us }),
        HalCmd::XrLayers { id, layers } => {
            if let Some(inputs) = crate::buffers::read_items::<crate::xr_layers::Layers>(layers, 1).next() {
                if s.windows.get(s.id, id).is_ok() { gpu.xr_layers(s.id, id, inputs); }
            }
        }
        HalCmd::XrFrameEyes { id, eyes } => {
            let mut it = crate::buffers::read_items::<crate::XrEye>(eyes, 2);
            let at = 2 * <crate::XrEye as crate::buffers::Wire>::SIZE;
            let focus_m = eyes.get(at..at + 4).map_or(0.0, |b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            if let (Some(l), Some(r)) = (it.next(), it.next()) { os_window(gpu, s, id, OsCmd::XrFrameEyes { id, eyes: [l, r], focus_m }); }
        }
        HalCmd::WindowTopmost { id, on } => os_window(gpu, s, id, OsCmd::WindowTopmost { id, on }),
        HalCmd::WindowButtons { id, show } => os_window(gpu, s, id, OsCmd::WindowButtons { id, show }),
        HalCmd::WindowButtonsCenter { id, y_center } => {
            if y_center.is_finite() {
                os_window(gpu, s, id, OsCmd::WindowButtonsCenter { id, y_center });
            } else {
                s.bad();
            }
        }
        HalCmd::WindowDpiOverride { id, dpi } => {
            if dpi.is_finite() && dpi >= 0.0 {
                os_window(gpu, s, id, OsCmd::WindowDpiOverride { id, dpi_override: (dpi > 0.0).then_some(dpi) });
            } else {
                s.bad();
            }
        }
        HalCmd::ChromelessWhenMax { id, on } => os_window(gpu, s, id, OsCmd::ChromelessWhenMax { id, on }),
        HalCmd::Cursor { id, cursor } => os_window(gpu, s, id, OsCmd::Cursor { id, cursor }),
        HalCmd::CursorImage { id, texture, hotspot } => {
            let picture = texture.is_none() || s.textures.get(sid, texture).is_ok_and(|t| t.val.lent.is_none()
                && !format::is_depth(t.val.format) && t.val.w <= CURSOR_IMAGE_MAX && t.val.h <= CURSOR_IMAGE_MAX);
            if picture && hotspot.iter().all(|v| v.is_finite()) {
                os_window(gpu, s, id, OsCmd::CursorImage { id, texture, hotspot });
            } else {
                s.bad();
            }
        }
        HalCmd::CursorMove { id, pos, visible } => {
            if pos.iter().all(|v| v.is_finite()) {
                os_window(gpu, s, id, OsCmd::CursorMove { id, pos, visible });
            } else {
                s.bad();
            }
        }
        HalCmd::PointerLock { id, mode } => os_window(gpu, s, id, OsCmd::PointerLock { id, mode }),
        HalCmd::ImeShow { id, area, config } => os_window(gpu, s, id, OsCmd::ImeShow { id, area, config }),
        HalCmd::ImeHide { id } => os_window(gpu, s, id, OsCmd::ImeHide { id }),
        HalCmd::ImeSync { id, sel_start, sel_end, comp_start, comp_end, text } => {
            let text = String::from_utf8_lossy(text).into_owned();
            os_window(gpu, s, id, OsCmd::ImeSync { id, selection: [sel_start, sel_end], composition: [comp_start, comp_end], text })
        }
        HalCmd::DragStart { id, count, image_w, image_h, items } => {
            let split = (count as usize * <DragItem as crate::buffers::Wire>::SIZE).min(items.len());
            let (list, pixels) = items.split_at(split);
            let image = (image_w > 0 && image_h > 0 && pixels.len() == image_w as usize * image_h as usize * 4)
                .then(|| DragImage { w: image_w, h: image_h, rgba: pixels.to_vec() });
            let items: Vec<(u32, String)> = read_items::<DragItem>(list, count).map(|i| (i.kind, s.string(i.str).unwrap_or("").to_string())).collect();
            os_window(gpu, s, id, OsCmd::DragStart { id, items, image })
        }
        HalCmd::AppIcon { w, h, rgba } => {
            os_cmd(gpu, sid, OsCmd::AppIcon { w, h, rgba: rgba.to_vec() });
        }
        HalCmd::ClipboardActions { id, show, area, selection } => os_window(gpu, s, id, OsCmd::ClipboardActions { id, show, area, selection }),
        HalCmd::SelectionHandles { id, op, start, end } => os_window(gpu, s, id, OsCmd::SelectionHandles { id, op, start, end }),
        HalCmd::MobileUi { op, value } => {
            os_cmd(gpu, sid, OsCmd::MobileUi { op, value });
        }
        HalCmd::FrameRateBoost {} => {
            #[cfg(target_os = "android")]
            crate::backend::android::jni::boost_frame_rate();
        }
        HalCmd::NativeAppearance { value } => {
            os_cmd(gpu, sid, OsCmd::NativeAppearance { value });
        }
        HalCmd::BackUnhandled { hint } => {
            let hint = String::from_utf8_lossy(hint).into_owned();
            os_cmd(gpu, sid, OsCmd::BackUnhandled { hint });
        }
        HalCmd::ShowInDock { on } => {
            os_cmd(gpu, sid, OsCmd::ShowInDock { on });
        }
        HalCmd::AppBadge { has_label, label } => {
            #[cfg(target_os = "macos")]
            {
                let label = has_label.then(|| String::from_utf8_lossy(label).into_owned());
                if os_cmd(gpu, sid, OsCmd::AppBadge { label }) { return; }
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (has_label, label);
            static BADGE_NOTED: std::sync::Once = std::sync::Once::new();
            BADGE_NOTED.call_once(|| eprintln!("[hal] this backend does not support app icon badges"));
        }
        HalCmd::RequestAttention {} => {
            #[cfg(target_os = "macos")]
            if os_cmd(gpu, sid, OsCmd::RequestAttention) { return; }
            static ATTENTION_NOTED: std::sync::Once = std::sync::Once::new();
            ATTENTION_NOTED.call_once(|| eprintln!("[hal] this backend does not support attention requests"));
        }
        HalCmd::ActivateApp {} => {
            os_cmd(gpu, sid, OsCmd::ActivateApp);
        }
        HalCmd::ActivateWindow { id, token } => {
            let token = activation_token(token);
            os_window(gpu, s, id, OsCmd::ActivateWindow { id, token });
        }
        HalCmd::MenuSet { count, items } => {
            let items: Vec<(MenuItem, String)> = read_items::<MenuItem>(items, count).map(|i| (i, s.string(i.str).unwrap_or("").to_string())).collect();
            os_cmd(gpu, sid, OsCmd::MenuSet { items });
        }
        HalCmd::TraySet { tray, w, h, tooltip, count, flags, data } => {
            let head = count as usize * <MenuItem as crate::buffers::Wire>::SIZE;
            let pixels = w as usize * h as usize;
            if data.len() < head + pixels {
                s.bad();
                return;
            }
            let items: Vec<(MenuItem, String)> = read_items::<MenuItem>(&data[..head], count).map(|i| (i, s.string(i.str).unwrap_or("").to_string())).collect();
            let tooltip = s.string(tooltip).unwrap_or("").to_string();
            os_cmd(gpu, sid, OsCmd::TraySet { tray, w, h, flags, alpha: data[head..head + pixels].to_vec(), tooltip, items });
        }
        HalCmd::TrayRemove { tray } => {
            os_cmd(gpu, sid, OsCmd::TrayRemove { tray });
        }
        HalCmd::NotifyPost { id, title, body } => {
            let title = s.string(title).unwrap_or("").to_string();
            let body = s.string(body).unwrap_or("").to_string();
            os_cmd(gpu, sid, OsCmd::NotifyPost { id, title, body });
        }
        HalCmd::NotifyRemove { id } => {
            os_cmd(gpu, sid, OsCmd::NotifyRemove { id });
        }
        HalCmd::WindowAtCorner { id, corner, w, h, margin } => {
            if corner <= screen_corner::BOTTOM_RIGHT && w.is_finite() && h.is_finite() && w >= 1.0 && h >= 1.0 && margin.is_finite() && margin >= 0.0 {
                os_window(gpu, s, id, OsCmd::WindowAtCorner { id, corner, w, h, margin });
            } else {
                s.bad();
            }
        }
        HalCmd::WindowAtTray { id, tray, w, h } => {
            if w.is_finite() && h.is_finite() && w >= 1.0 && h >= 1.0 {
                os_window(gpu, s, id, OsCmd::WindowAtTray { id, tray, w, h });
            } else {
                s.bad();
            }
        }
        HalCmd::ShareText { text } => {
            let text = String::from_utf8_lossy(text).into_owned();
            os_cmd(gpu, sid, OsCmd::ShareText { text });
        }
        HalCmd::SelectionSet { text } => {
            let text = String::from_utf8_lossy(text).into_owned();
            os_cmd(gpu, sid, OsCmd::SelectionSet { text });
        }
        HalCmd::ClipSet { data } => {
            let data = crate::clipboard::ClipboardData::read(data).unwrap_or_default();
            s.clipboard = data.text.clone();
            os_cmd(gpu, sid, OsCmd::ClipSet { data });
        }
        HalCmd::ClipRead { req, primary } => {
            if !os_cmd(gpu, sid, OsCmd::ClipRead { req, primary }) {
                s.events.clipboard(req, false, &[]);
            }
        }
        HalCmd::DirectDisplaySource { req, name } => {
            direct_display(gpu, s, req, crate::direct::DisplayCommand::Source(String::from_utf8_lossy(name).into_owned()));
        }
        HalCmd::DirectDisplayPacing { req, args } => {
            match crate::direct::DisplayPacing::from_args(&read_strs(args, 2)) {
                Some(pacing) => direct_display(gpu, s, req, crate::direct::DisplayCommand::Pacing(pacing)),
                None => {
                    s.bad();
                    s.events.direct_display_result(req, crate::cmds::cmd_tag::DirectDisplayPacing as u32, false, b"malformed display pacing");
                }
            }
        }
        HalCmd::DirectDisplayArrangement { req, text } => {
            match crate::direct::DisplayArrangement::parse(&String::from_utf8_lossy(text)) {
                Ok(arrangement) => direct_display(gpu, s, req, crate::direct::DisplayCommand::Arrangement(arrangement)),
                Err(error) => {
                    s.bad();
                    s.events.direct_display_result(req, crate::cmds::cmd_tag::DirectDisplayArrangement as u32, false, error.as_bytes());
                }
            }
        }
        HalCmd::DirectDisplayVirtual { req, count, args } => {
            let args = read_strs(args, count);
            let display = match args.as_slice() {
                [] => Ok(None),
                [mode, panels] => crate::direct::VirtualDisplay::parse(mode, panels).map(Some),
                _ => Err("malformed virtual display request".to_string()),
            };
            match display {
                Ok(display) => direct_display(gpu, s, req, crate::direct::DisplayCommand::Virtual(display)),
                Err(e) => {
                    s.bad();
                    s.events.direct_display_result(req, crate::cmds::cmd_tag::DirectDisplayVirtual as u32, false, e.as_bytes());
                }
            }
        }
        HalCmd::DirectDisplayMode { req, args } => {
            let mut args = read_strs(args, 2).into_iter();
            if let (Some(name), Some(mode)) = (args.next(), args.next()) {
                direct_display(gpu, s, req, crate::direct::DisplayCommand::Mode { name, mode: (!mode.is_empty()).then_some(mode) });
            } else {
                s.bad();
                s.events.direct_display_result(req, crate::cmds::cmd_tag::DirectDisplayMode as u32, false, b"malformed display mode request");
            }
        }
        HalCmd::DirectPointerSpeed { touchpad, hundredths } => {
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            if os_cmd(gpu, sid, OsCmd::DirectPointerSpeed { touchpad, hundredths }) { return; }
            let _ = (touchpad, hundredths);
            s.bad();
        }
        HalCmd::DirectNaturalScroll { touchpad, on } => {
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            if os_cmd(gpu, sid, OsCmd::DirectNaturalScroll { touchpad, on }) { return; }
            let _ = (touchpad, on);
            s.bad();
        }
        HalCmd::DirectTapToClick { on } => {
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            if os_cmd(gpu, sid, OsCmd::DirectTapToClick { on }) { return; }
            let _ = on;
            s.bad();
        }
        HalCmd::PrintPdf { req, title, pdf } => {
            let title = s.string(title).unwrap_or("").to_string();
            let pdf = std::sync::Arc::from(pdf);
            if !os_cmd(gpu, sid, OsCmd::PrintPdf { req, title, pdf }) {
                s.events.print_result(req, print_status::UNSUPPORTED, &[]);
            }
        }
        HalCmd::FileDialog { req, kind, title, location, filename, count, filters } => {
            let filters = read_strs(filters, count);
            let title = s.string(title).unwrap_or("").to_string();
            let location = s.string(location).unwrap_or("").to_string();
            let filename = s.string(filename).unwrap_or("").to_string();
            // without a window system: answered at once, with no paths
            if !os_cmd(gpu, sid, OsCmd::FileDialog { req, kind, title, location, filename, filters }) {
                s.events.dialog_result(req, 0, &[]);
            }
        }
        HalCmd::FrameRequest { id } => match s.windows.get(sid, id) {
            Ok(e) if e.val.is_hosted() => {},
            // an embedded window has no OS window to pace it: Hal::pump answers at display rate
            Ok(e) if e.val.embedded.is_some() => {
                let now = world.now();
                world.request_embedded_frame(sid, id, now);
            }
            Ok(e) => {
                // a lent window's beat is asked for by the borrower's alias, the window's owner
                // with the backend, whichever side asked (`lent_beat_request`)
                let lent = if sid == HOST { (e.lent_to != 0).then_some(id) } else { e.val.alias_of };
                let (owner, wid) = lent.and_then(|hid| lent_beat_request(gpu, world, sid, hid, now)).unwrap_or((sid, id));
                if !os_cmd(gpu, owner, OsCmd::FrameRequest { id: wid }) {
                    if let Some(s) = world.session_mut(sid) {
                        s.events.frame_ready(id, 0);
                    }
                }
            }
            Err(_) => s.stale(),
        },

        HalCmd::TextureCreate { id, usage, format: fmt, w, h, depth_mips, attr } => {
            let [depth, mips] = depth_mips;
            let is_vol = usage & usage::VOLUME != 0;
            let max_mips = 32 - w.max(h).max(if is_vol { u32::from(depth).max(1) } else { 1 }).leading_zeros();
            if format::texel_bytes(fmt) == 0 || w == 0 || h == 0 || mips == 0 || u32::from(mips) > max_mips || id.index >= LENT_BASE {
                s.bad();
                return;
            }
            if is_vol && (usage & !(usage::NO_AUTO_MIPS | usage::RENDER_TARGET) != (usage::SAMPLED | usage::VOLUME)
                || depth == 0
                || w.max(h).max(u32::from(depth)) > gpu.volume_limit(fmt)) {
                s.bad();
                return;
            }
            let bytes = texture_bytes(fmt, w, h, depth as u32, mips as u32);
            let obj = TextureObj { format: fmt, w, h, depth: (depth as u32).max(1), mips: (mips as u32).max(1), usage, bytes, imported: false, uploaded: 0, lent: None };
            insert_texture(gpu, s, id, obj, attr, now);
        }
        // the HAL's own ids (embedded window surfaces and their aliases) are not Cx's to touch
        HalCmd::TextureUpdate { id, .. } | HalCmd::TextureUpdateStencil { id, .. } | HalCmd::TextureUpdate3d { id, .. } | HalCmd::TextureDestroy { id } if id.index >= LENT_BASE => s.bad(),
        HalCmd::TextureUpdate { id, mip, rect, layer, bytes } | HalCmd::TextureUpdateStencil { id, mip, rect, layer, bytes } => {
            let stencil = matches!(c, HalCmd::TextureUpdateStencil { .. });
            // SAFETY: the Slice is the caller's memory, borrowed for this hal_submit call
            let data = unsafe { bytes.as_bytes() };
            match s.textures.get_mut(sid, id) {
                Ok(e) => {
                    let t = e.val.clone();
                    let [x, y, rw, rh] = rect;
                    let level = mip as u32;
                    let (mw, mh) = ((t.w >> level.min(t.mips - 1)).max(1), (t.h >> level.min(t.mips - 1)).max(1));
                    let md = if t.is_volume() { (t.depth >> level.min(t.mips - 1)).max(1) } else { t.depth };
                    let fits = level < t.mips && layer < md && x.checked_add(rw).is_some_and(|v| v <= mw) && y.checked_add(rh).is_some_and(|v| v <= mh);
                    let size = if stencil { u64::from(rw) * u64::from(rh) } else { format::level_bytes(t.format, rw, rh) };
                    if !fits || data.len() as u64 != size || (stencil && format::stencil_byte(t.format).is_none()) {
                        s.stats.bad_args += 1;
                    } else {
                        e.val.uploaded += data.len() as u64;
                        if stencil {
                            let started = clock_ns();
                            gpu.texture_update_stencil(s, id, mip, rect, layer, data);
                            s.stats.upload_ns += clock_ns().saturating_sub(started);
                            s.stats.upload_bytes += data.len() as u64;
                        } else {
                            upload_texture(gpu, s, id, &t, mip, rect, layer, data);
                        }
                    }
                }
                Err(_) => s.stale(),
            }
        }
        HalCmd::TextureUpdate3d { id, xywh: [x, y, w, h], z_depth: [z, d], bytes } => {
            let Ok(entry) = s.textures.get(sid, id) else { s.stale(); return };
            let t = entry.val.clone();
            let (z, d) = (u32::from(z), u32::from(d));
            let fits = |origin: u32, len: u32, limit: u32| len > 0 && origin.checked_add(len).is_some_and(|end| end <= limit);
            if !t.is_volume() || !fits(x, w, t.w) || !fits(y, h, t.h) || !fits(z, d, t.depth) {
                s.bad();
                return;
            }
            // SAFETY: the writer's bytes are borrowed only during this submit.
            let data = unsafe { bytes.as_bytes() };
            if format::level_bytes(t.format, w, h).checked_mul(u64::from(d)) != Some(data.len() as u64) {
                s.bad();
                return;
            }
            s.stats.upload_bytes += data.len() as u64;
            let started = clock_ns();
            let result = gpu.texture_update_3d(s, id, &t, [x, y, z], [w, h, d], data);
            s.stats.upload_ns += clock_ns().saturating_sub(started);
            match result {
                Ok(()) => s.textures.get_mut(sid, id).unwrap().val.uploaded += data.len() as u64,
                Err(reason) => {
                    eprintln!("[hal] volume upload {id:?}: {reason}");
                    // A partially populated allocation must be refilled from its CPU image.
                    s.events.texture_evicted(id);
                }
            }
        }
        HalCmd::TextureDestroy { id } => match s.textures.remove(sid, id) {
            Ok(_) => {
                s.ledger.remove(Kind::Texture, id.index);
                gpu.texture_destroy(sid, id);
            }
            Err(_) => s.stale(),
        },
        HalCmd::TextureReadback { id, req, rect } => {
            if s.textures.get(sid, id).is_ok_and(|entry| entry.val.is_volume()) {
                s.events.readback(req, readback::FAILED, rect, None);
            } else if s.textures.get(sid, id).is_ok() {
                gpu.texture_readback(s, id, req, rect);
            } else {
                s.stale();
                s.events.readback(req, readback::STALE, rect, None);
            }
        }
        HalCmd::TextureShare { id } => match s.textures.get(sid, id) {
            Ok(_) => gpu.texture_share(s, id),
            Err(_) => s.stale(),
        },
        HalCmd::TextureImport { id, handle, kind } => {
            let ok = if id.index >= LENT_BASE {
                s.bad();
                false
            } else if !s.textures.can_insert(sid, id) {
                s.stale();
                false
            } else if let Some(obj) = gpu.texture_import(s, id, handle, kind) {
                insert_texture(gpu, s, id, obj, Attr::default(), now);
                true
            } else {
                s.bad();
                false
            };
            s.events.texture_imported(id, ok);
        }
        HalCmd::TextureAdoptGl { id, name, format: fmt, w, h, owned } => {
            let valid = id.index < LENT_BASE && name != 0 && w > 0 && h > 0 && matches!(fmt, format::RGBA8 | format::R8 | format::RG8);
            let ok = if !valid {
                s.bad();
                false
            } else if !s.textures.can_insert(sid, id) {
                s.stale();
                false
            } else if let Some(obj) = gpu.texture_adopt_gl(s, id, name, fmt, w, h, owned) {
                insert_texture(gpu, s, id, obj, Attr::default(), now);
                true
            } else {
                false
            };
            s.events.texture_imported(id, ok);
        }
        HalCmd::GlFence { sync } => gpu.gl_fence(s, sync),
        HalCmd::BufferCreate { id, kind, size, attr } => {
            let obj = BufferObj { kind, size, bytes: size, evictable: false, uploaded: 0 };
            let replaced = match s.buffers.insert(sid, id, sid, obj.clone()) {
                Ok(old) => old.is_some(),
                Err(_) => {
                    s.stale();
                    return;
                }
            };
            if replaced {
                s.ledger.remove(Kind::Buffer, id.index);
            }
            let mut obj = obj;
            if gpu.buffer_create(s, id, &mut obj).is_err() {
                let _ = s.buffers.remove(sid, id);
                gpu.buffer_destroy(sid, id);
                s.bad();
                return;
            }
            if let Ok(e) = s.buffers.get_mut(sid, id) {
                e.val = obj.clone();
            }
            s.stats.buffer_creates += 1;
            s.ledger.add(LedgerEntry {
                kind: Kind::Buffer,
                detail: buffer_detail(kind),
                index: id.index,
                gen: id.gen,
                bytes: obj.bytes,
                format: 0,
                width: 0,
                height: 0,
                mips: 0,
                attr,
                created_ns: now,
                created_frame: s.frame,
                last_used_frame: 0,
                last_used_ns: 0,
                objects: 1,
                note: "",
            });
        }
        HalCmd::BufferUpdate { id, off, bytes } => {
            // SAFETY: as TextureUpdate
            let data = unsafe { bytes.as_bytes() };
            update_buffer(gpu, s, sid, id, BufferParts::list(&[(off, data)]));
        }
        HalCmd::BufferUpdateParts { id, parts } => {
            if parts.is_whole() { update_buffer(gpu, s, sid, id, parts) } else { s.bad() }
        }
        HalCmd::BufferReadbacks { req, ranges } => {
            let ranges = crate::compute::records::<BufferReadRange>(ranges, Range { off: 0, len: ranges.len() as u32 });
            let valid = ranges.as_ref().is_some_and(|ranges| !ranges.is_empty() && ranges.iter().all(|r|
                r.len != 0 && s.buffers.get(sid, r.id).is_ok_and(|b| r.offset.checked_add(r.len).is_some_and(|end| end <= b.val.size))));
            if valid { gpu.buffer_readbacks(s, req, &ranges.unwrap()); }
            else { s.bad(); s.events.buffer_leases(req, readback::FAILED, Vec::new()); }
        }
        HalCmd::BufferDestroy { id } => match s.buffers.remove(sid, id) {
            Ok(_) => {
                s.ledger.remove(Kind::Buffer, id.index);
                gpu.buffer_destroy(sid, id);
            }
            Err(_) => s.stale(),
        },
        HalCmd::BufferEvictable { id } => match s.buffers.get_mut(sid, id) {
            Ok(e) => {
                e.val.evictable = true;
                gpu.buffer_evictable(sid, id);
            }
            Err(_) => s.stale(),
        },
        HalCmd::BufferCopy { src, dst, src_off, dst_off, len } => {
            if src.index >= LENT_BASE || dst.index >= LENT_BASE {
                s.bad();
                return;
            }
            let (Ok(sb), Ok(db)) = (s.buffers.get(sid, src), s.buffers.get(sid, dst)) else {
                s.stale();
                return;
            };
            let ok = src_off.checked_add(len).is_some_and(|end| end <= sb.val.size)
                && dst_off.checked_add(len).is_some_and(|end| end <= db.val.size);
            if !ok {
                s.bad();
                return;
            }
            if len > 0 {
                s.ledger.touch(Kind::Buffer, src.index, src.gen, s.frame, now);
                s.ledger.touch(Kind::Buffer, dst.index, dst.gen, s.frame, now);
                gpu.buffer_copy(s, src, dst, src_off, dst_off, len);
            }
        }
        HalCmd::BufferClear { id, off, len } => {
            if id.index >= LENT_BASE {
                s.bad();
                return;
            }
            let Ok(b) = s.buffers.get(sid, id) else {
                s.stale();
                return;
            };
            if off.checked_add(len).is_none_or(|end| end > b.val.size) {
                s.bad();
                return;
            }
            if len > 0 {
                s.ledger.touch(Kind::Buffer, id.index, id.gen, s.frame, now);
                gpu.buffer_clear(s, id, off, len);
            }
        }
        HalCmd::TextureCopy { src, dst, params } => {
            if src.index >= LENT_BASE || dst.index >= LENT_BASE || params.len() != <TextureCopyParams as crate::buffers::Wire>::SIZE {
                s.bad();
                return;
            }
            let p = <TextureCopyParams as crate::buffers::Wire>::read(params);
            let (Ok(st), Ok(dt)) = (s.textures.get(sid, src), s.textures.get(sid, dst)) else {
                s.stale();
                return;
            };
            let (st, dt) = (st.val.clone(), dt.val.clone());
            let [ew, eh, ed] = p.extent;
            if ew == 0 || eh == 0 || ed == 0 || format::linear(st.format) != format::linear(dt.format) || p.src_mip >= st.mips || p.dst_mip >= dt.mips
                || (st.is_volume() && p.src_layer != 0) || (dt.is_volume() && p.dst_layer != 0) {
                s.bad();
                return;
            }
            let [sw, sh] = st.mip_size(p.src_mip);
            let [dw, dh] = dt.mip_size(p.dst_mip);
            // a volume's slices are z at the level, its layer 0; a layered texture's are its layers
            let src_z = p.src_layer.checked_add(p.src_origin[2]).and_then(|z| z.checked_add(ed));
            let dst_z = p.dst_layer.checked_add(p.dst_origin[2]).and_then(|z| z.checked_add(ed));
            let fits = p.src_origin[0].checked_add(ew).is_some_and(|v| v <= sw)
                && p.src_origin[1].checked_add(eh).is_some_and(|v| v <= sh)
                && p.dst_origin[0].checked_add(ew).is_some_and(|v| v <= dw)
                && p.dst_origin[1].checked_add(eh).is_some_and(|v| v <= dh)
                && src_z.is_some_and(|z| z <= st.mip_slices(p.src_mip))
                && dst_z.is_some_and(|z| z <= dt.mip_slices(p.dst_mip));
            if !fits {
                s.bad();
                return;
            }
            s.ledger.touch(Kind::Texture, src.index, src.gen, s.frame, now);
            s.ledger.touch(Kind::Texture, dst.index, dst.gen, s.frame, now);
            gpu.texture_copy(s, src, dst, &p);
        }
        HalCmd::TextureGenerateMips { id } => {
            if id.index >= LENT_BASE {
                s.bad();
                return;
            }
            let Ok(t) = s.textures.get(sid, id) else {
                s.stale();
                return;
            };
            if format::is_block(t.val.format) || format::is_depth(t.val.format) || format::is_integer(t.val.format) {
                s.bad();
                return;
            }
            if t.val.mips > 1 {
                s.ledger.touch(Kind::Texture, id.index, id.gen, s.frame, now);
                gpu.texture_generate_mips(s, id);
            }
        }
        HalCmd::PipelineCreate { id, dialect, attr, desc } => match PipelineBlob::parse(desc) {
            Some(b) => {
                let obj = PipelineObj { dialect, desc: b.desc, blob: desc.into(), unsupported: None };
                match s.pipelines.insert(sid, id, sid, obj) {
                    Ok(old) => {
                        if old.is_some() {
                            s.ledger.remove(Kind::Pipeline, id.index);
                            if gpu.pipeline_destroy(sid, id) {
                                s.pipelines_pending = s.pipelines_pending.saturating_sub(1);
                            }
                        }
                        let mut attr = attr;
                        if attr.label == 0 {
                            attr.label = b.desc.name;
                        }
                        if attr.site == 0 {
                            attr.site = b.desc.source;
                        }
                        s.ledger.add(LedgerEntry {
                            kind: Kind::Pipeline,
                            detail: "pipeline",
                            index: id.index,
                            gen: id.gen,
                            bytes: 0,
                            format: 0,
                            width: 0,
                            height: 0,
                            mips: 0,
                            attr,
                            created_ns: now,
                            created_frame: s.frame,
                            last_used_frame: 0,
                            last_used_ns: 0,
                            objects: 1,
                            note: crate::ledger::NO_SIZE,
                        });
                        match gpu.pipeline_create(s, id, dialect, &b, attr) {
                            PipeStatus::Ready => s.events.pipeline_ready(id),
                            PipeStatus::Failed(log) => s.events.pipeline_failed(id, log.as_bytes()),
                            PipeStatus::Unsupported(reason) => {
                                s.pipelines.get_mut(sid, id).unwrap().val.unsupported = Some(reason);
                                s.events.pipeline_failed(id, reason.as_bytes());
                                s.events.pipeline_layout_failed(id, PipelineLayout::UNPROBED, reason.as_bytes());
                            }
                            PipeStatus::Pending => s.pipelines_pending += 1,
                        }
                    }
                    Err(_) => s.stale(),
                }
            }
            None => {
                s.bad();
                s.events.pipeline_failed(id, b"malformed pipeline blob");
            }
        },
        HalCmd::PipelineWanted { id } => match s.pipelines.get(sid, id) {
            Ok(_) => gpu.pipeline_wanted(sid, id),
            Err(_) => s.stale(),
        },
        HalCmd::PipelineWantedIn { id, layout, window, colors, depth, samples_views } => match s.pipelines.get(sid, id) {
            Ok(entry) => {
                if let Some(reason) = entry.val.unsupported {
                    s.events.pipeline_layout_failed(id, layout, reason.as_bytes());
                    return;
                }
                gpu.pipeline_wanted(sid, id);
                let [samples, views] = samples_views.to_le_bytes();
                let desc = PipelineLayout { window, colors, depth, samples, views };
                if !gpu.pipeline_wanted_in(s, id, layout, &desc) {
                    s.events.pipeline_layout_ready(id, layout);
                }
            }
            Err(_) => s.stale(),
        },
        HalCmd::PipelineDestroy { id } => match s.pipelines.remove(sid, id) {
            Ok(_) => {
                s.ledger.remove(Kind::Pipeline, id.index);
                if gpu.pipeline_destroy(sid, id) {
                    s.pipelines_pending = s.pipelines_pending.saturating_sub(1);
                }
            }
            Err(_) => s.stale(),
        },

        HalCmd::Snapshot { window, req } => match s.windows.get(sid, window) {
            Ok(_) => gpu.snapshot(s, window, req),
            Err(_) => {
                s.stale();
                s.events.readback(req, readback::STALE, [0; 4], None);
            }
        },
        HalCmd::WindowCopy { window, texture, req } => {
            if s.windows.get(sid, window).is_ok() && s.textures.get(sid, texture).is_ok() {
                gpu.window_copy(s, window, texture, req);
            } else {
                s.events.readback(req, readback::STALE, [0; 4], None);
            }
        }
        HalCmd::A11yUpdate { id, bytes } => {
            if s.windows.get(sid, id).is_err() {
                s.stale();
            } else {
                match makepad_a11y::wire::decode_update(bytes) {
                    Ok(update) => {
                        gpu.a11y_prepare(crate::a11y::window_key(sid, id.index), &update);
                        let notifications = crate::a11y::apply_update(sid, id.index, update);
                        gpu.a11y_notify(crate::a11y::window_key(sid, id.index), &notifications);
                        #[cfg(all(target_os = "linux", not(makepad_os)))]
                        {
                            let key = crate::a11y::window_key(sid, id.index);
                            super::linux::wm::a11y::update(key, bytes);
                        }
                    }
                    Err(error) => { eprintln!("{error}"); s.bad(); }
                }
            }
        }
        HalCmd::A11yActionDone { req, result } => crate::a11y::action_done(sid, req, result as u8),
        HalCmd::InputRefused { window, reason } => {
            if s.windows.get(sid, window).is_err() {
                s.stale();
            } else if let Ok(reason) = std::str::from_utf8(reason) {
                crate::a11y::input_refused(crate::a11y::window_key(sid, window.index), reason);
            } else {
                s.bad();
            }
        }
        HalCmd::A11yLookupDone { seq } => crate::a11y::lookup_done(sid, seq),
        HalCmd::QueryReply { req, bytes } => s.replies.push((req, bytes.to_vec())),
        HalCmd::TraceMark { text } => {
            let t = s.string(text).unwrap_or("").to_string();
            s.marks.push((now, t));
        }
        HalCmd::Budget { what, value } => s.budgets.push((what, value)),
        HalCmd::DragReply { window, to, answer, fullscreen } => os_window(gpu, s, window, OsCmd::DragReply { id: window, to, answer, fullscreen }),

        // ---- media
        #[cfg(any(makepad_os, test))]
        HalCmd::AudioUse { .. } | HalCmd::AudioEntry { .. }
            if crate::audio_host::registered().is_some_and(|host| crate::audio_host::dispatch(host, s, &c)) => {}
        HalCmd::ArStart { .. } | HalCmd::ArStop {} | HalCmd::VideoPrepare { .. } | HalCmd::VideoControl { .. } | HalCmd::AudioUse { .. } | HalCmd::AudioEntry { .. } | HalCmd::Midi { .. } | HalCmd::GameOut { .. } | HalCmd::Location { .. } | HalCmd::Permission { .. } | HalCmd::NativeLayerCreate { .. } | HalCmd::NativeLayerOp { .. } | HalCmd::NativeLayerDestroy { .. } | HalCmd::VideoInput { .. } => {
            if !gpu.media(s, &c) {
                media_unavailable(s, &c);
            }
        }
        // a backend without haptics has nothing to do
        HalCmd::Haptic { .. } => { gpu.media(s, &c); }
    }
}

fn direct_display(_gpu: &mut dyn Gpu, s: &mut Session, req: u64, command: crate::direct::DisplayCommand) {
    let tag = command.tag() as u32;
    #[cfg(target_os = "linux")]
    if os_cmd(_gpu, s.id, OsCmd::DirectDisplay { req, command }) { return; }
    s.events.direct_display_result(req, tag, false, b"this backend does not own direct displays");
}

/// What a command of the media section does on a backend without media: the ones that expect an
/// answer get their failure event, the rest are counted.
fn media_unavailable(s: &mut Session, c: &HalCmd) {
    match c {
        HalCmd::NativeLayerCreate { id, .. } => s.events.native_layer_state(*id, crate::native_layer::state::REALIZED, crate::native_layer::mode::UNSUPPORTED, 0, &[]),
        HalCmd::NativeLayerDestroy { id } => s.events.native_layer_state(*id, crate::native_layer::state::CLOSED, 0, 0, &[]),
        HalCmd::VideoPrepare { video, .. } => s.events.video_status(*video, crate::media::video_status::ERROR, b"this backend has no media playback"),
        // no world-tracked camera here: the app hears it the way a device without one answers
        HalCmd::ArStart { .. } => s.events.ar_state(crate::ar_state::FAILED, crate::ar_state::NO_WORLD_TRACKING),
        HalCmd::ArStop {} => s.events.ar_state(crate::ar_state::STOPPED, 0),
        _ => {}
    }
    s.stats.media_unsupported += 1;
}

/// An OS command of the session: a remote headset's XR window answers its own
/// (`crate::xr_remote`, under every backend), the backend's window system the rest.
fn os_cmd(gpu: &mut dyn Gpu, sid: u32, cmd: OsCmd) -> bool {
    crate::xr_remote::command(sid, &cmd) || gpu.os(sid, cmd)
}

/// The activation token an app passed with `ActivateWindow`, as the window system may see it: it
/// came from another process (a launcher's environment, a second instance), so only printable
/// UTF-8 without spaces passes, and no longer than a Wayland request carries (a real token is
/// tens of bytes). Anything else activates without a token, as with none.
pub(crate) fn activation_token(bytes: &[u8]) -> Option<String> {
    const MAX_TOKEN: usize = 1024;
    if bytes.is_empty() {
        return None;
    }
    let token = std::str::from_utf8(bytes).ok().filter(|t| t.len() <= MAX_TOKEN && t.chars().all(|c| !c.is_control() && !c.is_whitespace()));
    if token.is_none() {
        eprintln!("[hal] ActivateWindow: the activation token is not one a window system issues ({} bytes); activating without it", bytes.len());
    }
    token.map(str::to_string)
}

/// A command for a window of the session: counted as stale when the window is gone.
fn os_window(gpu: &mut dyn Gpu, s: &mut Session, id: Id, cmd: OsCmd) {
    match s.windows.get(s.id, id) {
        Ok(e) if !e.val.is_hosted() => { os_cmd(gpu, s.id, cmd); }
        Ok(_) => {},
        Err(_) => s.stale(),
    }
}

pub(crate) fn insert_texture(gpu: &mut dyn Gpu, s: &mut Session, id: Id, obj: TextureObj, attr: Attr, now: u64) {
    let imported = obj.imported;
    // the table first: a create with a stale generation touches nothing, a newer one replaces
    // the older object under the same slot (the device create replaces its native object too)
    let replaced = match s.textures.insert(s.id, id, s.id, obj.clone()) {
        Ok(old) => old.is_some(),
        Err(_) => {
            s.stale();
            return;
        }
    };
    if replaced {
        s.ledger.remove(Kind::Texture, id.index);
    }
    let mut obj = obj;
    if !imported {
        if let Err(error) = gpu.texture_create(s, id, &mut obj) {
            let _ = s.textures.remove(s.id, id);
            gpu.texture_destroy(s.id, id);
            s.bad();
            // The device had no room (a full VRAM next to another process): the app is told the
            // object is gone, as for an evicted target, so it creates it again when it next needs
            // it instead of sampling and rendering into an id that never got storage. A backend
            // that asks for room first (`gpu_pressure`) tells it once the room is there.
            if !gpu.texture_starved(s.id, id, &obj, &error) {
                if !s.refused_textures.contains(&id) {
                    s.refused_textures.push(id);
                    eprintln!(
                        "[hal] texture_create refused: session={} texture={id:?} {}x{} mips={} format={:?}: {error}",
                        s.id, obj.w, obj.h, obj.mips, obj.format
                    );
                }
                s.events.texture_evicted(id);
            }
            return;
        }
        if let Some(pos) = s.refused_textures.iter().position(|r| *r == id) {
            s.refused_textures.swap_remove(pos);
        }
        if let Ok(e) = s.textures.get_mut(s.id, id) {
            e.val = obj.clone();
        }
    }
    s.ledger.add(LedgerEntry {
        kind: Kind::Texture,
        detail: texture_detail(obj.format, obj.usage),
        index: id.index,
        gen: id.gen,
        bytes: obj.bytes,
        format: obj.format,
        width: obj.w,
        height: obj.h,
        mips: obj.mips,
        attr,
        created_ns: now,
        created_frame: s.frame,
        last_used_frame: 0,
        last_used_ns: 0,
        objects: 1,
        note: "",
    });
}

fn deny(world: &mut World, sid: u32) {
    if let Some(s) = world.session_mut(sid) {
        s.stats.denied += 1;
    }
}

/// The four domain commands of a privileged session.
fn domain_control(world: &mut World, sid: u32, c: HalCmd) {
    match c {
        HalCmd::DomainStart { req, app, args } => {
            let text = |world: &World, id: StrId| world.session(sid).and_then(|s| s.string(id)).map(str::to_string);
            let (Some(app), args) = (text(world, app), text(world, args).unwrap_or_default()) else {
                if let Some(s) = world.session_mut(sid) {
                    s.bad();
                }
                return;
            };
            let launch = world.start_domain(sid, req, app, args);
            world.push_host_call(HostCall::Start(launch));
        }
        HalCmd::DomainStop { domain, mode } => {
            if !world.domain(domain).is_some_and(|r| r.parent == sid) {
                deny(world, sid);
                return;
            }
            if mode == domain_stop::KILL {
                world.schedule_close(domain, CloseAs::Exit("killed".into()));
            } else {
                world.to_session(domain, |q| q.lifecycle(lifecycle::QUIT_REQUESTED));
            }
            world.push_host_call(HostCall::Stop { domain, mode });
        }
        HalCmd::DomainRelaunch { domain } => {
            if !world.domain(domain).is_some_and(|r| r.parent == sid) {
                deny(world, sid);
                return;
            }
            // the old app is asked to quit and the host waits for its run to end (`DomainHost::stop`)
            // before the session is freed and the app started again (`Hal::run_host_calls`)
            world.to_session(domain, |q| q.lifecycle(lifecycle::QUIT_REQUESTED));
            world.push_host_call(HostCall::Stop { domain, mode: domain_stop::QUIT });
            if let Some(launch) = world.launch_of(domain) {
                world.push_host_call(HostCall::Relaunch(launch));
            }
        }
        HalCmd::DomainList { req } => {
            let list = world.domains_of(sid);
            world.to_session(sid, |q| q.domain_listed(req, list.len() as u32, &pack_domains(&list)));
        }
        _ => {}
    }
}

#[cfg(all(test, any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
mod pass_store_tests {
    use super::*;
    use crate::buffers::CmdWriter;

    #[test]
    fn a_pass_says_what_it_stores() {
        let mut world = World::new();
        let sid = world.open_session(1, 0, false, 1.0);
        let depth = Id::new(3, 1);
        let obj = TextureObj { format: format::DEPTH32F, w: 8, h: 8, depth: 1, mips: 1, usage: usage::RENDER_TARGET, bytes: 256, imported: false, uploaded: 0, lent: None };
        world.session_mut(sid).unwrap().textures.insert(sid, depth, sid, obj).unwrap();
        let cleared = [pass_load::CLEAR; 5];
        let mut w = CmdWriter::new(sid);
        w.frame_begin(1, FrameMeta::default());
        w.pass(Pass { depth, load: cleared, ..Default::default() });
        w.pass(Pass { depth, load: cleared, store: [0, 0, 0, 0, pass_store::STORE], ..Default::default() });
        // (another depth: a later load of the first one keeps it by the rule)
        w.pass(Pass { depth: Id::new(4, 1), load: [pass_load::LOAD; 5], store: [pass_store::DONT_CARE; 5], ..Default::default() });
        w.frame_end(Id::new(0, 1), target::WINDOW);
        let buf = w.buf();
        // SAFETY: the writer outlives the view
        let view = unsafe { buf.view() }.unwrap();
        let s = world.session(sid).unwrap();
        let kept: Vec<bool> = view.passes.iter().map(|p| depth_kept(s, sid, p, &view, p.depth)).collect();
        assert_eq!(kept, [false, true, false], "by the rule (nothing reads it), stored, and not stored though loaded");

        let p = Pass { store: [pass_store::STORE, pass_store::DONT_CARE, pass_store::AUTO, pass_store::AUTO, pass_store::STORE], ..Default::default() };
        assert!(color_kept(&p, 0, pass_load::DONT_CARE), "the pass says store");
        assert!(!color_kept(&p, 1, pass_load::LOAD), "the pass says it does not care");
        assert!(color_kept(&p, 2, pass_load::LOAD) && !color_kept(&p, 2, pass_load::DONT_CARE), "auto: the load rule");
        assert!(!color_kept(&p, 4, pass_load::DONT_CARE), "a fifth colour attachment never reads the depth's store");
    }
}
