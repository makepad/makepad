//! Fetch `Headers` (backed by `makepad_web_net` header/CORS/MIME primitives)
//! and `fetchLater()` / `FetchLaterResult`.
use crate::fetch_js::{option, request_parts, RequestParts};
use crate::js_host::{accessor, arg, method, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsException, JsValue, NativeCallback, PropFlags};
use makepad_web_net::{
    is_forbidden_request_header, is_forbidden_response_header,
    is_no_cors_safelisted_request_header, is_potentially_trustworthy, is_valid_header_name,
    normalize_header_value,
};

pub(crate) type HeaderList = Vec<(String, String)>;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum HeaderGuard {
    None,
    Request,
    RequestNoCors,
    Response,
    Immutable,
}

fn no_cors_name(key: &str) -> bool {
    matches!(
        key,
        "accept" | "accept-language" | "content-language" | "content-type"
    )
}

pub(crate) fn no_cors_value(key: &str, value: &str) -> bool {
    value.chars().count() <= 128 && is_no_cors_safelisted_request_header(key, value)
}

pub(crate) fn allowed_no_cors_append(list: &HeaderList, key: &str, value: &str) -> bool {
    let mut existing = list
        .iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .peekable();
    if existing.peek().is_none() {
        return no_cors_value(key, value);
    }
    let combined = existing
        .chain(std::iter::once(value))
        .collect::<Vec<_>>()
        .join(", ");
    no_cors_value(key, &combined)
}

pub(crate) fn token(s: &str) -> bool {
    is_valid_header_name(s)
}

pub(crate) fn forbidden_request_header(name: &str, value: &str) -> bool {
    is_forbidden_request_header(name, value) || name.eq_ignore_ascii_case("permissions-policy")
}

impl HeaderGuard {
    pub(crate) fn allows(self, key: &str, value: &str) -> bool {
        match self {
            Self::Request => !forbidden_request_header(key, value),
            Self::RequestNoCors => no_cors_value(key, value),
            Self::Response => !is_forbidden_response_header(key),
            _ => true,
        }
    }
}

pub(crate) struct HeaderData {
    pub list: HeaderList,
    pub guard: HeaderGuard,
}

fn normalized(vm: &mut Vm, name: &str, value: &str) -> JsResult<(String, String)> {
    if !is_valid_header_name(name) {
        return Err(vm.type_error("Invalid HTTP header"));
    }
    let Some(v) = normalize_header_value(value) else {
        return Err(vm.type_error("Invalid HTTP header"));
    };
    Ok((name.to_ascii_lowercase(), v))
}

pub(crate) fn header_init(cx: &mut JsContext, v: JsValue) -> JsResult<HeaderList> {
    if v.is_undefined() {
        return Ok(vec![]);
    }
    crate::web_apis::init_pairs_checked(cx, v, true)?
        .into_iter()
        .map(|(k, v)| normalized(cx.vm, &k, &v))
        .collect()
}

pub(crate) fn headers_obj(
    vm: &mut Vm,
    h: &mut WebHost,
    list: HeaderList,
    guard: HeaderGuard,
) -> JsValue {
    let id = h.fresh_id();
    let list = list
        .into_iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .filter(|(k, v)| guard.allows(k, v))
        .collect();
    h.host_headers.insert(id, HeaderData { list, guard });
    h.alloc(vm, HostClass::Headers, id, vec![])
}

fn header_op(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let write = matches!(op, "append" | "set");
    if a.len() < if write { 2 } else { 1 } {
        return Err(cx.vm.type_error("Missing header argument"));
    }
    let key = cx.to_string(a[0])?;
    let value = if write { cx.to_string(arg(a, 1))? } else { "".into() };
    let (key, value) = normalized(cx.vm, &key, &value)?;
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::Headers)?;
        let data = h.host_headers.get_mut(&id).unwrap();
        if write || op == "delete" {
            if data.guard == HeaderGuard::Immutable {
                return Err(vm.type_error("Headers are immutable"));
            }
            let allowed = match (data.guard, op) {
                (HeaderGuard::RequestNoCors, "delete") => no_cors_name(&key) || key == "range",
                (HeaderGuard::RequestNoCors, "append") => {
                    allowed_no_cors_append(&data.list, &key, &value)
                }
                _ => data.guard.allows(&key, &value),
            };
            if !allowed {
                return Ok(JsValue::UNDEFINED);
            }
        }
        let list = &mut data.list;
        match op {
            "has" => return Ok(JsValue::from_bool(list.iter().any(|(k, _)| k == &key))),
            "get" => {
                let vals: Vec<_> = list
                    .iter()
                    .filter(|(k, _)| k == &key)
                    .map(|(_, v)| v.as_str())
                    .collect();
                return Ok(if vals.is_empty() {
                    JsValue::NULL
                } else {
                    vm.new_string(&vals.join(", "))
                });
            }
            "delete" => list.retain(|(k, _)| k != &key),
            "set" => {
                list.retain(|(k, _)| k != &key);
                list.push((key, value));
            }
            _ => list.push((key, value)),
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn install_headers(vm: &mut Vm, h: &mut WebHost) {
    let p = h.protos["Headers"];
    for (k, n, cb) in [
        ("append", 2u16, (|cx, t, a| header_op(cx, t, a, "append")) as NativeCallback),
        ("set", 2, |cx, t, a| header_op(cx, t, a, "set")),
        ("get", 1, |cx, t, a| header_op(cx, t, a, "get")),
        ("has", 1, |cx, t, a| header_op(cx, t, a, "has")),
        ("delete", 1, |cx, t, a| header_op(cx, t, a, "delete")),
    ] {
        let f = vm.new_native_fn(k, n, cb, false);
        let atom = vm.atoms.intern(k);
        vm.define_value(p, atom, JsValue::from_obj(f), PropFlags::DEFAULT);
    }
    let gsc = vm.new_native_fn(
        "getSetCookie",
        0,
        |cx, t, _| {
            with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, t, HostClass::Headers)?;
                let values = h.host_headers[&id]
                    .list
                    .iter()
                    .filter(|(k, _)| k == "set-cookie")
                    .map(|(_, v)| vm.new_string(v))
                    .collect();
                Ok(JsValue::from_obj(vm.new_array(values)))
            })
        },
        false,
    );
    let gsc_atom = vm.atoms.intern("getSetCookie");
    vm.define_value(p, gsc_atom, JsValue::from_obj(gsc), PropFlags::DEFAULT);

    // Fetch `fetchLater()` and `FetchLaterResult` (WHATWG Fetch §5.7, [SecureContext]).
    if is_potentially_trustworthy(&h.page.url) {
        method(vm, vm.global, "fetchLater", 1, fetch_later);
        let flr = h.protos["FetchLaterResult"];
        accessor(
            vm,
            flr,
            "activated",
            Some(|cx, t, _| {
                with_host(cx, |vm, h| {
                    let _ = h.receiver_id(vm, t, HostClass::FetchLaterResult)?;
                    Ok(JsValue::FALSE)
                })
            }),
            None,
        );
    } else {
        let k = vm.atoms.intern("FetchLaterResult");
        vm.delete_own(vm.global, k);
    }
}

fn fetch_later(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() {
        return Err(cx.vm.type_error("fetchLater requires an input"));
    }
    let init = arg(a, 1);
    let activate_after = option(cx, init, "activateAfter")?;
    if !activate_after.is_undefined() {
        let ms = cx.to_number(activate_after)?;
        if ms < 0.0 || ms.is_nan() {
            return Err(cx.vm.range_error("activateAfter must be non-negative"));
        }
    }
    let RequestParts {
        url,
        signal,
        has_dangling_markup,
        stream,
        ..
    } = request_parts(cx, a[0], init, false)?;
    if has_dangling_markup {
        return Err(cx.vm.type_error("Blocked dangling markup request URL"));
    }
    if stream.is_some() {
        return Err(cx.vm.type_error("fetchLater does not support ReadableStream bodies"));
    }
    if !matches!(url.scheme(), "http" | "https") || !is_potentially_trustworthy(&url) {
        return Err(cx.vm.type_error("fetchLater requires a potentially trustworthy HTTP(S) URL"));
    }
    with_host(cx, |vm, h| {
        if let Some(s) = h.try_id(vm, signal, HostClass::AbortSignal) {
            if let Some(reason) = h.host_aborts[&s].reason {
                return Err(JsException::Thrown(reason));
            }
        }
        let id = h.fresh_id();
        Ok(h.alloc(vm, HostClass::FetchLaterResult, id, vec![]))
    })
}
