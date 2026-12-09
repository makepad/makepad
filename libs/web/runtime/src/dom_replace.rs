//! Atomic DOM tree replacement and transient-observer-aware detachment helpers
//! per WHATWG DOM §4.2.3 & §4.3.2.
use crate::custom_elements_js::{inserted, removing};
use crate::dom_bindings::{check_insert_depth, validate_insert};
use crate::js_host::WebHost;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_web_dom::{NodeData, NodeId};

fn clear_focus_in(h: &mut WebHost, subtree: NodeId) {
    if h.input.focus.is_some_and(|f| h.page.dom.contains(subtree, f)) {
        if let Some(old) = h.input.focus.take() {
            crate::hover_fast::clear_focus_pseudo(h, old);
            h.dirty.style = true;
        }
    }
}

/// Takes `node` out of its parent, running removal hooks and attaching
/// transient mutation observers for observed subtrees.
pub(crate) fn detach(h: &mut WebHost, node: NodeId) {
    let owner = h.owner_document(node);
    h.set_owner(node, owner);
    crate::traversal::removing(h, node);
    crate::ranges::removing(h, node);
    crate::frames::disconnected_subtree(h, node);
    removing(h, node);
    clear_focus_in(h, node);
    if let Some(old_parent) = h.page.dom.parent(node) {
        crate::observers_js::note_removal_for_transient(h, node, old_parent);
    }
    h.page.dom.detach_with_transient(node);
    h.detached_roots.insert(node);
    crate::style_patch::prune_cached_styles(h, node, true, true);
}

fn finish_inserted(h: &mut WebHost, parent: NodeId, moved: &[NodeId], run_scripts: bool) {
    if let Some(&first) = moved.first() {
        crate::ranges::inserted(h, parent, first, moved.len());
    }
    if run_scripts
        && h.is_in_active_doc(parent)
        && h.page.dom.element_data(parent).is_some_and(|e| {
            crate::scripts::is_script_el(e) && !e.parser_inserted && !e.already_started
        })
    {
        crate::scripts::script_connected(h, parent);
    }
    for &c in moved {
        h.detached_roots.remove(&c);
        if h.page.dom.node(c).is_none() {
            continue;
        }
        inserted(h, c);
        if h.is_in_active_doc(c) {
            if run_scripts {
                let mut items = Vec::new();
                let mut stack = vec![c];
                while let Some(cur) = stack.pop() {
                    if let Some(e) = h.page.dom.element_data(cur) {
                        if e.is_html("iframe") || e.is_html("frame") { items.push((cur, true)); }
                        else if crate::scripts::is_script_el(e) && !e.parser_inserted && !e.already_started { items.push((cur, false)); }
                    }
                    let mut ch: Vec<NodeId> = h.page.dom.children(cur).collect();
                    if let Some(sr) = h.page.dom.shadow_root(cur) { ch.push(sr); }
                    for n in ch.into_iter().rev() { stack.push(n); }
                }
                for (n, is_iframe) in items {
                    if is_iframe {
                        h.frames.discovered.insert(n);
                        h.frames.pending_setup.insert(n);
                        h.inline_scripts.push(n);
                        h.actions.push(crate::js_host::HostAction::FrameNavigate(n));
                    } else {
                        crate::scripts::script_connected(h, n);
                    }
                }
            } else {
                crate::frames::connected_subtree(h, c);
            }
        }
    }
    if run_scripts {
        crate::scripts::script_connected(h, parent);
    }
}

/// Atomic `replace_child` (`Node.replaceChild`, `ChildNode.replaceWith`, `outerHTML`).
pub(crate) fn replace(
    vm: &mut Vm,
    h: &mut WebHost,
    parent: NodeId,
    child: NodeId,
    old: NodeId,
) -> JsResult<()> {
    replace_impl(vm, h, parent, child, old, true)
}

pub(crate) fn replace_markup(
    vm: &mut Vm,
    h: &mut WebHost,
    parent: NodeId,
    fragment: NodeId,
    old: NodeId,
) -> JsResult<Vec<NodeId>> {
    let kids: Vec<NodeId> = h.page.dom.children(fragment).collect();
    replace_impl(vm, h, parent, fragment, old, false)?;
    Ok(kids)
}

fn replace_impl(
    vm: &mut Vm,
    h: &mut WebHost,
    parent: NodeId,
    child: NodeId,
    old: NodeId,
    run_scripts: bool,
) -> JsResult<()> {
    validate_insert(vm, h, parent, child, Some(old), Some(old))?;
    check_insert_depth(vm, &h.page.dom, parent, child, Some(old))?;
    let moved = if h.page.dom.node(child).is_some_and(|n| n.is_fragment()) {
        h.page.dom.children(child).collect::<Vec<_>>()
    } else {
        vec![child]
    };
    let moved_was_connected: Vec<bool> = moved.iter().map(|&n| h.is_in_active_doc(n)).collect();
    let queued = (h.custom_elements.reactions.len(), h.shadow.pending_slotchanges.len());
    for &n in moved.iter().rev() {
        if let Some(old_p) = h.page.dom.parent(n) {
            if !h.ranges.is_empty() || !h.traversals.is_empty() {
                crate::traversal::removing(h, n);
                crate::ranges::removing(h, n);
            }
            clear_focus_in(h, n);
            crate::observers_js::note_removal_for_transient(h, n, old_p);
            h.page.dom.attach_transient_observers(n, old_p);
        }
    }
    if old != child {
        let owner = h.owner_document(old);
        h.set_owner(old, owner);
        crate::traversal::removing(h, old);
        crate::ranges::removing(h, old);
        crate::frames::disconnected_subtree(h, old);
        clear_focus_in(h, old);
        crate::observers_js::note_removal_for_transient(h, old, parent);
        h.page.dom.attach_transient_observers(old, parent);
    }
    removing(h, child);
    if old != child {
        removing(h, old);
    }
    if let Err(err) = h.page.dom.replace_child(parent, child, old) {
        h.custom_elements.reactions.truncate(queued.0);
        h.shadow.pending_slotchanges.truncate(queued.1);
        return Err(h.dom_exception(vm, &err.to_string(), "Invalid tree replacement"));
    }
    if old != child {
        h.detached_roots.insert(old);
        crate::style_patch::prune_cached_styles(h, old, true, true);
    }
    if !h.is_in_active_doc(parent) {
        for (&c, &was_connected) in moved.iter().zip(&moved_was_connected) {
            if was_connected {
                crate::style_patch::prune_cached_styles(h, c, true, true);
            }
        }
    }
    finish_inserted(h, parent, &moved, run_scripts);
    Ok(())
}

fn validate_replace_all(vm: &mut Vm, h: &WebHost, parent: NodeId, replacement: Option<NodeId>) -> JsResult<()> {
    let invalid = |vm: &mut Vm| h.dom_exception(vm, "HierarchyRequestError", "Invalid tree insertion");
    if h.attrs.nodes.contains_key(&parent) {
        return Err(invalid(vm));
    }
    let dom = &h.page.dom;
    let parent_node = dom.node(parent).ok_or_else(|| invalid(vm))?;
    let parent_is_doc = match parent_node.data {
        NodeData::Document { .. } => true,
        NodeData::Element(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot { .. } => false,
        _ => return Err(invalid(vm)),
    };
    let Some(child) = replacement else {
        return Ok(());
    };
    if h.attrs.nodes.contains_key(&child) {
        return Err(invalid(vm));
    }
    let mut at = Some(parent);
    while let Some(n) = at {
        if n == child {
            return Err(invalid(vm));
        }
        let node = dom.node(n).ok_or_else(|| invalid(vm))?;
        at = node.parent.or(match node.data {
            NodeData::Fragment { host } => host,
            NodeData::ShadowRoot { host, .. } => Some(host),
            _ => None,
        });
    }
    let inserted = dom.node(child).ok_or_else(|| invalid(vm))?;
    if inserted.is_document() || inserted.is_shadow_root() {
        return Err(invalid(vm));
    }
    let is_doctype = |n| matches!(dom.node(n).unwrap().data, NodeData::Doctype(_));
    if !parent_is_doc {
        return if is_doctype(child) { Err(invalid(vm)) } else { Ok(()) };
    }
    let mut elements = 0usize;
    let mut doctypes = 0usize;
    let mut check = |c| {
        let v = dom.node(c).unwrap();
        if v.is_text() {
            return false;
        }
        elements += usize::from(v.is_element());
        doctypes += usize::from(is_doctype(c));
        !(is_doctype(c) && elements > 0)
    };
    if inserted.is_fragment() {
        if !dom.children(child).all(&mut check) {
            return Err(invalid(vm));
        }
    } else if !check(child) {
        return Err(invalid(vm));
    }
    if elements > 1 || doctypes > 1 {
        return Err(invalid(vm));
    }
    check_insert_depth(vm, dom, parent, child, None)
}

/// Atomic `replace_all` (`textContent`, `innerHTML`, `setHTMLUnsafe`, `replaceChildren`).
pub(crate) fn replace_all_nodes(
    vm: &mut Vm,
    h: &mut WebHost,
    parent: NodeId,
    replacement: Option<NodeId>,
    run_scripts: bool,
) -> JsResult<Vec<NodeId>> {
    validate_replace_all(vm, h, parent, replacement)?;
    let existing: Vec<NodeId> = h.page.dom.children(parent).collect();
    let moved: Vec<NodeId> = match replacement {
        None => Vec::new(),
        Some(node) if h.page.dom.node(node).is_some_and(|n| n.is_fragment()) => {
            h.page.dom.children(node).collect()
        }
        Some(node) => vec![node],
    };
    let moved_was_connected: Vec<bool> = moved.iter().map(|&n| h.is_in_active_doc(n)).collect();
    let queued = (h.custom_elements.reactions.len(), h.shadow.pending_slotchanges.len());
    for &old in &existing {
        let owner = h.owner_document(old);
        h.set_owner(old, owner);
        crate::traversal::removing(h, old);
        crate::ranges::removing(h, old);
        if !moved.contains(&old) {
            crate::frames::disconnected_subtree(h, old);
        }
        clear_focus_in(h, old);
        crate::observers_js::note_removal_for_transient(h, old, parent);
        h.page.dom.attach_transient_observers(old, parent);
        removing(h, old);
    }
    for &n in moved.iter().rev() {
        if let Some(old_p) = h.page.dom.parent(n).filter(|&p| p != parent) {
            if !h.ranges.is_empty() || !h.traversals.is_empty() {
                crate::traversal::removing(h, n);
                crate::ranges::removing(h, n);
            }
            clear_focus_in(h, n);
            crate::observers_js::note_removal_for_transient(h, n, old_p);
            h.page.dom.attach_transient_observers(n, old_p);
            removing(h, n);
        }
    }
    if let Err(err) = h.page.dom.replace_all(parent, replacement) {
        h.custom_elements.reactions.truncate(queued.0);
        h.shadow.pending_slotchanges.truncate(queued.1);
        return Err(h.dom_exception(vm, &err.to_string(), "Invalid tree replacement"));
    }
    for old in existing {
        if !moved.contains(&old) {
            h.detached_roots.insert(old);
            crate::style_patch::prune_cached_styles(h, old, true, true);
        }
    }
    if !h.is_in_active_doc(parent) {
        for (&c, &was_connected) in moved.iter().zip(&moved_was_connected) {
            if was_connected {
                crate::style_patch::prune_cached_styles(h, c, true, true);
            }
        }
    }
    finish_inserted(h, parent, &moved, run_scripts);
    Ok(moved)
}
