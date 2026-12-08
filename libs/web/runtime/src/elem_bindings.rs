#![forbid(unsafe_code)]
//! Element attributes, form values, geometry and the two live attribute wrappers.
use crate::dom_adapter::is_checked;
use crate::js_host::{accessor,arg,field,method,with_host,HostClass,WebHost};
use crate::tree_build::{control_value,is_range,range_params,layout_id};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom,JsContext,JsValue,ObjId,ObjectKind,PropFlags};
use crate::js_host::own;
use crate::custom_elements_js::{mutated,set_attr as ce_attr};
use makepad_web_css::{parse_inline_style,tokenizer::serialize};
use makepad_web_dom::NodeId;
use makepad_web_layout::{LineItem, PaintContent, PaintableTree};
use makepad_web_net::Url;
use makepad_web_types::Rect;

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let el = h.protos["Element"];
    for (name,cb) in [
        ("getAttribute", get_attr as makepad_js::NativeCallback), ("setAttribute",set_attr),
        ("hasAttribute",has_attr), ("removeAttribute",remove_attr),
    ] { method(vm,el,name,if name == "setAttribute" {2} else {1},cb); }
    macro_rules! props {
        ($($key:literal),+) => { $(accessor(vm,el,$key,Some(|cx,t,_| property(cx,t,$key)),
            Some(|cx,t,a| assign(cx,t,$key,arg(a,0))));)+ };
    }
    props!("id","className","value","checked","disabled","name","type","href","rel","src","placeholder","hidden",
        "readOnly","selected","scrollTop","scrollLeft","min","max","step","valueAsNumber","style");
    macro_rules! getters {
        ($($key:literal),+) => { $(accessor(vm,el,$key,Some(|cx,t,_| property(cx,t,$key)),None);)+ };
    }
    accessor(vm,el,"classList",Some(|cx,t,_| property(cx,t,"classList")),
        Some(|cx,t,a| assign(cx,t,"className",arg(a,0))));
    getters!("clientWidth","clientHeight","scrollWidth","scrollHeight","offsetWidth","offsetHeight");
    method(vm,el,"getBoundingClientRect",0,|cx,t,_| property(cx,t,"rect"));
    method(vm,el,"getClientRects",0,|cx,t,_| property(cx,t,"rects"));
    let script = h.protos["HTMLScriptElement"];
    macro_rules! script_props { ($($key:literal),+) => { $(accessor(vm,script,$key,Some(|cx,t,_| property(cx,t,$key)),
        Some(|cx,t,a| assign(cx,t,$key,arg(a,0))));)+ }; }
    script_props!("async","noModule","defer","language","fetchPriority");
    let list = h.protos["DOMRectList"];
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
    method(vm,el,"focus",0,|cx,t,a| focus_element(cx,t,a,true));
    method(vm,el,"blur",0,|cx,t,a| focus_element(cx,t,a,false));
    method(vm,el,"setPointerCapture",1,|cx,t,a| capture(cx,t,a,"set"));
    method(vm,el,"releasePointerCapture",1,|cx,t,a| capture(cx,t,a,"release"));
    method(vm,el,"hasPointerCapture",1,|cx,t,a| capture(cx,t,a,"has"));
    accessor(vm,h.protos["Document"],"activeElement",Some(|cx,t,_| with_host(cx,|vm,h| {
        let (doc, mut f) = (h.node(vm,t,HostClass::Node)?, h.input.focus);
        // Focus inside a child frame shows as that frame's <iframe> in this document.
        while let Some(n) = f.filter(|&n| h.owner_document(n) != doc) { f = h.frames.frame_of_doc(h.owner_document(n)); }
        let active = f.map(|f| h.page.dom.retarget(f,doc)).or_else(|| h.page.dom.descendants(doc)
            .find(|&n| h.page.dom.element_data(n).is_some_and(|e| e.is_html("body"))));
        Ok(active.map_or(JsValue::NULL,|n| h.wrap_node(vm,n)))
    })),None);
    accessor(vm,el,"dataset",Some(dataset),None);
    let style = h.protos["CSSStyleDeclaration"];
    method(vm,style,"setProperty",2,|cx,t,a| style_method(cx,t,a,"set"));
    method(vm,style,"getPropertyValue",1,|cx,t,a| style_method(cx,t,a,"get"));
    method(vm,style,"getPropertyPriority",1,|cx,t,a| style_method(cx,t,a,"priority"));
    method(vm,style,"removeProperty",1,|cx,t,a| style_method(cx,t,a,"remove"));
    accessor(vm,style,"cssText",Some(|cx,t,_| css_text(cx,t,None)),Some(|cx,t,a| css_text(cx,t,Some(arg(a,0)))));
    // The camelCase property accessors come from `cssom_js::install`.
}

pub(crate) fn changed(h: &mut WebHost, n: NodeId, key: &str) {
    canvas_attr_changed(h,n,key);
    crate::frames::attr_changed(h, n, key);
    crate::html_media::attr_changed(h, n, key);
    crate::media_js::picture_attr_changed(h, n, key);
    h.dirty.hints |= matches!(key,"width"|"height"|"type");
    if let Some(kind) = key.strip_prefix("on") {
        let active_doc = h.is_active_doc(h.owner_document(n));
        let owner = h.owner_document(n);
        let frame = h.frames.frame_of_doc(owner);
        h.events.sync_attribute_for(&mut h.page.dom, n, kind, active_doc, frame);
    }
}
fn get_attr(cx: &mut JsContext,t: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    let key = cx.to_string(arg(a,0))?;
    with_host(cx,|vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
        Ok(h.get_attr_qualified(n,&key).map_or(JsValue::NULL,|s| vm.new_string(&s)))
    })
}
fn has_attr(cx: &mut JsContext,t: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(!get_attr(cx,t,a)?.is_null()))
}
fn set_attr(cx: &mut JsContext,t: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    if a.len() < 2 { return Err(cx.vm.type_error("setAttribute requires 2 arguments")); }
    let key = cx.to_string(a[0])?.to_string();
    let value = crate::trusted_types_js::verify_script_src(cx, t, &key, a[1])?;
    let value = cx.to_string(value)?.to_string();
    let value = with_host(cx,|vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
        h.set_attr_qualified(vm, n, &key, &value)?;
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx,value)
}
fn remove_attr(cx: &mut JsContext,t: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    let key = cx.to_string(arg(a,0))?.to_string();
    let value = with_host(cx,|vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
        h.remove_attr_qualified(n, &key);
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx,value)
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
    let handler = vm.alloc_object(None,ObjectKind::Ordinary);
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
        for k in ["configurable","enumerable","writable"] {
            let v = own(cx.vm,desc,k);
            if !v.is_undefined() && !cx.vm.truthy(v) { return Ok(JsValue::FALSE); }
        }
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
    with_host(cx,|vm,h| {
        let n = h.node(vm,a[0],HostClass::DomStringMap)?;
        Ok(h.page.dom.get_attr(n,&attr).map(|s| vm.new_string(s)))
    })
}

fn dataset_name(cx: &mut JsContext, key: JsValue) -> JsResult<String> {
    if let Some(attr) = camel_to_attr(&cx.to_string(key)?) { return Ok(attr); }
    with_host(cx,|vm,h| Err(h.dom_exception(vm,"SyntaxError","Invalid DOMStringMap property name")))
}

fn write_dataset(cx: &mut JsContext,target: JsValue,attr: &str,value: JsValue) -> JsResult<JsValue> {
    let value = cx.to_string(value)?;
    with_host(cx,|vm,h| {
        let n = h.node(vm,target,HostClass::DomStringMap)?;
        ce_attr(h,n,attr,Some(&value));
        changed(h,n,attr);
        Ok(())
    })?;
    mutated(cx,JsValue::TRUE)
}

fn dataset(cx: &mut JsContext,t: JsValue,_: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
        if let Some(&obj) = h.dataset_to_obj.get(&n) { return Ok(JsValue::from_obj(obj)); }
        let target = h.alloc(vm,HostClass::DomStringMap,u64::from(n.0.get()),vec![]);
        vm.has_proxies = true;
        let proxy = vm.alloc_object(None,ObjectKind::Proxy { target:target.as_obj(),
            handler:Some(h.intrinsics.unwrap().dataset_handler),callable:false,constructable:false });
        h.dataset_to_obj.insert(n,proxy);
        Ok(JsValue::from_obj(proxy))
    })
}

fn capture(cx: &mut JsContext,t: JsValue,args: &[JsValue],op: &str) -> JsResult<JsValue> {
    let id = cx.to_integer(arg(args,0))?;
    with_host(cx,|vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
        if op == "has" { return Ok(JsValue::from_bool(id == 1. && h.input.capture == Some(n))); }
        if id != 1. { return Err(h.dom_exception(vm,"NotFoundError","Unknown pointer")); }
        if op == "set" {
            if !h.page.dom.is_connected(h.page.doc,n) { return Err(h.dom_exception(vm,"InvalidStateError","Detached target")); }
            if h.input.buttons != 0 { h.input.capture = Some(n); }
        } else if h.input.capture == Some(n) { h.input.capture = None; }
        Ok(JsValue::UNDEFINED)
    })
}

fn focus_element(cx: &mut JsContext,t: JsValue,args: &[JsValue],on: bool) -> JsResult<JsValue> {
    use makepad_web_dom::PseudoState;
    let prevent_scroll = if on && arg(args, 0).is_object() {
        let v = crate::js_host::prop(cx, arg(args, 0), "preventScroll")?;
        !v.is_undefined() && cx.vm.truthy(v)
    } else { false };
    let change = with_host(cx,|vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
        // An element of an active child frame's document takes focus as the top document's do.
        let live = h.is_in_active_doc(n) && !crate::dom_adapter::is_disabled(&h.page.dom, n);
        let (old, new) = (h.input.focus, on.then_some(n));
        if on && live && !prevent_scroll {
            crate::cssom_runtime::scroll_node_into_view(h, n, crate::cssom_runtime::ScrollAlign::Nearest, crate::cssom_runtime::ScrollAlign::Nearest, false, false, true);
        }
        let dom = &mut h.page.dom;
        if old == new || (!on && old != Some(n)) || (on && !live) { return Ok(None); }
        if let Some(node) = old { dom.set_pseudo_state(node,PseudoState::FOCUS,false); }
        h.input.focus = new;
        h.input.caret = 0;
        if let Some(node) = new {
            dom.set_pseudo_state(node,PseudoState::FOCUS,true);
            if dom.element_data(node).is_some_and(crate::tree_build::is_text_control) {
                crate::form_build::focus_text(h, node);
            }
        }
        h.dirty.style |= h.page.traits.focus;
        h.dirty.layout = true;
        Ok(Some((old,new)))
    })?;
    if let Some((old,new)) = change {
        for (node,kind,bubbles,rel) in [(old,"blur",false,new),(old,"focusout",true,new),(new,"focus",false,old),(new,"focusin",true,old)] {
            if let Some(n) = node {
                let (target,event) = with_host(cx,|vm,h| {
                    let ev = h.new_event(vm,"Event",crate::events_js::LiveEvent::new(kind,bubbles,false,JsValue::NULL)).1;
                    let rt = rel.map_or(JsValue::NULL, |r| h.wrap_node(vm, r));
                    field(vm, ev.as_obj().unwrap(), "relatedTarget", rt);
                    Ok((h.wrap_node(vm,n), ev))
                })?;
                crate::events_js::dispatch(cx,target,event)?;
            }
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn attr_key(k: &str) -> &str { match k { "noModule"=>"nomodule","className"=>"class","htmlFor"=>"for","readOnly"=>"readonly","fetchPriority"=>"fetchpriority", _=>k } }

pub(crate) fn each_client_rect(tree: &PaintableTree, dom: &makepad_web_dom::Dom, n: NodeId, mut visit: impl FnMut(Rect)) {
    let id = layout_id(n);
    let Some(i) = tree.index_of(id) else { return };
    let node = &tree.nodes[i];
    if node.content != PaintContent::Inline {
        if let Some(r) = tree.bounding_client_rect(id) { visit(r); }
        return;
    }
    let Some(block) = node.parent else { return };
    // A block child splits an inline into runs in sibling anonymous blocks.
    let collect = |b: usize, visit: &mut dyn FnMut(Rect)| {
        for line in &tree.nodes[b].lines {
            for item in &line.items {
                if let LineItem::InlineBox { node, rect } = item {
                    if tree.nodes[*node].id == Some(id) {
                        visit(crate::observers_js::mapped_rect(tree, *node, *rect, None));
                    }
                }
            }
        }
    };
    if let Some(parent) = tree.nodes[block].parent.filter(|_| tree.nodes[block].id.is_none()) {
        for &sibling in &tree.nodes[parent].children {
            if tree.nodes[sibling].id.is_none() {
                collect(sibling, &mut visit);
            } else if let Some(sid) = tree.nodes[sibling].id {
                if let Some(sn) = u32::try_from(sid.0).ok().and_then(std::num::NonZeroU32::new).map(NodeId) {
                    if dom.ancestors(sn).any(|a| a == n) {
                        if let Some(r) = tree.bounding_client_rect(sid) { visit(r); }
                    }
                }
            }
        }
    } else {
        collect(block, &mut visit);
    }
}

fn rect_list(vm: &mut Vm, h: &WebHost, n: NodeId) -> JsResult<JsValue> {
    let mut rects = Vec::new();
    each_client_rect(&h.paint_tree, &h.page.dom, n, |r| rects.push(r));
    let list = h.alloc(vm, HostClass::DomRectList, rects.len() as u64, Vec::new());
    for (i, r) in rects.into_iter().enumerate() {
        vm.tick()?;
        let key = vm.atoms.intern(&i.to_string());
        let rect = crate::observers_js::rect_object(vm, r);
        vm.define_value(list.as_obj().unwrap(), key, rect, PropFlags(PropFlags::ENUMERABLE));
    }
    Ok(list)
}

pub(crate) fn client_bounds(tree: &PaintableTree, dom: &makepad_web_dom::Dom, n: NodeId) -> Rect {
    let mut first = None;
    let mut bounds: Option<Rect> = None;
    each_client_rect(tree, dom, n, |r| {
        first.get_or_insert(r);
        if r.width == 0. || r.height == 0. { return; }
        bounds = Some(if let Some(prev) = bounds {
            let (x, y) = (prev.x.min(r.x), prev.y.min(r.y));
            Rect::new(x, y, prev.right().max(r.right()) - x, prev.bottom().max(r.bottom()) - y)
        } else { r });
    });
    bounds.or(first).unwrap_or_default()
}

fn property(cx: &mut JsContext,t: JsValue,k: &str) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
        let dom = &h.page.dom;
        Ok(match k {
            "classList" => crate::html_interfaces::wrap_token_list(vm, h, n, "class"),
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
            "href"|"src" => vm.new_string(&dom.get_attr(n,k).map(|s| Url::parse_with_base(s,&h.document_base(h.owner_document(n))).map_or_else(|_| s.into(),|u| u.to_string())).unwrap_or_default()),
            "rect"|"rects"|"clientWidth"|"clientHeight"|"scrollWidth"|"scrollHeight"|"scrollTop"|"scrollLeft"|"offsetWidth"|"offsetHeight" => {
                h.ensure_layout_for_js();
                let id = layout_id(n);
                if k == "rect" {
                    crate::observers_js::rect_object(vm, client_bounds(&h.paint_tree, &h.page.dom, n))
                } else if k == "rects" {
                    rect_list(vm, h, n)?
                } else if matches!(k, "scrollTop" | "scrollLeft") && crate::cssom_view_js::is_viewport_scroller(h, n) {
                    let vp = h.paint_tree.viewport_scroll;
                    JsValue::number(if k == "scrollTop" { vp.y as f64 } else { vp.x as f64 })
                } else {
                    let v = h.paint_tree.index_of(id).map(|i| {
                        let b = &h.paint_tree.nodes[i];
                        match k { "clientWidth"=>b.padding_box.width,"clientHeight"=>b.padding_box.height,
                            "scrollWidth"=>b.scroll_size().width,"scrollHeight"=>b.scroll_size().height,
                            "scrollTop"=>b.scroll_offset.y,"scrollLeft"=>b.scroll_offset.x,
                            "offsetWidth"=>b.border_box.width,_=>b.border_box.height }
                    }).unwrap_or(0.0);
                    // CSSOM View: offset, client and scroll sizes are integers.
                    JsValue::number(if matches!(k, "scrollTop" | "scrollLeft") { v as f64 } else { (v as f64).round() })
                }
            }
            _ => vm.new_string(dom.get_attr(n,attr_key(k)).unwrap_or("")),
        })
    })
}
fn assign(cx: &mut JsContext,t: JsValue,k: &str,v: JsValue) -> JsResult<JsValue> {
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
    let value = with_host(cx,|vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
        match k {
            "value"|"valueAsNumber" => crate::form_build::assign_value(h, n, value),
            "checked" => {
                if truth && h.page.dom.element_data(n).is_some_and(|e| e.is_html("input") && crate::form_build::input_type(e) == "radio") {
                    crate::interaction::pick_radio(h, n);
                } else if let Some(form) = h.page.dom.form_state_mut(n) {
                    form.checked = Some(truth);
                    h.dirty.style = true;
                }
            }
            "selected" if h.page.dom.element_data(n).is_some_and(|e| e.is_html("option")) => {
                crate::html_controls::set_option_selected(h, n, truth);
            }
            "noModule"|"async"|"defer"|"selected"|"readOnly"|"hidden"|"disabled" => {
                if k == "async" { h.page.non_force_async.insert(n); }
                ce_attr(h,n,attr_key(k),truth.then_some(""));
            }
            "scrollTop"|"scrollLeft" => {
                h.ensure_layout_for_js();
                if crate::cssom_view_js::is_viewport_scroller(h, n) {
                    let mut offset = h.paint_tree.viewport_scroll;
                    if k == "scrollTop" { offset.y = number; } else { offset.x = number; }
                    h.scroll_to(None, offset, false);
                } else {
                    let id = layout_id(n);
                    if let Some(i) = h.paint_tree.index_of(id) {
                        let mut offset = h.paint_tree.nodes[i].scroll_offset;
                        if k == "scrollTop" { offset.y = number; } else { offset.x = number; }
                        h.scroll_to(Some(id), offset, false);
                    }
                }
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

fn format_decl(d: &makepad_web_css::Declaration) -> String {
    let raw = serialize(&d.value);
    let val = if d.name.starts_with("--") && raw.trim().is_empty() { " " } else { raw.trim() };
    format!("{}: {}{}", d.name, val, if d.important { " !important" } else { "" })
}

fn serialize_css_text(text: &str) -> String {
    let mut kept: Vec<(String, bool, String)> = Vec::new();
    for d in parse_inline_style(text) {
        let lower = d.name.to_ascii_lowercase();
        let raw = serialize(&d.value);
        let ok = if d.name.starts_with("--") {
            d.name.len() > 2 && makepad_web_css::validate_declaration(&d.name, if raw.is_empty() { " " } else { &raw }).is_some()
        } else if makepad_web_css::style::is_supported_property(&lower) {
            makepad_web_css::validate_declaration(&d.name, &raw).is_some()
        } else {
            crate::svg_embed::validate_svg_presentation_prop(&lower, &raw)
                || crate::anim_extra::validate_extra_prop(&lower, &raw)
        };
        if !ok { continue; }
        let key = if d.name.starts_with("--") { d.name.clone() } else { lower };
        let entry = format!("{};", format_decl(&d));
        if let Some(pos) = kept.iter().position(|(k, _, _)| *k == key) {
            if kept[pos].1 && !d.important { continue; }
            kept.remove(pos);
        }
        kept.push((key, d.important, entry));
    }
    kept.into_iter().map(|(_, _, s)| s).collect::<Vec<_>>().join(" ")
}

pub(crate) fn css(cx: &mut JsContext,t: JsValue,key: &str,value: Option<&str>,op: &str,priority: &str) -> JsResult<JsValue> {
    let value = with_host(cx,|vm,h| {
        let (owner,text) = crate::cssom_js::decl_text(vm,h,t)?;
        let declarations = parse_inline_style(&text);
        let is_custom = key.starts_with("--");
        let matches = |s: &str| if is_custom { key == s } else { key.eq_ignore_ascii_case(s) };
        let existing = declarations.iter().rev().find(|d| matches(&d.name));
        let mut old = makepad_web_css::get_inline_property(&text,key);
        if key.eq_ignore_ascii_case("transform") { old = crate::cssom_runtime::canonicalize_transform_decl(&old); }
        if op == "get" { return Ok(vm.new_string(&old)); }
        if op == "priority" { return Ok(vm.new_string(if existing.is_some_and(|d| d.important) {"important"} else {""})); }
        if !priority.is_empty() && !priority.eq_ignore_ascii_case("important") { return Ok(JsValue::UNDEFINED); }
        let mut decls: Vec<String> = declarations.into_iter().filter(|d| !matches(&d.name)).map(|d| format_decl(&d)).collect();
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
            decls.push(candidate);
        }
        let out = if decls.is_empty() { String::new() } else { format!("{};", decls.join("; ")) };
        crate::cssom_js::write_decl_text(h,owner,&out);
        Ok(if op == "remove" { vm.new_string(&old) } else { JsValue::UNDEFINED })
    })?;
    mutated(cx,value)
}
fn css_text(cx: &mut JsContext,t: JsValue,value: Option<JsValue>) -> JsResult<JsValue> {
    let value = value.map(|v| cx.to_string(v)).transpose()?;
    let value = with_host(cx,|vm,h| {
        let (owner,text) = crate::cssom_js::decl_text(vm,h,t)?;
        if let Some(s) = value { crate::cssom_js::write_decl_text(h,owner,&s); Ok(JsValue::UNDEFINED) }
        else { Ok(vm.new_string(&serialize_css_text(&text))) }
    })?;
    mutated(cx,value)
}

// --- HTMLCanvasElement and CanvasRenderingContext2D ---
use crate::canvas2d::{self as bitmap, CanvasFont,CanvasGradientData,CanvasSurface,FillRule,GradientKind,
    LineCap,LineJoin,PaintStyle,TextAlign,TextBaseline};
use makepad_js::object::TypedArrayKind;
use makepad_web_types::{CanvasHandle,Color};

fn canvas_attr_changed(h:&mut WebHost,n:NodeId,key:&str) {
    if !matches!(key,"width"|"height") {return}
    if let Some(data)=h.page.dom.element_data(n).filter(|e|e.is_html("canvas")) {
        let (w,hgt)=bitmap::canvas_dimensions(data);
        if let Some(s)=h.canvases.get_mut(&n) {s.resize(w,hgt);} else {crate::gpu_bridge::resize(h,n,w,hgt);}
        h.dirty.layout=true;
    }
}
pub(crate) fn upload_canvases(h:&mut WebHost,events:&mut crate::session::Events) {
    for (&node,s) in &mut h.canvases {
        if s.dirty && h.page.dom.is_connected(h.page.doc,node) {
            let resource=if s.width==0 || s.height==0 {crate::ResourceOp::RemoveCanvas{handle:s.handle}}
                else {crate::ResourceOp::PutCanvasRgba{handle:s.handle,width:s.width,height:s.height,rgba:s.rgba.clone()}};
            events.push(crate::RuntimeEvent::Resource(resource));s.dirty=false;
        }
    }
}
fn canvas_side(cx:&mut JsContext,t:JsValue,key:&str,value:Option<JsValue>)->JsResult<JsValue> {
    let v=value.map(|v|cx.to_uint32(v)).transpose()?;
    let result=with_host(cx,|vm,h|{
        let n=h.node(vm,t,HostClass::Node)?;
        let data=h.page.dom.element_data(n).filter(|e|e.is_html("canvas")).ok_or_else(||vm.type_error("Expected canvas"))?;
        if let Some(v)=v {
            h.page.dom.set_attr(n,key,&v.to_string());changed(h,n,key);Ok(JsValue::UNDEFINED)
        } else {
            let (w,height)=bitmap::canvas_dimensions(data);
            Ok(JsValue::number(f64::from(if key=="width" {w} else {height})))
        }
    })?;
    if v.is_some() {mutated(cx,result)} else {Ok(result)}
}
fn get_context(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let kind=cx.to_string(arg(a,0))?;
    if &*kind!="2d" {return crate::gpu_bridge::get_context(cx,t,&kind,arg(a,1))}
    with_host(cx,|vm,h| {
        let n=h.node(vm,t,HostClass::Node)?;
        let data=h.page.dom.element_data(n).filter(|e|e.is_html("canvas")).ok_or_else(||vm.type_error("Expected canvas"))?;
        if h.gpu3d.has_context(n) {return Ok(JsValue::NULL)}
        if !h.canvases.contains_key(&n) {
            if h.canvases.len()>=bitmap::MAX_CANVASES_PER_PAGE {return Ok(JsValue::NULL)}
            let (w,height)=bitmap::canvas_dimensions(data);
            let handle=CanvasHandle(u64::from(n.0.get()));
            h.canvases.insert(n,CanvasSurface::new(handle,w,height));
            h.page.pictures.canvases.insert(n,handle);h.dirty.layout=true;
        }
        Ok(h.wrap_owner(vm,n,HostClass::CanvasContext2d,"CanvasRenderingContext2D"))
    })
}
pub(crate) fn install_canvas(vm:&mut Vm,h:&WebHost) {
    let el=h.protos["HTMLCanvasElement"];
    accessor(vm,el,"width",Some(|cx,t,_|canvas_side(cx,t,"width",None)),Some(|cx,t,a|canvas_side(cx,t,"width",Some(arg(a,0)))));
    accessor(vm,el,"height",Some(|cx,t,_|canvas_side(cx,t,"height",None)),Some(|cx,t,a|canvas_side(cx,t,"height",Some(arg(a,0)))));
    method(vm,el,"getContext",1,get_context);
    let ctx=h.protos["CanvasRenderingContext2D"];
    accessor(vm,ctx,"canvas",Some(|cx,t,_|with_host(cx,|vm,h| {
        let n=h.node(vm,t,HostClass::CanvasContext2d)?;Ok(h.wrap_node(vm,n))
    })),None);
    macro_rules! properties { ($($key:literal),+) => { $(accessor(vm,ctx,$key,Some(|cx,t,_|canvas_get(cx,t,$key)),
        Some(|cx,t,a|canvas_set(cx,t,$key,arg(a,0)))));+ }; }
    properties!("fillStyle","strokeStyle","globalAlpha","lineWidth","lineCap","lineJoin","miterLimit","lineDashOffset",
        "font","textAlign","textBaseline","shadowBlur","shadowColor","shadowOffsetX","shadowOffsetY");
    macro_rules! paths { ($($key:literal:$count:literal),+) => { $(method(vm,ctx,$key,$count,
        |cx,t,a|canvas_path(cx,t,a,$key,$count)));+ }; }
    paths!("save":0,"restore":0,"beginPath":0,"closePath":0,"resetTransform":0,"moveTo":2,"lineTo":2,
        "translate":2,"scale":2,"rotate":1,"transform":6,"setTransform":6,"clearRect":4,"fillRect":4,"strokeRect":4,
        "rect":4,"roundRect":4,"quadraticCurveTo":4,"bezierCurveTo":6,"arc":5,"arcTo":5,"ellipse":7,
        "fill":0,"stroke":0,"clip":0,"createLinearGradient":4,"createRadialGradient":6);
    method(vm,ctx,"fillText",3,|cx,t,a|canvas_text(cx,t,a,"fill"));
    method(vm,ctx,"strokeText",3,|cx,t,a|canvas_text(cx,t,a,"stroke"));
    method(vm,ctx,"measureText",1,|cx,t,a|canvas_text(cx,t,a,"measure"));
    method(vm,ctx,"setLineDash",1,set_dash);
    method(vm,ctx,"getLineDash",0,|cx,t,_|with_host(cx,|vm,h| {
        let n=h.node(vm,t,HostClass::CanvasContext2d)?;
        Ok(JsValue::from_obj(vm.new_array(h.canvases[&n].state.line_dash.iter().map(|v|JsValue::number(*v as f64)).collect())))
    }));
    method(vm,h.protos["CanvasGradient"],"addColorStop",2,add_stop);
    method(vm,ctx,"getImageData",4,get_image);
    method(vm,ctx,"putImageData",3,put_image);
    method(vm,ctx,"createImageData",2,|cx,t,a| {
        with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
        let (w,h)=if a.len()==1 && arg(a,0).as_obj().is_some() {image_size(cx,a[0])?}
            else {(cx.to_int32(arg(a,0))?.unsigned_abs(),cx.to_int32(arg(a,1))?.unsigned_abs())};
        new_image(cx,w,h,None)
    });
    let proto=h.protos["ImageData"];
    let ctor=vm.new_native_fn("ImageData",2,image_ctor,true);
    vm.define_value(ctor,makepad_js::Atom::PROTOTYPE,JsValue::from_obj(proto),PropFlags::NONE);
    field(vm,proto,"constructor",JsValue::from_obj(ctor));
    field(vm,vm.global,"ImageData",JsValue::from_obj(ctor));
}

fn canvas_length(token: &str) -> Option<f32> {
    for (unit,factor) in [("px",1.),("pt",96./72.),("rem",16.),("em",16.)] {
        if let Some(s) = token.strip_suffix(unit) {
            let px = s.parse::<f32>().ok()? * factor;
            return (px.is_finite() && px > 0.).then_some(px);
        }
    }
    None
}

fn canvas_font(css:&str)->Option<CanvasFont> {
    let mut before=true;
    let (mut size,mut bold,mut italic,mut mono,mut family)=(None,false,false,false,false);
    for token in css.split_ascii_whitespace() {
        let lower=token.to_ascii_lowercase();
        if before {
            let (size_token, line) = lower.split_once('/').map_or((lower.as_str(),None),|(s,l)| (s,Some(l)));
            if let Some(v) = canvas_length(size_token) {
                if let Some(l) = line {
                    let valid = l == "normal" || canvas_length(l).is_some()
                        || l.strip_suffix('%').unwrap_or(l).parse::<f32>().is_ok_and(|v| v.is_finite() && v > 0.);
                    if !valid { return None; }
                }
                size=Some(v.clamp(1.,512.));before=false;
            } else {match lower.as_str() {"bold"|"bolder"|"600"|"700"|"800"|"900"=>bold=true,"italic"|"oblique"=>italic=true,
                "normal"|"small-caps"|"100"|"200"|"300"|"400"|"500"=>{},_=>return None}}
        } else {family=true;mono|=lower.contains("mono") || lower.contains("courier");}
    }
    let size_px=size?;
    family.then(||CanvasFont{raw:css.into(),size_px,bold,italic,mono})
}
fn canvas_color(c:Color)->String {
    if c.a==255 {format!("#{:02x}{:02x}{:02x}",c.r,c.g,c.b)}
    else {format!("rgba({}, {}, {}, {})",c.r,c.g,c.b,c.a as f32/255.)}
}
fn canvas_get(cx:&mut JsContext,t:JsValue,k:&str)->JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let n=h.node(vm,t,HostClass::CanvasContext2d)?;
        let s=&h.canvases[&n].state;
        let number=|v:f32|JsValue::number(v as f64);
        Ok(match k {
            "fillStyle"|"strokeStyle"=>match if k=="fillStyle" {&s.fill_style} else {&s.stroke_style} {
                PaintStyle::Color(c)=>vm.new_string(&canvas_color(*c)),
                PaintStyle::Gradient(id,_)=>JsValue::from_obj(h.gradients[id].0),
            },
            "lineCap"=>vm.new_string(match s.line_cap {LineCap::Butt=>"butt",LineCap::Round=>"round",LineCap::Square=>"square"}),
            "lineJoin"=>vm.new_string(match s.line_join {LineJoin::Bevel=>"bevel",LineJoin::Round=>"round",LineJoin::Miter=>"miter"}),
            "font"=>vm.new_string(&s.font.raw),
            "textAlign"=>vm.new_string(match s.text_align {TextAlign::Start=>"start",TextAlign::End=>"end",
                TextAlign::Center=>"center",TextAlign::Left=>"left",TextAlign::Right=>"right"}),
            "textBaseline"=>vm.new_string(match s.text_baseline {TextBaseline::Alphabetic=>"alphabetic",TextBaseline::Top=>"top",
                TextBaseline::Middle=>"middle",TextBaseline::Bottom=>"bottom",TextBaseline::Hanging=>"hanging",TextBaseline::Ideographic=>"ideographic"}),
            "shadowColor"=>vm.new_string(&canvas_color(s.shadow_color)),
            "lineWidth"=>number(s.line_width),"miterLimit"=>number(s.miter_limit),"lineDashOffset"=>number(s.line_dash_offset),
            "shadowBlur"=>number(s.shadow_blur),"shadowOffsetX"=>number(s.shadow_offset_x),"shadowOffsetY"=>number(s.shadow_offset_y),
            _=>number(s.global_alpha)
        })
    })
}
fn canvas_set(cx:&mut JsContext,t:JsValue,k:&str,v:JsValue)->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let numeric=matches!(k,"globalAlpha"|"lineWidth"|"miterLimit"|"lineDashOffset"|"shadowBlur"|"shadowOffsetX"|"shadowOffsetY");
    let num=if numeric {cx.to_number(v)? as f32} else {0.};
    if !num.is_finite() {return Ok(JsValue::UNDEFINED)}
    let gradient=if matches!(k,"fillStyle"|"strokeStyle") {with_host(cx,|vm,h|Ok(h.try_id(vm,v,HostClass::CanvasGradient)))?} else {None};
    let text=if !numeric && gradient.is_none() {Some(cx.to_string(v)?)} else {None};
    let val=text.as_deref().unwrap_or("");
    with_host(cx,|_,h|{
        let s=&mut h.canvases.get_mut(&n).unwrap().state;
        match k {
            "fillStyle"|"strokeStyle"=>{
                let style=if let Some(id)=gradient {Some(PaintStyle::Gradient(id,h.gradients[&id].1.clone()))}
                    else {makepad_web_css::values::parse_color_str(val).map(PaintStyle::Color)};
                if let Some(style)=style {if k=="fillStyle" {s.fill_style=style;} else {s.stroke_style=style;}}
            }
            "shadowColor"=>if let Some(c)=makepad_web_css::values::parse_color_str(val) {s.shadow_color=c;},
            "font"=>if let Some(f)=canvas_font(val) {s.font=f;},
            "lineCap"=>s.line_cap=match val {"butt"=>LineCap::Butt,"square"=>LineCap::Square,"round"=>LineCap::Round,_=>s.line_cap},
            "lineJoin"=>s.line_join=match val {"bevel"=>LineJoin::Bevel,"round"=>LineJoin::Round,"miter"=>LineJoin::Miter,_=>s.line_join},
            "textAlign"=>s.text_align=match val {"start"=>TextAlign::Start,"end"=>TextAlign::End,"left"=>TextAlign::Left,
                "right"=>TextAlign::Right,"center"=>TextAlign::Center,_=>s.text_align},
            "textBaseline"=>s.text_baseline=match val {"alphabetic"=>TextBaseline::Alphabetic,"top"=>TextBaseline::Top,
                "middle"=>TextBaseline::Middle,"bottom"=>TextBaseline::Bottom,"hanging"=>TextBaseline::Hanging,
                "ideographic"=>TextBaseline::Ideographic,_=>s.text_baseline},
            "globalAlpha" if (0.0..=1.0).contains(&num)=>s.global_alpha=num,"lineWidth" if num>0.=>s.line_width=num,
            "miterLimit" if num>0.=>s.miter_limit=num,"lineDashOffset"=>s.line_dash_offset=num,
            "shadowBlur" if num>=0.=>s.shadow_blur=num.min(bitmap::MAX_SHADOW_BLUR),
            "shadowOffsetX"=>s.shadow_offset_x=num,"shadowOffsetY"=>s.shadow_offset_y=num,_=>{}
        }
        Ok(JsValue::UNDEFINED)
    })
}
fn set_dash(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let input=arg(a,0);
    let count=cx.length_of(input)?;
    if count>bitmap::MAX_DASH_SEGMENTS || count%2==1 && count*2>bitmap::MAX_DASH_SEGMENTS {return Ok(JsValue::UNDEFINED)}
    let mut dash=Vec::with_capacity(count);
    for i in 0..count {
        let v=cx.get_index(input,i)?;
        let v=cx.to_number(v)? as f32;
        if !v.is_finite() || v<0. {return Ok(JsValue::UNDEFINED)}
        dash.push(v);
    }
    if count%2==1 {dash.extend_from_within(..);}
    with_host(cx,|_,h|{h.canvases.get_mut(&n).unwrap().state.line_dash=dash;Ok(JsValue::UNDEFINED)})
}
fn add_stop(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let offset=cx.to_number(arg(a,0))? as f32;
    let color=cx.to_string(arg(a,1))?;
    with_host(cx,|vm,h|{
        let id=h.receiver_id(vm,t,HostClass::CanvasGradient)?;
        if !(0.0..=1.).contains(&offset) {return Err(h.dom_exception(vm,"IndexSizeError","Invalid gradient stop offset"))}
        let color=makepad_web_css::values::parse_color_str(&color).ok_or_else(||h.dom_exception(vm,"SyntaxError","Invalid stop color"))?;
        let mut g=h.gradients[&id].1.borrow_mut();
        if g.stops.len()<bitmap::MAX_GRADIENT_STOPS {
            let at=g.stops.partition_point(|(pos,_)|*pos<=offset);g.stops.insert(at,(offset,color));
        }
        Ok(JsValue::UNDEFINED)
    })
}
fn canvas_radii(cx:&mut JsContext,v:JsValue)->JsResult<[f32;4]> {
    if v.is_undefined() {return Ok([0.;4])}
    if v.as_obj().is_none() {return Ok([cx.to_number(v)? as f32;4])}
    let count=cx.length_of(v)?;
    if !(1..=4).contains(&count) {return Err(cx.vm.range_error("Expected one to four radii"))}
    let mut r=[0.;4];
    for (i,n) in r.iter_mut().take(count).enumerate() {let v=cx.get_index(v,i)?;*n=cx.to_number(v)? as f32;}
    Ok(match count {1=>[r[0];4],2=>[r[0],r[1],r[0],r[1]],3=>[r[0],r[1],r[2],r[1]],_=>r})
}
fn canvas_path(cx:&mut JsContext,t:JsValue,a:&[JsValue],k:&str,count:usize)->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let mut args=[0.;7];
    if k=="setTransform" && a.is_empty() {args=[1.,0.,0.,1.,0.,0.,0.];}
    else {for (i,v) in args.iter_mut().take(count).enumerate() {*v=cx.to_number(arg(a,i))? as f32;}}
    if !args.iter().all(|v|v.is_finite()) {return Ok(JsValue::UNDEFINED)}
    let [x,y,z,w,v,u,j]=args;
    let ccw=cx.vm.truthy(arg(a,count));
    let rule=if matches!(k,"fill"|"clip") && !a.is_empty() && &*cx.to_string(a[0])?=="evenodd" {FillRule::EvenOdd} else {FillRule::NonZero};
    let radii=if k=="roundRect" {canvas_radii(cx,arg(a,4))?} else {[0.;4]};
    with_host(cx,|vm,h|{
        if k=="roundRect" && radii.iter().any(|r|*r<0.) {return Err(vm.range_error("Negative corner radius"))}
        if (k=="arc" && z<0.)||(k=="arcTo" && v<0.)||(k=="ellipse" && (z<0. || w<0.))||
            (k=="createRadialGradient" && (z<0. || u<0.)) {
            return Err(h.dom_exception(vm,"IndexSizeError","Negative radius"))
        }
        let s=h.canvases.get_mut(&n).unwrap();
        match k {
            "save"=>s.save(),"restore"=>s.restore(),"beginPath"=>s.begin_path(),"closePath"=>s.close_path(),
            "resetTransform"=>s.reset_transform(),"moveTo"=>s.move_to(x,y),"lineTo"=>s.line_to(x,y),"translate"=>s.translate(x,y),
            "scale"=>s.scale(x,y),"rotate"=>s.rotate(x),"transform"=>s.transform([x,y,z,w,v,u]),
            "setTransform"=>s.set_transform([x,y,z,w,v,u]),"clearRect"=>s.clear_rect(x,y,z,w),"fillRect"=>s.fill_rect(x,y,z,w),
            "strokeRect"=>s.stroke_rect(x,y,z,w),"rect"=>s.rect(x,y,z,w),"roundRect"=>s.round_rect(x,y,z,w,radii),
            "quadraticCurveTo"=>s.quadratic_curve_to(x,y,z,w),"bezierCurveTo"=>s.bezier_curve_to(x,y,z,w,v,u),
            "arc"=>s.arc(x,y,z,w,v,ccw),"arcTo"=>s.arc_to(x,y,z,w,v),"ellipse"=>s.ellipse(x,y,z,w,v,u,j,ccw),
            "fill"=>s.fill(rule),"stroke"=>s.stroke(),"clip"=>s.clip(rule),
            "createLinearGradient"|"createRadialGradient"=>{
                let kind=if k=="createLinearGradient" {GradientKind::Linear{x0:x,y0:y,x1:z,y1:w}}
                    else {GradientKind::Radial{x0:x,y0:y,r0:z,x1:w,y1:v,r1:u}};
                let id=h.fresh_id(); let obj=h.alloc(vm,HostClass::CanvasGradient,id,vec![]);
                h.gradients.insert(id,(obj.as_obj().unwrap(),std::rc::Rc::new(std::cell::RefCell::new(CanvasGradientData{kind,stops:vec![]}))));
                return Ok(obj)
            }
            _=>unreachable!()
        }
        Ok(JsValue::UNDEFINED)
    })
}
fn canvas_text(cx:&mut JsContext,t:JsValue,a:&[JsValue],op:&str)->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let text=cx.to_string(arg(a,0))?;
    let (x,y)=if op=="measure" {(0.,0.)} else {(cx.to_number(arg(a,1))? as f32,cx.to_number(arg(a,2))? as f32)};
    let max=a.get(3).map(|&v|cx.to_number(v).map(|v|v as f32)).transpose()?;
    if !x.is_finite() || !y.is_finite() || max.is_some_and(|v|!v.is_finite()) {return Ok(JsValue::UNDEFINED)}
    with_host(cx,|vm,h| {
        let s=h.canvases.get_mut(&n).unwrap();
        if op=="measure" {
            let (w,ascent,descent)=s.measure_text(&text);let obj=vm.new_object();
            for (key,n) in [("width",w),("actualBoundingBoxAscent",ascent),("actualBoundingBoxDescent",descent),
                ("fontBoundingBoxAscent",ascent),("fontBoundingBoxDescent",descent),("actualBoundingBoxLeft",0.),("actualBoundingBoxRight",w)] {
                field(vm,obj,key,JsValue::number(n as f64));
            }
            return Ok(JsValue::from_obj(obj))
        }
        if op=="fill" {s.fill_text(&text,x,y,max);} else {s.stroke_text(&text,x,y,max);}
        Ok(JsValue::UNDEFINED)
    })
}
fn image_len(cx:&mut JsContext,w:u32,h:u32)->JsResult<usize> {
    if w==0 || h==0 {return with_host(cx,|vm,h|Err(h.dom_exception(vm,"IndexSizeError","Empty image dimensions")))}
    let pixels=(w as usize).checked_mul(h as usize).filter(|v|*v<=bitmap::MAX_CANVAS_PIXELS)
        .ok_or_else(||cx.vm.range_error("ImageData exceeds canvas pixel limit"))?;
    Ok(pixels*4)
}
fn image_size(cx:&mut JsContext,v:JsValue)->JsResult<(u32,u32)> {
    let w=cx.get_named(v,"width")?;let w=cx.to_uint32(w)?;
    let h=cx.get_named(v,"height")?;let h=cx.to_uint32(h)?;
    Ok((w,h))
}
fn image_object(cx:&mut JsContext,w:u32,h:u32,data:JsValue)->JsResult<JsValue> {
    with_host(cx,|vm,host| {
        let obj=vm.alloc_object(Some(host.protos["ImageData"]),ObjectKind::Ordinary);
        for (k,v) in [("width",JsValue::number(w as f64)),("height",JsValue::number(h as f64)),("data",data)] {
            let key=vm.atoms.intern(k);vm.define_value(obj,key,v,PropFlags(PropFlags::ENUMERABLE));
        }
        Ok(JsValue::from_obj(obj))
    })
}
fn new_image(cx:&mut JsContext,w:u32,h:u32,data:Option<Vec<u8>>)->JsResult<JsValue> {
    let len=image_len(cx,w,h)?;
    cx.vm.check_alloc(len)?;
    let buffer=cx.vm.new_array_buffer(data.unwrap_or_else(||vec![0;len]));
    let kind=TypedArrayKind::Uint8Clamped;
    let array=cx.vm.alloc_object(Some(cx.vm.realm.typed_protos[kind as usize]),ObjectKind::TypedArray{kind,buffer,byte_offset:0,len});
    image_object(cx,w,h,JsValue::from_obj(array))
}
fn image_ctor(cx:&mut JsContext,_:JsValue,a:&[JsValue])->JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {return Err(cx.vm.type_error("ImageData requires new"))}
    if let Some(obj)=arg(a,0).as_obj() {
        let ObjectKind::TypedArray{kind:TypedArrayKind::Uint8Clamped,len,..}=cx.vm.heap.obj(obj).kind else {
            return Err(cx.vm.type_error("Expected Uint8ClampedArray"))
        };
        let w=cx.to_uint32(arg(a,1))?;
        let h=if a.len()>2 {cx.to_uint32(a[2])?} else {((len/4)/(w.max(1) as usize)) as u32};
        let expected=image_len(cx,w,h)?;
        if cx.vm.as_bytes_view(a[0]).is_none_or(|v|v.len()!=expected) {
            return with_host(cx,|vm,h|Err(h.dom_exception(vm,"IndexSizeError","Pixel storage does not match dimensions")))
        }
        return image_object(cx,w,h,a[0])
    }
    let w=cx.to_uint32(arg(a,0))?;let h=cx.to_uint32(arg(a,1))?;new_image(cx,w,h,None)
}
fn get_image(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let x=cx.to_int32(arg(a,0))?;let y=cx.to_int32(arg(a,1))?;
    let sw=cx.to_int32(arg(a,2))?;let sh=cx.to_int32(arg(a,3))?;
    let (w,h)=(sw.unsigned_abs(),sh.unsigned_abs());
    let len=image_len(cx,w,h)?;cx.vm.check_alloc(len)?;
    let data=with_host(cx,|_,h|Ok(h.canvases[&n].get_image_data(x.saturating_add(sw.min(0)),y.saturating_add(sh.min(0)),w,sh.unsigned_abs())))?;
    new_image(cx,w,h,Some(data))
}
fn put_image(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let image=arg(a,0);
    let dx=cx.to_int32(arg(a,1))?;let dy=cx.to_int32(arg(a,2))?;
    let (w,h)=image_size(cx,image)?;
    let len=image_len(cx,w,h)?;
    let mut dirty=[0,0,w as i32,h as i32];
    if a.len()>3 {for (i,v) in dirty.iter_mut().enumerate() {*v=cx.to_int32(arg(a,i+3))?;}}
    let data=cx.get_named(image,"data")?;
    with_host(cx,|vm,host| {
        let s=host.canvases.get_mut(&n).unwrap();
        let Some(data)=vm.as_bytes_view(data).filter(|b|b.len()==len) else {return Err(vm.type_error("Invalid ImageData storage"))};
        if dirty==[0,0,w as i32,h as i32] {s.put_image_data(dx,dy,w,h,data);}
        else {
            let [x,y,width,height]=dirty;
            let (x0,x1)=(x.saturating_add(width.min(0)).max(0),x.saturating_add(width.max(0)).min(w as i32));
            let (y0,y1)=(y.saturating_add(height.min(0)).max(0),y.saturating_add(height.max(0)).min(h as i32));
            if x1>x0 {for row in y0..y1 {
                let at=(row as usize*w as usize+x0 as usize)*4;
                s.put_image_data(dx.saturating_add(x0),dy.saturating_add(row),(x1-x0) as u32,1,&data[at..at+(x1-x0) as usize*4]);
            }}
        }
        Ok(JsValue::UNDEFINED)
    })
}
