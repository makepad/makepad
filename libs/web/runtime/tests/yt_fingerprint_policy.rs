#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn page(policy: &str) -> PageSession {
    let url = "https://page.test/";
    let mut transport = MockTransport::default();
    let mut response = RawHttpResponse::new(200, b"<!doctype html><body>");
    response.headers.push(("Content-Type".into(), "text/html".into()));
    response.headers.push(("Permissions-Policy".into(), policy.into()));
    transport.insert("GET", &Url::parse(url).unwrap(), response);
    let mut page = PageSession::with_transport(Size::new(640., 360.), RuntimeConfig::default(), transport);
    page.handle_command(PageCommand::Navigate { url: url.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    page.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|event| match event {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "{value} while evaluating {source}");
            Some(value)
        }
        _ => None,
    }).expect("eval result")
}

#[test]
fn document_policy_resolves_declared_origins_and_gates_queries() {
    let mut page = page(r#"geolocation=(), encrypted-media=self, ch-dpr=(self "https://*.media.test")"#);
    assert_eq!(eval(&mut page, r#"
        var p = document.permissionsPolicy;
        [p === document.permissionsPolicy, p instanceof PermissionsPolicy,
         p.features().includes('geolocation'), p.allowedFeatures().includes('geolocation'),
         p.allowsFeature('encrypted-media'), p.allowsFeature('encrypted-media', 'https://other.test'),
         p.allowsFeature('ch-dpr', 'https://video.media.test'), p.allowsFeature('ch-dpr', 'https://media.test'),
         p.allowsFeature('unknown'), p.getAllowlistForFeature('ch-dpr').sort()].join()
    "#), "true,true,true,false,true,false,true,false,false,https://*.media.test,https://page.test");
    eval(&mut page, "navigator.permissions.query({name:'geolocation'}).then(s => globalThis.permission = s.state)");
    assert_eq!(eval(&mut page, "permission"), "denied");
    assert_eq!(eval(&mut page, "try { p.features.call({}) } catch(e) { e.name }"), "TypeError");
}

#[test]
fn live_container_policy_intersects_its_parents_declaration() {
    let mut page = page(r#"fullscreen=(self "https://video.test"), camera=()"#);
    assert_eq!(eval(&mut page, r#"
        var f = document.createElement('iframe'), p = f.permissionsPolicy, values = [];
        function record() { values.push(p.allowedFeatures().includes('fullscreen')) }
        record();
        f.src = 'https://video.test/'; record();
        f.allow = 'fullscreen https://name@video.test blob:https://video.test/id'; record();
        f.allow = 'fullscreen'; record();
        f.src = 'https://other.test/'; record();
        f.srcdoc = '<body>'; record();
        f.setAttribute('allowfullscreen', '');
        f.allow = "fullscreen 'none'; camera *"; record();
        values.push(p.allowsFeature('camera'), p === f.permissionsPolicy);
        values.join()
    "#), "true,false,false,true,false,true,false,false,true");
}

#[test]
fn child_document_uses_committed_container_and_inherits_parent_denials() {
    let mut page = page("autoplay=()");
    assert_eq!(eval(&mut page, r#"
        var frame = document.createElement('iframe');
        frame.allow = "camera 'none'; autoplay *";
        document.body.appendChild(frame);
        var child = frame.contentDocument.permissionsPolicy;
        frame.allow = 'camera *';
        [child.allowsFeature('camera'), frame.permissionsPolicy.allowsFeature('camera'),
         child.allowsFeature('autoplay'), child instanceof frame.contentWindow.PermissionsPolicy].join()
    "#), "false,true,false,true");
}

#[test]
fn screen_details_recheck_grants_and_forget_detached_windows() {
    let mut page = page("window-management=self");
    page.set_permission("window-management", Some(true)).unwrap();
    eval(&mut page, r#"
        var f = document.body.appendChild(document.createElement('iframe'));
        Promise.all([getScreenDetails(), getScreenDetails(), f.contentWindow.getScreenDetails()])
            .then(([a,b,c]) => { globalThis.info = a; globalThis.again = b; globalThis.child = c });
    "#);
    page.collect_garbage();
    assert_eq!(eval(&mut page, r#"
        var panel = info.currentScreen;
        [info === again, info instanceof ScreenDetails, panel instanceof ScreenDetailed, panel instanceof Screen,
         Object.isFrozen(info.screens), info.screens[0] === panel, panel.width === screen.width,
         panel.availHeight === screen.availHeight, panel.devicePixelRatio === devicePixelRatio,
         panel.availTop === screen.availTop, panel.orientation instanceof ScreenOrientation,
         !ScreenDetailed.prototype.hasOwnProperty('width'), child.currentScreen === child.screens[0], child !== info].every(Boolean)
    "#), "true");
    assert_eq!(eval(&mut page, r#"
        const left = Object.getOwnPropertyDescriptor(ScreenDetailed.prototype, 'left').get;
        [screen, Object.create(panel)].map(t => { try { return left.call(t) } catch (e) { return e.message } }).join()
    "#), "Illegal invocation,Illegal invocation");
    eval(&mut page, "f.remove()");
    assert_eq!(eval(&mut page, "child.currentScreen === null && child.screens.length === 0"), "true");
    page.set_permission("window-management", Some(false)).unwrap();
    eval(&mut page, "getScreenDetails().catch(e => globalThis.denied = e.name)");
    assert_eq!(eval(&mut page, "denied"), "NotAllowedError");
}
