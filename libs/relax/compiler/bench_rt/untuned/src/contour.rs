// Contour lines of a height field (marching squares).
#[derive(Clone, Copy)]
struct Line {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

fn field(n: usize) -> Vec<f32> {
    let mut g: Vec<f32> = Vec::with_capacity(n * n);
    for y in 0..n {
        for x in 0..n {
            let (a, b) = (x as f32 - 90.0, y as f32 - 110.0);
            let (c, d) = (x as f32 - 200.0, y as f32 - 170.0);
            g.push(900.0 / (a * a + b * b + 40.0) + 700.0 / (c * c + d * d + 30.0));
        }
    }
    g
}

fn cut(a: f32, b: f32, level: f32) -> f32 {
    (level - a) / (b - a)
}

fn contours(g: &Vec<f32>, n: usize, level: f32, out: &mut Vec<Line>) {
    for y in 0..n - 1 {
        for x in 0..n - 1 {
            let a = g[y * n + x];
            let b = g[y * n + x + 1];
            let c = g[(y + 1) * n + x + 1];
            let d = g[(y + 1) * n + x];
            let mut code = 0;
            if a > level { code += 1; }
            if b > level { code += 2; }
            if c > level { code += 4; }
            if d > level { code += 8; }
            if code == 0 || code == 15 {
                continue;
            }
            let (fx, fy) = (x as f32, y as f32);
            let top = (fx + cut(a, b, level), fy);
            let right = (fx + 1.0, fy + cut(b, c, level));
            let bottom = (fx + cut(d, c, level), fy + 1.0);
            let left = (fx, fy + cut(a, d, level));
            let (p, q) = match code {
                1 | 14 => (left, top),
                2 | 13 => (top, right),
                3 | 12 => (left, right),
                4 | 11 => (right, bottom),
                6 | 9 => (top, bottom),
                _ => (left, bottom),
            };
            out.push(Line { x0: p.0, y0: p.1, x1: q.0, y1: q.1 });
        }
    }
}

pub fn run() -> String {
    let n = 300;
    let g = field(n);
    let mut out: Vec<Line> = Vec::new();
    for i in 0..20 {
        contours(&g, n, 0.05 + i as f32 * 0.02, &mut out);
    }
    let mut s: f64 = 0.0;
    for l in out.iter() {
        s += ((l.x1 - l.x0).abs() + (l.y1 - l.y0).abs()) as f64;
    }
    format!("{} {}", out.len(), (s * 100.0) as i64)
}
