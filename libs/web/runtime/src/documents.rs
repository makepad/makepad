//! Document type, ownership of detached roots, and XML node kinds over the shared arena.
use crate::dom_bindings::reserve;
use crate::js_host::{accessor, arg, method, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjectKind};
use makepad_web_dom::{Namespace, NodeData, NodeId};
use makepad_web_net::Url;
use std::collections::{HashMap, HashSet};

const HTML: &str = "http://www.w3.org/1999/xhtml";
const SVG: &str = "http://www.w3.org/2000/svg";
const XML: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS: &str = "http://www.w3.org/2000/xmlns/";

#[derive(Default)]
pub(crate) struct Documents {
    pub xml: HashSet<NodeId>,
    pub xml_documents: HashSet<NodeId>,
    pub types: HashMap<NodeId, String>,
    pub urls: HashMap<NodeId, Url>,
    cloned_bases: HashMap<NodeId, Url>,
    pub instructions: HashMap<NodeId, String>,
    pub cdata: HashSet<NodeId>,
    pub names: HashMap<NodeId, (String, Option<String>)>,
    owners: HashMap<NodeId, NodeId>,
    pub template_docs: HashMap<NodeId, NodeId>,
}
impl Documents {
    pub fn mime(&self, n: NodeId) -> &str {
        self.types
            .get(&n)
            .map(String::as_str)
            .unwrap_or(if self.xml.contains(&n) {
                "application/xml"
            } else {
                "text/html"
            })
    }
    pub fn prune(&mut self, freed: &HashSet<NodeId>) {
        self.xml.retain(|n| !freed.contains(n));
        self.xml_documents.retain(|n| !freed.contains(n));
        self.types.retain(|n, _| !freed.contains(n));
        self.urls.retain(|n, _| !freed.contains(n));
        self.cloned_bases.retain(|n, _| !freed.contains(n));
        self.instructions.retain(|n, _| !freed.contains(n));
        self.names.retain(|n, _| !freed.contains(n));
        self.cdata.retain(|n| !freed.contains(n));
        self.template_docs
            .retain(|doc, t| !freed.contains(doc) && !freed.contains(t));
        self.owners.retain(|n, _| !freed.contains(n));
    }
}
impl WebHost {
    pub(crate) fn element_namespace(&self, n: NodeId, ns: Namespace) -> (&str, Option<&str>) {
        if let Some((uri, prefix)) = self.documents.names.get(&n) {
            (uri, prefix.as_deref())
        } else {
            (
                match ns {
                    Namespace::Html => HTML,
                    Namespace::Svg => SVG,
                    Namespace::MathMl => "http://www.w3.org/1998/Math/MathML",
                },
                None,
            )
        }
    }

    pub(crate) fn document_url(&self, doc: NodeId) -> Url {
        if doc == self.page.doc {
            self.page.url.clone()
        } else {
            self.documents
                .urls
                .get(&doc)
                .cloned()
                .unwrap_or_else(|| Url::parse("about:blank").unwrap())
        }
    }

    pub(crate) fn document_base(&self, doc: NodeId) -> Url {
        if doc == self.page.doc {
            return self.page.base.clone();
        }
        let url = self.document_url(doc);
        let dom = &self.page.dom;
        let href = dom.descendants(doc).find_map(|n| {
            dom.element_data(n)
                .filter(|el| el.is_html("base"))
                .and_then(|el| el.attr("href"))
        });
        if let Some(href) = href {
            return Url::parse_with_base(href, &url).unwrap_or(url);
        }
        self.documents
            .cloned_bases
            .get(&doc)
            .cloned()
            .unwrap_or(url)
    }

    pub(crate) fn owner_document(&self, n: NodeId) -> NodeId {
        let n = self
            .attrs
            .nodes
            .get(&n)
            .and_then(|a| a.element)
            .unwrap_or(n);
        let root = self.page.dom.composed_root(n);
        if let Some(NodeData::Fragment { host: Some(host) }) =
            self.page.dom.node(root).map(|v| &v.data)
        {
            let owner = self.owner_document(*host);
            return self
                .documents
                .template_docs
                .get(&owner)
                .copied()
                .unwrap_or(owner);
        }
        if self.page.dom.node(root).is_some_and(|v| v.is_document()) {
            root
        } else {
            self.documents
                .owners
                .get(&root)
                .copied()
                .unwrap_or(self.page.doc)
        }
    }
    pub(crate) fn template_document(&mut self, vm: &mut Vm, doc: NodeId) -> JsResult<()> {
        if !self.documents.template_docs.contains_key(&doc) {
            reserve(vm, self, 1)?;
            let inert = self.page.dom.create_document();
            self.documents.template_docs.insert(doc, inert);
            self.documents.template_docs.insert(inert, inert);
            if self.documents.xml.contains(&doc) {
                self.documents.xml.insert(inert);
                let mime = self.documents.mime(doc).to_string();
                self.documents.types.insert(inert, mime);
            }
            self.detached_roots.insert(inert);
        }
        Ok(())
    }
    pub(crate) fn set_owner(&mut self, n: NodeId, doc: NodeId) {
        if doc == self.page.doc || n == doc {
            self.documents.owners.remove(&n);
        } else {
            self.documents.owners.insert(n, doc);
        }
    }
    pub(crate) fn document_receiver(&self, vm: &mut Vm, t: JsValue) -> JsResult<NodeId> {
        let n = self.node(vm, t, HostClass::Node)?;
        if self.page.dom.node(n).is_some_and(|v| v.is_document()) {
            Ok(n)
        } else {
            Err(vm.type_error("Expected Document"))
        }
    }
    pub(crate) fn copy_node_info(&mut self, n: NodeId, copy: NodeId) {
        let mut stack = vec![(n, copy)];
        while let Some((n, copy)) = stack.pop() {
            if let Some(mut attr) = self.attrs.nodes.get(&n).cloned() {
                attr.value = self.attr_value(&attr).into();
                attr.element = None;
                self.attrs.nodes.insert(copy, attr);
            }
            if self.documents.cdata.contains(&n) {
                self.documents.cdata.insert(copy);
            }
            if self.page.dom.node(n).is_some_and(|node| node.is_document()) {
                let url = self.document_url(n);
                let base = self.document_base(n);
                self.documents.urls.insert(copy, url);
                self.documents.cloned_bases.insert(copy, base);
            }
            if self.documents.xml.contains(&n) {
                self.documents.xml.insert(copy);
            }
            if self.documents.xml_documents.contains(&n) {
                self.documents.xml_documents.insert(copy);
            }
            if let Some(v) = self.documents.types.get(&n).cloned() {
                self.documents.types.insert(copy, v);
            }
            if let Some(v) = self.documents.instructions.get(&n).cloned() {
                self.documents.instructions.insert(copy, v);
            }
            if let Some(v) = self.documents.names.get(&n).cloned() {
                self.documents.names.insert(copy, v);
            }
            stack.extend(self.page.dom.children(n).zip(self.page.dom.children(copy)));
            stack.extend(
                self.page
                    .dom
                    .template_content(n)
                    .zip(self.page.dom.template_content(copy)),
            );
        }
    }
}

fn xml_start(c: char) -> bool {
    matches!(c as u32, 0x3a|0x41..=0x5a|0x5f|0x61..=0x7a|0xc0..=0xd6|0xd8..=0xf6|
        0xf8..=0x2ff|0x370..=0x37d|0x37f..=0x1fff|0x200c..=0x200d|0x2070..=0x218f|
        0x2c00..=0x2fef|0x3001..=0xd7ff|0xf900..=0xfdcf|0xfdf0..=0xfffd|0x10000..=0xeffff)
}
pub(crate) fn xml_name(name: &str) -> bool {
    let mut it = name.chars();
    it.next().is_some_and(xml_start)
        && it.all(|c| {
            xml_start(c)
                || matches!(c as u32,0x2d|0x2e|0x30..=0x39|0xb7|0x300..=0x36f|0x203f..=0x2040)
        })
}

pub(crate) fn element_ns(vm: &mut Vm, h: &mut WebHost, ns: &str, name: &str) -> JsResult<NodeId> {
    let (prefix, local) = name
        .split_once(':')
        .map_or((None, name), |(p, l)| (Some(p), l));
    if !crate::dom_bindings::valid_element_name(local)
        || prefix.is_some_and(|p| !crate::dom_bindings::valid_element_name(p))
    {
        return Err(h.dom_exception(vm, "InvalidCharacterError", "Invalid qualified name"));
    }
    if prefix.is_some() && ns.is_empty()
        || prefix == Some("xml") && ns != XML
        || (name == "xmlns" || prefix == Some("xmlns")) != (ns == XMLNS)
    {
        return Err(h.dom_exception(vm, "NamespaceError", "Invalid namespace for qualified name"));
    }
    reserve(
        vm,
        h,
        if ns == HTML && local == "template" {
            2
        } else {
            1
        },
    )?;
    let arena_ns = match ns {
        HTML => Namespace::Html,
        "http://www.w3.org/1998/Math/MathML" => Namespace::MathMl,
        _ => Namespace::Svg,
    };
    let n = h.page.dom.create_element(arena_ns, local);
    h.documents
        .names
        .insert(n, (ns.into(), prefix.map(str::to_owned)));
    Ok(n)
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let d = h.protos["Document"];
    accessor(
        vm,
        d,
        "implementation",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let doc = h.document_receiver(vm, t)?;
                let cached = crate::js_host::internal(vm, t, 0);
                if cached.is_object() {
                    return Ok(cached);
                }
                let value = h.alloc(
                    vm,
                    HostClass::DomImplementation,
                    u64::from(doc.0.get()),
                    vec![t],
                );
                if let ObjectKind::Host { internal, .. } =
                    &mut vm.heap.obj_mut(t.as_obj().unwrap()).kind
                {
                    internal.push(value);
                }
                Ok(value)
            })
        }),
        None,
    );
    method(vm, d, "createCDATASection", 1, |cx, t, a| {
        character(cx, t, a, false)
    });
    method(vm, d, "createProcessingInstruction", 2, |cx, t, a| {
        character(cx, t, a, true)
    });
    accessor(
        vm,
        h.protos["ProcessingInstruction"],
        "target",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                let s = h
                    .documents
                    .instructions
                    .get(&n)
                    .ok_or_else(|| vm.type_error("Expected ProcessingInstruction"))?;
                Ok(vm.new_string(s))
            })
        }),
        None,
    );
    for (key, cb) in [
        (
            "name",
            (|cx, t, _| doctype_field(cx, t, "name")) as makepad_js::NativeCallback,
        ),
        ("publicId", |cx, t, _| doctype_field(cx, t, "publicId")),
        ("systemId", |cx, t, _| doctype_field(cx, t, "systemId")),
    ] {
        accessor(vm, h.protos["DocumentType"], key, Some(cb), None);
    }
    let imp = h.protos["DOMImplementation"];
    method(vm, imp, "createDocumentType", 3, |cx, t, a| {
        factory(cx, t, a, "doctype")
    });
    method(vm, imp, "createHTMLDocument", 0, |cx, t, a| {
        factory(cx, t, a, "html")
    });
    method(vm, imp, "createDocument", 2, |cx, t, a| {
        factory(cx, t, a, "xml")
    });
    method(vm, imp, "hasFeature", 0, |_, _, _| Ok(JsValue::TRUE));
}

fn doctype_field(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let NodeData::Doctype(d) = &h.page.dom.node(n).unwrap().data else {
            return Err(vm.type_error("Expected DocumentType"));
        };
        Ok(vm.new_string(match key {
            "name" => &d.name,
            "publicId" => &d.public_id,
            _ => &d.system_id,
        }))
    })
}

fn character(cx: &mut JsContext, t: JsValue, a: &[JsValue], pi: bool) -> JsResult<JsValue> {
    if a.len() < 1 + usize::from(pi) {
        return Err(cx.vm.type_error("Missing node data"));
    }
    let first = cx.to_string(a[0])?;
    let data = if pi {
        cx.to_string(a[1])?
    } else {
        first.clone()
    };
    with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        reserve(vm, h, 1)?;
        let n = if pi {
            if !xml_name(&first) || data.contains("?>") {
                return Err(h.dom_exception(
                    vm,
                    "InvalidCharacterError",
                    "Invalid processing instruction",
                ));
            }
            let n = h.page.dom.create_comment(&data);
            h.documents.instructions.insert(n, first.to_string());
            n
        } else {
            if !h.documents.xml.contains(&doc) {
                return Err(h.dom_exception(
                    vm,
                    "NotSupportedError",
                    "CDATA requires an XML document",
                ));
            }
            if data.contains("]]>") {
                return Err(h.dom_exception(
                    vm,
                    "InvalidCharacterError",
                    "CDATA contains its closing delimiter",
                ));
            }
            let n = h.page.dom.create_text(&data);
            h.documents.cdata.insert(n);
            n
        };
        h.set_owner(n, doc);
        h.detached_roots.insert(n);
        Ok(h.wrap_node(vm, n))
    })
}

fn factory(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: &str) -> JsResult<JsValue> {
    let owner = with_host(cx, |vm, h| {
        h.receiver_id(vm, t, HostClass::DomImplementation)
            .map(crate::shadow_js::node_id)
    })?;
    let required = match kind {
        "xml" => 2,
        "doctype" => 3,
        _ => 0,
    };
    if a.len() < required {
        return Err(cx.vm.type_error("Missing DOMImplementation argument"));
    }
    let mut strings = Vec::new();
    for &v in a.iter().take(match kind {
        "html" => 1,
        "xml" => 2,
        _ => 3,
    }) {
        strings.push(if kind == "xml" && v.is_nullish() {
            String::new()
        } else {
            cx.to_string(v)?.to_string()
        });
    }
    with_host(cx, |vm, h| {
        reserve(
            vm,
            h,
            if kind == "html" {
                5 + usize::from(!strings.is_empty()) * 2
            } else if kind == "xml" {
                2
            } else {
                1
            },
        )?;
        let n = match kind {
            "doctype" => {
                if strings[0]
                    .chars()
                    .any(|c| matches!(c, '\0' | '\t' | '\n' | '\r' | '\x0c' | ' ' | '>'))
                {
                    return Err(h.dom_exception(
                        vm,
                        "InvalidCharacterError",
                        "Invalid document type name",
                    ));
                }
                let n = h
                    .page
                    .dom
                    .create_doctype(&strings[0], &strings[1], &strings[2]);
                h.set_owner(n, owner);
                n
            }
            "xml" => {
                let doctype = if arg(a, 2).is_nullish() {
                    None
                } else {
                    let n = h.node(vm, a[2], HostClass::Node)?;
                    if !matches!(h.page.dom.node(n).unwrap().data, NodeData::Doctype(_)) {
                        return Err(vm.type_error("Expected DocumentType"));
                    }
                    Some(n)
                };
                let root = if strings[1].is_empty() {
                    None
                } else {
                    Some(element_ns(vm, h, &strings[0], &strings[1])?)
                };
                let doc = h.page.dom.create_document();
                h.documents.xml.insert(doc);
                h.documents.xml_documents.insert(doc);
                if let Some(mime) = match strings[0].as_str() {
                    HTML => Some("application/xhtml+xml"),
                    SVG => Some("image/svg+xml"),
                    _ => None,
                } {
                    h.documents.types.insert(doc, mime.into());
                }
                if let Some(n) = doctype {
                    crate::dom_bindings::insert(vm, h, doc, n, None)?;
                }
                if let Some(n) = root {
                    h.page.dom.append_child(doc, n).unwrap();
                }
                doc
            }
            _ => {
                let dom = &mut h.page.dom;
                let doc = dom.create_document();
                let dt = dom.create_doctype("html", "", "");
                let html = dom.create_element(Namespace::Html, "html");
                let head = dom.create_element(Namespace::Html, "head");
                let body = dom.create_element(Namespace::Html, "body");
                for (p, c) in [(doc, dt), (doc, html), (html, head), (html, body)] {
                    dom.append_child(p, c).unwrap();
                }
                if let Some(title) = strings.first().filter(|_| !arg(a, 0).is_undefined()) {
                    let el = dom.create_element(Namespace::Html, "title");
                    let text = dom.create_text(title);
                    dom.append_child(head, el).unwrap();
                    dom.append_child(el, text).unwrap();
                }
                doc
            }
        };
        h.detached_roots.insert(n);
        Ok(h.wrap_node(vm, n))
    })
}
