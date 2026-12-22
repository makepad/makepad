//! The bounds one document is held to, and the pictures its host hands in by content id.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

/// How to display a document. The optional dark palette uses sRGB bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorSchemeMode {
    #[default]
    Original,
    /// Prefer the author's dark CSS, adapting light pages to the host's colours.
    AutoDark { surface: [u8; 3], text: [u8; 3], accent: [u8; 3] },
}

/// How much of a document is read. Past a bound the rest is dropped and the document says it
/// was cut ([`crate::SafeDoc::truncated`]); nothing panics or grows without limit.
#[derive(Clone, Debug, PartialEq)]
pub struct StaticHtmlPolicy {
    pub color_scheme: ColorSchemeMode,
    /// HTML source read, in bytes (cut at a character boundary).
    pub max_html_bytes: usize,
    /// Nodes kept after sanitizing, elements and text runs together.
    pub max_dom_nodes: usize,
    /// Element nesting kept; deeper elements give up their element and keep their text.
    pub max_dom_depth: usize,
    /// `<style>` text read, all blocks together.
    pub max_css_bytes: usize,
    /// Inline pictures decoded.
    pub max_inline_images: usize,
    /// Encoded bytes of one inline picture.
    pub max_image_bytes: usize,
    /// Encoded bytes of all inline pictures together.
    pub max_total_image_bytes: usize,
    /// Pixels along either side of one picture.
    pub max_image_dim: u32,
    /// Decoded pixels of all pictures together (four bytes each on the GPU).
    pub max_total_image_pixels: u64,
}

impl StaticHtmlPolicy {
    /// The bounds for untrusted mail and pages: 512 KiB of HTML, 16 000 nodes 64 deep,
    /// 128 KiB of CSS, 64 pictures of at most 4096 px a side in 16 MiB.
    pub fn strict() -> Self {
        Self {
            color_scheme: ColorSchemeMode::Original,
            max_html_bytes: 512 * 1024,
            max_dom_nodes: 16_000,
            max_dom_depth: 64,
            max_css_bytes: 128 * 1024,
            max_inline_images: 64,
            max_image_bytes: 16 * 1024 * 1024,
            max_total_image_bytes: 16 * 1024 * 1024,
            max_image_dim: 4096,
            max_total_image_pixels: 16 * 1024 * 1024,
        }
    }
}

impl Default for StaticHtmlPolicy {
    fn default() -> Self {
        Self::strict()
    }
}

/// Pictures the host already holds in memory, named by content id (a mail part's
/// `Content-ID`), for `<img src="cid:...">`. Nothing else ever resolves an image.
#[derive(Clone, Debug, Default)]
pub struct InlineResources {
    cids: BTreeMap<String, Arc<[u8]>>,
}

impl InlineResources {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the encoded picture `bytes` under `content_id`, with or without its angle brackets
    /// (`<logo@example>` and `logo@example` name the same part). A later part of the same id
    /// replaces an earlier one.
    pub fn insert_cid(&mut self, content_id: &str, bytes: impl Into<Arc<[u8]>>) {
        let id = normalize_cid(content_id);
        if !id.is_empty() {
            self.cids.insert(id.to_owned(), bytes.into());
        }
    }

    /// The picture of a `cid:` reference's id (already without its `cid:`), percent-decoded.
    pub fn get_cid(&self, id: &str) -> Option<&[u8]> {
        self.cids.get(normalize_cid(&percent_decode(id))).map(AsRef::as_ref)
    }

    pub fn len(&self) -> usize {
        self.cids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cids.is_empty()
    }
}

fn normalize_cid(id: &str) -> &str {
    let id = id.trim();
    id.strip_prefix('<').and_then(|s| s.strip_suffix('>')).unwrap_or(id).trim()
}

fn percent_decode(text: &str) -> Cow<'_, str> {
    let Some(mut i) = text.find('%') else { return Cow::Borrowed(text) };
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[..i]);
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Cow::Owned(String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}
