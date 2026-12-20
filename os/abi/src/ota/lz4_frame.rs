//! Bounded, dictionary-free LZ4 frame decoding for OTA payloads on no_std targets.
use alloc::vec::Vec;

pub const MAGIC: [u8; 4] = 0x184d_2204u32.to_le_bytes();

fn word(src: &[u8]) -> u32 {
    u32::from_le_bytes(src[..4].try_into().unwrap())
}

// LZ4 uses seed-zero XXH32 for descriptor, block and content checksums.
fn checksum(src: &[u8], kick: &mut impl FnMut()) -> u32 {
    const P1: u32 = 0x9e37_79b1;
    const P2: u32 = 0x85eb_ca77;
    const P3: u32 = 0xc2b2_ae3d;
    const P4: u32 = 0x27d4_eb2f;
    const P5: u32 = 0x1656_67b1;
    let mut lanes = [P1.wrapping_add(P2), P2, 0, 0u32.wrapping_sub(P1)];
    let stripes = src.len() / 16 * 16;
    for chunk in src[..stripes].chunks(1 << 20) {
        kick();
        for stripe in chunk.chunks_exact(16) {
            for (lane, data) in lanes.iter_mut().zip(stripe.chunks_exact(4)) {
                *lane = lane.wrapping_add(word(data).wrapping_mul(P2)).rotate_left(13).wrapping_mul(P1);
            }
        }
    }
    let mut h = if stripes == 0 { P5 } else {
        lanes[0].rotate_left(1).wrapping_add(lanes[1].rotate_left(7))
            .wrapping_add(lanes[2].rotate_left(12)).wrapping_add(lanes[3].rotate_left(18))
    }.wrapping_add(src.len() as u32);
    let mut words = src[stripes..].chunks_exact(4);
    for bytes in &mut words {
        h = h.wrapping_add(word(bytes).wrapping_mul(P3)).rotate_left(17).wrapping_mul(P4);
    }
    for &byte in words.remainder() {
        h = h.wrapping_add(u32::from(byte).wrapping_mul(P5)).rotate_left(11).wrapping_mul(P1);
    }
    h = (h ^ (h >> 15)).wrapping_mul(P2);
    h = (h ^ (h >> 13)).wrapping_mul(P3);
    h ^ (h >> 16)
}

fn take<'a>(src: &mut &'a [u8], len: usize) -> Result<&'a [u8], &'static str> {
    let (data, rest) = src.split_at_checked(len).ok_or("truncated LZ4 frame")?;
    *src = rest;
    Ok(data)
}

/// Include a linked block's history in its first literal run so it can use the same
/// checked block decoder as independent blocks. Match offsets are unchanged.
fn prepend_history(src: &[u8], history: &[u8], buf: &mut Vec<u8>) -> Result<(), &'static str> {
    let mut rest = src;
    let token = take(&mut rest, 1)?[0];
    let mut literals = usize::from(token >> 4);
    if literals == 15 {
        loop {
            let n = take(&mut rest, 1)?[0];
            literals += usize::from(n);
            if n != 255 { break; }
        }
    }
    if literals > rest.len() { return Err("invalid LZ4 literals"); }
    let len = history.len() + literals;
    buf.clear();
    buf.try_reserve(1 + len / 255 + 1 + history.len() + rest.len()).map_err(|_| "out of memory for LZ4 history")?;
    buf.push((len.min(15) as u8) << 4 | (token & 15));
    if len >= 15 {
        buf.resize(1 + (len - 15) / 255, 255);
        buf.push(((len - 15) % 255) as u8);
    }
    buf.extend_from_slice(history);
    buf.extend_from_slice(rest);
    Ok(())
}

pub fn decode(
    frame: &[u8], max_bytes: usize,
    block_decode: impl Fn(&[u8], &mut [u8]) -> Result<usize, ()>,
    mut kick: impl FnMut(),
) -> Result<Vec<u8>, &'static str> {
    let mut src = frame;
    if take(&mut src, 4)? != MAGIC { return Err("invalid LZ4 frame magic"); }
    let descriptor = src;
    let flags = take(&mut src, 1)?[0];
    let bd = take(&mut src, 1)?[0];
    if flags >> 6 != 1 || flags & 3 != 0 || bd & 0x8f != 0 || bd >> 4 < 4 {
        return Err("unsupported LZ4 frame descriptor");
    }
    let block_size = 1 << (8 + 2 * (bd >> 4));
    let declared = if flags & 8 != 0 {
        let n = u64::from_le_bytes(take(&mut src, 8)?.try_into().unwrap());
        if n > max_bytes as u64 { return Err("LZ4 store exceeds size limit"); }
        Some(n as usize)
    } else { None };
    let header = &descriptor[..descriptor.len() - src.len()];
    if take(&mut src, 1)?[0] != (checksum(header, &mut kick) >> 8) as u8 {
        return Err("invalid LZ4 header checksum");
    }
    let mut out = Vec::new();
    if let Some(size) = declared {
        out.try_reserve_exact(size).map_err(|_| "out of memory for LZ4 store")?;
    }
    let limit = declared.unwrap_or(max_bytes);
    let mut linked = Vec::new();
    let mut decoded = Vec::new();
    loop {
        kick();
        let size = word(take(&mut src, 4)?);
        if size == 0 { break; }
        let bytes = (size & 0x7fff_ffff) as usize;
        if bytes > block_size { return Err("oversized LZ4 block"); }
        let mut data = take(&mut src, bytes)?;
        if flags & 0x10 != 0 && word(take(&mut src, 4)?) != checksum(data, &mut kick) {
            return Err("invalid LZ4 block checksum");
        }
        let start = out.len();
        let space = block_size.min(limit - start);
        let block = if size >> 31 != 0 {
            if bytes > space { return Err("LZ4 store exceeds size limit"); }
            data
        } else {
            let history = if flags & 0x20 == 0 { start.min(65535) } else { 0 };
            if history != 0 {
                prepend_history(data, &out[start - history..], &mut linked)?;
                data = &linked;
            }
            // Reuse a block buffer; a short decoded block must not zero several MiB per iteration.
            let room = history + space;
            if decoded.len() < room {
                decoded.try_reserve_exact(room - decoded.len()).map_err(|_| "out of memory for LZ4 block")?;
                decoded.resize(room, 0);
            }
            let n = block_decode(data, &mut decoded[..room]).map_err(|_| "invalid or oversized LZ4 block")?;
            decoded.get(history..n).filter(|_| n <= room).ok_or("invalid decoded LZ4 length")?
        };
        let end = start + block.len();
        if end > out.capacity() {
            let capacity = end.max(out.capacity().saturating_mul(2)).min(limit);
            out.try_reserve_exact(capacity - start).map_err(|_| "out of memory for LZ4 store")?;
        }
        out.extend_from_slice(block);
    }
    if flags & 4 != 0 && word(take(&mut src, 4)?) != checksum(&out, &mut kick) {
        return Err("invalid LZ4 content checksum");
    }
    if !src.is_empty() || declared.is_some_and(|n| n != out.len()) { return Err("invalid LZ4 frame length"); }
    Ok(out)
}
