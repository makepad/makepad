//! Allocation-free password and key derivation. Argon2id v1.3 processes the lanes
//! sequentially within each slice and uses only caller-owned memory for its matrix.
#![deny(unsafe_code)]

use crate::{aead::wipe_bytes, hal::HalError, ota::Sha256};
use core::sync::atomic::{compiler_fence, AtomicU64, Ordering};

pub(crate) fn hmac_parts(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    hmac_stream(key, |h| {
        for p in parts {
            h.update(p);
        }
    })
}

pub(crate) fn hmac_stream(key: &[u8], feed: impl FnOnce(&mut Sha256)) -> [u8; 32] {
    hmac_finish(hmac_start(key), feed)
}

/// The inner and outer hashes, each past its key block.
fn hmac_start(key: &[u8]) -> [Sha256; 2] {
    let mut pad = [0; 64];
    if key.len() > pad.len() {
        pad[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        pad[..key.len()].copy_from_slice(key);
    }
    for b in &mut pad {
        *b ^= 0x36;
    }
    let mut inner = Sha256::new();
    inner.update(&pad);
    for b in &mut pad {
        *b ^= 0x36 ^ 0x5c;
    }
    let mut outer = Sha256::new();
    outer.update(&pad);
    wipe_bytes(&mut pad);
    [inner, outer]
}

fn hmac_finish([mut inner, mut outer]: [Sha256; 2], feed: impl FnOnce(&mut Sha256)) -> [u8; 32] {
    feed(&mut inner);
    let mut digest = inner.finalize();
    outer.update(&digest);
    wipe_bytes(&mut digest);
    outer.finalize()
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    hmac_parts(key, &[data])
}

/// RFC 5869 limits the output to 255 SHA-256 blocks.
pub fn hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8], out: &mut [u8]) {
    assert!(out.len() <= 255 * 32);
    let mut prk = hmac_sha256(salt, ikm);
    let mut previous = [0; 32];
    for (i, dst) in out.chunks_mut(32).enumerate() {
        let start = if i == 0 { &[][..] } else { &previous[..] };
        previous = hmac_parts(&prk, &[start, info, &[(i + 1) as u8]]);
        dst.copy_from_slice(&previous[..dst.len()]);
    }
    wipe_bytes(&mut previous);
    wipe_bytes(&mut prk);
}

/// RFC 8018 requires a positive iteration count and a 32-bit block index. The password is hashed
/// once, so an iteration costs two SHA-256 blocks.
pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    assert!(iterations != 0 && out.len().div_ceil(32) <= u32::MAX as usize);
    let start = hmac_start(password);
    for (i, dst) in out.chunks_mut(32).enumerate() {
        let mut u = hmac_finish(start.clone(), |h| {
            h.update(salt);
            h.update(&((i + 1) as u32).to_be_bytes());
        });
        dst.copy_from_slice(&u[..dst.len()]);
        for _ in 1..iterations {
            u = hmac_finish(start.clone(), |h| h.update(&u));
            for (b, x) in dst.iter_mut().zip(&u) {
                *b ^= x;
            }
        }
        wipe_bytes(&mut u);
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

const QUARTERS: [[usize; 4]; 8] = [
    [0, 4, 8, 12],
    [1, 5, 9, 13],
    [2, 6, 10, 14],
    [3, 7, 11, 15],
    [0, 5, 10, 15],
    [1, 6, 11, 12],
    [2, 7, 8, 13],
    [3, 4, 9, 14],
];

struct Blake2b {
    state: [u64; 8],
    count: u128,
    buffer: [u8; 128],
    used: usize,
}

impl Blake2b {
    fn new(len: usize) -> Self {
        let mut state = IV;
        state[0] ^= 0x01010000 | len as u64;
        Self { state, count: 0, buffer: [0; 128], used: 0 }
    }

    fn compress(&mut self, last: bool) {
        self.count += self.used as u128;
        let words = self.buffer.as_chunks::<8>().0;
        let mut v = [0; 16];
        v[..8].copy_from_slice(&self.state);
        v[8..].copy_from_slice(&IV);
        v[12] ^= self.count as u64;
        v[13] ^= (self.count >> 64) as u64;
        if last {
            v[14] = !v[14];
        }
        for round in 0..12 {
            let sigma = &SIGMA[round % 10];
            for (j, &[a, b, c, d]) in QUARTERS.iter().enumerate() {
                let x = u64::from_le_bytes(words[sigma[j * 2]]);
                let y = u64::from_le_bytes(words[sigma[j * 2 + 1]]);
                v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
                v[d] = (v[d] ^ v[a]).rotate_right(32);
                v[c] = v[c].wrapping_add(v[d]);
                v[b] = (v[b] ^ v[c]).rotate_right(24);
                v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
                v[d] = (v[d] ^ v[a]).rotate_right(16);
                v[c] = v[c].wrapping_add(v[d]);
                v[b] = (v[b] ^ v[c]).rotate_right(63);
            }
        }
        for i in 0..8 {
            self.state[i] ^= v[i] ^ v[i + 8];
        }
    }

    fn update(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if self.used == 128 {
                self.compress(false);
                self.used = 0;
            }
            let n = bytes.len().min(128 - self.used);
            self.buffer[self.used..self.used + n].copy_from_slice(&bytes[..n]);
            self.used += n;
            bytes = &bytes[n..];
        }
    }

    fn finish(mut self) -> [u8; 64] {
        self.buffer[self.used..].fill(0);
        self.compress(true);
        let mut digest = [0; 64];
        for (dst, word) in digest.chunks_exact_mut(8).zip(&self.state) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
        wipe_bytes(&mut self.buffer);
        wipe_words(&mut self.state);
        digest
    }
}

// H' for a 1024-byte initial matrix block (RFC 9106 section 3.3).
fn initial_block(h0: &[u8; 64], index: u32, lane: u32, block: &mut Block) {
    let mut hash = Blake2b::new(64);
    for part in [&1024u32.to_le_bytes()[..], h0, &index.to_le_bytes(), &lane.to_le_bytes()] {
        hash.update(part);
    }
    let mut digest = hash.finish();
    for (i, words) in block.chunks_exact_mut(4).enumerate() {
        // First 32 bytes of V1 .. V30; both halves of V31.
        if (1..=30).contains(&i) {
            let mut next = Blake2b::new(64);
            next.update(&digest);
            digest = next.finish();
        }
        let offset = if i == 31 { 32 } else { 0 };
        for (w, bytes) in words.iter_mut().zip(digest[offset..].as_chunks::<8>().0) {
            *w = u64::from_le_bytes(*bytes);
        }
    }
    wipe_bytes(&mut digest);
}

type Block = [u64; 128];

fn wipe_words(words: &mut [u64]) {
    for w in words {
        AtomicU64::from_mut(w).store(0, Ordering::Release);
    }
    compiler_fence(Ordering::SeqCst);
}

#[inline]
fn blamka(a: u64, b: u64) -> u64 {
    let low_product = u64::from(a as u32) * u64::from(b as u32);
    a.wrapping_add(b).wrapping_add(low_product << 1)
}

fn permute(v: &mut [u64; 16]) {
    for [a, b, c, d] in QUARTERS {
        v[a] = blamka(v[a], v[b]);
        v[d] = (v[d] ^ v[a]).rotate_right(32);
        v[c] = blamka(v[c], v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(24);
        v[a] = blamka(v[a], v[b]);
        v[d] = (v[d] ^ v[a]).rotate_right(16);
        v[c] = blamka(v[c], v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(63);
    }
}

fn compress(x: &Block, y: &Block, result: &mut Block) {
    for i in 0..128 {
        result[i] = x[i] ^ y[i];
    }
    for row in result.as_chunks_mut::<16>().0 {
        permute(row);
    }
    for column in 0..8 {
        let index = |j: usize| (j / 2) * 16 + column * 2 + j % 2;
        let mut v = core::array::from_fn(|j| result[index(j)]);
        permute(&mut v);
        for (j, word) in v.into_iter().enumerate() {
            result[index(j)] = word;
        }
    }
    for i in 0..128 {
        result[i] ^= x[i] ^ y[i];
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Argon2Params {
    pub mem_kib: u32,
    pub iterations: u32,
    pub lanes: u32,
}

impl Argon2Params {
    pub const WORKSTATION: Self = Self { mem_kib: 32_768, iterations: 3, lanes: 1 };
    pub const EMBEDDED: Self = Self { mem_kib: 8_192, iterations: 3, lanes: 1 };

    /// RFC 9106 rounds the matrix down to four equal segments per lane.
    pub const fn workspace_u64_len(&self) -> usize {
        let multiple = self.lanes as u64 * 4;
        if multiple == 0 {
            return 0;
        }
        let blocks = self.mem_kib as u64 / multiple * multiple;
        (blocks as usize).saturating_mul(128)
    }
}

fn reference_index(
    random: u64,
    pass: usize,
    slice: usize,
    lane: usize,
    pos: usize,
    lanes: usize,
    segment: usize,
) -> usize {
    let first = pass == 0;
    let other = if first && slice == 0 { lane } else { (random >> 32) as usize % lanes };
    let lane_len = 4 * segment;
    let earlier = if first { slice * segment } else { 3 * segment };
    let area = if other == lane { earlier + pos - 1 } else { earlier - usize::from(pos == 0) };
    let j1 = u64::from(random as u32);
    let relative = area - 1 - ((area as u64 * ((j1 * j1) >> 32)) >> 32) as usize;
    let start = if first { 0 } else { ((slice + 1) % 4) * segment };
    other * lane_len + ((start as u64 + relative as u64) % lane_len as u64) as usize
}

fn fill_segment(
    matrix: &mut [Block],
    params: Argon2Params,
    pass: usize,
    slice: usize,
    lane: usize,
    segment: usize,
    result: &mut Block,
) {
    let independent = pass == 0 && slice < 2;
    let mut input = [0; 128];
    input[..6].copy_from_slice(&[
        pass as u64,
        lane as u64,
        slice as u64,
        matrix.len() as u64,
        params.iterations.into(),
        2,
    ]);
    let mut addresses = [0; 128];
    let start = if pass == 0 && slice == 0 { 2 } else { 0 };
    for pos in start..segment {
        let current = lane * 4 * segment + slice * segment + pos;
        let previous = if slice == 0 && pos == 0 { current + 4 * segment - 1 } else { current - 1 };
        let random = if independent {
            if pos == start || pos % 128 == 0 {
                input[6] += 1;
                compress(&[0; 128], &input, result);
                compress(&[0; 128], result, &mut addresses);
            }
            addresses[pos % 128]
        } else {
            matrix[previous][0]
        };
        let other = reference_index(random, pass, slice, lane, pos, params.lanes as usize, segment);
        compress(&matrix[previous], &matrix[other], result);
        if pass == 0 {
            matrix[current].copy_from_slice(result);
        } else {
            for (w, r) in matrix[current].iter_mut().zip(&*result) {
                *w ^= r;
            }
        }
    }
}

pub fn argon2id_derive_ext(
    password: &[u8],
    salt: &[u8],
    secret: &[u8],
    ad: &[u8],
    params: Argon2Params,
    workspace: &mut [u64],
    out: &mut [u8; 32],
) -> Result<(), HalError> {
    let parts = [password, salt, secret, ad];
    if !(1..=0xff_ffff).contains(&params.lanes)
        || params.iterations == 0
        || params.mem_kib / 8 < params.lanes
        || salt.len() < 8
        || parts.iter().any(|p| u32::try_from(p.len()).is_err())
    {
        return Err(HalError::InvalidArg);
    }
    let used = workspace.get_mut(..params.workspace_u64_len()).ok_or(HalError::InvalidArg)?;
    let matrix = used.as_chunks_mut::<128>().0;
    let lanes = params.lanes as usize;
    let segment = matrix.len() / (4 * lanes);
    let mut hash = Blake2b::new(64);
    for n in [params.lanes, 32, params.mem_kib, params.iterations, 0x13, 2] {
        hash.update(&n.to_le_bytes());
    }
    for part in parts {
        hash.update(&(part.len() as u32).to_le_bytes());
        hash.update(part);
    }
    let mut h0 = hash.finish();
    for lane in 0..lanes {
        for i in 0..2 {
            initial_block(&h0, i as u32, lane as u32, &mut matrix[lane * 4 * segment + i]);
        }
    }
    wipe_bytes(&mut h0);
    let mut block = [0; 128];
    for pass in 0..params.iterations as usize {
        for slice in 0..4 {
            for lane in 0..lanes {
                fill_segment(matrix, params, pass, slice, lane, segment, &mut block);
            }
        }
    }
    block.fill(0);
    for lane in matrix.chunks_exact(4 * segment) {
        for (w, r) in block.iter_mut().zip(&lane[lane.len() - 1]) {
            *w ^= r;
        }
    }
    let mut hash = Blake2b::new(32);
    hash.update(&32u32.to_le_bytes());
    for w in &block {
        hash.update(&w.to_le_bytes());
    }
    let mut digest = hash.finish();
    out.copy_from_slice(&digest[..32]);
    wipe_bytes(&mut digest);
    wipe_words(&mut block);
    wipe_words(used);
    Ok(())
}

pub fn argon2id_derive(
    password: &[u8],
    salt: &[u8],
    params: Argon2Params,
    workspace: &mut [u64],
    out: &mut [u8; 32],
) -> Result<(), HalError> {
    argon2id_derive_ext(password, salt, &[], &[], params, workspace, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aead::tests::hex;

    #[test]
    fn kdf_rfc9106_argon2id_and_rfc6070_pbkdf2_vectors() {
        let params = Argon2Params { mem_kib: 32, iterations: 3, lanes: 4 };
        let mut out = [0; 32];
        let mut ws = std::vec![u64::MAX; params.workspace_u64_len()+1];
        argon2id_derive_ext(&[1; 32], &[2; 16], &[3; 8], &[4; 12], params, &mut ws, &mut out).unwrap();
        assert_eq!(out, hex("0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659"));
        assert!(ws[..ws.len() - 1].iter().all(|&w| w == 0));
        assert_eq!(ws.last(), Some(&u64::MAX));

        // PHC reference test.c, v=19, no secret or associated data.
        let params = Argon2Params { mem_kib: 256, iterations: 2, lanes: 2 };
        ws.resize(params.workspace_u64_len(), 42);
        argon2id_derive(b"password", b"somesalt", params, &mut ws, &mut out).unwrap();
        assert_eq!(out, hex("6d093c501fd5999645e0ea3bf620d7b8be7fd2db59c20d9fff9539da2bf57037"));
        assert!(ws.iter().all(|&w| w == 0));
        let mut ext = [0; 32];
        argon2id_derive_ext(b"password", b"somesalt", &[], &[], params, &mut ws, &mut ext).unwrap();
        assert_eq!(ext, out);
        for invalid in [
            Argon2Params { lanes: 0, ..params },
            Argon2Params { lanes: u32::MAX, ..params },
            Argon2Params { mem_kib: 15, ..params },
            Argon2Params { iterations: 0, ..params },
        ] {
            assert_eq!(argon2id_derive(b"", b"somesalt", invalid, &mut ws, &mut out), Err(HalError::InvalidArg));
        }
        assert_eq!(argon2id_derive(b"", b"short", params, &mut ws, &mut out), Err(HalError::InvalidArg));
        assert_eq!(argon2id_derive(b"", b"somesalt", params, &mut ws[1..], &mut out), Err(HalError::InvalidArg));

        let mut derived = [0; 64];
        pbkdf2_hmac_sha256(b"passwd", b"salt", 1, &mut derived);
        assert_eq!(
            derived,
            hex(concat!(
                "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc",
                "49ca9cccf179b645991664b39d77ef317c71b845b1e30bd509112041d3a19783"
            ))
        );
        pbkdf2_hmac_sha256(b"password", b"salt", 2, &mut out);
        assert_eq!(out, hex("ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"));
        let mut okm = [0; 42];
        hkdf_sha256(
            &core::array::from_fn::<_, 13, _>(|i| i as u8),
            &[0x0b; 22],
            &core::array::from_fn::<_, 10, _>(|i| 0xf0 + i as u8),
            &mut okm,
        );
        assert_eq!(okm, hex("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"));
    }
}
