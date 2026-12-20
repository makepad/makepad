#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{AuthenticatedPeer, BrowserContextId, CapabilityBroker, DocIncarnation,
    FrameId, PageSession, ProcessIncarnation, RuntimeConfig, RuntimeEvent, TabHandle};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::Arc;
use std::time::Duration;

fn eval(page: &mut PageSession, source: &str) -> String {
    let cmd = PageCommand::EvalJs { id: 1, source: source.into() };
    page.handle_command(cmd, &mut FixedTextMeasurer).into_iter().find_map(|e| {
        let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e else { return None };
        assert!(ok, "{value}");
        Some(value)
    }).unwrap()
}

#[test]
fn w4b_policy_precedes_host_access_and_missing_backends_are_unavailable() {
    for (url, policy) in [("https://a.test/", true), ("https://b.test/", false), ("http://c.test/", false)] {
        let url = Url::parse(url).unwrap();
        let mut config = RuntimeConfig::default();
        let mut res = RawHttpResponse::new(200, "<body>".as_bytes().to_vec());
        res.headers.push(("Content-Type".into(), "text/html".into()));
        if policy {
            res.headers.push(("Permissions-Policy".into(), "webnn=(), language-model=()".into()));
            let peer = AuthenticatedPeer { context_id: BrowserContextId(1), process_incarnation: ProcessIncarnation(2) };
            config.bind_ai_document(Arc::new(CapabilityBroker::new()), peer, TabHandle(3), FrameId(4),
                DocIncarnation(5), url.origin(), false, 4096, |_, _| panic!("permission denied by header"));
        }
        let mut mock = MockTransport::default();
        mock.insert("GET", &url, res);
        let mut page = PageSession::with_transport(Size::new(320., 200.), config, mock);
        page.handle_command(PageCommand::Navigate { url: url.to_string() }, &mut FixedTextMeasurer);
        page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(10));
        assert!(!page.is_loading());
        assert_eq!(eval(&mut page, "location.href"), url.as_str());
        if url.as_str().starts_with("http:") {
            assert_eq!(eval(&mut page, "typeof navigator.ml + '/' + typeof ai"), "undefined/undefined");
            continue;
        }
        eval(&mut page, r#"
            window.answer = [];
            navigator.ml.createContext().catch(e => answer[0] = e.name);
            LanguageModel.create().catch(e => answer[1] = e.name);
            LanguageModel.availability().then(v => answer[2] = v);
        "#);
        let failure = if policy { "NotAllowedError" } else { "NotSupportedError" };
        assert_eq!(eval(&mut page, "answer.join('/')"), format!("{failure}/{failure}/unavailable"));
    }
}
