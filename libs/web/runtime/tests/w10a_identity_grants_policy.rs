#![forbid(unsafe_code)]

use makepad_web_dom::{Dom, HtmlParser, Namespace, NodeData, NodeId};
use makepad_web_net::{MockTransport, Origin, RawHttpResponse, Url};
use makepad_web_runtime::{
    DevToolsNetState, DevToolsStorageKind as Kind, DocPolicy, DocumentPrincipal, EffectivePolicy,
    OriginStorage, PageSession, ProfileId, ProfileTag, RuntimeConfig, StorageGrant, StorageNamespace,
};
use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

#[test]
fn sandboxed_web_frame_in_local_page_is_denied_at_the_fetch_worker() {
    let child = Url::parse("https://frame.test/child").unwrap();
    let file = "file:///w10a/secret.html";
    let mut response = RawHttpResponse::new(200, format!("<iframe src='{file}'></iframe>"));
    response.headers.push(("Content-Type".into(), "text/html".into()));
    let mut mock = MockTransport::default();
    mock.insert("GET", &child, response);
    let config = RuntimeConfig { allow_file_urls: true, ..Default::default() };
    let mut page = PageSession::with_transport(Size::new(400., 300.), config, mock);
    page.handle_command(PageCommand::LoadHtml {
        base_url: "file:///w10a/index.html".into(),
        html: format!("<iframe sandbox='allow-scripts' src='{child}'></iframe>"),
    }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));

    // DevTools records the worker's result before the separate frame installation check.
    // A file lookup, even one that failed to find the file, would give a different result.
    let entries = page.devtools_network_entries();
    assert!(entries.iter().any(|e| e.url == child.as_str() && e.state == DevToolsNetState::Finished));
    let denied = entries.iter().find(|e| e.url == file).expect("nested file navigation");
    assert_eq!(denied.state, DevToolsNetState::Failed);
    assert_eq!(denied.error.as_deref(), Some("access to local files is not allowed"));
    assert_eq!((denied.status, denied.decoded_bytes), (None, 0));
}

#[test]
fn default_dom_budget_allows_growth_past_two_hundred_thousand_live_nodes() {
    let limit = RuntimeConfig::default().max_dom_nodes;
    let (mut dom, _) = Dom::new_document();
    let count = 250_000;
    dom.try_reserve_nodes(count, Some(limit)).unwrap();
    for _ in 0..count { dom.create_text(""); }
    assert_eq!(dom.node_count(), count + 1);
    let fragment = HtmlParser::parse_fragment_bounded(&mut dom, "div", Namespace::Html, "<b>ok</b>", limit).unwrap();
    assert_eq!(dom.text_content(fragment), "ok");
}

#[test]
fn response_container_and_incremental_meta_share_one_document_policy() {
    let url = Url::parse("https://embed.test/").unwrap();
    let headers = [
        ("Content-Security-Policy".into(), "sandbox allow-scripts allow-forms; img-src 'none'".into()),
        ("Permissions-Policy".into(), "camera=()".into()),
        ("Origin-Agent-Cluster".into(), "?1".into()),
    ];
    let response = EffectivePolicy::from_headers(&url, true, &headers);
    let mut document: DocPolicy = response.clone();
    document.add_meta("connect-src 'none'");
    document.add_meta("style-src 'none'");
    assert!(document.enforces("img-src") && document.enforces("connect-src") && document.enforces("style-src"));
    assert!(!response.enforces("connect-src"));
    assert_eq!(document.permissions().unwrap().allows("camera", &url.origin(), &url.origin()), Some(false));
    let sandbox = document.sandbox_flags(Some("allow-scripts allow-same-origin"));
    assert!(sandbox.is_sandboxed() && sandbox.allows("allow-scripts"));
    assert!(!sandbox.allows("allow-same-origin") && !sandbox.allows("allow-forms"));
    assert!(document.sandbox_flags(None).allows("allow-forms"));
    assert!(document.secure && document.origin_keyed);
    assert!(!EffectivePolicy::from_headers(&url, false, &headers).origin_keyed);
}

fn open(config: RuntimeConfig, url: &str, html: &str) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(400., 300.), config, MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: url.into(), html: html.into() }, &mut FixedTextMeasurer);
    page
}

#[test]
fn a_recycled_sandboxed_document_slot_gets_a_new_opaque_origin() {
    let mut page = open(RuntimeConfig::default(), "https://top.test/", "<iframe sandbox srcdoc='first'></iframe>");
    let mut seen = HashMap::new();
    for round in 0..12 {
        page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
        page.collect_garbage();
        let dom = page.dom();
        let (handle, origin) = (1..dom.slot_count()).find_map(|index| {
            let id = NodeId(NonZeroU32::new(index as u32)?);
            if !matches!(dom.node(id)?.data, NodeData::Document { .. }) { return None; }
            let handle = dom.handle(id)?;
            let origin = page.document_origin(handle)?;
            matches!(origin, Origin::Opaque(_)).then_some((handle, origin))
        }).expect("active sandboxed document");
        assert_eq!(page.document_origin(handle).as_ref(), Some(&origin));
        if let Some((old_handle, old_origin)) = seen.insert(handle.id, (handle, origin.clone())) {
            assert_ne!(old_handle, handle);
            assert_eq!(page.document_origin(old_handle), None);
            assert_ne!(old_origin, origin);
            return;
        }
        page.handle_command(PageCommand::EvalJs {
            id: 1, source: format!("document.querySelector('iframe').srcdoc = 'next-{round}'"),
        }, &mut FixedTextMeasurer);
    }
    panic!("no sandboxed document slot was recycled");
}

fn principal() -> DocumentPrincipal {
    DocumentPrincipal {
        context_id: 8, frame_id: 9, doc_incarnation: 3, process_incarnation: 2,
        origin: Url::parse("https://embed.test/").unwrap().origin(),
        namespace: StorageNamespace::Persistent(ProfileTag(1)),
    }
}

#[test]
fn a_grant_checks_the_live_document_and_only_accepts_its_broker_derived_partition() {
    let doc = principal();
    let top = Url::parse("https://top.test/").unwrap().origin();
    let issue = |top: &Origin, doc: &DocumentPrincipal| StorageGrant::for_principal(top, doc, Arc::default(), Arc::default(), 128);
    let grant = issue(&top, &doc).unwrap();
    assert_eq!(Some(grant.partition()), doc.storage_partition(&top).as_ref());
    assert!(grant.client_for(&top, &doc).is_some());
    assert!(grant.client_for(&doc.origin, &doc).is_none());
    assert!(issue(&Origin::opaque(), &doc).is_none());
    assert!(issue(&top, &DocumentPrincipal { origin: Origin::opaque(), ..doc.clone() }).is_none());
    for other in [
        DocumentPrincipal { context_id: 7, ..doc.clone() },
        DocumentPrincipal { frame_id: 7, ..doc.clone() },
        DocumentPrincipal { doc_incarnation: 7, ..doc.clone() },
        DocumentPrincipal { process_incarnation: 7, ..doc.clone() },
        DocumentPrincipal { origin: top.clone(), ..doc.clone() },
        DocumentPrincipal { namespace: StorageNamespace::Persistent(ProfileTag(2)), ..doc.clone() },
    ] {
        assert!(grant.client_for(&top, &other).is_none());
    }
}

#[test]
fn shared_backing_stores_isolate_profiles_and_top_sites_and_revoke_on_drop() {
    let local = Arc::new(OriginStorage::in_memory());
    let session = Arc::new(OriginStorage::in_memory());
    let issue = |top: &Origin, doc: &DocumentPrincipal| StorageGrant::for_principal(top, doc, local.clone(), session.clone(), 128).unwrap();
    let doc = principal();
    let top = Url::parse("https://top.test/").unwrap().origin();
    let other = DocumentPrincipal { namespace: StorageNamespace::Persistent(ProfileTag(2)), ..doc.clone() };
    let load = |client, namespace, embedded_document| {
        let config = RuntimeConfig { profile_id: Arc::new(ProfileId(namespace)), embedded_document,
            storage_client: Some(client), ..RuntimeConfig::default() };
        open(config, "https://embed.test/", "")
    };
    let grant = issue(&top, &doc);
    let client = grant.client_for(&top, &doc).unwrap();
    let mut page = load(client.clone(), doc.namespace, true);
    for kind in [Kind::Local, Kind::Session] {
        page.devtools_set_storage_entry(kind, "key".into(), "value".into()).unwrap();
    }
    let different_profile = issue(&top, &other);
    let different_top = issue(&doc.origin, &doc);
    for isolated in [
        load(different_profile.client_for(&top, &other).unwrap(), other.namespace, true),
        load(different_top.client_for(&doc.origin, &doc).unwrap(), doc.namespace, false),
    ] {
        assert!(isolated.devtools_storage_entries(Kind::Local).is_empty());
        assert!(isolated.devtools_storage_entries(Kind::Session).is_empty());
    }
    for mut mismatched in [
        load(grant.client(), doc.namespace, true),
        load(client.clone(), other.namespace, true),
        load(client, doc.namespace, false),
    ] {
        assert!(mismatched.devtools_storage_entries(Kind::Local).is_empty());
        assert!(mismatched.devtools_set_storage_entry(Kind::Local, "key".into(), "other".into()).is_err());
    }
    drop(grant);
    assert!(page.devtools_storage_entries(Kind::Local).is_empty());
    assert!(page.devtools_set_storage_entry(Kind::Local, "key".into(), "other".into()).is_err());
    let next = DocumentPrincipal { doc_incarnation: 4, process_incarnation: 3, ..doc };
    let reopened = issue(&top, &next);
    let resumed = load(reopened.client_for(&top, &next).unwrap(), next.namespace, true);
    for kind in [Kind::Local, Kind::Session] {
        assert_eq!(resumed.devtools_storage_entries(kind), vec![("key".into(), "value".into())]);
    }
}
