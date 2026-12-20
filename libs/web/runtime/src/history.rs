//! The session history: the entries a page session has been through, a cursor
//! on the shown one, and where each was scrolled to.

use makepad_web_types::Point;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEntry {
    pub url: String,
    pub state_json: Option<String>,
    /// The markup of a page the host handed in (`LoadHtml`), which nothing can
    /// fetch again.
    pub html: Option<Arc<str>>,
    /// The viewport's scroll offset when the entry was left.
    pub scroll: Point,
    /// Entries with the same number are places in one loaded document (its
    /// fragments): going between them fetches nothing.
    pub document: u64,
}

#[derive(Clone, Debug, Default)]
pub struct History {
    pub(crate) entries: Vec<Option<HistoryEntry>>,
    pub(crate) cursor: usize,
    pub(crate) updates: Option<Vec<HistoryUpdate>>,
}

impl History {
    /// Keep joint history indices while withholding other sites' URLs, state and markup.
    /// Only a site copy journals changes back to the browser. Standalone sessions and the
    /// authoritative tab history use the same operations without producing wire traffic.
    pub fn for_site(&self, owns: impl Fn(&str) -> bool) -> Self {
        let entries = self.entries.iter().map(|e| e.as_ref().filter(|e| owns(&e.url)).cloned()).collect();
        Self { entries, cursor: self.cursor, updates: Some(Vec::new()) }
    }

    pub(crate) fn take_updates(&mut self) -> Vec<HistoryUpdate> {
        self.updates.as_mut().map(std::mem::take).unwrap_or_default()
    }

    pub(crate) fn set_entry(&mut self, index: usize, entry: HistoryEntry) {
        if let Some(slot) = self.entries.get_mut(index) {
            if let Some(updates) = &mut self.updates {
                updates.push(HistoryUpdate::Set { index, entry: entry.clone() });
            }
            *slot = Some(entry);
            self.cursor = index;
        }
    }

    pub fn save_scroll(&mut self, document: u64, scroll: Point) {
        if let Some(entry) = self.current_mut().filter(|e| e.document == document && e.scroll != scroll) {
            entry.scroll = scroll;
            if let Some(updates) = &mut self.updates {
                updates.push(HistoryUpdate::Scroll { document, scroll });
            }
        }
    }

    pub fn apply(&mut self, update: HistoryUpdate) {
        match update {
            HistoryUpdate::Push(entry) => self.push(entry),
            HistoryUpdate::Set { index, entry } => self.set_entry(index, entry),
            HistoryUpdate::Go(index) => self.go(index),
            HistoryUpdate::Renumber { old, new } => self.renumber(old, new),
            HistoryUpdate::Scroll { document, scroll } => self.save_scroll(document, scroll),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn get(&self, index: usize) -> Option<&HistoryEntry> {
        self.entries.get(index)?.as_ref()
    }

    pub fn current(&self) -> Option<&HistoryEntry> {
        self.get(self.cursor)
    }

    pub fn current_mut(&mut self) -> Option<&mut HistoryEntry> {
        self.entries.get_mut(self.cursor)?.as_mut()
    }

    /// Adds an entry after the shown one, dropping those ahead of it.
    pub fn push(&mut self, entry: HistoryEntry) {
        if !self.entries.is_empty() {
            self.entries.truncate(self.cursor + 1);
        }
        if let Some(updates) = &mut self.updates { updates.push(HistoryUpdate::Push(entry.clone())); }
        self.entries.push(Some(entry));
        self.cursor = self.entries.len() - 1;
    }

    pub fn go(&mut self, index: usize) {
        if index < self.entries.len() {
            if let Some(updates) = &mut self.updates { updates.push(HistoryUpdate::Go(index)); }
            self.cursor = index;
        }
    }

    /// The entries of document `old` are in document `new`: it was loaded again.
    pub fn renumber(&mut self, old: u64, new: u64) {
        if let Some(updates) = &mut self.updates { updates.push(HistoryUpdate::Renumber { old, new }); }
        for entry in self.entries.iter_mut().flatten() {
            if entry.document == old {
                entry.document = new;
            }
        }
    }

    pub fn can_go_back(&self) -> bool {
        self.cursor > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.cursor + 1 < self.entries.len()
    }
}

#[derive(Clone, Debug)]
pub enum HistoryUpdate {
    Push(HistoryEntry),
    Set { index: usize, entry: HistoryEntry },
    Go(usize),
    Renumber { old: u64, new: u64 },
    Scroll { document: u64, scroll: Point },
}
