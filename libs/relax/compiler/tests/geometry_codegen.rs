use std::hint::black_box;
use std::panic::{catch_unwind, AssertUnwindSafe};

#[inline(never)]
fn signed_tag(x: u64, y: u64, tag: u16) -> (i8, i8) {
    (((x == y) ^ (tag == 0)) as i8, tag as i8)
}

#[inline(always)]
fn curve(mut x: f64, factor: f64) -> f64 {
    for _ in 0..3 {
        x = ((x * factor).abs().sqrt() + factor) / factor;
    }
    x
}

#[inline(never)]
fn reference(x: f64, factor: f64) -> f64 {
    curve(black_box(x), black_box(factor))
}

#[inline(never)]
fn projected(fields: &[f64; 2], axis: usize, a: f64, b: f64) -> f64 {
    curve(fields[axis], a) - curve(fields[axis], b)
}

#[inline(never)]
fn update(fields: &mut [u64; 2], index: usize, other: usize) -> u64 {
    fields[index] = 15;
    if other != 0 {
        fields[other - 1] = 77;
    }
    fields[index]
}

#[test]
fn narrow_tags_and_float_lanes() {
    for tag in [0u16, 1, 127, 128, 255, 256, 511] {
        for y in [0, u64::MAX] {
            let (flag, byte) = signed_tag(black_box(0), black_box(y), black_box(tag));
            assert_eq!(flag, i8::from((y == 0) != (tag == 0)));
            assert_eq!(byte, tag.to_le_bytes()[0] as i8);
        }
    }
    for bits in [0u64, 1, (-0.0f64).to_bits(), 11.5f64.to_bits(), f64::INFINITY.to_bits(), 0x7ff8_0000_0000_1234] {
        let fields = black_box([f64::from_bits(bits), -2.0]);
        for axis in 0..2 {
            let expected = reference(fields[axis], 0.75) - reference(fields[axis], -1.25);
            assert_eq!(projected(&fields, black_box(axis), 0.75, -1.25).to_bits(), expected.to_bits());
        }
    }
}

#[test]
fn indexed_aliases_and_panicking_store() {
    let mut fields = [0, 0];
    assert_eq!(update(&mut fields, 0, 0), 15);
    assert_eq!(update(&mut fields, 0, 1), 77);
    assert_eq!(update(&mut fields, 0, 2), 15);
    assert_eq!(fields, [15, 77]);
    fields[0] = 0;
    assert!(catch_unwind(AssertUnwindSafe(|| update(&mut fields, black_box(0), black_box(3)))).is_err());
    assert_eq!(fields, [15, 77], "first store must be visible after unwind");
    assert!(catch_unwind(AssertUnwindSafe(|| update(&mut fields, black_box(2), black_box(1)))).is_err());
    assert_eq!(fields, [15, 77], "first bounds check precedes the conditional store");
}
