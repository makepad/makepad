// Values live across `black_box` and inline `asm!`: the empty barrier saves nothing around it, a
// block with instructions saves and restores as around a call, and neither loses a value held in a
// register the block names or its `clobber_abi` takes. Loops carry floats across calls that never
// change them (stored once, before the loop). Output matches rustc.
use std::arch::asm;
use std::hint::black_box;

#[inline(never)]
fn boxed(n: u64) -> u64 {
    let (mut a, mut b, mut c, mut d) = (n, n.wrapping_mul(3), n ^ 0x55, n.rotate_left(9));
    let (mut e, mut f, mut g, mut h) = (!n, n >> 3, n.wrapping_add(11), n << 5);
    let (mut x, mut y, mut z) = (n as f64 * 0.5, n as f64 + 0.25, 1.0f64);
    let mut kept = [0u8; 16];
    for i in 0..n % 97 + 3 {
        let r = black_box(a.wrapping_add(i));
        black_box(&mut kept)[(i % 16) as usize] ^= r as u8;
        black_box(());
        a = a.wrapping_add(b);
        b ^= c.rotate_left(7);
        c = c.wrapping_mul(d | 1);
        d = d.wrapping_sub(e);
        e ^= f.wrapping_add(r);
        f = f.rotate_right(3) ^ g;
        g = g.wrapping_add(h);
        h ^= a;
        x = black_box(x) * 1.000001 + y;
        y += z * black_box(0.125);
        z = black_box(z) + 0.5;
    }
    let ints = a ^ b ^ c ^ d ^ e ^ f ^ g ^ h;
    ints ^ x.to_bits() ^ y.to_bits().rotate_left(1) ^ z.to_bits().rotate_left(2) ^ kept.iter().fold(0u64, |s, &k| s.rotate_left(8) ^ k as u64)
}

/// Runs a block that overwrites registers, naming them or the whole C ABI's.
#[inline(never)]
fn scribble(v: u64) -> u64 {
    let out: u64;
    #[cfg(target_arch = "x86_64")]
    unsafe {
        asm!(
            "mov {o}, {i}", "add {o}, 1",
            "mov rax, -1", "mov rcx, -1", "mov rdx, -1", "mov rsi, -1", "mov rdi, -1", "mov r8, -1", "mov r9, -1",
            "pcmpeqd xmm0, xmm0", "pcmpeqd xmm1, xmm1", "pcmpeqd xmm2, xmm2", "pcmpeqd xmm3, xmm3", "pcmpeqd xmm8, xmm8",
            i = in(reg) v, o = out(reg) out,
            out("rax") _, out("rcx") _, out("rdx") _, out("rsi") _, out("rdi") _, out("r8") _, out("r9") _,
            out("xmm0") _, out("xmm1") _, out("xmm2") _, out("xmm3") _, out("xmm8") _,
        );
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        asm!(
            "add {o}, {i}, #1",
            "mov x0, #-1", "mov x1, #-1", "mov x2, #-1", "mov x3, #-1", "mov x9, #-1", "mov x12, #-1",
            "movi v0.16b, #255", "movi v1.16b, #255", "movi v8.16b, #255", "movi v16.16b, #255",
            i = in(reg) v, o = out(reg) out,
            out("x0") _, out("x1") _, out("x2") _, out("x3") _, out("x9") _, out("x12") _,
            out("v0") _, out("v1") _, out("v8") _, out("v16") _,
        );
    }
    out
}

#[inline(never)]
fn abi_clobber() {
    unsafe { asm!("", clobber_abi("C")) }
}

#[inline(never)]
fn around_asm(n: u64) -> u64 {
    let (mut a, mut b, mut c) = (n, n.wrapping_mul(7), !n);
    let (d, e) = (n.rotate_left(21), n ^ 0x1234);
    let (mut x, mut y) = (n as f64, 2.5f64);
    let (p, q) = (n as f32 * 0.25, n as f64 / 7.0);
    for _ in 0..n % 61 + 2 {
        a = scribble(a).wrapping_add(b);
        abi_clobber();
        b = black_box(b).rotate_left(5) ^ c;
        c = scribble(c ^ d).wrapping_add(e);
        x = x * 1.5 + q + black_box(p) as f64;
        y = (y + x).sqrt();
        unsafe { asm!("", clobber_abi("C")) }
    }
    a ^ b ^ c ^ d ^ e ^ x.to_bits() ^ y.to_bits() ^ (p.to_bits() as u64) ^ q.to_bits()
}

trait Shape {
    fn area(&self, scale: f64) -> f64;
}
struct Square(f64);
struct Disc(f64);
impl Shape for Square {
    #[inline(never)]
    fn area(&self, scale: f64) -> f64 {
        self.0 * self.0 * scale
    }
}
impl Shape for Disc {
    #[inline(never)]
    fn area(&self, scale: f64) -> f64 {
        self.0 * self.0 * 3.140625 * scale
    }
}

/// Floats unchanged by a loop live across its calls, some changed between them; no pass, one, many,
/// and an inner loop inside an outer one.
#[inline(never)]
fn invariants(shapes: &[Box<dyn Shape>], scale: f64, bias: f64, rounds: u32) -> f64 {
    let (k, m) = (scale * 1.25, bias - 0.75);
    let mut total = 0.0;
    for r in 0..rounds {
        let outer = r as f64 * 0.5 + m;
        for s in shapes {
            total += s.area(k) + m;
            total += s.area(outer) * k;
        }
        total += black_box(outer) + k;
    }
    total + k + m
}

fn run() {
    let mut h = 0u64;
    for n in [0u64, 1, 2, 63, 1000, 65_537, u64::MAX - 3] {
        h = h.rotate_left(7) ^ boxed(black_box(n));
        h = h.rotate_left(7) ^ around_asm(black_box(n));
    }
    println!("barriers {h:016x}");
    let shapes: Vec<Box<dyn Shape>> = (0..40).map(|i| if i % 3 == 0 { Box::new(Disc(i as f64 * 0.5)) as Box<dyn Shape> } else { Box::new(Square(i as f64 * 0.25)) }).collect();
    let mut bits = 0u64;
    for i in 0..3000u32 {
        let take = (i % 41) as usize;
        bits = bits.rotate_left(3) ^ invariants(&shapes[..take], black_box(i as f64 * 0.001), black_box(2.0), i % 4).to_bits();
    }
    println!("loops {bits:016x}");
}

#[test]
fn values_live_across_barriers_and_asm() {
    run();
}

fn main() {
    run();
}
