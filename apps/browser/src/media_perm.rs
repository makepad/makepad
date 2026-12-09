//! Who may use the camera, the microphone, WebRTC and WebAudio, site by site.
//!
//! Every site starts without camera and microphone: its first `getUserMedia` shows the prompt
//! card, and only "Always allow" is remembered across runs (in the profile's
//! `media_permissions.json`). "Allow once" lasts for the document; "Block" lasts until the browser
//! quits or the person resets the site from the ⋮ menu. WebRTC follows the same grant: a site gets
//! `RTCPeerConnection` once it holds a camera or microphone grant. Testing flags can turn WebRTC on
//! for every site, off entirely, or allow listed sites up front (never remembered).
#![forbid(unsafe_code)]

use crate::gpu_permissions::canonical_origin;
use makepad_web_renderer::wt::rtc::{MediaDeviceKind, PermissionScope, RtcPolicyConfig, WebRtcPolicy};
use makepad_web_renderer::wt::{PageCommand, WebAudioPermissionStore, WebAudioPolicy};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// What the testing flags ask for camera, microphone and WebRTC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtcFlags {
    pub webrtc: WebRtcPolicy,
    /// Pages may ask for the camera and microphone at all.
    pub capture: bool,
    /// ICE may reach loopback addresses (local test pages only).
    pub loopback_ice: bool,
    /// Sites granted camera and microphone up front (canonical origins, never written to disk).
    pub origins: Vec<String>,
}

/// Reads the flags: `MAKEPAD_BROWSER_ENABLE_RTC=1` or `--enable-web-rtc` give every site WebRTC
/// (the camera and microphone still ask), `MAKEPAD_BROWSER_DISABLE_RTC=1` or `--disable-web-rtc`
/// turn WebRTC, camera and microphone off (and win), `MAKEPAD_BROWSER_RTC_ORIGINS=a,b` or
/// `--allow-rtc-origin=<origin>` grant the listed sites, `MAKEPAD_BROWSER_RTC_LOOPBACK=1` or
/// `--allow-loopback-ice` let ICE reach this machine. Without flags each site asks.
pub fn parse_rtc_flags(env: &dyn Fn(&str) -> Option<String>, args: &[String]) -> RtcFlags {
    let on = |name: &str| env(name).is_some_and(|v| !v.is_empty() && v != "0");
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let disabled = on("MAKEPAD_BROWSER_DISABLE_RTC") || has("--disable-web-rtc");
    let webrtc = if disabled { WebRtcPolicy::Disabled }
        else if on("MAKEPAD_BROWSER_ENABLE_RTC") || has("--enable-web-rtc") { WebRtcPolicy::AllowAll } else { WebRtcPolicy::PromptPerOrigin };
    let listed = env("MAKEPAD_BROWSER_RTC_ORIGINS").unwrap_or_default();
    let mut origins: Vec<String> = listed.split(',')
        .chain(args.iter().filter_map(|a| a.strip_prefix("--allow-rtc-origin="))).filter_map(canonical_origin).collect();
    origins.dedup();
    let loopback_ice = !disabled && (on("MAKEPAD_BROWSER_RTC_LOOPBACK") || has("--allow-loopback-ice"));
    RtcFlags { webrtc, capture: !disabled, loopback_ice, origins: if disabled { Vec::new() } else { origins } }
}

impl RtcFlags {
    pub fn from_process() -> Self {
        let args: Vec<String> = std::env::args().skip(1).collect();
        parse_rtc_flags(&|name| std::env::var(name).ok(), &args)
    }

    /// The runtime's WebRTC settings: off entirely, or on behind the per-site grant.
    pub fn rtc_config(&self) -> RtcPolicyConfig {
        let (enable_webrtc, webrtc_policy) = (self.webrtc != WebRtcPolicy::Disabled, self.webrtc);
        RtcPolicyConfig { enable_webrtc, webrtc_policy, allow_loopback_ice: self.loopback_ice, ..RtcPolicyConfig::default() }
    }
}

const KINDS: [(MediaDeviceKind, &str); 2] = [(MediaDeviceKind::VideoInput, "camera"), (MediaDeviceKind::AudioInput, "microphone")];

/// The per-site camera and microphone decisions of one profile.
pub struct MediaPermStore {
    map: Mutex<HashMap<(String, MediaDeviceKind), PermissionScope>>,
    /// Where "Always allow" is kept; `None` keeps nothing on disk.
    path: Option<PathBuf>,
}

impl MediaPermStore {
    /// The store, with the remembered sites read from `path`.
    pub fn load(path: Option<PathBuf>) -> Self {
        let mut map = HashMap::new();
        let text = path.as_ref().and_then(|p| std::fs::read(p).ok()).unwrap_or_default();
        if let Ok(json) = makepad_strict_json::parse(&text) {
            for entry in json.get("allow").and_then(|a| a.as_arr()).unwrap_or(&[]) {
                let origin = entry.get("origin").and_then(|o| o.as_str()).and_then(canonical_origin);
                let name = entry.get("kind").and_then(|k| k.as_str());
                if let (Some(origin), Some((kind, _))) = (origin, KINDS.iter().find(|k| Some(k.1) == name)) {
                    map.insert((origin, *kind), PermissionScope::AllowOrigin);
                }
            }
        }
        Self { map: Mutex::new(map), path }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, MediaDeviceKind), PermissionScope>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The remembered decision: `AllowOrigin`, `Denied` (blocked this run) or none (ask).
    pub fn get(&self, origin: &str, kind: MediaDeviceKind) -> Option<PermissionScope> { self.lock().get(&(origin.to_string(), kind)).copied() }

    /// Records a decision. `AllowOnce` belongs to the document and is never kept here.
    pub fn set(&self, origin: &str, kind: MediaDeviceKind, scope: PermissionScope) {
        if scope == PermissionScope::AllowOnce { return; }
        let was = self.lock().insert((origin.to_string(), kind), scope);
        if was == Some(PermissionScope::AllowOrigin) || scope == PermissionScope::AllowOrigin { self.save(); }
    }

    /// Grants camera and microphone to `origin` for this run (the testing flags).
    pub fn preset(&self, origin: &str) {
        KINDS.iter().for_each(|(kind, _)| { self.lock().insert((origin.to_string(), *kind), PermissionScope::AllowOrigin); });
    }

    /// Forgets every decision for `origin`, so its next request asks again; whether it had any.
    pub fn revoke_origin(&self, origin: &str) -> bool {
        let mut map = self.lock();
        let (before, was_saved) = (map.len(), map.iter().any(|((o, _), s)| o == origin && *s == PermissionScope::AllowOrigin));
        map.retain(|(o, _), _| o != origin);
        let any = map.len() != before;
        drop(map);
        if was_saved { self.save(); }
        any
    }

    /// Forgets the decision for one kind, so the site's next request for it asks again.
    pub fn reset(&self, origin: &str, kind: MediaDeviceKind) {
        if self.lock().remove(&(origin.to_string(), kind)) == Some(PermissionScope::AllowOrigin) { self.save(); }
    }

    /// Forgets the blocks a dismissed prompt left for the kinds it asked about.
    pub fn forget_denied(&self, origin: &str, audio: bool, video: bool) {
        self.lock().retain(|(o, kind), scope| {
            let asked = (audio && *kind == MediaDeviceKind::AudioInput) || (video && *kind == MediaDeviceKind::VideoInput);
            o != origin || !asked || *scope != PermissionScope::Denied
        });
    }

    /// Whether `origin` has any decision the ⋮ menu could reset.
    pub fn has_any(&self, origin: &str) -> bool {
        self.lock().keys().any(|(o, _)| o == origin)
    }

    /// The remembered sites as written to disk (only "Always allow").
    pub fn to_json(&self) -> String {
        let name = |kind| KINDS.iter().find(|k| k.0 == kind).map_or("", |k| k.1);
        let mut rows: Vec<(String, &str)> = self.lock().iter()
            .filter(|(_, s)| **s == PermissionScope::AllowOrigin).map(|((o, k), _)| (o.clone(), name(*k))).collect();
        rows.sort();
        use makepad_strict_json::{obj, s, Value};
        let allow = rows.into_iter().map(|(o, k)| obj(vec![("origin", s(o)), ("kind", s(k))])).collect();
        let mut out = String::new();
        obj(vec![("allow", Value::Arr(allow))]).write_into(&mut out);
        out
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let json = self.to_json();
        let _ = path.parent().map(std::fs::create_dir_all);
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, path)).is_err() {
            makepad_widgets::log!("browser: the camera and microphone permissions could not be saved");
        }
    }
}

/// WebAudio from the flags: `MAKEPAD_BROWSER_ENABLE_AUDIO=1` or `--enable-web-audio` allow every
/// site (opaque origins too), `MAKEPAD_BROWSER_DISABLE_AUDIO=1` or `--disable-web-audio` turn it
/// off (and win), and `MAKEPAD_BROWSER_AUDIO_ORIGINS=a,b` grants the listed sites. Without flags
/// every site with a real origin has WebAudio (the store's default, the Settings page's switch);
/// the site card or the ⋮ menu turns it off for one site.
pub fn web_audio_from_process() -> (WebAudioPolicy, std::sync::Arc<WebAudioPermissionStore>) {
    let on = |name: &str| std::env::var(name).is_ok_and(|v| !v.is_empty() && v != "0");
    let has = |flag: &str| std::env::args().skip(1).any(|a| a == flag);
    let policy = if on("MAKEPAD_BROWSER_DISABLE_AUDIO") || has("--disable-web-audio") { WebAudioPolicy::Disabled }
        else if on("MAKEPAD_BROWSER_ENABLE_AUDIO") || has("--enable-web-audio") { WebAudioPolicy::AllowAll } else { WebAudioPolicy::PromptPerOrigin };
    let store = std::sync::Arc::new(WebAudioPermissionStore::new());
    store.set_default_allow(policy != WebAudioPolicy::Disabled);
    let listed = std::env::var("MAKEPAD_BROWSER_AUDIO_ORIGINS").unwrap_or_default();
    for origin in listed.split(',').filter_map(canonical_origin) { store.allow_origin(origin); }
    (policy, store)
}

/// `a.test` for `https://a.test`.
pub fn host(origin: &str) -> &str {
    origin.split_once("://").map_or(origin, |(_, h)| h)
}

/// The person's answer on the prompt card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptChoice {
    /// Blocked until the browser quits or the site is reset.
    Block,
    AllowOnce,
    /// Remembered across runs.
    AlwaysAllow,
    /// Esc: this request is refused, nothing is remembered.
    Dismiss,
}

impl PromptChoice {
    pub fn scope(self) -> PermissionScope {
        match self { Self::Block | Self::Dismiss => PermissionScope::Denied, Self::AllowOnce => PermissionScope::AllowOnce, Self::AlwaysAllow => PermissionScope::AllowOrigin }
    }
}

/// One tab's waiting camera / microphone requests: one card per tab and site, however many
/// times the page asked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaPrompt {
    pub origin: String,
    pub audio: bool,
    pub video: bool,
    pub request_ids: Vec<u64>,
}

/// What the prompt card shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaPromptView {
    pub origin: String,
    pub audio: bool,
    pub video: bool,
}

impl MediaPromptView {
    /// "meet.example.test wants to use your camera and microphone".
    pub fn title(&self) -> String {
        let what = match (self.video, self.audio) { (true, true) => "camera and microphone", (true, false) => "camera", _ => "microphone" };
        format!("{} wants to use your {what}", host(&self.origin))
    }
}

impl MediaPrompt {
    /// Adds a request to the tab's card: the same site's requests share it; another site's
    /// (the page navigated, its old requests are gone) replace it.
    pub fn queue(slot: &mut Option<MediaPrompt>, request_id: u64, origin: String, audio: bool, video: bool) {
        match slot {
            Some(p) if p.origin == origin => {
                (p.audio, p.video) = (p.audio || audio, p.video || video);
                if !p.request_ids.contains(&request_id) { p.request_ids.push(request_id); }
            }
            _ => *slot = Some(MediaPrompt { origin, audio, video, request_ids: vec![request_id] }),
        }
    }

    /// The answer to every waiting request.
    pub fn decisions(&self, choice: PromptChoice) -> Vec<PageCommand> {
        let scope = choice.scope();
        self.request_ids.iter()
            .map(|&request_id| PageCommand::MediaPermissionDecision { request_id, audio: scope, video: scope })
            .collect()
    }

    pub fn view(&self) -> MediaPromptView { MediaPromptView { origin: self.origin.clone(), audio: self.audio, video: self.video } }
}

/// One tab's camera, microphone and sound, as the chrome shows them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TabMedia {
    pub capture: makepad_web_renderer::wt::rtc::ActiveCaptureState,
    pub prompt: Option<MediaPromptView>,
    pub audio: TabAudio,
    /// The site's host when it has remembered camera / microphone decisions to reset.
    pub reset_site: Option<String>,
}

/// What a tab's page does with sound right now, from the runtime's signals
/// (`WebAudioBlocked`, `WebAudioActive`, `AudioPlaybackChanged`); cleared when a load starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioActivity {
    /// The page tried WebAudio and its site has no grant.
    pub blocked: bool,
    /// A realtime `AudioContext` runs.
    pub web_audio: bool,
    /// An audible `<audio>` / `<video>` plays.
    pub playing: bool,
}

/// What one tab can do with sound, for the omnibox chip, the tab's speaker and the ⋮ menu.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TabAudio {
    /// The tab's site (canonical origin), empty for a page without one.
    pub origin: String,
    /// WebAudio is on for the site.
    pub web_audio: bool,
    /// The site can be switched (per-site policy and a real origin).
    pub toggleable: bool,
    /// The tab is muted: no media element or `AudioContext` of it is heard.
    pub muted: bool,
    /// The page tried WebAudio without the site's grant.
    pub blocked: bool,
    /// The page makes sound now (a running context or a playing media element).
    pub audible: bool,
}

impl TabAudio {
    pub fn new(policy: WebAudioPolicy, allowed: bool, url: &str, muted: bool) -> Self {
        let origin = canonical_origin(url).filter(|o| o.starts_with("http"));
        let toggleable = policy == WebAudioPolicy::PromptPerOrigin && origin.is_some();
        let web_audio = policy == WebAudioPolicy::AllowAll || (toggleable && allowed);
        Self { origin: origin.unwrap_or_default(), web_audio, toggleable, muted, blocked: false, audible: false }
    }

    /// With what the page does with sound now.
    pub fn with_activity(mut self, activity: AudioActivity) -> Self {
        self.blocked = activity.blocked && self.toggleable && !self.web_audio;
        self.audible = activity.playing || activity.web_audio;
        self
    }

    /// The omnibox chip: "Muted" for a muted tab, "Audio on" while the site has WebAudio,
    /// "Audio blocked" when the page tried WebAudio without it (a press allows it).
    pub fn chip(&self) -> Option<&'static str> {
        if self.muted { Some("Muted") } else if self.web_audio { Some("Audio on") } else if self.blocked { Some("Audio blocked") } else { None }
    }

    /// The tab strip's speaker: shown while the page makes sound, and for a muted tab.
    pub fn speaker(&self) -> bool { self.muted || self.audible }

    /// The ⋮ menu's WebAudio entry; `None` when the site cannot be switched.
    pub fn web_audio_menu(&self) -> Option<String> {
        let verb = if self.web_audio { "Disable" } else { "Enable" };
        self.toggleable.then(|| format!("{verb} WebAudio for {}", host(&self.origin)))
    }

    pub fn mute_menu(&self) -> &'static str { if self.muted { "Unmute tab" } else { "Mute tab" } }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(env: &[(&str, &str)], args: &[&str]) -> RtcFlags {
        let env: Vec<(String, String)> = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        parse_rtc_flags(&|name| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()), &args)
    }

    #[test]
    fn perm_store_defaults_deny_and_persists_allow_origin_only() {
        let dir = std::env::temp_dir().join(format!("browser-media-perm-{}", std::process::id()));
        let path = dir.join("media_permissions.json");
        let _ = std::fs::remove_file(&path);
        let (cam, mic) = (MediaDeviceKind::VideoInput, MediaDeviceKind::AudioInput);
        let store = MediaPermStore::load(Some(path.clone()));
        assert_eq!(store.get("https://a.test", cam), None, "a new site has no grant: it must ask");
        store.set("https://a.test", cam, PermissionScope::AllowOnce);
        assert_eq!(store.get("https://a.test", cam), None, "allow-once is the document's, never the store's");
        store.set("https://a.test", cam, PermissionScope::AllowOrigin);
        store.set("https://a.test", mic, PermissionScope::AllowOrigin);
        store.set("https://b.test", cam, PermissionScope::Denied);
        assert_eq!(store.get("https://b.test", cam), Some(PermissionScope::Denied), "a block holds for the run");

        let reloaded = MediaPermStore::load(Some(path.clone()));
        assert_eq!(reloaded.get("https://a.test", cam), Some(PermissionScope::AllowOrigin), "always-allow persists");
        assert_eq!(reloaded.get("https://b.test", cam), None, "a block is not written to disk");
        assert!(!std::fs::read_to_string(&path).unwrap().contains("b.test"));

        assert!(reloaded.revoke_origin("https://a.test") && !reloaded.has_any("https://a.test"), "revoke clears both kinds");
        assert!(!reloaded.revoke_origin("https://a.test"), "nothing left to revoke");
        let after = MediaPermStore::load(Some(path.clone()));
        assert_eq!((after.get("https://a.test", cam), after.get("https://a.test", mic)), (None, None), "revoke reaches the disk");

        // One card per tab and site; each waiting request gets the answer.
        let mut slot = None;
        MediaPrompt::queue(&mut slot, 1, "https://a.test".into(), false, true);
        MediaPrompt::queue(&mut slot, 2, "https://a.test".into(), true, false);
        let p = slot.clone().unwrap();
        assert_eq!((p.audio, p.video, p.request_ids.clone()), (true, true, vec![1, 2]), "same site merges");
        assert_eq!(p.view().title(), "a.test wants to use your camera and microphone");
        assert_eq!(p.decisions(PromptChoice::Dismiss), vec![
            PageCommand::MediaPermissionDecision { request_id: 1, audio: PermissionScope::Denied, video: PermissionScope::Denied },
            PageCommand::MediaPermissionDecision { request_id: 2, audio: PermissionScope::Denied, video: PermissionScope::Denied },
        ]);
        MediaPrompt::queue(&mut slot, 3, "https://c.test".into(), true, false);
        assert_eq!(slot.unwrap().request_ids, vec![3], "another site's request replaces a navigated page's card");

        // The flags: asking by default, disable wins, listed origins canonical.
        let default = flags(&[], &[]);
        assert_eq!((default.webrtc, default.capture, default.loopback_ice), (WebRtcPolicy::PromptPerOrigin, true, false));
        let cfg = default.rtc_config();
        assert!(cfg.enable_webrtc && cfg.webrtc_policy == WebRtcPolicy::PromptPerOrigin && !cfg.allow_loopback_ice);
        assert_eq!(flags(&[("MAKEPAD_BROWSER_ENABLE_RTC", "1")], &[]).webrtc, WebRtcPolicy::AllowAll);
        let off = flags(&[("MAKEPAD_BROWSER_ENABLE_RTC", "1")], &["--disable-web-rtc", "--allow-rtc-origin=https://x.test"]);
        assert_eq!((off.webrtc, off.capture, off.origins.len()), (WebRtcPolicy::Disabled, false, 0), "disable wins");
        assert!(!off.rtc_config().enable_webrtc);
        let listed = flags(&[("MAKEPAD_BROWSER_RTC_ORIGINS", "HTTP://127.0.0.1:8080/x,null")], &["--allow-loopback-ice"]);
        assert_eq!((listed.origins, listed.loopback_ice), (vec!["http://127.0.0.1:8080".to_string()], true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_audio_chrome_toggle_and_tab_mute_contract() {
        let store = WebAudioPermissionStore::new();
        let policy = WebAudioPolicy::PromptPerOrigin;
        let tab = |muted| TabAudio::new(policy, store.is_allowed(policy, "https://a.test"), "https://a.test/page", muted);
        let off = tab(false);
        assert_eq!((off.chip(), off.speaker()), (None, false), "a site without WebAudio shows nothing");
        assert_eq!(off.web_audio_menu().as_deref(), Some("Enable WebAudio for a.test"));
        store.allow_origin(off.origin.clone());
        let on = tab(false);
        assert_eq!((on.chip(), on.speaker()), (Some("Audio on"), false), "a granted but silent site shows no speaker");
        let sounding = on.clone().with_activity(AudioActivity { web_audio: true, ..Default::default() });
        assert_eq!(sounding.speaker(), true, "a running AudioContext lights the speaker");
        let sounding_after_off = off.clone().with_activity(AudioActivity { web_audio: true, ..Default::default() });
        assert!(sounding_after_off.speaker(), "an already-running AudioContext keeps its speaker if global WebAudio turns off");
        let playing = off.clone().with_activity(AudioActivity { playing: true, ..Default::default() });
        assert_eq!((playing.speaker(), playing.chip()), (true, None), "a playing <video> lights it without WebAudio");
        let blocked = off.clone().with_activity(AudioActivity { blocked: true, ..Default::default() });
        assert_eq!(blocked.chip(), Some("Audio blocked"), "a refused AudioContext shows the blocked chip");
        assert_eq!(on.clone().with_activity(AudioActivity { blocked: true, ..Default::default() }).chip(), Some("Audio on"), "no block once granted");
        assert_eq!(on.web_audio_menu().as_deref(), Some("Disable WebAudio for a.test"));
        assert_eq!(on.mute_menu(), "Mute tab");
        let muted = tab(true);
        assert_eq!((muted.chip(), muted.speaker(), muted.mute_menu()), (Some("Muted"), true, "Unmute tab"), "mute wins the chip");
        assert_eq!(muted.with_activity(AudioActivity { blocked: true, ..Default::default() }).chip(), Some("Muted"));
        store.revoke_origin("https://a.test");
        assert_eq!(tab(true).chip(), Some("Muted"), "a muted tab stays muted when its site loses WebAudio");
        let local = TabAudio::new(policy, false, "data:text/html,x", false);
        assert_eq!((local.web_audio_menu(), local.toggleable), (None, false), "an opaque origin offers no switch");
        let all = TabAudio::new(WebAudioPolicy::AllowAll, false, "https://a.test/", false);
        assert_eq!((all.chip(), all.web_audio_menu()), (Some("Audio on"), None), "the testing flag allows every site");
        let disabled = TabAudio::new(WebAudioPolicy::Disabled, true, "https://a.test/", false);
        assert_eq!((disabled.chip(), disabled.web_audio_menu()), (None, None), "audio disabled: nothing to switch");
    }
}
