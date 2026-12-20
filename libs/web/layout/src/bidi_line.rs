#![forbid(unsafe_code)]

//! Per-line UAX #9 visual reordering (L1/L2/L4), visual-order CSS Text 3 §8.2
//! `letter-spacing` boundary adjustments, and CSS Writing Modes 3 §2.2
//! inline-box fragment splitting for [`crate::ifc::Lines`].

use crate::bfc::{Ctx, EPS};
use crate::bidi::{apply_l1, reorder_by_levels, reverse_and_mirror_rtl, BidiClass, BidiData};
use crate::box_tree::InlineItem;
use crate::ifc::{Edge, Lines, Piece, PieceKind};
use crate::ifc_wrap::box_lca;
use crate::text_transform::ends_with_spacing_cluster;
use crate::inline_segs::{measure_range, shapes_cursively, SPLIT_TAB};
use crate::paintable::{AbsPending, FragItem, FragText, LineShaping, ShapingSource};
use crate::text_transform::trailing_letter_spacing;
use makepad_web_types::{Point, Rect};

/// Paragraph direction carried with the logical run order through late line clamping.
pub(crate) const PARA_RTL_BIT: u32 = 1 << 30;

/// CSS Writing Modes §2.2. A wrap can make two separate visual fragments
/// adjacent. Determine the fragment containing each character before wrapping.
pub(super) fn paragraph_fragments(segs: &crate::inline_segs::Segs, levels: &[u8], seg_levels: &[u8]) -> Vec<usize> {
    use crate::inline_segs::SegKind;
    if !segs.fonts.iter().any(|f| f.font.letter_spacing != 0.0) { return Vec::new(); }
    let mut ids = vec![0; levels.len()];
    let mut parents = vec![0];
    let mut owner = 0;
    let mut units = Vec::new();
    for (i, seg) in segs.segs.iter().enumerate() {
        match seg.kind {
            SegKind::Open => {
                parents.push(owner);
                owner = parents.len() - 1;
            }
            SegKind::Close => owner = parents[owner],
            SegKind::Word | SegKind::Space => {
                for (offset, _) in segs.buf[seg.start..seg.end].char_indices() {
                    let byte = seg.start + offset;
                    units.push((owner, Some(byte), levels[byte]));
                }
            }
            SegKind::Atomic => units.push((owner, None, seg_levels[i])),
            SegKind::Break => units.push((0, None, 0)),
            _ => {}
        }
    }
    let mut last_seen = vec![None; parents.len()];
    let mut fragment = vec![0; parents.len()];
    // Level-zero separators also keep RTL paragraphs independent during L2.
    reorder_by_levels(&mut units, |u| u.2);
    for (position, (owner, byte, _)) in units.into_iter().enumerate() {
        let mut ancestor = owner;
        while ancestor != 0 {
            if last_seen[ancestor] != Some(position) { fragment[ancestor] = position; }
            last_seen[ancestor] = Some(position + 1);
            ancestor = parents[ancestor];
        }
        if let Some(byte) = byte { ids[byte] = fragment[owner]; }
    }
    ids
}

/// A bidi line's visual items, discretionary hyphens, non-hanging end, remaining end
/// spacing, aligned origin, and the logical text of its shaping units.
pub(crate) type BidiLine = (Vec<FragItem>, Vec<(usize, usize, char)>, f32, f32, f32, Option<Box<LineShaping>>);

/// A level run's split into shaping units, relative to `sub`: maximal spans of cursive
/// and of other text, and at an even level one unit per cursive grapheme so each base is
/// placed in IFC visual order. A lam-alef side the run shares with another run (`lam`, `alef`:
/// where that side ends and starts in `sub`) is a unit of its own, so only the pair's own bases
/// and marks draw together. Marks of any script `inside` a shared pair, between its lam and the
/// end of its alef, are one unit that draws with it. Empty (no allocation) when `sub` has no
/// Arabic-script scalar.
fn shaping_units(sub: &str, even: bool, alef: Option<usize>, lam: Option<usize>, inside: bool,
    in_ligature: &dyn Fn(usize) -> bool) -> Vec<(std::ops::Range<usize>, bool)> {
    if inside {
        return vec![(0..sub.len(), true)];
    }
    if sub.is_ascii() || !sub.chars().any(|c| shapes_cursively(c) && !matches!(c, '\u{200C}' | '\u{200D}')) {
        return Vec::new();
    }
    let mut units: Vec<(std::ops::Range<usize>, bool)> = Vec::new();
    for (at, g) in crate::line_break::grapheme_indices(sub) {
        // A cluster inside a lam-alef (a mark of another script leading the alef's node,
        // `ل<span>&#x301;ا</span>`) is shaped with the pair, so it carries the pair's id.
        let shaped = g.chars().next().is_some_and(shapes_cursively) || in_ligature(at);
        match units.last_mut() {
            Some((r, s)) if *s == shaped && !(even && shaped) && Some(at) != alef && Some(at) != lam => r.end = at + g.len(),
            _ => units.push((at..at + g.len(), shaped)),
        }
    }
    units
}

enum AtomKind {
    Text {
        item: usize,
        text: String,
        font: usize,
        width: f32,
        gaps: usize,
        fragment: usize,
        space: bool,
        is_tab: bool,
        trimmed: bool,
        hung: bool,
        soft_hyphen: Option<char>,
        /// A cursive unit: emitted alone, its logical text kept beside the line.
        shaping: Option<ShapingSource>,
    },
    Atomic {
        child: usize,
        above: f32,
        height: f32,
        edge: Edge,
        width: f32,
    },
    OutOfFlow(usize),
    EmptyBox,
}

struct LineAtom {
    kind: AtomKind,
    level: u8,
    owner: usize,
    ancestors: Vec<usize>,
    logical_idx: u32,
}

/// Emits visual line items for a line whose block container uses UAX #9 bidi reordering.
/// Updates `st.open`, `st.inner.abs`, `st.inner.children`, and `st.closed`, and returns
/// the visual items, discretionary hyphens, non-hanging end position,
/// remaining end spacing (already trimmed here), and aligned line origin.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_bidi_line<'a>(
    st: &mut Lines<'a, '_>,
    ctx: &mut Ctx,
    pieces: &[Piece],
    bidi: &BidiData,
    line_y: f32,
    baseline: f32,
    line_height: f32,
    box_shifts: &[f32],
    width: f32,
    hung_left_w: f32,
    justifiable: &[usize],
    clamp_justify: bool,
) -> BidiLine {
    let segs = st.segs;
    let fonts = &segs.fonts;
    let n_boxes = st.boxes.len();
    let mut opened_here = vec![false; n_boxes];
    let mut closed_here = vec![false; n_boxes];
    let mut box_has_atom = vec![false; n_boxes];

    // Step 1: Collect per-character (orig_class, level) across the line to apply UAX #9 L1.
    let mut l1_orig: Vec<BidiClass> = Vec::new();
    let mut l1_levels: Vec<u8> = Vec::new();
    let mut piece_l1_start: Vec<usize> = vec![0; pieces.len()];
    for (idx, p) in pieces.iter().enumerate() {
        piece_l1_start[idx] = l1_levels.len();
        if p.dropped {
            continue;
        }
        match p.kind {
            PieceKind::Text { start, end, .. } if start < end => {
                for (rel, _) in segs.buf[start..end].char_indices() {
                    let b = start + rel;
                    l1_orig.push(bidi.byte_classes[b]);
                    l1_levels.push(bidi.byte_levels[b]);
                }
            }
            PieceKind::Atomic { .. } => {
                l1_orig.push(BidiClass::ON);
                l1_levels.push(p.bidi_level);
            }
            _ => {}
        }
    }
    let level = bidi.para_levels[st.bidi_para_idx];
    let para_bit = if level % 2 == 1 { PARA_RTL_BIT } else { 0 };
    apply_l1(&l1_orig, &mut l1_levels, level);

    // Step 2: Expand pieces into uniform-level visual atoms with ancestor inline-box stacks.
    let mut cur_stack: Vec<usize> = st.open.clone();
    let mut atoms: Vec<LineAtom> = Vec::new();
    // `(atom index, level)` of each isolate edge in the line.
    let mut barriers: Vec<(usize, u8)> = Vec::new();
    let mut seen_inline = !cur_stack.is_empty();
    let mut seen_content = false;
    let mut next_logical = 0u32;

    for (idx, p) in pieces.iter().enumerate() {
        if p.dropped {
            continue;
        }
        match p.kind {
            PieceKind::Text { item, start, end, font, space, .. } => {
                if start == end {
                    continue;
                }
                seen_inline = true;
                seen_content = true;
                for &b in &cur_stack {
                    box_has_atom[b] = true;
                }
                let slice = &segs.buf[start..end];
                let l1_base = piece_l1_start[idx];
                let gaps = justifiable.get(idx).copied().unwrap_or(0);
                let char_offsets: Vec<usize> = slice.char_indices().map(|(r, _)| r).collect();
                let mut c0 = 0usize;
                let soft_ch = if p.hyphen_end > p.hyphen_start {
                    segs.buf[p.hyphen_start..p.hyphen_end].chars().next()
                } else {
                    None
                };
                while c0 < char_offsets.len() {
                    let lv = l1_levels[l1_base + c0];
                    let mut c1 = c0 + 1;
                    while c1 < char_offsets.len() && l1_levels[l1_base + c1] == lv {
                        c1 += 1;
                    }
                    let b0 = char_offsets[c0];
                    let b1 = if c1 < char_offsets.len() { char_offsets[c1] } else { slice.len() };
                    let sub = &slice[b0..b1];
                    let is_whole = c0 == 0 && c1 == char_offsets.len();
                    let is_last_sub = c1 == char_offsets.len();
                    // The logical range and its joins are taken before any reversal. A pair shared
                    // with a neighbouring run ends this one in its alef side or starts it in its lam side.
                    let at = start + b0;
                    let plan = &segs.joining;
                    // Shared or not, the pair's side is a unit of its own, so a group drawing the pair
                    // across runs holds its bases and marks only, never a letter beside them.
                    let alef = plan.ligature_at(at).filter(|l| l.alef.end < at + sub.len()).map(|l| l.alef.end - at);
                    let lam = plan.ligature_at(at + sub.len()).filter(|l| l.lam.start > at).map(|l| l.lam.start - at);
                    let inside = plan.ligature_at(at).is_some_and(|l| l.shared && at + sub.len() <= l.alef.end)
                        && sub.chars().all(crate::inline_segs::joins_transparently);
                    let in_ligature = |r: usize| plan.ligature_at(at + r).is_some();
                    let units = shaping_units(sub, lv % 2 == 0, alef, lam, inside, &in_ligature);
                    // Text without a cursive unit is one plain unit, with no allocation.
                    let plain = units.is_empty().then(|| (0..sub.len(), false));
                    let count = units.len().max(1);
                    let mut used = 0.0;
                    // The alef half of a pair the previous unit measured.
                    let mut half = None;
                    for (k, (r, shaped)) in units.iter().cloned().chain(plain).enumerate() {
                        let range = at + r.start..at + r.end;
                        let unit = &sub[r];
                        let last = k + 1 == count;
                        // A lam-alef split between two units of one run (an even level gives each
                        // grapheme its own) measures once, and each base takes half.
                        let pair = plan.ligature_at(range.end).filter(|l| {
                            l.lam.start == range.start && units.get(k + 1).is_some_and(|(n, _)| at + n.end == l.alef.end)
                        });
                        // The alef side leading a whole piece of a pair line breaking may split: half
                        // the pair's query when its lam is on this line too (line breaking joined
                        // them), else its own width in context. The piece's last unit takes the rest,
                        // so a piece that also ends with a lam side (`ل&shy;ال&shy;ا`) halves both.
                        let split_alef = plan.ligature_at(range.start)
                            .filter(|l| !l.shared && k == 0 && is_whole && !last && range.end == l.alef.end);
                        let width = if is_whole && last {
                            half = None;
                            (p.width - used).max(0.0)
                        } else if let Some(h) = half.take() {
                            h
                        } else if let Some(l) = split_alef {
                            let joined = pieces.iter().any(|q| !q.dropped
                                && matches!(q.kind, PieceKind::Text { start: s0, end: s1, .. } if s0 <= l.lam.start && l.lam.start < s1));
                            if joined {
                                measure_range(ctx.measurer, &fonts[font].font, segs, l.lam.start..l.alef.end, plan) / 2.0
                            } else {
                                measure_range(ctx.measurer, &fonts[font].font, segs, range.clone(), plan)
                            }
                        } else if let Some(l) = pair {
                            let h = measure_range(ctx.measurer, &fonts[font].font, segs, l.lam.start..l.alef.end, plan) / 2.0;
                            half = Some(h);
                            h
                        } else {
                            measure_range(ctx.measurer, &fonts[font].font, segs, range.clone(), plan)
                        };
                        used += width;
                        let shaping = shaped.then(|| {
                            let edges = plan.edges(range.clone());
                            let (ligature_before, ligature_after) = crate::inline_segs::ligature_edges(segs, range.clone());
                            ShapingSource { logical: unit.into(), before: edges.before, after: edges.after, ligature_before, ligature_after }
                        });
                        let lidx = next_logical;
                        next_logical += 1;
                        atoms.push(LineAtom {
                            kind: AtomKind::Text {
                                item,
                                text: if lv % 2 == 1 { reverse_and_mirror_rtl(unit) } else { unit.to_owned() },
                                font,
                                width,
                                fragment: bidi.box_fragments.get(range.start).copied().unwrap_or(0),
                                gaps: if is_last_sub && last { gaps } else { 0 },
                                space,
                                is_tab: p.split == SPLIT_TAB,
                                trimmed: p.trimmed,
                                hung: p.hung,
                                soft_hyphen: if is_last_sub && last { soft_ch } else { None },
                                shaping,
                            },
                            level: lv,
                            owner: p.owner,
                            ancestors: cur_stack.clone(),
                            logical_idx: lidx,
                        });
                    }
                    c0 = c1;
                }
            }
            PieceKind::Open(i) => {
                if bidi.isolate_edges[p.seg_idx] { barriers.push((atoms.len(), p.bidi_level)); }
                seen_inline = true;
                let ib = &st.boxes[i];
                if if ib.ltr { ib.left > 0.0 || ib.margin_left != 0.0 } else { ib.right > 0.0 || ib.margin_right != 0.0 } {
                    seen_content = true;
                }
                opened_here[i] = true;
                cur_stack.push(i);
            }
            PieceKind::Close(i) => {
                closed_here[i] = true;
                if !box_has_atom[i] {
                    for &b in &cur_stack {
                        box_has_atom[b] = true;
                    }
                    let lidx = next_logical;
                    next_logical += 1;
                    atoms.push(LineAtom {
                        kind: AtomKind::EmptyBox,
                        level: p.bidi_level,
                        owner: i,
                        ancestors: cur_stack.clone(),
                        logical_idx: lidx,
                    });
                }
                if cur_stack.last() == Some(&i) {
                    cur_stack.pop();
                } else if let Some(pos) = cur_stack.iter().rposition(|&x| x == i) {
                    cur_stack.remove(pos);
                }
                if bidi.isolate_edges[p.seg_idx] { barriers.push((atoms.len(), p.bidi_level)); }
            }
            PieceKind::Atomic { child, above, height, edge, .. } => {
                seen_inline = true;
                seen_content = true;
                for &b in &cur_stack {
                    box_has_atom[b] = true;
                }
                let lv = l1_levels[piece_l1_start[idx]];
                let lidx = next_logical;
                next_logical += 1;
                atoms.push(LineAtom {
                    kind: AtomKind::Atomic { child, above, height, edge, width: p.width },
                    level: lv,
                    owner: p.owner,
                    ancestors: cur_stack.clone(),
                    logical_idx: lidx,
                });
            }
            PieceKind::OutOfFlow(oof) => {
                let child = st.oof[oof];
                if !child.static_inline {
                    let x = if st.ltr { 0.0 } else { st.full_width };
                    let y = if seen_content { st.y + line_height } else { line_y };
                    let mut abs = AbsPending::new(child, Point::new(x, y));
                    abs.rtl_static = !st.ltr;
                    abs.inline_owner = (p.owner > 0).then(|| st.boxes[p.owner].child);
                    abs.stacking_parent_order = st.inline_stacking_parent(p.owner);
                    st.inner.abs.push(abs);
                } else if (!seen_inline && p.owner == 0) || {
                    // The line axis is the height of a vertical box.
                    let inset = &child.style.box_style.pos.inset;
                    if st.b.style.inherited.writing_mode().is_vertical() {
                        !inset.top.is_auto() || !inset.bottom.is_auto()
                    } else {
                        !inset.left.is_auto() || !inset.right.is_auto()
                    }
                } {
                    // A specified inline-axis inset resolves x against the containing
                    // block. Its out-of-flow anchor needs only the line's y and must
                    // not split a visual bidi run or its enclosing inline fragments.
                    let x = st.static_inline_start();
                    let mut abs = AbsPending::new(child, Point::new(x, line_y));
                    abs.rtl_static = !st.ltr;
                    abs.inline_owner = (p.owner > 0).then(|| st.boxes[p.owner].child);
                    abs.stacking_parent_order = st.inline_stacking_parent(p.owner);
                    st.inner.abs.push(abs);
                } else {
                    let lidx = next_logical;
                    next_logical += 1;
                    atoms.push(LineAtom {
                        kind: AtomKind::OutOfFlow(oof),
                        level: p.bidi_level,
                        owner: p.owner,
                        ancestors: cur_stack.clone(),
                        logical_idx: lidx,
                    });
                }
            }
        }
    }
    for (pos, &i) in cur_stack.iter().enumerate() {
        if !box_has_atom[i] {
            let ib = &st.boxes[i];
            let has_edge = if ib.ltr {
                opened_here[i] && (ib.left > 0.0 || ib.margin_left != 0.0)
            } else {
                opened_here[i] && (ib.right > 0.0 || ib.margin_right != 0.0)
            };
            if has_edge {
                let lidx = next_logical;
                next_logical += 1;
                atoms.push(LineAtom {
                    kind: AtomKind::EmptyBox,
                    level: bidi.para_levels[st.bidi_para_idx],
                    owner: i,
                    ancestors: cur_stack[..=pos].to_vec(),
                    logical_idx: lidx,
                });
                for &b in &cur_stack[..=pos] {
                    box_has_atom[b] = true;
                }
            }
        }
    }
    st.open = cur_stack;

    // Step 3: UAX #9 Rule L2 visual reordering. The isolate controls make no atoms, so their
    // levels stand in for them, or an isolate's content would reverse with the text beside it.
    if barriers.is_empty() {
        reorder_by_levels(&mut atoms, |a| a.level);
    } else {
        let mut barriers = barriers.into_iter().peekable();
        let mut order = Vec::new();
        let count = atoms.len();
        for (i, atom) in atoms.drain(..).enumerate().map(|(i, a)| (i, Some(a))).chain([(count, None)]) {
            while let Some((_, level)) = barriers.next_if(|b| b.0 <= i) { order.push((level, None)); }
            if let Some(atom) = atom { order.push((atom.level, Some(atom))); }
        }
        reorder_by_levels(&mut order, |a| a.0);
        atoms.extend(order.into_iter().filter_map(|a| a.1));
    }

    // Step 4: Locate the outermost visual runs per inline box and compute
    // visual-order CSS Text 3 §8.2 letter-spacing boundary adjustments.
    // Visual fragments can be separated by runs from siblings. Only the
    // outermost visual runs on the box's first and last lines carry edges.
    let mut runs = vec![None; n_boxes];
    let mut previous: &[usize] = &[];
    for (i, atom) in atoms.iter().enumerate() {
        let common = previous.iter().zip(&atom.ancestors).take_while(|(a, b)| a == b).count();
        for &owner in &atom.ancestors[common..] {
            runs[owner].get_or_insert((i, i)).1 = i;
        }
        previous = &atom.ancestors;
    }

    let mut atom_ls_adj = vec![0.0f32; atoms.len()];
    // `between_ls[i]` = `(close_depth, amount)`: added to `pen` right before atom `i`
    // after closing visual inline boxes down to `close_depth` (the LCA depth).
    let mut between_ls: Vec<(usize, f32)> = vec![(0, 0.0); atoms.len()];
    let mut prev_vis: Option<(usize, bool)> = None;
    for (i, a) in atoms.iter().enumerate() {
        let cur_vis = match &a.kind {
            AtomKind::Text { text, hung: false, .. } if !text.is_empty() => Some(false),
            AtomKind::Atomic { .. } => Some(true),
            _ => None,
        };
        let Some(cur_atomic) = cur_vis else { continue };
        if let Some((pi, prev_atomic)) = prev_vis {
            let lca = box_lca(&st.boxes, atoms[pi].owner, a.owner);
            let split_box = lca != 0 && atoms[pi].owner == a.owner && atoms[pi].level != a.level &&
                matches!((&atoms[pi].kind, &a.kind), (AtomKind::Text { fragment: x, .. },
                    AtomKind::Text { fragment: y, .. }) if x != y);
            let spacing_owner = if split_box { st.boxes[lca].parent } else { lca };
            let lca_ls = fonts[st.boxes[spacing_owner].font].font.letter_spacing;
            let common = atoms[pi]
                .ancestors
                .iter()
                .zip(a.ancestors.iter())
                .take_while(|(x, y)| x == y)
                .count();
            let closes_box = common < atoms[pi].ancestors.len();
            if prev_atomic {
                if !cur_atomic && lca_ls.abs() > EPS {
                    if closes_box {
                        between_ls[i] = (common, lca_ls);
                    } else {
                        atom_ls_adj[pi] += lca_ls;
                    }
                }
            } else if let AtomKind::Text { text, font, is_tab: false, .. } = &atoms[pi].kind {
                if ends_with_spacing_cluster(text) {
                    let lca_ls = match &a.kind {
                        AtomKind::Text { text: next, .. } => crate::text_transform::boundary_tracking(lca_ls, text, next),
                        _ => lca_ls,
                    };
                    let own_ls = fonts[*font].font.letter_spacing;
                    if closes_box {
                        if own_ls.abs() > EPS {
                            atom_ls_adj[pi] -= own_ls;
                        }
                        if lca_ls.abs() > EPS {
                            between_ls[i] = (common, lca_ls);
                        }
                    } else if (split_box || atoms[pi].owner != a.owner) && (lca_ls - own_ls).abs() > EPS {
                        atom_ls_adj[pi] += lca_ls - own_ls;
                    }
                }
            }
        }
        prev_vis = Some((i, cur_atomic));
    }

    // Auto-spacing follows visual adjacency after L2. A bidi run can move
    // the boundary to the other end of a word. Keep the gap outside the
    // shaped text so a renderer can preserve each run's glyph advances.
    let logical_spacing: f32 = pieces.iter().map(|p| p.autospace_before).sum();
    if pieces.iter().any(|p| matches!(p.kind, PieceKind::Text { font, .. }
        if fonts[font].autospace.insert && (fonts[font].autospace.ideograph_alpha || fonts[font].autospace.ideograph_numeric))) {
        use crate::inline_segs::autospace::{boundary_autospace_px, classify_char, AutoSpaceClass, AutoSpaceFlags};
        let mut previous: Option<(AutoSpaceClass, AutoSpaceFlags, f32)> = None;
        for (i, atom) in atoms.iter().enumerate() {
            match &atom.kind {
                AtomKind::Text { text, font, .. } => {
                    let mut bases = text.chars().filter(|&c| !crate::line_break::is_grapheme_extend(c));
                    let Some(first) = bases.next() else { continue };
                    let f = &fonts[*font];
                    if let Some((prev, flags, prev_size)) = previous {
                        let size = prev_size.min(f.font.size_px);
                        let next = classify_char(first);
                        let gap = boundary_autospace_px(prev, flags, next, f.autospace, size);
                        if gap != 0.0 {
                            between_ls[i].0 = atom.ancestors.len();
                            between_ls[i].1 += gap;
                        }
                    }
                    previous = Some((classify_char(bases.next_back().unwrap_or(first)), f.autospace, f.font.size_px));
                }
                AtomKind::Atomic { .. } => previous = None,
                _ => {}
            }
        }
    }

    // Trim the last visible spacing unit before computing visual alignment and justification.
    if let Some((last_i, false)) = prev_vis {
        if let AtomKind::Text { text, font, is_tab: false, .. } = &atoms[last_i].kind {
            let end_ls = trailing_letter_spacing(&fonts[*font].font, text);
            atom_ls_adj[last_i] -= end_ls;
        }
    }

    // Step 5: Emit visual FragItems and sliced InlineBox fragments left-to-right.
    // On RTL lines, hung trailing spaces sit at the visual start (left) and hang outside
    // the line's start edge (CSS Text 3 §4.1.3 Phase II).
    let adjustment = atom_ls_adj.iter().sum::<f32>() + between_ls.iter().map(|(_, ls)| ls).sum::<f32>();
    let (offset, extra) = st.line_placement(width - logical_spacing + adjustment, justifiable.iter().sum());
    let line_start = offset + if st.line_indented && st.ltr { st.indent } else { 0.0 };
    let mut pen = line_start - hung_left_w;
    let mut non_hung_pen = line_start;
    let mut items: Vec<FragItem> = Vec::new();
    let mut line_soft_hyphens: Vec<(usize, usize, char)> = Vec::new();
    // Active visual stack: (ib_idx, slot, x0, has_left, has_right).
    let mut vis_stack: Vec<(usize, usize, f32, bool, bool)> = Vec::new();
    let mut run: Option<(usize, bool, FragText)> = None;
    let mut shaping_runs: Vec<(u32, ShapingSource)> = Vec::new();

    let close_top = |st: &mut Lines<'a, '_>,
                     items: &mut Vec<FragItem>,
                     pen: &mut f32,
                     non_hung_pen: &mut f32,
                     top: (usize, usize, f32, bool, bool)| {
        let (ib_idx, slot, x0, has_left, has_right) = top;
        let r_edge = if has_right { st.boxes[ib_idx].right } else { 0.0 };
        let mr = if has_right { st.boxes[ib_idx].margin_right } else { 0.0 };
        let hung_r = (*non_hung_pen).max(st.left + st.avail) + r_edge;
        *pen += r_edge;
        if *pen > hung_r + EPS {
            let cap = hung_r.max(x0);
            let cur = st.boxes[ib_idx].scroll_max_right;
            st.boxes[ib_idx].scroll_max_right = Some(cur.map_or(cap, |v| v.max(cap)));
        }
        st.close_fragment_edges((ib_idx, slot, x0), has_left, has_right, *pen, baseline, box_shifts[ib_idx], items);
        *pen += mr;
        *non_hung_pen = (*non_hung_pen).max((*pen).min(*non_hung_pen + r_edge + mr));
    };

    for (atom_i, atom) in atoms.into_iter().enumerate() {
        let common = vis_stack
            .iter()
            .zip(atom.ancestors.iter())
            .take_while(|(vs, &anc)| vs.0 == anc)
            .count();
        let (gap_depth, gap_ls) = between_ls[atom_i];
        if vis_stack.len() > common || atom.ancestors.len() > common || gap_ls != 0.0 {
            if let Some((_, _, t)) = run.take() {
                items.push(FragItem::Text(t));
            }
        }
        while vis_stack.len() > common {
            let top = vis_stack.pop().unwrap();
            close_top(st, &mut items, &mut pen, &mut non_hung_pen, top);
        }
        if gap_ls != 0.0 && vis_stack.len() <= gap_depth {
            pen += gap_ls;
            non_hung_pen = non_hung_pen.max(pen);
        }
        for &ib_idx in &atom.ancestors[common..] {
            let (left_run, right_run) = runs[ib_idx].unwrap();
            let (left_edge, right_edge) = if st.boxes[ib_idx].ltr {
                (opened_here[ib_idx], closed_here[ib_idx])
            } else {
                (closed_here[ib_idx], opened_here[ib_idx])
            };
            let has_left = left_edge && atom_i == left_run;
            let has_right = right_edge && atom_i == right_run;
            if has_left {
                pen += st.boxes[ib_idx].margin_left;
            }
            items.push(FragItem::InlineBox { child: st.boxes[ib_idx].child, rect: Rect::ZERO });
            vis_stack.push((ib_idx, items.len() - 1, pen, has_left, has_right));
            if has_left {
                pen += st.boxes[ib_idx].left;
                non_hung_pen = non_hung_pen.max(pen);
            }
        }

        let ls_adj = atom_ls_adj[atom_i];
        match atom.kind {
            AtomKind::Text { item, text, font, width, gaps, space, is_tab, trimmed, hung, soft_hyphen, shaping, .. } => {
                let stretch = extra * gaps as f32;
                let w = width + stretch + ls_adj;
                let cur_rtl = atom.level % 2 == 1;
                let unit = trimmed || shaping.is_some();
                match &mut run {
                    Some((of, prev_rtl, t)) if !unit && *of == item && *prev_rtl == cur_rtl && t.font_id == fonts[font].font_id && !is_tab => {
                        t.text.push_str(&text);
                        t.rect.width += w;
                        t.logical_idx = t.logical_idx.min(atom.logical_idx | para_bit);
                    }
                    other => {
                        if let Some((_, _, t)) = other.take() {
                            items.push(FragItem::Text(t));
                        }
                        if let InlineItem::Text { style, node, decoration, .. } = &st.b.inline[item] {
                            let (color, decoration) = st.line_text_paint(style, *decoration);
                            let f = &fonts[font];
                            let owner_child = (atom.owner != 0).then(|| st.boxes[atom.owner].child);
                            let eff = box_shifts[atom.owner];
                            if let Some(source) = shaping {
                                shaping_runs.push((atom.logical_idx, source));
                            }
                            // A shaping unit takes no neighbour: flattening coalesces units.
                            *other = Some((
                                if unit { usize::MAX } else { item },
                                cur_rtl,
                                FragText {
                                    node: *node,
                                    owner: owner_child,
                                    rect: Rect::new(pen, baseline + eff - f.ascent, w, f.ascent + f.descent),
                                    text,
                                    font_id: f.font_id,
                                    color,
                                    decoration,
                                    logical_idx: atom.logical_idx | para_bit,
                                    rtl_visual: cur_rtl,
                                    combined: false,
                                    trimmed,
                                },
                            ));
                        }
                    }
                }
                if let Some(hch) = soft_hyphen {
                    if let Some((_, _, t)) = &run {
                        line_soft_hyphens.push((items.len(), t.text.len(), hch));
                    }
                }
                pen += w;
                if !hung {
                    non_hung_pen = pen;
                }
                if stretch > 0.0 || ls_adj != 0.0 || (space && (is_tab || clamp_justify)) {
                    if let Some((_, _, t)) = run.take() {
                        items.push(FragItem::Text(t));
                    }
                }
            }
            AtomKind::Atomic { child, above, height, edge, width } => {
                if let Some((_, _, t)) = run.take() {
                    items.push(FragItem::Text(t));
                }
                let top = match edge {
                    Edge::Top => st.y,
                    Edge::Bottom => st.y + line_height - height,
                    Edge::None => baseline + box_shifts[atom.owner] - above,
                };
                let f = &mut st.inner.children[child];
                f.pos = Point::new(pen + f.margin.left, top + f.margin.top);
                items.push(FragItem::Atomic { child });
                pen += width + ls_adj;
                non_hung_pen = pen;
            }
            AtomKind::OutOfFlow(oof) => {
                let mut abs = AbsPending::new(st.oof[oof], Point::new(pen, line_y));
                abs.rtl_static = !st.ltr;
                abs.inline_owner = (atom.owner > 0).then(|| st.boxes[atom.owner].child);
                abs.stacking_parent_order = st.inline_stacking_parent(atom.owner);
                st.inner.abs.push(abs);
            }
            AtomKind::EmptyBox => {}
        }
    }
    if let Some((_, _, t)) = run.take() {
        items.push(FragItem::Text(t));
    }
    while let Some(top) = vis_stack.pop() {
        close_top(st, &mut items, &mut pen, &mut non_hung_pen, top);
    }

    (items, line_soft_hyphens, non_hung_pen, 0.0, offset, LineShaping::new(shaping_runs))
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId, LineItem};
    use makepad_web_css::{ComputedStyle, Display, LengthOrAuto};
    use makepad_web_types::{FixedTextMeasurer, Size};

    #[test]
    fn bidi_box_model_keeps_physical_left_margin_under_bidi_override() {
        // The RLO begins inside the span and ends after the span. L2 splits
        // the span into two runs with the outside character between them.
        let mut inline = ComputedStyle::default();
        inline.box_style.display = Display::Inline;
        inline.box_style.margin.left = LengthOrAuto::px(19.);
        inline.box_style.margin.right = LengthOrAuto::px(7.);
        let span = LayoutInputNode::element(1, "span", inline, vec![LayoutInputNode::text(2, "a\u{202e}b")]);
        let block = ComputedStyle::default().anonymous_block();
        let input = LayoutInputNode::element(0, "p", block, vec![span, LayoutInputNode::text(3, "c\u{202c}d")]);
        let tree = compute_layout(&input, Size::new(200., 100.), &mut FixedTextMeasurer);
        let line = &tree.nodes[0].lines[0];
        let boxes: Vec<_> = line.items.iter().filter_map(|i| match i {
            LineItem::InlineBox { node, rect } if tree.nodes[*node].id == Some(LayoutNodeId(1)) => Some(*rect),
            _ => None,
        }).collect();
        assert_eq!(boxes.len(), 2);
        let text: Vec<_> = line.items.iter().filter_map(|i| match i {
            LineItem::Text(t) => Some(t), _ => None,
        }).collect();
        assert_eq!(text.iter().map(|t| t.text.as_str()).collect::<String>(), "acbd");
        assert_eq!(boxes[0].x, 19.);
        assert!((text.last().unwrap().rect.x - boxes[1].right() - 7.).abs() < 0.01);
    }
}
