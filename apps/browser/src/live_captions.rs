#![forbid(unsafe_code)]
//! One host subscription for the visible document. The control thread passes
//! an already granted receiver. The audio callback never wakes the UI.
use super::{NativeBackend, TabId};
use makepad_web_ai_host::{captions::Caption, whisper_tap::WhisperTap, HostSpeechBackend};
use makepad_web_media_host::ai_taps::AiAudioTapReceiver;
use makepad_web_media_host::audio_mixer::BrowserAudioMixer;
use makepad_widgets::makepad_platform::thread::ThreadOptions;
use makepad_widgets::*;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

pub(super) struct HostAiBridge {
    mixer: Arc<BrowserAudioMixer>,
    tab: TabId,
    document: u64,
    pending: Arc<Mutex<Option<Caption>>>,
    shown: Option<Caption>,
    failed: mpsc::Receiver<()>,
}

impl Drop for HostAiBridge {
    fn drop(&mut self) {
        self.mixer.set_caption_subscriber(None);
    }
}

impl HostAiBridge {
    fn refresh(&mut self, cx: &mut Cx) {
        let Ok(mut pending) = self.pending.try_lock() else { return };
        let next = pending.take();
        drop(pending);
        if let Some(caption) = next {
            if let Some(cue) = caption.cue() {
                display(cx, &cue.text);
                self.shown = Some(caption);
                return;
            }
        }
        if self.shown.as_ref().is_some_and(|c| c.cue().is_none()) {
            self.shown = None;
            display(cx, "");
        }
    }
}

fn display(cx: &mut Cx, text: &str) {
    let tree = cx.widget_tree();
    let bar = tree.find_within(tree.root_uid(), ids!(caption_bar));
    let label = tree.find_within(tree.root_uid(), ids!(caption_text));
    label.set_text(cx, text);
    bar.set_visible(cx, !text.is_empty());
    bar.redraw(cx);
}

fn models() -> Option<(String, String)> {
    let whisper = std::env::var("MAKEPAD_VOICE_MODEL").ok()?;
    let vad = std::env::var("MAKEPAD_VAD_MODEL").ok()?;
    Some((whisper, vad))
}

impl NativeBackend {
    pub(crate) fn captions_on(&self) -> bool { self.captions.is_some() }

    pub(crate) fn captions_available(&self) -> bool {
        !crate::persist::incognito() && models().is_some() && self.active.is_some_and(|id|
            self.tab_origin(id).is_some() && self.latest_frame(id).is_some()
                && self.tabs.get(&id).is_some_and(|t| !t.muted && t.crashed.is_none()))
    }

    pub(crate) fn set_live_captions(&mut self, cx: &mut Cx, enabled: bool) {
        if self.captions.take().is_some() { display(cx, ""); }
        if !enabled || !self.captions_available() { return; }
        let Some((whisper, vad)) = models() else { return };
        let Some(tab) = self.active else { return };
        let Some(origin) = self.tab_origin(tab) else { return };
        let Some(document) = self.latest_frame(tab).map(|f| f.doc_incarnation) else { return };
        let mixer = self.media_host.mixer().clone();
        let pending = Arc::new(Mutex::new(None));
        let latest = pending.clone();
        let (send, input) = mpsc::sync_channel::<AiAudioTapReceiver>(1);
        let (failure, failed) = mpsc::sync_channel(1);
        let opts = ThreadOptions { name: Some("browser-captions".into()), ..Default::default() };
        let worker = cx.thread_spawner().spawn_worker(opts, move || {
            let Ok(model) = HostSpeechBackend::from_local_models(&whisper, &vad, None) else {
                let _ = failure.try_send(());
                SignalToUI::set_ui_signal();
                return;
            };
            let speech = Arc::new(model);
            let mut active: Option<WhisperTap> = None;
            loop {
                // A VAD frame comprises 32 ms. Without a source, wait indefinitely.
                let next = if active.is_none() {
                    let Ok(receiver) = input.recv() else { break };
                    Some(receiver)
                } else {
                    match input.recv_timeout(Duration::from_millis(32)) {
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Ok(receiver) => Some(receiver),
                    }
                };
                if let Some(receiver) = next {
                    active = WhisperTap::new(receiver, speech.clone(), String::new()).ok();
                }
                if let Some(tap) = active.as_mut() {
                    if tap.drain_captions(|cue| {
                        *latest.lock().unwrap() = Some(cue);
                        SignalToUI::set_ui_signal();
                    }).is_err() {
                        active = None;
                        SignalToUI::set_ui_signal();
                    }
                }
            }
        });
        let Ok(worker) = worker else { log!("browser: unable to start live captions"); return };
        worker.detach();
        mixer.set_caption_subscriber(Some(Arc::new(move |receiver| {
            let stamp = receiver.gate().stamp();
            if stamp.tab_id == tab.0 && stamp.doc_incarnation == document && stamp.origin == origin
                && receiver.gate().is_live() && send.try_send(receiver).is_err() {
                log!("browser: caption source busy");
            }
        })));
        self.captions = Some(HostAiBridge { mixer, tab, document, pending, shown: None, failed });
    }

    pub(super) fn update_live_captions(&mut self, cx: &mut Cx) {
        let Some(bridge) = &mut self.captions else { return };
        if bridge.failed.try_recv().is_ok() {
            log!("browser: local caption models unavailable");
            self.set_live_captions(cx, false);
            return;
        }
        if self.active != Some(bridge.tab) || self.tabs.get(&bridge.tab).is_none_or(|t| t.muted
            || t.crashed.is_some() || t.latest_frame.as_ref().is_none_or(|f| f.doc_incarnation != bridge.document)) {
            self.set_live_captions(cx, false);
            return;
        }
        bridge.refresh(cx);
    }
}

#[test]
fn w4b_overlay_drops_displayed_and_pending_cues_on_revoke() {
    use makepad_web_media_host::ai_taps::{AiMediaSource, AiTapGate};
    use makepad_web_renderer::wt::ai::TapLeaseStamp;
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    let mixer = Arc::new(BrowserAudioMixer::new());
    let owner = mixer.allocate_voice().unwrap();
    let voice = owner.voice();
    let src = AiMediaSource { context_id: 1, tab_id: 2, frame_id: 3, doc_incarnation: 4, source_gen: voice.generation(),
        origin: "https://page.test".into(), private_sign_in: false, protected_eme: false, cors_tainted: false };
    let gate = AiTapGate::new(TapLeaseStamp {
        context_id: src.context_id, tab_id: src.tab_id, frame_id: src.frame_id, doc_incarnation: src.doc_incarnation,
        source_gen: src.source_gen, origin: src.origin.clone(), capability_id: 5, grant_expiry_ms: u64::MAX,
    });
    let receiver = owner.attach_ai_tee(gate.clone(), &src).unwrap();
    let mut tap = WhisperTap::new(receiver, Arc::new(HostSpeechBackend::with_stub()), "en".into()).unwrap();
    let mut bridge = HostAiBridge { mixer, tab: TabId(src.tab_id), document: src.doc_incarnation,
        pending: Arc::default(), shown: None, failed: mpsc::sync_channel(1).1 };
    voice.set_playback_state(true, 1., false, 1.);
    assert_eq!(voice.push_interleaved_48k_stereo(src.source_gen, 0, &[0.25; 3072]), 1536);
    bridge.mixer.render(48_000., 0, &mut [0.; 1536], &mut [0.; 1536]);
    tap.drain_captions(|cue| *bridge.pending.lock().unwrap() = Some(cue)).unwrap();
    bridge.refresh(&mut cx);
    let bar = app.ui.widget(&cx, ids!(caption_bar));
    let label = app.ui.widget(&cx, ids!(caption_text));
    assert!(bar.visible());
    assert_eq!(label.text(), "speech");
    *bridge.pending.lock().unwrap() = bridge.shown.clone();
    gate.revoke();
    bridge.refresh(&mut cx);
    assert!(!bar.visible() && label.text().is_empty());
}
