//! individual_channel_stream: one channel's side information and quantized spectrum.

use super::tables::{
    Book, RateBands, ESCAPE_BOOK, LONGEST_CODE, PACKINGS, SCALEFACTOR_BOOK, SCALEFACTOR_LOWEST, SPECTRAL_BOOKS,
};
use crate::mp3::bits::BitReader;
use crate::AudioError;
use relax_attr::relax;

/// Section codebooks that carry no spectrum: the bands are silent, noise, or a copy of the left
/// channel in opposite phase or in phase.
pub(super) const ZERO: u8 = 0;
pub(super) const NOISE: u8 = 13;
pub(super) const INTENSITY_OPPOSITE: u8 = 14;
pub(super) const INTENSITY: u8 = 15;

/// The most bands a frame has: 15 in each of eight short windows.
pub(super) const MAX_BANDS: usize = 8 * 15;

/// Scalefactors that leave a line as it is, and the noise energies' distance from the global gain.
const UNITY_SCALEFACTOR: i32 = 100;
const NOISE_OFFSET: i32 = 90;

/// The highest filter order of the low complexity profile, in a long and in a short window.
const TNS_ORDER_LONG: usize = 12;
const TNS_ORDER_SHORT: usize = 7;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum WindowSequence {
    #[default]
    Long,
    /// A long window that ends as a short one.
    Start,
    EightShort,
    /// A long window that begins as a short one.
    Stop,
}

/// ics_info: how the frame's window is cut up.
#[derive(Clone, Copy)]
pub(super) struct Layout {
    pub sequence: WindowSequence,
    /// Kaiser-Bessel derived window slopes instead of sine ones.
    pub kaiser: bool,
    /// Bands sent for each group.
    pub bands: usize,
    pub groups: usize,
    /// Windows in each group.
    group_windows: [u8; 8],
    /// Where each band of a window starts, and the end of the window.
    pub edges: &'static [u16],
}

impl Layout {
    pub(super) fn silent(rate: &RateBands) -> Self {
        Self { sequence: WindowSequence::Long, kaiser: false, bands: 0, groups: 1, group_windows: [1; 8], edges: rate.long }
    }

    pub(super) fn read(r: &mut BitReader, rate: &RateBands) -> Result<Self, AudioError> {
        if r.read(1) != 0 {
            return Err(AudioError::Corrupt("AAC reserved window bit"));
        }
        let sequence = match r.read(2) {
            0 => WindowSequence::Long,
            1 => WindowSequence::Start,
            2 => WindowSequence::EightShort,
            _ => WindowSequence::Stop,
        };
        let kaiser = r.read(1) != 0;
        let mut layout = Self { sequence, kaiser, ..Self::silent(rate) };
        if sequence == WindowSequence::EightShort {
            layout.edges = rate.short;
            layout.bands = r.read(4) as usize;
            // One bit for each window after the first: whether it joins the group before it.
            let joins = r.read(7);
            for i in (0..7).rev() {
                if joins >> i & 1 != 0 {
                    layout.group_windows[layout.groups - 1] += 1;
                } else {
                    layout.groups += 1;
                }
            }
        } else {
            layout.bands = r.read(6) as usize;
            if r.read(1) != 0 {
                return Err(AudioError::Unsupported("AAC prediction"));
            }
        }
        if layout.bands >= layout.edges.len() {
            return Err(AudioError::Corrupt("AAC scalefactor bands beyond the window"));
        }
        Ok(layout)
    }

    /// Lines in one window.
    pub(super) fn window_lines(&self) -> usize {
        if self.sequence == WindowSequence::EightShort { 128 } else { 1024 }
    }

    fn windows(&self) -> usize {
        1024 / self.window_lines()
    }

    /// Whether `other`'s bands are the same lines.
    pub(super) fn same_cut(&self, other: &Self) -> bool {
        self.window_lines() == other.window_lines() && self.groups == other.groups && self.group_windows == other.group_windows
    }

    /// The windows of each group: the first and how many.
    pub(super) fn group_spans(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        let mut next = 0;
        self.group_windows[..self.groups].iter().map(move |&windows| {
            let first = next;
            next += usize::from(windows);
            (first, usize::from(windows))
        })
    }

    /// The lines of `band` in window `window`.
    pub(super) fn lines(&self, window: usize, band: usize) -> std::ops::Range<usize> {
        let start = window * self.window_lines();
        start + usize::from(self.edges[band])..start + usize::from(self.edges[band + 1])
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct TnsFilter {
    /// Bands, counted down from the end of the filter above.
    pub bands: usize,
    pub order: usize,
    pub downward: bool,
    /// Reflection coefficients.
    pub reflection: [f64; TNS_ORDER_LONG],
}

/// One channel's frame.
pub(super) struct Channel {
    pub layout: Layout,
    /// By group and band, `layout.bands` to a group: the codebook, and its scalefactor, noise energy
    /// or intensity position.
    pub books: [u8; MAX_BANDS],
    pub scales: [i32; MAX_BANDS],
    /// Each window's filters. A short window has one at most.
    pub tns: [[TnsFilter; 3]; 8],
    pub spectrum: Box<[f32; 1024]>,
}

impl Channel {
    pub(super) fn new(rate: &RateBands) -> Self {
        Self {
            layout: Layout::silent(rate),
            books: [ZERO; MAX_BANDS],
            scales: [0; MAX_BANDS],
            tns: Default::default(),
            spectrum: Box::new([0.0; 1024]),
        }
    }

    /// Reads the channel. `shared` is the layout of a pair that has one for both.
    pub(super) fn read(&mut self, r: &mut BitReader, rate: &RateBands, shared: Option<Layout>, powers: &Powers) -> Result<(), AudioError> {
        let global_gain = r.read(8) as i32;
        self.layout = match shared {
            Some(layout) => layout,
            None => Layout::read(r, rate)?,
        };
        self.read_sections(r)?;
        self.read_scales(r, global_gain)?;
        let short = self.layout.sequence == WindowSequence::EightShort;
        let mut pulses = [(0usize, 0i16); 4];
        if r.read(1) != 0 {
            if short {
                return Err(AudioError::Corrupt("AAC pulses in short windows"));
            }
            self.read_pulses(r, &mut pulses)?;
        }
        self.tns = Default::default();
        if r.read(1) != 0 {
            self.read_tns(r, short)?;
        }
        if r.read(1) != 0 {
            return Err(AudioError::Unsupported("AAC gain control"));
        }
        self.read_spectrum(r, &pulses, powers)?;
        // Silence decodes from the zeros past the end too.
        if r.overran() { Err(AudioError::Truncated) } else { Ok(()) }
    }

    fn read_sections(&mut self, r: &mut BitReader) -> Result<(), AudioError> {
        let Layout { bands, groups, .. } = self.layout;
        let length_bits = if self.layout.sequence == WindowSequence::EightShort { 3 } else { 5 };
        let more = (1 << length_bits) - 1;
        for group in self.books[..groups * bands].chunks_exact_mut(bands.max(1)) {
            let mut at = 0;
            while at < bands {
                let book = r.read(4) as u8;
                if book == 12 {
                    return Err(AudioError::Corrupt("AAC codebook 12"));
                }
                let mut end = at;
                loop {
                    let step = r.read(length_bits) as usize;
                    end += step;
                    if step != more { break; }
                }
                if r.overran() {
                    return Err(AudioError::Truncated);
                }
                if end == at {
                    return Err(AudioError::Corrupt("AAC section without bands"));
                }
                group.get_mut(at..end).ok_or(AudioError::Corrupt("AAC section beyond the last band"))?.fill(book);
                at = end;
            }
        }
        Ok(())
    }

    fn read_scales(&mut self, r: &mut BitReader, global_gain: i32) -> Result<(), AudioError> {
        // Each kind goes on from its own last value.
        let (mut scalefactor, mut position, mut energy) = (global_gain, 0, global_gain - NOISE_OFFSET);
        let mut first_energy = true;
        let count = self.layout.groups * self.layout.bands;
        for (scale, &book) in self.scales[..count].iter_mut().zip(&self.books) {
            let last = match book {
                ZERO => {
                    *scale = 0;
                    continue;
                }
                NOISE => &mut energy,
                INTENSITY | INTENSITY_OPPOSITE => &mut position,
                _ => &mut scalefactor,
            };
            *last += if book == NOISE && std::mem::take(&mut first_energy) {
                r.read(9) as i32 - 256
            } else {
                i32::from(read_symbol(r, &SCALEFACTOR_BOOK)) + SCALEFACTOR_LOWEST
            };
            // The standard's range for scalefactors, which no real energy or position leaves either.
            if !(if book < NOISE { 0 } else { -255 }..=255).contains(last) {
                return Err(AudioError::Corrupt("AAC scalefactor out of range"));
            }
            *scale = *last;
        }
        Ok(())
    }

    fn read_pulses(&self, r: &mut BitReader, pulses: &mut [(usize, i16); 4]) -> Result<(), AudioError> {
        let count = r.read(2) as usize + 1;
        let band = r.read(6) as usize;
        let beyond = AudioError::Corrupt("AAC pulse beyond the window");
        let Some(&start) = self.layout.edges[..self.layout.edges.len() - 1].get(band) else { return Err(beyond) };
        let mut line = usize::from(start);
        for pulse in &mut pulses[..count] {
            line += r.read(5) as usize;
            *pulse = (line, r.read(4) as i16);
        }
        if line < 1024 { Ok(()) } else { Err(beyond) }
    }

    fn read_tns(&mut self, r: &mut BitReader, short: bool) -> Result<(), AudioError> {
        let (count_bits, band_bits, order_bits, max_order) =
            if short { (1, 4, 3, TNS_ORDER_SHORT) } else { (2, 6, 5, TNS_ORDER_LONG) };
        for filters in &mut self.tns[..self.layout.windows()] {
            let count = r.read(count_bits) as usize;
            if count == 0 { continue; }
            let resolution = 3 + r.read(1);
            for filter in &mut filters[..count] {
                filter.bands = r.read(band_bits) as usize;
                filter.order = r.read(order_bits) as usize;
                if filter.order == 0 { continue; }
                if filter.order > max_order {
                    return Err(AudioError::Corrupt("AAC TNS order"));
                }
                filter.downward = r.read(1) != 0;
                let bits = resolution - r.read(1);
                for c in &mut filter.reflection[..filter.order] {
                    let raw = r.read(bits) as i32;
                    let value = if raw >> (bits - 1) != 0 { raw - (1 << bits) } else { raw } as f64;
                    // The steps are finer on the negative side, which has one value more.
                    let steps = (1 << (resolution - 1)) as f64 + if value < 0.0 { 0.5 } else { -0.5 };
                    *c = (value * std::f64::consts::FRAC_PI_2 / steps).sin();
                }
            }
        }
        Ok(())
    }

    /// Reads the quantized lines and scales them.
    #[relax(O3, always)]
    fn read_spectrum(&mut self, r: &mut BitReader, pulses: &[(usize, i16)], powers: &Powers) -> Result<(), AudioError> {
        self.spectrum.fill(0.0);
        let layout = self.layout;
        let bands = layout.bands;
        for (group, (first, windows)) in layout.group_spans().enumerate() {
            for band in 0..bands {
                let at = group * bands + band;
                let book = self.books[at];
                if book == ZERO || book >= NOISE { continue; }
                let scale = quarter_power(self.scales[at] - UNITY_SCALEFACTOR);
                for window in first..first + windows {
                    let lines = layout.lines(window, band);
                    let start = lines.start;
                    let out = &mut self.spectrum[lines];
                    let mut quantized = [0i16; MAX_BAND_LINES];
                    let quantized = &mut quantized[..out.len()];
                    read_lines(r, book, quantized)?;
                    for &(line, amplitude) in pulses {
                        // Four pulses can meet on a line. The standard counts away from zero, and a
                        // silent line down.
                        if let Some(q) = line.checked_sub(start).and_then(|i| quantized.get_mut(i)) {
                            *q += if *q > 0 { amplitude } else { -amplitude };
                        }
                    }
                    for (out, &q) in out.iter_mut().zip(&*quantized) {
                        if q != 0 { *out = powers.dequantize(q) * scale; }
                    }
                }
            }
        }
        Ok(())
    }
}

/// The widest band, the last of a 48 kHz long window.
const MAX_BAND_LINES: usize = 96;

/// The next symbol of a codebook. The codes are complete, so every bit pattern is one; past the end of
/// the data the zeros the reader gives decode too, and the reader remembers the overrun.
#[inline]
#[relax(O3, always)]
fn read_symbol(r: &mut BitReader, book: &Book) -> u16 {
    let window = r.peek(LONGEST_CODE);
    // The first codeword of the current length, and where its symbol is.
    let (mut first, mut index) = (0u32, 0u32);
    for (len, &count) in (1u32..).zip(book.counts) {
        first <<= 1;
        let past = (window >> (LONGEST_CODE - len)) - first;
        if past < u32::from(count) {
            r.skip(len as usize);
            return book.symbols[(index + past) as usize];
        }
        first += u32::from(count);
        index += u32::from(count);
    }
    unreachable!("a complete code")
}

#[inline]
#[relax(O3, always)]
fn read_lines(r: &mut BitReader, book: u8, lines: &mut [i16]) -> Result<(), AudioError> {
    let index = usize::from(book) - 1;
    let (codes, packing) = (&SPECTRAL_BOOKS[index], PACKINGS[index]);
    for tuple in lines.chunks_exact_mut(packing.lines) {
        let mut symbol = read_symbol(r, codes);
        for line in tuple.iter_mut().rev() {
            *line = (symbol % packing.base) as i16 + packing.lowest;
            symbol /= packing.base;
        }
        if packing.lowest != 0 { continue; }
        // The signs of all the tuple's lines come before its escape words.
        let mut negative = [false; 4];
        for (negative, _) in negative.iter_mut().zip(&*tuple).filter(|(_, line)| **line != 0) {
            *negative = r.read_bit() != 0;
        }
        for (line, negative) in tuple.iter_mut().zip(negative) {
            if book == ESCAPE_BOOK && *line == 16 { *line = read_escape(r)?; }
            if negative { *line = -*line; }
        }
    }
    Ok(())
}

/// A magnitude from 16 to 8191: a run of ones, a zero, and a word four bits longer than the run.
fn read_escape(r: &mut BitReader) -> Result<i16, AudioError> {
    let ones = (!(r.peek(9) << 23)).leading_zeros();
    if ones > 8 {
        return Err(AudioError::Corrupt("AAC escape word"));
    }
    r.skip(ones as usize + 1);
    Ok((1 << (ones + 4)) + r.read(ones + 4) as i16)
}

/// `n^(4/3)` for the quantized values that make up most of a spectrum.
pub(super) struct Powers([f32; 128]);

impl Powers {
    pub(super) fn new() -> Self {
        Self(std::array::from_fn(|n| four_thirds(n as f32)))
    }

    #[inline]
    fn dequantize(&self, q: i16) -> f32 {
        let n = q.unsigned_abs();
        let power = self.0.get(usize::from(n)).copied().unwrap_or_else(|| four_thirds(f32::from(n)));
        if q < 0 { -power } else { power }
    }
}

fn four_thirds(n: f32) -> f32 {
    n * n.cbrt()
}

/// `2^(quarters / 4)`.
pub(super) fn quarter_power(quarters: i32) -> f32 {
    (quarters as f32 * 0.25).exp2()
}
