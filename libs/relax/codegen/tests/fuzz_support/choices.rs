//! A fuzz input read as a stream of choices, shared by Relax's generators (codegen's RIR, the
//! compiler's Rust programs and types). Every choice past the input's end is 0, and every
//! generator puts its simplest case at 0, so libs/fuzz's minimiser, which cuts bytes and zeroes
//! them, shrinks the generated program.

pub struct Choices<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Choices<'a> {
    pub fn new(bytes: &'a [u8]) -> Choices<'a> {
        Choices { bytes, at: 0 }
    }

    pub fn byte(&mut self) -> u8 {
        let byte = self.bytes.get(self.at).copied().unwrap_or(0);
        self.at += 1;
        byte
    }

    /// A choice of `0..n`: one byte for up to 256 cases, two for more.
    pub fn below(&mut self, n: usize) -> usize {
        match n {
            0 | 1 => 0,
            2..=256 => self.byte() as usize % n,
            _ => u16::from_le_bytes([self.byte(), self.byte()]) as usize % n,
        }
    }

    /// True `pct` times in 100 (never past the end).
    pub fn chance(&mut self, pct: usize) -> bool {
        self.byte() as usize * 100 >= (100 - pct) * 256
    }

    /// Whether bytes are left: a list that asks before each item ends with the input.
    pub fn more(&self) -> bool {
        self.at < self.bytes.len()
    }
}

/// A target's `fixup`: an input shorter than `len` is filled up to it with bytes drawn from what
/// it holds, so every generated input decodes to whole programs. The minimiser does not run it.
pub fn fill(input: &mut Vec<u8>, len: usize) {
    let mut rng = makepad_fuzz::Rng::new(makepad_fuzz::fnv1a64(input));
    while input.len() < len {
        input.push(rng.byte());
    }
}
