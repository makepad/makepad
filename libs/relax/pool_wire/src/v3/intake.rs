//! [`Intake`]: an archive checked while it arrives, for a receiver that cannot hold it.

use super::read::Block;
use super::*;
use crate::frame::Sha256;

/// Checks an archive fed in pieces of any size. It holds one block, a hash for every block, and the
/// STAMPS and APPS sections. Nothing fed may be used before [`Intake::finish`] returns.
#[derive(Default)]
pub struct Intake {
    trusted: Option<Digest32>,
    head: Vec<u8>,
    header: Option<Header>,
    /// The bytes taken so far.
    at: u64,
    /// The unhashed start of the block at `at`, or of the next stored hash.
    block: Vec<u8>,
    hashes: Vec<u8>,
    /// Stored hashes compared so far.
    compared: usize,
    stamps: Vec<u8>,
    apps: Vec<u8>,
}

/// What a checked archive says it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Received {
    pub header: Header,
    pub stamps: Vec<Stamp>,
    pub apps: Vec<App>,
}

impl Intake {
    /// `trusted`: the root the receiver holds from elsewhere. Without one the archive only proves
    /// that it is intact.
    pub fn new(trusted: Option<Digest32>) -> Self { Self { trusted, ..Self::default() } }

    /// The header, once its bytes are in. Its root is not proven before [`Intake::finish`].
    pub fn header(&self) -> Option<&Header> { self.header.as_ref() }

    pub fn feed(&mut self, mut bytes: &[u8], sha: &impl Sha256) -> Result<(), WireError> {
        while !bytes.is_empty() {
            let Some(header) = self.header else {
                let n = bytes.len().min(HEAD_LEN - self.head.len());
                self.head.put(&bytes[..n])?;
                bytes = &bytes[n..];
                if self.head.len() == HEAD_LEN {
                    let header = Header::decode(&self.head)?;
                    if self.trusted.is_some_and(|t| t != header.root) { return Err(WireError::CorruptBlock); }
                    (self.header, self.at) = (Some(header), HEAD_LEN as u64);
                    // The one block of an archive without sections is empty.
                    if header.hashes_at()? == self.at { self.hashes.put(&sha.sha256(&[]).0)?; }
                }
                continue;
            };
            let hashes_at = header.hashes_at()?;
            // Pieces end where a block or a stored hash does.
            let end = if self.at < hashes_at { header.block(self.at / u64::from(BLOCK))?.end } else {
                let done = (self.at - hashes_at) / Digest32::LEN as u64 * Digest32::LEN as u64;
                if hashes_at + done == header.file_len()? { return Err(WireError::Trailing { at: to_usize(self.at, "archive length")?, left: bytes.len() }); }
                hashes_at + done + Digest32::LEN as u64
            };
            let n = (end - self.at).min(bytes.len() as u64) as usize;
            let piece = &bytes[..n];
            bytes = &bytes[n..];
            if self.at < hashes_at {
                for (section, kept) in [(Section::Stamps, &mut self.stamps), (Section::Apps, &mut self.apps)] {
                    let r = header.range(section);
                    let (from, to) = (r.start.max(self.at), r.end.min(self.at + n as u64));
                    if from < to { kept.put(&piece[(from - self.at) as usize..(to - self.at) as usize])?; }
                }
            }
            self.block.put(piece)?;
            self.at += n as u64;
            if self.at < end { continue; }
            if end <= hashes_at {
                self.hashes.put(&sha.sha256(&self.block).0)?;
            } else {
                if self.hashes[self.compared..self.compared + Digest32::LEN] != self.block[..] { return Err(WireError::CorruptBlock); }
                self.compared += Digest32::LEN;
            }
            self.block.clear();
        }
        Ok(())
    }

    /// The whole archive arrived, every block has the hash the root covers, and the root is the
    /// trusted one.
    pub fn finish(self, sha: &impl Sha256) -> Result<Received, WireError> {
        let Some(header) = self.header else { return Err(WireError::Truncated { at: self.head.len(), need: HEAD_LEN - self.head.len() }) };
        let len = header.file_len()?;
        if self.at < len { return Err(WireError::Truncated { at: to_usize(self.at, "archive length")?, need: to_usize(len - self.at, "archive length")? }); }
        if sha.sha256(&root_input(&self.head, &self.hashes)?) != header.root { return Err(WireError::CorruptBlock); }
        let stamps = self.stamps.chunks_exact(Stamp::LEN).map(|s| Stamp::decode(s, header.arch)).collect::<Result<_, _>>()?;
        let count = header.row(Section::Apps).count;
        let (mut block, mut start, mut apps) = (Block::default(), count * 8, Vec::new());
        for (i, end) in (0..count).zip(self.apps.chunks_exact(8)) {
            let end = checked_range(count * 8, u64::from_le_bytes(core::array::from_fn(|b| end[b])), self.apps.len() as u64, "block range")?;
            if end < start { return Err(WireError::Invalid { field: "block order" }); }
            apps.push(block.app(&header, i, &self.apps[start as usize..end as usize])?);
            start = end;
        }
        Ok(Received { header, stamps, apps })
    }
}
