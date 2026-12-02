//! What a file dragged over the looper would do: play, or be refused by name.

use std::path::Path;

pub const VIDEO_EXTENSIONS: [&str; 10] =
    ["mp4", "mkv", "webm", "mov", "m4v", "avi", "ts", "mpg", "mpeg", "m3u8"];

pub fn is_video_path(path: &str) -> bool {
    Path::new(path).extension().and_then(|ext| ext.to_str()).is_some_and(|ext| {
        VIDEO_EXTENSIONS.iter().any(|known| ext.eq_ignore_ascii_case(known))
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum DropVerdict {
    Play { path: String, name: String },
    NotVideo { name: String },
    Unknown,
    #[default]
    Nothing,
}

pub fn verdict<'a>(paths: impl Iterator<Item = &'a str>, saw_non_file: bool) -> DropVerdict {
    let name = |path: &str| Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or(path).to_owned();
    let mut first = None;
    for path in paths {
        if is_video_path(path) {
            return DropVerdict::Play { path: path.to_owned(), name: name(path) };
        }
        first.get_or_insert(path);
    }
    match first {
        Some(path) => DropVerdict::NotVideo { name: name(path) },
        None if saw_non_file => DropVerdict::Nothing,
        None => DropVerdict::Unknown,
    }
}

pub fn overlay_text(v: &DropVerdict) -> Option<String> {
    match v {
        DropVerdict::Play { name, .. } => Some(format!("Play {name}")),
        DropVerdict::NotVideo { name } => Some(format!("{name} is not a video")),
        DropVerdict::Unknown => Some("Drop to play".into()),
        DropVerdict::Nothing => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drop_plays_the_first_video_and_names_what_it_refuses() {
        let cases = [
            (&["a.txt", "fire.MP4", "b.mov"][..], false,
             DropVerdict::Play { path: "fire.MP4".into(), name: "fire.MP4".into() }, Some("Play fire.MP4")),
            (&["/x/notes.pdf"][..], false, DropVerdict::NotVideo { name: "notes.pdf".into() },
             Some("notes.pdf is not a video")),
            (&[][..], false, DropVerdict::Unknown, Some("Drop to play")),
            (&[][..], true, DropVerdict::Nothing, None),
        ];
        for (paths, saw_non_file, expected, text) in cases {
            let actual = verdict(paths.iter().copied(), saw_non_file);
            assert_eq!(actual, expected, "the verdict for {paths:?}, non-file items {saw_non_file}");
            assert_eq!(overlay_text(&actual).as_deref(), text, "the chip text for {paths:?}");
        }
        assert!(!is_video_path("clip"), "a name without an extension is not a video");
        assert!(!is_video_path(".mp4"), "a dotfile has no extension");
        assert!(is_video_path("a.b/fire.WebM"), "the extension is the file's, in any case");
    }
}
