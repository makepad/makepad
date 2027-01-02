// diff_fast corpus program: how types are laid out and read back: sizes, alignments and field offsets; niches
// (NonZero, bool, char, references, Vec, enums in enums, several niches deep, and none behind UnsafeCell);
// `repr(C)`, `repr(u8)` .. `repr(i64)`, `repr(C, u8)`, `packed`, `transparent`; discriminants that are
// negative, sparse or 64 bits wide; 128-bit integers; uninhabited variants; unions. Every value is written and
// read through calls that are not inlined, so a wrong tag, niche or offset gives another value.
// rustc --test -O and `makepad test` (all tiers) must print identical D lines.
macro_rules! d { ($($a:tt)*) => { println!("D {}", format!($($a)*)) } }
fn rounds(f: fn()) {
    let ms: u64 = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for r in 0..4 { f(); if r < 3 && ms > 0 { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
}
#[test]
fn run() { rounds(work); }

use std::cell::{Cell, UnsafeCell};
use std::cmp::Ordering;
use std::convert::Infallible;
use std::fmt::Debug;
use std::hint::black_box;
use std::mem::{discriminant, offset_of, ManuallyDrop, MaybeUninit};
use std::num::*;
use std::ptr::NonNull;

macro_rules! sizes { ($($t:ty),* $(,)?) => { d!("sizes {:?}", [$((size_of::<$t>(), align_of::<$t>())),*]) } }
// every value goes through memory, by value, and through an Option of an Option of it
#[inline(never)]
fn store<T>(slot: &mut T, x: T) -> T { std::mem::replace(slot, x) }
#[inline(never)]
fn wrap<T>(x: T, some: u8) -> Option<Option<T>> { match some { 0 => None, 1 => Some(None), _ => Some(Some(x)) } }
#[inline(never)]
fn peel<T>(x: &Option<Option<T>>) -> u8 { match x { None => 0, Some(None) => 1, Some(Some(_)) => 2 } }
#[inline(never)]
fn trip<T: Clone + Debug + PartialEq>(name: &str, all: &[T]) {
    let mut s = String::new();
    let mut slot = all[0].clone();
    for x in all {
        let old = store(&mut slot, x.clone());
        assert!(all.contains(&old) && slot == *x);
        for k in 0..3 { let w = black_box(wrap(x.clone(), k)); assert_eq!(peel(&w), k); if let Some(Some(y)) = w { s += &format!("{y:?},"); } }
        let r: Result<T, u8> = black_box(if s.len() % 2 == 0 { Ok(x.clone()) } else { Err(3) });
        s += match &r { Ok(y) => { assert!(y == x); "k " } Err(e) => { assert_eq!(*e, 3); "e " } };
    }
    d!("{} {}/{}/{} {}", name, size_of::<T>(), size_of::<Option<Option<T>>>(), size_of::<Result<T, u8>>(), s);
}
macro_rules! trips { ($($t:ty = [$($e:expr),* $(,)?];)*) => { $(trip::<$t>(stringify!($t), &[$($e),*]);)* } }

#[derive(Clone, Debug, PartialEq)] enum Abc { A, B, C }
#[derive(Clone, Debug, PartialEq)] enum L1 { X(Abc), Y, Z(Abc, u8) }
#[derive(Clone, Debug, PartialEq)] enum L2 { P(L1), Q(bool, bool), R }
#[derive(Clone, Debug, PartialEq)] enum L3 { S(Option<L2>), T(Box<L3>), U { a: u32, b: L1 }, V }
#[derive(Clone, Debug, PartialEq)] enum Big { Data([u64; 5], bool), Few(u8, u32), Str(String), Nil }
#[derive(Clone, Copy, Debug, PartialEq)] #[repr(i8)] enum Neg { M = -128, N = -1, Z = 0, P = 127 }
#[derive(Clone, Copy, Debug, PartialEq)] #[repr(u16)] enum Sparse { A = 1, B = 1000, C = 65535 }
#[derive(Clone, Copy, Debug, PartialEq)] #[repr(i64)] enum Far { A = i64::MIN, B = 3, C = i64::MAX }
#[derive(Clone, Copy, Debug, PartialEq)] enum Auto { A = -5, B, C = 300, D }
#[derive(Clone, Debug, PartialEq)] #[repr(u8)] enum Tagged { A(u32) = 7, B { x: u8, y: u64 } = 9, C = 200 }
#[derive(Clone, Debug, PartialEq)] #[repr(C)] enum CEnum { A(u8, u16), B(f64), C }
#[derive(Clone, Debug, PartialEq)] #[repr(C, u8)] enum CTag { A(u8, u32), B(u16), C(Option<Box<u8>>) }
#[derive(Clone, Copy, Debug, PartialEq)] #[repr(C)] struct Ordered { a: u8, b: u32, c: u16, d: u64, e: bool }
#[derive(Clone, Copy, Debug, PartialEq)] #[repr(C, packed)] struct Packed { a: u8, b: u32, c: u16, d: u128, e: f64 }
#[derive(Clone, Copy, Debug, PartialEq)] #[repr(C, packed(2))] struct Packed2 { a: u8, b: u32, c: u8, d: u64 }
#[derive(Clone, Copy, Debug, PartialEq)] struct Loose { a: u8, b: u32, c: u8, d: u16, e: u64 }
#[derive(Clone, Copy, Debug, PartialEq)] #[repr(transparent)] struct Clear((), NonZeroU16, [u8; 0]);
#[derive(Clone, Copy, Debug, PartialEq)] #[repr(transparent)] struct ClearF(f32);
#[derive(Clone, Debug, PartialEq)] enum Void {}
#[allow(dead_code)] #[derive(Clone, Debug, PartialEq)] enum Part { Never(Void, u64), Some(u32), AlsoNever(Infallible) }
#[derive(Clone, Debug, PartialEq)] enum Single { Only(u64) }
#[derive(Clone, Debug, PartialEq)] enum Wide { I(i128), U(u128, u8), N }
#[repr(C)] union Bits { f: f64, u: u64, b: [u8; 8], p: (u32, f32) }

#[inline(never)]
fn tag<T>(x: &T) -> u8 { unsafe { *(x as *const T as *const u8) } }
#[inline(never)]
fn fail(k: u32) -> Result<u32, Infallible> { Ok(k * 2) }
#[inline(never)]
fn only_err(k: u8) -> Result<Void, u8> { Err(k + 1) }
#[inline(never)]
fn part(p: &Part) -> u32 { match p { Part::Some(x) => *x, Part::Never(v, _) => match *v {}, Part::AlsoNever(i) => match *i {} } }
#[inline(never)]
fn neg(x: i8) -> Option<Neg> { [Neg::M, Neg::N, Neg::Z, Neg::P].into_iter().find(|&n| n as i8 == x) }
#[inline(never)]
fn far(f: Far) -> u32 { match f { Far::A => 10, Far::B => 20, Far::C => 30 } }
#[inline(never)]
fn wide(a: i128, k: u32, b: u128, c: (u8, i128)) -> (i128, u128, bool, i64, f64) {
    ((a / c.1.max(1)).wrapping_add(a % 1_000_000_007).wrapping_add(a >> k), (b << k) ^ b.rotate_left(k + 60) ^ b.wrapping_mul(b), a < c.1, (a >> 40) as i64, a as f64 + b as f64)
}
fn reprs() {
    let o = black_box(Ordered { a: 1, b: 2, c: 3, d: 4, e: true });
    d!("ordered {:?} {:?}", o, [offset_of!(Ordered, a), offset_of!(Ordered, b), offset_of!(Ordered, c), offset_of!(Ordered, d), offset_of!(Ordered, e)]);
    let mut p = black_box(Packed { a: 1, b: 0xdead_beef, c: 3, d: u128::MAX - 9, e: -0.5 });
    p.d /= 3;
    p.b = p.b.rotate_left(p.a as u32);
    let pd = unsafe { (&raw const p.d).read_unaligned() };
    d!("packed {:?} {} {:?} {}", p, pd == p.d, [offset_of!(Packed, b), offset_of!(Packed, c), offset_of!(Packed, d), offset_of!(Packed, e)], size_of::<Packed>());
    let p2 = black_box([Packed2 { a: 1, b: 2, c: 3, d: 4 }; 3]);
    d!("packed2 {:?} {:?} {}", p2[2], [offset_of!(Packed2, b), offset_of!(Packed2, c), offset_of!(Packed2, d)], size_of_val(&p2));
    let t = [Tagged::A(5), Tagged::B { x: 6, y: 1 << 40 }, Tagged::C];
    d!("tags {:?} {:?}", t.each_ref().map(tag), [CTag::A(1, 2), CTag::B(3), CTag::C(None)].each_ref().map(tag));
    d!("casts {:?} {:?}", [Auto::A, Auto::B, Auto::C, Auto::D].map(|a| (a as i32, a as u8)), [Far::A, Far::B, Far::C].map(|f| (f as i64, f as i16, far(f))));
    d!("neg {:?}", [-128, -1, 0, 1, 127].map(neg));
    d!("discriminants {} {}", discriminant(&L2::Q(true, false)) == discriminant(&L2::Q(false, false)), discriminant(&L2::R) == discriminant(&L2::P(L1::Y)));
    let mut b = black_box(Bits { f: 1.5 });
    unsafe { b.b[7] ^= 0x80; d!("union {} {:x} {:?} {}", b.f, b.u, b.p, size_of::<Bits>()); b.p.1 = 2.0; d!("union {:x}", b.u); }
    let c = Clear((), NonZeroU16::new(5).unwrap(), []);
    let n: Option<Clear> = unsafe { std::mem::transmute(black_box(0u16)) };
    d!("clear {:?} {:?} {:?} {}", c, n, unsafe { std::mem::transmute::<Clear, u16>(c) }, unsafe { std::mem::transmute::<ClearF, u32>(ClearF(1.0)) });
}

fn work() {
    sizes!(Option<bool>, Option<Option<bool>>, Option<char>, Option<Option<Option<char>>>, Option<NonZeroU8>, Option<NonZeroI128>, Option<NonNull<u8>>, Option<&str>, Option<Box<dyn Debug>>, Option<fn()>, Option<Ordering>);
    sizes!(Option<Vec<u8>>, Option<Option<String>>, Result<String, u8>, Result<u32, ()>, Result<(), Box<u8>>, Option<Cell<bool>>, Option<UnsafeCell<bool>>, Option<UnsafeCell<&u8>>, Option<MaybeUninit<bool>>, Option<ManuallyDrop<bool>>);
    sizes!(Abc, L1, L2, L3, Big, Neg, Sparse, Far, Auto, Tagged, CEnum, CTag, Ordered, Packed, Packed2, Loose, Clear, Part, Single, Wide, u128, i128, (u8, u128), Option<u128>);
    sizes!(Void, Option<Void>, Result<u32, Void>, Result<Void, Void>, Option<(u32, Infallible)>, [Void; 0], (), Option<()>, Option<Option<()>>);
    trips! {
        bool = [true, false];
        Option<Option<bool>> = [None, Some(None), Some(Some(false)), Some(Some(true))];
        char = ['\0', 'a', '\u{d7ff}', '\u{e000}', '\u{10ffff}'];
        NonZeroI8 = [NonZeroI8::MIN, NonZeroI8::new(-1).unwrap(), NonZeroI8::MAX];
        NonZeroU128 = [NonZeroU128::MIN, NonZeroU128::MAX, NonZeroU128::new(1 << 64).unwrap()];
        Ordering = [Ordering::Less, Ordering::Equal, Ordering::Greater];
        &str = ["", "x"];
        Vec<u8> = [vec![], vec![1]];
        (u16, bool, u32) = [(1, true, 2), (3, false, 4)];
        Abc = [Abc::A, Abc::B, Abc::C];
        L1 = [L1::X(Abc::C), L1::Y, L1::Z(Abc::B, 255)];
        L2 = [L2::P(L1::X(Abc::A)), L2::P(L1::Y), L2::P(L1::Z(Abc::C, 1)), L2::Q(true, false), L2::R];
        L3 = [L3::S(None), L3::S(Some(L2::R)), L3::S(Some(L2::P(L1::Z(Abc::A, 9)))), L3::T(Box::new(L3::V)), L3::U { a: 4, b: L1::X(Abc::B) }, L3::V];
        Big = [Big::Data([1, 2, 3, 4, 5], true), Big::Few(1, 2), Big::Str("s".into()), Big::Nil];
        Neg = [Neg::M, Neg::N, Neg::Z, Neg::P];
        Sparse = [Sparse::A, Sparse::B, Sparse::C];
        Far = [Far::A, Far::B, Far::C];
        Auto = [Auto::A, Auto::B, Auto::C, Auto::D];
        Tagged = [Tagged::A(1), Tagged::B { x: 2, y: 3 }, Tagged::C];
        CEnum = [CEnum::A(1, 2), CEnum::B(0.5), CEnum::C];
        CTag = [CTag::A(1, 2), CTag::B(3), CTag::C(Some(Box::new(4))), CTag::C(None)];
        Loose = [Loose { a: 1, b: 2, c: 3, d: 4, e: 5 }];
        Clear = [Clear((), NonZeroU16::MIN, [])];
        Part = [Part::Some(0), Part::Some(u32::MAX)];
        Single = [Single::Only(5)];
        Wide = [Wide::I(i128::MIN), Wide::U(u128::MAX, 5), Wide::N];
        Result<u32, Infallible> = [Ok(3)];
        Option<Void> = [None];
    }
    reprs();
    let Ok(x) = fail(black_box(21));
    let Err(e) = only_err(black_box(4));
    d!("uninhabited {} {} {}", x, e, part(&black_box(Part::Some(6))));
    for (a, k) in [(i128::MIN, 5), (-(1 << 100), 64), (12345678901234567890123, 1), (-7, 3)] { d!("wide {:?}", wide(black_box(a), k, a as u128 ^ 0xffff_0000, (1, a.wrapping_neg() >> 70))); }
    d!("wide {:?} {:?} {:e}", black_box("-170141183460469231731687303715884105728").parse::<i128>(), "340282366920938463463374607431768211456".parse::<u128>().is_err(), black_box(u128::MAX) as f32);
}
