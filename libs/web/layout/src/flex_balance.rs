//! Flexbox 2 balanced line breaking. Widths here are only used to choose
//! breaks. The flexing step still uses the original (possibly negative) margins.

use crate::bfc::EPS;
use std::ops::Range;

pub(crate) fn collect_balanced_lines(
    outer_mains: &[f32],
    main_size: f32,
    gap: f32,
    min_lines: usize,
) -> Vec<Range<usize>> {
    let n = outer_mains.len();
    if n == 0 {
        return Vec::new();
    }
    let mut prefix = Vec::with_capacity(n + 1);
    prefix.push(0.0);
    for &w in outer_mains {
        prefix.push(prefix.last().unwrap() + f64::from(w.max(0.0)));
    }
    let gap = f64::from(gap.max(0.0));
    let width = |i: usize, j: usize| prefix[j] - prefix[i] + (j - i - 1) as f64 * gap;
    let limit = f64::from(main_size) + f64::from(EPS);
    let mut max_end = Vec::with_capacity(n);
    let mut end = 0;
    for start in 0..n {
        end = end.max(start + 1); // An oversized singleton always fits.
        while end < n && width(start, end + 1) <= limit {
            end += 1;
        }
        max_end.push(end);
    }

    let mut greedy = Vec::new();
    let mut start = 0;
    while start < n {
        let end = max_end[start];
        greedy.push(start..end);
        start = end;
    }
    let k = greedy.len().max(min_lines).min(n);
    if k == 1 {
        return greedy;
    }
    if k == n {
        return (0..n).map(|i| i..i + 1).collect();
    }
    // Bound the break table for very large flex containers.
    if n.saturating_mul(k) > 250_000 {
        return greedy;
    }

    let ideal = (prefix[n] + (n - k) as f64 * gap) / k as f64;
    let cost = |i, j| (width(i, j) - ideal).powi(2);
    let stride = n + 1;
    let mut breaks = vec![0u32; (k + 1) * stride];
    let mut prev = vec![f64::INFINITY; stride];
    let mut cur = prev.clone();
    for i in 0..n {
        if max_end[i] == n {
            prev[i] = cost(i, n);
            breaks[stride + i] = n as u32;
        }
    }

    for rem in 2..=k {
        // Only visit starts reachable by the preceding k-rem nonempty lines.
        let preceding = k - rem;
        let last = match preceding {
            0 => 0,
            p if p <= greedy.len() => greedy[p - 1].end,
            _ => n,
        };
        cur.fill(f64::INFINITY);
        for i in preceding..=last.min(n - rem) {
            let mut best = f64::INFINITY;
            for j in (i + 1..=max_end[i].min(n - rem + 1)).rev() {
                if !prev[j].is_finite() {
                    continue;
                }
                let candidate = cost(i, j) + prev[j];
                // Visit the longest first line first, then inherit the same
                // start bias from the chosen optimal suffix on a tie.
                if !best.is_finite() || candidate < best - 1e-6 * best.abs().max(1.0) {
                    best = candidate;
                    breaks[rem * stride + i] = j as u32;
                }
            }
            cur[i] = best;
        }
        std::mem::swap(&mut prev, &mut cur);
    }

    let mut lines = Vec::with_capacity(k);
    let mut i = 0;
    for rem in (1..=k).rev() {
        let j = breaks[rem * stride + i] as usize;
        lines.push(i..j);
        i = j;
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::collect_balanced_lines;

    #[test]
    fn minimum_line_count_preserves_start_bias_and_oversized_singletons() {
        let lines = collect_balanced_lines(&[25.; 7], 100., 10., 5);
        assert_eq!(lines, [0..2, 2..4, 4..5, 5..6, 6..7]);
        let lines = collect_balanced_lines(&[150., -50., 50.], 100., 0., 1);
        assert_eq!(lines, [0..1, 1..3]);
        assert_eq!(collect_balanced_lines(&[0.; 3], f32::INFINITY, 0., 2), [0..2, 2..3]);
    }
}
