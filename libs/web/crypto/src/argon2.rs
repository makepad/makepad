//! Argon2d, Argon2i and Argon2id, version 0x13 (RFC 9106), over BLAKE2b (RFC 7693).

use crate::{CryptoError, Result, SubtleEngine};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Argon2Variant {
    D,
    I,
    Id,
}
impl Argon2Variant {
    pub fn name(self) -> &'static str {
        match self {
            Self::D => "Argon2d",
            Self::I => "Argon2i",
            Self::Id => "Argon2id",
        }
    }
}
pub struct Argon2Params {
    pub nonce: Vec<u8>,
    pub parallelism: u32,
    /// In KiB.
    pub memory: u32,
    pub passes: u32,
    pub secret: Vec<u8>,
    pub data: Vec<u8>,
}
impl Argon2Params {
    /// The most memory, in KiB, a page may ask for: a gibibyte.
    const MEMORY_LIMIT: u32 = 1 << 20;
    pub(crate) fn check(&self, length: usize) -> Result<()> {
        let ok = (1..1 << 24).contains(&self.parallelism)
            && self.passes != 0
            && u64::from(self.memory) >= 8 * u64::from(self.parallelism)
            && self.memory <= Self::MEMORY_LIMIT
            && length >= 4;
        ok.then_some(()).ok_or(CryptoError::OperationError("Invalid Argon2 parameters"))
    }
}

const IV: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];
const SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

/// Unkeyed BLAKE2b with a digest of 1 to 64 bytes.
fn blake2b(out: &mut [u8], parts: &[&[u8]]) {
    fn compress(h: &mut [u64; 8], block: &[u8; 128], count: u128, last: bool) {
        let m: [u64; 16] = core::array::from_fn(|i| u64::from_le_bytes(block[8 * i..8 * i + 8].try_into().unwrap()));
        let mut v: [u64; 16] = core::array::from_fn(|i| if i < 8 { h[i] } else { IV[i - 8] });
        v[12] ^= count as u64;
        v[13] ^= (count >> 64) as u64;
        if last {
            v[14] = !v[14];
        }
        for round in 0..12 {
            let s = &SIGMA[round % 10];
            for (i, [a, b, c, d]) in [
                [0, 4, 8, 12],
                [1, 5, 9, 13],
                [2, 6, 10, 14],
                [3, 7, 11, 15],
                [0, 5, 10, 15],
                [1, 6, 11, 12],
                [2, 7, 8, 13],
                [3, 4, 9, 14],
            ]
            .into_iter()
            .enumerate()
            {
                for (word, r1, r2) in [(m[s[2 * i]], 32, 24), (m[s[2 * i + 1]], 16, 63)] {
                    v[a] = v[a].wrapping_add(v[b]).wrapping_add(word);
                    v[d] = (v[d] ^ v[a]).rotate_right(r1);
                    v[c] = v[c].wrapping_add(v[d]);
                    v[b] = (v[b] ^ v[c]).rotate_right(r2);
                }
            }
        }
        for i in 0..8 {
            h[i] ^= v[i] ^ v[i + 8];
        }
    }
    let mut h = IV;
    h[0] ^= 0x01010000 ^ out.len() as u64;
    let mut block = [0; 128];
    let (mut used, mut count) = (0, 0u128);
    for &part in parts {
        let mut rest = part;
        while !rest.is_empty() {
            // A full block is compressed only once it is known not to be the last.
            if used == 128 {
                compress(&mut h, &block, count, false);
                used = 0;
            }
            let n = (128 - used).min(rest.len());
            block[used..used + n].copy_from_slice(&rest[..n]);
            rest = &rest[n..];
            used += n;
            count += n as u128;
        }
    }
    block[used..].fill(0);
    compress(&mut h, &block, count, true);
    for (chunk, word) in out.chunks_mut(8).zip(h) {
        chunk.copy_from_slice(&word.to_le_bytes()[..chunk.len()]);
    }
}
/// The variable-length hash H'.
fn long_hash(out: &mut [u8], parts: &[&[u8]]) {
    let length = (out.len() as u32).to_le_bytes();
    let mut input = vec![&length[..]];
    input.extend_from_slice(parts);
    if out.len() <= 64 {
        return blake2b(out, &input);
    }
    let mut v = [0; 64];
    blake2b(&mut v, &input);
    out[..32].copy_from_slice(&v[..32]);
    let mut at = 32;
    while out.len() - at > 64 {
        let previous = v;
        blake2b(&mut v, &[&previous]);
        out[at..at + 32].copy_from_slice(&v[..32]);
        at += 32;
    }
    blake2b(&mut out[at..], &[&v[..]]);
}

type Block = [u64; 128];

/// The compression function G: `out = P(x ^ y) ^ x ^ y`, or XORed into `out`.
fn mix(out: &mut Block, x: &Block, y: &Block, xor: bool) {
    fn g(v: &mut Block, a: usize, b: usize, c: usize, d: usize) {
        fn blamka(a: u64, b: u64) -> u64 {
            a.wrapping_add(b).wrapping_add(2u64.wrapping_mul(a & 0xffff_ffff).wrapping_mul(b & 0xffff_ffff))
        }
        v[a] = blamka(v[a], v[b]);
        v[d] = (v[d] ^ v[a]).rotate_right(32);
        v[c] = blamka(v[c], v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(24);
        v[a] = blamka(v[a], v[b]);
        v[d] = (v[d] ^ v[a]).rotate_right(16);
        v[c] = blamka(v[c], v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(63);
    }
    fn round(v: &mut Block, i: [usize; 16]) {
        g(v, i[0], i[4], i[8], i[12]);
        g(v, i[1], i[5], i[9], i[13]);
        g(v, i[2], i[6], i[10], i[14]);
        g(v, i[3], i[7], i[11], i[15]);
        g(v, i[0], i[5], i[10], i[15]);
        g(v, i[1], i[6], i[11], i[12]);
        g(v, i[2], i[7], i[8], i[13]);
        g(v, i[3], i[4], i[9], i[14]);
    }
    let r: Block = core::array::from_fn(|i| x[i] ^ y[i]);
    let mut z = r;
    for row in 0..8 {
        round(&mut z, core::array::from_fn(|i| row * 16 + i));
    }
    for column in 0..8 {
        round(&mut z, core::array::from_fn(|i| (i / 2) * 16 + 2 * column + i % 2));
    }
    for i in 0..128 {
        let value = z[i] ^ r[i];
        out[i] = if xor { out[i] ^ value } else { value };
    }
}

pub(crate) fn derive(
    engine: &SubtleEngine,
    variant: Argon2Variant,
    password: &[u8],
    p: &Argon2Params,
    length: usize,
) -> Result<Vec<u8>> {
    const SLICES: usize = 4;
    let lanes = p.parallelism as usize;
    let too_large = CryptoError::OperationError("Argon2 memory is not available");
    let blocks = (p.memory as usize / (SLICES * lanes)) * SLICES * lanes;
    let lane_length = blocks / lanes;
    let segment = lane_length / SLICES;
    let kind: u32 = match variant {
        Argon2Variant::D => 0,
        Argon2Variant::I => 1,
        Argon2Variant::Id => 2,
    };
    let mut h0 = [0; 64];
    let numbers = [p.parallelism, length as u32, p.memory, p.passes, 0x13, kind];
    let mut input: Vec<u8> = numbers.iter().flat_map(|n| n.to_le_bytes()).collect();
    for field in [password, &p.nonce, &p.secret, &p.data] {
        input.extend_from_slice(&(field.len() as u32).to_le_bytes());
        input.extend_from_slice(field);
    }
    blake2b(&mut h0, &[&input]);
    let mut memory: Vec<Block> = Vec::new();
    memory.try_reserve_exact(blocks).map_err(|_| too_large)?;
    memory.resize(blocks, [0; 128]);
    let load = |bytes: &[u8]| -> Block {
        core::array::from_fn(|i| u64::from_le_bytes(bytes[8 * i..8 * i + 8].try_into().unwrap()))
    };
    for lane in 0..lanes {
        for column in 0..2 {
            let mut bytes = [0; 1024];
            long_hash(&mut bytes, &[&h0, &(column as u32).to_le_bytes(), &(lane as u32).to_le_bytes()]);
            memory[lane * lane_length + column] = load(&bytes);
        }
    }
    let zero: Block = [0; 128];
    for pass in 0..p.passes as usize {
        for slice in 0..SLICES {
            for lane in 0..lanes {
                engine.check_active()?;
                let independent = kind == 1 || (kind == 2 && pass == 0 && slice < 2);
                let mut address_input = [0; 128];
                for (i, v) in [pass, lane, slice, blocks, p.passes as usize, kind as usize].into_iter().enumerate() {
                    address_input[i] = v as u64;
                }
                let mut addresses = [0; 128];
                let next_addresses = |input: &mut Block, out: &mut Block| {
                    input[6] += 1;
                    let mut first = [0; 128];
                    mix(&mut first, &zero, input, false);
                    mix(out, &zero, &first, false);
                };
                let start = if pass == 0 && slice == 0 { 2 } else { 0 };
                if independent && start != 0 {
                    next_addresses(&mut address_input, &mut addresses);
                }
                for index in start..segment {
                    let column = slice * segment + index;
                    let current = lane * lane_length + column;
                    let previous = lane * lane_length + (column + lane_length - 1) % lane_length;
                    let random = if independent {
                        if index % 128 == 0 {
                            next_addresses(&mut address_input, &mut addresses);
                        }
                        addresses[index % 128]
                    } else {
                        memory[previous][0]
                    };
                    let other =
                        if pass == 0 && slice == 0 { lane } else { (random >> 32) as usize % lanes };
                    // The blocks that may be referenced: all finished segments, and the
                    // finished part of this one when it is in the same lane.
                    let finished = if pass == 0 { slice * segment } else { lane_length - segment };
                    let area = if other == lane {
                        finished + index - 1
                    } else {
                        finished - usize::from(index == 0)
                    };
                    let j1 = random & 0xffff_ffff;
                    let x = (j1 * j1) >> 32;
                    let back = ((area as u64 * x) >> 32) as usize;
                    let relative = area - 1 - back;
                    let first = if pass == 0 { 0 } else { (slice + 1) % SLICES * segment };
                    let reference = other * lane_length + (first + relative) % lane_length;
                    let mut block = memory[current];
                    mix(&mut block, &memory[previous], &memory[reference], pass > 0);
                    memory[current] = block;
                }
            }
        }
    }
    let mut last = memory[lane_length - 1];
    for lane in 1..lanes {
        for (a, b) in last.iter_mut().zip(memory[lane * lane_length + lane_length - 1]) {
            *a ^= b;
        }
    }
    let bytes: Vec<u8> = last.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut out = vec![0; length];
    long_hash(&mut out, &[&bytes]);
    Ok(out)
}
