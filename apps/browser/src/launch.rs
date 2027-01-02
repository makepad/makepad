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

/// The engine asked for: always the pure-Rust native engine by default; CEF is
/// strictly opt-in via `--cef` or `MAKEPAD_BROWSER_ENGINE=cef`.
pub fn engine_mode() -> EngineMode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    engine_mode_from(&args, std::env::var("MAKEPAD_BROWSER_ENGINE").ok().as_deref())
}

pub(crate) fn engine_mode_from(args: &[String], env_val: Option<&str>) -> EngineMode {
    let flag = args.iter().find_map(|arg| match arg.as_str() {
        "--native" => Some(EngineMode::Native),
        "--cef" => Some(EngineMode::Cef),
        _ => None,
    });
    flag.unwrap_or_else(|| match env_val {
        Some("cef") => EngineMode::Cef,
        _ => EngineMode::Native,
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

/// A launch switch: `flag` on the command line, or its variable set to anything but empty or `0`.
pub(crate) fn switch_from(args: &[String], flag: &str, env_val: Option<&str>) -> bool {
    args.iter().any(|arg| arg == flag) || env_val.is_some_and(|v| !v.is_empty() && v != "0")
}

fn switch(flag: &str, var: &str) -> bool {
    switch_from(&std::env::args().skip(1).collect::<Vec<_>>(), flag, std::env::var(var).ok().as_deref())
}

pub fn diag_enabled() -> bool {
    switch("--diag", "MAKEPAD_BROWSER_DIAG")
}

pub fn fps_hud_enabled() -> bool {
    switch("--fps", "MAKEPAD_BROWSER_FPS")
}

/// The native engine's JavaScript and WebAssembly JIT where neither the launch nor the person
/// chose: off. Its optimizing tier speculates, and on MakepadOS its code would run beside the
/// desktop's own; the interpreter is the default until the JIT has proven itself on hostile pages.
pub const JS_JIT_DEFAULT: bool = false;

/// The JIT setting this launch decides, ahead of the person's saved choice: `--no-js-jit` wins over
/// everything, then `--js-jit`, then `MAKEPAD_BROWSER_JIT` (`0` off, anything else on, empty unset).
pub fn js_jit_override() -> Option<bool> {
    js_jit_from(&std::env::args().skip(1).collect::<Vec<_>>(), std::env::var("MAKEPAD_BROWSER_JIT").ok().as_deref())
}

fn js_jit_from(args: &[String], env_val: Option<&str>) -> Option<bool> {
    let flag = |name: &str| args.iter().any(|arg| arg == name);
    if flag("--no-js-jit") { return Some(false); }
    if flag("--js-jit") { return Some(true); }
    env_val.filter(|v| !v.is_empty()).map(|v| v != "0")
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

/// The pages this profile opens with when the launch names none: its `startup-pages` file, one
/// address a line, as the omnibox takes them. Blank lines and `#` lines are left out.
pub fn startup_pages(profile: Option<&std::path::Path>) -> Vec<String> {
    let text = profile.and_then(|dir| std::fs::read_to_string(dir.join("startup-pages")).ok()).unwrap_or_default();
    text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(tabs::resolve_omnibox).collect()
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
    fn a_profile_names_the_pages_it_opens_with() {
        let dir = std::env::temp_dir().join(format!("browser-startup-pages-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(startup_pages(None).is_empty() && startup_pages(Some(&dir)).is_empty());
        std::fs::write(dir.join("startup-pages"), "# mine\n\n  https://example.test/a \r\nhttps://example.test/b\n").unwrap();
        let pages = startup_pages(Some(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(pages, ["https://example.test/a", "https://example.test/b"]);
    }

    #[test]
    fn fps_flag_and_environment_enable_the_hud() {
        let args = ["--fps".to_string()];
        assert!(switch_from(&args, "--fps", Some("0")));
        assert!(initial_urls_from(args.into_iter()).is_empty());
        for v in [None, Some(""), Some("0")] {
            assert!(!switch_from(&["--fps-extra".into()], "--fps", v));
        }
        for v in ["1", "on"] {
            assert!(switch_from(&[], "--fps", Some(v)));
        }
    }

    #[test]
    fn jit_launch_flags_override_the_environment() {
        assert_eq!(js_jit_from(&[], None), None, "no flag leaves it to the saved choice");
        assert_eq!(js_jit_from(&[], Some("")), None);
        assert_eq!(js_jit_from(&[], Some("0")), Some(false));
        assert_eq!(js_jit_from(&[], Some("1")), Some(true));
        assert_eq!(js_jit_from(&["--js-jit".into()], Some("0")), Some(true));
        assert_eq!(js_jit_from(&["--no-js-jit".into()], Some("1")), Some(false));
        let both = ["--js-jit".into(), "--no-js-jit".into()];
        assert_eq!(js_jit_from(&both, None), Some(false));
        assert!(initial_urls_from(both.into_iter()).is_empty());
    }

    #[test]
    fn engine_mode_defaults_to_native() {
        assert_eq!(EngineMode::default(), EngineMode::Native);
        assert_eq!(engine_mode_from(&[], None), EngineMode::Native);
        assert_eq!(engine_mode_from(&[], Some("")), EngineMode::Native);
        assert_eq!(engine_mode_from(&[], Some("auto")), EngineMode::Native);
        assert_eq!(engine_mode_from(&["--native".into()], Some("cef")), EngineMode::Native);
        assert_eq!(engine_mode_from(&["--cef".into()], None), EngineMode::Cef);
        assert_eq!(engine_mode_from(&[], Some("cef")), EngineMode::Cef);
    }

    #[test]
    fn launch_diag_flag_and_env_parsing() {
        let args = ["--diag".to_string(), "https://example.test/".to_string()];
        assert!(switch_from(&args, "--diag", None));
        assert!(!switch_from(&args, "--js-jit", None));
        assert!(switch_from(&[], "--diag", Some("1")));
        for v in [None, Some(""), Some("0")] { assert!(!switch_from(&[], "--diag", v)); }
        assert_eq!(initial_urls_from(args.into_iter()), ["https://example.test/"]);
    }
}
