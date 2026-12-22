use super::*;

// With a wasm32 stack pointer an address inside the slot already fits a
// u32. Expose that address to the slot analysis without truncating it.
pub(super) fn slot_casts(f: &mut Func) {
    if f.slots.is_empty() || !f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Conv(Conv::IntToInt(U32), ..))) { return; }
    let offsets = slot_offsets(f);
    for inst in f.blocks.iter_mut().flat_map(|b| &mut b.insts) {
        let Inst::Conv(Conv::IntToInt(U32), d, x) = *inst else { continue };
        let Some((s, off)) = offsets[x.0 as usize] else { continue };
        if (0..i64::from(f.slots[s as usize].size)).contains(&off) {
            *inst = Inst::Mov(d, x);
        }
    }
}

// Discover only the arguments needed by loops that access the same local
// across calls. A local escape or an unknown call poisons every argument
// that can reach it, including through recursive calls.
pub(super) fn borrowed_slots(funcs: &mut BTreeMap<u32, Box<Func>>) -> HashSet<u32> {
    let mut callers: Vec<_> = funcs.iter_mut()
        .filter(|(_, f)| !f.slots.is_empty() && eligible(f) && !passes::forward_only(f))
        .map(|(&id, f)| (id, f, Vec::new())).collect();
    wasm::parallel_mut(&mut callers, wasm::jobs(), |_, (_, f, requests)| {
        slot_casts(f);
        let scan = passes::slot_scan(f);
        for (s, uses) in scan.call_args.iter().enumerate() {
            if scan.esc_other[s] || scan.reads[s] == 0 || scan.writes[s] == 0 { continue; }
            for &(bi, ii, j) in uses {
                let Inst::Call(Callee::Fn(next), ..) = f.blocks[bi].insts[ii] else { continue };
                requests.push((next, j));
            }
        }
    });
    let requests: Vec<_> = callers.into_iter().flat_map(|(id, _, sites)| sites.into_iter().map(move |site| (id, site))).collect();
    let mut pending: Vec<_> = requests.iter().map(|&(_, site)| site).collect();
    let mut facts = HashMap::new();
    let mut reverse = HashMap::new();
    let mut seen = HashSet::new();
    let mut work = Vec::new();
    while let Some(key @ (id, arg)) = pending.pop() {
        if !seen.insert(key) { continue; }
        let Some(f) = funcs.get(&id) else { work.push(key); continue };
        if arg >= 64 || arg as usize >= f.params.len() { work.push(key); continue; }
        let (mask, calls) = facts.entry(id).or_insert_with(|| opt::params_nocapture_local(f));
        if *mask & (1 << arg) != 0 { work.push(key); continue; }
        for (i, c, j) in calls {
            if *i != arg as usize { continue; }
            let Callee::Fn(child) = *c else { work.push(key); break };
            let next = (child, *j as u32);
            reverse.entry(next).or_insert_with(Vec::new).push(key);
            pending.push(next);
        }
    }
    let mut escapes = HashSet::new();
    while let Some(key) = work.pop() {
        if escapes.insert(key) {
            if let Some(users) = reverse.remove(&key) { work.extend(users); }
        }
    }
    let mut affected = HashSet::new();
    for (id, key @ (next, j)) in requests {
        if escapes.contains(&key) { continue; }
        let f = funcs.get_mut(&id).unwrap();
        let fact = (Callee::Fn(next), j, false, None);
        if !f.nocapture.contains(&fact) {
            f.nocapture.push(fact);
            affected.insert(id);
        }
    }
    affected
}

// Keep the first check. Given base < len, the first failure of checks
// base + 1, ..., base + span must have index len. If len exceeds u32::MAX
// every subsequent wrapping u32 index is in range. Require identical
// failure calls. An earlier load or division must still trap before a
// later bounds failure, even when its result is only used on success.
pub(super) fn group_bounds(f: &mut Func) {
    if !f.blocks.iter().any(|b| matches!(b.insts.last(), Some(Inst::ICmp(Cond::Lt, false, ..)))
        && matches!(b.term, Term::Branch(..))) { return; }
    let mut preds = vec![0; f.blocks.len()];
    for b in &f.blocks {
        for s in b.term.succs() { preds[s as usize] += 1; }
    }
    let mut changed = false;
    for head in 0..f.blocks.len() {
        let b = &f.blocks[head];
        let Term::Branch(cond, first, _) = b.term else { continue };
        let Some(&Inst::ICmp(Cond::Lt, false, d, base, n)) = b.insts.last() else { continue };
        if d != cond || d == n || d == base { continue; }
        let mut next = first;
        let mut chain = Vec::new();
        let mut error = None;
        while next != 0 && preds[next as usize] == 1 && next as usize != head {
            let b = &f.blocks[next as usize];
            let Term::Branch(test, pass, fail) = b.term else { break };
            if fail == 0 || preds[fail as usize] != 1 || pass == fail { break; }
            let [body @ .., Inst::IBinI(IOp::Add, U32, idx, root, k),
                Inst::ICmp(Cond::Lt, false, c, x, len)] = b.insts.as_slice() else { break };
            if *c != test || *root != base || *len != n || idx != x || idx == c || *k != chain.len() as i64 + 1 { break; }
            let mut stable = true;
            for i in &b.insts { i.defs(|v| stable &= v != base && v != n); }
            if !stable || !body.iter().all(vectorize::speculatable) { break; }
            let edge = &f.blocks[fail as usize];
            let [Inst::Call(Callee::Fn(id), args, results)] = edge.insts.as_slice() else { break };
            if !matches!(edge.term, Term::Unreachable) || !results.is_empty() || args.as_slice() != [*idx, n] { break; }
            if error.replace(*id).is_some_and(|id0| id0 != *id) { break; }
            chain.push((next, pass, fail));
            next = pass;
        }
        if chain.len() < 2 { continue; }
        let [left, room, large, check] = std::array::from_fn(|_| f.vreg(Cls::I));
        let (_, pass, fail) = chain[0];
        let b = &mut f.blocks[first as usize];
        let mut code = std::mem::take(&mut b.insts);
        let mut pos = std::mem::take(&mut b.pos);
        b.insts.extend([
            Inst::IBin(IOp::Sub, U64, left, n, base),
            Inst::ICmpI(Cond::Gt, false, room, left, chain.len() as i64),
            Inst::ICmpI(Cond::Gt, false, large, n, u32::MAX as i64),
            Inst::IBin(IOp::Or, U32, check, large, room),
        ]);
        b.pos.resize(b.insts.len(), b.term_pos);
        b.term = Term::Branch(check, pass, fail);
        let b = &mut f.blocks[pass as usize];
        code.append(&mut b.insts);
        pos.append(&mut b.pos);
        b.insts = code;
        b.pos = pos;
        let Inst::Call(_, args, _) = &mut f.blocks[fail as usize].insts[0] else { unreachable!() };
        args[0] = n;
        for &(at, pass, _) in &chain[1..] { f.blocks[at as usize].term = Term::Jump(pass); }
        changed = true;
    }
    if changed { passes::relayout(f); passes::merge_blocks(f); passes::dce(f); }
}

// RIR often represents a partially initialized aggregate as successive
// mask/insert operations on a wider word. Each bit here proves a whole
// byte is zero at every definition, including loop-carried copies.
fn zero_bytes(f: &Func) -> Vec<u8> {
    let empty = |k: i64| k.to_le_bytes().iter().enumerate()
        .fold(0u8, |bits, (i, b)| bits | (u8::from(*b == 0) << i));
    let mut zeros = vec![0xff; f.vregs.len()];
    for p in &f.params { zeros[p.0 as usize] = 0; }
    loop {
        let mut changed = false;
        for i in f.blocks.iter().flat_map(|b| &b.insts) {
            let at = |v: VReg| zeros[v.0 as usize];
            let z = match *i {
                Inst::Iconst(_, k) => empty(k),
                Inst::Mov(_, x) => at(x),
                Inst::Load(Mem::Int(n @ (1 | 2 | 4), false), ..) => 0xffu8 << n,
                Inst::IBinI(IOp::And, U64, _, x, k) => at(x) | empty(k),
                Inst::IBin(IOp::Or, U64, _, x, y) => at(x) & at(y),
                Inst::IBinI(IOp::Shl, U64, _, x, k @ 8..=56) if k % 8 == 0 => !(!at(x) << (k / 8)),
                _ => 0,
            };
            i.defs(|v| {
                let old = &mut zeros[v.0 as usize];
                changed |= *old & z != *old;
                *old &= z;
            });
        }
        if !changed { return zeros; }
    }
}

// Trace bytes within the block. The only remembered sources are single-
// definition unsigned loads. Keep every access at its original address.
pub(super) fn fold_bytes(f: &mut Func) {
    #[derive(Copy, Clone, PartialEq)]
    enum Byte { Zero, Ones, Load(VReg, u8), Unknown }
    use Byte::*;
    let candidate = |i: &Inst| matches!(i, Inst::IBin(IOp::Or, U32 | U64, ..));
    if !f.blocks.iter().flat_map(|b| &b.insts).any(candidate) { return; }
    let counts = reg_counts(f);
    let bytes = |i: &&Inst| matches!(i, Inst::Load(Mem::Int(1, false), ..));
    let packed = f.blocks.iter().any(|b| b.insts.iter().filter(bytes).nth(3).is_some());
    let zeros = if packed { zero_bytes(f) } else { Vec::new() };
    let mut origins = HashMap::<VReg, [Byte; 8]>::new();
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let block = &f.blocks[bi];
        if !block.insts.iter().any(candidate) { continue; }
        origins.clear();
        let mut changes = Vec::new();
        for ii in 0..block.insts.len() {
            let inst = &f.blocks[bi].insts[ii];
            let at = |v: VReg| origins.get(&v).copied().unwrap_or_else(|| {
                let z = zeros.get(v.0 as usize).copied().unwrap_or(0);
                std::array::from_fn(|i| if z & (1 << i) != 0 { Zero } else { Unknown })
            });
            let (dst, lanes) = match *inst {
                Inst::Load(Mem::Int(n @ (1 | 2 | 4 | 8), false), d, ..) if counts[d.0 as usize].0 == 1 => {
                    (d, std::array::from_fn(|i| if (i as u8) < n { Load(d, i as u8) } else { Zero }))
                }
                Inst::Mov(d, x) => (d, at(x)),
                Inst::Iconst(d, k) => (d, k.to_le_bytes().map(|b| match b { 0 => Zero, 255 => Ones, _ => Unknown })),
                Inst::IBinI(IOp::And, U64, d, x, k) => {
                    let mut b = at(x);
                    for (dst, mask) in b.iter_mut().zip(k.to_le_bytes()) {
                        if mask == 0 { *dst = Zero; } else if mask != 255 && *dst != Zero { *dst = Unknown; }
                    }
                    (d, b)
                }
                Inst::IBin(IOp::And, U64, d, x, y) => {
                    let mut b = at(x);
                    for (dst, m) in b.iter_mut().zip(at(y)) {
                        *dst = match (*dst, m) { (Zero, _) | (_, Zero) => Zero, (Ones, v) | (v, Ones) => v, _ => Unknown };
                    }
                    (d, b)
                }
                Inst::IBit(BitOp::Bswap, d, x) => {
                    let mut b = at(x);
                    b.reverse();
                    (d, b)
                }
                Inst::IBinI(op @ (IOp::Shl | IOp::Shr), U64, d, x, k @ 8..=56) if k % 8 == 0 => {
                    let mut b = [Zero; 8];
                    let n = (k / 8) as usize;
                    if op == IOp::Shl { b[n..].copy_from_slice(&at(x)[..8-n]); }
                    else { b[..8-n].copy_from_slice(&at(x)[n..]); }
                    (d, b)
                }
                Inst::Conv(Conv::IntToInt(ty), d, x) if !ty.signed && matches!(ty.bits, 8 | 16 | 32) => {
                    let mut b = at(x);
                    b[ty.bits as usize / 8..].fill(Zero);
                    (d, b)
                }
                Inst::IBin(IOp::Or, ty @ (U32 | U64), d, x, y) => {
                    let mut b = at(x);
                    for (dst, v) in b.iter_mut().zip(at(y)) {
                        *dst = match (*dst, v) { (Zero, a) | (a, Zero) => a, _ => Unknown };
                    }
                    b[ty.bits as usize / 8..].fill(Zero);
                    (d, b)
                }
                _ => { inst.defs(|v| { origins.remove(&v); }); continue; }
            };
            origins.insert(dst, lanes);
            let Load(src, 0) = lanes[0] else { continue };
            if src == dst { continue; }
            if candidate(inst) {
                let width = lanes.iter().take_while(|&&b| b != Zero).count();
                if matches!(width, 1 | 2 | 4 | 8) && lanes[width..].iter().all(|b| *b == Zero)
                    && (0..width).all(|j| lanes[j] == Load(src, j as u8)) {
                    let ty = IntTy { bits: (width * 8) as u8, signed: false };
                    let replacement = if origins[&src] == lanes { Inst::Mov(dst, src) }
                        else { Inst::Conv(Conv::IntToInt(ty), dst, src) };
                    changes.push((ii, vec![replacement]));
                    continue;
                }
            }
            let [Load(a, 0), Load(b, 0), Load(c, 0), Load(d, 0), Zero, Zero, Zero, Zero] = lanes else { continue };
            if !matches!(inst, Inst::IBin(IOp::Or, U64, ..) | Inst::Conv(..) | Inst::IBinI(IOp::Shr, ..)) { continue; }
            if ![a, b, c, d].iter().all(|v| origins[v][1..] == [Zero; 7]) { continue; }
            let [b1, c1, d1, lo, hi] = std::array::from_fn(|_| f.vreg(Cls::I));
            changes.push((ii, vec![
                Inst::IBinI(IOp::Shl, U32, b1, b, 8),
                Inst::IBinI(IOp::Shl, U32, c1, c, 16),
                Inst::IBinI(IOp::Shl, U32, d1, d, 24),
                Inst::IBin(IOp::Or, U32, lo, a, b1),
                Inst::IBin(IOp::Or, U32, hi, c1, d1),
                Inst::IBin(IOp::Or, U32, dst, lo, hi),
            ]));
        }
        for (ii, code) in changes.into_iter().rev() {
            let b = &mut f.blocks[bi];
            let pos = b.pos[ii];
            b.pos.splice(ii..=ii, std::iter::repeat(pos).take(code.len()));
            b.insts.splice(ii..=ii, code);
            changed = true;
        }
    }
    if changed { passes::local_copy_prop(f); passes::live_dce(f); passes::dce(f); }
}
