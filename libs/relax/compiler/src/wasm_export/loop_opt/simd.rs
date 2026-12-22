use super::*;

// RIR address arithmetic wraps at 32 bits. A wider Wasm load that
// straddles the end of the address space would instead trap. Retain the
// scalar sequence for that case, also when a pointer has high bits set.
fn guarded_access(f: &mut Func, bi: usize, region: std::ops::Range<usize>, bases: &[VReg], last: i64, fast: Vec<Inst>) {
    let source = &mut f.blocks[bi];
    let pos = source.pos[region.start];
    let tail = Block {
        insts: source.insts.split_off(region.end), pos: source.pos.split_off(region.end),
        term: std::mem::replace(&mut source.term, Term::Unreachable), term_pos: source.term_pos, count: source.count,
    };
    let original = source.insts.split_off(region.start);
    let locations = source.pos.split_off(region.start);
    let join = f.blocks.len() as u32;
    f.blocks.push(tail);
    f.blocks.push(Block { pos: vec![pos; fast.len()], insts: fast, term: Term::Jump(join), term_pos: pos, count: -1. });
    f.blocks.push(Block { pos: locations, insts: original, term: Term::Jump(join), term_pos: pos, count: -1. });
    let mut bits = bases[0];
    for &p in &bases[1..] {
        let v = f.vreg(Cls::I);
        f.blocks[bi].insts.push(Inst::IBin(IOp::Or, U64, v, bits, p));
        bits = v;
    }
    let test = f.vreg(Cls::I);
    let b = &mut f.blocks[bi];
    b.insts.push(Inst::ICmpI(Cond::Le, false, test, bits, i64::from(u32::MAX) - last));
    b.pos.resize(b.insts.len(), pos);
    b.term_pos = pos;
    b.term = Term::Branch(test, join + 1, join + 2);
}

// For record exchanges, pack adjacent word pairs in place. All loads
// precede all stores, and the same bytes must already have been read at
// each destination. This preserves overlap and partial-store trap behavior.
pub(super) fn pack_transfers(f: &mut Func) {
    if !f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Store(Mem::Int(8, _), ..))) { return; }
    let counts = reg_counts(f);
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let mut start = f.blocks[bi].insts.len();
        while start > 0 {
            let code = &f.blocks[bi].insts;
            if !matches!(code[start - 1], Inst::Store(Mem::Int(..), ..)) { start -= 1; continue; }
            let end = start;
            while start > 0 && matches!(code[start - 1], Inst::Store(Mem::Int(..), ..)) { start -= 1; }
            let mid = start;
            while start > 0 && matches!(code[start - 1], Inst::Load(Mem::Int(..), ..)) { start -= 1; }
            if mid - start < 4 || end - mid < 4 { continue; }
            let mut reads = HashSet::new();
            let mut writes = HashMap::new();
            let mut bases = Vec::new();
            let mut last = 0;
            let safe = code[start..mid].iter().all(|i| {
                let Inst::Load(Mem::Int(n, _), dst, p, off) = *i else { return false };
                if counts[dst.0 as usize] != (1, 1) || off < 0 { return false; }
                reads.insert((p, off, n));
                if !bases.contains(&p) { bases.push(p); }
                last = last.max(i64::from(off) + i64::from(n) - 1);
                true
            });
            if !safe || code[start..mid].iter().any(|i| matches!(i, Inst::Load(_, d, ..) if bases.contains(d))) { continue; }
            for (k, i) in code[mid..end].iter().enumerate() {
                if let Inst::Store(Mem::Int(8, _), p, off, src) = *i { writes.insert(src, (p, off, mid + k)); }
            }
            let mut pairs: Vec<(usize, usize, VReg, i32, VReg, i32)> = Vec::new();
            for k in start..mid - 1 {
                if pairs.last().is_some_and(|&(i, ..)| k == i + 1) { continue; }
                let [Inst::Load(Mem::Int(8, _), a, p, x), Inst::Load(Mem::Int(8, _), b, q, y)] = code[k..k + 2] else { continue };
                if p != q || x.checked_add(8) != Some(y) { continue; }
                let (Some(&(d, i, s)), Some(&(e, j, t))) = (writes.get(&a), writes.get(&b)) else { continue };
                if s + 1 == t && d == e && i.checked_add(8) == Some(j) && reads.contains(&(d, i, 8)) && reads.contains(&(d, j, 8)) {
                    pairs.push((k, s, p, x, d, i));
                }
            }
            if pairs.len() < 2 { continue; }
            let mut fast = code[start..end].to_vec();
            let mut skip = vec![false; fast.len()];
            for (l, s, p, x, d, i) in pairs {
                let v = f.vreg(Cls::V128);
                fast[l - start] = Inst::VLoad(v, p, x);
                fast[s - start] = Inst::VStore(d, i, v);
                skip[l - start + 1] = true;
                skip[s - start + 1] = true;
            }
            let fast = fast.into_iter().zip(skip).filter_map(|(i, b)| (!b).then_some(i)).collect();
            guarded_access(f, bi, start..end, &bases, last, fast);
            changed = true;
        }
    }
    if changed { f.used_features |= IrFeature::SlpVectorize.bit(); passes::relayout(f); }
}

// Recognize four interleaved byte streams with wrapping u32 accumulators.
// A value may contain each byte at most once and at most two incoming sums.
#[derive(Clone, Copy, Default)]
struct Addends {
    inputs: [Option<VReg>; 2],
    bytes: u8,
}

struct Reduction {
    reg: VReg,
    bytes: u8,
    prefix: Option<(VReg, u8)>,
}

fn reductions(insts: &[Inst], control: [VReg; 5]) -> Option<Vec<Reduction>> {
    let mut values = HashMap::<VReg, Addends>::new();
    let mut inputs = Vec::new();
    let mut seen = 0;
    for inst in insts {
        let mut read = |v| {
            if control.contains(&v) { return None; }
            Some(*values.entry(v).or_insert_with(|| {
                inputs.push(v);
                Addends { inputs: [Some(v), None], bytes: 0 }
            }))
        };
        let (d, value) = match *inst {
            Inst::Load(Mem::Int(1, false), d, p, k @ 0..=3) if p == control[0] => {
                seen |= 1 << k;
                (d, Addends { inputs: [None, None], bytes: 1 << k })
            }
            Inst::Mov(d, x) => (d, read(x)?),
            Inst::IBin(IOp::Add, U32, d, x, y) => {
                let (mut a, b) = (read(x)?, read(y)?);
                if a.bytes & b.bytes != 0 { return None; }
                for v in b.inputs.into_iter().flatten() {
                    *a.inputs.iter_mut().find(|x| x.is_none())? = Some(v);
                }
                a.bytes |= b.bytes;
                (d, a)
            }
            _ => return None,
        };
        if control.contains(&d) { return None; }
        values.insert(d, value);
    }
    if seen != 15 || inputs.is_empty() { return None; }
    let mut plan = Vec::new();
    for reg in inputs {
        let Addends { inputs, bytes } = values[&reg];
        if !inputs.contains(&Some(reg)) { return None; }
        let prefix = if let Some(y) = inputs.into_iter().flatten().find(|v| *v != reg) {
            let t = values[&y];
            if t.inputs != [Some(y), None] || t.bytes == 0 { return None; }
            Some((y, t.bytes))
        } else if inputs == [Some(reg), None] && bytes != 0 {
            None
        } else { return None };
        plan.push(Reduction { reg, bytes, prefix });
    }
    Some(plan)
}

pub(super) fn byte_sums(f: &mut Func) {
    let mut changed = false;
    for h in 1..f.blocks.len() {
        let block = &f.blocks[h];
        let Term::Branch(c, again, _) = block.term else { continue };
        if again as usize != h { continue; }
        let [ops @ .., Inst::IBinI(IOp::Add, U64, q, p, 4), Inst::IBinI(IOp::Sub, U64, m, n, 4),
            Inst::Conv(Conv::IntToInt(U32), base, a), Inst::Conv(Conv::IntToInt(U32), len, b),
            Inst::ICmpI(Cond::Ge, false, test, l, 4)] = block.insts.as_slice() else { continue };
        if (p, n, q, m, n, c) != (base, len, a, b, l, *test) { continue; }
        let control = [*p, *n, *q, *m, c];
        if control.iter().enumerate().any(|(i, v)| control[..i].contains(v)) { continue; }
        let Some(plan) = reductions(ops, control) else { continue };
        let (p, n) = (*p, *n);
        let mut incoming = f.blocks.iter().enumerate().filter(|(k, b)| *k != h && b.term.succs().any(|e| e == again));
        let Some((pre, b)) = incoming.next() else { continue };
        if incoming.next().is_some() || !matches!(b.term, Term::Jump(_)) { continue; }
        let pos = b.term_pos;
        let [length, start, end, fits, long, ready, more, used, steps] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [sums, prior, data] = std::array::from_fn(|_| f.vreg(Cls::V128));
        // Reserve one scalar iteration to restore all live-out temporaries.
        // Fall back for a short input or a wrapping effective address.
        let init = [
            Inst::Conv(Conv::IntToInt(U32), length, n),
            Inst::Conv(Conv::IntToInt(U32), start, p),
            Inst::IBin(IOp::Add, U64, end, start, length),
            Inst::ICmpI(Cond::Le, false, fits, end, 1i64 << 32),
            Inst::ICmpI(Cond::Ge, false, long, length, 20),
            Inst::IBin(IOp::And, U32, ready, fits, long),
            Inst::VConst(sums, 0), Inst::VConst(prior, 0),
        ];
        let mut code = vec![Inst::VLoad(data, p, 0)];
        let mut emit = |op, x, y| {
            let v = f.vreg(Cls::V128);
            code.push(Inst::VX(op, v, x, y));
            v
        };
        let lo = emit(VX::WidenLoU(VW::B), data, data);
        let hi = emit(VX::WidenHiU(VW::B), data, data);
        let pairs = emit(VX::Add(VW::H), lo, hi);
        let even = emit(VX::WidenLoU(VW::H), pairs, pairs);
        let odd = emit(VX::WidenHiU(VW::H), pairs, pairs);
        let add = emit(VX::Add(VW::S), even, odd);
        if plan.iter().any(|r| r.prefix.is_some()) {
            // The four prefixes entering this group total 4*sum + 3*a + 2*b + c.
            // even already holds a+c. Only the first pairwise add uses 16 bits.
            let a = emit(VX::WidenLoU(VW::H), lo, lo);
            let b = emit(VX::WidenHiU(VW::H), lo, lo);
            let ab = emit(VX::Add(VW::S), a, b);
            let twice = emit(VX::Add(VW::S), ab, ab);
            let part = emit(VX::Add(VW::S), twice, even);
            let prev = emit(VX::ShlI(VW::S, 2), sums, sums);
            let increment = emit(VX::Add(VW::S), prev, part);
            code.push(Inst::VX(VX::Add(VW::S), prior, prior, increment));
        }
        code.extend([
            Inst::VX(VX::Add(VW::S), sums, sums, add),
            Inst::IBinI(IOp::Add, U32, p, p, 16),
            Inst::IBinI(IOp::Sub, U32, n, n, 16),
            Inst::ICmpI(Cond::Ge, false, more, n, 20),
        ]);
        let mut finish = vec![Inst::IBin(IOp::Sub, U32, used, length, n), Inst::IBinI(IOp::Shr, U32, steps, used, 2)];
        let lanes: [VReg; 8] = std::array::from_fn(|i| {
            let v = f.vreg(Cls::I);
            let x = if i < 4 { sums } else { prior };
            finish.push(Inst::VX(VX::Extract(VW::S, (i % 4) as u8), v, x, x));
            v
        });
        let mut copies = Vec::new();
        for Reduction { reg, mut bytes, prefix } in plan {
            let mut sum = reg;
            if let Some((y, mask)) = prefix {
                let (a, b) = (f.vreg(Cls::I), f.vreg(Cls::I));
                finish.extend([Inst::IBin(IOp::Mul, U32, a, y, steps), Inst::IBin(IOp::Add, U32, b, reg, a)]);
                bytes |= mask << 4;
                sum = b;
            }
            for (i, &v) in lanes.iter().enumerate() {
                if bytes & (1 << i) == 0 { continue; }
                let r = f.vreg(Cls::I);
                finish.push(Inst::IBin(IOp::Add, U32, r, sum, v));
                sum = r;
            }
            copies.push(Inst::Mov(reg, sum));
        }
        finish.extend(copies);
        let block = |insts: Vec<Inst>, term| Block { pos: vec![pos; insts.len()], insts, term, term_pos: pos, count: -1. };
        let vector = f.blocks.len() as u32;
        let b = &mut f.blocks[pre];
        b.insts.extend(init);
        b.pos.resize(b.insts.len(), pos);
        b.term = Term::Branch(ready, vector, again);
        f.blocks.push(block(code, Term::Branch(more, vector, vector + 1)));
        f.blocks.push(block(finish, Term::Jump(again)));
        changed = true;
    }
    if changed { f.used_features |= IrFeature::SlpVectorize.bit(); passes::relayout(f); passes::live_dce(f); }
}
