#![forbid(unsafe_code)]
//! Filter Effects 1, SVGFEBlendElement.mode. The live enumeration keeps its owner alive.
use super::{element_proto_name, set_attr_val};
use crate::js_host::{accessor, arg, internal, own, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{HostClassId, JsContext, JsValue, PropFlags};

const ENUMERATION: &str = "SVGAnimatedEnumeration";
const MODES: [&str; 16] = ["normal", "multiply", "screen", "darken", "lighten", "overlay", "color-dodge",
    "color-burn", "hard-light", "soft-light", "difference", "exclusion", "hue", "saturation", "color", "luminosity"];

pub(super) fn install(vm: &mut Vm, h: &WebHost) {
    WebHost::register_dynamic_class(vm, ENUMERATION);
    let blend = h.protos["SVGFEBlendElement"];
    let ctor = own(vm, blend, "constructor").as_obj().unwrap();
    for (index, keyword) in std::iter::once("unknown").chain(MODES).enumerate() {
        let suffix = keyword.replace('-', "_").to_ascii_uppercase();
        let key = vm.atoms.intern(&format!("SVG_FEBLEND_MODE_{suffix}"));
        for obj in [blend, ctor] {
            vm.define_value(obj, key, JsValue::number(index as f64), PropFlags(PropFlags::ENUMERABLE));
        }
    }
    accessor(vm, blend, "mode", Some(mode), None);
    let enumeration = h.protos[ENUMERATION];
    accessor(vm, enumeration, "baseVal", Some(read), Some(write));
    accessor(vm, enumeration, "animVal", Some(read), None);
}

fn mode(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let node = h.node(vm, t, HostClass::Node)?;
        if !h.page.dom.element_data(node).is_some_and(|e| element_proto_name(h, node, e) == "SVGFEBlendElement") {
            return Err(vm.type_error("Expected SVGFEBlendElement"));
        }
        let cached = internal(vm, t, 0);
        if cached.is_object() { return Ok(cached); }
        let class = vm.host_classes.iter().position(|c| c.name == ENUMERATION).expect("registered SVG enumeration");
        let value = JsValue::from_obj(vm.alloc_host_object(Some(h.protos[ENUMERATION]), HostClassId(class as u32), 0, vec![t]));
        // Both directions are traced by the VM, including while only the enumeration is reachable.
        if let Some(internal) = vm.host_internal_mut(t.as_obj().unwrap()) {
            internal.push(value);
        }
        Ok(value)
    })
}

fn owner(vm: &mut Vm, t: JsValue) -> JsResult<JsValue> {
    if let Some(obj) = t.as_obj() {
        if vm.host_data(obj).is_some_and(|(class, _)| vm.host_classes[class.0 as usize].name == ENUMERATION) {
            return Ok(vm.host_internal(obj).unwrap()[0]);
        }
    }
    Err(vm.type_error("Expected SVGAnimatedEnumeration"))
}

fn read(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let element = owner(cx.vm, t)?;
    with_host(cx, |vm, h| {
        let node = h.node(vm, element, HostClass::Node)?;
        let keyword = h.page.dom.get_attr(node, "mode");
        let value = MODES.iter().position(|&s| Some(s) == keyword).unwrap_or(0) + 1;
        Ok(JsValue::number(value as f64))
    })
}

fn write(cx: &mut JsContext, t: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let element = owner(cx.vm, t)?;
    // ToUint32 and truncation to 16 bits implement WebIDL unsigned short, including non-finite inputs.
    let index = cx.to_int32(arg(args, 0))? as u16;
    let Some(keyword) = index.checked_sub(1).and_then(|i| MODES.get(usize::from(i))) else {
        return Err(cx.vm.type_error("Invalid SVG blend mode"));
    };
    let value = cx.vm.new_string(keyword);
    set_attr_val(cx, element, "mode", value)
}
