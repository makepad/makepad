//! Namespace-aware Attr wrappers, Element attribute APIs (`*AttributeNS`, `*AttributeNode*`),
//! `NamedNodeMap` (`element.attributes`), and `Node.lookupNamespaceURI` / `lookupPrefix` / `isDefaultNamespace`.
use crate::custom_elements_js::{mutated, set_attr as ce_attr};
use crate::js_host::{accessor, arg, field, method, with_host, HostClass, WebHost};
use makepad_js::{error::JsResult, vm::Vm};
use makepad_js::{Atom, JsContext, JsValue, ObjectKind, PropFlags};
use makepad_web_dom::{Dom, NodeData, NodeId};
use std::collections::{HashMap, HashSet};

const XML: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS: &str = "http://www.w3.org/2000/xmlns/";
const XLINK: &str = "http://www.w3.org/1999/xlink";
const HTML: &str = "http://www.w3.org/1999/xhtml";

fn dom_attr_parts(a: &makepad_web_dom::Attr) -> (Option<String>, Option<String>, String) {
    use makepad_web_dom::AttrNamespace;
    let ns = match a.ns {
        AttrNamespace::None => return (None, None, a.name.clone()),
        AttrNamespace::XLink => XLINK,
        AttrNamespace::Xml => XML,
        AttrNamespace::Xmlns => XMLNS,
    };
    let (prefix, local) = match a.name.split_once(':') {
        Some((p, l)) => (Some(p.to_owned()), l.to_owned()),
        None => (None, a.name.clone()),
    };
    (Some(ns.to_owned()), prefix, local)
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

impl NsAttr {
    pub fn qualified_name(&self) -> String {
        match &self.prefix {
            Some(p) => format!("{p}:{}", self.local_name),
            None => self.local_name.clone(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Attributes {
    pub nodes: HashMap<NodeId, Attribute>,
    by_element: HashMap<NodeId, HashMap<String, NodeId>>,
    pub ns_attrs: HashMap<NodeId, Vec<NsAttr>>,
    pub option_selected: HashMap<NodeId, bool>,
    pub element_nonces: HashMap<NodeId, String>,
    pub text_selection: HashMap<NodeId, (usize, usize, &'static str)>,
    pub image_submit_coords: HashMap<NodeId, (i32, i32)>,
}

impl Attributes {
    pub fn prune(&mut self, freed: &HashSet<NodeId>) {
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
        self.element_nonces.retain(|el, _| !freed.contains(el));
        self.text_selection.retain(|el, _| !freed.contains(el));
        self.image_submit_coords.retain(|el, _| !freed.contains(el));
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
                    let node = if ns.is_none() { self.by_element.get(&el).and_then(|m| m.get(&a.name).copied()) } else { None };
                    NsAttr { ns, prefix, local_name, value: a.value.clone(), node }
                }).collect()
            })
        })
    }

    pub fn copy_for_clone(&mut self, dom: &Dom, src: NodeId, dst: NodeId) {
        if let Some(list) = self.ns_attrs.get(&src).cloned() {
            let cloned: Vec<NsAttr> = list.into_iter().map(|mut a| { a.node = None; a }).collect();
            self.ns_attrs.insert(dst, cloned);
        } else {
            let _ = dom;
        }
    }

    /// Effective ordered attribute list of `el`: `(ns, prefix, local_name, qualified_name, value)`.
    pub fn snapshot(&self, dom: &Dom, el: NodeId) -> Vec<(Option<String>, Option<String>, String, String, String)> {
        if let Some(list) = self.ns_attrs.get(&el) {
            return list.iter().map(|a| (a.ns.clone(), a.prefix.clone(), a.local_name.clone(), a.qualified_name(), a.value.clone())).collect();
        }
        dom.element_data(el).map_or_else(Vec::new, |e| {
            e.attrs.iter().map(|a| {
                let (ns, prefix, local) = dom_attr_parts(a);
                (ns, prefix, local, a.name.clone(), a.value.clone())
            }).collect()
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
    pub(crate) fn is_html_element_in_html_doc(&self, el: NodeId) -> bool {
        self.page.dom.element_data(el).is_some_and(|e| self.element_namespace(el, e.ns).0 == HTML)
            && !self.documents.xml.contains(&self.owner_document(el))
    }

    pub(crate) fn normalize_attr_name(&self, el: NodeId, raw: &str) -> String {
        if self.is_html_element_in_html_doc(el) { raw.to_ascii_lowercase() } else { raw.to_owned() }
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
                self.dirty.style = true;
                crate::observers_js::record_ns_attr_mutation(self, el, ns.as_deref(), &local_name, old);
            }
        } else if let Some(attr) = self.attrs.nodes.get_mut(&n) {
            attr.value = s.into();
        }
    }

    pub(crate) fn get_attr_qualified(&self, el: NodeId, raw: &str) -> Option<String> {
        let key = self.normalize_attr_name(el, raw);
        if let Some(list) = self.attrs.ns_attrs.get(&el) {
            list.iter().find(|a| a.qualified_name() == key).map(|a| a.value.clone())
        } else {
            self.page.dom.get_attr(el, &key).map(str::to_owned)
        }
    }

    pub(crate) fn set_attr_qualified(&mut self, vm: &mut Vm, el: NodeId, raw: &str, value: &str) -> JsResult<()> {
        if !valid_attr_name(raw) {
            return Err(self.dom_exception(vm, "InvalidCharacterError", "Invalid attribute name"));
        }
        let key = self.normalize_attr_name(el, raw);
        if let Some(list) = self.attrs.ns_attrs.get_mut(&el) {
            if let Some(slot) = list.iter_mut().find(|a| a.qualified_name() == key) {
                let is_null_ns = slot.ns.is_none();
                slot.value = value.to_owned();
                if let Some(n) = slot.node {
                    if let Some(attr) = self.attrs.nodes.get_mut(&n) { attr.value = value.to_owned(); }
                }
                if is_null_ns {
                    ce_attr(self, el, &key, Some(value));
                    crate::elem_bindings::changed(self, el, &key);
                }
                return Ok(());
            }
        }
        ce_attr(self, el, &key, Some(value));
        crate::elem_bindings::changed(self, el, &key);
        Ok(())
    }

    pub(crate) fn remove_attr_qualified(&mut self, el: NodeId, raw: &str) -> bool {
        let key = self.normalize_attr_name(el, raw);
        if let Some(pos) = self.attrs.ns_attrs.get(&el).and_then(|l| l.iter().position(|a| a.qualified_name() == key)) {
            let removed = self.attrs.ns_attrs.get_mut(&el).unwrap().remove(pos);
            if let Some(n) = removed.node {
                if let Some(attr) = self.attrs.nodes.get_mut(&n) {
                    attr.element = None;
                    attr.value = removed.value.clone();
                }
            }
            if removed.ns.is_none() {
                ce_attr(self, el, &removed.local_name, None);
                crate::elem_bindings::changed(self, el, &removed.local_name);
            }
            return true;
        }
        let had = self.page.dom.has_attr(el, &key);
        if had {
            ce_attr(self, el, &key, None);
            crate::elem_bindings::changed(self, el, &key);
        }
        had
    }

    pub(crate) fn set_attr_ns(&mut self, vm: &mut Vm, el: NodeId, ns: Option<&str>, qname: &str, value: &str) -> JsResult<()> {
        let (ns, prefix, local_name) = validate_attr_ns(vm, self, ns, qname)?;
        if ns.is_none() && !self.attrs.ns_attrs.contains_key(&el) {
            ce_attr(self, el, &local_name, Some(value));
            crate::elem_bindings::changed(self, el, &local_name);
            return Ok(());
        }
        let dom = &self.page.dom;
        let list = self.attrs.ensure_list(dom, el);
        if let Some(slot) = list.iter_mut().find(|a| a.ns == ns && a.local_name == local_name) {
            let is_null_ns = slot.ns.is_none();
            let old = std::mem::replace(&mut slot.value, value.to_owned());
            if let Some(n) = slot.node {
                if let Some(attr) = self.attrs.nodes.get_mut(&n) { attr.value = value.to_owned(); }
            }
            if is_null_ns {
                ce_attr(self, el, &local_name, Some(value));
                crate::elem_bindings::changed(self, el, &local_name);
            } else {
                self.dirty.style = true;
                crate::observers_js::record_ns_attr_mutation(self, el, ns.as_deref(), &local_name, Some(old));
            }
        } else {
            let is_null_ns = ns.is_none();
            let is_xlink_href = ns.as_deref() == Some(XLINK) && local_name == "href";
            list.push(NsAttr { ns: ns.clone(), prefix, local_name: local_name.clone(), value: value.to_owned(), node: None });
            if is_null_ns {
                ce_attr(self, el, &local_name, Some(value));
                crate::elem_bindings::changed(self, el, &local_name);
            } else {
                self.dirty.style = true;
                crate::observers_js::record_ns_attr_mutation(self, el, ns.as_deref(), &local_name, None);
                if is_xlink_href { crate::scripts::script_connected(self, el); }
            }
        }
        Ok(())
    }

    pub(crate) fn get_attr_ns(&self, el: NodeId, ns: Option<&str>, local: &str) -> Option<String> {
        let ns = ns.filter(|s| !s.is_empty());
        if let Some(list) = self.attrs.ns_attrs.get(&el) {
            list.iter().find(|a| a.ns.as_deref() == ns && a.local_name == local).map(|a| a.value.clone())
        } else if ns.is_none() {
            self.page.dom.get_attr(el, local).map(str::to_owned)
        } else {
            self.page.dom.element_data(el)?.attrs.iter().find_map(|a| {
                let (a_ns, _, a_local) = dom_attr_parts(a);
                (a_ns.as_deref() == ns && a_local == local).then(|| a.value.clone())
            })
        }
    }

    pub(crate) fn remove_attr_ns(&mut self, el: NodeId, ns: Option<&str>, local: &str) -> bool {
        let ns = ns.filter(|s| !s.is_empty());
        if let Some(pos) = self.attrs.ns_attrs.get(&el).and_then(|l| l.iter().position(|a| a.ns.as_deref() == ns && a.local_name == local)) {
            let removed = self.attrs.ns_attrs.get_mut(&el).unwrap().remove(pos);
            if let Some(n) = removed.node {
                if let Some(attr) = self.attrs.nodes.get_mut(&n) {
                    attr.element = None;
                    attr.value = removed.value.clone();
                }
            }
            if removed.ns.is_none() {
                ce_attr(self, el, &removed.local_name, None);
                crate::elem_bindings::changed(self, el, &removed.local_name);
            } else {
                crate::observers_js::record_ns_attr_mutation(self, el, removed.ns.as_deref(), &removed.local_name, Some(removed.value));
            }
            return true;
        }
        if ns.is_none() && self.page.dom.has_attr(el, local) {
            ce_attr(self, el, local, None);
            crate::elem_bindings::changed(self, el, local);
            return true;
        }
        false
    }
}

fn opt_ns(cx: &mut JsContext, v: JsValue) -> JsResult<Option<String>> {
    if v.is_nullish() { Ok(None) } else {
        let s = cx.to_string(v)?.to_string();
        Ok((!s.is_empty()).then_some(s))
    }
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let el = h.protos["Element"];
    let doc = h.protos["Document"];
    let attr = h.protos["Attr"];
    let node = h.protos["Node"];

    method(vm, el, "setAttributeNS", 3, |cx, t, a| {
        if a.len() < 3 { return Err(cx.vm.type_error("setAttributeNS requires 3 arguments")); }
        let ns = opt_ns(cx, a[0])?;
        let qname = cx.to_string(a[1])?.to_string();
        let val = cx.to_string(a[2])?.to_string();
        with_host(cx, |vm, h| {
            let el = h.node(vm, t, HostClass::Node)?;
            h.set_attr_ns(vm, el, ns.as_deref(), &qname, &val)?;
            Ok(JsValue::UNDEFINED)
        })?;
        mutated(cx, JsValue::UNDEFINED)
    });
    method(vm, el, "getAttributeNS", 2, |cx, t, a| {
        if a.len() < 2 { return Err(cx.vm.type_error("getAttributeNS requires 2 arguments")); }
        let ns = opt_ns(cx, a[0])?;
        let local = cx.to_string(a[1])?.to_string();
        with_host(cx, |vm, h| {
            let el = h.node(vm, t, HostClass::Node)?;
            Ok(h.get_attr_ns(el, ns.as_deref(), &local).map_or(JsValue::NULL, |s| vm.new_string(&s)))
        })
    });
    method(vm, el, "hasAttributeNS", 2, |cx, t, a| {
        if a.len() < 2 { return Err(cx.vm.type_error("hasAttributeNS requires 2 arguments")); }
        let ns = opt_ns(cx, a[0])?;
        let local = cx.to_string(a[1])?.to_string();
        with_host(cx, |vm, h| {
            let el = h.node(vm, t, HostClass::Node)?;
            Ok(JsValue::from_bool(h.get_attr_ns(el, ns.as_deref(), &local).is_some()))
        })
    });
    method(vm, el, "removeAttributeNS", 2, |cx, t, a| {
        if a.len() < 2 { return Err(cx.vm.type_error("removeAttributeNS requires 2 arguments")); }
        let ns = opt_ns(cx, a[0])?;
        let local = cx.to_string(a[1])?.to_string();
        with_host(cx, |vm, h| {
            let el = h.node(vm, t, HostClass::Node)?;
            h.remove_attr_ns(el, ns.as_deref(), &local);
            Ok(JsValue::UNDEFINED)
        })?;
        mutated(cx, JsValue::UNDEFINED)
    });
    method(vm, el, "getAttributeNode", 1, |cx, t, a| {
        if a.is_empty() { return Err(cx.vm.type_error("Missing attribute name")); }
        let key = cx.to_string(a[0])?.to_string();
        with_host(cx, |vm, h| {
            let el = h.node(vm, t, HostClass::Node)?;
            get_attr_node_qualified(vm, h, el, &key)
        })
    });
    method(vm, el, "getAttributeNodeNS", 2, |cx, t, a| {
        if a.len() < 2 { return Err(cx.vm.type_error("Missing arguments")); }
        let ns = opt_ns(cx, a[0])?;
        let local = cx.to_string(a[1])?.to_string();
        with_host(cx, |vm, h| {
            let el = h.node(vm, t, HostClass::Node)?;
            get_attr_node_ns(vm, h, el, ns.as_deref(), &local)
        })
    });
    for name in ["setAttributeNode", "setAttributeNodeNS"] {
        method(vm, el, name, 1, |cx, t, a| {
            if a.is_empty() { return Err(cx.vm.type_error("Missing Attr argument")); }
            let val = with_host(cx, |vm, h| {
                let el = h.node(vm, t, HostClass::Node)?;
                let attr_n = h.node(vm, a[0], HostClass::Node)?;
                set_attr_node(vm, h, el, attr_n)
            })?;
            mutated(cx, val)
        });
    }
    method(vm, el, "removeAttributeNode", 1, |cx, t, a| {
        if a.is_empty() { return Err(cx.vm.type_error("Missing Attr argument")); }
        let val = with_host(cx, |vm, h| {
            let el = h.node(vm, t, HostClass::Node)?;
            let attr_n = h.node(vm, a[0], HostClass::Node)?;
            remove_attr_node(vm, h, el, attr_n)
        })?;
        mutated(cx, val)
    });
    method(vm, doc, "createAttribute", 1, |cx, t, a| {
        if a.is_empty() { return Err(cx.vm.type_error("Missing attribute name")); }
        crate::dom_bindings::maybe_reap_dom(cx, 2)?;
        let raw = cx.to_string(a[0])?.to_string();
        with_host(cx, |vm, h| {
            let doc = h.document_receiver(vm, t)?;
            if !valid_attr_name(&raw) {
                return Err(h.dom_exception(vm, "InvalidCharacterError", "Invalid attribute name"));
            }
            let name = if h.documents.xml.contains(&doc) { raw } else { raw.to_ascii_lowercase() };
            h.attr_node(vm, doc, None, name)
        })
    });
    method(vm, doc, "createAttributeNS", 2, |cx, t, a| {
        if a.len() < 2 { return Err(cx.vm.type_error("createAttributeNS requires 2 arguments")); }
        crate::dom_bindings::maybe_reap_dom(cx, 2)?;
        let ns = opt_ns(cx, a[0])?;
        let qname = cx.to_string(a[1])?.to_string();
        with_host(cx, |vm, h| {
            let doc = h.document_receiver(vm, t)?;
            let (ns, prefix, local) = validate_attr_ns(vm, h, ns.as_deref(), &qname)?;
            h.attr_node_ns(vm, doc, None, ns, prefix, local)
        })
    });
    method(vm, node, "lookupNamespaceURI", 1, |cx, t, a| {
        let prefix = if arg(a, 0).is_nullish() { None } else {
            let s = cx.to_string(a[0])?.to_string();
            (!s.is_empty()).then_some(s)
        };
        with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            Ok(locate_namespace(h, n, prefix.as_deref()).map_or(JsValue::NULL, |s| vm.new_string(&s)))
        })
    });
    method(vm, node, "isDefaultNamespace", 1, |cx, t, a| {
        let ns = opt_ns(cx, arg(a, 0))?;
        with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            let default_ns = locate_namespace(h, n, None);
            Ok(JsValue::from_bool(default_ns.as_deref() == ns.as_deref()))
        })
    });
    method(vm, node, "lookupPrefix", 1, |cx, t, a| {
        let ns = opt_ns(cx, arg(a, 0))?;
        with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            let Some(ns) = ns.as_deref() else { return Ok(JsValue::NULL) };
            Ok(locate_prefix(h, n, ns).map_or(JsValue::NULL, |s| vm.new_string(&s)))
        })
    });
    macro_rules! prop {($($k:literal),+) => {$(accessor(vm,attr,$k,Some(|cx,t,_|get(cx,t,$k)),None);)+};}
    prop!("name", "ownerElement", "localName", "specified", "namespaceURI", "prefix");
    accessor(vm, attr, "value", Some(|cx, t, _| get(cx, t, "value")), Some(|cx, t, a| {
        let s = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            if !h.attrs.nodes.contains_key(&n) { return Err(vm.type_error("Expected Attr")); }
            h.attr_set(n, &s);
            Ok(())
        })?;
        mutated(cx, JsValue::UNDEFINED)
    }));
}

fn get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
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
    })
}

pub(crate) fn get_attr_node_qualified(vm: &mut Vm, h: &mut WebHost, el: NodeId, raw: &str) -> JsResult<JsValue> {
    let key = h.normalize_attr_name(el, raw);
    let doc = h.owner_document(el);
    if let Some((ns, prefix, local)) = h.attrs.ns_attrs.get(&el).and_then(|l| {
        l.iter().find(|a| a.qualified_name() == key).map(|a| (a.ns.clone(), a.prefix.clone(), a.local_name.clone()))
    }) {
        return h.attr_node_ns(vm, doc, Some(el), ns, prefix, local);
    }
    if !h.page.dom.has_attr(el, &key) { return Ok(JsValue::NULL); }
    h.attr_node(vm, doc, Some(el), key)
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
                    name: old.qualified_name(), value: old.value.clone(), element: None,
                });
                h.set_owner(n, doc);
                h.detached_roots.insert(n);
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
        ce_attr(h, el, &attr.local_name, Some(&val));
        crate::elem_bindings::changed(h, el, &attr.local_name);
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
        ce_attr(h, el, &attr.local_name, None);
        crate::elem_bindings::changed(h, el, &attr.local_name);
    }
    Ok(h.wrap_node(vm, attr_n))
}

fn named_map_supported_names(h: &WebHost, el: NodeId) -> Vec<String> {
    let html_in_html = h.is_html_element_in_html_doc(el);
    let mut names = Vec::new();
    for (_, _, _, qname, _) in h.attrs.snapshot(&h.page.dom, el) {
        if html_in_html && qname.bytes().any(|b| b.is_ascii_uppercase()) { continue; }
        if !names.contains(&qname) { names.push(qname); }
    }
    names
}

fn named_map_indexed(vm: &mut Vm, h: &mut WebHost, el: NodeId, i: usize) -> JsResult<Option<JsValue>> {
    let snap = h.attrs.snapshot(&h.page.dom, el);
    let Some((ns, prefix, local, _, _)) = snap.into_iter().nth(i) else { return Ok(None); };
    let doc = h.owner_document(el);
    h.attr_node_ns(vm, doc, Some(el), ns, prefix, local).map(Some)
}

fn parse_array_index(name: &str) -> Option<usize> {
    let i = name.parse::<usize>().ok()?;
    (name == i.to_string()).then_some(i)
}

pub(crate) fn build_named_node_map_handler(vm: &mut Vm) -> makepad_js::ObjId {
    let handler = vm.new_object();
    method(vm, handler, "get", 3, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            if let Some(i) = parse_array_index(&name) {
                if let Some(v) = with_host(cx, |vm, h| {
                    let el = h.node(vm, a[0], HostClass::NamedNodeMap)?;
                    named_map_indexed(vm, h, el, i)
                })? {
                    return Ok(v);
                }
            }
            let key = cx.to_property_key(a[1])?;
            if cx.mop_has(target, key)? {
                return cx.get_prop(target, key, a[2]);
            }
            return with_host(cx, |vm, h| {
                let el = h.node(vm, a[0], HostClass::NamedNodeMap)?;
                if named_map_supported_names(h, el).iter().any(|s| s == &name) {
                    let v = get_attr_node_qualified(vm, h, el, &name)?;
                    return Ok(if v.is_null() { JsValue::UNDEFINED } else { v });
                }
                Ok(JsValue::UNDEFINED)
            });
        }
        let key = cx.to_property_key(a[1])?;
        cx.get_prop(target, key, a[2])
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if cx.mop_has(target, key)? { return Ok(JsValue::TRUE); }
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            return with_host(cx, |vm, h| {
                let el = h.node(vm, a[0], HostClass::NamedNodeMap)?;
                if let Some(i) = parse_array_index(&name) {
                    if i < h.attrs.snapshot(&h.page.dom, el).len() { return Ok(JsValue::TRUE); }
                }
                Ok(JsValue::from_bool(named_map_supported_names(h, el).iter().any(|s| s == &name)))
            });
        }
        Ok(JsValue::FALSE)
    });
    method(vm, handler, "getOwnPropertyDescriptor", 2, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            if let Some(i) = parse_array_index(&name) {
                return with_host(cx, |vm, h| {
                    let el = h.node(vm, a[0], HostClass::NamedNodeMap)?;
                    let Some(val) = named_map_indexed(vm, h, el, i)? else { return Ok(JsValue::UNDEFINED); };
                    let desc = vm.new_object();
                    field(vm, desc, "value", val);
                    field(vm, desc, "enumerable", JsValue::TRUE);
                    field(vm, desc, "configurable", JsValue::TRUE);
                    field(vm, desc, "writable", JsValue::FALSE);
                    Ok(JsValue::from_obj(desc))
                });
            }
            let key = cx.to_property_key(a[1])?;
            if !cx.mop_has(target, key)? {
                return with_host(cx, |vm, h| {
                    let el = h.node(vm, a[0], HostClass::NamedNodeMap)?;
                    if named_map_supported_names(h, el).iter().any(|s| s == &name) {
                        let val = get_attr_node_qualified(vm, h, el, &name)?;
                        if !val.is_null() {
                            let desc = vm.new_object();
                            field(vm, desc, "value", val);
                            field(vm, desc, "enumerable", JsValue::FALSE);
                            field(vm, desc, "configurable", JsValue::TRUE);
                            field(vm, desc, "writable", JsValue::FALSE);
                            return Ok(JsValue::from_obj(desc));
                        }
                    }
                    Ok(JsValue::UNDEFINED)
                });
            }
        }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, handler, "ownKeys", 1, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let (len, names) = with_host(cx, |vm, h| {
            let el = h.node(vm, a[0], HostClass::NamedNodeMap)?;
            Ok((h.attrs.snapshot(&h.page.dom, el).len(), named_map_supported_names(h, el)))
        })?;
        let mut keys = Vec::with_capacity(len + names.len());
        for i in 0..len { keys.push(cx.vm.new_string(&i.to_string())); }
        for name in names {
            if parse_array_index(&name).is_some() { continue; }
            let atom = cx.vm.atoms.intern(&name);
            if !cx.mop_has(target, atom)? {
                keys.push(cx.vm.new_string(&name));
            }
        }
        Ok(JsValue::from_obj(cx.vm.new_array(keys)))
    });
    handler
}

/// Returns the live `NamedNodeMap` Proxy for `element.attributes`.
pub(crate) fn build_named_node_map(vm: &mut Vm, h: &mut WebHost, el: NodeId) -> JsResult<JsValue> {
    if let Some(&obj) = h.namednodemap_to_obj.get(&el) {
        return Ok(JsValue::from_obj(obj));
    }
    let target = h.alloc(vm, HostClass::NamedNodeMap, u64::from(el.0.get()), vec![]);
    vm.temp_roots.push(target);
    vm.has_proxies = true;
    let handler = h.intrinsics.unwrap().namednodemap_handler;
    let proxy = vm.alloc_object(None, ObjectKind::Proxy {
        target: target.as_obj(), handler: Some(handler), callable: false, constructable: false,
    });
    vm.temp_roots.pop();
    h.namednodemap_to_obj.insert(el, proxy);
    Ok(JsValue::from_obj(proxy))
}

pub(crate) fn install_named_node_map(vm: &mut Vm, h: &WebHost) {
    let p = h.protos["NamedNodeMap"];
    accessor(vm, p, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        let el = map_element(vm, h, t)?;
        Ok(JsValue::number(h.attrs.snapshot(&h.page.dom, el).len() as f64))
    })), None);
    vm.define_value(p, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
    method(vm, p, "item", 1, |cx, t, a| {
        let i = cx.to_uint32(arg(a, 0))? as usize;
        with_host(cx, |vm, h| {
            let el = map_element(vm, h, t)?;
            Ok(named_map_indexed(vm, h, el, i)?.unwrap_or(JsValue::NULL))
        })
    });
    method(vm, p, "getNamedItem", 1, |cx, t, a| {
        let key = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |vm, h| {
            let el = map_element(vm, h, t)?;
            get_attr_node_qualified(vm, h, el, &key)
        })
    });
    method(vm, p, "getNamedItemNS", 2, |cx, t, a| {
        let ns = opt_ns(cx, arg(a, 0))?;
        let local = cx.to_string(arg(a, 1))?.to_string();
        with_host(cx, |vm, h| {
            let el = map_element(vm, h, t)?;
            get_attr_node_ns(vm, h, el, ns.as_deref(), &local)
        })
    });
    for name in ["setNamedItem", "setNamedItemNS"] {
        method(vm, p, name, 1, |cx, t, a| {
            let v = with_host(cx, |vm, h| {
                let el = map_element(vm, h, t)?;
                let attr_n = h.node(vm, arg(a, 0), HostClass::Node)?;
                set_attr_node(vm, h, el, attr_n)
            })?;
            mutated(cx, v)
        });
    }
    method(vm, p, "removeNamedItem", 1, |cx, t, a| {
        let key = cx.to_string(arg(a, 0))?.to_string();
        let v = with_host(cx, |vm, h| {
            let el = map_element(vm, h, t)?;
            let node_v = get_attr_node_qualified(vm, h, el, &key)?;
            if node_v.is_null() { return Err(h.dom_exception(vm, "NotFoundError", "Attribute not found")); }
            let attr_n = h.node(vm, node_v, HostClass::Node)?;
            remove_attr_node(vm, h, el, attr_n)
        })?;
        mutated(cx, v)
    });
    method(vm, p, "removeNamedItemNS", 2, |cx, t, a| {
        let ns = opt_ns(cx, arg(a, 0))?;
        let local = cx.to_string(arg(a, 1))?.to_string();
        let v = with_host(cx, |vm, h| {
            let el = map_element(vm, h, t)?;
            let node_v = get_attr_node_ns(vm, h, el, ns.as_deref(), &local)?;
            if node_v.is_null() { return Err(h.dom_exception(vm, "NotFoundError", "Attribute not found")); }
            let attr_n = h.node(vm, node_v, HostClass::Node)?;
            remove_attr_node(vm, h, el, attr_n)
        })?;
        mutated(cx, v)
    });
}

fn map_element(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<NodeId> {
    h.node(vm, t, HostClass::NamedNodeMap)
}

/// WHATWG DOM §4.4 "locate a namespace".
fn locate_namespace(h: &WebHost, n: NodeId, prefix: Option<&str>) -> Option<String> {
    if h.attrs.nodes.contains_key(&n) {
        let el = h.attrs.nodes[&n].element?;
        return locate_namespace(h, el, prefix);
    }
    let dom = &h.page.dom;
    let node = dom.node(n)?;
    match &node.data {
        NodeData::Element(e) => {
            if prefix == Some("xml") { return Some(XML.into()); }
            if prefix == Some("xmlns") { return Some(XMLNS.into()); }
            let (uri, el_prefix) = h.element_namespace(n, e.ns);
            if !uri.is_empty() && el_prefix == prefix {
                return Some(uri.to_owned());
            }
            for (a_ns, a_prefix, a_local, _, a_val) in h.attrs.snapshot(dom, n) {
                if a_ns.as_deref() == Some(XMLNS) {
                    if a_prefix.as_deref() == Some("xmlns") && Some(a_local.as_str()) == prefix {
                        return (!a_val.is_empty()).then_some(a_val);
                    }
                    if prefix.is_none() && a_prefix.is_none() && a_local == "xmlns" {
                        return (!a_val.is_empty()).then_some(a_val);
                    }
                }
            }
            dom.parent(n).filter(|p| dom.element_data(*p).is_some()).and_then(|p| locate_namespace(h, p, prefix))
        }
        NodeData::Document { .. } => dom.document_element(n).and_then(|el| locate_namespace(h, el, prefix)),
        NodeData::Doctype(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot { .. } => None,
        NodeData::Text(_) | NodeData::Comment(_) => {
            dom.parent(n).filter(|p| dom.element_data(*p).is_some()).and_then(|p| locate_namespace(h, p, prefix))
        }
    }
}

/// WHATWG DOM §4.4 "locate a namespace prefix".
fn locate_prefix(h: &WebHost, n: NodeId, ns: &str) -> Option<String> {
    if h.attrs.nodes.contains_key(&n) {
        let el = h.attrs.nodes[&n].element?;
        return locate_prefix(h, el, ns);
    }
    let dom = &h.page.dom;
    let node = dom.node(n)?;
    match &node.data {
        NodeData::Element(e) => {
            let (uri, el_prefix) = h.element_namespace(n, e.ns);
            if uri == ns {
                if let Some(p) = el_prefix { return Some(p.to_owned()); }
            }
            for (a_ns, a_prefix, a_local, _, a_val) in h.attrs.snapshot(dom, n) {
                if a_ns.as_deref() == Some(XMLNS) && a_prefix.as_deref() == Some("xmlns") && a_val == ns {
                    return Some(a_local);
                }
            }
            dom.parent(n).filter(|p| dom.element_data(*p).is_some()).and_then(|p| locate_prefix(h, p, ns))
        }
        NodeData::Document { .. } => dom.document_element(n).and_then(|el| locate_prefix(h, el, ns)),
        NodeData::Doctype(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot { .. } => None,
        NodeData::Text(_) | NodeData::Comment(_) => {
            dom.parent(n).filter(|p| dom.element_data(*p).is_some()).and_then(|p| locate_prefix(h, p, ns))
        }
    }
}
