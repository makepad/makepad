//! Streaming LZ4 frames for standalone Store images. Block decoding uses the boot reader.
#![forbid(unsafe_code)]

use super::store_image::invalid;
use crate::Result;
use makepad_os_core::lz4_boot::decompress_lz4_block;
use std::io::{Read, Write};

pub(super) const MAGIC: [u8; 4] = [4, 0x22, 0x4d, 0x18];

const P1: u32 = 0x9e3779b1;
const P2: u32 = 0x85ebca77;
const P3: u32 = 0xc2b2ae3d;
const P4: u32 = 0x27d4eb2f;
const P5: u32 = 0x165667b1;

// LZ4 uses seed-zero XXH32 for descriptor, stored-block and decoded-content checksums.
struct Checksum {
    lanes: [u32; 4],
    tail: [u8; 16],
    len: u64,
}

impl Checksum {
    fn new() -> Self {
        Self { lanes: [P1.wrapping_add(P2), P2, 0, 0u32.wrapping_sub(P1)], tail: [0; 16], len: 0 }
    }

    fn stripe(lanes: &mut [u32; 4], bytes: &[u8]) {
        for (v, word) in lanes.iter_mut().zip(bytes.chunks_exact(4)) {
            let word = u32::from_le_bytes(word.try_into().unwrap());
            *v = v.wrapping_add(word.wrapping_mul(P2)).rotate_left(13).wrapping_mul(P1);
        }
    }

    fn update(&mut self, mut bytes: &[u8]) {
        let used = self.len as usize % 16;
        self.len += bytes.len() as u64;
        if used != 0 {
            let n = (16 - used).min(bytes.len());
            self.tail[used..used+n].copy_from_slice(&bytes[..n]);
            if used + n < 16 { return; }
            Self::stripe(&mut self.lanes, &self.tail);
            bytes = &bytes[n..];
        }
        let mut stripes = bytes.chunks_exact(16);
        for stripe in &mut stripes { Self::stripe(&mut self.lanes, stripe); }
        let rest = stripes.remainder();
        self.tail[..rest.len()].copy_from_slice(rest);
    }

    fn finish(&self) -> u32 {
        let seed = if self.len < 16 { P5 } else {
            self.lanes.iter().zip([1, 7, 12, 18]).fold(0u32, |acc, (v, n)| acc.wrapping_add(v.rotate_left(n)))
        };
        let mut hash = seed.wrapping_add(self.len as u32);
        let mut words = self.tail[..self.len as usize % 16].chunks_exact(4);
        for word in &mut words {
            let v = u32::from_le_bytes(word.try_into().unwrap());
            hash = hash.wrapping_add(v.wrapping_mul(P3)).rotate_left(17).wrapping_mul(P4);
        }
        for &v in words.remainder() {
            hash = hash.wrapping_add(u32::from(v).wrapping_mul(P5)).rotate_left(11).wrapping_mul(P1);
        }
        hash = (hash ^ (hash >> 15)).wrapping_mul(P2);
        hash = (hash ^ (hash >> 13)).wrapping_mul(P3);
        hash ^ (hash >> 16)
    }

    fn digest(bytes: &[u8]) -> u32 {
        let mut hash = Self::new();
        hash.update(bytes);
        hash.finish()
    }
}

fn bytes<const N: usize>(input: &mut impl Read) -> Result<[u8; N]> {
    let mut b = [0; N];
    input.read_exact(&mut b).map_err(|_| invalid("truncated LZ4 frame"))?;
    Ok(b)
}

pub(super) struct Frame {
    flags: u8,
    block_size: usize,
    size: Option<u64>,
}

impl Frame {
    // The caller has consumed the four-byte magic.
    pub(super) fn header(input: &mut impl Read) -> Result<Self> {
        let desc = bytes::<2>(input)?;
        let [flags, bd] = desc;
        let id = (bd >> 4) & 7;
        if flags >> 6 != 1 || flags & 3 != 0 || bd & 0x8f != 0 || id < 4 {
            return Err(invalid("invalid or dictionary-dependent LZ4 frame"));
        }
        let mut checksum = Checksum::new();
        checksum.update(&desc);
        let size = if flags & 8 != 0 {
            let size = bytes::<8>(input)?;
            checksum.update(&size);
            Some(u64::from_le_bytes(size))
        } else { None };
        if bytes::<1>(input)?[0] != (checksum.finish() >> 8) as u8 {
            return Err(invalid("LZ4 descriptor checksum mismatch"));
        }
        Ok(Self { flags, size, block_size: 1 << (8 + 2 * id) })
    }

    pub(super) fn unpack(&self, input: &mut impl Read, capacity: u64, output: &mut impl Write) -> Result<u64> {
        if self.size.is_some_and(|s| s > capacity) { return Err(invalid("Store exceeds partition size")); }
        let mut stored = Vec::new();
        let mut history = Vec::new();
        let mut prefixed = Vec::new();
        let mut decoded = vec![0; self.block_size + 65536];
        let mut checksum = Checksum::new();
        let mut written = 0u64;
        loop {
            let word = u32::from_le_bytes(bytes(input)?);
            if word == 0 { break; }
            let n = (word & 0x7fff_ffff) as usize;
            if n > self.block_size { return Err(invalid("oversized LZ4 block")); }
            stored.resize(n, 0);
            input.read_exact(&mut stored).map_err(|_| invalid("truncated LZ4 block"))?;
            if self.flags & 16 != 0 && u32::from_le_bytes(bytes(input)?) != Checksum::digest(&stored) {
                return Err(invalid("LZ4 block checksum mismatch"));
            }
            let data = if word >> 31 != 0 { stored.as_slice() } else {
                let src = if history.is_empty() { &stored } else {
                    prefix_literals(&stored, &history, &mut prefixed)?;
                    &prefixed
                };
                let n = decompress_lz4_block(src, &mut decoded[..self.block_size + history.len()])
                    .map_err(|_| invalid("invalid compressed LZ4 block"))?;
                decoded.get(history.len()..n).ok_or_else(|| invalid("invalid linked LZ4 block"))?
            };
            written = written.checked_add(data.len() as u64).filter(|n| *n <= capacity)
                .ok_or_else(|| invalid("Store exceeds partition size"))?;
            output.write_all(data)?;
            if self.flags & 4 != 0 { checksum.update(data); }
            if self.flags & 32 == 0 {
                let keep = history.len().min(65536usize.saturating_sub(data.len()));
                history.drain(..history.len() - keep);
                history.extend_from_slice(&data[data.len().saturating_sub(65536)..]);
            }
        }
        if self.flags & 4 != 0 && u32::from_le_bytes(bytes(input)?) != checksum.finish() {
            return Err(invalid("LZ4 content checksum mismatch"));
        }
        if self.size.is_some_and(|size| size != written) || input.read(&mut [0])? != 0 {
            return Err(invalid("LZ4 content size mismatch or trailing bytes"));
        }
        Ok(written)
    }
}

// Add the linked block's dictionary to its first literal run so the boot decoder can
// resolve cross-block offsets. Only the bytes after this prefix belong to the image.
fn prefix_literals(block: &[u8], history: &[u8], dest: &mut Vec<u8>) -> Result<()> {
    let (&token, mut rest) = block.split_first().ok_or_else(|| invalid("empty compressed LZ4 block"))?;
    let mut literals = usize::from(token >> 4);
    if literals == 15 {
        loop {
            let (&n, tail) = rest.split_first().ok_or_else(|| invalid("truncated LZ4 literal length"))?;
            rest = tail;
            literals += usize::from(n);
            if n < 255 { break; }
        }
    }
    if literals > rest.len() { return Err(invalid("truncated LZ4 literals")); }
    let count = history.len() + literals;
    dest.clear();
    dest.push(((count.min(15) as u8) << 4) | (token & 15));
    if count >= 15 {
        let extra = count - 15;
        dest.resize(dest.len() + extra / 255, 255);
        dest.push((extra % 255) as u8);
    }
    dest.extend_from_slice(history);
    dest.extend_from_slice(rest);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_block_can_reference_the_previous_block() {
        let mut input = &b"\x40\x40\xc0\x04\x00\x00\x80abcd\x09\x00\x00\x00\x04\x04\x00\x50tail!\x00\x00\x00\x00"[..];
        let frame = Frame::header(&mut input).unwrap();
        let mut output = Vec::new();
        assert_eq!(frame.unpack(&mut input, 17, &mut output).unwrap(), 17);
        assert_eq!(output, b"abcdabcdabcdtail!");
    }

    #[test]
    fn checksum_matches_reference_across_short_reads() {
        let data = b"Nobody inspects the spammish repetition";
        for chunk in 1..=data.len() {
            let mut sum = Checksum::new();
            for bytes in data.chunks(chunk) { sum.update(bytes); }
            assert_eq!(sum.finish(), 0xe2293b2f);
        }
    }
}
