//! Interned property keys: strings, symbols and inline array indices.

use crate::token::Kw;
use std::collections::HashMap;
use std::rc::Rc;

/// Interned property key (32-bit).
/// - Bit 31 set: an inline array index `0..=0x7FFF_FFFF`, no allocation.
/// - Bit 31 clear: an index into the `AtomTable`; the first entries are the
///   compile-time constants below (`Atom::LENGTH`, `Atom::PROTOTYPE`, ...).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Atom(pub u32);

impl Atom {
    pub const INDEX_BIT: u32 = 1 << 31;

    #[inline]
    pub const fn from_index(idx: u32) -> Option<Self> {
        if idx < Self::INDEX_BIT {
            Some(Self(idx | Self::INDEX_BIT))
        } else {
            None
        }
    }

    #[inline]
    pub const fn as_index(self) -> Option<u32> {
        if (self.0 & Self::INDEX_BIT) != 0 {
            Some(self.0 & !Self::INDEX_BIT)
        } else {
            None
        }
    }
}

macro_rules! predefined_atoms {
    (strings { $($id:ident => $s:expr,)* } symbols { $($sid:ident => $ss:expr,)* }) => {
        #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
        #[repr(u32)]
        enum Idx { $($id,)* $($sid,)* }
        impl Atom {
            $(pub const $id: Atom = Atom(Idx::$id as u32);)*
            $(pub const $sid: Atom = Atom(Idx::$sid as u32);)*
        }
        const PREDEFINED_STRINGS: &[&str] = &[$($s,)*];
        const PREDEFINED_SYMBOLS: &[&str] = &[$($ss,)*];
    };
}

predefined_atoms! {
    strings {
        EMPTY => "",
        LENGTH => "length",
        PROTOTYPE => "prototype",
        CONSTRUCTOR => "constructor",
        PROTO => "__proto__",
        NAME => "name",
        MESSAGE => "message",
        STACK => "stack",
        THEN => "then",
        NEXT => "next",
        VALUE => "value",
        DONE => "done",
        APPLY => "apply",
        CALL => "call",
        CONSTRUCT => "construct",
        DEFINE_PROPERTY => "defineProperty",
        DELETE_PROPERTY => "deleteProperty",
        GET_OWN_PROPERTY_DESCRIPTOR => "getOwnPropertyDescriptor",
        GET_PROTOTYPE_OF => "getPrototypeOf",
        HAS => "has",
        IS_EXTENSIBLE => "isExtensible",
        OWN_KEYS => "ownKeys",
        PREVENT_EXTENSIONS => "preventExtensions",
        SET_PROTOTYPE_OF => "setPrototypeOf",
        PROXY => "proxy",
        REVOKE => "revoke",
        REFLECT => "Reflect",
        GET => "get",
        SET => "set",
        WRITABLE => "writable",
        ENUMERABLE => "enumerable",
        CONFIGURABLE => "configurable",
        TO_STRING => "toString",
        VALUE_OF => "valueOf",
        TO_JSON => "toJSON",
        ARGUMENTS => "arguments",
        CALLEE => "callee",
        THIS => "this",
        ACTIVE_CTOR => "super.ctor",
        NEW_TARGET => "new.target",
        UNDEFINED => "undefined",
        NULL => "null",
        TRUE => "true",
        FALSE => "false",
        NUMBER => "number",
        STRING => "string",
        BOOLEAN => "boolean",
        SYMBOL => "symbol",
        BIGINT => "bigint",
        OBJECT => "object",
        FUNCTION => "function",
        DEFAULT => "default",
        ANONYMOUS => "anonymous",
        GLOBAL_THIS => "globalThis",
        NAN => "NaN",
        INFINITY => "Infinity",
        INDEX => "index",
        INPUT => "input",
        JOIN => "join",
        DESCRIPTION => "description",
        CAUSE => "cause",
        ERROR => "Error",
        EVAL => "eval",
        LOG => "log",
        STATIC => "static",
        ACCESSOR => "accessor",
        LET => "let",
        USING => "using",
        OF => "of",
        AWAIT => "await",
        YIELD => "yield",
        ASYNC => "async",
        RAW => "raw",
        RETURN => "return",
        THROW => "throw",
        CATCH => "catch",
        FINALLY => "finally",
        RESOLVE => "resolve",
        REJECT => "reject",
        PROMISE => "Promise",
        BUFFER => "buffer",
        BYTE_LENGTH => "byteLength",
        BYTE_OFFSET => "byteOffset",
        BYTES_PER_ELEMENT => "BYTES_PER_ELEMENT",
        SIZE => "size",
        TARGET => "target",
        FROM => "from",
        AS => "as",
        META => "meta",
        MODULE => "Module",
        STAR_DEFAULT => "*default*",
        AGGREGATE_ERROR => "AggregateError",
        ERRORS => "errors",
        LAST_INDEX => "lastIndex",
        SOURCE => "source",
        FLAGS => "flags",
        GLOBAL => "global",
        IGNORE_CASE => "ignoreCase",
        MULTILINE => "multiline",
        DOT_ALL => "dotAll",
        UNICODE => "unicode",
        STICKY => "sticky",
        HAS_INDICES => "hasIndices",
        GROUPS => "groups",
        INDICES => "indices",
        EXEC => "exec",
        TEST => "test",
        USE_STRICT => "use strict",
    }
    symbols {
        SYM_MATCH => "Symbol.match",
        SYM_MATCH_ALL => "Symbol.matchAll",
        SYM_REPLACE => "Symbol.replace",
        SYM_SEARCH => "Symbol.search",
        SYM_SPLIT => "Symbol.split",
        SYM_ITERATOR => "Symbol.iterator",
        SYM_ASYNC_ITERATOR => "Symbol.asyncIterator",
        SYM_HAS_INSTANCE => "Symbol.hasInstance",
        SYM_TO_PRIMITIVE => "Symbol.toPrimitive",
        SYM_TO_STRING_TAG => "Symbol.toStringTag",
        SYM_SPECIES => "Symbol.species",
        SYM_UNSCOPABLES => "Symbol.unscopables",
        SYM_IS_CONCAT_SPREADABLE => "Symbol.isConcatSpreadable",
        SYM_DISPOSE => "Symbol.dispose",
        SYM_ASYNC_DISPOSE => "Symbol.asyncDispose",
    }
}

#[derive(Clone)]
enum AtomEntry {
    Str(Rc<str>),
    Keyword(Kw),
    Utf16(Rc<[u16]>),
    Symbol(Option<Rc<str>>),
    Private(Rc<str>),
}

// One entry per interned name: two words of text and a tag.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Atom>() == 4 && std::mem::size_of::<Option<AtomEntry>>() <= 24);

#[derive(Clone)]
struct Keyword {
    text: Rc<str>,
    atom: Atom,
}

/// Interned names, symbols, and class-private keys in the realm.
#[derive(Clone)]
pub struct AtomTable {
    // Pristine snapshots can share the names and index until the first
    // insertion or collection. Mutable accounting and GC state stay local.
    entries: Rc<Vec<Option<AtomEntry>>>,
    keywords: Vec<Keyword>,
    /// Weak identifier slots shared by lookahead, subsequent scripts and
    /// every lazy reparse using this table. No slot keeps an atom alive.
    identifiers: Box<[Atom]>,
    free: Vec<u32>,
    text_bytes: usize,
    /// Non-zero whenever new atoms have been interned since the last `charge_atoms()`.
    pub(crate) unbilled_bytes: usize,
    pub(crate) safepoint_threshold: Rc<std::cell::Cell<u32>>,
    map: Rc<HashMap<Rc<str>, u32>>,
    map_utf16: HashMap<Rc<[u16]>, u32>,
    /// `Symbol.for` registry (weak-valued: unmarked registered symbols are
    /// unobservable to script and are collected during `sweep`).
    registry: HashMap<Rc<str>, Atom>,
}

impl Default for AtomTable {
    fn default() -> Self {
        Self::new()
    }
}

impl AtomTable {
    pub fn new() -> Self {
        let keywords = Kw::WORDS.iter().map(|&word| Keyword { text: Rc::from(word), atom: Atom::EMPTY }).collect();
        let mut t = AtomTable { entries: Rc::default(), keywords, identifiers: Box::default(), free: Vec::new(), text_bytes: 0, unbilled_bytes: 0, safepoint_threshold: Default::default(), map: Rc::default(), map_utf16: HashMap::new(), registry: HashMap::new() };
        for &s in PREDEFINED_STRINGS {
            if let Some(kw) = Kw::from_str(s) {
                let atom = t.intern_new(t.keywords[kw as usize].text.clone());
                t.keywords[kw as usize].atom = atom;
            } else {
                t.intern_new(Rc::from(s));
            }
        }
        // Other keywords already have text but acquire slots in source order.
        for kw in &t.keywords {
            debug_assert!(!kw.text.is_empty());
            if kw.atom == Atom::EMPTY {
                t.text_bytes += kw.text.len();
                t.unbilled_bytes += kw.text.len();
            }
        }
        t.unbilled_bytes += t.keywords.len() * std::mem::size_of::<Keyword>();
        for s in PREDEFINED_SYMBOLS {
            t.new_symbol(Some(Rc::from(*s)));
        }
        t
    }

    pub(crate) fn keyword(&mut self, kw: Kw) -> Atom {
        let atom = self.keywords[kw as usize].atom;
        if atom != Atom::EMPTY { return atom; }
        self.unbilled_bytes += std::mem::size_of::<Option<AtomEntry>>();
        let atom = self.alloc_slot(AtomEntry::Keyword(kw));
        self.keywords[kw as usize].atom = atom;
        atom
    }

    /// The atom of the property key `s`; a canonical array index such as
    /// `"42"` becomes the inline index atom.
    pub fn intern(&mut self, s: &str) -> Atom {
        self.intern_with(s, || Rc::from(s))
    }

    /// As `intern`, sharing the caller's allocation when the key is new.
    pub fn intern_rc(&mut self, s: &Rc<str>) -> Atom {
        self.intern_with(s, || s.clone())
    }

    #[inline]
    fn inline_or_interned(&self, s: &str) -> Option<Atom> {
        parse_array_index(s).and_then(Atom::from_index).or_else(|| self.map.get(s).copied().map(Atom))
    }

    #[inline]
    fn intern_with(&mut self, s: &str, text: impl FnOnce() -> Rc<str>) -> Atom {
        if let Some(atom) = self.inline_or_interned(s) {
            return atom;
        }
        if let Some(kw) = Kw::from_str(s) { return self.keyword(kw); }
        self.intern_new(text())
    }

    fn intern_new(&mut self, rc: Rc<str>) -> Atom {
        let len = rc.len();
        self.text_bytes += len;
        self.unbilled_bytes += len + std::mem::size_of::<Option<AtomEntry>>() + std::mem::size_of::<(Rc<str>, u32)>();
        let atom = self.alloc_slot(AtomEntry::Str(rc.clone()));
        Rc::make_mut(&mut self.map).insert(rc, atom.0);
        atom
    }

    pub(crate) fn intern_utf16(&mut self, units: &[u16]) -> Atom {
        if crate::wtf16::is_well_formed_utf16(units) {
            return self.intern(&String::from_utf16(units).expect("well-formed utf16"));
        }
        if let Some(&i) = self.map_utf16.get(units) {
            return Atom(i);
        }
        let rc: Rc<[u16]> = Rc::from(units);
        let bytes = rc.len() * 2;
        self.text_bytes += bytes;
        self.unbilled_bytes += bytes + std::mem::size_of::<Option<AtomEntry>>() + std::mem::size_of::<(Rc<[u16]>, u32)>();
        let atom = self.alloc_slot(AtomEntry::Utf16(rc.clone()));
        self.map_utf16.insert(rc, atom.0);
        atom
    }

    pub(crate) fn lookup_utf16(&self, units: &[u16]) -> Option<Atom> {
        self.map_utf16.get(units).copied().map(Atom)
    }

    pub(crate) fn lookup_js(&self, s: crate::wtf16::JsStr<'_>) -> Option<Atom> {
        match s {
            crate::wtf16::JsStr::Utf8(text) => self.lookup(text),
            crate::wtf16::JsStr::Utf16(units) => self.lookup_utf16(units),
        }
    }

    pub(crate) fn as_utf16(&self, a: Atom) -> Option<&Rc<[u16]>> {
        match self.entry(a) {
            Some(AtomEntry::Utf16(u)) => Some(u),
            _ => None,
        }
    }

    /// The lexer has already recognized keywords. A slot can be swept or
    /// reused between parses, so a hit must still name this entire string.
    #[inline]
    pub(crate) fn intern_identifier(&mut self, text: &str) -> Atom {
        const BITS: u32 = 12;
        if self.identifiers.is_empty() {
            self.identifiers = vec![Atom::EMPTY; 1 << BITS].into_boxed_slice();
            self.unbilled_bytes += std::mem::size_of_val(&*self.identifiers);
            self.safepoint_threshold.set(u32::MAX);
        }
        let mut prefix = [0; 8];
        let n = text.len().min(8);
        prefix[..n].copy_from_slice(&text.as_bytes()[..n]);
        let key = u64::from_le_bytes(prefix) ^ (text.len() as u64).rotate_left(32);
        let index = (key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - BITS)) as usize;
        let atom = self.identifiers[index];
        if matches!(self.entries.get(atom.0 as usize), Some(Some(AtomEntry::Str(s))) if &**s == text) { return atom; }
        let atom = self.intern(text);
        self.identifiers[index] = atom;
        atom
    }

    /// Borrowed UTF-8 text of an ordinary interned string atom (zero-alloc).
    #[inline]
    pub(crate) fn as_str(&self, a: Atom) -> Option<&str> {
        match self.entry(a) {
            Some(AtomEntry::Str(s)) => Some(s),
            Some(AtomEntry::Keyword(kw)) => Some(&self.keywords[*kw as usize].text),
            _ => None,
        }
    }

    pub fn new_symbol(&mut self, description: Option<Rc<str>>) -> Atom {
        let len = description.as_ref().map_or(0, |s| s.len());
        self.text_bytes += len;
        self.unbilled_bytes += len + std::mem::size_of::<Option<AtomEntry>>();
        self.alloc_slot(AtomEntry::Symbol(description))
    }

    pub fn new_private(&mut self, name: Rc<str>) -> Atom {
        let len = name.len();
        self.text_bytes += len;
        self.unbilled_bytes += len + std::mem::size_of::<Option<AtomEntry>>();
        self.alloc_slot(AtomEntry::Private(name))
    }

    pub fn is_private(&self, key: Atom) -> bool {
        matches!(self.entry(key), Some(AtomEntry::Private(_)))
    }

    const PREDEFINED_COUNT: usize = PREDEFINED_STRINGS.len() + PREDEFINED_SYMBOLS.len();

    /// Whether `a` is one of the atoms every realm starts with, which are never swept.
    pub(crate) fn is_predefined(a: Atom) -> bool { (a.0 as usize) < Self::PREDEFINED_COUNT }

    /// The text of every predefined atom in id order, symbols last: what
    /// gives a predefined id the same meaning in every table of this build.
    pub(crate) fn predefined_names() -> impl Iterator<Item = &'static str> {
        PREDEFINED_STRINGS.iter().chain(PREDEFINED_SYMBOLS).copied()
    }

    /// Looks up an inline index or already-interned string without allocating.
    pub fn lookup(&self, s: &str) -> Option<Atom> {
        self.inline_or_interned(s).or_else(|| {
            let atom = self.keywords[Kw::from_str(s)? as usize].atom;
            (atom != Atom::EMPTY).then_some(atom)
        })
    }

    /// Zero-allocation lookup for an array index of any size.
    pub fn lookup_index(&self, index: usize) -> Option<Atom> {
        if let Some(a) = u32::try_from(index).ok().and_then(Atom::from_index) {
            return Some(a);
        }
        let mut buf = [0u8; 20];
        let s = crate::js_string::format_usize_buf(index, &mut buf);
        self.map.get(s).copied().map(Atom)
    }

    pub fn len(&self) -> usize { self.entries.len() - self.free.len() }
    pub(crate) fn slot_count(&self) -> usize { self.entries.len() }

    /// Live backing bytes (deterministic, matches `GcHeap::sweep` accounting;
    /// does NOT use `.capacity()`, which would defeat post-spike recovery).
    pub fn estimated_bytes(&self) -> usize {
        self.text_bytes
            + self.len() * std::mem::size_of::<Option<AtomEntry>>()
            + self.keywords.len() * std::mem::size_of::<Keyword>()
            + std::mem::size_of_val(&*self.identifiers)
            + (self.map.len() + self.registry.len()) * std::mem::size_of::<(Rc<str>, u32)>()
            + self.map_utf16.len() * std::mem::size_of::<(Rc<[u16]>, u32)>()
    }

    pub(crate) fn sweep(&mut self, is_live: &dyn Fn(usize) -> bool) {
        let entries = Rc::make_mut(&mut self.entries);
        for (i, slot) in entries.iter_mut().enumerate().skip(Self::PREDEFINED_COUNT) {
            if is_live(i) { continue; }
            match slot.take() {
                Some(AtomEntry::Str(s)) => {
                    self.text_bytes -= s.len();
                    Rc::make_mut(&mut self.map).remove(&s);
                }
                Some(AtomEntry::Keyword(kw)) => self.keywords[kw as usize].atom = Atom::EMPTY,
                Some(AtomEntry::Utf16(u)) => {
                    self.text_bytes -= u.len() * 2;
                    self.map_utf16.remove(&u);
                }
                Some(AtomEntry::Private(s) | AtomEntry::Symbol(Some(s))) => self.text_bytes -= s.len(),
                None | Some(AtomEntry::Symbol(None)) => {}
            }
        }
        self.registry.retain(|_, a| (a.0 as usize) < Self::PREDEFINED_COUNT || is_live(a.0 as usize));
        while entries.len() > Self::PREDEFINED_COUNT && entries.last().is_some_and(Option::is_none) {
            entries.pop();
        }
        self.free.clear();
        for (i, slot) in entries.iter().enumerate().skip(Self::PREDEFINED_COUNT) {
            if slot.is_none() { self.free.push(i as u32); }
        }
        if entries.capacity() > (entries.len() * 4).max(512) { entries.shrink_to_fit(); }
        if self.map.capacity() > (self.map.len() * 4).max(512) { Rc::make_mut(&mut self.map).shrink_to_fit(); }
        if self.free.capacity() > (self.free.len() * 4).max(256) { self.free.shrink_to_fit(); }
        if self.registry.capacity() > (self.registry.len() * 4).max(64) { self.registry.shrink_to_fit(); }
        if self.map_utf16.capacity() > (self.map_utf16.len() * 4).max(64) { self.map_utf16.shrink_to_fit(); }
        self.unbilled_bytes = 0;
    }

    /// `(len, capacity)` of `entries`, `map`, `free` and `map_utf16`.
    #[cfg(test)]
    pub(crate) fn table_sizes(&self) -> [(usize, usize); 4] {
        [
            (self.entries.len(), self.entries.capacity()),
            (self.map.len(), self.map.capacity()),
            (self.free.len(), self.free.capacity()),
            (self.map_utf16.len(), self.map_utf16.capacity()),
        ]
    }

    fn alloc_slot(&mut self, entry: AtomEntry) -> Atom {
        self.safepoint_threshold.set(u32::MAX);
        if let Some(i) = self.free.pop() {
            Rc::make_mut(&mut self.entries)[i as usize] = Some(entry);
            return Atom(i);
        }
        let i = self.entries.len();
        debug_assert!(i < Atom::INDEX_BIT as usize);
        Rc::make_mut(&mut self.entries).push(Some(entry));
        Atom(i as u32)
    }

    fn entry(&self, key: Atom) -> Option<&AtomEntry> {
        if key.as_index().is_some() { return None; }
        let slot = self.entries.get(key.0 as usize)?;
        debug_assert!(slot.is_some(), "use of swept atom {:?}", key);
        slot.as_ref()
    }

    /// `Symbol.for(key)`.
    pub fn symbol_for(&mut self, key: &str) -> Atom {
        if let Some(&a) = self.registry.get(key) {
            return a;
        }
        let rc: Rc<str> = Rc::from(key);
        let a = self.new_symbol(Some(rc.clone()));
        self.registry.insert(rc, a);
        self.unbilled_bytes += std::mem::size_of::<(Rc<str>, u32)>();
        a
    }

    /// `Symbol.keyFor(sym)`.
    pub fn symbol_key_for(&self, sym: Atom) -> Option<Rc<str>> {
        self.registry.iter().find(|(_, a)| **a == sym).map(|(k, _)| k.clone())
    }

    /// Whether `sym` came from `Symbol.for`.
    pub fn is_registered_symbol(&self, sym: Atom) -> bool {
        self.registry.values().any(|a| *a == sym)
    }

    pub fn is_symbol(&self, a: Atom) -> bool {
        a.as_index().is_none() && matches!(self.entry(a), Some(AtomEntry::Symbol(_)))
    }

    pub fn symbol_description(&self, a: Atom) -> Option<Rc<str>> {
        match self.entry(a) {
            Some(AtomEntry::Symbol(d)) => d.clone(),
            _ => None,
        }
    }

    /// The key as text: the string itself, the digits of an index, or the
    /// description of a symbol.
    pub fn to_rc(&self, a: Atom) -> Rc<str> {
        if let Some(i) = a.as_index() {
            return Rc::from(i.to_string());
        }
        match self.entry(a) {
            Some(AtomEntry::Str(s) | AtomEntry::Private(s)) => s.clone(),
            Some(AtomEntry::Keyword(kw)) => self.keywords[*kw as usize].text.clone(),
            Some(AtomEntry::Utf16(u)) => Rc::from(String::from_utf16_lossy(u)),
            Some(AtomEntry::Symbol(d)) => d.clone().unwrap_or_else(|| Rc::from("")),
            None => Rc::from(""),
        }
    }

    /// Includes large indices that cannot use an inline atom.
    pub fn array_index(&self, key: Atom) -> Option<u32> {
        if let Some(i) = key.as_index() {
            return Some(i);
        }
        let AtomEntry::Str(text) = self.entry(key)? else { return None };
        if !matches!(text.as_bytes().first(), Some(b'1'..=b'9')) || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse::<u32>().ok().filter(|&i| i < u32::MAX)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// A canonical array index: decimal digits, no leading zero, below 2^31.
pub fn parse_array_index(s: &str) -> Option<u32> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 10 || (b.len() > 1 && b[0] == b'0') {
        return None;
    }
    let mut v: u64 = 0;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (c - b'0') as u64;
    }
    if v < Atom::INDEX_BIT as u64 {
        Some(v as u32)
    } else {
        None
    }
}

#[test]
fn cloned_names_detach_on_insertion_and_sweep() {
    let mut origin = AtomTable::new();
    let live = origin.intern("sharedName");
    let mut clone = origin.clone();
    assert!(Rc::ptr_eq(&origin.entries, &clone.entries));
    assert!(Rc::ptr_eq(&origin.map, &clone.map));
    clone.sweep(&|_| false);
    assert_eq!(clone.lookup("sharedName"), None);
    assert_eq!(origin.lookup("sharedName"), Some(live));
    let mut other = origin.clone();
    let local = other.intern("otherName");
    assert_eq!(origin.lookup("otherName"), None);
    assert_eq!(other.as_str(local), Some("otherName"));
    assert_eq!(origin.as_str(live), Some("sharedName"));
}
