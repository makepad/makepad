//! Headset-local presentation. The app replaces pending snapshots, the TLS thread
//! versions and sends changes, and a strand prepares mesh chunks off both threads.

use super::XrServer;
use makepad_desk_link::xr::{
    chunk_mesh, codecs, LocalLightProbe, LocalMeshInstance, LocalMeshPayload, LocalOverlayFrame,
    LocalUiEvent, SplitStats, XrServerMsg,
};
use makepad_widgets::makepad_platform::thread::{Class, Ticket};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// One short TLS record including framing. Only one goes out between checks for video.
const CHUNK_BYTES: usize = 8 * 1024;

#[derive(Default)]
pub(super) struct XrSplitHost {
    codecs: AtomicU32,
    enabled: AtomicBool,
    half_rate: AtomicBool,
    session: Mutex<Session>,
    meshes: Mutex<Meshes>,
}

#[derive(Default)]
struct Session {
    pending: Snapshots,
    events: Vec<LocalUiEvent>,
    stats: Option<SplitStats>,
}

#[derive(Default)]
struct Snapshots {
    overlay: Option<LocalOverlayFrame>,
    instances: Option<Vec<LocalMeshInstance>>,
    probe: Option<LocalLightProbe>,
}

/// Owned by this link's TLS pump. Never compare or encode a snapshot under a lock.
#[derive(Default)]
pub(super) struct SplitSender {
    last: Snapshots,
    overlay_seq: u64,
    instance_seq: u64,
    load: f64,
}

impl SplitSender {
    pub(super) fn report(&mut self, host: &XrSplitHost, stats: SplitStats) -> bool {
        if !host.report(stats) { return false; }
        // Off and on can arrive in the same read, with no pump turn in between.
        self.last = Snapshots::default();
        true
    }

    /// Changing only a timestamp or sequence does not dirty the overlay. Pulse
    /// animations run on the headset's clock between updates.
    pub(super) fn updates(&mut self, host: &XrSplitHost, mut send: impl FnMut(&XrServerMsg) -> Result<(), String>) -> Result<(), String> {
        if !host.active() {
            self.last = Snapshots::default();
            return Ok(());
        }
        let next = std::mem::take(&mut host.session.lock().unwrap().pending);
        if let Some(mut frame) = next.overlay {
            let prev = self.last.overlay.as_ref();
            let shapes = prev.is_some_and(|p| p.shapes == frame.shapes);
            let panels = prev.is_some_and(|p| p.panels == frame.panels);
            if !shapes || !panels || prev.is_none_or(|p| p.omit_flags != frame.omit_flags || p.tips != frame.tips) {
                self.overlay_seq += 1;
                frame.seq = self.overlay_seq;
                let flags = frame.omit_flags;
                let keep_shapes = if shapes && !frame.shapes.is_empty() {
                    frame.omit_flags |= LocalOverlayFrame::KEEP_SHAPES;
                    std::mem::take(&mut frame.shapes)
                } else { Vec::new() };
                let keep_panels = if panels && !frame.panels.is_empty() {
                    frame.omit_flags |= LocalOverlayFrame::KEEP_PANELS;
                    std::mem::take(&mut frame.panels)
                } else { Vec::new() };
                let msg = XrServerMsg::Overlay(frame);
                send(&msg)?;
                if let XrServerMsg::Overlay(mut frame) = msg {
                    frame.omit_flags = flags;
                    if !keep_shapes.is_empty() { frame.shapes = keep_shapes; }
                    if !keep_panels.is_empty() { frame.panels = keep_panels; }
                    self.last.overlay = Some(frame);
                }
            }
        }
        if let Some(probe) = next.probe {
            if self.last.probe != Some(probe) {
                send(&XrServerMsg::LightProbe(probe))?;
                self.last.probe = Some(probe);
            }
        }
        if let Some(instances) = next.instances {
            if self.last.instances.as_ref() != Some(&instances) {
                self.instance_seq += 1;
                let msg = XrServerMsg::LocalInstances { seq: self.instance_seq, instances };
                send(&msg)?;
                if let XrServerMsg::LocalInstances { instances, .. } = msg {
                    self.last.instances = Some(instances);
                }
            }
        }
        let mesh_ids = std::mem::take(&mut host.meshes.lock().unwrap().drops);
        if !mesh_ids.is_empty() {
            send(&XrServerMsg::MeshDrop { mesh_ids })?;
        }
        Ok(())
    }

    /// The CPU and GPU stages overlap. Smooth their bottleneck over several frames
    /// and require spare time to return to full rate, so a marginal load stays stable.
    pub(super) fn pace(&mut self, host: &XrSplitHost, fps: u32, render_us: u32, gpu_us: u32) {
        if !host.supports(codecs::SPACE_WARP) {
            return;
        }
        let us = render_us.max(gpu_us);
        let sample = us as f64 * fps as f64 / 1e6;
        self.load += (sample.min(2.0) - self.load) * 0.125;
        let half = host.half_rate.load(Ordering::Acquire);
        let heavy = if half { self.load > 0.85 } else { self.load > 1.1 };
        let available = host.session.lock().unwrap().stats.is_none_or(|s| s.flags & SplitStats::SPACE_WARP_ACTIVE != 0);
        host.half_rate.store(heavy && available, Ordering::Release);
    }
}

/// One resident copy per content hash. A ticket disambiguates a new request
/// for the same content after an eviction while the old builder is running.
#[derive(Default)]
struct Meshes {
    by_id: HashMap<u64, Mesh>,
    ticket: u64,
    ready: VecDeque<u64>,
    drops: Vec<u64>,
}

struct Mesh {
    ticket: u64,
    chunks: Vec<Arc<[u8]>>,
    next: usize,
}

impl Meshes {
    fn reserve(&mut self, id: u64) -> Option<u64> {
        let std::collections::hash_map::Entry::Vacant(slot) = self.by_id.entry(id) else { return None };
        self.ticket += 1;
        slot.insert(Mesh { ticket: self.ticket, chunks: Vec::new(), next: 0 });
        Some(self.ticket)
    }

    fn publish(&mut self, id: u64, ticket: u64, chunks: Vec<Arc<[u8]>>) {
        let Some(mesh) = self.by_id.get_mut(&id).filter(|m| m.ticket == ticket) else { return };
        if chunks.is_empty() {
            // The build failed. Allow a later ensure to retry it.
            self.by_id.remove(&id);
        } else {
            mesh.chunks = chunks;
            self.ready.push_back(id);
        }
    }

    fn replay(&mut self) {
        self.ready.clear();
        self.drops.clear();
        for (&id, mesh) in &mut self.by_id {
            mesh.next = 0;
            if !mesh.chunks.is_empty() {
                self.ready.push_back(id);
            }
        }
    }

    fn remove(&mut self, id: u64) -> Option<Mesh> {
        let mesh = self.by_id.remove(&id)?;
        if mesh.next != 0 {
            self.drops.push(id);
        }
        Some(mesh)
    }

    fn next_chunk(&mut self) -> Option<Arc<[u8]>> {
        // An eviction ordered before a re-ensure must reach the viewer first.
        if !self.drops.is_empty() {
            return None;
        }
        while let Some(&id) = self.ready.front() {
            if let Some(mesh) = self.by_id.get_mut(&id) {
                if let Some(bytes) = mesh.chunks.get(mesh.next) {
                    mesh.next += 1;
                    return Some(bytes.clone());
                }
            }
            self.ready.pop_front();
        }
        None
    }
}

impl XrSplitHost {
    /// The active link owns this state until teardown, including on standby handoffs.
    pub(super) fn reset(&self, decodes: u32) {
        self.codecs.store(0, Ordering::Release);
        self.half_rate.store(false, Ordering::Release);
        *self.session.lock().unwrap() = Session::default();
        if decodes & codecs::SPLIT_XR != 0 {
            self.meshes.lock().unwrap().replay();
        }
        self.enabled.store(true, Ordering::Release);
        self.codecs.store(decodes, Ordering::Release);
    }

    fn supports(&self, bits: u32) -> bool {
        self.codecs.load(Ordering::Acquire) & bits != 0
    }

    fn active(&self) -> bool {
        self.supports(codecs::SPLIT_XR) && self.enabled.load(Ordering::Acquire)
    }

    pub(super) fn render_pose(&self, seq: u64) -> bool {
        seq & 1 == 0 || !self.half_rate.load(Ordering::Acquire)
    }

    fn overlay(&self, mut overlay: LocalOverlayFrame) {
        if !self.active() {
            return;
        }
        overlay.omit_flags &= !(LocalOverlayFrame::KEEP_SHAPES | LocalOverlayFrame::KEEP_PANELS);
        if !self.supports(codecs::MULTI_QUAD) {
            overlay.panels.clear();
            overlay.omit_flags &= !(LocalOverlayFrame::OMIT_PANELS | LocalOverlayFrame::OMIT_WRIST);
        }
        self.session.lock().unwrap().pending.overlay = Some(overlay);
    }

    pub(super) fn event(&self, event: LocalUiEvent) -> bool {
        if !self.active() || event.hand > 1 || event.kind > LocalUiEvent::TOGGLE || !event.value.is_finite() {
            return false;
        }
        let mut session = self.session.lock().unwrap();
        let wake = session.events.is_empty();
        session.events.push(event);
        wake
    }

    pub(super) fn report(&self, stats: SplitStats) -> bool {
        if !self.supports(codecs::SPLIT_XR) {
            return false;
        }
        let mut session = self.session.lock().unwrap();
        session.stats = Some(stats);
        let enabled = stats.flags & SplitStats::SPLIT_ENABLED != 0;
        if stats.flags & SplitStats::SPACE_WARP_ACTIVE == 0 {
            self.half_rate.store(false, Ordering::Release);
        }
        if self.enabled.swap(enabled, Ordering::AcqRel) == enabled {
            return false;
        }
        session.pending = Snapshots::default();
        session.events.clear();
        true
    }

    /// Hold only an Arc while writing. An incoming picture waits at most one chunk.
    pub(super) fn send_bulk(&self, send: impl FnOnce(&[u8]) -> Result<(), String>) -> Result<(), String> {
        if self.active() {
            let bytes = self.meshes.lock().unwrap().next_chunk();
            if let Some(bytes) = bytes {
                send(&bytes)?;
            }
        }
        Ok(())
    }
}

impl XrServer {
    /// True for a linked split-capable viewer until it opts out in its SplitStats.
    pub fn split_active(&self) -> bool {
        self.shared.split.active()
    }

    /// The viewer advertised SpaceWarp. Its current submission status is in
    /// [Self::latest_split_stats].
    pub fn space_warp_active(&self) -> bool {
        self.shared.split.supports(codecs::SPACE_WARP)
    }

    /// Check this as well as [Self::split_active] before omitting panels from the eyes.
    pub fn multi_quad_active(&self) -> bool {
        self.shared.split.supports(codecs::MULTI_QUAD)
    }

    /// True when heavy host frames are paced on alternate headset display ticks.
    pub fn half_rate(&self) -> bool {
        self.shared.split.half_rate.load(Ordering::Acquire)
    }

    /// Replace the snapshot awaiting this viewer. The host sequences changed
    /// content. Keep drawing panels into the eyes for a viewer without quads.
    pub fn set_split_overlay(&self, overlay: LocalOverlayFrame) {
        self.shared.split.overlay(overlay);
    }

    /// Ensure a content hash (e.g. [LocalMeshPayload::mesh_id]) is resident.
    /// Capture owned input, typically an Arc. The builder, compression and wire
    /// framing run on the app's pool once per hash, including across reconnects.
    /// Use [Self::drop_local_meshes] to release the host and viewer copies.
    pub fn ensure_local_mesh(&self, mesh_id: u64, build: impl FnOnce() -> LocalMeshPayload + Send + 'static) {
        if !self.split_active() {
            return;
        }
        let shared = self.shared.clone();
        let Some(ticket) = shared.split.meshes.lock().unwrap().reserve(mesh_id) else { return };
        self.host.mesh_builds.submit(Class::Visible, Ticket::none(), move |_| {
            let current = shared.split.meshes.lock().unwrap().by_id.get(&mesh_id).is_some_and(|m| m.ticket == ticket);
            if !current {
                return;
            }
            let chunks = match chunk_mesh(mesh_id, &build(), CHUNK_BYTES) {
                Ok(chunks) => chunks.into_iter().map(|msg| Arc::from(msg.encode())).collect(),
                Err(e) => {
                    (shared.log)(&format!("xr host: cannot encode local mesh {mesh_id}: {e}"));
                    Vec::new()
                }
            };
            shared.split.meshes.lock().unwrap().publish(mesh_id, ticket, chunks);
        }).detach();
    }

    pub fn drop_local_meshes(&self, mesh_ids: &[u64]) {
        for &id in mesh_ids {
            let removed = self.shared.split.meshes.lock().unwrap().remove(id);
            drop(removed);
        }
    }

    /// The complete set, including an empty set on the last removal.
    pub fn set_local_instances(&self, instances: Vec<LocalMeshInstance>) {
        if self.split_active() {
            self.shared.split.session.lock().unwrap().pending.instances = Some(instances);
        }
    }

    pub fn set_light_probe(&self, probe: LocalLightProbe) {
        if self.split_active() {
            self.shared.split.session.lock().unwrap().pending.probe = Some(probe);
        }
    }

    /// On a UI signal or frame, take this viewer's actions in arrival order.
    pub fn drain_local_ui_events(&self) -> Vec<LocalUiEvent> {
        std::mem::take(&mut self.shared.split.session.lock().unwrap().events)
    }

    pub fn latest_split_stats(&self) -> Option<SplitStats> {
        self.shared.split.session.lock().unwrap().stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_desk_link::xr::{LocalQuadPanel, MeshReassembler, XrClientMsg};
    use makepad_desk_link::Inbox;

    fn received(bytes: &[u8]) -> XrServerMsg {
        let mut inbox = Inbox::default();
        inbox.feed(bytes);
        let (tag, payload) = inbox.next().unwrap().unwrap();
        assert!(inbox.next().unwrap().is_none());
        XrServerMsg::decode(tag, &payload).unwrap()
    }

    fn updates(sender: &mut SplitSender, host: &XrSplitHost) -> Vec<XrServerMsg> {
        let mut messages = Vec::new();
        sender.updates(host, |msg| {
            assert!(host.session.try_lock().is_ok());
            assert!(host.meshes.try_lock().is_ok());
            messages.push(received(&msg.encode()));
            Ok(())
        }).unwrap();
        messages
    }

    #[test]
    fn only_a_negotiated_active_viewer_gets_local_content_and_can_send_input() {
        fn threadsafe<T: Send + Sync>() {}
        threadsafe::<XrServer>();
        let host = XrSplitHost::default();
        let mut sender = SplitSender::default();
        let overlay = LocalOverlayFrame {
            omit_flags: LocalOverlayFrame::OMIT_PANELS | LocalOverlayFrame::OMIT_TIPS,
            panels: vec![LocalQuadPanel { panel_id: 7, ..Default::default() }],
            ..Default::default()
        };
        let event = LocalUiEvent { panel_id: 7, action_id: 3, kind: LocalUiEvent::PRESS, ..Default::default() };
        let report = SplitStats { flags: SplitStats::SPLIT_ENABLED, ..Default::default() };
        host.reset(codecs::H264);
        host.overlay(overlay.clone());
        assert!(!host.report(report));
        assert!(!host.event(event));
        assert!(updates(&mut sender, &host).is_empty());

        host.reset(codecs::SPLIT_XR);
        host.overlay(overlay.clone());
        let messages = updates(&mut sender, &host);
        let [XrServerMsg::Overlay(frame)] = messages.as_slice() else { panic!("expected overlay") };
        assert_eq!(frame.omit_flags, LocalOverlayFrame::OMIT_TIPS);
        assert!(frame.panels.is_empty());

        host.reset(codecs::SPLIT_XR | codecs::MULTI_QUAD);
        assert!(host.report(SplitStats::default()));
        assert!(!host.active());
        assert!(!host.event(event));
        assert!(host.report(report));
        host.overlay(overlay.clone());
        let messages = updates(&mut sender, &host);
        let [XrServerMsg::Overlay(frame)] = messages.as_slice() else { panic!("expected overlay") };
        assert_eq!(frame.panels, overlay.panels);
        let bytes = XrClientMsg::LocalUiEvent(event).encode();
        let XrClientMsg::LocalUiEvent(action) = XrClientMsg::decode(bytes[0], &bytes[5..]).unwrap() else { panic!("expected event") };
        assert!(host.event(action), "wake the app once per batch");
        let release = LocalUiEvent { kind: LocalUiEvent::RELEASE, ..event };
        assert!(!host.event(release));
        assert_eq!(host.session.lock().unwrap().events, [event, release]);
        assert_eq!(host.session.lock().unwrap().stats, Some(report));
        host.reset(0);
        assert!(!host.active());
        assert!(host.session.lock().unwrap().events.is_empty());
        assert_eq!(host.session.lock().unwrap().stats, None);
    }

    #[test]
    fn snapshots_coalesce_version_and_send_only_changes() {
        let host = XrSplitHost::default();
        let mut sender = SplitSender::default();
        host.reset(codecs::SPLIT_XR);
        let snapshot = |time_s, enabled| {
            let mut session = host.session.lock().unwrap();
            let mut frame = LocalOverlayFrame { seq: 52, time_s, ..Default::default() };
            frame.tips.enabled = enabled;
            session.pending.overlay = Some(frame);
            session.pending.probe = Some(LocalLightProbe { exposure: 2.0, ..Default::default() });
            session.pending.instances = Some(vec![LocalMeshInstance::default()]);
        };
        snapshot(1.0, false);
        snapshot(2.0, true);
        let messages = updates(&mut sender, &host);
        let [
            XrServerMsg::Overlay(frame),
            XrServerMsg::LightProbe(probe),
            XrServerMsg::LocalInstances { seq: 1, instances },
        ] = messages.as_slice() else { panic!("expected all snapshots") };
        assert_eq!((frame.seq, frame.time_s, frame.tips.enabled), (1, 2.0, true));
        assert_eq!(probe.exposure, 2.0);
        assert_eq!(instances.len(), 1);
        snapshot(3.0, true);
        assert!(updates(&mut sender, &host).is_empty());
        snapshot(4.0, false);
        host.session.lock().unwrap().pending.instances = Some(Vec::new());
        assert!(matches!(updates(&mut sender, &host).as_slice(), [
            XrServerMsg::Overlay(LocalOverlayFrame { seq: 2, .. }),
            XrServerMsg::LocalInstances { seq: 2, instances },
        ] if instances.is_empty()));
    }

    #[test]
    fn overlay_deltas_preserve_lists_clear_and_restart() {
        let host = XrSplitHost::default();
        let mut sender = SplitSender::default();
        host.reset(codecs::SPLIT_XR | codecs::MULTI_QUAD);
        let mut frame = LocalOverlayFrame {
            panels: vec![LocalQuadPanel { title: "x".repeat(4096), ..Default::default() }],
            shapes: vec![Default::default()],
            ..Default::default()
        };
        let send = |sender: &mut SplitSender, snapshot: &LocalOverlayFrame| {
            host.overlay(snapshot.clone());
            let mut messages = updates(sender, &host);
            assert_eq!(messages.len(), 1);
            let XrServerMsg::Overlay(delta) = messages.pop().unwrap() else { panic!("expected overlay") };
            delta
        };
        assert_eq!(send(&mut sender, &frame).panels, frame.panels);
        frame.shapes[0].center[0] = 1.;
        let delta = send(&mut sender, &frame);
        assert_eq!(delta.omit_flags, LocalOverlayFrame::KEEP_PANELS);
        assert!(delta.panels.is_empty());
        assert_eq!(delta.shapes, frame.shapes);
        assert!(XrServerMsg::Overlay(delta).encode().len() < 200);
        frame.tips.enabled = true;
        let delta = send(&mut sender, &frame);
        assert_eq!(delta.omit_flags, LocalOverlayFrame::KEEP_PANELS | LocalOverlayFrame::KEEP_SHAPES);
        assert!(delta.shapes.is_empty() && delta.panels.is_empty());
        assert!(sender.report(&host, SplitStats::default()));
        assert!(sender.report(&host, SplitStats { flags: SplitStats::SPLIT_ENABLED, ..Default::default() }));
        let full = send(&mut sender, &frame);
        assert_eq!(full.omit_flags, 0);
        assert_eq!(full.panels, frame.panels);
        assert_eq!(full.shapes, frame.shapes);
        frame.panels.clear();
        let delta = send(&mut sender, &frame);
        assert_eq!(delta.omit_flags, LocalOverlayFrame::KEEP_SHAPES);
        assert!(delta.panels.is_empty());
    }

    #[test]
    fn one_bulk_chunk_per_gap_and_one_transfer_per_hash_per_session() {
        let host = XrSplitHost::default();
        host.reset(codecs::SPLIT_XR);
        let mesh = LocalMeshPayload {
            positions: vec![[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            indices: vec![0, 1, 2],
            ..Default::default()
        };
        let id = mesh.mesh_id().unwrap();
        let chunks = chunk_mesh(id, &mesh, 9).unwrap();
        assert!(chunks.len() > 1);
        {
            let mut cache = host.meshes.lock().unwrap();
            let ticket = cache.reserve(id).unwrap();
            assert!(cache.reserve(id).is_none());
            cache.publish(id, ticket, chunks.iter().map(|m| Arc::from(m.encode())).collect());
        }
        let mut viewer = MeshReassembler::default();
        for _ in 0..2 {
            for (i, chunk) in chunks.iter().enumerate() {
                let mut sent = false;
                host.send_bulk(|bytes| {
                    assert!(host.meshes.try_lock().is_ok());
                    let msg = received(bytes);
                    assert_eq!(&msg, chunk);
                    assert_eq!(viewer.push(&msg).unwrap(), (i + 1 == chunks.len()).then(|| (id, mesh.clone())));
                    sent = true;
                    Ok(())
                }).unwrap();
                assert!(sent);
            }
            host.send_bulk(|_| panic!("duplicate transfer")).unwrap();
            host.reset(0);
            host.reset(codecs::H264);
            host.send_bulk(|_| panic!("unnegotiated transfer")).unwrap();
            host.reset(codecs::SPLIT_XR);
        }
        host.send_bulk(|bytes| {
            assert!(viewer.push(&received(bytes)).unwrap().is_none());
            Ok(())
        }).unwrap();
        host.meshes.lock().unwrap().remove(id);
        let mut sender = SplitSender::default();
        assert_eq!(updates(&mut sender, &host), [XrServerMsg::MeshDrop { mesh_ids: vec![id] }]);
        host.send_bulk(|_| panic!("evicted transfer continued")).unwrap();
        assert!(updates(&mut sender, &host).is_empty());
    }

    #[test]
    fn a_builder_finishing_after_eviction_cannot_replace_the_new_mesh() {
        let mut meshes = Meshes::default();
        let old = meshes.reserve(3).unwrap();
        meshes.remove(3);
        let new = meshes.reserve(3).unwrap();
        meshes.publish(3, old, vec![Arc::from([1])]);
        assert!(meshes.next_chunk().is_none());
        meshes.publish(3, new, vec![Arc::from([2])]);
        assert_eq!(&*meshes.next_chunk().unwrap(), &[2]);
        assert!(meshes.next_chunk().is_none());
    }

    #[test]
    fn space_warp_tracks_sustained_load_and_keeps_phase_after_a_lost_pose() {
        let host = XrSplitHost::default();
        for hz in [90, 120] {
            let mut sender = SplitSender::default();
            host.reset(codecs::SPLIT_XR);
            for _ in 0..30 { sender.pace(&host, hz, 18000, 1000); }
            assert!(host.render_pose(1));
            host.reset(codecs::SPACE_WARP | codecs::SPLIT_XR);
            sender.pace(&host, hz, 1000, 18000);
            assert!(host.render_pose(1), "an isolated spike keeps full rate");
            for _ in 0..30 { sender.pace(&host, hz, 1000, 16000); }
            assert_eq!((0..hz as u64).filter(|&s| host.render_pose(s)).count(), hz as usize / 2);
            assert!(host.render_pose(2) && !host.render_pose(5) && host.render_pose(6));
            for _ in 0..30 { sender.pace(&host, hz, 1000, 2000); }
            assert!(host.render_pose(7));
            for _ in 0..30 { sender.pace(&host, hz, 16000, 2000); }
            assert!(!host.render_pose(7));
            host.report(SplitStats { flags: SplitStats::SPLIT_ENABLED, ..Default::default() });
            sender.pace(&host, hz, 16000, 2000);
            assert!(host.render_pose(7), "runtime fallback restores full rate");
        }
    }
}
