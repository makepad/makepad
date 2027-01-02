//! Generic functions, in a cycle too, whose bodies are the same for types of one layout. The
//! linkers place them once; `Second` alone says whether there are two instances to fold.
#![forbid(unsafe_code)]

use std::hint::black_box;

type First = u32;
type Second = i32;

#[inline(never)]
fn total<T: Copy>(items: &[T], n: usize) -> usize {
    if n == 0 { return items.len(); }
    total(items, n - 1) + n
}

#[inline(never)]
fn even<T: Copy>(items: &[T], n: usize) -> bool { n == 0 || odd(items, n - 1) }

#[inline(never)]
fn odd<T: Copy>(items: &[T], n: usize) -> bool { n != 0 && even(items, n - 1) }

fn main() {
    let first: &[First] = black_box(&[1, 2, 3]);
    let second: &[Second] = black_box(&[4, 5]);
    assert_eq!((total(first, 4), total(second, 5)), (13, 17));
    assert_eq!((even(first, 7), even(second, 8)), (false, true));
    assert_eq!((odd(first, 7), odd(second, 8)), (true, false));
}
