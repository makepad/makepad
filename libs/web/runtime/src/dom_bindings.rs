//! DOM tree interfaces, selector lookup and changes to the live arena.
pub(crate) use crate::dom_replace::{detach, replace, replace_all_nodes};
use crate::custom_elements_js::{inserted, mutated, removing, upgrade_new};
use crate::js_host::{accessor, arg, method, with_host, HostClass, WebHost};
use crate::shadow_js::node_id;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{NativeCallback, JsContext, JsValue, PropFlags};
use makepad_web_dom::{Dom, HtmlParser, Namespace, NodeData, NodeId, MAX_TREE_DEPTH};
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

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    Some(match name {
        "Document" => |cx,_,a| construct_node(cx,a,"Document"),
        "Text" => |cx,_,a| construct_node(cx,a,"Text"),
        "Comment" => |cx,_,a| construct_node(cx,a,"Comment"),
        "DocumentFragment" => |cx,_,a| construct_node(cx,a,"DocumentFragment"),
        _ => return None,
    })
}

fn construct_node(cx: &mut JsContext, a: &[JsValue], class: &str) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("Node constructor requires new")); }
    let fallback = with_host(cx,|_,h| Ok(h.protos[class]))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target,fallback)?;
    let data = if matches!(class,"DocumentFragment"|"Document") || arg(a,0).is_undefined() { String::new() }
        else { cx.to_string(a[0])?.to_string() };
    with_host(cx, |vm,h| {
        reserve(vm,h,1)?;
        let n = match class {
            "Document" => { let doc = h.page.dom.create_document(); h.documents.xml.insert(doc); doc },
            "Text" => h.page.dom.create_text(&data),
            "Comment" => h.page.dom.create_comment(&data),
            _ => h.page.dom.create_fragment(),
        };
        h.detached_roots.insert(n);
        let object = h.wrap_node(vm,n);
        vm.set_object_proto(object.as_obj().unwrap(), Some(proto));
        Ok(object)
    })
}

pub(crate) fn install(vm: &mut Vm, host: &WebHost) {
    crate::character_data::install(vm,host);
    let n = host.protos["Node"];
    let d = host.protos["Document"];
    let e = host.protos["Element"];
    let f = host.protos["DocumentFragment"];
    macro_rules! prop { ($p:expr, $($key:literal),+) => { $(accessor(vm,$p,$key,Some(|cx,t,_| get(cx,t,$key)),None);)+ }; }
    prop!(n, "nodeType","nodeName","ownerDocument","parentNode","parentElement","firstChild","lastChild",
        "nextSibling","previousSibling","childNodes","isConnected","baseURI");
    prop!(d,"doctype","contentType","documentURI","documentElement","rootElement","head","body","currentScript","readyState","URL","defaultView",
        "children","firstElementChild","lastElementChild","childElementCount");
    prop!(e,"prefix","tagName","localName","children","firstElementChild","lastElementChild","nextElementSibling","previousElementSibling","childElementCount","content");
    prop!(host.protos["CharacterData"],"nextElementSibling","previousElementSibling");
    prop!(f,"children","firstElementChild","lastElementChild","childElementCount");
    for (p,key) in [(n,"textContent"),(n,"nodeValue"),(host.protos["HTMLElement"],"innerText"),(d,"title"),(d,"cookie"),(e,"innerHTML"),(e,"outerHTML"),
        (host.protos["CharacterData"],"data")] {
        match key {
            "textContent" => accessor(vm,p,key,Some(|cx,t,_| get(cx,t,"textContent")),Some(|cx,t,a| set(cx,t,a,"textContent"))),
            "innerText" => accessor(vm,p,key,Some(|cx,t,_| crate::cssom_view_js::inner_text(cx,t)),Some(|cx,t,a| set(cx,t,a,"textContent"))),
            "nodeValue" => accessor(vm,p,key,Some(|cx,t,_| get(cx,t,"nodeValue")),Some(|cx,t,a| set(cx,t,a,"nodeValue"))),
            "data" => accessor(vm,p,key,Some(|cx,t,_| get(cx,t,"data")),Some(|cx,t,a| set(cx,t,a,"data"))),
            "title" => accessor(vm,p,key,Some(|cx,t,_| get(cx,t,"title")),Some(|cx,t,a| set(cx,t,a,"title"))),
            "cookie" => accessor(vm,p,key,Some(|cx,t,_| get(cx,t,"cookie")),Some(|cx,t,a| set(cx,t,a,"cookie"))),
            "innerHTML" => accessor(vm,p,key,Some(|cx,t,_| get(cx,t,"innerHTML")),Some(|cx,t,a| set(cx,t,a,"innerHTML"))),
            _ => accessor(vm,p,key,Some(|cx,t,_| get(cx,t,"outerHTML")),Some(|cx,t,a| set(cx,t,a,"outerHTML"))),
        }
    }
    let script = host.protos["HTMLScriptElement"];
    accessor(vm,script,"text",Some(|cx,t,_| get(cx,t,"scriptText")),Some(|cx,t,a| set(cx,t,a,"scriptText")));
    let script_ctor = crate::js_host::own(vm, script, "constructor").as_obj().unwrap();
    method(vm, script_ctor, "supports", 1, |cx, _, a| {
        if a.is_empty() { return Err(cx.vm.type_error("HTMLScriptElement.supports requires 1 argument")); }
        let s = cx.to_string(a[0])?;
        Ok(JsValue::from_bool(matches!(&*s, "classic" | "module" | "importmap")))
    });
    for (proto, names) in [
        (e, &["before","after","replaceWith","remove","prepend","append","replaceChildren","moveBefore"][..]),
        (host.protos["CharacterData"], &["before","after","replaceWith","remove"][..]),
        (host.protos["DocumentType"], &["before","after","replaceWith","remove"][..]),
    ] {
        let unsc = vm.alloc_object(None, makepad_js::ObjectKind::Ordinary);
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
    method(vm,d,"importNode",1,|cx,t,a| node_op(cx,t,a,"importNode"));
    method(vm,d,"adoptNode",1,|cx,t,a| node_op(cx,t,a,"adoptNode"));
    let sr = host.protos["ShadowRoot"];
    method(vm,sr,"getElementById",1,|cx,t,a| query(cx,t,a,"id"));
    accessor(vm,sr,"innerHTML",Some(|cx,t,_| get(cx,t,"innerHTML")),Some(|cx,t,a| set(cx,t,a,"innerHTML")));
    method(vm,d,"createElement",1,|cx,t,a| create(cx,t,a,"element"));
    method(vm,d,"createTextNode",1,|cx,t,a| create(cx,t,a,"text"));
    method(vm,d,"createComment",1,|cx,t,a| create(cx,t,a,"comment"));
    method(vm,d,"createDocumentFragment",0,|cx,t,a| create(cx,t,a,"fragment"));
    method(vm,d,"open",0,crate::scripts::document_open);
    method(vm,d,"close",0,crate::scripts::document_close);
    method(vm,d,"write",1,crate::scripts::document_write);
    method(vm,d,"writeln",1,crate::scripts::document_writeln);
    for p in [d, f] { method(vm,p,"getElementById",1,|cx,t,a| query(cx,t,a,"id")); }
    for p in [d,e,f] {
        method(vm,p,"querySelector",1,|cx,t,a| query(cx,t,a,"first"));
        method(vm,p,"querySelectorAll",1,|cx,t,a| query(cx,t,a,"all"));
        method(vm,p,"moveBefore",2,move_before);
    }
    method(vm,e,"matches",1,|cx,t,a| query(cx,t,a,"matches"));
    method(vm,e,"webkitMatchesSelector",1,|cx,t,a| query(cx,t,a,"matches"));
    method(vm,e,"closest",1,|cx,t,a| query(cx,t,a,"closest"));
    for p in [e, host.protos["ShadowRoot"]] {
        method(vm, p, "setHTMLUnsafe", 1, |cx, t, a| set(cx, t, a, "setHTMLUnsafe"));
    }
    let doc_ctor = crate::js_host::own(vm, d, "constructor").as_obj().unwrap();
    method(vm, doc_ctor, "parseHTMLUnsafe", 1, |cx, _, a| {
        let html = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |vm, h| {
            let doc = h.page.dom.create_document();
            h.detached_roots.insert(doc);
            h.documents.urls.insert(doc, h.page.url.clone());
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
        })
    });
    method(vm,n,"hasChildNodes",0,|cx,t,_|with_host(cx,|vm,h|{let n=h.node(vm,t,HostClass::Node)?;Ok(JsValue::from_bool(h.page.dom.first_child(n).is_some()))}));
    method(vm,n,"appendChild",1,|cx,t,a| mutate(cx,t,a,"append"));
    method(vm,n,"insertBefore",2,|cx,t,a| mutate(cx,t,a,"insert"));
    method(vm,n,"replaceChild",2,|cx,t,a| mutate(cx,t,a,"replace"));
    method(vm,n,"removeChild",1,|cx,t,a| mutate(cx,t,a,"removeChild"));
    method(vm,n,"contains",1,|cx,t,a| mutate(cx,t,a,"contains"));
    for p in [e,host.protos["CharacterData"],host.protos["DocumentType"]] {
        method(vm,p,"remove",0,|cx,t,a| mutate(cx,t,a,"remove"));
    }
}

fn first(dom: &Dom, n: NodeId, tag: &str) -> Option<NodeId> {
    dom.descendants(n).find(|&n| dom.is_element(n,Namespace::Html,tag))
}
fn optional(vm: &mut Vm, h: &mut WebHost, n: Option<NodeId>) -> JsValue {
    n.map_or(JsValue::NULL,|n| h.wrap_node(vm,n))
}
fn name(data: &NodeData) -> String {
    match data {
        NodeData::Document {..} => "#document".into(), NodeData::Fragment {..} | NodeData::ShadowRoot {..} => "#document-fragment".into(),
        NodeData::Text(_) => "#text".into(), NodeData::Comment(_) => "#comment".into(),
        NodeData::Doctype(d) => d.name.clone(), NodeData::Element(e) if e.ns == Namespace::Html => e.tag.to_ascii_uppercase(),
        NodeData::Element(e) => e.tag.clone(),
    }
}

fn get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    if matches!(key, "nodeValue" | "data") {
        let cdata = with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            Ok((!h.attrs.nodes.contains_key(&n) && h.page.dom.character_data(n).is_some()).then_some(n))
        })?;
        if let Some(n) = cdata {
            if let Some(val) = crate::character_data::read_cdata_js(cx, n)? {
                return Ok(val);
            }
        }
    }
    with_host(cx, |vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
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
            "rootElement" => dom.document_element(n).filter(|&el| dom.is_element(el, Namespace::Svg, "svg")),
            "head" | "body" => dom.document_element(n).and_then(|root| dom.children(root).find(|&c| dom.element_data(c).is_some_and(|e| e.is_html(key) || key=="body" && e.is_html("frameset")))), "currentScript" => h.current_script.filter(|&(d, _)| d == n).map(|(_, s)| s),
            "content" => dom.template_content(n),
            "firstElementChild" => dom.children(n).find(|&n| dom.element_data(n).is_some()),
            "lastElementChild" => dom.children(n).filter(|&n| dom.element_data(n).is_some()).last(),
            "nextElementSibling" => std::iter::successors(node.next_sibling, |&n| dom.next_sibling(n)).find(|&n| dom.element_data(n).is_some()),
            "previousElementSibling" => std::iter::successors(node.prev_sibling, |&n| dom.prev_sibling(n)).find(|&n| dom.element_data(n).is_some()),
            "childNodes" => {
                return Ok(crate::collections_js::wrap_child_nodes(vm, h, n));
            }
            "children" => {
                return Ok(crate::collections_js::wrap_children(vm, h, n));
            }
            "childElementCount" => return Ok(JsValue::number(dom.children(n).filter(|&c| dom.element_data(c).is_some()).count() as f64)),
            "nodeType" if h.attrs.nodes.contains_key(&n)=>return Ok(JsValue::from_i32(2)),
            "nodeName" if h.attrs.nodes.contains_key(&n)=>return Ok(vm.new_string(&h.attrs.nodes[&n].name)),
            "nodeValue"|"textContent" if h.attrs.nodes.contains_key(&n)=>return Ok(vm.new_string(h.attr_value(&h.attrs.nodes[&n]))),
            "nodeType" if h.documents.cdata.contains(&n) => return Ok(JsValue::from_i32(4)),
            "nodeType" if h.documents.instructions.contains_key(&n) => return Ok(JsValue::from_i32(7)),
            "contentType" => return Ok(vm.new_string(h.documents.mime(n))),
            "prefix" => return Ok(h.documents.names.get(&n).and_then(|(_,p)|p.as_ref()).map_or(JsValue::NULL,|s|vm.new_string(s))),
            "nodeType" => return Ok(JsValue::from_i32(match node.data {
                NodeData::Document {..} => 9, NodeData::Fragment {..} | NodeData::ShadowRoot {..} => 11, NodeData::Text(_) => 3,
                NodeData::Comment(_) => 8, NodeData::Doctype(_) => 10, NodeData::Element(_) => 1,
            })),
            "textContent" if matches!(node.data,NodeData::Document{..} | NodeData::Doctype(_)) => return Ok(JsValue::NULL),
            "textContent" => return Ok(vm.new_string(&dom.text_content(n))),
            "scriptText" => return Ok(vm.new_string(&crate::scripts::child_text_content(dom, n))),
            "nodeValue" | "data" => return Ok(dom.character_data(n).map_or(JsValue::NULL, |s| vm.new_string(s))),
            "innerHTML" => return Ok(vm.new_string(&dom.serialize_children(dom.template_content(n).unwrap_or(n)))),
            "outerHTML" => return Ok(vm.new_string(&dom.serialize_html(n))),
            "tagName" | "nodeName" => {
                let value = if h.documents.cdata.contains(&n) { "#cdata-section".into() }
                    else if let Some(target) = h.documents.instructions.get(&n) {target.clone()}
                    else if let Some(e) = dom.element_data(n) {
                        let mut q = e.tag.clone();
                        if let Some((_,Some(prefix))) = h.documents.names.get(&n) { q = format!("{prefix}:{q}"); }
                        if e.ns == Namespace::Html && !h.documents.xml.contains(&h.owner_document(n)) { q.make_ascii_uppercase(); }
                        q
                    } else {name(&node.data)};
                return Ok(vm.new_string(&value));
            }
            "localName" => return Ok(vm.new_string(dom.element_data(n).map_or("",|e| e.tag.as_str()))),
            "readyState" => {
                let s = if n == p.doc { h.ready_state } else { h.frames.doc_ready_state(n).unwrap_or(crate::scripts::ReadyState::Complete) };
                return Ok(vm.new_string(s.as_str()));
            }
            "isConnected" => return Ok(JsValue::from_bool(dom.node(dom.composed_root(n)).is_some_and(|v|v.is_document()))),
            "URL" | "documentURI" => return Ok(vm.new_string(&h.document_url(n).to_string())),
            "baseURI" => return Ok(vm.new_string(&h.document_base(h.owner_document(n)).to_string())),
            "defaultView" => {
                let win = if n == p.doc { Some(h.frames.root_global_or(vm)) } else { h.frames.doc_window(n) };
                return Ok(win.map_or(JsValue::NULL, JsValue::from_obj));
            }
            "cookie" => return cookie_url(h, n).map(|u| vm.new_string(&u.map(|u| h.worker.cookie_header_for_js(&u)).unwrap_or_default()))
                .map_err(|()| h.dom_exception(vm, "SecurityError", "The document's origin is opaque")),
            "title" => return Ok(vm.new_string(&first(dom,n,"title").map(|t| crate::tree_build::collapsed(&dom.text_content(t))).unwrap_or_default())),
            _ => unreachable!(),
        };
        Ok(optional(vm,h,related))
    })
}

pub(crate) fn maybe_reap_dom(cx: &mut JsContext, count: usize) -> JsResult<()> {
    let over = with_host(cx, |_, h| {
        Ok(h.page.dom.node_count().saturating_add(count) > h.config.max_dom_nodes)
    })?;
    if over {
        cx.collect_garbage();
        with_host(cx, |_, h| { h.reap_detached_dom_force(); Ok(()) })?;
    }
    Ok(())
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
    if kind != "fragment" && args.is_empty() { return Err(cx.vm.type_error("Missing node data or name")); }
    maybe_reap_dom(cx, 3)?;
    let value = if kind == "fragment" { String::new() } else { cx.to_string(arg(args,0))?.to_string() };
    let raw_utf16 = if matches!(kind, "text" | "comment") && value.contains('\u{FFFD}') {
        Some(crate::character_data::js_val_to_utf16(cx, arg(args, 0), &value)?)
    } else { None };
    let doc = with_host(cx,|vm,h| h.document_receiver(vm,this))?;
    let (html,xhtml) = with_host(cx,|_,h| Ok((!h.documents.xml.contains(&doc),h.documents.mime(doc)=="application/xhtml+xml")))?;
    if kind == "element" {
        if !valid_element_name(&value) {
            return with_host(cx, |vm,h| Err(h.dom_exception(vm,"InvalidCharacterError","Invalid element local name")));
        }
        if html && with_host(cx,|_,h|Ok(doc==h.page.doc))? { if let Some(el) = crate::custom_elements_js::create_defined(cx,&value.to_ascii_lowercase())? { return Ok(el); } }
    }
    with_host(cx, |vm,h| {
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
        h.set_owner(node,doc);
        h.detached_roots.insert(node);
        Ok(h.wrap_node(vm,node))
    })
}

/// The URL `document.cookie` of `doc` reads and writes (HTML §3.1.3): None for a cookie-averse
/// document (no browsing context, or a URL that is not http(s)); Err for an opaque origin.
fn cookie_url(h: &WebHost, doc: NodeId) -> Result<Option<makepad_web_net::Url>, ()> {
    let (url, mut d) = (h.document_url(doc), doc);
    let mut opaque = matches!(h.page.origin, makepad_web_net::Origin::Opaque(_));
    while d != h.page.doc {
        let Some(id) = h.frames.frame_of_doc(d).filter(|id| h.frames.by_iframe[id].doc == d) else { return Ok(None) };
        opaque |= h.page.dom.get_attr(id, "sandbox").is_some_and(|t| !t.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case("allow-same-origin")));
        d = h.owner_document(id);
    }
    if !matches!(url.scheme(), "http" | "https") { Ok(None) } else if opaque { Err(()) } else { Ok(Some(url)) }
}

fn set(cx: &mut JsContext, t: JsValue, args: &[JsValue], key: &str) -> JsResult<JsValue> {
    let v = crate::trusted_types_js::verify_sink(cx, t, key, arg(args,0))?;
    let value = if (v.is_nullish() && matches!(key,"textContent"|"nodeValue"))
        || (v.is_null() && matches!(key,"data"|"innerHTML"|"outerHTML")) { String::new() }
        else { cx.to_string(v)?.to_string() };
    if matches!(key, "data" | "nodeValue") {
        let cdata = with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            Ok((!h.attrs.nodes.contains_key(&n) && h.page.dom.character_data(n).is_some()).then_some(n))
        })?;
        if let Some(n) = cdata {
            crate::character_data::write_cdata_js(cx, n, v, &value)?;
            return mutated(cx, JsValue::UNDEFINED);
        }
    }
    let value = with_host(cx, |vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
        match key {
            "nodeValue" | "textContent" if h.attrs.nodes.contains_key(&n)=>h.attr_set(n,&value),
            "data" | "nodeValue" => crate::ranges::set_data(h,n,&value),
            "cookie" => if let Some(url) = cookie_url(h, n).map_err(|()| h.dom_exception(vm, "SecurityError", "The document's origin is opaque"))? {
                h.worker.set_cookie_from_js(&url, &value); },
            "title" | "textContent" | "scriptText" => {
                let mut target = n;
                if key == "title" {
                    if let Some(title) = first(&h.page.dom,n,"title") { target = title; }
                    else if let Some(head) = first(&h.page.dom,n,"head") {
                        let extra = 1 + usize::from(!value.is_empty());
                        if logical_depth(&h.page.dom, head) + extra > MAX_DOM_DEPTH {
                            return Err(vm.range_error("DOM depth limit exceeded"));
                        }
                        reserve(vm,h,extra)?;
                        target = h.page.dom.create_element(Namespace::Html,"title");
                        h.page.dom.append_child(head,target).map_err(|_| vm.type_error("Invalid title"))?;
                    } else { return Ok(JsValue::UNDEFINED); }
                }
                if h.page.dom.character_data(target).is_some() { crate::ranges::set_data(h,target,&value); }
                else if h.page.dom.node(target).is_some_and(|n| n.is_element() || n.is_fragment() || n.is_shadow_root()) {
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
                let (tag,ns) = h.page.dom.element_data(if outer {target} else {n})
                    .map(|e| (e.tag.clone(),e.ns)).unwrap_or_else(|| ("body".into(),Namespace::Html));
                let fragment = HtmlParser::parse_fragment_bounded(&mut h.page.dom,&tag,ns,&value,h.config.max_dom_nodes)
                    .ok_or_else(|| vm.range_error("DOM node limit exceeded"))?;
                if let Err(err) = check_insert_depth(vm, &h.page.dom, target, fragment, outer.then_some(n)) {
                    h.page.dom.free_subtree(fragment);
                    return Err(err);
                }
                let queued = h.custom_elements.reactions.len();
                upgrade_new(h,fragment);
                let result = if outer {
                    crate::dom_replace::replace_markup(vm, h, target, fragment, n)
                } else {
                    replace_all_nodes(vm, h, target, Some(fragment), false)
                };
                if result.is_err() { h.custom_elements.reactions.truncate(queued); }
                h.page.dom.free_subtree(fragment);
                let _kids = result?;
                let shadows = if allow_dsd { attach_declarative_shadows_in(h, target) } else { Vec::new() };
                for s in shadows {
                    upgrade_new(h, s);
                    if h.is_in_active_doc(target) { crate::frames::connected_subtree(h, s); }
                }
            }
            _ => unreachable!(),
        }
        if matches!(key,"textContent"|"scriptText"|"innerHTML"|"setHTMLUnsafe") { crate::scripts::script_connected(h,n); }
        h.dirty.hints |= matches!(key,"innerHTML"|"outerHTML"|"setHTMLUnsafe");
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx,value)
}

fn attach_declarative_shadows_in(h: &mut WebHost, root: NodeId) -> Vec<NodeId> {
    use makepad_web_dom::ShadowMode;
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
            let delegates = h.page.dom.has_attr(tmpl, "shadowrootdelegatesfocus");
            let manual = h.page.dom.get_attr(tmpl, "shadowrootslotassignment").is_some_and(|v| v.eq_ignore_ascii_case("manual"));
            if let Ok(shadow) = h.page.dom.attach_shadow(host, mode, delegates) {
                if manual { h.shadow.manual_roots.insert(shadow); }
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

fn query(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("Missing selector argument")); }
    let query = cx.to_string(a[0])?;
    with_host(cx,|vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
        let dom = &h.page.dom;
        let result = if op == "id" { dom.get_element_by_id(n,&query) } else {
            let selectors = crate::selector_query::parse_query_selector(&query)
                .map_err(|_| h.dom_exception(vm,"SyntaxError","Invalid CSS selector"))?;
            let doc = h.owner_document(n);
            let scope = dom.element_data(n).map(|_| n);
            let sr = dom.node(n).is_some_and(|nd| nd.is_shadow_root()).then_some(n);
            let matches = |el: &NodeId| dom.element_data(*el).is_some() && selectors.matches_node(h, scope, doc, sr, *el);
            match op {
                "closest" => std::iter::once(n).chain(dom.ancestors(n)).find(matches),
                "matches" => return Ok(JsValue::from_bool(matches(&n))),
                "all" => {
                    let nodes = dom.descendants(n).filter(|&el| el != n && matches(&el)).collect();
                    return Ok(crate::collections_js::wrap_node_list(vm, h, nodes));
                }
                _ => dom.descendants(n).find(|&el| el != n && matches(&el)),
            }
        };
        Ok(optional(vm,h,result))
    })
}

fn mutate(cx: &mut JsContext, this: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let value = with_host(cx,|vm,h| {
        let parent = h.node(vm,this,HostClass::Node)?;
        if op == "remove" { detach(h,parent); return Ok(JsValue::UNDEFINED); }
        if a.is_empty() || (op == "insert" && a.len() < 2) { return Err(vm.type_error("Missing node argument")); }
        let value = arg(a,0);
        if op == "contains" && value.is_nullish() { return Ok(JsValue::FALSE); }
        let child = h.node(vm,value,HostClass::Node)?;
        if op == "contains" { return Ok(JsValue::from_bool(h.page.dom.contains(parent,child))); }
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

/// Check the intended tree before a multi-step replace or split. The old
/// child, when supplied, leaves the document as part of this operation.
pub(crate) fn validate_insert(vm:&mut Vm,h:&WebHost,parent:NodeId,child:NodeId,reference:Option<NodeId>,old:Option<NodeId>)->JsResult<()> {
    let dom=&h.page.dom;
    let parent_node=dom.node(parent).unwrap();
    let invalid=|vm:&mut Vm| h.dom_exception(vm,"HierarchyRequestError","Invalid tree insertion");
    if h.attrs.nodes.contains_key(&parent) || h.attrs.nodes.contains_key(&child) {return Err(invalid(vm));}
    if !(parent_node.is_document() || parent_node.is_element() || parent_node.is_fragment() || parent_node.is_shadow_root()) {return Err(invalid(vm));}
    let mut at=Some(parent);
    while let Some(n)=at {
        if n==child{return Err(invalid(vm));}
        let node=dom.node(n).unwrap();
        at=node.parent.or(match node.data {
            NodeData::Fragment{host} =>host,NodeData::ShadowRoot{host,..}=>Some(host),_=>None,
        });
    }
    if reference.is_some_and(|r|dom.parent(r)!=Some(parent)) {return Err(h.dom_exception(vm,"NotFoundError","Reference is not a child of the parent"));}
    let inserted=dom.node(child).unwrap();
    if inserted.is_document() {return Err(invalid(vm));}
    let is_doctype=|n|matches!(dom.node(n).unwrap().data,NodeData::Doctype(_));
    if !parent_node.is_document() {return if is_doctype(child){Err(invalid(vm))}else{Ok(())};}
    let mut elements=0;
    let mut add=|c|{let v=dom.node(c).unwrap(); elements+=usize::from(v.is_element());!v.is_text()};
    if inserted.is_fragment() || inserted.is_shadow_root(){if !dom.children(child).all(&mut add){return Err(invalid(vm));}}
    else if !add(child){return Err(invalid(vm));}
    let mut before=true;
    for c in dom.children(parent) {
        if Some(c)==reference {before=false;}
        if Some(c)==old {continue;}
        if elements!=0 && (dom.element_data(c).is_some() || !before && is_doctype(c)) ||
            is_doctype(child) && (is_doctype(c) || before && dom.element_data(c).is_some()) {return Err(invalid(vm));}
    }
    if elements>1{return Err(invalid(vm));}
    Ok(())
}

/// Inserts `child` (a fragment's children when it is one) into `parent`
/// before `before`: depth checks, then the move with its custom element and
/// slot hooks, then scripts that became connected.
pub(crate) fn insert(vm: &mut Vm, h: &mut WebHost, parent: NodeId, child: NodeId, before: Option<NodeId>) -> JsResult<()> {
    if h.attrs.nodes.contains_key(&child) || h.attrs.nodes.contains_key(&parent){return Err(h.dom_exception(vm,"HierarchyRequestError","Cannot insert an attribute or its children"));}
    check_insert_depth(vm, &h.page.dom, parent, child, before)?;
    let is_shadow_frag = h.page.dom.node(child).is_some_and(|n| n.is_shadow_root());
    let moved = if h.page.dom.node(child).is_some_and(|n| n.is_fragment() || n.is_shadow_root()) {
        h.page.dom.children(child).collect::<Vec<_>>()
    } else { vec![child] };
    if (!h.ranges.is_empty() || !h.traversals.is_empty()) && moved.iter().any(|&n|h.page.dom.parent(n).is_some()) {
        validate_insert(vm,h,parent,child,before,None)?;
        for &n in moved.iter().rev() {
            crate::traversal::removing(h,n);
            crate::ranges::removing(h,n);
        }
    }
    let old_parents: Vec<(NodeId, Option<NodeId>)> = moved.iter().map(|&n| (n, h.page.dom.parent(n))).collect();
    for &(n, old_p) in &old_parents {
        if let Some(old_p) = old_p {
            crate::html_controls::sync_select_before_move(h, Some(old_p), n);
            crate::shadow_js::signal_slot_if_empty(h, old_p);
            h.media.open_popovers.remove(&n);
            if h.input.focus.is_some_and(|f| h.page.dom.contains(n, f)) {
                if let Some(old) = h.input.focus.take() {
                    h.page.dom.set_pseudo_state(old, makepad_web_dom::PseudoState::FOCUS, false);
                    h.dirty.style = true;
                }
            }
            crate::observers_js::note_removal_for_transient(h, n, old_p);
            h.page.dom.attach_transient_observers(n, old_p);
        }
    }
    let queued = (h.custom_elements.reactions.len(), h.shadow.pending_slotchanges.len());
    removing(h,child);
    let insert_res = if is_shadow_frag {
        validate_insert(vm, h, parent, child, before, None).and_then(|()| {
            for &c in &moved {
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
        h.custom_elements.reactions.truncate(queued.0);
        h.shadow.pending_slotchanges.truncate(queued.1);
        return Err(err);
    }
    if let Some(&first)=moved.first(){crate::ranges::inserted(h,parent,first,moved.len());}
    crate::shadow_js::signal_slot_if_empty(h, parent);
    if h.is_in_active_doc(parent) && h.page.dom.element_data(parent).is_some_and(|e| crate::scripts::is_script_el(e) && !e.parser_inserted && !e.already_started) {
        crate::scripts::script_connected(h, parent);
    }
    for (c, old_p) in old_parents {
        h.detached_roots.remove(&c);
        crate::html_controls::sync_select_after_change(h, old_p, parent, c);
        inserted(h,c);
        if h.is_in_active_doc(c) {
            let mut items = Vec::new();
            let mut stack = vec![c];
            while let Some(cur) = stack.pop() {
                if let Some(nonce) = h.page.dom.get_attr(cur, "nonce").filter(|v| !v.is_empty()).map(str::to_owned) {
                    h.attrs.element_nonces.insert(cur, nonce);
                    h.page.dom.set_attr(cur, "nonce", "");
                    h.attrs.sync_plain_set(cur, "nonce", "");
                }
                if let Some(e) = h.page.dom.element_data(cur) {
                    if e.is_html("iframe") || e.is_html("frame") { items.push((cur, true)); }
                    else if crate::scripts::is_script_el(e) && !e.parser_inserted && !e.already_started { items.push((cur, false)); }
                }
                let mut ch: Vec<NodeId> = h.page.dom.children(cur).collect();
                if let Some(sr) = h.page.dom.shadow_root(cur) { ch.push(sr); }
                for n in ch.into_iter().rev() { stack.push(n); }
            }
            for (n, is_iframe) in items {
                if is_iframe {
                    h.frames.discovered.insert(n);
                    h.frames.pending_setup.insert(n);
                    h.inline_scripts.push(n);
                    h.actions.push(crate::js_host::HostAction::FrameNavigate(n));
                } else {
                    crate::scripts::script_connected(h, n);
                }
            }
        }
    }
    crate::scripts::script_connected(h,parent);
    h.dirty.hints = true;
    Ok(())
}

/// WHATWG DOM §4.2.6 `ParentNode.prototype.moveBefore(node, child)`.
fn move_before(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.len() < 2 { return Err(cx.vm.type_error("moveBefore requires 2 arguments")); }
    with_host(cx, |vm, h| {
        let parent = h.node(vm, t, HostClass::Node)?;
        let node = h.node(vm, a[0], HostClass::Node)?;
        let child = if a[1].is_nullish() { None } else { Some(h.node(vm, a[1], HostClass::Node)?) };
        let dom = &h.page.dom;
        let invalid = |vm: &mut Vm| h.dom_exception(vm, "HierarchyRequestError", "Invalid moveBefore operation");
        if h.attrs.nodes.contains_key(&parent) || h.attrs.nodes.contains_key(&node) { return Err(invalid(vm)); }
        let p_node = dom.node(parent).ok_or_else(|| invalid(vm))?;
        if !(p_node.is_document() || p_node.is_element() || p_node.is_fragment() || p_node.is_shadow_root()) {
            return Err(invalid(vm));
        }
        let n_node = dom.node(node).ok_or_else(|| invalid(vm))?;
        if !(n_node.is_element() || matches!(n_node.data, NodeData::Text(_) | NodeData::Comment(_))) {
            return Err(invalid(vm));
        }
        if dom.composed_root(parent) != dom.composed_root(node) {
            return Err(invalid(vm));
        }
        if dom.is_shadow_including_ancestor(node, parent) {
            return Err(invalid(vm));
        }
        if child.is_some_and(|c| dom.parent(c) != Some(parent)) {
            return Err(h.dom_exception(vm, "NotFoundError", "Reference child is not a child of parent"));
        }
        let old_self = (dom.parent(node) == Some(parent)).then_some(node);
        validate_insert(vm, h, parent, node, child, old_self)?;
        check_insert_depth(vm, &h.page.dom, parent, node, child)?;
        let old_parent = h.page.dom.parent(node);
        crate::html_controls::sync_select_before_move(h, old_parent, node);
        if !h.ranges.is_empty() || !h.traversals.is_empty() {
            crate::traversal::removing(h, node);
            crate::ranges::removing(h, node);
        }
        crate::shadow_js::signal_for(h, node);
        crate::shadow_js::signal_slots_in(h, node);
        if let Some(op) = old_parent {
            crate::shadow_js::signal_slot_if_empty(h, op);
            h.page.dom.attach_transient_observers(node, op);
            h.transient_mutations_pending = true;
        }
        if let Err(err) = h.page.dom.move_before(parent, node, child) {
            return Err(h.dom_exception(vm, &err.to_string(), "Invalid moveBefore operation"));
        }
        crate::shadow_js::signal_slot_if_empty(h, parent);
        crate::ranges::inserted(h, parent, node, 1);
        crate::html_controls::sync_select_after_change(h, old_parent, parent, node);
        crate::custom_elements_js::moved(h, node);
        h.dirty.hints = true;
        h.dirty.style = true;
        h.dirty.layout = true;
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, JsValue::UNDEFINED)
}

/// True when two nodes are equal as `Node.isEqualNode` compares them.
fn equal_nodes(h: &WebHost, a: NodeId, b: NodeId) -> bool {
    let dom = &h.page.dom;
    let mut stack = vec![(a,b)];
    while let Some((a,b)) = stack.pop() {
        let (Some(x),Some(y)) = (dom.node(a),dom.node(b)) else { return false };
        if h.attrs.nodes.get(&a).map(|v|(&v.name,h.attr_value(v))) != h.attrs.nodes.get(&b).map(|v|(&v.name,h.attr_value(v))){return false;}
        if h.documents.cdata.contains(&a) != h.documents.cdata.contains(&b) || h.documents.instructions.get(&a) != h.documents.instructions.get(&b) { return false; }
        let same = match (&x.data,&y.data) {
            (NodeData::Element(p),NodeData::Element(q)) => {
                let aa = h.attrs.snapshot(dom, a);
                let bb = h.attrs.snapshot(dom, b);
                h.element_namespace(a,p.ns) == h.element_namespace(b,q.ns) && p.tag == q.tag
                    && aa.len() == bb.len()
                    && aa.iter().all(|(ns, _, loc, _, val)| bb.iter().any(|(ns2, _, loc2, _, val2)| ns == ns2 && loc == loc2 && val == val2))
            }
            (NodeData::Text(p),NodeData::Text(q)) | (NodeData::Comment(p),NodeData::Comment(q)) => p == q,
            (NodeData::Doctype(p),NodeData::Doctype(q)) => p.name == q.name && p.public_id == q.public_id && p.system_id == q.system_id,
            (NodeData::Document {..},NodeData::Document {..}) | (NodeData::Fragment {..},NodeData::Fragment {..})
                | (NodeData::ShadowRoot {..},NodeData::ShadowRoot {..}) => true,
            _ => false,
        };
        let (ca,cb): (Vec<_>,Vec<_>) = (dom.children(a).collect(),dom.children(b).collect());
        if !same || ca.len() != cb.len() { return false; }
        stack.extend(ca.into_iter().zip(cb));
    }
    true
}

fn node_op(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let first_arg = arg(a,0);
    let flag = match op {
        "cloneNode" => cx.vm.truthy(first_arg),
        "importNode" => cx.vm.truthy(arg(a,1)),
        "getRootNode" if first_arg.is_object() => { let v = cx.get_named(first_arg,"composed")?; cx.vm.truthy(v) }
        _ => false,
    };
    let value = with_host(cx,|vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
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
            "isEqualNode" => return Ok(JsValue::from_bool(other.is_some_and(|o| equal_nodes(h,n,o)))),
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
                    if owner != n { crate::custom_elements_js::adopting(h,source); }
                    source
                } else {
                    if h.page.dom.node_count().saturating_add(1024) > h.config.max_dom_nodes {
                        h.reap_detached_dom_force();
                    }
                    let copy = h.page.dom.clone_node(source,flag,h.config.max_dom_nodes)
                        .map_err(|_| vm.range_error("DOM node limit exceeded"))?;
                    h.copy_node_info(source,copy);
                    let owner = if op == "importNode" { n } else { h.owner_document(source) };
                    h.set_owner(copy,owner);
                    h.detached_roots.insert(copy);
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
    if a.len()<2 {return Err(cx.vm.type_error("Missing namespace or name"));}
    maybe_reap_dom(cx, 3)?;
    let ns = if a[0].is_nullish() {String::new()} else {cx.to_string(a[0])?.to_string()};
    let name = cx.to_string(a[1])?;
    let doc=with_host(cx,|vm,h|h.document_receiver(vm,t))?;
    if ns=="http://www.w3.org/1999/xhtml" && !name.contains(':') && with_host(cx,|_,h|Ok(doc==h.page.doc))? {
        if let Some(el)=crate::custom_elements_js::create_defined(cx,&name)?{return Ok(el);}
    }
    with_host(cx,|vm,h|{
        let n=crate::documents::element_ns(vm,h,&ns,&name)?;
        h.set_owner(n,doc);
        h.detached_roots.insert(n);
        Ok(h.wrap_node(vm,n))
    })
}
