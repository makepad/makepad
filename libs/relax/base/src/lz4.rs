//! LZ4 blocks for Relax's private cache. The size-prefixed representation is
//! a cache envelope, not the LZ4 frame interchange format.

const MIN_MATCH: usize = 4;
const LAST_LITERALS: usize = 5;
const MATCH_LIMIT: usize = 12;

#[inline]
fn word(src: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(src[at..at + 4].try_into().unwrap())
}

fn length(out: &mut Vec<u8>, n: usize) {
    if n >= 15 {
        let extra = n - 15;
        out.resize(out.len() + extra / 255, 255);
        out.push((extra % 255) as u8);
    }
}

fn sequence(out: &mut Vec<u8>, literals: &[u8], match_code: usize) {
    out.push(((literals.len().min(15) << 4) | match_code.min(15)) as u8);
    length(out, literals.len());
    out.extend_from_slice(literals);
}

#[inline(always)]
fn match_len(src: &[u8], a: usize, b: usize, limit: usize) -> usize {
    let mut l = MIN_MATCH;
    while limit - (a + l) >= 8 {
        let x = u64::from_le_bytes(src[a + l..a + l + 8].try_into().unwrap());
        let y = u64::from_le_bytes(src[b + l..b + l + 8].try_into().unwrap());
        let diff = x ^ y;
        if diff != 0 {
            return l + (diff.trailing_zeros() / 8) as usize;
        }
        l += 8;
    }
    while a + l < limit && src[a + l] == src[b + l] {
        l += 1;
    }
    l
}

/// Encode a standard independent LZ4 block, including its final literal sequence.
pub fn compress_block(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    encode(src, &mut out);
    out
}

/// Higher-ratio LZ4 block encoder (4-way hash chain + 1-step lazy match parsing).
/// Produces a standard LZ4 block decoded identically by `decompress_block` / `decompress_framed`.
pub fn compress_block_hc(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_hc(src, &mut out);
    out
}

fn encode_hc(src: &[u8], out: &mut Vec<u8>) {
    if src.len() < 512 {
        encode(src, out);
        return;
    }
    const BITS: u32 = 12;
    const BUCKETS: usize = 1 << BITS;
    const WAYS: usize = 4;
    let mut table = vec![[0u32; WAYS]; BUCKETS];
    let limit = src.len() - LAST_LITERALS;
    let max_at = src.len() - MATCH_LIMIT;

    #[inline(always)]
    fn hash(w: u32) -> usize {
        (w.wrapping_mul(2654435761) >> (32 - BITS)) as usize
    }

    #[inline(always)]
    fn find_and_insert(src: &[u8], table: &mut [[u32; WAYS]], pos: usize, limit: usize) -> (usize, usize) {
        let w = word(src, pos);
        let slot = &mut table[hash(w)];
        let mut best_l = 0usize;
        let mut best_d = 0usize;
        for &cand in slot.iter() {
            let d = (pos as u32).wrapping_sub(cand) as usize;
            if d == 0 || d > u16::MAX as usize || d > pos {
                continue;
            }
            let c = pos - d;
            if word(src, c) != w {
                continue;
            }
            if best_l >= MIN_MATCH && pos + best_l < limit && src[pos + best_l] != src[c + best_l] {
                continue;
            }
            let l = match_len(src, pos, c, limit);
            if l > best_l {
                best_l = l;
                best_d = d;
                if l >= 64 {
                    break;
                }
            }
        }
        slot[3] = slot[2];
        slot[2] = slot[1];
        slot[1] = slot[0];
        slot[0] = pos as u32;
        (best_l, best_d)
    }

    #[inline(always)]
    fn insert_only(src: &[u8], table: &mut [[u32; WAYS]], pos: usize) {
        let slot = &mut table[hash(word(src, pos))];
        slot[3] = slot[2];
        slot[2] = slot[1];
        slot[1] = slot[0];
        slot[0] = pos as u32;
    }

    // Seed position 0 so matches at offset `pos` can reference byte 0.
    insert_only(src, &mut table, 0);
    let mut anchor = 0usize;
    let mut at = 1usize;
    while at <= max_at {
        let (mut ml, mut md) = find_and_insert(src, &mut table, at, limit);
        if ml == 0 {
            at += 1;
            continue;
        }
        // 1-step lazy evaluation: check if starting 1 byte later yields a strictly better match.
        if ml < 64 && at + 1 <= max_at {
            let (ml2, md2) = find_and_insert(src, &mut table, at + 1, limit);
            if ml2 > ml + 1 {
                at += 1;
                ml = ml2;
                md = md2;
            }
        }
        let mut start = at;
        while start > anchor && start > md && src[start - 1] == src[start - md - 1] {
            start -= 1;
            ml += 1;
        }
        let code = ml - MIN_MATCH;
        sequence(out, &src[anchor..start], code);
        out.extend_from_slice(&(md as u16).to_le_bytes());
        length(out, code);
        let next = start + ml;
        // Populate a couple of interior positions for long matches without scanning every byte.
        if next <= max_at {
            let mut p = (at + 2).min(next);
            let step = (ml / 4).max(1);
            while p < next && p <= max_at {
                insert_only(src, &mut table, p);
                p += step;
            }
            if next >= 2 && next - 2 <= max_at {
                insert_only(src, &mut table, next - 2);
            }
        }
        at = next;
        anchor = next;
    }
    sequence(out, &src[anchor..], 0);
}

fn encode(src: &[u8], out: &mut Vec<u8>) {
    if src.len() <= MATCH_LIMIT {
        sequence(out, src, 0);
        return;
    }
    let mut table = [0u32; 4096];
    let mut anchor = 0;
    let mut at = 1;
    let mut misses = 0;
    let last = src.len() - MATCH_LIMIT;
    let bucket = |w: u32| (w.wrapping_mul(2654435761) >> 20) as usize;
    // The positions wrap after 4 GiB. Always check both the window and the bytes.
    let hit = |at: usize, distance: usize, w: u32| distance.wrapping_sub(1) < u16::MAX as usize
        && distance <= at && word(src, at - distance) == w;
    while at <= last {
        let w = word(src, at);
        let slot = &mut table[bucket(w)];
        let mut distance = (at as u32).wrapping_sub(*slot) as usize;
        *slot = at as u32;
        // Look up a second candidate while the first one's bytes are in flight.
        // Commit it only on a miss to preserve the single-probe match order.
        let next = at + 1 + (misses >> 6);
        if next <= last {
            let there = word(src, next);
            let slot = &mut table[bucket(there)];
            let second = (next as u32).wrapping_sub(*slot) as usize;
            if !hit(at, distance, w) {
                *slot = next as u32;
                if !hit(next, second, there) {
                    at = next + 1 + ((misses + 1) >> 6);
                    misses += 2;
                    continue;
                }
                (at, distance) = (next, second);
            }
        } else if !hit(at, distance, w) {
            break;
        }
        let mut start = at;
        while start > anchor && start > distance && src[start - 1] == src[start - distance - 1] {
            start -= 1;
        }
        at += match_len(src, at, at - distance, src.len() - LAST_LITERALS);
        let code = at - start - MIN_MATCH;
        let literals = start - anchor;
        if literals < 15 && code < 15 + 255 && src.len() - anchor >= 16 {
            // Reserve one short sequence, then keep just its used bytes.
            let n = out.len();
            out.resize(n + 18, 0);
            let seq = &mut out[n..];
            seq[0] = (literals << 4 | code.min(15)) as u8;
            seq[1..17].copy_from_slice(&src[anchor..anchor + 16]);
            seq[1 + literals..3 + literals].copy_from_slice(&(distance as u16).to_le_bytes());
            seq[3 + literals] = code.wrapping_sub(15) as u8;
            out.truncate(n + 3 + literals + usize::from(code >= 15));
        } else {
            sequence(out, &src[anchor..start], code);
            out.extend_from_slice(&(distance as u16).to_le_bytes());
            length(out, code);
        }
        let prev = at - 2;
        table[bucket(word(src, prev))] = prev as u32;
        anchor = at;
        misses = 0;
    }
    sequence(out, &src[anchor..], 0);
}

#[inline]
fn read_length(nibble: u8, src: &mut &[u8]) -> Option<usize> {
    let mut n = nibble as usize;
    if n == 15 {
        loop {
            let (&b, rest) = src.split_first()?;
            *src = rest;
            n = n.checked_add(b as usize)?;
            if b != 255 { break; }
        }
    }
    Some(n)
}

#[inline(always)]
unsafe fn copy_match_ptr(op: *mut u8, offset: usize, n: usize) {
    let from = op.sub(offset);
    if n <= offset {
        std::ptr::copy_nonoverlapping(from, op, n);
    } else if offset == 1 {
        let byte = *from;
        std::ptr::write_bytes(op, byte, n);
    } else if offset >= 8 {
        let mut i = 0usize;
        while i + 8 <= n {
            let v = (from.add(i) as *const u64).read_unaligned();
            (op.add(i) as *mut u64).write_unaligned(v);
            i += 8;
        }
        while i < n {
            *op.add(i) = *from.add(i);
            i += 1;
        }
    } else {
        // Double the initialized pattern on each copy. Its length stays a
        // multiple of the offset until the final partial copy.
        let mut done = 0usize;
        while done < n {
            let step = (offset + done).min(n - done);
            std::ptr::copy_nonoverlapping(from, op.add(done), step);
            done += step;
        }
    }
}

fn decode_into<const PREFIX: bool>(src: &[u8], dst: &mut [std::mem::MaybeUninit<u8>], full_len: usize) -> Option<()> {
    // SAFETY: every pointer read stays within `[ip_base..ip_end)` and every pointer write stays
    // within `[op_base..op_end)`, with every match source strictly within `[op_base..op)`.
    unsafe {
        let mut ip = src.as_ptr();
        let ip_end = ip.add(src.len());
        let op_base = dst.as_mut_ptr() as *mut u8;
        let mut op = op_base;
        let op_end = op_base.add(dst.len());
        loop {
            if ip >= ip_end {
                return None;
            }
            let token = *ip;
            ip = ip.add(1);
            let literals = (token >> 4) as usize;
            let code = (token & 15) as usize;
            // Fast path: short literals + short match with slack for 16B literal + 18B match wild copies.
            if literals < 15
                && code < 15
                && (ip_end as usize - ip as usize) >= 18
                && (op_end as usize - op as usize) >= 37
            {
                let offset = u16::from_le_bytes([( *ip.add(literals)), (*ip.add(literals + 1))]) as usize;
                let at_lit = (op as usize - op_base as usize) + literals;
                if offset != 0 && offset <= at_lit {
                    // Wild-copy 16 literal bytes (two unaligned u64 loads/stores).
                    let v0 = (ip as *const u64).read_unaligned();
                    let v1 = (ip.add(8) as *const u64).read_unaligned();
                    (op as *mut u64).write_unaligned(v0);
                    (op.add(8) as *mut u64).write_unaligned(v1);
                    ip = ip.add(literals + 2);
                    op = op.add(literals);
                    let mlen = code + MIN_MATCH;
                    if offset >= 8 {
                        let from = op.sub(offset);
                        let m0 = (from as *const u64).read_unaligned();
                        (op as *mut u64).write_unaligned(m0);
                        if mlen > 8 {
                            let m1 = (from.add(8) as *const u64).read_unaligned();
                            (op.add(8) as *mut u64).write_unaligned(m1);
                            if mlen > 16 {
                                let m2 = (from.add(16) as *const u16).read_unaligned();
                                (op.add(16) as *mut u16).write_unaligned(m2);
                            }
                        }
                    } else {
                        copy_match_ptr(op, offset, mlen);
                    }
                    op = op.add(mlen);
                    continue;
                }
            }
            // Literal length (possibly extended).
            let mut n = literals;
            if n == 15 {
                loop {
                    if ip >= ip_end {
                        return None;
                    }
                    let b = *ip;
                    ip = ip.add(1);
                    n = n.checked_add(b as usize)?;
                    if b != 255 {
                        break;
                    }
                }
            }
            if n > (ip_end as usize - ip as usize) {
                return None;
            }
            let out_rem = op_end as usize - op as usize;
            if PREFIX && n >= out_rem {
                let at = op as usize - op_base as usize;
                if n > full_len - at {
                    return None;
                }
                std::ptr::copy_nonoverlapping(ip, op, out_rem);
                return Some(());
            }
            if n > out_rem {
                return None;
            }
            std::ptr::copy_nonoverlapping(ip, op, n);
            ip = ip.add(n);
            op = op.add(n);
            if ip == ip_end {
                let at = op as usize - op_base as usize;
                return (at == full_len && code == 0).then_some(());
            }
            if (ip_end as usize - ip as usize) < 2 {
                return None;
            }
            let offset = u16::from_le_bytes([*ip, *ip.add(1)]) as usize;
            ip = ip.add(2);
            let at = op as usize - op_base as usize;
            if offset == 0 || offset > at {
                return None;
            }
            let mut mlen = code;
            if mlen == 15 {
                loop {
                    if ip >= ip_end {
                        return None;
                    }
                    let b = *ip;
                    ip = ip.add(1);
                    mlen = mlen.checked_add(b as usize)?;
                    if b != 255 {
                        break;
                    }
                }
            }
            let mlen = mlen.checked_add(MIN_MATCH)?;
            // Standard block termination: the last match starts at least twelve
            // bytes before the end and leaves at least five literals.
            let remaining = full_len - at;
            if remaining < MATCH_LIMIT || mlen > remaining - LAST_LITERALS {
                return None;
            }
            let out_rem = op_end as usize - op as usize;
            if PREFIX && mlen >= out_rem {
                copy_match_ptr(op, offset, out_rem);
                return Some(());
            }
            if mlen > out_rem {
                return None;
            }
            copy_match_ptr(op, offset, mlen);
            op = op.add(mlen);
        }
    }
}

fn decode(src: &[u8], dst: &mut Vec<u8>, expected: usize) -> Option<()> {
    // Each length-extension byte adds at most 255 output bytes.
    if expected > src.len().saturating_mul(255) { return None; }
    dst.try_reserve_exact(expected).ok()?;
    decode_into::<false>(src, &mut dst.spare_capacity_mut()[..expected], expected)?;
    // SAFETY: decode_into succeeds only after initializing exactly this
    // prefix with literals and copies of earlier, initialized output.
    unsafe { dst.set_len(expected); }
    Some(())
}

/// Decode into a caller-supplied uninitialized buffer (e.g. on the stack) without allocating.
pub fn decompress_block_uninit<'a>(src: &[u8], dst: &'a mut [std::mem::MaybeUninit<u8>]) -> Option<&'a [u8]> {
    let expected = dst.len();
    if expected > src.len().saturating_mul(255) { return None; }
    decode_into::<false>(src, dst, expected)?;
    // SAFETY: decode_into succeeds only after initializing all `expected` bytes of `dst`.
    Some(unsafe { std::slice::from_raw_parts(dst.as_ptr() as *const u8, expected) })
}

/// Decode into reusable storage. A failed decode leaves the vector empty.
pub fn decompress_block_into(src: &[u8], dst: &mut Vec<u8>, expected_len: usize) -> bool {
    dst.clear();
    if decode(src, dst, expected_len).is_some() { return true; }
    dst.clear();
    false
}

pub fn decompress_block(src: &[u8], expected_len: usize) -> Option<Vec<u8>> {
    let mut dst = Vec::new();
    decode(src, &mut dst, expected_len)?;
    Some(dst)
}

/// A little-endian u32 output length followed by a block. The all-ones
/// sentinel extends the length to u64 for buffers of 4 GiB or more.
pub fn compress_framed(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let n = src.len();
    out.extend_from_slice(&(n.min(u32::MAX as usize) as u32).to_le_bytes());
    if n >= u32::MAX as usize {
        out.extend_from_slice(&(n as u64).to_le_bytes());
    }
    encode(src, &mut out);
    out
}

/// Keep a large cold suffix in a single frame when the frame and its tag
/// together are smaller. Callers reserve a tag outside the plain encoding.
pub fn pack_tail(bytes: &mut Vec<u8>, start: usize, tag: &[u8]) {
    let tail = &bytes[start..];
    // Skip the match table setup on short streams.
    if tail.len() < 512 { return; }
    let frame = compress_framed(tail);
    if frame.len() + tag.len() < tail.len() {
        bytes.truncate(start);
        bytes.extend_from_slice(tag);
        bytes.extend_from_slice(&frame);
    }
}

/// Higher-ratio framed LZ4 (identical frame/block format to `compress_framed`).
pub fn compress_framed_hc(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let n = src.len();
    out.extend_from_slice(&(n.min(u32::MAX as usize) as u32).to_le_bytes());
    if n >= u32::MAX as usize {
        out.extend_from_slice(&(n as u64).to_le_bytes());
    }
    encode_hc(src, &mut out);
    out
}

fn frame(src: &[u8], max_len: usize) -> Option<(usize, &[u8])> {
    let (n, mut block) = src.split_first_chunk::<4>()?;
    let mut n = u32::from_le_bytes(*n) as usize;
    if n == u32::MAX as usize {
        let (wide, rest) = block.split_first_chunk::<8>()?;
        n = usize::try_from(u64::from_le_bytes(*wide)).ok()?;
        if n < u32::MAX as usize { return None; }
        block = rest;
    }
    if n > max_len { return None; }
    Some((n, block))
}

/// The declared byte count of a plausible cache frame, without reading its token stream.
pub fn framed_len(src: &[u8], max_len: usize) -> Option<usize> {
    let (n, block) = frame(src, max_len)?;
    (!block.is_empty() && n <= block.len().saturating_mul(255)).then_some(n)
}

/// Check the complete token stream without allocating its output. Lazy image readers
/// can then publish a slice interface whose first data access cannot encounter bad input.
pub fn validated_len(src: &[u8], max_len: usize) -> Option<usize> {
    let (len, mut block) = frame(src, max_len)?;
    let mut produced = 0usize;
    loop {
        let (&token, rest) = block.split_first()?;
        block = rest;
        let literals = read_length(token >> 4, &mut block)?;
        block = block.get(literals..)?;
        produced = produced.checked_add(literals)?;
        let remaining = len.checked_sub(produced)?;
        let code = token & 15;
        if block.is_empty() { return (remaining == 0 && code == 0).then_some(len); }
        let (offset, rest) = block.split_first_chunk::<2>()?;
        let offset = u16::from_le_bytes(*offset) as usize;
        if offset == 0 || offset > produced || remaining < MATCH_LIMIT { return None; }
        block = rest;
        let matched = read_length(code, &mut block)?.checked_add(MIN_MATCH)?;
        if matched > remaining - LAST_LITERALS { return None; }
        produced += matched;
    }
}

/// Decode a cache frame into reusable storage. Even a bad header clears the previous result.
pub fn decompress_framed_into(src: &[u8], max_len: usize, dst: &mut Vec<u8>) -> bool {
    dst.clear();
    frame(src, max_len).is_some_and(|(len, block)| decode(block, dst, len).is_some())
}

pub fn decompress_framed(src: &[u8], max_len: usize) -> Option<Vec<u8>> {
    let (n, block) = frame(src, max_len)?;
    decompress_block(block, n)
}

/// Decode exactly the leading bytes needed by a record reader. The caller verifies the
/// stored frame's checksum separately. An unread suffix is never used as match history.
pub fn decompress_framed_prefix(src: &[u8], len: usize) -> Option<Vec<u8>> {
    let (n, block) = frame(src, u32::MAX as usize)?;
    if len > n || n > block.len().saturating_mul(255) { return None; }
    if len == n { return decompress_block(block, n); }
    let mut dst = Vec::new();
    dst.try_reserve_exact(len).ok()?;
    decode_into::<true>(block, &mut dst.spare_capacity_mut()[..len], n)?;
    // SAFETY: the partial decoder returned after initializing every byte of this prefix.
    unsafe { dst.set_len(len); }
    Some(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(b: &[u8]) {
        assert_eq!(decompress_block(&compress_block(b), b.len()).as_deref(), Some(b));
        let frame = compress_framed(b);
        assert_eq!(validated_len(&frame, b.len()), Some(b.len()));
        assert_eq!(decompress_framed(&frame, b.len()).as_deref(), Some(b));
        let mut scratch = Vec::with_capacity(b.len());
        let ptr = scratch.as_ptr();
        assert!(decompress_framed_into(&frame, b.len(), &mut scratch));
        assert_eq!(scratch, b);
        assert_eq!(scratch.as_ptr(), ptr);
        assert!(!decompress_framed_into(&frame[..3], b.len(), &mut scratch));
        assert!(scratch.is_empty());
        if !b.is_empty() { assert!(decompress_framed(&frame, b.len() - 1).is_none()); }
        for len in [0, 1, 4, 17, 64, b.len() / 2, b.len().saturating_sub(1), b.len()] {
            if len <= b.len() { assert_eq!(decompress_framed_prefix(&frame, len).as_deref(), Some(&b[..len])); }
        }
        assert!(decompress_framed_prefix(&frame, b.len() + 1).is_none());
    }

    #[test]
    fn block_and_frame_roundtrips() {
        let random: Vec<u8> = (0..70000).scan(73u32, |state, _| {
            *state ^= *state << 13;
            *state ^= *state >> 17;
            *state ^= *state << 5;
            Some(*state as u8)
        }).collect();
        roundtrip(&random);
        for n in 0..=64 { roundtrip(&random[..n]); }
        for period in [1, 2, 3, 4, 7, 8, 15, 16] {
            let data: Vec<_> = (0..70000).map(|i| (i % period) as u8).collect();
            roundtrip(&data);
            assert!(compress_block(&data).len() < data.len() / 100);
        }
        let rows: Vec<_> = (0..65536u64).flat_map(|i| {
            [i / 4, i & 255, 0, i % 397].into_iter().flat_map(u64::to_le_bytes)
        }).collect();
        roundtrip(&rows);
    }

    #[test]
    fn short_sequences_keep_the_literal_and_match_length_boundaries() {
        for offset in [1, 2, 13, 14, 15] {
            let prefix = &b"abcdefghijklmno"[..offset];
            for code in [3, 14, 15, 16, 269, 270] {
                let mut src: Vec<_> = prefix.iter().copied().cycle().take(offset + 4 + code).collect();
                src.extend_from_slice(b"12345");
                let mut expected = vec![((offset << 4) | code.min(15)) as u8];
                if offset == 15 { expected.push(0); }
                expected.extend_from_slice(prefix);
                expected.extend_from_slice(&[offset as u8, 0]);
                if code == 270 { expected.extend_from_slice(&[255, 0]); }
                else if code >= 15 { expected.push((code - 15) as u8); }
                expected.extend_from_slice(b"\x5012345");
                assert_eq!(compress_block(&src), expected);
                roundtrip(&src);
            }
        }
    }

    #[test]
    fn decodes_independently_constructed_sequences() {
        for offset in [1usize, 2, 3, 4, 7, 8, 15, 16, 65535] {
            let mut encoded = vec![((offset.min(15) as u8) << 4) | 15];
            // Independent literal length encoding, including the maximum offset.
            if offset >= 15 {
                let mut extra = offset - 15;
                while extra >= 255 { encoded.push(255); extra -= 255; }
                encoded.push(extra as u8);
            }
            let prefix: Vec<_> = (0..offset).map(|i| (i % 251) as u8).collect();
            encoded.extend_from_slice(&prefix);
            encoded.extend_from_slice(&(offset as u16).to_le_bytes());
            encoded.extend_from_slice(&[255, 1, 0x50, 1, 2, 3, 4, 5]);
            let mut want = prefix.clone();
            want.extend(prefix.iter().copied().cycle().take(275));
            want.extend_from_slice(&[1, 2, 3, 4, 5]);
            assert_eq!(decompress_block(&encoded, want.len()).as_ref(), Some(&want));
        }
    }

    #[test]
    fn malformed_blocks_fail_without_publishing_partial_output() {
        let mut dst = vec![17; 30];
        for (src, n) in [
            (&[][..], 0), (&[0x01], 0), (&[0x10], 1), (&[0xf0, 255], 270),
            (&[0x10, 7, 1], 13), (&[0x10, 7, 0, 0], 13), (&[0x10, 7, 2, 0], 13),
            (&[0x1f, 7, 1, 0, 255], 300), (&[0x10, 7], 0), (&[0x10, 7, 0], 1),
            (&[0], usize::MAX), (&[0x10, 9], 2),
        ] {
            assert!(!decompress_block_into(src, &mut dst, n), "{src:?}, {n}");
            assert!(dst.is_empty());
            let mut frame = (n as u32).to_le_bytes().to_vec();
            frame.extend_from_slice(src);
            assert_eq!(validated_len(&frame, n), None);
        }
        assert!(decompress_framed(&[255; 8], usize::MAX).is_none());
        let src = vec![9; 1000];
        let good = compress_block(&src);
        for n in 0..good.len() { assert!(decompress_block(&good[..n], src.len()).is_none()); }
    }

    #[test]
    fn hc_round_trips_and_beats_fast_on_rust_source() {
        let mut rust_src = Vec::new();
        for i in 0..200u32 {
            rust_src.extend_from_slice(
                format!(
                    "pub fn compute_widget_layout_{i}(cx: &mut Cx, rect: Rect, align: Align) -> Option<Vec2d> {{\n    let size = cx.turtle_size(rect, align);\n    if size.x > 0.0 && size.y > 0.0 {{ Some(Vec2d {{ x: size.x + {i}.0, y: size.y }}) }} else {{ None }}\n}}\n"
                ).as_bytes(),
            );
        }
        let fast = compress_framed(&rust_src);
        let hc = compress_framed_hc(&rust_src);
        assert_eq!(validated_len(&hc, rust_src.len()), Some(rust_src.len()));
        assert_eq!(framed_len(&hc, rust_src.len()), Some(rust_src.len()));
        assert_eq!(decompress_framed(&hc, rust_src.len()).as_deref(), Some(&rust_src[..]));
        for cut in [0, 1, 7, 513, rust_src.len() / 2, rust_src.len()] {
            assert_eq!(decompress_framed_prefix(&hc, cut).as_deref(), Some(&rust_src[..cut]));
        }
        assert!(hc.len() <= fast.len(), "hc={} > fast={}", hc.len(), fast.len());
        // Edge sizes: empty, tiny, threshold boundary, pseudo-random, repetitive.
        let random: Vec<u8> = (0..70000).scan(91u32, |s, _| {
            *s ^= *s << 13; *s ^= *s >> 17; *s ^= *s << 5; Some(*s as u8)
        }).collect();
        for data in [&[][..], &random[..11], &random[..511], &random[..512], &random[..66000], &vec![b'x'; 70000][..]] {
            let f = compress_framed_hc(data);
            assert_eq!(validated_len(&f, data.len()), Some(data.len()));
            assert_eq!(decompress_framed(&f, data.len()).as_deref(), Some(data));
        }
    }
}
