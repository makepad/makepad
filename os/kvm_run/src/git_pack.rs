//! Deterministic sparse Git-pack (`MKPGIT01`) builder for MakepadOS `store.img`.
//!
//! Pure Rust using only `std` and `makepad-os-core` (no external `git` CLI required):
//! - Parses `os/sparse-manifest.toml` profiles (`os-core`, `os-apps`, `full-selfhost`).
//! - Mode 1 (Real Git Repo Mode): reads the real `.git` HEAD commit (handling both regular `.git/`
//!   and linked worktrees), preserves the exact upstream commit OID and root tree OID verbatim,
//!   and walks only trees/blobs matching the sparse manifest (partial-clone semantics).
//! - Mode 2 (Snapshot Fallback): when `.git` is absent, constructs deterministic Git trees and a
//!   deterministic epoch-0 commit over the matched files.
//! - Compresses objects with sliding-window `OFS_DELTA` + RFC 1950/1951 dynamic-Huffman zlib,
//!   emits standard Git PACK v2 + `.idx` v2, wraps them in `GitPackExtentHeader` (`MKPGIT01`),
//!   and installs the extent into `store.img` (`STORE_EXTENT_ID_GIT_PACK`).

use makepad_os_core::abi::crc32_ieee;
use makepad_os_core::store::{
    git_pack_extent_layout, workspace_len, BlockDevice, GitPackExtentHeader, Store,
    EXTENT_KIND_GIT_PACK, GIT_EXTENT_FLAG_CONTAINS_STD, GIT_EXTENT_FLAG_SPARSE_TREE,
    GIT_PACK_HEADER_LEN, STORE_BLOCK_SIZE, STORE_EXTENT_ID_GIT_PACK, STORE_EXTENT_ID_GIT_PACK_APPS,
};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------------------------
// SHA-1 & Git OID helpers (pure Rust)
// ---------------------------------------------------------------------------------------------

pub struct Sha1 {
    state: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha1 {
    pub fn new() -> Self {
        Self {
            state: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0],
            buf: [0; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(state: &mut [u32; 5], block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = *state;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len += data.len() as u64;
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        let mut chunks = data.chunks_exact(64);
        for chunk in &mut chunks {
            let block: [u8; 64] = chunk.try_into().unwrap();
            Self::compress(&mut self.state, &block);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total_len * 8;
        let pad_len = if self.buf_len < 56 {
            56 - self.buf_len
        } else {
            120 - self.buf_len
        };
        let mut pad = [0u8; 72];
        pad[0] = 0x80;
        pad[pad_len..pad_len + 8].copy_from_slice(&bit_len.to_be_bytes());
        self.update(&pad[..pad_len + 8]);
        let mut out = [0u8; 20];
        for (i, s) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&s.to_be_bytes());
        }
        out
    }
}

pub fn hash_git_object(kind: &str, data: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(kind.as_bytes());
    h.update(b" ");
    h.update(data.len().to_string().as_bytes());
    h.update(&[0]);
    h.update(data);
    h.finalize()
}

pub fn oid_to_hex(oid: &[u8; 20]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(40);
    for &b in oid {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

pub fn hex_to_oid(hex: &str) -> Result<[u8; 20], String> {
    let b = hex.trim().as_bytes();
    if b.len() != 40 {
        return Err(format!("invalid oid hex length: {}", b.len()));
    }
    let val = |c: u8| match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(format!("invalid hex char in oid `{hex}`")),
    };
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = (val(b[i * 2])? << 4) | val(b[i * 2 + 1])?;
    }
    Ok(out)
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let (mut s1, mut s2) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &b in chunk {
            s1 += u32::from(b);
            s2 += s1;
        }
        s1 %= MOD;
        s2 %= MOD;
    }
    (s2 << 16) | s1
}

// ---------------------------------------------------------------------------------------------
// Pure-Rust RFC 1950 / 1951 zlib inflate & dynamic-Huffman deflate
// ---------------------------------------------------------------------------------------------

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
    131, 163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const PRECODE_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, buf: 0, bits: 0 }
    }

    #[inline]
    fn ensure(&mut self, n: u32) -> Result<(), String> {
        while self.bits < n {
            if self.pos >= self.data.len() {
                return Err("unexpected EOF in deflate stream".into());
            }
            self.buf |= u64::from(self.data[self.pos]) << self.bits;
            self.pos += 1;
            self.bits += 8;
        }
        Ok(())
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure(n)?;
        let val = (self.buf & ((1u64 << n) - 1)) as u32;
        self.buf >>= n;
        self.bits -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop = self.bits & 7;
        self.buf >>= drop;
        self.bits -= drop;
    }

    fn read_aligned_bytes(&mut self, n: usize) -> Result<Vec<u8>, String> {
        self.align_byte();
        let mut out = Vec::with_capacity(n);
        while self.bits >= 8 && out.len() < n {
            out.push((self.buf & 0xff) as u8);
            self.buf >>= 8;
            self.bits -= 8;
        }
        let rem = n - out.len();
        if self.pos + rem > self.data.len() {
            return Err("truncated stored deflate block".into());
        }
        out.extend_from_slice(&self.data[self.pos..self.pos + rem]);
        self.pos += rem;
        Ok(out)
    }

    fn bytes_consumed(&self) -> usize {
        self.pos - (self.bits as usize / 8)
    }
}

struct HuffDec {
    counts: [u16; 16],
    symbols: Vec<u16>,
    max_bits: u8,
}

impl HuffDec {
    fn from_lengths(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u16; 16];
        let mut max_bits = 0u8;
        for &l in lengths {
            if l > 15 {
                return Err("huffman length > 15".into());
            }
            if l > 0 {
                counts[l as usize] += 1;
                max_bits = max_bits.max(l);
            }
        }
        let mut offsets = [0u16; 16];
        let mut total = 0u16;
        for bits in 1..=15 {
            offsets[bits] = total;
            total += counts[bits];
        }
        let mut symbols = vec![0u16; total as usize];
        for (sym, &l) in lengths.iter().enumerate() {
            if l > 0 {
                let idx = offsets[l as usize] as usize;
                offsets[l as usize] += 1;
                symbols[idx] = sym as u16;
            }
        }
        Ok(Self { counts, symbols, max_bits })
    }

    #[inline]
    fn decode(&self, br: &mut BitReader<'_>) -> Result<u16, String> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0usize;
        for len in 1..=self.max_bits as usize {
            code |= br.read_bits(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                return Ok(self.symbols[index + (code - first) as usize]);
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("invalid huffman code".into())
    }
}

fn fixed_huff_trees() -> (HuffDec, HuffDec) {
    let mut litlen = [0u8; 288];
    litlen[0..144].fill(8);
    litlen[144..256].fill(9);
    litlen[256..280].fill(7);
    litlen[280..288].fill(8);
    let dist = [5u8; 32];
    (
        HuffDec::from_lengths(&litlen).unwrap(),
        HuffDec::from_lengths(&dist).unwrap(),
    )
}

pub fn zlib_inflate(input: &[u8]) -> Result<(Vec<u8>, usize), String> {
    if input.len() < 6 {
        return Err("zlib stream too short".into());
    }
    let cmf = input[0];
    let flg = input[1];
    if (cmf & 0x0f) != 8 || ((u16::from(cmf) << 8 | u16::from(flg)) % 31) != 0 {
        return Err("invalid zlib header".into());
    }
    let mut start = 2usize;
    if flg & 0x20 != 0 {
        start += 4; // preset dictionary id
    }
    if start >= input.len() {
        return Err("truncated zlib header".into());
    }
    let mut br = BitReader::new(&input[start..]);
    let mut out = Vec::new();
    let (fixed_lit, fixed_dist) = fixed_huff_trees();

    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        match btype {
            0 => {
                let hdr = br.read_aligned_bytes(4)?;
                let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                if (len as u16) != !nlen {
                    return Err("stored block len/nlen mismatch".into());
                }
                let raw = br.read_aligned_bytes(len)?;
                out.extend_from_slice(&raw);
            }
            1 | 2 => {
                let dyn_trees;
                let (lit_tree, dist_tree) = if btype == 1 {
                    (&fixed_lit, &fixed_dist)
                } else {
                    let hlit = br.read_bits(5)? as usize + 257;
                    let hdist = br.read_bits(5)? as usize + 1;
                    let hclen = br.read_bits(4)? as usize + 4;
                    if hlit > 286 || hdist > 30 {
                        return Err("invalid dynamic huffman header".into());
                    }
                    let mut pre_lens = [0u8; 19];
                    for i in 0..hclen {
                        pre_lens[PRECODE_ORDER[i]] = br.read_bits(3)? as u8;
                    }
                    let pre_tree = HuffDec::from_lengths(&pre_lens)?;
                    let total = hlit + hdist;
                    let mut lens = Vec::with_capacity(total);
                    while lens.len() < total {
                        let sym = pre_tree.decode(&mut br)?;
                        match sym {
                            0..=15 => lens.push(sym as u8),
                            16 => {
                                let prev = *lens.last().ok_or("repeat without previous length")?;
                                let rep = br.read_bits(2)? as usize + 3;
                                lens.resize((lens.len() + rep).min(total), prev);
                            }
                            17 => {
                                let rep = br.read_bits(3)? as usize + 3;
                                lens.resize((lens.len() + rep).min(total), 0);
                            }
                            18 => {
                                let rep = br.read_bits(7)? as usize + 11;
                                lens.resize((lens.len() + rep).min(total), 0);
                            }
                            _ => return Err("invalid precode symbol".into()),
                        }
                    }
                    dyn_trees = (
                        HuffDec::from_lengths(&lens[..hlit])?,
                        HuffDec::from_lengths(&lens[hlit..])?,
                    );
                    (&dyn_trees.0, &dyn_trees.1)
                };
                loop {
                    let sym = lit_tree.decode(&mut br)?;
                    if sym < 256 {
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else if sym <= 285 {
                        let li = (sym - 257) as usize;
                        let length = usize::from(LEN_BASE[li])
                            + br.read_bits(u32::from(LEN_EXTRA[li]))? as usize;
                        let dsym = dist_tree.decode(&mut br)? as usize;
                        if dsym >= 30 {
                            return Err("invalid distance symbol".into());
                        }
                        let dist = usize::from(DIST_BASE[dsym])
                            + br.read_bits(u32::from(DIST_EXTRA[dsym]))? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err("deflate distance out of range".into());
                        }
                        let mut rem = length;
                        while rem > 0 {
                            let cur = out.len();
                            let chunk = rem.min(dist);
                            out.extend_from_within(cur - dist..cur - dist + chunk);
                            rem -= chunk;
                        }
                    } else {
                        return Err("invalid litlen symbol".into());
                    }
                }
            }
            _ => return Err("reserved deflate block type 3".into()),
        }
        if bfinal != 0 {
            break;
        }
    }
    br.align_byte();
    let adler_bytes = br.read_aligned_bytes(4)?;
    let expected = u32::from_be_bytes(adler_bytes.try_into().unwrap());
    if adler32(&out) != expected {
        return Err("zlib adler32 mismatch".into());
    }
    Ok((out, start + br.bytes_consumed()))
}

struct BitWriter {
    out: Vec<u8>,
    buf: u64,
    bits: u32,
}

impl BitWriter {
    fn new(cap: usize) -> Self {
        Self { out: Vec::with_capacity(cap), buf: 0, bits: 0 }
    }

    #[inline]
    fn write_bits(&mut self, val: u32, n: u32) {
        self.buf |= u64::from(val) << self.bits;
        self.bits += n;
        while self.bits >= 8 {
            self.out.push((self.buf & 0xff) as u8);
            self.buf >>= 8;
            self.bits -= 8;
        }
    }

    fn flush_align(&mut self) {
        if self.bits > 0 {
            self.out.push((self.buf & 0xff) as u8);
            self.buf = 0;
            self.bits = 0;
        }
    }
}

fn reverse_bits(mut code: u16, bits: u8) -> u16 {
    let mut rev = 0u16;
    for _ in 0..bits {
        rev = (rev << 1) | (code & 1);
        code >>= 1;
    }
    rev
}

fn build_code_lengths(freqs: &[u32], max_bits: u8) -> Vec<u8> {
    let n = freqs.len();
    let mut lens = vec![0u8; n];
    let active: Vec<usize> = (0..n).filter(|&i| freqs[i] > 0).collect();
    if active.is_empty() {
        return lens;
    }
    if active.len() == 1 {
        let s0 = active[0];
        let s1 = if s0 == 0 { 1.min(n - 1) } else { 0 };
        lens[s0] = 1;
        lens[s1] = 1;
        return lens;
    }

    // Build standard binary Huffman tree using min-heap.
    let mut parent = vec![usize::MAX; n * 2];
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::with_capacity(active.len());
    for &sym in &active {
        heap.push(Reverse((u64::from(freqs[sym]), sym)));
    }
    let mut next_node = n;
    while heap.len() > 1 {
        let Reverse((f1, n1)) = heap.pop().unwrap();
        let Reverse((f2, n2)) = heap.pop().unwrap();
        parent[n1] = next_node;
        parent[n2] = next_node;
        heap.push(Reverse((f1 + f2, next_node)));
        next_node += 1;
    }

    let limit = 1u32 << max_bits;
    let mut kraft = 0u32;
    for &sym in &active {
        let mut depth = 0u8;
        let mut cur = sym;
        while parent[cur] != usize::MAX {
            depth += 1;
            cur = parent[cur];
        }
        let d = depth.min(max_bits);
        lens[sym] = d;
        kraft += 1u32 << (max_bits - d);
    }

    // Rebalance Kraft sum to exact `1 << max_bits` if any code was clamped.
    while kraft > limit {
        // Increment length of the deepest symbol with len < max_bits (lowest freq first).
        let pick = active
            .iter()
            .copied()
            .filter(|&s| lens[s] < max_bits)
            .max_by(|&a, &b| (lens[a], Reverse(freqs[a])).cmp(&(lens[b], Reverse(freqs[b]))))
            .unwrap();
        lens[pick] += 1;
        kraft -= 1u32 << (max_bits - lens[pick]);
    }
    while kraft < limit {
        let gap = limit - kraft;
        let pick = active
            .iter()
            .copied()
            .filter(|&s| lens[s] > 1 && (1u32 << (max_bits - lens[s])) <= gap)
            .max_by(|&a, &b| (freqs[a], lens[a]).cmp(&(freqs[b], lens[b])))
            .unwrap();
        kraft += 1u32 << (max_bits - lens[pick]);
        lens[pick] -= 1;
    }
    debug_assert_eq!(kraft, limit);
    lens
}

fn canonical_codes_lsb(lengths: &[u8], max_bits: usize) -> Vec<u16> {
    let mut bl_count = [0u16; 16];
    for &l in lengths {
        if l > 0 {
            bl_count[l as usize] += 1;
        }
    }
    let mut next_code = [0u16; 16];
    let mut code = 0u16;
    for bits in 1..=max_bits {
        code = (code + bl_count[bits - 1]) << 1;
        next_code[bits] = code;
    }
    let mut codes = vec![0u16; lengths.len()];
    for (sym, &l) in lengths.iter().enumerate() {
        if l > 0 {
            let c = next_code[l as usize];
            next_code[l as usize] += 1;
            codes[sym] = reverse_bits(c, l);
        }
    }
    codes
}

#[inline]
fn length_code(len: u16) -> (usize, u8, u16) {
    if len == 258 {
        return (285, 0, 0);
    }
    for i in (0..28).rev() {
        if len >= LEN_BASE[i] {
            return (257 + i, LEN_EXTRA[i], len - LEN_BASE[i]);
        }
    }
    (257, 0, 0)
}

#[inline]
fn dist_code(dist: u16) -> (usize, u8, u16) {
    if dist <= 4 {
        return ((dist - 1) as usize, 0, 0);
    }
    let mut lo = 4usize;
    let mut hi = 30usize;
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if DIST_BASE[mid] <= dist {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (lo, DIST_EXTRA[lo], dist - DIST_BASE[lo])
}

#[derive(Clone, Copy)]
enum Token {
    Lit(u8),
    Match(u16, u16),
}

fn lz77_tokenize(input: &[u8]) -> Vec<Token> {
    const HASH_BITS: usize = 15;
    const HASH_SIZE: usize = 1 << HASH_BITS;
    const HASH_MASK: usize = HASH_SIZE - 1;
    const WIN_SIZE: usize = 32768;
    const WIN_MASK: usize = WIN_SIZE - 1;
    const MAX_CHAIN: usize = 10;

    let mut head = vec![u32::MAX; HASH_SIZE];
    let mut prev = vec![u32::MAX; WIN_SIZE];
    let mut tokens = Vec::with_capacity(input.len() / 2 + 16);

    let hash3 = |pos: usize| -> usize {
        let v = (u32::from(input[pos]) << 16)
            | (u32::from(input[pos + 1]) << 8)
            | u32::from(input[pos + 2]);
        ((v.wrapping_mul(0x1E35_A7BD)) >> (32 - HASH_BITS)) as usize & HASH_MASK
    };

    let mut pos = 0usize;
    let len = input.len();
    while pos < len {
        let mut best_len = 2usize;
        let mut best_dist = 0usize;
        if pos + 3 <= len {
            let h = hash3(pos);
            let mut cur = head[h];
            prev[pos & WIN_MASK] = cur;
            head[h] = pos as u32;

            let max_len = (len - pos).min(258);
            let min_pos = pos.saturating_sub(WIN_SIZE);
            let mut probes = 0usize;
            while cur != u32::MAX && (cur as usize) >= min_pos && probes < MAX_CHAIN {
                let m = cur as usize;
                let dist = pos - m;
                if dist > 0 && dist <= WIN_SIZE {
                    if input[m + best_len] == input[pos + best_len]
                        && input[m] == input[pos]
                        && input[m + 1] == input[pos + 1]
                        && input[m + 2] == input[pos + 2]
                    {
                        let mut l = 3usize;
                        while l < max_len && input[m + l] == input[pos + l] {
                            l += 1;
                        }
                        if l > best_len {
                            best_len = l;
                            best_dist = dist;
                            if best_len >= 128 || best_len == max_len {
                                break;
                            }
                        }
                    }
                }
                let next = prev[m & WIN_MASK];
                if next >= cur {
                    break;
                }
                cur = next;
                probes += 1;
            }
        }
        if best_len >= 3 {
            tokens.push(Token::Match(best_len as u16, best_dist as u16));
            // Insert intermediate positions for short matches to keep compression tight without
            // spending too much time on long repetitive runs.
            let insert_limit = if best_len <= 16 { best_len } else { 4 };
            for skip in 1..insert_limit {
                let p = pos + skip;
                if p + 3 <= len {
                    let h = hash3(p);
                    prev[p & WIN_MASK] = head[h];
                    head[h] = p as u32;
                }
            }
            pos += best_len;
        } else {
            tokens.push(Token::Lit(input[pos]));
            pos += 1;
        }
    }
    tokens
}

fn encode_rle_lengths(lens: &[u8]) -> Vec<(u8, u8, u8)> {
    let mut out = Vec::with_capacity(lens.len());
    let mut i = 0;
    while i < lens.len() {
        let v = lens[i];
        let mut run = 1;
        while i + run < lens.len() && lens[i + run] == v {
            run += 1;
        }
        if v == 0 {
            while run >= 11 {
                let take = run.min(138);
                out.push((18, 7, (take - 11) as u8));
                run -= take;
            }
            if run >= 3 {
                out.push((17, 3, (run - 3) as u8));
                run = 0;
            }
            for _ in 0..run {
                out.push((0, 0, 0));
            }
        } else {
            out.push((v, 0, 0));
            run -= 1;
            while run >= 3 {
                let take = run.min(6);
                out.push((16, 2, (take - 3) as u8));
                run -= take;
            }
            for _ in 0..run {
                out.push((v, 0, 0));
            }
        }
        i += {
            let mut k = 1;
            while i + k < lens.len() && lens[i + k] == v {
                k += 1;
            }
            k
        };
    }
    out
}

fn write_stored_zlib(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + (input.len() / 65535 + 1) * 5 + 6);
    out.extend_from_slice(&[0x78, 0x01]);
    if input.is_empty() {
        out.push(0x01);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(!0u16).to_le_bytes());
    } else {
        let chunks = input.chunks(65535);
        let total = chunks.len();
        for (i, chunk) in chunks.enumerate() {
            let bfinal = if i + 1 == total { 1u8 } else { 0u8 };
            out.push(bfinal);
            let len = chunk.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
        }
    }
    out.extend_from_slice(&adler32(input).to_be_bytes());
    out
}

/// Compress `input` into a standard RFC 1950 zlib stream using LZ77 + Dynamic Huffman DEFLATE
/// (falling back to stored blocks if incompressible).
pub fn zlib_deflate(input: &[u8]) -> Vec<u8> {
    if input.len() < 16 {
        return write_stored_zlib(input);
    }
    let tokens = lz77_tokenize(input);
    let mut bw = BitWriter::new(input.len() / 2 + 64);
    bw.out.extend_from_slice(&[0x78, 0x9C]);

    // Emit in blocks of at most 32,768 tokens for good adaptive Huffman tables.
    let block_chunks: Vec<&[Token]> = if tokens.is_empty() {
        vec![&[]]
    } else {
        tokens.chunks(32768).collect()
    };

    for (bi, block) in block_chunks.iter().enumerate() {
        let bfinal = u32::from(bi + 1 == block_chunks.len());
        let mut lit_freq = [0u32; 286];
        let mut dist_freq = [0u32; 30];
        lit_freq[256] = 1; // EOB
        for &tok in *block {
            match tok {
                Token::Lit(b) => lit_freq[usize::from(b)] += 1,
                Token::Match(len, dist) => {
                    lit_freq[length_code(len).0] += 1;
                    dist_freq[dist_code(dist).0] += 1;
                }
            }
        }
        // Ensure at least one distance code is active so HDIST is valid.
        if dist_freq.iter().all(|&f| f == 0) {
            dist_freq[0] = 1;
        }
        let lit_lens = build_code_lengths(&lit_freq, 15);
        let dist_lens = build_code_lengths(&dist_freq, 15);
        let lit_codes = canonical_codes_lsb(&lit_lens, 15);
        let dist_codes = canonical_codes_lsb(&dist_lens, 15);

        let hlit = (257..=286)
            .rev()
            .find(|&n| lit_lens[n - 1] != 0)
            .unwrap_or(257);
        let hdist = (1..=30)
            .rev()
            .find(|&n| dist_lens[n - 1] != 0)
            .unwrap_or(1);

        let mut combined = Vec::with_capacity(hlit + hdist);
        combined.extend_from_slice(&lit_lens[..hlit]);
        combined.extend_from_slice(&dist_lens[..hdist]);
        let rle = encode_rle_lengths(&combined);

        let mut pre_freq = [0u32; 19];
        for &(sym, _, _) in &rle {
            pre_freq[usize::from(sym)] += 1;
        }
        let pre_lens = build_code_lengths(&pre_freq, 7);
        let pre_codes = canonical_codes_lsb(&pre_lens, 7);
        let hclen = (4..=19)
            .rev()
            .find(|&n| pre_lens[PRECODE_ORDER[n - 1]] != 0)
            .unwrap_or(4);

        bw.write_bits(bfinal, 1);
        bw.write_bits(2, 2); // BTYPE = Dynamic Huffman
        bw.write_bits((hlit - 257) as u32, 5);
        bw.write_bits((hdist - 1) as u32, 5);
        bw.write_bits((hclen - 4) as u32, 4);
        for &sym in &PRECODE_ORDER[..hclen] {
            bw.write_bits(u32::from(pre_lens[sym]), 3);
        }
        for &(sym, extra_bits, extra_val) in &rle {
            let s = usize::from(sym);
            bw.write_bits(u32::from(pre_codes[s]), u32::from(pre_lens[s]));
            if extra_bits > 0 {
                bw.write_bits(u32::from(extra_val), u32::from(extra_bits));
            }
        }
        for &tok in *block {
            match tok {
                Token::Lit(b) => {
                    let s = usize::from(b);
                    bw.write_bits(u32::from(lit_codes[s]), u32::from(lit_lens[s]));
                }
                Token::Match(len, dist) => {
                    let (lsym, lextra, lval) = length_code(len);
                    bw.write_bits(u32::from(lit_codes[lsym]), u32::from(lit_lens[lsym]));
                    if lextra > 0 {
                        bw.write_bits(u32::from(lval), u32::from(lextra));
                    }
                    let (dsym, dextra, dval) = dist_code(dist);
                    bw.write_bits(u32::from(dist_codes[dsym]), u32::from(dist_lens[dsym]));
                    if dextra > 0 {
                        bw.write_bits(u32::from(dval), u32::from(dextra));
                    }
                }
            }
        }
        bw.write_bits(u32::from(lit_codes[256]), u32::from(lit_lens[256]));
    }
    bw.flush_align();
    bw.out.extend_from_slice(&adler32(input).to_be_bytes());
    if bw.out.len() >= input.len() + 16 {
        return write_stored_zlib(input);
    }
    bw.out
}

// ---------------------------------------------------------------------------------------------
// Sparse Manifest Parser (`os/sparse-manifest.toml`) + Glob Matcher
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct SparseProfile {
    pub name: String,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

#[derive(Clone, Debug)]
struct RawProfile {
    inherits: Vec<String>,
    include: Vec<String>,
    exclude: Vec<String>,
}

impl RawProfile {
    fn extend(&mut self, key: &str, items: Vec<String>) {
        match key {
            "include" => self.include.extend(items),
            "exclude" => self.exclude.extend(items),
            "inherits" => self.inherits.extend(items),
            _ => unreachable!(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SparseManifest {
    profiles: HashMap<String, RawProfile>,
}

impl SparseManifest {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::parse(&text)
    }

    /// Older checkouts and custom manifests only define os-core.
    pub fn default_profile(&self) -> &'static str {
        if self.profiles.contains_key("os-boards") { "os-boards" } else { "os-core" }
    }

    pub fn parse(toml: &str) -> Result<Self, String> {
        let mut profiles: HashMap<String, RawProfile> = HashMap::new();
        let mut current_name: Option<String> = None;
        let mut array_key: Option<String> = None;

        for (line_no, raw_line) in toml.lines().enumerate() {
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if let Some(key) = array_key.clone() {
                let Some(name) = current_name.as_deref() else {
                    return Err(format!("line {}: array outside profile", line_no + 1));
                };
                let prof = profiles.get_mut(name).unwrap();
                let (items, closed) = parse_toml_string_items(line)?;
                prof.extend(&key, items);
                if closed {
                    array_key = None;
                }
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                let section = line[1..line.len() - 1].trim();
                let name = section
                    .strip_prefix("profiles.")
                    .ok_or_else(|| format!("line {}: expected [profiles.<name>], got [{section}]", line_no + 1))?;
                current_name = Some(name.to_string());
                profiles.entry(name.to_string()).or_insert_with(|| RawProfile {
                    inherits: Vec::new(),
                    include: Vec::new(),
                    exclude: Vec::new(),
                });
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                return Err(format!("line {}: expected key = value", line_no + 1));
            };
            let k = k.trim();
            let v = v.trim();
            let Some(name) = current_name.as_deref() else {
                return Err(format!("line {}: key `{k}` outside [profiles.<name>]", line_no + 1));
            };
            let prof = profiles.get_mut(name).unwrap();
            match k {
                "inherits" if !v.starts_with('[') => {
                    prof.inherits.push(parse_toml_string(v)?);
                }
                "include" | "exclude" | "inherits" => {
                    let rest = v
                        .strip_prefix('[')
                        .ok_or_else(|| format!("line {}: expected `[` for `{k}`", line_no + 1))?;
                    let (items, closed) = parse_toml_string_items(rest)?;
                    prof.extend(k, items);
                    if !closed {
                        array_key = Some(k.to_string());
                    }
                }
                other => {
                    return Err(format!("line {}: unknown key `{other}`", line_no + 1));
                }
            }
        }
        if array_key.is_some() {
            return Err("unclosed TOML array in sparse-manifest.toml".into());
        }
        Ok(Self { profiles })
    }

    pub fn resolve_profile(&self, name: &str) -> Result<SparseProfile, String> {
        // A shared base contributes its globs just once. Distinguish active
        // ancestors from completed siblings so diamonds are not cycles.
        let mut pending = vec![(name, false)];
        let mut active = HashSet::new();
        let mut done = HashSet::new();
        let mut include = Vec::new();
        let mut exclude = Vec::new();
        while let Some((cur, expanded)) = pending.pop() {
            if done.contains(cur) {
                continue;
            }
            let prof = self.profiles.get(cur)
                .ok_or_else(|| format!("unknown sparse profile `{cur}`"))?;
            if expanded {
                active.remove(cur);
                done.insert(cur);
                include.extend(prof.include.iter().cloned());
                exclude.extend(prof.exclude.iter().cloned());
            } else {
                if !active.insert(cur) {
                    return Err(format!("cyclic profile inheritance at `{cur}`"));
                }
                pending.push((cur, true));
                pending.extend(prof.inherits.iter().rev().map(|p| (p.as_str(), false)));
            }
        }
        Ok(SparseProfile {
            name: name.to_string(),
            include,
            exclude,
        })
    }
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
        } else if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == '#' && !in_quotes {
            return &line[..i];
        }
    }
    line
}

fn parse_toml_string(s: &str) -> Result<String, String> {
    let s = s.trim();
    if s.len() < 2 || !s.starts_with('"') || !s.ends_with('"') {
        return Err(format!("expected quoted string, got `{s}`"));
    }
    Ok(s[1..s.len() - 1].to_string())
}

fn parse_toml_string_items(s: &str) -> Result<(Vec<String>, bool), String> {
    let mut items = Vec::new();
    let mut rest = s.trim();
    let mut closed = false;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(']') {
            closed = true;
            let _ = after;
            break;
        }
        if let Some(after) = rest.strip_prefix(',') {
            rest = after.trim();
            continue;
        }
        if !rest.starts_with('"') {
            return Err(format!("expected string or `]` in array near `{rest}`"));
        }
        let end = rest[1..]
            .find('"')
            .ok_or_else(|| format!("unterminated string near `{rest}`"))?
            + 1;
        items.push(rest[1..end].to_string());
        rest = rest[end + 1..].trim();
    }
    Ok((items, closed))
}

fn glob_match_segments(pat: &[&str], path: &[&str]) -> bool {
    if pat.is_empty() {
        return path.is_empty();
    }
    if pat[0] == "**" {
        if glob_match_segments(&pat[1..], path) {
            return true;
        }
        if !path.is_empty() && glob_match_segments(pat, &path[1..]) {
            return true;
        }
        return false;
    }
    if path.is_empty() {
        return false;
    }
    glob_match_component(pat[0].as_bytes(), path[0].as_bytes())
        && glob_match_segments(&pat[1..], &path[1..])
}

fn glob_match_component(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < text.len() {
        if pi < pat.len() && (pat[pi] == b'?' || pat[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

pub fn glob_matches(pattern: &str, path: &str) -> bool {
    if !pattern.contains('/') {
        // Bare pattern like `*.png` matches basename at any depth.
        let base = path.rsplit('/').next().unwrap_or(path);
        return glob_match_component(pattern.as_bytes(), base.as_bytes());
    }
    // Leading segments match one by one (most patterns fail on their first); only a `**`, which
    // backtracks, collects the rest.
    let mut pat_segs = pattern.split('/').filter(|s| !s.is_empty());
    let mut path_segs = path.split('/').filter(|s| !s.is_empty());
    loop {
        match (pat_segs.next(), path_segs.next()) {
            (Some("**"), seg) => {
                let pat_rest: Vec<&str> = std::iter::once("**").chain(pat_segs).collect();
                let path_rest: Vec<&str> = seg.into_iter().chain(path_segs).collect();
                return glob_match_segments(&pat_rest, &path_rest);
            }
            (Some(pat), Some(seg)) if glob_match_component(pat.as_bytes(), seg.as_bytes()) => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// Whether `dir_path` (e.g. `"os"`) can possibly contain any file matching `pattern`.
fn glob_could_match_under_dir(pattern: &str, dir_path: &str) -> bool {
    if !pattern.contains('/') {
        return true;
    }
    let pat_segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let dir_segs: Vec<&str> = dir_path.split('/').filter(|s| !s.is_empty()).collect();
    // Prefix match: every segment of `dir_segs` must match `pat_segs` up to `**`.
    for (i, dseg) in dir_segs.iter().enumerate() {
        if i >= pat_segs.len() {
            return false;
        }
        if pat_segs[i] == "**" {
            return true;
        }
        if !glob_match_component(pat_segs[i].as_bytes(), dseg.as_bytes()) {
            return false;
        }
    }
    true
}

impl SparseProfile {
    pub fn matches_file(&self, rel_path: &str) -> bool {
        if !self.include.iter().any(|p| glob_matches(p, rel_path)) {
            return false;
        }
        !self.exclude.iter().any(|p| glob_matches(p, rel_path))
    }

    pub fn should_descend(&self, dir_path: &str) -> bool {
        if dir_path.is_empty() {
            return true;
        }
        // Skip directories explicitly excluded by `**/dir/**` patterns.
        let probe = format!("{dir_path}/_");
        if self.exclude.iter().any(|p| p.ends_with("/**") && glob_matches(p, &probe)) {
            return false;
        }
        self.include
            .iter()
            .any(|p| glob_could_match_under_dir(p, dir_path))
    }
}

// ---------------------------------------------------------------------------------------------
// Pure-Rust `.git` reader (loose + packfile v2 + linked worktree support)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitObjKind {
    Commit = 1,
    Tree = 2,
    Blob = 3,
    Tag = 4,
}

impl GitObjKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Tag => "tag",
        }
    }

    fn from_type_num(t: u8) -> Result<Self, String> {
        match t {
            1 => Ok(Self::Commit),
            2 => Ok(Self::Tree),
            3 => Ok(Self::Blob),
            4 => Ok(Self::Tag),
            _ => Err(format!("unknown git object type {t}")),
        }
    }

    fn from_name(s: &str) -> Result<Self, String> {
        match s {
            "commit" => Ok(Self::Commit),
            "tree" => Ok(Self::Tree),
            "blob" => Ok(Self::Blob),
            "tag" => Ok(Self::Tag),
            _ => Err(format!("unknown git object header kind `{s}`")),
        }
    }
}

struct ParsedIdx {
    pack_path: PathBuf,
    pack_len: u64,
    fanout: [u32; 256],
    oids: Vec<[u8; 20]>,
    offsets: Vec<u64>,
    sorted_offsets: Vec<u64>,
}

impl ParsedIdx {
    fn load(idx_path: &Path) -> Result<Self, String> {
        let data = fs::read(idx_path).map_err(|e| format!("{}: {e}", idx_path.display()))?;
        if data.len() < 1072 || &data[0..4] != &[0xff, 0x74, 0x4f, 0x63] {
            return Err(format!("{}: not a v2 pack index", idx_path.display()));
        }
        let ver = u32::from_be_bytes(data[4..8].try_into().unwrap());
        if ver != 2 {
            return Err(format!("{}: unsupported idx version {ver}", idx_path.display()));
        }
        let mut fanout = [0u32; 256];
        for i in 0..256 {
            let at = 8 + i * 4;
            fanout[i] = u32::from_be_bytes(data[at..at + 4].try_into().unwrap());
        }
        let count = fanout[255] as usize;
        let oid_start = 8 + 1024;
        let crc_start = oid_start + count * 20;
        let off_start = crc_start + count * 4;
        let large_start = off_start + count * 4;
        if large_start + 40 > data.len() {
            return Err(format!("{}: truncated idx table", idx_path.display()));
        }
        let mut oids = Vec::with_capacity(count);
        for chunk in data[oid_start..crc_start].chunks_exact(20) {
            oids.push(chunk.try_into().unwrap());
        }
        let mut offsets = Vec::with_capacity(count);
        for i in 0..count {
            let at = off_start + i * 4;
            let raw = u32::from_be_bytes(data[at..at + 4].try_into().unwrap());
            if raw & 0x8000_0000 != 0 {
                let li = (raw & 0x7fff_ffff) as usize;
                let lat = large_start + li * 8;
                if lat + 8 > data.len() {
                    return Err(format!("{}: truncated large offset table", idx_path.display()));
                }
                offsets.push(u64::from_be_bytes(data[lat..lat + 8].try_into().unwrap()));
            } else {
                offsets.push(u64::from(raw));
            }
        }
        let mut sorted_offsets = offsets.clone();
        sorted_offsets.sort_unstable();
        let pack_path = idx_path.with_extension("pack");
        let pack_len = fs::metadata(&pack_path)
            .map_err(|e| format!("{}: {e}", pack_path.display()))?
            .len();
        Ok(Self {
            pack_path,
            pack_len,
            fanout,
            oids,
            offsets,
            sorted_offsets,
        })
    }

    fn find_offset(&self, oid: &[u8; 20]) -> Option<u64> {
        let b0 = usize::from(oid[0]);
        let start = if b0 == 0 { 0 } else { self.fanout[b0 - 1] as usize };
        let end = self.fanout[b0] as usize;
        self.oids[start..end]
            .binary_search(oid)
            .ok()
            .map(|i| self.offsets[start + i])
    }

    fn entry_end(&self, offset: u64) -> Option<u64> {
        let next = self.sorted_offsets.partition_point(|&o| o <= offset);
        Some(
            self.sorted_offsets
                .get(next)
                .copied()
                .unwrap_or_else(|| self.pack_len.saturating_sub(20)),
        )
    }
}

struct GitObjectStore {
    objects_dirs: Vec<PathBuf>,
    packs: Vec<(ParsedIdx, File)>,
    cache: HashMap<[u8; 20], (GitObjKind, Vec<u8>)>,
}

impl GitObjectStore {
    fn open(common_dir: &Path) -> Result<Self, String> {
        let mut objects_dirs = vec![common_dir.join("objects")];
        let alternates = common_dir.join("objects/info/alternates");
        if let Ok(text) = fs::read_to_string(&alternates) {
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let p = Path::new(line);
                let resolved = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    common_dir.join("objects").join(p)
                };
                if resolved.is_dir() {
                    objects_dirs.push(resolved);
                }
            }
        }
        let mut packs = Vec::new();
        for dir in &objects_dirs {
            let pack_dir = dir.join("pack");
            if let Ok(entries) = fs::read_dir(&pack_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.extension().is_some_and(|e| e == "idx") {
                        let idx = ParsedIdx::load(&p)?;
                        let file = File::open(&idx.pack_path)
                            .map_err(|e| format!("{}: {e}", idx.pack_path.display()))?;
                        packs.push((idx, file));
                    }
                }
            }
        }
        Ok(Self {
            objects_dirs,
            packs,
            cache: HashMap::new(),
        })
    }

    fn read_object(&mut self, oid: &[u8; 20]) -> Result<(GitObjKind, Vec<u8>), String> {
        if let Some(hit) = self.cache.get(oid) {
            return Ok(hit.clone());
        }
        // 1. Loose object lookup.
        let hex = oid_to_hex(oid);
        for dir in &self.objects_dirs {
            let p = dir.join(&hex[..2]).join(&hex[2..]);
            if p.is_file() {
                let compressed = fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
                let (raw, _) = zlib_inflate(&compressed)?;
                let nul = raw
                    .iter()
                    .position(|&b| b == 0)
                    .ok_or_else(|| format!("corrupt loose object {hex}"))?;
                let hdr = std::str::from_utf8(&raw[..nul])
                    .map_err(|_| format!("invalid header in loose object {hex}"))?;
                let (kind_str, _) = hdr
                    .split_once(' ')
                    .ok_or_else(|| format!("malformed header in loose object {hex}"))?;
                let kind = GitObjKind::from_name(kind_str)?;
                let data = raw[nul + 1..].to_vec();
                if hash_git_object(kind.as_str(), &data) != *oid {
                    return Err(format!("loose object hash mismatch for {hex}"));
                }
                if kind != GitObjKind::Blob || data.len() <= 65536 {
                    self.cache.insert(*oid, (kind, data.clone()));
                }
                return Ok((kind, data));
            }
        }
        // 2. Packfile lookup.
        for pi in 0..self.packs.len() {
            if let Some(off) = self.packs[pi].0.find_offset(oid) {
                let (kind, data) = self.read_from_pack(pi, off)?;
                if hash_git_object(kind.as_str(), &data) != *oid {
                    return Err(format!("packed object hash mismatch for {hex}"));
                }
                if kind != GitObjKind::Blob || data.len() <= 65536 {
                    self.cache.insert(*oid, (kind, data.clone()));
                }
                return Ok((kind, data));
            }
        }
        Err(format!("git object {hex} not found"))
    }

    fn read_from_pack(&mut self, pack_idx: usize, offset: u64) -> Result<(GitObjKind, Vec<u8>), String> {
        let mut chain: Vec<(usize, u64)> = Vec::new();
        let mut cur = (pack_idx, offset);
        let mut seen = HashSet::new();

        let (kind, mut data) = loop {
            if !seen.insert(cur) {
                return Err("cyclic delta chain in git pack".into());
            }
            let (pi, off) = cur;
            let raw = self.read_raw_pack_entry(pi, off)?;
            let (type_num, _, mut pos) = parse_pack_entry_header(&raw)?;
            match type_num {
                1..=4 => {
                    let (inflated, _) = zlib_inflate(&raw[pos..])?;
                    break (GitObjKind::from_type_num(type_num)?, inflated);
                }
                6 => {
                    let dist = parse_ofs_delta_dist(&raw, &mut pos)?;
                    let base_off = off.checked_sub(dist).ok_or("ofs-delta underflow")?;
                    chain.push((pi, off));
                    cur = (pi, base_off);
                }
                7 => {
                    if pos + 20 > raw.len() {
                        return Err("truncated ref-delta oid".into());
                    }
                    let base_oid: [u8; 20] = raw[pos..pos + 20].try_into().unwrap();
                    chain.push((pi, off));
                    if let Some(hit) = self.cache.get(&base_oid) {
                        break hit.clone();
                    }
                    // Find base in packs or loose objects.
                    let mut found = None;
                    for (j, (idx, _)) in self.packs.iter().enumerate() {
                        if let Some(boff) = idx.find_offset(&base_oid) {
                            found = Some((j, boff));
                            break;
                        }
                    }
                    if let Some(next) = found {
                        cur = next;
                    } else {
                        break self.read_object(&base_oid)?;
                    }
                }
                _ => return Err(format!("unsupported pack type {type_num}")),
            }
        };

        while let Some((pi, off)) = chain.pop() {
            let raw = self.read_raw_pack_entry(pi, off)?;
            let (type_num, _, mut pos) = parse_pack_entry_header(&raw)?;
            if type_num == 6 {
                let _ = parse_ofs_delta_dist(&raw, &mut pos)?;
            } else if type_num == 7 {
                pos += 20;
            }
            let (delta, _) = zlib_inflate(&raw[pos..])?;
            data = apply_git_delta(&data, &delta)?;
        }
        Ok((kind, data))
    }

    fn read_raw_pack_entry(&self, pack_idx: usize, offset: u64) -> Result<Vec<u8>, String> {
        let (idx, file) = &self.packs[pack_idx];
        let end = idx
            .entry_end(offset)
            .ok_or_else(|| format!("offset {offset} missing from pack idx"))?;
        let len = usize::try_from(end.saturating_sub(offset))
            .map_err(|_| "pack entry too large".to_string())?;
        let mut buf = vec![0u8; len];
        file.read_exact_at(&mut buf, offset)
            .map_err(|e| format!("read pack at {offset}: {e}"))?;
        Ok(buf)
    }
}

fn parse_pack_entry_header(raw: &[u8]) -> Result<(u8, usize, usize), String> {
    if raw.is_empty() {
        return Err("empty pack entry".into());
    }
    let first = raw[0];
    let kind = (first >> 4) & 7;
    let mut size = usize::from(first & 0x0f);
    let mut pos = 1usize;
    let mut byte = first;
    let mut shift = 4usize;
    while byte & 0x80 != 0 {
        byte = *raw.get(pos).ok_or("truncated pack size varint")?;
        pos += 1;
        size |= usize::from(byte & 0x7f) << shift;
        shift += 7;
    }
    Ok((kind, size, pos))
}

fn parse_ofs_delta_dist(raw: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut b = *raw.get(*pos).ok_or("truncated ofs-delta")?;
    *pos += 1;
    let mut dist = u64::from(b & 0x7f);
    while b & 0x80 != 0 {
        b = *raw.get(*pos).ok_or("truncated ofs-delta")?;
        *pos += 1;
        dist = ((dist + 1) << 7) | u64::from(b & 0x7f);
    }
    Ok(dist)
}

fn read_delta_varint(delta: &[u8], pos: &mut usize) -> Result<usize, String> {
    let mut val = 0usize;
    let mut shift = 0usize;
    loop {
        let b = *delta.get(*pos).ok_or("truncated delta size")?;
        *pos += 1;
        val |= usize::from(b & 0x7f) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            return Ok(val);
        }
    }
}

fn apply_git_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, String> {
    let mut pos = 0usize;
    let base_len = read_delta_varint(delta, &mut pos)?;
    if base_len != base.len() {
        return Err(format!("delta base size mismatch: expected {base_len}, got {}", base.len()));
    }
    let res_len = read_delta_varint(delta, &mut pos)?;
    let mut out = Vec::with_capacity(res_len);
    while pos < delta.len() {
        let cmd = delta[pos];
        pos += 1;
        if cmd & 0x80 != 0 {
            let mut off = 0u32;
            let mut sz = 0u32;
            for i in 0..4 {
                if cmd & (1 << i) != 0 {
                    off |= u32::from(*delta.get(pos).ok_or("truncated delta copy")?) << (i * 8);
                    pos += 1;
                }
            }
            for i in 0..3 {
                if cmd & (0x10 << i) != 0 {
                    sz |= u32::from(*delta.get(pos).ok_or("truncated delta copy")?) << (i * 8);
                    pos += 1;
                }
            }
            if sz == 0 {
                sz = 0x10000;
            }
            let start = off as usize;
            let end = start + sz as usize;
            if end > base.len() {
                return Err("delta copy out of range".into());
            }
            out.extend_from_slice(&base[start..end]);
        } else if cmd > 0 {
            let n = usize::from(cmd);
            if pos + n > delta.len() {
                return Err("delta insert truncated".into());
            }
            out.extend_from_slice(&delta[pos..pos + n]);
            pos += n;
        } else {
            return Err("reserved delta opcode 0".into());
        }
    }
    if out.len() != res_len {
        return Err(format!("delta result size mismatch: expected {res_len}, got {}", out.len()));
    }
    Ok(out)
}

fn resolve_git_dirs(repo_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = repo_root.join(".git");
    if dot_git.is_dir() {
        return Some((dot_git.clone(), dot_git));
    }
    if dot_git.is_file() {
        let content = fs::read_to_string(&dot_git).ok()?;
        let line = content.lines().next()?.trim();
        let raw = line.strip_prefix("gitdir:")?.trim();
        let git_dir = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            repo_root.join(raw)
        };
        let common_dir = if let Ok(cd) = fs::read_to_string(git_dir.join("commondir")) {
            let rel = cd.trim();
            if Path::new(rel).is_absolute() {
                PathBuf::from(rel)
            } else {
                git_dir.join(rel)
            }
        } else {
            git_dir.clone()
        };
        return Some((git_dir, common_dir));
    }
    None
}

fn read_ref_oid(git_dir: &Path, common_dir: &Path, ref_name: &str) -> Result<[u8; 20], String> {
    for base in [git_dir, common_dir] {
        let p = base.join(ref_name);
        if p.is_file() {
            let text = fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            let line = text.trim();
            if let Some(target) = line.strip_prefix("ref:") {
                return read_ref_oid(git_dir, common_dir, target.trim());
            }
            return hex_to_oid(line);
        }
    }
    let packed = common_dir.join("packed-refs");
    if packed.is_file() {
        let text = fs::read_to_string(&packed).map_err(|e| format!("{}: {e}", packed.display()))?;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                continue;
            }
            if let Some((oid_hex, name)) = line.split_once(' ') {
                if name == ref_name {
                    return hex_to_oid(oid_hex);
                }
            }
        }
    }
    Err(format!("ref `{ref_name}` not found"))
}

fn read_head(git_dir: &Path, common_dir: &Path) -> Result<(String, [u8; 20]), String> {
    let head_path = git_dir.join("HEAD");
    let text = fs::read_to_string(&head_path)
        .map_err(|e| format!("{}: {e}", head_path.display()))?;
    let line = text.trim();
    if let Some(sym) = line.strip_prefix("ref:") {
        let ref_name = sym.trim().to_string();
        let oid = read_ref_oid(git_dir, common_dir, &ref_name)?;
        Ok((ref_name, oid))
    } else {
        Ok(("refs/heads/main".to_string(), hex_to_oid(line)?))
    }
}

fn parse_commit_tree_oid(commit_bytes: &[u8]) -> Result<[u8; 20], String> {
    let text = std::str::from_utf8(commit_bytes).map_err(|_| "commit not UTF-8")?;
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        if let Some(hex) = line.strip_prefix("tree ") {
            return hex_to_oid(hex);
        }
    }
    Err("commit missing `tree` header".into())
}

struct ParsedTreeEntry {
    mode: u32,
    name: String,
    oid: [u8; 20],
}

fn parse_tree_entries(data: &[u8]) -> Result<Vec<ParsedTreeEntry>, String> {
    let mut entries = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let sp = data[pos..]
            .iter()
            .position(|&b| b == b' ')
            .ok_or("tree entry missing space")?
            + pos;
        let mode_str = std::str::from_utf8(&data[pos..sp]).map_err(|_| "bad tree mode")?;
        let mode = u32::from_str_radix(mode_str, 8).map_err(|_| "bad octal tree mode")?;
        let nul = data[sp + 1..]
            .iter()
            .position(|&b| b == 0)
            .ok_or("tree entry missing nul")?
            + sp
            + 1;
        let name = std::str::from_utf8(&data[sp + 1..nul])
            .map_err(|_| "bad tree name utf8")?
            .to_string();
        let sha_start = nul + 1;
        let sha_end = sha_start + 20;
        if sha_end > data.len() {
            return Err("truncated tree entry oid".into());
        }
        let oid: [u8; 20] = data[sha_start..sha_end].try_into().unwrap();
        entries.push(ParsedTreeEntry { mode, name, oid });
        pos = sha_end;
    }
    Ok(entries)
}

// ---------------------------------------------------------------------------------------------
// Sparse PACK v2 + .idx v2 + MKPGIT01 Builder
// ---------------------------------------------------------------------------------------------

struct PackObject {
    oid: [u8; 20],
    kind: GitObjKind,
    data: Vec<u8>,
    hint: String,
}

#[derive(Clone, Debug)]
pub struct SparsePackResult {
    pub head_commit_oid: [u8; 20],
    pub root_tree_oid: [u8; 20],
    pub branch_ref: String,
    pub real_git_mode: bool,
    pub contains_std: bool,
    pub object_count: u32,
    pub blob_count: usize,
    pub tree_count: usize,
    pub ofs_delta_count: u32,
    pub raw_source_bytes: usize,
    pub pack: Vec<u8>,
    pub idx: Vec<u8>,
    pub extent_image: Vec<u8>,
    pub extent_byte_len: u64,
    /// `(repo-relative path, blob OID)` for every materialized blob in the sparse pack.
    pub materialized_blobs: Vec<(String, [u8; 20])>,
}

fn write_pack_hdr(out: &mut Vec<u8>, type_num: u8, mut size: usize) {
    let mut byte = (type_num << 4) | (size & 0x0f) as u8;
    size >>= 4;
    while size > 0 {
        out.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    out.push(byte);
}

fn write_ofs_distance(out: &mut Vec<u8>, mut dist: u64) {
    let mut buf = [0u8; 10];
    let mut n = 0;
    buf[n] = (dist & 0x7f) as u8;
    n += 1;
    dist >>= 7;
    while dist > 0 {
        dist -= 1;
        buf[n] = 0x80 | (dist & 0x7f) as u8;
        n += 1;
        dist >>= 7;
    }
    while n > 0 {
        n -= 1;
        out.push(buf[n]);
    }
}

fn write_delta_varint(out: &mut Vec<u8>, mut val: usize) {
    loop {
        let b = (val & 0x7f) as u8;
        val >>= 7;
        if val == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

fn emit_copy(out: &mut Vec<u8>, mut off: usize, mut size: usize) {
    while size > 0 {
        let chunk = size.min(0x1_0000);
        let enc_sz = if chunk == 0x1_0000 { 0u32 } else { chunk as u32 };
        let enc_off = off as u32;
        let mut cmd = 0x80u8;
        let at = out.len();
        out.push(0);
        for (i, b) in enc_off.to_le_bytes().iter().enumerate() {
            if *b != 0 {
                cmd |= 1 << i;
                out.push(*b);
            }
        }
        for (i, b) in enc_sz.to_le_bytes().iter().take(3).enumerate() {
            if *b != 0 {
                cmd |= 0x10 << i;
                out.push(*b);
            }
        }
        out[at] = cmd;
        off += chunk;
        size -= chunk;
    }
}

fn emit_insert(out: &mut Vec<u8>, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        let take = bytes.len().min(127);
        out.push(take as u8);
        out.extend_from_slice(&bytes[..take]);
        bytes = &bytes[take..];
    }
}

fn chunk_hash16(b: &[u8]) -> u64 {
    let lo = u64::from_le_bytes(b[0..8].try_into().unwrap());
    let hi = u64::from_le_bytes(b[8..16].try_into().unwrap());
    lo.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ hi.wrapping_mul(0xBF58_476D_1CE4_E5B9)
}

struct DeltaIndex {
    buckets: Vec<u32>,
    next: Vec<u32>,
    mask: usize,
    step: usize,
}

impl DeltaIndex {
    fn build(base: &[u8]) -> Self {
        let step = if base.len() <= 16 * 1024 { 8 } else { 16 };
        let count = base.len().saturating_sub(15) / step;
        let table = (count * 2).next_power_of_two().clamp(64, 1 << 15);
        let mask = table - 1;
        let mut buckets = vec![u32::MAX; table];
        let mut next = vec![u32::MAX; count];
        for i in 0..count {
            let off = i * step;
            let slot = (chunk_hash16(&base[off..off + 16]) as usize) & mask;
            next[i] = buckets[slot];
            buckets[slot] = i as u32;
        }
        Self { buckets, next, mask, step }
    }
}

fn bloom64(data: &[u8]) -> u64 {
    let step = if data.len() <= 16 * 1024 { 8 } else { 16 };
    let mut b = 0u64;
    let mut off = 0;
    while off + 16 <= data.len() {
        let h = chunk_hash16(&data[off..off + 16]);
        b |= 1u64 << ((h >> 58) as u32);
        off += step;
    }
    b
}

fn make_delta(base: &[u8], idx: &DeltaIndex, target: &[u8], max_len: usize) -> Option<Vec<u8>> {
    if base.len() < 16 || target.len() < 16 || max_len < 16 {
        return None;
    }
    let mut out = Vec::with_capacity(max_len.min(target.len() / 2 + 32));
    write_delta_varint(&mut out, base.len());
    write_delta_varint(&mut out, target.len());
    let mut pos = 0usize;
    let mut lit = 0usize;
    while pos + 16 <= target.len() {
        let slot = (chunk_hash16(&target[pos..pos + 16]) as usize) & idx.mask;
        let mut cur = idx.buckets[slot];
        let mut best_off = 0usize;
        let mut best_len = 0usize;
        let mut probes = 0usize;
        while cur != u32::MAX && probes < 6 {
            probes += 1;
            let boff = (cur as usize) * idx.step;
            if base[boff..boff + 16] == target[pos..pos + 16] {
                let mut l = 16usize;
                let max_l = (base.len() - boff).min(target.len() - pos);
                while l + 8 <= max_l && base[boff + l..boff + l + 8] == target[pos + l..pos + l + 8]
                {
                    l += 8;
                }
                while l < max_l && base[boff + l] == target[pos + l] {
                    l += 1;
                }
                if l > best_len {
                    best_len = l;
                    best_off = boff;
                    if l >= 256 {
                        break;
                    }
                }
            }
            cur = idx.next[cur as usize];
        }
        if best_len >= 16 {
            if pos > lit {
                emit_insert(&mut out, &target[lit..pos]);
            }
            emit_copy(&mut out, best_off, best_len);
            pos += best_len;
            lit = pos;
            if out.len() >= max_len {
                return None;
            }
        } else {
            pos += 1;
            if out.len() + (pos - lit) >= max_len {
                return None;
            }
        }
    }
    if lit < target.len() {
        emit_insert(&mut out, &target[lit..]);
    }
    (out.len() < max_len).then_some(out)
}

fn build_pack_and_idx(objects: Vec<PackObject>) -> (Vec<u8>, Vec<u8>, u32) {
    let mut dedup: HashMap<[u8; 20], PackObject> = HashMap::with_capacity(objects.len());
    for obj in objects {
        dedup.entry(obj.oid).or_insert(obj);
    }
    let mut ordered: Vec<PackObject> = dedup.into_values().collect();
    ordered.sort_unstable_by(|a, b| {
        fn split(p: &str) -> (&str, &str) {
            let base = p.rsplit('/').next().unwrap_or(p);
            let ext = base.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
            (ext, base)
        }
        let (ae, ab) = split(&a.hint);
        let (be, bb) = split(&b.hint);
        (a.kind as u8, ae, ab, Reverse(a.data.len()), a.oid).cmp(&(
            b.kind as u8,
            be,
            bb,
            Reverse(b.data.len()),
            b.oid,
        ))
    });

    let mut pack = Vec::with_capacity(ordered.iter().map(|o| o.data.len() / 3 + 32).sum::<usize>() + 64);
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2u32.to_be_bytes());
    pack.extend_from_slice(&(ordered.len() as u32).to_be_bytes());

    struct Win<'a> {
        kind: GitObjKind,
        offset: u64,
        depth: usize,
        data: &'a [u8],
        bloom: u64,
        index: Option<DeltaIndex>,
    }

    const WINDOW: usize = 32;
    const MAX_DEPTH: usize = 50;
    let mut window: VecDeque<Win<'_>> = VecDeque::with_capacity(WINDOW + 1);
    let mut entries: Vec<([u8; 20], u64, u64)> = Vec::with_capacity(ordered.len());
    let mut ofs_deltas = 0u32;

    for obj in &ordered {
        let offset = pack.len() as u64;
        let bloom = if obj.data.len() >= 32 && obj.data.len() <= 512 * 1024 {
            bloom64(&obj.data)
        } else {
            0
        };
        let mut best: Option<(u64, usize, Vec<u8>)> = None;
        if obj.data.len() >= 32 && obj.data.len() <= 512 * 1024 {
            let mut max_len = obj.data.len() * 3 / 4;
            for cand in window.iter_mut().rev() {
                if cand.kind != obj.kind || cand.depth >= MAX_DEPTH {
                    continue;
                }
                if cand.data.len() > obj.data.len() * 4 || obj.data.len() > cand.data.len() * 4 {
                    continue;
                }
                if bloom != 0 && (bloom & cand.bloom).count_ones() < (bloom.count_ones() / 4).max(1)
                {
                    continue;
                }
                let index = cand.index.get_or_insert_with(|| DeltaIndex::build(cand.data));
                if let Some(delta) = make_delta(cand.data, index, &obj.data, max_len) {
                    max_len = delta.len();
                    best = Some((cand.offset, cand.depth + 1, delta));
                }
            }
        }
        let depth = if let Some((base_off, ddepth, delta)) = best {
            let comp = zlib_deflate(&delta);
            write_pack_hdr(&mut pack, 6, delta.len());
            write_ofs_distance(&mut pack, offset - base_off);
            pack.extend_from_slice(&comp);
            ofs_deltas += 1;
            ddepth
        } else {
            write_pack_hdr(&mut pack, obj.kind as u8, obj.data.len());
            pack.extend_from_slice(&zlib_deflate(&obj.data));
            0
        };
        let end = pack.len() as u64;
        entries.push((obj.oid, offset, end));
        if obj.data.len() >= 32 && obj.data.len() <= 512 * 1024 {
            if window.len() == WINDOW {
                window.pop_front();
            }
            window.push_back(Win {
                kind: obj.kind,
                offset,
                depth,
                data: &obj.data,
                bloom,
                index: None,
            });
        }
    }

    let mut sha = Sha1::new();
    sha.update(&pack);
    let pack_sha1 = sha.finalize();
    pack.extend_from_slice(&pack_sha1);

    // Build standard Git .idx v2.
    entries.sort_unstable_by_key(|e| e.0);
    let mut idx = Vec::with_capacity(1072 + entries.len() * 28);
    idx.extend_from_slice(&[0xff, 0x74, 0x4f, 0x63]);
    idx.extend_from_slice(&2u32.to_be_bytes());
    let mut fanout = [0u32; 256];
    for e in &entries {
        fanout[usize::from(e.0[0])] += 1;
    }
    let mut total = 0u32;
    for c in fanout {
        total += c;
        idx.extend_from_slice(&total.to_be_bytes());
    }
    for e in &entries {
        idx.extend_from_slice(&e.0);
    }
    for (_, start, end) in &entries {
        let crc = crc32_ieee(&pack[*start as usize..*end as usize]);
        idx.extend_from_slice(&crc.to_be_bytes());
    }
    let mut large = Vec::new();
    for (_, off, _) in &entries {
        let v = if *off < 0x8000_0000 {
            *off as u32
        } else {
            let slot = 0x8000_0000 | large.len() as u32;
            large.push(*off);
            slot
        };
        idx.extend_from_slice(&v.to_be_bytes());
    }
    for off in large {
        idx.extend_from_slice(&off.to_be_bytes());
    }
    idx.extend_from_slice(&pack_sha1);
    let mut isha = Sha1::new();
    isha.update(&idx);
    idx.extend_from_slice(&isha.finalize());
    (pack, idx, ofs_deltas)
}

fn collect_real_git_sparse(
    store: &mut GitObjectStore,
    profile: &SparseProfile,
    tree_oid: [u8; 20],
    prefix: &str,
    objects: &mut Vec<PackObject>,
    materialized: &mut Vec<(String, [u8; 20])>,
    seen_trees: &mut HashSet<[u8; 20]>,
) -> Result<(usize, usize, usize), String> {
    let (kind, raw) = store.read_object(&tree_oid)?;
    if kind != GitObjKind::Tree {
        return Err(format!("expected tree for {}, got {:?}", oid_to_hex(&tree_oid), kind));
    }
    let entries = parse_tree_entries(&raw)?;
    let mut blobs = 0usize;
    let mut trees = 0usize;
    let mut raw_bytes = 0usize;
    let mut kept_any = prefix.is_empty();

    for entry in entries {
        let path = if prefix.is_empty() {
            entry.name.clone()
        } else {
            format!("{prefix}/{}", entry.name)
        };
        if entry.mode == 0o040000 {
            if profile.should_descend(&path) {
                let (b, t, r) = collect_real_git_sparse(
                    store,
                    profile,
                    entry.oid,
                    &path,
                    objects,
                    materialized,
                    seen_trees,
                )?;
                if b > 0 {
                    kept_any = true;
                    blobs += b;
                    trees += t;
                    raw_bytes += r;
                }
            }
        } else if (entry.mode & 0o170000) == 0o100000 {
            if profile.matches_file(&path) {
                let (bk, bdata) = store.read_object(&entry.oid)?;
                if bk != GitObjKind::Blob {
                    return Err(format!("expected blob at {path}"));
                }
                raw_bytes += bdata.len();
                materialized.push((path.clone(), entry.oid));
                objects.push(PackObject {
                    oid: entry.oid,
                    kind: GitObjKind::Blob,
                    data: bdata,
                    hint: path,
                });
                blobs += 1;
                kept_any = true;
            }
        }
    }

    if kept_any && seen_trees.insert(tree_oid) {
        objects.push(PackObject {
            oid: tree_oid,
            kind: GitObjKind::Tree,
            data: raw,
            hint: prefix.to_string(),
        });
        trees += 1;
    }
    Ok((blobs, trees, raw_bytes))
}

fn collect_snapshot_files(
    root: &Path,
    dir: &Path,
    rel_dir: &str,
    profile: &SparseProfile,
    out: &mut Vec<(String, u32, Vec<u8>)>,
) -> Result<(), String> {
    if !profile.should_descend(rel_dir) {
        return Ok(());
    }
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        let ft = entry.file_type().map_err(|e| format!("{}: {e}", path.display()))?;
        let rel = if rel_dir.is_empty() {
            name
        } else {
            format!("{rel_dir}/{name}")
        };
        if ft.is_dir() {
            collect_snapshot_files(root, &path, &rel, profile, out)?;
        } else if ft.is_file() && profile.matches_file(&rel) {
            let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                let perm = fs::metadata(&path).map(|m| m.permissions().mode()).unwrap_or(0o644);
                if perm & 0o111 != 0 { 0o100755 } else { 0o100644 }
            };
            #[cfg(not(unix))]
            let mode = 0o100644;
            out.push((rel, mode, bytes));
        }
    }
    Ok(())
}

fn build_snapshot_objects(
    repo_root: &Path,
    profile: &SparseProfile,
) -> Result<([u8; 20], [u8; 20], Vec<PackObject>, Vec<(String, [u8; 20])>, usize, usize, usize), String> {
    let mut files = Vec::new();
    collect_snapshot_files(repo_root, repo_root, "", profile, &mut files)?;

    #[derive(Default)]
    struct DirNode {
        dirs: HashMap<String, DirNode>,
        files: Vec<(String, u32, [u8; 20])>,
    }

    let mut root_dir = DirNode::default();
    let mut objects = Vec::new();
    let mut materialized = Vec::new();
    let mut raw_bytes = 0usize;

    for (rel, mode, bytes) in files {
        let oid = hash_git_object("blob", &bytes);
        raw_bytes += bytes.len();
        materialized.push((rel.clone(), oid));
        objects.push(PackObject {
            oid,
            kind: GitObjKind::Blob,
            data: bytes,
            hint: rel.clone(),
        });
        let parts: Vec<&str> = rel.split('/').collect();
        let mut node = &mut root_dir;
        for &d in &parts[..parts.len() - 1] {
            node = node.dirs.entry(d.to_string()).or_default();
        }
        node.files.push((parts[parts.len() - 1].to_string(), mode, oid));
    }

    fn emit_tree(
        node: &DirNode,
        prefix: &str,
        objects: &mut Vec<PackObject>,
        tree_count: &mut usize,
    ) -> [u8; 20] {
        let mut entries: Vec<(u32, String, [u8; 20])> = Vec::new();
        for (name, sub) in &node.dirs {
            let sub_prefix = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let oid = emit_tree(sub, &sub_prefix, objects, tree_count);
            entries.push((0o040000, name.clone(), oid));
        }
        for (name, mode, oid) in &node.files {
            entries.push((*mode, name.clone(), *oid));
        }
        entries.sort_by(|a, b| {
            let ak = if a.0 == 0o040000 { format!("{}/", a.1) } else { a.1.clone() };
            let bk = if b.0 == 0o040000 { format!("{}/", b.1) } else { b.1.clone() };
            ak.as_bytes().cmp(bk.as_bytes())
        });
        let mut buf = Vec::new();
        for (mode, name, oid) in entries {
            buf.extend_from_slice(format!("{mode:o} {name}").as_bytes());
            buf.push(0);
            buf.extend_from_slice(&oid);
        }
        let oid = hash_git_object("tree", &buf);
        objects.push(PackObject {
            oid,
            kind: GitObjKind::Tree,
            data: buf,
            hint: prefix.to_string(),
        });
        *tree_count += 1;
        oid
    }

    let mut tree_count = 0usize;
    let root_tree_oid = emit_tree(&root_dir, "", &mut objects, &mut tree_count);
    let commit_data = format!(
        "tree {}\nauthor MakepadOS <os@makepad.dev> 0 +0000\ncommitter MakepadOS <os@makepad.dev> 0 +0000\n\nMakepadOS sparse snapshot ({})\n",
        oid_to_hex(&root_tree_oid),
        profile.name
    )
    .into_bytes();
    let head_commit_oid = hash_git_object("commit", &commit_data);
    objects.push(PackObject {
        oid: head_commit_oid,
        kind: GitObjKind::Commit,
        data: commit_data,
        hint: String::new(),
    });
    let blob_count = materialized.len();
    Ok((
        head_commit_oid,
        root_tree_oid,
        objects,
        materialized,
        blob_count,
        tree_count,
        raw_bytes,
    ))
}

/// Build a sparse Git PACK v2 + `.idx` v2 + `MKPGIT01` extent image for `profile_name`.
pub fn build_sparse_git_pack(
    repo_root: &Path,
    manifest: &SparseManifest,
    profile_name: &str,
) -> Result<SparsePackResult, String> {
    let profile = manifest.resolve_profile(profile_name)?;

    let (
        head_commit_oid,
        root_tree_oid,
        branch_ref,
        real_git_mode,
        objects,
        materialized_blobs,
        blob_count,
        tree_count,
        raw_source_bytes,
    ) = if let Some((git_dir, common_dir)) = resolve_git_dirs(repo_root) {
        let (branch_ref, head_oid) = read_head(&git_dir, &common_dir)?;
        let mut obj_store = GitObjectStore::open(&common_dir)?;
        let (ck, commit_raw) = obj_store.read_object(&head_oid)?;
        if ck != GitObjKind::Commit {
            return Err("HEAD does not point to a commit object".into());
        }
        let root_tree_oid = parse_commit_tree_oid(&commit_raw)?;
        let mut objects = vec![PackObject {
            oid: head_oid,
            kind: GitObjKind::Commit,
            data: commit_raw,
            hint: String::new(),
        }];
        let mut materialized = Vec::new();
        let mut seen_trees = HashSet::new();
        let (blobs, trees, raw_bytes) = collect_real_git_sparse(
            &mut obj_store,
            &profile,
            root_tree_oid,
            "",
            &mut objects,
            &mut materialized,
            &mut seen_trees,
        )?;
        (
            head_oid,
            root_tree_oid,
            branch_ref,
            true,
            objects,
            materialized,
            blobs,
            trees,
            raw_bytes,
        )
    } else {
        let (head, root, objects, mat, blobs, trees, raw_bytes) =
            build_snapshot_objects(repo_root, &profile)?;
        (
            head,
            root,
            "refs/heads/main".to_string(),
            false,
            objects,
            mat,
            blobs,
            trees,
            raw_bytes,
        )
    };

    let contains_std = materialized_blobs
        .iter()
        .any(|(p, _)| p.starts_with("libs/relax/compiler/std/"));
    let (pack, idx, ofs_delta_count) = build_pack_and_idx(objects);
    let object_count = u32::from_be_bytes(pack[8..12].try_into().unwrap());

    let header_branch = if branch_ref.len() <= 40 {
        branch_ref.as_str()
    } else {
        "refs/heads/main"
    };
    let flags = GIT_EXTENT_FLAG_SPARSE_TREE
        | if contains_std {
            GIT_EXTENT_FLAG_CONTAINS_STD
        } else {
            0
        };
    let (pack_offset, idx_offset, total_len) =
        git_pack_extent_layout(pack.len() as u64, idx.len() as u64)
            .map_err(|e| format!("extent layout: {e:?}"))?;
    let hdr = GitPackExtentHeader::new(
        head_commit_oid,
        root_tree_oid,
        flags,
        pack.len() as u64,
        idx.len() as u64,
        header_branch,
    )
    .map_err(|e| format!("git pack header: {e:?}"))?;

    let mut extent_image = vec![0u8; (total_len as usize).next_multiple_of(STORE_BLOCK_SIZE)];
    hdr.encode(&mut extent_image[..GIT_PACK_HEADER_LEN])
        .map_err(|e| format!("encode git pack header: {e:?}"))?;
    extent_image[pack_offset as usize..pack_offset as usize + pack.len()].copy_from_slice(&pack);
    extent_image[idx_offset as usize..idx_offset as usize + idx.len()].copy_from_slice(&idx);

    // Self-verify header decode immediately.
    GitPackExtentHeader::decode(&extent_image, total_len)
        .map_err(|e| format!("verify git pack header: {e:?}"))?;

    Ok(SparsePackResult {
        head_commit_oid,
        root_tree_oid,
        branch_ref,
        real_git_mode,
        contains_std,
        object_count,
        blob_count,
        tree_count,
        ofs_delta_count,
        raw_source_bytes,
        pack,
        idx,
        extent_image,
        extent_byte_len: total_len,
        materialized_blobs,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GitMount {
    Base,
    Apps,
}

impl GitMount {
    /// A sparse Git tree can name files for which no blob was packed. An
    /// existing checkout also packs its committed HEAD, not working edits.
    pub fn check_sources(self, repo: &Path, profile: &str, result: &SparsePackResult) -> Result<(), String> {
        let required: &[&str] = match (self, profile) {
            (Self::Base, "jit-wm-apps") => &[
                "Cargo.toml", "apps/wm/Cargo.toml", "apps/wm/src/main.rs", "libs/relax/compiler/std/core/lib.rs",
                "libs/devhub/client/src/ask.rs", "libs/app_registry/apps.json",
            ],
            (Self::Apps, "apps-msh") => &[
                "Cargo.toml", "src/lib.rs", "msh/Cargo.toml", "msh/src/main.rs", "msh/src/lib.rs",
                "msh/src/providers/mod.rs", "msh/src/providers/devhub.rs",
            ],
            (Self::Apps, "apps-dso") => &["Cargo.toml", "src/lib.rs", "dso/Cargo.toml"],
            (Self::Base, "apps-msh" | "apps-dso") => return Err(format!("{profile} needs --mount apps")),
            (Self::Apps, _) => return Err(format!("--mount apps requires an apps repository profile, got {profile}")),
            _ => return Ok(()),
        };
        for &path in required {
            if !result.materialized_blobs.iter().any(|(p, _)| p == path) {
                return Err(format!("{profile}: missing packed file {path}, check the repository and its HEAD"));
            }
        }
        if result.real_git_mode {
            for (path, oid) in &result.materialized_blobs {
                let file = repo.join(path);
                let error = |e| format!("{profile}: {path}: {e}");
                let blob = makepad_git::oid::ObjectId::from_bytes(*oid);
                if !file.symlink_metadata().map_err(error)?.is_file()
                    || !makepad_git::text_clean::worktree_matches_blob(repo, path, &fs::read(&file).map_err(error)?, blob) {
                    return Err(format!("{profile}: {path} differs from packed HEAD"));
                }
            }
        }
        Ok(())
    }
}

/// Publish the verified pack and its refs together. A nested repository is
/// mounted at the HEAD in its own header and never changes the base refs.
pub fn install_sparse_git_pack<D: BlockDevice>(
    dev: &mut D,
    result: &SparsePackResult,
    mount: GitMount,
) -> Result<(u64, u64), String> {
    let mut ws = vec![0u8; workspace_len(dev.block_count())];
    let mut store = Store::mount(&mut *dev, &mut ws).map_err(|e| format!("store mount: {e:?}"))?;
    let id = match mount {
        GitMount::Base => STORE_EXTENT_ID_GIT_PACK,
        GitMount::Apps => {
            let base = store.find_extent(STORE_EXTENT_ID_GIT_PACK).map_err(|e| format!("base pack: {e:?}"))?
                .filter(|ext| ext.kind == EXTENT_KIND_GIT_PACK).ok_or("install the base Git pack before --mount apps")?;
            let mut first = [0; STORE_BLOCK_SIZE];
            store.read_extent(&base, 0, &mut first).map_err(|e| format!("read base pack: {e:?}"))?;
            GitPackExtentHeader::decode(&first, base.byte_len).map_err(|e| format!("base pack header: {e:?}"))?;
            STORE_EXTENT_ID_GIT_PACK_APPS
        }
    };
    if store.find_extent(id).map_err(|e| format!("extent lookup: {e:?}"))?.is_some() {
        store.stage_free_extent(id).map_err(|e| format!("free old git pack extent: {e:?}"))?;
    }
    let extent = store
        .stage_alloc_extent(id, result.extent_byte_len, false, EXTENT_KIND_GIT_PACK)
        .map_err(|e| format!("alloc git pack extent ({} bytes): {e:?}", result.extent_byte_len))?;
    store
        .write_extent(&extent, 0, &result.extent_image)
        .map_err(|e| format!("write git pack extent: {e:?}"))?;
    store.flush().map_err(|e| format!("flush extent: {e:?}"))?;

    let mut buffer = vec![0; result.extent_image.len().min(256 << 10)];
    let mut offset = 0;
    for expected in result.extent_image.chunks(buffer.len()) {
        let read = &mut buffer[..expected.len()];
        store.read_extent(&extent, offset, read).map_err(|e| format!("read git pack: {e:?}"))?;
        if read != expected { return Err(format!("git pack mismatch at block {offset}")); }
        offset += (expected.len() / STORE_BLOCK_SIZE) as u64;
    }
    if mount == GitMount::Base {
        let head_hex = format!("{}\n", oid_to_hex(&result.head_commit_oid));
        let head_sym = format!("ref: {}\n", result.branch_ref);
        let ref_key = format!("/git/{}", result.branch_ref);
        store.stage_put_kv(b"/git/HEAD", head_sym.as_bytes()).map_err(|e| format!("put /git/HEAD: {e:?}"))?;
        store.stage_put_kv(ref_key.as_bytes(), head_hex.as_bytes()).map_err(|e| format!("put {ref_key}: {e:?}"))?;
        store.stage_put_kv(b"/git/shallow", head_hex.as_bytes()).map_err(|e| format!("put /git/shallow: {e:?}"))?;
    }
    store.commit().map_err(|e| format!("commit git pack: {e:?}"))?;
    Ok((extent.start_block, extent.block_count))
}

// Use the same JSON reader Relax uses for Cargo's graph, without a host tool dependency.
#[cfg(test)]
#[path = "../../../libs/relax/base/src/json.rs"]
#[allow(dead_code)]
mod metadata_json;

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn repo_root() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap()
    }

    fn check_file(root: &Path, path: &Path, profile: &SparseProfile, missing: &mut Vec<String>) {
        let rel = path.strip_prefix(root).unwrap().to_str().unwrap();
        if !path.is_file() || !profile.matches_file(rel) {
            missing.push(format!("{}: {rel}", profile.name));
        }
    }

    fn check_files_under(root: &Path, dir: &Path, profile: &SparseProfile, package_only: bool, missing: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                // Cargo packages own neither nested packages nor their dev targets' inputs.
                if package_only && (matches!(entry.file_name().to_str(), Some("tests" | "benches" | "examples" | "target" | ".git"))
                    || path.join("Cargo.toml").is_file()) {
                    continue;
                }
                check_files_under(root, &path, profile, package_only, missing);
            } else {
                check_file(root, &path, profile, missing);
            }
        }
    }

    #[test]
    fn sparse_composition_deduplicates_bases_and_rejects_cycles() {
        let manifest = SparseManifest::parse(r#"
            [profiles.base]
            include = ["core/**"]
            exclude = ["*.img"]
            [profiles.first]
            inherits = "base"
            include = ["one/**"]
            [profiles.second]
            inherits = "base"
            [profiles.both]
            inherits = [
                "first", "second",
            ]
            [profiles.loop]
            inherits = ["base", "loop"]
            [profiles.broken]
            inherits = ["both", "absent"]
        "#).unwrap();
        let both = manifest.resolve_profile("both").unwrap();
        assert_eq!(both.include, ["core/**", "one/**"]);
        assert_eq!(both.exclude, ["*.img"]);
        assert!(manifest.resolve_profile("loop").unwrap_err().contains("cyclic"));
        assert!(manifest.resolve_profile("broken").unwrap_err().contains("absent"));
    }

    #[test]
    fn sparse_kernel_inputs_and_board_sources_follow_their_profiles() {
        let root = repo_root();
        let manifest = SparseManifest::load(&root.join("os/sparse-manifest.toml")).unwrap();
        assert_eq!(manifest.default_profile(), "os-boards");
        let legacy = SparseManifest::parse("[profiles.os-core]").unwrap();
        assert_eq!(legacy.default_profile(), "os-core");
        for profile in ["os-core", "os-apps", "os-boards", "os-boards-apps", "full-selfhost"] {
            let selected = manifest.resolve_profile(profile).unwrap();
            let x86 = "os/kernel/src/arch/x86_64/vmm.rs";
            assert!(root.join(x86).is_file());
            assert_eq!(selected.matches_file(x86), profile != "os-apps");
            for path in [
                "os/abi/src/hv.rs",
                "os/core/boot_font/build.rs",
                "libs/ttf-parser/src/lib.rs",
                "libs/ab_glyph_rasterizer/src/lib.rs",
                "widgets/resources/IBMPlexSans-Text.ttf",
                "widgets/resources/IBMPlexSans-OFL.txt",
            ] {
                assert!(root.join(path).is_file() && selected.matches_file(path), "{profile} missing {path}");
            }
            for path in [
                "os/kernel/src/arch/arm64/hv_pal.rs",
                "os/platforms/apple/drivers/apple_agx/src/lib.rs",
                "os/platforms/rk3399/mali/src/lib.rs",
            ] {
                assert!(root.join(path).is_file());
                assert_eq!(selected.matches_file(path), matches!(profile, "os-boards" | "os-boards-apps" | "full-selfhost"), "{profile} {path}");
            }
            assert_eq!(selected.matches_file("widgets/src/lib.rs"), matches!(profile, "os-apps" | "os-boards-apps" | "full-selfhost"));
        }
    }

    #[test]
    fn glob_patterns_match_whole_segments_and_double_star_spans_any_depth() {
        for (pattern, path, matches) in [
            ("libs/agent_vm/**", "libs/agent_vm/src/lib.rs", true),
            ("libs/agent_vm/**", "libs/agent_vm_proto/src/lib.rs", false),
            ("libs/agent_vm/**", "libs/agent_vm", true),
            ("libs/*/tests/**", "libs/git/tests/a.rs", true),
            ("libs/*/tests/**", "libs/web/css/tests/a.rs", false),
            ("libs/relax/*.rs", "libs/relax/lib.rs", true),
            ("libs/relax/*.rs", "libs/relax/compiler/lib.rs", false),
            ("**/target/**", "apps/wm/target/debug/wm", true),
            ("**/target/**", "apps/wm/src/target.rs", false),
            ("**/fixtures/**", "fixtures/a.bin", true),
            ("os/**/lib.rs", "os/drivers/fs/fs_mpfs/src/lib.rs", true),
            ("os/**/lib.rs", "os/drivers/fs/fs_mpfs/src/main.rs", false),
            ("/Cargo.toml", "Cargo.toml", true),
            ("/Cargo.toml", "dso/Cargo.toml", false),
            ("Cargo.toml", "dso/Cargo.toml", true),
            ("*.png", "widgets/resources/icon.png", true),
            ("tools/run/boot/resources/boot.splash", "tools/run/boot/resources/boot.splash", true),
            ("tools/run/boot/resources/boot.splash", "tools/run/boot/resources", false),
        ] {
            assert_eq!(glob_matches(pattern, path), matches, "{pattern} ~ {path}");
        }
    }

    /// Each JIT profile holds the files of every path package its apps' normal and build
    /// dependencies reach, as Cargo resolves them for both Linux targets the JIT runs as, with
    /// MakepadOS's `--cfg makepad_os` (the device's unit graph: relax_host's `boot_session`): the
    /// WM's, the DSO's, the launchable apps in this repository and the nested shell.
    #[test]
    fn sparse_manifest_closure_complete_for_dso_wm_and_launchable_apps() {
        use metadata_json::Json;

        let root = repo_root();
        let manifest = SparseManifest::load(&root.join("os/sparse-manifest.toml")).unwrap();
        let metadata = Command::new(env!("CARGO")).current_dir(root).env_remove("RUSTFLAGS")
            .env("CARGO_ENCODED_RUSTFLAGS", "--cfg\u{1f}makepad_os")
            .args(["metadata", "--format-version", "1", "--offline", "--manifest-path", "Cargo.toml",
                "--filter-platform", "x86_64-unknown-linux-gnu", "--filter-platform", "aarch64-unknown-linux-gnu"])
            .output().expect("run cargo metadata");
        assert!(metadata.status.success(), "cargo metadata: {}", String::from_utf8_lossy(&metadata.stderr));
        let metadata = metadata_json::parse(&metadata.stdout).unwrap();
        let packages: HashMap<_, _> = metadata.get("packages").unwrap().arr().iter()
            .map(|p| (p.get("id").unwrap().str(), p)).collect();
        let nodes: HashMap<_, _> = metadata.get("resolve").unwrap().get("nodes").unwrap().arr().iter()
            .map(|node| (node.get("id").unwrap().str(), node)).collect();

        // The shell lives in the optional apps checkout. Its dependencies
        // cross the mount boundary back into the WM's source pack.
        let apps = root.join("apps/apps");
        let with_apps = apps.join("Cargo.toml").is_file();
        let tracked = Command::new("git").current_dir(root).args(["ls-files", "--", "*Cargo.toml"])
            .output().expect("git ls-files");
        assert!(tracked.status.success(), "git ls-files: {}", String::from_utf8_lossy(&tracked.stderr));
        let tracked = String::from_utf8(tracked.stdout).unwrap();
        let tracked: HashSet<_> = tracked.lines().collect();
        let registry = metadata_json::parse(&fs::read(root.join("libs/app_registry/apps.json")).unwrap()).unwrap();
        let mut starts = vec![("makepad-app-wm", "jit-wm"), ("makepad-dso", "jit-dso"), ("makepad-dso", "jit-dso-wm"), ("makepad-app-wm", "jit-dso-wm"),
            ("makepad-dso", "jit-dso-wm-browser"), ("makepad-app-wm", "jit-dso-wm-browser"), ("makepad-app-browser", "jit-dso-wm-browser")];
        for app in registry.arr() {
            let manifest_path = format!("{}/Cargo.toml", app.get("dir").unwrap().str());
            if matches!(app.get("wm_launchable"), Some(Json::Bool(true)))
                && (tracked.contains(manifest_path.as_str()) || with_apps && manifest_path == "apps/apps/msh/Cargo.toml") {
                starts.push((app.get("package").unwrap().str(), "jit-wm-apps"));
            }
        }
        assert!(starts.contains(&("makepad-app-browser", "jit-wm-apps")));
        assert!(starts.contains(&("makepad-app-codedb", "jit-wm-apps")));
        if with_apps { assert!(starts.contains(&("makepad-app-msh", "jit-wm-apps"))); }
        let msh = manifest.resolve_profile("apps-msh").unwrap();
        assert!(msh.matches_file("msh/src/providers/devhub.rs"));
        assert!(!msh.matches_file("dso/Cargo.toml"));

        // A profile holds every file an ancestor holds when no profile from it up to that
        // ancestor adds excludes: a package checked for the ancestor needs no second walk.
        let holds_all_of = |name: &str, ancestor: &str| {
            let mut cur = name;
            while cur != ancestor {
                let raw = &manifest.profiles[cur];
                let [parent] = raw.inherits.as_slice() else { return false };
                if !raw.exclude.is_empty() { return false }
                cur = parent;
            }
            true
        };
        let mut missing = Vec::new();
        let mut checked: HashMap<&str, Vec<&str>> = HashMap::new();
        for (app, name) in starts {
            let profile = manifest.resolve_profile(name).unwrap();
            for path in ["Cargo.toml", "libs/relax/compiler/std/core/lib.rs"] {
                check_file(root, &root.join(path), &profile, &mut missing);
            }
            if app == "makepad-dso" {
                if !apps.join("dso/Cargo.toml").is_file() {
                    continue;
                }
                let dso = manifest.resolve_profile("apps-dso").unwrap();
                for path in ["Cargo.toml", "src/lib.rs", "dso/Cargo.toml"] {
                    check_file(&apps, &apps.join(path), &dso, &mut missing);
                }
                check_files_under(&apps, &apps.join("dso/src"), &dso, false, &mut missing);
                if apps.join("dso/resources/icons").is_dir() {
                    check_files_under(&apps, &apps.join("dso/resources/icons"), &dso, false, &mut missing);
                }
            }
            if app == "makepad-app-msh" {
                for path in ["Cargo.toml", "src/lib.rs", "msh/src/providers/devhub.rs"] {
                    check_file(&apps, &apps.join(path), &msh, &mut missing);
                }
            }

            let (&start, _) = packages.iter().find(|(_, p)| matches!(p.get("source"), Some(Json::Null)) && p.get("name").unwrap().str() == app)
                .unwrap_or_else(|| panic!("missing path package {app}"));
            let mut pending = vec![start];
            let mut visited = HashSet::new();
            while let Some(id) = pending.pop() {
                if !visited.insert(id) {
                    continue;
                }
                // A path package outside the workspace (an excluded one) is compiled from the pack too.
                let path = Path::new(packages[id].get("manifest_path").unwrap().str());
                if path.starts_with(&apps) && app == "makepad-app-msh" {
                    check_files_under(&apps, path.parent().unwrap(), &msh, true, &mut missing);
                } else if matches!(packages[id].get("source"), Some(Json::Null)) && !path.starts_with(&apps) {
                    let done = checked.entry(id).or_default();
                    if !done.iter().any(|&ancestor| holds_all_of(name, ancestor)) {
                        done.push(name);
                        check_files_under(root, path.parent().unwrap(), &profile, true, &mut missing);
                    }
                }
                for dep in nodes[id].get("deps").unwrap().arr() {
                    if dep.get("dep_kinds").unwrap().arr().iter().any(|d| {
                        let kind = d.get("kind").unwrap();
                        matches!(kind, Json::Null) || kind.str() == "build"
                    }) {
                        pending.push(dep.get("pkg").unwrap().str());
                    }
                }
            }
        }
        // The Rigol's profiles leave out the bundled fonts its apps can do without, and nothing else.
        // A font family completes without a fallback face it cannot find.
        const BOLD: &str = "widgets/resources/LXGWWenKaiBold.ttf";
        const EMOJI: &str = "widgets/resources/NotoColorEmoji.ttf";
        for (name, fonts) in [("jit-dso", &[BOLD, EMOJI][..]), ("jit-dso-wm", &[BOLD]), ("jit-dso-wm-browser", &[BOLD])] {
            let profile = manifest.resolve_profile(name).unwrap();
            assert!(profile.matches_file("widgets/resources/LXGWWenKaiRegular.ttf"), "{name}");
            assert_eq!(profile.matches_file(EMOJI), !fonts.contains(&EMOJI), "{name}");
            for font in fonts {
                assert!(root.join(font).is_file() && !profile.matches_file(font), "{name}: {font}");
                missing.retain(|m| *m != format!("{name}: {font}"));
            }
        }
        missing.sort();
        assert!(missing.is_empty(), "files missing from sparse profiles:\n{}", missing.join("\n"));
    }

    #[test]
    fn zlib_dynamic_huffman_roundtrip_edge_cases() {
        let mut prng = 0x1234_5678_9ABC_DEF0u64;
        let random_bytes: Vec<u8> = (0..40_000)
            .map(|_| {
                prng ^= prng << 13;
                prng ^= prng >> 7;
                prng ^= prng << 17;
                prng as u8
            })
            .collect();
        let repetitive = vec![b'A'; 50_000];
        let rust_like: Vec<u8> = (0..600)
            .map(|i| format!("pub fn fn_{i:04}(x: usize) -> usize {{ x.wrapping_add({i}) }}\n"))
            .collect::<String>()
            .into_bytes();

        for sample in [
            Vec::new(),
            vec![42u8],
            b"hello world\n".to_vec(),
            repetitive,
            random_bytes,
            rust_like,
        ] {
            let z = zlib_deflate(&sample);
            let (out, consumed) = zlib_inflate(&z).expect("inflate succeeds");
            assert_eq!(consumed, z.len());
            assert_eq!(out, sample);
        }
    }

    #[test]
    fn sparse_pack_real_commit_preserves_head_oid() {
        let repo_root = repo_root();
        let manifest_path = repo_root.join("os/sparse-manifest.toml");
        assert!(manifest_path.is_file(), "sparse-manifest.toml must exist");
        let manifest = SparseManifest::load(&manifest_path).unwrap();

        // 1. Build `os-core` profile from the real Git checkout.
        let os_core = build_sparse_git_pack(repo_root, &manifest, "os-core").unwrap();
        assert!(os_core.real_git_mode, "must use Real Git Repo Mode on repo checkout");
        assert!(os_core.contains_std, "os-core must contain libs/relax/compiler/std");
        assert!(os_core.blob_count > 100);

        let expected_head = Command::new("git")
            .current_dir(repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("run git rev-parse HEAD");
        assert!(expected_head.status.success());
        let expected_head_hex = String::from_utf8_lossy(&expected_head.stdout).trim().to_string();
        assert_eq!(
            oid_to_hex(&os_core.head_commit_oid),
            expected_head_hex,
            "HEAD commit OID must match exact upstream `git rev-parse HEAD`"
        );

        let os_core_total = os_core.pack.len() + os_core.idx.len();
        eprintln!(
            "os-core sparse pack: raw={}B pack={}B idx={}B total={}B ({:.2} MiB) objs={} blobs={} trees={} ofs_deltas={}",
            os_core.raw_source_bytes,
            os_core.pack.len(),
            os_core.idx.len(),
            os_core_total,
            os_core_total as f64 / (1024.0 * 1024.0),
            os_core.object_count,
            os_core.blob_count,
            os_core.tree_count,
            os_core.ofs_delta_count,
        );
        assert!(
            os_core_total < 4_500_000,
            "os-core pack+idx must be < 4.5 MiB (got {os_core_total} bytes)"
        );

        // Verify key files are materialized in `os-core`.
        assert!(
            os_core
                .materialized_blobs
                .iter()
                .any(|(p, _)| p == "libs/relax/compiler/std/core/lib.rs"),
            "std core/lib.rs must be materialized"
        );
        assert!(
            os_core
                .materialized_blobs
                .iter()
                .any(|(p, _)| p == "os/kernel/src/main.rs"),
            "kernel/src/main.rs must be materialized"
        );

        // Verify raw PACK + .idx with real upstream `git index-pack --verify` and `git verify-pack`.
        let tmp = std::env::temp_dir().join(format!(
            "makepados-gitpack-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let pack_file = tmp.join("os-core.pack");
        let idx_file = tmp.join("os-core.idx");
        fs::write(&pack_file, &os_core.pack).unwrap();
        fs::write(&idx_file, &os_core.idx).unwrap();

        let ip = Command::new("git")
            .args(["index-pack", "--verify"])
            .arg(&pack_file)
            .output()
            .expect("git index-pack --verify");
        assert!(
            ip.status.success(),
            "git index-pack --verify failed: {}",
            String::from_utf8_lossy(&ip.stderr)
        );
        let vp = Command::new("git")
            .args(["verify-pack"])
            .arg(&idx_file)
            .output()
            .expect("git verify-pack");
        assert!(
            vp.status.success(),
            "git verify-pack failed: {}",
            String::from_utf8_lossy(&vp.stderr)
        );

        // Verify every packed blob hashes to its exact tree entry OID by reading back from the
        // emitted pack + idx via GitObjectStore.
        let verify_idx = ParsedIdx::load(&idx_file).unwrap();
        let verify_pack_file = File::open(&pack_file).unwrap();
        let mut pack_reader = GitObjectStore {
            objects_dirs: Vec::new(),
            packs: vec![(verify_idx, verify_pack_file)],
            cache: HashMap::new(),
        };
        for (path, expected_oid) in &os_core.materialized_blobs {
            let (kind, bytes) = pack_reader
                .read_object(expected_oid)
                .unwrap_or_else(|e| panic!("failed reading {path}: {e}"));
            assert_eq!(kind, GitObjKind::Blob);
            assert_eq!(hash_git_object("blob", &bytes), *expected_oid);
        }

        // Install into a real DiskFile Store and verify header & refs round-trip.
        let img_path = tmp.join("store.img");
        let mut disk = crate::disk::DiskFile::create(img_path.to_str().unwrap(), 16).unwrap();
        {
            let mut ws = vec![0u8; workspace_len(disk.block_count())];
            Store::format(&mut disk, &mut ws).unwrap();
        }
        install_sparse_git_pack(&mut disk, &os_core, GitMount::Base).unwrap();
        {
            let mut ws = vec![0u8; workspace_len(disk.block_count())];
            let mut store = Store::mount(&mut disk, &mut ws).unwrap();
            let ext = store
                .find_extent(STORE_EXTENT_ID_GIT_PACK)
                .unwrap()
                .expect("MKPGIT01 installed");
            assert_eq!(ext.kind, EXTENT_KIND_GIT_PACK);
            let mut hdr_blk = vec![0u8; STORE_BLOCK_SIZE];
            store.read_extent(&ext, 0, &mut hdr_blk).unwrap();
            let decoded = GitPackExtentHeader::decode(&hdr_blk, ext.byte_len).unwrap();
            assert_eq!(decoded.head_commit_oid, os_core.head_commit_oid);
            assert_eq!(decoded.root_tree_oid, os_core.root_tree_oid);
        }

        // 2. Measure `os-apps` profile and assert pack+idx < 10 MiB.
        let os_apps = build_sparse_git_pack(repo_root, &manifest, "os-apps").unwrap();
        let os_apps_total = os_apps.pack.len() + os_apps.idx.len();
        eprintln!(
            "os-apps sparse pack: raw={}B pack={}B idx={}B total={}B ({:.2} MiB) objs={} blobs={} trees={} ofs_deltas={}",
            os_apps.raw_source_bytes,
            os_apps.pack.len(),
            os_apps.idx.len(),
            os_apps_total,
            os_apps_total as f64 / (1024.0 * 1024.0),
            os_apps.object_count,
            os_apps.blob_count,
            os_apps.tree_count,
            os_apps.ofs_delta_count,
        );
        assert!(
            os_apps_total < 10 * 1024 * 1024,
            "os-apps pack+idx must be < 10 MiB (got {os_apps_total} bytes)"
        );

        // 3. Test Mode 2 (Snapshot Fallback when `.git` is absent).
        let snap_dir = tmp.join("snapshot-repo");
        fs::create_dir_all(snap_dir.join("os/kernel/src")).unwrap();
        fs::write(snap_dir.join("os/kernel/src/main.rs"), b"fn main() {}\n").unwrap();
        let snap = build_sparse_git_pack(&snap_dir, &manifest, "os-core").unwrap();
        assert!(!snap.real_git_mode);
        assert_eq!(snap.blob_count, 1);

        // Give the tiny repository a real object database and export its HEAD via the CLI.
        let git_dir = snap_dir.join(".git");
        let packs = git_dir.join("objects/pack");
        fs::create_dir_all(&packs).unwrap();
        fs::write(packs.join("tiny.pack"), &snap.pack).unwrap();
        fs::write(packs.join("tiny.idx"), &snap.idx).unwrap();
        fs::write(git_dir.join("HEAD"), oid_to_hex(&snap.head_commit_oid)).unwrap();
        let out = tmp.join("tiny.ext");
        crate::disk::pack_git_cmd(&[
            "--repo", snap_dir.to_str().unwrap(), "--manifest", manifest_path.to_str().unwrap(),
            "--profile", "os-core", "--out-extent", out.to_str().unwrap(),
        ]).unwrap();
        let raw = fs::read(out).unwrap();
        let header = GitPackExtentHeader::decode(&raw, raw.len() as u64).unwrap();
        assert_eq!(header.head_commit_oid, snap.head_commit_oid);
        assert_eq!(header.root_tree_oid, snap.root_tree_oid);
        assert_eq!(raw.len() as u64, header.total_len().unwrap());

        let _ = fs::remove_dir_all(&tmp);
    }
}
