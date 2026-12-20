#![forbid(unsafe_code)]

//! Worker-side 48 kHz stereo to 16 kHz mono. Phase carries across the
//! 256-frame mixer blocks, including the two partial decimation groups.

use crate::captions::Caption;
use crate::speech::HostSpeechBackend;
use makepad_web_media_host::ai_taps::{AiAudioTapReceiver, AiTapGate};
use makepad_web_types::ai::{LiveCaptionCue, SpeechBackend, SpeechError, SpeechRecogConfig};
use std::sync::Arc;

pub struct WhisperTap {
    receiver: AiAudioTapReceiver,
    speech: Arc<dyn SpeechBackend>,
    session: Option<u64>,
    offset_ms: Option<u64>,
    mono: [f32; 512],
    filled: usize,
    sum: f32,
    phase: usize,
}

impl WhisperTap {
    pub fn new(receiver: AiAudioTapReceiver, speech: Arc<dyn SpeechBackend>, language: String)
        -> Result<Self, SpeechError>
    {
        if !receiver.gate().is_live() { return Err(SpeechError::PermissionDenied); }
        let config = SpeechRecogConfig { language, continuous: true, interim_results: true, max_alternatives: 1 };
        let session = if let Some(host) = (&*speech as &dyn std::any::Any).downcast_ref::<HostSpeechBackend>() {
            host.start(config, Some(receiver.gate().clone()))?
        } else {
            speech.start_recognition(config)?
        };
        Ok(Self {
            receiver, speech, session: Some(session), offset_ms: None,
            mono: [0.0; 512], filled: 0, sum: 0.0, phase: 0,
        })
    }

    pub fn gate(&self) -> &Arc<AiTapGate> { self.receiver.gate() }

    fn stop(&mut self) {
        if let Some(session) = self.session.take() {
            self.speech.cancel_recognition(session);
        }
    }

    fn check(&mut self) -> Result<(), SpeechError> {
        if self.gate().is_live() { return Ok(()); }
        self.stop();
        Err(SpeechError::Aborted)
    }

    /// Synchronous subscribers can consume cues immediately. Asynchronous
    /// subscribers should retain the grant via drain_captions.
    pub fn drain(&mut self, mut emit: impl FnMut(LiveCaptionCue)) -> Result<(), SpeechError> {
        self.drain_captions(|caption| {
            if let Some(cue) = caption.into_cue() { emit(cue); }
        })
    }

    pub fn drain_captions(&mut self, mut emit: impl FnMut(Caption)) -> Result<(), SpeechError> {
        self.check()?;
        for _ in 0..self.receiver.pending_blocks() {
            let Some(block) = self.receiver.try_recv() else { break; };
            let start_ms = *self.offset_ms.get_or_insert(block.pts_ns.max(0) as u64 / 1_000_000);
            for frame in block.samples.chunks_exact(2) {
                self.sum += frame[0] + frame[1];
                self.phase += 1;
                if self.phase != 3 { continue; }
                self.mono[self.filled] = self.sum / 6.0;
                self.filled += 1;
                self.phase = 0;
                self.sum = 0.0;
                if self.filled != self.mono.len() { continue; }
                self.filled = 0;
                self.check()?;
                let session = self.session.ok_or(SpeechError::InvalidSession)?;
                let events = self.speech.push_pcm_16k(session, &self.mono);
                self.check()?;
                for event in events? {
                    if let Some(caption) = Caption::from_transcript(self.gate().clone(), start_ms, event) {
                        emit(caption);
                    }
                }
            }
        }
        self.check()
    }
}

impl Drop for WhisperTap {
    fn drop(&mut self) {
        self.gate().revoke();
        self.stop();
    }
}
