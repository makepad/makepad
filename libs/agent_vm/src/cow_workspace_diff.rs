use super::*;

// ---- previews ----

/// Files above this size get a note instead of a text diff.
const PREVIEW_MAX_BYTES: u64 = 512 * 1024;
/// Lines of one preview; the rest is summed up in a last line.
const PREVIEW_MAX_LINES: usize = 400;

pub(super) struct Side {
    pub digest: Fingerprint,
    text: Result<String, String>,
    mode: Option<u32>,
    kind: paths::LeafKind,
}

/// Read each side once so the text displayed and the fingerprint approved
/// always describe the very same bytes and permission bits.
pub(super) fn read_side(path: &Path) -> io::Result<Side> {
    if fs::symlink_metadata(path)?.is_symlink() {
        let target = fs::read_link(path)?;
        return Ok(Side { digest: link_digest(&target), mode: None, kind: paths::LeafKind::Symlink,
            text: Ok(format!("symbolic link -> {}\n", target.display())) });
    }
    let file = open_regular(path)?;
    let mode = mode_of(&file.metadata()?);
    let mut preview = Vec::new();
    let mut len = 0u64;
    let digest = hash_file(file, Some(mode), |buf| {
        len += buf.len() as u64;
        if len <= PREVIEW_MAX_BYTES { preview.extend_from_slice(buf); }
    })?;
    let text = if len > PREVIEW_MAX_BYTES {
        Err(format!("large file ({len} bytes): no text preview"))
    } else if preview.contains(&0) {
        Err(format!("binary file ({len} bytes)"))
    } else {
        String::from_utf8(preview).map_err(|_| format!("binary file ({len} bytes)"))
    };
    Ok(Side { digest, mode, text, kind: paths::LeafKind::File })
}

pub(super) fn preview(old: Option<Side>, new: Option<Side>, rel: &Path) -> String {
    let old_mode = old.as_ref().and_then(|s| s.mode);
    let new_mode = new.as_ref().and_then(|s| s.mode);
    let kind = new.as_ref().map_or(paths::LeafKind::File, |side| side.kind);
    let risk = paths::classify_leaf_risk(rel, old_mode.unwrap_or(0) | new_mode.unwrap_or(0), kind);
    let approval = if risk == ApplyRisk::ExecutesOnHost { "ExecutesOnHost: requires per-file approval\n" } else { "" };
    let mode_diff = match (old_mode, new_mode) {
        (Some(a), Some(b)) if a != b => format!("old mode {a:04o}\nnew mode {b:04o}\n"),
        (None, Some(b)) if b & 0o111 != 0 => format!("new mode {b:04o}\n"),
        _ => String::new(),
    };
    let side = |s: Option<Side>| s.map_or_else(|| Ok(String::new()), |s| s.text);
    let name = rel.display();
    let (old_name, new_name) = (
        if old.is_some() { format!("a/{name}") } else { "/dev/null".to_string() },
        if new.is_some() { format!("b/{name}") } else { "/dev/null".to_string() },
    );
    match (side(old), side(new)) {
        (Ok(a), Ok(b)) => {
            let full = format!("{approval}{mode_diff}--- {old_name}\n+++ {new_name}\n{}", unified_diff(&a, &b, 3));
            let total = full.lines().count();
            if total <= PREVIEW_MAX_LINES {
                return full;
            }
            let mut cut: String = full.lines().take(PREVIEW_MAX_LINES).flat_map(|l| [l, "\n"]).collect();
            cut.push_str(&format!("... ({} more lines)\n", total - PREVIEW_MAX_LINES));
            cut
        }
        (Err(note), _) | (_, Err(note)) => format!("{approval}{mode_diff}--- {old_name}\n+++ {new_name}\n{note}\n"),
    }
}

/// Edits the line diff searches for before it falls back to "replace the
/// changed region whole": the search costs memory in the square of this.
const MAX_EDITS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Keep,
    Delete,
    Insert,
}

/// The shortest edit script from `a` to `b` (Myers), or delete-all then
/// insert-all when the two differ by more than [`MAX_EDITS`] lines.
fn edit_script(a: &[&str], b: &[&str]) -> Vec<Op> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let cap = ((n + m) as usize).min(MAX_EDITS) as isize;
    let offset = cap + 1;
    let mut v = vec![0isize; 2 * cap as usize + 3];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    'search: for d in 0..=cap {
        trace.push(v.clone());
        let mut k = -d;
        while k <= d {
            let idx = (offset + k) as usize;
            let mut x = if k == -d || (k != d && v[idx - 1] < v[idx + 1]) { v[idx + 1] } else { v[idx - 1] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if x >= n && y >= m {
                found = Some(d);
                break 'search;
            }
            k += 2;
        }
    }
    let Some(edits) = found else {
        let mut ops = vec![Op::Delete; a.len()];
        ops.extend(std::iter::repeat(Op::Insert).take(b.len()));
        return ops;
    };
    let mut ops = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (0..=edits).rev() {
        let v = &trace[d as usize];
        let k = x - y;
        let idx = (offset + k) as usize;
        let prev_k = if k == -d || (k != d && v[idx - 1] < v[idx + 1]) { k + 1 } else { k - 1 };
        let prev_x = v[(offset + prev_k) as usize];
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            ops.push(Op::Keep);
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            if x == prev_x {
                ops.push(Op::Insert);
                y -= 1;
            } else {
                ops.push(Op::Delete);
                x -= 1;
            }
        }
    }
    ops.reverse();
    ops
}

/// A unified diff of two texts (hunks only, no file header), with `context`
/// unchanged lines around each change. Empty when the texts are equal.
pub fn unified_diff(old: &str, new: &str, context: usize) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    // The common head and tail need no search.
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..].iter().rev().zip(b[head..].iter().rev()).take_while(|(x, y)| x == y).count();
    let mut ops = vec![Op::Keep; head];
    ops.extend(edit_script(&a[head..a.len() - tail], &b[head..b.len() - tail]));
    ops.extend(std::iter::repeat(Op::Keep).take(tail));

    // Each op with the line numbers (0-based) it stands at on both sides.
    let mut rows = Vec::with_capacity(ops.len());
    let (mut i, mut j) = (0, 0);
    for op in ops {
        rows.push((op, i, j));
        match op {
            Op::Keep => (i, j) = (i + 1, j + 1),
            Op::Delete => i += 1,
            Op::Insert => j += 1,
        }
    }
    let changes: Vec<usize> = (0..rows.len()).filter(|r| rows[*r].0 != Op::Keep).collect();
    let mut out = String::new();
    let mut c = 0;
    while c < changes.len() {
        // A hunk takes every change whose context touches the one before.
        let start = changes[c].saturating_sub(context);
        let mut last = changes[c];
        while c + 1 < changes.len() && changes[c + 1] <= last + 2 * context + 1 {
            c += 1;
            last = changes[c];
        }
        c += 1;
        let end = (last + context + 1).min(rows.len());
        let hunk = &rows[start..end];
        let old_count = hunk.iter().filter(|r| r.0 != Op::Insert).count();
        let new_count = hunk.iter().filter(|r| r.0 != Op::Delete).count();
        let (_, old_start, new_start) = hunk[0];
        // A side with no lines names the line before the hunk.
        let old_from = if old_count == 0 { old_start } else { old_start + 1 };
        let new_from = if new_count == 0 { new_start } else { new_start + 1 };
        out.push_str(&format!("@@ -{old_from},{old_count} +{new_from},{new_count} @@\n"));
        for (op, i, j) in hunk {
            let (mark, line) = match op {
                Op::Keep => (' ', a[*i]),
                Op::Delete => ('-', a[*i]),
                Op::Insert => ('+', b[*j]),
            };
            out.push(mark);
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

// ---- SHA-256 ----

/// SHA-256 (FIPS 180-4): the review gate's fingerprint has to resist a
/// sandbox that crafts files, so a checksum will not do.
pub(super) struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    filled: usize,
    length: u64,
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    pub(super) fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            block: [0; 64],
            filled: 0,
            length: 0,
        }
    }

    pub(super) fn update(&mut self, mut data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        while !data.is_empty() {
            let take = (64 - self.filled).min(data.len());
            self.block[self.filled..self.filled + take].copy_from_slice(&data[..take]);
            self.filled += take;
            data = &data[take..];
            if self.filled == 64 {
                self.compress();
                self.filled = 0;
            }
        }
    }

    fn compress(&mut self) {
        let mut w = [0u32; 64];
        for (i, word) in self.block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA256_K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (state, add) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *state = state.wrapping_add(add);
        }
    }

    pub(super) fn finish(mut self) -> [u8; 32] {
        let bits = self.length.wrapping_mul(8);
        self.update(&[0x80]);
        while self.filled != 56 {
            self.update(&[0]);
        }
        self.block[56..].copy_from_slice(&bits.to_be_bytes());
        self.compress();
        let mut out = [0u8; 32];
        for (chunk, word) in out.chunks_exact_mut(4).zip(self.state) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}
