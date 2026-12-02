pub mod drop;
pub mod state;
pub mod view;

/// --mute, MAKEPAD_LOOPER_MUTE=1/true/yes, or MAKEPAD_HIDE_WINDOWS=1: a test run is silent.
pub fn wants_mute(args: &[String], env: impl Fn(&str) -> Option<String>) -> bool {
    let truthy = |key: &str| {
        matches!(
            env(key).as_deref().map(str::trim),
            Some("1") | Some("true") | Some("yes")
        )
    };
    args.iter().any(|arg| arg == "--mute")
        || truthy("MAKEPAD_LOOPER_MUTE")
        || truthy("MAKEPAD_HIDE_WINDOWS")
}

/// Fullscreen with the controls hidden and a clip playing: the pointer hides.
pub fn pointer_hidden(fullscreen: bool, controls_shown: bool, has_clip: bool) -> bool {
    fullscreen && !controls_shown && has_clip
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hidden_window_starts_muted() {
        let clip = [String::from("fire.mp4")];
        assert!(!wants_mute(&clip, |_| None), "a plain run has sound");
        assert!(wants_mute(&["--mute".into()], |_| None), "--mute starts silent");
        assert!(!wants_mute(&["--muted".into()], |_| None), "--muted is a different argument");
        for value in ["1", "true", "yes"] {
            assert!(
                wants_mute(&clip, |key| (key == "MAKEPAD_LOOPER_MUTE").then(|| value.into())),
                "MAKEPAD_LOOPER_MUTE={value} starts silent"
            );
        }
        assert!(
            wants_mute(&clip, |key| (key == "MAKEPAD_HIDE_WINDOWS").then(|| "1".into())),
            "a hidden window starts silent"
        );
        assert!(!wants_mute(&clip, |_| Some("0".into())), "zero leaves sound on");
    }

    #[test]
    fn the_pointer_hides_only_fullscreen_with_the_controls_gone() {
        assert!(pointer_hidden(true, false, true), "hide over a fullscreen clip");
        assert!(!pointer_hidden(false, false, true), "show in a window");
        assert!(!pointer_hidden(true, true, true), "show over visible controls");
        assert!(!pointer_hidden(true, false, false), "show when empty");
    }
}
