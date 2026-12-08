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
    entries: Vec<HistoryEntry>,
    cursor: usize,
}

impl History {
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
        self.entries.get(index)
    }

    pub fn current(&self) -> Option<&HistoryEntry> {
        self.entries.get(self.cursor)
    }

    pub fn current_mut(&mut self) -> Option<&mut HistoryEntry> {
        self.entries.get_mut(self.cursor)
    }

    /// Adds an entry after the shown one, dropping those ahead of it.
    pub fn push(&mut self, entry: HistoryEntry) {
        if !self.entries.is_empty() {
            self.entries.truncate(self.cursor + 1);
        }
        self.entries.push(entry);
        self.cursor = self.entries.len() - 1;
    }

    pub fn go(&mut self, index: usize) {
        if index < self.entries.len() {
            self.cursor = index;
        }
    }

    /// The entries of document `old` are in document `new`: it was loaded again.
    pub fn renumber(&mut self, old: u64, new: u64) {
        for entry in &mut self.entries {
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
