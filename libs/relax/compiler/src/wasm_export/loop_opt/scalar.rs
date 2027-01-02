use super::*;

// Compare and select the original bits. Rust min/max ignore a single NaN.
// Keep the second operand on a tie, placing a known non-NaN constant there.
pub(super) fn min_max(f: &mut Func) {
    let candidate = |i: &Inst| matches!(i, Inst::FBin(FOp::Min | FOp::Max | FOp::MinLt | FOp::MaxGt, ..));
    if !f.blocks.iter().flat_map(|b| b.insts).any(candidate) { return; }
    let mut defs = vec![(false, false); f.vregs.len()];
    for p in &f.params { defs[p.vreg.0 as usize].0 = true; }
    for i in f.blocks.iter().flat_map(|b| b.insts) {
        i.defs(&f.ops, |v| {
            let d = &mut defs[v.0 as usize];
            *d = (true, !d.0 && match *i {
                Inst::Fconst(_, bits, true) => !f64::from_bits(bits).is_nan(),
                Inst::Fconst(_, bits, false) => !f32::from_bits(bits as u32).is_nan(),
                _ => false,
            });
        });
    }
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        if !b.insts().iter().any(candidate) { continue; }
        let (old, pos) = b.take();
        for (i, at) in old.into_iter().zip(pos) {
            if let Inst::FBin(op, wide, out, mut x, mut y) = i {
                if candidate(&i) {
                    let numeric = matches!(op, FOp::Min | FOp::Max);
                    if numeric && defs[x.0 as usize].1 { std::mem::swap(&mut x, &mut y); }
                    let cc = if matches!(op, FOp::Min | FOp::MinLt) { Cond::Lt } else { Cond::Gt };
                    let lt = f.vreg(Cls::I);
                    f.blocks.at_mut(bi).push(Inst::FCmp(cc, wide, lt, x, y), at);
                    let pick = if numeric && !defs[y.0 as usize].1 {
                        let [ordered, nan, either, both] = std::array::from_fn(|_| f.vreg(Cls::I));
                        f.blocks.at_mut(bi).extend([
                            Inst::FCmp(Cond::Eq, wide, ordered, x, x),
                            Inst::FCmp(Cond::Ne, wide, nan, y, y),
                            Inst::IBin(IOp::Or, U32, either, lt, nan),
                            Inst::IBin(IOp::And, U32, both, either, ordered),
                        ], at);
                        both
                    } else { lt };
                    let mut b = f.blocks.at_mut(bi);
                    b.push(Inst::Sel(out, pick, x, y), at);
                    continue;
                }
            }
            f.blocks.at_mut(bi).push(i, at);
        }
    }
}

// Turn a run of short-circuit comparisons ending in count += 1 into
// count += (a & b & ...). Stop at the first other instruction, including
// a load. An untaken increment must leave every bit of the counter alone.
pub(super) fn count_matches(f: &mut Func) {
    if !f.blocks.iter().any(|b| matches!(b.insts.last(), Some(Inst::FCmp(..))) && matches!(b.term, Term::Branch(..))) { return; }
    let mut pred = vec![None; f.blocks.len()];
    let mut incoming = vec![0; f.blocks.len()];
    for (bi, b) in f.blocks.iter().enumerate() {
        for t in b.term.succs(&f.ops) {
            pred[t as usize] = Some(bi);
            incoming[t as usize] += 1;
        }
    }
    let counts = reg_counts(f);
    let only = |v: VReg| counts[v.0 as usize] == (1, 1);
    let mut changed = false;
    for bi in 1..f.blocks.len() {
        let b = f.blocks.at(bi);
        let Term::Jump(join) = b.term else { continue };
        let [Inst::IBinI(IOp::Add, ty, tmp, sum, 1), Inst::Mov(dst, src)] = b.insts else { continue };
        if ty.bits != 64 || tmp != src || dst != sum || !only(*tmp) || join as usize == bi { continue; }
        let (ty, dst) = (*ty, *dst);
        let mut steps = Vec::new();
        let mut here = bi;
        while here != 0 && incoming[here] == 1 {
            let p = pred[here].unwrap();
            let b = f.blocks.at(p);
            let Term::Branch(c, yes, no) = b.term else { break };
            if yes as usize != here || no != join || p == join as usize || !only(c) { break; }
            if !matches!(b.insts.last(), Some(Inst::FCmp(_, _, d, ..)) if *d == c) { break; }
            steps.push((p, c));
            here = p;
            if b.insts.len() != 1 { break; }
        }
        if steps.len() < 2 { continue; }
        let (first, mut c) = steps.pop().unwrap();
        for (k, next) in steps.into_iter().rev() {
            let cmp = f.blocks.insts(k)[0].clone();
            let both = f.vreg(Cls::I);
            let at = f.blocks.term_pos(first);
            f.blocks.at_mut(first).extend([cmp, Inst::IBin(IOp::And, U32, both, c, next)], at);
            c = both;
        }
        let mut b = f.blocks.at_mut(first);
        b.push(Inst::IBin(IOp::Add, ty, dst, dst, c), b.term_pos());
        b.term = Term::Jump(join);
        changed = true;
    }
    if changed { passes::relayout(f); passes::merge_blocks(f); }
}

// Copy the final destination back through boolean joins. A scalar move at
// the join otherwise hides a diamond from the ordinary if converter.
pub(super) fn boolean_joins(f: &mut Func) {
    if !f.blocks.iter().any(|b| matches!(b.insts, [Inst::Mov(..)]) && matches!(b.term, Term::Jump(_))) { return; }
    let counts = reg_counts(f);
    let mut preds = vec![Vec::new(); f.blocks.len()];
    for (bi, b) in f.blocks.iter().enumerate() {
        for t in b.term.succs(&f.ops) { preds[t as usize].push(bi); }
    }
    let mut changed = false;
    for (bi, incoming) in preds.iter().enumerate().skip(1) {
        if incoming.is_empty() { continue; }
        let b = f.blocks.at(bi);
        let ([Inst::Mov(dst, src)], Term::Jump(to)) = (b.insts, &b.term) else { continue };
        let (dst, src, to) = (*dst, *src, *to);
        if src == dst || to as usize == bi || counts[src.0 as usize].1 != 1 { continue; }
        if !incoming.iter().all(|&p| {
            let b = f.blocks.at(p);
            matches!(b.term, Term::Jump(target) if target as usize == bi)
                && matches!(b.insts.last(), Some(Inst::Iconst(r, 0 | 1)) if *r == src)
        }) { continue; }
        for &p in incoming {
            let mut b = f.blocks.at_mut(p);
            let last = b.n_insts() - 1;
            let Inst::Iconst(_, k) = b.insts()[last] else { unreachable!() };
            b.set(last, Inst::Iconst(dst, k));
            b.term = Term::Jump(to);
        }
        changed = true;
    }
    if changed {
        passes::relayout(f);
        while passes::if_convert(f, true, true) {
            passes::relayout(f);
            passes::merge_blocks(f);
        }
        passes::bool_selects(f);
    }
}

// Turn direct self tail calls into jumps. Keep a distinct entry for the
// original parameters and stage any parallel copies between loop arguments.
pub(super) fn tail_calls(f: &mut Func, id: u32) {
    if !f.slots.is_empty() || f.naked() || f.aux().cabi.is_some() || f.sret().is_some()
        || f.blocks.iter().any(|b| b.term.succs(&f.ops).any(|k| k == 0)) { return; }
    let sites: Vec<_> = f.blocks.iter().enumerate().filter_map(|(bi, b)| {
        let Some(ret) = f.ops.as_ret(&b.term) else { return None };
        let Some(CallRef { callee: Callee::Fn(next), args, rets: out, .. }) = f.ops.as_call(&*b.insts.last()?) else { return None };
        (next == id && out == ret && args.len() == f.params.len()
            && args.iter().zip(&f.params).all(|(a, p)| f.cls(*a) == f.cls(p.vreg))).then_some(bi)
    }).collect();
    if sites.is_empty() { return; }
    let mut renamed = vec![None; f.vregs.len()];
    let mut init = Vec::new();
    let mut params = Vec::new();
    for p in f.params.clone() {
        let local = f.vreg(f.cls(p.vreg));
        renamed[p.vreg.0 as usize] = Some(local);
        init.push(Inst::Mov(local, p.vreg));
        params.push(local);
    }
    let rename = |v: &mut VReg| if let Some(t) = renamed[v.0 as usize] { *v = t; };
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        for i in &mut *b.insts_mut() { i.vregs_mut(&mut f.ops, rename); }
        b.term.vregs_mut(&mut f.ops, rename);
    }
    let head = f.block();
    for bi in sites {
        let loc = f.blocks.pos(bi).last().unwrap();
        let call = f.blocks.at_mut(bi).pop().unwrap();
        let args = f.ops.as_call(&call).unwrap().args.to_vec();
        let mut moves = Vec::new();
        for (x, &dst) in args.into_iter().zip(&params) {
            if x == dst { continue; }
            let src = if params.contains(&x) {
                let t = f.vreg(f.cls(x));
                f.blocks.at_mut(bi).push(Inst::Mov(t, x), loc);
                t
            } else { x };
            moves.push(Inst::Mov(dst, src));
        }
        let mut b = f.blocks.at_mut(bi);
        b.extend(moves, loc);
        b.term = Term::Jump(head);
    }
    f.blocks.swap(0, head as usize);
    let mut b = f.blocks.at_mut(0);
    b.set_insts(init, 0);
    b.term = Term::Jump(head);
    passes::relayout(f);
    passes::local_copy_prop(f);
    passes::live_dce(f);
    passes::compact_vregs(f);
}

// Compute affine expressions in a wrapping counter by first differences.
// All operands are 32-bit integers. Add, subtract and shifts by a constant
// are linear modulo 2^32, as is a multiply with one invariant operand.
pub(super) fn strength_reduce(f: &mut Func) {
    let product = |i: &Inst| matches!(i, Inst::IBin(IOp::Mul, I32 | U32, ..) | Inst::IBinI(IOp::Mul, I32 | U32, ..));
    if !f.blocks.iter().any(|b| b.insts.iter().any(product)) { return; }
    let (preds, loops) = passes::natural_loops(f);
    if loops.is_empty() { return; }
    let dom = relax_backend::dom::Dom::new(f);
    let counts = reg_counts(f);
    let mut defs = vec![None; counts.len()];
    for (bi, b) in f.blocks.iter().enumerate() {
        for (i, inst) in b.insts.iter().enumerate() {
            inst.defs(&f.ops, |v| defs[v.0 as usize] = Some((bi as u32, i)));
        }
    }
    for &(head, ref body) in &loops {
        let h = head as usize;
        if h == 0 || !f.blocks.insts(h).iter().any(product) || loops.iter().any(|(other, _)| *other != head && body[*other as usize]) { continue; }
        let mut incoming = preds[h].iter().filter(|&&b| !body[b as usize]);
        let Some(&pre) = incoming.next() else { continue };
        if incoming.next().is_some() || !matches!(f.blocks[pre as usize].term, Term::Branch(..) | Term::Jump(_)) { continue; }
        if body.iter().enumerate().any(|(b, &inside)| inside && b != h && preds[b].iter().any(|&p| !body[p as usize])) { continue; }
        let mut writes = HashMap::<VReg, usize>::new();
        for (bi, b) in f.blocks.iter().enumerate() {
            if body[bi] {
                for i in b.insts { i.defs(&f.ops, |v| *writes.entry(v).or_default() += 1); }
            }
        }
        let header = f.blocks.insts(h);
        let seed = header.iter().enumerate().find_map(|(k, i)| {
            let Inst::IBinI(IOp::Add, ty @ (U32 | I32), v, x, step) = *i else { return None };
            if v == x || step == 0 || writes.get(&x) != Some(&1) || counts[v.0 as usize].0 != 1 { return None; }
            if !header[k+1..].iter().any(|i| matches!(*i, Inst::Mov(q, r) if q == x && r == v)) { return None; }
            if !f.blocks.insts(pre as usize).iter().any(|i| matches!(*i, Inst::Iconst(r, _) if r == x)) { return None; }
            Some((ty, x, step))
        });
        let Some((ty, x, step)) = seed else { continue };
        let second = f.vreg(Cls::I);
        let mut init = vec![Inst::IBinI(IOp::Add, ty, second, x, step)];
        // Each entry holds e(x), e(x+step), whether it contains a product,
        // and the point where it becomes available in this iteration.
        let mut terms = HashMap::from([(x, (x, second, false, head, 0usize))]);
        let mut remaining = HashMap::<VReg, u32>::new();
        let mut candidates = Vec::new();
        let sites = (0..body.len()).filter(|&b| b != h && body[b] && f.blocks.insts(b).iter().any(product)
            && dom.before((head, 0), (b as u32, 0))).collect::<Vec<_>>();
        for b in std::iter::once(h).chain(sites) {
            for at in 0..f.blocks.insts(b).len() {
                let read = |v: VReg| {
                    if let Some(&(a, z, mul, p, k)) = terms.get(&v) {
                        if p as usize != b && (v == x || !dom.before((p, k), (b as u32, at))) { return None; }
                        Some((a, z, mul))
                    } else if !writes.contains_key(&v) && (b == h || counts[v.0 as usize].0 == 1
                        && defs[v.0 as usize].is_none_or(|d| dom.before(d, (pre, usize::MAX)))) {
                        Some((v, v, false))
                    } else { None }
                };
                let (d, dt, mul, first, next) = match f.blocks.insts(b)[at] {
                    Inst::Mov(d, v) => {
                        let Some((a, z, m)) = read(v) else { continue };
                        if a != z && (counts[d.0 as usize].0 == 1 || d == x && b == h) {
                            terms.insert(d, (a, z, m, b as u32, at));
                        }
                        continue;
                    }
                    Inst::IBin(op @ (IOp::Add | IOp::Sub | IOp::Mul), dt @ (I32 | U32), d, l, r) => {
                        let (Some((a, q, m)), Some((z, w, n))) = (read(l), read(r)) else { continue };
                        if a == q && z == w || op == IOp::Mul && a != q && z != w { continue; }
                        let (first, next) = (f.vreg(Cls::I), f.vreg(Cls::I));
                        init.extend([Inst::IBin(op, dt, first, a, z), Inst::IBin(op, dt, next, q, w)]);
                        (d, dt, m || n || op == IOp::Mul, first, next)
                    }
                    Inst::IBinI(op @ (IOp::Add | IOp::Sub | IOp::Mul | IOp::Shl), dt @ (I32 | U32), d, l, k) => {
                        let Some((a, q, m)) = read(l) else { continue };
                        if a == q { continue; }
                        let (first, next) = (f.vreg(Cls::I), f.vreg(Cls::I));
                        init.extend([Inst::IBinI(op, dt, first, a, k), Inst::IBinI(op, dt, next, q, k)]);
                        (d, dt, m || op == IOp::Mul, first, next)
                    }
                    _ => continue,
                };
                if counts[d.0 as usize].0 != 1 { continue; }
                terms.insert(d, (first, next, mul, b as u32, at));
                if mul {
                    remaining.insert(d, counts[d.0 as usize].1);
                    f.blocks.insts(b)[at].for_uses(&f.ops, |v| if let Some(n) = remaining.get_mut(&v) { *n -= 1; });
                    candidates.push((b, at, d, dt, first, next));
                }
            }
        }
        let mut updates = Vec::new();
        for (b, at, d, dt, first, next) in candidates {
            if remaining[&d] == 0 { continue; }
            let (delta, iv) = (f.vreg(Cls::I), f.vreg(Cls::I));
            init.extend([Inst::IBin(IOp::Sub, U32, delta, next, first), Inst::Mov(iv, first)]);
            // Conditional uses need this iteration's value even when an
            // earlier iteration skipped their arm. Advance at the header.
            let src = if b == h { iv } else {
                let v = f.vreg(Cls::I);
                updates.push(Inst::Mov(v, iv));
                v
            };
            f.blocks.at_mut(b).set(at, Inst::Mov(d, src));
            updates.push(Inst::IBin(IOp::Add, dt, iv, iv, delta));
        }
        if !updates.is_empty() {
            let mut b = f.blocks.at_mut(pre as usize);
            b.extend(init, b.term_pos());
            let mut b = f.blocks.at_mut(h);
            b.extend(updates, b.term_pos());
            passes::simplify_fold_dce(f, None, true);
            return;
        }
    }
}
