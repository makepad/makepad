#![forbid(unsafe_code)]
//! CSS Ruby 1. Pair inline bases and annotations before line breaking. Each
//! column contributes a single advance and exposes the baseline of its base.

use crate::bfc::{box_edges, intrinsic_content_widths, layout_box, Constraint, Ctx, WidthMode};
use crate::box_tree::{flatten_inline, BoxKind, BoxNode, Built, InlineItem, TreeBuilder};
use crate::inline_segs::{font_info, SegKind, Segs};
use crate::paintable::{Frag, TextFragment};
use crate::text_hang::property;
use makepad_web_css::{ComputedStyle, Display, InheritedStyle, LengthPercentage, OverflowWrap, PropId, Visibility, WordBreak, WritingMode};
use makepad_web_types::Size;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    Base,
    Over,
    Under,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Boundary {
    Normal,
    Soft,
    Emergency { min: bool },
}

fn display(style: &ComputedStyle) -> Option<&'static str> {
    style.box_style.ext.as_ref()?.display_css
}

fn internal(item: &Built<'_>) -> Option<&'static str> {
    let Built::Inline { style, .. } = item else { return None };
    display(style).filter(|s| s.starts_with("ruby-"))
}

fn white(item: &Built<'_>) -> bool {
    matches!(item, Built::Text { text, .. } if text.bytes().all(|c| c.is_ascii_whitespace()))
}

/// Explicit ruby containers and consecutive runs of improperly parented
/// internal boxes receive the same base/annotation pairing.
pub(crate) fn fixup<'a>(tree: &mut TreeBuilder, parent: &ComputedStyle, kids: Vec<Built<'a>>) -> Vec<Built<'a>> {
    let role = display(parent);
    if matches!(role, Some("ruby" | "block ruby" | "run-in ruby")) {
        return columns(tree, parent, kids);
    }
    let improper = |item: &Built<'_>| match (role, internal(item)) {
        (_, None) | (Some("ruby-base-container"), Some("ruby-base"))
            | (Some("ruby-text-container"), Some("ruby-text")) => false,
        _ => true,
    };
    if !kids.iter().any(improper) { return kids; }
    let mut result = Vec::new();
    let mut iter = kids.into_iter();
    while let Some(kid) = iter.next() {
        if !improper(&kid) {
            result.push(kid);
            continue;
        }
        let mut group = vec![kid];
        while let Some(n) = iter.as_slice().iter().position(|k| !white(k)) {
            if !improper(&iter.as_slice()[n]) { break; }
            group.extend(iter.by_ref().take(n + 1));
        }
        let mut style = parent.anonymous_block();
        style.box_style.display = Display::Inline;
        style.box_style.ext.get_or_insert_with(Default::default).inlinify_children = true;
        for item in &mut group {
            if let Built::Text { style: text_style, .. } = item {
                *text_style = Arc::new(style.clone());
            }
        }
        let order = tree.order();
        let children = columns(tree, &style, group);
        result.push(Built::Inline { style: Arc::new(style), id: None, order, children });
    }
    result
}

type Cell<'a> = Vec<Built<'a>>;

#[derive(Default)]
struct Segment<'a> {
    bases: Vec<Cell<'a>>,
    annotations: Vec<(Level, Vec<Cell<'a>>)>,
}

fn position(style: &ComputedStyle, previous: Option<Level>) -> Level {
    match property(style, PropId::RubyPosition) {
        Some("over" | "inter-character") => Level::Over,
        Some("under") => Level::Under,
        value => match previous {
            Some(Level::Under) => Level::Over,
            Some(Level::Over) => Level::Under,
            _ if value == Some("alternate under") => Level::Under,
            _ => Level::Over,
        },
    }
}

// Consecutive ordinary inline content forms one anonymous base (or text).
fn split_cells<'a>(items: Vec<Built<'a>>) -> Vec<Cell<'a>> {
    let mut cells = Vec::new();
    let mut anon = Vec::new();
    for item in items {
        if internal(&item).is_some() {
            if !anon.is_empty() {
                cells.push(std::mem::take(&mut anon));
            }
            cells.push(vec![item]);
        } else if !matches!(item, Built::Break(_)) {
            anon.push(item);
        }
    }
    if !anon.is_empty() { cells.push(anon); }
    cells
}

fn columns<'a>(tree: &mut TreeBuilder, parent: &ComputedStyle, kids: Vec<Built<'a>>) -> Vec<Built<'a>> {
    let mut iter = kids.into_iter();
    let mut segment = Segment::default();
    let mut result = Vec::new();
    while let Some(kid) = iter.next() {
        if white(&kid) {
            // White space between successive segments belongs to the base
            // line. Drop it between a base and its annotation levels.
            if iter.as_slice().first().is_some_and(|k| !white(k) && !matches!(internal(k),
                Some("ruby-text" | "ruby-text-container"))) && (!segment.bases.is_empty() || !segment.annotations.is_empty())
            {
                segment.emit(tree, parent, &mut result);
                result.push(kid);
            }
            continue;
        }
        let kind = internal(&kid);
        let text = matches!(kind, Some("ruby-text" | "ruby-text-container"));
        if !text && (!segment.bases.is_empty() || !segment.annotations.is_empty()) {
            segment.emit(tree, parent, &mut result);
        }
        let previous = segment.annotations.last().map(|(side, _)| *side);
        let (side, cells) = if matches!(kind, Some("ruby-base-container" | "ruby-text-container")) {
            let Built::Inline { style, id, order, children } = kid else { unreachable!() };
            let side = position(&style, previous);
            // Text directly inside a text container spans the preceding bases.
            if text && segment.bases.len() > 1 && !children.iter().any(|child| internal(child).is_some()) {
                let mut span = Vec::new();
                segment.emit(tree, parent, &mut span);
                segment.bases.push(span);
            }
            let mut cells = split_cells(children);
            while cells.last().is_some_and(|c| c.iter().all(white)) { cells.pop(); }
            if cells.first().is_some_and(|c| c.iter().all(white)) { cells.remove(0); }
            for cell in &mut cells {
                let children = std::mem::take(cell);
                cell.push(Built::Inline { style: style.clone(), id, order, children });
            }
            (side, cells)
        } else {
            let mut group = vec![kid];
            while let Some(n) = iter.as_slice().iter().position(|k| !white(k)) {
                let next = internal(&iter.as_slice()[n]);
                if (text && next != Some("ruby-text")) || (!text && !matches!(next, None | Some("ruby-base"))) { break; }
                group.extend(iter.by_ref().take(n + 1));
            }
            (position(parent, previous), split_cells(group))
        };
        if text {
            segment.annotations.push((side, cells));
        } else {
            segment.bases = cells;
        }
    }
    segment.emit(tree, parent, &mut result);
    result
}

fn text_content(items: &[Built<'_>], out: &mut String) -> bool {
    for item in items {
        match item {
            Built::Text { text, .. } => out.push_str(text),
            Built::Inline { children, .. } if text_content(children, out) => {}
            _ => return false,
        }
    }
    true
}

fn cell_style<'s>(cell: &'s [Built<'_>], parent: &'s ComputedStyle) -> &'s ComputedStyle {
    match cell {
        [Built::Inline { style, children, .. }] if matches!(display(style), Some("ruby-text-container" | "ruby-base-container")) =>
            cell_style(children, style),
        [Built::Inline { style, .. }] if matches!(display(style), Some("ruby-text" | "ruby-base")) => style,
        _ => parent,
    }
}

fn row<'a>(tree: &mut TreeBuilder, side: Level, parent: &ComputedStyle, items: Cell<'a>) -> BoxNode<'a> {
    let mut style = cell_style(&items, parent).anonymous_block();
    Arc::make_mut(&mut style.inherited).text_indent = LengthPercentage::ZERO;
    let mut inline = Vec::new();
    flatten_inline(items, &mut inline);
    // A space between two units is internal to the ruby line. Collapsing
    // it at both edges of an independently laid-out row would erase it.
    if inline.iter().all(|item| match item {
        InlineItem::Open { .. } | InlineItem::Close => true,
        InlineItem::Text { text, .. } => text.bytes().all(|c| c.is_ascii_whitespace()),
        _ => false,
    }) {
        let mut leading = true;
        for item in &mut inline {
            if let InlineItem::Text { text, style, .. } = item {
                if style.inherited.white_space.collapses_spaces() && !text.is_empty() {
                    *text = if leading { " " } else { "" };
                    Arc::make_mut(&mut Arc::make_mut(style).inherited).white_space = makepad_web_css::WhiteSpace::Pre;
                }
                leading = false;
            }
        }
    }
    let tabs = inline.iter().any(|item| match item {
        InlineItem::Text { text, style, .. } => !style.inherited.white_space.collapses_spaces() && text.contains('\t'),
        InlineItem::Atomic(child) if matches!(child.kind, BoxKind::RubyColumn(_)) =>
            child.children.iter().any(|r| matches!(r.kind, BoxKind::RubyLevel(_, Some(_)))),
        _ => false,
    });
    let kind = BoxKind::RubyLevel(side, tabs.then(|| std::cell::Cell::new(0.0)));
    let mut b = BoxNode::new(kind, Arc::new(style), None, tree.order(), false);
    b.inline_content = true;
    b.inline = inline;
    b
}

// A float inside an annotation belongs to the surrounding formatting
// context, as if it occurred immediately before the ruby segment.
fn lift_floats<'a>(items: &mut Cell<'a>, out: &mut Cell<'a>) {
    if items.iter().any(|item| matches!(item, Built::Box(b) if b.is_float())) {
        let mut keep = Vec::new();
        for mut item in std::mem::take(items) {
            if matches!(&item, Built::Box(b) if b.is_float()) {
                out.push(item);
            } else {
                if let Built::Inline { children, .. } = &mut item { lift_floats(children, out); }
                keep.push(item);
            }
        }
        *items = keep;
    } else {
        for item in items {
            if let Built::Inline { children, .. } = item { lift_floats(children, out); }
        }
    }
}

fn lone_text<'s, 'a>(cell: &'s [Built<'a>]) -> Option<(&'a str, &'s ComputedStyle)> {
    match cell {
        [Built::Inline { children, .. }] => lone_text(children),
        [Built::Text { text, style, .. }] => Some((text, style)),
        _ => None,
    }
}

fn graphemes(text: &str) -> Vec<usize> {
    crate::line_break::grapheme_indices(text).map(|(i, _)| i).chain(std::iter::once(text.len())).collect()
}

fn text_slice<'a>(cell: &[Built<'a>], part: &'a str) -> Built<'a> {
    match &cell[0] {
        Built::Inline { children, style, id, order } => Built::Inline {
            children: vec![text_slice(children, part)], style: style.clone(), id: *id, order: *order,
        },
        Built::Text { style, id, decoration, .. } => Built::Text {
            text: part, style: style.clone(), id: *id, decoration: *decoration,
        },
        _ => unreachable!(),
    }
}

/// Synchronize break opportunities in a simple text pair. A base made
/// of nested rubies can also break at the boundary between those rubies.
fn breakable_pair<'a>(bases: &mut Vec<Cell<'a>>, levels: &mut [(Level, Vec<Cell<'a>>)], parent: &ComputedStyle) -> Boundary {
    let ([base], [(_, ann)]) = (bases.as_mut_slice(), levels) else { return Boundary::Normal };
    let [annotation] = ann.as_slice() else { return Boundary::Normal };
    let Some((note, _)) = lone_text(annotation) else { return Boundary::Normal };
    let text = lone_text(base);
    let style = text.map_or(parent, |(_, style)| style);
    if !crate::inline_segs::wraps(style) { return Boundary::Normal; }
    let inh = &style.inherited;
    let boundary = if inh.word_break == WordBreak::BreakAll {
        Boundary::Soft
    } else if inh.overflow_wrap != OverflowWrap::Normal || inh.word_break == WordBreak::BreakWord {
        Boundary::Emergency { min: inh.overflow_wrap == OverflowWrap::Anywhere || inh.word_break == WordBreak::BreakWord }
    } else {
        return Boundary::Normal;
    };
    let fragments: Vec<Cell<'a>> = if let Some((source, _)) = text {
        if source == note { return Boundary::Normal; }
        let breaks = graphemes(source);
        if breaks.len() <= 2 { return Boundary::Normal; }
        breaks.windows(2).map(|p| vec![text_slice(base, &source[p[0]..p[1]])]).collect()
    } else if base.len() > 1 && base.iter().all(|b| matches!(b, Built::Inline { .. })) {
        std::mem::take(base).into_iter().map(|b| vec![b]).collect()
    } else {
        return Boundary::Normal;
    };
    let breaks = graphemes(note);
    let len = fragments.len();
    let offset = |n: usize| breaks[(n * (breaks.len() - 1) + len / 2) / len];
    *ann = (0..len).map(|i| vec![text_slice(annotation, &note[offset(i)..offset(i+1)])]).collect();
    *bases = fragments;
    boundary
}

impl<'a> Segment<'a> {
    fn emit(&mut self, tree: &mut TreeBuilder, parent: &ComputedStyle, out: &mut Vec<Built<'a>>) {
        let Segment { mut bases, mut annotations } = std::mem::take(self);
        // Explicit text bases remain justification units. Without any
        // annotation, ordinary content uses the surrounding line height,
        // containing blocks and anonymous table wrappers.
        if annotations.is_empty() && bases.iter().any(|base|
            lone_text(base).is_none() || base.first().and_then(internal).is_none())
        {
            out.extend(bases.into_iter().flatten());
            return;
        }
        if bases.is_empty() && annotations.is_empty() { return; }
        for cell in bases.iter_mut().chain(annotations.iter_mut().flat_map(|(_, cells)| cells.iter_mut())) {
            lift_floats(cell, out);
        }
        // Intra-level white space pairs only with white space. Insert
        // implicit empty cells where the other levels have no separator.
        let mut separators = Vec::new();
        let is_space = |cell: &Cell<'_>| !cell.is_empty() && cell.iter().all(white);
        for level in std::iter::once(&bases).chain(annotations.iter().map(|(_, cells)| cells)) {
            let mut index = 0;
            for cell in level {
                if is_space(cell) {
                    if separators.len() <= index { separators.resize(index + 1, false); }
                    separators[index] = true;
                } else { index += 1; }
            }
        }
        if !separators.is_empty() {
            for level in std::iter::once(&mut bases).chain(annotations.iter_mut().map(|(_, cells)| cells)) {
                let mut index = 0;
                let mut space = false;
                for cell in std::mem::take(level) {
                    space = if is_space(&cell) { true } else {
                        if !space && separators.get(index) == Some(&true) { level.push(Vec::new()); }
                        index += 1;
                        false
                    };
                    level.push(cell);
                }
            }
        }
        if property(parent, PropId::RubyMerge) == Some("merge") {
            bases = vec![bases.into_iter().flatten().collect()];
            for (_, cells) in &mut annotations {
                *cells = vec![std::mem::take(cells).into_iter().flatten().collect()];
            }
        }
        let boundary = breakable_pair(&mut bases, &mut annotations, parent);
        let count = annotations.iter().map(|(_, cells)| cells.len()).fold(bases.len(), usize::max);
        bases.resize_with(count, Vec::new);
        let mut columns = Vec::with_capacity(count);
        for base in &bases {
            let mut content = String::new();
            let text = text_content(base, &mut content).then_some(content);
            let mut style = parent.anonymous_block();
            style.box_style.display = Display::InlineBlock;
            let end = if columns.len() + 1 == count { Boundary::Normal }
                else if text.as_ref().is_some_and(|s| !s.is_empty() && s.trim().is_empty()) { Boundary::Soft } else { boundary };
            let column = BoxNode::new(BoxKind::RubyColumn(end), Arc::new(style), None, tree.order(), true);
            columns.push((text, column));
        }
        for (base, (_, column)) in bases.into_iter().zip(&mut columns) {
            column.children.push(row(tree, Level::Base, parent, base));
        }
        for (side, cells) in annotations {
            for (cell, (base, column)) in cells.into_iter().zip(&mut columns) {
                if cell_style(&cell, parent).inherited.visibility == Visibility::Collapse { continue; }
                if let Some(base) = base.as_ref().filter(|_| boundary == Boundary::Normal) {
                    let mut annotation = String::new();
                    let space = |c: char| c.is_ascii_whitespace();
                    if text_content(&cell, &mut annotation) && base.trim_matches(space) == annotation.trim_matches(space) { continue; }
                }
                column.children.push(row(tree, side, parent, cell));
            }
        }
        out.extend(columns.into_iter().map(|(_, column)| Built::Box(column)));
    }
}

pub(crate) fn column_width(ctx: &mut Ctx, b: &BoxNode<'_>) -> f32 {
    b.children.iter().map(|row| intrinsic_content_widths(ctx, row).1).fold(0., f32::max)
}

/// Skip separators, formatting controls and punctuation except the symbols
/// classified as punctuation that take marks (including their width variants).
fn takes_emphasis(c: char) -> bool {
    use unicode_properties::{GeneralCategory, GeneralCategoryGroup, UnicodeGeneralCategory};
    match c.general_category_group() {
        GeneralCategoryGroup::Separator => false,
        GeneralCategoryGroup::Other => c.general_category() == GeneralCategory::PrivateUse,
        GeneralCategoryGroup::Punctuation => matches!(c as u32,
            0x23 | 0x25 | 0x26 | 0x40 | 0xA7 | 0xB6 | 0x609 | 0x60A | 0x66A | 0x2030 | 0x2031 | 0x204A | 0x204B | 0x2053
            | 0x303D | 0xFE5F | 0xFE60 | 0xFE6A | 0xFE6B | 0xFF03 | 0xFF05 | 0xFF06 | 0xFF20),
        _ => true,
    }
}

impl TextFragment {
    /// Each typographic unit and whether a text emphasis mark belongs to it.
    pub fn emphasis_units(text: &str) -> impl Iterator<Item = (&str, bool)> {
        crate::line_break::grapheme_indices(text).map(|(_, unit)| (unit, unit.chars().next().is_some_and(takes_emphasis)))
    }

    /// The line-under side is physically left in vertical text except in sideways-lr.
    pub fn emphasis_under(style: &InheritedStyle, mode: WritingMode) -> bool {
        let position = style.ext.as_deref().and_then(|e| e.extra(PropId::TextEmphasisPosition)).unwrap_or("auto");
        if mode.is_vertical() {
            return position.ends_with("left") ^ (mode == WritingMode::SidewaysLr);
        }
        position.starts_with("under") || (position == "auto"
            && style.lang().is_some_and(|s| s.split('-').next().is_some_and(|lang| lang.eq_ignore_ascii_case("zh"))))
    }
}

/// Extents relative to the run baseline, before borrowing adjacent leading.
pub(crate) fn emphasis_extents(style: &ComputedStyle, text: &str, size: f32, ascent: f32, descent: f32) -> Option<(f32, f32)> {
    let mark = property(style, PropId::TextEmphasisStyle)?;
    if matches!(mark, "none" | "\"\"") || !TextFragment::emphasis_units(text).any(|(_, marked)| marked) { return None; }
    let under = TextFragment::emphasis_under(&style.inherited, style.inherited.writing_mode());
    let mark = size * 0.5;
    Some(if under { (ascent, descent + mark) } else { (ascent + mark, descent) })
}

/// A tab in ruby is relative to the containing line's tab grid, including
/// when a base contains another ruby. Only rows with tabs depend on it.
pub(crate) fn tab_origin(b: &BoxNode<'_>) -> f32 {
    if let BoxKind::RubyLevel(_, Some(origin)) = &b.kind { origin.get() } else { 0. }
}

pub(crate) fn set_tab_origin(b: &BoxNode<'_>, x: f32) {
    for row in &b.children {
        if let BoxKind::RubyLevel(_, Some(origin)) = &row.kind {
            if origin.replace(x) != x {
                row.intrinsic.set(None);
                b.intrinsic.set(None);
            }
        }
    }
}

/// Break opportunities around a column depend on the base, never on the annotation.
pub(crate) fn base_edges(b: &BoxNode<'_>) -> (Option<char>, Option<char>) {
    if !matches!(b.kind, BoxKind::RubyColumn(_)) { return (None, None); }
    let mut runs = b.children[0].inline.iter().filter_map(|item| match item {
        InlineItem::Text { text, .. } => Some(*text),
        InlineItem::Atomic(_) => Some("\u{fffc}"),
        _ => None,
    }).flat_map(str::chars).filter(|ch| !ch.is_ascii_whitespace());
    (runs.clone().next(), runs.next_back())
}

/// Adjacent white space can be used once. Split it between two neighboring
/// annotations; never borrow from an adjoining ruby column's base.
pub(crate) fn overhang(ctx: &mut Ctx, b: &BoxNode<'_>, segs: &Segs, index: usize, width: f32) -> (f32, f32) {
    let base = &b.children[0];
    let advance = intrinsic_content_widths(ctx, base).1;
    let excess = (width - advance).max(0.0);
    if advance == 0.0 || excess == 0.0 { return (0., 0.); }
    let spaces = property(&b.style, PropId::RubyOverhang) == Some("spaces");
    let start = property(&base.style, PropId::RubyAlign) == Some("start");
    let half_em = b.children[1..].iter().map(|row| row.style.inherited.font_size * 0.5).fold(0., f32::max);
    let mut available = |before: bool| {
        let limit = if start { if before { 0. } else { excess } } else { excess * 0.5 };
        let mut i = index;
        let mut amount = 0.0;
        while amount < 2. * limit {
            let Some(next) = (if before { i.checked_sub(1) } else { Some(i + 1) }) else { break };
            let Some(seg) = segs.segs.get(next) else { break };
            i = next;
            match seg.kind {
                SegKind::Open | SegKind::Close | SegKind::Bidi => continue,
                SegKind::Atomic => {
                    amount *= 0.5;
                    break;
                }
                SegKind::Space => amount += seg.width,
                SegKind::Word => {
                    let text = &segs.buf[seg.start..seg.end];
                    let Some(ch) = (if before { text.chars().next_back() } else { text.chars().next() }) else { continue };
                    let font = &segs.fonts[seg.font];
                    let blank = if ch.is_whitespace() {
                        let part = if before { &text[text.trim_end().len()..] }
                            else { &text[..text.len() - text.trim_start().len()] };
                        ctx.measurer.measure_width(&font.font, part)
                    } else if seg.trimmed { 0.0 }
                    else { font.trim.ruby_blank(ch, before) * font.font.size_px };
                    amount += if spaces { blank } else { blank.max(half_em.min(seg.width * 0.5)) };
                    break;
                }
                _ => break,
            }
        }
        amount.min(limit)
    };
    let pair = (available(true), available(false));
    if b.style.inherited.direction == makepad_web_css::Direction::Rtl { (pair.1, pair.0) } else { pair }
}

pub(crate) fn layout_column<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint,
    line: Option<(&ComputedStyle, &ComputedStyle)>) -> Frag<'a> {
    let mut frag = Frag::new(b);
    let ws = b.style.inherited.writing_space();
    let mode = ws.mode;
    let width = intrinsic_content_widths(ctx, b).1;
    let constraint = Constraint { width: WidthMode::Forced(width), forced_height: None, independent: true, ..*c };
    let (mut above, mut below) = (0., 0.);
    let mut previous = None;
    for row in &b.children {
        let BoxKind::RubyLevel(mut side, _) = row.kind else { continue };
        // Align all levels in line-relative coordinates. A vertical level
        // exports both its physical x baseline and its logical ascent.
        let (mut child, baseline) = if mode.is_vertical() {
            let mut child = Frag::new(row);
            let (block, first, _) = crate::bfc_wm::column_lines(ctx, row, &mut child, width, None);
            child.size = Size::new(block, width);
            (child, first)
        } else {
            let child = layout_box(ctx, row, &constraint);
            let first = child.first_baseline;
            (child, first)
        };
        if let Some((origin, pseudo)) = line {
            if side != Level::Base && property(&row.style, PropId::RubyPosition) == property(origin, PropId::RubyPosition) {
                side = position(pseudo, previous);
            }
            if side != Level::Base { previous = Some(side); }
            for item in child.lines.iter_mut().flat_map(|line| &mut line.items) {
                if let crate::paintable::FragItem::Text(run) = item {
                    if run.color == origin.inherited.color { run.color = pseudo.inherited.color; }
                }
            }
        }
        let font = font_info(ctx, &row.style);
        let baseline = baseline.unwrap_or(font.above);
        let (mut up, mut down) = (font.ascent, font.descent);
        for item in &row.inline {
            if let InlineItem::Open { style, .. } = item {
                if !matches!(display(style), Some("ruby-base" | "ruby-text")) { continue; }
                let edges = box_edges(style, c.cb_width);
                let metrics = font_info(ctx, style);
                let [margin, border, padding] = [edges.margin, edges.border, edges.padding].map(|e| crate::ifc::inline_align::line_sides(ws, e));
                up = up.max(metrics.ascent + margin.top + border.top + padding.top);
                down = down.max(metrics.descent + margin.bottom + border.bottom + padding.bottom);
            }
        }
        for nested in &child.children {
            if nested.style.box_style.display.is_inline_level() && nested.style.box_style.display != Display::Inline {
                let (start, end) = if mode == WritingMode::SidewaysLr {
                    (nested.pos.x - nested.margin.left, nested.pos.x + nested.size.width + nested.margin.right)
                } else if mode.is_vertical() {
                    (child.size.width - nested.pos.x - nested.size.width - nested.margin.right, child.size.width - nested.pos.x + nested.margin.left)
                } else {
                    (nested.pos.y - nested.margin.top, nested.pos.y + nested.size.height + nested.margin.bottom)
                };
                up = up.max(baseline - start);
                down = down.max(end - baseline);
            }
        }
        match side {
            Level::Base => {
                above = up;
                below = down;
                child.pos.y = -baseline;
            }
            Level::Over => {
                child.pos.y = -above - down - baseline;
                if !child.lines.is_empty() { above += up + down; }
            }
            Level::Under => {
                child.pos.y = below + up - baseline;
                if !child.lines.is_empty() { below += up + down; }
            }
        }
        frag.children.push(child);
    }
    if mode.is_vertical() {
        frag.size = Size::new(above + below, width);
        for child in &mut frag.children {
            let from_over = child.pos.y + above;
            child.pos.x = if mode == WritingMode::SidewaysLr { from_over } else { frag.size.width - from_over - child.size.width };
            child.pos.y = 0.;
        }
        frag.vertical_baselines = frag.children.first().and_then(|base| {
            let mut set = base.vertical_baselines?;
            set.first += base.pos.x;
            set.last += base.pos.x;
            Some(set)
        });
    } else {
        for child in &mut frag.children { child.pos.y += above; }
        frag.size = Size::new(width, above + below);
        frag.first_baseline = Some(above);
        frag.last_baseline = Some(above);
    }
    frag
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute_layout, LayoutInputNode as Node, LayoutNodeId, PaintableTree};
    use makepad_web_types::FixedTextMeasurer;

    fn style(role: &'static str, size: f32, props: &[(PropId, &str)]) -> ComputedStyle {
        let mut s = ComputedStyle::default();
        s.box_style.ext.get_or_insert_with(Default::default).display_css = Some(role);
        let inh = Arc::make_mut(&mut s.inherited);
        inh.font_size = size;
        for &(name, value) in props {
            Arc::make_mut(inh.ext.get_or_insert_with(Default::default)).set_extra(name, Some(value.to_owned()));
        }
        s
    }

    fn unit(id: u32, role: &'static str, text: &str) -> Node {
        let size = if role == "ruby-text" { 10. } else { 20. };
        Node::element(id, "span", style(role, size, &[]), vec![Node::text(id + 100, text)])
    }

    fn layout(children: Vec<Node>) -> PaintableTree {
        let root = Node::element(0, "div", ComputedStyle::default().anonymous_block(), children);
        compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer)
    }

    #[test]
    fn emphasis_skips_format_controls_and_unassigned_characters() {
        assert!("\u{600}\u{061c}\u{00ad}\u{ffff}\u{2004}".chars().all(|c| !takes_emphasis(c)));
        assert!(takes_emphasis('\u{e000}'), "private-use characters can carry glyphs");
        assert_eq!(TextFragment::emphasis_units("e\u{301}…").collect::<Vec<_>>(), [("e\u{301}", true), ("…", false)]);
    }

    #[test]
    fn anonymous_ruby_pairs_bases_and_hides_identical_annotations() {
        let tree = layout(vec![unit(1, "ruby-base", "ab"), unit(2, "ruby-base", "c"),
            unit(3, "ruby-text", "x"), unit(4, "ruby-text", "c")]);
        let base = tree.border_box(LayoutNodeId(1)).unwrap();
        let other = tree.border_box(LayoutNodeId(2)).unwrap();
        let rt = tree.border_box(LayoutNodeId(3)).unwrap();
        assert!((rt.x + rt.width * 0.5 - base.x - base.width * 0.5).abs() < 0.01);
        assert!(rt.bottom() <= base.y + 0.01);
        assert!((base.right() - other.x).abs() < 0.01);
        assert!(tree.find(LayoutNodeId(4)).is_none());
    }

    #[test]
    fn ruby_with_tall_atomic_boxes_keeps_their_full_line_height() {
        let atom = |id, h| {
            let mut s = ComputedStyle::default();
            s.box_style.display = Display::InlineBlock;
            s.box_style.width = makepad_web_css::LengthOrAuto::px(30.);
            s.box_style.height = makepad_web_css::LengthOrAuto::px(h);
            s.box_style.misc_mut().vertical_align = makepad_web_css::VerticalAlign::Top;
            Node::element(id, "span", s, vec![])
        };
        for side in ["over", "under"] {
            let position = [(PropId::RubyPosition, side)];
            let rt = Node::element(3, "rt", style("ruby-text", 8., &position), vec![atom(4, 25.)]);
            let ruby = Node::element(1, "ruby", style("ruby", 16., &position), vec![atom(2, 60.), rt]);
            let tree = layout(vec![ruby]);
            let base = tree.border_box(LayoutNodeId(2)).unwrap();
            let annotation = tree.border_box(LayoutNodeId(4)).unwrap();
            let (top, bottom) = if side == "over" { (annotation, base) } else { (base, annotation) };
            assert!(top.y.abs() < 0.01, "{side} {top:?}");
            assert!((bottom.y - top.bottom()).abs() < 0.01);
            assert!((tree.nodes[0].lines[0].rect.height - bottom.bottom()).abs() < 0.01);
        }
    }

    #[test]
    fn explicit_text_containers_alternate_and_follow_the_previous_side() {
        let rtc = |id, props: &[(PropId, &str)]| Node::element(id, "rtc",
            style("ruby-text-container", 10., props), vec![unit(id + 10, "ruby-text", "x")]);
        let ruby = Node::element(1, "ruby", style("ruby", 20., &[]),
            vec![Node::text(2, "abc"), rtc(3, &[(PropId::RubyPosition, "under")]), rtc(4, &[]), rtc(5, &[])]);
        let tree = layout(vec![ruby]);
        let rect = |id| tree.border_box(LayoutNodeId(id)).unwrap();
        assert!(rect(13).y >= rect(1).bottom() - 0.01);
        assert!(rect(14).bottom() <= rect(1).y + 0.01);
        assert!(rect(15).y >= rect(13).bottom() - 0.01);
    }

    #[test]
    fn vertical_ruby_centers_annotations_on_the_physical_inline_axis() {
        for mode in ["vertical-rl", "vertical-lr"] {
            for side in ["over", "under"] {
                let props = [(PropId::WritingMode, mode), (PropId::RubyPosition, side)];
                let mut ruby = style("ruby", 20., &props);
                Arc::make_mut(&mut ruby.inherited).line_height = makepad_web_css::LineHeight::Px(60.);
                let block = ruby.anonymous_block();
                let rt = Node::element(3, "rt", style("ruby-text", 10., &props), vec![Node::text(4, "点")]);
                let child = Node::element(1, "ruby", ruby, vec![Node::text(2, "字"), rt]);
                let root = Node::element(0, "div", block, vec![child]);
                let tree = compute_layout(&root, Size::new(200., 200.), &mut FixedTextMeasurer);
                let rect = |name: &str| tree.nodes.iter().flat_map(|node| &node.lines).flat_map(|line| &line.items).find_map(|it| match it {
                    crate::LineItem::Text(t) if t.text == name => Some(t.rect),
                    _ => None,
                }).unwrap();
                let (base, mark) = (rect("字"), rect("点"));
                assert!((mark.y + mark.height * 0.5 - base.y - base.height * 0.5).abs() < 0.01);
                let gap = if side == "over" { mark.x - base.right() } else { base.x - mark.right() };
                assert!(gap.abs() < 0.01, "{mode} {side} {base:?} {mark:?}");
            }
        }
    }

    #[test]
    fn vertical_ruby_centers_an_orthogonal_atom_in_its_row() {
        let props = [(PropId::WritingMode, "vertical-rl")];
        let ruby = style("ruby", 20., &props);
        let block = ruby.anonymous_block();
        let mut atom = ComputedStyle::default();
        atom.box_style.display = Display::InlineBlock;
        atom.box_style.width = makepad_web_css::LengthOrAuto::px(20.);
        atom.box_style.height = makepad_web_css::LengthOrAuto::px(20.);
        let rb = Node::element(2, "rb", style("ruby-base", 20., &props),
            vec![Node::element(3, "span", atom, vec![])]);
        let rt = Node::element(4, "rt", style("ruby-text", 10., &props), vec![Node::text(5, "abcdefgh")]);
        let root = Node::element(0, "div", block, vec![Node::element(1, "ruby", ruby, vec![rb, rt])]);
        let tree = compute_layout(&root, Size::new(200., 200.), &mut FixedTextMeasurer);
        let base = tree.border_box(LayoutNodeId(3)).unwrap();
        let mark = tree.border_box(LayoutNodeId(4)).unwrap();
        assert!(mark.height > base.height);
        assert!((mark.y + mark.height * 0.5 - base.y - base.height * 0.5).abs() < 0.01, "{base:?} {mark:?}");
    }

    #[test]
    fn wider_annotation_controls_advance_and_can_overhang_spaces() {
        let width = |neighbor: &str| {
            let ruby = Node::element(1, "ruby", style("ruby", 20., &[(PropId::RubyOverhang, "spaces")]),
                vec![Node::text(2, "x"), unit(3, "ruby-text", "abcd")]);
            let tree = layout(vec![Node::text(4, neighbor), ruby, Node::text(5, neighbor)]);
            tree.border_box(LayoutNodeId(1)).unwrap().width
        };
        assert!((width("z") - 24.).abs() < 0.01);
        assert!((width("　") - 12.).abs() < 0.01);
    }

    #[test]
    fn tab_grid_extends_through_nested_ruby_bases() {
        let mut s = style("ruby", 20., &[]);
        let inh = Arc::make_mut(&mut s.inherited);
        inh.white_space = makepad_web_css::WhiteSpace::Pre;
        inh.tab_size = makepad_web_css::TabSize::Px(100.);
        let inner = Node::element(3, "ruby", s.clone(), vec![Node::text(4, "\tX"), unit(5, "ruby-text", "a")]);
        let outer = Node::element(1, "ruby", s.clone(), vec![Node::text(2, "B"), inner, unit(6, "ruby-text", "b")]);
        let parent = Node::element(0, "div", s.anonymous_block(), vec![Node::text(7, "A"), outer]);
        let tree = compute_layout(&parent, Size::new(400., 400.), &mut FixedTextMeasurer);
        assert!((tree.border_box(LayoutNodeId(1)).unwrap().right() - 112.).abs() < 0.01);
    }

    #[test]
    fn ruby_align_start_and_center_place_shorter_base_inside_column() {
        let left = |align| {
            let rb = Node::element(2, "rb", style("ruby-base", 20., &[(PropId::RubyAlign, align)]),
                vec![Node::text(3, "a")]);
            let ruby = Node::element(1, "ruby", style("ruby", 20., &[]), vec![rb, unit(4, "ruby-text", "abcd")]);
            layout(vec![ruby]).border_box(LayoutNodeId(2)).unwrap().x
        };
        assert!(left("start").abs() < 0.01);
        assert!((left("center") - 6.).abs() < 0.01);
    }

    #[test]
    fn emergency_wrap_breaks_an_oversized_base_only_when_permitted() {
        let lines = |wrap| {
            let mut s = style("ruby", 20., &[]);
            Arc::make_mut(&mut s.inherited).overflow_wrap = wrap;
            let ruby = Node::element(1, "ruby", s, vec![Node::text(2, "abcdef"), unit(3, "ruby-text", "uvwxyz")]);
            let root = Node::element(0, "div", ComputedStyle::default().anonymous_block(), vec![ruby]);
            compute_layout(&root, Size::new(40., 200.), &mut FixedTextMeasurer).nodes[0].lines.len()
        };
        assert_eq!(lines(OverflowWrap::Normal), 1);
        assert_eq!(lines(OverflowWrap::BreakWord), 2);
        assert_eq!(lines(OverflowWrap::Anywhere), 2);
    }

    #[test]
    fn extra_white_space_does_not_consume_the_following_annotation() {
        let tree = layout(vec![unit(1, "ruby-base", "a"), Node::text(5, " "), unit(2, "ruby-base", "b"),
            unit(3, "ruby-text", "x"), unit(4, "ruby-text", "y")]);
        let base = tree.border_box(LayoutNodeId(2)).unwrap();
        let rt = tree.border_box(LayoutNodeId(4)).unwrap();
        assert!((rt.x + rt.width * 0.5 - base.x - base.width * 0.5).abs() < 0.01);
    }

    #[test]
    fn emphasis_uses_only_the_space_missing_from_line_leading() {
        let line = |text, position, height| {
            let mut s = style("block", 20., &[(PropId::TextEmphasisStyle, "dot"),
                (PropId::TextEmphasisPosition, position)]).anonymous_block();
            Arc::make_mut(&mut s.inherited).line_height = makepad_web_css::LineHeight::Px(height);
            let root = Node::element(0, "div", s, vec![Node::text(1, text)]);
            let tree = compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer);
            let line = &tree.nodes[0].lines[0];
            (line.rect.height, line.baseline - line.rect.y)
        };
        assert_eq!(line("ab", "over", 20.), (30., 26.));
        assert_eq!(line("ab", "under", 20.), (30., 16.));
        assert_eq!(line("ab", "over", 40.), (40., 26.));
        assert_eq!(line("。", "over", 20.), (20., 16.));
        assert_eq!(line("%", "over", 20.), (30., 26.));
    }

    #[test]
    fn fitted_lines_reserve_space_for_scaled_emphasis() {
        for (fit, width, size) in [("grow", 120., 40.), ("shrink", 30., 10.)] {
            let mut s = style("block", 20., &[(PropId::TextFit, fit), (PropId::TextEmphasisStyle, "dot")]).anonymous_block();
            Arc::make_mut(&mut s.inherited).line_height = makepad_web_css::LineHeight::Number(1.);
            let root = Node::element(0, "div", s, vec![Node::text(1, "abcde")]);
            let tree = compute_layout(&root, Size::new(width, 400.), &mut FixedTextMeasurer);
            let line = &tree.nodes[0].lines[0];
            assert!((line.rect.height - 1.5 * size).abs() < 0.01, "{fit}");
            assert!((line.baseline - line.rect.y - 1.3 * size).abs() < 0.01, "{fit}");
        }
    }

    #[test]
    fn adjacent_annotations_and_emphasis_cannot_share_the_same_leading() {
        let ruby = |id, side| Node::element(id, "ruby", style("ruby", 20., &[(PropId::RubyPosition, side)]),
            vec![Node::text(id + 10, "x"), unit(id + 20, "ruby-text", "a")]);
        let marks = |side| Node::element(3, "span", style("inline", 20.,
            &[(PropId::TextEmphasisStyle, "dot"), (PropId::TextEmphasisPosition, side)]), vec![Node::text(4, "x")]);
        let distance = |a, b| {
            let mut s = style("block", 20., &[]).anonymous_block();
            Arc::make_mut(&mut s.inherited).line_height = makepad_web_css::LineHeight::Px(30.);
            let root = Node::element(0, "div", s, vec![a, Node::element(9, "br", ComputedStyle::default(), vec![]), b]);
            let tree = compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer);
            let lines = &tree.nodes[0].lines;
            lines[1].baseline - lines[0].baseline
        };
        assert_eq!(distance(marks("over"), ruby(1, "over")), 30.);
        assert_eq!(distance(marks("under"), ruby(1, "over")), 40.);
        assert_eq!(distance(ruby(1, "under"), marks("over")), 40.);
        assert_eq!(distance(ruby(1, "under"), ruby(2, "over")), 40.);
    }

    #[test]
    fn annotation_ink_does_not_tie_adjacent_lines_when_balancing_columns() {
        let mut block = style("block", 20., &[(PropId::Orphans, "1"), (PropId::Widows, "1")]);
        block.box_style.display = Display::Block;
        block.box_style.ext.as_mut().unwrap().set_extra(PropId::ColumnCount, Some("3".into()));
        Arc::make_mut(&mut block.inherited).line_height = makepad_web_css::LineHeight::Px(30.);
        let ruby = |id| Node::element(id, "ruby", style("ruby", 20., &[]),
            vec![Node::text(id + 10, "x"), unit(id + 20, "ruby-text", "a")]);
        let br = |id| Node::element(id, "br", ComputedStyle::default(), vec![]);
        let root = Node::element(0, "div", block, vec![ruby(1), br(2), Node::text(3, "x"), br(4), ruby(5)]);
        let tree = compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer);
        assert_eq!(tree.root().unwrap().column_boxes().len(), 3);
        assert_eq!(tree.border_box(LayoutNodeId(1)).unwrap().y, tree.border_box(LayoutNodeId(5)).unwrap().y);
    }

    #[test]
    fn plain_ruby_text_does_not_inflate_a_zero_height_line() {
        let mut style = style("ruby", 10., &[]);
        Arc::make_mut(&mut style.inherited).line_height = makepad_web_css::LineHeight::Px(0.);
        let block = style.anonymous_block();
        let ruby = Node::element(1, "ruby", style, vec![Node::text(2, "word")]);
        let root = Node::element(0, "div", block, vec![ruby]);
        let tree = compute_layout(&root, Size::new(100., 100.), &mut FixedTextMeasurer);
        assert_eq!(tree.nodes[0].lines[0].rect.height, 0.);
    }

    #[test]
    fn unannotated_bases_preserve_internal_words_at_narrow_widths() {
        let ruby = Node::element(1, "ruby", style("ruby", 20., &[]), vec![unit(2, "ruby-base", "aa bb")]);
        let root = Node::element(0, "div", ComputedStyle::default().anonymous_block(), vec![ruby]);
        let tree = compute_layout(&root, Size::new(30., 200.), &mut FixedTextMeasurer);
        assert_eq!(tree.nodes[0].lines.len(), 1);
        assert!(tree.border_box(LayoutNodeId(2)).unwrap().width > 30.);
    }

    #[test]
    fn merge_shares_one_column_across_base_annotation_pairs() {
        let measure = |props: &[(PropId, &str)]| {
            let ruby = Node::element(1, "ruby", style("ruby", 20., props),
                vec![unit(2, "ruby-base", "abc"), unit(3, "ruby-base", "a"),
                    unit(4, "ruby-text", "x"), unit(5, "ruby-text", "xyz")]);
            layout(vec![ruby]).border_box(LayoutNodeId(1)).unwrap().width
        };
        assert!((measure(&[]) - 54.).abs() < 0.01);
        assert!((measure(&[(PropId::RubyMerge, "merge")]) - 48.).abs() < 0.01);
    }
}
