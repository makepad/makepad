use crate::{Result, Val, ValType, V128};
use ValType::{F32, F64, I32, I64, V128 as V};

/// Relaxed SIMD takes one fixed, spec-permitted result. Where that result is an existing
/// instruction's, the opcode maps to it; madd, nmadd and the two dot products remain.
pub(crate) fn deterministic(op: u16) -> Option<u16> {
    Some(match op {
        0..=0xff | 0x105..=0x108 | 0x112 | 0x113 => op,
        0x100 => 14,                       // relaxed_swizzle: swizzle, out-of-range lanes are 0
        0x101 => 0xf8, 0x102 => 0xf9,      // relaxed_trunc_f32x4: trunc_sat
        0x103 => 0xfc, 0x104 => 0xfd,      // relaxed_trunc_f64x2_zero: trunc_sat_zero
        0x109..=0x10c => 0x52,             // relaxed_laneselect: bitselect
        0x10d => 0xe8, 0x10e => 0xe9,      // f32x4.relaxed_min/max: min/max
        0x10f => 0xf4, 0x110 => 0xf5,      // f64x2.relaxed_min/max: min/max
        0x111 => 0x82,                     // relaxed_q15mulr_s: q15mulr_sat_s
        _ => return None,
    })
}

pub fn alignment(op: u16) -> Option<u32> {
    Some(match op {
        0 | 11 => 4, 1..=6 | 10 | 0x5d => 3, 7..=9 => (op - 7) as u32,
        0x54..=0x5b => ((op - 0x54) % 4) as u32, 0x5c => 2, _ => return None,
    })
}
pub fn lane_count(op: u16) -> Option<u8> {
    Some(match op {
        21..=23 => 16, 24..=26 => 8, 27..=28 | 31..=32 => 4, 29..=30 | 33..=34 => 2,
        0x54..=0x5b => 16 >> ((op - 0x54) % 4), _ => return None,
    })
}
pub fn signature(op: u16) -> Option<(&'static [ValType], &'static [ValType])> {
    signature_for(op, false)
}
pub(crate) fn signature_for(op: u16, wide: bool) -> Option<(&'static [ValType], &'static [ValType])> {
    Some(match op {
        0..=10 | 0x5c..=0x5d if wide => (&[I64], &[V]),
        11 | 0x58..=0x5b if wide => (&[I64, V], &[]),
        0x54..=0x57 if wide => (&[I64, V], &[V]),
        0x105..=0x108 | 0x113 => (&[V, V, V], &[V]), 0x112 => (&[V, V], &[V]), 0x100.. => return None,
        0x9a | 0xa2 | 0xa5..=0xa6 | 0xaf..=0xb0 | 0xb2..=0xb4 | 0xbb |
        0xc2 | 0xc5..=0xc6 | 0xcf..=0xd0 | 0xd2..=0xd4 | 0xe2 | 0xee => return None,
        0..=10 | 15..=17 | 0x5c..=0x5d => (&[I32], &[V]),
        11 | 0x58..=0x5b => (&[I32, V], &[]),
        12 => (&[], &[V]), 18 => (&[I64], &[V]), 19 => (&[F32], &[V]), 20 => (&[F64], &[V]),
        21 | 22 | 24 | 25 | 27 | 0x53 | 0x63 | 0x64 | 0x83 | 0x84 | 0xa3 | 0xa4 | 0xc3 | 0xc4 => (&[V], &[I32]),
        23 | 26 | 28 | 0x6b..=0x6d | 0x8b..=0x8d | 0xab..=0xad | 0xcb..=0xcd => (&[V, I32], &[V]),
        29 => (&[V], &[I64]), 30 => (&[V, I64], &[V]), 31 => (&[V], &[F32]), 32 => (&[V, F32], &[V]),
        33 => (&[V], &[F64]), 34 => (&[V, F64], &[V]), 0x52 => (&[V, V, V], &[V]),
        0x54..=0x57 => (&[I32, V], &[V]),
        0x4d | 0x5e..=0x62 | 0x67..=0x6a | 0x74..=0x75 | 0x7a | 0x7c..=0x81 |
        0x87..=0x8a | 0x94 | 0xa0..=0xa1 | 0xa7..=0xaa | 0xc0..=0xc1 | 0xc7..=0xca |
        0xe0..=0xe1 | 0xe3 | 0xec..=0xed | 0xef | 0xf8..=0xff => (&[V], &[V]),
        _ => (&[V, V], &[V]),
    })
}

fn word(v: &V128, lane: usize, width: usize) -> u64 {
    let i = lane * width;
    match width {
        1 => v[i] as u64, 2 => u16::from_le_bytes(v[i..i+2].try_into().unwrap()) as u64,
        4 => u32::from_le_bytes(v[i..i+4].try_into().unwrap()) as u64,
        _ => u64::from_le_bytes(v[i..i+8].try_into().unwrap()),
    }
}
fn lanes(width: usize, mut f: impl FnMut(usize) -> u64) -> V128 {
    let mut out = [0;16];
    for (i, dst) in out.chunks_exact_mut(width).enumerate() { dst.copy_from_slice(&f(i).to_le_bytes()[..width]); }
    out
}
fn signed(x: u64, width: usize) -> i64 {
    let shift = 64 - width * 8;
    ((x << shift) as i64) >> shift
}
fn clamp_signed(n: i64, width: usize) -> u64 {
    let top = 1i64 << (width * 8 - 1);
    n.clamp(-top, top - 1) as u64
}
fn mask(width: usize) -> u64 { u64::MAX >> (64 - width * 8) }
fn flag(value: bool) -> u64 { 0u64.wrapping_sub(value as u64) }
fn vector(v: Val) -> V128 { if let Val::V128(v) = v { v } else { unreachable!() } }
fn bits(v: Val) -> u64 {
    match v { Val::I32(x) => x as u32 as u64, Val::I64(x) => x as u64,
        Val::F32(x) => x.to_bits() as u64, Val::F64(x) => x.to_bits(), _ => unreachable!() }
}

pub(crate) fn execute(op: u16, offset: u64, lane: u8, imm: &V128, args: &[Val], mem: &mut [u8]) -> Result<Option<Val>> {
    if let Some(align) = alignment(op) {
        let size = 1 << align;
        let r = crate::exec::address(bits(args[0]), offset, size, mem.len())?;
        let mut v = if args.len() > 1 { vector(args[1]) } else { [0;16] };
        let at = usize::from(lane) * size;
        if op == 11 || (0x58..=0x5b).contains(&op) { mem[r].copy_from_slice(&v[at..at+size]); return Ok(None); }
        v[at..at+size].copy_from_slice(&mem[r]);
        let out = match op {
            1..=6 => {
                let w = 1 << ((op - 1) / 2);
                lanes(w * 2, |i| { let n = word(&v,i,w); if op % 2 == 1 { signed(n,w) as u64 } else { n } })
            }
            7..=10 => lanes(size, |_| word(&v, 0, size)),
            _ => v,
        };
        return Ok(Some(Val::V128(out)));
    }
    let lane = usize::from(lane);
    let scalar = match op {
        12 => Val::V128(*imm),
        15..=20 => Val::V128(lanes([1,2,4,8,4,8][(op-15) as usize], |_| bits(args[0]))),
        21..=34 => {
            let width = 16 / lane_count(op).unwrap() as usize;
            let mut v = vector(args[0]);
            let n = word(&v,lane,width);
            match op {
                21 | 24 => Val::I32(signed(n,width) as i32), 22 | 25 | 27 => Val::I32(n as i32),
                29 => Val::I64(n as i64), 31 => Val::F32(f32::from_bits(n as u32)), 33 => Val::F64(f64::from_bits(n)),
                _ => { v[lane*width..(lane+1)*width].copy_from_slice(&bits(args[1]).to_le_bytes()[..width]); Val::V128(v) }
            }
        }
        _ => {
            let a = vector(args[0]);
            let b = args.get(1).and_then(|v| if let Val::V128(b) = *v { Some(b) } else { None }).unwrap_or([0;16]);
            match op {
                0x53 => Val::I32(i32::from(a != [0;16])),
                0x63 | 0x83 | 0xa3 | 0xc3 => {
                    let w = 1 << ((op - 0x63)/32);
                    Val::I32(i32::from((0..16/w).all(|i| word(&a,i,w) != 0)))
                }
                0x64 | 0x84 | 0xa4 | 0xc4 => {
                    let w = 1 << ((op - 0x64)/32);
                    Val::I32((0..16/w).fold(0, |m,i| m | (i32::from(signed(word(&a,i,w),w)<0) << i)))
                }
                0x52 => {
                    let c = vector(args[2]);
                    Val::V128(std::array::from_fn(|i| (a[i] & c[i]) | (b[i] & !c[i])))
                }
                0x105..=0x108 | 0x113 => Val::V128(relaxed_ternary(op, &a, &b, &vector(args[2]))),
                0x6b..=0x6d | 0x8b..=0x8d | 0xab..=0xad | 0xcb..=0xcd => {
                    let w = 1 << ((op - 0x6b)/32);
                    let n = (bits(args[1]) as u32) % (8*w as u32);
                    Val::V128(lanes(w, |i| {
                        let x = word(&a,i,w);
                        match op & 15 { 11 => x << n, 12 => (signed(x,w) >> n) as u64, _ => x >> n }
                    }))
                }
                _ => Val::V128(arithmetic(op,&a,&b,imm)),
            }
        }
    };
    Ok(Some(scalar))
}

pub(crate) fn arithmetic(op: u16, a: &V128, b: &V128, imm: &V128) -> V128 {
    match op {
        0x112 => relaxed_dot(a, b),
        13 => std::array::from_fn(|i| { let n=imm[i] as usize; if n<16 {a[n]} else {b[n-16]} }),
        14 => std::array::from_fn(|i| a.get(b[i] as usize).copied().unwrap_or(0)),
        0x23..=0x40 | 0xd6..=0xdb => {
            let (w, rel) = if op>=0xd6 { (8,[0,1,2,4,6,8][(op-0xd6) as usize]) }
                else { (1 << ((op-0x23)/10),(op-0x23)%10) };
            lanes(w, |i| {
                let (x,y) = (word(a,i,w),word(b,i,w)); let (s,t) = (signed(x,w),signed(y,w));
                flag(match rel { 0=>x==y, 1=>x!=y, 2=>s<t, 3=>x<y, 4=>s>t, 5=>x>y, 6=>s<=t, 7=>x<=y, 8=>s>=t, _=>x>=y })
            })
        }
        0x4d..=0x51 => std::array::from_fn(|i| match op {
            0x4d=>!a[i], 0x4e=>a[i]&b[i], 0x4f=>a[i]&!b[i], 0x50=>a[i]|b[i], _=>a[i]^b[i],
        }),
        0x65 | 0x66 | 0x85 | 0x86 => {
            let w = if op < 0x80 {1} else {2};
            let half = 8/w;
            lanes(w, |i| {
                let n = signed(word(if i<half {a} else {b},i%half,2*w),2*w);
                if op & 1 == 1 { clamp_signed(n,w) } else { n.clamp(0,mask(w) as i64) as u64 }
            })
        }
        0x7c..=0x7f | 0x87..=0x8a | 0xa7..=0xaa | 0xc7..=0xca |
        0x9c..=0x9f | 0xbc..=0xbf | 0xdc..=0xdf => {
            let pair = op <= 0x7f;
            let mul = !pair && op & 31 >= 28;
            let w = if pair {1 << ((op-0x7c)/2)} else {1 << ((op-0x80)/32)};
            let base = if mul {op & !3} else { (op & 0xe0) + 7 };
            let variant = if pair {0} else {op-base};
            let high = variant & 1 != 0;
            let is_signed = if pair {op % 2 == 0} else {variant < 2};
            let ext = |v, i| { let x=word(v,i,w); if is_signed {signed(x,w) as u64} else {x} };
            lanes(2*w, |i| {
                if pair { ext(a,2*i).wrapping_add(ext(a,2*i+1)) } else {
                    let n = i + if high {8/w} else {0};
                    if mul {ext(a,n).wrapping_mul(ext(b,n))} else {ext(a,n)}
                }
            })
        }
        // Fixed-width chunks let the native compiler vectorize the lane operations.
        0x6e => lanes(1, |i| word(a,i,1) + word(b,i,1)),
        0x8e => lanes(2, |i| word(a,i,2) + word(b,i,2)),
        0xae => lanes(4, |i| word(a,i,4) + word(b,i,4)),
        0xce => lanes(8, |i| word(a,i,8).wrapping_add(word(b,i,8))),
        0x82 => lanes(2, |i| {
            let prod = signed(word(a,i,2),2) * signed(word(b,i,2),2);
            clamp_signed((prod+0x4000)>>15,2)
        }),
        0xba => lanes(4, |i| {
            let product = |j| signed(word(a,j,2),2) * signed(word(b,j,2),2);
            (product(2*i) + product(2*i+1)) as u64
        }),
        0x41..=0x4c | 0x5e..=0x5f | 0x67..=0x6a | 0x74..=0x75 | 0x7a | 0x94 | 0xe0..=0xff => float_ops(op,a,b),
        _ => {
            let w = 1 << ((op-0x60)/32);
            lanes(w, |i| {
                let (x,y)=(word(a,i,w),word(b,i,w));
                let (s,t)=(signed(x,w),signed(y,w));
                match op & 31 {
                    0=>s.wrapping_abs() as u64, 1=>x.wrapping_neg(), 2=>x.count_ones() as u64,
                    15=>clamp_signed(s+t,w), 16=>(x+y).min(mask(w)),
                    17=>x.wrapping_sub(y), 18=>clamp_signed(s-t,w), 19=>x.saturating_sub(y),
                    21=>x.wrapping_mul(y), 22=>s.min(t) as u64, 23=>x.min(y), 24=>s.max(t) as u64,
                    25=>x.max(y), 27=>(x+y).div_ceil(2), _=>unreachable!(),
                }
            })
        }
    }
}

/// i16x8.relaxed_dot_i8x16_i7x16_s as signed * signed products with a wrapping pairwise add.
fn relaxed_dot(a: &V128, b: &V128) -> V128 {
    let product = |j: usize| i16::from(a[j] as i8) * i16::from(b[j] as i8);
    lanes(2, |i| product(2 * i).wrapping_add(product(2 * i + 1)) as u16 as u64)
}

/// Choose the fused, single-rounding result for relaxed madd/nmadd in both engines.
/// The i32x4 dot adds pairs of the i16x8 dot lanes and the accumulator.
fn relaxed_ternary(op: u16, a: &V128, b: &V128, c: &V128) -> V128 {
    match op {
        0x105 | 0x106 => lanes(4, |i| {
            let f = |v, i| f32::from_bits(word(v, i, 4) as u32);
            let x = if op == 0x105 { f(a, i) } else { -f(a, i) };
            let n = x.mul_add(f(b, i), f(c, i));
            u64::from((if n.is_nan() { f32::NAN } else { n }).to_bits())
        }),
        0x107 | 0x108 => lanes(8, |i| {
            let f = |v, i| f64::from_bits(word(v, i, 8));
            let x = if op == 0x107 { f(a, i) } else { -f(a, i) };
            let n = x.mul_add(f(b, i), f(c, i));
            (if n.is_nan() { f64::NAN } else { n }).to_bits()
        }),
        _ => {
            let dot = relaxed_dot(a, b);
            lanes(4, |i| {
                let pair = signed(word(&dot, 2 * i, 2), 2) + signed(word(&dot, 2 * i + 1, 2), 2);
                (pair as i32).wrapping_add(word(c, i, 4) as i32) as u32 as u64
            })
        }
    }
}

fn float_ops(op: u16, a: &V128, b: &V128) -> V128 {
    let f = |v,i| f32::from_bits(word(v,i,4) as u32);
    let d = |v,i| f64::from_bits(word(v,i,8));
    macro_rules! float {
        ($ty:ty,$get:ident,$w:literal,$rel:literal,$base:literal) => {{
            lanes($w, |i| {
                let (x,y) = ($get(a,i),$get(b,i));
                if ($rel..$rel+6).contains(&op) {
                    return flag(match op-$rel {0=>x==y,1=>x!=y,2=>x<y,3=>x>y,4=>x<=y,_=>x>=y});
                }
                let z = match op {
                    0x67 | 0x74 => x.ceil(), 0x68 | 0x75 => x.floor(), 0x69 | 0x7a => x.trunc(),
                    0x6a | 0x94 => x.round_ties_even(),
                    _ => match op-$base {
                        0 => return x.abs().to_bits() as u64, 1 => return (-x).to_bits() as u64,
                        3=>x.sqrt(), 4=>x+y, 5=>x-y, 6=>x*y, 7=>x/y,
                        8 | 9 if x.is_nan() || y.is_nan() => <$ty>::NAN,
                        8 if x==y => return (x.to_bits()|y.to_bits()) as u64,
                        9 if x==y => return (x.to_bits()&y.to_bits()) as u64,
                        8=>x.min(y), 9=>x.max(y),
                        10 => return (if y<x {y} else {x}).to_bits() as u64,
                        11 => return (if x<y {y} else {x}).to_bits() as u64, _=>unreachable!(),
                    }
                };
                (if z.is_nan() { <$ty>::NAN } else {z}).to_bits() as u64
            })
        }};
    }
    match op {
        0x5e => lanes(4, |i| {
            if i >= 2 { return 0; }
            let n = d(a, i) as f32;
            u64::from((if n.is_nan() { f32::NAN } else { n }).to_bits())
        }),
        0x5f => lanes(8, |i| {
            let n = f64::from(f(a, i));
            (if n.is_nan() { f64::NAN } else { n }).to_bits()
        }),
        0xf8 | 0xf9 => lanes(4, |i| if op==0xf8 {f(a,i) as i32 as u64} else {f(a,i) as u32 as u64}),
        0xfa | 0xfb => lanes(4, |i| {
            let x = word(a,i,4) as u32;
            (if op==0xfa {x as i32 as f32} else {x as f32}).to_bits() as u64
        }),
        0xfc | 0xfd => lanes(4, |i| if i>=2 {0} else if op==0xfc {d(a,i) as i32 as u64} else {d(a,i) as u32 as u64}),
        0xfe | 0xff => lanes(8, |i| {
            let x = word(a,i,4) as u32;
            (if op==0xfe {x as i32 as f64} else {x as f64}).to_bits()
        }),
        0x41..=0x46 | 0x67..=0x6a | 0xe0..=0xeb => float!(f32,f,4,0x41,0xe0),
        _ => float!(f64,d,8,0x47,0xec),
    }
}
