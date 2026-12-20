#![deny(unsafe_code)]
//! Register with `makepad_file_preview::script_mod(vm)` after the widget library.
//! Use a PreviewWorker directly for custom presentations, or set a path on
//! QuickLookPane / QuickLookSheet. All file access happens on workers.
pub mod audio;
pub mod detect;
pub mod document;
pub mod picture;
pub mod quarantine;
mod render;
mod sheet;
pub mod summary;
pub mod thumbs;
mod worker;

pub use detect::{PreviewKind, HEX_BYTES, WINDOW_BYTES};
pub use render::*;
pub use sheet::*;
pub use worker::{PreviewResult, PreviewWorker};

use std::{
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

pub enum Content {
    Picture(picture::Picture),
    Text(document::Document),
    Archive(summary::Archive),
    Directory(summary::DirectorySummary),
    Audio(audio::Audio),
    Message(String),
}

pub struct PreviewPayload {
    pub kind: PreviewKind,
    pub len: u64,
    pub subtitle: String,
    pub notice: Option<String>,
    pub content: Content,
}

impl PreviewPayload {
    fn error(error: impl std::fmt::Display) -> Self {
        Self {
            kind: PreviewKind::Error, len: 0, subtitle: "Preview unavailable".into(),
            notice: None, content: Content::Message(error.to_string()),
        }
    }
}

fn check(stale: &dyn Fn() -> bool) -> io::Result<()> {
    if stale() {
        Err(io::Error::new(io::ErrorKind::Interrupted, "Selection changed"))
    } else {
        Ok(())
    }
}

fn extend(reader: &mut impl Read, bytes: &mut Vec<u8>, limit: usize, stale: &dyn Fn() -> bool) -> io::Result<()> {
    while bytes.len() < limit {
        check(stale)?;
        let room = (limit - bytes.len()).min(WINDOW_BYTES);
        if reader.take(room as u64).read_to_end(bytes)? < room { break; }
    }
    Ok(())
}

fn load(path: &Path, stale: &dyn Fn() -> bool) -> io::Result<PreviewPayload> {
    use PreviewKind::*;
    let meta = fs::metadata(path)?;
    if meta.is_dir() {
        let dir = summary::directory(path, stale)?;
        let folders = if dir.folders == 1 { "folder" } else { "folders" };
        let notice = match (dir.partial, dir.entries > dir.children.len()) {
            (true, _) => Some("Partial count and size".into()),
            (_, true) => Some(format!("Showing first {} items", dir.children.len())),
            _ => None,
        };
        return Ok(PreviewPayload {
            kind: Directory, len: dir.bytes,
            subtitle: format!("Folder · {} {folders} · {}", dir.folders, detect::size_label(dir.bytes)),
            notice,
            content: Content::Directory(dir),
        });
    }
    if !meta.is_file() {
        return Err(io::Error::other("Only regular files and directories can be previewed"));
    }
    check(stale)?;
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let detect::Window { detected, mut bytes, mut notice } = detect::read_window(path, &mut file, len)?;
    check(stale)?;
    let kind = detected.kind;
    let format = if kind == Image {
        detected.format.to_ascii_uppercase()
    } else {
        detected.format.to_owned()
    };
    let mut subtitle = format!("{format} · {}", detect::size_label(len));
    let content = match kind {
        Image | Svg => {
            if len > picture::MAX_IMAGE_BYTES as u64 {
                return Err(io::Error::other("Picture exceeds the 96 MiB input budget"));
            }
            extend(&mut file, &mut bytes, picture::MAX_IMAGE_BYTES, stale)?;
            let (picture, details) = picture::decode(path, &bytes, kind == Svg, picture::PREVIEW_EDGE, stale)?;
            subtitle.push_str(&format!(" · {details}"));
            Content::Picture(picture)
        }
        Text | Code | Markdown => {
            let text = String::from_utf8(bytes).map_err(io::Error::other)?;
            Content::Text(document::Document::new(text, kind))
        }
        BinaryHex => Content::Text(document::Document::new(summary::hex_dump(&bytes), kind)),
        ArchiveZip => {
            let listing = summary::archive(&mut file, len, stale)?;
            subtitle.push_str(&format!(" · {} entries", listing.total));
            if listing.entries.len() != listing.total {
                notice = Some(format!("Showing first {} entries", listing.entries.len()));
            }
            Content::Archive(listing)
        }
        Audio => {
            extend(&mut file, &mut bytes, audio::AUDIO_BYTES, stale)?;
            let audio = audio::Audio::decode(&bytes, len, stale)?;
            subtitle.push_str(&format!(" · {} Hz · {} ch · {:.1} s", audio.rate, audio.channels, audio.seconds()));
            if audio.partial { notice = Some("Showing the beginning of the audio".into()); }
            Content::Audio(audio)
        }
        Empty => Content::Message("This file is empty".into()),
        Directory | Error => return Err(io::Error::other("Invalid file type")),
    };
    Ok(PreviewPayload { kind, len, subtitle, notice, content })
}

pub fn script_mod(vm: &mut makepad_widgets::ScriptVm) {
    render::script_mod(vm);
    sheet::script_mod(vm);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, time::Instant};

    #[test]
    fn large_log_and_disk_image_use_only_the_first_window() {
        let path = std::env::temp_dir().join(format!("preview-window-{}.log", std::process::id()));
        let mut file = File::create_new(&path).unwrap();
        file.set_len(500 * 1024 * 1024).unwrap();
        let start = Instant::now();
        let disk = load(&path, &|| false);
        let disk_time = start.elapsed();
        let line = b"2026-01-01 Completed background operation successfully.\n";
        file.write_all(&line.repeat(WINDOW_BYTES.div_ceil(line.len()))).unwrap();
        drop(file);
        let start = Instant::now();
        let log = load(&path, &|| false);
        let log_time = start.elapsed();
        fs::remove_file(path).unwrap();
        eprintln!("500 MiB warm sparse file, read and prepare: binary {disk_time:?}, text {log_time:?}");
        let (disk, log) = (disk.unwrap(), log.unwrap());
        assert_eq!(disk.kind, PreviewKind::BinaryHex);
        assert_eq!(log.kind, PreviewKind::Text);
        assert_eq!(log.notice.as_deref(), Some("Showing first 256 KiB of 500 MiB"));
        let Content::Text(doc) = log.content else { panic!("missing text") };
        assert_eq!(doc.source.len(), WINDOW_BYTES);
    }
}
