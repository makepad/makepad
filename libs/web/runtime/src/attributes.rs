//! Attr wrappers retain identity while attached. Values on attached attributes
//! are read through the element, so reflected property writes are visible too.
use crate::js_host::{accessor, arg, method, with_host, HostClass, WebHost};
use makepad_js::{error::JsResult, vm::Vm};
use makepad_js::{JsContext, JsValue};
use makepad_web_dom::NodeId;
use std::collections::{HashMap, HashSet};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Attribute {
    pub name: String,
    pub value: String,
    pub element: Option<NodeId>,
}
#[derive(Default)]
pub(crate) struct Attributes {
    pub nodes: HashMap<NodeId, Attribute>,
    by_element: HashMap<NodeId, HashMap<String, NodeId>>,
}
impl Attributes {
    pub fn prune(&mut self, freed: &HashSet<NodeId>) {
        self.nodes.retain(|n, _| !freed.contains(n));
        self.by_element.retain(|el, attrs| {
            attrs.retain(|_, n| !freed.contains(n));
            !freed.contains(el) && !attrs.is_empty()
        });
    }
    pub fn removed(&mut self, el: NodeId, name: &str, old: &str) {
        if let Some(n) = self
            .by_element
            .get_mut(&el)
            .and_then(|attrs| attrs.remove(name))
        {
            let attr = self.nodes.get_mut(&n).unwrap();
            attr.element = None;
            attr.value = old.into();
        }
    }
}
impl WebHost {
    pub fn attr_value<'a>(&'a self, attr: &'a Attribute) -> &'a str {
        attr.element
            .and_then(|el| self.page.dom.get_attr(el, &attr.name))
            .unwrap_or(&attr.value)
    }
    pub fn attr_node(
        &mut self,
        vm: &mut Vm,
        doc: NodeId,
        el: Option<NodeId>,
        name: String,
    ) -> JsResult<JsValue> {
        if let Some(n) = el
            .and_then(|el| self.attrs.by_element.get(&el))
            .and_then(|attrs| attrs.get(&name))
            .copied()
        {
            return Ok(self.wrap_node(vm, n));
        }
        crate::dom_bindings::reserve(vm, self, 1)?;
        // An Attr has no tree children and no CharacterData offsets.
        let n = self.page.dom.create_fragment();
        if let Some(el) = el {
            self.attrs
                .by_element
                .entry(el)
                .or_default()
                .insert(name.clone(), n);
        }
        self.attrs.nodes.insert(
            n,
            Attribute {
                name,
                value: String::new(),
                element: el,
            },
        );
        self.set_owner(n, doc);
        self.detached_roots.insert(n);
        Ok(self.wrap_node(vm, n))
    }
    pub fn attr_set(&mut self, n: NodeId, s: &str) {
        let attr = self.attrs.nodes.get_mut(&n).unwrap();
        if let Some(el) = attr.element {
            let name = attr.name.clone();
            crate::custom_elements_js::set_attr(self, el, &name, Some(s));
            crate::elem_bindings::changed(self, el, &name);
        } else {
            attr.value = s.into();
        }
    }
}
pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let el = h.protos["Element"];
    let attr = h.protos["Attr"];
    method(vm, el, "getAttributeNode", 1, |cx, t, a| {
        if a.is_empty() {
            return Err(cx.vm.type_error("Missing attribute name"));
        }
        let key = cx.to_string(a[0])?;
        with_host(cx, |vm, h| {
            let el = h.node(vm, t, HostClass::Node)?;
            let name = crate::elem_bindings::attr_name(&h.page.dom, el, &key);
            if !h.page.dom.has_attr(el, &name) {
                return Ok(JsValue::NULL);
            }
            h.attr_node(vm, h.owner_document(el), Some(el), name)
        })
    });
    method(
        vm,
        h.protos["Document"],
        "createAttribute",
        1,
        |cx, t, a| {
            if a.is_empty() {
                return Err(cx.vm.type_error("Missing attribute name"));
            }
            let raw = cx.to_string(a[0])?;
            with_host(cx, |vm, h| {
                let doc = h.document_receiver(vm, t)?;
                if raw.is_empty()
                    || raw.chars().any(|c| {
                        matches!(
                            c,
                            ' ' | '\t' | '\r' | '\n' | '\x0c' | '\0' | '/' | '>' | '='
                        )
                    })
                {
                    return Err(h.dom_exception(
                        vm,
                        "InvalidCharacterError",
                        "Invalid attribute name",
                    ));
                }
                let name = if h.documents.xml.contains(&doc) {
                    raw.to_string()
                } else {
                    raw.to_ascii_lowercase()
                };
                h.attr_node(vm, doc, None, name)
            })
        },
    );
    macro_rules! prop {($($k:literal),+) => {$(accessor(vm,attr,$k,Some(|cx,t,_|get(cx,t,$k)),None);)+};}
    prop!(
        "name",
        "ownerElement",
        "localName",
        "specified",
        "namespaceURI",
        "prefix"
    );
    accessor(
        vm,
        attr,
        "value",
        Some(|cx, t, _| get(cx, t, "value")),
        Some(|cx, t, a| {
            let s = cx.to_string(arg(a, 0))?;
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                if !h.attrs.nodes.contains_key(&n) {
                    return Err(vm.type_error("Expected Attr"));
                }
                h.attr_set(n, &s);
                Ok(())
            })?;
            crate::custom_elements_js::mutated(cx, JsValue::UNDEFINED)
        }),
    );
}
fn get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let attr = h
            .attrs
            .nodes
            .get(&n)
            .ok_or_else(|| vm.type_error("Expected Attr"))?;
        Ok(match key {
            "name" | "localName" => vm.new_string(&attr.name),
            "ownerElement" => attr.element.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)),
            "specified" => JsValue::TRUE,
            "value" => vm.new_string(h.attr_value(attr)),
            _ => JsValue::NULL,
        })
    })
}
