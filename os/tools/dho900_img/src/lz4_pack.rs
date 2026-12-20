//! Independent LZ4-HC blocks in the MakepadOS boot container.
use crate::Result;
pub use dho900_pkg::entries::unpack_mkplz4;
use makepad_os_core::lz4_boot::{
    self, encode_block_entry, Lz4BootHeader, ELF_MERKLE_BLOCK_SIZE, MKPLZ4_BLOCK_ENTRY_LEN, MKPLZ4_COMP_RAW_BIT,
    MKPLZ4_DEFAULT_BLOCK_SIZE, MKPLZ4_FLAG_ARM64_BRANCHES, MKPLZ4_FLAG_BLOCK_CRC, MKPLZ4_FLAG_BLOCK_SHA256,
    MKPLZ4_FLAG_SHA256, MKPLZ4_HEADER_LEN, MKPLZ4_MAX_BLOCK_SIZE, MKPLZ4_MIN_BLOCK_SIZE, MKPLZ4_VERSION,
};
use makepad_os_core::ota::Sha256;

fn push_lz4_extra_len(out: &mut Vec<u8>, len: usize) {
    if len < 15 {
        return;
    }
    let mut rem = len - 15;
    while rem >= 255 {
        out.push(255);
        rem -= 255;
    }
    out.push(rem as u8);
}

fn emit_lz4_literals(out: &mut Vec<u8>, lit: &[u8]) {
    let tok_lit = lit.len().min(15) as u8;
    out.push(tok_lit << 4);
    push_lz4_extra_len(out, lit.len());
    out.extend_from_slice(lit);
}

fn emit_lz4_sequence(out: &mut Vec<u8>, lit: &[u8], offset: usize, match_len: usize) {
    let match_code = match_len - 4;
    let tok_lit = lit.len().min(15) as u8;
    let tok_mat = match_code.min(15) as u8;
    out.push((tok_lit << 4) | tok_mat);
    push_lz4_extra_len(out, lit.len());
    out.extend_from_slice(lit);
    out.extend_from_slice(&(offset as u16).to_le_bytes());
    push_lz4_extra_len(out, match_code);
}

/// Standard LZ4-HC block compressor (hash chain + lazy matching), emitting standard LZ4 block
/// bytes compatible with `makepad_os_core::lz4_boot`.
fn compress_lz4_hc_block(input: &[u8], hc_level: i32) -> Vec<u8> {
    const MINMATCH: usize = 4;
    const LASTLITERALS: usize = 5;
    const MFLIMIT: usize = 12;
    const MAX_DISTANCE: usize = 65_535;
    const HASH_BITS: usize = 15;
    const HASH_SIZE: usize = 1 << HASH_BITS;
    const CHAIN_SIZE: usize = 1 << 16;
    const CHAIN_MASK: usize = CHAIN_SIZE - 1;

    let mut out = Vec::with_capacity(input.len() + input.len() / 255 + 16);
    if input.is_empty() {
        out.push(0);
        return out;
    }
    if input.len() < MFLIMIT + 1 {
        emit_lz4_literals(&mut out, input);
        return out;
    }

    let max_attempts = 1usize << hc_level.clamp(2, 11);
    let nice_len = if hc_level >= 10 { 256 } else if hc_level >= 9 { 128 } else { 64 };
    let mf_limit = input.len() - MFLIMIT;
    let match_limit = input.len() - LASTLITERALS;

    let mut head = vec![u32::MAX; HASH_SIZE];
    let mut chain = vec![0u16; CHAIN_SIZE];
    let mut next_to_insert = 0usize;

    let hash4 = |p: usize| -> usize {
        let v = u32::from_le_bytes([input[p], input[p + 1], input[p + 2], input[p + 3]]);
        ((v.wrapping_mul(2_654_435_761)) >> (32 - HASH_BITS)) as usize
    };

    let insert_up_to = |head: &mut [u32], chain: &mut [u16], next: &mut usize, target: usize| {
        let limit = target.min(mf_limit + 1);
        while *next < limit {
            let p = *next;
            let h = hash4(p);
            let prev = head[h];
            let delta = if prev != u32::MAX && p > prev as usize && p - prev as usize <= MAX_DISTANCE {
                (p - prev as usize) as u16
            } else {
                0
            };
            chain[p & CHAIN_MASK] = delta;
            head[h] = p as u32;
            *next += 1;
        }
    };

    let find_best = |head: &[u32], chain: &[u16], pos: usize| -> (usize, usize) {
        let h = hash4(pos);
        let mut cand = head[h];
        let mut best_len = MINMATCH - 1;
        let mut best_off = 0usize;
        let mut attempts = max_attempts;
        let p_u32 = u32::from_le_bytes([input[pos], input[pos + 1], input[pos + 2], input[pos + 3]]);
        let max_len = match_limit - pos;

        while cand != u32::MAX && attempts > 0 {
            let c = cand as usize;
            if pos <= c || pos - c > MAX_DISTANCE {
                break;
            }
            // Fast end-byte rejection before scanning from start of match.
            if best_len < max_len
                && input[c + best_len] == input[pos + best_len]
                && u32::from_le_bytes([input[c], input[c + 1], input[c + 2], input[c + 3]]) == p_u32
            {
                let mut mlen = MINMATCH;
                while mlen + 8 <= max_len && input[c + mlen..c + mlen + 8] == input[pos + mlen..pos + mlen + 8] {
                    mlen += 8;
                }
                while mlen < max_len && input[c + mlen] == input[pos + mlen] {
                    mlen += 1;
                }
                if mlen > best_len {
                    best_len = mlen;
                    best_off = pos - c;
                    if best_len >= nice_len || best_len == max_len {
                        break;
                    }
                }
            }
            let delta = chain[c & CHAIN_MASK] as usize;
            if delta == 0 || c < delta {
                break;
            }
            cand = (c - delta) as u32;
            attempts -= 1;
        }
        (best_len, best_off)
    };

    let mut anchor = 0usize;
    let mut pos = 0usize;

    while pos <= mf_limit {
        insert_up_to(&mut head, &mut chain, &mut next_to_insert, pos);
        let (mut ml, mut off) = find_best(&head, &chain, pos);
        if ml < MINMATCH {
            pos += 1;
            continue;
        }

        // Pay for extra literals only when a later match saves more bytes.
        while pos + 1 <= mf_limit && ml < nice_len {
            insert_up_to(&mut head, &mut chain, &mut next_to_insert, pos + 1);
            let (ml2, off2) = find_best(&head, &chain, pos + 1);
            if ml2 > ml + 1 {
                pos += 1;
                ml = ml2;
                off = off2;
                continue;
            }
            if hc_level >= 10 && pos + 2 <= mf_limit {
                insert_up_to(&mut head, &mut chain, &mut next_to_insert, pos + 2);
                let (ml3, off3) = find_best(&head, &chain, pos + 2);
                if ml3 > ml + 2 {
                    pos += 2;
                    ml = ml3;
                    off = off3;
                    continue;
                }
            }
            break;
        }
        // Absorb preceding literals if this candidate also matches backwards.
        while pos > anchor && pos > off && input[pos - 1] == input[pos - off - 1] {
            pos -= 1;
            ml += 1;
        }

        emit_lz4_sequence(&mut out, &input[anchor..pos], off, ml);
        pos += ml;
        anchor = pos;
    }

    emit_lz4_literals(&mut out, &input[anchor..]);
    out
}

/// Encodes `raw` into the `MKPLZ401` block-compressed boot container.
///
/// Each block uses raw bytes whenever the compressed representation would be as large or larger.
pub fn encode_mkplz4(raw: &[u8], block_size: u32, hc_level: i32) -> Vec<u8> {
    encode_blocks(raw, block_size, hc_level, 0)
}

fn encode_blocks(raw: &[u8], block_size: u32, hc_level: i32, extra_flags: u32) -> Vec<u8> {
    let block_size = if block_size == 0 { MKPLZ4_DEFAULT_BLOCK_SIZE } else { block_size };
    assert!(
        block_size.is_power_of_two() && (MKPLZ4_MIN_BLOCK_SIZE..=MKPLZ4_MAX_BLOCK_SIZE).contains(&block_size),
        "MKPLZ401 block_size {block_size} must be a power of 2 in {MKPLZ4_MIN_BLOCK_SIZE}..={MKPLZ4_MAX_BLOCK_SIZE}"
    );

    let bs = block_size as usize;
    let block_count = if raw.is_empty() { 0 } else { raw.len().div_ceil(bs) };
    let payload_sha256 = Sha256::digest(raw);
    let hdr = Lz4BootHeader {
        version: MKPLZ4_VERSION,
        flags: MKPLZ4_FLAG_SHA256 | MKPLZ4_FLAG_BLOCK_CRC | extra_flags,
        uncompressed_len: raw.len() as u64,
        block_size,
        block_count: block_count as u32,
        payload_sha256,
    };
    let mut hdr_bytes = [0u8; MKPLZ4_HEADER_LEN];
    hdr.write_to(&mut hdr_bytes);

    let hashes = extra_flags & MKPLZ4_FLAG_BLOCK_SHA256 != 0;
    let mut table = Vec::with_capacity(block_count * (MKPLZ4_BLOCK_ENTRY_LEN + if hashes { 32 } else { 0 }));
    let mut data = Vec::with_capacity(raw.len() / 2 + 64);

    let mut scratch = Vec::new();
    for (index, chunk) in raw.chunks(bs).enumerate() {
        let input = if extra_flags & MKPLZ4_FLAG_ARM64_BRANCHES != 0 {
            scratch.clear();
            scratch.extend_from_slice(chunk);
            lz4_boot::arm64_branches(&mut scratch, index * bs, true);
            scratch.as_slice()
        } else { chunk };
        let compressed = compress_lz4_hc_block(input, hc_level);
        let (stored, flag) =
            if compressed.len() < chunk.len() { (compressed.as_slice(), 0) } else { (chunk, MKPLZ4_COMP_RAW_BIT) };
        let crc = lz4_boot::crc32_ieee(stored);
        table.extend_from_slice(&encode_block_entry(stored.len() as u32 | flag, chunk.len() as u32, crc));
        data.extend_from_slice(stored);
    }
    if hashes {
        for chunk in raw.chunks(bs) {
            table.extend_from_slice(&Sha256::digest(chunk));
        }
    }

    let mut out = Vec::with_capacity(MKPLZ4_HEADER_LEN + table.len() + data.len());
    out.extend_from_slice(&hdr_bytes);
    out.extend_from_slice(&table);
    out.extend_from_slice(&data);
    out
}

pub fn compress_mkplz4_verified(raw: &[u8]) -> Result<Vec<u8>> {
    compress_verified(raw, MKPLZ4_DEFAULT_BLOCK_SIZE, 0)
}

/// One verified leaf per independently readable resident ELF block.
pub fn compress_arm64_jit_verified(raw: &[u8]) -> Result<Vec<u8>> {
    dho900_pkg::entries::check_elf_aarch64(raw)?;
    if raw.len() as u64 > dho900_pkg::entries::MAX_JIT_BYTES {
        return Err("JIT exceeds loader limit".into());
    }
    compress_verified(raw, ELF_MERKLE_BLOCK_SIZE as u32, MKPLZ4_FLAG_ARM64_BRANCHES | MKPLZ4_FLAG_BLOCK_SHA256)
}

fn compress_verified(raw: &[u8], block_size: u32, extra_flags: u32) -> Result<Vec<u8>> {
    let encoded = encode_blocks(raw, block_size, 12, extra_flags);
    let mut decoded = vec![0; raw.len()];
    lz4_boot::decompress_image(&encoded, &mut decoded, raw.len() as u64)
        .map_err(|e| format!("MKPLZ401 verification: {e:?}"))?;
    if decoded != raw {
        return Err("MKPLZ401 decoded payload differs from input".into());
    }
    Ok(encoded)
}

pub fn sha256_hex(data: &[u8]) -> String {
    crate::sha1::hex(&Sha256::digest(data))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arm64_boot_blocks_restore_before_publication() {
        let mut data = Vec::new();
        for i in 0..MKPLZ4_MIN_BLOCK_SIZE / 2 {
            let bl = 0x9400_0000 | (5u32.wrapping_sub(i) & 0x03ff_ffff);
            data.extend_from_slice(&bl.to_le_bytes());
        }
        data.extend_from_slice(&[1, 2, 3, 0x14, 5]);
        let plain = encode_mkplz4(&data, MKPLZ4_MIN_BLOCK_SIZE, 12);
        let packed = encode_blocks(&data, MKPLZ4_MIN_BLOCK_SIZE, 12, MKPLZ4_FLAG_ARM64_BRANCHES);
        assert!(packed.len() < plain.len());
        let header = lz4_boot::parse_header(&packed, data.len() as u64).unwrap();
        let table_end = MKPLZ4_HEADER_LEN + 3 * MKPLZ4_BLOCK_ENTRY_LEN;
        let mut dst = vec![0; data.len()];
        for e in lz4_boot::blocks(&packed[..table_end], &header) {
            assert_eq!(e.raw, e.index == 2);
            let block = &mut dst[e.raw_off..e.raw_off + e.raw_len];
            lz4_boot::decode_block(&e, &packed[..e.comp_off + e.comp_len], block).unwrap();
            assert_eq!(block, &data[e.raw_off..e.raw_off + e.raw_len]);
        }
        assert_eq!(dho900_pkg::entries::unpack_jit(&packed).unwrap(), data);
        let mut wrong = packed;
        let mut changed = header;
        changed.flags &= !lz4_boot::MKPLZ4_FLAG_ARM64_BRANCHES;
        changed.write_to((&mut wrong[..MKPLZ4_HEADER_LEN]).try_into().unwrap());
        assert_eq!(lz4_boot::decompress_image(&wrong, &mut dst, data.len() as u64),
            Err(lz4_boot::Lz4BootError::Sha256Mismatch));
    }

    #[test]
    fn hc_roundtrips_with_boot_decoder() {
        let mut state = 0x7d93_42f1u32;
        let noise: Vec<_> = (0..4096).map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        }).collect();
        for raw in [&[][..], b"x", b"tiny input", &noise] {
            let packed = compress_mkplz4_verified(raw).unwrap();
            let mut out = vec![0; raw.len()];
            let (_, n) = lz4_boot::decompress_image(&packed, &mut out, raw.len() as u64).unwrap();
            assert_eq!(&out[..n], raw);
        }
        let mut data = vec![0x80; MKPLZ4_DEFAULT_BLOCK_SIZE as usize];
        data.extend(0..=255);
        let encoded = compress_mkplz4_verified(&data).unwrap();
        let hdr = lz4_boot::parse_header(&encoded, data.len() as u64).unwrap();
        assert_eq!(hdr.block_count, 2);
        let flags = |at| crate::le32(&encoded, at) & MKPLZ4_COMP_RAW_BIT;
        assert_eq!(flags(MKPLZ4_HEADER_LEN), 0);
        assert_ne!(flags(MKPLZ4_HEADER_LEN + MKPLZ4_BLOCK_ENTRY_LEN), 0);
        let mut decoded = vec![0; data.len()];
        lz4_boot::decompress_image(&encoded, &mut decoded, data.len() as u64).unwrap();
        assert_eq!(decoded, data);
    }
}
