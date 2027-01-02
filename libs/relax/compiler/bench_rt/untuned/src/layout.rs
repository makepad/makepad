// Layout of a tree of boxes: measure from the leaves up, then place from the root down.
struct Node {
    across: bool,
    grow: f32,
    gap: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    kids: Vec<Node>,
}

fn make(depth: u32, seed: &mut u32) -> Node {
    *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
    let r = *seed >> 16;
    let mut n = Node { across: r & 1 == 0, grow: (r % 3) as f32, gap: 2.0, x: 0.0, y: 0.0, w: 8.0 + (r % 50) as f32, h: 8.0 + (r % 20) as f32, kids: Vec::new() };
    if depth > 0 {
        for _ in 0..6 {
            n.kids.push(make(depth - 1, seed));
        }
    }
    n
}

fn measure(n: &mut Node) {
    if n.kids.is_empty() {
        return;
    }
    let mut along: f32 = 0.0;
    let mut cross: f32 = 0.0;
    let across = n.across;
    let gap = n.gap;
    for k in n.kids.iter_mut() {
        measure(k);
        if across {
            along = along + k.w + gap;
            cross = cross.max(k.h);
        } else {
            along = along + k.h + gap;
            cross = cross.max(k.w);
        }
    }
    if across {
        n.w = along;
        n.h = cross;
    } else {
        n.w = cross;
        n.h = along;
    }
}

fn place(n: &mut Node, x: f32, y: f32, extra: f32) {
    n.x = x;
    n.y = y;
    let mut grow: f32 = 0.0;
    for k in n.kids.iter() {
        grow += k.grow;
    }
    let share = if grow > 0.0 { extra / grow } else { 0.0 };
    let across = n.across;
    let gap = n.gap;
    let mut at = if across { x } else { y };
    for k in n.kids.iter_mut() {
        let more = k.grow * share;
        if across {
            k.w = k.w + more;
            place(k, at, y, more);
            at = at + k.w + gap;
        } else {
            k.h = k.h + more;
            place(k, x, at, more);
            at = at + k.h + gap;
        }
    }
}

fn total(n: &Node) -> f64 {
    let mut s = (n.x + n.w) as f64 + (n.y + n.h) as f64;
    for k in n.kids.iter() {
        s += total(k);
    }
    s
}

pub fn run() -> String {
    let mut seed: u32 = 7;
    let mut root = make(5, &mut seed);
    let mut s: f64 = 0.0;
    for i in 0..20 {
        measure(&mut root);
        place(&mut root, i as f32, 0.0, 100.0);
        s += total(&root);
    }
    format!("{}", s as i64)
}
