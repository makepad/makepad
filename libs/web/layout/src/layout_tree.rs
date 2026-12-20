#![forbid(unsafe_code)]
//! A persistent layout tree: boxes that keep their identity across layouts, an invalidation
//! API that records what changed, and fragments stored relative to their parent fragment.
//!
//! The caller mirrors its styled document into the tree with [`LayoutTree::insert`],
//! [`remove`](LayoutTree::remove), [`reparent`](LayoutTree::reparent) and the setters, then
//! calls [`layout`](LayoutTree::layout). Every edit marks the boxes whose inputs changed, so
//! the set of changed inputs a layout sees is complete by construction, and a layout reuses
//! the last one wherever the formatting engine can prove a subtree independent of the
//! change. A layout with nothing marked returns at once.
//!
//! Identity: a box is named by a generational [`LayoutBoxId`]. A removed box's id never names
//! another box, and the slots of a removed subtree return to the allocator page by page.
//! Element and text boxes carry the caller's [`DomNodeKey`]; generated content and the
//! anonymous boxes layout makes have ids of their own and no key.
//!
//! Geometry: each box keeps its first fragment as a border-box origin relative to its parent
//! fragment's, in `f64`, and a size. An absolute position is the exact sum along the parent
//! chain, rounded to `f32` once. A parent moving leaves its descendants' fragments unchanged,
//! so after a layout only boxes whose own place, size or content changed report damage.
//!
//! Cost: an edit is O(1) plus O(depth) to mark ancestors (amortized: marking stops at the
//! first marked ancestor); removing a subtree is O(its boxes). The tree keeps the formatting
//! engine's input from the last layout and rebuilds only the boxes whose inputs changed and
//! the child lists along their paths. The engine lays out the changed boxes, their ancestors
//! and every box it cannot prove independent of them, and copies each clean independent
//! subtree from the last layout. The engine's output keeps document coordinates, so reading
//! it back into fragments, damage and observed sizes is still one walk over every fragment.

mod arena;
mod bridge;
mod node;
mod view;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_equiv;

pub use crate::input::ReplacedInput;
pub use node::{BoxKind, LayoutBox};
pub use view::{LayoutPaintView, ResizeBoxes, StickyLayout};

use crate::input::{LayoutInputNode, MarkerInput, TableSpan};
use crate::{LayoutFragCache, PaintableTree};
use arena::{Arena, MAX_SLOTS};
use makepad_web_css::{ComputedStyle, StyleDiff};
use makepad_web_types::{DomNodeKey, LayoutBoxId, Point, Rect, Size};
use node::{dirty, flag, RareLayoutBox, NONE};
use std::sync::Arc;

/// Engine ids at or above this belong to boxes without a document key: the slot is added.
/// Document keys stay below it.
pub const GENERATED_ID_BASE: u32 = 0x8000_0000;

/// Why an edit was refused. A refused edit changes nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeError {
    /// The id names a removed box, or a slot never handed out.
    Stale,
    /// A text box has no children and no style.
    NotAContainer,
    /// `before` is not a child of the parent given.
    NotAChild,
    /// A box cannot move into its own subtree.
    Cycle,
    /// Another live box has this document key.
    KeyInUse,
    /// Document keys stay below [`GENERATED_ID_BASE`].
    KeyOutOfRange,
    /// Layout's own boxes are not edited by the caller.
    Generated,
    /// The tree has no root to insert under.
    NoRoot,
    /// The root has no parent to move from.
    IsRoot,
    /// Every slot is in use.
    Full,
}

/// A box to add, with its inputs.
#[derive(Clone, Debug)]
pub struct NewBox {
    kind: BoxKind,
    dom: Option<DomNodeKey>,
    label: Option<Arc<str>>,
    style: Option<Arc<ComputedStyle>>,
    rare: RareLayoutBox,
}

impl NewBox {
    pub fn element(dom: DomNodeKey, tag: impl Into<Arc<str>>, style: Arc<ComputedStyle>) -> Self {
        Self { kind: BoxKind::Element, dom: Some(dom), label: Some(tag.into()), style: Some(style), rare: Default::default() }
    }

    /// Text; `dom` is `None` for the text of generated content.
    pub fn text(dom: Option<DomNodeKey>, text: impl Into<Arc<str>>) -> Self {
        Self { kind: BoxKind::Text, dom, label: Some(text.into()), style: None, rare: Default::default() }
    }

    /// `::before` (`after == false`) or `::after` content. Its text goes in as a child.
    pub fn pseudo(after: bool, style: Arc<ComputedStyle>) -> Self {
        let kind = if after { BoxKind::After } else { BoxKind::Before };
        Self { kind, dom: None, label: None, style: Some(style), rare: Default::default() }
    }

    pub fn with_replaced(mut self, replaced: ReplacedInput) -> Self {
        self.rare.replaced = Some(replaced);
        self
    }

    pub fn with_marker(mut self, marker: MarkerInput) -> Self {
        self.rare.marker = Some(marker);
        self
    }

    pub fn with_table_span(mut self, span: TableSpan) -> Self {
        self.rare.table_span = span;
        self
    }
}

/// How a box's geometry changed in a layout, or since one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DamageKind {
    /// It got a fragment: inserted, or shown.
    Added,
    /// It lost its fragment: removed, or hidden. For a removal, `old` covers the subtree.
    Removed,
    /// Only its place in its parent fragment changed: its subtree moved with it, unchanged
    /// up to the rounding of the engine's absolute `f32` positions at the new place.
    Moved,
    /// Its size or what it paints changed. Its descendants report their own changes.
    Changed,
}

/// One box's damage. Rectangles are border boxes in document coordinates, before scrolling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxDamage {
    pub id: LayoutBoxId,
    pub kind: DamageKind,
    pub old: Option<Rect>,
    pub new: Option<Rect>,
}

/// What one [`LayoutTree::layout`] call did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayoutPass {
    /// Nothing had changed: no layout ran.
    pub skipped: bool,
    /// The engine was given the last layout to reuse.
    pub incremental: bool,
    /// Independent subtrees the engine copied from the last layout.
    pub reused_subtrees: usize,
    /// Engine passes that had nothing to reuse: the first layout, a new viewport or fonts,
    /// or a scrollbar appearing or going, which lays the page out again.
    pub full_layouts: usize,
    /// Boxes the engine laid out rather than copied. A box laid out more than once in a
    /// layout (a measuring probe of a flex or grid item, say) counts each time.
    pub boxes_laid_out: usize,
    /// Of those, the boxes outside every absolutely positioned or fixed subtree.
    pub in_flow_boxes_laid_out: usize,
    /// Boxes whose engine input this layout built: every box for the first layout, then
    /// only the boxes whose inputs changed and new or moved subtrees.
    pub boxes_projected: usize,
    /// Fragments in the output.
    pub fragments: usize,
    /// Fragments whose stored offset or size changed.
    pub geometry_writes: usize,
    /// Damage entries this layout added.
    pub damaged: usize,
}

/// Memory the tree holds, for accounting and reclamation checks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayoutTreeMemory {
    pub live_boxes: usize,
    pub pages_held: usize,
    pub slot_bytes: usize,
    pub key_index_bytes: usize,
    pub output_fragments: usize,
    /// Nodes of the engine input kept from the last layout.
    pub input_nodes: usize,
}

/// The last layout's output: the engine's tree and reuse cache, and each fragment's box.
pub(crate) struct Output {
    pub tree: PaintableTree,
    pub cache: LayoutFragCache,
    pub owners: Vec<LayoutBoxId>,
}

/// A persistent layout tree. See the [module docs](self).
pub struct LayoutTree {
    pub(crate) arena: Arena<LayoutBox>,
    /// Document key to slot.
    keys: Vec<u32>,
    pub(crate) root: u32,
    pub(crate) viewport: Size,
    pub(crate) viewport_scroll: Point,
    font_gen: u64,
    /// The next layout cannot reuse the last one.
    full: bool,
    /// Slots whose inputs changed since the last layout.
    queue: Vec<u32>,
    pub(crate) observed: Vec<u32>,
    pub(crate) scrolled: Vec<u32>,
    pub(crate) damage: Vec<BoxDamage>,
    pub(crate) resized: Vec<LayoutBoxId>,
    pub(crate) out: Option<Output>,
    /// The engine's input as of the last layout, kept so the next one rebuilds only what
    /// changed. `None` until a layout, and after the root changes.
    pub(crate) input: Option<LayoutInputNode>,
}

impl LayoutTree {
    /// The initial containing block: the document's scrollport and the owner of what the
    /// root paints into. It has no box; scroll queries take it.
    pub const VIEWPORT: LayoutBoxId = LayoutBoxId { slot: 0, gen: 0 };
    /// Reserved for the page box of paged media.
    pub const PAGE: LayoutBoxId = LayoutBoxId { slot: 1, gen: 0 };

    pub fn new(viewport: Size) -> Self {
        Self {
            arena: Arena::new(2), keys: Vec::new(), root: NONE, viewport, viewport_scroll: Point::ZERO, font_gen: 0,
            full: true, queue: Vec::new(), observed: Vec::new(), scrolled: Vec::new(), damage: Vec::new(),
            resized: Vec::new(), out: None, input: None,
        }
    }

    // ---- reading ----

    pub fn root(&self) -> Option<LayoutBoxId> {
        self.arena.id_at(self.root)
    }

    pub fn get(&self, id: LayoutBoxId) -> Option<&LayoutBox> {
        self.arena.get(id)
    }

    pub fn contains(&self, id: LayoutBoxId) -> bool {
        self.arena.get(id).is_some()
    }

    /// The live box of a document node.
    pub fn box_of(&self, key: DomNodeKey) -> Option<LayoutBoxId> {
        self.arena.id_at(*self.keys.get(key.0 as usize)?)
    }

    pub fn parent(&self, id: LayoutBoxId) -> Option<LayoutBoxId> {
        let b = self.arena.get(id)?;
        if b.kind.is_generated_by_layout() { return None }
        self.arena.id_at(b.parent)
    }

    /// Children in document order. Layout's anonymous boxes are not among them.
    pub fn children(&self, id: LayoutBoxId) -> impl Iterator<Item = LayoutBoxId> + '_ {
        let first = self.arena.get(id).map_or(NONE, |b| b.first_child);
        std::iter::successors(self.arena.id_at(first), move |c| self.arena.id_at(self.arena.at(c.slot)?.next))
    }

    /// The `::before` or `::after` box of an element.
    pub fn pseudo_of(&self, owner: LayoutBoxId, after: bool) -> Option<LayoutBoxId> {
        let kind = if after { BoxKind::After } else { BoxKind::Before };
        self.children(owner).find(|c| self.arena.get(*c).is_some_and(|b| b.kind == kind))
    }

    /// Whether a layout would do anything.
    pub fn needs_layout(&self) -> bool {
        self.full || self.out.is_none() || self.queue.iter().any(|&s| self.arena.at(s).is_some_and(|b| b.dirty & dirty::QUEUED != 0))
    }

    pub fn viewport(&self) -> Size {
        self.viewport
    }

    pub fn memory(&self) -> LayoutTreeMemory {
        LayoutTreeMemory {
            live_boxes: self.arena.live(),
            pages_held: self.arena.pages_held(),
            slot_bytes: self.arena.bytes(),
            key_index_bytes: self.keys.capacity() * std::mem::size_of::<u32>(),
            output_fragments: self.out.as_ref().map_or(0, |o| o.tree.nodes.len()),
            input_nodes: self.input.as_ref().map_or(0, count_nodes),
        }
    }

    // ---- structure ----

    /// Sets the root box, removing any previous tree.
    pub fn set_root(&mut self, new: NewBox) -> Result<LayoutBoxId, TreeError> {
        if new.kind == BoxKind::Text { return Err(TreeError::NotAContainer) }
        if let Some(key) = new.dom {
            if key.0 >= GENERATED_ID_BASE { return Err(TreeError::KeyOutOfRange) }
            // The key may stay in use only inside the tree this call removes.
            if let Some(owner) = self.box_of(key) {
                let mut up = owner.slot;
                while self.arena.at(up).is_some_and(|b| b.parent != NONE) {
                    up = self.arena.at(up).map_or(NONE, |b| b.parent);
                }
                if up != self.root { return Err(TreeError::KeyInUse) }
            }
        }
        if let Some(old) = self.root() {
            self.remove(old)?;
        }
        let id = self.alloc(new)?;
        self.root = id.slot;
        self.full = true;
        self.input = None;
        Ok(id)
    }

    /// Adds a box under `parent`, before `before` or last.
    pub fn insert(&mut self, parent: LayoutBoxId, before: Option<LayoutBoxId>, new: NewBox) -> Result<LayoutBoxId, TreeError> {
        let p = self.arena.get(parent).ok_or(TreeError::Stale)?;
        if p.kind == BoxKind::Text { return Err(TreeError::NotAContainer) }
        if p.kind.is_generated_by_layout() { return Err(TreeError::Generated) }
        if let Some(b) = before {
            if self.arena.get(b).ok_or(TreeError::Stale)?.parent != parent.slot { return Err(TreeError::NotAChild) }
        }
        self.check_key(new.dom)?;
        let id = self.alloc(new)?;
        self.link(id.slot, parent.slot, before.map_or(NONE, |b| b.slot));
        self.mark(parent.slot, dirty::STRUCTURE);
        Ok(id)
    }

    /// Removes a box and its subtree. Returns how many boxes went.
    pub fn remove(&mut self, id: LayoutBoxId) -> Result<usize, TreeError> {
        let b = self.arena.get(id).ok_or(TreeError::Stale)?;
        if b.kind.is_generated_by_layout() { return Err(TreeError::Generated) }
        let parent = b.parent;
        if parent != NONE {
            self.unlink(id.slot);
            self.mark(parent, dirty::STRUCTURE);
        } else if self.root == id.slot {
            self.root = NONE;
            self.full = true;
            self.input = None;
        }
        let mut covered: Option<Rect> = None;
        let mut count = 0;
        let mut stack = vec![id.slot];
        while let Some(slot) = stack.pop() {
            let Some(b) = self.arena.at(slot) else { continue };
            let mut child = b.first_child;
            while child != NONE {
                stack.push(child);
                child = self.arena.at(child).map_or(NONE, |c| c.next);
            }
            if let Some(rare) = b.rare() {
                stack.extend_from_slice(&rare.anonymous);
            }
            if let Some(rect) = self.fragment_rect_of(slot) {
                covered = Some(covered.map_or(rect, |c| union(c, rect)));
            }
            let dom = b.dom;
            let gen = b.gen;
            if dom != NONE && self.keys.get(dom as usize) == Some(&slot) {
                self.keys[dom as usize] = NONE;
            }
            self.arena.free(LayoutBoxId { slot, gen });
            count += 1;
        }
        if covered.is_some() {
            self.damage.push(BoxDamage { id, kind: DamageKind::Removed, old: covered, new: None });
        }
        self.shrink_keys();
        Ok(count)
    }

    /// Moves a box (with its subtree) under `parent`, before `before` or last.
    pub fn reparent(&mut self, id: LayoutBoxId, parent: LayoutBoxId, before: Option<LayoutBoxId>) -> Result<(), TreeError> {
        let b = self.arena.get(id).ok_or(TreeError::Stale)?;
        if b.kind.is_generated_by_layout() { return Err(TreeError::Generated) }
        let old_parent = b.parent;
        if old_parent == NONE { return Err(TreeError::IsRoot) }
        let p = self.arena.get(parent).ok_or(TreeError::Stale)?;
        if p.kind == BoxKind::Text { return Err(TreeError::NotAContainer) }
        if p.kind.is_generated_by_layout() { return Err(TreeError::Generated) }
        if let Some(b) = before {
            if b == id || self.arena.get(b).ok_or(TreeError::Stale)?.parent != parent.slot { return Err(TreeError::NotAChild) }
        }
        let mut up = parent.slot;
        while up != NONE {
            if up == id.slot { return Err(TreeError::Cycle) }
            up = self.arena.at(up).map_or(NONE, |b| b.parent);
        }
        self.unlink(id.slot);
        self.link(id.slot, parent.slot, before.map_or(NONE, |b| b.slot));
        self.mark(old_parent, dirty::STRUCTURE);
        self.mark(parent.slot, dirty::STRUCTURE);
        self.mark(id.slot, dirty::SELF_LAYOUT);
        Ok(())
    }

    // ---- inputs ----

    /// Replaces a box's style and marks what the difference reruns. Inherited changes reach
    /// descendants only through their own `set_style` calls.
    pub fn set_style(&mut self, id: LayoutBoxId, style: Arc<ComputedStyle>) -> Result<StyleDiff, TreeError> {
        let b = self.editable(id)?;
        let Some(old) = b.style.as_ref() else { return Err(TreeError::NotAContainer) };
        let diff = StyleDiff::between(Some(old), &style);
        let parent = b.parent;
        b.style = Some(style);
        match diff {
            StyleDiff::None => {}
            StyleDiff::CompositorOnly | StyleDiff::PaintOnly => self.mark(id.slot, dirty::PAINT),
            StyleDiff::LayoutSelf => self.mark(id.slot, dirty::SELF_LAYOUT | dirty::INTRINSIC),
            StyleDiff::BoxRebuild => {
                self.mark(id.slot, dirty::SELF_LAYOUT | dirty::INTRINSIC | dirty::STRUCTURE);
                if parent != NONE {
                    self.mark(parent, dirty::STRUCTURE);
                } else {
                    self.full = true;
                }
            }
        }
        Ok(diff)
    }

    pub fn set_text(&mut self, id: LayoutBoxId, text: impl Into<Arc<str>>) -> Result<(), TreeError> {
        let b = self.editable(id)?;
        if b.kind != BoxKind::Text { return Err(TreeError::NotAContainer) }
        let text = text.into();
        if b.label.as_deref() == Some(&*text) { return Ok(()) }
        b.label = Some(text);
        self.mark(id.slot, dirty::SELF_LAYOUT | dirty::INTRINSIC);
        Ok(())
    }

    /// Replaced content, such as a decoded image's natural size.
    pub fn set_replaced(&mut self, id: LayoutBoxId, replaced: Option<ReplacedInput>) -> Result<(), TreeError> {
        let b = self.editable(id)?;
        if b.rare().and_then(|r| r.replaced.as_ref()) == replaced.as_ref() { return Ok(()) }
        b.edit_rare(|r| r.replaced = replaced);
        self.mark(id.slot, dirty::SELF_LAYOUT | dirty::INTRINSIC);
        Ok(())
    }

    /// A list item's marker, with text the caller resolved from its counters.
    pub fn set_marker(&mut self, id: LayoutBoxId, marker: Option<MarkerInput>) -> Result<(), TreeError> {
        let b = self.editable(id)?;
        if b.rare().and_then(|r| r.marker.as_ref()) == marker.as_ref() { return Ok(()) }
        b.edit_rare(|r| r.marker = marker);
        self.mark(id.slot, dirty::SELF_LAYOUT | dirty::INTRINSIC);
        Ok(())
    }

    pub fn set_table_span(&mut self, id: LayoutBoxId, span: TableSpan) -> Result<(), TreeError> {
        let b = self.editable(id)?;
        if b.rare().map_or(TableSpan::ONE, |r| r.table_span) == span { return Ok(()) }
        b.edit_rare(|r| r.table_span = span);
        let parent = b.parent;
        self.mark(id.slot, dirty::SELF_LAYOUT | dirty::INTRINSIC);
        self.mark(parent, dirty::STRUCTURE);
        Ok(())
    }

    /// Something the box's geometry reads changed outside its style and content.
    pub fn mark_dirty_self(&mut self, id: LayoutBoxId) -> Result<(), TreeError> {
        self.editable(id)?;
        self.mark(id.slot, dirty::SELF_LAYOUT);
        Ok(())
    }

    /// The box's min-content or max-content contribution may have changed.
    pub fn mark_dirty_intrinsic(&mut self, id: LayoutBoxId) -> Result<(), TreeError> {
        self.editable(id)?;
        self.mark(id.slot, dirty::SELF_LAYOUT | dirty::INTRINSIC);
        Ok(())
    }

    /// Fonts or their metrics changed (a font loaded, a catalog generation moved). Every
    /// measurement may differ, so the next layout reuses nothing.
    pub fn mark_font_gen_changed(&mut self, font_gen: u64) {
        if font_gen != self.font_gen {
            self.font_gen = font_gen;
            self.full = true;
        }
    }

    pub fn set_viewport(&mut self, viewport: Size) {
        if viewport.width.to_bits() != self.viewport.width.to_bits() || viewport.height.to_bits() != self.viewport.height.to_bits() {
            self.viewport = viewport;
            self.full = true;
        }
    }

    /// Whether a resize observer watches the box. A watched box is reported by
    /// [`take_resized`](Self::take_resized) after the first layout that sees it, and after
    /// every layout that changes its border-box or content-box size or hides it.
    pub fn set_observe_resize(&mut self, id: LayoutBoxId, on: bool) -> Result<(), TreeError> {
        let b = self.arena.get_mut(id).ok_or(TreeError::Stale)?;
        if on {
            b.flags |= flag::OBSERVED;
            if b.flags & flag::OBSERVED_LISTED == 0 {
                b.flags |= flag::OBSERVED_LISTED;
                self.observed.push(id.slot);
            }
        } else {
            b.flags &= !flag::OBSERVED;
            if b.rare().is_some_and(|r| r.observed.is_some()) {
                b.edit_rare(|r| r.observed = None);
            }
        }
        Ok(())
    }

    // ---- results ----

    /// Damage since the last [`take_damage`](Self::take_damage), in the order it happened.
    pub fn damage_boxes(&self) -> &[BoxDamage] {
        &self.damage
    }

    pub fn take_damage(&mut self) -> Vec<BoxDamage> {
        std::mem::take(&mut self.damage)
    }

    /// Observed boxes whose sizes changed since the last call.
    pub fn take_resized(&mut self) -> Vec<LayoutBoxId> {
        std::mem::take(&mut self.resized)
    }

    // ---- internals ----

    fn editable(&mut self, id: LayoutBoxId) -> Result<&mut LayoutBox, TreeError> {
        let b = self.arena.get_mut(id).ok_or(TreeError::Stale)?;
        if b.kind.is_generated_by_layout() { return Err(TreeError::Generated) }
        Ok(b)
    }

    fn check_key(&self, dom: Option<DomNodeKey>) -> Result<(), TreeError> {
        let Some(key) = dom else { return Ok(()) };
        if key.0 >= GENERATED_ID_BASE { return Err(TreeError::KeyOutOfRange) }
        if self.box_of(key).is_some() { return Err(TreeError::KeyInUse) }
        Ok(())
    }

    fn alloc(&mut self, new: NewBox) -> Result<LayoutBoxId, TreeError> {
        let NewBox { kind, dom, label, style, rare } = new;
        let dom = dom.map_or(NONE, |k| k.0);
        let id = self.arena.alloc(|gen| {
            let mut b = LayoutBox::new(gen, kind, dom, label, style);
            if !rare.is_empty() { b.rare = Some(Box::new(rare)) }
            b
        }).ok_or(TreeError::Full)?;
        debug_assert!(id.slot < MAX_SLOTS);
        if dom != NONE {
            let at = dom as usize;
            if self.keys.len() <= at { self.keys.resize(at + 1, NONE) }
            self.keys[at] = id.slot;
        }
        self.mark(id.slot, dirty::SELF_LAYOUT | dirty::INTRINSIC | dirty::STRUCTURE);
        Ok(id)
    }

    /// Drops trailing unused key entries and gives back spare capacity.
    fn shrink_keys(&mut self) {
        while self.keys.last().is_some_and(|&s| s == NONE || self.arena.at(s).is_none()) {
            self.keys.pop();
        }
        if self.keys.capacity() > 2 * self.keys.len() + 64 {
            self.keys.shrink_to_fit();
        }
    }

    /// Sets `bits` on a box, queues it, and marks its ancestors.
    pub(crate) fn mark(&mut self, slot: u32, bits: u8) {
        let Some(b) = self.arena.at_mut(slot) else { return };
        b.dirty |= bits;
        if b.dirty & dirty::QUEUED == 0 {
            b.dirty |= dirty::QUEUED;
            self.queue.push(slot);
        }
        let mut up = b.parent;
        while let Some(a) = self.arena.at_mut(up) {
            if a.dirty & dirty::DESCENDANT != 0 { break }
            a.dirty |= dirty::DESCENDANT;
            up = a.parent;
        }
    }

    /// Takes the queue for a layout: the slots still live and queued, each once, unmarked.
    pub(crate) fn drain_queue(&mut self) -> Vec<u32> {
        let mut live = Vec::with_capacity(self.queue.len());
        for slot in std::mem::take(&mut self.queue) {
            let Some(b) = self.arena.at_mut(slot) else { continue };
            if b.dirty & dirty::QUEUED == 0 { continue }
            b.dirty &= !(dirty::OWN | dirty::QUEUED | dirty::DESCENDANT);
            live.push(slot);
            let mut up = b.parent;
            while let Some(a) = self.arena.at_mut(up) {
                if a.dirty & dirty::DESCENDANT == 0 { break }
                a.dirty &= !dirty::DESCENDANT;
                up = a.parent;
            }
        }
        self.full = false;
        live
    }

    pub(crate) fn take_full(&self) -> bool {
        self.full
    }

    fn link(&mut self, slot: u32, parent: u32, before: u32) {
        let first = self.arena.at(parent).expect("live parent").first_child;
        let (prev, next) = if first == NONE {
            (slot, NONE)
        } else if before == NONE {
            (self.arena.at(first).expect("live child").prev, NONE)
        } else {
            (if before == first { self.arena.at(first).expect("live child").prev } else { self.arena.at(before).expect("live child").prev }, before)
        };
        {
            let b = self.arena.at_mut(slot).expect("live box");
            b.parent = parent;
            b.prev = prev;
            b.next = next;
        }
        if first == NONE {
            self.arena.at_mut(parent).expect("live parent").first_child = slot;
            return;
        }
        if before == first {
            self.arena.at_mut(first).expect("live child").prev = slot;
            self.arena.at_mut(parent).expect("live parent").first_child = slot;
            return;
        }
        // `prev` is a real sibling here: the old last child, or the one before `before`.
        self.arena.at_mut(prev).expect("live sibling").next = slot;
        if before == NONE {
            self.arena.at_mut(first).expect("live child").prev = slot;
        } else {
            self.arena.at_mut(before).expect("live child").prev = slot;
        }
    }

    fn unlink(&mut self, slot: u32) {
        let (parent, prev, next) = {
            let b = self.arena.at(slot).expect("live box");
            (b.parent, b.prev, b.next)
        };
        let first = self.arena.at(parent).expect("live parent").first_child;
        if slot == first {
            if next != NONE {
                self.arena.at_mut(next).expect("live sibling").prev = prev;
            }
            self.arena.at_mut(parent).expect("live parent").first_child = next;
        } else {
            self.arena.at_mut(prev).expect("live sibling").next = next;
            let after = if next == NONE { first } else { next };
            self.arena.at_mut(after).expect("live sibling").prev = prev;
        }
        let b = self.arena.at_mut(slot).expect("live box");
        b.parent = NONE;
        b.prev = NONE;
        b.next = NONE;
    }
}

fn count_nodes(root: &LayoutInputNode) -> usize {
    let mut count = 0;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        count += 1;
        if let LayoutInputNode::Element { children, .. } = node { stack.extend(children) }
    }
    count
}

pub(crate) fn union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}
