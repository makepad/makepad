#![forbid(unsafe_code)]
//! Anonymous box generation (CSS 2.1 §9.2.1.1, §17.2.1): wrapping mixed block and inline
//! children in anonymous blocks, completing table structure around improper children,
//! blockifying flex and grid items, and flattening inline content into the item list
//! the inline formatting context reads.

use crate::box_tree::*;
use makepad_web_css::Display;
use std::sync::Arc;

/// True for a text node containing only ASCII white space (regardless of `white-space`),
/// used by CSS Tables 3 §2.1 anonymous table object fixup.
fn is_ascii_whitespace_text(b: &Built<'_>) -> bool {
    matches!(b, Built::Text { text, .. } if text.bytes().all(|c| c.is_ascii_whitespace()))
}

/// CSS 2.1 §17.2.1: discard anonymous whitespace between table-internal
/// siblings even when their parent preserves spaces. An element that happens
/// to contain whitespace is still a box separating the two runs.
pub(crate) fn table_siblings<'a>(kids: Vec<Built<'a>>) -> impl Iterator<Item = Built<'a>> {
    let mut kids = kids.into_iter();
    let mut after_internal = false;
    std::iter::from_fn(move || {
        let kid = kids.next()?;
        if after_internal && is_ascii_whitespace_text(&kid) {
            let tail = kids.as_slice();
            let blanks = tail.iter().take_while(|item| is_ascii_whitespace_text(item)).count();
            if tail.get(blanks).is_some_and(is_table_internal) {
                return kids.nth(blanks);
            }
        }
        after_internal = is_table_internal(&kid);
        Some(kid)
    })
}

impl TreeBuilder {
    /// Insert the missing table, row group, row or cell around each
    /// consecutive run of improper children (CSS 2.1 §17.2.1).
    pub(crate) fn finish_children<'a>(&mut self, b: &mut BoxNode<'a>, kids: Vec<Built<'a>>) {
        let rank = |kind: &BoxKind| match kind {
            BoxKind::Table => 0,
            BoxKind::TableRowGroup | BoxKind::TableCaption | BoxKind::TableColumnGroup { .. } | BoxKind::TableColumn { .. } => 1,
            BoxKind::TableRow => 2,
            BoxKind::TableCell { .. } => 3,
            _ => 4,
        };
        let level = match b.kind {
            BoxKind::Table | BoxKind::TableRowGroup | BoxKind::TableRow => rank(&b.kind),
            _ => 4,
        };
        if level == 4 && !kids.iter().any(|k| matches!(k, Built::Box(x) if (1..=3).contains(&rank(&x.kind)))) {
            self.finish_container(b, kids);
            return;
        }
        let mut fixed = Vec::new();
        let mut run = Vec::new();
        let wrap = |builder: &mut Self, run: &mut Vec<Built<'a>>, fixed: &mut Vec<Built<'a>>| {
            if run.is_empty() { return }
            let (kind, display) = match level {
                0 => (BoxKind::TableRowGroup, Display::TableRowGroup),
                1 => (BoxKind::TableRow, Display::TableRow),
                2 => (BoxKind::TableCell { colspan: 1, rowspan: 1 }, Display::TableCell),
                _ => (BoxKind::Table, Display::Table),
            };
            let mut style = b.style.anonymous_block();
            style.box_style.display = display;
            let mut anon = BoxNode::new(kind, Arc::new(style), None, builder.order(), false);
            builder.finish_children(&mut anon, std::mem::take(run));
            fixed.push(Built::Box(anon));
        };
        let is_proper_table_descendant = |k: &Built<'_>| {
            matches!(k, Built::Box(n) if (1..=3).contains(&rank(&n.kind)) && !n.is_out_of_flow())
        };
        let mut kids = table_siblings(kids).peekable();
        let mut prev_improper = false;
        while let Some(kid) = kids.next() {
            let child = match &kid { Built::Box(x) => rank(&x.kind), _ => 4 };
            // CSS Tables 3 §2.1: inside a tabular container (`table`, `row-group`, `row`),
            // whitespace-only text nodes between proper table descendants (or at container edges
            // adjacent to them) are discarded regardless of `white-space`.
            if level < 3 && is_ascii_whitespace_text(&kid) {
                let mut blanks = vec![kid];
                while kids.peek().is_some_and(is_ascii_whitespace_text) {
                    blanks.push(kids.next().unwrap());
                }
                let next_improper = kids.peek().is_some_and(|k| {
                    !is_proper_table_descendant(k) && !matches!(k, Built::Box(n) if n.is_out_of_flow())
                });
                let keep = if prev_improper && next_improper {
                    true
                } else if prev_improper || next_improper {
                    blanks.iter().any(|b| !is_blank(b))
                } else {
                    false
                };
                if keep {
                    run.extend(blanks);
                }
                continue;
            }
            let proper = if level < 3 { child == level + 1 } else { child == 0 || child == 4 };
            if proper || matches!(&kid, Built::Box(x) if x.is_out_of_flow()) {
                wrap(self, &mut run, &mut fixed);
                fixed.push(kid);
                prev_improper = false;
            } else {
                run.push(kid);
                prev_improper = !is_proper_table_descendant(run.last().unwrap());
            }
        }
        wrap(self, &mut run, &mut fixed);
        self.finish_container(b, fixed);
    }

    pub(crate) fn finish_container<'a>(&mut self, b: &mut BoxNode<'a>, kids: Vec<Built<'a>>) {
        if matches!(b.kind, BoxKind::Flex | BoxKind::Grid) {
            self.finish_flex_children(b, kids);
        } else {
            self.finish_block_children(b, kids);
        }
    }

    pub(crate) fn anonymous_block<'a>(&mut self, parent: &BoxNode<'a>, items: Vec<Built<'a>>) -> BoxNode<'a> {
        let mut anon_style = parent.style.anonymous_block();
        let pbs = &parent.style.box_style;
        let anon_ellipsize = pbs.text_overflow == makepad_web_css::TextOverflow::Ellipsis
            && pbs.overflow_x != makepad_web_css::Overflow::Visible;
        if anon_ellipsize {
            anon_style.box_style.text_overflow = makepad_web_css::TextOverflow::Ellipsis;
            if let Some(s) = pbs.ext.as_ref().and_then(|e| e.text_overflow_str.clone()) {
                anon_style.box_style.ext.get_or_insert_with(Default::default).text_overflow_str = Some(s);
            }
        }
        let style = Arc::new(anon_style);
        let mut anon = BoxNode::new(BoxKind::Block, style, None, self.order(), false);
        anon.inline_content = true;
        anon.anon_ellipsize = anon_ellipsize;
        flatten_inline(items, &mut anon.inline);
        anon
    }

    /// Ends a run of inline-level children of a block that also has block
    /// children: the run becomes an anonymous block, unless it is blank.
    pub(crate) fn flush_run<'a>(&mut self, parent: &mut BoxNode<'a>, run: &mut Vec<Built<'a>>) {
        if run.is_empty() {
            return;
        }
        let items = std::mem::take(run);
        let flex_or_grid = matches!(parent.kind, BoxKind::Flex | BoxKind::Grid);
        let blank = items.iter().all(|b| match b {
            Built::Box(x) => x.is_out_of_flow() || x.is_float(),
            // CSS Flexbox 1 §4 & Grid 1 §4: whitespace-only text runs in flex/grid containers
            // are not rendered regardless of `white-space` (even `white-space: pre`).
            other => is_blank(other) || (flex_or_grid && is_ascii_whitespace_text(other)),
        });
        if blank {
            for b in items {
                if let Built::Box(x) = b {
                    parent.children.push(x);
                }
            }
            return;
        }
        let mut anon = self.anonymous_block(parent, items);
        let each_line = parent
            .style
            .inherited
            .ext
            .as_deref()
            .is_some_and(|e| e.text_indent_flags & 2 != 0);
        if !each_line
            && !matches!(parent.kind, BoxKind::Flex | BoxKind::Grid)
            && parent.children.iter().any(|c| !c.is_out_of_flow() && !c.is_float())
        {
            anon.first_formatted_line = false;
        }
        parent.children.push(anon);
    }

    pub(crate) fn finish_block_children<'a>(&mut self, b: &mut BoxNode<'a>, kids: Vec<Built<'a>>) {
        let kids = if matches!(b.kind, BoxKind::Block | BoxKind::TableCell { .. } | BoxKind::TableCaption) {
            crate::run_in::resolve_run_ins(self, kids)
        } else {
            kids
        };
        if !matches!(b.kind, BoxKind::Table | BoxKind::TableRowGroup | BoxKind::TableRow)
            && !kids.iter().any(is_block_level)
        {
            // A block's hypothetical static position starts at the containing
            // block edge, even if a float excludes that edge from line boxes.
            let mut has_float = false;
            let mut has_block_anchor = false;
            let only_floats_and_anchors = kids.iter().all(|kid| match kid {
                Built::Box(x) if x.is_out_of_flow() && !x.static_inline => {
                    has_block_anchor = true;
                    true
                }
                Built::Box(x) if x.is_float() => {
                    has_float = true;
                    true
                }
                Built::Text { .. } => is_blank(kid),
                _ => false,
            });
            if only_floats_and_anchors && has_float && has_block_anchor {
                for kid in kids {
                    if let Built::Box(x) = kid {
                        b.children.push(x);
                    }
                }
                return;
            }
            b.inline_content = !kids.is_empty();
            flatten_inline(kids, &mut b.inline);
            return;
        }
        let mut run = Vec::new();
        for k in kids {
            if is_block_level(&k) {
                self.flush_run(b, &mut run);
                if let Built::Box(x) = k {
                    b.children.push(x);
                }
            } else {
                run.push(k);
            }
        }
        self.flush_run(b, &mut run);
    }

    /// Every in-flow child of a flex/grid container is a flex/grid item: boxes are
    /// blockified, and each run of text becomes an anonymous item.
    pub(crate) fn finish_flex_children<'a>(&mut self, b: &mut BoxNode<'a>, kids: Vec<Built<'a>>) {
        let mut run = Vec::new();
        for k in kids {
            match k {
                Built::Box(mut x) | Built::RunInReplaced(mut x) => {
                    self.flush_run(b, &mut run);
                    x.inline_level = false;
                    b.children.push(x);
                }
                Built::RunIn { style, id, order, marker, inline_cb, children } => {
                    self.flush_run(b, &mut run);
                    let mut x = BoxNode::new(BoxKind::Block, style, id, order, false);
                    x.marker = marker;
                    x.inline_cb = inline_cb;
                    self.finish_children(&mut x, children);
                    b.children.push(x);
                }
                Built::Inline { style, id, order, children } => {
                    self.flush_run(b, &mut run);
                    let mut x = BoxNode::new(BoxKind::Block, style, id, order, false);
                    x.inline_content = !children.is_empty();
                    flatten_inline(children, &mut x.inline);
                    b.children.push(x);
                }
                other => run.push(other),
            }
        }
        self.flush_run(b, &mut run);
    }
}

pub(crate) fn flatten_inline<'a>(items: Vec<Built<'a>>, out: &mut Vec<InlineItem<'a>>) {
    for item in items {
        match item {
            Built::Text { text, style, id, decoration } => {
                out.push(InlineItem::Text { text, style, node: id, decoration });
            }
            Built::Break(clr) => out.push(InlineItem::Break(clr)),
            Built::Inline { style, id, order, children } => {
                out.push(InlineItem::Open { style, node: id, order });
                flatten_inline(children, out);
                out.push(InlineItem::Close);
            }
            Built::Box(b) | Built::RunInReplaced(b) => {
                if b.is_out_of_flow() {
                    out.push(InlineItem::OutOfFlow(b));
                } else if b.is_float() {
                    out.push(InlineItem::Float(b));
                } else {
                    out.push(InlineItem::Atomic(b));
                }
            }
            Built::RunIn { style, id, order, children, .. } => {
                out.push(InlineItem::Open { style, node: id, order });
                flatten_inline(children, out);
                out.push(InlineItem::Close);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_css::{ComputedStyle, Float, LengthOrAuto, Position};
    use makepad_web_types::{FixedTextMeasurer, Size};

    #[test]
    fn table_anonymous_objects_ignore_inter_table_whitespace() {
        use makepad_web_css::{Display, WhiteSpace};
        use std::sync::Arc;

        for parent_display in [Display::Block, Display::Inline] {
            let mut parent = ComputedStyle::default().anonymous_block();
            Arc::make_mut(&mut parent.inherited).white_space = WhiteSpace::Pre;
            parent.box_style.display = parent_display;
            let mut cell = parent.clone();
            cell.box_style.display = Display::TableCell;
            cell.box_style.width = LengthOrAuto::px(10.);
            cell.box_style.height = LengthOrAuto::px(10.);
            let mut inline = parent.clone();
            inline.box_style.display = Display::Inline;
            Arc::make_mut(&mut inline.inherited).white_space = WhiteSpace::Normal;
            let cell = |id| LayoutInputNode::element(id, "span", cell.clone(), vec![]);
            let separator =
                LayoutInputNode::element(6, "span", inline, vec![LayoutInputNode::text(7, " ")]);
            let kids = vec![
                cell(2), LayoutInputNode::text(3, " "), LayoutInputNode::text(4, "\n"),
                cell(5), separator, cell(8),
            ];
            let root = LayoutInputNode::element(
                0, "div", parent.anonymous_block(), vec![LayoutInputNode::element(1, "div", parent, kids)],
            );
            let tree = compute_layout(&root, Size::new(200., 100.), &mut FixedTextMeasurer);
            let row = |id| tree.find(LayoutNodeId(id)).unwrap().parent.unwrap();
            assert_eq!(row(2), row(5), "anonymous whitespace must not split the row");
            assert_ne!(row(5), row(8), "an explicit inline separates the two tables");
        }
    }

    #[test]
    fn float_and_abspos_block_without_inflow_content_use_block_static_position() {
        let mut parent = ComputedStyle::default().anonymous_block();
        parent.box_style.position = Position::Relative;
        let mut float = parent.clone();
        float.box_style.float = Float::Left;
        float.box_style.width = LengthOrAuto::px(40.);
        float.box_style.height = LengthOrAuto::px(20.);
        let mut abs = parent.clone();
        abs.box_style.position = Position::Absolute;
        abs.box_style.inset.top = LengthOrAuto::px(0.);
        abs.box_style.width = LengthOrAuto::px(10.);
        let float = LayoutInputNode::element(2, "div", float, vec![]);
        let positioned = LayoutInputNode::element(3, "div", abs, vec![]);
        let root = LayoutInputNode::element(0, "div", parent, vec![float, LayoutInputNode::text(1, " "), positioned]);
        let tree = compute_layout(&root, Size::new(100., 100.), &mut FixedTextMeasurer);
        assert_eq!(tree.border_box(LayoutNodeId(2)).unwrap().width, 40.);
        assert_eq!(tree.border_box(LayoutNodeId(3)).unwrap().x, 0.);
    }
}
