use std::hint::black_box;
use std::panic::{catch_unwind, AssertUnwindSafe};

// Compare raw output bits so a swapped mask arm is visible even when
// two values compare equal and have opposite signs of zero.
macro_rules! field_cases {
    ($kernel:ident, $record:ident, $check:ident, $float:ty, $bits:ty, $n:expr, [$($i:expr),+], $inputs:expr) => {
        #[inline(never)]
        fn $kernel(a: &[$float; $n], b: &[$float; $n], out: &mut [$float; $n], op: usize) {
            *out = match op {
                0 => [$(if a[$i] < b[$i] { a[$i] } else { b[$i] }),+],
                1 => [$(if a[$i] <= b[$i] { b[$i] } else { a[$i] }),+],
                2 => [$(if a[$i] > b[$i] { a[$i] } else { b[$i] }),+],
                3 => [$(if a[$i] >= b[$i] { b[$i] } else { a[$i] }),+],
                4 => [$(if a[$i] == b[$i] { a[$i] } else { b[$i] }),+],
                5 => [$(if a[$i] != b[$i] { a[$i] } else { b[$i] }),+],
                6 => [$(a[$i].min(b[$i])),+],
                7 => [$(a[$i].max(b[$i])),+],
                8 => [$(a[$i].clamp(-1.0, 1.0)),+],
                _ => [$(-a[$i].abs()),+],
            };
        }

        fn $check(mut observe: impl FnMut($bits)) {
            let inputs: &[$bits] = &$inputs;
            for x in 0..inputs.len() {
                for y in 0..inputs.len() {
                    let a = [$(<$float>::from_bits(inputs[(x + $i) % inputs.len()])),+];
                    let b = [$(<$float>::from_bits(inputs[(y + 3 * $i) % inputs.len()])),+];
                    for op in 0..10 {
                        let mut out = [0.0; $n];
                        $kernel(black_box(&a), black_box(&b), &mut out, black_box(op));
                        let mut record = [0.0; $n];
                        $record::OPS[op](black_box(&a), black_box(&b), &mut record);
                        assert_eq!(record.map(<$float>::to_bits), out.map(<$float>::to_bits), "record operation {op}, inputs {x} {y}");
                        for j in 0..$n {
                            let (l, r) = (black_box(a[j]), black_box(b[j]));
                            let expected = match op {
                                0 => if l < r { l } else { r },
                                1 => if l <= r { r } else { l },
                                2 => if l > r { l } else { r },
                                3 => if l >= r { r } else { l },
                                4 => if l == r { l } else { r },
                                5 => if l != r { l } else { r },
                                6 => l.min(r),
                                7 => l.max(r),
                                8 => if l < -1.0 { -1.0 } else if l > 1.0 { 1.0 } else { l },
                                _ => -l.abs(),
                            };
                            assert_eq!(out[j].to_bits(), expected.to_bits(), "operation {op} lane {j}, inputs {x} {y}");
                            observe(out[j].to_bits());
                        }
                    }
                }
            }
        }
    };
}

field_cases!(select64, record64, check64, f64, u64, 2, [0, 1],
    [0, 1 << 63, 1, (1 << 63) | 1, 0x7ff0_0000_0000_0000, 0xfff0_0000_0000_0000,
     0x7ff8_0000_0000_1245, 0xfff0_0000_0000_0117]);
field_cases!(select32, record32, check32, f32, u32, 4, [0, 1, 2, 3],
    [0, 1 << 31, 1, (1 << 31) | 1, 0x7f80_0000, 0xff80_0000, 0x7fc0_1245, 0xff80_0117]);

// A straight-line record update. Destructure the two records before the
// comparisons so each input is a contiguous group of scalar field loads.
macro_rules! field_expr {
    (lt, $a:expr, $b:expr) => { if $a < $b { $a } else { $b } };
    (le, $a:expr, $b:expr) => { if $a <= $b { $b } else { $a } };
    (gt, $a:expr, $b:expr) => { if $a > $b { $a } else { $b } };
    (ge, $a:expr, $b:expr) => { if $a >= $b { $b } else { $a } };
    (eq, $a:expr, $b:expr) => { if $a == $b { $a } else { $b } };
    (ne, $a:expr, $b:expr) => { if $a != $b { $a } else { $b } };
    (minimum, $a:expr, $b:expr) => { $a.min($b) };
    (maximum, $a:expr, $b:expr) => { $a.max($b) };
    (clamped, $a:expr, $b:expr) => { $a.clamp(-1.0, 1.0) };
    (neg_abs, $a:expr, $b:expr) => { -$a.abs() };
}

macro_rules! field_record {
    ($op:ident, $float:ty, $n:expr, [$(($x:ident, $y:ident)),+]) => {
        #[inline(never)]
        fn $op(a: &[$float; $n], b: &[$float; $n], out: &mut [$float; $n]) {
            let [$($x),+] = *a;
            let [$($y),+] = *b;
            *out = [$(field_expr!($op, $x, $y)),+];
        }
    };
}

macro_rules! field_records {
    ($module:ident, $float:ty, $n:expr, $fields:tt, $($op:ident),+) => {
        mod $module {
            $(field_record!($op, $float, $n, $fields);)+
            pub(super) const OPS: [fn(&[$float; $n], &[$float; $n], &mut [$float; $n]); 10] = [$($op),+];
        }
    };
}

field_records!(record64, f64, 2, [(x, _u), (y, _v)], lt, le, gt, ge, eq, ne, minimum, maximum, clamped, neg_abs);
field_records!(record32, f32, 4, [(x, _u), (y, _v), (z, _w), (t, _s)], lt, le, gt, ge, eq, ne, minimum, maximum, clamped, neg_abs);

#[test]
fn float_fields() {
    check64(|_| {});
    check32(|_| {});
}

#[inline(never)]
fn advance(a: &mut [[f32; 2]], dst: usize, src: usize, dt: f32, energy: f32) -> f32 {
    let v = a[src];
    let p = a[dst];
    a[dst] = [p[0] + v[0] * dt, p[1] + v[1] * dt];
    let v = a[src];
    energy + (v[0] * v[0] + v[1] * v[1])
}

#[inline(never)]
fn advance_then_check(a: &mut [[f32; 2]], next: usize) {
    advance(a, 0, 0, 1.0, 0.0);
    advance(a, next, 0, 1.0, 0.0);
}

#[test]
fn overlapping_last_pair_and_unwind() {
    let mut a = [[3.0, 4.0], [1.0, -2.0], [7.0, 8.0]];
    assert_eq!(advance(&mut a[..2], 1, 0, 0.5, 2.0), 27.0);
    assert_eq!(a, [[3.0, 4.0], [2.5, 0.0], [7.0, 8.0]]);
    assert_eq!(advance(&mut a[..2], 1, 1, 1.0, 2.0), 27.0);
    // Reassociation to (energy + 1) + 1 would lose both unit terms.
    a[0] = [1.0, 1.0];
    assert_eq!(advance(&mut a, 2, 0, 0.0, 16_777_216.0), 16_777_218.0);
    assert!(catch_unwind(AssertUnwindSafe(|| advance_then_check(&mut a[..2], black_box(2)))).is_err());
    assert_eq!(a, [[2.0, 2.0], [5.0, 0.0], [7.0, 8.0]]);
}
