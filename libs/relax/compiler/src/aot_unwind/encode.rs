#![forbid(unsafe_code)]

use super::format::{id_width, BLOCK, MAGIC, VERSION};
use super::{Action, Arch, CallSite, FrameKind, UnwindError, UnwindTable};
use relax_backend::rir;
use std::collections::{BTreeMap, BTreeSet};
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
    /// Puts the call sites and the staged calls in table order.
    pub(crate) fn sort_rows(&mut self) {
        self.sites.sort_unstable_by_key(|s| s.call_off);
        self.staged.sort_unstable();
    }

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

/// Writes `items`' restarts, then their rows. `end`: where the item before the first one ends.
fn index<T>(
    out: &mut Vec<u8>, items: &[T], mut end: u32, range: impl Fn(&T) -> (u32, u32),
    mut write: impl FnMut(&mut Vec<u8>, &T, bool) -> Result<(), UnwindError>,
) -> Result<(), UnwindError> {
    let mut restart = out.len();
    let extra = (items.len().saturating_sub(1) / BLOCK).checked_mul(8).ok_or(Overflow)?;
    let base = restart.checked_add(extra).ok_or(Overflow)?;
    out.resize(base, 0);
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
    index(out, sites, 0, |s| (s.call_off, s.call_len), |out, s, reset| {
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

/// `f` of each run of `per` items, in order, each run on a worker of its own.
fn runs<T: Sync, R: Send>(items: &[T], per: usize, f: impl Fn(usize, &[T]) -> R + Sync) -> Vec<R> {
    if items.len() <= per { return vec![f(0, items)]; }
    let f = &f;
    crate::pool::scope(|scope| {
        let jobs: Vec<_> = items.chunks(per).enumerate().map(|(k, run)| scope.spawn(move || f(k * per, run))).collect();
        jobs.into_iter().map(|job| job.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
    })
}

pub fn encode(arch: Arch, mut functions: Vec<Function>) -> Result<Vec<u8>, UnwindError> {
    functions.sort_unstable_by_key(|f| f.fn_start_off);
    for f in &mut functions { f.sort_rows(); }
    let placed: Vec<_> = functions.iter().map(|f| (f.fn_start_off, f)).collect();
    encode_placed(arch, &placed, 1)
}

/// The table of functions in the order of their places, each with its place (its own
/// `fn_start_off` is not read) and its rows sorted (`Function::sort_rows`). Its bytes do not
/// depend on `workers`.
///
/// Intern by ordered spill list. A mask alone loses slot order, for instance
/// when the emitter appends a domain register after allocation.
pub(crate) fn encode_placed(arch: Arch, functions: &[(u32, &Function)], workers: usize) -> Result<Vec<u8>, UnwindError> {
    // (a run starts at a restart, so that only its offset depends on the runs before it)
    let per = functions.len().div_ceil(workers.max(1)).next_multiple_of(BLOCK).max(BLOCK);
    let mut ids = BTreeMap::new();
    for shapes in runs(functions, per, |_, run| run.iter().map(|(_, f)| (f.kind, f.saved.as_slice())).collect::<BTreeSet<_>>()) {
        ids.extend(shapes.into_iter().map(|shape| (shape, 0u32)));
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
    let rows = |first: usize, run: &[(u32, &Function)]| {
        let end = match first.checked_sub(1).map(|i| functions[i]) {
            Some((at, f)) => at.checked_add(f.fn_len).ok_or(Overflow)?,
            None => 0,
        };
        let mut out = Vec::with_capacity(run.len() * 16);
        let mut lsda = Vec::new();
        index(&mut out, run, end, |&(at, f)| (at, f.fn_len), |out, &(_, f), _| {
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
        Ok((end, run.len().saturating_sub(1) / BLOCK * 8, out))
    };
    let parts = runs(functions, per, rows).into_iter().collect::<Result<Vec<_>, UnwindError>>()?;
    out.reserve_exact(parts.iter().map(|p| p.2.len() + 8).sum());
    // Every restart of the table, then every row: a run's first block has its restart from here.
    let mut at = 0;
    for (k, (end, restarts, bytes)) in parts.iter().enumerate() {
        if k > 0 {
            out.extend(end.to_le_bytes());
            out.extend(narrow(at)?.to_le_bytes());
        }
        for r in bytes[..*restarts].as_chunks::<8>().0 {
            let pos = u32::from_le_bytes([r[4], r[5], r[6], r[7]]);
            out.extend_from_slice(&r[..4]);
            out.extend(narrow(at + pos as usize)?.to_le_bytes());
        }
        at += bytes.len() - restarts;
    }
    for (_, restarts, bytes) in &parts { out.extend_from_slice(&bytes[*restarts..]); }
    drop(parts);
    // One source of truth for the producer's and the loader's invariants.
    let table = UnwindTable::shaped(&out)?;
    for checked in runs(functions, per, |first, run| table.check(first / BLOCK..(first + run.len()).div_ceil(BLOCK))) { checked?; }
    Ok(out)
}
