#![forbid(unsafe_code)]

use makepad_web_agent::*;
use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{
    PageSession, RuntimeConfig, SiteCommand, SiteEvent, SiteQuery, SiteReply, SiteTransport,
    SiteTransportConfig, StorageGrant, ThreadSiteTransport,
};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const PARENT: &str = "https://parent.test/";
const CHILD: &str = "https://child.test/";
const PAGE: &str = r#"<style>body{margin:0}button{width:80px;height:40px}</style>
    <button id="submit">Child</button><script>
    let clicks=0; document.getElementById('submit').onclick=()=>document.title=String(++clicks)
    </script>"#;

fn session(size: wt::Size, config: RuntimeConfig) -> PageSession {
    let parent = r#"<style>body{margin:0}
        div{position:absolute;left:40px;top:48px;width:70px;height:60px;overflow:hidden}
        iframe{position:absolute;left:0;top:0;width:100px;height:70px;border:0;transform:translate(5px,3px)}
        </style><div><iframe src="https://child.test/"></iframe></div>"#;
    let mut fixtures = MockTransport::default();
    for (url, html) in [(PARENT, parent), (CHILD, PAGE)] {
        let mut response = RawHttpResponse::new(200, html.as_bytes());
        response.headers.push(("Content-Type".into(), "text/html".into()));
        fixtures.insert("GET", &Url::parse(url).unwrap(), response);
    }
    PageSession::with_transport(size, config, fixtures)
}

#[test]
fn w2b_oopif_zero_relayout_stitching_and_targeting() {
    // The parent uses an independent site transport, as in the UI embedder.
    let (wake, ready) = mpsc::sync_channel(1);
    let config = SiteTransportConfig {
        create_session: session, ui_wake: Some(Arc::new(move || { let _ = wake.try_send(()); })),
        ..Default::default()
    };
    let parent = Url::parse(PARENT).unwrap();
    let grant = StorageGrant::for_document(&parent, &parent, Default::default(), Default::default(),
        config.services.config.storage_quota_bytes).unwrap();
    let tab_id = 1;
    let inbox = config.services.frame_placements.register(tab_id, Some(grant.client()));
    let site = ThreadSiteTransport::spawn(config, Box::new(wt::FixedTextMeasurer)).unwrap();
    site.send(SiteCommand::OpenTab {
        tab_id, url: PARENT.into(), viewport: wt::Size::new(320., 180.), dpi: 1., dark: false, network_tools_open: false,
    }).unwrap();
    // Same cold-placement deadline as the browser host.
    let timeout = Duration::from_secs(10);
    let deadline = Instant::now() + timeout;
    let next = || loop {
        if let Some(event) = site.try_recv() {
            if let SiteEvent::Crashed { reason, .. } = &event { panic!("{reason}"); }
            break event;
        }
        ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap_or_else(|e| {
            panic!("placement {e:?}, page state {:?}", site.query_sync(tab_id, SiteQuery::A11yPageState, timeout))
        });
    };
    let (nav_epoch, request, viewport) = loop {
        if let SiteEvent::EmbeddedFrames { nav_epoch, frames, .. } = next() {
            if let Some(child) = frames.first() { break (nav_epoch, child.request, child.viewport); }
        }
    };
    let load = inbox.take(request, &parent).unwrap();
    assert_eq!(load.url(&Default::default()).as_deref(), Some(CHILD));
    let engine = AgentEngine::new(InProcessBrowserHost::default());
    let ctx = engine.create_context(AgentContextSpec { viewport, ..Default::default() }).unwrap();
    let child = engine.open_html(&ctx, CHILD, PAGE.into()).unwrap();
    let commit = || engine.host().latest_frame(child.context_id, child.tab_id, child.frame_id).unwrap().unwrap();
    let surface_id = commit().surface_id;
    site.send(SiteCommand::BindSurface { tab_id, nav_epoch, request, surface_id }).unwrap();
    let parent = loop {
        if let SiteEvent::Frame(frame) = next() {
            if !frame.embedded_surfaces.is_empty() { break frame; }
        }
    };
    let work = || {
        let SiteReply::RenderWork(stats) = site.query_sync(tab_id, SiteQuery::RenderWork, timeout).unwrap() else { panic!() };
        (stats.boxes_laid_out, commit().layout_gen)
    };
    let before = work();
    let snap = engine.snapshot_embedded(&parent, &child, Default::default()).unwrap();
    assert_eq!(work(), before);
    assert!(snap.body.untrusted().contains("Child"));
    let button = snap.refs.iter().find(|r| r.bounds.width > 0.).unwrap();
    assert_eq!(button.tag, format!("f{}:e{}", parent.embedded_surfaces[0].frame_id, button.ref_id.0));
    assert!(button.bounds.x >= 45. && button.bounds.right() <= 110. && button.bounds.y >= 51., "{button:?}");
    let outcome = engine.act(&button.target, wt::AiBrowserAction::Click { target: button.locator(), button: 0 }, |_| true).unwrap();
    assert!(matches!(outcome.outcome, ActionOutcome::Batch(b) if b.completed == 1));
    assert_eq!(engine.host().a11y_page_state(child.context_id, child.tab_id, child.frame_id).unwrap().title, "1");
    assert!(engine.destroy_context(&ctx).unwrap().is_clean());
    site.terminate();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn browser_context_routes_agent_queries_and_grants_to_the_child_process() {
    if std::env::args_os().any(|arg| arg == "--web-site-worker") {
        makepad_web_runtime::process_transport::run_site_worker(|| {}).unwrap();
        return;
    }
    let mut fixtures = MockTransport::default();
    let mut response = RawHttpResponse::new(200, PAGE.as_bytes());
    response.headers.push(("Content-Type".into(), "text/html".into()));
    fixtures.insert("GET", &Url::parse(CHILD).unwrap(), response);
    let host = IsolatedBrowserHost::with_process_launcher(|| {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.env_clear().args(["--exact", "browser_context_routes_agent_queries_and_grants_to_the_child_process",
            "--nocapture", "--skip"]);
        command
    }, Arc::new(fixtures));
    let engine = AgentEngine::with_browser_context(Some(host));
    let ctx = engine.create_context(AgentContextSpec { deterministic_clock: true, ..Default::default() }).unwrap();
    let parent = engine.open_html(&ctx, PARENT, format!(r#"<iframe src="{CHILD}" width="200" height="120"></iframe>"#)).unwrap();
    let loaded = engine.wait(&parent, WaitCondition::Page(wt::AiWaitCondition::LoadComplete),
        wt::AiSettleOptions { timeout_ms: 10_000, quiet_ms: 0, ..Default::default() }).unwrap();
    assert!(loaded.matched, "{loaded:?}");
    let snap = engine.snapshot(&parent, Default::default()).unwrap();
    let button = snap.refs.iter().find(|r| r.target.frame_id != parent.frame_id).expect("bound child button");
    let child = &button.target;
    assert_eq!(child.tab_id, parent.tab_id);
    let tree = engine.host().frame_tree(parent.context_id, parent.tab_id).unwrap();
    assert_eq!(tree.frames.len(), 2);
    assert_ne!(tree.frames[0].process_incarnation, tree.frames[1].process_incarnation);
    assert_eq!(engine.advance_time(child, Duration::from_millis(5)).unwrap(), 5.);
    assert_eq!(engine.page_time(&parent).unwrap(), 0.);
    let world = IsolatedWorldSpec { name: "probe".into(), allow_network: false, allow_dom_mutation: false };
    assert_eq!(engine.eval_isolated(child, world, "Date.now()").unwrap().untrusted(), "5");
    let click = wt::AiBrowserAction::Click { target: button.locator(), button: 0 };
    let broker = engine.host();
    let grant = broker.a11y_grant(child.context_id, child.tab_id, child.frame_id, std::slice::from_ref(&click))
        .unwrap().remove(0).unwrap();
    broker.set_private_sign_in(parent.context_id, parent.tab_id, true).unwrap();
    assert!(matches!(engine.page_time(child), Err(Error::Host(HostError::PrivateTabRefused))));
    broker.set_private_sign_in(parent.context_id, parent.tab_id, false).unwrap();
    assert!(matches!(broker.a11y_execute_granted(child.context_id, child.tab_id, child.frame_id, &grant),
        Err(HostError::NotAuthorized(_))));
    let result = engine.act(child, click, |_| true).unwrap();
    assert!(matches!(result.outcome, ActionOutcome::Batch(ref b) if b.completed == 1), "{result:?}");
    assert_eq!(engine.host().a11y_page_state(child.context_id, child.tab_id, child.frame_id).unwrap().title, "1");
    assert_eq!(engine.host().a11y_page_state(parent.context_id, parent.tab_id, parent.frame_id).unwrap().title, "");
    assert!(engine.destroy_context(&ctx).unwrap().is_clean());
}
