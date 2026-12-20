#![forbid(unsafe_code)]
#![cfg(any(target_os = "linux", target_os = "macos"))]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{
    process_transport::{run_site_worker, ProcessSiteTransport},
    site_wire::SiteLoad, AuthenticatedPeer, BrowserContextId, CapabilityBroker,
    CapabilityLifetime, CapabilityScope, ProcessIncarnation, SiteCommand, SiteEvent,
    SiteKey, SiteQuery, SiteTransport, SiteTransportConfig,
};
use makepad_web_types::{self as wt, gpu_surface::*};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(10);
/// A renderer starts a fresh executable, under the JIT its compiler loader too.
const START: Duration = Duration::from_secs(30);

struct Renderer {
    id: u64,
    site: ProcessSiteTransport,
    signal: mpsc::Receiver<()>,
    network: Arc<MockTransport>,
}

impl Renderer {
    fn new(id: u64, base: &str, broker: Arc<CapabilityBroker>, gpu: Arc<dyn GpuSurfaceBroker>) -> Self {
        let peer = AuthenticatedPeer { context_id: BrowserContextId(id), process_incarnation: ProcessIncarnation(id) };
        let url = Url::parse(base).unwrap();
        broker.mint(peer, CapabilityScope::Downloads { origin: url.origin() }, CapabilityLifetime::Context).unwrap();
        let key = SiteKey::from_url(base);
        let mut config = SiteTransportConfig { site_key: key.clone(), ..Default::default() };
        let (tx, signal) = mpsc::channel();
        config.ui_wake = Some(Arc::new(move || { let _ = tx.send(()); }));
        let mut mock = MockTransport::default();
        mock.insert("GET", &Url::parse(&format!("{base}reply")).unwrap(), RawHttpResponse::new(200, b"granted".to_vec()));
        let network = Arc::new(mock);
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        // Both libtest and Relax accept --skip with an option-shaped argument.
        // The worker flag is the filter, still visible to our entrypoint.
        command.env_clear().env("SITE_PROBE_FILE", probe_file())
            .args(["--exact", "w2a_sandboxed_process_isolation_and_kill_recovery", "--nocapture", "--skip"]);
        let site = ProcessSiteTransport::launch(config, peer, broker, gpu, network.clone(), command).unwrap();
        site.send(SiteCommand::PlaceTab {
            tab_id: id, site: key, history: Arc::default(), documents: 0,
            load: SiteLoad::Html { base_url: base.into(),
                html: "<body>Rendered<script>fetch('/reply').then(r=>r.text()).then(s=>console.log('got-'+s))</script>".into() },
            viewport: wt::Size::new(640., 480.), dpi: 1., dark: false, network_tools_open: false,
        }).unwrap();
        Self { site, id, signal, network }
    }

    fn until(&self, within: Duration, mut accept: impl FnMut(&SiteEvent) -> bool) {
        let deadline = Instant::now() + within;
        loop {
            while let Some(event) = self.site.try_recv() {
                if accept(&event) { return; }
                assert!(!matches!(event, SiteEvent::Crashed { .. }), "{event:?}");
            }
            self.signal.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("renderer wake");
        }
    }

    fn ready(&self) {
        let (mut rendered, mut fetched) = (false, false);
        self.until(START, |event| {
            match event {
                SiteEvent::Frame(frame) if frame.tab_id == self.id && !frame.display_list.items.is_empty() => rendered = true,
                SiteEvent::Page { event: wt::PageEvent::Console { message, .. }, .. } if message == "got-granted" => fetched = true,
                _ => {}
            }
            rendered && fetched
        });
        assert!(self.site.sandbox_active());
        assert_eq!(self.network.requests().iter().filter(|r| r.url.path() == "/reply").count(), 1);
    }
}

fn probe_file() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("web-site-forbidden-{}", std::process::id()))
}

struct ProbeFile;

impl Drop for ProbeFile {
    fn drop(&mut self) { let _ = std::fs::remove_file(probe_file()); }
}

#[test]
fn w2a_sandboxed_process_isolation_and_kill_recovery() {
    if std::env::args_os().any(|arg| arg == "--web-site-worker") {
        let file = std::env::var_os("SITE_PROBE_FILE").unwrap();
        run_site_worker(|| {
            let denied = std::io::ErrorKind::PermissionDenied;
            assert_eq!(std::fs::File::open(file).unwrap_err().kind(), denied);
            assert_eq!(std::net::TcpStream::connect(("127.0.0.1", 9)).unwrap_err().kind(), denied);
        }).unwrap();
        return;
    }
    std::fs::File::create_new(probe_file()).unwrap();
    let forbidden = ProbeFile;
    let broker = Arc::new(CapabilityBroker::new());
    let gpu = Arc::new(InMemorySurfaceBroker::new());
    let a = Renderer::new(1, "https://a.test/", broker.clone(), gpu.clone());
    let b = Renderer::new(2, "https://b.test/", broker.clone(), gpu.clone());
    assert_ne!(a.site.worker_pid().unwrap(), b.site.worker_pid().unwrap());
    assert_ne!(a.site.worker_pid().unwrap(), std::process::id());
    a.ready();
    b.ready();
    // READY is issued only after both file and TCP probes returned PermissionDenied.
    drop(forbidden);
    assert_eq!(broker.live_capabilities(BrowserContextId(1)), 1);
    let slot = SurfaceSlotSpec { backing_alloc: 1, vram_bytes: 4096, width: 32, height: 32,
        format: wt::GpuTextureFormat::Rgba8Unorm, layout: SurfacePlaneLayout::Rgba8 };
    let (surface, _) = gpu.create_surface(1, 1, SurfaceProducerKind::Canvas2d, vec![slot]).unwrap();
    let _lease = gpu.acquire_for_producer(surface, 1).unwrap();
    assert_eq!(gpu.stats().live_allocations, 1);
    a.site.kill().unwrap();
    a.until(WAIT, |event| matches!(event, SiteEvent::Crashed { tab_id: 1, .. }));
    assert_eq!(broker.live_capabilities(BrowserContextId(1)), 0);
    assert_eq!(broker.live_capabilities(BrowserContextId(2)), 1);
    assert_eq!(gpu.stats().live_allocations, 0);
    b.site.send(SiteCommand::Resize { tab_id: 2, width: 480., height: 320., dpi: 1. }).unwrap();
    b.until(WAIT, |event| matches!(event, SiteEvent::Frame(f) if f.viewport.width == 480. && !f.display_list.items.is_empty()));
    b.site.query_sync(2, SiteQuery::A11yPageState, WAIT).unwrap();
    b.site.terminate();
    assert_eq!(broker.live_capabilities(BrowserContextId(2)), 0);
}
