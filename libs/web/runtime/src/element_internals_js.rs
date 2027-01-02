#![forbid(unsafe_code)]
//! `ElementInternals`: what a custom element's author may say about it and its users not change,
//! its value and validity in a form, its shadow root, states and accessibility defaults. Also the
//! ARIA attributes `Element` reflects under the same names.
//!
//! Cost: nothing while no definition is form-associated. Each insertion, removal or change of
//! `id`, `form` or `disabled` then walks its subtree for such elements, and the owner of each one
//! found is looked up again before the custom element reactions run.
use crate::blob_js::FormDataEntry;
use crate::custom_elements_js::{set_attr, CustomElementsState, shadow_including, ReactionKind};
use crate::dom_adapter::is_disabled;
use crate::form_entries::EntryList;
use crate::interaction::form_owner;
use crate::js_host::{accessor, arg, internal, method, own, prop, host_parts, with_host, HostClass, WebHost, WrapperKind};
use makepad_js::{error::JsResult, object::SlotValue, vm::Vm, Atom, GcTracer, JsContext, JsValue, ObjId, PropFlags};
use makepad_web_dom::{Attr, AttrNamespace, ElementData, Namespace, NodeId};
use std::borrow::Cow;
use std::collections::HashMap;

/// What the internals of one element hold. It stays with the element, whose form sends it.
#[derive(Default)]
pub(crate) struct Internals {
    value: FormValue,
    /// One bit per `ValidityState` flag, and the message that explains them.
    pub validity: u16,
    pub message: String,
    states: Option<ObjId>,
    /// `role` and the `aria*` properties set, by IDL name: text, and the elements others name.
    aria: HashMap<&'static str, String>,
    aria_elements: HashMap<&'static str, AriaElements>,
}

/// The elements a property refers to, and the value script gets while all of them are shown.
struct AriaElements { elements: Vec<JsValue>, value: JsValue }

#[derive(Default)]
enum FormValue {
    #[default]
    None,
    /// Sent under the element's `name`.
    One(FormDataEntry),
    /// Sent as they are.
    Many(EntryList),
}

impl Internals {
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        let entries = match &self.value {
            FormValue::None => Default::default(),
            FormValue::One(entry) => vec![entry],
            FormValue::Many(list) => list.iter().map(|(_, entry)| entry).collect(),
        };
        for entry in entries {
            if let FormDataEntry::File { obj: Some(o), .. } = entry { tr.mark_obj(*o); }
        }
        if let Some(states) = self.states { tr.mark_obj(states); }
        for a in self.aria_elements.values() { for &v in a.elements.iter().chain([&a.value]) { tr.mark_value(v); } }
    }

    /// The entries an element named `name` adds to its form's.
    pub fn entries(&self, name: &str) -> EntryList {
        match &self.value {
            FormValue::One(entry) if !name.is_empty() => vec![(name.to_owned(), entry.clone())],
            FormValue::Many(list) => list.clone(),
            _ => EntryList::new(),
        }
    }
}

/// The form owner and disabled state a form-associated element was last told of.
#[derive(Default)]
pub(crate) struct Association {
    owner: Option<NodeId>,
    disabled: bool,
}

impl WebHost {
    /// The definition behind a constructed custom element has `formAssociated`.
    pub(crate) fn associate(&mut self, n: NodeId) {
        self.page.dom.set_form_associated(n);
        self.custom_elements.associated.insert(n, Association::default());
    }

    /// Notes that the owners of the form-associated elements in `root`, and of those that name
    /// one by an `id` in it, may have changed.
    pub(crate) fn owners_changed(&mut self, root: NodeId) {
        if self.custom_elements.associated.is_empty() { return; }
        let dom = &self.page.dom;
        let ce = &mut self.custom_elements;
        let mut ids = false;
        for n in shadow_including(dom, root) {
            ids |= dom.has_attr(n, "id");
            if ce.associated.contains_key(&n) { ce.reassociate.push(n); }
        }
        if ids { self.named_owners_changed(); }
    }

    /// The first element of some `id` may be another one now.
    pub(crate) fn named_owners_changed(&mut self) {
        let ce = &mut self.custom_elements;
        let mut named: Vec<NodeId> = ce.associated.keys().copied().filter(|&n| self.page.dom.has_attr(n, "form")).collect();
        named.sort();
        ce.reassociate.extend(named);
    }

    /// Queues `formAssociatedCallback` and `formDisabledCallback` for what changed.
    pub(crate) fn reassociate(&mut self) {
        for n in std::mem::take(&mut self.custom_elements.reassociate) {
            let dom = &self.page.dom;
            let (owner, disabled) = (form_owner(dom, n, n), is_disabled(dom, n));
            let Some(was) = self.custom_elements.associated.get_mut(&n) else { continue };
            let was = std::mem::replace(was, Association { owner, disabled });
            if was.owner != owner { self.custom_elements.enqueue(n, ReactionKind::FormAssociated(owner)); }
            if was.disabled != disabled { self.custom_elements.enqueue(n, ReactionKind::FormDisabled(disabled)); }
        }
    }

}

impl CustomElementsState {
    /// `data` of `n` with the accessibility defaults of its internals where it has no attribute.
    pub(crate) fn with_default_aria<'a>(&self, n: NodeId, data: &'a ElementData) -> Cow<'a, ElementData> {
        let Some(internals) = self.internals.get(&n).filter(|i| !i.aria.is_empty()) else { return Cow::Borrowed(data) };
        let mut data = data.clone();
        for (idl, value) in &internals.aria {
            let name = content_name(idl);
            if data.attr(&name).is_none() { data.attrs.push(Attr { ns: AttrNamespace::None, name: name.into(), value: value.into() }); }
        }
        Cow::Owned(data)
    }
}

/// `attachInternals()`.
fn attach(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let n = h.node(vm, t, HostClass::Node)?;
    let refusal = match h.element_definition(n) {
        None => Some("Only a custom element has internals"),
        Some(d) if d.internals_disabled => Some("This element's definition disables internals"),
        Some(_) if !h.page.dom.element_data(n).is_some_and(|e| e.custom_defined) => Some("The element is not constructed yet"),
        Some(_) if h.custom_elements.internals.contains_key(&n) => Some("The element's internals are attached already"),
        Some(_) => None,
    };
    if let Some(refusal) = refusal { return Err(h.dom_exception(vm, "NotSupportedError", refusal)); }
    h.custom_elements.internals.insert(n, Internals::default());
    let element = h.wrap_node(vm, n);
    let internals = h.alloc(vm, HostClass::ElementInternals, u64::from(n.0.get()), vec![element]);
    // Each keeps the other: what the internals hold lasts as long as the element.
    let slot = vm.atoms.intern("\0internals");
    if let Some(object) = h.wrapper(n, WrapperKind::Node) { vm.define_value(object, slot, internals, PropFlags::HIDDEN); }
    Ok(internals)
}

/// The element of form-associated internals `t`.
fn control(cx: &mut JsContext, t: JsValue) -> JsResult<(NodeId, JsValue)> {
    let (vm, h) = host_parts(cx)?;
    let n = h.node(vm, t, HostClass::ElementInternals)?;
    if !h.page.dom.element_data(n).is_some_and(|e| e.form_associated) {
        return Err(h.dom_exception(vm, "NotSupportedError", "The element is not form-associated"));
    }
    Ok((n, internal(vm, t, 0)))
}

fn set_form_value(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    crate::dom_bindings::require_args(cx, a, 1)?;
    let mut read = |v: JsValue| -> JsResult<FormValue> {
        if v.is_nullish() { return Ok(FormValue::None); }
        let object = with_host(cx, |vm, h| Ok(if let Some(id) = h.try_id(vm, v, HostClass::FormData) {
            Some(FormValue::Many(h.host_form_data[&id].entries.clone()))
        } else {
            h.try_id(vm, v, HostClass::Blob).map(|id| h.host_blobs[&id].clone()).filter(|b| b.name.is_some())
                .map(|data| FormValue::One(FormDataEntry::File { data, obj: v.as_obj() }))
        }))?;
        Ok(match object {
            Some(value) => value,
            None => FormValue::One(FormDataEntry::Text(cx.to_string(v)?.to_string())),
        })
    };
    let value = read(a[0])?;
    read(arg(a, 1))?;
    let (n, _) = control(cx, t)?;
    let (_, h) = host_parts(cx)?;
    if let Some(i) = h.custom_elements.internals.get_mut(&n) { i.value = value; }
    Ok(JsValue::UNDEFINED)
}

fn set_validity(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let mut validity = 0u16;
    let flags = arg(a, 0);
    if !flags.is_nullish() {
        if !flags.is_object() { return Err(cx.vm.type_error("The validity flags must be a dictionary")); }
        let mut names: Vec<(usize, &str)> = crate::html_controls::VALIDITY_FLAGS.iter().map(|(name, _)| *name).enumerate().collect();
        names.sort_by_key(|&(_, name)| name);
        for (bit, name) in names {
            let v = prop(cx, flags, name)?;
            if cx.vm.truthy(v) { validity |= 1 << bit; }
        }
    }
    let message = if arg(a, 1).is_undefined() { String::new() } else { cx.to_string(a[1])?.to_string() };
    let anchor = arg(a, 2);
    let (n, _) = control(cx, t)?;
    let (vm, h) = host_parts(cx)?;
    let anchor = if anchor.is_undefined() { n } else {
        let anchor = h.node(vm, anchor, HostClass::Node)?;
        if !h.page.dom.element_data(anchor).is_some_and(|e| e.ns == Namespace::Html) {
            return Err(vm.type_error("The anchor must be an HTMLElement"));
        }
        anchor
    };
    if validity != 0 && message.is_empty() { return Err(vm.type_error("An invalid element needs a message")); }
    if !h.page.dom.is_shadow_including_ancestor(n, anchor) {
        return Err(h.dom_exception(vm, "NotFoundError", "The anchor is not inside the element"));
    }
    if let Some(i) = h.custom_elements.internals.get_mut(&n) {
        i.message = if validity == 0 { String::new() } else { message };
        i.validity = validity;
    }
    h.dirty.style = true;
    Ok(JsValue::UNDEFINED)
}

fn shadow_root(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let n = h.node(vm, t, HostClass::ElementInternals)?;
    let root = h.page.dom.shadow_root(n).filter(|r| !h.shadow.attached_early.contains(r));
    Ok(root.map_or(JsValue::NULL, |r| h.wrap_node(vm, r)))
}

/// `states`, a `Set` of strings under its own interface.
fn states(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let n = h.node(vm, t, HostClass::ElementInternals)?;
    let proto = h.proto(vm, "CustomStateSet");
    let Some(i) = h.custom_elements.internals.get_mut(&n) else { return Ok(JsValue::UNDEFINED) };
    Ok(JsValue::from_obj(*i.states.get_or_insert_with(|| {
        let set = vm.alloc_set(Some(proto));
        let key = vm.atoms.intern("\0node");
        vm.define_value(set, key, JsValue::number(f64::from(n.0.get())), PropFlags::HIDDEN);
        set
    })))
}

/// Mirrors the strings of the state set `set` into the DOM, where `:state()` reads them.
fn sync_states(cx: &mut JsContext, set: JsValue) -> JsResult<()> {
    let Some(node) = prop(cx, set, "\0node")?.as_number() else { return Ok(()) };
    let keys: Vec<JsValue> = set.as_obj().and_then(|o| cx.vm.collection_entries(o))
        .map(|entries| entries.iter().flatten().map(|&(k, _)| k).collect()).unwrap_or_default();
    let mut states = Vec::with_capacity(keys.len());
    for key in keys { states.push(cx.to_string(key)?.to_string()); }
    let (_, h) = host_parts(cx)?;
    h.page.dom.set_custom_states(crate::shadow_js::node_id(node as u64), states);
    Ok(())
}

/// A `CustomStateSet` operation: the realm's `Set` operation kept under `original`, then the mirror.
fn change_states(cx: &mut JsContext, t: JsValue, a: &[JsValue], original: &str) -> JsResult<JsValue> {
    let arg = match a.first() {
        Some(&v) => { let text = cx.to_string(v)?.to_string(); Some(cx.vm.new_string(&text)) }
        None => None,
    };
    let operation = prop(cx, t, original)?;
    let result = cx.call(operation, t, arg.as_slice())?;
    sync_states(cx, t)?;
    Ok(result)
}

fn install_states(vm: &mut Vm, h: &WebHost) {
    let (proto, set) = (h.bootstrap_root_proto("CustomStateSet"), vm.realm.collection_protos[1]);
    let keys = ["has", "forEach", "keys", "values", "entries"].map(|key| vm.atoms.intern(key));
    for key in keys.into_iter().chain([Atom::SYM_ITERATOR]) {
        if let Some((SlotValue::Data(v), flags)) = vm.get_own(set, key) { vm.define_value(proto, key, v, flags); }
    }
    let size = vm.atoms.intern("size");
    for name in ["add", "delete", "clear"] {
        let original = own(vm, set, name);
        let key = vm.atoms.intern(&format!("\0{name}"));
        vm.define_value(proto, key, original, PropFlags::HIDDEN);
    }
    if let Some((SlotValue::Accessor { get: Some(get), .. }, _)) = vm.get_own(set, size) {
        let name = vm.atoms.intern("\0size");
        vm.define_value(proto, name, JsValue::from_obj(get), PropFlags::HIDDEN);
    }
    accessor(vm, proto, "size", Some(|cx, t, _| { let size = prop(cx, t, "\0size")?; cx.call(size, t, &[]) }), None);
    method(vm, proto, "add", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        change_states(cx, t, a, "\0add")
    });
    method(vm, proto, "delete", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        change_states(cx, t, a, "\0delete")
    });
    method(vm, proto, "clear", 0, |cx, t, _| change_states(cx, t, &[], "\0clear"));
}

/// The content attribute behind an ARIA property: `aria-haspopup` for `ariaHasPopup`.
fn content_name(idl: &str) -> String {
    idl.strip_prefix("aria").map_or_else(|| idl.to_owned(), |rest| format!("aria-{}", rest.to_ascii_lowercase()))
}

/// An ARIA property of an element, its attribute, or of internals, where it is a default.
fn aria_value(cx: &mut JsContext, t: JsValue, idl: &'static str, set: Option<JsValue>) -> JsResult<JsValue> {
    let text = match set {
        Some(v) if !v.is_nullish() => Some(cx.to_string(v)?.to_string()),
        _ => None,
    };
    let (attribute, value) = with_host(cx, |vm, h| {
        if let Some(id) = h.try_id(vm, t, HostClass::ElementInternals) {
            let Some(i) = h.custom_elements.internals.get_mut(&crate::shadow_js::node_id(id)) else { return Ok((false, JsValue::NULL)) };
            match text {
                Some(text) => { i.aria.insert(idl, text); }
                None if set.is_some() => { i.aria.remove(idl); }
                None => {}
            }
            return Ok((false, i.aria.get(idl).map_or(JsValue::NULL, |s| vm.new_string(s))));
        }
        let n = h.node(vm, t, HostClass::Node)?;
        let name = content_name(idl);
        if set.is_some() { set_attr(h, n, &name, text.as_deref()); }
        Ok((true, h.page.dom.get_attr(n, &name).map_or(JsValue::NULL, |s| vm.new_string(s))))
    })?;
    if attribute && set.is_some() { crate::custom_elements_js::mutated(cx, value) } else { Ok(value) }
}

/// The elements internals hold for `idl`, after taking `set`.
fn aria_elements(cx: &mut JsContext, t: JsValue, idl: &'static str, set: Option<AriaElements>) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let n = h.node(vm, t, HostClass::ElementInternals)?;
    let Some(i) = h.custom_elements.internals.get_mut(&n) else { return Ok(JsValue::NULL) };
    match set {
        Some(v) if v.value.is_null() => { i.aria_elements.remove(idl); }
        Some(v) => { i.aria_elements.insert(idl, v); }
        None => {}
    }
    let Some(AriaElements { elements, value }) = h.custom_elements.internals[&n].aria_elements.get(idl) else { return Ok(JsValue::NULL) };
    // An element in another document, or in a tree outside this one, is not shown.
    let dom = &h.page.dom;
    let root = dom.composed_root(n);
    let shown = |v: JsValue| h.try_id(vm, v, HostClass::Node).is_some_and(|id| dom.composed_root(crate::shadow_js::node_id(id)) == root);
    let kept: Vec<JsValue> = elements.iter().copied().filter(|&v| shown(v)).collect();
    if kept.len() == elements.len() { return Ok(*value); }
    if elements[..] == [*value] { return Ok(JsValue::NULL); }
    let array = vm.new_array(kept);
    vm.freeze_object(array);
    Ok(JsValue::from_obj(array))
}

/// Web IDL conversion is shared by Element and ElementInternals. Finish
/// converting the whole sequence before changing the association.
fn element_values(cx: &mut JsContext, v: JsValue, list: bool) -> JsResult<Vec<JsValue>> {
    if v.is_nullish() { return Ok(Vec::new()); }
    let values = if list {
        cx.iterable_to_list(v)?.ok_or_else(|| cx.vm.type_error("Expected a sequence of elements"))?
    } else { vec![v] };
    let (vm, h) = host_parts(cx)?;
    for &value in &values {
        let n = h.node(vm, value, HostClass::Node)?;
        if h.page.dom.element_data(n).is_none() { return Err(vm.type_error("Expected an Element")); }
    }
    Ok(values)
}

fn set_aria_elements(cx: &mut JsContext, t: JsValue, idl: &'static str, v: JsValue, list: bool) -> JsResult<JsValue> {
    let elements = element_values(cx, v, list)?;
    let value = if v.is_nullish() { JsValue::NULL } else if list {
        let array = cx.vm.new_array(elements.clone());
        cx.vm.freeze_object(array);
        JsValue::from_obj(array)
    } else { v };
    aria_elements(cx, t, idl, Some(AriaElements { elements, value }))
}

/// Array-valued attributes cache their last frozen result on the element
/// wrapper. Re-resolve the weak references on each read, including after moves.
fn reflected_elements(cx: &mut JsContext, t: JsValue, name: &'static str, slot: Option<usize>, set: Option<JsValue>) -> JsResult<JsValue> {
    let n = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if h.page.dom.element_data(n).is_none() { return Err(vm.type_error("Expected an Element")); }
        Ok(n)
    })?;
    if let Some(v) = set {
        let elements = element_values(cx, v, slot.is_some())?;
        let (vm, h) = host_parts(cx)?;
        if v.is_nullish() {
            set_attr(h, n, name, None);
        } else {
            let targets = elements.into_iter().map(|value| h.node(vm, value, HostClass::Node)).collect::<JsResult<Vec<_>>>()?;
            set_attr(h, n, name, Some(""));
            h.page.dom.set_attr_targets(n, name, &targets);
        }
        return crate::custom_elements_js::mutated(cx, JsValue::UNDEFINED);
    }
    let (vm, h) = host_parts(cx)?;
    let dom = &h.page.dom;
    let Some(raw) = dom.get_attr(n, name) else { return Ok(JsValue::NULL) };
    let targets = dom.attr_targets(n, name, raw, slot.is_some());
    let Some(slot) = slot else {
        return Ok(targets.first().map_or(JsValue::NULL, |&node| h.wrap_node(vm, node)));
    };
    let obj = h.unwrap_proxy_target(vm, t, HostClass::Node).as_obj().unwrap();
    let values: Vec<_> = targets.into_iter().map(|node| h.wrap_node(vm, node)).collect();
    if let Some(cached) = vm.host_internal(obj).and_then(|v| v.get(slot)).copied() {
        if cached.as_obj().and_then(|o| vm.array_len(o)) == Some(values.len() as u32) {
            let mut same = true;
            for (i, &v) in values.iter().enumerate() {
                if cx.get_index(cached, i)? != v { same = false; break; }
            }
            if same { return Ok(cached); }
        }
    }
    let array = cx.vm.new_array(values);
    cx.vm.freeze_object(array);
    let slots = cx.vm.host_internal_mut(obj).unwrap();
    if slots.len() <= slot { slots.resize(slot + 1, JsValue::UNDEFINED); }
    slots[slot] = JsValue::from_obj(array);
    Ok(slots[slot])
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let p = h.bootstrap_root_proto("ElementInternals");
    method(vm, h.bootstrap_root_proto("HTMLElement"), "attachInternals", 0, attach);
    method(vm, p, "setFormValue", 1, set_form_value);
    method(vm, p, "setValidity", 0, set_validity);
    for key in ["checkValidity", "reportValidity"] {
        method(vm, p, key, 0, |cx, t, _| { let (_, e) = control(cx, t)?; crate::html_controls::check_validity(cx, e, &[]) });
    }
    accessor(vm, p, "shadowRoot", Some(shadow_root), None);
    accessor(vm, p, "form", Some(|cx, t, _| {
        let (n, _) = control(cx, t)?;
        with_host(cx, |vm, h| Ok(form_owner(&h.page.dom, n, n).map_or(JsValue::NULL, |f| h.wrap_node(vm, f))))
    }), None);
    accessor(vm, p, "willValidate", Some(|cx, t, _| {
        let (n, _) = control(cx, t)?;
        with_host(cx, |_, h| Ok(JsValue::from_bool(crate::html_controls::will_validate(&h.page.dom, n))))
    }), None);
    accessor(vm, p, "validity", Some(|cx, t, _| { let (_, e) = control(cx, t)?; crate::html_controls::control_validity(cx, e, &[]) }), None);
    accessor(vm, p, "validationMessage", Some(|cx, t, _| {
        let (n, _) = control(cx, t)?;
        with_host(cx, |vm, h| Ok(vm.new_string(h.custom_elements.internals.get(&n).map_or("", |i| &i.message))))
    }), None);
    accessor(vm, p, "labels", Some(|cx, t, _| { let (_, e) = control(cx, t)?; crate::html_controls::labels(cx, e, &[]) }), None);
    accessor(vm, p, "states", Some(states), None);
    install_states(vm, h);
    macro_rules! aria {
        ($($idl:literal)*) => { for target in [p, h.bootstrap_root_proto("Element")] { $(accessor(vm, target, $idl, Some(|cx, t, _| aria_value(cx, t, $idl, None)),
            Some(|cx, t, a| aria_value(cx, t, $idl, Some(arg(a, 0)))));)* } };
    }
    aria!("role" "ariaAtomic" "ariaAutoComplete" "ariaBrailleLabel" "ariaBrailleRoleDescription" "ariaBusy" "ariaChecked"
        "ariaColCount" "ariaColIndex" "ariaColIndexText" "ariaColSpan" "ariaCurrent" "ariaDescription" "ariaDisabled" "ariaExpanded"
        "ariaHasPopup" "ariaHidden" "ariaInvalid" "ariaKeyShortcuts" "ariaLabel" "ariaLevel" "ariaLive" "ariaModal" "ariaMultiLine"
        "ariaMultiSelectable" "ariaOrientation" "ariaPlaceholder" "ariaPosInSet" "ariaPressed" "ariaReadOnly" "ariaRelevant"
        "ariaRequired" "ariaRoleDescription" "ariaRowCount" "ariaRowIndex" "ariaRowIndexText" "ariaRowSpan" "ariaSelected"
        "ariaSetSize" "ariaSort" "ariaValueMax" "ariaValueMin" "ariaValueNow" "ariaValueText");
    let element = h.bootstrap_root_proto("Element");
    macro_rules! aria_elements {
        ($($idl:literal $attr:literal $slot:expr),*) => { $(
            accessor(vm, p, $idl, Some(|cx, t, _| aria_elements(cx, t, $idl, None)),
                Some(|cx, t, a| set_aria_elements(cx, t, $idl, arg(a, 0), Option::<usize>::is_some(&$slot))));
            accessor(vm, element, $idl, Some(|cx, t, _| reflected_elements(cx, t, $attr, $slot, None)),
                Some(|cx, t, a| reflected_elements(cx, t, $attr, $slot, Some(arg(a, 0)))));
        )* };
    }
    aria_elements!(
        "ariaActiveDescendantElement" "aria-activedescendant" None,
        "ariaControlsElements" "aria-controls" Some(0),
        "ariaDescribedByElements" "aria-describedby" Some(1),
        "ariaDetailsElements" "aria-details" Some(2),
        "ariaErrorMessageElements" "aria-errormessage" Some(3),
        "ariaFlowToElements" "aria-flowto" Some(4),
        "ariaLabelledByElements" "aria-labelledby" Some(5),
        "ariaOwnsElements" "aria-owns" Some(6)
    );
}
