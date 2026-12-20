//! Static checks for complete CS, VS and FS programs. See the V3D 7.1 QPU
//! card §§1.2–1.4, 4 and 6.2. The compiler uses in-buffer relative branches,
//! one outstanding TMU request and the three-slot termination tail from §5.

use alloc::{format, string::String, vec, vec::Vec};
use crate::decode::decode;
use crate::isa::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delay {
    None,
    Branch,
    Switch,
    End,
}

#[derive(Clone, Copy)]
pub(crate) struct Issue {
    pub insn: Instruction,
    pub reads: u64,
    pub writes: u64,
    pub delay: Delay,
    pub target: bool,
    pub depth: bool,
}

impl Issue {
    pub fn new(insn: Instruction) -> Result<Self, &'static str> {
        let mut reads = 0u64;
        let mut writes = 0u64;
        match insn {
            Instruction::Branch(b) => {
                if b.bdi == BranchTarget::Regfile || b.bdu == Some(BranchTarget::Regfile) {
                    reads |= 1 << b.raddr_a;
                }
            }
            Instruction::Alu(a) => {
                for src in a.sources() {
                    if let Src::Rf(r) = src {
                        reads |= 1 << r;
                    }
                }
                writes = u64::from(a.sig.writes_rf0());
                let mut magic = 0u64;
                for dst in a.destinations() {
                    let (mask, index) = match dst {
                        Dst::Rf(r) => (&mut writes, r),
                        Dst::Magic(Magic::Nop) => continue,
                        Dst::Magic(m) => (&mut magic, m as u8),
                    };
                    if *mask & (1 << index) != 0 {
                        return Err("multiple writes to one destination");
                    }
                    *mask |= 1 << index;
                }
            }
        }
        Ok(Self { insn, reads, writes, delay: Delay::None, target: false, depth: false })
    }
}

pub(crate) fn destination(pc: usize, b: Branch, len: usize) -> Result<usize, String> {
    if b.bdi != BranchTarget::Rel {
        return Err(format!("pc {pc}: unresolved external branch target"));
    }
    pc.checked_add_signed(4 + (b.offset as i32 / 8) as isize)
        .filter(|&to| to < len)
        .ok_or_else(|| format!("pc {pc}: branch target outside shader"))
}

pub(crate) fn program(words: &[u64], threads: u8, z_writes: &[usize]) -> Result<Vec<Issue>, String> {
    if !matches!(threads, 2 | 4) {
        return Err(format!("invalid thread count {threads}"));
    }
    let mut ops = Vec::with_capacity(words.len());
    for (pc, &word) in words.iter().enumerate() {
        let op = decode(word).and_then(Issue::new).map_err(|why| format!("pc {pc}: {why}"))?;
        if threads == 4 && (op.reads | op.writes) >> 32 != 0 {
            return Err(format!("pc {pc}: register exceeds four-thread rf0..rf31"));
        }
        ops.push(op);
    }
    for &pc in z_writes {
        let Some(op) = ops.get_mut(pc) else {
            return Err(format!("pc {pc}: TLB Z write outside shader"));
        };
        if !matches!(op.insn, Instruction::Alu(a) if a.destinations().iter()
            .any(|dst| matches!(dst, Dst::Magic(Magic::Tlb | Magic::Tlbu))))
        {
            return Err(format!("pc {pc}: expected TLB Z write"));
        }
        op.depth = true;
    }

    let mut terminated = false;
    for pc in 0..ops.len() {
        let (delay, count) = match ops[pc].insn {
            Instruction::Branch(b) => {
                if pc + 3 >= ops.len() {
                    return Err(format!("pc {pc}: missing branch delay slots"));
                }
                let to = destination(pc, b, ops.len())?;
                ops[to].target = true;
                (Delay::Branch, 3)
            }
            Instruction::Alu(a) if a.sig.thrsw() => {
                if pc + 4 == ops.len() {
                    terminated = true;
                    (Delay::End, 3)
                } else if pc + 2 < ops.len() {
                    (Delay::Switch, 2)
                } else {
                    return Err(format!("pc {pc}: truncated thrsw delay slots"));
                }
            }
            _ => continue,
        };
        if ops[pc].delay != Delay::None {
            return Err(format!("pc {pc}: branch or thrsw in a delay slot"));
        }
        for op in &mut ops[pc+1..=pc+count] {
            op.delay = delay;
        }
    }
    if !terminated {
        return Err("expected final thrsw with three thrend delay slots".into());
    }
    Ok(ops)
}

// Provisional timings. The varying and color pack chains forward in one
// instruction in §5. Other loads and partial writes get a spare cycle.
// SFU and Z have the longer conservative barrier pending silicon timing.
const LOAD_DISTANCE: usize = 2;
const SFU_DISTANCE: usize = 4;
const Z_DISTANCE: usize = 4;

pub(crate) struct Scoreboard {
    ready: [usize; 64],
    unifa: usize,
    depth: usize,
}

impl Scoreboard {
    pub fn new() -> Self {
        Self { ready: [0; 64], unifa: 0, depth: 0 }
    }

    pub fn earliest(&self, op: &Issue) -> (usize, &'static str) {
        let mut when = 0;
        let mut why = "register read or write too soon";
        let mut used = op.reads | op.writes;
        while used != 0 {
            when = when.max(self.ready[used.trailing_zeros() as usize]);
            used &= used - 1;
        }
        if matches!(op.insn, Instruction::Alu(a) if matches!(a.sig, Sig::Ldunifa | Sig::Ldunifarf))
            && self.unifa > when
        {
            when = self.unifa;
            why = "unifa requires three intervening instructions";
        }
        if self.depth > when && op.insn != Instruction::Alu(Alu::default()) {
            when = self.depth;
            why = "expected nop barrier after TLB Z write";
        }
        (when, why)
    }

    pub fn issue(&mut self, pc: usize, op: &Issue) {
        let Instruction::Alu(a) = op.insn else { return };
        if op.depth {
            self.depth = pc + Z_DISTANCE;
        }
        if a.destinations().contains(&Dst::Magic(Magic::Unifa)) {
            self.unifa = pc + 4;
        }
        if let Dst::Rf(r) = a.add.dst {
            if a.add.op.sfu() {
                self.ready[r as usize] = pc + SFU_DISTANCE;
            } else if a.add.op.vpm_load() || a.add.pack != Pack::None {
                self.ready[r as usize] = pc + LOAD_DISTANCE;
            }
        }
        if let Dst::Rf(r) = a.mul.dst {
            if a.mul.pack != Pack::None {
                self.ready[r as usize] = pc + LOAD_DISTANCE;
            }
        }
        if !a.sig.ldvary() {
            if let Some(Dst::Rf(r)) = a.sig_dst {
                self.ready[r as usize] = pc + LOAD_DISTANCE;
            }
            if a.sig.writes_rf0() {
                self.ready[0] = pc + LOAD_DISTANCE;
            }
        }
    }
}

#[derive(Default)]
enum Tmu {
    #[default]
    Idle,
    Config { words: u8, t: bool, coordinates: bool },
    WriteData,
    WritePending,
    Requested,
    Response(u8),
}

impl Tmu {
    fn finish(&mut self) -> Result<(), &'static str> {
        match self {
            Self::Idle | Self::Response(1..) => {
                *self = Self::Idle;
                Ok(())
            }
            _ => Err("unfinished TMU request or configuration"),
        }
    }

    fn issue(&mut self, a: Alu) -> Result<(), &'static str> {
        use Magic::*;
        let mut port = None;
        for dst in a.destinations() {
            if let Dst::Magic(m) = dst {
                if matches!(m as u8, 10..=13 | 32..=46) && port.replace(m).is_some() {
                    return Err("simultaneous writes to TMU ports");
                }
            }
        }
        if a.sig.ldtmu() {
            // Return count is in P0, external to the code (§5.4 of GPU card).
            let Self::Response(n) = self else { return Err("ldtmu without completed thrsw") };
            if *n == 4 {
                return Err("more than four ldtmu words per request");
            }
            *n += 1;
        }
        if a.sig.wrtmuc() && port.is_some() {
            return Err("wrtmuc must precede TMU writes");
        }
        if a.sig.wrtmuc() || port == Some(Tmuc) {
            if let Self::Config { words, coordinates: false, .. } = self {
                if *words == 3 {
                    return Err("too many TMU config words");
                }
                *words += 1;
            } else {
                self.finish()?;
                *self = Self::Config { words: 1, t: false, coordinates: false };
            }
        } else if let Some(m) = port {
            match m {
                Tmud => {
                    if !matches!(self, Self::WriteData) {
                        self.finish()?;
                    }
                    *self = Self::WriteData;
                }
                Tmua | Tmuau => {
                    if matches!(self, Self::WriteData) {
                        *self = Self::WritePending;
                    } else {
                        self.finish()?;
                        *self = Self::Requested;
                    }
                }
                Tmul => {}
                _ => {
                    let Self::Config { t, coordinates, .. } = self else {
                        return Err("texture coordinate without prior wrtmuc or tmuc");
                    };
                    *coordinates = true;
                    match m {
                        Tmut => *t = true,
                        Tmus | Tmuscm | Tmusf | Tmuslod if !*t => return Err("expected tmut before tmus"),
                        Tmus | Tmuscm | Tmusf | Tmuslod | Tmuhs | Tmuhscm | Tmuhsf | Tmuhslod => {
                            *self = Self::Requested;
                        }
                        _ => {}
                    }
                }
            }
        }
        if a.add.op == Add::Tmuwt && matches!(self, Self::WritePending) {
            *self = Self::Idle;
        }
        if a.sig.thrsw() && matches!(self, Self::Requested) {
            if port.is_some() {
                return Err("thrsw must follow TMU request");
            }
            *self = Self::Response(0);
        }
        Ok(())
    }
}

// An explicit rf0 write can be consumed on one side of a branch and still
// clobbered on the other. Visit each (word, state) at most once, including
// loop back edges. Virtual live ranges are checked separately in regalloc.
fn check_rf0(ops: &[Issue]) -> Result<(), String> {
    const EMPTY: u8 = 1;
    const UNREAD: u8 = 2;
    const READ: u8 = 4;
    let mut seen = vec![0u8; ops.len()];
    let mut paths = vec![(0, EMPTY)];
    while let Some((mut pc, mut state)) = paths.pop() {
        while pc < ops.len() && seen[pc] & state == 0 {
            seen[pc] |= state;
            let op = &ops[pc];
            if op.reads & 1 != 0 {
                if state == EMPTY {
                    return Err(format!("pc {pc}: rf0 read before definition"));
                }
                state = READ;
            }
            if op.writes & 1 != 0 {
                if state == UNREAD && matches!(op.insn, Instruction::Alu(a) if a.sig.writes_rf0()) {
                    return Err(format!("pc {pc}: implicit rf0 write clobbers unread value"));
                }
                state = UNREAD;
            }
            if pc >= 3 && op.delay == Delay::Branch {
                if let Instruction::Branch(b) = ops[pc-3].insn {
                    paths.push((destination(pc-3, b, ops.len())?, state));
                    if b.cond == BranchCond::Always {
                        break;
                    }
                }
            }
            pc += 1;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Streams {
    unifa: bool,
    awaiting_unifa: bool,
    vpm_pending: bool,
    varying: Option<u8>,
    tmu: Tmu,
}

impl Streams {
    // All nonlocal edges enter with the same (drained) stream state. Branch
    // slots cannot start transactions or leave a pending multi-cycle write.
    fn boundary(&mut self) -> Result<(), &'static str> {
        if self.varying.is_some() {
            return Err("control flow splits ldvary and fadd");
        }
        if self.awaiting_unifa {
            return Err("unifa sequence crosses control flow");
        }
        self.unifa = false;
        if self.vpm_pending {
            return Err("missing vpmwt before control flow");
        }
        self.tmu.finish()
    }

    fn check(&mut self, op: &Issue, end: bool) -> Result<(), &'static str> {
        if op.target {
            if op.delay != Delay::None {
                return Err("branch into delay slot");
            }
            self.boundary()?;
        }
        let Instruction::Alu(a) = op.insn else { return self.boundary() };
        let dst = a.destinations();
        let magic = |m| dst.contains(&Dst::Magic(m));
        let vpm_store = a.add.op.vpm_store() || magic(Magic::Vpm) || magic(Magic::Vpmu);
        let unifa_load = matches!(a.sig, Sig::Ldunifa | Sig::Ldunifarf);
        if op.delay != Delay::None {
            if op.delay == Delay::End && (op.reads | op.writes) & 0b1100 != 0 {
                return Err("rf2 or rf3 in thrend delay slot");
            }
            if magic(Magic::Sync) || magic(Magic::Syncu) || magic(Magic::Syncb) {
                return Err("TSY in delay slot");
            }
            if a.mul.op == Mul::Multop || a.sig != Sig::None || a.add.op.vpm_load()
                || vpm_store || dst.iter().any(|d| matches!(d, Dst::Magic(m) if *m != Magic::Nop))
            {
                return Err("restricted operation in delay slot");
            }
            if op.delay != Delay::Switch
                && (a.add.op.sfu() || a.add.pack != Pack::None || a.mul.pack != Pack::None)
            {
                return Err("delayed write across branch or thrend");
            }
        }

        if let Some(r) = self.varying.take() {
            if a.add != Slot::new(Add::Fadd, a.add.dst, Src::Rf(0), Src::Rf(r))
                || matches!(a.cond.actions()?.0, Action::If(_))
            {
                return Err("ldvary requires aligned fadd of rf0 and its destination");
            }
            if a.sig.ldunif() || a.sig == Sig::Ldunifa {
                return Err("implicit uniform load conflicts with varying interpolation");
            }
        }
        if a.sig.ldvary() {
            let Some(Dst::Rf(r)) = a.sig_dst else { return Err("ldvary must target a register") };
            if a.sig.ldunif() {
                return Err("ldunif conflicts with ldvary on rf0");
            }
            self.varying = Some(r);
        }
        if magic(Magic::Unifa) {
            if unifa_load || a.sig.thrsw() {
                return Err("conflicting unifa setup");
            }
            self.unifa = true;
            self.awaiting_unifa = true;
        }
        if unifa_load {
            if !self.unifa {
                return Err("ldunifa without local unifa setup");
            }
            self.awaiting_unifa = false;
        }
        if a.sig.thrsw() {
            if self.awaiting_unifa {
                return Err("unifa sequence crosses thrsw");
            }
            self.unifa = false;
        }
        if a.add.op == Add::Vpmwt {
            if vpm_store {
                return Err("vpmwt concurrent with store");
            }
            self.vpm_pending = false;
        }
        if a.add.op.vpm_load() && self.vpm_pending {
            return Err("missing vpmwt before VPM read");
        }
        self.vpm_pending |= vpm_store;
        self.tmu.issue(a)?;
        if end {
            if op.depth {
                return Err("TLB Z write at thrend");
            }
            self.boundary()?;
        }
        Ok(())
    }
}

/// Check a complete shader with color-only tile writes.
pub fn validate(words: &[u64], threads: u8) -> Result<(), String> {
    validate_with_z(words, threads, &[])
}

/// Depth is selected by external TLB uniforms. Supply the word indices of
/// those writes so the validator can check the provisional post-Z barrier.
pub fn validate_with_z(words: &[u64], threads: u8, z_writes: &[usize]) -> Result<(), String> {
    let ops = program(words, threads, z_writes)?;
    let mut score = Scoreboard::new();
    let mut streams = Streams::default();
    for (pc, op) in ops.iter().enumerate() {
        let (when, why) = score.earliest(op);
        if when > pc {
            return Err(format!("pc {pc}: {why}"));
        }
        streams.check(op, pc + 4 == ops.len()).map_err(|why| format!("pc {pc}: {why}"))?;
        score.issue(pc, op);
    }
    if ops.iter().any(|op| (op.reads | op.writes) & 1 != 0) {
        check_rf0(&ops)?;
    }
    Ok(())
}
