// diff_fast corpus program: SIMD vectors by value across calls that are not inlined: more of them than there are
// vector registers, wider than one register, between scalars, inside structs, arrays, tuples and Options, as
// results, through fn pointers, closures and trait objects, and held across a call and an unwind.
// (rustc side: RUSTC_BOOTSTRAP=1, set by diff_fast.sh for programs with #![feature].)
#![feature(portable_simd)]
macro_rules! d { ($($a:tt)*) => { println!("D {}", format!($($a)*)) } }
fn rounds(f: fn()) {
    let ms: u64 = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for r in 0..4 { f(); if r < 3 && ms > 0 { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
}
#[test]
fn run() { rounds(work); }

use std::hint::black_box;
use std::simd::{f32x4, f32x8, f64x2, i16x8, i32x4, u64x8, u8x16};

#[inline(never)]
fn one(a: f32x4, k: f32, b: f32x4) -> f32x4 { a * f32x4::splat(k) + b }
#[inline(never)]
fn ten(a: f32x4, b: f32x4, c: i32x4, d: f64x2, e: u8x16, f: i16x8, g: f32x4, h: f64x2, i: f32x4, j: i32x4, n: u32) -> (f32x4, i32x4, f64x2) {
    let _ = black_box((e, f));
    (a + b * g - i, c - j + i32x4::splat(n as i32 + e[3] as i32 + f[7] as i32), d * h)
}
#[inline(never)]
fn wide(a: f32x8, b: u64x8, c: f32) -> (u64x8, f32x8) { (b + b, a * f32x8::splat(c)) }
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pose { at: f32x4, id: u32, spin: f32x4 }
#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct Tagged { tag: u8, v: u8x16 }
#[inline(never)]
fn pose(p: Pose, by: Option<f32x4>) -> Option<Pose> { by.map(|b| Pose { at: p.at + b, id: p.id + 1, spin: p.spin * b }) }
#[inline(never)]
fn tagged(t: Tagged, lanes: [i32x4; 3]) -> (Tagged, i32x4) { (Tagged { tag: t.v[15], v: t.v + u8x16::splat(t.tag) }, lanes[0] * lanes[1] + lanes[2]) }
trait Field { fn at(&self, p: f32x4) -> f32x4; }
struct Shift(f32x4);
struct Turn;
impl Field for Shift { fn at(&self, p: f32x4) -> f32x4 { p + self.0 } }
impl Field for Turn { fn at(&self, p: f32x4) -> f32x4 { let a = p.to_array(); f32x4::from_array([a[1], a[2], a[3], -a[0]]) } }
#[inline(never)]
fn noisy(n: u32) -> u32 { let v: Vec<f64> = (0..n).map(|x| (x as f64).sqrt()).collect(); if n == 7 { panic!("seven") } v.iter().sum::<f64>() as u32 }
struct Last(f32x4);
impl Drop for Last { fn drop(&mut self) { println!("D last {:?}", self.0); } }
// vectors live across calls: the callee may use every vector register
#[inline(never)]
fn held(a: f32x4, n: u32) -> f32x4 {
    let mut l = Last(a);
    let mut s = a;
    for i in 0..n { l.0 += s; s = s + f32x4::splat(noisy(i) as f32); }
    s
}

fn work() {
    let a = black_box(f32x4::from_array([1.0, -2.0, 3.5, 4.0]));
    let b = black_box(f32x4::from_array([0.5, 0.25, -0.125, 8.0]));
    let i = black_box(i32x4::from_array([1, -2, i32::MAX, 4]));
    let d = black_box(f64x2::from_array([1.5, -3.0]));
    let e = black_box(u8x16::from_array(std::array::from_fn(|i| i as u8 * 17)));
    d!("one {:?}", one(a, 2.0, b));
    d!("ten {:?}", ten(a, b, i, d, e, i16x8::from_array([1, 2, 3, 4, 5, 6, 7, -300]), b, d, a, i + i, 9));
    d!("wide {:?}", wide(black_box(f32x8::from_array([1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0])), black_box(u64x8::from_array([1, 2, 3, 4, 5, 6, 7, 1 << 63])), 0.5));
    let p = Pose { at: a, id: 7, spin: b };
    d!("pose {:?} {:?}", pose(p, Some(b)), pose(p, None));
    d!("tagged {:?}", tagged(Tagged { tag: 3, v: e }, [i, i + i, i32x4::splat(5)]));
    let fields: [Box<dyn Field>; 3] = [Box::new(Shift(a)), Box::new(Turn), Box::new(Shift(b))];
    d!("dyn {:?}", fields.iter().fold(b, |p, f| f.at(p)));
    let f: fn(f32x4, f32, f32x4) -> f32x4 = black_box(one);
    let g = move |x: f32x4| f(x, 3.0, a);
    d!("pointer {:?} {:?}", g(b), [a, b].map(g));
    d!("held {:?}", held(a, 5));
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    d!("unwound {:?}", std::panic::catch_unwind(|| held(b, 9)).is_err());
    std::panic::set_hook(hook);
}
