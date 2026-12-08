//! Small helpers shared by the modules: polling against a `Clock` and float helpers that `core`
//! lacks without `std`.

use makepad_os_core::drv::Clock;

/// Polls `cond` every `step_ns` until it holds or `timeout_ns` passed.
pub fn poll(clock: &impl Clock, timeout_ns: u64, step_ns: u64, mut cond: impl FnMut() -> bool) -> bool {
    let start = clock.now_ns();
    loop {
        if cond() {
            return true;
        }
        if clock.now_ns().wrapping_sub(start) >= timeout_ns {
            return false;
        }
        clock.wait(step_ns);
    }
}

/// Truncation toward zero, as a C `(int64)` cast does.
#[inline]
pub fn trunc_i64(x: f64) -> i64 {
    x as i64
}

#[inline]
pub fn fabs(x: f64) -> f64 {
    if x < 0.0 {
        -x
    } else {
        x
    }
}

/// sin(x) without libm: range reduction to [-pi, pi], then to [-pi/2, pi/2], then a Taylor series
/// to x^15 (error below 1e-12 there). Used to build generator tables, never per sample.
pub fn sin(x: f64) -> f64 {
    const PI: f64 = core::f64::consts::PI;
    const TAU: f64 = 2.0 * PI;
    let mut x = x - TAU * ((x / TAU) as i64 as f64);
    if x > PI {
        x -= TAU;
    } else if x < -PI {
        x += TAU;
    }
    if x > PI / 2.0 {
        x = PI - x;
    } else if x < -PI / 2.0 {
        x = -PI - x;
    }
    let x2 = x * x;
    let mut term = x;
    let mut sum = x;
    let mut n = 1.0;
    for _ in 0..7 {
        term *= -x2 / ((n + 1.0) * (n + 2.0));
        sum += term;
        n += 2.0;
    }
    sum
}

/// Square root by Newton's method (DVM RMS).
pub fn sqrt(x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    let mut g = if x > 1.0 { x / 2.0 } else { 1.0 };
    for _ in 0..64 {
        let n = 0.5 * (g + x / g);
        if fabs(n - g) <= 1e-15 * n {
            return n;
        }
        g = n;
    }
    g
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sin_and_sqrt_match_std() {
        for i in -40..=40 {
            let x = i as f64 * 0.37;
            assert!((sin(x) - x.sin()).abs() < 1e-11, "sin({x})");
        }
        for x in [0.0, 1e-9, 0.25, 2.0, 1e6] {
            assert!((sqrt(x) - x.sqrt()).abs() <= 1e-12 * x.max(1.0), "sqrt({x})");
        }
    }
}
