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

fn push_uppercase(out: &mut String, ch: char) {
    if is_georgian_mkhedruli(ch) {
        if let Some(m) = char::from_u32(ch as u32 + 0x0BC0) {
            out.push(m);
            return;
        }
    }
    out.extend(ch.to_uppercase());
}

fn push_lowercase(out: &mut String, ch: char) {
    if is_georgian_mtavruli(ch) {
        if let Some(m) = char::from_u32(ch as u32 - 0x0BC0) {
            out.push(m);
            return;
        }
    }
    out.extend(ch.to_lowercase());
}

fn apply_transform(out: &mut String, text: &str, style: Option<&ComputedStyle>, cap: &mut bool, single_char_elem: bool) {
    let Some(style) = style else {
        for ch in text.chars() {
            out.push(ch);
            if ch.is_alphanumeric() {
                *cap = false;
            } else if !is_word_connector(ch) {
                *cap = true;
            }
        }
        return;
    };
    let extra = style
        .inherited
        .ext
        .as_ref()
        .and_then(|e| e.text_transform_css.as_deref())
        .unwrap_or("");
    if extra == "math-auto" {
        if single_char_elem {
            for ch in text.chars() {
                out.push(to_math_auto_italic(ch));
            }
            return;
        }
        out.push_str(text);
        return;
    }
    let fw = extra.split_ascii_whitespace().any(|w| w == "full-width");
    let fsk = extra.split_ascii_whitespace().any(|w| w == "full-size-kana");
    let start = out.len();
    for ch in text.chars() {
        match style.inherited.text_transform {
            TextTransform::Uppercase => push_uppercase(out, ch),
            TextTransform::Lowercase => push_lowercase(out, ch),
            TextTransform::Capitalize => {
                if *cap && ch.is_alphanumeric() {
                    // Georgian Mkhedruli has no Unicode titlecase mapping (stays unchanged).
                    if is_georgian_mkhedruli(ch) {
                        out.push(ch);
                    } else {
                        out.extend(ch.to_uppercase());
                    }
                    *cap = false;
                } else {
                    out.push(ch);
                    if ch.is_alphanumeric() {
                        *cap = false;
                    } else if !is_word_connector(ch) {
                        *cap = true;
                    }
                }
            }
            TextTransform::None => out.push(ch),
        }
        if style.inherited.text_transform != TextTransform::Capitalize {
            if ch.is_alphanumeric() {
                *cap = false;
            } else if !is_word_connector(ch) {
                *cap = true;
            }
        }
    }
    if fw || fsk {
        let mapped: String = out[start..]
            .chars()
            .map(|c| {
                let c = if fsk { to_full_size_kana(c) } else { c };
                if fw { to_fullwidth(c) } else { c }
            })
            .collect();
        out.truncate(start);
        out.push_str(&mapped);
    }
}

/// Determines whether inline element `n` starts at a word boundary by checking
/// the last character of preceding text inside its nearest non-inline ancestor.
fn starts_at_word_boundary(h: &WebHost, n: NodeId) -> bool {
    if !h.styles.elements.get(&n).is_some_and(|s| s.box_style.display == Display::Inline) {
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
        if !h.styles.elements.get(&parent).is_some_and(|s| s.box_style.display == Display::Inline) {
            break;
        }
        cur = parent;
    }
    true
}

fn collapses_ws(style: Option<&ComputedStyle>) -> bool {
    style.is_none_or(|s| matches!(s.inherited.white_space, WhiteSpace::Normal | WhiteSpace::NoWrap))
}

pub(crate) fn inner_text_transformed(h: &WebHost, root: NodeId) -> String {
    fn walk(h: &WebHost, node: NodeId, out: &mut String, cap: &mut bool, pending_space: &mut bool) {
        let parent_style = h.styles.elements.get(&node);
        let single_char = h.page.dom.text_content(node).chars().count() == 1;
        let mut c = h.page.dom.first_child(node);
        while let Some(child) = c {
            c = h.page.dom.next_sibling(child);
            if let Some(el) = h.page.dom.element_data(child) {
                if h.styles.elements.get(&child).is_some_and(|s| s.box_style.display == Display::None) {
                    continue;
                }
                if el.ns == Namespace::Html && el.tag == "br" {
                    *pending_space = false;
                    out.push('\n');
                    *cap = true;
                    continue;
                }
                walk(h, child, out, cap, pending_space);
            } else if let Some(NodeData::Text(text)) = h.page.dom.node(child).map(|d| &d.data) {
                if collapses_ws(parent_style) {
                    let mut collapsed = String::with_capacity(text.len());
                    for ch in text.chars() {
                        if matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0C') {
                            if !out.is_empty() || !collapsed.is_empty() {
                                *pending_space = true;
                            }
                        } else {
                            if *pending_space {
                                collapsed.push(' ');
                                *pending_space = false;
                            }
                            collapsed.push(ch);
                        }
                    }
                    apply_transform(out, &collapsed, parent_style, cap, single_char);
                } else {
                    if *pending_space {
                        out.push(' ');
                        *pending_space = false;
                    }
                    apply_transform(out, text, parent_style, cap, single_char);
                }
            }
        }
    }
    let mut out = String::new();
    let mut cap = starts_at_word_boundary(h, root);
    let mut pending_space = false;
    walk(h, root, &mut out, &mut cap, &mut pending_space);
    out
}

fn utf16_slice(data: &str, start: usize, end: usize) -> String {
    String::from_utf16_lossy(
        &data
            .encode_utf16()
            .skip(start)
            .take(end.saturating_sub(start))
            .collect::<Vec<_>>(),
    )
}

pub(crate) fn selection_to_string_transformed(h: &WebHost, r: LiveRange) -> String {
    let dom = &h.page.dom;
    if r.start == r.end || !same_tree(dom, r.start.node, r.end.node) {
        return String::new();
    }
    let mut out = String::new();
    let mut cap = true;
    let emit = |h: &WebHost, text_node: NodeId, text: &str, out: &mut String, cap: &mut bool| {
        let parent = h.page.dom.parent(text_node);
        let style = parent.and_then(|p| h.styles.elements.get(&p));
        if parent.is_some_and(|p| h.styles.elements.get(&p).is_some_and(|s| s.box_style.display == Display::None)) {
            return;
        }
        let single_char = parent.is_some_and(|p| h.page.dom.text_content(p).chars().count() == 1);
        apply_transform(out, text, style, cap, single_char);
    };
    if r.start.node == r.end.node {
        if let Some(NodeData::Text(t)) = dom.node(r.start.node).map(|d| &d.data) {
            emit(h, r.start.node, &utf16_slice(t, r.start.offset, r.end.offset), &mut out, &mut cap);
            return out;
        }
    }
    let root = crate::ranges::common(dom, r.start.node, r.end.node);
    for n in std::iter::once(root).chain(dom.descendants(root)) {
        if n == root && !dom.node(n).is_some_and(|d| d.is_text()) {
            continue;
        }
        let Some(NodeData::Text(t)) = dom.node(n).map(|d| &d.data) else { continue };
        let Some(parent) = dom.parent(n) else { continue };
        let idx = std::iter::successors(dom.prev_sibling(n), |&s| dom.prev_sibling(s)).count();
        let before_n = RangePoint::new(parent, idx);
        let after_n = RangePoint::new(parent, idx + 1);
        let total = t.encode_utf16().count();
        if n == r.start.node {
            emit(h, n, &utf16_slice(t, r.start.offset, total), &mut out, &mut cap);
        } else if n == r.end.node {
            emit(h, n, &utf16_slice(t, 0, r.end.offset), &mut out, &mut cap);
        } else if compare(dom, r.start, before_n) != Ordering::Greater
            && compare(dom, after_n, r.end) != Ordering::Greater
        {
            emit(h, n, t, &mut out, &mut cap);
        }
    }
    out
}
