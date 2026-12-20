//! Range edits: the partially and fully selected forest of a range, and the
//! `cloneContents`/`extractContents`/`deleteContents`, `insertNode` and
//! `surroundContents` operations built on it.
#![forbid(unsafe_code)]

use super::*;
use crate::dom_bindings::validate_change;
use makepad_web_dom::ChildChange;

/// Snapshot the selected forest before moving any nodes. A boundary inside a
/// child (even at offset zero or length) makes that child partially selected.
pub(super) enum Part {
    Whole(NodeId),
    Data(NodeId, usize, usize),
    Partial(NodeId, Vec<Part>),
}
pub(super) fn parts(dom: &Dom, root: NodeId, r: LiveRange) -> Vec<Part> {
    if dom.character_data(root).is_some() {
        return vec![Part::Data(
            root,
            if root == r.start.node {
                r.start.offset
            } else {
                0
            },
            if root == r.end.node {
                r.end.offset
            } else {
                length(dom, root)
            },
        )];
    }
    let mut list = Vec::new();
    for (i, n) in dom.children(root).enumerate() {
        let left = Point {
            node: root,
            offset: i,
        };
        let right = Point {
            offset: i + 1,
            ..left
        };
        if compare(dom, right, r.start).is_le() {
            continue;
        }
        if compare(dom, left, r.end).is_ge() {
            break;
        }
        if !compare(dom, left, r.start).is_lt() && !compare(dom, right, r.end).is_gt() {
            list.push(Part::Whole(n));
        } else if dom.character_data(n).is_some() {
            list.extend(parts(dom, n, r));
        } else {
            list.push(Part::Partial(n, parts(dom, n, r)));
        }
    }
    list
}
pub(super) fn clone_node(vm: &mut Vm, h: &mut WebHost, n: NodeId, deep: bool) -> JsResult<NodeId> {
    let copy = h
        .page
        .dom
        .clone_node(n, deep, h.config.max_dom_nodes)
        .map_err(|_| vm.range_error("DOM node limit exceeded"))?;
    h.copy_node_info(n, copy);
    h.own_detached(copy, h.owner_document(n));
    Ok(copy)
}
pub(super) fn apply(
    vm: &mut Vm,
    h: &mut WebHost,
    parts: Vec<Part>,
    out: Option<NodeId>,
    edit: bool,
) -> JsResult<()> {
    for part in parts {
        match part {
            Part::Whole(n) => {
                if let Some(out) = out {
                    let copy = if edit { n } else { clone_node(vm, h, n, true)? };
                    insert(vm, h, out, copy, None)?;
                } else {
                    detach(h, n);
                }
            }
            Part::Partial(n, list) => {
                let dst = if let Some(out) = out {
                    let copy = clone_node(vm, h, n, false)?;
                    insert(vm, h, out, copy, None)?;
                    Some(copy)
                } else {
                    None
                };
                apply(vm, h, list, dst, edit)?;
            }
            Part::Data(n, begin, end) => {
                let s = h.page.dom.character_data(n).unwrap().to_string();
                if let Some(out) = out {
                    let copy = clone_node(vm, h, n, false)?;
                    h.page.dom.set_character_data(copy, &slice(&s, begin, end));
                    insert(vm, h, out, copy, None)?;
                }
                if edit {
                    let data = slice(&s, 0, begin) + &slice(&s, end, s.encode_utf16().count());
                    data_changed(h, n, begin, end - begin, 0);
                    h.page.dom.set_character_data(n, &data);
                }
            }
        }
    }
    Ok(())
}
pub(super) fn contents(vm: &mut Vm, h: &mut WebHost, id: u64, mode: &str) -> JsResult<Option<NodeId>> {
    let r = h.ranges[&id];
    let dom = &h.page.dom;
    let root = common(dom, r.start.node, r.end.node);
    let list = if r.start == r.end {
        vec![]
    } else {
        parts(dom, root, r)
    };
    let out = if mode == "deleteContents" {
        None
    } else {
        if list
            .iter()
            .any(|p| matches!(p,Part::Whole(n) if doctype(dom,*n)))
        {
            return Err(h.dom_exception(
                vm,
                "HierarchyRequestError",
                "Cannot put a document type in a fragment",
            ));
        }
        reserve(vm, h, 1)?;
        let n = h.page.dom.create_fragment();
        h.own_detached(n, h.owner_document(r.start.node));
        Some(n)
    };
    let edit = mode != "cloneContents";
    let at = if root == r.start.node {
        r.start
    } else {
        after(&h.page.dom, branch(&h.page.dom, root, r.start.node)).unwrap()
    };
    apply(vm, h, list, out, edit)?;
    if edit {
        h.ranges.insert(id, LiveRange::collapsed(at));
        h.bump_reap_epoch();
    }
    Ok(out)
}

pub(super) fn insert_node(vm: &mut Vm, h: &mut WebHost, id: u64, n: NodeId) -> JsResult<()> {
    let r = h.ranges[&id];
    let dom = &h.page.dom;
    let start = r.start.node;
    let is_text = dom.node(start).unwrap().is_text();
    if dom.character_data(start).is_some() && (!is_text || dom.parent(start).is_none())
        || start == n
    {
        return Err(h.dom_exception(vm, "HierarchyRequestError", "Invalid range insertion point"));
    }
    let parent = if is_text {
        dom.parent(start).unwrap()
    } else {
        start
    };
    let mut reference = if is_text {
        Some(start)
    } else {
        dom.children(parent).nth(r.start.offset)
    };
    // Before the split, so a refused insertion leaves the tree untouched.
    validate_change(vm, h, parent, ChildChange::Insert { node: n, before: reference })?;
    if is_text {
        reference = Some(split(vm, h, start, r.start.offset)?);
    }
    if reference == Some(n) {
        reference = h.page.dom.next_sibling(n);
    }
    insert(vm, h, parent, n, reference)?;
    if h.ranges[&id].start == h.ranges[&id].end {
        let offset =
            reference.map_or_else(|| length(&h.page.dom, parent), |c| index(&h.page.dom, c));
        h.ranges.get_mut(&id).unwrap().end = Point {
            node: parent,
            offset,
        };
        h.bump_reap_epoch();
    }
    Ok(())
}
pub(super) fn surround(vm: &mut Vm, h: &mut WebHost, id: u64, n: NodeId) -> JsResult<()> {
    let r = h.ranges[&id];
    let dom = &h.page.dom;
    let root = common(dom, r.start.node, r.end.node);
    for p in [r.start, r.end] {
        if std::iter::once(p.node)
            .chain(dom.ancestors(p.node))
            .take_while(|c| *c != root)
            .any(|c| !dom.node(c).unwrap().is_text())
        {
            return Err(h.dom_exception(
                vm,
                "InvalidStateError",
                "Partially selected non-Text node",
            ));
        }
    }
    let node = dom.node(n).unwrap();
    if node.is_fragment() && !h.attrs.nodes.contains_key(&n)
        || node.is_shadow_root()
        || node.is_document()
        || doctype(dom, n)
    {
        return Err(h.dom_exception(vm, "InvalidNodeTypeError", "Invalid surrounding node"));
    }
    let fragment = contents(vm, h, id, "extractContents")?.unwrap();
    while let Some(c) = h.page.dom.first_child(n) {
        detach(h, c);
    }
    insert_node(vm, h, id, n)?;
    validate_change(vm, h, n, ChildChange::Insert { node: fragment, before: None })?;
    insert(vm, h, n, fragment, None)?;
    h.ranges.insert(
        id,
        LiveRange {
            start: before(&h.page.dom, n).unwrap(),
            end: after(&h.page.dom, n).unwrap(),
        },
    );
    h.bump_reap_epoch();
    Ok(())
}
