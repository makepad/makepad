//! Minimisation: the smallest, simplest input that still fails the same way.

/// The test budget the engine gives every minimisation.
pub const MINIMISE_TESTS: u32 = 2000;

/// How far a minimisation has got: the smallest reproducing input so far, and the tests run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MinimiseProgress {
    pub size: usize,
    pub tried: u32,
}

/// Shrinks `input` while `same` stays true. `input` is taken to reproduce; `same` is called at
/// most `max_tests` times, and the result is always an input for which `same` returned true (or
/// `input` itself). The passes, repeated until none helps or the budget is spent:
/// 1. truncate the tail by halves;
/// 2. remove chunks of size n/2, n/4, .., 1 (delta debugging);
/// 3. set each byte to 0, and failing that to `b'0'`.
pub fn minimise(input: &[u8], same: impl FnMut(&[u8]) -> bool, max_tests: u32) -> Vec<u8> {
    minimise_with(input, same, max_tests, |_| {})
}

/// [`minimise`], calling `progress` after every test with the best size so far and the count.
pub fn minimise_with(input: &[u8], mut same: impl FnMut(&[u8]) -> bool, max_tests: u32, mut progress: impl FnMut(MinimiseProgress)) -> Vec<u8> {
    fn test(candidate: &[u8], same: &mut impl FnMut(&[u8]) -> bool, tests: &mut u32, max_tests: u32) -> Option<bool> {
        if *tests >= max_tests {
            return None;
        }
        *tests += 1;
        Some(same(candidate))
    }

    let mut best = input.to_vec();
    let mut tests = 0u32;
    let mut candidate = Vec::with_capacity(best.len());
    loop {
        let mut changed = false;

        let mut cut = best.len() / 2;
        while cut > 0 {
            match test(&best[..best.len() - cut], &mut same, &mut tests, max_tests) {
                None => return best,
                Some(true) => {
                    best.truncate(best.len() - cut);
                    changed = true;
                    cut = cut.min(best.len() / 2);
                }
                Some(false) => cut /= 2,
            }
            progress(MinimiseProgress { size: best.len(), tried: tests });
        }

        let mut size = best.len() / 2;
        while size > 0 {
            let mut at = 0;
            while at < best.len() {
                let end = (at + size).min(best.len());
                candidate.clear();
                candidate.extend_from_slice(&best[..at]);
                candidate.extend_from_slice(&best[end..]);
                match test(&candidate, &mut same, &mut tests, max_tests) {
                    None => return best,
                    Some(true) => {
                        std::mem::swap(&mut best, &mut candidate);
                        changed = true;
                    }
                    Some(false) => at += size,
                }
                progress(MinimiseProgress { size: best.len(), tried: tests });
            }
            size /= 2;
        }

        for at in 0..best.len() {
            for simpler in [0u8, b'0'] {
                if best[at] == simpler || (simpler == b'0' && best[at] == 0) {
                    break;
                }
                candidate.clear();
                candidate.extend_from_slice(&best);
                candidate[at] = simpler;
                match test(&candidate, &mut same, &mut tests, max_tests) {
                    None => return best,
                    Some(true) => {
                        best[at] = simpler;
                        changed = true;
                        progress(MinimiseProgress { size: best.len(), tried: tests });
                        break;
                    }
                    Some(false) => progress(MinimiseProgress { size: best.len(), tried: tests }),
                }
            }
        }

        if !changed {
            return best;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimise_with_reports_every_test() {
        let input: Vec<u8> = (0..100u8).collect();
        let has_seven = |bytes: &[u8]| bytes.contains(&7);
        let mut calls = 0u32;
        let mut progress = Vec::new();
        let small = minimise_with(
            &input,
            |bytes| {
                calls += 1;
                has_seven(bytes)
            },
            MINIMISE_TESTS,
            |p| progress.push(p),
        );
        assert_eq!(progress.len(), calls as usize, "progress is called once per test");
        let mut size = input.len();
        for (index, p) in progress.iter().enumerate() {
            assert_eq!(p.tried, index as u32 + 1, "progress counts every test in order");
            assert!(p.size <= size, "the best size never grows: {size} to {}", p.size);
            size = p.size;
        }
        assert_eq!(progress.last().map(|p| p.size), Some(small.len()), "the last progress reports the result's size");
        assert_eq!(small.len(), 1, "only the byte that matters remains");
        assert_eq!(small, minimise(&input, has_seven, MINIMISE_TESTS), "progress does not change the result");
    }

    #[test]
    fn minimise_stops_at_its_test_budget() {
        let input: Vec<u8> = (0..100u8).collect();
        let has_seven = |bytes: &[u8]| bytes.contains(&7);
        let mut calls = 0u32;
        let small = minimise(
            &input,
            |bytes| {
                calls += 1;
                has_seven(bytes)
            },
            10,
        );
        assert!(calls <= 10, "minimise made {calls} calls with a budget of 10");
        assert!(has_seven(&small), "the result still reproduces: {small:?}");
        assert!(small.len() < input.len(), "ten tests already shrank it: {} bytes", small.len());

        let full = minimise(&input, has_seven, MINIMISE_TESTS);
        assert_eq!(full, vec![7], "with the full budget it reaches the one byte that matters");
    }
}
