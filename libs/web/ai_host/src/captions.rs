#![forbid(unsafe_code)]

//! A queued caption retains the grant, so buffered output cannot outlive
//! its source document. Revalidate at the subscriber's delivery boundary.

use makepad_web_media_host::ai_taps::AiTapGate;
use makepad_web_types::ai::{LiveCaptionCue, SpeechTranscriptEvent};
use std::sync::Arc;

#[derive(Clone)]
pub struct Caption {
    gate: Arc<AiTapGate>,
    cue: LiveCaptionCue,
}

impl Caption {
    pub(crate) fn from_transcript(gate: Arc<AiTapGate>, offset_ms: u64, event: SpeechTranscriptEvent) -> Option<Self> {
        if !gate.is_live() { return None; }
        let stamp = gate.stamp();
        let cue = LiveCaptionCue {
            tab_id: stamp.tab_id, origin: stamp.origin.clone(),
            start_ms: offset_ms.saturating_add(event.start_ms),
            end_ms: offset_ms.saturating_add(event.end_ms),
            text: event.text, is_final: event.is_final,
        };
        Some(Self { gate, cue })
    }

    pub fn gate(&self) -> &Arc<AiTapGate> { &self.gate }

    pub fn cue(&self) -> Option<&LiveCaptionCue> {
        self.gate.is_live().then_some(&self.cue)
    }

    pub fn into_cue(self) -> Option<LiveCaptionCue> {
        self.gate.is_live().then_some(self.cue)
    }
}

impl makepad_web_types::ai::AuthorizedCaption for Caption {
    fn stamp(&self) -> &makepad_web_types::ai::TapLeaseStamp { self.gate.stamp() }

    fn into_cue(self) -> Option<LiveCaptionCue> { Caption::into_cue(self) }
}
