#![forbid(unsafe_code)]
//! Document-owned WebMCP contexts. Only the host starts a call and grants interaction.
use crate::a11y::sanitize_untrusted;
use crate::a11y_tree::{node_bounds_and_clip, probe_hit_point};
use crate::events_js::{dispatch, LiveEvent};
use crate::form_build::{assign_value, input_type, options};
use crate::js_host::{accessor, arg, field, method, prop, host_parts, with_host, WebHost};
use crate::locks_js::{bool_opt, bound, dom_error, native};
use crate::messaging_js::{define_interface, illegal};
use crate::session::{Events, PageSession};
use crate::RuntimeEvent;
use makepad_js::{error::JsResult, vm::Vm, GcTracer, JsContext, JsValue, ObjId};
use makepad_strict_json::{nesting_depth, obj, parse_depth, s, Value, TOOL_JSON_DEPTH};
use makepad_web_css::{Display, Visibility};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_types::{webmcp::*, Point, TextMeasurer};
use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

const SCHEMA_DEPTH: u32 = 16;

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::F64(n) => Some(*n),
        Value::Int(n) => Some(*n as f64),
        _ => None,
    }
}

// Unsupported assertions fail closed. The same subset is used at registration,
// during site decoding and before the callback receives its first argument.
fn check_schema(schema: &Value) -> bool {
    let Value::Obj(fields) = schema else { return false };
    let kind = schema.get("type").and_then(Value::as_str);
    fields.iter().all(|(key, value)| match key.as_str() {
        "type" => matches!(kind, Some("string" | "boolean" | "null" | "number" | "integer" | "object" | "array")),
        "properties" => matches!(value, Value::Obj(properties) if properties.iter().all(|(_, v)| check_schema(v))),
        "required" => value.as_arr().is_some_and(|keys| keys.iter().all(|k| k.as_str().is_some())),
        "additionalProperties" => value.as_bool().is_some() || check_schema(value),
        "items" => check_schema(value),
        "enum" => value.as_arr().is_some_and(|v| !v.is_empty()),
        "const" | "default" | "examples" => true,
        "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => number(value).is_some(),
        "minLength" | "maxLength" | "minItems" | "maxItems" => value.as_u64().is_some(),
        "title" | "description" | "$schema" | "$id" | "format" => value.as_str().is_some(),
        "pattern" => value.as_str().is_some_and(|p| makepad_js::regexp::compile(p, "u").is_ok()),
        "readOnly" | "writeOnly" | "deprecated" => value.as_bool().is_some(),
        _ => false,
    })
}

fn parse_schema(json: &str) -> Option<Value> {
    if json.len() > MAX_WEBMCP_SCHEMA_BYTES || nesting_depth(json.as_bytes()) > SCHEMA_DEPTH { return None; }
    let schema = parse_depth(json.as_bytes(), SCHEMA_DEPTH).ok()?;
    (schema.get("type")?.as_str()? == "object" && check_schema(&schema)).then_some(schema)
}

/// Checks the bounded object schema accepted by the WebMCP execution path.
pub fn valid_webmcp_schema(json: &str) -> bool { parse_schema(json).is_some() }

fn matches_schema(schema: &Value, value: &Value, fuel: &mut u64) -> bool {
    let matches_type = match schema.get("type").and_then(Value::as_str) {
        Some("object") => matches!(value, Value::Obj(_)),
        Some("array") => matches!(value, Value::Arr(_)),
        Some("string") => matches!(value, Value::Str(_)),
        Some("boolean") => matches!(value, Value::Bool(_)),
        Some("number") => number(value).is_some(),
        Some("integer") => number(value).is_some_and(|n| n.fract() == 0.),
        Some("null") => value.is_null(),
        None => true,
        _ => false,
    };
    if !matches_type || schema.get("const").is_some_and(|v| v != value)
        || schema.get("enum").and_then(Value::as_arr).is_some_and(|vs| !vs.contains(value)) { return false; }
    let limit = |key| schema.get(key).and_then(Value::as_u64);
    let bound = |key| schema.get(key).and_then(number);
    match value {
        Value::Obj(fields) => {
            if let Some(keys) = schema.get("required").and_then(Value::as_arr) {
                if keys.iter().any(|k| k.as_str().and_then(|k| value.get(k)).is_none()) { return false; }
            }
            fields.iter().all(|(key, v)| {
                if let Some(rule) = schema.get("properties").and_then(|p| p.get(key)) {
                    matches_schema(rule, v, fuel)
                } else {
                    match schema.get("additionalProperties") {
                        None => true,
                        Some(Value::Bool(b)) => *b,
                        Some(rule) => matches_schema(rule, v, fuel),
                    }
                }
            })
        }
        Value::Arr(items) => {
            let len = items.len() as u64;
            limit("minItems").is_none_or(|n| len >= n) && limit("maxItems").is_none_or(|n| len <= n)
                && schema.get("items").is_none_or(|rule| items.iter().all(|v| matches_schema(rule, v, fuel)))
        }
        Value::Str(text) => {
            let len = text.chars().count() as u64;
            limit("minLength").is_none_or(|n| len >= n) && limit("maxLength").is_none_or(|n| len <= n)
                && schema.get("pattern").and_then(Value::as_str).is_none_or(|p| {
                    makepad_js::regexp::compile(p, "u").is_ok_and(|re|
                        matches!(makepad_js::regexp::exec::exec(&re, text, 0, fuel), Ok(Some(_))))
                })
        }
        _ => number(value).is_none_or(|n| {
            bound("minimum").is_none_or(|b| n >= b) && bound("maximum").is_none_or(|b| n <= b)
                && bound("exclusiveMinimum").is_none_or(|b| n > b) && bound("exclusiveMaximum").is_none_or(|b| n < b)
        }),
    }
}

struct Tool {
    descriptor: WebMcpToolDescriptor,
    execute: JsValue,
}

struct Context {
    object: ObjId,
    tools: BTreeMap<String, Tool>,
}

struct Call {
    id: u64,
    name: String,
    deadline: Instant,
    confirmed: bool,
    client: Option<ObjId>,
    submit_event: Option<ObjId>,
    response: Option<JsValue>,
    password: bool,
    submitted: bool,
    outcome: Option<WebMcpOutcome>,
}

#[derive(Default)]
pub(crate) struct ModelContexts {
    documents: HashMap<NodeId, Context>,
    opened: Option<u64>,
    // A listener needs change detection only after its first listing. Never
    // use these descriptors or node IDs to authorize or execute a call.
    listed_forms: Option<Vec<WebMcpToolDescriptor>>,
    // DOM edits change schemas, paint and scroll can change hit testing.
    listed_at: Option<(u64, u64, (u64, u64, Point))>,
    form_generation: Option<u64>,
    forms: Vec<NodeId>,
    pub(crate) filled_password: bool,
    call: Option<Call>,
}

impl ModelContexts {
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        for context in self.documents.values() {
            tr.mark_obj(context.object);
            for tool in context.tools.values() { tr.mark_value(tool.execute); }
        }
        if let Some(call) = &self.call {
            if let Some(obj) = call.client { tr.mark_obj(obj); }
            if let Some(obj) = call.submit_event { tr.mark_obj(obj); }
            if let Some(v) = call.response { tr.mark_value(v); }
        }
    }

    pub(crate) fn clear_document(&mut self, doc: NodeId) { self.documents.remove(&doc); }

    pub(crate) fn redact_console(&self) -> bool { self.call.as_ref().is_some_and(|c| c.password) }

    fn abort(&mut self, name: Option<&str>) {
        if let Some(c) = self.call.as_mut().filter(|c| name.is_none_or(|n| n == c.name)) {
            c.outcome = Some(failure(WebMcpErrorCode::Aborted, "AbortError"));
        }
    }
}

impl WebHost {
    pub(crate) fn document_incarnation(&self) -> u64 {
        self.webmcp.opened.unwrap_or_else(|| self.page.dom.dom_id())
    }

    pub(crate) fn webmcp_open(&mut self, doc: NodeId) {
        self.webmcp.clear_document(doc);
        if doc == self.page.doc {
            self.webmcp.call = None;
            self.webmcp.listed_forms = None;
            self.tools_changed(0);
            // document.open reuses the arena. Reserve a fresh process-wide document
            // identity from the same allocator as ordinary navigation.
            self.webmcp.opened = Some(Dom::new_document().0.dom_id());
        }
    }

    pub(crate) fn webmcp_retire(&mut self, events: &mut Events) {
        if !self.webmcp.documents.is_empty() || self.webmcp.call.is_some() || self.webmcp.listed_forms.is_some() {
            events.push(RuntimeEvent::WebMcpToolsChanged { doc_incarnation: self.document_incarnation(), tool_count: 0 });
        }
        self.webmcp = ModelContexts {
            opened: self.webmcp.opened, filled_password: self.webmcp.filled_password, ..Default::default()
        };
    }

    pub(crate) fn update_webmcp(&mut self, events: &mut Events) {
        let doc = self.page.doc;
        if self.webmcp.documents.len() > usize::from(self.webmcp.documents.contains_key(&doc)) {
            let frames = &self.frames;
            self.webmcp.documents.retain(|&id, _| id == doc ||
                frames.frame_of_doc(id).and_then(|f| frames.by_iframe.get(&f)).is_some_and(|f| f.active && f.doc == id));
        }
        if self.webmcp.listed_forms.is_none() || (self.webmcp.forms.is_empty()
            && self.webmcp.form_generation == Some(self.page.dom.tree_generation())) { return; }
        let stamp = self.form_stamp();
        if self.webmcp.listed_at == Some(stamp) { return; }
        self.webmcp.listed_at = Some(stamp);
        let tools = self.webmcp_tools();
        let tool_count = tools.len() as u32;
        let forms = tools.into_iter().filter_map(|(t, _)|
            matches!(t.source, WebMcpSource::DeclarativeForm { .. }).then_some(t)).collect::<Vec<_>>();
        if self.webmcp.listed_forms.as_ref() != Some(&forms) {
            self.webmcp.listed_forms = Some(forms);
            events.push(RuntimeEvent::WebMcpToolsChanged { doc_incarnation: self.document_incarnation(), tool_count });
        }
    }

    fn form_stamp(&self) -> (u64, u64, (u64, u64, Point)) {
        (self.page.dom.generation(), self.paint_cache.structure_gen, crate::session::geometry_stamp(self))
    }

    fn tools_changed(&mut self, count: usize) {
        // A newly registered name may shadow a form, or displace one at the limit.
        self.webmcp.listed_at = None;
        self.events_out.push(RuntimeEvent::WebMcpToolsChanged {
            doc_incarnation: self.document_incarnation(), tool_count: count as u32,
        });
    }

    fn webmcp_allowed(&self, doc: NodeId) -> bool {
        if !self.is_active_doc(doc) || !self.scripts_allowed(doc) || !self.sandbox_allows(doc, "allow-same-origin")
            || self.frames.unloading.contains(&doc) || self.frames.terminating.contains(&doc) { return false; }
        let trusted = |doc| makepad_web_net::Url::parse(&self.document_origin(doc).to_string())
            .is_ok_and(|u| matches!(u.scheme(), "https" | "http") && makepad_web_net::is_potentially_trustworthy(&u));
        trusted(doc) && (doc == self.page.doc || (trusted(self.page.doc) && self.doc_policy(doc).secure))
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() { return; }
    let proto = define_interface(vm, h, "ModelContext", "", illegal);
    method(vm, proto, "registerTool", 1, register);
    method(vm, proto, "unregisterTool", 1, unregister);
    method(vm, proto, "provideContext", 1, provide);
    method(vm, proto, "clearContext", 0, clear);
    let client = define_interface(vm, h, "ModelContextClient", "", illegal);
    method(vm, client, "requestUserInteraction", 1, interact);
    let nav = h.proto(vm, "Navigator");
    accessor(vm, nav, "modelContext", Some(context), None);
}

fn context(cx: &mut JsContext, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let doc = crate::navigator_js::navigator_doc(vm, h, this)?;
    if !h.webmcp_allowed(doc) || h.doc_realm_id(doc) != vm.current_realm() {
        return Err(h.dom_exception(vm, "SecurityError", "WebMCP requires a secure document"));
    }
    let proto = h.proto(vm, "ModelContext");
    let context = h.webmcp.documents.entry(doc).or_insert_with(|| Context {
        object: vm.alloc_ordinary(Some(proto)), tools: BTreeMap::new(),
    });
    Ok(JsValue::from_obj(context.object))
}

fn receiver(vm: &mut Vm, h: &WebHost, this: JsValue) -> JsResult<NodeId> {
    let doc = h.webmcp.documents.iter().find_map(|(&doc, c)| (Some(c.object) == this.as_obj()).then_some(doc))
        .ok_or_else(|| vm.type_error("Illegal ModelContext receiver"))?;
    if h.doc_realm_id(doc) != vm.current_realm() || !h.webmcp_allowed(doc) {
        return Err(h.dom_exception(vm, "SecurityError", "Document is no longer active"));
    }
    Ok(doc)
}

fn stringify(cx: &mut JsContext, v: JsValue) -> JsResult<String> {
    cx.root(v);
    let stringify = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).json_stringify))?;
    let text = cx.call(JsValue::from_obj(stringify), JsValue::UNDEFINED, &[v])?;
    if !text.is_string() { return Err(cx.vm.type_error("Expected a JSON value")); }
    Ok(cx.to_string(text)?.to_string())
}

fn definition(cx: &mut JsContext, def: JsValue) -> JsResult<Tool> {
    cx.root(def);
    let name = prop(cx, def, "name")?;
    if !name.is_string() { return Err(cx.vm.type_error("Missing tool name")); }
    let name = cx.to_string(name)?.to_string();
    if !valid_webmcp_name(&name) { return Err(cx.vm.type_error("Invalid tool name")); }
    let desc = prop(cx, def, "description")?;
    if !desc.is_string() { return Err(cx.vm.type_error("Missing tool description")); }
    let description = cx.to_string(desc)?.to_string();
    if description.len() > MAX_WEBMCP_DESC_BYTES { return Err(cx.vm.type_error("Tool description too long")); }
    let schema = prop(cx, def, "inputSchema")?;
    let input_schema_json = if schema.is_undefined() { r#"{"type":"object"}"#.into() } else { stringify(cx, schema)? };
    if !valid_webmcp_schema(&input_schema_json) { return Err(cx.vm.type_error("Invalid tool input schema")); }
    let execute = prop(cx, def, "execute")?;
    if !cx.vm.is_callable(execute) { return Err(cx.vm.type_error("Expected a tool callback")); }
    cx.root(execute);
    let hints = prop(cx, def, "annotations")?;
    cx.root(hints);
    let annotations = WebMcpAnnotations {
        read_only_hint: bool_opt(cx, hints, "readOnlyHint")?,
        destructive_hint: bool_opt(cx, hints, "destructiveHint")?,
        idempotent_hint: bool_opt(cx, hints, "idempotentHint")?,
        open_world_hint: bool_opt(cx, hints, "openWorldHint")?,
    };
    Ok(Tool { descriptor: WebMcpToolDescriptor {
        name, description: sanitize_untrusted(&description, MAX_WEBMCP_DESC_BYTES), input_schema_json,
        annotations, source: WebMcpSource::Imperative, origin: String::new(), frame_id: 0, doc_incarnation: 0,
    }, execute })
}

fn register(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let tool = definition(cx, arg(a, 0))?;
    let (vm, h) = host_parts(cx)?;
    let doc = receiver(vm, h, this)?;
    let tools = &mut h.webmcp.documents.get_mut(&doc).unwrap().tools;
    if tools.contains_key(&tool.descriptor.name) {
        return Err(h.dom_exception(vm, "InvalidStateError", "Duplicate tool name"));
    }
    if tools.len() >= MAX_WEBMCP_TOOLS_PER_DOC {
        return Err(h.dom_exception(vm, "QuotaExceededError", "Too many tools"));
    }
    tools.insert(tool.descriptor.name.clone(), tool);
    let count = tools.len();
    if doc == h.page.doc { h.tools_changed(count); }
    Ok(JsValue::UNDEFINED)
}

fn unregister(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let name = cx.to_string(arg(a, 0))?.to_string();
    let (vm, h) = host_parts(cx)?;
    let doc = receiver(vm, h, this)?;
    let tools = &mut h.webmcp.documents.get_mut(&doc).unwrap().tools;
    if tools.remove(&name).is_some() && doc == h.page.doc {
        let count = tools.len();
        h.webmcp.abort(Some(&name));
        h.tools_changed(count);
    }
    Ok(JsValue::UNDEFINED)
}

fn provide(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let defs = prop(cx, arg(a, 0), "tools")?;
    cx.root(defs);
    let Some(len) = defs.as_obj().and_then(|obj| cx.vm.array_len(obj)) else {
        return Err(cx.vm.type_error("Expected a tools array"));
    };
    if len as usize > MAX_WEBMCP_TOOLS_PER_DOC {
        return Err(dom_error(cx, "QuotaExceededError", "Too many tools"));
    }
    let mut tools = BTreeMap::new();
    for i in 0..len {
        let def = prop(cx, defs, &i.to_string())?;
        let tool = definition(cx, def)?;
        if tools.insert(tool.descriptor.name.clone(), tool).is_some() {
            return Err(dom_error(cx, "InvalidStateError", "Duplicate tool name"));
        }
    }
    replace(cx, this, tools)
}

fn clear(cx: &mut JsContext, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    replace(cx, this, BTreeMap::new())
}

fn replace(cx: &mut JsContext, this: JsValue, tools: BTreeMap<String, Tool>) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let doc = receiver(vm, h, this)?;
    let count = tools.len();
    h.webmcp.documents.get_mut(&doc).unwrap().tools = tools;
    if doc == h.page.doc {
        h.webmcp.abort(None);
        h.tools_changed(count);
    }
    Ok(JsValue::UNDEFINED)
}

fn visible(h: &WebHost, index: &makepad_web_paint::PaintIndex, node: NodeId) -> bool {
    let dom = &h.page.dom;
    for ancestor in std::iter::once(node).chain(dom.ancestors(node)) {
        if dom.has_attr(ancestor, "hidden") || dom.has_attr(ancestor, "inert")
            || dom.get_attr(ancestor, "aria-hidden").is_some_and(|s| s.eq_ignore_ascii_case("true"))
            || h.styles.elements.get(&ancestor).is_some_and(|st| {
                st.box_style.display == Display::None || st.box_style.fx.opacity <= 0.
                    || matches!(st.inherited.visibility, Visibility::Hidden | Visibility::Collapse)
            })
        { return false; }
    }
    let (_, clipped) = node_bounds_and_clip(&h.paint_tree, dom, node, h.viewport, Point::ZERO, None);
    clipped.width >= 1. && clipped.height >= 1.
        && probe_hit_point(h, index, h.page.doc, None, None, node, clipped).is_ok()
}

struct Form {
    node: NodeId,
    password: bool,
    auto_submit: bool,
    controls: BTreeMap<String, NodeId>,
}

enum Handler {
    Callback(JsValue),
    Form(Form),
}

fn form_tool(h: &WebHost, index: &makepad_web_paint::PaintIndex, node: NodeId, name: &str)
    -> Option<(WebMcpToolDescriptor, Handler)> {
    let dom = &h.page.dom;
    if !valid_webmcp_name(name) || !visible(h, index, node) { return None; }
    let mut fields = Vec::new();
    let mut required = Vec::new();
    let mut controls = BTreeMap::new();
    let mut password = false;
    for child in dom.descendants(node) {
        let Some(el) = dom.element_data(child) else { continue };
        if !(el.is_html("input") || el.is_html("select") || el.is_html("textarea")) { continue; }
        let kind = if el.is_html("input") { input_type(el) } else { el.tag.to_string() };
        password |= kind == "password";
        if matches!(kind.as_str(), "submit" | "button" | "reset" | "image" | "hidden" | "file")
            || crate::dom_adapter::is_disabled(dom, child) || el.attr("readonly").is_some() { continue; }
        let Some(key) = el.attr("name").filter(|k| !k.is_empty()) else { continue };
        if !visible(h, index, child) || el.attr("form").is_some_and(|id| Some(id) != dom.get_attr(node, "id")) {
            continue;
        }
        if controls.insert(key.to_owned(), child).is_some() { return None; }
        let ty = match kind.as_str() {
            "number" | "range" => "number",
            "checkbox" | "radio" => "boolean",
            _ => "string",
        };
        let mut rule = vec![("type", s(ty))];
        if el.attr("required").is_some() {
            required.push(s(key));
            if ty == "string" { rule.push(("minLength", Value::Int(1))); }
            if ty == "boolean" { rule.push(("const", Value::Bool(true))); }
        }
        for (attr, title) in [("toolparamtitle", "title"), ("toolparamdescription", "description")] {
            if let Some(text) = el.attr(attr) {
                rule.push((title, s(sanitize_untrusted(text, MAX_WEBMCP_DESC_BYTES))));
            }
        }
        if ty == "number" {
            for (attr, bound) in [("min", "minimum"), ("max", "maximum")] {
                if let Some(n) = el.attr(attr).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite()) {
                    rule.push((bound, Value::F64(n)));
                }
            }
        }
        if let Some(pattern) = el.attr("pattern") { rule.push(("pattern", s(format!("^(?:{pattern})$")))); }
        if kind == "password" { rule.push(("writeOnly", Value::Bool(true))); }
        if kind == "select" {
            let choices = options(dom, child).into_iter().filter(|o| !crate::dom_adapter::is_disabled(dom, o.node))
                .map(|o| s(o.value)).collect();
            rule.push(("enum", Value::Arr(choices)));
        }
        fields.push((key.to_owned(), obj(rule)));
    }
    let input_schema_json = obj(vec![("type", s("object")), ("properties", Value::Obj(fields)),
        ("required", Value::Arr(required)), ("additionalProperties", Value::Bool(false))]).to_json();
    if !valid_webmcp_schema(&input_schema_json) { return None; }
    let auto_submit = dom.has_attr(node, "toolautosubmit");
    let source = WebMcpSource::DeclarativeForm { node_id: node.0.get(), auto_submit };
    Some((WebMcpToolDescriptor {
        name: name.into(),
        description: sanitize_untrusted(dom.get_attr(node, "tooldescription").unwrap_or(""), MAX_WEBMCP_DESC_BYTES),
        input_schema_json, annotations: WebMcpAnnotations { destructive_hint: password || auto_submit, ..Default::default() },
        source, origin: String::new(), frame_id: 0, doc_incarnation: 0,
    }, Handler::Form(Form { node, password, auto_submit, controls })))
}

impl WebHost {
    // Listing and calling resolve exactly the same ordered set, including the
    // document limit and duplicate names. A listing is never execution authority.
    fn webmcp_tools(&mut self) -> Vec<(WebMcpToolDescriptor, Handler)> {
        let doc = self.page.doc;
        if !self.webmcp_allowed(doc) { return Vec::new(); }
        let mut tools = Vec::new();
        if let Some(ctx) = self.webmcp.documents.get(&doc) {
            for tool in ctx.tools.values() {
                tools.push((tool.descriptor.clone(), Handler::Callback(tool.execute)));
            }
        }
        if tools.len() < MAX_WEBMCP_TOOLS_PER_DOC && self.sandbox_allows(doc, "allow-forms") {
            let dom = &self.page.dom;
            if self.webmcp.form_generation != Some(dom.tree_generation()) {
                self.webmcp.form_generation = Some(dom.tree_generation());
                self.webmcp.forms.clear();
                if let Some(tag) = dom.lookup_atom("form") {
                    self.webmcp.forms.extend(dom.descendants(doc).filter(|&n|
                        dom.tag_atom(n) == tag && dom.element_data(n).is_some_and(|el| el.is_html("form"))));
                }
            }
            let mut candidates = self.webmcp.forms.iter().filter_map(|&n|
                dom.get_attr(n, "toolname").map(|name| (n, name))).peekable();
            if candidates.peek().is_some() {
                self.paint_cache.index_for(&self.paint_tree);
                let index = self.paint_cache.take_index().expect("paint index built");
                for (n, name) in candidates {
                    if tools.iter().any(|(t, _)| t.name == name) { continue; }
                    if let Some(tool) = form_tool(self, &index, n, name) { tools.push(tool); }
                    if tools.len() == MAX_WEBMCP_TOOLS_PER_DOC { break; }
                }
                self.paint_cache.restore_index(index);
            }
        }
        let origin = self.document_origin(doc).to_string();
        for (t, _) in &mut tools {
            t.origin.clone_from(&origin);
            t.doc_incarnation = self.document_incarnation();
        }
        tools
    }
}

fn respond_with(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let Some(call) = h.webmcp.call.as_mut().filter(|c| c.submit_event.is_some()
        && c.submit_event == this.as_obj() && c.response.is_none()) else {
        return Err(h.dom_exception(vm, "InvalidStateError", "No active tool submission"));
    };
    call.response = Some(arg(a, 0));
    Ok(JsValue::UNDEFINED)
}

fn run_form(cx: &mut JsContext, form: Form, args: &Value) -> JsResult<JsValue> {
    let (target, event) = with_host(cx, |vm, h| {
        if form.password && form.auto_submit
            && !h.page.dom.get_attr(form.node, "method").is_some_and(|m| m.eq_ignore_ascii_case("post")) {
            return Err(h.dom_exception(vm, "SecurityError", "Password submission requires POST"));
        }
        h.webmcp.filled_password |= form.password;
        for (key, &n) in &form.controls {
            let Some(v) = args.get(key) else { continue };
            if let Some(checked) = v.as_bool() {
                crate::interaction::set_checked(h, n, Some(checked));
            } else if h.page.dom.element_data(n).is_some_and(|el| el.is_html("select")) {
                if let Some(option) = options(&h.page.dom, n).iter().find(|o| Some(o.value.as_str()) == v.as_str()) {
                    crate::html_controls::set_option_selected(h, option.node, true);
                }
            } else {
                assign_value(h, n, v.as_str().map_or_else(|| v.to_json(), str::to_owned));
            }
        }
        let target = h.wrap_node(vm, form.node);
        let (_, event) = h.new_event(vm, "SubmitEvent", LiveEvent::new("submit", true, true, JsValue::NULL));
        let id = event.as_obj().unwrap();
        field(vm, id, "submitter", JsValue::NULL);
        field(vm, id, "agentInvoked", JsValue::TRUE);
        method(vm, id, "respondWith", 1, respond_with);
        h.webmcp.call.as_mut().unwrap().submit_event = Some(id);
        Ok((target, event))
    })?;
    cx.root(target);
    cx.root(event);
    let allowed = dispatch(cx, target, event)?;
    let response = with_host(cx, |vm, h| {
        let Some(call) = h.webmcp.call.as_mut() else { return Err(vm.type_error("Stale document")); };
        call.submit_event = None;
        Ok(call.response.take())
    })?;
    if let Some(v) = response { return Ok(v); }
    let submit = allowed && form.auto_submit;
    if submit {
        let valid = with_host(cx, |_, h| Ok(h.is_in_active_doc(form.node)
            && (!form.password || h.page.dom.get_attr(form.node, "method").is_some_and(|m| m.eq_ignore_ascii_case("post")))))?;
        if !valid { return Err(dom_error(cx, "InvalidStateError", "Form changed during submission")); }
        crate::platform_js::submit(cx, form.node, None, false)?;
        with_host(cx, |_, h| {
            if let Some(call) = h.webmcp.call.as_mut() { call.submitted = true; }
            Ok(())
        })?;
    }
    let result = cx.vm.alloc_ordinary(None);
    field(cx.vm, result, "filled", JsValue::TRUE);
    field(cx.vm, result, "submitted", JsValue::from_bool(submit));
    Ok(JsValue::from_obj(result))
}

fn interact(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let approved = with_host(cx, |vm, h| {
        let Some(call) = h.webmcp.call.as_mut().filter(|c| c.client.is_some() && this.as_obj() == c.client
            && c.outcome.is_none() && Instant::now() < c.deadline) else {
            return Err(h.dom_exception(vm, "InvalidStateError", "No active WebMCP invocation"));
        };
        if !call.confirmed {
            call.outcome = Some(WebMcpOutcome::UserInteractionRequired { reason: "Tool requires user interaction".into() });
        }
        Ok(call.confirmed)
    })?;
    if !approved { return Err(dom_error(cx, "NotAllowedError", "Host confirmation required")); }
    cx.call(arg(a, 0), JsValue::UNDEFINED, &[])
}

fn failure(code: WebMcpErrorCode, message: &str) -> WebMcpOutcome {
    WebMcpOutcome::Error { code, message: message.to_owned() }
}

fn result(json: String) -> WebMcpOutcome {
    if json.len() > MAX_WEBMCP_RESULT_BYTES {
        return WebMcpOutcome::Ok { result_json: "null".into(), truncated: true };
    }
    if nesting_depth(json.as_bytes()) > TOOL_JSON_DEPTH || parse_depth(json.as_bytes(), TOOL_JSON_DEPTH).is_err() {
        return failure(WebMcpErrorCode::ExecutionFailed, "Invalid JSON result");
    }
    WebMcpOutcome::Ok { result_json: json, truncated: false }
}

// Capture the particular client's identity, never just a reusable caller-supplied ID.
fn settled(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let client = arg(a, 0).as_obj();
    let live = with_host(cx, |_, h| Ok(h.webmcp.call.as_ref()
        .filter(|c| c.client == client && c.outcome.is_none()).map(|c| (c.password, c.submitted))))?;
    let Some((password, submitted)) = live else { return Ok(JsValue::UNDEFINED) };
    let value = arg(a, 2);
    let outcome = if arg(a, 1) == JsValue::FALSE {
        failure(WebMcpErrorCode::ExecutionFailed, "Tool rejected")
    } else if password {
        result(obj(vec![("filled", Value::Bool(true)), ("submitted", Value::Bool(submitted))]).to_json())
    } else if value.is_undefined() {
        result("null".into())
    } else {
        result(stringify(cx, value)?)
    };
    let (_, h) = host_parts(cx)?;
    if let Some(call) = h.webmcp.call.as_mut().filter(|c| c.client == client && c.outcome.is_none()) {
        call.outcome = Some(outcome);
    }
    Ok(JsValue::UNDEFINED)
}

fn execute(cx: &mut JsContext, handler: Handler, args: &Value) -> JsResult<()> {
    let client = with_host(cx, |vm, h| {
        let client = vm.alloc_ordinary(Some(h.proto(vm, "ModelContextClient")));
        h.webmcp.call.as_mut().unwrap().client = Some(client);
        Ok(JsValue::from_obj(client))
    })?;
    cx.root(client);
    let value = match handler {
        Handler::Callback(cb) => {
            let parse = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).json_parse))?;
            let text = cx.vm.new_string(&args.to_json());
            let input = cx.call(JsValue::from_obj(parse), JsValue::UNDEFINED, &[text])?;
            cx.call(cb, JsValue::UNDEFINED, &[input, client])?
        }
        Handler::Form(form) => run_form(cx, form, args)?,
    };
    cx.root(value);
    let callback = native(cx.vm, "", 3, settled);
    let ok = bound(cx.vm, callback, vec![client, JsValue::TRUE]);
    cx.root(ok);
    let err = bound(cx.vm, callback, vec![client, JsValue::FALSE]);
    cx.root(err);
    if cx.is_promise(value) {
        let then = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).promise_then))?;
        cx.call(JsValue::from_obj(then), value, &[ok, err])?;
    } else {
        settled(cx, JsValue::UNDEFINED, &[client, JsValue::TRUE, value])?;
    }
    Ok(())
}

impl PageSession {
    pub fn webmcp_list(&mut self) -> Vec<WebMcpToolDescriptor> {
        if self.pending.is_some() { return Vec::new(); }
        let tools: Vec<_> = self.host.webmcp_tools().into_iter().map(|(d, _)| d).collect();
        self.host.webmcp.listed_at = Some(self.host.form_stamp());
        self.host.webmcp.listed_forms = Some(tools.iter().filter(|d|
            matches!(d.source, WebMcpSource::DeclarativeForm { .. })).cloned().collect());
        tools
    }

    /// Starts one host-authorized invocation. A pending promise stays attached to the
    /// document. The site loop calls webmcp_finish after each turn and at the deadline.
    pub fn webmcp_start(&mut self, invocation: WebMcpInvocation, m: &mut dyn TextMeasurer,
        events: &mut Vec<RuntimeEvent>) -> Option<WebMcpOutcome> {
        use WebMcpErrorCode::*;
        if self.pending.is_some() || invocation.expected_doc_incarnation != self.host.document_incarnation() {
            return Some(failure(StaleDocument, "Stale document"));
        }
        if invocation.expected_origin != self.host.document_origin(self.host.page.doc).to_string() {
            return Some(failure(OriginMismatch, "Origin mismatch"));
        }
        if self.host.webmcp.call.is_some() || !self.host.webmcp_allowed(self.host.page.doc) {
            return Some(failure(PermissionDenied, "Tool cannot run in this context"));
        }
        self.flush_layout_if_dirty(m);
        let Some((tool, handler)) = self.host.webmcp_tools().into_iter().find(|(t, _)| t.name == invocation.name) else {
            return Some(failure(NotFound, "Tool not found"));
        };
        let Some(js) = &self.js else { return Some(failure(PermissionDenied, "Scripting disabled")) };
        let mut fuel = js.budget().max_regex_steps;
        let json = invocation.arguments_json.as_bytes();
        let Some(args) = (json.len() <= MAX_WEBMCP_RESULT_BYTES && nesting_depth(json) <= TOOL_JSON_DEPTH)
            .then(|| parse_depth(json, TOOL_JSON_DEPTH).ok()).flatten()
            .filter(|v| parse_schema(&tool.input_schema_json).is_some_and(|schema| matches_schema(&schema, v, &mut fuel)))
        else { return Some(failure(ValidationFailed, "Arguments do not match tool schema")) };
        // The host query deadline is three seconds, including the reply.
        let timeout = crate::browser_host::QUERY_TIMEOUT.mul_f32(0.9);
        let budget = self.config.turn_time_budget.unwrap_or(timeout).min(timeout);
        self.host.webmcp.call = Some(Call {
            id: invocation.call_id, name: invocation.name, deadline: Instant::now() + budget,
            confirmed: invocation.user_confirmed, client: None, submit_event: None, response: None,
            password: matches!(&handler, Handler::Form(f) if f.password), submitted: false, outcome: None,
        });
        self.set_fuel(self.config.turn_ops_budget);
        let js = self.js.as_mut().unwrap();
        js.set_budget(makepad_js::JsBudget { max_run_time: Some(budget), ..js.budget() });
        let run = js.with_context(Some(&mut self.host), |cx| execute(cx, handler, &args));
        self.record_ops();
        if run.is_err() {
            if let Some(call) = self.host.webmcp.call.as_mut() {
                call.outcome.get_or_insert_with(|| failure(ExecutionFailed, "Tool execution failed"));
            }
        }
        // The checkpoint resets VM fuel. Keep promise continuations inside
        // the time left for this invocation, even on an unlimited page.
        let previous = self.config.turn_time_budget;
        if let Some(deadline) = self.webmcp_deadline() {
            self.config.turn_time_budget = Some(deadline.saturating_duration_since(Instant::now()));
        }
        self.microtasks(events);
        self.config.turn_time_budget = previous;
        self.settle(m, events);
        self.webmcp_finish(invocation.call_id)
    }

    pub(crate) fn webmcp_deadline(&self) -> Option<Instant> {
        self.host.webmcp.call.as_ref().map(|c| c.deadline)
    }

    pub fn webmcp_finish(&mut self, call_id: u64) -> Option<WebMcpOutcome> {
        let Some(call) = self.host.webmcp.call.as_mut().filter(|c| c.id == call_id) else {
            return Some(failure(WebMcpErrorCode::StaleDocument, "Stale document"));
        };
        if Instant::now() >= call.deadline {
            call.outcome = Some(failure(WebMcpErrorCode::ExecutionFailed, "Tool timed out"));
        }
        let outcome = call.outcome.take()?;
        self.host.webmcp.call = None;
        Some(outcome)
    }

    pub fn webmcp_cancel(&mut self, call_id: u64) -> WebMcpOutcome {
        let Some(call) = self.host.webmcp.call.as_mut().filter(|c| c.id == call_id) else {
            return failure(WebMcpErrorCode::NotFound, "Unknown call");
        };
        let aborted = failure(WebMcpErrorCode::Aborted, "AbortError");
        call.outcome = Some(aborted.clone());
        aborted
    }
}
