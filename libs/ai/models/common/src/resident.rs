//! Zeroed buffers whose pages are in memory before their first use.

use std::hint::black_box;

/// The smallest page of any target; larger pages are touched more than once.
const PAGE: usize = 4096;

/// `len` zeros in memory the process already holds.
///
/// A large `vec![0.0; len]` is address space only: each page is faulted in, and cleared by the
/// kernel, where it is first written. Use this for a working buffer that is written in full on a
/// path with a latency to keep. A buffer that stays mostly unwritten is better left to `vec!`.
pub fn resident_zeros<T: Copy + Default>(len: usize) -> Vec<T> {
    let mut buffer = vec![T::default(); len];
    let step = (PAGE / size_of::<T>().max(1)).max(1);
    // `black_box` hides that the value is the zero already there, which keeps the writes.
    for value in buffer.iter_mut().step_by(step) {
        *value = black_box(T::default());
    }
    // The buffer need not start on a page, so the last step can stop short of the last page.
    if let Some(value) = buffer.last_mut() {
        *value = black_box(T::default());
    }
    buffer
}
