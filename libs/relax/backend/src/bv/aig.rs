//! Stage 3A of [`super`]: bit-blasting to a structurally hashed and-inverter graph, and a 64-way
//! bit-parallel simulator over it. Variable×variable products, quotients and remainders wider
//! than [`MAX_EXACT_ARITH_WIDTH`] and every float atom become uninterpreted functions: fresh
//! output bits tied together by Ackermann congruence (equal arguments give equal results), which
//! over-approximates the real semantics, so an unsatisfiable miter stays a proof and a
//! satisfiable one is only a candidate until [`super::dag::Dag::eval`] confirms it.

use relax_base::fxhash::HashMap as FxHashMap;
use std::collections::HashMap;

use super::dag::{BvId, BvNode, Dag, FpOpKind, MemId, MemNode};

/// The node budget past which blasting fails closed
pub const MAX_AIG_NODES: usize = 65_536;

/// Widest variable×variable `Mul`, `UDiv`, `SDiv`, `URem` and `SRem` blasted exactly
pub const MAX_EXACT_ARITH_WIDTH: u16 = 32;

/// Most uninterpreted-function pairs given congruence constraints
const MAX_UF_PAIRS: usize = 1024;

/// Widest region a load at a symbolic offset may read
const MAX_SYMBOLIC_REGION: u16 = 256;

/// `node << 1 | inverted`; node 0 is the constant false
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Lit(pub u32);

impl Lit {
    pub const FALSE: Lit = Lit(0);
    pub const TRUE: Lit = Lit(1);

    pub fn node(self) -> u32 {
        self.0 >> 1
    }

    pub fn is_inv(self) -> bool {
        self.0 & 1 != 0
    }

    pub fn from_bool(b: bool) -> Lit {
        Lit(b as u32)
    }

    pub fn negate_if(self, inv: bool) -> Lit {
        Lit(self.0 ^ inv as u32)
    }

    fn is_const(self) -> bool {
        self.node() == 0
    }
}

impl std::ops::Not for Lit {
    type Output = Lit;

    fn not(self) -> Lit {
        Lit(self.0 ^ 1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AigNode {
    Const,
    /// The `n`-th input
    Input(u32),
    /// Inputs in canonical order (`a <= b`)
    And(Lit, Lit),
}

pub struct Aig {
    nodes: Vec<AigNode>,
    strash: FxHashMap<(Lit, Lit), Lit>,
    inputs: u32,
    max_nodes: usize,
    over: bool,
}

impl Aig {
    pub fn new(max_nodes: usize) -> Aig {
        Aig { nodes: vec![AigNode::Const], strash: FxHashMap::default(), inputs: 0, max_nodes, over: false }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn node(&self, n: u32) -> AigNode {
        self.nodes[n as usize]
    }

    pub fn num_inputs(&self) -> u32 {
        self.inputs
    }

    /// Whether a node was refused for the budget (every literal since is meaningless)
    pub fn over_budget(&self) -> bool {
        self.over
    }

    fn push(&mut self, n: AigNode) -> Option<Lit> {
        if self.over || self.nodes.len() >= self.max_nodes {
            self.over = true;
            return None;
        }
        self.nodes.push(n);
        Some(Lit(((self.nodes.len() - 1) as u32) << 1))
    }

    pub fn input(&mut self) -> Lit {
        let i = self.inputs;
        match self.push(AigNode::Input(i)) {
            Some(l) => {
                self.inputs += 1;
                l
            }
            None => Lit::FALSE,
        }
    }

    pub fn and(&mut self, a: Lit, b: Lit) -> Lit {
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        if a == Lit::FALSE || a == !b {
            return Lit::FALSE;
        }
        if a == Lit::TRUE || a == b {
            return b;
        }
        // one level of absorption and contradiction: x & (x & y) = x & y, x & (!x & y) = 0
        for (x, y) in [(a, b), (b, a)] {
            if !y.is_inv() {
                if let AigNode::And(p, q) = self.nodes[y.node() as usize] {
                    if p == x || q == x {
                        return y;
                    }
                    if p == !x || q == !x {
                        return Lit::FALSE;
                    }
                }
            }
        }
        if let Some(&l) = self.strash.get(&(a, b)) {
            return l;
        }
        match self.push(AigNode::And(a, b)) {
            Some(l) => {
                self.strash.insert((a, b), l);
                l
            }
            None => Lit::FALSE,
        }
    }

    pub fn or(&mut self, a: Lit, b: Lit) -> Lit {
        !self.and(!a, !b)
    }

    pub fn xor(&mut self, a: Lit, b: Lit) -> Lit {
        let p = self.and(a, !b);
        let q = self.and(!a, b);
        self.or(p, q)
    }

    pub fn mux(&mut self, s: Lit, t: Lit, e: Lit) -> Lit {
        if t == e {
            return t;
        }
        let p = self.and(s, t);
        let q = self.and(!s, e);
        self.or(p, q)
    }

    /// Every node's value under 64 input patterns at once (`inputs[i]` holds input `i`'s bit in
    /// each pattern)
    pub fn simulate(&self, inputs: &[u64]) -> Vec<u64> {
        let mut v = vec![0u64; self.nodes.len()];
        let lit = |v: &[u64], l: Lit| v[l.node() as usize] ^ if l.is_inv() { !0 } else { 0 };
        for i in 0..self.nodes.len() {
            v[i] = match self.nodes[i] {
                AigNode::Const => 0,
                AigNode::Input(n) => inputs[n as usize],
                AigNode::And(a, b) => lit(&v, a) & lit(&v, b),
            };
        }
        v
    }

    pub fn lit_value(sim: &[u64], l: Lit) -> u64 {
        sim[l.node() as usize] ^ if l.is_inv() { !0 } else { 0 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BlastError {
    Budget,
    Unsupported(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum UfKey {
    Mul(u16),
    UDiv(u16),
    SDiv(u16),
    URem(u16),
    SRem(u16),
    Fp(FpOpKind, u16),
}

struct UfApp {
    key: UfKey,
    args: Vec<Vec<Lit>>,
    out: Vec<Lit>,
}

/// A cone of the DAG as an AIG
pub struct Blasted {
    pub aig: Aig,
    /// Each root's bits, least significant first
    pub outs: Vec<Vec<Lit>>,
    /// Every variable's input bits, sorted by variable
    pub vars: Vec<(u16, Vec<Lit>)>,
    /// Congruence of the uninterpreted functions: conjoin it to anything solved
    pub congruence: Lit,
}

impl Blasted {
    /// Variable values from input bits (`bit(lit)` reads one input)
    pub fn env(&self, mut bit: impl FnMut(Lit) -> bool) -> HashMap<u16, u128> {
        self.vars.iter().map(|(v, bits)| (*v, bits.iter().enumerate().fold(0u128, |acc, (i, &l)| acc | (bit(l) as u128) << i))).collect()
    }
}

/// Bit-blasts the cone of `roots`
pub fn blast(dag: &Dag, roots: &[BvId], max_nodes: usize) -> Result<Blasted, BlastError> {
    let mut b = Blaster { dag, aig: Aig::new(max_nodes), bits: FxHashMap::default(), vars: FxHashMap::default(), ufs: Vec::new() };
    for id in dag.cone(roots) {
        let v = b.node_bits(id)?;
        if b.aig.over_budget() {
            return Err(BlastError::Budget);
        }
        b.bits.insert(id, v);
    }
    let congruence = b.congruence()?;
    if b.aig.over_budget() {
        return Err(BlastError::Budget);
    }
    let outs = roots.iter().map(|r| b.bits[r].clone()).collect();
    let mut vars: Vec<(u16, Vec<Lit>)> = b.vars.into_iter().collect();
    vars.sort_unstable_by_key(|v| v.0);
    Ok(Blasted { aig: b.aig, outs, vars, congruence })
}

struct Blaster<'a> {
    dag: &'a Dag,
    aig: Aig,
    bits: FxHashMap<BvId, Vec<Lit>>,
    vars: FxHashMap<u16, Vec<Lit>>,
    ufs: Vec<UfApp>,
}

fn all_const(v: &[Lit]) -> bool {
    v.iter().all(|l| l.is_const())
}

fn const_bits(v: u128, w: usize) -> Vec<Lit> {
    (0..w).map(|i| Lit::from_bool(v >> i & 1 == 1)).collect()
}

impl Blaster<'_> {
    fn get(&self, id: BvId) -> Vec<Lit> {
        self.bits[&id].clone()
    }

    fn var_bits(&mut self, v: u16, w: u16) -> Vec<Lit> {
        if let Some(b) = self.vars.get(&v) {
            return b.clone();
        }
        let b: Vec<Lit> = (0..w).map(|_| self.aig.input()).collect();
        self.vars.insert(v, b.clone());
        b
    }

    fn uf(&mut self, key: UfKey, args: Vec<Vec<Lit>>, w: u16) -> Vec<Lit> {
        let out: Vec<Lit> = (0..w).map(|_| self.aig.input()).collect();
        self.ufs.push(UfApp { key, args, out: out.clone() });
        out
    }

    fn node_bits(&mut self, id: BvId) -> Result<Vec<Lit>, BlastError> {
        let w = self.dag.width(id);
        let n = w as usize;
        let exact = |a: &[Lit], b: &[Lit]| w <= MAX_EXACT_ARITH_WIDTH || all_const(a) || all_const(b);
        Ok(match self.dag.node(id) {
            BvNode::Const { val, .. } => const_bits(val, n),
            BvNode::Var { id: v, width } => self.var_bits(v, width),
            BvNode::Add(a, b) => {
                let (a, b) = (self.get(a), self.get(b));
                self.add(&a, &b, Lit::FALSE).0
            }
            BvNode::Sub(a, b) => {
                let (a, b) = (self.get(a), self.get(b));
                self.sub(&a, &b)
            }
            BvNode::Mul(a, b) => {
                let (a, b) = (self.get(a), self.get(b));
                if exact(&a, &b) {
                    self.mul(&a, &b)
                } else {
                    self.uf(UfKey::Mul(w), vec![a, b], w)
                }
            }
            BvNode::UDiv(a, b) | BvNode::URem(a, b) => {
                let rem = matches!(self.dag.node(id), BvNode::URem(..));
                let (a, b) = (self.get(a), self.get(b));
                if w <= MAX_EXACT_ARITH_WIDTH {
                    let (q, r) = self.udivrem(&a, &b);
                    if rem {
                        r
                    } else {
                        q
                    }
                } else {
                    self.uf(if rem { UfKey::URem(w) } else { UfKey::UDiv(w) }, vec![a, b], w)
                }
            }
            BvNode::SDiv(a, b) | BvNode::SRem(a, b) => {
                let rem = matches!(self.dag.node(id), BvNode::SRem(..));
                let (a, b) = (self.get(a), self.get(b));
                if w <= MAX_EXACT_ARITH_WIDTH {
                    self.sdivrem(&a, &b, rem)
                } else {
                    self.uf(if rem { UfKey::SRem(w) } else { UfKey::SDiv(w) }, vec![a, b], w)
                }
            }
            BvNode::And(a, b) | BvNode::Or(a, b) | BvNode::Xor(a, b) => {
                let node = self.dag.node(id);
                let (a, b) = (self.get(a), self.get(b));
                (0..n)
                    .map(|i| match node {
                        BvNode::And(..) => self.aig.and(a[i], b[i]),
                        BvNode::Or(..) => self.aig.or(a[i], b[i]),
                        _ => self.aig.xor(a[i], b[i]),
                    })
                    .collect()
            }
            BvNode::Not(a) => self.get(a).iter().map(|&l| !l).collect(),
            BvNode::Shl(a, b) | BvNode::LShr(a, b) | BvNode::AShr(a, b) => {
                let node = self.dag.node(id);
                let (a, b) = (self.get(a), self.get(b));
                self.shift(&a, &b, node)
            }
            BvNode::Popcnt(a) => {
                let a = self.get(a);
                let c = self.popcount(&a);
                resize(c, n)
            }
            BvNode::Clz(a) | BvNode::Ctz(a) => {
                let leading = matches!(self.dag.node(id), BvNode::Clz(..));
                let mut a = self.get(a);
                if leading {
                    a.reverse();
                }
                // thermometer: bit k says the lowest k + 1 bits are all zero
                let mut run = Lit::TRUE;
                let therm: Vec<Lit> = a
                    .iter()
                    .map(|&l| {
                        run = self.aig.and(run, !l);
                        run
                    })
                    .collect();
                let c = self.popcount(&therm);
                resize(c, n)
            }
            BvNode::Bswap(a) => {
                let a = self.get(a);
                a.chunks(8).rev().flatten().copied().collect()
            }
            BvNode::BitRev(a) => self.get(a).into_iter().rev().collect(),
            BvNode::Extract { src, lo, width } => self.get(src)[lo as usize..(lo + width) as usize].to_vec(),
            BvNode::Concat(hi, lo) => {
                let mut v = self.get(lo);
                v.extend(self.get(hi));
                v
            }
            BvNode::ZExt { src, .. } => resize(self.get(src), n),
            BvNode::SExt { src, .. } => {
                let mut v = self.get(src);
                let s = *v.last().unwrap();
                v.resize(n, s);
                v
            }
            BvNode::Eq(a, b) => {
                let (a, b) = (self.get(a), self.get(b));
                vec![self.eq(&a, &b)]
            }
            BvNode::ULt(a, b) => {
                let (a, b) = (self.get(a), self.get(b));
                vec![self.ult(&a, &b)]
            }
            BvNode::SLt(a, b) => {
                let (mut a, mut b) = (self.get(a), self.get(b));
                let top = a.len() - 1;
                a[top] = !a[top];
                b[top] = !b[top];
                vec![self.ult(&a, &b)]
            }
            BvNode::Ite { cond, then_v, else_v } => {
                let (c, t, e) = (self.get(cond)[0], self.get(then_v), self.get(else_v));
                (0..n).map(|i| self.aig.mux(c, t[i], e[i])).collect()
            }
            BvNode::FpAtom { kind, width, args, arity } => {
                let a = args[..arity as usize].iter().map(|&a| self.get(a)).collect();
                self.uf(UfKey::Fp(kind, width), a, width)
            }
            BvNode::Load { mem, region, offset, bytes } => {
                let off = self.get(offset);
                let mut out = Vec::with_capacity(n);
                for k in 0..bytes as u128 {
                    let kb = const_bits(k, off.len());
                    let addr = self.add(&off, &kb, Lit::FALSE).0;
                    out.extend(self.read_byte(mem, region, &addr)?);
                }
                out
            }
        })
    }

    fn read_byte(&mut self, mem: MemId, region: u16, addr: &[Lit]) -> Result<Vec<Lit>, BlastError> {
        let mut stores = Vec::new();
        let mut m = mem;
        while let MemNode::Store { mem: prev, region: r, offset, val } = self.dag.mem(m) {
            if r == region {
                stores.push((offset, val));
            }
            m = prev;
        }
        let mut cur = self.init_byte(region, addr)?;
        // oldest first, so a later store wins
        for &(offset, val) in stores.iter().rev() {
            let (so, v) = (self.get(offset), self.get(val));
            let rel = self.sub(addr, &so);
            for j in 0..v.len() / 8 {
                let hit = self.eq_const(&rel, j as u128);
                for (bit, c) in cur.iter_mut().enumerate() {
                    *c = self.aig.mux(hit, v[8 * j + bit], *c);
                }
            }
        }
        Ok(cur)
    }

    fn init_byte(&mut self, region: u16, addr: &[Lit]) -> Result<Vec<Lit>, BlastError> {
        let r = self.dag.region(region);
        if all_const(addr) {
            let a = addr.iter().enumerate().fold(0u128, |acc, (i, l)| acc | ((*l == Lit::TRUE) as u128) << i);
            return Ok(if a < r.cap as u128 { self.var_bits(r.base_var + a as u16, 8) } else { vec![Lit::FALSE; 8] });
        }
        if r.cap > MAX_SYMBOLIC_REGION {
            return Err(BlastError::Unsupported("a load at a symbolic offset into a region over 256 bytes"));
        }
        let mut acc = vec![Lit::FALSE; 8];
        for i in 0..r.cap {
            let hit = self.eq_const(addr, i as u128);
            let b = self.var_bits(r.base_var + i, 8);
            for (a, &bit) in acc.iter_mut().zip(&b) {
                let t = self.aig.and(hit, bit);
                *a = self.aig.or(*a, t);
            }
        }
        Ok(acc)
    }

    fn congruence(&mut self) -> Result<Lit, BlastError> {
        let mut acc = Lit::TRUE;
        let mut pairs = 0;
        let ufs = std::mem::take(&mut self.ufs);
        for i in 0..ufs.len() {
            for j in i + 1..ufs.len() {
                let (p, q) = (&ufs[i], &ufs[j]);
                if p.key != q.key || p.args.iter().zip(&q.args).any(|(a, b)| a.len() != b.len()) {
                    continue;
                }
                pairs += 1;
                if pairs > MAX_UF_PAIRS {
                    return Err(BlastError::Budget);
                }
                let mut same = Lit::TRUE;
                for (a, b) in p.args.iter().zip(&q.args) {
                    let e = self.eq(a, b);
                    same = self.aig.and(same, e);
                }
                if let UfKey::Mul(_) = p.key {
                    let x = self.eq(&p.args[0], &q.args[1]);
                    let y = self.eq(&p.args[1], &q.args[0]);
                    let swapped = self.aig.and(x, y);
                    same = self.aig.or(same, swapped);
                }
                let out = self.eq(&p.out, &q.out);
                let c = self.aig.or(!same, out);
                acc = self.aig.and(acc, c);
            }
        }
        Ok(acc)
    }

    /// `a + b + cin` and the carry out
    fn add(&mut self, a: &[Lit], b: &[Lit], cin: Lit) -> (Vec<Lit>, Lit) {
        let mut c = cin;
        let mut out = Vec::with_capacity(a.len());
        for i in 0..a.len() {
            let t = self.aig.xor(a[i], b[i]);
            out.push(self.aig.xor(t, c));
            let g = self.aig.and(a[i], b[i]);
            let p = self.aig.and(c, t);
            c = self.aig.or(g, p);
        }
        (out, c)
    }

    fn sub(&mut self, a: &[Lit], b: &[Lit]) -> Vec<Lit> {
        let nb: Vec<Lit> = b.iter().map(|&l| !l).collect();
        self.add(a, &nb, Lit::TRUE).0
    }

    fn neg(&mut self, a: &[Lit]) -> Vec<Lit> {
        let z = vec![Lit::FALSE; a.len()];
        self.sub(&z, a)
    }

    fn eq(&mut self, a: &[Lit], b: &[Lit]) -> Lit {
        let mut r = Lit::TRUE;
        for i in 0..a.len() {
            let x = self.aig.xor(a[i], b[i]);
            r = self.aig.and(r, !x);
        }
        r
    }

    fn eq_const(&mut self, a: &[Lit], k: u128) -> Lit {
        if a.len() < 128 && k >> a.len() != 0 {
            return Lit::FALSE;
        }
        let mut r = Lit::TRUE;
        for (i, &l) in a.iter().enumerate() {
            r = self.aig.and(r, if k >> i & 1 == 1 { l } else { !l });
        }
        r
    }

    /// The borrow out of `a − b`
    fn ult(&mut self, a: &[Lit], b: &[Lit]) -> Lit {
        let mut borrow = Lit::FALSE;
        for i in 0..a.len() {
            let t = self.aig.xor(a[i], b[i]);
            let g = self.aig.and(!a[i], b[i]);
            let p = self.aig.and(!t, borrow);
            borrow = self.aig.or(g, p);
        }
        borrow
    }

    fn mul(&mut self, a: &[Lit], b: &[Lit]) -> Vec<Lit> {
        let w = a.len();
        let (a, b) = if all_const(a) && !all_const(b) { (b, a) } else { (a, b) };
        if all_const(b) {
            let c = b.iter().enumerate().fold(0u128, |acc, (i, l)| acc | ((*l == Lit::TRUE) as u128) << i);
            return self.mul_const(a, c);
        }
        let mut acc = vec![Lit::FALSE; w];
        for i in 0..w {
            if b[i] == Lit::FALSE {
                continue;
            }
            let pp: Vec<Lit> = (0..w - i).map(|j| self.aig.and(a[j], b[i])).collect();
            let (s, _) = self.add(&acc[i..], &pp, Lit::FALSE);
            acc[i..].copy_from_slice(&s);
        }
        acc
    }

    /// `a · c` from the non-adjacent form of `c`: an add or subtract of a shifted `a` per nonzero
    /// digit (so `−a` is one negation and `a · 0xff00` one subtraction)
    fn mul_const(&mut self, a: &[Lit], c: u128) -> Vec<Lit> {
        let w = a.len();
        let mut acc = vec![Lit::FALSE; w];
        let mut k = c;
        for i in 0..w {
            if k == 0 {
                break;
            }
            if k & 1 == 1 {
                // digit −1 where the run of ones goes on (k = ...11), +1 otherwise
                let minus = k & 3 == 3;
                let s = if minus {
                    k = k.wrapping_add(1);
                    self.sub(&acc[i..], &a[..w - i])
                } else {
                    k -= 1;
                    self.add(&acc[i..], &a[..w - i], Lit::FALSE).0
                };
                acc[i..].copy_from_slice(&s);
            }
            k >>= 1;
        }
        acc
    }

    /// Restoring division; `x / 0` comes out all ones and `x % 0` as `x`
    fn udivrem(&mut self, a: &[Lit], b: &[Lit]) -> (Vec<Lit>, Vec<Lit>) {
        let w = a.len();
        let mut r = vec![Lit::FALSE; w + 1];
        let mut bx = b.to_vec();
        bx.push(Lit::FALSE);
        let mut q = vec![Lit::FALSE; w];
        for i in (0..w).rev() {
            r.pop();
            r.insert(0, a[i]);
            let nb: Vec<Lit> = bx.iter().map(|&l| !l).collect();
            let (diff, carry) = self.add(&r, &nb, Lit::TRUE);
            // no borrow: r >= b
            for k in 0..=w {
                r[k] = self.aig.mux(carry, diff[k], r[k]);
            }
            q[i] = carry;
        }
        r.pop();
        (q, r)
    }

    /// SMT-LIB signed division and remainder from the magnitudes
    fn sdivrem(&mut self, a: &[Lit], b: &[Lit], rem: bool) -> Vec<Lit> {
        let top = a.len() - 1;
        let (sa, sb) = (a[top], b[top]);
        let na = self.neg(a);
        let nb = self.neg(b);
        let ua: Vec<Lit> = (0..a.len()).map(|i| self.aig.mux(sa, na[i], a[i])).collect();
        let ub: Vec<Lit> = (0..b.len()).map(|i| self.aig.mux(sb, nb[i], b[i])).collect();
        let (q, r) = self.udivrem(&ua, &ub);
        let (v, s) = if rem { (r, sa) } else { (q, self.aig.xor(sa, sb)) };
        let nv = self.neg(&v);
        (0..v.len()).map(|i| self.aig.mux(s, nv[i], v[i])).collect()
    }

    /// Barrel shifter; an amount of the width or more shifts everything out
    fn shift(&mut self, a: &[Lit], amt: &[Lit], kind: BvNode) -> Vec<Lit> {
        let w = a.len();
        let left = matches!(kind, BvNode::Shl(..));
        let fill = if matches!(kind, BvNode::AShr(..)) { a[w - 1] } else { Lit::FALSE };
        let mut cur = a.to_vec();
        let mut over = Lit::FALSE;
        for (j, &s) in amt.iter().enumerate() {
            if j >= 64 || (1usize << j) >= w {
                over = self.aig.or(over, s);
                continue;
            }
            let step = 1usize << j;
            let shifted: Vec<Lit> = (0..w)
                .map(|i| match left {
                    true if i >= step => cur[i - step],
                    true => Lit::FALSE,
                    false if i + step < w => cur[i + step],
                    false => fill,
                })
                .collect();
            cur = (0..w).map(|i| self.aig.mux(s, shifted[i], cur[i])).collect();
        }
        (0..w).map(|i| self.aig.mux(over, fill, cur[i])).collect()
    }

    /// The number of set bits, by an adder tree
    fn popcount(&mut self, bits: &[Lit]) -> Vec<Lit> {
        let mut nums: Vec<Vec<Lit>> = bits.iter().map(|&b| vec![b]).collect();
        while nums.len() > 1 {
            let mut next = Vec::with_capacity(nums.len().div_ceil(2));
            for pair in nums.chunks(2) {
                if let [x, y] = pair {
                    let w = x.len().max(y.len());
                    let (x, y) = (resize(x.clone(), w), resize(y.clone(), w));
                    let (mut s, c) = self.add(&x, &y, Lit::FALSE);
                    s.push(c);
                    next.push(s);
                } else {
                    next.push(pair[0].clone());
                }
            }
            nums = next;
        }
        nums.pop().unwrap_or_default()
    }
}

fn resize(mut v: Vec<Lit>, n: usize) -> Vec<Lit> {
    v.resize(n, Lit::FALSE);
    v
}
