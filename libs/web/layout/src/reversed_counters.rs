#![forbid(unsafe_code)]
//! A reversed counter can depend on later siblings and their pseudo-elements.
//! Resolve it on the flattened input, before anonymous boxes or reordering.

use crate::{LayoutInputNode, LayoutNodeId, MarkerInput};
use makepad_web_css::{marker_text, Content, ContentItem, CounterState, Display};
use std::cell::OnceCell;
use std::collections::HashMap;

/// Ordinary documents use the caller's generated text without another walk.
pub(crate) struct DeferredCounters<'a> {
    root: &'a LayoutInputNode,
    resolved: OnceCell<CounterText>,
}

#[derive(Default)]
struct CounterText {
    markers: HashMap<LayoutNodeId, MarkerInput>,
    text: HashMap<LayoutNodeId, String>,
}

impl<'a> DeferredCounters<'a> {
    pub fn new(root: &'a LayoutInputNode) -> Self {
        Self { root, resolved: OnceCell::new() }
    }

    pub fn resolve(&self) {
        self.resolved.get_or_init(|| {
            let mut count = CounterState::count_reversed();
            walk(self.root, 0, &mut count, &mut |_, _| {});
            let mut result = CounterText::default();
            walk(self.root, 0, &mut count.with_counted_starts(), &mut |node, state| result.generate(node, state));
            result
        });
    }

    pub fn marker(&self, id: LayoutNodeId) -> Option<&MarkerInput> {
        self.resolved.get()?.markers.get(&id)
    }

    pub fn text(&self, id: LayoutNodeId) -> Option<&str> {
        self.resolved.get()?.text.get(&id).map(String::as_str)
    }
}

fn walk(node: &LayoutInputNode, depth: u32, state: &mut CounterState, visit: &mut impl FnMut(&LayoutInputNode, &CounterState)) {
    let mut stack = vec![(node, depth, false)];
    while let Some((node, depth, leaving)) = stack.pop() {
        if leaving {
            state.leave(depth);
            continue;
        }
        let LayoutInputNode::Element { style, children, .. } = node else { continue };
        if style.box_style.display == Display::None { continue; }
        state.enter(depth, style, style.box_style.display == Display::ListItem);
        visit(node, state);
        stack.push((node, depth, true));
        stack.extend(children.iter().rev().map(|child| (child, depth + 1, false)));
    }
}

impl CounterText {
    fn generate(&mut self, node: &LayoutInputNode, state: &CounterState) {
        let LayoutInputNode::Element { id, tag, marker, style, children, .. } = node else { return };
        let generated = |content: &Content| {
            let Content::Items(items) = content else { return None };
            // Process quotes in document order even when this string needs no replacement.
            let text = state.text(items);
            items.iter().any(|i| matches!(i, ContentItem::Counter { .. } | ContentItem::Counters { .. })).then_some(text)
        };
        if let Some(marker) = marker {
            let content = marker.style.as_ref().map(|m| &m.box_style.misc.content);
            let text = match content {
                None | Some(Content::Normal) => marker_text(state.value("list-item"), style.inherited.list_style_type),
                Some(content) => generated(content),
            };
            if let Some(text) = text.filter(|t| *t != marker.text) {
                self.markers.insert(*id, MarkerInput { text, style: marker.style.clone(), from_content: marker.from_content });
            }
        }
        if matches!(tag.as_str(), "::before" | "::after") {
            if let [LayoutInputNode::Text { id, text }] = children.as_slice() {
                if let Some(value) = generated(&style.box_style.misc.content).filter(|s| s != text) {
                    self.text.insert(*id, value);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{ComputedStyle, ListStyleType};

    #[test]
    fn repeated_counter_operations_use_the_net_step_and_final_set() {
        let mut reset = ComputedStyle::default();
        reset.box_style.misc_mut().counter_reset.push(("reversed(chapter)".into(), i32::MIN));
        let mut item = ComputedStyle::default();
        let misc = item.box_style.misc_mut();
        misc.counter_increment.extend([("chapter".into(), -3), ("chapter".into(), 1)]);
        misc.counter_set.extend([("chapter".into(), 7), ("chapter".into(), 4)]);
        let mut count = CounterState::count_reversed();
        count.enter(0, &reset, false);
        count.enter(1, &item, false);
        let mut state = count.with_counted_starts();
        state.enter(0, &reset, false);
        assert_eq!(state.value("chapter"), 6);
        state.enter(1, &item, false);
        assert_eq!(state.value("chapter"), 4);
    }

    #[test]
    fn reversed_counts_cross_siblings_but_stop_at_a_set_and_skip_nested_scopes() {
        let reset = |id, children| {
            let mut style = ComputedStyle::default();
            style.box_style.misc_mut().counter_reset.push(("reversed(n)".into(), i32::MIN));
            LayoutInputNode::element(id, "div", style, children)
        };
        let item = |id, step, display, set| {
            let mut style = ComputedStyle::default();
            style.box_style.display = display;
            let misc = style.box_style.misc_mut();
            misc.content = Content::Items(vec![ContentItem::Counter { name: "n".into(), style: ListStyleType::Decimal }]);
            misc.counter_increment.push(("n".into(), step));
            if let Some(value) = set { misc.counter_set.push(("n".into(), value)); }
            LayoutInputNode::element(id, "::before", style, vec![LayoutInputNode::text(id + 1, "")])
        };
        let root = LayoutInputNode::element(0, "section", ComputedStyle::default(), vec![
            reset(1, vec![
                item(2, -2, Display::Block, None),
                item(4, -30, Display::None, None),
                reset(6, vec![item(7, -3, Display::Block, None)]),
            ]),
            item(9, -4, Display::Block, Some(8)),
            item(11, -5, Display::Block, None),
        ]);
        let counts = DeferredCounters::new(&root);
        counts.resolve();
        assert_eq!(counts.text(LayoutNodeId(3)), Some("12"));
        assert_eq!(counts.text(LayoutNodeId(8)), Some("3"));
        assert_eq!(counts.text(LayoutNodeId(10)), Some("8"));
        assert_eq!(counts.text(LayoutNodeId(12)), Some("3"));
    }
}
