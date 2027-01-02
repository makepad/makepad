//! Fetch `Headers` (backed by `makepad_web_net` header/CORS/MIME primitives).
use crate::js_host::{arg, method, host_parts, with_host, HostClass, WebHost};
use makepad_compact_str::CompactStr;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_net::{
    is_forbidden_request_header, is_forbidden_response_header,
    is_no_cors_safelisted_request_header, is_valid_header_name,
    lowercase, normalize_header_value,
};

pub(crate) type HeaderList = makepad_web_net::Headers;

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
        .filter(|(k, _)| k.eq_ignore_ascii_case(key))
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

pub(crate) use makepad_web_net::is_valid_header_name as token;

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

/// One row of Fetch's sorted and combined view. Single values stay in the wire list.
struct HeaderRow {
    index: usize,
    combined: Option<String>,
}

pub(crate) struct HeaderData {
    /// Names in lowercase, as script reads them.
    list: HeaderList,
    sorted: Vec<HeaderRow>,
    pub guard: HeaderGuard,
    /// The spelling of each name in `list` that was first given with capitals.
    spellings: Vec<CompactStr>,
}

impl HeaderData {
    pub(crate) fn list(&self) -> &HeaderList { &self.list }

    pub(crate) fn pair(&mut self, vm: &mut Vm, index: usize) -> JsResult<Option<(&str, &str)>> {
        let list = &self.list;
        if self.sorted.is_empty() && !list.is_empty() {
            let mut rows = std::mem::take(&mut self.sorted);
            rows.reserve(list.len());
            for index in 0..list.len() {
                vm.tick()?;
                rows.push(HeaderRow { index, combined: None });
            }
            rows.sort_unstable_by_key(|r| (&list[r.index].0, r.index));
            rows.dedup_by(|next, first| {
                let (name, value) = &list[first.index];
                let (key, extra) = &list[next.index];
                if key != name || key == "set-cookie" { return false; }
                let combined = first.combined.get_or_insert_with(|| value.to_string());
                combined.push_str(", ");
                combined.push_str(extra);
                true
            });
            self.sorted = rows;
        }
        Ok(self.sorted.get(index).map(|row| {
            let (key, value) = &list[row.index];
            (key.as_str(), row.combined.as_deref().unwrap_or(value))
        }))
    }

    fn spell(&mut self, name: &str) {
        if !matches!(self.guard, HeaderGuard::Request | HeaderGuard::RequestNoCors) { return; }
        let known = self.list.iter().any(|(k, _)| k.eq_ignore_ascii_case(name));
        if !known {
            self.spellings.retain(|s| !s.eq_ignore_ascii_case(name));
            if name.bytes().any(|b| b.is_ascii_uppercase()) {
                self.spellings.push(name.into());
            }
        }
    }

    /// The list with its names as a request sends them.
    pub(crate) fn spelled(&self) -> HeaderList {
        self.list.iter().map(|(k, v)| {
            let name = self.spellings.iter().find(|s| s.eq_ignore_ascii_case(k)).unwrap_or(k);
            (name.clone(), v.clone())
        }).collect()
    }
}

/// What a list's texts hold outside of the list itself.
pub(crate) fn heap_bytes(list: &[(CompactStr, CompactStr)]) -> usize {
    list.iter().flat_map(|(k, v)| [k, v]).filter(|text| !text.is_inline()).map(|text| text.len()).sum()
}

/// A request's header list as it goes out: one line per name, in the first one's spelling.
/// Safelisted names stay apart, as CORS judges each value on its own.
pub(crate) fn combined_for_wire(list: HeaderList) -> HeaderList {
    let mut out = HeaderList::with_capacity(list.len());
    let mut at = std::collections::HashMap::<CompactStr, usize>::new();
    // Lines that repeat a name grow in one buffer each.
    let mut joined = std::collections::HashMap::<usize, String>::new();
    for (name, value) in list {
        let lower = lowercase(&name);
        if no_cors_name(&lower) || lower == "range" {
            out.push((name, value));
        } else if let Some(&i) = at.get(&lower) {
            let line = joined.entry(i).or_insert_with(|| out[i].1.to_string());
            line.push_str(", ");
            line.push_str(&value);
        } else {
            at.insert(lower, out.len());
            out.push((name, value));
        }
    }
    for (i, line) in joined { out[i].1 = line.into(); }
    out
}

fn normalized(vm: &mut Vm, name: &str, value: &str) -> JsResult<(CompactStr, CompactStr)> {
    if !is_valid_header_name(name) {
        return Err(vm.type_error("Invalid HTTP header"));
    }
    let Some(v) = normalize_header_value(value) else {
        return Err(vm.type_error("Invalid HTTP header"));
    };
    Ok((name.into(), v))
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
    let mut data = HeaderData { list: Vec::with_capacity(list.len()), guard, spellings: Vec::new(), sorted: Vec::new() };
    for (k, v) in list {
        if guard.allows(&k, &v) {
            data.spell(&k);
            data.list.push((lowercase(&k), v));
        }
    }
    h.host_headers.insert(id, data);
    h.alloc(vm, HostClass::Headers, id, vec![])
}

fn header_op(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let id = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::Headers))?;
    let write = matches!(op, "append" | "set");
    if a.len() < if write { 2 } else { 1 } {
        return Err(cx.vm.type_error("Missing header argument"));
    }
    let key = cx.to_string(a[0])?;
    let value = if write { cx.to_string(arg(a, 1))? } else { "".into() };
    let (name, value) = normalized(cx.vm, &key, &value)?;
    let key = lowercase(&name);
    let (vm, h) = host_parts(cx)?;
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
        data.sorted.clear();
    }
    if write {
        data.spell(&name);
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
}

pub(crate) fn install_headers(vm: &mut Vm, h: &mut WebHost) {
    let p = h.bootstrap_root_proto("Headers");
    crate::js_host::named_methods!(vm, p, header_op, "append": 2, "set": 2, "get": 1, "has": 1, "delete": 1);
    method(vm, p, "getSetCookie", 0, |cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::Headers)?;
        let values = h.host_headers[&id].list.iter()
            .filter(|(k, _)| k == "set-cookie").map(|(_, v)| vm.new_string(v)).collect();
        Ok(JsValue::from_obj(vm.new_array(values)))
    }));
}
