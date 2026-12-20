//! Process hosting over the existing Studio protocol. Only handles and texture ids cross
//! this client; importing a native surface and rendering into it belong to the HAL backend.
//! Host ticks use the ordinary HAL frame builder, and GPU completion returns the image to
//! the host. This is also the window path for future fd-based shared-image transports.

use crate::{
    event::{hal_intake::hal_window_id, Event, TweakRayEvent},
    makepad_math::*,
    os::shared_framebuf::PollTimers,
    texture::{Texture, TextureFormat},
    window::{CxWindowPool, WindowId},
    Cx,
};
use makepad_hal::{texture_handle, window_kind, window_state, Id};
use crate::studio::{
    AppToStudio, PresentableDraw, PresentableImageId, SharedSwapchain,
    StudioToApp,
};
use std::collections::HashMap;
#[cfg(any(not(target_os = "linux"), makepad_os))]
use crate::studio::SharedPresentableImage;

#[derive(Default)]
pub(crate) struct HostedClient {
    windows: HashMap<Id, HostedSwapchain>,
    /// Swapchains replaced (or closed) since the last submit. Their images' import commands may
    /// still be in the unsubmitted batch, so their shared-image tickets are released only once
    /// that batch has gone out (`hal_submit_batch`): releasing at once made a replaced
    /// swapchain's queued imports name unknown tickets (two swapchains arriving in one poll).
    retired: Vec<HostedSwapchain>,
    pending: HashMap<u64, PendingPresent>,
    /// Logical timers run only on host Ticks; the host owns their wake schedule.
    pub(super) timers: PollTimers,
    pub(super) demand_changed: bool,
    /// Geometry the host sent for windows this app had not made yet.
    early_geom: EarlyGeom,
    /// The app's first window: its main window, the one the host's tile shows. Every later
    /// window is a window of its own on the host (`window_controls::HostedWindow`).
    pub(super) first: Option<WindowId>,
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    inbox: Option<crate::os::hosted_gpu::GpuInbox>,
}

/// A host geometry message: `[left, top, width, height]` and the dpi factor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HostGeom {
    pub rect: [f64; 4],
    pub dpi: f64,
    pub screen_origin: Option<(f64, f64)>,
}

/// The host may size a window before the app has made it (it learns the
/// window id from the app's own channel, and a slow host's first beat can
/// overtake the app's creation of it). Such a size is kept, the newest per
/// window, and applied when the window is made: dropping it left the window
/// unsized until the next resize, which for a hosted page never comes.
#[derive(Default)]
pub(crate) struct EarlyGeom {
    sizes: Vec<(usize, HostGeom)>,
}

impl EarlyGeom {
    pub fn keep(&mut self, window_id: usize, geom: HostGeom) {
        self.sizes.retain(|(id, _)| *id != window_id);
        self.sizes.push((window_id, geom));
    }

    pub fn take(&mut self, window_id: usize) -> Option<HostGeom> {
        let at = self.sizes.iter().position(|(id, _)| *id == window_id)?;
        Some(self.sizes.remove(at).1)
    }
}

struct HostedSwapchain {
    width: u32,
    height: u32,
    images: Vec<HostedImage>,
    next: usize,
}

#[derive(PartialEq)]
enum ImportState {
    Pending,
    Ready,
    Retry,
}

struct HostedImage {
    image: PresentableImageId,
    handle: SharedHandle,
    texture: Texture,
    hal: Id,
    import: ImportState,
    in_flight: Option<u64>,
    /// the newest timeline value of this image published to the host
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    published: u64,
    /// The newest frame sent to a device that was then lost (or replaced): published after the
    /// image is imported again if that frame did complete (its timeline went past `published`).
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    unpublished: Option<(u64, PresentableDraw)>,
    warned: bool,
}

/// What a finished frame means for the host.
pub(crate) enum HostedDone {
    /// publish this frame (`DrawCompleteAndFlip`)
    Publish(PresentableDraw),
    /// the GPU dropped the frame (its batch never ran): no new frame exists, paint again
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    Dropped,
    /// not a hosted frame this client is waiting for
    Unknown,
}

struct SharedHandle {
    value: u64,
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    session: u32,
}
#[cfg(all(target_os = "linux", not(makepad_os)))]
impl Drop for SharedHandle {
    fn drop(&mut self) { makepad_hal::dmabuf::hal_dmabuf_unregister(self.session, self.value); }
}

struct PendingPresent {
    window: WindowId,
    draw: PresentableDraw,
    // A replaced swapchain stays alive until the GPU finishes its already-submitted frames.
    _texture: Texture,
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    hal: Id,
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    session: u32,
}

impl HostedClient {
    /// The batch that held the retired swapchains' last commands was submitted.
    pub(crate) fn batch_submitted(&mut self) {
        self.retired.clear();
    }

    pub(crate) fn target(&self, window: WindowId, width: usize, height: usize) -> Option<(usize, Id)> {
        let swapchain = self.windows.get(&hal_window_id(window))?;
        if width > swapchain.width as usize || height > swapchain.height as usize {
            // Geometry can precede the matching swapchain during resize. Keep the pass dirty.
            return None;
        }
        Self::free_image(swapchain)
    }

    /// Whether a frame of `window` could be presented now: one of its shared images is imported,
    /// not in flight and released by the host. While none is, the passes that only feed the
    /// window wait with it (`Cx::fb_pass`).
    pub(crate) fn can_present(&self, window: WindowId) -> bool {
        self.windows.get(&hal_window_id(window)).is_some_and(|swapchain| Self::free_image(swapchain).is_some())
    }

    fn free_image(swapchain: &HostedSwapchain) -> Option<(usize, Id)> {
        (0..swapchain.images.len()).find_map(|offset| {
            let index = (swapchain.next + offset) % swapchain.images.len();
            let image = &swapchain.images[index];
            let ready = image.import == ImportState::Ready && image.in_flight.is_none();
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            let ready = ready && makepad_hal::dmabuf::hal_dmabuf_write_available(image.handle.session, image.hal) == 1;
            ready.then_some((index, image.hal))
        })
    }

    /// Every window's swapchain is blocked: each imported image is in flight or still with its
    /// host, so no frame built now could be shown in any window. One window waiting is not
    /// enough: its passes wait with it (`Cx::fb_pass`) while the others go on drawing.
    pub(crate) fn all_blocked(&self) -> bool {
        !self.windows.is_empty() && self.windows.values().all(Self::swapchain_blocked)
    }

    /// Every imported image of `swapchain` is in flight or still with its host (no
    /// `free_image`). Images still being imported do not count: until one is ready the app draws
    /// as before.
    fn swapchain_blocked(swapchain: &HostedSwapchain) -> bool {
        !swapchain.images.is_empty()
            && swapchain.images.iter().all(|i| i.import == ImportState::Ready)
            && Self::free_image(swapchain).is_none()
    }

    /// A frame was handed in and its present is not heard of yet.
    pub(crate) fn frame_on_its_way(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn submitted(&mut self, window: WindowId, index: usize, frame: u64, size: [u32; 2]) {
        let swapchain = self.windows.get_mut(&hal_window_id(window)).expect("selected hosted swapchain");
        let image = &mut swapchain.images[index];
        image.in_flight = Some(frame);
        self.pending.insert(frame, PendingPresent {
            window,
            draw: PresentableDraw { window_id: window.id(), target_id: image.image, width: size[0], height: size[1], sequence: 0 },
            _texture: image.texture.clone(),
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            hal: image.hal,
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            session: image.handle.session,
        });
        swapchain.next = (index + 1) % swapchain.images.len();
    }

    pub(crate) fn completed(&mut self, window: Id, frame: u64) -> HostedDone {
        if !self.pending.get(&frame).is_some_and(|p| hal_window_id(p.window) == window) {
            return HostedDone::Unknown;
        }
        let Some(pending) = self.pending.remove(&frame) else { return HostedDone::Unknown };
        if let Some(swapchain) = self.windows.get_mut(&window) {
            for image in &mut swapchain.images {
                if image.image == pending.draw.target_id && image.in_flight == Some(frame) {
                    image.in_flight = None;
                }
            }
        }
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        let pending = {
            let mut pending = pending;
            let mut sequence = 0;
            if !makepad_hal::dmabuf::hal_dmabuf_sequence(pending.session, pending.hal, &mut sequence) {
                crate::error!("hal hosted completion: {}", super::linux::dmabuf_error());
                return HostedDone::Unknown;
            }
            // a frame whose batch never ran published nothing: its image's timeline is where
            // the previous frame left it
            let image = self.windows.get_mut(&window).and_then(|s| s.images.iter_mut().find(|i| i.image == pending.draw.target_id));
            if let Some(image) = image {
                if sequence <= image.published { return HostedDone::Dropped; }
                image.published = sequence;
            }
            pending.draw.sequence = sequence;
            pending
        };
        HostedDone::Publish(pending.draw)
    }

    /// The GPU device was lost: the frames sent to it are never published, and the shared
    /// images are imported again once the HAL replaced the device (`TextureImported`).
    pub(crate) fn device_lost(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        for swapchain in self.windows.values_mut() {
            for image in &mut swapchain.images {
                image.in_flight = None;
                // imported again after DeviceReset (`imported`), without a warning
                image.import = ImportState::Retry;
                #[cfg(all(target_os = "linux", not(makepad_os)))]
                for (frame, p) in &pending {
                    if p.draw.target_id == image.image && image.unpublished.as_ref().is_none_or(|(f, _)| f < frame) {
                        image.unpublished = Some((*frame, p.draw));
                    }
                }
            }
        }
        #[cfg(any(not(target_os = "linux"), makepad_os))]
        drop(pending);
    }

    pub(crate) fn window_closed(&mut self, window: WindowId) {
        self.retired.extend(self.windows.remove(&hal_window_id(window)));
        self.pending.retain(|_, pending| pending.window != window);
    }

    /// A shared image's import answered. After a device reset, the frame the lost device
    /// finished but this client never published (the host holds the image until it hears of
    /// it) is returned to publish now.
    pub(crate) fn imported(&mut self, texture: Id, ok: bool) -> Option<PresentableDraw> {
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        let mut publish = None;
        #[cfg(any(not(target_os = "linux"), makepad_os))]
        let publish = None;
        for swapchain in self.windows.values_mut() {
            for image in &mut swapchain.images {
                if image.hal != texture { continue; }
                let again = image.import == ImportState::Retry;
                image.import = if ok { ImportState::Ready } else { ImportState::Retry };
                if !ok && !again && !std::mem::replace(&mut image.warned, true) {
                    crate::warning!("hal: shared image {:?} could not be imported; retrying on host ticks", image.image);
                }
                #[cfg(all(target_os = "linux", not(makepad_os)))]
                if ok {
                    if let Some((_, mut draw)) = image.unpublished.take() {
                        let mut sequence = 0;
                        if makepad_hal::dmabuf::hal_dmabuf_sequence(image.handle.session, image.hal, &mut sequence) && sequence > image.published {
                            image.published = sequence;
                            draw.sequence = sequence;
                            publish = Some(draw);
                        }
                    }
                }
            }
        }
        publish
    }
}

// Only decoding/transport is target-specific; swapchain installation, rendering,
// damage, retries and completion use the same client path on every backend.
#[cfg(any(not(target_os = "linux"), makepad_os))]
fn image_handle(image: &SharedPresentableImage) -> Result<SharedHandle, &'static str> {
    #[cfg(target_os = "macos")]
    { Ok(SharedHandle { value: image.iosurface_id as u64 }) }
    // Windows: the D3D11 backend's wire handle, naming the host's NT shared texture
    #[cfg(target_os = "windows")]
    { Ok(SharedHandle { value: image.handle }) }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    { let _ = image; Err("the HAL backend has no hosted shared-image transport on this platform yet") }
}

impl Cx {
    pub(crate) fn hal_hosted_create_window(&mut self, window: WindowId) {
        self.windows[window].is_created = true;
        self.hal.windows.insert(window.0, super::HalWindow::default());
        self.hal.frames.w.window_create(hal_window_id(window), window_kind::HOSTED, Id::NONE, [0.0; 4], false);
        if let Some(hosted) = self.hal.hosted.as_mut() {
            hosted.first.get_or_insert(window);
        }
        Self::send_studio_message(AppToStudio::CreateWindow {
            window_id: window.id(), kind_id: self.windows[window].kind_id,
        });
        // The size the app asked for: the host opens the window at it (within its desk).
        if let Some(size) = self.windows[window].create_inner_size.filter(|s| s.x > 0.0 && s.y > 0.0) {
            Self::send_hosted_window(makepad_hal::window_controls::HostedWindow { x: size.x, y: size.y, ..makepad_hal::window_controls::HostedWindow::new(window.id(), makepad_hal::window_controls::hosted_window_op::SIZE) });
        }
        // A later window is a window of its own on the host: it is named by its own title.
        if self.hal_hosted_extra_window(window) {
            Self::send_hosted_window(makepad_hal::window_controls::HostedWindow::title(window.id(), &self.windows[window].create_title));
        }
        if self.windows[window].window_geom.is_topmost {
            Self::send_hosted_window(makepad_hal::window_controls::HostedWindow::topmost(window.id(), true));
        }
        let early = self.hal.hosted.as_mut().and_then(|hosted| hosted.early_geom.take(window.id()));
        if let Some(geom) = early {
            self.hal_hosted_geom(window, geom);
        }
    }

    /// One of this app's later windows (not its first), which the host shows as a window
    /// of its own: what the host is told about it instead of the main window's ops.
    pub(crate) fn hal_hosted_extra_window(&self, window: WindowId) -> bool {
        self.hal.hosted.as_ref().is_some_and(|hosted| hosted.first.is_some_and(|first| first != window))
    }

    /// The host closed one of this app's later windows: asked like a native close button.
    pub(crate) fn hal_hosted_close_request(&mut self, window_id: usize) {
        let Some(window) = self.windows.id_iter().find(|w| w.id() == window_id && self.windows[*w].is_created) else { return };
        if !self.hal_hosted_extra_window(window) { return; }
        let accept_close = std::rc::Rc::new(std::cell::Cell::new(true));
        self.call_event_handler(&Event::WindowCloseRequested(crate::event::WindowCloseRequestedEvent { window_id: window, accept_close: accept_close.clone() }));
        if accept_close.get() {
            self.windows[window].is_created = false;
            self.hal.frames.w.window_close(hal_window_id(window));
        }
    }

    /// The host dismissed this app's tray dropdown (`HostedDropdown`, `dropdown_op::DISMISS`): the
    /// app hears it as the window system's `PopupDismissed`.
    pub(crate) fn hal_hosted_popup_dismissed(&mut self, window_id: usize) {
        let Some(window) = self.windows.id_iter().find(|w| w.id() == window_id && self.windows[*w].is_created) else { return };
        self.call_event_handler(&Event::PopupDismissed(crate::event::PopupDismissedEvent { window_id: window, reason: crate::event::PopupDismissReason::FocusLost }));
    }

    /// The host's geometry for a window this app has made.
    fn hal_hosted_geom(&mut self, window: WindowId, geom: HostGeom) {
        let origin = geom.screen_origin.map(|(x, y)| [x as f32, y as f32]);
        self.hal.frames.w.window_screen_origin(hal_window_id(window), origin.unwrap_or_default(), origin.is_some());
        let [left, top, width, height] = geom.rect;
        let current = &self.windows[window].window_geom;
        if current.position == dvec2(left, top) && current.inner_size == dvec2(width, height) && current.dpi_factor == geom.dpi {
            return;
        }
        self.hal.frames.w.window_hosted_geom(hal_window_id(window), [left as f32, top as f32, width as f32, height as f32], geom.dpi as f32);
        // Apply before the following pointer message in this batch; the HAL has no
        // separate OS geometry event to wait for and must not echo an older scale.
        self.hal_window_geom(window, dvec2(left, top), dvec2(width, height), geom.dpi, window_state::RESTORE);
    }

    fn hal_hosted_swapchain(&mut self, swapchain: SharedSwapchain) {
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        {
            if let Err(error) = self.hal.hosted.as_mut().unwrap().inbox.as_mut().unwrap()
                .enqueue(crate::os::hosted_gpu::SwapchainRequest { swapchain }) {
                crate::error!("hal hosted descriptors: {error}");
            }
        }
        #[cfg(any(not(target_os = "linux"), makepad_os))]
        match swapchain.presentable_images.iter().map(image_handle).collect() {
            Ok(handles) => self.hal_hosted_install(swapchain, handles),
            Err(reason) => self.hal.frames.gap(reason),
        }
    }

    fn hal_hosted_install(&mut self, swapchain: SharedSwapchain, handles: Vec<SharedHandle>) {
        let Some(window) = self.windows.id_iter().find(|w| w.id() == swapchain.window_id && self.windows[*w].is_created) else { return };
        let hosted = self.hal.hosted.as_ref().expect("hosted client");
        if hosted.windows.get(&hal_window_id(window)).is_some_and(|old| {
            old.width == swapchain.alloc_width && old.height == swapchain.alloc_height
                && old.images.len() == swapchain.presentable_images.len()
                && old.images.iter().zip(swapchain.presentable_images.iter().zip(&handles))
                    .all(|(old, (image, handle))| old.image == image.id && {
                        #[cfg(all(target_os = "linux", not(makepad_os)))]
                        { let _ = handle; true } // PresentableImageId identifies the allocation; tickets are per delivery.
                        #[cfg(any(not(target_os = "linux"), makepad_os))]
                        { old.handle.value == handle.value }
                    })
        }) {
            return;
        }
        let images = swapchain.presentable_images.iter().zip(handles).map(|(image, handle)| {
            let texture = Texture::new_with_format(self, TextureFormat::SharedBGRAu8 {
                id: image.id, width: swapchain.alloc_width as usize, height: swapchain.alloc_height as usize, initial: true,
            });
            let id = texture.texture_id();
            self.textures[id].alloc_shared();
            let hal = self.hal.frames.external_texture(id.0, id.generation());
            self.hal.frames.w.texture_import(hal, handle.value, texture_handle::NATIVE);
            HostedImage { image: image.id, handle, texture, hal, import: ImportState::Pending, in_flight: None, #[cfg(all(target_os = "linux", not(makepad_os)))] published: 0, #[cfg(all(target_os = "linux", not(makepad_os)))] unpublished: None, warned: false }
        }).collect();
        let hosted = self.hal.hosted.as_mut().unwrap();
        let replaced = hosted.windows.insert(hal_window_id(window), HostedSwapchain {
            width: swapchain.alloc_width, height: swapchain.alloc_height, images, next: 0,
        });
        hosted.retired.extend(replaced);
        self.redraw_all();
    }

    fn hal_hosted_retry_imports(&mut self) {
        let hosted = self.hal.hosted.as_mut().expect("hosted client");
        for swapchain in hosted.windows.values_mut() {
            for image in &mut swapchain.images {
                if image.import == ImportState::Retry {
                    self.hal.frames.w.texture_import(image.hal, image.handle.value, texture_handle::NATIVE);
                    image.import = ImportState::Pending;
                }
            }
        }
    }

    /// Nonblocking: the HAL pump handles GPU completions and network wakeups even
    /// when the host is idle. The shared network drain parks this socket's messages for us.
    /// None ends the session; the bool says a batch was consumed (drain again before sleeping).
    pub(super) fn hal_hosted_poll(&mut self) -> Option<bool> {
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        self.hal_hosted_descriptors();
        let mut batch = Vec::new();
        let closed = self.stdin_drain_host_batches(&mut batch);
        let received = !batch.is_empty();
        if received { crate::memory_watchdog::note_stdin_host_message(); }
        Self::stdin_coalesce_host_batch(&mut batch);
        for msg in batch {
            if self.hal_hosted_message(msg) { return None; }
        }
        self.handle_actions();
        if closed {
            self.call_event_handler(&Event::Shutdown);
            return None;
        }
        Some(received)
    }

    fn hal_hosted_message(&mut self, msg: StudioToApp) -> bool {
        match msg {
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            StudioToApp::NativeApp(event) => {
                if let Some(inbox) = self.hal.hosted.as_mut().and_then(|h| h.inbox.as_mut()) {
                    if let Err(error) = inbox.native(event) { crate::error!("hal native descriptors: {error}"); }
                }
            }
            StudioToApp::Swapchain(swapchain) => self.hal_hosted_swapchain(swapchain),
            // The shared-image protocol presents through DrawCompleteAndFlip.
            StudioToApp::RunViewFrameRequest(_) => {},
            StudioToApp::WindowGeomChange { window_id, dpi_factor, left, top, width, height, screen_origin } => {
                if ![left, top, width, height, dpi_factor].iter().all(|v| v.is_finite())
                    || dpi_factor <= 0.0 || width < 0.0 || height < 0.0 { return false; }
                let geom = HostGeom { rect: [left, top, width, height], dpi: dpi_factor, screen_origin };
                let made = self.windows.id_iter().find(|w| w.id() == window_id && self.windows[*w].is_created);
                match made {
                    Some(window) => self.hal_hosted_geom(window, geom),
                    // Not made yet: applied when it is (`hal_hosted_create_window`).
                    None => self.hal.hosted.as_mut().unwrap().early_geom.keep(window_id, geom),
                }
            }
            StudioToApp::WindowFocus { window_id, focused } => {
                self.hal.frames.w.window_a11y_active(makepad_hal::Id::new(window_id as u32, 0), focused);
                let window = self.windows.id_iter().find(|w| w.id() == window_id);
                if let Some(window) = window {
                    self.dispatch_studio_msg(StudioToApp::WindowFocus { window_id, focused }, window, dvec2(0.0, 0.0));
                }
            }
            StudioToApp::Tick => {
                self.stdin_tick_began();
                if !self.hal_handle_platform_ops() {
                    self.call_event_handler(&Event::Shutdown);
                    return true;
                }
                if !self.hosted_frames_held() {
                    self.hal_hosted_retry_imports();
                }
                // a Tick while this app's frames fill the GPU draws nothing: its demand stands,
                // and a Tick after one of them completed draws (`hal_frames_room`)
                let room = self.hal_frames_room();
                if !room { makepad_hal::profile::count("tick held: frames on the GPU"); }
                if (room && !self.hal_beat()) || !self.hal_handle_platform_ops() {
                    self.call_event_handler(&Event::Shutdown);
                    return true;
                }
                self.hal_submit_batch();
                self.hal.hosted.as_mut().unwrap().demand_changed = true;
                self.hal_hosted_announce_demand();
                Self::send_studio_message(AppToStudio::TickDone);
            }
            // Shared dispatch preserves the host's event times, dpi override, captures,
            // cancellation, clipboard replies, keyboard, game input and custom messages.
            other => {
                let pointer = match &other {
                    StudioToApp::MouseDown(e) => Some((dvec2(e.x, e.y), false)),
                    StudioToApp::MouseMove(e) | StudioToApp::MouseMoveRelative { motion: e, .. } => Some((dvec2(e.x, e.y), true)),
                    StudioToApp::MouseUp(e) | StudioToApp::MouseCancel(e) => Some((dvec2(e.x, e.y), true)),
                    StudioToApp::Scroll(e) => Some((dvec2(e.x, e.y), false)),
                    StudioToApp::Pinch(e) => Some((dvec2(e.x, e.y), false)),
                    StudioToApp::TweakRay(e) => Some((dvec2(e.x, e.y), false)),
                    _ => None,
                };
                let (window, pos) = if let Some((abs, captured)) = pointer {
                    if self.windows.len() == 0 { return false; }
                    match self.fingers.first_mouse_button.filter(|(_, w)| captured && self.windows.is_valid(*w)) {
                        Some((_, window)) => (window, self.windows[window].window_geom.position),
                        None => self.windows.window_id_contains(abs),
                    }
                } else {
                    (self.hal.focused.or_else(|| self.windows.id_iter().next()).unwrap_or(CxWindowPool::id_zero()), dvec2(0.0, 0.0))
                };
                if pointer.is_some() {
                    if self.hal.input_ns == 0 { self.hal.input_ns = makepad_hal::clock_ns(); }
                    if matches!(&other, StudioToApp::MouseDown(_)) { self.hal.focused = Some(window); }
                }
                if let StudioToApp::TweakRay(e) = other {
                    let _origin = self.hosted_input_scope();
                    self.call_event_handler(&Event::TweakRay(TweakRayEvent {
                        abs: self.stdin_pointer_abs(dvec2(e.x, e.y), pos, window), window_id: window,
                        modifiers: e.modifiers.into_key_modifiers(), time: e.time,
                        dpi_factor: self.windows[window].window_geom.dpi_factor.max(1.0),
                        hit_widget_uids: Default::default(), hit_rect: Default::default(),
                    }));
                } else {
                    return self.dispatch_studio_msg(other, window, pos);
                }
            }
        }
        false
    }

    pub(super) fn hal_hosted_announce_demand(&mut self) {
        let Some(hosted) = self.hal.hosted.as_mut() else { return };
        let changed = std::mem::take(&mut hosted.demand_changed);
        if changed {
            self.stdin_announce_demand(&self.hal.hosted.as_ref().unwrap().timers);
        }
        // HAL completions can dirty passes without a new Draw/NextFrame request. They
        // share the same coalesced demand as the end of a Tick and worker signals. A lost GPU
        // device asks for no frames: DeviceReset repaints everything and asks again.
        if !self.hal.device_lost && self.hal_has_work() {
            self.stdin_request_frame();
        }
    }
}

#[cfg(all(target_os = "linux", not(makepad_os)))]
impl Cx {
    pub(super) fn hal_hosted_start_transport(&mut self) -> Result<(), String> {
        // Connect without waiting for Swapchain: the parent sends that metadata only after
        // it has written the FD batch. Each poll tries once until the parent listens.
        let inbox = crate::os::hosted_gpu::GpuInbox::start(&self.thread_spawner())?;
        if crate::app_main::hosted_by_window_manager() {
            self.hal.frames.w.hosted_native_bridge();
        }
        self.hal.hosted.as_mut().unwrap().inbox = Some(inbox);
        Ok(())
    }

    /// A native-layer request of the HAL's for the WM (`HostedNativeOut`): the fence fd or -1,
    /// then the request (SerBin).
    pub(crate) fn hal_hosted_native_out(&mut self, bytes: &[u8]) {
        use crate::makepad_micro_serde::DeBin;
        use std::os::fd::FromRawFd;
        let Some(fence) = bytes.get(..4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]])) else { return };
        // SAFETY: the HAL handed the fence over with into_raw_fd (taken once)
        let fence = (fence >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(fence) });
        let request = match makepad_studio_protocol::NativeAppRequest::deserialize_bin(&bytes[4..]) {
            Ok(request) => request,
            Err(error) => { crate::error!("hal native request: {error:?}"); return; }
        };
        let Some(inbox) = self.hal.hosted.as_mut().and_then(|h| h.inbox.as_mut()) else { return };
        if let Err(error) = inbox.send_native(crate::os::hosted_gpu::Outgoing { request, fence }) { crate::error!("hal native request: {error}"); }
    }

    fn hal_hosted_descriptors(&mut self) {
        let Some(inbox) = self.hal.hosted.as_mut().and_then(|h| h.inbox.as_mut()) else { return };
        let loaded = match inbox.poll() {
            Ok(loaded) => loaded,
            Err(error) => { crate::error!("hal hosted descriptors: {error}"); return; }
        };
        for bytes in inbox.take_native() {
            self.hal.frames.w.hosted_native_in(&bytes);
        }
        let session = self.hal.frames.w.session();
        for batch in loaded {
            let swapchain = batch.request.swapchain;
            let handles: Result<Vec<_>, String> = batch.images.into_iter().map(|descriptor| {
                use std::os::fd::IntoRawFd;
                let (fd, timeline, desc) = descriptor.into_parts();
                let value = makepad_hal::dmabuf::hal_dmabuf_import(session, fd.into_raw_fd(), timeline.map_or(-1, |t| t.into_raw_fd()), &desc);
                if value == 0 {
                    return Err(super::linux::dmabuf_error());
                }
                Ok(SharedHandle { value, session })
            }).collect();
            match handles {
                Ok(handles) => self.hal_hosted_install(swapchain, handles),
                Err(error) => crate::error!("hal hosted import descriptor: {error}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{EarlyGeom, HostGeom};

    #[test]
    fn hosted_input_reaches_its_window_and_ends_with_its_wire_batch() {
        use super::*;
        use crate::makepad_micro_serde::SerBin;
        use crate::studio::{KeyEvent, RemoteMouseDown, StudioToAppVec};
        use crate::window::WindowHandle;
        use std::{cell::RefCell, rc::Rc};

        let keys = Rc::new(RefCell::new(Vec::new()));
        let presses = Rc::new(RefCell::new(Vec::new()));
        let frames = Rc::new(RefCell::new(Vec::new()));
        let mut cx = Cx::new(Box::new({
            let (keys, presses, frames) = (keys.clone(), presses.clone(), frames.clone());
            move |cx, event| match event {
                Event::KeyDown(_) => keys.borrow_mut().push(cx.injected_by()),
                Event::MouseDown(e) => presses.borrow_mut().push((e.window_id, e.abs, cx.injected_by())),
                Event::NextFrame(_) => frames.borrow_mut().push(cx.injected_by()),
                _ => {}
            }
        }));
        let first = WindowHandle::new(&mut cx);
        let second = WindowHandle::new(&mut cx);
        for (window, left) in [(&first, 0.0), (&second, 100.0)] {
            let w = &mut cx.windows[window.window_id()];
            w.is_created = true;
            w.window_geom.position = dvec2(left, 0.0);
            w.window_geom.inner_size = dvec2(80.0, 60.0);
        }
        cx.hal.focused = Some(first.window_id());
        cx.hal.hosted = Some(Default::default());
        cx.platform_ops.clear();
        let open = || StudioToApp::InputOrigin { by: Some("watcher".into()) };
        let key = || StudioToApp::KeyDown(KeyEvent::default());
        let batches = [
            vec![open(), key()],
            vec![key(), open(), StudioToApp::MouseDown(RemoteMouseDown {
                x: 125.0, y: 4.0, button_raw_bits: 1, ..Default::default()
            }), StudioToApp::InputOrigin { by: None }, StudioToApp::Tick],
        ];
        cx.new_next_frame();
        for msgs in batches {
            let (batch, errors) = StudioToAppVec::decode_bin(&StudioToAppVec(msgs).serialize_bin()).unwrap();
            assert!(errors.is_empty());
            for msg in batch.0 {
                assert!(!cx.hal_hosted_message(msg));
            }
        }
        assert_eq!(*keys.borrow(), [Some("watcher".to_string()), None],
            "a missing close must expire at the wire batch boundary");
        assert_eq!(*presses.borrow(), [(second.window_id(), dvec2(25.0, 4.0), Some("watcher".into()))]);
        assert_eq!(*frames.borrow(), [None], "the following Tick belongs to the event loop");
    }

    #[test]
    fn a_size_sent_before_the_window_exists_is_applied_once_it_does() {
        let mut early = EarlyGeom::default();
        let first = HostGeom { rect: [0.0, 0.0, 800.0, 600.0], dpi: 1.0, screen_origin: None };
        let newest = HostGeom { rect: [0.0, 0.0, 1280.0, 724.0], dpi: 2.0, screen_origin: None };
        early.keep(3, first);
        early.keep(3, newest);
        early.keep(4, first);
        // window 3 is made: it gets the newest size the host sent, once
        assert_eq!(early.take(3), Some(newest));
        assert_eq!(early.take(3), None);
        assert_eq!(early.take(4), Some(first));
    }
}
