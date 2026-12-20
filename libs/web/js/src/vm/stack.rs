//! The register stack: the live slots, and behind them a dead tail that is
//! always at least one window long and never uninitialised.
//!
//! A narrow operand is a byte, so the `registers` of a frame reach every one it
//! can name, and the receiver below them, with a single length check. Native code writes the registers of the
//! frames it pushes into the tail and moves the length over them later.
//!
//! Frames are entered and left without clearing the tail. It can therefore
//! name cells that died, but none a collection freed: `wipe` runs with every
//! collection, so a slot that becomes live again is always safe to mark.

use crate::value::JsValue;
use std::ops::{Deref, DerefMut};

/// The registers a narrow instruction can touch: 256, and the one after the
/// last that a method read writes its receiver to.
const WINDOW: usize = 257;
/// What a collection leaves of a tail when it is this many times too long.
const SHRINK_FACTOR: usize = 8;
const MIN_SLOTS: usize = 2 * WINDOW;

pub struct Stack {
    /// `len + WINDOW <= slots.len()`.
    slots: Vec<JsValue>,
    len: usize,
}

impl Default for Stack {
    fn default() -> Self {
        Self { slots: vec![JsValue::UNDEFINED; MIN_SLOTS], len: 0 }
    }
}

impl Deref for Stack {
    type Target = [JsValue];
    #[inline]
    fn deref(&self) -> &[JsValue] {
        &self.slots[..self.len]
    }
}

impl DerefMut for Stack {
    #[inline]
    fn deref_mut(&mut self) -> &mut [JsValue] {
        &mut self.slots[..self.len]
    }
}

/// What the instructions of a frame name: its receiver and its registers.
pub(super) struct Registers<'a> {
    /// The receiver, then the registers a narrow operand can name. Those past
    /// the frame's own are tail slots.
    pub(super) near: &'a mut [JsValue; 1 + WINDOW],
    /// The registers only the operands of a `Wide` instruction name.
    far: &'a mut [JsValue],
}

impl Registers<'_> {
    #[inline(always)]
    pub(super) fn this(&self) -> JsValue {
        self.near[0]
    }

    #[inline(always)]
    pub(super) fn get(&self, r: usize) -> JsValue {
        if r < WINDOW { self.near[1 + r] } else { self.far[r - WINDOW] }
    }

    #[inline(always)]
    pub(super) fn set(&mut self, r: usize, value: JsValue) {
        if r < WINDOW { self.near[1 + r] = value } else { self.far[r - WINDOW] = value }
    }
}

impl Stack {
    /// The registers of the frame at `base`, which is live: the ones narrow
    /// operands name, and with `WIDE` all.
    #[inline(always)]
    pub(super) fn registers<const WIDE: bool>(&mut self, base: u32) -> Registers<'_> {
        let slots = &mut self.slots[base as usize - 1..];
        let (near, far) = slots.split_first_chunk_mut().expect("a window");
        Registers { near, far: if WIDE { far } else { &mut [] } }
    }

    /// Live and dead slots. Native code may write all of them.
    #[inline]
    pub fn slots(&mut self) -> &mut [JsValue] {
        &mut self.slots
    }

    /// Slots a frame can end at without growing the stack.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.slots.len() - WINDOW
    }

    /// Makes the first `len` slots the live ones, with the values they hold.
    #[inline]
    pub fn set_len(&mut self, len: usize) {
        self.reserve_len(len);
        self.len = len;
    }

    /// Makes room for `len` live slots.
    #[inline]
    pub fn reserve_len(&mut self, len: usize) {
        if len + WINDOW > self.slots.len() {
            self.grow(len);
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, len: usize) {
        let slots = (len + WINDOW).max(2 * self.slots.len());
        self.slots.resize(slots, JsValue::UNDEFINED);
    }

    #[inline]
    pub fn truncate(&mut self, len: usize) {
        self.len = self.len.min(len);
    }

    /// Cuts to `len`, or extends to it with `value`.
    #[inline]
    pub fn resize(&mut self, len: usize, value: JsValue) {
        if len > self.len {
            self.reserve_len(len);
            self.slots[self.len..len].fill(value);
        }
        self.len = len;
    }

    #[inline]
    pub fn push(&mut self, value: JsValue) {
        let at = self.len;
        self.reserve_len(at + 1);
        self.slots[at] = value;
        self.len = at + 1;
    }

    #[inline]
    pub fn pop(&mut self) -> Option<JsValue> {
        self.len = self.len.checked_sub(1)?;
        Some(self.slots[self.len])
    }

    /// Makes the registers `from..to` of a frame that starts undefined, and up
    /// to three dead ones after them.
    #[inline(always)]
    pub(super) fn clear(&mut self, mut from: usize, to: usize) {
        while from < to {
            let four: &mut [JsValue; 4] = (&mut self.slots[from..from + 4]).try_into().expect("four slots");
            *four = [JsValue::UNDEFINED; 4];
            from += 4;
        }
    }

    /// Writes a few `values` from slot `at`: too few to pay for a `memcpy` call.
    #[inline(always)]
    pub(super) fn load(&mut self, at: usize, values: &[JsValue]) {
        for (i, &value) in values.iter().enumerate() {
            self.slots[at + i] = value;
        }
    }

    pub fn extend_from_slice(&mut self, values: &[JsValue]) {
        let (at, end) = (self.len, self.len + values.len());
        self.reserve_len(end);
        self.slots[at..end].copy_from_slice(values);
        self.len = end;
    }

    /// Pushes a copy of the live slots `range`.
    pub fn extend_from_within(&mut self, range: std::ops::Range<usize>) {
        let (at, n) = (self.len, range.len());
        assert!(range.end <= at);
        self.reserve_len(at + n);
        self.slots.copy_within(range, at);
        self.len = at + n;
    }

    /// Inserts `values` before slot `at`.
    pub fn insert_slice(&mut self, at: usize, values: &[JsValue]) {
        let (end, n) = (self.len, values.len());
        assert!(at <= end);
        self.reserve_len(end + n);
        self.slots.copy_within(at..end, at + n);
        self.slots[at..at + n].copy_from_slice(values);
        self.len = end + n;
    }

    /// Removes the live slots `range`.
    pub fn remove_range(&mut self, range: std::ops::Range<usize>) {
        let end = self.len;
        assert!(range.start <= range.end && range.end <= end);
        self.len -= range.len();
        self.slots.copy_within(range.end..end, range.start);
    }

    /// Takes the live slots from `at`.
    pub fn split_off(&mut self, at: usize) -> Vec<JsValue> {
        let taken = self[at..].to_vec();
        self.len = at;
        taken
    }

    /// Clears the tail, and returns most of one far larger than what lives.
    /// Every collection runs this before it frees cells.
    pub(crate) fn wipe(&mut self) {
        let keep = (2 * self.len).max(MIN_SLOTS) + WINDOW;
        if self.slots.len() > SHRINK_FACTOR * keep {
            self.slots.truncate(keep);
            self.slots.shrink_to_fit();
        }
        self.slots[self.len..].fill(JsValue::UNDEFINED);
    }
}

impl Extend<JsValue> for Stack {
    fn extend<I: IntoIterator<Item = JsValue>>(&mut self, values: I) {
        for value in values {
            self.push(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_always_fits_and_the_tail_is_wiped() {
        let n = |v: JsValue| v.as_int().unwrap();
        let mut s = Stack::default();
        for i in 0..5000 {
            s.push(JsValue::from_i32(i));
            if i > 0 {
                let at = s.len() as u32 - 1;
                let (narrow, wide) = (s.registers::<false>(at), i - 1);
                assert_eq!((n(narrow.this()), n(narrow.get(0))), (wide, i));
            }
        }
        s.insert_slice(2, &[JsValue::from_i32(-1), JsValue::from_i32(-2)]);
        s.remove_range(3..5);
        s.extend_from_within(0..4);
        assert_eq!(s[..4].iter().chain(&s[s.len() - 4..]).map(|&v| n(v)).collect::<Vec<_>>(), [0, 1, -1, 3, 0, 1, -1, 3]);
        assert_eq!(s.split_off(6).len(), 4998);
        s.registers::<true>(1).set(WINDOW, JsValue::from_i32(7));
        assert_eq!((n(s.slots()[1 + WINDOW]), n(s.registers::<true>(1).get(WINDOW))), (7, 7));
        let slots = s.slots().len();
        assert!(s.slots()[6..].iter().any(|v| v.is_int()));
        s.wipe();
        assert!(s.slots().len() < slots && s.slots()[6..].iter().all(|v| v.is_undefined()));
        s.resize(8, JsValue::NULL);
        s.set_len(9);
        assert_eq!((s.pop(), s.pop(), s.len()), (Some(JsValue::UNDEFINED), Some(JsValue::NULL), 7));
    }
}
