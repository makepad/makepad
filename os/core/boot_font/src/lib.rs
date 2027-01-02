//! Four-bit glyph masks for the MakepadOS boot screen.
//!
//! Early boot cannot use floating point, so the compiler draws the lettering: constant evaluation
//! reads the outlines of the UI font and leaves only [`ATLAS`] in the image.
#![no_std]
#![forbid(unsafe_code)]

/// Four sizes of the 95 printable ASCII glyphs, for lines of 16, 32, 48 and 64 pixels. A table of
/// little-endian words comes first, by size and then character: the advance in pixels in the low
/// byte, the offset of the glyph's mask above it. A mask is `advance + 4` pixels wide, two of them
/// left of the pen, two pixels to a byte with the left one in the low half. The font's license ends it.
pub static ATLAS: &[u8] = &DRAWN;

const FONT: &[u8] = include_bytes!("../../../../widgets/resources/IBMPlexSans-Text.ttf");
const LICENSE: &[u8] = include_bytes!("../../../../widgets/resources/IBMPlexSans-OFL.txt");

const CHARS: usize = 95;
const GLYPHS: usize = 4 * CHARS;
/// Font pixels per em, by size.
const EM: [usize; 4] = [15, 28, 40, 52];
const UNITS_PER_EM: usize = u16_at(table(b"head") + 18);
const GLYF: usize = table(b"glyf");
const MASKS_END: usize = GLYPHS * 4 + masks_len();
const LEN: usize = MASKS_END + LICENSE.len();

/// The widest mask, with the cell right of its last pixel, times the tallest line.
const CELLS: usize = 64 * 64;
type Cells = [f32; CELLS];

// One constant would exceed what a compiler evaluates in one go, so each draws a share of the glyphs.
const INDEX: [u8; LEN] = index();
const DRAWN_16: [u8; LEN] = draw(INDEX, 0, CHARS);
const DRAWN_32: [u8; LEN] = draw(DRAWN_16, CHARS, 2 * CHARS);
const DRAWN_48A: [u8; LEN] = draw(DRAWN_32, 2 * CHARS, 2 * CHARS + 48);
const DRAWN_48: [u8; LEN] = draw(DRAWN_48A, 2 * CHARS + 48, 3 * CHARS);
const DRAWN_64A: [u8; LEN] = draw(DRAWN_48, 3 * CHARS, 3 * CHARS + 32);
const DRAWN_64B: [u8; LEN] = draw(DRAWN_64A, 3 * CHARS + 32, 3 * CHARS + 64);
const DRAWN: [u8; LEN] = draw(DRAWN_64B, 3 * CHARS + 64, GLYPHS);

const fn u16_at(at: usize) -> usize {
    (FONT[at] as usize) << 8 | FONT[at + 1] as usize
}

const fn i16_at(at: usize) -> i32 {
    u16_at(at) as u16 as i16 as i32
}

const fn u32_at(at: usize) -> usize {
    u16_at(at) << 16 | u16_at(at + 2)
}

/// The offset of a font table.
const fn table(tag: &[u8; 4]) -> usize {
    let tag = (tag[0] as usize) << 24 | (tag[1] as usize) << 16 | (tag[2] as usize) << 8 | tag[3] as usize;
    let mut record = 12;
    while u32_at(record) != tag {
        record += 16;
    }
    u32_at(record + 8)
}

/// The glyph of a character, from the font's segment map (`cmap` format 4).
const fn glyph_of(ch: usize) -> usize {
    let cmap = table(b"cmap");
    let map = cmap + u32_at(cmap + 8);
    assert!(u16_at(map) == 4);
    let segments = u16_at(map + 6);
    let mut end = map + 14;
    while u16_at(end) < ch {
        end += 2;
    }
    let start = end + 2 + segments;
    assert!(u16_at(start) <= ch);
    let delta = u16_at(start + segments);
    let range = start + 2 * segments;
    let glyph = if u16_at(range) == 0 { ch } else { u16_at(range + u16_at(range) + 2 * (ch - u16_at(start))) };
    (glyph + delta) & 0xffff
}

/// The offset of a glyph's outline, and of the next glyph's.
const fn outline(glyph: usize) -> (usize, usize) {
    let loca = table(b"loca") + 2 * glyph;
    (GLYF + 2 * u16_at(loca), GLYF + 2 * u16_at(loca + 2))
}

/// The advance of glyph `index` of the atlas, in whole pixels.
const fn advance(index: usize) -> usize {
    let glyph = glyph_of(32 + index % CHARS);
    let last = u16_at(table(b"hhea") + 34) - 1;
    let units = u16_at(table(b"hmtx") + 4 * if glyph < last { glyph } else { last });
    (units * EM[index / CHARS] + UNITS_PER_EM / 2) / UNITS_PER_EM
}

const fn mask_len(index: usize, advance: usize) -> usize {
    (advance + 4) * (index / CHARS + 1) * 8
}

const fn masks_len() -> usize {
    let (mut index, mut len) = (0, 0);
    while index < GLYPHS {
        len += mask_len(index, advance(index));
        index += 1;
    }
    len
}

const fn index() -> [u8; LEN] {
    let mut atlas = [0; LEN];
    let (mut index, mut offset) = (0, GLYPHS * 4);
    while index < GLYPHS {
        let advance = advance(index);
        atlas[4 * index] = advance as u8;
        atlas[4 * index + 1] = offset as u8;
        atlas[4 * index + 2] = (offset >> 8) as u8;
        atlas[4 * index + 3] = (offset >> 16) as u8;
        offset += mask_len(index, advance);
        index += 1;
    }
    let mut i = 0;
    while i < LICENSE.len() {
        atlas[MASKS_END + i] = LICENSE[i];
        i += 1;
    }
    atlas
}

const fn draw(mut atlas: [u8; LEN], from: usize, to: usize) -> [u8; LEN] {
    let mut index = from;
    while index < to {
        let height = (index / CHARS + 1) * 16;
        let width = atlas[4 * index] as usize + 4;
        let mask = atlas[4 * index + 1] as usize | (atlas[4 * index + 2] as usize) << 8 | (atlas[4 * index + 3] as usize) << 16;
        let em = EM[index / CHARS] as f32;
        let mut frame = Frame {
            width,
            height,
            scale: em / UNITS_PER_EM as f32,
            shift: (0, 0),
            baseline: (height as f32 * 0.5 + 0.33 * em + 0.5) as usize as f32,
            top: height,
            bottom: 0,
        };
        let mut cells: Cells = [0.0; CELLS];
        frame = add_glyph(&mut cells, frame, glyph_of(32 + index % CHARS));
        // A row's running sum is its coverage. Rows without an edge stay empty.
        let mut y = frame.top;
        while y < frame.bottom {
            let (mut x, mut sum) = (0, 0.0);
            while x < width {
                let cell = cells[y * (width + 1) + x];
                if cell != 0.0 { sum += cell; }
                let ink = if sum < 0.0 { -sum } else { sum };
                if ink > 0.03 {
                    let level = if ink < 1.0 { (ink * 15.0 + 0.5) as u8 } else { 15 };
                    let pixel = y * width + x;
                    atlas[mask + pixel / 2] |= level << (pixel % 2 * 4);
                }
                x += 1;
            }
            y += 1;
        }
        index += 1;
    }
    atlas
}

/// Where font units land in a mask, and the rows an outline reached.
#[derive(Clone, Copy)]
struct Frame {
    width: usize,
    height: usize,
    scale: f32,
    /// Where a composite glyph places the part, in font units.
    shift: (i32, i32),
    baseline: f32,
    top: usize,
    bottom: usize,
}

/// Add a glyph's outline, or each part a composite glyph places.
const fn add_glyph(cells: &mut Cells, mut frame: Frame, glyph: usize) -> Frame {
    let (at, end) = outline(glyph);
    if at == end { return frame; }
    if i16_at(at) >= 0 { return add_contours(cells, frame, at); }
    let mut part = at + 10;
    loop {
        let flags = u16_at(part);
        // Offsets only: no scale, and no alignment of points.
        assert!(flags & 0xc8 == 0 && flags & 2 != 0);
        let (dx, dy, next) = if flags & 1 != 0 {
            (i16_at(part + 4), i16_at(part + 6), part + 8)
        } else {
            (FONT[part + 4] as i8 as i32, FONT[part + 5] as i8 as i32, part + 6)
        };
        frame.shift = (dx, dy);
        frame = add_contours(cells, frame, outline(u16_at(part + 2)).0);
        if flags & 0x20 == 0 { return frame; }
        part = next;
    }
}

/// The bytes a coordinate takes, by its flags for a short and for a repeated or positive value.
const fn coordinate_len(short: bool, same: bool) -> usize {
    if short { 1 } else if same { 0 } else { 2 }
}

const fn coordinate(at: usize, short: bool, same: bool) -> i32 {
    match (short, same) {
        (true, true) => FONT[at] as i32,
        (true, false) => -(FONT[at] as i32),
        (false, true) => 0,
        (false, false) => i16_at(at),
    }
}

/// Add the closed contours of a simple glyph: points on the curve join by lines, and each point
/// off it controls a quadratic curve that ends halfway to a control point that follows directly.
const fn add_contours(cells: &mut Cells, mut frame: Frame, at: usize) -> Frame {
    let mut contour_end = at + 10;
    let instructions = contour_end + 2 * i16_at(at) as usize;
    let points = u16_at(instructions - 2) + 1;
    let flags_at = instructions + 2 + u16_at(instructions);

    // The x coordinates follow the flags, and the y coordinates follow them.
    let (mut flag_at, mut xs, mut point) = (flags_at, 0, 0);
    while point < points {
        let flags = FONT[flag_at];
        let count = if flags & 8 != 0 { FONT[flag_at + 1] as usize + 1 } else { 1 };
        flag_at += if flags & 8 != 0 { 2 } else { 1 };
        xs += count * coordinate_len(flags & 2 != 0, flags & 16 != 0);
        point += count;
    }
    let (mut x_at, mut y_at) = (flag_at, flag_at + xs);

    let (mut flag_at, mut flags, mut repeats) = (flags_at, 0, 0);
    let (mut x, mut y) = (0, 0);
    let (mut start, mut pen, mut control) = ((0.0, 0.0), (0.0, 0.0), (0.0, 0.0));
    let (mut opening, mut curving) = (true, false);
    let mut point = 0;
    while point < points {
        if repeats == 0 {
            flags = FONT[flag_at];
            flag_at += 1;
            if flags & 8 != 0 {
                repeats = FONT[flag_at];
                flag_at += 1;
            }
        } else {
            repeats -= 1;
        }
        let (short, same) = (flags & 2 != 0, flags & 16 != 0);
        x += coordinate(x_at, short, same);
        x_at += coordinate_len(short, same);
        let (short, same) = (flags & 4 != 0, flags & 32 != 0);
        y += coordinate(y_at, short, same);
        y_at += coordinate_len(short, same);

        let p = (2.0 + (x + frame.shift.0) as f32 * frame.scale, frame.baseline - (y + frame.shift.1) as f32 * frame.scale);
        let on_curve = flags & 1 != 0;
        if opening {
            assert!(on_curve);
            start = p;
            pen = p;
            opening = false;
        } else if curving {
            let to = if on_curve { p } else { between(control, p, 0.5) };
            frame = add_curve(cells, frame, pen, control, to);
            pen = to;
            control = p;
            curving = !on_curve;
        } else if on_curve {
            frame = add_line(cells, frame, pen, p);
            pen = p;
        } else {
            control = p;
            curving = true;
        }
        if point == u16_at(contour_end) {
            frame = if curving { add_curve(cells, frame, pen, control, start) } else { add_line(cells, frame, pen, start) };
            contour_end += 2;
            opening = true;
            curving = false;
        }
        point += 1;
    }
    frame
}

const fn between(a: (f32, f32), b: (f32, f32), t: f32) -> (f32, f32) {
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}

/// Add a quadratic curve as lines, more of them the further it bends.
const fn add_curve(cells: &mut Cells, mut frame: Frame, from: (f32, f32), control: (f32, f32), to: (f32, f32)) -> Frame {
    let bend = (from.0 - 2.0 * control.0 + to.0, from.1 - 2.0 * control.1 + to.1);
    let limit = 3.0 * (bend.0 * bend.0 + bend.1 * bend.1);
    let mut lines = 1;
    while (lines * lines * lines * lines) as f32 <= limit {
        lines += 1;
    }
    let (mut pen, mut i) = (from, 1);
    while i < lines {
        let t = i as f32 / lines as f32;
        let p = between(between(from, control, t), between(control, to, t), t);
        frame = add_line(cells, frame, pen, p);
        pen = p;
        i += 1;
    }
    add_line(cells, frame, pen, to)
}

/// Add a line's signed area. In each row and column it crosses, the part of the pixel right of it
/// goes to that pixel's cell and the rest of its height to the next one, so that the sum of a row's
/// cells up to a pixel is how much of that pixel the outline covers.
const fn add_line(cells: &mut Cells, mut frame: Frame, from: (f32, f32), to: (f32, f32)) -> Frame {
    if from.1 == to.1 { return frame; }
    let (sign, a, b) = if from.1 < to.1 { (1.0, from, to) } else { (-1.0, to, from) };
    assert!(a.0 >= 0.0 && b.0 >= 0.0 && a.1 >= 0.0);
    let slope = (b.0 - a.0) / (b.1 - a.1);
    let mut row = a.1 as usize;
    if row < frame.top { frame.top = row; }
    let (mut x, mut y) = a;
    // (a descender of the smallest size ends below its line)
    while y < b.1 && row < frame.height {
        let row_end = (row + 1) as f32;
        let y_next = if b.1 < row_end { b.1 } else { row_end };
        let x_next = if b.1 <= row_end { b.0 } else { a.0 + slope * (row_end - a.1) };
        let height = sign * (y_next - y);
        let (left, right) = if x < x_next { (x, x_next) } else { (x_next, x) };
        let mut column = left as usize;
        let mut at = left;
        loop {
            let column_end = (column + 1) as f32;
            let next = if right < column_end { right } else { column_end };
            let share = if right > left { height * (next - at) / (right - left) } else { height };
            let beyond = share * ((at + next) * 0.5 - column as f32);
            assert!(column < frame.width);
            cells[row * (frame.width + 1) + column] += share - beyond;
            cells[row * (frame.width + 1) + column + 1] += beyond;
            if right <= column_end { break; }
            at = next;
            column += 1;
        }
        x = x_next;
        y = y_next;
        row += 1;
    }
    if row > frame.bottom { frame.bottom = row; }
    frame
}
