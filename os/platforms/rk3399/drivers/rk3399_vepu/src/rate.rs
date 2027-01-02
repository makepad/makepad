//! Rate control per picture, in software (§3.9). Every picture has one QP; the next one of its
//! kind moves by what the last one's size says, as the quantiser step doubles every 6 QP.

use crate::regs::{INIT_QP, SKIP_RELUCTANCE, SKIP_RELUCTANCE_CALM};

pub const QP_MIN: u8 = 18;
pub const QP_MAX: u8 = 42;
/// What a caller that names no rate gets.
pub const DEFAULT_KBPS: u32 = 12_000;
/// The level's rate for this encoder.
pub const MAX_KBPS: u32 = 20_000;
/// The encoder's rated picture rate at 1080 rows.
pub const PICTURES_PER_SECOND: u32 = 30;
/// An IDR may take this many P pictures' share.
const IDR_SHARE: u32 = 8;
/// After a P picture below this part of its share, nothing but small things moves.
const CALM_PART: u32 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateControl {
    idr_qp: u8,
    p_qp: u8,
    calm: bool,
}

impl Default for RateControl {
    fn default() -> Self {
        Self { idr_qp: INIT_QP, p_qp: INIT_QP, calm: false }
    }
}

/// `clamp(round(6 * log2(actual / target)), -3, 3)`.
fn steps(actual: u32, target: u32) -> i8 {
    let ratio = u64::from(actual) * 1024 / u64::from(target.max(1));
    // 1024 * 2^((n - 0.5) / 6) for n = 1, 2, 3, and their reciprocals.
    match ratio {
        1367.. => 3,
        1218.. => 2,
        1085.. => 1,
        967.. => 0,
        862.. => -1,
        768.. => -2,
        _ => -3,
    }
}

impl RateControl {
    pub fn qp(&self, idr: bool) -> u8 {
        if idr { self.idr_qp } else { self.p_qp }
    }

    /// Remnants are cleared while that costs little: a scroll leaves small errors everywhere.
    pub fn skip_reluctance(&self) -> u8 {
        if self.calm { SKIP_RELUCTANCE_CALM } else { SKIP_RELUCTANCE }
    }

    /// The bytes a picture may take at `kbps` (0: [`DEFAULT_KBPS`]).
    pub fn target_bytes(kbps: u32, idr: bool) -> u32 {
        let kbps = if kbps == 0 { DEFAULT_KBPS } else { kbps.min(MAX_KBPS) };
        let picture = kbps * 125 / PICTURES_PER_SECOND;
        if idr { picture * IDR_SHARE } else { picture }
    }

    /// Records a delivered picture of `bytes`.
    pub fn done(&mut self, idr: bool, bytes: u32, kbps: u32) {
        let target = Self::target_bytes(kbps, idr);
        self.calm = !idr && bytes < target / CALM_PART;
        self.step(idr, steps(bytes, target));
    }

    /// A picture that did not fit the stream buffer: the next one is much coarser.
    pub fn overflowed(&mut self) {
        self.calm = false;
        self.step(true, 6);
        self.step(false, 6);
    }

    fn step(&mut self, idr: bool, by: i8) {
        let qp = if idr { &mut self.idr_qp } else { &mut self.p_qp };
        *qp = qp.saturating_add_signed(by).clamp(QP_MIN, QP_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qp_follows_the_size_by_at_most_three_steps() {
        for (actual, step) in [(1000, 0), (1050, 0), (1100, 1), (1200, 2), (1400, 3), (9000, 3), (950, 0), (900, -1), (800, -2), (700, -3), (0, -3)] {
            assert_eq!(steps(actual, 1000), step, "{actual}");
            let exact = if actual == 0 { -3 } else { (6.0 * (f64::from(actual) / 1000.0).log2()).round().clamp(-3.0, 3.0) as i8 };
            assert_eq!(step, exact, "{actual}");
        }
        assert_eq!(steps(u32::MAX, 0), 3);
    }

    #[test]
    fn idr_and_p_pictures_have_their_own_qp_within_bounds() {
        let mut rc = RateControl::default();
        assert_eq!((rc.qp(true), rc.qp(false)), (26, 26));
        for _ in 0..20 {
            rc.done(false, 4_000_000, 12_000);
        }
        assert_eq!((rc.qp(true), rc.qp(false)), (26, QP_MAX));
        for _ in 0..20 {
            rc.done(false, 30, 12_000);
        }
        assert_eq!((rc.qp(false), rc.skip_reluctance()), (QP_MIN, SKIP_RELUCTANCE_CALM));
        rc.done(false, 3_125, 12_000);
        assert_eq!(rc.skip_reluctance(), SKIP_RELUCTANCE);
        rc.overflowed();
        assert_eq!((rc.qp(true), rc.qp(false)), (32, QP_MIN + 6));
        assert_eq!(RateControl::target_bytes(0, false), RateControl::target_bytes(DEFAULT_KBPS, false));
        assert_eq!(RateControl::target_bytes(12_000, true), 400_000);
        assert_eq!(RateControl::target_bytes(u32::MAX, false), RateControl::target_bytes(MAX_KBPS, false));
    }
}
