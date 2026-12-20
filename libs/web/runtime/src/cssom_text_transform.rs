#![forbid(unsafe_code)]
//! CSS Text 3 & MathML Core `text-transform` for `HTMLElement.innerText` and `Selection.toString()`.
use super::*;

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
}

impl TransformedText {
    fn new(capitalize: bool) -> Self {
        Self { text: String::new(), capitalize, pending_space: false }
    }

    /// Whitespace collapses for innerText only. Case expansion comes before width and kana mapping.
    fn append(&mut self, text: &str, style: Option<&ComputedStyle>, collapse: bool, single: impl FnOnce() -> bool) {
        let case = style.map_or(TextTransform::None, |s| s.inherited.text_transform);
        let extra = style.and_then(|s| s.inherited.ext.as_ref()?.text_transform_css.as_deref()).unwrap_or("");
        let math = extra == "math-auto";
        let italic = math && single();
        let width = extra.split_ascii_whitespace().any(|w| w == "full-width");
        let kana = extra.split_ascii_whitespace().any(|w| w == "full-size-kana");
        if !collapse && self.pending_space {
            self.text.push(' ');
            self.pending_space = false;
        }
        let mut has_text = !self.text.is_empty();
        let mut emit = |ch: char| {
            if math {
                self.text.push(if italic { to_math_auto_italic(ch) } else { ch });
                return;
            }
            let mut push = |c| {
                let c = if kana { to_full_size_kana(c) } else { c };
                self.text.push(if width { to_fullwidth(c) } else { c });
            };
            let word = ch.is_alphanumeric();
            match case {
                TextTransform::Uppercase if is_georgian_mkhedruli(ch) => push(char::from_u32(ch as u32 + 0x0BC0).unwrap_or(ch)),
                TextTransform::Lowercase if is_georgian_mtavruli(ch) => push(char::from_u32(ch as u32 - 0x0BC0).unwrap_or(ch)),
                TextTransform::Uppercase => ch.to_uppercase().for_each(push),
                TextTransform::Lowercase => ch.to_lowercase().for_each(push),
                // Georgian Mkhedruli stays unchanged in titlecase.
                TextTransform::Capitalize if self.capitalize && word && !is_georgian_mkhedruli(ch) => ch.to_uppercase().for_each(push),
                _ => push(ch),
            }
            if word {
                self.capitalize = false;
            } else if !is_word_connector(ch) {
                self.capitalize = true;
            }
        };
        for ch in text.chars() {
            if collapse && ch.is_ascii_whitespace() {
                self.pending_space |= has_text;
                continue;
            }
            if self.pending_space {
                emit(' ');
                self.pending_space = false;
            }
            emit(ch);
            has_text = true;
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

pub(crate) fn inner_text_transformed(h: &WebHost, root: NodeId) -> String {
    if skips_text(h, root) { return String::new(); }
    let dom = &h.page.dom;
    let styles = h.holder_styles(root).unwrap_or(&h.styles);
    let mut out = TransformedText::new(starts_at_word_boundary(h, styles, root));
    let mut stack = vec![(root, dom.children(root))];
    while let Some((parent, children)) = stack.last_mut() {
        let Some(child) = children.next() else {
            stack.pop();
            continue;
        };
        match dom.node(child).map(|n| &n.data) {
            Some(NodeData::Element(el)) => {
                if styles.elements.get(&child).is_some_and(|s| s.box_style.display == Display::None) {
                    continue;
                }
                if el.ns == Namespace::Html && el.tag == "br" {
                    out.pending_space = false;
                    out.text.push('\n');
                    out.capitalize = true;
                } else if !skips_text(h, child) {
                    stack.push((child, dom.children(child)));
                }
            }
            Some(NodeData::Text(text)) => {
                let style = styles.elements.get(parent);
                let collapse = style.is_none_or(|s| !s.inherited.white_space.preserves_newlines());
                out.append(text, style, collapse, || single_character(dom, *parent));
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
