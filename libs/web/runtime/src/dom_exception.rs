//! Web IDL's DOMException slots and legacy numeric constants.
use crate::js_host::{accessor, own, host_parts, with_host, WebHost};
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsException, JsValue, PropFlags};

// Entries are indexed by legacy code. Obsolete constants still exist but
// their historical exception names no longer map to a code.
const LEGACY: [(&str, &str); 25] = [
    ("INDEX_SIZE_ERR", "IndexSizeError"),
    ("DOMSTRING_SIZE_ERR", ""),
    ("HIERARCHY_REQUEST_ERR", "HierarchyRequestError"),
    ("WRONG_DOCUMENT_ERR", "WrongDocumentError"),
    ("INVALID_CHARACTER_ERR", "InvalidCharacterError"),
    ("NO_DATA_ALLOWED_ERR", ""),
    ("NO_MODIFICATION_ALLOWED_ERR", "NoModificationAllowedError"),
    ("NOT_FOUND_ERR", "NotFoundError"),
    ("NOT_SUPPORTED_ERR", "NotSupportedError"),
    ("INUSE_ATTRIBUTE_ERR", "InUseAttributeError"),
    ("INVALID_STATE_ERR", "InvalidStateError"),
    ("SYNTAX_ERR", "SyntaxError"),
    ("INVALID_MODIFICATION_ERR", "InvalidModificationError"),
    ("NAMESPACE_ERR", "NamespaceError"),
    ("INVALID_ACCESS_ERR", "InvalidAccessError"),
    ("VALIDATION_ERR", ""),
    ("TYPE_MISMATCH_ERR", "TypeMismatchError"),
    ("SECURITY_ERR", "SecurityError"),
    ("NETWORK_ERR", "NetworkError"),
    ("ABORT_ERR", "AbortError"),
    ("URL_MISMATCH_ERR", "URLMismatchError"),
    ("QUOTA_EXCEEDED_ERR", "QuotaExceededError"),
    ("TIMEOUT_ERR", "TimeoutError"),
    ("INVALID_NODE_TYPE_ERR", "InvalidNodeTypeError"),
    ("DATA_CLONE_ERR", "DataCloneError"),
];

/// `QuotaExceededError` is the one derived interface (Web IDL §2.8.2).
pub(crate) fn new_quota_exceeded(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("QuotaExceededError requires new"));
    }
    let message = match a.first() {
        Some(v) if !v.is_undefined() => cx.to_string(*v)?.to_string(),
        _ => String::new(),
    };
    let options = a.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let mut limits = [JsValue::NULL; 2];
    if !options.is_nullish() {
        let Some(options) = options.as_obj() else {
            return Err(cx.vm.type_error("QuotaExceededError options must be an object"));
        };
        for (limit, key) in limits.iter_mut().zip(["quota", "requested"]) {
            let key = cx.vm.atoms.intern(key);
            let value = cx.get_v(JsValue::from_obj(options), key)?;
            if value.is_undefined() {
                continue;
            }
            let n = cx.to_number(value)?;
            if !n.is_finite() {
                return Err(cx.vm.type_error("Value is not a finite floating-point number"));
            }
            if n < 0.0 {
                return Err(cx.vm.range_error("quota and requested must not be negative"));
            }
            *limit = JsValue::number(n);
        }
    }
    let [quota, requested] = limits;
    if requested.as_number().zip(quota.as_number()).is_some_and(|(r, q)| r < q) {
        return Err(cx.vm.range_error("requested must not be less than quota"));
    }
    let fallback = with_host(cx, |vm, h| Ok(h.proto(vm, "QuotaExceededError")))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    let (vm, h) = host_parts(cx)?;
    let JsException::Thrown(value) = h.dom_exception(vm, "QuotaExceededError", &message) else {
        unreachable!()
    };
    let obj = value.as_obj().unwrap();
    vm.set_object_proto(obj, Some(proto));
    for (slot, limit) in h.quota_slots.unwrap().into_iter().zip([quota, requested]) {
        vm.define_value(obj, slot, limit, PropFlags::HIDDEN);
    }
    Ok(value)
}

fn limit(cx: &mut JsContext, this: JsValue, requested: bool) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let slot = h.quota_slots.unwrap()[usize::from(requested)];
    match this.as_obj().and_then(|o| vm.get_own(o, slot)) {
        Some((SlotValue::Data(value), _)) => Ok(value),
        _ => Err(vm.type_error("Expected a QuotaExceededError")),
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    h.quota_slots = Some([
        vm.atoms.new_private("QuotaExceededError quota".into()),
        vm.atoms.new_private("QuotaExceededError requested".into()),
    ]);
    let proto = h.bootstrap_root_proto("DOMException");
    let ctor = own(vm, proto, "constructor").as_obj().unwrap();
    for (i, (key, _)) in LEGACY.iter().enumerate() {
        let key = vm.atoms.intern(key);
        for obj in [proto, ctor] {
            vm.define_value(
                obj,
                key,
                JsValue::from_i32(i as i32 + 1),
                PropFlags(PropFlags::ENUMERABLE),
            );
        }
    }
    accessor(vm, proto, "name", Some(|cx, t, _| get(cx, t, "name")), None);
    accessor(
        vm,
        proto,
        "message",
        Some(|cx, t, _| get(cx, t, "message")),
        None,
    );
    accessor(vm, proto, "code", Some(|cx, t, _| get(cx, t, "code")), None);
    let quota = h.bootstrap_root_proto("QuotaExceededError");
    accessor(vm, quota, "quota", Some(|cx, t, _| limit(cx, t, false)), None);
    accessor(vm, quota, "requested", Some(|cx, t, _| limit(cx, t, true)), None);
}

fn get(cx: &mut JsContext, this: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let slots = h.intrinsics.unwrap();
    let slot = if key == "message" {
        slots.exception_message
    } else {
        slots.exception_name
    };
    let Some((SlotValue::Data(value), _)) = this.as_obj().and_then(|o| vm.get_own(o, slot))
    else {
        return Err(vm.type_error("Expected a DOMException"));
    };
    if key != "code" {
        return Ok(value);
    }
    let name = vm.str_of(value.as_str_id().unwrap());
    let code = LEGACY
        .iter()
        .position(|(_, n)| !n.is_empty() && *n == name)
        .map_or(0, |i| i + 1);
    Ok(JsValue::from_i32(code as i32))
}

impl WebHost {
    pub fn dom_exception(&self, vm: &mut Vm, name: &str, message: &str) -> JsException {
        self.dom_exception_in_realm(vm, vm.current_realm(), name, message)
    }

    pub fn dom_exception_in_realm(&self, vm: &mut Vm, rid: makepad_js::RealmId, name: &str, message: &str) -> JsException {
        let quota = name == "QuotaExceededError";
        let proto = self.proto_for_realm(rid, if quota { "QuotaExceededError" } else { "DOMException" });
        let obj = vm.new_error_with_proto(proto, name, message);
        let slots = self.intrinsics.unwrap();
        let message = own(vm, obj, "message");
        vm.delete_own(obj, Atom::MESSAGE);
        let name = vm.new_string(name);
        vm.define_value(obj, slots.exception_name, name, PropFlags::NONE);
        vm.define_value(obj, slots.exception_message, message, PropFlags::NONE);
        if quota {
            for slot in self.quota_slots.unwrap() {
                vm.define_value(obj, slot, JsValue::NULL, PropFlags::HIDDEN);
            }
        }
        JsException::Thrown(JsValue::from_obj(obj))
    }
}
