#![forbid(unsafe_code)]
//! CSS Animations keyframe rule interfaces backed by the live stylesheet rule tree.
use super::*;
use makepad_web_css::parser::keyframe_selector;

pub(super) fn install(vm: &mut Vm, h: &WebHost) {
    let frames = h.bootstrap_root_proto("CSSKeyframesRule");
    accessor(vm, frames, "name", Some(|cx,t,_| rule_prop(cx,t,"name")), Some(|cx,t,a| set_head(cx,t,a,true)));
    accessor(vm, frames, "cssRules", Some(rule_list), None);
    accessor(vm, frames, "length", Some(|cx,t,_| {
        let list = rule_list(cx,t,&[])?;
        let count = cx.length_of(list)?;
        Ok(JsValue::number(count as f64))
    }), None);
    method(vm, frames, "appendRule", 1, append);
    method(vm, frames, "findRule", 1, |cx,t,a| lookup(cx,t,a,false));
    method(vm, frames, "deleteRule", 1, |cx,t,a| lookup(cx,t,a,true));
    let frame = h.bootstrap_root_proto("CSSKeyframeRule");
    accessor(vm, frame, "keyText", Some(|cx,t,_| rule_prop(cx,t,"keyText")), Some(|cx,t,a| set_head(cx,t,a,false)));
    accessor(vm, frame, "style", Some(|cx,t,_| rule_prop(cx,t,"style")),
        Some(|cx,t,a| set_rule_prop(cx,t,"keyframeStyle",arg(a,0))));
}

fn set_head(cx: &mut JsContext, t: JsValue, a: &[JsValue], name: bool) -> JsResult<JsValue> {
    let raw = cx.to_string(arg(a,0))?;
    let result = with_host(cx, |vm,h| {
        let mut tree = RuleTree::read(vm, h, t)?;
        let prelude = if name {
            format!("@keyframes {}", at_rules::string(&raw))
        } else {
            keyframe_selector(&tokenize(&raw)).ok_or_else(|| h.dom_exception(vm,"SyntaxError","Invalid keyframe selector"))?
        };
        tree.edit(h, |r| r.prelude = prelude);
        Ok(JsValue::UNDEFINED)
    })?;
    crate::observers_js::mutated(cx,result)
}

fn append(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    crate::dom_bindings::require_args(cx, a, 1)?;
    let text = cx.to_string(arg(a,0))?;
    let result = with_host(cx, |vm,h| {
        let (sheet,path) = rule_location(vm,h,t)?;
        if let Some(rule) = single_rule(&text, RuleContext::Keyframes, &[]) {
            let mut tree = RuleTree::at(h, sheet, path);
            if tree.edit(h, |r| r.children.push(rule)) {
                sync_rule_list(vm, h, t, tree.children());
            }
        }
        Ok(JsValue::UNDEFINED)
    })?;
    crate::observers_js::mutated(cx,result)
}

fn lookup(cx: &mut JsContext, t: JsValue, a: &[JsValue], delete: bool) -> JsResult<JsValue> {
    crate::dom_bindings::require_args(cx, a, 1)?;
    let text = cx.to_string(arg(a,0))?;
    let key = keyframe_selector(&tokenize(&text));
    let (vm, h) = host_parts(cx)?;
    let tree = RuleTree::read(vm, h, t)?;
    let Some(i) = tree.children().iter().rposition(|r| Some(&r.prelude) == key.as_ref()) else {
        return Ok(if delete { JsValue::UNDEFINED } else { JsValue::NULL });
    };
    sheets::check_origin_clean(vm, h, tree.owner)?;
    if delete {
        let result = tree.remove(vm, h, t, i)?;
        crate::observers_js::mutated(cx, result)
    } else {
        let list = tree.list(vm, h, t);
        Ok(own(vm, list, &i.to_string()))
    }
}
