//! [`CompactStr`]: a string for text that is mostly short and mostly stored, not edited.
//!
//! Up to [`CompactStr::INLINE`] bytes live in the value itself. Longer text is one shared
//! `Arc<str>`, or a `&'static str` ([`CompactStr::from_static`]), so a clone never allocates.
//! Appending to long text copies it each time: build it in a `String` and convert it.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::{borrow::Cow, boxed::Box, string::String, sync::Arc};
use core::{borrow::Borrow, cmp::Ordering, fmt, hash::{Hash, Hasher}, mem::{offset_of, size_of}, ops::Deref, ptr, slice};

macro_rules! tags {
    ($($name:ident)*) => {
        /// The last byte of a `CompactStr`, which says what the 23 before it are:
        /// - `B00..=BBF`: text of exactly 24 bytes, of which this is the last. UTF-8 never ends
        ///   in a byte from 0xC0 up, those start a longer sequence or occur nowhere;
        /// - `L0..=L23`: text of that length, zeros behind it;
        /// - `Shared`, `Static`: a `PtrLen`.
        ///
        /// The values from 0xDA up are no tag: enums around a `CompactStr` keep theirs there.
        #[derive(Clone, Copy, PartialEq)]
        #[repr(u8)]
        #[rustfmt::skip]
        enum Tag { $($name),* }

        impl Tag {
            const ALL: &[Tag] = &[$(Tag::$name),*];
        }
    };
}

tags! {
    B00 B01 B02 B03 B04 B05 B06 B07 B08 B09 B0A B0B B0C B0D B0E B0F
    B10 B11 B12 B13 B14 B15 B16 B17 B18 B19 B1A B1B B1C B1D B1E B1F
    B20 B21 B22 B23 B24 B25 B26 B27 B28 B29 B2A B2B B2C B2D B2E B2F
    B30 B31 B32 B33 B34 B35 B36 B37 B38 B39 B3A B3B B3C B3D B3E B3F
    B40 B41 B42 B43 B44 B45 B46 B47 B48 B49 B4A B4B B4C B4D B4E B4F
    B50 B51 B52 B53 B54 B55 B56 B57 B58 B59 B5A B5B B5C B5D B5E B5F
    B60 B61 B62 B63 B64 B65 B66 B67 B68 B69 B6A B6B B6C B6D B6E B6F
    B70 B71 B72 B73 B74 B75 B76 B77 B78 B79 B7A B7B B7C B7D B7E B7F
    B80 B81 B82 B83 B84 B85 B86 B87 B88 B89 B8A B8B B8C B8D B8E B8F
    B90 B91 B92 B93 B94 B95 B96 B97 B98 B99 B9A B9B B9C B9D B9E B9F
    BA0 BA1 BA2 BA3 BA4 BA5 BA6 BA7 BA8 BA9 BAA BAB BAC BAD BAE BAF
    BB0 BB1 BB2 BB3 BB4 BB5 BB6 BB7 BB8 BB9 BBA BBB BBC BBD BBE BBF
    L0 L1 L2 L3 L4 L5 L6 L7 L8 L9 L10 L11 L12 L13 L14 L15
    L16 L17 L18 L19 L20 L21 L22 L23
    Shared Static
}

const _: () = {
    let mut at = 0;
    while at < Tag::ALL.len() {
        assert!(Tag::ALL[at] as usize == at);
        at += 1;
    }
    assert!(Tag::BBF as u8 == 0xBF && Tag::L0 as u8 == 0xC0 && Tag::Static as u8 == 0xD9);
};

impl Tag {
    /// # Safety
    /// `byte` is at most `Tag::Static`.
    const unsafe fn from_byte(byte: u8) -> Self {
        // SAFETY: `Tag` is `repr(u8)` and has every value up to `Static` (asserted above).
        unsafe { core::mem::transmute::<u8, Tag>(byte) }
    }
}

const HEAD: usize = CompactStr::INLINE - 1;

/// The parts of a `*const str`. Packed, so that `Tag` fits behind it; a pointer stays a pointer
/// and keeps its provenance.
#[derive(Clone, Copy)]
#[repr(C, packed)]
struct PtrLen {
    ptr: *const u8,
    len: usize,
    _zero: [u8; HEAD - 2 * size_of::<usize>()],
}

/// Both fields fill all of it: no byte is ever uninitialized.
#[derive(Clone, Copy)]
#[repr(C)]
union Head {
    text: [u8; HEAD],
    long: PtrLen,
}

/// A string of 24 bytes: short text inline, longer text behind one shared allocation or static.
///
/// Invariants, by `tag`:
/// - `B00..=BBF`: all 24 bytes of the value are one valid UTF-8 string;
/// - `L0..=L23`: the first 0 to 23 bytes are;
/// - `Shared`: `head.long` is from `Arc::<str>::into_raw`, and the value owns one strong count;
/// - `Static`: `head.long` is a `&'static str`.
///
/// The last two are always longer than `INLINE`.
#[repr(C, align(8))]
pub struct CompactStr {
    head: Head,
    tag: Tag,
}

const _: () = {
    assert!(size_of::<CompactStr>() == 24 && offset_of!(CompactStr, head) == 0 && offset_of!(CompactStr, tag) == 23);
    assert!(size_of::<PtrLen>() == HEAD && size_of::<Head>() == HEAD);
    assert!(size_of::<Option<CompactStr>>() == 24 && size_of::<Option<Option<CompactStr>>>() == 24);
};

// SAFETY: the value is plain bytes, a `&'static str` or an `Arc<str>`; each is `Send` and `Sync`.
unsafe impl Send for CompactStr {}
// SAFETY: as for `Send`; nothing changes behind a `&CompactStr` but the `Arc`'s atomic count.
unsafe impl Sync for CompactStr {}

impl CompactStr {
    /// The most bytes a value holds without an allocation.
    pub const INLINE: usize = 24;

    pub const fn new() -> Self {
        Self { head: Head { text: [0; HEAD] }, tag: Tag::L0 }
    }

    /// `text` without an allocation at any length: inline when it fits, else the static itself.
    pub const fn from_static(text: &'static str) -> Self {
        if text.len() <= Self::INLINE {
            return Self::inline(text, "");
        }
        // SAFETY: a `&'static str`, and longer than `INLINE`.
        unsafe { Self::long(text, Tag::Static) }
    }

    /// `text` inline, or None when it is too long for that.
    pub const fn try_inline(text: &str) -> Option<Self> {
        if text.len() <= Self::INLINE { Some(Self::inline(text, "")) } else { None }
    }

    /// `start` and then `end`. Panics when they do not fit.
    const fn inline(start: &str, end: &str) -> Self {
        let len = start.len() + end.len();
        let mut bytes = [0; Self::INLINE];
        let (to_start, rest) = bytes.split_at_mut(start.len());
        to_start.copy_from_slice(start.as_bytes());
        rest.split_at_mut(end.len()).0.copy_from_slice(end.as_bytes());
        let [text @ .., last] = bytes;
        let tag = if len == Self::INLINE { last } else { Tag::L0 as u8 + len as u8 };
        // SAFETY: a length tag is at most `L23`. `last` is the last byte of two whole `str`s,
        // so of valid UTF-8, and at most 0xBF.
        Self { head: Head { text }, tag: unsafe { Tag::from_byte(tag) } }
    }

    /// # Safety
    /// `tag` is `Shared` or `Static`, and `text` is what its invariant asks for.
    const unsafe fn long(text: *const str, tag: Tag) -> Self {
        let bytes = text as *const [u8];
        let long = PtrLen { ptr: bytes as *const u8, len: bytes.len(), _zero: [0; HEAD - 2 * size_of::<usize>()] };
        Self { head: Head { long }, tag }
    }

    /// `text` is longer than `INLINE`.
    fn shared(text: Arc<str>) -> Self {
        // SAFETY: from `Arc::into_raw`, whose count goes to the new value.
        unsafe { Self::long(Arc::into_raw(text), Tag::Shared) }
    }

    /// The `Arc` this value owns a count of, as `Arc::into_raw` gave it.
    fn shared_raw(&self) -> Option<*const str> {
        if self.tag != Tag::Shared {
            return None;
        }
        // SAFETY: the tag says that `long` is the field in use.
        let PtrLen { ptr, len, .. } = unsafe { self.head.long };
        Some(ptr::slice_from_raw_parts(ptr, len) as *const str)
    }

    pub const fn as_str(&self) -> &str {
        let (ptr, len) = if self.is_inline() {
            let tag = self.tag as u8;
            let len = if tag < Tag::L0 as u8 { Self::INLINE } else { (tag - Tag::L0 as u8) as usize };
            // From the whole value, not from `head`: text of 24 bytes runs on into `tag`.
            (ptr::from_ref(self).cast::<u8>(), len)
        } else {
            // SAFETY: the tag says that `long` is the field in use.
            let PtrLen { ptr, len, .. } = unsafe { self.head.long };
            (ptr, len)
        };
        // SAFETY: by the invariant of the tag these are the bytes of one valid `str`. They live
        // as long as the borrow of `self`: in it, in the `Arc` it holds a count of, or forever.
        unsafe { core::str::from_utf8_unchecked(slice::from_raw_parts(ptr, len)) }
    }

    pub const fn is_inline(&self) -> bool {
        (self.tag as u8) < Tag::Shared as u8
    }

    /// Whether this is a `from_static` text that was too long to go inline.
    pub const fn is_static(&self) -> bool {
        self.tag as u8 == Tag::Static as u8
    }

    /// Appends `text`; the result moves to a new allocation once it is too long to stay inline.
    pub fn push_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let len = self.len() + text.len();
        *self = if len <= Self::INLINE {
            Self::inline(self, text)
        } else {
            let mut joined = String::with_capacity(len);
            joined.push_str(self);
            joined.push_str(text);
            Self::shared(joined.into())
        };
    }

    pub fn push(&mut self, c: char) {
        self.push_str(c.encode_utf8(&mut [0; 4]));
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }
}

impl Clone for CompactStr {
    fn clone(&self) -> Self {
        if let Some(raw) = self.shared_raw() {
            // SAFETY: `raw` is from `Arc::into_raw`, and the count this value owns keeps it alive.
            // The new count is the copy's.
            unsafe { Arc::increment_strong_count(raw) };
        }
        Self { head: self.head, tag: self.tag }
    }
}

impl Drop for CompactStr {
    fn drop(&mut self) {
        if let Some(raw) = self.shared_raw() {
            // SAFETY: `raw` is from `Arc::into_raw`; the count this value owns ends here, once.
            drop(unsafe { Arc::from_raw(raw) });
        }
    }
}

impl Default for CompactStr {
    fn default() -> Self {
        Self::new()
    }
}

impl Deref for CompactStr {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for CompactStr {
    fn as_ref(&self) -> &str {
        self
    }
}

/// Sound because `Eq`, `Ord` and `Hash` below are those of the text.
impl Borrow<str> for CompactStr {
    fn borrow(&self) -> &str {
        self
    }
}

impl From<&str> for CompactStr {
    fn from(text: &str) -> Self {
        Self::try_inline(text).unwrap_or_else(|| Self::shared(text.into()))
    }
}

impl From<String> for CompactStr {
    fn from(text: String) -> Self {
        text.as_str().into()
    }
}

impl From<&String> for CompactStr {
    fn from(text: &String) -> Self {
        text.as_str().into()
    }
}

impl From<Box<str>> for CompactStr {
    fn from(text: Box<str>) -> Self {
        (&*text).into()
    }
}

impl From<Cow<'_, str>> for CompactStr {
    fn from(text: Cow<'_, str>) -> Self {
        (&*text).into()
    }
}

/// Long text keeps sharing the allocation.
impl From<Arc<str>> for CompactStr {
    fn from(text: Arc<str>) -> Self {
        Self::try_inline(&text).unwrap_or_else(|| Self::shared(text))
    }
}

impl From<char> for CompactStr {
    fn from(c: char) -> Self {
        (&*c.encode_utf8(&mut [0; 4])).into()
    }
}

/// Text of unknown length: in the value while it fits, then in one growing buffer.
#[derive(Default)]
struct Builder {
    short: CompactStr,
    long: String,
}

impl fmt::Write for Builder {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if self.long.is_empty() {
            if self.short.len() + text.len() <= CompactStr::INLINE {
                self.short.push_str(text);
                return Ok(());
            }
            self.long.push_str(&self.short);
        }
        self.long.push_str(text);
        Ok(())
    }
}

impl From<Builder> for CompactStr {
    fn from(text: Builder) -> Self {
        if text.long.is_empty() { text.short } else { text.long.into() }
    }
}

/// `format_args!(..).into()`: a formatted text, with no allocation when it is short.
impl From<fmt::Arguments<'_>> for CompactStr {
    fn from(text: fmt::Arguments<'_>) -> Self {
        let mut out = Builder::default();
        // As with `format!`, only a `Display` that fails on its own can fail here.
        let _ = fmt::write(&mut out, text);
        out.into()
    }
}

impl FromIterator<char> for CompactStr {
    fn from_iter<I: IntoIterator<Item = char>>(chars: I) -> Self {
        let mut out = Builder::default();
        for c in chars {
            let _ = fmt::Write::write_char(&mut out, c);
        }
        out.into()
    }
}

impl From<CompactStr> for String {
    fn from(text: CompactStr) -> Self {
        text.as_str().into()
    }
}

impl fmt::Write for CompactStr {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.push_str(text);
        Ok(())
    }
}

impl fmt::Display for CompactStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), f)
    }
}

impl fmt::Debug for CompactStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq for CompactStr {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for CompactStr {}

impl PartialEq<str> for CompactStr {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for CompactStr {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for CompactStr {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other
    }
}

impl PartialOrd for CompactStr {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CompactStr {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for CompactStr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state)
    }
}

#[cfg(test)]
#[path = "../../../../platform/src/test_alloc.rs"]
mod test_alloc;

#[cfg(test)]
mod tests {
    use super::{test_alloc::measured, *};
    use std::{collections::HashMap, fmt::Write, hash::{BuildHasher, RandomState}, hint::black_box};

    const STAMP: &str = "2026-01-01T00:00:00.000Z";
    const LONG: &str = "a static text of more than twenty-four bytes";

    /// Every length from 0 to 64 in letters of 1 to 4 bytes, behind an ASCII offset where needed.
    fn texts() -> impl Iterator<Item = String> {
        ["x", "é", "€", "𝄞"].into_iter().flat_map(|letter| (0..=64).map(move |len| {
            "x".repeat(len % letter.len()) + &letter.repeat(len / letter.len())
        }))
    }

    #[test]
    fn text_survives_at_every_length() {
        for text in texts() {
            let text = text.as_str();
            let compact = CompactStr::from(text);
            assert_eq!(compact.as_str(), text);
            assert_eq!(compact.is_inline(), text.len() <= 24);
            assert!(!compact.is_static());
            assert_eq!(CompactStr::try_inline(text).is_some(), compact.is_inline());
            let cut = text.chars().next().map_or(0, char::len_utf8);
            for other in [
                CompactStr::from(String::from(text)), Arc::<str>::from(text).into(), compact.clone(),
                text.chars().collect(), format_args!("{}{}", &text[..cut], &text[cut..]).into(),
            ] {
                assert_eq!(other, compact);
                assert_eq!(other.is_inline(), compact.is_inline());
            }
            assert_eq!(String::from(compact), text);
        }
        assert_eq!(CompactStr::new(), "");
        assert_eq!(CompactStr::default().len(), 0);
    }

    #[test]
    fn appending_crosses_the_limit_and_stays_whole() {
        for text in texts() {
            let mut compact = CompactStr::new();
            let mut plain = String::new();
            for c in text.chars() {
                let before = (compact.clone(), plain.clone());
                compact.push(c);
                plain.push(c);
                assert_eq!(compact, plain);
                assert_eq!(compact.is_inline(), plain.len() <= 24);
                assert_eq!(before.0, before.1, "a clone keeps its own text");
            }
        }
        let mut compact = CompactStr::from(&STAMP[..23]);
        assert_eq!(measured(|| compact.push('Z')), 0);
        assert!(compact.is_inline() && compact == STAMP);
        compact.push_str("");
        assert!(compact.is_inline());
        write!(compact, "{}", 1).unwrap();
        assert!(!compact.is_inline() && compact == format!("{STAMP}1"));
        compact.clear();
        assert!(compact.is_empty() && compact.is_inline());
    }

    #[test]
    fn a_static_text_never_allocates() {
        const LONGER: &str = {
            const BYTES: [u8; 200] = [b'y'; 200];
            match core::str::from_utf8(&BYTES) { Ok(text) => text, Err(_) => panic!() }
        };
        // The compiler evaluates these, and refuses undefined behaviour in them.
        static TEXTS: [CompactStr; 5] = [
            CompactStr::from_static(""), CompactStr::from_static("OK"), CompactStr::from_static(STAMP),
            CompactStr::from_static(LONG), CompactStr::from_static(LONGER),
        ];
        const LENGTHS: usize = {
            let texts = &TEXTS;
            texts[0].as_str().len() + texts[1].as_str().len() + texts[2].as_str().len()
                + texts[3].as_str().len() + texts[4].as_str().len()
        };
        static SHARED: CompactStr = CompactStr::from_static(LONG);
        assert_eq!(LENGTHS, 2 + 24 + LONG.len() + 200);
        for (compact, text) in TEXTS.iter().zip(["", "OK", STAMP, LONG, LONGER]) {
            assert_eq!(compact, text);
            assert_eq!((compact.is_inline(), compact.is_static()), (text.len() <= 24, text.len() > 24));
            assert_eq!(measured(|| {
                let built = CompactStr::from_static(black_box(text));
                assert_eq!(built.is_static(), text.len() > 24);
                drop(black_box((built.clone(), built)));
            }), 0);
        }
        assert_eq!(SHARED.clone().as_ptr(), LONG.as_ptr(), "a clone is the same static");

        let mut text = SHARED.clone();
        text.push_str("");
        assert!(text.is_static());
        text.push('!');
        assert!(!text.is_static() && !text.is_inline() && text == format!("{LONG}!"));
        let mut text = SHARED.clone();
        text.clear();
        assert!(text.is_inline() && text.is_empty() && SHARED == LONG);
    }

    #[test]
    fn a_shared_text_is_freed_with_its_last_value() {
        let text: Arc<str> = LONG.into();
        let gone = Arc::downgrade(&text);
        let count = || gone.strong_count();
        let first = CompactStr::from(text);
        assert_eq!((first.as_ptr(), count()), (gone.as_ptr().cast(), 1), "no copy");
        let mut second = first.clone();
        let third = Some(first.clone());
        assert_eq!((second.as_ptr(), count()), (first.as_ptr(), 3));
        second.push('!');
        assert_eq!(count(), 2);
        second = first.clone();
        assert_eq!(count(), 3);
        second.clear();
        assert_eq!(count(), 2);
        assert_eq!(std::thread::spawn(move || third.map(|text| text.len())).join().unwrap(), Some(LONG.len()));
        assert_eq!(count(), 1);
        drop(first);
        assert_eq!(count(), 0);

        let short: Arc<str> = STAMP.into();
        let gone = Arc::downgrade(&short);
        assert!(CompactStr::from(short).is_inline());
        assert_eq!(gone.strong_count(), 0, "text that fits inline lets its Arc go");
    }

    #[test]
    fn an_option_keeps_every_kind_of_text() {
        assert!(None::<CompactStr>.is_none() && Some(None::<CompactStr>).is_some());
        for text in texts() {
            let mut slot = Some(CompactStr::from(text.as_str()));
            assert_eq!(slot.as_deref(), Some(text.as_str()));
            assert_eq!(slot.clone(), slot);
            assert_eq!(Some(slot.clone()).flatten(), slot);
            assert_eq!(slot.take().unwrap(), text);
            assert!(slot.is_none());
        }
        let fixed = Some(CompactStr::from_static(LONG));
        assert!(fixed.clone().is_some_and(|text| text.is_static() && text == LONG));
    }

    #[test]
    fn compares_hashes_and_prints_as_its_text() {
        let map: HashMap<CompactStr, u8> = [("short".into(), 1), (LONG.into(), 2)].into();
        assert_eq!((map.get("short"), map.get(LONG)), (Some(&1), Some(&2)));
        assert_eq!(map.get(&CompactStr::from_static(LONG)), Some(&2));
        assert!(CompactStr::from("a") < CompactStr::from(LONG) && CompactStr::from(LONG) < CompactStr::from("b"));
        assert_eq!(format!("{:?} {:>3}", CompactStr::from("a\"b"), CompactStr::from("c")), "\"a\\\"b\"   c");
    }

    #[test]
    fn only_long_text_allocates_and_a_clone_never_does() {
        for inline in [STAMP, "507f1f77bcf86cd799439011", "éééééééééééé", "€€€€€€€€", "𝄞𝄞𝄞𝄞𝄞𝄞"] {
            assert_eq!(inline.len(), 24);
            assert_eq!(measured(|| {
                let mut text = CompactStr::from(inline);
                assert!(text.is_inline() && text == inline);
                text.clear();
                write!(text, "{}:{:.2}", u32::MAX, 1.5).unwrap();
                let row: CompactStr = format_args!("{inline}").into();
                black_box((text.clone(), text, row, inline.chars().collect::<CompactStr>()));
            }), 0);
        }
        let long = "exactly 25 bytes of text!";
        assert_eq!(long.len(), 25);
        assert_eq!(measured(|| { black_box(CompactStr::from(long)); }), 1);
        let shared = CompactStr::from(long);
        assert_eq!(measured(|| { black_box(shared.clone()); }), 0);
    }

    #[test]
    fn random_edits_match_a_string() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut random = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 32) as usize % below
        };
        let hasher = RandomState::new();
        let hold: Arc<str> = "é€𝄞 behind an Arc that the test holds".into();
        let mut slots: Vec<(CompactStr, String)> = vec![Default::default(); 16];
        for _ in 0..10_000 {
            let (at, from) = (random(16), random(16));
            match random(8) {
                0 => slots[at] = (CompactStr::from_static(LONG), LONG.into()),
                1 => slots[at] = (hold.clone().into(), (&*hold).into()),
                2 => slots[at] = slots[from].clone(),
                3 => {
                    let text = ["x", "é", "€", "𝄞"][random(4)].repeat(random(30));
                    slots[at] = (text.as_str().into(), text);
                }
                4 => slots.swap(at, from),
                5 if random(4) == 0 => { slots[at].0.clear(); slots[at].1.clear(); }
                _ if slots[at].1.len() < 200 => {
                    let text = ["", "a", "é", "€", "𝄞", "seven b", STAMP][random(7)];
                    slots[at].0.push_str(text);
                    slots[at].1.push_str(text);
                }
                _ => slots[at] = Default::default(),
            }
            let ((a, plain_a), (b, plain_b)) = (&slots[at], &slots[from]);
            assert_eq!(a, plain_a);
            assert_eq!(a.is_inline(), plain_a.len() <= 24);
            assert_eq!((a == b, a.cmp(b)), (plain_a == plain_b, plain_a.cmp(plain_b)));
            assert_eq!(hasher.hash_one(a), hasher.hash_one(plain_a));
        }
        drop(slots);
        assert_eq!(Arc::strong_count(&hold), 1);
    }
}
