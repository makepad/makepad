#![forbid(unsafe_code)]
//! Element attributes, form values, geometry and the two live attribute wrappers.
use crate::dom_adapter::is_checked;
use crate::js_host::{accessor,arg,field,method,node_parts,host_parts, with_host,HostClass,WebHost,WrapperKind};
use crate::tree_build::{control_value,is_range,range_params,layout_id};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom,JsContext,JsValue,ObjId,PropFlags};
use crate::js_host::own;
use crate::custom_elements_js::{mutated,set_attr as ce_attr};
use crate::paint_worklet_css::{parse_inline_style, spell, unspell};
use makepad_web_css::Display;
use makepad_web_dom::NodeId;
use makepad_web_layout::{LayoutNodeId, LineItem, PaintContent, PaintableTree};
use makepad_web_net::Url;
use makepad_web_types::Rect;

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let el = h.bootstrap_root_proto("Element");
    for (name,cb) in [
        ("getAttribute", get_attr as makepad_js::NativeCallback), ("setAttribute",set_attr),
        ("hasAttribute",has_attr), ("removeAttribute",remove_attr),
    ] { method(vm,el,name,if name == "setAttribute" {2} else {1},cb); }
    macro_rules! props {
        ($($key:literal),+) => { $(accessor(vm,el,$key,Some(|cx,t,_| property(cx,t,$key)),
            Some(|cx,t,a| assign(cx,t,$key,arg(a,0))));)+ };
    }
    props!("id","className","value","checked","disabled","type","href","rel","src","placeholder","hidden",
        "readOnly","selected","scrollTop","scrollLeft","min","max","step","valueAsNumber");
    macro_rules! getters {
        ($($key:literal),+) => { $(accessor(vm,el,$key,Some(|cx,t,_| property(cx,t,$key)),None);)+ };
    }
    accessor(vm,el,"classList",Some(|cx,t,_| property(cx,t,"classList")),
        Some(|cx,t,a| crate::html_interfaces::put_forwards(cx,t,"classList","value",arg(a,0))));
    accessor(vm,el,"part",Some(|cx,t,_| property(cx,t,"part")),
        Some(|cx,t,a| crate::html_interfaces::put_forwards(cx,t,"part","value",arg(a,0))));
    getters!("clientWidth","clientHeight","scrollWidth","scrollHeight","offsetWidth","offsetHeight");
    method(vm,el,"getBoundingClientRect",0,|cx,t,_| bounding_client_rect(cx,t));
    method(vm,el,"getClientRects",0,|cx,t,_| client_rects(cx,t));
    let script = h.bootstrap_root_proto("HTMLScriptElement");
    macro_rules! script_props { ($($key:literal),+) => { $(accessor(vm,script,$key,Some(|cx,t,_| property(cx,t,$key)),
        Some(|cx,t,a| assign(cx,t,$key,arg(a,0))));)+ }; }
    script_props!("async","noModule","defer","language","fetchPriority");
    for interface in ["HTMLImageElement", "HTMLLinkElement"] {
        accessor(vm,h.bootstrap_root_proto(interface),"fetchPriority",Some(|cx,t,_| property(cx,t,"fetchPriority")),Some(|cx,t,a| assign(cx,t,"fetchPriority",arg(a,0))));
    }
    accessor(vm,h.bootstrap_root_proto("HTMLElement"),"lang",Some(|cx,t,_| property(cx,t,"lang")),Some(|cx,t,a| assign(cx,t,"lang",arg(a,0))));
    // HTML §3.2.6.1: `title` reflects the content attribute.
    accessor(vm,h.bootstrap_root_proto("HTMLElement"),"title",Some(|cx,t,_| property(cx,t,"title")),Some(|cx,t,a| assign(cx,t,"title",arg(a,0))));
    accessor(vm,h.bootstrap_root_proto("HTMLObjectElement"),"data",Some(|cx,t,_| property(cx,t,"data")),Some(|cx,t,a| assign(cx,t,"data",arg(a,0))));
    install_inline_style(vm, h);
    let list = h.bootstrap_root_proto("DOMRectList");
    accessor(vm, list, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        Ok(JsValue::number(h.receiver_id(vm, t, HostClass::DomRectList)? as f64))
    })), None);
    method(vm,list,"item",1,|cx,t,a| {
        if a.is_empty() { return Err(cx.vm.type_error("Expected an index")); }
        let i = cx.to_uint32(a[0])?;
        let length = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::DomRectList))?;
        if u64::from(i) < length { cx.get_index(t, i as usize) } else { Ok(JsValue::NULL) }
    });
    vm.define_value(list, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
    method(vm,el,"focus",0,|cx,t,a| crate::focus_js::focus_element(cx,t,a,true));
    method(vm,el,"blur",0,|cx,t,a| crate::focus_js::focus_element(cx,t,a,false));
    method(vm,el,"setPointerCapture",1,|cx,t,a| capture(cx,t,a,"set"));
    method(vm,el,"releasePointerCapture",1,|cx,t,a| capture(cx,t,a,"release"));
    method(vm,el,"hasPointerCapture",1,|cx,t,a| capture(cx,t,a,"has"));
    accessor(vm,h.bootstrap_root_proto("Document"),"activeElement",Some(|cx,t,_| with_host(cx,|vm,h|{
        let doc = h.document_receiver(vm, t)?;
        let active = h.focus_in_document(doc).map(|f| h.page.dom.retarget(f,doc)).or_else(|| h.page.dom.descendants(doc)
            .find(|&n| h.page.dom.element_data(n).is_some_and(|e| e.is_html("body"))));
        Ok(active.map_or(JsValue::NULL,|n| h.wrap_node(vm,n)))
    })),None);
    macro_rules! dataset_on {
        ($($interface:literal),+) => { $(
            accessor(vm,h.bootstrap_root_proto($interface),"dataset",Some(|cx,t,_| dataset(cx,t,$interface)),None);
        )+ };
    }
    dataset_on!("HTMLElement","SVGElement","MathMLElement");
    let style = h.bootstrap_root_proto("CSSStyleDeclaration");
    method(vm,style,"setProperty",2,|cx,t,a| style_method(cx,t,a,"set"));
    method(vm,style,"getPropertyValue",1,|cx,t,a| style_method(cx,t,a,"get"));
    method(vm,style,"getPropertyPriority",1,|cx,t,a| style_method(cx,t,a,"priority"));
    method(vm,style,"removeProperty",1,|cx,t,a| style_method(cx,t,a,"remove"));
    accessor(vm,style,"cssText",Some(|cx,t,_| css_text(cx,t,None)),Some(|cx,t,a| css_text(cx,t,Some(arg(a,0)))));
    // The camelCase property accessors come from `cssom_js::install`.
}

/// `ElementCSSInlineStyle`, a mixin of the three element namespaces that have one.
pub(crate) fn install_inline_style(vm: &mut Vm, h: &WebHost) {
    for name in ["HTMLElement","SVGElement","MathMLElement"] {
        accessor(vm,h.bootstrap_root_proto(name),"style",Some(|cx,t,_| property(cx,t,"style")),
            Some(|cx,t,a| crate::html_interfaces::put_forwards(cx,t,"style","cssText",arg(a,0))));
    }
}

pub(crate) fn changed(h: &mut WebHost, n: NodeId, key: &str) {
    canvas_attr_changed(h,n,key);
    // The content language inherits: `:lang()` and locale-tailored text restyle the subtree.
    h.dirty.style |= matches!(key,"lang"|"xml:lang");
    crate::frames::attr_changed(h, n, key);
    crate::html_media::attr_changed(h, n, key);
    crate::value_range::attr_changed(h, n, key);
    crate::media_js::picture_attr_changed(h, n, key);
    if key == "open" { close_named_details(h, n); }
    if let Some(kind) = key.strip_prefix("on") {
        let active_doc = h.is_active_doc(h.owner_document(n));
        let owner = h.owner_document(n);
        let frame = h.frames.frame_of_doc(owner);
        h.events.sync_attribute_for(&mut h.page.dom, n, kind, active_doc, frame);
    }
}
/// Opening a named `details` closes the others of its name in the same tree (HTML
/// "exclusive accordion").
fn close_named_details(h: &mut WebHost, n: NodeId) {
    let dom = &h.page.dom;
    if !dom.is_element(n, makepad_web_dom::Namespace::Html, "details") || !dom.has_attr(n, "open") { return; }
    let Some(name) = dom.get_attr(n, "name").filter(|name| !name.is_empty()) else { return };
    let others: Vec<NodeId> = dom.descendants(dom.subtree_root(n)).filter(|&d| {
        d != n && dom.is_element(d, makepad_web_dom::Namespace::Html, "details")
            && dom.get_attr(d, "name") == Some(name) && dom.has_attr(d, "open")
    }).collect();
    for other in others { ce_attr(h, other, "open", None); }
}

impl WebHost {
    /// Focus in a descendant document appears as its containing frame.
    pub(crate) fn focus_in_document(&self, doc: NodeId) -> Option<NodeId> {
        let mut node = self.input.focus.or_else(|| self.frames.frame_of_doc(self.input.key_doc?))?;
        loop {
            let owner = self.owner_document(node);
            if owner == doc { return Some(node); }
            if self.frames.popups.contains_key(&node) { return None; }
            node = self.frames.frame_of_doc(owner)?;
        }
    }
}

fn element_parts<'a>(cx: &'a mut JsContext, t: JsValue) -> JsResult<(&'a mut Vm, &'a mut WebHost, NodeId)> {
    let (vm, h, n) = node_parts(cx, t)?;
    if h.page.dom.element_data(n).is_none() { return Err(vm.type_error("Expected Element")); }
    Ok((vm, h, n))
}

pub(crate) fn element_receiver(cx: &mut JsContext, t: JsValue) -> JsResult<NodeId> {
    Ok(element_parts(cx, t)?.2)
}

fn read_attr<'a>(cx: &'a mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<(&'a mut Vm, Option<&'a str>)> {
    let n = element_receiver(cx, t)?;
    crate::dom_bindings::require_args(cx, a, 1)?;
    if let Some(id) = a[0].as_str_id() {
        let (vm, h) = host_parts(cx)?;
        let value = h.get_attr_qualified(n, vm.heap.str(id));
        return Ok((vm, value));
    }
    let key = cx.to_string(a[0])?;
    let (vm, h) = host_parts(cx)?;
    Ok((vm, h.get_attr_qualified(n, &key)))
}
fn get_attr(cx: &mut JsContext,t: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    let (vm, value) = read_attr(cx, t, a)?;
    Ok(value.map_or(JsValue::NULL, |s| vm.new_string(s)))
}
fn has_attr(cx: &mut JsContext,t: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(read_attr(cx, t, a)?.1.is_some()))
}
fn set_attr(cx: &mut JsContext,t: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    let n = element_receiver(cx, t)?;
    crate::dom_bindings::require_args(cx, a, 2)?;
    let key = cx.to_string(a[0])?.to_string();
    let value = crate::trusted_types_js::verify_script_src(cx, t, &key, a[1])?;
    let value = cx.to_string(value)?.to_string();
    let (vm, h) = host_parts(cx)?;
    h.set_attr_qualified(vm, n, &key, &value)?;
    mutated(cx,JsValue::UNDEFINED)
}
fn remove_attr(cx: &mut JsContext,t: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    let n = element_receiver(cx, t)?;
    crate::dom_bindings::require_args(cx, a, 1)?;
    let key = cx.to_string(a[0])?.to_string();
    let (_, h) = host_parts(cx)?;
    h.remove_attr_qualified(n, &key);
    mutated(cx,JsValue::UNDEFINED)
}
fn attr_to_camel(attr: &str) -> Option<String> {
    if attr.bytes().any(|b| b.is_ascii_uppercase()) { return None; }
    let mut chars = attr.strip_prefix("data-")?.chars().peekable();
    let mut name = String::new();
    while let Some(c) = chars.next() {
        if c == '-' && chars.peek().is_some_and(char::is_ascii_lowercase) {
            name.push(chars.next().unwrap().to_ascii_uppercase());
        } else { name.push(c); }
    }
    Some(name)
}

fn camel_to_attr(key: &str) -> Option<String> {
    if key.as_bytes().windows(2).any(|p| p[0] == b'-' && p[1].is_ascii_lowercase()) { return None; }
    let mut attr = String::from("data-");
    for c in key.chars() {
        if c.is_ascii_uppercase() { attr.push('-'); }
        attr.push(c.to_ascii_lowercase());
    }
    Some(attr)
}

pub(crate) fn build_dataset_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.alloc_ordinary(None);
    // Keep the original descriptor operations for ordinary symbol properties.
    let reflect = own(vm,vm.global,"Reflect").as_obj().unwrap();
    for (name,slot) in [("defineProperty","defineSymbol"),("getOwnPropertyDescriptor","symbolDescriptor")] {
        let f = own(vm,reflect,name);
        field(vm,handler,slot,f);
    }
    method(vm,handler,"get",3,|cx,_,a| {
        let key = cx.to_property_key(a[1])?;
        if let Some(value) = dataset_value(cx,a)? { return Ok(value); }
        cx.get_prop(a[0].as_obj().unwrap(),key,a[2])
    });
    method(vm,handler,"set",4,|cx,_,a| {
        if a[1].is_symbol() {
            let key = cx.to_property_key(a[1])?;
            return cx.set_prop(a[0].as_obj().unwrap(),key,a[2],a[3]).map(JsValue::from_bool);
        }
        let attr = dataset_name(cx,a[1])?;
        write_dataset(cx,a[0],&attr,a[2])
    });
    method(vm,handler,"has",2,|cx,_,a| {
        if dataset_value(cx,a)?.is_some() { return Ok(JsValue::TRUE); }
        let key = cx.to_property_key(a[1])?;
        cx.mop_has(a[0].as_obj().unwrap(),key).map(JsValue::from_bool)
    });
    method(vm,handler,"deleteProperty",2,|cx,_,a| {
        if a[1].is_symbol() {
            let key = cx.to_property_key(a[1])?;
            return cx.mop_delete(a[0].as_obj().unwrap(),key).map(JsValue::from_bool);
        }
        let Some(attr) = camel_to_attr(&cx.to_string(a[1])?) else { return Ok(JsValue::TRUE) };
        let removed = with_host(cx,|vm,h| {
            let n = h.node(vm,a[0],HostClass::DomStringMap)?;
            let found = h.page.dom.has_attr(n,&attr);
            if found { ce_attr(h,n,&attr,None); changed(h,n,&attr); }
            Ok(found)
        })?;
        if removed { mutated(cx,JsValue::TRUE)?; }
        Ok(JsValue::TRUE)
    });
    method(vm,handler,"ownKeys",1,|cx,_,a| with_host(cx,|vm,h| {
        let n = h.node(vm,a[0],HostClass::DomStringMap)?;
        let mut keys: Vec<_> = h.page.dom.element_data(n).into_iter().flat_map(|el| &el.attrs)
            .filter_map(|attr| attr_to_camel(&attr.name)).map(|k| vm.new_string(&k)).collect();
        for atom in vm.own_keys(a[0].as_obj().unwrap()) {
            if vm.atoms.is_symbol(atom) { keys.push(vm.atom_to_value(atom)); }
        }
        Ok(JsValue::from_obj(vm.new_array(keys)))
    }));
    method(vm,handler,"getOwnPropertyDescriptor",2,|cx,t,a| {
        if a[1].is_symbol() {
            let f = own(cx.vm,t.as_obj().unwrap(),"symbolDescriptor");
            return cx.call(f,t,a);
        }
        let Some(value) = dataset_value(cx,a)? else { return Ok(JsValue::UNDEFINED) };
        let desc = cx.vm.new_object();
        field(cx.vm,desc,"value",value);
        for k in ["configurable","enumerable","writable"] { field(cx.vm,desc,k,JsValue::TRUE); }
        Ok(JsValue::from_obj(desc))
    });
    method(vm,handler,"preventExtensions",1,|_,_,_| Ok(JsValue::FALSE));
    method(vm,handler,"defineProperty",3,|cx,t,a| {
        if a[1].is_symbol() {
            let f = own(cx.vm,t.as_obj().unwrap(),"defineSymbol");
            return cx.call(f,t,a);
        }
        let attr = dataset_name(cx,a[1])?;
        let desc = a[2].as_obj().unwrap();
        for k in ["get","set"] {
            let atom = cx.vm.atoms.intern(k);
            if cx.vm.get_own(desc,atom).is_some() { return Ok(JsValue::FALSE); }
        }
        // The named setter takes a data descriptor; its attribute flags are ignored.
        if cx.vm.get_own(desc,makepad_js::Atom::VALUE).is_none() && with_host(cx,|vm,h| {
            let n = h.node(vm,a[0],HostClass::DomStringMap)?;
            Ok(h.page.dom.has_attr(n,&attr))
        })? {
            return Ok(JsValue::TRUE);
        }
        let v = own(cx.vm,desc,"value");
        write_dataset(cx,a[0],&attr,v)
    });
    handler
}

fn dataset_value(cx: &mut JsContext, a: &[JsValue]) -> JsResult<Option<JsValue>> {
    if a[1].is_symbol() { return Ok(None); }
    let Some(attr) = camel_to_attr(&cx.to_string(a[1])?) else { return Ok(None) };
    let (vm, h) = host_parts(cx)?;
    let n = h.node(vm,a[0],HostClass::DomStringMap)?;
    Ok(h.page.dom.get_attr(n,&attr).map(|s| vm.new_string(s)))
}

fn dataset_name(cx: &mut JsContext, key: JsValue) -> JsResult<String> {
    if let Some(attr) = camel_to_attr(&cx.to_string(key)?) { return Ok(attr); }
    with_host(cx,|vm,h| Err(h.dom_exception(vm,"SyntaxError","Invalid DOMStringMap property name")))
}

fn write_dataset(cx: &mut JsContext,target: JsValue,attr: &str,value: JsValue) -> JsResult<JsValue> {
    let value = cx.to_string(value)?;
    with_host(cx,|vm,h| {
        let n = h.node(vm,target,HostClass::DomStringMap)?;
        if !crate::attributes::valid_attr_name(attr) {
            return Err(h.dom_exception(vm,"InvalidCharacterError","Invalid attribute name"));
        }
        ce_attr(h,n,attr,Some(&value));
        changed(h,n,attr);
        Ok(())
    })?;
    mutated(cx,JsValue::TRUE)
}

fn dataset(cx: &mut JsContext,t: JsValue,interface: &str) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    if !crate::html_interfaces::implements(h,n,interface) { return Err(vm.type_error("Illegal invocation")); }
    if let Some(obj) = h.wrapper(n, WrapperKind::Dataset) { return Ok(JsValue::from_obj(obj)); }
    let target = h.alloc(vm,HostClass::DomStringMap,u64::from(n.0.get()),vec![]);
    let proxy = vm.alloc_platform_proxy(target.as_obj().unwrap(), h.realm_intrinsics(vm).dataset_handler);
    h.cache_wrapper(n, WrapperKind::Dataset, proxy);
    Ok(JsValue::from_obj(proxy))
}

fn capture(cx: &mut JsContext,t: JsValue,args: &[JsValue],op: &str) -> JsResult<JsValue> {
    let id = cx.to_integer(arg(args,0))?;
    let (vm, h, n) = node_parts(cx, t)?;
    if op == "has" { return Ok(JsValue::from_bool(id == 1. && h.input.capture == Some(n))); }
    if id != 1. { return Err(h.dom_exception(vm,"NotFoundError","Unknown pointer")); }
    if op == "set" {
        if !h.is_in_active_doc(n) { return Err(h.dom_exception(vm,"InvalidStateError","Detached target")); }
        if h.input.buttons != 0 { h.input.capture = Some(n); }
    } else if h.input.capture == Some(n) { h.input.capture = None; }
    Ok(JsValue::UNDEFINED)
}

fn attr_key(k: &str) -> &str { match k { "noModule"=>"nomodule","className"=>"class","htmlFor"=>"for","readOnly"=>"readonly","fetchPriority"=>"fetchpriority", _=>k } }

pub(crate) fn each_client_rect(tree: &PaintableTree, dom: &makepad_web_dom::Dom, n: NodeId, mut visit: impl FnMut(Rect)) {
    each_box_fragment(tree, dom, n, |i, line_rect| match line_rect {
        Some(r) => visit(crate::observers_js::mapped_rect(tree, i, r)),
        None => match tree.nodes[i].id.filter(|&id| tree.index_of(id) == Some(i)) {
            Some(id) => if let Some(r) = tree.bounding_client_rect(id) { visit(r) },
            // A continuation of the box in a later fragmentainer.
            None => visit(crate::observers_js::mapped_rect(tree, i, tree.nodes[i].border_box)),
        },
    });
}

/// For a fragmented box at paint node `i`, the nearest unfragmented block above it, under
/// which all its fragments lie. A box is fragmented when the nearest block at or above it is:
/// an inline box has a copy in each fragment of its block. O(depth).
fn fragmentation_root(tree: &PaintableTree, i: usize) -> Option<usize> {
    let mut blocks = std::iter::successors(Some(i), |&p| tree.nodes[p].parent)
        .filter(|&p| tree.nodes[p].content != PaintContent::Inline);
    if !blocks.next().is_some_and(|b| tree.nodes[b].fragment_count > 1) { return None; }
    blocks.find(|&b| tree.nodes[b].fragment_count <= 1)
}

/// The paint node `i` and the continuations of its box in later fragmentainers, which
/// carry its id, in tree order: the order of the fragments in the flow.
pub(crate) fn each_continuation(tree: &PaintableTree, i: usize, mut visit: impl FnMut(usize)) {
    let id = tree.nodes[i].id;
    let Some(root) = id.and(fragmentation_root(tree, i)) else { return visit(i) };
    let mut stack = vec![root];
    while let Some(j) = stack.pop() {
        if tree.nodes[j].id == id { visit(j) }
        stack.extend(tree.nodes[j].children.iter().rev());
    }
}

/// The boxes an element generates, by the paint node whose transforms and scrolling place
/// each: its own box and its continuations (`None`), or for an inline box its fragments'
/// border rects on the lines (`Some`, in document coordinates) and the block boxes that
/// split it (`None`).
pub(crate) fn each_box_fragment(tree: &PaintableTree, dom: &makepad_web_dom::Dom, n: NodeId, mut visit: impl FnMut(usize, Option<Rect>)) {
    let id = layout_id(n);
    if tree.index_of(id).is_none() {
        if let Some((block, rect)) = line_break_rect(tree, dom, n) { visit(block, Some(rect)); }
        return;
    }
    each_fragment_of(tree, id, |block| dom.ancestors(block).any(|a| a == n), visit);
}

/// [`each_box_fragment`] of the box `id`, an element's or a pseudo-element's; `holds` tells which
/// elements are in it.
pub(crate) fn each_fragment_of(tree: &PaintableTree, id: LayoutNodeId, holds: impl Fn(NodeId) -> bool, mut visit: impl FnMut(usize, Option<Rect>)) {
    let Some(i) = tree.index_of(id) else { return };
    if tree.nodes[i].content != PaintContent::Inline {
        each_continuation(tree, i, |j| visit(j, None));
        return;
    }
    let collect = |b: usize, visit: &mut dyn FnMut(usize, Option<Rect>)| {
        for line in &tree.nodes[b].lines {
            for item in &line.items {
                if let LineItem::InlineBox { node, rect } = item {
                    if tree.nodes[*node].id == Some(id) {
                        visit(*node, Some(*rect));
                    }
                }
            }
        }
    };
    // The inline has a copy in each block fragment its lines continue in. A block child
    // splits an inline into runs in sibling anonymous blocks: their parent holds them all.
    let mut holders: Vec<(usize, bool)> = Vec::new();
    each_continuation(tree, i, |j| {
        let Some(block) = tree.nodes[j].parent else { return };
        let holder = tree.nodes[block].parent.filter(|_| tree.nodes[block].id.is_none())
            .map_or((block, false), |parent| (parent, true));
        if !holders.contains(&holder) { holders.push(holder) }
    });
    for (holder, split) in holders {
        if !split {
            collect(holder, &mut visit);
            continue;
        }
        for &sibling in &tree.nodes[holder].children {
            let Some(sid) = tree.nodes[sibling].id else {
                collect(sibling, &mut visit);
                continue;
            };
            if let Some(sn) = u32::try_from(sid.0).ok().and_then(std::num::NonZeroU32::new).map(NodeId) {
                if holds(sn) { visit(sibling, None); }
            }
        }
    }
}

/// A `<br>` has no paint node: its box is the zero-advance end of the line it breaks, in the
/// block that holds it. Text and atomic boxes ahead of it place the line, and each further
/// `<br>` since them is one line more.
pub(crate) fn line_break_rect(tree: &PaintableTree, dom: &makepad_web_dom::Dom, br: NodeId) -> Option<(usize, Rect)> {
    if !dom.element_data(br)?.is_html("br") { return None; }
    let (holder, block) = dom.ancestors(br).find_map(|a| {
        let i = tree.index_of(layout_id(a))?;
        (tree.nodes[i].content != PaintContent::Inline).then_some((a, i))
    })?;
    // Inline runs separated by block children live in anonymous blocks.
    // The run containing the break follows the last preceding block sibling.
    let mut block = block;
    let mut start = None;
    if tree.nodes[block].lines.is_empty() {
        let mut run = None;
        for &i in &tree.nodes[block].children {
            let child = &tree.nodes[i];
            if let Some(id) = child.id {
                if id.0 >= crate::tree_build::PSEUDO_ID_BASE { continue; }
                let Some(n) = std::num::NonZeroU32::new(id.0).map(NodeId) else { continue };
                if dom.compare_document_position(br, n) & makepad_web_dom::DOCUMENT_POSITION_FOLLOWING != 0 { break; }
                if !child.style.is_out_of_flow() {
                    start = Some(n);
                    run = None;
                }
            } else if !child.lines.is_empty() { run = Some(i); }
        }
        block = run?;
    }
    let lines = &tree.nodes[block].lines;
    let (mut last, mut breaks) = (None, 0);
    for d in dom.descendants(holder).take_while(|&d| d != br) {
        if let Some(previous) = start {
            if previous == d { start = None; }
            continue;
        }
        if dom.element_data(d).is_some_and(|e| e.is_html("br")) {
            breaks += 1;
            continue;
        }
        let id = layout_id(d);
        for (l, line) in lines.iter().enumerate() {
            for item in &line.items {
                let rect = match item {
                    LineItem::Text(t) if t.node == Some(id) => t.rect,
                    LineItem::Atomic { node } if tree.nodes[*node].id == Some(id) => tree.nodes[*node].border_box,
                    _ => continue,
                };
                (last, breaks) = (Some((l, rect)), 0);
            }
        }
    }
    let index = (last.map_or(0, |(l, _)| l) + breaks).min(lines.len().checked_sub(1)?);
    let line = lines[index].rect;
    let before = last.filter(|&(l, _)| l == index).map(|(_, r)| r);
    let ws = tree.nodes[block].style.inherited.writing_space();
    let reversed = ws.mode.is_inline_reversed(ws.dir);
    let r = before.unwrap_or(line);
    // The inline-end of what precedes on the line, else the line's own inline-start.
    let at_far_edge = before.is_some() != reversed;
    Some((block, if ws.inline_is_y() {
        Rect::new(r.x, if at_far_edge { r.bottom() } else { r.y }, r.width, 0.)
    } else {
        Rect::new(if at_far_edge { r.right() } else { r.x }, r.y, 0., r.height)
    }))
}

/// The element's own document's boxes, laid out: a frame's boxes are in its frame's tree,
/// in that frame's viewport coordinates. `svg` takes the one of an element inside an `<svg>`.
fn layout_rects<R>(cx: &mut JsContext, t: JsValue, svg: impl FnOnce(Rect) -> R, f: impl FnOnce(&PaintableTree, &makepad_web_dom::Dom, NodeId) -> R) -> JsResult<R> {
    let (_, h, n) = element_parts(cx, t)?;
    h.ensure_layout_for_js();
    if let Some(r) = crate::svg_geometry::client_rect(h, n) { return Ok(svg(r)); }
    Ok(f(h.holder_tree(n).unwrap_or(&h.paint_tree), &h.page.dom, n))
}

/// `getBoundingClientRect()` (CSSOM View §6.1): a `DOMRect` around the element's boxes.
fn bounding_client_rect(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let (_, h, n) = node_parts(cx, t)?;
    if h.page.dom.element_data(n).is_some_and(|e| e.ns == makepad_web_dom::Namespace::Html) && h.lays_out_no_box(n) {
        return crate::cssom_extra::geometry::dom_rect(cx, Rect::default());
    }
    let r = layout_rects(cx, t, |r| r, client_bounds)?;
    crate::cssom_extra::geometry::dom_rect(cx, r)
}

/// The box of an inline element, which has no client area. An inline replaced box (`<img>`,
/// `<svg>`) has one, like any box.
pub(crate) fn is_inline_box(node: &makepad_web_layout::PaintNode) -> bool {
    node.style.box_style.display == Display::Inline
        && matches!(node.content, makepad_web_layout::PaintContent::Box | makepad_web_layout::PaintContent::Inline)
}

/// The box `clientLeft`/`Top`/`Width`/`Height` describe: the padding box, but a table
/// answers with its wrapper, and a text `<input>`, which clips its text at the content box
/// in the inline axis, leaves its inline padding out (csswg-drafts#13502).
pub(crate) fn client_box(node: &makepad_web_layout::PaintNode, dom: &makepad_web_dom::Dom, n: NodeId) -> Rect {
    if matches!(node.style.box_style.display, Display::Table | Display::InlineTable) {
        return node.border_box;
    }
    let mut r = node.padding_box;
    let text_input = dom.element_data(n).is_some_and(|e| e.is_html("input") && matches!(
        crate::form_build::input_type(e).as_str(), "text" | "search" | "tel" | "url" | "email" | "password" | "number"));
    if text_input {
        let c = node.content_box;
        if node.style.inherited.writing_space().inline_is_y() {
            (r.y, r.height) = (c.y, c.height);
        } else {
            (r.x, r.width) = (c.x, c.width);
        }
    }
    r
}

/// `getClientRects()` (CSSOM View §6.1): a `DOMRectList` of a `DOMRect` per box.
fn client_rects(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let rects = layout_rects(cx, t, |r| vec![r], |tree, dom, n| {
        let mut rects = Vec::new();
        each_client_rect(tree, dom, n, |r| rects.push(r));
        rects
    })?;
    let list = with_host(cx, |vm, h| Ok(h.alloc(vm, HostClass::DomRectList, rects.len() as u64, Vec::new())))?;
    for (i, r) in rects.into_iter().enumerate() {
        cx.vm.tick()?;
        let rect = crate::cssom_extra::geometry::dom_rect(cx, r)?;
        let key = cx.vm.atoms.intern(&i.to_string());
        cx.vm.define_value(list.as_obj().unwrap(), key, rect, PropFlags(PropFlags::ENUMERABLE));
    }
    Ok(list)
}

pub(crate) fn client_bounds(tree: &PaintableTree, dom: &makepad_web_dom::Dom, n: NodeId) -> Rect {
    let mut first = None;
    let mut bounds: Option<Rect> = None;
    each_client_rect(tree, dom, n, |r| {
        first.get_or_insert(r);
        if r.width == 0. || r.height == 0. { return; }
        bounds = Some(bounds.map_or(r, |prev| join(prev, r)));
    });
    bounds.or(first).unwrap_or_default()
}

/// The axis-aligned bounds of `a` and `b`.
fn join(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

/// The box `offsetWidth`/`offsetHeight` measure (CSSOM View §7): the bounds of the border
/// boxes of all the fragments of the element's box `i`, transforms ignored.
fn offset_box(tree: &PaintableTree, dom: &makepad_web_dom::Dom, n: NodeId, i: usize) -> Rect {
    let own = tree.nodes[i].border_box;
    if fragmentation_root(tree, i).is_none() { return own; }
    let mut bounds: Option<Rect> = None;
    each_box_fragment(tree, dom, n, |j, line| {
        let r = line.unwrap_or(tree.nodes[j].border_box);
        bounds = Some(bounds.map_or(r, |prev| join(prev, r)));
    });
    bounds.unwrap_or(own)
}

/// CSSOM View §7: `clientWidth`/`clientHeight` on the root element (standards mode) or
/// `body` (quirks mode) returns the viewport size when the element has a non-inline layout box.
fn is_root_viewport_client(
    h: &WebHost,
    tree: &PaintableTree,
    n: NodeId,
    id: LayoutNodeId,
) -> bool {
    let dom = &h.page.dom;
    let doc = h.owner_document(n);
    let Some(root) = dom.children(doc).find(|&c| dom.element_data(c).is_some()) else { return false };
    let target = if dom.quirks_mode(doc) == makepad_web_dom::QuirksMode::Quirks {
        dom.children(root).find(|&c| dom.is_element(c, makepad_web_dom::Namespace::Html, "body"))
    } else {
        Some(root)
    };
    target == Some(n)
        && tree.index_of(id).is_some_and(|i| tree.nodes[i].style.box_style.display != makepad_web_css::Display::Inline)
}

/// An absent URL attribute reflects as an empty string. A present empty
/// attribute resolves against the owning document's base just like other URLs.
pub(crate) fn reflected_url(h: &WebHost, n: NodeId, attr: &str) -> String {
    let Some(raw) = h.page.dom.get_attr(n, attr) else { return String::new() };
    let doc = h.owner_document(n);
    let Ok(mut url) = Url::parse_with_base(raw, &h.document_base(doc)) else { return raw.to_owned() };
    crate::charset::encode_url_query(&mut url, raw, h.document_charset(doc));
    url.to_string()
}

fn property(cx: &mut JsContext,t: JsValue,k: &str) -> JsResult<JsValue> {
    let (vm, h, n) = element_parts(cx, t)?;
    let dom = &h.page.dom;
    Ok(match k {
        "classList" => crate::html_interfaces::wrap_token_list(vm, h, n, "class"),
        "part" => crate::html_interfaces::wrap_token_list(vm, h, n, "part"),
        "style" => h.wrap_style(vm,n),
        "valueAsNumber" => JsValue::number(dom.element_data(n).filter(|e| is_range(e))
            .map_or(f64::NAN,|el| range_params(el).value(el))),
        "value" => vm.new_string(&control_value(dom,n)),
        "checked" => JsValue::from_bool(dom.element_data(n).is_some_and(is_checked)),
        "selected" if dom.element_data(n).is_some_and(|e| e.is_html("option")) => {
            JsValue::from_bool(crate::html_controls::option_is_selected(h, n))
        }
        "async" => JsValue::from_bool(dom.has_attr(n,"async") || (dom.element_data(n).is_some_and(|e| !e.parser_inserted) && !h.page.non_force_async.contains(&n))),
        "noModule"|"defer"|"selected"|"readOnly"|"hidden"|"disabled" => JsValue::from_bool(dom.has_attr(n,attr_key(k))),
        "type" if dom.element_data(n).is_some_and(|e| e.is_html("input")) => {
            vm.new_string(&crate::form_build::input_type(dom.element_data(n).unwrap()))
        }
        "type" if dom.element_data(n).is_some_and(|e| e.is_html("button")) => vm.new_string(crate::form_build::button_type(dom.element_data(n).unwrap())),
        "fetchPriority" => {
            let v = dom.get_attr(n, "fetchpriority").map(|s| s.to_ascii_lowercase());
            let out = match v.as_deref() { Some("high") => "high", Some("low") => "low", _ => "auto" };
            vm.new_string(out)
        }
        "href"|"src"|"data" => vm.new_string(&reflected_url(h, n, k)),
        "clientWidth"|"clientHeight"|"scrollWidth"|"scrollHeight"|"scrollTop"|"scrollLeft"|"offsetWidth"|"offsetHeight" => {
            use crate::relayout_local::SizeQuery;
            // Only a conditional scrollbar on the requested axis needs
            // descendant geometry. Body overflow can propagate to a root
            // whose overflow is visible on both axes.
            if matches!(k, "clientWidth" | "clientHeight") && dom.parent(n) == Some(h.page.doc)
                && dom.quirks_mode(h.page.doc) != makepad_web_dom::QuirksMode::Quirks
                && h.frame_view.is_none() && dom.document_element(h.page.doc) == Some(n)
            {
                h.hold_anchors_for_restyle();
                h.prepare_style_only();
                if let Some(s) = h.styles.elements.get(&n).filter(|s| {
                    !matches!(s.box_style.display, Display::None | Display::Contents | Display::Inline)
                }) {
                    use makepad_web_css::Overflow;
                    let b = &s.box_style;
                    let width = k == "clientWidth";
                    let (x, y) = b.fixed_scrollbars(&s.inherited, b.overflow_x, b.overflow_y);
                    let (overflow, fixed) = if width { (b.overflow_y, y) } else { (b.overflow_x, x) };
                    if b.scrollbar_thickness(&s.inherited) == 0. || overflow != Overflow::Visible && (fixed || overflow != Overflow::Auto) {
                        let gutter = b.scrollbar_edges(&s.inherited, x, y);
                        let size = if width { h.viewport.width - gutter.horizontal() } else { h.viewport.height - gutter.vertical() };
                        return Ok(JsValue::number(size.max(0.).round() as f64));
                    }
                }
            }
            if !matches!(k, "scrollTop"|"scrollLeft") && h.lays_out_no_box(n) {
                return Ok(JsValue::number(0.));
            }
            let measured = match k {
                "scrollTop" | "scrollLeft" => {
                    h.ensure_layout_for_js();
                    None
                }
                "scrollWidth" | "scrollHeight" => h.ensure_box_size_for_js(n, SizeQuery::Scroll),
                "clientWidth" => h.ensure_box_size_for_js(n, SizeQuery::ClientWidth),
                _ => h.ensure_box_size_for_js(n, SizeQuery::Outer),
            };
            if let Some(at) = matches!(k, "scrollTop" | "scrollLeft").then(|| crate::value_range::field_scroll(h, n)).flatten() {
                return Ok(JsValue::number(f64::from(if k == "scrollTop" { at.y } else { at.x })));
            }
            let id = layout_id(n);
            // The tree of the element's own document: a frame's boxes are in its frame's tree,
            // in that frame's viewport coordinates.
            let tree = measured.as_deref().or_else(|| h.holder_tree(n)).unwrap_or(&h.paint_tree);
            if matches!(k, "scrollTop" | "scrollLeft") && crate::cssom_view_js::is_document_scroller(h, n) {
                let vp = tree.viewport_scroll;
                JsValue::number(if k == "scrollTop" { vp.y as f64 } else { vp.x as f64 })
            } else if matches!(k, "scrollWidth" | "scrollHeight") && crate::cssom_view_js::is_document_scroller(h, n)
                && h.page.dom.document_element(h.owner_document(n)) != Some(n) {
                // The body of a quirks mode document answers for the viewport.
                let (content, shown) = (tree.content_size, tree.viewport);
                let v = if k == "scrollWidth" { content.width.max(shown.width) } else { content.height.max(shown.height) };
                JsValue::number((v as f64).round())
            } else if matches!(k, "clientWidth" | "clientHeight") && is_root_viewport_client(h, tree, n, id) {
                let v = if k == "clientWidth" { tree.viewport.width } else { tree.viewport.height };
                JsValue::number((v as f64).round())
            } else {
                let v = tree.index_of(id).map(|i| {
                    let b = &tree.nodes[i];
                    let table = matches!(b.style.box_style.display, Display::Table | Display::InlineTable);
                    match k { "clientWidth"|"clientHeight" if is_inline_box(b) => 0.0,
                        "clientWidth"=>client_box(b, &h.page.dom, n).width,"clientHeight"=>client_box(b, &h.page.dom, n).height,
                        // A table's sizes are its wrapper's: borders and captions included.
                        "scrollWidth" if table => b.border_box.width,"scrollHeight" if table => b.border_box.height,
                        "scrollWidth"=>b.scroll_size().width-b.padding_box.width+client_box(b, &h.page.dom, n).width,
                        "scrollHeight"=>b.scroll_size().height-b.padding_box.height+client_box(b, &h.page.dom, n).height,
                        "scrollTop"=>b.scroll_offset.y,"scrollLeft"=>b.scroll_offset.x,
                        "offsetWidth"=>offset_box(tree, &h.page.dom, n, i).width,_=>offset_box(tree, &h.page.dom, n, i).height }
                }).unwrap_or(0.0);
                // The root stands for the viewport when it scrolls, which no zoom scales.
                let zoom = if crate::cssom_view_js::is_document_scroller(h, n) && k.starts_with("scroll") { 1.0 }
                    else { f64::from(crate::cssom_view_js::css_zoom(h, n)) };
                // CSSOM View: offset, client and scroll sizes are integers.
                JsValue::number(if matches!(k, "scrollTop" | "scrollLeft") { v as f64 / zoom } else { ((v as f64).round() / zoom).round() })
            }
        }
        _ => vm.new_string(dom.get_attr(n,attr_key(k)).unwrap_or("")),
    })
}
fn assign(cx: &mut JsContext,t: JsValue,k: &str,v: JsValue) -> JsResult<JsValue> {
    let n = element_receiver(cx, t)?;
    let v = crate::trusted_types_js::verify_script_src(cx, t, k, v)?;
    let truth = cx.vm.truthy(v);
    let mut number = 0.0;
    let value = match k {
        "noModule"|"async"|"defer"|"checked"|"selected"|"readOnly"|"hidden"|"disabled" => String::new(),
        "valueAsNumber" => {
            let value = cx.to_number(v)?;
            if !value.is_finite() { return Err(cx.vm.type_error("Expected a finite value")); }
            value.to_string()
        }
        "scrollTop"|"scrollLeft" => {
            number = cx.to_number(v)? as f32;
            if !number.is_finite() { number = 0.0; }
            String::new()
        }
        _ => cx.to_string(v)?.to_string(),
    };
    let value = with_host(cx,|_,h|{
        match k {
            "value"|"valueAsNumber" => crate::form_build::assign_value(h, n, value),
            "checked" => {
                if truth && h.page.dom.element_data(n).is_some_and(|e| e.is_html("input") && crate::form_build::input_type(e) == "radio") {
                    crate::interaction::pick_radio(h, n);
                } else {
                    crate::interaction::set_checked(h, n, Some(truth));
                }
            }
            "selected" if h.page.dom.element_data(n).is_some_and(|e| e.is_html("option")) => {
                crate::html_controls::set_option_selected(h, n, truth);
            }
            // HTML §4.2.4: clearing `disabled` explicitly enables the link, which the
            // setter does only where the attribute was present.
            "disabled" if h.page.dom.element_data(n).is_some_and(|e| e.is_html("link")) => {
                if truth {
                    h.shadow.enabled_sheets.remove(&n);
                    h.shadow.disabled_sheets.remove(&n);
                    h.sheet_to_obj.remove(&n);
                    ce_attr(h,n,"disabled",Some(""));
                } else if h.page.dom.has_attr(n,attr_key(k)) {
                    h.shadow.enabled_sheets.insert(n);
                    ce_attr(h,n,"disabled",None);
                }
            }
            "noModule"|"async"|"defer"|"selected"|"readOnly"|"hidden"|"disabled" => {
                if k == "async" { h.page.non_force_async.insert(n); }
                ce_attr(h,n,attr_key(k),truth.then_some(""));
            }
            "scrollTop"|"scrollLeft" => {
                h.scroll_box(n, None, false, |mut offset| {
                    if k == "scrollTop" { offset.y = number; } else { offset.x = number; }
                    offset
                });
            }
            _ => { ce_attr(h,n,attr_key(k),Some(&value)); changed(h,n,attr_key(k)); }
        }
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx,value)
}

fn style_method(cx: &mut JsContext,t: JsValue,a: &[JsValue],op: &str) -> JsResult<JsValue> {
    let key = cx.to_string(arg(a,0))?;
    let value = if op == "set" { Some(cx.to_string(arg(a,1))?) } else { None };
    let priority = if op == "set" && a.len()>2 { cx.to_string(a[2])?.to_string() } else { String::new() };
    css(cx,t,&key,value.as_deref(),op,&priority)
}

/// The declared value of a property the CSS engine does not hold (an SVG presentation property
/// such as `fill`, or another the setter takes): the last valid declaration, `!important` ones last.
fn declared_extra_prop(declarations: &[makepad_web_css::Declaration], key: &str) -> String {
    let lower = key.to_ascii_lowercase();
    if makepad_web_css::style::is_supported_property(&lower) { return String::new(); }
    let valid = |d: &&makepad_web_css::Declaration| d.name.eq_ignore_ascii_case(key) && {
        let raw = d.declaration_value_text();
        crate::svg_embed::validate_svg_presentation_prop(&lower,raw.trim()) || crate::anim_extra::validate_extra_prop(&lower,raw.trim())
    };
    let normal = declarations.iter().filter(|d| !d.important);
    let important = declarations.iter().filter(|d| d.important);
    normal.chain(important).filter(valid).last().map(|d| d.declaration_value_text().trim().to_owned()).unwrap_or_default()
}

fn format_decl(d: &makepad_web_css::Declaration) -> String {
    let raw = d.declaration_value_text();
    let val = if d.name.starts_with("--") && raw.trim().is_empty() { " " } else { raw.trim() };
    format!("{}: {val}{}", escaped_name(&d.name), if d.important { " !important" } else { "" })
}

/// A property name as an identifier in CSS text: only a custom one can need escapes.
fn escaped_name(name: &str) -> std::borrow::Cow<'_, str> {
    if name.starts_with("--") { makepad_web_css::css_escape(name).into() } else { name.into() }
}

fn serialize_css_text(text: &str) -> String {
    let (kept, css_props) = valid_declarations(text);
    unspell(css_text::serialize_declarations(&kept, &css_props))
}

/// The declarations of a block that parse, and whether each names a CSS property.
fn valid_declarations(text: &str) -> (Vec<makepad_web_css::Declaration>, Vec<bool>) {
    let (mut kept, mut css_props) = (Vec::new(), Vec::new());
    for d in parse_inline_style(text) {
        if declaration_parses(&d) {
            css_props.push(!d.name.starts_with("--") && makepad_web_css::style::is_supported_property(&d.name.to_ascii_lowercase()));
            kept.push(d);
        }
    }
    (kept, css_props)
}

pub(crate) fn declaration_parses(d: &makepad_web_css::Declaration) -> bool {
    let lower = d.name.to_ascii_lowercase();
    let raw = d.declaration_value_text();
    if d.name.starts_with("--") {
        d.name.len() > 2 && makepad_web_css::validate_declaration(&d.name, if raw.is_empty() { " " } else { &raw }).is_some()
    } else if makepad_web_css::style::is_supported_property(&lower) {
        makepad_web_css::validate_declaration(&d.name, &raw).is_some()
    } else {
        crate::svg_embed::validate_svg_presentation_prop(&lower, &raw)
            || crate::anim_extra::validate_extra_prop(&lower, &raw)
    }
}

pub(crate) fn css(cx: &mut JsContext,t: JsValue,key: &str,value: Option<&str>,op: &str,priority: &str) -> JsResult<JsValue> {
    // A write that changes nothing queues no mutation record.
    let mut unchanged = false;
    let value = value.map(spell);
    let value = value.as_deref();
    let result = with_host(cx,|vm,h| {
        if op == "get" {
            if let Some(src) = crate::cssom_js::font_face_src(vm,h,t,key)? { return Ok(vm.new_string(&src)); }
        }
        let (owner,text) = crate::cssom_js::decl_text(vm,h,t)?;
        let declarations = parse_inline_style(&text);
        let is_custom = key.starts_with("--");
        let matches = |s: &str| if is_custom { key == s } else { key.eq_ignore_ascii_case(s) };
        let last = declarations.iter().rposition(|d| matches(&d.name));
        let existing = last.map(|i| &declarations[i]);
        let mut old = css_text::read_property(&declarations,key);
        if key.eq_ignore_ascii_case("transform") { old = crate::cssom_runtime::canonicalize_transform_decl(&old); }
        if old.is_empty() && !is_custom { old = declared_extra_prop(&declarations,key); }
        let old = unspell(old);
        if op == "get" { return Ok(vm.new_string(&old)); }
        if op == "priority" { return Ok(vm.new_string(if existing.is_some_and(|d| d.important) {"important"} else {""})); }
        if !priority.is_empty() && !priority.eq_ignore_ascii_case("important") { return Ok(JsValue::UNDEFINED); }
        let removal = op == "remove" || value.is_none_or(|v| if is_custom { v.is_empty() } else { v.trim().is_empty() });
        if !removal && matches!(owner, crate::cssom_js::DeclOwner::Rule(_, true))
            && (!priority.is_empty() || !makepad_web_css::parser::keyframe_property(key)) {
            return Ok(JsValue::UNDEFINED);
        }
        // A removal takes the property's longhands out of every declaration; a set appends a
        // later declaration, which takes them over, except from an `!important` one, whose
        // longhands a normal set must replace in place (CSSOM §6.7.2 "set a CSS declaration").
        let targets = if is_custom { Vec::new() } else { crate::cssom_js::initial_longhands(key) };
        let mut decls: Vec<String> = Vec::new();
        for d in declarations.iter().filter(|d| !matches(&d.name)) {
            let targets: &[String] = if removal || (d.important && priority.is_empty()) { &targets } else { &[] };
            decls.extend(css_text::without_longhands(d, targets).unwrap_or_else(|| vec![format_decl(d)]));
        }
        if let Some(value) = value.filter(|v| if is_custom { !v.is_empty() } else { !v.trim().is_empty() }) {
            // CSSOM §6.7.2: a value the property does not take changes nothing.
            let lower = key.to_ascii_lowercase();
            let ok = if makepad_web_css::style::is_supported_property(&lower) || is_custom {
                makepad_web_css::validate_declaration(key,value).is_some()
            } else {
                crate::svg_embed::validate_svg_presentation_prop(&lower,value)
                    || crate::anim_extra::validate_extra_prop(&lower,value)
            };
            if !ok { return Ok(JsValue::UNDEFINED); }
            let candidate = format!("{key}: {value}{}",if priority.is_empty() {""} else {" !important"});
            let parsed = parse_inline_style(&candidate);
            if parsed.len()!=1 || !matches(&parsed[0].name) { return Ok(JsValue::UNDEFINED); }
            // The same declaration again changes nothing, unless a later one takes over some of
            // its longhands, or maps to one of them.
            let mapped = makepad_web_css::cssom::initial_longhands;
            let overridden = |i: usize| {
                let own = mapped(key);
                declarations[i + 1..].iter().any(|d| mapped(&d.name).iter().any(|l| own.contains(l)))
            };
            let form = |d: &makepad_web_css::Declaration| css_text::stored(d, format_decl(d));
            if last.is_some_and(|i| form(&declarations[i]) == form(&parsed[0]) && !overridden(i)) {
                unchanged = true;
                return Ok(JsValue::UNDEFINED);
            }
            decls.push(css_text::stored(&parsed[0], candidate));
        }
        if removal && decls.iter().cloned().eq(declarations.iter().map(format_decl)) {
            unchanged = true;
            return Ok(if op == "remove" { vm.new_string(&old) } else { JsValue::UNDEFINED });
        }
        let out = if decls.is_empty() { String::new() } else { format!("{};", decls.join("; ")) };
        crate::cssom_js::write_decl_text(h,owner,&out);
        Ok(if op == "remove" { vm.new_string(&old) } else { JsValue::UNDEFINED })
    })?;
    if unchanged { Ok(result) } else { mutated(cx,result) }
}
fn css_text(cx: &mut JsContext,t: JsValue,value: Option<JsValue>) -> JsResult<JsValue> {
    let value = value.map(|v| cx.to_string(v)).transpose()?;
    let value = with_host(cx,|vm,h| {
        let (owner,text) = crate::cssom_js::decl_text(vm,h,t)?;
        // CSSOM §6.6.1: the setter keeps what parses.
        if let Some(s) = value {
            let kept: Vec<_> = parse_inline_style(&s).into_iter()
                .filter(declaration_parses).collect();
            let block: Vec<String> = kept.iter().enumerate()
                .filter(|(i, d)| d.important || !kept[..*i].iter().any(|e| e.important && e.name == d.name))
                .map(|(_, d)| css_text::stored(d, format_decl(d))).collect();
            let block = if block.is_empty() { String::new() } else { format!("{};", block.join("; ")) };
            crate::cssom_js::write_decl_text(h,owner,&block);
            Ok(None)
        }
        else { Ok(Some(vm.new_string(&serialize_css_text(&text)))) }
    })?;
    match value { Some(read) => Ok(read), None => mutated(cx,JsValue::UNDEFINED) }
}

#[path = "css_text_serialize.rs"] mod css_text;
#[path = "elem_canvas_bindings.rs"] mod canvas_bindings;
pub(crate) use canvas_bindings::{encode_surface_png, image_source};
use canvas_bindings::canvas_attr_changed;
pub(crate) use canvas_bindings::{install_canvas, upload_canvases};
