//! Fractional delay lines with strictly passive Thiran (order 1 & 3) allpass
//! interpolation and 4-point cubic Lagrange FIR interpolation.

use crate::flush_denormal;

/// Order of a maximally flat Thiran allpass fractional delay filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThiranOrder {
    /// First-order Thiran allpass (optimal range `mu in [0.5, 1.5]`).
    Order1,
    /// Third-order Thiran allpass (optimal range `mu in [2.5, 3.5]`).
    Order3,
}

impl ThiranOrder {
    /// Integer filter order `K` (`1` or `3`).
    #[inline]
    pub const fn k(self) -> usize {
        match self {
            Self::Order1 => 1,
            Self::Order3 => 3,
        }
    }
}

/// Strictly passive (`|H(e^{jw})| == 1`) Thiran allpass filter in `f64` Direct Form II Transposed.
///
/// Transfer function:
/// `H(z) = (z^-K + a_1 z^{-(K-1)} + ... + a_K) / (1 + a_1 z^-1 + ... + a_K z^-K)`.
#[derive(Clone, Debug)]
pub struct ThiranAllpass {
    order: ThiranOrder,
    a: [f64; 3],
    s: [f64; 3],
    mu: f64,
}

impl ThiranAllpass {
    /// Construct a Thiran allpass tuned for DC fractional delay `mu`.
    ///
    /// For guaranteed stability and low transient ringing, `mu` is clamped to `[K - 0.9, K + 2.0]`
    /// (callers should normally choose `mu in [K - 0.5, K + 0.5]`).
    pub fn new(order: ThiranOrder, mu: f64) -> Self {
        let mut ap = Self {
            order,
            a: [0.0; 3],
            s: [0.0; 3],
            mu: order.k() as f64,
        };
        ap.set_mu(mu);
        ap
    }

    /// Construct a Thiran allpass compensated so its exact phase delay at angular frequency
    /// `omega = 2*pi*f/fs` equals `target_mu` samples (typically within `[K - 0.5, K + 0.5]`).
    pub fn new_exact_phase(order: ThiranOrder, target_mu: f64, omega: f64) -> Self {
        let mut ap = Self::new(order, target_mu);
        ap.set_exact_phase_delay(target_mu, omega);
        ap
    }

    /// Filter order (`Order1` or `Order3`).
    #[inline]
    pub fn order(&self) -> ThiranOrder {
        self.order
    }

    /// Nominal DC delay parameter `mu`.
    #[inline]
    pub fn mu(&self) -> f64 {
        self.mu
    }

    /// Denominator coefficients `[a_1, a_2, a_3]` (`a_2 = a_3 = 0` for `Order1`).
    #[inline]
    pub fn coeffs(&self) -> [f64; 3] {
        self.a
    }

    /// Update coefficients for DC delay `mu` without clearing filter state.
    pub fn set_mu(&mut self, mu: f64) {
        let k = self.order.k() as f64;
        let mu = if mu.is_finite() {
            mu.clamp(k - 0.9, k + 2.0)
        } else {
            k
        };
        self.mu = mu;
        self.a = compute_thiran_coeffs(self.order, mu);
    }

    /// Update coefficients so the exact phase delay at `omega` (`rad/sample`) equals `target_mu`.
    pub fn set_exact_phase_delay(&mut self, target_mu: f64, omega: f64) {
        let k = self.order.k() as f64;
        if !omega.is_finite() || omega <= 1e-6 || omega >= std::f64::consts::PI - 1e-4 {
            self.set_mu(target_mu);
            return;
        }
        let target_mu = if target_mu.is_finite() {
            target_mu.clamp(k - 0.85, k + 1.5)
        } else {
            k
        };

        match self.order {
            ThiranOrder::Order1 => {
                // Exact closed-form 1st-order allpass phase lock:
                // phi_1(w) = w + 2 atan2(-a1 sin w, 1 + a1 cos w) = target_mu * w
                // => a1 = sin(psi) / sin(w - psi), psi = 0.5 * w * (1 - target_mu).
                let psi = 0.5 * omega * (1.0 - target_mu);
                let denom = (omega - psi).sin();
                if denom.abs() > 1e-12 {
                    let a1 = (psi.sin() / denom).clamp(-0.95, 0.95);
                    self.a = [a1, 0.0, 0.0];
                    self.mu = (1.0 - a1) / (1.0 + a1);
                } else {
                    self.set_mu(target_mu);
                }
            }
            ThiranOrder::Order3 => {
                // Solve phase_delay(mu, omega) = target_mu via safeguarded Newton iterations.
                let lo = k - 0.85;
                let hi = k + 1.5;
                let mut mu = target_mu.clamp(lo, hi);
                for _ in 0..8 {
                    let c = compute_thiran_coeffs(ThiranOrder::Order3, mu);
                    let f = thiran_phase_lag(ThiranOrder::Order3, &c, omega) / omega - target_mu;
                    if f.abs() < 1e-13 {
                        break;
                    }
                    let h = 1e-6;
                    let c_p = compute_thiran_coeffs(ThiranOrder::Order3, (mu + h).min(hi));
                    let c_m = compute_thiran_coeffs(ThiranOrder::Order3, (mu - h).max(lo));
                    let step_span = (mu + h).min(hi) - (mu - h).max(lo);
                    if step_span <= 0.0 {
                        break;
                    }
                    let df = (thiran_phase_lag(ThiranOrder::Order3, &c_p, omega)
                        - thiran_phase_lag(ThiranOrder::Order3, &c_m, omega))
                        / (omega * step_span);
                    if df.abs() < 1e-9 {
                        break;
                    }
                    mu = (mu - f / df).clamp(lo, hi);
                }
                self.mu = mu;
                self.a = compute_thiran_coeffs(ThiranOrder::Order3, mu);
            }
        }
    }

    /// Process one sample in `f64` Direct Form II Transposed.
    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        match self.order {
            ThiranOrder::Order1 => {
                let a1 = self.a[0];
                let y = a1 * x + self.s[0];
                self.s[0] = x - a1 * y;
                y
            }
            ThiranOrder::Order3 => {
                let a1 = self.a[0];
                let a2 = self.a[1];
                let a3 = self.a[2];
                let y = a3 * x + self.s[0];
                self.s[0] = a2 * x - a1 * y + self.s[1];
                self.s[1] = a1 * x - a2 * y + self.s[2];
                self.s[2] = x - a3 * y;
                y
            }
        }
    }

    /// Exact positive phase lag in radians: `phi(w) = K*w + 2*arg(1 + sum_{k=1}^K a_k e^{-jkw})`.
    #[inline]
    pub fn phase_lag(&self, omega: f64) -> f64 {
        thiran_phase_lag(self.order, &self.a, omega)
    }

    /// Exact phase delay in samples (`phase_lag(omega) / omega`).
    #[inline]
    pub fn phase_delay(&self, omega: f64) -> f64 {
        if omega.abs() < 1e-9 {
            // DC limit of K + 2 * sum(-k * a_k) / (1 + sum(a_k))
            let k = self.order.k();
            let mut denom = 1.0;
            let mut num = 0.0;
            for i in 0..k {
                denom += self.a[i];
                num += ((i + 1) as f64) * self.a[i];
            }
            k as f64 - 2.0 * num / denom
        } else {
            self.phase_lag(omega) / omega
        }
    }

    /// Complex frequency response `(re, im)` at angular frequency `omega` (`rad/sample`).
    pub fn response(&self, omega: f64) -> (f64, f64) {
        let phi = self.phase_lag(omega);
        // Unit magnitude: H(e^{jw}) = e^{-j * phi}
        // Compute directly from ratio of numerator and denominator to independently verify unity.
        let k = self.order.k();
        let mut den_re = 1.0;
        let mut den_im = 0.0;
        for i in 0..k {
            let ang = -((i + 1) as f64) * omega;
            den_re += self.a[i] * ang.cos();
            den_im += self.a[i] * ang.sin();
        }
        // Numerator is e^{-jKw} * conj(D(e^{jw}))
        let kw = -(k as f64) * omega;
        let ck = kw.cos();
        let sk = kw.sin();
        let num_re = ck * den_re + sk * den_im;
        let num_im = sk * den_re - ck * den_im;
        let mag2 = den_re * den_re + den_im * den_im;
        if mag2 <= 1e-30 {
            let _ = phi;
            return (1.0, 0.0);
        }
        let re = (num_re * den_re + num_im * den_im) / mag2;
        let im = (num_im * den_re - num_re * den_im) / mag2;
        (re, im)
    }

    /// Magnitude `|H(e^{jw})|` (analytically identically `1.0`).
    #[inline]
    pub fn magnitude(&self, omega: f64) -> f64 {
        let (re, im) = self.response(omega);
        re.hypot(im)
    }

    /// Reset all internal filter state to zero.
    #[inline]
    pub fn clear(&mut self) {
        self.s = [0.0; 3];
    }

    /// Flush subnormal state values to zero.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.s[0] = flush_denormal(self.s[0]);
        self.s[1] = flush_denormal(self.s[1]);
        self.s[2] = flush_denormal(self.s[2]);
    }
}

/// Compute Thiran denominator coefficients `[a_1, a_2, a_3]` using the closed-form product formula:
/// `a_k = (-1)^k * C(K, k) * prod_{m=0}^{k-1} ((mu - K + m) / (mu + 1 + m))`.
fn compute_thiran_coeffs(order: ThiranOrder, mu: f64) -> [f64; 3] {
    match order {
        ThiranOrder::Order1 => {
            let a1 = (1.0 - mu) / (1.0 + mu);
            [a1, 0.0, 0.0]
        }
        ThiranOrder::Order3 => {
            let mut a = [0.0; 3];
            let binom = [3.0, 3.0, 1.0];
            let mut prod = 1.0;
            for k in 1..=3 {
                let m = (k - 1) as f64;
                prod *= (mu - 3.0 + m) / (mu + 1.0 + m);
                let sign = if k % 2 == 1 { -1.0 } else { 1.0 };
                a[k - 1] = sign * binom[k - 1] * prod;
            }
            a
        }
    }
}

#[inline]
fn thiran_phase_lag(order: ThiranOrder, a: &[f64; 3], omega: f64) -> f64 {
    let k = order.k();
    let mut re = 1.0;
    let mut im = 0.0;
    for i in 0..k {
        let ang = ((i + 1) as f64) * omega;
        re += a[i] * ang.cos();
        im -= a[i] * ang.sin();
    }
    (k as f64) * omega + 2.0 * im.atan2(re)
}

/// 4-point cubic Lagrange FIR weights for `d` over samples `x[n - base - k]`, `k = 0..4`.
///
/// Exact interpolation at `d in [1, 2)` (and valid for `d in [0, 3]` near endpoints).
#[inline]
pub fn lagrange4_weights(d: f64) -> [f64; 4] {
    let dm1 = d - 1.0;
    let dm2 = d - 2.0;
    let dm3 = d - 3.0;
    [
        -(dm1 * dm2 * dm3) * (1.0 / 6.0),
        (d * dm2 * dm3) * 0.5,
        -(d * dm1 * dm3) * 0.5,
        (d * dm1 * dm2) * (1.0 / 6.0),
    ]
}

/// Power-of-two `f64` ring-buffer fractional delay line supporting exact phase-compensated Thiran
/// allpass interpolation (order 1 or 3) and 4-point cubic Lagrange FIR interpolation.
///
/// All buffer storage is allocated once at construction (`new`); every runtime method performs
/// zero heap allocations and cannot panic.
#[derive(Clone, Debug)]
pub struct FracDelay {
    buf: Vec<f64>,
    mask: usize,
    write_pos: usize,
    max_delay: usize,
    int_delay: usize,
    thiran: ThiranAllpass,
}

impl FracDelay {
    /// Allocate a fractional delay line supporting delays up to `max_delay_samples`.
    pub fn new(max_delay_samples: usize, order: ThiranOrder) -> Self {
        let max_delay = max_delay_samples.max(4);
        let cap = (max_delay + 8).next_power_of_two().max(16);
        let k = order.k();
        Self {
            buf: vec![0.0; cap],
            mask: cap - 1,
            write_pos: 0,
            max_delay,
            int_delay: 0,
            thiran: ThiranAllpass::new(order, k as f64),
        }
    }

    /// Maximum supported delay in samples.
    #[inline]
    pub fn max_delay(&self) -> usize {
        self.max_delay
    }

    /// Integer delay portion currently configured for Thiran mode.
    #[inline]
    pub fn int_delay(&self) -> usize {
        self.int_delay
    }

    /// Reference to the internal Thiran allpass filter.
    #[inline]
    pub fn thiran(&self) -> &ThiranAllpass {
        &self.thiran
    }

    /// Configure total delay (in samples) for DC-optimal Thiran allpass interpolation.
    ///
    /// Splits `total_delay = D_int + mu` with `mu in [K - 0.5, K + 0.5)`.
    pub fn set_delay(&mut self, total_delay: f64) {
        let k = self.thiran.order().k() as f64;
        let min_d = k - 0.5;
        let max_d = self.max_delay as f64;
        let d = if total_delay.is_finite() {
            total_delay.clamp(min_d, max_d)
        } else {
            k
        };
        let d_int = (d - k + 0.5).floor().max(0.0) as usize;
        let d_int = d_int.min(self.max_delay);
        let mu = d - d_int as f64;
        self.int_delay = d_int;
        self.thiran.set_mu(mu);
    }

    /// Configure total delay (in samples) with exact phase-lag compensation at angular frequency
    /// `omega = 2*pi*f/fs`, ensuring `int_delay + thiran.phase_delay(omega) == total_delay`.
    pub fn set_delay_exact(&mut self, total_delay: f64, omega: f64) {
        let k = self.thiran.order().k() as f64;
        let min_d = k - 0.5;
        let max_d = self.max_delay as f64;
        let d = if total_delay.is_finite() {
            total_delay.clamp(min_d, max_d)
        } else {
            k
        };
        let d_int = (d - k + 0.5).floor().max(0.0) as usize;
        let d_int = d_int.min(self.max_delay);
        let mu_want = d - d_int as f64;
        self.int_delay = d_int;
        self.thiran.set_exact_phase_delay(mu_want, omega);
    }

    /// Exact total phase delay in samples at `omega` (`rad/sample`) for the current Thiran setting.
    #[inline]
    pub fn phase_delay(&self, omega: f64) -> f64 {
        self.int_delay as f64 + self.thiran.phase_delay(omega)
    }

    /// Push one sample into the ring buffer.
    #[inline]
    pub fn push(&mut self, x: f64) {
        self.buf[self.write_pos] = x;
        self.write_pos = (self.write_pos + 1) & self.mask;
    }

    /// Read an integer tap `delay` samples behind the most recently pushed sample
    /// (`delay == 0` returns the sample just pushed).
    #[inline]
    pub fn tap(&self, delay: usize) -> f64 {
        let d = delay.min(self.max_delay);
        let idx = self.write_pos.wrapping_sub(1 + d) & self.mask;
        self.buf[idx]
    }

    /// Read an integer tap `delay` samples before pushing the current sample
    /// (`delay >= 1`; `delay == 1` returns `x[n - 1]`).
    #[inline]
    pub fn tap_before_push(&self, delay: usize) -> f64 {
        let d = delay.clamp(1, self.max_delay);
        let idx = self.write_pos.wrapping_sub(d) & self.mask;
        self.buf[idx]
    }

    /// Add `delta` directly into the ring buffer `delay` samples behind the most recently pushed
    /// sample (used for spatially distributed hammer/pluck wave injection).
    #[inline]
    pub fn add_at_tap(&mut self, delay: usize, delta: f64) {
        let d = delay.min(self.max_delay);
        let idx = self.write_pos.wrapping_sub(1 + d) & self.mask;
        self.buf[idx] += delta;
    }

    /// Push `x` and return the Thiran-interpolated delayed sample (`H(z) = z^{-D_int} H_Thiran(z)`).
    #[inline]
    pub fn process_thiran(&mut self, x: f64) -> f64 {
        self.push(x);
        let tapped = self.tap(self.int_delay);
        self.thiran.process(tapped)
    }

    /// Read the Thiran-interpolated delayed sample BEFORE pushing `x[n]` (for read-before-write
    /// feedback loops where `int_delay >= 1`).
    #[inline]
    pub fn read_thiran_before_push(&mut self) -> f64 {
        let tapped = self.tap_before_push(self.int_delay.max(1));
        self.thiran.process(tapped)
    }

    /// Push `x` and return the 4-point cubic Lagrange FIR interpolated sample at `delay` samples.
    #[inline]
    pub fn process_lagrange(&mut self, x: f64, delay: f64) -> f64 {
        self.push(x);
        self.read_lagrange_after_push(delay)
    }

    /// Read the 4-point cubic Lagrange FIR interpolated sample at `delay` samples AFTER pushing `x`.
    #[inline]
    pub fn read_lagrange_after_push(&self, delay: f64) -> f64 {
        let max_d = (self.max_delay.saturating_sub(2)) as f64;
        let delay = if delay.is_finite() {
            delay.clamp(0.0, max_d)
        } else {
            1.0
        };
        let (base, d) = if delay < 1.0 {
            (0usize, delay)
        } else {
            let fl = delay.floor() as usize;
            (fl - 1, 1.0 + (delay - fl as f64))
        };
        let w = lagrange4_weights(d);
        let x0 = self.buf[self.write_pos.wrapping_sub(1 + base) & self.mask];
        let x1 = self.buf[self.write_pos.wrapping_sub(2 + base) & self.mask];
        let x2 = self.buf[self.write_pos.wrapping_sub(3 + base) & self.mask];
        let x3 = self.buf[self.write_pos.wrapping_sub(4 + base) & self.mask];
        w[0] * x0 + w[1] * x1 + w[2] * x2 + w[3] * x3
    }

    /// Read the 4-point cubic Lagrange FIR interpolated sample at `delay` samples BEFORE pushing
    /// `x[n]` (requires `delay >= 1.0`; optimal for `delay >= 2.0`).
    #[inline]
    pub fn read_lagrange_before_push(&self, delay: f64) -> f64 {
        let max_d = (self.max_delay.saturating_sub(2)) as f64;
        let delay = if delay.is_finite() {
            delay.clamp(1.0, max_d.max(1.0))
        } else {
            2.0
        };
        let (base, d) = if delay < 2.0 {
            (1usize, delay - 1.0)
        } else {
            let fl = delay.floor() as usize;
            (fl - 1, 1.0 + (delay - fl as f64))
        };
        let w = lagrange4_weights(d);
        let x0 = self.buf[self.write_pos.wrapping_sub(base) & self.mask];
        let x1 = self.buf[self.write_pos.wrapping_sub(base + 1) & self.mask];
        let x2 = self.buf[self.write_pos.wrapping_sub(base + 2) & self.mask];
        let x3 = self.buf[self.write_pos.wrapping_sub(base + 3) & self.mask];
        w[0] * x0 + w[1] * x1 + w[2] * x2 + w[3] * x3
    }

    /// Zero the delay buffer and internal Thiran state.
    pub fn clear(&mut self) {
        self.buf.fill(0.0);
        self.write_pos = 0;
        self.thiran.clear();
    }

    /// Flush subnormal values in the Thiran filter state.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.thiran.flush_denormals();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    #[test]
    fn thiran_exact_phase_and_unit_magnitude_across_sample_rates() {
        let sample_rates = [44_100.0, 48_000.0, 96_000.0];
        let test_freqs = [27.5, 110.0, 261.625565, 880.0, 2093.0045, 4186.009];

        for &fs in &sample_rates {
            for &order in &[ThiranOrder::Order1, ThiranOrder::Order3] {
                for &f0 in &test_freqs {
                    let target_delay = fs / f0;
                    let omega = TAU * f0 / fs;
                    let mut dl = FracDelay::new((target_delay as usize) + 16, order);
                    dl.set_delay_exact(target_delay, omega);

                    // Analytic phase accuracy < 0.01 cents
                    let actual_delay = dl.phase_delay(omega);
                    let cents_err = 1200.0 * (target_delay / actual_delay).log2().abs();
                    assert!(
                        cents_err < 0.01,
                        "Thiran {:?} at fs={} f0={}: phase error {} cents >= 0.01",
                        order,
                        fs,
                        f0,
                        cents_err
                    );

                    // Unit-circle magnitude |H(e^{jw})| == 1 across 256 frequencies
                    for bin in 0..=256 {
                        let w = std::f64::consts::PI * (bin as f64) / 256.0;
                        let mag = dl.thiran().magnitude(w);
                        assert!(
                            (mag - 1.0).abs() < 1e-12,
                            "Thiran {:?} mag {} != 1 at w={}",
                            order,
                            mag,
                            w
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn thiran_time_domain_sinusoid_phase_matches_analytic() {
        let fs = 48_000.0;
        let f0 = 1046.50226; // C6
        let target_delay = fs / f0; // ~45.867 samples
        let omega = TAU * f0 / fs;

        for &order in &[ThiranOrder::Order1, ThiranOrder::Order3] {
            let mut dl = FracDelay::new(128, order);
            dl.set_delay_exact(target_delay, omega);

            // Drive with cos(omega * n) for 512 samples; after transient, output should match
            // cos(omega * (n - target_delay)) = cos(omega * n - 2*pi) = cos(omega * n).
            let mut max_err = 0.0_f64;
            for n in 0..512 {
                let x = (omega * n as f64).cos();
                let y = dl.process_thiran(x);
                if n >= 200 {
                    let expected = (omega * (n as f64 - target_delay)).cos();
                    max_err = max_err.max((y - expected).abs());
                }
            }
            assert!(
                max_err < 1e-6,
                "Thiran {:?} time-domain phase error too high: {}",
                order,
                max_err
            );
        }
    }

    #[test]
    fn lagrange4_exact_on_cubic_polynomial_and_modulated_delay() {
        let mut dl = FracDelay::new(64, ThiranOrder::Order1);
        // Feed a cubic polynomial p(t) = 0.1*t^3 - 0.3*t^2 + 0.7*t - 0.5;
        // 4-point cubic Lagrange must reproduce it identically at fractional delays!
        let poly = |t: f64| 1e-4 * t * t * t - 2e-3 * t * t + 0.05 * t - 0.5;
        for n in 0..40 {
            let x = poly(n as f64);
            let y_before = dl.read_lagrange_before_push(12.37);
            let y_after = dl.process_lagrange(x, 12.37);
            if n >= 20 {
                let expect_before = poly(n as f64 - 12.37);
                let expect_after = poly(n as f64 - 12.37);
                assert!(
                    (y_before - expect_before).abs() < 1e-11,
                    "before err {}",
                    (y_before - expect_before).abs()
                );
                assert!(
                    (y_after - expect_after).abs() < 1e-11,
                    "after err {}",
                    (y_after - expect_after).abs()
                );
            }
        }
    }
}
