#![forbid(unsafe_code)]
//! Filter Effects 1 element interfaces (`SVGFilterElement`, `SVGFE*Element`) and the SVG 2
//! animated-value wrappers their attributes return (`SVGAnimatedString`, `SVGAnimatedLength`, ...).
//!
//! An animated wrapper is a host object over `[element, content attribute, a, b, cached base,
//! cached anim]`: it holds no value of its own, so every read and write goes to the content
//! attribute, and `animVal` equals `baseVal` (nothing animates them). A list value keeps more
//! slots: the attribute text its items stand for, its handler and the items. A wrapper is
//! `[SameObject]`: the element's host slots remember it by attribute key. The element and its
//! wrappers keep each other alive through those slots, which the VM traces.
use super::{element_proto_name, implements, set_attr_val};
use crate::js_host::{accessor, arg, method, own, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, illegal};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId, PropFlags};

// SVGNumberList and SVGTransformList expose the same list operations.
macro_rules! list_members {
    ($vm:expr, $list:expr, $handler:path) => {{
        for name in ["length", "numberOfItems"] {
            accessor($vm, $list, name, Some(|cx, t, _| $handler(cx, t, &[], "length")), None);
        }
        crate::js_host::named_methods!($vm, $list, $handler,
            "clear": 0, "initialize": 1, "getItem": 1, "insertItemBefore": 2,
            "replaceItem": 2, "removeItem": 1, "appendItem": 1,
        );
    }};
}

#[path = "svg_transform_js.rs"]
mod svg_transform_js;

const STR: &str = "SVGAnimatedString";
const ENUM: &str = "SVGAnimatedEnumeration";
const NUM: &str = "SVGAnimatedNumber";
const INT: &str = "SVGAnimatedInteger";
const BOOL: &str = "SVGAnimatedBoolean";
const LEN: &str = "SVGAnimatedLength";
const NUM_LIST: &str = "SVGAnimatedNumberList";
const ASPECT: &str = "SVGAnimatedPreserveAspectRatio";
const TRANSFORMS: &str = "SVGAnimatedTransformList";
const NUMBERS: &str = "SVGNumberList";

use makepad_web_dom::XLINK_NAMESPACE as XLINK;
/// `a` of a string attribute that is the link of an SVG `<a>`, `<image>`-style `href`.
const LINK: usize = 1;
/// `a` of a number attribute that is one part of a number-optional-number pair.
const WHOLE: usize = 0;
const FIRST: usize = 1;
const SECOND: usize = 2;

const BLEND: &[&str] = &["normal", "multiply", "screen", "darken", "lighten", "overlay", "color-dodge",
    "color-burn", "hard-light", "soft-light", "difference", "exclusion", "hue", "saturation", "color", "luminosity"];
const COLOR_MATRIX: &[&str] = &["matrix", "saturate", "hueRotate", "luminanceToAlpha"];
const TRANSFER: &[&str] = &["identity", "table", "discrete", "linear", "gamma"];
const COMPOSITE: &[&str] = &["over", "in", "out", "atop", "xor", "arithmetic"];
const EDGE: &[&str] = &["duplicate", "wrap", "none"];
const CHANNEL: &[&str] = &["R", "G", "B", "A"];
const MORPHOLOGY: &[&str] = &["erode", "dilate"];
const TURBULENCE: &[&str] = &["fractalNoise", "turbulence"];
const STITCH: &[&str] = &["stitch", "noStitch"];
const UNITS: &[&str] = &["userSpaceOnUse", "objectBoundingBox"];
/// Enumerated attribute keyword lists, by the `a` of an enumeration wrapper.
const ENUMS: &[&[&str]] = &[BLEND, COLOR_MATRIX, TRANSFER, COMPOSITE, EDGE, CHANNEL, MORPHOLOGY, TURBULENCE, STITCH, UNITS];
const E_BLEND: usize = 0;
const E_COLOR_MATRIX: usize = 1;
const E_TRANSFER: usize = 2;
const E_COMPOSITE: usize = 3;
const E_EDGE: usize = 4;
const E_CHANNEL: usize = 5;
const E_MORPHOLOGY: usize = 6;
const E_TURBULENCE: usize = 7;
const E_STITCH: usize = 8;
const E_UNITS: usize = 9;

/// The accessors of `interface` that return an animated wrapper: name, wrapper class, content
/// attribute, and the wrapper's `a` and `b` (see each class's reader).
macro_rules! attributes {
    ($vm:expr, $h:expr, $interface:literal: $($name:literal $class:ident $content:literal $a:expr, $b:expr;)*) => {{
        let proto = $h.bootstrap_root_proto($interface);
        $( accessor($vm, proto, $name,
            Some(|cx, t, _| animated(cx, t, $interface, $class, $content, $a, $b)), None); )*
    }};
}

/// The `SVGFilterPrimitiveStandardAttributes` members of each including interface.
macro_rules! primitive_attributes {
    ($vm:expr, $h:expr, $($interface:literal),*) => {
        $( attributes!($vm, $h, $interface:
            "x" LEN "x" 0, 0; "y" LEN "y" 0, 0; "width" LEN "width" 0, 0; "height" LEN "height" 0, 0;
            "result" STR "result" 0, 0;); )*
    };
}

/// `in1`, the first input.
macro_rules! inputs {
    ($vm:expr, $h:expr, $($interface:literal),*) => {
        $( attributes!($vm, $h, $interface: "in1" STR "in" 0, 0;); )*
    };
}

fn constants(vm: &mut Vm, h: &WebHost, interface: &str, prefix: &str, keywords: &[&str]) {
    let proto = h.bootstrap_root_proto(interface);
    let ctor = own(vm, proto, "constructor").as_obj().expect("interface object");
    for (index, keyword) in std::iter::once("unknown").chain(keywords.iter().copied()).enumerate() {
        constant(vm, &[proto, ctor], &format!("{prefix}{}", keyword.replace('-', "_").to_ascii_uppercase()), index);
    }
}

fn constant(vm: &mut Vm, targets: &[ObjId], name: &str, value: usize) {
    let key = vm.atoms.intern(name);
    for &obj in targets {
        vm.define_value(obj, key, JsValue::number(value as f64), PropFlags(PropFlags::ENUMERABLE));
    }
}

/// The element interfaces, on the window's prototypes. Their wrapper classes are
/// [`install_animated`]'s.
pub(super) fn install(vm: &mut Vm, h: &WebHost) {
    macro_rules! lengths {
        ($($interface:literal: $($name:literal)*;)*) => { $( attributes!(vm, h, $interface: $( $name LEN $name 0, 0; )*); )* };
    }
    lengths!("SVGSVGElement": "x" "y" "width" "height"; "SVGUseElement": "x" "y" "width" "height";
        "SVGImageElement": "x" "y" "width" "height"; "SVGForeignObjectElement": "x" "y" "width" "height";
        "SVGRectElement": "x" "y" "width" "height" "rx" "ry"; "SVGCircleElement": "cx" "cy" "r";
        "SVGEllipseElement": "cx" "cy" "rx" "ry"; "SVGLineElement": "x1" "y1" "x2" "y2";);
    attributes!(vm, h, "SVGGraphicsElement": "transform" TRANSFORMS "transform" 0, 0;);
    svg_transform_js::install_factories(vm, h);
    attributes!(vm, h, "SVGClipPathElement":
        "clipPathUnits" ENUM "clipPathUnits" E_UNITS, 1; "transform" TRANSFORMS "transform" 0, 0;);
    attributes!(vm, h, "SVGMaskElement":
        "maskUnits" ENUM "maskUnits" E_UNITS, 2; "maskContentUnits" ENUM "maskContentUnits" E_UNITS, 1;
        "x" LEN "x" 0, 0; "y" LEN "y" 0, 0; "width" LEN "width" 0, 0; "height" LEN "height" 0, 0;);
    constants(vm, h, "SVGFEBlendElement", "SVG_FEBLEND_MODE_", BLEND);
    constants(vm, h, "SVGFEColorMatrixElement", "SVG_FECOLORMATRIX_TYPE_", COLOR_MATRIX);
    constants(vm, h, "SVGComponentTransferFunctionElement", "SVG_FECOMPONENTTRANSFER_TYPE_", TRANSFER);
    constants(vm, h, "SVGFECompositeElement", "SVG_FECOMPOSITE_OPERATOR_", COMPOSITE);
    constants(vm, h, "SVGFEConvolveMatrixElement", "SVG_EDGEMODE_", EDGE);
    constants(vm, h, "SVGFEGaussianBlurElement", "SVG_EDGEMODE_", EDGE);
    constants(vm, h, "SVGFEDisplacementMapElement", "SVG_CHANNEL_", CHANNEL);
    constants(vm, h, "SVGFEMorphologyElement", "SVG_MORPHOLOGY_OPERATOR_", MORPHOLOGY);
    constants(vm, h, "SVGFETurbulenceElement", "SVG_TURBULENCE_TYPE_", TURBULENCE);
    constants(vm, h, "SVGFETurbulenceElement", "SVG_STITCHTYPE_", STITCH);

    primitive_attributes!(vm, h, "SVGFEBlendElement", "SVGFEColorMatrixElement", "SVGFEComponentTransferElement",
        "SVGFECompositeElement", "SVGFEConvolveMatrixElement", "SVGFEDiffuseLightingElement",
        "SVGFEDisplacementMapElement", "SVGFEDropShadowElement", "SVGFEFloodElement", "SVGFEGaussianBlurElement",
        "SVGFEImageElement", "SVGFEMergeElement", "SVGFEMorphologyElement", "SVGFEOffsetElement",
        "SVGFESpecularLightingElement", "SVGFETileElement", "SVGFETurbulenceElement");
    inputs!(vm, h, "SVGFEBlendElement", "SVGFEColorMatrixElement", "SVGFEComponentTransferElement",
        "SVGFECompositeElement", "SVGFEConvolveMatrixElement", "SVGFEDiffuseLightingElement",
        "SVGFEDisplacementMapElement", "SVGFEDropShadowElement", "SVGFEGaussianBlurElement",
        "SVGFEMergeNodeElement", "SVGFEMorphologyElement", "SVGFEOffsetElement", "SVGFESpecularLightingElement",
        "SVGFETileElement");

    attributes!(vm, h, "SVGFilterElement":
        "filterUnits" ENUM "filterUnits" E_UNITS, 2; "primitiveUnits" ENUM "primitiveUnits" E_UNITS, 1;
        "x" LEN "x" 0, 0; "y" LEN "y" 0, 0; "width" LEN "width" 0, 0; "height" LEN "height" 0, 0;
        "href" STR "href" LINK, 0;);
    attributes!(vm, h, "SVGFEBlendElement":
        "in2" STR "in2" 0, 0; "mode" ENUM "mode" E_BLEND, 1;);
    attributes!(vm, h, "SVGFEColorMatrixElement":
        "type" ENUM "type" E_COLOR_MATRIX, 1; "values" NUM_LIST "values" 0, 0;);
    attributes!(vm, h, "SVGComponentTransferFunctionElement":
        "type" ENUM "type" E_TRANSFER, 1; "tableValues" NUM_LIST "tableValues" 0, 0;
        "slope" NUM "slope" WHOLE, 1; "intercept" NUM "intercept" WHOLE, 0; "amplitude" NUM "amplitude" WHOLE, 1;
        "exponent" NUM "exponent" WHOLE, 1; "offset" NUM "offset" WHOLE, 0;);
    attributes!(vm, h, "SVGFECompositeElement":
        "in2" STR "in2" 0, 0; "operator" ENUM "operator" E_COMPOSITE, 1;
        "k1" NUM "k1" WHOLE, 0; "k2" NUM "k2" WHOLE, 0; "k3" NUM "k3" WHOLE, 0; "k4" NUM "k4" WHOLE, 0;);
    attributes!(vm, h, "SVGFEConvolveMatrixElement":
        "orderX" INT "order" FIRST, 3; "orderY" INT "order" SECOND, 3; "kernelMatrix" NUM_LIST "kernelMatrix" 0, 0;
        "divisor" NUM "divisor" WHOLE, 1; "bias" NUM "bias" WHOLE, 0;
        "targetX" INT "targetX" WHOLE, 0; "targetY" INT "targetY" WHOLE, 0;
        "edgeMode" ENUM "edgeMode" E_EDGE, 1;
        "kernelUnitLengthX" NUM "kernelUnitLength" FIRST, 0; "kernelUnitLengthY" NUM "kernelUnitLength" SECOND, 0;
        "preserveAlpha" BOOL "preserveAlpha" 0, 0;);
    attributes!(vm, h, "SVGFEDiffuseLightingElement":
        "surfaceScale" NUM "surfaceScale" WHOLE, 1; "diffuseConstant" NUM "diffuseConstant" WHOLE, 1;
        "kernelUnitLengthX" NUM "kernelUnitLength" FIRST, 0; "kernelUnitLengthY" NUM "kernelUnitLength" SECOND, 0;);
    attributes!(vm, h, "SVGFESpecularLightingElement":
        "surfaceScale" NUM "surfaceScale" WHOLE, 1; "specularConstant" NUM "specularConstant" WHOLE, 1;
        "specularExponent" NUM "specularExponent" WHOLE, 1;
        "kernelUnitLengthX" NUM "kernelUnitLength" FIRST, 0; "kernelUnitLengthY" NUM "kernelUnitLength" SECOND, 0;);
    attributes!(vm, h, "SVGFEDistantLightElement":
        "azimuth" NUM "azimuth" WHOLE, 0; "elevation" NUM "elevation" WHOLE, 0;);
    attributes!(vm, h, "SVGFEPointLightElement":
        "x" NUM "x" WHOLE, 0; "y" NUM "y" WHOLE, 0; "z" NUM "z" WHOLE, 0;);
    attributes!(vm, h, "SVGFESpotLightElement":
        "x" NUM "x" WHOLE, 0; "y" NUM "y" WHOLE, 0; "z" NUM "z" WHOLE, 0;
        "pointsAtX" NUM "pointsAtX" WHOLE, 0; "pointsAtY" NUM "pointsAtY" WHOLE, 0; "pointsAtZ" NUM "pointsAtZ" WHOLE, 0;
        "specularExponent" NUM "specularExponent" WHOLE, 1; "limitingConeAngle" NUM "limitingConeAngle" WHOLE, 0;);
    attributes!(vm, h, "SVGFEDisplacementMapElement":
        "in2" STR "in2" 0, 0; "scale" NUM "scale" WHOLE, 0;
        "xChannelSelector" ENUM "xChannelSelector" E_CHANNEL, 4; "yChannelSelector" ENUM "yChannelSelector" E_CHANNEL, 4;);
    attributes!(vm, h, "SVGFEDropShadowElement":
        "dx" NUM "dx" WHOLE, 2; "dy" NUM "dy" WHOLE, 2;
        "stdDeviationX" NUM "stdDeviation" FIRST, 2; "stdDeviationY" NUM "stdDeviation" SECOND, 2;);
    attributes!(vm, h, "SVGFEGaussianBlurElement":
        "stdDeviationX" NUM "stdDeviation" FIRST, 0; "stdDeviationY" NUM "stdDeviation" SECOND, 0;
        "edgeMode" ENUM "edgeMode" E_EDGE, 3;);
    attributes!(vm, h, "SVGFEImageElement":
        "preserveAspectRatio" ASPECT "preserveAspectRatio" 0, 0; "crossOrigin" STR "crossorigin" 0, 0;
        "href" STR "href" LINK, 0;);
    attributes!(vm, h, "SVGFEMorphologyElement":
        "operator" ENUM "operator" E_MORPHOLOGY, 1;
        "radiusX" NUM "radius" FIRST, 0; "radiusY" NUM "radius" SECOND, 0;);
    attributes!(vm, h, "SVGFEOffsetElement":
        "dx" NUM "dx" WHOLE, 0; "dy" NUM "dy" WHOLE, 0;);
    attributes!(vm, h, "SVGFETurbulenceElement":
        "baseFrequencyX" NUM "baseFrequency" FIRST, 0; "baseFrequencyY" NUM "baseFrequency" SECOND, 0;
        "numOctaves" INT "numOctaves" WHOLE, 1; "seed" NUM "seed" WHOLE, 0;
        "stitchTiles" ENUM "stitchTiles" E_STITCH, 2; "type" ENUM "type" E_TURBULENCE, 2;);

    for interface in ["SVGFEDropShadowElement", "SVGFEGaussianBlurElement"] {
        method(vm, h.bootstrap_root_proto(interface), "setStdDeviation", 2, |cx, t, a| {
            let is_owner = with_dom_node(cx, t, |_, h, node| {
                Ok(h.page.dom.element_data(node).is_some_and(|e| {
                    matches!(element_proto_name(h, node, e), "SVGFEDropShadowElement" | "SVGFEGaussianBlurElement")
                }))
            })?;
            if !is_owner { return Err(cx.vm.type_error("Expected a filter primitive with a blur")); }
            crate::dom_bindings::require_args(cx, a, 2)?;
            let (x, y) = (number(cx, a[0])?, number(cx, a[1])?);
            write_text(cx, t, "stdDeviation", &format!("{} {}", fmt(x), fmt(y)))?;
            Ok(JsValue::UNDEFINED)
        });
    }
}

/// The animated-value wrapper interfaces and `SVGAElement.href`: one `SVGAnimatedString` reads
/// every string attribute, the link included.
pub(super) fn install_animated(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() { return; }
    for name in [STR, ENUM, NUM, INT, BOOL, LEN, NUM_LIST, ASPECT, TRANSFORMS, "SVGLength", NUMBERS, "SVGNumber",
        "SVGPreserveAspectRatio"] {
        vm.register_host_class(name);
        define_interface(vm, h, name, "", illegal);
    }
    svg_transform_js::install(vm, h);
    let units = define_interface(vm, h, "SVGUnitTypes", "", illegal);
    let ctor = own(vm, units, "constructor").as_obj().expect("interface object");
    for (index, unit) in std::iter::once("UNKNOWN").chain(UNITS.iter().copied()).enumerate() {
        constant(vm, &[units, ctor], &format!("SVG_UNIT_TYPE_{}", unit.to_ascii_uppercase()), index);
    }
    macro_rules! values {
        ($($class:ident),*) => { $({
            let proto = h.bootstrap_root_proto($class);
            accessor(vm, proto, "baseVal", Some(|cx, t, _| read(cx, t, $class)), Some(|cx, t, a| write(cx, t, arg(a, 0), $class)));
            accessor(vm, proto, "animVal", Some(|cx, t, _| read(cx, t, $class)), None);
        })* };
    }
    values!(STR, ENUM, NUM, INT, BOOL);
    macro_rules! objects {
        ($($class:ident $object:expr),*) => { $({
            let proto = h.bootstrap_root_proto($class);
            accessor(vm, proto, "baseVal", Some(|cx, t, _| object(cx, t, $class, $object, false)), None);
            accessor(vm, proto, "animVal", Some(|cx, t, _| object(cx, t, $class, $object, true)), None);
        })* };
    }
    objects!(LEN "SVGLength", NUM_LIST NUMBERS, ASPECT "SVGPreserveAspectRatio", TRANSFORMS svg_transform_js::LIST);

    attributes!(vm, h, "SVGElement": "className" STR "class" 0, 0;);
    attributes!(vm, h, "SVGAElement": "href" STR "href" LINK, 0;);
    attributes!(vm, h, "SVGScriptElement": "href" STR "href" LINK, 0;);
    attributes!(vm, h, "SVGUseElement": "href" STR "href" LINK, 0;);

    let length = h.bootstrap_root_proto("SVGLength");
    for (index, unit) in ["UNKNOWN", "NUMBER", "PERCENTAGE", "EMS", "EXS", "PX", "CM", "MM", "IN", "PT", "PC"].into_iter().enumerate() {
        let ctor = own(vm, length, "constructor").as_obj().expect("interface object");
        constant(vm, &[length, ctor], &format!("SVG_LENGTHTYPE_{unit}"), index);
    }
    accessor(vm, length, "unitType", Some(|cx, t, _| length_op(cx, t, None, "unitType")), None);
    accessor(vm, length, "value", Some(|cx, t, _| length_op(cx, t, None, "value")),
        Some(|cx, t, a| length_op(cx, t, Some(a), "setValue")));
    accessor(vm, length, "valueInSpecifiedUnits", Some(|cx, t, _| length_op(cx, t, None, "valueInSpecifiedUnits")),
        Some(|cx, t, a| length_op(cx, t, Some(a), "setValueInSpecifiedUnits")));
    accessor(vm, length, "valueAsString", Some(|cx, t, _| length_op(cx, t, None, "valueAsString")),
        Some(|cx, t, a| length_op(cx, t, Some(a), "setValueAsString")));
    method(vm, length, "newValueSpecifiedUnits", 2, |cx, t, a| length_op(cx, t, Some(a), "newValueSpecifiedUnits"));
    method(vm, length, "convertToSpecifiedUnits", 1, |cx, t, a| length_op(cx, t, Some(a), "convertToSpecifiedUnits"));

    let list = h.bootstrap_root_proto(NUMBERS);
    list_members!(vm, list, list_op);
    accessor(vm, h.bootstrap_root_proto("SVGNumber"), "value", Some(|cx, t, _| item_value(cx, t, None)),
        Some(|cx, t, a| item_value(cx, t, Some(arg(a, 0)))));

    let aspect = h.bootstrap_root_proto("SVGPreserveAspectRatio");
    let ctor = own(vm, aspect, "constructor").as_obj().expect("interface object");
    for (index, align) in ["UNKNOWN", "NONE", "XMINYMIN", "XMAXYMIN", "XMINYMID", "XMIDYMID", "XMAXYMID", "XMINYMAX",
        "XMIDYMAX", "XMAXYMAX"].into_iter().enumerate() {
        constant(vm, &[aspect, ctor], &format!("SVG_PRESERVEASPECTRATIO_{align}"), index);
    }
    for (index, meet) in ["UNKNOWN", "MEET", "SLICE"].into_iter().enumerate() {
        constant(vm, &[aspect, ctor], &format!("SVG_MEETORSLICE_{meet}"), index);
    }
    accessor(vm, aspect, "align", Some(|cx, t, _| aspect_op(cx, t, None, true)), Some(|cx, t, a| aspect_op(cx, t, Some(arg(a, 0)), true)));
    accessor(vm, aspect, "meetOrSlice", Some(|cx, t, _| aspect_op(cx, t, None, false)),
        Some(|cx, t, a| aspect_op(cx, t, Some(arg(a, 0)), false)));
}

/// The slots of a wrapper: the element, its content attribute and the wrapper's two parameters.
struct Bound {
    element: JsValue,
    content: String,
    a: usize,
    b: usize,
    /// The wrapper's remaining slots.
    rest: Vec<JsValue>,
}

/// The slots of a list value after the four [`Bound`] names: the attribute text its items
/// stand for, the handler of the proxy that gives it indexed properties, and its items.
const TEXT: usize = 4;
const HANDLER: usize = 5;
const ITEMS: usize = 6;

/// The wrapper of class `class` that `t` is, or that the proxy `t` of a list stands for.
fn wrapped(vm: &Vm, t: JsValue, class: &str) -> Option<ObjId> {
    let object = t.as_obj()?;
    let target = match vm.proxy_info(object) {
        Some(proxy) => {
            let handler = vm.host_internal(proxy.target?)?.get(HANDLER)?.as_obj()?;
            proxy.target.filter(|_| proxy.handler == Some(handler))?
        }
        None => object,
    };
    vm.host_data(target).is_some_and(|(c, _)| vm.host_classes[c.0 as usize].name == class).then_some(target)
}

/// The receiver `t` of a member of `class` and its slots.
fn branded(cx: &mut JsContext, t: JsValue, class: &str) -> JsResult<(ObjId, Vec<JsValue>)> {
    match wrapped(cx.vm, t, class) {
        Some(object) => Ok((object, cx.vm.host_internal(object).unwrap_or_default().to_vec())),
        None => Err(cx.vm.type_error(&format!("Expected {class}"))),
    }
}

fn bound(cx: &mut JsContext, t: JsValue, class: &str) -> JsResult<Bound> {
    let (_, slots) = branded(cx, t, class)?;
    let content = if slots[1].is_undefined() { String::new() } else { cx.to_string(slots[1])?.to_string() };
    let number = |v: JsValue| v.as_number().unwrap_or(0.0) as usize;
    Ok(Bound { element: slots[0], content, a: number(slots[2]), b: number(slots[3]), rest: slots[4..].to_vec() })
}

fn wrapper(cx: &mut JsContext, class: &str, slots: [JsValue; 4], rest: [JsValue; 2]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let class_id = vm.find_host_class(class).expect("registered wrapper class");
        let proto = h.proto(vm, class);
        let slots = slots.into_iter().chain(rest).collect();
        Ok(JsValue::from_obj(vm.alloc_host_object(Some(proto), class_id, 0, slots)))
    })
}

fn wrapper_for(cx: &mut JsContext, class: &str, element: JsValue, content: &str, a: usize, b: usize) -> JsResult<JsValue> {
    let content = cx.vm.new_string(content);
    wrapper(cx, class, [element, content, JsValue::number(a as f64), JsValue::number(b as f64)], [JsValue::UNDEFINED; 2])
}

/// A cache key for the wrapper of a content attribute and its parameters.
fn key(content: &str, a: usize) -> f64 {
    let hash = content.bytes().fold(0x811c_9dc5_u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    f64::from(hash) * 16.0 + a as f64
}

/// An element's `[SameObject]` animated attribute: made on first read of `interface`'s accessor.
fn animated(cx: &mut JsContext, t: JsValue, interface: &str, class: &'static str, content: &str, a: usize, b: usize) -> JsResult<JsValue> {
    let key = key(content, a);
    let hit = with_dom_node(cx, t, |vm, h, node| {
        if !implements(h, node, interface) {
            return Err(vm.type_error(&format!("Expected {interface}")));
        }
        let slots = t.as_obj().and_then(|o| vm.host_internal(o)).unwrap_or_default();
        Ok(slots.chunks_exact(2).find(|pair| pair[0].as_number() == Some(key)).map(|pair| pair[1]))
    })?;
    if let Some(hit) = hit { return Ok(hit); }
    let value = wrapper_for(cx, class, t, content, a, b)?;
    if let Some(slots) = t.as_obj().and_then(|o| cx.vm.host_internal_mut(o)) {
        slots.extend([JsValue::number(key), value]);
    }
    Ok(value)
}

fn fmt(v: f64) -> String { format!("{v}") }

fn number(cx: &mut JsContext, v: JsValue) -> JsResult<f64> {
    crate::js_host::idl_num(cx, v, true, "The value")
}

fn numbers(text: &str) -> Vec<f64> {
    text.split(|c: char| c.is_ascii_whitespace() || c == ',').filter(|s| !s.is_empty())
        .map_while(|s| s.parse::<f64>().ok()).collect()
}

fn text(cx: &mut JsContext, element: JsValue, content: &str, link: bool) -> JsResult<Option<String>> {
    let (_, h, node) = node_parts(cx, element)?;
    Ok(if link { crate::web_apis::svg_link(h, node) } else { h.page.dom.get_attr(node, content).map(str::to_owned) })
}

fn write_text(cx: &mut JsContext, element: JsValue, content: &str, value: &str) -> JsResult<()> {
    let value = cx.vm.new_string(value);
    set_attr_val(cx, element, content, value).map(drop)
}

/// `baseVal` and `animVal` of the scalar wrappers.
fn read(cx: &mut JsContext, t: JsValue, class: &str) -> JsResult<JsValue> {
    let b = bound(cx, t, class)?;
    let current = text(cx, b.element, &b.content, class == STR && b.a == LINK)?;
    Ok(match class {
        STR => cx.vm.new_string(current.as_deref().unwrap_or("")),
        ENUM => {
            let index = current.and_then(|s| ENUMS[b.a].iter().position(|&k| k == s.trim()));
            JsValue::number(index.map_or(b.b, |i| i + 1) as f64)
        }
        BOOL => JsValue::from_bool(current.as_deref() == Some("true")),
        _ => {
            let list = current.map(|s| numbers(&s)).unwrap_or_default();
            let part = match b.a { SECOND => list.get(1).or(list.first()), _ => list.first() };
            let value = part.copied().unwrap_or(b.b as f64);
            // `float` and `long` baseVals: `unrestricted float` precision, whole numbers.
            JsValue::number(if class == INT { value.trunc() } else { f64::from(value as f32) })
        }
    })
}

fn write(cx: &mut JsContext, t: JsValue, value: JsValue, class: &str) -> JsResult<JsValue> {
    let b = bound(cx, t, class)?;
    let result = match class {
        STR => {
            let value = if b.a == LINK {
                crate::trusted_types_js::verify_attr(cx, b.element, "href", value)?
            } else { value };
            let value = cx.to_string(value)?.to_string();
            return write_string(cx, &b, &value);
        }
        ENUM => {
            // ToUint32 and truncation to 16 bits implement WebIDL unsigned short.
            let index = cx.to_int32(value)? as u16;
            let Some(keyword) = index.checked_sub(1).and_then(|i| ENUMS[b.a].get(usize::from(i))) else {
                return Err(cx.vm.type_error("The enumeration value is out of range"));
            };
            keyword.to_string()
        }
        BOOL => cx.vm.truthy(value).to_string(),
        INT => {
            let n = f64::from(cx.to_int32(value)?);
            pair_text(cx, &b, n)?
        }
        _ => {
            let n = number(cx, value)?;
            pair_text(cx, &b, n)?
        }
    };
    write_text(cx, b.element, &b.content, &result)?;
    Ok(JsValue::UNDEFINED)
}

/// The attribute text after setting the part of a number-optional-number pair `b` stands for.
fn pair_text(cx: &mut JsContext, b: &Bound, value: f64) -> JsResult<String> {
    if b.a == WHOLE { return Ok(fmt(value)); }
    let list = text(cx, b.element, &b.content, false)?.map(|s| numbers(&s)).unwrap_or_default();
    let first = list.first().copied().unwrap_or(b.b as f64);
    let second = list.get(1).copied().unwrap_or(first);
    Ok(if b.a == FIRST { format!("{} {}", fmt(value), fmt(second)) } else { format!("{} {}", fmt(first), fmt(value)) })
}

/// `href`: the attribute that is already there, `xlink:href` when it is the only one.
fn write_string(cx: &mut JsContext, b: &Bound, value: &str) -> JsResult<JsValue> {
    if b.a == LINK {
        let xlink_only = with_host(cx, |vm, h| {
            let node = h.node(vm, b.element, HostClass::Node)?;
            let xlink_only = h.get_attr_ns(node, None, "href").is_none() && h.get_attr_ns(node, Some(XLINK), "href").is_some();
            if xlink_only { h.set_attr_ns(vm, node, Some(XLINK), "href", value)?; }
            Ok(xlink_only)
        })?;
        if xlink_only { return crate::custom_elements_js::mutated(cx, JsValue::UNDEFINED); }
    }
    write_text(cx, b.element, &b.content, value)?;
    Ok(JsValue::UNDEFINED)
}

/// The `baseVal` or `animVal` object of a length, number list or preserveAspectRatio wrapper,
/// made once per wrapper.
fn object(cx: &mut JsContext, t: JsValue, class: &str, member: &str, anim: bool) -> JsResult<JsValue> {
    let b = bound(cx, t, class)?;
    let slot = usize::from(anim);
    if b.rest[slot].is_object() { return Ok(b.rest[slot]); }
    let handler = if matches!(member, NUMBERS | svg_transform_js::LIST) { Some(list_handler(cx)?) } else { None };
    let mut value = wrapper_for(cx, member, b.element, &b.content, usize::from(anim), 0)?;
    if let (Some(handler), Some(list)) = (handler, value.as_obj()) {
        if let Some(slots) = cx.vm.host_internal_mut(list) { slots[HANDLER] = JsValue::from_obj(handler); }
        value = JsValue::from_obj(cx.vm.alloc_proxy(Some(list), Some(handler), false, false));
    }
    if let Some(slots) = t.as_obj().and_then(|o| cx.vm.host_internal_mut(o)) { slots[4 + slot] = value; }
    Ok(value)
}

/// The handler behind the indexed properties of a realm's lists.
fn list_handler(cx: &mut JsContext) -> JsResult<ObjId> {
    const KEY: &str = "SVG list handler";
    let (doc, made) = with_host(cx, |vm, h| {
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        Ok((doc, h.frames.frame_protos.get(&(doc, KEY)).copied()))
    })?;
    if let Some(handler) = made { return Ok(handler); }
    fn op(cx: &mut JsContext, list: JsValue, args: &[JsValue], op: &str) -> JsResult<JsValue> {
        let numbers = wrapped(cx.vm, list, NUMBERS).is_some();
        if numbers { list_op(cx, list, args, op) } else { svg_transform_js::list_op(cx, list, args, op) }
    }
    let global = cx.vm.global;
    let args = [
        JsValue::from_obj(cx.vm.new_native_fn("", 1, |cx, _, a| op(cx, a[0], &[], "length"), false)),
        JsValue::from_obj(cx.vm.new_native_fn("", 2, |cx, _, a| op(cx, a[0], &a[1..], "getItem"), false)),
        JsValue::from_obj(cx.vm.new_native_fn("", 3, |cx, _, a| op(cx, a[0], &a[1..], "replaceItem"), false)),
        own(cx.vm, global, "Reflect"),
    ];
    let mark = cx.root_mark();
    for value in args { cx.root(value); }
    let handler = crate::cache_js::compile_function(cx, LIST_HANDLER, "svg-list")
        .and_then(|make| cx.call(JsValue::from_obj(make), JsValue::UNDEFINED, &args));
    cx.root_reset(mark);
    let Some(handler) = handler?.as_obj() else { return Err(cx.vm.type_error("not an object")) };
    with_host(cx, |_, h| { h.frames.frame_protos.insert((doc, KEY), handler); Ok(()) })?;
    Ok(handler)
}

/// `(length(list), getItem(list, index), replaceItem(list, value, index), Reflect)`: the
/// internal methods of a list, whose array indices are its items.
const LIST_HANDLER: &str = r#"((length, getItem, replaceItem, ordinary) => {
'use strict';
const index = key => typeof key === 'string' && `${key >>> 0}` === key && key !== '4294967295' ? key >>> 0 : -1;
const { get, set, has, getOwnPropertyDescriptor, defineProperty, deleteProperty, ownKeys } = ordinary;
return {
  get(list, key, receiver) {
    const i = index(key);
    return i < 0 ? get(list, key, receiver) : i < length(list) ? getItem(list, i) : undefined;
  },
  set(list, key, value, receiver) {
    const i = index(key);
    if (i < 0) return set(list, key, value, receiver);
    replaceItem(list, value, i);
    return true;
  },
  has(list, key) { const i = index(key); return i < 0 ? has(list, key) : i < length(list); },
  getOwnPropertyDescriptor(list, key) {
    const i = index(key);
    if (i < 0) return getOwnPropertyDescriptor(list, key);
    return i < length(list) ? { value: getItem(list, i), writable: true, enumerable: true, configurable: true } : undefined;
  },
  defineProperty(list, key, property) {
    const i = index(key);
    if (i < 0) return defineProperty(list, key, property);
    if (!('value' in property)) return false;
    replaceItem(list, property.value, i);
    return true;
  },
  deleteProperty(list, key) { const i = index(key); return i < 0 ? deleteProperty(list, key) : i >= length(list); },
  ownKeys(list) {
    const keys = ownKeys(list);
    for (let i = length(list); i-- > 0;) keys.unshift(`${i}`);
    return keys;
  },
};
});
"#;

fn read_only(cx: &mut JsContext, anim: bool) -> JsResult<()> {
    if anim { Err(dom_error(cx, "NoModificationAllowedError", "The value is read-only")) } else { Ok(()) }
}

fn dom_error(cx: &mut JsContext, name: &str, message: &str) -> makepad_js::JsException {
    with_host(cx, |vm, h| Ok(h.dom_exception(vm, name, message))).unwrap_or_else(|e| e)
}

const SUFFIX: [&str; 11] = ["", "", "%", "em", "ex", "px", "cm", "mm", "in", "pt", "pc"];

/// The user units one unit of `unit` is, where that does not depend on layout.
fn unit_factor(unit: usize) -> Option<f64> {
    Some(match unit {
        1 | 5 => 1.0,
        6 => 96.0 / 2.54,
        7 => 96.0 / 25.4,
        8 => 96.0,
        9 => 96.0 / 72.0,
        10 => 16.0,
        _ => return None,
    })
}

/// The number `text` starts with and the text after it.
fn number_prefix(text: &str) -> Option<(f64, &str)> {
    let bytes = text.as_bytes();
    let digits = |from: usize| bytes[from..].iter().take_while(|b| b.is_ascii_digit()).count();
    let mut end = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    end += digits(end);
    if bytes.get(end) == Some(&b'.') { end += 1 + digits(end + 1); }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(end + 1 + sign);
        if exponent > 0 { end += 1 + sign + exponent; }
    }
    Some((text[..end].parse().ok()?, &text[end..]))
}

fn parse_length(text: &str) -> Option<(f64, usize)> {
    let (value, rest) = number_prefix(text.trim())?;
    let unit = if rest.is_empty() { 1 } else { SUFFIX.iter().position(|&s| s == rest)? };
    Some((value, unit))
}

/// The value and unit a length attribute stands for; a missing or invalid one is `0`. A CSS
/// length without a unit constant is of the unknown unit, its value in user units.
fn length_state(cx: &mut JsContext, b: &Bound) -> JsResult<(f64, usize)> {
    let Some(text) = text(cx, b.element, &b.content, false)? else { return Ok((0.0, 1)) };
    if let Some(state) = parse_length(&text) { return Ok(state); }
    Ok(css_length(cx, b, &text)?.map_or((0.0, 1), |v| (v, 0)))
}

/// `text` as a length on the wrapper's element, in user units.
fn css_length(cx: &mut JsContext, b: &Bound, text: &str) -> JsResult<Option<f64>> {
    let (vm, h) = host_parts(cx)?;
    let n = h.node(vm, b.element, HostClass::Node)?;
    h.ensure_layout_for_js();
    Ok(crate::svg_geometry_js::length(h, n, text, crate::svg_geometry_js::Basis::of(&b.content)).map(f64::from))
}

/// The user units one unit of `unit` is for the wrapper's element.
fn factor(cx: &mut JsContext, b: &Bound, unit: usize) -> JsResult<f64> {
    if unit == 0 { return Ok(1.0); }
    if let Some(factor) = unit_factor(unit) { return Ok(factor); }
    // A percentage of nothing and a zero font size leave no unit to convert to.
    match css_length(cx, b, &format!("100{}", SUFFIX[unit]))?.filter(|&v| v != 0.0) {
        Some(v) => Ok(v / 100.0),
        None => Err(dom_error(cx, "NotSupportedError", "The unit has no size here")),
    }
}

fn write_length(cx: &mut JsContext, b: &Bound, value: f64, unit: usize) -> JsResult<JsValue> {
    write_text(cx, b.element, &b.content, &format!("{}{}", fmt(value), SUFFIX[unit]))?;
    Ok(JsValue::UNDEFINED)
}

/// The members of `SVGLength`.
fn length_op(cx: &mut JsContext, t: JsValue, args: Option<&[JsValue]>, op: &str) -> JsResult<JsValue> {
    let b = bound(cx, t, "SVGLength")?;
    let (value, unit) = length_state(cx, &b)?;
    let args = args.unwrap_or(&[]);
    if matches!(op, "setValue" | "setValueInSpecifiedUnits" | "setValueAsString" | "newValueSpecifiedUnits" | "convertToSpecifiedUnits") {
        read_only(cx, b.a == 1)?;
    }
    match op {
        "unitType" => Ok(JsValue::number(unit as f64)),
        "valueInSpecifiedUnits" => Ok(JsValue::number(f64::from(value as f32))),
        "valueAsString" if unit == 0 => {
            let text = text(cx, b.element, &b.content, false)?.unwrap_or_default();
            Ok(cx.vm.new_string(text.trim()))
        }
        "valueAsString" => Ok(cx.vm.new_string(&format!("{}{}", fmt(value), SUFFIX[unit]))),
        "value" if value == 0.0 => Ok(JsValue::number(0.0)),
        "value" => Ok(JsValue::number(f64::from((value * factor(cx, &b, unit)?) as f32))),
        "setValue" => {
            let v = number(cx, arg(args, 0))?;
            let factor = factor(cx, &b, unit)?;
            write_length(cx, &b, v / factor, unit)
        }
        "setValueInSpecifiedUnits" => {
            let v = number(cx, arg(args, 0))?;
            write_length(cx, &b, v, unit)
        }
        "setValueAsString" => {
            let s = cx.to_string(arg(args, 0))?.to_string();
            if parse_length(&s).is_none() && css_length(cx, &b, &s)?.is_none() { return Err(dom_error(cx, "SyntaxError", "The length is not valid")); }
            write_text(cx, b.element, &b.content, s.trim())?;
            Ok(JsValue::UNDEFINED)
        }
        "newValueSpecifiedUnits" => {
            crate::dom_bindings::require_args(cx, args, 2)?;
            let unit = cx.to_int32(args[0])? as u16 as usize;
            let v = number(cx, args[1])?;
            if !(1..=10).contains(&unit) { return Err(dom_error(cx, "NotSupportedError", "The unit type is not valid")); }
            write_length(cx, &b, v, unit)
        }
        _ => {
            crate::dom_bindings::require_args(cx, args, 1)?;
            let target = cx.to_int32(args[0])? as u16 as usize;
            if !(1..=10).contains(&target) { return Err(dom_error(cx, "NotSupportedError", "The unit type is not valid")); }
            let (from, to) = (factor(cx, &b, unit)?, factor(cx, &b, target)?);
            write_length(cx, &b, value * from / to, target)
        }
    }
}

/// The members of `SVGNumberList`; an item is a live `SVGNumber` over its position.
fn list_op(cx: &mut JsContext, t: JsValue, args: &[JsValue], op: &str) -> JsResult<JsValue> {
    let b = bound(cx, t, NUMBERS)?;
    let mut values = text(cx, b.element, &b.content, false)?.map(|s| numbers(&s)).unwrap_or_default();
    if op == "length" { return Ok(JsValue::number(values.len() as f64)); }
    if op != "getItem" { read_only(cx, b.a == 1)?; }
    let needed = match op { "clear" => 0, "insertItemBefore" | "replaceItem" => 2, _ => 1 };
    crate::dom_bindings::require_args(cx, args, needed)?;
    // `getItem` and `removeItem` take an index first; the others an item, then an index.
    let index_arg = match op { "getItem" | "removeItem" => Some(0), "insertItemBefore" | "replaceItem" => Some(1), _ => None };
    let index = match index_arg {
        Some(at) => cx.to_uint32(args[at])? as usize,
        None => 0,
    };
    let in_range = index < values.len();
    let out_of_range = |cx: &mut JsContext| dom_error(cx, "IndexSizeError", "The index is out of range");
    let removed = match op {
        "clear" => { values.clear(); None }
        "initialize" => { values = vec![item_number(cx, args[0])?]; Some(values[0]) }
        "appendItem" => { let v = item_number(cx, args[0])?; values.push(v); Some(v) }
        "insertItemBefore" => { let v = item_number(cx, args[0])?; values.insert(index.min(values.len()), v); Some(v) }
        "getItem" if in_range => return wrapper_for(cx, "SVGNumber", b.element, &b.content, index, usize::from(b.a == 1)),
        "removeItem" if in_range => Some(values.remove(index)),
        "replaceItem" if in_range => { let v = item_number(cx, args[0])?; values[index] = v; Some(v) }
        _ => return Err(out_of_range(cx)),
    };
    let joined = values.iter().map(|&v| fmt(v)).collect::<Vec<_>>().join(" ");
    write_text(cx, b.element, &b.content, &joined)?;
    let Some(value) = removed else { return Ok(JsValue::UNDEFINED) };
    // The result stands alone: the list holds its own copy of it.
    wrapper(cx, "SVGNumber", [JsValue::UNDEFINED, JsValue::UNDEFINED, JsValue::number(0.0), JsValue::number(0.0)],
        [JsValue::number(value), JsValue::UNDEFINED])
}

/// The number an `SVGNumber` stands for.
fn item_number(cx: &mut JsContext, item: JsValue) -> JsResult<f64> {
    let b = bound(cx, item, "SVGNumber")?;
    if b.element.is_undefined() { return Ok(b.rest[0].as_number().unwrap_or(0.0)); }
    let list = text(cx, b.element, &b.content, false)?.map(|s| numbers(&s)).unwrap_or_default();
    Ok(list.get(b.a).copied().unwrap_or(0.0))
}

fn item_value(cx: &mut JsContext, t: JsValue, set: Option<JsValue>) -> JsResult<JsValue> {
    let Some(value) = set else { return Ok(JsValue::number(f64::from(item_number(cx, t)? as f32))) };
    let b = bound(cx, t, "SVGNumber")?;
    let value = number(cx, value)?;
    if b.element.is_undefined() {
        if let Some(slots) = t.as_obj().and_then(|o| cx.vm.host_internal_mut(o)) { slots[4] = JsValue::number(value); }
        return Ok(JsValue::UNDEFINED);
    }
    read_only(cx, b.b == 1)?;
    let mut list = text(cx, b.element, &b.content, false)?.map(|s| numbers(&s)).unwrap_or_default();
    let Some(slot) = list.get_mut(b.a) else { return Ok(JsValue::UNDEFINED) };
    *slot = value;
    let joined = list.iter().map(|&v| fmt(v)).collect::<Vec<_>>().join(" ");
    write_text(cx, b.element, &b.content, &joined)?;
    Ok(JsValue::UNDEFINED)
}

const ALIGNS: [&str; 9] = ["none", "xMinYMin", "xMaxYMin", "xMinYMid", "xMidYMid", "xMaxYMid", "xMinYMax", "xMidYMax", "xMaxYMax"];

/// `align` or `meetOrSlice` of an `SVGPreserveAspectRatio`: `[defer] <align> [meet | slice]`.
fn aspect_op(cx: &mut JsContext, t: JsValue, set: Option<JsValue>, align: bool) -> JsResult<JsValue> {
    let b = bound(cx, t, "SVGPreserveAspectRatio")?;
    let source = text(cx, b.element, &b.content, false)?.unwrap_or_default();
    let mut words = source.split_ascii_whitespace().filter(|&w| w != "defer");
    let (name, slice) = (words.next().and_then(|w| ALIGNS.iter().position(|&a| a == w)).unwrap_or(4), words.next() == Some("slice"));
    let Some(value) = set else {
        return Ok(JsValue::number(if align { name + 1 } else { 1 + usize::from(slice) } as f64));
    };
    read_only(cx, b.a == 1)?;
    let index = cx.to_int32(value)? as u16;
    let (name, slice) = if align {
        if !(1..=9).contains(&index) { return Err(cx.vm.type_error("The alignment is out of range")); }
        (usize::from(index) - 1, slice)
    } else if (1..=2).contains(&index) {
        (name, index == 2)
    } else {
        return Err(cx.vm.type_error("The meetOrSlice value is out of range"));
    };
    write_text(cx, b.element, &b.content, &format!("{} {}", ALIGNS[name], if slice { "slice" } else { "meet" }))?;
    Ok(JsValue::UNDEFINED)
}
