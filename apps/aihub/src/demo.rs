//! A fixed, in-memory preview. No settings, hub, CLI or history file is opened.

use crate::serve::{ClientRow, Phase, Published};
use crate::settings::{Backend, IdleOff, Service, Settings};
use crate::usage::{Limit, Provider, ProviderState, Reading, UsageWindow, POLL_SECONDS};
use crate::usage_history::History;
use crate::view::ViewState;
use makepad_ai_hub_panel::hub_control::{
    Activity, Admission, Catalogue, CatalogueModel, ComputeMode, Get, HubSnapshot,
    KvPrecision, LicenceGate, ModelInfo, ModelKind, ModelState,
};
use std::sync::Arc;

// 19 December at 13:00 on the preview's local clock.
const WALL_TIME: i64 = 1_797_685_200;
pub const EXPANDED: &str = "studio@example.com";
const CHAT: &str = "Qwen 3.8 14B";
const SPEECH: &str = "Whisper Large V3";

pub fn enabled() -> bool {
    std::env::var_os("MAKEPAD_AI_HUB_DEMO").is_some_and(|v| v == "1")
}

pub fn state() -> ViewState {
    let now = (WALL_TIME - i64::from(makepad_civil_time::local_or_utc(WALL_TIME).offset)) as u64;
    let active = |idle_off| Service { on: true, idle_off, auto_off_at: None };
    let settings = Settings {
        claude_lan: active(IdleOff::Hour4),
        codex_lan: active(IdleOff::Hour1),
        claude_intake: Service { on: false, idle_off: IdleOff::Min15, auto_off_at: None },
        local: active(IdleOff::Never),
        ..Settings::default()
    };
    let published = Published {
        phase: Phase::Serving,
        addr: Some(([192, 0, 2, 10], settings.port).into()),
        serving: vec![Backend::ClaudeLan, Backend::CodexLan, Backend::Local],
        local_models: vec![CHAT.into(), SPEECH.into()],
        nodes: vec!["https://192.0.2.21".into(), "https://192.0.2.32".into()],
        clients: vec![
            ClientRow { client: "Studio".into(), addr: "192.0.2.41".into(), app: "Town".into(), requests: 28, ago_ms: 3_000 },
            ClientRow { client: "Notebook".into(), addr: "192.0.2.42".into(), app: "Editor".into(), requests: 7, ago_ms: 123_000 },
        ],
        ..Published::default()
    };
    ViewState {
        settings,
        published,
        snapshot: models(),
        now_ms: now * 1000,
        off_at: vec![(Backend::ClaudeLan, (now + 3 * 3600) * 1000), (Backend::CodexLan, (now + 48 * 60) * 1000)],
        login: Some(true),
        usage: Provider::ALL.into_iter().map(|p| usage(p, now)).collect(),
    }
}

fn models() -> HubSnapshot {
    let model = |id: &str, kind: ModelKind, mb: u64, get: Get| {
        let download_bytes = mb * 1_000_000;
        let disk_bytes = match get {
            Get::OnDisk => download_bytes,
            Get::Downloading { done, .. } => done,
            _ => 0,
        };
        CatalogueModel { id: id.into(), kind, what: kind.what(), download_bytes, disk_bytes, licence: "none".into(), gate: LicenceGate::Open, get }
    };
    let catalogue = Catalogue {
        models: vec![
            model(CHAT, ModelKind::Chat, 7600, Get::OnDisk),
            model("Qwen VL 8B", ModelKind::Vision, 5000, Get::Downloading { done: 3_100_000_000, total: 5_000_000_000 }),
            model(SPEECH, ModelKind::SpeechToText, 3100, Get::OnDisk),
            model("Kokoro 82M", ModelKind::TextToSpeech, 328, Get::NotDownloaded),
            model("Flux Schnell", ModelKind::Image, 6900, Get::Failed("Connection lost".into())),
        ],
        elsewhere: vec![("Qwen 72B".into(), "Needs 48 GiB".into()), ("Flux Dev".into(), "Needs 24 GiB".into())],
        note: None,
    };
    HubSnapshot {
        available: true,
        catalogue: Some(catalogue),
        admission: Some(Admission { open: true, reason: String::new(), mode: ComputeMode::Automatic }),
        models: vec![
            ModelInfo {
                id: CHAT.into(), name: CHAT.into(), kind: ModelKind::Chat, state: ModelState::Loaded,
                context_fit: Some(65536), gpu_mb: 7578, device: "GPU".into(),
            },
            ModelInfo {
                id: SPEECH.into(), name: SPEECH.into(), kind: ModelKind::SpeechToText, state: ModelState::Unloaded,
                context_fit: None, gpu_mb: 0, device: "GPU".into(),
            },
        ],
        gpu_used_mb: 9626,
        gpu_total_mb: 16384,
        chat_model: Some(CHAT.into()),
        context: 32768,
        context_options: vec![8192, 16384, 32768, 65536],
        kv: KvPrecision::Q8,
        activity: vec![Activity { model: CHAT.into(), app: "Town".into(), tokens_per_s: Some(42.0), progress: None, stage: "Generating".into() }],
        ..HubSnapshot::default()
    }
}

fn usage(provider: Provider, now: u64) -> Arc<ProviderState> {
    let (account, plan, checked_at) = match provider {
        Provider::Claude => (Some("design@example.org"), Some("max"), now - 60),
        Provider::Codex => (Some(EXPANDED), Some("pro"), now - 120),
        Provider::Agy => (None, None, now - 240),
    };
    let mut latest = Reading {
        account: account.map(str::to_owned),
        plan: plan.map(str::to_owned),
        reset_credits: (provider == Provider::Codex).then_some(2),
        ..Reading::default()
    };
    let mut history = History::open(None, provider);
    // Sample a week of activity by the hour, with quieter nights and real resets.
    for hours in (0..=168).rev() {
        let at = checked_at - hours * 3600;
        let window = |limit: Limit, period: u64, left: u64, peak: f64| {
            let remaining = (now + left - at) % period;
            let phase = 1.0 - remaining as f64 / period as f64;
            let cycles = if limit == Limit::Week { 7.0 } else { 1.0 };
            let angle = std::f64::consts::TAU * cycles;
            let used = peak * (phase - (angle * phase).sin() / angle);
            UsageWindow {
                name: limit.label().into(), limit: Some(limit), used_percent: Some(used),
                reset_at: Some(at + remaining), reset_text: None,
            }
        };
        latest.windows = match provider {
            Provider::Claude => vec![window(Limit::Session, 18000, 7440, 64.0), window(Limit::Week, 604800, 86400, 97.0), window(Limit::Fable, 604800, 259200, 57.0)],
            Provider::Codex => vec![window(Limit::Session, 18000, 9600, 84.0), window(Limit::Week, 604800, 172800, 95.0)],
            Provider::Agy => vec![window(Limit::Neon, 86400, 32400, 78.0)],
        };
        history.observe(&latest, at);
    }
    // Accounts used before: one whose limits all reset, the others with less headroom.
    let saved: &[(&str, &str, u64, [f64; 3])] = match provider {
        Provider::Claude => &[("research21@example.com", "pro", 26, [71.0, 44.0, 38.0]), ("ops@example.net", "max", 3, [100.0, 92.0, 81.0]), ("archive@example.org", "pro", 240, [35.0, 66.0, 12.0])],
        Provider::Codex => &[("build104@example.com", "plus", 5, [22.0, 31.0, 0.0]), ("review@example.net", "pro", 50, [64.0, 83.0, 0.0]), ("lab@example.org", "plus", 2, [100.0, 100.0, 0.0])],
        Provider::Agy => &[],
    };
    for &(email, plan, hours, used) in saved {
        let at = now - hours * 3600;
        let windows = latest.windows.iter().zip(used).map(|(w, used)| {
            let left = if w.limit == Some(Limit::Session) { 4 * 3600 } else { 5 * 86400 + 7200 };
            UsageWindow { used_percent: Some(used), reset_at: Some(at + left), ..w.clone() }
        }).collect();
        history.observe(&Reading { account: Some(email.into()), plan: Some(plan.into()), windows, ..Reading::default() }, at);
    }
    Arc::new(ProviderState { provider, checked_at, latest, accounts: Arc::new(history.accounts), next_at: checked_at + POLL_SECONDS, ..ProviderState::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_shows_inference_download_and_a_week_of_usage() {
        let st = state();
        let time = makepad_civil_time::local_or_utc((st.now_ms / 1000) as i64);
        assert_eq!((time.month, time.day, time.hour, time.minute), (12, 19, 13, 0));
        let hub = &st.snapshot;
        assert_eq!(hub.activity[0].model, hub.chat_model.as_deref().unwrap());
        let catalogue = &hub.catalogue.as_ref().unwrap().models;
        assert_eq!(catalogue.len(), 5);
        assert!(catalogue.iter().any(|m| matches!(m.get, Get::Downloading { done, total } if done * 100 == total * 62)));
        assert_eq!(st.usage.len(), Provider::ALL.len());
        let codex = st.usage.iter().find(|state| state.provider == Provider::Codex).unwrap();
        assert_eq!(codex.latest.account.as_deref(), Some(EXPANDED));
        let samples = &codex.accounts[0].samples;
        assert_eq!(samples.last().unwrap().at - samples[0].at, 7 * 86400);
        assert_eq!(samples.last().unwrap().week.as_ref().unwrap().used, codex.latest.window(Limit::Week).unwrap().used_percent);
    }
}
