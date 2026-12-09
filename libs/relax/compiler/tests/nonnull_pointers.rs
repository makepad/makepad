// Differential regression for passes.rs::fold_nonnull: a null test folds only where the pointer
// cannot be null. Run with rustc -O --test --edition 2021, and Relax at O1 and
// RELAX_O3_CALLS=3 (RELAX_OPT=-ic: the fold off).
// Wrapping and integer arithmetic reach 0 (`wrapping_add` / `wrapping_sub` / `wrapping_offset` on
// pointers, `usize` adds), an offset of 0 keeps a null pointer null, an in-bounds `add` in one
// arm says nothing about the same wrapping arithmetic in another, and the nullable fields next to
// non-null ones stay nullable. Then the loops the fold is for: slice iterators.
use std::hint::black_box;
use std::mem::MaybeUninit;

#[inline(never)]
fn integer_wraps_to_zero(r: &u64) -> bool {
    let a = r as *const u64 as usize;
    let n = black_box(0usize.wrapping_sub(a));
    a.wrapping_add(n) == 0
}

#[inline(never)]
fn pointer_wraps_to_null(r: &u8) -> u32 {
    let p = r as *const u8;
    let a = p as usize;
    let n = black_box(0usize.wrapping_sub(a));
    let mut k = 0;
    k += p.wrapping_add(n).is_null() as u32;
    k += p.wrapping_sub(black_box(a)).is_null() as u32 * 2;
    k += p.wrapping_offset(n as isize).is_null() as u32 * 4;
    k += (p as *mut u8).wrapping_add(n).is_null() as u32 * 8;
    k += p.wrapping_byte_add(n).is_null() as u32 * 16;
    k
}

#[inline(never)]
fn null_stays_null() -> u32 {
    let p: *const u8 = black_box(std::ptr::null());
    let q: *const u32 = black_box(std::ptr::null());
    let mut k = 0;
    unsafe {
        k += p.add(black_box(0)).is_null() as u32;
        k += p.offset(black_box(0)).is_null() as u32 * 2;
        k += q.sub(black_box(0)).is_null() as u32 * 4;
    }
    k
}

/// The in-bounds arm never runs when `inside` is false, so its `add` promises nothing; both
/// offsets are loop invariants of the same operands.
#[inline(never)]
fn one_arm_in_bounds(p: *const u8, n: usize, inside: &[bool]) -> u64 {
    let mut k = 0u64;
    for &f in inside {
        if f {
            let q = unsafe { p.add(n) };
            k = k.wrapping_mul(31).wrapping_add(q.is_null() as u64 + black_box(q) as u64 % 7);
        } else {
            let q = p.wrapping_add(n);
            k = k.wrapping_mul(31).wrapping_add(q.is_null() as u64 * 5 + 1);
        }
    }
    k
}

/// The same without a loop: both arms on one condition.
#[inline(never)]
fn either_offset(p: *const u8, n: usize, inside: bool) -> bool {
    let q = if inside { unsafe { p.add(n) } } else { p.wrapping_add(n) };
    q.is_null()
}

/// A word read as a reference in one arm and as a raw pointer in the other.
#[inline(never)]
fn either_read(slot: &usize, typed: &[bool]) -> u64 {
    let mut k = 0u64;
    for &t in typed {
        if t {
            let r: &u8 = unsafe { *(slot as *const usize as *const &u8) };
            k = k.wrapping_mul(31).wrapping_add(*r as u64);
        } else {
            let r: *const u8 = unsafe { *(slot as *const usize as *const *const u8) };
            k = k.wrapping_mul(31).wrapping_add(r.is_null() as u64 * 5 + 1);
        }
    }
    k
}

#[derive(Clone, Copy)]
struct Mixed {
    raw: *const u8,
    reference: &'static u8,
    maybe: Option<&'static u8>,
    count: usize,
    call: fn() -> u64,
    maybe_call: Option<fn() -> u64>,
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
union Word {
    reference: &'static u8,
    bits: usize,
}

fn five() -> u64 {
    5
}

#[inline(never)]
fn nullable_fields(m: &Mixed, w: &Word, u: &MaybeUninit<(&'static u8, usize)>) -> u64 {
    let m = *m;
    let w = *w;
    let u = *u;
    let mut k = 0;
    k += m.raw.is_null() as u64;
    k += m.maybe.is_none() as u64 * 2;
    k += m.maybe_call.is_none() as u64 * 4;
    k += (m.count == 0) as u64 * 8;
    k += unsafe { w.bits == 0 } as u64 * 16;
    k += unsafe { *(u.as_ptr() as *const usize) == 0 } as u64 * 32;
    k + *m.reference as u64 * 64 + (m.call)() * 100000
}

#[inline(never)]
fn forward(s: &[u16]) -> u64 {
    let mut h = 0u64;
    for (i, x) in s.iter().enumerate() {
        h = h.rotate_left(5) ^ (*x as u64) ^ (i as u64) << 32;
    }
    h
}

#[inline(never)]
fn both_ends(s: &[u32]) -> u64 {
    let mut h = 0u64;
    let mut it = s.iter();
    while let Some(a) = it.next() {
        h = h.wrapping_mul(131).wrapping_add(*a as u64);
        if let Some(b) = it.next_back() {
            h = h.wrapping_mul(137).wrapping_add(*b as u64);
        }
    }
    for x in s.iter().rev().skip(1) {
        h ^= h << 7 ^ *x as u64;
    }
    h
}

#[inline(never)]
fn zero_sized(s: &[()]) -> u64 {
    s.iter().count() as u64 * 3 + s.iter().rev().fold(0, |n, _| n + 1)
}

/// A byte-level state machine over a slice iterator (the tokenizer loop `match_tokens`).
#[inline(never)]
fn words(src: &[u8]) -> u64 {
    let (mut inside, mut comment, mut h) = (false, false, 0u64);
    for (i, &c) in src.iter().enumerate() {
        if comment {
            comment = c != b'\n';
        } else if c == b'#' {
            comment = true;
            inside = false;
        } else if c.is_ascii_alphabetic() != inside {
            inside = !inside;
            h = h.rotate_left(7) ^ i as u64;
        }
    }
    h ^ comment as u64
}

#[test]
fn nonnull_pointers() {
    static BYTE: u8 = 9;
    let (x, y) = (7u64, 9u8);
    let mixed = Mixed { raw: std::ptr::null(), reference: &BYTE, maybe: None, count: 0, call: five, maybe_call: None };
    let word = Word { bits: 0 };
    let uninit = MaybeUninit::<(&'static u8, usize)>::zeroed();
    let slot = 0usize;
    let full = &BYTE as *const u8 as usize;
    let u16s: Vec<u16> = (0..257u32).map(|i| (i * 40503) as u16).collect();
    let u32s: Vec<u32> = (0..129u32).map(|i| i.wrapping_mul(0x9e37_79b9)).collect();
    let text = b"fn main # comment words\n let x1 = y;# more\n";
    let empty: Vec<u16> = Vec::new();
    let mut h = 0u64;
    for round in 0..100_000usize {
        let p = black_box(&y) as *const u8;
        let wrap = 0usize.wrapping_sub(p as usize);
        assert!(integer_wraps_to_zero(black_box(&x)), "a usize add reaching 0");
        assert_eq!(pointer_wraps_to_null(black_box(&y)), 31, "wrapping pointer offsets reaching null");
        assert_eq!(null_stays_null(), 7, "an offset of 0 from null");
        let f = black_box([false, false, false]);
        assert_eq!(one_arm_in_bounds(p, black_box(wrap), &f), (6 * 31 + 6) * 31 + 6, "wrapping arm of a loop with an in-bounds arm");
        assert!(either_offset(p, black_box(wrap), black_box(false)), "wrapping arm of a select with an in-bounds arm");
        assert!(!either_offset(p, black_box(0), black_box(true)), "in-bounds arm");
        assert_eq!(either_read(black_box(&slot), &f), (6 * 31 + 6) * 31 + 6, "raw read of a zero word next to a typed read");
        assert_eq!(either_read(black_box(&full), &black_box([true])), 9, "typed read");
        assert_eq!(nullable_fields(black_box(&mixed), black_box(&word), black_box(&uninit)), 63 + 9 * 64 + 500000, "nullable fields next to non-null ones");
        let n = round % 258;
        h = h.rotate_left(3) ^ forward(&u16s[..n]) ^ forward(&u16s[n..]) ^ forward(black_box(&empty));
        h = h.rotate_left(3) ^ both_ends(&u32s[..n % 130]);
        h = h.rotate_left(3) ^ zero_sized(black_box(&[(); 5][..n % 6]));
        h = h.rotate_left(3) ^ words(&text[..n % (text.len() + 1)]) ^ words(&text[n % 3..n % 3 + 1]);
    }
    println!("| nonnull_pointers {h:016x}");
    // optimized rustc's result
    assert_eq!(h, 0xc4bb_dfeb_6da3_37a3);
}

#[repr(C)]
struct Fields { prefix: u32, field: [u32; 4] }

#[inline(never)]
fn chunk_heads(block: &[u8]) -> u32 {
    let mut sum = 0;
    for chunk in block.chunks_exact(4) { sum += chunk[0] as u32; }
    sum
}

#[inline(never)]
fn increment_field(s: &mut Fields) {
    for word in (&mut s.field).iter_mut() { *word = word.wrapping_add(1); }
}

#[inline(never)]
fn raw_field_nonzero(s: &Fields) -> bool {
    // The fold already knows the base is non-null. Only the kind of projection
    // distinguishes this from the safe field reference in increment_field.
    let p = s as *const Fields;
    unsafe { (&raw const (*p).field as usize) != 0 }
}

#[test]
fn chunks_and_field_projections() {
    let mut s = Fields { prefix: 77, field: [0, 1, 4, u32::MAX] };
    let bytes = [2, 0, 0, 0, 5, 0, 0, 0, 8];
    for n in 0..=bytes.len() {
        assert_eq!(chunk_heads(&bytes[..n]), [0, 2, 7][n / 4]);
    }
    increment_field(&mut s);
    assert_eq!((s.prefix, s.field), (77, [1, 2, 5, 0]));
    assert!(raw_field_nonzero(&s));
}
