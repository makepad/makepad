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

/// The value of a 4-bit length field and its extension bytes.
fn length(src: &mut &[u8], nibble: u8) -> Result<usize, &'static str> {
    let mut n = usize::from(nibble);
    if nibble == 15 {
        loop {
            let more = take(src, 1)?[0];
            n = n.checked_add(usize::from(more)).ok_or("invalid LZ4 length")?;
            if more != 255 { break; }
        }
    }
    Ok(n)
}

/// Decode a linked block at the end of `out`, which is also its history. Offsets are 16 bits,
/// so they reach at most 65535 bytes back. The work is linear in the input and output bytes.
fn append_linked(mut src: &[u8], out: &mut Vec<u8>, space: usize, limit: usize) -> Result<(), &'static str> {
    const OVERSIZED: &str = "invalid or oversized LZ4 block";
    let end = out.len() + space;
    loop {
        let token = take(&mut src, 1)?[0];
        let n = length(&mut src, token >> 4)?;
        let literals = take(&mut src, n)?;
        if n > end - out.len() { return Err(OVERSIZED); }
        reserve(out, n, limit)?;
        out.extend_from_slice(literals);
        if src.is_empty() {
            return if token & 15 == 0 { Ok(()) } else { Err("truncated LZ4 block") };
        }
        let offset = usize::from(u16::from_le_bytes(take(&mut src, 2)?.try_into().unwrap()));
        if offset == 0 || offset > out.len() { return Err("LZ4 offset outside the history window"); }
        let mut n = length(&mut src, token & 15)?.checked_add(4).ok_or(OVERSIZED)?;
        if n > end - out.len() { return Err(OVERSIZED); }
        reserve(out, n, limit)?;
        // An overlapping match repeats its period, which doubles with every copy.
        let from = out.len() - offset;
        while n != 0 {
            let run = n.min(out.len() - from);
            out.extend_from_within(from..from + run);
            n -= run;
        }
    }
}

/// Grow geometrically, but never past `limit` bytes in total.
fn reserve(out: &mut Vec<u8>, more: usize, limit: usize) -> Result<(), &'static str> {
    let end = out.len() + more;
    if end > out.capacity() {
        let capacity = end.max(out.capacity().saturating_mul(2)).min(limit);
        out.try_reserve_exact(capacity - out.len()).map_err(|_| "out of memory for LZ4 store")?;
    }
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
    let mut decoded = Vec::new();
    loop {
        kick();
        let size = word(take(&mut src, 4)?);
        if size == 0 { break; }
        let bytes = (size & 0x7fff_ffff) as usize;
        if bytes > block_size { return Err("oversized LZ4 block"); }
        let data = take(&mut src, bytes)?;
        if flags & 0x10 != 0 && word(take(&mut src, 4)?) != checksum(data, &mut kick) {
            return Err("invalid LZ4 block checksum");
        }
        let start = out.len();
        let space = block_size.min(limit - start);
        if size >> 31 != 0 {
            if bytes > space { return Err("LZ4 store exceeds size limit"); }
            reserve(&mut out, bytes, limit)?;
            out.extend_from_slice(data);
        } else if flags & 0x20 == 0 {
            append_linked(data, &mut out, space, limit)?;
        } else {
            // Reuse a block buffer; a short decoded block must not zero several MiB per iteration.
            if decoded.len() < space {
                decoded.try_reserve_exact(space - decoded.len()).map_err(|_| "out of memory for LZ4 block")?;
                decoded.resize(space, 0);
            }
            let n = block_decode(data, &mut decoded[..space]).map_err(|_| "invalid or oversized LZ4 block")?;
            let block = decoded[..space].get(..n).ok_or("invalid decoded LZ4 length")?;
            reserve(&mut out, n, limit)?;
            out.extend_from_slice(block);
        }
    }
    if flags & 4 != 0 && word(take(&mut src, 4)?) != checksum(&out, &mut kick) {
        return Err("invalid LZ4 content checksum");
    }
    if !src.is_empty() || declared.is_some_and(|n| n != out.len()) { return Err("invalid LZ4 frame length"); }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn frame(blocks: &[&[u8]]) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        let descriptor = [0x40, 0x40]; // linked blocks of up to 64 KiB
        out.extend(descriptor);
        out.push((checksum(&descriptor, &mut || {}) >> 8) as u8);
        for block in blocks {
            out.extend((block.len() as u32).to_le_bytes());
            out.extend(*block);
        }
        out.extend([0; 4]);
        out
    }

    fn unpack(blocks: &[&[u8]], max: usize) -> Result<Vec<u8>, &'static str> {
        decode(&frame(blocks), max, |_, _| panic!("linked blocks decode in place"), || {})
    }

    #[test]
    fn linked_blocks_read_the_window_and_nothing_before_it() {
        let abc: &[u8] = b"\x30abc";
        // Five bytes from three back, then the literal `!`.
        assert_eq!(unpack(&[abc, b"\x01\x03\0\x10!"], 9).unwrap(), b"abcabcab!");
        assert_eq!(unpack(&[abc, b"\x01\x03\0\x10!"], 8), Err("invalid or oversized LZ4 block"));
        for (block, error) in [
            (&b"\x01\x04\0\x10!"[..], "LZ4 offset outside the history window"),
            (b"\x01\0\0\x10!", "LZ4 offset outside the history window"),
            (b"\x01\xff\xff\x10!", "LZ4 offset outside the history window"),
            (b"\x01\x03", "truncated LZ4 frame"),
            (b"\x01\x03\0", "truncated LZ4 frame"),
            (b"\xf0\xff", "truncated LZ4 frame"),
            (b"\x31abc", "truncated LZ4 block"),
        ] {
            assert_eq!(unpack(&[abc, block], 1 << 20), Err(error), "{block:?}");
        }
        // The farthest offset a block can name, once the history is longer than that.
        let data: Vec<u8> = (0..40_000u32).map(|i| (i * i >> 7) as u8).collect();
        let mut long = [&[0xf0][..], &[255; 156], &[205]].concat();
        long.extend(&data);
        let out = unpack(&[&long, &long, b"\0\xff\xff\x10!"], 1 << 20).unwrap();
        assert_eq!(out[80_000..80_004], out[80_000 - 65535..80_004 - 65535]);
        assert_eq!(out.len(), 80_005);
    }

    #[test]
    fn many_tiny_linked_blocks_cost_their_own_size() {
        // With a copied window this is 13 GB of memory traffic.
        let blocks = vec![&b"\x10x"[..]; 200_000];
        assert_eq!(unpack(&blocks, 1 << 20).unwrap(), vec![b'x'; 200_000]);
    }
}
