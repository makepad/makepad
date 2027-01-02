//! Integer rate conversion between the 48 kHz of the hardware and the 16 kHz of the link.

const TAPS: usize = 72;

/// Half of a symmetric low-pass, in 1/32768: a sinc cut at 8 kHz under a Kaiser window (beta 6).
/// Flat within 0.11 dB to 6.8 kHz and 48 dB down from 9.2 kHz on, so what folds back lands above
/// 6.8 kHz. The sum of all taps is 32500: no steady tone gains level, so none can clip.
const HALF: [i16; TAPS / 2] = [
    -2, -7, -5, 7, 20, 13, -17, -43, -27, 33, 79, 48,
    -57, -135, -80, 93, 218, 126, -146, -336, -193, 222, 509, 292,
    -335, -772, -446, 519, 1219, 726, -880, -2200, -1439, 2041, 6864, 10341,
];

const ABSOLUTE_GAIN: i32 = {
    let mut sum = 0;
    let mut i = 0;
    while i < HALF.len() {
        sum += 2 * (HALF[i] as i32).abs();
        i += 1;
    }
    sum
};
// The accumulator holds the worst input there is.
const _: () = assert!(ABSOLUTE_GAIN as i64 * 32768 + (1 << 14) <= i32::MAX as i64);

/// 48 kHz to 16 kHz, mono. Delays by 0.74 ms.
pub struct Decimator3 {
    /// The last `TAPS` samples, twice, so that they are always contiguous somewhere.
    history: [i16; 2 * TAPS],
    next: usize,
    phase: u8,
}

impl Default for Decimator3 {
    fn default() -> Self {
        Self::new()
    }
}

impl Decimator3 {
    pub const fn new() -> Self {
        Self { history: [0; 2 * TAPS], next: 0, phase: 0 }
    }

    /// Takes one sample, and returns one for every third.
    pub fn push(&mut self, sample: i16) -> Option<i16> {
        self.history[self.next] = sample;
        self.history[self.next + TAPS] = sample;
        self.next = (self.next + 1) % TAPS;
        self.phase = (self.phase + 1) % 3;
        if self.phase != 0 {
            return None;
        }
        let window = &self.history[self.next..self.next + TAPS];
        let (old, new) = window.split_at(TAPS / 2);
        let mut sum = 1 << 14;
        for ((&tap, &a), &b) in HALF.iter().zip(old).zip(new.iter().rev()) {
            sum += i32::from(tap) * (i32::from(a) + i32::from(b));
        }
        Some((sum >> 15).clamp(-32768, 32767) as i16)
    }
}

/// The point `phase` thirds of the way from `from` to `to`, at most `to`.
pub fn interpolate3(from: i16, to: i16, phase: u8) -> i16 {
    let (from, to) = (i32::from(from), i32::from(to));
    // Between the two, so it fits.
    (from + (to - from) * i32::from(phase.min(3)) / 3) as i16
}

/// One channel from two. It cannot clip.
pub fn average([left, right]: [i16; 2]) -> i16 {
    (i32::from(left) + i32::from(right) >> 1) as i16
}
