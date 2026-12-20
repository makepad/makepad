#![forbid(unsafe_code)]

use makepad_web_net::{CancelToken, Url};
use makepad_web_runtime::{
    browser_host::*, OriginStorage, OriginWorkerQuota, PortHub, StorageGrant, StorageKey, StorageNamespace,
};
use makepad_web_types::{self as wt, gpu_surface::*};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

fn context() -> ContextSpec {
    let mut init = RendererInitConfig::default();
    init.fetch_workers = 1;
    init.enable_js = true;
    ContextSpec { namespace: StorageNamespace::transient(), incognito: false, init,
        allow_local_network: false, allow_file_urls: false, label: None }
}

fn tab() -> TabSpec {
    TabSpec { initial_url: "https://example.test/".into(), viewport: wt::Size::new(300., 200.),
        dpi: 1., dark: false, visible: true }
}

#[test]
fn capability_broker_authenticates_peer_and_enforces_revocation_and_oneshot() {
    let broker = CapabilityBroker::new();
    let scope = CapabilityScope::Downloads { origin: Url::parse(&tab().initial_url).unwrap().origin() };
    let mut authorized = 0;
    let mut previous = 0;
    for id in 1..=2 {
        let ctx = BrowserContextId(id);
        let process = ProcessIncarnation(id + 10);
        let peer = AuthenticatedPeer { context_id: ctx, process_incarnation: process };
        let other = AuthenticatedPeer { context_id: BrowserContextId(3 - id), process_incarnation: process };
        let wrong = AuthenticatedPeer { process_incarnation: ProcessIncarnation(13 - id), ..peer };
        let tab_id = TabHandle(44);
        let frame_id = FrameId(6);
        let doc_incarnation = DocIncarnation(92);
        broker.bind_frame(ctx, tab_id, frame_id).unwrap();
        let mut mint = |lifetime| {
            let g = broker.mint(peer, scope.clone(), lifetime).unwrap();
            assert_eq!(g.version, CAPABILITY_PROTOCOL_VERSION);
            assert!(g.id.0 > previous);
            previous = g.id.0;
            g.id
        };
        let doc = mint(CapabilityLifetime::Document { frame_id, doc_incarnation });
        assert!(matches!(broker.mint(other, scope.clone(), CapabilityLifetime::Context), Err(BrokerError::ContextMismatch { .. })));
        let tab = mint(CapabilityLifetime::Tab { tab_id });
        let context = mint(CapabilityLifetime::Context);
        let once = mint(CapabilityLifetime::OneShot { deadline_ms: 10 });
        let expired = mint(CapabilityLifetime::OneShot { deadline_ms: 9 });
        let call = |p, id| broker.authorize(p, id, 9, |s| s == &scope);
        assert!(matches!(broker.authorize(peer, once, 9, |_| false), Err(BrokerError::ScopeViolation { .. })));
        for cap in [doc, tab, context, once] {
            assert!(matches!(call(other, cap), Err(BrokerError::ContextMismatch { .. })));
            assert!(matches!(call(wrong, cap), Err(BrokerError::PeerMismatch { .. })));
            call(peer, cap).unwrap();
            authorized += 1;
        }
        assert_eq!(call(peer, once), Err(BrokerError::Revoked(once)));
        assert_eq!(call(peer, expired), Err(BrokerError::Expired(expired)));
        assert_eq!(broker.revoke_document(ctx, frame_id, doc_incarnation), 1);
        assert_eq!(call(peer, doc), Err(BrokerError::Revoked(doc)));
        let child = mint(CapabilityLifetime::Document { frame_id, doc_incarnation: DocIncarnation(93) });
        call(peer, child).unwrap();
        assert_eq!(broker.revoke_tab(ctx, tab_id), 2);
        for id in [child, tab] { assert_eq!(call(peer, id), Err(BrokerError::Revoked(id))); }
        call(peer, context).unwrap();
        assert_eq!(broker.revoke_process(process), 1);
        assert_eq!(call(peer, context), Err(BrokerError::Revoked(context)));
        assert!(broker.mint(peer, scope.clone(), CapabilityLifetime::Context).is_err());
    }
    assert_eq!(authorized, 8);
}

#[test]
fn process_isolation_key_never_pools_across_contexts_coop_or_sandbox() {
    let host = InProcessBrowserHost::default();
    let spec = context();
    let a = host.create_context(spec.clone()).unwrap();
    let b = host.create_context(spec).unwrap();
    let place = |ctx, group, nonce| {
        let tab = host.open_html(ctx, tab(), "<p>site</p>".into(), group, nonce).unwrap();
        host.frame_tree(ctx, tab).unwrap().frames[0].process_incarnation
    };
    let first = place(a, 0, 0);
    assert_eq!(first, place(a, 0, 0));
    assert_ne!(first, place(b, 0, 0));
    assert_ne!(first, place(a, 1, 0));
    assert_ne!(first, place(a, 0, 7));
    assert_eq!(host.context_info(a).unwrap().process_count, 3);
    assert_eq!(host.context_info(b).unwrap().process_count, 1);
    assert!(host.destroy_context(a).unwrap().is_clean());
    assert!(host.destroy_context(b).unwrap().is_clean());
}

struct Microphone(AtomicBool);

impl wt::AudioCaptureHandle for Microphone {
    fn actual_settings(&self) -> (u32, u8, bool) { (48_000, 1, false) }
    fn drain_chunks(&self, _: &mut Vec<wt::CapturedAudioChunk>) {}
    fn stop(&self) { self.0.store(false, Ordering::Release); }
}

#[test]
fn context_destruction_tears_down_all_seven_subsystems_atomically() {
    let host = Arc::new(InProcessBrowserHost::default());
    let ctx = host.create_context(context()).unwrap();
    let url = Url::parse(&tab().initial_url).unwrap();
    let tab = host.open_html(ctx, tab(), "<p>resources</p>".into(), 0, 0).unwrap();
    let node = host.frame_tree(ctx, tab).unwrap().frames.remove(0);
    host.a11y_page_state(ctx, tab, node.frame_id).unwrap();
    let peer = AuthenticatedPeer { context_id: ctx, process_incarnation: node.process_incarnation };
    let broker = host.capability_broker();
    let cap = broker.mint(peer, CapabilityScope::Downloads { origin: url.origin() }, CapabilityLifetime::Context).unwrap();
    let call = || broker.authorize(peer, cap.id, 0, |_| true);
    call().unwrap();
    let network = CancelToken::new();
    let port_hub = PortHub::new();
    let (a, b) = port_hub.create_entangled_pair(None, None);
    assert!(port_hub.is_entangled(b));
    let quota = OriginWorkerQuota::new(1);
    let worker = quota.try_acquire("site").unwrap();
    let local = Arc::new(OriginStorage::new());
    let storage = StorageGrant::for_document(&url, &url, local.clone(), Arc::default(), 100).unwrap();
    let tx = CancelToken::new();
    let abort = tx.clone();
    let pin = Arc::new(());
    let mic = Arc::new(Microphone(AtomicBool::new(true)));
    let gpu = host.gpu_surface_broker();
    let (surface, _) = gpu.create_surface(ctx.0, peer.process_incarnation.0, SurfaceProducerKind::Canvas2d, vec![
        SurfaceSlotSpec { backing_alloc: 1, vram_bytes: 4, width: 1, height: 1,
            format: wt::GpuTextureFormat::Rgba8Unorm, layout: SurfacePlaneLayout::Rgba8 },
    ]).unwrap();
    gpu.acquire_for_producer(surface, peer.process_incarnation.0).unwrap();
    let subscription = CancelToken::new();
    host.attach_resources(ctx, ContextResources {
        network: vec![network.clone()], ports: vec![(port_hub.clone(), a)], workers: vec![Box::new(move || drop(worker))],
        storage_grants: vec![storage], storage_transactions: vec![Box::new(move || abort.cancel())],
        storage_pins: vec![Box::new(pin.clone())], microphones: vec![mic.clone()], subscriptions: vec![subscription.clone()],
        ..Default::default()
    }).unwrap();
    let check = host.clone();
    let _registration = network.on_cancel(move || {
        assert_eq!(check.context_info(ctx).unwrap().state, ContextDestroyState::Draining);
        assert_eq!(check.capability_broker().authorize(peer, cap.id, 0, |_| true), Err(BrokerError::ContextDraining(ctx)));
    });
    let report = host.destroy_context(ctx).unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert!([report.revoked_capabilities, report.cancelled_network_streams, report.closed_messaging_endpoints,
        report.terminated_workers, report.aborted_storage_txs, report.released_storage_pins, report.stopped_media_captures,
        report.retired_gpu_leases, report.cancelled_agent_subscriptions, report.killed_processes].into_iter().all(|n| n > 0));
    assert!(network.is_cancelled() && tx.is_cancelled() && subscription.is_cancelled());
    assert!(!port_hub.is_entangled(b));
    assert_eq!(quota.active("site"), 0);
    assert_eq!(Arc::strong_count(&local), 1);
    assert_eq!(Arc::strong_count(&pin), 1);
    assert!(!mic.0.load(Ordering::Acquire));
    assert_eq!(gpu.stats().live_allocations, 0);
    assert_eq!(call(), Err(BrokerError::ContextDraining(ctx)));
    assert_eq!(host.list_tabs(ctx), Err(HostError::ContextNotFound(ctx)));
}

#[test]
fn isolated_world_lifecycle_preserves_page_realm_isolation() {
    let host = InProcessBrowserHost::default();
    let ctx = host.create_context(context()).unwrap();
    let html = r#"<button id="action">act</button><script>
        window.onlyInPage = 'intact';
        Object.prototype.pageMark = 23;
        document.getElementById('action').onclick = () => {
            document.title = window.onlyInPage + '-' + ({}).pageMark;
        };
    </script>"#;
    let tab = host.open_html(ctx, tab(), html.into(), 0, 0).unwrap();
    let frame = host.frame_tree(ctx, tab).unwrap().root_frame_id;
    let spec = IsolatedWorldSpec { name: "inspector".into(), allow_dom_mutation: false, allow_network: false };
    let a = host.create_isolated_world(ctx, tab, frame, spec.clone()).unwrap();
    let b = host.create_isolated_world(ctx, tab, frame, spec).unwrap();
    let (seq, events) = host.poll_events(ctx, 0, usize::MAX).unwrap();
    assert!(events.iter().any(|e| matches!(e.kind, HostEventKind::FrameCommitted { tab_id, frame_id, .. }
        if tab_id == tab && frame_id == frame)));
    assert!(events.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    assert_eq!(events.last().unwrap().seq, seq);
    assert!(host.poll_events(ctx, seq, usize::MAX).unwrap().1.is_empty());
    let first = host.isolated_world(ctx, a).unwrap();
    let second = host.isolated_world(ctx, b).unwrap();
    assert_ne!(a, b);
    assert_ne!(makepad_js::RealmId(first.realm_id), makepad_js::RealmId(0));
    assert_ne!(first.realm_id, second.realm_id);
    assert_ne!(first.realm_incarnation, second.realm_incarnation);
    assert_eq!(first.doc_incarnation.0, host.latest_frame(ctx, tab, frame).unwrap().unwrap().doc_incarnation);
    host.destroy_isolated_world(ctx, a).unwrap();
    assert!(host.destroy_isolated_world(ctx, a).is_err());
    let action = wt::AiBrowserAction::Click { target: wt::AiLocator::Css { selector: "#action".into(), nth: 0 }, button: 0 };
    let issue = || host.a11y_grant(ctx, tab, frame, std::slice::from_ref(&action)).unwrap().remove(0).unwrap();
    let grant = issue();
    host.set_private_sign_in(ctx, tab, true).unwrap();
    assert_eq!(host.a11y_execute_granted(ctx, tab, frame, &grant), Err(HostError::PrivateTabRefused));
    host.set_private_sign_in(ctx, tab, false).unwrap();
    assert!(host.a11y_execute_granted(ctx, tab, frame, &grant).is_err());
    let grant = issue();
    assert!(host.a11y_execute_granted(ctx, tab, FrameId(frame.0 + 1), &grant).is_err());
    host.a11y_execute_granted(ctx, tab, frame, &grant).unwrap().unwrap();
    assert!(host.a11y_execute_granted(ctx, tab, frame, &grant).is_err());
    assert_eq!(host.a11y_page_state(ctx, tab, frame).unwrap().title, "intact-23");
    let cap = host.network_capability(ctx, tab, frame).unwrap().unwrap();
    let process_incarnation = host.frame_tree(ctx, tab).unwrap().frames[0].process_incarnation;
    let peer = AuthenticatedPeer { context_id: ctx, process_incarnation };
    host.capability_broker().authorize(peer, cap, 0, |scope| matches!(scope, CapabilityScope::Network { .. })).unwrap();
    host.navigate(ctx, tab, "about:blank".into()).unwrap();
    assert_eq!(host.capability_broker().authorize(peer, cap, 0, |_| true), Err(BrokerError::Revoked(cap)));
    assert!(host.isolated_world(ctx, b).is_err());
    assert!(host.destroy_context(ctx).unwrap().is_clean());
}

#[test]
fn host_fork_observes_committed_storage_at_one_boundary() {
    let host = InProcessBrowserHost::default();
    let ctx = host.create_context(context()).unwrap();
    let key = StorageKey::LocalStorage(b"key".to_vec());
    let commit = host.storage_commit(ctx, [(key.clone(), Some(Arc::from(&b"before"[..])))].into()).unwrap();
    let receipt = host.fork_context(ctx, Default::default()).unwrap();
    assert_eq!(receipt.boundary_seq, commit);
    let child = receipt.fork_context_id;
    host.storage_commit(ctx, [(key.clone(), None)].into()).unwrap();
    assert_eq!(host.storage_read(ctx, &key).unwrap(), None);
    assert_eq!(host.storage_read(child, &key).unwrap().as_deref(), Some(&b"before"[..]));
    assert!(host.destroy_context(child).unwrap().is_clean());
    assert!(host.retention_pressure(ctx).unwrap().holding_forks.is_empty());
    assert!(host.destroy_context(ctx).unwrap().is_clean());
}

#[test]
fn media_tap_shares_only_the_authorized_presented_frame() {
    let broker = CapabilityBroker::new();
    let peer = AuthenticatedPeer { context_id: BrowserContextId(1), process_incarnation: ProcessIncarnation(2) };
    let (tab_id, frame_id, doc_incarnation) = (TabHandle(3), FrameId(4), DocIncarnation(5));
    broker.bind_frame(peer.context_id, tab_id, frame_id).unwrap();
    let grant = |video| broker.mint(peer, CapabilityScope::AiMediaTap {
        tab_id, frame_id, doc_incarnation, video, audio: true,
    }, CapabilityLifetime::Document { frame_id, doc_incarnation }).unwrap().id;
    let (audio, video) = (grant(false), grant(true));
    let gpu = Arc::new(InMemorySurfaceBroker::new());
    let slots = (1..=2).map(|backing_alloc| SurfaceSlotSpec {
        backing_alloc, vram_bytes: 4, width: 1, height: 1,
        format: wt::GpuTextureFormat::Rgba8Unorm, layout: SurfacePlaneLayout::Rgba8,
    }).collect();
    let (id, _) = gpu.create_surface(1, 2, SurfaceProducerKind::VideoDecode, slots).unwrap();
    let publish = || {
        let token = gpu.acquire_for_producer(id, 2).unwrap();
        gpu.submit_frame(token, GpuFenceToken(0)).unwrap();
        token
    };
    let first = publish();
    let frame = wt::GpuSurfaceLease::acquire(gpu.clone(), id, Some((1, 1, Arc::new(vec![12; 4])))).unwrap();
    let next = publish();
    let tap = |cap, doc, source: &wt::GpuSurfaceLease| broker.acquire_video_tap(peer, cap, tab_id, frame_id, doc, source);
    assert!(matches!(tap(audio, doc_incarnation, &frame), Err(BrokerError::ScopeViolation { .. })));
    assert!(matches!(tap(video, DocIncarnation(6), &frame), Err(BrokerError::ScopeViolation { .. })));
    assert!(tap(video, doc_incarnation, &wt::GpuSurfaceLease::from_token(first)).is_err());
    let reader = tap(video, doc_incarnation, &frame).unwrap();
    assert_eq!(reader.token(), first);
    assert!(matches!(gpu.state(first.slot), Some(SurfaceSlotState::CompositorOwned { readers: 2, .. })));
    assert!(matches!(gpu.state(next.slot), Some(SurfaceSlotState::Ready { .. })));
    assert_eq!(broker.revoke_document(peer.context_id, frame_id, doc_incarnation), 2);
    assert!(matches!(tap(video, doc_incarnation, &frame), Err(BrokerError::Revoked(_))));
    drop(frame);
    let lease = wt::media::FrameLease::new(Arc::new(reader));
    assert_eq!(lease.read_rgba8().unwrap().2, vec![12; 4]);
    lease.record_gpu_read_fence(12);
    drop(lease);
    assert_eq!(gpu.destroy_surface(id, 2).unwrap(), vec![next.backing_alloc]);
    assert!(gpu.on_fence_complete(GpuFenceToken(11)).is_empty());
    assert_eq!(gpu.on_fence_complete(GpuFenceToken(12)), vec![first.backing_alloc]);
    assert_eq!(gpu.stats().live_allocations, 0);
}
