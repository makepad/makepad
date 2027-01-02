//! The DOM conveniences frameworks lean on: `ParentNode` and `ChildNode`
//! insertion, `insertAdjacent*`, attribute helpers, `DOMParser` and
//! `XMLSerializer`, and the Proxy handler behind `el.style`, which reads and
//! writes every property the cascade supports.
use crate::custom_elements_js::{mutated, upgrade_new};
use crate::dom_bindings::{detach, insert, require_args};
use crate::js_host::{accessor, arg, field, method, own, prop, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost};
use crate::shadow_js::node_id;
use makepad_compact_str::CompactStr;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, NativeCallback, ObjId, PropFlags};
use makepad_web_dom::{AttrNamespace, Dom, HtmlParser, Namespace, NodeId, ParseStep, MAX_TREE_DEPTH, XML_NAMESPACE};
use std::borrow::Cow;

use crate::cssom_runtime::ScrollAlign;

fn scroll_align_option(cx: &mut JsContext, options: JsValue, key: &str, default: ScrollAlign) -> JsResult<ScrollAlign> {
    let value = prop(cx, options, key)?;
    if value.is_undefined() { return Ok(default); }
    match &*cx.to_string(value)? {
        "start" => Ok(ScrollAlign::Start), "end" => Ok(ScrollAlign::End),
        "center" => Ok(ScrollAlign::Center), "nearest" => Ok(ScrollAlign::Nearest),
        _ => Err(cx.vm.type_error("Unknown scroll alignment")),
    }
}

fn scroll_into_view(cx: &mut JsContext, t: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    use ScrollAlign::{End, Nearest, Start};
    let options = arg(args, 0);
    let (block, inline, nearest_only, behavior) = if options.is_object() {
        let behavior = crate::web_apis::smooth_scroll_requested(cx, options)?;
        let block = scroll_align_option(cx, options, "block", Start)?;
        let container = prop(cx, options, "container")?;
        let nearest_only = if container.is_undefined() { false } else {
            match &*cx.to_string(container)? {
                "all" => false, "nearest" => true, _ => return Err(cx.vm.type_error("Unknown scroll container")),
            }
        };
        (block, scroll_align_option(cx, options, "inline", Nearest)?, nearest_only, behavior)
    } else {
        (if options.is_nullish() || cx.vm.truthy(options) { Start } else { End }, Nearest, false, None)
    };
    crate::scroll::scroll_promise(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if options.is_undefined() { crate::cssom_runtime::show_target(h, n, None); } else {
            crate::cssom_runtime::scroll_node_into_view(h, n, block, inline, nearest_only, behavior, false);
        }
        Ok(())
    })
}

// ----- ParentNode, ChildNode and friends -----

/// The DOM standard's "convert nodes into a node": strings become text
/// nodes; more than one node is gathered into a new fragment. Both belong to `context`'s document.
fn nodes_arg(cx: &mut JsContext, context: NodeId, a: &[JsValue]) -> JsResult<Option<NodeId>> {
    let mut items = Vec::with_capacity(a.len());
    for &v in a {
        let (vm, h) = host_parts(cx)?;
        let id = h.try_id(vm, v, HostClass::Node);
        items.push(match id { Some(id) => Ok(node_id(id)), None => Err(cx.to_string(v)?) });
    }
    crate::dom_bindings::maybe_reap_dom(cx, items.len() + 1)?;
    let (vm, h) = host_parts(cx)?;
    let fresh = items.iter().filter(|i| i.is_err()).count() + usize::from(items.len() > 1);
    if h.page.dom.node_count().saturating_add(fresh) > h.config.max_dom_nodes { return Err(vm.range_error("DOM node limit exceeded")); }
    let owner = h.owner_document(context);
    let nodes: Vec<NodeId> = items.into_iter().map(|i| i.unwrap_or_else(|text| {
        let t = h.page.dom.create_text(&text);
        h.own_detached(t, owner);
        t
    })).collect();
    if nodes.len() < 2 { return Ok(nodes.first().copied()); }
    let fragment = h.page.dom.create_fragment();
    h.own_detached(fragment, owner);
    for n in nodes { insert(vm, h, fragment, n, None)?; }
    Ok(Some(fragment))
}

fn parent_child(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let (vm, h, this) = node_parts(cx, t)?;
    let dom = &h.page.dom;
    // ChildNode finds its parent and viable sibling before conversion can
    // run script or move any of the arguments (including this) into a fragment.
    let (parent, anchor) = match op {
        "append" | "prepend" | "replaceChildren" => (this, None),
        _ => {
            let Some(parent) = dom.parent(this) else { return Ok(JsValue::UNDEFINED) };
            let next = if op == "before" { Dom::prev_sibling } else { Dom::next_sibling };
            let mut at = next(dom, this);
            if let (Some(n), [v]) = (at, a) {
                if h.try_id(vm, *v, HostClass::Node).map(node_id) == Some(n) {
                    at = next(dom, n);
                }
            } else if at.is_some() && !a.is_empty() {
                let moving: std::collections::HashSet<_> = a.iter()
                    .filter_map(|&v| h.try_id(vm, v, HostClass::Node).map(node_id))
                    .collect();
                while let Some(n) = at.filter(|n| moving.contains(n)) { at = next(dom, n); }
            }
            (parent, at)
        }
    };
    let node = nodes_arg(cx, this, a)?;
    let (vm, h) = host_parts(cx)?;
    let dom = &h.page.dom;
    match op {
        "replaceChildren" => {
            crate::dom_bindings::replace_all_nodes(vm, h, parent, node, true)?;
        }
        "replaceWith" if dom.parent(this) == Some(parent) => {
            if let Some(node) = node {
                crate::dom_bindings::replace(vm, h, parent, node, this)?;
            } else {
                detach(h, this);
            }
        }
        _ => {
            let before = match op {
                "prepend" => dom.first_child(parent),
                "before" => anchor.map_or_else(|| dom.first_child(parent), |n| dom.next_sibling(n)),
                _ => anchor,
            };
            if let Some(node) = node { insert(vm, h, parent, node, before)?; }
        }
    }
    mutated(cx, JsValue::UNDEFINED)
}

/// Parse markup into a fresh root that can be inserted or replaced.
fn insertion_fragment(vm: &mut Vm, h: &mut WebHost, context: NodeId, html: &str) -> JsResult<NodeId> {
    let doc = h.owner_document(context);
    let fragment = crate::dom_bindings::parse_fragment(vm, h, Some(context), doc, html)?;
    h.own_detached(fragment, doc);
    upgrade_new(h, fragment);
    Ok(fragment)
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
    require_args(cx, a, 2)?;
    let position = cx.to_string(arg(a, 0))?;
    let markup = if kind == "html" { Some(crate::trusted_types_js::verify_html(cx, arg(a, 1), "Element insertAdjacentHTML")?) } else { None };
    let plain = if kind == "text" { Some(cx.to_string(arg(a, 1))?) } else { None };
    let text = markup.as_deref().or(plain.as_deref());
    if let Some(text) = text {
        crate::dom_bindings::maybe_reap_dom(cx, if kind == "html" { crate::dom_bindings::markup_nodes(text) } else { 1 })?;
    }
    let value = with_dom_node(cx, t, |vm, h, el| {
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
                let t = h.page.dom.create_text(text.unwrap_or(""));
                h.own_detached(t, h.owner_document(el));
                t
            }
            _ => {
                if h.page.dom.node(parent).is_some_and(|n| n.is_document()) {
                    return Err(h.dom_exception(vm, "NoModificationAllowedError", "Cannot insert next to the root"));
                }
                insertion_fragment(vm, h, parent, text.unwrap_or(""))?
            }
        };
        insert(vm, h, parent, node, before)?;
        Ok(if kind == "element" { arg(a, 1) } else { JsValue::UNDEFINED })
    })?;
    mutated(cx, value)
}

/// `appendHTMLUnsafe`, `prependHTMLUnsafe`, `beforeHTMLUnsafe`, `afterHTMLUnsafe` and
/// `replaceWithHTMLUnsafe`: `setHTMLUnsafe` parsing, placed beside or inside the node.
fn html_unsafe(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let html = crate::trusted_types_js::verify_html(cx, arg(a, 0), &format!("Element {op}"))?;
    crate::dom_bindings::maybe_reap_dom(cx, crate::dom_bindings::markup_nodes(&html))?;
    let value = with_dom_node(cx, t, |vm, h, el| {
        let inside = matches!(op, "appendHTMLUnsafe" | "prependHTMLUnsafe");
        let (parent, context) = if inside {
            let context = h.page.dom.shadow_host(el).unwrap_or(el);
            (h.page.dom.template_content(el).unwrap_or(el), context)
        } else {
            let Some(parent) = h.page.dom.parent(el) else { return Ok(JsValue::UNDEFINED) };
            if h.page.dom.node(parent).is_some_and(|n| n.is_document()) {
                return Err(h.dom_exception(vm, "NoModificationAllowedError", "Cannot insert next to the root"));
            }
            (parent, h.page.dom.shadow_host(parent).unwrap_or(parent))
        };
        let fragment = insertion_fragment(vm, h, context, &html)?;
        let added: Vec<NodeId> = h.page.dom.children(fragment).collect();
        match op {
            "replaceWithHTMLUnsafe" => {
                crate::dom_replace::replace_markup(vm, h, parent, fragment, el)?;
            }
            _ => {
                let before = match op {
                    "appendHTMLUnsafe" => None,
                    "prependHTMLUnsafe" => h.page.dom.first_child(parent),
                    "beforeHTMLUnsafe" => Some(el),
                    _ => h.page.dom.next_sibling(el),
                };
                insert(vm, h, parent, fragment, before)?;
            }
        }
        for node in added {
            for shadow in crate::dom_bindings::attach_declarative_shadows_in(h, node) {
                upgrade_new(h, shadow);
            }
        }
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, value)
}

/// The `streamHTMLUnsafe` writable around the native parser. Its sink holds `node`, so the
/// subtree the parser writes into stays alive.
const HTML_STREAM: &str = "(function (node, id, write, close) { \
return new WritableStream({ write(chunk) { write(id, chunk, node); }, \
close() { close(id, false, node); }, abort() { close(id, true, node); } }); })";

pub(crate) fn fragment_runs_scripts(cx: &mut JsContext, options: JsValue) -> JsResult<bool> {
    if !options.is_object() { return Ok(false); }
    let value = prop(cx, options, "runScripts")?;
    if !cx.vm.truthy(value) { return Ok(false); }
    // Never opt into execution if the caller relies on a filter we cannot apply.
    if !prop(cx, options, "sanitizer")?.is_undefined() {
        let (vm, h) = host_parts(cx)?;
        return Err(h.dom_exception(vm, "NotSupportedError", "Cannot run scripts with an unsupported sanitizer"));
    }
    Ok(true)
}

/// `streamHTMLUnsafe` and its append, prepend, before, after and replaceWith forms: a
/// writable whose chunks are parsed straight into their place as they arrive.
fn stream_html(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let run_scripts = fragment_runs_scripts(cx, arg(a, 0))?;
    let id = with_dom_node(cx, t, |vm, h, el| {
        let content = h.page.dom.template_content(el).unwrap_or(el);
        let (parent, before) = match op {
            "streamHTMLUnsafe" => {
                crate::dom_replace::replace_all_nodes(vm, h, content, None, false)?;
                (content, None)
            }
            "streamAppendHTMLUnsafe" => (content, None),
            "streamPrependHTMLUnsafe" => (content, h.page.dom.first_child(content)),
            _ => {
                let parent = h.page.dom.parent(el)
                    .filter(|&p| !h.page.dom.node(p).is_some_and(|n| n.is_document()));
                let Some(parent) = parent else {
                    return Err(h.dom_exception(vm, "NoModificationAllowedError", "Cannot insert next to the root"));
                };
                let before = match op {
                    "streamBeforeHTMLUnsafe" => Some(el),
                    _ => h.page.dom.next_sibling(el),
                };
                if op == "streamReplaceWithHTMLUnsafe" {
                    let empty = h.page.dom.create_fragment();
                    crate::dom_replace::replace_markup(vm, h, parent, empty, el)?;
                    h.page.dom.free_subtree(empty);
                }
                (parent, before)
            }
        };
        let context = if matches!(op, "streamHTMLUnsafe" | "streamAppendHTMLUnsafe" | "streamPrependHTMLUnsafe") {
            h.page.dom.shadow_host(el).unwrap_or(el)
        } else {
            h.page.dom.shadow_host(parent).unwrap_or(parent)
        };
        let (tag, ns) = h.page.dom.element_data(context).map(|e| (e.tag.clone(), e.ns))
            .unwrap_or_else(|| ("body".into(), Namespace::Html));
        let (mut parser, holder, context) = HtmlParser::stream_fragment(&mut h.page.dom, &tag, ns, parent, before);
        parser.set_max_nodes(Some(h.config.max_dom_nodes));
        h.documents.next_html_stream += 1;
        let id = h.documents.next_html_stream;
        let stream = crate::documents::HtmlStream { parser, holder, context, target: parent, run_scripts };
        h.documents.html_streams.insert(id, stream);
        Ok(id)
    })?;
    mutated(cx, JsValue::UNDEFINED)?;
    let write = cx.vm.new_native_fn("write", 2, write_html_stream, false);
    let close = cx.vm.new_native_fn("close", 2, close_html_stream, false);
    let factory = crate::cache_js::compile_function(cx, HTML_STREAM, "<html-stream>")?;
    let args = [t, JsValue::from_f64(f64::from(id)), JsValue::from_obj(write), JsValue::from_obj(close)];
    cx.call(JsValue::from_obj(factory), JsValue::UNDEFINED, &args)
}

fn write_html_stream(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = cx.to_number(arg(a, 0))? as u32;
    let html = crate::trusted_types_js::verify_html(cx, arg(a, 1), "Element streamHTMLUnsafe")?;
    with_host(cx, |vm, h| {
        let Some(mut stream) = h.documents.html_streams.remove(&id) else { return Ok(()) };
        stream.parser.feed(&html);
        step_html_stream(h, &mut stream);
        if stream.parser.node_limit_exceeded() {
            stream.parser.end_stream(&mut h.page.dom, stream.holder, stream.context);
            return Err(vm.range_error("DOM node limit exceeded"));
        }
        h.documents.html_streams.insert(id, stream);
        Ok(())
    })?;
    mutated(cx, JsValue::UNDEFINED)
}

fn close_html_stream(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = cx.to_number(arg(a, 0))? as u32;
    let abort = cx.vm.truthy(arg(a, 1));
    with_host(cx, |_, h| {
        let Some(mut stream) = h.documents.html_streams.remove(&id) else { return Ok(()) };
        if !abort {
            stream.parser.set_eof();
            step_html_stream(h, &mut stream);
        }
        stream.parser.end_stream(&mut h.page.dom, stream.holder, stream.context);
        Ok(())
    })?;
    mutated(cx, JsValue::UNDEFINED)
}

/// Parses as far as the stream's input reaches.
fn step_html_stream(h: &mut WebHost, stream: &mut crate::documents::HtmlStream) {
    while let ParseStep::ExecuteScript(script) = stream.parser.step(&mut h.page.dom) {
        if stream.run_scripts {
            h.page.dom.set_script_flags(script, false, false);
            crate::scripts::script_connected(h, script);
        } else {
            h.page.dom.set_script_flags(script, true, true);
        }
    }
    note_instructions(h, stream.parser.take_processing_instructions());
    upgrade_new(h, stream.target);
}

fn attributes(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    if op == "toggleAttribute" { require_args(cx, a, 1)?; }
    let name = if op == "toggleAttribute" { Some(cx.to_string(arg(a, 0))?) } else { None };
    let force = (op == "toggleAttribute" && a.len() > 1).then(|| cx.vm.truthy(a[1]));
    let value = with_dom_node(cx, t, |vm, h, n| {
        match op {
            "hasAttributes" => Ok(JsValue::from_bool(h.attrs.iter(&h.page.dom, n).len() != 0)),
            "toggleAttribute" => {
                let raw = name.as_deref().unwrap_or("");
                if !crate::attributes::valid_attr_name(raw) {
                    return Err(h.dom_exception(vm, "InvalidCharacterError", "Invalid attribute name"));
                }
                let has = h.get_attr_qualified(n, raw).is_some();
                let want = force.unwrap_or(!has);
                if want != has {
                    if want { h.set_attr_qualified(vm, n, raw, "")?; }
                    else { h.remove_attr_qualified(n, raw); }
                }
                Ok(JsValue::from_bool(want))
            }
            "getAttributeNames" => {
                let attrs = h.attrs.iter(&h.page.dom, n);
                let mark = vm.temp_roots.len();
                let mut items = Vec::with_capacity(attrs.len());
                for attr in attrs {
                    let v = vm.new_string(&attr.qualified_name());
                    vm.temp_roots.push(v);
                    items.push(v);
                }
                let array = JsValue::from_obj(vm.new_array(items));
                vm.temp_roots.truncate(mark);
                Ok(array)
            }
            _ => crate::attributes::build_named_node_map(vm, h, n),
        }
    })?;
    if op == "toggleAttribute" { mutated(cx, value) } else { Ok(value) }
}

// ----- DOMParser and XMLSerializer -----

pub(crate) fn new_plain(cx: &mut JsContext, name: &'static str) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error(&format!("{name} requires new"))); }
    let fallback = with_host(cx, |vm, h| Ok(h.proto(vm, name)))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    let obj = with_host(cx, |vm, h| {
        // The instance remembers its relevant realm, whose document a parse takes its URL from.
        let class = vm.find_host_class(name).unwrap_or_else(|| vm.register_host_class(name));
        let realm = vm.current_realm();
        let obj = vm.alloc_host_object(Some(proto), class, 0, vec![JsValue::number(f64::from(realm.0))]);
        crate::frames::anchor_realm(vm, h, obj, realm);
        Ok(obj)
    })?;
    Ok(JsValue::from_obj(obj))
}

/// XML 1.0: every ampersand starts a reference. Leave unknown names and
/// numeric references outside the decoder's range intact.
fn xml_text(s: &str) -> Option<Cow<'_, str>> {
    let Some((head, tail)) = s.split_once('&') else { return Some(Cow::Borrowed(s)) };
    let mut out = String::with_capacity(s.len());
    out.push_str(head);
    for part in tail.split('&') {
        let (entity, text) = part.split_once(';')?;
        let decoded = match entity {
            "lt" => Some('<'), "gt" => Some('>'), "amp" => Some('&'), "quot" => Some('"'), "apos" => Some('\''),
            _ if entity.starts_with('#') => {
                let (digits, radix) = entity.strip_prefix("#x").map_or((&entity[1..], 10), |hex| (hex, 16));
                if digits.is_empty() || !digits.bytes().all(|b| (b as char).is_digit(radix)) { return None; }
                if entity.len() <= 11 {
                    u32::from_str_radix(digits, radix).ok().and_then(char::from_u32)
                } else {
                    None
                }
            }
            _ if makepad_web_dom::is_valid_xml_name(entity) => None,
            _ => return None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
        } else {
            out.push('&');
            out.push_str(entity);
            out.push(';');
        }
        out.push_str(text);
    }
    Some(Cow::Owned(out))
}

/// The name, public id and system id of the `<!DOCTYPE ...>` that starts `src`,
/// and its length. The internal subset is skipped whole.
fn xml_doctype(src: &str) -> Option<([&str; 3], usize)> {
    let space = |c: char| c.is_ascii_whitespace();
    let quoted = |text: &'_ str| -> Option<usize> {
        let quote = text.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        Some(text[1..].find(quote)? + 2)
    };
    let mut rest = src.strip_prefix("<!DOCTYPE")?.trim_start_matches(space);
    let end = rest.find(|c: char| space(c) || matches!(c, '[' | '>'))?;
    let mut ids = [&rest[..end], "", ""];
    rest = rest[end..].trim_start_matches(space);
    let slots: &[usize] = if rest.starts_with("PUBLIC") { &[1, 2] } else if rest.starts_with("SYSTEM") { &[2] } else { &[] };
    if !slots.is_empty() {
        rest = &rest[6..];
        for &slot in slots {
            rest = rest.trim_start_matches(space);
            let length = quoted(rest)?;
            ids[slot] = &rest[1..length - 1];
            rest = &rest[length..];
        }
        rest = rest.trim_start_matches(space);
    }
    if rest.starts_with('[') {
        let mut at = 1;
        loop {
            let tail = rest.get(at..)?;
            at += if tail.starts_with("<!--") { tail.find("-->")? + 3 }
                else if tail.starts_with(['"', '\'']) { quoted(tail)? }
                else if tail.starts_with(']') { break }
                else { tail.chars().next()?.len_utf8() };
        }
        rest = rest[at + 1..].trim_start_matches(space);
    }
    rest = rest.strip_prefix('>')?;
    (!ids[0].is_empty()).then_some((ids, src.len() - rest.len()))
}

/// A small XML parser into `doc`: elements, attributes, text, CDATA and
/// comments, processing instructions and the DOCTYPE. Element
/// case is kept. Iterative, and bounded by depth and the node limit.
pub(crate) fn parse_xml(dom: &mut Dom, info: &mut crate::documents::Documents, attributes: &mut crate::attributes::Attributes,
    doc: NodeId, src: &str, max_nodes: usize) -> Result<(), String> {
    // Keep only declarations in scope. A closing tag restores the previous
    // bindings, including the default namespace, without walking the DOM.
    let mut declarations: Vec<(&str, Cow<'_, str>)> = Vec::new();
    let mut stack = vec![(doc, "", 0)];
    let (mut i, mut root_seen) = (0, false);
    let budget = |dom: &Dom| if dom.node_count() >= max_nodes { Err("DOM node limit exceeded".to_string()) } else { Ok(()) };
    let find = |from: usize, pat: &str| src[from..].find(pat).map(|p| from + p).ok_or_else(|| format!("unterminated markup at {from}"));
    while i < src.len() {
        let rest = &src[i..];
        let parent = stack.last().unwrap().0;
        if !rest.starts_with('<') {
            let end = rest.find('<').map_or(src.len(), |p| i + p);
            let text = xml_text(&src[i..end]).ok_or_else(|| format!("malformed reference at {i}"))?;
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
                if !makepad_web_dom::is_valid_xml_name(target) || target.eq_ignore_ascii_case("xml"){return Err("invalid processing instruction".into());}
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
        } else if rest.starts_with("<!DOCTYPE") {
            if stack.len() != 1 || root_seen { return Err("misplaced DOCTYPE".into()); }
            let ([name, public_id, system_id], length) = xml_doctype(rest).ok_or("malformed DOCTYPE")?;
            budget(dom)?;
            let d = dom.create_doctype(name, public_id, system_id);
            dom.append_child(parent, d).map_err(|_| "more than one DOCTYPE".to_string())?;
            i += length;
        } else if rest.starts_with("<!") { return Err("unexpected declaration".into()); }
        else if let Some(close) = rest.strip_prefix("</") {
            let end = find(i, ">")?;
            let name = close[..end - i - 2].trim();
            if stack.len() < 2 || stack.last().unwrap().1 != name { return Err(format!("mismatched end tag </{name}>")); }
            declarations.truncate(stack.pop().unwrap().2);
            i = end + 1;
        } else {
            let end_name = rest[1..].find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>').map_or(rest.len(), |p| p + 1);
            let name = &rest[1..end_name];
            if name.is_empty() || name.contains(|c: char| c.is_whitespace() || matches!(c, '=' | '"' | '\'' | '<')) { return Err("bad tag name".into()); }
            let mut j = i + end_name;
            let mut attrs = Vec::new();
            let self_closing = loop {
                // XML `S` is ASCII whitespace only; anything else is not skipped.
                while src[j..].starts_with(|c: char| c.is_ascii_whitespace()) { j += 1; }
                if src[j..].starts_with("/>") { j += 2; break true; }
                if src[j..].starts_with('>') { j += 1; break false; }
                let eq = find(j, "=")?;
                let key = src[j..eq].trim();
                let q = src[eq + 1..].trim_start();
                let start = src.len() - q.len();
                let Some(quote) = q.chars().next().filter(|c| matches!(c, '"' | '\'')) else { return Err("unquoted attribute".into()) };
                let close = src[start + 1..].find(quote).map(|p| start + 1 + p)
                    .ok_or_else(|| format!("unterminated markup at {}", start + 1))?;
                let value = xml_text(&src[start + 1..close])
                    .ok_or_else(|| format!("malformed reference at {start}"))?;
                attrs.push((key, value));
                j = close + 1;
            };
            if stack.len() > MAX_TREE_DEPTH { return Err("XML nesting limit exceeded".into()); }
            if stack.len() == 1 {
                if root_seen { return Err("more than one root element".into()); }
                root_seen = true;
            }
            let (prefix, local) = name.split_once(':').map_or((None, name), |(p, l)| (Some(p), l));
            // Declarations apply to every name in the tag, even those before them.
            let watermark = declarations.len();
            declarations.extend(attrs.iter().filter(|(k, _)| *k == "xmlns" || k.starts_with("xmlns:")).cloned());
            let resolve = |prefix: Option<&str>| match prefix {
                Some("xml") => Some(XML_NAMESPACE),
                Some("xmlns") => Some(makepad_web_dom::XMLNS_NAMESPACE),
                _ => declarations.iter().rev().find_map(|(key, value)| {
                    (key.strip_prefix("xmlns:") == prefix).then_some(value.as_ref())
                }),
            };
            budget(dom)?;
            let el = info.create_element(dom, resolve(prefix).unwrap_or(""), prefix, local);
            let mut extended = Vec::new();
            for (key, value) in attrs {
                let (prefix, local) = key.split_once(':').map_or((None, key), |(p, l)| (Some(p), l));
                // The default namespace never applies to unprefixed attributes.
                let uri = if key == "xmlns" { Some(makepad_web_dom::XMLNS_NAMESPACE) } else { prefix.and_then(|p| resolve(Some(p))) };
                let ns = match uri {
                    Some(makepad_web_dom::XMLNS_NAMESPACE) => AttrNamespace::Xmlns,
                    Some(XML_NAMESPACE) => AttrNamespace::Xml,
                    Some(makepad_web_dom::XLINK_NAMESPACE) => AttrNamespace::XLink,
                    Some(uri) => {
                        let index = dom.element_data(el).unwrap().attrs.len() + extended.len();
                        extended.push((index, crate::attributes::NsAttr {
                            ns: Some(uri.to_owned()), prefix: prefix.map(str::to_owned), local_name: local.to_owned(),
                            value: value.into_owned(), node: None,
                        }));
                        continue;
                    }
                    None => AttrNamespace::None,
                };
                dom.set_attr_ns(el, ns, key, &value);
            }
            if !extended.is_empty() {
                let list = attributes.ensure_list(dom, el);
                for (i, attr) in extended { list.insert(i, attr); }
            }
            if self_closing { declarations.truncate(watermark); }
            dom.append_child(parent, el).map_err(|_| "bad element".to_string())?;
            if !self_closing { stack.push((dom.template_content(el).unwrap_or(el), name, watermark)); }
            i = j;
        }
    }
    if stack.len() != 1 || !root_seen { return Err("unclosed or missing root element".into()); }
    Ok(())
}

fn parse_from_string(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let realm = with_host(cx, |vm, _| {
        let parser = t.as_obj().filter(|&o| vm.host_data(o)
            .and_then(|(class, _)| vm.host_classes.get(class.0 as usize)).is_some_and(|c| c.name == "DOMParser"));
        match parser.and_then(|o| vm.host_internal(o)?.first()?.as_number()) {
            Some(n) => Ok(makepad_js::RealmId(n as u16)),
            None => Err(vm.type_error("Illegal invocation")),
        }
    })?;
    let source = crate::trusted_types_js::verify_html(cx, arg(a, 0), "DOMParser parseFromString")?;
    let mime = cx.to_string(arg(a, 1))?;
    crate::dom_bindings::maybe_reap_dom(cx, crate::dom_bindings::markup_nodes(&source))?;
    let (vm, h) = host_parts(cx)?;
    let xml = match &*mime {
        "text/html" => false,
        "image/svg+xml" | "application/xml" | "text/xml" | "application/xhtml+xml" => true,
        _ => return Err(vm.type_error("DOMParser: unsupported type")),
    };
    if h.page.dom.node_count() >= h.config.max_dom_nodes { return Err(vm.range_error("DOM node limit exceeded")); }
    let max = h.config.max_dom_nodes;
    let of_window = h.frames.isolated_realms.get(&realm).map_or(h.page.doc, |r| r.doc);
    let url = h.document_url(of_window);
    let dom = &mut h.page.dom;
    let doc = dom.create_document();
    h.detached_roots.insert(doc);
    h.documents.urls.insert(doc,url);
    h.documents.realms.insert(doc, realm);
    if xml { h.documents.xml.insert(doc); h.documents.xml_documents.insert(doc); h.documents.types.insert(doc,mime.to_string()); }
    if !xml {
        let mut parser = HtmlParser::new(doc);
        parser.set_scripting(false);
        parser.set_max_nodes(Some(max));
        parser.enable_processing_instructions();
        parser.feed(&source);
        parser.set_eof();
        loop {
            match parser.step(dom) {
                ParseStep::ExecuteScript(_) => parser.script_done(),
                ParseStep::Done | ParseStep::NeedInput => break,
            }
        }
        note_instructions(h, parser.take_processing_instructions());
    } else if let Err(message) = parse_xml(dom, &mut h.documents, &mut h.attrs, doc, &source, max) {
        // With no root element yet, what was read stays ahead of the error.
        if dom.document_element(doc).is_some() {
            let freed=dom.descendants(doc).filter(|&n| n != doc).collect();
            h.documents.prune(&freed);
            while let Some(c) = dom.first_child(doc) { dom.detach(c); dom.free_subtree(c); }
        }
        let error = dom.create_element(Namespace::Html, "parsererror");
        let text = dom.create_text(&message);
        let _ = dom.append_child(error, text);
        let _ = dom.append_child(doc, error);
    }
    Ok(vm.in_realm(realm, |vm| h.wrap_node(vm, doc)))
}

fn serialize_to_string(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let n = h.node(vm, arg(a, 0), HostClass::Node)?;
    let dom = &h.page.dom;
    let doc_like = dom.node(n).is_some_and(|x| x.is_document() || x.is_fragment());
    Ok(vm.new_string(&h.serialize_xml(n, doc_like)))
}

// ----- el.style -----

/// The CSS property a `CSSStyleDeclaration` key names: `cssFloat`, a
/// camelCase name (`webkit`/`Webkit` prefixes included) or a dashed one.
/// Custom properties and the cascade's internal longhands are not keys.
fn css_name(key: &str) -> Option<String> {
    crate::cssom_extra::css_prop_key(key)
}

/// Whether `target` is of an interface whose names are its own descriptors alone. The style
/// handler's traps run in the realm that made both the proxy and its target.
fn has_descriptors_only(vm: &Vm, h: &WebHost, target: ObjId) -> bool {
    vm.object_proto(target).is_some_and(|proto| {
        ["CSSPositionTryDescriptors", "CSSFunctionDescriptors"].into_iter().any(|class| h.try_proto(vm, class) == Some(proto))
    })
}

pub(crate) fn build_style_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.alloc_ordinary(None);
    method(vm, handler, "get", 3, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if a[1].is_symbol() || cx.vm.has_property(target, key) { return cx.get_prop(target, key, a[2]); }
        let name = cx.to_string(a[1])?;
        if let Ok(i) = name.parse::<u32>() { return crate::cssom_js::declared_at(cx, a[0], i); }
        // A descriptor interface has the attributes of its own descriptors only.
        if with_host(cx, |vm, h| Ok(has_descriptors_only(vm, h, target)))? { return Ok(JsValue::UNDEFINED); }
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
            // `@font-face` and `@page` descriptors take grammars of their own (`auto` and ranges,
            // page sizes), so the members of those interfaces set through their own setters.
            let descriptor = with_host(cx, |vm, h| Ok(has_descriptors_only(vm, h, target)
                || vm.object_proto(target).is_some_and(|proto| {
                    ["CSSFontFaceDescriptors", "CSSPageDescriptors"].into_iter().any(|class| h.try_proto(vm, class) == Some(proto))
                        && vm.get_own(proto, key).is_some()
                })))?;
            if let Some(css) = css_name(&name).filter(|_| &*name != "cssText" && !descriptor) {
                // [LegacyNullToEmptyString]: only `null` clears; `undefined` is a value.
                let value = if a[2].is_null() { None } else { Some(cx.to_string(a[2])?) };
                crate::elem_bindings::css(cx, a[0], &css, Some(value.as_deref().unwrap_or("")), "set", "")?;
                return Ok(JsValue::TRUE);
            }
        }
        cx.set_prop(target, key, a[2], a[3]).map(JsValue::from_bool)
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?;
            if let Ok(i) = name.parse::<u32>() { return Ok(JsValue::from_bool(!crate::cssom_js::declared_at(cx, a[0], i)?.is_undefined())); }
            if css_name(&name).is_some() { return Ok(JsValue::TRUE); }
        }
        let key = cx.to_property_key(a[1])?;
        cx.mop_has(a[0].as_obj().unwrap(), key).map(JsValue::from_bool)
    });
    // The declared longhands are indexed own properties.
    let reflect = own(vm, vm.global, "Reflect").as_obj().expect("Reflect");
    let fallback = own(vm, reflect, "getOwnPropertyDescriptor");
    field(vm, handler, "fallbackDescriptor", fallback);
    method(vm, handler, "getOwnPropertyDescriptor", 2, |cx, t, a| {
        if !a[1].is_symbol() {
            if let Ok(i) = cx.to_string(a[1])?.parse::<u32>() {
                let value = crate::cssom_js::declared_at(cx, a[0], i)?;
                if value.is_undefined() { return Ok(value); }
                let desc = cx.vm.new_object();
                field(cx.vm, desc, "value", value);
                for k in ["configurable", "enumerable"] { field(cx.vm, desc, k, JsValue::TRUE); }
                return Ok(JsValue::from_obj(desc));
            }
        }
        let f = own(cx.vm, t.as_obj().expect("handler"), "fallbackDescriptor");
        cx.call(f, JsValue::UNDEFINED, a)
    });
    method(vm, handler, "ownKeys", 1, |cx, _, a| {
        let mut keys = Vec::new();
        for i in 0.. {
            if crate::cssom_js::declared_at(cx, a[0], i)?.is_undefined() { break; }
            keys.push(cx.vm.new_string(&CompactStr::from(format_args!("{i}"))));
        }
        for atom in cx.vm.own_keys(a[0].as_obj().expect("style target")) { keys.push(cx.vm.atom_to_value(atom)); }
        Ok(JsValue::from_obj(cx.vm.new_array(keys)))
    });
    handler
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let (d, e, f) = (h.bootstrap_root_proto("Document"), h.bootstrap_root_proto("Element"), h.bootstrap_root_proto("DocumentFragment"));
    for p in [d, e, f] {
        crate::js_host::named_methods!(vm, p, parent_child, "append": 0, "prepend": 0, "replaceChildren": 0);
    }
    for p in [e, h.bootstrap_root_proto("CharacterData"), h.bootstrap_root_proto("DocumentType")] {
        crate::js_host::named_methods!(vm, p, parent_child, "before": 0, "after": 0, "replaceWith": 0);
    }
    method(vm, e, "insertAdjacentHTML", 2, |cx, t, a| insert_adjacent(cx, t, a, "html"));
    method(vm, e, "insertAdjacentElement", 2, |cx, t, a| insert_adjacent(cx, t, a, "element"));
    method(vm, e, "insertAdjacentText", 2, |cx, t, a| insert_adjacent(cx, t, a, "text"));
    for p in [e, h.bootstrap_root_proto("ShadowRoot")] {
        crate::js_host::named_methods!(vm, p, html_unsafe, "appendHTMLUnsafe": 1, "prependHTMLUnsafe": 1);
    }
    crate::js_host::named_methods!(vm, e, html_unsafe,
        "beforeHTMLUnsafe": 1, "afterHTMLUnsafe": 1, "replaceWithHTMLUnsafe": 1,
    );
    for p in [e, h.bootstrap_root_proto("ShadowRoot")] {
        crate::js_host::named_methods!(vm, p, stream_html,
            "streamHTMLUnsafe": 0, "streamAppendHTMLUnsafe": 0, "streamPrependHTMLUnsafe": 0,
        );
    }
    crate::js_host::named_methods!(vm, e, stream_html,
        "streamBeforeHTMLUnsafe": 0, "streamAfterHTMLUnsafe": 0, "streamReplaceWithHTMLUnsafe": 0,
    );
    crate::js_host::named_methods!(vm, e, attributes,
        "toggleAttribute": 1, "getAttributeNames": 0, "hasAttributes": 0,
    );
    accessor(vm, e, "attributes", Some(|cx, t, a| attributes(cx, t, a, "attributes")), None);
    accessor(vm, e, "namespaceURI", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        let uri = h.page.dom.element_data(n).map(|el|h.element_namespace(n,el.ns).0).unwrap_or("");
        Ok(if uri.is_empty(){JsValue::NULL}else{vm.new_string(uri)})
    })), None);
    method(vm, e, "scrollIntoView", 0, scroll_into_view);
    let pi = h.bootstrap_root_proto("ProcessingInstruction");
    crate::js_host::named_methods!(vm, pi, instruction_attributes,
        "getAttribute": 1, "getAttributeNames": 0, "hasAttribute": 1, "hasAttributes": 0,
        "setAttribute": 2, "removeAttribute": 1, "toggleAttribute": 1,
    );
    method(vm, h.bootstrap_root_proto("DOMParser"), "parseFromString", 2, parse_from_string);
    method(vm, h.bootstrap_root_proto("XMLSerializer"), "serializeToString", 1, serialize_to_string);
    install_html(vm, h);
    install_preludes(vm, h);
}

// ----- XPath and Observable -----
// Script preludes, run in a document the first time a page reaches for them.

#[derive(Clone, Copy)]
enum Prelude { XPath, Observable }

impl Prelude {
    fn source(self) -> (&'static str, &'static str) {
        match self {
            Prelude::XPath => ("XPathPrelude", include_str!("dom_xpath.js")),
            Prelude::Observable => ("ObservablePrelude", include_str!("dom_observable.js")),
        }
    }

    /// Defines the prelude's members in the current document, once.
    fn run(self, cx: &mut JsContext) -> JsResult<()> {
        let (name, source) = self.source();
        let (doc, done) = with_host(cx, |vm, h| {
            let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
            Ok((doc, h.frames.frame_protos.contains_key(&(doc, name))))
        })?;
        if done { return Ok(()); }
        let hooks = cx.vm.alloc_ordinary(None);
        with_host(cx, |_, h| { h.frames.frame_protos.insert((doc, name), hooks); Ok(()) })?;
        let is_document = cx.vm.new_native_fn("document", 1, |cx, _, a| {
            Ok(JsValue::from_bool(with_host(cx, |vm, h| h.document_receiver(vm, arg(a, 0))).is_ok()))
        }, false);
        field(cx.vm, hooks, "document", JsValue::from_obj(is_document));
        // Whether the realm's frame has left the page.
        let detached = cx.vm.new_native_fn("detached", 0, |cx, _, _| with_host(cx, |vm, h| {
            let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
            Ok(JsValue::from_bool(doc != h.page.doc && !h.is_active_doc(doc)))
        }), false);
        field(cx.vm, hooks, "detached", JsValue::from_obj(detached));
        // `onAbort(signal, algorithm)`: the algorithm runs as the signal aborts.
        let on_abort = cx.vm.new_native_fn("onAbort", 2, |cx, _, a| with_host(cx, |vm, h| {
            let signal = h.receiver_id(vm, arg(a, 0), HostClass::AbortSignal)?;
            let Some(algorithm) = arg(a, 1).as_obj() else { return Err(vm.type_error("Expected an algorithm")) };
            crate::abort_js::attach_abort_hook(h, signal, crate::abort_js::AbortHook::Algorithm(algorithm));
            Ok(JsValue::UNDEFINED)
        }), false);
        field(cx.vm, hooks, "onAbort", JsValue::from_obj(on_abort));
        if matches!(self, Prelude::Observable) {
            let constructor = cx.vm.new_native_fn("observableFor", 1, |cx, _, a| {
                crate::cssom_extra::geometry::in_window_realm(cx, arg(a, 0), |cx| {
                    Prelude::Observable.run(cx)?;
                    with_host(cx, |vm, h| {
                        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
                        let hooks = h.frames.frame_protos[&(doc, "ObservablePrelude")];
                        Ok(own(vm, hooks, "Observable"))
                    })
                })
            }, false);
            field(cx.vm, hooks, "observableFor", JsValue::from_obj(constructor));
        }
        let install = crate::cache_js::compile_function(cx, source, name)?;
        cx.call(JsValue::from_obj(install), JsValue::UNDEFINED, &[JsValue::from_obj(hooks)])?;
        Ok(())
    }
}

/// A replaceable data property whose initializer installs the interface
/// on first access, including reflection.
pub(crate) fn lazy_interface(vm: &mut Vm, name: &'static str, get: NativeCallback, set: NativeCallback) {
    let global = vm.global;
    let key = vm.atoms.intern(name);
    let flags = PropFlags(PropFlags::CONFIGURABLE | PropFlags::LAZY_DATA);
    for (cb, getter) in [(get, true), (set, false)] {
        let f = vm.new_native_fn(name, u16::from(!getter), cb, false);
        vm.define_accessor(global, key, f, getter, flags);
    }
}

fn prelude_global(cx: &mut JsContext, t: JsValue, prelude: Prelude, name: &str) -> JsResult<JsValue> {
    crate::cssom_extra::geometry::in_window_realm(cx, t, |cx| {
        prelude.run(cx)?;
        let global = cx.vm.global;
        Ok(own(cx.vm, global, name))
    })
}

pub(crate) fn replace_global(cx: &mut JsContext, name: &str, value: JsValue) -> JsResult<JsValue> {
    let global = cx.vm.global;
    let key = cx.vm.atoms.intern(name);
    cx.vm.define_value(global, key, value, PropFlags::HIDDEN);
    Ok(JsValue::UNDEFINED)
}

fn install_preludes(vm: &mut Vm, h: &WebHost) {
    macro_rules! interfaces {
        ($prelude:ident: $($name:literal),+) => { $(lazy_interface(vm, $name,
            |cx, t, _| prelude_global(cx, t, Prelude::$prelude, $name),
            |cx, _, a| replace_global(cx, $name, arg(a, 0)));)+ };
    }
    interfaces!(XPath: "XPathResult", "XPathExpression", "XPathEvaluator");
    interfaces!(Observable: "Observable", "Subscriber");
    // The first call runs the prelude, which replaces the method, then calls it.
    macro_rules! methods {
        ($prelude:ident, $proto:literal: $(($name:literal, $len:literal)),+) => { $(method(vm, h.bootstrap_root_proto($proto), $name, $len, |cx, t, a| {
            Prelude::$prelude.run(cx)?;
            let replaced = prop(cx, t, $name)?;
            cx.call(replaced, t, a)
        });)+ };
    }
    methods!(XPath, "Document": ("createExpression", 1), ("createNSResolver", 1), ("evaluate", 2));
    methods!(Observable, "EventTarget": ("when", 1));
}

// ----- HTML element members -----
// Installed after the other bindings: these complete or replace theirs.

const INPUT_MODES: &[&str] = &["none", "text", "tel", "url", "email", "numeric", "decimal", "search"];
const ENTER_KEY_HINTS: &[&str] = &["enter", "done", "go", "next", "previous", "search", "send"];

fn attr_of(cx: &mut JsContext, t: JsValue, name: &str) -> JsResult<Option<String>> {
    let (_, h, n) = node_parts(cx, t)?;
    Ok(h.page.dom.get_attr(n, name).map(str::to_ascii_lowercase))
}

fn element_is(cx: &mut JsContext, t: JsValue, test: impl FnOnce(&Dom, NodeId) -> bool) -> JsResult<JsValue> {
    let (_, h, n) = node_parts(cx, t)?;
    Ok(JsValue::from_bool(test(&h.page.dom, n)))
}

fn tab_index(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (_, h, n) = node_parts(cx, t)?;
    let dom = &h.page.dom;
    let explicit = dom.get_attr(n, "tabindex").and_then(crate::html_controls::parse_integer)
        .filter(|v| i32::try_from(*v).is_ok());
    let focusable = dom.element_data(n).is_some_and(|e| {
        matches!(e.tag.as_str(), "button" | "input" | "select" | "textarea" | "iframe" | "object" | "summary")
            || matches!(e.tag.as_str(), "a" | "area") && e.attr("href").is_some()
    });
    Ok(JsValue::number(explicit.unwrap_or(if focusable { 0 } else { -1 }) as f64))
}

fn translate(dom: &Dom, n: NodeId) -> bool {
    std::iter::once(n).chain(dom.ancestors(n))
        .find_map(|a| match dom.get_attr(a, "translate")? {
            v if v.is_empty() || v.eq_ignore_ascii_case("yes") => Some(true),
            v if v.eq_ignore_ascii_case("no") => Some(false),
            _ => None,
        })
        .unwrap_or(true)
}

fn set_hidden(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(a, 0);
    if v.as_str_id().is_some() && cx.to_string(v)?.eq_ignore_ascii_case("until-found") {
        return crate::html_controls::set_string(cx, t, "hidden", v);
    }
    crate::html_controls::set_bool(cx, t, "hidden", v)
}

/// The fragment `innerText` and `outerText` set: text, with a `br` per line break.
fn text_with_breaks(vm: &mut Vm, h: &mut WebHost, context: NodeId, text: &str) -> JsResult<NodeId> {
    let owner = h.owner_document(context);
    let fragment = h.page.dom.create_fragment();
    h.detached_roots.insert(fragment);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    for (i, line) in text.split('\n').enumerate() {
        if h.page.dom.node_count() >= h.config.max_dom_nodes { return Err(vm.range_error("DOM node limit exceeded")); }
        if i > 0 {
            let br = h.page.dom.create_element(Namespace::Html, "br");
            h.set_owner(br, owner);
            insert(vm, h, fragment, br, None)?;
        }
        if !line.is_empty() {
            let node = h.page.dom.create_text(line);
            h.set_owner(node, owner);
            insert(vm, h, fragment, node, None)?;
        }
    }
    Ok(fragment)
}

fn text_receiver(cx: &mut JsContext, t: JsValue) -> JsResult<NodeId> {
    let (vm, h, n) = node_parts(cx, t)?;
    if crate::html_interfaces::implements(h, n, "HTMLElement") {
        Ok(n)
    } else {
        Err(vm.type_error("Illegal invocation"))
    }
}

fn rendered_text(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let node = text_receiver(cx, t)?;
    crate::cssom_view_js::inner_text(cx, node)
}

pub(crate) fn set_inner_text(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let n = text_receiver(cx, t)?;
    let v = arg(a, 0);
    let text = if v.is_null() { None } else { Some(cx.to_string(v)?) };
    let text = text.as_deref().unwrap_or("");
    with_host(cx, |vm, h| {
        let fragment = text_with_breaks(vm, h, n, text)?;
        crate::dom_bindings::replace_all_nodes(vm, h, n, Some(fragment), true)?;
        Ok(())
    })?;
    mutated(cx, JsValue::UNDEFINED)
}

fn set_outer_text(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let n = text_receiver(cx, t)?;
    let v = arg(a, 0);
    let text = if v.is_null() { None } else { Some(cx.to_string(v)?) };
    let text = text.as_deref().unwrap_or("");
    with_host(cx, |vm, h| {
        let Some(parent) = h.page.dom.parent(n) else {
            return Err(h.dom_exception(vm, "NoModificationAllowedError", "Element has no parent"));
        };
        let fragment = text_with_breaks(vm, h, n, text)?;
        if h.page.dom.first_child(fragment).is_none() {
            let empty = h.page.dom.create_text("");
            insert(vm, h, fragment, empty, None)?;
        }
        // Join only the two seams, right first in case the same text node
        // is both the first and the last replacement.
        let previous = h.page.dom.prev_sibling(n);
        let last = h.page.dom.last_child(fragment);
        crate::dom_bindings::replace(vm, h, parent, fragment, n)?;
        for left in [last, previous].into_iter().flatten() {
            let Some(right) = h.page.dom.next_sibling(left) else { continue };
            if ![left, right].iter().all(|&id| h.page.dom.node(id).is_some_and(|node| node.is_text())) { continue; }
            if h.documents.utf16_cdata.contains_key(&left) || h.documents.utf16_cdata.contains_key(&right) {
                let mut units = crate::character_data::units_of(h, left).unwrap();
                units.extend(crate::character_data::units_of(h, right).unwrap());
                crate::character_data::store_units(h, left, units);
            } else {
                let suffix = h.page.dom.character_data(right).unwrap().to_owned();
                h.page.dom.append_character_data(left, &suffix);
            }
            detach(h, right);
        }
        Ok(())
    })?;
    mutated(cx, JsValue::UNDEFINED)
}

/// Calls the binding `name` replaced, kept on the prototype under `hidden`.
fn call_replaced(cx: &mut JsContext, t: JsValue, hidden: &str, a: &[JsValue]) -> JsResult<JsValue> {
    let original = prop(cx, t, hidden)?;
    cx.call(original, t, a)
}

fn keep_replaced(vm: &mut Vm, proto: ObjId, name: &str, hidden: &str) {
    let key = vm.atoms.intern(name);
    let original = own(vm, proto, name);
    if vm.get_own(proto, key).is_some() {
        let hidden = vm.atoms.intern(hidden);
        vm.define_value(proto, hidden, original, PropFlags::HIDDEN);
    }
}

const REPLACED_SHOW: &str = "\0show";

fn dialog_show(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_dom_node(cx, t, |vm, h, n| {
        if h.page.dom.has_attr(n, "open") && h.media.modal_dialogs.contains(&n) {
            return Err(h.dom_exception(vm, "InvalidStateError", "Dialog is already open as a modal"));
        }
        Ok(())
    })?;
    call_replaced(cx, t, REPLACED_SHOW, a)
}

fn dialog_request_close(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (n, open) = with_dom_node(cx, t, |_, h, n| {
        Ok((n, h.page.dom.has_attr(n, "open")))
    })?;
    if open && crate::platform_js::fire_simple(cx, n, "cancel", true)? {
        let close = prop(cx, t, "close")?;
        cx.call(close, t, a)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn install_html(vm: &mut Vm, h: &WebHost) {
    let html = h.bootstrap_root_proto("HTMLElement");
    accessor(vm, html, "hidden", Some(|cx, t, _| {
        Ok(match attr_of(cx, t, "hidden")?.as_deref() {
            None => JsValue::FALSE,
            Some("until-found") => cx.vm.new_string("until-found"),
            Some(_) => JsValue::TRUE,
        })
    }), Some(set_hidden));
    macro_rules! keywords {
        ($($prop:literal => $attr:literal, $keywords:expr);+) => { $(accessor(vm, html, $prop,
            Some(|cx, t, _| crate::html_controls::get_keyword(cx, t, $attr, $keywords, "", "")),
            Some(|cx, t, a| crate::html_controls::set_string(cx, t, $attr, arg(a, 0))));)+ };
    }
    keywords!("dir" => "dir", &["ltr", "rtl", "auto"]; "inputMode" => "inputmode", INPUT_MODES;
        "enterKeyHint" => "enterkeyhint", ENTER_KEY_HINTS);
    accessor(vm, html, "accessKey", Some(|cx, t, _| crate::html_controls::get_string(cx, t, "accesskey")),
        Some(|cx, t, a| crate::html_controls::set_string(cx, t, "accesskey", arg(a, 0))));
    accessor(vm, html, "accessKeyLabel", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        let key = h.page.dom.get_attr(n, "accesskey").and_then(crate::interaction::access_key);
        Ok(vm.new_string(&key.map(|key| format!("Alt+Shift+{key}")).unwrap_or_default()))
    })), None);
    accessor(vm, html, "autocapitalize", Some(|cx, t, _| {
        let value = match attr_of(cx, t, "autocapitalize")?.as_deref() {
            None | Some("") => "",
            Some("off" | "none") => "none",
            Some("words") => "words",
            Some("characters") => "characters",
            Some(_) => "sentences",
        };
        Ok(cx.vm.new_string(value))
    }), Some(|cx, t, a| crate::html_controls::set_string(cx, t, "autocapitalize", arg(a, 0))));
    accessor(vm, html, "tabIndex", Some(tab_index), Some(|cx, t, a| {
        let n = cx.to_int32(arg(a, 0))?;
        let value = cx.vm.new_string(&CompactStr::from(format_args!("{n}")));
        crate::html_controls::set_string(cx, t, "tabindex", value)
    }));
    accessor(vm, html, "translate", Some(|cx, t, _| element_is(cx, t, translate)), Some(|cx, t, a| {
        let value = cx.vm.new_string(if cx.vm.truthy(arg(a, 0)) { "yes" } else { "no" });
        crate::html_controls::set_string(cx, t, "translate", value)
    }));
    accessor(vm, html, "spellcheck", Some(|cx, t, _| element_is(cx, t, |dom, n| {
        std::iter::once(n).chain(dom.ancestors(n)).find_map(|a| match dom.get_attr(a, "spellcheck")? {
            v if v.is_empty() || v.eq_ignore_ascii_case("true") => Some(true),
            v if v.eq_ignore_ascii_case("false") => Some(false),
            _ => None,
        }).unwrap_or(true)
    })), Some(|cx, t, a| {
        let value = cx.vm.new_string(if cx.vm.truthy(arg(a, 0)) { "true" } else { "false" });
        crate::html_controls::set_string(cx, t, "spellcheck", value)
    }));
    accessor(vm, html, "draggable", Some(|cx, t, _| element_is(cx, t, |dom, n| {
        match dom.get_attr(n, "draggable") {
            Some(v) if v.eq_ignore_ascii_case("true") => true,
            Some(v) if v.eq_ignore_ascii_case("false") => false,
            _ => dom.element_data(n).is_some_and(|e| e.is_html("img") || e.is_html("a") && e.attr("href").is_some()),
        }
    })), Some(|cx, t, a| {
        let value = cx.vm.new_string(if cx.vm.truthy(arg(a, 0)) { "true" } else { "false" });
        crate::html_controls::set_string(cx, t, "draggable", value)
    }));
    accessor(vm, html, "innerText", Some(rendered_text), Some(set_inner_text));
    accessor(vm, html, "outerText", Some(rendered_text), Some(set_outer_text));

    let dialog = h.bootstrap_root_proto("HTMLDialogElement");
    keep_replaced(vm, dialog, "show", REPLACED_SHOW);
    method(vm, dialog, "show", 0, dialog_show);
    method(vm, dialog, "requestClose", 0, dialog_request_close);

    accessor(vm, h.bootstrap_root_proto("HTMLSelectElement"), "selectedIndex", Some(crate::html_controls::selected_index),
        Some(crate::html_controls::set_selected_index));
}

// ----- processing instruction pseudo-attributes -----

/// The `ProcessingInstruction` attribute methods. The attributes are read from
/// the node's data on each call and written back into it, so data, clones and
/// ranges cannot disagree with them.
fn instruction_attributes(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let required = match op { "getAttributeNames" | "hasAttributes" => 0, "setAttribute" => 2, _ => 1 };
    if a.len() < required { return Err(cx.vm.type_error(&format!("{op} needs {required} arguments"))); }
    let n = with_dom_node(cx, t, |vm, h, n| {
        if !h.documents.instructions.contains_key(&n) { return Err(vm.type_error("Expected ProcessingInstruction")); }
        Ok(n)
    })?;
    let name = match a.first().filter(|_| required > 0) {
        Some(&v) => {
            let text = cx.to_string(v)?;
            Some((v, text))
        }
        None => None,
    };
    if matches!(op, "setAttribute" | "toggleAttribute") {
        let (raw, text) = name.as_ref().expect("required argument");
        let units = crate::character_data::js_val_to_utf16(cx, *raw, text)?;
        if !makepad_web_dom::is_valid_xml_name_utf16(&units) { return Err(invalid_character(cx, "Invalid attribute name")); }
    }
    let new_value = if op == "setAttribute" {
        let text = cx.to_string(a[1])?;
        let units = crate::character_data::js_val_to_utf16(cx, a[1], &text)?;
        if !char::decode_utf16(units).all(|c| c.is_ok_and(makepad_web_dom::is_xml_char)) {
            return Err(invalid_character(cx, "Invalid attribute value"));
        }
        Some(text)
    } else { None };
    let force = (op == "toggleAttribute" && a.len() > 1).then(|| cx.vm.truthy(a[1]));
    let mut attributes = with_host(cx, |_, h| {
        Ok(makepad_web_dom::parse_pseudo_attributes(h.page.dom.character_data(n).unwrap_or("")))
    })?;
    let name = name.as_ref().map_or("", |(_, text)| &**text);
    let found = attributes.iter().position(|(key, _)| *key == name);
    let result = match op {
        "getAttributeNames" => return with_host(cx, |vm, _| {
            let mark = vm.temp_roots.len();
            let items: Vec<JsValue> = attributes.iter().map(|(key, _)| {
                let v = vm.new_string(key);
                vm.temp_roots.push(v);
                v
            }).collect();
            let array = JsValue::from_obj(vm.new_array(items));
            vm.temp_roots.truncate(mark);
            Ok(array)
        }),
        "hasAttributes" => return Ok(JsValue::from_bool(!attributes.is_empty())),
        "hasAttribute" => return Ok(JsValue::from_bool(found.is_some())),
        "getAttribute" => return Ok(found.map_or(JsValue::NULL, |i| cx.vm.new_string(&attributes[i].1))),
        "setAttribute" => {
            let value = new_value.map(|text| text.to_string()).unwrap_or_default();
            match found { Some(i) => attributes[i].1 = value, None => attributes.push((name.to_owned(), value)) }
            JsValue::UNDEFINED
        }
        _ => {
            let want = if op == "toggleAttribute" { force.unwrap_or(found.is_none()) } else { false };
            let result = if op == "toggleAttribute" { JsValue::from_bool(want) } else { JsValue::UNDEFINED };
            if want == found.is_some() { return Ok(result); }
            match found { Some(i) => { attributes.remove(i); } None => attributes.push((name.to_owned(), String::new())) }
            result
        }
    };
    let data = makepad_web_dom::serialize_pseudo_attributes(&attributes);
    let value = cx.vm.new_string(&data);
    crate::character_data::write_cdata_js(cx, n, value, &data)?;
    mutated(cx, result)
}

fn invalid_character(cx: &mut JsContext, message: &str) -> makepad_js::JsException {
    match with_host(cx, |vm, h| Err::<(), _>(h.dom_exception(vm, "InvalidCharacterError", message))) {
        Err(error) => error,
        Ok(()) => unreachable!("an exception was requested"),
    }
}

/// Makes the comment nodes a parser read from `<?target data?>` processing instructions.
pub(crate) fn note_instructions(h: &mut WebHost, found: Vec<(NodeId, String)>) {
    h.documents.instructions.extend(found);
}
