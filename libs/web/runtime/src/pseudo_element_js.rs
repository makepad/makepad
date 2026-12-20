#![forbid(unsafe_code)]
//! `Element.pseudo()`, `CSSPseudoElement` (CSS Pseudo-Elements 4 §7) and `event.pseudoTarget`
//! (UI Events), for the pseudo-elements Chrome 158 gives an object.
//!
//! An element's wrapper holds the objects of its pseudo-elements, and each object holds the
//! wrapper, so one pseudo-element keeps one object for as long as script can reach either.
//! An event carries only which pseudo-element it is about; its object is made when read.
//!
//! Cost: a pointer event compares the box its hit test found with the element's own, and looks
//! up one map entry when they differ. An element nobody calls `pseudo()` on pays nothing.

use crate::dom_bindings::require_args;
use crate::js_host::{accessor, method, host_parts, with_host, HostClass, WebHost};
use crate::relayout_local::flat_tree_parent;
use crate::tree_build::carousel::CarouselTarget;
use crate::tree_build::layout_id;
use crate::view_transitions_css::{parse_pseudo, Part};
use crate::WireProfile;
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsValue, PropFlags};
use makepad_web_css::{Display, PseudoElement};
use makepad_web_dom::NodeId;
use makepad_web_layout::{LayoutNodeId, LineItem, PaintableTree};
use makepad_web_paint::HitResult;
use makepad_web_types::Point;
use std::borrow::Cow;
use std::collections::HashMap;

const INTERFACE: &str = "CSSPseudoElement";

/// Generated boxes in slot order: `::before`, `::after`, `::backdrop`.
pub(crate) type PseudoBoxes = HashMap<NodeId, [Option<LayoutNodeId>; 3]>;
pub(crate) const BACKDROP_SLOT: usize = 2;

/// A pseudo-element with a `CSSPseudoElement`, named by its path from its element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PseudoKind { Before, After, Marker, Backdrop, ScrollMarker, BeforeMarker, AfterMarker }

impl PseudoKind {
    const ALL: [PseudoKind; 7] = [Self::Before, Self::After, Self::Marker, Self::Backdrop, Self::ScrollMarker, Self::BeforeMarker, Self::AfterMarker];

    /// The pseudo-element of an element that selector `text` names.
    fn parse(text: &str) -> Option<Self> {
        Some(match crate::cssom_extra::pseudo_code(text) {
            1 => Self::Before,
            2 => Self::After,
            6 => Self::Marker,
            9 => Self::Backdrop,
            code if crate::cssom_extra::pseudo_from_code(code) == Some(PseudoElement::ScrollMarker) => Self::ScrollMarker,
            _ => return None,
        })
    }

    /// The pseudo-element of this one that selector `text` names.
    fn nested(self, text: &str) -> Option<Self> {
        Self::parse(text).and_then(|of_element| Self::ALL.into_iter().find(|k| k.parent() == Some(self) && k.type_name() == of_element.type_name()))
    }

    fn parent(self) -> Option<Self> {
        match self {
            Self::BeforeMarker => Some(Self::Before),
            Self::AfterMarker => Some(Self::After),
            _ => None,
        }
    }

    /// `type`: the last pseudo-element of the path.
    fn type_name(self) -> &'static str {
        match self {
            Self::Before => "::before",
            Self::After => "::after",
            Self::Marker | Self::BeforeMarker | Self::AfterMarker => "::marker",
            Self::Backdrop => "::backdrop",
            Self::ScrollMarker => "::scroll-marker",
        }
    }

    /// The whole path, which tells the pseudo-elements of one element apart.
    fn path(self) -> &'static str {
        match self {
            Self::BeforeMarker => "::before::marker",
            Self::AfterMarker => "::after::marker",
            other => other.type_name(),
        }
    }

    /// The innermost pseudo-element that holds both, as a click's target holds its press and its
    /// release.
    pub(crate) fn common(self, other: Self) -> Option<Self> {
        if self == other || other.parent() == Some(self) { Some(self) } else { (self.parent() == Some(other)).then_some(other) }
    }
}

/// The pseudo-element a `CSSPseudoElement` is of its element: one that a pointer can be on, or
/// a part of the element's view transition with its `view-transition-name`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PseudoName { Plain(PseudoKind), Transition(Part, String) }

impl PseudoName {
    fn parse(text: &str) -> Option<Self> {
        let plain = PseudoKind::parse(text).map(Self::Plain);
        plain.or_else(|| parse_pseudo(text).map(|(part, name)| Self::Transition(part, name)))
    }

    /// The pseudo-element of this one that selector `text` names.
    fn nested(&self, text: &str) -> Option<Self> {
        match self {
            Self::Plain(kind) => kind.nested(text).map(Self::Plain),
            Self::Transition(..) => Self::parse(text).filter(|found| found.parent().as_ref() == Some(self)),
        }
    }

    /// The tree of a view transition (CSS View Transitions 2 §4) has one name below its root.
    fn parent(&self) -> Option<Self> {
        match self {
            Self::Plain(kind) => kind.parent().map(Self::Plain),
            Self::Transition(part, name) => match part {
                Part::Root => None,
                Part::Group => Some(Self::Transition(Part::Root, String::new())),
                Part::ImagePair | Part::GroupChildren => Some(Self::Transition(Part::Group, name.clone())),
                Part::Old | Part::New => Some(Self::Transition(Part::ImagePair, name.clone())),
            },
        }
    }

    fn type_name(&self) -> Cow<'static, str> {
        match self {
            Self::Plain(kind) => kind.type_name().into(),
            Self::Transition(part, _) => format!("::{}", part.name()).into(),
        }
    }

    /// The index of a plain one; a part of a view transition is told by its path.
    fn code(&self) -> u64 { if let Self::Plain(kind) = self { *kind as u64 } else { PseudoKind::ALL.len() as u64 } }

    /// The text that tells the pseudo-elements of one element apart.
    fn path(&self) -> Cow<'static, str> {
        match self {
            Self::Plain(kind) => kind.path().into(),
            Self::Transition(part, name) => part.selector(name).into(),
        }
    }
}

/// The realm's class of the objects, and the private slot where an element's wrapper keeps its own.
#[derive(Default)]
pub(crate) struct PseudoElements { class: Option<HostClassId>, slot: Option<Atom> }

impl PseudoElements {
    pub(crate) fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        if let Some(slot) = self.slot { tr.mark_atom(slot); }
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() || h.config.wire_profile == WireProfile::SafariMacOs { return; }
    let proto = crate::platform_js::interface(vm, INTERFACE);
    h.install_proto(INTERFACE, proto);
    h.sub.pseudo_elements = PseudoElements {
        class: Some(vm.register_host_class(INTERFACE)),
        slot: Some(vm.atoms.new_private("Element pseudo-elements".into())),
    };
    accessor(vm, proto, "type", Some(|cx, t, _| with_host(cx, |vm, h| Ok(receiver(vm, h, t)?.1[2]))), None);
    accessor(vm, proto, "element", Some(|cx, t, _| with_host(cx, |vm, h| Ok(receiver(vm, h, t)?.1[0]))), None);
    accessor(vm, proto, "parent", Some(|cx, t, _| with_host(cx, |vm, h| Ok(receiver(vm, h, t)?.1[1]))), None);
    method(vm, proto, "pseudo", 1, |cx, t, a| {
        let (code, [element, .., path]) = with_host(cx, |vm, h| receiver(vm, h, t))?;
        let name = match PseudoKind::ALL.get(code as usize) {
            Some(&kind) => PseudoName::Plain(kind),
            None => PseudoName::parse(&cx.to_string(path)?).expect("a part of a view transition"),
        };
        let element = with_host(cx, |vm, h| h.node(vm, element, HostClass::Node))?;
        pseudo(cx, a, element, |text| name.nested(text))
    });
    method(vm, h.bootstrap_root_proto("Element"), "pseudo", 1, |cx, t, a| {
        let element = with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            if h.page.dom.element_data(n).is_none() { return Err(vm.type_error("Illegal invocation")); }
            Ok(n)
        })?;
        pseudo(cx, a, element, PseudoName::parse)
    });
    crate::cssom_extra::geometry::mix_in(vm, proto);
    for event in ["UIEvent", "AnimationEvent", "TransitionEvent"] {
        accessor(vm, h.bootstrap_root_proto(event), "pseudoTarget", Some(pseudo_target), None);
    }
}

/// The `PseudoName::code` of a `CSSPseudoElement` and its slots: element, parent, type, path.
fn receiver(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<(u64, [JsValue; 4])> {
    let found = t.as_obj().and_then(|obj| {
        let (class, code) = vm.host_data(obj)?;
        let slots = vm.host_internal(obj).filter(|_| Some(class) == h.sub.pseudo_elements.class)?;
        Some((code, slots.try_into().ok()?))
    });
    found.ok_or_else(|| vm.type_error("Illegal invocation"))
}

/// The element and the pseudo-element `v` is the object of.
pub(crate) fn pseudo_of(vm: &Vm, h: &WebHost, v: JsValue) -> Option<(NodeId, PseudoName)> {
    let (class, code) = vm.host_data(v.as_obj()?)?;
    if Some(class) != h.sub.pseudo_elements.class { return None; }
    let &[element, _, _, path] = vm.host_internal(v.as_obj()?)? else { return None };
    let name = match PseudoKind::ALL.get(code as usize) {
        Some(&kind) => PseudoName::Plain(kind),
        None => PseudoName::parse(vm.str_of(path.as_str_id()?)).expect("a part of a view transition"),
    };
    Some((h.try_id(vm, element, HostClass::Node).map(crate::shadow_js::node_id)?, name))
}

/// `pseudo(type)`: the object of the pseudo-element `named` finds for the argument, `null` for none.
fn pseudo(cx: &mut JsContext, a: &[JsValue], element: NodeId, named: impl FnOnce(&str) -> Option<PseudoName>) -> JsResult<JsValue> {
    require_args(cx, a, 1)?;
    let text = cx.to_string(a[0])?.to_string();
    let Some(name) = named(&text) else { return Ok(JsValue::NULL) };
    with_host(cx, |vm, h| Ok(object_of(vm, h, element, &name)))
}

/// The `CSSPseudoElement` `name` of `n`, made when first asked for, whether or not the
/// pseudo-element is generated.
fn object_of(vm: &mut Vm, h: &mut WebHost, n: NodeId, name: &PseudoName) -> JsValue {
    let PseudoElements { class: Some(class), slot: Some(slot) } = h.sub.pseudo_elements else { return JsValue::NULL };
    let mark = vm.temp_roots.len();
    let element = h.wrap_node(vm, n);
    vm.temp_roots.push(element);
    let holder = h.unwrap_proxy_target(vm, element, HostClass::Node).as_obj().expect("an element's wrapper");
    let known = match vm.get_own(holder, slot) {
        Some((SlotValue::Data(known), _)) => known.as_obj().expect("the table of pseudo-elements"),
        _ => {
            let known = vm.alloc_ordinary(None);
            vm.define_value(holder, slot, JsValue::from_obj(known), PropFlags::NONE);
            known
        }
    };
    let path = name.path();
    let found = crate::js_host::own(vm, known, &path);
    let object = if found.is_object() { found } else {
        let parent = name.parent().map_or(element, |parent| object_of(vm, h, n, &parent));
        vm.temp_roots.push(parent);
        let type_name = vm.new_string(&name.type_name());
        vm.temp_roots.push(type_name);
        let path_text = vm.new_string(&path);
        vm.temp_roots.push(path_text);
        let realm = h.documents.node_realms.get(&n).copied().unwrap_or_else(|| h.doc_realm_id(h.owner_document(n)));
        let proto = h.proto_for_realm(realm, INTERFACE);
        let made = JsValue::from_obj(vm.alloc_host_object(Some(proto), class, name.code(), vec![element, parent, type_name, path_text]));
        crate::js_host::field(vm, known, &path, made);
        made
    };
    vm.temp_roots.truncate(mark);
    object
}

/// `event.pseudoTarget`: the pseudo-element the event is about while its listeners see that
/// pseudo-element's element as the target, else `null`.
fn pseudo_target(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::Event)?;
    let live = &h.live_events[&id];
    let kind = match live.motion.as_deref().filter(|m| m.animation_id.is_some()) {
        Some(motion) => PseudoKind::parse(&motion.pseudo_element),
        None => live.pseudo,
    };
    // The path stands only while the event is dispatched.
    let (Some(kind), Some(element)) = (kind, live.path().first().map(|step| step.node)) else { return Ok(JsValue::NULL) };
    if h.try_id(vm, live.target, HostClass::Node).map(crate::shadow_js::node_id) != Some(element) { return Ok(JsValue::NULL); }
    Ok(object_of(vm, h, element, &PseudoName::Plain(kind)))
}

// ----- the pseudo-element under the pointer -----

impl WebHost {
    /// The pseudo-element of `node` that `hit`, a hit in the document of `frame`, landed on.
    pub(crate) fn pseudo_under(&self, frame: Option<NodeId>, node: NodeId, hit: &HitResult) -> Option<PseudoKind> {
        let (tree, boxes) = match frame {
            None => (&self.paint_tree, &self.pseudo_boxes),
            Some(iframe) => { let render = &self.frames.by_iframe.get(&iframe)?.render; (&*render.paint_tree, &render.pseudo_boxes) }
        };
        let own = layout_id(node);
        if hit.node != own && frame.is_none() {
            match crate::interaction::carousel_active::pseudo_at(self, hit.node) {
                Some(CarouselTarget::ElementMarker { .. }) => return Some(PseudoKind::ScrollMarker),
                Some(_) => return None,
                None => {}
            }
        }
        let index = tree.index_of(hit.node)?;
        if hit.node == own { return on_marker(tree, index, hit.point).then_some(PseudoKind::Marker); }
        let slots = boxes.get(&node).copied().unwrap_or_default();
        // Out of what the pseudo-element contains, up to its box.
        let found = std::iter::successors(Some(index), |&i| tree.nodes[i].parent)
            .take_while(|&i| tree.nodes[i].id != Some(own))
            .find_map(|i| slots.iter().position(|slot| slot.is_some() && *slot == tree.nodes[i].id).map(|slot| (i, slot)));
        let Some((index, slot)) = found else {
            // The image of an inside marker is the one other box a list item generates.
            return tree.find(own).is_some_and(|b| b.style.box_style.display == Display::ListItem).then_some(PseudoKind::Marker);
        };
        Some(match (slot, on_marker(tree, index, hit.point)) {
            (BACKDROP_SLOT, _) => PseudoKind::Backdrop,
            (0, false) => PseudoKind::Before,
            (0, true) => PseudoKind::BeforeMarker,
            (_, false) => PseudoKind::After,
            (_, true) => PseudoKind::AfterMarker,
        })
    }

    /// The box for this pseudo-element of `n`, while it is generated.
    pub(crate) fn pseudo_box(&self, n: NodeId, name: &PseudoName) -> Option<LayoutNodeId> {
        let slot = match name {
            PseudoName::Plain(PseudoKind::Before) => 0,
            PseudoName::Plain(PseudoKind::After) => 1,
            PseudoName::Plain(PseudoKind::Backdrop) => BACKDROP_SLOT,
            _ => return None,
        };
        let (boxes, owners): (&PseudoBoxes, _) = match self.frames.frame_of_doc(self.owner_document(n)).and_then(|f| self.frames.by_iframe.get(&f)) {
            Some(frame) => (&frame.render.pseudo_boxes, &frame.render.owners),
            None => (&self.pseudo_boxes, &self.owners),
        };
        boxes.get(&n)?[slot].filter(|id| owners.get(id) == Some(&n))
    }

    /// Whether `n` still has the pseudo-element an earlier hit test found.
    pub(crate) fn has_pseudo(&self, n: NodeId, kind: PseudoKind) -> bool {
        let generated = |kind| self.pseudo_box(n, &PseudoName::Plain(kind)).is_some();
        match kind {
            PseudoKind::Before | PseudoKind::BeforeMarker => generated(PseudoKind::Before),
            PseudoKind::After | PseudoKind::AfterMarker => generated(PseudoKind::After),
            PseudoKind::Marker => self.holder_tree(n).and_then(|tree| tree.find(layout_id(n)))
                .is_some_and(|b| b.style.box_style.display == Display::ListItem),
            PseudoKind::Backdrop => self.media.modal_dialogs.contains(&n),
            PseudoKind::ScrollMarker => self.page.pictures.carousel.marker_of.contains_key(&n),
        }
    }

    /// The modal dialog of `doc` whose `::backdrop` lies over `node`, or over the canvas for
    /// `None`: everything outside the dialog opened over the rest is inert (HTML §6.3.1).
    pub(crate) fn modal_over(&self, doc: NodeId, node: Option<NodeId>) -> Option<NodeId> {
        if self.media.modal_dialogs.is_empty() { return None; }
        let dom = &self.page.dom;
        let top = self.media.modal_dialogs.iter().copied().filter(|&d| self.owner_document(d) == doc && self.has_box(d))
            .reduce(|a, b| if dom.precedes(a, b) { b } else { a })?;
        let inside = std::iter::successors(node, |&n| flat_tree_parent(dom, &self.shadow, n)).any(|n| n == top);
        (!inside).then_some(top)
    }
}

/// Whether `point` is on the marker of the box at `item`: beside it, or at the start of its first line.
fn on_marker(tree: &PaintableTree, item: usize, point: Point) -> bool {
    let boxed = &tree.nodes[item];
    if boxed.style.box_style.display != Display::ListItem { return false; }
    if boxed.marker_rect().is_some_and(|r| r.contains(point)) { return true; }
    // An inside marker is an inline box of its own, which no element or pseudo-element names.
    let marker = |i: usize| tree.nodes[i].id.is_none() && tree.nodes[i].parent == Some(item);
    let mut block = item;
    while tree.nodes[block].lines.is_empty() {
        let Some(&first) = tree.nodes[block].children.first().filter(|&&c| tree.nodes[c].id.is_none()) else { return false };
        block = first;
    }
    tree.nodes[block].lines[0].items.iter().any(|item| match item {
        LineItem::InlineBox { node, rect } => marker(*node) && rect.contains(point),
        LineItem::Text(text) => text.node.is_none() && marker(text.owner) && text.rect.contains(point),
        LineItem::Atomic { .. } => false,
    })
}
