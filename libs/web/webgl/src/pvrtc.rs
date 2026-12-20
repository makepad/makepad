//! PVRTC images, written from the Khronos Data Format Specification 1.3, chapter 24.
//! Every texel blends the colours of four neighbouring blocks, so a level decodes whole.

/// A block's two colours as 5-5-5-4 components, and its modulation.
#[derive(Clone, Copy)]
struct Block { colors: [[i32; 4]; 2], modulation: u32, mode: bool }

fn parse(bytes: &[u8]) -> Block {
    let v = u64::from_le_bytes(bytes.try_into().unwrap());
    let bits = |low: u32, count: u32| (v >> low) as i32 & ((1 << count) - 1);
    let four = |c: i32| c << 1 | c >> 3;
    let three = |c: i32| c << 2 | c >> 1;
    let a = if bits(47, 1) == 1 { [bits(42, 5), bits(37, 5), four(bits(33, 4)), 15] }
        else { [four(bits(40, 4)), four(bits(36, 4)), three(bits(33, 3)), bits(44, 3) << 1] };
    let b = if bits(63, 1) == 1 { [bits(58, 5), bits(53, 5), bits(48, 5), 15] }
        else { [four(bits(56, 4)), four(bits(52, 4)), four(bits(48, 4)), bits(60, 3) << 1] };
    Block { colors: [a, b], modulation: v as u32, mode: bits(32, 1) == 1 }
}

/// The blocks are in Morton order over the shorter side, and the longer side continues it.
fn morton(x: usize, y: usize, columns: usize, rows: usize) -> usize {
    let shared = columns.min(rows).trailing_zeros();
    let low = (0..shared).fold(0, |n, i| n | (y >> i & 1) << (2 * i) | (x >> i & 1) << (2 * i + 1));
    low | (if columns > rows { x } else { y }) >> shared << (2 * shared)
}

impl Block {
    /// The texel's modulation in eighths, and whether it punches through. In the
    /// interpolated two-bit mode only every other texel has one of its own.
    fn own(&self, x: usize, y: usize, two_bpp: bool) -> (i32, bool) {
        if !two_bpp {
            let s = self.modulation >> (2 * (y * 4 + x)) & 3;
            return if self.mode { ([0, 4, 4, 8][s as usize], s == 2) } else { ([0, 3, 5, 8][s as usize], false) };
        }
        if !self.mode { return (8 * (self.modulation >> (y * 8 + x) & 1) as i32, false); }
        let at = 2 * (y * 4 + x / 2);
        let mut s = self.modulation >> at & 3;
        // Two texels lend their low bit to the choice of interpolation.
        if at == 0 || at == 20 && self.modulation & 1 == 1 { s = s >> 1 | s & 2; }
        ([0, 3, 5, 8][s as usize], false)
    }
}

/// The encoded size of a level, whose sides are powers of two. It has at least two blocks
/// each way, and a smaller image ignores the padding.
pub(crate) fn encoded_len(w: usize, h: usize, two_bpp: bool) -> Option<usize> {
    let [columns, rows] = grid(w, h, two_bpp).map(|n| n.max(2));
    columns.checked_mul(rows)?.checked_mul(8)
}

fn grid(w: usize, h: usize, two_bpp: bool) -> [usize; 2] {
    [w.div_ceil(if two_bpp { 8 } else { 4 }), h.div_ceil(4)]
}

/// Decodes a level into `out`, as RGBA bytes.
pub(crate) fn decode(bytes: &[u8], w: usize, h: usize, two_bpp: bool, out: &mut [u8]) -> Option<()> {
    let [columns, rows] = grid(w, h, two_bpp);
    // Morton order covers a dense range of block indices only for power-of-two grids.
    if !columns.is_power_of_two() || !rows.is_power_of_two()
        || bytes.len() != encoded_len(w, h, two_bpp)? || out.len() < w.checked_mul(h)?.checked_mul(4)? {
        return None;
    }
    let bw = if two_bpp { 8 } else { 4 };
    let block = |x: usize, y: usize| {
        let at = 8 * morton(x % columns, y % rows, columns, rows);
        bytes.get(at..at + 8).map(parse)
    };
    // Colours interpolate between the centres of four blocks, wrapping around the level.
    for quad in 0..columns * rows {
        let (left, top) = (quad % columns, quad / columns);
        let corners = [block(left, top)?, block(left + 1, top)?, block(left, top + 1)?, block(left + 1, top + 1)?];
        let own = |x: usize, y: usize| corners[y / 4 * 2 + x / bw].own(x % bw, y % 4, two_bpp);
        for texel in 0..bw * 4 {
            let (dx, dy) = (texel % bw, texel / bw);
            let (x, y) = (bw / 2 + dx, 2 + dy);
            let (column, row) = ((left * bw + x) % (columns * bw), (top * 4 + y) % (rows * 4));
            if column >= w || row >= h { continue; }
            let here = &corners[y / 4 * 2 + x / bw];
            let (modulation, punch) = if two_bpp && here.mode && (x ^ y) & 1 == 1 {
                let across = own(x - 1, y).0 + own(x + 1, y).0;
                let along = own(x, y - 1).0 + own(x, y + 1).0;
                (match (here.modulation & 1, here.modulation >> 20 & 1) {
                    (0, _) => (across + along + 2) / 4,
                    (_, 0) => (across + 1) / 2,
                    _ => (along + 1) / 2,
                }, false)
            } else { own(x, y) };
            let weights = [(bw - dx) * (4 - dy), dx * (4 - dy), (bw - dx) * dy, dx * dy];
            let color = |which: usize, c: usize| {
                let sum: i32 = (0..4).map(|i| corners[i].colors[which][c] * weights[i] as i32).sum();
                // Widen the weighted five- or four-bit component to eight bits.
                let sum = if two_bpp { sum >> 1 } else { sum };
                if c == 3 { sum + (sum >> 4) } else { (sum >> 1) + (sum >> 6) }
            };
            for (c, p) in out[4 * (row * w + column)..][..4].iter_mut().enumerate() {
                *p = if c == 3 && punch { 0 } else { ((color(0, c) * (8 - modulation) + color(1, c) * modulation) >> 3) as u8 };
            }
        }
    }
    Some(())
}

#[test]
fn malformed_grids_and_short_buffers_fail_before_writing() {
    let mut out = [0xff; 20 * 16 * 4];
    assert_eq!(decode(&[0; 160], 20, 16, false, &mut out), None);
    assert_eq!(decode(&[0; 160], 16, 20, false, &mut out), None);
    assert_eq!(decode(&[0; 31], 8, 8, false, &mut out), None);
    assert_eq!(decode(&[0; 32], 8, 8, false, &mut out[..255]), None);
    assert!(out.iter().all(|&b| b == 0xff));
}
