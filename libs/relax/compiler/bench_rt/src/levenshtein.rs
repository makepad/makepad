//! All unordered pairs following bddicken/languages' Levenshtein workload.
//! Word loading and the result reduction stay outside the timed interval.
use std::{hint::black_box, time::Instant};

fn distance(a: &[u8], b: &[u8]) -> usize {
    let (cols, rows) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let mut previous: Vec<usize> = (0..=cols.len()).collect();
    let mut current = vec![0; previous.len()];
    for (r, &y) in rows.iter().enumerate() {
        current[0] = r + 1;
        for (c, &x) in cols.iter().enumerate() {
            let change = previous[c] + usize::from(x != y);
            current[c + 1] = change.min(1 + current[c].min(previous[c + 1]));
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[cols.len()]
}

fn distances(words: &[&[u8]]) -> Vec<usize> {
    let mut out = Vec::with_capacity(words.len() * words.len().saturating_sub(1) / 2);
    for (i, &a) in words.iter().enumerate() {
        for &b in &words[i + 1..] {
            out.push(distance(a, b));
        }
    }
    out
}

pub fn measure_distances(result: &mut [u64; 2]) {
    let path = std::env::var("BASELINE_WORDS").unwrap();
    let text = std::fs::read_to_string(path).unwrap();
    let words: Vec<_> = text.lines().map(|line| line.as_bytes()).collect();
    let start = Instant::now();
    let pairs = black_box(distances(black_box(&words)));
    result[1] = start.elapsed().as_nanos() as u64;
    result[0] = pairs.into_iter().map(|n| n as u64).sum();
}
