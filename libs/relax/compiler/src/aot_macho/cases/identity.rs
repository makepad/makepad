#![forbid(unsafe_code)]

use std::hint::black_box;

fn first(x: usize) -> usize { x.wrapping_mul(3) + 1 }
fn second(x: usize) -> usize { x.wrapping_mul(3) + 1 }

static FUNCTIONS: [fn(usize) -> usize; 2] = [first, second];
static LEFT: [u8; 3] = *b"abc";
static RIGHT: [u8; 3] = *b"abc";

fn main() {
    let table = black_box(&FUNCTIONS);
    assert_ne!(table[0] as usize, table[1] as usize);
    assert_eq!(table[0](4), 13);
    assert_eq!(table[1](7), 22);
    assert_ne!(black_box(&LEFT).as_ptr(), black_box(&RIGHT).as_ptr());
}
