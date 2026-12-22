//! The apps the desktop opens once it is up: `~/.makepad/wm/autostart`, app ids one per line
//! or comma-separated (`#` starts a comment); an empty file opens none. Without the file, the
//! system image's choice, `MAKEPAD_WM_AUTOSTART` (MakepadOS on an Apple machine names the
//! Browser), else none.

use std::path::{Path, PathBuf};

/// The image's list, for a person who has not chosen one.
pub const IMAGE_ENV: &str = "MAKEPAD_WM_AUTOSTART";

/// The person's list.
pub fn path() -> PathBuf {
    crate::theme::makepad_home().join("wm/autostart")
}

/// The apps to open: the person's list at `file`, else `image`'s.
pub fn apps(file: &Path, image: Option<&str>) -> Vec<String> {
    match std::fs::read_to_string(file) {
        Ok(text) => parse(&text),
        // none kept, or no files to keep one in (the web)
        Err(err) if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::Unsupported) => image.map(parse).unwrap_or_default(),
        Err(err) => {
            makepad_widgets::log!("wm: {} is unreadable ({err}): no app starts with the desktop", file.display());
            Vec::new()
        }
    }
}

/// The app ids of a list, each once, in order.
fn parse(text: &str) -> Vec<String> {
    let mut apps: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.split_once('#').map_or(line, |(kept, _)| kept);
        for id in line.split(',').map(str::trim).filter(|id| !id.is_empty()) {
            if !apps.iter().any(|app| app == id) {
                apps.push(id.to_string());
            }
        }
    }
    apps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_persons_list_beats_the_images() {
        let dir = std::env::temp_dir().join(format!("makepad-wm-autostart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("autostart");
        let _ = std::fs::remove_file(&file);
        // no list of the person's: the image's, else none
        assert_eq!(apps(&file, Some("browser")), ["browser"]);
        assert_eq!(apps(&file, Some(" browser, notes ,browser,")), ["browser", "notes"]);
        assert!(apps(&file, None).is_empty());
        assert!(apps(&file, Some("")).is_empty());
        // an empty list opens none, whatever the image says
        std::fs::write(&file, "").unwrap();
        assert!(apps(&file, Some("browser")).is_empty());
        std::fs::write(&file, "# nothing at startup\n").unwrap();
        assert!(apps(&file, Some("browser")).is_empty());
        // the person's own, in order, each once
        std::fs::write(&file, "terminal\n# the mail\nnotes, clock # two more\n\nterminal\n").unwrap();
        assert_eq!(apps(&file, Some("browser")), ["terminal", "notes", "clock"]);
        // a list that cannot be read opens none
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(apps(&file, Some("browser")).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
