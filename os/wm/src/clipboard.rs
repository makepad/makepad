//! Multi-MIME cross-app clipboard service for MakepadOS WM.
//!
//! Zero external dependencies, `#![forbid(unsafe_code)]`, strictly bounded at 16 MiB total
//! payload per slot with focus-gated domain reads and 64-bit FNV-1a deduplication.
#![forbid(unsafe_code)]

#[cfg(all(feature = "no_std", not(test)))]
use alloc::{string::{String, ToString}, vec::Vec};
use crate::surface::{fnv1a_u64, FNV1A_OFFSET};

/// Hard 16 MiB ceiling across all MIME entries in a single clipboard snapshot.
pub const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of simultaneous MIME representations per slot.
pub const MAX_MIME_ENTRIES: usize = 16;
/// Maximum UTF-8 byte length of any MIME type name.
pub const MAX_MIME_NAME_BYTES: usize = 128;

/// Standard and custom clipboard MIME representations.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ClipboardMime {
    TextPlainUtf8, // "text/plain;charset=utf-8"
    TextHtml,      // "text/html"
    TextMarkdown,  // "text/markdown"
    ImagePng,      // "image/png"
    ImageRgba,     // "application/x-makepad-rgba" (u32 w LE, u32 h LE, RGBA8 pixels)
    UriList,       // "text/uri-list"
    Custom(String),
}

impl ClipboardMime {
    pub fn as_str(&self) -> &str {
        match self {
            Self::TextPlainUtf8 => "text/plain;charset=utf-8",
            Self::TextHtml => "text/html",
            Self::TextMarkdown => "text/markdown",
            Self::ImagePng => "image/png",
            Self::ImageRgba => "application/x-makepad-rgba",
            Self::UriList => "text/uri-list",
            Self::Custom(s) => s.as_str(),
        }
    }

    pub fn parse(s: &str) -> Result<Self, ClipboardError> {
        let trimmed = s.trim();
        if !is_valid_mime_name(trimmed) {
            return Err(ClipboardError::InvalidMime);
        }
        match trimmed {
            "text/plain" | "text/plain;charset=utf-8" | "text/plain; charset=utf-8" => {
                Ok(Self::TextPlainUtf8)
            }
            "text/html" | "text/html;charset=utf-8" => Ok(Self::TextHtml),
            "text/markdown" | "text/markdown;charset=utf-8" => Ok(Self::TextMarkdown),
            "image/png" => Ok(Self::ImagePng),
            "application/x-makepad-rgba" | "image/rgba" => Ok(Self::ImageRgba),
            "text/uri-list" => Ok(Self::UriList),
            other => Ok(Self::Custom(other.to_string())),
        }
    }

    pub fn is_text_utf8(&self) -> bool {
        match self {
            Self::TextPlainUtf8 | Self::TextHtml | Self::TextMarkdown | Self::UriList => true,
            Self::Custom(s) => s.starts_with("text/"),
            Self::ImagePng | Self::ImageRgba => false,
        }
    }
}

fn is_valid_mime_name(s: &str) -> bool {
    if s.is_empty() || s.len() > MAX_MIME_NAME_BYTES {
        return false;
    }
    let Some((ty, rest)) = s.split_once('/') else {
        return false;
    };
    let sub = rest.split(';').next().unwrap_or("");
    if ty.is_empty() || sub.is_empty() {
        return false;
    }
    s.bytes().all(|b| b >= 0x20 && b < 0x7f && b != b'\0')
        && ty.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.'))
        && sub.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.' | b'_'))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardSlot {
    Clipboard,
    PrimarySelection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardOrigin {
    LocalDomain(u32), // surface_id / domain_id
    WmSystem,
    LinuxVmVsock,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardError {
    PayloadTooLarge { size: usize, max: usize },
    TooManyEntries { count: usize, max: usize },
    InvalidMime,
    InvalidUtf8,
    InvalidRgbaDimensions { width: u32, height: u32, payload_len: usize },
    PermissionDenied,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardEntry {
    pub mime: ClipboardMime,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardSnapshot {
    pub generation: u64,
    pub origin: ClipboardOrigin,
    /// 64-bit FNV-1a digest over sorted `(mime, bytes)` pairs for fast anti-echo deduplication.
    pub content_hash: u64,
    pub entries: Vec<ClipboardEntry>,
}

impl ClipboardSnapshot {
    fn empty(generation: u64, origin: ClipboardOrigin) -> Self {
        Self {
            generation,
            origin,
            content_hash: compute_content_hash(&[]),
            entries: Vec::new(),
        }
    }

    pub fn entry(&self, mime: &ClipboardMime) -> Option<&[u8]> {
        self.entries
            .iter()
            .find(|e| &e.mime == mime)
            .map(|e| e.bytes.as_slice())
    }

    pub fn total_bytes(&self) -> usize {
        self.entries.iter().map(|e| e.bytes.len()).sum()
    }
}

/// Encode tightly packed RGBA8 pixels into the `ClipboardMime::ImageRgba` wire format:
/// `[width: u32 LE][height: u32 LE][rgba pixels...]`.
pub fn encode_rgba_payload(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<Vec<u8>, ClipboardError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4));
    if width == 0 || height == 0 || expected != Some(rgba.len()) {
        return Err(ClipboardError::InvalidRgbaDimensions {
            width,
            height,
            payload_len: rgba.len(),
        });
    }
    let total = 8usize
        .checked_add(rgba.len())
        .ok_or(ClipboardError::PayloadTooLarge {
            size: usize::MAX,
            max: MAX_CLIPBOARD_BYTES,
        })?;
    if total > MAX_CLIPBOARD_BYTES {
        return Err(ClipboardError::PayloadTooLarge {
            size: total,
            max: MAX_CLIPBOARD_BYTES,
        });
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(rgba);
    Ok(out)
}

/// Decode and validate a `ClipboardMime::ImageRgba` payload.
pub fn decode_rgba_payload(bytes: &[u8]) -> Result<(u32, u32, &[u8]), ClipboardError> {
    if bytes.len() > MAX_CLIPBOARD_BYTES {
        return Err(ClipboardError::PayloadTooLarge {
            size: bytes.len(),
            max: MAX_CLIPBOARD_BYTES,
        });
    }
    if bytes.len() < 8 {
        return Err(ClipboardError::InvalidRgbaDimensions {
            width: 0,
            height: 0,
            payload_len: bytes.len(),
        });
    }
    let width = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let height = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let pixels = &bytes[8..];
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4));
    if width == 0 || height == 0 || expected != Some(pixels.len()) {
        return Err(ClipboardError::InvalidRgbaDimensions {
            width,
            height,
            payload_len: bytes.len(),
        });
    }
    Ok((width, height, pixels))
}

fn fnv1a_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

/// Deterministic 64-bit FNV-1a digest over sorted `(mime, bytes)` pairs.
pub fn compute_content_hash(entries: &[ClipboardEntry]) -> u64 {
    let mut h = fnv1a_u64(FNV1A_OFFSET, entries.len() as u64);
    for e in entries {
        let name = e.mime.as_str().as_bytes();
        h = fnv1a_u64(h, name.len() as u64);
        h = fnv1a_bytes(h, name);
        h = fnv1a_u64(h, e.bytes.len() as u64);
        h = fnv1a_bytes(h, &e.bytes);
    }
    h
}

/// Multi-slot system clipboard service owned by `makepad-wm`.
#[derive(Clone, Debug)]
pub struct ClipboardService {
    clipboard: ClipboardSnapshot,
    primary: ClipboardSnapshot,
    next_generation: u64,
}

impl Default for ClipboardService {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardService {
    pub fn new() -> Self {
        Self {
            clipboard: ClipboardSnapshot::empty(0, ClipboardOrigin::WmSystem),
            primary: ClipboardSnapshot::empty(0, ClipboardOrigin::WmSystem),
            next_generation: 0,
        }
    }

    fn slot_ref(&self, slot: ClipboardSlot) -> &ClipboardSnapshot {
        match slot {
            ClipboardSlot::Clipboard => &self.clipboard,
            ClipboardSlot::PrimarySelection => &self.primary,
        }
    }

    fn slot_mut(&mut self, slot: ClipboardSlot) -> &mut ClipboardSnapshot {
        match slot {
            ClipboardSlot::Clipboard => &mut self.clipboard,
            ClipboardSlot::PrimarySelection => &mut self.primary,
        }
    }

    /// Atomically replace a clipboard slot. Validates total bytes `<= 16 MiB`, UTF-8 for `text/*`,
    /// and exact `8 + width * height * 4` length for `ImageRgba` (checked multiplication).
    /// Returns `Ok(true)` if content changed (generation advanced), `Ok(false)` if deduplicated.
    pub fn set(
        &mut self,
        slot: ClipboardSlot,
        origin: ClipboardOrigin,
        mut entries: Vec<ClipboardEntry>,
    ) -> Result<bool, ClipboardError> {
        if entries.len() > MAX_MIME_ENTRIES {
            return Err(ClipboardError::TooManyEntries {
                count: entries.len(),
                max: MAX_MIME_ENTRIES,
            });
        }

        let mut total: usize = 0;
        for entry in &entries {
            if let ClipboardMime::Custom(ref name) = entry.mime {
                if !is_valid_mime_name(name) {
                    return Err(ClipboardError::InvalidMime);
                }
            }
            total = total.checked_add(entry.bytes.len()).ok_or(
                ClipboardError::PayloadTooLarge {
                    size: usize::MAX,
                    max: MAX_CLIPBOARD_BYTES,
                },
            )?;
            if total > MAX_CLIPBOARD_BYTES {
                return Err(ClipboardError::PayloadTooLarge {
                    size: total,
                    max: MAX_CLIPBOARD_BYTES,
                });
            }
            if entry.mime.is_text_utf8() && core::str::from_utf8(&entry.bytes).is_err() {
                return Err(ClipboardError::InvalidUtf8);
            }
            if entry.mime == ClipboardMime::ImageRgba {
                decode_rgba_payload(&entry.bytes)?;
            }
        }

        // Canonical sort by MIME so content hashes are order-independent; last duplicate wins.
        entries.sort_by(|a, b| a.mime.as_str().cmp(b.mime.as_str()));
        let mut deduped: Vec<ClipboardEntry> = Vec::with_capacity(entries.len());
        for entry in entries {
            if let Some(last) = deduped.last_mut() {
                if last.mime == entry.mime {
                    *last = entry;
                    continue;
                }
            }
            deduped.push(entry);
        }

        let content_hash = compute_content_hash(&deduped);
        {
            let cur = self.slot_ref(slot);
            if cur.generation > 0 && cur.content_hash == content_hash && cur.entries == deduped {
                return Ok(false);
            }
        }

        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        *self.slot_mut(slot) = ClipboardSnapshot {
            generation,
            origin,
            content_hash,
            entries: deduped,
        };
        Ok(true)
    }

    /// Focus-gated read: `LocalDomain(id)` may read only when `id == focused_surface_id`
    /// or `explicit_paste_grant` is true; `WmSystem` / `LinuxVmVsock` bypass focus check.
    pub fn get(
        &self,
        slot: ClipboardSlot,
        requester: ClipboardOrigin,
        focused_surface_id: Option<u32>,
        explicit_paste_grant: bool,
    ) -> Result<&ClipboardSnapshot, ClipboardError> {
        if let ClipboardOrigin::LocalDomain(id) = requester {
            if !explicit_paste_grant && focused_surface_id != Some(id) {
                return Err(ClipboardError::PermissionDenied);
            }
        }
        Ok(self.slot_ref(slot))
    }

    pub fn list_mimes(&self, slot: ClipboardSlot) -> Vec<ClipboardMime> {
        self.slot_ref(slot)
            .entries
            .iter()
            .map(|e| e.mime.clone())
            .collect()
    }

    pub fn clear(&mut self, slot: ClipboardSlot, origin: ClipboardOrigin) {
        if !self.slot_ref(slot).entries.is_empty() {
            self.next_generation = self.next_generation.wrapping_add(1).max(1);
            let generation = self.next_generation;
            *self.slot_mut(slot) = ClipboardSnapshot::empty(generation, origin);
        }
    }

    pub fn total_bytes(&self, slot: ClipboardSlot) -> usize {
        self.slot_ref(slot).total_bytes()
    }

    pub fn generation(&self, slot: ClipboardSlot) -> u64 {
        self.slot_ref(slot).generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_service_mimes_rgba_16mib_cap_and_focus_gate() {
        let mut svc = ClipboardService::new();

        // Multi-MIME set: text/plain, text/html, image/png, image/rgba
        let rgba_pixels = vec![0xAAu8; 4 * 3 * 4]; // 4x3 RGBA8 = 48 bytes
        let rgba_payload = encode_rgba_payload(4, 3, &rgba_pixels).unwrap();
        let (w, h, px) = decode_rgba_payload(&rgba_payload).unwrap();
        assert_eq!((w, h, px.len()), (4, 3, 48));

        let entries = vec![
            ClipboardEntry {
                mime: ClipboardMime::parse("text/plain").unwrap(),
                bytes: b"hello makepados".to_vec(),
            },
            ClipboardEntry {
                mime: ClipboardMime::parse("text/html").unwrap(),
                bytes: b"<b>hello</b>".to_vec(),
            },
            ClipboardEntry {
                mime: ClipboardMime::parse("image/png").unwrap(),
                bytes: vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
            },
            ClipboardEntry {
                mime: ClipboardMime::parse("image/rgba").unwrap(),
                bytes: rgba_payload.clone(),
            },
        ];

        assert_eq!(
            svc.set(ClipboardSlot::Clipboard, ClipboardOrigin::LocalDomain(7), entries.clone()),
            Ok(true)
        );
        let gen1 = svc.generation(ClipboardSlot::Clipboard);
        assert_eq!(gen1, 1);

        // Identical payload in a different order deduplicates cleanly (Ok(false), generation unchanged)
        let mut reversed = entries.clone();
        reversed.reverse();
        assert_eq!(
            svc.set(ClipboardSlot::Clipboard, ClipboardOrigin::LocalDomain(7), reversed),
            Ok(false)
        );
        assert_eq!(svc.generation(ClipboardSlot::Clipboard), gen1);

        let mimes = svc.list_mimes(ClipboardSlot::Clipboard);
        assert_eq!(mimes.len(), 4);
        assert!(mimes.contains(&ClipboardMime::TextPlainUtf8));
        assert!(mimes.contains(&ClipboardMime::TextHtml));
        assert!(mimes.contains(&ClipboardMime::ImagePng));
        assert!(mimes.contains(&ClipboardMime::ImageRgba));

        // Focus gate: unfocused domain denied; focused domain or explicit paste grant allowed
        assert_eq!(
            svc.get(
                ClipboardSlot::Clipboard,
                ClipboardOrigin::LocalDomain(9),
                Some(7),
                false
            ),
            Err(ClipboardError::PermissionDenied)
        );
        assert_eq!(
            svc.get(
                ClipboardSlot::Clipboard,
                ClipboardOrigin::LocalDomain(9),
                None,
                false
            ),
            Err(ClipboardError::PermissionDenied)
        );
        let snap = svc
            .get(
                ClipboardSlot::Clipboard,
                ClipboardOrigin::LocalDomain(7),
                Some(7),
                false,
            )
            .unwrap();
        assert_eq!(snap.entry(&ClipboardMime::TextPlainUtf8), Some(b"hello makepados".as_slice()));
        assert_eq!(snap.entry(&ClipboardMime::ImageRgba), Some(rgba_payload.as_slice()));

        // Explicit paste grant overrides focus gate
        assert!(svc
            .get(
                ClipboardSlot::Clipboard,
                ClipboardOrigin::LocalDomain(9),
                Some(7),
                true,
            )
            .is_ok());
        // WmSystem and LinuxVmVsock bypass focus gate
        assert!(svc
            .get(ClipboardSlot::Clipboard, ClipboardOrigin::WmSystem, None, false)
            .is_ok());

        // 16 MiB exact succeeds, 16 MiB + 1 byte returns PayloadTooLarge
        let exact_16m = vec![ClipboardEntry {
            mime: ClipboardMime::ImagePng,
            bytes: vec![0u8; MAX_CLIPBOARD_BYTES],
        }];
        assert_eq!(
            svc.set(ClipboardSlot::PrimarySelection, ClipboardOrigin::WmSystem, exact_16m),
            Ok(true)
        );
        assert_eq!(svc.total_bytes(ClipboardSlot::PrimarySelection), MAX_CLIPBOARD_BYTES);

        let over_16m = vec![ClipboardEntry {
            mime: ClipboardMime::ImagePng,
            bytes: vec![0u8; MAX_CLIPBOARD_BYTES + 1],
        }];
        assert_eq!(
            svc.set(ClipboardSlot::Clipboard, ClipboardOrigin::WmSystem, over_16m),
            Err(ClipboardError::PayloadTooLarge {
                size: MAX_CLIPBOARD_BYTES + 1,
                max: MAX_CLIPBOARD_BYTES,
            })
        );

        // Bad RGBA dimensions return InvalidRgbaDimensions (including overflow dimensions)
        let mut bad_rgba = Vec::new();
        bad_rgba.extend_from_slice(&10u32.to_le_bytes());
        bad_rgba.extend_from_slice(&10u32.to_le_bytes());
        bad_rgba.extend_from_slice(&[0u8; 12]);
        assert!(matches!(
            svc.set(
                ClipboardSlot::Clipboard,
                ClipboardOrigin::WmSystem,
                vec![ClipboardEntry {
                    mime: ClipboardMime::ImageRgba,
                    bytes: bad_rgba,
                }]
            ),
            Err(ClipboardError::InvalidRgbaDimensions { width: 10, height: 10, payload_len: 20 })
        ));
        assert!(matches!(
            encode_rgba_payload(u32::MAX, u32::MAX, &[0u8; 4]),
            Err(ClipboardError::InvalidRgbaDimensions { .. })
        ));

        // Invalid UTF-8 in text/* rejected
        assert_eq!(
            svc.set(
                ClipboardSlot::Clipboard,
                ClipboardOrigin::WmSystem,
                vec![ClipboardEntry {
                    mime: ClipboardMime::TextPlainUtf8,
                    bytes: vec![0xff, 0xfe],
                }]
            ),
            Err(ClipboardError::InvalidUtf8)
        );

        // Clear empties slot and advances generation
        svc.clear(ClipboardSlot::Clipboard, ClipboardOrigin::WmSystem);
        assert_eq!(svc.total_bytes(ClipboardSlot::Clipboard), 0);
        assert!(svc.list_mimes(ClipboardSlot::Clipboard).is_empty());
    }
}
