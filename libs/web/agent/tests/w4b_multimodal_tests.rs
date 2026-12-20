#![forbid(unsafe_code)]

use makepad_web_agent::*;
use makepad_web_runtime::{AuthenticatedPeer, CapabilityLifetime, CapabilityScope};
use wt::ai::{AuthorizedCaption, LiveCaptionCue, PreparedVideo, TapLeaseStamp};

#[derive(Clone)]
struct Source(TapLeaseStamp, bool);

impl PreparedVideo for Source {
    type Payload = [u8; 3];
    fn stamp(&self) -> &TapLeaseStamp { &self.0 }
    fn gpu_zero_copy(&self) -> bool { false }
    fn into_live(self) -> Option<Self::Payload> { self.1.then_some([1, 2, 3]) }
}

impl AuthorizedCaption for Source {
    fn stamp(&self) -> &TapLeaseStamp { &self.0 }
    fn into_cue(self) -> Option<LiveCaptionCue> {
        self.1.then_some(LiveCaptionCue { tab_id: self.0.tab_id, origin: self.0.origin, start_ms: 10,
            end_ms: 20, text: "Hello\u{e0041}".into(), is_final: true })
    }
}

#[test]
fn w4b_multimodal_rechecks_document_and_broker_before_delivery() {
    let engine = AgentEngine::<InProcessBrowserHost>::with_browser_context(None);
    let session = engine.create_context(AgentContextSpec::default()).unwrap();
    let t = engine.open_html(&session, "https://page.test/", "<body>".into()).unwrap();
    let (tab_id, frame_id, doc_incarnation) = (t.tab_id, t.frame_id, t.doc_incarnation);
    let tree = engine.host().frame_tree(t.context_id, tab_id).unwrap();
    let peer = AuthenticatedPeer { context_id: t.context_id, process_incarnation: tree.frames[0].process_incarnation };
    let broker = engine.host().capability_broker();
    let grant = |audio| broker.mint(peer, CapabilityScope::AiMediaTap { tab_id, frame_id, doc_incarnation, audio, video: true },
        CapabilityLifetime::Document { frame_id, doc_incarnation }).unwrap().id.0;
    let mut source = Source(TapLeaseStamp { context_id: t.context_id.0, tab_id: tab_id.0, frame_id: frame_id.0,
        doc_incarnation: doc_incarnation.0, capability_id: grant(false), origin: "https://page.test".into(),
        source_gen: 1, grant_expiry_ms: u64::MAX }, true);
    assert_eq!(engine.tap_video_frame(&t, source.clone()).unwrap().frame.untrusted(), &[1, 2, 3]);
    assert!(engine.tap_audio_transcript(&t, 50, [source.clone()]).is_err());
    source.0.capability_id = grant(true);
    assert_eq!(engine.tap_audio_transcript(&t, 50, [source.clone()]).unwrap().untrusted()[0].text, "Hello");
    let mut wrong = source.clone();
    wrong.0.origin = "https://other.test".into();
    assert!(engine.tap_video_frame(&t, wrong).is_err());
    let mut expired = source.clone();
    expired.0.grant_expiry_ms = 0;
    assert!(engine.tap_video_frame(&t, expired.clone()).is_err());
    assert!(engine.tap_audio_transcript(&t, 50, [expired]).is_err());
    assert!(engine.tap_video_frame(&t, Source(source.0.clone(), false)).is_err());
    engine.host().set_private_sign_in(t.context_id, tab_id, true).unwrap();
    assert!(engine.tap_video_frame(&t, source.clone()).is_err());
    engine.host().set_private_sign_in(t.context_id, tab_id, false).unwrap();
    broker.revoke_document(t.context_id, frame_id, doc_incarnation);
    assert!(engine.tap_audio_transcript(&t, 50, [source]).is_err());
    engine.destroy_context(&session).unwrap();
}
