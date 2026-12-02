//! What the looper remembers between launches: `state.txt` in its app data folder.

use std::fmt::Write;
use std::path::PathBuf;

/// The looper's remembered state. A forced (test-run) mute is never part of it.
#[derive(Clone, Debug, PartialEq)]
pub struct State {
    /// The last video that actually began playing.
    pub path: Option<PathBuf>,
    /// 0..=1, default 1.0.
    pub volume: f64,
    pub muted: bool,
    /// Window top-left, in the space `WindowHandle::get_position` reports.
    pub position: Option<(f64, f64)>,
    /// Windowed inner size in points; both at least 64.
    pub size: Option<(f64, f64)>,
    pub fullscreen: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            path: None,
            volume: 1.0,
            muted: false,
            position: None,
            size: None,
            fullscreen: false,
        }
    }
}

impl State {
    /// Line format, one `key value` per line, unknown keys skipped, order free:
    ///   path <rest of line, verbatim>
    ///   volume 0.65
    ///   muted 1
    ///   place <x> <y> <w> <h>
    ///   fullscreen 1
    /// A line that does not parse leaves its field at the default; never an error.
    pub fn parse(text: &str) -> Self {
        let mut state = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once(' ') else { continue };
            match key {
                "path" if !value.is_empty() => state.path = Some(PathBuf::from(value)),
                "volume" => {
                    if let Some(volume) = value.trim().parse::<f64>().ok().filter(|v| v.is_finite()) {
                        state.volume = volume.clamp(0.0, 1.0);
                    }
                }
                "muted" | "fullscreen" => {
                    let flag = match value.trim() {
                        "0" => false,
                        "1" => true,
                        _ => continue,
                    };
                    if key == "muted" { state.muted = flag } else { state.fullscreen = flag }
                }
                "place" => {
                    let mut fields = value.split_whitespace();
                    let mut next = || fields.next()?.parse::<f64>().ok().filter(|v| v.is_finite());
                    if let (Some(x), Some(y), Some(w), Some(h)) = (next(), next(), next(), next()) {
                        if fields.next().is_none() && w >= 64.0 && h >= 64.0 {
                            state.position = Some((x, y));
                            state.size = Some((w, h));
                        }
                    }
                }
                _ => {}
            }
        }
        state
    }

    pub fn serialize(&self) -> String {
        let mut text = String::new();
        if let Some(path) = &self.path {
            writeln!(text, "path {}", path.display()).unwrap();
        }
        writeln!(text, "volume {:.3}", self.volume).unwrap();
        writeln!(text, "muted {}", self.muted as u8).unwrap();
        if let (Some((x, y)), Some((w, h))) = (self.position, self.size) {
            writeln!(text, "place {x} {y} {w} {h}").unwrap();
        }
        writeln!(text, "fullscreen {}", self.fullscreen as u8).unwrap();
        text
    }

    /// A new geometry report folded in. Fullscreen keeps the windowed place to come
    /// back to; a size under 64 points in either axis is ignored.
    pub fn with_geom(&self, position: (f64, f64), size: (f64, f64), fullscreen: bool) -> Self {
        let mut next = self.clone();
        next.fullscreen = fullscreen;
        if !fullscreen && position.0.is_finite() && position.1.is_finite()
            && size.0.is_finite() && size.1.is_finite() && size.0 >= 64.0 && size.1 >= 64.0
        {
            next.position = Some(position);
            next.size = Some(size);
        }
        next
    }
}

/// `state.txt` in the looper's app data folder (a test home's own under `MAKEPAD_TEST_HOME`).
pub fn state_path() -> Option<PathBuf> {
    Some(makepad_widgets::makepad_platform::home::app_data_dir("looper")?.join("state.txt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_and_survives_junk() {
        let state = State {
            path: Some(PathBuf::from("/Volumes/My Disk/vuur haard.mp4")),
            volume: 0.65,
            muted: true,
            position: Some((120.0, 80.0)),
            size: Some((1280.0, 720.0)),
            fullscreen: true,
        };
        assert_eq!(State::parse(&state.serialize()), state, "a full state round-trips, spaces in its path included");
        for text in ["", "garbage\nvolume nan\nplace 1 2"] {
            assert_eq!(State::parse(text), State::default(), "junk reads as the default: {text:?}");
        }
        let parsed = State::parse("volume 7\nunknown key\npath föhn haard.mp4\nmuted 1");
        assert_eq!(parsed.volume, 1.0, "a volume above 1 is clamped");
        assert_eq!(parsed.path, Some(PathBuf::from("föhn haard.mp4")), "a non-ASCII path after an unknown key is still read");
        assert!(parsed.muted, "the lines after an unknown key are still read");
    }

    #[test]
    fn a_fullscreen_window_keeps_its_windowed_place() {
        let window = State::default().with_geom((10.0, 20.0), (800.0, 450.0), false);
        let full = window.with_geom((0.0, 0.0), (2560.0, 1440.0), true);
        assert!(full.fullscreen, "fullscreen is recorded");
        assert_eq!(full.position, Some((10.0, 20.0)), "fullscreen keeps the windowed position");
        assert_eq!(full.size, Some((800.0, 450.0)), "fullscreen keeps the windowed size");
        let restored = full.with_geom((30.0, 40.0), (900.0, 500.0), false);
        assert!(!restored.fullscreen, "leaving fullscreen is recorded");
        assert_eq!(restored.position, Some((30.0, 40.0)), "a new windowed position is taken");
        assert_eq!(restored.size, Some((900.0, 500.0)), "a new windowed size is taken");
        assert_eq!(restored.with_geom((0.0, 0.0), (10.0, 10.0), false), restored, "a size under 64 points is ignored");
    }
}
