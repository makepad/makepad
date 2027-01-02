// diff_fast corpus program: what the compiler evaluates equals what the program computes: each expression is a
// `const` (rustc's and Relax's const evaluator) and the same fn called with values the optimiser cannot see:
// integers of every width, floats bit for bit, structs, enums, arrays, strings, loops, recursion, references
// into constants, const generics and inline const blocks. Then deep recursion (with drops, big frames, several
// functions, a closure) and calls in tail position whose arguments grow, shrink, swap and return in memory.
// rustc --test -O and `makepad test` (all tiers) must print identical D lines.
macro_rules! d { ($($a:tt)*) => { println!("D {}", format!($($a)*)) } }
fn rounds(f: fn()) {
    let ms: u64 = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for r in 0..4 { f(); if r < 3 && ms > 0 { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
}
#[test]
fn run() { rounds(work); }

use std::hint::black_box;

// `both!(name, f(a, b))`: the constant, then the call with hidden arguments
macro_rules! both { ($n:expr, $f:ident($($a:expr),*) -> $t:ty) => {{
    const C: $t = $f($($a),*);
    static S: $t = $f($($a),*);
    let r: $t = black_box($f)($(black_box($a)),*);
    assert!(C == r && S == r, "{}: const {:?} static {:?} run {:?}", $n, C, S, r);
    d!("{} {:?}", $n, r);
}} }

macro_rules! ints { ($($t:ident $n:ident;)*) => { $(
    const fn $n(a: $t, b: $t, s: u32) -> [$t; 14] {
        let (o, c) = a.overflowing_mul(b);
        [a.wrapping_add(b), a.wrapping_sub(b), o, c as $t, a / b, a % b, a.wrapping_shl(s), a.wrapping_shr(s), a.rotate_left(s), !a ^ b, a.swap_bytes(), a.reverse_bits(), a.saturating_add(b), match a.checked_sub(b) { Some(x) => x, None => 1 }]
    }
    d!("{} {:?}", stringify!($t), { const C: [$t; 14] = $n($t::MAX / 5 * 3, 7, 3); let r = $n(black_box($t::MAX / 5 * 3), black_box(7), black_box(3)); assert!(C == r); r });
    d!("{} {:?}", stringify!($t), { const C: [$t; 14] = $n($t::MIN + 9, 5, 9); let r = $n(black_box($t::MIN + 9), black_box(5), black_box(9)); assert!(C == r); r });
)* } }
const fn counts(x: u64) -> [u32; 6] { [x.count_ones(), x.leading_zeros(), x.trailing_zeros(), x.ilog2(), x.ilog10(), x.next_power_of_two().trailing_zeros()] }
const fn casts(x: i64) -> (i8, u8, i32, u16, u128, i128, usize) { (x as i8, x as u8, x as i32, x as u16, x as u128, x as i128, (x as u32) as usize) }

// ---- floats, by their bits (no NaN: its bits are not specified)
const fn floats(a: f64, b: f64) -> [u64; 9] { [(a + b).to_bits(), (a - b).to_bits(), (a * b).to_bits(), (a / b).to_bits(), (a % b).to_bits(), (-a).to_bits(), (a as f32 as f64).to_bits(), a.abs().to_bits(), a.max(b).to_bits()] }
const fn floats32(a: f32, b: f32) -> ([u32; 6], bool, bool) { ([(a + b).to_bits(), (a - b).to_bits(), (a * b).to_bits(), (a / b).to_bits(), (a % b).to_bits(), a.min(b).to_bits()], a < b, a == b) }
const fn to_ints(x: f64) -> (i32, u8, i64, u64, i128, f32) { (x as i32, x as u8, x as i64, x as u64, x as i128, x as f32) }
const fn from_ints(a: i64, b: u64, c: u128) -> (f32, f64, f32, f64, f32, f64) { (a as f32, a as f64, b as f32, b as f64, c as f32, c as f64) }
const fn series(n: u32) -> f64 { let (mut s, mut k, mut t) = (0.0, 0, 1.0); while k < n { s += t; k += 1; t = t * 0.7 / k as f64; } s }

// ---- shapes
#[derive(Clone, Copy, Debug, PartialEq)]
enum Op { Push(i64), Add, Mul, Dup, Swap, JumpIf(u8), Neg { times: u8 }, Stop }
#[derive(Clone, Copy, Debug, PartialEq)]
struct Machine { stack: [i64; 8], top: usize, steps: u32, last: Option<Op> }
const fn exec(code: &[Op], limit: u32) -> Result<Machine, (&'static str, usize)> {
    let mut m = Machine { stack: [0; 8], top: 0, steps: 0, last: None };
    let mut pc = 0;
    while pc < code.len() {
        if m.steps == limit { return Err(("steps", pc)); }
        m.steps += 1;
        let op = code[pc];
        m.last = Some(op);
        pc += 1;
        match op {
            Op::Push(v) => { if m.top == 8 { return Err(("full", pc)); } m.stack[m.top] = v; m.top += 1; }
            Op::Add | Op::Mul if m.top < 2 => return Err(("empty", pc)),
            Op::Add => { m.top -= 1; m.stack[m.top - 1] = m.stack[m.top - 1].wrapping_add(m.stack[m.top]); }
            Op::Mul => { m.top -= 1; m.stack[m.top - 1] = m.stack[m.top - 1].wrapping_mul(m.stack[m.top]); }
            Op::Dup => { m.stack[m.top] = m.stack[m.top - 1]; m.top += 1; }
            Op::Swap => { let t = m.stack[m.top - 1]; m.stack[m.top - 1] = m.stack[m.top - 2]; m.stack[m.top - 2] = t; }
            Op::JumpIf(to) => { m.top -= 1; if m.stack[m.top] > 0 { pc = to as usize; } }
            Op::Neg { times } => { let mut i = 0; while i < times { m.stack[m.top - 1] = -m.stack[m.top - 1]; i += 1; } }
            Op::Stop => break,
        }
    }
    Ok(m)
}
const CODE: &[Op] = &[Op::Push(1), Op::Push(10), Op::Swap, Op::Push(3), Op::Mul, Op::Swap, Op::Push(-1), Op::Add, Op::Dup, Op::JumpIf(2), Op::Neg { times: 3 }, Op::Stop, Op::Push(5)];
const fn crc_table() -> [u32; 256] { let mut t = [0; 256]; let mut i = 0; while i < 256 { let mut c = i as u32; let mut k = 0; while k < 8 { c = if c & 1 == 1 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 }; k += 1; } t[i] = c; i += 1; } t }
static CRC: [u32; 256] = crc_table();
const fn crc(s: &[u8]) -> u32 { let t = crc_table(); let mut c = !0; let mut i = 0; while i < s.len() { c = t[((c ^ s[i] as u32) & 255) as usize] ^ (c >> 8); i += 1; } !c }
const fn split(s: &str, at: u8) -> (&str, &str) { let b = s.as_bytes(); let mut i = 0; while i < b.len() { if b[i] == at { let (l, r) = b.split_at(i); if let (Ok(l), Ok(r)) = (std::str::from_utf8(l), std::str::from_utf8(r)) { return (l, r); } } i += 1; } (s, "") }
const fn ack(m: u64, n: u64) -> u64 { if m == 0 { n + 1 } else if n == 0 { ack(m - 1, 1) } else { ack(m - 1, ack(m, n - 1)) } }
const fn sorted<const N: usize>(mut a: [i32; N]) -> [i32; N] { let mut i = 1; while i < N { let mut j = i; while j > 0 && a[j - 1] > a[j] { a.swap(j - 1, j); j -= 1; } i += 1; } a }
struct Fib<const N: usize>;
impl<const N: usize> Fib<N> { const ALL: [u64; N] = { let mut a = [1; N]; let mut i = 2; while i < N { a[i] = a[i - 1] + a[i - 2]; i += 1; } a }; const LAST: &'static u64 = &Self::ALL[N - 1]; }
struct Node { name: &'static str, next: Option<&'static Node>, f: fn(u32) -> u32 }
static LIST: Node = Node { name: "a", next: Some(&Node { name: "b", next: Some(&TAIL), f: |x| x + 1 }), f: |x| x * 5 };
static TAIL: Node = Node { name: "c", next: None, f: u32::reverse_bits };
trait Id { const ID: u32; const NAMES: &'static [&'static str] = &["default"]; }
impl Id for u8 { const ID: u32 = 1; }
impl<T: Id> Id for [T; 2] { const ID: u32 = T::ID * 10 + 2; const NAMES: &'static [&'static str] = &["pair", T::NAMES[0]]; }
fn inline<T>() -> (usize, bool) { (const { size_of::<T>() * 3 + align_of::<T>() }, const { size_of::<T>() > 4 }) }
fn constants() {
    ints! { u8 iu8; i8 ii8; u16 iu16; i16 ii16; u32 iu32; i32 ii32; u64 iu64; i64 ii64; u128 iu128; i128 ii128; usize ius; }
    both!("counts", counts(0x00f0_1234_5678_9a00) -> [u32; 6]);
    both!("casts", casts(-0x1234_5678_9abc_def1) -> (i8, u8, i32, u16, u128, i128, usize));
    both!("floats", floats(1.0 / 3.0, -7.25e-3) -> [u64; 9]);
    both!("floats", floats(f64::MAX, 5e-324) -> [u64; 9]);
    both!("floats32", floats32(16777217.0, 0.1) -> ([u32; 6], bool, bool));
    both!("floats32", floats32(-0.0, 1e-45) -> ([u32; 6], bool, bool));
    both!("to_ints", to_ints(-2147483649.75) -> (i32, u8, i64, u64, i128, f32));
    both!("to_ints", to_ints(f64::INFINITY) -> (i32, u8, i64, u64, i128, f32));
    both!("to_ints", to_ints(f64::NAN.abs().min(300.5)) -> (i32, u8, i64, u64, i128, f32));
    both!("from_ints", from_ints(-0x7fff_ffff_ffff_fdff, 0xffff_ff7f_ffff_ffff, u128::MAX - (1 << 103)) -> (f32, f64, f32, f64, f32, f64));
    both!("series", series(25) -> f64);
    both!("exec", exec(CODE, 200) -> Result<Machine, (&'static str, usize)>);
    both!("exec", exec(CODE, 20) -> Result<Machine, (&'static str, usize)>);
    both!("exec", exec(&[Op::Push(3), Op::Add], 20) -> Result<Machine, (&'static str, usize)>);
    both!("crc", crc(b"The quick brown fox") -> u32);
    both!("split", split("k\u{e9}y=value", b'=') -> (&'static str, &'static str));
    both!("ack", ack(2, 9) -> u64);
    d!("table {:x} {}", CRC.iter().fold(0, |a: u32, &x| a.rotate_left(1) ^ x), CRC == crc_table());
    const S: [i32; 9] = sorted([5, -3, 9, 0, i32::MIN, 9, 2, 1, i32::MAX]);
    d!("sorted {:?} {}", S, S == sorted(black_box([5, -3, 9, 0, i32::MIN, 9, 2, 1, i32::MAX])));
    d!("fib {:?} {} {}", Fib::<12>::ALL, Fib::<60>::LAST, Fib::<2>::LAST);
    let (mut n, mut s) = (Some(&LIST), String::new());
    while let Some(x) = n { s += &format!("{}{} ", x.name, (x.f)(black_box(3))); n = x.next; }
    d!("list {} {}", s, std::ptr::eq(LIST.next.unwrap().next.unwrap(), &TAIL));
    d!("assoc {} {:?} {}", <[[u8; 2]; 2]>::ID, <[[u8; 2]; 2]>::NAMES, <u8 as Id>::NAMES[0]);
    d!("inline {:?} {:?} {:?}", inline::<u8>(), inline::<(u64, u16)>(), inline::<String>());
}

// ---- deep recursion, on a thread with the stack for it
struct Count<'a>(&'a mut u64, u64);
impl Drop for Count<'_> { fn drop(&mut self) { *self.0 = self.0.wrapping_mul(31).wrapping_add(self.1); } }
#[inline(never)]
fn dropping(n: u64, h: &mut u64) -> u64 { let c = Count(h, n); if n == 0 { return 1; } let r = dropping(n - 1, c.0); r ^ c.1.wrapping_mul(r | 1) }
#[inline(never)]
fn frames(n: u32, a: [u64; 24]) -> [u64; 24] { if n == 0 { return a; } let mut b = a; b[n as usize % 24] ^= n as u64; let mut r = frames(n - 1, b); r[0] = r[0].wrapping_add(a[n as usize % 24]); r }
enum List { Nil, Cons(u32, Box<List>) }
fn list(n: u32) -> List { if n == 0 { List::Nil } else { List::Cons(n, Box::new(list(n - 1))) } }
fn total(l: &List) -> u64 { match l { List::Nil => 0, List::Cons(x, l) => *x as u64 + total(l) } }
#[inline(never)]
fn expr(s: &[u8], i: &mut usize) -> i64 { let mut v = term(s, i); while *i < s.len() && s[*i] == b'+' { *i += 1; v += term(s, i); } v }
#[inline(never)]
fn term(s: &[u8], i: &mut usize) -> i64 { if s[*i] == b'(' { *i += 1; let v = expr(s, i); *i += 1; -v } else { let d = s[*i] - b'0'; *i += 1; d as i64 } }
#[inline(never)]
fn by_closure(n: u32, f: &mut dyn FnMut(u32) -> u32) -> u32 { if n == 0 { f(1) } else { by_closure(n - 1, &mut |x| f(x.wrapping_mul(3) ^ n)) } }
fn deep() {
    let r = std::thread::Builder::new().stack_size(256 << 20).spawn(|| {
        let mut h = 0;
        let a = dropping(20_000, &mut h);
        let f = frames(10_000, std::array::from_fn(|i| i as u64)).iter().fold(0u64, |s, x| s.rotate_left(7) ^ x);
        let l = list(20_000);
        let s = "(".repeat(5000) + "1+2" + &"+3)".repeat(5000);
        let boom = std::panic::catch_unwind(|| { fn down(n: u32) -> u32 { let _b = Box::new(n); if n == 0 { std::panic::resume_unwind(Box::new(8u8)) } down(n - 1) + 1 } down(3000) });
        (a, h, f, total(&l), expr(s.as_bytes(), &mut 0), by_closure(4000, &mut |x| x + 1), boom.is_err())
    }).unwrap().join().unwrap();
    d!("deep {:?}", r);
}

// ---- calls in tail position (their depth fits the stack even where a call stays a call)
#[inline(never)]
fn grow(n: u32, a: u64) -> u64 { if n == 0 { return a; } many(n - 1, a, 1, 2.0, 3, 4, 5, 6, 7, [8, 9, 10], 11.5, n as u8) }
#[inline(never)]
fn many(n: u32, a: u64, b: u64, c: f64, d: u64, e: u64, f: u64, g: u64, h: u64, i: [u32; 3], j: f32, k: u8) -> u64 {
    if n % 3 == 0 { return grow(n, a.wrapping_mul(31) ^ (b + d + e + f + g + h + i[1] as u64 + k as u64) ^ (c + j as f64) as u64); }
    many(n - 1, a ^ h, h, j as f64, b, d, e, f, g, [i[2], i[0], i[1]], c as f32, k.wrapping_add(n as u8))
}
#[inline(never)]
fn swap(n: u32, a: f64, b: f64, c: u64, d: u64) -> (f64, f64, u64, u64) { if n == 0 { (a, b, c, d) } else { swap(n - 1, b, a + 0.5, d, c + 1) } }
#[inline(never)]
fn build(n: u32, mut v: Vec<u32>) -> Result<Vec<u32>, String> { if n == 0 { return Ok(v); } if n == 7777 { return Err(v.len().to_string()); } if v.len() == 9 { v = v[4..].to_vec(); } v.push(n); build(n - 1, v) }
fn tails() {
    d!("tail {} {:?} {:?} {:?}", grow(black_box(3000), 1), swap(black_box(2001), 1.0, 2.0, 3, 4), build(black_box(2000), vec![]), build(black_box(7800), vec![]));
}

fn work() { constants(); deep(); tails(); }
