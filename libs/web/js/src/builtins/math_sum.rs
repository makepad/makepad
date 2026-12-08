//! `Math.sumPrecise(items)` (ES2026 §21.3.2): the sum of an iterable of
//! Numbers as if they were added exactly and the result rounded once.
//!
//! Shewchuk's algorithm keeps the running sum as `partials`: doubles that do
//! not overlap, smallest first, whose exact sum is the sum so far. Adding a
//! value passes it through them with the error-free `two_sum`, so nothing is
//! lost. A sum that passes the largest double mid-way is brought back by
//! 2^1024, counted in `overflow`, so `[1e308, 1e308, -1e308]` is `1e308`.
//! The result is the partials added from the largest down, with the first
//! lost bit deciding a tie the way round-half-even would on the exact sum.
//!
//! Cost: O(partials) per value, and there are never more than about 40.

use super::arg;
use crate::atom::Atom;
use crate::error::JsResult;
use crate::value::JsValue;
use crate::vm::JsContext;

/// 2^1023: half of the amount one step of `overflow` stands for.
const HALF_STEP: f64 = f64::from_bits(0x7FE0_0000_0000_0000);
/// 2^970: half the gap between the two largest doubles.
const HALF_TOP_ULP: f64 = f64::from_bits(0x7C90_0000_0000_0000);

/// `hi` is `x + y` rounded and `lo` what the rounding lost, exactly, when
/// `|x| >= |y|`.
fn two_sum(x: f64, y: f64) -> (f64, f64) {
    let hi = x + y;
    (hi, y - (hi - x))
}

#[derive(Default)]
struct Sum {
    partials: Vec<f64>,
    /// How many times 2^1024 was taken out of the partials.
    overflow: i64,
}

impl Sum {
    /// Adds the finite `x`.
    fn add(&mut self, mut x: f64) {
        let mut used = 0;
        for i in 0..self.partials.len() {
            let mut y = self.partials[i];
            if x.abs() < y.abs() {
                std::mem::swap(&mut x, &mut y);
            }
            let (mut hi, mut lo) = two_sum(x, y);
            if hi.is_infinite() {
                let sign = hi.signum();
                self.overflow += sign as i64;
                x = (x - sign * HALF_STEP) - sign * HALF_STEP;
                if x.abs() < y.abs() {
                    std::mem::swap(&mut x, &mut y);
                }
                (hi, lo) = two_sum(x, y);
            }
            if lo != 0.0 {
                self.partials[used] = lo;
                used += 1;
            }
            x = hi;
        }
        self.partials.truncate(used);
        if x != 0.0 {
            self.partials.push(x);
        }
    }

    /// The exact sum, rounded to the nearest double, ties to even.
    fn finish(mut self) -> f64 {
        // The partials still to add are `self.partials[..left]`.
        let mut left = self.partials.len();
        let (mut hi, mut lo) = (0.0, 0.0);
        if self.overflow != 0 {
            let up = self.overflow > 0;
            let next = if left > 0 { self.partials[left - 1] } else { 0.0 };
            left = left.saturating_sub(1);
            let infinity = if up { f64::INFINITY } else { f64::NEG_INFINITY };
            if self.overflow.abs() > 1 || (up && next > 0.0) || (!up && next < 0.0) {
                return infinity;
            }
            // One step and the largest partial, at half scale so that the
            // addition cannot overflow.
            (hi, lo) = two_sum(self.overflow as f64 * HALF_STEP, next / 2.0);
            lo *= 2.0;
            if (2.0 * hi).is_infinite() {
                // Exactly half an ulp under 2^1024 rounds away, to infinity,
                // unless the rest of the sum pulls it back under the tie.
                let rest_pulls_back = left > 0 && (self.partials[left - 1] < 0.0) == up;
                let tie = hi.abs() == HALF_STEP && lo == if up { -HALF_TOP_ULP } else { HALF_TOP_ULP };
                return if tie && rest_pulls_back { f64::MAX.copysign(infinity) } else { infinity };
            }
            if lo != 0.0 {
                self.partials[left] = lo;
                left += 1;
                lo = 0.0;
            }
            hi *= 2.0;
        }
        while left > 0 && lo == 0.0 {
            left -= 1;
            (hi, lo) = two_sum(hi, self.partials[left]);
        }
        // Half an ulp was lost and more of the same sign follows: the exact
        // sum is past the tie, so the result is the next double.
        if left > 0 && ((lo < 0.0 && self.partials[left - 1] < 0.0) || (lo > 0.0 && self.partials[left - 1] > 0.0)) {
            let twice = lo * 2.0;
            let next = hi + twice;
            if twice == next - hi {
                hi = next;
            }
        }
        hi
    }
}

/// What the values seen so far make of the result, before the sum itself.
#[derive(Clone, Copy, PartialEq)]
enum State {
    /// Nothing but `-0`, or nothing at all.
    MinusZero,
    Finite,
    Infinite(bool),
    NotANumber,
}

pub(super) fn sum_precise(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let items = arg(args, 0);
    if items.is_nullish() {
        return Err(cx.vm.type_error("Math.sumPrecise takes an iterable"));
    }
    let method = cx.get_v(items, Atom::SYM_ITERATOR)?;
    if !cx.vm.is_callable(method) {
        return Err(cx.vm.type_error("Math.sumPrecise takes an iterable"));
    }
    let (mut sum, mut state) = (Sum::default(), State::MinusZero);
    // A throw from the visit closes the iterator.
    super::iterator::consume(cx, items, method, |cx, v, _| {
        let Some(n) = v.as_number() else {
            return Err(cx.vm.type_error("Math.sumPrecise adds only Numbers"));
        };
        state = match state {
            State::NotANumber => State::NotANumber,
            _ if n.is_nan() => State::NotANumber,
            State::Infinite(positive) if n.is_infinite() && positive != (n > 0.0) => State::NotANumber,
            _ if n.is_infinite() => State::Infinite(n > 0.0),
            State::Infinite(positive) => State::Infinite(positive),
            State::MinusZero if n == 0.0 && n.is_sign_negative() => State::MinusZero,
            _ => {
                sum.add(n);
                State::Finite
            }
        };
        Ok(())
    })?;
    Ok(JsValue::number(match state {
        State::MinusZero => -0.0,
        State::Finite => sum.finish(),
        State::Infinite(positive) => if positive { f64::INFINITY } else { f64::NEG_INFINITY },
        State::NotANumber => f64::NAN,
    }))
}
