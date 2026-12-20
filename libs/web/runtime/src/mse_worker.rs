//! Worker MSE parses each append once. The bridge publishes immutable track
//! roots to the element. Decode cursors and parser state are thread-local.
//!
//! A handle is an empty `ArrayBuffer` with the `MediaSourceHandle` prototype, recorded beside
//! its bridge: transfer detaches it as any buffer, and the structured clone moves the record.
//!
//! Cost per turn: the worker's commands and the element's queued operations, each O(1) beyond
//! the media work itself.
#![forbid(unsafe_code)]

use super::*;
use crate::media_codecs::ContainerKind;
use crate::mse_engine::{SourceBufferState, TrackSnapshot};
use crate::worker_js::WorkerLink;
use crate::worker_wire::{wake, Mailbox};
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64};


/// What the worker's `MediaSource` and the element playing it share.
pub(crate) struct MseBridge {
    id: u64,
    to_worker: Mailbox<ElementCmd>,
    /// Operations, each with the attachment it belongs to.
    to_element: Mailbox<(u32, MirrorOp)>,
    current_time_ns: AtomicI64,
    element_failed: AtomicBool,
    /// One element at a time plays a source.
    claimed: AtomicBool,
    attachment: AtomicU32,
    link: Arc<WorkerLink>,
}

/// What the element tells the worker.
enum ElementCmd { Attach(u32), Detach }

/// What the worker did to its source.
pub(crate) enum MirrorOp {
    AddSourceBuffer { sb: u64, mime: String, container: ContainerKind, max: (usize, usize) },
    RemoveSourceBuffer(u64),
    Tracks { sb: u64, tracks: Box<TrackSnapshot>, got_init: bool, duration: Option<i64> },
    Abort(u64),
    ChangeType { sb: u64, mime: String, container: ContainerKind },
    Duration(f64),
    LiveSeekableRange(Option<(f64, f64)>),
    /// `endOfStream()`, with the media error code of its argument.
    EndOfStream(Option<u16>),
}

/// The worker's end, on its `MediaSource` record once `handle` was read.
pub(crate) struct WorkerSource {
    bridge: Arc<MseBridge>,
    pub(crate) handle: ObjId,
    attachment: Option<u32>,
}

/// A `MediaSourceHandle` wrapper this realm knows.
pub(crate) struct HandleRecord {
    pub(crate) obj: ObjId,
    pub(crate) bridge: Arc<MseBridge>,
    /// It was a `srcObject` once: it can no longer be transferred.
    pub(crate) used: bool,
    /// Transferred away: it loads nothing.
    pub(crate) detached: bool,
}

impl MseBridge {
    fn command(&self, cmd: ElementCmd) {
        self.to_worker.push(cmd);
        self.link.to_worker.notify();
    }
}

/// The handle record of wrapper `obj`.
pub(crate) fn handle_index(h: &WebHost, obj: ObjId) -> Option<u32> {
    h.media_playback.handles.iter().position(|r| r.obj == obj).map(|i| i as u32)
}

/// Gives the buffer `obj`, standing for `bridge`, the `MediaSourceHandle` prototype and records it.
pub(crate) fn adopt_handle(vm: &mut Vm, h: &mut WebHost, obj: ObjId, bridge: Arc<MseBridge>) {
    let proto = h.proto(vm, "MediaSourceHandle");
    vm.set_object_proto(obj, Some(proto));
    h.media_playback.handles.push(HandleRecord { obj, bridge, used: false, detached: false });
}

/// `MediaSource.handle`: the same object every time.
pub(crate) fn handle_of(vm: &mut Vm, h: &mut WebHost, ms_id: u64) -> JsValue {
    if let Some(w) = &h.media_playback.media_sources[&ms_id].worker { return JsValue::from_obj(w.handle); }
    let Some(scope) = h.config.worker_scope.clone() else { return JsValue::UNDEFINED };
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let bridge = Arc::new(MseBridge {
        id: NEXT.fetch_add(1, Ordering::Relaxed), to_worker: Mailbox::default(), to_element: Mailbox::default(),
        current_time_ns: AtomicI64::new(0), element_failed: AtomicBool::new(false), claimed: AtomicBool::new(false),
        attachment: AtomicU32::new(0), link: scope.link.clone(),
    });
    let handle = vm.new_array_buffer(Vec::new());
    adopt_handle(vm, h, handle, bridge.clone());
    h.media_playback.media_sources.get_mut(&ms_id).unwrap().worker = Some(WorkerSource { bridge, handle, attachment: None });
    JsValue::from_obj(handle)
}

fn attached(h: &WebHost, ms_id: u64) -> Option<(&Arc<MseBridge>, u32)> {
    let w = h.media_playback.media_sources.get(&ms_id)?.worker.as_ref()?;
    Some((&w.bridge, w.attachment?))
}

/// Sends the element what the worker just did to source `ms_id`, if an element plays it.
pub(crate) fn mirror(h: &WebHost, ms_id: u64, op: impl FnOnce() -> MirrorOp) {
    let Some((bridge, attachment)) = attached(h, ms_id) else { return };
    bridge.to_element.push((attachment, op()));
    wake(&bridge.link.wake_main);
}

pub(crate) fn publish(h: &WebHost, ms_id: u64, sb: u64, got_init: bool) {
    mirror(h, ms_id, || {
        let ms = &h.media_playback.media_sources[&ms_id].state;
        let buffer = ms.source_buffers.iter().find(|s| s.id == sb).unwrap();
        // Script assignments travel in full precision via Duration.
        let duration = ms.duration_ns.filter(|_| ms.script_duration.is_none());
        MirrorOp::Tracks { sb, tracks: Box::new(buffer.snapshot()), got_init, duration }
    });
}

/// Where the element playing a worker's source is, and whether it failed.
pub(crate) fn element_position(h: &WebHost, ms_id: u64) -> Option<(i64, bool)> {
    let (bridge, _) = attached(h, ms_id)?;
    Some((bridge.current_time_ns.load(Ordering::Relaxed), bridge.element_failed.load(Ordering::Relaxed)))
}

pub(crate) fn has_pending_work(host: &MediaPlaybackHost) -> bool {
    host.media_sources.values().any(|m| m.worker.as_ref().is_some_and(|w| !w.bridge.to_worker.is_empty()))
        || host.players.values().any(|p| p.worker_source.as_ref().is_some_and(|b| !b.to_element.is_empty()))
}

/// The worker's turn: elements attaching to and detaching from its sources.
fn step_worker_sources(h: &mut WebHost) {
    let waiting: Vec<u64> = h.media_playback.media_sources.iter()
        .filter(|(_, m)| m.worker.as_ref().is_some_and(|w| !w.bridge.to_worker.is_empty())).map(|(&id, _)| id).collect();
    for ms_id in waiting {
        loop {
            let Some(ms) = h.media_playback.media_sources.get_mut(&ms_id) else { break };
            let Some(w) = &mut ms.worker else { break };
            let Some(cmd) = w.bridge.to_worker.pop() else { break };
            match cmd {
                ElementCmd::Attach(attachment) => {
                    w.attachment = Some(attachment);
                    if ms.state.ready_state == MediaSourceReadyState::Closed {
                        ms.state.ready_state = MediaSourceReadyState::Open;
                        h.media_playback.pending_host_events.push_back((ms.obj, "sourceopen"));
                    }
                }
                ElementCmd::Detach => {
                    w.attachment = None;
                    h.media_playback.detach_media_source(ms_id);
                }
            }
        }
    }
}

/// Loads the source behind handle `index` into `node`. `false`: the handle was transferred away,
/// or another element plays the source.
pub(crate) fn attach(h: &mut WebHost, node: NodeId, index: u32) -> bool {
    let Some(record) = h.media_playback.handles.get(index as usize) else { return false };
    let (detached, bridge) = (record.detached, record.bridge.clone());
    if detached || bridge.claimed.swap(true, Ordering::AcqRel) { return false; }
    let attachment = bridge.attachment.fetch_add(1, Ordering::AcqRel) + 1;
    bridge.to_element.clear();
    bridge.element_failed.store(false, Ordering::Relaxed);
    bridge.current_time_ns.store(0, Ordering::Relaxed);
    let p = ensure_player(h, node);
    let (handle, tap) = (p.video_handle, p.audio_tap.clone());
    let session = create_decoder_session(h, handle, tap);
    let mut playback = MediaSourceState::new(bridge.id, h.config.max_video_buffer_bytes, h.config.max_audio_buffer_bytes);
    (playback.ready_state, playback.attached_media) = (MediaSourceReadyState::Open, Some(node));
    let p = ensure_player(h, node);
    p.install_session(session);
    p.taint_flag.store(false, Ordering::Release);
    (p.progressive_ms, p.worker_source) = (Some(playback), Some(bridge.clone()));
    bridge.command(ElementCmd::Attach(attachment));
    true
}

/// `node` stops playing its worker's source, which closes it there.
pub(crate) fn detach(p: &mut MediaPlayerState) {
    let Some(bridge) = p.worker_source.take() else { return };
    p.progressive_ms = None;
    bridge.command(ElementCmd::Detach);
    bridge.claimed.store(false, Ordering::Release);
}

/// The document's turn: apply what the workers did to the sources its elements play.
fn step_elements(h: &mut WebHost) {
    let nodes: Vec<NodeId> = h.media_playback.players.iter().filter(|(_, p)| p.worker_source.is_some()).map(|(&n, _)| n).collect();
    for node in nodes {
        loop {
            let Some(p) = h.media_playback.players.get(&node) else { break };
            let Some(bridge) = p.worker_source.clone() else { break };
            bridge.current_time_ns.store(p.current_time_ns, Ordering::Relaxed);
            bridge.element_failed.store(p.error.is_some(), Ordering::Relaxed);
            let Some((attachment, op)) = bridge.to_element.pop() else { break };
            if attachment == bridge.attachment.load(Ordering::Acquire) { apply(h, node, op); }
        }
    }
}

fn duration_changed(h: &mut WebHost, node: NodeId) {
    h.media_playback.pending_node_events.push_back((node, "durationchange"));
}

fn apply(h: &mut WebHost, node: NodeId, op: MirrorOp) {
    let Some(p) = h.media_playback.players.get_mut(&node) else { return };
    let current_time_ns = p.current_time_ns;
    let Some(ms) = p.progressive_ms.as_mut() else { return };
    let find = |ms: &mut MediaSourceState, id: u64| ms.source_buffers.iter().position(|s| s.id == id);
    match op {
        MirrorOp::AddSourceBuffer { sb, mime, container, max } => ms.source_buffers.push(SourceBufferState::new(sb, mime, container, max.0, max.1)),
        MirrorOp::RemoveSourceBuffer(sb) => ms.source_buffers.retain(|s| s.id != sb),
        MirrorOp::Abort(sb) => {
            if let Some(i) = find(ms, sb) { ms.source_buffers[i].reset_parser_state(); }
        }
        MirrorOp::ChangeType { sb, mime, container } => {
            if let Some(i) = find(ms, sb) { ms.source_buffers[i].change_type(&mime, container); }
        }
        MirrorOp::LiveSeekableRange(range) => ms.live_seekable_range = range,
        MirrorOp::Duration(seconds) => {
            if matches!(ms.change_duration(seconds), Ok(true)) {
                let end = ms.duration_ns.filter(|&d| current_time_ns > d);
                duration_changed(h, node);
                if let Some(end) = end { seek_media(h, node, end as f64 / 1e9); }
            }
        }
        MirrorOp::EndOfStream(error) => {
            ms.ready_state = MediaSourceReadyState::Ended;
            match error {
                Some(code) => media_source_failed(h, node, code, "MediaSource endOfStream(error)"),
                None => {
                    let end = ms.highest_buffered_end_ns().unwrap_or(0);
                    let changed = ms.set_buffered_duration(end);
                    // Even at unchanged duration, an ended stream may now
                    // need to preview the last frame of a shorter video track.
                    p.retarget_seek();
                    if changed { duration_changed(h, node); }
                    if current_time_ns > end { seek_media(h, node, end as f64 / 1e9); }
                }
            }
        }
        MirrorOp::Tracks { sb, tracks, got_init, duration } => {
            let Some(i) = find(ms, sb) else {
                media_source_failed(h, node, 3, "Missing worker SourceBuffer");
                return;
            };
            ms.ready_state = MediaSourceReadyState::Open;
            ms.source_buffers[i].accept(*tracks, current_time_ns);
            let changed = duration.is_some_and(|d| ms.set_buffered_duration(d));
            let (all_inits, dims) = (ms.all_inits_received(), ms.video_dimensions());
            if changed { duration_changed(h, node); }
            if got_init && all_inits { media_metadata(h, node, dims); }
        }
    }
}

/// One turn of either end.
pub(super) fn step(h: &mut WebHost) {
    step_worker_sources(h);
    step_elements(h);
}
