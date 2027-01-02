// relax issue 136: NonZero's arithmetic methods are const fns, as in real core, so they can be
// called in a const initializer (`NonZeroU32::MIN.saturating_add(2)` was E0015). Every
// generated method that real core makes const is called here in a const, for an unsigned and a
// signed type, and the values are checked at run time.
use std::num::{NonZeroI32, NonZeroI8, NonZeroU32, NonZeroU64, NonZeroU8};

const fn u32nz(v: u32) -> NonZeroU32 {
    match NonZeroU32::new(v) {
        Some(n) => n,
        None => panic!("zero"),
    }
}

const fn i32nz(v: i32) -> NonZeroI32 {
    match NonZeroI32::new(v) {
        Some(n) => n,
        None => panic!("zero"),
    }
}

const NEXT: NonZeroU32 = NonZeroU32::MIN.saturating_add(2);
const SATURATED: NonZeroU8 = NonZeroU8::MAX.saturating_add(1);
const CHECKED: Option<NonZeroU64> = NonZeroU64::MIN.checked_add(41);
const CHECKED_OVER: Option<NonZeroU64> = NonZeroU64::MAX.checked_add(1);
const POW2: Option<NonZeroU32> = u32nz(5).checked_next_power_of_two();
const LOG10: u32 = u32nz(1000).ilog10();
const SQRT: NonZeroU32 = u32nz(99).isqrt();
const MID: NonZeroU32 = u32nz(200).midpoint(u32nz(101));

const RADIX: NonZeroU64 = match NonZeroU64::from_str_radix("ff", 16) { Ok(n) => n, Err(_) => panic!() };

const ABS: NonZeroI32 = i32nz(-7).abs();
const CHECKED_ABS: Option<NonZeroI32> = NonZeroI32::MIN.checked_abs();
const OVERFLOWING_ABS: (NonZeroI8, bool) = NonZeroI8::MIN.overflowing_abs();
const SATURATING_ABS: NonZeroI8 = NonZeroI8::MIN.saturating_abs();
const WRAPPING_ABS: NonZeroI8 = NonZeroI8::MIN.wrapping_abs();
const UNSIGNED_ABS: NonZeroU8 = NonZeroI8::MIN.unsigned_abs();
const CHECKED_NEG: Option<NonZeroI32> = i32nz(5).checked_neg();
const OVERFLOWING_NEG: (NonZeroI8, bool) = NonZeroI8::MIN.overflowing_neg();
const WRAPPING_NEG: NonZeroI8 = NonZeroI8::MIN.wrapping_neg();
const SATURATING_NEG: NonZeroI8 = NonZeroI8::MIN.saturating_neg();

#[test]
fn nonzero_methods_in_const_initializers() {
    assert_eq!(NEXT.get(), 3);
    assert_eq!(SATURATED.get(), 255);
    assert_eq!(CHECKED.map(NonZeroU64::get), Some(42));
    assert_eq!(CHECKED_OVER, None);
    assert_eq!(POW2.map(NonZeroU32::get), Some(8));
    assert_eq!(LOG10, 3);
    assert_eq!(SQRT.get(), 9);
    assert_eq!(MID.get(), 150);
    assert_eq!(RADIX.get(), 255);
    assert_eq!(ABS.get(), 7);
    assert_eq!(CHECKED_ABS, None);
    assert_eq!((OVERFLOWING_ABS.0.get(), OVERFLOWING_ABS.1), (i8::MIN, true));
    assert_eq!(SATURATING_ABS.get(), i8::MAX);
    assert_eq!(WRAPPING_ABS.get(), i8::MIN);
    assert_eq!(UNSIGNED_ABS.get(), 128);
    assert_eq!(CHECKED_NEG.map(NonZeroI32::get), Some(-5));
    assert_eq!((OVERFLOWING_NEG.0.get(), OVERFLOWING_NEG.1), (i8::MIN, true));
    assert_eq!(WRAPPING_NEG.get(), i8::MIN);
    assert_eq!(SATURATING_NEG.get(), i8::MAX);
}

/// `from_str_radix` of the integers, which `NonZero`'s calls: const since Rust 1.82.
#[test]
fn integers_parse_in_const_initializers() {
    macro_rules! parses {
        ($($t:ident $text:literal $radix:literal $value:expr;)*) => {$({
            const PARSED: Result<$t, std::num::ParseIntError> = $t::from_str_radix($text, $radix);
            assert_eq!(PARSED, Ok($value));
        })*};
    }
    parses! {
        u8 "+11111111" 2 255; u16 "ffff" 16 u16::MAX; u32 "zz" 36 1295; u64 "fedcba9876543210" 16 0xfedcba9876543210;
        usize "42" 10 42; u128 "ffffffffffffffffffffffffffffffff" 16 u128::MAX;
        i8 "-80" 16 i8::MIN; i16 "-12" 10 -12; i32 "+7" 8 7; i64 "-9223372036854775808" 10 i64::MIN;
        isize "-1" 10 -1; i128 "-80000000000000000000000000000000" 16 i128::MIN;
    }
    use std::num::IntErrorKind::*;
    const ERRORS: [Result<i8, std::num::ParseIntError>; 5] = [
        i8::from_str_radix("", 10), i8::from_str_radix("-", 10), i8::from_str_radix("1x", 10), i8::from_str_radix("128", 10), i8::from_str_radix("-129", 10),
    ];
    assert_eq!(ERRORS.map(|e| e.unwrap_err().kind().clone()), [Empty, InvalidDigit, InvalidDigit, PosOverflow, NegOverflow]);
    const UNSIGNED: Result<u8, std::num::ParseIntError> = u8::from_str_radix("-1", 10);
    assert_eq!(*UNSIGNED.unwrap_err().kind(), InvalidDigit);

    const ZERO: Result<NonZeroU8, std::num::ParseIntError> = NonZeroU8::from_str_radix("0", 10);
    const SIGNED_ZERO: Result<NonZeroI32, std::num::ParseIntError> = NonZeroI32::from_str_radix("-0", 10);
    assert_eq!((ZERO.unwrap_err().kind(), SIGNED_ZERO.unwrap_err().kind()), (&Zero, &Zero));

    // More digits than can never overflow 64 bits, so each step is checked: in the multiplication, in
    // the addition, and against a narrower type's limit.
    parses! { u8 "0000000000000000000000255" 10 255; i64 "-0009223372036854775808" 10 i64::MIN; }
    const LONG: [Result<u64, std::num::ParseIntError>; 3] = [
        u64::from_str_radix("99999999999999999999", 10), u64::from_str_radix("18446744073709551616", 10), u64::from_str_radix("10000000000000000", 16),
    ];
    assert_eq!(LONG.map(|e| e.unwrap_err().kind().clone()), [PosOverflow, PosOverflow, PosOverflow]);
    const LONG_SIGNED: [Result<i64, std::num::ParseIntError>; 3] = [
        i64::from_str_radix("0009223372036854775808", 10), i64::from_str_radix("-0009223372036854775809", 10), i64::from_str_radix("-99999999999999999999", 10),
    ];
    assert_eq!(LONG_SIGNED.map(|e| e.unwrap_err().kind().clone()), [PosOverflow, NegOverflow, NegOverflow]);
    const NARROW: Result<u8, std::num::ParseIntError> = u8::from_str_radix("0000000000000000000000256", 10);
    assert_eq!(*NARROW.unwrap_err().kind(), PosOverflow);
}

/// A radix outside 2..=36 is a panic, whatever the text (in a const it is a compile error).
#[test]
fn a_radix_out_of_range_panics() {
    for radix in [0, 1, 37, u32::MAX] {
        for text in ["", "1"] {
            assert!(std::panic::catch_unwind(|| u32::from_str_radix(text, radix)).is_err(), "u32, radix {radix}");
            assert!(std::panic::catch_unwind(|| i128::from_str_radix(text, radix)).is_err(), "i128, radix {radix}");
            assert!(std::panic::catch_unwind(|| NonZeroU64::from_str_radix(text, radix)).is_err(), "NonZeroU64, radix {radix}");
        }
    }
}
