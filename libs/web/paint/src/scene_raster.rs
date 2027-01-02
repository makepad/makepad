#![forbid(unsafe_code)]
//! Draws a [`Scene`](makepad_web_types::Scene) with the software rasterizer. The scene is
//! laid back out as one display list, each property node opened where the blocks under it
//! start, and that list is drawn as any other: a scene emitted whole and one patched together
//! from deltas meet the full painter's list in the same pixels.
//!
//! Cost: one pass over the blocks that are drawn.

use makepad_web_types::{
    BlendMode, DisplayItem, DisplayList, FontTableId, InternedFontId, PaintBlock, PropertyRef, PropertyTree, ScrollId, Size, Transform3DData,
    TransformOp,
};
use std::cell::Cell;
use std::sync::Arc;

use crate::scene_emit::UNBOUNDED_INK;
use crate::scene_spatial::{LiveTransform, SceneSpatial};
use crate::shaper_catalog::ShaperCatalog;
use crate::software::{rasterize_display_list, RgbaFramebuffer, SoftwareResources};

/// One property node open around a block's items, in the order the painter nests them.
#[derive(Clone, Copy, PartialEq)]
enum Entry {
    Transform(u32),
    /// The space of transform `to` (`None` is the placement's), entered from under `from`,
    /// which is not above it: a box fixed to the viewport inside scrolled content.
    Jump { from: Option<u32>, to: Option<u32> },
    Clip(u32),
    Effect(u32),
}

type Affine = [f32; 6];
const IDENTITY: Affine = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// `p` after `q`.
fn then(p: Affine, q: Affine) -> Affine {
    [
        p[0] * q[0] + p[2] * q[1], p[1] * q[0] + p[3] * q[1],
        p[0] * q[2] + p[2] * q[3], p[1] * q[2] + p[3] * q[3],
        p[0] * q[4] + p[2] * q[5] + p[4], p[1] * q[4] + p[3] * q[5] + p[5],
    ]
}

fn inverse(m: Affine) -> Option<Affine> {
    // A translation undoes exactly: scrolls and fixed boxes land on the painter's numbers.
    if m[..4] == IDENTITY[..4] { return Some([1.0, 0.0, 0.0, 1.0, -m[4], -m[5]]); }
    let det = m[0] * m[3] - m[1] * m[2];
    if !det.is_finite() || det.abs() <= 1e-12 { return None; }
    Some([
        m[3] / det, -m[1] / det, -m[2] / det, m[0] / det,
        (m[2] * m[5] - m[3] * m[4]) / det, (m[1] * m[4] - m[0] * m[5]) / det,
    ])
}

/// The space of transform `at` to the placement's; `None` through a projective node.
fn to_root(spatial: &SceneSpatial<'_>, tree: &PropertyTree, mut at: Option<u32>) -> Option<Affine> {
    let mut m = IDENTITY;
    while let Some(node) = at {
        let local = match spatial.live_transform(node as usize) {
            LiveTransform::Scroll { offset, .. } => [1.0, 0.0, 0.0, 1.0, -offset.x, -offset.y],
            LiveTransform::Affine(m) => m,
            LiveTransform::Projective(_) => return None,
        };
        m = then(local, m);
        at = tree.transforms.get(node as usize)?.parent.map(|p| p.0);
    }
    Some(m)
}

/// The transform of the placement's own scroll.
fn root_scroll(tree: &PropertyTree) -> Option<u32> {
    let scrolls_root = |op: &TransformOp| matches!(op, TransformOp::Scroll(scroll)
        if tree.scrolls.get(scroll.0 as usize).is_some_and(|node| node.key.scroll_node == 0));
    tree.transforms.iter().position(|node| node.parent.is_none() && scrolls_root(&node.op)).map(|at| at as u32)
}

/// Opens the transforms from `cur` down to `to`, or jumps there when `cur` is not above it.
/// A chain that hangs off the placement beside its `root` scroll is a box fixed to the
/// viewport: the painter draws it inside that scroll, undone, and so does this.
fn enter(tree: &PropertyTree, root: Option<u32>, out: &mut Vec<Entry>, cur: &mut Option<u32>, to: Option<u32>) {
    let (start, mut at) = (out.len(), to);
    while at != *cur {
        let Some(node) = at else { break };
        out.push(Entry::Transform(node));
        at = tree.transforms.get(node as usize).and_then(|n| n.parent).map(|p| p.0);
    }
    if at != *cur {
        out.truncate(start);
        out.push(Entry::Jump { from: *cur, to });
    } else if let (Some(root), Some(&Entry::Transform(top))) = (root, out[start..].last()) {
        if cur.is_none() && top != root {
            out.pop();
            out.extend([Entry::Jump { from: Some(root), to: Some(top) }, Entry::Transform(root)]);
        }
    }
    out[start..].reverse();
    *cur = to;
}

#[derive(Default)]
struct Path {
    entries: Vec<Entry>,
    clips: Vec<u32>,
    effects: Vec<u32>,
}

/// The nodes open around content under `property`, outermost first. A clip opens before the
/// groups composited under it, and each node opens inside its own transform.
fn path(spatial: &SceneSpatial<'_>, tree: &PropertyTree, root: Option<u32>, property: PropertyRef, path: &mut Path) {
    let props = spatial.index().properties();
    let Path { entries: out, clips, effects } = path;
    out.clear();
    let chain = |chain: &mut Vec<u32>, mut at: Option<u32>, parent: &dyn Fn(u32) -> Option<u32>| {
        chain.clear();
        while let Some(node) = at {
            chain.push(node);
            at = parent(node);
        }
        chain.reverse();
    };
    chain(clips, property.clip.and_then(|key| props.clip(key)).map(|c| c.0),
        &|at| tree.clips.get(at as usize)?.parent.map(|p| p.0));
    chain(effects, property.effect.and_then(|key| props.effect(key)).map(|e| e.0),
        &|at| tree.effects.get(at as usize)?.parent.map(|p| p.0));
    let (mut cur, mut opened) = (None, 0);
    let mut open_clips = |out: &mut Vec<Entry>, cur: &mut Option<u32>, upto: usize| {
        for &clip in clips.get(opened..upto).unwrap_or(&[]) {
            enter(tree, root, out, cur, tree.clips.get(clip as usize).and_then(|n| n.transform).map(|t| t.0));
            out.push(Entry::Clip(clip));
        }
        opened = opened.max(upto);
    };
    for &effect in effects.iter() {
        let Some(node) = tree.effects.get(effect as usize) else { continue };
        let under = node.clip.and_then(|c| clips.iter().position(|&clip| clip == c.0)).map_or(0, |at| at + 1);
        open_clips(out, &mut cur, under);
        enter(tree, root, out, &mut cur, node.transform.map(|t| t.0));
        out.push(Entry::Effect(effect));
    }
    open_clips(out, &mut cur, clips.len());
    enter(tree, root, out, &mut cur, property.transform.and_then(|key| props.transform(key)).map(|t| t.0));
}

/// Pushes what opens `entry` and stacks what closes it, innermost last.
fn open(spatial: &SceneSpatial<'_>, tree: &PropertyTree, entry: Entry, items: &mut Vec<DisplayItem>, closers: &mut Vec<DisplayItem>) {
    match entry {
        Entry::Transform(at) => match spatial.live_transform(at as usize) {
            LiveTransform::Scroll { key, offset } => {
                items.push(DisplayItem::PushScroll { id: ScrollId(u64::from(key.scroll_node)), offset });
                closers.push(DisplayItem::PopScroll);
            }
            LiveTransform::Affine(m) => {
                items.push(DisplayItem::PushTransform(m));
                closers.push(DisplayItem::PopTransform);
            }
            LiveTransform::Projective(matrix) => {
                let backface_hidden = tree.transforms.get(at as usize).is_some_and(|n| n.backface_hidden);
                items.push(Transform3DData { matrix, backface_hidden }.into());
                closers.push(DisplayItem::PopTransform3D);
            }
        },
        Entry::Jump { from, to } => {
            // Through a projective node the jump has no affine form and draws in place.
            let m = to_root(spatial, tree, from).and_then(inverse).zip(to_root(spatial, tree, to)).map_or(IDENTITY, |(back, to)| then(back, to));
            items.push(DisplayItem::PushTransform(m));
            closers.push(DisplayItem::PopTransform);
        }
        Entry::Clip(at) => {
            let Some(clip) = spatial.clip(at as usize) else { return };
            items.push(DisplayItem::PushClip { rect: clip.rect, radii: clip.radii });
            closers.push(DisplayItem::PopClip);
        }
        Entry::Effect(at) => {
            let Some(node) = tree.effects.get(at as usize) else { return };
            let (value, opacity) = (&node.value, spatial.opacity(at as usize));
            // One layer for a group that neither fades nor filters; the fade or the filter
            // is the layer otherwise, and a blend takes a group of its own.
            if value.blend != BlendMode::Normal || (opacity >= 1.0 && value.filters.is_empty()) {
                items.push(DisplayItem::PushGroup { blend: value.blend, isolate: value.isolate });
                closers.push(DisplayItem::PopGroup);
            }
            if opacity < 1.0 {
                items.push(DisplayItem::PushOpacity(opacity));
                closers.push(DisplayItem::PopOpacity);
            }
            if !value.filters.is_empty() {
                items.push(DisplayItem::push_filter(UNBOUNDED_INK, value.filters.clone()));
                closers.push(DisplayItem::PopFilter);
            }
        }
    }
}

/// The scene at `spatial`'s live values as one display list. `show` picks the blocks to
/// draw (see [`SceneSpatial::visible_blocks`]); `None` draws them all.
pub fn flatten_scene(spatial: &SceneSpatial<'_>, fonts: &ShaperCatalog, show: Option<&[bool]>) -> DisplayList {
    let blocks = (0..spatial.scene().blocks.len()).filter(|&at| show.and_then(|s| s.get(at)).copied().unwrap_or(true));
    flatten_scene_with_blocks(spatial, fonts, blocks, |_, _| {})
}

#[derive(Default)]
struct BlockFonts {
    ids: Vec<FontTableId>,
    resolved: std::collections::HashMap<InternedFontId, FontTableId>,
}

impl BlockFonts {
    fn resolve(&mut self, list: &mut DisplayList, block: &PaintBlock, fonts: &ShaperCatalog) {
        self.ids.clear();
        self.ids.extend(block.fonts.iter().map(|&id| *self.resolved.entry(id)
            .or_insert_with(|| list.intern_font(&fonts.interned_font(id).unwrap_or_default()))));
    }

    fn rebase(&self, item: &mut DisplayItem, base: u32) {
        if let DisplayItem::TextRun { span, font_id, .. } = item {
            span.start += base;
            *font_id = self.ids.get(font_id.0 as usize).copied().unwrap_or(FontTableId(u32::MAX));
        }
    }

    fn append(&mut self, list: &mut DisplayList, block: &PaintBlock, fonts: &ShaperCatalog) {
        self.resolve(list, block, fonts);
        let base = list.text_arena.len() as u32;
        list.text_arena.push_str(&block.text);
        list.items.extend(block.items.iter().cloned().map(|mut item| {
            self.rebase(&mut item, base);
            item
        }));
    }
}

/// Draw the given indices in paint order (see [`SceneSpatial::visible_block_indices`]).
/// Report each drawn block's scene index and range of items in the resulting list,
/// excluding the surrounding property pushes and pops.
pub fn flatten_scene_with_blocks(
    spatial: &SceneSpatial<'_>, fonts: &ShaperCatalog, show: impl IntoIterator<Item = usize>,
    mut on_block: impl FnMut(usize, std::ops::Range<usize>),
) -> DisplayList {
    let scene = spatial.scene();
    let mut list = DisplayList::new(scene.viewport, content_size(spatial), scene.background);
    list.scrollbars = scene.scrollbars;
    let mut table = BlockFonts::default();
    walk(spatial, show, |wrappers, next| {
        list.items.append(wrappers);
        let Some((at, block)) = next else { return true };
        let start = list.items.len();
        table.append(&mut list, block, fonts);
        on_block(at, start..list.items.len());
        true
    });
    list
}

fn content_size(spatial: &SceneSpatial<'_>) -> Size {
    let scene = spatial.scene();
    let port = scene.scrollbars.port(scene.viewport);
    scene.property_tree.scrolls.iter().find(|node| node.key.scroll_node == 0).map_or(port, |root| {
        let s = root.wheel_range();
        Size::new(port.width + s.max.x - s.min.x, port.height + s.max.y - s.min.y)
    })
}

/// How a visible scene changed since the preceding frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SceneRefresh {
    /// Only the specified PushOpacity values changed. An empty set
    /// means the visible list is unchanged.
    Opacity,
    /// Other scopes, the viewport, or some ink changed in place.
    Updated,
    /// Replace the list. Its items may already be partly updated.
    Rebuild,
}

/// Update only the property scopes of a list produced by [`flatten_scene_with_blocks`].
/// `ranges` holds (start item, scene index) for every visible block, even empty ones.
/// On a mismatch the caller must replace the list, which may be partly updated.
pub fn refresh_scene_properties(
    spatial: &SceneSpatial<'_>, show: impl IntoIterator<Item = usize>, previous: &[Arc<PaintBlock>], ranges: &[(usize, usize)], list: &mut DisplayList,
    opacity: &mut Vec<usize>,
) -> SceneRefresh {
    let scene = spatial.scene();
    let header = (scene.viewport, content_size(spatial), scene.background, scene.scrollbars);
    let mut fade = (list.viewport, list.content_size, list.background, list.scrollbars) == header;
    opacity.clear();
    let mut ranges = ranges.iter();
    let mut cursor = 0;
    let updated = walk(spatial, show, |wrappers, next| {
        let (start, end) = match next {
            Some((at, block)) => {
                let Some(&(start, old)) = ranges.next() else { return false };
                if old != at || !previous.get(old).is_some_and(|b| Arc::ptr_eq(b, block)) { return false; }
                let Some(end) = start.checked_add(block.items.len()) else { return false };
                (start, end)
            }
            None => (list.items.len(), list.items.len()),
        };
        let Some(slots) = list.items.get_mut(cursor..start) else { return false };
        if slots.len() != wrappers.len() { return false; }
        for (i, (slot, item)) in slots.iter_mut().zip(wrappers.drain(..)).enumerate() {
            if fade && *slot != item {
                if matches!((&*slot, &item), (DisplayItem::PushOpacity(_), DisplayItem::PushOpacity(_))) {
                    opacity.push(cursor + i);
                } else {
                    fade = false;
                }
            }
            *slot = item;
        }
        cursor = end;
        true
    });
    if !updated || ranges.next().is_some() { return SceneRefresh::Rebuild; }
    (list.viewport, list.content_size, list.background, list.scrollbars) = header;
    if fade { SceneRefresh::Opacity } else { SceneRefresh::Updated }
}

/// Scroll a culled list in place. Keep the largest uninterrupted run of
/// visible ink and characters. Splice its two edges and rebase text runs
/// into the new tables, even when a fixed header or footer stays visible.
/// On [`SceneRefresh::Opacity`], `opacity` contains all changed item indices.
pub fn refresh_scene_visibility(
    spatial: &SceneSpatial<'_>, fonts: &ShaperCatalog, show: &[usize], previous: &[Arc<PaintBlock>],
    ranges: &mut Vec<(usize, usize)>, list: &mut DisplayList, opacity: &mut Vec<usize>,
) -> SceneRefresh {
    let result = refresh_scene_properties(spatial, show.iter().copied(), previous, ranges, list, opacity);
    if result != SceneRefresh::Rebuild { return result; }
    if splice_edges(spatial, fonts, show, previous, ranges, list) { SceneRefresh::Updated } else { SceneRefresh::Rebuild }
}

fn splice_edges(
    spatial: &SceneSpatial<'_>, fonts: &ShaperCatalog, show: &[usize], previous: &[Arc<PaintBlock>],
    ranges: &mut Vec<(usize, usize)>, list: &mut DisplayList,
) -> bool {
    let scene = spatial.scene();
    if previous.len() != scene.blocks.len() { return false; }
    // Both sets are in paint order. A block that left, arrived between
    // two retained blocks, or changed allocation breaks the current run.
    // Choose by bytes so an unchanged large paragraph keeps its storage.
    let (mut text, mut from, mut first_byte, mut bytes, mut most) = (0, 0, 0, 0, 0);
    let mut overlap = None;
    let mut incoming = show.iter().copied().peekable();
    for (i, &(_, at)) in ranges.iter().enumerate() {
        let Some(block) = previous.get(at) else { return false };
        let end = text + block.text.len();
        if i != 0 && at <= ranges[i - 1].1 { return false; }
        while incoming.next_if(|&new| new < at).is_some() {
            (from, first_byte, bytes) = (i, text, 0);
        }
        if incoming.next_if_eq(&at).is_some() && Arc::ptr_eq(block, &scene.blocks[at]) {
            bytes += std::mem::size_of_val(&block.items[..]) + block.text.len();
            if bytes > most {
                most = bytes;
                overlap = Some((from, i, first_byte, end));
            }
        } else {
            (from, first_byte, bytes) = (i + 1, end, 0);
        }
        text = end;
    }
    let Some((lo, hi, text_head, text_end)) = overlap else { return false };
    let ((head, first), (tail, last)) = (ranges[lo], ranges[hi]);
    let Some(end) = tail.checked_add(previous[last].items.len()) else { return false };
    if end <= head || end > list.items.len() { return false; }
    if !list.text_arena.is_char_boundary(text_head) || !list.text_arena.is_char_boundary(text_end) { return false; }
    list.items.truncate(end);
    list.text_arena.truncate(text_end);
    let mut scratch = SPLICE.take();
    let SpliceScratch { prefix, table, ranges: new_ranges } = &mut scratch;
    let (mut new_head, mut cursor, mut text_at, mut old) = (0, 0, 0, lo);
    let updated = walk(spatial, show.iter().copied(), |wrappers, next| {
        let Some((at, block)) = next else {
            list.items.append(wrappers);
            return true;
        };
        if at < first || at > last {
            let into = if at < first { &mut *prefix } else { &mut *list };
            into.items.append(wrappers);
            new_ranges.push((into.items.len(), at));
            table.append(into, block, fonts);
            return true;
        }
        let Some(&(start, old_at)) = ranges.get(old) else { return false };
        if old_at != at || start < head || !Arc::ptr_eq(&previous[at], block) { return false; }
        old += 1;
        if at == first {
            prefix.items.append(wrappers);
            new_head = prefix.items.len();
            cursor = new_head;
            text_at = prefix.text_arena.len();
            list.items.splice(..head, prefix.items.drain(..));
            list.text_arena.replace_range(..text_head, &prefix.text_arena);
            std::mem::swap(&mut list.fonts, &mut prefix.fonts);
        } else {
            let Some(start) = new_head.checked_add(start - head) else { return false };
            let Some(slots) = list.items.get_mut(cursor..start) else { return false };
            if slots.len() != wrappers.len() { return false; }
            for (slot, item) in slots.iter_mut().zip(wrappers.drain(..)) { *slot = item; }
            cursor = start;
        }
        new_ranges.push((cursor, at));
        if !block.fonts.is_empty() || !block.text.is_empty() {
            table.resolve(list, block, fonts);
            let Some(items) = list.items.get_mut(cursor..cursor + block.items.len()) else { return false };
            for (item, source) in items.iter_mut().zip(&block.items) {
                if let DisplayItem::TextRun { span: local, font_id: id, .. } = source {
                    let DisplayItem::TextRun { span, font_id, .. } = item else { return false };
                    (*span, *font_id) = (*local, *id);
                    table.rebase(item, text_at as u32);
                }
            }
        }
        cursor += block.items.len();
        text_at += block.text.len();
        true
    });
    let updated = updated && old == hi + 1;
    if updated { std::mem::swap(ranges, new_ranges); }
    scratch.clear();
    SPLICE.set(scratch);
    if !updated { return false; }
    (list.viewport, list.content_size, list.background, list.scrollbars) = (scene.viewport, content_size(spatial), scene.background, scene.scrollbars);
    true
}

/// What a splice at the list's edges gathers. Its storage is kept for the next: a scroll
/// splices every frame.
#[derive(Default)]
struct SpliceScratch {
    /// What goes ahead of the kept run: items, their fonts and characters.
    prefix: DisplayList,
    table: BlockFonts,
    ranges: Vec<(usize, usize)>,
}

impl SpliceScratch {
    fn clear(&mut self) {
        self.prefix.items.clear();
        self.prefix.fonts.clear();
        self.prefix.text_arena.clear();
        self.table.ids.clear();
        self.table.resolved.clear();
        self.ranges.clear();
    }
}

/// The scopes [`walk`] has open and what it is about to emit, kept from walk to walk.
#[derive(Default)]
struct WalkScratch {
    target: Path,
    opened: Vec<(Entry, usize)>,
    wrappers: Vec<DisplayItem>,
    closers: Vec<DisplayItem>,
}

thread_local! {
    static SPLICE: Cell<SpliceScratch> = Cell::default();
    static WALK: Cell<WalkScratch> = Cell::default();
}

/// Visit property boundaries and the blocks between them. The last visit
/// closes the scopes still open around the last visible block.
fn walk(spatial: &SceneSpatial<'_>, show: impl IntoIterator<Item = usize>,
    visit: impl FnMut(&mut Vec<DisplayItem>, Option<(usize, &Arc<PaintBlock>)>) -> bool) -> bool {
    let mut scratch = WALK.take();
    let done = walk_with(&mut scratch, spatial, show, visit);
    scratch.opened.clear();
    scratch.wrappers.clear();
    scratch.closers.clear();
    WALK.set(scratch);
    done
}

fn walk_with(scratch: &mut WalkScratch, spatial: &SceneSpatial<'_>, show: impl IntoIterator<Item = usize>,
    mut visit: impl FnMut(&mut Vec<DisplayItem>, Option<(usize, &Arc<PaintBlock>)>) -> bool) -> bool {
    let scene = spatial.scene();
    let tree = &*scene.property_tree;
    let root = root_scroll(tree);
    let WalkScratch { target, opened, wrappers, closers } = scratch;
    let mut current = None;
    // A blank window still needs the root offset for its scrollbars, input
    // and zoom.
    let root_scope = |wrappers: &mut Vec<DisplayItem>, closers: &mut Vec<DisplayItem>| {
        if let Some(at) = root {
            open(spatial, tree, Entry::Transform(at), wrappers, closers);
            wrappers.append(closers);
        }
    };
    for at in show {
        let Some(block) = scene.blocks.get(at) else { return false };
        if current != Some(block.property) {
            path(spatial, tree, root, block.property, target);
            if current.is_none() && root.is_some_and(|at| !target.entries.contains(&Entry::Transform(at))) {
                root_scope(wrappers, closers);
            }
            let keep = opened.iter().zip(&target.entries).take_while(|((entry, _), want)| entry == *want).count();
            if let Some(&(_, start)) = opened.get(keep) {
                wrappers.extend(closers.drain(start..).rev());
                opened.truncate(keep);
            }
            for &entry in &target.entries[keep..] {
                opened.push((entry, closers.len()));
                open(spatial, tree, entry, wrappers, closers);
            }
            current = Some(block.property);
        }
        if !visit(wrappers, Some((at, block))) { return false; }
    }
    if current.is_none() { root_scope(wrappers, closers); }
    wrappers.extend(closers.drain(..).rev());
    visit(wrappers, None)
}

/// The scene at `spatial`'s live values, drawn whole by the software rasterizer.
pub fn rasterize_scene(spatial: &SceneSpatial<'_>, fonts: &ShaperCatalog, resources: &SoftwareResources) -> RgbaFramebuffer {
    rasterize_display_list(&flatten_scene(spatial, fonts, None), resources)
}

#[cfg(test)]
mod scratch_tests {
    use super::*;

    #[test]
    fn splice_and_walk_storage_is_kept_and_starts_empty() {
        let mut scratch = SPLICE.take();
        scratch.prefix.items.extend([DisplayItem::PopClip, DisplayItem::PopScroll]);
        scratch.prefix.text_arena.push_str("text");
        scratch.prefix.intern_font(&Default::default());
        scratch.table.ids.push(FontTableId(0));
        scratch.ranges.push((0, 0));
        let (items, ranges) = (scratch.prefix.items.as_ptr(), scratch.ranges.as_ptr());
        scratch.clear();
        SPLICE.set(scratch);
        let mut again = SPLICE.take();
        assert_eq!(again.prefix, DisplayList::default());
        assert!(again.table.ids.is_empty() && again.table.resolved.is_empty() && again.ranges.is_empty());
        again.prefix.items.push(DisplayItem::PopClip);
        again.ranges.push((1, 1));
        assert_eq!((again.prefix.items.as_ptr(), again.ranges.as_ptr()), (items, ranges), "no new allocation");
    }
}
