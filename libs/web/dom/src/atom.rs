//! Interned names of the DOM: tag names, attribute names, classes and ids as
//! `AtomId(u32)`.
//!
//! One table keeps every interned string back to back in a single `String`,
//! their start offsets and hashes in two `u32` arrays, and an open-addressed
//! (linear probing) bucket array of atom indices. Interning a new string
//! costs no allocation of its own and the key is stored once. Atom 0 is
//! [`AtomId::NONE`], the empty string; `intern` never returns it, not even
//! for `""`.

#![forbid(unsafe_code)]

use std::sync::OnceLock;

/// Handle of an interned string in a [`DomAtomTable`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AtomId(pub u32);

impl AtomId {
    /// No atom: non-element slots and unknown names. Resolves to `""`.
    pub const NONE: Self = Self(0);

    #[inline]
    pub const fn is_none(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Tag names every table starts with, so their atoms are the same in every
/// table and common pages intern little.
const SEED_TAGS: &[&str] = &[
    "html", "head", "body", "div", "span", "p", "a", "img", "script", "style", "link", "meta", "title",
    "base", "noscript", "input", "button", "form", "label", "select", "option", "optgroup", "textarea",
    "fieldset", "legend", "output", "progress", "meter", "table", "caption", "colgroup", "col", "thead",
    "tbody", "tfoot", "tr", "td", "th", "ul", "ol", "li", "h1", "h2", "h3", "h4", "h5", "h6", "section",
    "article", "header", "footer", "nav", "main", "aside", "svg", "path", "g", "rect", "circle", "ellipse",
    "line", "polyline", "polygon", "text", "tspan", "symbol", "mask", "clipPath", "pattern", "stop",
    "template", "slot", "iframe", "canvas", "video", "audio", "source", "track", "embed", "object", "br",
    "hr", "wbr", "strong", "em", "b", "i", "u", "s", "small", "sub", "sup", "mark", "abbr", "cite", "q",
    "time", "kbd", "var", "samp", "pre", "code", "blockquote", "dl", "dt", "dd", "figure", "figcaption",
    "picture", "dialog", "details", "summary", "menu", "address", "hgroup", "search", "use", "defs",
    "linearGradient", "radialGradient", "filter", "foreignObject", "image", "math",
];

/// Attribute names every table starts with.
const SEED_ATTRS: &[&str] = &[
    "id", "class", "style", "href", "src", "srcset", "sizes", "type", "name", "value", "title", "alt", "rel",
    "media", "width", "height", "disabled", "checked", "selected", "readonly", "required", "multiple",
    "placeholder", "tabindex", "hidden", "dir", "lang", "role", "for", "action", "method", "target",
    "colspan", "rowspan", "open", "slot", "part", "xmlns", "viewBox", "d", "fill", "stroke", "stroke-width",
    "transform", "x", "y", "cx", "cy", "r", "rx", "ry", "x1", "y1", "x2", "y2", "points", "opacity",
    "preserveAspectRatio", "xlink:href", "xml:lang", "charset", "content", "http-equiv", "async", "defer",
    "crossorigin", "integrity", "loading", "decoding", "autocomplete", "autofocus", "maxlength",
    "minlength", "min", "max", "step", "pattern", "label", "download", "nonce", "contenteditable",
    "draggable", "spellcheck", "translate", "inert", "is", "aria-label", "aria-hidden", "aria-expanded",
    "aria-controls", "aria-describedby", "aria-labelledby", "aria-live", "aria-selected", "aria-current",
    "aria-haspopup", "data-ved", "jsaction", "jsname", "jscontroller", "jsmodel", "jsdata", "jslog",
];

/// The seeded table, built once and cloned at exact size into every new table.
static SEEDED: OnceLock<DomAtomTable> = OnceLock::new();

/// 32-bit FNV-1a: fast and well spread over the short names a DOM interns.
#[inline]
fn fnv1a(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in s.as_bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// A string interner for the names of one DOM arena.
#[derive(Clone, Debug)]
pub struct DomAtomTable {
    /// Every interned string, back to back; atom 0 (`NONE`) is empty.
    data: String,
    /// Byte offset of each atom in `data`. Atom `i` ends where atom `i + 1`
    /// starts, the last one at `data.len()`.
    starts: Vec<u32>,
    /// The hash of each atom, so probes and growth never re-read `data`.
    hashes: Vec<u32>,
    /// Atom indices by hash, linear probing; 0 marks an empty bucket. Empty or
    /// a power of two long, at most three quarters full.
    buckets: Vec<u32>,
}

impl Default for DomAtomTable {
    fn default() -> Self {
        Self::new()
    }
}

impl DomAtomTable {
    /// A table seeded with the common HTML/SVG tag and attribute names.
    pub fn new() -> Self {
        SEEDED
            .get_or_init(|| {
                let mut table = Self::empty();
                for name in SEED_TAGS.iter().chain(SEED_ATTRS) {
                    table.intern(name);
                }
                table.shrink_to_fit();
                table
            })
            .clone()
    }

    /// A table holding only [`AtomId::NONE`].
    pub fn empty() -> Self {
        Self { data: String::new(), starts: vec![0], hashes: vec![0], buckets: Vec::new() }
    }

    /// The atom of `s`, interning it on first sight. O(1) amortized; never
    /// [`AtomId::NONE`], also for `""`.
    pub fn intern(&mut self, s: &str) -> AtomId {
        let hash = fnv1a(s);
        if let Some(id) = self.find(s, hash) {
            return id;
        }
        let index = self.starts.len();
        let id = u32::try_from(index).expect("DOM atom table holds at most u32::MAX atoms");
        // Checked before any mutation: the new atom's end must fit too, so the
        // table never holds more than it can address.
        u32::try_from(self.data.len().saturating_add(s.len())).expect("DOM atom table holds at most 4 GiB of names");
        let start = self.data.len() as u32;
        if index.saturating_mul(4) > self.buckets.len().saturating_mul(3) {
            self.grow();
        }
        self.data.push_str(s);
        self.starts.push(start);
        self.hashes.push(hash);
        self.place(id, hash);
        AtomId(id)
    }

    /// The atom of `s` when it is interned. O(1), no allocation.
    #[inline]
    pub fn lookup(&self, s: &str) -> Option<AtomId> {
        self.find(s, fnv1a(s))
    }

    /// The string of an atom; `""` for [`AtomId::NONE`] and unknown ids. O(1).
    #[inline]
    pub fn resolve(&self, id: AtomId) -> &str {
        let i = id.index();
        let Some(&start) = self.starts.get(i) else {
            return "";
        };
        let end = self.starts.get(i + 1).map_or(self.data.len(), |&e| e as usize);
        self.data.get(start as usize..end).unwrap_or("")
    }

    /// The number of interned atoms, [`AtomId::NONE`] left out.
    #[inline]
    pub fn len(&self) -> usize {
        self.starts.len() - 1
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Back to the freshly seeded table (the common HTML/SVG names), at exact
    /// size: the memory of every other atom is returned. Atoms of the old
    /// table that are not seeds become invalid.
    pub fn reset_and_shrink(&mut self) {
        *self = Self::new();
    }

    /// Back to a table holding only [`AtomId::NONE`], with no seeds, returning
    /// all memory. Every earlier atom becomes invalid.
    pub fn clear_and_shrink(&mut self) {
        *self = Self::empty();
    }

    /// Bytes the table has allocated (diagnostics).
    pub fn capacity_bytes(&self) -> usize {
        self.data.capacity() + 4 * (self.starts.capacity() + self.hashes.capacity() + self.buckets.capacity())
    }

    /// Bytes the table uses: the names, the offset and hash arrays and the
    /// bucket array (diagnostics).
    pub fn live_bytes(&self) -> usize {
        self.data.len() + 4 * (self.starts.len() + self.hashes.len() + self.buckets.len())
    }

    fn shrink_to_fit(&mut self) {
        self.data.shrink_to_fit();
        self.starts.shrink_to_fit();
        self.hashes.shrink_to_fit();
        self.buckets.shrink_to_fit();
    }

    fn find(&self, s: &str, hash: u32) -> Option<AtomId> {
        if self.buckets.is_empty() {
            return None;
        }
        let mask = self.buckets.len() - 1;
        let mut at = hash as usize & mask;
        loop {
            let slot = self.buckets[at];
            if slot == 0 {
                return None;
            }
            if self.hashes[slot as usize] == hash && self.resolve(AtomId(slot)) == s {
                return Some(AtomId(slot));
            }
            at = (at + 1) & mask;
        }
    }

    /// Puts atom `id` in the first empty bucket of its probe sequence.
    fn place(&mut self, id: u32, hash: u32) {
        let mask = self.buckets.len() - 1;
        let mut at = hash as usize & mask;
        while self.buckets[at] != 0 {
            at = (at + 1) & mask;
        }
        self.buckets[at] = id;
    }

    /// Doubles the bucket array (16 at least) and places every atom again.
    fn grow(&mut self) {
        let len = (self.buckets.len() * 2).max(16);
        self.buckets = vec![0; len];
        for id in 1..self.starts.len() {
            self.place(id as u32, self.hashes[id]);
        }
    }
}
