use super::*;

fn big(s: &str) -> BigInt {
    BigInt::from_str_radix(s, 10).unwrap_or_else(|e| panic!("{s}: {e}"))
}

fn int(v: i64) -> BigInt {
    BigInt::from_i64(v)
}

fn factorial(n: u64) -> BigInt {
    (2..=n).fold(BigInt::one(), |acc, k| acc * BigInt::from_u64(k))
}

/// A deterministic stream of numbers that favours the boundary limbs.
struct Numbers(u64);

impl Numbers {
    fn next(&mut self, limbs: usize) -> BigInt {
        let mag = (0..limbs)
            .map(|_| {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                match self.0 % 5 {
                    0 => 0,
                    1 => u32::MAX,
                    2 => 0x8000_0000,
                    _ => (self.0 >> 16) as u32,
                }
            })
            .collect();
        BigInt::from_parts(self.0 & 1 == 0, mag)
    }
}

#[test]
fn primitive_conversions() {
    for v in [0, 1, -1, i64::MAX, i64::MIN] {
        assert_eq!(int(v).to_i64(), Some(v));
        assert_eq!(int(v).to_i128(), Some(v as i128));
        assert_eq!(int(v).to_u64(), u64::try_from(v).ok());
    }
    for v in [0, 1, -1, i128::MAX, i128::MIN] {
        assert_eq!(BigInt::from_i128(v).to_i128(), Some(v));
        assert_eq!(BigInt::from_i128(v).to_string(), v.to_string());
    }
    assert_eq!(BigInt::from_u128(u128::MAX).to_u128(), Some(u128::MAX));
    assert_eq!(BigInt::from_u128(u128::MAX).to_i128(), None);
    assert_eq!((BigInt::from_u128(u128::MAX) + BigInt::one()).to_u128(), None);
    assert_eq!((BigInt::from_i128(i128::MIN) - BigInt::one()).to_i128(), None);
    assert_eq!(BigInt::from_u64(u64::MAX).to_u64(), Some(u64::MAX));
    assert_eq!(BigInt::from_u64(1 << 63).to_i64(), None);
    assert_eq!((int(i64::MIN) - int(1)).to_i64(), None);
}

#[test]
fn sign_and_bit_queries() {
    let zero = BigInt::zero();
    assert!(zero.is_zero() && zero.is_even() && !zero.is_negative() && !zero.is_positive());
    assert_eq!((zero.signum(), zero.bit_len(), zero.trailing_zeros()), (0, 0, 0));
    assert_eq!(BigInt::from_parts(true, vec![0, 0]), zero, "there is no negative zero");
    assert_eq!(-&zero, zero);
    let n = -(int(3) << 100);
    assert!(n.is_negative() && n.is_even() && !n.is_positive());
    assert_eq!((n.signum(), n.bit_len(), n.trailing_zeros()), (-1, 102, 100));
    assert_eq!(n.abs(), int(3) << 100);
    assert!(int(7).is_positive() && !int(7).is_even());
    assert!(int(-20) < int(-3) && int(-3) < zero && zero < int(2) && int(2) < (int(1) << 64));
}

#[test]
fn division_identities() {
    let mut numbers = Numbers(0x9E37_79B9_7F4A_7C15);
    for round in 0..300 {
        let (a, b) = (numbers.next(1 + round % 9), numbers.next(1 + round % 5));
        if b.is_zero() {
            continue;
        }
        let (q, r) = a.div_rem(&b);
        assert_eq!(&q * &b + &r, a, "{a} / {b}");
        assert!(r.abs() < b.abs());
        assert!(r.is_zero() || r.is_negative() == a.is_negative(), "the dividend's sign");
        assert_eq!((&a / &b, &a % &b), (q, r));
        let r = a.rem_euclid(&b);
        assert_eq!(a.div_euclid(&b) * &b + &r, a);
        assert!(!r.is_negative() && r < b.abs());
        assert_eq!((&a * &b).div_rem(&b), (a, BigInt::zero()));
    }
    for (a, b) in [(7i64, 2i64), (-7, 2), (7, -2), (-7, -2), (6, 3), (-6, 3), (0, -5)] {
        assert_eq!(int(a).div_rem(&int(b)), (int(a / b), int(a % b)), "{a} / {b}");
        assert_eq!(int(a).div_euclid(&int(b)), int(a.div_euclid(b)), "{a} / {b}");
        assert_eq!(int(a).rem_euclid(&int(b)), int(a.rem_euclid(b)), "{a} / {b}");
    }
    // Operands whose quotient digit estimate is one too large (step D6).
    let a = BigInt::from_parts(false, vec![0, 0xFFFF_FFFE, 0x8000_0000]);
    let b = BigInt::from_parts(false, vec![0xFFFF_FFFF, 0x8000_0000]);
    let r = BigInt::from_parts(false, vec![0xFFFF_FFFF, 0x7FFF_FFFF]);
    assert_eq!(a.div_rem(&b), (BigInt::from_u64(0xFFFF_FFFF), r));
}

#[test]
#[should_panic(expected = "division by zero")]
fn division_by_zero_panics() {
    let _ = int(1) / BigInt::zero();
}

#[test]
fn bitwise_and_shifts_match_twos_complement() {
    let values = [0i128, 1, -1, 5, -5, 255, -256, 1 << 64, -(1 << 64), i64::MIN as i128, 0xDEAD_BEEF_0000_0000_1234];
    for a in values {
        let x = BigInt::from_i128(a);
        assert_eq!(!&x, BigInt::from_i128(!a));
        for b in values {
            let y = BigInt::from_i128(b);
            assert_eq!(&x & &y, BigInt::from_i128(a & b), "{a} & {b}");
            assert_eq!(&x | &y, BigInt::from_i128(a | b), "{a} | {b}");
            assert_eq!(&x ^ &y, BigInt::from_i128(a ^ b), "{a} ^ {b}");
        }
        for n in [0, 1, 31, 32, 33, 64, 100] {
            assert_eq!(&x >> n, BigInt::from_i128(a >> n), "{a} >> {n}");
            assert_eq!((&x << n) >> n, x, "{a} << {n}");
        }
        assert_eq!(&x >> usize::MAX, int(if a < 0 { -1 } else { 0 }));
    }
    assert_eq!(BigInt::zero() << usize::MAX, BigInt::zero(), "zero allocates nothing");
}

#[test]
fn gcd_and_bezout() {
    let mut numbers = Numbers(0xD1B5_4A32_D192_ED03);
    for round in 0..200 {
        let (a, b) = (numbers.next(round % 12), numbers.next((round * 7) % 11));
        let common = numbers.next(1 + round % 3);
        let (a, b) = (a * &common, b * &common);
        // The reference: Euclid, one exact remainder at a time.
        let (mut g, mut rest) = (a.abs(), b.abs());
        while !rest.is_zero() {
            (g, rest) = (rest.clone(), g % rest);
        }
        assert_eq!(a.gcd(&b), g, "gcd({a}, {b})");
        assert_eq!(b.gcd(&a), g);
        let (e, x, y) = a.extended_gcd(&b);
        assert_eq!(e, g);
        assert_eq!(&a * x + &b * y, g, "Bezout for {a}, {b}");
        assert_eq!(a.lcm(&b) * &g, (&a * &b).abs());
    }
    assert_eq!(int(-12).gcd(&int(18)), int(6));
    assert_eq!(int(0).gcd(&int(-5)), int(5));
    assert_eq!(int(0).gcd(&int(0)), int(0));
    assert_eq!(int(0).lcm(&int(0)), int(0));
    assert_eq!(int(-4).lcm(&int(6)), int(12));
    assert_eq!(int(0).extended_gcd(&int(0)), (int(0), int(0), int(0)));
    assert_eq!(int(-7).extended_gcd(&int(0)), (int(7), int(-1), int(0)));
    // Consecutive Fibonacci numbers: every quotient is 1, the longest run.
    let (mut a, mut b) = (int(0), int(1));
    for _ in 0..3000 {
        (a, b) = (b.clone(), a + b);
    }
    assert_eq!(a.gcd(&b), int(1));
    assert_eq!((&a * int(30)).gcd(&(&b * int(42))) % int(6), int(0));
}

#[test]
fn powers() {
    assert_eq!(int(0).pow(0), int(1));
    assert_eq!(int(0).pow(5), int(0));
    assert_eq!(int(-1).pow(u32::MAX), int(-1));
    assert_eq!(int(-2).pow(3), int(-8));
    assert_eq!(int(-3).pow(4), int(81));
    assert_eq!(int(2).pow(10_000), int(1) << 10_000);
    assert_eq!(int(10).pow(50).to_string(), format!("1{}", "0".repeat(50)));
}

#[test]
fn modular_powers() {
    for (base, exp, modulus) in [(4i64, 13i64, 497i64), (-4, 13, 497), (0, 0, 7), (5, 0, 1), (3, 200, 13)] {
        let expected = (0..exp).fold(1i64.rem_euclid(modulus), |acc, _| (acc * base).rem_euclid(modulus));
        assert_eq!(int(base).mod_pow(&int(exp), &int(modulus)), Some(int(expected)), "{base}^{exp} mod {modulus}");
    }
    assert_eq!(int(2).mod_pow(&int(-1), &int(7)), None);
    assert_eq!(int(2).mod_pow(&int(1), &int(0)), None);
    assert_eq!(int(2).mod_pow(&int(1), &int(-7)), None);
    // Fermat's little theorem for the Mersenne prime 2^521 - 1.
    let p = (int(1) << 521) - int(1);
    assert_eq!(int(3).mod_pow(&(&p - int(1)), &p), Some(int(1)));
}

#[test]
fn integer_square_roots() {
    for n in 0..1000u64 {
        assert_eq!(BigInt::from_u64(n).isqrt(), Some(BigInt::from_u64(n.isqrt())));
    }
    assert_eq!(int(-1).isqrt(), None);
    assert_eq!(BigInt::from_u64(u64::MAX).isqrt(), Some(BigInt::from_u64(u32::MAX as u64)));
    for bits in 60..200 {
        let n = int(1) << bits;
        for n in [&n - int(1), n.clone(), n + int(1)] {
            let root = n.isqrt().unwrap();
            let next = &root + int(1);
            assert!(&root * &root <= n && n < &next * &next, "isqrt({n}) = {root}");
        }
    }
    let mut numbers = Numbers(0x2545_F491_4F6C_DD1D);
    for limbs in 1..40 {
        let root = numbers.next(limbs).abs() + int(1);
        let square = &root * &root;
        assert_eq!(square.isqrt(), Some(root.clone()));
        assert_eq!((square - int(1)).isqrt(), Some(root - int(1)));
    }
}

#[test]
fn nearest_doubles() {
    let two53 = 9007199254740992.0f64;
    assert_eq!(big("9007199254740993").to_f64(), two53, "a tie rounds to even");
    assert_eq!(big("9007199254740995").to_f64(), two53 + 4.0, "a tie rounds to even, upwards");
    assert_eq!(int(0).to_f64().to_bits(), 0);
    for shift in [12, 100, 900, 970] {
        let scale = 2f64.powi(shift as i32);
        let tie = big("9007199254740993") << shift;
        assert_eq!(tie.to_f64(), two53 * scale, "2^{shift}: the tie");
        assert_eq!((&tie + int(1)).to_f64(), (two53 + 2.0) * scale, "2^{shift}: one above the tie");
        assert_eq!((&tie - int(1)).to_f64(), two53 * scale, "2^{shift}: one below the tie");
        assert_eq!((-tie).to_f64(), -two53 * scale);
    }
    // The largest double is 2^1024 - 2^971; the tie above it is infinite.
    let overflow = (int(1) << 1024) - (int(1) << 970);
    assert_eq!((&overflow - int(1)).to_f64(), f64::MAX);
    assert_eq!(overflow.to_f64(), f64::INFINITY);
    assert_eq!((-overflow).to_f64(), f64::NEG_INFINITY);
    assert_eq!((int(-1) << 100_000).to_f64(), f64::NEG_INFINITY);
    for v in [1.0, -two53, 1e21, f64::MAX, f64::MIN] {
        assert_eq!(BigInt::from_f64(v).unwrap().to_f64(), v);
    }
    for v in [0.5, f64::NAN, f64::INFINITY] {
        assert_eq!(BigInt::from_f64(v), None);
    }
    assert_eq!(int(-1).cmp_f64(-1.5), Some(Ordering::Greater));
    assert_eq!(((int(1) << 64) + int(1)).cmp_f64(2f64.powi(64)), Some(Ordering::Greater));
    assert_eq!(int(0).cmp_f64(f64::NAN), None);
}

#[test]
fn large_factorials() {
    let f = factorial(1000);
    let text = f.to_string();
    assert_eq!(text.len(), 2568);
    assert!(text.starts_with("402387260077093773543702433923003985719374864210714632543799910429938512398629020592044208486969"));
    assert_eq!(text.len() - text.trim_end_matches('0').len(), 249, "1000/5 + 1000/25 + 1000/125 + 1000/625");
    assert_eq!(f.trailing_zeros(), 994, "1000 less its set bits");
    assert_eq!(big(&text), f);
    assert_eq!(&f / factorial(998), int(999_000));
    let f = factorial(10_000);
    assert_eq!(f.bit_len(), 118_459);
    assert_eq!(f.to_string().len(), 35_660);
}

#[test]
fn radix_text() {
    let mut numbers = Numbers(0x1234_5678_9ABC_DEF1);
    for round in 0..40 {
        let n = numbers.next(round % 8);
        for radix in 2..=36 {
            let text = n.to_str_radix(radix);
            assert_eq!(BigInt::from_str_radix(&text, radix).as_ref(), Ok(&n), "radix {radix}: {text}");
            assert_eq!(BigInt::from_str_radix(&text.to_uppercase(), radix).as_ref(), Ok(&n));
        }
    }
    assert_eq!(int(-255).to_str_radix(16), "-ff");
    assert_eq!(int(35).to_str_radix(36), "z");
    assert_eq!(BigInt::from_str_radix("+17", 8), Ok(int(15)));
    assert_eq!(BigInt::from_str_radix("-000", 10), Ok(int(0)));
    for (text, radix, error) in [
        ("", 10, ParseBigIntError::Empty),
        ("-", 10, ParseBigIntError::Empty),
        ("--1", 10, ParseBigIntError::InvalidDigit),
        ("1 2", 10, ParseBigIntError::InvalidDigit),
        ("é", 10, ParseBigIntError::InvalidDigit),
        ("12", 2, ParseBigIntError::InvalidDigit),
        ("0", 1, ParseBigIntError::InvalidRadix),
        ("0", 37, ParseBigIntError::InvalidRadix),
    ] {
        assert_eq!(BigInt::from_str_radix(text, radix), Err(error), "{text:?}");
    }
    assert_eq!(format!("{:>6}|{:06}|{:+}", int(-42), int(-42), int(7)), "   -42|-00042|+7");
    assert_eq!(format!("{:?}", int(-42)), "-42");
}
