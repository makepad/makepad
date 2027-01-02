#![forbid(unsafe_code)]

use super::format::{id_width, BLOCK, MAGIC, VERSION};
use super::{Action, Arch, CallSite, FrameKind, UnwindError, UnwindTable};
use relax_backend::rir;
use std::collections::BTreeMap;
use UnwindError::*;

/// Link-time input. Saved registers and staged calls use rir::UnwindInfo's
/// numbering and order. The linker can add catch and ABI boundaries to sites.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Function {
    pub fn_start_off: u32,
    pub fn_len: u32,
    pub fp_offset: u32,
    pub kind: FrameKind,
    pub saved: Vec<u32>,
    pub staged: Vec<(u32, u32)>,
    pub sites: Vec<CallSite>,
}

impl Function {
    /// Ordinary native emitters only. Naked assembly needs its own frame rules.
    /// A zero-sized body can still push a frame record, so check the prologue.
    /// Joined bodies retain no separate host text length. As in the JIT, the
    /// host owns the gap up to the part, including pool and alignment bytes.
    pub fn from_compiled(arch: Arch, start: u32, body: &rir::Compiled) -> Result<Vec<Self>, UnwindError> {
        let split = rir::split_unwind_info(&body.code);
        if body.text_len as usize > split.code_len || body.code.len() % 4 != 0 { return Err(Trailer); }
        let host = split.host.ok_or(Trailer)?;
        let x64 = arch == Arch::X64SysV;
        let pushed = if x64 { host.saved.len() as u32 * 8 } else { 0 };
        if body.frame_size.checked_add(pushed) != Some(host.sp_off) { return Err(Trailer); }
        let mut functions = Vec::new();
        let mut add = |off: u32, end: u32, info: rir::UnwindInfo| {
            let code = body.code.get(off as usize..end as usize).ok_or(Trailer)?;
            if code.is_empty() { return Err(Trailer); }
            let prologue: &[u8] = if x64 {
                &[0x55, 0x48, 0x89, 0xe5] // push rbp; mov rbp,rsp
            } else {
                &[0xfd, 0x7b, 0xbf, 0xa9, 0xfd, 0x03, 0x00, 0x91] // stp fp,lr,[sp,#-16]!; mov fp,sp
            };
            // (a frame may be made late, on the way into the blocks that call: arm64/late.rs, x64/late.rs)
            let frameless = if x64 { !code.windows(4).any(|w| w == prologue) } else { !code.chunks_exact(4).any(|w| w == &prologue[..4]) };
            if frameless {
                // (malformed, all of them: the emitters give a body without a frame an empty trailer)
                // bl or blr: a call needs a frame, whether or not it has a pad
                let calls = !x64 && code.chunks_exact(4).any(|w| {
                    let op = u32::from_le_bytes(w.try_into().unwrap());
                    op & 0xfc00_0000 == 0x9400_0000 || op & 0xffff_fc1f == 0xd63f_0000
                });
                if calls || info.sp_off != 0 || !info.saved.is_empty() || !info.pads.is_empty() || !info.staged.is_empty() { return Err(Trailer); }
            }
            let kind = if off != 0 {
                FrameKind::OutlinedCold { frameless }
            } else if frameless {
                FrameKind::FramelessLeaf
            } else {
                FrameKind::StandardFp
            };
            let mut sites = Vec::with_capacity(info.pads.len());
            for &(ret, stub) in &info.pads {
                // x64 instruction lengths aren't in the trailer. The final byte
                // is the exact discriminator used by the JIT for every call form.
                let call_len = if x64 { 1 } else { 4 };
                let call_off = ret.checked_sub(call_len).ok_or(CallSiteError)?;
                sites.push(CallSite { call_off, call_len, action: Action::Cleanup(stub) });
            }
            functions.push(Self {
                fn_start_off: start.checked_add(off).ok_or(Overflow)?,
                fn_len: end - off, kind, fp_offset: info.sp_off,
                saved: info.saved.into_vec(), staged: info.staged.into_vec(), sites,
            });
            Ok(())
        };
        add(0, split.part.as_ref().map_or(body.text_len, |p| p.0), host)?;
        if let Some((off, part)) = split.part { add(off, body.text_len, part)?; }
        Ok(functions)
    }
}

fn narrow(n: usize) -> Result<u32, UnwindError> {
    u32::try_from(n).map_err(|_| Overflow)
}

fn leb(out: &mut Vec<u8>, mut x: u64) {
    while x >= 128 {
        out.push(x as u8 | 128);
        x >>= 7;
    }
    out.push(x as u8);
}

fn index<T>(
    out: &mut Vec<u8>, items: &[T], range: impl Fn(&T) -> (u32, u32),
    mut write: impl FnMut(&mut Vec<u8>, &T, bool) -> Result<(), UnwindError>,
) -> Result<(), UnwindError> {
    let mut restart = out.len();
    let extra = (items.len().saturating_sub(1) / BLOCK).checked_mul(8).ok_or(Overflow)?;
    let base = restart.checked_add(extra).ok_or(Overflow)?;
    out.resize(base, 0);
    let mut end = 0u32;
    for (i, item) in items.iter().enumerate() {
        let (start, len) = range(item);
        let reset = i % BLOCK == 0;
        if reset && i > 0 {
            let pos = narrow(out.len() - base)?;
            out[restart..restart + 4].copy_from_slice(&end.to_le_bytes());
            out[restart + 4..restart + 8].copy_from_slice(&pos.to_le_bytes());
            restart += 8;
        }
        leb(out, start.checked_sub(end).ok_or(Range)? as u64);
        end = start.checked_add(len).ok_or(Overflow)?;
        write(out, item, reset)?;
    }
    Ok(())
}

fn write_sites(out: &mut Vec<u8>, sites: &[CallSite]) -> Result<(), UnwindError> {
    leb(out, narrow(sites.len())? as u64);
    let mut prev = 0;
    index(out, sites, |s| (s.call_off, s.call_len), |out, s, reset| {
        if reset { prev = 0; }
        let (tag, pad) = match s.action {
            Action::Cleanup(p) => (0, Some(p)),
            Action::Catch(p) => (1, Some(p)),
            Action::CatchAll(p) => (2, Some(p)),
            Action::Nounwind => (3, None),
        };
        leb(out, (u64::from(s.call_len) << 2) | tag);
        if let Some(p) = pad {
            let delta = i64::from(p) - prev;
            leb(out, ((delta << 1) ^ (delta >> 63)) as u64);
            prev = i64::from(p);
        }
        Ok(())
    })
}

/// Intern by ordered spill list. A mask alone loses slot order, for instance
/// when the emitter appends a domain register after allocation.
pub fn encode(arch: Arch, mut functions: Vec<Function>) -> Result<Vec<u8>, UnwindError> {
    functions.sort_unstable_by_key(|f| f.fn_start_off);
    for f in &mut functions {
        f.sites.sort_unstable_by_key(|s| s.call_off);
        f.staged.sort_unstable();
    }
    let mut ids = BTreeMap::new();
    for f in &functions {
        ids.insert((f.kind, f.saved.as_slice()), 0u32);
    }
    let mut out = MAGIC.to_vec();
    out.extend([VERSION, arch as u8]);
    out.extend(narrow(ids.len())?.to_le_bytes());
    out.extend(narrow(functions.len())?.to_le_bytes());
    let mut shapes = Vec::new();
    for (i, (&(kind, saved), id)) in ids.iter_mut().enumerate() {
        *id = narrow(i)?;
        shapes.push(match kind {
            FrameKind::StandardFp => 0,
            FrameKind::FramelessLeaf => 1,
            FrameKind::OutlinedCold { frameless: false } => 2,
            FrameKind::OutlinedCold { frameless: true } => 3,
        });
        for &r in saved {
            shapes.push(match (arch, r) {
                (Arch::X64SysV, 3) => 0,
                (Arch::X64SysV, 12..=15) => (r - 11) as u8,
                (Arch::X64SysV, _) => return Err(Shape),
                (_, 19..=28) => (r - 19) as u8,
                (_, 0x108..=0x10f) => (r - 0x108 + 10) as u8,
                _ => return Err(Shape),
            });
        }
        out.extend(narrow(shapes.len())?.to_le_bytes());
    }
    out.extend(shapes);
    let width = id_width(ids.len());
    let mut lsda = Vec::new();
    index(&mut out, &functions, |f| (f.fn_start_off, f.fn_len), |out, f, _| {
        if f.fp_offset % 16 != 0 { return Err(Shape); }
        leb(out, f.fn_len as u64);
        let id = ids[&(f.kind, f.saved.as_slice())];
        out.extend_from_slice(&id.to_le_bytes()[..width]);
        let flags = u32::from(!f.sites.is_empty()) | (u32::from(!f.staged.is_empty()) << 1);
        leb(out, ((f.fp_offset >> 2) | flags) as u64);
        if !f.staged.is_empty() {
            leb(out, narrow(f.staged.len())? as u64);
            for &(ret, size) in &f.staged {
                out.extend(ret.to_le_bytes());
                out.extend(size.to_le_bytes());
            }
        }
        if !f.sites.is_empty() {
            lsda.clear();
            write_sites(&mut lsda, &f.sites)?;
            leb(out, narrow(lsda.len())? as u64);
            out.extend_from_slice(&lsda);
        }
        Ok(())
    })?;
    // One source of truth for the producer's and the loader's invariants.
    UnwindTable::parse(&out)?;
    Ok(out)
}
