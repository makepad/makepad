//! Atomic DOM tree replacement and transient-observer-aware detachment helpers
//! per WHATWG DOM §4.2.3 & §4.3.2.
use crate::custom_elements_js::{inserted, removing};
use crate::dom_bindings::{check_insert_depth, validate_change};
use crate::js_host::WebHost;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_web_dom::{ChildChange, NodeId};

fn clear_focus_in(h: &mut WebHost, subtree: NodeId) {
    if h.input.focus.is_some_and(|f| h.page.dom.contains(subtree, f)) {
        crate::hover_fast::clear_focus(h);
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
    h.page.dom.detach_with_transient(node);
    h.detached_roots.insert(node);
    crate::style_patch::prune_cached_styles(h, node, true, true);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Insertion { Insert, Replace, Markup }

pub(crate) fn connect_parent(h: &mut WebHost, parent: NodeId) {
    let Some(e) = h.page.dom.element_data(parent) else { return };
    if e.already_started || !crate::scripts::is_script_el(e) { return; }
    if e.parser_inserted {
        // DOM insertions during parsing do not contribute to the script's
        // trusted text slot. Keep any value already checked by a setter.
        h.frames.reporting.script_texts.entry(parent).or_default();
    } else {
        crate::scripts::script_connected(h, parent);
    }
}

/// Run frame and script hooks in tree order, before any resource hints.
/// Connecting a subtree visits the light children before the shadow tree.
pub(crate) fn connect_subtree(h: &mut WebHost, root: NodeId, kind: Insertion) {
    inserted(h, root);
    if !h.is_in_active_doc(root) { return; }
    if h.page.dom.element_data(root).is_some_and(|e| e.is_html("head") || e.is_html("html") ||
        e.is_html("meta") && e.attr("http-equiv").is_some_and(|s| s.trim().eq_ignore_ascii_case("content-security-policy"))) {
        h.settle_meta_policies(h.owner_document(root));
    }
    if h.page.dom.element_data(root).is_some_and(|e| e.is_html("html") || e.is_html("body") || e.is_html("frameset")) {
        crate::events_js::parser_handlers_for(h, h.owner_document(root));
    }
    if kind == Insertion::Markup {
        crate::frames::connected_subtree(h, root);
        crate::frames::markup_inserted(h, root);
        return;
    }
    enum Hook { Frame(NodeId), Script(NodeId) }
    let mut hooks = Vec::new();
    let mut hints = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if kind == Insertion::Insert {
            if let Some(nonce) = h.page.dom.get_attr(node, "nonce").filter(|v| !v.is_empty() && h.csp_hides_nonces(node)).map(str::to_owned) {
                h.attrs.element_nonces.insert(node, nonce);
                h.page.dom.set_attr(node, "nonce", "");
                h.attrs.sync_plain_set(node, "nonce", "");
            }
        }
        if let Some(e) = h.page.dom.element_data(node) {
            if e.is_html("iframe") || e.is_html("frame") {
                hooks.push(Hook::Frame(node));
            } else if crate::scripts::is_script_el(e) && !e.parser_inserted && !e.already_started {
                hooks.push(Hook::Script(node));
            } else if kind == Insertion::Insert && (e.is_html("input") || e.is_html("link")) {
                hints.push(node);
            }
        }
        stack.extend(h.page.dom.shadow_root(node));
        stack.extend(h.page.dom.children_rev(node));
    }
    for hook in hooks {
        match hook {
            Hook::Frame(node) => crate::frames::frame_inserted(h, node),
            Hook::Script(node) => crate::scripts::script_connected(h, node),
        }
    }
    for node in hints { crate::frames::load_hinted(h, node); }
}

/// Atomic `replace_child` (`Node.replaceChild`, `ChildNode.replaceWith`, `outerHTML`).
pub(crate) fn replace(
    vm: &mut Vm,
    h: &mut WebHost,
    parent: NodeId,
    child: NodeId,
    old: NodeId,
) -> JsResult<()> {
    replace_impl(vm, h, parent, ChildChange::Replace { node: child, old }, true)
}

pub(crate) fn replace_markup(
    vm: &mut Vm,
    h: &mut WebHost,
    parent: NodeId,
    fragment: NodeId,
    old: NodeId,
) -> JsResult<()> {
    replace_impl(vm, h, parent, ChildChange::Replace { node: fragment, old }, false)
}

/// Atomic `replace_all` (`textContent`, `innerHTML`, `setHTMLUnsafe`, `replaceChildren`).
pub(crate) fn replace_all_nodes(
    vm: &mut Vm,
    h: &mut WebHost,
    parent: NodeId,
    replacement: Option<NodeId>,
    run_scripts: bool,
) -> JsResult<()> {
    replace_impl(vm, h, parent, ChildChange::ReplaceAll(replacement), run_scripts)
}

fn prepare_move(h: &mut WebHost, node: NodeId, old_parent: NodeId) {
    if !h.ranges.is_empty() || !h.traversals.is_empty() {
        crate::traversal::removing(h, node);
        crate::ranges::removing(h, node);
    }
    clear_focus_in(h, node);
    h.page.dom.attach_transient_observers(node, old_parent);
}

fn prepare_removal(h: &mut WebHost, parent: NodeId, node: NodeId, disconnect: bool) {
    let owner = h.owner_document(node);
    h.set_owner(node, owner);
    crate::traversal::removing(h, node);
    crate::ranges::removing(h, node);
    if disconnect { crate::frames::disconnected_subtree(h, node); }
    clear_focus_in(h, node);
    h.page.dom.attach_transient_observers(node, parent);
}

fn replace_impl(
    vm: &mut Vm, h: &mut WebHost, parent: NodeId, change: ChildChange, run_scripts: bool,
) -> JsResult<()> {
    validate_change(vm, h, parent, change)?;
    let replacement = change.node();
    match change {
        ChildChange::Replace { node, old } => check_insert_depth(vm, &h.page.dom, parent, node, Some(old))?,
        ChildChange::ReplaceAll(Some(node)) if h.page.dom.node(parent).is_some_and(|n| n.is_document()) => {
            check_insert_depth(vm, &h.page.dom, parent, node, None)?;
        }
        _ => {}
    }
    let moved = match replacement {
        Some(node) if h.page.dom.node(node).is_some_and(|n| n.is_fragment()) => {
            std::borrow::Cow::Owned(h.page.dom.children(node).collect::<Vec<_>>())
        }
        _ => std::borrow::Cow::Borrowed(replacement.as_slice()),
    };
    let disconnect = !h.is_in_active_doc(parent) && moved.first().is_some_and(|&n| h.is_in_active_doc(n));
    let queued = (h.custom_elements.save_mark(), h.shadow.pending_slotchanges.len());
    let existing;
    // Replace adopts the incoming nodes first. Replace-all removes the
    // existing children first, including any that will be reinserted.
    let (removed, result) = match &change {
        ChildChange::Replace { node, old } => {
            for &n in moved.iter().rev() {
                if let Some(from) = h.page.dom.parent(n) { prepare_move(h, n, from); }
            }
            if old != node { prepare_removal(h, parent, *old, true); }
            removing(h, *node);
            if old != node { removing(h, *old); }
            crate::custom_elements_js::adopting_into(h, &moved, parent);
            (std::slice::from_ref(old), h.page.dom.replace_child(parent, *node, *old).map(drop))
        }
        ChildChange::ReplaceAll(_) => {
            existing = h.page.dom.children(parent).collect::<Vec<_>>();
            for &old in &existing {
                prepare_removal(h, parent, old, Some(old) != replacement);
                removing(h, old);
            }
            for &n in moved.iter().rev() {
                if let Some(from) = h.page.dom.parent(n).filter(|&p| p != parent) {
                    prepare_move(h, n, from);
                    removing(h, n);
                }
            }
            crate::custom_elements_js::adopting_into(h, &moved, parent);
            (existing.as_slice(), h.page.dom.replace_all(parent, replacement))
        }
        _ => unreachable!("expected a child replacement"),
    };
    if let Err(err) = result {
        h.custom_elements.rollback(queued.0);
        h.shadow.pending_slotchanges.truncate(queued.1);
        return Err(h.dom_exception(vm, &err.to_string(), "Invalid tree replacement"));
    }
    // Fragment children cannot also be children of the destination. Only a
    // single replacement node can occur on both sides of the edit.
    for &old in removed {
        if Some(old) != replacement {
            h.detached_roots.insert(old);
            crate::style_patch::prune_cached_styles(h, old, true, true);
        }
    }
    if disconnect {
        for &node in moved.iter() { crate::style_patch::prune_cached_styles(h, node, true, true); }
    }
    if let Some(&first) = moved.first() { crate::ranges::inserted(h, parent, first, moved.len()); }
    if run_scripts { connect_parent(h, parent); }
    let kind = if run_scripts { Insertion::Replace } else { Insertion::Markup };
    for &node in moved.iter() {
        h.detached_roots.remove(&node);
        if h.page.dom.node(node).is_some() { connect_subtree(h, node, kind); }
    }
    if run_scripts { crate::scripts::script_connected(h, parent); }
    Ok(())
}
