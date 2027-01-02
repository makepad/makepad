use super::cfg::{BlockAndExtension, Cfg};
use super::thir::{FieldPat, OptPatId, Pat, PatId, PatKind, Thir};
use super::*;
use crate::mir::{BindingMode, ByRef, FieldIdx, Local, Mutability, Place, SourceInfo, TerminatorKind, VariantIdx};
use crate::program::Sym;
use crate::tcx::Tcx;

#[test]
fn cfg_blocks_terminate_once_and_cleanup_is_marked() {
    let mut cfg = Cfg::default();
    let (a, b) = (cfg.start_new_block(), cfg.start_new_cleanup_block());
    assert!(!cfg.block_data(a).is_cleanup && cfg.block_data(b).is_cleanup);
    cfg.push_storage_live(a, SourceInfo::default(), Local(1));
    cfg.goto(a, SourceInfo::default(), b);
    assert!(matches!(cfg.block_data(a).terminator.as_ref().unwrap().kind, TerminatorKind::Goto { target } if target == b));
    assert_eq!(cfg.block_data(a).statements.len(), 1);
    let super::cfg::BlockAnd(block, ()) = a.unit();
    assert_eq!(block, a);
}

#[test]
fn place_builder_projects_in_order() {
    let tcx = Tcx::new();
    let builder = PlaceBuilder::from(Local(1)).deref().field(FieldIdx(2), tcx.tys.i32_).downcast(None, VariantIdx(1)).index(Local(3));
    assert_eq!(builder.base(), PlaceBase::Local(Local(1)));
    assert_eq!(builder.projection().len(), 4);
    let place = Place::local(Local(1));
    assert_eq!(PlaceBuilder::from_place(place, &crate::mir::ProjTable::new()), PlaceBuilder::from(Local(1)));
}

#[test]
fn pat_walk_visits_subpatterns_and_bindings() {
    let tcx = Tcx::new();
    let (span, ty) = (crate::mir::Span::default(), tcx.tys.i32_);
    let mut thir = Thir::default();
    let pat = |thir: &mut Thir, kind| thir.alloc_pat(Pat { ty, span, kind });
    let wild = pat(&mut thir, PatKind::Wild);
    let binding = pat(&mut thir, PatKind::Binding {
        name: Sym::default(), mode: BindingMode(ByRef::No, Mutability::Not), var: thir::LocalVarId(7), ty, subpattern: OptPatId::NONE, is_primary: true, is_shorthand: false });
    let subpatterns = thir.alloc_list(&[FieldPat { field: FieldIdx(0), pattern: wild }, FieldPat { field: FieldIdx(1), pattern: binding }]);
    let leaf = pat(&mut thir, PatKind::Leaf { subpatterns });
    let mut seen = Vec::new();
    thir.walk_pat_always(leaf, |id, _| seen.push(id));
    assert_eq!(seen, [leaf, wild, binding], "pre-order");
    let mut bindings = 0;
    thir.each_binding(leaf, |_, by_ref, _, _| { assert_eq!(by_ref, ByRef::No); bindings += 1 });
    assert_eq!(bindings, 1);
    assert!(thir[binding].simple_ident().is_some() && thir[leaf].simple_ident().is_none());
    let never = pat(&mut thir, PatKind::Never);
    let one = thir.alloc_list(&[never]);
    let both = thir.alloc_list(&[never, leaf]);
    let (one, both) = (pat(&mut thir, PatKind::Or { pats: one }), pat(&mut thir, PatKind::Or { pats: both }));
    assert!(thir.is_never_pattern(one) && !thir.is_never_pattern(both) && !thir.is_never_pattern(leaf));
}

#[test]
fn thir_nodes_are_small() {
    use std::mem::size_of;
    use super::thir::{Expr, ExprKind, StmtKind};
    assert_eq!((size_of::<ExprKind>(), size_of::<Expr>()), (16, 40));
    assert_eq!((size_of::<PatKind>(), size_of::<Pat>()), (24, 40));
    assert_eq!(size_of::<StmtKind>(), 12);
}

#[test]
fn thir_lists_nest() {
    let mut thir = Thir::default();
    let outer = thir.open_list();
    thir.push_elem(&outer, PatId(1));
    let inner = thir.open_list();
    thir.push_elem(&inner, PatId(2));
    thir.push_elem(&inner, PatId(3));
    assert_eq!(thir.open_elems(&inner), [PatId(2), PatId(3)]);
    let inner = thir.close_list(inner);
    let whole = thir.alloc_list(&[PatId(4)]);
    let empty = thir.open_list::<PatId>();
    assert!(thir.close_list(empty).is_empty());
    thir.push_elem(&outer, PatId(5));
    let outer = thir.close_list(outer);
    assert_eq!(thir.list(outer), [PatId(1), PatId(5)]);
    assert_eq!(thir.list(inner), [PatId(2), PatId(3)]);
    assert_eq!(thir.list(whole), [PatId(4)]);
}

/// Nested patterns, a guard, a capturing closure, functional update and const blocks in one body: every
/// child list and side row is read back through the MIR it lowers to.
#[test]
fn nested_bodies_lower_through_the_arenas() {
    use crate::borrowck::body::{const_children, BodyKind as Kind};
    let (prog, tcx) = thir::cx::tests::core_program(
        "pub struct P { a: u8, b: (u8, [u8; 3]), c: u8 } pub enum E { N, S(P, u8), T { x: u8, y: P } }
        pub fn three(a: u8, b: u8, c: u8) -> u8 { a }
        pub fn thir_cx_probe(e: E, p: P) -> u8 {
            let n = match e {
                E::S(P { a: 1..=5 | 9, b: (q, [h, .., 7]), .. }, k @ (2 | 3)) if q == h => three(q, three(h, k, 4), const { 5 }),
                E::T { x, y: P { b: whole @ (_, [_, m, _]), .. } } => three(x, m, whole.0),
                E::S(..) | E::T { .. } => 6,
                E::N => 0,
            };
            let made = P { c: n, a: three(1, 2, 3), ..p };
            let add = |z: u8| three(made.a, z, made.c);
            let _r = [const { 8u8 }; 2];
            three(add(n), (made.b.0, n).1, 1)
        }");
    let def = pattern::tests::named(&prog, "thir_cx_probe");
    let body = tcx.typeck(&prog, def);
    assert!(body.errors.is_empty(), "{:?}", body.errors);
    let env = crate::tcx::TypingEnv::fully_monomorphized(&prog);
    let state = crate::tcx::EvalState::new();
    let eval = crate::tcx::EvalCx::new(&prog, &tcx, env, &state);
    let root = BuildRoot::new(BuildCx { prog: &prog, tcx: &tcx, env, eval: &eval }, &body).unwrap();
    let owner = CheckedBody { owner: def, kind: Kind::Function };
    let thir = root.thir_body(owner).unwrap();
    let shown = thir.thir.arms.iter().map(|arm| {
        let (mut nodes, mut names) = (0, Vec::new());
        thir.thir.walk_pat_always(arm.pattern, |_, _| nodes += 1);
        thir.thir.each_binding(arm.pattern, |name, _, _, _| names.push(prog.syms.str(name).to_string()));
        (nodes, names.join(" "))
    }).collect::<Vec<_>>();
    assert_eq!(shown, [(15, "q h k".to_string()), (10, "x whole m".to_string()), (3, String::new()), (1, String::new())]);

    let mut owners = vec![owner];
    owners.extend(const_children(&prog, &tcx, &body));
    owners.extend(driver::closure_children(&prog, &tcx, &body));
    let text = owners.into_iter().map(|owner| {
        let mir = build_mir(&root, owner).unwrap_or_else(|e| panic!("{e:?}"));
        let errors = crate::mir::validate::validate(&mir, &tcx);
        assert!(errors.is_empty(), "{errors:?}");
        crate::mir::pretty::print_body(&prog, &tcx, "probe", &mir)
    }).collect::<Vec<_>>();
    // the argument count of each call of `three`
    let calls = |mir: &str| mir.lines().filter(|l| l.contains(" = ")).filter_map(|l| l.split_once("three(")).map(|(_, args)| args.split(')').next().unwrap().matches(", ").count() + 1).collect::<Vec<_>>();
    assert_eq!(calls(&text[0]), [3; 5], "{}", text[0]);
    assert_eq!(calls(text.last().unwrap()), [3], "{}", text.last().unwrap());
}

#[test]
fn drop_tree_links_exits_through_shared_drops() {
    use super::scope::{DropData, DropKind, DropTree, ExitScopes, ROOT_NODE};
    let mut cfg = Cfg::default();
    let (a, b, root) = (cfg.start_new_block(), cfg.start_new_block(), cfg.start_new_block());
    let info = SourceInfo::default();
    for blk in [a, b] {
        cfg.terminate(blk, info, TerminatorKind::UnwindResume);
    }
    let mut tree = DropTree::new();
    let value = DropData { source_info: info, local: Local(2), kind: DropKind::Value };
    let storage = DropData { source_info: info, local: Local(3), kind: DropKind::Storage };
    let d1 = tree.add_drop(value, ROOT_NODE);
    assert_eq!(tree.add_drop(value, ROOT_NODE), d1, "identical (next, local) nodes are shared");
    let d2 = tree.add_drop(storage, d1);
    tree.add_entry_point(a, d2); // a: StorageDead(_3) then Drop(_2)
    tree.add_entry_point(b, d1); // b: Drop(_2) only
    let blocks = tree.build_mir::<ExitScopes>(&mut cfg, Some(root)).unwrap();
    let (blk2, blk1) = (blocks[d2].unwrap(), blocks[d1].unwrap());
    assert!(matches!(cfg.terminator(a).kind, TerminatorKind::Goto { target } if target == blk2));
    assert!(matches!(cfg.terminator(b).kind, TerminatorKind::Goto { target } if target == blk1));
    assert!(matches!(cfg.terminator(blk1).kind, TerminatorKind::Drop(d) if cfg.arena[d].target == root));
    assert!(matches!(cfg.terminator(blk2).kind, TerminatorKind::Goto { target } if target == blk1));
    assert!(matches!(cfg.block_data(blk2).statements[0].kind, crate::mir::StatementKind::StorageDead(Local(3))));
}
