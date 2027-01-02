#![forbid(unsafe_code)]
//! Namespace-aware Attr wrappers, Element attribute APIs (`*AttributeNS`, `*AttributeNode*`),
//! `NamedNodeMap` (`element.attributes`), and `Node.lookupNamespaceURI` / `lookupPrefix` / `isDefaultNamespace`.
use crate::custom_elements_js::{mutated, set_attr as ce_attr};
use crate::js_host::{accessor, arg, method, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost};
use makepad_js::{error::JsResult, vm::Vm};
use makepad_js::{Atom, JsContext, JsValue, PropFlags};
use makepad_web_css::FastSet;
use makepad_web_dom::{Dom, NodeData, NodeId};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use makepad_web_dom::{HTML_NAMESPACE as HTML, XLINK_NAMESPACE as XLINK, XML_NAMESPACE as XML, XMLNS_NAMESPACE as XMLNS};

pub(crate) fn dom_attr_parts(a: &makepad_web_dom::Attr) -> (Option<&'static str>, Option<&str>, &str) {
    let Some(ns) = a.ns.uri() else { return (None, None, &a.name) };
    let (prefix, local) = match a.name.split_once(':') {
        Some((p, l)) => (Some(p), l),
        None => (None, a.name.as_str()),
    };
    (Some(ns), prefix, local)
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Attribute {
    pub ns: Option<String>,
    pub prefix: Option<String>,
    pub local_name: String,
    pub name: String,
    pub value: String,
    pub element: Option<NodeId>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct NsAttr {
    pub ns: Option<String>,
    pub prefix: Option<String>,
    pub local_name: String,
    pub value: String,
    pub node: Option<NodeId>,
}

/// One entry of the effective attribute list, whether or not the element has
/// promoted its plain DOM attributes to namespace-aware entries.
#[derive(Clone, Copy)]
pub(crate) struct AttrRef<'a> {
    pub ns: Option<&'a str>,
    pub prefix: Option<&'a str>,
    pub local: &'a str,
    pub value: &'a str,
}

impl<'a> AttrRef<'a> {
    pub fn qualified_name(&self) -> Cow<'a, str> {
        match self.prefix {
            Some(p) => Cow::Owned(format!("{p}:{}", self.local)),
            None => Cow::Borrowed(self.local),
        }
    }

    fn named(&self, name: &str) -> bool {
        match self.prefix {
            Some(p) => name.strip_prefix(p).and_then(|s| s.strip_prefix(':')) == Some(self.local),
            None => name == self.local,
        }
    }
}

impl NsAttr {
    fn view(&self) -> AttrRef<'_> {
        AttrRef { ns: self.ns.as_deref(), prefix: self.prefix.as_deref(), local: &self.local_name, value: &self.value }
    }
}

#[derive(Default)]
pub(crate) struct Attributes {
    pub nodes: HashMap<NodeId, Attribute>,
    by_element: HashMap<NodeId, HashMap<String, NodeId>>,
    pub ns_attrs: HashMap<NodeId, Vec<NsAttr>>,
    pub option_selected: HashMap<NodeId, bool>,
    /// Messages of `setCustomValidity`.
    pub custom_validity: HashMap<NodeId, String>,
    /// `defaultValue` of an `output` whose `value` was set.
    pub output_default: HashMap<NodeId, String>,
    /// `input.indeterminate`.
    pub indeterminate: HashSet<NodeId>,
    pub element_nonces: HashMap<NodeId, String>,
    pub text_selection: HashMap<NodeId, (usize, usize, &'static str)>,
    pub image_submit_coords: HashMap<NodeId, (i32, i32)>,
    /// The files of the file inputs, traced through their elements.
    pub chosen_files: HashMap<NodeId, crate::blob_js::ChosenFiles>,
    /// The forms whose `submit` event is being dispatched.
    pub submitting: HashSet<NodeId>,
    /// The forms whose entry list is being constructed.
    pub listing_entries: HashSet<NodeId>,
}

impl Attributes {
    pub fn prune(&mut self, freed: &FastSet<NodeId>) {
        self.nodes.retain(|n, _| !freed.contains(n));
        self.by_element.retain(|el, attrs| {
            attrs.retain(|_, n| !freed.contains(n));
            !freed.contains(el) && !attrs.is_empty()
        });
        self.ns_attrs.retain(|el, list| {
            for a in list.iter_mut() {
                if a.node.is_some_and(|n| freed.contains(&n)) { a.node = None; }
            }
            !freed.contains(el)
        });
        self.option_selected.retain(|el, _| !freed.contains(el));
        self.custom_validity.retain(|el, _| !freed.contains(el));
        self.output_default.retain(|el, _| !freed.contains(el));
        self.indeterminate.retain(|el| !freed.contains(el));
        self.element_nonces.retain(|el, _| !freed.contains(el));
        self.text_selection.retain(|el, _| !freed.contains(el));
        self.image_submit_coords.retain(|el, _| !freed.contains(el));
        self.chosen_files.retain(|el, _| !freed.contains(el));
    }

    pub fn removed(&mut self, el: NodeId, name: &str, old: &str) {
        if let Some(n) = self.by_element.get_mut(&el).and_then(|attrs| attrs.remove(name)) {
            if let Some(attr) = self.nodes.get_mut(&n) {
                attr.element = None;
                attr.value = old.into();
            }
        }
        if let Some(list) = self.ns_attrs.get_mut(&el) {
            if let Some(pos) = list.iter().position(|a| a.ns.is_none() && a.local_name == name) {
                let removed = list.remove(pos);
                if let Some(n) = removed.node {
                    if let Some(attr) = self.nodes.get_mut(&n) {
                        attr.element = None;
                        attr.value = old.into();
                    }
                }
            }
        }
    }

    /// Keeps `ns_attrs` synchronized when plain `dom.set_attr` sets a null-namespace attribute.
    pub fn sync_plain_set(&mut self, el: NodeId, name: &str, value: &str) {
        let Some(list) = self.ns_attrs.get_mut(&el) else { return };
        if let Some(existing) = list.iter_mut().find(|a| a.ns.is_none() && a.local_name == name) {
            existing.value = value.to_owned();
            if let Some(n) = existing.node {
                if let Some(attr) = self.nodes.get_mut(&n) { attr.value = value.to_owned(); }
            }
        } else {
            let node = self.by_element.get(&el).and_then(|m| m.get(name).copied());
            list.push(NsAttr { ns: None, prefix: None, local_name: name.to_owned(), value: value.to_owned(), node });
        }
    }

    /// Promotes an element's plain DOM attributes into `ns_attrs` if not already promoted.
    pub fn ensure_list(&mut self, dom: &Dom, el: NodeId) -> &mut Vec<NsAttr> {
        self.ns_attrs.entry(el).or_insert_with(|| {
            dom.element_data(el).map_or_else(Vec::new, |e| {
                e.attrs.iter().map(|a| {
                    let (ns, prefix, local_name) = dom_attr_parts(a);
                    let node = if ns.is_none() { self.by_element.get(&el).and_then(|m| m.get(a.name.as_str()).copied()) } else { None };
                    NsAttr {
                        ns: ns.map(str::to_owned), prefix: prefix.map(str::to_owned),
                        local_name: local_name.to_owned(), value: a.value.to_string(), node,
                    }
                }).collect()
            })
        })
    }

    pub fn copy_for_clone(&mut self, src: NodeId, dst: NodeId) {
        if let Some(mut list) = self.ns_attrs.get(&src).cloned() {
            for attr in &mut list { attr.node = None; }
            self.ns_attrs.insert(dst, list);
        }
    }

    /// The ordered list, with constant-time length and indexed access.
    pub fn iter<'a>(&'a self, dom: &'a Dom, el: NodeId) -> impl ExactSizeIterator<Item = AttrRef<'a>> + Clone {
        let promoted = self.ns_attrs.get(&el);
        let plain = dom.element_data(el).map_or(&[][..], |e| e.attrs.as_slice());
        (0..promoted.map_or(plain.len(), Vec::len)).map(move |i| {
            if let Some(list) = promoted { return list[i].view(); }
            let a = &plain[i];
            let (ns, prefix, local) = dom_attr_parts(a);
            AttrRef { ns, prefix, local, value: &a.value }
        })
    }
}

pub(crate) fn valid_attr_name(name: &str) -> bool {
    makepad_web_dom::is_valid_attribute_local_name(name)
}

pub(crate) fn validate_attr_ns(
    vm: &mut Vm,
    h: &WebHost,
    ns: Option<&str>,
    qname: &str,
) -> JsResult<(Option<String>, Option<String>, String)> {
    use makepad_web_dom::{validate_and_extract_attr_ns, NameValidationError};
    validate_and_extract_attr_ns(ns, qname)
        .map(|(n, p, l)| (n.map(str::to_owned), p.map(str::to_owned), l.to_owned()))
        .map_err(|err| match err {
            NameValidationError::InvalidCharacter => {
                h.dom_exception(vm, "InvalidCharacterError", "Invalid attribute name")
            }
            NameValidationError::Namespace => {
                h.dom_exception(vm, "NamespaceError", "Invalid namespace for attribute")
            }
        })
}

impl WebHost {
    pub(crate) fn has_html_owner(&self, n: NodeId) -> bool {
        self.documents.xml.is_empty() || !self.documents.xml.contains(&self.owner_document(n))
    }

    pub(crate) fn is_html_element_in_html_doc(&self, el: NodeId) -> bool {
        self.page.dom.element_data(el).is_some_and(|e| self.element_namespace(el, e.ns).0 == HTML)
            && self.has_html_owner(el)
    }

    fn normalize_attr_name<'a>(&self, el: NodeId, raw: &'a str) -> Cow<'a, str> {
        if raw.bytes().any(|b| b.is_ascii_uppercase()) && self.is_html_element_in_html_doc(el) {
            Cow::Owned(raw.to_ascii_lowercase())
        } else {
            Cow::Borrowed(raw)
        }
    }

    pub fn attr_value<'a>(&'a self, attr: &'a Attribute) -> &'a str {
        if let Some(el) = attr.element {
            if let Some(list) = self.attrs.ns_attrs.get(&el) {
                if let Some(found) = list.iter().find(|a| a.ns == attr.ns && a.local_name == attr.local_name) {
                    return &found.value;
                }
            } else if attr.ns.is_none() {
                if let Some(v) = self.page.dom.get_attr(el, &attr.name) {
                    return v;
                }
            }
        }
        &attr.value
    }

    pub fn attr_node(&mut self, vm: &mut Vm, doc: NodeId, el: Option<NodeId>, name: String) -> JsResult<JsValue> {
        self.attr_node_ns(vm, doc, el, None, None, name)
    }

    pub fn attr_node_ns(&mut self, vm: &mut Vm, doc: NodeId, el: Option<NodeId>, ns: Option<String>, prefix: Option<String>, local_name: String) -> JsResult<JsValue> {
        let qname = match &prefix { Some(p) => format!("{p}:{local_name}"), None => local_name.clone() };
        if let Some(el) = el {
            if ns.is_some() { self.attrs.ensure_list(&self.page.dom, el); }
            if let Some(list) = self.attrs.ns_attrs.get(&el) {
                if let Some(n) = list.iter().find(|a| a.ns == ns && a.local_name == local_name).and_then(|a| a.node) {
                    return Ok(self.wrap_node(vm, n));
                }
            } else if ns.is_none() {
                if let Some(n) = self.attrs.by_element.get(&el).and_then(|attrs| attrs.get(&qname)).copied() {
                    return Ok(self.wrap_node(vm, n));
                }
            }
        }
        crate::dom_bindings::reserve(vm, self, 1)?;
        let n = self.page.dom.create_fragment();
        let initial_val = if let Some(el) = el {
            if let Some(list) = self.attrs.ns_attrs.get_mut(&el) {
                if let Some(slot) = list.iter_mut().find(|a| a.ns == ns && a.local_name == local_name) {
                    slot.node = Some(n);
                    slot.value.clone()
                } else { String::new() }
            } else {
                if ns.is_none() { self.attrs.by_element.entry(el).or_default().insert(qname.clone(), n); }
                self.page.dom.get_attr(el, &qname).unwrap_or("").to_owned()
            }
        } else { String::new() };
        self.attrs.nodes.insert(n, Attribute { ns, prefix, local_name, name: qname, value: initial_val, element: el });
        self.set_owner(n, doc);
        self.detached_roots.insert(n);
        Ok(self.wrap_node(vm, n))
    }

    pub fn attr_set(&mut self, n: NodeId, s: &str) {
        let Some((el, ns, local_name, name)) = self.attrs.nodes.get(&n).map(|a| (a.element, a.ns.clone(), a.local_name.clone(), a.name.clone())) else { return };
        if let Some(el) = el {
            if ns.is_none() {
                ce_attr(self, el, &name, Some(s));
                crate::elem_bindings::changed(self, el, &name);
            } else {
                let old = self.attrs.ns_attrs.get_mut(&el).and_then(|list| {
                    let slot = list.iter_mut().find(|a| a.ns == ns && a.local_name == local_name)?;
                    let prev = std::mem::replace(&mut slot.value, s.into());
                    Some(prev)
                });
                if let Some(attr) = self.attrs.nodes.get_mut(&n) { attr.value = s.into(); }
                self.dirty.style |= self.is_in_active_doc(el);
                crate::observers_js::record_ns_attr_mutation(self, el, ns.as_deref(), &local_name, old);
            }
        } else if let Some(attr) = self.attrs.nodes.get_mut(&n) {
            attr.value = s.into();
        }
    }

    pub(crate) fn get_attr_qualified(&self, el: NodeId, raw: &str) -> Option<&str> {
        let key = self.normalize_attr_name(el, raw);
        if let Some(list) = self.attrs.ns_attrs.get(&el) {
            list.iter().find(|a| a.view().named(&key)).map(|a| a.value.as_str())
        } else {
            self.page.dom.get_attr(el, &key)
        }
    }

    pub(crate) fn change_plain_attr(&mut self, el: NodeId, name: &str, value: Option<&str>) {
        ce_attr(self, el, name, value);
        crate::elem_bindings::changed(self, el, name);
    }

    pub(crate) fn set_attr_qualified(&mut self, vm: &mut Vm, el: NodeId, raw: &str, value: &str) -> JsResult<()> {
        if !valid_attr_name(raw) {
            return Err(self.dom_exception(vm, "InvalidCharacterError", "Invalid attribute name"));
        }
        let key = self.normalize_attr_name(el, raw);
        if let Some(slot) = self.attrs.ns_attrs.get_mut(&el).and_then(|l| l.iter_mut().find(|a| a.view().named(&key))) {
            slot.value = value.to_owned();
            if let Some(attr) = slot.node.and_then(|n| self.attrs.nodes.get_mut(&n)) { attr.value = value.to_owned(); }
            if slot.ns.is_some() { return Ok(()); }
        }
        if key == "open" { self.queue_handled(vm); }
        self.change_plain_attr(el, &key, Some(value));
        Ok(())
    }

    pub(crate) fn remove_attr_qualified(&mut self, el: NodeId, raw: &str) -> bool {
        let key = self.normalize_attr_name(el, raw);
        self.remove_list_entry(el, |a| a.named(&key)).is_some() || self.remove_plain_attr(el, &key)
    }

    pub(crate) fn set_attr_ns(&mut self, vm: &mut Vm, el: NodeId, ns: Option<&str>, qname: &str, value: &str) -> JsResult<()> {
        let (ns, prefix, local_name) = validate_attr_ns(vm, self, ns, qname)?;
        if ns.is_none() && !self.attrs.ns_attrs.contains_key(&el) {
            self.change_plain_attr(el, &local_name, Some(value));
            return Ok(());
        }
        let list = self.attrs.ensure_list(&self.page.dom, el);
        let old = if let Some(slot) = list.iter_mut().find(|a| a.ns == ns && a.local_name == local_name) {
            let old = std::mem::replace(&mut slot.value, value.to_owned());
            if let Some(attr) = slot.node.and_then(|n| self.attrs.nodes.get_mut(&n)) { attr.value = value.to_owned(); }
            Some(old)
        } else {
            list.push(NsAttr { ns: ns.clone(), prefix, local_name: local_name.clone(), value: value.to_owned(), node: None });
            None
        };
        if ns.is_none() {
            self.change_plain_attr(el, &local_name, Some(value));
        } else {
            let added = old.is_none();
            self.dirty.style |= self.is_in_active_doc(el);
            crate::observers_js::record_ns_attr_mutation(self, el, ns.as_deref(), &local_name, old);
            // An SVG <image> loads what xlink:href names.
            if ns.as_deref() == Some(XLINK) && local_name == "href" {
                if added { crate::scripts::script_connected(self, el); }
                crate::media_js::picture_attr_changed(self, el, "href");
            }
        }
        Ok(())
    }

    pub(crate) fn get_attr_ns(&self, el: NodeId, ns: Option<&str>, local: &str) -> Option<&str> {
        let ns = ns.filter(|s| !s.is_empty());
        if ns.is_none() && !self.attrs.ns_attrs.contains_key(&el) {
            return self.page.dom.get_attr(el, local);
        }
        self.attrs.iter(&self.page.dom, el).find(|a| a.ns == ns && a.local == local).map(|a| a.value)
    }

    /// SVG 2 gives href precedence even when its value is empty.
    pub(crate) fn svg_href(&self, el: NodeId) -> Option<&str> {
        self.get_attr_ns(el, None, "href").or_else(|| self.get_attr_ns(el, Some(XLINK), "href"))
    }

    /// Detach the Attr wrapper before firing change hooks.
    fn remove_list_entry(&mut self, el: NodeId, matches: impl Fn(AttrRef<'_>) -> bool) -> Option<NsAttr> {
        let list = self.attrs.ns_attrs.get_mut(&el)?;
        let pos = list.iter().position(|a| matches(a.view()))?;
        let removed = list.remove(pos);
        if let Some(attr) = removed.node.and_then(|n| self.attrs.nodes.get_mut(&n)) {
            attr.element = None;
            attr.value = removed.value.clone();
        }
        if removed.ns.is_none() { self.change_plain_attr(el, &removed.local_name, None); }
        Some(removed)
    }

    fn remove_plain_attr(&mut self, el: NodeId, key: &str) -> bool {
        if !self.page.dom.has_attr(el, key) { return false; }
        self.change_plain_attr(el, key, None);
        true
    }

    pub(crate) fn remove_attr_ns(&mut self, el: NodeId, ns: Option<&str>, local: &str) -> bool {
        let ns = ns.filter(|s| !s.is_empty());
        let Some(removed) = self.remove_list_entry(el, |a| a.ns == ns && a.local == local) else {
            return ns.is_none() && self.remove_plain_attr(el, local);
        };
        if ns.is_some() {
            crate::observers_js::record_ns_attr_mutation(self, el, ns, local, Some(removed.value));
        }
        true
    }
}

fn opt_ns(cx: &mut JsContext, v: JsValue) -> JsResult<Option<String>> {
    if v.is_nullish() { Ok(None) } else {
        let s = cx.to_string(v)?.to_string();
        Ok((!s.is_empty()).then_some(s))
    }
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let el = h.bootstrap_root_proto("Element");
    let doc = h.bootstrap_root_proto("Document");
    let attr = h.bootstrap_root_proto("Attr");
    let node = h.bootstrap_root_proto("Node");

    method(vm, el, "setAttributeNS", 3, |cx, t, a| {
        if a.len() < 3 { return Err(cx.vm.type_error("setAttributeNS requires 3 arguments")); }
        let ns = opt_ns(cx, a[0])?;
        let qname = cx.to_string(a[1])?.to_string();
        let local = qname.split_once(':').map_or(&*qname, |(_, local)| local);
        let val = crate::trusted_types_js::verify_attr_of(cx, t, Some(ns.as_deref().unwrap_or_default()), local, a[2])?;
        let val = cx.to_string(val)?.to_string();
        with_dom_node(cx, t, |vm, h, el| {
            h.set_attr_ns(vm, el, ns.as_deref(), &qname, &val)?;
            Ok(JsValue::UNDEFINED)
        })?;
        mutated(cx, JsValue::UNDEFINED)
    });
    method(vm, el, "getAttributeNS", 2, |cx, t, a| {
        if a.len() < 2 { return Err(cx.vm.type_error("getAttributeNS requires 2 arguments")); }
        let ns = opt_ns(cx, a[0])?;
        let local = cx.to_string(a[1])?.to_string();
        let (vm, h, el) = node_parts(cx, t)?;
        Ok(h.get_attr_ns(el, ns.as_deref(), &local).map_or(JsValue::NULL, |s| vm.new_string(s)))
    });
    method(vm, el, "hasAttributeNS", 2, |cx, t, a| {
        if a.len() < 2 { return Err(cx.vm.type_error("hasAttributeNS requires 2 arguments")); }
        let ns = opt_ns(cx, a[0])?;
        let local = cx.to_string(a[1])?.to_string();
        let (_, h, el) = node_parts(cx, t)?;
        Ok(JsValue::from_bool(h.get_attr_ns(el, ns.as_deref(), &local).is_some()))
    });
    method(vm, el, "removeAttributeNS", 2, |cx, t, a| {
        if a.len() < 2 { return Err(cx.vm.type_error("removeAttributeNS requires 2 arguments")); }
        let ns = opt_ns(cx, a[0])?;
        let local = cx.to_string(a[1])?.to_string();
        with_dom_node(cx, t, |_, h, el| {
            h.remove_attr_ns(el, ns.as_deref(), &local);
            Ok(JsValue::UNDEFINED)
        })?;
        mutated(cx, JsValue::UNDEFINED)
    });
    method(vm, el, "getAttributeNode", 1, |cx, t, a| {
        if a.is_empty() { return Err(cx.vm.type_error("Missing attribute name")); }
        let key = cx.to_string(a[0])?.to_string();
        let (vm, h, el) = node_parts(cx, t)?;
        get_attr_node_qualified(vm, h, el, &key)
    });
    method(vm, el, "getAttributeNodeNS", 2, |cx, t, a| {
        if a.len() < 2 { return Err(cx.vm.type_error("Missing arguments")); }
        let ns = opt_ns(cx, a[0])?;
        let local = cx.to_string(a[1])?.to_string();
        let (vm, h, el) = node_parts(cx, t)?;
        get_attr_node_ns(vm, h, el, ns.as_deref(), &local)
    });
    for name in ["setAttributeNode", "setAttributeNodeNS"] {
        method(vm, el, name, 1, |cx, t, a| {
            if a.is_empty() { return Err(cx.vm.type_error("Missing Attr argument")); }
            verify_attr_node(cx, t, a[0])?;
            let val = with_dom_node(cx, t, |vm, h, el| {
                let attr_n = h.node(vm, a[0], HostClass::Node)?;
                set_attr_node(vm, h, el, attr_n)
            })?;
            mutated(cx, val)
        });
    }
    method(vm, el, "removeAttributeNode", 1, |cx, t, a| {
        if a.is_empty() { return Err(cx.vm.type_error("Missing Attr argument")); }
        let val = with_dom_node(cx, t, |vm, h, el| {
            let attr_n = h.node(vm, a[0], HostClass::Node)?;
            remove_attr_node(vm, h, el, attr_n)
        })?;
        mutated(cx, val)
    });
    method(vm, doc, "createAttribute", 1, |cx, t, a| {
        if a.is_empty() { return Err(cx.vm.type_error("Missing attribute name")); }
        crate::dom_bindings::maybe_reap_dom(cx, 2)?;
        let raw = cx.to_string(a[0])?.to_string();
        let (vm, h) = host_parts(cx)?;
        let doc = h.document_receiver(vm, t)?;
        if !valid_attr_name(&raw) {
            return Err(h.dom_exception(vm, "InvalidCharacterError", "Invalid attribute name"));
        }
        let name = if h.documents.xml.contains(&doc) { raw } else { raw.to_ascii_lowercase() };
        h.attr_node(vm, doc, None, name)
    });
    method(vm, doc, "createAttributeNS", 2, |cx, t, a| {
        if a.len() < 2 { return Err(cx.vm.type_error("createAttributeNS requires 2 arguments")); }
        crate::dom_bindings::maybe_reap_dom(cx, 2)?;
        let ns = opt_ns(cx, a[0])?;
        let qname = cx.to_string(a[1])?.to_string();
        let (vm, h) = host_parts(cx)?;
        let doc = h.document_receiver(vm, t)?;
        let (ns, prefix, local) = validate_attr_ns(vm, h, ns.as_deref(), &qname)?;
        h.attr_node_ns(vm, doc, None, ns, prefix, local)
    });
    method(vm, node, "lookupNamespaceURI", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let prefix = opt_ns(cx, a[0])?;
        let (vm, h, n) = node_parts(cx, t)?;
        Ok(locate_namespace(h, n, prefix.as_deref()).map_or(JsValue::NULL, |s| vm.new_string(s)))
    });
    method(vm, node, "isDefaultNamespace", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let ns = opt_ns(cx, arg(a, 0))?;
        let (_, h, n) = node_parts(cx, t)?;
        let default_ns = locate_namespace(h, n, None);
        Ok(JsValue::from_bool(default_ns == ns.as_deref()))
    });
    method(vm, node, "lookupPrefix", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let ns = opt_ns(cx, arg(a, 0))?;
        let (vm, h, n) = node_parts(cx, t)?;
        let Some(ns) = ns.as_deref() else { return Ok(JsValue::NULL) };
        Ok(locate_prefix(h, n, ns).map_or(JsValue::NULL, |s| vm.new_string(s)))
    });
    macro_rules! prop {($($k:literal),+) => {$(accessor(vm,attr,$k,Some(|cx,t,_|get(cx,t,$k)),None);)+};}
    prop!("name", "ownerElement", "localName", "specified", "namespaceURI", "prefix");
    accessor(vm, attr, "value", Some(|cx, t, _| get(cx, t, "value")), Some(|cx, t, a| {
        let v = crate::trusted_types_js::verify_attr_node(cx, t, arg(a, 0))?;
        let s = cx.to_string(v)?.to_string();
        with_dom_node(cx, t, |vm, h, n| {
            if !h.attrs.nodes.contains_key(&n) { return Err(vm.type_error("Expected Attr")); }
            h.attr_set(n, &s);
            Ok(())
        })?;
        mutated(cx, JsValue::UNDEFINED)
    }));
}

/// Puts the value of attribute node `attr`, which is to become one of element `el`, through the
/// check that writing it there takes.
pub(crate) fn verify_attr_node(cx: &mut JsContext, el: JsValue, attr: JsValue) -> JsResult<()> {
    let Some((n, ns, local, value)) = with_dom_node(cx, attr, |_, h, n| {
        Ok(h.attrs.nodes.get(&n).map(|a| (n, a.ns.clone().unwrap_or_default(), a.local_name.clone(), h.attr_value(a).to_owned())))
    })? else { return Ok(()) };
    let given = cx.vm.new_string(&value);
    let verified = crate::trusted_types_js::verify_attr_of(cx, el, Some(&ns), &local, given)?;
    let verified = cx.to_string(verified)?.to_string();
    // The policy callback may have attached the Attr elsewhere. Its new owner
    // must not receive the result of a policy check made for this element.
    with_host(cx, |_, h| {
        if let Some(a) = h.attrs.nodes.get_mut(&n).filter(|a| a.element.is_none()) { a.value = verified; }
        Ok(())
    })?;
    Ok(())
}

fn get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    let attr = h.attrs.nodes.get(&n).ok_or_else(|| vm.type_error("Expected Attr"))?;
    Ok(match key {
        "name" => vm.new_string(&attr.name),
        "localName" => vm.new_string(&attr.local_name),
        "prefix" => attr.prefix.as_deref().map_or(JsValue::NULL, |s| vm.new_string(s)),
        "namespaceURI" => attr.ns.as_deref().map_or(JsValue::NULL, |s| vm.new_string(s)),
        "ownerElement" => attr.element.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)),
        "specified" => JsValue::TRUE,
        "value" => vm.new_string(h.attr_value(attr)),
        _ => JsValue::NULL,
    })
}

pub(crate) fn get_attr_node_qualified(vm: &mut Vm, h: &mut WebHost, el: NodeId, raw: &str) -> JsResult<JsValue> {
    let key = h.normalize_attr_name(el, raw);
    let doc = h.owner_document(el);
    let Some(a) = h.attrs.iter(&h.page.dom, el).find(|a| a.named(&key)) else { return Ok(JsValue::NULL) };
    h.attr_node_ns(vm, doc, Some(el), a.ns.map(str::to_owned), a.prefix.map(str::to_owned), a.local.to_owned())
}

pub(crate) fn get_attr_node_ns(vm: &mut Vm, h: &mut WebHost, el: NodeId, ns: Option<&str>, local: &str) -> JsResult<JsValue> {
    let ns = ns.filter(|s| !s.is_empty());
    let doc = h.owner_document(el);
    if ns.is_some() && !h.attrs.ns_attrs.contains_key(&el) { h.attrs.ensure_list(&h.page.dom, el); }
    if let Some((a_ns, prefix, a_local)) = h.attrs.ns_attrs.get(&el).and_then(|l| {
        l.iter().find(|a| a.ns.as_deref() == ns && a.local_name == local).map(|a| (a.ns.clone(), a.prefix.clone(), a.local_name.clone()))
    }) {
        return h.attr_node_ns(vm, doc, Some(el), a_ns, prefix, a_local);
    }
    if ns.is_none() && h.page.dom.has_attr(el, local) {
        return h.attr_node(vm, doc, Some(el), local.to_owned());
    }
    Ok(JsValue::NULL)
}

pub(crate) fn set_attr_node(vm: &mut Vm, h: &mut WebHost, el: NodeId, attr_n: NodeId) -> JsResult<JsValue> {
    let Some(attr) = h.attrs.nodes.get(&attr_n).cloned() else {
        return Err(vm.type_error("Expected Attr"));
    };
    if let Some(owner) = attr.element {
        if owner == el { return Ok(h.wrap_node(vm, attr_n)); }
        return Err(h.dom_exception(vm, "InUseAttributeError", "Attribute is already in use"));
    }
    let val = attr.value.clone();
    let doc = h.owner_document(el);
    let dom = &h.page.dom;
    let list = h.attrs.ensure_list(dom, el);
    let existing = list.iter().position(|a| a.ns == attr.ns && a.local_name == attr.local_name);
    let old_val = if let Some(pos) = existing {
        let old = list[pos].clone();
        let old_node = match old.node {
            Some(n) => {
                if let Some(a) = h.attrs.nodes.get_mut(&n) { a.element = None; a.value = old.value.clone(); }
                Some(n)
            }
            None => {
                crate::dom_bindings::reserve(vm, h, 1)?;
                let n = h.page.dom.create_fragment();
                h.attrs.nodes.insert(n, Attribute {
                    ns: old.ns.clone(), prefix: old.prefix.clone(), local_name: old.local_name.clone(),
                    name: old.view().qualified_name().into_owned(), value: old.value.clone(), element: None,
                });
                h.own_detached(n, doc);
                Some(n)
            }
        };
        let list = h.attrs.ns_attrs.get_mut(&el).unwrap();
        list[pos] = NsAttr { ns: attr.ns.clone(), prefix: attr.prefix.clone(), local_name: attr.local_name.clone(), value: val.clone(), node: Some(attr_n) };
        old_node
    } else {
        list.push(NsAttr { ns: attr.ns.clone(), prefix: attr.prefix.clone(), local_name: attr.local_name.clone(), value: val.clone(), node: Some(attr_n) });
        None
    };
    h.attrs.nodes.get_mut(&attr_n).unwrap().element = Some(el);
    h.set_owner(attr_n, doc);
    if attr.ns.is_none() {
        h.change_plain_attr(el, &attr.local_name, Some(&val));
    }
    Ok(old_val.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
}

pub(crate) fn remove_attr_node(vm: &mut Vm, h: &mut WebHost, el: NodeId, attr_n: NodeId) -> JsResult<JsValue> {
    let Some(attr) = h.attrs.nodes.get(&attr_n).cloned() else {
        return Err(vm.type_error("Expected Attr"));
    };
    if attr.element != Some(el) {
        return Err(h.dom_exception(vm, "NotFoundError", "Attribute not found on element"));
    }
    let cur_val = h.attr_value(&attr).to_owned();
    if let Some(list) = h.attrs.ns_attrs.get_mut(&el) {
        if let Some(pos) = list.iter().position(|a| a.node == Some(attr_n) || (a.ns == attr.ns && a.local_name == attr.local_name)) {
            list.remove(pos);
        }
    }
    if let Some(a) = h.attrs.nodes.get_mut(&attr_n) { a.element = None; a.value = cur_val; }
    if attr.ns.is_none() {
        h.change_plain_attr(el, &attr.local_name, None);
    }
    Ok(h.wrap_node(vm, attr_n))
}

#[path = "attributes_map.rs"] mod map;
use map::{locate_namespace, locate_prefix};
pub(crate) use map::{build_named_node_map, build_named_node_map_handler, install_named_node_map};
