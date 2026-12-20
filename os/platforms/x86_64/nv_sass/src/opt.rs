//! Machine IR simplifications before register allocation.
#![forbid(unsafe_code)]

use crate::isa::{Opc, ShfKind, Src};
use crate::mir::{FlatFunc, MInst, MNode, MirFunc, VRef};
use std::collections::HashMap;

fn pure(op: Opc) -> bool {
    matches!(
        op,
        Opc::Mov
            | Opc::Ldc { .. }
            | Opc::S2R(_)
            | Opc::IAdd { .. }
            | Opc::IAdd3
            | Opc::IMad { .. }
            | Opc::IMadHi { .. }
            | Opc::IMadWide { .. }
            | Opc::Shf(_)
            | Opc::Lop3 { .. }
            | Opc::IMnmx { .. }
            | Opc::FAdd { .. }
            | Opc::FMul { .. }
            | Opc::FFma { .. }
            | Opc::FMnmx { .. }
            | Opc::I2F { .. }
            | Opc::F2I { .. }
            | Opc::Frnd(_)
            | Opc::Mufu(_)
            | Opc::Prmt
            | Opc::Popc
            | Opc::F2F16 { .. }
            | Opc::F2Fp { .. }
            | Opc::HMul2
            | Opc::Idp4a { .. }
    )
}

fn accepts_imm(op: Opc) -> bool {
    matches!(
        op,
        Opc::Mov
            | Opc::IAdd { wide: false, .. }
            | Opc::IAdd3
            | Opc::IMad { .. }
            | Opc::IMadWide { .. }
            | Opc::IMadHi { .. }
            | Opc::Lop3 { .. }
            | Opc::ISetp { .. }
            | Opc::Sel
            | Opc::FAdd { neg_b: false, .. }
            | Opc::FMul { .. }
            | Opc::FFma { .. }
            | Opc::FSetp { .. }
            | Opc::Shf(ShfKind::RightU32 | ShfKind::RightS32)
            | Opc::Prmt
    )
}

fn count_defs(nodes: &[MNode], counts: &mut [usize]) {
    for node in nodes {
        match node {
            MNode::Inst(i) => {
                if let Some(d) = i.d {
                    counts[d.v as usize] += 1;
                }
            }
            MNode::If { then_, else_, .. } | MNode::IfCmp { then_, else_, .. } => {
                count_defs(then_, counts);
                count_defs(else_, counts);
            }
            MNode::Loop { body, cont } => {
                count_defs(body, counts);
                count_defs(cont, counts);
            }
            _ => {}
        }
    }
}

pub fn licm(f: &mut MirFunc) {
    fn hoist(nodes: &mut Vec<MNode>, total: &[usize], sizes: &[u8]) {
        for mut node in std::mem::take(nodes) {
            match &mut node {
                MNode::If { then_, else_, .. } | MNode::IfCmp { then_, else_, .. } => {
                    hoist(then_, total, sizes);
                    hoist(else_, total, sizes);
                }
                MNode::Loop { body, cont } => {
                    hoist(body, total, sizes);
                    hoist(cont, total, sizes);
                    if let Some((MNode::Break, prefix)) = body.split_last() {
                        if !prefix.iter().any(|n| n.may_escape_loop() || n.may_return()) {
                            body.pop();
                            nodes.append(body);
                            continue;
                        }
                    }
                    let mut writes = vec![0; sizes.len()];
                    count_defs(body, &mut writes);
                    count_defs(cont, &mut writes);
                    let mut budget = 8;
                    let mut prefix = true;
                    for item in std::mem::take(body) {
                        if let MNode::Inst(i) = &item {
                            if !pure(i.opc) && (i.opc.is_branch() || i.opc.is_store() || i.d.is_none() && i.pd.is_none()) {
                                prefix = false;
                            }
                            if let Some((d, w)) = i.reg_def() {
                                let v = d.v as usize;
                                if prefix
                                    && budget >= w
                                    && total[v] == 1
                                    && d.c == 0
                                    && sizes[v] == w
                                    && pure(i.opc)
                                    && i.guard.is_none()
                                    && i.pd.is_none()
                                    && i.ps.is_none()
                                    && i.reg_uses().iter().all(|(r, _)| writes[r.v as usize] == 0)
                                {
                                    writes[v] = 0;
                                    budget -= w;
                                    nodes.push(item);
                                    continue;
                                }
                            }
                        } else {
                            prefix = false;
                        }
                        body.push(item);
                    }
                }
                _ => {}
            }
            nodes.push(node);
        }
    }
    let mut total = vec![0; f.vsize.len()];
    count_defs(&f.body, &mut total);
    hoist(&mut f.body, &total, &f.vsize);
}

fn simple_add(i: &MInst) -> bool {
    i.guard.is_none() && matches!(i.opc, Opc::IAdd { neg_a: false, neg_b: false, wide: false })
}

fn constant_result(i: &MInst, value: impl Fn(Src<VRef>) -> Option<u32>) -> Option<u32> {
    let a = value(i.a.map_or(Src::Zero, Src::Reg));
    let b = value(i.b);
    let c = value(i.c.map_or(Src::Zero, Src::Reg));
    Some(match i.opc {
        Opc::Mov => b?,
        Opc::IAdd { neg_a, neg_b, wide: false } => {
            (if neg_a { a?.wrapping_neg() } else { a? }).wrapping_add(if neg_b { b?.wrapping_neg() } else { b? })
        }
        Opc::IAdd3 => a?.wrapping_add(b?).wrapping_add(c?),
        Opc::IMad { .. } => a?.wrapping_mul(b?).wrapping_add(c?),
        Opc::Shf(ShfKind::RightU32) if i.a.is_none() => c?.checked_shr(b?).unwrap_or(0),
        Opc::Shf(ShfKind::RightS32) if i.a.is_none() => ((c? as i32) >> b?.min(31)) as u32,
        Opc::Lop3 { lut: 0xc0 } => a? & b?,
        Opc::Lop3 { lut: 0xfc } => a? | b?,
        Opc::Lop3 { lut: 0x3c } => a? ^ b?,
        _ => return None,
    })
}

fn copy_inst(d: VRef, src: Src<VRef>) -> MInst {
    let mut i = MInst::new(Opc::Mov);
    i.d = Some(d);
    i.b = src;
    i
}

pub fn sink_ldc(f: &mut FlatFunc<MInst>) {
    if f.blocks.is_empty() {
        return;
    }
    let mut defs = vec![0; f.vsize.len()];
    let nb = f.blocks.len();
    let mut predecessors = vec![Vec::new(); nb];
    for (bi, b) in f.blocks.iter().enumerate() {
        for target in crate::mir::successors(&f.blocks, bi) {
            predecessors[target].push(bi);
        }
        for i in &b.insts {
            if let Some(d) = i.d {
                defs[d.v as usize] += 1;
            }
        }
    }
    let mut dom = vec![vec![true; nb]; nb];
    dom[0].fill(false);
    dom[0][0] = true;
    loop {
        let mut changed = false;
        for b in 1..nb {
            for a in 0..nb {
                let dominates = a == b || !predecessors[b].is_empty() && predecessors[b].iter().all(|&p| dom[p][a]);
                changed |= dom[b][a] != dominates;
                dom[b][a] = dominates;
            }
        }
        if !changed {
            break;
        }
    }
    struct NatLoop {
        body: Vec<bool>,
        max_depth: usize,
    }
    let mut loops = Vec::new();
    for (header, preds) in predecessors.iter().enumerate() {
        for &latch in preds.iter().filter(|&&b| dom[b][header]) {
            let mut body = vec![false; nb];
            body[header] = true;
            let mut pending = vec![latch];
            while let Some(b) = pending.pop() {
                if !body[b] {
                    body[b] = true;
                    pending.extend(predecessors[b].iter().copied());
                }
            }
            loops.push(NatLoop { body, max_depth: 0 });
        }
    }
    let depth: Vec<_> = (0..nb).map(|b| loops.iter().filter(|l| l.body[b]).count()).collect();
    for l in &mut loops {
        l.max_depth = (0..nb).filter(|&b| l.body[b]).map(|b| depth[b]).max().unwrap();
    }
    let mut uses = vec![Vec::new(); defs.len()];
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            for (r, _) in i.reg_uses() {
                let v = &mut uses[r.v as usize];
                if v.last() != Some(&(bi, k)) {
                    v.push((bi, k));
                }
            }
        }
    }
    let mut inserts = vec![Vec::new(); f.blocks.len()];
    let fences: Vec<_> = f.blocks.iter().map(|b| b.insts.first().map(|i| i.opc)).collect();
    f.blocks[0].insts.retain(|i| {
        let Some(d) = i.d else { return true };
        let uses = &uses[d.v as usize];
        if !matches!(i.opc, Opc::Ldc { .. })
            || i.guard.is_some()
            || defs[d.v as usize] != 1
            || uses.is_empty()
            || uses.iter().any(|&(b, _)| b == 0)
        {
            return true;
        }
        // A common dominator before an epilogue's internal branches/loops
        // places one load on entry to the entire cold region.
        let last_use = uses.last().unwrap().0;
        let common = (1..=last_use).rev().find(|&c| {
            uses.iter().all(|&(b, _)| dom[b][c])
                && (depth[c] == 0
                    || uses.iter().all(|&(b, _)| depth[b] == depth[c])
                        && loops.iter().filter(|l| l.body[c]).all(|l| uses.iter().all(|&(b, _)| l.body[b]))
                        && loops.iter().any(|l| l.body[c] && l.max_depth > depth[c])
                        && depth[c..=last_use].iter().all(|&d| d <= depth[c]))
        });
        if let Some(c) = common {
            let at = uses.iter().find(|u| u.0 == c).map_or_else(|| usize::from(matches!(fences[c], Some(Opc::Bsync { .. }))), |u| u.1);
            inserts[c].push((at, *i));
        } else if uses.len() <= 2 && uses.iter().all(|&(b, _)| depth[b] == 0) {
            for &(b, k) in uses {
                inserts[b].push((k, *i));
            }
        } else {
            return true;
        }
        false
    });
    for (b, mut items) in f.blocks.iter_mut().zip(inserts) {
        items.sort_by_key(|x| x.0);
        for (k, i) in items.into_iter().rev() {
            b.insts.insert(k, i);
        }
    }
}

/// A fragment may reference the same uniforms on both sides of a long branch.
/// If ordinary allocation failed, trade extra constant reads for short live ranges.
/// Only unconditional, single-definition scalars independent of other registers
/// qualify. A pinned output must still own its assigned register at exit.
pub(crate) fn reload_constants(f: &mut FlatFunc<MInst>, pins: &[(u32, u8)]) -> bool {
    let mut seen = vec![false; f.vsize.len()];
    let mut defs = vec![None; f.vsize.len()];
    for &(v, _) in pins {
        let Some(pin) = seen.get_mut(v as usize) else { return false };
        *pin = true;
    }
    for i in f.blocks.iter().flat_map(|b| &b.insts) {
        let Some(d) = i.d else { continue };
        let v = d.v as usize;
        if seen[v] {
            defs[v] = None;
            continue;
        }
        seen[v] = true;
        if f.vsize[v] == 1 && i.guard.is_none() && i.pd.is_none() && i.ps.is_none()
            && i.a.is_none() && i.c.is_none()
            && matches!((i.opc, i.b), (Opc::Ldc { wide: false, .. }, Src::Zero) | (Opc::Mov, Src::Imm(_) | Src::Zero))
        {
            defs[v] = Some(*i);
        }
    }
    if defs.iter().all(Option::is_none) { return false; }
    let mut last = vec![None; defs.len()];
    let mut at = 0usize;
    for block in &mut f.blocks {
        let code = std::mem::take(&mut block.insts);
        for i in code {
            if i.d.is_some_and(|d| defs[d.v as usize].is_some()) { continue; }
            at += 1;
            let use_site = i.map(|r| {
                let v = r.v as usize;
                let Some(mut load) = defs[v] else { return r };
                if let Some((pos, reg)) = last[v] {
                    if pos == at { return reg; }
                }
                let reg = VRef { v: f.vsize.len() as u32, c: 0 };
                f.vsize.push(1);
                load.d = Some(reg);
                block.insts.push(load);
                last[v] = Some((at, reg));
                reg
            }, |p| p);
            block.insts.push(use_site);
        }
    }
    true
}

pub fn optimize(mut f: FlatFunc<MInst>) -> FlatFunc<MInst> {
    let nv = f.vsize.len();
    let mut uses = vec![0; nv];
    let mut defs = vec![0; nv];
    for i in f.blocks.iter().flat_map(|b| &b.insts) {
        for (r, _) in i.reg_uses() {
            uses[r.v as usize] += 1;
        }
        if let Some(d) = i.d {
            defs[d.v as usize] += 1;
        }
    }

    let mut global_const = vec![None; nv];
    for i in f.blocks.iter().flat_map(|b| &b.insts) {
        if let (Opc::Mov, None, Some(d)) = (i.opc, i.guard, i.d) {
            if defs[d.v as usize] == 1 && f.vsize[d.v as usize] == 1 {
                global_const[d.v as usize] = match i.b {
                    Src::Zero => Some(0),
                    Src::Imm(n) => Some(n),
                    _ => None,
                };
            }
        }
    }
    for block in &mut f.blocks {
        let mut constants = global_const.clone();
        let mut aliases = vec![[None; 4]; nv];
        let mut version = vec![0usize; nv];
        let mut cse = HashMap::new();
        let mut adds = vec![None; nv];
        for mut i in std::mem::take(&mut block.insts) {
            let resolve = |r: VRef, width: u8| {
                let mut words = [r; 4];
                for c in 0..width {
                    let mut word = VRef { c: r.c + c, ..r };
                    while let Some((src, saved)) = aliases[word.v as usize].get(word.c as usize).copied().flatten() {
                        let src: VRef = src;
                        if saved != version[src.v as usize] {
                            break;
                        }
                        word = src;
                    }
                    words[c as usize] = word;
                }
                VRef::aligned_slice(&words[..width as usize]).unwrap_or(r)
            };
            let w = i.opc.widths();
            i.a = i.a.map(|r| resolve(r, w.a));
            if let Src::Reg(r) = i.b {
                i.b = Src::Reg(resolve(r, w.b));
            }
            i.c = i.c.map(|r| resolve(r, w.c));
            i.scales = i.scales.map(|s| s.map(|r| resolve(r, 1)));
            let val = |s: Src<VRef>| match s {
                Src::Reg(r) if f.vsize[r.v as usize] == 1 => constants[r.v as usize],
                Src::Imm(k) => Some(k),
                Src::Zero => Some(0),
                _ => None,
            };
            if accepts_imm(i.opc) {
                if let Some(k) = val(i.b) {
                    i.b = if k == 0 { Src::Zero } else { Src::Imm(k) };
                }
            }
            let reg = |r: Option<VRef>| r.map(Src::Reg).unwrap_or(Src::Zero);
            if i.guard.is_none() && i.d.is_some() {
                let repl = constant_result(&i, val).map(Src::Imm).or_else(|| match (i.opc, i.b) {
                    (Opc::IAdd { wide: false, neg_a: false, .. }, Src::Zero | Src::Imm(0)) => Some(reg(i.a)),
                    (Opc::IMad { .. }, Src::Imm(1)) if i.c.is_none() => Some(reg(i.a)),
                    (Opc::IMad { .. }, Src::Zero | Src::Imm(0)) => Some(reg(i.c)),
                    (Opc::Lop3 { lut: 0xc0 }, Src::Zero | Src::Imm(0)) => Some(Src::Zero),
                    _ => None,
                });
                if let Some(src) = repl {
                    i = copy_inst(i.d.unwrap(), src);
                }
            }
            if simple_add(&i) {
                for (temp, z) in [(i.a, i.b), (i.b.reg().copied(), reg(i.a))] {
                    let Some(temp) = temp else { continue };
                    let Some((x, y, vx, vy)): Option<(Option<VRef>, Src<VRef>, usize, usize)> = adds[temp.v as usize] else { continue };
                    if uses[temp.v as usize] != 1
                        || x.is_some_and(|r| version[r.v as usize] != vx)
                        || y.reg().is_some_and(|r| version[r.v as usize] != vy)
                    {
                        continue;
                    }
                    match (y, z) {
                        (Src::Imm(k), Src::Imm(n)) => {
                            i.a = x;
                            i.b = Src::Imm(k.wrapping_add(n));
                        }
                        (_, Src::Reg(r)) => {
                            i.opc = Opc::IAdd3;
                            i.a = x;
                            i.b = y;
                            i.c = Some(r);
                        }
                        (Src::Reg(r), _) => {
                            i.opc = Opc::IAdd3;
                            i.a = x;
                            i.b = z;
                            i.c = Some(r);
                        }
                        _ => continue,
                    }
                    break;
                }
            }
            let Some(d) = i.d else {
                block.insts.push(i);
                continue;
            };
            let v = d.v as usize;
            let mut duplicate = None;
            if pure(i.opc)
                && (i.opc != Opc::Mov || (defs[v] == 1 && i.b.reg().is_none()))
                && i.guard.is_none()
                && i.ps.is_none()
                && i.pd.is_none()
                && d.c == 0
                && i.opc.widths().d == f.vsize[v]
            {
                let mut key = i;
                key.d = None;
                if let (Some(a), Src::Reg(b)) = (key.a, key.b) {
                    if a > b
                        && matches!(
                            key.opc,
                            Opc::IAdd { wide: false, neg_a: false, neg_b: false }
                                | Opc::IMad { .. }
                                | Opc::Lop3 { lut: 0xc0 | 0xfc | 0x3c }
                                | Opc::FMul { .. }
                                | Opc::FAdd { neg_a: false, neg_b: false, abs_a: false }
                        )
                    {
                        key.a = Some(b);
                        key.b = Src::Reg(a);
                    }
                }
                let versions = [key.a, key.b.reg().copied(), key.c].map(|r| r.map_or(0, |r| version[r.v as usize]));
                let entry = cse.entry((key, versions)).or_insert((d, version[v] + 1));
                if entry.0 != d && entry.1 == version[entry.0.v as usize] {
                    duplicate = Some(entry.0);
                } else {
                    *entry = (d, version[v] + 1);
                }
            }
            adds[v] = if simple_add(&i) && f.vsize[v] == 1 {
                Some((i.a, i.b, i.a.map_or(0, |r| version[r.v as usize]), i.b.reg().map_or(0, |r| version[r.v as usize])))
            } else {
                None
            };
            constants[v] = if i.opc == Opc::Mov && i.guard.is_none() && f.vsize[v] == 1 { val(i.b) } else { None };
            version[v] += 1;
            let width = i.opc.widths().d;
            for k in 0..width {
                let dst = VRef { c: d.c + k, ..d };
                let src = duplicate.map(|r| VRef { c: r.c + k, ..r }).or_else(|| {
                    if i.opc == Opc::Mov && i.guard.is_none() {
                        i.b.reg().copied()
                    } else {
                        None
                    }
                });
                if usize::from(dst.c) < 4 {
                    aliases[v][dst.c as usize] = src.filter(|r| r.v != d.v).map(|r| (r, version[r.v as usize]));
                }
                if let Some(src) = src.filter(|_| duplicate.is_some()) {
                    block.insts.push(copy_inst(dst, Src::Reg(src)));
                }
            }
            if duplicate.is_none() && !(i.opc == Opc::Mov && i.guard.is_none() && i.b.reg() == Some(&d)) {
                block.insts.push(i);
            }
        }
    }
    f
}

/// Guaranteed low zero bits of scalar address computations. Reassigned and
/// guarded definitions contribute no alignment proof.
fn base_alignments(f: &FlatFunc<MInst>) -> Vec<u32> {
    let mut defs = vec![None; f.vsize.len()];
    let mut seen = vec![false; f.vsize.len()];
    for i in f.blocks.iter().flat_map(|b| &b.insts) {
        if let Some(d) = i.d {
            let v = d.v as usize;
            defs[v] = (!seen[v] && i.guard.is_none() && f.vsize[v] == 1).then_some(*i);
            seen[v] = true;
        }
    }
    fn align(v: usize, defs: &[Option<MInst>], memo: &mut [Option<u32>]) -> u32 {
        if let Some(tz) = memo[v] {
            return tz;
        }
        memo[v] = Some(0);
        let Some(i) = defs[v] else { return 0 };
        let mut src = |s: Src<VRef>| match s {
            Src::Reg(r) => align(r.v as usize, defs, memo),
            Src::Zero => 32,
            Src::Imm(n) => n.trailing_zeros(),
        };
        let a = src(i.a.map_or(Src::Zero, Src::Reg));
        let b = src(i.b);
        let c = src(i.c.map_or(Src::Zero, Src::Reg));
        let tz = match i.opc {
            Opc::Mov => b,
            Opc::IAdd { wide: false, .. } => a.min(b),
            Opc::IAdd3 => a.min(b).min(c),
            Opc::IMad { .. } => (a + b).min(32).min(c),
            Opc::Lop3 { lut: 0xc0 } => a.max(b),
            Opc::Lop3 { lut: 0x3c | 0xfc } => a.min(b),
            _ => 0,
        };
        memo[v] = Some(tz);
        tz
    }
    let mut memo = vec![None; defs.len()];
    (0..defs.len()).map(|v| align(v, &defs, &mut memo)).collect()
}

fn stable(code: &[MInst], r: VRef) -> bool {
    code.iter().all(|i| i.d.is_none_or(|d| d.v != r.v))
}

fn reaching_def(code: &[MInst], r: VRef) -> Option<(usize, MInst)> {
    let (at, i) =
        code.iter().enumerate().rev().find(|(_, i)| i.reg_def().is_some_and(|(d, w)| d.v == r.v && r.c >= d.c && r.c - d.c < w))?;
    (i.guard.is_none() && i.d == Some(r)).then_some((at, *i))
}

fn fresh_word(sizes: &mut Vec<u8>, width: u8) -> VRef {
    let r = VRef { v: sizes.len() as u32, c: 0 };
    sizes.push(width);
    r
}

fn pack_stores(code: &[MInst], at: usize, lo: VRef, hi: VRef, relaxed: bool, sizes: &mut Vec<u8>, out: &mut Vec<MInst>) -> VRef {
    use crate::isa::{F16PackKind, HalfSel};
    let float_arg = |r| {
        let (k, i) = reaching_def(&code[..at], r)?;
        let src = *i.b.reg()?;
        (i.opc == Opc::F2Fp { kind: F16PackKind::F16x2 } && i.a.is_none() && stable(&code[k + 1..at], src)).then_some(src)
    };
    let mut pack = if let Some((l, h)) = float_arg(lo).zip(float_arg(hi)) {
        let unpack = |r, half| {
            let (k, i) = reaching_def(&code[..at], r)?;
            let src = *i.b.reg()?;
            (i.opc == Opc::F2F16 { half } && stable(&code[k + 1..at], src)).then_some(src)
        };
        if relaxed {
            if let Some((a, b)) = unpack(l, HalfSel::H0).zip(unpack(h, HalfSel::H1)) {
                if a == b {
                    return a;
                }
            }
        }
        let mut i = MInst::new(Opc::F2Fp { kind: F16PackKind::F16x2 });
        i.a = Some(h);
        i.b = Src::Reg(l);
        i
    } else {
        let mut i = MInst::new(Opc::Prmt);
        i.a = Some(lo);
        i.b = Src::Imm(0x5410);
        i.c = Some(hi);
        i
    };
    let dst = fresh_word(sizes, 1);
    pack.d = Some(dst);
    out.push(pack);
    dst
}

/// Delay adjacent halfword or word stores to their final member, stopping at
/// every memory observation, control edge, or overwrite of a pending operand.
pub fn coalesce_shared_stores(f: &mut FlatFunc<MInst>, relaxed: bool) {
    use crate::isa::MemWidth;
    let align = base_alignments(f);
    for block in &mut f.blocks {
        let code = std::mem::take(&mut block.insts);
        let mut k = 0;
        while k < code.len() {
            let first = code[k];
            let candidate = match (first.opc, first.guard, first.a, first.b) {
                (Opc::Sts { width: width @ (MemWidth::U16 | MemWidth::B32), offset }, None, Some(base), Src::Reg(src)) => {
                    Some((width, offset, base, src))
                }
                _ => None,
            };
            let Some((width, offset, base, src)) = candidate else {
                block.insts.push(first);
                k += 1;
                continue;
            };
            let bytes = if width == MemWidth::U16 { 2u32 } else { 4 };
            let mut stores = vec![(k, src)];
            for (j, i) in code.iter().enumerate().skip(k + 1) {
                if let (Opc::Sts { width: w, offset: o }, None, Some(a), Src::Reg(s)) = (i.opc, i.guard, i.a, i.b) {
                    if a != base || w != width || o != offset + stores.len() as i32 * bytes as i32 {
                        break;
                    }
                    stores.push((j, s));
                    if stores.len() * bytes as usize == 16 {
                        break;
                    }
                } else if !pure(i.opc) || i.d.is_some_and(|d| d.v == base.v || stores.iter().any(|(_, s)| s.v == d.v)) {
                    break;
                }
            }
            let n = [16u32, 8, 4].into_iter().find(|&n| {
                n > bytes && stores.len() >= (n / bytes) as usize && offset % n as i32 == 0 && align[base.v as usize] >= n.trailing_zeros()
            });
            let Some(n) = n else {
                block.insts.push(first);
                k += 1;
                continue;
            };
            stores.truncate((n / bytes) as usize);
            let last = stores.last().unwrap().0;
            for j in k..last {
                if !stores.iter().any(|&(index, _)| index == j) {
                    block.insts.push(code[j]);
                }
            }
            let words: Vec<_> = if bytes == 2 {
                stores.chunks_exact(2).map(|p| pack_stores(&code, last, p[0].1, p[1].1, relaxed, &mut f.vsize, &mut block.insts)).collect()
            } else {
                stores.iter().map(|&(_, r)| r).collect()
            };
            let tuple = VRef::aligned_slice(&words).unwrap_or_else(|| {
                let t = fresh_word(&mut f.vsize, words.len() as u8);
                for (j, &r) in words.iter().enumerate() {
                    block.insts.push(copy_inst(VRef { c: j as u8, ..t }, Src::Reg(r)));
                }
                t
            });
            let w = match n {
                4 => MemWidth::B32,
                8 => MemWidth::B64,
                _ => MemWidth::B128,
            };
            let mut store = MInst::new(Opc::Sts { width: w, offset });
            store.a = Some(base);
            store.b = Src::Reg(tuple);
            block.insts.push(store);
            k = last + 1;
        }
    }
}

fn pressure_fence(op: Opc) -> bool {
    op.is_branch()
        || matches!(
            op,
            Opc::BarSync
                | Opc::Warpsync { .. }
                | Opc::Depbar { .. }
                | Opc::Ldgdepbar
                | Opc::Bssy { .. }
                | Opc::Bsync { .. }
                | Opc::LdcuDesc { .. }
                | Opc::Vote
                | Opc::Shfl { .. }
                | Opc::Kill
                | Opc::Ast { .. }
                | Opc::FSwzAdd { .. }
                | Opc::Nop
        )
}

struct PressureDag {
    successors: Vec<Vec<usize>>,
    degree: Vec<usize>,
}

impl PressureDag {
    fn new(code: &[MInst], base: &[usize], num_words: usize, npred: usize) -> Self {
        let global = num_words + npred;
        let shared = global + 1;
        let queue = shared + 1;
        let mut writer = vec![None; queue + 1];
        let mut readers = vec![Vec::<usize>::new(); queue + 1];
        let mut successors = vec![Vec::new(); code.len()];
        let mut degree = Vec::with_capacity(code.len());
        let words = |(r, width): (VRef, u8)| {
            let at = base[r.v as usize] + usize::from(r.c);
            at..at + usize::from(width)
        };
        for (k, i) in code.iter().enumerate() {
            let mut reads: Vec<_> = i.reg_uses().into_iter().flat_map(words).collect();
            let mut writes: Vec<_> = i.reg_def().into_iter().flat_map(words).collect();
            if i.guard.is_some() {
                reads.extend_from_slice(&writes);
            }
            reads.extend(i.pred_uses().into_iter().map(|p| num_words + p as usize));
            writes.extend(i.pd.map(|p| num_words + p as usize));
            match i.opc {
                Opc::Ldg { .. } => reads.push(global),
                Opc::Lds { .. } | Opc::Ldsm { .. } => reads.push(shared),
                Opc::Stg { .. } | Opc::Atomg { .. } => writes.push(global),
                Opc::Sts { .. } | Opc::Atoms { .. } => writes.push(shared),
                Opc::Ldgsts { .. } => {
                    reads.push(global);
                    writes.extend([shared, queue]);
                }
                _ => {}
            }
            let mut deps: Vec<usize> = reads.iter().chain(&writes).filter_map(|&slot| writer[slot]).collect();
            for slot in writes {
                deps.append(&mut readers[slot]);
                writer[slot] = Some(k);
            }
            for slot in reads {
                if writer[slot] != Some(k) && readers[slot].last() != Some(&k) {
                    readers[slot].push(k);
                }
            }
            deps.sort_unstable();
            deps.dedup();
            degree.push(deps.len());
            for from in deps {
                successors[from].push(k);
            }
        }
        Self { successors, degree }
    }
}

#[derive(Clone)]
struct PressureState<'a> {
    touches: &'a [Vec<usize>],
    sizes: &'a [u8],
    live_after: Vec<bool>,
    live: Vec<bool>,
    remaining: Vec<usize>,
    current: usize,
    peak: usize,
}

impl<'a> PressureState<'a> {
    fn new(touches: &'a [Vec<usize>], sizes: &'a [u8], intervals: &[Option<(u32, u32)>], start: u32, end: u32) -> Self {
        let live: Vec<_> = intervals.iter().map(|range| range.is_some_and(|(lo, hi)| lo < start && start <= hi)).collect();
        let live_after = intervals.iter().map(|range| range.is_some_and(|(_, hi)| end <= hi)).collect();
        let current = sizes.iter().zip(&live).filter(|(_, l)| **l).map(|(&w, _)| usize::from(w)).sum();
        let mut remaining = vec![0; sizes.len()];
        for &v in touches.iter().flatten() {
            remaining[v] += 1;
        }
        Self { touches, sizes, live_after, live, remaining, current, peak: current }
    }

    fn change(&self, k: usize) -> (usize, usize) {
        let mut born = 0;
        let mut died = 0;
        for &v in &self.touches[k] {
            let w = usize::from(self.sizes[v]);
            if !self.live[v] {
                born += w;
            }
            if self.remaining[v] == 1 && !self.live_after[v] {
                died += w;
            }
        }
        (born, died)
    }

    fn issue(&mut self, k: usize) {
        let (born, died) = self.change(k);
        self.peak = self.peak.max(self.current + born);
        self.current = self.current + born - died;
        for &v in &self.touches[k] {
            self.remaining[v] -= 1;
            self.live[v] = self.remaining[v] != 0 || self.live_after[v];
        }
    }

    fn local_uses(&self, k: usize) -> impl Iterator<Item = usize> + '_ {
        self.touches[k].iter().copied().filter(|&v| self.live[v] && !self.live_after[v])
    }

    fn urgency(&self, k: usize) -> usize {
        self.local_uses(k)
            .filter(|&v| self.remaining[v] >= 2)
            .map(|v| usize::from(self.sizes[v]) * 256 / (self.remaining[v] - 1))
            .sum()
    }
}

fn pressure_order(
    code: &[MInst],
    dag: &PressureDag,
    mut regs: PressureState<'_>,
    mut preds: PressureState<'_>,
    budget: usize,
    prefer_ldg: bool,
) -> Option<(usize, Vec<usize>)> {
    use std::cmp::Reverse;
    let mut degree = dag.degree.clone();
    let mut ready: Vec<_> = (0..code.len()).filter(|&j| degree[j] == 0).collect();
    let mut order = Vec::with_capacity(code.len());
    while !ready.is_empty() {
        let pick = (0..ready.len())
            .min_by_key(|&index| {
                let j = ready[index];
                let (born, died) = regs.change(j);
                let (pb, pd) = preds.change(j);
                let boost = prefer_ldg && matches!(code[j].opc, Opc::Ldg { .. }) && regs.current + born + 2 <= budget;
                let unlocks: usize = dag.successors[j]
                    .iter()
                    .filter(|&&k| degree[k] == 1)
                    .flat_map(|&k| regs.local_uses(k))
                    .map(|v| usize::from(regs.sizes[v]))
                    .sum();
                (
                    preds.current + pb > 5,
                    !boost,
                    born as i32 - died as i32,
                    pb as i32 - pd as i32,
                    Reverse(unlocks),
                    Reverse(regs.urgency(j)),
                    j,
                )
            })
            .unwrap();
        let j = ready.swap_remove(pick);
        regs.issue(j);
        preds.issue(j);
        if preds.peak > 7 {
            return None;
        }
        order.push(j);
        for &k in &dag.successors[j] {
            degree[k] -= 1;
            if degree[k] == 0 {
                ready.push(k);
            }
        }
    }
    Some((regs.peak, order))
}

fn word_offsets(sizes: &[u8]) -> (Vec<usize>, usize) {
    let mut num_words = 0;
    let base: Vec<_> = sizes
        .iter()
        .map(|&w| {
            let at = num_words;
            num_words += usize::from(w);
            at
        })
        .collect();
    (base, num_words)
}

fn predicate_intervals(code: &[MInst], npred: usize, pos: u32) -> Vec<Option<(u32, u32)>> {
    let mut pred_iv = vec![None; npred];
    for (j, i) in code.iter().enumerate() {
        for p in i.pred_uses().into_iter().chain(i.pd) {
            let t = pos + j as u32;
            pred_iv[p as usize].get_or_insert((t, t)).1 = t;
        }
    }
    pred_iv
}

fn register_touches(code: &[MInst]) -> Vec<Vec<usize>> {
    code.iter()
        .map(|i| {
            let mut ids: Vec<_> = i.reg_uses().into_iter().map(|(r, _)| r.v as usize).chain(i.d.map(|d| d.v as usize)).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        })
        .collect()
}

fn predicate_touches(code: &[MInst]) -> Vec<Vec<usize>> {
    code.iter()
        .map(|i| {
            let mut ids: Vec<_> = i.pred_uses().into_iter().chain(i.pd).map(|p| p as usize).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        })
        .collect()
}

/// Reschedule straight-line slices only when peak live words drop a register bucket.
pub fn reduce_pressure(f: &mut FlatFunc<MInst>, granularity: u8, reserved: u8) {
    use crate::regalloc::{intervals, peak_live_words};
    let g = usize::from(granularity.max(1));
    let res = usize::from(reserved);
    let bucket = |words: usize| (words + res).max(1).div_ceil(g) * g;
    let iv = intervals(f);
    let original_regs = bucket(peak_live_words(f, &iv).0);
    if original_regs <= 40 {
        return;
    }
    let budget = (original_regs - g).saturating_sub(res);
    let (base, num_words) = word_offsets(&f.vsize);
    let pred_sizes = vec![1; f.npred as usize];
    let mut candidate = f.clone();
    let mut pos = 0;
    for (bi, b) in f.blocks.iter().enumerate() {
        let pred_iv = predicate_intervals(&b.insts, pred_sizes.len(), pos);
        let mut start = 0;
        while start < b.insts.len() {
            if pressure_fence(b.insts[start].opc) {
                start += 1;
                continue;
            }
            let end = start + b.insts[start..].iter().take_while(|i| !pressure_fence(i.opc)).count();
            let code = &b.insts[start..end];
            let first = pos + start as u32;
            let limit = pos + end as u32;
            start = end;
            if code.len() <= 1 {
                continue;
            }
            let touches = register_touches(code);
            let regs = PressureState::new(&touches, &f.vsize, &iv, first, limit);
            let mut original = regs.clone();
            for j in 0..code.len() {
                original.issue(j);
            }
            if original.peak <= budget {
                continue;
            }
            let pred_touches = predicate_touches(code);
            let preds = PressureState::new(&pred_touches, &pred_sizes, &pred_iv, first, limit);
            let dag = PressureDag::new(code, &base, num_words, pred_sizes.len());
            let mut best = pressure_order(code, &dag, regs.clone(), preds.clone(), budget, true);
            if best.as_ref().is_none_or(|(peak, _)| *peak > budget || *peak >= original.peak) {
                if let Some(other) = pressure_order(code, &dag, regs, preds, budget, false) {
                    if best.as_ref().is_none_or(|(peak, _)| other.0 < *peak) {
                        best = Some(other);
                    }
                }
            }
            if let Some((_, order)) = best.filter(|(peak, _)| *peak < original.peak) {
                for (out, j) in candidate.blocks[bi].insts[end - code.len()..end].iter_mut().zip(order) {
                    *out = code[j];
                }
            }
        }
        pos += b.insts.len() as u32;
    }
    let new_iv = intervals(&candidate);
    if bucket(peak_live_words(&candidate, &new_iv).0) < original_regs {
        *f = candidate;
    }
}

/// Prefer addresses and guards for the next load until `cap` loads are in flight,
/// then drain the oldest pending load (and any local values it unlocks) before
/// launching unrelated register-growing work. Once every load in the slice has
/// issued, switch to pressure-first draining.
fn latency_order(
    code: &[MInst],
    dag: &PressureDag,
    mut regs: PressureState<'_>,
    mut preds: PressureState<'_>,
    min_load: &[usize],
    budget: usize,
    cap: usize,
) -> Option<Vec<usize>> {
    use std::cmp::Reverse;
    let mut degree = dag.degree.clone();
    let mut ready: Vec<_> = (0..code.len()).filter(|&j| degree[j] == 0).collect();
    let mut order = Vec::with_capacity(code.len());
    let mut pending = vec![None; regs.sizes.len()];
    let mut in_flight = 0usize;
    let mut remaining_loads = code.iter().filter(|i| matches!(i.opc, Opc::Ldg { .. })).count();
    while !ready.is_empty() {
        let need_more_loads = in_flight < cap && remaining_loads > 0;
        let pick = (0..ready.len())
            .min_by_key(|&index| {
                let j = ready[index];
                let (born, died) = regs.change(j);
                let (pb, pd) = preds.change(j);
                let waits_on = code[j].reg_uses().into_iter().filter_map(|(r, _)| pending[r.v as usize]).max();
                let unlocks_kill: usize = dag.successors[j]
                    .iter()
                    .filter(|&&k| degree[k] == 1)
                    .flat_map(|&k| regs.local_uses(k))
                    .filter(|&v| regs.remaining[v] == 1)
                    .map(|v| usize::from(regs.sizes[v]))
                    .sum();
                let delta = born as i32 - died as i32;
                let urgency = regs.urgency(j);
                if remaining_loads == 0 {
                    (
                        preds.current + pb > 5,
                        regs.current + born > budget,
                        0u8,
                        0usize,
                        delta,
                        0usize,
                        Reverse(unlocks_kill),
                        Reverse(urgency),
                        waits_on.unwrap_or(0),
                        pb as i32 - pd as i32,
                        j,
                    )
                } else {
                    let is_ldg = matches!(code[j].opc, Opc::Ldg { .. });
                    let class: u8 = if is_ldg {
                        if in_flight < cap { 1 } else { 5 }
                    } else if born < died && waits_on.is_none() {
                        0
                    } else if need_more_loads && min_load[j] != usize::MAX && waits_on.is_none() {
                        2
                    } else if (born <= died || unlocks_kill >= born) && waits_on.is_none() {
                        3
                    } else if !need_more_loads && waits_on.is_some() {
                        4
                    } else if waits_on.is_none() {
                        5
                    } else {
                        6
                    };
                    (
                        preds.current + pb > 5,
                        regs.current + born > budget,
                        class,
                        if class == 2 { min_load[j] } else { 0 },
                        if class == 4 || class == 6 { 0 } else { delta },
                        if class == 4 || class == 6 { waits_on.unwrap_or(0) } else { 0 },
                        Reverse(if class == 3 { unlocks_kill } else { 0 }),
                        Reverse(urgency),
                        0usize,
                        pb as i32 - pd as i32,
                        j,
                    )
                }
            })
            .unwrap();
        let j = ready.swap_remove(pick);
        regs.issue(j);
        preds.issue(j);
        if regs.peak > budget || preds.peak > 7 {
            return None;
        }
        for (r, _) in code[j].reg_uses() {
            if pending[r.v as usize].take().is_some() {
                in_flight -= 1;
            }
        }
        if let (Opc::Ldg { .. }, Some(d)) = (code[j].opc, code[j].d) {
            remaining_loads -= 1;
            if pending[d.v as usize].replace(order.len()).is_none() {
                in_flight += 1;
            }
        }
        order.push(j);
        for &s in &dag.successors[j] {
            degree[s] -= 1;
            if degree[s] == 0 {
                ready.push(s);
            }
        }
    }
    Some(order)
}

/// Overlap global loads within the register bucket already paid for by this function.
pub fn hide_load_latency(f: &mut FlatFunc<MInst>, max_regs: u8, granularity: u8, reserved: u8) {
    use crate::regalloc::{allocate, intervals};
    let Ok((_, allocation)) = allocate(f, max_regs, granularity, reserved) else { return };
    let orig_regs = allocation.reg_count;
    let budget = usize::from(orig_regs).saturating_sub(usize::from(reserved));
    let has_async = f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i.opc, Opc::Ldgsts { .. } | Opc::Ldgdepbar | Opc::Depbar { .. }));
    let load_limit = 5 - usize::from(has_async);
    let mut iv = allocation.intervals;
    let (base, num_words) = word_offsets(&f.vsize);
    let pred_sizes = vec![1; f.npred as usize];
    let mut pos = 0;
    for bi in 0..f.blocks.len() {
        let len = f.blocks[bi].insts.len();
        let pred_iv = predicate_intervals(&f.blocks[bi].insts, pred_sizes.len(), pos);
        let mut start = 0;
        while start < len {
            let tail = &f.blocks[bi].insts[start..];
            let n = tail.iter().take_while(|i| !pressure_fence(i.opc)).count();
            if n == 0 {
                start += 1;
                continue;
            }
            let code = &tail[..n];
            let first = start;
            start += n;
            if code.iter().filter(|i| matches!(i.opc, Opc::Ldg { .. })).take(2).count() < 2 {
                continue;
            }
            let dag = PressureDag::new(code, &base, num_words, pred_sizes.len());
            let mut min_load = vec![usize::MAX; n];
            for (rank, (j, _)) in code.iter().enumerate().filter(|(_, i)| matches!(i.opc, Opc::Ldg { .. })).enumerate() {
                min_load[j] = rank;
            }
            for j in (0..n).rev() {
                for &s in &dag.successors[j] {
                    min_load[j] = min_load[j].min(min_load[s]);
                }
            }
            let touches = register_touches(code);
            let pred_touches = predicate_touches(code);
            let regs = PressureState::new(&touches, &f.vsize, &iv, pos + first as u32, pos + start as u32);
            let preds = PressureState::new(&pred_touches, &pred_sizes, &pred_iv, pos + first as u32, pos + start as u32);
            for cap in (2..=load_limit).rev() {
                let Some(order) = latency_order(code, &dag, regs.clone(), preds.clone(), &min_load, budget, cap) else { continue };
                if order.iter().copied().eq(0..n) {
                    continue;
                }
                let mut candidate = f.clone();
                for (inst, j) in candidate.blocks[bi].insts[first..start].iter_mut().zip(order) {
                    *inst = code[j];
                }
                if allocate(&candidate, orig_regs, granularity, reserved).is_ok() {
                    *f = candidate;
                    iv = intervals(f);
                    break;
                }
            }
        }
        pos += len as u32;
    }
}
