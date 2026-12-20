#![forbid(unsafe_code)]
//! Read-only media observations for a document selected by the agent session.
//! The caller supplies results from trusted host taps, never renderer input.
use crate::{AgentEngine, BrowserContext, Error, Tainted, TargetAddress};
use makepad_web_runtime::{AuthenticatedPeer, BrokerOp, CapabilityBroker, CapabilityId};
use makepad_web_types::ai::{AuthorizedCaption, LiveCaptionCue, PreparedVideo, TapLeaseStamp};

pub struct VideoObservation<T> {
    pub source: TapLeaseStamp,
    pub gpu_zero_copy: bool,
    pub frame: Tainted<T>,
}

impl<const ISOLATED: bool> AgentEngine<BrowserContext<ISOLATED>> {
    fn check_tap(&self, t: &TargetAddress, stamp: &TapLeaseStamp, op: &BrokerOp) -> Result<(), Error> {
        let tree = self.validate(t)?;
        let frame = tree.frames.iter().find(|f| f.frame_id == t.frame_id).ok_or(Error::Stale)?;
        let now = CapabilityBroker::capability_time_ms();
        if now >= stamp.grant_expiry_ms || stamp.context_id != t.context_id.0
            || stamp.tab_id != t.tab_id.0 || stamp.frame_id != t.frame_id.0
            || stamp.doc_incarnation != t.doc_incarnation.0 || stamp.origin != frame.origin.to_string()
            || matches!(frame.origin, makepad_web_net::Origin::Opaque(_)) {
            return Err(Error::Denied);
        }
        let peer = AuthenticatedPeer { context_id: t.context_id, process_incarnation: frame.process_incarnation };
        self.host.capability_broker().authorize(peer, CapabilityId(stamp.capability_id), now,
            |scope| op.permitted_by(scope)).map_err(|_| Error::Denied)
    }

    pub fn tap_video_frame<V: PreparedVideo>(&self, target: &TargetAddress, video: V)
        -> Result<VideoObservation<V::Payload>, Error>
    {
        let op = BrokerOp::ReadVideo { tab: target.tab_id, frame: target.frame_id, document: target.doc_incarnation };
        let source = video.stamp().clone();
        self.check_tap(target, &source, &op)?;
        let gpu_zero_copy = video.gpu_zero_copy();
        let frame = Tainted(video.into_live().ok_or(Error::Denied)?);
        self.check_tap(target, &source, &op)?;
        Ok(VideoObservation { source, gpu_zero_copy, frame })
    }

    /// The window ends at the newest cue's position on the media timeline.
    pub fn tap_audio_transcript<C: AuthorizedCaption>(&self, target: &TargetAddress, window_ms: u64,
        captions: impl IntoIterator<Item = C>) -> Result<Tainted<Vec<LiveCaptionCue>>, Error>
    {
        let op = BrokerOp::ReadAudio { tab: target.tab_id, frame: target.frame_id, document: target.doc_incarnation };
        let mut captions = captions.into_iter().peekable();
        let stamp = captions.peek().ok_or(Error::Unavailable("No live captions"))?.stamp().clone();
        self.check_tap(target, &stamp, &op)?;
        let mut cues = Vec::new();
        let mut end = 0;
        for caption in captions {
            if caption.stamp() != &stamp { return Err(Error::Denied); }
            let mut cue = caption.into_cue().ok_or(Error::Denied)?;
            if cue.tab_id != stamp.tab_id || cue.origin != stamp.origin || cue.start_ms > cue.end_ms {
                return Err(Error::Denied);
            }
            cue.text = makepad_web_runtime::sanitize_untrusted(&cue.text, cue.text.len());
            end = end.max(cue.end_ms);
            cues.push(cue);
        }
        cues.retain(|c| c.end_ms > end.saturating_sub(window_ms));
        self.check_tap(target, &stamp, &op)?;
        Ok(Tainted(cues))
    }
}
