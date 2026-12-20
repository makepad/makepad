//! ETC2 colour and EAC channel blocks, written from the Khronos Data Format
//! Specification 1.3, chapters 21 and 22. Texels are in row order.

use makepad_texcomp::etc;

/// Table 128: paint colour distances of the T and H modes.
const DISTANCE: [i32; 8] = [3, 6, 11, 16, 23, 32, 41, 64];
/// Tables 126 and 129: the larger modifier of each differential codeword.
const LARGE: [i32; 8] = [8, 17, 29, 42, 60, 80, 106, 183];

fn clamp(v: i32) -> u8 { v.clamp(0, 255) as u8 }
fn bits(v: u64, low: u32, count: u32) -> i32 { ((v >> low) & ((1 << count) - 1)) as i32 }
/// The two-bit selector of texel `i`; blocks store their texels by columns.
fn selector(v: u64, i: usize) -> usize {
    let p = (i % 4) * 4 + i / 4;
    (bits(v, 16 + p as u32, 1) << 1 | bits(v, p as u32, 1)) as usize
}

/// Decodes a colour block. With `punchthrough`, the differential bit instead says
/// whether the block is fully opaque.
pub(crate) fn color(block: &[u8; 8], punchthrough: bool) -> [[u8; 4]; 16] {
    let v = u64::from_be_bytes(*block);
    let opaque = !punchthrough || bits(v, 33, 1) == 1;
    if punchthrough || bits(v, 33, 1) == 1 {
        let overflows = |low| {
            let delta = bits(v, low, 3);
            !(0..32).contains(&(bits(v, low + 3, 5) + if delta > 3 { delta - 8 } else { delta }))
        };
        if overflows(56) {
            let a = [bits(v, 59, 2) << 2 | bits(v, 56, 2), bits(v, 52, 4), bits(v, 48, 4)].map(|c| c * 17);
            let b = [bits(v, 44, 4), bits(v, 40, 4), bits(v, 36, 4)].map(|c| c * 17);
            let d = DISTANCE[(bits(v, 34, 2) << 1 | bits(v, 32, 1)) as usize];
            return paint(v, [a, b.map(|c| c + d), b, b.map(|c| c - d)], opaque);
        }
        if overflows(48) {
            let a = [bits(v, 59, 4), bits(v, 56, 3) << 1 | bits(v, 52, 1), bits(v, 51, 1) << 3 | bits(v, 47, 3)];
            let b = [bits(v, 43, 4), bits(v, 39, 4), bits(v, 35, 4)];
            let d = DISTANCE[(bits(v, 34, 1) << 2 | bits(v, 32, 1) << 1) as usize | usize::from(a >= b)];
            let (a, b) = (a.map(|c| c * 17), b.map(|c| c * 17));
            return paint(v, [a.map(|c| c + d), a.map(|c| c - d), b.map(|c| c + d), b.map(|c| c - d)], opaque);
        }
        if overflows(40) {
            let six = |c: i32| c << 2 | c >> 4;
            let seven = |c: i32| c << 1 | c >> 6;
            let o = [six(bits(v, 57, 6)), seven(bits(v, 56, 1) << 6 | bits(v, 49, 6)),
                six(bits(v, 48, 1) << 5 | bits(v, 43, 2) << 3 | bits(v, 39, 3))];
            let h = [six(bits(v, 34, 5) << 1 | bits(v, 32, 1)), seven(bits(v, 25, 7)), six(bits(v, 19, 6))];
            let w = [six(bits(v, 13, 6)), seven(bits(v, 6, 7)), six(bits(v, 0, 6))];
            return std::array::from_fn(|i| {
                let (x, y) = ((i % 4) as i32, (i / 4) as i32);
                let c = |c: usize| clamp((x * (h[c] - o[c]) + y * (w[c] - o[c]) + 4 * o[c] + 2) >> 2);
                [c(0), c(1), c(2), 255]
            });
        }
    }
    if opaque {
        // No component overflows, so this is one of the two modes ETC1 defined.
        return etc::decode_color(block).unwrap_or([[0; 3]; 16]).map(|[r, g, b]| [r, g, b, 255]);
    }
    let flip = bits(v, 32, 1) == 1;
    std::array::from_fn(|i| {
        let second = if flip { i / 4 >= 2 } else { i % 4 >= 2 };
        let large = LARGE[bits(v, if second { 34 } else { 37 }, 3) as usize];
        let modifier = match selector(v, i) { 0 => 0, 1 => large, 2 => return [0; 4], _ => -large };
        let c = |low| {
            let delta = bits(v, low, 3);
            let c = bits(v, low + 3, 5) + if !second { 0 } else if delta > 3 { delta - 8 } else { delta };
            clamp((c << 3 | c >> 2) + modifier)
        };
        [c(56), c(48), c(40), 255]
    })
}

fn paint(v: u64, colors: [[i32; 3]; 4], opaque: bool) -> [[u8; 4]; 16] {
    std::array::from_fn(|i| {
        let s = selector(v, i);
        if !opaque && s == 2 { return [0; 4]; }
        let [r, g, b] = colors[s].map(clamp);
        [r, g, b, 255]
    })
}

/// Decodes an eleven-bit channel as half floats.
pub(crate) fn channel(block: &[u8; 8], signed: bool) -> [u16; 16] {
    let v = u64::from_be_bytes(*block);
    let multiplier = bits(v, 52, 4);
    // Around a mid-range base, a unit multiplier leaves each texel's modifier unclamped.
    let unit = 128 << 56 | 1 << 52 | v & 0xf_ffff_ffff_ffff;
    let modifiers = etc::decode_alpha(&unit.to_be_bytes());
    let scale = if multiplier == 0 { 1 } else { multiplier * 8 };
    std::array::from_fn(|i| {
        let modifier = (i32::from(modifiers[i]) - 128) * scale;
        if signed {
            let base = i32::from(block[0] as i8).max(-127) * 8;
            ratio_to_half((base + modifier).clamp(-1023, 1023), 1023)
        } else {
            ratio_to_half((bits(v, 56, 8) * 8 + 4 + modifier).clamp(0, 2047), 2047)
        }
    })
}

/// `n / d` as the nearest half float, where `|n| <= d < 2048`.
fn ratio_to_half(n: i32, d: i32) -> u16 {
    let sign = if n < 0 { 0x8000 } else { 0 };
    let n = n.unsigned_abs();
    if n == 0 { return sign; }
    // Scale the quotient into [1024, 2048), the integer range of a half's significand.
    // The smallest quotient, 1/2047, is still a normal number.
    let (d, mut exponent) = (d as u32, 25);
    let mut scaled = n << 10;
    while scaled < d << 10 { scaled <<= 1; exponent -= 1; }
    sign | ((exponent - 10) << 10) + ((2 * scaled + d) / (2 * d)) as u16 - 1024
}
