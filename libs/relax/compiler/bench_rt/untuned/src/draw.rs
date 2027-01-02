// Fills vertex and index buffers for quads, as a draw batch does.
#[derive(Clone, Copy)]
struct Quad {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    color: u32,
}

#[derive(Clone, Copy)]
struct Vertex {
    x: f32,
    y: f32,
    u: f32,
    v: f32,
    color: u32,
}

struct Batch {
    vertices: Vec<Vertex>,
    indices: Vec<u32>,
}

fn fill(b: &mut Batch, quads: &Vec<Quad>, sx: f32, sy: f32) {
    for q in quads.iter() {
        let at = b.vertices.len() as u32;
        let (x0, y0) = (q.x * sx - 1.0, 1.0 - q.y * sy);
        let (x1, y1) = ((q.x + q.w) * sx - 1.0, 1.0 - (q.y + q.h) * sy);
        b.vertices.push(Vertex { x: x0, y: y0, u: 0.0, v: 0.0, color: q.color });
        b.vertices.push(Vertex { x: x1, y: y0, u: 1.0, v: 0.0, color: q.color });
        b.vertices.push(Vertex { x: x1, y: y1, u: 1.0, v: 1.0, color: q.color });
        b.vertices.push(Vertex { x: x0, y: y1, u: 0.0, v: 1.0, color: q.color });
        b.indices.push(at);
        b.indices.push(at + 1);
        b.indices.push(at + 2);
        b.indices.push(at);
        b.indices.push(at + 2);
        b.indices.push(at + 3);
    }
}

pub fn run() -> String {
    let mut quads: Vec<Quad> = Vec::new();
    for i in 0..5000 {
        quads.push(Quad { x: (i % 100) as f32, y: (i / 100) as f32, w: 0.5, h: 0.75, color: i as u32 });
    }
    let mut b = Batch { vertices: Vec::new(), indices: Vec::new() };
    let mut s: f64 = 0.0;
    for r in 0..40 {
        b.vertices.clear();
        b.indices.clear();
        fill(&mut b, &quads, 0.01, 0.02);
        let v = &b.vertices[r * 7 + 2];
        s += (v.x + v.y + v.u + v.v) as f64 + v.color as f64 + b.indices[r * 11 + 5] as f64;
    }
    format!("{} {} {}", b.vertices.len(), b.indices.len(), (s * 1000.0) as i64)
}
