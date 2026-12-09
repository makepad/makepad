#![forbid(unsafe_code)]
//! Document type, ownership of detached roots, and XML node kinds over the shared arena.
use crate::dom_bindings::reserve;
use crate::js_host::{accessor, arg, method, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_dom::{Namespace, NodeData, NodeId};
use makepad_web_net::{Origin, Url};
use std::collections::{HashMap, HashSet};

const HTML: &str = "http://www.w3.org/1999/xhtml";
const SVG: &str = "http://www.w3.org/2000/svg";

fn iframe_is_sandboxed_opaque(dom: &makepad_web_dom::Dom, iframe: NodeId) -> bool {
    dom.get_attr(iframe, "sandbox").is_some_and(|tokens|
        !tokens.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case("allow-same-origin")))
}

#[derive(Default)]
pub(crate) struct Documents {
    pub xml: HashSet<NodeId>,
    pub xml_documents: HashSet<NodeId>,
    pub types: HashMap<NodeId, String>,
    pub urls: HashMap<NodeId, Url>,
    pub about_bases: HashMap<NodeId, Url>,
    cloned_bases: HashMap<NodeId, Url>,
    pub instructions: HashMap<NodeId, String>,
    pub cdata: HashSet<NodeId>,
    pub names: HashMap<NodeId, (String, Option<String>)>,
    pub(crate) owners: HashMap<NodeId, NodeId>,
    pub template_docs: HashMap<NodeId, NodeId>,
    pub open_parsers: HashMap<NodeId, makepad_web_dom::HtmlParser>,
    /// Exact UTF-16 code units for CharacterData nodes containing unpaired surrogates.
    pub utf16_cdata: HashMap<NodeId, Vec<u16>>,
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
        self.about_bases.retain(|n, _| !freed.contains(n));
        self.cloned_bases.retain(|n, _| !freed.contains(n));
        self.open_parsers.retain(|n, _| !freed.contains(n));
        self.utf16_cdata.retain(|n, _| !freed.contains(n));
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

    /// Find the source of an inherited origin, checking every ancestor for sandboxing
    /// and disconnection even after finding the nearest non-about document.
    fn origin_document(&self, mut doc: NodeId) -> Option<NodeId> {
        let mut source = None;
        let mut depth = 0;
        while doc != self.page.doc {
            depth += 1;
            if depth > crate::frames::MAX_IFRAME_DEPTH + 1 { return None; }
            let iframe = self.frames.frame_of_doc(doc)?;
            let frame = &self.frames.by_iframe[&iframe];
            if frame.doc != doc || iframe_is_sandboxed_opaque(&self.page.dom, iframe) { return None; }
            if !(frame.url.scheme() == "about" && matches!(frame.url.path(), "blank" | "srcdoc")) {
                source.get_or_insert(doc);
            }
            doc = self.page.dom.composed_root(iframe);
        }
        Some(source.unwrap_or(doc))
    }

    pub(crate) fn document_origin(&self, doc: NodeId) -> Origin {
        match self.origin_document(doc) {
            Some(id) if id == self.page.doc => self.page.origin.clone(),
            Some(id) => self.document_url(id).origin(),
            None => Origin::opaque(),
        }
    }

    pub(crate) fn document_referrer_url(&self, doc: NodeId) -> Option<Url> {
        let id = self.origin_document(doc)?;
        if id == self.page.doc && matches!(self.page.origin, Origin::Opaque(_)) { return None; }
        Some(self.document_url(id))
    }

    pub(crate) fn document_base(&self, doc: NodeId) -> Url {
        let url = self.document_url(doc);
        let fallback = self
            .documents
            .about_bases
            .get(&doc)
            .cloned()
            .unwrap_or_else(|| url.clone());
        let dom = &self.page.dom;
        let href = dom.descendants(doc).find_map(|n| {
            dom.element_data(n)
                .filter(|el| el.is_html("base"))
                .and_then(|el| el.attr("href"))
        });
        if let Some(href) = href {
            if let Ok(parsed) = Url::parse_with_base(href, &fallback) {
                if !matches!(parsed.scheme(), "data" | "javascript") {
                    return parsed;
                }
            }
            return fallback;
        }
        self.documents
            .cloned_bases
            .get(&doc)
            .cloned()
            .unwrap_or(fallback)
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
            if let Some(&adopted) = self.documents.owners.get(&root) {
                return adopted;
            }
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
            self.bump_reap_epoch();
        }
        Ok(())
    }
    pub(crate) fn set_owner_explicit(&mut self, n: NodeId, doc: NodeId) {
        self.documents.owners.insert(n, doc);
        self.bump_reap_epoch();
    }
    pub(crate) fn set_owner(&mut self, n: NodeId, doc: NodeId) {
        if doc == self.page.doc || n == doc {
            self.documents.owners.remove(&n);
        } else {
            self.documents.owners.insert(n, doc);
        }
        self.bump_reap_epoch();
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
                self.documents.urls.insert(copy, url);
                if let Some(about_base) = self.documents.about_bases.get(&n).cloned() {
                    self.documents.about_bases.insert(copy, about_base);
                }
                let is_deep = self.page.dom.first_child(copy).is_some();
                if !is_deep || !self.documents.about_bases.contains_key(&copy) {
                    let base = self.document_base(n);
                    self.documents.cloned_bases.insert(copy, base);
                }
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
            self.attrs.copy_for_clone(&self.page.dom, n, copy);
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
    let ns_opt = (!ns.is_empty()).then_some(ns);
    let (prefix, local) = name.split_once(':').map_or((None, name), |(p, l)| (Some(p), l));
    if !makepad_web_dom::is_valid_element_local_name(local)
        || prefix.is_some_and(|p| !makepad_web_dom::is_valid_namespace_prefix(p))
    {
        return Err(h.dom_exception(vm, "InvalidCharacterError", "Invalid qualified name"));
    }
    if prefix.is_some() && ns_opt.is_none()
        || prefix == Some("xml") && ns_opt != Some(makepad_web_dom::XML_NAMESPACE)
        || (name == "xmlns" || prefix == Some("xmlns")) != (ns_opt == Some(makepad_web_dom::XMLNS_NAMESPACE))
    {
        return Err(h.dom_exception(vm, "NamespaceError", "Invalid namespace for qualified name"));
    }
    let ns = ns_opt.unwrap_or("");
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
                if let Some(internal) = vm.host_internal_mut(t.as_obj().unwrap())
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
    let has_unpaired_surrogate = if pi && first.contains('\u{FFFD}') {
        let units = crate::character_data::js_val_to_utf16(cx, a[0], &first)?;
        std::char::decode_utf16(units).any(|r| r.is_err())
    } else {
        false
    };
    let data = if pi {
        cx.to_string(a[1])?
    } else {
        first.clone()
    };
    with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        reserve(vm, h, 1)?;
        let n = if pi {
            if has_unpaired_surrogate || !xml_name(&first) || data.contains("?>") {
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
    for (idx, &v) in a.iter().take(match kind {
        "html" => 1,
        "xml" => 2,
        _ => 3,
    }).enumerate() {
        strings.push(if kind == "xml" && ((idx == 0 && v.is_nullish()) || (idx == 1 && v.is_null())) {
            String::new()
        } else {
            cx.to_string(v)?.to_string()
        });
    }
    crate::dom_bindings::maybe_reap_dom(cx, 8)?;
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
                if !makepad_web_dom::is_valid_doctype_name(&strings[0]) {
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
