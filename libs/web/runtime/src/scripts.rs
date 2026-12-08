#![forbid(unsafe_code)]
use crate::charset;
use crate::modules_js::DeferItem;
use crate::fetch_worker::{DecodedPayload,ResourceKind};
use crate::js_host::{with_host,HostAction,WebHost};
use crate::session::{Events,PageSession};
use makepad_js::error::JsResult;
use makepad_js::{ErrorKind,JsContext,JsException,JsValue,ObjectKind};
use makepad_web_dom::{Dom,HtmlParser,NodeId,ParseStep};
use makepad_web_net::{RequestMode,Url};

#[derive(Clone,Copy,PartialEq,Eq)]
pub(crate) enum ReadyState { Loading, Interactive, Complete }
impl ReadyState {
    pub fn as_str(self) -> &'static str { match self { Self::Loading=>"loading",Self::Interactive=>"interactive",Self::Complete=>"complete" } }
}

const MAX_DYNAMIC_SCRIPTS_PER_TURN: usize = 64;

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
    if let (Some(target),Some(event)) = (dom.get_attr(n,"for"),dom.get_attr(n,"event")) {
        let space = |c:char|matches!(c,' '|'\t'|'\n'|'\r'|'\x0c');
        let event=event.trim_matches(space);
        if !target.trim_matches(space).eq_ignore_ascii_case("window") ||
            !(event.eq_ignore_ascii_case("onload") || event.eq_ignore_ascii_case("onload()")) { return false; }
    }
    if let Some(ty) = dom.get_attr(n,"type") {
        return ty.is_empty() || crate::modules_js::javascript_mime(
            ty.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0c')));
    }
    dom.get_attr(n,"language").filter(|s| !s.is_empty()).is_none_or(|language|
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

const XLINK_NS: &str = "http://www.w3.org/1999/xlink";

pub(crate) fn is_script_el(e: &makepad_web_dom::ElementData) -> bool {
    e.is_html("script") || (e.ns == makepad_web_dom::Namespace::Svg && e.tag == "script")
}

fn script_src(h: &WebHost, n: NodeId) -> Option<String> {
    if h.page.dom.element_data(n).is_some_and(|e| e.ns == makepad_web_dom::Namespace::Svg && e.tag == "script") {
        h.get_attr_ns(n, None, "href").or_else(|| h.get_attr_ns(n, Some(XLINK_NS), "href"))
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
        || !h.is_in_active_doc(n) { return; }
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
    let compiled = makepad_js::parser::parse_script(source,&mut vm.atoms)
        .and_then(|(ast,root)| makepad_js::compiler::compile_script(&ast,root,&vm.atoms,&mut vm.heap,name));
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
            let script = vm.alloc_object(Some(vm.realm.function_proto),ObjectKind::Closure {
                func,upvalues:vec![],home_object:None,field_init:None,is_arrow:false,
            });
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
        let is_iframe = with_host(cx, |vm, h| {
            if h.page.dom.element_data(n).is_some_and(|e| e.is_html("iframe") || e.is_html("frame")) {
                h.frames.pending_setup.remove(&n);
                if h.is_in_active_doc(n) {
                    crate::frames::ensure_frame(vm, h, n)?;
                }
                return Ok(true);
            }
            Ok(false)
        })?;
        if is_iframe { return Ok(()); }
        let job = with_host(cx,|_,h| {
            if !h.is_in_active_doc(n) { return Ok(None); }
            h.inline_script_count += 1;
            if h.inline_script_count > MAX_DYNAMIC_SCRIPTS_PER_TURN {
                if h.inline_script_count == MAX_DYNAMIC_SCRIPTS_PER_TURN + 1 {
                    h.console(3,"Script aborted: host action limit exceeded".into()); h.js_errors += 1;
                }
                return Ok(None);
            }
            let old = h.current_script;
            if let Some((_, old_n)) = old { h.pinned_nodes.push(old_n); }
            let doc = h.owner_document(n);
            let frame = h.frames.frame_of_doc(doc);
            h.current_script = (h.page.dom.subtree_root(n) == doc).then_some((doc, n));
            let url = h.document_url(doc).to_string();
            Ok(Some((child_text_content(&h.page.dom, n), url, old, frame)))
        })?;
        let Some((source, url, old, frame)) = job else { return Ok(()) };
        if frame.is_some() { let _ = crate::frames::wrap_frame_globals(cx, None); }
        let prev_frame = with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, frame)))?;
        let result = eval_nested(cx, &source, &url);
        if let Some(f) = frame { let _ = crate::frames::wrap_frame_globals(cx, Some(f)); }
        let _ = with_host(cx, |vm, h| {
            crate::frames::switch_frame(vm, h, prev_frame);
            h.current_script = old;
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
    let children: Vec<NodeId> = h.page.dom.children(doc).collect();
    for c in children {
        crate::dom_bindings::detach(h, c);
    }
    if doc != h.page.doc {
        let entry_url = h.page.url.clone();
        h.documents.urls.insert(doc, entry_url.clone());
        if let Some(iframe) = h.frames.frame_of_doc(doc) {
            if let Some(st) = h.frames.by_iframe.get_mut(&iframe) {
                st.url = entry_url;
                st.ready_state = ReadyState::Loading;
            }
        }
    }
    let mut p = HtmlParser::new(doc);
    p.set_max_nodes(Some(h.config.max_dom_nodes));
    p.set_scripting(h.config.enable_js);
    h.documents.open_parsers.insert(doc, p);
    h.dirty.hints = true;
    h.dirty.style = true;
    h.dirty.layout = true;
    Ok(())
}

fn drain_open_parser(cx: &mut JsContext, doc: NodeId) -> JsResult<()> {
    let frame = with_host(cx, |_, h| Ok(h.frames.frame_of_doc(doc)))?;
    loop {
        let job = with_host(cx, |vm, h| {
            let Some(p) = h.documents.open_parsers.get_mut(&doc) else { return Ok(None); };
            let step = p.step(&mut h.page.dom);
            if p.node_limit_exceeded() {
                h.truncated();
                return Err(vm.range_error("DOM node limit exceeded"));
            }
            crate::events_js::parser_handlers_for(h, doc);
            let ParseStep::ExecuteScript(n) = step else { return Ok(None); };
            if !h.is_active_doc(doc) {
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
                h.actions.push(HostAction::RunDynamicScript(ScriptOptions::new(h, n, false)));
                return Ok(Some((None, None)));
            }
            let prev = h.current_script.replace((doc, n));
            if let Some((_, p)) = prev { h.pinned_nodes.push(p); }
            let url = h.document_url(doc).to_string();
            Ok(Some((Some((child_text_content(&h.page.dom, n), url)), prev)))
        })?;
        let Some((source, prev)) = job else { break; };
        let evaluated = if let Some((code, url)) = source {
            if frame.is_some() { let _ = crate::frames::wrap_frame_globals(cx, None); }
            let prev_frame = with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, frame)))?;
            let value = eval_nested(cx, &code, &url);
            if let Some(f) = frame { let _ = crate::frames::wrap_frame_globals(cx, Some(f)); }
            let _ = with_host(cx, |vm, h| {
                crate::frames::switch_frame(vm, h, prev_frame);
                h.current_script = prev;
                if prev.is_some() { h.pinned_nodes.pop(); }
                Ok(())
            });
            value
        } else { Ok(()) };
        with_host(cx, |_, h| {
            if let Some(p) = h.documents.open_parsers.get_mut(&doc) { p.script_done(); }
            Ok(())
        })?;
        evaluated?;
    }
    Ok(())
}

pub(crate) fn document_open(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        open_document_parser(vm, h, doc)?;
        Ok(t)
    })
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
        crate::events_js::parser_handlers_for(h, doc);
        let iframe = h.frames.frame_of_doc(doc);
        if let Some(f) = iframe {
            if let Some(st) = h.frames.by_iframe.get_mut(&f) { st.ready_state = ReadyState::Complete; }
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

fn write_impl(cx: &mut JsContext, t: JsValue, a: &[JsValue], newline: bool) -> JsResult<JsValue> {
    let mut html = String::new();
    for &v in a {
        let s = crate::trusted_types_js::verify_html(cx, v, "Document write")?;
        if html.len().saturating_add(s.len()) > 1024*1024 { return Err(cx.vm.range_error("document.write limit exceeded")); }
        html.push_str(&s);
    }
    if newline { html.push('\n'); }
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
            if h.page.doc_write_depth >= 20 || h.page.doc_write_bytes.saturating_add(html.len()) > 1024*1024 {
                return Err(vm.range_error("document.write limit exceeded"));
            }
            h.page.doc_write_bytes += html.len();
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
                if h.page.doc_write_depth >= 20 || h.page.doc_write_bytes.saturating_add(html.len()) > 1024*1024 {
                    return Err(vm.range_error("document.write limit exceeded"));
                }
                h.page.doc_write_bytes += html.len();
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
        }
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
                        let Some(p) = h.frames.by_iframe.get_mut(&iframe).and_then(|f| f.parser.as_mut()) else { return Ok(None) };
                        let step = p.step_inserted(&mut h.page.dom);
                        if p.node_limit_exceeded() { h.truncated(); return Err(vm.range_error("DOM node limit exceeded")); }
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
                        let prev = h.current_script.replace((doc, n));
                        if let Some((_, p)) = prev { h.pinned_nodes.push(p); }
                        let url = h.document_url(doc).to_string();
                        Ok(Some((Some((child_text_content(&h.page.dom, n), url)), prev)))
                    })?;
                    let Some((source, prev)) = job else { break };
                    let evaluated = if let Some((code, url)) = source {
                        let _ = crate::frames::wrap_frame_globals(cx, None);
                        let prev_f = with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, Some(iframe))))?;
                        let v = eval_nested(cx, &code, &url);
                        let _ = crate::frames::wrap_frame_globals(cx, Some(iframe));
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
                if p.node_limit_exceeded() {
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
                let prev=h.current_script.replace((doc, n));
                if let Some((_, p)) = prev { h.pinned_nodes.push(p); }
                Ok(Some((n,Some(child_text_content(&h.page.dom, n)),prev,false)))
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

impl PageSession {
    pub(crate) fn start_parser(&mut self,html: &str,events: &mut Events) {
        let mut p=HtmlParser::new(self.host.page.doc);
        p.set_max_nodes(Some(self.config.max_dom_nodes));
        p.set_scripting(self.config.enable_js);
        p.feed(html); p.set_eof();
        self.host.page.parser=Some(p);
        self.resume_parser(events);
    }

    fn resume_parser(&mut self,events: &mut Events) {
        let doc = self.document;
        while self.document == doc && self.host.page.parser_blocked_on.is_none() {
            let timed = self.host.sub.devtools.start();
            let page=&mut self.host.page;
            let Some(p)=page.parser.as_mut() else {return};
            let step=p.step(&mut page.dom);
            if p.node_limit_exceeded() {self.host.truncated();}
            self.host.sub.devtools.lap(timed, |p| &mut p.html_parse_us);
            crate::events_js::parser_handlers(&mut self.host);
            match step {
                ParseStep::NeedInput=>break,
                ParseStep::Done=>{
                    self.host.page.parser=None;
                    self.host.reap_detached_dom();
                    self.host.ready_state=ReadyState::Interactive;
                    self.host.page.timing.interactive(self.host.clock.now());
                    self.fire(Some(self.host.page.doc),"readystatechange","Event",false,false,Default::default(),events);
                    if self.document != doc || self.pending.is_some() { return; }
                    self.after_turn(events);
                    if self.document != doc { return; }
                    self.drain_defer(events);
                    break;
                }
                ParseStep::ExecuteScript(n)=>{
                    if self.config.enable_js && self.host.page.dom.element_data(n).is_some_and(|e| !e.already_started) {
                        let options = ScriptOptions::new(&self.host,n,true);
                        let empty_inline = options.src.is_none() && child_text_content(&self.host.page.dom, n).is_empty();
                        if empty_inline || options.kind == ScriptKind::Inert {
                            // HTML prepare-a-script: empty inline or inert script bails before setting already-started,
                            // and parser document is cleared so later text/type/src edits can still run it.
                            self.host.page.dom.set_script_flags(n, false, false);
                        } else {
                            self.host.page.dom.set_script_flags(n,true,true);
                            self.after_turn(events);
                            if self.document != doc { return; }
                            self.microtasks(events);
                            if self.document != doc { return; }
                            self.prepare_script(options,events);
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
        let base = self.host.document_base(self.host.owner_document(n));
        let url = Url::parse_with_base(src, &base);
        let id=self.handle();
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
        let loaded=url.is_ok_and(|url| self.fetch_subresource_cors(ResourceKind::Script {script_id:id},url,RequestMode::NoCors,cors,events));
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
        self.stats.scripts_executed+=1;
        let timed = self.host.sub.devtools.start_js();
        let result = if let Some(f) = frame {
            js.with_context(Some(&mut self.host), |cx| {
                let _ = crate::frames::wrap_frame_globals(cx, None);
                let prev = with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, Some(f))))?;
                let r = eval_nested(cx, source, &url);
                let _ = crate::frames::wrap_frame_globals(cx, Some(f));
                let _ = with_host(cx, |vm, h| {
                    crate::frames::switch_frame(vm, h, prev);
                    Ok(())
                });
                r
            })
        } else {
            js.eval_with_host(source,&url,&mut self.host).map(|_| ())
        };
        self.record_ops();
        self.host.sub.devtools.end_js(timed, |p| &mut p.js_exec_us);
        if let Err(e)=result {self.report_script_error(e, &url, 1, 1);}
        self.host.current_script=old;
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

    fn external_ready(&mut self,id: u64,n: NodeId,events: &mut Events) {
        let Some(result)=self.host.page.script_sources.remove(&id) else {return};
        let doc = self.document;
        self.host.pinned_nodes.push(n);
        let event=match result {
            Ok((source, url))=>{self.run_script(n,&source,Some(&url),events);"load"}
            Err(error)=>{
                if makepad_web_net::diag::diag_enabled() {
                    let base = self.host.document_base(self.host.owner_document(n));
                    if let Some(url) = script_src(&self.host,n).and_then(|s| Url::parse_with_base(&s,&base).ok()) { makepad_web_net::diag::resource_failure("script", &url, &error); }
                }
                self.host.console(3,error);self.host.js_errors+=1;"error"}
        };
        if self.document != doc { return; }
        if self.host.page.dom.node(n).is_some() {
            let parser_doc = self.host.page.dom.element_data(n).is_some_and(|e| e.parser_inserted)
                .then(|| self.host.owner_document(n));
            let prev_ip = if let Some(pd) = parser_doc { self.host.frames.insertion_point_doc.replace(pd) } else { self.host.frames.insertion_point_doc };
            self.fire(Some(n),event,"Event",false,false,Default::default(),events);
            self.host.frames.insertion_point_doc = prev_ip;
        }
        if self.document != doc { return; }
        self.host.pinned_nodes.pop();
    }
    pub(crate) fn script_arrived(&mut self,id: u64,result: Result<DecodedPayload,String>,events: &mut Events) {
        let doc = self.document;
        let integrity = self.host.page.script_integrity.remove(&id);
        let script_cs = self.host.page.script_charset.remove(&id);
        let source=result.and_then(|payload| match payload {
            DecodedPayload::Bytes {bytes,content_type,headers,final_url,status,..} => {
                crate::perf_observer_js::record_resource(&mut self.host, "script", &final_url, &headers, status, bytes.len());
                if let Some(expected) = integrity.as_deref() {
                    if !crate::sri::matches_integrity(expected, &bytes) {
                        return Err(format!("Failed integrity check for {final_url}"));
                    }
                }
                let extracted = makepad_web_net::MimeType::extract_from_headers(&headers)
                    .or_else(|| content_type.as_deref().and_then(makepad_web_net::MimeType::parse));
                let mime = extracted.as_ref().map(|m| m.essence()).unwrap_or_default();
                let nosniff = makepad_web_net::has_nosniff(&headers);
                if matches!(mime.as_str(), "text/html" | "application/xhtml+xml" | "text/css" | "text/csv")
                    || extracted.as_ref().is_some_and(|m| m.is_image() || m.is_audio_or_video())
                    || (nosniff && !extracted.as_ref().is_some_and(makepad_web_net::MimeType::is_javascript)) {
                    return Err(format!("Cannot execute {final_url} as a script (Content-Type: {mime})"));
                }
                Ok((charset::decode_text_with_fallback(&bytes,content_type.as_deref(),script_cs.as_deref()), final_url.to_string()))
            }
            _=>Err("Invalid script resource".into()),
        });
        self.host.page.script_sources.insert(id,source);
        if self.host.page.parser_blocked_on==Some(id) {
            self.host.page.parser_blocked_on=None;
            let finished = self.host.page.blocking_script.take();
            let after_writes = finished.and_then(|n| self.host.page.pending_writes.remove(&n));
            if let Some(n)=finished {self.external_ready(id,n,events);}
            if self.document != doc { return; }
            while self.host.page.parser_blocked_on.is_none() {
                let Some(next) = self.host.page.written_scripts.pop_front() else { break };
                self.prepare_script(next,events);
                if self.document != doc { return; }
            }
            if self.host.page.parser_blocked_on.is_some() {
                if let (Some(blk), Some(after)) = (self.host.page.blocking_script, after_writes) {
                    self.host.page.pending_writes.entry(blk).or_default().push_str(&after);
                }
                return;
            }
            if let Some(p)=self.host.page.parser.as_mut(){
                p.script_done();
                if let Some(after) = after_writes { p.insert_at_cursor(&after); }
            }
            self.resume_parser(events);
        } else if let Some(n)=self.host.page.async_scripts.remove(&id) {self.external_ready(id,n,events);}
        else {
            self.drain_ordered(events);
            if self.document == doc && self.host.page.parser.is_none() { self.drain_defer(events); }
        }
    }

    pub(crate) fn drain_ordered(&mut self,events: &mut Events) {
        if self.host.page.draining_ordered { return; }
        self.host.page.draining_ordered = true;
        let doc = self.document;
        while self.document == doc && self.pending.is_none() {
            match self.host.page.ordered_scripts.front().copied() {
                Some(DeferItem::Classic { script_id,node }) if self.host.page.script_sources.contains_key(&script_id) => {
                    self.host.page.ordered_scripts.pop_front();
                    self.external_ready(script_id,node,events);
                }
                Some(DeferItem::Module { graph_id,.. }) if self.host.modules.is_ready(graph_id) => {
                    self.host.page.ordered_scripts.pop_front();
                    self.run_graph(graph_id,events);
                }
                _ => break,
            }
        }
        if self.document == doc { self.host.page.draining_ordered = false; }
    }

    pub(crate) fn drain_defer(&mut self,events: &mut Events) {
        if self.host.modules.draining_defer { return; }
        self.host.modules.draining_defer = true;
        let doc = self.document;
        while self.document == doc && self.pending.is_none() && self.host.page.parser.is_none() && !self.host.modules.evaluating_defer {
            match self.host.page.defer_queue.front().copied() {
                Some(DeferItem::Classic { script_id, node }) if self.host.page.script_sources.contains_key(&script_id) => {
                    self.host.page.defer_queue.pop_front();
                    self.external_ready(script_id,node,events);
                }
                Some(DeferItem::Module { graph_id, node }) if self.host.modules.is_ready(graph_id) => {
                    self.host.page.defer_queue.pop_front();
                    self.run_deferred_module(graph_id,node,events);
                }
                _ => break,
            }
        }
        if self.document == doc { self.host.modules.draining_defer = false; }
    }

    pub(crate) fn finish_parsing_events(&mut self,events: &mut Events) {
        let doc = self.document;
        // A handler may insert another empty script. Give that element its
        // own turn and leave pending elements rooted until dispatch.
        for _ in 0..self.host.page.pending_script_errors.len() {
            if self.pending.is_some() { return; }
            let node = self.host.page.pending_script_errors.pop_front().unwrap();
            let owner_doc = self.host.owner_document(node);
            if self.host.frames.frame_of_doc(owner_doc).is_some() {
                if let Some(js) = &mut self.js {
                    let _ = js.with_context(Some(&mut self.host), |cx| crate::frames::wrap_frame_globals(cx, None));
                }
            }
            self.fire(Some(node),"error","Event",false,false,Default::default(),events);
            if self.document != doc { return; }
        }
        if self.pending.is_some() || self.document==0 || self.host.ready_state!=ReadyState::Interactive || !self.host.page.defer_queue.is_empty() || self.host.modules.evaluating_defer {return;}
        if !self.host.page.dom_content_loaded {
            self.host.page.dom_content_loaded=true;
            self.host.page.timing.dcl_start(self.host.clock.now());
            self.fire(Some(self.host.page.doc),"DOMContentLoaded","Event",true,false,Default::default(),events);
            if self.document == doc { self.host.page.timing.dcl_end(self.host.clock.now()); }
        }
        if self.document != doc || self.pending.is_some() { return; }
        if self.outstanding==0 && self.host.page.ordered_scripts.is_empty() && !self.host.modules.has_script_loads() {
            // This transition also latches window.load for this document:
            // later resource completions no longer enter the Interactive arm.
            self.host.ready_state=ReadyState::Complete;
            self.host.page.timing.complete(self.host.clock.now());
            self.fire(Some(self.host.page.doc),"readystatechange","Event",false,false,Default::default(),events);
            if self.document != doc || self.pending.is_some() { return; }
            self.host.page.timing.load_start(self.host.clock.now());
            self.fire(None,"load","Event",false,false,Default::default(),events);
            if self.document == doc { self.host.page.timing.load_end(self.host.clock.now()); }
            if self.document == doc && self.pending.is_none() && std::mem::take(&mut self.popstate_after_load) {
                let state = self.history.current().and_then(|e|e.state_json.clone());
                self.fire_popstate(state.as_deref(),events);
            }
        }
    }

    pub(crate) fn after_turn(&mut self,events: &mut Events) {
        const MAX_HOST_ACTIONS_PER_TURN: usize = 128;
        // Passive loads (images, style sheets, fonts, media) have a budget of their own: a page
        // of many images never uses up the one that stops a runaway script.
        const MAX_RESOURCE_ACTIONS_PER_TURN: usize = 1024;
        if self.in_after_turn { return; }
        self.custom_element_checkpoint(events);
        self.in_after_turn = true;
        let doc = self.document;
        let mut scripts = 0;
        let mut actions = 0;
        let mut resources = 0usize;
        while self.document == doc {
            self.host.reconcile_dom();
            let Some(first) = self.host.actions.first() else { break };
            if matches!(first,HostAction::Resource(..)) {
                resources += 1;
                if resources > MAX_RESOURCE_ACTIONS_PER_TURN {
                    // Only the loads go; scripts, fetches and navigations queued with them still run.
                    let mut fonts = Vec::new();
                    self.host.actions.retain(|a| match a {
                        HostAction::Resource(ResourceKind::Font { face_id },_) => { fonts.push(*face_id); false }
                        HostAction::Resource(..) => false,
                        _ => true,
                    });
                    if resources == MAX_RESOURCE_ACTIONS_PER_TURN + 1 {
                        self.host.console(2,"Resource loads left out: more than 1024 in one turn".into());
                    }
                    for face_id in fonts { self.font_arrived(face_id,Err("resource limit".into()),events); }
                    continue;
                }
            } else {
                if matches!(first,HostAction::RunDynamicScript(_)) { scripts += 1; }
                actions += 1;
            }
            if scripts > MAX_DYNAMIC_SCRIPTS_PER_TURN || actions > MAX_HOST_ACTIONS_PER_TURN {
                let nav = self.nav_id;
                let mut fetches = Vec::new();
                for action in std::mem::take(&mut self.host.actions) {
                    if self.nav_id != nav { break; }
                    match action {
                        HostAction::JsFetch(job) => fetches.push(job.id),
                        HostAction::ModuleFetch { url_id, .. } => self.module_arrived(url_id,Err("Host action limit exceeded".into()),events),
                        HostAction::ModuleAdvance => self.advance_module_graphs(events),
                        HostAction::ModuleDeferContinue => self.drain_defer(events),
                        _ => {}
                    }
                }
                if !fetches.is_empty() && self.nav_id == nav { self.cancel_js_fetches(fetches,"Host action limit exceeded"); }
                self.host.js_errors += 1;
                self.host.console(3,"Script aborted: host action limit exceeded".into());
                break;
            }
            // Keep the remaining nodes visible to the collector while callbacks run.
            match self.host.actions.remove(0) {
                HostAction::Resource(kind,url)=>{self.fetch_subresource(kind,url,RequestMode::NoCors,events);}
                HostAction::RunDynamicScript(script)=>self.prepare_script(script,events),
                HostAction::JsFetch(job) => self.submit_js_fetch(job, events),
                HostAction::ModuleFetch { url_id, url, credentials, blocks_load, blob } => self.submit_module_fetch(url_id,url,credentials,blocks_load,blob,events),
                HostAction::ModuleAdvance => self.advance_module_graphs(events),
                HostAction::ModuleDeferContinue => self.drain_defer(events),
                HostAction::FrameNavigate(iframe) => self.navigate_iframe(iframe, events),
                HostAction::FrameNavigateUrl(iframe, url) => self.navigate_iframe_url(iframe, url, events),
                HostAction::FrameLoadRelease => { self.outstanding = self.outstanding.saturating_sub(1); }
                HostAction::WindowStop => crate::frames_nav::stop_window(self, events),
                action => self.apply_history_action(action, events),
            }
        }
        self.in_after_turn = false;
        if self.document != doc { return; }
        self.host.xhrs.submit_pending(&self.worker);
        self.host.reconcile_dom();
        self.host.reap_detached_dom();
        self.title.clone_from(&self.host.title);
        self.stats.js_errors=self.host.js_errors;
        events.append(&mut self.host.events_out);
    }
}
