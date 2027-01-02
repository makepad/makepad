//! The desktop's voice: one microphone, one recognizer session, and where the
//! words go.
//!
//! The audio callback only converts into a lock-free ring. One worker, started
//! at the first use, gates the ring on voice activity and feeds a Whisper
//! session of the AI Hub; the UI thread drains its events. The mic is live
//! exactly while [`SystemVoiceController::mic_live`] says so.

use crate::ai_bus::AiBus;
use crate::binds::match_bind_armed;
use crate::shell::ai_pane::ShellAiPane;
use crate::shell::voice_hud::{HudHit, HudLook, HudModel, ShellVoiceHud};
use crate::{super_chord, App, DesktopStyle};
use makepad_ai_hub::speech::{
    LocalAgreement2, PcmSpscRing, RtMonoDecimator, SpeechReach, SttConfig, SttEvent, SttEvents, SttHandle,
    SttSession,
};
use makepad_widgets::makepad_platform::audio::{AudioDeviceId, AudioDevicesEvent, AudioInputOptions};
use makepad_widgets::makepad_platform::permission::{Permission, PermissionResult, PermissionStatus};
use makepad_widgets::makepad_platform::thread::{SignalToUI, ThreadOptions};
use makepad_ai_services::wire::{EndpointId, ServiceDown};
use makepad_app_host::{send_to_app, ClientId};
use makepad_studio_protocol::StudioToApp;
use makepad_widgets::*;
use makepad_wm_api::WmEvent;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The capture ring: a second of 16 kHz mono.
pub type VoiceRing = PcmSpscRing<16384>;

/// Super+Space held this long is hold-to-talk; let go sooner, it is the key.
pub const HOLD_SECS: f64 = 0.180;
/// How long a confirmation card is up before a spoken "confirm" counts.
pub const READ_GUARD_SECS: f64 = 1.5;

const SPEECH_RMS: f32 = 0.0030;
const PAUSE_RMS: f32 = 0.0024;
/// Silence that ends a hands-free utterance.
const PAUSE_SECS: f64 = 0.55;
/// Audio kept from before the first loud sample, so no syllable is clipped.
const PREROLL: usize = 16_000 * 3 / 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VoiceMode {
    /// What is said is a request to the assistant.
    #[default]
    AiCommand,
    /// What is said is typed where the keyboard is.
    Dictation,
}

impl VoiceMode {
    pub fn flipped(self) -> Self {
        match self {
            VoiceMode::AiCommand => VoiceMode::Dictation,
            VoiceMode::Dictation => VoiceMode::AiCommand,
        }
    }
}

/// Where an utterance goes.
#[derive(Debug, PartialEq, Eq)]
pub enum Routed {
    Command(String),
    Dictation(String),
    /// An answer to the confirmation card.
    Answer(bool),
    Nothing,
}

/// Exactly "confirm" or "cancel", however the recognizer punctuates it.
pub fn spoken_answer(text: &str) -> Option<bool> {
    let word = text.trim().trim_matches(|c: char| !c.is_alphanumeric()).to_ascii_lowercase();
    match word.as_str() {
        "confirm" => Some(true),
        "cancel" => Some(false),
        _ => None,
    }
}

pub struct VoiceRouter;

impl VoiceRouter {
    /// `card`: when a confirmation card came up, if one is. While it is up
    /// speech only answers it, and only a "confirm" begun after the read
    /// time counts, so that talk in the room cannot approve anything.
    pub fn route(text: &str, mode: VoiceMode, card: Option<f64>, started: f64) -> Routed {
        let text = text.trim();
        if let Some(shown) = card {
            return match spoken_answer(text) {
                Some(false) => Routed::Answer(false),
                Some(true) if started >= shown + READ_GUARD_SECS => Routed::Answer(true),
                _ => Routed::Nothing,
            };
        }
        if text.is_empty() {
            return Routed::Nothing;
        }
        match mode {
            VoiceMode::AiCommand => Routed::Command(text.to_string()),
            VoiceMode::Dictation => Routed::Dictation(text.to_string()),
        }
    }
}

/// Super+Space: a tap is the desktop's key, a hold is talking.
#[derive(Debug, Default)]
pub struct SpaceHold {
    down_at: Option<f64>,
    talking: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SpaceRelease {
    /// Let go before the hold time: do what the key does.
    Tap,
    EndTalk,
    Nothing,
}

impl SpaceHold {
    /// True for a new press (not a key repeat).
    pub fn press(&mut self, now: f64) -> bool {
        if self.down_at.is_some() {
            return false;
        }
        self.down_at = Some(now);
        true
    }

    /// True once, when the key has been held long enough to start talking.
    pub fn due(&mut self, now: f64) -> bool {
        // a millisecond of slack: the timer that asks may fire a hair early
        let due = !self.talking && self.down_at.is_some_and(|at| now - at >= HOLD_SECS - 0.001);
        self.talking |= due;
        due
    }

    pub fn release(&mut self) -> SpaceRelease {
        match (self.down_at.take(), std::mem::take(&mut self.talking)) {
            (Some(_), true) => SpaceRelease::EndTalk,
            (Some(_), false) => SpaceRelease::Tap,
            (None, _) => SpaceRelease::Nothing,
        }
    }

    pub fn is_down(&self) -> bool {
        self.down_at.is_some()
    }
}

/// Voice activity on 16 kHz mono, by level.
#[derive(Default)]
struct Vad {
    speaking: bool,
    silent: usize,
    preroll: VecDeque<f32>,
}

impl Vad {
    /// What of `chunk` the recognizer should hear, and whether the speaker
    /// has paused long enough to be done.
    fn push(&mut self, chunk: &[f32]) -> (Vec<f32>, bool) {
        let rms = (chunk.iter().map(|s| s * s).sum::<f32>() / chunk.len().max(1) as f32).sqrt();
        if !self.speaking {
            if rms < SPEECH_RMS {
                self.preroll.extend(chunk);
                let excess = self.preroll.len().saturating_sub(PREROLL);
                self.preroll.drain(..excess);
                return (Vec::new(), false);
            }
            self.speaking = true;
            self.silent = 0;
            let mut out: Vec<f32> = self.preroll.drain(..).collect();
            out.extend_from_slice(chunk);
            return (out, false);
        }
        self.silent = if rms < PAUSE_RMS { self.silent + chunk.len() } else { 0 };
        (chunk.to_vec(), self.silent as f64 >= PAUSE_SECS * 16_000.0)
    }
}

enum Command {
    Start { ring: Arc<VoiceRing> },
    Commit,
    Cancel,
}

/// What the worker reports, for the capture numbered `capture`.
#[derive(Debug)]
pub enum VoiceEvent {
    Loading,
    /// The first speech of this capture.
    Speaking,
    Partial { confirmed: String, tentative: String },
    /// The speaker paused.
    Paused,
    /// The utterance, empty when nothing was said.
    Final(String),
    Failed(String),
}

struct Capture {
    number: u64,
    ring: Arc<VoiceRing>,
    vad: Vad,
    agreement: LocalAgreement2,
    heard: bool,
    paused: bool,
    /// Set at commit: the utterance awaited.
    awaiting: Option<u64>,
    /// Held while the mic is open.
    active: Option<VoiceActive>,
}

/// The mic-live flag of the hub's GPU pacing page, raised while capturing.
struct VoiceActive {
    #[cfg(all(not(makepad_os), any(target_os = "linux", target_os = "macos", windows)))]
    page: Option<makepad_ai_hub::gpu_pacing_shm::PacingMap>,
}

impl VoiceActive {
    fn raise() -> Self {
        #[cfg(all(not(makepad_os), any(target_os = "linux", target_os = "macos", windows)))]
        {
            // no hub on this machine yet: there is nothing to tell
            let page = makepad_ai_hub::gpu_pacing_shm::PacingMap::open().ok();
            if let Some(page) = &page {
                page.realtime_ai_active.fetch_add(1, Ordering::Relaxed);
            }
            Self { page }
        }
        #[cfg(not(all(not(makepad_os), any(target_os = "linux", target_os = "macos", windows))))]
        Self {}
    }
}

impl Drop for VoiceActive {
    fn drop(&mut self) {
        #[cfg(all(not(makepad_os), any(target_os = "linux", target_os = "macos", windows)))]
        if let Some(page) = &self.page {
            page.realtime_ai_active.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn worker(commands: Receiver<Command>, events: Sender<(u64, VoiceEvent)>) {
    let mut session: Option<(SttHandle, SttEvents)> = None;
    let mut capture: Option<Capture> = None;
    let mut number = 0u64;
    let mut samples = vec![0.0f32; 1600];
    let emit = |capture: u64, event: VoiceEvent| {
        let sent = events.send((capture, event)).is_ok();
        SignalToUI::set_ui_signal();
        sent
    };
    loop {
        let command = match capture {
            None => match commands.recv() {
                Ok(command) => Some(command),
                Err(_) => return,
            },
            Some(_) => match commands.recv_timeout(Duration::from_millis(20)) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            },
        };
        let commit = matches!(command, Some(Command::Commit));
        match command {
            Some(Command::Start { ring }) => {
                number += 1;
                if let Some((handle, _)) = &session {
                    handle.cancel();
                } else {
                    let mut config = SttConfig::os_voice_control();
                    // this machine's hub only: speech never leaves it
                    config.reach = SpeechReach::Machine;
                    session = Some(SttSession::start(config).split());
                }
                capture = Some(Capture {
                    number,
                    ring,
                    vad: Vad::default(),
                    agreement: LocalAgreement2::default(),
                    heard: false,
                    paused: false,
                    awaiting: None,
                    active: Some(VoiceActive::raise()),
                });
            }
            Some(Command::Cancel) => {
                if let Some((handle, _)) = &session {
                    handle.cancel();
                }
                capture = None;
            }
            Some(Command::Commit) | None => {}
        }
        let (Some(live), Some((handle, stt))) = (capture.as_mut(), session.as_mut()) else { continue };
        let mut done = false;
        let mut failed = false;
        if live.awaiting.is_none() {
            loop {
                let n = live.ring.pop_slice(&mut samples);
                if n == 0 {
                    break;
                }
                let was_speaking = live.vad.speaking;
                let (feed, pause) = live.vad.push(&samples[..n]);
                if !was_speaking && live.vad.speaking {
                    live.heard = true;
                    emit(live.number, VoiceEvent::Speaking);
                }
                if !feed.is_empty() {
                    handle.feed(feed);
                }
                if pause && !live.paused {
                    live.paused = true;
                    emit(live.number, VoiceEvent::Paused);
                }
            }
            if commit {
                live.active = None;
                if live.heard {
                    live.awaiting = Some(handle.end_utterance());
                } else {
                    emit(live.number, VoiceEvent::Final(String::new()));
                    done = true;
                }
            }
        }
        for event in stt.poll() {
            match event {
                SttEvent::Loading { .. } => {
                    emit(live.number, VoiceEvent::Loading);
                }
                SttEvent::Partial(text) => {
                    let (confirmed, tentative) = live.agreement.update(&text);
                    let event = VoiceEvent::Partial { confirmed: confirmed.to_string(), tentative: tentative.to_string() };
                    emit(live.number, event);
                }
                SttEvent::Final { utterance, transcript, .. } if live.awaiting == Some(utterance) => {
                    let text = transcript.segments.iter().map(|s| s.text.trim()).collect::<Vec<_>>().join(" ");
                    emit(live.number, VoiceEvent::Final(text));
                    done = true;
                }
                SttEvent::Error { message, .. } => {
                    emit(live.number, VoiceEvent::Failed(message));
                    done = true;
                }
                SttEvent::Failed(message) => {
                    emit(live.number, VoiceEvent::Failed(message));
                    failed = true;
                    done = true;
                }
                _ => {}
            }
        }
        if done {
            capture = None;
        }
        if failed {
            // the next capture asks for a recognizer again
            session = None;
        }
    }
}

/// The UI thread's side of the voice.
#[derive(Default)]
pub struct SystemVoiceController {
    /// Gates the audio callback, and is what the orange dot shows.
    mic_live: Arc<AtomicBool>,
    ring: Option<Arc<VoiceRing>>,
    commands: Option<Sender<Command>>,
    events: Option<Receiver<(u64, VoiceEvent)>>,
    /// The capture events are wanted from.
    capture: u64,
    default_input: Option<AudioDeviceId>,
    permission: Option<i32>,
    committed_at: Option<Instant>,
    /// Commit to final text, of the last utterance.
    pub latency_ms: Option<u32>,
}

impl SystemVoiceController {
    pub fn mic_live(&self) -> bool {
        self.mic_live.load(Ordering::Relaxed)
    }

    /// The live capture's ring, for the waveform's energy bands.
    pub fn ring(&self) -> Option<&Arc<VoiceRing>> {
        self.ring.as_ref()
    }

    /// Opens the mic for one utterance. False, logged, when there is no worker.
    pub fn start(&mut self, cx: &mut Cx) -> bool {
        if self.commands.is_none() {
            let (commands, jobs) = channel();
            let (events_tx, events) = channel();
            let options = ThreadOptions { name: Some("wm-voice".into()), ..Default::default() };
            match cx.thread_spawner().spawn_worker(options, move || worker(jobs, events_tx)) {
                Ok(worker) => worker.detach(),
                Err(e) => {
                    makepad_widgets::log!("wm: cannot start the voice worker: {e}");
                    return false;
                }
            }
            self.commands = Some(commands);
            self.events = Some(events);
        }
        // One ring per capture: a late callback of the last one cannot write into it.
        let ring = Arc::new(VoiceRing::new());
        self.capture += 1;
        self.committed_at = None;
        self.ring = Some(ring.clone());
        self.mic_live.store(true, Ordering::Relaxed);
        let live = self.mic_live.clone();
        let feed = ring.clone();
        let mut decimator = RtMonoDecimator::default();
        cx.audio_input(0, move |info, buffer| {
            if live.load(Ordering::Relaxed) {
                decimator.push_buffer(info.sample_rate, &buffer.data, buffer.channel_count(), &feed);
            }
        });
        self.permission = Some(cx.request_permission(Permission::AudioInput));
        self.arm(cx);
        self.command(Command::Start { ring })
    }

    fn command(&self, command: Command) -> bool {
        self.commands.as_ref().is_some_and(|tx| tx.send(command).is_ok())
    }

    fn arm(&mut self, cx: &mut Cx) {
        // with no device yet, `handle_devices` arms it when one is reported
        if let (true, Some(device)) = (self.mic_live(), self.default_input) {
            cx.use_audio_inputs_with_options(&[device], AudioInputOptions { echo_cancellation: true });
        }
    }

    fn close_mic(&mut self, cx: &mut Cx) {
        if self.mic_live.swap(false, Ordering::Relaxed) {
            cx.use_audio_inputs(&[]);
        }
    }

    /// The speaker is done: close the mic and await the text.
    pub fn commit(&mut self, cx: &mut Cx) {
        if self.mic_live() {
            self.close_mic(cx);
            self.committed_at = Some(Instant::now());
            self.command(Command::Commit);
        }
    }

    pub fn cancel(&mut self, cx: &mut Cx) {
        self.close_mic(cx);
        self.ring = None;
        self.capture += 1;
        self.command(Command::Cancel);
    }

    pub fn handle_devices(&mut self, cx: &mut Cx, devices: &AudioDevicesEvent) {
        self.default_input = devices.default_input().into_iter().next();
        self.arm(cx);
    }

    /// The reason the mic cannot be used, when the answer is no.
    pub fn handle_permission(&mut self, cx: &mut Cx, result: &PermissionResult) -> Option<&'static str> {
        if result.permission != Permission::AudioInput || self.permission != Some(result.request_id) {
            return None;
        }
        match result.status {
            PermissionStatus::Granted => {
                self.arm(cx);
                None
            }
            _ => {
                self.cancel(cx);
                Some("the desktop is not allowed to use the microphone")
            }
        }
    }

    /// What the worker said about the current capture.
    pub fn drain(&mut self, cx: &mut Cx) -> Vec<VoiceEvent> {
        let mut out = Vec::new();
        let Some(events) = &self.events else { return out };
        for (capture, event) in events.try_iter() {
            if capture == self.capture {
                out.push(event);
            }
        }
        for event in &out {
            if matches!(event, VoiceEvent::Final(_) | VoiceEvent::Failed(_)) {
                self.latency_ms = self.committed_at.take().map(|at| at.elapsed().as_millis() as u32);
                self.ring = None;
                self.close_mic(cx);
            }
        }
        out
    }

    /// A simulated capture, for pictures of the HUD: the flag and the meter,
    /// no device.
    pub fn simulate(&mut self) {
        let ring = Arc::new(VoiceRing::new());
        let mut decimator = RtMonoDecimator::default();
        let tone = (0..8000).map(|i| {
            let t = i as f32 / 16_000.0;
            [180.0, 520.0, 1100.0, 2300.0].iter().map(|hz| (t * hz * std::f32::consts::TAU).sin() * 0.07).sum::<f32>()
        });
        decimator.push_mono(16_000.0, tone, &ring);
        self.ring = Some(ring);
        self.mic_live.store(true, Ordering::Relaxed);
    }
}

/// The utterance being heard.
struct Utterance {
    /// The mic closes at the speaker's pause (a held key closes it itself).
    hands_free: bool,
    /// Asked by the chat's mic button: the words go into its composer.
    for_chat: bool,
    target: VoiceTarget,
    speaking_at: f64,
}

/// Where typed words go.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VoiceTarget {
    Client(ClientId),
    /// A field of the desktop's own.
    Desk,
}

/// Who waits for a card's answer.
#[derive(Clone, PartialEq)]
enum Asker {
    /// The pane's call to `from`, which this desktop prompts for.
    Service(EndpointId),
    /// The chat's own Run? row ([`makepad_wm_api::WmRequest::VoiceConfirm`]).
    Chat,
}

struct Card {
    from: Asker,
    call_id: String,
    title: String,
    detail: String,
    shown_at: f64,
}

/// The desktop's voice as the window manager holds it.
#[derive(Default)]
pub struct Voice {
    pub ctl: SystemVoiceController,
    hold: SpaceHold,
    hold_timer: Timer,
    hide_timer: Timer,
    /// The Super+Space press, replayed if it was a tap.
    tap: Option<KeyEvent>,
    hud: Option<HudModel>,
    utterance: Option<Utterance>,
    cards: VecDeque<Card>,
    /// A request waiting for the assistant to come up.
    pending_command: Option<String>,
    /// Until then a confirmation the assistant asks for belongs to a spoken request.
    turn_until: f64,
}

/// How long after a spoken request its confirmations are asked in the pill.
const TURN_SECS: f64 = 60.0;
/// How long the pill stays with a notice.
const NOTICE_SECS: f64 = 4.0;
/// The Waybar's strip, which the pill never covers.
const TOP_BAR: f64 = 26.0;

/// The voice keys' Super: the Logo key alone, or the Ctrl+Alt spelling where
/// the host keeps Logo chords. Logo+Alt is the SUPER+ALT layer's.
fn voice_chord(m: &KeyModifiers) -> bool {
    super_chord(m) && !(m.logo && (m.control || m.alt))
}

/// Toggle chord (`Super+Ctrl+V` / `Super+Ctrl+Shift+V`) so plain `Super+V`
/// (Paste) and `Super+Shift+V` always pass through to apps like Finder.
fn voice_toggle_chord(m: &KeyModifiers) -> bool {
    m.logo && m.control && !m.alt
}

fn bare(m: &KeyModifiers) -> bool {
    !(m.shift || m.control || m.alt || m.logo)
}

impl App {
    fn voice_now(cx: &Cx) -> f64 {
        cx.seconds_since_app_start()
    }

    fn voice_paint(&mut self, cx: &mut Cx) {
        if self.state.is_none() {
            return;
        }
        let ring = self.voice.ctl.ring().cloned();
        let state = self.state_mut();
        let reserved = state.style.reserved_height();
        let look = HudLook {
            dark: state.style.dark,
            top: if state.style.target == DesktopStyle::Omarchy { TOP_BAR } else { 0.0 },
            bottom: reserved + state.shelf_reserve(),
        };
        let mut model = self.voice.hud.clone();
        if let Some(model) = &mut model {
            model.listening = self.voice.ctl.mic_live();
            model.card = self.voice.cards.front().map(|c| (c.title.clone(), c.detail.clone()));
        }
        let hud = self.ui.widget(cx, ids!(voice_hud));
        if let Some(mut hud) = hud.borrow_mut::<ShellVoiceHud>() {
            hud.show(cx, model, ring, look);
        }
        // the orange dot follows the mic
        self.sync_control_center(cx);
        self.update_bar(cx);
        self.redraw_all(cx);
    }

    fn voice_status(&mut self, cx: &mut Cx, status: &str) {
        if let Some(hud) = &mut self.voice.hud {
            hud.status = status.into();
            hud.confirmed.clear();
            hud.tentative.clear();
        }
        self.voice_paint(cx);
    }

    /// Says `status`, then puts the pill away.
    fn voice_notice(&mut self, cx: &mut Cx, status: &str) {
        self.voice.utterance = None;
        self.voice.hud.get_or_insert_with(Default::default);
        self.voice_status(cx, status);
        cx.stop_timer(self.voice.hide_timer);
        self.voice.hide_timer = cx.start_timeout(NOTICE_SECS);
    }

    fn voice_hide(&mut self, cx: &mut Cx) {
        cx.stop_timer(self.voice.hide_timer);
        self.voice.hud = None;
        self.voice.utterance = None;
        self.voice_paint(cx);
    }

    fn pane_has_keyboard(&mut self, cx: &mut Cx) -> bool {
        let pane = self.ui.widget(cx, ids!(shell_ai_pane));
        let Some(mut pane) = pane.borrow_mut::<ShellAiPane>() else { return false };
        pane.is_open() && pane.with_run_view(cx, |cx, view| cx.has_key_focus(view.area())).unwrap_or(false)
    }

    /// Where the keyboard is, and what the person calls it.
    fn voice_target(&mut self, cx: &mut Cx) -> (VoiceTarget, String) {
        if let Some(pane) = self.ai_bus.pane_client {
            if self.pane_has_keyboard(cx) {
                return (VoiceTarget::Client(pane), "Assistant".into());
            }
        }
        let state = self.state_mut();
        let focused = state.screens.focused_client();
        match focused.and_then(|c| state.clients.get(&c).map(|slot| (c, slot))) {
            Some((client, slot)) if slot.sender.is_some() => {
                let label = crate::clients::find_app(&slot.app).map_or_else(|| slot.app.clone(), |a| a.label);
                (VoiceTarget::Client(client), label)
            }
            _ => (VoiceTarget::Desk, "Desktop".into()),
        }
    }

    fn voice_begin(&mut self, cx: &mut Cx, mode: VoiceMode, hands_free: bool, for_chat: bool) {
        cx.stop_timer(self.voice.hide_timer);
        // one capture at a time: the chat hears that its own one is over
        if self.voice.utterance.take().is_some_and(|u| u.for_chat) {
            self.tell_chat(String::new(), true);
        }
        let (target, label) = self.voice_target(cx);
        if !self.voice.ctl.start(cx) {
            if for_chat {
                self.tell_chat(String::new(), true);
            }
            self.voice_notice(cx, "The microphone cannot be opened here");
            return;
        }
        self.voice.utterance = Some(Utterance { hands_free, for_chat, target, speaking_at: 0.0 });
        self.voice.hud = Some(HudModel { mode, status: "Listening".into(), target: label, ..Default::default() });
        if for_chat {
            self.tell_chat(String::new(), false);
        }
        self.voice_paint(cx);
    }

    fn tell_chat(&mut self, text: String, final_: bool) -> bool {
        let frame = WmEvent::VoiceDictate { text, final_ }.to_json();
        self.send_to_pane(frame)
    }

    fn voice_commit(&mut self, cx: &mut Cx) {
        if self.voice.ctl.mic_live() {
            self.voice.ctl.commit(cx);
            if let Some(hud) = &mut self.voice.hud {
                if hud.confirmed.is_empty() && hud.tentative.is_empty() {
                    hud.status = "Transcribing".into();
                }
            }
            self.voice_paint(cx);
        }
    }

    fn voice_cancel(&mut self, cx: &mut Cx) {
        self.voice.ctl.cancel(cx);
        if self.voice.utterance.as_ref().is_some_and(|u| u.for_chat) {
            self.tell_chat(String::new(), true);
        }
        self.voice_hide(cx);
    }

    /// The chat pane's mic button.
    pub(crate) fn voice_toggle_for_pane(&mut self, cx: &mut Cx) {
        if self.voice.ctl.mic_live() {
            // pressed during a capture begun elsewhere: it is the chat's now
            if let Some(utterance) = &mut self.voice.utterance {
                utterance.for_chat = true;
            }
            self.voice_commit(cx);
        } else {
            self.voice_begin(cx, VoiceMode::Dictation, true, true);
        }
    }

    /// The Control Center's Voice tile.
    pub(crate) fn voice_toggle(&mut self, cx: &mut Cx) {
        if self.voice.ctl.mic_live() {
            self.voice_commit(cx);
        } else {
            self.voice_begin(cx, VoiceMode::AiCommand, true, false);
        }
    }

    /// The WM's voice keys. True when the key was the voice's.
    pub(crate) fn voice_key(&mut self, cx: &mut Cx, e: &KeyEvent) -> bool {
        let m = &e.modifiers;
        if e.key_code == KeyCode::Space && voice_chord(m) && !m.shift {
            // a fresh press while held: the release never came
            if !e.is_repeat {
                self.voice_space_lost(cx);
            }
            if self.voice.hold.press(Self::voice_now(cx)) {
                self.voice.tap = Some(e.clone());
                self.voice.hold_timer = cx.start_timeout(HOLD_SECS);
            }
            return true;
        }
        if e.key_code == KeyCode::KeyV && voice_toggle_chord(m) {
            if self.voice.ctl.mic_live() {
                self.voice_commit(cx);
            } else {
                let mode = if m.shift { VoiceMode::Dictation } else { VoiceMode::AiCommand };
                self.voice_begin(cx, mode, true, false);
            }
            return true;
        }
        let card = !self.voice.cards.is_empty();
        let live = self.voice.ctl.mic_live();
        if !bare(m) || self.voice.hud.is_none() || !(card || live || self.voice.utterance.is_some()) {
            return false;
        }
        match e.key_code {
            KeyCode::Escape if card => self.voice_answer(cx, false),
            KeyCode::Escape => self.voice_cancel(cx),
            KeyCode::ReturnKey if card => {
                // a key pressed for something else must not approve what
                // has not been read
                let read = self.voice.cards.front().is_some_and(|c| Self::voice_now(cx) >= c.shown_at + READ_GUARD_SECS);
                if read {
                    self.voice_answer(cx, true);
                }
            }
            KeyCode::ReturnKey if live => self.voice_commit(cx),
            KeyCode::Tab if live && !card => self.voice_flip_mode(cx),
            _ => return false,
        }
        true
    }

    /// Space is no longer held, however it was let go unseen.
    fn voice_space_lost(&mut self, cx: &mut Cx) {
        cx.stop_timer(self.voice.hold_timer);
        self.voice.tap = None;
        if self.voice.hold.release() == SpaceRelease::EndTalk {
            self.voice_commit(cx);
        }
    }

    fn voice_flip_mode(&mut self, cx: &mut Cx) {
        if let Some(hud) = &mut self.voice.hud {
            hud.mode = hud.mode.flipped();
        }
        self.voice_paint(cx);
    }

    /// Everything but key presses. True when the event was the voice's alone.
    pub(crate) fn voice_event(&mut self, cx: &mut Cx, event: &Event) -> bool {
        match event {
            Event::AudioDevices(devices) => self.voice.ctl.handle_devices(cx, devices),
            Event::PermissionResult(result) => {
                if let Some(reason) = self.voice.ctl.handle_permission(cx, result) {
                    self.voice_notice(cx, reason);
                }
            }
            Event::Signal => {
                for event in self.voice.ctl.drain(cx) {
                    self.voice_heard(cx, event);
                }
                if !self.voice.cards.is_empty() && self.ai_bus.pane_client.is_none() {
                    self.voice.cards.clear();
                    self.voice_cancel(cx);
                }
            }
            Event::KeyUp(e) if e.key_code == KeyCode::Space && self.voice.hold.is_down() => {
                cx.stop_timer(self.voice.hold_timer);
                let tap = self.voice.tap.take();
                match self.voice.hold.release() {
                    SpaceRelease::Tap => {
                        if let Some(press) = tap {
                            if !self.desktop_key(cx, &press) {
                                if let Some(action) = match_bind_armed(press.key_code, &press.modifiers, false) {
                                    self.do_action(cx, action);
                                }
                            }
                        }
                    }
                    SpaceRelease::EndTalk => self.voice_commit(cx),
                    SpaceRelease::Nothing => {}
                }
                return true;
            }
            Event::WindowLostFocus(_) if self.voice.hold.is_down() => self.voice_space_lost(cx),
            Event::MouseDown(e) if self.voice.hud.is_some() => {
                let hud = self.ui.widget(cx, ids!(voice_hud));
                let hit = hud.borrow::<ShellVoiceHud>().and_then(|hud| hud.hit(e.abs));
                match hit {
                    Some(HudHit::Confirm) => self.voice_answer(cx, true),
                    Some(HudHit::Cancel) => self.voice_answer(cx, false),
                    Some(HudHit::Mode) => self.voice_flip_mode(cx),
                    Some(HudHit::Pill) => {}
                    None => return false,
                }
                return true;
            }
            _ => {}
        }
        if self.voice.hold_timer.is_event(event).is_some() && self.voice.hold.due(Self::voice_now(cx)) {
            self.voice_begin(cx, VoiceMode::AiCommand, false, false);
        }
        if self.voice.hide_timer.is_event(event).is_some() && self.voice.cards.is_empty() {
            self.voice_hide(cx);
        }
        false
    }

    fn voice_heard(&mut self, cx: &mut Cx, event: VoiceEvent) {
        match event {
            VoiceEvent::Loading => self.voice_status(cx, "Loading the speech model"),
            VoiceEvent::Speaking => {
                let now = Self::voice_now(cx);
                if let Some(utterance) = &mut self.voice.utterance {
                    utterance.speaking_at = now;
                }
            }
            VoiceEvent::Partial { confirmed, tentative } => {
                if let Some(hud) = &mut self.voice.hud {
                    hud.confirmed = confirmed;
                    hud.tentative = tentative;
                }
                self.voice_paint(cx);
            }
            VoiceEvent::Paused => {
                if self.voice.utterance.as_ref().is_some_and(|u| u.hands_free) {
                    self.voice_commit(cx);
                }
            }
            VoiceEvent::Final(text) => self.voice_deliver(cx, &text),
            VoiceEvent::Failed(why) => {
                if self.voice.utterance.as_ref().is_some_and(|u| u.for_chat) {
                    self.tell_chat(String::new(), true);
                }
                if self.voice.cards.is_empty() {
                    self.voice_notice(cx, &why);
                } else {
                    self.voice_status(cx, &why);
                }
            }
        }
    }

    fn voice_deliver(&mut self, cx: &mut Cx, text: &str) {
        let Some(utterance) = self.voice.utterance.take() else { return };
        if utterance.for_chat {
            self.tell_chat(text.trim().to_string(), true);
            self.voice_hide(cx);
            return;
        }
        let mode = self.voice.hud.as_ref().map_or_else(Default::default, |h| h.mode);
        let card = self.voice.cards.front().map(|c| c.shown_at);
        match VoiceRouter::route(text, mode, card, utterance.speaking_at) {
            Routed::Answer(allow) => self.voice_answer(cx, allow),
            // not an answer: listen on
            Routed::Nothing if card.is_some() => self.voice_listen_for_answer(cx),
            Routed::Nothing => self.voice_notice(cx, "Nothing was heard"),
            Routed::Command(text) => self.voice_command(cx, text),
            Routed::Dictation(text) => {
                self.voice_type(cx, utterance.target, text);
                self.voice_hide(cx);
            }
        }
    }

    fn voice_type(&mut self, cx: &mut Cx, target: VoiceTarget, text: String) {
        let input = TextInputEvent { input: text, ..Default::default() };
        match target {
            VoiceTarget::Client(client) => {
                let sender = self.state_mut().clients.get(&client).and_then(|s| s.sender.clone());
                if let Some(sender) = sender {
                    send_to_app(&sender, vec![StudioToApp::TextInput(input)]);
                }
            }
            VoiceTarget::Desk => {
                let event = Event::TextInput(input);
                if let Some(state) = self.state.as_mut() {
                    self.ui.handle_event(cx, &event, &mut Scope::with_data(state));
                }
            }
        }
    }

    fn voice_command(&mut self, cx: &mut Cx, text: String) {
        self.voice.turn_until = Self::voice_now(cx) + TURN_SECS;
        self.open_ai_pane(cx);
        if self.pane_is_ready() && self.tell_chat(text.clone(), true) {
            self.voice_notice(cx, "Sent to the assistant");
        } else if self.apps.pane_in_process() {
            self.voice_notice(cx, "This desktop's assistant does not take voice yet");
        } else {
            self.voice.pending_command = Some(text);
            self.voice_notice(cx, "Starting the assistant");
        }
    }

    fn pane_is_ready(&mut self) -> bool {
        let pane = self.ai_bus.pane_client;
        self.state.as_ref().zip(pane).is_some_and(|(state, p)| state.clients.get(&p).is_some_and(|s| s.ready))
    }

    /// Once an event: what was said while the assistant started goes to it
    /// when its window is up.
    pub(crate) fn voice_pane_ready(&mut self, cx: &mut Cx) {
        if self.voice.pending_command.is_none() || !self.pane_is_ready() {
            return;
        }
        let Some(text) = self.voice.pending_command.take() else { return };
        self.voice.turn_until = Self::voice_now(cx) + TURN_SECS;
        if self.tell_chat(text.clone(), true) {
            self.voice_notice(cx, "Sent to the assistant");
        } else {
            self.voice.pending_command = Some(text);
        }
    }

    /// A confirmation the assistant asks for while a spoken request runs is
    /// asked in the pill. False: ask it the ordinary way.
    pub(crate) fn voice_confirm(&mut self, cx: &mut Cx, to: &EndpointId, msg: &ServiceDown) -> bool {
        match msg {
            ServiceDown::Confirm { call_id, tool, args } if Self::voice_now(cx) < self.voice.turn_until => {
                let title = format!("{} asks to {}", self.ai_bus.label_of(to), tool.replace('_', " "));
                self.voice_ask(cx, Asker::Service(to.clone()), call_id.clone(), title, args.clone());
                true
            }
            ServiceDown::Cancel { call_id } => self.voice_withdraw(cx, Asker::Service(to.clone()), call_id),
            _ => false,
        }
    }

    /// The chat asks (or, with no `title`, no longer asks) the person to
    /// allow a call of its own. Its pane shows the question as well.
    pub(crate) fn voice_chat_confirm(&mut self, cx: &mut Cx, call_id: &str, title: &str, detail: &str) {
        if title.is_empty() {
            self.voice_withdraw(cx, Asker::Chat, call_id);
        } else if Self::voice_now(cx) < self.voice.turn_until {
            self.voice_ask(cx, Asker::Chat, call_id.into(), title.into(), detail.into());
        }
    }

    fn voice_ask(&mut self, cx: &mut Cx, from: Asker, call_id: String, title: String, detail: String) {
        let first = self.voice.cards.is_empty();
        self.voice.cards.push_back(Card { from, call_id, title, detail, shown_at: Self::voice_now(cx) });
        if first {
            self.voice_show_card(cx);
        }
    }

    fn voice_withdraw(&mut self, cx: &mut Cx, from: Asker, call_id: &str) -> bool {
        let Some(at) = self.voice.cards.iter().position(|c| c.call_id == call_id && c.from == from) else {
            return false;
        };
        self.voice.cards.remove(at);
        if at == 0 {
            self.voice_next_card(cx);
        }
        true
    }

    fn voice_show_card(&mut self, cx: &mut Cx) {
        let now = Self::voice_now(cx);
        let Some(card) = self.voice.cards.front_mut() else { return };
        card.shown_at = now;
        self.voice_listen_for_answer(cx);
    }

    fn voice_listen_for_answer(&mut self, cx: &mut Cx) {
        self.voice_begin(cx, VoiceMode::AiCommand, true, false);
    }

    fn voice_next_card(&mut self, cx: &mut Cx) {
        if self.voice.cards.is_empty() {
            self.voice.ctl.cancel(cx);
            self.voice_hide(cx);
        } else {
            self.voice_show_card(cx);
        }
    }

    fn voice_answer(&mut self, cx: &mut Cx, allow: bool) {
        // Allowing is the person's: a program driving the desktop can only cancel.
        if allow && cx.injected_by().is_some() {
            log!("wm: an injected press cannot allow what the assistant asks");
            return;
        }
        let Some(card) = self.voice.cards.pop_front() else { return };
        match card.from {
            Asker::Service(from) => {
                self.send_to_pane(AiBus::confirm_answer_frame(from, card.call_id, allow));
            }
            Asker::Chat => {
                let answer = WmEvent::VoiceConfirmed { call_id: card.call_id, allow };
                self.send_to_pane(answer.to_json());
            }
        }
        self.voice_next_card(cx);
    }

    /// The pill as it looks mid-sentence or asking, for pictures of it
    /// (`--test-action voice_demo` / `voice_demo_card`): no device, no hub.
    pub(crate) fn voice_demo(&mut self, cx: &mut Cx, card: bool) {
        self.voice.ctl.simulate();
        self.voice.hud = Some(HudModel {
            status: "Listening".into(),
            confirmed: "Find last week's invoices and ".into(),
            tentative: "email them to Sam".into(),
            target: "Files".into(),
            latency_ms: Some(212),
            ..Default::default()
        });
        if card {
            self.voice.cards.push_back(Card {
                from: Asker::Chat,
                call_id: "demo".into(),
                title: "Mail asks to send an email".into(),
                detail: "to sam@example.com, subject \"Invoices\", 3 attachments".into(),
                shown_at: Self::voice_now(cx),
            });
        }
        self.voice_paint(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn super_space_tap_is_the_key_and_a_hold_is_talking() {
        let mut hold = SpaceHold::default();
        assert!(hold.press(10.0));
        assert!(!hold.press(10.05), "a key repeat is not a new press");
        assert!(!hold.due(10.1));
        assert_eq!(hold.release(), SpaceRelease::Tap);
        assert!(hold.press(11.0));
        assert!(hold.due(11.0 + HOLD_SECS));
        assert!(!hold.due(11.5), "talking starts once");
        assert_eq!(hold.release(), SpaceRelease::EndTalk);
        assert_eq!(hold.release(), SpaceRelease::Nothing);
    }

    #[test]
    fn the_router_sends_words_where_the_mode_says() {
        let route = |text, mode| VoiceRouter::route(text, mode, None, 0.0);
        assert_eq!(route(" open mail ", VoiceMode::AiCommand), Routed::Command("open mail".into()));
        assert_eq!(route("dear Sam", VoiceMode::Dictation), Routed::Dictation("dear Sam".into()));
        // without a card, "confirm" is a word like any other
        assert_eq!(route("confirm", VoiceMode::Dictation), Routed::Dictation("confirm".into()));
        assert_eq!(route("  ", VoiceMode::AiCommand), Routed::Nothing);
        assert_eq!(VoiceMode::AiCommand.flipped(), VoiceMode::Dictation);
    }

    #[test]
    fn a_spoken_confirm_needs_the_exact_word_after_the_read_time() {
        let at = |text, started| VoiceRouter::route(text, VoiceMode::AiCommand, Some(100.0), started);
        assert_eq!(at("Confirm.", 101.5), Routed::Answer(true));
        assert_eq!(at("confirm", 101.4), Routed::Nothing, "said before the card could be read");
        assert_eq!(at("yes confirm it", 105.0), Routed::Nothing);
        assert_eq!(at("do not confirm", 105.0), Routed::Nothing);
        assert_eq!(at("Cancel!", 100.1), Routed::Answer(false), "cancelling is safe at once");
    }

    #[test]
    fn the_gate_keeps_a_preroll_and_ends_after_a_pause() {
        let mut vad = Vad::default();
        for _ in 0..10 {
            assert_eq!(vad.push(&[0.0; 1600]), (Vec::new(), false));
        }
        let (first, end) = vad.push(&[0.1; 1600]);
        assert_eq!((first.len(), end), (PREROLL + 1600, false));
        let ends: Vec<bool> = (0..6).map(|_| vad.push(&[0.0; 1600]).1).collect();
        assert_eq!(ends, [false, false, false, false, false, true]);
    }
}
