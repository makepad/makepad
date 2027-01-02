#![forbid(unsafe_code)]
//! CSS Text 3 & MathML Core `text-transform` for `HTMLElement.innerText` and `Selection.toString()`.
use super::*;
use makepad_web_css::{FastMap, Visibility};
use makepad_web_layout::{LayoutNodeId, LineItem, PaintableTree};

fn to_full_size_kana(ch: char) -> char {
    match ch {
        'ぁ' => 'あ', 'ぃ' => 'い', 'ぅ' => 'う', 'ぇ' => 'え', 'ぉ' => 'お',
        'っ' => 'つ', 'ゃ' => 'や', 'ゅ' => 'ゆ', 'ょ' => 'よ', 'ゎ' => 'わ',
        'ゕ' => 'か', 'ゖ' => 'け',
        'ァ' => 'ア', 'ィ' => 'イ', 'ゥ' => 'ウ', 'ェ' => 'エ', 'ォ' => 'オ',
        'ッ' => 'ツ', 'ャ' => 'ヤ', 'ュ' => 'ユ', 'ョ' => 'ヨ', 'ヮ' => 'ワ',
        'ヵ' => 'カ', 'ヶ' => 'ケ',
        'ㇰ' => 'ク', 'ㇱ' => 'シ', 'ㇲ' => 'ス', 'ㇳ' => 'ト', 'ㇴ' => 'ヌ',
        'ㇵ' => 'ハ', 'ㇶ' => 'ヒ', 'ㇷ' => 'フ', 'ㇸ' => 'ヘ', 'ㇹ' => 'ホ',
        'ㇺ' => 'ム', 'ㇻ' => 'ラ', 'ㇼ' => 'リ', 'ㇽ' => 'ル', 'ㇾ' => 'レ', 'ㇿ' => 'ロ',
        '\u{1B132}' => '\u{3053}', '\u{1B150}' => '\u{3090}', '\u{1B151}' => '\u{3091}', '\u{1B152}' => '\u{3092}',
        '\u{1B155}' => '\u{30B3}', '\u{1B164}' => '\u{30F0}', '\u{1B165}' => '\u{30F1}', '\u{1B166}' => '\u{30F2}',
        '\u{1B167}' => '\u{30F3}',
        'ｧ' => 'ｱ', 'ｨ' => 'ｲ', 'ｩ' => 'ｳ', 'ｪ' => 'ｴ', 'ｫ' => 'ｵ',
        'ｬ' => 'ﾔ', 'ｭ' => 'ﾕ', 'ｮ' => 'ﾖ', 'ｯ' => 'ﾂ',
        _ => ch,
    }
}

fn to_fullwidth(ch: char) -> char {
    match ch {
        ' ' => '\u{3000}',
        '!'..='~' => char::from_u32(ch as u32 + 0xFEE0).unwrap_or(ch),
        _ => ch,
    }
}

fn to_math_auto_italic(ch: char) -> char {
    let cp = ch as u32;
    let mapped = match cp {
        0x41..=0x5A => 0x1D434 + (cp - 0x41),
        0x61..=0x67 => 0x1D44E + (cp - 0x61),
        0x68 => 0x210E,
        0x69..=0x7A => 0x1D456 + (cp - 0x69),
        0x131 => 0x1D6A4,
        0x237 => 0x1D6A5,
        0x391..=0x3A1 => 0x1D6E2 + (cp - 0x391),
        0x3F4 => 0x1D6F3,
        0x3A3..=0x3A9 => 0x1D6F4 + (cp - 0x3A3),
        0x2207 => 0x1D6FB,
        0x3B1..=0x3C9 => 0x1D6FC + (cp - 0x3B1),
        0x2202 => 0x1D715,
        0x3F5 => 0x1D716,
        0x3D1 => 0x1D717,
        0x3F0 => 0x1D718,
        0x3D5 => 0x1D719,
        0x3F1 => 0x1D71A,
        0x3D6 => 0x1D71B,
        _ => cp,
    };
    char::from_u32(mapped).unwrap_or(ch)
}

fn is_georgian_mkhedruli(ch: char) -> bool {
    let cp = ch as u32;
    (0x10D0..=0x10FA).contains(&cp) || (0x10FD..=0x10FF).contains(&cp)
}

fn is_georgian_mtavruli(ch: char) -> bool {
    let cp = ch as u32;
    (0x1C90..=0x1CBA).contains(&cp) || (0x1CBD..=0x1CBF).contains(&cp)
}

fn is_word_connector(ch: char) -> bool {
    matches!(ch, '_' | '\'' | '\u{2019}' | '\u{00B7}' | '\u{0387}' | '\u{05F4}' | '\u{2027}')
        || matches!(ch as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

struct TransformedText {
    text: String,
    capitalize: bool,
    pending_space: bool,
    line_has_content: bool,
    required_breaks: u8,
}

impl TransformedText {
    fn new(capitalize: bool) -> Self {
        Self { text: String::new(), capitalize, pending_space: false, line_has_content: false, required_breaks: 0 }
    }

    // Adjacent required line break counts combine by maximum. They disappear
    // at either end of the result, unlike literal newlines and <br>.
    fn boundary(&mut self, count: u8) {
        self.pending_space = false;
        self.line_has_content = false;
        self.capitalize = true;
        self.required_breaks = self.required_breaks.max(count);
    }

    fn flush_breaks(&mut self) {
        if !self.text.is_empty() {
            for _ in 0..self.required_breaks { self.text.push('\n'); }
        }
        self.required_breaks = 0;
    }

    fn separator(&mut self, ch: char) {
        self.boundary(0);
        self.flush_breaks();
        self.text.push(ch);
    }

    fn start_atomic(&mut self) {
        // A replaced element or inline formatting context occupies space
        // on its parent line, even when it contributes no text.
        if self.pending_space {
            self.flush_breaks();
            self.text.push(' ');
        }
        self.boundary(0);
    }

    // Locate the pseudo-elements in the original text. The painted string
    // alone may be reordered, clipped or missing a space at a soft wrap.
    fn append_first_line(&mut self, tree: &PaintableTree, line: crate::text_runs::OnLine<'_>,
        text: &str, style: &ComputedStyle, single: impl Fn() -> bool) -> usize {
        let ((index, row), _) = line;
        let block = &tree.nodes[index];
        let Some((runs, _)) = crate::text_runs::on_lines(tree, std::iter::once(line), text) else { return 0 };
        // Layout gives ::first-letter its own anonymous inline box.
        let letter_end = runs.iter().filter(|r| matches!(&block.lines[row].items[r.place.1],
            LineItem::Text(t) if t.owner != index && tree.nodes[t.owner].id.is_none())).map(|r| r.end()).max();
        let line_end = runs.iter().map(|r| r.end()).max();
        let b = &block.style.box_style;
        let first_line = b.ext.as_ref().and_then(|e| e.first_line.as_deref())
            .filter(|_| style.inherited.text_transform == block.style.inherited.text_transform);
        let (mut bytes, mut units) = (0, 0);
        for (end, pseudo) in [(letter_end, b.first_letter.as_deref()), (line_end, first_line)] {
            let (Some(end), Some(pseudo)) = (end, pseudo) else { continue };
            let start = bytes;
            for ch in text[start..].chars() {
                if units >= end { break; }
                units += ch.len_utf16();
                bytes += ch.len_utf8();
            }
            self.append(&text[start..bytes], Some(pseudo), style.inherited.white_space.collapses_spaces(), &single);
        }
        bytes
    }

    /// Whitespace collapses for innerText only. Case expansion comes before width and kana mapping.
    fn append(&mut self, text: &str, style: Option<&ComputedStyle>, collapse: bool, single: impl FnOnce() -> bool) {
        let case = style.map_or(TextTransform::None, |s| s.inherited.text_transform);
        let extra = style.and_then(|s| s.inherited.ext.as_ref()?.text_transform_css.as_deref()).unwrap_or("");
        let math = extra == "math-auto";
        let italic = math && single();
        let width = extra.split_ascii_whitespace().any(|w| w == "full-width");
        let kana = extra.split_ascii_whitespace().any(|w| w == "full-size-kana");
        let preserve_breaks = style.is_some_and(|s| s.inherited.white_space.preserves_newlines());
        let turkic = style.and_then(|s| s.inherited.lang()).and_then(|s| s.split('-').next())
            .is_some_and(|s| s.eq_ignore_ascii_case("tr") || s.eq_ignore_ascii_case("az"));
        let emit = |out: &mut Self, ch: char| {
            if math {
                out.text.push(if italic { to_math_auto_italic(ch) } else { ch });
                return;
            }
            let mut push = |c| {
                let c = if kana { to_full_size_kana(c) } else { c };
                out.text.push(if width { to_fullwidth(c) } else { c });
            };
            let word = ch.is_alphanumeric();
            match case {
                TextTransform::Uppercase if turkic && ch == 'i' => push('İ'),
                TextTransform::Lowercase if turkic && ch == 'I' => push('ı'),
                TextTransform::Lowercase if turkic && ch == 'İ' => push('i'),
                TextTransform::Uppercase if is_georgian_mkhedruli(ch) => push(char::from_u32(ch as u32 + 0x0BC0).unwrap_or(ch)),
                TextTransform::Lowercase if is_georgian_mtavruli(ch) => push(char::from_u32(ch as u32 - 0x0BC0).unwrap_or(ch)),
                TextTransform::Uppercase => ch.to_uppercase().for_each(push),
                TextTransform::Lowercase => ch.to_lowercase().for_each(push),
                // Georgian Mkhedruli stays unchanged in titlecase.
                TextTransform::Capitalize if out.capitalize && turkic && ch == 'i' => push('İ'),
                TextTransform::Capitalize if out.capitalize && word && !is_georgian_mkhedruli(ch) => ch.to_uppercase().for_each(push),
                _ => push(ch),
            }
            if word {
                out.capitalize = false;
            } else if !is_word_connector(ch) {
                out.capitalize = true;
            }
        };
        for ch in text.chars() {
            if preserve_breaks && ch == '\n' {
                self.separator('\n');
                continue;
            }
            if collapse && ch.is_ascii_whitespace() {
                self.pending_space |= self.line_has_content;
                continue;
            }
            if self.required_breaks != 0 { self.flush_breaks(); }
            if self.pending_space {
                emit(self, ' ');
                self.pending_space = false;
            }
            emit(self, ch);
            self.line_has_content = true;
        }
    }
}

/// A math-auto element's entire text must be one character.
fn single_character(dom: &makepad_web_dom::Dom, node: NodeId) -> bool {
    dom.descendants(node).filter_map(|n| match &dom.node(n)?.data {
        NodeData::Text(text) => Some(text.chars()),
        _ => None,
    }).flatten().take(2).count() == 1
}

/// Determines whether inline element `n` starts at a word boundary by checking
/// the last character of preceding text inside its nearest non-inline ancestor.
fn starts_at_word_boundary(h: &WebHost, styles: &Styles, n: NodeId) -> bool {
    if !styles.elements.get(&n).is_some_and(|s| s.box_style.display == Display::Inline) {
        return true;
    }
    let dom = &h.page.dom;
    let mut cur = n;
    while let Some(parent) = dom.parent(cur) {
        let mut prev = dom.prev_sibling(cur);
        while let Some(sib) = prev {
            let text = dom.text_content(sib);
            if let Some(last) = text.chars().rev().next() {
                return !last.is_alphanumeric() && !is_word_connector(last);
            }
            prev = dom.prev_sibling(sib);
        }
        if !styles.elements.get(&parent).is_some_and(|s| s.box_style.display == Display::Inline) {
            break;
        }
        cur = parent;
    }
    true
}

/// Whether the text in `n` is contents that are skipped.
pub(crate) fn skips_text(h: &WebHost, n: NodeId) -> bool {
    use makepad_web_css::PropId;
    h.styles.elements.get(&n).and_then(|s| s.box_style.ext.as_ref()?.extra(PropId::ContentVisibility)).is_some_and(|v| v != "visible")
        && crate::content_visibility::skips_contents(h, n)
}

enum TextFlow {
    Inline,
    Atomic,
    Block(u8),
}

// Inline siblings share whitespace. Cell and row separators are scoped
// to their own row and table respectively.
struct TextBox {
    node: NodeId,
    next: Option<NodeId>,
    uncached: Option<Box<ComputedStyle>>,
    display: Display,
    flow: TextFlow,
    visible: bool,
    closed: bool,
    in_select: bool,
    has_cell: bool,
    outer_row: Option<bool>,
}

pub(crate) fn inner_text_transformed<'a>(h: &'a WebHost, root: NodeId) -> String {
    let dom = &h.page.dom;
    let styles = h.holder_styles(root).unwrap_or(&h.styles);
    let tree: &'a PaintableTree = h.holder_tree(root).unwrap_or(&h.paint_tree);
    let mut lines = FastMap::default();
    // Only visit lines with a casing override. Index once per block so
    // adjacent text nodes and nested inlines share the same line boundary.
    let collect = |lines: &mut FastMap<LayoutNodeId, crate::text_runs::OnLine<'a>>, node| {
        if !styles.elements.get(&node).is_some_and(crate::cssom_view_js::has_text_transform_pseudo) { return; }
        let Some(index) = tree.index_of(layout_id(node)) else { return };
        let Some(first) = tree.nodes[index].lines.first() else { return };
        for (i, item) in first.items.iter().enumerate() {
            let LineItem::Text(t) = item else { continue };
            let Some(id) = t.node else { continue };
            let ((owner, _), items) = lines.entry(id).or_insert_with(|| ((index, 0), Vec::new()));
            if *owner == index { items.push((i, t)); }
        }
    };
    for node in std::iter::once(root).chain(dom.ancestors(root)) { collect(&mut lines, node); }
    let main_document = h.owner_document(root) == h.page.doc;
    let mut out = TransformedText::new(starts_at_word_boundary(h, styles, root));
    let mut seen_row = false;
    let open = |node: NodeId, in_select: bool, seen_row: &mut bool| {
        let el = dom.element_data(node)?;
        // The layout pass treats a drop-down as a replaced box. Its options
        // and their descendants still participate in rendered text collection.
        let cached = styles.elements.get(&node);
        let uncached = if cached.is_none() && main_document {
            crate::cssom_js::element_style(h, node).map(Box::new)
        } else { None };
        let style = cached.or(uncached.as_deref());
        let display = style.map_or(Display::Inline, |s| s.box_style.display);
        if display == Display::None { return None; }
        let visible = style.is_none_or(|s| s.inherited.visibility == Visibility::Visible);
        let replaced = el.ns == Namespace::Html && (el.is_html("object")
            || crate::tree_build::is_replaced(el) && !matches!(el.tag.as_str(), "button" | "select" | "br"));
        let flow = match display {
            _ if !visible || node == root || display == Display::Contents => TextFlow::Inline,
            _ if el.is_html("p") => TextFlow::Block(2),
            Display::Block | Display::FlowRoot | Display::ListItem | Display::Flex | Display::Grid
                | Display::Table | Display::TableCaption => TextFlow::Block(1),
            Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::InlineTable => TextFlow::Atomic,
            _ if replaced => TextFlow::Atomic,
            _ => TextFlow::Inline,
        };
        let closed = el.is_html("details") && !dom.has_attr(node, "open");
        let next = if replaced || el.is_html("br") || el.is_html("noscript") || skips_text(h, node) || dom.has_assigned_nodes(node)
            || el.ns == Namespace::Svg && matches!(el.tag.as_str(), "defs" | "symbol" | "stop") {
            None
        } else if closed {
            dom.children(node).find(|&n| dom.is_element(n, Namespace::Html, "summary"))
        } else {
            dom.first_child(node)
        };
        let outer_row = matches!(display, Display::Table | Display::InlineTable).then(|| std::mem::take(seen_row));
        let in_select = el.is_html("select") || in_select && !el.is_html("option");
        Some(TextBox { node, next, uncached, display, flow, visible, closed, in_select, has_cell: false, outer_row })
    };
    let Some(first) = open(root, false, &mut seen_row) else { return dom.text_content(root) };
    let mut stack = vec![first];
    while let Some(parent) = stack.last_mut() {
        let Some(child) = parent.next else {
            match parent.flow {
                TextFlow::Block(count) => out.boundary(count),
                TextFlow::Atomic => {
                    out.pending_space = false;
                    out.line_has_content = true;
                }
                TextFlow::Inline => {}
            }
            if let Some(previous) = parent.outer_row { seen_row = previous; }
            stack.pop();
            continue;
        };
        parent.next = if parent.closed { None } else { dom.next_sibling(child) };
        if dom.shadow_root(parent.node).is_some() && dom.assigned_slot(child).is_none() { continue; }
        match dom.node(child).map(|n| &n.data) {
            Some(NodeData::Element(el)) => {
                let Some(frame) = open(child, parent.in_select, &mut seen_row) else { continue };
                if el.is_html("br") {
                    if frame.visible { out.separator('\n'); }
                    continue;
                }
                if frame.display == Display::TableRow {
                    if seen_row { out.separator('\n'); }
                    seen_row = true;
                }
                if frame.display == Display::TableCell {
                    if parent.has_cell { out.separator('\t'); }
                    parent.has_cell = true;
                }
                match frame.flow {
                    TextFlow::Block(count) => out.boundary(count),
                    TextFlow::Atomic => out.start_atomic(),
                    TextFlow::Inline => {}
                }
                collect(&mut lines, child);
                stack.push(frame);
            }
            Some(NodeData::Text(text)) => {
                if parent.in_select || !parent.visible { continue; }
                if matches!(parent.display, Display::Table | Display::InlineTable | Display::TableRow
                    | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup)
                    && text.bytes().all(|c| c.is_ascii_whitespace()) { continue; }
                let style = styles.elements.get(&parent.node).or(parent.uncached.as_deref());
                let collapse = style.is_none_or(|s| s.inherited.white_space.collapses_spaces());
                let single = || single_character(dom, parent.node);
                let start = match (style, lines.remove(&layout_id(child))) {
                    (Some(style), Some(line)) => out.append_first_line(tree, line, text, style, &single),
                    _ => 0,
                };
                out.append(&text[start..], style, collapse, single);
            }
            _ => {}
        }
    }
    out.text
}

pub(crate) fn selection_to_string_transformed(h: &WebHost, r: LiveRange) -> String {
    let dom = &h.page.dom;
    if r.start == r.end || !same_tree(dom, r.start.node, r.end.node) {
        return String::new();
    }
    let styles = h.holder_styles(r.start.node).unwrap_or(&h.styles);
    let mut out = TransformedText::new(true);
    for_each_text(dom, r, |node, text| {
        let parent = dom.parent(node);
        let style = parent.and_then(|p| styles.elements.get(&p));
        if !style.is_some_and(|s| s.box_style.display == Display::None) {
            out.append(text, style, false, || parent.is_some_and(|p| single_character(dom, p)));
        }
    });
    out.text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ranges::Point;
    use std::sync::Arc;

    #[test]
    fn text_walk_clips_utf16_boundaries_and_stops_before_the_next_child() {
        let (mut dom, doc) = makepad_web_dom::Dom::new_document();
        let root = dom.create_element(Namespace::Html, "div");
        let span = dom.create_element(Namespace::Html, "span");
        let left = dom.create_text("x😀y");
        let right = dom.create_text("ab");
        let comment = dom.create_comment("skipped");
        for (parent, child) in [(doc, root), (root, span), (span, left), (root, comment), (root, right)] {
            dom.append_child(parent, child).unwrap();
        }
        let read = |from, start, to, end| {
            let r = LiveRange { start: Point::new(from, start), end: Point::new(to, end) };
            let mut out = String::new();
            for_each_text(&dom, r, |_, text| out.push_str(text));
            out
        };
        assert_eq!(read(left, 1, left, 3), "😀");
        assert_eq!(read(left, 2, right, 1), "\u{fffd}ya");
        assert_eq!(read(root, 0, root, 1), "x😀y");
        assert_eq!(read(span, 1, root, 2), "");
        assert_eq!(read(comment, 2, root, 3), "ab");
    }

    #[test]
    fn transforms_carry_word_and_space_state_across_text_runs() {
        let mut out = TransformedText::new(true);
        let mut style = ComputedStyle::default();
        Arc::make_mut(&mut style.inherited).text_transform = TextTransform::Capitalize;
        out.append(" hello'", Some(&style), true, || unreachable!());
        out.append("s\t  ა test ", Some(&style), true, || unreachable!());
        let inherited = Arc::make_mut(&mut style.inherited);
        inherited.text_transform = TextTransform::Uppercase;
        Arc::make_mut(inherited.ext.get_or_insert_with(Default::default)).text_transform_css = Some("full-width full-size-kana".into());
        out.append("ß ぁ", Some(&style), true, || unreachable!());
        assert_eq!(out.text, "Hello's ა Test　ＳＳ　あ");
    }
}
