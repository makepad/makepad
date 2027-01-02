//! The flat storage behind a body's MIR: one pool per node kind too large to sit in a `Statement`,
//! `Terminator`, `Rvalue` or `Operand`, which name their nodes by u32 ids and stay `Copy`.
//!
//! Constants, repeat lengths and user projections are never rewritten: copying an operand shares
//! its constant, and an edit appends a new entry (as `ProjTable` does for projections). Every other
//! entry has one owner, the statement, terminator or rvalue that names it, and is edited in place;
//! `validate` checks that. So a node that is duplicated (or moved to another body) goes through
//! `import_*`, which gives the copy entries of its own.
use super::*;
use std::ops::{Index, IndexMut};

/// A contiguous run of a pool's entries.
pub struct Run<T> {
    start: u32,
    len: u32,
    _t: std::marker::PhantomData<fn() -> T>,
}
impl<T> Run<T> {
    pub const EMPTY: Self = Self { start: 0, len: 0, _t: std::marker::PhantomData };
    #[inline]
    pub fn len(self) -> usize { self.len as usize }
    #[inline]
    pub fn is_empty(self) -> bool { self.len == 0 }
    #[inline]
    pub(super) fn range(self) -> std::ops::Range<usize> { self.start as usize..self.start as usize + self.len as usize }
    fn append(pool: &mut Vec<T>, items: impl IntoIterator<Item = T>) -> Self {
        let start = pool.len();
        pool.extend(items);
        Self::added(start, pool)
    }
    /// The entries of `pool` from `start` on.
    fn added(start: usize, pool: &[T]) -> Self {
        if pool.len() == start {
            return Self::EMPTY;
        }
        let end = u32::try_from(pool.len()).expect("MIR arena overflow");
        Self { start: start as u32, len: end - start as u32, _t: std::marker::PhantomData }
    }
}
impl<T> Clone for Run<T> { #[inline] fn clone(&self) -> Self { *self } }
impl<T> Copy for Run<T> {}
impl<T> std::fmt::Debug for Run<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{:?}", self.range()) }
}

/// The id of an entry of one of the pools. `POOL` numbers the pools, below `POOLS`.
pub trait NodeId: Copy {
    type Node;
    const POOL: usize;
    fn push(arena: &mut MirArena, node: Self::Node) -> Self;
    fn index(self) -> usize;
    fn pool_len(arena: &MirArena) -> usize;
}
/// An entry of one of the pools `Run`s name.
pub trait PoolElem: Sized {
    const POOL: usize;
    fn pool_len(arena: &MirArena) -> usize;
}

/// The entries of a pool; a cold pool of an arena without the box is empty.
macro_rules! pool {
    (hot $arena:ident.$pool:ident) => { &$arena.$pool[..] };
    (cold $arena:ident.$pool:ident) => { match &$arena.cold { Some(cold) => &cold.$pool[..], None => &[] } };
}
macro_rules! pool_mut {
    (hot $arena:ident.$pool:ident) => { &mut $arena.$pool[..] };
    (cold $arena:ident.$pool:ident) => { match &mut $arena.cold { Some(cold) => &mut cold.$pool[..], None => &mut [] } };
}
/// The pool's `Vec`, to append to.
macro_rules! pool_vec {
    (hot $arena:ident.$pool:ident) => { &mut $arena.$pool };
    (cold $arena:ident.$pool:ident) => { &mut $arena.cold.get_or_insert_default().$pool };
}
macro_rules! id_pools {
    ($temp:ident { $($id:ident => $pool:ident: $ty:ty,)* }) => {
        $(#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub struct $id(pub(super) u32);
        impl Index<$id> for MirArena {
            type Output = $ty;
            #[inline]
            fn index(&self, id: $id) -> &$ty { &pool!($temp self.$pool)[id.0 as usize] }
        }
        impl IndexMut<$id> for MirArena {
            #[inline]
            fn index_mut(&mut self, id: $id) -> &mut $ty { &mut pool_mut!($temp self.$pool)[id.0 as usize] }
        }
        impl NodeId for $id {
            type Node = $ty;
            #[inline]
            fn push(arena: &mut MirArena, node: $ty) -> Self {
                let pool = pool_vec!($temp arena.$pool);
                let id = u32::try_from(pool.len()).expect("MIR arena overflow");
                pool.push(node);
                Self(id)
            }
            const POOL: usize = Pool::$id as usize;
            #[inline]
            fn index(self) -> usize { self.0 as usize }
            fn pool_len(arena: &MirArena) -> usize { pool!($temp arena.$pool).len() }
        })*
    };
}
macro_rules! run_pools {
    ($temp:ident { $($pool:ident: $elem:ty,)* }) => {
        $(impl Index<Run<$elem>> for MirArena {
            type Output = [$elem];
            #[inline]
            fn index(&self, run: Run<$elem>) -> &[$elem] { &pool!($temp self.$pool)[run.range()] }
        }
        impl IndexMut<Run<$elem>> for MirArena {
            #[inline]
            fn index_mut(&mut self, run: Run<$elem>) -> &mut [$elem] { &mut pool_mut!($temp self.$pool)[run.range()] }
        }
        impl PoolElem for $elem {
            const POOL: usize = Pool::$pool as usize;
            fn pool_len(arena: &MirArena) -> usize { pool!($temp arena.$pool).len() }
        })*
    };
}
macro_rules! pools {
    (hot ids { $($id:ident => $pool:ident: $ty:ty,)* } hot runs { $($run_pool:ident: $elem:ty,)* }
     cold ids { $($cold_id:ident => $cold_pool:ident: $cold_ty:ty,)* } cold runs { $($cold_run_pool:ident: $cold_elem:ty,)* }) => {
        id_pools!(hot { $($id => $pool: $ty,)* });
        id_pools!(cold { $($cold_id => $cold_pool: $cold_ty,)* });
        run_pools!(hot { $($run_pool: $elem,)* });
        run_pools!(cold { $($cold_run_pool: $cold_elem,)* });
        #[allow(non_camel_case_types)]
        enum Pool { $($id,)* $($cold_id,)* $($run_pool,)* $($cold_run_pool,)* Count }
        pub(super) const POOLS: usize = Pool::Count as usize;
        /// See the module documentation. An empty arena allocates nothing.
        #[derive(Clone, Debug, Default)]
        pub struct MirArena {
            /// The projections of every `Place` in the body.
            pub projs: ProjTable,
            $($pool: Vec<$ty>,)*
            $($run_pool: Vec<$elem>,)*
            /// The pools most bodies leave empty, boxed by the first entry of any.
            cold: Option<Box<ColdPools>>,
        }
        #[derive(Clone, Debug, Default)]
        struct ColdPools {
            $($cold_pool: Vec<$cold_ty>,)*
            $($cold_run_pool: Vec<$cold_elem>,)*
        }
        impl MirArena {
            /// Empties the arena, keeping the memory of its node pools.
            pub fn clear(&mut self) {
                self.projs = ProjTable::new();
                $(self.$pool.clear();)*
                $(self.$run_pool.clear();)*
                if let Some(cold) = &mut self.cold {
                    $(cold.$cold_pool.clear();)*
                    $(cold.$cold_run_pool.clear();)*
                }
            }
        }
    };
}
// Hot: the pools at least half of `core`'s bodies use. Each cold one is empty in at least 74% of them.
pools! {
    hot ids {
        ConstOpId => consts: ConstOperand,
        RvalueId => rvalues: Rvalue,
        CallId => calls: CallTerm,
    }
    hot runs {
        operands: Operand,
        spans: Span,
    }
    cold ids {
        RepeatLenId => repeat_lens: Const,
        UserProjectionId => user_projections: UserTypeProjection,
        AggregateId => aggregates: AggregateKind,
        FakeReadId => fake_reads: FakeRead,
        CopyNonOverlappingId => copies: CopyNonOverlapping,
        SwitchId => switches: SwitchTargets,
        DropId => drops: DropTerm,
        TailCallId => tail_calls: TailCallTerm,
        AssertId => asserts: AssertTerm,
        YieldId => yields: YieldTerm,
    }
    cold runs {
        switch_values: u128,
        switch_blocks: BasicBlock,
    }
}

impl MirArena {
    /// An empty arena with room for the nodes of a body built from `exprs` THIR expressions, `calls` of
    /// them calls: one allocation per hot pool for most bodies.
    pub fn for_thir(exprs: usize, calls: usize) -> Self {
        Self {
            consts: Vec::with_capacity(exprs / 6 + 1),
            rvalues: Vec::with_capacity(exprs / 3 + 1),
            calls: Vec::with_capacity(calls),
            operands: Vec::with_capacity(calls.saturating_mul(2)),
            spans: Vec::with_capacity(calls.saturating_mul(2)),
            ..Self::default()
        }
    }
    #[inline]
    pub fn alloc<I: NodeId>(&mut self, node: I::Node) -> I { I::push(self, node) }
    pub fn operands(&mut self, ops: impl IntoIterator<Item = Operand>) -> Run<Operand> { Run::append(&mut self.operands, ops) }
    pub fn spans(&mut self, spans: impl IntoIterator<Item = Span>) -> Run<Span> { Run::append(&mut self.spans, spans) }

    pub fn constant(&mut self, constant: ConstOperand) -> Operand { Operand::Constant(self.alloc(constant)) }
    pub fn repeat(&mut self, op: Operand, len: Const) -> Rvalue { Rvalue::Repeat(op, self.alloc(len)) }
    pub fn aggregate(&mut self, kind: AggregateKind, ops: impl IntoIterator<Item = Operand>) -> Rvalue {
        Rvalue::Aggregate(self.alloc(kind), self.operands(ops))
    }
    pub fn assign(&mut self, place: Place, rvalue: Rvalue) -> StatementKind { StatementKind::Assign(place, self.alloc(rvalue)) }
    pub fn fake_read(&mut self, cause: FakeReadCause, place: Place) -> StatementKind { StatementKind::FakeRead(self.alloc(FakeRead { cause, place })) }
    pub fn switch_int(&mut self, discr: Operand, values: impl IntoIterator<Item = u128>, targets: impl IntoIterator<Item = BasicBlock>, otherwise: BasicBlock) -> TerminatorKind {
        let cold = self.cold.get_or_insert_default();
        let targets = SwitchTargets { values: Run::append(&mut cold.switch_values, values), targets: Run::append(&mut cold.switch_blocks, targets), otherwise };
        TerminatorKind::SwitchInt { discr, targets: self.alloc(targets) }
    }
    pub fn drop_term(&mut self, term: DropTerm) -> TerminatorKind { TerminatorKind::Drop(self.alloc(term)) }
    pub fn call(&mut self, term: CallTerm) -> TerminatorKind { TerminatorKind::Call(self.alloc(term)) }
    pub fn tail_call(&mut self, term: TailCallTerm) -> TerminatorKind { TerminatorKind::TailCall(self.alloc(term)) }
    pub fn assert(&mut self, term: AssertTerm) -> TerminatorKind { TerminatorKind::Assert(self.alloc(term)) }
    pub fn yield_term(&mut self, term: YieldTerm) -> TerminatorKind { TerminatorKind::Yield(self.alloc(term)) }

    /// Shortens a switch to the cases `keep` holds for.
    pub fn retain_switch_cases(&mut self, id: SwitchId, mut keep: impl FnMut(u128, BasicBlock) -> bool) {
        let SwitchTargets { values, targets, .. } = self[id];
        assert_eq!(values.len, targets.len);
        let mut kept = 0;
        for i in 0..values.len as usize {
            let (value, target) = (self[values][i], self[targets][i]);
            if keep(value, target) {
                self[values][kept] = value;
                self[targets][kept] = target;
                kept += 1;
            }
        }
        self[id].values.len = kept as u32;
        self[id].targets.len = kept as u32;
    }

    /// A copy of `rvalue`, one of this arena's, for a second owner.
    pub fn duplicate_rvalue(&mut self, rvalue: Rvalue) -> Rvalue {
        let Rvalue::Aggregate(kind, ops) = rvalue else { return rvalue };
        let kind = self.alloc(self[kind]);
        let start = self.operands.len();
        self.operands.extend_from_within(ops.range());
        Rvalue::Aggregate(kind, Run::added(start, &self.operands))
    }

    /// `op`, a node of `from`, as one of this arena's. Places keep their projection ids: a caller
    /// moving between bodies re-interns them itself.
    pub fn import_operand(&mut self, from: &MirArena, op: Operand) -> Operand {
        match op {
            Operand::Constant(id) => self.constant(from[id]),
            Operand::Copy(_) | Operand::Move(_) | Operand::RuntimeChecks(_) => op,
        }
    }
    pub fn import_operands(&mut self, from: &MirArena, ops: Run<Operand>) -> Run<Operand> {
        let start = self.operands.len();
        for &op in &from[ops] {
            let op = self.import_operand(from, op);
            self.operands.push(op);
        }
        Run::added(start, &self.operands)
    }
    /// As `import_operand`, for an rvalue.
    pub fn import_rvalue(&mut self, from: &MirArena, rvalue: Rvalue) -> Rvalue {
        match rvalue {
            Rvalue::Use(op) => Rvalue::Use(self.import_operand(from, op)),
            Rvalue::Repeat(op, len) => {
                let op = self.import_operand(from, op);
                self.repeat(op, from[len])
            }
            Rvalue::Cast(kind, op, ty) => Rvalue::Cast(kind, self.import_operand(from, op), ty),
            Rvalue::BinaryOp(op, (a, b)) => Rvalue::BinaryOp(op, (self.import_operand(from, a), self.import_operand(from, b))),
            Rvalue::UnaryOp(op, arg) => Rvalue::UnaryOp(op, self.import_operand(from, arg)),
            Rvalue::Aggregate(kind, ops) => Rvalue::Aggregate(self.alloc(from[kind]), self.import_operands(from, ops)),
            Rvalue::Ref(..) | Rvalue::ThreadLocalRef(_) | Rvalue::RawPtr(..) | Rvalue::Discriminant(_) | Rvalue::CopyForDeref(_) => rvalue,
        }
    }
}

impl StatementKind {
    /// The place and rvalue of an assignment, one of `arena`'s.
    #[inline]
    pub fn as_assign<'a>(&'a self, arena: &'a MirArena) -> Option<(&'a Place, &'a Rvalue)> {
        let StatementKind::Assign(place, rvalue) = self else { return None };
        Some((place, &arena[*rvalue]))
    }
}
impl TerminatorKind {
    #[inline]
    pub fn as_call<'a>(&self, arena: &'a MirArena) -> Option<&'a CallTerm> {
        let TerminatorKind::Call(call) = self else { return None };
        Some(&arena[*call])
    }
}
impl Terminator {
    /// The function and arguments of a call or tail call.
    #[inline]
    pub fn callee<'a>(&self, arena: &'a MirArena) -> Option<(&'a Operand, &'a [Operand])> {
        match self.kind {
            TerminatorKind::Call(id) => Some((&arena[id].func, &arena[arena[id].args])),
            TerminatorKind::TailCall(id) => Some((&arena[id].func, &arena[arena[id].args])),
            _ => None,
        }
    }
}
