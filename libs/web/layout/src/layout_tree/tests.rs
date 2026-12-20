#![forbid(unsafe_code)]
//! Identity, links, reclamation and size of the persistent layout tree.

use super::arena::{Arena, Occupant, Slot, PAGE_SLOTS};
use super::node::LayoutBox;
use super::*;
use makepad_web_css::{ComputedStyle, Display, LengthOrAuto};
use makepad_web_types::{FixedTextMeasurer, LayoutBoxId};

fn block() -> Arc<ComputedStyle> {
    let mut s = ComputedStyle::default();
    s.box_style.display = Display::Block;
    Arc::new(s)
}

fn key(k: u32) -> DomNodeKey {
    DomNodeKey(k)
}

fn tree_with_root() -> (LayoutTree, LayoutBoxId) {
    let mut tree = LayoutTree::new(Size::new(300.0, 200.0));
    let root = tree.set_root(NewBox::element(key(1), "html", block())).unwrap();
    (tree, root)
}

fn keys_of(tree: &LayoutTree, parent: LayoutBoxId) -> Vec<u32> {
    tree.children(parent).map(|c| tree.get(c).unwrap().dom_key().unwrap().0).collect()
}

#[test]
fn layout_box_is_compact() {
    let size = std::mem::size_of::<LayoutBox>();
    eprintln!("size_of::<LayoutBox>() = {size}, slot = {}", std::mem::size_of::<Slot<LayoutBox>>());
    assert!(size <= 88, "LayoutBox grew to {size} bytes");
    assert_eq!(std::mem::size_of::<Slot<LayoutBox>>(), size, "a slot costs no more than its box");
}

struct Probe(u32);

impl Occupant for Probe {
    fn gen(&self) -> u32 {
        self.0
    }
}

#[test]
fn reused_slots_and_released_pages_never_repeat_an_id() {
    let mut arena = Arena::<Probe>::new(2);
    let a = arena.alloc(Probe).unwrap();
    assert_eq!(a.slot, 2, "reserved slots are never handed out");
    arena.free(a).unwrap();
    let b = arena.alloc(Probe).unwrap();
    assert_eq!((b.slot, b.gen), (a.slot, a.gen + 1));
    assert!(arena.get(a).is_none() && arena.free(a).is_none(), "a stale id reads and frees nothing");
    // Fill three pages, then empty the last: its storage goes and a new page starts above
    // every generation the released one handed out.
    let ids: Vec<_> = (0..3 * PAGE_SLOTS).map(|_| arena.alloc(Probe).unwrap()).collect();
    let held = arena.pages_held();
    let last: Vec<_> = ids.iter().filter(|id| id.slot >= 3 * PAGE_SLOTS).copied().collect();
    assert!(!last.is_empty());
    let max_gen = last.iter().map(|id| id.gen).max().unwrap();
    for id in &last {
        arena.free(*id).unwrap();
    }
    assert_eq!(arena.pages_held(), held - 1, "an empty page is given back");
    for _ in 0..last.len() {
        let id = arena.alloc(Probe).unwrap();
        if id.slot >= 3 * PAGE_SLOTS {
            assert!(id.gen > max_gen || last.iter().all(|old| old.slot != id.slot || old.gen < id.gen));
        }
        assert!(last.iter().all(|old| arena.get(*old).is_none()), "no released id names a new box");
    }
}

#[test]
fn removed_boxes_stay_dead_when_their_key_and_slot_return() {
    let (mut tree, root) = tree_with_root();
    let a = tree.insert(root, None, NewBox::element(key(5), "div", block())).unwrap();
    assert_eq!(tree.insert(root, None, NewBox::element(key(5), "div", block())), Err(TreeError::KeyInUse));
    assert_eq!(tree.remove(a), Ok(1));
    let b = tree.insert(root, None, NewBox::element(key(5), "div", block())).unwrap();
    assert_eq!(b.slot, a.slot);
    assert_ne!(a, b);
    assert_eq!(tree.box_of(key(5)), Some(b));
    assert!(tree.get(a).is_none());
    assert_eq!(tree.set_style(a, block()), Err(TreeError::Stale));
    assert_eq!(tree.remove(a), Err(TreeError::Stale));
    assert_eq!(tree.insert(root, None, NewBox::element(DomNodeKey(GENERATED_ID_BASE), "div", block())), Err(TreeError::KeyOutOfRange));
}

#[test]
fn child_lists_keep_order_through_inserts_moves_and_removals() {
    let (mut tree, root) = tree_with_root();
    let a = tree.insert(root, None, NewBox::element(key(10), "div", block())).unwrap();
    let c = tree.insert(root, None, NewBox::element(key(12), "div", block())).unwrap();
    let b = tree.insert(root, Some(c), NewBox::element(key(11), "div", block())).unwrap();
    let z = tree.insert(root, Some(a), NewBox::element(key(9), "div", block())).unwrap();
    assert_eq!(keys_of(&tree, root), [9, 10, 11, 12]);
    let inner = tree.insert(b, None, NewBox::text(Some(key(20)), "text")).unwrap();
    assert_eq!(tree.insert(inner, None, NewBox::element(key(21), "div", block())), Err(TreeError::NotAContainer));
    assert_eq!(tree.reparent(b, b, None), Err(TreeError::Cycle));
    assert_eq!(tree.reparent(root, a, None), Err(TreeError::IsRoot));
    assert_eq!(tree.insert(a, Some(c), NewBox::element(key(22), "div", block())), Err(TreeError::NotAChild));
    tree.reparent(z, root, None).unwrap();
    assert_eq!(keys_of(&tree, root), [10, 11, 12, 9]);
    tree.reparent(c, a, None).unwrap();
    assert_eq!(keys_of(&tree, root), [10, 11, 9]);
    assert_eq!(keys_of(&tree, a), [12]);
    assert_eq!(tree.parent(c), Some(a));
    assert_eq!(tree.remove(b), Ok(2));
    assert_eq!(keys_of(&tree, root), [10, 9]);
    assert!(tree.box_of(key(20)).is_none());
    tree.remove(z).unwrap();
    tree.remove(a).unwrap();
    assert_eq!(keys_of(&tree, root), Vec::<u32>::new());
    let d = tree.insert(root, None, NewBox::element(key(13), "div", block())).unwrap();
    assert_eq!(tree.children(root).collect::<Vec<_>>(), [d]);
}

#[test]
fn removing_a_huge_subtree_returns_its_memory() {
    let (mut tree, root) = tree_with_root();
    tree.layout(&mut FixedTextMeasurer);
    let before = tree.memory();
    let list = tree.insert(root, None, NewBox::element(key(2), "div", block())).unwrap();
    for k in 0..100_000 {
        tree.insert(list, None, NewBox::text(Some(key(10 + k)), "x")).unwrap();
    }
    let grown = tree.memory();
    assert_eq!(grown.live_boxes, before.live_boxes + 100_001);
    assert!(grown.slot_bytes > 100_000 * std::mem::size_of::<LayoutBox>());
    assert_eq!(tree.remove(list), Ok(100_001));
    let after = tree.memory();
    assert_eq!(after.live_boxes, before.live_boxes);
    assert!(after.pages_held <= before.pages_held + 1, "{after:?} kept pages past {before:?}");
    assert!(after.slot_bytes * 50 < grown.slot_bytes, "{after:?} vs {grown:?}");
    assert!(after.key_index_bytes * 50 < grown.key_index_bytes, "{after:?} vs {grown:?}");
}

#[test]
fn unchanged_trees_skip_layout_and_equal_styles_mark_nothing() {
    let (mut tree, root) = tree_with_root();
    let style = block();
    let div = tree.insert(root, None, NewBox::element(key(2), "div", style.clone())).unwrap();
    assert!(tree.layout(&mut FixedTextMeasurer).fragments > 0);
    assert!(!tree.needs_layout());
    assert!(tree.layout(&mut FixedTextMeasurer).skipped);
    assert_eq!(tree.set_style(div, style.clone()), Ok(StyleDiff::None));
    assert_eq!(tree.set_style(div, Arc::new((*style).clone())), Ok(StyleDiff::None));
    assert!(!tree.needs_layout());
    let mut taller = (*style).clone();
    taller.box_style.height = LengthOrAuto::px(40.0);
    assert_eq!(tree.set_style(div, Arc::new(taller)), Ok(StyleDiff::LayoutSelf));
    assert!(tree.get(root).unwrap().needs_layout(), "an ancestor of a changed box is marked");
    let pass = tree.layout(&mut FixedTextMeasurer);
    assert!(pass.incremental && !pass.skipped);
    assert_eq!(tree.box_rect(div).unwrap().height, 40.0);
    assert!(!tree.get(root).unwrap().needs_layout());
    tree.mark_font_gen_changed(1);
    assert!(!tree.layout(&mut FixedTextMeasurer).incremental, "new fonts reuse nothing");
}
