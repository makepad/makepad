use crate::boot::{Boot, Cursor, Stream};
use alloc::vec::Vec;
use fs_common::{cache::BlockCache, BlockReader, FsError};

struct Segment {
    first: u16,
    values: Vec<u16>,
}

pub struct Upcase(Vec<Segment>);

impl Upcase {
    pub fn load<B: BlockReader>(
        cache: &mut BlockCache<B>,
        boot: &Boot,
        stream: Stream,
        checksum: u32,
    ) -> Result<Self, FsError> {
        stream.check(boot)?;
        // Even encoding one identity at a time takes at most two words per code unit.
        if stream.length == 0 || stream.length % 2 != 0 || stream.length > 4 * 65536 {
            return Err(FsError::Corrupt);
        }
        let mut bytes = alloc::vec![0; stream.length as usize];
        Cursor::new(stream).read(cache, boot, 0, &mut bytes, true)?;
        if bytes
            .iter()
            .fold(0u32, |s, b| s.rotate_right(1).wrapping_add(u32::from(*b)))
            != checksum
        {
            return Err(FsError::Corrupt);
        }
        let mut table = Self(Vec::new());
        let mut code = 0u32;
        let mut words = bytes
            .chunks_exact(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]));
        while let Some(word) = words.next() {
            if code >= 65536 {
                return Err(FsError::Corrupt);
            }
            if word == 0xffff && code != 0xffff {
                let count = words.next().ok_or(FsError::Corrupt)?;
                if count == 0 {
                    return Err(FsError::Corrupt);
                }
                code += u32::from(count);
            } else {
                if u32::from(word) != code {
                    table.insert(code as u16, word);
                }
                code += 1;
            }
        }
        if code != 65536
            || (0..128u8).any(|c| table.upper(u16::from(c)) != u16::from(c.to_ascii_uppercase()))
        {
            return Err(FsError::Corrupt);
        }
        Ok(table)
    }

    // Store mappings in order. Leave long identity runs implicit. Once the index is
    // full the last segment can grow dense, even for an unusually fragmented table.
    fn insert(&mut self, code: u16, value: u16) {
        let dense_tail = self.0.len() == 64;
        if let Some(segment) = self.0.last_mut() {
            let end = usize::from(segment.first) + segment.values.len();
            if dense_tail || usize::from(code) - end < 8 {
                segment
                    .values
                    .extend((end..usize::from(code)).map(|k| k as u16));
                segment.values.push(value);
                return;
            }
        }
        self.0.push(Segment {
            first: code,
            values: alloc::vec![value],
        });
    }

    pub fn upper(&self, code: u16) -> u16 {
        let index = self.0.partition_point(|s| s.first <= code);
        if index == 0 {
            return code;
        }
        let s = &self.0[index - 1];
        s.values
            .get(usize::from(code - s.first))
            .copied()
            .unwrap_or(code)
    }

    pub fn hash(&self, name: &str) -> u16 {
        name.encode_utf16()
            .map(|u| self.upper(u))
            .flat_map(u16::to_le_bytes)
            .fold(0u16, |s, b| s.rotate_right(1).wrapping_add(u16::from(b)))
    }

    pub fn matches(&self, a: &str, b: &str) -> bool {
        a.encode_utf16()
            .map(|u| self.upper(u))
            .eq(b.encode_utf16().map(|u| self.upper(u)))
    }
}
