//! Deterministic developer workloads. Each checksum consumes the computed output.
use std::hint::black_box;

pub(super) fn next(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

fn fold(h: u64, word: u64) -> u64 {
    h.rotate_left(11).wrapping_add(word).wrapping_mul(0x9e3779b185ebca87)
}

/// Backward-Euler capacitor stamps, resistor ladder and shunt Shockley diodes.
/// The ladder's CSR Jacobian is strictly diagonally dominant and tridiagonal:
/// eliminating its subdiagonal introduces no fill and needs no pivoting.
pub fn sparse_lu_newton() -> u64 {
    const N: usize = 192;
    let mut row = vec![0];
    let mut col = Vec::new();
    let mut diag = Vec::new();
    for i in 0..N {
        if i > 0 {
            col.push(i - 1);
        }
        diag.push(col.len());
        col.push(i);
        if i + 1 < N {
            col.push(i + 1);
        }
        row.push(col.len());
    }
    let mut a = vec![0.0; col.len()];
    let mut rhs = vec![0.0; N];
    let mut voltage = vec![0.0; N];
    let mut previous = voltage.clone();
    let mut h = 0;
    for tick in 0..192 {
        previous.copy_from_slice(&voltage);
        let drive = 0.25 + ((tick * 17) % 61) as f64 / 128.0;
        for _ in 0..4 {
            for i in 0..N {
                let v = voltage[i];
                let diode = 0.00005 * crate::deterministic_f64::exp(v * 20.0);
                let mut residual = 0.7 * (v - previous[i]) + 0.02 * v + diode - 0.00005;
                let mut slope = 0.72 + 20.0 * diode;
                if i % 19 == 0 {
                    residual += v - drive;
                    slope += 1.0;
                }
                for k in row[i]..row[i + 1] {
                    let j = col[k];
                    if j != i {
                        let g = 0.5 + (i.min(j) % 7) as f64 / 16.0;
                        a[k] = -g;
                        slope += g;
                        residual += g * (v - voltage[j]);
                    }
                }
                a[diag[i]] = slope;
                rhs[i] = -residual;
            }
            for i in 1..N {
                let l = a[row[i]] / a[diag[i - 1]];
                a[row[i]] = l;
                a[diag[i]] -= l * a[diag[i - 1] + 1];
                rhs[i] -= l * rhs[i - 1];
            }
            for i in (0..N).rev() {
                let upper = if i + 1 < N { a[diag[i] + 1] * rhs[i + 1] } else { 0.0 };
                rhs[i] = (rhs[i] - upper) / a[diag[i]];
                voltage[i] += rhs[i];
            }
        }
        for &v in &voltage {
            h = fold(h, v.to_bits());
        }
    }
    h
}

fn distance(p: [f64; 3]) -> f64 {
    let [x, y, z] = p;
    let sphere = ((x + 0.22) * (x + 0.22) + y * y + z * z).sqrt() - 0.74;
    let bx = (0.8 * x + 0.6 * z - 0.25).abs() - 0.49;
    let by = y.abs() - 0.49;
    let bz = (0.8 * z - 0.6 * x).abs() - 0.42;
    let cube = (bx.max(0.0).powi(2) + by.max(0.0).powi(2) + bz.max(0.0).powi(2)).sqrt() + bx.max(by).max(bz).min(0.0);
    let blend = (0.22 - (sphere - cube).abs()).max(0.0);
    let union = sphere.min(cube) - blend * blend / 0.88;
    union.max(0.25 - (x * x + z * z).sqrt())
}

fn grid_point(x: usize, y: usize, z: usize, offset: f64) -> [f64; 3] {
    [
        x as f64 / 12.0 - 1.0 + offset,
        y as f64 / 12.0 - 1.0,
        z as f64 / 12.0 - 1.0,
    ]
}

/// One regularized QEF vertex per sign-changing cell, using Hermite edge samples.
fn contour_tile(offset: f64) -> u64 {
    let mut field = vec![0.0; 25 * 25 * 25];
    for z in 0..25 {
        for y in 0..25 {
            for x in 0..25 {
                field[x + 25 * (y + 25 * z)] = distance(grid_point(x, y, z, offset));
            }
        }
    }
    let mut h = 0;
    for z in 0..24 {
        for y in 0..24 {
            for x in 0..24 {
                let index = x + 25 * (y + 25 * z);
                let mut corners = [0.0; 8];
                for c in 0..8 {
                    corners[c] = field[index + (c & 1) + 25 * ((c >> 1) & 1) + 625 * (c >> 2)];
                }
                if corners.iter().all(|&v| v >= 0.0) || corners.iter().all(|&v| v < 0.0) {
                    continue;
                }
                let origin = grid_point(x, y, z, offset);
                let mut m = [[0.0; 4]; 3];
                for j in 0..3 {
                    m[j][j] = 0.001;
                    m[j][3] = 0.001 * (origin[j] + 1.0 / 24.0);
                }
                for c in 0..8 {
                    for axis in 0..3 {
                        let bit = 1 << axis;
                        if c & bit != 0 {
                            continue;
                        }
                        let (v, w) = (corners[c], corners[c | bit]);
                        if (v < 0.0) == (w < 0.0) {
                            continue;
                        }
                        let mut p = grid_point(x + (c & 1), y + ((c >> 1) & 1), z + (c >> 2), offset);
                        p[axis] += (v / (v - w)) / 12.0;
                        let mut n = [0.0; 3];
                        for j in 0..3 {
                            let (mut l, mut r) = (p, p);
                            l[j] -= 0.0001;
                            r[j] += 0.0001;
                            n[j] = distance(r) - distance(l);
                        }
                        let norm = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt().max(1e-16);
                        for t in &mut n {
                            *t /= norm;
                        }
                        let plane = n[0] * p[0] + n[1] * p[1] + n[2] * p[2];
                        for i in 0..3 {
                            for j in 0..3 {
                                m[i][j] += n[i] * n[j];
                            }
                            m[i][3] += n[i] * plane;
                        }
                    }
                }
                for k in 0..3 {
                    for i in k + 1..3 {
                        let r = m[i][k] / m[k][k];
                        for j in k + 1..4 {
                            m[i][j] -= r * m[k][j];
                        }
                    }
                }
                let mut vertex = [0.0; 3];
                for i in (0..3).rev() {
                    let mut v = m[i][3];
                    for j in i + 1..3 {
                        v -= m[i][j] * vertex[j];
                    }
                    vertex[i] = v / m[i][i];
                }
                h = fold(h, index as u64);
                for v in vertex {
                    h = fold(h, v.to_bits());
                }
            }
        }
    }
    h
}

pub fn sdf_dual_contour() -> u64 {
    let mut h = 0;
    for tile in 0..7 {
        h = fold(h, contour_tile(black_box(tile as f64 / 32.0)));
    }
    h
}

// Two-sample polynomial band-limiting correction at a sawtooth discontinuity.
fn saw(p: f64, step: f64) -> f64 {
    let ramp = 2.0 * p - 1.0;
    if p < step {
        let t = p / step;
        ramp - (2.0 * t - t * t - 1.0)
    } else if p > 1.0 - step {
        let t = (p - 1.0) / step;
        ramp - (t * t + 2.0 * t + 1.0)
    } else {
        ramp
    }
}

struct Delay {
    data: Vec<f64>,
    at: usize,
}
impl Delay {
    fn new(len: usize) -> Self {
        Self {
            data: vec![0.0; len],
            at: 0,
        }
    }
    fn tick(&mut self, input: f64, feedback: f64, allpass: bool) -> f64 {
        let old = self.data[self.at];
        let next = input + feedback * old;
        self.data[self.at] = next;
        self.at += 1;
        if self.at == self.data.len() {
            self.at = 0;
        }
        if allpass {
            old - feedback * next
        } else {
            old
        }
    }
}

pub fn audio_dsp_synth() -> u64 {
    let mut phase = [0.0; 16];
    let mut env = [0.0; 16];
    let mut state = [[0.0; 2]; 16];
    let mut delays: Vec<_> = [1117, 1277, 1423, 1553, 1139, 1301, 1451, 1583, 173, 211]
        .iter()
        .map(|&n| Delay::new(n))
        .collect();
    let mut h = 0;
    for frame in 0..4096 {
        let mut mix = [0.0; 2];
        for v in 0..16 {
            let age = (frame + v * 73) % 4096;
            env[v] = if age < 128 {
                age as f64 / 128.0
            } else if age < 640 {
                0.65 + (640 - age) as f64 * (0.35 / 512.0)
            } else if age < 3072 {
                0.65
            } else {
                0.65 * (4096 - age) as f64 / 1024.0
            };
            // Oversample each nonlinear voice; decimate into the stereo bus.
            let step = (90 + 17 * v) as f64 / (48000.0 * 12.0);
            let mut voice = 0.0;
            for _ in 0..12 {
                let input = saw(phase[v], step) * env[v];
                phase[v] += step;
                if phase[v] >= 1.0 {
                    phase[v] -= 1.0;
                }
                // Transposed direct form II low-pass.
                let driven = input / (1.0 + 0.3 * input.abs());
                let filtered = 0.00015 * driven + state[v][0];
                state[v][0] = 0.00030 * driven + 1.962 * filtered + state[v][1];
                state[v][1] = 0.00015 * driven - 0.9626 * filtered;
                voice += filtered / 12.0;
            }
            let pan = (v + 1) as f64 / 17.0;
            mix[0] += voice * (1.0 - pan);
            mix[1] += voice * pan;
        }
        for ch in 0..2 {
            let mut wet = 0.0;
            for j in 0..4 {
                wet += delays[ch * 4 + j].tick(mix[ch], 0.72, false);
            }
            let out = mix[ch] + 0.125 * delays[8 + ch].tick(wet, 0.5, true);
            h = fold(h, out.to_bits());
        }
    }
    h
}

#[derive(Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}
impl Rect {
    fn clip(self, parent: Rect) -> Rect {
        let x = self.x.max(parent.x);
        let y = self.y.max(parent.y);
        Rect {
            x,
            y,
            w: ((self.x + self.w).min(parent.x + parent.w) - x).max(0),
            h: ((self.y + self.h).min(parent.y + parent.h) - y).max(0),
        }
    }
}

pub fn ui_draw_batch() -> u64 {
    const COUNT: usize = 2000;
    let root = Rect {
        x: 0,
        y: 0,
        w: 1536,
        h: 960,
    };
    let mut boxes = vec![root; COUNT];
    let mut clips = boxes.clone();
    let mut instances = Vec::with_capacity(COUNT);
    let mut h = 0;
    for frame in 0..36 {
        boxes[0].w = 1536 + frame;
        for parent in 0..COUNT {
            let first = parent * 5 + 1;
            if first >= COUNT {
                break;
            }
            let end = (first + 5).min(COUNT);
            let horizontal = (parent % 3) != 1;
            let pad = 1 + (parent % 3) as i32;
            let rect = boxes[parent];
            let extent = ((if horizontal { rect.w } else { rect.h }) - 2 * pad).max(0);
            let weight = |i: usize| (1 + i % 3) as i32;
            let total: i32 = (first..end).map(weight).sum();
            let mut offset = 0;
            let mut used = 0;
            for i in first..end {
                used += weight(i);
                let next = extent * used / total;
                let length = next - offset;
                boxes[i] = if horizontal {
                    Rect {
                        x: rect.x + pad + offset,
                        y: rect.y + pad,
                        w: length,
                        h: (rect.h - 2 * pad).max(0),
                    }
                } else {
                    Rect {
                        x: rect.x + pad,
                        y: rect.y + pad + offset,
                        w: (rect.w - 2 * pad).max(0),
                        h: length,
                    }
                };
                clips[i] = boxes[i].clip(clips[parent]);
                offset = next;
            }
        }
        instances.clear();
        for i in 0..COUNT {
            let r = boxes[i];
            let clip = clips[i];
            if clip.w == 0 || clip.h == 0 {
                continue;
            }
            let material = (i * 13 + i / 11) % 23;
            let layer = i % 7;
            let radius = (i % 6) as i32;
            instances.push((
                (layer, material, i),
                [
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    clip.x,
                    clip.y,
                    clip.w,
                    clip.h,
                    radius.min(r.w / 2).min(r.h / 2),
                    (i as u32).wrapping_mul(0x1020307) as i32,
                ],
            ));
        }
        instances.sort_unstable_by_key(|e| e.0);
        let mut batch = (usize::MAX, usize::MAX);
        for &((z, mat, _), words) in &instances {
            if batch != (z, mat) {
                batch = (z, mat);
                h = fold(h, ((z << 8) | mat) as u64);
            }
            for word in words {
                h = fold(h, word as u32 as u64);
            }
        }
    }
    h
}

#[derive(Clone, Copy)]
struct Event {
    clock: u32,
    actor: u32,
    key: u32,
    value: u64,
}

pub fn crdt_log_fold() -> u64 {
    const N: usize = 10_000;
    let mut rng = 1987;
    let mut events = Vec::with_capacity(N);
    let mut children = vec![Vec::new(); N];
    let mut pending = vec![0u8; N];
    // Each replica keeps a causal head; a merge optionally observes one other head.
    let mut heads = [N; 16];
    for i in 0..N {
        let bits = next(&mut rng);
        let actor = bits as usize & 15;
        let other = (bits >> 8) as usize & 15;
        let mut clock = 0;
        for (j, parent) in [heads[actor], heads[other]].iter().copied().enumerate() {
            if parent == N || (j == 1 && parent == heads[actor]) {
                continue;
            }
            let e: Event = events[parent];
            clock = clock.max(e.clock);
            children[parent].push(i);
            pending[i] += 1;
        }
        events.push(Event {
            clock: clock + 1,
            actor: actor as u32,
            key: ((bits >> 16) % 2048) as u32,
            value: bits,
        });
        heads[actor] = i;
    }
    let mut converged = 0;
    for replica in 0..16 {
        let mut pending = pending.clone();
        let mut ready: std::collections::VecDeque<_> = (0..N).rev().filter(|&i| pending[i] == 0).collect();
        type Index = std::collections::HashMap<
            u32,
            Event,
            std::hash::BuildHasherDefault<std::collections::hash_map::DefaultHasher>,
        >;
        let mut fields = Index::default();
        let mut count = 0;
        while let Some(i) = if replica & 1 == 0 {
            ready.pop_front()
        } else {
            ready.pop_back()
        } {
            count += 1;
            let e = events[i];
            let current = fields.entry(e.key).or_insert(e);
            if (e.clock, e.actor) > (current.clock, current.actor) {
                *current = e;
            }
            for &j in &children[i] {
                pending[j] -= 1;
                if pending[j] == 0 {
                    ready.push_back(j);
                }
            }
        }
        assert_eq!(count, N);
        let mut h = 0;
        // Read in entity/field order, independent of the hash table layout.
        for key in 0..2048 {
            if let Some(e) = fields.get(&key) {
                h = fold(fold(h, e.value), ((e.clock as u64) << 32) | e.actor as u64);
            }
        }
        if replica > 0 {
            assert_eq!(h, converged);
        }
        converged = h;
    }
    converged
}

enum Json {
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    Array(Vec<usize>),
    Object(Vec<(String, usize)>),
}
struct Parser<'a> {
    text: &'a str,
    pos: usize,
    arena: Vec<Json>,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> u8 {
        self.text.as_bytes().get(self.pos).copied().unwrap_or(0)
    }
    fn take(&mut self, b: u8) -> bool {
        if self.peek() != b {
            return false;
        }
        self.pos += 1;
        true
    }
    fn space(&mut self) {
        while matches!(self.peek(), b' ' | b'\r' | b'\n' | b'\t') {
            self.pos += 1;
        }
    }
    fn hex(&mut self) -> Option<u32> {
        let mut value = 0;
        for _ in 0..4 {
            value = 16 * value + (self.peek() as char).to_digit(16)?;
            self.pos += 1;
        }
        Some(value)
    }
    fn string(&mut self) -> Option<String> {
        if !self.take(b'"') {
            return None;
        }
        let mut out = String::new();
        let mut start = self.pos;
        loop {
            match self.peek() {
                0..=31 => return None,
                b'"' => {
                    out.push_str(&self.text[start..self.pos]);
                    self.pos += 1;
                    return Some(out);
                }
                b'\\' => {
                    out.push_str(&self.text[start..self.pos]);
                    self.pos += 1;
                    let escape = self.peek();
                    self.pos += 1;
                    out.push(match escape {
                        b'"' | b'/' | b'\\' => escape as char,
                        b'b' => '\x08',
                        b'f' => '\x0c',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let mut c = self.hex()?;
                            if (0xd800..=0xdbff).contains(&c) {
                                if !self.take(b'\\') || !self.take(b'u') {
                                    return None;
                                }
                                let lo = self.hex()?;
                                if !(0xdc00..=0xdfff).contains(&lo) {
                                    return None;
                                }
                                c = 0x10000 + ((c - 0xd800) << 10) + lo - 0xdc00;
                            }
                            char::from_u32(c)?
                        }
                        _ => return None,
                    });
                    start = self.pos;
                }
                _ => self.pos += 1,
            }
        }
    }
    fn digits(&mut self) -> bool {
        let start = self.pos;
        while self.peek().is_ascii_digit() {
            self.pos += 1;
        }
        self.pos != start
    }
    fn value(&mut self) -> Option<usize> {
        self.space();
        let node = match self.peek() {
            b'[' => {
                self.pos += 1;
                self.space();
                let mut items = Vec::new();
                if !self.take(b']') {
                    loop {
                        items.push(self.value()?);
                        self.space();
                        if self.take(b']') {
                            break;
                        }
                        if !self.take(b',') {
                            return None;
                        }
                    }
                }
                Json::Array(items)
            }
            b'{' => {
                self.pos += 1;
                self.space();
                let mut fields = Vec::new();
                if !self.take(b'}') {
                    loop {
                        self.space();
                        let key = self.string()?;
                        self.space();
                        if !self.take(b':') {
                            return None;
                        }
                        fields.push((key, self.value()?));
                        self.space();
                        if self.take(b'}') {
                            break;
                        }
                        if !self.take(b',') {
                            return None;
                        }
                    }
                }
                Json::Object(fields)
            }
            b'"' => Json::Text(self.string()?),
            b'n' | b't' | b'f' => {
                let (literal, v) = match self.peek() {
                    b'n' => ("null", Json::Null),
                    b't' => ("true", Json::Bool(true)),
                    _ => ("false", Json::Bool(false)),
                };
                if !self.text[self.pos..].starts_with(literal) {
                    return None;
                }
                self.pos += literal.len();
                v
            }
            b'-' | b'0'..=b'9' => {
                let start = self.pos;
                self.take(b'-');
                if !self.take(b'0') && !self.digits() {
                    return None;
                }
                if self.take(b'.') && !self.digits() {
                    return None;
                }
                if self.take(b'e') || self.take(b'E') {
                    if !self.take(b'+') {
                        self.take(b'-');
                    }
                    if !self.digits() {
                        return None;
                    }
                }
                Json::Number(self.text[start..self.pos].parse().ok()?)
            }
            _ => return None,
        };
        let id = self.arena.len();
        self.arena.push(node);
        Some(id)
    }
}

fn walk(arena: &[Json], id: usize, h: u64) -> u64 {
    match &arena[id] {
        Json::Null => fold(h, 0),
        Json::Bool(v) => fold(h, 1 + *v as u64),
        Json::Number(n) => fold(h, n.to_bits()),
        Json::Text(s) => s.bytes().fold(h, |a, b| fold(a, b as u64)),
        Json::Array(items) => items.iter().fold(fold(h, 3), |a, i| walk(arena, *i, a)),
        Json::Object(fields) => fields.iter().fold(fold(h, 4), |a, (key, i)| {
            let tag = key.bytes().fold(a, |b, c| fold(b, c as u64));
            walk(arena, *i, tag)
        }),
    }
}

pub fn json_ast_walk() -> u64 {
    let mut text = String::from("[");
    for i in 0..5600 {
        if i > 0 {
            text.push(',');
        }
        text.push_str(r#"{"name":"bus\n\u03bb\uD834\uDD1E","id":"#);
        text.push_str(&i.to_string());
        text.push_str(r#","data":[-12.5e-2,true,null,{"active":false}]}"#);
    }
    text.push(']');
    let mut parser = Parser {
        text: black_box(&text),
        pos: 0,
        arena: Vec::new(),
    };
    let root = parser.value().expect("valid generated JSON");
    parser.space();
    assert_eq!(parser.pos, text.len());
    walk(&parser.arena, root, 0)
}
