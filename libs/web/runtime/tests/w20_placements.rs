#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{
    site_wire::codec::{decode_event, encode_event}, PageSession, RuntimeConfig, SiteCommand, SiteError,
    SiteEvent, SiteTransport, SiteTransportConfig, StorageGrant, ThreadSiteTransport,
};
use makepad_web_types::{DisplayItem, FixedTextMeasurer, Rect, Size, SurfaceId};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[test]
fn committed_frame_embedded_surfaces_match_hit_transform_and_reject_invalid_wire() {
    const TOP: &str = "https://parent.test/";
    const CHILD: &str = "https://child.test/";
    const PARENT: &str = r#"<style>*{margin:0;padding:0}body{height:1500px}
        div{position:absolute;left:40px;top:48px;width:80px;height:60px;overflow:hidden;opacity:.5}
        iframe{position:absolute;left:0;top:0;width:100px;height:70px;border:0;transform:translate(5px,3px);opacity:.5}
        </style><div><iframe src="https://child.test/"></iframe></div>"#;
    fn session(viewport: Size, config: RuntimeConfig) -> PageSession {
        let mut http = MockTransport::default();
        for (url, html) in [(TOP, PARENT), (CHILD, "<p>child</p>")] {
            let mut response = RawHttpResponse::new(200, html.as_bytes());
            response.headers.push(("Content-Type".into(), "text/html".into()));
            http.insert("GET", &Url::parse(url).unwrap(), response);
        }
        PageSession::with_transport(viewport, config, http)
    }

    let (wake, ready) = mpsc::sync_channel(1);
    let config = SiteTransportConfig {
        create_session: session, ui_wake: Some(std::sync::Arc::new(move || { let _ = wake.try_send(()); })),
        ..Default::default()
    };
    let top = Url::parse(TOP).unwrap();
    let tab_id = 1;
    let grant = StorageGrant::for_document(&top, &top, Default::default(), Default::default(),
        config.services.config.storage_quota_bytes).unwrap();
    let inbox = config.services.frame_placements.register(tab_id, Some(grant.client()));
    let transport = ThreadSiteTransport::spawn(config, Box::new(FixedTextMeasurer)).unwrap();
    let viewport = Size::new(320., 180.);
    transport.send(SiteCommand::OpenTab { tab_id, url: TOP.into(), viewport, dpi: 1., dark: false,
        network_tools_open: false }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let next = |waiting_for: &str| loop {
        if let Some(event) = transport.try_recv() {
            if let SiteEvent::Crashed { reason, .. } = &event { panic!("{reason}"); }
            break event;
        }
        ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect(waiting_for);
    };
    let (nav_epoch, request) = loop {
        if let SiteEvent::EmbeddedFrames { nav_epoch, frames, .. } = next("child request") {
            if let Some(child) = frames.first() { break (nav_epoch, child.request); }
        }
    };
    assert!(inbox.take(request, &top).is_some());
    let surface_id = SurfaceId(2);
    transport.send(SiteCommand::BindSurface { tab_id, nav_epoch, request, surface_id }).unwrap();
    let doc_incarnation = loop {
        if let SiteEvent::Frame(f) = next("bound surface") {
            if f.nav_epoch == nav_epoch && !f.embedded_surfaces.is_empty() { break f.doc_incarnation; }
        }
    };
    transport.send(SiteCommand::SyncScroll { tab_id, nav_epoch, doc_incarnation, scroll_seq: 1, x: 0., y: 20. }).unwrap();
    let frame = loop {
        if let SiteEvent::Frame(frame) = next("scroll acknowledgement") {
            if frame.ack_scroll_seq == 1 { break frame; }
        }
    };
    assert_ne!(frame.doc_incarnation, 0);
    assert_eq!(frame.scroll_offset.y, 20.);
    assert_eq!(frame.clip_rect, Rect::new(0., 0., viewport.width, viewport.height));
    assert_eq!(frame.embedded_surfaces.len(), 1);
    let p = frame.embedded_surfaces[0];
    assert_ne!(p.frame_id, 0);
    assert_eq!(p.surface_id, surface_id);
    assert!(matches!(frame.display_list.items[p.paint_order as usize],
        DisplayItem::EmbedSurface { surface_id: id, .. } if id == surface_id));
    assert!(!p.hit_test_exempt);
    assert_eq!(p.effective_opacity, 0.25);
    assert_eq!(p.visible_clip_rect, Rect::new(45., 31., 75., 57.));
    let m = p.transform_to_parent;
    let project = |i: usize| 10. * m[i] + 12. * m[4 + i] + m[12 + i];
    assert!((project(0) / project(3) - 55.).abs() < 1e-4);
    assert!((project(1) / project(3) - 43.).abs() < 1e-4);

    let roundtrip = |f| decode_event(&encode_event(&SiteEvent::Frame(f)).unwrap());
    let SiteEvent::Frame(decoded) = roundtrip(frame.clone()).unwrap() else { panic!() };
    assert_eq!(decoded.embedded_surfaces, frame.embedded_surfaces);
    for edit in 0..4 {
        let mut bad = frame.clone();
        let placement = &mut bad.embedded_surfaces[0];
        match edit {
            0 => placement.transform_to_parent[4] = f32::NAN,
            1 => placement.effective_opacity = 1.5,
            2 => placement.surface_id = SurfaceId::LOCAL,
            _ => placement.paint_order = bad.display_list.items.len() as u32,
        }
        assert!(matches!(roundtrip(bad), Err(SiteError::InvalidMessage(_))));
    }
}
