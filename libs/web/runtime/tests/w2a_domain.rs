#![forbid(unsafe_code)]
#![cfg(any(target_os = "linux", target_os = "macos"))]

use makepad_web_runtime::{
    android_transport::AndroidIsolatedTransport, domain_transport::DomainSiteTransport,
    site_wire::{codec::encode_event, SiteLoad, SITE_WIRE_VERSION}, AuthenticatedPeer, BrowserContextId,
    CapabilityBroker, CapabilityLifetime, CapabilityScope, ProcessIncarnation, SiteCommand, SiteEvent,
    SiteKey, SiteQuery, SiteTransport, SiteTransportConfig,
};
use makepad_web_types::{self as wt, gpu_surface::InMemorySurfaceBroker};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

#[test]
fn w2a_domain_and_android_transport_contract() {
    assert_eq!(SITE_WIRE_VERSION, 8);
    let mut retirement = None;
    for android in [false, true] {
        let peer = AuthenticatedPeer { context_id: BrowserContextId(1), process_incarnation: ProcessIncarnation(7) };
        let broker = Arc::new(CapabilityBroker::new());
        let gpu = Arc::new(InMemorySurfaceBroker::new());
        let url = "https://frames.test/";
        let origin = makepad_web_net::Url::parse(url).unwrap().origin();
        broker.mint(peer, CapabilityScope::Downloads { origin }, CapabilityLifetime::Context).unwrap();
        let (tx, rx) = mpsc::channel();
        let config = SiteTransportConfig { site_key: SiteKey::from_url(url),
            ui_wake: Some(Arc::new(move || { let _ = tx.send(()); })), ..Default::default() };
        let a;
        let d;
        let (site, disconnect, count): (&dyn SiteTransport, Box<dyn Fn()>, Box<dyn Fn() -> u64>) = if android {
            let (transport, retired) = AndroidIsolatedTransport::loopback_with_retirement(config, peer, broker.clone(), gpu).unwrap();
            retirement = Some(retired);
            a = transport;
            (&a, Box::new(|| a.disconnect()), Box::new(|| a.bulk_bytes_received()))
        } else {
            d = DomainSiteTransport::loopback(config, peer, broker.clone(), gpu).unwrap();
            (&d, Box::new(|| d.disconnect()), Box::new(|| d.bulk_bytes_received()))
        };
        let html = format!("<style>p{{background:green;margin:0;height:2px}}</style>{}", "<p></p>".repeat(2400));
        site.send(SiteCommand::PlaceTab {
            tab_id: 17, site: SiteKey::from_url(url), history: Arc::default(), documents: 0,
            load: SiteLoad::Html { base_url: url.into(), html },
            viewport: wt::Size::new(300., 5000.), dpi: 1., dark: false, network_tools_open: false,
        }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut bytes = 0;
        'events: loop {
            while let Some(event) = site.try_recv() {
                match &event {
                    SiteEvent::Frame(frame) if !frame.display_list.items.is_empty() => {
                        bytes = encode_event(&event).unwrap().len();
                        assert!(bytes > 64 << 10);
                        assert!(count() >= bytes as u64);
                        assert_eq!(broker.live_capabilities(peer.context_id), 1);
                        site.send(SiteCommand::Query { req_id: 99, tab_id: 17, query: SiteQuery::A11yPageState }).unwrap();
                        disconnect();
                    }
                    SiteEvent::Crashed { tab_id, .. } => {
                        assert_eq!(*tab_id, 17);
                        assert!(bytes > 0, "peer failed before the bulk transfer");
                        break 'events;
                    }
                    _ => {}
                }
            }
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("transport did not wake");
        }
        assert!(!site.is_alive());
        assert_eq!(broker.live_capabilities(peer.context_id), 0);
    }
    assert_eq!(retirement.unwrap().recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected), "site, broker, control or bulk descriptor leaked");
}
