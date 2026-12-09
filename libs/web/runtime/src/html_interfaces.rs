#![forbid(unsafe_code)]
//! Standard HTML, SVG, and MathML element interface hierarchy and live Proxy-backed `DOMTokenList`.
use crate::collections_js::{eval_collection, parse_col_index, window_named_elements, wrap_collection, LiveCollection, LiveCollectionKind};
use crate::custom_elements_js::{is_valid_custom_element_name, mutated, set_attr as ce_attr};
use crate::js_host::{accessor, arg, field, method, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, ObjId, PropFlags};
use makepad_web_dom::{ElementData, NodeId};

#[path = "svg_fe_js.rs"]
mod svg_fe_js;

fn select_option(h: &WebHost, select: NodeId, index: i32) -> Option<NodeId> {
    let index = usize::try_from(index).ok()?;
    eval_collection(h, &LiveCollection { root: select, kind: LiveCollectionKind::Options }).get(index).copied()
}

fn select_add(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let option = arg(a, 0);
    let before = arg(a, 1);
    let index = if !before.is_nullish() && before.as_obj().is_none() {
        Some(cx.to_int32(before)?)
    } else { None };
    let placement = with_host(cx, |vm, h| {
        let select = h.node(vm, t, HostClass::Node)?;
        let element = h.node(vm, option, HostClass::Node)?;
        let dom = &h.page.dom;
        if !dom.element_data(element).is_some_and(|e| e.is_html("option") || e.is_html("optgroup")) {
            return Err(vm.type_error("Expected an option or optgroup"));
        }
        if dom.contains(element, select) {
            return Err(h.dom_exception(vm, "HierarchyRequestError", "Option contains the select"));
        }
        let reference = if let Some(i) = index {
            select_option(h, select, i)
        } else if before.is_nullish() {
            None
        } else {
            let node = h.node(vm, before, HostClass::Node)?;
            if dom.element_data(node).is_none() { return Err(vm.type_error("Expected an element")); }
            if node == select || !dom.contains(select, node) {
                return Err(h.dom_exception(vm, "NotFoundError", "Reference is outside the select"));
            }
            Some(node)
        };
        if reference == Some(element) { return Ok(None); }
        let parent = reference.and_then(|n| dom.parent(n)).unwrap_or(select);
        let before = reference.map_or(JsValue::NULL, |n| h.wrap_node(vm, n));
        Ok(Some((h.wrap_node(vm, parent), before)))
    })?;
    if let Some((parent, before)) = placement {
        crate::dom_bindings::mutate(cx, parent, &[option, before], "insert")?;
    }
    Ok(JsValue::UNDEFINED)
}

fn select_remove(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some(&v) = a.first() else { return crate::dom_bindings::mutate(cx, t, &[], "remove") };
    let i = cx.to_int32(v)?;
    let option = with_host(cx, |vm, h| {
        let select = h.node(vm, t, HostClass::Node)?;
        Ok(select_option(h, select, i).map(|n| h.wrap_node(vm, n)))
    })?;
    if let Some(option) = option { crate::dom_bindings::mutate(cx, option, &[], "remove")?; }
    Ok(JsValue::UNDEFINED)
}

pub(crate) const ELEMENT_INTERFACES: &[(&str, &str)] = &[
    ("HTMLAnchorElement", "HTMLElement"),
    ("HTMLAreaElement", "HTMLElement"),
    ("HTMLMediaElement", "HTMLElement"),
    ("HTMLAudioElement", "HTMLMediaElement"),
    ("HTMLVideoElement", "HTMLMediaElement"),
    ("HTMLBaseElement", "HTMLElement"),
    ("HTMLBodyElement", "HTMLElement"),
    ("HTMLBRElement", "HTMLElement"),
    ("HTMLButtonElement", "HTMLElement"),
    ("HTMLDataElement", "HTMLElement"),
    ("HTMLDataListElement", "HTMLElement"),
    ("HTMLDetailsElement", "HTMLElement"),
    ("HTMLDialogElement", "HTMLElement"),
    ("HTMLDirectoryElement", "HTMLElement"),
    ("HTMLDivElement", "HTMLElement"),
    ("HTMLDListElement", "HTMLElement"),
    ("HTMLEmbedElement", "HTMLElement"),
    ("HTMLFieldSetElement", "HTMLElement"),
    ("HTMLFontElement", "HTMLElement"),
    ("HTMLFormElement", "HTMLElement"),
    ("HTMLFrameElement", "HTMLElement"),
    ("HTMLFrameSetElement", "HTMLElement"),
    ("HTMLHeadingElement", "HTMLElement"),
    ("HTMLHeadElement", "HTMLElement"),
    ("HTMLHRElement", "HTMLElement"),
    ("HTMLHtmlElement", "HTMLElement"),
    ("HTMLImageElement", "HTMLElement"),
    ("HTMLInputElement", "HTMLElement"),
    ("HTMLLabelElement", "HTMLElement"),
    ("HTMLLegendElement", "HTMLElement"),
    ("HTMLLIElement", "HTMLElement"),
    ("HTMLLinkElement", "HTMLElement"),
    ("HTMLMapElement", "HTMLElement"),
    ("HTMLMetaElement", "HTMLElement"),
    ("HTMLMeterElement", "HTMLElement"),
    ("HTMLModElement", "HTMLElement"),
    ("HTMLObjectElement", "HTMLElement"),
    ("HTMLOListElement", "HTMLElement"),
    ("HTMLOptGroupElement", "HTMLElement"),
    ("HTMLOptionElement", "HTMLElement"),
    ("HTMLOutputElement", "HTMLElement"),
    ("HTMLParagraphElement", "HTMLElement"),
    ("HTMLParamElement", "HTMLElement"),
    ("HTMLPreElement", "HTMLElement"),
    ("HTMLProgressElement", "HTMLElement"),
    ("HTMLQuoteElement", "HTMLElement"),
    ("HTMLSelectElement", "HTMLElement"),
    ("HTMLSourceElement", "HTMLElement"),
    ("HTMLSpanElement", "HTMLElement"),
    ("HTMLTableCaptionElement", "HTMLElement"),
    ("HTMLTableCellElement", "HTMLElement"),
    ("HTMLTableColElement", "HTMLElement"),
    ("HTMLTableElement", "HTMLElement"),
    ("HTMLTableRowElement", "HTMLElement"),
    ("HTMLTableSectionElement", "HTMLElement"),
    ("HTMLTemplateElement", "HTMLElement"),
    ("HTMLTextAreaElement", "HTMLElement"),
    ("HTMLTimeElement", "HTMLElement"),
    ("HTMLTitleElement", "HTMLElement"),
    ("HTMLTrackElement", "HTMLElement"),
    ("HTMLUListElement", "HTMLElement"),
    ("HTMLUnknownElement", "HTMLElement"),
    ("SVGElement", "Element"),
    ("SVGAElement", "SVGElement"),
    ("SVGFEBlendElement", "SVGElement"),
    ("SVGAnimatedEnumeration", ""),
    ("MathMLElement", "Element"),
    ("NamedNodeMap", ""),
    ("HTMLCollection", ""),
    ("NodeList", ""),
];

pub(crate) fn element_proto_name(h: &WebHost, n: NodeId, el: &ElementData) -> &'static str {
    let ns = h.element_namespace(n, el.ns).0;
    if ns == "http://www.w3.org/2000/svg" {
        return match el.tag.as_str() {
            "a" => "SVGAElement",
            "feBlend" => "SVGFEBlendElement",
            _ => "SVGElement",
        };
    }
    if ns == "http://www.w3.org/1998/Math/MathML" {
        return "MathMLElement";
    }
    if ns != "http://www.w3.org/1999/xhtml" {
        return "Element";
    }
    match el.tag.as_str() {
        "a" => "HTMLAnchorElement",
        "area" => "HTMLAreaElement",
        "audio" => "HTMLAudioElement",
        "video" => "HTMLVideoElement",
        "base" => "HTMLBaseElement",
        "body" => "HTMLBodyElement",
        "br" => "HTMLBRElement",
        "button" => "HTMLButtonElement",
        "canvas" => "HTMLCanvasElement",
        "caption" => "HTMLTableCaptionElement",
        "col" | "colgroup" => "HTMLTableColElement",
        "data" => "HTMLDataElement",
        "datalist" => "HTMLDataListElement",
        "del" | "ins" => "HTMLModElement",
        "details" => "HTMLDetailsElement",
        "dialog" => "HTMLDialogElement",
        "dir" => "HTMLDirectoryElement",
        "div" => "HTMLDivElement",
        "dl" => "HTMLDListElement",
        "embed" => "HTMLEmbedElement",
        "fieldset" => "HTMLFieldSetElement",
        "font" => "HTMLFontElement",
        "form" => "HTMLFormElement",
        "frame" => "HTMLFrameElement",
        "frameset" => "HTMLFrameSetElement",
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "HTMLHeadingElement",
        "head" => "HTMLHeadElement",
        "hr" => "HTMLHRElement",
        "html" => "HTMLHtmlElement",
        "iframe" => "HTMLIFrameElement",
        "img" => "HTMLImageElement",
        "input" => "HTMLInputElement",
        "label" => "HTMLLabelElement",
        "legend" => "HTMLLegendElement",
        "li" => "HTMLLIElement",
        "link" => "HTMLLinkElement",
        "map" => "HTMLMapElement",
        "meta" => "HTMLMetaElement",
        "meter" => "HTMLMeterElement",
        "object" => "HTMLObjectElement",
        "ol" => "HTMLOListElement",
        "optgroup" => "HTMLOptGroupElement",
        "option" => "HTMLOptionElement",
        "output" => "HTMLOutputElement",
        "p" => "HTMLParagraphElement",
        "param" => "HTMLParamElement",
        "pre" | "listing" | "xmp" => "HTMLPreElement",
        "progress" => "HTMLProgressElement",
        "q" | "blockquote" => "HTMLQuoteElement",
        "script" => "HTMLScriptElement",
        "select" => "HTMLSelectElement",
        "slot" => "HTMLSlotElement",
        "source" => "HTMLSourceElement",
        "span" => "HTMLSpanElement",
        "style" => "HTMLStyleElement",
        "table" => "HTMLTableElement",
        "tbody" | "thead" | "tfoot" => "HTMLTableSectionElement",
        "td" | "th" => "HTMLTableCellElement",
        "template" => "HTMLTemplateElement",
        "textarea" => "HTMLTextAreaElement",
        "time" => "HTMLTimeElement",
        "title" => "HTMLTitleElement",
        "tr" => "HTMLTableRowElement",
        "track" => "HTMLTrackElement",
        "ul" => "HTMLUListElement",
        "abbr" | "acronym" | "address" | "article" | "aside" | "b" | "bdi" | "bdo" | "bgsound"
        | "big" | "center" | "cite" | "code" | "dd" | "dfn" | "dt" | "em"
        | "figcaption" | "figure" | "footer" | "header" | "hgroup" | "i" | "isindex" | "kbd"
        | "main" | "mark" | "marquee" | "nav" | "nobr" | "noembed" | "noframes" | "noscript"
        | "plaintext" | "rb" | "rp" | "rt" | "rtc" | "ruby" | "s" | "samp" | "search" | "section"
        | "small" | "spacer" | "strike" | "strong" | "sub" | "summary" | "sup" | "tt" | "u"
        | "var" | "wbr" => "HTMLElement",
        tag if is_valid_custom_element_name(tag) => "HTMLElement",
        _ => "HTMLUnknownElement",
    }
}

fn is_ascii_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')
}

fn ordered_tokens(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(is_ascii_ws) {
        if !part.is_empty() && !out.iter().any(|s: &String| s == part) {
            out.push(part.to_owned());
        }
    }
    out
}

fn token_attr_name(vm: &Vm, h: &WebHost, t: JsValue) -> String {
    let raw = h.unwrap_proxy_target(vm, t, HostClass::DomTokenList);
    let val = crate::js_host::internal(vm, raw, 0);
    val.as_str_id().map_or_else(|| "class".to_owned(), |id| vm.str_of(id).to_string())
}

pub(crate) fn wrap_token_list(vm: &mut Vm, h: &mut WebHost, n: NodeId, attr: &str) -> JsValue {
    if attr == "class" {
        if let Some(&obj) = h.classlist_to_obj.get(&n) {
            return JsValue::from_obj(obj);
        }
    }
    let internal = if attr == "class" { vec![] } else { vec![vm.new_string(attr)] };
    let target = h.alloc(vm, HostClass::DomTokenList, u64::from(n.0.get()), internal);
    vm.temp_roots.push(target);
    let handler = h.intrinsics.unwrap().tokenlist_handler;
    let proxy = vm.alloc_proxy(target.as_obj(), Some(handler), false, false);
    vm.temp_roots.pop();
    if attr == "class" {
        h.classlist_to_obj.insert(n, proxy);
    }
    JsValue::from_obj(proxy)
}

pub(crate) fn build_token_list_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.alloc_ordinary(None);
    method(vm, handler, "get", 3, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?;
            if let Ok(i) = name.parse::<usize>() {
                if name.as_ref() == i.to_string() {
                    return with_host(cx, |vm, h| {
                        let n = h.node(vm, a[0], HostClass::DomTokenList)?;
                        let attr = token_attr_name(vm, h, a[0]);
                        let tokens = ordered_tokens(h.page.dom.get_attr(n, &attr).unwrap_or(""));
                        Ok(tokens.get(i).map_or(JsValue::UNDEFINED, |s| vm.new_string(s)))
                    });
                }
            }
        }
        cx.get_prop(target, key, a[2])
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?;
            if let Ok(i) = name.parse::<usize>() {
                if name.as_ref() == i.to_string() {
                    return with_host(cx, |vm, h| {
                        let n = h.node(vm, a[0], HostClass::DomTokenList)?;
                        let attr = token_attr_name(vm, h, a[0]);
                        let tokens = ordered_tokens(h.page.dom.get_attr(n, &attr).unwrap_or(""));
                        Ok(JsValue::from_bool(i < tokens.len()))
                    });
                }
            }
        }
        let key = cx.to_property_key(a[1])?;
        cx.mop_has(a[0].as_obj().unwrap(), key).map(JsValue::from_bool)
    });
    method(vm, handler, "getOwnPropertyDescriptor", 2, |cx, _, a| {
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?;
            if let Ok(i) = name.parse::<usize>() {
                if name.as_ref() == i.to_string() {
                    return with_host(cx, |vm, h| {
                        let n = h.node(vm, a[0], HostClass::DomTokenList)?;
                        let attr = token_attr_name(vm, h, a[0]);
                        let tokens = ordered_tokens(h.page.dom.get_attr(n, &attr).unwrap_or(""));
                        let Some(val) = tokens.get(i) else { return Ok(JsValue::UNDEFINED) };
                        let v = vm.new_string(val);
                        let desc = vm.new_object();
                        field(vm, desc, "value", v);
                        field(vm, desc, "enumerable", JsValue::TRUE);
                        field(vm, desc, "configurable", JsValue::TRUE);
                        field(vm, desc, "writable", JsValue::FALSE);
                        Ok(JsValue::from_obj(desc))
                    });
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, handler, "ownKeys", 1, |cx, _, a| with_host(cx, |vm, h| {
        let n = h.node(vm, a[0], HostClass::DomTokenList)?;
        let attr = token_attr_name(vm, h, a[0]);
        let len = ordered_tokens(h.page.dom.get_attr(n, &attr).unwrap_or("")).len();
        let keys: Vec<_> = (0..len).map(|i| vm.new_string(&i.to_string())).collect();
        Ok(JsValue::from_obj(vm.new_array(keys)))
    }));
    handler
}

pub(crate) fn token_list_for(cx: &mut JsContext<'_>, t: JsValue, attr: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        Ok(wrap_token_list(vm, h, n, attr))
    })
}

const IFRAME_SANDBOX_TOKENS: &[&str] = &[
    "allow-downloads",
    "allow-forms",
    "allow-modals",
    "allow-orientation-lock",
    "allow-pointer-lock",
    "allow-popups",
    "allow-popups-to-escape-sandbox",
    "allow-presentation",
    "allow-same-origin",
    "allow-scripts",
    "allow-storage-access-by-user-activation",
    "allow-top-navigation",
    "allow-top-navigation-by-user-activation",
    "allow-top-navigation-to-custom-protocols",
];

const LINK_REL_TOKENS: &[&str] = &[
    "alternate",
    "canonical",
    "dns-prefetch",
    "expect",
    "icon",
    "manifest",
    "modulepreload",
    "next",
    "pingback",
    "preconnect",
    "prefetch",
    "preload",
    "prev",
    "privacy-policy",
    "search",
    "stylesheet",
    "terms-of-service",
];

const ANCHOR_REL_TOKENS: &[&str] = &[
    "alternate",
    "author",
    "bookmark",
    "external",
    "help",
    "license",
    "next",
    "nofollow",
    "noopener",
    "noreferrer",
    "opener",
    "prev",
    "privacy-policy",
    "search",
    "tag",
    "terms-of-service",
];

const FORM_REL_TOKENS: &[&str] = &[
    "external",
    "help",
    "license",
    "next",
    "nofollow",
    "noopener",
    "noreferrer",
    "opener",
    "prev",
    "search",
];

const BLOCKING_TOKENS: &[&str] = &["render"];

fn supported_tokens(h: &WebHost, n: NodeId, attr: &str) -> Option<&'static [&'static str]> {
    let el = h.page.dom.element_data(n)?;
    let ns = h.element_namespace(n, el.ns).0;
    let is_html = ns == "http://www.w3.org/1999/xhtml";
    let is_svg = ns == "http://www.w3.org/2000/svg";
    match attr {
        "sandbox" if is_html && el.tag == "iframe" => Some(IFRAME_SANDBOX_TOKENS),
        "rel" if is_html && el.tag == "link" => Some(LINK_REL_TOKENS),
        "rel" if (is_html && matches!(el.tag.as_str(), "a" | "area")) || (is_svg && el.tag == "a") => {
            Some(ANCHOR_REL_TOKENS)
        }
        "rel" if is_html && el.tag == "form" => Some(FORM_REL_TOKENS),
        "blocking" if is_html && matches!(el.tag.as_str(), "link" | "script" | "style") => {
            Some(BLOCKING_TOKENS)
        }
        _ => None,
    }
}

fn token_list(cx: &mut JsContext<'_>, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let (n, attr) = with_host(cx, |vm, h| {
        Ok((h.node(vm, t, HostClass::DomTokenList)?, token_attr_name(vm, h, t)))
    })?;
    let count = match op {
        "length" | "value" => 0, "replace" => 2, "add" | "remove" => a.len(), _ => 1,
    };
    if a.len() < count { return Err(cx.vm.type_error("Missing token list argument")); }
    let index = if op == "item" { cx.to_uint32(a[0])? as usize } else { 0 };
    let force = a.get(1).filter(|v| !v.is_undefined()).map(|&v| cx.vm.truthy(v));
    let tokens = if op == "item" { Vec::new() } else {
        a[..count].iter().map(|&v| cx.to_string(v)).collect::<JsResult<Vec<_>>>()?
    };
    let value = with_host(cx, |vm, h| {
        let raw = h.page.dom.get_attr(n, &attr).map(str::to_owned);
        let list = ordered_tokens(raw.as_deref().unwrap_or(""));
        match op {
            "length" => return Ok(JsValue::number(list.len() as f64)),
            "value" => return Ok(vm.new_string(raw.as_deref().unwrap_or(""))),
            "setValue" => { ce_attr(h, n, &attr, Some(&tokens[0])); return Ok(JsValue::UNDEFINED); }
            "item" => return Ok(list.get(index).map_or(JsValue::NULL, |s| vm.new_string(s))),
            "contains" => return Ok(JsValue::from_bool(list.iter().any(|s| s == &*tokens[0]))),
            "supports" => {
                let Some(vocab) = supported_tokens(h, n, &attr) else {
                    return Err(vm.type_error("This attribute has no supported token vocabulary"));
                };
                return Ok(JsValue::from_bool(
                    vocab.iter().any(|&kw| tokens[0].eq_ignore_ascii_case(kw)),
                ));
            }
            _ => {}
        }
        if tokens.iter().any(|t| t.is_empty()) {
            return Err(h.dom_exception(vm, "SyntaxError", "A token cannot be empty"));
        }
        if tokens.iter().any(|t| t.chars().any(is_ascii_ws)) {
            return Err(h.dom_exception(vm, "InvalidCharacterError", "A token cannot contain ASCII whitespace"));
        }
        let mut list = list;
        let mut result = JsValue::UNDEFINED;
        let mut changed = false;
        for token in &tokens {
            let at = list.iter().position(|s| s == &**token);
            match op {
                "toggle" => {
                    let want = force.unwrap_or(at.is_none());
                    result = JsValue::from_bool(want);
                    if want == at.is_some() { return Ok(result); }
                    changed = true;
                    if let Some(i) = at { list.remove(i); } else { list.push(token.to_string()); }
                }
                "add" if at.is_none() => { list.push(token.to_string()); changed = true; }
                "remove" => if let Some(i) = at { list.remove(i); changed = true; },
                "replace" => {
                    let Some(old) = at else { return Ok(JsValue::FALSE); };
                    let new = list.iter().position(|s| s == &*tokens[1]);
                    if let Some(other) = new.filter(|i| *i != old) {
                        list.remove(old.max(other));
                        list[old.min(other)] = tokens[1].to_string();
                    } else { list[old] = tokens[1].to_string(); }
                    changed = true;
                    result = JsValue::TRUE;
                    break;
                }
                _ => {}
            }
        }
        if changed || (matches!(op, "add" | "remove") && raw.is_some()) {
            ce_attr(h, n, &attr, Some(&list.join(" ")));
        }
        Ok(result)
    })?;
    if matches!(op, "length" | "value" | "contains" | "item" | "supports") { Ok(value) } else { mutated(cx, value) }
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    svg_fe_js::install(vm, h);
    let tokens = h.protos["DOMTokenList"];
    macro_rules! token_methods { ($($key:literal),+) => { $(method(vm, tokens, $key, 1, |cx, t, a| token_list(cx, t, a, $key));)+ }; }
    token_methods!("toggle", "contains", "item", "supports");
    for (name, len) in [("add", 0), ("remove", 0), ("replace", 2)] {
        let cb: makepad_js::NativeCallback = match name {
            "add" => |cx, t, a| token_list(cx, t, a, "add"),
            "remove" => |cx, t, a| token_list(cx, t, a, "remove"),
            _ => |cx, t, a| token_list(cx, t, a, "replace"),
        };
        method(vm, tokens, name, len, cb);
    }
    method(vm, tokens, "toString", 0, |cx, t, _| token_list(cx, t, &[], "value"));
    accessor(vm, tokens, "length", Some(|cx, t, a| token_list(cx, t, a, "length")), None);
    accessor(vm, tokens, "value", Some(|cx, t, a| token_list(cx, t, a, "value")), Some(|cx, t, a| token_list(cx, t, a, "setValue")));
    let arr = vm.realm.array_proto;
    for name in ["keys", "values", "entries", "forEach"] {
        let f = crate::js_host::own(vm, arr, name);
        let key = vm.atoms.intern(name);
        vm.define_value(tokens, key, f, PropFlags::HIDDEN);
    }
    vm.define_value(tokens, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);

    for iface in ["HTMLAnchorElement", "HTMLAreaElement", "HTMLLinkElement", "HTMLFormElement", "SVGAElement"] {
        accessor(vm, h.protos[iface], "relList",
            Some(|cx, t, _| token_list_for(cx, t, "rel")),
            Some(|cx, t, a| set_attr_val(cx, t, "rel", arg(a, 0))));
    }
    for iface in ["HTMLLinkElement", "HTMLScriptElement", "HTMLStyleElement"] {
        accessor(vm, h.protos[iface], "blocking",
            Some(|cx, t, _| token_list_for(cx, t, "blocking")),
            Some(|cx, t, a| set_attr_val(cx, t, "blocking", arg(a, 0))));
    }
    for iface in ["HTMLLinkElement", "HTMLStyleElement"] {
        accessor(vm, h.protos[iface], "media", Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            Ok(vm.new_string(h.page.dom.get_attr(n, "media").unwrap_or("")))
        })), Some(|cx, t, a| set_attr_val(cx, t, "media", arg(a, 0))));
    }
    accessor(vm, h.protos["MathMLElement"], "relList",
        Some(|cx, t, _| {
            let is_a = with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                Ok(h.page.dom.element_data(n).is_some_and(|e| e.tag == "a"))
            })?;
            if is_a { token_list_for(cx, t, "rel") } else { Ok(JsValue::UNDEFINED) }
        }),
        Some(|cx, t, a| set_attr_val(cx, t, "rel", arg(a, 0))));
    accessor(vm, h.protos["HTMLIFrameElement"], "sandbox",
        Some(|cx, t, _| token_list_for(cx, t, "sandbox")),
        Some(|cx, t, a| set_attr_val(cx, t, "sandbox", arg(a, 0))));
    accessor(vm, h.protos["HTMLLinkElement"], "sizes",
        Some(|cx, t, _| token_list_for(cx, t, "sizes")),
        Some(|cx, t, a| set_attr_val(cx, t, "sizes", arg(a, 0))));
    accessor(vm, h.protos["HTMLOutputElement"], "htmlFor",
        Some(|cx, t, _| token_list_for(cx, t, "for")),
        Some(|cx, t, a| set_attr_val(cx, t, "for", arg(a, 0))));
    accessor(vm, h.protos["HTMLLabelElement"], "htmlFor",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            Ok(vm.new_string(h.page.dom.get_attr(n, "for").unwrap_or("")))
        })),
        Some(|cx, t, a| set_attr_val(cx, t, "for", arg(a, 0))));
    accessor(vm, h.protos["HTMLDetailsElement"], "open",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            Ok(JsValue::from_bool(h.page.dom.has_attr(n, "open")))
        })),
        Some(|cx, t, a| {
            let truth = cx.vm.truthy(arg(a, 0));
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                ce_attr(h, n, "open", truth.then_some(""));
                crate::elem_bindings::changed(h, n, "open");
                Ok(JsValue::UNDEFINED)
            })?;
            mutated(cx, JsValue::UNDEFINED)
        }));
    accessor(vm, h.protos["HTMLSelectElement"], "options",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            Ok(wrap_collection(vm, h, LiveCollection { root: n, kind: LiveCollectionKind::Options }))
        })),
        None);
    method(vm, h.protos["HTMLSelectElement"], "add", 1, select_add);
    method(vm, h.protos["HTMLSelectElement"], "remove", 0, select_remove);
    accessor(vm, h.protos["HTMLSelectElement"], "selectedIndex",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            let opts = eval_collection(h, &LiveCollection { root: n, kind: LiveCollectionKind::Options });
            let idx = opts.iter().position(|&opt| crate::html_controls::option_is_selected(h, opt));
            Ok(JsValue::from_i32(idx.map_or(-1, |i| i as i32)))
        })),
        Some(|cx, t, a| {
            let target_idx = cx.to_int32(arg(a, 0))?;
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                let opts = eval_collection(h, &LiveCollection { root: n, kind: LiveCollectionKind::Options });
                for (i, opt) in opts.into_iter().enumerate() {
                    h.attrs.option_selected.insert(opt, i as i32 == target_idx);
                }
                h.dirty.style = true;
                Ok(JsValue::UNDEFINED)
            })
        }));

    crate::collections_js::install(vm, h);
    crate::html_controls::install(vm, h);
    install_window_properties(vm, h);
}

fn child_iframes(h: &WebHost, doc: NodeId) -> Vec<NodeId> {
    let dom = &h.page.dom;
    dom.descendants(doc)
        .filter(|&n| n != doc && !h.frames.pending_setup.contains(&n) && dom.element_data(n).is_some_and(|e| e.is_html("iframe") || e.is_html("frame")))
        .collect()
}

pub(crate) fn make_frame_window_proto(vm: &mut Vm, h: &WebHost, doc: NodeId) -> ObjId {
    let mark = vm.temp_roots.len();
    let target = vm.alloc_ordinary(Some(h.protos["Window"]));
    vm.temp_roots.push(JsValue::from_obj(target));
    let handler = vm.new_object();
    vm.temp_roots.push(JsValue::from_obj(handler));
    let doc_id = u64::from(doc.0.get()) as f64;
    let doc_key = vm.atoms.intern("__docId");
    vm.define_value(handler, doc_key, JsValue::number(doc_id), PropFlags::HIDDEN);
    method(vm, handler, "has", 2, |cx, this, a| {
        let target_obj = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            if let Some(i) = parse_col_index(&name) {
                return with_host(cx, |vm, h| {
                    let Some(did) = this.as_obj().and_then(|o| crate::js_host::own(vm, o, "__docId").as_number()) else { return Ok(JsValue::FALSE); };
                    let doc = crate::shadow_js::node_id(did as u64);
                    Ok(JsValue::from_bool(i < child_iframes(h, doc).len()))
                });
            }
            if !name.is_empty() {
                let matched = with_host(cx, |vm, h| {
                    let Some(did) = this.as_obj().and_then(|o| crate::js_host::own(vm, o, "__docId").as_number()) else { return Ok(false); };
                    let doc = crate::shadow_js::node_id(did as u64);
                    let frames = child_iframes(h, doc);
                    Ok(frames.iter().any(|&f| h.page.dom.get_attr(f, "name") == Some(name.as_str()))
                        || !window_named_elements(&h.page.dom, doc, &name).is_empty())
                })?;
                if matched { return Ok(JsValue::TRUE); }
            }
        }
        cx.mop_has(target_obj, key).map(JsValue::from_bool)
    });
    let proxy = vm.alloc_proxy(Some(target), Some(handler), false, false);
    vm.temp_roots.truncate(mark);
    proxy
}

fn window_doc_for(vm: &Vm, h: &WebHost, receiver: JsValue) -> Option<NodeId> {
    let obj = receiver.as_obj()?;
    if obj == h.frames.root_global_or(vm) {
        Some(h.page.doc)
    } else {
        h.frames.by_window.get(&obj).and_then(|f| h.frames.by_iframe.get(f)).map(|st| st.doc)
    }
}

fn install_window_properties(vm: &mut Vm, h: &WebHost) {
    let win_proto = h.protos["Window"];
    accessor(vm, win_proto, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        let count = window_doc_for(vm, h, t).map_or(0, |doc| child_iframes(h, doc).len());
        Ok(JsValue::number(count as f64))
    })), None);
    let target = vm.alloc_ordinary(Some(h.protos["EventTarget"]));
    let handler = vm.new_object();
    method(vm, handler, "has", 2, |cx, _, a| {
        let target_obj = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if cx.mop_has(target_obj, key)? { return Ok(JsValue::TRUE); }
        if a[1].is_symbol() { return Ok(JsValue::FALSE); }
        let name = cx.to_string(a[1])?.to_string();
        if name.is_empty() { return Ok(JsValue::FALSE); }
        with_host(cx, |vm, h| {
            let Some(doc) = window_doc_for(vm, h, JsValue::from_obj(vm.global)) else { return Ok(JsValue::FALSE); };
            if let Some(i) = parse_col_index(&name) {
                if i < child_iframes(h, doc).len() { return Ok(JsValue::TRUE); }
            }
            if child_iframes(h, doc).iter().any(|&f| h.page.dom.get_attr(f, "name") == Some(name.as_str())) {
                return Ok(JsValue::TRUE);
            }
            Ok(JsValue::from_bool(!window_named_elements(&h.page.dom, doc, &name).is_empty()))
        })
    });
    method(vm, handler, "get", 3, |cx, _, a| {
        let target_obj = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if cx.mop_has(target_obj, key)? { return cx.get_prop(target_obj, key, a[2]); }
        if a[1].is_symbol() { return Ok(JsValue::UNDEFINED); }
        let name = cx.to_string(a[1])?.to_string();
        if name.is_empty() { return Ok(JsValue::UNDEFINED); }
        with_host(cx, |vm, h| {
            let Some(doc) = window_doc_for(vm, h, a[2]) else { return Ok(JsValue::UNDEFINED); };
            let frames = child_iframes(h, doc);
            if let Some(i) = parse_col_index(&name) {
                if let Some(&iframe) = frames.get(i) {
                    if let Some(win) = crate::frames::ensure_frame(vm, h, iframe)?.and_then(|st| st.window()) {
                        return Ok(JsValue::from_obj(win));
                    }
                }
            }
            if let Some(&iframe) = frames.iter().find(|&&f| h.page.dom.get_attr(f, "name") == Some(name.as_str())) {
                if let Some(win) = crate::frames::ensure_frame(vm, h, iframe)?.and_then(|st| st.window()) {
                    return Ok(JsValue::from_obj(win));
                }
            }
            let elems = window_named_elements(&h.page.dom, doc, &name);
            match elems.len() {
                0 => Ok(JsValue::UNDEFINED),
                1 => Ok(h.wrap_node(vm, elems[0])),
                _ => Ok(wrap_collection(vm, h, LiveCollection { root: doc, kind: LiveCollectionKind::WindowNamed(name) })),
            }
        })
    });
    let proxy = vm.alloc_proxy(Some(target), Some(handler), false, false);
    vm.set_object_proto(win_proto, Some(proxy));
}

fn set_attr_val(cx: &mut JsContext<'_>, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    let val = cx.to_string(v)?.to_string();
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        ce_attr(h, n, attr, Some(&val));
        crate::elem_bindings::changed(h, n, attr);
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, JsValue::UNDEFINED)
}
