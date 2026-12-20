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
use crate::storage_broker::{StorageError, StorageOp, StorageValue};
use std::borrow::Cow;
use std::collections::HashSet;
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
        for (url, sheet) in sheets {
            listed(&mut out, fnv(url) << 4 | 4, DevToolsSourceKind::Stylesheet, short_name(url), url.clone(), Cow::Borrowed(&sheet.text));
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

    pub fn devtools_storage_entries(&self, kind: DevToolsStorageKind) -> Vec<(String, String)> {
        let h = &self.host;
        let which = usize::from(kind == DevToolsStorageKind::Session);
        if !matches!(h.page.origin, makepad_web_net::Origin::Tuple { .. }) {
            return h.opaque_storage[which].iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        }
        let result = if let Some(client) = &h.config.storage_client {
            client.request(&h.page.origin, kind, StorageOp::Entries)
        } else {
            let Some(key) = h.storage_key(&h.page.origin) else { return Vec::new() };
            let store = if which == 0 { &h.local_storage } else { &h.session_storage };
            store.access(&key.to_string(), StorageOp::Entries, h.config.storage_quota_bytes)
        };
        match result { Ok(StorageValue::Entries(entries)) => entries, _ => Vec::new() }
    }

    fn edit_storage(&mut self, kind: DevToolsStorageKind, op: StorageOp) -> Result<bool, String> {
        let result = self.host.storage_request(None, kind, op).map_err(|e| match e {
            StorageError::Quota => "Storage quota exceeded", StorageError::Denied => "Storage access denied",
        })?;
        let changed = matches!(result, StorageValue::Changed(true));
        if changed && kind == DevToolsStorageKind::Local { let _ = self.host.local_storage.flush_if_dirty(); }
        Ok(changed)
    }

    pub fn devtools_set_storage_entry(&mut self, kind: DevToolsStorageKind, key: String, value: String) -> Result<(), String> {
        self.edit_storage(kind, StorageOp::Set(key, value)).map(|_| ())
    }

    pub fn devtools_remove_storage_entry(&mut self, kind: DevToolsStorageKind, key: &str) -> bool {
        self.edit_storage(kind, StorageOp::Remove(key.into())).unwrap_or(false)
    }

    pub fn devtools_clear_storage(&mut self, kind: DevToolsStorageKind) { let _ = self.edit_storage(kind, StorageOp::Clear); }
}
