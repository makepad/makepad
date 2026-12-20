//! The coroutine transform: state layout, drop flags and verification.

use super::*;

/// Makes a lowered coroutine poll function a state machine in place (rustc's coroutine
/// transform and coroutine layout): what lives across a suspension point is saved in the
/// coroutine's own state after its upvars -- no allocation, and a pinned coroutine's saved
/// locals keep their addresses. Returns where the state ends and its alignment.
///
/// Saved at a suspension point (rustc: storage-live and maybe-initialized or borrowed there):
/// every value live across it on the paths its drop flags allow, and every stack slot whose
/// contents may be used after it (written before it, and addressed after it, or reachable from
/// a saved pointer, or escaped). A slot's own address is made again on resume, a flag whose
/// value the point knows is set again. Layout as rustc's: slots saved at one point only belong
/// to that point's variant (an awaited future always), the others are promoted to a prefix; the
/// variants overlap. A slot saved nowhere stays on the poll function's stack.
///
/// State word (rustc's discriminant): 0 unresumed, 1 returned, 2 poisoned (running: a panic
/// leaves it), 3 + k suspended at point k. A poll with a null context (the coroutine dropped)
/// runs the drops of its suspension point.
/// RELAX_CORO_VERIFY=1: every suspension point's live vregs (the per-vreg walks of
/// coroutine_transform) are checked against the dense block x vreg dataflow they replace.
pub(super) fn coro_verify() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("RELAX_CORO_VERIFY").is_ok_and(|v| v == "1"))
}

/// The dense backward liveness from one suspension point (its view `seen` / `known`): panics
/// when a vreg's liveness at `resume` or `cancel` differs from `live_rc`.
#[allow(clippy::too_many_arguments)]
pub(super) fn dense_live_check(f: &Func, c: &Coro, nv: usize, seen: &[bool], known: &[Option<bool>], resume: u32, cancel: u32, live_rc: &[u64]) {
    use relax_backend::regalloc::{term_uses, uses_defs};
    let nb = f.blocks.len();
    let words = (nv + 63) / 64;
    let (mut us, mut ds) = (Vec::new(), Vec::new());
    let mut gen = vec![0u64; nb * words];
    let mut kill = vec![0u64; nb * words];
    for (bi, b) in f.blocks.iter().enumerate() {
        let g = bi * words;
        for i in &b.insts {
            uses_defs(i, &mut us, &mut ds);
            for u in &us {
                let x = u.0 as usize;
                if kill[g + x / 64] & (1 << (x % 64)) == 0 { gen[g + x / 64] |= 1 << (x % 64); }
            }
            for d in &ds {
                let x = d.0 as usize;
                kill[g + x / 64] |= 1 << (x % 64);
            }
        }
        term_uses(&b.term, &mut us);
        for u in &us {
            let x = u.0 as usize;
            if kill[g + x / 64] & (1 << (x % 64)) == 0 { gen[g + x / 64] |= 1 << (x % 64); }
        }
    }
    let mut live_in = vec![0u64; nb * words];
    let mut changed = true;
    while changed {
        changed = false;
        for bi in (0..nb).rev() {
            if !seen[bi] { continue; }
            let mut out = vec![0u64; words];
            let mut succs: Vec<u32> = match (known[bi], &f.blocks[bi].term) {
                (Some(t), Term::Branch(_, y, n)) => vec![if t { *y } else { *n }],
                (_, t) => t.succs().into_iter().collect(),
            };
            for &(pend, resume, cancel) in &c.suspends {
                if pend as usize == bi { succs.push(resume); succs.push(cancel); }
            }
            for t in succs {
                for w in 0..words { out[w] |= live_in[t as usize * words + w]; }
            }
            for w in 0..words {
                let v = gen[bi * words + w] | (out[w] & !kill[bi * words + w]);
                if v != live_in[bi * words + w] { live_in[bi * words + w] = v; changed = true; }
            }
        }
    }
    for v in 0..nv {
        let lv = |b: u32| live_in[b as usize * words + v / 64] & (1 << (v % 64)) != 0;
        let dense = lv(resume) || lv(cancel);
        let walked = live_rc[v / 64] & (1 << (v % 64)) != 0;
        assert_eq!(dense, walked, "coroutine liveness of v{} at resume {} / cancel {}: dense {} walked {}", v, resume, cancel, dense, walked);
    }
}

/// Check accesses to state slots that reuse an awaited future's bytes, before SlotAddr
/// rewriting loses their identities. The Ready block can also contain the payload copy,
/// so the end of the span is an instruction boundary.
#[allow(clippy::too_many_arguments)]
pub(super) fn verify_await_slot_overlap(
    f: &Func,
    c: &Coro,
    spans: &[AwaitSpan],
    seen_g: &[bool],
    slot_defs: &[Option<u32>],
    other_def: &[bool],
    pts: &[u64],
    wd: usize,
    variant_of: &[Option<usize>],
    slot_off: &[Option<u32>],
) -> Result<(), String> {
    for sp in spans {
        let Some(a) = slot_defs[sp.slot.0 as usize] else { continue };
        let a = a as usize;
        let Some(oa) = slot_off[a] else { continue };
        let sa = f.slots[a].size;
        let (pend_blk, head, _) = c.suspends[sp.point];
        if sa == 0 || !seen_g[head as usize] || sp.ok_blk == head {
            continue;
        }

        let check_slot = |b: usize, bi: u32, idx: usize| {
            if b == a { return Ok(()); }
            let Some(ob) = slot_off[b] else { return Ok(()) };
            let sb = f.slots[b].size;
            if sb > 0 && oa < ob + sb && ob < oa + sa {
                return Err(format!(
                    "internal: coroutine await slot {a} (point {}, bytes {oa}..{}) overlaps slot {b} (variant {:?}, bytes {ob}..{}) accessed while live in {} b{bi}#{idx}",
                    sp.point, oa + sa, variant_of[b], ob + sb, f.name
                ));
            }
            Ok(())
        };
        let check_addr = |v: VReg, bi, idx| {
            let v = v.0 as usize;
            if let Some(b) = slot_defs[v] {
                if !other_def[v] { return check_slot(b as usize, bi, idx); }
            }
            for (word, &bits) in pts[v * wd..][..wd].iter().enumerate() {
                let mut bits = bits;
                while bits != 0 {
                    check_slot(word * 64 + bits.trailing_zeros() as usize, bi, idx)?;
                    bits &= bits - 1;
                }
            }
            Ok(())
        };
        let check_insts = |bi: u32, start: usize, end: usize| -> Result<(), String> {
            let insts = &f.blocks[bi as usize].insts;
            for (idx, inst) in insts.iter().enumerate().take(end).skip(start) {
                match inst {
                    Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _) | Inst::AtomicLoad(_, _, _, base)
                    | Inst::Store(_, base, ..) | Inst::VStore(base, ..) | Inst::AtomicStore(_, _, base, _)
                    | Inst::AtomicRmw(_, _, _, _, base, _) | Inst::AtomicCas(_, _, _, _, base, _, _) => {
                        check_addr(*base, bi, idx)?;
                    }
                    Inst::Copy(dst, src, _) => {
                        check_addr(*dst, bi, idx)?;
                        check_addr(*src, bi, idx)?;
                    }
                    Inst::Call(_, args, _) => {
                        for &arg in args { check_addr(arg, bi, idx)?; }
                    }
                    _ => {}
                }
            }
            Ok(())
        };
        if seen_g[sp.init_blk as usize] {
            check_insts(sp.init_blk, sp.init_inst, f.blocks[sp.init_blk as usize].insts.len())?;
        }
        let mut cur = head;
        for _ in 0..f.blocks.len() {
            if !seen_g[cur as usize] || cur == sp.ok_blk || cur == pend_blk { break; }
            let block = &f.blocks[cur as usize];
            check_insts(cur, 0, block.insts.len())?;
            match block.term {
                Term::Jump(next) | Term::Invoke(next, _) => cur = next,
                _ => break,
            }
        }
        // Follow the normal return from each drop. Its unwind pad has its own drops.
        cur = sp.ok_blk;
        for _ in 0..f.blocks.len() {
            if !seen_g[cur as usize] { break; }
            let block = &f.blocks[cur as usize];
            if cur == sp.dead_blk {
                check_insts(cur, 0, sp.dead_inst)?;
                break;
            }
            check_insts(cur, 0, block.insts.len())?;
            match block.term {
                Term::Jump(next) | Term::Invoke(next, _) => cur = next,
                _ => break,
            }
        }
        if seen_g[pend_blk as usize] {
            check_insts(pend_blk, 0, f.blocks[pend_blk as usize].insts.len())?;
        }
    }
    Ok(())
}

pub(super) fn coro_transform_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_TRACE").is_ok_and(|v| v.split(',').any(|x| x == "coro")))
}

pub(super) fn coro_trace_level() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("RELAX_CORO_TRACE").as_deref() { Ok("2") => 2, Ok("3") => 3, _ => 0 })
}

pub(super) fn coro_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_CORO_TRACE").is_some())
}

/// Single definitions of a body's address vregs: a slot's address and slot + constant, by vreg
/// (slot, offset).
pub(super) fn slot_addrs(f: &Func) -> HashMap<u32, (u32, i32)> {
    let mut slot_of: HashMap<u32, (u32, i32)> = HashMap::default();
    let mut consts: HashMap<u32, i64> = HashMap::default();
    for b in &f.blocks {
        for i in &b.insts {
            let (d, a, off) = match i {
                Inst::SlotAddr(d, s) => {
                    slot_of.insert(d.0, (*s, 0));
                    continue;
                }
                Inst::Iconst(d, k) => {
                    consts.insert(d.0, *k);
                    continue;
                }
                Inst::IBinI(IOp::Add, _, d, a, off) => (d, a, *off),
                Inst::IBin(IOp::Add, _, d, a, k) => match consts.get(&k.0) {
                    Some(off) => (d, a, *off),
                    None => continue,
                },
                _ => continue,
            };
            if let Some(&(s, o)) = slot_of.get(&a.0) {
                if let Ok(off) = i32::try_from(o as i64 + off) {
                    slot_of.insert(d.0, (s, off));
                }
            }
        }
    }
    slot_of
}

/// `tys`: the types of the body's locals by slot and by register (coro_local_tys), for the state's shape.
/// Lays the body's saved slots and values out in the coroutine's state area: its (size, align), the
/// state's shape (M5), and the coroutines whose layout so far gave a saved slot its size
/// (`partial`: Lcx::partial_slots).
pub(super) fn coroutine_transform(f: &mut Func, c: &Coro, ptr_bytes: u32, tys: &(HashMap<u32, Vec<TyId>>, HashMap<u32, TyId>), partial: &HashMap<u32, Vec<TyId>>) -> Result<(u32, u32, [u8; 32], Vec<TyId>), String> {
    use relax_backend::regalloc::{term_uses, uses_defs};
    // RELAX_TRACE=coro: the transform's sizes and phase times (coro-transform line)
    let tr = coro_transform_trace();
    let t_start = std::time::Instant::now();
    let mut t_ph: Vec<(&str, f64)> = Vec::new();
    let mut mark = |name: &'static str| if tr { t_ph.push((name, t_start.elapsed().as_secs_f64() * 1e3)); };
    // the storage ends lowering marked (`Inst::StorageDead`) are read here and removed, so no
    // other pass sees one: per block, (the index of the inst each stood before, its slot)
    let mut dead_at: Vec<Vec<(usize, u32)>> = vec![Vec::new(); f.blocks.len()];
    let mut marked = vec![false; f.slots.len()];
    let mut await_spans = c.await_slots.clone();
    for (bi, b) in f.blocks.iter_mut().enumerate() {
        if !b.insts.iter().any(|i| matches!(i, Inst::StorageDead(_))) {
            continue;
        }
        let removed_before = |idx: usize| b.insts.iter().take(idx).filter(|i| matches!(i, Inst::StorageDead(_))).count();
        for sp in &mut await_spans {
            if sp.init_blk as usize == bi { sp.init_inst -= removed_before(sp.init_inst); }
            if sp.dead_blk as usize == bi { sp.dead_inst -= removed_before(sp.dead_inst); }
        }
        let pos = std::mem::take(&mut b.pos);
        for (k, i) in std::mem::take(&mut b.insts).into_iter().enumerate() {
            if let Inst::StorageDead(s) = i {
                dead_at[bi].push((b.insts.len(), s));
                marked[s as usize] = true;
                continue;
            }
            if let Some(&p) = pos.get(k) {
                b.pos.push(p);
            }
            b.insts.push(i);
        }
    }
    // drop flags whose value is known where they are tested (a value moved out before a
    // suspension point: rustc's maybe-initialized analysis) -- the dead drop would keep the
    // value's slot saved across it
    let cp = CoroFlags::new(f, c);
    let (seen_g, known_g, inn_g) = cp.run(f, &[(0, None)]);
    for bi in 0..f.blocks.len() {
        if let (true, Some(t), Term::Branch(_, y, n)) = (seen_g[bi], known_g[bi], f.blocks[bi].term.clone()) {
            f.blocks[bi].term = Term::Jump(if t { y } else { n });
        }
    }
    // a branch whose arm does nothing (a drop flag tested for a drop that is a no-op) keeps
    // its condition live across suspension points for nothing
    for bi in 0..f.blocks.len() {
        if let Term::Branch(_, y, n) = f.blocks[bi].term {
            let empty_to = |x: u32, to: u32| f.blocks[x as usize].insts.is_empty() && matches!(f.blocks[x as usize].term, Term::Jump(j) if j == to);
            if y == n || empty_to(y, n) {
                f.blocks[bi].term = Term::Jump(n);
            } else if empty_to(n, y) {
                f.blocks[bi].term = Term::Jump(y);
            }
        }
    }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let ns = f.slots.len();
    // points-to (rustc's borrowed-locals analysis, flow-insensitive): which slots a vreg may
    // point into, which slots' addresses a slot's memory may hold, and which escaped into
    // memory this function does not know (then any later access may reach them)
    let wd = (ns + 63) / 64;
    let mut pts = vec![0u64; nv * wd];
    let mut content = vec![0u64; ns * wd];
    let mut uset = vec![0u64; wd];
    let mut slot_defs: Vec<Option<u32>> = vec![None; nv];
    let mut other_def = vec![false; nv];
    // values that are never a pointer into this frame's memory a callee could store into
    let mut nosink = vec![false; nv];
    nosink[c.cx.0 as usize] = true;
    let (mut us, mut ds) = (Vec::new(), Vec::new());
    for b in &f.blocks {
        for i in &b.insts {
            match i {
                Inst::SlotAddr(d, s) => {
                    let d = d.0 as usize;
                    if slot_defs[d].map_or(false, |x| x != *s) {
                        other_def[d] = true;
                    }
                    slot_defs[d] = Some(*s);
                }
                _ => {
                    uses_defs(i, &mut us, &mut ds);
                    for d in &ds {
                        other_def[d.0 as usize] = true;
                    }
                }
            }
            if let Inst::Iconst(d, _) | Inst::Fconst(d, _, _) = i {
                nosink[d.0 as usize] = true;
            }
        }
    }
    // a vreg with a non-constant definition may be any pointer
    for b in &f.blocks {
        for i in &b.insts {
            match i {
                Inst::Iconst(..) | Inst::Fconst(..) => {}
                Inst::Mov(_, x) if *x == c.cx => {}
                _ => {
                    uses_defs(i, &mut us, &mut ds);
                    for d in &ds {
                        nosink[d.0 as usize] = false;
                    }
                }
            }
        }
    }
    let or = |dst: &mut [u64], src: &[u64]| -> bool {
        let mut ch = false;
        for (x, y) in dst.iter_mut().zip(src) {
            let n = *x | *y;
            if n != *x {
                *x = n;
                ch = true;
            }
        }
        ch
    };
    let empty = |s: &[u64]| s.iter().all(|w| *w == 0);
    let bits = |s: &[u64]| -> Vec<usize> {
        let mut v = Vec::new();
        for (wi, w) in s.iter().enumerate() {
            let mut w = *w;
            while w != 0 {
                v.push(wi * 64 + w.trailing_zeros() as usize);
                w &= w - 1;
            }
        }
        v
    };
    // (only the blocks still reachable after the flag fold: unreachable code reads and stores
    // nothing, as a drop of a value moved out before it)
    let mut changed = true;
    while changed {
        changed = false;
        for (bi, b) in f.blocks.iter().enumerate() {
            if !seen_g[bi] {
                continue;
            }
            for i in &b.insts {
                // what memory at the slots `base` points to may hold (unknown memory: U)
                let read_through = |pts: &[u64], content: &[u64], uset: &[u64], base: VReg| -> Vec<u64> {
                    let pb = &pts[base.0 as usize * wd..][..wd];
                    if empty(pb) {
                        return uset.to_vec();
                    }
                    let mut r = vec![0u64; wd];
                    for s in bits(pb) {
                        for w in 0..wd {
                            r[w] |= content[s * wd + w];
                        }
                    }
                    r
                };
                match i {
                    Inst::SlotAddr(d, s) => {
                        let x = d.0 as usize * wd + *s as usize / 64;
                        if pts[x] & (1 << (s % 64)) == 0 {
                            pts[x] |= 1 << (s % 64);
                            changed = true;
                        }
                    }
                    // a value narrower than a pointer is never an address (4 bytes on wasm32)
                    Inst::Load(m, ..) | Inst::Store(m, ..) | Inst::AtomicLoad(m, ..) | Inst::AtomicStore(m, ..) if !matches!(m, Mem::Int(n, _) if *n as u32 >= ptr_bytes) => {}
                    Inst::IBin(_, it, ..) | Inst::IBinI(_, it, ..) if (it.bits as u32) < ptr_bytes * 8 => {}
                    Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) | Inst::FBin(..) | Inst::FUnary(..) => {}
                    Inst::Load(_, d, base, _) | Inst::VLoad(d, base, _) | Inst::AtomicLoad(_, _, d, base) => {
                        let r = read_through(&pts, &content, &uset, *base);
                        changed |= or(&mut pts[d.0 as usize * wd..][..wd], &r);
                    }
                    Inst::Store(_, base, _, src) | Inst::VStore(base, _, src) | Inst::AtomicStore(_, _, base, src) | Inst::AtomicRmw(_, _, _, _, base, src) | Inst::AtomicCas(_, _, _, _, base, _, src) => {
                        if let Inst::AtomicRmw(_, _, _, d, ..) | Inst::AtomicCas(_, _, _, d, ..) = i {
                            let r = read_through(&pts, &content, &uset, *base);
                            changed |= or(&mut pts[d.0 as usize * wd..][..wd], &r);
                        }
                        let ps = pts[src.0 as usize * wd..][..wd].to_vec();
                        let pb = pts[base.0 as usize * wd..][..wd].to_vec();
                        if empty(&pb) {
                            changed |= or(&mut uset, &ps);
                        } else {
                            for s in bits(&pb) {
                                changed |= or(&mut content[s * wd..][..wd], &ps);
                            }
                        }
                    }
                    Inst::Copy(dst, src, _) => {
                        // A copied field can borrow a sibling in the source slot. Keep that
                        // borrow (rustc_mir_transform/src/coroutine/layout.rs::locals_live_across_suspend_points;
                        // rustc_mir_dataflow/src/impls/borrowed_locals.rs::MaybeBorrowedLocals::gen_statement).
                        let r = read_through(&pts, &content, &uset, *src);
                        let pd = pts[dst.0 as usize * wd..][..wd].to_vec();
                        if empty(&pd) {
                            changed |= or(&mut uset, &r);
                        } else {
                            for s in bits(&pd) {
                                changed |= or(&mut content[s * wd..][..wd], &r);
                            }
                        }
                    }
                    Inst::Call(_, args, rets) => {
                        // a callee may store any pointer it reaches into any memory it reaches,
                        // and return one
                        let mut r = vec![0u64; wd];
                        let mut sink = false;
                        let mut srets = Vec::new();
                        for a in args {
                            let pa = &pts[a.0 as usize * wd..][..wd];
                            if c.call_private.contains(a) {
                                // the callee's own memory: what it holds flows, its address
                                // does not
                                if c.call_sret.contains(a) {
                                    srets.extend(bits(pa));
                                } else {
                                    for s in bits(pa) {
                                        for w in 0..wd {
                                            r[w] |= content[s * wd + w];
                                        }
                                    }
                                }
                                continue;
                            }
                            if empty(pa) && !nosink[a.0 as usize] {
                                sink = true;
                            }
                            for w in 0..wd {
                                r[w] |= pa[w];
                            }
                        }
                        if sink {
                            for w in 0..wd {
                                r[w] |= uset[w];
                            }
                        }
                        let mut grow = true;
                        while grow {
                            grow = false;
                            for s in bits(&r.clone()) {
                                grow |= or(&mut r, &content[s * wd..][..wd]);
                            }
                        }
                        if !empty(&r) {
                            for s in bits(&r).into_iter().chain(srets) {
                                changed |= or(&mut content[s * wd..][..wd], &r);
                            }
                            for d in rets {
                                changed |= or(&mut pts[d.0 as usize * wd..][..wd], &r);
                            }
                            if sink {
                                changed |= or(&mut uset, &r);
                            }
                        }
                    }
                    _ => {
                        // address arithmetic, copies, selects: a result may point where an
                        // operand does
                        uses_defs(i, &mut us, &mut ds);
                        let mut r = vec![0u64; wd];
                        for u in &us {
                            for w in 0..wd {
                                r[w] |= pts[u.0 as usize * wd + w];
                            }
                        }
                        if !empty(&r) {
                            for d in &ds {
                                changed |= or(&mut pts[d.0 as usize * wd..][..wd], &r);
                            }
                        }
                    }
                }
            }
        }
    }
    // blocks touching each slot (through any vreg that may point into it), and writing it
    let mut touched: Vec<Vec<u32>> = vec![Vec::new(); ns];
    let mut written: Vec<Vec<u32>> = vec![Vec::new(); ns];
    for (bi, b) in f.blocks.iter().enumerate() {
        if !seen_g[bi] {
            continue;
        }
        let mut mark = vec![false; ns];
        let mut wmark = vec![false; ns];
        for i in &b.insts {
            // memory this instruction may write (a callee: all it reaches)
            let targets: Vec<VReg> = match i {
                Inst::Store(_, base, ..) | Inst::VStore(base, ..) | Inst::AtomicStore(_, _, base, _) | Inst::AtomicRmw(_, _, _, _, base, _) | Inst::AtomicCas(_, _, _, _, base, _, _) => vec![*base],
                Inst::Copy(dst, ..) => vec![*dst],
                Inst::Call(_, args, _) => args.clone(),
                _ => Vec::new(),
            };
            if !targets.is_empty() {
                let mut r = vec![0u64; wd];
                for t in &targets {
                    for w in 0..wd {
                        r[w] |= pts[t.0 as usize * wd + w];
                    }
                }
                if matches!(i, Inst::Call(..)) {
                    let mut grow = true;
                    while grow {
                        grow = false;
                        for s in bits(&r.clone()) {
                            grow |= or(&mut r, &content[s * wd..][..wd]);
                        }
                    }
                }
                for s in bits(&r) {
                    wmark[s] = true;
                }
            }
            uses_defs(i, &mut us, &mut ds);
            for v in us.iter().chain(ds.iter()) {
                for s in bits(&pts[v.0 as usize * wd..][..wd]) {
                    mark[s] = true;
                }
            }
        }
        term_uses(&b.term, &mut us);
        for v in &us {
            for s in bits(&pts[v.0 as usize * wd..][..wd]) {
                mark[s] = true;
            }
        }
        for s in 0..ns {
            if mark[s] {
                touched[s].push(bi as u32);
            }
            if wmark[s] {
                written[s].push(bi as u32);
            }
        }
    }
    mark("points-to");
    // vreg liveness, per vreg: from the blocks where it is used before any definition of it in
    // the block (gen), back through predecessors that do not define it (kill). Each vreg's bit
    // of the backward dataflow is independent of the others', so a walk per vreg is that
    // dataflow's answer for it, at the cost of its live range rather than blocks x vregs
    // (a 9555-expression async fn: 88k blocks x 78k vregs per suspension point).
    let mut gen_in: Vec<Vec<u32>> = vec![Vec::new(); nv];
    let mut defs_in: Vec<Vec<u32>> = vec![Vec::new(); nv];
    let mut used_in: Vec<Vec<u32>> = vec![Vec::new(); nv];
    {
        // the block that last defined each vreg (u32::MAX: none yet)
        let mut def_mark = vec![u32::MAX; nv];
        for (bi, b) in f.blocks.iter().enumerate() {
            let bi = bi as u32;
            let mut use_v = |x: usize, def_mark: &[u32]| {
                if used_in[x].last() != Some(&bi) {
                    used_in[x].push(bi);
                }
                if def_mark[x] != bi && gen_in[x].last() != Some(&bi) {
                    gen_in[x].push(bi);
                }
            };
            for i in &b.insts {
                uses_defs(i, &mut us, &mut ds);
                for u in &us {
                    use_v(u.0 as usize, &def_mark);
                }
                for d in &ds {
                    let x = d.0 as usize;
                    def_mark[x] = bi;
                    if defs_in[x].last() != Some(&bi) {
                        defs_in[x].push(bi);
                    }
                }
            }
            term_uses(&b.term, &mut us);
            for u in &us {
                use_v(u.0 as usize, &def_mark);
            }
        }
    }
    // the edges liveness flows back along: the terminators' and each suspension point's Pending
    // return to its resume and cancel blocks
    let mut susp_to: Vec<Vec<u32>> = vec![Vec::new(); nb];
    for &(pend, resume, cancel) in &c.suspends {
        susp_to[pend as usize].push(resume);
        susp_to[pend as usize].push(cancel);
    }
    let mut lpreds: Vec<Vec<u32>> = vec![Vec::new(); nb];
    for (bi, b) in f.blocks.iter().enumerate() {
        for t in b.term.succs().into_iter().chain(susp_to[bi].iter().copied()) {
            if lpreds[t as usize].last() != Some(&(bi as u32)) {
                lpreds[t as usize].push(bi as u32);
            }
        }
    }
    let branch_of: Vec<Option<(u32, u32)>> = f.blocks.iter().map(|b| match b.term { Term::Branch(_, y, n) => Some((y, n)), _ => None }).collect();
    let mut walk_mark = vec![0u32; nb];
    let mut walk_epoch = 0u32;
    let mut walk_stack: Vec<u32> = Vec::new();
    // the blocks where `v` is live on entry, given to `hit`; with a suspension point's view
    // (`seen`: the blocks reached from its resume, `known`: the branches its flag state decides),
    // as the dataflow from that point computes it: unseen blocks hold nothing live
    let mut live_walk = |v: usize, seen: Option<&[bool]>, known: Option<&[Option<bool>]>, hit: &mut dyn FnMut(u32)| {
        walk_epoch += 1;
        let epoch = walk_epoch;
        walk_stack.clear();
        for &b in &gen_in[v] {
            if seen.map_or(true, |s| s[b as usize]) && walk_mark[b as usize] != epoch {
                walk_mark[b as usize] = epoch;
                walk_stack.push(b);
            }
        }
        while let Some(b) = walk_stack.pop() {
            hit(b);
            for &p in &lpreds[b as usize] {
                let pu = p as usize;
                if walk_mark[pu] == epoch || seen.is_some_and(|s| !s[pu]) {
                    continue;
                }
                if let (Some(t), Some((y, n))) = (known.and_then(|k| k[pu]), branch_of[pu]) {
                    if (if t { y } else { n }) != b && !susp_to[pu].contains(&b) {
                        continue;
                    }
                }
                if defs_in[v].contains(&p) {
                    continue;
                }
                walk_mark[pu] = epoch;
                walk_stack.push(p);
            }
        }
    };
    // which vregs can be live at each suspension point's resume or cancel block: live there
    // with every branch open and every block seen (a point's own view only removes paths)
    let mut rc_points: Vec<Vec<usize>> = vec![Vec::new(); nb];
    for (k, &(_, resume, cancel)) in c.suspends.iter().enumerate() {
        rc_points[resume as usize].push(k);
        if cancel != resume {
            rc_points[cancel as usize].push(k);
        }
    }
    let mut cands: Vec<Vec<usize>> = vec![Vec::new(); c.suspends.len()];
    for v in 0..nv {
        live_walk(v, None, None, &mut |b| for &k in &rc_points[b as usize] {
            if cands[k].last() != Some(&v) {
                cands[k].push(v);
            }
        });
    }
    let mut preds: Vec<Vec<u32>> = vec![Vec::new(); nb];
    for (bi, b) in f.blocks.iter().enumerate() {
        for t in b.term.succs() {
            preds[t as usize].push(bi as u32);
        }
    }
    let is_param = |v: usize| f.params.iter().any(|p| p.0 as usize == v);
    // the slot of each awaited future
    let mut await_slot: Vec<Option<usize>> = vec![None; ns];
    for sp in &await_spans {
        if let Some(s) = slot_defs[sp.slot.0 as usize] {
            await_slot[s as usize] = Some(sp.point);
        }
    }
    // what each suspension point saves (rustc: storage-live and maybe-initialized or borrowed):
    // the slots a live pointer (other than the slot's own address, made again on resume) may
    // point into, the escaped ones touched before it, the ones written before it whose address
    // is used after it, and what their memory may point to
    // a slot's contents are needed after a point when some path from it reads them before
    // overwriting them whole (a call's result slot, a copy of the slot's size into it): per
    // block, the slots read before such a write (gen) and the ones written whole first (kill)
    let mut sgen = vec![0u64; nb * wd];
    let mut skill = vec![0u64; nb * wd];
    {
        let own = |v: &VReg| match slot_defs[v.0 as usize] {
            Some(s) if !other_def[v.0 as usize] => Some(s as usize),
            _ => None,
        };
        let reach_content = |start: Vec<u64>| -> Vec<u64> {
            let mut r = start;
            let mut grow = true;
            while grow {
                grow = false;
                for s in bits(&r.clone()) {
                    for w in 0..wd {
                        let n = r[w] | content[s * wd + w];
                        if n != r[w] {
                            r[w] = n;
                            grow = true;
                        }
                    }
                }
            }
            r
        };
        for (bi, b) in f.blocks.iter().enumerate() {
            if !seen_g[bi] {
                continue;
            }
            let mut g = vec![0u64; wd];
            let mut k = vec![0u64; wd];
            for i in b.insts.iter().rev() {
                let mut reads = vec![0u64; wd];
                let mut whole: Option<usize> = None;
                let p = |v: &VReg| pts[v.0 as usize * wd..][..wd].to_vec();
                match i {
                    Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _) | Inst::AtomicLoad(_, _, _, base) | Inst::AtomicRmw(_, _, _, _, base, _) | Inst::AtomicCas(_, _, _, _, base, _, _) => reads = p(base),
                    Inst::Copy(dst, src, n) => {
                        reads = p(src);
                        if let Some(s) = own(dst) {
                            if *n >= f.slots[s].size {
                                whole = Some(s);
                            }
                        }
                    }
                    Inst::Call(_, args, _) => {
                        let mut r = vec![0u64; wd];
                        for a in args {
                            if c.call_sret.contains(a) {
                                if let Some(s) = own(a) {
                                    whole = Some(s);
                                    continue;
                                }
                            }
                            let pa = p(a);
                            for w in 0..wd {
                                r[w] |= pa[w];
                            }
                        }
                        reads = reach_content(r);
                    }
                    _ => {}
                }
                if let Some(s) = whole {
                    k[s / 64] |= 1 << (s % 64);
                    g[s / 64] &= !(1 << (s % 64));
                }
                for w in 0..wd {
                    g[w] |= reads[w];
                    k[w] &= !reads[w];
                }
            }
            sgen[bi * wd..(bi + 1) * wd].copy_from_slice(&g);
            skill[bi * wd..(bi + 1) * wd].copy_from_slice(&k);
        }
    }
    // the least fixpoint of live_in[b] = gen[b] | (union of its successors' live_in & !kill[b]) over
    // the blocks `seen`, on a worklist: a block is queued at most once at a time, only blocks with
    // something of their own start queued (the others stay empty until a successor's live-in
    // grows), and a block whose live-in grows queues its predecessors again (lpreds: every edge, a
    // superset under `known`). A reverse sweep of every block per change did not finish on a
    // coroutine of ~180k blocks (relax PR #96)
    let exposed_from = |seen: &[bool], known: &[Option<bool>]| -> Vec<u64> {
        let mut live_in = vec![0u64; nb * wd];
        let mut in_work = vec![false; nb];
        let mut work: Vec<u32> = Vec::new();
        for bi in 0..nb {
            if seen[bi] && sgen[bi * wd..(bi + 1) * wd].iter().any(|w| *w != 0) {
                in_work[bi] = true;
                work.push(bi as u32);
            }
        }
        let mut out = vec![0u64; wd];
        while let Some(b) = work.pop() {
            let bi = b as usize;
            in_work[bi] = false;
            out.fill(0);
            let mut gather = |t: u32| {
                for w in 0..wd {
                    out[w] |= live_in[t as usize * wd + w];
                }
            };
            match (known[bi], &f.blocks[bi].term) {
                (Some(t), Term::Branch(_, y, n)) => gather(if t { *y } else { *n }),
                (_, t) => t.succs().for_each(&mut gather),
            }
            susp_to[bi].iter().for_each(|&t| gather(t));
            let mut grew = false;
            for w in 0..wd {
                let v = sgen[bi * wd + w] | (out[w] & !skill[bi * wd + w]);
                if v != live_in[bi * wd + w] {
                    live_in[bi * wd + w] = v;
                    grew = true;
                }
            }
            if grew {
                for &p in &lpreds[bi] {
                    let p = p as usize;
                    if seen[p] && !in_work[p] {
                        in_work[p] = true;
                        work.push(p as u32);
                    }
                }
            }
        }
        live_in
    };
    let mut saved_at: Vec<Vec<usize>> = vec![Vec::new(); ns];
    let mut live_at: Vec<Vec<VReg>> = Vec::new();
    // flags whose value a suspension point knows: set again on resume instead of saved
    let mut const_at: Vec<Vec<(VReg, i64)>> = Vec::new();
    let reach = |from: &[u32], back: bool| -> Vec<bool> {
        let mut seen = vec![false; nb];
        let mut stack: Vec<u32> = from.to_vec();
        for b in from {
            seen[*b as usize] = true;
        }
        while let Some(b) = stack.pop() {
            let next: Vec<u32> = if back { preds[b as usize].clone() } else { f.blocks[b as usize].term.succs().into_iter().collect() };
            for n in next {
                if !seen[n as usize] {
                    seen[n as usize] = true;
                    stack.push(n);
                }
            }
        }
        seen
    };
    mark("gen/kill");
    // rustc's StorageDead: once a slot's storage has ended (its local's scope, its temporary's
    // statement), every borrow of it has too, and what still points into it is never used again;
    // only lowering's own values reach it after that, through its address and offsets from it.
    // `direct`: the slot a vreg holds such an address in (NO_SLOT; MANY: any of its points-to
    // set). `alive_in`: per block, the marked slots touched through one since their storage last
    // ended, on some path to it (a may-dataflow from the entry, along the suspension edges too)
    const NO_SLOT: u32 = u32::MAX;
    const MANY: u32 = u32::MAX - 1;
    let marked_list: Vec<usize> = (0..ns).filter(|s| marked[*s]).collect();
    let mut midx = vec![usize::MAX; ns];
    for (j, &s) in marked_list.iter().enumerate() {
        midx[s] = j;
    }
    let mw = (marked_list.len() + 63) / 64;
    let mut direct = vec![NO_SLOT; if marked_list.is_empty() { 0 } else { nv }];
    let mut alive_in = vec![0u64; nb * mw];
    if !marked_list.is_empty() {
        let join = |x: &mut u32, y: u32| -> bool {
            if y == NO_SLOT || *x == y || *x == MANY {
                return false;
            }
            *x = if *x == NO_SLOT { y } else { MANY };
            true
        };
        let mut grow = true;
        while grow {
            grow = false;
            for b in &f.blocks {
                for i in &b.insts {
                    let (d, a, x) = match *i {
                        Inst::SlotAddr(d, s) => {
                            grow |= join(&mut direct[d.0 as usize], s);
                            continue;
                        }
                        Inst::Mov(d, a) => (d, a, None),
                        Inst::IBinI(_, it, d, a, _) if it.bits as u32 >= ptr_bytes * 8 => (d, a, None),
                        Inst::IBin(_, it, d, a, x) if it.bits as u32 >= ptr_bytes * 8 => (d, a, Some(x)),
                        Inst::Sel(d, _, a, x) => (d, a, Some(x)),
                        _ => continue,
                    };
                    let y = direct[a.0 as usize];
                    grow |= join(&mut direct[d.0 as usize], y);
                    if let Some(x) = x {
                        let y = direct[x.0 as usize];
                        grow |= join(&mut direct[d.0 as usize], y);
                    }
                }
            }
        }
        // per block: the marked slots whose last event in it is a touch (gen) or an end (kill)
        fn ev(on: &mut [u64], off: &mut [u64], j: usize) {
            on[j / 64] |= 1 << (j % 64);
            off[j / 64] &= !(1 << (j % 64));
        }
        let mut bgen = vec![0u64; nb * mw];
        let mut bkill = vec![0u64; nb * mw];
        for (bi, b) in f.blocks.iter().enumerate() {
            let (g, kl) = (&mut bgen[bi * mw..][..mw], &mut bkill[bi * mw..][..mw]);
            let touch = |v: VReg, g: &mut [u64], kl: &mut [u64]| match direct[v.0 as usize] {
                NO_SLOT => {}
                MANY => {
                    for s in bits(&pts[v.0 as usize * wd..][..wd]) {
                        if midx[s] != usize::MAX {
                            ev(g, kl, midx[s]);
                        }
                    }
                }
                s => {
                    if midx[s as usize] != usize::MAX {
                        ev(g, kl, midx[s as usize]);
                    }
                }
            };
            let de = &dead_at[bi];
            let mut e = 0;
            for (k, i) in b.insts.iter().enumerate() {
                while e < de.len() && de[e].0 <= k {
                    ev(kl, g, midx[de[e].1 as usize]);
                    e += 1;
                }
                if let Inst::SlotAddr(_, s) = i {
                    if midx[*s as usize] != usize::MAX {
                        ev(g, kl, midx[*s as usize]);
                    }
                }
                uses_defs(i, &mut us, &mut ds);
                for u in &us {
                    touch(*u, g, kl);
                }
            }
            for &(_, s) in &de[e..] {
                ev(kl, g, midx[s as usize]);
            }
            term_uses(&b.term, &mut us);
            for u in &us {
                touch(*u, g, kl);
            }
        }
        let mut out = vec![0u64; nb * mw];
        let mut queued = vec![true; nb];
        let mut work: Vec<usize> = (0..nb).rev().collect();
        let mut cur = vec![0u64; mw];
        while let Some(b) = work.pop() {
            queued[b] = false;
            for w in 0..mw {
                cur[w] = (alive_in[b * mw + w] & !bkill[b * mw + w]) | bgen[b * mw + w];
            }
            if cur[..] == out[b * mw..][..mw] {
                continue;
            }
            out[b * mw..][..mw].copy_from_slice(&cur);
            for t in f.blocks[b].term.succs().into_iter().chain(susp_to[b].iter().copied()) {
                let t = t as usize;
                if or(&mut alive_in[t * mw..][..mw], &cur) && !queued[t] {
                    queued[t] = true;
                    work.push(t);
                }
            }
        }
    }
    mark("storage");
    // RELAX_CORO_TRACE=2: why each slot is saved at each point (3: slots of 1 MB and more)
    let coro_why = coro_trace_level();
    for (k, &(pend, resume, cancel)) in c.suspends.iter().enumerate() {
        let mut vs = Vec::new();
        let mut sv = vec![0u64; wd];
        let mut own_addr = vec![false; ns];
        let st: Option<Vec<i64>> = if seen_g[pend as usize] && cp.nt > 0 { Some(inn_g[pend as usize * cp.nt..(pend as usize + 1) * cp.nt].to_vec()) } else { None };
        let (seen_k, known_k, _) = cp.run(f, &[(resume, st.as_deref()), (cancel, st.as_deref())]);
        // the vregs live at its resume or cancel block in this point's view
        let mut live_rc = vec![0u64; (nv + 63) / 64];
        for &v in &cands[k] {
            let mut live = false;
            live_walk(v, Some(&seen_k), Some(&known_k), &mut |b| live |= b == resume || b == cancel);
            if live {
                live_rc[v / 64] |= 1 << (v % 64);
            }
        }
        if coro_verify() {
            dense_live_check(f, c, nv, &seen_k, &known_k, resume, cancel, &live_rc);
        }
        let exposed = exposed_from(&seen_k, &known_k);
        let mut consts = Vec::new();
        for v in 0..nv {
            let known_val = match (&st, cp.idx[v]) {
                (Some(st), x) if x != usize::MAX && st[x] != CF_ANY && st[x] != CF_UNSEEN => Some(st[x]),
                _ => None,
            };
            if let Some(x) = known_val {
                if used_in[v].iter().any(|b| seen_k[*b as usize]) {
                    consts.push((VReg(v as u32), x));
                }
                continue;
            }
            if live_rc[v / 64] & (1 << (v % 64)) != 0 && !is_param(v) {
                vs.push(VReg(v as u32));
                match slot_defs[v] {
                    Some(s) if !other_def[v] => own_addr[s as usize] = true,
                    _ => {
                        for w in 0..wd {
                            sv[w] |= pts[v * wd + w];
                        }
                    }
                }
            }
        }
        // the marked slots whose storage ended on every path here and that no value live across
        // the point reaches directly: not saved (what still points into them is a borrow that
        // ended with them)
        let mut dead_here = vec![0u64; if marked_list.is_empty() { 0 } else { wd }];
        if !marked_list.is_empty() {
            let mut reached = vec![0u64; wd];
            for v in &vs {
                match direct[v.0 as usize] {
                    NO_SLOT => {}
                    MANY => {
                        let _ = or(&mut reached, &pts[v.0 as usize * wd..][..wd]);
                    }
                    s => reached[s as usize / 64] |= 1 << (s % 64),
                }
            }
            let a = &alive_in[pend as usize * mw..][..mw];
            for (j, &s) in marked_list.iter().enumerate() {
                if a[j / 64] & (1 << (j % 64)) == 0 && reached[s / 64] & (1 << (s % 64)) == 0 {
                    dead_here[s / 64] |= 1 << (s % 64);
                }
            }
        }
        let drop_dead = |sv: &mut [u64], how: &str| {
            for s in bits(&dead_here) {
                if sv[s / 64] & (1 << (s % 64)) != 0 {
                    sv[s / 64] &= !(1 << (s % 64));
                    if coro_why == 2 {
                        eprintln!("coro {:?} point {} slot {} size {}: not saved, its storage ended ({})", c.ct, k, s, f.slots[s].size, how);
                    }
                }
            }
        };
        // the suspension is at the start of `pend`: what runs before it are its predecessors
        let before = reach(&preds[pend as usize].clone(), true);
        for s in 0..ns {
            let written_before = written[s].iter().any(|b| before[*b as usize]);
            let touched_before = touched[s].iter().any(|b| before[*b as usize]);
            let escaped = uset[s / 64] & (1 << (s % 64)) != 0;
            let read_after = (exposed[resume as usize * wd + s / 64] | exposed[cancel as usize * wd + s / 64]) & (1 << (s % 64)) != 0;
            if (escaped && touched_before) || (written_before && read_after) {
                sv[s / 64] |= 1 << (s % 64);
            }
            if (coro_why == 2 || (coro_why == 3 && f.slots[s].size >= 1 << 20)) && (touched_before || written_before) {
                eprintln!("coro {:?} point {} slot {} size {}: written_before {} touched_before {} escaped {} read_after {} (written in {:?}, touched in {:?}; pend b{} resume b{} cancel b{}; gen in {:?} kill in {:?}; seen from resume: {:?})", c.ct, k, s, f.slots[s].size, written_before, touched_before, escaped, read_after, written[s], touched[s], pend, resume, cancel,
                    (0..nb).filter(|b| sgen[b * wd + s / 64] & (1 << (s % 64)) != 0).collect::<Vec<_>>(), (0..nb).filter(|b| skill[b * wd + s / 64] & (1 << (s % 64)) != 0).collect::<Vec<_>>(), (0..nb).filter(|b| seen_k[*b]).collect::<Vec<_>>());
                if f.slots[s].size >= 1 << 20 || coro_why == 2 { for &bi in written[s].iter().chain(touched[s].iter()).take(6) { eprintln!("  b{}: {:?} -> {:?}", bi, f.blocks[bi as usize].insts.iter().filter(|i| format!("{:?}", i).contains("Call") || format!("{:?}", i).contains("SlotAddr")).take(12).collect::<Vec<_>>(), f.blocks[bi as usize].term); } }
            }
        }
        drop_dead(&mut sv, "saved for itself");
        let mut grow = true;
        while grow {
            grow = false;
            for s in bits(&sv.clone()) {
                grow |= or(&mut sv, &content[s * wd..][..wd]);
            }
        }
        drop_dead(&mut sv, "a saved slot holds its address");
        for s in bits(&sv) {
            saved_at[s].push(k);
        }
        live_at.push(vs);
        const_at.push(consts);
    }
    mark("per-suspension");
    if tr {
        eprintln!("coro-transform\tblocks {} vregs {} slots {} suspends {} insts {}\t{}", nb, nv, ns, c.suspends.len(), f.blocks.iter().map(|b| b.insts.len()).sum::<usize>(),
            t_ph.iter().map(|(n, t)| format!("{} {:.0}", n, t)).collect::<Vec<_>>().join(", "));
    }
    // an awaited future is used only between its creation and its drop, around its own
    // suspension point; its poll's result is dead at it
    for s in 0..ns {
        if let Some(k) = await_slot[s] {
            saved_at[s] = vec![k];
        }
    }
    for &(lo, hi, k) in &c.poll_scratch {
        for s in lo..hi.min(ns as u32) {
            saved_at[s as usize].retain(|x| *x != k);
        }
    }
    // the frame's provenance: what a layout so far sized of what is saved
    let mut deps: Vec<TyId> = Vec::new();
    for (s, d) in partial {
        if saved_at.get(*s as usize).is_some_and(|k| !k.is_empty()) {
            for t in d {
                if !deps.contains(t) { deps.push(*t); }
            }
        }
    }
    // a vreg live across a point that only ever holds one saved slot's address is made again
    let remat = |v: usize| -> Option<u32> {
        match slot_defs[v] {
            Some(s) if !other_def[v] => Some(s),
            _ => None,
        }
    };
    // a vreg holding a parameter plus a constant (a capture's address in the state) is made
    // again on resume too
    let mut ndefs = vec![0u32; nv];
    let mut konst: Vec<Option<i64>> = vec![None; nv];
    for b in &f.blocks {
        for i in &b.insts {
            uses_defs(i, &mut us, &mut ds);
            for d in &ds {
                ndefs[d.0 as usize] += 1;
            }
            if let Inst::Iconst(d, x) = i {
                konst[d.0 as usize] = Some(*x);
            }
        }
    }
    let mut param_off: Vec<Option<(VReg, i64)>> = vec![None; nv];
    for b in &f.blocks {
        for i in &b.insts {
            let k1 = |x: &VReg| if ndefs[x.0 as usize] == 1 { konst[x.0 as usize] } else { None };
            let r = match i {
                Inst::Mov(d, p) if is_param(p.0 as usize) => Some((*d, *p, 0)),
                Inst::IBinI(IOp::Add, it, d, p, x) if it.bits == 64 && is_param(p.0 as usize) => Some((*d, *p, *x)),
                Inst::IBin(IOp::Add, it, d, p, k) if it.bits == 64 && is_param(p.0 as usize) && k1(k).is_some() => Some((*d, *p, k1(k).unwrap())),
                Inst::IBin(IOp::Add, it, d, k, p) if it.bits == 64 && is_param(p.0 as usize) && k1(k).is_some() => Some((*d, *p, k1(k).unwrap())),
                _ => None,
            };
            if let Some((d, p, x)) = r {
                if ndefs[d.0 as usize] == 1 && (i32::MIN as i64..=i32::MAX as i64).contains(&x) {
                    param_off[d.0 as usize] = Some((p, x));
                }
            }
        }
    }
    // rustc's eligibility (coroutine_saved_local_eligibility): a slot saved at one suspension
    // point only goes to that point's variant, unless its storage is live together with a slot
    // of another variant (then the one with more such conflicts is promoted); slots saved at
    // several points are promoted. An awaited future is excluded from `cand` on the invariant
    // maintained by `lower_await`: it is stored immediately before `head`, dropped on Ready
    // before its Ready payload is copied into a fresh slot (and dropped on cancel/unwind), so
    // no slot of another variant is live or accessed during its live span (verified below).
    let nk = c.suspends.len();
    let mut variant_of: Vec<Option<usize>> = vec![None; ns];
    for s in 0..ns {
        if saved_at[s].len() == 1 || (await_slot[s].is_some() && !saved_at[s].is_empty()) {
            variant_of[s] = Some(saved_at[s][0]);
        }
    }
    let cand: Vec<usize> = (0..ns).filter(|&s| variant_of[s].is_some() && await_slot[s].is_none()).collect();
    if cand.len() > 1 {
        let mut vsucc: Vec<Vec<u32>> = f.blocks.iter().map(|b| b.term.succs().into_iter().collect()).collect();
        for &(pend, resume, cancel) in &c.suspends {
            vsucc[pend as usize].push(resume);
            vsucc[pend as usize].push(cancel);
        }
        let mut vpred: Vec<Vec<u32>> = vec![Vec::new(); nb];
        for (bi, ss) in vsucc.iter().enumerate() {
            for &t in ss {
                vpred[t as usize].push(bi as u32);
            }
        }
        let closure = |from: &[u32], next: &Vec<Vec<u32>>| -> Vec<bool> {
            let mut seen = vec![false; nb];
            let mut stack = from.to_vec();
            for b in from {
                seen[*b as usize] = true;
            }
            while let Some(b) = stack.pop() {
                for &n in &next[b as usize] {
                    if !seen[n as usize] {
                        seen[n as usize] = true;
                        stack.push(n);
                    }
                }
            }
            seen
        };
        // blocks where a slot's contents may be live: after a write, before an access
        let live: Vec<Vec<bool>> = cand
            .iter()
            .map(|&s| {
                let w = closure(&written[s], &vsucc);
                let r = closure(&touched[s], &vpred);
                (0..nb).map(|b| w[b] && r[b]).collect()
            })
            .collect();
        let n = cand.len();
        let mut conflict = vec![vec![false; n]; n];
        let mut count = vec![0usize; n];
        for i in 0..n {
            for j in i + 1..n {
                if variant_of[cand[i]] != variant_of[cand[j]] && (0..nb).any(|b| live[i][b] && live[j][b]) {
                    conflict[i][j] = true;
                    conflict[j][i] = true;
                    count[i] += 1;
                    count[j] += 1;
                }
            }
        }
        let mut promoted = vec![false; n];
        for i in 0..n {
            if promoted[i] {
                continue;
            }
            for j in 0..n {
                if conflict[i][j] && !promoted[j] && !promoted[i] {
                    let r = if count[i] > count[j] { i } else { j };
                    promoted[r] = true;
                }
            }
        }
        for i in 0..n {
            if promoted[i] {
                variant_of[cand[i]] = None;
            }
        }
    }
    // layout (offsets from the coroutine's start): the upvars and state word, the promoted
    // slots by decreasing alignment, then the variants overlapping, each by increasing
    // alignment (rustc: univariant of the prefix, StructKind::Prefixed for the variants)
    let mut align = 1u32;
    let mut slot_off: Vec<Option<u32>> = vec![None; ns];
    let mut off = c.up_size;
    let mut promoted: Vec<usize> = (0..ns).filter(|&s| !saved_at[s].is_empty() && variant_of[s].is_none()).collect();
    promoted.sort_unstable_by_key(|&s| (std::cmp::Reverse(f.slots[s].align.max(1)), s));
    for s in promoted {
        let a = f.slots[s].align.max(1);
        align = align.max(a);
        off = (off + a - 1) / a * a;
        slot_off[s] = Some(off);
        off += f.slots[s].size;
    }
    // variant items: (slot or vreg cell, size, align)
    let mut items: Vec<Vec<(Option<usize>, Option<VReg>, u32, u32)>> = vec![Vec::new(); nk];
    for s in 0..ns {
        if let Some(k) = variant_of[s] {
            if k < nk {
                items[k].push((Some(s), None, f.slots[s].size, f.slots[s].align.max(1)));
            }
        }
    }
    // how a saved value is stored: as narrow as every definition of it allows (a byte loaded,
    // a flag) -- rustc saves the local, of its type's size
    let mut width: Vec<Option<(u8, bool)>> = vec![None; nv];
    let mut wide = vec![false; nv];
    for b in &f.blocks {
        for i in &b.insts {
            uses_defs(i, &mut us, &mut ds);
            let w = match i {
                Inst::Load(Mem::Int(n, sg), ..) => Some((*n, *sg)),
                Inst::Iconst(_, x) if (0..256).contains(x) => Some((1, false)),
                Inst::Iconst(_, x) if (0..65536).contains(x) => Some((2, false)),
                Inst::Iconst(_, x) if (0..1 << 32).contains(x) => Some((4, false)),
                Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) => Some((1, false)),
                // narrow integers are kept extended in registers
                Inst::IBin(_, it, ..) | Inst::IBinI(_, it, ..) | Inst::INeg(it, ..) | Inst::INot(it, ..) | Inst::Conv(relax_backend::rir::Conv::IntToInt(it), ..) if it.bits < 64 => Some((((it.bits + 7) / 8).max(1) as u8, it.signed)),
                _ => None,
            };
            for d in &ds {
                let d = d.0 as usize;
                match (w, width[d]) {
                    (None, _) => wide[d] = true,
                    (Some(a), None) => width[d] = Some(a),
                    (Some(a), Some(b)) => {
                        if a.1 != b.1 && a.0 < 8 && b.0 < 8 {
                            wide[d] = true;
                        }
                        width[d] = Some((a.0.max(b.0), a.1 || b.1));
                    }
                }
            }
        }
    }
    let classes = f.vregs.clone();
    let cell_mem = |v: VReg| -> (Mem, u32) {
        let x = v.0 as usize;
        match classes[x] {
            Cls::V128 => (Mem::Int(8, false), 16),
            Cls::F32 => (Mem::F32, 4),
            Cls::F64 => (Mem::F64, 8),
            _ => match width[x] {
                Some((n, sg)) if !wide[x] && n < 8 => (Mem::Int(n, sg), n as u32),
                _ => (Mem::Int(8, false), 8),
            },
        }
    };
    for k in 0..nk {
        for &v in &live_at[k] {
            if remat(v.0 as usize).is_some() || param_off[v.0 as usize].is_some() {
                continue;
            }
            let sz = cell_mem(v).1;
            items[k].push((None, Some(v), sz, sz));
        }
    }
    let mut cell: Vec<Vec<(VReg, u32)>> = vec![Vec::new(); nk];
    let mut end = off;
    for k in 0..nk {
        items[k].sort_by_key(|x| x.3);
        let mut o = off;
        for &(s, v, sz, a) in &items[k] {
            align = align.max(a);
            o = (o + a - 1) / a * a;
            match (s, v) {
                (Some(s), _) => slot_off[s] = Some(o),
                (_, Some(v)) => cell[k].push((v, o)),
                _ => {}
            }
            o += sz;
        }
        end = end.max(o);
    }
    let size = end;
    // RELAX_CORO_TRACE: the saved slots and values of each coroutine
    if coro_trace() {
        for s in 0..ns {
            if !saved_at[s].is_empty() {
                eprintln!("coro {:?} slot {} size {} saved at {:?} variant {:?} offset {:?}", c.ct, s, f.slots[s].size, saved_at[s], variant_of[s], slot_off[s]);
            }
        }
        for k in 0..nk {
            eprintln!("coro {:?} point {} values {:?}", c.ct, k, cell[k]);
        }
        eprintln!("coro {:?} end {} align {}", c.ct, size, align);
    }
    verify_await_slot_overlap(f, c, &await_spans, &seen_g, &slot_defs, &other_def, &pts, wd, &variant_of, &slot_off)?;
    let abs = |o: u32| o as i64;
    // saved slots live in the state
    for b in f.blocks.iter_mut() {
        for i in b.insts.iter_mut() {
            if let Inst::SlotAddr(d, sl) = *i {
                if let Some(o) = slot_off[sl as usize] {
                    *i = Inst::IBinI(IOp::Add, U64, d, c.env, abs(o));
                }
            }
        }
    }
    let pos0 = f.blocks[0].pos.first().copied().unwrap_or(0);
    let push = |b: &mut relax_backend::rir::Block, i: Inst| {
        b.insts.push(i);
        b.pos.push(pos0);
    };
    // suspensions: save the live values and the state before the Pending return; resuming or
    // cancelling restores them
    let mut resume_blocks = Vec::new();
    let mut cancel_blocks = Vec::new();
    for (k, &(pend, resume, cancel)) in c.suspends.iter().enumerate() {
        let mut pre = Vec::new();
        for &(v, o) in &cell[k] {
            pre.push(if f.vregs[v.0 as usize] == Cls::V128 { Inst::VStore(c.env, abs(o) as i32, v) } else { Inst::Store(cell_mem(v).0, c.env, abs(o) as i32, v) });
        }
        let st = f.vreg(Cls::I);
        pre.push(Inst::Iconst(st, k as i64 + 3));
        pre.push(Inst::Store(c.tag, c.env, c.frame_off, st));
        let pb = &mut f.blocks[pend as usize];
        let n = pre.len();
        let mut ins = pre;
        ins.extend(pb.insts.drain(..));
        pb.insts = ins;
        let mut ps = vec![pos0; n];
        ps.extend(pb.pos.drain(..));
        pb.pos = ps;
        for (target, list) in [(resume, &mut resume_blocks), (cancel, &mut cancel_blocks)] {
            let nbk = f.block();
            let mut b = relax_backend::rir::Block { insts: Vec::new(), pos: Vec::new(), term: Term::Jump(target), term_pos: pos0, count: -1.0 };
            for &(v, x) in &const_at[k] {
                push(&mut b, Inst::Iconst(v, x));
            }
            for &v in &live_at[k] {
                match remat(v.0 as usize) {
                    Some(s) => match slot_off[s as usize] {
                        Some(o) => push(&mut b, Inst::IBinI(IOp::Add, U64, v, c.env, abs(o))),
                        // not saved here: this poll's own stack slot
                        None => push(&mut b, Inst::SlotAddr(v, s)),
                    },
                    None if param_off[v.0 as usize].is_some() => {
                        let (p, x) = param_off[v.0 as usize].unwrap();
                        push(&mut b, Inst::IBinI(IOp::Add, U64, v, p, x));
                    }
                    None => {
                        if let Some(&(_, o)) = cell[k].iter().find(|x| x.0 == v) {
                            push(&mut b, if f.vregs[v.0 as usize] == Cls::V128 { Inst::VLoad(v, c.env, abs(o) as i32) } else { Inst::Load(cell_mem(v).0, v, c.env, abs(o) as i32) });
                        }
                    }
                }
            }
            f.blocks[nbk as usize] = b;
            list.push(nbk);
        }
    }
    // completion (every other return) and the end of a cancel: returned
    let susp_ret: Vec<u32> = c.suspends.iter().map(|x| x.0).collect();
    let mark_returned = |f: &mut Func, bi: usize| {
        let one = f.vreg(Cls::I);
        let b = &mut f.blocks[bi];
        b.insts.push(Inst::Iconst(one, 1));
        b.insts.push(Inst::Store(c.tag, c.env, c.frame_off, one));
        b.pos.push(pos0);
        b.pos.push(pos0);
    };
    for bi in 0..nb {
        if matches!(f.blocks[bi].term, Term::Ret(_)) && !susp_ret.contains(&(bi as u32)) && bi as u32 != c.pending_ret {
            mark_returned(f, bi);
        }
    }
    if let Some(ce) = c.cancel_end {
        mark_returned(f, ce as usize);
    }
    // the dispatcher becomes the entry; the old entry continues at `start`
    let start = f.block();
    let old = std::mem::replace(&mut f.blocks[0], relax_backend::rir::Block { insts: Vec::new(), pos: Vec::new(), term: Term::Unreachable, term_pos: pos0, count: -1.0 });
    f.blocks[start as usize] = old;
    for b in f.blocks.iter_mut() {
        b.term.map_succs(|t| if t == 0 { start } else { t });
    }
    let w = f.vreg(Cls::I);
    let not_started = f.block();
    let started = f.block();
    let begin = f.block();
    let not_done = f.block();
    let dispatch = f.block();
    push(&mut f.blocks[0], Inst::Load(c.tag, w, c.env, c.frame_off));
    let c0 = f.vreg(Cls::I);
    push(&mut f.blocks[0], Inst::ICmpI(Cond::Eq, false, c0, w, 0));
    f.blocks[0].term = Term::Branch(c0, not_started, started);
    // unresumed: dropped -> nothing to do here; polled -> run from the start
    f.blocks[not_started as usize].term = Term::Branch(c.cx, begin, c.pending_ret);
    {
        let running = f.vreg(Cls::I);
        let b = &mut f.blocks[begin as usize];
        push(b, Inst::Iconst(running, 2));
        push(b, Inst::Store(c.tag, c.env, c.frame_off, running));
        b.term = Term::Jump(start);
    }
    // returned: dropped -> nothing; polled -> panic
    let c1 = f.vreg(Cls::I);
    push(&mut f.blocks[started as usize], Inst::ICmpI(Cond::Eq, false, c1, w, 1));
    let done = f.block();
    f.blocks[started as usize].term = Term::Branch(c1, done, not_done);
    f.blocks[done as usize].term = Term::Branch(c.cx, c.after_done, c.pending_ret);
    // poisoned (a panic left it running): polled -> panic; dropped -> nothing (the unwinding
    // dropped what was live)
    let poisoned = f.block();
    let cz = f.vreg(Cls::I);
    push(&mut f.blocks[not_done as usize], Inst::ICmpI(Cond::Eq, false, cz, w, 2));
    f.blocks[not_done as usize].term = Term::Branch(cz, poisoned, dispatch);
    f.blocks[poisoned as usize].term = Term::Branch(c.cx, c.after_panic, c.pending_ret);
    // suspended at k: resume or cancel there
    let resume_d = f.block();
    let cancel_d = f.block();
    f.blocks[dispatch as usize].term = Term::Branch(c.cx, resume_d, cancel_d);
    for (head, list, running_mark) in [(resume_d, &resume_blocks, true), (cancel_d, &cancel_blocks, false)] {
        let mut cur = head;
        if running_mark {
            let r = f.vreg(Cls::I);
            push(&mut f.blocks[cur as usize], Inst::Iconst(r, 2));
            push(&mut f.blocks[cur as usize], Inst::Store(c.tag, c.env, c.frame_off, r));
        }
        for (k, &target) in list.iter().enumerate() {
            if k + 1 == list.len() {
                f.blocks[cur as usize].term = Term::Jump(target);
                break;
            }
            let ck = f.vreg(Cls::I);
            push(&mut f.blocks[cur as usize], Inst::ICmpI(Cond::Eq, false, ck, w, k as i64 + 3));
            let next = f.block();
            f.blocks[cur as usize].term = Term::Branch(ck, target, next);
            cur = next;
        }
        if list.is_empty() {
            f.blocks[cur as usize].term = Term::Unreachable;
        }
    }
    for b in f.blocks.iter_mut() {
        while b.pos.len() < b.insts.len() {
            b.pos.push(pos0);
        }
    }
    // Hash the frame in layout order. Non-live targets have no local type
    // IDs here. Live reload additionally checks types within this session.
    let mut h = makepad_core_util::sha256::Sha256::new();
    h.update(b"relax-coroutine-layout-v1");
    h.update(&(nk as u64).to_le_bytes());
    h.update(&size.to_le_bytes());
    h.update(&align.to_le_bytes());
    h.update(&c.frame_off.to_le_bytes());
    h.update(&c.up_size.to_le_bytes());
    for (s, points) in saved_at.iter().enumerate() {
        if points.is_empty() { continue; }
        h.update(&(points.len() as u64).to_le_bytes());
        for &k in points { h.update(&(k as u64).to_le_bytes()); }
        h.update(&f.slots[s].size.to_le_bytes());
        h.update(&slot_off[s].unwrap_or(u32::MAX).to_le_bytes());
        let types = tys.0.get(&(s as u32)).map(Vec::as_slice).unwrap_or_default();
        h.update(&(types.len() as u64).to_le_bytes());
        for ty in types { h.update(&ty.0.to_le_bytes()); }
    }
    h.update(&0u64.to_le_bytes());
    for values in &cell {
        h.update(&(values.len() as u64).to_le_bytes());
        for &(v, off) in values {
            h.update(&off.to_le_bytes());
            h.update(&cell_mem(v).1.to_le_bytes());
            if let Some(ty) = tys.1.get(&v.0) {
                h.update(&[1]);
                h.update(&ty.0.to_le_bytes());
            } else {
                h.update(&[0]);
            }
        }
    }
    let shape = h.finish();
    Ok((size, align, shape, deps))
}

/// Integer constants of drop-flag-like vregs (every definition an `Iconst`) per block, forward
/// from given starts (rustc's drop elaboration knows these statically): which branches are
/// decided on the paths from there. A suspension point continues at its resume and cancel
/// blocks with its state.
/// Drop elaboration at compile time (rustc_mir_transform/src/elaborate_drops.rs over
/// rustc_mir_dataflow's MaybeInitializedPlaces / MaybeUninitializedPlaces). Lowering gives every
/// move path that needs one a drop flag (a vreg set to 0 at entry, 1 where the path is
/// initialized, 0 where it is moved out or dropped) and tests it at every drop; this decides
/// the tests statically. Per flag a forward analysis keeps "may be 0" (maybe uninitialized)
/// and "may be 1" (maybe initialized); the "any field moved" ladders of an open drop
/// (drop_tree_top: `Or` of field flags) are evaluated the same way. A test whose flag is
/// known (definitely initialized: an unconditional drop; definitely uninitialized: no drop)
/// becomes a jump; only "maybe" tests keep the flag (rustc's DropStyle Static / Dead /
/// Conditional, Open per field). Then the flag writes no remaining test reads are deleted,
/// so a flag lives only where it is maybe -- usually nowhere.
/// `flags`: the flag vregs (each initialized to 0 by an entry instruction). Not for
/// coroutine bodies (their suspension edges are outside the CFG: CoroFlags).
pub(super) fn elaborate_drop_flags(f: &mut Func, flags: &[VReg]) {
    use relax_backend::regalloc::{for_defs, for_uses, term_uses};
    if flags.is_empty() {
        return;
    }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    // tracked vregs: the flags and `Or`s of tracked vregs (ladders; within one block, after
    // their operands)
    let mut idx = vec![u32::MAX; nv];
    let mut nt = 0usize;
    for v in flags {
        if idx[v.0 as usize] == u32::MAX {
            idx[v.0 as usize] = nt as u32;
            nt += 1;
        }
    }
    for b in &f.blocks {
        for i in &b.insts {
            if let Inst::IBin(IOp::Or, _, d, a, c) = i {
                if idx[a.0 as usize] != u32::MAX && idx[c.0 as usize] != u32::MAX && idx[d.0 as usize] == u32::MAX {
                    idx[d.0 as usize] = nt as u32;
                    nt += 1;
                }
            }
        }
    }
    let w = (nt + 63) / 64;
    let get = |s: &[u64], k: usize| s[k / 64] >> (k % 64) & 1 != 0;
    let put = |s: &mut [u64], k: usize, on: bool| {
        if on {
            s[k / 64] |= 1 << (k % 64);
        } else {
            s[k / 64] &= !(1 << (k % 64));
        }
    };
    // state: [may0 words | may1 words]
    let transfer = |i: &Inst, st: &mut [u64]| {
        for_defs(i, |d| {
            let k = idx[d.0 as usize];
            if k == u32::MAX {
                return;
            }
            let k = k as usize;
            let (z, o) = match i {
                Inst::Iconst(_, 0) => (true, false),
                Inst::Iconst(_, 1) => (false, true),
                Inst::IBin(IOp::Or, _, _, a, c) if idx[a.0 as usize] != u32::MAX && idx[c.0 as usize] != u32::MAX => {
                    let (ka, kc) = (idx[a.0 as usize] as usize, idx[c.0 as usize] as usize);
                    (get(st, ka) && get(st, kc), get(st, w * 64 + ka) || get(st, w * 64 + kc))
                }
                _ => (true, true),
            };
            put(st, k, z);
            put(st, w * 64 + k, o);
        });
    };
    // reverse postorder
    let mut rpo = Vec::with_capacity(nb);
    {
        let mut seen = vec![false; nb];
        let mut stack: Vec<(u32, bool)> = vec![(0, false)];
        while let Some((b, done)) = stack.pop() {
            if done {
                rpo.push(b);
                continue;
            }
            if seen[b as usize] {
                continue;
            }
            seen[b as usize] = true;
            stack.push((b, true));
            for s in f.blocks[b as usize].term.succs() {
                if !seen[s as usize] {
                    stack.push((s, false));
                }
            }
        }
        rpo.reverse();
    }
    let reach_before: Vec<bool> = {
        let mut r = vec![false; nb];
        for &b in &rpo {
            r[b as usize] = true;
        }
        r
    };
    // forward: in-states, only feasible edges propagate (a known test takes one side)
    let sw = 2 * w;
    let mut inn = vec![0u64; nb * sw];
    let mut reached = vec![false; nb];
    reached[0] = true;
    for x in &mut inn[0..sw] {
        *x = !0;
    }
    let mut st = vec![0u64; sw];
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &rpo {
            let b = b as usize;
            if !reached[b] {
                continue;
            }
            st.copy_from_slice(&inn[b * sw..(b + 1) * sw]);
            for i in &f.blocks[b].insts {
                transfer(i, &mut st);
            }
            let flow = |s: u32, st: &[u64], inn: &mut [u64], reached: &mut [bool], changed: &mut bool| {
                let s = s as usize;
                let to = &mut inn[s * sw..(s + 1) * sw];
                let mut ch = !reached[s];
                reached[s] = true;
                for (t, x) in to.iter_mut().zip(st) {
                    let n = *t | *x;
                    ch |= n != *t;
                    *t = n;
                }
                *changed |= ch;
            };
            match f.blocks[b].term {
                Term::Branch(c, y, n) if idx[c.0 as usize] != u32::MAX => {
                    let k = idx[c.0 as usize] as usize;
                    let (z, o) = (get(&st, k), get(&st, w * 64 + k));
                    if o {
                        let mut sy = st.clone();
                        put(&mut sy, k, false);
                        flow(y, &sy, &mut inn, &mut reached, &mut changed);
                    }
                    if z {
                        let mut sn = st.clone();
                        put(&mut sn, w * 64 + k, false);
                        flow(n, &sn, &mut inn, &mut reached, &mut changed);
                    }
                }
                ref t => {
                    for s in t.succs() {
                        flow(s, &st, &mut inn, &mut reached, &mut changed);
                    }
                }
            }
        }
    }
    // decided tests become jumps
    for &b in &rpo {
        let b = b as usize;
        if !reached[b] {
            continue;
        }
        if let Term::Branch(c, y, n) = f.blocks[b].term {
            if idx[c.0 as usize] == u32::MAX {
                continue;
            }
            st.copy_from_slice(&inn[b * sw..(b + 1) * sw]);
            for i in &f.blocks[b].insts {
                transfer(i, &mut st);
            }
            let k = idx[c.0 as usize] as usize;
            match (get(&st, k), get(&st, w * 64 + k)) {
                (false, true) => f.blocks[b].term = Term::Jump(y),
                (true, false) => f.blocks[b].term = Term::Jump(n),
                _ => {}
            }
        }
    }
    // blocks only the decided tests reached: gone
    for b in 0..nb {
        if reach_before[b] && !reached[b] {
            let blk = &mut f.blocks[b];
            blk.insts.clear();
            blk.pos.clear();
            blk.term = Term::Unreachable;
        }
    }
    // backward liveness of the tracked vregs; writes of dead ones (flag sets, ladder `Or`s)
    // are deleted
    let mut live_in = vec![0u64; nb * w];
    let mut live = vec![0u64; w];
    let mut tu = Vec::new();
    let mut changed = true;
    while changed {
        changed = false;
        for &b in rpo.iter().rev() {
            let b = b as usize;
            if !reached[b] {
                continue;
            }
            for x in live.iter_mut() {
                *x = 0;
            }
            for s in f.blocks[b].term.succs() {
                for (l, x) in live.iter_mut().zip(&live_in[s as usize * w..(s as usize + 1) * w]) {
                    *l |= *x;
                }
            }
            term_uses(&f.blocks[b].term, &mut tu);
            for v in &tu {
                let k = idx[v.0 as usize];
                if k != u32::MAX {
                    put(&mut live, k as usize, true);
                }
            }
            for i in f.blocks[b].insts.iter().rev() {
                for_defs(i, |d| {
                    let k = idx[d.0 as usize];
                    if k != u32::MAX {
                        put(&mut live, k as usize, false);
                    }
                });
                for_uses(i, |v| {
                    let k = idx[v.0 as usize];
                    if k != u32::MAX {
                        put(&mut live, k as usize, true);
                    }
                });
            }
            let to = &mut live_in[b * w..(b + 1) * w];
            if to != &live[..] {
                to.copy_from_slice(&live);
                changed = true;
            }
        }
    }
    for &b in &rpo {
        let b = b as usize;
        if !reached[b] {
            continue;
        }
        for x in live.iter_mut() {
            *x = 0;
        }
        for s in f.blocks[b].term.succs() {
            for (l, x) in live.iter_mut().zip(&live_in[s as usize * w..(s as usize + 1) * w]) {
                *l |= *x;
            }
        }
        term_uses(&f.blocks[b].term, &mut tu);
        for v in &tu {
            let k = idx[v.0 as usize];
            if k != u32::MAX {
                put(&mut live, k as usize, true);
            }
        }
        let blk = &mut f.blocks[b];
        let mut keep = vec![true; blk.insts.len()];
        for (j, i) in blk.insts.iter().enumerate().rev() {
            let dead = match i {
                Inst::Iconst(d, _) | Inst::IBin(IOp::Or, _, d, _, _) => {
                    let k = idx[d.0 as usize];
                    k != u32::MAX && !get(&live, k as usize)
                }
                _ => false,
            };
            if dead {
                keep[j] = false;
                continue;
            }
            for_defs(i, |d| {
                let k = idx[d.0 as usize];
                if k != u32::MAX {
                    put(&mut live, k as usize, false);
                }
            });
            for_uses(i, |v| {
                let k = idx[v.0 as usize];
                if k != u32::MAX {
                    put(&mut live, k as usize, true);
                }
            });
        }
        if keep.iter().any(|k| !k) {
            let mut j = 0;
            blk.insts.retain(|_| {
                j += 1;
                keep[j - 1]
            });
            let mut j = 0;
            blk.pos.retain(|_| {
                j += 1;
                keep[j - 1]
            });
        }
    }
}

pub(super) struct CoroFlags {
    pub(super) idx: Vec<usize>,
    pub(super) nt: usize,
    /// per block, the resume and cancel blocks of the suspension points it is the Pending block of
    pub(super) susp_to: Vec<Vec<u32>>,
}

pub(super) const CF_UNSEEN: i64 = i64::MIN;

pub(super) const CF_ANY: i64 = i64::MIN + 1;

impl CoroFlags {
    pub(super) fn new(f: &Func, c: &Coro) -> CoroFlags {
        let nv = f.vregs.len();
        let mut susp_to: Vec<Vec<u32>> = vec![Vec::new(); f.blocks.len()];
        for &(pend, resume, cancel) in &c.suspends {
            susp_to[pend as usize].push(resume);
            susp_to[pend as usize].push(cancel);
        }
        let mut flaglike = vec![true; nv];
        let (mut us, mut ds) = (Vec::new(), Vec::new());
        for b in &f.blocks {
            for i in &b.insts {
                match i {
                    Inst::Iconst(_, x) if *x != CF_UNSEEN && *x != CF_ANY => {}
                    _ => {
                        relax_backend::regalloc::uses_defs(i, &mut us, &mut ds);
                        for d in &ds {
                            flaglike[d.0 as usize] = false;
                        }
                    }
                }
            }
        }
        for p in &f.params {
            flaglike[p.0 as usize] = false;
        }
        let mut idx = vec![usize::MAX; nv];
        let mut nt = 0;
        for v in 0..nv {
            if flaglike[v] {
                idx[v] = nt;
                nt += 1;
            }
        }
        if nt * f.blocks.len().max(1) > 1 << 24 {
            // too big to track: nothing is known
            return CoroFlags { idx: vec![usize::MAX; nv], nt: 0, susp_to };
        }
        CoroFlags { idx, nt, susp_to }
    }

    /// From `starts` (block, its state: a block's in-state from an earlier run, or all
    /// unknown): (blocks reached, decided branches, in-states).
    pub(super) fn run(&self, f: &Func, starts: &[(u32, Option<&[i64]>)]) -> (Vec<bool>, Vec<Option<bool>>, Vec<i64>) {
        let nb = f.blocks.len();
        let nt = self.nt;
        let idx = &self.idx;
        let mut inn = vec![CF_UNSEEN; nb * nt];
        let mut seen = vec![false; nb];
        let mut known: Vec<Option<bool>> = vec![None; nb];
        let mut work = Vec::new();
        // a block is on the work stack at most once (a bit per block: a scan of the stack never
        // finished on a coroutine of ~180k blocks, relax PR #96)
        let mut in_work = vec![false; nb];
        for (b, st) in starts {
            let b = *b as usize;
            seen[b] = true;
            for k in 0..nt {
                inn[b * nt + k] = st.map_or(CF_ANY, |s| s[k]);
            }
            if !in_work[b] {
                in_work[b] = true;
                work.push(b as u32);
            }
        }
        let meet = |a: i64, b: i64| if a == CF_UNSEEN { b } else if b == CF_UNSEEN || a == b { a } else { CF_ANY };
        while let Some(bi) = work.pop() {
            let bi = bi as usize;
            in_work[bi] = false;
            let mut st = inn[bi * nt..(bi + 1) * nt].to_vec();
            for i in &f.blocks[bi].insts {
                if let Inst::Iconst(d, x) = i {
                    if idx[d.0 as usize] != usize::MAX {
                        st[idx[d.0 as usize]] = *x;
                    }
                }
            }
            let mut succs: Vec<u32> = match &f.blocks[bi].term {
                Term::Branch(cv, y, n) if idx[cv.0 as usize] != usize::MAX && st[idx[cv.0 as usize]] != CF_ANY && st[idx[cv.0 as usize]] != CF_UNSEEN => {
                    let t = st[idx[cv.0 as usize]] != 0;
                    known[bi] = Some(t);
                    vec![if t { *y } else { *n }]
                }
                t => {
                    known[bi] = None;
                    t.succs().into_iter().collect()
                }
            };
            succs.extend_from_slice(&self.susp_to[bi]);
            for sb in succs {
                let sb = sb as usize;
                let mut ch = !seen[sb];
                seen[sb] = true;
                for k in 0..nt {
                    let m = meet(inn[sb * nt + k], st[k]);
                    if m != inn[sb * nt + k] {
                        inn[sb * nt + k] = m;
                        ch = true;
                    }
                }
                if ch && !in_work[sb] {
                    in_work[sb] = true;
                    work.push(sb as u32);
                }
            }
        }
        (seen, known, inn)
    }
}
