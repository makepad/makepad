//! The DOM conveniences frameworks lean on: `ParentNode` and `ChildNode`
//! insertion, `insertAdjacent*`, attribute helpers, `DOMParser` and
//! `XMLSerializer`, and the Proxy handler behind `el.style`, which reads and
//! writes every property the cascade supports.
use crate::custom_elements_js::{mutated, set_attr as ce_attr, upgrade_new};
use crate::dom_bindings::{detach, insert};
use crate::js_host::{accessor, arg, method, own, prop, with_host, HostClass, WebHost};
use crate::shadow_js::node_id;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, NativeCallback, ObjId, ObjectKind};
use makepad_web_css::style::is_supported_property;
use makepad_web_dom::{Dom, HtmlParser, Namespace, NodeId, ParseStep, MAX_TREE_DEPTH};
use makepad_web_types::{Point, Rect};

#[derive(Clone, Copy)]
enum ScrollAlignment { Start, End, Center, Nearest }

impl ScrollAlignment {
    fn option(cx: &mut JsContext, options: JsValue, key: &str, default: Self) -> JsResult<Self> {
        let value = prop(cx, options, key)?;
        if value.is_undefined() { return Ok(default); }
        match &*cx.to_string(value)? {
            "start" => Ok(Self::Start), "end" => Ok(Self::End),
            "center" => Ok(Self::Center), "nearest" => Ok(Self::Nearest),
            _ => Err(cx.vm.type_error("Unknown scroll alignment")),
        }
    }

    fn delta(self, start: f32, end: f32, port_start: f32, port_end: f32, reverse: bool) -> f32 {
        let (before, after) = (start - port_start, end - port_end);
        match self {
            Self::Start => if reverse { after } else { before },
            Self::End => if reverse { before } else { after },
            Self::Center => (before + after) / 2.,
            Self::Nearest if before < 0. && after < 0. => before.max(after),
            Self::Nearest if before > 0. && after > 0. => before.min(after),
            Self::Nearest => 0.,
        }
    }
}

fn scroll_into_view(cx: &mut JsContext, t: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    use crate::scroll::ScrollMove;
    use makepad_web_css::{Direction, Overflow};
    use ScrollAlignment::{End, Nearest, Start};
    let options = arg(args, 0);
    let (block, inline, nearest_only, smooth) = if options.is_object() {
        let smooth = crate::web_apis::smooth_scroll_requested(cx, options)?;
        let block = ScrollAlignment::option(cx, options, "block", Start)?;
        let container = prop(cx, options, "container")?;
        let nearest_only = if container.is_undefined() { false } else {
            match &*cx.to_string(container)? {
                "all" => false, "nearest" => true, _ => return Err(cx.vm.type_error("Unknown scroll container")),
            }
        };
        (block, ScrollAlignment::option(cx, options, "inline", Nearest)?, nearest_only, smooth)
    } else {
        (if options.is_nullish() || cx.vm.truthy(options) { Start } else { End }, Nearest, false, false)
    };
    with_host(cx, |vm, h| {
        let id = crate::tree_build::layout_id(h.node(vm, t, HostClass::Node)?);
        h.ensure_layout_for_js();
        let tree = &mut h.paint_tree;
        let Some(target) = tree.index_of(id) else { return Ok(JsValue::UNDEFINED) };
        let bounds = tree.nodes[target].border_box;
        let delta = |r: Rect, port: Rect, rtl| Point::new(
            inline.delta(r.x, r.right(), port.x, port.right(), rtl),
            block.delta(r.y, r.bottom(), port.y, port.bottom(), false),
        );
        // Move inside-out, so the next enclosing port sees the target's new position.
        let mut moves = Vec::new();
        let mut include_viewport = true;
        let mut current = target;
        while let Some(parent) = tree.nodes[current].parent {
            if tree.is_viewport_fixed(current) { include_viewport = false; break; }
            current = parent;
            let node = &tree.nodes[parent];
            let style = &node.style.box_style;
            if parent == 0 || !style.is_scroll_container() { continue; }
            let Some(port_id) = node.id else { continue };
            let old = node.scroll_offset;
            let mut port = node.padding_box;
            port.x += old.x;
            port.y += old.y;
            let rect = crate::observers_js::mapped_rect(tree, target, bounds, Some(parent));
            let d = delta(rect, port, node.style.inherited.direction == Direction::Rtl);
            let scrolls = |v| matches!(v, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
            let offset = Point::new(old.x + if scrolls(style.overflow_x) { d.x } else { 0. },
                                    old.y + if scrolls(style.overflow_y) { d.y } else { 0. });
            moves.extend(ScrollMove::apply(tree, Some(port_id), offset));
            if nearest_only { include_viewport = false; break; }
        }
        if include_viewport {
            let rect = tree.bounding_client_rect(id).unwrap_or_default();
            let port = Rect::new(0., 0., tree.viewport.width, tree.viewport.height);
            let rtl = tree.nodes[0].style.inherited.direction == Direction::Rtl;
            let d = delta(rect, port, rtl);
            let old = tree.viewport_scroll;
            moves.extend(ScrollMove::apply(tree, None, Point::new(old.x + d.x, old.y + d.y)));
        }
        let now = h.clock.now();
        for movement in moves { h.finish_scroll(movement, smooth, now); }
        Ok(JsValue::UNDEFINED)
    })
}

// ----- ParentNode, ChildNode and friends -----

/// The DOM standard's "convert nodes into a node": strings become text
/// nodes; more than one node is gathered into a new fragment.
fn nodes_arg(cx: &mut JsContext, a: &[JsValue]) -> JsResult<Option<NodeId>> {
    let mut items = Vec::with_capacity(a.len());
    for &v in a {
        let id = with_host(cx, |vm, h| Ok(h.try_id(vm, v, HostClass::Node)))?;
        items.push(match id { Some(id) => Ok(node_id(id)), None => Err(cx.to_string(v)?.to_string()) });
    }
    with_host(cx, |vm, h| {
        let fresh = items.iter().filter(|i| i.is_err()).count() + usize::from(items.len() > 1);
        if h.page.dom.node_count().saturating_add(fresh) > h.config.max_dom_nodes { return Err(vm.range_error("DOM node limit exceeded")); }
        let nodes: Vec<NodeId> = items.into_iter().map(|i| i.unwrap_or_else(|text| {
            let t = h.page.dom.create_text(&text);
            h.detached_roots.insert(t);
            t
        })).collect();
        if nodes.len() < 2 { return Ok(nodes.first().copied()); }
        let fragment = h.page.dom.create_fragment();
        h.detached_roots.insert(fragment);
        for n in nodes { insert(vm, h, fragment, n, None)?; }
        Ok(Some(fragment))
    })
}

fn parent_child(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let this = with_host(cx, |vm, h| h.node(vm, t, HostClass::Node))?;
    // ChildNode methods skip the siblings that are among the nodes moved.
    // A ChildNode method finds its parent and viable sibling before the
    // nodes are gathered: gathering several moves them, `this` included,
    // into a fragment.
    let child_node = !matches!(op, "append" | "prepend" | "replaceChildren");
    let anchor = with_host(cx, |vm, h| {
        let moving: Vec<NodeId> = a.iter().filter_map(|&v| h.try_id(vm, v, HostClass::Node)).map(node_id).collect();
        let dom = &h.page.dom;
        let viable = |mut at: Option<NodeId>, next: fn(&Dom, NodeId) -> Option<NodeId>| {
            while let Some(n) = at.filter(|n| moving.contains(n)) { at = next(dom, n); }
            at
        };
        Ok(dom.parent(this).map(|parent| (parent, match op {
            "before" => viable(dom.prev_sibling(this), Dom::prev_sibling),
            _ => viable(dom.next_sibling(this), Dom::next_sibling),
        })))
    })?;
    if child_node && anchor.is_none() { return Ok(JsValue::UNDEFINED); }
    let node = nodes_arg(cx, a)?;
    with_host(cx, |vm, h| {
        let dom = &h.page.dom;
        let (parent, before) = match (op, anchor) {
            ("append" | "replaceChildren", _) => (this, None),
            ("prepend", _) => (this, dom.first_child(this)),
            (_, Some((parent, viable))) => {
                let before = if op == "before" { viable.map_or(dom.first_child(parent), |p| dom.next_sibling(p)) } else { viable };
                if op == "replaceWith" && dom.parent(this) == Some(parent) {
                    if let Some(node)=node {crate::dom_bindings::replace(vm,h,parent,node,this)?;}else{detach(h,this);}
                    return Ok(());
                }
                (parent, before)
            }
            _ => return Ok(()),
        };
        if op == "replaceChildren" {
            while let Some(c) = h.page.dom.first_child(parent) { detach(h, c); }
        }
        if let Some(node) = node { insert(vm, h, parent, node, before)?; }
        Ok(())
    })?;
    mutated(cx, JsValue::UNDEFINED)
}

/// Where `insertAdjacent*` puts a node: `(parent, before)`; `None` when
/// the position names a missing parent.
fn adjacent(h: &WebHost, el: NodeId, position: &str) -> Option<Option<(NodeId, Option<NodeId>)>> {
    let dom = &h.page.dom;
    Some(match position.to_ascii_lowercase().as_str() {
        "beforebegin" => dom.parent(el).map(|p| (p, Some(el))),
        "afterbegin" => Some((el, dom.first_child(el))),
        "beforeend" => Some((el, None)),
        "afterend" => dom.parent(el).map(|p| (p, dom.next_sibling(el))),
        _ => return None,
    })
}

fn insert_adjacent(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: &str) -> JsResult<JsValue> {
    let position = cx.to_string(arg(a, 0))?.to_string();
    let text = if kind == "element" { None } else { Some(cx.to_string(arg(a, 1))?.to_string()) };
    let value = with_host(cx, |vm, h| {
        let el = h.node(vm, t, HostClass::Node)?;
        let Some(place) = adjacent(h, el, &position) else {
            return Err(h.dom_exception(vm, "SyntaxError", "Invalid insertAdjacent position"));
        };
        let Some((parent, before)) = place else {
            if kind == "html" { return Err(h.dom_exception(vm, "NoModificationAllowedError", "The element has no parent")); }
            return Ok(JsValue::NULL);
        };
        let node = match kind {
            "element" => h.node(vm, arg(a, 1), HostClass::Node)?,
            "text" => {
                if h.page.dom.node_count() >= h.config.max_dom_nodes { return Err(vm.range_error("DOM node limit exceeded")); }
                let t = h.page.dom.create_text(text.as_deref().unwrap_or(""));
                h.detached_roots.insert(t);
                t
            }
            _ => {
                let context = if parent == el { el } else { parent };
                if h.page.dom.node(context).is_some_and(|n| n.is_document()) {
                    return Err(h.dom_exception(vm, "NoModificationAllowedError", "Cannot insert next to the root"));
                }
                let (tag, ns) = h.page.dom.element_data(context).map(|e| (e.tag.clone(), e.ns)).unwrap_or(("body".into(), Namespace::Html));
                let html = text.as_deref().unwrap_or("");
                let fragment = HtmlParser::parse_fragment_bounded(&mut h.page.dom, &tag, ns, html, h.config.max_dom_nodes)
                    .ok_or_else(|| vm.range_error("DOM node limit exceeded"))?;
                h.detached_roots.insert(fragment);
                upgrade_new(h, fragment);
                fragment
            }
        };
        insert(vm, h, parent, node, before)?;
        h.dirty.hints |= kind == "html";
        Ok(if kind == "element" { arg(a, 1) } else { JsValue::UNDEFINED })
    })?;
    mutated(cx, value)
}

fn attributes(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let name = if op == "toggleAttribute" { Some(cx.to_string(arg(a, 0))?.to_string()) } else { None };
    let force = (op == "toggleAttribute" && a.len() > 1).then(|| cx.vm.truthy(a[1]));
    let value = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let attrs: Vec<(String, String)> = h.page.dom.element_data(n).map(|e| e.attrs.iter().map(|a| (a.name.clone(), a.value.clone())).collect()).unwrap_or_default();
        match op {
            "hasAttributes" => Ok(JsValue::from_bool(!attrs.is_empty())),
            "toggleAttribute" => {
                let raw = name.unwrap_or_default();
                if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || matches!(c, '/' | '>' | '=' | '"' | '\'')) {
                    return Err(h.dom_exception(vm, "InvalidCharacterError", "Invalid attribute name"));
                }
                let key = crate::elem_bindings::attr_name(&h.page.dom, n, &raw);
                let has = h.page.dom.has_attr(n, &key);
                let want = force.unwrap_or(!has);
                if want != has {
                    ce_attr(h, n, &key, want.then_some(""));
                    crate::elem_bindings::changed(h, n, &key);
                }
                Ok(JsValue::from_bool(want))
            }
            _ => {
                let mark = vm.temp_roots.len();
                let mut items=Vec::with_capacity(attrs.len());
                let doc=h.owner_document(n);
                for (key,_) in attrs {
                    let v=if op=="getAttributeNames"{vm.new_string(&key)}else{h.attr_node(vm,doc,Some(n),key)?};
                    vm.temp_roots.push(v);
                    items.push(v);
                }
                let array = JsValue::from_obj(vm.new_array(items));
                vm.temp_roots.truncate(mark);
                Ok(array)
            }
        }
    })?;
    if op == "toggleAttribute" { mutated(cx, value) } else { Ok(value) }
}

// ----- DOMParser and XMLSerializer -----

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    match name {
        "DOMParser" => Some(|cx, _, _| new_plain(cx, "DOMParser")),
        "XMLSerializer" => Some(|cx, _, _| new_plain(cx, "XMLSerializer")),
        _ => None,
    }
}

fn new_plain(cx: &mut JsContext, name: &'static str) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error(&format!("{name} requires new"))); }
    let fallback = with_host(cx, |_, h| Ok(h.protos[name]))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    Ok(JsValue::from_obj(cx.vm.alloc_object(Some(proto), ObjectKind::Ordinary)))
}

fn unescape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.find(';').filter(|&e| e <= 12) else { out.push('&'); rest = &rest[1..]; continue };
        let entity = &rest[1..end];
        let c = match entity {
            "lt" => Some('<'), "gt" => Some('>'), "amp" => Some('&'), "quot" => Some('"'), "apos" => Some('\''),
            _ => entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")).map(|h| u32::from_str_radix(h, 16))
                .or_else(|| entity.strip_prefix('#').map(str::parse::<u32>)).and_then(Result::ok).and_then(char::from_u32),
        };
        match c { Some(c) => { out.push(c); rest = &rest[end + 1..]; } None => { out.push('&'); rest = &rest[1..]; } }
    }
    out.push_str(rest);
    out
}

/// A small XML parser into `doc`: elements, attributes, text, CDATA and
/// comments and processing instructions; declarations are skipped. Element
/// case is kept. Iterative, and bounded by depth and the node limit.
fn parse_xml(dom: &mut Dom, info: &mut crate::documents::Documents, doc: NodeId, src: &str, max_nodes: usize) -> Result<(), String> {
    let mut stack: Vec<(NodeId, String)> = vec![(doc, String::new())];
    let (mut i, mut root_seen) = (0, false);
    let budget = |dom: &Dom| if dom.node_count() >= max_nodes { Err("DOM node limit exceeded".to_string()) } else { Ok(()) };
    let find = |from: usize, pat: &str| src[from..].find(pat).map(|p| from + p).ok_or_else(|| format!("unterminated markup at {from}"));
    while i < src.len() {
        let rest = &src[i..];
        let parent = stack.last().unwrap().0;
        if !rest.starts_with('<') {
            let end = rest.find('<').map_or(src.len(), |p| i + p);
            let text = unescape_xml(&src[i..end]);
            if stack.len() > 1 {
                budget(dom)?;
                let t = dom.create_text(&text);
                dom.append_child(parent, t).map_err(|_| "bad text".to_string())?;
            } else if !text.trim().is_empty() { return Err("text outside the root element".into()); }
            i = end;
        } else if rest.starts_with("<?") {
            let end=find(i+2,"?>")?;
            let instruction=&src[i+2..end];
            let (target,data)=instruction.split_once(|c:char|c.is_ascii_whitespace()).unwrap_or((instruction,""));
            if !(i==0 && target=="xml") {
                if !crate::documents::xml_name(target) || target.eq_ignore_ascii_case("xml"){return Err("invalid processing instruction".into());}
                budget(dom)?;
                let n=dom.create_comment(data.trim_start_matches(|c:char|c.is_ascii_whitespace()));
                info.instructions.insert(n,target.to_owned());
                dom.append_child(parent,n).map_err(|_|"invalid instruction parent".to_owned())?;
            }
            i=end+2;
        }
        else if rest.starts_with("<!--") {
            let end = find(i + 4, "-->")?;
            budget(dom)?;
            let c = dom.create_comment(&src[i + 4..end]);
            dom.append_child(parent, c).map_err(|_| "bad comment".to_string())?;
            i = end + 3;
        } else if rest.starts_with("<![CDATA[") {
            let end = find(i + 9, "]]>")?;
            if stack.len() == 1 { return Err("CDATA outside the root element".into()); }
            budget(dom)?;
            let t = dom.create_text(&src[i + 9..end]);
            info.cdata.insert(t);
            dom.append_child(parent, t).map_err(|_| "bad text".to_string())?;
            i = end + 3;
        } else if rest.starts_with("<!") { i = find(i, ">")? + 1; }
        else if let Some(close) = rest.strip_prefix("</") {
            let end = find(i, ">")?;
            let name = close[..end - i - 2].trim();
            if stack.len() < 2 || stack.last().unwrap().1 != name { return Err(format!("mismatched end tag </{name}>")); }
            stack.pop();
            i = end + 1;
        } else {
            let end_name = rest[1..].find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>').map_or(rest.len(), |p| p + 1);
            let name = rest[1..end_name].to_string();
            if name.is_empty() || name.contains(|c: char| c.is_whitespace() || matches!(c, '=' | '"' | '\'' | '<')) { return Err("bad tag name".into()); }
            let mut j = i + end_name;
            let mut attrs = Vec::new();
            let self_closing = loop {
                // XML `S` is ASCII whitespace only; anything else is not skipped.
                while src[j..].starts_with(|c: char| c.is_ascii_whitespace()) { j += 1; }
                if src[j..].starts_with("/>") { j += 2; break true; }
                if src[j..].starts_with('>') { j += 1; break false; }
                let eq = find(j, "=")?;
                let key = src[j..eq].trim().to_string();
                let q = src[eq + 1..].trim_start();
                let start = src.len() - q.len();
                let Some(quote) = q.chars().next().filter(|c| matches!(c, '"' | '\'')) else { return Err("unquoted attribute".into()) };
                let close = find(start + 1, &quote.to_string())?;
                attrs.push((key, unescape_xml(&src[start + 1..close])));
                j = close + 1;
            };
            if stack.len() > MAX_TREE_DEPTH { return Err("XML nesting limit exceeded".into()); }
            if stack.len() == 1 {
                if root_seen { return Err("more than one root element".into()); }
                root_seen = true;
            }
            let (prefix,local)=name.split_once(':').map_or((None,name.as_str()),|(p,l)|(Some(p),l));
            let decl=prefix.map_or_else(||"xmlns".into(),|p|format!("xmlns:{p}"));
            let uri=attrs.iter().find(|(k,_)|*k==decl).map(|(_,v)|v.as_str())
                .or_else(||std::iter::once(parent).chain(dom.ancestors(parent)).find_map(|el|dom.get_attr(el,&decl)))
                .unwrap_or(if prefix==Some("xml") {"http://www.w3.org/XML/1998/namespace"}else{""}).to_owned();
            let ns = match uri.as_str() {
                "http://www.w3.org/1999/xhtml" => Namespace::Html,
                "http://www.w3.org/1998/Math/MathML" => Namespace::MathMl,
                _ => Namespace::Svg,
            };
            budget(dom)?;
            let el = dom.create_element(ns,local);
            info.names.insert(el,(uri,prefix.map(str::to_owned)));
            for (k, v) in &attrs { dom.set_attr(el, k, v); }
            dom.append_child(parent, el).map_err(|_| "bad element".to_string())?;
            if !self_closing { stack.push((el, name)); }
            i = j;
        }
    }
    if stack.len() != 1 || !root_seen { return Err("unclosed or missing root element".into()); }
    Ok(())
}

fn parse_from_string(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let source = cx.to_string(arg(a, 0))?.to_string();
    let mime = cx.to_string(arg(a, 1))?.to_string();
    with_host(cx, |vm, h| {
        let xml = match mime.as_str() {
            "text/html" => false,
            "image/svg+xml" | "application/xml" | "text/xml" | "application/xhtml+xml" => true,
            _ => return Err(vm.type_error("DOMParser: unsupported type")),
        };
        if h.page.dom.node_count() >= h.config.max_dom_nodes { return Err(vm.range_error("DOM node limit exceeded")); }
        let max = h.config.max_dom_nodes;
        let dom = &mut h.page.dom;
        let doc = dom.create_document();
        h.detached_roots.insert(doc);
        h.documents.urls.insert(doc,h.page.url.clone());
        if xml { h.documents.xml.insert(doc); h.documents.xml_documents.insert(doc); h.documents.types.insert(doc,mime); }
        if !xml {
            let mut parser = HtmlParser::new(doc);
            parser.set_scripting(false);
            parser.set_max_nodes(Some(max));
            parser.feed(&source);
            parser.set_eof();
            loop {
                match parser.step(dom) {
                    ParseStep::ExecuteScript(_) => parser.script_done(),
                    ParseStep::Done | ParseStep::NeedInput => break,
                }
            }
        } else if let Err(message) = parse_xml(dom, &mut h.documents, doc, &source, max) {
            let freed=dom.descendants(doc).collect();
            h.documents.prune(&freed);
            while let Some(c) = dom.first_child(doc) { dom.detach(c); dom.free_subtree(c); }
            let error = dom.create_element(Namespace::Html, "parsererror");
            let text = dom.create_text(&message);
            let _ = dom.append_child(error, text);
            let _ = dom.append_child(doc, error);
        }
        Ok(h.wrap_node(vm, doc))
    })
}

fn serialize_to_string(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, arg(a, 0), HostClass::Node)?;
        let dom = &h.page.dom;
        let doc_like = dom.node(n).is_some_and(|x| x.is_document() || x.is_fragment());
        Ok(vm.new_string(&if doc_like { dom.serialize_children(n) } else { dom.serialize_html(n) }))
    })
}

// ----- el.style -----

/// The CSS property a `CSSStyleDeclaration` key names: `cssFloat`, a
/// camelCase name (`webkit`/`Webkit` prefixes included) or a dashed one.
/// Custom properties and the cascade's internal longhands are not keys.
fn css_name(key: &str) -> Option<String> {
    if key == "cssFloat" { return Some("float".into()); }
    if key.is_empty() || key.starts_with("--") || !key.is_ascii() { return None; }
    let mut name = String::with_capacity(key.len() + 4);
    for c in key.chars() {
        if c.is_ascii_uppercase() { name.push('-'); name.push(c.to_ascii_lowercase()); } else { name.push(c); }
    }
    if let Some(rest) = name.strip_prefix("webkit-") { name = format!("-webkit-{rest}"); }
    let internal = matches!(name.as_str(), "border-spacing-h" | "border-spacing-v");
    (!internal && !name.starts_with("--") && is_supported_property(&name)).then_some(name)
}

pub(crate) fn build_style_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.alloc_object(None, ObjectKind::Ordinary);
    method(vm, handler, "get", 3, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if a[1].is_symbol() || cx.vm.has_property(target, key) { return cx.get_prop(target, key, a[2]); }
        let name = cx.to_string(a[1])?;
        if let Ok(i) = name.parse::<u32>() { return crate::cssom_js::declared_at(cx, a[0], i); }
        match css_name(&name) {
            Some(css) => crate::elem_bindings::css(cx, a[0], &css, None, "get", ""),
            None => Ok(JsValue::UNDEFINED),
        }
    });
    method(vm, handler, "set", 4, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?;
            if let Some(css) = css_name(&name).filter(|_| &*name != "cssText") {
                let value = if a[2].is_nullish() { String::new() } else { cx.to_string(a[2])?.to_string() };
                crate::elem_bindings::css(cx, a[0], &css, Some(&value), "set", "")?;
                return Ok(JsValue::TRUE);
            }
        }
        cx.set_prop(target, key, a[2], a[3]).map(JsValue::from_bool)
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        if !a[1].is_symbol() && css_name(&cx.to_string(a[1])?).is_some() { return Ok(JsValue::TRUE); }
        let key = cx.to_property_key(a[1])?;
        cx.mop_has(a[0].as_obj().unwrap(), key).map(JsValue::from_bool)
    });
    handler
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let (d, e, f) = (h.protos["Document"], h.protos["Element"], h.protos["DocumentFragment"]);
    for p in [d, e, f] {
        method(vm, p, "append", 0, |cx, t, a| parent_child(cx, t, a, "append"));
        method(vm, p, "prepend", 0, |cx, t, a| parent_child(cx, t, a, "prepend"));
        method(vm, p, "replaceChildren", 0, |cx, t, a| parent_child(cx, t, a, "replaceChildren"));
    }
    for p in [e, h.protos["Text"], h.protos["Comment"]] {
        method(vm, p, "before", 0, |cx, t, a| parent_child(cx, t, a, "before"));
        method(vm, p, "after", 0, |cx, t, a| parent_child(cx, t, a, "after"));
        method(vm, p, "replaceWith", 0, |cx, t, a| parent_child(cx, t, a, "replaceWith"));
    }
    method(vm, e, "insertAdjacentHTML", 2, |cx, t, a| insert_adjacent(cx, t, a, "html"));
    method(vm, e, "insertAdjacentElement", 2, |cx, t, a| insert_adjacent(cx, t, a, "element"));
    method(vm, e, "insertAdjacentText", 2, |cx, t, a| insert_adjacent(cx, t, a, "text"));
    method(vm, e, "toggleAttribute", 1, |cx, t, a| attributes(cx, t, a, "toggleAttribute"));
    method(vm, e, "getAttributeNames", 0, |cx, t, a| attributes(cx, t, a, "getAttributeNames"));
    method(vm, e, "hasAttributes", 0, |cx, t, a| attributes(cx, t, a, "hasAttributes"));
    accessor(vm, e, "attributes", Some(|cx, t, a| attributes(cx, t, a, "attributes")), None);
    accessor(vm, e, "namespaceURI", Some(|cx, t, _| with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let uri = h.page.dom.element_data(n).map(|el|h.element_namespace(n,el.ns).0).unwrap_or("");
        Ok(if uri.is_empty(){JsValue::NULL}else{vm.new_string(uri)})
    })), None);
    method(vm, e, "scrollIntoView", 0, scroll_into_view);
    method(vm, h.protos["DOMParser"], "parseFromString", 2, parse_from_string);
    method(vm, h.protos["XMLSerializer"], "serializeToString", 1, serialize_to_string);
    let _ = own;
}
