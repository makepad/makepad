//! XXH64, the 64-bit hash whose low 32 bits are a Zstandard frame's content checksum.

const P1: u64 = 0x9E37_79B1_85EB_CA87;
const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const P3: u64 = 0x1656_67B1_9E37_79F9;
const P4: u64 = 0x85EB_CA77_C2B2_AE63;
const P5: u64 = 0x27D4_EB2F_1656_67C5;

#[inline]
fn round(acc: u64, input: u64) -> u64 {
    acc.wrapping_add(input.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1)
}

#[inline]
fn merge(acc: u64, v: u64) -> u64 {
    (acc ^ round(0, v)).wrapping_mul(P1).wrapping_add(P4)
}

#[inline]
fn u64_at(d: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(d[i..i + 8].try_into().unwrap())
}

pub fn xxh64(data: &[u8], seed: u64) -> u64 {
    let mut hash = Checksum::new(seed);
    hash.update(data);
    hash.finish()
}

/// A frame's checksum survives eviction of bytes outside the match window.
pub(super) struct Checksum {
    seed: u64,
    lanes: [u64; 4],
    len: u64,
    tail: [u8; 32],
}

impl Checksum {
    pub fn new(seed: u64) -> Self {
        Self {
            seed, len: 0, tail: [0; 32],
            lanes: [seed.wrapping_add(P1).wrapping_add(P2), seed.wrapping_add(P2), seed, seed.wrapping_sub(P1)],
        }
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        let used = self.len as usize % 32;
        self.len = self.len.wrapping_add(bytes.len() as u64);
        if used > 0 {
            let take = bytes.len().min(32 - used);
            self.tail[used..used + take].copy_from_slice(&bytes[..take]);
            if used + take < 32 { return; }
            stripe(&mut self.lanes, &self.tail);
            bytes = &bytes[take..];
        }
        let mut chunks = bytes.chunks_exact(32);
        for chunk in &mut chunks { stripe(&mut self.lanes, chunk); }
        let rest = chunks.remainder();
        self.tail[..rest.len()].copy_from_slice(rest);
    }

    pub fn finish(&self) -> u64 {
        let h = if self.len >= 32 {
            let [v1, v2, v3, v4] = self.lanes;
            let h = v1.rotate_left(1)
                .wrapping_add(v2.rotate_left(7))
                .wrapping_add(v3.rotate_left(12))
                .wrapping_add(v4.rotate_left(18));
            self.lanes.iter().copied().fold(h, merge)
        } else {
            self.seed.wrapping_add(P5)
        };
        finish(&self.tail[..self.len as usize % 32], h.wrapping_add(self.len))
    }
}

#[inline]
fn stripe(lanes: &mut [u64; 4], bytes: &[u8]) {
    for (i, lane) in lanes.iter_mut().enumerate() {
        *lane = round(*lane, u64_at(bytes, i * 8));
    }
}

fn finish(data: &[u8], mut h: u64) -> u64 {
    let len = data.len();
    let mut i = 0;
    while i + 8 <= len {
        h ^= round(0, u64_at(data, i));
        h = h.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        i += 8;
    }
    if i + 4 <= len {
        let k = u32::from_le_bytes(data[i..i + 4].try_into().unwrap()) as u64;
        h ^= k.wrapping_mul(P1);
        h = h.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        i += 4;
    }
    while i < len {
        h ^= (data[i] as u64).wrapping_mul(P5);
        h = h.rotate_left(11).wrapping_mul(P1);
        i += 1;
    }
    h ^= h >> 33;
    h = h.wrapping_mul(P2);
    h ^= h >> 29;
    h = h.wrapping_mul(P3);
    h ^ (h >> 32)
}
