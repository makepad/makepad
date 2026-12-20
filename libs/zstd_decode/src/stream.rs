//! Incremental frames for pull readers. Only a partial block, the frame's
//! match history and its coding tables survive between reads.
#![forbid(unsafe_code)]

use super::{field_sizes, read_frame_header, xxh64::Checksum, Block, Frame, BLOCK_MAX, MAGIC, SKIPPABLE_MAGIC, SKIPPABLE_MASK};

#[derive(Clone, Copy)]
enum Part { Magic, SkipLength, Skip(usize), Header, Block, Data(Block), Checksum }

/// A decoder for a sequence of Zstandard and skippable frames.
pub struct StreamDecoder {
    part: Part,
    partial: Vec<u8>,
    max_window: usize,
    frame: Option<Frame>,
    size: Option<u64>,
    produced: u64,
    checksum: Option<Checksum>,
    history: Vec<u8>,
    started: bool,
}

impl StreamDecoder {
    /// Reject frames whose declared match window exceeds `max_window` bytes.
    pub fn new(max_window: usize) -> Self {
        Self {
            part: Part::Magic, partial: Vec::new(), max_window, frame: None, size: None,
            produced: 0, checksum: None, history: Vec::new(), started: false,
        }
    }

    /// Returns at most one block (128 KiB). Call again with the unconsumed
    /// suffix until it is empty, then supply another slice or call `finish`.
    pub fn push(&mut self, input: &mut &[u8]) -> Result<&[u8], String> {
        loop {
            let need = match self.part {
                Part::Magic | Part::SkipLength | Part::Checksum => 4,
                Part::Skip(left) => {
                    let n = input.len().min(left);
                    *input = &input[n..];
                    if n < left {
                        self.part = Part::Skip(left - n);
                        return Ok(&[]);
                    }
                    self.part = Part::Magic;
                    continue;
                }
                Part::Header => match self.partial.first() {
                    None => 1,
                    Some(&descriptor) => {
                        let (wd, did, size) = field_sizes(descriptor);
                        1 + wd + did + size
                    }
                },
                Part::Block => 3,
                Part::Data(block) => block.encoded_len(),
            };
            let n = input.len().min(need - self.partial.len());
            self.partial.extend_from_slice(&input[..n]);
            *input = &input[n..];
            if self.partial.len() < need { return Ok(&[]); }
            let bytes = &self.partial;
            self.part = match self.part {
                Part::Magic => {
                    self.started = true;
                    match u32::from_le_bytes(bytes[..].try_into().unwrap()) {
                        MAGIC => Part::Header,
                        magic if magic & SKIPPABLE_MASK == SKIPPABLE_MAGIC => Part::SkipLength,
                        _ => return Err("unknown frame magic".into()),
                    }
                }
                Part::SkipLength => Part::Skip(u32::from_le_bytes(bytes[..].try_into().unwrap()) as usize),
                Part::Skip(_) => unreachable!(),
                Part::Header => {
                    if need == 1 { continue; }
                    let (header, _) = read_frame_header(bytes)?;
                    if header.window_size > self.max_window as u64 { return Err("oversized frame window".into()); }
                    self.frame = Some(Frame::new(header, 0));
                    self.size = header.content_size;
                    self.produced = 0;
                    self.checksum = header.has_checksum.then(|| Checksum::new(0));
                    self.history.clear();
                    Part::Block
                }
                Part::Block => Part::Data(Block::parse(bytes)?),
                Part::Data(block) => {
                    let f = self.frame.as_mut().unwrap();
                    let window = f.window as usize;
                    // Compact only after another window's worth of output.
                    if self.history.len() > window.saturating_mul(2) {
                        self.history.drain(..self.history.len() - window);
                    }
                    let start = self.history.len();
                    block.decode(f, bytes, start.saturating_add(BLOCK_MAX), &mut self.history)?;
                    let chunk = &self.history[start..];
                    self.produced = self.produced.checked_add(chunk.len() as u64).ok_or("frame size overflow")?;
                    if self.size.is_some_and(|size| self.produced > size || block.last && self.produced != size) {
                        return Err("frame content size mismatch".into());
                    }
                    if let Some(hash) = &mut self.checksum { hash.update(chunk); }
                    self.part = if !block.last { Part::Block } else if self.checksum.is_some() { Part::Checksum } else { Part::Magic };
                    self.partial.clear();
                    return Ok(chunk);
                }
                Part::Checksum => {
                    let stored = u32::from_le_bytes(bytes[..].try_into().unwrap());
                    if self.checksum.take().unwrap().finish() as u32 != stored { return Err("content checksum mismatch".into()); }
                    Part::Magic
                }
            };
            self.partial.clear();
        }
    }

    /// Checks the stream ended exactly on a frame boundary.
    pub fn finish(&self) -> Result<(), String> {
        if self.started && matches!(self.part, Part::Magic) && self.partial.is_empty() { Ok(()) }
        else { Err("incomplete Zstandard stream".into()) }
    }
}
