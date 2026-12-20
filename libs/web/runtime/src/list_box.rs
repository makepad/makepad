#![forbid(unsafe_code)]
//! List boxes (HTML §15.5.16): a `<select>` that is `multiple` or whose `size` is above one. Its
//! options are rows in a scroll container as many rows high as its size and as wide as the widest;
//! a press or the keys along its block axis pick one.

use super::replaced::{size_textarea, TextareaFix};
use super::*;
use crate::cssom_runtime::{scroll_node_into_view, ScrollAlign};
use crate::dom_adapter::is_disabled;
use crate::html_controls::{option_value, options_of, selected_options, set_option_selected};
use crate::session::{Events, PageSession};
use makepad_web_css::{Overflow, Position, WhiteSpace};
use makepad_web_types::Color;

/// The row of a picked option where its own style paints nothing: it shows on light and on dark.
const PICKED: Color = Color { r: 128, g: 128, b: 128, a: 102 };

/// What an option in a group stands in by.
const INDENT: &str = "\u{a0}\u{a0}\u{a0}\u{a0}";

fn size_attr(select: &ElementData) -> Option<u32> {
    select.attr("size").and_then(|s| s.trim().parse().ok()).filter(|&n| n > 0)
}

pub(crate) fn is_list_box(e: &ElementData) -> bool {
    e.is_html("select") && (e.attr("multiple").is_some() || size_attr(e).is_some_and(|n| n > 1))
}

/// The display size of a list box.
fn rows(select: &ElementData) -> u32 {
    size_attr(select).unwrap_or(4)
}

/// The inline size of the widest row and the block size of the highest.
#[derive(Clone, Copy, Default)]
pub(super) struct RowSize {
    inline: f32,
    block: f32,
}

impl Builder<'_> {
    /// The rows of the list box `select`: its options, and its groups with their labels.
    pub(super) fn list_rows(&mut self, select: NodeId, out: &mut Vec<LayoutInputNode>) -> RowSize {
        let picked = self.picked_options(select);
        let mut size = RowSize::default();
        self.rows_in(select, false, &picked, &mut size, out);
        size
    }

    /// The options the form state says are picked, or after a reset the `selected` ones.
    fn picked_options(&self, select: NodeId) -> HashSet<NodeId> {
        let dom = self.cx.dom;
        let Some(data) = dom.element_data(select) else { return HashSet::new() };
        let options: Vec<NodeId> = dom.descendants(select).filter(|&n| dom.is_element(n, Namespace::Html, "option")).collect();
        let marked = |n: &NodeId| dom.has_attr(*n, "selected");
        let Some(recorded) = data.form.as_ref().and_then(|f| f.value.as_deref()) else {
            let marked = options.iter().copied().filter(marked);
            return if data.attr("multiple").is_some() { marked.collect() } else { marked.last().into_iter().collect() };
        };
        let is_recorded = |n: &NodeId| option_value(dom, *n) == recorded;
        let picked: HashSet<NodeId> = options.iter().copied().filter(|n| self.cx.selected.get(n).copied().unwrap_or_else(|| marked(n))).collect();
        if picked.iter().any(is_recorded) { return picked; }
        options.into_iter().find(is_recorded).into_iter().collect()
    }

    fn rows_in(&mut self, parent: NodeId, grouped: bool, picked: &HashSet<NodeId>, size: &mut RowSize, out: &mut Vec<LayoutInputNode>) {
        let (dom, styles) = (self.cx.dom, self.cx.styles);
        for child in dom.children(parent) {
            let Some(data) = dom.element_data(child) else { continue };
            let Some(style) = styles.elements.get(&child).filter(|s| s.box_style.display != Display::None) else { continue };
            let option = data.is_html("option");
            if !option && (grouped || !data.is_html("optgroup")) {
                self.rows_in(child, grouped, picked, size, out);
                continue;
            }
            let mut label = crate::form_build::collapsed(data.attr("label").unwrap_or(""));
            if option && label.is_empty() { label = crate::form_build::collapsed(&dom.text_content(child)); }
            if option && grouped { label.insert_str(0, INDENT); }
            let mut used = self.cx.pictures.used_style(style);
            let bs = &mut used.box_style;
            bs.display = Display::Block;
            if picked.contains(&child) && bs.paint.background_color.a == 0 && bs.paint.background_images.is_empty() {
                bs.paint_mut().background_color = PICKED;
            }
            let inherited = Arc::make_mut(&mut used.inherited);
            if inherited.white_space == WhiteSpace::Normal { inherited.white_space = WhiteSpace::NoWrap; }
            let row = self.row_size(style, &label);
            (size.inline, size.block) = (size.inline.max(row.inline), size.block.max(row.block));
            // An empty label is still a row high.
            if label.is_empty() { label.push('\u{200b}'); }
            let mut children = vec![LayoutInputNode::Text { id: self.generated_id(child), text: label }];
            if !option { self.rows_in(child, true, picked, size, &mut children); }
            if let Some(dirty) = &mut self.dirty { dirty.insert(layout_id(child)); }
            out.push(element_node(layout_id(child), &data.tag, used, children, Replacement::default(), None));
        }
    }

    fn line_height(&mut self, style: &ComputedStyle) -> f32 {
        style.inherited.line_height_px(self.cx.measurer.font_metrics(&style.inherited.font()).line_height)
    }

    fn row_size(&mut self, style: &ComputedStyle, label: &str) -> RowSize {
        let font = style.inherited.font();
        let line = self.line_height(style);
        let px = |l: &LengthPercentage| if let LengthPercentage::Px(v) = l { *v } else { 0.0 };
        let (p, b) = (&style.box_style.padding, &style.box_style.border_width);
        let (across, down) = (px(&p.left) + px(&p.right) + b.left + b.right, px(&p.top) + px(&p.bottom) + b.top + b.bottom);
        let (inline, block) = if style.inherited.writing_mode().is_vertical() { (down, across) } else { (across, down) };
        let spacing = style.inherited.letter_spacing * label.chars().count() as f32;
        RowSize { inline: self.cx.measurer.measure_width(&font, label) + spacing + inline, block: line + block }
    }

    /// Makes the box of the list box `node` a scroll container around its rows.
    pub(super) fn size_list_box(&mut self, node: NodeId, data: &ElementData, row: RowSize, used: &mut ComputedStyle) {
        let vertical = used.inherited.writing_mode().is_vertical();
        // Its rows are nothing to a size that the author's containment keeps them out of.
        let contained = |inline: bool| used.box_style.contained_intrinsic_size(inline != vertical, inline).is_some();
        let inline = if contained(true) { 0.0 } else { row.inline };
        let block = if contained(false) || row.block == 0.0 { self.line_height(used) } else { row.block };
        let block = rows(data) as f32 * block;
        let size = if vertical { Size::new(block, inline) } else { Size::new(inline, block) };
        let scrolls = used.box_style.overflow_x == Overflow::Visible && used.box_style.overflow_y == Overflow::Visible;
        let clamp = (used.box_style.misc.line_clamp.clone(), used.box_style.misc.std_line_clamp.clone());
        let fit_width = !matches!(used.box_style.position, Position::Absolute | Position::Fixed) && !self.in_flex_or_grid(node);
        size_textarea(used, &TextareaFix { size, focused: false, fit_width });
        let bs = &mut used.box_style;
        (bs.misc_mut().line_clamp, bs.misc_mut().std_line_clamp) = clamp;
        bs.display = if bs.display.is_inline_level() { Display::InlineBlock } else { Display::Block };
        if scrolls { *(if vertical { &mut bs.overflow_y } else { &mut bs.overflow_x }) = Overflow::Hidden; }
    }
}

impl PageSession {
    /// Picks the option of a list box that a press on `node` is on.
    pub(crate) fn press_option(&mut self, node: NodeId, events: &mut Events) {
        let dom = &self.host.page.dom;
        let around = |name: &str| std::iter::once(node).chain(dom.ancestors(node)).find(|&n| dom.is_element(n, Namespace::Html, name));
        let Some((option, select)) = around("option").zip(around("select")) else { return };
        if dom.element_data(select).is_some_and(is_list_box) && !is_disabled(dom, option) {
            self.pick_option(select, option, events);
        }
    }

    /// Moves the pick of the list box `select` by a key; `false` for a key it has no use for.
    pub(crate) fn list_box_key(&mut self, select: NodeId, key: &str, events: &mut Events) -> bool {
        let h = &mut self.host;
        let mode = h.holder_styles(select).and_then(|s| s.elements.get(&select)).map(|s| s.inherited.writing_mode()).unwrap_or_default();
        let (next, previous) = match (mode.is_vertical(), mode.is_block_rtl()) {
            (false, _) => ("ArrowDown", "ArrowUp"),
            (true, false) => ("ArrowRight", "ArrowLeft"),
            (true, true) => ("ArrowLeft", "ArrowRight"),
        };
        let picked = selected_options(h, select).first().copied();
        let options: Vec<_> = options_of(h, select).iter().copied()
            .filter(|&o| !is_disabled(&h.page.dom, o) || Some(o) == picked).collect();
        let Some(last) = options.len().checked_sub(1) else { return false };
        let at = picked.and_then(|p| options.iter().position(|&o| o == p));
        let page = h.page.dom.element_data(select).map_or(1, |e| rows(e).saturating_sub(1).max(1) as usize);
        let to = match key {
            _ if key == next => at.map_or(0, |i| i + 1),
            _ if key == previous => at.map_or(last, |i| i.saturating_sub(1)),
            "PageDown" => at.unwrap_or(0) + page,
            "PageUp" => at.unwrap_or(0).saturating_sub(page),
            "Home" => 0,
            "End" => last,
            _ => return false,
        };
        self.pick_option(select, options[to.min(last)], events);
        true
    }

    /// Picks `option` of `select` in place of what is picked, and scrolls to its row.
    fn pick_option(&mut self, select: NodeId, option: NodeId, events: &mut Events) {
        let h = &mut self.host;
        let picked = selected_options(h, select);
        let changed = picked != [option];
        if changed {
            for other in picked.into_iter().filter(|&o| o != option) { set_option_selected(h, other, false); }
            set_option_selected(h, option, true);
        }
        scroll_node_into_view(h, option, ScrollAlign::Nearest, ScrollAlign::Nearest, true, Some(false), false);
        if changed { self.control_changed(select, events); }
    }
}
