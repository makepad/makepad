//! Integer lattice hashes and periodic gradient noise. Every value comes from
//! integer arithmetic and basic f32 operations, so two devices given one seed
//! make identical bytes.

pub fn hash(x: i32, y: i32, s: u32) -> u32 {
    let mut h = (x as u32).wrapping_mul(0x8da6_b343) ^ (y as u32).wrapping_mul(0xd816_3841) ^ s.wrapping_mul(0xcb1a_b31f) ^ 0x9e37_79b9;
    h ^= h >> 15;
    h = h.wrapping_mul(0x2c1b_3c6d);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297a_2d39);
    h ^ (h >> 15)
}
/// Uniform 0..1 from a lattice point.
pub fn rnd(x: i32, y: i32, s: u32) -> f32 { (hash(x, y, s) >> 8) as f32 * (1.0 / 16_777_216.0) }
/// `v` wrapped onto the period `p`. Lattice indices are almost always within
/// one period of the tile (0..p, plus a neighbour), where a compare replaces
/// the integer division `rem_euclid` pays on every noise corner.
#[inline]
pub fn wrap(v: i32, p: i32) -> i32 {
    let p = p.max(1);
    if v >= 0 && v < p { v } else if v < 0 && v >= -p { v + p } else if v >= p && v < 2 * p { v - p } else { v.rem_euclid(p) }
}

/// Sixteen unit gradients (literal constants: no transcendental at runtime).
pub const GRAD: [[f32; 2]; 16] = [
    [1.0, 0.0], [0.92388, 0.38268], [0.70711, 0.70711], [0.38268, 0.92388],
    [0.0, 1.0], [-0.38268, 0.92388], [-0.70711, 0.70711], [-0.92388, 0.38268],
    [-1.0, 0.0], [-0.92388, -0.38268], [-0.70711, -0.70711], [-0.38268, -0.92388],
    [0.0, -1.0], [0.38268, -0.92388], [0.70711, -0.70711], [0.92388, -0.38268],
];
pub fn fade(t: f32) -> f32 { t * t * t * (t * (t * 6.0 - 15.0) + 10.0) }
pub fn lerp(a: f32, b: f32, t: f32) -> f32 { a + (b - a) * t }

/// Gradient noise at tile coordinates (u, v) with a lattice of `p` cells per
/// tile, roughly -1..1, periodic on the tile.
pub fn gnoise(u: f32, v: f32, p: i32, s: u32) -> f32 { gnoise_xy(u, v, p, p, s) }
/// Anisotropic gradient noise: `px` cells across U, `py` down V (brushed
/// metal, grass blades, wood fibre). Still periodic on the tile.
pub fn gnoise_xy(u: f32, v: f32, px: i32, py: i32, s: u32) -> f32 {
    let (x, y) = (u * px as f32, v * py as f32);
    let (xf, yf) = (x.floor(), y.floor());
    let (tx, ty) = (x - xf, y - yf);
    let (xi, yi) = (xf as i32, yf as i32);
    // Each lattice column and row wrapped once (not once per corner).
    let (x0, y0) = (wrap(xi, px), wrap(yi, py));
    let (x1, y1) = (if x0 + 1 >= px.max(1) { 0 } else { x0 + 1 }, if y0 + 1 >= py.max(1) { 0 } else { y0 + 1 });
    let g = |ix: i32, iy: i32, dx: f32, dy: f32| {
        let d = GRAD[(hash(ix, iy, s) & 15) as usize];
        d[0] * dx + d[1] * dy
    };
    let (a, b) = (g(x0, y0, tx, ty), g(x1, y0, tx - 1.0, ty));
    let (c, d) = (g(x0, y1, tx, ty - 1.0), g(x1, y1, tx - 1.0, ty - 1.0));
    let (fx, fy) = (fade(tx), fade(ty));
    lerp(lerp(a, b, fx), lerp(c, d, fx), fy) * 1.414
}
/// A builder noise row uses the same lattice corners for every pixel in a
/// cell. Hash each corner once per row; retain gnoise's arithmetic order.
pub struct GradientRow {
    p: i32,
    ty: f32,
    fy: f32,
    gradients: Vec<[[f32; 2]; 2]>,
}
impl GradientRow {
    pub fn new(v: f32, p: i32, seed: u32) -> Self {
        let y = v * p as f32;
        let yf = y.floor();
        let ty = y - yf;
        let y0 = wrap(yf as i32, p);
        let y1 = if y0 + 1 >= p.max(1) { 0 } else { y0 + 1 };
        let gradients = (0..p.max(1)).map(|x| [GRAD[(hash(x, y0, seed) & 15) as usize], GRAD[(hash(x, y1, seed) & 15) as usize]]).collect();
        Self { p, ty, fy: fade(ty), gradients }
    }
    pub fn sample(&self, u: f32) -> f32 {
        let x = u * self.p as f32;
        let xf = x.floor();
        let tx = x - xf;
        let x0 = wrap(xf as i32, self.p) as usize;
        let x1 = if x0 + 1 >= self.gradients.len() { 0 } else { x0 + 1 };
        let [a, c] = self.gradients[x0];
        let [b, d] = self.gradients[x1];
        let dot = |g: [f32; 2], dx, dy| g[0] * dx + g[1] * dy;
        lerp(lerp(dot(a, tx, self.ty), dot(b, tx - 1.0, self.ty), fade(tx)),
            lerp(dot(c, tx, self.ty - 1.0), dot(d, tx - 1.0, self.ty - 1.0), fade(tx)), self.fy) * 1.414
    }
}

/// A 0..1 value as a byte, rounded to the nearest.
pub fn q8(v: f32) -> u8 { (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8 }
