#![forbid(unsafe_code)]
//! TrueType `glyf`/`loca` outlines for the software rasterizer.
//!
//! A glyph decodes to points in font units: simple glyphs (quadratic contours with
//! implied on-curve midpoints, including contours with no on-curve point) and
//! composite glyphs (x/y offsets or point attachments; a scale, an x and y scale or a
//! 2x2 transform). `ROUND_XY_TO_GRID` needs no work: offsets are whole font units, and
//! coverage sampling replaces grid fitting. Contours are then mapped to the caller's space and flattened to
//! closed polylines for the nonzero-winding scanline rasterizer, so the raster's
//! transform, clip and opacity apply to glyph ink as to any other path.
//!
//! Every read is checked. A malformed glyph draws nothing; a bad, cyclic or too deep
//! component is skipped and the rest of its glyph still draws. One [`WorkBudget`] per
//! glyph pays for its contours and points, component instances and flattened vertices,
//! each charged before it is allocated or emitted, so no font expands a glyph without
//! bound; a glyph past it, or one whose mapped points are not finite, draws nothing.
//! Glyph advance comes from `hmtx` and is independent of ink: an empty or failed glyph
//! advances, and a mark can have ink at zero advance.

use makepad_svg::geometry::Polyline;

const ON_CURVE: u8 = 0x01;
const X_SHORT: u8 = 0x02;
const Y_SHORT: u8 = 0x04;
const REPEAT: u8 = 0x08;
const X_SAME_OR_POSITIVE: u8 = 0x10;
const Y_SAME_OR_POSITIVE: u8 = 0x20;

const ARG_1_AND_2_ARE_WORDS: u16 = 0x0001;
const ARGS_ARE_XY_VALUES: u16 = 0x0002;
const WE_HAVE_A_SCALE: u16 = 0x0008;
const MORE_COMPONENTS: u16 = 0x0020;
const WE_HAVE_AN_X_AND_Y_SCALE: u16 = 0x0040;
const WE_HAVE_A_TWO_BY_TWO: u16 = 0x0080;
const SCALED_COMPONENT_OFFSET: u16 = 0x0800;
const UNSCALED_COMPONENT_OFFSET: u16 = 0x1000;

/// Component nesting deeper than this is skipped (real fonts nest two or three deep).
const MAX_DEPTH: usize = 16;
/// Work one glyph may spend: real glyphs need a few thousand units even flattened at a
/// large size, while a hostile font could repeat a large glyph exponentially through
/// nested composites or subdivide without end.
pub(crate) const WORK_BUDGET: usize = 1 << 20;

/// The work left to one glyph's decoding and flattening. Once a charge fails, every
/// later one fails too and the glyph draws nothing.
struct WorkBudget {
    left: usize,
    spent: bool,
}

impl WorkBudget {
    fn new(left: usize) -> Self {
        Self { left, spent: false }
    }

    fn charge(&mut self, n: usize) -> Option<()> {
        match self.left.checked_sub(n) {
            Some(left) if !self.spent => {
                self.left = left;
                Some(())
            }
            _ => {
                self.spent = true;
                None
            }
        }
    }
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

fn i16_at(b: &[u8], at: usize) -> Option<i16> {
    u16_at(b, at).map(|v| v as i16)
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Pt {
    x: f32,
    y: f32,
    on: bool,
}

/// Decoded points and the exclusive end index of each contour.
#[derive(Default)]
struct Points {
    pts: Vec<Pt>,
    ends: Vec<usize>,
}

/// The `loca` index and `glyf` data of one face.
pub(crate) struct Outlines<T = Vec<u8>> {
    loca: T,
    glyf: T,
    long: bool,
}

impl<T: AsRef<[u8]>> Outlines<T> {
    /// `head.indexToLocFormat` 0 reads `loca` as halved `u16` offsets, 1 as `u32`.
    pub(crate) fn new(index_to_loc_format: i16, loca: T, glyf: T) -> Option<Self> {
        let long = match index_to_loc_format {
            0 => false,
            1 => true,
            _ => return None,
        };
        Some(Self { loca, glyf, long })
    }

    /// The glyph's bytes: empty when it has no outline, `None` when `loca` or `glyf` is short.
    fn data(&self, id: u16) -> Option<&[u8]> {
        let i = usize::from(id);
        let loca = self.loca.as_ref();
        let (start, end) = if self.long {
            (u32_at(loca, i * 4)? as usize, u32_at(loca, i * 4 + 4)? as usize)
        } else {
            (usize::from(u16_at(loca, i * 2)?) * 2, usize::from(u16_at(loca, i * 2 + 2)?) * 2)
        };
        if end <= start {
            return Some(&[]);
        }
        self.glyf.as_ref().get(start..end)
    }

    /// The glyph's ink extent `(xMin, xMax)` in font units, from its header.
    pub(crate) fn x_extent(&self, id: u16) -> Option<(f32, f32)> {
        let data = self.data(id)?;
        let (x0, x1) = (i16_at(data, 2)?, i16_at(data, 6)?);
        (x0 <= x1).then_some((f32::from(x0), f32::from(x1)))
    }

    /// Appends glyph `id`'s closed contours, mapped from font units (y up) by the affine
    /// `m` (`x' = m0 x + m2 y + m4`, `y' = m1 x + m3 y + m5`) and flattened to within
    /// `tolerance` of the curve in the mapped space. False when the glyph is malformed.
    pub(crate) fn outline(&self, id: u16, m: [f32; 6], tolerance: f32, out: &mut Vec<Polyline>) -> bool {
        self.outline_within(id, m, tolerance, &mut WorkBudget::new(WORK_BUDGET), out)
    }

    fn outline_within(&self, id: u16, m: [f32; 6], tolerance: f32, budget: &mut WorkBudget, out: &mut Vec<Polyline>) -> bool {
        // No floor: a tolerance is met exactly, and the budget bounds the work it asks for.
        if !m.iter().all(|v| v.is_finite()) || !(tolerance > 0.0) {
            return false;
        }
        let mut points = Points::default();
        let mark = out.len();
        let drawn = self.collect(id, &mut Vec::new(), budget, &mut points).is_some()
            && flatten(&points, m, tolerance, budget, out).is_some();
        if !drawn {
            out.truncate(mark);
        }
        drawn
    }

    fn collect(&self, id: u16, stack: &mut Vec<u16>, budget: &mut WorkBudget, out: &mut Points) -> Option<()> {
        let data = self.data(id)?;
        if data.is_empty() {
            return Some(());
        }
        let contours = i16_at(data, 0)?;
        if let Ok(contours) = usize::try_from(contours) {
            return simple(data, contours, budget, out);
        }
        if stack.len() >= MAX_DEPTH || stack.contains(&id) {
            return None;
        }
        stack.push(id);
        let done = self.composite(data, stack, budget, out);
        stack.pop();
        done
    }

    fn composite(&self, data: &[u8], stack: &mut Vec<u16>, budget: &mut WorkBudget, out: &mut Points) -> Option<()> {
        let mut at = 10;
        loop {
            let flags = u16_at(data, at)?;
            let child = u16_at(data, at + 2)?;
            at += 4;
            let xy = flags & ARGS_ARE_XY_VALUES != 0;
            let (arg1, arg2) = if flags & ARG_1_AND_2_ARE_WORDS != 0 {
                at += 4;
                if xy {
                    (i32::from(i16_at(data, at - 4)?), i32::from(i16_at(data, at - 2)?))
                } else {
                    (i32::from(u16_at(data, at - 4)?), i32::from(u16_at(data, at - 2)?))
                }
            } else {
                let (a, b) = (*data.get(at)?, *data.get(at + 1)?);
                at += 2;
                if xy { (i32::from(a as i8), i32::from(b as i8)) } else { (i32::from(a), i32::from(b)) }
            };
            let f2dot14 = |at: usize| i16_at(data, at).map(|v| f32::from(v) / 16384.0);
            // Row-major `x' = a x + c y`, `y' = b x + d y` (xscale, scale01, scale10, yscale).
            let [a, b, c, d] = if flags & WE_HAVE_A_SCALE != 0 {
                at += 2;
                let s = f2dot14(at - 2)?;
                [s, 0.0, 0.0, s]
            } else if flags & WE_HAVE_AN_X_AND_Y_SCALE != 0 {
                at += 4;
                [f2dot14(at - 4)?, 0.0, 0.0, f2dot14(at - 2)?]
            } else if flags & WE_HAVE_A_TWO_BY_TWO != 0 {
                at += 8;
                [f2dot14(at - 8)?, f2dot14(at - 6)?, f2dot14(at - 4)?, f2dot14(at - 2)?]
            } else {
                [1.0, 0.0, 0.0, 1.0]
            };
            budget.charge(1)?;
            let mut part = Points::default();
            let collected = self.collect(child, stack, budget, &mut part);
            if budget.spent {
                return None;
            }
            if collected.is_some() {
                for p in &mut part.pts {
                    (p.x, p.y) = (a * p.x + c * p.y, b * p.x + d * p.y);
                }
                let offset = if xy {
                    let (dx, dy) = (arg1 as f32, arg2 as f32);
                    let scaled = flags & SCALED_COMPONENT_OFFSET != 0 && flags & UNSCALED_COMPONENT_OFFSET == 0;
                    Some(if scaled { (a * dx + c * dy, b * dx + d * dy) } else { (dx, dy) })
                } else {
                    // Point attachment: the parent's point `arg1` meets the child's point `arg2`.
                    let parent = out.pts.get(arg1 as usize);
                    let own = part.pts.get(arg2 as usize);
                    parent.zip(own).map(|(p, q)| (p.x - q.x, p.y - q.y))
                };
                if let Some((dx, dy)) = offset {
                    let base = out.pts.len();
                    out.pts.extend(part.pts.iter().map(|p| Pt { x: p.x + dx, y: p.y + dy, on: p.on }));
                    out.ends.extend(part.ends.iter().map(|e| base + e));
                }
            }
            if flags & MORE_COMPONENTS == 0 {
                return Some(());
            }
        }
    }
}

/// One coordinate array of a simple glyph: short deltas carry their sign in `same`,
/// long deltas are `i16`, and `same` without `short` repeats the previous value.
fn coords(data: &[u8], at: &mut usize, flags: &[u8], short: u8, same: u8) -> Option<Vec<f32>> {
    let mut v = 0i32;
    let mut out = Vec::with_capacity(flags.len());
    for &f in flags {
        if f & short != 0 {
            let d = i32::from(*data.get(*at)?);
            *at += 1;
            v += if f & same != 0 { d } else { -d };
        } else if f & same == 0 {
            v += i32::from(i16_at(data, *at)?);
            *at += 2;
        }
        out.push(v as f32);
    }
    Some(out)
}

fn simple(data: &[u8], contours: usize, budget: &mut WorkBudget, out: &mut Points) -> Option<()> {
    budget.charge(contours)?;
    let mut ends = Vec::with_capacity(contours);
    for i in 0..contours {
        let end = usize::from(u16_at(data, 10 + 2 * i)?) + 1;
        if ends.last().is_some_and(|&prev| end <= prev) {
            return None;
        }
        ends.push(end);
    }
    let n = ends.last().copied().unwrap_or(0);
    budget.charge(n)?;
    let instructions = usize::from(u16_at(data, 10 + 2 * contours)?);
    let mut at = 12 + 2 * contours + instructions;
    let mut flags = Vec::with_capacity(n);
    while flags.len() < n {
        let f = *data.get(at)?;
        at += 1;
        let mut count = 1;
        if f & REPEAT != 0 {
            count += usize::from(*data.get(at)?);
            at += 1;
        }
        flags.extend(std::iter::repeat_n(f, count.min(n - flags.len())));
    }
    let xs = coords(data, &mut at, &flags, X_SHORT, X_SAME_OR_POSITIVE)?;
    let ys = coords(data, &mut at, &flags, Y_SHORT, Y_SAME_OR_POSITIVE)?;
    let base = out.pts.len();
    out.pts.extend(flags.iter().zip(xs).zip(ys).map(|((f, x), y)| Pt { x, y, on: f & ON_CURVE != 0 }));
    out.ends.extend(ends.iter().map(|e| base + e));
    Some(())
}

/// Closed polylines for every contour of `points`, mapped by `m`, each vertex charged to
/// `budget`. `None` when the budget runs out or a mapped point is not finite.
fn flatten(points: &Points, m: [f32; 6], tolerance: f32, budget: &mut WorkBudget, out: &mut Vec<Polyline>) -> Option<()> {
    let map = |p: Pt| [m[0] * p.x + m[2] * p.y + m[4], m[1] * p.x + m[3] * p.y + m[5]];
    if points.pts.iter().any(|&p| !map(p).iter().all(|v| v.is_finite())) {
        return None;
    }
    let mid = |a: Pt, b: Pt| Pt { x: (a.x + b.x) * 0.5, y: (a.y + b.y) * 0.5, on: true };
    let mut start = 0;
    for &end in &points.ends {
        let Some(contour) = points.pts.get(start..end) else { return Some(()) };
        start = end;
        let n = contour.len();
        if n < 2 {
            continue;
        }
        // Begin on an on-curve point, or between the last and first control points.
        let (first, skip) = match contour.iter().position(|p| p.on) {
            Some(i) => (contour[i], i + 1),
            None => (mid(contour[n - 1], contour[0]), 0),
        };
        budget.charge(1)?;
        let mut pts = vec![map(first)];
        let (mut cur, mut ctrl) = (first, None::<Pt>);
        let rest = contour.iter().cycle().skip(skip).take(if skip == 0 { n } else { n - 1 });
        for &p in rest.chain(std::iter::once(&first)) {
            match (p.on, ctrl) {
                (true, None) => {
                    budget.charge(1)?;
                    pts.push(map(p));
                }
                (true, Some(c)) => quad(&mut pts, map(cur), map(c), map(p), tolerance, budget)?,
                (false, None) => {
                    ctrl = Some(p);
                    continue;
                }
                (false, Some(c)) => {
                    let m = mid(c, p);
                    quad(&mut pts, map(cur), map(c), map(m), tolerance, budget)?;
                    (cur, ctrl) = (m, Some(p));
                    continue;
                }
            }
            (cur, ctrl) = (p, None);
        }
        out.push(Polyline { pts, closed: true });
    }
    Some(())
}

/// The largest factor by which the linear part of the affine `m` stretches a length: its
/// largest singular value, `√((F² + √(F⁴ − 4·det²)) / 2)` with `F` the Frobenius norm. Under
/// `scale(1, 100)` that is 100, where `√|det|` would be 10; under a shear it exceeds both
/// column lengths.
pub(crate) fn max_stretch(m: [f32; 6]) -> f32 {
    let (a, b, c, d) = (f64::from(m[0]), f64::from(m[1]), f64::from(m[2]), f64::from(m[3]));
    let f2 = a * a + b * b + c * c + d * d;
    let det = a * d - b * c;
    ((f2 + (f2 * f2 - 4.0 * det * det).max(0.0).sqrt()) / 2.0).sqrt() as f32
}

/// A quadratic subdivided into `n` equal-parameter chords, each within `tolerance` of the curve:
/// a quadratic's second derivative is constant, so a chord's largest deviation is exactly
/// `|p0 - 2p1 + p2| / 4n²` and the least such `n` is exact, with no fixed ceiling. Its vertices
/// are charged to `budget` before they are emitted; a curve the budget cannot pay for fails the
/// glyph.
fn quad(pts: &mut Vec<[f32; 2]>, a: [f32; 2], b: [f32; 2], c: [f32; 2], tolerance: f32, budget: &mut WorkBudget) -> Option<()> {
    let dd = (a[0] - 2.0 * b[0] + c[0]).hypot(a[1] - 2.0 * b[1] + c[1]);
    // Saturating: an unpayable count is refused by the budget, not wrapped.
    let n = ((dd / (4.0 * tolerance)).sqrt().ceil() as usize).max(1);
    budget.charge(n)?;
    for s in 1..=n {
        let t = s as f32 / n as f32;
        let u = 1.0 - t;
        pts.push(std::array::from_fn(|k| u * u * a[k] + 2.0 * u * t * b[k] + t * t * c[k]));
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn simple_glyph(contours: &[&[(i16, i16, bool)]]) -> Vec<u8> {
        let mut g = vec![0; 10];
        g[..2].copy_from_slice(&(contours.len() as i16).to_be_bytes());
        let mut end = 0u16;
        for c in contours {
            end += c.len() as u16;
            g.extend((end - 1).to_be_bytes());
        }
        g.extend([0, 0]);
        let all: Vec<_> = contours.iter().flat_map(|c| c.iter()).copied().collect();
        g.extend(all.iter().map(|p| u8::from(p.2)));
        let (mut x, mut y) = (0i16, 0i16);
        for p in &all { g.extend((p.0 - x).to_be_bytes()); x = p.0; }
        for p in &all { g.extend((p.1 - y).to_be_bytes()); y = p.1; }
        if g.len() % 2 == 1 { g.push(0); }
        g
    }

    fn outlines(glyphs: &[Vec<u8>], long: bool) -> Outlines {
        let (mut loca, mut glyf) = (Vec::new(), Vec::new());
        for g in glyphs.iter().chain([&Vec::new()]) {
            if long { loca.extend((glyf.len() as u32).to_be_bytes()) } else { loca.extend((glyf.len() as u16 / 2).to_be_bytes()) }
            glyf.extend(g);
        }
        Outlines::new(i16::from(long), loca, glyf).unwrap()
    }

    fn polys(o: &Outlines, id: u16) -> Option<Vec<Vec<[f32; 2]>>> {
        let mut out = Vec::new();
        o.outline(id, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], 0.01, &mut out).then(|| out.into_iter().map(|p| p.pts).collect())
    }

    fn component(flags: u16, child: u16, args: &[u8], transform: &[i16]) -> Vec<u8> {
        let mut c = [flags.to_be_bytes(), child.to_be_bytes()].concat();
        c.extend(args);
        for v in transform { c.extend(v.to_be_bytes()); }
        c
    }

    fn composite(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut g = (-1i16).to_be_bytes().to_vec();
        g.extend([0; 8]);
        for p in parts { g.extend(p); }
        g
    }

    #[test]
    fn simple_contours_imply_midpoints_and_composites_transform_and_attach() {
        let square = simple_glyph(&[&[(0, 0, true), (0, 10, true), (10, 10, true), (10, 0, true)]]);
        // Four off-curve points: the contour starts between the last and the first.
        let round = simple_glyph(&[&[(0, 0, false), (0, 8, false), (8, 8, false), (8, 0, false)]]);
        let more = ARG_1_AND_2_ARE_WORDS | ARGS_ARE_XY_VALUES | MORE_COMPONENTS;
        let glyphs = vec![
            Vec::new(),
            square.clone(),
            round,
            // Glyph 3: the square moved by (20, -5) in byte args, then scaled by a half at (100, 0).
            composite(&[component(ARGS_ARE_XY_VALUES | MORE_COMPONENTS, 1, &[20, (-5i8) as u8], &[]),
                component(ARG_1_AND_2_ARE_WORDS | ARGS_ARE_XY_VALUES | WE_HAVE_A_SCALE, 1, &[0, 100, 0, 0], &[8192])]),
            // Glyph 4: a 2x2 swap of x and y, then the square attached by its point 0 to the first part's point 2.
            composite(&[component(more | WE_HAVE_A_TWO_BY_TWO, 1, &[0, 0, 0, 0], &[0, 16384, 16384, 0]),
                component(0, 1, &[2, 0], &[])]),
            composite(&[component(ARGS_ARE_XY_VALUES, 5, &[0, 0], &[])]),
            composite(&[component(ARGS_ARE_XY_VALUES | MORE_COMPONENTS, 7, &[0, 0], &[]),
                component(ARGS_ARE_XY_VALUES, 1, &[1, 1], &[])]),
            composite(&[component(ARGS_ARE_XY_VALUES, 6, &[0, 0], &[])]),
        ];
        for long in [false, true] {
            let o = outlines(&glyphs, long);
            assert_eq!(polys(&o, 0), Some(vec![]), "an empty glyph has no ink");
            assert_eq!(polys(&o, 1), Some(vec![vec![[0.0, 0.0], [0.0, 10.0], [10.0, 10.0], [10.0, 0.0], [0.0, 0.0]]]));
            let round = polys(&o, 2).unwrap();
            assert_eq!((round.len(), round[0][0], *round[0].last().unwrap()), (1, [4.0, 0.0], [4.0, 0.0]));
            assert!(round[0].iter().all(|p| (0.0..=8.0).contains(&p[0]) && (0.0..=8.0).contains(&p[1])));
            assert!(round[0].contains(&[0.0, 4.0]) && round[0].contains(&[4.0, 8.0]), "implied on-curve midpoints");
            let moved = polys(&o, 3).unwrap();
            assert_eq!(moved[0][..4], [[20.0, -5.0], [20.0, 5.0], [30.0, 5.0], [30.0, -5.0]]);
            assert_eq!(moved[1][..4], [[100.0, 0.0], [100.0, 5.0], [105.0, 5.0], [105.0, 0.0]]);
            // The swapped square's point 2 is (10, 10); the attached square's point 0 meets it.
            let attached = polys(&o, 4).unwrap();
            assert_eq!(attached[1][..4], [[10.0, 10.0], [10.0, 20.0], [20.0, 20.0], [20.0, 10.0]]);
            assert_eq!(polys(&o, 5), Some(vec![]), "a self-reference is skipped");
            let cycle = polys(&o, 6).unwrap();
            assert_eq!((cycle.len(), cycle[0][0]), (1, [1.0, 1.0]), "a cycle skips only its component");
            assert_eq!(polys(&o, 9), None, "glyph past loca");
        }
        // Truncation anywhere in a glyph never panics.
        for g in &glyphs[1..5] {
            for end in 0..g.len() {
                let o = outlines(&[g[..end & !1].to_vec(), square.clone()], false);
                let _ = polys(&o, 0);
            }
        }
        assert!(Outlines::new(2, &[], &[]).is_none());
    }

    #[test]
    fn hostile_glyphs_spend_one_budget_and_fail_whole() {
        let square = simple_glyph(&[&[(0, 0, true), (0, 10, true), (10, 10, true), (10, 0, true)]]);
        let round = simple_glyph(&[&[(0, 0, false), (0, 800, false), (800, 800, false), (800, 0, false)]]);
        // Glyph k + 1 places glyph k eight times: 8^9 squares, far past any budget.
        let mut glyphs = vec![square.clone()];
        for k in 0..9u16 {
            let refs: Vec<_> = (0..8).map(|i| component(ARGS_ARE_XY_VALUES | if i < 7 { MORE_COMPONENTS } else { 0 }, k, &[0, 0], &[])).collect();
            glyphs.push(composite(&refs));
        }
        // A header claiming 32767 contours over two bytes of data.
        let mut liar = i16::MAX.to_be_bytes().to_vec();
        liar.extend([0; 10]);
        glyphs.push(liar);
        glyphs.push(round);
        let o = outlines(&glyphs, true);
        let (bomb, liar, round) = (9, 10, 11);
        let mut out = vec![Polyline { pts: vec![[1.0, 1.0]], closed: false }];
        let id = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        let small = |id: u16, out: &mut Vec<Polyline>| o.outline_within(id, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], 0.5, &mut WorkBudget::new(10_000), out);
        assert!(!small(bomb, &mut out), "nested composites past the budget fail the glyph");
        assert_eq!(out.len(), 1, "a failed glyph leaves no partial contours");
        assert!(small(2, &mut out) && out.len() == 65, "64 squares fit the budget");
        out.truncate(1);
        assert!(!o.outline(liar, id, 0.5, &mut out) && out.len() == 1, "a lying contour count fails cleanly");
        for m in [[f32::INFINITY, 0.0, 0.0, 1.0, 0.0, 0.0], [1.0, 0.0, 0.0, 1.0, f32::NAN, 0.0], [1e38, 0.0, 0.0, 1e38, 0.0, 0.0]] {
            assert!(!o.outline(round, m, 0.5, &mut out) && out.len() == 1, "non-finite mapping {m:?} draws nothing");
        }
        assert!(!o.outline(round, id, f32::NAN, &mut out), "a NaN tolerance draws nothing");
        // Flattening shares the budget: each quarter of the round contour has |a - 2b + c| = 400√2,
        // so it wants ⌈√(400√2 / (4 · 10⁻³))⌉ = 377 chords at this tolerance, with no fixed cap.
        let fits = |left: usize| o.outline_within(round, id, 1e-3, &mut WorkBudget::new(left), &mut Vec::new());
        assert!(fits(1 + 4 + 1 + 4 * 377) && !fits(4 * 377), "every subdivision vertex is charged");
    }

    /// The largest distance between the quadratic `a b c` and the chords through `pts` (which
    /// start after `a`), taken where it peaks, at each chord's middle parameter.
    fn chord_error(a: [f32; 2], b: [f32; 2], c: [f32; 2], pts: &[[f32; 2]]) -> f32 {
        let at = |t: f32| -> [f32; 2] { std::array::from_fn(|k| (1.0 - t) * (1.0 - t) * a[k] + 2.0 * (1.0 - t) * t * b[k] + t * t * c[k]) };
        let n = pts.len() as f32;
        (0..pts.len()).map(|i| {
            let (p, q) = (if i == 0 { a } else { pts[i - 1] }, pts[i]);
            let m = at((i as f32 + 0.5) / n);
            ((p[0] + q[0]) / 2.0 - m[0]).hypot((p[1] + q[1]) / 2.0 - m[1])
        }).fold(0.0, f32::max)
    }

    #[test]
    fn a_stretched_layer_flattens_within_its_device_tolerance() {
        // `(0,0) (1,1) (2,0)` flattened in local units at 0.2 over the layer's largest stretch,
        // then mapped: under `scale(1, 100)` it bulges 50 device px and stays within 0.2 of every
        // chord (√|det| = 10 would allow five chords, 2px off); a shear stretches past either column.
        let (a, b, c) = ([0.0, 0.0], [1.0, 1.0], [2.0, 0.0]);
        assert_eq!(max_stretch([1.0, 0.0, 0.0, 100.0, 7.0, 9.0]), 100.0, "scale(1, 100)");
        for m in [[1.0, 0.0, 0.0, 100.0, 7.0, 9.0], [1.0, 0.0, 30.0, 1.0, 0.0, 0.0], [0.0, 60.0, -60.0, 0.0, 0.0, 0.0]] {
            let stretch = max_stretch(m);
            assert!(stretch >= m[0].hypot(m[1]).max(m[2].hypot(m[3])), "{m:?}: at least each column's stretch");
            let mut pts = Vec::new();
            assert!(quad(&mut pts, a, b, c, 0.2 / stretch, &mut WorkBudget::new(WORK_BUDGET)).is_some());
            let map = |p: [f32; 2]| [m[0] * p[0] + m[2] * p[1] + m[4], m[1] * p[0] + m[3] * p[1] + m[5]];
            let device: Vec<[f32; 2]> = pts.iter().map(|&p| map(p)).collect();
            let err = chord_error(map(a), map(b), map(c), &device);
            assert!(err <= 0.2 + 1e-3, "{m:?}: {} chords, device error {err}", pts.len());
        }
    }

    #[test]
    fn quadratic_flattening_meets_its_tolerance_at_any_scale_within_the_budget() {
        let mut pts = Vec::new();
        // |a - 2b + c| = 2: one chord would miss by 0.5; two miss by 2 / (4 · 4) = 0.125.
        let (a, b, c) = ([0.0, 0.0], [1.0, 1.0], [2.0, 0.0]);
        assert!(quad(&mut pts, a, b, c, 0.25, &mut WorkBudget::new(100)).is_some());
        assert_eq!((pts.len(), pts[1]), (2, c), "two chords end at the curve's end");
        assert!(chord_error(a, b, c, &pts) <= 0.25, "{pts:?}");
        // A large curve needs more than 64 chords; each stays within the tolerance.
        let (a, b, c) = ([0.0, 0.0], [500.0, 1000.0], [1000.0, 0.0]);
        pts.clear();
        assert!(quad(&mut pts, a, b, c, 0.1, &mut WorkBudget::new(10_000)).is_some());
        assert!(pts.len() > 64 && chord_error(a, b, c, &pts) <= 0.1, "{} chords, error {}", pts.len(), chord_error(a, b, c, &pts));
        // A budget one short of the count refuses the curve before drawing any of it.
        let need = pts.len();
        pts.clear();
        assert!(quad(&mut pts, a, b, c, 0.1, &mut WorkBudget::new(need - 1)).is_none() && pts.is_empty(), "exhaustion fails cleanly");
    }
}
