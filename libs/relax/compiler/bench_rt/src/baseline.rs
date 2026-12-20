//! Identical dispatch and inputs under rustc and Relax, before any profiling.
#[path = "../../../../../libs/math/src/deterministic_f64.rs"]
pub mod deterministic_f64;
#[path = "makepad_kernels.rs"]
mod makepad_kernels;

// Synthetic all-pairs edit distances. Keep a loop-carried minimum in the
// inner loop and two rows of scratch, sized to the shorter word.
fn levenshtein() -> u64 {
    let mut seed = 0x94d049bb133111ebu64;
    let mut words = Vec::new();
    for _ in 0..192 {
        let len = 8 + makepad_kernels::next(&mut seed) as usize % 24;
        let word: Vec<u8> = (0..len).map(|_| (makepad_kernels::next(&mut seed) % 26) as u8).collect();
        words.push(word);
    }
    let mut sum = 0;
    for (i, a) in words.iter().enumerate() {
        for b in &words[..i] {
            let (cols, rows) = if a.len() <= b.len() { (a, b) } else { (b, a) };
            let mut prev: Vec<usize> = (0..=cols.len()).collect();
            let mut curr = vec![0; prev.len()];
            for (r, &y) in rows.iter().enumerate() {
                curr[0] = r + 1;
                for (c, &x) in cols.iter().enumerate() {
                    let replace = prev[c] + usize::from(x != y);
                    curr[c + 1] = replace.min(1 + curr[c].min(prev[c + 1]));
                }
                std::mem::swap(&mut curr, &mut prev);
            }
            sum += prev[cols.len()] as u64;
        }
    }
    sum
}

pub fn run(which: &mut u64) {
    *which = match *which {
        0 => makepad_kernels::sparse_lu_newton(),
        1 => makepad_kernels::sdf_dual_contour(),
        2 => makepad_kernels::audio_dsp_synth(),
        3 => makepad_kernels::ui_draw_batch(),
        4 => makepad_kernels::crdt_log_fold(),
        5 => makepad_kernels::json_ast_walk(),
        _ => levenshtein(),
    };
}
