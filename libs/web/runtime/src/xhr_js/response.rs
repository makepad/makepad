//! XHR exposes the fetch layer's filtered header list and converts the received
//! body lazily. Identity-bearing response objects are cached on the wrapper.
use super::{receiver, Ready};
use crate::blob_js::{alloc_blob, BlobData};
use crate::charset::{decode_text_with_fallback, from_label, meta_prescan, Charset};
use crate::js_host::{arg, internal, host_parts, with_host};
use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsException, JsValue};
use makepad_web_net::{Headers, MimeType, Url};
use std::collections::BTreeMap;

pub(super) struct Response {
    pub(super) bytes: Vec<u8>,
    headers: BTreeMap<String, String>,
    /// The response MIME type, before any override.
    mime: MimeType,
    url: String,
    status: u16,
    /// The reason phrase that came with the response, when one did.
    reason: Option<String>,
    /// `responseText`, apart from `cached`: with the default `responseType`
    /// both it and `responseXML` are readable.
    pub text: Option<JsValue>,
    /// The object `response` or `responseXML` returns.
    pub cached: Option<JsValue>,
}

impl Response {
    pub fn new(bytes: Vec<u8>, headers: Headers, url: Url, status: u16, reason: Option<String>) -> Self {
        let mime = MimeType::extract_from_headers(&headers)
            .or_else(|| MimeType::parse("text/xml"))
            .expect("valid MIME type");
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
            reason,
            text: None,
            cached: None,
        }
    }
}

pub(super) fn set_header(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    if a.len() < 2 {
        return Err(cx.vm.type_error("setRequestHeader requires a name and a value"));
    }
    let name = cx.to_string(a[0])?.to_string();
    let value = cx.to_string(a[1])?;
    if name.chars().chain(value.chars()).any(|c| u32::from(c) > 255) {
        return Err(cx.vm.type_error("HTTP headers require ByteString values"));
    }
    let value = value.trim_matches([' ', '\t', '\r', '\n']);
    let (vm, h) = host_parts(cx)?;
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
        // Repeats combine under the first spelling of the name.
        if let Some((_, existing)) = r.headers.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(&name)) {
            existing.push_str(", ");
            existing.push_str(value);
        } else {
            r.headers.push((name, value.into()));
        }
    }
    Ok(JsValue::UNDEFINED)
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
    let (vm, h) = host_parts(cx)?;
    Ok(h.xhrs.states[&id]
        .response
        .as_ref()
        .and_then(|r| r.headers.get(&name))
        .map_or(JsValue::NULL, |v| vm.new_string(v)))
}

pub(super) fn all_headers(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    let (vm, h) = host_parts(cx)?;
    let mut out = String::new();
    if let Some(r) = &h.xhrs.states[&id].response {
        // XHR §4.7.5 sorts by the uppercased names, so `_` follows the letters.
        let mut fields: Vec<_> = r.headers.iter().collect();
        fields.sort_by(|a, b| a.0.bytes().map(|c| c.to_ascii_uppercase()).cmp(b.0.bytes().map(|c| c.to_ascii_uppercase())));
        for (name, value) in fields {
            out.push_str(name);
            out.push_str(": ");
            out.push_str(value);
            out.push_str("\r\n");
        }
    }
    vm.check_string_len(out.len())?;
    Ok(vm.new_string(&out))
}

pub(super) fn override_mime(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    if a.is_empty() {
        return Err(cx.vm.type_error("overrideMimeType requires a MIME type"));
    }
    let mime = cx.to_string(arg(a, 0))?;
    let (vm, h) = host_parts(cx)?;
    let r = h.xhrs.states.get_mut(&id).unwrap();
    if r.ready >= Ready::Loading {
        return Err(h.dom_exception(vm, "InvalidStateError", "Response body is already loading"));
    }
    r.override_mime = MimeType::parse(&mime).or_else(|| MimeType::parse("application/octet-stream"));
    Ok(JsValue::UNDEFINED)
}

/// XHR "final encoding": the override's charset label when it has one, else the
/// response's. An unknown label names no encoding.
fn final_charset(response: &MimeType, over: Option<&MimeType>) -> Option<Charset> {
    over.and_then(|m| m.parameter("charset"))
        .or_else(|| response.parameter("charset"))
        .and_then(from_label)
}

/// The encoding an XML declaration names. A declaration readable as ASCII
/// cannot be in a UTF-16 encoding.
fn xml_encoding(bytes: &[u8]) -> Option<Charset> {
    let rest = bytes.strip_prefix(b"<?xml")?;
    let end = rest.windows(2).position(|w| w == b"?>")?;
    let declaration = std::str::from_utf8(&rest[..end]).ok()?;
    let value = declaration.split_once("encoding")?.1.trim_start().strip_prefix('=')?.trim_start();
    let quote = value.chars().next().filter(|&c| c == '"' || c == '\'')?;
    let label = value[1..].split(quote).next()?;
    from_label(label).filter(|c| !matches!(c, Charset::Utf16Le | Charset::Utf16Be))
}

/// The body as text: a byte order mark wins over `charset`, then UTF-8.
fn decode(bytes: &[u8], charset: Option<Charset>) -> String {
    decode_text_with_fallback(bytes, None, charset.map(Charset::name))
}

// For a response that came without a reason phrase of its own.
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
    if key == "responseXML" { crate::dom_bindings::maybe_reap_dom(cx, 1)?; }
    let (vm, h) = host_parts(cx)?;
    let r = &h.xhrs.states[&id];
    let res = r.response.as_ref();
    Ok(match key {
        "readyState" => JsValue::from_i32(r.ready as i32),
        "status" => JsValue::from_i32(i32::from(res.map_or(0, |res| res.status))),
        "statusText" => vm.new_string(res.map_or("", |res| res.reason.as_deref().unwrap_or_else(|| status_text(res.status)))),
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
            let mime = r.override_mime.as_ref().unwrap_or(&res.mime);
            let (is_html, is_xml) = (mime.is_html(), mime.is_xml());
            if !is_xml && !(is_html && r.response_type == "document") {
                return Ok(JsValue::NULL);
            }
            let essence = mime.essence();
            let charset = final_charset(&res.mime, r.override_mime.as_ref()).or_else(|| {
                if is_html {
                    meta_prescan(&res.bytes)
                } else {
                    xml_encoding(&res.bytes)
                }
            });
            let text = decode(&res.bytes, charset);
            let url = Url::parse(&res.url).ok();
            let modified = res.headers.get("last-modified").and_then(|v| crate::documents::last_modified(v));
            let max = h.config.max_dom_nodes;
            if h.page.dom.node_count() >= max { return Ok(JsValue::NULL); }
            let doc = h.page.dom.create_document();
            h.detached_roots.insert(doc);
            if let Some(u) = url { h.documents.urls.insert(doc, u); }
            if let Some(at) = modified { h.documents.last_modified.insert(doc, at); }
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
                h.documents.types.insert(doc, essence);
                if crate::dom_extra_js::parse_xml(&mut h.page.dom, &mut h.documents, &mut h.attrs, doc, &text, max).is_err() {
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
            if let Some(value) = res.text {
                return Ok(value);
            }
            let mime = r.override_mime.as_ref().unwrap_or(&res.mime);
            let mut charset = final_charset(&res.mime, r.override_mime.as_ref());
            let default_type = r.response_type.is_empty();
            if charset.is_none() && default_type && mime.is_xml() {
                charset = xml_encoding(&res.bytes);
            }
            // `responseXML` may still parse the body.
            let keep = r.ready == Ready::Loading || default_type && mime.is_xml();
            let mut bytes = res.bytes.as_slice();
            // Do not turn a split UTF-8 scalar into a replacement character
            // while the following bytes may still arrive.
            if r.ready == Ready::Loading && matches!(charset, None | Some(Charset::Utf8)) {
                let start = bytes.len().saturating_sub(3);
                if let Some(i) = bytes[start..].iter().rposition(|b| b & 0xc0 != 0x80) {
                    let tail = &bytes[start + i..];
                    if std::str::from_utf8(tail).is_err_and(|e| e.error_len().is_none()) {
                        bytes = &bytes[..start + i];
                    }
                }
            }
            let text = decode(bytes, charset);
            vm.check_string_len(text.len())?;
            let value = vm.new_string(&text);
            let res = h.xhrs.states.get_mut(&id).unwrap().response.as_mut().unwrap();
            if !keep {
                res.bytes = Vec::new();
            }
            res.text = Some(value);
            value
        }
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
        let mime = r.override_mime.as_ref().unwrap_or(&res.mime).serialize();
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
        "blob" => with_host(cx, |vm, h| {
            // Set the serialized type as it is: only the `Blob` constructor lowercases it whole.
            let mut data = BlobData::new(bytes, "");
            data.mime = mime;
            Ok(alloc_blob(vm, h, data))
        })?,
        _ => {
            let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
            let text = cx.vm.new_string(&String::from_utf8_lossy(bytes));
            let parse = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).json_parse))?;
            match cx.call(JsValue::from_obj(parse), JsValue::UNDEFINED, &[text]) {
                Ok(v) => v,
                Err(JsException::Thrown(_)) => JsValue::NULL,
                Err(e) => return Err(e),
            }
        }
    };
    let (_, h) = host_parts(cx)?;
    h.xhrs.states.get_mut(&id).unwrap().response.as_mut().unwrap().cached = Some(value);
    Ok(value)
}
