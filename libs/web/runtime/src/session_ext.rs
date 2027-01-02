#![forbid(unsafe_code)]
//! The `PageSession` side of the per-lane platform API seam. Each lane implements its own
//! `step_<field>` / `has_pending` / `next_wakeup` helpers in its own file and adds one forwarding
//! line here, keeping `session.rs` untouched under its line budget.

use crate::fetch_worker::ResourceKind;
use crate::session::{Events, PageSession};
use crate::RuntimeEvent;
use makepad_web_types::PageCommand;
use makepad_web_net::{CredentialsMode, RequestMode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// What the host last heard about the document's sound. Lives in the document's subsystems, so
/// a new document starts silent and may report its own block again.
#[derive(Default)]
pub(crate) struct AudioSignals {
    /// A context constructor was refused for want of a grant (`audio_host::origin_allowed`).
    blocked: AtomicBool,
    /// The origin of the document refused last (a frame's own), for the host's notice.
    blocked_origin: Option<String>,
    blocked_sent: bool,
    web_audio_active: bool,
    playing: bool,
}

/// The IANA zone of a time zone as `TZ` or MakepadOS's time zone file gives it; `None` for a blank
/// one. A name stands for itself. A POSIX rule (`CET-1CEST,M3.5.0,M10.5.0/3`) names no zone: it
/// gives the best-known one with its abbreviations and offset.
fn iana_zone(spec: &str) -> Option<String> {
    const ZONES: [(&str, &str); 23] = [
        ("UTC0", "UTC"), ("GMT0", "UTC"), ("GMT0BST", "Europe/London"), ("WET0WEST", "Europe/Lisbon"),
        ("CET-1CEST", "Europe/Paris"), ("EET-2EEST", "Europe/Athens"), ("MSK-3", "Europe/Moscow"),
        ("SAST-2", "Africa/Johannesburg"), ("IST-5:30", "Asia/Kolkata"), ("CST-8", "Asia/Shanghai"),
        ("JST-9", "Asia/Tokyo"), ("KST-9", "Asia/Seoul"), ("AWST-8", "Australia/Perth"),
        ("AEST-10", "Australia/Brisbane"), ("AEST-10AEDT", "Australia/Sydney"), ("NZST-12NZDT", "Pacific/Auckland"),
        ("EST5EDT", "America/New_York"), ("CST6CDT", "America/Chicago"), ("MST7MDT", "America/Denver"),
        ("MST7", "America/Phoenix"), ("PST8PDT", "America/Los_Angeles"), ("AKST9AKDT", "America/Anchorage"),
        ("HST10", "Pacific/Honolulu"),
    ];
    let spec = spec.trim();
    let spec = spec.strip_prefix(':').unwrap_or(spec);
    if spec.is_empty() { return None; }
    let names = spec.split_once(',').map_or(spec, |(names, _)| names);
    Some(ZONES.iter().find(|(rule, _)| *rule == names).map_or(spec, |(_, zone)| zone).to_owned())
}

#[cfg(test)]
mod zone_tests {
    use makepad_os_abi::time_zone::{PosixTz, ZONES};

    fn text(js: &mut makepad_js::JsRuntime, script: &str) -> String {
        let value = js.eval(script, "zone.js").unwrap_or_else(|e| panic!("{}", js.describe_exception(&e)));
        js.to_rust_string(value).unwrap()
    }

    #[test]
    fn a_name_or_a_posix_rule_gives_a_zone_that_scripts_know() {
        let mut js = makepad_js::JsRuntime::new();
        for (spec, zone) in [
            ("CET-1CEST,M3.5.0,M10.5.0/3", "Europe/Paris"), ("IST-5:30", "Asia/Kolkata"), ("UTC0", "UTC"),
            ("EST5EDT,M3.2.0,M11.1.0", "America/New_York"), ("Europe/Amsterdam\n", "Europe/Amsterdam"),
            (":Asia/Tokyo", "Asia/Tokyo"), ("UTC", "UTC"),
        ] {
            assert_eq!(super::iana_zone(spec).as_deref(), Some(zone));
            assert!(js.set_timezone_iana(zone), "{zone}");
            assert_eq!(text(&mut js, "Intl.DateTimeFormat().resolvedOptions().timeZone"), zone);
        }
        assert!(!js.set_timezone_iana("CET-1CEST,M3.5.0,M10.5.0/3"), "a rule itself would leave the page on UTC");
        assert_eq!(super::iana_zone(" \n"), None);
    }

    /// MakepadOS's clock and its pages keep two tables of the same zones.
    #[test]
    fn pages_and_the_system_clock_agree_on_every_zone() {
        let mut js = makepad_js::JsRuntime::new();
        let days: Vec<i64> = (0..12).map(|month| 1_814_400_000 + month * 30 * 86_400).collect(); // from July 2027
        let script = format!("[{}].map(s => -60 * new Date(s * 1000).getTimezoneOffset()).join()",
            days.iter().map(i64::to_string).collect::<Vec<_>>().join(","));
        for name in ZONES.iter().flat_map(|(_, names)| names.split(' ')) {
            assert!(js.set_timezone_iana(name), "{name}");
            let tz = PosixTz::from_spec(name.as_bytes()).unwrap();
            let system = days.iter().map(|&at| tz.offset_at(at).0.to_string()).collect::<Vec<_>>().join(",");
            assert_eq!(text(&mut js, &script), system, "{name}");
        }
    }
}

impl AudioSignals {
    #[cfg(feature = "audio")]
    pub(crate) fn note_blocked(&mut self, origin: String) {
        self.blocked.store(true, Ordering::Relaxed);
        self.blocked_origin = Some(origin);
    }
}

impl PageSession {
    pub fn set_diag_enabled(enabled: bool) { makepad_web_net::diag::set_diag_enabled(enabled); }

    pub fn detect_host_timezone() -> Option<String> {
        if let Some(zone) = std::env::var("TZ").ok().and_then(|tz| iana_zone(&tz)) { return Some(zone); }
        let zone = |p: std::path::PathBuf| {
            let path = p.to_str()?;
            ["zoneinfo.default/", "zoneinfo/"].into_iter().find_map(|prefix| {
                path.split_once(prefix).map(|(_, zone)| zone.to_owned()).filter(|zone| !zone.is_empty())
            })
        };
        std::fs::read_link("/etc/localtime").ok().and_then(zone)
            .or_else(|| std::fs::canonicalize("/etc/localtime").ok().and_then(zone))
            // MakepadOS has no zone database: its local time follows the name or rule in this file.
            .or_else(|| std::fs::read_to_string("/cache/etc/tz").ok().and_then(|spec| iana_zone(&spec)))
    }

    pub fn set_timezone(&mut self, tz: Option<String>) {
        if let Some(js) = &mut self.js {
            if !tz.as_deref().is_some_and(|s| js.set_timezone_iana(s)) { js.set_timezone_offset(0); }
        }
        self.host.timezone = tz;
    }

    /// One turn's subsystem work, after media and before timers: delivering messages, worker
    /// replies, IndexedDB requests and cache answers as events.
    pub(crate) fn step_subsystems(&mut self, events: &mut Events) {
        self.step_wiz(events);
        self.step_crypto(events);
        self.step_workers(events);
        self.step_idb(events);
        self.step_edit(events);
        self.step_sw_cache(events);
        #[cfg(feature = "audio")]
        self.step_webaudio(events);
        #[cfg(feature = "rtc")]
        self.step_rtc(events);
        self.step_locks(events);
        self.step_view_transitions(events);
        self.step_audio_signals(events);
    }

    /// Now: a block not yet reported, a realtime context running, an audible media element playing.
    /// O(contexts + media elements) per turn.
    fn audio_signals_now(&self) -> (bool, bool, bool) {
        let s = &self.host.sub.audio_signals;
        let blocked = !s.blocked_sent && s.blocked.load(Ordering::Relaxed);
        let playing = self.host.media_playback.players.values().any(|p| !p.paused && !p.ended && !p.muted && p.volume > 0.0);
        (blocked, self.web_audio_running(), playing)
    }

    pub(crate) fn web_audio_running(&self) -> bool {
        #[cfg(feature = "audio")]
        return self.host.sub.audio.ctxs.values().any(|c| !c.is_offline() && c.state == makepad_web_audio::AudioContextState::Running);
        #[cfg(not(feature = "audio"))]
        false
    }

    fn audio_signals_pending(&self) -> bool {
        let (blocked, active, playing) = self.audio_signals_now();
        let s = &self.host.sub.audio_signals;
        blocked || active != s.web_audio_active || playing != s.playing
    }

    /// Tells the host what changed about the document's sound since it last heard
    /// (`WebAudioBlocked`, `WebAudioActive`, `AudioPlaybackChanged`).
    fn step_audio_signals(&mut self, events: &mut Events) {
        if !self.audio_signals_pending() { return; }
        let (blocked, active, playing) = self.audio_signals_now();
        let origin = self.host.page.origin.to_string();
        let s = &mut self.host.sub.audio_signals;
        if blocked {
            s.blocked_sent = true;
            let refused = s.blocked_origin.take().unwrap_or_else(|| origin.clone());
            events.push(RuntimeEvent::WebAudioBlocked { origin: refused });
        }
        if active != s.web_audio_active {
            s.web_audio_active = active;
            events.push(RuntimeEvent::WebAudioActive { origin, active });
        }
        if playing != s.playing {
            s.playing = playing;
            events.push(RuntimeEvent::AudioPlaybackChanged { playing });
        }
    }

    /// The document is being replaced: tear down what the old document's subsystems hold,
    /// idempotently (the host's drop calls `shutdown` a second time).
    pub(crate) fn reset_subsystems(&mut self) {
        self.host.sub.shutdown();
    }

    /// Whether a subsystem has work for the next turn right away.
    pub(crate) fn subsystems_have_pending_work(&self) -> bool {
        self.wiz_has_pending_work()
            || self.host.sub.crypto.ready()
            || self.host.sub.workers.has_pending_work()
            || self.host.sub.idb.has_pending_work()
            || self.host.sub.edit.has_pending_work()
            || self.host.sub.sw_cache.has_pending_work()
            || self.webaudio_has_pending_work()
            || self.rtc_has_pending_work()
            || self.host.sub.locks.has_pending_work()
            || self.host.sub.view_transitions.has_pending_work()
            || self.audio_signals_pending()
    }

    /// The earliest moment a subsystem needs a turn, if any.
    pub(crate) fn subsystems_next_wakeup(&self) -> Option<Duration> {
        self.wiz_next_wakeup()
            .into_iter()
            .chain(self.host.sub.crypto.wakeup())
            .chain(self.host.sub.workers.next_wakeup())
            .chain(self.host.sub.idb.next_wakeup())
            .chain(self.host.sub.edit.next_wakeup())
            .chain(self.host.sub.sw_cache.next_wakeup())
            .chain(self.webaudio_has_pending_work().then_some(Duration::ZERO))
            .chain(self.webaudio_next_wakeup())
            .chain(self.rtc_next_wakeup())
            .chain(self.host.sub.locks.has_pending_work().then_some(Duration::ZERO))
            .chain(self.host.sub.view_transitions.next_wakeup(self.host.clock.now())
                .filter(|delay| self.host.clock.schedules(*delay)))
            .chain(self.audio_signals_pending().then_some(Duration::ZERO))
            // A worker with a wake callback schedules a turn on delivery.
            // Only a polling host needs a fallback while the network is idle.
            .chain((self.outstanding > 0 && self.config.wake.is_none()).then_some(Duration::from_millis(16)))
            .min()
    }

    fn webaudio_has_pending_work(&self) -> bool {
        #[cfg(feature = "audio")]
        return self.host.sub.audio.has_pending_work();
        #[cfg(not(feature = "audio"))]
        false
    }

    fn webaudio_next_wakeup(&self) -> Option<Duration> {
        #[cfg(feature = "audio")]
        return self.host.sub.audio.next_wakeup();
        #[cfg(not(feature = "audio"))]
        None
    }

    fn rtc_has_pending_work(&self) -> bool {
        #[cfg(feature = "rtc")]
        return self.host.sub.rtc.has_pending_work();
        #[cfg(not(feature = "rtc"))]
        false
    }

    fn rtc_next_wakeup(&self) -> Option<Duration> {
        #[cfg(feature = "rtc")]
        return self.host.sub.rtc.next_wakeup();
        #[cfg(not(feature = "rtc"))]
        None
    }

    /// The host's media commands: a permission decision, a capture revoke, a device change.
    /// Without the `rtc` feature no capture exists and no prompt was shown, so they do nothing.
    pub(crate) fn handle_rtc_command(&mut self, cmd: PageCommand, events: &mut Events) {
        #[cfg(feature = "rtc")]
        self.rtc_command(cmd, events);
        #[cfg(not(feature = "rtc"))]
        let _ = (cmd, events);
    }

    /// Tab mute (`PageCommand::SetMuted`): the media elements' voices and every live
    /// `AudioContext` go silent (a muted context does not render at all); it lasts across navigations.
    pub fn set_muted(&mut self, muted: bool) {
        self.host.media_playback.set_tab_muted(muted);
        #[cfg(feature = "audio")]
        self.host.sub.audio.set_muted(muted);
    }

    /// The start of a navigation: WebAudio, capture and peer connections stop at once, before
    /// the next document arrives; a capture that was live reports its end to the host.
    pub(crate) fn on_leave_subsystems(&mut self, events: &mut Events) {
        #[cfg(feature = "audio")]
        self.host.sub.audio.shutdown();
        #[cfg(feature = "rtc")]
        self.host.sub.rtc.shutdown_with_events(events);
        #[cfg(not(feature = "rtc"))]
        let _ = events;
    }

    pub(crate) fn subresource_cors(&self, kind: ResourceKind, cors: CorsSetting) -> (RequestMode, CredentialsMode) {
        use CorsSetting::*;
        let node = match kind {
            ResourceKind::Media { media_id } => {
                return match self.host.media_playback.pending_fetches.get(&media_id).and_then(|p| p.2) {
                    Some(true) => UseCredentials, Some(false) => Anonymous, None => NoCors,
                }.mode_and_credentials();
            }
            ResourceKind::Font { .. } => return Anonymous.mode_and_credentials(),
            ResourceKind::FrameDoc { .. } => return (RequestMode::Navigate, CredentialsMode::Include),
            ResourceKind::Image { key, .. } if cors == NoCors => {
                let idx = key as usize;
                self.host.media.img_waiters.get(&idx).and_then(|v| v.first()).copied()
                    .or_else(|| self.host.media.link_waiters.get(&idx).and_then(|v| v.first()).copied())
                    .or_else(|| self.host.page.pictures.images.iter().find_map(|(&n, &i)| (i == idx).then_some(n)))
                    .or_else(|| self.host.media.node_image.iter().find_map(|(&n, &i)| (i == idx).then_some(n)))
            }
            ResourceKind::Stylesheet { slot, .. } if cors == NoCors =>
                self.host.page.sheets.slots.get(slot).and_then(|s| s.origin),
            _ => None,
        };
        node.map_or(cors, |n| CorsSetting::from_attr(self.host.page.dom.get_attr(n, "crossorigin")))
            .mode_and_credentials()
    }
}

/// HTML CORS settings attribute state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CorsSetting { NoCors, Anonymous, UseCredentials }

impl CorsSetting {
    pub(crate) fn from_attr(attr: Option<&str>) -> Self {
        match attr {
            None => Self::NoCors,
            Some(v) if v.trim().eq_ignore_ascii_case("use-credentials") => Self::UseCredentials,
            Some(_) => Self::Anonymous,
        }
    }

    pub(crate) fn mode_and_credentials(self) -> (RequestMode, CredentialsMode) {
        match self {
            Self::NoCors => (RequestMode::NoCors, CredentialsMode::Include),
            Self::Anonymous => (RequestMode::Cors, CredentialsMode::SameOrigin),
            Self::UseCredentials => (RequestMode::Cors, CredentialsMode::Include),
        }
    }
}

pub(crate) fn format_diag_exception(vm: &mut makepad_js::vm::Vm, h: &crate::js_host::WebHost, value: makepad_js::JsValue) -> String {
    use makepad_js::{Atom, ObjId, ObjectClass, object::SlotValue, vm::Vm};
    use makepad_web_net::diag::sanitize_diag_text;

    fn string_slot(vm: &mut Vm, obj: ObjId, key: Atom) -> Option<String> {
        let (SlotValue::Data(v), _) = vm.get_own(obj, key)? else { return None };
        Some(vm.str_of(v.as_str_id()?).to_string())
    }

    let Some(obj) = value.as_obj().filter(|&o| vm.object_class(o) == ObjectClass::Error) else {
        let tag = if value.is_undefined() { "undefined" } else if value.is_null() { "null" } else if value.is_bool() { "boolean" }
            else if value.is_number() { "number" } else if value.is_bigint() { "bigint" } else if value.is_string() { "string" }
            else if value.is_symbol() { "symbol" } else { "object" };
        return format!("NonError({tag})");
    };
    let mut name = h.intrinsics.and_then(|i| string_slot(vm, obj, i.exception_name));
    let mut cur = Some(obj);
    for _ in 0..16 {
        if name.is_some() { break; }
        let Some(o) = cur else { break };
        name = string_slot(vm, o, Atom::NAME);
        cur = vm.heap.obj(o).proto();
    }
    let name = name.as_deref().unwrap_or("Error");
    let name = if (1..=48).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$')) {
        sanitize_diag_text(name, 48)
    } else { "CustomError".into() };
    let message = h.intrinsics.and_then(|i| string_slot(vm, obj, i.exception_message)).or_else(|| string_slot(vm, obj, Atom::MESSAGE));
    let message = sanitize_diag_text(message.as_deref().unwrap_or(""), 180);
    if message.is_empty() { name } else { format!("{name}: {message}") }
}
