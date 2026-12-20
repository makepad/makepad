#![forbid(unsafe_code)]
//! Immutable text geometry in CSS pixels. A backend supplies one run per face and
//! direction, in visual order. Clusters still index the original UTF-8 string.
//! No font parser, graphics handles or UI thread state travel with the result.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

/// A face within a font context. Instances of the same face can use different axes.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedFace {
    pub id: u64,
    pub index: u32,
    pub variations: Arc<[(u32, f32)]>,
    pub unicode_ranges: Arc<[(u32, u32)]>,
}

impl ResolvedFace {
    pub fn covers(&self, ch: char) -> bool {
        self.unicode_ranges.is_empty()
            || self.unicode_ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&(ch as u32)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlyphPaint {
    Outline,
    Bitmap,
    ColrV0,
    ColrV1,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapedGlyph {
    pub id: u16,
    pub cluster: usize,
    /// Positioned origin relative to the row's baseline, positive y down.
    pub x: f32,
    pub y: f32,
    pub advance: f32,
    pub paint: GlyphPaint,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShapedRun {
    pub face: Arc<ResolvedFace>,
    pub rtl: bool,
    pub row: usize,
    pub glyphs: Range<usize>,
}

/// Holds all glyphs contiguously, including a fallback split in the middle of a word.
#[derive(Debug, Default, PartialEq)]
pub struct ShapedText {
    pub font_generation_id: u64,
    pub runs: Vec<ShapedRun>,
    pub glyphs: Vec<ShapedGlyph>,
    pub width: f32,
    pub missing: bool,
}

impl ShapedText {
    pub fn new(font_generation_id: u64) -> Self {
        Self { font_generation_id, ..Default::default() }
    }

    /// Coalesce adjacent glyphs without cloning a face reference per glyph.
    pub fn push(&mut self, face: &Arc<ResolvedFace>, rtl: bool, row: usize, glyph: ShapedGlyph) {
        let start = self.glyphs.len();
        if let Some(run) = self.runs.last_mut().filter(|r| r.rtl == rtl && r.row == row && Arc::ptr_eq(&r.face, face)) {
            run.glyphs.end += 1;
        } else {
            self.runs.push(ShapedRun { face: face.clone(), rtl, row, glyphs: start..start + 1 });
        }
        self.missing |= glyph.id == 0;
        self.glyphs.push(glyph);
    }

    pub fn storage_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.runs.capacity() * std::mem::size_of::<ShapedRun>()
            + self.glyphs.capacity() * std::mem::size_of::<ShapedGlyph>()
    }
}

/// A backend exposes its own glyph buffer by reference. Clusters are UTF-8
/// byte offsets into the span that produced the buffer.
pub trait GlyphStream {
    fn glyph_count(&self) -> usize;
    fn cluster(&self, index: usize) -> usize;
    fn missing(&self, index: usize) -> bool;
}

/// Font parsing and glyph positioning stay with the backend. The common
/// fallback walk selects logical text for each face and emits in visual order.
pub trait ShapeBackend {
    type Buffer: GlyphStream;
    type Direction: Copy;

    fn shape_face(&mut self, text: &str, face: usize, direction: Self::Direction) -> (Self::Buffer, Self::Direction);
    fn emit(&mut self, text: &str, face: usize, direction: Self::Direction, buffer: &Self::Buffer, range: Range<usize>);
    fn recycle(&mut self, buffer: Self::Buffer);
}

/// Shape a directional span. An explicit stack preserves glyph summation order
/// across partial matches. A complete miss releases its buffer immediately,
/// so a long chain of disjoint Unicode subsets costs one buffer per live split.
pub fn shape_span<B: ShapeBackend>(backend: &mut B, text: &str, face_count: usize, direction: B::Direction) {
    if text.is_empty() || face_count == 0 { return; }
    let mut frames = Vec::<FallbackFrame<'_, B>>::new();
    let mut next = Some((text, 0, direction));
    loop {
        if let Some((span, face, direction)) = next.take() {
            let (glyphs, direction) = backend.shape_face(span, face, direction);
            let len = glyphs.glyph_count();
            if face + 1 < face_count && (0..len).any(|i| glyphs.missing(i)) {
                if (0..len).all(|i| glyphs.missing(i)) {
                    backend.recycle(glyphs);
                    next = Some((span, face + 1, direction));
                    continue;
                }
                frames.push(FallbackFrame { text: span, face, glyphs, direction, cursor: 0 });
            } else {
                backend.emit(span, face, direction, &glyphs, 0..len);
                backend.recycle(glyphs);
            }
        }
        let Some(frame) = frames.last_mut() else { break };
        if let Some(span) = frame.take_missing(backend) {
            next = Some((span, frame.face + 1, frame.direction));
        } else {
            backend.recycle(frames.pop().unwrap().glyphs);
        }
    }
}

struct FallbackFrame<'a, B: ShapeBackend> {
    text: &'a str,
    face: usize,
    glyphs: B::Buffer,
    direction: B::Direction,
    cursor: usize,
}

impl<'a, B: ShapeBackend> FallbackFrame<'a, B> {
    fn take_missing(&mut self, backend: &mut B) -> Option<&'a str> {
        let glyphs = &self.glyphs;
        let len = glyphs.glyph_count();
        loop {
            let mut missing = None;
            while self.cursor < len {
                let start = self.cursor;
                let cluster = glyphs.cluster(start);
                let mut end = start + 1;
                while end < len && glyphs.cluster(end) == cluster { end += 1; }
                if (start..end).any(|i| glyphs.missing(i)) {
                    missing.get_or_insert(start);
                } else if missing.is_some() {
                    break;
                } else {
                    backend.emit(self.text, self.face, self.direction, glyphs, start..end);
                }
                self.cursor = end;
            }
            let start = missing?;
            let (lo, hi) = if glyphs.cluster(0) > glyphs.cluster(len - 1) {
                (glyphs.cluster(self.cursor - 1), start.checked_sub(1).map(|i| glyphs.cluster(i)))
            } else {
                (glyphs.cluster(start), (self.cursor < len).then(|| glyphs.cluster(self.cursor)))
            };
            let hi = hi.unwrap_or(self.text.len());
            if lo < hi {
                if let Some(sub) = self.text.get(lo..hi) { return Some(sub); }
            }
            // Broken cluster offsets must not split UTF-8 or lose the .notdef advance.
            backend.emit(self.text, self.face, self.direction, glyphs, start..self.cursor);
        }
    }
}

/// A context's hot and previous generation. A hit in the latter promotes the
/// entry by moving its key and value. Oversize entries bypass retention only.
pub struct Generations<K, V, S = std::collections::hash_map::RandomState> {
    hot: HashMap<K, (V, usize), S>,
    previous: HashMap<K, (V, usize), S>,
    used: usize,
    budget: usize,
}

impl<K: Eq + Hash, V, S: BuildHasher + Default> Default for Generations<K, V, S> {
    fn default() -> Self { Self::new(0) }
}

impl<K: Eq + Hash, V, S: BuildHasher + Default> Generations<K, V, S> {
    pub fn new(budget: usize) -> Self {
        Self { hot: HashMap::default(), previous: HashMap::default(), used: 0, budget }
    }

    pub fn len(&self) -> usize { self.hot.len() + self.previous.len() }
    pub fn is_empty(&self) -> bool { self.hot.is_empty() && self.previous.is_empty() }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.hot.keys().chain(self.previous.keys())
    }

    pub fn clear(&mut self) {
        self.hot.clear();
        self.previous.clear();
        self.used = 0;
    }

    pub fn get<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<&V> where K: Borrow<Q> {
        if !self.previous.is_empty() && !self.hot.contains_key(key) {
            let (key, (value, cost)) = self.previous.remove_entry(key)?;
            self.insert(key, value, cost);
        }
        self.hot.get(key).map(|(value, _)| value)
    }

    pub fn insert(&mut self, key: K, value: V, cost: usize) {
        let cost = cost.max(1);
        self.previous.remove(&key);
        if let Some((_, old)) = self.hot.remove(&key) { self.used -= old; }
        if cost > self.budget { return; }
        if cost > self.budget - self.used {
            self.previous.clear();
            std::mem::swap(&mut self.previous, &mut self.hot);
            self.used = 0;
        }
        self.used += cost;
        self.hot.insert(key, (value, cost));
    }
}

// A hit borrows the text, including when promoting an entry across generations.
trait RunLookup<K> {
    fn font(&self) -> K;
    fn text(&self) -> &str;
}

impl<K: Eq> PartialEq for dyn RunLookup<K> + '_ {
    fn eq(&self, other: &Self) -> bool { self.font() == other.font() && self.text() == other.text() }
}
impl<K: Eq> Eq for dyn RunLookup<K> + '_ {}
impl<K: Hash> Hash for dyn RunLookup<K> + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.font().hash(state);
        self.text().hash(state);
    }
}

#[derive(PartialEq, Eq, Hash)]
struct RunKey<K, T>(K, T);

impl<K: Copy, T: AsRef<str>> RunLookup<K> for RunKey<K, T> {
    fn font(&self) -> K { self.0 }
    fn text(&self) -> &str { self.1.as_ref() }
}

impl<'a, K: Copy + 'a> std::borrow::Borrow<dyn RunLookup<K> + 'a> for RunKey<K, Box<str>> {
    fn borrow(&self) -> &(dyn RunLookup<K> + 'a) { self }
}

/// Immutable shapes retained by a context. The caller's key identifies a resolved
/// style, size and shaping options within the current font generation.
pub struct ShapeCache<K, S = std::collections::hash_map::RandomState>(
    Generations<RunKey<K, Box<str>>, Arc<ShapedText>, S>
);

impl<K: Copy + Eq + Hash, S: BuildHasher + Default> Default for ShapeCache<K, S> {
    fn default() -> Self {
        // Budget each generation for the historical working set of short words.
        Self::new(32_768 * (std::mem::size_of::<ShapedText>()
            + 8 * std::mem::size_of::<ShapedGlyph>()))
    }
}

impl<K: Copy + Eq + Hash, S: BuildHasher + Default> ShapeCache<K, S> {
    pub fn new(bytes_per_generation: usize) -> Self { Self(Generations::new(bytes_per_generation)) }

    pub fn get(&mut self, font: K, text: &str) -> Option<&Arc<ShapedText>> {
        self.0.get(&RunKey(font, text) as &dyn RunLookup<K>)
    }

    pub fn insert(&mut self, font: K, text: &str, value: Arc<ShapedText>) {
        let bytes = value.storage_bytes() + text.len() + std::mem::size_of::<RunKey<K, Box<str>>>();
        self.0.insert(RunKey(font, text.into()), value, bytes);
    }

    pub fn clear(&mut self) { self.0.clear(); }
    pub fn len(&self) -> usize { self.0.len() }
    pub fn is_empty(&self) -> bool { self.0.is_empty() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtl_fallback_recycles_disjoint_subsets_and_keeps_visual_order() {
        struct Buffer(Vec<(usize, bool)>);
        impl GlyphStream for Buffer {
            fn glyph_count(&self) -> usize { self.0.len() }
            fn cluster(&self, i: usize) -> usize { self.0[i].0 }
            fn missing(&self, i: usize) -> bool { self.0[i].1 }
        }

        #[derive(Default)]
        struct Fixture {
            emitted: Vec<(char, usize)>,
            live: usize,
            shaped: usize,
        }
        impl ShapeBackend for Fixture {
            type Buffer = Buffer;
            type Direction = ();
            fn shape_face(&mut self, text: &str, face: usize, _: ()) -> (Buffer, ()) {
                self.shaped += 1;
                self.live += 1;
                assert!(self.live <= 2);
                let info = text.char_indices().rev().map(|(i, ch)| (i, ch == 'ב' && face < 4096)).collect();
                (Buffer(info), ())
            }
            fn emit(&mut self, text: &str, face: usize, _: (), b: &Buffer, range: Range<usize>) {
                for i in range {
                    self.emitted.push((text[b.cluster(i)..].chars().next().unwrap(), face));
                }
            }
            fn recycle(&mut self, _: Buffer) { self.live -= 1; }
        }
        let mut fixture = Fixture::default();
        shape_span(&mut fixture, "אבג", 4097, ());
        assert_eq!(fixture.emitted, [('ג', 0), ('ב', 4096), ('א', 0)]);
        assert_eq!((fixture.shaped, fixture.live), (4097, 0));
    }

    #[test]
    fn promotes_hot_runs_and_releases_cold_faces() {
        let mut cache = Generations::<String, Arc<ShapedText>>::new(2);
        let one = Arc::new(ShapedText::new(1));
        let cold = Arc::downgrade(&one);
        cache.insert("cold".into(), one, 1);
        cache.insert("hot".into(), Arc::new(ShapedText::new(2)), 1);
        cache.insert("third".into(), Arc::default(), 1);
        assert!(cold.upgrade().is_some());
        assert_eq!(cache.get("hot").unwrap().font_generation_id, 2);
        cache.insert("next".into(), Arc::default(), 1);
        assert!(cold.upgrade().is_none());
        assert_eq!(cache.get("hot").unwrap().font_generation_id, 2);
        cache.insert("large".into(), Arc::default(), 3);
        assert!(cache.get("large").is_none());
        cache.clear();
        assert!(cache.is_empty());
    }
}
