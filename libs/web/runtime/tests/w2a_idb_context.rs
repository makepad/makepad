#![forbid(unsafe_code)]

use makepad_web_runtime::{BrowserHost, ContextSpec, InProcessBrowserHost, StorageNamespace};
use makepad_web_idb::{IdbError, IdbWorker, OpenReply, SchemaChange, WorkerCmd, WorkerEvent};
use makepad_web_net::Url;
use std::sync::{Arc, mpsc};
use std::time::Duration;

#[test]
fn w2a_context_namespace_shares_profile_without_aliasing_session_or_grants() {
    use makepad_web_runtime::{HostError, HostEventKind, TabSpec};
    use std::time::Instant;
    let host = InProcessBrowserHost::default();
    let spec = ContextSpec {
        namespace: StorageNamespace::transient(), incognito: false, init: Default::default(),
        allow_local_network: false, allow_file_urls: false, label: None,
    };
    let a = host.create_context(spec.clone()).unwrap();
    let b = host.create_context(spec.clone()).unwrap();
    assert!(matches!(host.create_context(ContextSpec { incognito: true, ..spec }), Err(HostError::NotAuthorized(_))));
    let origin = Url::parse("https://a.test/").unwrap().origin();
    let grant_a = host.idb_grant(a, &origin, &origin).unwrap();
    let grant_b = host.idb_grant(b, &origin, &origin).unwrap();
    let run = |id, source: &str| {
        let (wake, events) = mpsc::sync_channel(1);
        host.set_event_wake(id, Some(Arc::new(move || { let _ = wake.try_send(()); }))).unwrap();
        let tab = TabSpec { initial_url: "https://a.test/".into(), viewport: makepad_web_types::Size::new(480., 360.),
            dpi: 1., dark: false, visible: true };
        host.open_html(id, tab, format!("<script>{source}</script>"), 0, 0).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            for event in host.poll_events(id, 0, usize::MAX).unwrap().1 {
                match event.kind {
                    HostEventKind::ConsoleMessage { message, .. } => return message,
                    HostEventKind::ProcessCrashed { reason, .. } => panic!("{reason}"),
                    _ => {}
                }
            }
            events.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("context wake");
        }
    };
    assert_eq!(run(a, "localStorage.setItem('x','local'); sessionStorage.setItem('x','tab'); document.cookie='k=v'; console.log('ok')"), "ok");
    assert!(host.destroy_context(a).unwrap().is_clean());
    assert!(matches!(grant_a.client(), Err(IdbError::SecurityError)));
    assert!(grant_b.client().is_ok());
    assert_eq!(run(b, "console.log([localStorage.getItem('x'), sessionStorage.getItem('x')===null, document.cookie].join('|'))"), "local|true|k=v");
    assert!(host.destroy_context(b).unwrap().is_clean());
}

#[test]
fn w2a_idb_context_fork_retains_parent_generation_until_destroy() {
    let host = InProcessBrowserHost::default();
    let origin = Url::parse("https://a.test/").unwrap().origin();
    let parent = host.create_context(ContextSpec {
        namespace: StorageNamespace::transient(), incognito: true, init: Default::default(),
        allow_local_network: false, allow_file_urls: false, label: None,
    }).unwrap();
    let grant = host.idb_grant(parent, &origin, &origin).unwrap();
    let engine = grant.client().unwrap();
    let (wake, rx) = mpsc::channel();
    let session = |engine| {
        let signal = wake.clone();
        IdbWorker::new(engine, (&origin).into(), Some(Arc::new(move || { let _ = signal.send(()); })))
    };
    let run = |worker: &mut IdbWorker, cmd| {
        worker.try_send(cmd).unwrap();
        loop {
            if let Some(event) = worker.receive() { break event; }
            rx.recv_timeout(Duration::from_secs(2)).expect("storage wake");
        }
    };
    let mut a = session(engine.clone());
    let ticket = engine.open(&origin, "app", Some(1)).unwrap();
    assert!(matches!(run(&mut a, WorkerCmd::Open { ticket, tx: 1 }),
        WorkerEvent::Open(_, Ok(OpenReply::Opened { upgrade_from: Some(0), .. }))));
    let change = SchemaChange::CreateStore { name: "items".into(), key_path: None, auto_increment: true };
    assert!(matches!(run(&mut a, WorkerCmd::Schema { tx: 1, task: 1, change }), WorkerEvent::SchemaOk(1, 1)));
    assert!(matches!(run(&mut a, WorkerCmd::Commit(1)), WorkerEvent::Committed(1)));
    a.commit_reply_ack(1);
    let fork = host.fork_context(parent, Default::default()).unwrap().fork_context_id;
    let second = host.idb_grant(fork, &origin, &origin).unwrap();
    let child = second.client().unwrap();
    let mut b = session(child.clone());
    let ticket = child.open(&origin, "app", Some(2)).unwrap();
    assert!(matches!(run(&mut b, WorkerCmd::Open { ticket, tx: 2 }),
        WorkerEvent::Open(_, Ok(OpenReply::Opened { upgrade_from: Some(1), metadata, .. }))
        if metadata.stores.contains_key(&makepad_web_idb::IdbName::from("items"))));
    assert!(matches!(run(&mut b, WorkerCmd::Commit(2)), WorkerEvent::Committed(2)));
    b.commit_reply_ack(2);
    for (worker, version) in [(&mut a, 1), (&mut b, 2)] {
        let WorkerEvent::List(3, Ok(list)) = run(worker, WorkerCmd::List(3)) else { panic!("database list") };
        assert_eq!(list, [("app".into(), version)]);
    }
    let report = host.destroy_context(fork).unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.released_storage_pins, 1);
    assert_eq!(report.residual_live_pins, 0);
    assert_eq!(child.open(&origin, "app", None), Err(IdbError::SecurityError));
    assert!(host.retention_pressure(parent).unwrap().holding_forks.is_empty());
    assert!(host.destroy_context(parent).unwrap().is_clean());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn w2a_idb_renderer_processes_share_authoritative_transactions() {
    use makepad_web_runtime::{
        AuthenticatedPeer, BrowserContextId, CapabilityBroker, DocumentPrincipal, ProcessIncarnation,
        SiteCommand, SiteEvent, SiteKey, SiteTransport, SiteTransportConfig, StorageGrant,
        process_transport::{ProcessSiteTransport, run_site_worker}, site_wire::SiteLoad,
    };
    use makepad_web_types::{PageEvent, Size, gpu_surface::InMemorySurfaceBroker};
    use std::time::Instant;
    if std::env::args_os().any(|arg| arg == "--web-site-worker") {
        run_site_worker(|| {}).unwrap();
        return;
    }

    let broker = Arc::new(CapabilityBroker::new());
    let namespace = StorageNamespace::transient();
    let owner = makepad_web_idb::IdbBroker::default();
    let engine = owner.open_namespace(namespace, Default::default()).unwrap();
    let url = "https://a.test/";
    let origin = Url::parse(url).unwrap().origin();
    let launch = |id, source: &str| {
        let principal = DocumentPrincipal {
            context_id: 1, frame_id: id, process_incarnation: id, doc_incarnation: 1, origin: origin.clone(), namespace,
        };
        let grant = StorageGrant::for_principal(&origin, &principal, Arc::default(), Arc::default(), 4096).unwrap();
        grant.bind_idb(engine.clone()).unwrap();
        let (wake, events) = mpsc::channel();
        let site = SiteKey::from_url(url);
        let config = SiteTransportConfig { site_key: site.clone(),
            ui_wake: Some(Arc::new(move || { let _ = wake.send(()); })), ..Default::default() };
        let placement = config.services.frame_placements.register(id, grant.client_for(&origin, &principal));
        let peer = AuthenticatedPeer { context_id: BrowserContextId(1), process_incarnation: ProcessIncarnation(id) };
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.env_clear().args(["--exact", "w2a_idb_renderer_processes_share_authoritative_transactions", "--nocapture", "--skip"]);
        let process = ProcessSiteTransport::launch(config, peer, broker.clone(), Arc::new(InMemorySurfaceBroker::new()),
            Arc::new(makepad_web_net::MockTransport::default()), command).unwrap();
        process.send(SiteCommand::PlaceTab {
            tab_id: id, site, history: Arc::default(), documents: 0,
            load: SiteLoad::Html { base_url: url.into(), html: format!("<script>{source}</script>") },
            viewport: Size::new(480., 360.), dpi: 1., dark: false, network_tools_open: false,
        }).unwrap();
        (process, events, grant, placement)
    };
    let expect = |process: &ProcessSiteTransport, events: &mpsc::Receiver<()>, expected: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            while let Some(event) = process.try_recv() {
                match event {
                    SiteEvent::Page { event: PageEvent::Console { message, .. }, .. } => {
                        assert_eq!(message, expected);
                        return;
                    }
                    SiteEvent::Crashed { reason, .. } => panic!("{reason:?}"),
                    _ => {}
                }
            }
            events.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("renderer wake");
        }
    };
    let (a, first, _a_grant, _a_inbox) = launch(1, r#"
        const req = indexedDB.open('app', 1);
        req.onupgradeneeded = () => req.result.createObjectStore('items').put('saved', 1);
        req.onerror = () => console.log(req.error.name);
        req.onsuccess = () => {
            req.result.onversionchange = e => { req.result.close(); console.log('change-' + e.newVersion) };
            console.log('ready')
        }"#);
    expect(&a, &first, "ready");
    let (b, second, _b_grant, _b_inbox) = launch(2, r#"
        const req = indexedDB.open('app', 2);
        req.onerror = () => console.log(req.error.name);
        req.onsuccess = () => {
            let read = req.result.transaction('items').objectStore('items').get(1);
            read.onsuccess = () => console.log('read-' + read.result)
        }"#);
    assert_ne!(a.worker_pid().unwrap(), b.worker_pid().unwrap());
    expect(&a, &first, "change-2");
    expect(&b, &second, "read-saved");
    assert_eq!(engine.databases(&origin).unwrap(), [("app".into(), 2)]);
    a.terminate();
    b.terminate();
}
