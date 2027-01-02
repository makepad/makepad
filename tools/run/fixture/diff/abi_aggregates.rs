// diff_fast corpus program: aggregates by value, as arguments and results, through the Rust ABI, `extern "C"`,
// fn pointers and trait objects, and into the C library, which was built by another compiler:
// - every register class of SysV x86-64 (INTEGER, SSE, mixed eightbytes, MEMORY) and AAPCS64 (homogeneous
//   float aggregates of 1 to 4 members, small and large composites, 16-byte alignment);
// - after enough scalar arguments that an aggregate falls on the stack, whole or not at all;
// - large results (sret) into a place the arguments were read from;
// - C calls taking and returning structs (div, ldiv, the complex functions) and variadic ones (snprintf).
// rustc --test -O and `makepad test` (all tiers) must print identical D lines.
macro_rules! d { ($($a:tt)*) => { println!("D {}", format!($($a)*)) } }
fn rounds(f: fn()) {
    let ms: u64 = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for r in 0..4 { f(); if r < 3 && ms > 0 { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
}
#[test]
fn run() { rounds(work); }

use std::ffi::{c_char, c_double, c_float, c_int, c_long};
use std::hint::black_box;

macro_rules! shapes { ($($(#[$m:meta])* $n:ident { $($f:ident: $t:ty),* })*) => { $(#[repr(C)] $(#[$m])* #[derive(Clone, Copy, Debug, PartialEq)] struct $n { $($f: $t),* })* } }
shapes! {
    F1 { a: f32 }
    F2 { a: f32, b: f32 }
    F3 { a: f32, b: f32, c: f32 }
    F4 { a: f32, b: f32, c: f32, d: f32 }
    F5 { a: [f32; 5] }
    D2 { a: f64, b: f64 }
    D3 { a: f64, b: f64, c: f64 }
    D4 { a: [f64; 2], b: D2 }
    D5 { a: [f64; 5] }
    FD { a: f32, b: f64 }
    FI { a: f32, b: i32 }
    IF { a: i32, b: f32 }
    FFI { a: f32, b: f32, c: i32 }
    DB { a: f64, b: u8 }
    LD { a: i64, b: f64 }
    DL { a: f64, b: i64 }
    B3 { a: u8, b: i8, c: u8 }
    B5 { a: [u8; 5] }
    S6 { a: u16, b: i16, c: u16 }
    Mix12 { a: u8, b: u16, c: u32, d: i8 }
    B17 { a: [u8; 17] }
    I3 { a: u64, b: u32, c: u16 }
    Nest { a: F2, b: B3, c: u8 }
    W { a: u128 }
    WI { a: u8, b: u128 }
    Big { a: [u64; 9], b: f32, c: u8 }
}
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, PartialEq)]
struct A16 { a: u32, b: f32 }
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, PartialEq)]
struct A64 { a: u64, b: u8 }

// each shape goes alone, after registers ran out, twice around scalars, and back as a result
macro_rules! pass {
    ($($t:ident $e:expr;)*) => { $({
        #[inline(never)]
        fn rust(x: $t, k: u32) -> ($t, u32) { black_box(k); (x, k + 1) }
        #[inline(never)]
        extern "C" fn alone(x: $t) -> $t { black_box(x) }
        #[inline(never)]
        extern "C" fn late(a: u64, b: f64, c: u8, e: f32, g: i16, x: $t, h: u64, i: u64, j: f64, y: $t, k: u32, l: f32, z: $t) -> $t {
            // scalars around it: a wrong register or stack offset moves them
            assert_eq!((a, b, c, e, g, h, i, j, k, l), (1, 2.5, 3, 4.5, -5, 6, 7, 8.5, 9, 10.5));
            assert!(x == y);
            z
        }
        #[inline(never)]
        extern "C" fn full(_: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64, n: u64, _: f64, _: f64, _: f64, _: f64, _: f64, _: f64, _: f64, f: f64, x: $t, m: u8, y: $t) -> $t {
            assert_eq!((n, f, m), (8, 8.0, 77));
            assert!(x == y);
            y
        }
        let v: $t = black_box($e);
        let p: extern "C" fn($t) -> $t = black_box(alone);
        let (r, k) = rust(v, 41);
        let q = late(1, 2.5, 3, 4.5, -5, v, 6, 7, 8.5, v, 9, 10.5, r);
        let u = full(1, 2, 3, 4, 5, 6, 7, 8, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, v, 77, p(q));
        d!("{} {} {:?}", stringify!($t), k, u);
        assert!(u == v);
    })* }
}
fn shapes() {
    let d2 = D2 { a: 1.25, b: -2.5 };
    pass! {
        F1 F1 { a: 1.5 };
        F2 F2 { a: 1.5, b: -2.5 };
        F3 F3 { a: 1.5, b: -2.5, c: 3.25 };
        F4 F4 { a: 1.5, b: -2.5, c: 3.25, d: 1e20 };
        F5 F5 { a: [1.0, 2.0, 3.0, 4.0, 5.5] };
        D2 d2;
        D3 D3 { a: 1.0, b: 1e300, c: -0.0 };
        D4 D4 { a: [3.0, 4.0], b: d2 };
        D5 D5 { a: [1.0, 2.0, 3.0, 4.0, 5.5] };
        FD FD { a: 0.5, b: 0.75 };
        FI FI { a: 0.5, b: -7 };
        IF IF { a: i32::MIN, b: 9.0 };
        FFI FFI { a: 0.5, b: 1.5, c: -9 };
        DB DB { a: 6.5, b: 200 };
        LD LD { a: -1, b: 2.0 };
        DL DL { a: 2.0, b: i64::MIN };
        B3 B3 { a: 255, b: -128, c: 1 };
        B5 B5 { a: [1, 2, 3, 4, 250] };
        S6 S6 { a: 65535, b: -32768, c: 3 };
        Mix12 Mix12 { a: 200, b: 60000, c: 4_000_000_000, d: -3 };
        B17 B17 { a: [9, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 255] };
        I3 I3 { a: u64::MAX, b: 5, c: 6 };
        Nest Nest { a: F2 { a: 7.0, b: 8.0 }, b: B3 { a: 1, b: -2, c: 3 }, c: 4 };
        W W { a: u128::MAX - 5 };
        WI WI { a: 9, b: 1 << 100 };
        Big Big { a: [1, 2, 3, 4, 5, 6, 7, 8, 9], b: 0.5, c: 8 };
        A16 A16 { a: 3, b: 4.5 };
        A64 A64 { a: 5, b: 6 };
    }
}

// ---- large results over their own arguments, and by dyn and fn pointer
#[inline(never)]
fn rotate(b: Big, by: usize) -> Big { let mut r = Big { b: b.c as f32, c: b.b as u8, ..b }; for i in 0..9 { r.a[i] = b.a[(i + by) % 9] * 3; } r }
#[inline(never)]
fn change(mut b: Big, out: &mut Vec<Big>) -> u64 { b.a[4] = 1000; b.b += 1.0; out.push(b); b.a.iter().sum() }
trait Shape { fn grow(&self, b: Big, d: D4, f: F3) -> (Big, D3); fn into(self: Box<Self>, w: W) -> [u128; 3]; }
struct Unit;
struct Scale(f64, [u32; 6]);
impl Shape for Unit {
    fn grow(&self, b: Big, _: D4, f: F3) -> (Big, D3) { (rotate(b, 1), D3 { a: f.c as f64, b: f.b as f64, c: f.a as f64 }) }
    fn into(self: Box<Self>, w: W) -> [u128; 3] { [w.a; 3] }
}
impl Shape for Scale {
    fn grow(&self, b: Big, d: D4, f: F3) -> (Big, D3) { let mut b = b; b.a[0] += self.1[5] as u64; (b, D3 { a: d.a[1] * self.0, b: d.b.b * self.0, c: f.a as f64 }) }
    fn into(self: Box<Self>, w: W) -> [u128; 3] { [w.a >> 3, self.1[2] as u128, self.0 as u128] }
}
#[inline(never)]
fn mixed(a: Option<u32>, b: (u8, f64), c: &str, d: Result<u64, u8>, e: [u16; 3], f: Option<Box<u32>>, g: (f32, f32, f32), h: [f64; 3], i: bool, j: char) -> (Option<(u32, f64)>, String, [u8; 33]) {
    let mut t = [i as u8; 33];
    t[32] = j as u32 as u8;
    (a.map(|a| (a + b.0 as u32, b.1 + h[2])), format!("{c}{d:?}{e:?}{f:?}{g:?}"), t)
}

// ---- the C library's side
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct DivT { quot: c_int, rem: c_int }
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct LDivT { quot: c_long, rem: c_long }
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct C64 { re: c_double, im: c_double }
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct C32 { re: c_float, im: c_float }
extern "C" {
    fn div(a: c_int, b: c_int) -> DivT;
    fn ldiv(a: c_long, b: c_long) -> LDivT;
    fn conj(z: C64) -> C64;
    fn conjf(z: C32) -> C32;
    fn cabs(z: C64) -> c_double;
    fn cabsf(z: C32) -> c_float;
    fn snprintf(buf: *mut c_char, n: usize, fmt: *const c_char, ...) -> c_int;
}
fn library() {
    unsafe {
        let div_ptr: unsafe extern "C" fn(c_int, c_int) -> DivT = black_box(div);
        d!("div {:?} {:?}", div(black_box(-17), 5), div_ptr(black_box(99), -10));
        d!("ldiv {:?}", ldiv(black_box(-1_000_000_007), 1000));
        d!("conj {:?} {:?}", conj(black_box(C64 { re: 1.5, im: 2.5 })), conjf(black_box(C32 { re: -1.5, im: 0.25 })));
        d!("cabs {} {}", cabs(black_box(C64 { re: 3.0, im: 4.0 })), cabsf(black_box(C32 { re: 6.0, im: -8.0 })));
        let mut buf = [0u8; 160];
        let n = snprintf(buf.as_mut_ptr().cast(), buf.len(), c"%d %.3f %s %llu %g %c %x %.2f %ld %.1f %.1f %.1f %.1f %.1f %.1f %d".as_ptr(),
            black_box(-5i32), 3.25f64, c"text".as_ptr(), u64::MAX, 1e10f64, b'z' as c_int, 0xbeefu32, -0.125f64, c_long::MIN,
            1.0f64, 2.0f64, 3.0f64, 4.0f64, 5.0f64, 6.0f64, 42i32);
        d!("snprintf {} {}", n, std::str::from_utf8(&buf[..n as usize]).unwrap());
    }
}

fn work() {
    shapes();
    let mut b = black_box(Big { a: [1, 2, 3, 4, 5, 6, 7, 8, 9], b: 5.0, c: 6 });
    for i in 0..5 { b = rotate(b, i); }
    let mut out = Vec::new();
    let s = change(b, &mut out);
    d!("sret {:?} {} {:?}", b, s, out[0]);
    let f3 = F3 { a: 1.0, b: 2.0, c: 3.0 };
    let d4 = D4 { a: [3.0, 4.0], b: D2 { a: 5.0, b: 6.0 } };
    let all: [Box<dyn Shape>; 2] = [Box::new(Unit), black_box(Box::new(Scale(1.5, [7, 8, 9, 10, 11, 12])))];
    for s in all { d!("dyn {:?} {:?}", s.grow(b, d4, f3), s.into(W { a: 1 << 90 })); }
    let f: fn(Big, usize) -> Big = black_box(rotate);
    d!("pointer {:?}", (0..4).fold(b, |b, i| f(b, i)).a);
    d!("mixed {:?}", mixed(black_box(Some(4)), (3, 0.5), "s", Err(7), [1, 2, 3], Some(Box::new(8)), (0.5, 1.5, 2.5), [1.0, 2.0, 3.0], true, '~'));
    d!("mixed {:?}", mixed(black_box(None), (3, 0.5), "", Ok(1 << 40), [4, 5, 6], None, (0.5, 1.5, 2.5), [1.0, 2.0, 3.0], false, 'é'));
    library();
}
