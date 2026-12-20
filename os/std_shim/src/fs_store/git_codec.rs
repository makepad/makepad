//! Git object formats: SHA-1, zlib, deltas and the pack index.

use super::*;

/// Pure `#![no_std]` SHA-1 for verifying Git object OIDs and pack index checksums.
pub(super) struct GitSha1 {
    pub(super) state: [u32; 5],
    pub(super) buf: [u8; 64],
    pub(super) buf_len: usize,
    pub(super) total_len: u64,
}

impl GitSha1 {
    pub(super) fn new() -> Self {
        Self { state: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0], buf: [0; 64], buf_len: 0, total_len: 0 }
    }

    fn compress(state: &mut [u32; 5], block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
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
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
    }

    pub(super) fn update(&mut self, mut data: &[u8]) {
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

    pub(super) fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total_len * 8;
        let pad_len = if self.buf_len < 56 { 56 - self.buf_len } else { 120 - self.buf_len };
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

pub(super) fn sha1_git_object(kind: &str, data: &[u8]) -> [u8; 20] {
    let mut h = GitSha1::new();
    h.update(kind.as_bytes());
    h.update(b" ");
    let mut dec = [0u8; 20];
    let mut pos = dec.len();
    let mut n = data.len();
    loop {
        pos -= 1;
        dec[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    h.update(&dec[pos..]);
    h.update(&[0]);
    h.update(data);
    h.finalize()
}

pub(super) fn parse_oid_hex(bytes: &[u8]) -> Option<[u8; 20]> {
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let hex = &bytes[start..end];
    if hex.len() != 40 {
        return None;
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = (nib(hex[i * 2])? << 4) | nib(hex[i * 2 + 1])?;
    }
    Some(out)
}

fn adler32_git(data: &[u8]) -> u32 {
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

/// Pure `#![no_std]` RFC 1950 / 1951 zlib inflater for Git pack objects.
pub(super) fn zlib_inflate_git(input: &[u8], size_hint: usize) -> Result<Vec<u8>, i32> {
    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
    const PRECODE_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

    struct Bits<'a> {
        data: &'a [u8],
        pos: usize,
        buf: u64,
        nbits: u32,
    }
    impl<'a> Bits<'a> {
        fn read(&mut self, n: u32) -> Result<u32, i32> {
            while self.nbits < n {
                if self.pos >= self.data.len() {
                    return Err(EIO);
                }
                self.buf |= u64::from(self.data[self.pos]) << self.nbits;
                self.pos += 1;
                self.nbits += 8;
            }
            let v = (self.buf & ((1u64 << n) - 1)) as u32;
            self.buf >>= n;
            self.nbits -= n;
            Ok(v)
        }
        fn align(&mut self) {
            let d = self.nbits & 7;
            self.buf >>= d;
            self.nbits -= d;
        }
        fn read_bytes(&mut self, n: usize) -> Result<Vec<u8>, i32> {
            self.align();
            let mut out = Vec::with_capacity(n);
            while self.nbits >= 8 && out.len() < n {
                out.push((self.buf & 0xff) as u8);
                self.buf >>= 8;
                self.nbits -= 8;
            }
            let rem = n - out.len();
            if self.pos + rem > self.data.len() {
                return Err(EIO);
            }
            out.extend_from_slice(&self.data[self.pos..self.pos + rem]);
            self.pos += rem;
            Ok(out)
        }
    }

    struct Tree {
        counts: [u16; 16],
        syms: Vec<u16>,
        max_bits: u8,
    }
    impl Tree {
        fn build(lens: &[u8]) -> Result<Self, i32> {
            let mut counts = [0u16; 16];
            let mut max_bits = 0u8;
            for &l in lens {
                if l > 15 {
                    return Err(EIO);
                }
                if l > 0 {
                    counts[usize::from(l)] += 1;
                    max_bits = max_bits.max(l);
                }
            }
            let mut off = [0u16; 16];
            let mut total = 0u16;
            for b in 1..=15 {
                off[b] = total;
                total += counts[b];
            }
            let mut syms = alloc::vec![0u16; usize::from(total)];
            for (s, &l) in lens.iter().enumerate() {
                if l > 0 {
                    let i = usize::from(off[usize::from(l)]);
                    off[usize::from(l)] += 1;
                    syms[i] = s as u16;
                }
            }
            Ok(Self { counts, syms, max_bits })
        }
        fn decode(&self, br: &mut Bits<'_>) -> Result<u16, i32> {
            let (mut code, mut first, mut idx) = (0i32, 0i32, 0usize);
            for len in 1..=usize::from(self.max_bits) {
                code |= br.read(1)? as i32;
                let count = i32::from(self.counts[len]);
                if code - count < first {
                    return Ok(self.syms[idx + (code - first) as usize]);
                }
                idx += count as usize;
                first = (first + count) << 1;
                code <<= 1;
            }
            Err(EIO)
        }
    }

    if input.len() < 6 {
        return Err(EIO);
    }
    let (cmf, flg) = (input[0], input[1]);
    if (cmf & 0x0f) != 8 || ((u16::from(cmf) << 8 | u16::from(flg)) % 31) != 0 {
        return Err(EIO);
    }
    let start = if flg & 0x20 != 0 { 6 } else { 2 };
    if start >= input.len() {
        return Err(EIO);
    }
    let mut br = Bits { data: &input[start..], pos: 0, buf: 0, nbits: 0 };
    let mut out = Vec::with_capacity(size_hint.min(16 * 1024 * 1024));
    let mut fixed_lit_lens = [0u8; 288];
    fixed_lit_lens[0..144].fill(8);
    fixed_lit_lens[144..256].fill(9);
    fixed_lit_lens[256..280].fill(7);
    fixed_lit_lens[280..288].fill(8);
    let fixed_lit = Tree::build(&fixed_lit_lens)?;
    let fixed_dist = Tree::build(&[5u8; 32])?;

    loop {
        let bfinal = br.read(1)?;
        let btype = br.read(2)?;
        match btype {
            0 => {
                let hdr = br.read_bytes(4)?;
                let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                if (len as u16) != !nlen {
                    return Err(EIO);
                }
                let raw = br.read_bytes(len)?;
                out.extend_from_slice(&raw);
            }
            1 | 2 => {
                let dyn_pair;
                let (lt, dt) = if btype == 1 {
                    (&fixed_lit, &fixed_dist)
                } else {
                    let hlit = br.read(5)? as usize + 257;
                    let hdist = br.read(5)? as usize + 1;
                    let hclen = br.read(4)? as usize + 4;
                    if hlit > 286 || hdist > 30 {
                        return Err(EIO);
                    }
                    let mut pl = [0u8; 19];
                    for i in 0..hclen {
                        pl[PRECODE_ORDER[i]] = br.read(3)? as u8;
                    }
                    let pt = Tree::build(&pl)?;
                    let total = hlit + hdist;
                    let mut lens = Vec::with_capacity(total);
                    while lens.len() < total {
                        let sym = pt.decode(&mut br)?;
                        match sym {
                            0..=15 => lens.push(sym as u8),
                            16 => {
                                let prev = *lens.last().ok_or(EIO)?;
                                let rep = br.read(2)? as usize + 3;
                                lens.resize((lens.len() + rep).min(total), prev);
                            }
                            17 => {
                                let rep = br.read(3)? as usize + 3;
                                lens.resize((lens.len() + rep).min(total), 0);
                            }
                            18 => {
                                let rep = br.read(7)? as usize + 11;
                                lens.resize((lens.len() + rep).min(total), 0);
                            }
                            _ => return Err(EIO),
                        }
                    }
                    dyn_pair = (Tree::build(&lens[..hlit])?, Tree::build(&lens[hlit..])?);
                    (&dyn_pair.0, &dyn_pair.1)
                };
                loop {
                    let sym = lt.decode(&mut br)?;
                    if sym < 256 {
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else if sym <= 285 {
                        let li = usize::from(sym - 257);
                        let length = usize::from(LEN_BASE[li]) + br.read(u32::from(LEN_EXTRA[li]))? as usize;
                        let di = usize::from(dt.decode(&mut br)?);
                        if di >= 30 {
                            return Err(EIO);
                        }
                        let dist = usize::from(DIST_BASE[di]) + br.read(u32::from(DIST_EXTRA[di]))? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err(EIO);
                        }
                        let mut rem = length;
                        while rem > 0 {
                            let cur = out.len();
                            let chunk = rem.min(dist);
                            out.extend_from_within(cur - dist..cur - dist + chunk);
                            rem -= chunk;
                        }
                    } else {
                        return Err(EIO);
                    }
                }
            }
            _ => return Err(EIO),
        }
        if bfinal != 0 {
            break;
        }
    }
    let adler_b = br.read_bytes(4)?;
    let expected = u32::from_be_bytes([adler_b[0], adler_b[1], adler_b[2], adler_b[3]]);
    if adler32_git(&out) != expected {
        return Err(EIO);
    }
    Ok(out)
}

pub(super) fn read_delta_varint_git(delta: &[u8], pos: &mut usize) -> Result<usize, i32> {
    let mut val = 0usize;
    let mut shift = 0usize;
    loop {
        let b = *delta.get(*pos).ok_or(EIO)?;
        *pos += 1;
        if shift >= usize::BITS as usize {
            return Err(EIO);
        }
        val |= usize::from(b & 0x7f) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            return Ok(val);
        }
    }
}

pub(super) fn apply_git_delta_no_std(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, i32> {
    let mut pos = 0usize;
    let base_len = read_delta_varint_git(delta, &mut pos)?;
    if base_len != base.len() {
        return Err(EIO);
    }
    let res_len = read_delta_varint_git(delta, &mut pos)?;
    let mut out = Vec::with_capacity(res_len.min(32 * 1024 * 1024));
    while pos < delta.len() {
        let cmd = delta[pos];
        pos += 1;
        if cmd & 0x80 != 0 {
            let (mut off, mut sz) = (0u32, 0u32);
            for i in 0..4 {
                if cmd & (1 << i) != 0 {
                    off |= u32::from(*delta.get(pos).ok_or(EIO)?) << (i * 8);
                    pos += 1;
                }
            }
            for i in 0..3 {
                if cmd & (0x10 << i) != 0 {
                    sz |= u32::from(*delta.get(pos).ok_or(EIO)?) << (i * 8);
                    pos += 1;
                }
            }
            if sz == 0 {
                sz = 0x10000;
            }
            let start = off as usize;
            let end = start.checked_add(sz as usize).ok_or(EIO)?;
            if end > base.len() {
                return Err(EIO);
            }
            out.extend_from_slice(&base[start..end]);
        } else if cmd > 0 {
            let n = usize::from(cmd);
            if pos + n > delta.len() {
                return Err(EIO);
            }
            out.extend_from_slice(&delta[pos..pos + n]);
            pos += n;
        } else {
            return Err(EIO);
        }
    }
    if out.len() != res_len {
        return Err(EIO);
    }
    Ok(out)
}

/// Parsed `.idx` v2 fanout + OID + offset tables kept in RAM (~32 bytes/object).
pub struct CompactPackIndex {
    pub fanout: [u32; 256],
    pub oids: Vec<[u8; 20]>,
    pub offsets: Vec<u64>,
    pub sorted_offsets: Vec<u64>,
    pub pack_sha1: [u8; 20],
}

impl CompactPackIndex {
    pub fn parse(data: &[u8]) -> Result<Self, i32> {
        if data.len() < 1072 || data[0..4] != [0xff, 0x74, 0x4f, 0x63] {
            return Err(EIO);
        }
        let ver = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
        if ver != 2 {
            return Err(EIO);
        }
        // Verify trailing idx SHA-1.
        let mut h = GitSha1::new();
        h.update(&data[..data.len() - 20]);
        if h.finalize() != data[data.len() - 20..] {
            return Err(EIO);
        }
        let mut fanout = [0u32; 256];
        let mut prev = 0u32;
        for i in 0..256 {
            let at = 8 + i * 4;
            let v = u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
            if v < prev {
                return Err(EIO);
            }
            fanout[i] = v;
            prev = v;
        }
        let count = fanout[255] as usize;
        let oid_start: usize = 8 + 1024;
        let crc_start = oid_start.checked_add(count.checked_mul(20).ok_or(EIO)?).ok_or(EIO)?;
        let off_start = crc_start.checked_add(count.checked_mul(4).ok_or(EIO)?).ok_or(EIO)?;
        let large_start = off_start.checked_add(count.checked_mul(4).ok_or(EIO)?).ok_or(EIO)?;
        if large_start + 40 > data.len() {
            return Err(EIO);
        }
        let mut oids = Vec::with_capacity(count);
        for chunk in data[oid_start..crc_start].chunks_exact(20) {
            oids.push(chunk.try_into().unwrap());
        }
        let mut offsets = Vec::with_capacity(count);
        for i in 0..count {
            let at = off_start + i * 4;
            let raw = u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
            if raw & 0x8000_0000 != 0 {
                let li = (raw & 0x7fff_ffff) as usize;
                let lat = large_start.checked_add(li.checked_mul(8).ok_or(EIO)?).ok_or(EIO)?;
                if lat + 8 > data.len() - 40 {
                    return Err(EIO);
                }
                offsets.push(u64::from_be_bytes(data[lat..lat + 8].try_into().unwrap()));
            } else {
                offsets.push(u64::from(raw));
            }
        }
        let mut sorted_offsets = offsets.clone();
        sorted_offsets.sort_unstable();
        let pack_sha1: [u8; 20] = data[data.len() - 40..data.len() - 20].try_into().unwrap();
        Ok(Self { fanout, oids, offsets, sorted_offsets, pack_sha1 })
    }

    pub fn find_offset(&self, oid: &[u8; 20]) -> Option<u64> {
        let b0 = usize::from(oid[0]);
        let start = if b0 == 0 { 0 } else { self.fanout[b0 - 1] as usize };
        let end = self.fanout[b0] as usize;
        self.oids[start..end].binary_search(oid).ok().map(|i| self.offsets[start + i])
    }

    pub fn entry_end(&self, offset: u64, pack_len: u64) -> Option<u64> {
        let next = self.sorted_offsets.partition_point(|&o| o <= offset);
        Some(self.sorted_offsets.get(next).copied().unwrap_or_else(|| pack_len.saturating_sub(20)))
    }
}

pub(super) fn parse_pack_hdr_no_std(raw: &[u8]) -> Result<(u8, usize, usize), i32> {
    let first = *raw.first().ok_or(EIO)?;
    let kind = (first >> 4) & 7;
    let mut size = usize::from(first & 0x0f);
    let mut pos = 1usize;
    let mut byte = first;
    let mut shift = 4usize;
    while byte & 0x80 != 0 {
        byte = *raw.get(pos).ok_or(EIO)?;
        pos += 1;
        if shift >= usize::BITS as usize {
            return Err(EIO);
        }
        size |= usize::from(byte & 0x7f) << shift;
        shift += 7;
    }
    Ok((kind, size, pos))
}

pub(super) fn parse_ofs_dist_no_std(raw: &[u8], pos: &mut usize) -> Result<u64, i32> {
    let mut b = *raw.get(*pos).ok_or(EIO)?;
    *pos += 1;
    let mut dist = u64::from(b & 0x7f);
    while b & 0x80 != 0 {
        b = *raw.get(*pos).ok_or(EIO)?;
        *pos += 1;
        dist = dist.checked_add(1).and_then(|v| v.checked_shl(7)).ok_or(EIO)? | u64::from(b & 0x7f);
    }
    Ok(dist)
}

pub(super) fn pack_kind_str(kind: u8) -> Result<&'static str, i32> {
    match kind {
        1 => Ok("commit"),
        2 => Ok("tree"),
        3 => Ok("blob"),
        4 => Ok("tag"),
        _ => Err(EIO),
    }
}
