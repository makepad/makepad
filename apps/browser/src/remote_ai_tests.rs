#![forbid(unsafe_code)]

use crate::{ai, native_backend::NativeBackend, som_overlay, App, WebView};
use makepad_ai_services::{
    pictures::{decode_picture, RgbaPicture},
    port::AiServicePort,
    wire::{ServiceCall, ToolOutcome, ToolResult, MAX_RESULT_IMAGE_BYTES},
};
use makepad_strict_json::{parse, Value};
use makepad_web_renderer::wt::{self, AiPermissionKind, AiPermissionPrompt, WebA11yFilter};
use makepad_web_runtime::{SiteQuery, SiteReply};
use std::time::Duration;
use makepad_widgets::*;

fn call(tool: &str, args: &str) -> ServiceCall {
    ServiceCall {
        call_id: "test-call".into(),
        tool: tool.into(),
        args: args.into(),
        caller: None,
        origin: makepad_ai_services::CallOrigin::Conversation,
    }
}
struct Browser {
    app: App,
    cx: Cx,
}
impl Browser {
    fn new() -> Self {
        let mut cx = Cx::new(Box::new(|cx, event| {
            if let Some(view) = cx.get_global_ref::<WidgetRef>().cloned() {
                view.handle_event(cx, event, &mut Scope::empty());
            }
        }));
        cx.init_cx_os();
        let app = cx.with_vm(|vm| App::from_script_mod(vm, <App as AppMain>::script_mod));
        let root = app.ui.widget(&mut cx, ids!(webview));
        cx.set_global(root);
        app.with_webview(&mut cx, |cx, v| {
            v.native = Some(NativeBackend::new_with_profile_dir(v.widget_uid(), false, None));
            v.new_tab(cx, "about:blank", true);
        })
        .unwrap();
        Self { app, cx }
    }
    fn with<R>(&mut self, f: impl FnOnce(&mut Cx, &mut WebView) -> R) -> R {
        self.app.with_webview(&mut self.cx, f).unwrap()
    }
    fn load(&mut self, html: &str) {
        self.with(|cx, v| {
            let tab = v.active_id().unwrap();
            v.native.as_mut().unwrap().command(
                cx,
                &mut v.native_surface,
                tab,
                wt::PageCommand::LoadHtml { base_url: "https://example.test/form".into(), html: html.into() },
            );
            v.after_native(cx);
        });
    }
    fn request(&mut self, tool: &str, args: &str) -> Option<ToolResult> {
        let mut result = None;
        let actions = self.cx.capture_actions(|cx| {
            result = self.app.with_webview(cx, |cx, v| v.browser_call(cx, &call(tool, args))).unwrap();
        });
        self.app.handle_actions(&mut self.cx, &actions);
        result
    }
    fn ok(&mut self, tool: &str, args: &str) -> ToolResult {
        let r = self.request(tool, args).expect("synchronous reply");
        assert_eq!(r.outcome, ToolOutcome::Ok, "{tool}: {}", r.text);
        r
    }
}
fn data(r: &ToolResult) -> Value {
    parse(r.data.as_bytes()).expect("structured reply")
}

#[test]
fn browser_manifest_validates_all_15_tools() {
    let m = ai::manifest();
    m.validate().unwrap();
    assert!(m.clone().admit().is_empty());
    let (port, _) = makepad_ai_services::port::AiServicePort::in_process(m.clone()).unwrap();
    assert_eq!(port.manifest().tools.len(), m.tools.len());
    assert_eq!(m.tools.len(), 15);
    for tool in &m.tools {
        let schema = makepad_strict_json::parse_depth(tool.parameters.as_bytes(), 64).unwrap();
        assert_eq!(schema.get("additionalProperties"), Some(&Value::Bool(false)));
    }
    for (name, args) in [
        ("page", "{}"),
        ("tabs", "{}"),
        ("navigate", r#"{"url":"about:blank"}"#),
        ("new_tab", r#"{"url":"about:blank"}"#),
    ] {
        assert!(m.tool(name).is_some());
        assert!(ai::Args::parse(&call(name, args)).is_ok());
    }
    assert!(m.tool("eval_js").is_none());
}

#[test]
fn e2e_ai_service_form_batch_navigation_and_diff() {
    let mut b = Browser::new();
    let mut html = String::from(
        r#"<title>Form</title><form id="form"><input id="who" aria-label="Name">
        <input type="password" id="pw" aria-label="Password"><select id="size"><option>S</option><option>L</option></select>
        <input id="extra" type="checkbox"><button id="submit" type="submit">Submit</button></form>
        <script>document.getElementById('form').addEventListener('submit',e=>{e.preventDefault();
        document.title=document.getElementById('who').value + '/' + document.getElementById('size').value + '/' + document.getElementById('extra').checked;
        history.pushState({},'', '/submitted'); console.log('submitted')})</script>"#,
    );
    for i in 0..100 {
        html.push_str(&format!("<button>Unchanged control {i}</button>"));
    }
    b.load(&html);
    let initial = b.ok("snapshot", "{}");
    let base = data(&initial).get("snapshot_id").unwrap().as_u64().unwrap();
    let saved = data(&initial);
    let submit_ref = saved
        .get("nodes")
        .unwrap()
        .as_arr()
        .unwrap()
        .iter()
        .find(|n| n.get("name").and_then(Value::as_str) == Some("Submit"))
        .unwrap()
        .get("ref")
        .unwrap()
        .as_str()
        .unwrap();
    let batch = b.ok("batch",r##"{"actions":[{"action":"clear_and_fill","css":"#who","text":"Ada"},
        {"action":"clear_and_fill","css":"#pw","text":"test-secret-91"},{"action":"select_option","css":"#size","label":"L"},
        {"action":"set_checked","css":"#extra","checked":true},{"action":"click","css":"#submit"}]}"##);
    assert_eq!(data(&batch).get("completed"), Some(&Value::Int(5)));
    let diff = b.ok("snapshot", &format!(r#"{{"diff":true,"since_snapshot_id":{base}}}"#));
    assert_ne!(data(&diff).get("full_reset"), Some(&Value::Bool(true)));
    assert!(
        diff.text.len() * 5 < initial.text.len(),
        "compact diff {} vs full {}",
        diff.text.len(),
        initial.text.len()
    );
    let stale =
        b.request("act", &format!(r#"{{"action":"click","ref":"{submit_ref}","snapshot_id":{base}}}"#)).unwrap();
    assert_eq!(stale.outcome, ToolOutcome::Failed);
    assert!(stale.text.contains("stale"), "{}", stale.text);
    let full = b.ok("snapshot", r#"{"format":"json"}"#);
    let page = b.ok("page", "{}");
    assert!(page.text.contains("Ada/L/true") && page.text.contains("/submitted"), "{}", page.text);
    for r in [&full, &diff, &batch, &page] {
        assert!(!format!("{} {}", r.text, r.data).contains("test-secret-91"));
    }
    assert!(b.ok("console_tail", "{}").text.contains("submitted"));
    assert!(data(&b.ok("network_tail", "{}")).get("entries").unwrap().as_arr().is_some());
}

#[test]
fn e2e_tab_management_and_history_tools() {
    let mut b = Browser::new();
    b.load("<title>First</title><button onclick=\"history.pushState({},'', '/next')\">Next</button>");
    b.ok("act", r#"{"action":"click","css":"button"}"#);
    assert!(b.ok("page", "{}").text.contains("/next"));
    b.ok("history", r#"{"op":"back"}"#);
    assert!(b.ok("page", "{}").text.contains("/form"));
    b.ok("history", r#"{"op":"forward"}"#);
    assert!(b.ok("page", "{}").text.contains("/next"));
    let other = data(&b.ok("new_tab", r#"{"url":"about:blank","activate":false}"#));
    assert_eq!(other.get("active"), Some(&Value::Bool(false)));
    let id = other.get("tab_id").unwrap().as_u64().unwrap();
    assert_eq!(data(&b.ok("tabs", "{}")).as_arr().unwrap().len(), 2);
    b.ok("switch_tab", &format!(r#"{{"tab_id":{id}}}"#));
    assert_eq!(b.app.shown_tab.map(|t| t.0), Some(id));
    b.ok("history", r#"{"op":"reload"}"#);
    b.ok("close_tab", "{}");
    assert_eq!(data(&b.ok("tabs", "{}")).as_arr().unwrap().len(), 1);
    assert!(b.app.ui.text_input(&mut b.cx, ids!(omnibox)).text().ends_with("/next"));
}

#[test]
fn security_refusals_urls_captcha_and_permissions() {
    let mut b = Browser::new();
    b.load("<div class='g-recaptcha'><button id='verify'>Verify</button></div><div data-permission-prompt='camera'><button id='allow'>Allow</button></div>");
    b.with(|cx, v| {
        let tab = v.active_id().unwrap();
        let prompt = AiPermissionPrompt {
            prompt_id: 1,
            origin: "https://example.test".into(),
            kind: AiPermissionKind::Camera,
            message: "Allow?".into(),
        };
        let native = v.native.as_mut().unwrap();
        let reply = native.query_tab_now(cx, &mut v.native_surface, tab, SiteQuery::A11yRegisterPermissionPrompt { prompt },
            Duration::from_secs(5));
        assert!(matches!(reply, Ok(SiteReply::Done)), "{reply:?}");
    });
    for tool in ["navigate", "new_tab"] {
        for url in ["file:///etc/passwd", "javascript:alert(1)", "data:text/html,test", "chrome://gpu"] {
            assert_eq!(b.request(tool, &format!(r#"{{"url":"{url}"}}"#)).unwrap().outcome, ToolOutcome::Refused);
        }
    }
    for target in ["#verify", "#allow"] {
        assert_eq!(
            b.request("act", &format!(r#"{{"action":"click","css":"{target}"}}"#)).unwrap().outcome,
            ToolOutcome::Denied
        );
    }
    assert_eq!(b.request("eval_js", "{}").unwrap().outcome, ToolOutcome::Refused);
    assert_eq!(b.request("snapshot", r#"{"extra":true}"#).unwrap().outcome, ToolOutcome::Refused);
    assert_eq!(b.request("act", r#"{"action":"click","css":"missing"}"#).unwrap().outcome, ToolOutcome::Failed);
    assert_eq!(b.request("act", "{").unwrap().outcome, ToolOutcome::Refused);
    b.with(|_, v| v.native = None);
    for t in ["snapshot", "wait", "screenshot", "network_tail", "console_tail"] {
        assert_eq!(b.request(t, "{}").unwrap().outcome, ToolOutcome::Unavailable, "{t}");
    }
    assert_eq!(b.request("act", r#"{"action":"click"}"#).unwrap().outcome, ToolOutcome::Refused);
}

#[test]
fn som_badge_placement_non_overlapping_and_png_valid() {
    let mut b = Browser::new();
    let html = format!("<style>button {{width:50px;height:24px}}</style>{}", "<button>Test</button>".repeat(24));
    b.load(&html);
    let snap = b.with(|_, v| {
        let tab = v.active_id().unwrap();
        let query = SiteQuery::A11ySnapshot { filter: WebA11yFilter::default() };
        match v.native.as_ref().unwrap().query_tab(tab, query, Duration::from_secs(5)) {
            Ok(SiteReply::A11ySnapshot(snap)) => snap,
            other => panic!("the page answers its snapshot: {other:?}"),
        }
    });
    let (w, h) = (snap.viewport.width as u32, snap.viewport.height as u32);
    let badges = som_overlay::place_badges(&snap, w, h, true);
    assert_eq!(badges.len(), 24);
    for (i, mark) in badges.iter().enumerate() {
        let a = mark.pill;
        for other in &badges[..i] {
            let b = other.pill;
            assert!(
                a.x + a.w <= b.x || b.x + b.w <= a.x || a.y + a.h <= b.y || b.y + b.h <= a.y,
                "overlap {a:?} {b:?}"
            );
        }
    }
    let mut occluded = snap.clone();
    let first = occluded.nodes.iter_mut().find(|n| n.role == wt::WebA11yRole::Button).unwrap();
    first.states.insert(wt::WebA11yStates::OCCLUDED);
    assert_eq!(som_overlay::place_badges(&occluded, w, h, true).len(), badges.len() - 1);
    let picture = RgbaPicture { width: w, height: h, rgba: vec![255; (w * h * 4) as usize] };
    let plain = som_overlay::screenshot_reply("image", picture.clone(), &snap, false, true);
    let (bytes, _) = som_overlay::encode_som_png(picture.clone(), &snap, true, true).unwrap();
    let marked = som_overlay::screenshot_reply("image", picture, &snap, true, true);
    assert_eq!(marked.outcome, ToolOutcome::Ok);
    assert_ne!(plain.images, marked.images);
    let encoded = &marked.images[0];
    assert!(encoded.starts_with("iVBOR") && encoded.len() <= MAX_RESULT_IMAGE_BYTES);
    assert_eq!(encoded, &makepad_platform::makepad_network::digest::base64_encode(&bytes));
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    let decoded = decode_picture(&bytes).unwrap();
    assert_eq!((decoded.width, decoded.height), (w, h));
    assert!(decoded.rgba.chunks_exact(4).any(|p| p[0] != 255));
    assert_eq!(data(&marked).get("legend").unwrap().as_arr().unwrap().len(), badges.len());
}

#[test]
fn os_a11y_single_source_of_truth_and_action_dispatch() {
    use a11y_tree::{mirror::Tree, query::Query, ActionArg, ActionRequest, ActionResult, Actions as A, Role, States};
    use makepad_platform::a11y::{semantic_rect, snapshot_rect};
    let mut b = Browser::new();
    b.load(r#"<style>body{margin:0} #under,#cover{position:absolute;left:160px;top:50px;width:80px;height:32px} #cover{background:red;z-index:5}</style>
        <button onclick="document.title='pressed';document.getElementById('cover').style.display='none'">Submit</button><button id="under">Covered</button><div id="cover"></div>
        <article aria-label="Story" aria-description="Summary"><input type=password value=confidential></article>
        <h2>Section</h2><h2 style="position:absolute;top:900px">Section</h2>"#);
    let long = "tail".repeat(90);
    // The accessible value is deliberately bounded. A byte-range edit must preserve the rest of the real input.
    b.with(|cx,v| {
        let tab=v.active_id().unwrap();
        v.native.as_mut().unwrap().command(cx,&mut v.native_surface,tab,wt::PageCommand::EvalJs{id:0,source:format!(
            "const edit=document.createElement('input');edit.setAttribute('aria-label','Editable');edit.value='abcd{}';document.body.appendChild(edit)",long
        )});
    });
    let root = b.app.ui.widget(&mut b.cx, ids!(webview));
    let win = WindowHandle::new(&mut b.cx);
    let wid = win.window_id();
    let uid = WidgetUid::new();
    let mut target = ui_checks::UiCheckTarget::new(&mut b.cx);
    b.cx.a11y.set_consumers(a11y_tree::consumer::TEST);
    b.cx.a11y.begin_frame();
    let token = b.cx.a11y.begin_node(uid.0, None);
    b.cx.a11y.begin_window(wid);
    target.draw(&mut b.cx, &root, dvec2(320., 200.));
    b.cx.a11y.end_window();
    b.cx.a11y.end_node(token, a11y_tree::Node { role: Role::Window, ..Default::default() }, Area::Empty);
    let mut ax = std::mem::take(&mut b.cx.a11y);
    let mut tree = Tree::new();
    ax.finish_frame(
        Area::Empty,
        |_| None,
        |area| snapshot_rect(&area, &b.cx).map(semantic_rect),
        |_| None,
        |_, bytes| {
            tree.apply(a11y_tree::wire::decode_update(&bytes).unwrap());
        },
    );
    b.cx.a11y = ax;
    let button = Query::parse("role=button name=\"Submit\"").unwrap().find(&tree)[0];
    let button_id = button.id;
    assert!(!button.bounds.is_empty());
    let covered = Query::parse("role=button name=\"Covered\"").unwrap().find(&tree)[0];
    assert!(!covered.actions.contains(A::PRESS));
    assert!(covered.actions.contains(A::FOCUS | A::SCROLL_INTO_VIEW));
    assert!(!covered.states.intersects(States::DISABLED | States::OFFSCREEN | States::HIDDEN));
    let article = tree.nodes.values().find(|n| n.name == "Story").unwrap();
    assert_eq!((article.role, article.role_description.as_str()), (Role::Document, "article"));
    let snap = b.ok("snapshot", "{}");
    let parsed = data(&snap);
    let covered_row = parsed
        .get("nodes")
        .unwrap()
        .as_arr()
        .unwrap()
        .iter()
        .find(|n| n.get("name").and_then(Value::as_str) == Some("Covered"))
        .unwrap();
    assert!(covered_row.get("states").unwrap().as_arr().unwrap().contains(&Value::Str("occ".into())));
    assert!(snap.text.lines().any(|line| line.contains("Covered") && line.contains("occ")));
    let sid = parsed.get("snapshot_id").unwrap().as_u64().unwrap();
    let press = |cx: &mut Cx, node| {
        cx.dispatch_a11y_action(wid, ActionRequest { req: 1, node, action: A::PRESS, arg: ActionArg::None });
        cx.take_platform_ops()
            .into_iter()
            .find_map(|op| match op {
                CxOsOp::A11yActionDone { req: 1, result, .. } => Some(ActionResult::from_u8(result)),
                _ => None,
            })
            .unwrap()
    };
    let field = Query::parse("name=Editable").unwrap().find(&tree)[0].id;
    b.cx.dispatch_a11y_action(
        wid,
        ActionRequest { req: 2, node: field, action: A::REPLACE_TEXT, arg: ActionArg::Replace(1, 3, "X".into()) },
    );
    assert!(b
        .cx
        .take_platform_ops()
        .into_iter()
        .any(|op| matches!(op,CxOsOp::A11yActionDone{req:2,result,..} if result==ActionResult::Handled as u8)));
    b.with(|cx, v| {
        let tab = v.active_id().unwrap();
        v.native.as_mut().unwrap().command(
            cx,
            &mut v.native_surface,
            tab,
            wt::PageCommand::EvalJs { id: 1, source: "edit.value".into() },
        );
        assert_eq!(v.console().unwrap().2.back().unwrap().text.as_ref(), format!("aXd{long}"));
    });
    assert_eq!(press(&mut b.cx, covered.id), ActionResult::Disabled);
    assert_eq!(press(&mut b.cx, button_id), ActionResult::Handled);
    assert!(b.ok("page", "{}").text.contains("pressed"));
    let diff = b.ok("snapshot", &format!(r#"{{"diff":true,"since_snapshot_id":{sid}}}"#));
    assert!(diff.data.contains("occ") && diff.data.contains("Covered"), "{}", diff.data);
    b.with(|cx, view| {
        let native = view.native.as_mut().unwrap();
        native.prepare_parts_now(cx, &mut view.native_surface);
        let heading = native
            .os_snapshot()
            .unwrap()
            .nodes
            .iter()
            .find(|row| {
                row.role == wt::WebA11yRole::Heading
                    && row.name == "Section"
                    && row.states.contains(wt::WebA11yStates::OFFSCREEN)
            })
            .unwrap();
        let key = heading.stable_key;
        let mut parts = Vec::new();
        view.semantics_lookup(cx, &SemanticLookup::Key(key), &mut parts);
        assert_eq!(parts.len(), 1);
        assert!(parts[0].2.actions.contains(A::SCROLL_INTO_VIEW));
        let req = ActionRequest { req: 3, node: button_id, action: A::SCROLL_INTO_VIEW, arg: ActionArg::None };
        assert_eq!(view.handle_web_action(cx, key, &req), ActionResult::Handled);
        let native = view.native.as_mut().unwrap();
        native.prepare_parts_now(cx, &mut view.native_surface);
        let heading = native.os_snapshot().unwrap().nodes.iter().find(|row| row.stable_key == key).unwrap();
        assert!(heading.states.contains(wt::WebA11yStates::IN_VIEWPORT));
    });
    b.ok("navigate", r#"{"url":"about:blank"}"#);
    assert_eq!(press(&mut b.cx, button_id), ActionResult::NoSuchNode);
}

#[test]
fn async_wait_and_cancel_lifecycle() {
    let mut b = Browser::new();
    b.load("<button onclick=\"this.textContent='Finished'\">Start</button>");
    use makepad_ai_services::wire::{EndpointId, HostedDown, ServiceDown, ServiceUp};
    let (port, link) = AiServicePort::in_process(ai::manifest()).unwrap();
    b.app.ai_port = Some(port);
    let ServiceUp::Register { port_tag, .. } = link.up.try_recv().unwrap().msg else { panic!("missing registration") };
    let endpoint = EndpointId("local".into());
    link.down
        .send(HostedDown { to: None, msg: ServiceDown::Registered { port_tag, endpoint: endpoint.clone() } })
        .unwrap();
    let send = |b: &mut Browser, msg: ServiceDown| {
        link.down.send(HostedDown { to: Some(endpoint.clone()), msg }).unwrap();
        b.app.drain_ai_port(&mut b.cx, &Event::Signal);
    };
    let replies = || {
        link.up
            .try_iter()
            .filter_map(|m| match m.msg {
                ServiceUp::Result(r) => Some(r),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let wait = r#"{"condition":"text_present","text":"Finished","quiet_ms":0}"#;
    send(&mut b, ServiceDown::Call(call("wait", wait)));
    assert!(replies().is_empty() && b.app.ai_pending);
    send(&mut b, ServiceDown::Cancel { call_id: "test-call".into() });
    assert!(!b.app.ai_pending && replies().is_empty());
    send(&mut b, ServiceDown::Call(call("wait", wait)));
    b.ok("act", r#"{"action":"click","css":"button"}"#);
    b.app.drain_ai_port(&mut b.cx, &Event::Signal);
    let matched = replies();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].outcome, ToolOutcome::Ok);
    assert!(!b.app.ai_pending);
    send(&mut b, ServiceDown::Call(call("wait", r#"{"condition":"text_present","text":"missing","timeout_ms":0}"#)));
    let timeout = replies().pop().unwrap();
    assert_eq!(timeout.outcome, ToolOutcome::TimedOut);
    assert!(!data(&timeout).get("blockers").unwrap().as_arr().unwrap().is_empty());
}
