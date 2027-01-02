use relax_attr::relax;
use {
    self::super::{from_wasm::*, to_wasm::*, web_media::CxWebMedia},
    crate::{
        cx::{Cx, OsType},
        cx_api::{CxOsApi, CxOsOp, OpenUrlInPlace},
        draw_pass::{CxDrawPassParent, TickClock},
        event::{
            DragEvent, DragItem, DragResponse, DropEvent, Event, KeyModifiers, MouseDownEvent,
            MouseMoveEvent, MouseUpEvent, NetworkResponse, ScrollEvent, TextClipboardEvent,
            TimerEvent, ToWasmMsgEvent, TouchUpdateEvent,
            VideoDecodingErrorEvent, VideoPlaybackCompletedEvent, VideoPlaybackPausedEvent, VideoPlaybackPreparedEvent,
            VideoPlaybackResourcesReleasedEvent, VideoSource, VideoTextureUpdatedEvent, WebHostBytesEvent,
            WindowGeom,
        },
        file_dialogs::{
            assemble_virtual_files, FileDialog, FileDialogAction, VirtualFileData,
        },
        makepad_live_id::*,
        makepad_wasm_bridge::{FromWasm, FromWasmMsg, ToWasm, ToWasmMsg, WasmDataU8, WasmPtrU8},
        permission::{Permission, PermissionResult, PermissionStatus},
        storage::{
            StorageError, StorageEstimate, StorageList, StorageOp, StorageRequestId,
            StorageRequestKind, StorageResult, StorageStat,
        },
        thread::SignalToUI,
        ui_progress::GLOBAL_UI_PROGRESS,
        uniform_stream::UniformStream,
        HttpError, HttpProgress, HttpResponse, Vec2d,
    },
    std::{
        panic,
        sync::{Arc, Mutex},
    },
};

/// The most cores a phone-class browser sizes from: its many slow cores share a tab heap of
/// `PHONE_WEB_MEMORY_BUDGET_BYTES`, where each web worker costs an isolate and a wasm stack.
const PHONE_WEB_CPU_CORES: usize = 3;

impl Cx {
    pub(crate) fn poll_texture_readbacks(&mut self) {
        if !self.textures.1.readbacks.slots.is_empty() {
            self.validate_pending_readbacks();
            self.admit_waiting_readbacks();
            // Let JS report device loss even for tickets awaiting a producer
            // whose render commands have not reached the bridge yet.
            let registrations: Vec<_> = self.textures.1.readbacks.slots.iter()
                .filter(|slot| slot.result.ticket.0 > self.os.readback_registered_until)
                .map(|slot| slot.result.ticket).collect();
            for ticket in registrations {
                self.os.readback_registered_until = self.os.readback_registered_until.max(ticket.0);
                self.os.from_wasm(FromWasmRequestRenderTextureCapture {
                    texture_id: 0, register_only: true, ticket_lo: ticket.0 as u32,
                    ticket_hi: (ticket.0 >> 32) as u32, width: 0, height: 0,
                });
            }
            self.web_capture_texture_readbacks(None);
        }
    }

    pub(crate) fn web_capture_texture_readbacks(&mut self, pass: Option<crate::DrawPassId>) {
        use crate::texture::ReadbackError;
        if self.os.readback_device_lost {
            self.fail_pending_readbacks(ReadbackError::DeviceLost); return;
        }
        let work = self.take_readback_work(pass);
        for work in work {
            if work.width * work.height * 4 > work.reserved_bytes {
                work.completion.finish(Err(ReadbackError::Backpressure)); continue;
            }
            let ticket = work.ticket;
            let request = FromWasmRequestRenderTextureCapture {
                register_only: false,
                texture_id: work.texture_id.0, ticket_lo: ticket.0 as u32, ticket_hi: (ticket.0 >> 32) as u32,
                width: work.width, height: work.height,
            };
            self.os.texture_readbacks.push(WebTextureReadback {
                bytes: Vec::with_capacity(work.width * work.height * 4),
                received: 0, work,
            });
            self.os.from_wasm(request);
        }
    }

    fn web_texture_readback_chunk(&mut self, tw: ToWasmRenderTextureCapture) {
        use crate::texture::{ReadbackError, ReadbackTicket};
        let ticket = ReadbackTicket((tw.ticket_hi as u64) << 32 | tw.ticket_lo as u64);
        if tw.error == "device lost" {
            self.os.readback_device_lost = true;
            self.fail_pending_readbacks(ReadbackError::DeviceLost);
            for capture in self.os.texture_readbacks.drain(..) {
                capture.work.completion.finish(Err(ReadbackError::DeviceLost));
            }
            self.call_event_handler(&Event::Signal);
            return;
        }
        let Some(index) = self.os.texture_readbacks.iter().position(|capture| capture.work.ticket == ticket) else { return; };
        let capture = &mut self.os.texture_readbacks[index];
        let data = tw.data.into_vec_u8();
        let error = if !tw.error.is_empty() {
            Some(if tw.error == "allocation changed" { ReadbackError::AllocationChanged } else { ReadbackError::Failed })
        } else if tw.width != capture.work.width || tw.height != capture.work.height || tw.offset != capture.received
            || data.len() > 256 * 1024 || data.len() > (capture.work.width * capture.work.height * 4).saturating_sub(capture.received) {
            Some(ReadbackError::Failed)
        } else { None };
        if let Some(error) = error {
            self.os.texture_readbacks.remove(index).work.completion.finish(Err(error));
            self.call_event_handler(&Event::Signal);
            return;
        }
        // JS bounds the total bridge traffic per animation frame, including
        // this copy into the final allocation. Never build a second full Vec.
        capture.bytes.extend_from_slice(&data);
        capture.received += data.len();
        if tw.complete {
            let capture = self.os.texture_readbacks.remove(index);
            let result = if capture.received == capture.work.width * capture.work.height * 4 { Ok(crate::HostBuf::from_vec(capture.bytes)) } else { Err(ReadbackError::Failed) };
            capture.work.completion.finish(result);
            self.call_event_handler(&Event::Signal);
        }
    }

    fn web_key_modifiers(modifiers: u32) -> KeyModifiers {
        KeyModifiers {
            shift: modifiers & 1 != 0,
            control: modifiers & 2 != 0,
            alt: modifiers & 4 != 0,
            logo: modifiers & 8 != 0,
        }
    }

    fn web_virtual_files(
        files: Vec<WVirtualFile>,
        limits: crate::VirtualFileLimits,
    ) -> Result<Vec<crate::VirtualFile>, String> {
        assemble_virtual_files(
            files
                .into_iter()
                .map(|file| VirtualFileData {
                    name: file.name,
                    mime: file.mime,
                    bytes: file.bytes.into_vec_u8(),
                })
                .collect(),
            limits,
        )
    }

    /// Sends `bytes` on `channel` to the page that hosts this web app (its `hostBridge`);
    /// the page answers with `Event::WebHostBytes`.
    pub fn send_web_host_bytes(&mut self, channel: u32, bytes: Vec<u8>) {
        self.platform_ops.push_back(CxOsOp::SendWebHostBytes { channel, bytes });
    }

    /// Uploads the picture the hosting page holds for `slot` (a decoded `VideoFrame` or
    /// `ImageBitmap` it gave the WebGL host, announced to the app on its host bridge) into
    /// `texture`: RGBA, the picture's own size, no copy through the wasm memory. The page gets
    /// its acknowledgement for the picture either way. With no picture held, nothing happens.
    pub fn bind_external_video_frame(&mut self, slot: u32, texture: &crate::texture::Texture) {
        self.platform_ops.push_back(CxOsOp::BindExternalVideoFrame { slot, texture_id: texture.texture_id() });
    }

    /// Lets go of the picture the hosting page holds for `slot` without showing it (its
    /// stream ended, or its view closed); the page gets its acknowledgement.
    pub fn release_external_video_slot(&mut self, slot: u32) {
        self.platform_ops.push_back(CxOsOp::ReleaseExternalVideoSlot { slot });
    }

    /// The MIME type an in-memory video's container announces in its first bytes, or ""
    /// (the browser sniffs it then).
    fn web_sniff_media_mime(bytes: &[u8]) -> &'static str {
        match bytes {
            [_, _, _, _, b'f', b't', b'y', b'p', b'q', b't', ..] => "video/quicktime",
            [_, _, _, _, b'f', b't', b'y', b'p', b'M', b'4', b'A', ..] => "audio/mp4",
            [_, _, _, _, b'f', b't', b'y', b'p', ..] => "video/mp4",
            [0x1a, 0x45, 0xdf, 0xa3, ..] => "video/webm",
            [b'O', b'g', b'g', b'S', ..] => "audio/ogg",
            [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'A', b'V', b'E', ..] => "audio/wav",
            [b'I', b'D', b'3', ..] => "audio/mpeg",
            [0xff, b, ..] if b & 0xe0 == 0xe0 => "audio/mpeg",
            _ => "",
        }
    }

    fn web_file_dialog_accept(dialog: &FileDialog) -> String {
        let mut accept = Vec::<String>::new();
        for filter in &dialog.filters {
            for extension in &filter.extensions {
                let extension = extension.trim().trim_start_matches('*').trim_start_matches('.');
                if extension.is_empty() {
                    return String::new();
                }
                let extension = format!(".{extension}");
                if !accept.iter().any(|item| item.eq_ignore_ascii_case(&extension)) {
                    accept.push(extension);
                }
            }
        }
        accept.join(",")
    }

    /// The direct path stays unavailable: WebGL readback must not synchronously
    /// stall the browser's UI thread. Use `request_render_texture_capture`.
    pub fn debug_read_render_texture(
        &mut self,
        _texture: &crate::texture::Texture,
    ) -> Option<(usize, usize, Vec<u8>)> {
        None
    }

    /// Queue a WebGL2 PBO/fence readback. The bridge polls the fence on later
    /// animation frames and returns raw RGBA8 bytes without blocking this call.
    pub fn request_render_texture_capture(&mut self, texture: &crate::texture::Texture) -> bool {
        match texture.read_back(self, Default::default()) {
            Ok(ticket) => {
                self.textures.1.readbacks.legacy_waiting.retain(|pending| pending != texture);
                self.textures.1.readbacks.slots.iter_mut().find(|slot| slot.result.ticket == ticket).unwrap().legacy = true;
                true
            }
            Err(crate::texture::ReadbackError::Backpressure) => {
                self.defer_render_texture_capture(texture);
                true
            }
            Err(_) => {
                self.textures.1.readbacks.legacy_waiting.retain(|pending| pending != texture);
                false
            }
        }
    }

    #[allow(clippy::type_complexity)]
    pub fn take_render_texture_captures(
        &mut self,
    ) -> Vec<(crate::texture::TextureId, usize, usize, Vec<u8>)> {
        self.take_texture_readback_results(true).into_iter().map(|(texture_id, result)| {
            match result.data {
                Ok(bytes) => (texture_id, result.width, result.height, bytes.to_vec()),
                Err(_) => (texture_id, 0, 0, Vec::new()),
            }
        }).collect()
    }

    fn normalize_web_pathname(pathname: &str) -> String {
        let trimmed = pathname.trim();
        if trimmed.is_empty() {
            "/".to_string()
        } else if trimmed.starts_with('/') {
            trimmed.to_string()
        } else {
            format!("/{}", trimmed)
        }
    }

    fn split_web_location(url: &str) -> (String, String, String) {
        let mut input = url.trim();

        if let Some(scheme_idx) = input.find("://") {
            let after_scheme = &input[(scheme_idx + 3)..];
            input = match after_scheme.find(['/', '?', '#']) {
                Some(path_idx) => &after_scheme[path_idx..],
                None => "/",
            };
        }

        let (before_hash, hash) = match input.split_once('#') {
            Some((base, hash)) => (base, format!("#{}", hash)),
            None => (input, String::new()),
        };
        let (path, search) = match before_hash.split_once('?') {
            Some((path, query)) => (path, format!("?{}", query)),
            None => (before_hash, String::new()),
        };

        (Self::normalize_web_pathname(path), search, hash)
    }

    fn update_web_location_state(
        &mut self,
        pathname: String,
        search: String,
        hash: String,
    ) -> bool {
        let OsType::Web(params) = &mut self.os_type else {
            return false;
        };

        if params.pathname == pathname && params.search == search && params.hash == hash {
            return false;
        }

        params.pathname = pathname;
        params.search = search;
        params.hash = hash;
        true
    }

    fn set_web_a11y_enabled(&mut self, enabled: bool) {
        self.a11y_native_consumers = if enabled { makepad_a11y::consumer::OS } else { 0 };
        self.a11y.set_consumers(self.a11y_native_consumers | self.a11y_host_consumers);
        if enabled {
            // The DOM mirror starts empty even when Studio already has a tree.
            self.a11y.request_full();
            self.redraw_all();
        }
    }

    // incoming to_wasm. There is absolutely no other entrypoint
    // to general rust codeflow than this function. Only the allocators and init
    pub fn process_to_wasm(&mut self, msg_ptr: u32) -> u32 {
        let _turn = GLOBAL_UI_PROGRESS.enter_turn();
        // A panic=abort trap cannot run dispatch guards. Every JS ingress is
        // a fresh top-level dispatch, so clear the bookkeeping it may leave.
        self.reset_event_dispatch_state();
        let mut to_wasm_msg = ToWasmMsg::take_ownership(msg_ptr);
        let mut network_responses = Vec::new();
        let mut storage_responses = Vec::new();
        self.os.from_wasm = Some(FromWasmMsg::new());
        self.os.window_gpu_time.begin_turn();
        self.clipboard.forget_stale_web_paste();
        let mut to_wasm = to_wasm_msg.as_ref();
        let mut is_animation_frame = None;
        while !to_wasm.was_last_block() {
            let block_id = LiveId(to_wasm.read_u64());
            let skip = to_wasm.read_block_skip();
            match block_id {
                id!(ToWasmInit) => {
                    let tw = ToWasmInit::read_to_wasm(&mut to_wasm);
                    self.a11y.set_text_geometry_enabled(false);
                    self.set_web_a11y_enabled(tw.a11y_enabled);
                    #[cfg(target_feature = "atomics")]
                    crate::web_alloc::prefill_main_thread_cache();
                    let cores = (tw.cpu_cores as usize).max(1);
                    self.cpu_cores = if tw.browser_info.is_phone { cores.min(PHONE_WEB_CPU_CORES) } else { cores };
                    // A browser may accept a 4 GiB wasm maximum, but elastic
                    // caches must still target the 1 GiB deployment class; a
                    // phone gets the fixed phone budget regardless of what the
                    // bridge could reserve.
                    self.memory_budget_bytes = if tw.browser_info.is_phone {
                        crate::cx::PHONE_WEB_MEMORY_BUDGET_BYTES
                    } else {
                        (tw.wasm_memory_max_pages as usize)
                            .saturating_mul(64 * 1024)
                            .clamp(64 * 1024 * 1024, 1024 * 1024 * 1024)
                    };
                    // Before anything sizes from them: the budget and the pool (`Event::Startup`).
                    makepad_cpu_budget::set_web_machine_cores(self.cpu_cores);
                    let max_block = if tw.gpu_info.max_uniform_block_size == 0 {
                        65_536
                    } else {
                        tw.gpu_info.max_uniform_block_size.max(16_384)
                    };
                    self.os.uniforms.configure(tw.gpu_info.uniform_buffer_offset_alignment, max_block);
                    self.gpu_info.float_color_targets = tw.gpu_info.float_color_targets;
                    self.gpu_info.float16_blend_targets = tw.gpu_info.float16_blend_targets;
                    self.gpu_info.max_texture_size = tw.gpu_info.max_texture_size as usize;
                    self.gpu_info.max_renderbuffer_size = tw.gpu_info.max_renderbuffer_size as usize;
                    self.gpu_info.unmasked_gpu = tw.gpu_info.unmasked_gpu;
                    let backend = tw.gpu_info.backend();
                    if backend.is_none() {
                        crate::error!("the page draws with GPU backend '{}', which this build does not know: compiling for WebGL2", tw.gpu_info.backend);
                    }
                    self.os.gpu_backend = backend.unwrap_or_default();
                    self.os.gpu_caps = tw.gpu_info.caps();
                    self.gpu_backend().publish_web();
                    let webgpu = self.os.gpu_backend == WebGpuBackend::WebGpu;
                    self.gpu_info.mixed_output_passes = webgpu;
                    self.gpu_info.texture_bc7 = tw.gpu_info.texture_bc7;
                    self.gpu_info.texture_astc4x4 = tw.gpu_info.texture_astc4x4;
                    // Volume textures upload to WebGPU only (web_gl.rs).
                    let volumes = webgpu && tw.gpu_info.max_texture_3d_size > 0;
                    self.gpu_info.volume = Some(crate::texture::VolumeCaps {
                        max_dimension: if volumes { tw.gpu_info.max_texture_3d_size } else { 0 },
                        r8_unorm: volumes,
                        rgba8_unorm: volumes,
                    });
                    // The page reads `wasm_gpu_backends` and starts WebGL2 for a build whose
                    // packs are not all WGSL; a host that does not ask says WebGPU here.
                    #[cfg(makepad_precompiled_shaders)]
                    if self.os.gpu_backend == WebGpuBackend::WebGpu && !self.draw_shaders.packs.has_wgsl() {
                        crate::error!("this build's shader pack has no WGSL for some shaders and it has no shader compiler: a WebGPU page does not draw them (its host did not read wasm_gpu_backends; load it with ?backend=webgl2)");
                    }
                    self.gpu_info.init_from_info(
                        tw.gpu_info.min_uniform_vectors,
                        tw.gpu_info.vendor,
                        tw.gpu_info.renderer,
                    );
                    let use_renderstack_keyboard = tw.browser_info.use_renderstack_keyboard;
                    let mut browser_info = tw.browser_info;
                    browser_info.search = super::web_embed::page_query(browser_info.search);
                    self.os_type = browser_info.into();
                    self.xr_capabilities = tw.xr_capabilities.into();
                    let mut new_geom: WindowGeom = tw.window_info.into();
                    // A camera's frames turn upright against the picture's turn, as on a phone.
                    crate::video::set_display_rotation(new_geom.display_rotation.quarter_turns());
                    self.os.native_window_geom = new_geom.clone();
                    if let Some(id_zero) = self.windows.current_id_zero() {
                        let window = &mut self.windows[id_zero];
                        window.os_dpi_factor = Some(new_geom.dpi_factor);
                        new_geom = window.native_window_geom_to_layout(new_geom);
                        window.window_geom = new_geom.clone();
                    }
                    // The app's `script_mod` reads the safe area at Startup
                    // (`mod.widgets.SAFE_INSET_PAD_*`); a later change on the web
                    // reaches it through `display_context` alone (`Window`), as does
                    // a fold's posture and segments.
                    self.display_context.follow_window_geom(&new_geom);
                    self.os.window_geom = new_geom;
                    //self.default_inner_window_size = self.os.window_geom.inner_size;

                    // A touch browser starts without a hardware keyboard: its first real key
                    // says so (ToWasmPhysicalKeyboard). A desktop browser has one.
                    self.keyboard.use_renderstack_keyboard = use_renderstack_keyboard;
                    self.set_physical_keyboard_state(!use_renderstack_keyboard);
                    self.call_event_handler(&Event::Startup);
                    self.redraw_all();
                }

                id!(ToWasmA11yState) => {
                    let tw = ToWasmA11yState::read_to_wasm(&mut to_wasm);
                    self.set_web_a11y_enabled(tw.enabled);
                }
                id!(ToWasmA11yAction) => {
                    let tw = ToWasmA11yAction::read_to_wasm(&mut to_wasm);
                    match makepad_a11y::wire::decode_action(tw.bytes.as_slice()) {
                        Ok(request) => {
                            if let Some(window) = self
                                .windows
                                .current_id_zero()
                                .filter(|id| id.0 == tw.window as usize)
                            {
                                self.dispatch_a11y_action(window, request);
                            } else {
                                self.platform_ops.push_back(CxOsOp::A11yActionDone {
                                    req: request.req,
                                    result: makepad_a11y::ActionResult::NoSuchNode as u8,
                                    refused: None,
                                });
                            }
                        }
                        Err(error) => crate::error!("web accessibility action: {error}"),
                    }
                }
                id!(ToWasmResizeWindow) => {
                    let tw = ToWasmResizeWindow::read_to_wasm(&mut to_wasm);
                    let new_geom: WindowGeom = tw.window_info.into();
                    crate::video::set_display_rotation(new_geom.display_rotation.quarter_turns());
                    if let Some(event) = self.windows.web_resize_window_geom(
                        &mut self.os.native_window_geom,
                        &mut self.os.window_geom,
                        new_geom,
                    ) {
                        self.call_event_handler(&Event::WindowGeomChange(event));
                        self.redraw_all();
                    }
                }

                id!(ToWasmAnimationFrame) => {
                    let tw = ToWasmAnimationFrame::read_to_wasm(&mut to_wasm);
                    is_animation_frame = Some(tw.time);
                    // A page without threads: this frame may run one deferred job.
                    crate::thread::frame_jobs_new_frame();
                    if !tw.in_a_row {
                        self.os.animation_frame_ticks.pause();
                    }
                    self.os.animation_frame_ticks.tick(tw.time);
                    if self.has_pending_next_frames() {
                        self.call_next_frame_event(tw.time);
                    }
                }

                id!(ToWasmTouchUpdate) => {
                    let mut e: TouchUpdateEvent = ToWasmTouchUpdate::read_to_wasm(&mut to_wasm).into();
                    let window_id = e.window_id;
                    for touch in e.touches.iter_mut() {
                        self.dpi_override_scale(&mut touch.abs, window_id);
                    }
                    // `touchcancel` and `touchleave`: those touches were taken away, not lifted.
                    if e.touches.iter().any(|touch| touch.state == crate::event::TouchState::Cancel) {
                        let ends_internal_drag = self.drag_drop.cancel_internal_drag();
                        self.dispatch_touch_cancel(e, ends_internal_drag);
                        continue;
                    }
                    self.fingers.process_touch_update_start(e.time, &e.touches);
                    let e = Event::TouchUpdate(e);
                    self.call_event_handler(&e);
                    let e = if let Event::TouchUpdate(e) = e {
                        e
                    } else {
                        panic!()
                    };
                    self.end_touch_update(&e.touches);
                }

                id!(ToWasmMouseDown) => {
                    let mut e: MouseDownEvent = ToWasmMouseDown::read_to_wasm(&mut to_wasm).into();
                    self.dpi_override_scale(&mut e.abs, e.window_id);
                    self.fingers.process_tap_count(e.abs, e.time);
                    self.fingers.mouse_down(e.button, e.window_id);
                    self.call_event_handler(&Event::MouseDown(e))
                }

                id!(ToWasmMouseMove) => {
                    let mut e: MouseMoveEvent = ToWasmMouseMove::read_to_wasm(&mut to_wasm).into();
                    self.dpi_override_scale(&mut e.abs, e.window_id);
                    self.call_event_handler(&Event::MouseMove(e.into()));
                    self.fingers.cycle_hover_area(id!(mouse).into());
                    self.fingers.switch_captures();
                }

                id!(ToWasmMouseUp) => {
                    let mut e: MouseUpEvent = ToWasmMouseUp::read_to_wasm(&mut to_wasm).into();
                    self.dpi_override_scale(&mut e.abs, e.window_id);
                    let button = e.button;
                    self.call_event_handler(&Event::MouseUp(e.into()));
                    self.fingers.mouse_up(button);
                    self.fingers.cycle_hover_area(id!(mouse).into());
                }

                id!(ToWasmScroll) => {
                    let mut e: ScrollEvent = ToWasmScroll::read_to_wasm(&mut to_wasm).into();
                    self.dpi_override_scale(&mut e.abs, e.window_id);
                    self.call_event_handler(&Event::Scroll(e.into()));
                }

                id!(ToWasmKeyDown) => {
                    let tw = ToWasmKeyDown::read_to_wasm(&mut to_wasm);
                    self.keyboard.process_key_down(tw.key.clone().into());
                    self.call_event_handler(&Event::KeyDown(tw.key.into()));
                }

                id!(ToWasmKeyUp) => {
                    let tw = ToWasmKeyUp::read_to_wasm(&mut to_wasm);
                    self.keyboard.process_key_up(tw.key.clone().into());
                    self.call_event_handler(&Event::KeyUp(tw.key.into()));
                }

                id!(ToWasmPhysicalKeyboard) => {
                    let tw = ToWasmPhysicalKeyboard::read_to_wasm(&mut to_wasm);
                    self.update_physical_keyboard_state(tw.connected);
                }

                id!(ToWasmTextInput) => {
                    let tw = ToWasmTextInput::read_to_wasm(&mut to_wasm);
                    self.call_event_handler(&Event::TextInput(tw.into()));
                }

                id!(ToWasmGpuInventory) => {
                    let tw = ToWasmGpuInventory::read_to_wasm(&mut to_wasm);
                    let json = gpu_inventory_json(&self.gpu_inventory(), self.os.regions.store.stats());
                    self.os.from_wasm(FromWasmGpuInventory { request_id: tw.request_id, json });
                }

                id!(ToWasmTextCopy) => {
                    let e = TextClipboardEvent::default();
                    self.call_event_handler(&Event::TextCopy(e.clone()));
                    if let Some(write) = e.written() {
                        self.os.from_wasm(FromWasmTextCopyResponse {
                            response: write.text,
                            html: write.html.unwrap_or_default(),
                            markdown: write.markdown.unwrap_or_default(),
                        });
                    }
                }

                id!(ToWasmTextCut) => {
                    let e = TextClipboardEvent::default();
                    self.call_event_handler(&Event::TextCut(e.clone()));
                    if let Some(write) = e.written() {
                        self.os.from_wasm(FromWasmTextCopyResponse {
                            response: write.text,
                            html: write.html.unwrap_or_default(),
                            markdown: write.markdown.unwrap_or_default(),
                        });
                    }
                }

                id!(ToWasmPasteFlavours) => {
                    let tw = ToWasmPasteFlavours::read_to_wasm(&mut to_wasm);
                    let some = |s: String| Some(s).filter(|s| !s.is_empty());
                    self.clipboard.web_paste = Some(crate::clipboard_read::ClipboardContent {
                        supported: true,
                        text: some(tw.text),
                        html: some(tw.html),
                        markdown: some(tw.markdown),
                        ..Default::default()
                    });
                    // The page's answer to a read it was asked for: the reads go out next frame.
                    if std::mem::take(&mut self.clipboard.web_reading) {
                        self.new_next_frame();
                    }
                }

                id!(ToWasmGpuFrameTimes) => {
                    let tw = ToWasmGpuFrameTimes::read_to_wasm(&mut to_wasm);
                    self.os.window_gpu_time.completed(&tw.times);
                    for (start, ms) in tw.starts.iter().zip(&tw.times) {
                        self.os.gpu_timer_frame += 1;
                        let frame = self.os.gpu_timer_frame;
                        crate::gpu_frame_timer::record_pass(frame, "frame", start / 1000.0, (start + ms) / 1000.0);
                        crate::gpu_frame_timer::finish_frame(frame);
                    }
                }

                id!(ToWasmModuleLinked) => {
                    let tw = ToWasmModuleLinked::read_to_wasm(&mut to_wasm);
                    super::wasm_link::linked(tw.request_id, tw.slots, tw.error);
                }

                id!(ToWasmStorageResult) => {
                    let tw = ToWasmStorageResult::read_to_wasm(&mut to_wasm);
                    let request_id = StorageRequestId(
                        tw.request_id_lo as u64 | ((tw.request_id_hi as u64) << 32),
                    );
                    let Some(op) = StorageOp::from_u32(tw.op) else {
                        if let Some(response) = self.finish_web_storage_protocol_error(
                            request_id,
                            format!("storage response had unknown operation {}", tw.op),
                        ) {
                            storage_responses.push(response);
                        }
                        to_wasm.block_skip(skip);
                        continue;
                    };
                    let result = if !tw.error.is_empty() {
                        Err(if tw.error_kind == 1 {
                            StorageError::QuotaExceeded(tw.error)
                        } else {
                            StorageError::Backend(tw.error)
                        })
                    } else {
                        Ok(match op {
                            StorageOp::Get | StorageOp::GetRange => StorageResult::Value(
                                tw.found.then(|| tw.value.into_vec_u8()),
                            ),
                            StorageOp::Set | StorageOp::Delete => StorageResult::Unit,
                            StorageOp::List => StorageResult::List(StorageList {
                                keys: tw.keys,
                                next_cursor: tw.has_next.then_some(tw.next),
                            }),
                            StorageOp::Stat => StorageResult::Stat(tw.found.then_some(
                                StorageStat {
                                    len: tw.length_lo as u64
                                        | ((tw.length_hi as u64) << 32),
                                },
                            )),
                            StorageOp::Estimate => StorageResult::Estimate(StorageEstimate {
                                usage: tw.usage_lo as u64 | ((tw.usage_hi as u64) << 32),
                                quota: tw.quota_lo as u64 | ((tw.quota_hi as u64) << 32),
                            }),
                        })
                    };
                    if let Some(response) =
                        self.finish_web_storage_request(request_id, op, result)
                    {
                        storage_responses.push(response);
                    }
                }
                id!(ToWasmGpuCompletion) => {
                    let tw=ToWasmGpuCompletion::read_to_wasm(&mut to_wasm);
                    let serial=tw.serial_lo as u64|((tw.serial_hi as u64)<<32);
                    if self.os.completion_pending==serial {
                        self.os.completion_pending=0;
                        // No event, as on native: it would visit every widget after every frame.
                        // Who waits for a frame asks `frame_completion_serial`.
                        if tw.success {
                            self.textures.1.serials.complete(serial);
                            self.poll_texture_lifetimes();
                        }
                    }
                }
                id!(ToWasmRenderTextureCapture) => {
                    let tw = ToWasmRenderTextureCapture::read_to_wasm(&mut to_wasm);
                    if tw.ticket_lo != 0 || tw.ticket_hi != 0 {
                        self.web_texture_readback_chunk(tw);
                        continue;
                    }
                    if tw.error.is_empty() {
                        if let Some(texture_id) = self.textures.id_at_index(tw.texture_id) {
                            self.os.render_texture_captures.push((
                                texture_id,
                                tw.width,
                                tw.height,
                                tw.data.into_vec_u8(),
                            ));
                            self.redraw_all();
                        }
                    } else {
                        crate::error!("web render texture capture failed: {}", tw.error);
                        if let Some(texture_id) = self.textures.id_at_index(tw.texture_id) {
                            // Wake the waiting owner immediately. Zero geometry is
                            // the existing capture tuple's unambiguous failure form.
                            self.os.render_texture_captures.push((
                                texture_id,
                                0,
                                0,
                                Vec::new(),
                            ));
                            self.redraw_all();
                        }
                    }
                }

                id!(ToWasmSignal) => {
                    let tw = ToWasmSignal::read_to_wasm(&mut to_wasm);
                    if tw.flags & (1 | 4) != 0 {
                        self.handle_media_signals();
                        self.handle_script_signals();
                    }
                    if tw.flags & 1 != 0 {
                        // the signal hooks run first in it
                        self.call_event_handler(&Event::Signal);
                    } else if tw.flags & 8 != 0 {
                        self.run_signal_hooks();
                    }
                    if tw.flags & (1 | 4) != 0 {
                        self.dispatch_network_runtime_events();
                    }
                    if tw.flags & 2 != 0 {
                        self.pump_action_receiver_if_started();
                    }
                }

                id!(ToWasmAppLifecycle) => {
                    let tw = ToWasmAppLifecycle::read_to_wasm(&mut to_wasm);
                    match tw.state {
                        0 => {
                            self.call_event_handler(&Event::Foreground);
                            self.redraw_all();
                        }
                        1 => {
                            self.call_event_handler(&Event::Background);
                        }
                        2 => {
                            self.call_event_handler(&Event::Pause);
                        }
                        3 => {
                            self.call_event_handler(&Event::Resume);
                            self.redraw_all();
                        }
                        4 => {
                            self.call_event_handler(&Event::Shutdown);
                            self.close_task_pool();
                            self.thread_spawner.close_runtime();
                        }
                        _ => {}
                    }
                }

                id!(ToWasmTimerFired) => {
                    let tw = ToWasmTimerFired::read_to_wasm(&mut to_wasm);
                    let e = TimerEvent {
                        timer_id: tw.timer_id as u64,
                        time: None,
                    };
                    self.handle_script_timer(&e);
                    self.call_event_handler(&Event::Timer(e));
                }

                id!(ToWasmWindowGotFocus) => {
                    self.call_window_zero_focus_event(true);
                }

                id!(ToWasmWindowLostFocus) => {
                    self.call_window_zero_focus_event(false);
                }

                id!(ToWasmRedrawAll) => {
                    self.redraw_all();
                }

                id!(ToWasmGpuReset) => {
                    // Nothing of the old context survived: every resource is
                    // rebuilt from its CPU-side description on the next
                    // paint, and the readbacks the loss failed may run again.
                    self.webgl_forget_gpu_resources();
                    self.os.readback_device_lost = false;
                    self.call_event_handler(&Event::GpuReset);
                    self.redraw_all();
                }

                id!(ToWasmInstanceUploadFailed) => {
                    let failed = ToWasmInstanceUploadFailed::read_to_wasm(&mut to_wasm);
                    self.webgl_instance_upload_failed(failed);
                }

                id!(ToWasmWebGLShadersDone) => {
                    let tw = ToWasmWebGLShadersDone::read_to_wasm(&mut to_wasm);
                    self.os.webgl_shaders_pending =
                        self.os.webgl_shaders_pending.saturating_sub(tw.count);
                    self.os.webgl_shaders_waiting =
                        self.os.webgl_shaders_waiting.saturating_sub(tw.waited);
                    if tw.count > 0 {
                        self.repaint_incomplete_passes();
                    }
                }

                id!(ToWasmWebGLShadersLinked) => {
                    let tw = ToWasmWebGLShadersLinked::read_to_wasm(&mut to_wasm);
                    self.os.webgl_shaders_waiting += tw.count;
                    if tw.count > 0 {
                        self.repaint_incomplete_passes();
                    }
                }

                id!(ToWasmPaintDirty) => {
                    if let Some(window_id) = self.windows.current_id_zero() {
                        if let Some(main_pass_id) = self.windows[window_id].main_pass_id {
                            self.passes[main_pass_id].paint_dirty = true;
                        }
                    }
                }

                id!(ToWasmLiveFileChange) => {
                    let tw = ToWasmLiveFileChange::read_to_wasm(&mut to_wasm);
                    self.script_data
                        .live_reload
                        .queue_file_change(tw.file_name, tw.content);
                }

                id!(ToWasmLocationChange) => {
                    let tw = ToWasmLocationChange::read_to_wasm(&mut to_wasm);
                    if self.update_web_location_state(tw.pathname, tw.search, tw.hash) {
                        self.call_event_handler(&Event::Signal);
                    }
                }

                id!(ToWasmFileDrag) => {
                    let tw = ToWasmFileDrag::read_to_wasm(&mut to_wasm);
                    let mut abs = if tw.left {
                        crate::dvec2(-100000.0, -100000.0)
                    } else {
                        crate::dvec2(tw.x, tw.y)
                    };
                    if let Some(window_id) = self.windows.current_id_zero() {
                        self.dpi_override_scale(&mut abs, window_id);
                    }
                    let items = (0..tw.file_count)
                        .map(|_| {
                            DragItem::VirtualFile(crate::VirtualFile {
                                name: String::new(),
                                mime: String::new(),
                                bytes: Arc::from(Vec::<u8>::new()),
                                size: 0,
                            })
                        })
                        .collect();
                    self.call_event_handler(&Event::Drag(DragEvent {
                        window_id: self.windows.current_id_zero().unwrap_or(crate::window::WindowId(0, 0)),
                        modifiers: Self::web_key_modifiers(tw.modifiers),
                        handled: Arc::new(Mutex::new(false)),
                        abs,
                        items: Arc::new(items),
                        response: Arc::new(Mutex::new(DragResponse::None)),
                    }));
                    self.drag_drop.cycle_drag();
                    if tw.left {
                        self.call_event_handler(&Event::DragEnd);
                        self.drag_drop.cycle_drag();
                    }
                }

                id!(ToWasmFileDrop) => {
                    let tw = ToWasmFileDrop::read_to_wasm(&mut to_wasm);
                    match Self::web_virtual_files(tw.files, self.file_dialogs.limits()) {
                        Ok(files) => {
                            let mut abs = crate::dvec2(tw.x, tw.y);
                            if let Some(window_id) = self.windows.current_id_zero() {
                                self.dpi_override_scale(&mut abs, window_id);
                            }
                            self.call_event_handler(&Event::Drop(DropEvent {
                                window_id: self.windows.current_id_zero().unwrap_or(crate::window::WindowId(0, 0)),
                                modifiers: Self::web_key_modifiers(tw.modifiers),
                                handled: Arc::new(Mutex::new(false)),
                                abs,
                                items: Arc::new(
                                    files.into_iter().map(DragItem::VirtualFile).collect(),
                                ),
                            }));
                            self.drag_drop.cycle_drag();
                        }
                        Err(error) => crate::error!("web file drop rejected: {error}"),
                    }
                    self.call_event_handler(&Event::DragEnd);
                    self.drag_drop.cycle_drag();
                }

                id!(ToWasmFileDropError) => {
                    let tw = ToWasmFileDropError::read_to_wasm(&mut to_wasm);
                    crate::error!("web file drop rejected: {}", tw.error);
                    self.call_event_handler(&Event::DragEnd);
                    self.drag_drop.cycle_drag();
                }

                id!(ToWasmFileDialogResult) => {
                    let tw = ToWasmFileDialogResult::read_to_wasm(&mut to_wasm);
                    let id = LiveId::from_lo_hi(tw.id_lo, tw.id_hi);
                    let pending = self.file_dialogs.finish(id);
                    let limits = pending
                        .as_ref()
                        .map(|pending| pending.limits)
                        .unwrap_or_else(|| self.file_dialogs.limits());
                    if pending.is_none() {
                        crate::error!("web file dialog returned unknown id {:?}", id);
                    }
                    let action = if tw.cancelled || !tw.error.is_empty() {
                        if !tw.error.is_empty() {
                            crate::error!("web file dialog failed: {}", tw.error);
                        }
                        FileDialogAction::FileCancelled { id }
                    } else {
                        match Self::web_virtual_files(tw.files, limits) {
                            Ok(files) if !files.is_empty() => {
                                FileDialogAction::FileLoaded { id, files }
                            }
                            Ok(_) => FileDialogAction::FileCancelled { id },
                            Err(error) => {
                                crate::error!("web file dialog rejected: {error}");
                                FileDialogAction::FileCancelled { id }
                            }
                        }
                    };
                    self.action(action);
                    self.handle_actions();
                }

                id!(ToWasmHTTPResponse) => {
                    let tw = ToWasmHTTPResponse::read_to_wasm(&mut to_wasm);
                    network_responses.push(NetworkResponse::HttpResponse {
                        request_id: LiveId::from_lo_hi(tw.request_id_lo, tw.request_id_hi),
                        response: HttpResponse::from_header_string(
                            LiveId::from_lo_hi(tw.metadata_id_lo, tw.metadata_id_hi),
                            tw.status as u16,
                            tw.headers,
                            Some(tw.body.into_vec_u8()),
                        ),
                    });
                }

                id!(ToWasmHttpRequestError) => {
                    let tw = ToWasmHttpRequestError::read_to_wasm(&mut to_wasm);
                    network_responses.push(NetworkResponse::HttpError {
                        request_id: LiveId::from_lo_hi(tw.request_id_lo, tw.request_id_hi),
                        error: HttpError {
                            metadata_id: LiveId::from_lo_hi(tw.metadata_id_lo, tw.metadata_id_hi),
                            message: tw.error,
                        },
                    });
                }

                id!(ToWasmHttpResponseProgress) => {
                    let tw = ToWasmHttpResponseProgress::read_to_wasm(&mut to_wasm);
                    network_responses.push(NetworkResponse::HttpProgress {
                        request_id: LiveId::from_lo_hi(tw.request_id_lo, tw.request_id_hi),
                        progress: HttpProgress {
                            loaded: tw.loaded as u64,
                            total: tw.total as u64,
                        },
                    });
                }

                id!(ToWasmHttpUploadProgress) => {
                    let tw = ToWasmHttpUploadProgress::read_to_wasm(&mut to_wasm);
                    network_responses.push(NetworkResponse::HttpProgress {
                        request_id: LiveId::from_lo_hi(tw.request_id_lo, tw.request_id_hi),
                        progress: HttpProgress {
                            loaded: tw.loaded as u64,
                            total: tw.total as u64,
                        },
                    });
                }
                id!(ToWasmPermissionResult) => {
                    let tw = ToWasmPermissionResult::read_to_wasm(&mut to_wasm);
                    let permission = match tw.permission.as_str() {
                        "microphone" => Permission::AudioInput,
                        "camera" => Permission::Camera,
                        "geolocation" => Permission::Location,
                        _ => {
                            crate::log!("Unknown web permission: {}", tw.permission);
                            continue;
                        }
                    };
                    let status = match tw.status {
                        0 => PermissionStatus::NotDetermined,
                        1 => PermissionStatus::Granted,
                        2 => PermissionStatus::DeniedCanRetry,
                        3 => PermissionStatus::DeniedPermanent,
                        _ => PermissionStatus::DeniedPermanent,
                    };
                    self.call_event_handler(&Event::PermissionResult(PermissionResult {
                        permission,
                        request_id: tw.request_id as i32,
                        status,
                    }));
                }
                id!(ToWasmLocationUpdate) => {
                    let tw = ToWasmLocationUpdate::read_to_wasm(&mut to_wasm);
                    self.call_event_handler(&Event::LocationUpdate(
                        crate::event::LocationUpdateEvent {
                            lon: tw.lon,
                            lat: tw.lat,
                            accuracy_m: tw.accuracy_m,
                            altitude_m: tw.altitude_m,
                            speed_mps: tw.speed_mps,
                            heading_deg: tw.heading_deg,
                            time: tw.time,
                        },
                    ));
                }
                id!(ToWasmLocationError) => {
                    let tw = ToWasmLocationError::read_to_wasm(&mut to_wasm);
                    let error = if tw.code == 1 {
                        crate::event::LocationErrorEvent::PermissionDenied
                    } else {
                        crate::event::LocationErrorEvent::Unavailable(tw.message)
                    };
                    self.call_event_handler(&Event::LocationError(error));
                }
                /*
                id!(ToWasmWebSocketClose) => {
                    let tw = ToWasmWebSocketClose::read_to_wasm(&mut to_wasm);
                    network_responses.push(NetworkResponseEvent{
                        request_id: LiveId::from_lo_hi(tw.request_id_lo, tw.request_id_hi),
                        response: NetworkResponse::WebSocketClose
                    });
                }

                id!(ToWasmWebSocketOpen) => {
                    let tw = ToWasmWebSocketOpen::read_to_wasm(&mut to_wasm);
                    network_responses.push(NetworkResponseEvent{
                        request_id: LiveId::from_lo_hi(tw.request_id_lo, tw.request_id_hi),
                        response: NetworkResponse::WebSocketOpen
                    });
                }

                id!(ToWasmWebSocketError) => {
                    let tw = ToWasmWebSocketError::read_to_wasm(&mut to_wasm);
                    network_responses.push(NetworkResponseEvent{
                        request_id: LiveId::from_lo_hi(tw.request_id_lo, tw.request_id_hi),
                        response: NetworkResponse::WebSocketError(tw.error)
                    });
                }
                id!(ToWasmWebSocketString) => {
                    let tw = ToWasmWebSocketString::read_to_wasm(&mut to_wasm);
                    network_responses.push(NetworkResponseEvent{
                        request_id: LiveId::from_lo_hi(tw.request_id_lo, tw.request_id_hi),
                        response: NetworkResponse::WebSocketString(tw.data)
                    });
                }
                id!(ToWasmWebSocketBinary) => {
                    let tw = ToWasmWebSocketBinary::read_to_wasm(&mut to_wasm);
                    network_responses.push(NetworkResponseEvent{
                        request_id: LiveId::from_lo_hi(tw.request_id_lo, tw.request_id_hi),
                        response: NetworkResponse::WebSocketBinary(tw.data.into_vec_u8())
                    });
                }*/
                id!(ToWasmVideoPlaybackPrepared) => {
                    let tw = ToWasmVideoPlaybackPrepared::read_to_wasm(&mut to_wasm);
                    let video_id = LiveId::from_lo_hi(tw.video_id_lo, tw.video_id_hi);
                    let duration = (tw.duration_lo as u128) | ((tw.duration_hi as u128) << 32);
                    self.call_event_handler(&Event::VideoPlaybackPrepared(
                        VideoPlaybackPreparedEvent {
                            video_id,
                            video_width: tw.video_width,
                            video_height: tw.video_height,
                            duration,
                            is_seekable: duration > 0,
                            video_tracks: if tw.video_width > 0 && tw.video_height > 0 {
                                vec!["video".to_string()]
                            } else {
                                vec![]
                            },
                            audio_tracks: vec!["audio".to_string()],
                        },
                    ));
                }

                id!(ToWasmVideoTextureUpdated) => {
                    let tw = ToWasmVideoTextureUpdated::read_to_wasm(&mut to_wasm);
                    let video_id = LiveId::from_lo_hi(tw.video_id_lo, tw.video_id_hi);
                    let current_position_ms =
                        (tw.current_position_lo as u128) | ((tw.current_position_hi as u128) << 32);
                    self.call_event_handler(&Event::VideoTextureUpdated(
                        VideoTextureUpdatedEvent {
                            video_id,
                            current_position_ms,
                            yuv: crate::event::video_playback::VideoYuvMetadata {
                                enabled: false,
                                matrix: 0.0,
                                biplanar: false,
                                full_range: false,
                                rotation_steps: 0.0,
                            external: false,
                            array: false,
                            },
                        rgba_gl_2d: false,
                        },
                    ));
                    // A source without a picture changed no texture.
                    if !tw.audio_only {
                        self.redraw_all();
                    }
                }

                id!(ToWasmVideoPlaybackCompleted) => {
                    let tw = ToWasmVideoPlaybackCompleted::read_to_wasm(&mut to_wasm);
                    let video_id = LiveId::from_lo_hi(tw.video_id_lo, tw.video_id_hi);
                    self.call_event_handler(&Event::VideoPlaybackCompleted(
                        VideoPlaybackCompletedEvent { video_id },
                    ));
                }

                id!(ToWasmVideoPlaybackPaused) => {
                    let tw = ToWasmVideoPlaybackPaused::read_to_wasm(&mut to_wasm);
                    let video_id = LiveId::from_lo_hi(tw.video_id_lo, tw.video_id_hi);
                    self.call_event_handler(&Event::VideoPlaybackPaused(
                        VideoPlaybackPausedEvent { video_id },
                    ));
                }

                id!(ToWasmVideoDecodingError) => {
                    let tw = ToWasmVideoDecodingError::read_to_wasm(&mut to_wasm);
                    let video_id = LiveId::from_lo_hi(tw.video_id_lo, tw.video_id_hi);
                    self.call_event_handler(&Event::VideoDecodingError(
                        VideoDecodingErrorEvent { video_id, error: tw.error },
                    ));
                }

                id!(ToWasmVideoPlaybackResourcesReleased) => {
                    let tw = ToWasmVideoPlaybackResourcesReleased::read_to_wasm(&mut to_wasm);
                    let video_id = LiveId::from_lo_hi(tw.video_id_lo, tw.video_id_hi);
                    self.call_event_handler(&Event::VideoPlaybackResourcesReleased(
                        VideoPlaybackResourcesReleasedEvent { video_id },
                    ));
                }

                id!(ToWasmHostBytes) => {
                    let tw = ToWasmHostBytes::read_to_wasm(&mut to_wasm);
                    self.call_event_handler(&Event::WebHostBytes(WebHostBytesEvent {
                        channel: tw.channel,
                        bytes: tw.bytes.into_vec_u8(),
                    }));
                }
                id!(ToWasmPointerLockChanged) => {
                    let tw = ToWasmPointerLockChanged::read_to_wasm(&mut to_wasm);
                    self.call_event_handler(&Event::MousePointerLockChanged(tw.locked));
                }
                id!(ToWasmPeerResourceMode) => {
                    let tw = ToWasmPeerResourceMode::read_to_wasm(&mut to_wasm);
                    self.os.offline_resources_only = tw.offline_only;
                }
                id!(ToWasmProvideDependency) => {
                    let tw = ToWasmProvideDependency::read_to_wasm(&mut to_wasm);
                    self.provide_peer_dependency(&tw.path, std::rc::Rc::new(tw.bytes.into_vec_u8()));
                }
                id!(ToWasmAudioDeviceList) => {
                    let tw = ToWasmAudioDeviceList::read_to_wasm(&mut to_wasm);
                    self.os.web_audio().lock().unwrap_or_else(|e| e.into_inner()).to_wasm_audio_device_list(tw);
                }
                id!(ToWasmMidiPortList) => {
                    let tw = ToWasmMidiPortList::read_to_wasm(&mut to_wasm);
                    self.os
                        .web_midi()
                        .lock()
                        .unwrap()
                        .to_wasm_midi_port_list(tw);
                }
                id!(ToWasmMidiInputData) => {
                    let tw = ToWasmMidiInputData::read_to_wasm(&mut to_wasm);
                    self.os
                        .web_midi()
                        .lock()
                        .unwrap()
                        .to_wasm_midi_input_data(tw);
                }
                msg_id => {
                    // swap the message into an event to avoid a copy
                    let offset = to_wasm.u32_offset;
                    drop(to_wasm);
                    let event = Event::ToWasmMsg(ToWasmMsgEvent {
                        id: msg_id,
                        msg: to_wasm_msg,
                        offset,
                    });
                    self.call_event_handler(&event);
                    // and swap it back
                    if let Event::ToWasmMsg(ToWasmMsgEvent { msg, .. }) = event {
                        to_wasm_msg = msg
                    } else {
                        panic!()
                    };
                    to_wasm = to_wasm_msg.as_ref();
                }
            };
            to_wasm.block_skip(skip);
        }

        if let Some(time) = is_animation_frame {
            if self.need_redrawing() {
                self.call_draw_event(time);
            }
            // Frame completion is polled by the frame loop, not left to the
            // application: the upload budget frees a draw item's previous
            // buffer only once the GPU is past its last draw, so a serial
            // that is never polled turns the budget into a count of every
            // upload (an animated scene filled it within seconds and every
            // draw was refused from then on). Once before the repaint, so this
            // frame's collection sees the last completion, and once after, so
            // this frame's fence is issued at once.
            let timing = self.os.window_gpu_time.requested.get() || crate::gpu_frame_timer::enabled();
            if timing != self.os.gpu_timer_on {
                self.os.gpu_timer_on = timing;
                self.os.from_wasm(FromWasmGpuFrameTimer { on: timing });
            }
            self.poll_texture_lifetimes();
            // Draw-event teardown may have freed passes/lists/resources. Drain
            // them before computing and encoding this frame's pass graph.
            self.retire_webgl_resources();
            self.handle_repaint(time);
            self.poll_texture_lifetimes();
            // The script heap's collection, once a frame when it is due, as
            // the desktop loop runs it (the web loop never collected).
            let rerun = std::mem::take(&mut self.gc_after_draw);
            if rerun {
                self.report_live_shader_switches();
            }
            self.with_vm(|vm| {
                if rerun || vm.heap().needs_gc() {
                    vm.gc();
                }
            });
        }

        if network_responses.len() != 0 {
            self.handle_script_network_events(&network_responses);
            self.call_event_handler(&Event::NetworkResponses(network_responses));
        }

        if !storage_responses.is_empty() {
            self.call_event_handler(&Event::Storage(storage_responses));
        }

        self.run_live_edit_if_needed("web");

        self.handle_platform_ops();
        let takes_text = self.keyboard.key_focus_takes_text();
        if takes_text != self.os.last_key_focus_takes_text {
            self.os.last_key_focus_takes_text = takes_text;
            self.os.from_wasm(FromWasmKeyFocusTakesText { takes_text });
        }
        self.handle_media_signals();
        // Animation frames already retired before repaint. Their uploads still
        // borrow CPU texture data until JS consumes this batch.
        if is_animation_frame.is_none() {
            self.retire_webgl_resources();
        }

        let wants_animation_frame = self.any_passes_dirty()
            || self.need_redrawing()
            || self.has_pending_next_frames()
            || self.demo_time_repaint
            || self.has_pending_webgl_resource_retirements()
            || self.staged_uploads_pending();
        let ticks = self.os.animation_frame_ticks;
        if wants_animation_frame {
            self.os.from_wasm(FromWasmRequestAnimationFrame {});
        } else if let Some(at) = self.time_repaint_tick_wake(ticks.last, ticks.interval) {
            // The browser often serves this from the display frame it's asked in, where the frame isn't due
            // yet, so it asks again and lands on its own display frame.
            self.os.from_wasm(FromWasmRequestAnimationFrameAt { at });
        }

        //return wasm pointer to caller
        self.os.from_wasm.take().unwrap().release_ownership()
    }

    pub fn handle_repaint(&mut self, time: f64) {
        self.webgl_staged_uploads();
        // Record pass commands until the last draw has finished growing the stream.
        self.os.uniforms.begin_frame();
        self.os.frame_cmds.clear();
        std::mem::swap(self.os.from_wasm.as_mut().unwrap(), &mut self.os.frame_cmds);
        let submitted_before = self.frame_submission_serial();
        let mut passes_todo = Vec::new();

        self.compute_pass_repaint_order(&mut passes_todo, time, self.os.animation_frame_ticks.interval);
        self.repaint_id += 1;
        GLOBAL_UI_PROGRESS.note_repaint(self.repaint_id);
        let pass_time = self.pass_time(time);
        for draw_pass_id in &passes_todo {
            let uniforms_gen = self.next_uniform_gen();
            self.passes[*draw_pass_id].set_time(pass_time, uniforms_gen);
            match self.passes[*draw_pass_id].parent.clone() {
                CxDrawPassParent::Xr => {}
                CxDrawPassParent::Window(window_id) => {
                    // ONE canvas: only window zero paints. A second window's
                    // pass is recorded but never presented (see CreateWindow
                    // below) — settled here, so it neither errors nor keeps
                    // requesting frames.
                    if self.windows.current_id_zero() == Some(window_id) {
                        self.draw_pass_to_canvas(*draw_pass_id);
                    } else {
                        self.passes[*draw_pass_id].paint_dirty = false;
                    }
                }
                CxDrawPassParent::DrawPass(_) => {
                    //let dpi_factor = self.get_delegated_dpi_factor(parent_pass_id);
                    self.draw_pass_to_texture(*draw_pass_id);
                }
                CxDrawPassParent::None => {
                    self.draw_pass_to_texture(*draw_pass_id);
                }
            }
        }
        self.webgpu_prewarm_shaders();
        std::mem::swap(self.os.from_wasm.as_mut().unwrap(), &mut self.os.frame_cmds);
        if !self.os.uniforms.is_empty() {
            let data = WasmPtrU8::new(self.os.uniforms.as_bytes());
            self.os.from_wasm(FromWasmUploadUniformStream { data });
        }
        if self.os.pre_pass_uploads.data_len() > 1 {
            self.os.flush_pre_pass_uploads();
            self.os.from_wasm(FromWasmFlushInstanceUploads {});
        }
        self.os.from_wasm.as_mut().unwrap().append_from(&self.os.frame_cmds);
        self.os.frame_cmds.clear();
        // The instance store's frame closes once per repaint that submitted: a closed slab
        // starts evacuating at one end_frame and drops what stayed behind at the next.
        if self.frame_submission_serial() > submitted_before {
            self.webgl_instance_frame_end();
        }
    }

    // empty stub
    pub fn event_loop<F>(&mut self, mut _event_handler: F)
    where
        F: FnMut(&mut Cx, Event),
    {
    }

    fn handle_platform_ops(&mut self) {
        self.native_layer_retire();
        while let Some(op) = self.platform_ops.pop_front() {
            match op {
                CxOsOp::OpenUrl { url, in_place } => {
                    self.os.from_wasm(FromWasmOpenUrl {
                        url,
                        in_place: matches!(in_place, OpenUrlInPlace::Yes),
                    });
                }
                CxOsOp::BrowserUpdateUrl { url, replace } => {
                    let (pathname, search, hash) = Self::split_web_location(&url);
                    self.update_web_location_state(pathname, search, hash);
                    self.os.from_wasm(FromWasmBrowserUpdateUrl { url, replace });
                }
                CxOsOp::BrowserHistoryGo(delta) => {
                    self.os.from_wasm(FromWasmBrowserHistoryGo { delta: delta as f64 });
                }
                CxOsOp::CreateWindow(window_id) => {
                    let title = {
                        let window = &mut self.windows[window_id];
                        window.create_title.clone()
                    };
                    // The browser gives an app one canvas, so the platform
                    // has one window: a second `Window` is NOT created — it
                    // never becomes `is_created`, its pass never paints —
                    // and that is said once. `OsType::is_single_window` says
                    // it up front, so an app hosts that surface in-page
                    // instead of asking.
                    if self.windows.current_id_zero().is_some_and(|zero| zero != window_id) {
                        if !self.os.second_window_reported {
                            self.os.second_window_reported = true;
                            crate::log!(
                                "web: one canvas, one window — {:?} {title:?} is not created (OsType::is_single_window)",
                                window_id
                            );
                        }
                        continue;
                    }

                    self.os.from_wasm(FromWasmSetDocumentTitle { title });

                    let event = self.windows.web_create_window_geom(
                        window_id,
                        &self.os.native_window_geom,
                        &mut self.os.window_geom,
                    );
                    self.call_event_handler(&Event::WindowGeomChange(event));

                    self.windows[window_id].is_created = true;
                    self.redraw_all();
                }
                CxOsOp::CreatePopupWindow {
                    window_id,
                    parent_window_id,
                    position,
                    size,
                    grab_keyboard,
                } => {
                    let parent_os_dpi = self.windows[parent_window_id].os_dpi_factor;
                    let mut geom = self.os.window_geom.clone();
                    geom.position = position;
                    geom.inner_size = size;
                    geom.outer_size = size;
                    let window = &mut self.windows[window_id];
                    window.os_dpi_factor = parent_os_dpi;
                    window.window_geom = geom;
                    window.is_popup = true;
                    window.popup_parent = Some(parent_window_id);
                    window.popup_position = Some(position);
                    window.popup_size = Some(size);
                    window.popup_grab_keyboard = grab_keyboard;
                    window.is_created = true;
                }
                CxOsOp::LockMousePointer(lock) => {
                    self.os.from_wasm(FromWasmLockMousePointer { lock });
                }
                CxOsOp::FullscreenWindow(_window_id) => {
                    self.os.from_wasm(FromWasmFullScreen {});
                }
                CxOsOp::NormalizeWindow(_window_id) => {
                    self.os.from_wasm(FromWasmNormalScreen {});
                }
                CxOsOp::SetWindowTitle(_window_id, title) => {
                    self.os.from_wasm(FromWasmSetDocumentTitle { title });
                }
                CxOsOp::SetNativeAppearance(_) => {}
                CxOsOp::SetAppBadge(_) => {
                    static SAID: std::sync::Once = std::sync::Once::new();
                    SAID.call_once(|| crate::log!("app icon badges are unsupported on web"));
                }
                CxOsOp::RequestAttention => {}
                CxOsOp::PostNotification(_) | CxOsOp::RemoveNotification(_) => {}
                CxOsOp::BoostFrameRate => {}
                CxOsOp::CancelQuit => {}
                CxOsOp::SetWindowVisuals(_, _) => {}
                CxOsOp::XrStartPresenting => {
                    self.os.from_wasm(FromWasmXrStartPresenting {});
                }
                CxOsOp::XrSetRenderScale(_) => {}
                CxOsOp::XrStopPresenting => {
                    self.os.from_wasm(FromWasmXrStopPresenting {});
                }
                CxOsOp::ShowTextIME(area, cursor_rect, _config) => {
                    // Bottom of the caret line (matches the pre-rect point); the
                    // hidden-textarea IME anchor only takes a point.
                    let pos = area.clipped_rect(self).pos + cursor_rect.pos + cursor_rect.size;
                    let Some(window_id) = self
                        .get_window_id_of(&area)
                        .filter(|window_id| self.windows.is_valid(*window_id))
                        .or_else(|| self.windows.current_id_zero())
                    else {
                        continue;
                    };
                    let pos = self.windows[window_id].layout_vec2d_to_native_points(pos);
                    self.os
                        .from_wasm(FromWasmShowTextIME { x: pos.x, y: pos.y });
                }
                CxOsOp::HideTextIME => {
                    self.os.from_wasm(FromWasmHideTextIME {});
                }
                CxOsOp::CopyToClipboard(write) => {
                    self.os.from_wasm(FromWasmCopyToClipboard {
                        text: write.text,
                        html: write.html.unwrap_or_default(),
                    });
                }
                // A read in a paste event's turn gets that event's clipboard
                // (`dispatch_clipboard_reads`); outside one the page reads it, in the gesture
                // whose turn this is, and the reads wait for its answer.
                CxOsOp::ReadClipboard(_) => {
                    if self.clipboard.web_paste.is_none() && !self.clipboard.web_reading {
                        self.clipboard.web_reading = true;
                        self.os.from_wasm(FromWasmReadClipboard {});
                    }
                }
                CxOsOp::SetPrimarySelection(_) => {}
                CxOsOp::ShowSelectionHandles { .. } => {}
                CxOsOp::UpdateSelectionHandles { .. } => {}
                CxOsOp::HideSelectionHandles => {}
                CxOsOp::A11yUpdate { window, bytes } => {
                    if self.windows.current_id_zero() == Some(window) {
                        self.os.from_wasm(FromWasmA11yUpdate {
                            window: window.0 as u32,
                            bytes: WasmDataU8::from_vec_u8(bytes),
                        });
                    }
                }
                CxOsOp::A11yActionDone { req, result, .. } => {
                    self.os.from_wasm(FromWasmA11yActionDone {
                        req_lo: req as u32,
                        req_hi: (req >> 32) as u32,
                        result: result as u32,
                    });
                }
                // Native lookups come only from the HAL remote.
                CxOsOp::A11yLookupDone { .. } => {}
                // A host asked through the studio channel: answer there.
                CxOsOp::A11yHostLookupDone { req } => Self::send_studio_message(crate::studio::AppToStudio::A11yLookupDone { req }),
                CxOsOp::A11yTypeDone { req, .. } => {
                    if self.a11y_host_consumers != 0 {
                        Self::send_studio_message(crate::studio::AppToStudio::A11yTypeDone { req });
                    }
                }
                CxOsOp::StartDragging(items) => {
                    self.drag_drop.start_internal_drag(items);
                }
                CxOsOp::StartExternalDragging { .. } => {
                    crate::error!("external file dragging is not implemented on Web");
                    self.call_event_handler(&Event::DragEnd);
                }
                CxOsOp::SetCursor(cursor) => {
                    self.os.from_wasm(FromWasmSetMouseCursor::new(cursor));
                }
                CxOsOp::StartTimer {
                    timer_id,
                    interval,
                    repeats,
                } => {
                    self.os.from_wasm(FromWasmStartTimer {
                        repeats,
                        interval,
                        timer_id: timer_id as f64,
                    });
                }
                CxOsOp::StopTimer(timer_id) => {
                    self.os.from_wasm(FromWasmStopTimer {
                        timer_id: timer_id as f64,
                    });
                }
                CxOsOp::StartLocationUpdates => {
                    self.os.from_wasm(FromWasmStartLocationUpdates {});
                }
                CxOsOp::StopLocationUpdates => {
                    self.os.from_wasm(FromWasmStopLocationUpdates {});
                }
                CxOsOp::HttpRequest {
                    request_id,
                    request,
                } => {
                    let headers = request.get_headers_string();
                    self.os.from_wasm(FromWasmHTTPRequest {
                        request_id_lo: request_id.lo(),
                        request_id_hi: request_id.hi(),
                        metadata_id_lo: request.metadata_id.lo(),
                        metadata_id_hi: request.metadata_id.hi(),
                        url: request.url,
                        method: request.method.to_string().into(),
                        headers: headers,
                        body: WasmDataU8::from_vec_u8(request.body.unwrap_or(Vec::new())),
                    });
                }
                CxOsOp::CancelHttpRequest { request_id } => {
                    self.os.from_wasm(FromWasmCancelHTTPRequest {
                        request_id_lo: request_id.lo(),
                        request_id_hi: request_id.hi(),
                    });
                }
                CxOsOp::StorageRequest(request) => {
                    let request_id_lo = request.request_id.0 as u32;
                    let request_id_hi = (request.request_id.0 >> 32) as u32;
                    let namespace = request.namespace;
                    match request.kind {
                        StorageRequestKind::Get { key } => {
                            self.os.from_wasm(FromWasmStorageGet {
                                request_id_lo,
                                request_id_hi,
                                namespace,
                                key,
                            });
                        }
                        StorageRequestKind::Set { key, value } => {
                            self.os.from_wasm(FromWasmStorageSet {
                                request_id_lo,
                                request_id_hi,
                                namespace,
                                key,
                                value: WasmDataU8::from_vec_u8(value),
                            });
                        }
                        StorageRequestKind::Delete { key } => {
                            self.os.from_wasm(FromWasmStorageDelete {
                                request_id_lo,
                                request_id_hi,
                                namespace,
                                key,
                            });
                        }
                        StorageRequestKind::List {
                            prefix,
                            after,
                            limit,
                        } => {
                            let has_after = after.is_some();
                            self.os.from_wasm(FromWasmStorageList {
                                request_id_lo,
                                request_id_hi,
                                namespace,
                                prefix,
                                after: after.unwrap_or_default(),
                                has_after,
                                limit,
                            });
                        }
                        StorageRequestKind::GetRange {
                            key,
                            offset,
                            len,
                        } => {
                            self.os.from_wasm(FromWasmStorageGetRange {
                                request_id_lo,
                                request_id_hi,
                                namespace,
                                key,
                                offset_lo: offset as u32,
                                offset_hi: (offset >> 32) as u32,
                                len,
                            });
                        }
                        StorageRequestKind::Stat { key } => {
                            self.os.from_wasm(FromWasmStorageStat {
                                request_id_lo,
                                request_id_hi,
                                namespace,
                                key,
                            });
                        }
                        StorageRequestKind::Estimate => {
                            self.os.from_wasm(FromWasmStorageEstimate {
                                request_id_lo,
                                request_id_hi,
                                namespace,
                            });
                        }
                    }
                }
                CxOsOp::StorageRequestError {
                    request_id,
                    op,
                    error,
                } => {
                    if let Some(response) =
                        self.finish_web_storage_request(request_id, op, Err(error))
                    {
                        self.call_event_handler(&Event::Storage(vec![response]));
                    }
                }
                CxOsOp::SendWebHostBytes { channel, bytes } => {
                    self.os.from_wasm(FromWasmHostBytes {
                        channel,
                        bytes: WasmDataU8::from_vec_u8(bytes),
                    });
                }
                CxOsOp::BindExternalVideoFrame { slot, texture_id } => {
                    self.os.from_wasm(FromWasmBindExternalVideoFrame { slot, texture_id: texture_id.0 });
                }
                CxOsOp::ReleaseExternalVideoSlot { slot } => {
                    self.os.from_wasm(FromWasmReleaseExternalVideoSlot { slot });
                }
                CxOsOp::OpenPermissionSettings(_) => {}
                CxOsOp::CheckPermission {
                    permission,
                    request_id,
                } => match permission {
                    Permission::AudioInput | Permission::Camera | Permission::Location => {
                        let permission_str = match permission {
                            Permission::AudioInput => "microphone",
                            Permission::Camera => "camera",
                            Permission::Location => "geolocation",
                            _ => unreachable!(),
                        };
                        self.os.from_wasm(FromWasmCheckPermission {
                            permission: permission_str.to_string(),
                            request_id: request_id as u32,
                        });
                    }
                    Permission::ScreenCapture => {
                        // The browser obtains consent when the user chooses the capture source.
                        self.call_event_handler(&Event::PermissionResult(PermissionResult {
                            permission, request_id, status: PermissionStatus::Granted,
                        }));
                    }
                    Permission::HeadsetCamera | Permission::SceneAccess => {
                        self.call_event_handler(&Event::PermissionResult(PermissionResult {
                            permission,
                            request_id,
                            status: PermissionStatus::DeniedPermanent,
                        }));
                    }
                },
                CxOsOp::RequestPermission {
                    permission,
                    request_id,
                } => match permission {
                    Permission::AudioInput | Permission::Camera | Permission::Location => {
                        let permission_str = match permission {
                            Permission::AudioInput => "microphone",
                            Permission::Camera => "camera",
                            Permission::Location => "geolocation",
                            _ => unreachable!(),
                        };
                        self.os.from_wasm(FromWasmRequestPermission {
                            permission: permission_str.to_string(),
                            request_id: request_id as u32,
                        });
                    }
                    Permission::ScreenCapture => {
                        // The browser obtains consent when the user chooses the capture source.
                        self.call_event_handler(&Event::PermissionResult(PermissionResult {
                            permission, request_id, status: PermissionStatus::Granted,
                        }));
                    }
                    Permission::HeadsetCamera | Permission::SceneAccess => {
                        self.call_event_handler(&Event::PermissionResult(PermissionResult {
                            permission,
                            request_id,
                            status: PermissionStatus::DeniedPermanent,
                        }));
                    }
                },
                CxOsOp::PrepareVideoPlayback(
                    video_id,
                    source,
                    _camera_preview_mode,
                    _external_texture_id,
                    texture_id,
                    autoplay,
                    should_loop,
                ) => match source {
                    VideoSource::Network(url) => {
                        self.os.from_wasm(FromWasmPrepareVideoPlayback {
                            video_id_lo: video_id.lo(),
                            video_id_hi: video_id.hi(),
                            texture_id: texture_id.0,
                            source_url: url,
                            autoplay,
                            should_loop,
                        });
                    }
                    VideoSource::InMemory(bytes) => {
                        let bytes = std::rc::Rc::try_unwrap(bytes).unwrap_or_else(|bytes| (*bytes).clone());
                        self.os.from_wasm(FromWasmPrepareVideoBytes {
                            video_id_lo: video_id.lo(),
                            video_id_hi: video_id.hi(),
                            texture_id: texture_id.0 as u32,
                            mime: Self::web_sniff_media_mime(&bytes).to_string(),
                            bytes: WasmDataU8::from_vec_u8(bytes),
                            autoplay,
                            should_loop,
                        });
                    }
                    VideoSource::Filesystem(_) => {
                        let error = "VideoSource::Filesystem is not supported on web".to_string();
                        crate::error!("{}", error);
                        self.call_event_handler(&Event::VideoDecodingError(
                            VideoDecodingErrorEvent { video_id, error },
                        ));
                    }
                    VideoSource::Camera(..) => {
                        let error = "VideoSource::Camera is not supported on web".to_string();
                        crate::error!("{}", error);
                        self.call_event_handler(&Event::VideoDecodingError(
                            VideoDecodingErrorEvent { video_id, error },
                        ));
                    }
                    VideoSource::PlaybackSession(..) | VideoSource::Session(..) => {
                        let error = "VideoSource::Session is not supported on web".to_string();
                        crate::error!("{}", error);
                        self.call_event_handler(&Event::VideoDecodingError(
                            VideoDecodingErrorEvent { video_id, error },
                        ));
                    }
                },
                CxOsOp::BeginVideoPlayback(video_id) => {
                    self.os.from_wasm(FromWasmBeginVideoPlayback {
                        video_id_lo: video_id.lo(),
                        video_id_hi: video_id.hi(),
                    });
                }
                CxOsOp::PauseVideoPlayback(video_id) => {
                    self.os.from_wasm(FromWasmPauseVideoPlayback {
                        video_id_lo: video_id.lo(),
                        video_id_hi: video_id.hi(),
                    });
                }
                CxOsOp::ResumeVideoPlayback(video_id) => {
                    self.os.from_wasm(FromWasmResumeVideoPlayback {
                        video_id_lo: video_id.lo(),
                        video_id_hi: video_id.hi(),
                    });
                }
                CxOsOp::MuteVideoPlayback(video_id) => {
                    self.os.from_wasm(FromWasmMuteVideoPlayback {
                        video_id_lo: video_id.lo(),
                        video_id_hi: video_id.hi(),
                    });
                }
                CxOsOp::UnmuteVideoPlayback(video_id) => {
                    self.os.from_wasm(FromWasmUnmuteVideoPlayback {
                        video_id_lo: video_id.lo(),
                        video_id_hi: video_id.hi(),
                    });
                }
                CxOsOp::SeekVideoPlayback(video_id, position_ms) => {
                    self.os.from_wasm(FromWasmSeekVideoPlayback {
                        video_id_lo: video_id.lo(),
                        video_id_hi: video_id.hi(),
                        position_ms_lo: (position_ms & 0xFFFFFFFF) as u32,
                        position_ms_hi: ((position_ms >> 32) & 0xFFFFFFFF) as u32,
                    });
                }
                CxOsOp::CleanupVideoPlaybackResources(video_id) => {
                    self.os.from_wasm(FromWasmCleanupVideoPlaybackResources {
                        video_id_lo: video_id.lo(),
                        video_id_hi: video_id.hi(),
                    });
                }

                CxOsOp::NativeLayerCreate { id, .. } => self.native_layer_event(id, crate::native_layer::NativeLayerEventKind::Realized(crate::native_layer::NativeLayerMode::Unsupported)),
                CxOsOp::NativeLayerOp { .. } => {}
                CxOsOp::NativeLayerDestroy { id } => self.native_layer_event(id, crate::native_layer::NativeLayerEventKind::Closed),
                CxOsOp::SetVideoVolume(_, _) => {}
                CxOsOp::SetVideoPlaybackRate(_, _) => {}
                CxOsOp::PrepareAudioPlayback(_, _, _, _) => {}
                // Track selection is currently implemented on Linux GStreamer only.
                CxOsOp::SelectVideoTrack(_, _) | CxOsOp::SelectAudioTrack(_, _) => {}
                CxOsOp::SelectFileDialog(dialog) => {
                    if !dialog.want_bytes {
                        crate::log!(
                            "web file dialog has no filesystem paths; returning FileLoaded bytes"
                        );
                    }
                    let limits = self.file_dialogs.limits();
                    self.os.from_wasm(FromWasmSelectFileDialog {
                        id_lo: dialog.id.lo(),
                        id_hi: dialog.id.hi(),
                        accept: Self::web_file_dialog_accept(&dialog),
                        multiple: dialog.multiple,
                        max_file_size: limits.max_file_size as f64,
                        max_total_size: limits.max_total_size as f64,
                    });
                }
                CxOsOp::PrintPdf(id, _) => {
                    self.call_event_handler(&Event::PrintResult(crate::print::PrintResultEvent {
                        id,
                        result: crate::print::PrintResult::Unsupported,
                    }));
                }
                CxOsOp::SaveFileDialog(dialog) => {
                    crate::error!("web save file dialogs are not supported; download support is pending");
                    self.action(FileDialogAction::FileCancelled { id: dialog.id });
                    self.handle_actions();
                }
                // a page has no window chrome: the app-drawn caption's hit regions name nothing
                CxOsOp::SetWindowCaption(..) => {}
                e => {
                    crate::error!("Not implemented on this platform: CxOsOp::{:?}", e);
                } /*
                  CxOsOp::WebSocketOpen{request_id, request}=>{
                      let headers = request.get_headers_string();
                      self.os.from_wasm(FromWasmWebSocketOpen {
                          url: request.url,
                          method: request.method.to_string().into(),
                          headers: headers,
                          body: WasmDataU8::from_vec_u8(request.body.unwrap_or(Vec::new())),
                          request_id_lo: request_id.lo(),
                          request_id_hi: request_id.hi(),
                      });
                  }
                  CxOsOp::WebSocketSendBinary{request_id, data}=>{
                      self.os.from_wasm(FromWasmWebSocketSendBinary {
                          request_id_lo: request_id.lo(),
                          request_id_hi: request_id.hi(),
                          data: WasmDataU8::from_vec_u8(data)
                      });
                  }
                  CxOsOp::WebSocketSendString{request_id, data}=>{
                      self.os.from_wasm(FromWasmWebSocketSendString {
                          request_id_lo: request_id.lo(),
                          request_id_hi: request_id.hi(),
                          data
                      });
                  },*/
            }
        }
    }
}

impl CxOsApi for Cx {
    fn init_cx_os(&mut self) {
        super::web_network::install_network_backend_shim();
        self.package_root = Some(String::new());
        self.os.start_time = Self::monotonic_now();

        self.os.append_to_wasm_js(&[
            ToWasmInit::to_js_code(),
            ToWasmA11yState::to_js_code(),
            ToWasmHostBytes::to_js_code(),
            ToWasmPointerLockChanged::to_js_code(),
            ToWasmProvideDependency::to_js_code(),
            ToWasmPeerResourceMode::to_js_code(),
            ToWasmA11yAction::to_js_code(),
            ToWasmResizeWindow::to_js_code(),
            ToWasmAnimationFrame::to_js_code(),
            ToWasmTouchUpdate::to_js_code(),
            ToWasmMouseDown::to_js_code(),
            ToWasmMouseMove::to_js_code(),
            ToWasmMouseUp::to_js_code(),
            ToWasmScroll::to_js_code(),
            ToWasmKeyDown::to_js_code(),
            ToWasmKeyUp::to_js_code(),
            ToWasmTextInput::to_js_code(),
            ToWasmPhysicalKeyboard::to_js_code(),
            ToWasmTextCopy::to_js_code(),
            ToWasmTextCut::to_js_code(),
            ToWasmPasteFlavours::to_js_code(),
            ToWasmStorageResult::to_js_code(),
            ToWasmModuleLinked::to_js_code(),
            ToWasmGpuFrameTimes::to_js_code(),
            ToWasmGpuInventory::to_js_code(),
            ToWasmRenderTextureCapture::to_js_code(),
            ToWasmGpuCompletion::to_js_code(),
            ToWasmTimerFired::to_js_code(),
            ToWasmPaintDirty::to_js_code(),
            ToWasmRedrawAll::to_js_code(),
            ToWasmGpuReset::to_js_code(),
            ToWasmWebGLShadersDone::to_js_code(),
            ToWasmWebGLShadersLinked::to_js_code(),
            ToWasmInstanceUploadFailed::to_js_code(),
            ToWasmLiveFileChange::to_js_code(),
            ToWasmLocationChange::to_js_code(),
            ToWasmWindowGotFocus::to_js_code(),
            ToWasmWindowLostFocus::to_js_code(),
            ToWasmHTTPResponse::to_js_code(),
            ToWasmHttpRequestError::to_js_code(),
            ToWasmHttpResponseProgress::to_js_code(),
            ToWasmHttpUploadProgress::to_js_code(),
            ToWasmPermissionResult::to_js_code(),
            ToWasmLocationUpdate::to_js_code(),
            ToWasmLocationError::to_js_code(),
            ToWasmFileDrag::to_js_code(),
            ToWasmFileDrop::to_js_code(),
            ToWasmFileDropError::to_js_code(),
            ToWasmFileDialogResult::to_js_code(),
            /*ToWasmWebSocketOpen::to_js_code(),
            ToWasmWebSocketClose::to_js_code(),
            ToWasmWebSocketError::to_js_code(),
            ToWasmWebSocketString::to_js_code(),
            ToWasmWebSocketBinary::to_js_code(),*/
            ToWasmSignal::to_js_code(),
            ToWasmAppLifecycle::to_js_code(),
            ToWasmMidiInputData::to_js_code(),
            ToWasmMidiPortList::to_js_code(),
            ToWasmAudioDeviceList::to_js_code(),
            ToWasmVideoPlaybackPrepared::to_js_code(),
            ToWasmVideoTextureUpdated::to_js_code(),
            ToWasmVideoPlaybackCompleted::to_js_code(),
            ToWasmVideoPlaybackPaused::to_js_code(),
            ToWasmVideoDecodingError::to_js_code(),
            ToWasmVideoPlaybackResourcesReleased::to_js_code(),
        ]);

        self.os.append_from_wasm_js(&[
            FromWasmStartTimer::to_js_code(),
            FromWasmA11yUpdate::to_js_code(),
            FromWasmHostBytes::to_js_code(),
            FromWasmBindExternalVideoFrame::to_js_code(),
            FromWasmReleaseExternalVideoSlot::to_js_code(),
            FromWasmA11yActionDone::to_js_code(),
            FromWasmStopTimer::to_js_code(),
            FromWasmFullScreen::to_js_code(),
            FromWasmNormalScreen::to_js_code(),
            FromWasmLockMousePointer::to_js_code(),
            FromWasmRequestAnimationFrame::to_js_code(),
            FromWasmRequestAnimationFrameAt::to_js_code(),
            FromWasmSetDocumentTitle::to_js_code(),
            FromWasmSetMouseCursor::to_js_code(),
            FromWasmTextCopyResponse::to_js_code(),
            FromWasmCopyToClipboard::to_js_code(),
            FromWasmReadClipboard::to_js_code(),
            FromWasmStorageGet::to_js_code(),
            FromWasmLinkModule::to_js_code(),
            FromWasmGpuFrameTimer::to_js_code(),
            FromWasmGpuInventory::to_js_code(),
            FromWasmUnlinkSlots::to_js_code(),
            FromWasmStorageSet::to_js_code(),
            FromWasmStorageDelete::to_js_code(),
            FromWasmStorageList::to_js_code(),
            FromWasmStorageGetRange::to_js_code(),
            FromWasmStorageStat::to_js_code(),
            FromWasmStorageEstimate::to_js_code(),
            FromWasmShowTextIME::to_js_code(),
            FromWasmHideTextIME::to_js_code(),
            FromWasmKeyFocusTakesText::to_js_code(),
            FromWasmSetVirtualFileLimits::to_js_code(),
            FromWasmSelectFileDialog::to_js_code(),
            FromWasmHTTPRequest::to_js_code(),
            FromWasmCancelHTTPRequest::to_js_code(),
            FromWasmCheckPermission::to_js_code(),
            FromWasmRequestPermission::to_js_code(),
            FromWasmStartLocationUpdates::to_js_code(),
            FromWasmStopLocationUpdates::to_js_code(),
            /*FromWasmWebSocketOpen::to_js_code(),
            FromWasmWebSocketSendString::to_js_code(),
            FromWasmWebSocketSendBinary::to_js_code(),*/
            FromWasmXrStartPresenting::to_js_code(),
            FromWasmXrStopPresenting::to_js_code(),
            FromWasmSpreadFirstDraws::to_js_code(),
            FromWasmCompileWebGLShader::to_js_code(),
            FromWasmCompileWebGpuShader::to_js_code(),
            FromWasmUseWebGpuShader::to_js_code(),
            FromWasmAllocArrayBuffer::to_js_code(),
            FromWasmUpdateArrayBuffer::to_js_code(),
            FromWasmCreateInstanceSlab::to_js_code(),
            FromWasmWriteInstanceRegion::to_js_code(),
            FromWasmFlushInstanceUploads::to_js_code(),
            FromWasmAllocIndexBuffer::to_js_code(),
            FromWasmUpdateIndexBuffer::to_js_code(),
            FromWasmAllocVao::to_js_code(),
            FromWasmFreeWebGLResources::to_js_code(),
            FromWasmPollGpuCompletion::to_js_code(),
            FromWasmAllocTextureImage2D_BGRAu8_32::to_js_code(),
            FromWasmUpdateTextureRect_BGRAu8_32::to_js_code(),
            FromWasmUpdateTextureRect_f32::to_js_code(),
            FromWasmAllocTextureImage2D_Ru8::to_js_code(),
            FromWasmAllocTextureImage2D_Rf32::to_js_code(),
            FromWasmAllocTextureImage2D_RGBAf32::to_js_code(),
            FromWasmAllocTextureCube_BGRAu8_32::to_js_code(),
            FromWasmAllocTextureArray_BGRAu8_32::to_js_code(),
            FromWasmAllocTextureCompressed2D::to_js_code(),
            FromWasmAllocTextureCompressedArray::to_js_code(),
            FromWasmAllocTextureVolume::to_js_code(),
            FromWasmBeginRenderTexture::to_js_code(),
            FromWasmRequestRenderTextureCapture::to_js_code(),
            FromWasmBeginRenderCanvas::to_js_code(),
            FromWasmSetDefaultDepthAndBlendMode::to_js_code(),
            FromWasmUploadUniformStream::to_js_code(),
            FromWasmDrawCall::to_js_code(),
            FromWasmOpenUrl::to_js_code(),
            FromWasmBrowserUpdateUrl::to_js_code(),
            FromWasmBrowserHistoryGo::to_js_code(),
            FromWasmUseMidiInputs::to_js_code(),
            FromWasmSendMidiOutput::to_js_code(),
            FromWasmQueryAudioDevices::to_js_code(),
            FromWasmStartAudioOutput::to_js_code(),
            FromWasmStopAudioOutput::to_js_code(),
            FromWasmTestClock::to_js_code(),
            FromWasmQueryMidiPorts::to_js_code(),
            FromWasmPrepareVideoPlayback::to_js_code(),
            FromWasmPrepareVideoBytes::to_js_code(),
            FromWasmBeginVideoPlayback::to_js_code(),
            FromWasmPauseVideoPlayback::to_js_code(),
            FromWasmResumeVideoPlayback::to_js_code(),
            FromWasmMuteVideoPlayback::to_js_code(),
            FromWasmUnmuteVideoPlayback::to_js_code(),
            FromWasmSeekVideoPlayback::to_js_code(),
            FromWasmCleanupVideoPlaybackResources::to_js_code(),
        ]);
    }

    fn seconds_since_app_start(&self) -> f64 {
        if let Some(time) = crate::remote::app_clock::now() {
            return time;
        }
        (Self::monotonic_now() - self.os.start_time).max(0.0)
    }

    fn open_url(&mut self, url: &str, in_place: OpenUrlInPlace) {
        Cx::open_url(self, url, in_place);
    }

    fn browser_update_url(&mut self, url: &str, replace: bool) {
        Cx::browser_update_url(self, url, replace);
    }

    fn browser_history_go(&mut self, delta: i32) {
        Cx::browser_history_go(self, delta);
    }

    fn default_window_size(&self) -> Vec2d {
        self.os.window_geom.inner_size
    }

    /*
    fn start_midi_input(&mut self) {
        self.platform.from_wasm(FromWasmStartMidiInput {
        });
    }

    fn spawn_audio_output<F>(&mut self, f: F) where F: FnMut(AudioTime, &mut dyn AudioOutputBuffer) + Send + 'static {
        let closure_ptr = Box::into_raw(Box::new(WebAudioOutputClosure {
            callback: Box::new(f),
            output_buffer: WebAudioOutputBuffer::default()
        }));
        self.platform.from_wasm(FromWasmSpawnAudioOutput {closure_ptr: closure_ptr as u32});
    }*/
}

impl Cx {
    pub fn time_now() -> f64 {
        if let Some(time) = crate::remote::app_clock::epoch_now() {
            return time;
        }
        unsafe { js_time_now() }
    }

    pub fn monotonic_now() -> f64 {
        unsafe { js_monotonic_now() }
    }

    /// A page opened with `?test=1` hands a test harness the app's media clock
    /// (`FromWasmTestClock`: `globalThis.makepad_test_clock`); otherwise nothing.
    pub fn web_test_clock(&mut self, film: f64, rendered: f64, speed: f64) {
        let OsType::Web(params) = &self.os_type else { return };
        if !params.search.trim_start_matches('?').split('&').any(|p| p == "test=1") {
            return;
        }
        self.os.from_wasm(FromWasmTestClock { film, rendered, speed });
    }
}

#[link(wasm_import_module = "env")]
extern "C" {
    pub fn js_time_now() -> f64;
    pub fn js_monotonic_now() -> f64;
}

// storage buffers for graphics API related platform
struct WebTextureReadback {
    work: crate::texture::ReadbackWork,
    bytes: Vec<u8>,
    received: usize,
}

pub struct CxOs {
    /// Last key focus text-input capability sent to the browser.
    pub(crate) last_key_focus_takes_text: bool,
    pub(crate) window_geom: WindowGeom,
    pub(crate) native_window_geom: WindowGeom,
    pub(crate) start_time: f64,

    pub from_wasm: Option<FromWasmMsg>,
    pub(crate) frame_cmds: FromWasmMsg,
    pub(crate) pre_pass_uploads: FromWasmMsg,
    pub(crate) uniforms: UniformStream,

    pub(crate) vertex_buffers: usize,
    pub(crate) index_buffers: usize,
    pub(crate) vaos: usize,
    /// WebGL programs queued for compile that JavaScript has not yet reported
    /// linked or failed (`ToWasmWebGLShadersDone`). While non-zero, draw calls
    /// on those programs are dropped by the browser side.
    pub(crate) webgl_shaders_pending: usize,
    /// Of those, the ones linked and waiting for their first draw
    /// (`ToWasmWebGLShadersLinked`, first draws spread).
    pub(crate) webgl_shaders_waiting: usize,
    /// The API the page draws with (`ToWasmInit`): which shader language draw shaders compile to.
    pub(crate) gpu_backend: WebGpuBackend,
    pub(crate) gpu_caps: WebGpuCaps,
    /// By draw shader index: the bindings of a WGSL draw shader (`WgslShaderLayout`).
    pub(crate) wgsl_layouts: Vec<Option<super::web_gl::WgslShaderLayout>>,
    pub(crate) window_gpu_time: crate::cx_api::WebWindowGpuTime,
    /// The page measures frames for the window or the profiler.
    pub(crate) gpu_timer_on: bool,
    pub(crate) gpu_timer_frame: u64,
    pub(crate) completion_pending: u64,
    /// The instance slabs every draw item's rows live in (one store for the page).
    pub(crate) regions: crate::instance_store::InstanceRegions,
    /// Per store slab slot: the page's backing for it (generation 0: none).
    pub(crate) slab_backings: Vec<SlabBacking>,
    pub(crate) last_backing_generation: u32,
    /// The repaint a refused slab backing last asked for; a refusal right after it
    /// waits for the app's next frame instead of repainting again.
    pub(crate) backing_refusal_repaint: u64,

    pub(crate) to_wasm_js: Vec<String>,
    pub(crate) from_wasm_js: Vec<String>,

    pub(crate) media: CxWebMedia,
    pub(crate) render_texture_captures:
        Vec<(crate::texture::TextureId, usize, usize, Vec<u8>)>,
    texture_readbacks: Vec<WebTextureReadback>,
    readback_device_lost: bool,
    readback_registered_until: u64,
    /// The one-line notice that a second window maps to nothing has been
    /// given (`CxOsOp::CreateWindow`).
    pub(crate) second_window_reported: bool,
    /// The animation frames `time_fps` frames land on.
    pub(crate) animation_frame_ticks: TickClock,
    /// A peer sandbox (`ToWasmPeerResourceMode`): a resource the page did not
    /// provide fails at once instead of being fetched.
    pub(crate) offline_resources_only: bool,
}

/// The page's buffer behind one store slab: which backing it is, and the budget charge it holds.
#[derive(Default)]
pub(crate) struct SlabBacking {
    pub(crate) generation: u32,
    pub(crate) charge: Option<crate::retained_instances::RetainedAllocation>,
}

impl Default for CxOs {
    fn default() -> Self {
        Self {
            last_key_focus_takes_text: false,
            window_geom: WindowGeom::default(),
            native_window_geom: WindowGeom::default(),
            start_time: 0.0,

            from_wasm: Some(FromWasmMsg::new()),
            frame_cmds: FromWasmMsg::new(),
            pre_pass_uploads: FromWasmMsg::new(),
            uniforms: UniformStream::new(256, 65_536),

            vertex_buffers: 0,
            index_buffers: 0,
            vaos: 0,
            webgl_shaders_pending: 0,
            webgl_shaders_waiting: 0,
            gpu_backend: WebGpuBackend::default(),
            gpu_caps: WebGpuCaps::default(),
            wgsl_layouts: Vec::new(),
            window_gpu_time: Default::default(),
            gpu_timer_on: false,
            gpu_timer_frame: 0,
            completion_pending: 0,
            regions: Default::default(),
            slab_backings: Vec::new(),
            last_backing_generation: 0,
            backing_refusal_repaint: 0,

            to_wasm_js: Vec::new(),
            from_wasm_js: Vec::new(),

            media: CxWebMedia::default(),
            render_texture_captures: Vec::new(),
            texture_readbacks: Vec::new(),
            readback_device_lost: false,
            readback_registered_until: 0,
            second_window_reported: false,
            animation_frame_ticks: TickClock::default(),
            offline_resources_only: false,
        }
    }
}

impl CxOs {
    pub fn append_to_wasm_js(&mut self, strs: &[String]) {
        self.to_wasm_js.extend_from_slice(strs);
    }

    pub fn append_from_wasm_js(&mut self, strs: &[String]) {
        self.from_wasm_js.extend_from_slice(strs);
    }

    pub fn from_wasm(&mut self, from_wasm: impl FromWasm) {
        self.from_wasm.as_mut().unwrap().from_wasm(from_wasm);
    }
}

#[export_name = "wasm_get_js_message_bridge"]
#[cfg(target_arch = "wasm32")]
pub unsafe extern "C" fn wasm_get_js_message_bridge(cx_ptr: u32) -> u32 {
    let cx = &mut *(cx_ptr as *mut Cx);
    let mut msg = FromWasmMsg::new();
    let mut out = String::new();

    out.push_str("return {\n");
    out.push_str("a11y: ");
    out.push_str(&makepad_a11y::wire_js::javascript());
    out.push_str(",\n");
    out.push_str("ToWasmMsg:class extends ToWasmMsg{\n");
    for to_wasm in &cx.os.to_wasm_js {
        out.push_str(to_wasm);
    }
    out.push_str("},\n");
    out.push_str("FromWasmMsg:class extends FromWasmMsg{\n");
    for from_wasm in &cx.os.from_wasm_js {
        out.push_str(from_wasm);
    }
    out.push_str("}\n");
    out.push_str("}");
    msg.push_str(&out);
    msg.release_ownership()
}

/// The GPU APIs this build draws with, as `WebGpuBackend::bit`s: the page picks its API by them
/// before it starts one (web.js `makepad_gpu_choice`), after `wasm_create_app` installed the
/// embedded shader pack. Without a Cx (`cx_ptr` 0: a page that does not pass it) a build without
/// the compiler says WebGL2 alone.
///
/// # Safety
/// `cx_ptr` is 0 or the Cx `wasm_create_app` returned.
#[export_name = "wasm_gpu_backends"]
#[cfg(target_arch = "wasm32")]
pub unsafe extern "C" fn wasm_gpu_backends(cx_ptr: u32) -> u32 {
    let pack_has_wgsl = cx_ptr != 0 && (*(cx_ptr as *const Cx)).draw_shaders.packs.has_wgsl();
    WebGpuBackend::drawable(cfg!(makepad_precompiled_shaders), pack_has_wgsl)
}

#[export_name = "wasm_check_signal"]
#[cfg(target_arch = "wasm32")]
pub unsafe extern "C" fn wasm_check_signal() -> u32 {
    let mut x = 0;
    if SignalToUI::check_and_clear_ui_signal() {
        x |= 1
    }
    if SignalToUI::check_and_clear_action_signal() {
        x |= 2
    }
    if SignalToUI::check_and_clear_internal_signal() {
        x |= 4
    }
    if SignalToUI::check_and_clear_hook_signal() {
        x |= 8
    }
    x
}

#[export_name = "wasm_init_panic_hook"]
#[relax(keep_reachable)]
pub unsafe extern "C" fn init_panic_hook() {
    pub fn panic_hook(info: &panic::PanicHookInfo) {
        #[cfg(target_arch = "wasm32")]
        {
            #[link(wasm_import_module = "env")]
            extern "C" {
                fn js_console_error(u8_ptr: u32, len: u32);
            }
            let message = format!("__MAKEPAD_WASM_PANIC__:{}", info);
            unsafe { js_console_error(message.as_ptr() as u32, message.len() as u32) };
        }
        #[cfg(not(target_arch = "wasm32"))]
        crate::error!("{}", info)
    }
    panic::set_hook(Box::new(panic_hook));
}

#[no_mangle]
pub static mut BASE_ADDR: usize = 10;

/// The inventory as the page's `makepad_gpu_inventory()` resolves it:
/// `{textures: [{texture_id, kind, format, w, h, bytes, owner, dropped}], retired_texture_bytes,
/// retained_allocation_bytes, geometry_bytes, instance_store: {slab_bytes, live_bytes,
/// evacuated_bytes, regions_dropped, slabs, spare_slabs}}`; `texture_id` is the page's
/// texture slot, so its GL ledger joins on it.
fn gpu_inventory_json(inv: &crate::gpu_inventory::GpuInventory, store: crate::instance_store::StoreStats) -> String {
    fn esc(s: &str) -> String {
        let mut o = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '"' => o.push_str("\\\""),
                '\\' => o.push_str("\\\\"),
                c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
                c => o.push(c),
            }
        }
        o
    }
    let mut out = String::from("{\"textures\":[");
    for (k, t) in inv.textures.iter().enumerate() {
        if k > 0 {
            out.push(',');
        }
        let kind = if t.depth { "depth" } else if t.render_target { "target" } else { "data" };
        out.push_str(&format!(
            "{{\"texture_id\":{},\"kind\":\"{}\",\"format\":\"{}\",\"w\":{},\"h\":{},\"bytes\":{},\"owner\":\"{}\",\"dropped\":{}}}",
            t.slot, kind, t.format, t.width, t.height, t.bytes(), esc(&t.name()), t.state == crate::gpu_inventory::GpuTextureState::FreeSlotHeld
        ));
    }
    out.push_str(&format!(
        "],\"retired_texture_bytes\":{},\"retained_allocation_bytes\":{},\"geometry_bytes\":{},\"instance_store\":{{\"slab_bytes\":{},\"live_bytes\":{},\"evacuated_bytes\":{},\"regions_dropped\":{},\"slabs\":{},\"spare_slabs\":{}}}}}",
        inv.retired_texture_bytes,
        inv.retained_allocation_bytes,
        inv.geometry_gpu_bytes.unwrap_or(inv.geometry_cpu_bytes),
        store.slab_bytes,
        store.live_bytes,
        store.evacuated_bytes,
        store.regions_dropped,
        store.slabs,
        store.spare_slabs,
    ));
    out
}
