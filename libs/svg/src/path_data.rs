//! SVG 2 path `d` attribute parser.
//! Parses M/L/H/V/C/S/Q/T/A/Z commands into `VectorPath` calls.
//! - Separate `last_cubic_ctrl` and `last_quad_ctrl` per SVG 2 §9.3.6–7.
//! - Strict stop-on-first-error per SVG 2 §9.5.4 (no skipping unknown characters).
//! - Exponent rollback on trailing `1e` / `1e+`.
//! - Rejects non-finite numbers (`NaN`, `inf`, `1e999`).
//! - Accurate `atan2` arc math with exact final endpoint snap.

use crate::path::VectorPath;
use std::f32::consts::PI;

pub fn parse_path_data(d: &str, path: &mut VectorPath) {
    let mut parser = PathDataParser::new(d);
    parser.parse(path);
}

/// Builds a path from SVG commands and numeric operands, using the same
/// relative coordinates, control points and arcs as `parse_path_data`.
/// Commands may contain repeated operand groups; arc flags must be 0 or 1.
pub struct PathDataBuilder {
    parser: PathDataParser<'static>,
}

impl Default for PathDataBuilder {
    fn default() -> Self {
        Self { parser: PathDataParser::new("") }
    }
}

impl PathDataBuilder {
    pub fn command(&mut self, command: u8, numbers: &[f32], path: &mut VectorPath) {
        let mut parser = PathDataParser {
            numbers: Some(numbers),
            pos: 0,
            ..self.parser
        };
        let _ = parser.dispatch_command(command, path);
        self.parser.cx = parser.cx;
        self.parser.cy = parser.cy;
        self.parser.sx = parser.sx;
        self.parser.sy = parser.sy;
        self.parser.last_cubic_ctrl = parser.last_cubic_ctrl;
        self.parser.last_quad_ctrl = parser.last_quad_ctrl;
        self.parser.last_cmd = parser.last_cmd;
    }
}

struct PathDataParser<'a> {
    data: &'a [u8],
    pos: usize,
    numbers: Option<&'a [f32]>,
    cx: f32,
    cy: f32,
    sx: f32,
    sy: f32,
    last_cubic_ctrl: Option<(f32, f32)>,
    last_quad_ctrl: Option<(f32, f32)>,
    last_cmd: u8,
}

impl<'a> PathDataParser<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            data: s.as_bytes(),
            pos: 0,
            numbers: None,
            cx: 0.0,
            cy: 0.0,
            sx: 0.0,
            sy: 0.0,
            last_cubic_ctrl: None,
            last_quad_ctrl: None,
            last_cmd: 0,
        }
    }

    fn skip_ws_and_commas(&mut self) {
        while self.pos < self.data.len() {
            let c = self.data[self.pos];
            if c.is_ascii_whitespace() || c == b',' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_number(&mut self) -> Option<f32> {
        if let Some(numbers) = self.numbers {
            let value = *numbers.get(self.pos)?;
            self.pos += 1;
            return value.is_finite().then_some(value);
        }
        self.skip_ws_and_commas();
        if self.pos >= self.data.len() {
            return None;
        }
        let start = self.pos;
        let mut has_digit = false;

        if self.pos < self.data.len() && (self.data[self.pos] == b'+' || self.data[self.pos] == b'-') {
            self.pos += 1;
        }
        while self.pos < self.data.len() && self.data[self.pos].is_ascii_digit() {
            has_digit = true;
            self.pos += 1;
        }
        if self.pos < self.data.len() && self.data[self.pos] == b'.' {
            self.pos += 1;
            while self.pos < self.data.len() && self.data[self.pos].is_ascii_digit() {
                has_digit = true;
                self.pos += 1;
            }
        }
        if !has_digit {
            self.pos = start;
            return None;
        }
        // Exponent with rollback if no exponent digits follow (e.g., trailing `1e` or `1e+`).
        if self.pos < self.data.len() && (self.data[self.pos] == b'e' || self.data[self.pos] == b'E') {
            let exp_mark = self.pos;
            self.pos += 1;
            if self.pos < self.data.len() && (self.data[self.pos] == b'+' || self.data[self.pos] == b'-') {
                self.pos += 1;
            }
            let mut exp_digits = false;
            while self.pos < self.data.len() && self.data[self.pos].is_ascii_digit() {
                exp_digits = true;
                self.pos += 1;
            }
            if !exp_digits {
                self.pos = exp_mark;
            }
        }
        let s = std::str::from_utf8(&self.data[start..self.pos]).ok()?;
        let val = s.parse::<f32>().ok()?;
        if !val.is_finite() {
            self.pos = start;
            return None;
        }
        Some(val)
    }

    fn parse_flag(&mut self) -> Option<bool> {
        if self.numbers.is_some() {
            return match self.parse_number()? {
                0.0 => Some(false),
                1.0 => Some(true),
                _ => None,
            };
        }
        self.skip_ws_and_commas();
        if self.pos >= self.data.len() {
            return None;
        }
        match self.data[self.pos] {
            b'0' => { self.pos += 1; Some(false) }
            b'1' => { self.pos += 1; Some(true) }
            _ => None,
        }
    }

    fn at_number_start(&self) -> bool {
        if let Some(numbers) = self.numbers {
            return self.pos < numbers.len();
        }
        let mut p = self.pos;
        while p < self.data.len() && (self.data[p].is_ascii_whitespace() || self.data[p] == b',') {
            p += 1;
        }
        let digit_at = |q: usize| self.data.get(q).is_some_and(u8::is_ascii_digit);
        match self.data.get(p) {
            Some(c) if c.is_ascii_digit() => true,
            Some(b'.') => digit_at(p + 1),
            Some(b'-' | b'+') => digit_at(p + 1) || (self.data.get(p + 1) == Some(&b'.') && digit_at(p + 2)),
            _ => false,
        }
    }

    /// Strict SVG 2 §9.5.4 parsing: stops at the first error and keeps all valid commands before it.
    fn parse(&mut self, path: &mut VectorPath) {
        while self.pos < self.data.len() {
            self.skip_ws_and_commas();
            if self.pos >= self.data.len() {
                break;
            }
            let c = self.data[self.pos];
            if c.is_ascii_alphabetic() {
                self.pos += 1;
                if !self.dispatch_command(c, path) {
                    break;
                }
            } else if self.at_number_start() && self.last_cmd != 0 {
                if self.last_cmd == b'Z' {
                    break;
                }
                let start = self.pos;
                if !self.dispatch_command(self.last_cmd, path) || self.pos == start {
                    break;
                }
            } else {
                // Unknown character or malformed token: stop immediately.
                break;
            }
        }
    }

    fn dispatch_command(&mut self, cmd: u8, path: &mut VectorPath) -> bool {
        let is_rel = cmd.is_ascii_lowercase();
        match cmd.to_ascii_uppercase() {
            b'M' => self.cmd_move_to(is_rel, path),
            b'L' => self.cmd_line_to(is_rel, path),
            b'H' => self.cmd_horizontal_line(is_rel, path),
            b'V' => self.cmd_vertical_line(is_rel, path),
            b'C' => self.cmd_cubic(is_rel, path),
            b'S' => self.cmd_smooth_cubic(is_rel, path),
            b'Q' => self.cmd_quadratic(is_rel, path),
            b'T' => self.cmd_smooth_quadratic(is_rel, path),
            b'A' => self.cmd_arc(is_rel, path),
            b'Z' => self.cmd_close(path),
            _ => false,
        }
    }

    fn cmd_move_to(&mut self, is_rel: bool, path: &mut VectorPath) -> bool {
        let (Some(mut x), Some(mut y)) = (self.parse_number(), self.parse_number()) else {
            return false;
        };
        if is_rel {
            x += self.cx;
            y += self.cy;
        }
        if !(x.is_finite() && y.is_finite()) {
            return false;
        }
        path.move_to(x, y);
        self.cx = x;
        self.cy = y;
        self.sx = x;
        self.sy = y;
        self.last_cubic_ctrl = None;
        self.last_quad_ctrl = None;
        self.last_cmd = if is_rel { b'l' } else { b'L' };

        while self.at_number_start() {
            let (Some(mut lx), Some(mut ly)) = (self.parse_number(), self.parse_number()) else {
                return false;
            };
            if is_rel {
                lx += self.cx;
                ly += self.cy;
            }
            if !(lx.is_finite() && ly.is_finite()) {
                return false;
            }
            path.line_to(lx, ly);
            self.cx = lx;
            self.cy = ly;
        }
        true
    }

    fn cmd_line_to(&mut self, is_rel: bool, path: &mut VectorPath) -> bool {
        let mut count = 0usize;
        while self.at_number_start() {
            let (Some(mut x), Some(mut y)) = (self.parse_number(), self.parse_number()) else {
                return false;
            };
            if is_rel {
                x += self.cx;
                y += self.cy;
            }
            if !(x.is_finite() && y.is_finite()) {
                return false;
            }
            path.line_to(x, y);
            self.cx = x;
            self.cy = y;
            self.last_cubic_ctrl = None;
            self.last_quad_ctrl = None;
            count += 1;
        }
        self.last_cmd = if is_rel { b'l' } else { b'L' };
        count > 0
    }

    fn cmd_horizontal_line(&mut self, is_rel: bool, path: &mut VectorPath) -> bool {
        let mut count = 0usize;
        while self.at_number_start() {
            let Some(mut x) = self.parse_number() else { return false };
            if is_rel {
                x += self.cx;
            }
            if !x.is_finite() {
                return false;
            }
            path.line_to(x, self.cy);
            self.cx = x;
            self.last_cubic_ctrl = None;
            self.last_quad_ctrl = None;
            count += 1;
        }
        self.last_cmd = if is_rel { b'h' } else { b'H' };
        count > 0
    }

    fn cmd_vertical_line(&mut self, is_rel: bool, path: &mut VectorPath) -> bool {
        let mut count = 0usize;
        while self.at_number_start() {
            let Some(mut y) = self.parse_number() else { return false };
            if is_rel {
                y += self.cy;
            }
            if !y.is_finite() {
                return false;
            }
            path.line_to(self.cx, y);
            self.cy = y;
            self.last_cubic_ctrl = None;
            self.last_quad_ctrl = None;
            count += 1;
        }
        self.last_cmd = if is_rel { b'v' } else { b'V' };
        count > 0
    }

    fn cmd_cubic(&mut self, is_rel: bool, path: &mut VectorPath) -> bool {
        let mut count = 0usize;
        while self.at_number_start() {
            let (Some(mut x1), Some(mut y1), Some(mut x2), Some(mut y2), Some(mut x), Some(mut y)) = (
                self.parse_number(),
                self.parse_number(),
                self.parse_number(),
                self.parse_number(),
                self.parse_number(),
                self.parse_number(),
            ) else {
                return false;
            };
            if is_rel {
                x1 += self.cx; y1 += self.cy;
                x2 += self.cx; y2 += self.cy;
                x += self.cx; y += self.cy;
            }
            if !(x1.is_finite() && y1.is_finite() && x2.is_finite() && y2.is_finite() && x.is_finite() && y.is_finite()) {
                return false;
            }
            path.bezier_to(x1, y1, x2, y2, x, y);
            self.last_cubic_ctrl = Some((x2, y2));
            self.last_quad_ctrl = None;
            self.cx = x;
            self.cy = y;
            count += 1;
        }
        self.last_cmd = if is_rel { b'c' } else { b'C' };
        count > 0
    }

    fn cmd_smooth_cubic(&mut self, is_rel: bool, path: &mut VectorPath) -> bool {
        let mut count = 0usize;
        while self.at_number_start() {
            let (Some(mut x2), Some(mut y2), Some(mut x), Some(mut y)) = (
                self.parse_number(),
                self.parse_number(),
                self.parse_number(),
                self.parse_number(),
            ) else {
                return false;
            };
            if is_rel {
                x2 += self.cx; y2 += self.cy;
                x += self.cx; y += self.cy;
            }
            let (x1, y1) = match self.last_cubic_ctrl {
                Some((lx, ly)) => (2.0 * self.cx - lx, 2.0 * self.cy - ly),
                None => (self.cx, self.cy),
            };
            if !(x1.is_finite() && y1.is_finite() && x2.is_finite() && y2.is_finite() && x.is_finite() && y.is_finite()) {
                return false;
            }
            path.bezier_to(x1, y1, x2, y2, x, y);
            self.last_cubic_ctrl = Some((x2, y2));
            self.last_quad_ctrl = None;
            self.cx = x;
            self.cy = y;
            count += 1;
        }
        self.last_cmd = if is_rel { b's' } else { b'S' };
        count > 0
    }

    fn cmd_quadratic(&mut self, is_rel: bool, path: &mut VectorPath) -> bool {
        let mut count = 0usize;
        while self.at_number_start() {
            let (Some(mut qx), Some(mut qy), Some(mut x), Some(mut y)) = (
                self.parse_number(),
                self.parse_number(),
                self.parse_number(),
                self.parse_number(),
            ) else {
                return false;
            };
            if is_rel {
                qx += self.cx; qy += self.cy;
                x += self.cx; y += self.cy;
            }
            if !(qx.is_finite() && qy.is_finite() && x.is_finite() && y.is_finite()) {
                return false;
            }
            path.quad_to(qx, qy, x, y);
            self.last_quad_ctrl = Some((qx, qy));
            self.last_cubic_ctrl = None;
            self.cx = x;
            self.cy = y;
            count += 1;
        }
        self.last_cmd = if is_rel { b'q' } else { b'Q' };
        count > 0
    }

    fn cmd_smooth_quadratic(&mut self, is_rel: bool, path: &mut VectorPath) -> bool {
        let mut count = 0usize;
        while self.at_number_start() {
            let (Some(mut x), Some(mut y)) = (self.parse_number(), self.parse_number()) else {
                return false;
            };
            if is_rel {
                x += self.cx;
                y += self.cy;
            }
            let (qx, qy) = match self.last_quad_ctrl {
                Some((lx, ly)) => (2.0 * self.cx - lx, 2.0 * self.cy - ly),
                None => (self.cx, self.cy),
            };
            if !(qx.is_finite() && qy.is_finite() && x.is_finite() && y.is_finite()) {
                return false;
            }
            path.quad_to(qx, qy, x, y);
            self.last_quad_ctrl = Some((qx, qy));
            self.last_cubic_ctrl = None;
            self.cx = x;
            self.cy = y;
            count += 1;
        }
        self.last_cmd = if is_rel { b't' } else { b'T' };
        count > 0
    }

    fn cmd_arc(&mut self, is_rel: bool, path: &mut VectorPath) -> bool {
        let mut count = 0usize;
        while self.at_number_start() {
            let (Some(rx), Some(ry), Some(x_rot), Some(large_arc), Some(sweep), Some(mut x), Some(mut y)) = (
                self.parse_number(),
                self.parse_number(),
                self.parse_number(),
                self.parse_flag(),
                self.parse_flag(),
                self.parse_number(),
                self.parse_number(),
            ) else {
                return false;
            };
            if is_rel {
                x += self.cx;
                y += self.cy;
            }
            if !(x.is_finite() && y.is_finite()) {
                return false;
            }
            arc_to_beziers(path, self.cx, self.cy, rx, ry, x_rot, large_arc, sweep, x, y);
            self.cx = x;
            self.cy = y;
            self.last_cubic_ctrl = None;
            self.last_quad_ctrl = None;
            count += 1;
        }
        self.last_cmd = if is_rel { b'a' } else { b'A' };
        count > 0
    }

    fn cmd_close(&mut self, path: &mut VectorPath) -> bool {
        path.close();
        self.cx = self.sx;
        self.cy = self.sy;
        self.last_cubic_ctrl = None;
        self.last_quad_ctrl = None;
        self.last_cmd = b'Z';
        true
    }
}

/// Converts an SVG elliptical arc to cubic Bezier curves from `(x1, y1)` to `(x2, y2)`.
/// Uses `atan2` angle math (preventing near-360° collapse) and snaps the final endpoint to exact `(x2, y2)`.
#[allow(clippy::too_many_arguments)]
pub fn arc_to_beziers(
    path: &mut VectorPath,
    x1: f32,
    y1: f32,
    mut rx: f32,
    mut ry: f32,
    x_rotation_deg: f32,
    large_arc: bool,
    sweep: bool,
    x2: f32,
    y2: f32,
) {
    if !(x1.is_finite() && y1.is_finite() && rx.is_finite() && ry.is_finite()
        && x_rotation_deg.is_finite() && x2.is_finite() && y2.is_finite())
    {
        return;
    }
    if (x1 - x2).abs() < 1e-6 && (y1 - y2).abs() < 1e-6 {
        return;
    }
    rx = rx.abs();
    ry = ry.abs();
    if rx < 1e-6 || ry < 1e-6 {
        path.line_to(x2, y2);
        return;
    }

    let phi = x_rotation_deg * PI / 180.0;
    let (sin_phi, cos_phi) = phi.sin_cos();

    let dx2 = (x1 - x2) * 0.5;
    let dy2 = (y1 - y2) * 0.5;
    let x1p = cos_phi * dx2 + sin_phi * dy2;
    let y1p = -sin_phi * dx2 + cos_phi * dy2;

    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;
    let mut rx2 = rx * rx;
    let mut ry2 = ry * ry;

    let lambda = x1p2 / rx2 + y1p2 / ry2;
    if !lambda.is_finite() {
        path.line_to(x2, y2);
        return;
    }
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
        rx2 = rx * rx;
        ry2 = ry * ry;
    }

    let num = (rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2).max(0.0);
    let den = rx2 * y1p2 + ry2 * x1p2;
    let sq = if den > 1e-10 { (num / den).sqrt() } else { 0.0 };
    let sign = if large_arc == sweep { -1.0 } else { 1.0 };
    let cxp = sign * sq * (rx * y1p / ry);
    let cyp = sign * sq * -(ry * x1p / rx);

    let mx = (x1 + x2) * 0.5;
    let my = (y1 + y2) * 0.5;
    let cx = cos_phi * cxp - sin_phi * cyp + mx;
    let cy = sin_phi * cxp + cos_phi * cyp + my;

    let (ux, uy) = ((x1p - cxp) / rx, (y1p - cyp) / ry);
    let (vx, vy) = ((-x1p - cxp) / rx, (-y1p - cyp) / ry);
    let theta1 = uy.atan2(ux);
    let between = (ux * vy - uy * vx).abs().atan2(ux * vx + uy * vy);
    let size = if large_arc { 2.0 * PI - between } else { between };
    let dtheta = if sweep { size } else { -size };
    if !dtheta.is_finite() {
        path.line_to(x2, y2);
        return;
    }

    let n_segs = ((dtheta.abs() / (PI * 0.5) - 1e-4).ceil() as usize).clamp(1, 8);
    let d_per_seg = dtheta / n_segs as f32;
    let k = (4.0 / 3.0) * (d_per_seg * 0.25).tan();

    for i in 0..n_segs {
        let a0 = theta1 + d_per_seg * i as f32;
        let a1 = a0 + d_per_seg;
        let (s0, c0) = a0.sin_cos();
        let (s1, c1) = a1.sin_cos();

        let (ep1x, ep1y) = (-rx * s0, ry * c0);
        let (ep2x, ep2y) = (-rx * s1, ry * c1);
        let (e1x, e1y) = (rx * c0, ry * s0);
        let (e2x, e2y) = (rx * c1, ry * s1);

        let q1x = cos_phi * (e1x + k * ep1x) - sin_phi * (e1y + k * ep1y) + cx;
        let q1y = sin_phi * (e1x + k * ep1x) + cos_phi * (e1y + k * ep1y) + cy;
        let q2x = cos_phi * (e2x - k * ep2x) - sin_phi * (e2y - k * ep2y) + cx;
        let q2y = sin_phi * (e2x - k * ep2x) + cos_phi * (e2y - k * ep2y) + cy;
        let (ex, ey) = if i + 1 == n_segs {
            (x2, y2)
        } else {
            (cos_phi * e2x - sin_phi * e2y + cx, sin_phi * e2x + cos_phi * e2y + cy)
        };
        if q1x.is_finite() && q1y.is_finite() && q2x.is_finite() && q2y.is_finite() && ex.is_finite() && ey.is_finite() {
            path.bezier_to(q1x, q1y, q2x, q2y, ex, ey);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::PathCmd;

    fn bounds(path: &VectorPath) -> [f32; 4] {
        let mut b = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
        let mut at = |x: f32, y: f32| b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
        for cmd in &path.cmds {
            match *cmd {
                PathCmd::MoveTo(x, y) | PathCmd::LineTo(x, y) => at(x, y),
                PathCmd::BezierTo(a, b, c, d, e, f) => { at(a, b); at(c, d); at(e, f); }
                _ => {}
            }
        }
        b
    }

    fn parsed(d: &str) -> VectorPath {
        let mut path = VectorPath::new();
        parse_path_data(d, &mut path);
        path
    }

    #[test]
    fn an_arc_ending_a_hair_before_its_start_is_nearly_the_whole_circle() {
        for end in ["-0.01 -160", "-0.0001 -160", "-0.000001 -160"] {
            let b = bounds(&parsed(&format!("M 0 -160 A 160 160 0 1 1 {end}")));
            assert!((b[0] + 160.0).abs() < 1.0 && (b[2] - 160.0).abs() < 1.0 && (b[3] - 160.0).abs() < 1.0, "{end}: {b:?}");
        }
        let b = bounds(&parsed("M 0 -160 A 160 160 0 1 0 0.01 -160"));
        assert!((b[0] + 160.0).abs() < 1.0 && (b[2] - 160.0).abs() < 1.0 && (b[3] - 160.0).abs() < 1.0, "{b:?}");
        let b = bounds(&parsed("M 0 -160 A 160 160 0 0 1 -0.01 -160"));
        assert!(b[3] - b[1] < 1.0, "a small arc over a hair stays a hair: {b:?}");
    }

    #[test]
    fn path_data_ends_at_its_first_error_and_keeps_what_came_before() {
        use PathCmd::{Close, LineTo, MoveTo};
        let kept = vec![MoveTo(0.0, 0.0), LineTo(5.0, 5.0), Close];
        assert_eq!(parsed("M0 0 L5 5 z1 L9 9").cmds, kept);
        assert_eq!(parsed("M0 0 L5 5 z 1 2").cmds, kept);
        assert_eq!(parsed("M0 0 L5 5 Z M1 1").cmds, [&kept[..], &[MoveTo(1.0, 1.0)]].concat());
        assert_eq!(parsed("M0 0 L5 5 -").cmds, kept[..2]);
        assert_eq!(parsed("M0 0 L5 5 .").cmds, kept[..2]);
        assert_eq!(parsed("M0 0 L5 5 +").cmds, kept[..2]);
        assert_eq!(parsed("M0 0 L5 5 ! L9 9").cmds, kept[..2], "unknown char stops parsing");
        assert_eq!(parsed("M0 0 L5 5 X 1 1 L9 9").cmds, kept[..2], "unknown command stops parsing");
        assert_eq!(parsed("M0 0 L-.5 +.5 L-5-5").cmds, vec![MoveTo(0.0, 0.0), LineTo(-0.5, 0.5), LineTo(-5.0, -5.0)]);
    }

    #[test]
    fn four_quarter_arcs_close_exactly_on_their_start() {
        let path = parsed("M 50 0 A 50 40 0 0 1 100 40 A 50 40 0 0 1 50 80 A 50 40 0 0 1 0 40 A 50 40 0 0 1 50 0 Z");
        let curves: Vec<_> = path.cmds.iter().filter_map(|c| if let PathCmd::BezierTo(.., x, y) = c { Some((*x, *y)) } else { None }).collect();
        assert_eq!(curves, vec![(100.0, 40.0), (50.0, 80.0), (0.0, 40.0), (50.0, 0.0)]);
    }
}
