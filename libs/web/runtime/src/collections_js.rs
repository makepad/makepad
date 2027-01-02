#![forbid(unsafe_code)]
//! Live `HTMLCollection` and `NodeList` (both live `childNodes` and static `querySelectorAll`) wrappers.
use crate::js_host::{accessor, arg, field, method, host_parts, with_host, HostClass, WebHost, WrapperKind};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, ObjId, PropFlags};
use makepad_web_dom::NodeId;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

#[derive(Clone)]
pub(crate) struct LiveCollection {
    pub root: NodeId,
    pub kind: LiveCollectionKind,
}

/// What the live collections read at one DOM generation hold, by root.
#[derive(Default)]
pub(crate) struct CollectionLists {
    generation: u64,
    by_root: HashMap<NodeId, Vec<(LiveCollectionKind, Rc<[NodeId]>)>>,
    documents: HashMap<NodeId, DocumentNames>,
}

/// Document named properties in tree order, with the id before the name of each element.
#[derive(Default)]
struct DocumentNames {
    order: Vec<Rc<str>>,
    items: HashMap<Rc<str>, Vec<NodeId>>,
}

impl DocumentNames {
    fn new(dom: &makepad_web_dom::Dom, doc: NodeId) -> Self {
        let mut names = Self::default();
        for n in dom.descendants(doc) {
            let Some(e) = dom.element_data(n) else { continue };
            if e.ns != makepad_web_dom::Namespace::Html { continue; }
            let name = e.attr("name").filter(|s| !s.is_empty());
            let id = match e.tag.as_str() {
                "object" => e.attr("id"),
                "img" if name.is_some() => e.attr("id"),
                "embed" | "form" | "iframe" | "img" => None,
                _ => continue,
            };
            for key in id.filter(|s| !s.is_empty() && Some(*s) != name).into_iter().chain(name) {
                if let Some(nodes) = names.items.get_mut(key) {
                    nodes.push(n);
                } else {
                    let key = Rc::<str>::from(key);
                    names.order.push(key.clone());
                    names.items.insert(key, vec![n]);
                }
            }
        }
        names
    }
}

impl CollectionLists {
    fn refresh(&mut self, generation: u64) {
        if self.generation == generation { return; }
        self.generation = generation;
        self.by_root.clear();
        self.documents.clear();
    }

    fn document(&mut self, dom: &makepad_web_dom::Dom, doc: NodeId) -> &DocumentNames {
        self.refresh(dom.generation());
        self.documents.entry(doc).or_insert_with(|| DocumentNames::new(dom, doc))
    }
}

pub(crate) fn document_names(h: &WebHost, doc: NodeId) -> Vec<Rc<str>> {
    h.page.collection_lists.borrow_mut().document(&h.page.dom, doc).order.clone()
}

pub(crate) enum DocumentItem {
    Single(NodeId),
    Group(NodeId, Rc<str>),
}

pub(crate) fn document_item(h: &WebHost, doc: NodeId, key: Rc<str>) -> Option<DocumentItem> {
    let mut lists = h.page.collection_lists.borrow_mut();
    let nodes = lists.document(&h.page.dom, doc).items.get(&key)?;
    Some(match nodes[..] {
        [one] => DocumentItem::Single(one),
        _ => DocumentItem::Group(doc, key),
    })
}

#[derive(Clone, PartialEq)]
pub(crate) enum LiveCollectionKind {
    Tag { query: String, html: bool },
    TagNs { ns: String, local: String },
    Class(Vec<String>),
    Forms,
    Scripts,
    Images,
    Applets,
    Links,
    Embeds,
    Anchors,
    All,
    AllNamed(String),
    Elements,
    /// The controls inside a `fieldset`.
    FieldsetElements,
    Children,
    ChildNodes,
    Options,
    WindowNamed(String),
    DocumentNamed(String),
    Name(String),
    /// The controls (or else images) of a form that one `id` or `name` names.
    FormNamed(String),
    TableBodies,
    TableRows,
    SectionRows,
    RowCells,
}

impl LiveCollectionKind {
    pub(crate) const CACHE_SLOTS: u8 = 12;

    fn is_node_list(&self) -> bool {
        matches!(self, Self::ChildNodes | Self::Name(_) | Self::FormNamed(_))
    }

    pub(crate) fn cache_slot(&self) -> Option<u8> {
        match self {
            Self::TableBodies => Some(0),
            Self::TableRows => Some(1),
            Self::SectionRows => Some(2),
            Self::RowCells => Some(3),
            Self::Forms => Some(4),
            Self::Scripts => Some(5),
            Self::Images => Some(6),
            Self::Links => Some(7),
            Self::Embeds => Some(8),
            Self::Anchors => Some(9),
            Self::All => Some(10),
            Self::Applets => Some(11),
            _ => None,
        }
    }
}

/// The nodes of a live collection. Read once per DOM generation, so a loop over an unchanged
/// collection costs O(1) a step; a list's every input (tree, attributes, form owners) moves the
/// generation when it changes.
pub(crate) fn eval_collection(h: &WebHost, col: &LiveCollection) -> Rc<[NodeId]> {
    let generation = h.page.dom.generation();
    let mut lists = h.page.collection_lists.borrow_mut();
    lists.refresh(generation);
    let known = lists.by_root.get(&col.root).and_then(|kinds| kinds.iter().find(|(kind, _)| *kind == col.kind));
    if let Some((_, nodes)) = known { return nodes.clone(); }
    let nodes: Rc<[NodeId]> = read_collection(h, col, &mut lists).into();
    lists.by_root.entry(col.root).or_default().push((col.kind.clone(), nodes.clone()));
    nodes
}

/// `collection[i]`. The first child is there without listing the others, as in a loop that
/// empties a node.
fn collection_item(h: &WebHost, col: &LiveCollection, i: usize) -> Option<NodeId> {
    let dom = &h.page.dom;
    match col.kind {
        LiveCollectionKind::ChildNodes if i == 0 => dom.first_child(col.root),
        LiveCollectionKind::Children if i == 0 => dom.children(col.root).find(|&c| dom.element_data(c).is_some()),
        _ => eval_collection(h, col).get(i).copied(),
    }
}

fn read_collection(h: &WebHost, col: &LiveCollection, lists: &mut CollectionLists) -> Vec<NodeId> {
    let dom = &h.page.dom;
    if dom.node(col.root).is_none() { return Vec::new(); }
    let html = |tag: &str| dom.descendants(col.root)
        .filter(|&n| dom.is_element(n, makepad_web_dom::Namespace::Html, tag)).collect();
    match &col.kind {
        LiveCollectionKind::Children => {
            dom.children(col.root).filter(|&c| dom.element_data(c).is_some()).collect()
        }
        LiveCollectionKind::ChildNodes => dom.children(col.root).collect(),
        LiveCollectionKind::Options => html("option"),
        LiveCollectionKind::TagNs { ns, local } => {
            dom.descendants(col.root).filter(|&n| {
                let Some(e) = dom.element_data(n) else { return false };
                let (uri, _) = h.element_namespace(n, e.ns);
                (ns == "*" || uri == ns) && (local == "*" || e.tag == *local)
            }).collect()
        }
        LiveCollectionKind::Tag { query, html } => {
            let html = *html;
            let lower = query.to_ascii_lowercase();
            dom.descendants(col.root).filter(|&n| {
                let Some(e) = dom.element_data(n) else { return false };
                if query == "*" { return true; }
                let (uri, prefix) = h.element_namespace(n, e.ns);
                let is_html_el = html && uri == makepad_web_dom::HTML_NAMESPACE;
                let needle = if is_html_el { lower.as_str() } else { query.as_str() };
                match prefix {
                    Some(p) => needle.strip_prefix(p).and_then(|s| s.strip_prefix(':')) == Some(e.tag.as_str()),
                    None => e.tag == needle,
                }
            }).collect()
        }
        LiveCollectionKind::Class(classes) => {
            if classes.is_empty() { return Vec::new(); }
            let quirks = dom.quirks_mode(h.owner_document(col.root)) == makepad_web_dom::QuirksMode::Quirks;
            dom.descendants(col.root).filter(|&n| {
                let Some(e) = dom.element_data(n) else { return false };
                classes.iter().all(|k| {
                    if quirks { e.classes.iter().any(|c| c.eq_ignore_ascii_case(k)) } else { e.has_class(k) }
                })
            }).collect()
        }
        LiveCollectionKind::Forms => html("form"),
        LiveCollectionKind::Scripts => html("script"),
        LiveCollectionKind::Images => html("img"),
        // HTML retains document.applets as an empty collection, even for obsolete markup.
        LiveCollectionKind::Applets => Vec::new(),
        LiveCollectionKind::Embeds => html("embed"),
        LiveCollectionKind::Links => dom.descendants(col.root).filter(|&n| dom.element_data(n)
            .is_some_and(|e| (e.is_html("a") || e.is_html("area")) && e.attr("href").is_some())).collect(),
        LiveCollectionKind::Anchors => dom.descendants(col.root).filter(|&n| dom.element_data(n)
            .is_some_and(|e| e.is_html("a") && e.attr("name").is_some())).collect(),
        LiveCollectionKind::All => dom.descendants(col.root).filter(|&n| dom.element_data(n).is_some()).collect(),
        LiveCollectionKind::AllNamed(name) => all_named_elements(dom, col.root, name).collect(),
        LiveCollectionKind::Elements => {
            let scope = crate::js_host::arena_root(dom, col.root);
            let doc = h.owner_document(col.root);
            dom.descendants(scope).filter(|&n| {
                let Some(e) = dom.element_data(n) else { return false };
                crate::platform_js::is_listed(e) && !(e.is_html("input") && crate::form_build::input_type(e) == "image")
                    && crate::interaction::form_owner(dom, doc, n) == Some(col.root)
            }).collect()
        }
        LiveCollectionKind::FieldsetElements => dom.descendants(col.root)
            .filter(|&n| dom.element_data(n).is_some_and(crate::platform_js::is_listed)).collect(),
        LiveCollectionKind::WindowNamed(name) => window_named_elements(dom, col.root, name),
        LiveCollectionKind::DocumentNamed(name) => lists.document(dom, col.root).items.get(name.as_str()).cloned().unwrap_or_default(),
        LiveCollectionKind::Name(name) => dom
            .descendants(col.root)
            .filter(|&n| dom.element_data(n).is_some_and(|e| e.ns == makepad_web_dom::Namespace::Html && e.attr("name") == Some(name.as_str())))
            .collect(),
        LiveCollectionKind::FormNamed(name) => {
            let named = |n: &NodeId| dom.element_data(*n).is_some_and(|e| e.attr("id") == Some(name) || e.attr("name") == Some(name));
            let elements = LiveCollection { root: col.root, kind: LiveCollectionKind::Elements };
            let mut found: Vec<NodeId> = read_collection(h, &elements, lists).into_iter().filter(named).collect();
            if found.is_empty() {
                found = dom.descendants(col.root).filter(|&n| dom.is_element(n, makepad_web_dom::Namespace::Html, "img") && named(&n)).collect();
            }
            found
        }
        LiveCollectionKind::TableBodies
        | LiveCollectionKind::TableRows
        | LiveCollectionKind::SectionRows
        | LiveCollectionKind::RowCells => crate::html_controls::eval_table_collection(dom, col.root, &col.kind),
    }
}

pub(crate) fn window_named_elements(dom: &makepad_web_dom::Dom, doc: NodeId, key: &str) -> Vec<NodeId> {
    if key.is_empty() { return Vec::new(); }
    dom.descendants(doc).filter(|&n| n != doc).filter(|&n| {
        let Some(e) = dom.element_data(n) else { return false };
        if e.attr("id") == Some(key) { return true; }
        e.ns == makepad_web_dom::Namespace::Html
            && matches!(e.tag.as_str(), "embed" | "form" | "img" | "object")
            && e.attr("name") == Some(key)
    }).collect()
}

/// Named properties follow tree order, id before name. Only a subset of HTML
/// elements contribute a name to document.all.
fn element_names(e: &makepad_web_dom::ElementData, all: bool) -> impl Iterator<Item = &str> {
    let named = e.ns == makepad_web_dom::Namespace::Html && (!all || is_all_named_tag(&e.tag));
    e.attr("id").into_iter().chain(if named { e.attr("name") } else { None }).filter(|s| !s.is_empty())
}

fn collection_supported_names(h: &WebHost, nodes: &[NodeId], all: bool) -> Vec<String> {
    let mut seen = HashSet::new();
    nodes.iter().filter_map(|&n| h.page.dom.element_data(n))
        .flat_map(|e| element_names(e, all))
        .filter(|&name| seen.insert(name)).map(str::to_owned).collect()
}

fn collection_named_item(h: &WebHost, nodes: &[NodeId], key: &str) -> Option<NodeId> {
    if key.is_empty() { return None; }
    nodes.iter().copied().find(|&n| h.page.dom.element_data(n)
        .is_some_and(|e| element_names(e, false).any(|name| name == key)))
}

/// A nonnegative integer in canonical decimal spelling (no sign or leading zero).
pub(crate) fn canonical_index(name: &str) -> Option<usize> {
    if name.starts_with('+') || (name.len() > 1 && name.starts_with('0')) { return None; }
    name.parse().ok()
}

pub(crate) fn parse_col_index(name: &str) -> Option<usize> {
    canonical_index(name).filter(|&i| i < u32::MAX as usize)
}

pub(crate) fn readonly_descriptor(vm: &mut Vm, value: JsValue, enumerable: bool) -> JsValue {
    let desc = vm.new_object();
    field(vm, desc, "value", value);
    field(vm, desc, "enumerable", JsValue::from_bool(enumerable));
    field(vm, desc, "configurable", JsValue::TRUE);
    field(vm, desc, "writable", JsValue::FALSE);
    JsValue::from_obj(desc)
}

pub(crate) fn wrap_children(vm: &mut Vm, h: &mut WebHost, root: NodeId) -> JsValue {
    if let Some(obj) = h.wrapper(root, WrapperKind::Children) {
        return JsValue::from_obj(obj);
    }
    let v = wrap_collection(vm, h, LiveCollection { root, kind: LiveCollectionKind::Children });
    if let Some(obj) = v.as_obj() { h.cache_wrapper(root, WrapperKind::Children, obj); }
    v
}

pub(crate) fn wrap_live_nodelist(vm: &mut Vm, h: &mut WebHost, col: LiveCollection) -> JsValue {
    let id = h.fresh_id();
    h.collections.insert(id, col);
    let proto = h.proto(vm, "NodeList");
    let target = h.alloc_with_proto(vm, HostClass::HtmlCollection, proto, id, vec![]);
    vm.temp_roots.push(target);
    let handler = h.realm_intrinsics(vm).collection_handler;
    let proxy = vm.alloc_proxy(target.as_obj(), Some(handler), false, false);
    vm.temp_roots.pop();
    JsValue::from_obj(proxy)
}

pub(crate) fn wrap_child_nodes(vm: &mut Vm, h: &mut WebHost, root: NodeId) -> JsValue {
    if let Some(obj) = h.wrapper(root, WrapperKind::ChildNodes) {
        return JsValue::from_obj(obj);
    }
    let id = h.fresh_id();
    h.collections.insert(id, LiveCollection { root, kind: LiveCollectionKind::ChildNodes });
    let proto = h.proto(vm, "NodeList");
    let target = h.alloc_with_proto(vm, HostClass::HtmlCollection, proto, id, vec![]);
    vm.temp_roots.push(target);
    let handler = h.realm_intrinsics(vm).collection_handler;
    let proxy = vm.alloc_proxy(target.as_obj(), Some(handler), false, false);
    vm.temp_roots.pop();
    h.cache_wrapper(root, WrapperKind::ChildNodes, proxy);
    JsValue::from_obj(proxy)
}

pub(crate) fn wrap_node_list(vm: &mut Vm, h: &mut WebHost, nodes: Vec<NodeId>) -> JsValue {
    // A platform object whose one slot is the length: `length` is read through
    // `NodeList.prototype`, so it is not an own property.
    let proto = h.proto(vm, "NodeList");
    let len = JsValue::number(nodes.len() as f64);
    let list = h.alloc_with_proto(vm, HostClass::StaticNodeList, proto, 0, vec![len]);
    let obj = list.as_obj().unwrap();
    let mark = vm.temp_roots.len();
    vm.temp_roots.push(list);
    for (i, n) in nodes.into_iter().enumerate() {
        let w = h.wrap_node(vm, n);
        vm.temp_roots.push(w);
        vm.define_value(obj, Atom::from_index(i as u32).unwrap(), w, PropFlags::DEFAULT);
    }
    vm.temp_roots.truncate(mark);
    list
}

fn is_all_named_tag(tag: &str) -> bool {
    matches!(
        tag,
        "a" | "button" | "embed" | "form" | "frame" | "frameset" | "iframe" | "img" | "input"
            | "map" | "meta" | "object" | "select" | "textarea"
    )
}

fn all_named_elements<'a>(dom: &'a makepad_web_dom::Dom, root: NodeId, key: &'a str) -> impl Iterator<Item = NodeId> + 'a {
    dom.descendants(root).filter(move |&n| dom.element_data(n)
        .is_some_and(|e| element_names(e, true).any(|name| name == key)))
}

fn all_named_value(vm: &mut Vm, h: &mut WebHost, root: NodeId, key: &str) -> Option<JsValue> {
    if key.is_empty() { return None; }
    let (first, multiple) = {
        let mut nodes = all_named_elements(&h.page.dom, root, key);
        (nodes.next()?, nodes.next().is_some())
    };
    if !multiple { return Some(h.wrap_node(vm, first)); }
    Some(wrap_collection(vm, h, LiveCollection { root, kind: LiveCollectionKind::AllNamed(key.to_owned()) }))
}

pub(crate) fn wrap_html_all_collection(vm: &mut Vm, h: &mut WebHost, root: NodeId) -> JsValue {
    let id = h.fresh_id();
    h.note_collection_slot(root, LiveCollectionKind::All.cache_slot().unwrap());
    h.collections.insert(id, LiveCollection { root, kind: LiveCollectionKind::All });
    let proto = h.proto(vm, "HTMLAllCollection");
    let target = h.alloc_with_proto(vm, HostClass::HtmlCollection, proto, id, vec![]);
    vm.temp_roots.push(target);
    let handler = h.intrinsics.unwrap().collection_handler;
    let proxy = vm.alloc_html_dda_proxy(target.as_obj(), Some(handler));
    vm.temp_roots.pop();
    JsValue::from_obj(proxy)
}

fn all_item(cx: &mut JsContext, target: JsValue, arg_val: JsValue) -> JsResult<JsValue> {
    if arg_val.is_undefined() {
        return Ok(JsValue::NULL);
    }
    let name = cx.to_string(arg_val)?;
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, target, HostClass::HtmlCollection)?;
    let col = &h.collections[&id];
    if let Some(i) = parse_col_index(&name) {
        return Ok(collection_item(h, col, i).map_or(JsValue::NULL, |n| h.wrap_node(vm, n)));
    }
    Ok(all_named_value(vm, h, col.root, &name).unwrap_or(JsValue::NULL))
}

pub(crate) fn wrap_collection(vm: &mut Vm, h: &mut WebHost, col: LiveCollection) -> JsValue {
    let id = h.fresh_id();
    wrap_collection_as(vm, h, id, col)
}

/// What a `getElementsBy*` query of `root` hands out.
pub(crate) fn query_collection(vm: &mut Vm, h: &mut WebHost, root: NodeId, kind: LiveCollectionKind) -> JsValue {
    if let Some(obj) = h.last_query(root, &kind) { return JsValue::from_obj(obj); }
    let id = h.fresh_id();
    let v = wrap_collection_as(vm, h, id, LiveCollection { root, kind: kind.clone() });
    if let Some(obj) = v.as_obj() { h.set_last_query(root, kind, id, obj); }
    v
}

fn wrap_collection_as(vm: &mut Vm, h: &mut WebHost, id: u64, col: LiveCollection) -> JsValue {
    if let Some(slot) = col.kind.cache_slot() { h.note_collection_slot(col.root, slot); }
    h.collections.insert(id, col);
    let target = h.alloc(vm, HostClass::HtmlCollection, id, vec![]);
    vm.temp_roots.push(target);
    let handler = h.realm_intrinsics(vm).collection_handler;
    let proxy = vm.alloc_proxy(target.as_obj(), Some(handler), false, false);
    vm.temp_roots.pop();
    JsValue::from_obj(proxy)
}

/// Indexed properties always shadow the prototype. Named properties are visible
/// only if there is no ordinary property with that key.
enum CollectionKey {
    Index(usize),
    Name(Rc<str>),
}

impl CollectionKey {
    fn parse(cx: &mut JsContext, key: JsValue) -> JsResult<Option<Self>> {
        if key.is_symbol() { return Ok(None); }
        let name = cx.to_string(key)?;
        Ok(Some(match parse_col_index(&name) {
            Some(i) => Self::Index(i),
            None => Self::Name(name),
        }))
    }

    fn visible(cx: &mut JsContext, target: JsValue, key: JsValue) -> JsResult<Option<Self>> {
        let property = Self::parse(cx, key)?;
        if let Some(Self::Name(_)) = property {
            let atom = cx.to_property_key(key)?;
            if cx.mop_has(target.as_obj().unwrap(), atom)? { return Ok(None); }
        }
        Ok(property)
    }

    /// Membership needs only the first matching node, without creating any JS wrappers.
    fn first(&self, h: &WebHost, col: &LiveCollection) -> Option<NodeId> {
        match self {
            Self::Index(i) => collection_item(h, col, *i),
            Self::Name(name) if name.is_empty() || col.kind.is_node_list() => None,
            Self::Name(name) if matches!(col.kind, LiveCollectionKind::All) =>
                all_named_elements(&h.page.dom, col.root, name).next(),
            Self::Name(name) => collection_named_item(h, &eval_collection(h, col), name),
        }
    }

    fn exists(&self, cx: &mut JsContext, target: JsValue) -> JsResult<bool> {
        let (vm, h) = host_parts(cx)?;
        let id = h.receiver_id(vm, target, HostClass::HtmlCollection)?;
        Ok(self.first(h, &h.collections[&id]).is_some())
    }

    fn value(&self, cx: &mut JsContext, target: JsValue) -> JsResult<Option<JsValue>> {
        let (vm, h) = host_parts(cx)?;
        let id = h.receiver_id(vm, target, HostClass::HtmlCollection)?;
        let col = &h.collections[&id];
        if let (Self::Name(name), LiveCollectionKind::All) = (self, &col.kind) {
            return Ok(all_named_value(vm, h, col.root, name));
        }
        Ok(self.first(h, col).map(|n| h.wrap_node(vm, n)))
    }

    /// Even an out-of-range index cannot be created by assignment or definition.
    fn blocks_write(cx: &mut JsContext, target: JsValue, key: JsValue) -> JsResult<bool> {
        match Self::visible(cx, target, key)? {
            None => Ok(false),
            Some(Self::Index(_)) => Ok(true),
            Some(property) => property.exists(cx, target),
        }
    }
}

pub(crate) fn build_collection_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.new_object();
    method(vm, handler, "get", 3, |cx, _, a| {
        if let Some(property) = CollectionKey::visible(cx, a[0], a[1])? {
            return Ok(property.value(cx, a[0])?.unwrap_or(JsValue::UNDEFINED));
        }
        let key = cx.to_property_key(a[1])?;
        cx.get_prop(a[0].as_obj().unwrap(), key, a[2])
    });
    method(vm, handler, "apply", 3, |cx, _, a| {
        let first = cx.get_index(a[2], 0)?;
        all_item(cx, a[0], first)
    });
    method(vm, handler, "set", 4, |cx, _, a| {
        let on_self = with_host(cx, |vm, h| {
            Ok(h.try_id(vm, a[0], HostClass::HtmlCollection) == h.try_id(vm, a[3], HostClass::HtmlCollection))
        })?;
        if on_self && CollectionKey::blocks_write(cx, a[0], a[1])? { return Ok(JsValue::FALSE); }
        let key = cx.to_property_key(a[1])?;
        cx.set_prop(a[0].as_obj().unwrap(), key, a[2], a[3]).map(JsValue::from_bool)
    });
    method(vm, handler, "defineProperty", 3, |cx, _, a| {
        if CollectionKey::blocks_write(cx, a[0], a[1])? { return Ok(JsValue::FALSE); }
        let reflect = crate::js_host::own(cx.vm, cx.vm.global, "Reflect");
        let Some(object) = reflect.as_obj() else { return Ok(JsValue::FALSE) };
        let def = crate::js_host::own(cx.vm, object, "defineProperty");
        cx.call(def, reflect, a)
    });
    method(vm, handler, "deleteProperty", 2, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if let Some(property) = CollectionKey::parse(cx, a[1])? {
            if property.exists(cx, a[0])? && cx.vm.get_own(target, key).is_none() {
                return Ok(JsValue::FALSE);
            }
        }
        cx.mop_delete(target, key).map(JsValue::from_bool)
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        let key = cx.to_property_key(a[1])?;
        if cx.mop_has(a[0].as_obj().unwrap(), key)? { return Ok(JsValue::TRUE); }
        let Some(property) = CollectionKey::parse(cx, a[1])? else { return Ok(JsValue::FALSE) };
        property.exists(cx, a[0]).map(JsValue::from_bool)
    });
    method(vm, handler, "getOwnPropertyDescriptor", 2, |cx, _, a| {
        if let Some(property) = CollectionKey::visible(cx, a[0], a[1])? {
            let Some(value) = property.value(cx, a[0])? else { return Ok(JsValue::UNDEFINED) };
            return Ok(readonly_descriptor(cx.vm, value, matches!(property, CollectionKey::Index(_))));
        }
        let object = crate::js_host::own(cx.vm, cx.vm.global, "Object");
        let Some(ctor) = object.as_obj() else { return Ok(JsValue::UNDEFINED) };
        let descriptor = crate::js_host::own(cx.vm, ctor, "getOwnPropertyDescriptor");
        cx.call(descriptor, object, a)
    });
    method(vm, handler, "ownKeys", 1, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let (len, names) = with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, a[0], HostClass::HtmlCollection)?;
            let col = &h.collections[&id];
            let nodes = eval_collection(h, col);
            let names = if col.kind.is_node_list() {
                Vec::new()
            } else {
                collection_supported_names(h, &nodes, matches!(col.kind, LiveCollectionKind::All))
            };
            Ok((nodes.len(), names))
        })?;
        let mut seen = HashSet::with_capacity(len + names.len());
        let mut keys = Vec::with_capacity(len + names.len());
        for i in 0..len {
            let s = i.to_string();
            seen.insert(cx.vm.atoms.intern(&s));
            keys.push(cx.vm.new_string(&s));
        }
        for name in names {
            if parse_col_index(&name).is_some() { continue; }
            let atom = cx.vm.atoms.intern(&name);
            if !cx.mop_has(target, atom)? {
                seen.insert(atom);
                keys.push(cx.vm.new_string(&name));
            }
        }
        for atom in cx.mop_own_keys(target)? {
            if seen.insert(atom) {
                let val = if cx.vm.atoms.is_symbol(atom) {
                    JsValue::from_sym(makepad_js::SymId(atom.0))
                } else {
                    let s = cx.vm.atoms.to_rc(atom);
                    cx.vm.new_string(&s)
                };
                keys.push(val);
            }
        }
        Ok(JsValue::from_obj(cx.vm.new_array(keys)))
    });
    handler
}

fn collection_length(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::HtmlCollection)?;
    Ok(JsValue::number(eval_collection(h, &h.collections[&id]).len() as f64))
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let p = h.bootstrap_root_proto("HTMLCollection");
    accessor(vm, p, "length", Some(collection_length), None);
    method(vm, p, "item", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let i = cx.to_uint32(arg(a, 0))? as usize;
        let (vm, h) = host_parts(cx)?;
        let id = h.receiver_id(vm, t, HostClass::HtmlCollection)?;
        Ok(collection_item(h, &h.collections[&id], i).map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
    });
    method(vm, p, "namedItem", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let key = cx.to_string(arg(a, 0))?;
        let (vm, h) = host_parts(cx)?;
        let id = h.receiver_id(vm, t, HostClass::HtmlCollection)?;
        let nodes = eval_collection(h, &h.collections[&id]);
        Ok(collection_named_item(h, &nodes, &key).map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
    });
    vm.define_value(p, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);

    let all = h.bootstrap_root_proto("HTMLAllCollection");
    accessor(vm, all, "length", Some(collection_length), None);
    method(vm, all, "item", 0, |cx, t, a| all_item(cx, t, arg(a, 0)));
    method(vm, all, "namedItem", 1, |cx, t, a| {
        let key = cx.to_string(arg(a, 0))?;
        let (vm, h) = host_parts(cx)?;
        let id = h.receiver_id(vm, t, HostClass::HtmlCollection)?;
        let root = h.collections[&id].root;
        Ok(all_named_value(vm, h, root, &key).unwrap_or(JsValue::NULL))
    });
    vm.define_value(all, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);

    let nl = h.bootstrap_root_proto("NodeList");
    accessor(vm, nl, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        if h.try_id(vm, t, HostClass::StaticNodeList).is_some() {
            return Ok(crate::js_host::internal(vm, t, 0));
        }
        if let Some(id) = h.try_id(vm, t, HostClass::HtmlCollection) {
            return Ok(JsValue::number(eval_collection(h, &h.collections[&id]).len() as f64));
        }
        Err(vm.type_error("Illegal invocation"))
    })), None);
    method(vm, nl, "item", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        with_host(cx, |vm, h| {
            if h.try_id(vm, t, HostClass::StaticNodeList).is_some() || h.try_id(vm, t, HostClass::HtmlCollection).is_some() { return Ok(()); }
            Err(vm.type_error("Illegal invocation"))
        })?;
        let i = cx.to_uint32(a[0])? as usize;
        let v = cx.get_index(t, i)?;
        Ok(if v.is_undefined() { JsValue::NULL } else { v })
    });
    let ap = vm.realm.array_proto;
    for name in ["forEach", "values", "keys", "entries"] {
        let f = crate::js_host::own(vm, ap, name);
        let atom = vm.atoms.intern(name);
        vm.define_value(nl, atom, f, PropFlags::DEFAULT);
    }
    vm.define_value(nl, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
}

#[cfg(test)]
#[test]
fn a_live_collection_is_read_once_per_dom_generation() {
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};
    let mut p = crate::PageSession::new(Size::new(320., 240.), crate::RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://list.test/".into(),
        html: "<body><p class=a>1</p><p class='a b'>2</p><div id=d>x<b></b>y</div></body>".into() }, &mut FixedTextMeasurer);
    let h = &mut p.host;
    let (doc, d) = (h.page.doc, h.page.dom.get_element_by_id(h.page.doc, "d").unwrap());
    let class = |name: &str| LiveCollection { root: doc, kind: LiveCollectionKind::Class(vec![name.into()]) };
    let (a, b) = (eval_collection(h, &class("a")), eval_collection(h, &class("b")));
    assert_eq!((a.len(), b.len()), (2, 1));
    assert!(Rc::ptr_eq(&a, &eval_collection(h, &class("a"))), "no mutation, no walk");
    h.page.dom.set_attr(a[1], "class", "b");
    assert_eq!((eval_collection(h, &class("a")).len(), eval_collection(h, &class("b")).len()), (1, 1));
    // Emptying a node by its first child reads no list.
    let nodes = LiveCollection { root: d, kind: LiveCollectionKind::ChildNodes };
    let children = LiveCollection { root: d, kind: LiveCollectionKind::Children };
    assert_eq!(collection_item(h, &children, 0), eval_collection(h, &children).first().copied());
    while let Some(first) = collection_item(h, &nodes, 0) { h.page.dom.remove_child(d, first).unwrap(); }
    assert!(eval_collection(h, &nodes).is_empty() && collection_item(h, &children, 0).is_none());
}
