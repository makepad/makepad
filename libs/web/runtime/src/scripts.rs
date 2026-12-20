#![forbid(unsafe_code)]
use crate::charset;
use crate::csp::Inline;
use crate::documents::XmlStep;
use crate::page::StyleBlocked;
use crate::modules_js::DeferItem;
use crate::fetch_worker::{DecodedPayload,ResourceKind};
use crate::js_host::{host_parts, with_host,HostAction,WebHost};
use crate::session::{Events,Markup,PageSession};
use makepad_js::error::JsResult;
use makepad_js::{ErrorKind,JsContext,JsException,JsValue};
use makepad_web_dom::{Dom,HtmlParser,NodeId,ParseStep};
use makepad_web_net::{RequestMode,Url};

#[derive(Clone,Copy,PartialEq,Eq)]
pub(crate) enum ReadyState { Loading, Interactive, Complete }
impl ReadyState {
    pub fn as_str(self) -> &'static str { match self { Self::Loading=>"loading",Self::Interactive=>"interactive",Self::Complete=>"complete" } }
}

/// Only a guard against scripts that insert scripts without end: pages insert hundreds at once.
const MAX_DYNAMIC_SCRIPTS_PER_TURN: usize = 1 << 16;
/// Writes nested deeper than this fail, as they do in other browsers.
const MAX_WRITE_DEPTH: u8 = 20;

pub(crate) fn is_classic_script(dom: &Dom, n: NodeId) -> bool {
    classic(dom, n)
}

/// HTML "child text content": concatenation of direct `Text` child nodes only.
pub(crate) fn child_text_content(dom: &Dom, n: NodeId) -> String {
    let mut out = String::new();
    for c in dom.children(n) {
        if let Some(makepad_web_dom::NodeData::Text(t)) = dom.node(c).map(|v| &v.data) {
            out.push_str(t);
        }
    }
    out
}

fn classic(dom: &Dom,n: NodeId) -> bool {
    if dom.element_data(n).is_some_and(|e| e.ns == makepad_web_dom::Namespace::Svg) {
        return match dom.get_attr(n, "type") {
            None | Some("") => true,
            Some(ty) => crate::modules_js::javascript_mime(
                ty.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0c'))),
        };
    }
    classic_attributes(|name| dom.get_attr(n, name))
}

pub(crate) fn classic_attributes<'a>(attr: impl Fn(&str) -> Option<&'a str>) -> bool {
    if let (Some(target),Some(event)) = (attr("for"),attr("event")) {
        let space = |c:char|matches!(c,' '|'\t'|'\n'|'\r'|'\x0c');
        let event=event.trim_matches(space);
        if !target.trim_matches(space).eq_ignore_ascii_case("window") ||
            !(event.eq_ignore_ascii_case("onload") || event.eq_ignore_ascii_case("onload()")) { return false; }
    }
    if let Some(ty) = attr("type") {
        return ty.is_empty() || crate::modules_js::javascript_mime(
            ty.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0c')));
    }
    attr("language").filter(|s| !s.is_empty()).is_none_or(|language|
        !language.bytes().any(|b| b.is_ascii_whitespace())
            && crate::modules_js::javascript_mime(&format!("text/{language}")))
}

/// Script preparation captures these attributes before author code can change
/// the element again. A dynamic external script with async set to false
/// enters the execution-order queue shared by classic scripts and modules.
pub(crate) struct ScriptOptions {
    pub node: NodeId,
    parser: bool,
    asynchronous: bool,
    defer: bool,
    kind: ScriptKind,
    src: Option<String>,
    charset: Option<String>,
    cors: crate::session_ext::CorsSetting,
}
#[derive(Clone,Copy,PartialEq)]
enum ScriptKind { Classic, Module, ImportMap, Inert }

pub(crate) struct ExternalScript {
    source: String,
    url: String,
    permit: Option<Box<crate::script_cache::Permit>>,
}

pub(crate) fn is_script_el(e: &makepad_web_dom::ElementData) -> bool {
    e.is_html("script") || (e.ns == makepad_web_dom::Namespace::Svg && e.tag == "script")
}

fn script_src(h: &WebHost, n: NodeId) -> Option<String> {
    if h.page.dom.element_data(n).is_some_and(|e| e.ns == makepad_web_dom::Namespace::Svg && e.tag == "script") {
        h.svg_href(n).map(str::to_owned)
    } else {
        h.page.dom.get_attr(n, "src").map(str::to_owned)
    }
}

impl ScriptOptions {
    fn new(h: &WebHost, node: NodeId, parser: bool) -> Self {
        let dom = &h.page.dom;
        let ty = dom.get_attr(node,"type").unwrap_or("");
        let kind = if ty.eq_ignore_ascii_case("module") { ScriptKind::Module }
            else if ty.eq_ignore_ascii_case("importmap") { ScriptKind::ImportMap }
            else if classic(dom,node) && !dom.has_attr(node,"nomodule") { ScriptKind::Classic }
            else { ScriptKind::Inert };
        Self { node, parser, kind, src: script_src(h, node),
            charset: dom.get_attr(node, "charset").map(str::to_owned),
            asynchronous: dom.has_attr(node,"async") || (!parser && !h.page.non_force_async.contains(&node)),
            defer: dom.has_attr(node,"defer"), cors: crate::session_ext::CorsSetting::from_attr(dom.get_attr(node,"crossorigin")) }
    }
}

/// A connected classic inline script runs before the insertion API returns.
/// External scripts and modules keep their fetch and evaluation queues.
pub(crate) fn script_connected(h: &mut WebHost, n: NodeId) {
    let dom = &h.page.dom;
    if !dom.element_data(n).is_some_and(|e| is_script_el(e) && !e.already_started && !e.parser_inserted)
        || !h.is_in_active_doc(n) || !h.scripts_allowed(h.owner_document(n)) { return; }
    let src = script_src(h, n);
    if src.is_none() && child_text_content(&h.page.dom, n).is_empty() { return; }
    let options = ScriptOptions::new(h,n,false);
    if options.kind == ScriptKind::Inert { return; }
    h.page.dom.set_script_flags(n,false,true);
    if options.kind == ScriptKind::Classic && options.src.is_none() { h.inline_scripts.push(n); }
    else { h.actions.push(HostAction::RunDynamicScript(options)); }
}

fn eval_nested(cx: &mut JsContext, source: &str, filename: &str) -> JsResult<()> {
    let vm = &mut *cx.vm;
    let name = vm.heap.alloc_string(filename.into());
    let compiled = vm.compile_script(source, name);
    let value = match compiled {
        Ok(func) => {
            let _ = with_host(cx, |vm, h| {
                if let Some(f) = h.frames.active_frame {
                    if let Some((doc, win)) = h.frames.by_iframe.get(&f).and_then(|st| Some((st.doc, st.window()?))) {
                        crate::frames_nav::tag_func_tree(h, vm, func, doc, win);
                    }
                }
                Ok(())
            });
            let vm = &mut *cx.vm;
            let script = vm.alloc_script_closure(func);
            let global = JsValue::from_obj(vm.global);
            cx.call(JsValue::from_obj(script),global,&[])
        }
        Err(e) => Err(vm.throw_error(ErrorKind::SyntaxError,&e.message)),
    };
    match value {
        Err(JsException::Thrown(e)) => {
            crate::events_extra::report_exception_at(cx, e, filename, 1, 1)
        }
        other => other.map(|_| ()),
    }
}

pub(crate) fn run_connected_scripts(cx: &mut JsContext) -> JsResult<()> {
    let (scripts, pins) = with_host(cx,|_,h| {
        let list = std::mem::take(&mut h.inline_scripts);
        let pins = h.pinned_nodes.len();
        h.pinned_nodes.extend_from_slice(&list);
        Ok((list,pins))
    })?;
    let result = scripts.into_iter().try_for_each(|n| {
        let (is_iframe, needs_ensure) = with_host(cx, |_, h| {
            if h.page.dom.element_data(n).is_some_and(|e| e.is_html("iframe") || e.is_html("frame")) {
                h.frames.pending_setup.remove(&n);
                return Ok((true, h.is_in_active_doc(n)));
            }
            Ok((false, false))
        })?;
        if is_iframe {
            if needs_ensure {
                crate::frames::ensure_frame(cx, n)?;
            }
            return Ok(());
        }
        let text = with_host(cx, |_, h| Ok(h.is_in_active_doc(n).then(|| child_text_content(&h.page.dom, n))))?;
        let Some(code) = text.and_then(|text| crate::trusted_types_js::connected_script_code(cx, n, text)) else { return Ok(()) };
        let job = with_host(cx,|vm,h| {
            if !h.is_in_active_doc(n) { return Ok(None); }
            h.inline_script_count += 1;
            if h.inline_script_count > MAX_DYNAMIC_SCRIPTS_PER_TURN {
                if h.inline_script_count == MAX_DYNAMIC_SCRIPTS_PER_TURN + 1 {
                    h.console(3,"Script aborted: host action limit exceeded".into()); h.js_errors += 1;
                }
                return Ok(None);
            }
            let doc = h.owner_document(n);
            if !h.csp_allows_inline(Some(vm), doc, Some(n), Inline::Script, &code) { return Ok(None); }
            let old = h.current_script;
            if let Some((_, old_n)) = old { h.pinned_nodes.push(old_n); }
            let frame = h.frames.frame_of_doc(doc);
            h.current_script = (h.page.dom.subtree_root(n) == doc).then_some((doc, n));
            let url = h.document_url(doc).to_string();
            let outer_base = h.enter_classic_script(doc, None);
            Ok(Some((code, url, old, frame, doc, outer_base)))
        })?;
        let Some((source, url, old, frame, doc, outer_base)) = job else { return Ok(()) };
        let prev_frame = with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, frame)))?;
        let result = eval_nested(cx, &source, &url);
        let _ = with_host(cx, |vm, h| {
            crate::frames::switch_frame(vm, h, prev_frame);
            h.current_script = old;
            h.leave_classic_script(doc, outer_base);
            if old.is_some() { h.pinned_nodes.pop(); }
            Ok(())
        });
        result
    });
    with_host(cx,|_,h| { h.pinned_nodes.truncate(pins); Ok(()) })?;
    result
}
impl WebHost {
    fn truncated(&mut self) {
        if !self.page.write_truncated {
            self.page.write_truncated=true;
            self.console(3,"DOM node limit exceeded: HTML parsing truncated".into()); self.js_errors+=1;
        }
    }
}

fn open_document_parser(vm: &mut makepad_js::vm::Vm, h: &mut WebHost, doc: NodeId) -> JsResult<()> {
    if h.documents.xml.contains(&doc) {
        return Err(h.dom_exception(vm, "InvalidStateError", "Cannot open an XML document"));
    }
    let entry = crate::frame_proxy::context_doc(h, crate::frame_proxy::entry_context(vm, h)).unwrap_or(h.page.doc);
    // A document no window shows has the origin of the scripts that can reach it.
    if h.is_active_doc(doc) && !h.document_origin(entry).same_origin(&h.document_origin(doc)) {
        return Err(h.dom_exception(vm, "SecurityError", "Cannot open a document of another origin"));
    }
    let frame = h.frames.frame_of_doc(doc);
    let parsing = match frame {
        Some(f) => h.frames.by_iframe.get(&f).is_some_and(|f| f.parser.is_some()),
        None => doc == h.page.doc && h.page.parser.is_some(),
    };
    // A script of the parser opens nothing, nor does anyone while the document is unloading.
    let nested = parsing && (h.current_script.is_some_and(|(d, _)| d == doc) || h.frames.insertion_point_doc == Some(doc));
    if nested || h.frames.terminating.contains(&doc) { return Ok(()); }
    h.webmcp_open(doc);
    if let Some(f) = frame { crate::frames::frame_opened(h, f); }
    if doc == h.page.doc && parsing {
        // document.open() takes the parser away from the network. A later
        // chunk must never append to the replacement document.
        h.page.parser = None;
        h.actions.push(HostAction::WindowStop(None));
    }
    let window = frame.map(Some).or_else(|| (doc == h.page.doc).then_some(None));
    h.events.erase_document(&mut h.page.dom, doc, window);
    let children: Vec<NodeId> = h.page.dom.children(doc).collect();
    for c in children {
        crate::dom_bindings::detach(h, c);
    }
    if doc != h.page.doc {
        // A document opened by another takes its address, up to the fragment.
        let mut entry_url = h.document_url(entry);
        if entry != doc && entry_url.fragment().is_some() { entry_url.set_hash(""); }
        let origin = h.document_origin(doc);
        h.documents.urls.insert(doc, entry_url.clone());
        if let Some(iframe) = h.frames.frame_of_doc(doc) {
            if let Some(st) = h.frames.by_iframe.get_mut(&iframe) {
                st.responsive_opted_in = false;
                st.responsive_head_closed = false;
                st.needs_responsive_measure = false;
                st.last_non_responsive_size = None;
                st.dcl_fired = false;
                st.url = entry_url;
                st.ready_state = ReadyState::Loading;
            }
        }
        // The address of a blank document reads as its parent's origin, which need not be this one's.
        if !h.document_origin(doc).same_origin(&origin) { h.documents.given_origins.insert(doc, origin); }
    }
    let mut p = HtmlParser::new(doc);
    p.set_max_nodes(Some(h.config.max_dom_nodes));
    p.set_scripting(h.config.enable_js && h.scripts_allowed(doc));
    p.enable_processing_instructions();
    h.documents.open_parsers.insert(doc, p);
    let written = &mut h.modules.classic.open_write_bytes;
    written.insert(doc, 0);
    // Detached documents can be collected without a close.
    if written.len() > h.documents.open_parsers.len() {
        written.retain(|d, _| h.documents.open_parsers.contains_key(d));
    }
    h.documents.written_deferred.remove(&doc);
    h.dirty.hints = true;
    h.dirty.style = true;
    h.dirty.layout = true;
    Ok(())
}

fn drain_open_parser(cx: &mut JsContext, doc: NodeId) -> JsResult<()> {
    let frame = with_host(cx, |_, h| Ok(h.frames.frame_of_doc(doc)))?;
    loop {
        let job = with_host(cx, |vm, h| {
            if let Some(f) = frame { crate::frames::latch_responsive_meta(h, f); }
            let Some(p) = h.documents.open_parsers.get_mut(&doc) else { return Ok(None); };
            let step = p.step(&mut h.page.dom);
            let instructions = p.take_processing_instructions();
            let over = p.node_limit_exceeded();
            crate::dom_extra_js::note_instructions(h, instructions);
            if over {
                h.truncated();
                return Err(vm.range_error("DOM node limit exceeded"));
            }
            if let Some(f) = frame { crate::frames::parser_meta_checkpoint(h, f, step == ParseStep::Done); }
            crate::events_js::parser_handlers_for(h, doc);
            let ParseStep::ExecuteScript(n) = step else { return Ok(None); };
            if !h.is_active_doc(doc) || !h.scripts_allowed(doc) {
                h.page.dom.set_script_flags(n, true, true);
                return Ok(Some((None, None)));
            }
            let empty_inline = script_src(h, n).is_none() && child_text_content(&h.page.dom, n).is_empty();
            if empty_inline {
                h.page.dom.set_script_flags(n, false, false);
                return Ok(Some((None, None)));
            }
            h.page.dom.set_script_flags(n, true, true);
            h.reconcile_dom();
            let ty = h.page.dom.get_attr(n, "type").unwrap_or("").trim();
            if ty.eq_ignore_ascii_case("module") {
                h.actions.push(HostAction::RunDynamicScript(ScriptOptions::new(h, n, true)));
                return Ok(Some((None, None)));
            }
            if !classic(&h.page.dom, n) || h.page.dom.has_attr(n, "nomodule") {
                h.page.dom.set_script_flags(n, false, false);
                return Ok(Some((None, None)));
            }
            if script_src(h, n).is_some() {
                let options = ScriptOptions::new(h, n, false);
                if options.defer && !h.page.dom.has_attr(n, "async") {
                    h.documents.written_deferred.entry(doc).or_default().push(options);
                } else {
                    h.actions.push(HostAction::RunDynamicScript(options));
                }
                return Ok(Some((None, None)));
            }
            let code = child_text_content(&h.page.dom, n);
            if !h.csp_allows_inline(Some(vm), doc, Some(n), Inline::Script, &code) { return Ok(Some((None, None))); }
            let prev = h.current_script.replace((doc, n));
            if let Some((_, p)) = prev { h.pinned_nodes.push(p); }
            let url = h.document_url(doc).to_string();
            Ok(Some((Some((code, url)), prev)))
        })?;
        let Some((source, prev)) = job else { break; };
        let evaluated = if let Some((code, url)) = source {
            let prev_frame = with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, frame)))?;
            let value = eval_nested(cx, &code, &url);
            let _ = with_host(cx, |vm, h| {
                crate::frames::switch_frame(vm, h, prev_frame);
                h.current_script = prev;
                if prev.is_some() { h.pinned_nodes.pop(); }
                Ok(())
            });
            value
        } else { Ok(()) };
        with_host(cx, |_, h| {
            if let Some(f) = frame { crate::frames::latch_responsive_meta(h, f); }
            if let Some(p) = h.documents.open_parsers.get_mut(&doc) { p.script_done(); }
            Ok(())
        })?;
        evaluated?;
    }
    Ok(())
}

pub(crate) fn document_open(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let doc = h.document_receiver(vm, t)?;
    open_document_parser(vm, h, doc)?;
    Ok(t)
}

pub(crate) fn document_close(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let doc = with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        if h.documents.xml.contains(&doc) {
            return Err(h.dom_exception(vm, "InvalidStateError", "Cannot close an XML document"));
        }
        if let Some(p) = h.documents.open_parsers.get_mut(&doc) {
            p.set_eof();
            Ok(Some(doc))
        } else {
            Ok(None)
        }
    })?;
    let Some(doc) = doc else { return Ok(JsValue::UNDEFINED); };
    drain_open_parser(cx, doc)?;
    let frame_info = with_host(cx, |vm, h| {
        h.documents.open_parsers.remove(&doc);
        h.modules.classic.open_write_bytes.remove(&doc);
        let deferred = h.documents.written_deferred.remove(&doc).unwrap_or_default();
        h.actions.extend(deferred.into_iter().map(HostAction::RunDynamicScript));
        crate::events_js::parser_handlers_for(h, doc);
        let iframe = h.frames.frame_of_doc(doc);
        if let Some(f) = iframe {
            crate::frames::parser_meta_checkpoint(h, f, true);
            if let Some(st) = h.frames.by_iframe.get_mut(&f) {
                st.dcl_fired = true;
                st.ready_state = ReadyState::Complete;
                st.needs_responsive_measure |= st.responsive_opted_in;
                h.dirty.layout = true;
            }
            let doc_v = h.wrap_node(vm, doc);
            let win_v = h.frames.by_iframe.get(&f).and_then(|st| st.window()).map(JsValue::from_obj);
            return Ok(Some((doc_v, win_v)));
        }
        Ok(None)
    })?;
    if let Some((doc_v, win_v)) = frame_info {
        let dcl = with_host(cx, |vm, h| Ok(h.new_event(vm, "Event", crate::events_js::LiveEvent::new("DOMContentLoaded", true, false, JsValue::NULL)).1))?;
        let _ = crate::events_js::dispatch(cx, doc_v, dcl);
        if let Some(win_v) = win_v {
            let load = with_host(cx, |vm, h| Ok(h.new_event(vm, "Event", crate::events_js::LiveEvent::new("load", false, false, JsValue::NULL)).1))?;
            let _ = crate::events_js::dispatch(cx, win_v, load);
        }
    }
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn document_writeln(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    write_impl(cx, t, a, true)
}

/// Nested writes execute inline scripts in the active context, preserving the outer turn's fuel and roots.
pub(crate) fn document_write(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    write_impl(cx, t, a, false)
}

/// Counts `bytes` written into a document that is being parsed. The parser keeps them, and the nodes
/// they make, outside the JS heap.
fn note_write(vm: &mut makepad_js::vm::Vm, h: &mut WebHost, open_doc: Option<NodeId>, bytes: usize) -> JsResult<()> {
    let total = match open_doc {
        Some(doc) => h.modules.classic.open_write_bytes.entry(doc).or_default(),
        None => &mut h.page.doc_write_bytes,
    };
    let written = total.saturating_add(bytes);
    if h.page.doc_write_depth >= MAX_WRITE_DEPTH || !h.config.queue_holds(written) {
        return Err(vm.range_error("document.write limit exceeded"));
    }
    *total = written;
    Ok(())
}

fn write_impl(cx: &mut JsContext, t: JsValue, a: &[JsValue], newline: bool) -> JsResult<JsValue> {
    let sink = if newline { "Document writeln" } else { "Document write" };
    let mut html = crate::trusted_types_js::verify_html_list(cx, a, sink)?;
    if newline { html.push('\n'); }
    crate::dom_bindings::maybe_reap_dom(cx, crate::dom_bindings::markup_nodes(&html))?;
    enum WriteMode { None, ActiveTopParser, ActiveFrameParser(NodeId, NodeId), OpenDoc(NodeId) }
    let mode = with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        if h.documents.xml.contains(&doc) {
            return Err(h.dom_exception(vm, "InvalidStateError", "Cannot write to an XML document"));
        }
        if h.page.write_truncated { return Err(vm.range_error("DOM node limit exceeded")); }
        if doc == h.page.doc && h.page.parser.is_some()
            && (h.current_script.is_some_and(|(d, _)| d == doc) || h.frames.insertion_point_doc == Some(doc))
        {
            note_write(vm, h, None, html.len())?;
            if let Some(blk) = h.page.blocking_script {
                h.page.pending_writes.entry(blk).or_default().push_str(&html);
                return Ok(WriteMode::None);
            }
            h.page.parser.as_mut().unwrap().insert_at_cursor(&html);
            if h.page.parser_blocked_on.is_some() {
                return Ok(WriteMode::None);
            }
            h.page.doc_write_depth += 1;
            return Ok(WriteMode::ActiveTopParser);
        }
        if let Some(iframe) = h.frames.frame_of_doc(doc) {
            let has_ip = h.current_script.is_some_and(|(d, _)| d == doc) || h.frames.insertion_point_doc == Some(doc);
            if has_ip && h.frames.by_iframe.get(&iframe).is_some_and(|f| f.parser.is_some()) {
                note_write(vm, h, None, html.len())?;
                if let Some(f) = h.frames.by_iframe.get_mut(&iframe) {
                    if let Some(p) = f.parser.as_mut() { p.insert_at_cursor(&html); }
                    if f.blocking_script.is_some() { return Ok(WriteMode::None); }
                }
                h.page.doc_write_depth += 1;
                return Ok(WriteMode::ActiveFrameParser(iframe, doc));
            }
        }
        if !h.documents.open_parsers.contains_key(&doc) {
            if doc == h.page.doc { return Ok(WriteMode::None); }
            open_document_parser(vm, h, doc)?;
            if !h.documents.open_parsers.contains_key(&doc) { return Ok(WriteMode::None); }
        }
        note_write(vm, h, Some(doc), html.len())?;
        if let Some(p) = h.documents.open_parsers.get_mut(&doc) {
            p.feed(&html);
        }
        Ok(WriteMode::OpenDoc(doc))
    })?;
    match mode {
        WriteMode::None => return Ok(JsValue::UNDEFINED),
        WriteMode::OpenDoc(doc) => {
            drain_open_parser(cx, doc)?;
            return Ok(JsValue::UNDEFINED);
        }
        WriteMode::ActiveFrameParser(iframe, doc) => {
            let result = (|| {
                loop {
                    let job = with_host(cx, |vm, h| {
                        crate::frames::latch_responsive_meta(h, iframe);
                        let Some(p) = h.frames.by_iframe.get_mut(&iframe).and_then(|f| f.parser.as_mut()) else { return Ok(None) };
                        let step = p.step_inserted(&mut h.page.dom);
                        if p.node_limit_exceeded() { h.truncated(); return Err(vm.range_error("DOM node limit exceeded")); }
                        crate::frames::parser_meta_checkpoint(h, iframe, false);
                        crate::events_js::parser_handlers_for(h, doc);
                        let ParseStep::ExecuteScript(n) = step else { return Ok(None) };
                        h.page.dom.set_script_flags(n, true, true);
                        h.reconcile_dom();
                        if !classic(&h.page.dom, n) || h.page.dom.has_attr(n, "nomodule") {
                            h.page.dom.set_script_flags(n, false, false);
                            return Ok(Some((None, None)));
                        }
                        if script_src(h, n).is_some() {
                            h.actions.push(HostAction::RunDynamicScript(ScriptOptions::new(h, n, true)));
                            return Ok(Some((None, None)));
                        }
                        let code = child_text_content(&h.page.dom, n);
                        if !h.csp_allows_inline(Some(vm), doc, Some(n), Inline::Script, &code) { return Ok(Some((None, None))); }
                        let prev = h.current_script.replace((doc, n));
                        if let Some((_, p)) = prev { h.pinned_nodes.push(p); }
                        let url = h.document_url(doc).to_string();
                        Ok(Some((Some((code, url)), prev)))
                    })?;
                    let Some((source, prev)) = job else { break };
                    let evaluated = if let Some((code, url)) = source {
                        let prev_f = with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, Some(iframe))))?;
                        let v = eval_nested(cx, &code, &url);
                        let _ = with_host(cx, |vm, h| {
                            crate::frames::switch_frame(vm, h, prev_f);
                            h.current_script = prev;
                            if prev.is_some() { h.pinned_nodes.pop(); }
                            Ok(())
                        });
                        v
                    } else { Ok(()) };
                    with_host(cx, |_, h| {
                        if let Some(p) = h.frames.by_iframe.get_mut(&iframe).and_then(|f| f.parser.as_mut()) { p.script_done(); }
                        Ok(())
                    })?;
                    evaluated?;
                }
                Ok(JsValue::UNDEFINED)
            })();
            with_host(cx, |_, h| { h.page.doc_write_depth -= 1; Ok(()) })?;
            return result;
        }
        WriteMode::ActiveTopParser => {}
    }
    let result=(|| {
        loop {
            let job=with_host(cx,|vm,h| {
                let Some(p)=h.page.parser.as_mut() else {return Ok(None)};
                let step=p.step_inserted(&mut h.page.dom);
                let instructions=p.take_processing_instructions();
                let over=p.node_limit_exceeded();
                crate::dom_extra_js::note_instructions(h,instructions);
                if over {
                    h.truncated();
                    return Err(vm.range_error("DOM node limit exceeded"));
                }
                crate::events_js::parser_handlers(h);
                let ParseStep::ExecuteScript(n)=step else {return Ok(None)};
                let empty_inline = script_src(h, n).is_none() && child_text_content(&h.page.dom, n).is_empty();
                if empty_inline {
                    h.page.dom.set_script_flags(n, false, false);
                    return Ok(Some((n,None,None,false)));
                }
                h.page.dom.set_script_flags(n,true,true);
                h.reconcile_dom();
                let ty = h.page.dom.get_attr(n,"type").unwrap_or("").trim();
                if ty.eq_ignore_ascii_case("importmap") {
                    let (doc, text) = (h.page.doc, child_text_content(&h.page.dom, n));
                    if !h.csp_allows_inline(Some(vm), doc, Some(n), Inline::Script, &text) { return Ok(Some((n,None,None,false))); }
                    // Merged now, so an import later in this script turn sees it.
                    match h.modules.parse_import_map_node(&h.page.dom,&h.page.base,n) {
                        Ok(warnings) => for msg in warnings { h.console(2,msg); },
                        Err(msg) => { h.console(3,msg); h.js_errors+=1; }
                    }
                    return Ok(Some((n,None,None,false)));
                }
                if ty.eq_ignore_ascii_case("module") {
                    h.actions.push(HostAction::RunDynamicScript(ScriptOptions::new(h,n,true)));
                    return Ok(Some((n,None,None,false)));
                }
                if !classic(&h.page.dom,n) || h.page.dom.has_attr(n,"nomodule") {
                    h.page.dom.set_script_flags(n, false, false);
                    return Ok(Some((n,None,None,false)));
                }
                if script_src(h, n).is_some() {
                    let opts = ScriptOptions::new(h,n,true);
                    let blocks = !opts.asynchronous && !opts.defer;
                    if blocks { h.page.blocking_script = Some(n); }
                    h.actions.push(HostAction::RunDynamicScript(opts));
                    return Ok(Some((n,None,None,blocks)));
                }
                let doc = h.page.doc;
                let code = child_text_content(&h.page.dom, n);
                if !h.csp_allows_inline(Some(vm), doc, Some(n), Inline::Script, &code) { return Ok(Some((n,None,None,false))); }
                let prev=h.current_script.replace((doc, n));
                if let Some((_, p)) = prev { h.pinned_nodes.push(p); }
                Ok(Some((n,Some(code),prev,false)))
            })?;
            let Some((_,source,prev,blocks))=job else {break};
            if blocks { break; }
            let evaluated=if let Some(source)=source {
                let value = eval_nested(cx,&source,"<document.write>");
                with_host(cx,|_,h| {
                    h.current_script = prev;
                    if prev.is_some() { h.pinned_nodes.pop(); }
                    Ok(())
                })?;
                value
            } else {Ok(())};
            with_host(cx,|_,h| {if let Some(p)=h.page.parser.as_mut(){p.script_done();} Ok(())})?;
            evaluated?;
        }
        Ok(JsValue::UNDEFINED)
    })();
    with_host(cx,|_,h| {h.page.doc_write_depth-=1;Ok(())})?;
    result
}

#[test]
fn open_document_write_budget_follows_each_parser() {
    use makepad_web_net::MockTransport;
    use makepad_web_types::Size;

    let mut page = PageSession::with_transport(Size::new(400., 300.), Default::default(), MockTransport::default());
    // Keep the VM's normal heap and give each host parser eight input bytes.
    page.host.config.max_js_heap_bytes = 8 * 8;
    let result = page.js.as_mut().unwrap().eval_with_host("
        const other = document.implementation.createHTMLDocument('');
        const limited = f => {
            try { f(); return false; }
            catch (e) { return e instanceof RangeError && e.message === 'document.write limit exceeded'; }
        };
        document.open();
        const large = limited(() => document.write('123456789'));
        document.write('1234');
        other.open();
        other.write('abcdefgh');
        other.close();
        document.write('éé');
        const full = limited(() => document.writeln(''));
        document.open();
        document.write('abcdefgh');
        document.close();
        large && full && document.body.textContent === 'abcdefgh'
    ", "test", &mut page.host);
    assert_eq!(result, Ok(JsValue::TRUE));
    assert!(page.host.modules.classic.open_write_bytes.is_empty());
}

impl PageSession {
    pub(crate) fn start_parser(&mut self, markup: Markup<'_>, scan: bool) {
        let doc = self.host.page.doc;
        let mut parser = HtmlParser::new(doc);
        parser.set_max_nodes(Some(self.config.max_dom_nodes));
        parser.set_scripting(self.config.enable_js);
        parser.enable_processing_instructions();
        // An XML page uses the parser only as a loading marker. Its own
        // parser builds the tree and queues scripts.
        let xml = self.host.documents.xml.contains(&doc);
        if scan && !xml && self.config.loads_subresources() { parser.enable_preload_scanner(); }
        self.host.page.parser = Some(parser);
        match markup {
            Markup::Complete(html) if xml => self.parse_xml_page(html),
            Markup::Complete(html) => self.push_html(html.as_bytes(), true),
            Markup::FirstChunk(bytes) => self.push_html(bytes, false),
        }
    }

    fn push_html(&mut self, bytes: &[u8], eof: bool) {
        let Some(parser) = self.host.page.parser.as_mut() else { return };
        let timed = self.host.sub.devtools.start();
        if !bytes.is_empty() { parser.push_bytes(bytes); }
        if eof { parser.finish(); }
        let hints = parser.take_preloads();
        self.host.sub.devtools.lap(timed, |p| &mut p.html_parse_us);
        if !hints.is_empty() { self.scan_preloads(hints); }
    }

    pub(crate) fn feed_parser(&mut self, bytes: &[u8], eof: bool, events: &mut Events) {
        self.push_html(bytes, eof);
        self.resume_parser(events);
    }

    /// Reads an XHTML page with the XML parser and takes the tree apart again,
    /// so that the page receives it node by node and each script runs with
    /// only what precedes it. A parse error keeps what was read before it and
    /// reports it in a `parsererror` element.
    fn parse_xml_page(&mut self,source: &str) {
        let doc=self.host.page.doc;
        let source=crate::documents::xml_resolve_entities(source);
        let dom=&mut self.host.page.dom;
        let parsed=dom.create_document();
        if let Err(message)=crate::dom_extra_js::parse_xml(dom,&mut self.host.documents,parsed,&source,self.config.max_dom_nodes) {
            let parent=dom.document_element(parsed).unwrap_or(parsed);
            let error=dom.create_element(makepad_web_dom::Namespace::Html,"parsererror");
            let text=dom.create_text(&message);
            let _=dom.append_child(error,text);
            let _=dom.append_child(parent,error);
            self.host.console(3,format!("XML parsing error: {message}"));
        }
        let dom=&mut self.host.page.dom;
        // `(parent, node, whether the node's children are done)`, next last.
        let mut open: Vec<(NodeId,NodeId,bool)>=dom.children(parsed).map(|n|(doc,n,false)).collect();
        open.reverse();
        for &(_,n,_) in &open { dom.detach(n); }
        dom.free_subtree(parsed);
        while let Some((parent,node,done))=open.pop() {
            if done { self.host.documents.parser_steps.push_back(XmlStep::Run(node)); continue; }
            self.host.documents.parser_steps.push_back(XmlStep::Insert(parent,node));
            if dom.element_data(node).is_some_and(is_script_el) {
                dom.set_script_flags(node,true,false);
                open.push((parent,node,true));
            }
            let children: Vec<NodeId>=dom.children(node).collect();
            if children.is_empty() { continue; }
            // A script may remove an element the parser still appends to.
            self.host.pinned_nodes.insert(self.host.documents.parser_pins,node);
            self.host.documents.parser_pins+=1;
            for &child in children.iter().rev() {
                dom.detach(child);
                open.push((node,child,false));
            }
        }
    }

    /// The next step of an XML page: insert up to its next complete script.
    fn next_xml_step(&mut self) -> ParseStep {
        let doc=self.host.page.doc;
        while let Some(step)=self.host.documents.parser_steps.pop_front() {
            match step {
                XmlStep::Insert(parent,node)=>{ let _=self.host.page.dom.append_child(parent,node); }
                XmlStep::Run(n)=>if self.host.page.dom.is_connected(doc,n) { return ParseStep::ExecuteScript(n); }
            }
        }
        let pins=std::mem::take(&mut self.host.documents.parser_pins);
        self.host.pinned_nodes.drain(..pins);
        ParseStep::Done
    }

    // A sheet is classified on its first registration. An input boundary
    // can expose it to normal page reconciliation before the next script.
    fn reconcile_parser(&mut self) {
        self.host.page.parser_sheet_turn = true;
        self.host.reconcile_dom();
        self.host.page.parser_sheet_turn = false;
    }

    pub(crate) fn resume_parser(&mut self,events: &mut Events) {
        if self.streaming_document.is_some_and(|stream| stream.encoding.is_none()) { return; }
        let doc = self.document;
        let doc_node = self.host.page.doc;
        while self.document == doc && self.host.page.parser_blocked_on.is_none() && self.host.page.style_blocked.is_none() {
            let step=if self.host.documents.xml.contains(&doc_node) {
                if self.host.page.parser.is_none() { return; }
                self.next_xml_step()
            } else {
                let timed = self.host.sub.devtools.start();
                let page=&mut self.host.page;
                let Some(p)=page.parser.as_mut() else {return};
                let step=p.step(&mut page.dom);
                let instructions=p.take_processing_instructions();
                let over=p.node_limit_exceeded();
                crate::dom_extra_js::note_instructions(&mut self.host,instructions);
                if over {self.host.truncated();}
                self.host.sub.devtools.lap(timed, |p| &mut p.html_parse_us);
                step
            };
            crate::events_js::parser_handlers(&mut self.host);
            match step {
                ParseStep::NeedInput=>{
                    self.reconcile_parser();
                    self.parser_caught_up();
                    break;
                }
                ParseStep::Done=>{
                    self.host.page.parser=None;
                    // A sheet after the last script still blocks the deferred ones.
                    if !self.host.page.defer_queue.is_empty() {
                        self.reconcile_parser();
                    }
                    self.host.reap_detached_dom();
                    self.host.ready_state=ReadyState::Interactive;
                    self.host.page.timing.interactive(self.host.clock.now());
                    self.fire(Some(self.host.page.doc),"readystatechange","Event",false,false,Default::default(),events);
                    if self.document != doc || self.pending.is_some() { return; }
                    self.after_turn(events);
                    if self.document != doc { return; }
                    self.worker.finish_scanner();
                    self.drain_defer(events);
                    break;
                }
                ParseStep::ExecuteScript(n)=>{
                    if self.config.enable_js && self.host.page.dom.element_data(n).is_some_and(|e| !e.already_started) {
                        let options = ScriptOptions::new(&self.host,n,true);
                        let empty_inline = options.src.is_none() && child_text_content(&self.host.page.dom, n).is_empty();
                        if !empty_inline && options.kind != ScriptKind::Inert && self.host.owner_document(n) != doc_node {
                            // Moved to another document before preparation: it never runs.
                            self.host.page.dom.set_script_flags(n, true, true);
                        } else if empty_inline || options.kind == ScriptKind::Inert {
                            // HTML prepare-a-script: empty inline or inert script bails before setting already-started,
                            // and parser document is cleared so later text/type/src edits can still run it.
                            // The text the parser gave it needs no default policy then.
                            self.host.settle_meta_policies(doc_node);
                            if !empty_inline && self.host.csp(doc_node).is_some() {
                                let text = child_text_content(&self.host.page.dom, n);
                                self.host.frames.reporting.script_texts.insert(n, text);
                            }
                            self.host.page.dom.set_script_flags(n, false, false);
                        } else {
                            self.host.page.dom.set_script_flags(n,true,true);
                            self.reconcile_parser();
                            // An `<iframe srcdoc>` loads in a task of its own, after an inline script
                            // that follows it: that one may still listen for its `load`. The windows
                            // of all frames are there by then, in the order the frames came.
                            let inline = options.src.is_none();
                            let opening: Vec<NodeId> = self.host.actions.iter()
                                .filter_map(|a| match a { HostAction::FrameNavigate(f) if inline => Some(*f), _ => None }).collect();
                            let waiting: Vec<NodeId> = opening.iter().copied().filter(|&f| self.host.page.dom.has_attr(f, "srcdoc")).collect();
                            if !waiting.is_empty() { for f in opening { self.ensure_frame_for_navigation(f); } }
                            let (frames, now): (Vec<_>, _) = std::mem::take(&mut self.host.actions).into_iter()
                                .partition(|a| matches!(a, HostAction::FrameNavigate(f) if waiting.contains(f)));
                            self.host.actions = now;
                            self.after_turn(events);
                            if self.document != doc { return; }
                            self.microtasks(events);
                            if self.document != doc { return; }
                            self.host.actions.extend(frames);
                            // An inline script is judged as it is here, though it may have to wait for a style sheet.
                            let allowed = options.kind != ScriptKind::Classic || !inline || self.allows_inline_script(n);
                            if allowed && options.kind == ScriptKind::Classic && inline && self.script_blocking_sheet_pending() {
                                self.after_turn(events);
                                if self.document != doc { return; }
                                self.host.page.style_blocked = Some(StyleBlocked::Inline(n));
                                break;
                            }
                            if !inline { self.prepare_allowed_script(options,events); } else if allowed { self.prepare_script(options,events); }
                            if self.host.page.blocking_script == Some(n) {
                                self.host.page.parser_sheet_script = self.host.page.parser_blocked_on;
                            }
                            if self.document != doc { return; }
                        }
                    }
                    if self.host.page.parser_blocked_on.is_some() {break;}
                    if let Some(p)=self.host.page.parser.as_mut() {p.script_done();}
                }
            }
        }
    }

    fn prepare_script(&mut self,options: ScriptOptions,events: &mut Events) {
        // A running parser script can write several external scripts before
        // yielding. Only the first owns the parser's blocking fetch slot.
        if options.parser && options.kind == ScriptKind::Classic && options.src.is_some()
            && !options.asynchronous && !options.defer && self.host.page.parser_blocked_on.is_some() {
            self.host.page.written_scripts.push_back(options);
            return;
        }
        let ScriptOptions { node: n, parser, asynchronous, defer, kind, src, charset, cors } = options;
        match kind {
            ScriptKind::Inert => return,
            ScriptKind::ImportMap => return self.parse_import_map_script(n,events),
            _ => {}
        }
        let page=&self.host.page;
        if src.as_deref().is_some_and(str::is_empty) {
            // HTML §4.12.1.1: an empty `src=""` queues an element error task;
            // whitespace-only `src` resolves against the document base URL.
            self.host.page.pending_script_errors.push_back(n);
            return;
        }
        if kind == ScriptKind::Module { return self.prepare_module_script(n,parser,asynchronous,src.as_deref(),events); }
        let Some(src)=src.as_deref() else {
            let code=child_text_content(&page.dom, n);
            self.run_script(n,&code,None,events);return;
        };
        if self.pending.is_some() { return; }
        let owner = self.host.owner_document(n);
        let base = self.host.document_base(owner);
        let url = Url::parse_with_base(src, &base);
        let id=self.handle();
        self.host.modules.classic.prepared_in.insert(id, owner);
        if let Some(integrity) = self.host.page.dom.get_attr(n, "integrity").filter(|s| !s.trim().is_empty()) {
            self.host.page.script_integrity.insert(id, integrity.to_owned());
        }
        if let Some(cs) = charset.filter(|s| !s.trim().is_empty()) {
            self.host.page.script_charset.insert(id, cs);
        }
        if asynchronous {self.host.page.async_scripts.insert(id,n);}
        else if !parser {self.host.page.ordered_scripts.push_back(DeferItem::Classic { script_id: id, node: n });}
        else if defer {self.host.page.defer_queue.push_back(DeferItem::Classic { script_id: id, node: n });}
        else {self.host.page.parser_blocked_on=Some(id);self.host.page.blocking_script=Some(n);}
        if url.is_ok() {
            self.worker.set_element_referrer(crate::fetch_worker::ResourceOverrideKey::Script(id), self.host.page.dom.get_attr(n, "referrerpolicy"));
        }
        let loaded=url.is_ok_and(|url| self.fetch_subresource_for(owner,ResourceKind::Script {script_id:id},url,cors,events));
        if !loaded {
            self.host.page.script_sources.insert(id,Err("Could not load script".into()));
            if self.host.page.parser_blocked_on==Some(id) {
                self.host.page.parser_blocked_on=None;self.host.page.blocking_script=None;
                self.external_ready(id,n,events);
            } else if !parser && !asynchronous { self.drain_ordered(events); } else if asynchronous {
                self.host.page.async_scripts.remove(&id);self.external_ready(id,n,events);
            }
        }
    }

    fn run_script(&mut self,n: NodeId,source: &str,source_url: Option<&str>,events: &mut Events) {
        self.set_fuel(self.config.script_ops_budget);
        let Some(js)=&mut self.js else {return};
        let owner_doc = self.host.owner_document(n);
        let old=self.host.current_script.replace((owner_doc, n));
        if let Some((_, p)) = old { self.host.pinned_nodes.push(p); }
        let frame = self.host.frames.frame_of_doc(owner_doc);
        let doc_url = self.host.document_url(owner_doc).to_string();
        let url = source_url.map(str::to_owned).unwrap_or(doc_url);
        crate::modules_js::install_import_hook(js);
        let outer_base = self.host.enter_classic_script(owner_doc, source_url);
        self.stats.scripts_executed+=1;
        let timed = self.host.sub.devtools.start_js();
        let diag = makepad_web_net::diag::diag_enabled().then(|| (std::time::Instant::now(), js.parse_stats()));
        let result = if let Some(f) = frame {
            js.with_context(Some(&mut self.host), |cx| {
                let prev = with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, Some(f))))?;
                let r = eval_nested(cx, source, &url);
                let _ = with_host(cx, |vm, h| {
                    crate::frames::switch_frame(vm, h, prev);
                    Ok(())
                });
                r
            })
        } else {
            js.eval_with_host(source,&url,&mut self.host).map(|_| ())
        };
        if let Some((started, before)) = diag {
            let ns = started.elapsed().as_nanos();
            let s = js.parse_stats().since(before);
            makepad_web_net::diag::emit(format_args!(
                "DIAG_SCRIPT bytes={} ns={ns} parse_ns={} compile_ns={} lazy_compile_ns={} lazy_compiles={} lazy_reparsed_bytes={} stubs_made={} funcs_compiled={} gc_ns={} ops={} cache_hits={} cache_hydrate_ns={} url={}",
                source.len(), s.parse_ns, s.compile_ns, s.lazy_compile_ns, s.lazy_compiles, s.lazy_reparsed_bytes,
                s.stubs_made, s.funcs_compiled, s.gc_ns, js.last_ops_used(), s.cache_hits, s.cache_hydrate_ns, makepad_web_net::diag::sanitize_url_str(&url)
            ));
        }
        self.record_ops();
        self.host.sub.devtools.end_js(timed, |p| &mut p.js_exec_us);
        if let Err(e)=result {self.report_script_error(e, &url, 1, 1);}
        self.host.current_script=old;
        self.host.leave_classic_script(owner_doc, outer_base);
        if old.is_some() { self.host.pinned_nodes.pop(); }
        self.microtasks(events);
        self.after_turn(events);
    }

    pub(crate) fn eval_javascript_url(&mut self, code: &str, events: &mut Events) {
        self.set_fuel(self.config.script_ops_budget);
        let Some(js) = &mut self.js else { return };
        let url = self.url.clone();
        self.stats.scripts_executed += 1;
        let result = js.eval_with_host(code, &url, &mut self.host).map(|_| ());
        self.record_ops();
        if let Err(e) = result { self.report_script_error(e, &url, 1, 1); }
        self.microtasks(events);
        self.after_turn(events);
    }

}

#[path = "scripts_load.rs"]
mod scripts_load;
