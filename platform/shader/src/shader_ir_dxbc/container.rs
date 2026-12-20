//! DXContainer 1.0, SM5 signatures and the retail container digest.

use super::{DxbcError, Result};

fn compress(state: &mut [u32; 4], bytes: &[u8]) {
    // RFC 1321 section 3.4. The sine constants are fixed words in the format.
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    const ROT: [[u32; 4]; 4] = [[7,12,17,22], [5,9,14,20], [4,11,16,23], [6,10,15,21]];
    let mut m = [0; 16];
    for (word, octets) in m.iter_mut().zip(bytes.chunks_exact(4)) {
        *word = u32::from_le_bytes(octets.try_into().unwrap());
    }
    let [mut a, mut b, mut c, mut d] = *state;
    for (i, k) in K.into_iter().enumerate() {
        let (f, j) = match i / 16 {
            0 => (d ^ (b & (c ^ d)), i),
            1 => (c ^ (d & (b ^ c)), (5 * i + 1) % 16),
            2 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), (7 * i) % 16),
        };
        let sum = a.wrapping_add(f).wrapping_add(m[j]).wrapping_add(k);
        (a,b,c,d) = (d, b.wrapping_add(sum.rotate_left(ROT[i / 16][i % 4])), b, c);
    }
    for (s, x) in state.iter_mut().zip([a,b,c,d]) { *s = s.wrapping_add(x); }
}

pub(super) fn checksum(data: &[u8]) -> [u8; 16] {
    let mut state = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let mut blocks = data.chunks_exact(64);
    for block in &mut blocks { compress(&mut state, block); }
    let rest = blocks.remainder();
    let mut last = [0u8; 64];
    if rest.len() >= 56 {
        last[..rest.len()].copy_from_slice(rest);
        last[rest.len()] = 0x80;
        compress(&mut state, &last);
        last.fill(0);
    } else {
        last[4..4 + rest.len()].copy_from_slice(rest);
        last[4 + rest.len()] = 0x80;
    }
    let bits = (data.len() as u32).wrapping_mul(8);
    last[..4].copy_from_slice(&bits.to_le_bytes());
    last[60..].copy_from_slice(&((bits >> 2) | 1).to_le_bytes());
    compress(&mut state, &last);
    let mut digest = [0; 16];
    for (dst, word) in digest.chunks_exact_mut(4).zip(state) {
        dst.copy_from_slice(&word.to_le_bytes());
    }
    digest
}

pub(super) struct Parameter {
    pub name: String,
    pub index: u32,
    pub system: u32,
    pub component: u32,
    pub reg: u32,
    pub mask: u32,
}

fn signature(params: &[Parameter], output: bool) -> Vec<u8> {
    let mut bytes = vec![0; 8 + params.len() * 24];
    bytes[0..4].copy_from_slice(&(params.len() as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&8u32.to_le_bytes());
    for (i, p) in params.iter().enumerate() {
        let used = if output { 15 ^ p.mask } else { p.mask };
        let words = [bytes.len() as u32, p.index, p.system, p.component, p.reg, p.mask | used << 8];
        for (dst, value) in bytes[8 + 24*i..].chunks_exact_mut(4).zip(words) {
            dst.copy_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(p.name.as_bytes());
        bytes.push(0);
    }
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    bytes
}

pub(super) fn assemble(inputs: &[Parameter], outputs: &[Parameter], program: &[u32]) -> Result<Vec<u8>> {
    let mut bytes = vec![0; 44];
    bytes[..4].copy_from_slice(b"DXBC");
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
    bytes[28..32].copy_from_slice(&3u32.to_le_bytes());
    let code = program.iter().flat_map(|w| w.to_le_bytes()).collect();
    for (i, (kind, part)) in [(b"ISGN", signature(inputs, false)), (b"OSGN", signature(outputs, true)), (b"SHEX", code)].into_iter().enumerate() {
        let offset = u32::try_from(bytes.len()).map_err(|_| DxbcError::Unsupported("container exceeds 4 GiB"))?;
        bytes[32+i*4..36+i*4].copy_from_slice(&offset.to_le_bytes());
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(&(part.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&part);
    }
    let size = u32::try_from(bytes.len()).map_err(|_| DxbcError::Unsupported("container exceeds 4 GiB"))?;
    bytes[24..28].copy_from_slice(&size.to_le_bytes());
    let digest = checksum(&bytes[20..]);
    bytes[4..20].copy_from_slice(&digest);
    Ok(bytes)
}
