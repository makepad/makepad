//! An exhaustive litmus model of how JIT code becomes runnable on other cores: the slot word's
//! publication (`verdicts.rs` `SlotWord::commit_install`, with the arm64 receiver thunk's head kept
//! in step under its claim), sealed code pages and `CODE_SYNC_EPOCH` (`os/mem.rs`), the receivers
//! that read the epoch, `membarrier(SYNC_CORE)`, `fork()`, and the in-place retirement
//! `invalid::trap_fill`.
//!
//! Hardware stress tests sample one machine's timing. This walks every interleaving of two or three
//! cores (PEs) running small programs built from those protocols' steps, on a machine as weak as
//! the architectures allow:
//! - stores wait in a store buffer: x86-64 drains it in order (TSO); arm64 drains a store once no
//!   earlier store to its word waits, and a release store only once no earlier store waits;
//! - an arm64 plain load may be satisfied after the load that follows it;
//! - a core may fetch any executable code word at any moment, also before it loads the pointer that
//!   leads there, and runs what it fetched until a context synchronisation discards it: `isb` (or
//!   a serialising instruction), an exception return, `membarrier(SYNC_CORE)`, an x86-64 TLB
//!   shootdown IPI. arm64 TLB maintenance alone does not discard fetched instructions;
//! - arm64 instruction fetch sees RW-alias writes only after cache maintenance: by address on a
//!   readable page, or a `dsb ish` where `CTR_EL0.{IDC,DIC} = (1,1)`. x86-64 fetch is coherent with
//!   stores. A core that fetches code while it is written may get a torn instruction;
//! - a fetch from a page that is not executable faults: within a trap fill's transit the handler
//!   (`transit_wait`) waits for `TRANSIT_SEQ` to turn even and returns (ERET/IRET), elsewhere the
//!   process dies.
//!
//! Each test explores every reachable state breadth first and names every kind of violation it
//! meets with the shortest trace that reaches it. No unsafe code, no OS calls: it runs anywhere.
#![forbid(unsafe_code)]

use std::collections::hash_map::Entry;
use std::collections::VecDeque;

use crate::fxhash::HashMap;

/// Cores: each runs one litmus program.
const PES: usize = 3;
/// Code words (`CodeAddr`).
const CODES: usize = 3;
/// Data words (`DataAddr`).
const DATA: usize = 7;
/// Stores a core can have waiting (a full buffer waits for a drain).
const STORE_BUF: usize = 4;

/// A core's registers: the dispatch target, the epoch read, the guard read, the claimed sequence.
const R_TARGET: usize = 0;
const R_EPOCH: usize = 1;
const R_GUARD: usize = 2;
const R_SEQ: usize = 3;

/// The historical receivers' guard (`HydrateState`): no trap fill can have run while `DEFERRED`.
const DEFERRED: u8 = 1;
const READY: u8 = 0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Isa {
    /// `idc_dic`: `CTR_EL0.{IDC,DIC} = (1,1)` (Apple M1..M5), where a `dsb ish` makes written code
    /// fetchable; else `dc cvau` + `ic ivau` by address, which fault on an inaccessible page.
    Arm64 { idc_dic: bool },
    /// FIFO store buffer, instruction fetch coherent with stores, early speculative fetch.
    X86_64Tso,
}

const GENERIC_ARM64: Isa = Isa::Arm64 { idc_dic: false };
const APPLE_ARM64: Isa = Isa::Arm64 { idc_dic: true };

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Perm {
    ProtNone,
    ProtRead,
    ProtRx,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum CodeWord {
    /// bytes nothing wrote: fatal to run
    ZeroUninit,
    ValidStub,
    ValidBodyA,
    ValidBodyB,
    /// `invalid::TRAP`: a retired body
    Trap,
    /// fetched while being written: fatal to run
    Torn,
}

impl CodeWord {
    fn bit(self) -> u8 {
        1 << self as u8
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum CodeAddr {
    /// the slot's permanent lazy stub
    Stub,
    BodyA,
    BodyB,
}

impl CodeAddr {
    const ALL: [CodeAddr; CODES] = [CodeAddr::Stub, CodeAddr::BodyA, CodeAddr::BodyB];
    fn ix(self) -> usize {
        self as usize
    }
    fn bit(self) -> u8 {
        1 << self as u8
    }
    fn of(v: u8) -> CodeAddr {
        CodeAddr::ALL[v as usize]
    }
}

/// A set of code words (the pages a step covers).
#[derive(Clone, Copy, PartialEq, Eq)]
struct Mask(u8);

impl Mask {
    fn of(addrs: &[CodeAddr]) -> Mask {
        Mask(addrs.iter().fold(0, |m, a| m | a.bit()))
    }
    fn has(self, a: CodeAddr) -> bool {
        self.0 & a.bit() != 0
    }
    fn addrs(self) -> impl Iterator<Item = CodeAddr> {
        CodeAddr::ALL.into_iter().filter(move |a| self.has(*a))
    }
}

impl std::fmt::Debug for Mask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.addrs()).finish()
    }
}

/// Word 0 of a receiver thunk (arm64 `b +4` or a CMODX `b target`; x86-64 `jmp +3` or `jmp rel32`).
/// One aligned store replaces it, so a fetch sees the old or the new branch, never a mix.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum ThunkHead {
    /// on to the table-word path and its receiver
    TableFallback,
    /// straight to sealed code
    Direct(CodeAddr),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum DataAddr {
    /// the slot's body word: its dispatch target
    BodyWord,
    /// the slot's publication sequence: even when stable, odd while claimed
    SeqWord,
    CodeSyncEpoch,
    /// the historical receivers' guard (`DEFERRED` / `READY`)
    GuardState,
    TransitSeq,
    /// a released JIT thread block's `TLS_SYNC_EPOCH`, for the thread that takes the block next
    TlsBlock,
    /// a thread was spawned (in a forked child)
    Spawned,
}

impl DataAddr {
    fn ix(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct StoreEntry {
    addr: DataAddr,
    val: u8,
    /// `stlr` / SeqCst
    release: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PeState {
    pc: u8,
    regs: [u8; 4],
    /// oldest first
    store_buf: [Option<StoreEntry>; STORE_BUF],
    /// fetched code this core runs until a context synchronisation
    prefetch: [Option<CodeWord>; CODES],
    head_prefetch: Option<ThunkHead>,
    /// `TLS_SYNC_EPOCH`: 0 for a thread that never synchronised
    tls_epoch: u8,
    /// the historical receivers' history entry for the slot: the target last synchronised
    tls_history: Option<CodeAddr>,
    /// arm64: the load after `pc` was satisfied first
    hoisted: bool,
    /// the first half of a write to executable code is done
    mid_write: bool,
    /// in the fault handler, waiting for the transit to end
    in_fault: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct MemState {
    data: [u8; DATA],
    /// what the RW alias holds
    code_rw: [CodeWord; CODES],
    /// what instruction fetch sees
    code_icache: [CodeWord; CODES],
    perm: [Perm; CODES],
    /// thunk word 0: patched and made fetchable in one step (arm64's `patch_code_u32` synchronises
    /// it, x86-64 fetch is coherent)
    head: ThunkHead,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct MachineState {
    pe: [PeState; PES],
    mem: MemState,
}

impl MachineState {
    /// What core `p` loads from `a`: its own newest waiting store, else memory.
    fn read(&self, p: usize, a: DataAddr) -> u8 {
        self.pe[p].store_buf.iter().rev().flatten().find(|e| e.addr == a).map_or(self.mem.data[a.ix()], |e| e.val)
    }
    /// The first `n` waiting stores of core `p` reach memory, oldest first.
    fn drain(&mut self, p: usize, n: usize) {
        for i in 0..n {
            if let Some(e) = self.pe[p].store_buf[i].take() {
                self.mem.data[e.addr.ix()] = e.val;
            }
        }
        self.pe[p].store_buf.rotate_left(n);
    }
    /// A barrier, an RMW or a system call: every waiting store reaches memory.
    fn drain_all(&mut self, p: usize) {
        self.drain(p, STORE_BUF);
    }
    fn load(&mut self, p: usize, a: DataAddr, acquire: bool, isa: Isa) -> u8 {
        if acquire && isa != Isa::X86_64Tso {
            // `ldar` is not satisfied before an earlier `stlr` is observed (RCsc)
            if let Some(last) = self.pe[p].store_buf.iter().rposition(|e| e.is_some_and(|e| e.release)) {
                self.drain(p, last + 1);
            }
        }
        self.read(p, a)
    }
    /// Buffers a store; false when the buffer is full.
    fn push_store(&mut self, p: usize, e: StoreEntry) -> bool {
        match self.pe[p].store_buf.iter_mut().find(|s| s.is_none()) {
            Some(slot) => {
                *slot = Some(e);
                true
            }
            None => false,
        }
    }
    /// A context synchronisation on core `p`: it discards what it fetched.
    fn clear_pipeline(&mut self, p: usize) {
        self.pe[p].prefetch = [None; CODES];
        self.pe[p].head_prefetch = None;
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Receiver {
    /// `AppleEpochReceiver`: an `isb` when the epoch read differs from `TLS_SYNC_EPOCH`, which then
    /// takes it.
    Epoch,
    /// the historical `AppleReceivers`: an `isb` unless the guard reads `DEFERRED` and the history
    /// entry names the target, which it then names; `guard: false` skips the guard
    History { guard: bool },
}

#[derive(Clone, Copy, Debug)]
enum Op {
    /// code bytes through the RW alias; in two halves when the page is executable (torn between)
    WriteCode(CodeAddr, CodeWord),
    /// `try_sync_icache` / `flush_code`, ending in `dsb ish; isb`
    SyncIcache(Mask),
    /// `mprotect`; an x86-64 downgrade shoots down every core's TLB by IPI
    Protect(Mask, Perm),
    MembarrierSyncCore,
    /// `CODE_SYNC_EPOCH.fetch_add(1, Release)`
    BumpEpoch,
    /// the sequence's CAS even -> odd (AcqRel), retried until it wins
    Claim,
    /// `body.store(target, SeqCst)`: arm64 `stlr`, x86-64 `xchg`
    StoreBody(CodeAddr),
    /// `patch_code_u32` / `patch_code_u64` of thunk word 0, synchronised
    PatchHead(ThunkHead),
    /// `sequence.store(claimed + 1, Release)`
    ReleaseSeq,
    /// `TRANSIT_SEQ.fetch_add(1, SeqCst)`
    TransitStep,
    /// the child's code pages after `fork()` (`code_regions_after_fork`)
    Fork { preserve_frontier: bool, frontier: Mask },
    StoreRelease(DataAddr, u8),
    /// a thread ends: its block, with its `TLS_SYNC_EPOCH`, goes to the next thread
    HandOffTls,
    /// a code pointer this core already holds (a stale one into a retired body)
    Target(CodeAddr),
    Load { reg: usize, addr: DataAddr, acquire: bool },
    /// acquire loads until the word reaches the value
    AwaitAtLeast(DataAddr, u8),
    /// a thread takes a released block (acquire): `zeroed` as `tls_block_done` leaves it
    AdoptTls { zeroed: bool },
    /// a new thread starts once spawned, through an exception return
    Spawned,
    Gate(Receiver),
    /// run thunk word 0: a direct branch sets the target, the fallback goes to `table`
    ExecHead { table: u8 },
    /// run a call whose first bytes are word 0 and whose other bytes are the code word it names, as
    /// one instruction: `TableFallback` is a jump to itself
    ExecSplitCall,
    /// branch to the target and run its first instruction; `fresh`: the protocol promised the
    /// current bytes here (a stale older body is a violation, not only a torn or unwritten one)
    Exec { fresh: bool },
    Jump(u8),
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Op(usize),
    /// arm64: core `p` satisfies the load after its next one first
    Hoist(usize),
    Drain(usize, usize),
    Fetch(usize, CodeAddr),
    FetchHead(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum ViolationKind {
    /// ran bytes nothing wrote
    ZeroUninit,
    /// ran an instruction fetched while it was written
    Torn,
    /// ran an older body where the protocol promised the current bytes
    StaleCode,
    /// at quiescence the thunk head disagrees with the body word
    SplitBrain,
    /// a fault outside a transit, or cache maintenance on an inaccessible page
    FatalFault,
    /// no step is possible and a core has not finished
    Deadlock,
}

enum Outcome {
    Next(MachineState),
    /// the step ran a code word
    Ran(MachineState, CodeWord),
    Violation(ViolationKind, String),
}

/// One litmus test: the cores' programs and where they start.
struct Litmus {
    isa: Isa,
    pes: Vec<(&'static str, Vec<Op>)>,
    init: MachineState,
    /// the pages a trap fill takes out of reach: a fault there waits for the fill
    transit: Mask,
    /// the targets that get a direct head: a quiescent state's head must be the one for its body
    heads: Option<Mask>,
}

/// Bits of `Model::after`, past the code words' bits.
const FETCHES: u8 = 1 << 6;
const PATCHES: u8 = 1 << 7;

struct Model<'a> {
    t: &'a Litmus,
    /// per core and pc, what the rest of its program may do: the code words it changes, FETCHES,
    /// PATCHES (what a fetched word still has to be kept for)
    after: Vec<Vec<u8>>,
}

impl<'a> Model<'a> {
    fn new(t: &'a Litmus) -> Self {
        let after = t.pes.iter().map(|(_, ops)| {
            let mut after = vec![0u8; ops.len() + 1];
            loop {
                let mut changed = false;
                for pc in (0..ops.len()).rev() {
                    let own = match ops[pc] {
                        Op::WriteCode(c, _) => c.bit(),
                        Op::SyncIcache(m) => m.0,
                        Op::PatchHead(_) => PATCHES,
                        Op::Exec { .. } | Op::ExecHead { .. } | Op::ExecSplitCall => FETCHES,
                        _ => 0,
                    };
                    let next = match ops[pc] {
                        Op::Jump(to) => after[to as usize],
                        Op::ExecHead { table } => after[pc + 1] | after[table as usize],
                        _ => after[pc + 1],
                    };
                    if (own | next) & !after[pc] != 0 {
                        after[pc] |= own | next;
                        changed = true;
                    }
                }
                if !changed {
                    break after;
                }
            }
        }).collect();
        Model { t, after }
    }

    fn ops(&self, p: usize) -> &[Op] {
        &self.t.pes[p].1
    }

    fn running(&self, s: &MachineState, p: usize) -> bool {
        (s.pe[p].pc as usize) < self.ops(p).len()
    }

    /// What the cores' remaining programs may still do (`after`, over all cores).
    fn volatile(&self, s: &MachineState) -> u8 {
        (0..self.t.pes.len()).filter(|&p| self.running(s, p)).fold(0, |m, p| m | self.after[p][s.pe[p].pc as usize])
    }

    /// Whether core `p` may fetch now: it will run code later, it is not in its fault handler, and
    /// it has started.
    fn may_fetch(&self, s: &MachineState, p: usize) -> bool {
        let pc = s.pe[p].pc as usize;
        self.running(s, p) && self.after[p][pc] & FETCHES != 0 && !s.pe[p].in_fault && !matches!(self.ops(p)[pc], Op::Spawned)
    }

    /// Forgets what no longer matters: a finished core's registers and fetches, a core's fetches
    /// when it runs no more code, and a fetched copy of a word that equals what fetch sees and can
    /// no longer change.
    fn canon(&self, mut n: MachineState) -> MachineState {
        let volatile = self.volatile(&n);
        for p in 0..self.t.pes.len() {
            let running = self.running(&n, p);
            let MachineState { pe, mem } = &mut n;
            let pe = &mut pe[p];
            if !running {
                *pe = PeState { pc: pe.pc, store_buf: pe.store_buf, ..idle_pe(0) };
                continue;
            }
            if self.after[p][pe.pc as usize] & FETCHES == 0 {
                pe.prefetch = [None; CODES];
                pe.head_prefetch = None;
            }
            for c in CodeAddr::ALL {
                if volatile & c.bit() == 0 && pe.prefetch[c.ix()] == Some(mem.code_icache[c.ix()]) {
                    pe.prefetch[c.ix()] = None;
                }
            }
            if volatile & PATCHES == 0 && pe.head_prefetch == Some(mem.head) {
                pe.head_prefetch = None;
            }
        }
        n
    }

    fn successors(&self, s: &MachineState, out: &mut Vec<(Step, Outcome)>) {
        for p in 0..self.t.pes.len() {
            let mut steps = vec![Step::Op(p), Step::Hoist(p), Step::FetchHead(p)];
            steps.extend((0..STORE_BUF).map(|i| Step::Drain(p, i)));
            steps.extend(CodeAddr::ALL.map(|c| Step::Fetch(p, c)));
            for step in steps {
                if let Some(o) = self.apply(s, step) {
                    out.push((step, o));
                }
            }
        }
    }

    /// The state after `step`, or None when the step is not possible.
    fn apply(&self, s: &MachineState, step: Step) -> Option<Outcome> {
        match step {
            Step::Op(p) => self.run_op(s, p),
            Step::Hoist(p) => {
                let pc = s.pe[p].pc as usize;
                let ops = self.ops(p);
                if self.t.isa == Isa::X86_64Tso || s.pe[p].hoisted || pc + 1 >= ops.len() {
                    return None;
                }
                let (Op::Load { addr: first, acquire: false, .. }, Op::Load { reg, addr, acquire }) = (ops[pc], ops[pc + 1]) else {
                    return None;
                };
                // (loads of one word stay in order)
                if first == addr {
                    return None;
                }
                let mut n = s.clone();
                n.pe[p].regs[reg] = n.load(p, addr, acquire, self.t.isa);
                n.pe[p].hoisted = true;
                Some(Outcome::Next(self.canon(n)))
            }
            Step::Drain(p, i) => {
                let buf = &s.pe[p].store_buf;
                let e = buf[i]?;
                let may = match self.t.isa {
                    Isa::X86_64Tso => i == 0,
                    Isa::Arm64 { .. } => (!e.release || i == 0) && !buf[..i].iter().flatten().any(|o| o.addr == e.addr),
                };
                if !may {
                    return None;
                }
                let mut n = s.clone();
                n.pe[p].store_buf[i] = None;
                n.pe[p].store_buf[i..].rotate_left(1);
                n.mem.data[e.addr.ix()] = e.val;
                Some(Outcome::Next(self.canon(n)))
            }
            Step::Fetch(p, c) => {
                let w = s.mem.code_icache[c.ix()];
                if !self.may_fetch(s, p) || self.volatile(s) & c.bit() == 0 || s.mem.perm[c.ix()] != Perm::ProtRx || s.pe[p].prefetch[c.ix()] == Some(w) {
                    return None;
                }
                let mut n = s.clone();
                n.pe[p].prefetch[c.ix()] = Some(w);
                Some(Outcome::Next(self.canon(n)))
            }
            Step::FetchHead(p) => {
                if !self.may_fetch(s, p) || self.volatile(s) & PATCHES == 0 || s.pe[p].head_prefetch == Some(s.mem.head) {
                    return None;
                }
                let mut n = s.clone();
                n.pe[p].head_prefetch = Some(s.mem.head);
                Some(Outcome::Next(self.canon(n)))
            }
        }
    }

    fn run_op(&self, s: &MachineState, p: usize) -> Option<Outcome> {
        let pc = s.pe[p].pc as usize;
        let op = *self.ops(p).get(pc)?;
        let isa = self.t.isa;
        let name = self.t.pes[p].0;
        let mut n = s.clone();
        let mut next = pc + 1;
        let mut ran = None;
        match op {
            Op::WriteCode(c, w) => {
                if s.mem.perm[c.ix()] == Perm::ProtRx && !s.pe[p].mid_write {
                    n.mem.code_rw[c.ix()] = CodeWord::Torn;
                    n.mem.code_icache[c.ix()] = CodeWord::Torn;
                    n.pe[p].mid_write = true;
                    next = pc;
                } else {
                    n.mem.code_rw[c.ix()] = w;
                    if isa == Isa::X86_64Tso {
                        n.mem.code_icache[c.ix()] = w;
                    }
                    n.pe[p].mid_write = false;
                }
            }
            Op::SyncIcache(m) => {
                n.drain_all(p);
                for c in m.addrs() {
                    if isa == GENERIC_ARM64 && s.mem.perm[c.ix()] == Perm::ProtNone {
                        return Some(Outcome::Violation(ViolationKind::FatalFault, format!("{name}: dc cvau / ic ivau on inaccessible {c:?}")));
                    }
                    n.mem.code_icache[c.ix()] = n.mem.code_rw[c.ix()];
                }
                n.clear_pipeline(p);
            }
            Op::Protect(m, perm) => {
                n.drain_all(p);
                for c in m.addrs() {
                    n.mem.perm[c.ix()] = perm;
                }
                n.clear_pipeline(p);
                if isa == Isa::X86_64Tso && perm != Perm::ProtRx {
                    for q in 0..PES {
                        n.clear_pipeline(q);
                    }
                }
            }
            Op::MembarrierSyncCore => {
                n.drain_all(p);
                for q in 0..PES {
                    n.clear_pipeline(q);
                }
            }
            Op::BumpEpoch => {
                n.drain_all(p);
                n.mem.data[DataAddr::CodeSyncEpoch.ix()] += 1;
            }
            Op::Claim => {
                // what memory holds once this core's own stores drained
                let seq = s.read(p, DataAddr::SeqWord);
                if seq % 2 == 1 {
                    return None;
                }
                n.drain_all(p);
                n.mem.data[DataAddr::SeqWord.ix()] = seq + 1;
                n.pe[p].regs[R_SEQ] = seq + 1;
            }
            Op::StoreBody(c) => {
                let e = StoreEntry { addr: DataAddr::BodyWord, val: c as u8, release: true };
                if isa == Isa::X86_64Tso {
                    n.drain_all(p);
                    n.mem.data[e.addr.ix()] = e.val;
                } else if !n.push_store(p, e) {
                    return None;
                }
            }
            Op::PatchHead(h) => {
                n.drain_all(p);
                n.mem.head = h;
            }
            Op::ReleaseSeq => {
                let e = StoreEntry { addr: DataAddr::SeqWord, val: s.pe[p].regs[R_SEQ] + 1, release: true };
                if !n.push_store(p, e) {
                    return None;
                }
            }
            Op::TransitStep => {
                n.drain_all(p);
                n.mem.data[DataAddr::TransitSeq.ix()] += 1;
            }
            Op::Fork { preserve_frontier, frontier } => {
                n.drain_all(p);
                for c in frontier.addrs() {
                    n.mem.perm[c.ix()] = if preserve_frontier { Perm::ProtNone } else { Perm::ProtRx };
                }
                n.clear_pipeline(p);
            }
            Op::StoreRelease(addr, val) => {
                if !n.push_store(p, StoreEntry { addr, val, release: true }) {
                    return None;
                }
            }
            Op::HandOffTls => {
                if !n.push_store(p, StoreEntry { addr: DataAddr::TlsBlock, val: s.pe[p].tls_epoch, release: true }) {
                    return None;
                }
            }
            Op::Target(c) => n.pe[p].regs[R_TARGET] = c as u8,
            Op::Load { reg, addr, acquire } => {
                n.pe[p].regs[reg] = n.load(p, addr, acquire, isa);
                if n.pe[p].hoisted {
                    n.pe[p].hoisted = false;
                    next = pc + 2;
                }
            }
            Op::AwaitAtLeast(addr, val) => {
                if n.load(p, addr, true, isa) < val {
                    return None;
                }
            }
            Op::AdoptTls { zeroed } => {
                let v = n.load(p, DataAddr::TlsBlock, true, isa);
                if v == 0 {
                    return None;
                }
                n.pe[p].tls_epoch = if zeroed { 0 } else { v };
            }
            Op::Spawned => {
                if n.load(p, DataAddr::Spawned, true, isa) == 0 {
                    return None;
                }
                n.clear_pipeline(p);
            }
            Op::Gate(r) => {
                let pe = &mut n.pe[p];
                let isb = match r {
                    Receiver::Epoch => {
                        let miss = pe.regs[R_EPOCH] != pe.tls_epoch;
                        pe.tls_epoch = pe.regs[R_EPOCH];
                        miss
                    }
                    Receiver::History { guard } => {
                        let target = CodeAddr::of(pe.regs[R_TARGET]);
                        if guard && pe.regs[R_GUARD] != DEFERRED {
                            true
                        } else if pe.tls_history == Some(target) {
                            false
                        } else {
                            pe.tls_history = Some(target);
                            true
                        }
                    }
                };
                if isb {
                    n.clear_pipeline(p);
                }
            }
            Op::ExecHead { table } => match s.pe[p].head_prefetch.unwrap_or(s.mem.head) {
                ThunkHead::Direct(c) => n.pe[p].regs[R_TARGET] = c as u8,
                ThunkHead::TableFallback => next = table as usize,
            },
            Op::ExecSplitCall => match s.pe[p].head_prefetch.unwrap_or(s.mem.head) {
                // Round the jump to itself, which fetches word 0 again (and may keep the rest).
                ThunkHead::TableFallback => {
                    s.pe[p].head_prefetch?;
                    n.pe[p].head_prefetch = None;
                    next = pc;
                }
                ThunkHead::Direct(c) => {
                    let w = s.pe[p].prefetch[c.ix()].unwrap_or(s.mem.code_icache[c.ix()]);
                    if w == CodeWord::Torn {
                        return Some(Outcome::Violation(ViolationKind::Torn, format!("{name} runs a call half changed at {c:?}")));
                    }
                    ran = Some(w);
                }
            },
            Op::Exec { fresh } => {
                let c = CodeAddr::of(s.pe[p].regs[R_TARGET]);
                let transit = s.mem.data[DataAddr::TransitSeq.ix()];
                if s.pe[p].in_fault {
                    // `transit_wait` spins while the fill runs, then ERET/IRET runs the branch again
                    if transit % 2 == 1 {
                        return None;
                    }
                    n.pe[p].in_fault = false;
                    n.clear_pipeline(p);
                    next = pc;
                } else if s.mem.perm[c.ix()] != Perm::ProtRx {
                    if transit == 0 || !self.t.transit.has(c) {
                        let why = format!("{name}: fetch from {c:?} ({:?}) faults outside a trap fill's transit", s.mem.perm[c.ix()]);
                        return Some(Outcome::Violation(ViolationKind::FatalFault, why));
                    }
                    n.pe[p].in_fault = true;
                    next = pc;
                } else {
                    let w = s.pe[p].prefetch[c.ix()].unwrap_or(s.mem.code_icache[c.ix()]);
                    let current = s.mem.code_rw[c.ix()];
                    let kind = match w {
                        CodeWord::ZeroUninit => Some(ViolationKind::ZeroUninit),
                        CodeWord::Torn => Some(ViolationKind::Torn),
                        _ if fresh && w != current => Some(ViolationKind::StaleCode),
                        _ => None,
                    };
                    if let Some(kind) = kind {
                        return Some(Outcome::Violation(kind, format!("{name} runs {w:?} at {c:?} (the RW alias holds {current:?})")));
                    }
                    ran = Some(w);
                }
            }
            Op::Jump(to) => next = to as usize,
        }
        n.pe[p].pc = next as u8;
        let n = self.canon(n);
        Some(match ran {
            Some(w) => Outcome::Ran(n, w),
            None => Outcome::Next(n),
        })
    }

    /// A state no step leaves: every core finished (then the head agrees with the body word), or
    /// a deadlock.
    fn terminal(&self, s: &MachineState) -> Option<(ViolationKind, String)> {
        let stuck: Vec<_> = (0..self.t.pes.len()).filter(|&p| self.running(s, p)).collect();
        if !stuck.is_empty() {
            let at = stuck.iter().map(|&p| format!("{} at {:?}", self.t.pes[p].0, self.ops(p)[s.pe[p].pc as usize])).collect::<Vec<_>>();
            return Some((ViolationKind::Deadlock, format!("no step possible: {}", at.join(", "))));
        }
        let sealed = self.t.heads?;
        let body = CodeAddr::of(s.mem.data[DataAddr::BodyWord.ix()]);
        let want = if sealed.has(body) { ThunkHead::Direct(body) } else { ThunkHead::TableFallback };
        (s.mem.head != want).then(|| (ViolationKind::SplitBrain, format!("quiescent: body word {body:?}, thunk word 0 {:?} (want {want:?})", s.mem.head)))
    }

    fn describe(&self, s: &MachineState, step: Step) -> String {
        let name = |p: usize| self.t.pes[p].0;
        match step {
            Step::Op(p) => {
                let op = self.ops(p)[s.pe[p].pc as usize];
                let half = match op {
                    Op::WriteCode(..) if s.pe[p].mid_write => " (second half)",
                    Op::WriteCode(c, _) if s.mem.perm[c.ix()] == Perm::ProtRx => " (first half: the page is executable)",
                    _ => "",
                };
                format!("{}: {op:?}{half}", name(p))
            }
            Step::Hoist(p) => format!("{}: satisfies {:?} early (load-load reordering)", name(p), self.ops(p)[s.pe[p].pc as usize + 1]),
            Step::Drain(p, i) => match s.pe[p].store_buf[i] {
                Some(e) => format!("{}: store buffer drains {:?} = {}", name(p), e.addr, e.val),
                None => format!("{}: empty store buffer slot {i}", name(p)),
            },
            Step::Fetch(p, c) => format!("{}: speculatively fetches {c:?} = {:?}", name(p), s.mem.code_icache[c.ix()]),
            Step::FetchHead(p) => format!("{}: speculatively fetches thunk word 0 = {:?}", name(p), s.mem.head),
        }
    }

    /// The steps from the start to state `at` (and `last`), replayed into readable lines.
    fn trace(&self, parent: &[(u32, Step)], at: u32, last: Option<Step>, why: String) -> Vec<String> {
        let mut steps = Vec::new();
        let mut i = at;
        while i != 0 {
            let (up, step) = parent[i as usize];
            steps.push(step);
            i = up;
        }
        steps.reverse();
        steps.extend(last);
        let mut s = self.canon(self.t.init.clone());
        let mut lines = Vec::new();
        for step in steps {
            lines.push(self.describe(&s, step));
            match self.apply(&s, step) {
                Some(Outcome::Next(n) | Outcome::Ran(n, _)) => s = n,
                _ => break,
            }
        }
        lines.push(why);
        lines
    }
}

struct Report {
    states: usize,
    /// the code words some core ran (`CodeWord::bit`)
    ran: u8,
    /// per kind of violation reached, its shortest trace
    violations: Vec<(ViolationKind, Vec<String>)>,
}

impl Report {
    fn note(&mut self, kind: ViolationKind, trace: impl FnOnce() -> Vec<String>) {
        if !self.violations.iter().any(|v| v.0 == kind) {
            self.violations.push((kind, trace()));
        }
    }
}

/// Every state the litmus reaches, breadth first.
fn explore(t: &Litmus) -> Report {
    let model = Model::new(t);
    let init = model.canon(t.init.clone());
    let mut index: HashMap<MachineState, u32> = HashMap::default();
    let mut parent: Vec<(u32, Step)> = vec![(0, Step::Op(0))];
    index.insert(init.clone(), 0);
    let mut queue = VecDeque::from([(init, 0u32)]);
    let mut report = Report { states: 0, ran: 0, violations: Vec::new() };
    let mut next = Vec::new();
    while let Some((s, at)) = queue.pop_front() {
        model.successors(&s, &mut next);
        if next.is_empty() {
            if let Some((kind, why)) = model.terminal(&s) {
                report.note(kind, || model.trace(&parent, at, None, why));
            }
        }
        for (step, out) in next.drain(..) {
            let n = match out {
                Outcome::Violation(kind, why) => {
                    report.note(kind, || model.trace(&parent, at, Some(step), why));
                    continue;
                }
                Outcome::Ran(n, w) => {
                    report.ran |= w.bit();
                    n
                }
                Outcome::Next(n) => n,
            };
            if let Entry::Vacant(v) = index.entry(n) {
                let id = parent.len() as u32;
                parent.push((at, step));
                queue.push_back((v.key().clone(), id));
                v.insert(id);
            }
        }
    }
    report.states = parent.len();
    report
}

/// Explores `t` and asserts exactly the violation kinds `expect`, and that some core ran each of
/// `must_run` (a proof that never reaches the new code proves nothing).
fn check(what: &str, t: &Litmus, expect: &[ViolationKind], must_run: &[CodeWord]) {
    let r = explore(t);
    let mut found: Vec<_> = r.violations.iter().map(|v| v.0).collect();
    found.sort();
    let mut want = expect.to_vec();
    want.sort();
    if found != want {
        let traces = r.violations.iter().map(|(k, lines)| format!("{k:?}:\n    {}", lines.join("\n    "))).collect::<Vec<_>>();
        panic!("{what}: want {want:?}, found {found:?} over {} states\n{}", r.states, traces.join("\n"));
    }
    for w in must_run {
        assert!(r.ran & w.bit() != 0, "{what}: no core ran {w:?} over {} states", r.states);
    }
}

/// A core before its program: synchronised at the first epoch.
fn idle_pe(tls_epoch: u8) -> PeState {
    PeState {
        pc: 0,
        regs: [0; 4],
        store_buf: [None; STORE_BUF],
        prefetch: [None; CODES],
        head_prefetch: None,
        tls_epoch,
        tls_history: None,
        hoisted: false,
        mid_write: false,
        in_fault: false,
    }
}

/// The body word on the stub, both bodies unwritten in never-executable pages, epoch 1.
fn machine() -> MachineState {
    let mut data = [0; DATA];
    data[DataAddr::BodyWord.ix()] = CodeAddr::Stub as u8;
    data[DataAddr::SeqWord.ix()] = 2;
    data[DataAddr::CodeSyncEpoch.ix()] = 1;
    data[DataAddr::GuardState.ix()] = DEFERRED;
    let code = [CodeWord::ValidStub, CodeWord::ZeroUninit, CodeWord::ZeroUninit];
    MachineState {
        pe: [idle_pe(1), idle_pe(1), idle_pe(1)],
        mem: MemState { data, code_rw: code, code_icache: code, perm: [Perm::ProtRx, Perm::ProtNone, Perm::ProtNone], head: ThunkHead::TableFallback },
    }
}

/// Code `c` published before the litmus starts: executable, synchronised, holding `w`.
fn publish(m: &mut MachineState, c: CodeAddr, w: CodeWord) {
    m.mem.code_rw[c.ix()] = w;
    m.mem.code_icache[c.ix()] = w;
    m.mem.perm[c.ix()] = Perm::ProtRx;
}

/// The protocol bugs the negative tests plant.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Bug {
    /// `mprotect(PROT_RX)` before the instruction cache is told
    RxBeforeSync,
    /// the instruction cache told while the page is still inaccessible
    SyncWhileInaccessible,
    /// thunk word 0 patched after the sequence is released
    HeadAfterRelease,
    /// the receiver thunk's `ldar x16, [body]` as `ldr`
    PlainBodyLoad,
    /// `CODE_SYNC_EPOCH` bumped after `body.store`
    LateEpochBump,
    /// `trap_fill` without its epoch bump
    FillWithoutBump,
    /// `TLS_SYNC_EPOCH` left in a block for the next thread
    InheritedTlsEpoch,
    /// `fork()` turns the whole sealed band executable
    ForkExposesTail,
    /// the trap written over executable code, without a transit
    OverwriteWithoutTransit,
}

/// `seal_and_sync_code_pages` after writing `w` into the never-executable page of `c`: readable,
/// the instruction cache told, executable once; then the epoch (arm64 `Seal::Pages`). x86-64 has
/// nothing to tell.
fn seal(isa: Isa, c: CodeAddr, w: CodeWord, bug: Option<Bug>) -> Vec<Op> {
    let m = Mask::of(&[c]);
    let mut ops = vec![Op::WriteCode(c, w)];
    match (bug, isa) {
        (Some(Bug::RxBeforeSync), _) => ops.extend([Op::Protect(m, Perm::ProtRx), Op::SyncIcache(m)]),
        (Some(Bug::SyncWhileInaccessible), _) => ops.extend([Op::SyncIcache(m), Op::Protect(m, Perm::ProtRx)]),
        (_, Isa::Arm64 { .. }) => ops.extend([Op::Protect(m, Perm::ProtRead), Op::SyncIcache(m), Op::Protect(m, Perm::ProtRx)]),
        (_, Isa::X86_64Tso) => ops.push(Op::Protect(m, Perm::ProtRx)),
    }
    ops.push(Op::BumpEpoch);
    ops
}

/// `SlotWord::commit_install` of `c` (its code already synchronised): claim, store the body word,
/// keep the receiver thunk's head in step under the claim (`sync_head`), release. `head`: None
/// for an immutable thunk.
fn commit(c: CodeAddr, head: Option<ThunkHead>, bug: Option<Bug>) -> Vec<Op> {
    let late = bug == Some(Bug::HeadAfterRelease);
    let mut ops = vec![Op::Claim, Op::StoreBody(c)];
    ops.extend(head.filter(|_| !late).map(Op::PatchHead));
    ops.push(Op::ReleaseSeq);
    ops.extend(head.filter(|_| late).map(Op::PatchHead));
    ops
}

/// `invalid::trap_fill` of BodyA, whose page BodyB shares: `TRANSIT_SEQ` odd, out of reach,
/// the trap through the RW alias, readable (arm64), `flush_code` and its epoch, executable,
/// `TRANSIT_SEQ` even.
fn trap_fill(isa: Isa, bug: Option<Bug>) -> Vec<Op> {
    let page = Mask::of(&[CodeAddr::BodyA, CodeAddr::BodyB]);
    if bug == Some(Bug::OverwriteWithoutTransit) {
        return vec![Op::TransitStep, Op::WriteCode(CodeAddr::BodyA, CodeWord::Trap), Op::TransitStep];
    }
    let arm = isa != Isa::X86_64Tso;
    let mut ops = vec![Op::TransitStep, Op::Protect(page, Perm::ProtNone), Op::WriteCode(CodeAddr::BodyA, CodeWord::Trap)];
    ops.extend(arm.then_some(Op::Protect(page, Perm::ProtRead)));
    ops.push(Op::SyncIcache(Mask::of(&[CodeAddr::BodyA])));
    ops.extend((arm && bug != Some(Bug::FillWithoutBump)).then_some(Op::BumpEpoch));
    ops.extend([Op::Protect(page, Perm::ProtRx), Op::TransitStep]);
    ops
}

/// The receiver's check with the target in hand, then the branch.
fn receive(ops: &mut Vec<Op>, r: Receiver, fresh: bool) {
    match r {
        Receiver::Epoch => ops.push(Op::Load { reg: R_EPOCH, addr: DataAddr::CodeSyncEpoch, acquire: false }),
        Receiver::History { guard: true } => ops.push(Op::Load { reg: R_GUARD, addr: DataAddr::GuardState, acquire: true }),
        Receiver::History { guard: false } => {}
    }
    ops.extend([Op::Gate(r), Op::Exec { fresh }]);
}

/// The thunk's table-word path: `ldar x16, [body]` (`ldr` when not `acquire`), the receiver.
fn call_table(ops: &mut Vec<Op>, r: Receiver, acquire: bool) {
    ops.push(Op::Load { reg: R_TARGET, addr: DataAddr::BodyWord, acquire });
    receive(ops, r, false);
}

/// A call through a receiver thunk: word 0, then the direct branch or the table-word path.
fn call_thunk(ops: &mut Vec<Op>, r: Receiver) {
    let table = ops.len() + 3;
    ops.extend([Op::ExecHead { table: table as u8 }, Op::Exec { fresh: false }, Op::Jump(0)]);
    call_table(ops, r, true);
    ops[table - 1] = Op::Jump(ops.len() as u8);
}

/// Two single installs (A, then B) in the executable unsealed window, synchronised, the epoch
/// bumped, the body word stored; a reader calls twice through the table-word path and the epoch
/// receiver (`AppleEpochReceiver`).
fn epoch_receiver(isa: Isa, bug: Option<Bug>) -> Litmus {
    let mut init = machine();
    for c in [CodeAddr::BodyA, CodeAddr::BodyB] {
        init.mem.perm[c.ix()] = Perm::ProtRx;
    }
    let mut writer = Vec::new();
    for (c, w) in [(CodeAddr::BodyA, CodeWord::ValidBodyA), (CodeAddr::BodyB, CodeWord::ValidBodyB)] {
        writer.extend([Op::WriteCode(c, w), Op::SyncIcache(Mask::of(&[c]))]);
        match bug {
            Some(Bug::LateEpochBump) => writer.extend([Op::StoreBody(c), Op::BumpEpoch]),
            _ => writer.extend([Op::BumpEpoch, Op::StoreBody(c)]),
        }
    }
    let mut reader = Vec::new();
    for _ in 0..2 {
        call_table(&mut reader, Receiver::Epoch, bug != Some(Bug::PlainBodyLoad));
    }
    Litmus { isa, pes: vec![("writer", writer), ("reader", reader)], init, transit: Mask(0), heads: None }
}

#[derive(Clone, Copy, Debug)]
enum Second {
    /// seals and commits BodyB with a direct head
    PublishB,
    /// redirects the slot back to its stub (table-word head)
    RedirectToStub,
}

/// Writer 1 seals BodyA and commits it with a direct head; writer 2 (if any) races it; a reader
/// calls through the thunk.
fn sealed_slotword(isa: Isa, bug: Option<Bug>, second: Option<Second>) -> Litmus {
    let mut first = seal(isa, CodeAddr::BodyA, CodeWord::ValidBodyA, bug);
    first.extend(commit(CodeAddr::BodyA, Some(ThunkHead::Direct(CodeAddr::BodyA)), bug));
    let mut pes = vec![("writer 1", first)];
    match second {
        Some(Second::PublishB) => {
            let mut w = seal(isa, CodeAddr::BodyB, CodeWord::ValidBodyB, bug);
            w.extend(commit(CodeAddr::BodyB, Some(ThunkHead::Direct(CodeAddr::BodyB)), bug));
            pes.push(("writer 2", w));
        }
        Some(Second::RedirectToStub) => pes.push(("writer 2", commit(CodeAddr::Stub, Some(ThunkHead::TableFallback), bug))),
        None => {}
    }
    let mut reader = Vec::new();
    call_thunk(&mut reader, Receiver::Epoch);
    pes.push(("reader", reader));
    Litmus { isa, pes, init: machine(), transit: Mask(0), heads: Some(Mask::of(&[CodeAddr::BodyA, CodeAddr::BodyB])) }
}

/// Two writers retarget the slot to two published sealed bodies at once.
fn head_race(isa: Isa, bug: Option<Bug>) -> Litmus {
    let mut init = machine();
    publish(&mut init, CodeAddr::BodyA, CodeWord::ValidBodyA);
    publish(&mut init, CodeAddr::BodyB, CodeWord::ValidBodyB);
    let pes = vec![
        ("writer 1", commit(CodeAddr::BodyA, Some(ThunkHead::Direct(CodeAddr::BodyA)), bug)),
        ("writer 2", commit(CodeAddr::BodyB, Some(ThunkHead::Direct(CodeAddr::BodyB)), bug)),
    ];
    Litmus { isa, pes, init, transit: Mask(0), heads: Some(Mask::of(&[CodeAddr::BodyA, CodeAddr::BodyB])) }
}

/// Linux arm64 `Seal::Cores`: two bodies written into executable pages, the instruction cache
/// told, every core context-synchronised (`membarrier`, when `barrier`), committed; a reader
/// branches through the body word with no `isb` of its own (`ldar x16, [body]; br x16`).
fn linux_sync_core(barrier: bool) -> Litmus {
    let mut init = machine();
    for c in [CodeAddr::BodyA, CodeAddr::BodyB] {
        init.mem.perm[c.ix()] = Perm::ProtRx;
    }
    let mut writer = Vec::new();
    for (c, w) in [(CodeAddr::BodyA, CodeWord::ValidBodyA), (CodeAddr::BodyB, CodeWord::ValidBodyB)] {
        writer.extend([Op::WriteCode(c, w), Op::SyncIcache(Mask::of(&[c]))]);
        writer.extend(barrier.then_some(Op::MembarrierSyncCore));
        writer.extend(commit(c, None, None));
    }
    let call = [Op::Load { reg: R_TARGET, addr: DataAddr::BodyWord, acquire: true }, Op::Exec { fresh: false }];
    let reader = [call, call].concat();
    Litmus { isa: GENERIC_ARM64, pes: vec![("writer", writer), ("reader", reader)], init, transit: Mask(0), heads: None }
}

/// BodyA (sealed, the slot's target, behind a direct head) shares its page with the live BodyB.
fn retired_machine() -> MachineState {
    let mut init = machine();
    publish(&mut init, CodeAddr::BodyA, CodeWord::ValidBodyA);
    publish(&mut init, CodeAddr::BodyB, CodeWord::ValidBodyB);
    init.mem.data[DataAddr::BodyWord.ix()] = CodeAddr::BodyA as u8;
    init.mem.head = ThunkHead::Direct(CodeAddr::BodyA);
    init
}

/// The slot goes back to its stub, then BodyA is trap-filled. A reader that had synchronised
/// BodyA calls through the thunk meanwhile, runs the live neighbour BodyB (which may fault and
/// wait), and once it saw the fill end calls through the receiver with a stale pointer to BodyA:
/// the receiver must not let it run the retired body.
fn trap_fill_receiver(isa: Isa, r: Receiver, bug: Option<Bug>) -> Litmus {
    let mut init = retired_machine();
    init.pe[1].tls_history = Some(CodeAddr::BodyA);
    let mut filler = Vec::new();
    if matches!(r, Receiver::History { .. }) {
        // (hydration began: trap fills can happen from now on)
        filler.push(Op::StoreRelease(DataAddr::GuardState, READY));
    }
    filler.extend(commit(CodeAddr::Stub, Some(ThunkHead::TableFallback), None));
    filler.extend(trap_fill(isa, bug));
    let mut reader = Vec::new();
    call_thunk(&mut reader, r);
    reader.extend([Op::Target(CodeAddr::BodyB), Op::Exec { fresh: false }, Op::AwaitAtLeast(DataAddr::TransitSeq, 2), Op::Target(CodeAddr::BodyA)]);
    receive(&mut reader, r, true);
    let transit = Mask::of(&[CodeAddr::BodyA, CodeAddr::BodyB]);
    Litmus { isa, pes: vec![("filler", filler), ("reader", reader)], init, transit, heads: Some(Mask::of(&[CodeAddr::BodyA])) }
}

/// The filler retires BodyA, synchronises through the epoch receiver, and ends: its thread block
/// goes to a new thread on another core, which then calls through the receiver with a stale
/// pointer to BodyA.
fn tls_handoff(isa: Isa, bug: Option<Bug>) -> Litmus {
    let mut init = retired_machine();
    init.pe[1].tls_epoch = 0;
    let mut filler = commit(CodeAddr::Stub, Some(ThunkHead::TableFallback), None);
    filler.extend(trap_fill(isa, None));
    filler.extend([Op::Load { reg: R_EPOCH, addr: DataAddr::CodeSyncEpoch, acquire: false }, Op::Gate(Receiver::Epoch), Op::HandOffTls]);
    let mut reader = vec![Op::AdoptTls { zeroed: bug != Some(Bug::InheritedTlsEpoch) }, Op::Target(CodeAddr::BodyA)];
    receive(&mut reader, Receiver::Epoch, true);
    let transit = Mask::of(&[CodeAddr::BodyA, CodeAddr::BodyB]);
    Litmus { isa, pes: vec![("filler", filler), ("new thread", reader)], init, transit, heads: Some(Mask::of(&[CodeAddr::BodyA])) }
}

/// A child forked after the parent sealed BodyA; BodyB is above the band's frontier. The child
/// spawns a thread that calls through the thunk while it seals and commits BodyB.
fn fork_child(bug: Option<Bug>) -> Litmus {
    let mut init = machine();
    publish(&mut init, CodeAddr::BodyA, CodeWord::ValidBodyA);
    init.mem.data[DataAddr::BodyWord.ix()] = CodeAddr::BodyA as u8;
    init.mem.head = ThunkHead::Direct(CodeAddr::BodyA);
    init.pe[1].tls_epoch = 0;
    let preserve_frontier = bug != Some(Bug::ForkExposesTail);
    let mut child = vec![Op::Fork { preserve_frontier, frontier: Mask::of(&[CodeAddr::BodyB]) }, Op::StoreRelease(DataAddr::Spawned, 1)];
    child.extend(seal(APPLE_ARM64, CodeAddr::BodyB, CodeWord::ValidBodyB, None));
    child.extend(commit(CodeAddr::BodyB, Some(ThunkHead::Direct(CodeAddr::BodyB)), None));
    let mut reader = vec![Op::Spawned];
    call_thunk(&mut reader, Receiver::Epoch);
    Litmus { isa: APPLE_ARM64, pes: vec![("child", child), ("child thread", reader)], init, transit: Mask(0), heads: Some(Mask::of(&[CodeAddr::BodyA, CodeAddr::BodyB])) }
}

/// x86-64: BodyA and BodyB written into a never-executable page, which turns executable; BodyA
/// committed behind an immutable thunk (`jmp [rip+body]`), retired to the stub and trap-filled.
/// A reader calls through the body word meanwhile, runs the neighbour once the batch is
/// published, and after the fill calls a stale pointer to BodyA.
fn x64_trap_fill(bug: Option<Bug>) -> Litmus {
    let isa = Isa::X86_64Tso;
    let page = Mask::of(&[CodeAddr::BodyA, CodeAddr::BodyB]);
    let mut writer = vec![Op::WriteCode(CodeAddr::BodyA, CodeWord::ValidBodyA), Op::WriteCode(CodeAddr::BodyB, CodeWord::ValidBodyB), Op::Protect(page, Perm::ProtRx)];
    writer.extend(commit(CodeAddr::BodyA, None, None));
    writer.extend(commit(CodeAddr::Stub, None, None));
    writer.extend(trap_fill(isa, bug));
    let reader = vec![
        Op::Load { reg: R_TARGET, addr: DataAddr::BodyWord, acquire: true },
        Op::Exec { fresh: false },
        Op::AwaitAtLeast(DataAddr::SeqWord, 4),
        Op::Target(CodeAddr::BodyB),
        Op::Exec { fresh: false },
        Op::AwaitAtLeast(DataAddr::TransitSeq, 2),
        Op::Target(CodeAddr::BodyA),
        Op::Exec { fresh: true },
    ];
    Litmus { isa, pes: vec![("writer", writer), ("reader", reader)], init: machine(), transit: page, heads: None }
}

/// Linux x86-64 `Seal::Cores`: BodyA written into executable pages, every core synchronised
/// (`membarrier`, when `barrier`), committed behind a direct head, and replaced by BodyB or
/// retired to the stub and trap-filled. A reader calls through the head all the while and, after
/// a fill, through a stale pointer to BodyA. A linked call is the same litmus: its entry pad is the
/// head (open: `Direct`, turned: on to the thunk), patched under the same claim.
fn x64_sealed_cores(barrier: bool, second: Option<Second>) -> Litmus {
    let isa = Isa::X86_64Tso;
    let mut init = machine();
    for c in [CodeAddr::BodyA, CodeAddr::BodyB] {
        init.mem.perm[c.ix()] = Perm::ProtRx;
    }
    let install = |c, w| {
        let mut ops = vec![Op::WriteCode(c, w)];
        ops.extend(barrier.then_some(Op::MembarrierSyncCore));
        ops.push(Op::BumpEpoch);
        ops.extend(commit(c, Some(ThunkHead::Direct(c)), None));
        ops
    };
    let mut writer = install(CodeAddr::BodyA, CodeWord::ValidBodyA);
    let mut reader = Vec::new();
    for _ in 0..2 {
        let table = reader.len() as u8 + 3;
        reader.extend([Op::ExecHead { table }, Op::Exec { fresh: false }, Op::Jump(table + 2),
            Op::Load { reg: R_TARGET, addr: DataAddr::BodyWord, acquire: true }, Op::Exec { fresh: false }]);
    }
    let mut transit = Mask(0);
    match second {
        Some(Second::PublishB) => writer.extend(install(CodeAddr::BodyB, CodeWord::ValidBodyB)),
        Some(Second::RedirectToStub) => {
            transit = Mask::of(&[CodeAddr::BodyA, CodeAddr::BodyB]);
            writer.extend(commit(CodeAddr::Stub, Some(ThunkHead::TableFallback), None));
            writer.extend(trap_fill(isa, None));
            reader.extend([Op::AwaitAtLeast(DataAddr::TransitSeq, 2), Op::Target(CodeAddr::BodyA), Op::Exec { fresh: true }]);
        }
        None => {}
    }
    Litmus { isa, pes: vec![("writer", writer), ("reader", reader)], init, transit, heads: Some(Mask::of(&[CodeAddr::BodyA, CodeAddr::BodyB])) }
}

/// x86-64 `SplitCall::link`: a call across two quadwords, its opcode and first displacement byte in
/// word 0 and the rest in BodyA's word (`ValidBodyA` the old target, `ValidBodyB` the new one). A
/// jump to itself holds the callers while the rest changes, with every core synchronised before
/// and after (when `barriers`); `wait: false` writes the rest under the running call.
fn x64_split_call(wait: bool, barriers: bool) -> Litmus {
    let mut init = machine();
    publish(&mut init, CodeAddr::BodyA, CodeWord::ValidBodyA);
    init.mem.head = ThunkHead::Direct(CodeAddr::BodyA);
    let sync = barriers.then_some(Op::MembarrierSyncCore);
    let mut linker = Vec::new();
    linker.extend(wait.then_some(Op::PatchHead(ThunkHead::TableFallback)));
    linker.extend(sync);
    linker.push(Op::WriteCode(CodeAddr::BodyA, CodeWord::ValidBodyB));
    linker.extend(sync);
    linker.extend(wait.then_some(Op::PatchHead(ThunkHead::Direct(CodeAddr::BodyA))));
    let caller = vec![Op::ExecSplitCall; 2];
    Litmus { isa: Isa::X86_64Tso, pes: vec![("linker", linker), ("caller", caller.clone()), ("caller 2", caller)], init, transit: Mask(0), heads: None }
}

const ARM64S: [Isa; 2] = [GENERIC_ARM64, APPLE_ARM64];

/// A body published through the unsealed window and found through the epoch receiver: a reader
/// that read the body word (`ldar`) then reads an epoch at least the publisher's bump, so it
/// misses and runs an `isb` before the branch; a hit means it synchronised after the bump.
#[test]
fn prove_arm64_apple_epoch_receiver() {
    for isa in ARM64S {
        check(&format!("epoch receiver on {isa:?}"), &epoch_receiver(isa, None), &[], &[CodeWord::ValidBodyA, CodeWord::ValidBodyB]);
    }
}

/// Sealed pages: nothing could fetch a body before its page turned executable after the
/// instruction cache was told, so a stale direct head, a new one, or the table-word path all
/// reach whole code, and racing commits leave the head the one for the body word. The readable
/// step is what generic Armv8's maintenance by address needs; with IDC/DIC a `dsb ish` does.
#[test]
fn prove_arm64_sealed_page_cmodx_slotword() {
    for isa in ARM64S {
        for second in [Second::PublishB, Second::RedirectToStub] {
            check(&format!("sealed commit + {second:?} on {isa:?}"), &sealed_slotword(isa, None, Some(second)), &[], &[CodeWord::ValidBodyA]);
        }
    }
    let unreadable = |isa| sealed_slotword(isa, Some(Bug::SyncWhileInaccessible), None);
    check("sync while inaccessible, generic", &unreadable(GENERIC_ARM64), &[ViolationKind::FatalFault], &[]);
    check("sync while inaccessible, IDC/DIC", &unreadable(APPLE_ARM64), &[], &[CodeWord::ValidBodyA]);
}

/// `membarrier(SYNC_CORE)` context-synchronises every core after the instruction cache was told,
/// so a reader with no `isb` of its own runs what it finds through the body word. Without the
/// barrier it runs what it fetched before.
#[test]
fn prove_arm64_linux_sync_core() {
    check("membarrier publication", &linux_sync_core(true), &[], &[CodeWord::ValidBodyA, CodeWord::ValidBodyB]);
    check("no membarrier", &linux_sync_core(false), &[ViolationKind::ZeroUninit, ViolationKind::Torn], &[]);
}

/// A trap fill bumps the epoch after `flush_code`: a thread whose receiver reads an epoch after
/// the fill runs an `isb`, so it traps instead of running the body it fetched before; a live
/// neighbour that faults during the transit runs on; a thread taking a released block starts
/// unsynchronised.
#[test]
fn prove_arm64_trap_fill_with_epoch_bump() {
    for isa in ARM64S {
        let all = [CodeWord::ValidStub, CodeWord::ValidBodyA, CodeWord::ValidBodyB, CodeWord::Trap];
        check(&format!("trap fill on {isa:?}"), &trap_fill_receiver(isa, Receiver::Epoch, None), &[], &all);
        check(&format!("block handoff on {isa:?}"), &tls_handoff(isa, None), &[], &[CodeWord::Trap]);
    }
}

/// The child keeps the band above its frontier inaccessible, so the body it seals there was never
/// fetchable before its seal.
#[test]
fn prove_arm64_fork_preserves_rx_frontier() {
    check("fork", &fork_child(None), &[], &[CodeWord::ValidBodyA, CodeWord::ValidBodyB]);
}

/// x86-64: code written where nothing can fetch it, an immutable thunk, and a trap fill whose
/// `PROT_NONE` shootdown interrupts (serialises) every core.
#[test]
fn prove_x64_sealed_immutable_and_trap_fill() {
    check("x86-64 seal + trap fill", &x64_trap_fill(None), &[], &[CodeWord::ValidBodyA, CodeWord::ValidBodyB, CodeWord::Trap]);
}

/// x86-64 on Linux: once every core synchronised after a body was written, a stale head, a new one
/// or the table word all lead to whole code, across an edit and across a trap fill. Without the
/// barrier a core may run what it fetched before the body was written.
#[test]
fn prove_x64_sealed_cores_direct_heads_and_entry_pads() {
    check("publish, edit", &x64_sealed_cores(true, Some(Second::PublishB)), &[], &[CodeWord::ValidBodyA, CodeWord::ValidBodyB]);
    check("publish, retire", &x64_sealed_cores(true, Some(Second::RedirectToStub)), &[], &[CodeWord::ValidStub, CodeWord::ValidBodyA, CodeWord::Trap]);
    check("no membarrier", &x64_sealed_cores(false, None), &[ViolationKind::ZeroUninit, ViolationKind::Torn], &[]);
}

/// A call across two quadwords is linked under running callers only behind the jump to itself and
/// both barriers: they run the old or the new call, and none waits for good.
#[test]
fn prove_x64_split_call_link() {
    check("wait and barriers", &x64_split_call(true, true), &[], &[CodeWord::ValidBodyA, CodeWord::ValidBodyB]);
    check("no wait", &x64_split_call(false, true), &[ViolationKind::Torn], &[]);
    check("no barriers", &x64_split_call(true, false), &[ViolationKind::Torn], &[]);
}

/// Executable before the instruction cache was told: a core fetches the unwritten page and later
/// takes the direct head into it.
#[test]
fn catch_arm64_prot_rx_before_icache_sync() {
    for isa in ARM64S {
        check(&format!("rx before sync on {isa:?}"), &sealed_slotword(isa, Some(Bug::RxBeforeSync), None), &[ViolationKind::ZeroUninit], &[]);
    }
}

/// The receivers' hit skips the `isb`, so whatever made it a hit must cover a trap fill: the
/// historical receivers without their guard hit on a history entry from before the fill, a fill
/// without the epoch bump leaves the epoch a hit, and a thread block that keeps its epoch makes a
/// hit of another core's synchronisation. Each runs the retired body after the fill.
#[test]
fn catch_arm64_apple_receivers_dropped_guard_and_missing_epoch_bump() {
    let all = [CodeWord::ValidStub, CodeWord::ValidBodyA, CodeWord::ValidBodyB, CodeWord::Trap];
    check("guarded history receivers", &trap_fill_receiver(APPLE_ARM64, Receiver::History { guard: true }, None), &[], &all);
    let stale = [ViolationKind::StaleCode];
    check("unguarded history receivers", &trap_fill_receiver(APPLE_ARM64, Receiver::History { guard: false }, None), &stale, &[]);
    check("fill without epoch bump", &trap_fill_receiver(APPLE_ARM64, Receiver::Epoch, Some(Bug::FillWithoutBump)), &stale, &[]);
    check("inherited thread epoch", &tls_handoff(APPLE_ARM64, Some(Bug::InheritedTlsEpoch)), &stale, &[]);
}

/// A head patched after the sequence is released: two commits interleave so the last head written
/// is the first commit's (body word B, thunk word 0 `Direct(BodyA)`).
#[test]
fn catch_slotword_thunk_patch_outside_sequence() {
    for isa in [APPLE_ARM64, Isa::X86_64Tso] {
        check(&format!("head under the claim on {isa:?}"), &head_race(isa, None), &[], &[]);
        check(&format!("head after release on {isa:?}"), &head_race(isa, Some(Bug::HeadAfterRelease)), &[ViolationKind::SplitBrain], &[]);
    }
}

/// `ldr` for `ldar`: the epoch load is satisfied before the body word's, reads the old epoch and
/// hits; the bump after the body store: the body is seen before its epoch. Either way the reader
/// runs what it fetched while the body was unwritten or half written.
#[test]
fn catch_arm64_epoch_receiver_missing_acquire_or_late_epoch_bump() {
    let unsynced = [ViolationKind::ZeroUninit, ViolationKind::Torn];
    check("plain body load", &epoch_receiver(APPLE_ARM64, Some(Bug::PlainBodyLoad)), &unsynced, &[]);
    check("late epoch bump", &epoch_receiver(APPLE_ARM64, Some(Bug::LateEpochBump)), &unsynced, &[]);
}

/// `fork()` making the whole band executable: the child's thread fetches the page above the
/// frontier before (or while) the child writes its body there, and takes the direct head in.
#[test]
fn catch_arm64_fork_exposes_unsealed_tail() {
    check("fork exposes the tail", &fork_child(Some(Bug::ForkExposesTail)), &[ViolationKind::ZeroUninit, ViolationKind::Torn], &[]);
}

/// x86-64 trap written over executable code without a transit: fetched half written, or the old
/// body kept from an early fetch that no shootdown discarded.
#[test]
fn catch_x64_overwrite_rx_without_shootdown() {
    check("overwrite without transit", &x64_trap_fill(Some(Bug::OverwriteWithoutTransit)), &[ViolationKind::Torn, ViolationKind::StaleCode], &[]);
}
