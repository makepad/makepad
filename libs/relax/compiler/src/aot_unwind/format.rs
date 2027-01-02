#![forbid(unsafe_code)]

//! MKPUNW01, little endian. Header: magic, version and architecture bytes,
//! u32 shape count, u32 function count. Then u32 cumulative shape ends, shape
//! bytes (kind, registers in spill order), and the function index.
//!
//! Both indexes restart every 16 entries. Each restart after the implicit (0,0)
//! stores the previous range end and byte offset into the stream as two u32s.
//! Binary search followed by one bounded scan works even for huge LSDAs.
//!
//! Function: gap from previous end, length, fixed-width shape ID, FP distance
//! in 16-byte units with two low presence bits, optional staged-call array
//! and optional byte-length-prefixed LSDA. LSDA: count, then indexed sites
//! (gap, length with two low action bits, ZigZag pad delta unless nounwind).
//! Pad deltas reset at each restart. All variable integers are canonical ULEB128.

use core::ops::Range;

pub(super) const MAGIC: &[u8] = b"MKPUNW01";
pub(super) const VERSION: u8 = 1;
pub(super) const BLOCK: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Arch {
    Arm64Darwin = 1,
    X64SysV = 2,
    Arm64SysV = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FrameKind {
    StandardFp,
    FramelessLeaf,
    // A private call enters a distinct function. Its prologue is independent.
    OutlinedCold { frameless: bool },
}

impl FrameKind {
    pub(crate) fn frameless(self) -> bool {
        matches!(self, Self::FramelessLeaf | Self::OutlinedCold { frameless: true })
    }
}

/// Landing offsets are relative to the owning function, including for cold parts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Cleanup(u32),
    Catch(u32),
    CatchAll(u32),
    Nounwind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CallSite {
    pub call_off: u32,
    pub call_len: u32,
    pub action: Action,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameUnwindInfo<'a> {
    pub fn_start_off: u32,
    pub fn_len: u32,
    /// FP minus the body SP. Staged arguments are gone on entry to a pad.
    pub fp_offset: u32,
    pub staged_bytes: u32,
    pub kind: FrameKind,
    /// Bit numbers index RegState's two banks. FP and LR have their own record.
    pub saved_gpr_mask: u16,
    pub saved_fpr_mask: u16,
    /// Slot k is [FP - 8*(k+1)]. 0..9 select GPRs, 10..17 select FPRs.
    pub saved: &'a [u8],
    pub site: Option<CallSite>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnwindError {
    Header,
    Truncated,
    Overflow,
    Index,
    Shape,
    Range,
    CallSiteError,
    Trailer,
}

use UnwindError::*;

type Result<T> = core::result::Result<T, UnwindError>;

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (a, b) = input.split_at_checked(n).ok_or(Truncated)?;
    *input = b;
    Ok(a)
}

fn byte(input: &mut &[u8]) -> Result<u8> {
    Ok(take(input, 1)?[0])
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn read_word(input: &mut &[u8]) -> Result<u32> {
    Ok(word(take(input, 4)?))
}

// A packed call length or signed pad displacement can need more than 32 bits.
fn packed(input: &mut &[u8]) -> Result<u64> {
    let mut value = 0;
    for shift in (0..35).step_by(7) {
        let b = byte(input)?;
        value |= u64::from(b & 127) << shift;
        if b < 128 {
            if shift != 0 && b == 0 { return Err(Index); }
            return Ok(value);
        }
    }
    Err(Overflow)
}

fn leb(input: &mut &[u8]) -> Result<u32> {
    u32::try_from(packed(input)?).map_err(|_| Overflow)
}

pub(super) fn id_width(shapes: usize) -> usize {
    match shapes {
        0..=256 => 1,
        257..=65536 => 2,
        _ => 4,
    }
}

fn pairs<'a>(input: &mut &'a [u8], count: usize) -> Result<&'a [[u8; 8]]> {
    Ok(take(input, count.checked_mul(8).ok_or(Overflow)?)?.as_chunks::<8>().0)
}

/// With no PC, verify every restart of `blocks` against a sequential pass from its first
/// one, and the restart after it. Lookup then follows just one restart and never needs to
/// scan the whole function's sites.
fn scan<'a, T>(
    mut data: &'a [u8], count: usize, pc: Option<u32>, blocks: Range<usize>,
    mut read: impl FnMut(&mut &'a [u8], u32, bool) -> Result<(u32, T)>,
) -> Result<Option<T>> {
    let restarts = pairs(&mut data, count.saturating_sub(1) / BLOCK)?;
    let len = data.len();
    let mut end = 0;
    let mut first = 0;
    let block = pc.map_or(blocks.start, |pc| restarts.partition_point(|r| word(r) <= pc));
    if block > 0 {
        let r = restarts.get(block - 1).ok_or(Index)?;
        end = word(r);
        take(&mut data, word(&r[4..]) as usize)?;
        first = block * BLOCK;
    }
    for i in first..count {
        let restart = i % BLOCK == 0;
        if restart && i != 0 {
            if pc.is_some() && i != first { break; }
            let r = &restarts[i / BLOCK - 1];
            if word(r) != end || word(&r[4..]) as usize != len - data.len() { return Err(Index); }
            if pc.is_none() && i / BLOCK == blocks.end { return Ok(None); }
        }
        let start = end.checked_add(leb(&mut data)?).ok_or(Overflow)?;
        if pc.is_some_and(|p| p < start) { break; }
        let (size, item) = read(&mut data, start, restart)?;
        if size == 0 { return Err(Range); }
        end = start.checked_add(size).ok_or(Overflow)?;
        if pc.is_some_and(|p| p < end) { return Ok(Some(item)); }
    }
    if pc.is_none() && !data.is_empty() { return Err(Index); }
    Ok(None)
}

fn sites(mut bytes: &[u8], arch: Arch, len: u32, pc: Option<u32>) -> Result<Option<CallSite>> {
    let count = leb(&mut bytes)?;
    if count == 0 { return Err(CallSiteError); }
    let mut pad = 0i64;
    scan(bytes, count as usize, pc, 0..usize::MAX, |data, call_off, restart| {
        if restart { pad = 0; }
        let tag = packed(data)?;
        let call_len = u32::try_from(tag >> 2).map_err(|_| Overflow)?;
        if call_off.checked_add(call_len).ok_or(Overflow)? > len { return Err(CallSiteError); }
        let action = if tag & 3 == 3 {
            Action::Nounwind
        } else {
            let delta = packed(data)? as i64;
            pad += (delta >> 1) ^ -(delta & 1);
            if !(0..i64::from(len)).contains(&pad) || (arch != Arch::X64SysV && pad % 4 != 0) {
                return Err(CallSiteError);
            }
            match tag & 3 {
                0 => Action::Cleanup(pad as u32),
                1 => Action::Catch(pad as u32),
                _ => Action::CatchAll(pad as u32),
            }
        };
        Ok((call_len, CallSite { call_off, call_len, action }))
    })
}

#[derive(Clone, Copy)]
pub struct UnwindTable<'a> {
    arch: Arch,
    shape_ends: &'a [[u8; 4]],
    shapes: &'a [u8],
    count: usize,
    functions: &'a [u8],
}

impl<'a> UnwindTable<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        let table = Self::shaped(bytes)?;
        table.check(0..table.count.div_ceil(BLOCK))?;
        Ok(table)
    }

    /// The table with its shapes checked and its functions not yet (`check`).
    pub fn shaped(bytes: &'a [u8]) -> Result<Self> {
        let table = Self::linked(bytes)?;
        for id in 0..table.shape_ends.len() { table.shape(id)?; }
        Ok(table)
    }

    /// Checks the functions of `blocks` (`BLOCK` functions each), a range that is empty only for
    /// a table of none. A table is valid when all its blocks are checked, in any split: each
    /// range ends where the next one's restart says that it starts.
    pub fn check(&self, blocks: Range<usize>) -> Result<()> { self.find(None, blocks).map(|_| ()) }

    /// The table of the running image, which its linker has already parsed in full: reads the
    /// header alone, so that a panic does not scan every function.
    pub fn linked(mut bytes: &'a [u8]) -> Result<Self> {
        if take(&mut bytes, MAGIC.len())? != MAGIC || byte(&mut bytes)? != VERSION {
            return Err(Header);
        }
        let arch = match byte(&mut bytes)? {
            1 => Arch::Arm64Darwin,
            2 => Arch::X64SysV,
            3 => Arch::Arm64SysV,
            _ => return Err(Header),
        };
        let n = read_word(&mut bytes)? as usize;
        let count = read_word(&mut bytes)? as usize;
        if n > count { return Err(Shape); }
        let shape_ends = take(&mut bytes, n.checked_mul(4).ok_or(Overflow)?)?.as_chunks::<4>().0;
        let shapes = take(&mut bytes, shape_ends.last().map_or(0, |v| word(v) as usize))?;
        Ok(Self { arch, shape_ends, shapes, count, functions: bytes })
    }

    pub fn arch(&self) -> Arch { self.arch }

    /// The caller subtracts one from a return address, never from a fault PC.
    pub fn lookup(&self, rel_pc: u32) -> Option<FrameUnwindInfo<'a>> {
        self.find(Some(rel_pc), 0..0).ok().flatten()
    }

    fn shape(&self, id: usize) -> Result<(FrameKind, &'a [u8], u16, u16)> {
        let end = word(self.shape_ends.get(id).ok_or(Shape)?) as usize;
        let start = if id == 0 { 0 } else { word(&self.shape_ends[id - 1]) as usize };
        let (&kind, saved) = self.shapes.get(start..end).and_then(|s| s.split_first()).ok_or(Shape)?;
        let kind = match kind {
            0 => FrameKind::StandardFp,
            1 => FrameKind::FramelessLeaf,
            2 => FrameKind::OutlinedCold { frameless: false },
            3 => FrameKind::OutlinedCold { frameless: true },
            _ => return Err(Shape),
        };
        if kind.frameless() && !saved.is_empty() { return Err(Shape); }
        let limit = if self.arch == Arch::X64SysV { 5 } else { 18 };
        let mut mask = 0u32;
        for &slot in saved {
            if slot >= limit || mask & (1 << slot) != 0 { return Err(Shape); }
            mask |= 1 << slot;
        }
        Ok((kind, saved, (mask & 1023) as u16, (mask >> 10) as u16))
    }

    fn find(&self, pc: Option<u32>, blocks: Range<usize>) -> Result<Option<FrameUnwindInfo<'a>>> {
        let width = id_width(self.shape_ends.len());
        scan(self.functions, self.count, pc, blocks, |data, start, _| {
            let len = leb(data)?;
            if self.arch != Arch::X64SysV && (start | len) & 3 != 0 { return Err(Range); }
            let id = match width {
                1 => byte(data)? as usize,
                2 => u16::from_le_bytes([byte(data)?, byte(data)?]) as usize,
                _ => read_word(data)? as usize,
            };
            let flags = leb(data)?;
            let fp_offset = (flags >> 2).checked_mul(16).ok_or(Overflow)?;
            let staged = if flags & 2 != 0 {
                let n = leb(data)?;
                if n == 0 || self.arch != Arch::X64SysV { return Err(CallSiteError); }
                pairs(data, n as usize)?
            } else { &[][..] };
            let lsda = if flags & 1 != 0 {
                let size = leb(data)?;
                Some(take(data, size as usize)?)
            } else { None };
            let off = pc.map(|p| p - start);
            if off.is_some_and(|p| p >= len) { return Ok((len, None)); }
            let (kind, saved, saved_gpr_mask, saved_fpr_mask) = self.shape(id)?;
            if (kind.frameless() && flags != 0) || fp_offset < saved.len() as u32 * 8 {
                return Err(Shape);
            }
            let mut staged_bytes = 0;
            if let Some(p) = off {
                if let Ok(i) = staged.binary_search_by_key(&(p + 1), |r| word(r)) {
                    staged_bytes = word(&staged[i][4..]);
                }
            } else {
                let mut last = 0;
                for pair in staged {
                    let ret = word(pair);
                    let size = word(&pair[4..]);
                    if ret <= last || ret > len || size == 0 || size % 16 != 0 { return Err(CallSiteError); }
                    last = ret;
                }
            }
            let site = match lsda {
                Some(bytes) => sites(bytes, self.arch, len, off)?,
                None => None,
            };
            Ok((len, Some(FrameUnwindInfo {
                fn_start_off: start, fn_len: len, fp_offset, staged_bytes, kind,
                saved_gpr_mask, saved_fpr_mask, saved, site,
            })))
        }).map(Option::flatten)
    }
}
