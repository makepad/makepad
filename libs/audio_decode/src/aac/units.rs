//! Random access units that use every tool of AAC-LC, for the tests: these check the decoder's own
//! rules, and `makepad-platform-video`'s compare it with the system's decoder on a Mac.

use super::tables::{Book, ESCAPE_BOOK, PACKINGS, RATE_BANDS, SCALEFACTOR_BOOK, SCALEFACTOR_LOWEST, SPECTRAL_BOOKS};

pub struct Random(pub u64);

impl Random {
    /// A number below `end`.
    pub fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) as usize % end
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

#[derive(Default)]
pub struct Bits {
    pub bytes: Vec<u8>,
    free: u32,
}

impl Bits {
    pub fn put(&mut self, count: u32, value: usize) {
        for i in (0..count).rev() {
            if self.free == 0 {
                self.bytes.push(0);
                self.free = 8;
            }
            self.free -= 1;
            *self.bytes.last_mut().unwrap() |= ((value >> i & 1) as u8) << self.free;
        }
    }

    pub fn put_symbol(&mut self, book: &Book, symbol: usize) {
        let (mut code, mut index) = (0, 0);
        for (len, &count) in (1..).zip(book.counts) {
            code <<= 1;
            for &s in &book.symbols[index..index + usize::from(count)] {
                if usize::from(s) == symbol { return self.put(len, code); }
                code += 1;
            }
            index += usize::from(count);
        }
        panic!("symbol {symbol} is not in its book");
    }
}

const NOISE: usize = 13;

/// A stream's units, one after the other, in legal window sequences.
pub struct Units {
    pub random: Random,
    pub rate_index: usize,
    pub channels: usize,
    /// Every band is noise at one energy. No two decoders make the same noise.
    pub noise: bool,
    /// Whether a pair may mark all its bands at once.
    pub all_marked: bool,
    /// The last window sequence: 0 long, 1 start, 2 eight short, 3 stop.
    pub sequence: usize,
}

struct Cut {
    sequence: usize,
    bands: usize,
    groups: Vec<usize>,
}

impl Units {
    pub fn new(seed: u64, rate_index: usize, channels: usize) -> Self {
        Self { random: Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1), rate_index, channels, noise: false, all_marked: true, sequence: 0 }
    }

    pub fn unit(&mut self) -> Vec<u8> {
        self.sequence = match self.sequence {
            0 | 3 => self.random.below(2),
            _ => 2 + self.random.below(2),
        };
        let mut b = Bits::default();
        if self.random.one_in(4) {
            // Fill and data elements, whose contents a decoder skips.
            b.put(3, 6);
            b.put(4, 15);
            b.put(8, 3);
            for _ in 0..17 { b.put(8, 0); }
            b.put(3, 4);
            b.put(4, 0);
            b.put(1, 1);
            b.put(8, 5);
            b.put(b.free, 0);
            b.put(5 * 8, usize::MAX);
        }
        b.put(3, self.channels - 1);
        b.put(4, 0);
        if self.channels == 1 {
            self.channel(&mut b, None, false);
        } else {
            let common = !self.random.one_in(4);
            b.put(1, common.into());
            let mut cut = None;
            if common {
                let shared = self.cut(&mut b);
                let mask = self.random.below(2 + usize::from(self.all_marked));
                b.put(2, mask);
                if mask == 1 {
                    for _ in 0..shared.groups.len() * shared.bands { b.put(1, self.random.below(2)); }
                }
                cut = Some(shared);
            }
            self.channel(&mut b, cut.as_ref(), false);
            self.channel(&mut b, cut.as_ref(), common);
        }
        b.put(3, 7);
        b.bytes
    }

    fn cut(&mut self, b: &mut Bits) -> Cut {
        let sequence = self.sequence;
        b.put(1, 0);
        b.put(2, sequence);
        b.put(1, self.random.below(2));
        let rate = &RATE_BANDS[self.rate_index];
        let short = sequence == 2;
        let all = if short { rate.short } else { rate.long }.len() - 1;
        let bands = if self.random.one_in(2) { all } else { self.random.below(all + 1) };
        let mut groups = vec![1];
        if short {
            b.put(4, bands);
            for _ in 0..7 {
                let joins = self.random.below(2);
                b.put(1, joins);
                if joins == 1 { *groups.last_mut().unwrap() += 1 } else { groups.push(1) }
            }
        } else {
            b.put(6, bands);
            b.put(1, 0);
        }
        Cut { sequence, bands, groups }
    }

    fn channel(&mut self, b: &mut Bits, shared: Option<&Cut>, intensity: bool) {
        const GAIN: usize = 140;
        b.put(8, GAIN);
        let own;
        let cut = match shared {
            Some(cut) => cut,
            None => {
                own = self.cut(b);
                &own
            }
        };
        let rate = &RATE_BANDS[self.rate_index];
        let short = cut.sequence == 2;
        let edges = if short { rate.short } else { rate.long };
        let mut books = Vec::new();
        for _ in &cut.groups {
            let mut left = cut.bands;
            while left > 0 {
                let book = match self.random.below(16) {
                    _ if self.noise => NOISE,
                    book @ (14 | 15) if intensity => book,
                    book => book % 12,
                };
                let len = 1 + self.random.below(left);
                left -= len;
                b.put(4, book);
                let (bits, more) = if short { (3, 7) } else { (5, 31) };
                for _ in 0..len / more { b.put(bits, more); }
                b.put(bits, len % more);
                books.extend(std::iter::repeat_n(book, len));
            }
        }

        // The larger a book's values, the smaller its bands are scaled.
        const SCALES: [usize; 12] = [0, 150, 150, 146, 146, 142, 142, 138, 138, 134, 134, 100];
        let (mut scale, mut position, mut energy) = (GAIN, 0i32, None);
        for &book in &books {
            let step = match book {
                0 => continue,
                NOISE => {
                    let next = 60;
                    let Some(last) = energy.replace(next) else {
                        b.put(9, (next - (GAIN as i32 - 90) + 256) as usize);
                        continue;
                    };
                    next - last
                }
                14 | 15 => {
                    let next = self.random.below(20) as i32 - 6;
                    next - std::mem::replace(&mut position, next)
                }
                _ => {
                    let next = SCALES[book] + self.random.below(8);
                    next as i32 - std::mem::replace(&mut scale, next) as i32
                }
            };
            b.put_symbol(&SCALEFACTOR_BOOK, (step - SCALEFACTOR_LOWEST) as usize);
        }

        let pulses = !short && books.iter().any(|book| (1..=11).contains(book)) && self.random.one_in(3);
        b.put(1, pulses.into());
        if pulses {
            let count = self.random.below(4);
            b.put(2, count);
            // On a coded band, where all decoders agree what a pulse is.
            let band = books.iter().position(|book| (1..=11).contains(book)).unwrap();
            b.put(6, band);
            let width = usize::from(edges[band + 1] - edges[band]);
            for i in 0..=count {
                b.put(5, if i == 0 { self.random.below(width) } else { 0 });
                b.put(4, self.random.below(16));
            }
        }

        let tns = !self.noise && self.random.one_in(2);
        b.put(1, tns.into());
        if tns {
            for _ in 0..if short { 8 } else { 1 } {
                let (count_bits, band_bits, order_bits, order) = if short { (1, 4, 3, 7) } else { (2, 6, 5, 12) };
                let count = self.random.below(1 << count_bits);
                b.put(count_bits, count);
                if count == 0 { continue; }
                let fine = self.random.below(2);
                b.put(1, fine);
                for _ in 0..count {
                    b.put(band_bits, 1 + self.random.below(edges.len() - 1));
                    let order = self.random.below(order + 1);
                    b.put(order_bits, order);
                    if order == 0 { continue; }
                    b.put(1, self.random.below(2));
                    let compress = self.random.below(2);
                    b.put(1, compress);
                    for i in 0..order {
                        // Mild filters, the first two coefficients the largest, or the level runs away.
                        let bits = 3 + fine - compress;
                        let most = if i < 2 { 1 << (1 + fine) } else { 1 };
                        b.put(bits as u32, self.random.below(2 * most).wrapping_sub(most));
                    }
                }
            }
        }
        b.put(1, 0);

        for (group, &windows) in cut.groups.iter().enumerate() {
            for band in 0..cut.bands {
                let book = books[group * cut.bands + band];
                if !(1..=11).contains(&book) { continue; }
                let packing = PACKINGS[book - 1];
                let codes = &SPECTRAL_BOOKS[book - 1];
                for _ in 0..windows * usize::from(edges[band + 1] - edges[band]) / packing.lines {
                    let symbol = self.random.below(codes.symbols.len());
                    b.put_symbol(codes, symbol);
                    if packing.lowest != 0 { continue; }
                    let base = usize::from(packing.base);
                    let digits: Vec<_> = (0..packing.lines as u32).rev().map(|i| symbol / base.pow(i) % base).collect();
                    for _ in digits.iter().filter(|&&d| d != 0) { b.put(1, self.random.below(2)); }
                    for _ in digits.iter().filter(|&&d| book == usize::from(ESCAPE_BOOK) && d == 16) {
                        let ones = self.random.below(9);
                        b.put(ones as u32 + 1, (2 << ones) - 2);
                        b.put(ones as u32 + 4, self.random.below(16 << ones));
                    }
                }
            }
        }
    }
}
