#![forbid(unsafe_code)]
//! DOM tree interfaces, selector lookup and changes to the live arena.
pub(crate) use crate::dom_replace::{detach, replace, replace_all_nodes};
use crate::custom_elements_js::{mutated, removing, upgrade_new};
use crate::js_host::{accessor, arg, in_receiver_realm, method, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost};
use crate::shadow_js::node_id;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, PropFlags};
use makepad_web_dom::{ChildChange, Dom, DomError, HtmlParser, Namespace, NodeData, NodeId, MAX_TREE_DEPTH};
use makepad_web_dom::{DOCUMENT_POSITION_CONTAINED_BY as CONTAINED_BY, DOCUMENT_POSITION_CONTAINS as CONTAINS,
    DOCUMENT_POSITION_DISCONNECTED as DISCONNECTED, DOCUMENT_POSITION_FOLLOWING as FOLLOWING,
    DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC as SPECIFIC, DOCUMENT_POSITION_PRECEDING as PRECEDING};
const NODE_CONSTANTS: [(&str, u16); 18] = [("ELEMENT_NODE",1),("ATTRIBUTE_NODE",2),("TEXT_NODE",3),("CDATA_SECTION_NODE",4),
    ("ENTITY_REFERENCE_NODE",5),("ENTITY_NODE",6),("PROCESSING_INSTRUCTION_NODE",7),("COMMENT_NODE",8),("DOCUMENT_NODE",9),
    ("DOCUMENT_TYPE_NODE",10),("DOCUMENT_FRAGMENT_NODE",11),("NOTATION_NODE",12),("DOCUMENT_POSITION_DISCONNECTED",DISCONNECTED),
    ("DOCUMENT_POSITION_PRECEDING",PRECEDING),("DOCUMENT_POSITION_FOLLOWING",FOLLOWING),("DOCUMENT_POSITION_CONTAINS",CONTAINS),
    ("DOCUMENT_POSITION_CONTAINED_BY",CONTAINED_BY),("DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC",SPECIFIC)];

const MAX_DOM_DEPTH: usize = MAX_TREE_DEPTH;

/// Depth in the logical tree. A template and its content share one level.
fn logical_depth(dom: &Dom, mut id: NodeId) -> usize {
    let mut depth = 0;
    while let Some(node) = dom.node(id) {
        match (node.parent, &node.data) {
            (Some(p), _) => {
                depth += 1;
                id = p;
            }
            (None, NodeData::Fragment { host: Some(host) } | NodeData::ShadowRoot { host, .. }) => id = *host,
            _ => break,
        }
    }
    depth
}

/// Checks the moved component before insertion. Leave hierarchy errors to the DOM.
pub(crate) fn check_insert_depth(
    vm: &mut Vm,
    dom: &Dom,
    parent: NodeId,
    child: NodeId,
    before: Option<NodeId>,
) -> JsResult<()> {
    let Some(parent_node) = dom.node(parent) else { return Ok(()) };
    if !matches!(
        parent_node.data,
        NodeData::Document { .. } | NodeData::Element(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot { .. }
    ) {
        return Ok(());
    }
    let Some(child_node) = dom.node(child) else { return Ok(()) };
    if child_node.is_document() || before.is_some_and(|r| dom.parent(r) != Some(parent)) {
        return Ok(());
    }
    let is_frag = child_node.is_fragment();
    if is_frag && dom.first_child(child).is_none() {
        return Ok(());
    }

    // Measure the destination and preserve hierarchy error precedence on cycles.
    let mut parent_depth = 0usize;
    let mut cur = Some(parent);
    while let Some(id) = cur {
        if id == child {
            return Ok(());
        }
        let Some(node) = dom.node(id) else { break };
        match (node.parent, &node.data) {
            (Some(p), _) => {
                parent_depth += 1;
                cur = Some(p);
            }
            (None, NodeData::Fragment { host: Some(host) } | NodeData::ShadowRoot { host, .. }) => cur = Some(*host),
            _ => break,
        }
    }
    let Some(max_delta) = MAX_DOM_DEPTH.checked_sub(parent_depth).filter(|&d| d > 0) else {
        return Err(vm.range_error("DOM depth limit exceeded"));
    };

    // Walk sibling and parent links. Only template content needs an explicit
    // worklist. Splicing a fragment moves its children, so start it at delta 0.
    let mut pending = Vec::new();
    let mut next_root = Some((child, usize::from(!is_frag)));
    while let Some((root, root_delta)) = next_root.take().or_else(|| pending.pop()) {
        let (mut cur, mut delta) = (root, root_delta);
        loop {
            if let Some(content) = dom.template_content(cur) {
                if dom.first_child(content).is_some() {
                    if delta >= max_delta {
                        return Err(vm.range_error("DOM depth limit exceeded"));
                    }
                    pending.push((content, delta));
                }
            }
            if let Some(shadow) = dom.shadow_root(cur).filter(|&sr| dom.first_child(sr).is_some()) {
                if delta >= max_delta {
                    return Err(vm.range_error("DOM depth limit exceeded"));
                }
                pending.push((shadow, delta));
            }
            if let Some(first) = dom.first_child(cur) {
                delta += 1;
                if delta > max_delta {
                    return Err(vm.range_error("DOM depth limit exceeded"));
                }
                cur = first;
                continue;
            }
            while cur != root {
                if let Some(next) = dom.next_sibling(cur) {
                    cur = next;
                    break;
                }
                cur = dom.parent(cur).expect("descendant has parent");
                delta -= 1;
            }
            if cur == root {
                break;
            }
        }
    }
    Ok(())
}

pub(crate) fn construct_node(cx: &mut JsContext, a: &[JsValue], class: &str) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("Node constructor requires new")); }
    let fallback = with_host(cx,|vm,h| Ok(h.proto(vm, class)))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target,fallback)?;
    let data = if matches!(class,"DocumentFragment"|"Document") || arg(a,0).is_undefined() { String::new() }
        else { cx.to_string(a[0])?.to_string() };
    let (vm, h) = host_parts(cx)?;
    reserve(vm,h,1)?;
    // The node document is the constructor's window's; a new document belongs to its realm.
    let owner = crate::frames_nav::realm_doc(vm,h).unwrap_or(h.page.doc);
    let n = match class {
        "Document" => {
            let doc = h.page.dom.create_document();
            h.documents.xml.insert(doc);
            h.documents.realms.insert(doc, h.doc_realm_id(owner));
            doc
        }
        "Text" => h.page.dom.create_text(&data),
        "Comment" => h.page.dom.create_comment(&data),
        _ => h.page.dom.create_fragment(),
    };
    if class != "Document" { h.set_owner(n, owner); }
    h.detached_roots.insert(n);
    let object = h.wrap_node(vm,n);
    vm.set_object_proto(object.as_obj().unwrap(), Some(proto));
    Ok(object)
}

pub(crate) fn install(vm: &mut Vm, host: &WebHost) {
    crate::character_data::install(vm,host);
    let n = host.bootstrap_root_proto("Node");
    let d = host.bootstrap_root_proto("Document");
    let e = host.bootstrap_root_proto("Element");
    let f = host.bootstrap_root_proto("DocumentFragment");
    macro_rules! prop {
        ($p:expr, $getter:ident, $($key:literal),+) => { $(accessor(vm,$p,$key,Some(|cx,t,_| $getter(cx,t,$key)),None);)+ };
    }
    prop!(n, node_identity, "nodeType","nodeName");
    prop!(n, get, "ownerDocument","parentNode","parentElement","firstChild","lastChild",
        "nextSibling","previousSibling","childNodes","isConnected","baseURI");
    prop!(d, document_get, "doctype","contentType","documentURI","documentElement","rootElement","head","currentScript","readyState","URL","defaultView",
        "children","firstElementChild","lastElementChild","childElementCount");
    accessor(vm,d,"lastModified",Some(|cx,t,_| crate::documents::last_modified_text(cx,t)),None);
    accessor(vm,d,"body",Some(|cx,t,_| document_get(cx,t,"body")),Some(set_body));
    crate::html_controls::reflected_attrs!(vm, d, document_attr, set_document_attr;
        "dir" => "dir", "fgColor" => "text", "linkColor" => "link",
        "vlinkColor" => "vlink", "alinkColor" => "alink", "bgColor" => "bgcolor");
    prop!(e, node_identity, "prefix","tagName","localName");
    prop!(e, get, "children","firstElementChild","lastElementChild","nextElementSibling","previousElementSibling","childElementCount","content");
    prop!(host.bootstrap_root_proto("CharacterData"), get, "nextElementSibling","previousElementSibling");
    prop!(f, get, "children","firstElementChild","lastElementChild","childElementCount");
    for (p,key) in [(n,"textContent"),(n,"nodeValue"),(d,"title"),(d,"cookie"),(e,"innerHTML"),(e,"outerHTML"),
        (host.bootstrap_root_proto("CharacterData"),"data")] {
        match key {
            "textContent" => accessor(vm,p,key,Some(|cx,t,_| get(cx,t,"textContent")),Some(|cx,t,a| set(cx,t,a,"textContent"))),
            "nodeValue" => accessor(vm,p,key,Some(|cx,t,_| get(cx,t,"nodeValue")),Some(|cx,t,a| set(cx,t,a,"nodeValue"))),
            "data" => accessor(vm,p,key,Some(|cx,t,_| get(cx,t,"data")),Some(|cx,t,a| set(cx,t,a,"data"))),
            "title" => accessor(vm,p,key,Some(|cx,t,_| document_get(cx,t,"title")),Some(|cx,t,a| set(cx,t,a,"title"))),
            "cookie" => accessor(vm,p,key,Some(|cx,t,_| document_cookie(cx,t,None)),Some(|cx,t,a| document_cookie(cx,t,Some(arg(a,0))))),
            "innerHTML" => accessor(vm,p,key,Some(|cx,t,_| get(cx,t,"innerHTML")),Some(|cx,t,a| set(cx,t,a,"innerHTML"))),
            _ => accessor(vm,p,key,Some(|cx,t,_| get(cx,t,"outerHTML")),Some(|cx,t,a| set(cx,t,a,"outerHTML"))),
        }
    }
    let script = host.bootstrap_root_proto("HTMLScriptElement");
    macro_rules! script_text {
        ($($key:literal),*) => { $(accessor(vm, script, $key,
            Some(|cx, t, _| script_text(cx, t, $key, None)),
            Some(|cx, t, a| script_text(cx, t, $key, Some(arg(a, 0)))));)* };
    }
    script_text!("text", "textContent", "innerText");
    let script_ctor = crate::js_host::own(vm, script, "constructor").as_obj().unwrap();
    method(vm, script_ctor, "supports", 1, |cx, _, a| {
        if a.is_empty() { return Err(cx.vm.type_error("HTMLScriptElement.supports requires 1 argument")); }
        let s = cx.to_string(a[0])?;
        Ok(JsValue::from_bool(matches!(&*s, "classic" | "module" | "importmap")))
    });
    use crate::documents::{ready_promise, DocumentPhase};
    accessor(vm,d,"parsed",Some(|cx,t,_| ready_promise(cx,t,DocumentPhase::Parsed)),None);
    accessor(vm,d,"contentLoaded",Some(|cx,t,_| ready_promise(cx,t,DocumentPhase::ContentLoaded)),None);
    accessor(vm,d,"loaded",Some(|cx,t,_| ready_promise(cx,t,DocumentPhase::Loaded)),None);
    // The `[Unscopable]` members of Document, ParentNode, ChildNode and `Element.slot`.
    for (proto, names) in [
        (d, &["fullscreen","prepend","append","replaceChildren","parsed","contentLoaded","loaded"][..]),
        (f, &["prepend","append","replaceChildren"][..]),
        (e, &["slot","before","after","replaceWith","remove","prepend","append","replaceChildren"][..]),
        (host.bootstrap_root_proto("CharacterData"), &["before","after","replaceWith","remove"][..]),
        (host.bootstrap_root_proto("DocumentType"), &["before","after","replaceWith","remove"][..]),
    ] {
        let unsc = vm.alloc_ordinary(None);
        for &k in names {
            let atom = vm.atoms.intern(k);
            vm.define_value(unsc, atom, JsValue::TRUE, PropFlags::DEFAULT);
        }
        vm.define_value(proto, makepad_js::Atom::SYM_UNSCOPABLES, JsValue::from_obj(unsc), PropFlags(PropFlags::CONFIGURABLE));
    }
    let node_ctor = crate::js_host::own(vm,n,"constructor").as_obj().unwrap();
    for (key,value) in NODE_CONSTANTS {
        let key = vm.atoms.intern(key);
        for o in [node_ctor,n] { vm.define_value(o,key,JsValue::from_i32(i32::from(value)),PropFlags(PropFlags::ENUMERABLE)); }
    }
    for key in ["cloneNode","getRootNode","compareDocumentPosition","isSameNode","isEqualNode","normalize"] {
        let cb: makepad_js::NativeCallback = match key {
            "cloneNode" => |cx,t,a| node_op(cx,t,a,"cloneNode"), "getRootNode" => |cx,t,a| node_op(cx,t,a,"getRootNode"),
            "compareDocumentPosition" => |cx,t,a| node_op(cx,t,a,"compareDocumentPosition"),
            "isSameNode" => |cx,t,a| node_op(cx,t,a,"isSameNode"), "isEqualNode" => |cx,t,a| node_op(cx,t,a,"isEqualNode"),
            _ => |cx,t,a| node_op(cx,t,a,"normalize"),
        };
        method(vm,n,key,u16::from(!matches!(key,"getRootNode"|"normalize"|"cloneNode")),cb);
    }
    method(vm,d,"createElementNS",2,create_ns);
    crate::js_host::named_methods!(vm, d, node_op, "importNode": 1, "adoptNode": 1);
    let sr = host.bootstrap_root_proto("ShadowRoot");
    accessor(vm,sr,"innerHTML",Some(|cx,t,_| get(cx,t,"innerHTML")),Some(|cx,t,a| set(cx,t,a,"innerHTML")));
    method(vm,d,"createElement",1,|cx,t,a| create(cx,t,a,"element"));
    method(vm,d,"createTextNode",1,|cx,t,a| create(cx,t,a,"text"));
    method(vm,d,"createComment",1,|cx,t,a| create(cx,t,a,"comment"));
    method(vm,d,"createDocumentFragment",0,|cx,t,a| create(cx,t,a,"fragment"));
    method(vm,d,"open",0,crate::scripts::document_open);
    method(vm,d,"close",0,crate::scripts::document_close);
    method(vm,d,"write",1,crate::scripts::document_write);
    method(vm,d,"writeln",1,crate::scripts::document_writeln);
    method(vm, d, "getElementById", 1, |cx, t, a| query(cx, t, a, QueryRoot::Document, Query::Id));
    method(vm, f, "getElementById", 1, |cx, t, a| query(cx, t, a, QueryRoot::Fragment, Query::Id));
    macro_rules! parent_node {
        ($proto:ident, $root:ident) => {{
            method(vm, $proto, "querySelector", 1, |cx, t, a| query(cx, t, a, QueryRoot::$root, Query::First));
            method(vm, $proto, "querySelectorAll", 1, |cx, t, a| query(cx, t, a, QueryRoot::$root, Query::All));
            method(vm, $proto, "moveBefore", 2, crate::dom_node_ops::move_before);
        }};
    }
    parent_node!(d, Document);
    parent_node!(e, Element);
    parent_node!(f, Fragment);
    for name in ["matches", "webkitMatchesSelector"] {
        method(vm, e, name, 1, |cx, t, a| query(cx, t, a, QueryRoot::Element, Query::Matches));
    }
    method(vm, e, "closest", 1, |cx, t, a| query(cx, t, a, QueryRoot::Element, Query::Closest));
    for p in [e, host.bootstrap_root_proto("ShadowRoot")] {
        method(vm, p, "setHTMLUnsafe", 1, |cx, t, a| {
            require_args(cx, a, 1)?;
            set(cx, t, a, "setHTMLUnsafe")
        });
    }
    let doc_ctor = crate::js_host::own(vm, d, "constructor").as_obj().unwrap();
    method(vm, doc_ctor, "parseHTMLUnsafe", 1, |cx, _, a| {
        require_args(cx, a, 1)?;
        let html = crate::trusted_types_js::verify_html(cx, arg(a, 0), "Document parseHTMLUnsafe")?;
        maybe_reap_dom(cx, markup_nodes(&html))?;
        let (vm, h) = host_parts(cx)?;
        let doc = h.page.dom.create_document();
        h.detached_roots.insert(doc);
        // A new HTML document has the constructor's realm and the default about:blank URL.
        let owner = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        h.documents.realms.insert(doc, h.doc_realm_id(owner));
        let mut parser = HtmlParser::new(doc);
        parser.set_scripting(false);
        parser.set_max_nodes(Some(h.config.max_dom_nodes));
        parser.feed(&html);
        parser.set_eof();
        loop {
            match parser.step(&mut h.page.dom) {
                makepad_web_dom::ParseStep::ExecuteScript(_) => parser.script_done(),
                makepad_web_dom::ParseStep::Done | makepad_web_dom::ParseStep::NeedInput => break,
            }
        }
        Ok(h.wrap_node(vm, doc))
    });
    method(vm,n,"hasChildNodes",0,|cx,t,_|with_dom_node(cx,t,|_,h,n|{Ok(JsValue::from_bool(h.page.dom.first_child(n).is_some()))}));
    method(vm,n,"appendChild",1,|cx,t,a| mutate(cx,t,a,"append"));
    method(vm,n,"insertBefore",2,|cx,t,a| mutate(cx,t,a,"insert"));
    method(vm,n,"replaceChild",2,|cx,t,a| mutate(cx,t,a,"replace"));
    method(vm,n,"removeChild",1,|cx,t,a| mutate(cx,t,a,"removeChild"));
    method(vm,n,"contains",1,|cx,t,a| {
        require_args(cx, a, 1)?;
        let (vm, h, parent) = node_parts(cx, t)?;
        if a[0].is_nullish() { return Ok(JsValue::FALSE); }
        let child = h.node(vm, a[0], HostClass::Node)?;
        Ok(JsValue::from_bool(h.page.dom.contains(parent, child)))
    });
    for p in [e,host.bootstrap_root_proto("CharacterData"),host.bootstrap_root_proto("DocumentType")] {
        method(vm,p,"remove",0,|cx,t,a| mutate(cx,t,a,"remove"));
    }
}

fn html_root(dom: &Dom, doc: NodeId) -> Option<NodeId> {
    dom.document_element(doc).filter(|&root| dom.is_element(root, Namespace::Html, "html"))
}

fn html_child(dom: &Dom, doc: NodeId, tag: &str) -> Option<NodeId> {
    let root = html_root(dom, doc)?;
    dom.children(root).find(|&c| dom.element_data(c).is_some_and(|e| {
        e.is_html(tag) || tag == "body" && e.is_html("frameset")
    }))
}

fn svg_root(h: &WebHost, doc: NodeId) -> Option<NodeId> {
    let dom = &h.page.dom;
    dom.document_element(doc).filter(|&root| dom.is_element(root, Namespace::Svg, "svg") && h.known_namespace(root, Namespace::Svg))
}

fn title_element(h: &WebHost, doc: NodeId) -> Option<NodeId> {
    let dom = &h.page.dom;
    if let Some(svg) = svg_root(h, doc) {
        return dom.children(svg).find(|&n| dom.is_element(n, Namespace::Svg, "title") && h.known_namespace(n, Namespace::Svg));
    }
    dom.descendants(doc).find(|&n| dom.is_element(n, Namespace::Html, "title"))
}

fn optional(vm: &mut Vm, h: &mut WebHost, n: Option<NodeId>) -> JsValue {
    n.map_or(JsValue::NULL,|n| h.wrap_node(vm,n))
}

fn node_identity(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    let node = h.page.dom.node(n).ok_or_else(|| vm.type_error("Unknown node"))?;
    // Attr, CDATA and processing instructions each share one arena kind.
    let (kind, name) = match &node.data {
        NodeData::Element(e) => {
            if key == "nodeType" { return Ok(JsValue::from_i32(1)); }
            if key == "localName" { return Ok(vm.name_string(&e.tag)); }
            let (ns, prefix) = h.element_namespace(n, e.ns);
            if key == "prefix" { return Ok(prefix.map_or(JsValue::NULL, |s| vm.name_string(s))); }
            let upper = ns == makepad_web_dom::HTML_NAMESPACE && h.has_html_owner(n);
            if let Some(prefix) = prefix {
                let mut qualified = format!("{prefix}:{}", e.tag);
                if upper { qualified.make_ascii_uppercase(); }
                return Ok(vm.name_string(&qualified));
            }
            if !upper { return Ok(vm.name_string(&e.tag)); }
            // Fold common HTML names without a temporary heap allocation.
            let mut bytes = [0; 64];
            if let Some(buf) = bytes.get_mut(..e.tag.len()) {
                buf.copy_from_slice(e.tag.as_bytes());
                buf.make_ascii_uppercase();
                return Ok(vm.name_string(std::str::from_utf8(buf).expect("ASCII case preserves UTF-8")));
            }
            return Ok(vm.name_string(&e.tag.to_ascii_uppercase()));
        }
        NodeData::Fragment {..} => h.attrs.nodes.get(&n).map_or((11, "#document-fragment"), |a| (2, a.name.as_str())),
        NodeData::ShadowRoot {..} => (11, "#document-fragment"),
        NodeData::Text(_) if h.documents.cdata.contains(&n) => (4, "#cdata-section"),
        NodeData::Text(_) => (3, "#text"),
        NodeData::Comment(_) => h.documents.instructions.get(&n).map_or((8, "#comment"), |s| (7, s.as_str())),
        NodeData::Document {..} => (9, "#document"),
        NodeData::Doctype(d) => (10, d.name.as_str()),
    };
    match key {
        "nodeType" => Ok(JsValue::from_i32(kind)),
        "nodeName" => Ok(vm.name_string(name)),
        _ => Err(vm.type_error("Expected Element")),
    }
}

fn get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    if matches!(key, "nodeValue" | "data") {
        let cdata = with_dom_node(cx, t, |_, h, n| {
            Ok((!h.attrs.nodes.contains_key(&n) && h.page.dom.character_data(n).is_some()).then_some(n))
        })?;
        if let Some(n) = cdata {
            if let Some(val) = crate::character_data::read_cdata_js(cx, n)? {
                return Ok(val);
            }
        }
    }
    let (vm, h, n) = node_parts(cx, t)?;
    node_value(vm, h, n, key)
}

fn document_get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let doc = h.document_receiver(vm, t)?;
    node_value(vm, h, doc, key)
}

/// Document colors reflect only a body, even when document.body returns a frameset.
fn document_attr_target(dom: &Dom, doc: NodeId, name: &str) -> Option<NodeId> {
    if name == "dir" { return html_root(dom, doc); }
    html_child(dom, doc, "body").filter(|&n| dom.is_element(n, Namespace::Html, "body"))
}

fn document_attr(cx: &mut JsContext, t: JsValue, name: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let doc = h.document_receiver(vm, t)?;
    let dom = &h.page.dom;
    let value = document_attr_target(dom, doc, name).and_then(|n| dom.get_attr(n, name));
    Ok(vm.new_string(if name == "dir" {
        crate::html_controls::keyword(value, &["ltr", "rtl", "auto"], "", "")
    } else { value.unwrap_or("") }))
}

fn set_document_attr(cx: &mut JsContext, t: JsValue, name: &str, value: JsValue) -> JsResult<JsValue> {
    let doc = with_host(cx, |vm, h| h.document_receiver(vm, t))?;
    // String conversion can replace the root or body.
    let text = if name != "dir" && value.is_null() { String::new() } else { cx.to_string(value)?.to_string() };
    let (_, h) = host_parts(cx)?;
    let Some(target) = document_attr_target(&h.page.dom, doc, name) else { return Ok(JsValue::UNDEFINED) };
    h.change_plain_attr(target, name, Some(&text));
    mutated(cx, JsValue::UNDEFINED)
}

fn node_value(vm: &mut Vm, h: &mut WebHost, n: NodeId, key: &str) -> JsResult<JsValue> {
    if key=="content" && h.page.dom.template_content(n).is_some(){h.template_document(vm,h.owner_document(n))?;}
    let p = &h.page;
    let dom = &p.dom;
    let node = dom.node(n).ok_or_else(|| vm.type_error("Unknown node"))?;
    let related = match key {
        "parentNode" => node.parent, "parentElement" => node.parent.filter(|n| dom.element_data(*n).is_some()),
        "firstChild" => node.first_child, "lastChild" => node.last_child,
        "nextSibling" => node.next_sibling, "previousSibling" => node.prev_sibling,
        "ownerDocument" if node.is_document() => None,
        "ownerDocument" => Some(h.owner_document(n)),
        "doctype" => dom.children(n).find(|&c| matches!(dom.node(c).map(|v| &v.data),Some(NodeData::Doctype(_)))),
        "documentElement" => dom.document_element(n),
        "rootElement" => svg_root(h, n),
        "head" | "body" => html_child(dom, n, key),
        "currentScript" => h.current_script.filter(|&(d, _)| d == n).map(|(_, s)| s),
        "content" => dom.template_content(n),
        "firstElementChild" => dom.children(n).find(|&n| dom.element_data(n).is_some()),
        "lastElementChild" => dom.children_rev(n).find(|&n| dom.element_data(n).is_some()),
        "nextElementSibling" => std::iter::successors(node.next_sibling, |&n| dom.next_sibling(n)).find(|&n| dom.element_data(n).is_some()),
        "previousElementSibling" => std::iter::successors(node.prev_sibling, |&n| dom.prev_sibling(n)).find(|&n| dom.element_data(n).is_some()),
        "childNodes" => {
            return Ok(crate::collections_js::wrap_child_nodes(vm, h, n));
        }
        "children" => {
            return Ok(crate::collections_js::wrap_children(vm, h, n));
        }
        "childElementCount" => return Ok(JsValue::number(dom.children(n).filter(|&c| dom.element_data(c).is_some()).count() as f64)),
        "nodeValue"|"textContent" if h.attrs.nodes.contains_key(&n)=>return Ok(vm.new_string(h.attr_value(&h.attrs.nodes[&n]))),
        "contentType" => return Ok(vm.new_string(h.documents.mime(n))),
        "textContent" if matches!(node.data,NodeData::Document{..} | NodeData::Doctype(_)) => return Ok(JsValue::NULL),
        "textContent" => return Ok(vm.new_string(&dom.text_content(n))),
        "scriptText" => return Ok(vm.new_string(&crate::scripts::child_text_content(dom, n))),
        "nodeValue" | "data" => return Ok(dom.character_data(n).map_or(JsValue::NULL, |s| vm.new_string(s))),
        "innerHTML" | "outerHTML" => {
            let children_only = key == "innerHTML";
            let markup = if h.documents.xml.contains(&h.owner_document(n)) {
                h.serialize_xml(n, children_only)
            } else {
                dom.serialize_with_instructions(n, children_only, &h.documents.instructions)
            };
            return Ok(vm.new_string(&markup));
        }
        "readyState" => {
            let s = h.document_readiness(n);
            return Ok(vm.new_string(s.as_str()));
        }
        "isConnected" => return Ok(JsValue::from_bool(dom.node(dom.composed_root(n)).is_some_and(|v|v.is_document()))),
        "URL" | "documentURI" => return Ok(vm.new_string(&h.document_url(n).to_string())),
        "baseURI" => return Ok(vm.new_string(&h.document_base(h.owner_document(n)).to_string())),
        "defaultView" => {
            let target = if n == p.doc {
                Some(None)
            } else {
                h.frames.frame_of_doc(n).map(Some)
            };
            let caller = crate::frame_proxy::caller_context(vm, h);
            return Ok(target
                .and_then(|ctx| crate::frame_proxy::window_ref_for(vm, h, ctx, caller))
                .map_or(JsValue::NULL, JsValue::from_obj));
        }
        "title" => return Ok(vm.new_string(&title_element(h, n).map(|t| {
            crate::tree_build::collapsed(&crate::scripts::child_text_content(dom, t))
        }).unwrap_or_default())),
        _ => unreachable!(),
    };
    Ok(optional(vm,h,related))
}

/// Makes room for the `count` nodes an operation is about to create. One script may drop any number
/// of nodes, which live until their wrappers are collected, and nodes put no pressure on the script
/// heap. So this collects where the limit would refuse the new nodes, and before that whenever the DOM
/// is past half its limit and holds twice what the last such collection left.
pub(crate) fn maybe_reap_dom(cx: &mut JsContext, count: usize) -> JsResult<()> {
    let full = with_host(cx, |_, h| {
        let (held, limit) = (h.page.dom.node_count(), h.config.max_dom_nodes);
        Ok(held.saturating_add(count) > limit || held > limit / 2 && held > h.nodes_after_reap.saturating_mul(2))
    })?;
    if full {
        cx.collect_garbage();
        with_host(cx, |_, h| {
            h.last_noop_reap = None;
            h.reap_detached_dom_force();
            h.nodes_after_reap = h.page.dom.node_count();
            Ok(())
        })?;
    }
    Ok(())
}

/// The most nodes `markup` makes but for those the parser implies: an element and a text per tag.
pub(crate) fn markup_nodes(markup: &str) -> usize {
    1 + 2 * markup.bytes().filter(|&b| b == b'<').count()
}

/// The context selects the tokenizer state. Script handling comes from the
/// document, which may differ from the owner of the destination template contents.
pub(crate) fn parse_fragment(
    vm: &mut Vm, h: &mut WebHost, context: Option<NodeId>, document: NodeId, markup: &str,
) -> JsResult<NodeId> {
    let scripting = h.scripts_allowed(document);
    let mut instructions = Vec::new();
    let fragment = match context.filter(|&n| h.page.dom.element_data(n).is_some()) {
        Some(element) => HtmlParser::parse_element_fragment(
            &mut h.page.dom, element, markup, h.config.max_dom_nodes, scripting, &mut instructions,
        ),
        None => HtmlParser::parse_fragment_with_instructions(
            &mut h.page.dom, "body", Namespace::Html, markup, h.config.max_dom_nodes, scripting, &mut instructions,
        ),
    }.ok_or_else(|| vm.range_error("DOM node limit exceeded"))?;
    crate::dom_extra_js::note_instructions(h, instructions);
    Ok(fragment)
}

pub(crate) fn reserve(vm: &mut Vm, h: &mut WebHost, count: usize) -> JsResult<()> {
    if h.page.dom.node_count().saturating_add(count) > h.config.max_dom_nodes {
        h.reap_detached_dom_force();
    }
    if h.page.dom.node_count().saturating_add(count) > h.config.max_dom_nodes {
        return Err(vm.range_error("DOM node limit exceeded"));
    }
    Ok(())
}

pub(crate) fn valid_element_name(name: &str) -> bool {
    makepad_web_dom::is_valid_element_local_name(name)
}

fn create(cx: &mut JsContext, this: JsValue, args: &[JsValue], kind: &str) -> JsResult<JsValue> {
    let doc = with_host(cx, |vm, h| h.document_receiver(vm, this))?;
    if kind != "fragment" && args.is_empty() { return Err(cx.vm.type_error("Missing node data or name")); }
    maybe_reap_dom(cx, 3)?;
    let value = if kind == "fragment" { String::new() } else { cx.to_string(arg(args,0))?.to_string() };
    let raw_utf16 = if matches!(kind, "text" | "comment") && value.contains('\u{FFFD}') {
        Some(crate::character_data::js_val_to_utf16(cx, arg(args, 0), &value)?)
    } else { None };
    let (html,xhtml) = with_host(cx,|_,h| Ok((!h.documents.xml.contains(&doc),h.documents.mime(doc)=="application/xhtml+xml")))?;
    if kind == "element" {
        if !valid_element_name(&value) {
            return with_host(cx, |vm,h| Err(h.dom_exception(vm,"InvalidCharacterError","Invalid element local name")));
        }
        if html { if let Some(el) = crate::custom_elements_js::create_defined(cx,doc,&value.to_ascii_lowercase())? { return Ok(el); } }
    }
    let (vm, h) = host_parts(cx)?;
    let template = kind == "element" && (html && value.eq_ignore_ascii_case("template") || xhtml && value == "template");
    if template {
        reserve(vm,h,2 + usize::from(!h.documents.template_docs.contains_key(&doc)))?;
        h.template_document(vm,doc)?;
    } else {
        reserve(vm,h,1)?;
    }
    let dom = &mut h.page.dom;
    let node = match kind {
        "element" if xhtml => dom.create_element(Namespace::Html,&value),
        "element" if !html => dom.create_element(Namespace::Svg,&value),
        "element" => dom.create_element(Namespace::Html,&value.to_ascii_lowercase()),
        "text" => dom.create_text(&value), "comment" => dom.create_comment(&value), _ => dom.create_fragment(),
    };
    if let Some(units) = raw_utf16 { crate::character_data::store_units(h, node, units); }
    if kind == "element" && !html && !xhtml { h.documents.names.insert(node,(String::new(),None)); }
    h.own_detached(node, doc);
    Ok(h.wrap_node(vm,node))
}

/// HTML Document.cookie. Check the receiver before conversion, then use its current
/// document URL and origin, including sandbox and navigation policy.
fn document_cookie(cx: &mut JsContext, t: JsValue, field: Option<JsValue>) -> JsResult<JsValue> {
    let doc = with_host(cx, |vm, h| h.document_receiver(vm, t))?;
    let field = field.map(|value| cx.to_string(value)).transpose()?;
    let (vm, h) = host_parts(cx)?;
    let url = h.document_url(doc);
    if !matches!(url.scheme(), "http" | "https") || !h.is_active_doc(doc) {
        return Ok(if field.is_some() { JsValue::UNDEFINED } else { vm.new_string("") });
    }
    if matches!(h.document_origin(doc), makepad_web_net::Origin::Opaque(_)) {
        return Err(h.dom_exception(vm, "SecurityError", "The document's origin is opaque"));
    }
    let top = crate::cookie_store_js::top_origin(h, doc);
    if let Some(field) = field {
        h.worker.set_document_cookie(&url, &top, &field);
        Ok(JsValue::UNDEFINED)
    } else {
        Ok(vm.new_string(&h.worker.document_cookie(&url, &top)))
    }
}

/// HTMLScriptElement shadows the inherited string setters with TrustedScript sinks.
fn script_text(cx: &mut JsContext, t: JsValue, name: &str, value: Option<JsValue>) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    if !crate::html_interfaces::implements(h, n, "HTMLScriptElement") { return Err(vm.type_error("Illegal invocation")); }
    let key = if name == "text" { "scriptText" } else { name };
    let Some(value) = value else {
        return if name == "innerText" { crate::cssom_view_js::inner_text(cx, n) } else { node_value(vm, h, n, key) };
    };
    let value = if name == "innerText" && value.is_null() || name == "textContent" && value.is_nullish() {
        vm.new_string("")
    } else { value };
    let value = crate::trusted_types_js::verify_script_text(cx, t, n, name, value)?;
    if name == "innerText" {
        return crate::dom_extra_js::set_inner_text(cx, t, &[value]);
    }
    set(cx, t, &[value], key)
}

fn set(cx: &mut JsContext, t: JsValue, args: &[JsValue], key: &str) -> JsResult<JsValue> {
    if key == "title" { with_host(cx, |vm, h| h.document_receiver(vm, t))?; }
    let v = crate::trusted_types_js::verify_sink(cx, t, key, arg(args,0))?;
    let value = if (v.is_nullish() && matches!(key,"textContent"|"nodeValue"))
        || (v.is_null() && matches!(key,"data"|"innerHTML"|"outerHTML")) { String::new() }
        else { cx.to_string(v)?.to_string() };
    let run_scripts = key == "setHTMLUnsafe" && crate::dom_extra_js::fragment_runs_scripts(cx, arg(args, 1))?;
    if matches!(key, "data" | "nodeValue") {
        let cdata = with_dom_node(cx, t, |_, h, n| {
            Ok((!h.attrs.nodes.contains_key(&n) && h.page.dom.character_data(n).is_some()).then_some(n))
        })?;
        if let Some(n) = cdata {
            crate::character_data::write_cdata_js(cx, n, v, &value)?;
            return mutated(cx, JsValue::UNDEFINED);
        }
    }
    match key {
        "innerHTML" | "outerHTML" | "setHTMLUnsafe" => maybe_reap_dom(cx, markup_nodes(&value))?,
        "textContent" | "scriptText" | "title" => maybe_reap_dom(cx, 2)?,
        _ => {}
    }
    let value = with_dom_node(cx, t, |vm, h, n| {
        match key {
            "nodeValue" | "textContent" if h.attrs.nodes.contains_key(&n)=>h.attr_set(n,&value),
            "data" | "nodeValue" => crate::ranges::set_data(h,n,&value),
            "title" | "textContent" | "scriptText" => {
                let mut target = n;
                if key == "title" {
                    let svg = svg_root(h, n);
                    if svg.is_none() && html_root(&h.page.dom, n).is_none() { return Ok(JsValue::UNDEFINED); }
                    if let Some(title) = title_element(h, n) {
                        target = title;
                    } else {
                        let (parent, ns, before) = if let Some(svg) = svg {
                            (svg, Namespace::Svg, h.page.dom.first_child(svg))
                        } else if let Some(head) = html_child(&h.page.dom, n, "head") {
                            (head, Namespace::Html, None)
                        } else { return Ok(JsValue::UNDEFINED); };
                        let extra = 1 + usize::from(!value.is_empty());
                        if logical_depth(&h.page.dom, parent) + extra > MAX_DOM_DEPTH {
                            return Err(vm.range_error("DOM depth limit exceeded"));
                        }
                        reserve(vm, h, extra)?;
                        target = h.page.dom.create_element(ns, "title");
                        h.set_owner(target, n);
                        insert(vm, h, parent, target, before)?;
                    }
                }
                if h.page.dom.character_data(target).is_some() { crate::ranges::set_data(h,target,&value); }
                else if h.page.dom.node(target).is_some_and(|n| n.is_element() || n.is_fragment_like()) {
                    let text = if value.is_empty() {
                        None
                    } else {
                        if logical_depth(&h.page.dom, target) >= MAX_DOM_DEPTH {
                            return Err(vm.range_error("DOM depth limit exceeded"));
                        }
                        reserve(vm, h, 1)?;
                        Some(h.page.dom.create_text(&value))
                    };
                    replace_all_nodes(vm, h, target, text, false)?;
                }
            }
            "innerHTML" | "outerHTML" | "setHTMLUnsafe" => {
                let outer = key == "outerHTML";
                let allow_dsd = key == "setHTMLUnsafe";
                let target = if outer {
                    let Some(parent) = h.page.dom.parent(n) else { return Ok(JsValue::UNDEFINED) };
                    if h.page.dom.node(parent).is_some_and(|n| n.is_document()) { return Err(h.dom_exception(vm,"NoModificationAllowedError","Cannot replace a document child with markup")); }
                    parent
                } else { h.page.dom.template_content(n).unwrap_or(n) };
                let context = if outer { target } else { n };
                let doc = h.owner_document(n);
                let fragment = parse_fragment(vm, h, Some(context), doc, &value)?;
                // Parsed nodes belong to the target's document from the start.
                h.set_owner(fragment, h.owner_document(target));
                if let Err(err) = check_insert_depth(vm, &h.page.dom, target, fragment, outer.then_some(n)) {
                    h.page.dom.free_subtree(fragment);
                    return Err(err);
                }
                let queued = h.custom_elements.save_mark();
                upgrade_new(h,fragment);
                if run_scripts { crate::scripts::enable_fragment_scripts(h, fragment); }
                let result = if outer {
                    crate::dom_replace::replace_markup(vm, h, target, fragment, n)
                } else {
                    replace_all_nodes(vm, h, target, Some(fragment), run_scripts)
                };
                if result.is_err() { h.custom_elements.rollback(queued); }
                h.documents.owners.remove(&fragment);
                h.page.dom.free_subtree(fragment);
                result?;
                let shadows = if allow_dsd { attach_declarative_shadows_in(h, target) } else { Vec::new() };
                for s in shadows {
                    upgrade_new(h, s);
                    if run_scripts {
                        crate::scripts::enable_fragment_scripts(h, s);
                        crate::dom_replace::connect_subtree(h, s, crate::dom_replace::Insertion::Replace);
                    } else if h.is_in_active_doc(target) { crate::frames::connected_subtree(h, s); }
                }
            }
            _ => unreachable!(),
        }
        if matches!(key,"textContent"|"scriptText"|"innerHTML"|"setHTMLUnsafe") { crate::scripts::script_connected(h,n); }
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx,value)
}

pub(crate) fn attach_declarative_shadows_in(h: &mut WebHost, root: NodeId) -> Vec<NodeId> {
    use makepad_web_dom::{ShadowMode, ShadowRootOptions, SlotAssignmentMode};
    let mut created = Vec::new();
    let mut stack = vec![root];
    while let Some(cur) = stack.pop() {
        let templates: Vec<NodeId> = h.page.dom.descendants(cur)
            .filter(|&n| h.page.dom.element_data(n).is_some_and(|e| e.is_html("template") && e.attr("shadowrootmode").is_some()))
            .collect();
        for tmpl in templates {
            let mode = match h.page.dom.get_attr(tmpl, "shadowrootmode") {
                Some(m) if m.eq_ignore_ascii_case("open") => ShadowMode::Open,
                Some(m) if m.eq_ignore_ascii_case("closed") => ShadowMode::Closed,
                _ => continue,
            };
            let (Some(host), Some(content)) = (h.page.dom.parent(tmpl), h.page.dom.template_content(tmpl)) else { continue };
            let delegates_focus = h.page.dom.has_attr(tmpl, "shadowrootdelegatesfocus");
            let manual = h.page.dom.get_attr(tmpl, "shadowrootslotassignment").is_some_and(|v| v.eq_ignore_ascii_case("manual"));
            let slot_assignment = if manual { SlotAssignmentMode::Manual } else { SlotAssignmentMode::Named };
            let options = ShadowRootOptions { mode, delegates_focus, slot_assignment, clonable: false, serializable: false };
            if let Ok(shadow) = h.page.dom.attach_shadow_with_options(host, options) {
                let _ = h.page.dom.append_child(shadow, content);
                h.page.dom.detach(tmpl);
                h.page.dom.free_subtree(tmpl);
                created.push(shadow);
                stack.push(shadow);
            }
        }
    }
    created
}

fn is_simple_css_ident(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() {
        return false;
    }
    let first_ok = b[0].is_ascii_alphabetic()
        || b[0] == b'_'
        || (b[0] == b'-' && b.len() >= 2 && (b[1].is_ascii_alphabetic() || b[1] == b'_' || b[1] == b'-'));
    first_ok && b.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

enum FastSimpleSelector<'a> {
    Class(&'a str),
    Id(&'a str),
    Tag(&'a str),
}

fn fast_simple_selector(raw: &str) -> Option<FastSimpleSelector<'_>> {
    // CSS Syntax §4.2 whitespace is strictly ASCII space/tab/LF/CR/FF (never U+00A0 NBSP).
    let s = raw.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c'));
    if let Some(cls) = s.strip_prefix('.') {
        is_simple_css_ident(cls).then_some(FastSimpleSelector::Class(cls))
    } else if let Some(id) = s.strip_prefix('#') {
        is_simple_css_ident(id).then_some(FastSimpleSelector::Id(id))
    } else if is_simple_css_ident(s) {
        Some(FastSimpleSelector::Tag(s))
    } else {
        None
    }
}

enum QueryRoot { Document, Element, Fragment }
enum Query { Id, Closest, Matches, All, First }
enum QueryResult { Node(Option<NodeId>), List(Vec<NodeId>), Matches(bool) }

fn query_nodes(dom: &Dom, n: NodeId, op: Query, matches: impl Fn(NodeId) -> bool) -> QueryResult {
    match op {
        Query::Closest => QueryResult::Node(std::iter::once(n).chain(dom.ancestors(n)).find(|&el| matches(el))),
        Query::Matches => QueryResult::Matches(matches(n)),
        Query::All => QueryResult::List(dom.descendants(n).filter(|&el| matches(el)).collect()),
        Query::First => QueryResult::Node(dom.descendants(n).find(|&el| matches(el))),
        Query::Id => unreachable!("ID lookup uses the document index"),
    }
}

fn query(cx: &mut JsContext, t: JsValue, a: &[JsValue], root: QueryRoot, op: Query) -> JsResult<JsValue> {
    let n = match root {
        QueryRoot::Document => with_host(cx, |vm, h| h.document_receiver(vm, t))?,
        QueryRoot::Element => crate::elem_bindings::element_receiver(cx, t)?,
        QueryRoot::Fragment => {
            let (vm, h, n) = node_parts(cx, t)?;
            if !h.page.dom.node(n).is_some_and(|node| node.is_fragment_like()) || h.attrs.nodes.contains_key(&n) {
                return Err(vm.type_error("Expected DocumentFragment"));
            }
            n
        }
    };
    require_args(cx, a, 1)?;
    let query = cx.to_string(a[0])?;
    let (vm, h) = host_parts(cx)?;
    let dom = &h.page.dom;
    if matches!(op, Query::Id) {
        let found = dom.get_element_by_id(n, &query);
        return Ok(optional(vm, h, found));
    }
    let doc = h.owner_document(n);
    let result = if let Some(fast) = fast_simple_selector(&query) {
        let xml_doc = h.documents.xml.contains(&doc);
        query_nodes(dom, n, op, |el| dom.element_data(el).is_some_and(|e| match fast {
            FastSimpleSelector::Class(c) => e.has_class(c),
            FastSimpleSelector::Id(id) => e.id() == Some(id),
            FastSimpleSelector::Tag(tag) if !xml_doc && h.element_namespace(el, e.ns).0 == makepad_web_dom::HTML_NAMESPACE => {
                e.tag.eq_ignore_ascii_case(tag)
            }
            FastSimpleSelector::Tag(tag) => e.tag == tag,
        }))
    } else {
        let selectors = crate::selector_query::parse_query_selector(&query)
            .map_err(|_| h.dom_exception(vm, "SyntaxError", "Invalid CSS selector"))?;
        let scope = dom.element_data(n).map(|_| n);
        let sr = dom.node(n).is_some_and(|nd| nd.is_shadow_root()).then_some(n);
        query_nodes(dom, n, op, selectors.matcher(h, scope, doc, sr))
    };
    Ok(match result {
        QueryResult::Node(found) => optional(vm, h, found),
        QueryResult::List(nodes) => return in_receiver_realm(cx, t, |cx| {
            with_host(cx, |vm, h| Ok(crate::collections_js::wrap_node_list(vm, h, nodes)))
        }),
        QueryResult::Matches(yes) => JsValue::from_bool(yes),
    })
}

/// `document.body = value` (HTML §3.1.7): a `body` or `frameset` replaces the current one, or is
/// appended to the document element.
fn set_body(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let value = arg(a, 0);
    let found = with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        let new = if value.is_nullish() { None } else {
            let new = h.node(vm, value, HostClass::Node)?;
            let Some(data) = h.page.dom.element_data(new).filter(|e| e.ns == Namespace::Html) else {
                return Err(vm.type_error("Expected an HTMLElement"));
            };
            (data.tag == "body" || data.tag == "frameset").then_some(new)
        };
        let invalid = |h: &mut WebHost, vm: &mut Vm| h.dom_exception(vm, "HierarchyRequestError", "Not a body or frameset element");
        let Some(new) = new else { return Err(invalid(h, vm)) };
        let dom = &h.page.dom;
        let Some(parent) = dom.document_element(doc) else { return Err(invalid(h, vm)) };
        let old = html_child(dom, doc, "body");
        if old == Some(new) { return Ok(None); }
        Ok(Some((h.wrap_node(vm, parent), old.map(|old| h.wrap_node(vm, old)))))
    })?;
    let Some((parent, old)) = found else { return Ok(JsValue::UNDEFINED) };
    cx.root(parent);
    match old {
        Some(old) => { cx.root(old); mutate(cx, parent, &[value, old], "replace")?; }
        None => { mutate(cx, parent, &[value], "append")?; }
    }
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn mutate(cx: &mut JsContext, this: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let value = with_dom_node(cx,this,|vm,h,parent|{
        if op == "remove" { detach(h,parent); return Ok(JsValue::UNDEFINED); }
        if a.is_empty() || (op == "insert" && a.len() < 2) { return Err(vm.type_error("Missing node argument")); }
        let value = arg(a,0);
        let child = h.node(vm,value,HostClass::Node)?;
        if op == "removeChild" {
            if h.page.dom.parent(child) != Some(parent) { return Err(h.dom_exception(vm,"NotFoundError","The reference is not a child of this node")); }
            detach(h,child);
            return Ok(value);
        }
        let before = if op == "replace" || (op == "insert" && !arg(a,1).is_nullish()) {
            Some(h.node(vm,arg(a,1),HostClass::Node)?)
        } else { None };
        if op == "replace" {
            let old = before.unwrap();
            replace(vm,h,parent,child,old)?;
            return Ok(arg(a,1));
        }
        insert(vm,h,parent,child,before)?;
        Ok(value)
    })?;
    mutated(cx,value)
}

/// Check the intended tree before removal hooks, range splits or adoption.
/// Attributes are represented by arena nodes only in the bindings.
pub(crate) fn validate_change(vm: &mut Vm, h: &WebHost, parent: NodeId, change: ChildChange) -> JsResult<()> {
    let dom = &h.page.dom;
    let invalid = |vm: &mut Vm| h.dom_exception(vm, "HierarchyRequestError", "Invalid tree insertion");
    if h.attrs.nodes.contains_key(&parent) || change.node().is_some_and(|node| h.attrs.nodes.contains_key(&node)) {
        return Err(invalid(vm));
    }
    if let ChildChange::ReplaceAll(Some(node)) = change {
        if dom.node(node).is_some_and(|n| n.is_shadow_root()) { return Err(invalid(vm)); }
    }
    match dom.validate_child_change(parent, change) {
        Ok(()) => Ok(()),
        Err(DomError::NotFound) => Err(h.dom_exception(vm, "NotFoundError", "Reference is not a child of the parent")),
        Err(_) => Err(invalid(vm)),
    }
}

/// Inserts `child` (a fragment's children when it is one) into `parent`
/// before `before`: depth checks, then the move with its custom element and
/// slot hooks, then scripts that became connected.
pub(crate) fn insert(vm: &mut Vm, h: &mut WebHost, parent: NodeId, child: NodeId, before: Option<NodeId>) -> JsResult<()> {
    if h.attrs.nodes.contains_key(&child) || h.attrs.nodes.contains_key(&parent){return Err(h.dom_exception(vm,"HierarchyRequestError","Cannot insert an attribute or its children"));}
    check_insert_depth(vm, &h.page.dom, parent, child, before)?;
    let node = h.page.dom.node(child);
    let is_shadow_frag = node.is_some_and(|n| n.is_shadow_root());
    let moved = if node.is_some_and(|n| n.is_fragment_like()) {
        std::borrow::Cow::Owned(h.page.dom.children(child).collect::<Vec<_>>())
    } else {
        std::borrow::Cow::Borrowed(std::slice::from_ref(&child))
    };
    // These are either one node or siblings in the same fragment.
    let old_parent = moved.first().and_then(|&n| h.page.dom.parent(n));
    let was_connected = moved.first().is_some_and(|&n| h.is_in_active_doc(n));
    if let Some(old_p) = old_parent {
        if !h.ranges.is_empty() || !h.traversals.is_empty() {
            validate_change(vm, h, parent, ChildChange::Insert { node: child, before })?;
            for &n in moved.iter().rev() {
                crate::traversal::removing(h, n);
                crate::ranges::removing(h, n);
            }
        }
        for &n in moved.iter() {
            crate::html_controls::sync_select_before_move(h, Some(old_p), n);
            crate::shadow_js::signal_slot_if_empty(h, old_p);
            h.media.open_popovers.remove(&n);
            if h.input.focus.is_some_and(|f| h.page.dom.contains(n, f)) {
                crate::interaction::clear_focus(h);
            }
            h.page.dom.attach_transient_observers(n, old_p);
        }
    }
    let queued = (h.custom_elements.save_mark(), h.shadow.pending_slotchanges.len());
    removing(h,child);
    crate::custom_elements_js::adopting_into(h, &moved, parent);
    let insert_res = if is_shadow_frag {
        validate_change(vm, h, parent, ChildChange::Insert { node: child, before }).and_then(|()| {
            for &c in moved.iter() {
                if let Err(err) = h.page.dom.insert_before(parent, c, before) {
                    return Err(h.dom_exception(vm, &err.to_string(), "Invalid tree insertion"));
                }
            }
            Ok(())
        })
    } else {
        h.page.dom.insert_before(parent,child,before).map_err(|err| h.dom_exception(vm,&err.to_string(),"Invalid tree insertion"))
    };
    if let Err(err) = insert_res {
        h.custom_elements.rollback(queued.0);
        h.shadow.pending_slotchanges.truncate(queued.1);
        return Err(err);
    }
    if let Some(&first)=moved.first(){crate::ranges::inserted(h,parent,first,moved.len());}
    crate::shadow_js::signal_slot_if_empty(h, parent);
    crate::dom_replace::connect_parent(h, parent);
    let parent_connected = h.is_in_active_doc(parent);
    for &c in moved.iter() {
        h.detached_roots.remove(&c);
        if !parent_connected && was_connected {
            crate::tree_build::prune_cached_styles(h, c, true, true);
        }
        crate::html_controls::sync_select_after_change(h, old_parent, parent, c);
        crate::dom_replace::connect_subtree(h, c, crate::dom_replace::Insertion::Insert);
    }
    crate::scripts::script_connected(h,parent);
    Ok(())
}

/// Web IDL's argument-count check for an operation with `n` required arguments.
pub(crate) fn require_args(cx: &mut JsContext, a: &[JsValue], n: usize) -> JsResult<()> {
    if a.len() >= n { return Ok(()); }
    Err(cx.vm.type_error(&format!("{n} argument(s) required, but only {} present", a.len())))
}

fn node_op(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    if matches!(op, "isSameNode" | "isEqualNode") { require_args(cx, a, 1)?; }
    let first_arg = arg(a,0);
    let flag = match op {
        "cloneNode" => cx.vm.truthy(first_arg),
        "importNode" => cx.vm.truthy(arg(a,1)),
        "getRootNode" if first_arg.is_object() => { let v = cx.get_named(first_arg,"composed")?; cx.vm.truthy(v) }
        _ => false,
    };
    if matches!(op, "cloneNode" | "importNode") {
        let count = with_host(cx, |vm, h| {
            // A copy is no larger than the DOM its source is in: below half the limit there is room.
            if !flag || h.page.dom.node_count() <= h.config.max_dom_nodes / 2 { return Ok(1); }
            let source = h.node(vm, if op == "importNode" { first_arg } else { t }, HostClass::Node)?;
            Ok(crate::js_host::component(&h.page.dom, source).len())
        })?;
        maybe_reap_dom(cx, count)?;
    }
    let value = with_dom_node(cx,t,|vm,h,n|{
        let other = match op {
            "importNode" | "adoptNode" | "compareDocumentPosition" => Some(h.node(vm,first_arg,HostClass::Node)?),
            "isSameNode" | "isEqualNode" => h.try_id(vm,first_arg,HostClass::Node).map(node_id),
            _ => None,
        };
        let dom = &h.page.dom;
        let result = match op {
            "getRootNode" => if flag { dom.composed_root(n) } else { dom.subtree_root(n) },
            "compareDocumentPosition" => return Ok(JsValue::from_i32(i32::from(dom.compare_document_position(n,other.unwrap())))),
            "isSameNode" => return Ok(JsValue::from_bool(other == Some(n))),
            "isEqualNode" => return Ok(JsValue::from_bool(other.is_some_and(|o| crate::dom_node_ops::equal_nodes(h,n,o)))),
            "normalize" => {
                crate::ranges::normalize(h,n);
                return Ok(JsValue::UNDEFINED);
            }
            _ => {
                let source = other.unwrap_or(n);
                let node = dom.node(source).ok_or_else(|| vm.type_error("Unknown node"))?;
                if node.is_document() && op != "cloneNode" || node.is_shadow_root() && op != "adoptNode" {
                    return Err(h.dom_exception(vm,"NotSupportedError","This node cannot be cloned or adopted"));
                }
                if op == "adoptNode" {
                    if node.is_shadow_root() { return Err(h.dom_exception(vm,"HierarchyRequestError","Shadow roots cannot be adopted")); }
                    let is_hosted_frag = matches!(node.data, NodeData::Fragment { host: Some(_) });
                    let owner = h.owner_document(source);
                    detach(h,source);
                    if is_hosted_frag {
                        h.set_owner_explicit(source, n);
                    } else {
                        h.set_owner(source, n);
                    }
                    let mut stack = vec![source];
                    let mut template_contents = Vec::new();
                    while let Some(cur) = stack.pop() {
                        for d in std::iter::once(cur).chain(h.page.dom.descendants(cur)) {
                            if let Some(content) = h.page.dom.template_content(d) {
                                template_contents.push(content);
                                stack.push(content);
                            }
                        }
                    }
                    if !template_contents.is_empty() {
                        h.template_document(vm, n)?;
                        let td = h.documents.template_docs[&n];
                        for content in template_contents {
                            h.set_owner_explicit(content, td);
                            let desc: Vec<NodeId> = h.page.dom.descendants(content).filter(|&d| d != content).collect();
                            for d in desc { h.set_owner_explicit(d, td); }
                        }
                    }
                    if owner != n { crate::custom_elements_js::adopting(h,source,owner,n); }
                    source
                } else {
                    let copy = h.page.dom.clone_node(source,flag,h.config.max_dom_nodes)
                        .map_err(|_| vm.range_error("DOM node limit exceeded"))?;
                    h.copy_node_info(source,copy);
                    let owner = if op == "importNode" { n } else { h.owner_document(source) };
                    h.own_detached(copy, owner);
                    upgrade_new(h,copy);
                    copy
                }
            }
        };
        Ok(h.wrap_node(vm,result))
    })?;
    if matches!(op,"cloneNode"|"importNode"|"adoptNode"|"normalize") { mutated(cx,value) } else { Ok(value) }
}

fn create_ns(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let doc = with_host(cx, |vm, h| h.document_receiver(vm, t))?;
    if a.len()<2 {return Err(cx.vm.type_error("Missing namespace or name"));}
    maybe_reap_dom(cx, 3)?;
    let ns = if a[0].is_nullish() {String::new()} else {cx.to_string(a[0])?.to_string()};
    let name = cx.to_string(a[1])?;
    if ns==makepad_web_dom::HTML_NAMESPACE && !name.contains(':') {
        if let Some(el)=crate::custom_elements_js::create_defined(cx,doc,&name)?{return Ok(el);}
    }
    let (vm, h) = host_parts(cx)?;
    let n=crate::documents::element_ns(vm,h,&ns,&name)?;
    h.own_detached(n, doc);
    Ok(h.wrap_node(vm,n))
}
