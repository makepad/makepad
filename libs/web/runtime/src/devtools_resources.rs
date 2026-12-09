//! The Sources and Application panels: the texts the shown document was made from, and its
//! `localStorage` and `sessionStorage`.
//!
//! Cost: the document's markup is kept once per navigation (shared with the host for
//! `LoadHtml`, a copy of at most 2 MiB otherwise). Style sheets are read where the page
//! keeps them and inline text from the DOM. External scripts come from the network log:
//! their 64 KiB preview, or their whole text for those fetched after the panel first
//! asked for the list. Listing is O(sources) plus a count of their lines.
#![forbid(unsafe_code)]

use crate::{DevToolsNetState, DevToolsResourceCategory, PageSession};
use makepad_web_dom::Namespace;
use makepad_web_net::Origin;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

/// Bytes of a fetched document's markup the Sources panel keeps.
const MAX_DOCUMENT_BYTES: usize = 2 * 1024 * 1024;

/// A fetched document's markup as the Sources panel keeps it.
pub(crate) fn kept_html(html: &str) -> Arc<str> {
    let mut cut = html.len().min(MAX_DOCUMENT_BYTES);
    while !html.is_char_boundary(cut) { cut -= 1; }
    if cut == html.len() { html.into() } else { format!("{}\n<!-- … the rest is not kept -->\n", &html[..cut]).into() }
}

/// The last path segment of `url`, or the whole of it.
fn short_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.rsplit('/').find(|part| !part.is_empty()).filter(|_| path.contains("://")).unwrap_or(url).to_string()
}

fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevToolsSourceKind { Document, Stylesheet, InlineStyle, Script, InlineScript, Module }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevToolsSourceEntry {
    pub id: u64,
    pub kind: DevToolsSourceKind,
    pub name: String,        // short filename or "<inline #1>"
    pub url: String,
    pub byte_len: usize,
    pub line_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevToolsStorageKind { Local, Session }

fn listed<'a>(out: &mut Vec<(DevToolsSourceEntry, Cow<'a, str>)>, id: u64, kind: DevToolsSourceKind, name: String, url: String, text: Cow<'a, str>) {
    let line_count = if text.is_empty() { 0 } else { text.bytes().filter(|&b| b == b'\n').count() + 1 };
    out.push((DevToolsSourceEntry { id, kind, name, url, byte_len: text.len(), line_count }, text));
}

impl PageSession {
    /// Every source of the shown document with its text: the markup, each `<style>` and
    /// inline `<script>` in tree order, the fetched style sheets by URL, then the fetched
    /// scripts in the order they were asked for. An id stays the same while its source does.
    fn devtools_source_texts(&self) -> Vec<(DevToolsSourceEntry, Cow<'_, str>)> {
        let page = &self.host.page;
        let dom = &page.dom;
        let mut out = Vec::new();
        let address = page.url.to_string();
        if let Some(html) = &page.raw_document_html {
            let name = Some(short_name(&address)).filter(|name| *name != address && name.contains('.')).unwrap_or_else(|| "(index)".into());
            listed(&mut out, 1, DevToolsSourceKind::Document, name, address.clone(), Cow::Borrowed(html));
        }
        let (mut styles, mut scripts) = (0, 0);
        for node in dom.descendants(page.doc) {
            let Some(el) = dom.element_data(node) else { continue };
            let id = u64::from(node.0.get()) << 4;
            if el.tag == "style" {
                styles += 1;
                listed(&mut out, id | 2, DevToolsSourceKind::InlineStyle, format!("<inline #{styles}>"), address.clone(), dom.text_content(node).into());
            } else if el.tag == "script" && el.ns == Namespace::Html && el.attr("src").is_none() {
                let kind = el.attr("type").unwrap_or("").trim().to_ascii_lowercase();
                if !(kind.is_empty() || kind == "module" || kind.contains("javascript") || kind.contains("ecmascript")) { continue; }
                scripts += 1;
                listed(&mut out, id | 3, DevToolsSourceKind::InlineScript, format!("<inline #{scripts}>"), address.clone(), dom.text_content(node).into());
            }
        }
        let mut sheets: Vec<_> = page.sheet_cache.iter().collect();
        sheets.sort_unstable_by_key(|(url, _)| url.as_str());
        for (url, (css, _)) in sheets {
            listed(&mut out, fnv(url) << 4 | 4, DevToolsSourceKind::Stylesheet, short_name(url), url.clone(), Cow::Borrowed(css));
        }
        let log = &self.devtools.net;
        let mut seen = HashSet::new();
        for entry in self.devtools_network_log() {
            let shown = entry.nav_id == self.nav_id.0 && entry.state == DevToolsNetState::Finished;
            if !shown || entry.category != DevToolsResourceCategory::Js || seen.contains(entry.url.as_str()) { continue; }
            // An entry whose text was dropped does not hide a later one that kept it.
            let Some(text) = log.script_text(entry) else { continue };
            seen.insert(entry.url.as_str());
            let kind = if entry.resource_kind == "module" { DevToolsSourceKind::Module } else { DevToolsSourceKind::Script };
            listed(&mut out, entry.id << 4 | 5, kind, short_name(&entry.url), entry.url.clone(), text);
        }
        out
    }

    /// The sources of the shown document. From the first call on, the fetch workers keep
    /// the whole text of the scripts they fetch (up to 2 MiB each); scripts fetched before
    /// that show the first 64 KiB the network log previewed.
    pub fn devtools_sources(&self) -> Vec<DevToolsSourceEntry> {
        self.worker.keep_script_sources();
        self.devtools_source_texts().into_iter().map(|(entry, _)| entry).collect()
    }

    /// The text of source `id` as `devtools_sources` listed it.
    pub fn devtools_source_content(&self, id: u64) -> Option<String> {
        self.devtools_source_texts().into_iter().find(|(entry, _)| entry.id == id).map(|(_, text)| text.into_owned())
    }

    /// Runs `f` on the shown document's storage area: the origin's shared one, or the
    /// document's own for an opaque origin, as `window.localStorage` picks it.
    fn devtools_storage<R>(&mut self, kind: DevToolsStorageKind, f: impl FnOnce(&mut BTreeMap<String, String>, usize) -> (R, bool)) -> R {
        let h = &mut self.host;
        let (which, quota) = (usize::from(kind == DevToolsStorageKind::Session), h.config.storage_quota_bytes);
        if !matches!(h.page.origin, Origin::Tuple { .. }) { return f(&mut h.opaque_storage[which], quota).0; }
        let store = if which == 0 { &h.local_storage } else { &h.session_storage };
        let mut origins = store.lock().unwrap_or_else(|e| e.into_inner());
        let (result, changed) = f(origins.entry(h.page.origin.to_string()).or_default(), quota);
        if changed && which == 0 {
            store.mark_dirty();
            drop(origins);
            let _ = store.flush_if_dirty();
        }
        result
    }

    /// The area's pairs in key order, as script enumerates them.
    pub fn devtools_storage_entries(&self, kind: DevToolsStorageKind) -> Vec<(String, String)> {
        let h = &self.host;
        let which = usize::from(kind == DevToolsStorageKind::Session);
        let pairs = |map: &BTreeMap<String, String>| map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        if !matches!(h.page.origin, Origin::Tuple { .. }) { return pairs(&h.opaque_storage[which]); }
        let store = if which == 0 { &h.local_storage } else { &h.session_storage };
        let origins = store.lock().unwrap_or_else(|e| e.into_inner());
        origins.get(&h.page.origin.to_string()).map(pairs).unwrap_or_default()
    }

    /// `setItem` from the panel, under the same quota as script's; the page sees it at once.
    pub fn devtools_set_storage_entry(
        &mut self,
        kind: DevToolsStorageKind,
        key: String,
        value: String,
    ) -> Result<(), String> {
        self.devtools_storage(kind, |map, quota| {
            let used: usize = map.iter().map(|(k, v)| k.len() + v.len()).sum();
            let previous = map.get(&key).map_or(0, |v| key.len() + v.len());
            if (used - previous).saturating_add(key.len()).saturating_add(value.len()) > quota {
                return (Err("Storage quota exceeded".to_string()), false);
            }
            let changed = map.get(&key) != Some(&value);
            if changed { map.insert(key, value); }
            (Ok(()), changed)
        })
    }

    /// `removeItem`; whether the key was there.
    pub fn devtools_remove_storage_entry(&mut self, kind: DevToolsStorageKind, key: &str) -> bool {
        self.devtools_storage(kind, |map, _| {
            let removed = map.remove(key).is_some();
            (removed, removed)
        })
    }

    /// `clear`, for the shown document's origin only.
    pub fn devtools_clear_storage(&mut self, kind: DevToolsStorageKind) {
        self.devtools_storage(kind, |map, _| {
            let changed = !map.is_empty();
            map.clear();
            ((), changed)
        });
    }
}
