//! ASTC blocks in the LDR profile, written from the Khronos Data Format
//! Specification 1.3, chapter 23. Texels are in row order.

/// What a block the profile cannot decode yields.
const ERROR: [u8; 4] = [255, 0, 255, 255];

/// How one integer of a sequence is stored: plain bits under an optional trit or quint.
#[derive(Clone, Copy, PartialEq)]
enum Digit { Plain, Trit, Quint }
use Digit::*;

/// The quantization levels, from two values up to 256.
const RANGES: [(Digit, u32); 21] = [(Plain, 1), (Trit, 0), (Plain, 2), (Quint, 0), (Trit, 1), (Plain, 3), (Quint, 1), (Trit, 2),
    (Plain, 4), (Quint, 2), (Trit, 3), (Plain, 5), (Quint, 3), (Trit, 4), (Plain, 6), (Quint, 4), (Trit, 5), (Plain, 7), (Quint, 5),
    (Trit, 6), (Plain, 8)];

fn sequence_bits((digit, bits): (Digit, u32), count: u32) -> u32 {
    count * bits + match digit { Plain => 0, Trit => (8 * count).div_ceil(5), Quint => (7 * count).div_ceil(3) }
}

/// Reads integer `i` of a sequence as its digit and its plain bits. The bits past the
/// sequence are zero, which completes a short last group.
fn sequence_value(v: u128, (digit, bits): (Digit, u32), i: u32) -> (u32, u32) {
    let field = |at: u32, n: u32| v.checked_shr(at).unwrap_or(0) as u32 & ((1 << n) - 1);
    // Each group interleaves its members' plain bits with slices of the packed digits.
    let slices: &[u32] = match digit {
        Plain => return (0, field(i * bits, bits)),
        Trit => &[2, 2, 1, 2, 1],
        Quint => &[3, 2, 2],
    };
    let members = slices.len() as u32;
    let mut at = i / members * (members * bits + slices.iter().sum::<u32>());
    let (mut packed, mut shift, mut plain) = (0, 0, 0);
    for (member, &slice) in (0..).zip(slices) {
        if member == i % members { plain = field(at, bits); }
        packed |= field(at + bits, slice) << shift;
        at += bits + slice;
        shift += slice;
    }
    let member = (i % members) as usize;
    (if digit == Trit { trits(packed)[member] } else { quints(packed)[member] }, plain)
}

fn trits(t: u32) -> [u32; 5] {
    let bit = |v: u32, i: u32| v >> i & 1;
    let (c, t4, t3) = if t >> 2 & 7 == 7 { (t >> 5 << 2 | t & 3, 2, 2) }
        else if t >> 5 & 3 == 3 { (t & 31, 2, bit(t, 7)) }
        else { (t & 31, bit(t, 7), t >> 5 & 3) };
    let (t2, t1, t0) = if c & 3 == 3 { (2, bit(c, 4), bit(c, 3) << 1 | bit(c, 2) & !bit(c, 3)) }
        else if c >> 2 & 3 == 3 { (2, 2, c & 3) }
        else { (bit(c, 4), c >> 2 & 3, bit(c, 1) << 1 | bit(c, 0) & !bit(c, 1)) };
    [t0, t1, t2, t3, t4]
}

fn quints(q: u32) -> [u32; 3] {
    let bit = |i: u32| q >> i & 1;
    if q >> 1 & 3 == 3 && q >> 5 == 0 {
        let zero = bit(0);
        return [4, 4, zero << 2 | (bit(4) & !zero) << 1 | bit(3) & !zero];
    }
    let (q2, c) = if q >> 1 & 3 == 3 { (4, (q >> 3 & 3) << 3 | (!(q >> 5) & 3) << 1 | bit(0)) } else { (q >> 5, q & 31) };
    if c & 7 == 5 { [c >> 3, 4, q2] } else { [c & 7, c >> 3, q2] }
}

/// Repeats the low `bits` of `v` downward from the top of a `width`-bit number.
fn replicate(v: u32, bits: u32, width: u32) -> u32 {
    let mut out = 0;
    let mut at = width as i32 - bits as i32;
    while at > -(bits as i32) {
        out |= if at >= 0 { v << at } else { v >> -at };
        at -= bits as i32;
    }
    out
}

/// Maps a quantized weight to 0..=64.
fn weight(range: (Digit, u32), (digit, plain): (u32, u32)) -> u32 {
    let (b, c, d, e) = (plain >> 1 & 1, plain >> 2 & 1, digit, plain & 1);
    let v = match range {
        (Plain, bits) => replicate(plain, bits, 6),
        (Trit, 0) => return [0, 32, 64][d as usize],
        (Quint, 0) => return [0, 16, 32, 48, 64][d as usize],
        _ => {
            let (add, scale) = match range {
                (Trit, 1) => (0, 50),
                (Trit, 2) => (b * 0b1000101, 23),
                (Trit, _) => (c * 0b1000010 | b * 0b0100001, 11),
                (_, 1) => (0, 28),
                _ => (b * 0b1000010, 13),
            };
            let invert = e * 0x7f;
            let t = d * scale + add ^ invert;
            invert & 0x20 | t >> 2
        }
    };
    v + u32::from(v > 32)
}

/// Maps a quantized endpoint component to 0..=255.
fn component(range: (Digit, u32), (digit, plain): (u32, u32)) -> i32 {
    let (kind, bits) = range;
    if kind == Plain { return replicate(plain, bits, 8) as i32; }
    let high = plain >> 1;
    let (add, scale) = match range {
        (Trit, 1) => (0, 204),
        (Quint, 1) => (0, 113),
        (Trit, 2) => (high * 0b100010110, 93),
        (Quint, 2) => (high * 0b100001100, 54),
        (Trit, 3) => (high << 7 | high << 2 | high, 44),
        (Quint, 3) => (high << 7 | high << 1 | high >> 1, 26),
        (Trit, 4) => (high << 6 | high, 22),
        (Quint, 4) => (high << 6 | high >> 1, 13),
        (Trit, 5) => (high << 5 | high >> 2, 11),
        (Quint, 5) => (high << 5 | high >> 3, 6),
        _ => (high << 4 | high >> 4, 5),
    };
    let invert = (plain & 1) * 0x1ff;
    let t = digit * scale + add ^ invert;
    (invert & 0x80 | t >> 2) as i32
}

/// The weight grid of a block mode.
struct Grid { width: u32, height: u32, dual: bool, range: (Digit, u32) }

impl Grid {
    fn count(&self) -> u32 { self.width * self.height * if self.dual { 2 } else { 1 } }
}

fn grid(mode: u32) -> Option<Grid> {
    let (a, b) = (mode >> 5 & 3, mode >> 7 & 3);
    let (mut dual, mut high) = (mode >> 10 & 1 == 1, mode >> 9 & 1);
    let (range, width, height);
    if mode & 3 != 0 {
        range = (mode & 3) << 1 | mode >> 4 & 1;
        (width, height) = match mode >> 2 & 3 {
            0 => (b + 4, a + 2),
            1 => (b + 8, a + 2),
            2 => (a + 2, b + 8),
            _ if b < 2 => (a + 2, b + 6),
            _ => (b, a + 2),
        };
    } else {
        range = (mode >> 2 & 3) << 1 | mode >> 4 & 1;
        (width, height) = match (b, a) {
            (0, _) => (12, a + 2),
            (1, _) => (a + 2, 12),
            (2, _) => { let h = (mode >> 9 & 3) + 6; (dual, high) = (false, 0); (a + 6, h) }
            (_, 0) => (6, 10),
            (_, 1) => (10, 6),
            _ => return None,
        };
    }
    if range < 2 { return None; }
    let range = RANGES[(range - 2 + 6 * high) as usize];
    Some(Grid { width, height, dual, range })
}

/// Which of `count` subsets the texel belongs to.
fn partition(seed: u32, x: u32, y: u32, count: u32, small: bool) -> usize {
    if count == 1 { return 0; }
    let (x, y) = if small { (x << 1, y << 1) } else { (x, y) };
    let seed = seed + (count - 1) * 1024;
    let mut n = seed;
    n ^= n >> 15;
    n = n.wrapping_sub(n << 17);
    n = n.wrapping_add(n << 7);
    n = n.wrapping_add(n << 4);
    n ^= n >> 5;
    n = n.wrapping_add(n << 16);
    n ^= n >> 7;
    n ^= n >> 3;
    n ^= n << 6;
    n ^= n >> 17;
    let odd = if seed & 2 != 0 { 4 } else { 5 };
    let even = if count == 3 { 6 } else { 5 };
    let shifts = if seed & 1 != 0 { [odd, even] } else { [even, odd] };
    // The terms for the third dimension vanish in a flat block.
    let factor = |i: u32| { let f = n >> (4 * i) & 15; f * f >> shifts[i as usize & 1] };
    let term = |i: u32, offset: u32| factor(i) * x + factor(i + 1) * y + (n >> offset) & 63;
    let [a, b] = [term(0, 14), term(2, 10)];
    let c = if count > 2 { term(4, 6) } else { 0 };
    let d = if count > 3 { term(6, 2) } else { 0 };
    if a >= b && a >= c && a >= d { 0 } else if b >= c && b >= d { 1 } else if c >= d { 2 } else { 3 }
}

/// The two colours of an endpoint mode, or nothing for a high dynamic range one.
fn endpoints(mode: u32, v: &[i32]) -> Option<[[i32; 4]; 2]> {
    // Moves the top bit of an offset into its base.
    let transfer = |offset: i32, base: i32| {
        let o = offset >> 1 & 63;
        (if o & 32 != 0 { o - 64 } else { o }, base >> 1 | offset & 128)
    };
    let contract = |[r, g, b, a]: [i32; 4]| [(r + b) >> 1, (g + b) >> 1, b, a];
    let direct = |alpha: [i32; 2]| {
        let (a, b) = ([v[0], v[2], v[4], alpha[0]], [v[1], v[3], v[5], alpha[1]]);
        if v[1] + v[3] + v[5] >= v[0] + v[2] + v[4] { [a, b] } else { [contract(b), contract(a)] }
    };
    let offset = |alpha: (i32, i32)| {
        let [r, g, b] = [transfer(v[1], v[0]), transfer(v[3], v[2]), transfer(v[5], v[4])];
        let first = [r.1, g.1, b.1, alpha.1];
        let second = [r.1 + r.0, g.1 + g.0, b.1 + b.0, alpha.1 + alpha.0];
        if r.0 + g.0 + b.0 >= 0 { [first, second] } else { [contract(second), contract(first)] }
    };
    let scaled = |alpha: [i32; 2]| [
        [v[0] * v[3] >> 8, v[1] * v[3] >> 8, v[2] * v[3] >> 8, alpha[0]],
        [v[0], v[1], v[2], alpha[1]],
    ];
    let gray = |l: i32, a: i32| [l, l, l, a];
    let colors = match mode {
        0 => [gray(v[0], 255), gray(v[1], 255)],
        1 => {
            let low = v[0] >> 2 | v[1] & 0xc0;
            [gray(low, 255), gray(low + (v[1] & 0x3f), 255)]
        }
        4 => [gray(v[0], v[2]), gray(v[1], v[3])],
        5 => {
            let (l, a) = (transfer(v[1], v[0]), transfer(v[3], v[2]));
            [gray(l.1, a.1), gray(l.1 + l.0, a.1 + a.0)]
        }
        6 => scaled([255; 2]),
        8 => direct([255; 2]),
        9 => offset((0, 255)),
        10 => scaled([v[4], v[5]]),
        12 => direct([v[6], v[7]]),
        13 => offset(transfer(v[7], v[6])),
        _ => return None,
    };
    Some(colors.map(|c| c.map(|c| c.clamp(0, 255))))
}

/// The nearest byte to a 16-bit channel. The sRGB conversion takes its top byte instead.
fn narrow(c: u32, srgb: bool) -> u8 { if srgb { (c >> 8) as u8 } else { ((c + 128) / 257) as u8 } }

/// Decodes one block of `width` by `height` texels into the start of `out`.
pub(crate) fn decode(block: &[u8; 16], width: u32, height: u32, srgb: bool, out: &mut [[u8; 4]]) {
    let out = &mut out[..(width * height) as usize];
    if try_decode(block, width, height, srgb, out).is_none() { out.fill(ERROR); }
}

fn try_decode(block: &[u8; 16], width: u32, height: u32, srgb: bool, out: &mut [[u8; 4]]) -> Option<()> {
    let v = u128::from_le_bytes(*block);
    let field = |at: u32, n: u32| (v >> at) as u32 & ((1 << n) - 1);
    if field(0, 9) == 0x1fc {
        // One colour over an extent, which is either absent or not empty.
        let extent = [field(12, 13), field(25, 13), field(38, 13), field(51, 13)];
        let valid = extent == [0x1fff; 4] || extent[0] < extent[1] && extent[2] < extent[3];
        if field(9, 1) == 1 || field(10, 2) != 3 || !valid { return None; }
        out.fill(std::array::from_fn(|c| narrow(field(64 + 16 * c as u32, 16), srgb)));
        return Some(());
    }
    let grid = grid(field(0, 11))?;
    let weight_bits = sequence_bits(grid.range, grid.count());
    if grid.width > width || grid.height > height || grid.count() > 64 || !(24..=96).contains(&weight_bits) { return None; }
    let count = field(11, 2) + 1;
    if count == 4 && grid.dual { return None; }

    // Fields grow down from the weights: extra mode bits, then the second plane's channel.
    let mut top = 128 - weight_bits;
    let mut modes = [0; 4];
    let colors_at;
    if count == 1 {
        modes[0] = field(13, 4);
        colors_at = 17;
    } else {
        colors_at = 29;
        let shared = field(23, 6);
        if shared & 3 == 0 {
            modes = [shared >> 2; 4];
        } else {
            let extra = 3 * count - 4;
            top -= extra;
            let all = shared >> 2 | field(top, extra) << 4;
            for i in 0..count {
                modes[i as usize] = ((shared & 3) - 1 + (all >> i & 1)) << 2 | all >> (count + 2 * i) & 3;
            }
        }
    }
    let mut second_plane = usize::MAX;
    if grid.dual {
        top -= 2;
        second_plane = field(top, 2) as usize;
    }

    let values = modes[..count as usize].iter().map(|m| (m >> 2) * 2 + 2).sum::<u32>();
    if values > 18 { return None; }
    let available = top.checked_sub(colors_at)?;
    // Endpoints take the finest range that fits, and need at least six levels.
    let range = *RANGES[4..].iter().rev().find(|&&range| sequence_bits(range, values) <= available)?;
    let data = v >> colors_at & ((1 << sequence_bits(range, values)) - 1);
    let mut components = [0; 18];
    for (i, c) in components[..values as usize].iter_mut().enumerate() {
        *c = component(range, sequence_value(data, range, i as u32));
    }
    let mut colors = [None; 4];
    let mut at = 0;
    for (i, &mode) in modes[..count as usize].iter().enumerate() {
        colors[i] = endpoints(mode, &components[at..]);
        at += (mode as usize >> 2) * 2 + 2;
    }

    // Weights read from the top of the block, in reversed bit order.
    let data = v.reverse_bits() & ((1 << weight_bits) - 1);
    let planes = if grid.dual { 2 } else { 1 };
    let mut weights = [[0; 64]; 2];
    for i in 0..grid.count() {
        weights[(i % planes) as usize][(i / planes) as usize] = weight(grid.range, sequence_value(data, grid.range, i));
    }
    let seed = field(13, 10);
    for (i, px) in out.iter_mut().enumerate() {
        let (x, y) = (i as u32 % width, i as u32 / width);
        let Some([a, b]) = colors[partition(seed, x, y, count, width * height < 31)] else { *px = ERROR; continue; };
        let scale = |at: u32, size: u32, cells: u32| ((1024 + size / 2) / (size - 1) * at * (cells - 1) + 32) >> 6;
        let (gx, gy) = (scale(x, width, grid.width), scale(y, height, grid.height));
        let (fx, fy) = (gx & 15, gy & 15);
        let both = (fx * fy + 8) >> 4;
        let corners = [(0, 16 + both - fx - fy), (1, fx - both), (grid.width, fy - both), (grid.width + 1, both)];
        let base = (gy >> 4) * grid.width + (gx >> 4);
        // A corner without weight can lie outside the grid.
        let interpolated = weights.map(|w| {
            let sum: u32 = corners.iter().filter(|c| c.1 != 0).map(|&(offset, f)| w[(base + offset) as usize] * f).sum();
            (sum + 8) >> 4
        });
        for (c, p) in px.iter_mut().enumerate() {
            let w = interpolated[usize::from(c == second_plane)];
            let widen = |e: i32| (e as u32) << 8 | if srgb { 0x80 } else { e as u32 };
            *p = narrow((widen(a[c]) * (64 - w) + widen(b[c]) * w + 32) >> 6, srgb);
        }
    }
    Some(())
}
