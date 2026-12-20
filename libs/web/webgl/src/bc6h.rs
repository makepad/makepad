//! BC6H blocks, written from the Khronos Data Format Specification 1.3, chapter 20.
//! Texels are three half floats in row order.

use makepad_texcomp::bc7_tables::{ANCHOR2, P2};

/// One endpoint component: colour channel, then endpoint (w, x, y or z).
type Field = (usize, usize);
const RW: Field = (0, 0); const RX: Field = (0, 1); const RY: Field = (0, 2); const RZ: Field = (0, 3);
const GW: Field = (1, 0); const GX: Field = (1, 1); const GY: Field = (1, 2); const GZ: Field = (1, 3);
const BW: Field = (2, 0); const BX: Field = (2, 1); const BY: Field = (2, 2); const BZ: Field = (2, 3);

struct Mode {
    /// The endpoints after the first are differences from it.
    transformed: bool,
    endpoint_bits: u32,
    delta_bits: [u32; 3],
    /// Component bits in stream order: first bit, last bit. A run may descend.
    layout: &'static [(Field, u32, u32)],
}

const fn mode(transformed: bool, endpoint_bits: u32, delta_bits: [u32; 3], layout: &'static [(Field, u32, u32)]) -> Mode {
    Mode { transformed, endpoint_bits, delta_bits, layout }
}

/// Table 120, with the five-bit modes ordered by their upper three bits. The first ten
/// hold two regions.
const MODES: [Mode; 14] = [
    mode(true, 10, [5, 5, 5], &[(GY,4,4), (BY,4,4), (BZ,4,4), (RW,0,9), (GW,0,9), (BW,0,9), (RX,0,4), (GZ,4,4), (GY,0,3),
        (GX,0,4), (BZ,0,0), (GZ,0,3), (BX,0,4), (BZ,1,1), (BY,0,3), (RY,0,4), (BZ,2,2), (RZ,0,4), (BZ,3,3)]),
    mode(true, 7, [6, 6, 6], &[(GY,5,5), (GZ,4,5), (RW,0,6), (BZ,0,1), (BY,4,4), (GW,0,6), (BY,5,5), (BZ,2,2), (GY,4,4),
        (BW,0,6), (BZ,3,3), (BZ,5,5), (BZ,4,4), (RX,0,5), (GY,0,3), (GX,0,5), (GZ,0,3), (BX,0,5), (BY,0,3), (RY,0,5), (RZ,0,5)]),
    mode(true, 11, [5, 4, 4], &[(RW,0,9), (GW,0,9), (BW,0,9), (RX,0,4), (RW,10,10), (GY,0,3), (GX,0,3), (GW,10,10), (BZ,0,0),
        (GZ,0,3), (BX,0,3), (BW,10,10), (BZ,1,1), (BY,0,3), (RY,0,4), (BZ,2,2), (RZ,0,4), (BZ,3,3)]),
    mode(true, 11, [4, 5, 4], &[(RW,0,9), (GW,0,9), (BW,0,9), (RX,0,3), (RW,10,10), (GZ,4,4), (GY,0,3), (GX,0,4), (GW,10,10),
        (GZ,0,3), (BX,0,3), (BW,10,10), (BZ,1,1), (BY,0,3), (RY,0,3), (BZ,0,0), (BZ,2,2), (RZ,0,3), (GY,4,4), (BZ,3,3)]),
    mode(true, 11, [4, 4, 5], &[(RW,0,9), (GW,0,9), (BW,0,9), (RX,0,3), (RW,10,10), (BY,4,4), (GY,0,3), (GX,0,3), (GW,10,10),
        (BZ,0,0), (GZ,0,3), (BX,0,4), (BW,10,10), (BY,0,3), (RY,0,3), (BZ,1,2), (RZ,0,3), (BZ,4,4), (BZ,3,3)]),
    mode(true, 9, [5, 5, 5], &[(RW,0,8), (BY,4,4), (GW,0,8), (GY,4,4), (BW,0,8), (BZ,4,4), (RX,0,4), (GZ,4,4), (GY,0,3),
        (GX,0,4), (BZ,0,0), (GZ,0,3), (BX,0,4), (BZ,1,1), (BY,0,3), (RY,0,4), (BZ,2,2), (RZ,0,4), (BZ,3,3)]),
    mode(true, 8, [6, 5, 5], &[(RW,0,7), (GZ,4,4), (BY,4,4), (GW,0,7), (BZ,2,2), (GY,4,4), (BW,0,7), (BZ,3,4), (RX,0,5),
        (GY,0,3), (GX,0,4), (BZ,0,0), (GZ,0,3), (BX,0,4), (BZ,1,1), (BY,0,3), (RY,0,5), (RZ,0,5)]),
    mode(true, 8, [5, 6, 5], &[(RW,0,7), (BZ,0,0), (BY,4,4), (GW,0,7), (GY,5,5), (GY,4,4), (BW,0,7), (GZ,5,5), (BZ,4,4),
        (RX,0,4), (GZ,4,4), (GY,0,3), (GX,0,5), (GZ,0,3), (BX,0,4), (BZ,1,1), (BY,0,3), (RY,0,4), (BZ,2,2), (RZ,0,4), (BZ,3,3)]),
    mode(true, 8, [5, 5, 6], &[(RW,0,7), (BZ,1,1), (BY,4,4), (GW,0,7), (BY,5,5), (GY,4,4), (BW,0,7), (BZ,5,5), (BZ,4,4),
        (RX,0,4), (GZ,4,4), (GY,0,3), (GX,0,4), (BZ,0,0), (GZ,0,3), (BX,0,5), (BY,0,3), (RY,0,4), (BZ,2,2), (RZ,0,4), (BZ,3,3)]),
    mode(false, 6, [6, 6, 6], &[(RW,0,5), (GZ,4,4), (BZ,0,1), (BY,4,4), (GW,0,5), (GY,5,5), (BY,5,5), (BZ,2,2), (GY,4,4),
        (BW,0,5), (GZ,5,5), (BZ,3,3), (BZ,5,5), (BZ,4,4), (RX,0,5), (GY,0,3), (GX,0,5), (GZ,0,3), (BX,0,5), (BY,0,3), (RY,0,5), (RZ,0,5)]),
    mode(false, 10, [10, 10, 10], &[(RW,0,9), (GW,0,9), (BW,0,9), (RX,0,9), (GX,0,9), (BX,0,9)]),
    mode(true, 11, [9, 9, 9], &[(RW,0,9), (GW,0,9), (BW,0,9), (RX,0,8), (RW,10,10), (GX,0,8), (GW,10,10), (BX,0,8), (BW,10,10)]),
    mode(true, 12, [8, 8, 8], &[(RW,0,9), (GW,0,9), (BW,0,9), (RX,0,7), (RW,11,10), (GX,0,7), (GW,11,10), (BX,0,7), (BW,11,10)]),
    mode(true, 16, [4, 4, 4], &[(RW,0,9), (GW,0,9), (BW,0,9), (RX,0,3), (RW,15,10), (GX,0,3), (GW,15,10), (BX,0,3), (BW,15,10)]),
];

const WEIGHTS3: [i32; 8] = [0, 9, 18, 27, 37, 46, 55, 64];
const WEIGHTS4: [i32; 16] = [0, 4, 9, 13, 17, 21, 26, 30, 34, 38, 43, 47, 51, 55, 60, 64];

fn sign_extend(v: i32, bits: u32) -> i32 { v << (32 - bits) >> (32 - bits) }

fn unquantize(v: i32, bits: u32, signed: bool) -> i32 {
    // A signed component spends one bit on its sign and reaches half the range.
    let (bits, limit) = if signed { (bits - 1, 0x7fff) } else { (bits, 0xffff) };
    if bits >= 15 { return v; }
    let magnitude = match v.abs() {
        0 => 0,
        m if m >= (1 << bits) - 1 => limit,
        m if signed => ((m << 15) + 0x4000) >> bits,
        m => ((m << 16) + 0x8000) >> bits,
    };
    magnitude * v.signum()
}

/// Decodes one block. The reserved modes are black.
pub(crate) fn decode(block: &[u8; 16], signed: bool) -> [[u16; 3]; 16] {
    let v = u128::from_le_bytes(*block);
    let mut pos = if v & 2 == 0 { 2 } else { 5 };
    let index = match v as usize & 31 {
        m if m & 2 == 0 => m & 1,
        m if m & 1 == 0 => 2 + (m >> 2),
        m if m < 16 => 10 + (m >> 2),
        _ => return [[0; 3]; 16],
    };
    let mode = &MODES[index];
    let mut read = |count: u32| {
        let bits = (v >> pos) as i32 & ((1 << count) - 1);
        pos += count;
        bits
    };
    let mut endpoints = [[0i32; 4]; 3];
    for &((channel, endpoint), first, last) in mode.layout {
        let mut bit = first;
        loop {
            endpoints[channel][endpoint] |= read(1) << bit;
            if bit == last { break; }
            if first < last { bit += 1 } else { bit -= 1 }
        }
    }
    let two = index < 10;
    let partition = if two { read(5) as usize } else { 0 };
    for (channel, values) in endpoints.iter_mut().enumerate() {
        let bits = mode.endpoint_bits;
        if signed { values[0] = sign_extend(values[0], bits); }
        for i in 1..4 {
            if mode.transformed {
                values[i] = (values[0] + sign_extend(values[i], mode.delta_bits[channel])) & ((1 << bits) - 1);
            }
            if signed { values[i] = sign_extend(values[i], bits); }
        }
        *values = values.map(|v| unquantize(v, bits, signed));
    }
    std::array::from_fn(|i| {
        let region = if two { P2[partition][i] as usize } else { 0 };
        let anchor = i == 0 || two && i == ANCHOR2[partition] as usize;
        let bits = if two { 3 } else { 4 } - u32::from(anchor);
        let selector = read(bits) as usize;
        let weight = if two { WEIGHTS3[selector] } else { WEIGHTS4[selector] };
        std::array::from_fn(|channel| {
            let [a, b] = [endpoints[channel][region * 2], endpoints[channel][region * 2 + 1]];
            let c = (a * (64 - weight) + b * weight + 32) >> 6;
            // The top of the range lands on the largest finite half.
            if !signed { (c * 31 >> 6) as u16 }
            else if c < 0 { 0x8000 | (-c * 31 >> 5) as u16 }
            else { (c * 31 >> 5) as u16 }
        })
    })
}
