//! Command-line URL / engine selection and one-time profile migration.

use crate::tabs;
use crate::webview::EngineMode;
use std::sync::OnceLock;
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();

/// Milliseconds since `main` started (startup measurements).
pub fn uptime_ms() -> u128 {
    START.get_or_init(Instant::now).elapsed().as_millis()
}

/// Microseconds since `main` started (resize tracing).
#[allow(dead_code)]
pub fn uptime_us() -> u128 {
    START.get_or_init(Instant::now).elapsed().as_micros()
}

/// The engine asked for: `--native` or `--cef`, else
/// `MAKEPAD_BROWSER_ENGINE=native|cef`, else whatever the machine has.
pub fn engine_mode() -> EngineMode {
    let flag = std::env::args().skip(1).find_map(|arg| match arg.as_str() {
        "--native" => Some(EngineMode::Native),
        "--cef" => Some(EngineMode::Cef),
        _ => None,
    });
    flag.unwrap_or_else(|| match std::env::var("MAKEPAD_BROWSER_ENGINE").as_deref() {
        Ok("native") => EngineMode::Native,
        Ok("cef") => EngineMode::Cef,
        _ => EngineMode::Auto,
    })
}

/// The `file:` address of a file named on the command line.
fn file_url(arg: &str) -> Option<String> {
    if arg.contains("://") {
        return None;
    }
    let path = std::fs::canonicalize(arg).ok()?;
    let path = path.to_string_lossy().replace('\\', "/");
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    let mut url = String::from(if path.starts_with('/') { "file://" } else { "file:///" });
    for c in path.chars() {
        match c {
            '%' => url.push_str("%25"),
            ' ' => url.push_str("%20"),
            '#' => url.push_str("%23"),
            '?' => url.push_str("%3F"),
            c => url.push(c),
        }
    }
    Some(url)
}

pub(crate) fn diag_enabled_from(args: &[String], env_val: Option<&str>) -> bool {
    args.iter().any(|arg| arg == "--diag") || env_val.is_some_and(|v| !v.is_empty() && v != "0")
}

pub fn diag_enabled() -> bool {
    diag_enabled_from(&std::env::args().skip(1).collect::<Vec<_>>(), std::env::var("MAKEPAD_BROWSER_DIAG").ok().as_deref())
}

pub(crate) fn fps_hud_enabled_from(args: &[String], env_val: Option<&str>) -> bool {
    args.iter().any(|arg| arg == "--fps") || env_val.is_some_and(|v| !v.is_empty() && v != "0")
}

pub fn fps_hud_enabled() -> bool {
    fps_hud_enabled_from(
        &std::env::args().skip(1).collect::<Vec<_>>(),
        std::env::var("MAKEPAD_BROWSER_FPS").ok().as_deref(),
    )
}

/// URLs given on the command line (everything that is not a flag).
pub fn initial_urls() -> Vec<String> {
    initial_urls_from(std::env::args().skip(1))
}

fn initial_urls_from(mut args: impl Iterator<Item = String>) -> Vec<String> {
    let mut urls = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "--cwd" || arg == "--message-format" {
            let _ = args.next();
            continue;
        }
        if arg.starts_with("--") {
            continue;
        }
        urls.push(file_url(&arg).unwrap_or_else(|| tabs::resolve_omnibox(&arg)));
    }
    urls
}

/// The pages keep their profile (cookies, logins) at
/// `~/.makepad-cef/makepad-app-browser` (browser_view's profile for this
/// app). The binary was `browser` before it became `makepad-app-browser`: an
/// existing old profile moves over once, so the rename does not sign the
/// user out of everything. Never over an existing new profile.
#[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
pub fn adopt_renamed_profile() {
    if std::env::var_os("MAKEPAD_HIDE_WINDOWS").is_some() {
        return;
    }
    let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) else {
        return;
    };
    let profiles = std::path::Path::new(&home).join(".makepad-cef");
    let (old, new) = (profiles.join("browser"), profiles.join("makepad-app-browser"));
    if !old.is_dir() || new.exists() {
        return;
    }
    match std::fs::rename(&old, &new) {
        Ok(()) => makepad_widgets::log!("browser: moved the profile {} to {}", old.display(), new.display()),
        Err(err) => makepad_widgets::log!("browser: could not move the profile {} to {}: {err}", old.display(), new.display()),
    }
}

#[cfg(any(target_arch = "wasm32", target_os = "android"))]
pub fn adopt_renamed_profile() {}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fps_flag_and_environment_enable_the_hud() {
        let args = ["--fps".to_string()];
        assert!(fps_hud_enabled_from(&args, Some("0")));
        assert!(initial_urls_from(args.into_iter()).is_empty());
        for v in [None, Some(""), Some("0")] {
            assert!(!fps_hud_enabled_from(&["--fps-extra".into()], v));
        }
        for v in ["1", "on"] {
            assert!(fps_hud_enabled_from(&[], Some(v)));
        }
    }

    #[test]
    fn launch_diag_flag_and_env_parsing() {
        let args = ["--diag".to_string(), "https://example.test/".to_string()];
        assert!(diag_enabled_from(&args, None));
        assert!(diag_enabled_from(&[], Some("1")));
        for v in [None, Some(""), Some("0")] { assert!(!diag_enabled_from(&[], v)); }
        assert_eq!(initial_urls_from(args.into_iter()), ["https://example.test/"]);
    }
}
