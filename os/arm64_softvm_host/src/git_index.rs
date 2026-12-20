//! The `.git/index` the guest sees: the host's index, validated and cut down
//! to what holds no host path (Plan §3.4).
//!
//! The index is parsed whole and bounded ([`INDEX_MAX`]): the `DIRC` header
//! (versions 2, 3 and 4), every entry (v2/v3 NUL padding, v4 prefix
//! compression), the extensions and the trailing checksum (SHA-1, or SHA-256
//! in a SHA-256 repository; all zeros when git skipped it). Of the
//! extensions only the cache tree (`TREE`), resolve-undo (`REUC`), the split
//! index link (`link`) and the sparse marker (`sdir`) stay: the untracked
//! cache (`UNTR`, which names the host worktree), the fsmonitor token
//! (`FSMN`), the entry offsets (`EOIE`, `IEOT`) and any other optional one
//! go, and a required one not known here refuses the whole file. The result
//! gets a fresh checksum. Anything that does not parse is not projected.
use makepad_os_core::ota::Sha256;

/// The largest index (or shared index) read.
pub(crate) const INDEX_MAX: u64 = 32 << 20;

/// SHA-1 (FIPS 180-4): the checksum of a SHA-1 repository's index.
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let full = data.len() / 64 * 64;
    let mut tail = data[full..].to_vec();
    tail.push(0x80);
    tail.resize((tail.len() + 8).div_ceil(64) * 64 - 8, 0);
    tail.extend_from_slice(&(data.len() as u64).wrapping_mul(8).to_be_bytes());
    for block in data[..full].chunks_exact(64).chain(tail.chunks_exact(64)) {
        let mut w = [0u32; 80];
        for (word, bytes) in w.iter_mut().zip(block.chunks_exact(4)) {
            *word = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.into_iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => ((b & c) | (!b & d), 0x5A82_7999),
                1 => (b ^ c ^ d, 0x6ED9_EBA1),
                2 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 20];
    for (bytes, word) in out.chunks_exact_mut(4).zip(h) {
        bytes.copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// The repository's hash of `data`: SHA-256 for a 32-byte hash, else SHA-1.
fn digest(data: &[u8], hash_len: usize) -> Vec<u8> {
    if hash_len == 32 {
        Sha256::digest(data).to_vec()
    } else {
        sha1(data).to_vec()
    }
}

/// Lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A sanitized index.
pub(crate) struct Sanitized {
    /// The file, sealed with a fresh checksum.
    pub bytes: Vec<u8>,
    /// Where in `bytes` the `link` extension's shared index id sits.
    pub link: Option<usize>,
}

impl Sanitized {
    /// The index's own id: its trailing checksum.
    pub(crate) fn id(&self, hash_len: usize) -> &[u8] {
        &self.bytes[self.bytes.len() - hash_len..]
    }

    /// The shared index the `link` extension names, unless it names none.
    pub(crate) fn shared(&self, hash_len: usize) -> Option<&[u8]> {
        let id = &self.bytes[self.link?..self.link? + hash_len];
        id.iter().any(|&b| b != 0).then_some(id)
    }

    /// Points the `link` extension at `id` and seals the file again.
    pub(crate) fn relink(&mut self, id: &[u8]) {
        let (Some(at), hash_len) = (self.link, id.len()) else { return };
        self.bytes[at..at + hash_len].copy_from_slice(id);
        let body = self.bytes.len() - hash_len;
        let sum = digest(&self.bytes[..body], hash_len);
        self.bytes[body..].copy_from_slice(&sum);
    }
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

/// Git's offset varint (v4 name prefixes): the value and its byte count.
fn varint(data: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0usize;
    for (i, &byte) in data.iter().enumerate() {
        if i > 0 {
            value = value.checked_add(1)?.checked_mul(128)?;
        }
        value |= usize::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

/// Parses `data` as an index of a repository whose hashes are `hash_len`
/// bytes and returns it sanitized (module docs), or `None` when it is not a
/// valid index.
pub(crate) fn sanitize(data: &[u8], hash_len: usize) -> Option<Sanitized> {
    let (body, sum) = data.split_at(data.len().checked_sub(hash_len)?);
    if sum.iter().any(|&b| b != 0) && digest(body, hash_len) != sum {
        return None;
    }
    if body.get(..4)? != b"DIRC" {
        return None;
    }
    let version = be32(body, 4)?;
    if !(2..=4).contains(&version) {
        return None;
    }
    let mut at = 12;
    let mut prev_name = 0usize;
    // A split index's replacement entries keep their path in the shared
    // index: an empty name is valid with a `link` only.
    let mut unnamed = false;
    for _ in 0..be32(body, 8)? {
        let flags_at = at + 40 + hash_len;
        let flags = u16::from_be_bytes(body.get(flags_at..flags_at + 2)?.try_into().ok()?);
        let extended = flags & 0x4000 != 0;
        if extended && version < 3 {
            return None;
        }
        let mut name_at = flags_at + 2 + if extended { 2 } else { 0 };
        let name_len = if version == 4 {
            let (strip, n) = varint(body.get(name_at..)?)?;
            name_at += n;
            let suffix = body.get(name_at..)?.iter().position(|&b| b == 0)?;
            at = name_at + suffix + 1;
            prev_name.checked_sub(strip)? + suffix
        } else {
            let len = body.get(name_at..)?.iter().position(|&b| b == 0)?;
            let end = at + ((name_at - at + len + 8) & !7);
            if body.get(name_at + len..end)?.iter().any(|&b| b != 0) {
                return None;
            }
            at = end;
            len
        };
        if usize::from(flags & 0xfff) != name_len.min(0xfff) {
            return None;
        }
        unnamed |= name_len == 0;
        prev_name = name_len;
    }
    let mut out = body[..at].to_vec();
    let mut link = None;
    while at < body.len() {
        let end = (at + 8).checked_add(be32(body, at + 4)? as usize)?;
        let ext = body.get(at..end)?;
        match &ext[..4] {
            b"TREE" | b"REUC" | b"sdir" => out.extend_from_slice(ext),
            b"link" if ext.len() >= 8 + hash_len => {
                link = Some(out.len() + 8);
                out.extend_from_slice(ext);
            }
            // Optional extensions (an upper-case first letter) may go.
            sig if sig[0].is_ascii_uppercase() => {}
            _ => return None,
        }
        at = end;
    }
    if unnamed && link.is_none() {
        return None;
    }
    let sum = digest(&out, hash_len);
    out.extend_from_slice(&sum);
    Some(Sanitized { bytes: out, link })
}
