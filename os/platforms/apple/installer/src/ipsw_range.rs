use crate::{staging::TempFile, InstallerError, Result};
use makepad_fast_inflate::Crc32;
use makepad_os_core::ota::Sha256;
use std::{
    collections::HashSet,
    io::{self, Write},
    path::Path,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zip64Entry {
    pub file_name: String,
    pub compression_method: u16,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub local_header_offset: u64,
}

pub trait RangeSource {
    fn total_len(&self) -> u64;
    fn read_range(&mut self, start: u64, end_inclusive: u64, out: &mut dyn std::io::Write) -> Result<()>;
}
const MAX_CD: u64 = 32 << 20;
pub(crate) const CHUNK: u64 = 4 << 20;
fn bad(s: &str) -> InstallerError {
    InstallerError::Zip64(s.into())
}

fn add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b).ok_or_else(|| bad("ZIP offset overflow"))
}

fn word<const N: usize>(b: &[u8], at: usize) -> Result<[u8; N]> {
    b.get(at..).and_then(|b| b.first_chunk()).copied().ok_or_else(|| bad("truncated ZIP field"))
}

fn u16at(b: &[u8], i: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(word(b, i)?))
}

fn u32at(b: &[u8], i: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(word(b, i)?))
}

fn u64at(b: &[u8], i: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(word(b, i)?))
}

fn range(src: &mut dyn RangeSource, at: u64, n: u64) -> Result<Vec<u8>> {
    if add(at, n)? > src.total_len() {
        return Err(bad("range exceeds archive"));
    }
    let mut b = vec![0; usize::try_from(n).map_err(|_| bad("range too large"))?];
    if n != 0 {
        let mut slice = b.as_mut_slice();
        src.read_range(at, at + n - 1, &mut slice)?;
        if !slice.is_empty() {
            return Err(bad("short range response"));
        }
    }
    Ok(b)
}

fn safe_name(s: &str) -> Result<()> {
    let name = s.strip_suffix('/').unwrap_or(s);
    if name.contains(['\\', ':'])
        || name.chars().any(|c| c.is_control())
        || name.split('/').any(|p| matches!(p, "" | "." | ".."))
    {
        return Err(bad("unsafe ZIP entry path"));
    }
    Ok(())
}

fn encoding(flags: u16, method: u16) -> Result<()> {
    if flags & !(0x800 | 8 | 6) != 0 || !matches!(method, 0 | 8) {
        Err(bad("encrypted or unsupported ZIP entry"))
    } else {
        Ok(())
    }
}

fn extra64(mut extra: &[u8]) -> Result<&[u8]> {
    let mut found = None;
    while !extra.is_empty() {
        let id = u16at(extra, 0)?;
        let n = u16at(extra, 2)? as usize;
        let v = extra.get(4..4 + n).ok_or_else(|| bad("truncated extra field"))?;
        if id == 1 && found.replace(v).is_some() {
            return Err(bad("duplicate ZIP64 extra field"));
        }
        extra = &extra[4 + n..];
    }
    Ok(found.unwrap_or_default())
}

pub fn read_zip64_central_directory(src: &mut dyn RangeSource) -> Result<Vec<Zip64Entry>> {
    let len = src.total_len();
    let start = len.saturating_sub(65558);
    let tail = range(src, start, len - start)?;
    let e = tail
        .windows(4)
        .enumerate()
        .rev()
        .find_map(|(i, w)| {
            (w == b"PK\x05\x06" && u16at(&tail, i + 20).is_ok_and(|n| i + 22 + n as usize == tail.len())).then_some(i)
        })
        .ok_or_else(|| bad("missing end of central directory"))?;
    let end = start + e as u64;
    let rec = &tail[e..];
    if u32at(rec, 4)? != 0 || u16at(rec, 8)? != u16at(rec, 10)? {
        return Err(bad("multi-disk archive"));
    }
    let locator = if end >= 20 {
        if e >= 20 {
            tail[e - 20..e].to_vec()
        } else {
            range(src, end - 20, 20)?
        }
    } else {
        vec![]
    };
    let (at, size, count, upper) = if locator.starts_with(b"PK\x06\x07") {
        let pos = u64at(&locator, 8)?;
        let z = range(src, pos, 56)?;
        if u32at(&locator, 4)? != 0
            || u32at(&locator, 16)? != 1
            || !z.starts_with(b"PK\x06\x06")
            || u64at(&z, 4)? < 44
            || add(add(pos, 12)?, u64at(&z, 4)?)? != end - 20
            || u64at(&z, 16)? != 0
            || u64at(&z, 24)? != u64at(&z, 32)?
        {
            return Err(bad("invalid ZIP64 end records"));
        }
        (u64at(&z, 48)?, u64at(&z, 40)?, u64at(&z, 32)?, pos)
    } else {
        (u32at(rec, 16)? as u64, u32at(rec, 12)? as u64, u16at(rec, 10)? as u64, end)
    };
    if size > MAX_CD || count > size / 46 || add(at, size)? > upper {
        return Err(bad("invalid central directory extent"));
    }
    let cd = range(src, at, size)?;
    let mut h = cd.as_slice();
    let mut out = Vec::new();
    let mut names = HashSet::new();
    for _ in 0..count {
        if !h.starts_with(b"PK\x01\x02") || u16at(h, 34)? != 0 {
            return Err(bad("invalid central directory entry"));
        }
        let method = u16at(h, 10)?;
        encoding(u16at(h, 8)?, method)?;
        let name_end = 46 + u16at(h, 28)? as usize;
        let extra_end = name_end + u16at(h, 30)? as usize;
        let next = extra_end + u16at(h, 32)? as usize;
        let name = std::str::from_utf8(h.get(46..name_end).ok_or_else(|| bad("missing filename"))?)
            .map_err(|_| bad("non-UTF8 filename"))?;
        safe_name(name)?;
        if !names.insert(name) {
            return Err(bad("duplicate filename"));
        }
        let mut extra = extra64(h.get(name_end..extra_end).ok_or_else(|| bad("bad extra field"))?)?;
        let mut wide = |offset| -> Result<u64> {
            let n = u32at(h, offset)?;
            if n != u32::MAX {
                return Ok(n as u64);
            }
            let n = u64at(extra, 0)?;
            extra = &extra[8..];
            Ok(n)
        };
        let uncompressed_size = wide(24)?;
        let compressed_size = wide(20)?;
        let local_header_offset = wide(42)?;
        if add(add(local_header_offset, 30)?, compressed_size)? > at {
            return Err(bad("entry overlaps central directory"));
        }
        out.push(Zip64Entry {
            file_name: name.into(),
            compression_method: method,
            crc32: u32at(h, 16)?,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
        h = h.get(next..).ok_or_else(|| bad("truncated ZIP comment"))?;
    }
    if !h.is_empty() {
        return Err(bad("unexpected trailing central directory bytes"));
    }
    Ok(out)
}

struct DigestWriter<'a> {
    out: &'a mut std::fs::File,
    remaining: u64,
    crc: Crc32,
    sha: Sha256,
}

impl Write for DigestWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.remaining {
            return Err(io::Error::other("expanded entry exceeds declared size"));
        }
        self.out.write_all(buf)?;
        self.sha.update(buf);
        self.crc.update(buf);
        self.remaining -= buf.len() as u64;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

pub fn extract_zip64_entry_verified(
    src: &mut dyn RangeSource,
    e: &Zip64Entry,
    dest_file: &Path,
    expected_sha256: Option<&[u8; 32]>,
    max_bytes: u64,
) -> Result<[u8; 32]> {
    safe_name(&e.file_name)?;
    if e.file_name.ends_with('/')
        || e.uncompressed_size > max_bytes
        || e.compressed_size > max_bytes.saturating_add(max_bytes / 8).saturating_add(65536)
    {
        return Err(bad("entry exceeds extraction budget"));
    }
    let h = range(src, e.local_header_offset, 30)?;
    if !h.starts_with(b"PK\x03\x04") || u16at(&h, 8)? != e.compression_method {
        return Err(bad("invalid local header"));
    }
    encoding(u16at(&h, 6)?, e.compression_method)?;
    let name_at = add(e.local_header_offset, 30)?;
    let name_len = u16at(&h, 26)? as u64;
    let extras = u16at(&h, 28)? as u64;
    let fields = range(src, name_at, name_len + extras)?;
    if &fields[..name_len as usize] != e.file_name.as_bytes() {
        return Err(bad("local filename differs from directory"));
    }
    if u16at(&h, 6)? & 8 == 0 {
        let mut extra = extra64(&fields[name_len as usize..])?;
        for (off, size) in [(22, e.uncompressed_size), (18, e.compressed_size)] {
            let small = u32at(&h, off)?;
            let n = if small == u32::MAX {
                let n = u64at(extra, 0)?;
                extra = &extra[8..];
                n
            } else {
                small as u64
            };
            if n != size {
                return Err(bad("local size differs from directory"));
            }
        }
        if u32at(&h, 14)? != e.crc32 {
            return Err(bad("local CRC differs from directory"));
        }
    }
    let at = add(name_at, name_len + extras)?;
    let end = add(at, e.compressed_size)?;
    if end > src.total_len() {
        return Err(bad("truncated member"));
    }
    let mut temp = TempFile::sibling(dest_file)?;
    let mut out =
        DigestWriter { out: &mut temp.file, remaining: e.uncompressed_size, crc: Crc32::new(), sha: Sha256::new() };
    if e.compression_method == 0 {
        if e.compressed_size != e.uncompressed_size {
            return Err(bad("stored sizes differ"));
        }
        if end > at {
            src.read_range(at, end - 1, &mut out)?
        }
    } else if e.uncompressed_size <= CHUNK && e.compressed_size <= CHUNK {
        let compressed = range(src, at, e.compressed_size)?;
        let mut plain = vec![0; e.uncompressed_size as usize];
        let sizes = makepad_fast_inflate::deflate_decompress(&compressed, &mut plain)
            .map_err(|_| bad("invalid or oversized DEFLATE"))?;
        if sizes != (compressed.len(), plain.len()) {
            return Err(bad("DEFLATE extent mismatch"));
        }
        out.write_all(&plain)?;
    } else {
        stream_inflate(src, at, end, &mut out, e.uncompressed_size)?;
    }
    let sha = out.sha.finalize();
    if out.remaining != 0 || out.crc.sum() != e.crc32 || expected_sha256.is_some_and(|s| *s != sha) {
        return Err(bad("member length, CRC-32 or manifest SHA-256 mismatch"));
    }
    temp.publish(dest_file, false)?;
    Ok(sha)
}

// fast-inflate's slice API is used for small metadata. Large BaseSystem members
// retain one HTTP range, RFC 1951's 32 KiB history window and one pair of code trees.
struct Bits<'a> {
    src: &'a mut dyn RangeSource,
    next: u64,
    end: u64,
    chunk: Vec<u8>,
    pos: usize,
    bits: u32,
    avail: u8,
}

impl Bits<'_> {
    fn take(&mut self, n: u8) -> Result<u32> {
        while self.avail < n {
            if self.pos == self.chunk.len() {
                let size = (self.end - self.next).min(CHUNK);
                if size == 0 {
                    return Err(bad("short DEFLATE stream"));
                }
                self.chunk = range(self.src, self.next, size)?;
                self.next += size;
                self.pos = 0;
            }
            self.bits |= (self.chunk[self.pos] as u32) << self.avail;
            self.pos += 1;
            self.avail += 8;
        }
        let v = self.bits & ((1 << n) - 1);
        self.bits >>= n;
        self.avail -= n;
        Ok(v)
    }
}
struct Codes {
    nodes: Vec<[i16; 2]>,
}

impl Codes {
    fn new(lens: &[u8]) -> Result<Self> {
        let mut count = [0u16; 16];
        for &len in lens {
            if len > 15 {
                return Err(bad("invalid code length"));
            }
            if len != 0 {
                count[len as usize] += 1
            }
        }
        let mut next = [0u16; 16];
        for i in 1..16 {
            next[i] = (next[i - 1] + count[i - 1]) * 2;
            if next[i] as u32 + count[i] as u32 > 1 << i {
                return Err(bad("oversubscribed DEFLATE tree"));
            }
        }
        let mut nodes = vec![[0i16; 2]];
        for (symbol, &len) in lens.iter().enumerate().filter(|(_, l)| **l != 0) {
            let code = next[len as usize];
            next[len as usize] += 1;
            let mut node = 0;
            for shift in (0..len).rev() {
                let bit = ((code >> shift) & 1) as usize;
                if shift == 0 {
                    nodes[node][bit] = -(symbol as i16) - 1;
                    break;
                }
                if nodes[node][bit] == 0 {
                    nodes[node][bit] = nodes.len() as i16;
                    nodes.push([0; 2])
                }
                node = nodes[node][bit] as usize;
            }
        }
        Ok(Self { nodes })
    }
    fn symbol(&self, b: &mut Bits<'_>) -> Result<usize> {
        let mut node = 0;
        loop {
            let idx = self.nodes[node][b.take(1)? as usize];
            if idx < 0 {
                return Ok((-idx - 1) as usize);
            }
            if idx == 0 {
                return Err(bad("unknown DEFLATE code"));
            }
            node = idx as usize
        }
    }
}

fn code_trees(b: &mut Bits<'_>, kind: u32) -> Result<(Codes, Codes)> {
    if kind == 1 {
        let mut lit = [8; 288];
        lit[144..256].fill(9);
        lit[256..280].fill(7);
        return Ok((Codes::new(&lit)?, Codes::new(&[5; 32])?));
    }
    let nl = b.take(5)? as usize + 257;
    let nd = b.take(5)? as usize + 1;
    let nc = b.take(4)? as usize + 4;
    if nl > 286 {
        return Err(bad("invalid literal alphabet"));
    }
    let mut cl = [0; 19];
    for i in [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15].into_iter().take(nc) {
        cl[i] = b.take(3)? as u8
    }
    let table = Codes::new(&cl)?;
    let mut lengths = Vec::new();
    while lengths.len() < nl + nd {
        let (v, count) = match table.symbol(b)? {
            n @ 0..=15 => (n as u8, 1),
            16 => (*lengths.last().ok_or_else(|| bad("missing repeated length"))?, 3 + b.take(2)?),
            17 => (0, 3 + b.take(3)?),
            _ => (0, 11 + b.take(7)?),
        };
        if lengths.len() + count as usize > nl + nd {
            return Err(bad("code length repeat overflow"));
        }
        lengths.resize(lengths.len() + count as usize, v);
    }
    if lengths[256] == 0 {
        return Err(bad("missing DEFLATE end code"));
    }
    Ok((Codes::new(&lengths[..nl])?, Codes::new(&lengths[nl..])?))
}

fn stream_inflate(src: &mut dyn RangeSource, start: u64, end: u64, out: &mut dyn Write, limit: u64) -> Result<()> {
    let mut b = Bits { src, next: start, end, chunk: vec![], pos: 0, bits: 0, avail: 0 };
    let mut history = [0u8; 32768];
    let mut total = 0u64;
    let emit = |v, total: &mut u64, history: &mut [u8; 32768], out: &mut dyn Write| -> Result<()> {
        if *total >= limit {
            return Err(bad("expanded member exceeds declared size"));
        }
        history[(*total % 32768) as usize] = v;
        *total += 1;
        if (*total).is_multiple_of(32768) {
            out.write_all(history)?
        }
        Ok(())
    };
    loop {
        let last = b.take(1)?;
        let kind = b.take(2)?;
        match kind {
            0 => {
                b.take(b.avail % 8)?;
                let len = b.take(16)?;
                if b.take(16)? != len ^ 65535 {
                    return Err(bad("invalid stored block"));
                }
                for _ in 0..len {
                    emit(b.take(8)? as u8, &mut total, &mut history, out)?
                }
            }
            1 | 2 => {
                let (lit, dist) = code_trees(&mut b, kind)?;
                loop {
                    let symbol = lit.symbol(&mut b)?;
                    match symbol {
                        0..=255 => emit(symbol as u8, &mut total, &mut history, out)?,
                        256 => break,
                        257..=285 => {
                            let index = symbol - 257;
                            let len = match index {
                                0..=7 => index + 3,
                                28 => 258,
                                _ => {
                                    let extra = index / 4 - 1;
                                    3 + ((4 + index % 4) << extra) + b.take(extra as u8)? as usize
                                }
                            };
                            let code = dist.symbol(&mut b)?;
                            if code >= 30 {
                                return Err(bad("invalid distance code"));
                            }
                            let back = if code < 4 {
                                code + 1
                            } else {
                                let extra = code / 2 - 1;
                                1 + ((2 + code % 2) << extra) + b.take(extra as u8)? as usize
                            };
                            if back as u64 > total {
                                return Err(bad("invalid DEFLATE history reference"));
                            }
                            for _ in 0..len {
                                let v = history[((total - back as u64) % 32768) as usize];
                                emit(v, &mut total, &mut history, out)?
                            }
                        }
                        _ => return Err(bad("reserved literal code")),
                    }
                }
            }
            _ => return Err(bad("reserved block type")),
        }
        if last != 0 {
            break;
        }
    }
    if b.next != end || b.pos != b.chunk.len() || total != limit {
        return Err(bad("DEFLATE extent mismatch"));
    }
    out.write_all(&history[..(total % 32768) as usize])?;
    Ok(())
}

#[cfg(feature = "ipsw-fetch")]
pub use crate::host::ipsw_http::HttpRangeSource;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::zip_fixture::{archive, LOCAL};
    #[test]
    fn parses_synthetic_zip64_over_4gb_virtual_range_source_and_verifies_crc_sha256() {
        let mut src = archive("BuildManifest.plist", 0);
        let entries = read_zip64_central_directory(&mut src).unwrap();
        assert_eq!(entries.len(), 2);
        let dir = crate::TestDir::new();
        let path = dir.0.join("artifact");
        let plain = b"same-build Recovery fixture";
        let sha = Sha256::digest(plain);
        for e in &entries {
            assert!(e.local_header_offset >= LOCAL);
            assert_eq!(extract_zip64_entry_verified(&mut src, e, &path, Some(&sha), 1024).unwrap(), sha);
            assert_eq!(std::fs::read(&path).unwrap(), plain);
            assert!(extract_zip64_entry_verified(&mut src, e, &path, Some(&[0; 32]), 1024).is_err());
            assert!(extract_zip64_entry_verified(&mut src, e, &path, None, 1).is_err());
        }
        src.parts[0].1[30 + entries[0].file_name.len()] ^= 4;
        assert!(extract_zip64_entry_verified(&mut src, &entries[0], &path, None, 1024).is_err());
        src.parts[0].1[6] = 1;
        assert!(extract_zip64_entry_verified(&mut src, &entries[0], &path, None, 1024).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), plain);
        for (name, flags) in [("../evil", 0), ("/root", 0), ("Firmware/../../p", 0), ("C:\\bad", 0), ("encrypted", 1)] {
            assert!(read_zip64_central_directory(&mut archive(name, flags)).is_err())
        }
    }
    #[test]
    fn bounded_streaming_deflate_checks_size_and_handles_history_wrap() {
        let plain = b"test streaming BaseSystem data across the history window ".repeat(2000);
        for level in [0, 1, 6] {
            let compressed = makepad_fast_inflate::deflate_compress(&plain, level);
            struct Mem(Vec<u8>);
            impl RangeSource for Mem {
                fn total_len(&self) -> u64 {
                    self.0.len() as u64
                }
                fn read_range(&mut self, s: u64, e: u64, out: &mut dyn Write) -> Result<()> {
                    out.write_all(&self.0[s as usize..=e as usize])?;
                    Ok(())
                }
            }
            let n = compressed.len() as u64;
            let mut src = Mem(compressed);
            let mut out = vec![];
            stream_inflate(&mut src, 0, n, &mut out, plain.len() as u64).unwrap();
            assert_eq!(out, plain);
            assert!(stream_inflate(&mut src, 0, n, &mut io::sink(), 10).is_err());
        }
    }
}
