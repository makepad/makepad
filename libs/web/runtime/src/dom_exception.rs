//! Web IDL's DOMException slots and legacy numeric constants.
use crate::js_host::{accessor, own, with_host, WebHost};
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

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let proto = h.protos["DOMException"];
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
}

fn get(cx: &mut JsContext, this: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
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
            .position(|(_, n)| !n.is_empty() && *n == name.as_ref())
            .map_or(0, |i| i + 1);
        Ok(JsValue::from_i32(code as i32))
    })
}

impl WebHost {
    pub fn dom_exception(&self, vm: &mut Vm, name: &str, message: &str) -> JsException {
        let obj = vm.new_error_with_proto(self.protos["DOMException"], name, message);
        let slots = self.intrinsics.unwrap();
        let message = own(vm, obj, "message");
        vm.delete_own(obj, Atom::MESSAGE);
        let name = vm.new_string(name);
        vm.define_value(obj, slots.exception_name, name, PropFlags::NONE);
        vm.define_value(obj, slots.exception_message, message, PropFlags::NONE);
        JsException::Thrown(JsValue::from_obj(obj))
    }
}
