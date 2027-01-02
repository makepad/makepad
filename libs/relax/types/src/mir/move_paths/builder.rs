//! rustc_mir_dataflow/src/move_paths/builder.rs:24,107,363,379,423,448,539,565.
use super::*;
use crate::types::{TyKind};

struct Builder<'a> {
    decls: &'a LocalDecls, arena: &'a mut MirArena, prog: &'a Program, tcx: &'a Tcx, filter: &'a dyn Fn(TyId) -> bool,
    loc: Location, data: MoveData, env: crate::tcx::TypingEnv,
}

pub(super) fn gather_moves(body: &mut Body, prog: &Program, tcx: &Tcx, env: crate::tcx::TypingEnv, filter: &dyn Fn(TyId) -> bool) -> MoveData {
    let (loc_map, init_loc_map) = (LocationMap::new(body), LocationMap::new(body));
    let mut builder = Builder {
        decls: &body.local_decls, arena: &mut body.arena, prog, tcx, filter, env, loc: Location::default(),
        data: MoveData {
            move_paths: Vec::new(), moves: Vec::new(), inits: Vec::new(),
            loc_map, init_loc_map,
            path_map: Vec::new(), init_path_map: Vec::new(),
            rev_lookup: MovePathLookup { locals: vec![None; body.local_decls.len()], projections: HashMap::default(),
                deref_chains: vec![Vec::new(); body.local_decls.len()] },
        },
    };
    for (i, &ty) in body.local_decls.tys().iter().enumerate() {
        if !body.local_decls.flags_at(i).is_deref_temp() && filter(ty) {
            let path = add_path_in(&mut builder.data.move_paths, &mut builder.data.path_map,
                &mut builder.data.init_path_map, None, Place::local(Local(i as u32)));
            builder.data.rev_lookup.locals[i] = Some(path);
        }
    }
    for i in 1..=body.arg_count {
        if let Some(path) = builder.data.rev_lookup.find_local(Local(i)) {
            builder.record_init(path, InitKind::Deep, InitLocation::Argument(Local(i)));
        }
    }
    for (i, block) in body.basic_blocks.iter().enumerate() {
        for (j, stmt) in block.statements.iter().enumerate() {
            builder.loc = Location { block: BasicBlock(i as u32), statement_index: j };
            builder.statement(stmt);
            builder.data.loc_map.finish_point();
            builder.data.init_loc_map.finish_point();
        }
        builder.loc = Location { block: BasicBlock(i as u32), statement_index: block.statements.len() };
        builder.terminator(block.terminator.as_ref().expect("unfinished MIR"));
        builder.data.loc_map.finish_point();
        builder.data.init_loc_map.finish_point();
    }
    debug_assert!(builder.data.loc_map.is_complete());
    debug_assert!(builder.data.init_loc_map.is_complete());
    builder.data
}

fn add_path_in(paths: &mut Vec<MovePath>, path_map: &mut Vec<Vec<usize>>, init_path_map: &mut Vec<Vec<usize>>,
    parent: Option<usize>, place: Place) -> usize {
    let index = paths.len();
    let next_sibling = parent.and_then(|p| paths[p].first_child());
    paths.push(MovePath { parent: MovePath::pack_opt(parent), place, first_child: MovePath::pack_opt(None), next_sibling: MovePath::pack_opt(next_sibling) });
    if let Some(p) = parent { paths[p].set_first_child(index); }
    path_map.push(Vec::new());
    init_path_map.push(Vec::new());
    index
}

fn record_move_in(moves: &mut Vec<MoveOut>, loc_map: &mut LocationMap, path_map: &mut [Vec<usize>], path: usize, loc: Location) {
    let index = moves.len();
    moves.push(MoveOut { path, source: loc });
    loc_map.push_current(loc, index);
    path_map[path].push(index);
}

impl Builder<'_> {
    fn place_ty(&self, place: &Place) -> PlaceTy {
        let mut ty = PlaceTy::from_ty(self.decls.ty(place.local));
        for elem in self.arena.projs.elems(place.proj) {
            ty = ty.projection_ty_normalized(self.prog, self.tcx, self.env, elem).expect("invalid MIR projection");
        }
        ty
    }
    /// A new move path child of `base`, keyed `(base, key)`, unless it exists. `place` builds the
    /// path's place (interning into the body's table) only when the path is new.
    fn child_path(&mut self, base: usize, key: MoveSubPath, place: impl FnOnce(&mut ProjTable) -> Place) -> usize {
        if let Some(&path) = self.data.rev_lookup.projections.get(&(base, key)) { return path; }
        let place = place(&mut self.arena.projs);
        let path = add_path_in(&mut self.data.move_paths, &mut self.data.path_map, &mut self.data.init_path_map, Some(base), place);
        self.data.rev_lookup.projections.insert((base, key), path);
        path
    }
    /// All prefixes are created even if a later projection prevents recording the move.
    /// Union coalescing does not bypass the remaining legality checks.
    fn move_path_for(&mut self, place: &Place, moving: bool) {
        let Some(mut base) = self.data.rev_lookup.find_local(place.local) else { return; };
        if place.proj.is_empty() {
            debug_assert!(self.data.rev_lookup.deref_chains[place.local.0 as usize].is_empty(), "bare deref temporary");
            if moving { self.record_move(base); }
            return;
        }
        let mut union_path = None;
        // The deref chain is taken out while its places are walked (paths are added meanwhile) and put back after.
        let chain = std::mem::take(&mut self.data.rev_lookup.deref_chains[place.local.0 as usize]);
        let found = self.walk_sources(&chain, *place, moving, &mut base, &mut union_path);
        self.data.rev_lookup.deref_chains[place.local.0 as usize] = chain;
        if found && moving { self.record_move(union_path.unwrap_or(base)); }
    }
    /// Walks the projections of the deref chain's places, then of `place`, creating move paths.
    /// False when a projection stops the walk (the move is not recorded).
    fn walk_sources(&mut self, chain: &[Place], place: Place, moving: bool, base: &mut usize, union_path: &mut Option<usize>) -> bool {
        let sources = chain.len() + 1;
        for s in 0..sources {
            let source = if s < chain.len() { chain[s] } else { place };
            let mut cur_ty = PlaceTy::from_ty(self.decls.ty(source.local));
            assert!(self.tcx.tys.contains(cur_ty.ty), "invalid MIR projection");
            for prefix_len in 0..self.arena.projs.len(source.proj) {
                let elem = &{ self.arena.projs.elems(source.proj)[prefix_len] };
                if self.tcx.tys.has_error(cur_ty.ty) { return false; }
                let key = match MoveSubPath::of(elem) {
                    SubPath::Skip => {
                        cur_ty = cur_ty.projection_ty_normalized(self.prog, self.tcx, self.env, elem).expect("invalid MIR projection");
                        continue;
                    }
                    SubPath::Stop => return false,
                    SubPath::Subslice { from, to } => {
                        let projs = &self.arena.projs;
                        let mut trailing = projs.elems(source.proj)[prefix_len + 1..].iter()
                            .chain(chain.iter().chain(std::iter::once(&place)).skip(s + 1).flat_map(|p| projs.elems(p.proj)));
                        assert!(trailing.all(|e| MoveSubPath::of(e) == SubPath::Skip));
                        let TyKind::Array(inner, len) = self.tcx.tys.kind(cur_ty.ty) else { panic!("fixed subslice requires array"); };
                        let len = len.try_to_target_usize(&self.tcx.tys).expect("subslice requires fixed array length");
                        if !(self.filter)(*inner) { return false; }
                        for offset in from..to {
                            let path = self.child_path(*base, MoveSubPath::ConstantIndex(offset), |projs| {
                                let prefix = projs.prefix(source.proj, prefix_len);
                                Place { local: source.local, proj: projs.child(prefix, PlaceElem::constant_index(offset, len, false)) }
                            });
                            if moving { record_move_in(&mut self.data.moves, &mut self.data.loc_map, &mut self.data.path_map, path, self.loc); }
                        }
                        return false;
                    }
                    SubPath::One(key) => key,
                };
                match key {
                    MoveSubPath::Deref => match self.tcx.tys.kind(cur_ty.ty) {
                        TyKind::Ref(..) | TyKind::Ptr(..) => return false,
                        TyKind::Adt(def, _, _) => assert!(self.tcx.adts[def].is_box(), "ADT deref must be Box"),
                        _ => panic!("invalid MIR dereference"),
                    },
                    MoveSubPath::Field(_) => match self.tcx.tys.kind(cur_ty.ty) {
                        TyKind::Adt(def, _, _) => {
                            if self.tcx.adt_destructor(*def).is_some() { return false; }
                            if self.tcx.adts[def].is_union() { union_path.get_or_insert(*base); }
                        }
                        TyKind::Closure(..) | TyKind::Tuple(_) => (),
                        _ => panic!("invalid MIR field base"),
                    },
                    MoveSubPath::ConstantIndex(_) => match self.tcx.tys.kind(cur_ty.ty) {
                        TyKind::Slice(_) => return false,
                        TyKind::Array(..) => (),
                        _ => panic!("invalid MIR constant index"),
                    },
                    MoveSubPath::Downcast(_) => (),
                }
                let next_ty = cur_ty.projection_ty_normalized(self.prog, self.tcx, self.env, elem).expect("invalid MIR projection");
                if !(self.filter)(next_ty.ty) { return false; }
                if union_path.is_none() {
                    *base = self.child_path(*base, key, |projs| {
                        let proj = match *elem {
                            // A stale field annotation: the stored path carries the normalized type.
                            PlaceElem::Field(f, ty) if ty != next_ty.ty => projs.child(projs.prefix(source.proj, prefix_len), PlaceElem::Field(f, next_ty.ty)),
                            _ => projs.prefix(source.proj, prefix_len + 1),
                        };
                        Place { local: source.local, proj }
                    });
                }
                cur_ty = next_ty;
            }
        }
        true
    }
    fn record_move(&mut self, path: usize) {
        record_move_in(&mut self.data.moves, &mut self.data.loc_map, &mut self.data.path_map, path, self.loc);
    }
    fn record_init(&mut self, path: usize, kind: InitKind, location: InitLocation) {
        let index = self.data.inits.len();
        self.data.inits.push(Init { path, kind, location });
        self.data.init_path_map[path].push(index);
        if let InitLocation::Statement(loc) = location { self.data.init_loc_map.push_current(loc, index); }
    }
    fn init(&mut self, place: &Place, kind: InitKind) {
        if place.proj.is_empty() {
            if let Some(path) = self.data.rev_lookup.find_local(place.local) {
                self.record_init(path, kind, InitLocation::Statement(self.loc));
            }
            return;
        }
        let mut place = *place;
        if let Some((parent, PlaceElem::Field(..))) = self.arena.projs.split_last(place.proj) {
            let prefix = Place { local: place.local, proj: parent };
            if let TyKind::Adt(def, _, _) = self.tcx.tys.kind(self.place_ty(&prefix).ty) {
                if self.tcx.adts[def].is_union() { place = prefix; }
            }
        }
        if let LookupResult::Exact(path) = self.data.rev_lookup.find(&self.arena.projs, &place) {
            self.record_init(path, kind, InitLocation::Statement(self.loc));
        }
    }
    fn statement(&mut self, stmt: &Statement) {
        match stmt.kind {
            StatementKind::Assign(place, rvalue) => {
                let rvalue = self.arena[rvalue];
                let Rvalue::CopyForDeref(reffed) = rvalue else {
                    self.move_path_for(&place, false);
                    self.init(&place, InitKind::Deep);
                    return self.rvalue(rvalue);
                };
                assert!(place.proj.is_empty());
                assert!(self.decls.is_deref_temp(place.local));
                let lookup = &mut self.data.rev_lookup;
                let mut chain = std::mem::take(&mut lookup.deref_chains[reffed.local.0 as usize]);
                chain.push(reffed);
                lookup.locals[place.local.0 as usize] = lookup.locals[chain[0].local.0 as usize];
                lookup.deref_chains[place.local.0 as usize] = chain;
            }
            StatementKind::FakeRead(id) => {
                let place = self.arena[id].place;
                self.move_path_for(&place, false);
            }
            StatementKind::StorageDead(local) => {
                if !self.decls.is_deref_temp(local) {
                    self.move_path_for(&Place::local(local), true);
                }
            }
            StatementKind::SetDiscriminant { .. } => panic!("SetDiscriminant must not exist during move gathering"),
            StatementKind::StorageLive(_) | StatementKind::PlaceMention(_)
            | StatementKind::AscribeUserType(..) | StatementKind::Intrinsic(_)
            | StatementKind::ConstEvalCounter | StatementKind::Nop | StatementKind::BackwardIncompatibleDropHint { .. } => (),
        }
    }
    fn operand(&mut self, operand: Operand) {
        if let Operand::Move(place) = operand { self.move_path_for(&place, true); }
    }
    fn operands(&mut self, operands: Run<Operand>) {
        for i in 0..operands.len() { self.operand(self.arena[operands][i]); }
    }
    fn rvalue(&mut self, value: Rvalue) {
        match value {
            Rvalue::Use(op) | Rvalue::Repeat(op, _) | Rvalue::Cast(_, op, _)
            | Rvalue::UnaryOp(_, op) => self.operand(op),
            Rvalue::BinaryOp(_, ops) => { self.operand(ops.0); self.operand(ops.1); }
            Rvalue::Aggregate(_, ops) => self.operands(ops),
            Rvalue::CopyForDeref(_) => unreachable!(),
            Rvalue::Ref(..) | Rvalue::RawPtr(..) | Rvalue::Discriminant(_)
            | Rvalue::ThreadLocalRef(_) => (),
        }
    }
    fn terminator(&mut self, term: &Terminator) {
        match term.kind {
            TerminatorKind::SwitchInt { discr, .. } => self.operand(discr),
            TerminatorKind::Assert(id) => self.operand(self.arena[id].cond),
            TerminatorKind::Call(id) => {
                let CallTerm { func, args, destination, target, .. } = self.arena[id];
                self.operand(func);
                self.operands(args);
                if target.is_some() {
                    self.move_path_for(&destination, false);
                    self.init(&destination, InitKind::NonPanicPathOnly);
                }
            }
            TerminatorKind::TailCall(id) => {
                let TailCallTerm { func, args, .. } = self.arena[id];
                self.operand(func);
                self.operands(args);
            }
            TerminatorKind::Yield(id) => {
                let YieldTerm { value, resume_arg, .. } = self.arena[id];
                self.operand(value);
                self.move_path_for(&resume_arg, false);
                self.init(&resume_arg, InitKind::Deep);
            }
            TerminatorKind::InlineAsm(_) => panic!("move paths require semantic MIR; inline asm is unsupported"),
            TerminatorKind::Goto { .. } | TerminatorKind::FalseEdge { .. } | TerminatorKind::FalseUnwind { .. }
            | TerminatorKind::Return | TerminatorKind::UnwindResume | TerminatorKind::UnwindTerminate(_)
            | TerminatorKind::CoroutineDrop | TerminatorKind::Unreachable | TerminatorKind::Drop(_) => (),
        }
    }
}
