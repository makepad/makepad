//! What the settings app and the window manager say about AI wallpapers, on
//! top of the settings protocol in `makepad-wm-api`: actions travel as the
//! `patch_json` of a `SettingsApply`, and the status rides along in the
//! `settings_json` of a `SettingsSnapshot` as one extra field, which readers
//! of plain settings ignore. The window manager, which links this crate, uses
//! these same types.

use makepad_widgets::makepad_micro_serde::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum AiState {
    /// Nothing has asked the AI Hub yet.
    #[default]
    Unknown,
    Ready,
    Generating,
    /// No hub with an installed image model answers.
    Offline,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct GalleryItem {
    pub path: String,
    pub prompt: String,
    pub model: String,
    pub created_unix: u64,
    pub favorite: bool,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct AiStatus {
    pub state: AiState,
    /// Why it is offline or failed.
    pub message: String,
    pub stage: String,
    pub permille: u32,
    /// Installed image models a reachable hub offers.
    pub models: Vec<String>,
    pub gallery: Vec<GalleryItem>,
    /// Where the person's own pictures are kept.
    pub pictures_dir: String,
    /// The desktop's shipped pictures that are not in `pictures_dir`.
    pub shipped: Vec<String>,
    /// The picture the `Theme` source shows; empty for none.
    pub theme_picture: String,
    /// A 4K upscaler is installed on a reachable hub.
    pub upscaler: bool,
}

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub enum AiAction {
    /// Ask the hubs again what they offer.
    Refresh,
    /// Make a wallpaper from the current settings.
    Generate,
    Cancel,
    Favorite { path: String, on: bool },
    Delete { path: String },
}

#[derive(SerJson, DeJson)]
struct ActionEnvelope {
    ai_wallpaper: AiAction,
}

#[derive(SerJson, DeJson)]
struct StatusEnvelope {
    ai_wallpaper: Option<AiStatus>,
}

impl AiAction {
    pub fn to_json(&self) -> String {
        ActionEnvelope { ai_wallpaper: self.clone() }.serialize_json()
    }

    /// `None` for a settings command.
    pub fn from_json(json: &str) -> Option<AiAction> {
        if !json.starts_with("{\"ai_wallpaper\"") {
            return None;
        }
        ActionEnvelope::deserialize_json(json).ok().map(|e| e.ai_wallpaper)
    }
}

impl AiStatus {
    /// Adds this status to a settings document.
    pub fn attach(&self, settings_json: &str) -> String {
        let Some(body) = settings_json.strip_suffix('}') else { return settings_json.to_string() };
        let status = StatusEnvelope { ai_wallpaper: Some(self.clone()) }.serialize_json();
        format!("{body},{}", status.strip_prefix('{').unwrap_or(&status))
    }

    pub fn detach(snapshot_json: &str) -> Option<AiStatus> {
        StatusEnvelope::deserialize_json_lenient(snapshot_json).ok()?.ai_wallpaper
    }
}
