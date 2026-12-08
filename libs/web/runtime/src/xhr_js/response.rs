//! XHR exposes the fetch layer's filtered header list and converts the received
//! body lazily. Identity-bearing response objects are cached on the wrapper.
use super::{receiver, Ready};
use crate::blob_js::{alloc_blob, BlobData};
use crate::js_host::{arg, internal, with_host};
use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsException, JsValue};
use makepad_web_net::Url;
use std::collections::BTreeMap;

pub(super) struct Response {
    bytes: Vec<u8>,
    headers: BTreeMap<String, String>,
    mime: Option<String>,
    url: String,
    status: u16,
    pub cached: Option<JsValue>,
}

impl Response {
    pub fn new(bytes: Vec<u8>, headers: Vec<(String, String)>, mime: Option<String>, url: Url, status: u16) -> Self {
        let mut combined = BTreeMap::<String, String>::new();
        for (k, v) in headers {
            let entry = combined.entry(k.to_ascii_lowercase());
            let v = v.trim_matches([' ', '\t']);
            entry
                .and_modify(|old| {
                    old.push_str(", ");
                    old.push_str(v);
                })
                .or_insert_with(|| v.into());
        }
        let mut url = url.to_string();
        if let Some(i) = url.find('#') {
            url.truncate(i);
        }
        Self {
            bytes,
            headers: combined,
            mime,
            url,
            status,
            cached: None,
        }
    }
}

pub(super) fn set_header(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    if a.len() < 2 {
        return Err(cx.vm.type_error("setRequestHeader requires a name and a value"));
    }
    let name = cx.to_string(a[0])?.to_ascii_lowercase();
    let value = cx.to_string(a[1])?;
    if name.chars().chain(value.chars()).any(|c| u32::from(c) > 255) {
        return Err(cx.vm.type_error("HTTP headers require ByteString values"));
    }
    let value = value.trim_matches([' ', '\t', '\r', '\n']);
    with_host(cx, |vm, h| {
        let r = h.xhrs.states.get_mut(&id).unwrap();
        if r.ready != Ready::Opened || r.active.is_some() {
            return Err(h.dom_exception(
                vm,
                "InvalidStateError",
                "Set request headers after open and before send",
            ));
        }
        if !crate::fetch_js::token(&name) || value.contains(['\r', '\n', '\0']) {
            return Err(h.dom_exception(vm, "SyntaxError", "Invalid HTTP header"));
        }
        if !crate::fetch_js::forbidden_request_header(&name, value) {
            if let Some((_, existing)) = r.headers.iter_mut().find(|(k, _)| k == &name) {
                existing.push_str(", ");
                existing.push_str(value);
            } else {
                r.headers.push((name, value.into()));
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(super) fn get_header(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    if a.is_empty() {
        return Err(cx.vm.type_error("getResponseHeader requires a name"));
    }
    let name = cx.to_string(a[0])?.to_ascii_lowercase();
    if name.chars().any(|c| u32::from(c) > 255) {
        return Err(cx.vm.type_error("HTTP header names require ByteStrings"));
    }
    with_host(cx, |vm, h| {
        Ok(h.xhrs.states[&id]
            .response
            .as_ref()
            .and_then(|r| r.headers.get(&name))
            .map_or(JsValue::NULL, |v| vm.new_string(v)))
    })
}

pub(super) fn all_headers(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    with_host(cx, |vm, h| {
        let mut out = String::new();
        if let Some(r) = &h.xhrs.states[&id].response {
            for (name, value) in &r.headers {
                out.push_str(name);
                out.push_str(": ");
                out.push_str(value);
                out.push_str("\r\n");
            }
        }
        vm.check_string_len(out.len())?;
        Ok(vm.new_string(&out))
    })
}

pub(super) fn override_mime(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    if a.is_empty() {
        return Err(cx.vm.type_error("overrideMimeType requires a MIME type"));
    }
    let mime = cx.to_string(arg(a, 0))?;
    let essence = mime.split(';').next().unwrap_or("").trim();
    let valid = essence
        .split_once('/')
        .is_some_and(|(ty, sub)| crate::fetch_js::token(ty) && crate::fetch_js::token(sub));
    with_host(cx, |vm, h| {
        let r = h.xhrs.states.get_mut(&id).unwrap();
        if r.ready >= Ready::Loading {
            return Err(h.dom_exception(vm, "InvalidStateError", "Response body is already loading"));
        }
        r.override_mime = Some(if valid {
            mime.to_string()
        } else {
            "application/octet-stream".into()
        });
        Ok(JsValue::UNDEFINED)
    })
}

// The HTTP client retains status codes but drops the wire reason phrase.
fn status_text(code: u16) -> &'static str {
    match code {
        100 => "Continue",
        101 => "Switching Protocols",
        102 => "Processing",
        103 => "Early Hints",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        204 => "No Content",
        205 => "Reset Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        208 => "Already Reported",
        226 => "IM Used",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        305 => "Use Proxy",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        417 => "Expectation Failed",
        418 => "I'm a teapot",
        421 => "Misdirected Request",
        422 => "Unprocessable Content",
        423 => "Locked",
        424 => "Failed Dependency",
        425 => "Too Early",
        426 => "Upgrade Required",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        451 => "Unavailable For Legal Reasons",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        506 => "Variant Also Negotiates",
        507 => "Insufficient Storage",
        508 => "Loop Detected",
        510 => "Not Extended",
        511 => "Network Authentication Required",
        _ => "",
    }
}

pub(super) fn get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    with_host(cx, |vm, h| {
        let r = &h.xhrs.states[&id];
        let res = r.response.as_ref();
        Ok(match key {
            "readyState" => JsValue::from_i32(r.ready as i32),
            "status" => JsValue::from_i32(i32::from(res.map_or(0, |res| res.status))),
            "statusText" => vm.new_string(res.map_or("", |res| status_text(res.status))),
            "responseURL" => vm.new_string(res.map_or("", |res| &res.url)),
            "upload" => internal(vm, t, 0),
            "withCredentials" => JsValue::from_bool(r.credentials),
            "timeout" => JsValue::number(f64::from(r.timeout)),
            "responseType" => vm.new_string(&r.response_type),
            "responseXML" => {
                if !matches!(r.response_type.as_str(), "" | "document") {
                    return Err(h.dom_exception(vm, "InvalidStateError", "responseXML requires empty or document responseType"));
                }
                let Some(res) = res.filter(|_| r.ready == Ready::Done) else {
                    return Ok(JsValue::NULL);
                };
                if let Some(value) = res.cached {
                    return Ok(value);
                }
                let raw_mime = r.override_mime.as_deref().or(res.mime.as_deref()).unwrap_or("text/xml");
                let essence = raw_mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                let is_html = essence == "text/html";
                let is_xml = essence.is_empty() || essence == "text/xml" || essence == "application/xml" || essence.ends_with("+xml");
                if !is_xml && !(is_html && r.response_type == "document") {
                    return Ok(JsValue::NULL);
                }
                let text = crate::charset::decode_text(&res.bytes, Some(raw_mime));
                let url = Url::parse(&res.url).ok();
                let max = h.config.max_dom_nodes;
                if h.page.dom.node_count() >= max { return Ok(JsValue::NULL); }
                let doc = h.page.dom.create_document();
                h.detached_roots.insert(doc);
                if let Some(u) = url { h.documents.urls.insert(doc, u); }
                if is_html {
                    let mut parser = makepad_web_dom::HtmlParser::new(doc);
                    parser.set_scripting(false);
                    parser.set_max_nodes(Some(max));
                    parser.feed(&text);
                    parser.set_eof();
                    loop {
                        match parser.step(&mut h.page.dom) {
                            makepad_web_dom::ParseStep::ExecuteScript(_) => parser.script_done(),
                            makepad_web_dom::ParseStep::Done | makepad_web_dom::ParseStep::NeedInput => break,
                        }
                    }
                } else {
                    h.documents.xml.insert(doc);
                    h.documents.xml_documents.insert(doc);
                    h.documents.types.insert(doc, if essence.is_empty() { "application/xml".into() } else { essence });
                    if crate::dom_extra_js::parse_xml(&mut h.page.dom, &mut h.documents, doc, &text, max).is_err() {
                        let freed = h.page.dom.descendants(doc).collect();
                        h.documents.prune(&freed);
                        h.detached_roots.remove(&doc);
                        h.page.dom.free_subtree(doc);
                        return Ok(JsValue::NULL);
                    }
                    // XHR document response: XML scripting support is disabled (scripts are already started).
                    let scripts: Vec<_> = h.page.dom.descendants(doc)
                        .filter(|&n| h.page.dom.element_data(n).is_some_and(|e| e.tag == "script"))
                        .collect();
                    for sn in scripts {
                        h.page.dom.set_script_flags(sn, false, true);
                    }
                }
                let val = h.wrap_node(vm, doc);
                h.xhrs.states.get_mut(&id).unwrap().response.as_mut().unwrap().cached = Some(val);
                val
            }
            _ => {
                if !matches!(r.response_type.as_str(), "" | "text") {
                    return Err(h.dom_exception(vm, "InvalidStateError", "responseText requires a text response"));
                }
                let Some(res) = res.filter(|_| r.ready >= Ready::Loading) else {
                    return Ok(vm.new_string(""));
                };
                if let Some(value) = res.cached {
                    return Ok(value);
                }
                let text = crate::charset::decode_text(&res.bytes, r.override_mime.as_deref().or(res.mime.as_deref()));
                vm.check_string_len(text.len())?;
                let value = vm.new_string(&text);
                let res = h.xhrs.states.get_mut(&id).unwrap().response.as_mut().unwrap();
                res.bytes = Vec::new();
                res.cached = Some(value);
                value
            }
        })
    })
}

pub(super) fn value(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    let ty = with_host(cx, |_, h| Ok(h.xhrs.states[&id].response_type.clone()))?;
    if matches!(ty.as_str(), "" | "text") {
        return get(cx, t, "responseText");
    }
    if ty == "document" {
        return get(cx, t, "responseXML");
    }
    let material = with_host(cx, |vm, h| {
        let r = h.xhrs.states.get_mut(&id).unwrap();
        let Some(res) = r.response.as_mut().filter(|_| r.ready == Ready::Done) else {
            return Ok(Err(JsValue::NULL));
        };
        if let Some(v) = res.cached {
            return Ok(Err(v));
        }
        let mime = r
            .override_mime
            .as_deref()
            .or(res.mime.as_deref())
            .unwrap_or("text/xml")
            .to_owned();
        if ty == "json" {
            vm.check_string_len(crate::web_apis::utf8_lossy_len(&res.bytes))?;
        }
        Ok(Ok((std::mem::take(&mut res.bytes), mime)))
    })?;
    let (bytes, mime) = match material {
        Ok(m) => m,
        Err(v) => return Ok(v),
    };
    let value = match ty.as_str() {
        "arraybuffer" => JsValue::from_obj(cx.vm.new_array_buffer(bytes)),
        "blob" => with_host(cx, |vm, h| Ok(alloc_blob(vm, h, BlobData::new(bytes, &mime))))?,
        _ => {
            let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
            let text = cx.vm.new_string(&String::from_utf8_lossy(bytes));
            let parse = with_host(cx, |_, h| Ok(h.intrinsics.unwrap().json_parse))?;
            match cx.call(JsValue::from_obj(parse), JsValue::UNDEFINED, &[text]) {
                Ok(v) => v,
                Err(JsException::Thrown(_)) => JsValue::NULL,
                Err(e) => return Err(e),
            }
        }
    };
    with_host(cx, |_, h| {
        h.xhrs.states.get_mut(&id).unwrap().response.as_mut().unwrap().cached = Some(value);
        Ok(value)
    })
}
