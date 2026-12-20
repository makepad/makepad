//! Sniff once, then extend the same buffer only as far as the selected reader needs.
use std::{io::{self, Read}, path::Path};

pub const WINDOW_BYTES: usize = 256 * 1024;
pub const HEX_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreviewKind {
    Image, Svg, Code, Markdown, Text, BinaryHex, ArchiveZip, Audio, Directory, Empty, Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Detection {
    pub kind: PreviewKind,
    pub format: &'static str,
}

fn binary_magic(data: &[u8]) -> Option<&'static str> {
    Some(match data {
        [0x7f, b'E', b'L', b'F', ..] => "ELF",
        [0xcf | 0xce, 0xfa, 0xed, 0xfe, ..] | [0xfe, 0xed, 0xfa, 0xcf | 0xce, ..] => "Mach-O",
        [0x1f, 0x8b, ..] => "Gzip",
        [0x28, 0xb5, 0x2f, 0xfd, ..] => "Zstandard",
        [0x1a, 0x45, 0xdf, 0xa3, ..] => "Matroska / WebM",
        _ if data.starts_with(b"MZ") => "DOS / PE",
        _ if data.starts_with(b"%PDF-") => "PDF",
        _ if data.starts_with(b"SQLite format 3\0") => "SQLite",
        _ if data.starts_with(b"GGUF") => "GGUF",
        _ if data.get(4..8) == Some(b"ftyp") => "MP4 / QuickTime",
        _ if data.get(257..262) == Some(b"ustar") => "Tar",
        _ => return None,
    })
}

// A valid sequence may straddle the end of a read window.
pub(crate) fn utf8_prefix(bytes: &[u8], more: bool) -> Option<&str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(s),
        Err(e) if more && e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).ok(),
        Err(_) => None,
    }
}

pub fn detect(path: &Path, head: &[u8]) -> Detection {
    use PreviewKind::*;
    let found = |kind, format| Detection { kind, format };
    if head.is_empty() {
        return found(Empty, "Empty file");
    }
    if let Some(format) = makepad_image_decode::detect_image_format(head) {
        return found(Image, format);
    }
    if matches!(head, [b'P', b'K', 3, 4, ..] | [b'P', b'K', 5, 6, ..] | [b'P', b'K', 7, 8, ..]) {
        return found(ArchiveZip, "ZIP");
    }
    if makepad_audio_decode::wav::looks_like_wav(head) {
        return found(Audio, "WAV");
    }
    if head.starts_with(b"fLaC") { return found(Audio, "FLAC"); }
    if head.starts_with(b"OggS") { return found(Audio, "Ogg"); }
    if head.starts_with(b"ID3") || matches!(head, [0xff, 0xfb | 0xfa | 0xf3 | 0xf2, ..]) {
        return found(Audio, "MP3");
    }
    if let Some(format) = binary_magic(head) {
        return found(BinaryHex, format);
    }
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    let prefix = utf8_prefix(head, head.len() == HEX_BYTES);
    if let Some(s) = prefix {
        let s = s.trim_start_matches('\u{feff}').trim_start();
        if s.starts_with("<svg") || (s.starts_with('<') && s.contains("<svg")) {
            return found(Svg, "SVG");
        }
    }
    if let Some(format) = makepad_image_decode::detect_image_format_from_path_and_data(path, head) {
        return found(Image, format);
    }
    match ext.as_str() {
        "svg" => return found(Svg, "SVG"),
        "zip" => return found(ArchiveZip, "ZIP"),
        "wav" | "flac" | "ogg" | "mp3" => return found(Audio, "Audio"),
        _ => {}
    }
    if prefix.is_none() || head.iter().any(|&b| matches!(b, 0..=8 | 14..=31 | 127)) {
        return found(BinaryHex, "Binary");
    }
    match ext.as_str() {
        "md" | "markdown" | "mdown" => found(Markdown, "Markdown"),
        "rs" | "splash" | "toml" | "json" | "yaml" | "yml" | "xml" | "html" | "htm"
        | "css" | "c" | "h" | "cpp" | "hpp" | "cc" | "go" | "py" | "js" | "jsx" | "ts"
        | "tsx" | "sh" | "bash" | "zsh" | "swift" | "java" | "rb" | "lua" | "sql"
        | "ron" | "ini" | "cfg" => found(Code, "Source code"),
        _ if head.starts_with(b"#!") || path.file_name().is_some_and(|s| s == "Makefile") => found(Code, "Source code"),
        _ => found(Text, "UTF-8 text"),
    }
}

pub fn size_label(len: u64) -> String {
    for (unit, bytes) in [("GiB", 1 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)] {
        if len >= bytes {
            let n = len as f64 / bytes as f64;
            return if len % bytes == 0 { format!("{n} {unit}") } else { format!("{n:.1} {unit}") };
        }
    }
    format!("{len} B")
}

pub struct Window {
    pub detected: Detection,
    pub bytes: Vec<u8>,
    pub notice: Option<String>,
}

pub fn read_window(path: &Path, reader: &mut impl Read, len: u64) -> io::Result<Window> {
    use PreviewKind::*;
    let mut bytes = Vec::with_capacity(len.min(HEX_BYTES as u64) as usize);
    reader.take(HEX_BYTES as u64).read_to_end(&mut bytes)?;
    let mut detected = detect(path, &bytes);
    if matches!(detected.kind, Text | Code | Markdown) {
        let room = WINDOW_BYTES - bytes.len();
        bytes.reserve(room.min(len.saturating_sub(bytes.len() as u64) as usize));
        reader.take(room as u64).read_to_end(&mut bytes)?;
        if let Some(text) = utf8_prefix(&bytes, len > bytes.len() as u64).filter(|s| !s.contains('\0')) {
            bytes.truncate(text.len());
        } else {
            detected = Detection { kind: BinaryHex, format: "Binary" };
            bytes.truncate(HEX_BYTES);
        }
    }
    let limit = if detected.kind == BinaryHex { HEX_BYTES } else { WINDOW_BYTES };
    let notice = (len > limit as u64 && matches!(detected.kind, Text | Code | Markdown | BinaryHex))
        .then(|| format!("Showing first {} of {}", size_label(limit as u64), size_label(len)));
    Ok(Window { detected, bytes, notice })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_win_over_the_extension() {
        use PreviewKind::*;
        let samples: &[(&[u8], PreviewKind)] = &[
            (b"\x89PNG\r\n\x1a\n", Image), (b"\xff\xd8\xff", Image), (b"GIF89a", Image),
            (b"RIFF....WEBP", Image), (b"<?xml version='1.0'?>\n<svg/>", Svg),
            (b"\x7fELF", BinaryHex), (b"PK\x03\x04", ArchiveZip), (b"RIFF....WAVE", Audio),
            (b"\0\xff\x8a", BinaryHex), ("olá".as_bytes(), Text), (b"", Empty),
        ];
        for &(data, kind) in samples {
            assert_eq!(detect(Path::new("x.txt"), data).kind, kind, "{data:?}");
        }
        assert_eq!(detect(Path::new("MAIN.RS"), b"fn main() {}").kind, Code);
        assert_eq!(detect(Path::new("notes.md"), b"# Hello").kind, Markdown);
        assert_eq!(detect(Path::new("data"), b"\x7fELF").format, "ELF");
    }

    #[test]
    fn bounded_streaming_does_not_probe_beyond_the_window() {
        let len = 500 * 1024 * 1024;
        for (byte, bound) in [(b'x', WINDOW_BYTES), (0, HEX_BYTES)] {
            let mut file = io::repeat(byte).take(len);
            let page = read_window(Path::new("large.log"), &mut file, len).unwrap();
            assert_eq!(len - file.limit(), bound as u64);
            assert_eq!(page.bytes.len(), bound);
            assert_eq!(page.notice.unwrap(), format!("Showing first {} KiB of 500 MiB", bound / 1024));
        }
    }

    #[test]
    fn split_utf8_scalar_stays_text() {
        let mut bytes = vec![b'a'; WINDOW_BYTES - 1];
        bytes.extend_from_slice("🦊".as_bytes());
        let page = read_window(Path::new("x"), &mut bytes.as_slice(), bytes.len() as u64).unwrap();
        assert_eq!(page.detected.kind, PreviewKind::Text);
        assert_eq!(page.bytes.len(), WINDOW_BYTES - 1);
    }
}
