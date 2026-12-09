#![forbid(unsafe_code)]
//! CSS Animations keyframe rule interfaces backed by the live stylesheet rule tree.
use super::*;
use makepad_web_css::parser::keyframe_selector;

pub(super) fn install(vm: &mut Vm, h: &WebHost) {
    let frames = h.protos["CSSKeyframesRule"];
    accessor(vm, frames, "name", Some(|cx,t,_| rule_prop(cx,t,"name")), Some(|cx,t,a| set_head(cx,t,a,true)));
    accessor(vm, frames, "cssRules", Some(rule_list), None);
    method(vm, frames, "appendRule", 1, append);
    method(vm, frames, "findRule", 1, |cx,t,a| lookup(cx,t,a,false));
    method(vm, frames, "deleteRule", 1, |cx,t,a| lookup(cx,t,a,true));
    let frame = h.protos["CSSKeyframeRule"];
    accessor(vm, frame, "keyText", Some(|cx,t,_| rule_prop(cx,t,"keyText")), Some(|cx,t,a| set_head(cx,t,a,false)));
    accessor(vm, frame, "style", Some(|cx,t,_| rule_prop(cx,t,"style")),
        Some(|cx,t,a| set_rule_prop(cx,t,"keyframeStyle",arg(a,0))));
}

fn set_head(cx: &mut JsContext, t: JsValue, a: &[JsValue], name: bool) -> JsResult<JsValue> {
    let raw = cx.to_string(arg(a,0))?.to_string();
    let result = with_host(cx, |vm,h| {
        let (sheet,path) = rule_location(vm,h,t)?;
        let mut rules = sheet_rules(h,sheet);
        let prelude = if name {
            format!("@keyframes {}", makepad_web_css::tokenizer::serialize(&[makepad_web_css::Token::String(raw.clone())]))
        } else {
            keyframe_selector(&tokenize(&raw)).ok_or_else(|| h.dom_exception(vm,"SyntaxError","Invalid keyframe selector"))?
        };
        if edit_rule(&mut rules,&path,&mut |r| r.prelude.clone_from(&prelude)).is_some() {
            write_sheet(h,sheet,&rules);
        }
        Ok(JsValue::UNDEFINED)
    })?;
    crate::observers_js::mutated(cx,result)
}

fn append(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(a,0))?;
    let result = with_host(cx, |vm,h| {
        let (sheet,path) = rule_location(vm,h,t)?;
        let mut added = cssom_rules(&text, RuleContext::Keyframes, false);
        if added.len() == 1 {
            let mut rules = sheet_rules(h,sheet);
            if edit_rule(&mut rules,&path,&mut |r| r.children.push(added.remove(0))).is_some() {
                write_sheet(h,sheet,&rules);
                sync_rule_list(vm,h,t,children(&rules,&path));
            }
        }
        Ok(JsValue::UNDEFINED)
    })?;
    crate::observers_js::mutated(cx,result)
}

fn lookup(cx: &mut JsContext, t: JsValue, a: &[JsValue], delete: bool) -> JsResult<JsValue> {
    let text = cx.to_string(arg(a,0))?;
    let key = keyframe_selector(&tokenize(&text));
    let index = with_host(cx, |vm,h| {
        let (sheet,path) = rule_location(vm,h,t)?;
        Ok(children(&sheet_rules(h,sheet),&path).iter().rposition(|r| Some(&r.prelude) == key.as_ref()))
    })?;
    let Some(i) = index else { return Ok(if delete { JsValue::UNDEFINED } else { JsValue::NULL }) };
    if delete { return delete_rule(cx,t,&[JsValue::number(i as f64)]); }
    let list = rule_list(cx,t,&[])?;
    Ok(own(cx.vm,list.as_obj().unwrap(),&i.to_string()))
}
