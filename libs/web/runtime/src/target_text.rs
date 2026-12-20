#![forbid(unsafe_code)]
//! Text directives in an address, `#fragment:~:text=prefix-,start,end,-suffix`: the text they
//! find is the page's `::target-text`, and the first of it what the address leads to.
//!
//! Cost: one pass over the rendered text of the document when an address with a text directive is
//! followed, and nothing for any other.
use crate::js_host::WebHost;
use crate::ranges::{common, LiveRange, Point};
use crate::session::percent_decoded;
use makepad_web_css::{Display, Visibility};
use makepad_web_dom::{Namespace, NodeId};
use std::ops::Range;

/// The fragment of an address and the directives after it.
pub(crate) fn split(fragment: &str) -> (&str, Option<&str>) {
    fragment.split_once(":~:").map_or((fragment, None), |(id, directives)| (id, Some(directives)))
}

/// One `text=` directive, its parts folded as [`Text`] is.
struct Directive { prefix: Option<Vec<char>>, start: Vec<char>, end: Option<Vec<char>>, suffix: Option<Vec<char>> }

impl Directive {
    fn parse(value: &str) -> Option<Self> {
        let mut parts: Vec<&str> = value.split(',').collect();
        let prefix = parts.first()?.strip_suffix('-');
        if prefix.is_some() { parts.remove(0); }
        let suffix = parts.last()?.strip_prefix('-');
        if suffix.is_some() { parts.pop(); }
        let part = |text: &str| {
            let mut out = Vec::new();
            for c in percent_decoded(text).chars() { fold(c, |c| if c != ' ' || out.last() != Some(&' ') { out.push(c) }); }
            (!out.is_empty()).then_some(out)
        };
        let (start, end) = match parts[..] { [start] => (start, None), [start, end] => (start, Some(end)), _ => return None };
        Some(Self { prefix: prefix.and_then(part), start: part(start)?, end: end.and_then(part), suffix: suffix.and_then(part) })
    }
}

/// `c` as it is compared: without its case, and white space as a space.
fn fold(c: char, out: impl FnMut(char)) {
    if c.is_whitespace() { [' '].into_iter().for_each(out) } else { c.to_lowercase().for_each(out) }
}

/// Between two blocks, where no match goes on.
const BREAK: char = '\n';

/// The text of a document as it is searched, a run of white space as one space.
#[derive(Default)]
struct Text {
    chars: Vec<char>,
    /// The node each is from, and its UTF-16 units there.
    from: Vec<(NodeId, Range<usize>)>,
}

impl Text {
    fn add(&mut self, node: NodeId, data: &str) {
        let mut at = 0;
        for c in data.chars() {
            let units = at..at + c.len_utf16();
            at = units.end;
            fold(c, |c| if c != ' ' || self.chars.last() != Some(&' ') {
                self.chars.push(c);
                self.from.push((node, units.clone()));
            });
        }
    }

    fn end_block(&mut self, node: NodeId) {
        if self.chars.last().is_some_and(|&c| c != BREAK) {
            self.chars.push(BREAK);
            self.from.push((node, 0..0));
        }
    }

    /// Whether no word goes on across the boundary before `at`.
    fn bounded(&self, at: usize) -> bool {
        let word = |c: char| c.is_alphanumeric() || c == '_';
        // Scripts that put no space between words.
        let unspaced = |c: char| matches!(c, '\u{E00}'..='\u{EFF}' | '\u{1000}'..='\u{109F}' | '\u{1780}'..='\u{17FF}'
            | '\u{2E80}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{3FFFF}');
        let (Some(&before), Some(&after)) = (at.checked_sub(1).and_then(|i| self.chars.get(i)), self.chars.get(at)) else { return true };
        !word(before) || !word(after) || unspaced(before) || unspaced(after)
    }

    /// Where `what` ends when it stands at `at`.
    fn stands(&self, what: &[char], at: usize, whole: bool) -> Option<usize> {
        let end = at + what.len();
        (self.chars.get(at..end)? == what && (!whole || self.bounded(end))).then_some(end)
    }

    /// The first `what` from `from` on that begins with a word.
    fn next(&self, what: &[char], from: usize, whole: bool) -> Option<Range<usize>> {
        (from..self.chars.len()).find_map(|at| Some(at..self.stands(what, at, whole).filter(|_| self.bounded(at))?))
    }

    fn after_space(&self, at: usize) -> usize {
        at + self.chars[at..].iter().take_while(|c| c.is_whitespace()).count()
    }

    /// The first text `d` stands for.
    fn find(&self, d: &Directive) -> Option<Range<usize>> {
        let whole = d.end.is_some() || d.suffix.is_none();
        let mut from = 0;
        loop {
            let found = match &d.prefix {
                Some(prefix) => {
                    let before = self.next(prefix, from, false)?;
                    from = before.start + 1;
                    let at = self.after_space(before.end);
                    let Some(end) = self.stands(&d.start, at, whole) else { continue };
                    at..end
                }
                None => {
                    let found = self.next(&d.start, from, whole)?;
                    from = found.start + 1;
                    found
                }
            };
            let mut end = found.end;
            loop {
                if let Some(last) = &d.end { end = self.next(last, end, d.suffix.is_none())?.end; }
                let Some(suffix) = &d.suffix else { return Some(found.start..end) };
                if self.stands(suffix, self.after_space(end), true).is_some() { return Some(found.start..end); }
                if d.end.is_none() { break; }
            }
        }
    }

    fn range(&self, found: Range<usize>) -> LiveRange {
        let ((first, start), (last, end)) = (&self.from[found.start], &self.from[found.end - 1]);
        LiveRange { start: Point::new(*first, start.start), end: Point::new(*last, end.end) }
    }
}

enum Step { Node(NodeId, bool), EndBlock(NodeId) }

impl WebHost {
    /// The rendered text of `doc`.
    fn searched_text(&self, doc: NodeId) -> Text {
        let dom = &self.page.dom;
        let mut text = Text::default();
        let Some(styles) = self.holder_styles(doc) else { return text };
        let mut next = vec![Step::Node(doc, true)];
        while let Some(step) = next.pop() {
            let (node, mut visible) = match step {
                Step::Node(node, visible) => (node, visible),
                Step::EndBlock(node) => { text.end_block(node); continue; }
            };
            if let Some(element) = dom.element_data(node) {
                let Some(style) = styles.elements.get(&node) else { continue };
                // What these hold is not shown as it is.
                let opaque = element.ns == Namespace::Html
                    && matches!(&*element.tag, "select" | "textarea" | "video" | "audio" | "canvas" | "object" | "iframe");
                let display = style.box_style.display;
                if opaque || display == Display::None { continue; }
                visible = style.inherited.visibility == Visibility::Visible;
                if !display.is_inline_level() && display != Display::Contents || dom.is_element(node, Namespace::Html, "br") {
                    text.end_block(node);
                    next.push(Step::EndBlock(node));
                }
            } else if dom.node(node).is_some_and(|n| n.is_text()) {
                if visible { text.add(node, dom.character_data(node).unwrap_or_default()); }
                continue;
            }
            next.extend(dom.flat_children(node).into_iter().rev().map(|child| Step::Node(child, visible)));
        }
        text
    }

    /// Makes the text `directives` find in `doc` its target text, and answers with the element
    /// around the first of it.
    pub(crate) fn show_target_text(&mut self, doc: NodeId, directives: Option<&str>) -> Option<NodeId> {
        let wanted: Vec<Directive> = directives.into_iter().flat_map(|d| d.split('&'))
            .filter_map(|d| Directive::parse(d.strip_prefix("text=")?)).collect();
        for id in self.sub.highlights.target_text.remove(&doc).unwrap_or_default() { self.ranges.remove(&id); }
        if wanted.is_empty() { return None; }
        let text = self.searched_text(doc);
        let found: Vec<LiveRange> = wanted.iter().filter_map(|d| Some(text.range(text.find(d)?))).collect();
        let first = *found.first()?;
        // Live ones, which follow their text and keep its nodes.
        let ids = found.into_iter().map(|range| { let id = self.fresh_id(); self.ranges.insert(id, range); id }).collect();
        self.sub.highlights.target_text.insert(doc, ids);
        let dom = &self.page.dom;
        std::iter::successors(Some(common(dom, first.start.node, first.end.node)), |&n| dom.parent(n)).find(|&n| dom.element_data(n).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(blocks: &[&str], directive: &str) -> Option<String> {
        let (mut text, node) = (Text::default(), NodeId(std::num::NonZeroU32::MIN));
        for block in blocks {
            text.add(node, block);
            text.end_block(node);
        }
        text.find(&Directive::parse(directive)?).map(|r| text.chars[r].iter().collect())
    }

    #[test]
    fn a_directive_finds_whole_words_in_their_context() {
        let page = ["The cat  sat on\u{a0}the mat.", "A category of cats", "the end"];
        for (directive, expected) in [
            ("cat", Some("cat")), ("CAT%20Sat", Some("cat sat")), ("on%20the", Some("on the")), ("cate", None), ("at", None),
            ("cats,the", Some("cats\nthe")), ("the-,mat", Some("mat")), ("the-,sat", None), ("the,-end", Some("the")),
            ("of-,cats,-the", Some("cats")), ("the,mat,-a", None), ("the,the,-end", Some("the cat sat on the mat.\na category of cats\nthe")),
            ("mat.%20a", None), ("", None), ("a,b,c", None), ("-,-", None),
        ] {
            assert_eq!(found(&page, directive).as_deref(), expected, "{directive}");
        }
        assert_eq!(found(&["日本語の文"], "語").as_deref(), Some("語"));
        assert_eq!(split("a:~:text=b"), ("a", Some("text=b")));
        assert_eq!(split("a"), ("a", None));
    }
}
