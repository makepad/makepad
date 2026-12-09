//! Clipboard representations travel together: in one reply to a `ClipRead` command, and in the
//! one `ClipSet` command a copy writes them with.
#![forbid(unsafe_code)]

use crate::media::{PackR, PackW};

/// Hard ceiling on packed clipboard payloads (16 MiB payload + 4 KiB framing slack).
pub const MAX_CLIPBOARD_PACK_BYTES: usize = 16 * 1024 * 1024 + 4096;

/// NUL-delimited sentinel keys appended in the trailing loop for backward compatibility:
/// NUL cannot appear in any valid file URL or OS path.
const SENTINEL_RGBA: &str = "\0mkp-rgba\0";
const SENTINEL_MIME: &str = "\0mkp-mime\0";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClipboardData {
    pub text: String,
    /// An HTML fragment (`text/html`), empty when there is none.
    pub html: String,
    /// Markdown source (`text/markdown`), empty when there is none.
    pub markdown: String,
    pub png: Vec<u8>,
    /// Original file URL and its decoded native path (the same path used by file drops).
    pub files: Vec<(String, String)>,
    /// Tightly packed top-down RGBA8 image: `(width, height, rgba_bytes)`.
    pub rgba: Option<(u32, u32, Vec<u8>)>,
    /// Additional MIME representations `(mime_type, payload_bytes)`.
    pub mimes: Vec<(String, Vec<u8>)>,
}

fn valid_rgba(width: u32, height: u32, len: usize) -> bool {
    width > 0
        && height > 0
        && (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            == Some(len)
}

impl ClipboardData {
    pub fn pack(&self) -> Vec<u8> {
        let mut w = PackW::new();
        w.str(&self.text)
            .str(&self.html)
            .str(&self.markdown)
            .bytes(&self.png);
        for (url, path) in &self.files {
            w.str(url).str(path);
        }
        if let Some((width, height, ref rgba)) = self.rgba {
            if valid_rgba(width, height, rgba.len()) {
                w.str(SENTINEL_RGBA).u32(width).u32(height).bytes(rgba);
            }
        }
        for (mime, payload) in &self.mimes {
            if !mime.is_empty() {
                w.str(SENTINEL_MIME).str(mime).bytes(payload);
            }
        }
        w.finish()
    }

    pub fn read(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_CLIPBOARD_PACK_BYTES {
            return None;
        }
        let mut r = PackR::new(bytes);
        let text = r.str();
        let html = r.str();
        let markdown = r.str();
        let png = r.bytes().to_vec();
        let mut files = Vec::new();
        let mut rgba = None;
        let mut mimes = Vec::new();
        while r.ok && !r.at_end() {
            let key = r.str();
            if !r.ok {
                return None;
            }
            match key.as_str() {
                SENTINEL_RGBA => {
                    let width = r.u32();
                    let height = r.u32();
                    let pixels = r.bytes();
                    if !r.ok || !valid_rgba(width, height, pixels.len()) {
                        return None;
                    }
                    rgba = Some((width, height, pixels.to_vec()));
                }
                SENTINEL_MIME => {
                    let mime = r.str();
                    let payload = r.bytes();
                    if !r.ok || mime.is_empty() {
                        return None;
                    }
                    mimes.push((mime, payload.to_vec()));
                }
                _ => {
                    let path = r.str();
                    files.push((key, path));
                }
            }
        }
        r.ok.then_some(Self {
            text,
            html,
            markdown,
            png,
            files,
            rgba,
            mimes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hal_clipboard_pack_read_backward_compat_and_rgba() {
        // 1. Legacy wire format (no rgba / mimes sentinels) decodes identically
        let mut legacy_w = PackW::new();
        legacy_w
            .str("hello")
            .str("<b>hello</b>")
            .str("**hello**")
            .bytes(&[0x89, b'P', b'N', b'G'])
            .str("file:///tmp/a.txt")
            .str("/tmp/a.txt");
        let legacy_bytes = legacy_w.finish();
        let decoded_legacy = ClipboardData::read(&legacy_bytes).expect("legacy read");
        assert_eq!(decoded_legacy.text, "hello");
        assert_eq!(decoded_legacy.html, "<b>hello</b>");
        assert_eq!(decoded_legacy.markdown, "**hello**");
        assert_eq!(decoded_legacy.png, vec![0x89, b'P', b'N', b'G']);
        assert_eq!(
            decoded_legacy.files,
            vec![("file:///tmp/a.txt".into(), "/tmp/a.txt".into())]
        );
        assert_eq!(decoded_legacy.rgba, None);
        assert!(decoded_legacy.mimes.is_empty());
        // Packing a legacy struct without rgba/mimes produces identical bytes
        assert_eq!(decoded_legacy.pack(), legacy_bytes);

        // 2. Extended ClipboardData with rgba + custom MIME round-trips without polluting files
        let rgba_pixels = vec![0x11, 0x22, 0x33, 0xFF, 0x44, 0x55, 0x66, 0xFF]; // 2x1 RGBA8
        let full = ClipboardData {
            text: "copy".into(),
            html: "<i>copy</i>".into(),
            markdown: "*copy*".into(),
            png: vec![1, 2, 3],
            files: vec![("file:///x".into(), "/x".into())],
            rgba: Some((2, 1, rgba_pixels.clone())),
            mimes: vec![
                ("application/x-makepad-node".into(), b"node-1".to_vec()),
                ("text/csv".into(), b"a,b\n1,2".to_vec()),
            ],
        };
        let packed = full.pack();
        let back = ClipboardData::read(&packed).expect("extended read");
        assert_eq!(back, full);
        assert_eq!(back.files.len(), 1);
        assert_eq!(back.rgba, Some((2, 1, rgba_pixels)));
        assert_eq!(back.mimes.len(), 2);

        // 3. Oversized payload (> 16 MiB + 4 KiB) rejected cleanly
        let oversized = vec![0u8; MAX_CLIPBOARD_PACK_BYTES + 1];
        assert!(ClipboardData::read(&oversized).is_none());

        // 4. Bad RGBA dimensions in wire payload rejected cleanly
        let mut bad = PackW::new();
        bad.str("").str("").str("").bytes(&[]);
        bad.str(SENTINEL_RGBA).u32(4).u32(4).bytes(&[0u8; 8]);
        assert!(ClipboardData::read(&bad.finish()).is_none());
    }
}
